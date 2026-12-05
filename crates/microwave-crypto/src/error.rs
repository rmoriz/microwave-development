//! The error type shared by every fallible helper in this crate.

use thiserror::Error;

/// Everything that can go wrong while parsing keys, hashing passwords or
/// verifying request signatures.
#[expect(
    clippy::exhaustive_enums,
    reason = "internal server error surface that this workspace matches exhaustively; callers rely on the closed variant set"
)]
#[derive(Debug, Error)]
pub enum CryptoError {
    /// The `X-Ops-Sign` header named a protocol version this server does not
    /// implement.
    #[error("unsupported sign version: {0}")]
    UnsupportedSignVersion(String),
    /// A part of the `X-Ops-Sign` header was not a `key=value` pair, or the
    /// header carried no version.
    #[error("malformed X-Ops-Sign header: {0}")]
    MalformedSignHeader(String),
    /// The `algorithm` in the header does not belong to the requested version.
    #[error("algorithm {algorithm} is not valid for sign version {version}")]
    AlgorithmVersionMismatch {
        /// Algorithm name as it appeared in the header.
        algorithm: String,
        /// Protocol version the algorithm was checked against.
        version: String,
    },
    /// `X-Ops-Timestamp` was not a valid RFC 3339 timestamp.
    #[error("invalid X-Ops-Timestamp: {0}")]
    InvalidTimestamp(String),
    /// The signature headers did not contain valid base64.
    #[error("invalid base64 signature: {0}")]
    InvalidBase64(#[from] base64::DecodeError),
    /// A PEM key could not be parsed, was too small, or could not be encoded.
    #[error("invalid RSA key: {0}")]
    InvalidKey(String),
    /// A signature had the wrong length for the key, or the padded integer did
    /// not fit the modulus.
    #[error("invalid RSA signature length: {0}")]
    InvalidSignatureLength(usize),
    /// The password was shorter than the six-character minimum.
    #[error("password must not be empty")]
    InvalidPassword,
    /// The password hashing backend failed.
    #[error("password hashing failed: {0}")]
    PasswordHash(String),
    /// The signature, user id, version or body hash did not match.
    #[error("signature verification failed")]
    VerificationFailed,
}
