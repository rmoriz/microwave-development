//! Organization data bags and their items.
use crate::chef_json::ChefJson;
use crate::helpers::{
    base_url, container_authz, location_headers, organization, require_permission,
};
use crate::{ApiError, AppState, AuthContext};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use axum::{Extension, Json, Router};
use microwave_store::Permission;
use serde_json::{json, Map, Value};

/// Build the router for the organization data bag endpoints.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/organizations/{organization}/data",
            get(list_data_bags).post(create_data_bag),
        )
        .route(
            "/organizations/{organization}/data/{bag}",
            get(get_data_bag)
                .post(create_data_bag_item)
                .delete(delete_data_bag),
        )
        .route(
            "/organizations/{organization}/data/{bag}/{item}",
            get(get_data_bag_item)
                .put(update_data_bag_item)
                .delete(delete_data_bag_item),
        )
}

fn valid_name_token(value: &str) -> bool {
    !value.is_empty()
        && value.chars().all(|character| {
            character.is_alphanumeric() || matches!(character, '_' | '-' | ':' | '.')
        })
}

fn data_bag_not_found(bag: &str) -> ApiError {
    ApiError::not_found(format!("Cannot load data bag {bag}"))
}

fn item_not_found(bag: &str, item: &str) -> ApiError {
    ApiError::not_found(format!(
        "Cannot load data bag item {item} for data bag {bag}"
    ))
}

fn item_not_found_from_delete(bag: &str, item: &str) -> ApiError {
    ApiError::not_found(format!("Cannot load data bag {bag} item {item}"))
}

/// Erchef stores the bare item, never the `Chef::DataBagItem` wrapper that
/// DELETE returns and clients may post back. A body is a wrapper when it
/// carries `raw_data` and the `json_class` marker, exactly like upstream's
/// `chef_data_bag_item:unwrap_item/1`; everything else is plain item content.
fn unwrap_item(mut body: Value) -> Value {
    let is_wrapped = body.get("raw_data").is_some()
        && body.get("json_class").and_then(Value::as_str) == Some("Chef::DataBagItem");
    if !is_wrapped {
        return body;
    }
    match body.as_object_mut().and_then(|map| map.remove("raw_data")) {
        Some(raw_data) => raw_data,
        None => body,
    }
}

/// Erchef force-adds `chef_type` and `data_bag` to POST/PUT responses while
/// storing the unwrapped item.
fn item_response(bag: &str, item: &Value) -> Value {
    let mut map = item.as_object().cloned().unwrap_or_default();
    map.insert("chef_type".into(), json!("data_bag_item"));
    map.insert("data_bag".into(), json!(bag));
    Value::Object(map)
}

async fn list_data_bags(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let org = organization(&auth)?;
    let container = container_authz(&state, org, "data").await?;
    require_permission(&state, &auth, &container, Permission::Read).await?;

    let base = base_url(&headers, &state);
    let mut bags = Map::new();
    for bag in state
        .store
        .list_data_bag_names(&org.id)
        .await
        .map_err(ApiError::from)?
    {
        bags.insert(
            bag.clone(),
            json!(format!("{base}/organizations/{}/data/{}", org.name, bag)),
        );
    }
    Ok(Json(Value::Object(bags)))
}

async fn create_data_bag(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    headers: HeaderMap,
    ChefJson(body): ChefJson<Value>,
) -> Result<(StatusCode, HeaderMap, Json<Value>), ApiError> {
    let org = organization(&auth)?;
    let container = container_authz(&state, org, "data").await?;
    require_permission(&state, &auth, &container, Permission::Create).await?;

    let name = match body.get("name") {
        None => return Err(ApiError::bad_request("Field 'name' missing")),
        Some(Value::String(name)) if valid_name_token(name) => name.clone(),
        Some(_) => return Err(ApiError::bad_request("Field 'name' invalid")),
    };
    state
        .store
        .create_data_bag(&org.id, &name, &auth.principal.authz_id)
        .await
        .map_err(ApiError::from)?;

    let base = base_url(&headers, &state);
    let uri = format!("{base}/organizations/{}/data/{name}", org.name);
    Ok((
        StatusCode::CREATED,
        location_headers(&uri)?,
        Json(json!({ "uri": uri })),
    ))
}

async fn get_data_bag(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path((_organization, bag_name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let org = organization(&auth)?;
    let bag = state
        .store
        .find_data_bag(&org.id, &bag_name)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| data_bag_not_found(&bag_name))?;
    require_permission(&state, &auth, &bag.authz_id, Permission::Read).await?;

    let base = base_url(&headers, &state);
    let mut items = Map::new();
    for item in state
        .store
        .list_data_bag_items(&org.id, &bag_name)
        .await
        .map_err(ApiError::from)?
    {
        items.insert(
            item.item_name.clone(),
            json!(format!(
                "{base}/organizations/{}/data/{}/{}",
                org.name, bag_name, item.item_name
            )),
        );
    }
    Ok(Json(Value::Object(items)))
}

async fn delete_data_bag(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path((_organization, bag_name)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let org = organization(&auth)?;
    let bag = state
        .store
        .find_data_bag(&org.id, &bag_name)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| data_bag_not_found(&bag_name))?;
    require_permission(&state, &auth, &bag.authz_id, Permission::Delete).await?;
    // The store returns the ids it cascaded away, so an item created between a
    // pre-read and the delete cannot be left behind in the search index.
    let removed = state
        .store
        .delete_data_bag(&org.id, &bag_name)
        .await
        .map_err(ApiError::from)?;
    for item_id in removed {
        crate::search::index::delete_document(&state, &org.id, &item_id).await;
    }
    Ok(Json(json!({
        "name": bag_name,
        "json_class": "Chef::DataBag",
        "chef_type": "data_bag"
    })))
}

async fn create_data_bag_item(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path((_organization, bag_name)): Path<(String, String)>,
    headers: HeaderMap,
    ChefJson(body): ChefJson<Value>,
) -> Result<(StatusCode, HeaderMap, Json<Value>), ApiError> {
    let org = organization(&auth)?;
    let body = unwrap_item(body);
    let bag = state
        .store
        .find_data_bag(&org.id, &bag_name).await
        .map_err(ApiError::from)?
        .ok_or_else(|| {
            ApiError::not_found(format!(
                "No data bag '{bag_name}' could be found. Please create this data bag before adding items to it."
            ))
        })?;
    require_permission(&state, &auth, &bag.authz_id, Permission::Create).await?;

    let item_name = match body.get("id") {
        None => return Err(ApiError::bad_request("Field 'id' missing")),
        Some(Value::String(id)) if valid_name_token(id) => id.clone(),
        Some(_) => return Err(ApiError::bad_request("Field 'id' invalid")),
    };
    if state
        .store
        .find_data_bag_item(&org.id, &bag_name, &item_name)
        .await
        .map_err(ApiError::from)?
        .is_some()
    {
        return Err(ApiError::conflict(format!(
            "Data Bag Item '{item_name}' already exists in Data Bag '{bag_name}'."
        )));
    }

    let item = state
        .store
        .create_data_bag_item(
            &org.id,
            &bag_name,
            &item_name,
            &serde_json::to_string(&body).map_err(|_| ApiError::internal())?,
        )
        .await
        .map_err(ApiError::from)?;
    crate::search::index::index_data_bag_item(&state, org, &item).await;

    let base = base_url(&headers, &state);
    let uri = format!(
        "{base}/organizations/{}/data/{bag_name}/{item_name}",
        org.name
    );
    Ok((
        StatusCode::CREATED,
        location_headers(&uri)?,
        Json(item_response(&bag_name, &body)),
    ))
}

async fn get_data_bag_item(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path((_organization, bag_name, item_name)): Path<(String, String, String)>,
) -> Result<Json<Value>, ApiError> {
    let org = organization(&auth)?;
    let bag = state
        .store
        .find_data_bag(&org.id, &bag_name)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| item_not_found(&bag_name, &item_name))?;
    require_permission(&state, &auth, &bag.authz_id, Permission::Read).await?;

    let item = state
        .store
        .find_data_bag_item(&org.id, &bag_name, &item_name)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| item_not_found(&bag_name, &item_name))?;
    let value = serde_json::from_str(&item.serialized_object).map_err(|_| ApiError::internal())?;
    Ok(Json(value))
}

async fn update_data_bag_item(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path((_organization, bag_name, item_name)): Path<(String, String, String)>,
    ChefJson(body): ChefJson<Value>,
) -> Result<Json<Value>, ApiError> {
    let org = organization(&auth)?;
    let bag = state
        .store
        .find_data_bag(&org.id, &bag_name)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| item_not_found(&bag_name, &item_name))?;

    // Authorize before looking the item up: otherwise a caller without update
    // rights can tell an existing item (403) from a missing one (404).
    require_permission(&state, &auth, &bag.authz_id, Permission::Update).await?;
    if state
        .store
        .find_data_bag_item(&org.id, &bag_name, &item_name)
        .await
        .map_err(ApiError::from)?
        .is_none()
    {
        return Err(item_not_found(&bag_name, &item_name));
    }

    let mut body = match unwrap_item(body) {
        Value::Object(map) => Value::Object(map),
        _ => {
            return Err(ApiError::bad_request(
                "Incorrect JSON type for request body",
            ))
        }
    };
    match body.get("id") {
        None => body["id"] = json!(item_name),
        Some(Value::String(id)) if id == &item_name => {}
        Some(_) => {
            return Err(ApiError::bad_request("DataBagItem name mismatch."));
        }
    }
    let id = body
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if !valid_name_token(&id) {
        return Err(ApiError::bad_request("Field 'id' invalid"));
    }

    let serialized = serde_json::to_string(&body).map_err(|_| ApiError::internal())?;
    let item = state
        .store
        .update_data_bag_item(&org.id, &bag_name, &item_name, &serialized)
        .await
        .map_err(ApiError::from)?;
    crate::search::index::index_data_bag_item(&state, org, &item).await;
    Ok(Json(item_response(&bag_name, &body)))
}

async fn delete_data_bag_item(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthContext>,
    Path((_organization, bag_name, item_name)): Path<(String, String, String)>,
) -> Result<Json<Value>, ApiError> {
    let org = organization(&auth)?;
    let bag = state
        .store
        .find_data_bag(&org.id, &bag_name)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| item_not_found_from_delete(&bag_name, &item_name))?;
    require_permission(&state, &auth, &bag.authz_id, Permission::Delete).await?;
    let item = state
        .store
        .find_data_bag_item(&org.id, &bag_name, &item_name)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| item_not_found_from_delete(&bag_name, &item_name))?;
    let raw_data: Value =
        serde_json::from_str(&item.serialized_object).map_err(|_| ApiError::internal())?;
    state
        .store
        .delete_data_bag_item(&org.id, &bag_name, &item_name)
        .await
        .map_err(ApiError::from)?;
    crate::search::index::delete_document(&state, &org.id, &item.id).await;
    Ok(Json(json!({
        "name": format!("data_bag_item_{bag_name}_{item_name}"),
        "json_class": "Chef::DataBagItem",
        "chef_type": "data_bag_item",
        "data_bag": bag_name,
        "raw_data": raw_data
    })))
}
