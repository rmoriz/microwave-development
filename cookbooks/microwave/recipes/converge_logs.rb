# Opt-in live converge log streaming. Installs the streamer library and a
# client.d drop-in that registers its event handler and log tee before the
# run starts. Nothing here depends on the server recipes; add the recipe to
# the run list of any node whose client should stream its converge logs.

converge_logs = node['microwave']['converge_logs']
client_d_dir =
  if converge_logs['client_d_dir'].to_s.empty?
    Chef::Config[:client_d_dir]
  else
    converge_logs['client_d_dir']
  end
if client_d_dir.to_s.empty?
  raise "microwave::converge_logs needs node['microwave']['converge_logs']['client_d_dir'] " \
        'or Chef::Config[:client_d_dir]'
end

directory '/usr/local/lib/microwave' do
  owner 'root'
  group 'root'
  mode '0755'
end

cookbook_file '/usr/local/lib/microwave/converge_logs.rb' do
  source 'converge_logs.rb'
  owner 'root'
  group 'root'
  mode '0644'
end

directory client_d_dir do
  owner 'root'
  group 'root'
  mode '0755'
end

template File.join(client_d_dir, '90-microwave-converge-logs.rb') do
  source 'converge_logs_client_d.rb.erb'
  owner 'root'
  group 'root'
  mode '0644'
  variables(
    server_url: converge_logs['server_url'],
    node_name: converge_logs['node_name'],
    batch_interval_ms: converge_logs['batch_interval_ms'],
    max_batch_events: converge_logs['max_batch_events'],
    max_batch_bytes: converge_logs['max_batch_bytes'],
    max_queue_events: converge_logs['max_queue_events'],
    max_line_bytes: converge_logs['max_line_bytes'],
    http_timeout_ms: converge_logs['http_timeout_ms']
  )
end
