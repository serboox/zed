use std::io::Read as _;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context as _, Result};

use crate::connection::{ConnectionConfig, SslMode};
use crate::interrupt::{RunningGuard, StatementCancelled};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const GZIP_MARK: [u8; 2] = [0x1f, 0x8b];

pub(crate) fn base_url(config: &ConnectionConfig) -> String {
    let scheme = if config.ssl_mode == SslMode::Disabled {
        "http"
    } else {
        "https"
    };
    let host = config.host.trim();
    if host.contains(':') && !host.starts_with('[') {
        format!("{scheme}://[{host}]:{}", config.port)
    } else {
        format!("{scheme}://{host}:{}", config.port)
    }
}

pub(crate) fn build_client(config: &ConnectionConfig) -> Result<reqwest::Client> {
    // A followed redirect would turn a POST into a GET and run something else.
    let mut builder = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect_policy(reqwest::redirect::Policy::none());
    if config.ssl_mode != SslMode::Disabled {
        builder = match config.ssl_mode {
            SslMode::Disabled | SslMode::VerifyFull => builder,
            SslMode::Require => builder.danger_accept_invalid_certs(true),
            SslMode::VerifyCa => builder.danger_accept_invalid_hostnames(true),
        };
        if let Some(path) = non_empty(&config.ssl_ca_path) {
            let certificates = reqwest::Certificate::from_pem_bundle(&read_pem(path)?)
                .with_context(|| format!("Failed to read the CA certificate {path}"))?;
            if certificates.is_empty() {
                anyhow::bail!("There is no certificate in {path}");
            }
            // The system's authorities would vouch for hosts this one never saw.
            builder = builder.tls_built_in_root_certs(false);
            for certificate in certificates {
                builder = builder.add_root_certificate(certificate);
            }
        }
        if let Some(certificate_path) = non_empty(&config.ssl_client_cert_path) {
            let mut identity = read_pem(certificate_path)?;
            if let Some(key_path) = non_empty(&config.ssl_client_key_path) {
                identity.push(b'\n');
                identity.extend(read_pem(key_path)?);
            }
            builder = builder.identity(
                reqwest::Identity::from_pem(&identity)
                    .context("Failed to read the client certificate and its key")?,
            );
        }
    }
    builder.build().context("Failed to build HTTP client")
}

fn non_empty(path: &Option<String>) -> Option<&str> {
    path.as_deref().filter(|path| !path.trim().is_empty())
}

fn read_pem(path: &str) -> Result<Vec<u8>> {
    std::fs::read(path).with_context(|| format!("Failed to read {path}"))
}

/// Whether what is sent to `host` stays on this machine.
pub(crate) fn is_loopback(host: &str) -> bool {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// The file that `~/...` stands for; every other path is left as it is.
pub(crate) fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(path),
    }
}

/// The body of a reply that may be compressed. The client itself is built without
/// support for that.
pub(crate) async fn read_body(response: reqwest::Response) -> Result<Vec<u8>> {
    let body = response.bytes().await.context("Failed to read the reply")?;
    if !body.starts_with(&GZIP_MARK) {
        return Ok(body.to_vec());
    }
    let mut unpacked = Vec::new();
    flate2::read::MultiGzDecoder::new(&body[..])
        .read_to_end(&mut unpacked)
        .context("Failed to unpack the reply")?;
    Ok(unpacked)
}

/// A reply that would not be read whole, for a service that gives an answer up as one
/// piece however large it is.
#[derive(Debug)]
pub(crate) struct ReplyTooLarge {
    most: usize,
}

impl std::fmt::Display for ReplyTooLarge {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "the reply is larger than {} MB and was not read",
            self.most.div_ceil(1024 * 1024)
        )
    }
}

impl std::error::Error for ReplyTooLarge {}

/// [`read_body`] that stops with [`ReplyTooLarge`] after `most` bytes, packed or not.
pub(crate) async fn read_body_up_to(
    mut response: reqwest::Response,
    most: usize,
) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(piece) = response.chunk().await.context("Failed to read the reply")? {
        if body.len().saturating_add(piece.len()) > most {
            return Err(ReplyTooLarge { most }.into());
        }
        body.extend_from_slice(&piece);
    }
    if !body.starts_with(&GZIP_MARK) {
        return Ok(body);
    }
    let mut unpacked = Vec::new();
    flate2::read::MultiGzDecoder::new(body.as_slice())
        .take((most as u64).saturating_add(1))
        .read_to_end(&mut unpacked)
        .context("Failed to unpack the reply")?;
    if unpacked.len() > most {
        return Err(ReplyTooLarge { most }.into());
    }
    Ok(unpacked)
}

pub(crate) fn percent_encode(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                output.push(byte as char);
            }
            other => output.push_str(&format!("%{other:02X}")),
        }
    }
    output
}

pub(crate) fn percent_decode(input: &str) -> String {
    let mut decoded = Vec::with_capacity(input.len());
    let mut bytes = input.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let mut ahead = bytes.clone();
            let digits = (
                ahead.next().and_then(|digit| (digit as char).to_digit(16)),
                ahead.next().and_then(|digit| (digit as char).to_digit(16)),
            );
            if let (Some(high), Some(low)) = digits {
                decoded.push((high * 16 + low) as u8);
                bytes = ahead;
                continue;
            }
        }
        decoded.push(byte);
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// A failure of a call that was told to stop reads as a cancellation, whatever
/// words the server chose for it.
pub(crate) fn or_cancelled<T>(outcome: Result<T>, running: &RunningGuard<'_>) -> Result<T> {
    outcome.map_err(|error| {
        if running.was_cancelled() && !crate::interrupt::is_interruption(&error) {
            anyhow::Error::new(StatementCancelled).context(format!("{error:#}"))
        } else {
            error
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_this_machine_is_trusted_without_tls() {
        for host in ["localhost", "127.0.0.1", "127.8.8.8", "::1", "[::1]"] {
            assert!(is_loopback(host), "{host}");
        }
        for host in ["", "127.example.com", "10.0.0.1", "localhost.example.com"] {
            assert!(!is_loopback(host), "{host}");
        }
    }
}

/// A server of a few canned answers, for checking what a provider really sends.
#[cfg(test)]
pub(crate) mod fake_server {
    use std::io::Read as _;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use serde_json::Value;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::{TcpListener, TcpStream};

    use crate::connection::{ConnectionConfig, DatabaseDriver};

    #[derive(Debug, Clone)]
    pub(crate) struct Received {
        /// The method and the path: `POST /v1/statement`.
        pub(crate) line: String,
        /// Every header, with the names in lower case.
        headers: Vec<(String, String)>,
        pub(crate) body: String,
    }

    impl Received {
        pub(crate) fn json(&self) -> Value {
            serde_json::from_str(&self.body).unwrap_or_default()
        }

        pub(crate) fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(found, _)| found == name)
                .map(|(_, value)| value.as_str())
        }

        /// This server's own address, to answer with links to itself.
        pub(crate) fn address(&self) -> String {
            format!("http://{}", self.header("host").unwrap_or_default())
        }
    }

    pub(crate) struct Answer {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl Answer {
        pub(crate) fn json(status: u16, body: Value) -> Self {
            Self::text(status, body.to_string())
        }

        pub(crate) fn text(status: u16, body: impl Into<String>) -> Self {
            Self {
                status,
                headers: Vec::new(),
                body: body.into().into_bytes(),
            }
        }

        pub(crate) fn gzip(mut self) -> Self {
            let mut packed = Vec::new();
            flate2::read::GzEncoder::new(self.body.as_slice(), flate2::Compression::fast())
                .read_to_end(&mut packed)
                .expect("a buffer is compressed");
            self.body = packed;
            self.with_header("content-encoding", "gzip")
        }

        pub(crate) fn with_header(mut self, name: &str, value: &str) -> Self {
            self.headers.push((name.to_string(), value.to_string()));
            self
        }
    }

    pub(crate) type Log = Arc<Mutex<Vec<Received>>>;

    /// Serves `answer` until the test ends. `None` holds the request open, and
    /// the closure is asked again.
    pub(crate) async fn serve(
        driver: DatabaseDriver,
        answer: impl Fn(&Received) -> Option<Answer> + Send + Sync + 'static,
    ) -> (ConnectionConfig, Log) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
        let port = listener.local_addr().expect("an address").port();
        let log = Log::default();
        let answer = Arc::new(answer);
        tokio::spawn({
            let log = log.clone();
            async move {
                while let Ok((stream, _)) = listener.accept().await {
                    tokio::spawn(answer_one(stream, answer.clone(), log.clone()));
                }
            }
        });
        let config = ConnectionConfig {
            driver,
            host: "127.0.0.1".to_string(),
            port,
            username: String::new(),
            password: String::new(),
            ..ConnectionConfig::default()
        };
        (config, log)
    }

    pub(crate) fn lines(log: &Log) -> Vec<String> {
        log.lock()
            .expect("the log")
            .iter()
            .map(|received| received.line.clone())
            .collect()
    }

    /// Waits, for no longer than two seconds, until `wanted` has been received.
    pub(crate) async fn wait_for(log: &Log, wanted: impl Fn(&Received) -> bool) {
        for _ in 0..200 {
            if log.lock().expect("the log").iter().any(&wanted) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the request did not come: {:?}", lines(log));
    }

    async fn answer_one<F>(mut stream: TcpStream, answer: Arc<F>, log: Log)
    where
        F: Fn(&Received) -> Option<Answer> + Send + Sync + 'static,
    {
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 4096];
        let received = loop {
            let count = stream.read(&mut buffer).await.unwrap_or(0);
            if count == 0 {
                return;
            }
            bytes.extend_from_slice(&buffer[..count]);
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let Some((head, body)) = text.split_once("\r\n\r\n") else {
                continue;
            };
            let headers: Vec<(String, String)> = head
                .lines()
                .skip(1)
                .filter_map(|line| line.split_once(':'))
                .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_string()))
                .collect();
            let length = headers
                .iter()
                .find(|(name, _)| name == "content-length")
                .and_then(|(_, value)| value.parse::<usize>().ok())
                .unwrap_or(0);
            if body.len() >= length {
                let line = head.lines().next().unwrap_or_default();
                break Received {
                    line: line.trim_end_matches(" HTTP/1.1").to_string(),
                    headers,
                    body: body.to_string(),
                };
            }
        };
        log.lock().expect("the log").push(received.clone());
        let answered = loop {
            if let Some(answered) = answer(&received) {
                break answered;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let mut response = format!(
            "HTTP/1.1 {} Status\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n",
            answered.status,
            answered.body.len()
        );
        for (name, value) in &answered.headers {
            response.push_str(&format!("{name}: {value}\r\n"));
        }
        response.push_str("\r\n");
        let mut response = response.into_bytes();
        response.extend_from_slice(&answered.body);
        // The client may have gone away on purpose, which is not a failure here.
        stream.write_all(&response).await.ok();
    }
}
