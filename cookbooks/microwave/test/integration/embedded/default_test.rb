require_relative '../helpers'

# The embedded install type: SQLite, the in-process search and the local object
# store, with no PostgreSQL, OpenSearch or Garage resources on the node.
control 'microwave embedded services' do
  mw = Microwave.new(inspec)

  describe service('microwave-server') do
    it { should be_running }
    it { should be_enabled }
  end

  describe service('postgresql') do
    it { should_not be_running }
  end

  describe service('opensearch') do
    it { should_not be_running }
  end

  describe service('garage') do
    it { should_not be_running }
  end

  describe file('/etc/microwave/microwave.toml') do
    it { should exist }
    its('mode') { should cmp 0o640 }
    its('owner') { should eq 'root' }
    its('group') { should eq 'microwave' }
    its('content') { should include 'driver = "sqlite"' }
    its('content') { should include 'backend = "embedded"' }
    its('content') { should_not include 'url =' }
    its('content') { should_not include 'driver = "postgres"' }
  end

  describe file('/etc/systemd/system/microwave-server.service.d/ordering.conf') do
    it { should_not exist }
  end

  describe file('/var/lib/microwave/microwave.db') do
    it { should exist }
  end

  describe 'the status endpoint' do
    body, code = mw.status

    it('answers 200') { expect(code).to eq 200 }
    it('reports every dependency healthy') do
      report = JSON.parse(body)
      expect(report['status']).to eq 'pong'
      expect(report['upstreams'].keys).to contain_exactly('chef_sql', 'bookshelf', 'chef_index')
      expect(report['upstreams'].values).to all(eq 'pong')
    end
  end
end
