unified_mode true

description 'Installs the Microwave Server package, its configuration and its service'

property :database_url, String
property :search_url, String
property :bind, String, default: lazy { node['microwave']['bind'] }
property :public_url, String
property :version, String, default: lazy { node['microwave']['version'] || 'latest' }, regex: /\A(latest|\d+\.\d+\.\d+)\z/
# `external` renders PostgreSQL and OpenSearch; `embedded` renders SQLite, the
# in-process search and the local object store and takes neither URL.
property :install_type, String, default: lazy { node['microwave']['install_type'] || 'external' }, equal_to: %w(external embedded)
property :backup_enabled, [true, false], default: lazy { node['microwave']['backup_enabled'] != false }
property :backup_dir, String, default: lazy { node['microwave']['backup_dir'] || '/var/backups/microwave' }
property :backup_keep, Integer, default: lazy { node['microwave']['backup_keep'] || 5 }
property :manage_pg_client, [true, false], default: lazy { node['microwave']['manage_pg_client'] != false }
property :ca_certs, Array, default: []
# The attributes are wired by the recipes; the fallbacks keep the resource
# usable on its own and match the attribute defaults. The reads go through
# `node['microwave'][key]`, not `.fetch` on the mash: `[]` resolves a lazy
# attribute, `fetch` hands the raw evaluator to the property validation.
property :object_store_backend, String, default: lazy { node['microwave']['object_store_backend'] || 'local' }, equal_to: %w(local s3 garage)
property :object_store_bucket, String, default: lazy { node['microwave']['object_store_bucket'] || 'chef-cookbooks' }
property :object_store_endpoint, String
property :object_store_region, String, default: lazy { node['microwave']['object_store_region'] || 'garage' }
property :object_store_path_style, [true, false],
         default: lazy { node['microwave']['object_store_path_style'].nil? || node['microwave']['object_store_path_style'] }
property :object_store_access_key_file, String
property :object_store_secret_key_file, String

action :install do
  embedded = new_resource.install_type == 'embedded'
  config_path = '/etc/microwave/microwave.toml'
  data_dir = '/var/lib/microwave'

  if embedded
    raise 'install_type embedded does not take a database_url' unless new_resource.database_url.to_s.empty?
    raise 'install_type embedded does not take a search_url' unless new_resource.search_url.to_s.empty?
    raise 'install_type embedded requires object_store_backend local' unless new_resource.object_store_backend == 'local'
  else
    # The URLs are optional so `:disable` and `:enable` work without them. An
    # external install still needs both, and fails before the release lookup
    # reaches the network.
    raise 'database_url is required to install the server' if new_resource.database_url.to_s.empty?
    raise 'search_url is required to install the server' if new_resource.search_url.to_s.empty?
  end

  # The local backend needs nothing else. A remote one needs every connection
  # detail and both keys before the release lookup reaches the network. The
  # keys are read here, so a local install neither touches the files nor fails
  # when they are absent.
  object_store = {
    backend: new_resource.object_store_backend,
    bucket: new_resource.object_store_bucket,
    endpoint: new_resource.object_store_endpoint,
    region: new_resource.object_store_region,
    path_style: new_resource.object_store_path_style,
  }

  unless object_store[:backend] == 'local'
    # The key file properties follow the naming of the values they carry.
    object_store[:access_key_file] = new_resource.object_store_access_key_file
    object_store[:secret_key_file] = new_resource.object_store_secret_key_file

    { endpoint: object_store[:endpoint],
      bucket: object_store[:bucket],
      region: object_store[:region],
      access_key_file: object_store[:access_key_file],
      secret_key_file: object_store[:secret_key_file] }.each do |name, value|
      raise "object_store_#{name} is required for the #{object_store[:backend]} backend" if value.to_s.empty?
    end

    { access_key: object_store[:access_key_file],
      secret_key: object_store[:secret_key_file] }.each do |name, path|
      # A truncated key file passes a mere readability check and then fails
      # every S3 call with an opaque 403, so a blank value is rejected here too.
      object_store[name] =
        begin
          value = ::File.read(path).strip
          raise "object_store_#{name}_file #{path} is empty" if value.empty?

          value
        rescue SystemCallError => e
          raise "object_store_#{name}_file #{path} is not readable: #{e.message}"
        end
    end
  end

  release = Microwave::Release.asset(version: new_resource.version, arch: node['kernel']['machine'])
  package_path = ::File.join('/var/cache/microwave', release[:name])
  desired_version = Microwave::Upgrade.version_from_asset(release[:name])
  raise "cannot read a version from #{release[:name]}" if desired_version.to_s.empty?

  installed_version = Microwave::Upgrade.installed_version
  upgrade = !installed_version.empty? &&
            Microwave::Upgrade.normalize(installed_version) != Microwave::Upgrade.normalize(desired_version)

  marker_state = Microwave::Upgrade.marker_state(new_resource.backup_dir, desired_version, installed_version)
  case marker_state
  when :rollback_required
    raise <<~MSG
      The last Microwave upgrade is marked as failed (#{new_resource.backup_dir}/ROLLBACK_REQUIRED).
      Run `sudo /usr/local/sbin/microwave-rollback` first.
    MSG
  when :rollback_active
    raise <<~MSG
      A rollback is active: #{new_resource.backup_dir}/ROLLBACK_ACTIVE names
      #{Microwave::Upgrade.read_marker(::File.join(new_resource.backup_dir, 'ROLLBACK_ACTIVE'))},
      the declared version is #{desired_version}. Pin node['microwave']['version'] to the
      rolled-back version or remove the marker.
    MSG
  end

  if upgrade && Microwave::Upgrade.downgrade?(desired_version, installed_version)
    raise <<~MSG
      A downgrade from #{installed_version} to #{desired_version} is not supported:
      Microwave migrates the database forward only. Run
      `sudo /usr/local/sbin/microwave-rollback` first.
    MSG
  end

  # The server package may be a different version than the one on disk; the
  # pre-upgrade snapshot is taken with the installed CLI, before dpkg replaces
  # it. A fresh install has nothing to back up.
  if !embedded && new_resource.backup_enabled && new_resource.manage_pg_client
    # The server package does not depend on the PostgreSQL client tools, and a
    # split server node has no local PostgreSQL. Install the matching client
    # for `pg_dump`/`pg_restore`. The all-in-one node already configured the
    # PGDG source in microwave_postgresql; adding a second source line for the
    # same URI with a different keyring is rejected by apt 3, so reuse it.
    pgdg_configured = ::File.exist?('/etc/apt/sources.list.d/pgdg.list') &&
                      ::File.exist?('/etc/apt/keyrings/pgdg.asc')

    unless pgdg_configured
      directory '/etc/apt/keyrings' do
        owner 'root'
        group 'root'
        mode '0755'
      end

      cookbook_file '/etc/apt/keyrings/pgdg.asc' do
        source 'pgdg.asc'
        cookbook 'microwave'
        owner 'root'
        group 'root'
        mode '0644'
        sensitive false
      end

      apt_repository 'pgdg' do
        uri 'https://apt.postgresql.org/pub/repos/apt'
        distribution 'trixie-pgdg'
        components %w(main 19)
        signed_by '/etc/apt/keyrings/pgdg.asc'
        sensitive false
      end
    end

    apt_preference 'postgresql-client-19' do
      pin 'version 19*'
      pin_priority '600'
      sensitive false
    end

    apt_package 'postgresql-client-19'
  end

  # The package cache keeps the old .deb the rollback script falls back to.
  execute 'apt-get update' do # cookstyle:disable Chef/Modernize/ExecuteAptUpdate
    not_if 'apt-cache show logrotate >/dev/null 2>&1'
  end

  apt_package 'logrotate'

  directory '/var/cache/microwave' do
    owner 'root'
    group 'root'
    mode '0755'
  end

  if upgrade && new_resource.backup_enabled
    microwave_backup 'pre-upgrade' do
      config_path config_path
      data_dir data_dir
      backup_dir new_resource.backup_dir
      keep new_resource.backup_keep
      database_driver embedded ? 'sqlite' : 'postgres'
      object_store_backend new_resource.object_store_backend
      from_version Microwave::Upgrade.normalize(installed_version)
      to_version desired_version
      action :create
    end
  end

  remote_file package_path do
    source release[:url]
    checksum release[:sha256]
    mode '0644'
    notifies :install, "dpkg_package[#{package_path}]", :immediately
  end

  # The package's postinst starts an already-running unit as a no-op; without
  # this immediate restart the old process would keep the old binary and the
  # health check below would validate the wrong process.
  dpkg_package package_path do
    options '--force-confold'
    notifies :restart, 'service[microwave-server]', :immediately
  end

  directory Microwave::TLS.ca_dir do
    owner 'root'
    group 'root'
    mode '0755'
  end

  new_resource.ca_certs.each_with_index do |pem, index|
    file "/usr/local/share/ca-certificates/microwave-backend-#{index + 1}.crt" do
      content pem
      owner 'root'
      group 'root'
      mode '0644'
      notifies :run, 'execute[update-ca-certificates]', :delayed
    end
  end

  execute 'update-ca-certificates' do
    action :nothing
  end

  template config_path do
    source 'microwave.toml.erb'
    cookbook 'microwave'
    owner 'root'
    group 'microwave'
    mode '0640'
    # The rendered URL carries the database password.
    sensitive true
    variables(
      bind: new_resource.bind,
      public_url: new_resource.public_url,
      database_driver: embedded ? 'sqlite' : 'postgres',
      database_url: new_resource.database_url,
      search_backend: embedded ? 'embedded' : 'opensearch',
      search_url: new_resource.search_url,
      object_store: object_store
    )
    # The restart has to happen before the health check below; a delayed
    # restart would leave the check looking at the previous process.
    notifies :restart, 'service[microwave-server]', :immediately
  end

  template '/usr/local/sbin/microwave-rollback' do
    source 'microwave_rollback.erb'
    cookbook 'microwave'
    owner 'root'
    group 'root'
    mode '0700'
    variables(
      config_path: config_path,
      data_dir: data_dir,
      backup_dir: new_resource.backup_dir,
      service: 'microwave-server',
      package: 'microwave-server',
      arch: Microwave::Upgrade.deb_arch(node['kernel']['machine']),
      cache_dir: '/var/cache/microwave',
      database_driver: embedded ? 'sqlite' : 'postgres',
      repo: 'rmoriz/microwave-development'
    )
  end

  if embedded
    # An embedded install has no PostgreSQL or OpenSearch unit to order after.
    file '/etc/systemd/system/microwave-server.service.d/ordering.conf' do
      action :delete
      notifies :run, 'execute[systemctl daemon-reload server]', :immediately
    end
  else
    directory '/etc/systemd/system/microwave-server.service.d' do
      owner 'root'
      group 'root'
      mode '0755'
    end

    template '/etc/systemd/system/microwave-server.service.d/ordering.conf' do
      source 'microwave-server.service.d/ordering.conf.erb'
      cookbook 'microwave'
      owner 'root'
      group 'root'
      mode '0644'
      notifies :run, 'execute[systemctl daemon-reload server]', :immediately
      notifies :restart, 'service[microwave-server]', :delayed
    end
  end

  # The name carries the unit, the command does not: `systemctl daemon-reload`
  # takes no operand. In the all-in-one layout the OpenSearch resource declares
  # its own reload, and two clones under one name would let Chef pick either
  # copy and drop the other's attributes and notification.
  execute 'systemctl daemon-reload server' do
    command 'systemctl daemon-reload'
    action :nothing
    # A container without systemd starts the binary directly; calling systemctl
    # there would fail even though the drop-in file was written.
    only_if { ::File.exist?('/run/systemd/system') }
  end

  directory Microwave::Disabled::DIR do
    owner 'root'
    group 'root'
    mode '0755'
  end

  service 'microwave-server' do
    action %i(enable start)
    not_if { Microwave::Disabled.marked?('microwave-server') }
  end

  # A failed start after an upgrade must not disappear on the next converge.
  # The marker is written only when a pre-upgrade snapshot exists; the rollback
  # script removes it. The check is declared only on the transition converge:
  # a `bash` resource always reports an update, and a healthy converged node
  # must stay change-free.
  rollback_snapshot = upgrade && new_resource.backup_enabled
  if upgrade
    bash 'microwave-server-health-check' do
      code <<~SH
        set -euo pipefail
        bind='#{new_resource.bind}'
        host=${bind%:*}
        port=${bind##*:}
        [ "$host" = "0.0.0.0" ] && host=127.0.0.1
        [ "$host" = "::" ] && host='[::1]'

        # `microwave-ctl status` opens the database read-only; it stays green
        # when the server itself cannot write. Probe the listener instead.
        status_ok() {
          local line
          exec 3<>"/dev/tcp/$host/$port" 2>/dev/null || return 1
          printf 'GET /_status HTTP/1.0\r\nHost: %s\r\n\r\n' "$host" >&3 || return 1
          IFS= read -r line <&3 || true
          exec 3<&- 3>&-
          case "$line" in *" 200 "*) return 0 ;; *) return 1 ;; esac
        }

        for _ in $(seq 1 30); do
          if [ -d /run/systemd/system ]; then
            active=$(systemctl is-active --quiet microwave-server && echo 1 || echo 0)
          else
            active=$(pgrep -f 'microwave-server serve' >/dev/null && echo 1 || echo 0)
          fi
          if [ "$active" = "1" ] &&
            /usr/bin/microwave-ctl --config #{config_path} status 2>/dev/null |
              grep -q 'database_readable: true' &&
            status_ok; then
            sleep 2
            if [ -d /run/systemd/system ]; then
              active=$(systemctl is-active --quiet microwave-server && echo 1 || echo 0)
            else
              active=$(pgrep -f 'microwave-server serve' >/dev/null && echo 1 || echo 0)
            fi
            [ "$active" = "1" ] && status_ok && exit 0
          fi
          sleep 2
        done
        if [ "#{rollback_snapshot}" = "true" ]; then
          install -d -m 0700 #{new_resource.backup_dir}
          printf '%s\\n' '#{desired_version}' > #{new_resource.backup_dir}/ROLLBACK_REQUIRED
          chmod 0600 #{new_resource.backup_dir}/ROLLBACK_REQUIRED
        fi
        journalctl -u microwave-server -n 50 --no-pager 2>/dev/null || true
        echo "Microwave did not become healthy; run: sudo /usr/local/sbin/microwave-rollback" >&2
        exit 1
      SH
      not_if { Microwave::Disabled.marked?('microwave-server') }
    end
  end

  if marker_state == :clear_active
    file ::File.join(new_resource.backup_dir, 'ROLLBACK_ACTIVE') do
      action :delete
    end
  end
end

action :disable do
  directory Microwave::Disabled::DIR do
    owner 'root'
    group 'root'
    mode '0755'
  end

  file Microwave::Disabled.marker('microwave-server') do
    content "disabled by microwave::disable\n"
    owner 'root'
    group 'root'
    mode '0644'
  end

  service 'microwave-server' do
    action %i(stop disable)
    only_if { Microwave::Disabled.unit?('microwave-server') }
  end
end

action :enable do
  file Microwave::Disabled.marker('microwave-server') do
    action :delete
  end

  service 'microwave-server' do
    action %i(enable start)
    only_if { Microwave::Disabled.unit?('microwave-server') }
  end
end
