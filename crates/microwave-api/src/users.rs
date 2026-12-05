//! Users, their keys and the unauthenticated authentication and recovery
//! routes.
use crate::chef_json::ChefJson;
use crate::helpers::{
    base_url, is_configured_superuser, location_headers, require_global_container_permission,
    require_permission, require_superuser,
};
use crate::{ApiError, ApiVersion, AppState, AuthContext};
use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use microwave_crypto::{
    hash_password, needs_upgrade, parse_public_key_pem, verify_password, PasswordHash,
};
use microwave_store::{ActorType, Permission, User, UserPatch, UserProfile};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

const AUTHENTICATION_FAILED: &str = "Failed to authenticate: Username and password incorrect";

/// Build the router for the user, authentication and recovery endpoints.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/users", get(list_users).post(create_user))
        .route(
            "/users/{username}",
            get(get_user).put(update_user).delete(delete_user),
        )
        .route("/authenticate_user", post(authenticate_user))
        .route("/system_recovery", post(system_recovery))
}

async fn list_users(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_global_container_permission(&state, &auth, "users", Permission::Read).await?;
    let base = base_url(&headers, &state);

    if params.get("verbose").map(String::as_str) == Some("true") {
        let mut users = Map::new();
        for user in state.store.list_users().await.map_err(ApiError::from)? {
            users.insert(
                user.username.clone(),
                json!({
                    "email": user.email,
                    "first_name": user.first_name.unwrap_or_default(),
                    "last_name": user.last_name.unwrap_or_default(),
                    "display_name": user.display_name.unwrap_or_default(),
                }),
            );
        }
        return Ok(Json(Value::Object(users)));
    }

    let email = params
        .get("email")
        .map(String::as_str)
        .filter(|value| !value.is_empty());
    let external_uid = params
        .get("external_authentication_uid")
        .map(String::as_str)
        .filter(|value| !value.is_empty());
    let users = state
        .store
        .list_users_filtered(email, external_uid)
        .await
        .map_err(ApiError::from)?;
    let mut body = Map::new();
    for user in users {
        body.insert(
            user.username.clone(),
            json!(format!("{base}/users/{}", user.username)),
        );
    }
    Ok(Json(Value::Object(body)))
}

async fn create_user(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Extension(ApiVersion(api_version)): Extension<ApiVersion>,
    headers: HeaderMap,
    ChefJson(body): ChefJson<Value>,
) -> Result<(StatusCode, HeaderMap, Json<Value>), ApiError> {
    require_global_container_permission(&state, &auth, "users", Permission::Create).await?;
    let body = body
        .as_object()
        .ok_or_else(|| ApiError::bad_request("request body must be a JSON object"))?;

    // Server-admin membership is managed through the CLI/import path, never
    // by an API caller; upstream has no `admin` field on user creation.
    if body.contains_key("admin") {
        require_superuser(&auth)?;
    }
    let username = username_from_body(body)?;
    validate_username(&username)?;
    let display_name = required_string(body, "display_name")?.to_string();
    let first_name = optional_string(body, "first_name")?;
    let middle_name = optional_string(body, "middle_name")?;
    let last_name = optional_string(body, "last_name")?;
    let external_authentication_uid =
        optional_string(body, "external_authentication_uid")?.filter(|value| !value.is_empty());
    let external_auth = external_authentication_uid.is_some();

    let email = match optional_string(body, "email")? {
        Some(email) if !email.is_empty() => {
            validate_email(&email)?;
            Some(email.to_lowercase())
        }
        _ if external_auth => None,
        _ => return Err(ApiError::bad_request("email is required")),
    };

    let password_hash = match optional_string(body, "password")? {
        Some(password) => hash_password(&password)
            .map_err(|_| ApiError::bad_request("Password must have at least 6 characters"))?,
        None if external_auth => PasswordHash {
            hash: String::new(),
            salt: String::new(),
            hash_type: "bcrypt".into(),
        },
        None => return Err(ApiError::bad_request("password is required")),
    };
    let admin = optional_bool(body, "admin")?.unwrap_or(false);

    let key = prepare_create_key(body, api_version)?;
    let recovery = optional_bool(body, "recovery_authentication_enabled")?.unwrap_or(false);

    // Key material is generated before the store call; generation is async and
    // the account, ACL, flag and key must be written in one transaction.
    let (public_key, private_key) = match key {
        CreateKey::None => (None, None),
        CreateKey::Supplied(public_key) => (Some(public_key), None),
        CreateKey::Generated => {
            let (private_key, public_key) = state
                .generate_keypair()
                .await
                .map_err(|_| ApiError::internal())?;
            (Some(public_key), Some(private_key))
        }
    };

    let profile = UserProfile {
        external_authentication_uid,
        display_name: Some(display_name),
        first_name,
        middle_name,
        last_name,
    };
    state
        .store
        .create_user_provisioned(&microwave_store::NewUserProvision {
            username: &username,
            email: email.as_deref(),
            hash_type: &password_hash.hash_type,
            password_hash: &password_hash.hash,
            password_salt: &password_hash.salt,
            admin,
            profile: &profile,
            creator_authz_id: Some(&auth.principal.authz_id),
            public_key: public_key.as_deref(),
            recovery_authentication_enabled: recovery,
        })
        .await
        .map_err(ApiError::from)?;

    let base = base_url(&headers, &state);
    let uri = format!("{base}/users/{username}");
    let mut response = json!({ "uri": uri });

    if api_version == 0 {
        if let Some(private_key) = private_key {
            response["private_key"] = json!(private_key);
        }
    } else if let Some(public_key) = public_key {
        let mut chef_key = json!({
            "uri": format!("{base}/users/{username}/keys/default"),
            "name": "default",
            "public_key": public_key,
            "expiration_date": "infinity"
        });
        if let Some(private_key) = private_key {
            chef_key["private_key"] = json!(private_key);
        }
        response["chef_key"] = chef_key;
    }

    Ok((StatusCode::CREATED, location_headers(&uri)?, Json(response)))
}

async fn get_user(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Extension(ApiVersion(api_version)): Extension<ApiVersion>,
    Path(username): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let user = state
        .store
        .find_user(&username)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found(format!("user {username}")))?;

    if is_configured_superuser(&state, &user.username) {
        require_superuser(&auth)?;
    } else {
        require_permission(&state, &auth, &user.authz_id, Permission::Read).await?;
    }
    Ok(Json(user_json(&state, &user, api_version).await?))
}

/// Validate an update body and build the store patch plus the requested key
/// change.
fn update_patch(
    body: &serde_json::Map<String, Value>,
    current: &User,
    api_version: u8,
) -> Result<(UserPatch, UpdateKey), ApiError> {
    let new_username = username_from_body(body)?;
    validate_username(&new_username)?;
    let display_name = required_string(body, "display_name")?.to_string();
    // The store patch uses the same three states, so the mapping is local.
    let into_patch = |field: PatchField| match field {
        PatchField::Absent => None,
        PatchField::Clear => Some(None),
        PatchField::Value(value) => Some(Some(value)),
    };
    let first_name = into_patch(optional_patch_string(body, "first_name")?);
    let middle_name = into_patch(optional_patch_string(body, "middle_name")?);
    let last_name = into_patch(optional_patch_string(body, "last_name")?);

    let external_authentication_uid = match body.get("external_authentication_uid") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(value)) => Some(Some(value.clone()).filter(|value| !value.is_empty())),
        Some(_) => {
            return Err(ApiError::bad_request(
                "external_authentication_uid must be a string",
            ))
        }
    };
    // A cleared UID must not fall back to the stored one: that would keep
    // `external_auth` true and later accept a user with neither UID nor email.
    let external_auth = match &external_authentication_uid {
        Some(value) => value.is_some(),
        None => current.external_authentication_uid.is_some(),
    };

    let email = match optional_string(body, "email")? {
        Some(email) if !email.is_empty() => {
            validate_email(&email)?;
            Some(email.to_lowercase())
        }
        _ if external_auth => None,
        Some(_) => return Err(ApiError::bad_request("email must be valid")),
        None => return Err(ApiError::bad_request("email is required")),
    };

    let password = match optional_string(body, "password")? {
        Some(password) => {
            let hash = hash_password(&password)
                .map_err(|_| ApiError::bad_request("Password must have at least 6 characters"))?;
            Some((hash.hash, hash.salt, hash.hash_type))
        }
        None => None,
    };

    let key = prepare_update_key(body, api_version)?;
    let patch = UserPatch {
        new_username: Some(new_username),
        email,
        password,
        admin: optional_bool(body, "admin")?,
        recovery_authentication_enabled: optional_bool(body, "recovery_authentication_enabled")?,
        external_authentication_uid,
        display_name: Some(Some(display_name)),
        first_name,
        middle_name,
        last_name,
    };
    Ok((patch, key))
}

async fn update_user(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Extension(ApiVersion(api_version)): Extension<ApiVersion>,
    Path(username): Path<String>,
    headers: HeaderMap,
    ChefJson(body): ChefJson<Value>,
) -> Result<(StatusCode, HeaderMap, Json<Value>), ApiError> {
    let current = state
        .store
        .find_user(&username)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found(format!("user {username}")))?;

    let body = body
        .as_object()
        .ok_or_else(|| ApiError::bad_request("request body must be a JSON object"))?;
    // Upstream only allows the superuser to touch these fields; everything
    // else is an ordinary update on the target user's ACL.
    let sensitive = body.contains_key("admin")
        || body.contains_key("external_authentication_uid")
        || body.contains_key("recovery_authentication_enabled");
    if sensitive || is_configured_superuser(&state, &current.username) {
        require_superuser(&auth)?;
    } else {
        require_permission(&state, &auth, &current.authz_id, Permission::Update).await?;
    }
    let (patch, key) = update_patch(body, &current, api_version)?;
    let user = state
        .store
        .update_user_patch(&username, &patch)
        .await
        .map_err(ApiError::from)?;

    let mut private_key = None;
    match key {
        UpdateKey::None => {}
        UpdateKey::Supplied(public_key) => {
            state
                .store
                .update_or_create_default_key(&user.id, ActorType::User, &public_key)
                .await
                .map_err(ApiError::from)?;
        }
        UpdateKey::Generated => {
            let (generated_private, public_key) = state
                .generate_keypair()
                .await
                .map_err(|_| ApiError::internal())?;
            state
                .store
                .update_or_create_default_key(&user.id, ActorType::User, &public_key)
                .await
                .map_err(ApiError::from)?;
            private_key = Some(generated_private);
        }
    }

    let base = base_url(&headers, &state);
    let uri = format!("{base}/users/{}", user.username);
    let mut response = json!({ "uri": uri });
    if let Some(private_key) = private_key {
        response["private_key"] = json!(private_key);
    }

    let mut response_headers = HeaderMap::new();
    let renamed = user.username != username;
    if renamed {
        response_headers = location_headers(&uri)?;
    }
    let status = if renamed {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, response_headers, Json(response)))
}

async fn delete_user(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path(username): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let user = state
        .store
        .find_user(&username)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found(format!("user {username}")))?;
    if is_configured_superuser(&state, &user.username) {
        require_superuser(&auth)?;
    } else {
        require_permission(&state, &auth, &user.authz_id, Permission::Delete).await?;
    }
    state
        .store
        .delete_user(&username)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(json!({})))
}

/// Key work that needs to happen before or after the user row is written.
enum CreateKey {
    None,
    Supplied(String),
    Generated,
}

enum UpdateKey {
    None,
    Supplied(String),
    Generated,
}

fn prepare_create_key(
    body: &serde_json::Map<String, Value>,
    api_version: u8,
) -> Result<CreateKey, ApiError> {
    let private_key = optional_bool(body, "private_key")?;
    let create_key = optional_bool(body, "create_key")?;
    let public_key = optional_public_key(body)?;

    if api_version > 0 {
        if body.contains_key("private_key") {
            return Err(ApiError::bad_request(
                "private_key is not supported in this API version",
            ));
        }
        if create_key == Some(true) && public_key.is_some() {
            return Err(ApiError::bad_request(
                "public_key and create_key cannot both be specified",
            ));
        }
        return Ok(if create_key == Some(true) {
            CreateKey::Generated
        } else if let Some(public_key) = public_key {
            CreateKey::Supplied(public_key)
        } else {
            CreateKey::None
        });
    }

    // API v0 always provisions a default key. An explicit private_key request
    // discards any public key/certificate in the payload.
    if private_key == Some(true) {
        return Ok(CreateKey::Generated);
    }
    Ok(match public_key {
        Some(public_key) => CreateKey::Supplied(public_key),
        None => CreateKey::Generated,
    })
}

fn prepare_update_key(
    body: &serde_json::Map<String, Value>,
    api_version: u8,
) -> Result<UpdateKey, ApiError> {
    if api_version > 0 {
        for field in ["create_key", "public_key", "private_key"] {
            if body.contains_key(field) {
                return Err(ApiError::bad_request(format!(
                    "{field} is not supported in this API version"
                )));
            }
        }
        return Ok(UpdateKey::None);
    }

    let private_key = optional_bool(body, "private_key")?;
    let create_key = optional_bool(body, "create_key")?;
    if private_key == Some(true) || create_key == Some(true) {
        return Ok(UpdateKey::Generated);
    }
    Ok(match optional_public_key(body)? {
        Some(public_key) => UpdateKey::Supplied(public_key),
        None => UpdateKey::None,
    })
}

fn username_from_body(body: &serde_json::Map<String, Value>) -> Result<String, ApiError> {
    let username = body
        .get("name")
        .and_then(Value::as_str)
        .or_else(|| body.get("username").and_then(Value::as_str))
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::bad_request("username is required"))?;
    Ok(username.to_string())
}

fn validate_username(username: &str) -> Result<(), ApiError> {
    let valid = !username.is_empty()
        && username.chars().all(|character| {
            character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || "._-".contains(character)
        });
    if valid {
        Ok(())
    } else {
        Err(ApiError::bad_request(
            "Malformed user name. Must only contain a-z, 0-9, _, or -",
        ))
    }
}

fn validate_email(email: &str) -> Result<(), ApiError> {
    if email.chars().any(char::is_whitespace) || email.len() > 254 {
        return Err(ApiError::bad_request("email must be valid"));
    }
    let mut parts = email.split('@');
    let (Some(local), Some(domain), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(ApiError::bad_request("email must be valid"));
    };
    if local.is_empty() || local.len() > 64 || domain.is_empty() {
        return Err(ApiError::bad_request("email must be valid"));
    }
    let local_valid = local.chars().all(|character| {
        character.is_ascii_alphanumeric() || "!#$%&'*+/=?^_`{|}~.-".contains(character)
    });
    if !local_valid || local.starts_with('.') || local.ends_with('.') || local.contains("..") {
        return Err(ApiError::bad_request("email must be valid"));
    }
    let domain_valid = domain.contains('.')
        && domain.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || character == '-')
        });
    if domain_valid {
        Ok(())
    } else {
        Err(ApiError::bad_request("email must be valid"))
    }
}

fn required_string<'a>(
    body: &'a serde_json::Map<String, Value>,
    field: &str,
) -> Result<&'a str, ApiError> {
    match body.get(field) {
        Some(Value::String(value)) => Ok(value),
        Some(_) => Err(ApiError::bad_request(format!("{field} must be a string"))),
        None => Err(ApiError::bad_request(format!("{field} is required"))),
    }
}

fn optional_string(
    body: &serde_json::Map<String, Value>,
    field: &str,
) -> Result<Option<String>, ApiError> {
    match body.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(ApiError::bad_request(format!("{field} must be a string"))),
    }
}

/// A PATCH field that distinguishes absent, an explicit JSON null and a value.
/// Absent fields are left alone; null clears the stored value.
enum PatchField {
    /// The field was not sent; the stored value stays.
    Absent,
    /// The field was sent as `null`; the stored value is cleared.
    Clear,
    /// The field was sent with a value.
    Value(String),
}

fn optional_patch_string(
    body: &serde_json::Map<String, Value>,
    field: &str,
) -> Result<PatchField, ApiError> {
    match body.get(field) {
        None => Ok(PatchField::Absent),
        Some(Value::Null) => Ok(PatchField::Clear),
        Some(Value::String(value)) => Ok(PatchField::Value(value.clone())),
        Some(_) => Err(ApiError::bad_request(format!("{field} must be a string"))),
    }
}

fn optional_bool(
    body: &serde_json::Map<String, Value>,
    field: &str,
) -> Result<Option<bool>, ApiError> {
    match body.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(ApiError::bad_request(format!("{field} must be a boolean"))),
    }
}

fn optional_public_key(body: &serde_json::Map<String, Value>) -> Result<Option<String>, ApiError> {
    match body.get("public_key") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return Err(ApiError::bad_request(
                    "public_key must be a non-empty string",
                ));
            }
            parse_public_key_pem(trimmed)
                .map_err(|_| ApiError::bad_request("Public Key must be a valid key."))?;
            // Preserve the caller's exact PEM text (including the trailing
            // newline); pedant compares it byte-for-byte on a later GET.
            Ok(Some(value.clone()))
        }
        Some(_) => Err(ApiError::bad_request(
            "public_key must be a non-empty string",
        )),
    }
}

pub(crate) async fn user_json(
    state: &AppState,
    user: &User,
    api_version: u8,
) -> Result<Value, ApiError> {
    let mut value = json!({
        "username": user.username,
        "email": user.email.clone().unwrap_or_default(),
    });
    if let Some(display_name) = &user.display_name {
        value["display_name"] = json!(display_name);
    }
    if let Some(first_name) = &user.first_name {
        value["first_name"] = json!(first_name);
    }
    if let Some(middle_name) = &user.middle_name {
        value["middle_name"] = json!(middle_name);
    }
    if let Some(last_name) = &user.last_name {
        value["last_name"] = json!(last_name);
    }
    if let Some(external_uid) = &user.external_authentication_uid {
        value["external_authentication_uid"] = json!(external_uid);
    }
    if user.recovery_authentication_enabled {
        value["recovery_authentication_enabled"] = json!(true);
    }

    if api_version == 0 {
        let keys = state
            .store
            .find_actor_keys(&user.id, ActorType::User)
            .await
            .map_err(ApiError::from)?;
        if let Some(public_key) = keys
            .iter()
            .find(|key| key.key_name == "default")
            .or_else(|| keys.first())
            .map(|key| key.public_key.as_str())
        {
            value["public_key"] = json!(public_key);
        }
    }
    Ok(value)
}

/// Verify a user's local password and return the upstream `linked` payload.
///
/// This mirrors `oc_chef_wm_authenticate_user`: only the platform superuser
/// may call it, the superuser account itself cannot be the target, and legacy
/// password hashes are re-hashed with bcrypt after a successful login.
async fn authenticate_user(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let (username, password) = parse_authentication_body(&body)?;
    authorize_superuser_target(&state, &auth, &username)?;

    let user = state
        .store
        .find_user(&username)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::unauthorized_with(AUTHENTICATION_FAILED))?;
    let stored = PasswordHash {
        hash: user.password_hash.clone(),
        salt: user.password_salt.clone(),
        hash_type: user.hash_type.clone(),
    };
    if !verify_password(&password, &stored) {
        return Err(ApiError::unauthorized_with(AUTHENTICATION_FAILED));
    }
    if needs_upgrade(&stored) {
        let upgraded =
            hash_password(&password).map_err(|_| ApiError::bad_request("password is invalid"))?;
        // Compare-and-swap: a password change that landed between verification
        // and here must win over a rehash of the password we just verified.
        state
            .store
            .update_user_password_if_unchanged(
                &username,
                &stored.hash,
                (&upgraded.hash, &upgraded.salt, &upgraded.hash_type),
            )
            .await
            .map_err(ApiError::from)?;
    }

    Ok(Json(json!({
        "status": "linked",
        "user": authentication_user_json(&user)
    })))
}

/// Verify a user's password for system recovery and return the recovery body.
///
/// Mirrors `oc_chef_wm_system_recovery`: superuser only, disabled users and
/// unknown users both return 403, and `public_key` is never exposed.
async fn system_recovery(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let (username, password) = parse_recovery_body(&body)?;
    authorize_superuser_target(&state, &auth, &username)?;

    let user = match state
        .store
        .find_user(&username)
        .await
        .map_err(ApiError::from)?
    {
        Some(user) if user.recovery_authentication_enabled => user,
        _ => {
            return Err(ApiError::forbidden_with(
                "System recovery disabled for this user",
            ))
        }
    };
    let stored = PasswordHash {
        hash: user.password_hash.clone(),
        salt: user.password_salt.clone(),
        hash_type: user.hash_type.clone(),
    };
    if !verify_password(&password, &stored) {
        return Err(ApiError::unauthorized_with(AUTHENTICATION_FAILED));
    }

    Ok(Json(json!({
        "username": user.username,
        "email": user.email.clone().unwrap_or_default(),
        "first_name": user.first_name.clone().unwrap_or_else(|| user.username.clone()),
        "last_name": user.last_name.clone().unwrap_or_else(|| user.username.clone()),
        "display_name": user.display_name.clone().unwrap_or_else(|| user.username.clone()),
        "recovery_authentication_enabled": true
    })))
}

/// Validate the credential body before request authentication runs.
///
/// Upstream validates the request body ahead of authorization for these two
/// endpoints, so a malformed signup body returns 400 even when the requestor's
/// credentials are invalid.
pub(crate) fn validate_credentials_request(path: &str, body: &[u8]) -> Result<(), ApiError> {
    match path {
        "/authenticate_user" => parse_authentication_body(body).map(|_| ()),
        "/system_recovery" => parse_recovery_body(body).map(|_| ()),
        _ => Ok(()),
    }
}

fn parse_authentication_body(body: &[u8]) -> Result<(String, String), ApiError> {
    let invalid = || ApiError::bad_request("invalid user authentication request");
    if body.is_empty() {
        return Err(invalid());
    }
    let value: Value = serde_json::from_slice(body).map_err(|_| invalid())?;
    let username = value
        .get("username")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(invalid)?;
    let password = value
        .get("password")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(invalid)?;
    Ok((username.to_string(), password.to_string()))
}

fn parse_recovery_body(body: &[u8]) -> Result<(String, String), ApiError> {
    let invalid = || ApiError::bad_request("Invalid system recovery request");
    if body.is_empty() {
        return Err(invalid());
    }
    let value: Value = serde_json::from_slice(body).map_err(|_| invalid())?;
    let username = match value.get("username") {
        None | Some(Value::Null) => return Err(ApiError::bad_request("Field 'username' missing")),
        Some(Value::String(value)) if !value.is_empty() => value.clone(),
        Some(_) => return Err(ApiError::bad_request("Field 'username' invalid")),
    };
    let password = match value.get("password") {
        None | Some(Value::Null) => return Err(ApiError::bad_request("Field 'password' missing")),
        Some(Value::String(value)) if !value.is_empty() => value.clone(),
        Some(_) => return Err(ApiError::bad_request("Field 'password' invalid")),
    };
    Ok((username, password))
}

fn authorize_superuser_target(
    state: &AppState,
    auth: &AuthContext,
    target_username: &str,
) -> Result<(), ApiError> {
    if is_configured_superuser(state, target_username) {
        return Err(ApiError::forbidden());
    }
    if !auth.is_superuser {
        return Err(ApiError::forbidden_with("missing create permission"));
    }
    Ok(())
}

fn authentication_user_json(user: &User) -> Value {
    json!({
        "username": user.username,
        "email": user.email.clone().unwrap_or_default(),
        "first_name": user.first_name.clone().unwrap_or_else(|| user.username.clone()),
        "last_name": user.last_name.clone().unwrap_or_else(|| user.username.clone()),
        "display_name": user.display_name.clone().unwrap_or_else(|| user.username.clone())
    })
}
