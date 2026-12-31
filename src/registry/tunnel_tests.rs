//! How many connections requests cost, counted by a proxy on the loopback
//! interface: what the documentation of [`super::http`] says of connections
//! is checked here, so that a version of rsurl that does otherwise is
//! noticed.
//!
//! The tunnels (`CONNECT`) are counted with the real crates.io behind the
//! proxy, in a test that is `#[ignore]`d: rsurl keeps an HTTPS connection
//! only when it was made with its own list of certificate authorities, so
//! no server of these tests can stand for one.

use super::http::{Client, Reply, Timeouts};
use crate::install::download::Connections;
use rsurl::net::{ProxyChoice, ProxyResolver};
use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long the proxy takes to answer, so that requests overlap.
const LATENCY: Duration = Duration::from_millis(20);
/// The body of every answer of the proxy's own.
const BODY: &[u8] = &[b'x'; 3000];

/// Answers every URL the same.
#[derive(Debug)]
struct Fixed(ProxyChoice);

impl ProxyResolver for Fixed {
    fn resolve(&self, _: &rsurl::Url) -> ProxyChoice {
        self.0.clone()
    }
}

/// What a [`Proxy`] saw.
#[derive(Default)]
struct Seen {
    connections: AtomicUsize,
    /// The `CONNECT` requests among them.
    tunnels: AtomicUsize,
    /// The requests the proxy answered itself.
    requests: AtomicUsize,
    /// The first line of each request it was sent.
    lines: Mutex<HashSet<String>>,
    /// The connection that is cut instead of answering, once it has
    /// answered this many requests.
    cut: Mutex<Option<(usize, usize)>>,
    /// Whether every body stops in the middle.
    stall: AtomicBool,
    /// The tunnels before this one carry nothing back any more.
    frozen: AtomicUsize,
}

/// A proxy that stands for any `http://` server, and leads `CONNECT` to
/// the real one.
struct Proxy {
    url: String,
    seen: Arc<Seen>,
}

impl Proxy {
    fn start() -> Proxy {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Seen::default());
        let shared = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let seen = shared.clone();
                std::thread::spawn(move || {
                    let number = seen.connections.fetch_add(1, Ordering::SeqCst);
                    let _ = serve(stream, &seen, number);
                });
            }
        });
        Proxy { url, seen }
    }

    /// The connections, tunnels and requests seen so far.
    fn counts(&self) -> (usize, usize, usize) {
        let seen = &self.seen;
        let get = |n: &AtomicUsize| n.load(Ordering::SeqCst);
        (
            get(&seen.connections),
            get(&seen.tunnels),
            get(&seen.requests),
        )
    }

    fn client(&self, limits: &[u64]) -> Client {
        client(ProxyChoice::Proxy(self.url.clone()), limits)
    }
}

/// A client that takes the route given, with these limits in milliseconds.
fn client(route: ProxyChoice, limits: &[u64]) -> Client {
    // As `Registry::with_options` does for 16 connections.
    rsurl::pool::configure(16, 32);
    let timeouts = Timeouts {
        limits: limits.iter().map(|&ms| Duration::from_millis(ms)).collect(),
        pause: Duration::from_millis(5),
        rest: Duration::from_millis(5),
    };
    let mut client = Client::new(timeouts, 16);
    client.resolver = Arc::new(Fixed(route));
    client
}

fn serve(mut stream: TcpStream, seen: &Seen, number: usize) -> std::io::Result<()> {
    stream.set_nodelay(true)?;
    for answered in 0.. {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if stream.read(&mut byte)? == 0 {
                return Ok(());
            }
            head.push(byte[0]);
        }
        let head = String::from_utf8_lossy(&head).into_owned();
        let line = head.lines().next().unwrap_or_default();
        seen.lines.lock().unwrap().insert(line.to_string());
        if let Some(target) = line.strip_prefix("CONNECT ") {
            let tunnel = seen.tunnels.fetch_add(1, Ordering::SeqCst);
            let target = target.split(' ').next().unwrap_or_default();
            return carry(stream, target, &|| {
                seen.frozen.load(Ordering::SeqCst) > tunnel
            });
        }
        seen.requests.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(LATENCY);
        if *seen.cut.lock().unwrap() == Some((number, answered)) {
            return Ok(());
        }
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", BODY.len());
        stream.write_all(head.as_bytes())?;
        if seen.stall.load(Ordering::SeqCst) {
            stream.write_all(&BODY[..BODY.len() / 2])?;
            // Until the client gives up.
            let _ = stream.read(&mut byte);
            return Ok(());
        }
        stream.write_all(BODY)?;
    }
    Ok(())
}

/// Carries bytes between the client and `target`, both ways; through the
/// proxy of the environment when that is the only way out.
fn carry(mut client: TcpStream, target: &str, frozen: &dyn Fn() -> bool) -> std::io::Result<()> {
    let url = rsurl::Url::parse(&format!("https://{target}/")).map_err(std::io::Error::other)?;
    let mut server = match rsurl::net::from_env().resolve(&url) {
        ProxyChoice::Proxy(proxy) => {
            let address = proxy.trim_start_matches("http://").trim_end_matches('/');
            let mut server = TcpStream::connect(address)?;
            write!(
                server,
                "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n"
            )?;
            server
        }
        _ => {
            client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")?;
            TcpStream::connect(target)?
        }
    };
    server.set_nodelay(true)?;
    let (mut from, mut to) = (client.try_clone()?, server.try_clone()?);
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut from, &mut to);
        let _ = to.shutdown(Shutdown::Write);
    });
    let mut buf = [0u8; 16 * 1024];
    loop {
        match server.read(&mut buf)? {
            0 => return client.shutdown(Shutdown::Write),
            _ if frozen() => {}
            n => client.write_all(&buf[..n])?,
        }
    }
}

/// Gets `path` of `base`, as an index file or as a download.
fn fetch(client: &Client, url: &str, download: bool) -> Result<Vec<u8>, String> {
    if !download {
        return client.get(url, None, 1 << 20).map(|reply| match reply {
            Reply::Body { data, .. } => data,
            other => panic!("{url}: {other:?}"),
        });
    }
    let mut data = Vec::new();
    let reset = &mut |data: &mut Vec<u8>| {
        data.clear();
        Ok(())
    };
    let hash = client.download(url, &mut data, 1 << 20, reset, &mut |_| {})?;
    assert!(hash.is_some(), "{url}: missing");
    Ok(data)
}

/// Makes `requests` requests for `http://` URLs on `threads` threads.
fn many(client: &Client, base: &str, requests: usize, threads: usize) {
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let n = next.fetch_add(1, Ordering::SeqCst);
                    if n >= requests {
                        return;
                    }
                    let url = format!("{base}/file/{n}");
                    assert_eq!(fetch(client, &url, n % 2 == 1).unwrap(), BODY);
                }
            });
        }
    });
}

/// A connection to a proxy is kept, for index files and downloads alike:
/// there are as many as requests that ran at once.
#[test]
fn connections_to_a_proxy_are_kept() {
    let proxy = Proxy::start();
    let through = proxy.client(&[5000]);
    many(&through, "http://index.test", 10, 1);
    assert_eq!(proxy.counts(), (1, 0, 10));
    let lines = proxy.seen.lines.lock().unwrap().clone();
    assert!(
        lines.contains("GET http://index.test/file/3 HTTP/1.1"),
        "{lines:?}"
    );
    many(&through, "http://index.test", 64, 8);
    let (connections, _, requests) = proxy.counts();
    assert_eq!(requests, 74);
    assert!(connections <= 8, "{connections} connections");
    assert_eq!(through.retries(), 0);
}

/// The same without a proxy, although the request was given a resolver.
#[test]
fn a_resolver_that_says_no_proxy_costs_nothing() {
    let server = Proxy::start();
    let direct = client(ProxyChoice::Direct, &[5000]);
    many(&direct, &server.url, 10, 1);
    assert_eq!(server.counts(), (1, 0, 10));
    many(&direct, &server.url, 64, 8);
    let (connections, _, requests) = server.counts();
    assert_eq!(requests, 74);
    assert!(connections <= 8, "{connections} connections");
}

/// A kept connection that the proxy closed is no failure.
#[test]
fn a_kept_connection_that_was_closed_is_replaced() {
    let proxy = Proxy::start();
    *proxy.seen.cut.lock().unwrap() = Some((0, 2));
    let through = proxy.client(&[5000, 5000]);
    many(&through, "http://cut.test", 6, 1);
    assert_eq!(proxy.counts().0, 2);
}

/// A body streams through a proxy: the limit on silence holds within it,
/// and the message says how much had come.
#[test]
fn a_body_that_stalls_behind_a_proxy_is_given_up() {
    let proxy = Proxy::start();
    // The connection is a kept one, made with another limit.
    let patient = proxy.client(&[20_000]);
    many(&patient, "http://stalled.test", 1, 1);
    let through = proxy.client(&[1000]);
    proxy.seen.stall.store(true, Ordering::SeqCst);
    let start = Instant::now();
    let mut most = 0;
    let error = through
        .download(
            "http://stalled.test/x",
            &mut Vec::new(),
            1 << 20,
            &mut |data| {
                data.clear();
                Ok(())
            },
            &mut |bytes| most = bytes,
        )
        .unwrap_err();
    assert!(
        error.contains("no answer for 1s after 1500 bytes (3 tries)"),
        "{error}"
    );
    assert_eq!(most, 1500);
    // The first try took the kept connection; one that stalled is not kept.
    assert_eq!(proxy.counts().0, 3);
    let elapsed = start.elapsed();
    assert!(elapsed < Duration::from_secs(15), "took {elapsed:?}");
}

/// What several requests on the same connections say of them counts once,
/// and only for their server.
#[test]
fn abandoned_connections_are_not_used_again() {
    let request = || rsurl::Request::get("https://abandoned.test/x").unwrap();
    let to = |url: &str| format!("{:?}", Connections::to(url).carry(request()));
    let fresh = to("https://abandoned.test/a");
    let shared = [
        Connections::to("https://abandoned.test/a"),
        Connections::to("https://ABANDONED.test?b"),
    ];
    shared.iter().for_each(Connections::abandon);
    let once = to("https://abandoned.test");
    assert_ne!(once, fresh);
    shared[0].abandon();
    assert_eq!(to("https://abandoned.test/b"), once);
    assert_eq!(to("https://abandoned.test:444/a"), fresh);
    assert_eq!(to("http://abandoned.test/a"), fresh);
    Connections::to("https://abandoned.test/").abandon();
    assert_ne!(to("https://abandoned.test/b"), once);
}

/// Counts the tunnels some requests to crates.io cost, with a proxy on the
/// loopback interface in between: 34 requests to its index in all.
///
/// ```text
/// cargo test -- --ignored --nocapture tunnels_to_crates_io
/// ```
#[test]
#[ignore = "needs the network"]
fn tunnels_to_crates_io() {
    let names = [
        "se/rd/serde",
        "qu/ot/quote",
        "li/bc/libc",
        "cf/g-/cfg-if",
        "ra/nd/rand",
        "it/oa/itoa",
        "me/mc/memchr",
        "re/ge/regex",
        "by/te/bytes",
        "to/ki/tokio",
        "un/ic/unicode-ident",
        "ba/se/base64",
        "ti/me/time",
        "3/l/log",
        "3/s/syn",
        "3/u/url",
    ];
    let proxy = Proxy::start();
    let through = proxy.client(&[10_000]);
    for round in 1..=2 {
        let start = Instant::now();
        std::thread::scope(|scope| {
            for name in names {
                let through = &through;
                scope.spawn(move || {
                    let url = format!("{}/{name}", super::CRATES_IO_INDEX);
                    fetch(through, &url, round == 2).unwrap();
                });
            }
        });
        println!(
            "round {round}: {} requests at once in {:.0?}; {} tunnels so far",
            names.len(),
            start.elapsed(),
            proxy.counts().1
        );
    }
    // One is enough for HTTP/2.
    assert_eq!(proxy.counts().1, 1);

    // A tunnel that went dead is given up, and the request made again in
    // another one.
    proxy.seen.frozen.store(1, Ordering::SeqCst);
    let hasty = proxy.client(&[2000, 10_000]);
    let start = Instant::now();
    fetch(
        &hasty,
        &format!("{}/3/l/log", super::CRATES_IO_INDEX),
        false,
    )
    .unwrap();
    println!(
        "a dead tunnel cost {:.0?} and {} more tries; {} tunnels",
        start.elapsed(),
        hasty.retries(),
        proxy.counts().1
    );
    assert_eq!((hasty.retries(), proxy.counts().1), (1, 2));
}
