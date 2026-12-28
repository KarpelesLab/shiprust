//! The registry's HTTP requests: index files (conditional) and crate files.
//!
//! As in [`crate::install::download`]: certificates are verified, redirects
//! are not followed, the proxy is the one the environment names, and a
//! request says nothing about the user or the machine (a generic
//! `User-Agent`, `Accept`, `Accept-Encoding` and, to revalidate a cached
//! file, the validator the server gave for it).
//!
//! # Connections
//!
//! Connections are [`rsurl`]'s. What it does with them was measured (rsurl
//! 0.1.24, see `real_network_timings` in the tests), not assumed:
//!
//! - Without a proxy, the requests of every thread share rsurl's pooled
//!   connection to a host (HTTP/2 over HTTPS): a request costs one round
//!   trip. This holds only for a request that was given no proxy resolver:
//!   one that has a resolver gets a connection of its own, even when the
//!   resolver answers "no proxy". So the proxy is resolved here
//!   ([`proxied`]), and rsurl is told about it only when there is one.
//! - Through a proxy, rsurl opens a new connection for every request: a TCP
//!   connection to the proxy, a `CONNECT` tunnel, a TLS handshake. Nothing
//!   is kept alive or shared, and the body is read whole before the answer
//!   is handed over (so the progress of a download is all or nothing).
//!   Hundreds of tunnels in a few seconds are more than some proxies take:
//!   see [`PROXY_CONNECTIONS`].
//!
//! # Time limits
//!
//! An attempt is abandoned when the TCP connection takes longer than a
//! limit to open, or when the other side stays silent for that long at any
//! point: the proxy's answer to `CONNECT`, the TLS handshake, the response
//! head, between two parts of the body. These are rsurl's two timeouts
//! (`connect_timeout`, `read_timeout`); it has none per phase, and none is
//! needed: a limit on silence does not depend on how large the file is.
//!
//! The limit starts at 3 seconds ([`Timeouts`]). An answer that is coming
//! arrives within a second, and a connection that stalled does not wake
//! up, so it is given up after a few seconds and the request is made again
//! on a new connection, after a short pause.
//!
//! What is tried again: failures of the network (including the time
//! limits), a body that ends early or does not decompress, and the statuses
//! 408, 429 and 5xx. Anything else is final. A request has a patience, 28
//! seconds, which is the sum of the limits: a failed attempt uses a quarter
//! of it, or, when it failed by silence, the time it waited. So a request
//! fails after four refusals, or after 28 seconds of silence in all.
//!
//! # A network in trouble
//!
//! An attempt that got no answer at all says something about the network,
//! not about one file, and what it says is shared by all the requests of a
//! [`Client`] ([`Pace`]). After such an attempt (once for those that were
//! running together):
//!
//! - Fewer requests run at once: half as many, down to one; one more after
//!   as many answers in a row as run at once.
//! - No attempt starts for a moment: until a second after the start of the
//!   one that failed, then twice as long each time, up to 8 seconds, until
//!   something answers. What does not answer is not helped by being asked
//!   more.
//! - The limit of the attempts that follow is the next longer one (5, 8,
//!   then 12 seconds): the network may just be that slow. It comes down
//!   again with answers that would have fitted in the shorter one, and it
//!   never goes more than one above what an answer needed: a registry that
//!   answered within 3 seconds is not waited for 12.
//!
//! When [`GIVE_UP_AFTER`] attempts in a row got no answer, over as long as
//! the patience of a request, the registry is taken to be unreachable: the
//! requests under way stop at their next attempt and those that follow fail
//! at once, for the rest of the command. A registry that never answered
//! costs about half a minute, not half a minute per request.
//!
//! One that did answer earlier in the command gets three times the
//! patience (84 seconds, for the requests as well): it is there, and what
//! is in the way may pass. The case this was measured on is the second one
//! under "Connections": a proxy that accepts some 200 tunnels to a host
//! within a minute and leaves the following ones unanswered until that
//! minute is over. The requests after the 200th then wait for it, a few
//! attempts in all, instead of failing; that minute cannot be saved here,
//! only by connections that are kept (which curl does through the same
//! proxy: the same 311 files in 2.5 s, on one tunnel).

use crate::install::download::{USER_AGENT, hex};
use purecrypto::hash::{Digest, Sha256};
use rsurl::net::{ProxyChoice, ProxyResolver};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// After this many attempts in a row without any answer (and the patience
/// of a request), requests fail without being tried: the
/// registry or the network is down, and the other few hundred requests of
/// a resolution would each take half a minute to say so.
pub const GIVE_UP_AFTER: u32 = 8;

/// How many times the patience a registry that answered before gets.
const PATIENCE_ONCE_ANSWERED: u32 = 3;

/// How many requests run at once, by default, through a proxy.
///
/// Every request is then a new tunnel (see the [module](self)), and what
/// runs at once is how many tunnels are being opened at once. Half the
/// usual number costs little (a request takes 80 ms: a hundred a second
/// all the same) and asks less of the proxy. It does not avoid the limit
/// described in the module documentation: that one was reached after the
/// same number of tunnels at 1, 4, 8, 16 and 32 at a time.
pub const PROXY_CONNECTIONS: usize = 8;

/// The time limits of a request, see the [module documentation](self).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Timeouts {
    /// How long a connection may take to open, and how long the other side
    /// may stay silent: the first is the limit of an attempt, the next ones
    /// are for when attempts get no answer. Their sum is the patience of a
    /// request, and there are as many as failures a request takes.
    pub limits: Vec<Duration>,
    /// The pause before the second attempt of a request; it grows with the
    /// square of the attempts made, up to a second.
    pub pause: Duration,
    /// How long no attempt starts after the start of one that got no
    /// answer; twice as long each time, up to eight times, until something
    /// answers.
    pub rest: Duration,
}

impl Default for Timeouts {
    fn default() -> Timeouts {
        Timeouts {
            limits: [3, 5, 8, 12].map(Duration::from_secs).to_vec(),
            pause: Duration::from_millis(100),
            rest: Duration::from_secs(1),
        }
    }
}

/// What a server said about the version of a file it sent: sent back to ask
/// whether the file changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Validators {
    /// The `ETag` header.
    pub etag: Option<String>,
    /// The `Last-Modified` header.
    pub last_modified: Option<String>,
}

/// The answer to a request for an index file.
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
    /// Worth another try. `answered`: the server did answer (a status, or
    /// part of a body), which says the network works. `silent`: what failed
    /// is that a time limit passed.
    Transient {
        msg: String,
        answered: bool,
        silent: bool,
    },
    Permanent(String),
}

impl Failure {
    /// The network failed, or the server went silent.
    fn network(e: &dyn std::fmt::Display) -> Failure {
        Failure::Transient {
            msg: e.to_string(),
            answered: false,
            silent: false,
        }
    }

    /// Nothing came for `limit`; `after`: how far the answer had got.
    fn silence(limit: Duration, after: &str, answered: bool) -> Failure {
        Failure::Transient {
            msg: format!("no answer for {limit:?}{after}"),
            answered,
            silent: true,
        }
    }

    /// The server answered something that may be different next time.
    fn server(msg: String) -> Failure {
        Failure::Transient {
            msg,
            answered: true,
            silent: false,
        }
    }
}

/// What a response without a body means.
enum Head {
    /// HTTP 200: the body follows.
    Body,
    NotModified,
    Missing,
}

/// One attempt at a request, as the tests see it.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone)]
pub struct Report {
    pub url: String,
    /// 1 for the first attempt.
    pub attempt: u32,
    pub started: Instant,
    /// When rsurl handed over the response head, from `started`.
    pub head: Option<Duration>,
    /// When the attempt ended, from `started`.
    pub total: Duration,
    /// The bytes of the body, as received.
    pub bytes: u64,
    pub status: Option<u16>,
    pub error: Option<String>,
    /// rsurl's trace of the connection (the lines that are not headers),
    /// each with the time it was written at, from `started`.
    pub trace: Vec<(Duration, String)>,
}

/// Receives the [`Report`] of every attempt.
#[cfg(test)]
pub type Observer = Arc<dyn Fn(&Report) + Send + Sync>;

/// How many attempts run at once, and whether any is worth making: see
/// "A network in trouble" in the [module documentation](self).
struct Pace {
    state: Mutex<PaceState>,
    /// Signalled when an attempt ends.
    freed: Condvar,
    /// The most attempts at once.
    most: usize,
    /// The limits of [`Timeouts`], and their sum.
    limits: Vec<Duration>,
    patience: Duration,
    /// The first rest, see [`Timeouts::rest`].
    rest: Duration,
}

/// A place taken with [`Pace::enter`].
struct Place {
    /// How long the attempt may wait.
    limit: Duration,
    epoch: u64,
}

struct PaceState {
    /// The attempts under way.
    active: usize,
    /// How many may be, now.
    limit: usize,
    /// Which of the limits attempts get.
    level: usize,
    /// Counts the times `limit` was lowered and `level` raised: attempts
    /// that were running together do it once.
    epoch: u64,
    /// Answers since `limit` last changed.
    answers: usize,
    /// Attempts without an answer since the last answer, and when the
    /// first of them started.
    unanswered: u32,
    since: Option<Instant>,
    /// The longest limit an answer needed so far (as an index), if
    /// anything ever answered.
    needed: Option<usize>,
    /// No attempt starts before this time, and how long the last rest was.
    rest_until: Option<Instant>,
    rest: Duration,
    /// Nothing answers: no more attempts.
    down: bool,
}

impl Pace {
    fn new(most: usize, timeouts: Timeouts) -> Pace {
        let limits = timeouts.limits;
        let most = most.max(1);
        Pace {
            state: Mutex::new(PaceState {
                active: 0,
                limit: most,
                level: 0,
                epoch: 0,
                answers: 0,
                unanswered: 0,
                since: None,
                needed: None,
                rest_until: None,
                rest: Duration::ZERO,
                down: false,
            }),
            freed: Condvar::new(),
            most,
            patience: limits.iter().sum(),
            limits,
            rest: timeouts.rest,
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, PaceState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// How much silence is taken, from a request and from the registry.
    fn patience(&self) -> Duration {
        self.patience_of(&self.state())
    }

    fn patience_of(&self, state: &PaceState) -> Duration {
        if state.needed.is_some() {
            self.patience * PATIENCE_ONCE_ANSWERED
        } else {
            self.patience
        }
    }

    /// Waits for a place and takes it; `None` when no attempt is to be
    /// made any more. The place is given back with [`Pace::leave`].
    fn enter(&self) -> Option<Place> {
        let mut state = self.state();
        loop {
            if state.down {
                return None;
            }
            let rest = state
                .rest_until
                .map(|until| until.saturating_duration_since(Instant::now()));
            state = match rest {
                Some(rest) if !rest.is_zero() => {
                    let waited = self.freed.wait_timeout(state, rest);
                    waited.unwrap_or_else(|e| e.into_inner()).0
                }
                _ if state.active >= state.limit => {
                    self.freed.wait(state).unwrap_or_else(|e| e.into_inner())
                }
                _ => break,
            };
        }
        state.active += 1;
        Some(Place {
            limit: self.limits[state.level],
            epoch: state.epoch,
        })
    }

    /// Ends an attempt that started at `started`. `answered`: how long the
    /// other side took to say anything, if it did.
    fn leave(&self, place: &Place, started: Instant, answered: Option<Duration>) {
        let mut state = self.state();
        state.active -= 1;
        if let Some(took) = answered {
            let needed = self.limits.iter().position(|limit| took < *limit);
            let needed = needed.unwrap_or(self.limits.len() - 1);
            state.needed = Some(state.needed.map_or(needed, |n| n.max(needed)));
            state.unanswered = 0;
            state.since = None;
            state.rest_until = None;
            state.rest = Duration::ZERO;
            state.answers += 1;
            if state.answers >= state.limit && state.limit < self.most {
                state.limit += 1;
                state.answers = 0;
            }
            if state.level > 0 && took < self.limits[state.level - 1] {
                state.level -= 1;
            }
        } else {
            state.unanswered += 1;
            let since = state.since.map_or(started, |since| since.min(started));
            state.since = Some(since);
            let patience = self.patience_of(&state);
            if state.unanswered >= GIVE_UP_AFTER && since.elapsed() >= patience {
                state.down = true;
            }
            if place.epoch == state.epoch {
                state.rest = (state.rest * 2).clamp(self.rest, self.rest * 8);
                state.rest_until = Some(started + state.rest);
                state.epoch += 1;
                state.limit = (state.limit / 2).max(1);
                let highest = state.needed.map_or(usize::MAX, |needed| needed + 1);
                state.level = (state.level + 1).min(highest).min(self.limits.len() - 1);
                state.answers = 0;
            }
        }
        drop(state);
        self.freed.notify_all();
    }
}

/// Makes the requests of one [`super::Registry`].
pub struct Client {
    /// The pause before the second attempt of a request.
    pause: Duration,
    resolver: Arc<dyn ProxyResolver>,
    pace: Pace,
    /// How many attempts were made after a failed one.
    retries: AtomicU64,
    /// The token of a registry that asks for one (`auth-required`), sent
    /// as `Authorization` with every request once it is set.
    token: std::sync::OnceLock<String>,
    /// Told about every attempt; requests are then traced.
    #[cfg(test)]
    pub observer: Option<Observer>,
    /// The proxy to use, whatever the environment says.
    #[cfg(test)]
    pub proxy: Option<String>,
}

impl Client {
    /// A client that makes at most `connections` requests at once.
    pub fn new(mut timeouts: Timeouts, connections: usize) -> Client {
        if timeouts.limits.is_empty() {
            timeouts.limits = Timeouts::default().limits;
        }
        Client {
            pause: timeouts.pause,
            resolver: Arc::new(rsurl::net::from_env()),
            pace: Pace::new(connections, timeouts),
            retries: AtomicU64::new(0),
            token: std::sync::OnceLock::new(),
            #[cfg(test)]
            observer: None,
            #[cfg(test)]
            proxy: None,
        }
    }

    /// How many attempts were made after a failed one.
    pub fn retries(&self) -> u64 {
        self.retries.load(Ordering::Relaxed)
    }

    /// Has every request from now on carry `token` in `Authorization`:
    /// for a registry whose `config.json` says `auth-required`. The first
    /// token given stays.
    pub fn authorize(&self, token: String) {
        let _ = self.token.set(token);
    }

    /// Whether [`Client::authorize`] was called.
    pub fn authorized(&self) -> bool {
        self.token.get().is_some()
    }

    /// Whether requests for `url` go through a proxy.
    fn proxied(&self, url: &str) -> bool {
        rsurl::Url::parse(url)
            .is_ok_and(|url| matches!(self.resolver.resolve(&url), ProxyChoice::Proxy(_)))
    }

    /// Requests the index file at `url`, of at most `limit` bytes. With
    /// `cached`, the request is conditional: the server may answer that the
    /// copy those validators came with is current.
    pub fn get(&self, url: &str, cached: Option<&Validators>, limit: u64) -> Result<Reply, String> {
        let mut found = None;
        let head = self.request(url, cached, "gzip", &mut |body, received| {
            let header = |name: &str| header(body, name);
            let validators = Validators {
                etag: header("etag"),
                last_modified: header("last-modified"),
            };
            let coding = header("content-encoding").map(|c| c.to_ascii_lowercase());
            let mut wire = Vec::new();
            read_body(body, limit, received, &mut |part| {
                wire.extend_from_slice(part);
                Ok(())
            })?;
            let data = match coding.as_deref() {
                None | Some("identity") => wire,
                Some("gzip") => {
                    let mut data = Vec::new();
                    compcol::io::DecoderReader::new(wire.as_slice(), compcol::gzip::Decoder::new())
                        .take(limit + 1)
                        .read_to_end(&mut data)
                        .map_err(|e| Failure::server(format!("corrupt gzip body: {e}")))?;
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
            found = Some(Reply::Body { data, validators });
            Ok(())
        })?;
        Ok(match head {
            Head::NotModified => Reply::NotModified,
            Head::Missing => Reply::Missing,
            // The closure ran, and succeeded.
            Head::Body => found.ok_or_else(|| format!("cannot download {url}: no body"))?,
        })
    }

    /// Downloads the crate file at `url` into `sink`, of at most `limit`
    /// bytes, and returns the SHA-256 of what was received, in hexadecimal;
    /// `None` when the server has no such file. `progress` is told how many
    /// bytes arrived so far. A failed transfer starts again from nothing:
    /// `reset` empties the sink first.
    pub fn download<W: Write>(
        &self,
        url: &str,
        sink: &mut W,
        limit: u64,
        reset: &mut dyn FnMut(&mut W) -> std::io::Result<()>,
        progress: &mut dyn FnMut(u64),
    ) -> Result<Option<String>, String> {
        let mut hash = None;
        let mut used = false;
        let head = self.request(url, None, "identity", &mut |body, received| {
            let local = |e: std::io::Error| Failure::Permanent(format!("cannot write: {e}"));
            if std::mem::replace(&mut used, true) {
                reset(sink).map_err(local)?;
            }
            let mut hasher = Sha256::new();
            let mut written = Ok(());
            let mut so_far = 0u64;
            progress(0);
            let read = read_body(body, limit, received, &mut |part| {
                hasher.update(part);
                written = sink.write_all(part);
                so_far += part.len() as u64;
                progress(so_far);
                // What stopped the transfer is told apart below.
                written.as_ref().map(|_| ()).map_err(|_| ())
            });
            written.map_err(local)?;
            read?;
            sink.flush().map_err(local)?;
            hash = Some(hex(hasher.finalize().as_ref()));
            Ok(())
        })?;
        Ok(match head {
            Head::Body => hash,
            Head::Missing | Head::NotModified => None,
        })
    }

    /// Makes a request until an attempt succeeds, a failure is final or the
    /// attempts are used up. `body` reads the body of a 200 response; it is
    /// given the count of bytes received to keep.
    fn request(
        &self,
        url: &str,
        cached: Option<&Validators>,
        coding: &str,
        body: &mut dyn FnMut(&mut rsurl::BodyReader, &mut u64) -> Result<(), Failure>,
    ) -> Result<Head, String> {
        let tries = |n: u32| format!("{n} {}", if n == 1 { "try" } else { "tries" });
        // What was used of the patience: the time spent in silence, and
        // the other failures (each is worth one limit's share).
        let shares = self.pace.limits.len() as u32;
        let mut silence = Duration::ZERO;
        let mut refusals = 0;
        let mut attempt = 1;
        let mut last: Option<String> = None;
        loop {
            let Some(place) = self.pace.enter() else {
                return Err(match last {
                    Some(msg) => format!(
                        "cannot download {url}: {msg} ({}; nothing answers any more)",
                        tries(attempt - 1)
                    ),
                    None => format!("cannot download {url}: not tried, nothing answers any more"),
                });
            };
            let mut report = Report {
                url: url.to_string(),
                attempt,
                started: Instant::now(),
                head: None,
                total: Duration::ZERO,
                bytes: 0,
                status: None,
                error: None,
                trace: Vec::new(),
            };
            let result = self.attempt(url, cached, coding, place.limit, &mut report, body);
            report.total = report.started.elapsed();
            let answered = match &result {
                Err(Failure::Transient {
                    answered: false, ..
                }) => None,
                _ => Some(report.head.unwrap_or(report.total)),
            };
            self.pace.leave(&place, report.started, answered);
            if let Err(Failure::Transient { msg, .. } | Failure::Permanent(msg)) = &result {
                report.error = Some(msg.clone());
            }
            self.observe(&report);
            match result {
                Ok(head) => return Ok(head),
                Err(Failure::Permanent(msg)) => {
                    return Err(format!("cannot download {url}: {msg}"));
                }
                Err(Failure::Transient { msg, silent, .. }) => {
                    if silent {
                        silence += place.limit;
                    } else {
                        refusals += 1;
                    }
                    let patience = self.pace.patience();
                    if silence * shares + patience * refusals >= patience * shares {
                        return Err(format!("cannot download {url}: {msg} ({})", tries(attempt)));
                    }
                    self.retries.fetch_add(1, Ordering::Relaxed);
                    let pause = self.pause * (attempt * attempt);
                    std::thread::sleep(pause.min(Duration::from_secs(1)));
                    attempt += 1;
                    last = Some(msg);
                }
            }
        }
    }

    fn attempt(
        &self,
        url: &str,
        cached: Option<&Validators>,
        coding: &str,
        limit: Duration,
        report: &mut Report,
        body: &mut dyn FnMut(&mut rsurl::BodyReader, &mut u64) -> Result<(), Failure>,
    ) -> Result<Head, Failure> {
        let mut request = rsurl::Request::get(url)
            .map_err(|e| Failure::Permanent(e.to_string()))?
            .header("User-Agent", USER_AGENT)
            .header("Accept-Encoding", coding)
            .decompress(false)
            .follow_redirects(false)
            .connect_timeout(limit)
            .read_timeout(Some(limit));
        request = self.route(request, url)?;
        if let Some(token) = self.token.get() {
            request = request.header("Authorization", token);
        }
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
        let mut reader = self.send(request, report).map_err(|e| match e {
            rsurl::Error::InvalidUrl(_) | rsurl::Error::UnsupportedScheme(_) => {
                Failure::Permanent(e.to_string())
            }
            rsurl::Error::Io(e) if is_timeout(&e) => Failure::silence(limit, "", false),
            e => Failure::network(&e),
        })?;
        report.head = Some(report.started.elapsed());
        report.status = Some(reader.status());
        match reader.status() {
            200 => {}
            304 if cached.is_some() => return Ok(Head::NotModified),
            404 | 410 | 451 => return Ok(Head::Missing),
            status @ (408 | 429 | 500..=599) => {
                return Err(Failure::server(format!("HTTP status {status}")));
            }
            status => return Err(Failure::Permanent(format!("HTTP status {status}"))),
        }
        body(&mut reader, &mut report.bytes).map_err(|failure| match failure {
            Failure::Transient { silent: true, .. } => {
                Failure::silence(limit, &format!(" after {} bytes", report.bytes), true)
            }
            other => other,
        })?;
        Ok(Head::Body)
    }

    /// Tells rsurl about the proxy, when there is one: a request with a
    /// resolver does not use rsurl's shared connections, whatever the
    /// resolver answers.
    fn route(&self, request: rsurl::Request, url: &str) -> Result<rsurl::Request, Failure> {
        #[cfg(test)]
        if let Some(proxy) = &self.proxy {
            return request
                .proxy(proxy)
                .map_err(|e| Failure::Permanent(e.to_string()));
        }
        Ok(if self.proxied(url) {
            request.proxy_resolver(self.resolver.clone())
        } else {
            request
        })
    }

    #[cfg(not(test))]
    fn send(&self, request: rsurl::Request, _: &mut Report) -> rsurl::Result<rsurl::BodyReader> {
        request.send_reader()
    }

    #[cfg(not(test))]
    fn observe(&self, _: &Report) {}

    /// Sends the request; with an observer, keeps rsurl's trace of it.
    #[cfg(test)]
    fn send(
        &self,
        request: rsurl::Request,
        report: &mut Report,
    ) -> rsurl::Result<rsurl::BodyReader> {
        if self.observer.is_none() {
            return request.send_reader();
        }
        let mut trace = Trace {
            started: report.started,
            lines: Vec::new(),
        };
        let result = request.send_reader_traced(&mut trace);
        // Not the headers, in either direction.
        trace.lines.retain(|(_, line)| line.starts_with('*'));
        report.trace = trace.lines;
        result
    }

    #[cfg(test)]
    fn observe(&self, report: &Report) {
        if let Some(observer) = &self.observer {
            observer(report);
        }
    }
}

/// Whether requests for `url` go through a proxy (`https_proxy`,
/// `all_proxy`, `no_proxy`, ... as curl reads them).
pub fn proxied(url: &str) -> bool {
    rsurl::Url::parse(url)
        .is_ok_and(|url| matches!(rsurl::net::from_env().resolve(&url), ProxyChoice::Proxy(_)))
}

/// Collects the lines of rsurl's trace, with the time of their first byte.
#[cfg(test)]
struct Trace {
    started: Instant,
    lines: Vec<(Duration, String)>,
}

#[cfg(test)]
impl Write for Trace {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let at = self.started.elapsed();
        for piece in String::from_utf8_lossy(buf).split_inclusive('\n') {
            match self.lines.last_mut() {
                Some((_, line)) if !line.ends_with('\n') => line.push_str(piece),
                _ => self.lines.push((at, piece.to_string())),
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Whether an error is a time limit that passed: rsurl reports the socket's
/// own error, which is "would block" on Unix and "timed out" on Windows.
fn is_timeout(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

/// Every header of a response, with its name in lower case, in the order
/// the server sent them.
pub fn header_names(body: &rsurl::BodyReader) -> Vec<(String, String)> {
    body.head()
        .headers
        .iter()
        .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_string()))
        .collect()
}

/// A response header that can be kept: trimmed, not empty, on one line.
fn header(body: &rsurl::BodyReader, name: &str) -> Option<String> {
    body.header(name)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty() && !v.contains(['\r', '\n']))
}

/// Reads a body of at most `limit` bytes to its end, handing each part to
/// `sink` (which stops the transfer by failing) and counting in `received`.
/// A body shorter than the server announced is a failure worth another try.
fn read_body(
    body: &mut rsurl::BodyReader,
    limit: u64,
    received: &mut u64,
    sink: &mut dyn FnMut(&[u8]) -> Result<(), ()>,
) -> Result<(), Failure> {
    let announced: Option<u64> = header(body, "content-length").and_then(|v| v.parse().ok());
    *received = 0;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match body.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            // Part of the answer came: the server is there.
            // (The caller knows the limit, and says so.)
            Err(e) if is_timeout(&e) => return Err(Failure::silence(Duration::ZERO, "", true)),
            Err(e) => return Err(Failure::server(e.to_string())),
        };
        *received += n as u64;
        if *received > limit {
            return Err(Failure::Permanent("file is larger than expected".into()));
        }
        if sink(&buf[..n]).is_err() {
            return Err(Failure::Permanent("cannot keep the file".into()));
        }
    }
    match announced {
        Some(announced) if *received != announced => Err(Failure::server(format!(
            "connection closed after {received} of {announced} bytes"
        ))),
        _ => Ok(()),
    }
}
