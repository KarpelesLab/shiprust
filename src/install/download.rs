//! Downloads over HTTP(S) with [`rsurl`], hashing what is received.
//!
//! Certificates are verified (rsurl's default, against the CA bundle
//! embedded by purecrypto) and redirects are not followed. A request says
//! nothing about the user or the machine: its only headers besides `Host`
//! are a generic `User-Agent`, `Accept` and `Accept-Encoding: identity`
//! (and, to go on with an interrupted transfer, `Range` and `If-Range`).
//!
//! # A network that does not answer
//!
//! As for the registry ([`crate::registry::http`]): an attempt is given up
//! when the connection does not open, or the other side stays silent, for
//! longer than a limit ([`Patience`]: 3 seconds, then 5, 8 and 12), and the
//! download is tried again after a short pause, on another connection. It fails, saying `no
//! answer for 12s`, once as many attempts in a row as there are limits
//! brought nothing; an attempt that brought something starts the count
//! again, so a slow or flaky line gets a large file through in pieces.
//!
//! An interrupted transfer goes on from where it stopped when the server
//! said it serves ranges (`Accept-Ranges: bytes`) and gave the file a
//! validator (`ETag` or `Last-Modified`), which is sent back as `If-Range`:
//! a file that changed meanwhile is then sent whole again. Otherwise it
//! starts again from nothing. Either way what was received is hashed, and
//! the caller compares the hash.

use purecrypto::hash::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The `User-Agent` of every request.
pub const USER_AGENT: &str = concat!("ship/", env!("CARGO_PKG_VERSION"));

/// The most attempts one download gets, however much each brings.
const MAX_ATTEMPTS: u32 = 64;

/// How long a download waits for a server, see the [module](self).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Patience {
    /// How long a connection may take to open and the other side may stay
    /// silent: the limit of the first attempt, then of each attempt that
    /// follows one that brought nothing. A download fails after as many
    /// such attempts in a row as there are limits.
    pub limits: Vec<Duration>,
    /// The pause before the second attempt; it grows with the square of
    /// the attempts made in a row, up to a second.
    pub pause: Duration,
}

impl Default for Patience {
    fn default() -> Patience {
        Patience {
            limits: [3, 5, 8, 12].map(Duration::from_secs).to_vec(),
            pause: Duration::from_millis(100),
        }
    }
}

impl Patience {
    /// The limit of an attempt that follows `failures` attempts in a row
    /// that brought nothing; `None` when that was the last.
    pub fn limit(&self, failures: usize) -> Option<Duration> {
        self.limits.get(failures).copied()
    }

    /// The pause after `failures` attempts in a row that brought nothing.
    pub fn pause_after(&self, failures: usize) -> Duration {
        let n = u32::try_from(failures).unwrap_or(u32::MAX).max(1);
        (self.pause * n.saturating_mul(n)).min(Duration::from_secs(1))
    }
}

/// Whether an error of reading a body is a time limit that passed, by the
/// rules of [`rsurl::Error::is_timeout`] (which has to own the error).
pub fn is_timeout(e: &std::io::Error) -> bool {
    rsurl::Error::from(std::io::Error::from(e.kind())).is_timeout()
}

/// The proxy the environment names for a URL (`https_proxy`, `all_proxy`,
/// `no_proxy`, ... as curl reads them, and as rustup and cargo use them),
/// for [`rsurl::Request::proxy_resolver`].
pub fn environment_proxy() -> Arc<dyn rsurl::net::ProxyResolver> {
    Arc::new(rsurl::net::from_env())
}

/// The connections to one server that requests share.
///
/// rsurl keeps an HTTP/2 connection on which a request ran into its time
/// limit, and gives it to the next one: were the connection dead, every
/// try would wait on it in turn. So a request that got no answer has
/// those that follow it, to the same server, use other connections
/// ([`Connections::abandon`]). The requests under way stay on theirs.
pub struct Connections {
    /// The scheme, host and port.
    server: String,
    /// How many times the connections to that server were abandoned.
    generation: u64,
}

/// [`Connections::generation`] of the servers where it is not 0.
static ABANDONED: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());

impl Connections {
    /// The connections to use for `url`.
    pub fn to(url: &str) -> Connections {
        let path = url.find("://").map_or(0, |i| i + 3);
        let end = url[path..].find(['/', '?', '#']);
        let server = url[..end.map_or(url.len(), |end| path + end)].to_ascii_lowercase();
        let abandoned = ABANDONED.lock().unwrap_or_else(|e| e.into_inner());
        let generation = abandoned.get(&server).copied().unwrap_or(0);
        Connections { server, generation }
    }

    /// Has `request` use them.
    pub fn carry(&self, request: rsurl::Request) -> rsurl::Request {
        match self.generation {
            0 => request,
            n => request.partition(&n.to_string()),
        }
    }

    /// Has no further request use them. Said by several requests that
    /// shared them, it counts once.
    pub fn abandon(&self) {
        let mut abandoned = ABANDONED.lock().unwrap_or_else(|e| e.into_inner());
        let generation = abandoned.entry(self.server.clone()).or_default();
        *generation = (*generation).max(self.generation + 1);
    }
}

/// What to say of a time limit that passed.
pub fn no_answer(limit: Duration) -> String {
    format!("no answer for {limit:?}")
}

/// Why a download failed.
#[derive(Debug)]
pub enum Error {
    /// The server has no such file (HTTP 404).
    NotFound,
    Other(String),
}

impl Error {
    pub fn message(self, url: &str) -> String {
        match self {
            Error::NotFound => format!("cannot download {url}: not found"),
            Error::Other(msg) => format!("cannot download {url}: {msg}"),
        }
    }
}

/// Lowercase hexadecimal.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Why an attempt failed.
enum Failure {
    /// Worth another try.
    Transient(String),
    /// Final.
    Permanent(Error),
}

/// What is known of a transfer across its attempts.
struct Transfer {
    hasher: Sha256,
    /// The bytes written to the sink so far.
    received: u64,
    /// The length of the whole file, when the server said it.
    total: Option<u64>,
    /// What to send as `If-Range` to go on: set when the server serves
    /// ranges and gave the file a validator.
    resume: Option<String>,
}

/// Downloads `url` into `sink` and returns the SHA-256 of the body in
/// hexadecimal. `progress` is called with the bytes received so far and the
/// length the server announced. `sink` receives at most `limit` bytes.
///
/// A failed transfer is tried again (see the [module](self)): from where
/// it stopped when the server allows, else from the start, and then
/// `reset` is called first to empty the sink.
pub fn fetch<W: Write>(
    url: &str,
    sink: &mut W,
    limit: u64,
    reset: &mut dyn FnMut(&mut W) -> std::io::Result<()>,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<String, Error> {
    fetch_with(&Patience::default(), url, sink, limit, reset, progress)
}

/// [`fetch`], with explicit time limits.
pub fn fetch_with<W: Write>(
    patience: &Patience,
    url: &str,
    sink: &mut W,
    limit: u64,
    reset: &mut dyn FnMut(&mut W) -> std::io::Result<()>,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<String, Error> {
    let mut transfer = Transfer {
        hasher: Sha256::new(),
        received: 0,
        total: None,
        resume: None,
    };
    // Attempts in a row that brought nothing.
    let mut failures = 0;
    let mut attempts = 0;
    loop {
        // (No limit at all is one attempt, with the longest default.)
        let wait = patience.limit(failures).unwrap_or(Duration::from_secs(12));
        let before = transfer.received;
        attempts += 1;
        match fetch_once(url, sink, limit, wait, &mut transfer, reset, progress) {
            Ok(()) => return Ok(hex(transfer.hasher.finalize().as_ref())),
            Err(Failure::Permanent(e)) => return Err(e),
            Err(Failure::Transient(msg)) => {
                // An attempt that brought something is not held against
                // the server.
                if transfer.received > before {
                    failures = 0;
                } else {
                    failures += 1;
                }
                if patience.limit(failures).is_none() || attempts >= MAX_ATTEMPTS {
                    let tries = if attempts == 1 { "try" } else { "tries" };
                    return Err(Error::Other(format!("{msg} ({attempts} {tries})")));
                }
                std::thread::sleep(patience.pause_after(failures));
            }
        }
    }
}

/// A response header that can be kept: trimmed, not empty, on one line.
fn header(body: &rsurl::BodyReader, name: &str) -> Option<String> {
    body.header(name)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty() && !v.contains(['\r', '\n']))
}

/// One attempt: asks for the file, or for the rest of it, and appends what
/// comes to the sink.
fn fetch_once<W: Write>(
    url: &str,
    sink: &mut W,
    limit: u64,
    wait: Duration,
    transfer: &mut Transfer,
    reset: &mut dyn FnMut(&mut W) -> std::io::Result<()>,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<(), Failure> {
    let transient = |e: &dyn std::fmt::Display| Failure::Transient(e.to_string());
    let connections = Connections::to(url);
    let local = |e: std::io::Error| Failure::Permanent(Error::Other(format!("cannot write: {e}")));
    let mut request = rsurl::Request::get(url)
        .map_err(|e| Failure::Permanent(Error::Other(e.to_string())))?
        .header("User-Agent", USER_AGENT)
        .header("Accept-Encoding", "identity")
        .decompress(false)
        .follow_redirects(false)
        .connect_timeout(wait)
        .read_timeout(Some(wait))
        .proxy_resolver(environment_proxy());
    let resuming = match &transfer.resume {
        Some(validator) if transfer.received > 0 => {
            request = request
                .header("Range", &format!("bytes={}-", transfer.received))
                .header("If-Range", validator);
            true
        }
        _ => false,
    };
    let mut body = connections
        .carry(request)
        .send_reader()
        .map_err(|e| match e {
            rsurl::Error::InvalidUrl(_) | rsurl::Error::UnsupportedScheme(_) => {
                Failure::Permanent(Error::Other(e.to_string()))
            }
            e if e.is_timeout() => {
                connections.abandon();
                Failure::Transient(no_answer(wait))
            }
            e => transient(&e),
        })?;
    let length: Option<u64> = header(&body, "content-length").and_then(|v| v.parse().ok());
    match body.status() {
        // The rest of the file, from where the last attempt stopped.
        206 if resuming => {
            let range = header(&body, "content-range").unwrap_or_default();
            let expected = format!("bytes {}-", transfer.received);
            if !range.starts_with(&expected) {
                return Err(Failure::Permanent(Error::Other(format!(
                    "unexpected answer to a range request: {range:?}"
                ))));
            }
        }
        // The whole file: the first attempt, or a server that would not go
        // on (the file changed, or it does not do ranges after all).
        200 => {
            if transfer.received > 0 {
                reset(sink).map_err(local)?;
                transfer.hasher = Sha256::new();
                transfer.received = 0;
            }
            transfer.total = length;
            let ranges =
                header(&body, "accept-ranges").is_some_and(|v| v.eq_ignore_ascii_case("bytes"));
            // A weak entity tag cannot be used in `If-Range`.
            let validator = header(&body, "etag")
                .filter(|tag| !tag.starts_with("W/"))
                .or_else(|| header(&body, "last-modified"));
            transfer.resume = if ranges { validator } else { None };
        }
        404 => return Err(Failure::Permanent(Error::NotFound)),
        status @ (408 | 429 | 500..=599) => {
            return Err(Failure::Transient(format!("HTTP status {status}")));
        }
        status => {
            return Err(Failure::Permanent(Error::Other(format!(
                "HTTP status {status}"
            ))));
        }
    }
    let end = length.map(|length| transfer.received + length);
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match body.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if is_timeout(&e) => {
                connections.abandon();
                return Err(Failure::Transient(format!(
                    "{} after {} bytes",
                    no_answer(wait),
                    transfer.received
                )));
            }
            Err(e) => return Err(transient(&e)),
        };
        if transfer.received + n as u64 > limit {
            return Err(Failure::Permanent(Error::Other(
                "file is larger than expected".into(),
            )));
        }
        sink.write_all(&buf[..n]).map_err(local)?;
        transfer.hasher.update(&buf[..n]);
        transfer.received += n as u64;
        progress(transfer.received, transfer.total);
    }
    if let Some(end) = end
        && transfer.received != end
    {
        return Err(Failure::Transient(format!(
            "connection closed after {} of {end} bytes",
            transfer.received
        )));
    }
    sink.flush().map_err(local)?;
    Ok(())
}

/// Downloads a small file into memory.
pub fn fetch_bytes(url: &str, limit: u64) -> Result<(Vec<u8>, String), Error> {
    let mut data = Vec::new();
    let hash = fetch(
        url,
        &mut data,
        limit,
        &mut |data| {
            data.clear();
            Ok(())
        },
        &mut |_, _| {},
    )?;
    Ok((data, hash))
}
