require 'rspec'

# Deliberately not using spec_helper: ChefSpec in this environment cannot load
# chef/dsl/data_query, and the streamer library only depends on Ruby stdlib.
load File.expand_path('../files/default/converge_logs.rb', __dir__)

RSpec.describe Microwave::ConvergeLogs do
  def monotonic
    Process.clock_gettime(Process::CLOCK_MONOTONIC)
  end

  def wait_until(timeout: 2.0)
    deadline = monotonic + timeout
    until yield
      raise 'timed out waiting for condition' if monotonic >= deadline
      sleep 0.01
    end
  end

  def all_events(posts)
    posts.flat_map { |payload| payload['events'] }
  end

  def capture_transport(posts)
    ->(payload) { posts << payload }
  end

  describe Microwave::ConvergeLogs::Streamer do
    it 'captures run id and emits started and success run events' do
      posts = []
      streamer = described_class.new(node_name: 'web-01', transport: capture_transport(posts))
      handler = Microwave::ConvergeLogs::EventHandler.new(streamer)
      run_status = double(run_id: 'run-42')

      expect(streamer.active?).to be(false)

      handler.run_start('19', run_status)
      expect(streamer.active?).to be(true)
      handler.run_completed(nil, run_status)

      expect(streamer.active?).to be(false)
      expect(posts).not_to be_empty
      posts.each do |payload|
        expect(payload['run_id']).to eq('run-42')
        expect(payload['node_name']).to eq('web-01')
      end

      events = all_events(posts)
      expect(events.first[:kind]).to eq('run')
      expect(events.first[:status]).to eq('started')
      expect(events.last[:kind]).to eq('run')
      expect(events.last[:status]).to eq('success')
    end

    it 'records resource events with type name action status' do
      posts = []
      streamer = described_class.new(node_name: 'web-01', transport: capture_transport(posts))
      handler = Microwave::ConvergeLogs::EventHandler.new(streamer)
      resource = double(resource_name: :service, name: 'nginx')

      handler.run_start('19', double(run_id: 'run-resources'))
      handler.resource_action_start(resource, 'restart')
      handler.resource_updated(resource, 'restart')
      handler.resource_failed(resource, 'restart', RuntimeError.new('boom'))
      handler.run_completed(nil)

      resource_events = all_events(posts).select { |event| event[:kind] == 'resource' }
      expect(resource_events.map { |event| event[:status] }).to eq(%w(started updated failed))
      resource_events.each do |event|
        expect(event[:resource_type]).to eq('service')
        expect(event[:resource_name]).to eq('nginx')
        expect(event[:action]).to eq('restart')
      end

      failed = resource_events.last
      expect(failed[:error][:class]).to eq('RuntimeError')
      expect(failed[:error][:message]).to eq('boom')
    end

    it 'tees logs, parses the level and reassembles partial lines' do
      posts = []
      streamer = described_class.new(node_name: 'web-01', transport: capture_transport(posts))
      streamer.start_run('run-logs')
      device = Microwave::ConvergeLogs::LogDevice.new(streamer)

      device.write('[2026-12-16T10:00:00Z] INFO: hel')
      device.write("lo\nworld\n")
      streamer.finish_run('success')

      log_events = all_events(posts).select { |event| event[:kind] == 'log' }
      expect(log_events.length).to eq(2)
      expect(log_events.first[:level]).to eq('info')
      expect(log_events.first[:line]).to eq('hello')
      expect(log_events.last[:line]).to eq('world')
      expect(log_events.last).not_to have_key(:level)
    end

    it 'suppresses shipper-thread and inactive writes and never raises' do
      posts = []
      streamer = described_class.new(node_name: 'web-01', transport: capture_transport(posts))
      device = Microwave::ConvergeLogs::LogDevice.new(streamer)

      expect { device.write("ignored before run\n") }.not_to raise_error
      expect(posts).to be_empty
      expect(device.send(:sync=, true)).to be_nil

      streamer.start_run('run-tee')
      begin
        Thread.current[Microwave::ConvergeLogs::SHIPPER_THREAD_KEY] = true
        expect { device.write("suppressed on shipper\n") }.not_to raise_error
      ensure
        Thread.current[Microwave::ConvergeLogs::SHIPPER_THREAD_KEY] = nil
      end

      exploding = Object.new
      def exploding.to_s
        raise 'to_s failed'
      end
      expect { device.write(exploding) }.not_to raise_error

      device.write("kept\n")
      streamer.finish_run('success')

      lines = all_events(posts).select { |event| event[:kind] == 'log' }.map { |event| event[:line] }
      expect(lines).to eq(['kept'])
    end

    it 'bounds the queue and keeps the finish run event when full' do
      posts = []
      streamer = described_class.new(
        node_name: 'web-01',
        batch_interval_ms: 60_000,
        max_queue_events: 2,
        transport: capture_transport(posts)
      )

      streamer.start_run('run-full')
      5.times { |i| streamer.record_event(kind: 'log', line: "event-#{i + 1}") }
      expect(streamer.dropped_count).to eq(3)

      streamer.finish_run('success')

      events = all_events(posts)
      lines = events.select { |event| event[:kind] == 'log' }.map { |event| event[:line] }
      expect(lines).to eq(%w(event-1 event-2))
      expect(events.last[:kind]).to eq('run')
      expect(events.last[:status]).to eq('success')
    end

    it 'bounds finish_run when the transport is slow' do
      transport = lambda do |_payload|
        sleep 5
      end
      streamer = described_class.new(
        node_name: 'web-01',
        batch_interval_ms: 60_000,
        transport: transport
      )

      streamer.start_run('run-slow')
      streamer.record_event(kind: 'log', line: 'before finish')
      started = monotonic
      expect { streamer.finish_run('success') }.not_to raise_error
      elapsed = monotonic - started

      expect(elapsed).to be < 2.5
      expect(streamer.active?).to be(false)
    end

    it 'swallows transport failures and stops posting after three failed batches' do
      mutex = Mutex.new
      posts = 0
      transport = lambda do |_payload|
        mutex.synchronize { posts += 1 }
        raise StandardError, 'transport down'
      end
      streamer = described_class.new(
        node_name: 'web-01',
        batch_interval_ms: 60_000,
        max_batch_events: 1,
        transport: transport
      )

      expect { streamer.start_run('run-failures') }.not_to raise_error
      wait_until { mutex.synchronize { posts >= 1 } }

      3.times do |i|
        streamer.record_event(kind: 'log', line: "after-#{i}")
        wait_until { mutex.synchronize { posts >= [i + 2, 3].min } }
      end

      wait_until { mutex.synchronize { posts == 3 } }
      expect { streamer.finish_run('success') }.not_to raise_error
      sleep 0.05
      expect(mutex.synchronize { posts }).to eq(3)
    end

    it 'splits batches by max_batch_events' do
      posts = []
      streamer = described_class.new(
        node_name: 'web-01',
        batch_interval_ms: 60_000,
        max_batch_events: 2,
        transport: capture_transport(posts)
      )

      streamer.start_run('run-batch')
      # start_run queues the started event; four more events plus the finish
      # event make six queued events => three batches of two.
      4.times { |i| streamer.record_event(kind: 'log', line: "batch-#{i + 1}") }
      streamer.finish_run('success')

      expect(posts.length).to eq(3)
      posts.each { |payload| expect(payload['events'].length).to eq(2) }
      events = all_events(posts)
      expect(events.length).to eq(6)
      expect(events.map { |event| event[:kind] }).to eq(%w(run log log log log run))
      expect(events.first[:status]).to eq('started')
      expect(events.last[:status]).to eq('success')
    end
  end

  describe '.install!' do
    it 'registers the event handler and log device' do
      config = {
        chef_server_url: 'https://chef.example.com/organizations/acme',
        node_name: 'node-1',
        event_handlers: [],
        log_location: STDOUT,
      }
      stub_const('Chef', Module.new)
      stub_const('Chef::Config', config)

      streamer = described_class.install!

      expect(streamer).to be_a(Microwave::ConvergeLogs::Streamer)
      expect(Chef::Config[:event_handlers].length).to eq(1)
      expect(Chef::Config[:event_handlers].first).to be_a(Microwave::ConvergeLogs::EventHandler)
      logs = Array(Chef::Config[:log_location])
      expect(logs).to include(STDOUT)
      expect(logs.any?(Microwave::ConvergeLogs::LogDevice)).to be(true)
    end
  end
end
