//! The smart protocol over HTTP(S), for fetching.
//!
//! `puregit` has an HTTP transport of its own (its `http` feature). Ship
//! does not use it, for what it cannot do (as of 0.0.4): it has no time
//! limits but rsurl's defaults and does not try a failed request again, it
//! ignores the proxy of the environment, it does not say who asks
//! (`User-Agent: ship/...`), and it always lists every reference of the
//! remote. This one is built from `puregit`'s protocol pieces and ship's
//! HTTP client, behind the same [`Transport`] trait:
//!
//! - Discovery is `GET <url>/info/refs?service=git-upload-pack`, offering
//!   protocol v2. Redirects of that request are followed (a renamed
//!   repository), never from https to http, and what follows goes to where
//!   it led.
//! - With protocol v2, the references are listed with `ls-refs`, limited to
//!   the prefixes the caller needs (a repository can have hundreds of
//!   thousands of them), and objects come from the `fetch` command.
//! - Otherwise (protocol v0/v1) the answer to discovery is the list of all
//!   references, and objects come from `POST <url>/git-upload-pack`.
//!
//! As for the rest of ship's downloads: certificates are verified, the
//! proxy is the one the environment names, failures of the network and of
//! the server are tried again, and a request says nothing about the user
//! (a generic `User-Agent`). A dumb HTTP server (plain files) is not
//! supported.
//!
//! A server that answers 401 and takes a password (`Basic`) is asked again
//! with the user's credentials ([`super::credentials`]), once; what follows
//! carries them from the start. They are for the server that asked: a
//! redirect to another one leaves them behind.
//!
//! No request waits long for nothing: an attempt is given up when the
//! connection does not open within a limit (3 seconds, then 5 and 8), or
//! when the server stays silent for ten times as long (a server may take
//! a while to put a pack together, but not minutes without a byte), and
//! is made again; after the third the fetch fails, saying `no answer for
//! 80s`.

use super::credentials::{self, Login, Place};
use crate::install::download::{self, USER_AGENT};
use puregit::oid::HashAlgo;
use puregit::protocol::pktline::{self, Packet};
use puregit::protocol::{Capabilities, FetchRequest, RefAdvertisement, v2};
use puregit::transport::{Service, Transport};
use puregit::{Error, Result};
use std::io::Read;
use std::time::Duration;

/// How long a connection may take to open, attempt after attempt: as many
/// attempts as limits.
const CONNECT_LIMITS: [Duration; 3] = [
    Duration::from_secs(3),
    Duration::from_secs(5),
    Duration::from_secs(8),
];
/// How many times longer than its connection limit an attempt waits for a
/// server that says nothing.
const SILENCE_FACTOR: u32 = 10;
/// How many redirects of the discovery request are followed.
const MAX_REDIRECTS: usize = 5;
/// The most a list of references may weigh.
pub(super) const MAX_REFS: u64 = 512 << 20;
/// The most a packfile may weigh. It is held in memory.
pub(super) const MAX_PACK: u64 = 4 << 30;

/// A repository reached over HTTP(S).
pub(super) struct SmartHttp {
    /// The URL of the repository, without a trailing `/`: the one given,
    /// then the one discovery was redirected to.
    base: String,
    /// The references to list, as `ls-refs` prefixes (`HEAD`,
    /// `refs/heads/`): the others are of no use to the caller.
    prefixes: Vec<String>,
    algo: HashAlgo,
    /// The capability lines of a protocol v2 server, once discovered.
    v2: Option<Vec<String>>,
    /// The user name the URL had, and what the server is given since it
    /// asked.
    user: Option<String>,
    login: Option<Login>,
    /// The password the URL had, until it is asked for.
    password: Option<String>,
    /// Where else credentials come from.
    pub(super) find: fn(&str, Option<&str>) -> Option<Login>,
}

impl SmartHttp {
    /// A transport for the repository at `url` (`http://` or `https://`).
    pub(super) fn new(url: &str, prefixes: &[String]) -> SmartHttp {
        // (A URL whose user name makes no sense fails as it is.)
        let (url, user, password) =
            credentials::split_user(url).unwrap_or_else(|| (url.to_string(), None, None));
        let base = match url.split_once("://") {
            Some((scheme, rest)) => format!("{}://{rest}", scheme.to_ascii_lowercase()),
            None => url,
        };
        SmartHttp {
            base: base.trim_end_matches('/').to_string(),
            prefixes: prefixes.to_vec(),
            algo: HashAlgo::Sha1,
            v2: None,
            user,
            login: None,
            password,
            find: credentials::find,
        }
    }

    /// Goes on at `base`, where the server redirected to. Another server
    /// gets nothing of what was meant for this one.
    fn move_to(&mut self, base: &str) {
        let (new, old) = (Place::of(base), Place::of(&self.base));
        if !matches!((new, old), (Some(new), Some(old)) if new.same_server(&old)) {
            (self.user, self.password, self.login) = (None, None, None);
        }
        self.base = base.trim_end_matches('/').to_string();
    }

    /// Sends a request. When the server asks for a password, sends it again
    /// with one, if there is any it was not given yet.
    fn send(
        &mut self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        limit: u64,
    ) -> Result<Reply> {
        let reply = request(method, url, headers, body, self.login.as_ref(), limit)?;
        if reply.status != 401 || !reply.takes_password || self.login.is_some() {
            return Ok(reply);
        }
        let login = match self.password.take() {
            Some(password) => Some(Login {
                user: self.user.clone().unwrap_or_default(),
                password,
            }),
            None => (self.find)(&self.base, self.user.as_deref()),
        };
        if login.is_none() {
            return Ok(reply);
        }
        self.login = login;
        request(method, url, headers, body, self.login.as_ref(), limit)
    }

    /// The capabilities to send with a v2 command.
    fn command_capabilities(&self, server: &[String]) -> Vec<String> {
        let mut caps = vec![format!("agent={USER_AGENT}")];
        if server.iter().any(|cap| cap.starts_with("object-format=")) {
            caps.push(format!("object-format={}", self.algo.name()));
        }
        caps
    }

    fn post(&mut self, body: Vec<u8>, v2: bool, limit: u64) -> Result<Vec<u8>> {
        let url = format!("{}/git-upload-pack", self.base);
        let mut headers = vec![
            ("Content-Type", "application/x-git-upload-pack-request"),
            ("Accept", "application/x-git-upload-pack-result"),
        ];
        if v2 {
            headers.push(("Git-Protocol", "version=2"));
        }
        let reply = self.send("POST", &url, &headers, Some(&body), limit)?;
        match reply.status {
            200 => Ok(reply.body),
            status => Err(Error::Protocol(format!("{url} returned HTTP {status}"))),
        }
    }

    /// The references of a protocol v2 server.
    fn ls_refs(&mut self, server: &[String]) -> Result<RefAdvertisement> {
        let mut args = vec!["peel".to_string(), "symrefs".to_string()];
        args.extend(self.prefixes.iter().map(|p| format!("ref-prefix {p}")));
        let command = v2::encode_command("ls-refs", &self.command_capabilities(server), &args)?;
        let body = self.post(command, true, MAX_REFS)?;
        let refs = v2::parse_ls_refs_response(self.algo, &pktline::decode_all(&body)?)?;

        // What the `fetch` command can do, under the names the older
        // protocol gives it. The pack comes in side-band packets always.
        let features = server.iter().find_map(|cap| cap.strip_prefix("fetch="));
        let mut capabilities = Capabilities::new();
        for flag in ["ofs-delta", "thin-pack", "no-progress"] {
            capabilities.add_flag(flag);
        }
        if features.is_some_and(|f| f.split(' ').any(|feature| feature == "shallow")) {
            capabilities.add_flag("shallow");
        }
        Ok(RefAdvertisement {
            refs,
            capabilities,
            object_format: self.algo,
        })
    }
}

impl Transport for SmartHttp {
    fn discover(&mut self, service: Service) -> Result<RefAdvertisement> {
        if service != Service::UploadPack {
            return Err(Error::Unsupported("ship only fetches".into()));
        }
        let headers = [("Accept", "*/*"), ("Git-Protocol", "version=2")];
        let suffix = "/info/refs?service=git-upload-pack";
        let mut hops = 0;
        let body = loop {
            let url = format!("{}{suffix}", self.base);
            let reply = self.send("GET", &url, &headers, None, MAX_REFS)?;
            match (reply.status, reply.location) {
                (200, _) => break reply.body,
                (301 | 302 | 303 | 307 | 308, Some(to)) if hops < MAX_REDIRECTS => {
                    hops += 1;
                    let downgrade =
                        self.base.starts_with("https://") && !to.starts_with("https://");
                    match to.strip_suffix(suffix) {
                        Some(base) if !downgrade && is_http_url(base) => {
                            self.move_to(base);
                        }
                        _ => {
                            return Err(Error::Protocol(format!(
                                "{url} redirects to {to}, which ship does not follow"
                            )));
                        }
                    }
                }
                (status, _) => {
                    return Err(Error::Protocol(format!("{url} returned HTTP {status}")));
                }
            }
        };

        let not_smart = || {
            Error::Unsupported(format!(
                "{} is not a smart git server (dumb HTTP is not supported)",
                self.base
            ))
        };
        let packets = pktline::decode_all(&body).map_err(|_| not_smart())?;
        // `# service=git-upload-pack`, then a flush: always before a list of
        // references, and before the v2 greeting on some servers only.
        let mut start = 0;
        if matches!(packets.first(), Some(Packet::Data(d)) if d.starts_with(b"# service=")) {
            start = 1;
            if packets.get(1) == Some(&Packet::Flush) {
                start = 2;
            }
        }
        let rest = &packets[start..];
        if matches!(rest.first(), Some(Packet::Data(d)) if d.starts_with(b"version 2")) {
            let server = v2::parse_capability_advertisement(rest)?;
            let format = server.iter().find_map(|c| c.strip_prefix("object-format="));
            self.algo = match format {
                Some("sha256") => HashAlgo::Sha256,
                _ => HashAlgo::Sha1,
            };
            let advert = self.ls_refs(&server)?;
            self.v2 = Some(server);
            return Ok(advert);
        }
        if start == 0 {
            return Err(not_smart());
        }
        self.v2 = None;
        let advert = RefAdvertisement::parse(self.algo, rest)?;
        self.algo = advert.object_format;
        Ok(advert)
    }

    /// Sends an upload-pack request (as `FetchRequest::encode` writes it)
    /// and returns the answer as the server sent it: `super::remote` reads
    /// both the old shape and the sections of protocol v2.
    fn exchange(&mut self, service: Service, request: &[u8]) -> Result<Vec<u8>> {
        if service != Service::UploadPack {
            return Err(Error::Unsupported("ship only fetches".into()));
        }
        let Some(server) = self.v2.clone() else {
            return self.post(request.to_vec(), false, MAX_PACK);
        };
        // The same request as a v2 `fetch` command.
        let asked = FetchRequest::parse(self.algo, &pktline::decode_all(request)?)?;
        let mut args = Vec::new();
        args.extend(asked.wants.iter().map(|id| format!("want {id}")));
        args.extend(asked.haves.iter().map(|id| format!("have {id}")));
        args.extend(asked.shallows.iter().map(|id| format!("shallow {id}")));
        if let Some(depth) = asked.deepen {
            args.push(format!("deepen {depth}"));
        }
        for flag in ["thin-pack", "no-progress", "ofs-delta"] {
            if asked.capabilities.has(flag) {
                args.push(flag.to_string());
            }
        }
        args.push("done".to_string());
        let command = v2::encode_command("fetch", &self.command_capabilities(&server), &args)?;
        self.post(command, true, MAX_PACK)
    }
}

fn is_http_url(url: &str) -> bool {
    (url.starts_with("https://") || url.starts_with("http://"))
        && !url.bytes().any(|b| b.is_ascii_control() || b == b' ')
}

/// The answer to a request.
struct Reply {
    status: u16,
    /// The `Location` header.
    location: Option<String>,
    /// Whether the server asks for a user name and a password: a
    /// `WWW-Authenticate` header that says `Basic`, or none at all.
    takes_password: bool,
    body: Vec<u8>,
}

/// Why an attempt failed.
enum Failure {
    /// Worth another try: the network, or a server in trouble.
    Transient(String),
    Permanent(String),
}

/// Sends a request, with a body of at most `limit` bytes back. Failures of
/// the network and of the server (5xx, 408, 429) are tried again after a
/// short pause: fetching changes nothing on the server.
fn request(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    login: Option<&Login>,
    limit: u64,
) -> Result<Reply> {
    request_within(&CONNECT_LIMITS, method, url, headers, body, login, limit)
}

/// [`request`], with explicit connection limits: one attempt for each.
fn request_within(
    limits: &[Duration],
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    login: Option<&Login>,
    limit: u64,
) -> Result<Reply> {
    let mut last = String::from("not tried");
    for (attempt, connect) in (1u32..).zip(limits) {
        if attempt > 1 {
            let pause = 100 * u64::from((attempt - 1) * (attempt - 1));
            std::thread::sleep(Duration::from_millis(pause));
        }
        match request_once(*connect, method, url, headers, body, login, limit) {
            Ok(reply) => return Ok(reply),
            Err(Failure::Transient(e)) => last = e,
            Err(Failure::Permanent(e)) => return Err(Error::Io(format!("{url}: {e}"))),
        }
    }
    let tries = if limits.len() == 1 { "try" } else { "tries" };
    Err(Error::Io(format!(
        "{url}: {last} ({} {tries})",
        limits.len()
    )))
}

fn request_once(
    connect: Duration,
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    login: Option<&Login>,
    limit: u64,
) -> std::result::Result<Reply, Failure> {
    let transient = |e: &dyn std::fmt::Display| Failure::Transient(e.to_string());
    let connections = download::Connections::to(url);
    let silence = connect * SILENCE_FACTOR;
    // A limit that passed while connecting is the shorter one; rsurl does
    // not say which it was, so the time tells.
    let started = std::time::Instant::now();
    let timed_out = |started: std::time::Instant| {
        let limit = if started.elapsed() < silence {
            connect
        } else {
            silence
        };
        connections.abandon();
        Failure::Transient(download::no_answer(limit))
    };
    let mut request = rsurl::Request::new(method, url)
        .map_err(|e| Failure::Permanent(e.to_string()))?
        .header("User-Agent", USER_AGENT)
        .header("Accept-Encoding", "identity")
        .decompress(false)
        .follow_redirects(false)
        .connect_timeout(connect)
        .read_timeout(Some(silence))
        .proxy_resolver(download::environment_proxy());
    for (name, value) in headers {
        request = request.header(name, value);
    }
    if let Some(login) = login {
        request = request.basic_auth(&login.user, &login.password);
    }
    if let Some(body) = body {
        request = request.body(body);
    }
    let mut reader = connections
        .carry(request)
        .send_reader()
        .map_err(|e| match e {
            rsurl::Error::InvalidUrl(_) | rsurl::Error::UnsupportedScheme(_) => {
                Failure::Permanent(e.to_string())
            }
            e if e.is_timeout() => timed_out(started),
            e => transient(&e),
        })?;
    let status = reader.status();
    if matches!(status, 408 | 429 | 500..=599) {
        return Err(Failure::Transient(format!("HTTP status {status}")));
    }
    let header = |name: &str| reader.header(name).map(|v| v.trim().to_string());
    let mut challenges = reader
        .head()
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("www-authenticate"))
        .map(|(_, value)| value.to_ascii_lowercase())
        .peekable();
    let takes_password =
        challenges.peek().is_none() || challenges.any(|value| value.contains("basic"));
    let location = header("location").filter(|v| !v.is_empty());
    let announced: Option<u64> = header("content-length").and_then(|v| v.parse().ok());
    if let Some(coding) = header("content-encoding")
        && !coding.eq_ignore_ascii_case("identity")
    {
        return Err(Failure::Permanent(format!(
            "unexpected content coding {coding:?}"
        )));
    }
    let mut data = Vec::new();
    (&mut reader)
        .take(limit + 1)
        .read_to_end(&mut data)
        .map_err(|e| match e {
            e if download::is_timeout(&e) => {
                connections.abandon();
                Failure::Transient(format!(
                    "{} after {} bytes",
                    download::no_answer(silence),
                    data.len()
                ))
            }
            e => transient(&e),
        })?;
    if data.len() as u64 > limit {
        return Err(Failure::Permanent(
            "the answer is larger than expected".into(),
        ));
    }
    if let Some(announced) = announced
        && data.len() as u64 != announced
    {
        return Err(Failure::Transient(format!(
            "connection closed after {} of {announced} bytes",
            data.len()
        )));
    }
    Ok(Reply {
        status,
        location,
        takes_password,
        body: data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::Instant;

    /// A server that takes connections and never answers is given up
    /// after the limits, not after rsurl's defaults.
    #[test]
    fn a_silent_server_is_given_up() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/repo/info/refs", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let mut kept = Vec::new();
            for (number, stream) in listener.incoming().enumerate() {
                let Ok(mut stream) = stream else { continue };
                // The third answers half of what it announces, then stops.
                if number == 2 {
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nhalf");
                }
                kept.push(stream);
            }
        });
        let limits = [Duration::from_millis(30), Duration::from_millis(50)];
        let started = Instant::now();
        let Err(err) = request_within(&limits, "GET", &url, &[], None, None, 1 << 20) else {
            panic!("a silent server answered");
        };
        let err = err.to_string();
        // Ten times the connection limit of the last attempt.
        assert!(err.contains("no answer for 500ms (2 tries)"), "{err}");
        let Err(err) = request_within(&limits[..1], "GET", &url, &[], None, None, 1 << 20) else {
            panic!("half an answer was taken for one");
        };
        let err = err.to_string();
        assert!(
            err.contains("no answer for 300ms after 4 bytes (1 try)"),
            "{err}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "{:?}",
            started.elapsed()
        );
    }
}
