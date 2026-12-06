require_relative 'spec_helper'

describe 'microwave::embedded' do
  include_context 'release api'

  let(:chef_run) do
    ChefSpec::SoloRunner.new(
      platform: 'debian',
      version: '13',
      step_into: ['microwave_server']
    ) do |node|
      node.name('chef.example.com')
      node.automatic['fqdn'] = 'chef.example.com'
      node.automatic['ipaddress'] = '192.0.2.10'
      node.automatic['kernel']['machine'] = 'x86_64'
    end.converge('microwave::embedded')
  end

  it 'does not declare PostgreSQL, OpenSearch or Garage' do
    names = chef_run.resource_collection.all_resources.map(&:resource_name)
    expect(names).not_to include(:microwave_postgresql, :microwave_opensearch, :microwave_garage)
  end

  it 'installs the server with SQLite and the embedded search' do
    server = chef_run.microwave_server('default')
    expect(server.install_type).to eq('embedded')
    expect(server.database_url).to be_nil
    expect(server.search_url).to be_nil
    expect(server.object_store_backend).to eq('local')

    expect(chef_run).to render_file('/etc/microwave/microwave.toml')
      .with_content(/^\[database\]\ndriver = "sqlite"\n\n\[search\]\nbackend = "embedded"$/)
    expect(chef_run).not_to render_file('/etc/microwave/microwave.toml').with_content(/^url = /)
  end

  it 'removes the backend ordering drop-in' do
    expect(chef_run).to delete_file('/etc/systemd/system/microwave-server.service.d/ordering.conf')
    expect(chef_run.find_resource('template', '/etc/systemd/system/microwave-server.service.d/ordering.conf')).to be_nil
  end

  it 'still enables and starts the service' do
    expect(chef_run).to enable_service('microwave-server')
    expect(chef_run).to start_service('microwave-server')
  end
end
