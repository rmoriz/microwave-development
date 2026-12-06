require_relative 'spec_helper'

describe 'microwave_server upgrade backup' do
  include_context 'release api'

  def converge(installed)
    allow(Microwave::Upgrade).to receive(:installed_version).and_return(installed)

    ChefSpec::SoloRunner.new(
      platform: 'debian',
      version: '13',
      step_into: ['microwave_server']
    ) do |node|
      node.name('chef.example.com')
      node.automatic['fqdn'] = 'chef.example.com'
      node.automatic['kernel']['machine'] = 'x86_64'
    end.converge('microwave-test::server')
  end

  it 'snapshots before installing a different package version' do
    run = converge('0.0.9')
    backup = run.find_resource('microwave_backup', 'pre-upgrade')

    expect(backup).not_to be_nil
    expect(backup.from_version).to eq('0.0.9')
    expect(backup.to_version).to eq('0.1.0')
    expect(backup.database_driver).to eq('postgres')

    resources = run.resource_collection.all_resources
    dpkg = run.find_resource('dpkg_package', '/var/cache/microwave/microwave-server_0.1.0_amd64.deb')
    expect(resources.index(backup)).to be < resources.index(dpkg)
  end

  it 'does not snapshot when the installed version is already declared' do
    run = converge('0.1.0')
    expect(run.find_resource('microwave_backup', 'pre-upgrade')).to be_nil
  end

  it 'does not snapshot on a fresh install' do
    run = converge('')
    expect(run.find_resource('microwave_backup', 'pre-upgrade')).to be_nil
  end

  it 'checks the service after the package install' do
    run = converge('0.0.9')
    expect(run).to run_bash('microwave-server-health-check')
  end

  it 'renders the rollback script with the mask/downgrade/restore sequence' do
    run = converge('0.1.0')
    expect(run).to render_file('/usr/local/sbin/microwave-rollback')
      .with_content(%r{config_path='/etc/microwave/microwave.toml'})
      .with_content(/systemctl mask/)
      .with_content(/dpkg -i --force-confold/)
      .with_content(/--restore-private-keys --yes/)
      .with_content(/chown -R microwave:microwave/)
      .with_content(/status_ok/)
  end

  it 'refuses a downgrade' do
    expect { converge('0.2.0') }.to raise_error(RuntimeError, /downgrade/)
  end

  it 'refuses to install while a failed-upgrade marker exists' do
    allow(Microwave::Upgrade).to receive(:marker_state).and_return(:rollback_required)
    expect { converge('0.1.0') }.to raise_error(RuntimeError, /marked as failed/)
  end

  it 'refuses to install while a rollback marker names another version' do
    allow(Microwave::Upgrade).to receive(:marker_state).and_return(:rollback_active)
    expect { converge('0.1.0') }.to raise_error(RuntimeError, /rollback is active/)
  end

  it 'clears the rollback marker once the installed version is declared' do
    allow(Microwave::Upgrade).to receive(:marker_state).and_return(:clear_active)
    run = converge('0.1.0')
    expect(run).to delete_file('/var/backups/microwave/ROLLBACK_ACTIVE')
  end
end
