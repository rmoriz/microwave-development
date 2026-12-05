use crate::pg::{normalize_database_name, PgTarget};
use crate::{context::Context, BackupFormat, CtlError};
use chrono::Utc;
use microwave_config::DatabaseDriver;
use microwave_store::SqliteStore;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{IsTerminal, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use uuid::Uuid;

const DATABASE_FILE: &str = "microwave.db";
const POSTGRES_DUMP_FILE: &str = "microwave.dump";
const CONFIG_FILE: &str = "microwave-config.json";
const BOOKSHELF_DIR: &str = "bookshelf";
const PRIVATE_DIR: &str = "private";
const PRIVATE_FILES_DIR: &str = "private/files";
const PRIVATE_MANIFEST: &str = "private/manifest.json";
const PRIVATE_MANIFEST_FORMAT: &str = "microwave-ctl-private-files";
const PRIVATE_MANIFEST_VERSION: u32 = 1;
const PRIVATE_MODE: u32 = 0o600;
const PUBLIC_MODE: u32 = 0o644;
const PRIVATE_DIRECTORY_MODE: u32 = 0o700;
const MAX_PRIVATE_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PRIVATE_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
const TLS_CERT_TARGET: &str = "tls-cert";
const TLS_KEY_TARGET: &str = "tls-key";

/// Whether a private payload source may itself be a symlink.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SymlinkPolicy {
    /// Refuse a symlinked source: data-directory payloads must be regular
    /// files so a link cannot redirect a backup or restore elsewhere.
    Reject,
    /// Follow a symlinked source: configured TLS paths routinely point at
    /// managed links such as Let's Encrypt's `live/current`.
    Follow,
}

impl SymlinkPolicy {
    fn follows(self) -> bool {
        matches!(self, Self::Follow)
    }
}

/// Whether the operator pre-approved a destructive operation with `--yes`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Confirmation {
    /// Prompt on the terminal and fail when stdin is not interactive.
    Interactive,
    /// Proceed without prompting because `--yes` was given.
    AssumeYes,
}

impl Confirmation {
    fn assumed(self) -> bool {
        matches!(self, Self::AssumeYes)
    }
}

/// Whether a restore applies the backup's `private/` key material.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PrivateKeys {
    /// Leave the destination's key files untouched.
    Skip,
    /// Validate and apply `private/` from the backup.
    Restore,
}

impl PrivateKeys {
    fn restores(self) -> bool {
        matches!(self, Self::Restore)
    }
}

/// Whether the replacement private tree is already in place.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NewTreeInstalled {
    /// The new tree was installed, so the superseded tree is disposable.
    Installed,
    /// No new tree was installed, so only the previous tree exists.
    Absent,
}

/// Explicit data-directory private-file allowlist. This is a fixed manifest,
/// never a glob: unknown files are never read or archived.
const DATA_DIR_PRIVATE_FILES: [&str; 13] = [
    "pivotal.pem",
    "pivotal.password",
    "objectstore.secret",
    "private-chef-secrets.json",
    "private_chef_secrets.json",
    "webui_priv.pem",
    "webui_pub.pem",
    "oc_id_priv.pem",
    "oc_id_pub.pem",
    "ocid_priv.pem",
    "ocid_pub.pem",
    "oc-id.pem",
    "oc_id.pem",
];

/// Compatibility options accepted by `backup`.
pub(crate) struct BackupOptions<'a> {
    /// Upstream `--yes`. Microwave backups run online, so this is accepted
    /// without stopping the service.
    pub yes: bool,
    /// Write the resolved configuration only; skip metadata and bookshelf.
    pub config_only: bool,
    /// Extra flags for `pg_dump` (PostgreSQL only).
    pub pg_options: Option<&'a str>,
    /// Include the fixed server private-key/certificate allowlist under
    /// `private/`. The resulting backup contains unencrypted key material.
    pub include_private_keys: bool,
}

/// Default destination for a backup taken without an explicit path.
pub(crate) fn default_backup_path(format: BackupFormat) -> PathBuf {
    let timestamp = Utc::now().format("%Y%m%dT%H%M%SZ");
    let name = format!("microwave-backup-{timestamp}");
    match format {
        BackupFormat::Directory => PathBuf::from(name),
        BackupFormat::Tar => PathBuf::from(format!("{name}.tar")),
    }
}

/// Create a backup containing a consistent database dump and a copy of the
/// local bookshelf, when one exists.
///
/// SQLite uses `VACUUM INTO`; PostgreSQL uses a custom-format `pg_dump`
/// archive. Both include committed WAL/transaction contents and are safe to
/// take while a server is running. The directory format writes the files
/// as-is; the tar format writes the same layout into one uncompressed archive.
///
/// With `include_private_keys`, an explicit `private/` subtree is added for the
/// fixed server key/certificate allowlist. File contents are never printed.
#[expect(
    clippy::print_stdout,
    reason = "backup reports its result to the operator on stdout"
)]
pub(crate) fn backup(
    context: &Context,
    path: Option<&Path>,
    format: BackupFormat,
    options: &BackupOptions<'_>,
) -> Result<(), CtlError> {
    let owned_path;
    let path = if let Some(path) = path {
        path
    } else {
        owned_path = default_backup_path(format);
        &owned_path
    };

    let private_files = if options.include_private_keys {
        Some(collect_private_backup_files(context)?)
    } else {
        None
    };

    if options.yes {
        println!("note: --yes accepted; this backup runs online and does not stop the service.");
    }
    if options.pg_options.is_some() && context.config.database.driver == DatabaseDriver::Sqlite {
        println!("note: --pg-options is ignored for the sqlite backend.");
    }

    match format {
        BackupFormat::Directory => {
            backup_directory(context, path, options, private_files.as_deref())?;
        }
        BackupFormat::Tar => backup_tar(context, path, options, private_files.as_deref())?,
    }

    println!("Backup written to {}", path.display());
    if options.config_only {
        println!("note: this backup contains configuration only; no metadata or bookshelf data was included.");
    } else {
        println!(
            "note: the bookshelf copy is not atomic with the database dump; drain writes for a strict backup."
        );
    }
    match &private_files {
        Some(files) if files.is_empty() => println!(
            "no allowlisted private key/certificate payload files were present; an empty private manifest was written."
        ),
        Some(files) => {
            let private = files.iter().filter(|file| file.class.is_private()).count();
            println!(
                "included {} private payload file(s) under {PRIVATE_DIR}/ ({private} private, {} public); the backup contains unencrypted key material.",
                files.len(),
                files.len().saturating_sub(private)
            );
        }
        None => println!(
            "private key/certificate files were not included; create a NEW backup in a NEW destination with --include-private-keys. An existing backup destination cannot be extended with keys."
        ),
    }
    Ok(())
}

fn backup_directory(
    context: &Context,
    path: &Path,
    options: &BackupOptions<'_>,
    private_files: Option<&[PrivateBackupFile]>,
) -> Result<(), CtlError> {
    if path.exists() && !path.is_dir() {
        return Err(CtlError::message(format!(
            "backup destination {} is not a directory; use --format tar for a file destination",
            path.display()
        )));
    }
    std::fs::create_dir_all(path)?;
    write_backup_payload(context, path, options, private_files)
}

fn backup_tar(
    context: &Context,
    path: &Path,
    options: &BackupOptions<'_>,
    private_files: Option<&[PrivateBackupFile]>,
) -> Result<(), CtlError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => {
            return Err(CtlError::message(format!(
                "backup destination {} is a directory; choose a file path for --format tar",
                path.display()
            )));
        }
        Ok(_) => {
            return Err(CtlError::message(format!(
                "backup destination {} already exists; remove it or choose a new path",
                path.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    if let Some(parent) = parent {
        std::fs::create_dir_all(parent)?;
    }
    let staging = tempfile::Builder::new()
        .prefix(".microwave-backup-")
        .tempdir_in(parent.unwrap_or_else(|| Path::new(".")))?;
    write_backup_payload(context, staging.path(), options, private_files)?;

    // Build the archive beside the destination so the final rename is atomic
    // and a failure never leaves a partial archive under the requested name.
    let archive_temp = tempfile::Builder::new()
        .prefix(".microwave-backup-")
        .suffix(".tar")
        .tempfile_in(parent.unwrap_or_else(|| Path::new(".")))?;
    let archive_path = archive_temp.into_temp_path();
    let file = std::fs::File::create(&archive_path)?;
    let mut builder = tar::Builder::new(file);
    // Never archive a link target. The staging copy rejects symlinks before
    // this point; disabling follow_symlinks keeps the tar builder from
    // dereferencing anything that appears later as well.
    builder.follow_symlinks(false);

    for name in [DATABASE_FILE, POSTGRES_DUMP_FILE, CONFIG_FILE] {
        let payload = staging.path().join(name);
        if payload.is_file() {
            builder.append_path_with_name(&payload, name)?;
        }
    }

    let bookshelf = staging.path().join(BOOKSHELF_DIR);
    if bookshelf.is_dir() {
        builder.append_dir_all(BOOKSHELF_DIR, &bookshelf)?;
    }
    if private_files.is_some() {
        builder.append_dir_all(PRIVATE_DIR, staging.path().join(PRIVATE_DIR))?;
    }
    builder.finish()?;
    drop(builder);

    std::fs::rename(&archive_path, path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn write_backup_payload(
    context: &Context,
    path: &Path,
    options: &BackupOptions<'_>,
    private_files: Option<&[PrivateBackupFile]>,
) -> Result<(), CtlError> {
    // Check every destination conflict before modifying the destination. In
    // particular, a re-run into an existing full backup must fail before the
    // existing private/ tree is replaced.
    preflight_backup_destination(context, path, options, private_files)?;

    if options.config_only {
        write_config_snapshot(context, path)?;
    } else {
        match context.config.database.driver {
            DatabaseDriver::Sqlite => backup_sqlite(context, path)?,
            DatabaseDriver::Postgres => backup_postgres(context, path, options.pg_options)?,
        }

        let bookshelf_backup = path.join(BOOKSHELF_DIR);
        remove_path(&bookshelf_backup)?;
        let bookshelf = context.data_dir.join(BOOKSHELF_DIR);
        if bookshelf.is_dir() {
            copy_dir_all(&bookshelf, &bookshelf_backup)?;
        }
    }

    // The database and bookshelf are complete. Stage any new private tree
    // before swapping it in; every failure leaves the previous private/ tree
    // byte-identical.
    replace_private_backup_tree(path, private_files)
}

fn preflight_backup_destination(
    context: &Context,
    path: &Path,
    options: &BackupOptions<'_>,
    private_files: Option<&[PrivateBackupFile]>,
) -> Result<(), CtlError> {
    if options.config_only {
        let config = path.join(CONFIG_FILE);
        match std::fs::symlink_metadata(&config) {
            Ok(_) => {
                return Err(CtlError::message(format!(
                    "backup destination already contains {}",
                    config.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(CtlError::message(format!(
                    "failed to inspect backup configuration target {}: {error}",
                    config.display()
                )))
            }
        }
    } else {
        let database_file = match context.config.database.driver {
            DatabaseDriver::Sqlite => DATABASE_FILE,
            DatabaseDriver::Postgres => POSTGRES_DUMP_FILE,
        };
        let database_backup = path.join(database_file);
        match std::fs::symlink_metadata(&database_backup) {
            Ok(_) => {
                return Err(CtlError::message(format!(
                    "backup destination already contains {}",
                    database_backup.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(CtlError::message(format!(
                    "failed to inspect backup database target {}: {error}",
                    database_backup.display()
                )))
            }
        }

        let bookshelf = path.join(BOOKSHELF_DIR);
        match std::fs::symlink_metadata(&bookshelf) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(CtlError::message(format!(
                    "backup destination contains {BOOKSHELF_DIR}/, but it is not a directory this command can replace; choose a new destination"
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(CtlError::message(format!(
                    "failed to inspect backup bookshelf target {}: {error}",
                    bookshelf.display()
                )))
            }
        }
    }

    let private_root = path.join(PRIVATE_DIR);
    match std::fs::symlink_metadata(&private_root) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(CtlError::message(format!(
                "backup destination contains {PRIVATE_DIR}/, but it is not a directory this command can replace; choose a new destination"
            )));
        }
        Ok(_) => {
            if !is_recognized_private_backup_tree(&private_root)? {
                return Err(CtlError::message(format!(
                    "backup destination contains {PRIVATE_DIR}/ that is not a recognizable microwave-ctl private backup tree; refusing to delete it. Choose a new backup destination."
                )));
            }
            let populated = private_tree_payload_count(&private_root)? > 0;
            if populated && private_files.is_none() {
                return Err(CtlError::message(format!(
                    "backup destination contains a populated {PRIVATE_DIR}/ private key tree; a default backup would remove it. Choose a new destination, or explicitly remove {PRIVATE_DIR}/ yourself before creating a key-file-free backup."
                )));
            }
            if populated && private_files.is_some_and(<[_]>::is_empty) {
                return Err(CtlError::message(format!(
                    "refusing to replace a populated {PRIVATE_DIR}/ private key tree with an empty private manifest. Choose a new destination, or include at least one private key/certificate payload."
                )));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(CtlError::message(format!(
                "failed to inspect backup private target {}: {error}",
                private_root.display()
            )))
        }
    }
    Ok(())
}

fn write_config_snapshot(context: &Context, path: &Path) -> Result<(), CtlError> {
    let destination = path.join(CONFIG_FILE);
    if destination.exists() {
        return Err(CtlError::message(format!(
            "backup destination already contains {}",
            destination.display()
        )));
    }
    let mut config = serde_json::to_value(&context.config).map_err(|error| {
        CtlError::message(format!("failed to serialize configuration: {error}"))
    })?;

    // A config-only backup carries the per-organization credentials from the
    // secrets table as an operator paper trail; `restore` never reads this
    // file. Only open the metadata store when an organization is mapped, so a
    // config-only backup still works while the database is suspect.
    if !context.config.object_store.organizations.is_empty() {
        let store = context.open_existing_metadata_store()?;
        if let Some(organizations) = config
            .get_mut("object_store")
            .and_then(|object_store| object_store.get_mut("organizations"))
            .and_then(Value::as_object_mut)
        {
            for organization in context.config.object_store.organizations.keys() {
                let Some(entry) = organizations.get_mut(organization) else {
                    continue;
                };
                for (field, suffix) in [("access_key", "access_key"), ("secret_key", "secret_key")]
                {
                    let secret = store.run(store.store().get_secret(
                        microwave_store::OBJECT_STORE_SECRET_GROUP,
                        &format!("{organization}.{suffix}"),
                    ))?;
                    if let Some(value) = secret
                        .map(|value| value.trim().to_string())
                        .filter(|value| !value.is_empty())
                    {
                        entry[field] = Value::String(value);
                    }
                }
            }
        }
    }

    let serialized = serde_json::to_vec_pretty(&config).map_err(|error| {
        CtlError::message(format!("failed to serialize configuration: {error}"))
    })?;
    write_private_file(&destination, &serialized)
}

fn write_private_file(path: &Path, contents: &[u8]) -> Result<(), CtlError> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(contents)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Replace the destination private/ tree only after the database and bookshelf
/// backup succeeded. The new tree is staged in a sibling directory and then
/// swapped into place; an ordinary failure restores the previous tree.
// Failure injection is used by unit tests to exercise rollback branches that
// cannot be triggered deterministically through the filesystem.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "these variants are only constructed by the failure-injection tests"
    )
)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum PrivateTreeSwapFailure {
    None,
    /// Simulates a failed new-tree install while the old tree restores.
    NewInstallRestoreOk,
    /// Simulates a failed new-tree install and a failed old-tree restore.
    NewInstallRestoreFails,
    /// Simulates failure removing the old tree after the swap.
    CleanupOld,
}

fn replace_private_backup_tree(
    path: &Path,
    private_files: Option<&[PrivateBackupFile]>,
) -> Result<(), CtlError> {
    replace_private_backup_tree_with(path, private_files, PrivateTreeSwapFailure::None)
}

fn replace_private_backup_tree_with(
    path: &Path,
    private_files: Option<&[PrivateBackupFile]>,
    failure: PrivateTreeSwapFailure,
) -> Result<(), CtlError> {
    let private_root = path.join(PRIVATE_DIR);
    let previous = std::fs::symlink_metadata(&private_root).is_ok();
    let new_staging = match private_files {
        Some(files) => {
            let staging = tempfile::Builder::new()
                .prefix(".microwave-private-new-")
                .tempdir_in(path)
                .map_err(|error| {
                    CtlError::message(format!(
                        "failed to create private backup staging directory in {}: {error}",
                        path.display()
                    ))
                })?;
            write_private_tree(staging.path(), files)?;
            Some(staging)
        }
        None => None,
    };

    let old = path.join(format!(
        ".microwave-private-old-{}",
        Uuid::new_v4().simple()
    ));
    if previous {
        std::fs::rename(&private_root, &old).map_err(|error| {
            CtlError::message(format!(
                "failed to move previous private backup tree {} aside: {error}",
                private_root.display()
            ))
        })?;
    }

    let mut new_tree = NewTreeInstalled::Absent;
    if let Some(staging) = new_staging {
        let install_result = match failure {
            PrivateTreeSwapFailure::NewInstallRestoreOk
            | PrivateTreeSwapFailure::NewInstallRestoreFails => Err(std::io::Error::other(
                "test-only private tree install failure",
            )),
            _ => std::fs::rename(staging.path(), &private_root),
        };
        if let Err(error) = install_result {
            let restored = if previous {
                match failure {
                    PrivateTreeSwapFailure::NewInstallRestoreFails => Err(std::io::Error::other(
                        "test-only private tree restore failure",
                    )),
                    _ => std::fs::rename(&old, &private_root),
                }
            } else {
                Ok(())
            };
            return match restored {
                Ok(()) if previous => Err(CtlError::message(format!(
                    "failed to install new private backup tree at {}: {error}; the previous private tree was restored from {}", private_root.display(), old.display()
                ))),
                Ok(()) => Err(CtlError::message(format!(
                    "failed to install new private backup tree at {}: {error}; the destination has no {PRIVATE_DIR}/ tree", private_root.display()
                ))),
                Err(restore_error) => Err(CtlError::message(format!(
                    "failed to install new private backup tree at {}: {error}; restoring the previous private tree from {} also failed: {restore_error}. The destination has no {PRIVATE_DIR}/ tree and the previous keys are preserved at {}; recover them from that path. Do not delete it.", private_root.display(), old.display(), old.display()
                ))),
            };
        }
        new_tree = NewTreeInstalled::Installed;
    }

    if previous {
        if failure == PrivateTreeSwapFailure::CleanupOld {
            return Err(private_cleanup_error(new_tree, &old));
        }
        if let Err(error) = remove_path(&old) {
            return Err(private_cleanup_error_with(new_tree, &old, &error));
        }
    }
    Ok(())
}

fn private_cleanup_error(new_tree: NewTreeInstalled, old: &Path) -> CtlError {
    private_cleanup_error_with(
        new_tree,
        old,
        &std::io::Error::other("test-only private tree cleanup failure"),
    )
}

fn private_cleanup_error_with(
    new_tree: NewTreeInstalled,
    old: &Path,
    error: &dyn std::fmt::Display,
) -> CtlError {
    if new_tree == NewTreeInstalled::Installed {
        CtlError::message(format!(
            "the new private backup tree is installed, but removing the superseded previous tree {} failed: {error}; after verifying the new private tree you may remove that path manually", old.display()
        ))
    } else {
        CtlError::message(format!(
            "the destination has no {PRIVATE_DIR}/ tree, but removing the previous private tree {} failed: {error}; the previous keys are preserved at {}. Do not delete that path until you have recovered or verified those keys.", old.display(), old.display()
        ))
    }
}

fn private_tree_payload_count(private_root: &Path) -> Result<usize, CtlError> {
    let files_root = private_root.join("files");
    let entries = std::fs::read_dir(&files_root).map_err(|error| {
        CtlError::message(format!(
            "failed to inspect private backup files {}: {error}",
            files_root.display()
        ))
    })?;
    let mut count = 0;
    for entry in entries {
        entry.map_err(|error| {
            CtlError::message(format!(
                "failed to inspect private backup files {}: {error}",
                files_root.display()
            ))
        })?;
        count += 1;
    }
    Ok(count)
}

fn is_recognized_private_backup_tree(private_root: &Path) -> Result<bool, CtlError> {
    let manifest_path = private_root.join("manifest.json");
    let files_root = private_root.join("files");
    if !is_regular_non_symlink(&manifest_path)? || !is_directory_non_symlink(&files_root)? {
        return Ok(false);
    }

    // The tree must contain exactly the expected entries: manifest.json plus
    // files/, with only referenced regular payload files directly under files/.
    for entry in std::fs::read_dir(private_root).map_err(|error| {
        CtlError::message(format!(
            "failed to inspect private backup tree {}: {error}",
            private_root.display()
        ))
    })? {
        let entry = entry.map_err(|error| {
            CtlError::message(format!(
                "failed to inspect private backup tree {}: {error}",
                private_root.display()
            ))
        })?;
        let name = entry.file_name();
        if name != "manifest.json" && name != "files" {
            return Ok(false);
        }
    }

    let Ok(bytes) = read_private_bytes(&manifest_path, SymlinkPolicy::Reject) else {
        return Ok(false);
    };
    let Ok(manifest) = serde_json::from_slice::<Value>(&bytes) else {
        return Ok(false);
    };
    if manifest.get("format").and_then(Value::as_str) != Some(PRIVATE_MANIFEST_FORMAT)
        || manifest.get("version").and_then(Value::as_u64)
            != Some(u64::from(PRIVATE_MANIFEST_VERSION))
    {
        return Ok(false);
    }
    let Some(entries) = manifest.get("entries").and_then(Value::as_array) else {
        return Ok(false);
    };

    let mut referenced = HashSet::new();
    for entry in entries {
        let Some(path) = entry.get("path").and_then(Value::as_str) else {
            return Ok(false);
        };
        if private_manifest_file_name(path).is_none() || !referenced.insert(path.to_string()) {
            return Ok(false);
        }
    }

    let mut seen = HashSet::new();
    for entry in std::fs::read_dir(&files_root).map_err(|error| {
        CtlError::message(format!(
            "failed to inspect private backup files {}: {error}",
            files_root.display()
        ))
    })? {
        let entry = entry.map_err(|error| {
            CtlError::message(format!(
                "failed to inspect private backup files {}: {error}",
                files_root.display()
            ))
        })?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            return Ok(false);
        };
        let metadata = std::fs::symlink_metadata(entry.path()).map_err(|error| {
            CtlError::message(format!(
                "failed to inspect private backup payload {}: {error}",
                entry.path().display()
            ))
        })?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Ok(false);
        }
        let path = format!("{PRIVATE_FILES_DIR}/{name}");
        if !referenced.contains(&path) || !seen.insert(path) {
            return Ok(false);
        }
    }
    Ok(seen == referenced)
}

fn is_regular_non_symlink(path: &Path) -> Result<bool, CtlError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.is_file() && !metadata.file_type().is_symlink()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn is_directory_non_symlink(path: &Path) -> Result<bool, CtlError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.is_dir() && !metadata.file_type().is_symlink()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn backup_sqlite(context: &Context, path: &Path) -> Result<(), CtlError> {
    let database_backup = path.join(DATABASE_FILE);
    if database_backup.exists() {
        return Err(CtlError::message(format!(
            "backup destination already contains {}",
            database_backup.display()
        )));
    }

    let store = context.open_store()?;
    store.backup_to(&database_backup)?;
    Ok(())
}

fn backup_postgres(
    context: &Context,
    path: &Path,
    pg_options: Option<&str>,
) -> Result<(), CtlError> {
    let dump = path.join(POSTGRES_DUMP_FILE);
    if dump.exists() {
        return Err(CtlError::message(format!(
            "backup destination already contains {}",
            dump.display()
        )));
    }

    let dump_arg = dump.to_str().ok_or_else(|| {
        CtlError::message(format!("backup path {} is not valid UTF-8", dump.display()))
    })?;
    let target = PgTarget::parse(&context.database_url)?;
    let extra = parse_pg_options(pg_options, PgTool::Dump)?;
    let mut args: Vec<String> = vec![
        "--format=custom".into(),
        "--no-owner".into(),
        "--no-password".into(),
    ];
    args.extend(extra);
    // Put the managed file/database options last so a user option cannot
    // redirect the dump away from the requested destination.
    args.extend([
        "--file".to_string(),
        dump_arg.to_string(),
        "--dbname".to_string(),
        target.url().to_string(),
    ]);
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_tool("pg_dump", &arg_refs, &target)?;

    if !dump.is_file() {
        return Err(CtlError::message(format!(
            "pg_dump reported success but {} was not created",
            dump.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dump, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PrivateKind {
    DataDir,
    TlsCertificate,
    TlsPrivateKey,
}

impl PrivateKind {
    fn manifest_name(self) -> &'static str {
        match self {
            Self::DataDir => "data-dir",
            Self::TlsCertificate => "tls-cert",
            Self::TlsPrivateKey => "tls-key",
        }
    }

    /// Configured TLS paths are operator-controlled and commonly traverse
    /// managed symlinks (for example Let's Encrypt's `live/current`).
    fn parent_symlinks(self) -> SymlinkPolicy {
        if matches!(self, Self::DataDir) {
            SymlinkPolicy::Reject
        } else {
            SymlinkPolicy::Follow
        }
    }
}

/// Whether a backed-up private payload is secret key material or a public
/// certificate.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PayloadClass {
    /// Secret key material, written with mode 0600.
    Private,
    /// Public certificate material, written with mode 0644.
    Public,
}

impl PayloadClass {
    fn mode(self) -> u32 {
        match self {
            Self::Private => PRIVATE_MODE,
            Self::Public => PUBLIC_MODE,
        }
    }

    fn is_private(self) -> bool {
        matches!(self, Self::Private)
    }
}

/// The fixed identity of one private payload to archive.
struct PrivateFileSpec<'a> {
    kind: PrivateKind,
    /// Logical destination: a data-relative file name, `tls-cert`, or
    /// `tls-key`.
    target: &'a str,
    /// Fixed name inside `private/files/`.
    archive_name: &'a str,
    /// Whether the payload is key material or a public certificate.
    class: PayloadClass,
    /// Whether a symlinked source is accepted.
    symlinks: SymlinkPolicy,
}

/// One validated private file ready to be written into a backup.
struct PrivateBackupFile {
    kind: PrivateKind,
    /// Logical destination: a data-relative file name, `tls-cert`, or
    /// `tls-key`.
    target: String,
    /// Fixed name inside `private/files/`.
    archive_name: String,
    class: PayloadClass,
    data: Vec<u8>,
}

impl PrivateBackupFile {
    fn archive_path(&self) -> String {
        format!("{PRIVATE_FILES_DIR}/{}", self.archive_name)
    }
}

fn data_dir_file_is_private(name: &str) -> bool {
    !matches!(name, "webui_pub.pem" | "oc_id_pub.pem" | "ocid_pub.pem")
}

fn data_dir_payload_class(name: &str) -> PayloadClass {
    if data_dir_file_is_private(name) {
        PayloadClass::Private
    } else {
        PayloadClass::Public
    }
}

fn collect_private_backup_files(context: &Context) -> Result<Vec<PrivateBackupFile>, CtlError> {
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    let mut total = 0_u64;

    for name in DATA_DIR_PRIVATE_FILES {
        let source = context.data_dir.join(name);
        match std::fs::symlink_metadata(&source) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(CtlError::message(format!(
                    "refusing to back up symlinked private file {}; use a regular file",
                    source.display()
                )));
            }
            Ok(metadata) if metadata.is_file() => {
                add_private_backup_file(
                    &mut files,
                    &mut seen,
                    &mut total,
                    &PrivateFileSpec {
                        kind: PrivateKind::DataDir,
                        target: name,
                        archive_name: name,
                        class: data_dir_payload_class(name),
                        symlinks: SymlinkPolicy::Reject,
                    },
                    &source,
                )?;
            }
            Ok(_) => {
                return Err(CtlError::message(format!(
                    "private file {} is not a regular file",
                    source.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }

    for (kind, target, archive_name, class, configured) in [
        (
            PrivateKind::TlsCertificate,
            TLS_CERT_TARGET,
            "tls-cert.pem",
            PayloadClass::Public,
            context.config.server.tls.cert_path.as_deref(),
        ),
        (
            PrivateKind::TlsPrivateKey,
            TLS_KEY_TARGET,
            "tls-key.pem",
            PayloadClass::Private,
            context.config.server.tls.key_path.as_deref(),
        ),
    ] {
        let Some(configured) = configured.map(str::trim).filter(|value| !value.is_empty()) else {
            continue;
        };
        let source = PathBuf::from(configured);
        let metadata = match std::fs::metadata(&source) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(CtlError::message(format!(
                    "configured {target} file {} does not exist",
                    source.display()
                )));
            }
            Err(error) => return Err(error.into()),
        };
        if !metadata.is_file() {
            return Err(CtlError::message(format!(
                "configured {target} file {} is not a regular file",
                source.display()
            )));
        }
        // TLS paths are explicit configuration and may be managed symlinks.
        add_private_backup_file(
            &mut files,
            &mut seen,
            &mut total,
            &PrivateFileSpec {
                kind,
                target,
                archive_name,
                class,
                symlinks: SymlinkPolicy::Follow,
            },
            &source,
        )?;
    }

    Ok(files)
}

fn add_private_backup_file(
    files: &mut Vec<PrivateBackupFile>,
    seen: &mut HashSet<PathBuf>,
    total: &mut u64,
    spec: &PrivateFileSpec<'_>,
    source: &Path,
) -> Result<(), CtlError> {
    if !spec.symlinks.follows() {
        let metadata = std::fs::symlink_metadata(source)?;
        if metadata.file_type().is_symlink() {
            return Err(CtlError::message(format!(
                "refusing to back up symlinked private file {}",
                source.display()
            )));
        }
    }
    let canonical = std::fs::canonicalize(source)?;
    if !seen.insert(canonical) {
        return Ok(());
    }

    let metadata = std::fs::metadata(source)?;
    if !metadata.is_file() {
        return Err(CtlError::message(format!(
            "private file {} is not a regular file",
            source.display()
        )));
    }
    if metadata.len() > MAX_PRIVATE_FILE_BYTES {
        return Err(CtlError::message(format!(
            "private file {} exceeds the {MAX_PRIVATE_FILE_BYTES}-byte file limit",
            source.display()
        )));
    }
    if total.saturating_add(metadata.len()) > MAX_PRIVATE_TOTAL_BYTES {
        return Err(CtlError::message(format!(
            "private files exceed the {MAX_PRIVATE_TOTAL_BYTES}-byte total limit"
        )));
    }
    let data = read_private_bytes(source, spec.symlinks)?;
    *total = total.saturating_add(u64::try_from(data.len()).unwrap_or(u64::MAX));

    files.push(PrivateBackupFile {
        kind: spec.kind,
        target: spec.target.to_string(),
        archive_name: spec.archive_name.to_string(),
        class: spec.class,
        data,
    });
    Ok(())
}

fn write_private_tree(root: &Path, files: &[PrivateBackupFile]) -> Result<(), CtlError> {
    let files_root = root.join("files");
    std::fs::create_dir_all(&files_root).map_err(|error| {
        CtlError::message(format!(
            "failed to create private backup directory {}: {error}",
            files_root.display()
        ))
    })?;
    set_mode(root, PRIVATE_DIRECTORY_MODE)?;
    set_mode(&files_root, PRIVATE_DIRECTORY_MODE)?;

    for file in files {
        write_new_file_mode(
            &files_root.join(&file.archive_name),
            &file.data,
            file.class.mode(),
        )?;
    }

    let entries = files
        .iter()
        .map(|file| {
            json!({
                "kind": file.kind.manifest_name(),
                "path": file.archive_path(),
                "target": file.target,
                "mode": file.class.mode(),
            })
        })
        .collect::<Vec<_>>();
    let manifest = json!({
        "format": PRIVATE_MANIFEST_FORMAT,
        "version": PRIVATE_MANIFEST_VERSION,
        "entries": entries,
    });
    let bytes = serde_json::to_vec_pretty(&manifest).map_err(|error| {
        CtlError::message(format!("failed to encode private manifest: {error}"))
    })?;
    write_new_file_mode(&root.join("manifest.json"), &bytes, PRIVATE_MODE)?;
    Ok(())
}

fn write_new_file_mode(path: &Path, data: &[u8], mode: u32) -> Result<(), CtlError> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    let mut file = options.open(path).map_err(|error| {
        CtlError::message(format!(
            "failed to create private file {}: {error}",
            path.display()
        ))
    })?;
    file.write_all(data).map_err(|error| {
        CtlError::message(format!(
            "failed to write private file {}: {error}",
            path.display()
        ))
    })?;
    file.sync_all().map_err(|error| {
        CtlError::message(format!(
            "failed to sync private file {}: {error}",
            path.display()
        ))
    })?;
    set_mode(path, mode).map_err(|error| {
        CtlError::message(format!(
            "failed to set mode on private file {}: {error}",
            path.display()
        ))
    })?;
    Ok(())
}

fn set_mode(path: &Path, mode: u32) -> Result<(), CtlError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
    Ok(())
}

/// Restore a backup created by [`backup`]. The live database and bookshelf are
/// replaced.
///
/// A directory and a tar archive are both accepted. The format is detected
/// from the path when it is not specified explicitly; explicit
/// [`BackupFormat::Tar`] requires a file and [`BackupFormat::Directory`]
/// requires a directory.
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "the signature mirrors the CLI flags one-for-one; the dispatch in lib.rs passes clap fields directly"
)]
#[expect(
    clippy::print_stdout,
    reason = "restore reports its result to the operator on stdout"
)]
pub(crate) fn restore(
    context: &Context,
    path: &Path,
    yes: bool,
    format: Option<BackupFormat>,
    pg_options: Option<&str>,
    restore_private_keys: bool,
    private_only: bool,
) -> Result<(), CtlError> {
    let confirmation = if yes {
        Confirmation::AssumeYes
    } else {
        Confirmation::Interactive
    };
    let private_keys = if restore_private_keys {
        PrivateKeys::Restore
    } else {
        PrivateKeys::Skip
    };
    if private_only && !private_keys.restores() {
        return Err(CtlError::message(
            "--private-only requires --restore-private-keys",
        ));
    }

    let format = match (format, path.is_dir()) {
        (Some(format), _) => format,
        (None, true) => BackupFormat::Directory,
        (None, false) if path.is_file() => BackupFormat::Tar,
        (None, false) => {
            return Err(CtlError::message(format!(
                "backup {} does not exist or is neither a directory nor a tar archive",
                path.display()
            )));
        }
    };

    if pg_options.is_some() && context.config.database.driver == DatabaseDriver::Sqlite {
        println!("note: --pg-options is ignored for the sqlite backend.");
    }

    match format {
        BackupFormat::Directory => {
            if !path.is_dir() {
                return Err(CtlError::message(format!(
                    "--format directory requires a backup directory, but {} is not a directory",
                    path.display()
                )));
            }
            if private_only {
                restore_private_only(context, path, confirmation)?;
            } else {
                restore_directory(context, path, confirmation, pg_options, private_keys)?;
            }
        }
        BackupFormat::Tar => {
            if !path.is_file() {
                return Err(CtlError::message(format!(
                    "--format tar requires a backup file, but {} is not a file",
                    path.display()
                )));
            }
            let staging = tempfile::Builder::new()
                .prefix("microwave-restore-")
                .tempdir()?;
            extract_tar(path, staging.path())?;
            if private_only {
                restore_private_only(context, staging.path(), confirmation)?;
            } else {
                restore_directory(
                    context,
                    staging.path(),
                    confirmation,
                    pg_options,
                    private_keys,
                )?;
            }
        }
    }

    if private_only {
        println!("Restored private files from {}", path.display());
    } else {
        println!("Restored from {}", path.display());
    }
    Ok(())
}

/// Restore only the `private/` subtree. The database and bookshelf are not
/// touched, so an operator can retry a failed private apply without replaying
/// metadata. The manifest and destinations are validated and staged first.
#[expect(
    clippy::print_stdout,
    reason = "the command reports the restore result on stdout"
)]
#[expect(
    clippy::print_stderr,
    reason = "the destructive-operation warning belongs on stderr"
)]
fn restore_private_only(
    context: &Context,
    path: &Path,
    confirmation: Confirmation,
) -> Result<(), CtlError> {
    let staged = stage_private_restore(context, path)?;
    let total = staged.entries.len();
    if total == 0 {
        println!("no private payload files are present; nothing to restore.");
        return Ok(());
    }
    eprintln!(
        "warning: restoring private keys/certificates can invalidate existing clients and break a running server; {total} file(s) will be applied. The database and bookshelf will NOT be restored."
    );
    confirm_destructive("private key restore", confirmation.assumed())?;

    match apply_private_restore(staged) {
        Ok(count) => {
            println!(
                "restored {count} private payload file(s); restart the server to load the restored key/certificate material."
            );
            Ok(())
        }
        Err(error) => Err(CtlError::message(format!(
            "private key restore failed: {error}. The database and bookshelf were not touched; fix the reported problem and retry with --private-only."
        ))),
    }
}

#[expect(
    clippy::print_stdout,
    reason = "the command reports the private restore result on stdout"
)]
#[expect(
    clippy::print_stderr,
    reason = "skipped-key and destructive-operation warnings belong on stderr"
)]
fn restore_directory(
    context: &Context,
    path: &Path,
    confirmation: Confirmation,
    pg_options: Option<&str>,
    private_keys: PrivateKeys,
) -> Result<(), CtlError> {
    // Validate the private manifest and stage its payload before the database
    // or live bookshelf is touched. A malformed manifest therefore fails while
    // the live installation is still intact, even when tar extraction already
    // succeeded.
    let staged_private = if private_keys.restores() {
        Some(stage_private_restore(context, path)?)
    } else {
        if private_material_present(path) {
            eprintln!(
                "warning: backup contains private key/certificate material under {PRIVATE_DIR}/, but --restore-private-keys was not given; skipping it. Existing target key files are untouched."
            );
        }
        None
    };

    // Validate and copy the backup bookshelf before the database or live
    // bookshelf is touched. A symlink/FIFO (or any read error) in the backup
    // must fail here, while the live installation is still intact.
    let staged_bookshelf = stage_bookshelf(context, &path.join(BOOKSHELF_DIR))?;

    if let Some(private) = &staged_private {
        if !private.entries.is_empty() {
            eprintln!(
                "warning: restoring private keys/certificates can invalidate existing clients and break a running server; {} file(s) will be applied after the database and bookshelf restore.",
                private.entries.len()
            );
        }
    }

    match context.config.database.driver {
        DatabaseDriver::Sqlite => restore_sqlite(context, path, confirmation)?,
        DatabaseDriver::Postgres => restore_postgres(context, path, confirmation, pg_options)?,
    }

    swap_bookshelf(context, staged_bookshelf)?;

    if let Some(private) = staged_private {
        match apply_private_restore(private) {
            Ok(count) => {
                if count > 0 {
                    println!(
                        "restored {count} private payload file(s); restart the server to load the restored key/certificate material."
                    );
                }
            }
            Err(error) => {
                return Err(CtlError::message(format!(
                    "private key restore failed: {error}. The database and bookshelf were restored and remain intact; no database/bookshelf replay is needed. Fix the reported problem and retry with --restore-private-keys --private-only."
                )));
            }
        }
    }
    Ok(())
}

fn private_material_present(path: &Path) -> bool {
    std::fs::symlink_metadata(path.join(PRIVATE_DIR)).is_ok()
        || std::fs::symlink_metadata(path.join(PRIVATE_MANIFEST)).is_ok()
}

/// A validated copy of the backup bookshelf, ready to replace the live one.
///
/// The temp directory must stay alive until the rename; dropping it removes the
/// staged tree.
type StagedBookshelf = Option<(tempfile::TempDir, PathBuf)>;

fn stage_bookshelf(context: &Context, source: &Path) -> Result<StagedBookshelf, CtlError> {
    match std::fs::symlink_metadata(source) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(CtlError::message(format!(
                "backup bookshelf {} is a symlink; refusing to restore it",
                source.display()
            )));
        }
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            return Err(CtlError::message(format!(
                "backup bookshelf {} is not a directory",
                source.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }

    context.prepare_data_dir()?;
    let staging = tempfile::Builder::new()
        .prefix(".microwave-restore-bookshelf-")
        .tempdir_in(&context.data_dir)?;
    let staged = staging.path().join(BOOKSHELF_DIR);
    copy_dir_all(source, &staged)?;
    Ok(Some((staging, staged)))
}

/// Replace the live bookshelf only after the database restore succeeded.
///
/// The staged tree is renamed into place, keeping the old tree under a
/// sidecar name until the rename succeeds so a failure does not lose it.
fn swap_bookshelf(context: &Context, staged: StagedBookshelf) -> Result<(), CtlError> {
    let bookshelf = context.data_dir.join(BOOKSHELF_DIR);
    let Some((_staging, staged_bookshelf)) = staged else {
        // A backup without a bookshelf intentionally leaves the installation
        // without one, matching the previous restore semantics.
        remove_path(&bookshelf)?;
        return Ok(());
    };

    let had_live = match std::fs::symlink_metadata(&bookshelf) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    let old = sidecar(
        &bookshelf,
        &format!(".restore-old-{}", Uuid::new_v4().simple()),
    );
    if had_live {
        std::fs::rename(&bookshelf, &old)?;
    }

    if let Err(error) = std::fs::rename(&staged_bookshelf, &bookshelf) {
        if had_live {
            let _ = std::fs::rename(&old, &bookshelf);
        }
        return Err(error.into());
    }

    remove_path(&old)?;
    Ok(())
}

/// A validated private destination with its new contents staged beside the
/// canonical target.
struct PrivateRestoreEntry {
    target: PathBuf,
    mode: u32,
    temporary: PathBuf,
    backup: Option<PathBuf>,
    old_mode: Option<u32>,
    /// A mode-0700 staging directory in the target parent, so new payloads and
    /// old-content backups stay on the target filesystem for atomic rename.
    staging: Option<tempfile::TempDir>,
    /// False only when a rollback failed and the backup must be preserved for
    /// operator recovery.
    cleanup_backup: bool,
}

struct StagedPrivateRestore {
    entries: Vec<PrivateRestoreEntry>,
}

impl Drop for StagedPrivateRestore {
    fn drop(&mut self) {
        for entry in &self.entries {
            let _ = std::fs::remove_file(&entry.temporary);
            if entry.cleanup_backup {
                if let Some(backup) = &entry.backup {
                    let _ = std::fs::remove_file(backup);
                }
            }
        }
    }
}

fn stage_private_restore(
    context: &Context,
    backup: &Path,
) -> Result<StagedPrivateRestore, CtlError> {
    validate_private_backup_root(backup)?;
    let manifest = read_private_manifest(backup)?;
    let raw_entries = manifest
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(|| CtlError::message(format!("{PRIVATE_MANIFEST} has no entries array")))?;

    // Reject a symlinked private/files directory before any referenced payload
    // is opened.
    preflight_private_files_root(backup)?;

    // Resolve the configured data directory before constructing destinations.
    // A data_dir that is itself a symlink is valid and is resolved to its
    // canonical directory, matching server startup.
    let data_dir = canonical_data_dir(context)?;

    let entries = parse_private_restore_entries(context, backup, &data_dir, raw_entries)?;
    stage_private_destinations(entries)
}

/// Check that the backup's `private/` tree has exactly the expected entries and
/// that the manifest is a regular file, before anything is read from it.
fn validate_private_backup_root(backup: &Path) -> Result<(), CtlError> {
    let private_root = backup.join(PRIVATE_DIR);
    match std::fs::symlink_metadata(&private_root) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(CtlError::message(format!(
                "backup private directory {} is a symlink; refusing to restore it",
                private_root.display()
            )));
        }
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            return Err(CtlError::message(format!(
                "backup private path {} is not a directory",
                private_root.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(CtlError::message(format!(
                "backup {} does not contain {PRIVATE_MANIFEST}; it was probably created without --include-private-keys", backup.display()
            )));
        }
        Err(error) => return Err(error.into()),
    }

    let private_entries = std::fs::read_dir(&private_root).map_err(|error| {
        CtlError::message(format!(
            "failed to inspect backup private directory {}: {error}",
            private_root.display()
        ))
    })?;
    for entry in private_entries {
        let entry = entry.map_err(|error| {
            CtlError::message(format!(
                "failed to inspect backup private directory {}: {error}",
                private_root.display()
            ))
        })?;
        let name = entry.file_name();
        let name = name.to_str().ok_or_else(|| {
            CtlError::message("backup private directory contains a non-UTF-8 name")
        })?;
        if name != "manifest.json" && name != "files" {
            return Err(CtlError::message(format!(
                "backup private directory contains unexpected entry {name:?}; expected manifest.json and files/"
            )));
        }
    }

    let manifest_path = backup.join(PRIVATE_MANIFEST);
    match std::fs::symlink_metadata(&manifest_path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(CtlError::message(format!(
                "backup {PRIVATE_MANIFEST} is a symlink; refusing to restore it"
            )));
        }
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            return Err(CtlError::message(format!(
                "backup {PRIVATE_MANIFEST} is not a regular file"
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(CtlError::message(format!(
                "backup {} does not contain {PRIVATE_MANIFEST}; it was probably created without --include-private-keys", backup.display()
            )));
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

/// Read the backup's private manifest and reject an unknown format or version.
fn read_private_manifest(backup: &Path) -> Result<Value, CtlError> {
    let manifest_path = backup.join(PRIVATE_MANIFEST);
    let bytes = read_regular_private_file(&manifest_path)?;
    let manifest: Value = serde_json::from_slice(&bytes)
        .map_err(|error| CtlError::message(format!("invalid {PRIVATE_MANIFEST}: {error}")))?;
    let format = manifest
        .get("format")
        .and_then(Value::as_str)
        .ok_or_else(|| CtlError::message(format!("{PRIVATE_MANIFEST} has no format")))?;
    if format != PRIVATE_MANIFEST_FORMAT {
        return Err(CtlError::message(format!(
            "unsupported private manifest format {format:?}; expected {PRIVATE_MANIFEST_FORMAT:?}"
        )));
    }
    let version = manifest
        .get("version")
        .and_then(Value::as_u64)
        .ok_or_else(|| CtlError::message(format!("{PRIVATE_MANIFEST} has no version")))?;
    if version != u64::from(PRIVATE_MANIFEST_VERSION) {
        return Err(CtlError::message(format!(
            "unsupported private manifest version {version}; this build supports {PRIVATE_MANIFEST_VERSION}"
        )));
    }
    Ok(manifest)
}

/// Parse and validate every manifest entry into a staged private destination
/// with its payload. Destinations are resolved here exactly once.
fn parse_private_restore_entries(
    context: &Context,
    backup: &Path,
    data_dir: &Path,
    raw_entries: &[Value],
) -> Result<Vec<(PrivateRestoreEntry, Vec<u8>, PrivateKind)>, CtlError> {
    let mut entries = Vec::with_capacity(raw_entries.len());
    let mut seen_paths = HashSet::new();
    let mut seen_targets = HashSet::new();
    let mut total = 0_u64;

    for raw_entry in raw_entries {
        let kind_name = manifest_field(raw_entry, "kind")?;
        let kind = match kind_name {
            "data-dir" => PrivateKind::DataDir,
            "tls-cert" => PrivateKind::TlsCertificate,
            "tls-key" => PrivateKind::TlsPrivateKey,
            other => {
                return Err(CtlError::message(format!(
                    "private manifest contains unknown kind {other:?}"
                )));
            }
        };
        let archive_path = manifest_field(raw_entry, "path")?.to_string();
        private_manifest_file_name(&archive_path).ok_or_else(|| {
            CtlError::message(format!(
                "private manifest path {archive_path:?} is not {PRIVATE_FILES_DIR}/<file>"
            ))
        })?;
        if !seen_paths.insert(archive_path.clone()) {
            return Err(CtlError::message(format!(
                "private manifest repeats path {archive_path:?}"
            )));
        }
        let target = manifest_field(raw_entry, "target")?.to_string();
        let mode = raw_entry
            .get("mode")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                CtlError::message(format!(
                    "private manifest entry {archive_path:?} has no numeric mode"
                ))
            })?;

        let (destination, expected_mode) =
            resolve_private_destination(context, data_dir, kind, &target)?;
        if mode != u64::from(expected_mode) {
            return Err(CtlError::message(format!(
                "private manifest entry {archive_path:?} has mode {mode:o}; expected {expected_mode:o}"
            )));
        }
        if !seen_targets.insert(destination.clone()) {
            return Err(CtlError::message(format!(
                "private manifest maps more than one file to {}",
                destination.display()
            )));
        }

        let source = backup.join(&archive_path);
        let data = read_regular_private_file(&source)?;
        let size = u64::try_from(data.len()).unwrap_or(u64::MAX);
        if total.saturating_add(size) > MAX_PRIVATE_TOTAL_BYTES {
            return Err(CtlError::message(format!(
                "private files exceed the {MAX_PRIVATE_TOTAL_BYTES}-byte total limit"
            )));
        }
        total = total.saturating_add(size);

        entries.push((
            PrivateRestoreEntry {
                target: destination,
                mode: expected_mode,
                temporary: PathBuf::new(),
                backup: None,
                old_mode: None,
                staging: None,
                cleanup_backup: true,
            },
            data,
            kind,
        ));
    }

    validate_private_files_directory(backup, &seen_paths)?;

    Ok(entries)
}

/// Resolve one manifest entry to its destination and the mode that entry must
/// carry. Data-directory targets are allowlisted file names; TLS targets are
/// the configured certificate/key paths.
fn resolve_private_destination(
    context: &Context,
    data_dir: &Path,
    kind: PrivateKind,
    target: &str,
) -> Result<(PathBuf, u32), CtlError> {
    match kind {
        PrivateKind::DataDir => {
            let fixed = DATA_DIR_PRIVATE_FILES
                .iter()
                .copied()
                .find(|name| *name == target)
                .ok_or_else(|| {
                    CtlError::message(format!(
                        "private manifest target {target:?} is not an allowlisted data-directory file"
                    ))
                })?;
            Ok((data_dir.join(fixed), data_dir_payload_class(fixed).mode()))
        }
        PrivateKind::TlsCertificate => {
            if target != TLS_CERT_TARGET {
                return Err(CtlError::message(format!(
                    "private manifest tls-cert target must be {TLS_CERT_TARGET:?}, got {target:?}"
                )));
            }
            Ok((resolve_tls_target(context, kind)?, PUBLIC_MODE))
        }
        PrivateKind::TlsPrivateKey => {
            if target != TLS_KEY_TARGET {
                return Err(CtlError::message(format!(
                    "private manifest tls-key target must be {TLS_KEY_TARGET:?}, got {target:?}"
                )));
            }
            Ok((resolve_tls_target(context, kind)?, PRIVATE_MODE))
        }
    }
}

/// Preflight and stage every private destination before the database or
/// bookshelf is touched. Destinations were resolved exactly once when the
/// manifest was parsed. This creates missing parent directories, validates the
/// pinned final target without following new symlinks, and writes the new
/// payload plus any previous target into a private staging directory.
fn stage_private_destinations(
    entries: Vec<(PrivateRestoreEntry, Vec<u8>, PrivateKind)>,
) -> Result<StagedPrivateRestore, CtlError> {
    let mut staged = StagedPrivateRestore {
        entries: Vec::with_capacity(entries.len()),
    };
    let mut seen_targets = HashSet::new();

    for (mut entry, data, kind) in entries {
        let parent = entry
            .target
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty());
        let Some(parent) = parent else {
            return Err(CtlError::message(format!(
                "private target {} has no parent directory",
                entry.target.display()
            )));
        };
        ensure_private_directory(parent, kind.parent_symlinks())?;

        if !seen_targets.insert(entry.target.clone()) {
            return Err(CtlError::message(format!(
                "private manifest maps more than one file to {}",
                entry.target.display()
            )));
        }

        stage_one_private_destination(&mut entry, &data)?;
        staged.entries.push(entry);
    }

    Ok(staged)
}

fn stage_one_private_destination(
    entry: &mut PrivateRestoreEntry,
    data: &[u8],
) -> Result<(), CtlError> {
    let parent = entry
        .target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| {
            CtlError::message(format!(
                "private target {} has no parent directory",
                entry.target.display()
            ))
        })?;
    let staging = tempfile::Builder::new()
        .prefix(".microwave-private-restore-")
        .tempdir_in(parent)
        .map_err(|error| {
            CtlError::message(format!(
                "failed to create private staging directory in {}: {error}",
                parent.display()
            ))
        })?;
    set_mode(staging.path(), PRIVATE_DIRECTORY_MODE)?;

    let temporary = staging.path().join("new");
    write_new_file_mode(&temporary, data, entry.mode)?;

    match std::fs::symlink_metadata(&entry.target) {
        Ok(metadata) if metadata.is_file() => {
            let old_data = read_private_bytes(&entry.target, SymlinkPolicy::Reject)?;
            let backup = staging.path().join("old");
            write_new_file_mode(&backup, &old_data, PRIVATE_MODE)?;
            entry.old_mode = Some(file_mode(&metadata));
            entry.backup = Some(backup);
        }
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(CtlError::message(format!(
                "private target {} became a symlink after destination resolution; refusing to follow or replace it",
                entry.target.display()
            )));
        }
        Ok(metadata) if metadata.is_dir() => {
            return Err(CtlError::message(format!(
                "private target {} is a directory; refusing to replace it",
                entry.target.display()
            )));
        }
        Ok(_) => {
            return Err(CtlError::message(format!(
                "private target {} is not a regular file",
                entry.target.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(CtlError::message(format!(
                "failed to inspect private target {}: {error}",
                entry.target.display()
            )));
        }
    }

    entry.temporary = temporary;
    entry.staging = Some(staging);
    Ok(())
}

fn file_mode(metadata: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o777
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        PRIVATE_MODE
    }
}

fn canonical_data_dir(context: &Context) -> Result<PathBuf, CtlError> {
    context.prepare_data_dir()?;
    let canonical = std::fs::canonicalize(&context.data_dir).map_err(|error| {
        CtlError::message(format!(
            "failed to resolve data directory {}: {error}",
            context.data_dir.display()
        ))
    })?;
    let metadata = std::fs::metadata(&canonical).map_err(|error| {
        CtlError::message(format!(
            "failed to inspect data directory {}: {error}",
            canonical.display()
        ))
    })?;
    if !metadata.is_dir() {
        return Err(CtlError::message(format!(
            "data directory {} is not a directory",
            canonical.display()
        )));
    }
    Ok(canonical)
}

/// Resolve a configured TLS target. A final-target symlink (for example a
/// Let's Encrypt `live/.../cert.pem` link into `archive/...`) is allowed and
/// replaced at its canonical regular-file target, preserving the symlink.
fn resolve_tls_target(context: &Context, kind: PrivateKind) -> Result<PathBuf, CtlError> {
    let configured = configured_tls_path(context, kind)?;
    match std::fs::symlink_metadata(&configured) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let resolved = std::fs::canonicalize(&configured).map_err(|error| {
                CtlError::message(format!(
                    "configured TLS target symlink {} does not resolve: {error}",
                    configured.display()
                ))
            })?;
            let metadata = std::fs::metadata(&resolved).map_err(|error| {
                CtlError::message(format!(
                    "failed to inspect configured TLS target {}: {error}",
                    resolved.display()
                ))
            })?;
            if !metadata.is_file() {
                return Err(CtlError::message(format!(
                    "configured TLS target {} resolves to a non-file",
                    configured.display()
                )));
            }
            Ok(resolved)
        }
        Ok(metadata) if metadata.is_file() => std::fs::canonicalize(&configured).map_err(|error| {
            CtlError::message(format!(
                "failed to resolve configured TLS target {}: {error}",
                configured.display()
            ))
        }),
        Ok(metadata) if metadata.is_dir() => Err(CtlError::message(format!(
            "configured TLS target {} is a directory",
            configured.display()
        ))),
        Ok(_) => Err(CtlError::message(format!(
            "configured TLS target {} is not a regular file",
            configured.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            pin_missing_target(&configured)
        }
        Err(error) => Err(CtlError::message(format!(
            "failed to inspect configured TLS target {}: {error}",
            configured.display()
        ))),
    }
}

/// Pin a missing target by canonicalizing its nearest existing ancestor and
/// appending the missing components. This keeps a managed parent symlink (for
/// example `live/current -> archive`) resolved once at preflight time.
fn pin_missing_target(path: &Path) -> Result<PathBuf, CtlError> {
    let mut missing = Vec::new();
    let mut current = path;
    loop {
        match std::fs::symlink_metadata(current) {
            Ok(_) => {
                if !missing.is_empty() {
                    let metadata = std::fs::metadata(current).map_err(|error| {
                        CtlError::message(format!(
                            "failed to inspect configured TLS target ancestor {}: {error}",
                            current.display()
                        ))
                    })?;
                    if !metadata.is_dir() {
                        return Err(CtlError::message(format!(
                            "configured TLS target ancestor {} is not a directory",
                            current.display()
                        )));
                    }
                }
                let mut pinned = std::fs::canonicalize(current).map_err(|error| {
                    CtlError::message(format!(
                        "failed to resolve configured TLS target ancestor {}: {error}",
                        current.display()
                    ))
                })?;
                for component in missing.iter().rev() {
                    pinned.push(component);
                }
                return Ok(pinned);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let name = current.file_name().ok_or_else(|| {
                    CtlError::message(format!(
                        "configured TLS target {} has no resolvable parent",
                        path.display()
                    ))
                })?;
                missing.push(name.to_os_string());
                let Some(parent) = current.parent() else {
                    return Err(CtlError::message(format!(
                        "configured TLS target {} has no existing ancestor",
                        path.display()
                    )));
                };
                current = if parent.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    parent
                };
            }
            Err(error) => {
                return Err(CtlError::message(format!(
                    "failed to inspect configured TLS target ancestor {}: {error}",
                    current.display()
                )))
            }
        }
    }
}

fn manifest_field<'a>(value: &'a Value, key: &str) -> Result<&'a str, CtlError> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| CtlError::message(format!("private manifest entry has no string {key}")))
}

fn private_manifest_file_name(value: &str) -> Option<&str> {
    let path = Path::new(value);
    let components = path.components().collect::<Vec<_>>();
    if components.len() != 3
        || components[0].as_os_str() != "private"
        || components[1].as_os_str() != "files"
    {
        return None;
    }
    match components[2] {
        Component::Normal(name) => name.to_str(),
        _ => None,
    }
}

fn configured_tls_path(context: &Context, kind: PrivateKind) -> Result<PathBuf, CtlError> {
    let (label, value) = match kind {
        PrivateKind::TlsCertificate => {
            ("server.tls.cert_path", &context.config.server.tls.cert_path)
        }
        PrivateKind::TlsPrivateKey => ("server.tls.key_path", &context.config.server.tls.key_path),
        PrivateKind::DataDir => unreachable!("data-dir entries do not use configured TLS paths"),
    };
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            CtlError::message(format!(
                "backup contains private TLS material but {label} is not configured; set it in the configuration used for restore"
            ))
        })
}

fn preflight_private_files_root(backup: &Path) -> Result<(), CtlError> {
    let files_root = backup.join(PRIVATE_FILES_DIR);
    match std::fs::symlink_metadata(&files_root) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(CtlError::message(format!(
            "backup {PRIVATE_FILES_DIR} is a symlink; refusing to restore it"
        ))),
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(CtlError::message(format!(
            "backup {PRIVATE_FILES_DIR} is not a directory"
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(CtlError::message(format!(
            "failed to inspect backup {PRIVATE_FILES_DIR}: {error}"
        ))),
    }
}

fn validate_private_files_directory(
    backup: &Path,
    referenced: &HashSet<String>,
) -> Result<(), CtlError> {
    let files_root = backup.join(PRIVATE_FILES_DIR);
    match std::fs::symlink_metadata(&files_root) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(CtlError::message(format!(
                "backup {PRIVATE_FILES_DIR} is a symlink; refusing to restore it"
            )));
        }
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            return Err(CtlError::message(format!(
                "backup {PRIVATE_FILES_DIR} is not a directory"
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if referenced.is_empty() {
                return Ok(());
            }
            return Err(CtlError::message(format!(
                "backup {PRIVATE_FILES_DIR} directory is missing"
            )));
        }
        Err(error) => {
            return Err(CtlError::message(format!(
                "failed to inspect backup {PRIVATE_FILES_DIR}: {error}"
            )))
        }
    }

    let mut seen = HashSet::new();
    let file_entries = std::fs::read_dir(&files_root).map_err(|error| {
        CtlError::message(format!(
            "failed to inspect backup private files {}: {error}",
            files_root.display()
        ))
    })?;
    for entry in file_entries {
        let entry = entry.map_err(|error| {
            CtlError::message(format!(
                "failed to inspect backup private files {}: {error}",
                files_root.display()
            ))
        })?;
        let name = entry
            .file_name()
            .to_str()
            .map(str::to_string)
            .ok_or_else(|| {
                CtlError::message("backup private files directory contains a non-UTF-8 name")
            })?;
        let metadata = std::fs::symlink_metadata(entry.path()).map_err(|error| {
            CtlError::message(format!(
                "failed to inspect backup private file {}: {error}",
                entry.path().display()
            ))
        })?;
        if metadata.file_type().is_symlink() {
            return Err(CtlError::message(format!(
                "backup private file {} is a symlink; refusing to restore it",
                entry.path().display()
            )));
        }
        if !metadata.is_file() {
            return Err(CtlError::message(format!(
                "backup private file {} is not a regular file",
                entry.path().display()
            )));
        }
        let path = format!("{PRIVATE_FILES_DIR}/{name}");
        if !referenced.contains(&path) {
            return Err(CtlError::message(format!(
                "backup contains unreferenced private file {path}"
            )));
        }
        seen.insert(path);
    }
    for path in referenced {
        if !seen.contains(path) {
            return Err(CtlError::message(format!(
                "private manifest references missing file {path}"
            )));
        }
    }
    Ok(())
}

fn read_regular_private_file(path: &Path) -> Result<Vec<u8>, CtlError> {
    let metadata = std::fs::symlink_metadata(path).map_err(|error| {
        CtlError::message(format!(
            "failed to inspect private payload {}: {error}",
            path.display()
        ))
    })?;
    if metadata.file_type().is_symlink() {
        return Err(CtlError::message(format!(
            "refusing to restore symlinked private file {}",
            path.display()
        )));
    }
    if !metadata.is_file() {
        return Err(CtlError::message(format!(
            "private file {} is not a regular file",
            path.display()
        )));
    }
    if metadata.len() > MAX_PRIVATE_FILE_BYTES {
        return Err(CtlError::message(format!(
            "private file {} exceeds the {MAX_PRIVATE_FILE_BYTES}-byte file limit",
            path.display()
        )));
    }
    read_private_bytes(path, SymlinkPolicy::Reject)
}

/// Read a private file. When the policy rejects symlinks, `O_NOFOLLOW` closes
/// the check-then-open race for data-directory candidates and restore payloads;
/// `O_NONBLOCK` keeps a swapped-in FIFO from blocking before the metadata check
/// rejects it.
fn read_private_bytes(path: &Path, symlinks: SymlinkPolicy) -> Result<Vec<u8>, CtlError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        if !symlinks.follows() {
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
    }
    #[cfg(not(unix))]
    let _ = symlinks;

    let mut file = options.open(path).map_err(|error| {
        CtlError::message(format!(
            "failed to open private file {}: {error}",
            path.display()
        ))
    })?;
    let metadata = file.metadata().map_err(|error| {
        CtlError::message(format!(
            "failed to inspect open private file {}: {error}",
            path.display()
        ))
    })?;
    if !metadata.is_file() {
        return Err(CtlError::message(format!(
            "private file {} is not a regular file",
            path.display()
        )));
    }
    if metadata.len() > MAX_PRIVATE_FILE_BYTES {
        return Err(CtlError::message(format!(
            "private file {} exceeds the {MAX_PRIVATE_FILE_BYTES}-byte file limit",
            path.display()
        )));
    }
    let mut data = Vec::new();
    file.read_to_end(&mut data).map_err(|error| {
        CtlError::message(format!(
            "failed to read private file {}: {error}",
            path.display()
        ))
    })?;
    Ok(data)
}

/// Commit staged private files as a set. On an ordinary commit failure, files
/// already applied in this run are restored from their temporary backups.
/// The message reports how many of how many were applied and which target
/// failed; an unsafe rollback is reported explicitly rather than claimed.
fn apply_private_restore(mut staged: StagedPrivateRestore) -> Result<usize, CtlError> {
    let total = staged.entries.len();

    #[cfg(debug_assertions)]
    let fail_after = std::env::var("MW_CTL_TEST_PRIVATE_APPLY_FAIL_AFTER")
        .ok()
        .and_then(|value| value.parse::<usize>().ok());
    #[cfg(debug_assertions)]
    let set_mode_fail_after = std::env::var("MW_CTL_TEST_PRIVATE_SET_MODE_FAIL_AFTER")
        .ok()
        .and_then(|value| value.parse::<usize>().ok());

    for index in 0..total {
        let target = staged.entries[index].target.clone();
        let temporary = staged.entries[index].temporary.clone();
        let mode = staged.entries[index].mode;

        #[cfg(debug_assertions)]
        if fail_after == Some(index) {
            let error = std::io::Error::other("test-only private apply failpoint");
            return Err(private_apply_error(
                index,
                total,
                &target,
                &error,
                &mut staged.entries[..index],
            ));
        }

        #[cfg(windows)]
        let mut removed_target = false;
        #[cfg(windows)]
        if target.exists() {
            if let Err(error) = std::fs::remove_file(&target) {
                return Err(private_apply_error(
                    index,
                    total,
                    &target,
                    &error,
                    &mut staged.entries[..index],
                ));
            }
            removed_target = true;
        }
        if let Err(error) = std::fs::rename(&temporary, &target) {
            // On Windows the target was unlinked before the rename, so the
            // failing entry no longer has any content and its backup must be
            // part of the rollback. On Unix the failing rename leaves the old
            // target untouched, so only earlier entries are restored.
            #[cfg(windows)]
            let rollback_end = if removed_target { index + 1 } else { index };
            #[cfg(not(windows))]
            let rollback_end = index;
            return Err(private_apply_error(
                index,
                total,
                &target,
                &error,
                &mut staged.entries[..rollback_end],
            ));
        }
        #[cfg(debug_assertions)]
        let mode_result = if set_mode_fail_after == Some(index) {
            Err(CtlError::message(
                "test-only private target mode failure after rename",
            ))
        } else {
            set_mode(&target, mode)
        };
        #[cfg(not(debug_assertions))]
        let mode_result = set_mode(&target, mode);
        if let Err(error) = mode_result {
            let error = std::io::Error::other(error.to_string());
            // The rename already changed the content, so count this entry as
            // applied even though its final mode could not be set.
            return Err(private_apply_error(
                index + 1,
                total,
                &target,
                &error,
                &mut staged.entries[..=index],
            ));
        }
    }

    // Keep every previous-target backup until the whole set has committed.
    for entry in &staged.entries {
        if let Some(backup) = &entry.backup {
            let _ = std::fs::remove_file(backup);
        }
    }
    Ok(total)
}

fn private_apply_error(
    applied: usize,
    total: usize,
    target: &Path,
    error: &std::io::Error,
    rollback: &mut [PrivateRestoreEntry],
) -> CtlError {
    let rollback_errors = rollback_private_entries(rollback);
    let rollback = if rollback_errors.is_empty() {
        "rolled back the private files already applied in this run".to_string()
    } else {
        format!(
            "rollback failed for {}: {}; partial private state may remain",
            rollback_errors.len(),
            rollback_errors.join("; ")
        )
    };
    CtlError::message(format!(
        "applied {applied} of {total} private payload file(s); failed while applying {}: {error}; {rollback}", target.display()
    ))
}

fn rollback_private_entries(entries: &mut [PrivateRestoreEntry]) -> Vec<String> {
    let mut errors = Vec::new();
    for entry in entries.iter_mut().rev() {
        match entry.backup.clone() {
            Some(backup) => {
                #[cfg(windows)]
                {
                    let _ = std::fs::remove_file(&entry.target);
                }
                if let Err(error) = std::fs::rename(&backup, &entry.target) {
                    // Preserve the only old copy. Prefer a sibling file; if
                    // that also fails, keep the private staging directory.
                    let preserved = entry.target.parent().map(|parent| {
                        parent.join(format!(
                            ".microwave-private-backup-preserved-{}",
                            Uuid::new_v4().simple()
                        ))
                    });
                    let mut preserved_path = None;
                    if let Some(preserved) = &preserved {
                        if std::fs::rename(&backup, preserved).is_ok() {
                            preserved_path = Some(preserved.clone());
                        }
                    }
                    entry.cleanup_backup = false;
                    if let Some(preserved) = preserved_path {
                        entry.backup = Some(preserved.clone());
                        errors.push(format!(
                            "{}: {error}; previous contents preserved at {}",
                            entry.target.display(),
                            preserved.display()
                        ));
                    } else if let Some(staging) = entry.staging.take() {
                        let kept = staging.keep();
                        errors.push(format!(
                            "{}: {error}; previous contents preserved at {}",
                            entry.target.display(),
                            kept.join("old").display()
                        ));
                    } else {
                        errors.push(format!(
                            "{}: {error}; previous contents preserved at {}",
                            entry.target.display(),
                            backup.display()
                        ));
                    }
                    continue;
                }
                if let Some(mode) = entry.old_mode {
                    if let Err(error) = set_mode(&entry.target, mode) {
                        errors.push(format!("{} mode: {error}", entry.target.display()));
                    }
                }
            }
            None => {
                if let Err(error) = std::fs::remove_file(&entry.target) {
                    if error.kind() != std::io::ErrorKind::NotFound {
                        errors.push(format!("{}: {error}", entry.target.display()));
                    }
                }
            }
        }
    }
    errors
}

/// Create missing parent directories with mode 0700. Existing directories are
/// left alone. A symlink component is followed only for explicitly configured
/// TLS paths; data-directory private writes refuse it.
fn ensure_private_directory(path: &Path, symlinks: SymlinkPolicy) -> Result<(), CtlError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            if symlinks.follows() && std::fs::metadata(path).is_ok_and(|target| target.is_dir()) {
                return Ok(());
            }
            Err(CtlError::message(format!(
                "private target parent {} is a symlink; refusing to follow it",
                path.display()
            )))
        }
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(CtlError::message(format!(
            "private target parent {} is not a directory",
            path.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    ensure_private_directory(parent, symlinks)?;
                }
            }
            std::fs::create_dir(path).map_err(|error| {
                CtlError::message(format!(
                    "failed to create private target parent {}: {error}",
                    path.display()
                ))
            })?;
            set_mode(path, PRIVATE_DIRECTORY_MODE).map_err(|error| {
                CtlError::message(format!(
                    "failed to set mode on private target parent {}: {error}",
                    path.display()
                ))
            })?;
            Ok(())
        }
        Err(error) => Err(CtlError::message(format!(
            "failed to inspect private target parent {}: {error}",
            path.display()
        ))),
    }
}

/// Extract a backup tar archive into a staging directory.
///
/// Only the files this command writes are accepted: the database snapshot or
/// dump, the `bookshelf/` tree, and the fixed `private/manifest.json` +
/// `private/files/<file>` layout. Absolute paths, `..`, symlinks, hard links,
/// devices, FIFOs, and unknown entries are rejected, so a malformed or hostile
/// archive cannot write outside the staging directory or plant a link that a
/// later live-data replacement would follow. Private entry sizes are checked
/// from the tar header before any payload is extracted.
fn extract_tar(path: &Path, destination: &Path) -> Result<(), CtlError> {
    let file = std::fs::File::open(path).map_err(|error| {
        CtlError::message(format!(
            "failed to open backup archive {}: {error}",
            path.display()
        ))
    })?;
    let mut archive = tar::Archive::new(file);
    let mut saw_payload = false;
    let mut private_total = 0_u64;

    for entry in archive.entries().map_err(|error| {
        CtlError::message(format!(
            "failed to read backup archive {}: {error}",
            path.display()
        ))
    })? {
        let mut entry = entry.map_err(|error| {
            CtlError::message(format!(
                "invalid backup archive entry in {}: {error}",
                path.display()
            ))
        })?;
        let entry_path = entry
            .path()
            .map_err(|error| {
                CtlError::message(format!(
                    "invalid backup archive path in {}: {error}",
                    path.display()
                ))
            })?
            .into_owned();
        if !allowed_tar_entry(&entry_path) {
            return Err(CtlError::message(format!(
                "backup archive contains an unexpected entry {}; expected {DATABASE_FILE}, {POSTGRES_DUMP_FILE}, {BOOKSHELF_DIR}/, {PRIVATE_MANIFEST}, or {PRIVATE_FILES_DIR}/<file>", entry_path.display()
            )));
        }

        let entry_type = entry.header().entry_type();
        if !entry_type.is_file() && !entry_type.is_dir() {
            return Err(CtlError::message(format!(
                "backup archive entry {} is not a regular file or directory",
                entry_path.display()
            )));
        }

        if entry_type.is_file()
            && (is_private_tar_payload(&entry_path) || entry_path == Path::new(PRIVATE_MANIFEST))
        {
            let size = entry.header().size()?;
            if size > MAX_PRIVATE_FILE_BYTES {
                return Err(CtlError::message(format!(
                    "backup archive private entry {} exceeds the {MAX_PRIVATE_FILE_BYTES}-byte file limit", entry_path.display()
                )));
            }
            private_total = private_total.saturating_add(size);
            if private_total > MAX_PRIVATE_TOTAL_BYTES {
                return Err(CtlError::message(format!(
                    "backup archive private entries exceed the {MAX_PRIVATE_TOTAL_BYTES}-byte total limit"
                )));
            }
        }

        if !entry.unpack_in(destination)? {
            return Err(CtlError::message(format!(
                "backup archive entry {} escapes the extraction directory",
                entry_path.display()
            )));
        }
        saw_payload = true;
    }

    if !saw_payload {
        return Err(CtlError::message(format!(
            "backup archive {} is empty",
            path.display()
        )));
    }
    Ok(())
}

fn allowed_tar_entry(path: &Path) -> bool {
    if path.as_os_str().is_empty() || path.is_absolute() {
        return false;
    }
    if path
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return false;
    }
    if path == Path::new(DATABASE_FILE)
        || path == Path::new(POSTGRES_DUMP_FILE)
        || path == Path::new(CONFIG_FILE)
        || path.starts_with(BOOKSHELF_DIR)
    {
        return true;
    }

    // The private subtree has a fixed layout: a manifest plus regular payload
    // files directly under private/files/. Nested private entries stay
    // rejected so extraction cannot create a tree a later write would follow.
    if path == Path::new(PRIVATE_DIR)
        || path == Path::new(PRIVATE_MANIFEST)
        || path == Path::new(PRIVATE_FILES_DIR)
    {
        return true;
    }
    is_private_tar_payload(path)
}

fn is_private_tar_payload(path: &Path) -> bool {
    match path.strip_prefix(PRIVATE_FILES_DIR) {
        Ok(relative) => {
            !relative.as_os_str().is_empty()
                && relative
                    .components()
                    .all(|component| matches!(component, Component::Normal(_)))
                && relative.components().count() == 1
        }
        Err(_) => false,
    }
}

fn restore_sqlite(
    context: &Context,
    path: &Path,
    confirmation: Confirmation,
) -> Result<(), CtlError> {
    let database_path = context.sqlite_path()?;
    let database_backup = path.join(DATABASE_FILE);
    if !database_backup.is_file() {
        return Err(CtlError::message(format!(
            "backup {} does not contain {}",
            path.display(),
            DATABASE_FILE
        )));
    }
    SqliteStore::verify_database(&database_backup)?;

    if same_path(&database_backup, database_path) {
        return Err(CtlError::message(
            "the backup database is the live database; choose a separate backup directory",
        ));
    }

    confirm_restore(
        &format!("sqlite:{}", database_path.display()),
        None,
        None,
        confirmation,
    )?;

    context.prepare_data_dir()?;
    if let Some(parent) = database_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    // Stage the snapshot before touching the live files so a failed copy does
    // not leave the database half-replaced.
    let staged = sidecar(
        database_path,
        &format!(".restore-{}", Uuid::new_v4().simple()),
    );
    std::fs::copy(&database_backup, &staged)?;

    remove_file(database_path)?;
    remove_file(&sidecar(database_path, "-wal"))?;
    remove_file(&sidecar(database_path, "-shm"))?;
    std::fs::rename(&staged, database_path)?;

    // Open the restored database so it is migrated to the current schema and
    // any incompatibility is reported before the command succeeds.
    SqliteStore::open(database_path)?;
    Ok(())
}

fn restore_postgres(
    context: &Context,
    path: &Path,
    confirmation: Confirmation,
    pg_options: Option<&str>,
) -> Result<(), CtlError> {
    let dump = path.join(POSTGRES_DUMP_FILE);
    if !dump.is_file() {
        return Err(CtlError::message(format!(
            "backup {} does not contain {}",
            path.display(),
            POSTGRES_DUMP_FILE
        )));
    }

    let dump_arg = dump.to_str().ok_or_else(|| {
        CtlError::message(format!("backup path {} is not valid UTF-8", dump.display()))
    })?;

    let target = PgTarget::parse(&context.database_url)?;
    // Validate the archive and read its source database name before dropping
    // any live object. The TOC is captured, not printed.
    let toc = pg_restore_list(dump_arg, &target)?;
    let archive_database = archive_database(&toc);
    confirm_restore(
        &format!("PostgreSQL {}", target.display()),
        archive_database,
        target.database(),
        confirmation,
    )?;
    let extra = parse_pg_options(pg_options, PgTool::Restore)?;
    let mut args: Vec<String> = vec![
        "--clean".into(),
        "--if-exists".into(),
        "--no-owner".into(),
        "--no-privileges".into(),
        "--single-transaction".into(),
        "--no-password".into(),
    ];
    args.extend(extra);
    args.extend([
        "--dbname".to_string(),
        target.url().to_string(),
        dump_arg.to_string(),
    ]);
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_tool("pg_restore", &arg_refs, &target)?;
    Ok(())
}

fn pg_restore_list(dump_arg: &str, target: &PgTarget) -> Result<String, CtlError> {
    let mut command = Command::new("pg_restore");
    command.args(["--list", dump_arg]);
    target.apply_environment(&mut command);
    let output = command.output().map_err(|error| {
        CtlError::message(format!(
            "failed to run pg_restore: {error}; install the PostgreSQL client tools or use a separate backup workflow"
        ))
    })?;
    if !output.status.success() {
        return Err(CtlError::message(format!(
            "pg_restore --list failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn archive_database(toc: &str) -> Option<&str> {
    toc.lines().find_map(|line| {
        line.trim_start_matches(';')
            .trim()
            .strip_prefix("dbname:")
            .map(str::trim)
            .filter(|value| !value.is_empty())
    })
}

#[expect(
    clippy::print_stdout,
    reason = "the confirm prompt names the credential-free restore target on stdout"
)]
#[expect(
    clippy::print_stderr,
    reason = "the database-mismatch warning belongs on stderr"
)]
fn confirm_restore(
    target: &str,
    archive_database: Option<&str>,
    target_database: Option<&str>,
    confirmation: Confirmation,
) -> Result<(), CtlError> {
    println!("Restore target: {target}");
    if let Some(archive_database) = archive_database {
        let archive_database = normalize_database_name(archive_database);
        println!("Backup database: {archive_database}");
        if let Some(target_database) = target_database {
            let target_database = normalize_database_name(target_database);
            if !database_names_match(&archive_database, &target_database) {
                if !confirmation.assumed() {
                    return Err(CtlError::message(format!(
                        "backup was created from database {archive_database:?} but the target is {target_database:?}; re-run with --yes only after verifying the target"
                    )));
                }
                eprintln!(
                    "warning: backup database {archive_database:?} differs from target {target_database:?}; continuing because --yes was given"
                );
            }
        } else {
            println!("Target database: client default (archive source is {archive_database})");
        }
    }
    confirm_destructive("restore", confirmation.assumed())
}

fn database_names_match(archive_database: &str, target_database: &str) -> bool {
    normalize_database_name(archive_database) == normalize_database_name(target_database)
}

/// Require an explicit confirmation for an operation that replaces or merges
/// into live metadata.
///
/// The caller prints a credential-free target first. In non-interactive
/// environments this fails unless `yes` (the `--yes` flag) is set.
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "the `--yes` flag is forwarded verbatim from commands.rs, which is outside this file's scope"
)]
#[expect(
    clippy::print_stdout,
    reason = "the interactive confirmation prompt is the command's stdout output"
)]
pub(crate) fn confirm_destructive(action: &str, yes: bool) -> Result<(), CtlError> {
    if yes {
        return Ok(());
    }
    if !std::io::stdin().is_terminal() {
        return Err(CtlError::message(format!(
            "{action} is destructive or merges into live metadata and stdin is not a terminal; re-run with --yes after verifying the target"
        )));
    }
    print!("Type 'yes' to continue: ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if answer.trim() == "yes" {
        Ok(())
    } else {
        Err(CtlError::message(format!("{action} cancelled")))
    }
}

fn run_tool(program: &str, args: &[&str], target: &PgTarget) -> Result<(), CtlError> {
    let mut command = Command::new(program);
    command.args(args);
    target.apply_environment(&mut command);
    let status = command.status().map_err(|error| {
        CtlError::message(format!(
            "failed to run {program}: {error}; install the PostgreSQL client tools or use a separate backup workflow"
        ))
    })?;
    if status.success() {
        Ok(())
    } else {
        Err(CtlError::message(format!("{program} exited with {status}")))
    }
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

fn same_path(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn remove_file(path: &Path) -> Result<(), CtlError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn remove_path(path: &Path) -> Result<(), CtlError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => {
            std::fs::remove_dir_all(path)?;
            Ok(())
        }
        Ok(_) => remove_file(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn copy_dir_all(source: &Path, destination: &Path) -> Result<(), CtlError> {
    std::fs::create_dir_all(destination)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        // `DirEntry::file_type` does not follow symlinks. Reject everything
        // that is not a regular file or directory so a link cannot leak a file
        // from outside the bookshelf and a FIFO/device cannot block or hang the
        // copy.
        let file_type = entry.file_type()?;
        let path = entry.path();
        if file_type.is_symlink() {
            return Err(CtlError::message(format!(
                "refusing to copy symlink {}; backup and restore only handle regular files and directories",
                path.display()
            )));
        }
        if file_type.is_dir() {
            copy_dir_all(&path, &target)?;
        } else if file_type.is_file() {
            copy_regular_file(&path, &target)?;
        } else {
            return Err(CtlError::message(format!(
                "refusing to copy {}; it is not a regular file or directory",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Copy one regular file without following a symlink that may have replaced it
/// after the directory entry type check.
///
/// `O_NOFOLLOW` rejects a swapped-in symlink and `O_NONBLOCK` keeps a swapped-in
/// FIFO from blocking before the metadata check rejects it. Directories still
/// have a narrow check-then-traverse window because this iterates with relative
/// paths rather than `openat`; bookshelf trees are expected to be quiescent
/// while a backup or restore runs.
#[cfg(unix)]
fn copy_regular_file(source: &Path, destination: &Path) -> Result<(), CtlError> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let mut input = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(source)?;
    let metadata = input.metadata()?;
    if !metadata.is_file() {
        return Err(CtlError::message(format!(
            "refusing to copy {}; it is not a regular file",
            source.display()
        )));
    }

    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(destination)?;
    std::io::copy(&mut input, &mut output)?;
    std::fs::set_permissions(
        destination,
        std::fs::Permissions::from_mode(metadata.permissions().mode() & 0o777),
    )?;
    Ok(())
}

#[cfg(not(unix))]
fn copy_regular_file(source: &Path, destination: &Path) -> Result<(), CtlError> {
    std::fs::copy(source, destination)?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PgTool {
    Dump,
    Restore,
}

impl PgTool {
    fn program(self) -> &'static str {
        match self {
            Self::Dump => "pg_dump",
            Self::Restore => "pg_restore",
        }
    }

    /// Options this CLI already controls or that only apply to the other tool.
    fn controlled_options(self) -> &'static [&'static str] {
        match self {
            Self::Dump => &[
                "-f",
                "--file",
                "-F",
                "--format",
                "-d",
                "--dbname",
                "-h",
                "--host",
                "-p",
                "--port",
                "-U",
                "--username",
                "-W",
                "--password",
                "--no-password",
                "-a",
                "--data-only",
                "-s",
                "--schema-only",
                "-C",
                "--create",
                "-c",
                "--clean",
                "-1",
                "--single-transaction",
                "-l",
                "--list",
            ],
            Self::Restore => &[
                "-f",
                "--file",
                "-F",
                "--format",
                "-d",
                "--dbname",
                "-h",
                "--host",
                "-p",
                "--port",
                "-U",
                "--username",
                "-W",
                "--password",
                "--no-password",
                "-c",
                "--clean",
                "--if-exists",
                "-1",
                "--single-transaction",
                "-l",
                "--list",
                "-L",
                "--use-list",
                "-e",
                "--exit-on-error",
                "--no-owner",
                "--no-privileges",
            ],
        }
    }
}

/// Split and validate a `--pg-options` value.
///
/// Values are tokenized on whitespace and passed directly to the child
/// process; there is no shell. Options that this CLI sets itself (or that
/// belong only to the other PostgreSQL tool) are rejected with a clear error
/// rather than producing a confusing failure halfway through a backup.
fn parse_pg_options(value: Option<&str>, tool: PgTool) -> Result<Vec<String>, CtlError> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(Vec::new());
    };

    let mut parsed = Vec::new();
    for token in value.split_whitespace() {
        if token == "--" {
            return Err(CtlError::message(
                "--pg-options must not contain the `--` option terminator".to_string(),
            ));
        }
        if !token.starts_with('-') {
            return Err(CtlError::message(format!(
                "--pg-options value {token:?} is not an option; pass flags such as `--no-sync` or `-Z9`"
            )));
        }
        let name = token.split_once('=').map_or(token, |(name, _)| name);
        let controlled = tool
            .controlled_options()
            .iter()
            .any(|option| *option == name || short_option_with_value(token, option));
        if controlled {
            return Err(CtlError::message(format!(
                "--pg-options cannot include {token:?}; {} controls that option",
                tool.program()
            )));
        }
        parsed.push(token.to_string());
    }
    Ok(parsed)
}

/// Match an attached short-option value such as `-fout.dump`.
fn short_option_with_value(token: &str, option: &str) -> bool {
    option.len() == 2
        && option.starts_with('-')
        && !option.starts_with("--")
        && token.starts_with(option)
        && token.len() > option.len()
        && !token.starts_with("--")
}

#[cfg(test)]
mod tests {
    use super::{
        allowed_tar_entry, archive_database, data_dir_file_is_private, database_names_match,
        default_backup_path, parse_pg_options, replace_private_backup_tree_with,
        rollback_private_entries, stage_private_destinations, BackupFormat, PgTool, PrivateKind,
        PrivateRestoreEntry, PrivateTreeSwapFailure, DATA_DIR_PRIVATE_FILES,
    };
    use std::path::{Path, PathBuf};

    #[test]
    fn reads_the_database_name_from_a_pg_restore_toc() {
        let toc = ";     dbname: microwave%2Dprod\n;     TOC Entries: 12\n";
        assert_eq!(archive_database(toc), Some("microwave%2Dprod"));
    }

    #[test]
    fn compares_normalized_database_names() {
        assert!(database_names_match("microwave%2Dprod", "microwave-prod"));
        assert!(database_names_match("/microwave", "microwave"));
        assert!(!database_names_match("microwave", "other"));
    }

    #[test]
    fn only_accepts_the_expected_backup_layout_in_a_tar_archive() {
        assert!(allowed_tar_entry(Path::new("microwave.db")));
        assert!(allowed_tar_entry(Path::new("microwave.dump")));
        assert!(allowed_tar_entry(Path::new("microwave-config.json")));
        assert!(allowed_tar_entry(Path::new("bookshelf")));
        assert!(allowed_tar_entry(Path::new(
            "bookshelf/organization-abc/checksum-def"
        )));
        assert!(allowed_tar_entry(Path::new("private")));
        assert!(allowed_tar_entry(Path::new("private/manifest.json")));
        assert!(allowed_tar_entry(Path::new("private/files")));
        assert!(allowed_tar_entry(Path::new("private/files/pivotal.pem")));

        assert!(!allowed_tar_entry(Path::new("private/other.json")));
        assert!(!allowed_tar_entry(Path::new("private/files/nested/key")));
        assert!(!allowed_tar_entry(Path::new("../microwave.db")));
        assert!(!allowed_tar_entry(Path::new(
            "bookshelf/../../microwave.db"
        )));
        assert!(!allowed_tar_entry(Path::new("/etc/passwd")));
        assert!(!allowed_tar_entry(Path::new("pivotal.pem")));
        assert!(!allowed_tar_entry(Path::new("")));
    }

    #[test]
    fn default_backup_paths_are_timestamped() {
        let directory = default_backup_path(BackupFormat::Directory);
        let name = directory.file_name().unwrap().to_string_lossy();
        assert!(
            name.starts_with("microwave-backup-"),
            "unexpected default: {name}"
        );
        assert!(directory.extension().is_none());

        let archive = default_backup_path(BackupFormat::Tar);
        let name = archive.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("microwave-backup-"));
        assert_eq!(
            archive.extension().and_then(|value| value.to_str()),
            Some("tar")
        );
    }

    #[test]
    fn accepts_supported_pg_options_and_rejects_managed_ones() {
        assert_eq!(
            parse_pg_options(Some("--no-sync -Z9"), PgTool::Dump).unwrap(),
            vec!["--no-sync".to_string(), "-Z9".to_string()]
        );
        assert!(parse_pg_options(Some("--file=/tmp/other.dump"), PgTool::Dump).is_err());
        assert!(parse_pg_options(Some("-f/tmp/other.dump"), PgTool::Dump).is_err());
        assert!(parse_pg_options(Some("--clean"), PgTool::Dump).is_err());
        assert!(parse_pg_options(Some("value"), PgTool::Dump).is_err());
        assert!(parse_pg_options(Some("--format=plain"), PgTool::Restore).is_err());
        assert!(parse_pg_options(Some("--no-data"), PgTool::Restore).is_ok());
        assert_eq!(
            parse_pg_options(None, PgTool::Dump).unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn private_allowlist_matches_the_migration_source_allowlist() {
        const MIGRATE_ARCHIVE: &str = include_str!("../../microwave-migrate/src/archive.rs");
        let start = MIGRATE_ARCHIVE
            .find("const DATA_DIR_PRIVATE_FILES")
            .expect("migrate data-dir allowlist");
        let block = &MIGRATE_ARCHIVE[start..];
        let block = &block[..block.find("];").expect("allowlist terminator")];
        let migrate = block.split('"').skip(1).step_by(2).collect::<Vec<_>>();
        assert_eq!(migrate, DATA_DIR_PRIVATE_FILES);
    }

    #[test]
    fn private_allowlist_matches_the_migration_data_dir_set() {
        let expected = [
            "pivotal.pem",
            "pivotal.password",
            "objectstore.secret",
            "private-chef-secrets.json",
            "private_chef_secrets.json",
            "webui_priv.pem",
            "webui_pub.pem",
            "oc_id_priv.pem",
            "oc_id_pub.pem",
            "ocid_priv.pem",
            "ocid_pub.pem",
            "oc-id.pem",
            "oc_id.pem",
        ];
        assert_eq!(DATA_DIR_PRIVATE_FILES, expected);
        for public in ["webui_pub.pem", "oc_id_pub.pem", "ocid_pub.pem"] {
            assert!(!data_dir_file_is_private(public), "{public}");
        }
        for private in expected {
            if !matches!(private, "webui_pub.pem" | "oc_id_pub.pem" | "ocid_pub.pem") {
                assert!(data_dir_file_is_private(private), "{private}");
            }
        }
    }

    fn seed_old_private_tree(root: &Path) {
        let files = root.join("private/files");
        std::fs::create_dir_all(&files).unwrap();
        std::fs::write(
            root.join("private/manifest.json"),
            br#"{"format":"microwave-ctl-private-files","version":1,"entries":[]}"#,
        )
        .unwrap();
        std::fs::write(files.join("old.pem"), b"old-key-contents").unwrap();
    }

    fn hidden_old_tree(root: &Path) -> PathBuf {
        std::fs::read_dir(root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name().is_some_and(|name| {
                    name.to_string_lossy()
                        .starts_with(".microwave-private-old-")
                })
            })
            .expect("hidden old private tree")
    }

    #[test]
    fn new_tree_install_failure_restores_the_previous_private_tree() {
        let directory = tempfile::tempdir().unwrap();
        seed_old_private_tree(directory.path());
        let error = replace_private_backup_tree_with(
            directory.path(),
            Some(&[]),
            PrivateTreeSwapFailure::NewInstallRestoreOk,
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("previous private tree was restored"),
            "{error}"
        );
        assert_eq!(
            std::fs::read(directory.path().join("private/files/old.pem")).unwrap(),
            b"old-key-contents"
        );
    }

    #[test]
    fn new_tree_install_and_restore_failure_reports_the_preserved_old_path() {
        let directory = tempfile::tempdir().unwrap();
        seed_old_private_tree(directory.path());
        let error = replace_private_backup_tree_with(
            directory.path(),
            Some(&[]),
            PrivateTreeSwapFailure::NewInstallRestoreFails,
        )
        .unwrap_err()
        .to_string();
        let old = hidden_old_tree(directory.path());
        assert!(
            error.contains("destination has no private/ tree")
                && error.contains(&format!("{}", old.display()))
                && error.contains("Do not delete it"),
            "{error}"
        );
        assert!(!directory.path().join("private").exists());
        assert_eq!(
            std::fs::read(old.join("files/old.pem")).unwrap(),
            b"old-key-contents"
        );
    }

    #[test]
    fn default_cleanup_failure_reports_the_preserved_old_tree_without_a_new_tree() {
        let directory = tempfile::tempdir().unwrap();
        seed_old_private_tree(directory.path());
        let error = replace_private_backup_tree_with(
            directory.path(),
            None,
            PrivateTreeSwapFailure::CleanupOld,
        )
        .unwrap_err()
        .to_string();
        let old = hidden_old_tree(directory.path());
        assert!(
            error.contains("destination has no private/ tree")
                && error.contains("previous keys are preserved")
                && error.contains(&format!("{}", old.display()))
                && error.contains("Do not delete that path"),
            "{error}"
        );
        assert!(
            !error.contains("new private backup tree is installed"),
            "{error}"
        );
        assert!(!directory.path().join("private").exists());
        assert_eq!(
            std::fs::read(old.join("files/old.pem")).unwrap(),
            b"old-key-contents"
        );
    }

    #[test]
    fn successful_include_replacement_removes_the_superseded_tree() {
        let directory = tempfile::tempdir().unwrap();
        seed_old_private_tree(directory.path());
        replace_private_backup_tree_with(directory.path(), Some(&[]), PrivateTreeSwapFailure::None)
            .unwrap();
        assert!(directory.path().join("private/manifest.json").is_file());
        assert!(!directory.path().join("private/files/old.pem").exists());
        assert!(std::fs::read_dir(directory.path())
            .unwrap()
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".microwave-private-old-")));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_that_appears_before_staging_is_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("cert.pem");
        let outside = directory.path().join("outside.pem");
        std::fs::write(&target, b"old").unwrap();
        std::fs::write(&outside, b"outside-must-not-change").unwrap();
        std::fs::remove_file(&target).unwrap();
        std::os::unix::fs::symlink(&outside, &target).unwrap();

        let result = stage_private_destinations(vec![(
            PrivateRestoreEntry {
                target,
                mode: 0o644,
                temporary: PathBuf::new(),
                backup: None,
                old_mode: None,
                staging: None,
                cleanup_backup: true,
            },
            b"new".to_vec(),
            PrivateKind::TlsCertificate,
        )]);
        let error = match result {
            Ok(_) => panic!("a newly appeared target symlink must be rejected"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("became a symlink"), "{error}");
        assert_eq!(std::fs::read(&outside).unwrap(), b"outside-must-not-change");
    }

    #[test]
    fn failed_private_rollback_preserves_the_old_backup() {
        let directory = tempfile::tempdir().unwrap();
        let blocker = directory.path().join("blocker");
        std::fs::write(&blocker, b"not a directory").unwrap();
        let staging = tempfile::Builder::new()
            .prefix("staging-")
            .tempdir_in(directory.path())
            .unwrap();
        let backup = staging.path().join("old");
        std::fs::write(&backup, b"old-key-contents").unwrap();
        let staging_path = staging.path().to_path_buf();

        let mut entries = vec![PrivateRestoreEntry {
            target: blocker.join("target.pem"),
            mode: 0o600,
            temporary: staging.path().join("new"),
            backup: Some(backup.clone()),
            old_mode: Some(0o600),
            staging: Some(staging),
            cleanup_backup: true,
        }];
        let errors = rollback_private_entries(&mut entries);
        assert!(!errors.is_empty(), "expected a rollback error, got none");
        assert!(errors[0].contains("preserved at"), "{errors:?}");
        assert!(!entries[0].cleanup_backup);
        assert!(entries[0].staging.is_none());
        assert_eq!(std::fs::read(&backup).unwrap(), b"old-key-contents");
        std::fs::remove_dir_all(&staging_path).unwrap();
    }

    #[test]
    fn failed_private_rollback_uses_the_sibling_preserved_path_when_possible() {
        let directory = tempfile::tempdir().unwrap();
        let target_directory = directory.path().join("target-is-a-directory");
        std::fs::create_dir(&target_directory).unwrap();
        std::fs::write(target_directory.join("keep"), b"keep").unwrap();
        let staging = tempfile::Builder::new()
            .prefix("staging-")
            .tempdir_in(directory.path())
            .unwrap();
        let backup = staging.path().join("old");
        std::fs::write(&backup, b"old-key-contents").unwrap();

        let mut entries = vec![PrivateRestoreEntry {
            target: target_directory.clone(),
            mode: 0o600,
            temporary: staging.path().join("new"),
            backup: Some(backup.clone()),
            old_mode: Some(0o600),
            staging: Some(staging),
            cleanup_backup: true,
        }];
        let errors = rollback_private_entries(&mut entries);
        assert!(!errors.is_empty(), "expected a rollback error, got none");
        assert!(errors[0].contains("preserved at"), "{errors:?}");
        let preserved = entries[0].backup.clone().expect("preserved backup path");
        assert!(preserved
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(".microwave-private-backup-preserved-"));
        assert_eq!(std::fs::read(&preserved).unwrap(), b"old-key-contents");
        assert!(!entries[0].cleanup_backup);
        assert!(!backup.exists());
        std::fs::remove_file(preserved).unwrap();
        std::fs::remove_dir_all(target_directory).unwrap();
    }

    #[test]
    fn private_rollback_restores_overwritten_files_and_removes_new_ones() {
        let directory = tempfile::tempdir().unwrap();
        let overwritten = directory.path().join("overwritten.pem");
        let backup = directory.path().join("overwritten.bak");
        std::fs::write(&overwritten, b"new").unwrap();
        std::fs::write(&backup, b"old").unwrap();
        let created = directory.path().join("created.pem");
        std::fs::write(&created, b"created").unwrap();
        let mut entries = vec![
            PrivateRestoreEntry {
                target: overwritten.clone(),
                mode: 0o600,
                temporary: directory.path().join("ignored.tmp"),
                backup: Some(backup),
                old_mode: Some(0o640),
                staging: None,
                cleanup_backup: true,
            },
            PrivateRestoreEntry {
                target: created.clone(),
                mode: 0o600,
                temporary: directory.path().join("ignored2.tmp"),
                backup: None,
                old_mode: None,
                staging: None,
                cleanup_backup: true,
            },
        ];
        let errors = rollback_private_entries(&mut entries);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(std::fs::read(&overwritten).unwrap(), b"old");
        assert!(!created.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&overwritten)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o640
            );
        }
    }
}
