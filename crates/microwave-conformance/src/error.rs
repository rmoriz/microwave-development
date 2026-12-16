//! Error type shared by every conformance harness operation.

use thiserror::Error;

/// Everything that can go wrong while setting up or driving a conformance
/// target.
#[expect(
    clippy::exhaustive_enums,
    reason = "the harness owns this closed error surface and tests match its variants"
)]
#[derive(Debug, Error)]
pub enum HarnessError {
    /// A local filesystem or process operation failed.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// An HTTP request to the target failed before a response was received.
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    /// Key parsing, password hashing or request signing failed.
    #[error("crypto error: {0}")]
    Crypto(#[from] microwave_crypto::CryptoError),
    /// The harness was configured with missing or invalid values.
    #[error("configuration error: {0}")]
    Config(String),
    /// The managed server failed to start or returned an unexpected status.
    #[error("server error: {0}")]
    Server(String),
    /// The target returned a response that violated the expected protocol.
    #[error("protocol error: {0}")]
    Protocol(String),
    /// A required external facility, such as the server binary, is missing.
    #[error("unavailable: {0}")]
    Unavailable(&'static str),
}
