//! Organization clients and the principal lookup route.
use crate::chef_json::ChefJson;
use crate::helpers::{
    base_url, is_superuser, location_headers, organization, parse_public_key, require_permission,
};
use crate::{ApiError, ApiVersion, AppState, AuthContext};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use axum::{Extension, Json, Router};
use microwave_store::{ActorType, Admin, Client, Org, Principal, StoreError, Validator};
use serde_json::{json, Map, Value};

/// Build the router for the organization client and principal endpoints.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/organizations/{organization}/clients",
            get(list_clients).post(create_client),
        )
        .route(
            "/organizations/{organization}/clients/{client}",
            get(get_client).put(update_client).delete(delete_client),
        )
        .route(
            "/organizations/{organization}/principals/{name}",
            get(get_principal),
        )
}

async fn list_clients(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let org = organization(&auth)?;
    let container = client_container_authz(&state, org).await?;
    require_permission(&state, &auth, &container, microwave_store::Permission::Read).await?;
    let base = base_url(&headers, &state);
    let mut clients = Map::new();
    for client in state
        .store
        .list_clients(&org.id)
        .await
        .map_err(ApiError::from)?
    {
        clients.insert(
            client.name.clone(),
            json!(format!(
                "{base}/organizations/{}/clients/{}",
                org.name, client.name
            )),
        );
    }
    Ok(Json(Value::Object(clients)))
}

async fn create_client(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Extension(api_version): Extension<ApiVersion>,
    headers: HeaderMap,
    ChefJson(body): ChefJson<Value>,
) -> Result<(StatusCode, HeaderMap, Json<Value>), ApiError> {
    let org = organization(&auth)?;
    let name = client_name(&body)?;
    let validator = optional_bool(&body, "validator")?.unwrap_or(false);
    let admin = optional_bool(&body, "admin")?.unwrap_or(false);
    let create_key = optional_bool(&body, "create_key")?.unwrap_or(false);
    if api_version.0 >= 1 && body.get("private_key").is_some() {
        return Err(ApiError::bad_request("Field 'private_key' is invalid"));
    }
    let public_key = parse_public_key(&body)?;
    if create_key && public_key.is_some() {
        return Err(ApiError::bad_request(
            "public_key and create_key cannot both be specified",
        ));
    }

    let creator = if validator {
        Creator::Validator
    } else {
        Creator::Ordinary
    };
    authorize_create(&state, &auth, org, creator).await?;

    // A validator performs the create with system privilege upstream: the new
    // client itself, not the validator, is added to its ACL. Normal creators
    // are added explicitly.
    let creator = if is_validator_requestor(&state, &auth, org).await? {
        None
    } else {
        Some(auth.principal.authz_id.as_str())
    };
    // Key material is generated before the store call, because generation is
    // async and the store now provisions row, ACL, key and groups in one
    // transaction.
    let key_material = if let Some(public_key) = public_key {
        Some((public_key, None))
    } else if api_version.0 == 0 || create_key {
        let (private_key, public_key) = state
            .generate_keypair()
            .await
            .map_err(|_| ApiError::internal())?;
        Some((public_key, Some(private_key)))
    } else {
        None
    };

    let client = state
        .store
        .create_client_provisioned(
            &org.id,
            &name,
            Validator::from(validator),
            Admin::from(admin),
            creator,
            key_material
                .as_ref()
                .map(|(public_key, _)| public_key.as_str()),
        )
        .await
        .map_err(client_error)?;

    crate::search::index::index_client(&state, org, &client).await;

    let base = base_url(&headers, &state);
    let uri = format!("{base}/organizations/{}/clients/{}", org.name, name);
    let response = if api_version.0 == 0 {
        match key_material {
            Some((public_key, Some(private_key))) => json!({
                "uri": uri,
                "public_key": public_key,
                "private_key": private_key,
            }),
            Some((public_key, None)) => json!({
                "uri": uri,
                "public_key": public_key,
            }),
            None => json!({ "uri": uri }),
        }
    } else {
        match key_material {
            Some((public_key, private_key)) => {
                let mut chef_key = json!({
                    "uri": format!("{uri}/keys/default"),
                    "name": "default",
                    "public_key": public_key,
                    "expiration_date": "infinity",
                });
                if let Some(private_key) = private_key {
                    chef_key["private_key"] = json!(private_key);
                }
                json!({ "uri": uri, "chef_key": chef_key })
            }
            None => json!({ "uri": uri }),
        }
    };

    Ok((StatusCode::CREATED, location_headers(&uri)?, Json(response)))
}

async fn get_client(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Extension(api_version): Extension<ApiVersion>,
    Path((_organization, client_name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let org = organization(&auth)?;
    let client = find_client(&state, org, &client_name).await?;
    authorize_client(&state, &auth, &client, microwave_store::Permission::Read).await?;
    let base = base_url(&headers, &state);
    Ok(Json(
        client_json(
            &state,
            org,
            &client,
            &base,
            PublicKey::for_api_version(api_version.0),
        )
        .await?,
    ))
}

/// A normal client may manage itself, but may not promote itself to validator
/// or admin.
async fn authorize_self_update(
    state: &AppState,
    auth: &AuthContext,
    org: &Org,
    client: &Client,
    validator: Option<bool>,
    admin: Option<bool>,
) -> Result<(), ApiError> {
    if auth.principal.actor_type != ActorType::Client || auth.principal.name != client.name {
        return Ok(());
    }
    if validator == Some(true) && !client.validator {
        return Err(ApiError::forbidden());
    }
    // An existing admin re-sending `true` stays valid, so a read-modify-write
    // of its own document keeps working.
    if admin == Some(true) && !client_is_admin(state, org, client).await? {
        return Err(ApiError::forbidden());
    }
    Ok(())
}

async fn update_client(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Extension(api_version): Extension<ApiVersion>,
    Path((_organization, client_name)): Path<(String, String)>,
    headers: HeaderMap,
    ChefJson(body): ChefJson<Value>,
) -> Result<(StatusCode, HeaderMap, Json<Value>), ApiError> {
    let org = organization(&auth)?;
    let client = find_client(&state, org, &client_name).await?;
    authorize_client(&state, &auth, &client, microwave_store::Permission::Update).await?;

    let new_name = client_destination_name(&body, &client_name)?;
    let validator = optional_bool(&body, "validator")?;
    let admin = optional_bool(&body, "admin")?;
    if body.get("create_key").is_some() {
        return Err(ApiError::bad_request("Field 'create_key' is invalid"));
    }
    if api_version.0 >= 1 {
        // Key management moved to /keys in API v1 and is not accepted on the
        // client resource itself.
        if body.get("public_key").is_some() {
            return Err(ApiError::bad_request("Field 'public_key' is invalid"));
        }
        if body.get("private_key").is_some() {
            return Err(ApiError::bad_request("Field 'private_key' is invalid"));
        }
    }

    authorize_self_update(&state, &auth, org, &client, validator, admin).await?;

    let private_key_flag = match body.get("private_key") {
        None => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(ApiError::bad_request("Field 'private_key' is invalid")),
    };
    let public_key = parse_public_key(&body)?;
    if private_key_flag && public_key.is_some() {
        return Err(ApiError::bad_request(
            "public_key and private_key cannot both be specified",
        ));
    }
    if new_name != client_name {
        validate_client_name(&new_name)?;
    }

    let renamed = new_name != client_name;
    let client = if renamed || validator.is_some() || admin.is_some() {
        state
            .store
            .update_client(&org.id, &client_name, &new_name, validator, admin)
            .await
            .map_err(client_error)?
    } else {
        client
    };
    if let Some(admin) = admin {
        let admin = if admin { Admins::Joined } else { Admins::Left };
        set_admin_membership(&state, org, &client, admin).await?;
    }

    let mut private_key = None;
    if private_key_flag {
        let (generated_private, generated_public) = state
            .generate_keypair()
            .await
            .map_err(|_| ApiError::internal())?;
        state
            .store
            .update_or_create_default_key(&client.id, ActorType::Client, &generated_public)
            .await
            .map_err(ApiError::from)?;
        private_key = Some(generated_private);
    } else if let Some(public_key) = public_key {
        state
            .store
            .update_or_create_default_key(&client.id, ActorType::Client, &public_key)
            .await
            .map_err(ApiError::from)?;
    }

    // Every successful update changes a searchable field (name, validator flag,
    // or default key). Re-index the same document id so remote backends replace
    // the previous revision; no delete of the old id is needed because the
    // store id is stable across renames.
    crate::search::index::index_client(&state, org, &client).await;

    let base = base_url(&headers, &state);
    let mut response = client_json(
        &state,
        org,
        &client,
        &base,
        PublicKey::for_api_version(api_version.0),
    )
    .await?;
    response["private_key"] = match private_key {
        Some(private_key) => json!(private_key),
        None => json!(false),
    };
    let status = if renamed {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let response_headers = if renamed {
        let uri = format!("{base}/organizations/{}/clients/{}", org.name, client.name);
        location_headers(&uri)?
    } else {
        HeaderMap::new()
    };
    Ok((status, response_headers, Json(response)))
}

async fn delete_client(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Extension(api_version): Extension<ApiVersion>,
    Path((_organization, client_name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let org = organization(&auth)?;
    let client = find_client(&state, org, &client_name).await?;
    authorize_client(&state, &auth, &client, microwave_store::Permission::Delete).await?;
    let base = base_url(&headers, &state);
    let response = client_json(
        &state,
        org,
        &client,
        &base,
        PublicKey::for_api_version(api_version.0),
    )
    .await?;
    state
        .store
        .delete_client(&org.id, &client_name)
        .await
        .map_err(ApiError::from)?;
    crate::search::index::delete_document(&state, &org.id, &client.id).await;
    Ok(Json(response))
}

async fn get_principal(
    State(state): State<AppState>,
    Extension(api_version): Extension<ApiVersion>,
    Path((organization_name, name)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let org = state
        .store
        .find_org(&organization_name)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| {
            ApiError::not_found_object("org", format!("Cannot find org {organization_name}"))
        })?;
    let principals = state
        .store
        .find_principals(Some(&org.id), &name)
        .await
        .map_err(ApiError::from)?;
    if principals.is_empty() {
        return Err(ApiError::not_found_object(
            "principal",
            format!("Cannot find principal {name}"),
        ));
    }

    let mut values = Vec::with_capacity(principals.len());
    for principal in &principals {
        values.push(principal_json(&state, principal).await?);
    }

    if api_version.0 == 0 {
        Ok(Json(values.into_iter().next().unwrap_or(Value::Null)))
    } else {
        Ok(Json(json!({ "principals": values })))
    }
}

/// Who performs a client create.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Creator {
    /// A validator creates with system privilege upstream.
    Validator,
    /// An ordinary client or user is creating.
    Ordinary,
}

async fn authorize_create(
    state: &AppState,
    auth: &AuthContext,
    org: &Org,
    creating: Creator,
) -> Result<(), ApiError> {
    if is_superuser(auth) {
        return Ok(());
    }
    if auth.principal.actor_type == ActorType::Client {
        if creating == Creator::Validator {
            return Err(ApiError::forbidden());
        }
        if is_validator_requestor(state, auth, org).await? {
            return Ok(());
        }
    }
    let container = client_container_authz(state, org).await?;
    require_permission(state, auth, &container, microwave_store::Permission::Create).await
}

async fn authorize_client(
    state: &AppState,
    auth: &AuthContext,
    client: &Client,
    permission: microwave_store::Permission,
) -> Result<(), ApiError> {
    if is_superuser(auth) {
        return Ok(());
    }
    // Normal clients may always manage themselves; validators may not.
    if auth.principal.actor_type == ActorType::Client && auth.principal.name == client.name {
        if client.validator {
            return Err(ApiError::forbidden());
        }
        return Ok(());
    }
    require_permission(state, auth, &client.authz_id, permission).await
}

async fn is_validator_requestor(
    state: &AppState,
    auth: &AuthContext,
    org: &Org,
) -> Result<bool, ApiError> {
    if auth.principal.actor_type != ActorType::Client {
        return Ok(false);
    }
    Ok(state
        .store
        .find_client(&org.id, &auth.principal.name)
        .await
        .map_err(ApiError::from)?
        .is_some_and(|client| client.validator))
}

async fn client_container_authz(state: &AppState, org: &Org) -> Result<String, ApiError> {
    Ok(state
        .store
        .find_container(&org.id, "clients")
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("container clients"))?
        .authz_id)
}

async fn find_client(state: &AppState, org: &Org, name: &str) -> Result<Client, ApiError> {
    state
        .store
        .find_client(&org.id, name)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found(format!("client {name}")))
}

fn client_name(body: &Value) -> Result<String, ApiError> {
    let name = optional_name_field(body, "name")?;
    let clientname = optional_name_field(body, "clientname")?;
    if let (Some(name), Some(clientname)) = (name, clientname) {
        // Upstream `chef_client:destination_name/2` rejects a mismatch rather
        // than silently preferring `name`.
        if name != clientname {
            return Err(ApiError::bad_request("name and clientname must match"));
        }
    }
    let name = name.or(clientname).unwrap_or_default();
    if name.is_empty() {
        return Err(ApiError::bad_request("Field 'name' missing"));
    }
    validate_client_name(name)?;
    Ok(name.to_string())
}

fn optional_name_field<'a>(body: &'a Value, field: &str) -> Result<Option<&'a str>, ApiError> {
    match body.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.as_str())),
        Some(_) => Err(ApiError::bad_request(format!("Field '{field}' is invalid"))),
    }
}

fn client_destination_name(body: &Value, path_name: &str) -> Result<String, ApiError> {
    let name = match body.get("name") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.as_str()),
        Some(_) => return Err(ApiError::bad_request("Field 'name' is invalid")),
    };
    let clientname = match body.get("clientname") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.as_str()),
        Some(_) => return Err(ApiError::bad_request("Field 'clientname' is invalid")),
    };
    if let (Some(name), Some(clientname)) = (name, clientname) {
        if name != clientname {
            return Err(ApiError::bad_request("Field 'name' is invalid"));
        }
    }
    let name = name.or(clientname).unwrap_or(path_name);
    if name.is_empty() {
        return Err(ApiError::bad_request("Field 'name' is invalid"));
    }
    Ok(name.to_string())
}

fn validate_client_name(name: &str) -> Result<(), ApiError> {
    let valid = !name.is_empty()
        && name.chars().all(|character| {
            character.is_ascii_alphanumeric()
                || character == '_'
                || character == '-'
                || character == '.'
        });
    if valid {
        Ok(())
    } else {
        Err(ApiError::bad_request(format!(
            "Invalid client name '{name}' using regex: 'Malformed client name.  Must be A-Z, a-z, 0-9, _, -, or .'."
        )))
    }
}

fn optional_bool(body: &Value, field: &str) -> Result<Option<bool>, ApiError> {
    match body.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        // The clients resource accepts the string forms on every API version;
        // older tooling sends them.
        Some(Value::String(value)) if value.eq_ignore_ascii_case("true") => Ok(Some(true)),
        Some(Value::String(value)) if value.eq_ignore_ascii_case("false") => Ok(Some(false)),
        Some(_) => Err(ApiError::bad_request(format!("Field '{field}' is invalid"))),
    }
}

fn client_error(error: StoreError) -> ApiError {
    match error {
        StoreError::Conflict(_) => ApiError::conflict("Client already exists"),
        other => other.into(),
    }
}

/// A client is an admin exactly when it sits in the org's `admins` group: the
/// stored flag is only a mirror, so rows written before the flag was kept in
/// sync still answer the self-promotion check truthfully.
async fn client_is_admin(state: &AppState, org: &Org, client: &Client) -> Result<bool, ApiError> {
    let Some(group) = state
        .store
        .find_group(&org.id, "admins")
        .await
        .map_err(ApiError::from)?
    else {
        return Ok(client.admin);
    };
    let members = state
        .store
        .list_group_members(&org.id, &group.authz_id)
        .await
        .map_err(ApiError::from)?;
    Ok(members.clients.iter().any(|name| name == &client.name))
}

/// Adds or removes the client from the org's `admins` group to match `admin`.
/// Whether the client is being added to or removed from the `admins` group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Admins {
    /// The client becomes an admin.
    Joined,
    /// The client stops being an admin.
    Left,
}

async fn set_admin_membership(
    state: &AppState,
    org: &Org,
    client: &Client,
    admin: Admins,
) -> Result<(), ApiError> {
    let Some(group) = state
        .store
        .find_group(&org.id, "admins")
        .await
        .map_err(ApiError::from)?
    else {
        return Ok(());
    };
    let members = state
        .store
        .list_group_members(&org.id, &group.authz_id)
        .await
        .map_err(ApiError::from)?;
    if (members.clients.iter().any(|name| name == &client.name)) == (admin == Admins::Joined) {
        return Ok(());
    }
    if admin == Admins::Joined {
        state
            .store
            .add_group_member(&group.authz_id, &client.authz_id)
            .await
            .map_err(ApiError::from)
    } else {
        state
            .store
            .remove_group_member(&group.authz_id, &client.authz_id)
            .await
            .map_err(ApiError::from)
    }
}

/// Whether the rendered client document carries the `public_key` member.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PublicKey {
    /// Include `public_key`, as API v0 does.
    Included,
    /// Omit `public_key`, as API v1 and later do.
    Omitted,
}

impl PublicKey {
    /// Both Chef API v0 endpoints include `public_key`; v1 and later omit it.
    fn for_api_version(version: u8) -> Self {
        if version == 0 {
            Self::Included
        } else {
            Self::Omitted
        }
    }
}

async fn client_json(
    state: &AppState,
    org: &Org,
    client: &Client,
    _base: &str,
    public_key: PublicKey,
) -> Result<Value, ApiError> {
    let mut value = json!({
        "name": client.name,
        "clientname": client.name,
        "validator": client.validator,
        "orgname": org.name,
        "json_class": "Chef::ApiClient",
        "chef_type": "client",
    });
    if public_key == PublicKey::Included {
        let keys = state
            .store
            .find_actor_keys(&client.id, ActorType::Client)
            .await
            .map_err(ApiError::from)?;
        let public_key = keys
            .iter()
            .find(|key| key.key_name == "default")
            .or_else(|| keys.first())
            .map(|key| key.public_key.as_str());
        if let Some(public_key) = public_key {
            value["public_key"] = json!(public_key);
        }
    }
    Ok(value)
}

async fn principal_json(state: &AppState, principal: &Principal) -> Result<Value, ApiError> {
    let keys = state
        .store
        .find_principal_keys(principal)
        .await
        .map_err(ApiError::from)?;
    let public_key = keys
        .iter()
        .find(|key| key.key_name == "default")
        .or_else(|| keys.first())
        .map(|key| key.public_key.as_str());
    let org_member = match principal.actor_type {
        ActorType::Client => true,
        ActorType::User => match principal.org_id.as_deref() {
            Some(org_id) => state
                .store
                .is_user_in_org(org_id, &principal.actor_id)
                .await
                .map_err(ApiError::from)?,
            None => false,
        },
    };
    let mut value = json!({
        "name": principal.name,
        "type": match principal.actor_type {
            ActorType::User => "user",
            ActorType::Client => "client",
        },
        "authz_id": principal.authz_id,
        "org_member": org_member
    });
    if let Some(public_key) = public_key {
        value["public_key"] = json!(public_key);
    }
    Ok(value)
}
