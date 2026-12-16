require_relative 'spec_helper'

describe 'microwave::converge_logs' do
  let(:chef_run) do
    ChefSpec::SoloRunner.new(platform: 'debian', version: '13') do |node|
      node.normal['microwave']['converge_logs']['client_d_dir'] = '/etc/cinc/client.d'
    end.converge('microwave::converge_logs')
  end

  it 'installs the library and renders the client.d drop-in with defaults' do
    expect(chef_run).to create_directory('/usr/local/lib/microwave')
    expect(chef_run).to create_cookbook_file('/usr/local/lib/microwave/converge_logs.rb')
    expect(chef_run).to create_directory('/etc/cinc/client.d')
    expect(chef_run).to render_file('/etc/cinc/client.d/90-microwave-converge-logs.rb')
      .with_content(/Microwave::ConvergeLogs\.install!/)
      .with_content(/batch_interval_ms: 1000/)
      .with_content(/max_batch_events: 200/)
      .with_content(/server_url: nil/)
  end

  context 'when server and tuning overrides are set' do
    let(:chef_run) do
      ChefSpec::SoloRunner.new(platform: 'debian', version: '13') do |node|
        node.normal['microwave']['converge_logs']['client_d_dir'] = '/etc/cinc/client.d'
        node.normal['microwave']['converge_logs']['server_url'] = 'https://microwave.example.com'
        node.normal['microwave']['converge_logs']['node_name'] = 'web-01'
        node.normal['microwave']['converge_logs']['batch_interval_ms'] = 250
        node.normal['microwave']['converge_logs']['max_batch_events'] = 50
        node.normal['microwave']['converge_logs']['max_batch_bytes'] = 4096
        node.normal['microwave']['converge_logs']['max_queue_events'] = 100
        node.normal['microwave']['converge_logs']['max_line_bytes'] = 1024
        node.normal['microwave']['converge_logs']['http_timeout_ms'] = 750
      end.converge('microwave::converge_logs')
    end

    it 'renders the overrides' do
      expect(chef_run).to render_file('/etc/cinc/client.d/90-microwave-converge-logs.rb')
        .with_content(%r{require '/usr/local/lib/microwave/converge_logs'})
        .with_content(%r{server_url: "https://microwave\.example\.com"})
        .with_content(/node_name: "web-01"/)
        .with_content(/batch_interval_ms: 250/)
        .with_content(/max_batch_events: 50/)
        .with_content(/max_batch_bytes: 4096/)
        .with_content(/max_queue_events: 100/)
        .with_content(/max_line_bytes: 1024/)
        .with_content(/http_timeout_ms: 750/)
    end
  end

  context 'when client_d_dir is nil' do
    let(:chef_run) do
      allow(Chef::Config).to receive(:[]).and_call_original
      allow(Chef::Config).to receive(:[]).with(:client_d_dir).and_return('/etc/cinc/client.d')

      ChefSpec::SoloRunner.new(platform: 'debian', version: '13')
                          .converge('microwave::converge_logs')
    end

    it 'renders the drop-in under Chef::Config[:client_d_dir]' do
      expect(chef_run).to create_directory('/etc/cinc/client.d')
      expect(chef_run).to render_file('/etc/cinc/client.d/90-microwave-converge-logs.rb')
        .with_content(/Microwave::ConvergeLogs\.install!/)
    end
  end

  context 'when no client_d_dir can be resolved' do
    it 'raises' do
      allow(Chef::Config).to receive(:[]).and_call_original
      allow(Chef::Config).to receive(:[]).with(:client_d_dir).and_return(nil)

      expect do
        ChefSpec::SoloRunner.new(platform: 'debian', version: '13')
                            .converge('microwave::converge_logs')
      end.to raise_error(RuntimeError, /client_d_dir/)
    end
  end
end
