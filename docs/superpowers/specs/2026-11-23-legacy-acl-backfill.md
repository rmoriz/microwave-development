# Legacy ACL backfill at startup

## Problem

Objects inherit their container's ACL when they are created (data bags,
cookbooks, artifacts, policies, policy groups, groups, nodes, environments,
roles, clients, containers) and the creator gets every permission on the new
object. Records written by builds that predate that rule have no ACL at all.

The visible break is clients: key authorization is ACL-based, so a client
created by an older build can no longer rotate its own key, and only the
superuser can manage it. Nodes written the same way cannot be updated by their
client, so a converge stops working.

## Behavior

A single idempotent startup pass repairs records that have **no ACE at all**:

- copy every actor and group ACE of the record's container onto the record;
  the container is `users` (global) for users, `organizations` (global) for
  organizations, `clients` for clients, and the matching container for
  containers, groups, nodes, roles, environments, data bags, cookbooks,
  cookbook artifacts, policies and policy groups;
- users and non-validator clients additionally get every permission on
  themselves, because that is what creation grants them;
- global groups have no container of their own; creation grants them every
  permission on themselves as a group ACE, so that is what the pass does;
- validators get no self-grant, matching the current creation path.

Records that already hold at least one ACE are left alone, so operator edits
(including a deliberately emptied permission bucket) survive restarts.

The sweep works in batches of 100 records, one transaction per batch, ordered
by authz id. That keeps the write lock short while a replica is serving, and
the order plus a PostgreSQL advisory transaction lock keep two passes that start
together from interleaving. Because the candidate list is read before the
batches, every record is checked for an ACE again inside its batch, so a record
that gained one in the meantime (another replica, an API write) is still left
alone.

A batch interrupted by a transient failure is retried as a whole, up to three
times: a deadlock, a serialization failure, a lock timeout, or a foreign key
that a concurrently deleted actor or organization just invalidated. The pass is
idempotent, so a retry only repeats work. `PostgresStore::migrate` uses the same
retry, because a replica that starts later re-runs the schema while the running
one writes.

A missing `authz_entities` row for the target is created first with the entity
type creation uses (`actor`, `group`, `container` or `object`); the ACL and
group-membership tables validate that type.

A failure is reported with the offending authz id and container, so a start
that aborts points at the bad row. Batches committed before the failing one stay
repaired and are not repeated by the next start.

The pass returns the number of records that gained an ACE (or whose lost
entity row was re-created), so a record whose container carries no ACE stays
unrepaired without being counted on every start. It runs after
`ensure_superuser` on every start and logs an info line only when it repaired
something.

The `users` container carries the `server-admins` grants that
`ensure_platform_acl` revokes from the superuser, so the pass revokes them
again for the configured superuser before it returns.

## Placement

- `AuthzRepository::backfill_inherited_acls` on the store contract, SQLite and
  PostgreSQL implementations.
- Called from `bin/microwave-server/src/main.rs` right after
  `bootstrap::ensure_superuser`.

## Tests

- A client without an ACL gets the container's ACEs and, when it is not a
  validator, all permissions on itself; a validator gets the container's ACEs
  and no self-grant.
- A node without an ACL becomes writable by the grant its container carries.
- A record with a partial ACL keeps exactly its existing ACEs.
- A second run repairs nothing.
- An organization without an ACL gets the `organizations` container's ACEs; a
  global group without an ACL gets all permissions on itself through group
  ACEs.
- A lost entity row is re-created with the type creation uses, so membership
  still works for a repaired group.
- A duplicate ACE (the container already names the target that the self-grant
  also covers) does not abort the pass.
- The configured superuser stays outside `server-admins` after the pass.
- PostgreSQL mirrors the client, organization/global-group and idempotency
  cases.

## Out of scope

- Rebuilding container ACLs themselves; `ensure_platform_acl` and the
  per-organization seeding own that.
- Removing or reconciling grants on records that do have an ACL.
