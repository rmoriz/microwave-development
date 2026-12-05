//! Maintenance-mode state stored in the unified `kvpair` table.
//!
//! This module persists the operator intent. The HTTP middleware reads the
//! flag on every request and returns `503 Service Unavailable` for normal API
//! traffic while it is set; `/_status` and `/_stats` stay reachable.

use crate::sqlite::{SqliteStore, StoreError};

/// Raw `kvpair` key that holds the maintenance flag.
pub const MAINTENANCE_KV_KEY: &str = "maintenance:enabled";

/// Whether the server is in maintenance mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "maintenance mode is a closed on/off set; the middleware switches on it exhaustively"
)]
pub enum MaintenanceMode {
    /// Normal API traffic gets `503 Service Unavailable`.
    Enabled,
    /// The API serves every request.
    Disabled,
}

impl MaintenanceMode {
    /// The flag as the `bool` [`SqliteStore::maintenance_enabled`] returns.
    pub fn as_bool(self) -> bool {
        matches!(self, Self::Enabled)
    }
}

impl From<bool> for MaintenanceMode {
    fn from(value: bool) -> Self {
        if value {
            Self::Enabled
        } else {
            Self::Disabled
        }
    }
}

impl SqliteStore {
    /// Whether maintenance mode is enabled. A missing value means disabled.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the underlying key/value lookup fails.
    pub fn maintenance_enabled(&self) -> Result<bool, StoreError> {
        Ok(self.get_kv(MAINTENANCE_KV_KEY)?.as_deref() == Some("true"))
    }

    /// Persist the maintenance flag.
    ///
    /// The value is written as the literal `"true"` or `"false"`, which is what
    /// [`SqliteStore::maintenance_enabled`] compares against.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the underlying key/value write fails.
    pub fn set_maintenance_enabled(&self, enabled: MaintenanceMode) -> Result<(), StoreError> {
        self.set_kv(
            MAINTENANCE_KV_KEY,
            if enabled.as_bool() { "true" } else { "false" },
        )
    }
}
