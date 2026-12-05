//! Filtered metadata dumps and log collection.
#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "this module is the CLI's output layer: progress and result lines go to stdout, warnings to stderr"
)]

use crate::{
    context::{Context, StoreHandle},
    CtlError,
};
use chrono::Utc;
use flate2::{write::GzEncoder, Compression as GzipCompression};
use microwave_config::{Config, DatabaseDriver};
use microwave_store::Org;
use serde_json::{json, Value};
use std::fmt::Write as _;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::SystemTime;
use url::Url;

/// Maximum number of bytes captured from a single command, per stream.
const MAX_CAPTURE_BYTES: usize = 4 * 1024 * 1024;

/// Attribute keys that upstream `chef-server-ctl filtered-dump` replaces so a
/// dump can be indexed without exposing node, role, or environment data.
const FILTERED_ATTRIBUTES: [&str; 8] = [
    "default_attributes",
    "normal_attributes",
    "override_attributes",
    "automatic_attributes",
    "normal",
    "default",
    "override",
    "automatic",
];

const LOG_README: &str = "README.txt";
const LOG_SYSTEM: &str = "system.txt";
const LOG_STATUS: &str = "status.txt";
const LOG_CONFIG: &str = "config.toml";
const LOG_JOURNAL: &str = "journal.txt";
const LOG_DATA_LISTING: &str = "data-listing.txt";

/// Write redacted, indexable metadata for every organization, or only the
/// selected one, as pretty-printed JSON files.
pub(crate) fn filtered_dump(
    context: &Context,
    output: &Path,
    org: Option<&str>,
) -> Result<(), CtlError> {
    let store = context.open_metadata_store()?;
    let organizations = select_organizations(&store, org)?;

    std::fs::create_dir_all(output)?;

    export_organizations(&organizations, output)?;
    export_nodes(&store, &organizations, output)?;
    export_environments(&store, &organizations, output)?;
    export_roles(&store, &organizations, output)?;
    export_data_bag_items(&store, &organizations, output)?;
    export_clients(&store, &organizations, output)?;

    println!("Output directory: {}", output.display());
    Ok(())
}

/// Every organization, or only the one selected with `--org`.
fn select_organizations(store: &StoreHandle, org: Option<&str>) -> Result<Vec<Org>, CtlError> {
    let organizations = store.run(store.store().list_orgs())?;
    match org {
        Some(name) => {
            let selected = organizations
                .into_iter()
                .find(|organization| organization.name == name)
                .ok_or_else(|| CtlError::message(format!("organization {name} does not exist")))?;
            Ok(vec![selected])
        }
        None => Ok(organizations),
    }
}

fn export_organizations(organizations: &[Org], output: &Path) -> Result<(), CtlError> {
    println!("Exporting organizations");
    let values: Vec<Value> = organizations
        .iter()
        .map(|organization| {
            json!({
                "id": organization.id,
                "name": organization.name,
                "created_at": organization.created_at,
                "updated_at": organization.updated_at,
            })
        })
        .collect();
    write_json(&output.join("organizations.json"), &values)
}

fn export_nodes(store: &StoreHandle, organizations: &[Org], output: &Path) -> Result<(), CtlError> {
    println!("Exporting nodes");
    let mut values = Vec::new();
    for organization in organizations {
        let nodes = store.run(store.store().list_nodes(&organization.id))?;
        for node in nodes {
            values.push(json!({
                "org_id": organization.id,
                "id": node.id,
                "name": node.name,
                "environment": node.environment,
                "created_at": node.created_at,
                "updated_at": node.updated_at,
                "serialized_object": redact_serialized(&node.serialized_object, "node"),
            }));
        }
    }
    write_json(&output.join("nodes.json"), &values)
}

fn export_environments(
    store: &StoreHandle,
    organizations: &[Org],
    output: &Path,
) -> Result<(), CtlError> {
    println!("Exporting environments");
    let mut values = Vec::new();
    for organization in organizations {
        let environments = store.run(store.store().list_environments(&organization.id))?;
        for environment in environments {
            values.push(json!({
                "org_id": organization.id,
                "id": environment.id,
                "name": environment.name,
                "created_at": environment.created_at,
                "updated_at": environment.updated_at,
                "serialized_object": redact_serialized(
                    &environment.serialized_object,
                    "environment",
                ),
            }));
        }
    }
    write_json(&output.join("environments.json"), &values)
}

fn export_roles(store: &StoreHandle, organizations: &[Org], output: &Path) -> Result<(), CtlError> {
    println!("Exporting roles");
    let mut values = Vec::new();
    for organization in organizations {
        let roles = store.run(store.store().list_roles(&organization.id))?;
        for role in roles {
            values.push(json!({
                "org_id": organization.id,
                "id": role.id,
                "name": role.name,
                "created_at": role.created_at,
                "updated_at": role.updated_at,
                "serialized_object": redact_serialized(&role.serialized_object, "role"),
            }));
        }
    }
    write_json(&output.join("roles.json"), &values)
}

fn export_data_bag_items(
    store: &StoreHandle,
    organizations: &[Org],
    output: &Path,
) -> Result<(), CtlError> {
    println!("Exporting data bag items");
    let mut values = Vec::new();
    for organization in organizations {
        let data_bags = store.run(store.store().list_data_bags(&organization.id))?;
        for data_bag in data_bags {
            let items = store.run(
                store
                    .store()
                    .list_data_bag_items(&organization.id, &data_bag.name),
            )?;
            for item in items {
                values.push(json!({
                    "org_id": organization.id,
                    "id": item.id,
                    "data_bag_name": item.data_bag_name,
                    "item_name": item.item_name,
                    "created_at": item.created_at,
                    "updated_at": item.updated_at,
                    "serialized_object": redact_data_bag_item(
                        &item.serialized_object,
                        &item.data_bag_name,
                        &item.item_name,
                    ),
                }));
            }
        }
    }
    write_json(&output.join("data_bag_items.json"), &values)
}

fn export_clients(
    store: &StoreHandle,
    organizations: &[Org],
    output: &Path,
) -> Result<(), CtlError> {
    println!("Exporting clients");
    let mut values = Vec::new();
    for organization in organizations {
        let clients = store.run(store.store().list_clients(&organization.id))?;
        for client in clients {
            values.push(json!({
                "org_id": organization.id,
                "id": client.id,
                "name": client.name,
                "validator": client.validator,
                "admin": client.admin,
                "created_at": client.created_at,
                "updated_at": client.updated_at,
            }));
        }
    }
    write_json(&output.join("clients.json"), &values)
}

fn write_json(path: &Path, values: &[Value]) -> Result<(), CtlError> {
    let mut text = serde_json::to_string_pretty(values).map_err(|error| {
        CtlError::message(format!(
            "could not serialize {} as JSON: {error}",
            path.display()
        ))
    })?;
    text.push('\n');
    // Publish through a temp file and a rename: a plain write would follow an
    // existing symlink out of the output directory and could leave a mix of
    // old and new files after a failure.
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temporary = parent.join(format!(".{name}.tmp-{}", uuid::Uuid::new_v4().simple()));
    std::fs::write(&temporary, text)?;
    if let Err(error) = std::fs::rename(&temporary, path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error.into());
    }
    Ok(())
}

fn redact_serialized(serialized_object: &str, kind: &str) -> Value {
    match serde_json::from_str::<Value>(serialized_object) {
        Ok(mut value) => {
            redact_attributes(&mut value);
            value
        }
        Err(_) => {
            json!({ "error": format!("could not parse {kind} serialized_object as json") })
        }
    }
}

/// Replace attribute payloads at any depth, matching upstream filtered-dump's
/// recursive walk. The replacement reports how many entries were removed.
fn redact_attributes(value: &mut Value) {
    match value {
        Value::Object(object) => {
            for (key, child) in object.iter_mut() {
                if FILTERED_ATTRIBUTES.contains(&key.as_str()) {
                    let entries = match child {
                        Value::Object(entries) => entries.len(),
                        Value::Array(entries) => entries.len(),
                        _ => 0,
                    };
                    *child = Value::String(format!("removed {entries} entries"));
                } else {
                    redact_attributes(child);
                }
            }
        }
        Value::Array(values) => {
            for value in values {
                redact_attributes(value);
            }
        }
        _ => {}
    }
}

fn redact_data_bag_item(serialized_object: &str, data_bag_name: &str, item_name: &str) -> Value {
    let Ok(value) = serde_json::from_str::<Value>(serialized_object) else {
        return json!({
            "error": "could not parse data bag item serialized_object as json"
        });
    };
    let Value::Object(mut object) = value else {
        return json!({
            "error": "data bag item serialized_object is not a json object"
        });
    };

    if let Some(id) = object.get("id").and_then(Value::as_str) {
        if id != item_name {
            eprintln!(
                "warning: data bag item {data_bag_name}/{item_name} has id {id:?}; expected {item_name:?}"
            );
        }
    }
    for (key, value) in &mut object {
        if key != "id" {
            *value = Value::String("value removed".into());
        }
    }
    Value::Object(object)
}

/// Create a `.tar.gz` with recent logs and redacted system information.
pub(crate) fn gather_logs(context: &Context, output: Option<&Path>) -> Result<(), CtlError> {
    let output = match output {
        Some(path) => path.to_path_buf(),
        None => PathBuf::from(format!(
            "microwave-logs-{}.tar.gz",
            Utc::now().format("%Y%m%dT%H%M%SZ")
        )),
    };

    match std::fs::symlink_metadata(&output) {
        Ok(_) => {
            return Err(CtlError::message(format!(
                "log archive {} already exists; choose a new path or remove it",
                output.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    let parent = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;

    let entries = vec![
        (LOG_README, readme_report()),
        (LOG_SYSTEM, system_report(context)),
        (LOG_STATUS, status_report(context)),
        (LOG_CONFIG, config_report(context)),
        (LOG_JOURNAL, journal_report()),
        (LOG_DATA_LISTING, data_listing(context)?),
    ];
    let entry_count = entries.len();

    write_log_archive(&output, parent, &entries)?;
    println!("Log archive written to {}", output.display());
    println!("Entries: {entry_count}");
    Ok(())
}

/// Append one formatted line to a generated report.
///
/// Reports are built in memory and writing into a `String` cannot fail, so no
/// caller needs to see the `write!` result.
fn push_line(out: &mut String, line: std::fmt::Arguments<'_>) {
    writeln!(out, "{line}").expect("writing into a String cannot fail");
}

fn readme_report() -> String {
    let mut out = String::new();
    push_line(
        &mut out,
        format_args!("Microwave Server diagnostic log bundle"),
    );
    push_line(
        &mut out,
        format_args!("Generated at: {}", Utc::now().to_rfc3339()),
    );
    out.push('\n');
    push_line(&mut out, format_args!("Contents:"));
    push_line(
        &mut out,
        format_args!(
            "- system.txt: operating system, CLI version, data directory, database driver, \
             filesystem usage, and SQLite file size."
        ),
    );
    push_line(
        &mut out,
        format_args!(
            "- status.txt: non-secret data directory, database readability, superuser, and \
             maintenance-mode state."
        ),
    );
    push_line(
        &mut out,
        format_args!("- config.toml: a redacted summary of non-secret configuration settings."),
    );
    push_line(
        &mut out,
        format_args!(
            "- journal.txt: the last 1000 lines of the service journal, when journalctl is \
             available. On a packaged host it holds only unit lifecycle lines; the \
             application log is /var/log/microwave/microwave.log."
        ),
    );
    push_line(
        &mut out,
        format_args!(
            "- data-listing.txt: names and sizes of the data directory's top-level entries."
        ),
    );
    out.push('\n');
    push_line(&mut out, format_args!("Excluded on purpose:"));
    push_line(
        &mut out,
        format_args!("- database files and database contents (including operator-managed secrets)"),
    );
    push_line(&mut out, format_args!("- bookshelf and object-store blobs"));
    push_line(
        &mut out,
        format_args!("- private keys, TLS keys, and credentials"),
    );
    push_line(&mut out, format_args!("- environment variables"));
    push_line(
        &mut out,
        format_args!(
            "- arbitrary files from disk, and full command output beyond the 4 MiB capture cap"
        ),
    );
    out
}

fn system_report(context: &Context) -> String {
    let mut out = String::new();
    push_line(
        &mut out,
        format_args!("Microwave Server system information"),
    );
    push_line(
        &mut out,
        format_args!("Generated at: {}", Utc::now().to_rfc3339()),
    );
    push_line(
        &mut out,
        format_args!("CLI version: {}", env!("CARGO_PKG_VERSION")),
    );
    push_line(
        &mut out,
        format_args!(
            "Current directory: {}",
            std::env::current_dir().map_or_else(
                |error| format!("unavailable: {error}"),
                |path| path.display().to_string()
            )
        ),
    );
    push_line(
        &mut out,
        format_args!("Data directory: {}", context.data_dir.display()),
    );
    push_line(
        &mut out,
        format_args!(
            "Database driver: {}",
            database_driver_name(context.config.database.driver)
        ),
    );
    out.push('\n');

    let mut uname = Command::new("uname");
    uname.arg("-a");
    command_section(&mut out, "uname -a", uname);

    push_line(&mut out, format_args!("== /etc/os-release =="));
    match std::fs::read_to_string("/etc/os-release") {
        Ok(contents) => {
            out.push_str(&contents);
            if !contents.ends_with('\n') {
                out.push('\n');
            }
        }
        Err(error) => push_line(&mut out, format_args!("unavailable: {error}")),
    }
    out.push('\n');

    if context.data_dir.exists() {
        let mut command = Command::new("df");
        command.arg("-h").arg(&context.data_dir);
        command_section(
            &mut out,
            &format!("df -h {}", context.data_dir.display()),
            command,
        );
    } else {
        push_line(&mut out, format_args!("== df -h =="));
        push_line(
            &mut out,
            format_args!(
                "unavailable: data directory {} does not exist",
                context.data_dir.display()
            ),
        );
        out.push('\n');
    }

    push_line(&mut out, format_args!("== SQLite database =="));
    match &context.database_path {
        Some(path) => match std::fs::metadata(path) {
            Ok(metadata) => push_line(
                &mut out,
                format_args!("{}: {} bytes", path.display(), metadata.len()),
            ),
            Err(error) => push_line(
                &mut out,
                format_args!("{}: unavailable: {error}", path.display()),
            ),
        },
        None => push_line(
            &mut out,
            format_args!("not applicable: the postgresql driver is configured"),
        ),
    }
    out
}

fn status_report(context: &Context) -> String {
    let (readable, superuser_present, maintenance) = probe_store(context);
    let mut out = String::new();
    push_line(
        &mut out,
        format_args!("data_dir: {}", context.data_dir.display()),
    );
    push_line(
        &mut out,
        format_args!(
            "database_driver: {}",
            database_driver_name(context.config.database.driver)
        ),
    );
    push_line(&mut out, format_args!("database_readable: {readable}"));
    push_line(
        &mut out,
        format_args!(
            "superuser: {} ({})",
            context.superuser_name(),
            if superuser_present {
                "present"
            } else {
                "absent"
            }
        ),
    );
    let maintenance = match maintenance {
        Some(true) => "enabled",
        Some(false) => "disabled",
        None => "unknown",
    };
    push_line(&mut out, format_args!("maintenance: {maintenance}"));
    out
}

/// Probe the metadata store without creating a database file. A probe failure
/// is reported as unreadable rather than making `gather-logs` fail: a broken
/// database is exactly when the operator needs the log bundle.
fn probe_store(context: &Context) -> (bool, bool, Option<bool>) {
    if let Some(path) = &context.database_path {
        if !path.is_file() {
            return (false, false, None);
        }
    }

    let Ok(store) = context.open_existing_metadata_store() else {
        return (false, false, None);
    };
    match store.run(store.store().find_user(context.superuser_name())) {
        Ok(user) => {
            let maintenance = store.run(store.store().maintenance_enabled()).ok();
            (true, user.is_some(), maintenance)
        }
        Err(_) => (false, false, None),
    }
}

fn config_report(context: &Context) -> String {
    let config = &context.config;
    let mut out = String::new();
    out.push_str(
        "# Redacted Microwave Server configuration summary.\n\
         # Generated by gather-logs. Credentials, secrets, and private key material are omitted.\n\n",
    );

    out.push_str("[server]\n");
    push_line(
        &mut out,
        format_args!("bind = {}", toml_string(&config.server.bind)),
    );
    push_line(
        &mut out,
        format_args!("tls_enabled = {}", config.server.tls.is_enabled()),
    );
    push_line(
        &mut out,
        format_args!(
            "tls_cert_path = {}",
            toml_string(config.server.tls.cert_path.as_deref().unwrap_or(""))
        ),
    );
    push_line(
        &mut out,
        format_args!(
            "tls_key_path = {}",
            toml_string(config.server.tls.key_path.as_deref().unwrap_or(""))
        ),
    );

    out.push_str("\n[paths]\n");
    push_line(
        &mut out,
        format_args!("data_dir = {}", toml_string(&config.paths.data_dir)),
    );

    out.push_str("\n[database]\n");
    push_line(
        &mut out,
        format_args!(
            "driver = {}",
            toml_string(database_driver_name(config.database.driver))
        ),
    );

    out.push_str("\n[search]\n");
    push_line(
        &mut out,
        format_args!(
            "backend = {}",
            toml_string(crate::diagnostics::search_backend_name(
                config.search.backend
            ))
        ),
    );
    push_line(
        &mut out,
        format_args!(
            "url = {}",
            toml_string(&redacted_url(config.search.url.as_deref().unwrap_or("")))
        ),
    );

    push_object_store_section(&mut out, config);

    out
}

/// Append `[object_store]`, including one table per configured organization.
fn push_object_store_section(out: &mut String, config: &Config) {
    out.push_str("\n[object_store]\n");
    push_line(
        out,
        format_args!(
            "backend = {}",
            toml_string(crate::diagnostics::object_store_backend_name(
                config.object_store.backend
            ))
        ),
    );
    // Omit unset values: an empty string fails `Config::validate`, so the
    // report would not load back unchanged.
    if let Some(endpoint) = config.object_store.endpoint.as_deref() {
        push_line(
            out,
            format_args!("endpoint = {}", toml_string(&redacted_url(endpoint))),
        );
    }
    if let Some(bucket) = config.object_store.bucket.as_deref() {
        push_line(out, format_args!("bucket = {}", toml_string(bucket)));
    }
    push_line(
        out,
        format_args!(
            "require_org_bucket = {}",
            config.object_store.require_org_bucket
        ),
    );
    if let Some(health_bucket) = config.object_store.health_bucket.as_deref() {
        push_line(
            out,
            format_args!("health_bucket = {}", toml_string(health_bucket)),
        );
    }
    push_line(
        out,
        format_args!("verify_buckets = {}", config.object_store.verify_buckets),
    );
    push_line(
        out,
        format_args!(
            "reload_interval_seconds = {}",
            config.object_store.reload_interval_seconds
        ),
    );

    for (organization, entry) in &config.object_store.organizations {
        out.push('\n');
        push_line(
            out,
            format_args!("[object_store.organizations.{}]", toml_string(organization)),
        );
        push_line(out, format_args!("bucket = {}", toml_string(&entry.bucket)));
        if let Some(endpoint) = &entry.endpoint {
            push_line(
                out,
                format_args!("endpoint = {}", toml_string(&redacted_url(endpoint))),
            );
        }
        if let Some(region) = &entry.region {
            push_line(out, format_args!("region = {}", toml_string(region)));
        }
        if let Some(path_style) = entry.path_style {
            push_line(out, format_args!("path_style = {path_style}"));
        }
    }
}

/// Build a TOML basic string. JSON string escaping is compatible with TOML for
/// the characters that can appear in these values.
fn toml_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".into())
}

/// Strip userinfo, query, and fragment from a URL so diagnostics cannot leak
/// credentials embedded in a backend URL. Unparseable values are not echoed.
fn redacted_url(value: &str) -> String {
    let value = value.trim();
    if value.is_empty() {
        return String::new();
    }
    let Ok(url) = Url::parse(value) else {
        return "<unparseable URL omitted>".into();
    };
    let host = url.host_str().unwrap_or_default();
    let port = url
        .port()
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
    let path = url.path();
    format!("{}://{host}{port}{path}", url.scheme())
}

fn journal_report() -> String {
    let unit = std::env::var("MW_SERVICE_UNIT")
        .ok()
        .map(|unit| unit.trim().to_string())
        .filter(|unit| {
            !unit.is_empty()
                && unit
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '@' | '-'))
        })
        .unwrap_or_else(|| "microwave-server".into());

    let mut out = String::new();
    push_line(&mut out, format_args!("Unit: {unit}"));
    push_line(
        &mut out,
        format_args!("Command: journalctl -u {unit} -n 1000 --no-pager"),
    );
    out.push('\n');

    let mut command = Command::new("journalctl");
    command.args(["-u", unit.as_str(), "-n", "1000", "--no-pager"]);
    match run_capped(command) {
        Ok(captured) => {
            if captured.status.success() {
                append_captured(&mut out, &captured.stdout, captured.stdout_truncation);
                if !captured.stderr.is_empty() {
                    out.push_str("[stderr]\n");
                    append_captured(&mut out, &captured.stderr, captured.stderr_truncation);
                }
            } else {
                push_line(
                    &mut out,
                    format_args!("journalctl failed with {}.", captured.status),
                );
                let stderr = String::from_utf8_lossy(&captured.stderr);
                if !stderr.trim().is_empty() {
                    push_line(&mut out, format_args!("reason:\n{stderr}"));
                }
                let stdout = String::from_utf8_lossy(&captured.stdout);
                if !stdout.trim().is_empty() {
                    push_line(&mut out, format_args!("stdout (truncated):\n{stdout}"));
                }
            }
        }
        Err(error) => push_line(
            &mut out,
            format_args!("journalctl could not be run: {error}"),
        ),
    }
    out
}

fn data_listing(context: &Context) -> Result<String, CtlError> {
    let mut out = String::new();
    push_line(
        &mut out,
        format_args!("Data directory: {}", context.data_dir.display()),
    );
    push_line(
        &mut out,
        format_args!("Names and sizes only. File contents are not included."),
    );
    out.push('\n');

    if !context.data_dir.exists() {
        push_line(&mut out, format_args!("The data directory does not exist."));
        return Ok(out);
    }

    let mut entries = Vec::new();
    for entry in std::fs::read_dir(&context.data_dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let metadata = std::fs::symlink_metadata(entry.path())?;
        let kind = if metadata.file_type().is_symlink() {
            "symlink"
        } else if metadata.is_dir() {
            "directory"
        } else if metadata.is_file() {
            "file"
        } else {
            "other"
        };
        let size = if metadata.is_file() {
            format!("{} bytes", metadata.len())
        } else {
            "-".to_string()
        };
        entries.push((name, kind, size));
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    for (name, kind, size) in entries {
        push_line(&mut out, format_args!("{name}\t{kind}\t{size}"));
    }
    Ok(out)
}

fn write_log_archive(
    output: &Path,
    parent: &Path,
    entries: &[(&str, String)],
) -> Result<(), CtlError> {
    // Build beside the destination and rename, so a failure never leaves a
    // partial archive under the requested name.
    let temp = tempfile::Builder::new()
        .prefix(".microwave-logs-")
        .suffix(".tar.gz")
        .tempfile_in(parent)?;
    let temp_path = temp.into_temp_path();

    {
        let file = std::fs::File::create(&temp_path)?;
        let encoder = GzEncoder::new(file, GzipCompression::default());
        let mut builder = tar::Builder::new(encoder);
        for (name, contents) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Regular);
            header
                .set_size(u64::try_from(contents.len()).expect("a captured log entry fits in u64"));
            header.set_mode(0o600);
            header.set_mtime(archive_mtime());
            header.set_cksum();
            builder.append_data(&mut header, *name, contents.as_bytes())?;
        }
        builder.finish()?;
        let encoder = builder.into_inner()?;
        encoder.finish()?;
    }

    std::fs::rename(&temp_path, output)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(output, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn archive_mtime() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn command_section(out: &mut String, heading: &str, command: Command) {
    push_line(out, format_args!("== {heading} =="));
    match run_capped(command) {
        Ok(captured) => {
            if !captured.status.success() {
                push_line(
                    out,
                    format_args!("[command exited with {}]", captured.status),
                );
            }
            append_captured(out, &captured.stdout, captured.stdout_truncation);
            if !captured.stderr.is_empty() {
                out.push_str("[stderr]\n");
                append_captured(out, &captured.stderr, captured.stderr_truncation);
            }
        }
        Err(error) => push_line(out, format_args!("unavailable: {error}")),
    }
    out.push('\n');
}

fn append_captured(out: &mut String, bytes: &[u8], truncation: Truncation) {
    out.push_str(&String::from_utf8_lossy(bytes));
    if matches!(truncation, Truncation::Truncated) {
        push_line(
            out,
            format_args!("\n[output truncated at {MAX_CAPTURE_BYTES} bytes]"),
        );
    } else if !bytes.is_empty() && !bytes.ends_with(b"\n") {
        out.push('\n');
    }
}

/// Whether a captured command stream was cut off at [`MAX_CAPTURE_BYTES`].
#[derive(Clone, Copy, Debug)]
enum Truncation {
    Complete,
    Truncated,
}

struct Captured {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_truncation: Truncation,
    stderr_truncation: Truncation,
}

/// Run a command and read each stream up to [`MAX_CAPTURE_BYTES`]. Reading with
/// a limit (rather than `Command::output`) bounds memory as well as the amount
/// written into the archive.
fn run_capped(mut command: Command) -> Result<Captured, String> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| format!("could not start command: {error}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "stdout was not captured".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "stderr was not captured".to_string())?;

    let stdout_reader = thread::spawn(move || read_capped(stdout));
    let stderr_reader = thread::spawn(move || read_capped(stderr));
    let status = child
        .wait()
        .map_err(|error| format!("could not wait for command: {error}"))?;

    let (stdout, stdout_truncation) = stdout_reader
        .join()
        .map_err(|_| "stdout reader panicked".to_string())?
        .map_err(|error| format!("could not read stdout: {error}"))?;
    let (stderr, stderr_truncation) = stderr_reader
        .join()
        .map_err(|_| "stderr reader panicked".to_string())?
        .map_err(|error| format!("could not read stderr: {error}"))?;

    Ok(Captured {
        status,
        stdout,
        stderr,
        stdout_truncation,
        stderr_truncation,
    })
}

fn read_capped(mut reader: impl Read) -> std::io::Result<(Vec<u8>, Truncation)> {
    let mut data = Vec::new();
    reader
        .by_ref()
        .take(u64::try_from(MAX_CAPTURE_BYTES + 1).expect("the capture cap fits in u64"))
        .read_to_end(&mut data)?;
    let truncation = if data.len() > MAX_CAPTURE_BYTES {
        Truncation::Truncated
    } else {
        Truncation::Complete
    };
    data.truncate(MAX_CAPTURE_BYTES);
    Ok((data, truncation))
}

fn database_driver_name(driver: DatabaseDriver) -> &'static str {
    match driver {
        DatabaseDriver::Sqlite => "sqlite",
        DatabaseDriver::Postgres => "postgresql",
    }
}

#[cfg(test)]
mod tests {
    use super::config_report;
    use crate::context::Context;
    use microwave_config::{Config, ObjectStoreBackend, ObjectStoreOrgConfig};
    use std::path::PathBuf;

    /// In strict mode the shared bucket is unset; an empty `bucket = ""` would
    /// fail to load back, so the key must be omitted.
    #[test]
    fn the_config_report_omits_unset_object_store_values() {
        let mut config = Config::default();
        config.object_store.backend = ObjectStoreBackend::S3;
        config.object_store.require_org_bucket = true;
        config.object_store.health_bucket = Some("mw-health".into());
        config.object_store.organizations.insert(
            "acme".to_string(),
            ObjectStoreOrgConfig {
                bucket: "mw-acme".into(),
                ..Default::default()
            },
        );
        let context = Context {
            database_url: config.resolved_database_url(),
            database_path: None,
            data_dir: PathBuf::from("/nonexistent"),
            config,
        };

        let report = config_report(&context);
        assert!(!report.contains("bucket = \"\""), "{report}");
        assert!(report.contains("health_bucket = \"mw-health\""), "{report}");
        assert!(report.contains("bucket = \"mw-acme\""), "{report}");
        let parsed = Config::from_toml_str(&report).unwrap();
        assert!(parsed.object_store.require_org_bucket);
        assert_eq!(parsed.object_store.organizations["acme"].bucket, "mw-acme");
    }
}
