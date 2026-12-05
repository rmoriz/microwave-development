//! Command-line interface for exporting, importing, and crawling Microwave
//! Server migration snapshots.
//!
//! Subcommands report their progress on stdout and their problems on stderr;
//! the process exit code is the only status a script needs to inspect.

use clap::{Parser, Subcommand, ValueEnum};
use microwave_config::{Config, StorageCompression};
use microwave_migrate::{
    apply_knife_backup_plan_postgres_with_options, apply_knife_backup_plan_sqlite_with_options,
    apply_server_secrets, archive_secrets_included, export_archive_postgres_with_private_keys,
    export_archive_with_private_keys, export_postgres_with_options, export_with_options,
    from_api_with_options_with_summary, from_goiardi_with_options,
    import_archive_postgres_with_private_keys, import_archive_with_private_keys,
    import_postgres_with_compression, import_with_compression, prepare_knife_backup,
    prepare_server_secrets, read_snapshot, redacted_postgres_url, validate_postgres_url,
    Compression, FromApiOptions, GoiardiOptions, KnifeBackupApplyOptions, KnifeBackupPlan,
    MigrateError, PrivateKeyExportOptions, PrivateKeyImportOptions, SecretExport,
    ServerSecretsOptions, ServerSecretsPlan, DATABASE_FILE,
};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Debug, Parser)]
#[command(
    name = "microwave-migrate",
    version,
    about = "Export, import, and crawl Microwave Server migration snapshots"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Write a versioned JSON snapshot or a snapshot-plus-bookshelf archive.
    Export {
        /// Data directory containing microwave.db (SQLite).
        #[arg(
            long,
            value_name = "DIR",
            conflicts_with = "database_url",
            required_unless_present = "database_url"
        )]
        data_dir: Option<PathBuf>,
        /// PostgreSQL connection URL to export.
        #[arg(
            long,
            value_name = "URL",
            conflicts_with = "data_dir",
            required_unless_present = "data_dir"
        )]
        database_url: Option<String>,
        /// Snapshot file to write (exactly one of --output and --archive).
        #[arg(long, value_name = "FILE", conflicts_with = "archive")]
        output: Option<PathBuf>,
        /// Write a tar.gz archive containing snapshot.json and bookshelf/.
        #[arg(long, value_name = "FILE", conflicts_with = "output")]
        archive: Option<PathBuf>,
        /// Local bookshelf directory for a PostgreSQL --archive export.
        ///
        /// Defaults to `<data-dir>`/bookshelf for SQLite. S3/Garage objects are
        /// not fetched; replicate the bucket instead.
        #[arg(long, value_name = "DIR", requires = "archive")]
        bookshelf_dir: Option<PathBuf>,
        /// Include secret values: kvpair (secrets, sessions, maintenance),
        /// OAuth grants/tokens, and OAuth application secrets.
        #[arg(long)]
        include_secrets: bool,
        /// Include explicit private key and certificate files under secrets/.
        ///
        /// This reads `<data-dir>`/pivotal.pem, pivotal.password,
        /// objectstore.secret, private-chef-secrets.json, WebUI/oc-id key
        /// files, and the configured TLS cert/key paths. Off by default.
        #[arg(long, requires = "archive")]
        include_private_keys: bool,
        /// Configuration file used to find TLS certificate/key paths for
        /// --include-private-keys (and for import compression defaults).
        #[arg(long, value_name = "PATH")]
        config: Option<PathBuf>,
    },
    /// Import a snapshot or archive into a local store, creating it when needed.
    Import {
        /// Data directory containing (or receiving) microwave.db (SQLite).
        #[arg(
            long,
            value_name = "DIR",
            conflicts_with = "database_url",
            required_unless_present = "database_url"
        )]
        data_dir: Option<PathBuf>,
        /// PostgreSQL connection URL to import into.
        #[arg(
            long,
            value_name = "URL",
            conflicts_with = "data_dir",
            required_unless_present = "data_dir"
        )]
        database_url: Option<String>,
        /// Skip the interactive confirmation. Required when stdin is not a
        /// terminal.
        #[arg(long)]
        yes: bool,
        /// Snapshot file to read (exactly one of --input and --archive).
        #[arg(long, value_name = "FILE", conflicts_with = "archive")]
        input: Option<PathBuf>,
        /// Read a tar.gz archive containing snapshot.json and bookshelf/.
        #[arg(long, value_name = "FILE", conflicts_with = "input")]
        archive: Option<PathBuf>,
        /// Local bookshelf directory to replace for a PostgreSQL --archive
        /// import. Not used for SQLite, which uses `<data-dir>`/bookshelf.
        #[arg(long, value_name = "DIR", requires = "archive")]
        bookshelf_dir: Option<PathBuf>,
        /// Restore private key/certificate files under this directory instead
        /// of the configured data-dir/TLS paths.
        #[arg(long, value_name = "DIR", requires = "archive")]
        secrets_dir: Option<PathBuf>,
        /// Replace existing private key/certificate files. Can invalidate
        /// existing clients that use the old keys.
        #[arg(long, requires = "archive")]
        force: bool,
        /// Compression for imported `serialized_object` values.
        ///
        /// Without this flag the default comes from --config,
        /// `MW_CONFIG/./microwave.toml`, or `MW_STORAGE__COMPRESSION`.
        #[arg(long, value_enum, value_name = "MODE")]
        compression: Option<CompressionArg>,
        /// Configuration file used to resolve the default compression.
        #[arg(long, value_name = "PATH")]
        config: Option<PathBuf>,
    },
    /// Import a `knife ec backup` repository directory without an HTTP server.
    ImportKnifeBackup {
        /// Backup directory created by `knife ec backup`.
        #[arg(long, value_name = "DIR")]
        input: PathBuf,
        /// Data directory receiving microwave.db (SQLite).
        #[arg(
            long,
            value_name = "DIR",
            conflicts_with = "database_url",
            required_unless_present = "database_url"
        )]
        data_dir: Option<PathBuf>,
        /// PostgreSQL connection URL to import into.
        #[arg(
            long,
            value_name = "URL",
            conflicts_with = "data_dir",
            required_unless_present = "data_dir"
        )]
        database_url: Option<String>,
        /// Local object-store root for cookbook files.
        ///
        /// Defaults to `<data-dir>`/bookshelf for SQLite. Required with
        /// --database-url unless --dry-run is used.
        #[arg(long, value_name = "DIR")]
        bookshelf_dir: Option<PathBuf>,
        /// Import server-owned private material from this directory.
        ///
        /// Reads only allowlisted files: pivotal.pem, pivotal.password,
        /// `webui_priv.pem`, `webui_pub.pem`, objectstore.secret,
        /// private-chef-secrets.json/private_chef_secrets.json, TLS
        /// certificate/key candidates, and ca/ or nginx/ca/ certificates.
        #[arg(long, value_name = "DIR", conflicts_with = "secrets_archive")]
        secrets_dir: Option<PathBuf>,
        /// Import server-owned private material from a .tar/.tar.gz archive.
        #[arg(long, value_name = "FILE", conflicts_with = "secrets_dir")]
        secrets_archive: Option<PathBuf>,
        /// Target data directory for server secrets.
        ///
        /// Defaults to --data-dir for SQLite or `paths.data_dir` from the loaded
        /// configuration when --database-url is used.
        #[arg(long, value_name = "DIR")]
        secrets_target_dir: Option<PathBuf>,
        /// Explicit TLS certificate target path (must also be a source file).
        #[arg(long, value_name = "PATH")]
        tls_cert: Option<PathBuf>,
        /// Explicit TLS private-key target path (must also be a source file).
        #[arg(long, value_name = "PATH")]
        tls_key: Option<PathBuf>,
        /// Overwrite existing server-secret target files.
        #[arg(long)]
        force: bool,
        /// Reuse existing target users with the same username.
        ///
        /// Without this flag a username collision (for example a bootstrapped
        /// pivotal user) fails with a clear error.
        #[arg(long)]
        merge_users: bool,
        /// Replace ACLs and group membership for targets present in the backup.
        ///
        /// Without this flag imports are additive and revoked grants survive.
        #[arg(long)]
        replace_acls: bool,
        /// Replace credentials/admin/profile/default key for merged users.
        ///
        /// By default --merge-users keeps non-empty target credentials, admin
        /// state, profile fields, and an existing target default key.
        #[arg(long)]
        replace_user_credentials: bool,
        /// Skip the interactive confirmation. Required when stdin is not a
        /// terminal.
        #[arg(long)]
        yes: bool,
        /// Parse and validate the backup, print counts, and write nothing.
        #[arg(long)]
        dry_run: bool,
        /// Compression for imported `serialized_object` values.
        ///
        /// Without this flag the default comes from --config,
        /// `MW_CONFIG/./microwave.toml`, or `MW_STORAGE__COMPRESSION`.
        #[arg(long, value_enum, value_name = "MODE")]
        compression: Option<CompressionArg>,
        /// Configuration file used to resolve the default compression.
        #[arg(long, value_name = "PATH")]
        config: Option<PathBuf>,
    },
    /// Crawl a live legacy Chef Infra Server into a snapshot.
    FromApi {
        /// Base URL of the legacy server.
        #[arg(long, value_name = "URL")]
        url: String,
        /// Client or user name used to sign requests.
        #[arg(long, value_name = "NAME")]
        client_name: String,
        /// PEM private key used to sign requests.
        #[arg(long, value_name = "PATH")]
        key: PathBuf,
        /// Snapshot file to write.
        #[arg(long, value_name = "FILE")]
        output: PathBuf,
        /// Crawl only this organization.
        #[arg(long, value_name = "NAME")]
        org: Option<String>,
        /// X-Ops-Server-API-Version to send with every request.
        #[arg(long, value_name = "VERSION", default_value_t = 2)]
        api_version: u32,
        /// Download cookbook file blobs into this local object-store root.
        ///
        /// Files are written as organization-<`org_id>/checksum`-`<md5>`.
        /// Existing blobs are skipped. Without this flag only metadata and
        /// checksum references are crawled.
        #[arg(long, value_name = "DIR")]
        bookshelf_dir: Option<PathBuf>,
        /// PEM bundle of private CA certificates used to verify the legacy server.
        #[arg(long, value_name = "PATH")]
        ca_file: Option<PathBuf>,
        /// Disable TLS certificate verification (legacy self-signed servers only).
        ///
        /// The crawl is exposed to a network attacker. Prefer --ca-file.
        #[arg(long, conflicts_with = "ca_file")]
        insecure: bool,
    },
    /// Crawl a live goiardi server into a snapshot.
    FromGoiardi {
        /// Base URL of the goiardi server.
        #[arg(long, value_name = "URL")]
        url: String,
        /// User or client name used to sign requests.
        #[arg(long, value_name = "NAME")]
        client_name: String,
        /// PEM private key used to sign requests.
        #[arg(long, value_name = "PATH")]
        key: PathBuf,
        /// Target organization that every source object is mapped into.
        #[arg(long, value_name = "NAME")]
        org: String,
        /// Snapshot file to write.
        #[arg(long, value_name = "FILE")]
        output: PathBuf,
        /// Human-readable organization name; defaults to --org.
        #[arg(long, value_name = "NAME")]
        org_full_name: Option<String>,
        /// Download cookbook file blobs into this local object-store root.
        ///
        /// Files are written as organization-<`org_id>/checksum`-`<md5>`.
        /// Existing blobs are skipped. Without this flag only metadata and
        /// checksum references are crawled.
        #[arg(long, value_name = "DIR")]
        bookshelf_dir: Option<PathBuf>,
        /// SOCKS5 proxy for a source only reachable through a bastion.
        #[arg(long, value_name = "HOST:PORT")]
        socks5: Option<String>,
        /// Drop clients that have no node of the same name.
        #[arg(long)]
        skip_orphan_clients: bool,
        /// Let imported clients create, update, and delete data bags and items.
        ///
        /// On by default; pass this to grant read access only.
        #[arg(long)]
        no_client_data_bag_writes: bool,
        /// Crawl and count without writing the snapshot or copying blobs.
        #[arg(long)]
        dry_run: bool,
    },
}

/// A two-valued flag, so helpers that take several of them keep readable call
/// sites instead of a row of bare booleans.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Switch {
    /// The flag is set.
    On,
    /// The flag is not set.
    Off,
}

impl Switch {
    /// True when the flag is set.
    const fn is_on(self) -> bool {
        matches!(self, Self::On)
    }
}

impl From<bool> for Switch {
    fn from(value: bool) -> Self {
        if value {
            Self::On
        } else {
            Self::Off
        }
    }
}

#[expect(
    clippy::print_stderr,
    reason = "a failed command reports its error on stderr and nothing else"
)]
#[expect(
    clippy::too_many_lines,
    reason = "a single dispatch table that destructures every subcommand's clap fields"
)]
fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Export {
            data_dir,
            database_url,
            output,
            archive,
            bookshelf_dir,
            include_secrets,
            include_private_keys,
            config,
        } => export_command(
            data_dir,
            database_url,
            output.as_deref(),
            archive.as_deref(),
            bookshelf_dir.as_deref(),
            Switch::from(include_secrets),
            Switch::from(include_private_keys),
            config.as_deref(),
        ),
        Command::Import {
            data_dir,
            database_url,
            yes,
            input,
            archive,
            bookshelf_dir,
            secrets_dir,
            force,
            compression,
            config,
        } => import_command(
            data_dir,
            database_url,
            Switch::from(yes),
            input.as_deref(),
            archive.as_deref(),
            bookshelf_dir.as_deref(),
            secrets_dir.as_deref(),
            Switch::from(force),
            compression,
            config.as_deref(),
        ),
        Command::ImportKnifeBackup {
            input,
            data_dir,
            database_url,
            bookshelf_dir,
            secrets_dir,
            secrets_archive,
            secrets_target_dir,
            tls_cert,
            tls_key,
            force,
            merge_users,
            replace_acls,
            replace_user_credentials,
            yes,
            dry_run,
            compression,
            config,
        } => import_knife_backup_command(
            &input,
            data_dir,
            database_url,
            bookshelf_dir,
            secrets_dir,
            secrets_archive,
            secrets_target_dir,
            tls_cert.as_deref(),
            tls_key.as_deref(),
            Switch::from(force),
            Switch::from(merge_users),
            Switch::from(replace_acls),
            Switch::from(replace_user_credentials),
            Switch::from(yes),
            Switch::from(dry_run),
            compression,
            config.as_deref(),
        ),
        Command::FromApi {
            url,
            client_name,
            key,
            output,
            org,
            api_version,
            bookshelf_dir,
            ca_file,
            insecure,
        } => from_api_command(
            &url,
            &client_name,
            &key,
            &output,
            org,
            api_version,
            bookshelf_dir,
            ca_file,
            Switch::from(insecure),
        ),
        Command::FromGoiardi {
            url,
            client_name,
            key,
            org,
            output,
            org_full_name,
            bookshelf_dir,
            socks5,
            skip_orphan_clients,
            no_client_data_bag_writes,
            dry_run,
        } => from_goiardi_command(
            &url,
            &client_name,
            &key,
            &org,
            &output,
            org_full_name,
            bookshelf_dir,
            socks5,
            Switch::from(skip_orphan_clients),
            Switch::from(no_client_data_bag_writes),
            Switch::from(dry_run),
        ),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Crawl a legacy Chef Infra Server into `output`.
#[expect(
    clippy::too_many_arguments,
    reason = "the arguments mirror the FromApi subcommand's clap fields"
)]
#[expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "the crawl command reports its result and the disabled-TLS warning on the terminal"
)]
fn from_api_command(
    url: &str,
    client_name: &str,
    key: &Path,
    output: &Path,
    org: Option<String>,
    api_version: u32,
    bookshelf_dir: Option<PathBuf>,
    ca_file: Option<PathBuf>,
    insecure: Switch,
) -> Result<(), MigrateError> {
    let mut options = FromApiOptions::new(url, client_name, key, output);
    options.org = org;
    options.api_version = api_version;
    options.bookshelf_dir = bookshelf_dir;
    options.ca_file = ca_file;
    options.insecure = insecure.is_on();
    if options.insecure {
        eprintln!("warning: TLS certificate verification is disabled for this crawl");
    }
    from_api_with_options_with_summary(&options).map(|summary| {
        println!("Wrote legacy API snapshot to {}", output.display());
        if let Some(dir) = &options.bookshelf_dir {
            println!("Bookshelf: {}", dir.display());
            println!(
                "Cookbook blobs: {} downloaded, {} already present",
                summary.downloaded, summary.skipped
            );
        }
    })
}

/// Crawl a goiardi server into `output`.
#[expect(
    clippy::too_many_arguments,
    reason = "the arguments mirror the FromGoiardi subcommand's clap fields"
)]
#[expect(
    clippy::print_stderr,
    reason = "the crawler owns stdout, so the bookshelf note goes to stderr"
)]
fn from_goiardi_command(
    url: &str,
    client_name: &str,
    key: &Path,
    org: &str,
    output: &Path,
    org_full_name: Option<String>,
    bookshelf_dir: Option<PathBuf>,
    socks5: Option<String>,
    skip_orphan_clients: Switch,
    no_client_data_bag_writes: Switch,
    dry_run: Switch,
) -> Result<(), MigrateError> {
    let mut options = GoiardiOptions::new(url, client_name, key, output, org);
    options.org_full_name = org_full_name;
    options.bookshelf_dir = bookshelf_dir;
    options.socks5 = socks5;
    options.skip_orphan_clients = skip_orphan_clients.is_on();
    options.client_data_bag_writes = !no_client_data_bag_writes.is_on();
    options.dry_run = dry_run.is_on();
    from_goiardi_with_options(&options).map(|_| {
        // The crawler owns stdout (the snapshot path) and the crawl
        // table on stderr, blob counters included; the CLI only names
        // the bookshelf it was asked to fill.
        if let Some(dir) = &options.bookshelf_dir {
            if dry_run.is_on() {
                eprintln!("Bookshelf: {} (not copied on a dry run)", dir.display());
            } else {
                eprintln!("Bookshelf: {}", dir.display());
            }
        }
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "the arguments mirror the Export subcommand's clap fields"
)]
#[expect(
    clippy::print_stdout,
    reason = "an export reports where it wrote the snapshot and what it included"
)]
fn export_command(
    data_dir: Option<PathBuf>,
    database_url: Option<String>,
    output: Option<&Path>,
    archive: Option<&Path>,
    bookshelf_dir: Option<&Path>,
    include_secrets: Switch,
    include_private_keys: Switch,
    config_path: Option<&Path>,
) -> Result<(), MigrateError> {
    match (output, archive) {
        (Some(output), None) => {
            if bookshelf_dir.is_some() {
                return Err(MigrateError::Config(
                    "--bookshelf-dir is only valid with --archive".into(),
                ));
            }
            match (data_dir, database_url) {
                (Some(data_dir), None) => {
                    export_with_options(
                        &data_dir,
                        output,
                        SecretExport::from(include_secrets.is_on()),
                    )?;
                }
                (None, Some(database_url)) => {
                    export_postgres_with_options(
                        &database_url,
                        output,
                        SecretExport::from(include_secrets.is_on()),
                    )?;
                }
                _ => unreachable!("clap requires exactly one of --data-dir and --database-url"),
            }
            println!("Exported snapshot to {}", output.display());
            print_secret_mode(include_secrets);
            Ok(())
        }
        (None, Some(archive)) => {
            let private_options = if include_private_keys.is_on() {
                Some(private_export_options(data_dir.as_deref(), config_path)?)
            } else {
                None
            };
            match (data_dir, database_url) {
                (Some(data_dir), None) => {
                    if bookshelf_dir.is_some() {
                        return Err(MigrateError::Config(
                            "--bookshelf-dir is only valid with --database-url; SQLite archives \
                             use `<data-dir>`/bookshelf"
                                .into(),
                        ));
                    }
                    export_archive_with_private_keys(
                        &data_dir,
                        archive,
                        SecretExport::from(include_secrets.is_on()),
                        private_options.as_ref(),
                    )?;
                }
                (None, Some(database_url)) => {
                    let bookshelf_dir = bookshelf_dir.ok_or_else(|| {
                        MigrateError::Config(
                            "PostgreSQL archive export needs --bookshelf-dir pointing at the local \
                             bookshelf tree; for S3/Garage, replicate the bucket instead"
                                .into(),
                        )
                    })?;
                    export_archive_postgres_with_private_keys(
                        &database_url,
                        bookshelf_dir,
                        archive,
                        SecretExport::from(include_secrets.is_on()),
                        private_options.as_ref(),
                    )?;
                    println!("Archive bookshelf source: {}", bookshelf_dir.display());
                }
                _ => unreachable!("clap requires exactly one of --data-dir and --database-url"),
            }
            println!("Exported archive to {}", archive.display());
            print_secret_mode(include_secrets);
            print_private_key_mode(include_private_keys);
            Ok(())
        }
        _ => Err(MigrateError::Config(
            "exactly one of --output and --archive is required".into(),
        )),
    }
}

fn private_export_options(
    data_dir: Option<&Path>,
    config_path: Option<&Path>,
) -> Result<PrivateKeyExportOptions, MigrateError> {
    let config =
        Config::load(config_path).map_err(|error| MigrateError::Config(error.to_string()))?;
    let data_dir =
        data_dir.map_or_else(|| PathBuf::from(&config.paths.data_dir), Path::to_path_buf);
    Ok(PrivateKeyExportOptions {
        data_dir: Some(data_dir),
        tls_cert_path: config.server.tls.cert_path.as_ref().map(PathBuf::from),
        tls_key_path: config.server.tls.key_path.as_ref().map(PathBuf::from),
    })
}

#[expect(
    clippy::print_stdout,
    reason = "the export summary names whether private keys are in the archive"
)]
fn print_private_key_mode(include_private_keys: Switch) {
    if include_private_keys.is_on() {
        println!(
            "Private keys: included under secrets/ with secrets/manifest.json; treat this archive \
             as a credential"
        );
    } else {
        println!(
            "Private keys: excluded (pass --include-private-keys to add pivotal, object-store, \
             WebUI/oc-id, and configured TLS files)"
        );
    }
}

#[expect(
    clippy::print_stdout,
    reason = "the export summary names whether secret values are in the snapshot"
)]
fn print_secret_mode(include_secrets: Switch) {
    if include_secrets.is_on() {
        println!(
            "Secrets: included (kvpair, OAuth grants/tokens, and OAuth application secrets); treat \
             this file as a credential"
        );
    } else {
        println!(
            "Secrets: excluded (pass --include-secrets to include kvpair and OAuth grant/token \
             values)"
        );
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "the arguments mirror the Import subcommand's clap fields"
)]
#[expect(
    clippy::print_stdout,
    reason = "an import reports its target and compression before it writes"
)]
fn import_command(
    data_dir: Option<PathBuf>,
    database_url: Option<String>,
    yes: Switch,
    input: Option<&Path>,
    archive: Option<&Path>,
    bookshelf_dir: Option<&Path>,
    secrets_dir: Option<&Path>,
    force: Switch,
    compression: Option<CompressionArg>,
    config: Option<&Path>,
) -> Result<(), MigrateError> {
    let compression = resolve_compression(compression, config)?;
    match (input, archive) {
        (Some(input), None) => {
            if bookshelf_dir.is_some() || secrets_dir.is_some() || force.is_on() {
                return Err(MigrateError::Config(
                    "--bookshelf-dir, --secrets-dir, and --force are only valid with --archive"
                        .into(),
                ));
            }
            match (data_dir, database_url) {
                (Some(data_dir), None) => {
                    let target = data_dir.join(DATABASE_FILE);
                    println!("Import target: sqlite:{}", target.display());
                    println!("Import compression: {}", compression.as_str());
                    confirm_import(yes)?;
                    warn_if_partial_restore(Switch::from(read_snapshot(input)?.secrets_included));
                    import_with_compression(&data_dir, input, compression)
                        .map(|()| println!("Imported snapshot from {}", input.display()))
                }
                (None, Some(database_url)) => {
                    validate_postgres_url(&database_url)?;
                    println!("Import target: {}", redacted_postgres_url(&database_url));
                    println!("Import compression: {}", compression.as_str());
                    confirm_import(yes)?;
                    warn_if_partial_restore(Switch::from(read_snapshot(input)?.secrets_included));
                    import_postgres_with_compression(&database_url, input, compression)
                        .map(|()| println!("Imported snapshot from {}", input.display()))
                }
                _ => unreachable!("clap requires exactly one of --data-dir and --database-url"),
            }
        }
        (None, Some(archive)) => match (data_dir, database_url) {
            (Some(data_dir), None) => {
                if bookshelf_dir.is_some() {
                    return Err(MigrateError::Config(
                        "--bookshelf-dir is only valid when importing a PostgreSQL archive".into(),
                    ));
                }
                let private_options =
                    private_import_options(Some(&data_dir), secrets_dir, force, config)?;
                let target = data_dir.join(DATABASE_FILE);
                println!("Import target: sqlite:{}", target.display());
                println!(
                    "Archive bookshelf target: {}",
                    data_dir.join("bookshelf").display()
                );
                print_private_import_mode(secrets_dir);
                println!("Import compression: {}", compression.as_str());
                confirm_import(yes)?;
                warn_if_partial_restore(Switch::from(archive_secrets_included(archive)?));
                import_archive_with_private_keys(&data_dir, archive, compression, &private_options)
                    .map(|()| println!("Imported archive from {}", archive.display()))
            }
            (None, Some(database_url)) => {
                validate_postgres_url(&database_url)?;
                let bookshelf_dir = bookshelf_dir.ok_or_else(|| {
                    MigrateError::Config(
                        "PostgreSQL archive import needs --bookshelf-dir pointing at the local \
                         bookshelf tree to replace; for S3/Garage, use bucket replication instead"
                            .into(),
                    )
                })?;
                let private_options = private_import_options(None, secrets_dir, force, config)?;
                println!("Import target: {}", redacted_postgres_url(&database_url));
                println!("Archive bookshelf target: {}", bookshelf_dir.display());
                print_private_import_mode(secrets_dir);
                println!("Import compression: {}", compression.as_str());
                confirm_import(yes)?;
                warn_if_partial_restore(Switch::from(archive_secrets_included(archive)?));
                import_archive_postgres_with_private_keys(
                    &database_url,
                    bookshelf_dir,
                    archive,
                    compression,
                    &private_options,
                )
                .map(|()| println!("Imported archive from {}", archive.display()))
            }
            _ => unreachable!("clap requires exactly one of --data-dir and --database-url"),
        },
        _ => Err(MigrateError::Config(
            "exactly one of --input and --archive is required".into(),
        )),
    }
}

fn private_import_options(
    data_dir: Option<&Path>,
    secrets_dir: Option<&Path>,
    force: Switch,
    config_path: Option<&Path>,
) -> Result<PrivateKeyImportOptions, MigrateError> {
    let config =
        Config::load(config_path).map_err(|error| MigrateError::Config(error.to_string()))?;
    let data_dir =
        data_dir.map_or_else(|| PathBuf::from(&config.paths.data_dir), Path::to_path_buf);
    Ok(PrivateKeyImportOptions {
        force: force.is_on(),
        secrets_dir: secrets_dir.map(Path::to_path_buf),
        data_dir: Some(data_dir),
        tls_cert_path: config.server.tls.cert_path.as_ref().map(PathBuf::from),
        tls_key_path: config.server.tls.key_path.as_ref().map(PathBuf::from),
    })
}

#[expect(
    clippy::print_stdout,
    reason = "the archive import summary names where private keys will be restored"
)]
fn print_private_import_mode(secrets_dir: Option<&Path>) {
    match secrets_dir {
        Some(dir) => println!("Private keys: restore under {}", dir.display()),
        None => println!(
            "Private keys: restore to data-dir-relative and configured TLS paths (existing files \
             require --force)"
        ),
    }
}

#[expect(
    clippy::print_stderr,
    reason = "the partial-restore warning must not be mixed into the import result on stdout"
)]
fn warn_if_partial_restore(secrets_included: Switch) {
    if !secrets_included.is_on() {
        eprintln!(
            "warning: snapshot has secrets_included=false; database secret values (kvpair, \
             OAuth grants/tokens, and OAuth application secrets) are not in this archive. \
             Re-export with --include-secrets for a complete restore."
        );
    }
}

/// Reject `import-knife-backup` flag combinations that cannot take effect.
fn check_knife_switch_combinations(
    replace_user_credentials: Switch,
    merge_users: Switch,
    has_secrets_source: Switch,
    has_tls_target: Switch,
) -> Result<(), MigrateError> {
    if replace_user_credentials.is_on() && !merge_users.is_on() {
        return Err(MigrateError::Config(
            "--replace-user-credentials requires --merge-users".into(),
        ));
    }
    if !has_secrets_source.is_on() && has_tls_target.is_on() {
        return Err(MigrateError::Config(
            "--tls-cert and --tls-key require --secrets-dir or --secrets-archive".into(),
        ));
    }
    Ok(())
}

/// Fail when an explicit `--tls-cert`/`--tls-key` target is not among the files
/// the secrets source actually provides.
fn ensure_tls_targets_planned(
    plan: &ServerSecretsPlan,
    tls_cert: Option<&Path>,
    tls_key: Option<&Path>,
) -> Result<(), MigrateError> {
    for (flag, target, candidates) in [
        ("--tls-cert", tls_cert, "cert.pem or ssl/cert.pem"),
        ("--tls-key", tls_key, "key.pem or ssl/key.pem"),
    ] {
        let Some(target) = target else {
            continue;
        };
        if !plan
            .writes
            .iter()
            .any(|write| write.target.as_path() == target)
        {
            return Err(MigrateError::Config(format!(
                "{flag} {} requires {candidates} in the secrets source",
                target.display()
            )));
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "the arguments mirror the ImportKnifeBackup subcommand's clap fields"
)]
#[expect(
    clippy::print_stdout,
    reason = "the knife backup import reports its targets, plan, and result on stdout"
)]
fn import_knife_backup_command(
    input: &Path,
    data_dir: Option<PathBuf>,
    database_url: Option<String>,
    bookshelf_dir: Option<PathBuf>,
    secrets_dir: Option<PathBuf>,
    secrets_archive: Option<PathBuf>,
    secrets_target_dir: Option<PathBuf>,
    tls_cert: Option<&Path>,
    tls_key: Option<&Path>,
    force: Switch,
    merge_users: Switch,
    replace_acls: Switch,
    replace_user_credentials: Switch,
    yes: Switch,
    dry_run: Switch,
    compression: Option<CompressionArg>,
    config: Option<&Path>,
) -> Result<(), MigrateError> {
    let loaded = Config::load(config).map_err(|error| MigrateError::Config(error.to_string()))?;
    let compression = match compression {
        Some(compression) => compression.into(),
        None => compression_from_config(&loaded),
    };

    check_knife_switch_combinations(
        replace_user_credentials,
        merge_users,
        Switch::from(secrets_dir.is_some() || secrets_archive.is_some()),
        Switch::from(tls_cert.is_some() || tls_key.is_some()),
    )?;

    let secrets_plan = if secrets_dir.is_some() || secrets_archive.is_some() {
        let target_data_dir = secrets_target_dir
            .or_else(|| data_dir.clone())
            .unwrap_or_else(|| PathBuf::from(&loaded.paths.data_dir));
        let configured_cert = configured_path(loaded.server.tls.cert_path.as_deref());
        let configured_key = configured_path(loaded.server.tls.key_path.as_deref());
        let plan = prepare_server_secrets(&ServerSecretsOptions {
            source_dir: secrets_dir,
            source_archive: secrets_archive,
            target_data_dir,
            tls_cert_target: tls_cert.map(Path::to_path_buf).or(configured_cert),
            tls_key_target: tls_key.map(Path::to_path_buf).or(configured_key),
            force: force.is_on(),
        })?;
        ensure_tls_targets_planned(&plan, tls_cert, tls_key)?;
        Some(plan)
    } else {
        None
    };

    match (data_dir, database_url) {
        (Some(data_dir), None) => {
            let database = data_dir.join(DATABASE_FILE);
            let bookshelf = bookshelf_dir.unwrap_or_else(|| data_dir.join("bookshelf"));
            println!("Import target: sqlite:{}", database.display());
            println!("Bookshelf target: {}", bookshelf.display());
            println!("Import compression: {}", compression.as_str());
            let plan = prepare_knife_backup(input)?;
            if !report_knife_plan(&plan, secrets_plan.as_ref(), dry_run) {
                return Ok(());
            }
            print_knife_confirmation_scope(merge_users, replace_acls, replace_user_credentials);
            confirm_import(yes)?;
            apply_knife_backup_plan_sqlite_with_options(
                &data_dir,
                &plan,
                &bookshelf,
                compression,
                &KnifeBackupApplyOptions {
                    merge_users: merge_users.is_on(),
                    replace_acls: replace_acls.is_on(),
                    replace_user_credentials: replace_user_credentials.is_on(),
                },
            )?;
            apply_secrets_if_present(secrets_plan.as_ref())?;
            println!("Imported knife backup from {}", input.display());
            Ok(())
        }
        (None, Some(database_url)) => {
            validate_postgres_url(&database_url)?;
            println!(
                "Import target: PostgreSQL {}",
                redacted_postgres_url(&database_url)
            );
            println!("Import compression: {}", compression.as_str());
            if !dry_run.is_on() {
                if let Some(bookshelf) = &bookshelf_dir {
                    println!("Bookshelf target: {}", bookshelf.display());
                }
            }
            let plan = prepare_knife_backup(input)?;
            if !report_knife_plan(&plan, secrets_plan.as_ref(), dry_run) {
                return Ok(());
            }
            let Some(bookshelf) = bookshelf_dir else {
                return Err(MigrateError::Config(
                    "--bookshelf-dir is required with --database-url so cookbook blobs have a local object-store target"
                        .into(),
                ));
            };
            print_knife_confirmation_scope(merge_users, replace_acls, replace_user_credentials);
            confirm_import(yes)?;
            apply_knife_backup_plan_postgres_with_options(
                &database_url,
                &plan,
                &bookshelf,
                compression,
                &KnifeBackupApplyOptions {
                    merge_users: merge_users.is_on(),
                    replace_acls: replace_acls.is_on(),
                    replace_user_credentials: replace_user_credentials.is_on(),
                },
            )?;
            apply_secrets_if_present(secrets_plan.as_ref())?;
            println!("Imported knife backup from {}", input.display());
            Ok(())
        }
        _ => unreachable!("clap requires exactly one of --data-dir and --database-url"),
    }
}

/// Print the backup and secrets summaries, and stop for `--dry-run`.
///
/// Returns `false` when the caller must not write anything.
#[expect(
    clippy::print_stdout,
    reason = "the plan summary and the dry-run notice are the command's output"
)]
fn report_knife_plan(
    plan: &KnifeBackupPlan,
    secrets_plan: Option<&ServerSecretsPlan>,
    dry_run: Switch,
) -> bool {
    print_knife_summary(plan);
    print_server_secrets_summary(secrets_plan);
    if dry_run.is_on() {
        println!(
            "Dry run: nothing was written; no metadata, bookshelf blobs, or server secrets were changed"
        );
        return false;
    }
    true
}

#[expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "the backup summary goes to stdout and its warnings stay on stderr"
)]
fn print_knife_summary(plan: &KnifeBackupPlan) {
    println!("Backup contents: {}", plan.summary.display_line());
    for warning in &plan.summary.warnings {
        eprintln!("warning: {warning}");
    }
}

#[expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "the secrets summary goes to stdout and its warnings stay on stderr"
)]
fn print_server_secrets_summary(plan: Option<&ServerSecretsPlan>) {
    let Some(plan) = plan else {
        return;
    };
    println!(
        "Server secrets: {} files ({} private, {} public)",
        plan.writes.len(),
        plan.private_count(),
        plan.public_count()
    );
    for warning in &plan.warnings {
        eprintln!("warning: {warning}");
    }
    for write in &plan.writes {
        println!(
            "  Server secret target: {} (mode {:04o})",
            write.target.display(),
            write.mode
        );
    }
}

#[expect(
    clippy::print_stdout,
    reason = "the scope note tells the operator what the confirmation will change"
)]
fn print_knife_confirmation_scope(
    merge_users: Switch,
    replace_acls: Switch,
    replace_user_credentials: Switch,
) {
    if merge_users.is_on() {
        println!(
            "Confirmation scope: --merge-users will preserve target credentials and reconcile server-admins membership for merged users."
        );
    }
    if replace_acls.is_on() {
        println!(
            "Confirmation scope: --replace-acls will replace ACLs and group membership for backup targets."
        );
    }
    if replace_user_credentials.is_on() {
        println!(
            "Confirmation scope: --replace-user-credentials will replace credentials/admin/profile/default keys for merged users."
        );
    }
}

#[expect(
    clippy::print_stdout,
    reason = "the import reports how many server secret files it wrote"
)]
fn apply_secrets_if_present(plan: Option<&ServerSecretsPlan>) -> Result<(), MigrateError> {
    if let Some(plan) = plan {
        let count = apply_server_secrets(plan)?;
        println!("Imported {count} server secret files");
    }
    Ok(())
}

fn configured_path(value: Option<&str>) -> Option<PathBuf> {
    value
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from)
}

fn compression_from_config(config: &Config) -> Compression {
    match config.storage.compression {
        StorageCompression::Zlib => Compression::Zlib,
        StorageCompression::None => Compression::None,
    }
}

/// Resolve import compression from the explicit flag, then the configuration
/// file (including `MW_STORAGE__COMPRESSION`), then the built-in default.
fn resolve_compression(
    explicit: Option<CompressionArg>,
    config_path: Option<&Path>,
) -> Result<Compression, MigrateError> {
    if let Some(compression) = explicit {
        return Ok(compression.into());
    }
    let config =
        Config::load(config_path).map_err(|error| MigrateError::Config(error.to_string()))?;
    Ok(match config.storage.compression {
        StorageCompression::Zlib => Compression::Zlib,
        StorageCompression::None => Compression::None,
    })
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CompressionArg {
    Zlib,
    None,
}

impl From<CompressionArg> for Compression {
    fn from(value: CompressionArg) -> Self {
        match value {
            CompressionArg::Zlib => Self::Zlib,
            CompressionArg::None => Self::None,
        }
    }
}

#[expect(
    clippy::print_stdout,
    reason = "the confirmation prompt must be visible before the process blocks on stdin"
)]
fn confirm_import(yes: Switch) -> Result<(), MigrateError> {
    if yes.is_on() {
        return Ok(());
    }
    if !std::io::stdin().is_terminal() {
        return Err(MigrateError::Confirmation(
            "import writes or merges into the target store/data directory, except a goiardi snapshot, which needs an empty target; stdin is not a terminal; re-run with --yes after verifying the target"
                .into(),
        ));
    }
    print!("Type 'yes' to continue: ");
    std::io::stdout()
        .flush()
        .map_err(|error| MigrateError::Confirmation(error.to_string()))?;
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .map_err(|error| MigrateError::Confirmation(error.to_string()))?;
    if answer.trim() == "yes" {
        Ok(())
    } else {
        Err(MigrateError::Confirmation("import cancelled".into()))
    }
}
