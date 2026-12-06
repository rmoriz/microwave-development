//! Implementations of the operator commands dispatched from the crate root.
#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "this module is the CLI's output layer: stdout carries command results and stderr carries operator warnings"
)]

use crate::{
    context::{Context, StoreHandle},
    secrets::{dynamic_credential_names, KNOWN_CREDENTIALS},
    CtlError,
};
use microwave_authz::create_organization;
use microwave_config::{tenant_issues, ObjectStoreBackend, TenantIssue};
use microwave_crypto::{generate_rsa_keypair, hash_password, parse_public_key_pem};
use microwave_objectstore::md5_hex;
use microwave_store::{
    ActorType, Admin, Org, StoreError, User, UserProfile, Validator, OBJECT_STORE_SECRET_GROUP,
};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub(crate) fn status(context: &Context) -> Result<(), CtlError> {
    context.prepare_data_dir()?;

    println!("data_dir: {}", context.data_dir.display());
    println!("database_driver: {}", driver_name(&context.config));
    match &context.database_path {
        Some(path) => println!("database: {}", path.display()),
        None => println!("database: postgresql (configured)"),
    }

    let (readable, superuser_present) = match &context.database_path {
        Some(path) if path.is_file() => match context.open_existing_metadata_store() {
            Ok(store) => match store.run(store.store().find_user(context.superuser_name())) {
                Ok(user) => ("true", user.is_some()),
                Err(_) => ("false", false),
            },
            Err(_) => ("false", false),
        },
        Some(_) => ("false", false),
        // Probe PostgreSQL without making an unavailable database a hard
        // status failure: the report says `database_readable: false`.
        None => match context.open_existing_metadata_store() {
            Ok(store) => match store.run(store.store().find_user(context.superuser_name())) {
                Ok(user) => ("true", user.is_some()),
                Err(_) => ("false", false),
            },
            Err(_) => ("false", false),
        },
    };

    println!("database_readable: {readable}");
    println!(
        "superuser: {} ({})",
        context.superuser_name(),
        if superuser_present {
            "present"
        } else {
            "absent"
        }
    );
    Ok(())
}

fn driver_name(config: &microwave_config::Config) -> &'static str {
    match config.database.driver {
        microwave_config::DatabaseDriver::Sqlite => "sqlite",
        microwave_config::DatabaseDriver::Postgres => "postgresql",
    }
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "`admin` is the `--admin` flag, which `lib.rs` passes straight from the clap definition; an enum here would change the command signature"
)]
pub(crate) fn user_create(
    context: &Context,
    positional: &[String],
    email_flag: Option<&str>,
    password_flag: Option<String>,
    admin: bool,
    filename: Option<&Path>,
    public_key_path: Option<&Path>,
) -> Result<(), CtlError> {
    let parsed = parse_user_create_positional(positional)?;
    let (password, generated_password) = match password_flag.or(parsed.password) {
        Some(password) => (password, false),
        None => (random_password(), true),
    };
    let email = email_flag
        .map(ToString::to_string)
        .or(parsed.email)
        .unwrap_or_else(|| format!("{}@localhost", parsed.name));
    let name = parsed.name;
    let first = parsed.first;
    let middle = parsed.middle;
    let last = parsed.last;

    let profile = match (&first, &last) {
        (Some(first), Some(last)) => {
            let mut display = first.clone();
            if let Some(middle) = &middle {
                display.push(' ');
                display.push_str(middle);
            }
            display.push(' ');
            display.push_str(last);
            UserProfile {
                display_name: Some(display),
                first_name: Some(first.clone()),
                middle_name: middle.clone(),
                last_name: Some(last.clone()),
                ..Default::default()
            }
        }
        // Preserve the flag-form behavior: the username is stored as the
        // display, first, and last name.
        _ => UserProfile {
            display_name: Some(name.clone()),
            first_name: Some(name.clone()),
            last_name: Some(name.clone()),
            ..Default::default()
        },
    };

    // Generate the key before creating the user so a key-generation failure
    // cannot leave a user without the default key the upstream v0 API creates.
    let (private_key, public_key) = prepare_default_key(public_key_path)?;
    let hash = hash_password(&password)?;

    let store = context.open_metadata_store()?;
    let user = store.run(store.store().create_user_with_profile(
        &name,
        Some(&email),
        &hash.hash_type,
        &hash.hash,
        &hash.salt,
        Admin::from(admin),
        &profile,
    ))?;

    if let Err(error) = store.run(store.store().add_actor_key(
        &user.id,
        ActorType::User,
        "default",
        &public_key,
    )) {
        // Keep user creation atomic from the operator's point of view; a user
        // without the expected default key is not a useful half-result.
        let _ = store.run(store.store().delete_user(&name));
        return Err(error.into());
    }

    println!("Created user {}", user.username);
    if generated_password {
        println!("Generated password for {}: {password}", user.username);
    }
    if let Some(private_key) = private_key {
        print_or_write_private_key(&format!("user {}", user.username), &private_key, filename)?;
    } else {
        println!("Added key default for user {}", user.username);
    }
    Ok(())
}

/// Parsed fields from the supported `user-create` forms.
struct UserCreatePositional {
    name: String,
    first: Option<String>,
    middle: Option<String>,
    last: Option<String>,
    email: Option<String>,
    password: Option<String>,
}

/// Parse the two supported `user-create` forms.
///
/// With no positional arguments after the username, the long flags supply the
/// email and password. The upstream form is either `USER FIRST LAST EMAIL
/// PASSWORD` (four arguments after the username) or `USER FIRST MIDDLE LAST
/// EMAIL PASSWORD` (five).
fn parse_user_create_positional(positional: &[String]) -> Result<UserCreatePositional, CtlError> {
    let Some(name) = positional.first() else {
        return Err(CtlError::message(
            "user-create requires USER_NAME; use `user-create USER_NAME --email EMAIL --password PASSWORD` or the upstream positional form",
        ));
    };
    let rest = &positional[1..];
    let (first, middle, last, email, password) = match rest.len() {
        0 => (None, None, None, None, None),
        4 => (
            Some(rest[0].clone()),
            None,
            Some(rest[1].clone()),
            Some(rest[2].clone()),
            Some(rest[3].clone()),
        ),
        5 => (
            Some(rest[0].clone()),
            Some(rest[1].clone()),
            Some(rest[2].clone()),
            Some(rest[3].clone()),
            Some(rest[4].clone()),
        ),
        _ => {
            return Err(CtlError::message(
                "user-create positional form is USER_NAME FIRST_NAME [MIDDLE_NAME] LAST_NAME EMAIL PASSWORD; use --email and --password for the flag form",
            ))
        }
    };
    Ok(UserCreatePositional {
        name: name.clone(),
        first,
        middle,
        last,
        email,
        password,
    })
}

/// Generate a keypair or read an existing public key.
fn prepare_default_key(
    public_key_path: Option<&Path>,
) -> Result<(Option<String>, String), CtlError> {
    if let Some(path) = public_key_path {
        let public_key = std::fs::read_to_string(path).map_err(|error| {
            CtlError::message(format!(
                "failed to read public key {}: {error}",
                path.display()
            ))
        })?;
        let public_key = public_key.trim().to_string();
        parse_public_key_pem(&public_key).map_err(|_| {
            CtlError::message(format!(
                "public key at {} is not a valid PEM public key",
                path.display()
            ))
        })?;
        Ok((None, public_key))
    } else {
        let (private_key, public_key) = generate_rsa_keypair()?;
        Ok((Some(private_key), public_key))
    }
}

/// Print a generated private key once, or write it to a 0600 file.
fn print_or_write_private_key(
    label: &str,
    private_key: &str,
    filename: Option<&Path>,
) -> Result<(), CtlError> {
    if let Some(path) = filename {
        write_private_key(path, private_key)?;
        println!("Wrote private key for {label} to {}", path.display());
    } else {
        println!("New private key for {label} (please store, it is not saved in the database):");
        println!("{}", private_key.trim());
    }
    Ok(())
}

fn write_private_key(path: &Path, private_key: &str) -> Result<(), CtlError> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    // An existing file may be world-readable; tighten the already-open handle
    // before the key is written, not after.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(private_key.trim().as_bytes())?;
    file.write_all(b"\n")?;
    Ok(())
}

pub(crate) fn user_list(context: &Context) -> Result<(), CtlError> {
    let store = context.open_metadata_store()?;
    for user in store.run(store.store().list_users())? {
        println!("{}", user.username);
    }
    Ok(())
}

pub(crate) fn user_show(context: &Context, name: &str) -> Result<(), CtlError> {
    let store = context.open_metadata_store()?;
    let user = find_user(&store, name)?;
    println!("username: {}", user.username);
    println!("email: {}", user.email.as_deref().unwrap_or(""));
    println!("admin: {}", user.admin);
    println!("id: {}", user.id);
    println!("authz_id: {}", user.authz_id);
    println!("created_at: {}", user.created_at);
    println!("updated_at: {}", user.updated_at);
    Ok(())
}

pub(crate) fn user_delete(context: &Context, name: &str) -> Result<(), CtlError> {
    let store = context.open_metadata_store()?;
    store.run(store.store().delete_user(name))?;
    println!("Deleted user {name}");
    Ok(())
}

pub(crate) fn org_create(
    context: &Context,
    name: &str,
    full_name: Option<&str>,
    creator: Option<&str>,
    association_user: Option<&str>,
    filename: Option<&Path>,
) -> Result<(), CtlError> {
    let creator_name = creator.unwrap_or_else(|| context.superuser_name());
    let full_name = full_name.unwrap_or(name);

    // Generate the validator key before creating any rows so a key generation
    // failure cannot leave a half-created organization behind.
    let (private_key, public_key) = generate_rsa_keypair()?;

    let store = context.open_metadata_store()?;
    let creator = find_user(&store, creator_name).map_err(|error| match error {
        CtlError::Store(StoreError::NotFound(_)) => CtlError::message(format!(
            "creator user {creator_name} does not exist; create it first or pass --creator"
        )),
        other => other,
    })?;
    // The CLI is synchronous. The authorization policy lives behind async
    // repository traits, so bridge into the handle's current-thread runtime.
    let org = store.run(create_organization(
        store.store(),
        name,
        full_name,
        &creator.id,
        &creator.authz_id,
        context.config.quotas.org(name),
    ))?;

    let client = match provision_validator(&store, &org, &creator.authz_id, &public_key) {
        Ok(client) => client,
        Err(error) => {
            // Delete first: if the delete fails the live org keeps its entry.
            let _ = store.run(store.store().delete_org(&org.id));
            store.store().set_org_quotas(&org.id, None);
            return Err(error);
        }
    };

    println!("Created organization {} ({})", org.name, org.full_name);
    println!("id: {}", org.id);
    println!(
        "Created validator client {} with the default key",
        client.name
    );
    // Emit the private half before any further step can fail: the client and
    // its public key are already committed, so losing the key makes it unusable.
    print_or_write_private_key(&format!("client {}", client.name), &private_key, filename)?;

    if let Some(username) = association_user {
        let user = find_user(&store, username)?;
        store.run(store.store().associate_user_org(&org.id, &user.id))?;
        for group_name in ["admins", "billing-admins"] {
            if let Some(group) = store.run(store.store().find_group(&org.id, group_name))? {
                store.run(
                    store
                        .store()
                        .add_group_member(&group.authz_id, &user.authz_id),
                )?;
            }
        }
        println!("Associated user {username} with organization {}", org.name);
    }

    // The quota policy is process-local, so the ctl's own store handle is a
    // different one from the server's. Ask the server to reload its config so
    // the entry applies from the first request instead of the next restart.
    if context.config.quotas.enabled && context.config.quotas.organizations.contains_key(name) {
        match crate::reload::reload_running(context, None) {
            Ok(()) => println!("Reloaded the running server to apply its quota entry"),
            Err(error) => eprintln!(
                "warning: the organization was created, but the running server could not be reloaded ({error}); its quota applies after the next reload or restart"
            ),
        }
    }

    // The new org is not in the store's tenant snapshot yet. Under a strict
    // tenant map it cannot serve until both the map entry and the credentials
    // exist, so spell out exactly what is missing. The credentials map is empty
    // on purpose: a fresh org never has any.
    let issues = tenant_issues(
        &context.config.object_store,
        &BTreeSet::from([org.name.clone()]),
        &BTreeMap::new(),
    );
    print_tenant_guidance(&org.name, &issues);
    Ok(())
}

/// Warn on stderr and print the steps that make a fresh organization usable on
/// a strict tenant map. The org id already went to stdout, so this stays out of
/// a scripted consumer's way.
fn print_tenant_guidance(organization: &str, issues: &[TenantIssue]) {
    // `UnknownOrg` names an entry for some other, already deleted organization:
    // it never concerns the org just created and must not trigger the header.
    let issues: Vec<&TenantIssue> = issues
        .iter()
        .filter(|issue| !matches!(issue, TenantIssue::UnknownOrg(_)))
        .collect();
    if issues.is_empty() {
        return;
    }
    let missing_entry = issues
        .iter()
        .any(|issue| matches!(issue, TenantIssue::MissingEntry(_)));
    let missing_fields: Vec<&str> = issues
        .iter()
        .filter_map(|issue| match issue {
            TenantIssue::MissingCredential(_, field) => Some(*field),
            _ => None,
        })
        .collect();

    eprintln!("warning: this organization is not usable yet");
    eprintln!();
    if missing_entry {
        eprintln!("Add the missing tenant mapping:");
        eprintln!();
        eprintln!("[object_store.organizations.\"{organization}\"]");
        eprintln!("bucket = \"<bucket>\"");
        eprintln!();
    }
    if !missing_fields.is_empty() {
        eprintln!("Set the missing credentials:");
        eprintln!();
        for field in missing_fields {
            // The store and `validate_credential` know the underscore form;
            // the printed remediation must use the same name.
            eprintln!(
                "  microwave-ctl set-secret {OBJECT_STORE_SECRET_GROUP} {organization}.{field} <value>"
            );
        }
        eprintln!();
    }
    eprintln!("Apply both, then run `microwave-ctl reload`.");
}

fn provision_validator(
    store: &StoreHandle,
    org: &Org,
    creator_authz_id: &str,
    public_key: &str,
) -> Result<microwave_store::Client, CtlError> {
    let name = format!("{}-validator", org.name);
    let client = store.run(store.store().create_client_with_acl(
        &org.id,
        &name,
        Validator::Yes,
        Admin::No,
        Some(creator_authz_id),
    ))?;
    store.run(
        store
            .store()
            .add_actor_key(&client.id, ActorType::Client, "default", public_key),
    )?;
    if let Some(group) = store.run(store.store().find_group(&org.id, "clients"))? {
        store.run(
            store
                .store()
                .add_group_member(&group.authz_id, &client.authz_id),
        )?;
    }
    Ok(client)
}

pub(crate) fn org_list(context: &Context) -> Result<(), CtlError> {
    let store = context.open_metadata_store()?;
    for org in store.run(store.store().list_orgs())? {
        println!("{}", org.name);
    }
    Ok(())
}

pub(crate) fn org_show(context: &Context, name: &str) -> Result<(), CtlError> {
    let store = context.open_metadata_store()?;
    let org = find_org(&store, name)?;
    println!("name: {}", org.name);
    println!("full_name: {}", org.full_name);
    println!("id: {}", org.id);
    println!("authz_id: {}", org.authz_id);
    println!("created_at: {}", org.created_at);
    println!("updated_at: {}", org.updated_at);
    for user in store.run(store.store().list_org_users(&org.id))? {
        println!("user: {}", user.username);
    }
    Ok(())
}

pub(crate) fn org_delete(context: &Context, name: &str) -> Result<(), CtlError> {
    let store = context.open_metadata_store()?;
    let org = find_org(&store, name)?;
    let org_id = org.id;

    // Build the search backend before deleting the row so a remote backend can
    // still use the handle. Embedded search has no separate documents.
    let search =
        microwave_api::search::build_search_backend(&context.config.search, store.store_arc());

    store.run(store.store().delete_org(&org_id))?;

    remove_local_bookshelf_org(context, &org_id);
    match search {
        Ok(backend) if backend.supports_purge() => match store.run(backend.delete_index(&org_id)) {
            Ok(()) => println!("Removed remote search documents for organization {name}"),
            Err(error) => eprintln!(
                "warning: organization {name} was deleted, but its remote search documents could not be removed: {error}"
            ),
        },
        Ok(_) => {}
        Err(error) => eprintln!(
            "warning: organization {name} was deleted, but the search backend is not usable so remote documents were not removed: {error}"
        ),
    }

    println!("Deleted organization {name}");
    Ok(())
}

/// Remove `<data_dir>/bookshelf/organization-<id>` after the metadata row is
/// gone. The local backend is the only one with an on-disk prefix; a missing
/// tree (for example an S3 deployment) is not an error.
fn remove_local_bookshelf_org(context: &Context, org_id: &str) {
    let path = context
        .data_dir
        .join("bookshelf")
        .join(format!("organization-{org_id}"));
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_dir() => {
            if let Err(error) = std::fs::remove_dir_all(&path) {
                eprintln!(
                    "warning: could not remove local bookshelf prefix {}: {error}",
                    path.display()
                );
            }
        }
        Ok(_) => {
            // Never follow a symlink out of the data directory.
            let _ = std::fs::remove_file(&path);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => eprintln!(
            "warning: could not inspect local bookshelf prefix {}: {error}",
            path.display()
        ),
    }
}

pub(crate) fn org_user_add(
    context: &Context,
    org_name: &str,
    username: &str,
) -> Result<(), CtlError> {
    let store = context.open_metadata_store()?;
    let org = find_org(&store, org_name)?;
    let user = find_user(&store, username)?;

    store.run(store.store().associate_user_org(&org.id, &user.id))?;
    if let Some(users_group) = store.run(store.store().find_group(&org.id, "users"))? {
        store.run(
            store
                .store()
                .add_group_member(&users_group.authz_id, &user.authz_id),
        )?;
    }

    println!("Added user {username} to organization {org_name}");
    Ok(())
}

pub(crate) fn org_user_remove(
    context: &Context,
    org_name: &str,
    username: &str,
) -> Result<(), CtlError> {
    let store = context.open_metadata_store()?;
    let org = find_org(&store, org_name)?;
    let user = find_user(&store, username)?;

    store.run(
        store
            .store()
            .remove_user_from_org(&org.id, &user.id, &user.username),
    )?;
    println!("Removed user {username} from organization {org_name}");
    Ok(())
}

pub(crate) fn password(context: &Context, username: &str) -> Result<(), CtlError> {
    let store = context.open_metadata_store()?;
    find_user(&store, username)?;

    let password = random_password();
    let hash = hash_password(&password)?;
    store.run(store.store().update_user(
        username,
        None,
        Some((&hash.hash, &hash.salt, &hash.hash_type)),
        None,
    ))?;

    println!("New password for {username}: {password}");
    Ok(())
}

pub(crate) fn reindex(
    context: &Context,
    org: Option<&str>,
    purge: microwave_api::search::Purge,
) -> Result<(), CtlError> {
    let store = context.open_metadata_store()?;
    let backend =
        microwave_api::search::build_search_backend(&context.config.search, store.store_arc())
            .map_err(|error| CtlError::message(format!("search backend is not usable: {error}")))?;

    let report = store
        .run(microwave_api::search::reindex(
            backend.as_ref(),
            store.store(),
            org,
            purge,
        ))
        .map_err(|error| CtlError::message(format!("reindex failed: {error}")))?;

    let embedded = backend.name() == "embedded";
    // A full manual reindex against a remote backend satisfies a pending
    // post-migration request. A single-organization run does not: the other
    // organizations are still unindexed. The embedded backend has no external
    // index, so it leaves the marker for a later remote backend.
    if org.is_none() && !embedded {
        store
            .run(microwave_api::reindex_job::clear_after_manual_reindex(
                store.store(),
            ))
            .map_err(|error| {
                CtlError::message(format!(
                    "failed to clear the search reindex marker: {error}"
                ))
            })?;
    }

    println!("search_backend: {}", backend.name());
    match org {
        Some(org) => println!("organization: {org}"),
        None => println!("organizations: {}", report.organizations),
    }
    if embedded {
        println!(
            "relational search is authoritative; the embedded backend reads the store directly, so there is no external index to rebuild"
        );
    }
    println!("documents_acknowledged: {}", report.acknowledged_documents);
    println!("nodes: {}", report.nodes);
    println!("roles: {}", report.roles);
    println!("environments: {}", report.environments);
    println!("clients: {}", report.clients);
    println!("data_bags: {}", report.data_bags);
    println!("data_bag_items: {}", report.data_bag_items);
    if !embedded {
        if purge == microwave_api::search::Purge::Requested {
            println!("purged_organizations: {}", report.purged_organizations);
            println!(
                "note: --purge completed without reported delete failures and the rebuilt index was refreshed; verify search results before resuming traffic"
            );
        } else {
            println!(
                "note: reindex adds or replaces documents by id; documents for deleted objects remain in the remote index. Re-run with --purge to delete each organization's existing remote documents before reindexing"
            );
        }
    }
    Ok(())
}

/// Verify that every committed checksum has a usable object-store blob.
///
/// Presence is a stat/HEAD; `content` reads each blob and compares its MD5.
/// Orphan detection is local-bookshelf only because S3 would need a full
/// listing per bucket.
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "the flags mirror the clap arguments and are passed straight through"
)]
pub(crate) fn verify_blobs(
    context: &Context,
    org_filter: Option<&str>,
    verify_content: bool,
    orphans: bool,
) -> Result<(), CtlError> {
    let store = context.open_existing_metadata_store()?;
    let object_store = audit_object_store(context, &store)?;
    let organizations = store.run(store.store().list_orgs())?;
    let selected: Vec<_> = organizations
        .into_iter()
        .filter(|organization| org_filter.is_none_or(|name| name == organization.name))
        .collect();
    if org_filter.is_some() && selected.is_empty() {
        return Err(CtlError::message(format!(
            "organization {:?} does not exist",
            org_filter.unwrap_or_default()
        )));
    }

    let mut checked = 0_usize;
    let mut missing = Vec::new();
    let mut mismatched = Vec::new();
    let mut known = BTreeSet::new();
    for organization in &selected {
        let checksums = store.run(store.store().list_checksums(&organization.id))?;
        for checksum in checksums {
            checked += 1;
            known.insert((organization.id.clone(), checksum.clone()));
            let label = format!("{}/{}", organization.name, checksum);
            if !object_store.exists(&organization.id, &checksum) {
                missing.push(label);
                continue;
            }
            if verify_content {
                match object_store.get(&organization.id, &checksum) {
                    Ok(bytes) if md5_hex(&bytes) == checksum => {}
                    Ok(bytes) => {
                        mismatched.push(format!("{label}: content hashes to {}", md5_hex(&bytes)));
                    }
                    Err(error) => mismatched.push(format!("{label}: {error}")),
                }
            }
        }
    }

    let orphaned = if orphans {
        if !matches!(
            context.config.object_store.backend,
            microwave_config::ObjectStoreBackend::Local
        ) {
            return Err(CtlError::message(
                "--orphans only supports the local object store; list the remote bucket instead",
            ));
        }
        local_orphans(&context.data_dir.join("bookshelf"), &known)?
    } else {
        Vec::new()
    };

    for label in missing.iter().take(20) {
        println!("missing_blob: {label}");
    }
    for label in mismatched.iter().take(20) {
        println!("checksum_mismatch: {label}");
    }
    for label in orphaned.iter().take(20) {
        println!("orphaned_blob: {label}");
    }
    println!("checked_checksums: {checked}");
    println!("missing_blobs: {}", missing.len());
    println!("checksum_mismatches: {}", mismatched.len());
    println!("orphaned_blobs: {}", orphaned.len());
    if missing.is_empty() && mismatched.is_empty() {
        Ok(())
    } else {
        Err(CtlError::message(format!(
            "{} missing and {} mismatched checksum blobs",
            missing.len(),
            mismatched.len()
        )))
    }
}

fn audit_object_store(
    context: &Context,
    store: &StoreHandle,
) -> Result<Box<dyn microwave_objectstore::ObjectStore>, CtlError> {
    use microwave_objectstore::{LocalObjectStore, S3Config, S3ObjectStore};

    let config = &context.config.object_store;
    if config.backend == ObjectStoreBackend::Local {
        return Ok(Box::new(LocalObjectStore::new(
            context.data_dir.join("bookshelf"),
            "verify-blobs",
            "http://localhost",
        )));
    }
    if config.require_org_bucket || !config.organizations.is_empty() {
        return Err(CtlError::message(
            "verify-blobs does not support per-organization bucket routing yet; verify each bucket with the object-store tooling",
        ));
    }
    let required = |value: Option<&String>, field: &str| -> Result<String, CtlError> {
        value
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| CtlError::message(format!("{field} is required for verify-blobs")))
    };
    let secret = |config_value: Option<&String>, name: &str| -> Result<String, CtlError> {
        if let Some(value) = config_value
            .map(|value| value.trim())
            .filter(|v| !v.is_empty())
        {
            return Ok(value.to_string());
        }
        store
            .run(store.store().get_secret(OBJECT_STORE_SECRET_GROUP, name))?
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| CtlError::message(format!("{name} is required for verify-blobs")))
    };
    let endpoint = required(config.endpoint.as_ref(), "object_store.endpoint")?;
    let bucket = required(config.bucket.as_ref(), "object_store.bucket")?;
    let access_key = secret(config.access_key.as_ref(), "access_key_id")?;
    let secret_key = secret(config.secret_key.as_ref(), "secret_access_key")?;
    let mut s3 = S3Config::new(&endpoint, &bucket, &config.region, &access_key, &secret_key);
    s3.path_style = config.path_style;
    let store = S3ObjectStore::new(s3)
        .map_err(|error| CtlError::message(format!("object store is not usable: {error}")))?;
    let store: Box<dyn microwave_objectstore::ObjectStore> = Box::new(store);
    Ok(store)
}

fn local_orphans(root: &Path, known: &BTreeSet<(String, String)>) -> Result<Vec<String>, CtlError> {
    let mut orphans = Vec::new();
    if !root.is_dir() {
        return Ok(orphans);
    }
    let organizations = std::fs::read_dir(root)
        .map_err(|error| CtlError::message(format!("cannot read {}: {error}", root.display())))?;
    for organization in organizations {
        let organization = organization.map_err(|error| {
            CtlError::message(format!("cannot read a bookshelf entry: {error}"))
        })?;
        if !organization.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let Some(org_id) = organization
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix("organization-").map(str::to_string))
        else {
            continue;
        };
        let files = std::fs::read_dir(organization.path()).map_err(|error| {
            CtlError::message(format!(
                "cannot read {}: {error}",
                organization.path().display()
            ))
        })?;
        for file in files {
            let file = file.map_err(|error| {
                CtlError::message(format!("cannot read a bookshelf blob: {error}"))
            })?;
            let Some(checksum) = file
                .file_name()
                .to_str()
                .and_then(|name| name.strip_prefix("checksum-").map(str::to_string))
            else {
                continue;
            };
            if !known.contains(&(org_id.clone(), checksum.clone())) {
                orphans.push(format!("{org_id}/{checksum}"));
            }
        }
    }
    Ok(orphans)
}

/// Validate configuration, initialize or migrate the metadata backend, and
/// report the resolved backends.
///
/// This never restarts a server and never deletes metadata. Opening the store
/// applies the idempotent schema, so a fresh deployment is ready and an
/// existing deployment is migrated forward.
pub(crate) fn reconfigure(context: &Context) -> Result<(), CtlError> {
    crate::diagnostics::check_config(context)?;

    let store = context.open_metadata_store()?;
    let users = store.run(store.store().list_users())?;
    let orgs = store.run(store.store().list_orgs())?;

    println!("reconfigure: configuration is valid and the metadata backend is ready");
    println!("database_driver: {}", driver_name(&context.config));
    match &context.database_path {
        Some(path) => println!("database: {}", path.display()),
        None => println!(
            "database: PostgreSQL {}",
            microwave_migrate::redacted_postgres_url(&context.database_url)
        ),
    }
    println!(
        "search_backend: {}",
        crate::diagnostics::search_backend_name(context.config.search.backend)
    );
    println!(
        "object_store_backend: {}",
        crate::diagnostics::object_store_backend_name(context.config.object_store.backend)
    );
    println!("users: {}", users.len());
    println!("organizations: {}", orgs.len());
    println!(
        "note: a running microwave-server is not restarted; restart it to apply configuration changes."
    );
    Ok(())
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "`yes` is the `--yes` confirmation flag, which `lib.rs` passes straight from the clap definition; an enum here would change the command signature"
)]
pub(crate) fn migrate_from_legacy(
    context: &Context,
    input: &Path,
    yes: bool,
) -> Result<(), CtlError> {
    match context.config.database.driver {
        microwave_config::DatabaseDriver::Sqlite => {
            let database_path = context.sqlite_path()?;
            println!("Import target: sqlite:{}", database_path.display());
            crate::backup::confirm_destructive("import", yes)?;
            microwave_migrate::import_database_with_compression(
                database_path,
                input,
                context.store_compression(),
            )?;
            println!(
                "Imported migration snapshot from {} into {}",
                input.display(),
                database_path.display()
            );
        }
        microwave_config::DatabaseDriver::Postgres => {
            microwave_migrate::validate_postgres_url(&context.database_url)?;
            println!(
                "Import target: PostgreSQL {}",
                microwave_migrate::redacted_postgres_url(&context.database_url)
            );
            crate::backup::confirm_destructive("import", yes)?;
            microwave_migrate::import_postgres_with_compression(
                &context.database_url,
                input,
                context.store_compression(),
            )?;
            println!(
                "Imported migration snapshot from {} into the configured PostgreSQL database",
                input.display()
            );
        }
    }
    Ok(())
}

/// Grant platform administrator privileges by setting `users.admin`.
///
/// The unified schema does not have a global `server-admins` group: the CLI
/// and HTTP surfaces already treat `users.admin` as the server-admin flag, so
/// these commands change that column rather than maintaining a parallel group.
pub(crate) fn grant_server_admin_permissions(
    context: &Context,
    username: &str,
) -> Result<(), CtlError> {
    let store = context.open_metadata_store()?;
    let user = find_user(&store, username)?;
    if user.admin {
        println!("User {username} is already a server-admin.");
        return Ok(());
    }

    store.run(store.store().update_user(username, None, None, Some(true)))?;
    println!(
        "User {username} was added to server-admins. This user can now list, read, create, and delete users (even for organizations they are not members of)."
    );
    Ok(())
}

/// Remove platform administrator privileges by clearing `users.admin`.
///
/// The configured superuser cannot be demoted; doing so would leave the
/// deployment without an operator that can manage other administrators.
pub(crate) fn remove_server_admin_permissions(
    context: &Context,
    username: &str,
) -> Result<(), CtlError> {
    if username.eq_ignore_ascii_case(context.superuser_name()) {
        return Err(CtlError::message(format!(
            "You cannot remove the base superuser {} from server-admins.",
            context.superuser_name()
        )));
    }

    let store = context.open_metadata_store()?;
    let user = find_user(&store, username)?;
    if !user.admin {
        return Err(CtlError::message(format!(
            "User {username} is not a member of server-admins so it cannot be removed."
        )));
    }

    store.run(store.store().update_user(username, None, None, Some(false)))?;
    println!(
        "User {username} was removed from the server-admins group. This user can no longer list, read, create, and delete users except where they have default organization permissions."
    );
    Ok(())
}

pub(crate) fn list_server_admins(context: &Context) -> Result<(), CtlError> {
    let store = context.open_metadata_store()?;
    for user in store.run(store.store().list_users())? {
        if user.admin {
            println!("{}", user.username);
        }
    }
    Ok(())
}

pub(crate) fn find_user(store: &StoreHandle, username: &str) -> Result<User, CtlError> {
    store
        .run(store.store().find_user(username))?
        .ok_or_else(|| StoreError::NotFound(format!("user {username}")).into())
}

pub(crate) fn find_org(store: &StoreHandle, name: &str) -> Result<Org, CtlError> {
    store
        .run(store.store().find_org(name))?
        .ok_or_else(|| StoreError::NotFound(format!("organization {name}")).into())
}

/// Print every stored service credential.
///
/// This command intentionally reveals secret values, matching upstream's
/// `show-service-credentials` runbook behavior. Only credentials that have been
/// set are printed.
pub(crate) fn show_service_credentials(context: &Context) -> Result<(), CtlError> {
    let store = context.open_metadata_store()?;
    let organizations: Vec<String> = store
        .run(store.store().list_orgs())?
        .into_iter()
        .map(|organization| organization.name)
        .collect();
    let mut printed = false;
    for &(group, names) in KNOWN_CREDENTIALS {
        let mut values = Vec::new();
        for name in names
            .iter()
            .map(ToString::to_string)
            .chain(dynamic_credential_names(group, &organizations))
        {
            if let Some(value) = store.run(store.store().get_secret(group, &name))? {
                values.push((name, value));
            }
        }
        if values.is_empty() {
            continue;
        }
        printed = true;
        println!("{group}:");
        for (name, value) in values {
            println!("  {name}: {value}");
        }
    }
    if !printed {
        println!("No service credentials are stored.");
    }
    Ok(())
}

/// The sentinel file that marks the installation as disabled until credential
/// rotation.
pub(crate) fn credential_rotation_marker(context: &Context) -> PathBuf {
    context
        .data_dir
        .join(microwave_config::CREDENTIAL_ROTATION_MARKER)
}

/// Write the credential-rotation sentinel without stopping systemd.
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "`yes` is the `--yes` confirmation flag, which `lib.rs` passes straight from the clap definition; an enum here would change the command signature"
)]
pub(crate) fn require_credential_rotation(context: &Context, yes: bool) -> Result<(), CtlError> {
    crate::backup::confirm_destructive("require-credential-rotation", yes)?;
    context.prepare_data_dir()?;
    let marker = credential_rotation_marker(context);
    std::fs::write(&marker, b"credential rotation required\n")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&marker, std::fs::Permissions::from_mode(0o600))?;
    }
    println!(
        "The Microwave Server has been disabled until credentials have been rotated. \
         Run 'microwave-ctl rotate-shared-secrets' (or the chef-server-ctl alias) to rotate them."
    );
    println!("Wrote {}", marker.display());
    Ok(())
}

/// Remove the rotation sentinel. Called after a complete shared-secret
/// rotation.
pub(crate) fn clear_credential_rotation_marker(context: &Context) -> Result<(), CtlError> {
    let marker = credential_rotation_marker(context);
    match std::fs::remove_file(&marker) {
        Ok(()) => {
            println!("Cleared credential rotation requirement.");
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// List the services managed by this installation.
///
/// Microwave has a single systemd unit. Keeping this command honest is more
/// useful than emulating runit's multi-service output.
#[expect(
    clippy::unnecessary_wraps,
    reason = "every command returns `Result` so the dispatch in `lib.rs` can `return` it directly; this one reports its unit on stdout and cannot fail"
)]
pub(crate) fn service_list(unit: Option<&str>) -> Result<(), CtlError> {
    let unit = unit
        .map(str::to_string)
        .or_else(|| std::env::var("MW_SERVICE_UNIT").ok())
        .filter(|unit| !unit.trim().is_empty())
        .unwrap_or_else(|| "microwave-server".to_string());
    println!("* {unit}");
    println!(
        "note: Microwave runs as a single systemd unit; use `service status` or `restart`/`tail` for this unit."
    );
    Ok(())
}

/// Remove local bookshelf blobs that no metadata row references.
///
/// The local object store lays blobs out as
/// `<data_dir>/bookshelf/organization-<org_id>/checksum-<checksum>`. The
/// `checksums` table is the authoritative set of committed cookbook and
/// cookbook-artifact checksums, so each on-disk file can be checked directly
/// through the backend-neutral repository. `--estimate-only` reports the same
/// set without deleting anything.
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "`estimate_only` is the `--estimate-only` flag, which `lib.rs` passes straight from the clap definition; an enum here would change the command signature"
)]
pub(crate) fn cleanup_orphan_blobs(context: &Context, estimate_only: bool) -> Result<(), CtlError> {
    let root = context.data_dir.join("bookshelf");
    if !root.is_dir() {
        println!("No local bookshelf directory exists; nothing to clean.");
        return Ok(());
    }

    let store = context.open_metadata_store()?;
    let mut scanned = 0usize;
    let mut referenced = 0usize;
    let mut orphaned = Vec::new();
    let mut orphaned_bytes = 0u64;

    let mut org_entries = std::fs::read_dir(&root)?.collect::<Result<Vec<_>, _>>()?;
    org_entries.sort_by_key(std::fs::DirEntry::file_name);
    for org_entry in org_entries {
        let file_type = org_entry.file_type()?;
        if !file_type.is_dir() {
            continue;
        }
        let org_name = org_entry.file_name();
        let org_name = org_name.to_string_lossy();
        let Some(org_id) = org_name.strip_prefix("organization-") else {
            continue;
        };

        let mut blob_entries =
            std::fs::read_dir(org_entry.path())?.collect::<Result<Vec<_>, _>>()?;
        blob_entries.sort_by_key(std::fs::DirEntry::file_name);
        for blob_entry in blob_entries {
            let file_type = blob_entry.file_type()?;
            // Skip symlinks and directories; only regular blob files were
            // written by the local object store.
            if !file_type.is_file() {
                continue;
            }
            let blob_name = blob_entry.file_name();
            let blob_name = blob_name.to_string_lossy();
            let Some(checksum) = blob_name.strip_prefix("checksum-") else {
                continue;
            };

            scanned += 1;
            if store.run(store.store().checksum_exists(org_id, checksum))? {
                referenced += 1;
            } else {
                let len = blob_entry.metadata().map_or(0, |metadata| metadata.len());
                orphaned_bytes += len;
                orphaned.push(blob_entry.path());
            }
        }
    }

    if estimate_only {
        println!(
            "Local bookshelf: {}\nBlobs scanned: {scanned}\nReferenced blobs: {referenced}\nOrphaned blobs: {} ({orphaned_bytes} bytes)\nNothing deleted (--estimate-only).",
            root.display(),
            orphaned.len()
        );
        return Ok(());
    }

    let mut removed = 0usize;
    let mut removed_bytes = 0u64;
    for path in &orphaned {
        let len = std::fs::symlink_metadata(path).map_or(0, |metadata| metadata.len());
        match std::fs::remove_file(path) {
            Ok(()) => {
                removed += 1;
                removed_bytes += len;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(CtlError::message(format!(
                    "failed to remove orphaned blob {}: {error}",
                    path.display()
                )))
            }
        }
    }

    // Best-effort removal of empty per-organization directories. The bookshelf
    // root itself is kept.
    let mut org_entries = std::fs::read_dir(&root)?.collect::<Result<Vec<_>, _>>()?;
    org_entries.sort_by_key(std::fs::DirEntry::file_name);
    for org_entry in org_entries {
        if org_entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            let _ = std::fs::remove_dir(org_entry.path());
        }
    }

    println!(
        "Local bookshelf: {}\nBlobs scanned: {scanned}\nReferenced blobs: {referenced}\nRemoved orphaned blobs: {removed} ({removed_bytes} bytes)",
        root.display()
    );
    Ok(())
}

fn random_password() -> String {
    format!("mw-{}", Uuid::new_v4().simple())
}
