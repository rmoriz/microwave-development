//! Integration tests for the SMTP transport against local mock relays.

use base64::{engine::general_purpose, Engine as _};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

use microwave_config::{MailAuth, MailConfig, MailSecurity};
use microwave_mail::{build_mailer, MailError, MailMessage, Mailer, SmtpMailer};

static SMTP_LOG_CAPTURE: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
static SMTP_LOG_INIT: std::sync::Once = std::sync::Once::new();
static SMTP_LOG_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(Clone)]
struct GlobalLogWriter;

impl std::io::Write for GlobalLogWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        SMTP_LOG_CAPTURE
            .lock()
            .expect("log capture mutex poisoned")
            .extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for GlobalLogWriter {
    type Writer = GlobalLogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        GlobalLogWriter
    }
}

fn init_global_log_capture() {
    SMTP_LOG_INIT.call_once(|| {
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(GlobalLogWriter)
            .finish();
        let _ = tracing::subscriber::set_global_default(subscriber);
    });
}

/// One message the mock relay received.
#[derive(Default)]
struct CapturedEmail {
    from: String,
    to: String,
    body: String,
}

/// The write half of a mock SMTP conversation.
type MockWriter = tokio::io::WriteHalf<tokio::net::TcpStream>;

/// One mock SMTP conversation: the AUTH handshake and DATA capture.
struct MockSession {
    expected_user: String,
    expected_pass: String,
    should_fail_auth: bool,
    emails: Arc<Mutex<Vec<CapturedEmail>>>,
    current_email: CapturedEmail,
    in_data_mode: bool,
    /// 0 = no login in progress, 1 = awaiting username, 2 = awaiting password.
    auth_stage: u8,
}

impl MockSession {
    /// Greet the client and answer commands until it quits or hangs up.
    async fn run(mut self, socket: tokio::net::TcpStream) -> std::io::Result<()> {
        let (reader, mut writer) = tokio::io::split(socket);
        let mut reader = BufReader::new(reader);

        // Send greeting
        writer.write_all(b"220 mock.smtp.server ESMTP\r\n").await?;

        let mut line = String::new();
        while reader.read_line(&mut line).await? > 0 {
            let quit = self.handle_command(&line, &mut writer).await?;
            line.clear();
            if quit {
                break;
            }
        }
        Ok(())
    }

    /// Answer one line. Returns `true` when the client sent `QUIT`.
    async fn handle_command(
        &mut self,
        raw_line: &str,
        writer: &mut MockWriter,
    ) -> std::io::Result<bool> {
        let command = raw_line.trim();

        if self.in_data_mode {
            self.data_line(raw_line, writer).await?;
        } else if command.starts_with("EHLO") || command.starts_with("HELO") {
            writer
                .write_all(b"250-mock.smtp.server\r\n250-AUTH PLAIN LOGIN\r\n250 OK\r\n")
                .await?;
        } else if command.starts_with("AUTH PLAIN") {
            self.auth_plain(&command[11..], writer).await?;
        } else if command == "AUTH LOGIN" {
            self.auth_stage = 1;
            writer.write_all(b"334 VXNlcm5hbWU6\r\n").await?;
        } else if self.auth_stage > 0 {
            self.auth_login(command, writer).await?;
        } else if let Some(rest) = command.strip_prefix("MAIL FROM:") {
            self.current_email.from = rest.trim().to_string();
            writer.write_all(b"250 OK\r\n").await?;
        } else if let Some(rest) = command.strip_prefix("RCPT TO:") {
            self.current_email.to = rest.trim().to_string();
            writer.write_all(b"250 OK\r\n").await?;
        } else if command == "DATA" {
            self.in_data_mode = true;
            writer
                .write_all(b"354 Start mail input; end with <CRLF>.<CRLF>\r\n")
                .await?;
        } else if command == "QUIT" {
            writer.write_all(b"221 Bye\r\n").await?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Accumulate one body line, or finish the message on the lone dot.
    async fn data_line(&mut self, raw_line: &str, writer: &mut MockWriter) -> std::io::Result<()> {
        if raw_line.trim() == "." {
            self.in_data_mode = false;
            writer.write_all(b"250 OK\r\n").await?;
            let finished = std::mem::take(&mut self.current_email);
            self.emails.lock().await.push(finished);
        } else {
            self.current_email.body.push_str(raw_line);
        }
        Ok(())
    }

    /// Answer an `AUTH PLAIN` command whose parameter starts at `encoded`.
    async fn auth_plain(&mut self, encoded: &str, writer: &mut MockWriter) -> std::io::Result<()> {
        let authenticated = !self.should_fail_auth
            && decode_plain(encoded).is_some_and(|(user, pass)| {
                user == self.expected_user && pass == self.expected_pass
            });
        if authenticated {
            accept_auth(writer).await
        } else {
            reject_auth(writer).await
        }
    }

    /// Answer one step of an `AUTH LOGIN` exchange.
    async fn auth_login(&mut self, command: &str, writer: &mut MockWriter) -> std::io::Result<()> {
        if self.auth_stage == 1 {
            // Username
            if let Some(username) = decode_base64(command) {
                if username == self.expected_user {
                    self.auth_stage = 2;
                    writer.write_all(b"334 UGFzc3dvcmQ6\r\n").await?;
                } else {
                    reject_auth(writer).await?;
                    self.auth_stage = 0;
                }
            }
        } else {
            // Password
            if self.should_fail_auth {
                reject_auth(writer).await?;
            } else if let Some(password) = decode_base64(command) {
                if password == self.expected_pass {
                    accept_auth(writer).await?;
                } else {
                    reject_auth(writer).await?;
                }
            }
            self.auth_stage = 0;
        }
        Ok(())
    }
}

/// Write the `235` acceptance line.
async fn accept_auth(writer: &mut MockWriter) -> std::io::Result<()> {
    writer.write_all(b"235 Authentication successful\r\n").await
}

/// Write the `535` rejection line.
async fn reject_auth(writer: &mut MockWriter) -> std::io::Result<()> {
    writer.write_all(b"535 Authentication failed\r\n").await
}

/// Decode one base64 field of an `AUTH LOGIN` exchange.
fn decode_base64(field: &str) -> Option<String> {
    let decoded = general_purpose::STANDARD.decode(field).ok()?;
    Some(String::from_utf8_lossy(&decoded).into_owned())
}

/// Split an `AUTH PLAIN` parameter (base64 of `\0username\0password`).
fn decode_plain(encoded: &str) -> Option<(String, String)> {
    let decoded = decode_base64(encoded)?;
    let parts: Vec<&str> = decoded.split('\0').collect();
    match parts.as_slice() {
        [_, username, password] => Some(((*username).to_string(), (*password).to_string())),
        _ => None,
    }
}

/// Whether the mock SMTP server accepts or rejects the AUTH exchange.
#[derive(Clone, Copy)]
enum MockAuth {
    /// Accept the credentials the test configures.
    Accept,
    /// Reject every AUTH attempt, as a server with other credentials would.
    Reject,
}

async fn start_mock_smtp_server(
    expected_username: &str,
    expected_password: &str,
    auth: MockAuth,
) -> (SocketAddr, Arc<Mutex<Vec<CapturedEmail>>>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("mock SMTP listener binds");
    let addr = listener.local_addr().expect("mock SMTP listener address");
    let emails = Arc::new(Mutex::new(Vec::new()));
    let session = MockSession {
        expected_user: expected_username.to_string(),
        expected_pass: expected_password.to_string(),
        should_fail_auth: matches!(auth, MockAuth::Reject),
        emails: Arc::clone(&emails),
        current_email: CapturedEmail::default(),
        in_data_mode: false,
        auth_stage: 0,
    };

    tokio::spawn(async move {
        if let Ok((socket, _)) = listener.accept().await {
            session.run(socket).await.expect("mock SMTP session");
        }
    });

    (addr, emails)
}

async fn start_rejecting_smtp_server(response_text: &str) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("mock SMTP listener binds");
    let addr = listener.local_addr().expect("mock SMTP listener address");
    let response_text = response_text.to_string();
    tokio::spawn(async move {
        let (socket, _) = listener
            .accept()
            .await
            .expect("mock SMTP server accepts a client");
        let (reader, mut writer) = tokio::io::split(socket);
        let mut reader = BufReader::new(reader);
        writer
            .write_all(b"220 mock.smtp.server ESMTP\r\n")
            .await
            .expect("mock SMTP server writes the greeting");
        let mut line = String::new();
        while reader
            .read_line(&mut line)
            .await
            .expect("mock SMTP server reads a command")
            > 0
        {
            let command = line.trim();
            if command.starts_with("EHLO") || command.starts_with("HELO") {
                writer
                    .write_all(b"250-mock.smtp.server\r\n250 OK\r\n")
                    .await
                    .expect("mock SMTP server answers EHLO");
            } else if command.starts_with("RCPT TO:") {
                writer
                    .write_all(format!("550 {response_text}\r\n").as_bytes())
                    .await
                    .expect("mock SMTP server rejects the recipient");
            } else if command == "QUIT" {
                writer
                    .write_all(b"221 Bye\r\n")
                    .await
                    .expect("mock SMTP server answers QUIT");
                break;
            } else {
                writer
                    .write_all(b"250 OK\r\n")
                    .await
                    .expect("mock SMTP server acknowledges a command");
            }
            line.clear();
        }
    });
    addr
}

#[tokio::test]
async fn sends_with_auth_plain_and_captures_the_reset_message() {
    let (addr, emails) = start_mock_smtp_server("testuser", "testpass", MockAuth::Accept).await;

    let config = MailConfig {
        enabled: true,
        host: Some("127.0.0.1".to_string()),
        port: Some(addr.port()),
        security: MailSecurity::None,
        username: Some("testuser".to_string()),
        password: Some("testpass".to_string()),
        auth: MailAuth::Plain,
        from: Some("Chef <chef@example.com>".to_string()),
        reply_to: None,
        timeout_ms: 5000,
        hello_name: None,
        tls_ca_path: None,
    };

    let mailer = SmtpMailer::from_config(&config).unwrap();
    let message = MailMessage {
        from: "Chef <chef@example.com>".into(),
        to: "alice@example.com".into(),
        reply_to: None,
        subject: "Reset your Chef Infra Server password".into(),
        text_body: "https://chef.example.com/id/password-reset?token=abc".into(),
    };

    mailer.send(&message).await.unwrap();

    // Give the server a moment to process
    tokio::time::sleep(Duration::from_millis(100)).await;

    let captured = emails.lock().await;
    assert_eq!(captured.len(), 1);
    assert!(captured[0].from.contains("chef@example.com"));
    assert!(captured[0].to.contains("alice@example.com"));
    assert!(captured[0]
        .body
        .contains("Reset your Chef Infra Server password"));
    assert!(captured[0]
        .body
        .contains("https://chef.example.com/id/password-reset?token=abc"));
}

#[tokio::test]
async fn sends_with_auth_login() {
    let (addr, emails) = start_mock_smtp_server("loginuser", "loginpass", MockAuth::Accept).await;

    let config = MailConfig {
        enabled: true,
        host: Some("127.0.0.1".to_string()),
        port: Some(addr.port()),
        security: MailSecurity::None,
        username: Some("loginuser".to_string()),
        password: Some("loginpass".to_string()),
        auth: MailAuth::Login,
        from: Some("Chef <chef@example.com>".to_string()),
        reply_to: None,
        timeout_ms: 5000,
        hello_name: None,
        tls_ca_path: None,
    };

    let mailer = SmtpMailer::from_config(&config).unwrap();
    let message = MailMessage {
        from: "Chef <chef@example.com>".into(),
        to: "bob@example.com".into(),
        reply_to: None,
        subject: "Test with AUTH LOGIN".into(),
        text_body: "Test body".into(),
    };

    mailer.send(&message).await.unwrap();

    tokio::time::sleep(Duration::from_millis(100)).await;

    let captured = emails.lock().await;
    assert_eq!(captured.len(), 1);
    assert!(captured[0].to.contains("bob@example.com"));
}

#[tokio::test]
async fn wrong_credentials_return_a_transport_error() {
    let (addr, _) = start_mock_smtp_server("rightuser", "rightpass", MockAuth::Reject).await;

    let config = MailConfig {
        enabled: true,
        host: Some("127.0.0.1".to_string()),
        port: Some(addr.port()),
        security: MailSecurity::None,
        username: Some("wronguser".to_string()),
        password: Some("wrongpass".to_string()),
        auth: MailAuth::Plain,
        from: Some("Chef <chef@example.com>".to_string()),
        reply_to: None,
        timeout_ms: 5000,
        hello_name: None,
        tls_ca_path: None,
    };

    let mailer = SmtpMailer::from_config(&config).unwrap();
    let message = MailMessage {
        from: "Chef <chef@example.com>".into(),
        to: "charlie@example.com".into(),
        reply_to: None,
        subject: "Test".into(),
        text_body: "Test".into(),
    };

    let result = mailer.send(&message).await;
    assert!(result.is_err());
}

#[tokio::test]
async fn builder_only_starttls() {
    let config = MailConfig {
        enabled: true,
        host: Some("smtp.example.com".to_string()),
        port: Some(587),
        security: MailSecurity::Starttls,
        username: None,
        password: None,
        auth: MailAuth::None,
        from: Some("test@example.com".to_string()),
        reply_to: None,
        timeout_ms: 5000,
        hello_name: None,
        tls_ca_path: None,
    };

    let result = SmtpMailer::from_config(&config);
    assert!(result.is_ok());
}

#[tokio::test]
async fn builder_only_tls() {
    let config = MailConfig {
        enabled: true,
        host: Some("smtp.example.com".to_string()),
        port: Some(465),
        security: MailSecurity::Tls,
        username: None,
        password: None,
        auth: MailAuth::None,
        from: Some("test@example.com".to_string()),
        reply_to: None,
        timeout_ms: 5000,
        hello_name: None,
        tls_ca_path: None,
    };

    let result = SmtpMailer::from_config(&config);
    assert!(result.is_ok());
}

#[tokio::test]
async fn builder_only_none() {
    let config = MailConfig {
        enabled: true,
        host: Some("127.0.0.1".to_string()),
        port: Some(25),
        security: MailSecurity::None,
        username: None,
        password: None,
        auth: MailAuth::None,
        from: Some("test@example.com".to_string()),
        reply_to: None,
        timeout_ms: 5000,
        hello_name: None,
        tls_ca_path: None,
    };

    let result = SmtpMailer::from_config(&config);
    assert!(result.is_ok());
}

#[tokio::test]
async fn private_ca_test() {
    use rcgen::{CertificateParams, KeyPair};
    use std::fs;
    use tempfile::NamedTempFile;

    // Generate a self-signed certificate
    let key_pair = KeyPair::generate().unwrap();
    let mut params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "Test CA");
    let cert = params.self_signed(&key_pair).unwrap();
    let cert_pem = cert.pem();

    let temp_file = NamedTempFile::new().unwrap();
    fs::write(temp_file.path(), cert_pem).unwrap();

    let config = MailConfig {
        enabled: true,
        host: Some("localhost".to_string()),
        port: Some(465),
        security: MailSecurity::Tls,
        username: None,
        password: None,
        auth: MailAuth::None,
        from: Some("test@example.com".to_string()),
        reply_to: None,
        timeout_ms: 5000,
        hello_name: None,
        tls_ca_path: Some(temp_file.path().to_string_lossy().to_string()),
    };

    let result = SmtpMailer::from_config(&config);
    assert!(result.is_ok());
}

#[tokio::test]
async fn missing_ca_path_returns_configuration_error() {
    let config = MailConfig {
        enabled: true,
        host: Some("localhost".to_string()),
        port: Some(465),
        security: MailSecurity::Tls,
        username: None,
        password: None,
        auth: MailAuth::None,
        from: Some("test@example.com".to_string()),
        reply_to: None,
        timeout_ms: 5000,
        hello_name: None,
        tls_ca_path: Some("/nonexistent/path/to/ca.pem".to_string()),
    };

    let result = SmtpMailer::from_config(&config);
    assert!(result.is_err());
    if let Err(e) = result {
        assert!(matches!(e, microwave_mail::MailError::Configuration(_)));
    }
}

fn unauthenticated_config(host: &str) -> MailConfig {
    MailConfig {
        enabled: true,
        host: Some(host.into()),
        port: Some(25),
        security: MailSecurity::None,
        username: None,
        password: None,
        auth: MailAuth::None,
        from: Some("Chef <chef@example.com>".into()),
        reply_to: None,
        timeout_ms: 5000,
        hello_name: None,
        tls_ca_path: None,
    }
}

#[tokio::test]
async fn configured_from_and_reply_to_mailboxes_are_validated_at_startup() {
    for (from, reply_to, expected) in [
        ("not-a-mailbox", None, "mail.from must be a valid mailbox"),
        (
            "chef@example.com",
            Some("also-not-a-mailbox"),
            "mail.reply_to must be a valid mailbox",
        ),
    ] {
        let mut config = unauthenticated_config("localhost");
        config.from = Some(from.into());
        config.reply_to = reply_to.map(str::to_string);
        let error = SmtpMailer::from_config(&config)
            .expect_err("invalid configured mailbox must fail startup");
        assert!(matches!(error, MailError::Configuration(_)));
        assert!(error.to_string().contains(expected), "{error}");
        assert!(!error.to_string().contains("not-a-mailbox"));
    }
}

#[tokio::test]
async fn build_mailer_accepts_every_canonical_loopback_spelling() {
    for host in ["localhost", "LOCALHOST", "127.0.0.1", "::1", "[::1]"] {
        let mut config = unauthenticated_config(host);
        config.username = Some("mailer".into());
        config.password = Some("secret".into());
        config.auth = MailAuth::Plain;
        let mailer = build_mailer(&config)
            .unwrap_or_else(|error| panic!("loopback host {host} was rejected: {error}"));
        assert!(mailer.is_enabled());
    }
}

#[test]
fn mail_errors_do_not_expose_raw_address_or_transport_details() {
    for error in [
        MailError::Address("invalid secret-recipient@example.com".into()),
        MailError::Transport("relay echoed super-secret-response".into()),
    ] {
        let display = error.to_string();
        let debug = format!("{error:?}");
        assert!(!display.contains("secret"), "{display}");
        assert!(!debug.contains("secret"), "{debug}");
    }
}

#[tokio::test]
async fn smtp_failure_logs_exclude_relay_text_addresses_bodies_and_tokens() {
    let relay_secret = "super-secret-relay-response";
    let addr = start_rejecting_smtp_server(relay_secret).await;
    let mut config = unauthenticated_config("127.0.0.1");
    config.port = Some(addr.port());
    let mailer = SmtpMailer::from_config(&config).unwrap();
    let message = MailMessage {
        from: "chef@example.com".into(),
        to: "alice@example.com".into(),
        reply_to: None,
        subject: "subject-secret".into(),
        text_body: "https://chef.example.com/id/password-reset?token=body-token-secret".into(),
    };

    {
        let _log_lock = SMTP_LOG_TEST_LOCK.lock().unwrap();
        init_global_log_capture();
        SMTP_LOG_CAPTURE.lock().unwrap().clear();
    }
    let error = mailer.send(&message).await.unwrap_err();
    let MailError::Transport(raw) = &error else {
        panic!("expected transport error, got {error:?}");
    };
    assert!(raw.contains(relay_secret), "fake relay was not exercised");

    let logs = String::from_utf8(SMTP_LOG_CAPTURE.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("smtp delivery failed"), "{logs}");
    assert!(logs.contains("error_category=transport"), "{logs}");
    assert!(logs.contains("relay_host=127.0.0.1"), "{logs}");
    assert!(logs.contains("recipient_domain=example.com"), "{logs}");
    for secret in [
        relay_secret,
        "subject-secret",
        "body-token-secret",
        "alice@example.com",
        "chef@example.com",
    ] {
        assert!(!logs.contains(secret), "log contained {secret}: {logs}");
    }
    assert!(!error.to_string().contains(relay_secret));
    assert!(!format!("{error:?}").contains(relay_secret));
}
