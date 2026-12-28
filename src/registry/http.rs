//! Conditional HTTP requests for index files.
//!
//! As in [`crate::install::download`]: certificates are verified, redirects
//! are not followed, the proxy is the one the environment names, and a
//! request says nothing about the user or the machine (a generic
//! `User-Agent`, `Accept`, `Accept-Encoding: gzip` and, to revalidate a
//! cached file, the validator the server gave for it).
//!
//! Connections are [`rsurl`]'s: kept alive in its process-wide pool, and over
//! HTTPS one HTTP/2 connection carries the requests of every thread.

use crate::install::download::USER_AGENT;
use std::io::Read;
use std::time::Duration;

/// How many times a request is tried.
const ATTEMPTS: u32 = 3;

/// What a server said about the version of a file it sent: sent back to ask
/// whether the file changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Validators {
    /// The `ETag` header.
    pub etag: Option<String>,
    /// The `Last-Modified` header.
    pub last_modified: Option<String>,
}

/// The answer to a request.
#[derive(Debug)]
pub enum Reply {
    /// The file (HTTP 200), with any content coding removed.
    Body {
        data: Vec<u8>,
        validators: Validators,
    },
    /// The cached copy is current (HTTP 304).
    NotModified,
    /// There is no such file (HTTP 404, 410 or 451).
    Missing,
}

/// Why an attempt failed.
enum Failure {
    /// Worth another try: the network, or a server in trouble.
    Transient(String),
    Permanent(String),
}

/// Requests `url`, of at most `limit` bytes. With `cached`, the request is
/// conditional: the server may answer that the copy those validators came
/// with is current. Failures of the network and of the server (5xx, 408,
/// 429) are tried again, after a short pause.
pub fn get(url: &str, cached: Option<&Validators>, limit: u64) -> Result<Reply, String> {
    let mut attempt = 1;
    loop {
        match get_once(url, cached, limit) {
            Ok(reply) => return Ok(reply),
            Err(Failure::Transient(_)) if attempt < ATTEMPTS => {
                std::thread::sleep(Duration::from_millis(100 * u64::from(attempt * attempt)));
                attempt += 1;
            }
            Err(Failure::Transient(msg) | Failure::Permanent(msg)) => {
                return Err(format!("cannot download {url}: {msg}"));
            }
        }
    }
}

fn get_once(url: &str, cached: Option<&Validators>, limit: u64) -> Result<Reply, Failure> {
    let transient = |e: &dyn std::fmt::Display| Failure::Transient(e.to_string());
    let mut request = rsurl::Request::get(url)
        .map_err(|e| Failure::Permanent(e.to_string()))?
        .header("User-Agent", USER_AGENT)
        .header("Accept-Encoding", "gzip")
        .decompress(false)
        .follow_redirects(false)
        .proxy_resolver(std::sync::Arc::new(rsurl::net::from_env()));
    // One validator, as cargo sends: the entity tag when there is one.
    match cached {
        Some(Validators {
            etag: Some(etag), ..
        }) => request = request.header("If-None-Match", etag),
        Some(Validators {
            last_modified: Some(date),
            ..
        }) => request = request.header("If-Modified-Since", date),
        _ => {}
    }
    let mut body = request.send_reader().map_err(|e| match e {
        rsurl::Error::InvalidUrl(_) | rsurl::Error::UnsupportedScheme(_) => {
            Failure::Permanent(e.to_string())
        }
        e => transient(&e),
    })?;
    match body.status() {
        200 => {}
        304 if cached.is_some() => return Ok(Reply::NotModified),
        404 | 410 | 451 => return Ok(Reply::Missing),
        status @ (408 | 429 | 500..=599) => {
            return Err(Failure::Transient(format!("HTTP status {status}")));
        }
        status => return Err(Failure::Permanent(format!("HTTP status {status}"))),
    }
    let header = |name: &str| {
        body.header(name)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty() && !v.contains(['\r', '\n']))
    };
    let validators = Validators {
        etag: header("etag"),
        last_modified: header("last-modified"),
    };
    let coding = header("content-encoding").map(|c| c.to_ascii_lowercase());
    let announced: Option<u64> = header("content-length").and_then(|v| v.parse().ok());

    let mut wire = Vec::new();
    (&mut body)
        .take(limit + 1)
        .read_to_end(&mut wire)
        .map_err(|e| transient(&e))?;
    if let Some(announced) = announced
        && wire.len() as u64 != announced
        && wire.len() as u64 <= limit
    {
        return Err(Failure::Transient(format!(
            "connection closed after {} of {announced} bytes",
            wire.len()
        )));
    }
    let data = match coding.as_deref() {
        None | Some("identity") => wire,
        Some("gzip") => {
            let mut data = Vec::new();
            compcol::io::DecoderReader::new(wire.as_slice(), compcol::gzip::Decoder::new())
                .take(limit + 1)
                .read_to_end(&mut data)
                .map_err(|e| Failure::Transient(format!("corrupt gzip body: {e}")))?;
            data
        }
        Some(other) => {
            return Err(Failure::Permanent(format!(
                "unexpected content coding {other:?}"
            )));
        }
    };
    if data.len() as u64 > limit {
        return Err(Failure::Permanent("file is larger than expected".into()));
    }
    Ok(Reply::Body { data, validators })
}
