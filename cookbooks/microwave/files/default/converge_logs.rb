# Node-side client for live converge log streaming.
#
# The library is loaded by the recipe's client.d drop-in before the client
# starts a run. It only depends on Ruby stdlib; Chef is referenced lazily by
# the default transport so the file can be loaded and tested standalone.

require 'json'
require 'time'
require 'timeout'

module Microwave
  module ConvergeLogs
    MAX_FLUSH_WAIT_SECONDS = 1.0
    SHIPPER_THREAD_KEY = :microwave_converge_logs_shipper

    Entry = Struct.new(:event, :regular, :bytes)

    # Per-run queue and flusher state. A new one is created for every run so a
    # thread left behind by a previous run cannot disturb the next one.
    class RunState
      attr_accessor :run_id, :thread, :finishing, :disabled,
                    :consecutive_failures, :first_pending_at, :regular_count
      attr_reader :queue, :condition

      def initialize(run_id)
        @run_id = run_id
        @queue = []
        @regular_count = 0
        @condition = ConditionVariable.new
        @thread = nil
        @finishing = false
        @disabled = false
        @consecutive_failures = 0
        @first_pending_at = nil
      end
    end

    class Streamer
      def initialize(server_url: nil, node_name: nil, batch_interval_ms: 1000,
                     max_batch_events: 200, max_batch_bytes: 65_536,
                     max_queue_events: 5000, max_line_bytes: 8192,
                     http_timeout_ms: 2000, transport: nil)
        @server_url = server_url
        @node_name = node_name
        @batch_interval = batch_interval_ms.to_f / 1000.0
        @max_batch_events = [max_batch_events.to_i, 1].max
        @max_batch_bytes = [max_batch_bytes.to_i, 1].max
        @max_queue_events = [max_queue_events.to_i, 0].max
        @max_line_bytes = max_line_bytes.to_i
        @http_timeout = http_timeout_ms.to_f / 1000.0
        @transport = transport || ServerApiTransport.new(server_url)
        @mutex = Mutex.new
        @state = nil
        @active = false
        @dropped_count = 0
      end

      def start_run(run_id)
        old_thread = nil
        created = false
        begin
          @mutex.synchronize do
            old_thread = @state&.thread
            @dropped_count = 0
            @active = true
            state = RunState.new(run_id)
            event = run_event('started', nil)
            state.queue << Entry.new(event, false, event_bytes(event))
            @state = state
            created = true
            state.thread = Thread.new { flusher_loop(state) }
          end
        rescue StandardError
          @mutex.synchronize do
            @state = nil unless created && @state&.thread
            @active = false
          end
          return false
        end

        if old_thread && old_thread != Thread.current && old_thread.alive?
          begin
            old_thread.kill
          rescue StandardError
            nil
          end
        end
        true
      end

      def active?
        @mutex.synchronize { @active }
      rescue StandardError
        false
      end

      def record_event(hash)
        @mutex.synchronize do
          state = @state
          return false unless @active && state && !state.finishing

          if state.regular_count >= @max_queue_events
            @dropped_count += 1
            return false
          end

          event = { ts: timestamp }.merge(hash)
          state.first_pending_at ||= monotonic_now
          state.queue << Entry.new(event, true, event_bytes(event))
          state.regular_count += 1
          state.condition.signal
          true
        end
      rescue StandardError
        false
      end

      def record_log_line(line)
        text = line.to_s.scrub
        level = nil
        match = /\A\[[^\]]*\]\s*([A-Za-z]+):\s?(.*)\z/.match(text)
        if match
          level = match[1].downcase
          text = match[2]
        end
        if @max_line_bytes.positive? && text.bytesize > @max_line_bytes
          text = text.byteslice(0, @max_line_bytes).to_s.scrub
        end

        event = { kind: 'log', line: text }
        event[:level] = level if level
        record_event(event)
      rescue StandardError
        false
      end

      def finish_run(status, error: nil)
        state = nil
        thread = nil
        claimed = false
        begin
          @mutex.synchronize do
            state = @state
            if @active && state && !state.finishing
              state.finishing = true
              event = run_event(status, error)
              state.queue << Entry.new(event, false, event_bytes(event))
              state.condition.broadcast
              thread = state.thread
              claimed = true
            end
          end

          if claimed && thread
            unless thread.join(MAX_FLUSH_WAIT_SECONDS)
              begin
                thread.kill
              rescue StandardError
                nil
              end
              begin
                thread.join(0.05)
              rescue StandardError
                nil
              end
            end
          end
          true
        rescue StandardError
          false
        ensure
          begin
            if claimed && state
              @mutex.synchronize do
                if @state.equal?(state)
                  @state = nil
                  @active = false
                end
              end
            end
          rescue StandardError
            nil
          end
        end
      end

      def dropped_count
        @mutex.synchronize { @dropped_count }
      rescue StandardError
        0
      end

      private

      def flusher_loop(state)
        loop do
          batch = next_batch(state)
          break if batch.nil?
          post_batch(state, batch) unless batch.empty?
        end
      rescue StandardError
        nil
      end

      def next_batch(state)
        @mutex.synchronize do
          loop do
            return unless @state.equal?(state)

            if state.disabled
              state.queue.clear
              state.regular_count = 0
              return
            end

            if state.finishing
              batch = pop_batch(state)
              return batch.empty? ? nil : batch
            end

            if state.queue.empty?
              state.first_pending_at = nil
              state.condition.wait(@mutex)
              next
            end

            state.first_pending_at ||= monotonic_now
            if batch_ready?(state)
              batch = pop_batch(state)
              return batch unless batch.empty?
              next
            end

            wait_time = state.first_pending_at + @batch_interval - monotonic_now
            if wait_time > 0
              state.condition.wait(@mutex, wait_time)
              next
            end

            batch = pop_batch(state)
            return batch unless batch.empty?
          end
        end
      end

      def batch_ready?(state)
        count = 0
        bytes = 0
        state.queue.each do |entry|
          break if count.positive? && (bytes + entry.bytes) > @max_batch_bytes
          count += 1
          bytes += entry.bytes
          return true if count >= @max_batch_events || bytes >= @max_batch_bytes
        end
        false
      end

      def pop_batch(state)
        batch = []
        bytes = 0
        until state.queue.empty?
          entry = state.queue.first
          break if batch.length >= @max_batch_events
          break if !batch.empty? && (bytes + entry.bytes) > @max_batch_bytes

          state.queue.shift
          state.regular_count -= 1 if entry.regular
          batch << entry.event
          bytes += entry.bytes
          break if bytes >= @max_batch_bytes || batch.length >= @max_batch_events
        end

        state.first_pending_at = state.queue.empty? ? nil : monotonic_now
        batch
      end

      def post_batch(state, events)
        payload = {
          'node_name' => resolved_node_name,
          'run_id' => state.run_id,
          'events' => events,
        }
        ok = false
        previous = Thread.current[SHIPPER_THREAD_KEY]
        begin
          Thread.current[SHIPPER_THREAD_KEY] = true
          Timeout.timeout(@http_timeout) { @transport.call(payload) }
          ok = true
        rescue StandardError
          ok = false
        ensure
          Thread.current[SHIPPER_THREAD_KEY] = previous
        end

        @mutex.synchronize do
          return unless @state.equal?(state)
          if ok
            state.consecutive_failures = 0
          else
            state.consecutive_failures += 1
            if state.consecutive_failures >= 3
              state.disabled = true
              state.queue.clear
              state.regular_count = 0
            end
          end
        end
      rescue StandardError
        nil
      end

      def run_event(status, error)
        { ts: timestamp, kind: 'run', status: status, error: error }
      end

      def event_bytes(event)
        JSON.generate(event).bytesize
      rescue StandardError
        event.to_s.bytesize
      end

      def timestamp
        Time.now.utc.iso8601(3)
      end

      def monotonic_now
        Process.clock_gettime(Process::CLOCK_MONOTONIC)
      end

      def resolved_node_name
        return @node_name unless @node_name.nil? || @node_name.to_s.empty?
        if defined?(Chef) && Chef.const_defined?(:Config)
          Chef::Config[:node_name]
        end
      rescue StandardError
        nil
      end
    end

    class LogDevice
      def initialize(streamer)
        @streamer = streamer
        @mutex = Mutex.new
        @buffer = +''
      end

      def write(message)
        return if Thread.current[SHIPPER_THREAD_KEY]
        return unless @streamer.active?

        text = message.to_s
        lines = []
        @mutex.synchronize do
          @buffer << text
          while (newline = @buffer.index("\n"))
            line = @buffer.slice!(0, newline + 1)
            line = line.chomp("\n").chomp("\r")
            lines << line
          end
        end
        lines.each { |line| @streamer.record_log_line(line) }
        nil
      rescue StandardError
        nil
      end

      def close
        return if Thread.current[SHIPPER_THREAD_KEY]

        tail = nil
        @mutex.synchronize do
          tail = @buffer
          @buffer = +''
        end
        if tail && !tail.empty? && @streamer.active?
          @streamer.record_log_line(tail)
        end
        nil
      rescue StandardError
        nil
      end

      def sync=(_value)
        nil
      end
    end

    class EventHandler
      def initialize(streamer)
        @streamer = streamer
      end

      def run_start(_version, run_status)
        @streamer.start_run(run_status.run_id)
      rescue StandardError
        nil
      end

      def resource_action_start(resource, action, *_args)
        record_resource(resource, action, 'started')
      rescue StandardError
        nil
      end

      def resource_updated(resource, action)
        record_resource(resource, action, 'updated')
      rescue StandardError
        nil
      end

      def resource_skipped(resource, action, _conditional = nil)
        record_resource(resource, action, 'skipped')
      rescue StandardError
        nil
      end

      def resource_failed(resource, action, exception)
        error = {
          class: exception.class.name,
          message: exception.message.to_s,
        }
        record_resource(resource, action, 'failed', error: error)
      rescue StandardError
        nil
      end

      def run_completed(_node, _run_status = nil)
        @streamer.finish_run('success')
      rescue StandardError
        nil
      end

      def run_failed(exception, _run_status = nil)
        error = {
          class: exception.class.name,
          message: exception.message.to_s,
        }
        @streamer.finish_run('failure', error: error)
      rescue StandardError
        nil
      end

      private

      def record_resource(resource, action, status, error: nil)
        event = {
          kind: 'resource',
          resource_type: resource.resource_name.to_s,
          resource_name: resource.name.to_s,
          action: action.to_s,
          status: status,
        }
        event[:error] = error if error
        @streamer.record_event(event)
      rescue StandardError
        nil
      end
    end

    class ServerApiTransport
      def initialize(server_url = nil)
        @server_url = server_url
      end

      def call(payload)
        url = @server_url
        url = Chef::Config[:chef_server_url] if url.nil? || url.to_s.empty?
        Chef::ServerAPI.new(url).post('converge-stream', payload)
      end
    end

    def self.install!(server_url: nil, node_name: nil, **tuning)
      streamer = Streamer.new(server_url: server_url, node_name: node_name, **tuning)
      handler = EventHandler.new(streamer)

      handlers = Array(Chef::Config[:event_handlers])
      handlers << handler
      Chef::Config[:event_handlers] = handlers

      current_logs = Chef::Config[:log_location]
      logs = current_logs.is_a?(Array) ? current_logs.dup : [current_logs].compact
      logs << LogDevice.new(streamer)
      Chef::Config[:log_location] = logs

      streamer
    end
  end
end
