# Embedded-only: SQLite metadata, the in-process search and the local object
# store. No PostgreSQL, no OpenSearch, no Garage. The server resource is shared
# with the external layouts; only the rendered backend sections differ.

node.default['microwave']['install_type'] = 'embedded'
node.default['microwave']['object_store_backend'] = 'local'

include_recipe 'microwave::server'
