microwave_backup 'sqlite' do
  from_version '0.0.9'
  to_version '0.1.0'
  database_driver 'sqlite'
  object_store_backend 'local'
  backup_dir '/var/backups/microwave-spec'
  action :create
end

microwave_backup 'postgres' do
  from_version '0.0.9'
  to_version '0.1.0'
  database_driver 'postgres'
  object_store_backend 'garage'
  backup_dir '/var/backups/microwave-spec'
  action :create
end
