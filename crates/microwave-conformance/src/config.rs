//! Managed server configuration builder with dotted-path overrides.

use crate::HarnessError;
use std::path::Path;
use toml::{Table, Value};

const DEFAULT_RATE_PER_SECOND: i64 = 5_000;
const DEFAULT_BURST: i64 = 10_000;
const DEFAULT_NODE_LICENSE: i64 = 25;
const DEFAULT_QUEUE_TIMEOUT_MS: i64 = 5_000;
const DEFAULT_GLOBAL_IN_FLIGHT: i64 = 128;
const DEFAULT_UPGRADE_URL: &str = "https://www.chef.io/pricing";

/// A TOML configuration document for a managed `microwave-server`.
///
/// The base document enables SQLite under the given data directory, the local
/// object store defaults, generous rate limits suitable for pedant-like
/// traffic, and a small node license. Tests patch individual keys with the
/// typed setters or [`Self::set`] before starting or restarting the server.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    root: Table,
}

impl ServerConfig {
    /// Builds the base configuration binding `127.0.0.1:<port>` and storing its
    /// SQLite database below `data_dir`.
    #[must_use]
    pub fn new(port: u16, data_dir: &Path) -> Self {
        let data_dir_display = data_dir.display().to_string();
        let sqlite_url = format!("sqlite://{data_dir_display}/microwave.db");

        let mut server = Table::new();
        server.insert(
            String::from("bind"),
            Value::String(format!("127.0.0.1:{port}")),
        );

        let mut paths = Table::new();
        paths.insert(String::from("data_dir"), Value::String(data_dir_display));

        let mut database = Table::new();
        database.insert(
            String::from("driver"),
            Value::String(String::from("sqlite")),
        );
        database.insert(String::from("url"), Value::String(sqlite_url));

        let mut license = Table::new();
        license.insert(
            String::from("node_license"),
            Value::Integer(DEFAULT_NODE_LICENSE),
        );
        license.insert(
            String::from("upgrade_url"),
            Value::String(String::from(DEFAULT_UPGRADE_URL)),
        );

        let mut global = Table::new();
        global.insert(
            String::from("in_flight"),
            Value::Integer(DEFAULT_GLOBAL_IN_FLIGHT),
        );

        let mut limits = Table::new();
        limits.insert(
            String::from("queue_timeout_ms"),
            Value::Integer(DEFAULT_QUEUE_TIMEOUT_MS),
        );
        limits.insert(String::from("global"), Value::Table(global));
        limits.insert(String::from("source"), Value::Table(rate_limits_table()));
        limits.insert(String::from("org"), Value::Table(rate_limits_table()));
        limits.insert(String::from("principal"), Value::Table(rate_limits_table()));

        let mut root = Table::new();
        root.insert(String::from("server"), Value::Table(server));
        root.insert(String::from("paths"), Value::Table(paths));
        root.insert(String::from("database"), Value::Table(database));
        root.insert(String::from("license"), Value::Table(license));
        root.insert(String::from("limits"), Value::Table(limits));

        Self { root }
    }

    /// Sets `dotted_path` to `value`, creating intermediate tables as needed.
    ///
    /// An existing non-table value at an intermediate path is replaced by a
    /// table.
    pub fn set(&mut self, dotted_path: &str, value: Value) {
        let parts: Vec<&str> = dotted_path.split('.').collect();
        set_in_table(&mut self.root, &parts, value);
    }

    /// Sets `dotted_path` to a TOML string value.
    pub fn set_str(&mut self, dotted_path: &str, value: &str) {
        self.set(dotted_path, Value::String(String::from(value)));
    }

    /// Sets `dotted_path` to a TOML boolean value.
    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "typed setter mirroring a single TOML boolean assignment"
    )]
    pub fn set_bool(&mut self, dotted_path: &str, value: bool) {
        self.set(dotted_path, Value::Boolean(value));
    }

    /// Sets `dotted_path` to a TOML integer value.
    pub fn set_int(&mut self, dotted_path: &str, value: i64) {
        self.set(dotted_path, Value::Integer(value));
    }

    /// Renders the configuration as pretty-printed TOML.
    ///
    /// # Panics
    ///
    /// Panics only if the in-memory TOML table cannot be serialized.
    #[must_use]
    pub fn render(&self) -> String {
        toml::to_string_pretty(&self.root).expect("an in-memory TOML table always serializes")
    }

    /// Writes the rendered configuration to `path`.
    ///
    /// # Errors
    ///
    /// Returns [`HarnessError::Io`] when the file cannot be written.
    pub fn write_to(&self, path: &Path) -> Result<(), HarnessError> {
        std::fs::write(path, self.render())?;
        Ok(())
    }
}

fn rate_limits_table() -> Table {
    let mut table = Table::new();
    table.insert(
        String::from("rate_per_second"),
        Value::Integer(DEFAULT_RATE_PER_SECOND),
    );
    table.insert(String::from("burst"), Value::Integer(DEFAULT_BURST));
    table
}

fn set_in_table(table: &mut Table, parts: &[&str], value: Value) {
    match parts {
        [] => {}
        [last] => {
            table.insert((*last).to_string(), value);
        }
        [first, rest @ ..] => {
            let entry = table
                .entry((*first).to_string())
                .or_insert_with(|| Value::Table(Table::new()));
            if !entry.is_table() {
                *entry = Value::Table(Table::new());
            }
            if let Some(child) = entry.as_table_mut() {
                set_in_table(child, rest, value);
            }
        }
    }
}
