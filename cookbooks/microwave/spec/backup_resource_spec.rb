require_relative 'spec_helper'

describe 'microwave_backup' do
  let(:chef_run) do
    ChefSpec::SoloRunner.new(
      platform: 'debian',
      version: '13',
      step_into: ['microwave_backup']
    ).converge('microwave-test::backup')
  end

  it 'writes a consistent tar with the metadata and the private keys' do
    recipe = chef_run.bash('microwave-backup-sqlite')
    expect(recipe.code).to include('/usr/bin/microwave-ctl --config /etc/microwave/microwave.toml')
    expect(recipe.code).to include('backup --tar --include-private-keys')
    expect(recipe.code).to include('/var/backups/microwave-spec/pre-upgrade/')
    expect(recipe.code).to include('from=0.0.9')
    expect(recipe.code).to include('to=0.1.0')
    expect(recipe.code).to include('chmod 0600')
    expect(recipe.code).to include('cp /etc/microwave/microwave.toml')
    expect(recipe.sensitive).to be(true)
  end

  it 'keeps the configured number of snapshots' do
    expect(chef_run.bash('microwave-backup-sqlite').code).to include('tail -n +6')
  end

  it 'requires pg_dump for a PostgreSQL metadata store' do
    expect(chef_run.bash('microwave-backup-postgres').code).to include('command -v pg_dump')
  end

  it 'does not include Garage data in the snapshot' do
    code = chef_run.bash('microwave-backup-postgres').code
    expect(code).not_to include('/var/lib/garage')
    expect(code).not_to include('garage.toml')
    expect(code).to include('object_store_backend=garage')
  end
end
