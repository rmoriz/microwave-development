//! Stateless cookbook name, version and ordering helpers shared by the HTTP
//! API and the MCP tools.
use crate::ApiError;
use microwave_store::{parse_version, StoredCookbookVersion};

/// Sort cookbook versions newest first, ignoring malformed versions.
pub fn sort_versions_descending(versions: &mut [StoredCookbookVersion]) {
    versions.sort_by_key(|version| std::cmp::Reverse(version_key(&version.version)));
}

/// The numeric key used to order a cookbook version.
pub fn version_key(version: &str) -> (i64, i64, i64) {
    parse_version(version).unwrap_or((0, 0, 0))
}

/// Validate a cookbook name against the upstream character set.
///
/// # Errors
///
/// Returns `400 Bad Request` for an empty name or a character outside
/// `A-Z a-z 0-9 _ . -`.
pub fn validate_cookbook_name(name: &str) -> Result<(), ApiError> {
    if valid_object_name(name) {
        Ok(())
    } else {
        Err(ApiError::bad_request(format!(
            "Invalid cookbook name '{name}' using regex: 'Malformed cookbook name. Must only contain A-Z, a-z, 0-9, _, . or -'."
        )))
    }
}

/// Validate a cookbook version string.
///
/// # Errors
///
/// Returns `400 Bad Request` when the version is not `MAJOR.MINOR` or
/// `MAJOR.MINOR.PATCH`.
pub fn validate_version(version: &str) -> Result<(), ApiError> {
    parse_version_value(version)
        .map(|_| ())
        .map_err(|()| ApiError::bad_request(format!("Invalid cookbook version '{version}'.")))
}

/// Parse a cookbook version into its numeric key.
///
/// # Errors
///
/// Returns `()` when the version is malformed.
#[expect(
    clippy::result_unit_err,
    reason = "the caller only distinguishes success from failure and builds the message from the version string"
)]
pub fn parse_version_value(version: &str) -> Result<(i64, i64, i64), ()> {
    parse_version(version).map_err(|_| ())
}

/// Whether `name` uses only the characters the upstream API accepts.
pub fn valid_object_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-')
        })
}
