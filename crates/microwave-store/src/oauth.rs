use crate::identity::{new_id, now};
use crate::sqlite::{SqliteStore, StoreError};
use chrono::{Duration, SecondsFormat, Utc};
use rusqlite::{params, OptionalExtension, Row};

/// An OAuth application registered with the identity service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthApplication {
    /// Row identifier; tokens and grants point at it.
    pub id: i64,
    /// Human-readable application name, shown on the consent page.
    pub name: String,
    /// Public client identifier sent in the authorization request.
    pub uid: String,
    /// Client secret, checked for confidential applications only.
    pub secret: String,
    /// Space-separated list of allowed redirect URIs.
    pub redirect_uri: String,
    /// Space-separated scopes the application may request.
    pub scopes: String,
    /// Whether the application can keep a secret, which decides whether the
    /// token endpoint requires client authentication.
    pub confidential: bool,
    /// RFC 3339 creation timestamp.
    pub created_at: String,
    /// RFC 3339 timestamp of the last update.
    pub updated_at: String,
}

/// A pending authorization-code grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthAccessGrant {
    /// Row identifier.
    pub id: i64,
    /// User who authorized the application.
    pub resource_owner_id: String,
    /// Application the grant was issued to.
    pub application_id: i64,
    /// Opaque authorization code; exchanging it once yields an access token.
    pub token: String,
    /// Lifetime of the code in seconds.
    pub expires_in: i64,
    /// Redirect URI the code was issued for, which the token request must
    /// repeat.
    pub redirect_uri: String,
    /// Space-separated scopes the grant covers.
    pub scopes: String,
    /// RFC 3339 creation timestamp.
    pub created_at: String,
    /// RFC 3339 timestamp when the grant was consumed or revoked; `None` while
    /// it is still usable.
    pub revoked_at: Option<String>,
}

/// An OAuth bearer token and, optionally, its refresh token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthAccessToken {
    /// Row identifier.
    pub id: i64,
    /// User the token acts for; `None` for client-credentials tokens.
    pub resource_owner_id: Option<String>,
    /// Application the token was issued to; `None` for tokens the server issues
    /// outside the OAuth flow.
    pub application_id: Option<i64>,
    /// Opaque bearer token.
    pub token: String,
    /// Refresh token, `None` when the grant did not ask for one or the token was
    /// revoked.
    pub refresh_token: Option<String>,
    /// Lifetime in seconds, `None` when the token does not expire.
    pub expires_in: Option<i64>,
    /// Space-separated scopes the token covers.
    pub scopes: String,
    /// RFC 3339 creation timestamp.
    pub created_at: String,
    /// RFC 3339 timestamp when the token was revoked; `None` while it is still
    /// valid.
    pub revoked_at: Option<String>,
}

const APPLICATION_COLUMNS: &str = "id, name, uid, secret, redirect_uri, scopes, confidential,
     created_at, updated_at";

const GRANT_COLUMNS: &str = "id, resource_owner_id, application_id, token, expires_in,
     redirect_uri, scopes, created_at, revoked_at";

const TOKEN_COLUMNS: &str = "id, resource_owner_id, application_id, token, refresh_token,
     expires_in, scopes, created_at, revoked_at";

/// Whether an OAuth application can keep a secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "an OAuth application is either confidential or public; the store switches on it exhaustively"
)]
pub enum Confidential {
    /// The application can keep a secret; the token endpoint authenticates it.
    Yes,
    /// The application is public and cannot keep a secret.
    No,
}

impl Confidential {
    /// The flag as the `bool` the stored row and the Chef JSON document use.
    pub fn as_bool(self) -> bool {
        matches!(self, Self::Yes)
    }
}

impl From<bool> for Confidential {
    fn from(value: bool) -> Self {
        if value {
            Self::Yes
        } else {
            Self::No
        }
    }
}

/// Whether issuing an access token also issues a refresh token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "a token response either carries a refresh token or does not; the store switches on it exhaustively"
)]
pub enum RefreshToken {
    /// Issue a refresh token alongside the access token.
    Include,
    /// Issue only the access token.
    Omit,
}

impl RefreshToken {
    /// Whether a refresh token is issued, as the `bool` the caller expressed.
    pub fn as_bool(self) -> bool {
        matches!(self, Self::Include)
    }
}

impl From<bool> for RefreshToken {
    fn from(value: bool) -> Self {
        if value {
            Self::Include
        } else {
            Self::Omit
        }
    }
}

impl SqliteStore {
    /// Register an OAuth application and generate its uid and secret.
    ///
    /// `name` and `redirect_uri` are trimmed; `redirect_uri` may hold several
    /// space-separated URIs.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Invalid`] when the name is empty or a redirect URI
    /// is not an absolute `http(s)` URL without a fragment, and
    /// [`StoreError::Sqlite`] when the insert or the read-back fails.
    pub fn create_oauth_application(
        &self,
        name: &str,
        redirect_uri: &str,
        scopes: &str,
        confidential: Confidential,
    ) -> Result<OAuthApplication, StoreError> {
        if name.trim().is_empty() {
            return Err(StoreError::Invalid("name must not be empty".into()));
        }
        validate_redirect_uri(redirect_uri)?;

        let uid = random_token();
        let secret = random_token();
        let timestamp = now();
        let connection = self.connection();
        connection.execute(
            "INSERT INTO oauth_applications
             (name, uid, secret, redirect_uri, scopes, confidential, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
            params![
                name.trim(),
                uid,
                secret,
                redirect_uri.trim(),
                scopes,
                i64::from(confidential.as_bool()),
                timestamp
            ],
        )?;
        let id = connection.last_insert_rowid();
        drop(connection);
        self.find_oauth_application(id)?
            .ok_or_else(|| StoreError::NotFound(format!("oauth application {id}")))
    }

    /// Load an application by row id, or `None` when it does not exist.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn find_oauth_application(&self, id: i64) -> Result<Option<OAuthApplication>, StoreError> {
        let connection = self.connection();
        Ok(connection
            .query_row(
                &format!("SELECT {APPLICATION_COLUMNS} FROM oauth_applications WHERE id = ?1"),
                [id],
                application_from_row,
            )
            .optional()?)
    }

    /// Load an application by the public uid the client sends, or `None` when
    /// no application has it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn find_oauth_application_by_uid(
        &self,
        uid: &str,
    ) -> Result<Option<OAuthApplication>, StoreError> {
        let connection = self.connection();
        Ok(connection
            .query_row(
                &format!("SELECT {APPLICATION_COLUMNS} FROM oauth_applications WHERE uid = ?1"),
                [uid],
                application_from_row,
            )
            .optional()?)
    }

    /// Every registered application, ordered by name.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn list_oauth_applications(&self) -> Result<Vec<OAuthApplication>, StoreError> {
        let connection = self.connection();
        let mut statement = connection.prepare(&format!(
            "SELECT {APPLICATION_COLUMNS} FROM oauth_applications ORDER BY name"
        ))?;
        let rows = statement.query_map([], application_from_row)?;
        let mut applications = Vec::new();
        for row in rows {
            applications.push(row?);
        }
        Ok(applications)
    }

    /// Change an application's name or redirect URIs, leaving the other field
    /// untouched when it is `None`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Invalid`] when a provided value is blank,
    /// [`StoreError::NotFound`] when the application does not exist, and
    /// [`StoreError::Sqlite`] when the update or the read-back fails.
    pub fn update_oauth_application(
        &self,
        id: i64,
        name: Option<&str>,
        redirect_uri: Option<&str>,
    ) -> Result<OAuthApplication, StoreError> {
        if name.is_some_and(|value| value.trim().is_empty()) {
            return Err(StoreError::Invalid("name must not be empty".into()));
        }
        if redirect_uri.is_some_and(|value| value.trim().is_empty()) {
            return Err(StoreError::Invalid("redirect_uri must not be empty".into()));
        }

        let connection = self.connection();
        let changed = connection.execute(
            "UPDATE oauth_applications
             SET name = COALESCE(?2, name),
                 redirect_uri = COALESCE(?3, redirect_uri),
                 updated_at = ?4
             WHERE id = ?1",
            params![id, name.map(str::trim), redirect_uri.map(str::trim), now()],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("oauth application {id}")));
        }
        drop(connection);
        self.find_oauth_application(id)?
            .ok_or_else(|| StoreError::NotFound(format!("oauth application {id}")))
    }

    /// Delete an application. Its grants and access tokens are removed by the
    /// schema's `ON DELETE CASCADE`, so no token of it survives.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] when the application does not exist, and
    /// [`StoreError::Sqlite`] when the delete fails.
    pub fn delete_oauth_application(&self, id: i64) -> Result<(), StoreError> {
        let connection = self.connection();
        let changed = connection.execute("DELETE FROM oauth_applications WHERE id = ?1", [id])?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("oauth application {id}")));
        }
        Ok(())
    }

    /// Create a pending authorization-code grant for one application.
    ///
    /// The code is random; `expires_in` is stored, not enforced here, so the
    /// token endpoint decides when a code is stale.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the insert or the read-back fails.
    pub fn create_oauth_access_grant(
        &self,
        resource_owner_id: &str,
        application_id: i64,
        redirect_uri: &str,
        scopes: &str,
        expires_in: i64,
    ) -> Result<OAuthAccessGrant, StoreError> {
        let token = random_token();
        let timestamp = now();
        let connection = self.connection();
        connection.execute(
            "INSERT INTO oauth_access_grants
             (resource_owner_id, application_id, token, expires_in, redirect_uri, scopes, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                resource_owner_id,
                application_id,
                token,
                expires_in,
                redirect_uri,
                scopes,
                timestamp
            ],
        )?;
        drop(connection);
        self.find_oauth_access_grant(&token)?
            .ok_or_else(|| StoreError::NotFound("oauth access grant".into()))
    }

    /// Load a grant by its code, revoked or not, or `None` when no such code
    /// exists.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn find_oauth_access_grant(
        &self,
        token: &str,
    ) -> Result<Option<OAuthAccessGrant>, StoreError> {
        let connection = self.connection();
        Ok(connection
            .query_row(
                &format!("SELECT {GRANT_COLUMNS} FROM oauth_access_grants WHERE token = ?1"),
                [token],
                grant_from_row,
            )
            .optional()?)
    }

    /// Revoke a grant by its code.
    ///
    /// Revoking is idempotent and keeps the first revocation timestamp; an
    /// unknown code is not an error.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the update fails.
    pub fn revoke_oauth_access_grant(&self, token: &str) -> Result<(), StoreError> {
        let connection = self.connection();
        connection.execute(
            "UPDATE oauth_access_grants SET revoked_at = COALESCE(revoked_at, ?2)
             WHERE token = ?1",
            params![token, now()],
        )?;
        Ok(())
    }

    /// Atomically consume an authorization code.
    ///
    /// The conditional update is the whole state transition: only one caller
    /// can move the row from "not revoked" to "revoked", and `RETURNING`
    /// gives that caller the row. A missing row or an already-revoked code
    /// yields `None`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the conditional update fails.
    pub fn consume_oauth_access_grant(
        &self,
        token: &str,
    ) -> Result<Option<OAuthAccessGrant>, StoreError> {
        let connection = self.connection();
        Ok(connection
            .query_row(
                &format!(
                    "UPDATE oauth_access_grants SET revoked_at = ?2
                     WHERE token = ?1 AND revoked_at IS NULL
                     RETURNING {GRANT_COLUMNS}"
                ),
                params![token, now()],
                grant_from_row,
            )
            .optional()?)
    }

    /// Atomically rotate a refresh token.
    ///
    /// One transaction revokes the old row and inserts its successor, so a
    /// concurrent or crashed rotation can never consume a refresh token
    /// without issuing the replacement.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the transaction, either statement or
    /// the commit fails.
    pub fn rotate_oauth_access_token(
        &self,
        refresh_token: &str,
        expires_in: Option<i64>,
    ) -> Result<Option<OAuthAccessToken>, StoreError> {
        let timestamp = now();
        let token = random_token();
        let new_refresh = random_token();
        let mut connection = self.connection();
        let transaction = connection.transaction()?;
        let previous: Option<(Option<String>, Option<i64>, String)> = transaction
            .query_row(
                "UPDATE oauth_access_tokens SET revoked_at = ?2
                 WHERE refresh_token = ?1 AND revoked_at IS NULL
                 RETURNING resource_owner_id, application_id, scopes",
                params![refresh_token, timestamp],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((resource_owner_id, application_id, scopes)) = previous else {
            return Ok(None);
        };
        transaction.execute(
            "INSERT INTO oauth_access_tokens
             (resource_owner_id, application_id, token, refresh_token, expires_in, scopes, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                resource_owner_id,
                application_id,
                token,
                new_refresh,
                expires_in,
                scopes,
                timestamp
            ],
        )?;
        let id = transaction.last_insert_rowid();
        transaction.commit()?;
        Ok(Some(OAuthAccessToken {
            id,
            resource_owner_id,
            application_id,
            token,
            refresh_token: Some(new_refresh),
            expires_in,
            scopes,
            created_at: timestamp,
            revoked_at: None,
        }))
    }

    /// Issue an access token, and a refresh token when `include_refresh_token`
    /// is set.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the insert or the read-back fails.
    pub fn create_oauth_access_token(
        &self,
        resource_owner_id: &str,
        application_id: i64,
        scopes: &str,
        expires_in: Option<i64>,
        include_refresh_token: RefreshToken,
    ) -> Result<OAuthAccessToken, StoreError> {
        let token = random_token();
        let refresh_token = include_refresh_token.as_bool().then(random_token);
        let timestamp = now();
        let connection = self.connection();
        connection.execute(
            "INSERT INTO oauth_access_tokens
             (resource_owner_id, application_id, token, refresh_token, expires_in, scopes, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                resource_owner_id,
                application_id,
                token,
                refresh_token,
                expires_in,
                scopes,
                timestamp
            ],
        )?;
        drop(connection);
        self.find_oauth_access_token(&token)?
            .ok_or_else(|| StoreError::NotFound("oauth access token".into()))
    }

    /// Load a token by its bearer value, or `None` when no such token exists.
    ///
    /// Revocation is not filtered here; the caller compares `revoked_at`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn find_oauth_access_token(
        &self,
        token: &str,
    ) -> Result<Option<OAuthAccessToken>, StoreError> {
        let connection = self.connection();
        Ok(connection
            .query_row(
                &format!("SELECT {TOKEN_COLUMNS} FROM oauth_access_tokens WHERE token = ?1"),
                [token],
                token_from_row,
            )
            .optional()?)
    }

    /// Load the token that owns a refresh token, or `None` when the refresh
    /// token is unknown or was already rotated away.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn find_oauth_access_token_by_refresh(
        &self,
        refresh_token: &str,
    ) -> Result<Option<OAuthAccessToken>, StoreError> {
        let connection = self.connection();
        Ok(connection
            .query_row(
                &format!(
                    "SELECT {TOKEN_COLUMNS} FROM oauth_access_tokens WHERE refresh_token = ?1"
                ),
                [refresh_token],
                token_from_row,
            )
            .optional()?)
    }

    /// Active (not revoked) access tokens for a resource owner, newest first.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn list_oauth_access_tokens_for_owner(
        &self,
        resource_owner_id: &str,
    ) -> Result<Vec<OAuthAccessToken>, StoreError> {
        let connection = self.connection();
        let mut statement = connection.prepare(&format!(
            "SELECT {TOKEN_COLUMNS} FROM oauth_access_tokens
             WHERE resource_owner_id = ?1 AND revoked_at IS NULL
             ORDER BY created_at DESC, id DESC"
        ))?;
        let rows = statement.query_map([resource_owner_id], token_from_row)?;
        let mut tokens = Vec::new();
        for row in rows {
            tokens.push(row?);
        }
        Ok(tokens)
    }

    /// Revoke every access token and pending grant for an application owned by
    /// one resource owner.
    ///
    /// Revoking keeps the earlier timestamp of tokens that were already
    /// revoked, so the historical value does not move.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when either update fails.
    pub fn revoke_oauth_tokens_and_grants_for(
        &self,
        application_id: i64,
        resource_owner_id: &str,
    ) -> Result<(), StoreError> {
        let timestamp = now();
        let connection = self.connection();
        connection.execute(
            "UPDATE oauth_access_tokens SET revoked_at = COALESCE(revoked_at, ?3)
             WHERE application_id = ?1 AND resource_owner_id = ?2",
            params![application_id, resource_owner_id, timestamp],
        )?;
        connection.execute(
            "UPDATE oauth_access_grants SET revoked_at = COALESCE(revoked_at, ?3)
             WHERE application_id = ?1 AND resource_owner_id = ?2",
            params![application_id, resource_owner_id, timestamp],
        )?;
        Ok(())
    }

    /// Revoke an access token and clear the refresh token issued with it.
    ///
    /// Idempotent; an unknown token is not an error.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the update fails.
    pub fn revoke_oauth_access_token(&self, token: &str) -> Result<(), StoreError> {
        let connection = self.connection();
        // The refresh token issued by the same grant dies with the access
        // token; otherwise a revoked token can still be rotated.
        connection.execute(
            "UPDATE oauth_access_tokens SET revoked_at = COALESCE(revoked_at, ?2),
                    refresh_token = NULL
             WHERE token = ?1",
            params![token, now()],
        )?;
        Ok(())
    }

    /// Revoke the token that owns a refresh token. Idempotent; an unknown
    /// refresh token is not an error.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the update fails.
    pub fn revoke_oauth_access_token_by_refresh(
        &self,
        refresh_token: &str,
    ) -> Result<(), StoreError> {
        let connection = self.connection();
        connection.execute(
            "UPDATE oauth_access_tokens SET revoked_at = COALESCE(revoked_at, ?2)
             WHERE refresh_token = ?1",
            params![refresh_token, now()],
        )?;
        Ok(())
    }

    /// Create an opaque browser session token for a user.
    ///
    /// Expired sessions are purged first, so the table cannot grow without
    /// bound even if no other cleanup runs.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the purge or the insert fails.
    pub fn create_id_session(&self, username: &str) -> Result<String, StoreError> {
        let token = random_token();
        let connection = self.connection();
        connection.execute(
            "DELETE FROM kvpair WHERE key LIKE 'id_session:%' AND updated_at < ?1",
            [session_cutoff()],
        )?;
        connection.execute(
            "INSERT INTO kvpair (key, value, updated_at) VALUES (?1, ?2, ?3)",
            params![session_key(&token), username, now()],
        )?;
        Ok(token)
    }

    /// Resolve a browser session token to its username, or `None` when the token
    /// is unknown or expired.
    ///
    /// An expired session is deleted while it is looked up.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the lookup or the cleanup delete
    /// fails.
    pub fn find_id_session(&self, token: &str) -> Result<Option<String>, StoreError> {
        let connection = self.connection();
        let row: Option<(String, String)> = connection
            .query_row(
                "SELECT value, updated_at FROM kvpair WHERE key = ?1",
                [session_key(token)],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((username, updated_at)) = row else {
            return Ok(None);
        };
        if updated_at < session_cutoff() {
            connection.execute("DELETE FROM kvpair WHERE key = ?1", [session_key(token)])?;
            return Ok(None);
        }
        Ok(Some(username))
    }

    /// Delete one browser session, as logging out does. Deleting an unknown
    /// token is not an error.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the delete fails.
    pub fn delete_id_session(&self, token: &str) -> Result<(), StoreError> {
        let connection = self.connection();
        connection.execute("DELETE FROM kvpair WHERE key = ?1", [session_key(token)])?;
        Ok(())
    }

    /// Drop every browser session of a user.
    ///
    /// Sessions established with the old password must not outlive a password
    /// change or reset.
    ///
    /// Only keys with the `id_session:` prefix are touched, so password reset
    /// tokens of the same user survive.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the delete fails.
    pub fn delete_id_sessions_for(&self, username: &str) -> Result<u64, StoreError> {
        let connection = self.connection();
        let removed = connection.execute(
            "DELETE FROM kvpair
             WHERE substr(key, 1, length('id_session:')) = 'id_session:' AND value = ?1",
            [username],
        )?;
        Ok(u64::try_from(removed).unwrap_or(u64::MAX))
    }

    /// Create a single-use password reset token for a user.
    ///
    /// The token lives in the key-value table until it is consumed or expires;
    /// creating a new one does not invalidate older tokens.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the insert fails.
    pub fn create_password_reset_token(&self, username: &str) -> Result<String, StoreError> {
        let token = random_token();
        let connection = self.connection();
        connection.execute(
            "INSERT INTO kvpair (key, value, updated_at) VALUES (?1, ?2, ?3)",
            params![password_reset_key(&token), username, now()],
        )?;
        Ok(token)
    }

    /// Resolve a password reset token to its username without consuming it, or
    /// `None` when the token is unknown or older than `max_age_seconds`.
    ///
    /// A stale token is deleted while it is looked up.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the lookup or the cleanup delete
    /// fails.
    pub fn find_password_reset_token(
        &self,
        token: &str,
        max_age_seconds: i64,
    ) -> Result<Option<String>, StoreError> {
        let connection = self.connection();
        let row: Option<(String, String)> = connection
            .query_row(
                "SELECT value, updated_at FROM kvpair WHERE key = ?1",
                [password_reset_key(token)],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((username, updated_at)) = row else {
            return Ok(None);
        };
        if updated_at <= password_reset_cutoff(max_age_seconds) {
            connection.execute(
                "DELETE FROM kvpair WHERE key = ?1",
                [password_reset_key(token)],
            )?;
            return Ok(None);
        }
        Ok(Some(username))
    }

    /// Consume a password reset token, returning the username it belongs to.
    ///
    /// The token is deleted whether or not it is still fresh, so a second
    /// attempt with the same token can never succeed. Consuming in one
    /// transaction makes two concurrent resets race on the same row.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the transaction, a statement or the
    /// commit fails.
    pub fn consume_password_reset_token(
        &self,
        token: &str,
        max_age_seconds: i64,
    ) -> Result<Option<String>, StoreError> {
        let mut connection = self.connection();
        let transaction = connection.transaction()?;
        let row: Option<(String, String)> = transaction
            .query_row(
                "SELECT value, updated_at FROM kvpair WHERE key = ?1",
                [password_reset_key(token)],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((username, updated_at)) = row else {
            return Ok(None);
        };
        transaction.execute(
            "DELETE FROM kvpair WHERE key = ?1",
            [password_reset_key(token)],
        )?;
        transaction.commit()?;
        if updated_at <= password_reset_cutoff(max_age_seconds) {
            return Ok(None);
        }
        Ok(Some(username))
    }
}

/// Lifetime of a browser session token, in seconds (24 hours).
///
/// `find_id_session` treats anything older as missing.
pub const ID_SESSION_TTL_SECONDS: i64 = 86_400;

fn session_cutoff() -> String {
    (Utc::now() - Duration::seconds(ID_SESSION_TTL_SECONDS))
        .to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn password_reset_cutoff(max_age_seconds: i64) -> String {
    (Utc::now() - Duration::seconds(max_age_seconds.max(0)))
        .to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn session_key(token: &str) -> String {
    format!("id_session:{token}")
}

fn password_reset_key(token: &str) -> String {
    format!("id_password_reset:{token}")
}

fn random_token() -> String {
    format!("{}{}", new_id(), new_id())
}

fn application_from_row(row: &Row<'_>) -> rusqlite::Result<OAuthApplication> {
    Ok(OAuthApplication {
        id: row.get(0)?,
        name: row.get(1)?,
        uid: row.get(2)?,
        secret: row.get(3)?,
        redirect_uri: row.get(4)?,
        scopes: row.get(5)?,
        confidential: row.get::<_, i64>(6)? != 0,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
    })
}

fn grant_from_row(row: &Row<'_>) -> rusqlite::Result<OAuthAccessGrant> {
    Ok(OAuthAccessGrant {
        id: row.get(0)?,
        resource_owner_id: row.get(1)?,
        application_id: row.get(2)?,
        token: row.get(3)?,
        expires_in: row.get(4)?,
        redirect_uri: row.get(5)?,
        scopes: row.get(6)?,
        created_at: row.get(7)?,
        revoked_at: row.get(8)?,
    })
}

fn token_from_row(row: &Row<'_>) -> rusqlite::Result<OAuthAccessToken> {
    Ok(OAuthAccessToken {
        id: row.get(0)?,
        resource_owner_id: row.get(1)?,
        application_id: row.get(2)?,
        token: row.get(3)?,
        refresh_token: row.get(4)?,
        expires_in: row.get(5)?,
        scopes: row.get(6)?,
        created_at: row.get(7)?,
        revoked_at: row.get(8)?,
    })
}

/// Validate one or more space-separated redirect URIs.
///
/// The value is echoed back to the client in redirects, so it must be an
/// absolute http(s) URL without a fragment; a relative value or
/// `javascript:` scheme would otherwise be accepted as-is.
///
/// # Errors
///
/// Returns [`StoreError::Invalid`] when the value is empty, when a candidate is
/// not an absolute URL, or when a candidate is not `http(s)` or carries a
/// fragment.
pub fn validate_redirect_uri(redirect_uri: &str) -> Result<(), StoreError> {
    let mut any = false;
    for candidate in redirect_uri.split_whitespace() {
        any = true;
        let Ok(parsed) = url::Url::parse(candidate) else {
            return Err(StoreError::Invalid(format!(
                "redirect_uri {candidate:?} must be an absolute http(s) URL"
            )));
        };
        if !matches!(parsed.scheme(), "http" | "https") || parsed.fragment().is_some() {
            return Err(StoreError::Invalid(format!(
                "redirect_uri {candidate:?} must be an absolute http(s) URL without a fragment"
            )));
        }
    }
    if !any {
        return Err(StoreError::Invalid("redirect_uri must not be empty".into()));
    }
    Ok(())
}

#[cfg(test)]
mod session_tests {
    use super::*;

    #[test]
    fn expired_id_sessions_are_removed() {
        let store = SqliteStore::open_in_memory().unwrap();
        let token = store.create_id_session("alice").unwrap();
        store
            .connection()
            .execute(
                "UPDATE kvpair SET updated_at = '2000-01-01T00:00:00Z' WHERE key = ?1",
                [session_key(&token)],
            )
            .unwrap();
        assert_eq!(store.find_id_session(&token).unwrap(), None);
        let remaining: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM kvpair WHERE key = ?1",
                [session_key(&token)],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0);
    }
}
