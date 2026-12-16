//! Organization, actor and group seeding through the public Chef HTTP API.

use crate::client::{Client, HttpResponse};
use crate::world::World;
use crate::HarnessError;
use serde_json::{json, Value};
use std::path::Path;
use uuid::Uuid;

const ERROR_BODY_CHARS: usize = 1024;

/// Returns `prefix` followed by a hyphen and eight lowercase hexadecimal
/// characters from a fresh UUID.
#[must_use]
pub fn unique_name(prefix: &str) -> String {
    let suffix: String = Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .take(8)
        .collect();
    format!("{prefix}-{suffix}")
}

/// A seeded Chef actor (organization validator, client or user) together with
/// its private key and a signed client factory.
#[derive(Clone, Debug)]
pub struct Actor {
    /// Actor name used as the signing user id.
    pub name: String,
    client: Client,
}

impl Actor {
    fn new(name: String, client: Client) -> Self {
        Self { name, client }
    }

    /// A fresh signed client authenticated as this actor.
    #[must_use]
    pub fn client(&self) -> Client {
        self.client.clone()
    }
}

/// A seeded organization and its validator actor.
#[derive(Clone, Debug)]
pub struct Org {
    /// Organization name.
    pub name: String,
    /// Client that acts as the organization validator.
    pub validator: Actor,
}

impl World {
    /// Creates an organization and returns its validator actor.
    ///
    /// The validator private key is accepted from either the top-level
    /// `private_key` or `chef_key.private_key` response field and stored at
    /// `<artifacts>/keys/<name>.pem` with mode `0600` on Unix.
    ///
    /// # Errors
    ///
    /// Returns [`HarnessError::Http`] when the request cannot be sent,
    /// [`HarnessError::Server`] when the server returns an unexpected status
    /// (including 401/403 for rejected superuser credentials),
    /// [`HarnessError::Protocol`] when the response is missing a private key,
    /// and [`HarnessError::Io`] when the key file cannot be written.
    pub async fn create_org(&self, name: &str) -> Result<Org, HarnessError> {
        let path = "/organizations";
        let body = json!({
            "name": name,
            "full_name": name,
            "org_type": "Business",
        });
        let response = self.superuser().post_json(path, &body).await?;
        let response = expect_status(response, "POST", path, &[200, 201])?;
        let value = response.json()?;
        let private_key = extract_private_key(&value, "organization creation")?;
        let validator_name = value
            .get("clientname")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map_or_else(|| format!("{name}-validator"), str::to_string);
        write_key_file(self.artifacts_dir(), name, &private_key)?;
        let validator = Actor::new(
            validator_name.clone(),
            self.client_for(&validator_name, &private_key),
        );
        Ok(Org {
            name: name.to_string(),
            validator,
        })
    }

    /// Creates an organization client with a generated default key.
    ///
    /// The private key is accepted from either `private_key` or
    /// `chef_key.private_key` and stored at `<artifacts>/keys/<name>.pem` with
    /// mode `0600` on Unix.
    ///
    /// # Errors
    ///
    /// Returns [`HarnessError::Http`] when the request cannot be sent,
    /// [`HarnessError::Server`] when the server returns an unexpected status,
    /// [`HarnessError::Protocol`] when the response is missing a private key,
    /// and [`HarnessError::Io`] when the key file cannot be written.
    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "the seeding interface mirrors Chef's validator flag as a bool"
    )]
    pub async fn create_client(
        &self,
        org: &str,
        name: &str,
        validator: bool,
    ) -> Result<Actor, HarnessError> {
        let path = format!("/organizations/{org}/clients");
        let body = json!({
            "name": name,
            "validator": validator,
            "create_key": true,
        });
        let response = self.superuser().post_json(&path, &body).await?;
        let response = expect_status(response, "POST", &path, &[201])?;
        let value = response.json()?;
        let private_key = extract_private_key(&value, "client creation")?;
        write_key_file(self.artifacts_dir(), name, &private_key)?;
        Ok(Actor::new(
            name.to_string(),
            self.client_for(name, &private_key),
        ))
    }

    /// Creates a global user with a generated default key and the given
    /// password.
    ///
    /// The private key is accepted from either `private_key` or
    /// `chef_key.private_key` and stored at `<artifacts>/keys/<name>.pem` with
    /// mode `0600` on Unix. Request bodies are redacted in the HTTP trace, so
    /// the password is never written to `http.jsonl`.
    ///
    /// # Errors
    ///
    /// Returns [`HarnessError::Http`] when the request cannot be sent,
    /// [`HarnessError::Server`] when the server returns an unexpected status,
    /// [`HarnessError::Protocol`] when the response is missing a private key,
    /// and [`HarnessError::Io`] when the key file cannot be written.
    pub async fn create_user(&self, name: &str, password: &str) -> Result<Actor, HarnessError> {
        let path = "/users";
        let email = format!("{name}@example.test");
        let body = json!({
            "username": name,
            "email": email,
            "first_name": name,
            "last_name": name,
            "display_name": name,
            "password": password,
            "create_key": true,
        });
        let response = self.superuser().post_json(path, &body).await?;
        let response = expect_status(response, "POST", path, &[201])?;
        let value = response.json()?;
        let private_key = extract_private_key(&value, "user creation")?;
        write_key_file(self.artifacts_dir(), name, &private_key)?;
        Ok(Actor::new(
            name.to_string(),
            self.client_for(name, &private_key),
        ))
    }

    /// Replaces the membership of an organization group through the groups
    /// API.
    ///
    /// # Errors
    ///
    /// Returns [`HarnessError::Http`] when the request cannot be sent,
    /// [`HarnessError::Server`] when the server returns an unexpected status,
    /// and [`HarnessError::Protocol`] when the request body cannot be
    /// serialized.
    pub async fn set_group(
        &self,
        org: &str,
        group: &str,
        users: &[&str],
        clients: &[&str],
        groups: &[&str],
    ) -> Result<(), HarnessError> {
        let path = format!("/organizations/{org}/groups/{group}");
        let body = json!({
            "groupname": group,
            "actors": {
                "users": users,
                "clients": clients,
                "groups": groups,
            },
        });
        let response = self.superuser().put_json(&path, &body).await?;
        expect_status(response, "PUT", &path, &[200])?;
        Ok(())
    }
}

fn expect_status(
    response: HttpResponse,
    method: &str,
    path: &str,
    expected: &[u16],
) -> Result<HttpResponse, HarnessError> {
    if expected.contains(&response.status) {
        return Ok(response);
    }
    let expected_list = expected
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join("/");
    let body = String::from_utf8_lossy(&response.body);
    Err(HarnessError::Server(format!(
        "{method} {path} returned HTTP {} (expected {expected_list}); body: {}",
        response.status,
        truncate_chars(&body, ERROR_BODY_CHARS)
    )))
}

fn extract_private_key(value: &Value, context: &str) -> Result<String, HarnessError> {
    let key = value
        .get("private_key")
        .and_then(Value::as_str)
        .or_else(|| {
            value
                .get("chef_key")
                .and_then(|chef_key| chef_key.get("private_key"))
                .and_then(Value::as_str)
        });
    match key {
        Some(key) if !key.is_empty() => Ok(key.to_string()),
        _ => Err(HarnessError::Protocol(format!(
            "{context} response did not include private_key or chef_key.private_key"
        ))),
    }
}

fn write_key_file(artifacts_dir: &Path, name: &str, private_key: &str) -> Result<(), HarnessError> {
    let keys_dir = artifacts_dir.join("keys");
    std::fs::create_dir_all(&keys_dir)?;
    write_private_key_file(&keys_dir.join(format!("{name}.pem")), private_key)
}

#[cfg(unix)]
fn write_private_key_file(path: &Path, contents: &str) -> Result<(), HarnessError> {
    use std::io::Write as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(contents.as_bytes())?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn write_private_key_file(path: &Path, contents: &str) -> Result<(), HarnessError> {
    std::fs::write(path, contents)?;
    Ok(())
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    text.chars().take(limit).collect()
}

#[cfg(test)]
mod tests {
    use super::{expect_status, extract_private_key, unique_name};
    use crate::client::HttpResponse;
    use crate::HarnessError;
    use reqwest::header::HeaderMap;
    use serde_json::json;

    #[test]
    fn unique_name_appends_eight_lowercase_hex_chars() {
        let name = unique_name("seed");
        assert!(name.starts_with("seed-"), "name: {name}");
        let suffix = &name["seed-".len()..];
        assert_eq!(suffix.len(), 8, "suffix: {suffix}");
        assert!(
            suffix
                .chars()
                .all(|character| character.is_ascii_hexdigit() && !character.is_ascii_uppercase()),
            "suffix: {suffix}"
        );
    }

    #[test]
    fn extracts_private_key_from_both_response_shapes() {
        assert_eq!(
            extract_private_key(&json!({ "private_key": "a" }), "test").unwrap(),
            "a"
        );
        assert_eq!(
            extract_private_key(&json!({ "chef_key": { "private_key": "b" } }), "test").unwrap(),
            "b"
        );
        let missing =
            extract_private_key(&json!({ "uri": "x" }), "test").expect_err("missing key must fail");
        assert!(
            matches!(&missing, HarnessError::Protocol(message) if message.contains("test")),
            "error: {missing:?}"
        );
        let empty = extract_private_key(&json!({ "private_key": "" }), "test")
            .expect_err("empty key must fail");
        assert!(
            matches!(empty, HarnessError::Protocol(_)),
            "error: {empty:?}"
        );
    }

    #[test]
    fn unexpected_status_error_names_request_and_status() {
        let response = HttpResponse {
            status: 403,
            headers: HeaderMap::new(),
            body: b"denied".to_vec(),
        };
        let error = expect_status(response, "POST", "/organizations", &[201])
            .expect_err("403 must be rejected");
        let HarnessError::Server(message) = error else {
            panic!("expected HarnessError::Server, got {error:?}");
        };
        assert!(
            message.contains("POST /organizations"),
            "message: {message}"
        );
        assert!(message.contains("403"), "message: {message}");
        assert!(message.contains("201"), "message: {message}");
        assert!(message.contains("denied"), "message: {message}");
    }
}
