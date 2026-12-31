//! The smart protocol over SSH, for fetching: the user's own `ssh` is run,
//! as git does, so their configuration, agent, keys and known hosts count,
//! and what it asks (a passphrase, whether a host is known) it asks at the
//! terminal.
//!
//! ```text
//! ssh [-p <port>] [<user>@]<host> git-upload-pack '<path>'
//! ```
//!
//! The program is, as for git, the shell command in `GIT_SSH_COMMAND`, the
//! one of `core.sshCommand` in the user's git configuration, the program
//! `GIT_SSH`, or `ssh` on the `PATH`. A shell command is run by `sh`. Each is
//! given the arguments of OpenSSH.
//!
//! The protocol is the original one (v0): the remote lists its references
//! at once, all of them, then waits for one request on the same connection,
//! and ends with the pack.
//!
//! Unlike over HTTP there is no time limit and no second try here: `ssh`
//! has its own (`ConnectTimeout`, `ServerAliveInterval`), and may be waiting
//! for the user. Its messages go to standard error as they come.
//!
//! What a manifest or a `.gitmodules` file says ends up in a command line:
//! a user, host or path that starts with `-`, which would be an option, and
//! control characters are refused, and the path is quoted for the shell of
//! the remote.

use super::http::{MAX_PACK, MAX_REFS};
use super::remote::percent_decode;
use puregit::oid::HashAlgo;
use puregit::protocol::RefAdvertisement;
use puregit::protocol::pktline;
use puregit::transport::{Service, Transport};
use puregit::{Error, Result};
use std::ffi::OsString;
use std::io::{ErrorKind, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Duration;

/// Where a repository is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Address {
    /// `host` or `user@host`.
    destination: String,
    port: Option<u16>,
    /// As the remote is given it: relative to the home directory there
    /// unless it starts with `/`.
    path: String,
}

impl Address {
    /// Reads `ssh://[user@]host[:port]/path` (`/~user/path` is in the home
    /// of that user) or `[user@]host:path`.
    pub(super) fn parse(url: &str) -> std::result::Result<Address, String> {
        let bad = |what: &str| format!("invalid SSH URL: {what}");
        let (authority, path, port) = match url.split_once("://") {
            Some((_, rest)) => {
                let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
                let decode = |text| percent_decode(text).ok_or_else(|| bad("it is not UTF-8"));
                let path = decode(path)?;
                let path = match path.strip_prefix("/~") {
                    Some(_) => path[1..].to_string(),
                    None => path,
                };
                // The port is what follows the last `:`, outside the
                // brackets of an IPv6 address.
                let start = authority.rfind(['@', ']']).unwrap_or(0);
                let (authority, port) = match authority[start..].find(':') {
                    Some(colon) => {
                        let (authority, port) = authority.split_at(start + colon);
                        let port = match &port[1..] {
                            "" => None,
                            port => Some(port.parse().map_err(|_| bad("its port is no number"))?),
                        };
                        (authority, port)
                    }
                    None => (authority, None),
                };
                (decode(authority)?, path, port)
            }
            None => {
                let start = url.find(']').unwrap_or(0);
                let colon = url[start..]
                    .find(':')
                    .ok_or_else(|| bad("it has no path"))?;
                let (authority, path) = url.split_at(start + colon);
                (authority.to_string(), path[1..].to_string(), None)
            }
        };
        let (user, host) = match authority.rsplit_once('@') {
            Some((user, host)) => (Some(user), host),
            None => (None, authority.as_str()),
        };
        let host = host.strip_prefix('[').unwrap_or(host);
        let host = host.strip_suffix(']').unwrap_or(host);
        if host.is_empty() {
            return Err(bad("it has no host"));
        }
        if path.is_empty() || path == "/" {
            return Err(bad("it has no path"));
        }
        if user.is_some_and(|user| user.contains(':')) {
            return Err(bad("ssh does not take a password from it"));
        }
        for part in [user.unwrap_or("user"), host, &path] {
            if part.starts_with('-') {
                return Err(bad("a part of it starts with `-`"));
            }
            if part.contains(|c: char| c.is_control()) {
                return Err(bad("it has control characters"));
            }
        }
        Ok(Address {
            destination: match user {
                Some(user) if !user.is_empty() => format!("{user}@{host}"),
                _ => host.to_string(),
            },
            port,
            path,
        })
    }

    /// The arguments for `ssh`.
    fn arguments(&self) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(port) = self.port {
            args.extend(["-p".to_string(), port.to_string()]);
        }
        args.push(self.destination.clone());
        args.push(format!("git-upload-pack {}", quoted(&self.path)));
        args
    }
}

/// `text` as one word for a shell. (`!` too: a csh expands it in quotes.)
fn quoted(text: &str) -> String {
    let inner = text.replace('\'', r"'\''").replace('!', r"'\!'");
    format!("'{inner}'")
}

/// Whether `url` is of the form `[user@]host:path`.
pub(crate) fn is_scp_like(url: &str) -> bool {
    let start = match url.find(']') {
        Some(end) if url[..end].contains('[') => end,
        _ => 0,
    };
    let rest = &url[start..];
    !url.contains("://")
        && rest
            .find(':')
            .is_some_and(|colon| colon + start > 0 && !rest[..colon].contains(['/', '\\']))
}

/// What runs `ssh`.
#[derive(Debug, Clone)]
pub(super) enum Program {
    /// A program.
    Plain(OsString),
    /// A command for `sh`.
    Shell(String),
}

impl Program {
    /// The one the user's environment and git configuration choose.
    fn chosen() -> Program {
        // The unit tests run no `ssh`: it would use the keys and the
        // configuration of whoever runs them, and the network.
        if cfg!(test) {
            return Program::Plain("no-ssh-in-unit-tests".into());
        }
        let var = |name| std::env::var_os(name).filter(|value| !value.is_empty());
        if let Some(command) = var("GIT_SSH_COMMAND").and_then(|value| value.into_string().ok()) {
            return Program::Shell(command);
        }
        let config = puregit::config::Config::of_user().ok();
        let command = config.and_then(|config| {
            let values = config.get_all("core", None, "sshCommand");
            values.last().map(|value| value.to_string())
        });
        match command.filter(|command| !command.trim().is_empty()) {
            Some(command) => Program::Shell(command),
            None => Program::Plain(var("GIT_SSH").unwrap_or_else(|| "ssh".into())),
        }
    }

    fn command(&self) -> Command {
        match self {
            Program::Plain(program) => Command::new(program),
            Program::Shell(command) => {
                let mut shell = Command::new("sh");
                // `ssh` is the `$0` of the script.
                shell.args(["-c", &format!("{command} \"$@\""), "ssh"]);
                shell
            }
        }
    }
}

/// A remote repository reached by `ssh`.
pub(super) struct Ssh {
    address: Address,
    program: Program,
    /// The connection that listed the references and waits for a request.
    waiting: Option<Connection>,
}

/// A running `ssh`.
struct Connection {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
}

impl Ssh {
    pub(super) fn new(address: Address) -> Ssh {
        Ssh::through(address, Program::chosen())
    }

    pub(super) fn through(address: Address, program: Program) -> Ssh {
        Ssh {
            address,
            program,
            waiting: None,
        }
    }

    /// Connects, and reads the list of references.
    fn open(&self) -> Result<(Connection, RefAdvertisement)> {
        let mut command = self.program.command();
        let mut child = command
            .args(self.address.arguments())
            // Another version of the protocol is not asked for.
            .env_remove("GIT_PROTOCOL")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| {
                let program = command.get_program().to_string_lossy();
                Error::Io(match e.kind() {
                    ErrorKind::NotFound => {
                        format!("cannot run `{program}`, which git repositories over SSH need")
                    }
                    _ => format!("cannot run `{program}`: {e}"),
                })
            })?;
        let mut connection = Connection {
            stdin: child.stdin.take(),
            stdout: child.stdout.take().expect("it is piped"),
            child,
        };
        let list = match read_section(&mut connection.stdout) {
            Ok(list) => list,
            Err(Section::Ended) => return Err(self.failed(connection)),
            Err(Section::Bad(what)) => return Err(Error::Protocol(what)),
        };
        let packets = pktline::decode_all(&list)?;
        if let Some(pktline::Packet::Data(data)) = packets.first()
            && let Some(message) = data.strip_prefix(b"ERR ")
        {
            let message = String::from_utf8_lossy(message);
            return Err(Error::Protocol(format!(
                "the remote refused: {}",
                message.trim()
            )));
        }
        let advert = RefAdvertisement::parse(HashAlgo::Sha1, &packets)?;
        Ok((connection, advert))
    }

    /// The error for a connection that ended too soon. `ssh`, or the remote
    /// through it, has said why on standard error.
    fn failed(&self, mut connection: Connection) -> Error {
        connection.stdin = None;
        let status = match connection.child.wait() {
            Ok(status) => status.to_string(),
            Err(e) => e.to_string(),
        };
        Error::Io(format!(
            "`ssh {}` gave no repository ({status}): its message is above",
            self.address.destination
        ))
    }
}

impl Transport for Ssh {
    fn discover(&mut self, service: Service) -> Result<RefAdvertisement> {
        if service != Service::UploadPack {
            return Err(Error::Unsupported("ship only fetches".into()));
        }
        let (connection, advert) = self.open()?;
        self.waiting = Some(connection);
        Ok(advert)
    }

    fn exchange(&mut self, service: Service, request: &[u8]) -> Result<Vec<u8>> {
        if service != Service::UploadPack {
            return Err(Error::Unsupported("ship only fetches".into()));
        }
        // One connection serves one request.
        let mut connection = match self.waiting.take() {
            Some(connection) => connection,
            None => self.open()?.0,
        };
        // Should the remote have gone, its answer or status says more than
        // the error of the pipe. It reads all of this before the pack.
        if let Some(mut stdin) = connection.stdin.take() {
            let _ = stdin.write_all(request);
        }
        let mut answer = Vec::new();
        let read = (&mut connection.stdout)
            .take(MAX_PACK + 1)
            .read_to_end(&mut answer);
        read.map_err(|e| Error::Io(e.to_string()))?;
        if answer.len() as u64 > MAX_PACK {
            return Err(Error::Protocol(format!(
                "the answer is larger than {MAX_PACK} bytes"
            )));
        }
        let refused = answer.get(4..).is_some_and(|a| a.starts_with(b"ERR "));
        let done = connection.child.wait();
        if !refused && !done.is_ok_and(|status| status.success()) {
            return Err(self.failed(connection));
        }
        Ok(answer)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // A remote that waits for a request is told there is none.
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.write_all(b"0000");
        }
        for _ in 0..100 {
            if !matches!(self.child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Why there is no whole section.
#[derive(Debug, PartialEq)]
enum Section {
    /// The remote said nothing (more).
    Ended,
    Bad(String),
}

/// Reads packets up to a flush, which is included.
fn read_section(from: &mut impl Read) -> std::result::Result<Vec<u8>, Section> {
    let mut read = Vec::new();
    loop {
        let start = read.len();
        let mut fill = |read: &mut Vec<u8>, more: usize| {
            let at = read.len();
            read.resize(at + more, 0);
            from.read_exact(&mut read[at..]).map_err(|_| Section::Ended)
        };
        fill(&mut read, 4)?;
        let length = std::str::from_utf8(&read[start..])
            .ok()
            .filter(|digits| digits.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|digits| usize::from_str_radix(digits, 16).ok());
        match length {
            Some(0) => return Ok(read),
            Some(length @ 4..) => fill(&mut read, length - 4)?,
            _ => {
                return Err(Section::Bad(format!(
                    "unexpected answer from the remote: {:?} (does a login script there print \
                     something?)",
                    String::from_utf8_lossy(&read[start..])
                )));
            }
        }
        if read.len() as u64 > MAX_REFS {
            return Err(Section::Bad("the list of references is too long".into()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        let args = |url: &str| Address::parse(url).map(|address| address.arguments().join(" "));
        for (url, shown) in [
            (
                "ssh://git@host/a/b.git",
                "git@host git-upload-pack '/a/b.git'",
            ),
            (
                "ssh://host:2222/a%20b",
                "-p 2222 host git-upload-pack '/a b'",
            ),
            (
                "ssh://me@[::1]:22/~/x",
                "-p 22 me@::1 git-upload-pack '~/x'",
            ),
            ("ssh://[::1]/x", "::1 git-upload-pack '/x'"),
            ("git@host:a/b.git", "git@host git-upload-pack 'a/b.git'"),
            ("host:/a:b", "host git-upload-pack '/a:b'"),
            ("ssh://h/a'b!;$(c)", r"h git-upload-pack '/a'\''b'\!';$(c)'"),
        ] {
            assert_eq!(args(url).as_deref(), Ok(shown), "{url}");
        }
        for url in [
            // Options of ssh, or of git-upload-pack.
            "ssh://-oProxyCommand=x/a",
            "ssh://%2doProxyCommand=x/a",
            "ssh://-l@host/a",
            "ssh://me@-oProxyCommand=x/a",
            "-oProxyCommand=x:a",
            "ssh://[-oProxyCommand=x]/a",
            "host:--upload-pack",
            "ssh://host/a%0ab",
            "ssh://host%0a/a",
            "ssh://me:secret@host/a",
            "ssh://host:port/a",
            "ssh://host",
            "ssh://host/",
            "ssh:///a",
            "host:",
        ] {
            assert!(args(url).is_err(), "{url}");
        }
    }

    #[test]
    fn the_short_form() {
        for url in ["git@host:a/b", "host:a", "[::1]:a", "me@[::1]:/a"] {
            assert!(is_scp_like(url), "{url}");
        }
        for url in ["ssh://host:1/a", "/a:b", "./a:b", "a/b:c", "a", ":a"] {
            assert!(!is_scp_like(url), "{url}");
        }
    }

    #[test]
    fn sections() {
        let read = |mut bytes: &[u8]| read_section(&mut bytes);
        assert_eq!(read(b"0006a\n0000rest"), Ok(b"0006a\n0000".to_vec()));
        assert_eq!(read(b""), Err(Section::Ended));
        assert_eq!(read(b"0008a\n"), Err(Section::Ended));
        assert!(matches!(read(b"Welcome!\n"), Err(Section::Bad(_))));
        assert!(matches!(read(b"0003"), Err(Section::Bad(_))));
        assert!(matches!(read(b"+004"), Err(Section::Bad(_))));
    }
}
