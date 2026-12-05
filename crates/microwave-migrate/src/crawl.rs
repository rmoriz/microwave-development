//! Shared plumbing for crawlers that read a live legacy Chef Infra API.
//!
//! Every request is signed with the configured client key using Chef's
//! `X-Ops-Sign: version=1.3` protocol. Collection parsing, deterministic ids,
//! and cookbook blob downloads live here so every legacy crawler reuses the
//! same transport instead of copying it.
//!
//! The legacy API does not expose the source database's internal ids or authz
//! ids. Those are derived deterministically from the organization and object
//! names so repeated crawls produce the same snapshot and importing the same
//! snapshot twice is idempotent, unless the snapshot is a goiardi snapshot:
//! that layout does not merge and is refused when the target already holds
//! data.

use crate::MigrateError;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use chrono::{SecondsFormat, Utc};
use microwave_crypto::{sign_request, CanonicalRequest, SignVersion};
use microwave_objectstore::{md5_hex, LocalObjectStore, ObjectStore};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

/// Largest single cookbook blob a crawler will download.
pub(crate) const MAX_BLOB_BYTES: u64 = 64 * 1024 * 1024;
/// Largest total volume of cookbook blobs downloaded in one crawl.
pub(crate) const MAX_TOTAL_BLOB_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Counts from the optional cookbook blob copy during a live crawl.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct BlobSummary {
    /// Blobs written to the local object store.
    pub downloaded: usize,
    /// Blobs that already existed locally and were not requested again.
    pub skipped: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct CollectionEntry {
    pub(crate) name: String,
    pub(crate) value: Value,
    pub(crate) url: Option<String>,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TlsOptions<'a> {
    pub(crate) ca_file: Option<&'a Path>,
    pub(crate) insecure: bool,
}

pub(crate) struct Fetcher {
    agent: ureq::Agent,
    base_url: String,
    client_name: String,
    private_key: String,
    api_version: String,
}

impl Fetcher {
    pub(crate) fn new(
        base_url: &str,
        client_name: &str,
        key_path: &Path,
        api_version: u32,
        socks5: Option<&str>,
        tls: TlsOptions<'_>,
    ) -> Result<Self, MigrateError> {
        let normalized = base_url.trim().trim_end_matches('/').to_string();
        if !(normalized.starts_with("http://") || normalized.starts_with("https://")) {
            return Err(MigrateError::InvalidUrl(base_url.to_string()));
        }
        let private_key = read_private_key(key_path)?;
        // Fail before the first request when the key is unusable.
        microwave_crypto::parse_private_key_pem(&private_key)?;

        let mut config = ureq::Agent::config_builder()
            .timeout_connect(Some(std::time::Duration::from_secs(15)))
            .timeout_global(Some(std::time::Duration::from_secs(120)))
            .http_status_as_error(false);
        if let Some(host_port) = socks5 {
            let Some((_host, port)) = host_port.rsplit_once(':') else {
                return Err(MigrateError::Config(format!(
                    "invalid --socks5 {host_port:?}; expected HOST:PORT"
                )));
            };
            if port.parse::<u16>().is_err() {
                return Err(MigrateError::Config(format!(
                    "invalid --socks5 {host_port:?}; the port must be a number"
                )));
            }
            let proxy = ureq::Proxy::new(&format!("socks5://{host_port}")).map_err(|error| {
                MigrateError::Config(format!("invalid --socks5 {host_port:?}: {error}"))
            })?;
            config = config.proxy(Some(proxy));
        }

        let mut tls_config = ureq::tls::TlsConfig::builder();
        if tls.insecure {
            tls_config = tls_config.disable_verification(true);
        } else if let Some(path) = tls.ca_file {
            let pem = std::fs::read(path).map_err(|source| MigrateError::Read {
                path: path.to_path_buf(),
                source,
            })?;
            let mut certs = Vec::new();
            for item in ureq::tls::parse_pem(&pem) {
                match item {
                    Ok(ureq::tls::PemItem::Certificate(cert)) => certs.push(cert),
                    // Private keys and any future `PemItem` kinds are not
                    // trust anchors, so they are ignored.
                    Ok(_) => {}
                    Err(error) => {
                        return Err(MigrateError::Config(format!(
                            "failed to parse CA bundle {}: {error}",
                            path.display()
                        )));
                    }
                }
            }
            if certs.is_empty() {
                return Err(MigrateError::Config(format!(
                    "no certificates found in CA bundle {}",
                    path.display()
                )));
            }
            tls_config = tls_config.root_certs(ureq::tls::RootCerts::new_with_certs(&certs));
        }
        config = config.tls_config(tls_config.build());

        Ok(Self {
            agent: config.build().new_agent(),
            base_url: normalized,
            client_name: client_name.to_string(),
            private_key,
            api_version: api_version.to_string(),
        })
    }

    pub(crate) fn resolve(&self, reference: &str) -> String {
        if is_absolute_url(reference) {
            reference.to_string()
        } else if reference.starts_with('/') {
            format!("{}{}", self.base_url, reference)
        } else {
            format!("{}/{}", self.base_url, reference)
        }
    }

    pub(crate) fn signed_get(&self, url: &str) -> Result<(u16, String), MigrateError> {
        match self.signed_request(url)?.call() {
            Ok(mut response) => {
                let status = response.status().as_u16();
                let body = response.body_mut().read_to_string().map_err(|error| {
                    MigrateError::InvalidApiResponse {
                        url: redacted_url(url),
                        message: error.to_string(),
                    }
                })?;
                Ok((status, body))
            }
            Err(error) => Err(MigrateError::Transport {
                url: redacted_url(url),
                message: error.to_string(),
            }),
        }
    }

    pub(crate) fn get_optional_raw(
        &self,
        url: &str,
    ) -> Result<Option<(Value, String)>, MigrateError> {
        let (status, body) = self.signed_get(url)?;
        if status == 404 {
            return Ok(None);
        }
        if !(200..300).contains(&status) {
            return Err(MigrateError::Api {
                url: redacted_url(url),
                status,
                message: api_message(status, &body),
            });
        }
        let value =
            serde_json::from_str(&body).map_err(|error| MigrateError::InvalidApiResponse {
                url: redacted_url(url),
                message: error.to_string(),
            })?;
        Ok(Some((value, body)))
    }

    pub(crate) fn get_optional_json(&self, url: &str) -> Result<Option<Value>, MigrateError> {
        Ok(self.get_optional_raw(url)?.map(|(value, _)| value))
    }

    pub(crate) fn get_collection(&self, path: &str) -> Result<Vec<CollectionEntry>, MigrateError> {
        let mut entries = Vec::new();
        let mut next = Some(self.resolve(path));
        let mut visited = HashSet::new();
        let mut pages = 0usize;

        while let Some(url) = next.take() {
            if !visited.insert(url.clone()) {
                break;
            }
            pages += 1;
            if pages > 1000 {
                return Err(MigrateError::InvalidApiResponse {
                    url,
                    message: "pagination exceeded 1000 pages".to_string(),
                });
            }
            let Some((value, _)) = self.get_optional_raw(&url)? else {
                break;
            };
            let (mut page, next_url) = parse_collection(value);
            entries.append(&mut page);
            next = next_url.map(|reference| self.resolve(&reference));
        }
        Ok(entries)
    }

    pub(crate) fn get_signed_bytes(
        &self,
        url: &str,
        redacted: &str,
    ) -> Result<(u16, Vec<u8>), MigrateError> {
        match self.signed_request(url)?.call() {
            Ok(response) => read_blob_response(response, redacted),
            Err(error) => Err(MigrateError::Transport {
                url: redacted.to_string(),
                message: error.to_string().replace(url, redacted),
            }),
        }
    }

    pub(crate) fn get_unsigned_bytes(
        &self,
        url: &str,
        redacted: &str,
    ) -> Result<(u16, Vec<u8>), MigrateError> {
        match self
            .agent
            .get(url)
            .header("Accept", "application/octet-stream")
            .call()
        {
            Ok(response) => read_blob_response(response, redacted),
            Err(error) => Err(MigrateError::Transport {
                url: redacted.to_string(),
                message: error.to_string().replace(url, redacted),
            }),
        }
    }

    fn signed_request(
        &self,
        url: &str,
    ) -> Result<ureq::RequestBuilder<ureq::typestate::WithoutBody>, MigrateError> {
        let timestamp = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
        let path = path_for_signing(url);
        let request = CanonicalRequest {
            method: "GET",
            path,
            body: b"",
            user_id: &self.client_name,
            timestamp: &timestamp,
            api_version: Some(&self.api_version),
            version: SignVersion::V1_3,
        };
        let signed = sign_request(&self.private_key, &request)?;

        let mut request = self
            .agent
            .get(url)
            .header("Accept", "application/json")
            .header("X-Ops-Sign", "algorithm=sha256;version=1.3;")
            .header("X-Ops-Userid", &self.client_name)
            .header("X-Ops-Timestamp", &signed.timestamp)
            .header("X-Ops-Content-Hash", &signed.content_hash)
            .header("X-Ops-Server-API-Version", &self.api_version);

        let encoded = STANDARD.encode(&signed.signature);
        for (index, chunk) in encoded.as_bytes().chunks(60).enumerate() {
            let chunk =
                std::str::from_utf8(chunk).map_err(|error| MigrateError::InvalidApiResponse {
                    url: redacted_url(url),
                    message: error.to_string(),
                })?;
            request = request.header(format!("X-Ops-Authorization-{}", index + 1).as_str(), chunk);
        }
        Ok(request)
    }
}

/// Fetch one cookbook blob and write it to the local object store.
///
/// The reference is resolved against the base URL. Absolute bookshelf/S3 URLs
/// are fetched unsigned; a relative reference points at the API server, whose
/// blob route is signed like every other request. The body is rejected unless
/// it matches the expected MD5 and stays inside the total download budget.
///
/// Empty bodies are legitimate: their MD5 is
/// `d41d8cd98f00b204e9800998ecf8427e`, and an empty cookbook file must copy
/// like any other. A truncated response for a non-empty file still fails the
/// MD5 comparison.
pub(crate) fn store_blob(
    store: &LocalObjectStore,
    org_id: &str,
    checksum: &str,
    reference: &str,
    fetcher: &Fetcher,
    summary: &mut BlobSummary,
    downloaded_bytes: &mut u64,
) -> Result<(), MigrateError> {
    let resolved = fetcher.resolve(reference);
    let redacted = redacted_url(&resolved);
    let (status, bytes) = if is_absolute_url(reference) {
        fetcher.get_unsigned_bytes(&resolved, &redacted)?
    } else {
        fetcher.get_signed_bytes(&resolved, &redacted)?
    };

    if !(200..300).contains(&status) {
        return Err(MigrateError::Api {
            url: redacted,
            status,
            message: format!("cookbook blob download failed with HTTP {status}"),
        });
    }

    let actual = md5_hex(&bytes);
    if !actual.eq_ignore_ascii_case(checksum) {
        return Err(MigrateError::InvalidApiResponse {
            url: redacted_url(reference),
            message: format!(
                "cookbook blob checksum mismatch for organization {org_id}: expected {checksum}, got {actual}"
            ),
        });
    }

    let total =
        *downloaded_bytes + u64::try_from(bytes.len()).expect("a byte length always fits in u64");
    if total > MAX_TOTAL_BLOB_BYTES {
        return Err(MigrateError::Config(format!(
            "cookbook blob download would exceed the {} GiB total limit; reduce the --org scope or copy the bookshelf separately",
            MAX_TOTAL_BLOB_BYTES / (1024 * 1024 * 1024)
        )));
    }

    // LocalObjectStore::put verifies the MD5 again and writes through a
    // temporary `.part` file before renaming, so no partial final blob
    // is ever visible.
    store.put(org_id, checksum, &bytes)?;
    *downloaded_bytes = total;
    summary.downloaded += 1;
    Ok(())
}

pub(crate) fn parse_collection(value: Value) -> (Vec<CollectionEntry>, Option<String>) {
    match value {
        Value::Array(items) => (items.into_iter().filter_map(array_entry).collect(), None),
        Value::Object(map) => {
            // A literal entry named `next` must not swallow its siblings, so
            // only a link next to a `results`/`items` array is pagination.
            if let Some(items) = map
                .get("results")
                .or_else(|| map.get("items"))
                .and_then(Value::as_array)
            {
                return (
                    items.clone().into_iter().filter_map(array_entry).collect(),
                    pagination_link(&map),
                );
            }
            // A single resource object rather than a name -> URL map. A map
            // whose values are URLs is a collection even when one entry happens
            // to be called `name`, `username` or `clientname`.
            let has_url_field = map.contains_key("url") || map.contains_key("uri");
            let any_url_like = map.values().any(|value| {
                value
                    .as_str()
                    .is_some_and(|text| text.starts_with('/') || text.starts_with("http"))
            });
            if (has_url_field || !any_url_like)
                && (map.contains_key("name")
                    || map.contains_key("username")
                    || map.contains_key("clientname"))
            {
                if let Some(entry) = map_entry_for_object(&map) {
                    return (vec![entry], None);
                }
            }

            let entries = map
                .iter()
                .filter_map(|(name, value)| match value {
                    Value::String(url) => Some(CollectionEntry {
                        name: name.clone(),
                        value: Value::Null,
                        url: Some(url.clone()),
                    }),
                    Value::Null => Some(CollectionEntry {
                        name: name.clone(),
                        value: Value::Null,
                        url: None,
                    }),
                    Value::Object(object) => Some(CollectionEntry {
                        name: name.clone(),
                        value: Value::Object(object.clone()),
                        url: url_field(&Value::Object(object.clone())),
                    }),
                    Value::Array(array) => Some(CollectionEntry {
                        name: name.clone(),
                        value: Value::Array(array.clone()),
                        url: None,
                    }),
                    _ => None,
                })
                .collect();
            (entries, None)
        }
        _ => (Vec::new(), None),
    }
}

fn pagination_link(map: &Map<String, Value>) -> Option<String> {
    for key in ["next", "next_page", "next_url"] {
        if let Some(Value::String(next)) = map.get(key) {
            if !next.is_empty() {
                return Some(next.clone());
            }
        }
    }
    None
}

fn array_entry(value: Value) -> Option<CollectionEntry> {
    match value {
        Value::String(url) => {
            let name = url
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_string();
            Some(CollectionEntry {
                name,
                value: Value::Null,
                url: Some(url),
            })
        }
        Value::Object(object) => map_entry_for_object(&object),
        _ => None,
    }
}

fn map_entry_for_object(object: &Map<String, Value>) -> Option<CollectionEntry> {
    let value = Value::Object(object.clone());
    let name = string_field(&value, "name")
        .or_else(|| string_field(&value, "username"))
        .or_else(|| string_field(&value, "clientname"))
        .or_else(|| string_field(&value, "groupname"))
        .or_else(|| string_field(&value, "containername"))
        .or_else(|| string_field(&value, "id"))
        .or_else(|| {
            url_field(&value).map(|url| {
                url.trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .unwrap_or_default()
                    .to_string()
            })
        });
    if let Some(name) = name {
        return Some(CollectionEntry {
            name,
            url: url_field(&value),
            value,
        });
    }
    if object.len() == 1 {
        if let Some(Value::Object(inner)) = object.values().next() {
            return map_entry_for_object(inner);
        }
    }
    None
}

/// Return each unique cookbook file checksum and the first URL advertised for
/// it. The legacy API usually provides a presigned bookshelf/S3 URL, but some
/// server versions return a relative path or omit the URL entirely.
pub(crate) fn cookbook_files(value: &Value) -> Vec<(String, Option<String>)> {
    const FILE_KEYS: &[&str] = &[
        "recipes",
        "definitions",
        "libraries",
        "attributes",
        "files",
        "templates",
        "resources",
        "providers",
        "root_files",
    ];
    let mut files: BTreeMap<String, Option<String>> = BTreeMap::new();
    for key in FILE_KEYS {
        if let Some(entries) = value.get(key).and_then(Value::as_array) {
            for file in entries {
                let Some(checksum) = string_field(file, "checksum") else {
                    continue;
                };
                let url = url_field(file);
                files
                    .entry(checksum)
                    .and_modify(|existing| {
                        if existing.is_none() {
                            existing.clone_from(&url);
                        }
                    })
                    .or_insert(url);
            }
        }
    }
    files.into_iter().collect()
}

fn path_for_signing(url: &str) -> &str {
    let after_scheme = url.find("://").map_or(url, |index| &url[index + 3..]);
    match after_scheme.find('/') {
        Some(index) => {
            let path = &after_scheme[index..];
            path.split(['?', '#']).next().unwrap_or(path)
        }
        None => "/",
    }
}

pub(crate) fn is_absolute_url(reference: &str) -> bool {
    reference.starts_with("http://") || reference.starts_with("https://")
}

/// Remove the query string and fragment from a URL before printing it.
///
/// Bookshelf/S3 URLs carry their credentials in query parameters, so an error
/// must never echo the raw URL.
pub(crate) fn redacted_url(url: &str) -> String {
    let base = url.split(['?', '#']).next().unwrap_or(url);
    if base.len() == url.len() {
        base.to_string()
    } else {
        format!("{base}?<redacted>")
    }
}

/// Read a bounded cookbook blob response. Non-2xx responses are returned with
/// an empty body so the caller can report the status without echoing a
/// server-supplied payload that may contain a signed URL.
fn read_blob_response(
    mut response: ureq::http::Response<ureq::Body>,
    redacted: &str,
) -> Result<(u16, Vec<u8>), MigrateError> {
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        return Ok((status, Vec::new()));
    }

    let declared = response
        .headers()
        .get("content-length")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok());
    if declared.is_some_and(|length| length > MAX_BLOB_BYTES) {
        return Err(MigrateError::InvalidApiResponse {
            url: redacted.to_string(),
            message: format!(
                "cookbook blob is larger than the {} MiB per-file limit",
                MAX_BLOB_BYTES / (1024 * 1024)
            ),
        });
    }

    let body = response
        .body_mut()
        .with_config()
        .limit(MAX_BLOB_BYTES)
        .read_to_vec()
        .map_err(|error| MigrateError::InvalidApiResponse {
            url: redacted.to_string(),
            message: format!(
                "could not read cookbook blob (limit {} MiB): {error}",
                MAX_BLOB_BYTES / (1024 * 1024)
            ),
        })?;
    Ok((status, body))
}

fn api_message(status: u16, body: &str) -> String {
    let body = body.trim();
    if body.is_empty() {
        return match status {
            401 => "authentication failed (check --client-name and --key)".to_string(),
            403 => "authorization failed (the client may not be a superuser)".to_string(),
            _ => format!("unexpected HTTP status {status}"),
        };
    }
    let mut message = body.replace(['\n', '\r'], " ");
    if message.len() > 500 {
        // Server errors are often localized, so a fixed byte offset can split a
        // multi-byte character and `truncate` would panic.
        let mut end = 500;
        while end > 0 && !message.is_char_boundary(end) {
            end -= 1;
        }
        message.truncate(end);
        message.push_str("...");
    }
    message
}

pub(crate) fn string_field(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

pub(crate) fn bool_field(value: &Value, key: &str) -> Option<bool> {
    value.get(key).and_then(Value::as_bool)
}

pub(crate) fn url_field(value: &Value) -> Option<String> {
    string_field(value, "url").or_else(|| string_field(value, "uri"))
}

pub(crate) fn synthetic_id(scope: &str) -> String {
    let digest = Sha256::digest(format!("microwave-migrate/from-api/v1/{scope}").as_bytes());
    hex::encode(&digest[..16])
}

pub(crate) fn synthetic_i64(scope: &str) -> i64 {
    let digest = Sha256::digest(format!("microwave-migrate/from-api/v1/{scope}").as_bytes());
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    i64::try_from(u64::from_be_bytes(bytes) & 0x7fff_ffff_ffff_ffff)
        .expect("the value is masked to 63 bits")
}

/// Read a private key from a path and return it as a string.
///
/// The key is only used for request signing and is never written into a
/// snapshot.
pub(crate) fn read_private_key(path: &Path) -> Result<String, MigrateError> {
    std::fs::read_to_string(path).map_err(|source| MigrateError::Read {
        path: path.to_path_buf(),
        source,
    })
}

/// Percent-encode a single URL path segment. Chef names are already limited to
/// a small character set, but this keeps unusual names from breaking requests.
pub(crate) fn encode_segment(segment: &str) -> String {
    let mut encoded = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b':' | b'@' => {
                encoded.push(char::from(byte));
            }
            _ => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                encoded.push('%');
                encoded.push(char::from(HEX[usize::from(byte >> 4)]));
                encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
            }
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::parse_collection;
    use serde_json::json;

    #[test]
    fn a_literal_next_entry_does_not_swallow_its_siblings() {
        let (entries, next) = parse_collection(json!({
            "web1": {"name": "web1", "url": "/nodes/web1"},
            "next": "/nodes/next",
        }));
        assert_eq!(next, None);
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().any(|entry| entry.name == "web1"));
        assert!(entries.iter().any(|entry| entry.name == "next"));
    }

    #[test]
    fn a_collection_entry_named_name_is_not_a_single_resource() {
        let (entries, next) = parse_collection(json!({
            "name": "/nodes/name",
            "web1": "/nodes/web1",
        }));
        assert_eq!(next, None);
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().any(|entry| entry.name == "name"));
        assert!(entries.iter().any(|entry| entry.name == "web1"));
    }

    #[test]
    fn a_single_resource_with_a_url_field_stays_one_entry() {
        let (entries, _) = parse_collection(json!({
            "name": "web1",
            "url": "/nodes/web1",
        }));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "web1");
    }

    #[test]
    fn a_next_link_beside_a_results_array_still_paginates() {
        let (entries, next) = parse_collection(json!({
            "results": ["/nodes/web1"],
            "next": "/nodes?page=2",
        }));
        assert_eq!(next.as_deref(), Some("/nodes?page=2"));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "web1");
    }

    #[test]
    fn a_container_collection_entry_uses_containername() {
        let (entries, _) = parse_collection(json!([
            {"containername": "custom", "containerpath": "custom"}
        ]));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "custom");
    }

    #[test]
    fn an_organization_user_envelope_supplies_the_username() {
        let (entries, next) = parse_collection(json!([{"user": {"username": "alice"}}]));
        assert_eq!(next, None);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "alice");
    }

    #[test]
    fn an_org_users_string_array_still_yields_names() {
        let (entries, _) = parse_collection(json!(["/users/alice", "/users/bob"]));
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "alice");
        assert_eq!(entries[1].name, "bob");
    }

    #[test]
    fn an_unknown_envelope_without_a_name_is_skipped() {
        let (entries, _) = parse_collection(json!([{"unknown": {"value": 1}}]));
        assert!(entries.is_empty());
    }
}
