//! S3-compatible object store using AWS `SigV4` signing.
//!
//! Supports AWS S3, Garage, and `MinIO`. Requests made by the server are signed
//! with the `Authorization` header; URLs handed to clients are presigned with
//! query-string parameters.

use crate::{
    md5_base64, md5_hex, object_key, ObjectMetadata, ObjectStore, ObjectStoreError,
    DEFAULT_PRESIGN_EXPIRY_SECONDS,
};
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use std::time::Duration;

type HmacSha256 = Hmac<Sha256>;

const ALGORITHM: &str = "AWS4-HMAC-SHA256";
const SERVICE: &str = "s3";
const CONTENT_TYPE: &str = "application/x-binary";

/// Maximum time the `/_status` object-store probe may spend on the wire.
const HEALTH_CHECK_TIMEOUT: Duration = Duration::from_millis(1_500);

/// Connection settings for an S3-compatible backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3Config {
    /// Base endpoint, for example `http://garage:3900` or `https://s3.amazonaws.com`.
    pub endpoint: String,
    /// Bucket that holds every object of this store.
    pub bucket: String,
    /// `SigV4` region; Garage ignores it but still requires a value.
    pub region: String,
    /// Access key id sent in the `Authorization` header.
    pub access_key: String,
    /// Secret key used to derive the `SigV4` signing key. Never logged.
    pub secret_key: String,
    /// Use `{endpoint}/{bucket}/{key}` instead of `{bucket}.{endpoint}/{key}`.
    pub path_style: bool,
    /// Lifetime of presigned URLs in seconds.
    pub presign_expiry_seconds: u64,
}

impl S3Config {
    /// Build a path-style configuration with the default presign lifetime.
    ///
    /// The values are stored as given; [`S3ObjectStore::new`] trims whitespace
    /// and rejects blank fields.
    pub fn new(
        endpoint: impl Into<String>,
        bucket: impl Into<String>,
        region: impl Into<String>,
        access_key: impl Into<String>,
        secret_key: impl Into<String>,
    ) -> Self {
        Self {
            endpoint: endpoint.into(),
            bucket: bucket.into(),
            region: region.into(),
            access_key: access_key.into(),
            secret_key: secret_key.into(),
            path_style: true,
            presign_expiry_seconds: DEFAULT_PRESIGN_EXPIRY_SECONDS,
        }
    }
}

/// Object store backed by S3-compatible HTTP storage.
#[derive(Clone)]
pub struct S3ObjectStore {
    config: S3Config,
    agent: ureq::Agent,
}

impl std::fmt::Debug for S3ObjectStore {
    /// Names the endpoint and bucket but never the credentials.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("S3ObjectStore")
            .field("endpoint", &self.config.endpoint)
            .field("bucket", &self.config.bucket)
            .field("region", &self.config.region)
            .field("path_style", &self.config.path_style)
            .finish_non_exhaustive()
    }
}

/// One object returned by [`S3ObjectStore::list`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectEntry {
    /// Full object key, for example `organization-acme/checksum-<md5>`.
    pub key: String,
    /// Object size in bytes as reported by the listing.
    pub size: u64,
    /// Quoted S3 `ETag`, when the service reports one.
    pub etag: Option<String>,
}

impl S3ObjectStore {
    /// Validate `config` and build the shared HTTP agent.
    ///
    /// The agent trusts the platform certificate store, so a private CA
    /// installed after boot verifies the hop.
    ///
    /// # Errors
    ///
    /// Returns [`ObjectStoreError::InvalidConfig`] naming the first blank field
    /// of `endpoint`, `bucket`, `region`, `access_key` or `secret_key`.
    pub fn new(config: S3Config) -> Result<Self, ObjectStoreError> {
        if config.endpoint.trim().is_empty() {
            return Err(ObjectStoreError::InvalidConfig(
                "endpoint is required".into(),
            ));
        }
        if config.bucket.trim().is_empty() {
            return Err(ObjectStoreError::InvalidConfig("bucket is required".into()));
        }
        if config.region.trim().is_empty() {
            return Err(ObjectStoreError::InvalidConfig("region is required".into()));
        }
        if config.access_key.trim().is_empty() {
            return Err(ObjectStoreError::InvalidConfig(
                "access_key is required".into(),
            ));
        }
        if config.secret_key.trim().is_empty() {
            return Err(ObjectStoreError::InvalidConfig(
                "secret_key is required".into(),
            ));
        }

        let agent = ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_secs(60)))
            .http_status_as_error(false)
            // Trust whatever the platform trusts, so a private CA installed
            // after boot (update-ca-certificates, keychain) verifies the hop.
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                    .build(),
            )
            .build()
            .new_agent();
        Ok(Self { config, agent })
    }

    /// The validated connection settings this store was built from.
    pub fn config(&self) -> &S3Config {
        &self.config
    }

    /// Presigned URL using a caller-supplied clock. Exposed for deterministic tests.
    pub fn presigned_url_at(
        &self,
        method: &str,
        organization_id: &str,
        checksum: &str,
        now: DateTime<Utc>,
    ) -> String {
        let method = method.to_ascii_uppercase();
        let target = self.target(&object_key(organization_id, checksum));
        let amz_date = amz_date(now);
        let date_stamp = now.format("%Y%m%d").to_string();
        let scope = format!("{date_stamp}/{}/{SERVICE}/aws4_request", self.config.region);

        let mut headers = vec![("host".to_string(), target.host.clone())];
        if method == "PUT" {
            // Matches upstream Chef: the checksum is known at presign time and
            // is bound into the signature as content-md5 + content-type.
            let content_md5 = crate::checksum_md5_base64(checksum)
                .unwrap_or_else(|| md5_base64(checksum.as_bytes()));
            headers.push(("content-md5".to_string(), content_md5));
            headers.push(("content-type".to_string(), CONTENT_TYPE.to_string()));
        }
        headers.sort_by(|a, b| a.0.cmp(&b.0));
        let signed_headers = signed_header_names(&headers);
        let canonical_headers = canonical_headers(&headers);

        let query = vec![
            ("X-Amz-Algorithm".to_string(), ALGORITHM.to_string()),
            (
                "X-Amz-Credential".to_string(),
                format!("{}/{scope}", self.config.access_key),
            ),
            ("X-Amz-Date".to_string(), amz_date.clone()),
            (
                "X-Amz-Expires".to_string(),
                self.config.presign_expiry_seconds.to_string(),
            ),
            ("X-Amz-SignedHeaders".to_string(), signed_headers.clone()),
        ];
        let query_string = canonical_query(&query);

        let canonical_request = format!(
            "{method}\n{}\n{query_string}\n{canonical_headers}\n{signed_headers}\nUNSIGNED-PAYLOAD",
            target.canonical_uri
        );
        let signature = self.signature(&date_stamp, &amz_date, &canonical_request);

        format!(
            "{}?{}&X-Amz-Signature={signature}",
            target.url, query_string
        )
    }

    fn request_headers(
        &self,
        method: &str,
        target: &Target,
        body: &[u8],
        now: DateTime<Utc>,
        query: &[(String, String)],
    ) -> Vec<(String, String)> {
        let amz_date = amz_date(now);
        let date_stamp = now.format("%Y%m%d").to_string();
        let payload_hash = hex::encode(Sha256::digest(body));
        let query_string = canonical_query(query);

        let mut headers = vec![
            ("host".to_string(), target.host.clone()),
            ("x-amz-content-sha256".to_string(), payload_hash.clone()),
            ("x-amz-date".to_string(), amz_date.clone()),
        ];
        if method == "PUT" {
            headers.push(("content-md5".to_string(), md5_base64(body)));
            headers.push(("content-type".to_string(), CONTENT_TYPE.to_string()));
        }
        headers.sort_by(|a, b| a.0.cmp(&b.0));

        let signed_headers = signed_header_names(&headers);
        let canonical_headers = canonical_headers(&headers);
        let canonical_request = format!(
            "{method}\n{}\n{query_string}\n{canonical_headers}\n{signed_headers}\n{payload_hash}",
            target.canonical_uri
        );
        let signature = self.signature(&date_stamp, &amz_date, &canonical_request);
        let authorization = format!(
            "{ALGORITHM} Credential={}/{date_stamp}/{}/{SERVICE}/aws4_request, SignedHeaders={signed_headers}, Signature={signature}",
            self.config.access_key, self.config.region
        );

        let mut outgoing: Vec<(String, String)> = headers
            .into_iter()
            .filter(|(name, _)| name != "host")
            .collect();
        outgoing.push(("authorization".to_string(), authorization));
        outgoing
    }

    fn signature(&self, date_stamp: &str, amz_date: &str, canonical_request: &str) -> String {
        let scope = format!("{date_stamp}/{}/{SERVICE}/aws4_request", self.config.region);
        let string_to_sign = format!(
            "{ALGORITHM}\n{amz_date}\n{scope}\n{}",
            hex::encode(Sha256::digest(canonical_request.as_bytes()))
        );

        let date_key = hmac(
            format!("AWS4{}", self.config.secret_key).as_bytes(),
            date_stamp,
        );
        let region_key = hmac(&date_key, &self.config.region);
        let service_key = hmac(&region_key, SERVICE);
        let signing_key = hmac(&service_key, "aws4_request");
        hex::encode(hmac(&signing_key, &string_to_sign))
    }

    fn target(&self, key: &str) -> Target {
        let endpoint = self.config.endpoint.trim_end_matches('/');
        let (scheme, rest) = endpoint.split_once("://").unwrap_or(("http", endpoint));
        let (authority, base_path) = match rest.find('/') {
            Some(index) => (&rest[..index], &rest[index..]),
            None => (rest, ""),
        };
        let encoded_key = uri_encode(key, Slash::Keep);
        let encoded_bucket = uri_encode(&self.config.bucket, Slash::Encode);

        if self.config.path_style {
            let canonical_uri = format!("{base_path}/{encoded_bucket}/{encoded_key}");
            Target {
                host: authority.to_string(),
                url: format!("{scheme}://{authority}{canonical_uri}"),
                canonical_uri,
            }
        } else {
            let host = format!("{}.{}", self.config.bucket, authority);
            let canonical_uri = format!("{base_path}/{encoded_key}");
            Target {
                url: format!("{scheme}://{host}{canonical_uri}"),
                canonical_uri,
                host,
            }
        }
    }

    fn bucket_target(&self) -> Target {
        let endpoint = self.config.endpoint.trim_end_matches('/');
        let (scheme, rest) = endpoint.split_once("://").unwrap_or(("http", endpoint));
        let (authority, base_path) = match rest.find('/') {
            Some(index) => (&rest[..index], &rest[index..]),
            None => (rest, ""),
        };
        let encoded_bucket = uri_encode(&self.config.bucket, Slash::Encode);

        if self.config.path_style {
            let canonical_uri = format!("{base_path}/{encoded_bucket}");
            Target {
                host: authority.to_string(),
                url: format!("{scheme}://{authority}{canonical_uri}"),
                canonical_uri,
            }
        } else {
            let host = format!("{}.{}", self.config.bucket, authority);
            let canonical_uri = if base_path.is_empty() {
                "/".to_string()
            } else {
                base_path.to_string()
            };
            Target {
                url: format!("{scheme}://{host}{canonical_uri}"),
                canonical_uri,
                host,
            }
        }
    }

    fn execute(
        &self,
        method: &str,
        target: &Target,
        body: &[u8],
    ) -> Result<http::Response<ureq::Body>, ObjectStoreError> {
        self.execute_with_query(method, target, body, &[])
    }

    fn execute_with_query(
        &self,
        method: &str,
        target: &Target,
        body: &[u8],
        query: &[(String, String)],
    ) -> Result<http::Response<ureq::Body>, ObjectStoreError> {
        let headers = self.request_headers(method, target, body, Utc::now(), query);
        let url = if query.is_empty() {
            target.url.clone()
        } else {
            format!("{}?{}", target.url, canonical_query(query))
        };
        let response = match method {
            "GET" => with_headers(self.agent.get(&url), &headers).call(),
            "HEAD" => with_headers(self.agent.head(&url), &headers).call(),
            "DELETE" => with_headers(self.agent.delete(&url), &headers).call(),
            "PUT" => with_headers(self.agent.put(&url), &headers).send(body),
            "POST" => with_headers(self.agent.post(&url), &headers).send(body),
            _ => {
                return Err(ObjectStoreError::InvalidConfig(format!(
                    "unsupported HTTP method {method}"
                )))
            }
        }
        .map_err(|error| ObjectStoreError::Http(error.to_string()))?;

        let status = response.status().as_u16();
        if status == 404 {
            return Err(ObjectStoreError::NotFound);
        }
        if !(200..300).contains(&status) {
            return Err(ObjectStoreError::HttpStatus(status));
        }
        Ok(response)
    }

    /// List the objects belonging to `organization_id` using `ListObjectsV2`.
    ///
    /// Results are paginated through `NextContinuationToken` until the service
    /// reports that the listing is complete.
    ///
    /// Multipart upload is intentionally not implemented yet: the current
    /// [`ObjectStore`] surface is a single buffered `put`, so an upload either
    /// fits in memory or is rejected by the bookshelf body limit. Adding
    /// multipart would require a streaming/chunked trait and a caller that can
    /// supply parts; the single-request path remains correct for the 250 MiB
    /// cap and is documented as the current gap.
    ///
    /// # Errors
    ///
    /// Returns the backend's listing error: a transport failure, a non-success
    /// status, or a response body that cannot be read.
    pub fn list(&self, organization_id: &str) -> Result<Vec<ObjectEntry>, ObjectStoreError> {
        self.list_prefix(&format!("organization-{organization_id}/"))
    }

    /// List keys below `prefix` using `ListObjectsV2`.
    ///
    /// # Errors
    ///
    /// Returns the backend's listing error: a transport failure, a non-success
    /// status, or a response body that cannot be read.
    pub fn list_prefix(&self, prefix: &str) -> Result<Vec<ObjectEntry>, ObjectStoreError> {
        let target = self.bucket_target();
        let mut entries = Vec::new();
        let mut continuation_token: Option<String> = None;

        loop {
            let mut query = vec![
                ("list-type".to_string(), "2".to_string()),
                ("prefix".to_string(), prefix.to_string()),
                ("max-keys".to_string(), "1000".to_string()),
            ];
            if let Some(token) = &continuation_token {
                query.push(("continuation-token".to_string(), token.clone()));
            }

            let mut response = self.execute_with_query("GET", &target, &[], &query)?;
            let body = response
                .body_mut()
                .read_to_vec()
                .map_err(|error| ObjectStoreError::Http(error.to_string()))?;
            let xml = String::from_utf8_lossy(&body);
            entries.extend(parse_list_objects_v2(&xml));

            if !xml_is_true(&xml, "IsTruncated") {
                break;
            }
            match xml_element(&xml, "NextContinuationToken").map(unescape_xml) {
                Some(token) if !token.is_empty() => continuation_token = Some(token),
                _ => break,
            }
        }

        Ok(entries)
    }
}

fn with_headers<B>(
    mut request: ureq::RequestBuilder<B>,
    headers: &[(String, String)],
) -> ureq::RequestBuilder<B> {
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    request
}

impl ObjectStore for S3ObjectStore {
    fn put(
        &self,
        organization_id: &str,
        checksum: &str,
        data: &[u8],
    ) -> Result<(), ObjectStoreError> {
        if md5_hex(data) != checksum {
            return Err(ObjectStoreError::ChecksumMismatch);
        }
        let target = self.target(&object_key(organization_id, checksum));
        self.execute("PUT", &target, data)?;
        Ok(())
    }

    fn get(&self, organization_id: &str, checksum: &str) -> Result<Vec<u8>, ObjectStoreError> {
        let target = self.target(&object_key(organization_id, checksum));
        let mut response = self.execute("GET", &target, &[])?;
        response
            .body_mut()
            .read_to_vec()
            .map_err(|error| ObjectStoreError::Http(error.to_string()))
    }

    fn exists(&self, organization_id: &str, checksum: &str) -> bool {
        let target = self.target(&object_key(organization_id, checksum));
        // A missing key and any other backend error both answer "not present".
        self.execute("HEAD", &target, &[]).is_ok()
    }

    fn delete(&self, organization_id: &str, checksum: &str) -> Result<bool, ObjectStoreError> {
        let target = self.target(&object_key(organization_id, checksum));
        match self.execute("DELETE", &target, &[]) {
            Ok(_) => Ok(true),
            Err(ObjectStoreError::NotFound) => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn metadata(
        &self,
        organization_id: &str,
        checksum: &str,
    ) -> Result<Option<ObjectMetadata>, ObjectStoreError> {
        let target = self.target(&object_key(organization_id, checksum));
        let response = self.execute("HEAD", &target, &[])?;
        let len = response
            .headers()
            .get(http::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or_default();
        Ok(Some(ObjectMetadata {
            len,
            modified: None,
        }))
    }

    fn presigned_url(
        &self,
        method: &str,
        organization_id: &str,
        checksum: &str,
    ) -> Result<String, ObjectStoreError> {
        Ok(self.presigned_url_at(method, organization_id, checksum, Utc::now()))
    }

    fn health_check(&self) -> Result<(), ObjectStoreError> {
        let target = self.bucket_target();
        let headers = self.request_headers("HEAD", &target, &[], Utc::now(), &[]);
        let response = with_headers(
            self.agent
                .head(&target.url)
                .config()
                .timeout_global(Some(HEALTH_CHECK_TIMEOUT))
                .build(),
            &headers,
        )
        .call()
        .map_err(|error| ObjectStoreError::Http(error.to_string()))?;

        let status = response.status().as_u16();
        if status == 404 {
            return Err(ObjectStoreError::NotFound);
        }
        if !(200..300).contains(&status) {
            return Err(ObjectStoreError::HttpStatus(status));
        }
        Ok(())
    }

    fn bucket(&self) -> Option<&str> {
        Some(&self.config.bucket)
    }
}

#[derive(Debug)]
struct Target {
    host: String,
    canonical_uri: String,
    url: String,
}

fn amz_date(now: DateTime<Utc>) -> String {
    now.format("%Y%m%dT%H%M%SZ").to_string()
}

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key");
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

fn signed_header_names(headers: &[(String, String)]) -> String {
    headers
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(";")
}

fn canonical_headers(headers: &[(String, String)]) -> String {
    let mut canonical = String::new();
    for (name, value) in headers {
        canonical.push_str(name);
        canonical.push(':');
        canonical.push_str(value.trim());
        canonical.push('\n');
    }
    canonical
}

fn canonical_query(params: &[(String, String)]) -> String {
    let mut encoded: Vec<(String, String)> = params
        .iter()
        .map(|(name, value)| {
            (
                uri_encode(name, Slash::Encode),
                uri_encode(value, Slash::Encode),
            )
        })
        .collect();
    encoded.sort();
    encoded
        .into_iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// Extract the text of the first matching XML element.
///
/// The `ListObjectsV2` response is small and its schema is fixed, so a full XML
/// parser would add a dependency for no benefit. S3 may namespace the
/// document, but element names themselves are not prefixed.
fn xml_element<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(&xml[start..end])
}

fn xml_is_true(xml: &str, tag: &str) -> bool {
    xml_element(xml, tag).is_some_and(|value| value.trim().eq_ignore_ascii_case("true"))
}

fn unescape_xml(value: &str) -> String {
    // Replace named entities first and `&amp;` last so `&amp;lt;` decodes to
    // the literal `&lt;` instead of `<`.
    value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn parse_list_objects_v2(xml: &str) -> Vec<ObjectEntry> {
    let mut entries = Vec::new();
    let mut rest = xml;

    while let Some(start) = rest.find("<Contents>") {
        let after = &rest[start + "<Contents>".len()..];
        let Some(end) = after.find("</Contents>") else {
            break;
        };
        let block = &after[..end];
        if let Some(key) = xml_element(block, "Key") {
            entries.push(ObjectEntry {
                key: unescape_xml(key),
                size: xml_element(block, "Size")
                    .and_then(|value| value.trim().parse().ok())
                    .unwrap_or_default(),
                etag: xml_element(block, "ETag").map(unescape_xml),
            });
        }
        rest = &after[end + "</Contents>".len()..];
    }

    entries
}

/// Whether [`uri_encode`] percent-encodes `/` or keeps it as a path separator.
#[derive(Clone, Copy)]
enum Slash {
    /// Encode `/` as `%2F`, as required for bucket names and query values.
    Encode,
    /// Keep `/`, as required inside an object key.
    Keep,
}

/// AWS `SigV4` URI encoding: unreserved characters stay, everything else is
/// percent-encoded with uppercase hex.
fn uri_encode(input: &str, slash: Slash) -> String {
    use std::fmt::Write as _;

    let mut output = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                output.push(char::from(byte));
            }
            b'/' if matches!(slash, Slash::Keep) => output.push('/'),
            // `byte` is a `u8`, so two hex digits are exactly wide enough.
            _ => write!(output, "%{byte:02X}").expect("writing to a String cannot fail"),
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> S3ObjectStore {
        S3ObjectStore::new(S3Config::new(
            "http://127.0.0.1:3900",
            "chef",
            "garage",
            "AKIAEXAMPLE",
            "SECRETEXAMPLE",
        ))
        .unwrap()
    }

    fn fixed_time() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-10-24T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn presigned_get_url_has_expected_shape_and_key() {
        let url = store().presigned_url_at(
            "GET",
            "acme",
            "5d41402abc4b2a76b9719d911017c592",
            fixed_time(),
        );
        assert!(url.starts_with(
            "http://127.0.0.1:3900/chef/organization-acme/checksum-5d41402abc4b2a76b9719d911017c592?"
        ));
        assert!(url.contains("X-Amz-Algorithm=AWS4-HMAC-SHA256"));
        assert!(
            url.contains("X-Amz-Credential=AKIAEXAMPLE%2F20261024%2Fgarage%2Fs3%2Faws4_request")
        );
        assert!(url.contains("X-Amz-Date=20261024T120000Z"));
        assert!(url.contains("X-Amz-Expires=900"));
        assert!(url.contains("X-Amz-SignedHeaders=host"));
        assert!(url.contains("X-Amz-Signature="));
    }

    #[test]
    fn presigned_get_signature_matches_reference_vector() {
        let url = store().presigned_url_at(
            "GET",
            "acme",
            "5d41402abc4b2a76b9719d911017c592",
            fixed_time(),
        );
        let signature = url.split("X-Amz-Signature=").nth(1).unwrap();
        assert_eq!(
            signature,
            "576a78ba6129a942e942b205b3a47b513956bb965b988271cf1692e147615234"
        );
    }

    #[test]
    fn presigned_put_binds_checksum_headers() {
        let url = store().presigned_url_at(
            "PUT",
            "acme",
            "5d41402abc4b2a76b9719d911017c592",
            fixed_time(),
        );
        let query = url.split_once('?').unwrap().1;
        let params: std::collections::HashMap<&str, &str> = query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .collect();
        assert_eq!(
            params["X-Amz-SignedHeaders"],
            "content-md5%3Bcontent-type%3Bhost"
        );
        assert!(params.contains_key("X-Amz-Signature"));
    }

    #[test]
    fn presigned_url_accepts_lowercase_methods() {
        let store = store();
        let upper = store.presigned_url_at(
            "GET",
            "acme",
            "5d41402abc4b2a76b9719d911017c592",
            fixed_time(),
        );
        let lower = store.presigned_url_at(
            "get",
            "acme",
            "5d41402abc4b2a76b9719d911017c592",
            fixed_time(),
        );
        assert_eq!(upper, lower);
    }

    #[test]
    fn virtual_host_style_moves_bucket_into_host() {
        let mut config = S3Config::new(
            "https://s3.example.com",
            "chef",
            "us-east-1",
            "key",
            "secret",
        );
        config.path_style = false;
        let store = S3ObjectStore::new(config).unwrap();
        let url = store.presigned_url_at(
            "GET",
            "acme",
            "abc",
            DateTime::parse_from_rfc3339("2026-10-24T12:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
        );
        assert!(url.starts_with("https://chef.s3.example.com/organization-acme/checksum-abc?"));
    }

    #[test]
    fn rejects_incomplete_configuration() {
        let mut config = S3Config::new("http://localhost", "chef", "garage", "key", "secret");
        config.secret_key.clear();
        assert!(matches!(
            S3ObjectStore::new(config),
            Err(ObjectStoreError::InvalidConfig(_))
        ));
    }

    #[test]
    fn encodes_unreserved_and_reserved_bytes() {
        assert_eq!(uri_encode("a b/c", Slash::Keep), "a%20b/c");
        assert_eq!(uri_encode("a/b", Slash::Encode), "a%2Fb");
        assert_eq!(uri_encode("a-_.~", Slash::Encode), "a-_.~");
    }

    #[test]
    fn parses_list_objects_v2_response() {
        let xml = "<?xml version=\"1.0\"?><ListBucketResult>\
            <IsTruncated>true</IsTruncated>\
            <Contents><Key>organization-acme/checksum-a&amp;b</Key><Size>5</Size><ETag>&quot;abc&quot;</ETag></Contents>\
            <Contents><Key>organization-acme/checksum-c</Key><Size>0</Size></Contents>\
            <NextContinuationToken>next%2Ftoken</NextContinuationToken>\
            </ListBucketResult>";
        let entries = parse_list_objects_v2(xml);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].key, "organization-acme/checksum-a&b");
        assert_eq!(entries[0].size, 5);
        assert_eq!(entries[0].etag.as_deref(), Some("\"abc\""));
        assert_eq!(entries[1].size, 0);
        assert!(xml_is_true(xml, "IsTruncated"));
        assert_eq!(
            xml_element(xml, "NextContinuationToken"),
            Some("next%2Ftoken")
        );
    }

    /// Keep local-network health tests from competing under parallel CI runs.
    static NETWORK_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    type BucketRequest = (String, Option<String>);

    async fn bucket_server(
        status: u16,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<BucketRequest>>>) {
        use axum::http::StatusCode;
        use axum::Router;

        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = std::sync::Arc::clone(&requests);
        let app = Router::new().fallback(move |request: axum::extract::Request| {
            let seen = std::sync::Arc::clone(&seen);
            async move {
                let line = format!("{} {}", request.method(), request.uri().path());
                let authorization = request
                    .headers()
                    .get(axum::http::header::AUTHORIZATION)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string);
                seen.lock().unwrap().push((line, authorization));
                StatusCode::from_u16(status).unwrap()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{address}"), requests)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn health_check_heads_the_bucket_with_a_bounded_signed_request() {
        let _network = NETWORK_TEST_LOCK.lock().await;
        let (base_url, requests) = bucket_server(200).await;
        let store =
            S3ObjectStore::new(S3Config::new(base_url, "chef", "garage", "key", "secret")).unwrap();

        store.health_check().unwrap();
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "HEAD /chef");
        let authorization = requests[0].1.as_deref().expect("signed request");
        assert!(
            authorization.starts_with("AWS4-HMAC-SHA256 Credential=key/"),
            "unexpected authorization header: {authorization}"
        );
        assert!(authorization.contains("SignedHeaders=host;x-amz-content-sha256;x-amz-date"));
    }

    /// Set `SSL_CERT_FILE` for the test body and remove it again, even when the
    /// test panics and unwinding skips the rest of the body.
    #[cfg(all(unix, not(target_vendor = "apple")))]
    struct SslCertFileGuard;

    #[cfg(all(unix, not(target_vendor = "apple")))]
    impl SslCertFileGuard {
        fn set(path: &std::path::Path) -> Self {
            // SAFETY: the network tests are serialised by NETWORK_TEST_LOCK.
            unsafe { std::env::set_var("SSL_CERT_FILE", path) };
            Self
        }
    }

    #[cfg(all(unix, not(target_vendor = "apple")))]
    impl Drop for SslCertFileGuard {
        fn drop(&mut self) {
            // SAFETY: see `set`.
            unsafe { std::env::remove_var("SSL_CERT_FILE") };
        }
    }

    /// Serve the bucket fallback over TLS with a throwaway CA.
    ///
    /// Returns the base URL and the CA certificate in PEM form, so a test can
    /// install the CA in the platform trust store.
    #[cfg(all(unix, not(target_vendor = "apple")))]
    async fn tls_bucket_server(status: u16) -> (String, String) {
        use axum::http::StatusCode;
        use axum::Router;
        use rcgen::{
            BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer,
            KeyPair,
        };
        use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
        use std::sync::Arc;

        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "microwave test CA");
        let ca_key = KeyPair::generate().unwrap();
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();

        let mut leaf_params = CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
        leaf_params
            .distinguished_name
            .push(DnType::CommonName, "127.0.0.1");
        leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let leaf_key = KeyPair::generate().unwrap();
        let leaf_cert = leaf_params
            .signed_by(&leaf_key, &Issuer::from_params(&ca_params, &ca_key))
            .unwrap();

        let chain = vec![
            CertificateDer::from(leaf_cert.der().to_vec()),
            CertificateDer::from(ca_cert.der().to_vec()),
        ];
        let key = PrivatePkcs8KeyDer::from(leaf_key.serialize_der()).into();
        // Both aws-lc-rs and ring are compiled in, so name the provider
        // instead of relying on process-wide feature detection.
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .unwrap();

        let app =
            Router::new().fallback(move || async move { StatusCode::from_u16(status).unwrap() });
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let server = axum_server::from_tcp_rustls(
            listener,
            axum_server::tls_rustls::RustlsConfig::from_config(Arc::new(config)),
        )
        .unwrap();
        tokio::spawn(server.serve(app.into_make_service()));

        (format!("https://{address}"), ca_cert.pem())
    }

    #[cfg(all(unix, not(target_vendor = "apple")))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn health_check_trusts_a_private_ca_from_the_platform_store() {
        let _network = NETWORK_TEST_LOCK.lock().await;
        let (base_url, ca_pem) = tls_bucket_server(200).await;
        let dir = tempfile::tempdir().unwrap();
        let ca_path = dir.path().join("ca.pem");
        std::fs::write(&ca_path, ca_pem).unwrap();

        // SAFETY: the network tests are serialised by NETWORK_TEST_LOCK and the
        // plain-HTTP tests ignore SSL_CERT_FILE.
        let _ssl_cert = SslCertFileGuard::set(&ca_path);
        let store =
            S3ObjectStore::new(S3Config::new(base_url, "chef", "garage", "key", "secret")).unwrap();
        store.health_check().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn health_check_reports_bucket_failures() {
        let _network = NETWORK_TEST_LOCK.lock().await;
        let (base_url, _requests) = bucket_server(503).await;
        let store =
            S3ObjectStore::new(S3Config::new(base_url, "chef", "garage", "key", "secret")).unwrap();

        match store.health_check() {
            Err(ObjectStoreError::HttpStatus(503)) => {}
            other => panic!("unexpected result: {other:?}"),
        }
    }
}
