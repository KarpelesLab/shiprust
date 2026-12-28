//! Talking to the compiler: everything `ship` needs to know about `rustc`
//! and exchange with it, short of deciding what to build.
//!
//! - [`version`]: who the compiler is (`rustc -vV`), also for `rustdoc`.
//! - [`target`]: what a target looks like (file names, sysroot, `cfg`s),
//!   asked in one compiler run the way cargo does, and the names of the files
//!   a compilation leaves behind.
//! - [`cache`]: keeps the answers of the two above between builds.
//! - [`diag`]: the JSON the compiler writes on stderr: diagnostics, artifact
//!   notifications, future-incompatibility reports; counting, the summary
//!   lines, de-duplication and replay of stored diagnostics.
//! - [`depinfo`]: the Makefile-style `.d` file of `--emit=dep-info`.
//! - [`color`]: whether to colour, and the compiler arguments that follow.
//! - [`flags`]: `RUSTFLAGS` and `CARGO_ENCODED_RUSTFLAGS`.
//!
//! The module depends only on `std` and [`crate::json`].

pub mod cache;
pub mod color;
pub mod depinfo;
pub mod diag;
pub mod flags;
pub mod target;
pub mod version;

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Why the compiler could not be asked something.
#[derive(Debug)]
pub enum Error {
    /// The program could not be started.
    Spawn {
        /// The program that was to run.
        program: PathBuf,
        /// What the system said.
        source: io::Error,
    },
    /// The program ran and failed.
    Failed {
        /// The program and its arguments.
        command: String,
        /// Its exit status, as text.
        status: String,
        /// What it wrote on stderr.
        stderr: String,
    },
    /// The program's output was not what `ship` expects.
    Parse {
        /// What was being read (`rustc -vV`, ...).
        what: &'static str,
        /// What is wrong with it.
        detail: String,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Spawn { program, source } => {
                write!(f, "could not run `{}`: {source}", program.display())
            }
            Error::Failed {
                command,
                status,
                stderr,
            } => {
                write!(f, "`{command}` failed ({status})")?;
                let stderr = stderr.trim_end();
                if !stderr.is_empty() {
                    write!(f, "\n{stderr}")?;
                }
                Ok(())
            }
            Error::Parse { what, detail } => {
                write!(f, "unexpected output from `{what}`: {detail}")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Spawn { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// What a finished program wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Captured {
    pub stdout: String,
    pub stderr: String,
}

/// Runs `program` with `args` and an empty stdin, and collects what it
/// writes. A failing exit status is an error.
pub(crate) fn run(program: &Path, args: &[String]) -> Result<Captured, Error> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|source| Error::Spawn {
            program: program.to_path_buf(),
            source,
        })?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if !output.status.success() {
        return Err(Error::Failed {
            command: format!("{} {}", program.display(), args.join(" ")),
            status: output.status.to_string(),
            stderr,
        });
    }
    Ok(Captured { stdout, stderr })
}

/// Where `program` is: itself when it is a path, else the first match on
/// `PATH` (with `.exe` tried too on Windows). `None` when no such file.
pub fn resolve_program(program: &Path) -> Option<PathBuf> {
    let with_exe = |p: &Path| -> Option<PathBuf> {
        if p.is_file() {
            return Some(p.to_path_buf());
        }
        if cfg!(windows) && p.extension().is_none() {
            let exe = p.with_extension("exe");
            if exe.is_file() {
                return Some(exe);
            }
        }
        None
    };
    if program.components().count() != 1 {
        return with_exe(program);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .find_map(|dir| with_exe(&dir.join(program)))
}

#[cfg(test)]
pub(crate) mod testutil {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A directory of its own under the system's temporary directory,
    /// removed when dropped.
    pub struct TempDir(PathBuf);

    impl TempDir {
        pub fn new(tag: &str) -> TempDir {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.subsec_nanos());
            let dir = std::env::temp_dir().join(format!(
                "ship-rustc-{tag}-{}-{}-{nanos}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }

        pub fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The compiler the tests run: `rustc` from `PATH`.
    pub fn rustc() -> PathBuf {
        PathBuf::from("rustc")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_rustc_on_path() {
        let found = resolve_program(Path::new("rustc")).expect("rustc on PATH");
        assert!(found.is_file());
        assert_eq!(
            resolve_program(Path::new("no-such-program-ship-test")),
            None
        );
        assert_eq!(resolve_program(&found), Some(found));
    }

    #[test]
    fn failure_is_reported_with_stderr() {
        let err = run(&testutil::rustc(), &["--no-such-option".to_string()]).unwrap_err();
        let text = err.to_string();
        assert!(matches!(err, Error::Failed { .. }), "{text}");
        assert!(text.contains("--no-such-option"), "{text}");
        let err = run(Path::new("no-such-program-ship-test"), &[]).unwrap_err();
        assert!(matches!(err, Error::Spawn { .. }));
    }
}
