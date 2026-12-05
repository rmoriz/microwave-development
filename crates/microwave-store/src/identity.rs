use crate::sqlite::{in_placeholders, SqliteStore, StoreError};
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{params, params_from_iter, OptionalExtension, Row, Transaction};
use uuid::Uuid;

/// The kind of authenticated actor a key belongs to.
///
/// The two kinds share the `actor_keys` table but never share names: a user and
/// a client may carry the same name in the same organization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the Chef actor kinds (user, client) are a closed set; every store query switches on them exhaustively"
)]
pub enum ActorType {
    /// A human account (`users` table).
    User,
    /// A Chef client (`clients` table), scoped to one organization.
    Client,
}

impl ActorType {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Client => "client",
        }
    }
}

/// Whether an account or client carries the server or organization admin flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the Chef admin flag is a closed yes/no set; the store and the JSON views switch on it exhaustively"
)]
pub enum Admin {
    /// The account or client is an admin.
    Yes,
    /// The account or client is a regular user or client.
    No,
}

impl Admin {
    /// The flag as the `bool` the stored row and the Chef JSON document use.
    pub fn as_bool(self) -> bool {
        matches!(self, Self::Yes)
    }
}

impl From<bool> for Admin {
    fn from(value: bool) -> Self {
        if value {
            Self::Yes
        } else {
            Self::No
        }
    }
}

/// Whether a client is a validator, which registers nodes and holds no data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "a Chef client is either a validator or not; every store query switches on it exhaustively"
)]
pub enum Validator {
    /// The client is a validator.
    Yes,
    /// The client is a normal API client.
    No,
}

impl Validator {
    /// The flag as the `bool` the stored row and the Chef JSON document use.
    pub fn as_bool(self) -> bool {
        matches!(self, Self::Yes)
    }
}

impl From<bool> for Validator {
    fn from(value: bool) -> Self {
        if value {
            Self::Yes
        } else {
            Self::No
        }
    }
}

/// Whether password-based system recovery is allowed for an account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the recovery flag is a closed on/off set; the store switches on it exhaustively"
)]
pub enum RecoveryAuthentication {
    /// Recovery authentication is allowed.
    Enabled,
    /// Recovery authentication is refused.
    Disabled,
}

impl RecoveryAuthentication {
    /// The flag as the `bool` the stored row uses.
    pub fn as_bool(self) -> bool {
        matches!(self, Self::Enabled)
    }
}

impl From<bool> for RecoveryAuthentication {
    fn from(value: bool) -> Self {
        if value {
            Self::Enabled
        } else {
            Self::Disabled
        }
    }
}

/// An organization: the tenant that owns nodes, roles, environments, data bags,
/// cookbooks and clients.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Org {
    /// Generated primary key.
    pub id: String,
    /// Authz entity that holds the organization's ACL.
    pub authz_id: String,
    /// Short, unique name used in every `/organizations/{name}` URL path.
    pub name: String,
    /// Human-readable name shown in the UI.
    pub full_name: String,
    /// Creation time as an RFC 3339 UTC timestamp with second precision.
    pub created_at: String,
    /// Last write time, same format as `created_at`.
    pub updated_at: String,
}

/// A user account with its password material and optional profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    /// Generated primary key.
    pub id: String,
    /// Authz entity that ACL grants point at.
    pub authz_id: String,
    /// Unique login name.
    pub username: String,
    /// Lower-cased email address; `None` when the account has none.
    pub email: Option<String>,
    /// Password hash exactly as stored; never log this.
    pub password_hash: String,
    /// Salt that belongs to `password_hash`; never log this.
    pub password_salt: String,
    /// Algorithm that produced `password_hash`, e.g. `bcrypt` or `sha1`.
    pub hash_type: String,
    /// Whether the account is a server (super) admin.
    pub admin: bool,
    /// Whether password-based system recovery is allowed for this account.
    pub recovery_authentication_enabled: bool,
    /// External identity-provider subject, used for header-based sign-in.
    pub external_authentication_uid: Option<String>,
    /// Free-form display name; falls back to the username in responses.
    pub display_name: Option<String>,
    /// Given name.
    pub first_name: Option<String>,
    /// Middle name.
    pub middle_name: Option<String>,
    /// Family name.
    pub last_name: Option<String>,
    /// Creation time as an RFC 3339 UTC timestamp with second precision.
    pub created_at: String,
    /// Last write time, same format as `created_at`.
    pub updated_at: String,
}

/// Everything needed to create a user in one transaction.
///
/// The hash and salt are passed through verbatim: hashing happens in the API
/// layer so the store never sees a plaintext password.
pub struct NewUserProvision<'a> {
    /// Unique login name.
    pub username: &'a str,
    /// Email address, stored lower-cased; `None` leaves it unset.
    pub email: Option<&'a str>,
    /// Algorithm that produced `password_hash`.
    pub hash_type: &'a str,
    /// Password hash to store.
    pub password_hash: &'a str,
    /// Salt that belongs to `password_hash`.
    pub password_salt: &'a str,
    /// Whether the account is a server (super) admin.
    pub admin: bool,
    /// Optional profile fields to persist with the account.
    pub profile: &'a UserProfile,
    /// Actor that receives every permission on the new account (the creator).
    pub creator_authz_id: Option<&'a str>,
    /// PEM of the default key to install, when the request asks for one.
    pub public_key: Option<&'a str>,
    /// Whether password-based system recovery is allowed for the account.
    pub recovery_authentication_enabled: bool,
}

impl std::fmt::Debug for NewUserProvision<'_> {
    /// Renders the request without the password hash or salt.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NewUserProvision")
            .field("username", &self.username)
            .field("email", &self.email)
            .field("hash_type", &self.hash_type)
            .field("admin", &self.admin)
            .field("profile", &self.profile)
            .field("creator_authz_id", &self.creator_authz_id)
            .field("has_public_key", &self.public_key.is_some())
            .field(
                "recovery_authentication_enabled",
                &self.recovery_authentication_enabled,
            )
            .finish_non_exhaustive()
    }
}

/// Profile fields stored alongside a user. Missing values are omitted from
/// the serialized user document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserProfile {
    /// External identity-provider subject, used for header-based sign-in.
    pub external_authentication_uid: Option<String>,
    /// Free-form display name.
    pub display_name: Option<String>,
    /// Given name.
    pub first_name: Option<String>,
    /// Middle name.
    pub middle_name: Option<String>,
    /// Family name.
    pub last_name: Option<String>,
}

/// A partial user update. For profile fields the outer `Option` says whether
/// the request supplied the field and the inner `Option` is its new value
/// (`None` clears it).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserPatch {
    /// Rename the account when set.
    pub new_username: Option<String>,
    /// Set the email address.
    pub email: Option<String>,
    /// Replace the password as `(hash, salt, hash_type)`.
    pub password: Option<(String, String, String)>,
    /// Promote or demote the server-admin flag.
    pub admin: Option<bool>,
    /// Allow or forbid password-based system recovery.
    pub recovery_authentication_enabled: Option<bool>,
    /// Replace or clear the external authentication uid.
    pub external_authentication_uid: Option<Option<String>>,
    /// Replace or clear the display name.
    pub display_name: Option<Option<String>>,
    /// Replace or clear the given name.
    pub first_name: Option<Option<String>>,
    /// Replace or clear the middle name.
    pub middle_name: Option<Option<String>>,
    /// Replace or clear the family name.
    pub last_name: Option<Option<String>>,
}

/// A Chef client: an API identity scoped to one organization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Client {
    /// Generated primary key.
    pub id: String,
    /// Organization that owns the client.
    pub org_id: String,
    /// Authz entity that ACL grants point at.
    pub authz_id: String,
    /// Unique name inside the organization.
    pub name: String,
    /// Whether the client is a validator (registers nodes, holds no data).
    pub validator: bool,
    /// Whether the client is an organization admin.
    pub admin: bool,
    /// Creation time as an RFC 3339 UTC timestamp with second precision.
    pub created_at: String,
    /// Last write time, same format as `created_at`.
    pub updated_at: String,
}

/// One public key of a user or client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActorKey {
    /// Id of the owning user or client.
    pub actor_id: String,
    /// Whether `actor_id` names a user or a client.
    pub actor_type: ActorType,
    /// Unique name of the key within the actor, e.g. `default`.
    pub key_name: String,
    /// PEM-encoded public key used to verify request signatures.
    pub public_key: String,
    /// `"infinity"` or an RFC 3339 timestamp.
    pub expires_at: String,
    /// Whether `expires_at` lies in the past, computed at read time.
    pub expired: bool,
}

/// A user or client that answers to one name, used during authentication to
/// decide which actor a signed request belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    /// Id of the user or client.
    pub actor_id: String,
    /// Authz entity of the actor, needed for the ACL checks after auth.
    pub authz_id: String,
    /// Username or client name as it appeared in the request.
    pub name: String,
    /// Whether this principal is a user or a client.
    pub actor_type: ActorType,
    /// Organization the name was resolved in, if any.
    pub org_id: Option<String>,
}

impl SqliteStore {
    /// Create an organization together with its authz actor.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] when the name is already taken and
    /// [`StoreError::Sqlite`] when either insert fails; nothing is written in
    /// that case.
    pub fn create_org(&self, name: &str, full_name: &str) -> Result<Org, StoreError> {
        let id = new_id();
        let authz_id = new_id();
        let now = now();
        let mut connection = self.connection();
        let transaction = connection.transaction()?;

        transaction
            .execute(
                "INSERT INTO orgs
                 (id, authz_id, name, full_name, assigned_at, last_updated_by, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, '', ?5, ?5)",
                params![id, authz_id, name, full_name, now],
            )
            .map_err(|error| conflict(error, format!("organization {name} already exists")))?;
        transaction
            .execute(
                "INSERT INTO authz_entities (authz_id, entity_type, org_id, created_at)
                 VALUES (?1, 'actor', ?2, ?3)",
                params![authz_id, id, now],
            )
            .map_err(StoreError::Sqlite)?;
        transaction.commit()?;

        Ok(Org {
            id,
            authz_id,
            name: name.into(),
            full_name: full_name.into(),
            created_at: now.clone(),
            updated_at: now,
        })
    }

    /// Replace the full name of an existing organization.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the organization does not exist and
    /// [`StoreError::Sqlite`] when the write or the read-back fails.
    pub fn update_org(&self, name: &str, full_name: &str) -> Result<Org, StoreError> {
        let now = now();
        let connection = self.connection();
        let changed = connection.execute(
            "UPDATE orgs SET full_name = ?2, updated_at = ?3 WHERE name = ?1",
            params![name, full_name, now],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("organization {name}")));
        }
        drop(connection);
        self.find_org(name)?
            .ok_or_else(|| StoreError::NotFound(format!("organization {name}")))
    }

    /// Look an organization up by its URL name. Returns `None` when it does not
    /// exist; a missing organization is not an error for the read path.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn find_org(&self, name: &str) -> Result<Option<Org>, StoreError> {
        let connection = self.connection();
        Ok(connection
            .query_row(
                "SELECT id, authz_id, name, full_name, created_at, updated_at
                 FROM orgs WHERE name = ?1",
                [name],
                |row| {
                    Ok(Org {
                        id: row.get(0)?,
                        authz_id: row.get(1)?,
                        name: row.get(2)?,
                        full_name: row.get(3)?,
                        created_at: row.get(4)?,
                        updated_at: row.get(5)?,
                    })
                },
            )
            .optional()?)
    }

    /// Look an organization up by its generated id, or `None` when unknown.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn find_org_by_id(&self, id: &str) -> Result<Option<Org>, StoreError> {
        let connection = self.connection();
        Ok(connection
            .query_row(
                "SELECT id, authz_id, name, full_name, created_at, updated_at
                 FROM orgs WHERE id = ?1",
                [id],
                |row| {
                    Ok(Org {
                        id: row.get(0)?,
                        authz_id: row.get(1)?,
                        name: row.get(2)?,
                        full_name: row.get(3)?,
                        created_at: row.get(4)?,
                        updated_at: row.get(5)?,
                    })
                },
            )
            .optional()?)
    }

    /// List every organization ordered by name.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn list_orgs(&self) -> Result<Vec<Org>, StoreError> {
        let connection = self.connection();
        let mut statement = connection.prepare(
            "SELECT id, authz_id, name, full_name, created_at, updated_at
             FROM orgs ORDER BY name",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(Org {
                id: row.get(0)?,
                authz_id: row.get(1)?,
                name: row.get(2)?,
                full_name: row.get(3)?,
                created_at: row.get(4)?,
                updated_at: row.get(5)?,
            })
        })?;
        let mut orgs = Vec::new();
        for row in rows {
            orgs.push(row?);
        }
        Ok(orgs)
    }

    /// Create a user with the legacy signature. The profile defaults to the
    /// username so callers that only know a name still produce a complete
    /// user document.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] when the username or email is already in
    /// use and [`StoreError::Sqlite`] when the transaction fails.
    pub fn create_user(
        &self,
        username: &str,
        email: &str,
        hash_type: &str,
        password_hash: &str,
        password_salt: &str,
        admin: Admin,
    ) -> Result<User, StoreError> {
        self.create_user_with_profile(
            username,
            Some(email),
            hash_type,
            password_hash,
            password_salt,
            admin,
            &UserProfile {
                display_name: Some(username.into()),
                first_name: Some(username.into()),
                last_name: Some(username.into()),
                ..Default::default()
            },
        )
    }

    /// Create a user and persist the optional profile fields.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] when the username or email is already in
    /// use and [`StoreError::Sqlite`] when the transaction fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "the Chef user PUT carries these fields separately and the \
                  trait signature mirrors them"
    )]
    pub fn create_user_with_profile(
        &self,
        username: &str,
        email: Option<&str>,
        hash_type: &str,
        password_hash: &str,
        password_salt: &str,
        admin: Admin,
        profile: &UserProfile,
    ) -> Result<User, StoreError> {
        self.create_user_provisioned(&NewUserProvision {
            username,
            email,
            hash_type,
            password_hash,
            password_salt,
            admin: admin.as_bool(),
            profile,
            creator_authz_id: None,
            public_key: None,
            recovery_authentication_enabled: false,
        })
    }

    /// Create a user with its profile, ACL, recovery flag and default key in
    /// one transaction.
    ///
    /// The API must not leave a half-created account behind when a follow-up
    /// step (grant, flag, key) fails.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] when the username or email is already in
    /// use and [`StoreError::Sqlite`] when any insert fails. A failed call
    /// leaves no account behind.
    pub fn create_user_provisioned(&self, spec: &NewUserProvision<'_>) -> Result<User, StoreError> {
        let email = spec.email.map(str::to_lowercase);
        let (admin, recovery) = (spec.admin, spec.recovery_authentication_enabled);
        let id = new_id();
        let authz_id = new_id();
        let now = now();
        // A new account inherits the ACL of the global `users` container and
        // gets every permission on itself, matching erchef's
        // `create_entity_with_container_acl`. The `server-admins` grants come
        // from the container, not from a hard-coded list.
        let users_container = self.ensure_global_container("users")?;
        let server_admins = self.ensure_global_group("server-admins")?;
        let mut connection = self.connection();
        let transaction = connection.transaction()?;

        reject_taken_email(&transaction, email.as_deref())?;
        insert_user_row(&transaction, &id, &authz_id, spec, email.as_deref(), &now)?;
        grant_provisioned_user(
            &transaction,
            &authz_id,
            spec,
            &users_container.authz_id,
            &server_admins.authz_id,
            &now,
        )?;
        insert_default_key(&transaction, &id, ActorType::User, spec.public_key, &now)?;
        transaction.commit()?;

        Ok(User {
            id,
            authz_id,
            username: spec.username.into(),
            email,
            password_hash: spec.password_hash.into(),
            password_salt: spec.password_salt.into(),
            hash_type: spec.hash_type.into(),
            admin,
            recovery_authentication_enabled: recovery,
            external_authentication_uid: spec.profile.external_authentication_uid.clone(),
            display_name: spec.profile.display_name.clone(),
            first_name: spec.profile.first_name.clone(),
            middle_name: spec.profile.middle_name.clone(),
            last_name: spec.profile.last_name.clone(),
            created_at: now.clone(),
            updated_at: now,
        })
    }

    /// Look a user up by username, or `None` when unknown.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn find_user(&self, username: &str) -> Result<Option<User>, StoreError> {
        let connection = self.connection();
        Ok(connection
            .query_row(
                "SELECT id, authz_id, username, email, password_hash, password_salt,
                        hash_type, admin, recovery_authentication_enabled,
                        external_authentication_uid, display_name, first_name, middle_name,
                        last_name, created_at, updated_at
                 FROM users WHERE username = ?1",
                [username],
                user_from_row,
            )
            .optional()?)
    }

    /// Look a user up by its generated id, or `None` when unknown.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn find_user_by_id(&self, id: &str) -> Result<Option<User>, StoreError> {
        let connection = self.connection();
        Ok(connection
            .query_row(
                "SELECT id, authz_id, username, email, password_hash, password_salt,
                        hash_type, admin, recovery_authentication_enabled,
                        external_authentication_uid, display_name, first_name, middle_name,
                        last_name, created_at, updated_at
                 FROM users WHERE id = ?1",
                [id],
                user_from_row,
            )
            .optional()?)
    }

    /// Create a client, its authz actor and nothing else.
    ///
    /// # Errors
    /// Returns [`StoreError::Conflict`] when the name is already used in that
    /// organization and [`StoreError::Sqlite`] when either insert fails.
    pub fn create_client(
        &self,
        org_id: &str,
        name: &str,
        validator: Validator,
        admin: Admin,
    ) -> Result<Client, StoreError> {
        let id = new_id();
        let authz_id = new_id();
        let now = now();
        let mut connection = self.connection();
        let transaction = connection.transaction()?;

        transaction
            .execute(
                "INSERT INTO clients
                 (id, org_id, authz_id, name, validator, admin, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                params![
                    id,
                    org_id,
                    authz_id,
                    name,
                    i64::from(validator.as_bool()),
                    i64::from(admin.as_bool()),
                    now
                ],
            )
            .map_err(|error| conflict(error, format!("client {name} already exists")))?;
        transaction
            .execute(
                "INSERT INTO authz_entities (authz_id, entity_type, org_id, created_at)
                 VALUES (?1, 'actor', ?2, ?3)",
                params![authz_id, org_id, now],
            )
            .map_err(StoreError::Sqlite)?;
        transaction.commit()?;

        Ok(Client {
            id,
            org_id: org_id.into(),
            authz_id,
            name: name.into(),
            validator: validator.as_bool(),
            admin: admin.as_bool(),
            created_at: now.clone(),
            updated_at: now,
        })
    }

    /// Create a client and give it the same ACL template as the org's
    /// `clients` container.
    ///
    /// When `creator_authz_id` is provided that actor receives every
    /// permission on the new client. When it is omitted the new client itself
    /// receives those permissions instead, which mirrors how a validator
    /// creates a client with superuser privileges.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the organization has no `clients`
    /// container, [`StoreError::Conflict`] when the client name is taken, and
    /// [`StoreError::Sqlite`] when the transaction fails.
    pub fn create_client_with_acl(
        &self,
        org_id: &str,
        name: &str,
        validator: Validator,
        admin: Admin,
        creator_authz_id: Option<&str>,
    ) -> Result<Client, StoreError> {
        let id = new_id();
        let now = now();
        let mut connection = self.connection();
        let transaction = connection.transaction()?;

        let authz_id = new_id();
        let container_authz_id: String = transaction
            .query_row(
                "SELECT authz_id FROM containers WHERE org_id = ?1 AND name = 'clients'",
                [org_id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| StoreError::NotFound("container clients".into()))?;
        transaction.execute(
            "INSERT INTO authz_entities (authz_id, entity_type, org_id, created_at)
             VALUES (?1, 'actor', ?2, ?3)",
            params![authz_id, org_id, now],
        )?;
        transaction.execute(
            "INSERT OR IGNORE INTO authz_acl_actor (target_authz_id, permission, actor_authz_id)
             SELECT ?1, permission, actor_authz_id FROM authz_acl_actor
             WHERE target_authz_id = ?2",
            params![authz_id, container_authz_id],
        )?;
        transaction.execute(
            "INSERT OR IGNORE INTO authz_acl_group (target_authz_id, permission, group_authz_id)
             SELECT ?1, permission, group_authz_id FROM authz_acl_group
             WHERE target_authz_id = ?2",
            params![authz_id, container_authz_id],
        )?;
        transaction
            .execute(
                "INSERT INTO clients
                 (id, org_id, authz_id, name, validator, admin, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                params![
                    id,
                    org_id,
                    authz_id,
                    name,
                    i64::from(validator.as_bool()),
                    i64::from(admin.as_bool()),
                    now
                ],
            )
            .map_err(|error| conflict(error, format!("client {name} already exists")))?;
        let granted = creator_authz_id.unwrap_or(&authz_id);
        crate::objects::grant_actor_all(&transaction, &authz_id, granted)?;
        // Non-validator clients are placed in their own ACL upstream; the
        // creator's grants are additive, not a replacement. Validators have no
        // self-service permissions.
        if validator == Validator::No {
            crate::objects::grant_actor_all(&transaction, &authz_id, &authz_id)?;
        }
        transaction.commit()?;

        Ok(Client {
            id,
            org_id: org_id.into(),
            authz_id,
            name: name.into(),
            validator: validator.as_bool(),
            admin: admin.as_bool(),
            created_at: now.clone(),
            updated_at: now,
        })
    }

    /// Create a client, its ACL, its default key and its group memberships in
    /// one transaction.
    ///
    /// The API cannot do this atomically across separate store calls; a crash
    /// between them would leave a client that can neither authenticate nor act
    /// as the admin it claims to be.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the organization has no `clients`
    /// container, [`StoreError::Conflict`] when the client name is taken, and
    /// [`StoreError::Sqlite`] when the transaction fails.
    pub fn create_client_provisioned(
        &self,
        org_id: &str,
        name: &str,
        validator: Validator,
        admin: Admin,
        creator_authz_id: Option<&str>,
        public_key: Option<&str>,
    ) -> Result<Client, StoreError> {
        let id = new_id();
        let now = now();
        let mut connection = self.connection();
        let transaction = connection.transaction()?;

        let authz_id = new_id();
        let container_authz_id: String = transaction
            .query_row(
                "SELECT authz_id FROM containers WHERE org_id = ?1 AND name = 'clients'",
                [org_id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| StoreError::NotFound("container clients".into()))?;
        transaction.execute(
            "INSERT INTO authz_entities (authz_id, entity_type, org_id, created_at)
             VALUES (?1, 'actor', ?2, ?3)",
            params![authz_id, org_id, now],
        )?;
        transaction.execute(
            "INSERT OR IGNORE INTO authz_acl_actor (target_authz_id, permission, actor_authz_id)
             SELECT ?1, permission, actor_authz_id FROM authz_acl_actor
             WHERE target_authz_id = ?2",
            params![authz_id, container_authz_id],
        )?;
        transaction.execute(
            "INSERT OR IGNORE INTO authz_acl_group (target_authz_id, permission, group_authz_id)
             SELECT ?1, permission, group_authz_id FROM authz_acl_group
             WHERE target_authz_id = ?2",
            params![authz_id, container_authz_id],
        )?;
        transaction
            .execute(
                "INSERT INTO clients
                 (id, org_id, authz_id, name, validator, admin, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                params![
                    id,
                    org_id,
                    authz_id,
                    name,
                    i64::from(validator.as_bool()),
                    i64::from(admin.as_bool()),
                    now
                ],
            )
            .map_err(|error| conflict(error, format!("client {name} already exists")))?;
        let granted = creator_authz_id.unwrap_or(&authz_id);
        crate::objects::grant_actor_all(&transaction, &authz_id, granted)?;
        if validator == Validator::No {
            crate::objects::grant_actor_all(&transaction, &authz_id, &authz_id)?;
        }

        if let Some(public_key) = public_key {
            transaction.execute(
                "INSERT INTO actor_keys
                 (actor_id, actor_type, key_name, public_key, key_version, expires_at,
                  last_updated_by, created_at, updated_at)
                 VALUES (?1, 'client', 'default', ?2, 1, 'infinity', '', ?3, ?3)",
                params![id, public_key, now],
            )?;
        }
        let group = |name: &str| -> Result<Option<String>, StoreError> {
            Ok(transaction
                .query_row(
                    "SELECT authz_id FROM groups WHERE org_id = ?1 AND name = ?2",
                    params![org_id, name],
                    |row| row.get(0),
                )
                .optional()?)
        };
        for group_name in ["clients"]
            .into_iter()
            .chain(admin.as_bool().then_some("admins"))
        {
            if let Some(group_authz_id) = group(group_name)? {
                transaction.execute(
                    "INSERT OR IGNORE INTO authz_group_actors
                     (group_authz_id, actor_authz_id)
                     VALUES (?1, ?2)",
                    params![group_authz_id, authz_id],
                )?;
            }
        }
        transaction.commit()?;

        Ok(Client {
            id,
            org_id: org_id.into(),
            authz_id,
            name: name.into(),
            validator: validator.as_bool(),
            admin: admin.as_bool(),
            created_at: now.clone(),
            updated_at: now,
        })
    }

    /// Rename a client and replace the flags that were supplied; `None` keeps
    /// the current value.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the client does not exist,
    /// [`StoreError::Conflict`] when the new name is taken, and
    /// [`StoreError::Sqlite`] when the write or the read-back fails.
    pub fn update_client(
        &self,
        org_id: &str,
        name: &str,
        new_name: &str,
        validator: Option<bool>,
        admin: Option<bool>,
    ) -> Result<Client, StoreError> {
        let now = now();
        let connection = self.connection();
        let changed = connection
            .execute(
                "UPDATE clients
                 SET name = ?3,
                     validator = COALESCE(?4, validator),
                     admin = COALESCE(?5, admin),
                     updated_at = ?6
                 WHERE org_id = ?1 AND name = ?2",
                params![
                    org_id,
                    name,
                    new_name,
                    validator.map(i64::from),
                    admin.map(i64::from),
                    now
                ],
            )
            .map_err(|error| conflict(error, format!("client {new_name} already exists")))?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("client {name}")));
        }
        drop(connection);
        self.find_client(org_id, new_name)?
            .ok_or_else(|| StoreError::NotFound(format!("client {new_name}")))
    }

    /// Look a client up by name inside one organization, or `None` when the
    /// organization has no such client.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn find_client(&self, org_id: &str, name: &str) -> Result<Option<Client>, StoreError> {
        let connection = self.connection();
        Ok(connection
            .query_row(
                "SELECT id, org_id, authz_id, name, validator, admin, created_at, updated_at
                 FROM clients WHERE org_id = ?1 AND name = ?2",
                params![org_id, name],
                |row| {
                    Ok(Client {
                        id: row.get(0)?,
                        org_id: row.get(1)?,
                        authz_id: row.get(2)?,
                        name: row.get(3)?,
                        validator: row.get::<_, i64>(4)? != 0,
                        admin: row.get::<_, i64>(5)? != 0,
                        created_at: row.get(6)?,
                        updated_at: row.get(7)?,
                    })
                },
            )
            .optional()?)
    }

    /// List the clients of one organization ordered by name.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn list_clients(&self, org_id: &str) -> Result<Vec<Client>, StoreError> {
        let connection = self.connection();
        let mut statement = connection.prepare(
            "SELECT id, org_id, authz_id, name, validator, admin, created_at, updated_at
             FROM clients WHERE org_id = ?1 ORDER BY name",
        )?;
        let rows = statement.query_map([org_id], |row| {
            Ok(Client {
                id: row.get(0)?,
                org_id: row.get(1)?,
                authz_id: row.get(2)?,
                name: row.get(3)?,
                validator: row.get::<_, i64>(4)? != 0,
                admin: row.get::<_, i64>(5)? != 0,
                created_at: row.get(6)?,
                updated_at: row.get(7)?,
            })
        })?;
        let mut clients = Vec::new();
        for row in rows {
            clients.push(row?);
        }
        Ok(clients)
    }

    /// Loads only the clients whose ids are in `ids`.
    ///
    /// An empty `ids` returns an empty vector without querying.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn find_clients_by_ids(
        &self,
        org_id: &str,
        ids: &[String],
    ) -> Result<Vec<Client>, StoreError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let connection = self.connection();
        let sql = format!(
            "SELECT id, org_id, authz_id, name, validator, admin, created_at, updated_at
             FROM clients WHERE org_id = ? AND id IN ({}) ORDER BY name",
            in_placeholders(ids.len())
        );
        let mut statement = connection.prepare(&sql)?;
        let mut values: Vec<&str> = Vec::with_capacity(ids.len() + 1);
        values.push(org_id);
        values.extend(ids.iter().map(String::as_str));
        let rows = statement.query_map(params_from_iter(values), |row| {
            Ok(Client {
                id: row.get(0)?,
                org_id: row.get(1)?,
                authz_id: row.get(2)?,
                name: row.get(3)?,
                validator: row.get::<_, i64>(4)? != 0,
                admin: row.get::<_, i64>(5)? != 0,
                created_at: row.get(6)?,
                updated_at: row.get(7)?,
            })
        })?;
        let mut clients = Vec::new();
        for row in rows {
            clients.push(row?);
        }
        Ok(clients)
    }

    /// Delete a client, its actor keys and its authz entity in one transaction.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the client does not exist and
    /// [`StoreError::Sqlite`] when the transaction fails.
    pub fn delete_client(&self, org_id: &str, name: &str) -> Result<(), StoreError> {
        let mut connection = self.connection();
        let transaction = connection.transaction()?;
        let client = transaction
            .query_row(
                "SELECT id, authz_id FROM clients WHERE org_id = ?1 AND name = ?2",
                params![org_id, name],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?
            .ok_or_else(|| StoreError::NotFound(format!("client {name}")))?;

        transaction.execute(
            "DELETE FROM actor_keys WHERE actor_id = ?1 AND actor_type = 'client'",
            [&client.0],
        )?;
        transaction.execute(
            "DELETE FROM authz_entities WHERE authz_id = ?1",
            [&client.1],
        )?;
        transaction.execute("DELETE FROM clients WHERE id = ?1", [&client.0])?;
        transaction.commit()?;
        Ok(())
    }

    /// Add a public key that never expires.
    ///
    /// # Errors
    /// Returns [`StoreError::Invalid`] for an empty key name or public key,
    /// [`StoreError::Conflict`] when the actor already has a key of that name,
    /// and [`StoreError::Sqlite`] when the insert fails.
    pub fn add_actor_key(
        &self,
        actor_id: &str,
        actor_type: ActorType,
        key_name: &str,
        public_key: &str,
    ) -> Result<(), StoreError> {
        self.create_actor_key(actor_id, actor_type, key_name, public_key, "infinity")
            .map(|_| ())
    }

    /// Replace the actor's default key, creating it if it does not exist yet.
    ///
    /// # Errors
    /// Returns [`StoreError::Invalid`] for an empty public key and
    /// [`StoreError::Sqlite`] when the read, insert or update fails.
    pub fn update_or_create_default_key(
        &self,
        actor_id: &str,
        actor_type: ActorType,
        public_key: &str,
    ) -> Result<ActorKey, StoreError> {
        if self
            .find_actor_key(actor_id, actor_type, "default")?
            .is_some()
        {
            // Replacing the default key resets its lifetime; the upstream API
            // has no way to set an expiry through client/user PUTs.
            self.update_actor_key(
                actor_id,
                actor_type,
                "default",
                None,
                Some(public_key),
                Some("infinity"),
            )
        } else {
            self.create_actor_key(actor_id, actor_type, "default", public_key, "infinity")
        }
    }

    /// Create a key for an actor. `expires_at` is either `"infinity"` or an
    /// RFC 3339 timestamp.
    ///
    /// # Errors
    /// Returns [`StoreError::Invalid`] for an empty key name or public key and
    /// for an expiry that is neither `"infinity"` nor RFC 3339,
    /// [`StoreError::Conflict`] when the actor already has a key of that name,
    /// and [`StoreError::Sqlite`] when the insert or the read-back fails.
    pub fn create_actor_key(
        &self,
        actor_id: &str,
        actor_type: ActorType,
        key_name: &str,
        public_key: &str,
        expires_at: &str,
    ) -> Result<ActorKey, StoreError> {
        if key_name.is_empty() {
            return Err(StoreError::Invalid("key name must not be empty".into()));
        }
        if public_key.is_empty() {
            return Err(StoreError::Invalid("public key must not be empty".into()));
        }
        validate_key_expiry(expires_at)?;

        let now = now();
        let connection = self.connection();
        connection
            .execute(
                "INSERT INTO actor_keys
                 (actor_id, actor_type, key_name, public_key, key_version, expires_at,
                  last_updated_by, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5, '', ?6, ?6)",
                params![
                    actor_id,
                    actor_type.as_str(),
                    key_name,
                    public_key,
                    expires_at,
                    now
                ],
            )
            .map_err(|error| conflict(error, format!("key {key_name} already exists")))?;
        drop(connection);
        self.find_actor_key(actor_id, actor_type, key_name)?
            .ok_or_else(|| StoreError::NotFound(format!("key {key_name}")))
    }

    /// Look one key up, or `None` when the actor has no key of that name.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn find_actor_key(
        &self,
        actor_id: &str,
        actor_type: ActorType,
        key_name: &str,
    ) -> Result<Option<ActorKey>, StoreError> {
        let connection = self.connection();
        Ok(connection
            .query_row(
                "SELECT actor_id, actor_type, key_name, public_key, expires_at
                 FROM actor_keys
                 WHERE actor_id = ?1 AND actor_type = ?2 AND key_name = ?3",
                params![actor_id, actor_type.as_str(), key_name],
                actor_key_from_row,
            )
            .optional()?)
    }

    /// Update a key. Omitted fields are preserved. Renaming the `default` key
    /// is rejected because it is the canonical key for the actor.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the key does not exist,
    /// [`StoreError::Invalid`] for an empty name, public key or expiry and for a
    /// rename of the `default` key, [`StoreError::Conflict`] when the new name
    /// is taken, and [`StoreError::Sqlite`] when the write fails.
    pub fn update_actor_key(
        &self,
        actor_id: &str,
        actor_type: ActorType,
        key_name: &str,
        new_key_name: Option<&str>,
        public_key: Option<&str>,
        expires_at: Option<&str>,
    ) -> Result<ActorKey, StoreError> {
        let current = self
            .find_actor_key(actor_id, actor_type, key_name)?
            .ok_or_else(|| StoreError::NotFound(format!("key {key_name}")))?;

        if let Some(new_key_name) = new_key_name {
            if new_key_name.is_empty() {
                return Err(StoreError::Invalid("key name must not be empty".into()));
            }
            if key_name == "default" && new_key_name != "default" {
                return Err(StoreError::Invalid(
                    "the default key cannot be renamed".into(),
                ));
            }
        }
        if public_key.is_some_and(str::is_empty) {
            return Err(StoreError::Invalid("public key must not be empty".into()));
        }

        let now = now();
        let connection = self.connection();
        connection
            .execute(
                "UPDATE actor_keys
                 SET key_name = COALESCE(?3, key_name),
                     public_key = COALESCE(?4, public_key),
                     key_version = CASE WHEN ?4 IS NULL THEN key_version ELSE 1 END,
                     expires_at = COALESCE(?5, expires_at),
                     updated_at = ?6
                 WHERE actor_id = ?1 AND actor_type = ?2 AND key_name = ?7",
                params![
                    actor_id,
                    actor_type.as_str(),
                    new_key_name,
                    public_key,
                    expires_at,
                    now,
                    key_name
                ],
            )
            .map_err(|error| conflict(error, format!("key {key_name} already exists")))?;
        drop(connection);

        let updated_name = new_key_name.unwrap_or(&current.key_name);
        self.find_actor_key(actor_id, actor_type, updated_name)?
            .ok_or_else(|| StoreError::NotFound(format!("key {updated_name}")))
    }

    /// Delete one key of an actor.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the actor has no such key and
    /// [`StoreError::Sqlite`] when the delete fails.
    pub fn delete_actor_key(
        &self,
        actor_id: &str,
        actor_type: ActorType,
        key_name: &str,
    ) -> Result<(), StoreError> {
        let connection = self.connection();
        let changed = connection.execute(
            "DELETE FROM actor_keys
             WHERE actor_id = ?1 AND actor_type = ?2 AND key_name = ?3",
            params![actor_id, actor_type.as_str(), key_name],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("key {key_name}")));
        }
        Ok(())
    }

    /// Every key of an actor, expired ones included. Same as
    /// [`Self::list_actor_keys`]; kept for the Chef client API.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn find_actor_keys(
        &self,
        actor_id: &str,
        actor_type: ActorType,
    ) -> Result<Vec<ActorKey>, StoreError> {
        self.list_actor_keys(actor_id, actor_type)
    }

    /// List all keys for an actor, including expired keys and their expiry state.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn list_actor_keys(
        &self,
        actor_id: &str,
        actor_type: ActorType,
    ) -> Result<Vec<ActorKey>, StoreError> {
        let connection = self.connection();
        let mut statement = connection.prepare(
            "SELECT actor_id, actor_type, key_name, public_key, expires_at
             FROM actor_keys
             WHERE actor_id = ?1 AND actor_type = ?2
             ORDER BY key_name",
        )?;
        let rows =
            statement.query_map(params![actor_id, actor_type.as_str()], actor_key_from_row)?;

        let mut keys = Vec::new();
        for row in rows {
            keys.push(row?);
        }
        Ok(keys)
    }

    /// Actors that answer to `name`: the organization's client of that name and
    /// the user of that name, in that order.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when either lookup fails.
    pub fn find_principals(
        &self,
        org_id: Option<&str>,
        name: &str,
    ) -> Result<Vec<Principal>, StoreError> {
        let mut principals = Vec::new();

        if let Some(org_id) = org_id {
            if let Some(client) = self.find_client(org_id, name)? {
                principals.push(Principal {
                    actor_id: client.id,
                    authz_id: client.authz_id,
                    name: client.name,
                    actor_type: ActorType::Client,
                    org_id: Some(org_id.to_string()),
                });
            }
        }

        if let Some(user) = self.find_user(name)? {
            principals.push(Principal {
                actor_id: user.id,
                authz_id: user.authz_id,
                name: user.username,
                actor_type: ActorType::User,
                org_id: org_id.map(ToString::to_string),
            });
        }

        Ok(principals)
    }

    /// Every key of one principal, including expired ones.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn find_principal_keys(&self, principal: &Principal) -> Result<Vec<ActorKey>, StoreError> {
        self.find_actor_keys(&principal.actor_id, principal.actor_type)
    }

    /// List every user ordered by username.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn list_users(&self) -> Result<Vec<User>, StoreError> {
        self.list_users_filtered(None, None)
    }

    /// List users, optionally filtered by case-insensitive email or exact
    /// external authentication uid.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn list_users_filtered(
        &self,
        email: Option<&str>,
        external_authentication_uid: Option<&str>,
    ) -> Result<Vec<User>, StoreError> {
        let connection = self.connection();
        let mut statement = connection.prepare(
            "SELECT id, authz_id, username, email, password_hash, password_salt,
                    hash_type, admin, recovery_authentication_enabled,
                    external_authentication_uid, display_name, first_name, middle_name,
                    last_name, created_at, updated_at
             FROM users
             WHERE (?1 IS NULL OR lower(email) = lower(?1))
               AND (?2 IS NULL OR external_authentication_uid = ?2)
             ORDER BY username",
        )?;
        let rows =
            statement.query_map(params![email, external_authentication_uid], user_from_row)?;

        let mut users = Vec::new();
        for row in rows {
            users.push(row?);
        }
        Ok(users)
    }

    /// Update the fields the legacy PUT exposes; `None` keeps a field as is.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the user does not exist,
    /// [`StoreError::Conflict`] when the email is already in use, and
    /// [`StoreError::Sqlite`] when the write fails.
    pub fn update_user(
        &self,
        username: &str,
        email: Option<&str>,
        password: Option<(&str, &str, &str)>,
        admin: Option<bool>,
    ) -> Result<User, StoreError> {
        self.update_user_patch(
            username,
            &UserPatch {
                email: email.map(ToString::to_string),
                password: password.map(|(hash, salt, hash_type)| {
                    (hash.to_string(), salt.to_string(), hash_type.to_string())
                }),
                admin,
                ..Default::default()
            },
        )
    }

    /// Apply a validated partial update, including optional renames. Email
    /// uniqueness is compared case-insensitively, matching upstream's
    /// functional index on `lower(email)`.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the user does not exist,
    /// [`StoreError::Conflict`] when the new username or email is already in
    /// use, and [`StoreError::Sqlite`] when the write fails.
    pub fn update_user_patch(&self, username: &str, patch: &UserPatch) -> Result<User, StoreError> {
        let current = self
            .find_user(username)?
            .ok_or_else(|| StoreError::NotFound(format!("user {username}")))?;
        let new_username = patch
            .new_username
            .as_deref()
            .unwrap_or(current.username.as_str());
        let new_email = patch
            .email
            .as_ref()
            .map(|email| email.to_lowercase())
            .or(current.email.clone());

        self.reject_user_conflict(&current, new_username, new_email.as_deref())?;

        let now = now();
        let profile =
            |value: &Option<Option<String>>| (i64::from(value.is_some()), value.clone().flatten());
        let (ext_set, ext_value) = profile(&patch.external_authentication_uid);
        let (display_set, display_value) = profile(&patch.display_name);
        let (first_set, first_value) = profile(&patch.first_name);
        let (middle_set, middle_value) = profile(&patch.middle_name);
        let (last_set, last_value) = profile(&patch.last_name);
        // The account row and its server-admins membership must move together:
        // a failure between them would leave `admin = true` without the group
        // that actually grants the rights (or the reverse).
        let admin_group = match patch.admin {
            Some(_) => Some(self.ensure_global_group("server-admins")?.authz_id),
            None => None,
        };
        // Keep the connection guard in an inner scope: `connection()` locks the
        // store's single connection, so the trailing `find_user` would deadlock
        // if the guard were still held.
        {
            let mut connection = self.connection();
            let transaction =
                connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let changed = transaction.execute(
                "UPDATE users
                 SET username = ?2,
                     email = ?3,
                     password_hash = COALESCE(?4, password_hash),
                     password_salt = COALESCE(?5, password_salt),
                     hash_type = COALESCE(?6, hash_type),
                     admin = COALESCE(?7, admin),
                     recovery_authentication_enabled = COALESCE(?8, recovery_authentication_enabled),
                     external_authentication_uid =
                         CASE WHEN ?9 THEN ?10 ELSE external_authentication_uid END,
                     display_name = CASE WHEN ?11 THEN ?12 ELSE display_name END,
                     first_name = CASE WHEN ?13 THEN ?14 ELSE first_name END,
                     middle_name = CASE WHEN ?15 THEN ?16 ELSE middle_name END,
                     last_name = CASE WHEN ?17 THEN ?18 ELSE last_name END,
                     updated_at = ?19
                 WHERE id = ?1",
                params![
                    current.id,
                    new_username,
                    new_email,
                    patch.password.as_ref().map(|value| value.0.as_str()),
                    patch.password.as_ref().map(|value| value.1.as_str()),
                    patch.password.as_ref().map(|value| value.2.as_str()),
                    patch.admin.map(i64::from),
                    patch
                        .recovery_authentication_enabled
                        .map(i64::from),
                    ext_set,
                    ext_value,
                    display_set,
                    display_value,
                    first_set,
                    first_value,
                    middle_set,
                    middle_value,
                    last_set,
                    last_value,
                    now
                ],
            )?;
            if changed == 0 {
                return Err(StoreError::NotFound(format!("user {username}")));
            }
            sync_admin_membership(
                &transaction,
                patch.admin,
                admin_group.as_deref(),
                &current.authz_id,
            )?;
            transaction.commit()?;
        }
        self.find_user(new_username)?
            .ok_or_else(|| StoreError::NotFound(format!("user {new_username}")))
    }

    /// Reject a rename or email change that would collide with another account.
    fn reject_user_conflict(
        &self,
        current: &User,
        new_username: &str,
        new_email: Option<&str>,
    ) -> Result<(), StoreError> {
        if new_username != current.username && self.find_user(new_username)?.is_some() {
            return Err(StoreError::Conflict(
                "Username or email address already in use.".into(),
            ));
        }
        let Some(email) = new_email else {
            return Ok(());
        };
        let taken: i64 = self.connection().query_row(
            "SELECT EXISTS (
                 SELECT 1 FROM users WHERE lower(email) = lower(?1) AND id <> ?2
             )",
            params![email, current.id],
            |row| row.get(0),
        )?;
        if taken != 0 {
            return Err(StoreError::Conflict(
                "Username or email address already in use.".into(),
            ));
        }
        Ok(())
    }

    /// Replace the password hash only when the stored hash is unchanged.
    ///
    /// Returns `false` when a concurrent password change won; the caller must
    /// not retry blindly, because the new hash is the one the user just chose.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the write fails.
    pub fn update_user_password_if_unchanged(
        &self,
        username: &str,
        expected_hash: &str,
        password: (&str, &str, &str),
    ) -> Result<bool, StoreError> {
        let connection = self.connection();
        let changed = connection.execute(
            "UPDATE users
             SET password_hash = ?2, password_salt = ?3, hash_type = ?4, updated_at = ?5
             WHERE username = ?1 AND password_hash = ?6",
            params![
                username,
                password.0,
                password.1,
                password.2,
                now(),
                expected_hash
            ],
        )?;
        Ok(changed > 0)
    }

    /// True when both users belong to at least one common organization.
    ///
    /// # Errors
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn users_share_org(
        &self,
        left_user_id: &str,
        right_user_id: &str,
    ) -> Result<bool, StoreError> {
        let connection = self.connection();
        let shared: i64 = connection.query_row(
            "SELECT EXISTS (
                 SELECT 1
                 FROM org_user_associations left_assoc
                 JOIN org_user_associations right_assoc
                   ON left_assoc.org_id = right_assoc.org_id
                 WHERE left_assoc.user_id = ?1 AND right_assoc.user_id = ?2
             )",
            params![left_user_id, right_user_id],
            |row| row.get(0),
        )?;
        Ok(shared != 0)
    }

    /// Enable or disable password-based system recovery for a user.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the user does not exist and
    /// [`StoreError::Sqlite`] when the write fails.
    pub fn set_recovery_authentication_enabled(
        &self,
        username: &str,
        enabled: RecoveryAuthentication,
    ) -> Result<(), StoreError> {
        let now = now();
        let connection = self.connection();
        let changed = connection.execute(
            "UPDATE users
             SET recovery_authentication_enabled = ?2, updated_at = ?3
             WHERE username = ?1",
            params![username, i64::from(enabled.as_bool()), now],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("user {username}")));
        }
        Ok(())
    }

    /// Delete a user, its actor keys and its authz entity in one transaction.
    ///
    /// # Errors
    /// Returns [`StoreError::NotFound`] when the user does not exist and
    /// [`StoreError::Sqlite`] when the transaction fails.
    pub fn delete_user(&self, username: &str) -> Result<(), StoreError> {
        let mut connection = self.connection();
        let transaction = connection.transaction()?;
        let user = transaction
            .query_row(
                "SELECT id, authz_id FROM users WHERE username = ?1",
                [username],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?
            .ok_or_else(|| StoreError::NotFound(format!("user {username}")))?;

        transaction.execute(
            "DELETE FROM actor_keys WHERE actor_id = ?1 AND actor_type = 'user'",
            [&user.0],
        )?;
        transaction.execute("DELETE FROM authz_entities WHERE authz_id = ?1", [&user.1])?;
        transaction.execute("DELETE FROM users WHERE id = ?1", [&user.0])?;
        transaction.commit()?;
        Ok(())
    }
}

/// Add or remove a user's `server-admins` membership so it matches `admin`.
///
/// A `None` flag or a missing group leaves the membership untouched.
fn sync_admin_membership(
    transaction: &Transaction<'_>,
    admin: Option<bool>,
    admin_group_authz_id: Option<&str>,
    actor_authz_id: &str,
) -> Result<(), StoreError> {
    let (Some(admin), Some(group_authz_id)) = (admin, admin_group_authz_id) else {
        return Ok(());
    };
    if admin {
        transaction.execute(
            "INSERT OR IGNORE INTO authz_group_actors (group_authz_id, actor_authz_id)
             VALUES (?1, ?2)",
            params![group_authz_id, actor_authz_id],
        )?;
    } else {
        transaction.execute(
            "DELETE FROM authz_group_actors
             WHERE group_authz_id = ?1 AND actor_authz_id = ?2",
            params![group_authz_id, actor_authz_id],
        )?;
    }
    Ok(())
}

/// Reject a create when another account already uses `email`, compared
/// case-insensitively so `Alice@example.com` collides with `alice@example.com`.
fn reject_taken_email(
    transaction: &Transaction<'_>,
    email: Option<&str>,
) -> Result<(), StoreError> {
    let Some(email) = email else {
        return Ok(());
    };
    let taken: i64 = transaction.query_row(
        "SELECT EXISTS (SELECT 1 FROM users WHERE lower(email) = lower(?1))",
        [email],
        |row| row.get(0),
    )?;
    if taken != 0 {
        return Err(StoreError::Conflict(
            "Username or email address already in use.".into(),
        ));
    }
    Ok(())
}

/// Insert the `users` row of a freshly provisioned account.
fn insert_user_row(
    transaction: &Transaction<'_>,
    id: &str,
    authz_id: &str,
    spec: &NewUserProvision<'_>,
    email: Option<&str>,
    now: &str,
) -> Result<(), StoreError> {
    transaction
        .execute(
            "INSERT INTO users
             (id, authz_id, username, email, password_hash, password_salt, hash_type,
              admin, recovery_authentication_enabled, external_authentication_uid,
              display_name, first_name, middle_name, last_name, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?15)",
            params![
                id,
                authz_id,
                spec.username,
                email,
                spec.password_hash,
                spec.password_salt,
                spec.hash_type,
                i64::from(spec.admin),
                i64::from(spec.recovery_authentication_enabled),
                spec.profile.external_authentication_uid,
                spec.profile.display_name,
                spec.profile.first_name,
                spec.profile.middle_name,
                spec.profile.last_name,
                now
            ],
        )
        .map_err(|error| {
            conflict(
                error,
                "Username or email address already in use.".to_string(),
            )
        })?;
    Ok(())
}

/// Seed a new account's authz entity, self-grant, inherited container ACL,
/// optional `server-admins` membership and creator grant.
fn grant_provisioned_user(
    transaction: &Transaction<'_>,
    authz_id: &str,
    spec: &NewUserProvision<'_>,
    users_container_authz_id: &str,
    server_admins_authz_id: &str,
    now: &str,
) -> Result<(), StoreError> {
    transaction
        .execute(
            "INSERT INTO authz_entities (authz_id, entity_type, org_id, created_at)
             VALUES (?1, 'actor', NULL, ?2)",
            params![authz_id, now],
        )
        .map_err(StoreError::Sqlite)?;
    crate::objects::grant_actor_all(transaction, authz_id, authz_id)?;
    transaction.execute(
        "INSERT OR IGNORE INTO authz_acl_actor
         (target_authz_id, permission, actor_authz_id)
         SELECT ?1, permission, actor_authz_id
         FROM authz_acl_actor WHERE target_authz_id = ?2",
        params![authz_id, users_container_authz_id],
    )?;
    transaction.execute(
        "INSERT OR IGNORE INTO authz_acl_group
         (target_authz_id, permission, group_authz_id)
         SELECT ?1, permission, group_authz_id
         FROM authz_acl_group WHERE target_authz_id = ?2",
        params![authz_id, users_container_authz_id],
    )?;
    if spec.admin {
        transaction.execute(
            "INSERT OR IGNORE INTO authz_group_actors (group_authz_id, actor_authz_id)
             VALUES (?1, ?2)",
            params![server_admins_authz_id, authz_id],
        )?;
    }
    if let Some(creator) = spec.creator_authz_id {
        crate::objects::grant_actor_all(transaction, authz_id, creator)?;
    }
    Ok(())
}

/// Insert an actor's `default` key when the request supplied a PEM.
fn insert_default_key(
    transaction: &Transaction<'_>,
    actor_id: &str,
    actor_type: ActorType,
    public_key: Option<&str>,
    now: &str,
) -> Result<(), StoreError> {
    let Some(public_key) = public_key else {
        return Ok(());
    };
    transaction.execute(
        "INSERT INTO actor_keys
         (actor_id, actor_type, key_name, public_key, key_version, expires_at,
          last_updated_by, created_at, updated_at)
         VALUES (?1, ?2, 'default', ?3, 1, 'infinity', '', ?4, ?4)",
        params![actor_id, actor_type.as_str(), public_key, now],
    )?;
    Ok(())
}

/// Decode the canonical user column order used by every user query.
pub(crate) fn user_from_row(row: &Row<'_>) -> rusqlite::Result<User> {
    Ok(User {
        id: row.get(0)?,
        authz_id: row.get(1)?,
        username: row.get(2)?,
        email: row.get(3)?,
        password_hash: row.get(4)?,
        password_salt: row.get(5)?,
        hash_type: row.get(6)?,
        admin: row.get::<_, i64>(7)? != 0,
        recovery_authentication_enabled: row.get::<_, i64>(8)? != 0,
        external_authentication_uid: row.get(9)?,
        display_name: row.get(10)?,
        first_name: row.get(11)?,
        middle_name: row.get(12)?,
        last_name: row.get(13)?,
        created_at: row.get(14)?,
        updated_at: row.get(15)?,
    })
}

fn actor_key_from_row(row: &Row<'_>) -> rusqlite::Result<ActorKey> {
    let actor_type = match row.get::<_, String>(1)?.as_str() {
        "user" => ActorType::User,
        _ => ActorType::Client,
    };
    let expires_at: String = row.get(4)?;
    Ok(ActorKey {
        actor_id: row.get(0)?,
        actor_type,
        key_name: row.get(2)?,
        public_key: row.get(3)?,
        expired: key_is_expired(&expires_at),
        expires_at,
    })
}

fn key_is_expired(expires_at: &str) -> bool {
    if expires_at == "infinity" {
        return false;
    }
    if let Ok(expires_at) = DateTime::parse_from_rfc3339(expires_at) {
        expires_at.with_timezone(&Utc) <= Utc::now()
    } else {
        // An unparseable expiry cannot prove the key is still valid, so it
        // fails closed instead of staying usable forever.
        tracing::warn!(
            expires_at,
            "unparseable actor key expiry; treating the key as expired"
        );
        true
    }
}

/// Reject an expiry the read path cannot parse.
fn validate_key_expiry(expires_at: &str) -> Result<(), StoreError> {
    if expires_at == "infinity" || DateTime::parse_from_rfc3339(expires_at).is_ok() {
        return Ok(());
    }
    Err(StoreError::Invalid(format!(
        "expires_at must be \"infinity\" or an RFC 3339 timestamp, got {expires_at:?}"
    )))
}

pub(crate) fn new_id() -> String {
    Uuid::new_v4().simple().to_string()
}

pub(crate) fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

pub(crate) fn conflict(error: rusqlite::Error, message: String) -> StoreError {
    if let rusqlite::Error::SqliteFailure(inner, _) = &error {
        if inner.code == rusqlite::ErrorCode::ConstraintViolation {
            return StoreError::Conflict(message);
        }
    }
    StoreError::Sqlite(error)
}
