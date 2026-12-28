//! Downloads over HTTP(S) with [`rsurl`], hashing what is received.
//!
//! Certificates are verified (rsurl's default, against the CA bundle
//! embedded by purecrypto) and redirects are not followed. A request says
//! nothing about the user or the machine: its only headers besides `Host`
//! are a generic `User-Agent`, `Accept` and `Accept-Encoding: identity`.

use purecrypto::hash::{Digest, Sha256};
use std::io::{Read, Write};

/// The `User-Agent` of every request.
pub const USER_AGENT: &str = concat!("ship/", env!("CARGO_PKG_VERSION"));

/// How many times a download is tried.
const ATTEMPTS: u32 = 3;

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

/// Downloads `url` into `sink` and returns the SHA-256 of the body in
/// hexadecimal. `progress` is called with the bytes received so far and the
/// length the server announced. `sink` receives at most `limit` bytes.
///
/// A failed transfer is tried again from the start: `reset` is called first
/// to empty the sink.
pub fn fetch<W: Write>(
    url: &str,
    sink: &mut W,
    limit: u64,
    reset: &mut dyn FnMut(&mut W) -> std::io::Result<()>,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<String, Error> {
    let mut attempt = 1;
    loop {
        match fetch_once(url, sink, limit, progress) {
            Ok(hash) => return Ok(hash),
            Err(Error::Other(_)) if attempt < ATTEMPTS => {
                attempt += 1;
                reset(sink).map_err(|e| Error::Other(e.to_string()))?;
            }
            Err(e) => return Err(e),
        }
    }
}

fn fetch_once<W: Write>(
    url: &str,
    sink: &mut W,
    limit: u64,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<String, Error> {
    let other = |e: &dyn std::fmt::Display| Error::Other(e.to_string());
    let mut request = rsurl::Request::get(url)
        .map_err(|e| other(&e))?
        .header("User-Agent", USER_AGENT)
        .header("Accept-Encoding", "identity")
        .decompress(false)
        .follow_redirects(false);
    // The proxy the environment names (`https_proxy`, `no_proxy`, ...), as
    // rustup and cargo use it. Only when there is one: a request given a
    // resolver does not share connections, even if the answer is "direct".
    if crate::registry::http::proxied(url) {
        request = request.proxy_resolver(std::sync::Arc::new(rsurl::net::from_env()));
    }
    let mut body = request.send_reader().map_err(|e| other(&e))?;
    match body.status() {
        200 => {}
        404 => return Err(Error::NotFound),
        status => return Err(Error::Other(format!("HTTP status {status}"))),
    }
    let total: Option<u64> = body
        .header("content-length")
        .and_then(|v| v.trim().parse().ok());
    let mut hasher = Sha256::new();
    let mut received: u64 = 0;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match body.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(other(&e)),
        };
        received += n as u64;
        if received > limit {
            return Err(Error::Other("file is larger than expected".into()));
        }
        hasher.update(&buf[..n]);
        sink.write_all(&buf[..n]).map_err(|e| other(&e))?;
        progress(received, total);
    }
    if let Some(total) = total
        && received != total
    {
        return Err(Error::Other(format!(
            "connection closed after {received} of {total} bytes"
        )));
    }
    sink.flush().map_err(|e| other(&e))?;
    Ok(hex(hasher.finalize().as_ref()))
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
