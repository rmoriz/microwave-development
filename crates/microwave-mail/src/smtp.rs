//! SMTP transport built on `lettre`, with validation shared by startup and
//! construction.

use lettre::transport::smtp::authentication::{Credentials, Mechanism};
use lettre::transport::smtp::client::{Tls, TlsParameters};
use lettre::transport::smtp::extension::ClientId;
use lettre::transport::smtp::AsyncSmtpTransportBuilder;
use lettre::{AsyncSmtpTransport, AsyncTransport, Tokio1Executor};
use microwave_config::{MailAuth, MailConfig, MailSecurity};
use std::time::Duration;

use crate::{MailError, MailMessage, Mailer};

/// Direct SMTP delivery through a relay.
pub struct SmtpMailer {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    host: String,
    enabled: bool,
}

impl std::fmt::Debug for SmtpMailer {
    /// Names the relay host; the transport and its credentials stay private.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SmtpMailer")
            .field("host", &self.host)
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}

/// The normalized values validation approved.
///
/// `from_config` must build the transport from exactly these values: a padded
/// host or credential passes the trimmed validation and then fails at connect
/// or AUTH.
pub struct ValidatedMail {
    host: String,
    username: Option<String>,
    password: Option<String>,
    tls_ca_path: Option<String>,
    hello_name: Option<String>,
}

impl std::fmt::Debug for ValidatedMail {
    /// Reports whether a password is set without printing it.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ValidatedMail")
            .field("host", &self.host)
            .field("username", &self.username)
            .field("has_password", &self.password.is_some())
            .field("tls_ca_path", &self.tls_ca_path)
            .field("hello_name", &self.hello_name)
            .finish()
    }
}

impl SmtpMailer {
    /// Trim and check every value `from_config` needs.
    ///
    /// A disabled configuration yields `Ok(None)`: there is nothing to validate
    /// and no transport to build.
    ///
    /// # Errors
    ///
    /// Returns [`MailError::Configuration`] naming the offending setting when a
    /// required value is missing, an address does not parse, credentials are
    /// incomplete or combined with `auth = "none"`, credentials are paired with
    /// an unencrypted non-loopback relay, or the CA file cannot be read.
    pub fn validate_mail_config(config: &MailConfig) -> Result<Option<ValidatedMail>, MailError> {
        if !config.is_enabled() {
            return Ok(None);
        }

        let host = config
            .host
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| MailError::Configuration("mail.host is required".into()))?
            .to_string();

        Self::validate_addresses(config)?;

        if config.timeout_ms == 0 {
            return Err(MailError::Configuration(
                "mail.timeout_ms must be greater than zero".into(),
            ));
        }
        if config.port == Some(0) {
            return Err(MailError::Configuration(
                "mail.port must be greater than zero".into(),
            ));
        }

        // Everything is trimmed once here and reused by `from_config`.
        let username = config
            .username
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let password = config
            .password
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);

        Self::validate_credentials(config, username.as_deref(), password.as_deref(), &host)?;

        let tls_ca_path = config
            .tls_ca_path
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let hello_name = config
            .hello_name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);

        if matches!(config.security, MailSecurity::Starttls | MailSecurity::Tls) {
            Self::build_tls_parameters(&host, tls_ca_path.as_deref())?;
        }

        Ok(Some(ValidatedMail {
            host,
            username,
            password,
            tls_ca_path,
            hello_name,
        }))
    }

    /// Build the relay transport from a validated configuration.
    ///
    /// # Errors
    ///
    /// Returns [`MailError::Configuration`] when mail is disabled and whenever
    /// [`SmtpMailer::validate_mail_config`] or the TLS setup rejects a setting.
    pub fn from_config(config: &MailConfig) -> Result<Self, MailError> {
        if !config.is_enabled() {
            return Err(MailError::Configuration("Mail is disabled".into()));
        }

        let validated = Self::validate_mail_config(config)?
            .ok_or_else(|| MailError::Configuration("Mail is disabled".into()))?;

        let builder = Self::transport_builder(config, &validated)?;
        let builder = Self::with_authentication(builder, config, &validated)?;

        Ok(Self {
            transport: builder.build(),
            host: validated.host,
            enabled: true,
        })
    }

    /// Configured port, or the IANA default for the security mode.
    fn port(config: &MailConfig) -> u16 {
        config.port.unwrap_or(match config.security {
            MailSecurity::Starttls => 587,
            MailSecurity::Tls => 465,
            MailSecurity::None => 25,
        })
    }

    /// Builder carrying the relay host, port, timeout, TLS mode and HELLO name.
    fn transport_builder(
        config: &MailConfig,
        validated: &ValidatedMail,
    ) -> Result<AsyncSmtpTransportBuilder, MailError> {
        let host = validated.host.as_str();
        let port = Self::port(config);

        // Build TLS parameters based on security mode
        let builder = match config.security {
            MailSecurity::Starttls => {
                let tls_params =
                    Self::build_tls_parameters(host, validated.tls_ca_path.as_deref())?;
                AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(host)
                    .port(port)
                    .timeout(Some(Duration::from_millis(config.timeout_ms)))
                    .tls(Tls::Required(tls_params))
            }
            MailSecurity::Tls => {
                let tls_params =
                    Self::build_tls_parameters(host, validated.tls_ca_path.as_deref())?;
                AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(host)
                    .port(port)
                    .timeout(Some(Duration::from_millis(config.timeout_ms)))
                    .tls(Tls::Wrapper(tls_params))
            }
            MailSecurity::None => {
                // Security check: reject credentials with security=None for non-loopback hosts
                if validated.username.is_some() && !Self::is_loopback_host(host) {
                    return Err(MailError::Configuration(
                        "Credentials with security=none are only allowed for loopback hosts".into(),
                    ));
                }
                AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(host)
                    .port(port)
                    .timeout(Some(Duration::from_millis(config.timeout_ms)))
                    .tls(Tls::None)
            }
        };

        // Set HELLO name if configured
        Ok(if let Some(hello_name) = &validated.hello_name {
            builder.hello_name(ClientId::Domain(hello_name.clone()))
        } else {
            builder
        })
    }

    /// Apply the normalized credentials and the configured mechanism.
    fn with_authentication(
        builder: AsyncSmtpTransportBuilder,
        config: &MailConfig,
        validated: &ValidatedMail,
    ) -> Result<AsyncSmtpTransportBuilder, MailError> {
        if let (Some(username), Some(password)) = (&validated.username, &validated.password) {
            let credentials = Credentials::new(username.clone(), password.clone());
            let builder = builder.credentials(credentials);

            // Set authentication mechanism
            Ok(match config.auth {
                MailAuth::Plain => builder.authentication(vec![Mechanism::Plain]),
                MailAuth::Login => builder.authentication(vec![Mechanism::Login]),
                MailAuth::Auto => builder, // Let the transport auto-negotiate
                MailAuth::None => {
                    return Err(MailError::Configuration(
                        "auth=none cannot be combined with credentials".into(),
                    ));
                }
            })
        } else if config.auth == MailAuth::None {
            // Explicitly disable authentication
            Ok(builder.authentication(vec![]))
        } else {
            Ok(builder)
        }
    }

    /// Reject a `from` or `reply_to` that is missing or not a mailbox.
    fn validate_addresses(config: &MailConfig) -> Result<(), MailError> {
        let from = config
            .from
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| MailError::Configuration("mail.from is required".into()))?;
        let _: lettre::message::Mailbox = from
            .parse()
            .map_err(|_| MailError::Configuration("mail.from must be a valid mailbox".into()))?;
        if let Some(reply_to) = config
            .reply_to
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let _: lettre::message::Mailbox = reply_to.parse().map_err(|_| {
                MailError::Configuration("mail.reply_to must be a valid mailbox".into())
            })?;
        }
        Ok(())
    }

    /// Reject an auth mode and credential pair that cannot work together.
    ///
    /// `host` is the trimmed relay host, needed because an unauthenticated
    /// cleartext hop is only acceptable on the loopback interface.
    fn validate_credentials(
        config: &MailConfig,
        username: Option<&str>,
        password: Option<&str>,
        host: &str,
    ) -> Result<(), MailError> {
        match config.auth {
            MailAuth::None => {
                if username.is_some() || password.is_some() {
                    return Err(MailError::Configuration(
                        "mail.auth = \"none\" must not be combined with credentials".into(),
                    ));
                }
            }
            MailAuth::Auto | MailAuth::Plain | MailAuth::Login => {
                if username.is_some() && password.is_none() {
                    return Err(MailError::Configuration(
                        "mail.username requires mail.password".into(),
                    ));
                }
                if password.is_some() && username.is_none() {
                    return Err(MailError::Configuration(
                        "mail.password requires mail.username".into(),
                    ));
                }
                if username.is_none() {
                    return Err(MailError::Configuration(format!(
                        "mail.auth = {:?} requires mail.username and mail.password; set mail.auth = \"none\" for an unauthenticated relay",
                        config.auth
                    )));
                }
            }
        }

        if config.security == MailSecurity::None
            && username.is_some()
            && !Self::is_loopback_host(host)
        {
            return Err(MailError::Configuration(
                "mail.security = \"none\" with credentials requires a loopback host; use starttls or tls for remote relays".into(),
            ));
        }
        Ok(())
    }

    fn build_tls_parameters(host: &str, ca_path: Option<&str>) -> Result<TlsParameters, MailError> {
        let mut tls_builder = TlsParameters::builder(host.to_string());

        if let Some(ca_file_path) = ca_path {
            // Read custom CA certificate
            let ca_pem = std::fs::read(ca_file_path).map_err(|e| {
                MailError::Configuration(format!("mail.tls_ca_path: failed to read CA file: {e}"))
            })?;
            if !ca_pem
                .windows(b"-----BEGIN CERTIFICATE-----".len())
                .any(|window| window == b"-----BEGIN CERTIFICATE-----")
                || !ca_pem
                    .windows(b"-----END CERTIFICATE-----".len())
                    .any(|window| window == b"-----END CERTIFICATE-----")
            {
                return Err(MailError::Configuration(
                    "mail.tls_ca_path: failed to parse CA certificate: missing PEM certificate markers".into(),
                ));
            }

            let certificate = lettre::transport::smtp::client::Certificate::from_pem(&ca_pem)
                .map_err(|e| {
                    MailError::Configuration(format!(
                        "mail.tls_ca_path: failed to parse CA certificate: {e}"
                    ))
                })?;

            tls_builder = tls_builder.add_root_certificate(certificate);
        }

        tls_builder.build().map_err(|e| {
            MailError::Configuration(format!(
                "mail.tls_ca_path: failed to build TLS parameters: {e}"
            ))
        })
    }

    fn is_loopback_host(host: &str) -> bool {
        microwave_config::is_loopback_host(host)
    }
}

#[async_trait::async_trait]
impl Mailer for SmtpMailer {
    fn is_enabled(&self) -> bool {
        self.enabled
    }

    async fn send(&self, message: &MailMessage) -> Result<(), MailError> {
        use lettre::message::header::ContentType;
        use lettre::message::Mailbox;
        use lettre::message::SinglePart;
        use lettre::Message;

        // Parse from address
        let from: Mailbox = message.from.parse().map_err(|e| {
            MailError::Address(format!("Invalid from address '{}': {}", message.from, e))
        })?;

        // Parse to address
        let to: Mailbox = message.to.parse().map_err(|e| {
            MailError::Address(format!("Invalid to address '{}': {}", message.to, e))
        })?;

        // Build the message
        let mut email_builder = Message::builder()
            .from(from)
            .to(to)
            .subject(message.subject.clone());

        // Add reply-to if present
        if let Some(ref reply_to) = message.reply_to {
            let reply_to_mailbox: Mailbox = reply_to.parse().map_err(|e| {
                MailError::Address(format!("Invalid reply-to address '{reply_to}': {e}"))
            })?;
            email_builder = email_builder.reply_to(reply_to_mailbox);
        }

        // Build the email with plain text body
        let email = email_builder
            .singlepart(
                SinglePart::builder()
                    .header(ContentType::TEXT_PLAIN)
                    .body(message.text_body.clone()),
            )
            .map_err(|e| MailError::Transport(format!("Failed to build email: {e}")))?;

        // Send the email
        let recipient_domain = message
            .to
            .rsplit_once('@')
            .map_or_else(|| "unknown".to_string(), |(_, domain)| domain.to_string());
        match self.transport.send(email).await {
            Ok(_) => Ok(()),
            Err(error) => {
                tracing::warn!(
                    relay_host = %self.host,
                    recipient_domain = %recipient_domain,
                    "smtp delivery failed: error_category=transport"
                );
                Err(MailError::Transport(format!("SMTP error: {error}")))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_normalizes_whitespace_so_construction_matches() {
        let config = MailConfig {
            enabled: true,
            host: Some("  smtp.example.com  ".into()),
            from: Some("  chef@example.com ".into()),
            security: MailSecurity::Starttls,
            username: Some(" chef ".into()),
            password: Some(" s3cr3t ".into()),
            auth: MailAuth::Plain,
            ..Default::default()
        };

        let validated = SmtpMailer::validate_mail_config(&config)
            .unwrap()
            .expect("enabled config is validated");

        assert_eq!(validated.host, "smtp.example.com");
        assert_eq!(validated.username.as_deref(), Some("chef"));
        assert_eq!(validated.password.as_deref(), Some("s3cr3t"));
    }

    #[test]
    fn a_disabled_config_yields_no_normalized_values() {
        let config = MailConfig::default();
        assert!(SmtpMailer::validate_mail_config(&config).unwrap().is_none());
    }
}
