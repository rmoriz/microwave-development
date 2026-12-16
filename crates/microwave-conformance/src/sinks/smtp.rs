//! Minimal plaintext SMTP capture sink for password-reset and notification tests.

use crate::HarnessError;
use std::fmt;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::{sleep, Instant};

const WAIT_POLL: Duration = Duration::from_millis(20);

/// One plaintext SMTP message received by [`SmtpSink`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedMail {
    /// Envelope sender address from `MAIL FROM`, without angle brackets.
    pub from: String,
    /// Envelope recipient addresses from `RCPT TO`, without angle brackets.
    pub to: Vec<String>,
    /// Message data between `DATA` and the terminating dot.
    pub data: String,
}

/// In-process SMTP server on an ephemeral loopback port that records messages.
///
/// The sink speaks just enough plaintext SMTP for test mail delivery: no TLS,
/// no authentication and no extensions. The background listener is aborted
/// when the sink is dropped.
pub struct SmtpSink {
    address: SocketAddr,
    messages: Arc<Mutex<Vec<CapturedMail>>>,
    accept_task: JoinHandle<()>,
}

impl fmt::Debug for SmtpSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SmtpSink")
            .field("address", &self.address)
            .field("messages", &self.messages)
            .finish_non_exhaustive()
    }
}

impl Drop for SmtpSink {
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

impl SmtpSink {
    /// Starts the sink on `127.0.0.1:0` and returns once it is listening.
    ///
    /// # Errors
    ///
    /// Returns [`HarnessError::Io`] when the loopback listener cannot be bound.
    pub async fn start() -> Result<Self, HarnessError> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let messages = Arc::new(Mutex::new(Vec::new()));
        let accept_messages = Arc::clone(&messages);
        let accept_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let connection_messages = Arc::clone(&accept_messages);
                tokio::spawn(async move {
                    let _ = handle_connection(stream, connection_messages).await;
                });
            }
        });
        Ok(Self {
            address,
            messages,
            accept_task,
        })
    }

    /// Returns the loopback address the sink is listening on.
    #[must_use]
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Returns a snapshot of every message received so far.
    #[must_use]
    pub fn messages(&self) -> Vec<CapturedMail> {
        lock_messages(&self.messages).clone()
    }

    /// Waits until a captured message satisfies `predicate` or `timeout` elapses.
    ///
    /// # Errors
    ///
    /// Returns [`HarnessError::Protocol`] when no matching message arrives
    /// before `timeout`.
    pub async fn wait_for_mail(
        &self,
        predicate: impl Fn(&CapturedMail) -> bool,
        timeout: Duration,
    ) -> Result<CapturedMail, HarnessError> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(mail) = self.messages().into_iter().find(|mail| predicate(mail)) {
                return Ok(mail);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(HarnessError::Protocol(format!(
                    "timed out after {timeout:?} waiting for SMTP mail"
                )));
            }
            sleep((deadline - now).min(WAIT_POLL)).await;
        }
    }
}

async fn handle_connection(
    stream: TcpStream,
    messages: Arc<Mutex<Vec<CapturedMail>>>,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    write_response(&mut reader, "220 microwave-conformance SMTP sink\r\n").await?;

    let mut from = String::new();
    let mut recipients: Vec<String> = Vec::new();

    loop {
        let mut raw = String::new();
        if reader.read_line(&mut raw).await? == 0 {
            break;
        }
        let line = raw.trim_end_matches(['\r', '\n']);
        let (verb, rest) = line.split_once(' ').unwrap_or((line, ""));
        match verb.to_ascii_uppercase().as_str() {
            "EHLO" | "HELO" | "NOOP" => write_response(&mut reader, "250 OK\r\n").await?,
            "MAIL" => {
                from = parse_path(rest);
                recipients.clear();
                write_response(&mut reader, "250 OK\r\n").await?;
            }
            "RCPT" => {
                recipients.push(parse_path(rest));
                write_response(&mut reader, "250 OK\r\n").await?;
            }
            "DATA" => {
                write_response(&mut reader, "354 End data with <CR><LF>.<CR><LF>\r\n").await?;
                let data = read_data(&mut reader).await?;
                let message = CapturedMail {
                    from: std::mem::take(&mut from),
                    to: std::mem::take(&mut recipients),
                    data,
                };
                lock_messages(&messages).push(message);
                write_response(&mut reader, "250 OK\r\n").await?;
            }
            "RSET" => {
                from.clear();
                recipients.clear();
                write_response(&mut reader, "250 OK\r\n").await?;
            }
            "QUIT" => {
                write_response(&mut reader, "221 Bye\r\n").await?;
                break;
            }
            _ => write_response(&mut reader, "500 Unknown command\r\n").await?,
        }
    }
    Ok(())
}

async fn read_data(reader: &mut BufReader<TcpStream>) -> std::io::Result<String> {
    let mut lines = Vec::new();
    loop {
        let mut raw = String::new();
        if reader.read_line(&mut raw).await? == 0 {
            break;
        }
        let line = raw.trim_end_matches(['\r', '\n']);
        if line == "." {
            break;
        }
        let content = line.strip_prefix('.').unwrap_or(line);
        lines.push(content.to_string());
    }
    Ok(lines.join("\r\n"))
}

fn parse_path(rest: &str) -> String {
    let after_colon = rest.split_once(':').map_or(rest, |(_, value)| value).trim();
    let without_open = after_colon.strip_prefix('<').unwrap_or(after_colon);
    let without_close = without_open.strip_suffix('>').unwrap_or(without_open);
    without_close.trim().to_string()
}

async fn write_response(reader: &mut BufReader<TcpStream>, response: &str) -> std::io::Result<()> {
    let stream = reader.get_mut();
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await
}

fn lock_messages(messages: &Mutex<Vec<CapturedMail>>) -> MutexGuard<'_, Vec<CapturedMail>> {
    messages
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::{CapturedMail, SmtpSink};
    use crate::HarnessError;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpStream;

    async fn send_line(
        reader: &mut BufReader<TcpStream>,
        line: &str,
    ) -> Result<String, HarnessError> {
        reader.get_mut().write_all(line.as_bytes()).await?;
        reader.get_mut().flush().await?;
        let mut response = String::new();
        reader.read_line(&mut response).await?;
        Ok(response)
    }

    #[tokio::test]
    async fn captures_plaintext_smtp_message_and_times_out() {
        let sink = SmtpSink::start().await.expect("SMTP sink starts");
        let stream = TcpStream::connect(sink.address())
            .await
            .expect("connect to SMTP sink");
        let mut reader = BufReader::new(stream);

        let mut greeting = String::new();
        reader.read_line(&mut greeting).await.unwrap();
        assert!(greeting.starts_with("220"), "greeting: {greeting:?}");

        assert!(
            send_line(&mut reader, "EHLO test\r\n")
                .await
                .unwrap()
                .starts_with("250"),
            "EHLO should be accepted"
        );
        assert!(
            send_line(&mut reader, "MAIL FROM:<a@example.test>\r\n")
                .await
                .unwrap()
                .starts_with("250"),
            "MAIL FROM should be accepted"
        );
        assert!(
            send_line(&mut reader, "RCPT TO:<b@example.test>\r\n")
                .await
                .unwrap()
                .starts_with("250"),
            "RCPT TO should be accepted"
        );
        assert!(
            send_line(&mut reader, "DATA\r\n")
                .await
                .unwrap()
                .starts_with("354"),
            "DATA should be accepted"
        );
        let data_response = send_line(&mut reader, "Subject: hi\r\n\r\nbody\r\n.\r\n")
            .await
            .unwrap();
        assert!(
            data_response.starts_with("250"),
            "message should be accepted: {data_response:?}"
        );
        let quit = send_line(&mut reader, "QUIT\r\n").await.unwrap();
        assert!(quit.starts_with("221"), "QUIT response: {quit:?}");

        let mail = sink
            .wait_for_mail(
                |message: &CapturedMail| message.to.iter().any(|to| to == "b@example.test"),
                Duration::from_secs(2),
            )
            .await
            .expect("mail is captured");
        assert_eq!(mail.from, "a@example.test");
        assert_eq!(mail.to, vec!["b@example.test".to_string()]);
        assert!(mail.data.contains("Subject: hi"), "data: {:?}", mail.data);
        assert!(mail.data.contains("body"), "data: {:?}", mail.data);
        assert_eq!(sink.messages().len(), 1);

        let timeout = sink
            .wait_for_mail(
                |message: &CapturedMail| message.to.iter().any(|to| to == "nobody@example.test"),
                Duration::from_millis(100),
            )
            .await;
        match timeout {
            Err(HarnessError::Protocol(message)) => {
                assert!(message.contains("timed out"), "message: {message}");
            }
            other => panic!("expected protocol timeout error, got {other:?}"),
        }
    }
}
