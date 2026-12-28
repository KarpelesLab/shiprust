//! Who the compiler is: the output of `rustc -vV`.
//!
//! `rustdoc -vV` prints the same shape, so [`Version::query`] serves both.

use std::path::Path;

use super::Error;
use super::cache::Cache;

/// The release channel a compiler was built for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    /// A release without a suffix, such as `1.95.0`.
    Stable,
    /// `1.96.0-beta.3`.
    Beta,
    /// `1.97.0-nightly`.
    Nightly,
    /// `1.97.0-dev` and any other suffix: a locally built compiler.
    Dev,
}

impl Channel {
    /// `stable`, `beta`, `nightly` or `dev`.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn as_str(self) -> &'static str {
        match self {
            Channel::Stable => "stable",
            Channel::Beta => "beta",
            Channel::Nightly => "nightly",
            Channel::Dev => "dev",
        }
    }

    /// Whether `-Z` flags and `#![feature]` are accepted (leaving
    /// `RUSTC_BOOTSTRAP` aside).
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn allows_unstable(self) -> bool {
        matches!(self, Channel::Nightly | Channel::Dev)
    }
}

/// What `rustc -vV` (or `rustdoc -vV`) says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    /// The whole output, as printed.
    pub verbose: String,
    /// The first line: `rustc 1.95.0 (abcdef012 2026-01-01)`.
    pub short: String,
    /// `binary:`, `rustc` or `rustdoc`.
    pub binary: String,
    /// `release:`, such as `1.97.0-nightly`.
    pub release: String,
    /// The first number of the release.
    pub major: u64,
    /// The second number of the release.
    pub minor: u64,
    /// The third number of the release.
    pub patch: u64,
    /// What follows the `-` in the release (`beta.3`, `nightly`), if any.
    pub pre: Option<String>,
    /// The channel, from the release's suffix.
    pub channel: Channel,
    /// `host:`, the triple the compiler itself runs on.
    pub host: String,
    /// `commit-hash:`, unless missing or `unknown`.
    pub commit_hash: Option<String>,
    /// `commit-date:`, unless missing or `unknown`.
    pub commit_date: Option<String>,
    /// `LLVM version:`, if printed.
    pub llvm_version: Option<String>,
}

impl Version {
    /// Reads the output of `-vV`.
    pub fn parse(verbose: &str) -> Result<Version, Error> {
        let bad = |detail: String| Error::Parse {
            what: "rustc -vV",
            detail,
        };
        let mut lines = verbose.lines();
        let short = lines
            .next()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .ok_or_else(|| bad("no output".into()))?;
        let field = |name: &str| -> Option<&str> {
            verbose.lines().skip(1).find_map(|line| {
                let (key, value) = line.split_once(':')?;
                (key.trim() == name).then(|| value.trim())
            })
        };
        let known = |name: &str| -> Option<String> {
            field(name)
                .filter(|v| !v.is_empty() && *v != "unknown")
                .map(str::to_string)
        };
        let release = field("release").ok_or_else(|| bad("no `release:` line".into()))?;
        let host = field("host")
            .filter(|h| !h.is_empty())
            .ok_or_else(|| bad("no `host:` line".into()))?;
        let (numbers, pre) = match release.split_once('-') {
            Some((numbers, pre)) => (numbers, Some(pre.to_string())),
            None => (release, None),
        };
        let mut parts = numbers.split('.').map(str::parse::<u64>);
        let (Some(Ok(major)), Some(Ok(minor)), Some(Ok(patch)), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(bad(format!("release `{release}` is not a version")));
        };
        let channel = match pre.as_deref() {
            None => Channel::Stable,
            Some(p) if p == "beta" || p.starts_with("beta.") => Channel::Beta,
            Some("nightly") => Channel::Nightly,
            Some(_) => Channel::Dev,
        };
        Ok(Version {
            verbose: verbose.to_string(),
            short: short.to_string(),
            binary: field("binary")
                .map(str::to_string)
                .unwrap_or_else(|| short.split(' ').next().unwrap_or_default().to_string()),
            release: release.to_string(),
            major,
            minor,
            patch,
            pre,
            channel,
            host: host.to_string(),
            commit_hash: known("commit-hash"),
            commit_date: known("commit-date"),
            llvm_version: known("LLVM version"),
        })
    }

    /// Runs `<program> -vV` (through `cache`) and reads the answer. `program`
    /// is `rustc` or `rustdoc`; a `rustdoc` asked through a cache must use a
    /// cache loaded for `rustdoc`.
    pub fn query(program: &Path, cache: &mut Cache) -> Result<Version, Error> {
        let out = cache.run(program, &["-vV".to_string()], "")?;
        Version::parse(&out.stdout)
    }

    /// Whether the release is at least `major.minor.patch`, whatever the
    /// channel.
    pub fn at_least(&self, major: u64, minor: u64, patch: u64) -> bool {
        (self.major, self.minor, self.patch) >= (major, minor, patch)
    }
}

#[cfg(test)]
mod tests {
    use super::super::testutil;
    use super::*;

    const STABLE: &str = "rustc 1.101.0 (4fe83d837 2026-12-22)\n\
binary: rustc\n\
commit-hash: 4fe83d837d4fb63f0c49e9bf5c74ea07cb8ced25\n\
commit-date: 2026-12-22\n\
host: x86_64-unknown-linux-gnu\n\
release: 1.101.0\n\
LLVM version: 23.1.8\n";

    #[test]
    fn parses_stable() {
        let v = Version::parse(STABLE).unwrap();
        assert_eq!(v.short, "rustc 1.101.0 (4fe83d837 2026-12-22)");
        assert_eq!(v.binary, "rustc");
        assert_eq!(v.release, "1.101.0");
        assert_eq!((v.major, v.minor, v.patch), (1, 101, 0));
        assert_eq!(v.pre, None);
        assert_eq!(v.channel, Channel::Stable);
        assert_eq!(v.host, "x86_64-unknown-linux-gnu");
        assert_eq!(
            v.commit_hash.as_deref(),
            Some("4fe83d837d4fb63f0c49e9bf5c74ea07cb8ced25")
        );
        assert_eq!(v.commit_date.as_deref(), Some("2026-12-22"));
        assert_eq!(v.llvm_version.as_deref(), Some("23.1.8"));
        assert!(v.at_least(1, 95, 0));
        assert!(v.at_least(1, 101, 0));
        assert!(!v.at_least(1, 101, 1));
        assert!(!v.channel.allows_unstable());
    }

    #[test]
    fn parses_channels() {
        let with = |release: &str| {
            Version::parse(&format!(
                "rustc {release}\r\nbinary: rustc\r\ncommit-hash: unknown\r\n\
                 commit-date: unknown\r\nhost: x86_64-pc-windows-msvc\r\nrelease: {release}\r\n"
            ))
            .unwrap()
        };
        let beta = with("1.102.0-beta.3");
        assert_eq!(beta.channel, Channel::Beta);
        assert_eq!(beta.pre.as_deref(), Some("beta.3"));
        assert_eq!(beta.host, "x86_64-pc-windows-msvc");
        assert_eq!(beta.commit_hash, None);
        assert_eq!(beta.commit_date, None);
        assert_eq!(beta.llvm_version, None);
        assert_eq!(with("1.102.0-beta").channel, Channel::Beta);
        let nightly = with("1.103.0-nightly");
        assert_eq!(nightly.channel, Channel::Nightly);
        assert!(nightly.channel.allows_unstable());
        assert_eq!((nightly.major, nightly.minor), (1, 103));
        assert_eq!(with("1.103.0-dev").channel, Channel::Dev);
        assert_eq!(with("1.103.0-custom").channel.as_str(), "dev");
    }

    #[test]
    fn rejects_garbage() {
        assert!(Version::parse("").is_err());
        assert!(Version::parse("rustc 1.0.0\nhost: x\n").is_err());
        assert!(Version::parse("rustc 1.0.0\nrelease: 1.0.0\n").is_err());
        assert!(Version::parse("rustc 1.0\nrelease: 1.0\nhost: x\n").is_err());
        assert!(Version::parse("rustc x\nrelease: 1.a.0\nhost: x\n").is_err());
    }

    #[test]
    fn real_rustc_and_rustdoc() {
        let v = Version::query(&testutil::rustc(), &mut Cache::disabled()).unwrap();
        assert!(v.short.starts_with("rustc "), "{}", v.short);
        assert_eq!(v.binary, "rustc");
        assert!(v.at_least(1, 95, 0), "{}", v.release);
        assert!(v.host.contains(std::env::consts::ARCH), "{}", v.host);
        assert!(v.release.starts_with(&format!("{}.{}.", v.major, v.minor)));
        // rustdoc is not part of every installation.
        if let Ok(doc) = Version::query(Path::new("rustdoc"), &mut Cache::disabled()) {
            assert_eq!(doc.binary, "rustdoc");
            assert_eq!(doc.release, v.release);
            assert_eq!(doc.host, v.host);
        }
    }
}
