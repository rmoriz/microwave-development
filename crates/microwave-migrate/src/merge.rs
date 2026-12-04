//! Natural-key reconciliation for importing a snapshot into a populated store.
//!
//! Both migration importers derive deterministic ids, but from different id
//! scopes: a `from-api` snapshot and a knife backup describe the same natural
//! objects with different ids. The store keys most objects by
//! `(organization, name)`, so importing the second snapshot unchanged fails.
//!
//! This module rewrites the incoming snapshot to reuse the target's ids and
//! authz ids for every matching natural key. Target rows are never modified or
//! deleted; only `incoming` is changed.

use microwave_store::{NamedObjectRow, StoreSnapshot};
use std::collections::HashMap;

/// Counts from a merge, used by tests and diagnostics.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MergeSummary {
    /// Organizations whose incoming id differed from the target id.
    pub renamed_orgs: usize,
    /// Named rows that reused a target id.
    pub reused_rows: usize,
    /// Versioned children or link rows that reused a target id.
    pub reused_children: usize,
}

#[derive(Default)]
struct Index {
    orgs: HashMap<String, (String, String)>,
    clients: HashMap<(String, String), (String, String)>,
    containers: HashMap<(String, String), (String, String)>,
    groups: HashMap<(String, String), (String, String)>,
    nodes: HashMap<(String, String), (String, String)>,
    roles: HashMap<(String, String), (String, String)>,
    environments: HashMap<(String, String), (String, String)>,
    data_bags: HashMap<(String, String), (String, String)>,
    cookbooks: HashMap<(String, String), (i64, String)>,
    policies: HashMap<(String, String), (String, String)>,
    policy_groups: HashMap<(String, String), (String, String)>,
    cookbook_artifacts: HashMap<(String, String), (i64, String)>,
}

impl Index {
    fn build(existing: &StoreSnapshot) -> Self {
        let mut index = Self::default();
        for row in &existing.orgs {
            index
                .orgs
                .insert(row.name.clone(), (row.id.clone(), row.authz_id.clone()));
        }
        for row in &existing.clients {
            index.clients.insert(
                (row.org_id.clone(), row.name.clone()),
                (row.id.clone(), row.authz_id.clone()),
            );
        }
        for row in &existing.containers {
            index.containers.insert(
                (row.org_id.clone(), row.name.clone()),
                (row.id.clone(), row.authz_id.clone()),
            );
        }
        for row in &existing.groups {
            index.groups.insert(
                (row.org_id.clone(), row.name.clone()),
                (row.id.clone(), row.authz_id.clone()),
            );
        }
        for row in &existing.nodes {
            index.nodes.insert(
                (row.org_id.clone(), row.name.clone()),
                (row.id.clone(), row.authz_id.clone()),
            );
        }
        for (collection, target) in [
            (&existing.roles, &mut index.roles),
            (&existing.environments, &mut index.environments),
            (&existing.data_bags, &mut index.data_bags),
        ] {
            for row in collection {
                target.insert(
                    (row.org_id.clone(), row.name.clone()),
                    (row.id.clone(), row.authz_id.clone()),
                );
            }
        }
        for row in &existing.cookbooks {
            index.cookbooks.insert(
                (row.org_id.clone(), row.name.clone()),
                (row.id, row.authz_id.clone()),
            );
        }
        for row in &existing.policies {
            index.policies.insert(
                (row.org_id.clone(), row.name.clone()),
                (row.id.clone(), row.authz_id.clone()),
            );
        }
        for row in &existing.policy_groups {
            index.policy_groups.insert(
                (row.org_id.clone(), row.name.clone()),
                (row.id.clone(), row.authz_id.clone()),
            );
        }
        for row in &existing.cookbook_artifacts {
            index.cookbook_artifacts.insert(
                (row.org_id.clone(), row.name.clone()),
                (row.id, row.authz_id.clone()),
            );
        }
        index
    }
}

#[derive(Default)]
struct Replacements {
    ids: HashMap<String, String>,
    authz: HashMap<String, String>,
}

impl Replacements {
    fn remember_id(&mut self, old: &str, new: &str) {
        if old != new {
            self.ids.insert(old.to_string(), new.to_string());
        }
    }

    fn remember_authz(&mut self, old: &str, new: &str) {
        if old != new {
            self.authz.insert(old.to_string(), new.to_string());
        }
    }

    fn map_id(&self, value: &mut String) {
        if let Some(replacement) = self.ids.get(value) {
            *value = replacement.clone();
        }
    }

    fn map_authz(&self, value: &mut String) {
        if let Some(replacement) = self.authz.get(value) {
            *value = replacement.clone();
        }
    }
}

/// Rewrite `incoming` to reuse the natural-key ids and authz ids of `existing`.
pub fn merge_snapshot_into(existing: &StoreSnapshot, incoming: &mut StoreSnapshot) -> MergeSummary {
    let index = Index::build(existing);
    let mut replacements = Replacements::default();
    let mut summary = MergeSummary::default();

    let mut org_ids: HashMap<String, String> = HashMap::new();
    for row in &mut incoming.orgs {
        let Some((id, authz_id)) = index.orgs.get(&row.name) else {
            continue;
        };
        if row.id != *id {
            org_ids.insert(row.id.clone(), id.clone());
            summary.renamed_orgs += 1;
        }
        replacements.remember_id(&row.id, id);
        replacements.remember_authz(&row.authz_id, authz_id);
        row.id = id.clone();
        row.authz_id = authz_id.clone();
        summary.reused_rows += 1;
    }
    rewrite_org_ids(incoming, &org_ids);

    for row in &mut incoming.clients {
        if let Some((id, authz_id)) = index.clients.get(&(row.org_id.clone(), row.name.clone())) {
            replacements.remember_id(&row.id, id);
            replacements.remember_authz(&row.authz_id, authz_id);
            row.id = id.clone();
            row.authz_id = authz_id.clone();
            summary.reused_rows += 1;
        }
    }
    for row in &mut incoming.containers {
        if let Some((id, authz_id)) = index
            .containers
            .get(&(row.org_id.clone(), row.name.clone()))
        {
            replacements.remember_id(&row.id, id);
            replacements.remember_authz(&row.authz_id, authz_id);
            row.id = id.clone();
            row.authz_id = authz_id.clone();
            summary.reused_rows += 1;
        }
    }
    for row in &mut incoming.groups {
        if let Some((id, authz_id)) = index.groups.get(&(row.org_id.clone(), row.name.clone())) {
            replacements.remember_id(&row.id, id);
            replacements.remember_authz(&row.authz_id, authz_id);
            row.id = id.clone();
            row.authz_id = authz_id.clone();
            summary.reused_rows += 1;
        }
    }
    for row in &mut incoming.nodes {
        if let Some((id, authz_id)) = index.nodes.get(&(row.org_id.clone(), row.name.clone())) {
            replacements.remember_id(&row.id, id);
            replacements.remember_authz(&row.authz_id, authz_id);
            row.id = id.clone();
            row.authz_id = authz_id.clone();
            summary.reused_rows += 1;
        }
    }
    rewrite_named(
        &mut incoming.roles,
        &index.roles,
        &mut replacements,
        &mut summary,
    );
    rewrite_named(
        &mut incoming.environments,
        &index.environments,
        &mut replacements,
        &mut summary,
    );
    rewrite_named(
        &mut incoming.data_bags,
        &index.data_bags,
        &mut replacements,
        &mut summary,
    );
    for row in &mut incoming.cookbooks {
        if let Some((id, authz_id)) = index.cookbooks.get(&(row.org_id.clone(), row.name.clone())) {
            replacements.remember_id(&row.id.to_string(), &id.to_string());
            replacements.remember_authz(&row.authz_id, authz_id);
            row.id = *id;
            row.authz_id = authz_id.clone();
            summary.reused_rows += 1;
        }
    }
    for row in &mut incoming.policies {
        if let Some((id, authz_id)) = index.policies.get(&(row.org_id.clone(), row.name.clone())) {
            replacements.remember_id(&row.id, id);
            replacements.remember_authz(&row.authz_id, authz_id);
            row.id = id.clone();
            row.authz_id = authz_id.clone();
            summary.reused_rows += 1;
        }
    }
    for row in &mut incoming.policy_groups {
        if let Some((id, authz_id)) = index
            .policy_groups
            .get(&(row.org_id.clone(), row.name.clone()))
        {
            replacements.remember_id(&row.id, id);
            replacements.remember_authz(&row.authz_id, authz_id);
            row.id = id.clone();
            row.authz_id = authz_id.clone();
            summary.reused_rows += 1;
        }
    }
    for row in &mut incoming.cookbook_artifacts {
        if let Some((id, authz_id)) = index
            .cookbook_artifacts
            .get(&(row.org_id.clone(), row.name.clone()))
        {
            replacements.remember_id(&row.id.to_string(), &id.to_string());
            replacements.remember_authz(&row.authz_id, authz_id);
            row.id = *id;
            row.authz_id = authz_id.clone();
            summary.reused_rows += 1;
        }
    }

    for key in &mut incoming.actor_keys {
        if key.actor_type == "client" {
            replacements.map_id(&mut key.actor_id);
        }
    }
    for association in &mut incoming.org_user_associations {
        replacements.map_id(&mut association.user_id);
    }
    for invite in &mut incoming.org_user_invites {
        replacements.map_id(&mut invite.user_id);
    }
    incoming
        .authz_entities
        .retain(|entity| !replacements.authz.contains_key(&entity.authz_id));
    for row in &mut incoming.authz_acl_actor {
        replacements.map_authz(&mut row.target_authz_id);
        replacements.map_authz(&mut row.actor_authz_id);
    }
    for row in &mut incoming.authz_acl_group {
        replacements.map_authz(&mut row.target_authz_id);
        replacements.map_authz(&mut row.group_authz_id);
    }
    for row in &mut incoming.authz_group_actors {
        replacements.map_authz(&mut row.group_authz_id);
        replacements.map_authz(&mut row.actor_authz_id);
    }
    for row in &mut incoming.authz_group_groups {
        replacements.map_authz(&mut row.parent_group_authz_id);
        replacements.map_authz(&mut row.child_group_authz_id);
    }

    summary
}

fn rewrite_named(
    rows: &mut [NamedObjectRow],
    index: &HashMap<(String, String), (String, String)>,
    replacements: &mut Replacements,
    summary: &mut MergeSummary,
) {
    for row in rows {
        if let Some((id, authz_id)) = index.get(&(row.org_id.clone(), row.name.clone())) {
            replacements.remember_id(&row.id, id);
            replacements.remember_authz(&row.authz_id, authz_id);
            row.id = id.clone();
            row.authz_id = authz_id.clone();
            summary.reused_rows += 1;
        }
    }
}

fn rewrite_org_ids(incoming: &mut StoreSnapshot, org_ids: &HashMap<String, String>) {
    macro_rules! rewrite {
        ($rows:expr) => {
            for row in &mut $rows {
                if let Some(replacement) = org_ids.get(&row.org_id) {
                    row.org_id = replacement.clone();
                }
            }
        };
    }
    rewrite!(incoming.org_user_associations);
    rewrite!(incoming.org_user_invites);
    rewrite!(incoming.clients);
    rewrite!(incoming.containers);
    rewrite!(incoming.groups);
    rewrite!(incoming.nodes);
    rewrite!(incoming.roles);
    rewrite!(incoming.environments);
    rewrite!(incoming.data_bags);
    rewrite!(incoming.data_bag_items);
    rewrite!(incoming.checksums);
    rewrite!(incoming.sandboxed_checksums);
    rewrite!(incoming.cookbooks);
    rewrite!(incoming.cookbook_versions);
    rewrite!(incoming.cookbook_version_checksums);
    rewrite!(incoming.cookbook_artifacts);
    rewrite!(incoming.cookbook_artifact_versions);
    rewrite!(incoming.cookbook_artifact_version_checksums);
    rewrite!(incoming.policies);
    rewrite!(incoming.policy_groups);
    rewrite!(incoming.policy_revisions);
    rewrite!(incoming.policy_group_revision_associations);
    rewrite!(incoming.sandboxes);
    rewrite!(incoming.sandbox_checksums);
}
