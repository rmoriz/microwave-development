# `node['fqdn']` is nil on a bare Chef::Node (the attribute spec pins that), so
# the `to_s` is there for the nil case; cookstyle sees an attribute that is
# already a string.
# cookstyle:disable Chef/RedundantCode/OhaiAttributeToString
default['microwave']['bind'] = node['fqdn'].to_s.empty? ? node['hostname'] : node['fqdn']
# cookstyle:enable Chef/RedundantCode/OhaiAttributeToString
default['microwave']['public_url'] = nil
# `external` installs PostgreSQL and OpenSearch (the all-in-one and split
# layouts); `embedded` installs the server alone with SQLite, the in-process
# search and the local object store.
default['microwave']['install_type'] = 'external'
# Server package release. `latest` asks the GitHub API; pinning a version is
# the escape hatch and the way back after a rollback.
default['microwave']['version'] = 'latest'
default['microwave']['backup_enabled'] = true
default['microwave']['backup_dir'] = '/var/backups/microwave'
default['microwave']['backup_keep'] = 5
# The server package does not depend on the PostgreSQL client tools; a split
# server node gets postgresql-client-19 from PGDG for the backup and rollback.
default['microwave']['manage_pg_client'] = true
default['microwave']['database_name'] = 'microwave'
default['microwave']['database_user'] = 'microwave'
default['microwave']['database_host'] = nil
default['microwave']['database_port'] = 5432
default['microwave']['database_password'] = nil
default['microwave']['database_password_file'] = '/etc/microwave/db.password'
default['microwave']['ca_certs'] = []
default['microwave']['ca_cert_file'] = nil
default['microwave']['search_host'] = nil
default['microwave']['opensearch_heap'] = '1g'
default['microwave']['garage_version'] = '2.5.0'
default['microwave']['garage_capacity'] = '1G'
default['microwave']['garage_bucket'] = 'chef-cookbooks'
default['microwave']['garage_digests'] = {
  'x86_64' => '2ff667286217cd73ebcb1c03af993822365000441dfe31a80cb64c5189a9dea8',
  'aarch64' => '69b6040cef428b993500c17dd0d0c1240acf2f3f667b9b05ceba4b9660db4e8c',
}
# `garage_bucket` is the operator-facing knob; the store and the server read the
# shared name, which follows it unless the wrapper sets `object_store_bucket`.
default['microwave']['object_store_backend'] = 'local'
default['microwave']['object_store_bucket'] = lazy { node['microwave']['garage_bucket'] }
default['microwave']['object_store_region'] = 'garage'
default['microwave']['object_store_endpoint'] = nil
default['microwave']['object_store_host'] = nil
default['microwave']['object_store_path_style'] = true
default['microwave']['object_store_access_key_file'] = '/etc/microwave/garage.access_key'
default['microwave']['object_store_secret_key_file'] = '/etc/microwave/garage.secret_key'
default['microwave']['client_network'] = nil
default['microwave']['create_organization'] = false
# Live converge log streaming (`microwave::converge_logs`). `server_url` and
# `node_name` stay nil so the installed library resolves the client config
# defaults; `client_d_dir` nil falls back to `Chef::Config[:client_d_dir]`.
default['microwave']['converge_logs']['server_url'] = nil
default['microwave']['converge_logs']['node_name'] = nil
default['microwave']['converge_logs']['client_d_dir'] = nil
default['microwave']['converge_logs']['batch_interval_ms'] = 1000
default['microwave']['converge_logs']['max_batch_events'] = 200
default['microwave']['converge_logs']['max_batch_bytes'] = 65_536
default['microwave']['converge_logs']['max_queue_events'] = 5000
default['microwave']['converge_logs']['max_line_bytes'] = 8192
default['microwave']['converge_logs']['http_timeout_ms'] = 2000
