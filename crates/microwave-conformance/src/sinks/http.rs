//! Minimal HTTP/1.1 capture sink for request notifications and forwarding tests.

use crate::HarnessError;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::{sleep, Instant};

const WAIT_POLL: Duration = Duration::from_millis(20);

/// One HTTP request received by [`HttpSink`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedHttpRequest {
    /// Request method in upper case, for example `POST`.
    pub method: String,
    /// Request target without the query string, for example `/hook`.
    pub path: String,
    /// Request headers as `(name, value)` pairs in arrival order.
    pub headers: Vec<(String, String)>,
    /// Raw request body bytes read according to `content-length`.
    pub body: Vec<u8>,
}

#[derive(Debug, Clone)]
struct ConfiguredResponse {
    status: u16,
    body: String,
}

impl Default for ConfiguredResponse {
    fn default() -> Self {
        Self {
            status: 200,
            body: String::new(),
        }
    }
}

#[derive(Debug, Default)]
struct SinkState {
    requests: Vec<CapturedHttpRequest>,
    response: ConfiguredResponse,
}

/// In-process HTTP/1.1 server on an ephemeral loopback port that records requests.
///
/// Each connection is answered with the status and body configured through
/// [`Self::set_response`] and a JSON content type, then closed. The background
/// listener is aborted when the sink is dropped.
pub struct HttpSink {
    url: String,
    state: Arc<Mutex<SinkState>>,
    accept_task: JoinHandle<()>,
}

impl fmt::Debug for HttpSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpSink")
            .field("url", &self.url)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl Drop for HttpSink {
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

impl HttpSink {
    /// Starts the sink on `127.0.0.1:0` and returns once it is listening.
    ///
    /// # Errors
    ///
    /// Returns [`HarnessError::Io`] when the loopback listener cannot be bound.
    pub async fn start() -> Result<Self, HarnessError> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let state = Arc::new(Mutex::new(SinkState::default()));
        let accept_state = Arc::clone(&state);
        let accept_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let connection_state = Arc::clone(&accept_state);
                tokio::spawn(async move {
                    let _ = handle_connection(stream, connection_state).await;
                });
            }
        });
        Ok(Self {
            url: format!("http://{address}"),
            state,
            accept_task,
        })
    }

    /// Returns the base URL of the sink, for example `http://127.0.0.1:4567`.
    #[must_use]
    pub fn url(&self) -> String {
        self.url.clone()
    }

    /// Configures the status and body returned to subsequent requests.
    pub fn set_response(&self, status: u16, body: String) {
        lock_state(&self.state).response = ConfiguredResponse { status, body };
    }

    /// Returns a snapshot of every request received so far.
    #[must_use]
    pub fn requests(&self) -> Vec<CapturedHttpRequest> {
        lock_state(&self.state).requests.clone()
    }

    /// Waits until a captured request satisfies `predicate` or `timeout` elapses.
    ///
    /// # Errors
    ///
    /// Returns [`HarnessError::Protocol`] when no matching request arrives
    /// before `timeout`.
    pub async fn wait_for_request(
        &self,
        predicate: impl Fn(&CapturedHttpRequest) -> bool,
        timeout: Duration,
    ) -> Result<CapturedHttpRequest, HarnessError> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(request) = self
                .requests()
                .into_iter()
                .find(|request| predicate(request))
            {
                return Ok(request);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(HarnessError::Protocol(format!(
                    "timed out after {timeout:?} waiting for HTTP request"
                )));
            }
            sleep((deadline - now).min(WAIT_POLL)).await;
        }
    }
}

async fn handle_connection(stream: TcpStream, state: Arc<Mutex<SinkState>>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let Some(request) = read_request(&mut reader).await? else {
        return Ok(());
    };
    let response = {
        let mut guard = lock_state(&state);
        guard.requests.push(request);
        guard.response.clone()
    };
    let reason = reason_phrase(response.status);
    let head = format!(
        "HTTP/1.1 {} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        response.status,
        response.body.len()
    );
    let stream = reader.get_mut();
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(response.body.as_bytes()).await?;
    stream.flush().await?;
    Ok(())
}

async fn read_request(
    reader: &mut BufReader<TcpStream>,
) -> std::io::Result<Option<CapturedHttpRequest>> {
    let Some(request_line) = read_line(reader).await? else {
        return Ok(None);
    };
    let mut parts = request_line.split_whitespace();
    let Some(method) = parts.next() else {
        return Ok(None);
    };
    let Some(target) = parts.next() else {
        return Ok(None);
    };
    let path = target.split('?').next().unwrap_or(target).to_string();
    let method = method.to_ascii_uppercase();

    let mut headers = Vec::new();
    let mut content_length = 0usize;
    loop {
        let Some(line) = read_line(reader).await? else {
            break;
        };
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_string();
            let value = value.trim().to_string();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().unwrap_or(0);
            }
            headers.push((name, value));
        }
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body).await?;
    }
    Ok(Some(CapturedHttpRequest {
        method,
        path,
        headers,
        body,
    }))
}

async fn read_line(reader: &mut BufReader<TcpStream>) -> std::io::Result<Option<String>> {
    let mut buffer = Vec::new();
    let bytes = reader.read_until(b'\n', &mut buffer).await?;
    if bytes == 0 {
        return Ok(None);
    }
    while buffer
        .last()
        .is_some_and(|byte| *byte == b'\r' || *byte == b'\n')
    {
        buffer.pop();
    }
    Ok(Some(String::from_utf8_lossy(&buffer).into_owned()))
}

const fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        422 => "Unprocessable Entity",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

fn lock_state(state: &Mutex<SinkState>) -> MutexGuard<'_, SinkState> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::{CapturedHttpRequest, HttpSink};
    use crate::HarnessError;
    use std::time::Duration;

    #[tokio::test]
    async fn records_post_request_returns_configured_response_and_times_out() {
        let sink = HttpSink::start().await.expect("HTTP sink starts");
        sink.set_response(202, "accepted".to_string());

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("reqwest client builds");
        let response = client
            .post(format!("{}/hook?x=1", sink.url()))
            .header("content-type", "application/json")
            .header("x-test", "yes")
            .body(r#"{"hello":"world"}"#)
            .send()
            .await
            .expect("POST reaches sink");
        assert_eq!(response.status().as_u16(), 202);
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );
        assert_eq!(response.text().await.unwrap(), "accepted");

        let request = sink
            .wait_for_request(
                |request: &CapturedHttpRequest| request.method == "POST" && request.path == "/hook",
                Duration::from_secs(2),
            )
            .await
            .expect("request is captured");
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/hook");
        assert_eq!(request.body, br#"{"hello":"world"}"#);
        assert!(
            request
                .headers
                .iter()
                .any(|(name, value)| name.eq_ignore_ascii_case("x-test") && value == "yes"),
            "headers: {:?}",
            request.headers
        );
        assert_eq!(sink.requests().len(), 1);

        let timeout = sink
            .wait_for_request(
                |request: &CapturedHttpRequest| request.path == "/missing",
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
