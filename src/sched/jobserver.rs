//! The jobserver handed to the processes of a build.
//!
//! rustc runs code generation on several threads, and build scripts start
//! compilers and `make` of their own (the `cc` crate, `cmake`). For the whole
//! build to stay within `-j`, they all draw from one pool of job tokens, with
//! the protocol of GNU make's jobserver, which is what cargo gives them and
//! what they know to look for.
//!
//! # The protocol
//!
//! On Unix the pool is a pipe holding one byte per token (for Windows, see
//! [below](#windows)). A process takes a token by
//! reading a byte and gives it back by writing that byte. Every process owns
//! one token it never reads: the one its parent held when it started it. So a
//! build limited to `jobs` has `jobs - 1` bytes in the pipe.
//!
//! A child finds the pipe through its environment. This is what cargo sets,
//! and what [`Jobserver::configure`] sets:
//!
//! ```text
//! CARGO_MAKEFLAGS=-j --jobserver-fds=R,W --jobserver-auth=R,W
//! ```
//!
//! where `R` and `W` are the numbers of the two descriptors, which the child
//! inherits. `--jobserver-fds` is the spelling of make before 4.2 and
//! `--jobserver-auth` the one since; both are given, as cargo does. rustc and
//! the `jobserver` crate (which is what `cc` and cargo itself use) read
//! `CARGO_MAKEFLAGS`, then `MAKEFLAGS`, then `MFLAGS`, take the first of the
//! three that is set, and in it the last `--jobserver-auth=` (failing that,
//! the last `--jobserver-fds=`). Its value is either `R,W` or, from make 4.4
//! on, `fifo:PATH`, the path of a named pipe to open; both are understood
//! here when inherited ([`Jobserver::from_env`]). `make` itself only reads
//! `MAKEFLAGS`: cargo leaves it to the build script that runs make to copy
//! `CARGO_MAKEFLAGS` there, and [`Jobserver::configure_make`] is for a
//! command that is known to be a make.
//!
//! A pool created here is always handed down as `R,W`: every make and every
//! version of the `jobserver` crate understands that form, where `fifo:` is
//! refused by make before 4.4 and by the rustc and `cc` built before 2023.
//!
//! Cargo also sets `NUM_JOBS` for build scripts, to the number of jobs of the
//! build, for the scripts that predate the jobserver and pass it to `make
//! -j`. It is a plain number and not part of the protocol: whoever prepares
//! the environment of a build script sets it.
//!
//! # The scheduler's side
//!
//! The scheduler holds one token for every heavy job it runs but the first,
//! which runs on the token `ship` itself owns: see [`Jobserver::try_acquire`].
//! When the compilers running have taken every token for their threads, the
//! scheduler finds none and starts no further job until one comes back, so
//! the processes of the build and their threads together stay within `jobs`.
//!
//! # Under a jobserver
//!
//! When `ship` is itself started by a make that hands it a jobserver (a
//! recipe marked with `+`, or one using `$(MAKE)`), [`Jobserver::for_build`]
//! uses that pool instead of creating one, as cargo does: the build then
//! shares its tokens with everything else that make runs, and `-j` given to
//! `ship` is one more limit on top. `-j` given to make is not seen.
//!
//! # Windows
//!
//! There the pool is a named semaphore whose count is the number of tokens:
//! waiting on it takes one, releasing it gives one back. The value of both
//! options is its name, whatever it looks like:
//!
//! ```text
//! CARGO_MAKEFLAGS=-j --jobserver-fds=NAME --jobserver-auth=NAME
//! ```
//!
//! A child opens it by that name: nothing is inherited, and every process of
//! the session that knows the name can. The name of a pool created here ends
//! in a random number and is refused if it exists. The semaphore goes away
//! with the last handle to it, so the pool has to be kept until the
//! processes that were given it have ended. An inherited name is that of a
//! GNU make for Windows, of cargo or of another `ship`. The makes of Cygwin
//! and MSYS have pipes, and name them as on Unix; no semaphore is called
//! that, and such a pool is not joined.
//!
//! # macOS
//!
//! On macOS an inherited `R,W` pool (Apple's make 3.81) is handed down to
//! the processes of the build, but the scheduler takes no token from it for
//! its own jobs: there is no way there to read such a pipe without waiting
//! that does not also change how make itself reads it. (Linux can open the
//! pipe a second time through `/proc/self/fd`.) An inherited `fifo:` pool
//! has no such limit.

use std::io;
use std::process::Command;
use std::sync::Arc;

/// The most tokens a pool created here holds: what fits in the smallest
/// pipe buffer of the systems supported (macOS, 8 KiB for a FIFO), halved.
const MAX_TOKENS: usize = 4096;

/// A pool of job tokens shared by the processes of a build: see the
/// [module documentation](self). Cloning it gives another handle to the same
/// pool.
#[derive(Clone)]
pub struct Jobserver(Arc<imp::Pool>);

/// A token taken from a [`Jobserver`]; dropping it gives it back.
pub struct Token {
    pool: Jobserver,
    /// The byte to write back (on Windows, any). `None` for a token that was
    /// not taken from the pool: see [`Jobserver::try_acquire`].
    byte: Option<u8>,
}

impl Drop for Token {
    fn drop(&mut self) {
        if let Some(byte) = self.byte {
            self.pool.0.give(byte);
        }
    }
}

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Token")
    }
}

impl std::fmt::Debug for Jobserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Jobserver({})", self.0.auth())
    }
}

/// The value naming the jobserver in a `MAKEFLAGS`-like variable, as the
/// `jobserver` crate finds it: that of the last `--jobserver-auth=`, failing
/// that of the last `--jobserver-fds=`, up to the next space.
fn auth_value(flags: &str) -> Option<&str> {
    ["--jobserver-auth=", "--jobserver-fds="]
        .iter()
        .find_map(|option| flags.rsplit_once(option))
        .map(|(_, rest)| rest.split(' ').next().unwrap_or(""))
        .filter(|value| !value.is_empty())
}

/// What the value of `--jobserver-auth=` means on Unix.
#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq)]
enum Auth {
    /// `R,W`: two inherited descriptors.
    Fds(i32, i32),
    /// `fifo:PATH`: a named pipe to open.
    Fifo(String),
}

#[cfg(unix)]
impl Auth {
    fn parse(value: &str) -> Option<Auth> {
        if let Some(path) = value.strip_prefix("fifo:") {
            return (!path.is_empty()).then(|| Auth::Fifo(path.to_string()));
        }
        let (read, write) = value.split_once(',')?;
        let (read, write) = (read.parse::<i32>().ok()?, write.parse::<i32>().ok()?);
        // Make gives `-2,-2` to the recipes that may not use its jobserver.
        (read >= 0 && write >= 0).then_some(Auth::Fds(read, write))
    }
}

impl Jobserver {
    /// Creates a pool for a build limited to `jobs` processes and threads:
    /// it holds `jobs - 1` tokens, the creator owning the one that is not
    /// there. (At most 4097 jobs are counted.)
    ///
    /// On Unix the pool is a FIFO created in the temporary directory and
    /// removed from it at once, before this returns: only its descriptors
    /// remain. On Windows it is a semaphore, which the system removes with
    /// its last handle. Nothing is left behind however the build ends.
    ///
    /// Fails when the system refuses to create it.
    pub fn new(jobs: usize) -> io::Result<Jobserver> {
        let tokens = jobs.saturating_sub(1).min(MAX_TOKENS);
        Ok(Jobserver(Arc::new(imp::Pool::create(tokens)?)))
    }

    /// The jobserver this process was started under, if its environment
    /// names one that is really there: see the
    /// [module documentation](self) for what is read.
    ///
    /// The descriptors named by an `R,W` value are taken on trust, as they
    /// have to be: call this early, before the process has opened much else,
    /// since a stale variable (make before 4.4 leaves one in the environment
    /// of the recipes it closes its jobserver to) names descriptors that are
    /// only refused as long as nothing else was opened in their place. They
    /// are checked to be open pipes, made close-on-exec so that only the
    /// commands given to [`configure`](Jobserver::configure) inherit them,
    /// and never closed.
    pub fn from_env() -> Option<Jobserver> {
        let flags = ["CARGO_MAKEFLAGS", "MAKEFLAGS", "MFLAGS"]
            .iter()
            .find_map(std::env::var_os)?;
        Jobserver::from_makeflags(flags.to_str()?)
    }

    /// The jobserver the value of a `MAKEFLAGS`-like variable names, if it is
    /// there.
    fn from_makeflags(flags: &str) -> Option<Jobserver> {
        let pool = imp::Pool::inherit(auth_value(flags)?)?;
        Some(Jobserver(Arc::new(pool)))
    }

    /// The pool to use for a build limited to `jobs`: the inherited one
    /// ([`from_env`](Jobserver::from_env)), otherwise a new one
    /// ([`new`](Jobserver::new)). `None` where neither can be had: the build
    /// then runs without a jobserver, each rustc limiting its threads by
    /// itself.
    pub fn for_build(jobs: usize) -> Option<Jobserver> {
        Jobserver::from_env().or_else(|| Jobserver::new(jobs).ok())
    }

    /// The value children are given in `CARGO_MAKEFLAGS`.
    pub fn makeflags(&self) -> String {
        let auth = self.0.auth();
        format!("-j --jobserver-fds={auth} --jobserver-auth={auth}")
    }

    /// Makes the process `cmd` starts a client of this pool: sets
    /// `CARGO_MAKEFLAGS` and, on Unix, lets it inherit the descriptors. This
    /// is what a rustc or a build script is to be started with.
    ///
    /// The process owns one token from its start: the one of the job it
    /// runs for. The pool has to outlive it. On Unix the command keeps a
    /// handle to it; on Windows that is up to the caller.
    pub fn configure(&self, cmd: &mut Command) {
        cmd.env("CARGO_MAKEFLAGS", self.makeflags());
        #[cfg(unix)]
        self.0.inherit_into(cmd, &self.0);
    }

    /// As [`configure`](Jobserver::configure), for a command that is a
    /// `make`: sets `MAKEFLAGS` and `MFLAGS` too, which is where make looks.
    #[allow(dead_code)] // For a `make` a build starts; only the tests use it so far.
    pub fn configure_make(&self, cmd: &mut Command) {
        let flags = self.makeflags();
        cmd.env("MAKEFLAGS", &flags);
        cmd.env("MFLAGS", &flags);
        self.configure(cmd);
    }

    /// Takes a token if one is there, without waiting.
    ///
    /// `None` means the pool is empty: its tokens are all held, by this
    /// process or by the processes it was handed to. Where tokens cannot be
    /// taken without waiting (an inherited `R,W` pool on macOS), or when
    /// reading the pool fails, the token returned is a token in name only
    /// and nothing is counted: a jobserver that does not work must not stop
    /// a build.
    pub fn try_acquire(&self) -> Option<Token> {
        let byte = match self.0.take() {
            imp::Take::Token(byte) => Some(byte),
            imp::Take::Empty => return None,
            imp::Take::Uncounted => None,
        };
        Some(Token {
            pool: self.clone(),
            byte,
        })
    }
}

#[cfg(unix)]
mod imp {
    use super::Auth;
    use oscall::fs::unix::OpenOptionsExt;
    use oscall::fs::{FileType, OpenOptions};
    use oscall::{AsHandle, BorrowedHandle, ErrorKind, OwnedHandle};
    use std::io;
    use std::os::unix::process::CommandExt;
    use std::process::Command;
    use std::sync::Arc;

    /// The byte of a token, as the `jobserver` crate writes it.
    const TOKEN: u8 = b'|';

    pub enum Take {
        Token(u8),
        Empty,
        /// The pool cannot be counted from: go ahead without a token.
        Uncounted,
    }

    pub struct Pool {
        /// The value of `--jobserver-auth=` for children.
        auth: String,
        /// The descriptors children inherit, for the `R,W` form. Both are
        /// blocking, as make expects them, and close-on-exec except in the
        /// children they are given to.
        child_fds: Option<(i32, i32)>,
        /// Where this process takes tokens from: an open file description
        /// of the pipe that is this process's own, so that it can be
        /// non-blocking without the children's being so. `None` when there
        /// is no way to have one.
        take: Option<OwnedHandle>,
        /// Where they are given back, when that is not `take` itself.
        give: Option<OwnedHandle>,
        /// The descriptors of `child_fds` when this process opened them.
        _owned: Vec<OwnedHandle>,
    }

    fn raw(handle: &OwnedHandle) -> i32 {
        handle.as_handle().as_raw()
    }

    /// Whether `fd` is an open descriptor of a pipe or a FIFO.
    fn is_pipe(fd: i32) -> bool {
        // SAFETY: the handle is only used for this one call; a number that
        // is not an open descriptor makes it fail.
        let handle = unsafe { BorrowedHandle::borrow_raw(fd) };
        oscall::fs::handle_metadata(handle).is_ok_and(|m| m.file_type() == FileType::Fifo)
    }

    impl Pool {
        pub fn create(tokens: usize) -> io::Result<Pool> {
            let mut random = [0u8; 8];
            oscall::rand::fill(&mut random)?;
            let path = std::env::temp_dir().join(format!(
                "ship-jobserver-{}-{:016x}",
                std::process::id(),
                u64::from_ne_bytes(random)
            ));
            // Fails if anything has the name already: nothing is followed.
            oscall::fs::unix::mkfifo(&path, 0o600)?;
            let opened = (|| {
                // First the end that is both: with it open, neither of the
                // two below waits for the other.
                let rw = OpenOptions::new().read(true).write(true).no_follow(true);
                let own = oscall::fs::open(&path, &rw.nonblocking(true))?;
                let read = oscall::fs::open(&path, &OpenOptions::new().read(true))?;
                let write = oscall::fs::open(&path, &OpenOptions::new().write(true))?;
                Ok::<_, oscall::Error>((own, read, write))
            })();
            // Only the descriptors are needed from here on.
            let _ = oscall::fs::remove_file(&path);
            let (own, read, write) = opened?;
            if [&own, &read, &write]
                .iter()
                .any(|handle| !is_pipe(raw(handle)))
            {
                return Err(io::Error::other("the jobserver FIFO was replaced"));
            }
            let bytes = vec![TOKEN; tokens];
            let mut written = 0;
            while written < bytes.len() {
                match oscall::io::write(&own, &bytes[written..]) {
                    Ok(n) => written += n,
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(e) => return Err(e.into()),
                }
            }
            Ok(Pool {
                auth: format!("{},{}", raw(&read), raw(&write)),
                child_fds: Some((raw(&read), raw(&write))),
                take: Some(own),
                give: None,
                _owned: vec![read, write],
            })
        }

        /// The pool a value of `--jobserver-auth=` names.
        pub fn inherit(value: &str) -> Option<Pool> {
            match Auth::parse(value)? {
                Auth::Fifo(path) => {
                    let rw = OpenOptions::new().read(true).write(true);
                    let own = oscall::fs::open(path.as_str(), &rw.nonblocking(true)).ok()?;
                    is_pipe(raw(&own)).then(|| Pool {
                        auth: format!("fifo:{path}"),
                        child_fds: None,
                        take: Some(own),
                        give: None,
                        _owned: Vec::new(),
                    })
                }
                Auth::Fds(read, write) => {
                    if !is_pipe(read) || !is_pipe(write) {
                        return None;
                    }
                    for fd in [read, write] {
                        // SAFETY: just checked to be open; used for this
                        // call only.
                        let handle = unsafe { BorrowedHandle::borrow_raw(fd) };
                        let _ = oscall::io::set_inheritable(handle, false);
                    }
                    let (take, give) = reopen(read, write);
                    Some(Pool {
                        auth: format!("{read},{write}"),
                        child_fds: Some((read, write)),
                        take,
                        give,
                        _owned: Vec::new(),
                    })
                }
            }
        }

        pub fn auth(&self) -> &str {
            &self.auth
        }

        pub fn take(&self) -> Take {
            let Some(take) = &self.take else {
                return Take::Uncounted;
            };
            let mut byte = [0u8; 1];
            loop {
                return match oscall::io::read(take, &mut byte) {
                    Ok(1) => Take::Token(byte[0]),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => Take::Empty,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    // Every writer gone, or an error: nothing to count on.
                    _ => Take::Uncounted,
                };
            }
        }

        pub fn give(&self, byte: u8) {
            let Some(give) = self.give.as_ref().or(self.take.as_ref()) else {
                return;
            };
            // A token that cannot be given back is lost; that only makes
            // the build narrower. A pipe has room for what was taken out.
            while let Err(e) = oscall::io::write(give, &[byte]) {
                if e.kind() != ErrorKind::Interrupted {
                    break;
                }
            }
        }

        /// Lets the process `cmd` starts inherit the descriptors, and keeps
        /// `pool` (this pool) alive for as long as `cmd` is.
        pub fn inherit_into(&self, cmd: &mut Command, pool: &Arc<Pool>) {
            let Some((read, write)) = self.child_fds else {
                return;
            };
            let pool = Arc::clone(pool);
            let inherit = move || {
                let _keep = &pool;
                for fd in [read, write] {
                    // SAFETY: the pool, which the closure holds, keeps both
                    // descriptors open (or never closes them, when they were
                    // inherited).
                    let handle = unsafe { BorrowedHandle::borrow_raw(fd) };
                    oscall::io::set_inheritable(handle, true)?;
                }
                Ok(())
            };
            // SAFETY: the closure runs in the child between fork and exec,
            // where it only calls fcntl on two descriptors: nothing that
            // allocates or takes a lock. The flag is cleared in the child
            // alone, so no other process this one starts gets the pipe.
            unsafe {
                cmd.pre_exec(inherit);
            }
        }
    }

    /// Opens the pipe behind two inherited descriptors a second time, for
    /// reads and writes that do not wait.
    #[cfg(target_os = "linux")]
    fn reopen(read: i32, write: i32) -> (Option<OwnedHandle>, Option<OwnedHandle>) {
        // A new open file description, with its own O_NONBLOCK: setting it
        // on the inherited one would set it for make and for every other
        // process sharing the pipe, and the makes before 4.4 fail on a read
        // that does not wait.
        let open = |fd: i32, options: OpenOptions| {
            oscall::fs::open(
                format!("/proc/self/fd/{fd}").as_str(),
                &options.nonblocking(true),
            )
            .ok()
            .filter(|handle| is_pipe(raw(handle)))
        };
        match (
            open(read, OpenOptions::new().read(true)),
            open(write, OpenOptions::new().write(true)),
        ) {
            (Some(take), Some(give)) => (Some(take), Some(give)),
            _ => (None, None),
        }
    }

    /// macOS has no way to: opening `/dev/fd/N` there duplicates the
    /// descriptor, open file description included.
    #[cfg(not(target_os = "linux"))]
    fn reopen(_read: i32, _write: i32) -> (Option<OwnedHandle>, Option<OwnedHandle>) {
        (None, None)
    }
}

/// The pool as a named semaphore.
#[cfg(windows)]
mod imp {
    use oscall::sync::windows::Semaphore;
    use std::io;
    use std::time::Duration;

    pub enum Take {
        Token(u8),
        Empty,
        /// The pool cannot be counted from: go ahead without a token.
        Uncounted,
    }

    pub struct Pool {
        /// The value of `--jobserver-auth=` for children.
        name: String,
        semaphore: Semaphore,
    }

    impl Pool {
        pub fn create(tokens: usize) -> io::Result<Pool> {
            let mut random = [0u8; 8];
            oscall::rand::fill(&mut random)?;
            let name = format!(
                "ship-jobserver-{}-{:016x}",
                std::process::id(),
                u64::from_ne_bytes(random)
            );
            let tokens = i32::try_from(tokens).map_err(io::Error::other)?;
            // The most there can be at once: the tokens, and the one of this
            // process, which it gives to a job and which the job's process
            // may put in the pool while it has nothing to do with it.
            let (semaphore, created) = Semaphore::create(name.as_str(), tokens, tokens + 1)?;
            if !created {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            Ok(Pool { name, semaphore })
        }

        /// The pool a value of `--jobserver-auth=` names.
        pub fn inherit(value: &str) -> Option<Pool> {
            Some(Pool {
                name: value.to_string(),
                semaphore: Semaphore::open(value).ok()?,
            })
        }

        pub fn auth(&self) -> &str {
            &self.name
        }

        pub fn take(&self) -> Take {
            match self.semaphore.wait(Some(Duration::ZERO)) {
                Ok(true) => Take::Token(0),
                Ok(false) => Take::Empty,
                Err(_) => Take::Uncounted,
            }
        }

        pub fn give(&self, _byte: u8) {
            // A token that cannot be given back is lost; that only makes the
            // build narrower.
            let _ = self.semaphore.release(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn makeflags_values() {
        assert_eq!(auth_value("-j --jobserver-auth=3,4"), Some("3,4"));
        // What cargo and this module write on Windows.
        assert_eq!(
            auth_value("-j --jobserver-fds=ship-1-ab --jobserver-auth=ship-1-ab"),
            Some("ship-1-ab")
        );
        // The last one wins, `auth` over `fds`, and more flags may follow.
        assert_eq!(
            auth_value("w --jobserver-auth=a --jobserver-fds=b --jobserver-auth=c -- V=1"),
            Some("c")
        );
        assert_eq!(
            auth_value("-j8 --jobserver-fds=gmake_1 -k"),
            Some("gmake_1")
        );
        assert_eq!(auth_value("-j8"), None);
        assert_eq!(auth_value("--jobserver-auth="), None);
        assert_eq!(auth_value(""), None);
    }

    #[cfg(unix)]
    #[test]
    fn unix_values() {
        let parse_makeflags = |flags| Auth::parse(auth_value(flags)?);
        let fds = |r, w| Some(Auth::Fds(r, w));
        assert_eq!(parse_makeflags("-j --jobserver-auth=3,4"), fds(3, 4));
        // What cargo and this module write.
        assert_eq!(
            parse_makeflags("-j --jobserver-fds=5,6 --jobserver-auth=5,6"),
            fds(5, 6)
        );
        // The old spelling alone, and more flags after it.
        assert_eq!(
            parse_makeflags("w -j8 --jobserver-fds=3,4 --no-print-directory"),
            fds(3, 4)
        );
        // The last one wins, and `auth` over `fds`.
        assert_eq!(
            parse_makeflags("--jobserver-auth=3,4 --jobserver-fds=9,9 --jobserver-auth=7,8"),
            fds(7, 8)
        );
        assert_eq!(
            parse_makeflags(" -j4 --jobserver-auth=fifo:/tmp/GMfifo123 -- V=1"),
            Some(Auth::Fifo("/tmp/GMfifo123".into()))
        );
        // A recipe that may not use the jobserver.
        assert_eq!(parse_makeflags("-j --jobserver-auth=-2,-2"), None);
        assert_eq!(parse_makeflags("-j8"), None);
        assert_eq!(parse_makeflags(""), None);
        assert_eq!(parse_makeflags("--jobserver-auth="), None);
        assert_eq!(parse_makeflags("--jobserver-auth=fifo:"), None);
        assert_eq!(parse_makeflags("--jobserver-auth=3"), None);
        assert_eq!(parse_makeflags("--jobserver-auth=a,b"), None);
    }

    use std::process::Stdio;

    fn drain(pool: &Jobserver) -> Vec<Token> {
        std::iter::from_fn(|| pool.try_acquire()).collect()
    }

    #[test]
    fn tokens() {
        let pool = Jobserver::new(4).unwrap();
        assert!(pool.makeflags().starts_with("-j --jobserver-fds="));
        let held = drain(&pool);
        assert_eq!(held.len(), 3);
        assert!(pool.try_acquire().is_none());
        drop(held);
        assert_eq!(drain(&pool).len(), 3);
        // One job: the creator's own token and no other.
        assert!(Jobserver::new(1).unwrap().try_acquire().is_none());
        assert!(Jobserver::new(0).unwrap().try_acquire().is_none());
    }

    /// The variable that turns [`client_helper`] into a jobserver
    /// client taking that many tokens.
    const TAKE: &str = "SHIP_TEST_JOBSERVER_TAKE";

    /// A child that takes `take` tokens from the jobserver in its
    /// environment, prints them, and gives them back: this test binary
    /// itself, running only [`client_helper`].
    fn client(take: usize) -> Command {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "sched::jobserver::tests::client_helper"])
            .args(["--nocapture", "--test-threads=1"])
            .env(TAKE, take.to_string())
            .stdin(Stdio::null());
        cmd
    }

    /// What the client printed: its tokens, or `None` when it could not
    /// reach the pool.
    fn printed(out: &std::process::Output) -> Option<String> {
        // The test harness prints its own text around ours.
        let stdout = String::from_utf8_lossy(&out.stdout);
        let (_, rest) = stdout.split_once("tokens:")?;
        Some(rest.lines().next().unwrap_or("").to_string())
    }

    /// Not a test of its own: the body of the child [`client`] starts.
    #[test]
    fn client_helper() {
        let Ok(take) = std::env::var(TAKE) else {
            return;
        };
        let flags = std::env::var("CARGO_MAKEFLAGS").unwrap();
        let auth = flags.rsplit("--jobserver-auth=").next().unwrap();
        let take = take.parse().unwrap();
        #[cfg(unix)]
        unix::take_and_return(auth, take);
        #[cfg(windows)]
        windows::take_and_return(auth, take);
    }

    #[test]
    fn child_takes_and_returns_tokens() {
        let pool = Jobserver::new(4).unwrap();
        let mut cmd = client(3);
        pool.configure(&mut cmd);
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(printed(&out).as_deref(), Some("|||"), "{out:?}");
        // All of them came back.
        assert_eq!(drain(&pool).len(), 3);
    }

    #[test]
    fn child_shares_the_pool_with_us() {
        let pool = Jobserver::new(3).unwrap();
        // One of the two tokens is ours: the child gets the other and
        // waits for a second one until we let go.
        let ours = pool.try_acquire().unwrap();
        let mut cmd = client(2);
        pool.configure(&mut cmd);
        let child = cmd.stdout(Stdio::piped()).spawn().unwrap();
        // The child has taken the token left when the pool is empty;
        // then it waits for ours.
        let start = std::time::Instant::now();
        loop {
            match pool.try_acquire() {
                None => break,
                Some(token) => drop(token),
            }
            assert!(start.elapsed().as_secs() < 30, "the child takes nothing");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        drop(ours);
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(printed(&out).as_deref(), Some("||"), "{out:?}");
        assert_eq!(drain(&pool).len(), 2);
    }

    #[test]
    fn make_flags() {
        let pool = Jobserver::new(2).unwrap();
        let mut cmd = Command::new("true");
        pool.configure_make(&mut cmd);
        let env = |name: &str| {
            cmd.get_envs()
                .find(|(key, _)| *key == name)
                .and_then(|(_, value)| value)
                .map(|value| value.to_string_lossy().into_owned())
        };
        let flags = Some(pool.makeflags());
        assert_eq!(env("CARGO_MAKEFLAGS"), flags);
        assert_eq!(env("MAKEFLAGS"), flags);
        assert_eq!(env("MFLAGS"), flags);
    }

    #[cfg(unix)]
    mod unix {
        use super::*;

        #[test]
        fn descriptors() {
            // The flags name two different descriptors.
            let flags = Jobserver::new(4).unwrap().makeflags();
            let Some(Auth::Fds(read, write)) = auth_value(&flags).and_then(Auth::parse) else {
                panic!("{flags}");
            };
            assert_ne!(read, write);
        }

        /// Takes `take` tokens from the pool the flags name, the way another
        /// implementation of the protocol does, says so, and gives them back.
        pub fn take_and_return(auth: &str, take: usize) {
            use std::io::{Read, Write};
            use std::mem::ManuallyDrop;
            use std::os::fd::FromRawFd;
            use std::os::unix::fs::FileTypeExt;
            let (r, w) = auth.split_once(',').unwrap();
            let open = |fd: &str| {
                // SAFETY: the descriptor is only used if it turns out to be
                // a pipe, and is never closed here.
                let file =
                    ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd.parse().unwrap()) });
                let fifo = file.metadata().is_ok_and(|m| m.file_type().is_fifo());
                fifo.then_some(file)
            };
            let (Some(mut r), Some(mut w)) = (open(r), open(w)) else {
                println!("no pool");
                return;
            };
            let mut got = Vec::new();
            while got.len() < take {
                let mut byte = [0u8];
                match r.read(&mut byte) {
                    Ok(1) => got.push(byte[0]),
                    Ok(_) => panic!("the pool was closed"),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(e) => panic!("{e}"),
                }
            }
            println!("tokens:{}", String::from_utf8_lossy(&got));
            w.write_all(&got).unwrap();
        }

        #[test]
        fn only_configured_children_inherit() {
            let pool = Jobserver::new(2).unwrap();
            // The same client, told where the pool is but not given it.
            let mut cmd = client(1);
            cmd.env("CARGO_MAKEFLAGS", pool.makeflags());
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "{out:?}");
            assert_eq!(printed(&out), None, "{out:?}");
            assert_eq!(drain(&pool).len(), 1);
        }

        #[test]
        fn inherited_descriptors() {
            let parent = Jobserver::new(3).unwrap();
            let pool = Jobserver::from_makeflags(&parent.makeflags()).unwrap();
            assert_eq!(pool.makeflags(), parent.makeflags());
            if cfg!(target_os = "linux") {
                // The same tokens, through a description of our own.
                let token = pool.try_acquire().unwrap();
                let rest = drain(&parent);
                assert_eq!(rest.len(), 1);
                assert!(pool.try_acquire().is_none());
                drop((token, rest));
                assert_eq!(drain(&parent).len(), 2);
            } else {
                // Not counted, and nothing is taken.
                let _token = pool.try_acquire().unwrap();
                assert_eq!(drain(&parent).len(), 2);
            }
            // It is handed down like the parent's.
            let mut cmd = client(2);
            pool.configure(&mut cmd);
            let out = cmd.output().unwrap();
            assert_eq!(printed(&out).as_deref(), Some("||"), "{out:?}");
            // Descriptors that are not pipes, or not open.
            assert!(Jobserver::from_makeflags("--jobserver-auth=0,999999").is_none());
            let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
            let fd = std::os::fd::AsRawFd::as_raw_fd(&file);
            assert!(Jobserver::from_makeflags(&format!("--jobserver-auth={fd},{fd}")).is_none());
        }

        #[test]
        fn inherited_fifo() {
            let path = std::env::temp_dir().join(format!("ship-test-fifo-{}", std::process::id()));
            let _ = std::fs::remove_file(&path);
            oscall::fs::unix::mkfifo(&path, 0o600).unwrap();
            let flags = format!("-j3 --jobserver-auth=fifo:{}", path.display());
            let pool = Jobserver::from_makeflags(&flags).unwrap();
            assert!(pool.try_acquire().is_none());
            // What make would have put there.
            let make = Jobserver::from_makeflags(&flags).unwrap();
            make.0.give(b'+');
            make.0.give(b'+');
            let held = drain(&pool);
            assert_eq!(held.len(), 2);
            drop(held);
            assert_eq!(drain(&make).len(), 2);
            assert_eq!(
                pool.makeflags(),
                format!(
                    "-j --jobserver-fds=fifo:{0} --jobserver-auth=fifo:{0}",
                    path.display()
                )
            );
            std::fs::remove_file(&path).unwrap();
            assert!(Jobserver::from_makeflags(&flags).is_none());
        }
    }

    #[cfg(windows)]
    mod windows {
        use super::*;
        use oscall::sync::windows::Semaphore;
        use std::time::Duration;

        /// Long enough for a loaded machine, short enough for a test that
        /// fails.
        const PATIENCE: Duration = Duration::from_secs(60);

        /// Takes `take` tokens from the semaphore called `auth`, waiting for
        /// them, says so, and gives them back.
        pub fn take_and_return(auth: &str, take: usize) {
            let Ok(pool) = Semaphore::open(auth) else {
                println!("no pool");
                return;
            };
            for _ in 0..take {
                assert!(pool.wait(Some(PATIENCE)).unwrap(), "no token came");
            }
            println!("tokens:{}", "|".repeat(take));
            for _ in 0..take {
                pool.release(1).unwrap();
            }
        }

        /// A pool of another program, as GNU make names its own.
        #[test]
        fn inherited_semaphore() {
            let name = format!("gmake_semaphore_ship_test_{}", std::process::id());
            let flags = format!("w -j3 --jobserver-auth={name} --no-print-directory");
            assert!(Jobserver::from_makeflags(&flags).is_none());
            let (make, created) = Semaphore::create(name.as_str(), 2, 2).unwrap();
            assert!(created);
            let pool = Jobserver::from_makeflags(&flags).unwrap();
            let held = drain(&pool);
            assert_eq!(held.len(), 2);
            assert!(!make.wait(Some(Duration::ZERO)).unwrap());
            drop(held);
            // It is handed down under the same name.
            assert_eq!(
                pool.makeflags(),
                format!("-j --jobserver-fds={name} --jobserver-auth={name}")
            );
            let mut cmd = client(2);
            pool.configure(&mut cmd);
            let out = cmd.output().unwrap();
            assert_eq!(printed(&out).as_deref(), Some("||"), "{out:?}");
            // Both are back: a third release would be one too many.
            assert!(make.release(1).is_err());
        }

        /// The semaphore is gone with the pool.
        #[test]
        fn nothing_is_left() {
            let pool = Jobserver::new(2).unwrap();
            let flags = pool.makeflags();
            assert!(Jobserver::from_makeflags(&flags).is_some());
            drop(pool);
            assert!(Jobserver::from_makeflags(&flags).is_none());
            let mut cmd = client(1);
            cmd.env("CARGO_MAKEFLAGS", flags);
            let out = cmd.output().unwrap();
            assert_eq!(printed(&out), None, "{out:?}");
        }

        /// The pipes of a Unix-like make are not a semaphore.
        #[test]
        fn other_forms() {
            for value in ["3,4", "-2,-2", "fifo:/tmp/GMfifo1"] {
                let flags = format!("-j --jobserver-auth={value}");
                assert!(Jobserver::from_makeflags(&flags).is_none(), "{value}");
            }
        }
    }
}
