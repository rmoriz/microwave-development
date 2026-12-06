unified_mode true

description 'Backs up Microwave metadata, the local bookshelf and the private keys'

# The backup covers what `microwave-ctl backup` writes: metadata (SQLite
# VACUUM INTO or pg_dump), the local bookshelf and the private key material.
# A Garage or S3 object store is deliberately not part of it; those blobs live
# outside the data directory and need their own protection.
property :config_path, String, default: '/etc/microwave/microwave.toml'
property :data_dir, String, default: '/var/lib/microwave'
property :backup_dir, String, default: lazy { node['microwave']['backup_dir'] || '/var/backups/microwave' }
property :keep, Integer, default: lazy { node['microwave']['backup_keep'] || 5 }
property :database_driver, String, default: 'sqlite', equal_to: %w(sqlite postgres)
property :object_store_backend, String, default: lazy { node['microwave']['object_store_backend'] || 'local' }
property :from_version, String, default: ''
property :to_version, String, default: ''
property :ctl, String, default: '/usr/bin/microwave-ctl'

action :create do
  require 'time'

  now = Time.now.utc
  from = new_resource.from_version
  to = new_resource.to_version
  stamp = now.strftime('%Y%m%dT%H%M%SZ')
  basename = "#{stamp}-#{Microwave::Upgrade.filename_version(from)}-to-#{Microwave::Upgrade.filename_version(to)}"
  dest = ::File.join(new_resource.backup_dir, 'pre-upgrade', "#{basename}.tar")
  meta = "#{dest}.meta"
  config_copy = "#{dest}.toml"

  if new_resource.object_store_backend != 'local'
    Chef::Log.warn(
      "microwave_backup: object store backend '#{new_resource.object_store_backend}' is not included in the " \
      'backup; only the metadata, the private keys and a local bookshelf are captured'
    )
  end

  bash "microwave-backup-#{new_resource.name}" do
    code <<~SH
      set -euo pipefail
      umask 077
      install -d -m 0700 "#{new_resource.backup_dir}" "#{::File.dirname(dest)}"

      if [ "#{new_resource.database_driver}" = "postgres" ]; then
        command -v pg_dump >/dev/null 2>&1 ||
          { echo "pg_dump is missing; install the PostgreSQL client tools" >&2; exit 1; }
      fi

      #{new_resource.ctl} --config #{new_resource.config_path} \
        backup --tar --include-private-keys "#{dest}"

      [ -s "#{dest}" ] || { echo "backup is empty: #{dest}" >&2; exit 1; }
      chmod 0600 "#{dest}"

      cat > "#{meta}" <<EOF
      from=#{from}
      to=#{to}
      created=#{now.iso8601}
      database_driver=#{new_resource.database_driver}
      object_store_backend=#{new_resource.object_store_backend}
      package=microwave-server
      EOF
      chmod 0600 "#{meta}"

      cp #{new_resource.config_path} "#{config_copy}"
      chmod 0600 "#{config_copy}"

      ls -1t "#{new_resource.backup_dir}/pre-upgrade/"*.tar 2>/dev/null \
        | tail -n +#{new_resource.keep + 1} \
        | while read -r old; do rm -f "$old" "$old.meta" "$old.toml"; done
    SH

    only_if do
      if new_resource.database_driver == 'sqlite'
        ::File.exist?(::File.join(new_resource.data_dir, 'microwave.db'))
      else
        true
      end
    end
    sensitive true
  end
end
