//! TLS configuration loading and validation.
//!
//! The listener stays on plain HTTP unless `server.tls` names a certificate
//! and key. Both files are read and parsed here, and rustls verifies that the
//! key matches the certificate before the server binds. Errors name the
//! offending path but never include file contents, so private key material is
//! never printed by `check-config`, `serve --check`, or the server logs.

use microwave_config::TlsConfig;
use rustls::pki_types::CertificateDer;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use thiserror::Error;

/// A validated certificate/key pair plus the rustls server configuration
/// derived from it.
pub struct LoadedTls {
    /// Path the certificate chain was read from.
    pub cert_path: PathBuf,
    /// Path the private key was read from.
    pub key_path: PathBuf,
    /// rustls configuration built from the pair, with `h2` and `http/1.1`
    /// advertised over ALPN.
    pub config: Arc<rustls::ServerConfig>,
}

impl std::fmt::Debug for LoadedTls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Deliberately omit the rustls config; it contains key material.
        f.debug_struct("LoadedTls")
            .field("cert_path", &self.cert_path)
            .field("key_path", &self.key_path)
            .finish_non_exhaustive()
    }
}

/// Validate and load the configured TLS certificate and private key.
///
/// This checks that both paths are set, that the files exist and are readable
/// regular files, that they contain PEM certificates and a PEM private key,
/// and that the key belongs to the certificate. It never returns or logs the
/// key bytes.
///
/// # Errors
///
/// Returns [`TlsError::MissingSetting`] when either path is unset or blank,
/// [`TlsError::Read`]/[`TlsError::NotAFile`] when a path cannot be read as a
/// regular file, [`TlsError::Parse`]/[`TlsError::NoCertificates`]/
/// [`TlsError::NoPrivateKey`] when the PEM does not hold the expected material,
/// and [`TlsError::MismatchedKeyPair`]/[`TlsError::Invalid`] when rustls
/// rejects the pair.
pub fn load(tls: &TlsConfig) -> Result<LoadedTls, TlsError> {
    let cert_path = required_path(tls.cert_path.as_deref(), Setting::CertPath)?;
    let key_path = required_path(tls.key_path.as_deref(), Setting::KeyPath)?;
    load_paths(&cert_path, &key_path)
}

/// Validate and load a certificate/key pair from explicit paths.
///
/// Reloading reuses this function so a rotated pair passes exactly the same
/// checks as the pair loaded at startup.
///
/// # Errors
///
/// Same conditions as [`load`], minus [`TlsError::MissingSetting`]: both paths
/// are given, so only read, parse and key/certificate mismatch failures are
/// possible.
pub fn load_paths(cert_path: &Path, key_path: &Path) -> Result<LoadedTls, TlsError> {
    let cert_path = cert_path.to_path_buf();
    let key_path = key_path.to_path_buf();

    let cert_pem = read_file(&cert_path, "certificate")?;
    let key_pem = read_file(&key_path, "private key")?;

    let mut cert_reader = cert_pem.as_slice();
    let certs = rustls_pemfile::certs(&mut cert_reader)
        .collect::<Result<Vec<CertificateDer<'static>>, _>>()
        .map_err(|error| TlsError::Parse {
            kind: "certificate",
            path: cert_path.display().to_string(),
            reason: error.to_string(),
        })?;
    if certs.is_empty() {
        return Err(TlsError::NoCertificates {
            path: cert_path.display().to_string(),
        });
    }

    let mut key_reader = key_pem.as_slice();
    let key = rustls_pemfile::private_key(&mut key_reader)
        .map_err(|error| TlsError::Parse {
            kind: "private key",
            path: key_path.display().to_string(),
            reason: error.to_string(),
        })?
        .ok_or_else(|| TlsError::NoPrivateKey {
            path: key_path.display().to_string(),
        })?;

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| TlsError::Invalid {
            reason: error.to_string(),
        })?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(map_pair_error)?;
    // axum-server's `from_config` (unlike its PEM helpers) does not set ALPN,
    // so advertise the protocols the axum router can speak.
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];

    Ok(LoadedTls {
        cert_path,
        key_path,
        config: Arc::new(config),
    })
}

/// Validate the pair without producing a server configuration. Used by
/// `check-config` to report a concise line.
///
/// # Errors
///
/// Every condition [`load`] can fail on, since this is a full load whose
/// result is discarded.
pub fn validate(tls: &TlsConfig) -> Result<(), TlsError> {
    load(tls).map(|_loaded| ())
}

#[derive(Debug, Clone, Copy)]
enum Setting {
    CertPath,
    KeyPath,
}

impl Setting {
    fn key(self) -> &'static str {
        match self {
            Setting::CertPath => "server.tls.cert_path",
            Setting::KeyPath => "server.tls.key_path",
        }
    }
}

fn required_path(value: Option<&str>, setting: Setting) -> Result<PathBuf, TlsError> {
    match value.map(str::trim).filter(|path| !path.is_empty()) {
        Some(path) => Ok(PathBuf::from(path)),
        None => Err(TlsError::MissingSetting { key: setting.key() }),
    }
}

fn read_file(path: &Path, kind: &'static str) -> Result<Vec<u8>, TlsError> {
    let metadata = std::fs::metadata(path).map_err(|source| TlsError::Read {
        kind,
        path: path.display().to_string(),
        source,
    })?;
    if !metadata.is_file() {
        return Err(TlsError::NotAFile {
            kind,
            path: path.display().to_string(),
        });
    }
    std::fs::read(path).map_err(|source| TlsError::Read {
        kind,
        path: path.display().to_string(),
        source,
    })
}

fn map_pair_error(error: rustls::Error) -> TlsError {
    match error {
        rustls::Error::InconsistentKeys(_) => TlsError::MismatchedKeyPair,
        other => TlsError::Invalid {
            reason: other.to_string(),
        },
    }
}

/// Why the configured certificate/key pair could not be loaded.
///
/// Every variant names the offending setting or path, but never the file
/// contents, so the value is safe to print from `check-config` and the server
/// log.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum TlsError {
    /// TLS is enabled but one of the two settings is unset or blank.
    #[error("{key} must be set when TLS is enabled")]
    MissingSetting {
        /// Dotted configuration key, such as `server.tls.cert_path`.
        key: &'static str,
    },
    /// The file's metadata or contents could not be read.
    #[error("failed to read TLS {kind} file {path}: {source}")]
    Read {
        /// What was being read, `certificate` or `private key`.
        kind: &'static str,
        /// Path that failed to read.
        path: String,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// The path exists but is not a regular file, e.g. a directory.
    #[error("TLS {kind} path {path} is not a regular file")]
    NotAFile {
        /// What was being read, `certificate` or `private key`.
        kind: &'static str,
        /// Path that was not a regular file.
        path: String,
    },
    /// The PEM data could not be parsed at all.
    #[error("failed to parse TLS {kind} file {path}: {reason}")]
    Parse {
        /// What was being parsed, `certificate` or `private key`.
        kind: &'static str,
        /// Path that held the unparsable data.
        path: String,
        /// Parser error text; never contains key material.
        reason: String,
    },
    /// The certificate file parsed but contained no certificate.
    #[error("no PEM certificates found in TLS certificate file {path}")]
    NoCertificates {
        /// Path of the certificate file.
        path: String,
    },
    /// The key file parsed but contained no private key.
    #[error("no PEM private key found in TLS key file {path}")]
    NoPrivateKey {
        /// Path of the key file.
        path: String,
    },
    /// rustls found that the private key does not belong to the certificate.
    #[error("the TLS certificate and private key do not form a matching pair")]
    MismatchedKeyPair,
    /// rustls rejected the pair for any other reason.
    #[error("invalid TLS configuration: {reason}")]
    Invalid {
        /// rustls error text; never contains key material.
        reason: String,
    },
}

#[cfg(test)]
mod tests {
    use super::{load, validate};
    use microwave_config::TlsConfig;

    struct Pair {
        _dir: tempfile::TempDir,
        cert: std::path::PathBuf,
        key: std::path::PathBuf,
    }

    fn write_pair() -> Pair {
        let dir = tempfile::tempdir().unwrap();
        let cert = rcgen::generate_simple_self_signed(vec![
            "localhost".to_string(),
            "127.0.0.1".to_string(),
        ])
        .unwrap();
        let cert_path = dir.path().join("tls.crt");
        let key_path = dir.path().join("tls.key");
        std::fs::write(&cert_path, cert.cert.pem()).unwrap();
        std::fs::write(&key_path, cert.signing_key.serialize_pem()).unwrap();
        Pair {
            _dir: dir,
            cert: cert_path,
            key: key_path,
        }
    }

    fn config(cert: &std::path::Path, key: &std::path::Path) -> TlsConfig {
        TlsConfig {
            enabled: Some(true),
            cert_path: Some(cert.display().to_string()),
            key_path: Some(key.display().to_string()),
            ..TlsConfig::default()
        }
    }

    #[test]
    fn loads_a_matching_self_signed_pair() {
        let pair = write_pair();
        let loaded = load(&config(&pair.cert, &pair.key)).unwrap();
        assert_eq!(loaded.cert_path, pair.cert);
        assert_eq!(loaded.key_path, pair.key);
    }

    #[test]
    fn advertises_h2_and_http1_alpn() {
        let pair = write_pair();
        let loaded = load(&config(&pair.cert, &pair.key)).unwrap();
        assert_eq!(
            loaded.config.alpn_protocols,
            vec![b"h2".to_vec(), b"http/1.1".to_vec()]
        );
    }

    #[test]
    fn rejects_missing_settings() {
        let error = load(&TlsConfig {
            enabled: Some(true),
            cert_path: None,
            key_path: Some("/tmp/key.pem".into()),
            ..TlsConfig::default()
        })
        .unwrap_err();
        assert!(error.to_string().contains("server.tls.cert_path"));

        let error = load(&TlsConfig {
            enabled: Some(true),
            cert_path: Some("/tmp/cert.pem".into()),
            key_path: None,
            ..TlsConfig::default()
        })
        .unwrap_err();
        assert!(error.to_string().contains("server.tls.key_path"));
    }

    #[test]
    fn rejects_missing_files_without_reading_them() {
        let error = validate(&TlsConfig {
            enabled: Some(true),
            cert_path: Some("/nonexistent/microwave/cert.pem".into()),
            key_path: Some("/nonexistent/microwave/key.pem".into()),
            ..TlsConfig::default()
        })
        .unwrap_err();
        let text = error.to_string();
        assert!(text.contains("failed to read TLS certificate file"));
        assert!(text.contains("/nonexistent/microwave/cert.pem"));
    }

    #[test]
    fn rejects_a_directory_instead_of_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let error = validate(&config(dir.path(), dir.path())).unwrap_err();
        assert!(error.to_string().contains("not a regular file"));
    }

    #[test]
    fn rejects_garbage_pem() {
        let dir = tempfile::tempdir().unwrap();
        let cert = dir.path().join("tls.crt");
        let key = dir.path().join("tls.key");
        std::fs::write(&cert, "not a certificate").unwrap();
        std::fs::write(&key, "not a key").unwrap();
        let error = validate(&config(&cert, &key)).unwrap_err();
        assert!(error.to_string().contains("no PEM certificates"));
    }

    #[test]
    fn rejects_a_key_that_does_not_match_the_certificate() {
        let first = write_pair();
        let second = write_pair();
        let error = validate(&config(&first.cert, &second.key)).unwrap_err();
        assert!(
            error.to_string().contains("matching pair"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn never_includes_key_material_in_errors() {
        let first = write_pair();
        let second = write_pair();
        let key_pem = std::fs::read_to_string(&second.key).unwrap();
        let secret_line = key_pem
            .lines()
            .find(|line| !line.starts_with("-----"))
            .unwrap();
        let error = validate(&config(&first.cert, &second.key)).unwrap_err();
        assert!(!error.to_string().contains(secret_line));
    }
}
