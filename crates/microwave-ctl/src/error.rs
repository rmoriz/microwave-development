use microwave_config::ConfigError;
use microwave_crypto::CryptoError;
use microwave_migrate::MigrateError;
use microwave_store::StoreError;
use thiserror::Error;

/// Everything the CLI can fail with, including the exit code of a wrapped
/// command so the binaries can preserve it.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum CtlError {
    /// The configuration file is missing or invalid.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// The metadata or secret store rejected the operation.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// Key generation, parsing or password hashing failed.
    #[error(transparent)]
    Crypto(#[from] CryptoError),
    /// A migration or database URL validation failed.
    #[error(transparent)]
    Migrate(#[from] MigrateError),
    /// A local file operation failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// A wrapped command exited with this status. The binaries translate it
    /// into the process exit code without printing an additional error.
    #[error("command exited with status {0}")]
    Exit(u8),
    /// An error with a dedicated process exit code. The binaries print the
    /// message and exit with `code`.
    #[error("{message}")]
    Coded {
        /// Process exit code to report.
        code: u8,
        /// Operator-facing message printed instead of the default error text.
        message: String,
    },
    /// A plain message that exits with the generic failure code.
    #[error("{0}")]
    Message(String),
}

impl CtlError {
    /// Wrap a message in the generic failure variant.
    pub fn message(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }

    /// An error that exits with a dedicated code.
    pub fn coded(code: u8, message: impl Into<String>) -> Self {
        Self::Coded {
            code,
            message: message.into(),
        }
    }

    /// Convert a child process status into a [`CtlError::Exit`].
    ///
    /// A process killed by a signal has no code; it maps to `1`. Codes are
    /// clamped to `0..=255` so the value fits the process exit status.
    pub fn exit(status: std::process::ExitStatus) -> Self {
        let code = u8::try_from(status.code().unwrap_or(1).clamp(0, 255)).unwrap_or(1);
        Self::Exit(code)
    }
}
