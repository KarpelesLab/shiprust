//! Why resolving failed.

use crate::manifest;
use crate::registry;
use std::fmt;
use std::path::PathBuf;

/// Why the dependency graph, or its features, could not be resolved. The
/// messages follow cargo's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    /// A manifest cannot be used: a path dependency, or the `Cargo.toml` of
    /// an unpacked crate. `context` says who needs it, when someone does.
    Manifest {
        /// What was being done, such as ``failed to load `b` as a
        /// dependency of package `a v0.1.0 (/a)` ``.
        context: Option<String>,
        /// What is wrong with the manifest.
        error: manifest::Error,
    },
    /// The build needs something `ship` does not do yet. The message names
    /// the dependency or the manifest key.
    Unsupported(String),
    /// The existing lock file cannot be read.
    Lock {
        /// The lock file.
        path: PathBuf,
        /// What is wrong with it.
        message: String,
    },
    /// `--locked` (or `--frozen`) was given and the lock file is missing or
    /// would have to change.
    Locked {
        /// The lock file.
        path: PathBuf,
        /// Whether there is no lock file at all.
        missing: bool,
    },
    /// No set of versions satisfies every requirement. The message names
    /// the packages and the requirements in conflict, as cargo does.
    Conflict(String),
    /// A dependency cycle, a package that cannot be told apart from another
    /// in a lock file, a checksum that changed: the graph is not usable.
    Graph(String),
    /// A git repository could not be fetched, or does not have what a
    /// dependency follows in it.
    Git {
        /// Who needs it: ``failed to get `b` as a dependency of package
        /// `a v0.1.0 (/a)` `` and the name of the dependency, when someone
        /// does.
        context: Option<(String, String)>,
        /// The repository as cargo names it there: the URL, `?tag=v1` for
        /// what is followed, `#rev` for what `--precise` asked for.
        url: String,
        /// What went wrong.
        message: String,
    },
    /// The registry could not answer (the network, the server, a checksum).
    Registry(registry::Error),
    /// Offline, and these are not in the cache: index entries or crate
    /// files, each as a noun phrase.
    Offline(Vec<String>),
    /// The features asked for on the command line cannot be had.
    Features(String),
}

impl ResolveError {
    /// A failed registry request: the offline ones are kept apart so that
    /// several can be reported together.
    pub(super) fn registry(errors: Vec<registry::Error>) -> ResolveError {
        let mut missing = Vec::new();
        for error in &errors {
            match error {
                registry::Error::Offline(what) => missing.push(what.clone()),
                other => return ResolveError::Registry(other.clone()),
            }
        }
        missing.sort();
        missing.dedup();
        ResolveError::Offline(missing)
    }
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ResolveError::Manifest { context, error } => match context {
                Some(context) => write!(f, "{context}\n\nCaused by:\n  {error}"),
                None => write!(f, "{error}"),
            },
            ResolveError::Unsupported(what) => f.write_str(what),
            ResolveError::Lock { path, message } => {
                write!(
                    f,
                    "failed to parse lock file at: {}\n\nCaused by:\n  {message}",
                    path.display()
                )
            }
            ResolveError::Locked {
                path,
                missing: true,
            } => write!(
                f,
                "cannot create the lock file {} because --locked was passed to prevent this\n\
                 If you want to try to generate the lock file without accessing the network, \
                 remove the --locked flag and use --offline instead.",
                path.display()
            ),
            ResolveError::Locked {
                path,
                missing: false,
            } => write!(
                f,
                "cannot update the lock file {} because --locked was passed to prevent this\n\
                 If you want to try to generate the lock file without accessing the network, \
                 remove the --locked flag and use --offline instead.",
                path.display()
            ),
            ResolveError::Conflict(message)
            | ResolveError::Graph(message)
            | ResolveError::Features(message) => f.write_str(message),
            ResolveError::Git {
                context,
                url,
                message,
            } => {
                if let Some((context, name)) = context {
                    write!(
                        f,
                        "{context}\n\nCaused by:\n  failed to load source for dependency \
                         `{name}`\n\nCaused by:\n  "
                    )?;
                }
                write!(f, "unable to update {url}\n\nCaused by:\n  {message}")
            }
            ResolveError::Registry(error) => write!(f, "{error}"),
            ResolveError::Offline(missing) => {
                write!(
                    f,
                    "ship is offline (--offline) and its cache does not hold everything \
                     this needs; run once with network access. Missing:"
                )?;
                for what in missing {
                    write!(f, "\n  {what}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for ResolveError {}

impl From<registry::Error> for ResolveError {
    fn from(error: registry::Error) -> ResolveError {
        ResolveError::registry(vec![error])
    }
}

impl From<manifest::Error> for ResolveError {
    fn from(error: manifest::Error) -> ResolveError {
        ResolveError::Manifest {
            context: None,
            error,
        }
    }
}
