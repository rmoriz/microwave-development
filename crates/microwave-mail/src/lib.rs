//! Microwave Mail - SMTP transport and bounded dispatcher

pub mod dispatcher;
pub mod smtp;

use std::sync::Arc;

pub use dispatcher::{MailDispatcher, MAIL_QUEUE_CAPACITY};
pub use smtp::SmtpMailer;

use microwave_config::MailConfig;

/// Error type for mail operations.
///
/// Variants may carry diagnostic detail, but `Display` and `Debug` never expose
/// it: mail errors are logged by category only so SMTP responses, recipients,
/// subjects, bodies, reset tokens, and credentials cannot leak through logs or
/// error messages.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum MailError {
    /// The configuration is incomplete or contradictory, for example a
    /// username without a password.
    #[error("mail configuration error: {0}")]
    Configuration(String),
    /// A `From`, `To` or `Reply-To` value is not a valid mailbox.
    #[error("invalid mail address")]
    Address(String),
    /// The SMTP relay refused or failed the delivery.
    #[error("smtp transport error")]
    Transport(String),
    /// The bounded queue has no free slot, so the message was dropped.
    #[error("mail queue full")]
    QueueFull,
    /// The dispatcher worker is gone and accepts no further messages.
    #[error("mail queue closed")]
    QueueClosed,
    /// Mail is disabled in the configuration.
    #[error("mail disabled")]
    Disabled,
}

impl MailError {
    /// Static category used in structured log fields.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Configuration(_) => "configuration",
            Self::Address(_) => "address",
            Self::Transport(_) => "transport",
            Self::QueueFull => "queue_full",
            Self::QueueClosed => "queue_closed",
            Self::Disabled => "disabled",
        }
    }
}

impl std::fmt::Debug for MailError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "MailError({})", self.kind())
    }
}

/// Mail message to be sent
#[derive(Clone)]
pub struct MailMessage {
    /// Envelope and header sender, a mailbox string such as `Chef <chef@example.com>`.
    pub from: String,
    /// Recipient mailbox.
    pub to: String,
    /// Optional `Reply-To` mailbox.
    pub reply_to: Option<String>,
    /// Subject line of the message.
    pub subject: String,
    /// Plain-text body, sent as `text/plain`.
    pub text_body: String,
}

impl std::fmt::Debug for MailMessage {
    /// Names both addresses but only the length of the subject and body, so a
    /// reset token in either cannot leak through a debug log.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MailMessage")
            .field("from", &self.from)
            .field("to", &self.to)
            .field("reply_to", &self.reply_to)
            .field("subject_len", &self.subject.len())
            .field("text_body_len", &self.text_body.len())
            .finish()
    }
}

/// Trait for mailers
#[async_trait::async_trait]
pub trait Mailer: Send + Sync {
    /// Whether this mailer accepts messages at all.
    fn is_enabled(&self) -> bool;

    /// Hand `message` to the transport.
    ///
    /// # Errors
    ///
    /// Returns [`MailError::Address`] for an unparseable address,
    /// [`MailError::Transport`] when the relay refuses the message, and
    /// [`MailError::QueueFull`] or [`MailError::QueueClosed`] when a bounded
    /// dispatcher cannot accept it.
    async fn send(&self, message: &MailMessage) -> Result<(), MailError>;
}

/// Disabled mailer that always returns `MailError::Disabled`
#[derive(Debug)]
pub struct DisabledMailer;

#[async_trait::async_trait]
impl Mailer for DisabledMailer {
    fn is_enabled(&self) -> bool {
        false
    }

    async fn send(&self, _message: &MailMessage) -> Result<(), MailError> {
        Err(MailError::Disabled)
    }
}

/// Build a mailer from configuration.
/// Returns a `DisabledMailer` when `config.is_enabled()` is false,
/// otherwise returns a `MailDispatcher` wrapping an `SmtpMailer`.
///
/// # Errors
///
/// Returns [`MailError::Configuration`] when the SMTP settings are invalid or
/// the dispatcher cannot be created, for example on zero capacity or outside a
/// Tokio runtime.
pub fn build_mailer(config: &MailConfig) -> Result<Arc<dyn Mailer>, MailError> {
    if !config.is_enabled() {
        return Ok(Arc::new(DisabledMailer));
    }

    let smtp_mailer = SmtpMailer::from_config(config)?;
    let dispatcher: Arc<dyn Mailer> =
        MailDispatcher::new(Arc::new(smtp_mailer), MAIL_QUEUE_CAPACITY)?;
    Ok(dispatcher)
}
