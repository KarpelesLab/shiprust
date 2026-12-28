//! Versions and version requirements, with cargo's semantics.
//!
//! This follows the `semver` crate that cargo uses, rule for rule:
//!
//! - [`Version`] is a SemVer 2.0 version. Its order is the SemVer precedence,
//!   then the build metadata (which SemVer itself ignores), so that the order
//!   agrees with equality.
//! - [`VersionReq`] is what a manifest writes in `version = "..."`: a comma
//!   separated list of comparators that must all hold. A bare version is a
//!   caret requirement.
//! - [`Compat`] is the "semver-compatible" range a version belongs to. A
//!   dependency graph holds at most one version of a package per range.

use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

/// Why a version or a version requirement could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(String);

impl Error {
    fn new(message: impl Into<String>) -> Error {
        Error(message.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

/// The part of a version being parsed, for error messages.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pos {
    Major,
    Minor,
    Patch,
    Pre,
    Build,
}

impl fmt::Display for Pos {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Pos::Major => "major version number",
            Pos::Minor => "minor version number",
            Pos::Patch => "patch version number",
            Pos::Pre => "pre-release identifier",
            Pos::Build => "build metadata",
        })
    }
}

/// The pre-release part of a version: `alpha.1` in `1.0.0-alpha.1`.
///
/// Empty for a release. A release is greater than any of its pre-releases.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct Prerelease(String);

impl Prerelease {
    /// No pre-release: a normal release.
    pub const EMPTY: Prerelease = Prerelease(String::new());

    /// Checks `text` (dot-separated identifiers of ASCII letters, digits and
    /// `-`; numeric ones without leading zeros). The empty string is valid.
    pub fn new(text: &str) -> Result<Prerelease, Error> {
        let (pre, rest) = identifier(text, Pos::Pre)?;
        match rest.chars().next() {
            None => Ok(Prerelease(pre.to_string())),
            Some(c) => Err(Error::new(format!(
                "unexpected character {c:?} after {}",
                Pos::Pre
            ))),
        }
    }

    /// The text, without the leading `-`.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this is a normal release.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Display for Prerelease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl PartialOrd for Prerelease {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Prerelease {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self.is_empty(), other.is_empty()) {
            (true, true) => return Ordering::Equal,
            (true, false) => return Ordering::Greater,
            (false, true) => return Ordering::Less,
            (false, false) => {}
        }
        let mut rhs = other.0.split('.');
        for l in self.0.split('.') {
            let Some(r) = rhs.next() else {
                return Ordering::Greater;
            };
            let ordering = match (all_digits(l), all_digits(r)) {
                // No leading zeros, so the longer number is the larger one.
                (true, true) => l.len().cmp(&r.len()).then_with(|| l.cmp(r)),
                (true, false) => return Ordering::Less,
                (false, true) => return Ordering::Greater,
                (false, false) => l.cmp(r),
            };
            if ordering != Ordering::Equal {
                return ordering;
            }
        }
        if rhs.next().is_none() {
            Ordering::Equal
        } else {
            Ordering::Less
        }
    }
}

/// The build metadata of a version: `build.5` in `1.0.0+build.5`.
///
/// It plays no part in matching a requirement. It does take part in equality
/// and, as in the `semver` crate, in ordering.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct BuildMetadata(String);

impl BuildMetadata {
    /// No build metadata.
    pub const EMPTY: BuildMetadata = BuildMetadata(String::new());

    /// Checks `text` (dot-separated identifiers of ASCII letters, digits and
    /// `-`). The empty string is valid.
    pub fn new(text: &str) -> Result<BuildMetadata, Error> {
        let (build, rest) = identifier(text, Pos::Build)?;
        match rest.chars().next() {
            None => Ok(BuildMetadata(build.to_string())),
            Some(c) => Err(Error::new(format!(
                "unexpected character {c:?} after {}",
                Pos::Build
            ))),
        }
    }

    /// The text, without the leading `+`.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether there is no build metadata.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Display for BuildMetadata {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl PartialOrd for BuildMetadata {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for BuildMetadata {
    fn cmp(&self, other: &Self) -> Ordering {
        let mut rhs = other.0.split('.');
        for l in self.0.split('.') {
            let Some(r) = rhs.next() else {
                return Ordering::Greater;
            };
            let ordering = match (all_digits(l), all_digits(r)) {
                (true, true) => {
                    // 0 < 00 < 1 < 01 < 001 < 2 < 02 < 002 < 10
                    let lv = l.trim_start_matches('0');
                    let rv = r.trim_start_matches('0');
                    lv.len()
                        .cmp(&rv.len())
                        .then_with(|| lv.cmp(rv))
                        .then_with(|| l.len().cmp(&r.len()))
                }
                (true, false) => return Ordering::Less,
                (false, true) => return Ordering::Greater,
                (false, false) => l.cmp(r),
            };
            if ordering != Ordering::Equal {
                return ordering;
            }
        }
        if rhs.next().is_none() {
            Ordering::Equal
        } else {
            Ordering::Less
        }
    }
}

fn all_digits(s: &str) -> bool {
    s.bytes().all(|b| b.is_ascii_digit())
}

/// A SemVer 2.0 version: `major.minor.patch[-pre][+build]`.
///
/// The order is the SemVer precedence (a pre-release sorts before its
/// release; pre-release identifiers compare numerically when both are
/// numbers, numbers before words), then the build metadata.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version {
    /// Incompatible changes.
    pub major: u64,
    /// Compatible additions.
    pub minor: u64,
    /// Compatible fixes.
    pub patch: u64,
    /// The pre-release, empty for a release.
    pub pre: Prerelease,
    /// The build metadata, usually empty.
    pub build: BuildMetadata,
}

impl Version {
    /// The release `major.minor.patch`.
    pub const fn new(major: u64, minor: u64, patch: u64) -> Version {
        Version {
            major,
            minor,
            patch,
            pre: Prerelease::EMPTY,
            build: BuildMetadata::EMPTY,
        }
    }

    /// Parses a full version. All three numbers are required and nothing may
    /// surround them, not even spaces.
    pub fn parse(text: &str) -> Result<Version, Error> {
        if text.is_empty() {
            return Err(Error::new("empty string, expected a semver version"));
        }
        let (major, text) = number(text, Pos::Major)?;
        let text = dot(text, Pos::Major)?;
        let (minor, text) = number(text, Pos::Minor)?;
        let text = dot(text, Pos::Minor)?;
        let (patch, text) = number(text, Pos::Patch)?;
        let mut pos = Pos::Patch;
        let (pre, text) = match text.strip_prefix('-') {
            Some(text) => {
                pos = Pos::Pre;
                let (pre, text) = identifier(text, pos)?;
                if pre.is_empty() {
                    return Err(empty_segment(pos));
                }
                (Prerelease(pre.to_string()), text)
            }
            None => (Prerelease::EMPTY, text),
        };
        let (build, text) = match text.strip_prefix('+') {
            Some(text) => {
                pos = Pos::Build;
                let (build, text) = identifier(text, pos)?;
                if build.is_empty() {
                    return Err(empty_segment(pos));
                }
                (BuildMetadata(build.to_string()), text)
            }
            None => (BuildMetadata::EMPTY, text),
        };
        if let Some(c) = text.chars().next() {
            return Err(Error::new(format!(
                "unexpected character {c:?} after {pos}"
            )));
        }
        Ok(Version {
            major,
            minor,
            patch,
            pre,
            build,
        })
    }

    /// Whether this is a pre-release (`1.0.0-rc.1`).
    pub fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }

    /// The semver-compatible range this version belongs to: its leftmost
    /// non-zero number. See [`Compat`].
    pub fn compat(&self) -> Compat {
        if self.major != 0 {
            Compat::Major(self.major)
        } else if self.minor != 0 {
            Compat::Minor(self.minor)
        } else {
            Compat::Patch(self.patch)
        }
    }

    /// Whether the two versions are semver-compatible, which means cargo
    /// refuses to have both in one dependency graph: `1.2.0` and `1.9.3`,
    /// `0.2.1` and `0.2.7`, but not `0.2.1` and `0.3.0`, nor `0.0.1` and
    /// `0.0.2`. Pre-release and build metadata play no part.
    pub fn is_compatible_with(&self, other: &Version) -> bool {
        self.compat() == other.compat()
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.pre.is_empty() {
            write!(f, "-{}", self.pre)?;
        }
        if !self.build.is_empty() {
            write!(f, "+{}", self.build)?;
        }
        Ok(())
    }
}

impl FromStr for Version {
    type Err = Error;

    fn from_str(s: &str) -> Result<Version, Error> {
        Version::parse(s)
    }
}

/// A range of semver-compatible versions: all the versions sharing the same
/// leftmost non-zero number (`1.x.y`, `0.3.x`, `0.0.7`).
///
/// A caret requirement never spans two ranges, and cargo allows one version
/// of a package per range in a dependency graph, so `(name, source, Compat)`
/// is the key a resolver activates packages under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Compat {
    /// `major.*.*`, for a major of at least 1.
    Major(u64),
    /// `0.minor.*`, for a minor of at least 1.
    Minor(u64),
    /// `0.0.patch` alone.
    Patch(u64),
}

/// The operator of a [`Comparator`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Op {
    /// `=1.2.3`: exactly that version; with parts left out, any value there.
    Exact,
    /// `>1.2.3`
    Greater,
    /// `>=1.2.3`
    GreaterEq,
    /// `<1.2.3`
    Less,
    /// `<=1.2.3`
    LessEq,
    /// `~1.2.3`: only the last number given may grow.
    Tilde,
    /// `^1.2.3`, also what a bare `1.2.3` means: semver-compatible updates.
    Caret,
    /// `1.2.*`, `1.*`: any value at the position of the `*`.
    Wildcard,
}

/// One comparator of a [`VersionReq`], such as `>=1.2` or `^0.3.1-rc.1`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Comparator {
    /// The operator.
    pub op: Op,
    /// The major number, always given.
    pub major: u64,
    /// The minor number, if given.
    pub minor: Option<u64>,
    /// The patch number, if given. Only with a minor number.
    pub patch: Option<u64>,
    /// The pre-release. Only with a patch number.
    pub pre: Prerelease,
}

impl Comparator {
    /// Parses a single comparator, like `>=1.2.3` or `1.*`.
    pub fn parse(text: &str) -> Result<Comparator, Error> {
        let text = text.trim_start_matches(' ');
        let (comparator, pos, rest) = comparator(text)?;
        match rest.chars().next() {
            None => Ok(comparator),
            Some(c) => Err(Error::new(format!(
                "unexpected character {c:?} after {pos}"
            ))),
        }
    }

    /// Whether `version` satisfies this comparator, including the rule on
    /// pre-releases described at [`VersionReq::matches`].
    pub fn matches(&self, version: &Version) -> bool {
        self.matches_numbers(version)
            && (version.pre.is_empty() || self.allows_prerelease_of(version))
    }

    /// The comparison itself, without the pre-release opt-in rule.
    fn matches_numbers(&self, ver: &Version) -> bool {
        match self.op {
            Op::Exact | Op::Wildcard => self.matches_exact(ver),
            Op::Greater => self.matches_greater(ver),
            Op::GreaterEq => self.matches_exact(ver) || self.matches_greater(ver),
            Op::Less => self.matches_less(ver),
            Op::LessEq => self.matches_exact(ver) || self.matches_less(ver),
            Op::Tilde => self.matches_tilde(ver),
            Op::Caret => self.matches_caret(ver),
        }
    }

    fn matches_exact(&self, ver: &Version) -> bool {
        ver.major == self.major
            && self.minor.is_none_or(|minor| ver.minor == minor)
            && self.patch.is_none_or(|patch| ver.patch == patch)
            && ver.pre == self.pre
    }

    fn matches_greater(&self, ver: &Version) -> bool {
        if ver.major != self.major {
            return ver.major > self.major;
        }
        match self.minor {
            None => return false,
            Some(minor) if ver.minor != minor => return ver.minor > minor,
            Some(_) => {}
        }
        match self.patch {
            None => return false,
            Some(patch) if ver.patch != patch => return ver.patch > patch,
            Some(_) => {}
        }
        ver.pre > self.pre
    }

    fn matches_less(&self, ver: &Version) -> bool {
        if ver.major != self.major {
            return ver.major < self.major;
        }
        match self.minor {
            None => return false,
            Some(minor) if ver.minor != minor => return ver.minor < minor,
            Some(_) => {}
        }
        match self.patch {
            None => return false,
            Some(patch) if ver.patch != patch => return ver.patch < patch,
            Some(_) => {}
        }
        ver.pre < self.pre
    }

    fn matches_tilde(&self, ver: &Version) -> bool {
        if ver.major != self.major {
            return false;
        }
        if self.minor.is_some_and(|minor| ver.minor != minor) {
            return false;
        }
        if let Some(patch) = self.patch
            && ver.patch != patch
        {
            return ver.patch > patch;
        }
        ver.pre >= self.pre
    }

    fn matches_caret(&self, ver: &Version) -> bool {
        if ver.major != self.major {
            return false;
        }
        let Some(minor) = self.minor else {
            return true;
        };
        let Some(patch) = self.patch else {
            return if self.major > 0 {
                ver.minor >= minor
            } else {
                ver.minor == minor
            };
        };
        if self.major > 0 {
            if ver.minor != minor {
                return ver.minor > minor;
            } else if ver.patch != patch {
                return ver.patch > patch;
            }
        } else if minor > 0 {
            if ver.minor != minor {
                return false;
            } else if ver.patch != patch {
                return ver.patch > patch;
            }
        } else if ver.minor != minor || ver.patch != patch {
            return false;
        }
        ver.pre >= self.pre
    }

    /// Whether this comparator opts in to the pre-releases of `ver`'s
    /// `major.minor.patch`.
    fn allows_prerelease_of(&self, ver: &Version) -> bool {
        self.major == ver.major
            && self.minor == Some(ver.minor)
            && self.patch == Some(ver.patch)
            && !self.pre.is_empty()
    }
}

impl fmt::Display for Comparator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let op = match self.op {
            Op::Exact => "=",
            Op::Greater => ">",
            Op::GreaterEq => ">=",
            Op::Less => "<",
            Op::LessEq => "<=",
            Op::Tilde => "~",
            Op::Caret => "^",
            Op::Wildcard => "",
        };
        write!(f, "{op}{}", self.major)?;
        match (self.minor, self.patch) {
            (Some(minor), Some(patch)) => {
                write!(f, ".{minor}.{patch}")?;
                if !self.pre.is_empty() {
                    write!(f, "-{}", self.pre)?;
                }
            }
            (Some(minor), None) => {
                write!(f, ".{minor}")?;
                if self.op == Op::Wildcard {
                    f.write_str(".*")?;
                }
            }
            (None, _) => {
                if self.op == Op::Wildcard {
                    f.write_str(".*")?;
                }
            }
        }
        Ok(())
    }
}

impl FromStr for Comparator {
    type Err = Error;

    fn from_str(s: &str) -> Result<Comparator, Error> {
        Comparator::parse(s)
    }
}

/// A version requirement, as written in a manifest: `1.2`, `^0.3.1`,
/// `>=1.2, <1.5`, `~1.2.3`, `=1.0.0`, `1.*`, `*`.
///
/// It is a list of comparators that must all hold. The requirement `*` is
/// the empty list.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct VersionReq {
    /// The comparators, all of which a version must satisfy.
    pub comparators: Vec<Comparator>,
}

impl VersionReq {
    /// The requirement `*`: any version that is not a pre-release.
    pub const STAR: VersionReq = VersionReq {
        comparators: Vec::new(),
    };

    /// The most comparators one requirement may have.
    const MAX_COMPARATORS: usize = 32;

    /// Parses a requirement.
    ///
    /// Comparators are separated by commas. Spaces are allowed around a
    /// comparator and between its operator and its version, nowhere else. A
    /// comparator without an operator is a caret one, or a wildcard one if
    /// it holds a `*` (`x` and `X` are accepted for `*`). A `*` in place of
    /// the major number must be the whole requirement.
    pub fn parse(text: &str) -> Result<VersionReq, Error> {
        let text = text.trim_start_matches(' ');
        if let Some(rest) = wildcard(text) {
            let rest = rest.trim_start_matches(' ');
            return if rest.is_empty() {
                Ok(VersionReq::STAR)
            } else if rest.starts_with(',') {
                Err(wildcard_not_alone(text))
            } else {
                Err(Error::new(
                    "unexpected character after wildcard in version req",
                ))
            };
        }
        let mut comparators = Vec::new();
        let mut text = text;
        loop {
            let (comparator, pos, rest) = match comparator(text) {
                Ok(parsed) => parsed,
                Err(error) => {
                    if let Some(rest) = wildcard(text) {
                        let rest = rest.trim_start_matches(' ');
                        if rest.is_empty() || rest.starts_with(',') {
                            return Err(wildcard_not_alone(text));
                        }
                    }
                    return Err(error);
                }
            };
            comparators.push(comparator);
            if rest.is_empty() {
                return Ok(VersionReq { comparators });
            }
            let Some(rest) = rest.strip_prefix(',') else {
                let c = rest.chars().next().unwrap_or(' ');
                return Err(Error::new(format!(
                    "expected comma after {pos}, found {c:?}"
                )));
            };
            if comparators.len() == VersionReq::MAX_COMPARATORS {
                return Err(Error::new("excessive number of version comparators"));
            }
            text = rest.trim_start_matches(' ');
        }
    }

    /// The requirement `=version`, which only that version satisfies (build
    /// metadata aside): what a lock file pins a dependency to.
    pub fn exact(version: &Version) -> VersionReq {
        VersionReq {
            comparators: vec![Comparator {
                op: Op::Exact,
                major: version.major,
                minor: Some(version.minor),
                patch: Some(version.patch),
                pre: version.pre.clone(),
            }],
        }
    }

    /// Whether `version` satisfies every comparator.
    ///
    /// A pre-release version is special: it also needs one comparator that
    /// names a pre-release of the very same `major.minor.patch`. So
    /// `1.0.0-beta.2` satisfies `>=1.0.0-beta.1` but not `>=0.9`, and `*`
    /// matches no pre-release at all. Build metadata is ignored.
    pub fn matches(&self, version: &Version) -> bool {
        self.comparators.iter().all(|c| c.matches_numbers(version))
            && (version.pre.is_empty()
                || self
                    .comparators
                    .iter()
                    .any(|c| c.allows_prerelease_of(version)))
    }
}

impl fmt::Display for VersionReq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.comparators.is_empty() {
            return f.write_str("*");
        }
        for (i, comparator) in self.comparators.iter().enumerate() {
            if i > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{comparator}")?;
        }
        Ok(())
    }
}

impl FromStr for VersionReq {
    type Err = Error;

    fn from_str(s: &str) -> Result<VersionReq, Error> {
        VersionReq::parse(s)
    }
}

fn wildcard_not_alone(input: &str) -> Error {
    let wildcard = input.chars().next().unwrap_or('*');
    Error::new(format!(
        "wildcard req ({wildcard}) must be the only comparator in the version req"
    ))
}

fn empty_segment(pos: Pos) -> Error {
    Error::new(format!("empty identifier segment in {pos}"))
}

/// Reads a number without leading zeros off the front of `input`.
fn number(input: &str, pos: Pos) -> Result<(u64, &str), Error> {
    let mut len = 0;
    let mut value = 0u64;
    while let Some(&digit) = input.as_bytes().get(len) {
        if !digit.is_ascii_digit() {
            break;
        }
        if value == 0 && len > 0 {
            return Err(Error::new(format!("invalid leading zero in {pos}")));
        }
        value = value
            .checked_mul(10)
            .and_then(|v| v.checked_add(u64::from(digit - b'0')))
            .ok_or_else(|| Error::new(format!("value of {pos} exceeds u64::MAX")))?;
        len += 1;
    }
    if len > 0 {
        Ok((value, &input[len..]))
    } else if let Some(c) = input.chars().next() {
        Err(Error::new(format!(
            "unexpected character {c:?} while parsing {pos}"
        )))
    } else {
        Err(Error::new(format!(
            "unexpected end of input while parsing {pos}"
        )))
    }
}

/// Requires the `.` that follows the number at `pos`.
fn dot(input: &str, pos: Pos) -> Result<&str, Error> {
    if let Some(rest) = input.strip_prefix('.') {
        Ok(rest)
    } else if let Some(c) = input.chars().next() {
        Err(Error::new(format!(
            "unexpected character {c:?} after {pos}"
        )))
    } else {
        Err(Error::new(format!(
            "unexpected end of input while parsing {pos}"
        )))
    }
}

/// Reads dot-separated identifiers off the front of `input`, returning them
/// and what follows. Returns an empty identifier if `input` starts with
/// neither an identifier character nor a dot.
fn identifier(input: &str, pos: Pos) -> Result<(&str, &str), Error> {
    let bytes = input.as_bytes();
    let mut done = 0;
    let mut segment = 0;
    let mut has_nondigit = false;
    loop {
        match bytes.get(done + segment) {
            Some(b'A'..=b'Z' | b'a'..=b'z' | b'-') => {
                segment += 1;
                has_nondigit = true;
            }
            Some(b'0'..=b'9') => segment += 1,
            boundary => {
                if segment == 0 {
                    if done == 0 && boundary != Some(&b'.') {
                        return Ok(("", input));
                    }
                    return Err(empty_segment(pos));
                }
                if pos == Pos::Pre && segment > 1 && !has_nondigit && bytes[done] == b'0' {
                    return Err(Error::new(format!("invalid leading zero in {pos}")));
                }
                done += segment;
                if boundary == Some(&b'.') {
                    done += 1;
                    segment = 0;
                    has_nondigit = false;
                } else {
                    return Ok(input.split_at(done));
                }
            }
        }
    }
}

/// Strips a wildcard (`*`, `x` or `X`) off the front of `input`.
fn wildcard(input: &str) -> Option<&str> {
    input
        .strip_prefix('*')
        .or_else(|| input.strip_prefix('x'))
        .or_else(|| input.strip_prefix('X'))
}

/// Strips an operator off the front of `input`. No operator means caret.
fn op(input: &str) -> (Op, &str) {
    if let Some(rest) = input.strip_prefix(">=") {
        (Op::GreaterEq, rest)
    } else if let Some(rest) = input.strip_prefix("<=") {
        (Op::LessEq, rest)
    } else if let Some(rest) = input.strip_prefix('=') {
        (Op::Exact, rest)
    } else if let Some(rest) = input.strip_prefix('>') {
        (Op::Greater, rest)
    } else if let Some(rest) = input.strip_prefix('<') {
        (Op::Less, rest)
    } else if let Some(rest) = input.strip_prefix('~') {
        (Op::Tilde, rest)
    } else if let Some(rest) = input.strip_prefix('^') {
        (Op::Caret, rest)
    } else {
        (Op::Caret, input)
    }
}

/// Reads one comparator off the front of `input`, returning it, the last
/// part of it that was read, and what follows (spaces skipped).
fn comparator(input: &str) -> Result<(Comparator, Pos, &str), Error> {
    let (mut op, text) = op(input);
    let default_op = input.len() == text.len();
    let text = text.trim_start_matches(' ');

    let mut pos = Pos::Major;
    let (major, text) = number(text, pos)?;
    let mut has_wildcard = false;

    let (minor, text) = match text.strip_prefix('.') {
        Some(text) => {
            pos = Pos::Minor;
            if let Some(text) = wildcard(text) {
                has_wildcard = true;
                if default_op {
                    op = Op::Wildcard;
                }
                (None, text)
            } else {
                let (minor, text) = number(text, pos)?;
                (Some(minor), text)
            }
        }
        None => (None, text),
    };

    let (patch, text) = match text.strip_prefix('.') {
        Some(text) => {
            pos = Pos::Patch;
            if let Some(text) = wildcard(text) {
                if default_op {
                    op = Op::Wildcard;
                }
                (None, text)
            } else if has_wildcard {
                return Err(Error::new(
                    "unexpected character after wildcard in version req",
                ));
            } else {
                let (patch, text) = number(text, pos)?;
                (Some(patch), text)
            }
        }
        None => (None, text),
    };

    let (pre, text) = match text.strip_prefix('-') {
        Some(text) if patch.is_some() => {
            pos = Pos::Pre;
            let (pre, text) = identifier(text, pos)?;
            if pre.is_empty() {
                return Err(empty_segment(pos));
            }
            (Prerelease(pre.to_string()), text)
        }
        _ => (Prerelease::EMPTY, text),
    };

    let text = match text.strip_prefix('+') {
        Some(text) if patch.is_some() => {
            pos = Pos::Build;
            let (build, text) = identifier(text, pos)?;
            if build.is_empty() {
                return Err(empty_segment(pos));
            }
            text
        }
        _ => text,
    };

    let text = text.trim_start_matches(' ');
    let comparator = Comparator {
        op,
        major,
        minor,
        patch,
        pre,
    };
    Ok((comparator, pos, text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap_or_else(|e| panic!("version {text:?}: {e}"))
    }

    fn req(text: &str) -> VersionReq {
        VersionReq::parse(text).unwrap_or_else(|e| panic!("req {text:?}: {e}"))
    }

    fn version_err(text: &str) -> String {
        Version::parse(text).unwrap_err().to_string()
    }

    fn req_err(text: &str) -> String {
        VersionReq::parse(text).unwrap_err().to_string()
    }

    /// Checks which of `versions` satisfy `text`.
    #[track_caller]
    fn check(text: &str, yes: &[&str], no: &[&str]) {
        let req = req(text);
        for version in yes {
            assert!(req.matches(&v(version)), "{text} should match {version}");
        }
        for version in no {
            assert!(
                !req.matches(&v(version)),
                "{text} should not match {version}"
            );
        }
    }

    #[test]
    fn version_parses_and_displays() {
        let version = v("1.2.3");
        assert_eq!(version, Version::new(1, 2, 3));
        assert!(!version.is_prerelease());

        let version = v("1.2.3-alpha.1+build.5");
        assert_eq!((version.major, version.minor, version.patch), (1, 2, 3));
        assert_eq!(version.pre.as_str(), "alpha.1");
        assert_eq!(version.build.as_str(), "build.5");
        assert!(version.is_prerelease());

        for text in [
            "0.0.0",
            "1.2.3",
            "1.2.3-alpha1",
            "1.2.3+build5",
            "1.2.3+5build",
            "1.2.3-alpha1+build5",
            "1.2.3-1.alpha1.9+build5.7.3aedf",
            "1.2.3-0a.alpha1.9+05build.7.3aedf",
            "0.4.0-beta.1+0851523",
            "1.1.0-beta-10",
            "1.0.0--",
            "1.0.0-0",
            "1.0.0+001",
            "18446744073709551615.0.0",
            "1.0.0-99999999999999999999999",
        ] {
            assert_eq!(v(text).to_string(), text);
            assert_eq!(text.parse::<Version>().unwrap(), v(text));
        }
    }

    #[test]
    fn version_errors() {
        assert_eq!(version_err(""), "empty string, expected a semver version");
        assert_eq!(
            version_err("  "),
            "unexpected character ' ' while parsing major version number"
        );
        assert_eq!(
            version_err("1"),
            "unexpected end of input while parsing major version number"
        );
        assert_eq!(
            version_err("1.2"),
            "unexpected end of input while parsing minor version number"
        );
        assert_eq!(
            version_err("1.2.3-"),
            "empty identifier segment in pre-release identifier"
        );
        assert_eq!(
            version_err("a.b.c"),
            "unexpected character 'a' while parsing major version number"
        );
        assert_eq!(
            version_err("1.2.3 abc"),
            "unexpected character ' ' after patch version number"
        );
        assert_eq!(
            version_err("1.2.3-01"),
            "invalid leading zero in pre-release identifier"
        );
        assert_eq!(
            version_err("1.2.3++"),
            "empty identifier segment in build metadata"
        );
        assert_eq!(
            version_err("07"),
            "invalid leading zero in major version number"
        );
        assert_eq!(
            version_err("111111111111111111111.0.0"),
            "value of major version number exceeds u64::MAX"
        );
        assert_eq!(
            version_err("8\0"),
            "unexpected character '\\0' after major version number"
        );
        assert_eq!(
            version_err("1.2.3-a..b"),
            "empty identifier segment in pre-release identifier"
        );
        assert_eq!(
            version_err("1.2.3-a_b"),
            "unexpected character '_' after pre-release identifier"
        );
        for text in [" 1.2.3", "1.2.3 ", "v1.2.3", "1.2.3.4", "1.02.3", "1.2.3+"] {
            assert!(Version::parse(text).is_err(), "{text:?} should not parse");
        }
    }

    #[test]
    fn version_order_follows_semver_precedence() {
        // The example of the SemVer 2.0 specification, section 11.
        let ordered = [
            "0.0.0",
            "0.0.1",
            "0.1.0",
            "0.9.0",
            "0.10.0",
            "1.0.0-0",
            "1.0.0-9",
            "1.0.0-10",
            "1.0.0--",
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.1.0",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
            "1.0.1",
            "1.2.0",
            "2.0.0-a",
            "2.0.0",
            "10.0.0",
        ];
        for (i, a) in ordered.iter().enumerate() {
            for (j, b) in ordered.iter().enumerate() {
                assert_eq!(v(a).cmp(&v(b)), i.cmp(&j), "{a} against {b}");
            }
        }
        // Numeric identifiers of any size compare as numbers.
        assert!(v("1.0.0-99999999999999999999") < v("1.0.0-100000000000000000000"));
    }

    #[test]
    fn build_metadata_orders_but_does_not_match() {
        let ordered = [
            "1.0.0",
            "1.0.0+0",
            "1.0.0+00",
            "1.0.0+1",
            "1.0.0+01",
            "1.0.0+001",
            "1.0.0+2",
            "1.0.0+02",
            "1.0.0+10",
            "1.0.0+10.1",
            "1.0.0+a",
            "1.0.0+a.b",
            "1.0.0+b",
        ];
        for (i, a) in ordered.iter().enumerate() {
            for (j, b) in ordered.iter().enumerate() {
                assert_eq!(v(a).cmp(&v(b)), i.cmp(&j), "{a} against {b}");
            }
        }
        assert_ne!(v("1.0.0+a"), v("1.0.0+b"));
        assert!(v("1.0.0-rc.1+zzz") < v("1.0.0+a"));

        check("=1.0.0", &["1.0.0", "1.0.0+anything"], &[]);
        check("1.0.0+ignored", &["1.0.0", "1.4.0+other"], &["2.0.0"]);
        assert_eq!(req("=1.0.0+ignored").to_string(), "=1.0.0");
    }

    #[test]
    fn compatibility_ranges() {
        assert_eq!(v("1.2.3").compat(), Compat::Major(1));
        assert_eq!(v("0.2.3").compat(), Compat::Minor(2));
        assert_eq!(v("0.0.3").compat(), Compat::Patch(3));
        assert_eq!(v("0.0.0").compat(), Compat::Patch(0));
        assert_eq!(v("2.0.0-rc.1+b").compat(), Compat::Major(2));

        let compatible = |a: &str, b: &str| v(a).is_compatible_with(&v(b));
        assert!(compatible("1.2.0", "1.9.3"));
        assert!(compatible("1.0.0-alpha", "1.0.0"));
        assert!(compatible("0.2.1", "0.2.7"));
        assert!(compatible("0.0.1", "0.0.1+b"));
        assert!(!compatible("1.2.0", "2.0.0"));
        assert!(!compatible("0.2.1", "0.3.0"));
        assert!(!compatible("0.0.1", "0.0.2"));
        assert!(!compatible("0.1.0", "1.0.0"));
        assert!(!compatible("0.0.1", "0.1.0"));

        // A caret requirement never spans two ranges.
        for (text, version) in [("1.2", "1.2.0"), ("0.2", "0.2.0"), ("0.0.3", "0.0.3")] {
            let range = v(version).compat();
            for other in [
                "0.0.3", "0.0.4", "0.2.0", "0.2.9", "0.3.0", "1.2.0", "1.9.0",
            ] {
                if req(text).matches(&v(other)) {
                    assert_eq!(v(other).compat(), range, "{text} matched {other}");
                }
            }
        }
    }

    /// The table of the Cargo Book, "Default requirements".
    #[test]
    fn caret_and_bare_requirements() {
        // 1.2.3  :=  >=1.2.3, <2.0.0
        check(
            "1.2.3",
            &["1.2.3", "1.2.4", "1.3.0", "1.99.99"],
            &["1.2.2", "1.1.9", "2.0.0", "0.9.9"],
        );
        // 1.2  :=  >=1.2.0, <2.0.0
        check("1.2", &["1.2.0", "1.9.0"], &["1.1.9", "2.0.0"]);
        // 1  :=  >=1.0.0, <2.0.0
        check("1", &["1.0.0", "1.9.9"], &["0.9.9", "2.0.0"]);
        // 0.2.3  :=  >=0.2.3, <0.3.0
        check("0.2.3", &["0.2.3", "0.2.99"], &["0.2.2", "0.3.0", "1.2.3"]);
        // 0.2  :=  >=0.2.0, <0.3.0
        check("0.2", &["0.2.0", "0.2.9"], &["0.1.9", "0.3.0"]);
        // 0.0.3  :=  >=0.0.3, <0.0.4
        check("0.0.3", &["0.0.3"], &["0.0.2", "0.0.4", "0.1.0"]);
        // 0.0  :=  >=0.0.0, <0.1.0
        check("0.0", &["0.0.0", "0.0.9"], &["0.1.0", "1.0.0"]);
        // 0  :=  >=0.0.0, <1.0.0
        check("0", &["0.0.0", "0.0.9", "0.9.9"], &["1.0.0"]);

        // `^` spells out the default.
        for text in ["1.2.3", "1.2", "1", "0.2.3", "0.2", "0.0.3", "0.0", "0"] {
            assert_eq!(req(text), req(&format!("^{text}")));
            assert_eq!(req(text).to_string(), format!("^{text}"));
        }
    }

    /// The Cargo Book, "Tilde requirements".
    #[test]
    fn tilde_requirements() {
        // ~1.2.3  := >=1.2.3, <1.3.0
        check("~1.2.3", &["1.2.3", "1.2.9"], &["1.2.2", "1.3.0", "2.0.0"]);
        // ~1.2    := >=1.2.0, <1.3.0
        check("~1.2", &["1.2.0", "1.2.9"], &["1.1.9", "1.3.0"]);
        // ~1      := >=1.0.0, <2.0.0
        check("~1", &["1.0.0", "1.9.9"], &["0.9.9", "2.0.0"]);
        check("~0.0.3", &["0.0.3", "0.0.9"], &["0.0.2", "0.1.0"]);
        assert_eq!(req("~1.2.3").to_string(), "~1.2.3");
        assert_eq!(req("~ 1").to_string(), "~1");
    }

    /// The Cargo Book, "Wildcard requirements".
    #[test]
    fn wildcard_requirements() {
        // *     := >=0.0.0
        check("*", &["0.0.0", "0.0.1", "1.2.3", "99.0.0"], &["1.0.0-rc.1"]);
        // 1.*   := >=1.0.0, <2.0.0
        check("1.*", &["1.0.0", "1.9.9"], &["0.9.9", "2.0.0"]);
        // 1.2.* := >=1.2.0, <1.3.0
        check("1.2.*", &["1.2.0", "1.2.9"], &["1.1.9", "1.3.0"]);
        check("1.*.*", &["1.0.0", "1.9.9"], &["2.0.0"]);
        check("0.*", &["0.0.0", "0.9.9"], &["1.0.0"]);

        assert_eq!(req("*"), VersionReq::STAR);
        assert_eq!(req(" * "), VersionReq::STAR);
        assert_eq!(req("x"), VersionReq::STAR);
        assert_eq!(req("X"), VersionReq::STAR);
        assert_eq!(req("1.x"), req("1.*"));
        assert_eq!(req("1.2.X"), req("1.2.*"));
        assert_eq!(req("1.*").comparators[0].op, Op::Wildcard);

        assert_eq!(req("*").to_string(), "*");
        assert_eq!(req("1.*").to_string(), "1.*");
        assert_eq!(req("1.2.*").to_string(), "1.2.*");
        assert_eq!(req("1.*.*").to_string(), "1.*");

        // With an operator the `*` only stands for the parts left out.
        assert_eq!(req(">=1.*").to_string(), ">=1");
        assert_eq!(req("=1.2.*").to_string(), "=1.2");
        check(">1.*", &["2.0.0"], &["1.0.0", "1.9.9"]);
    }

    /// The Cargo Book, "Comparison requirements" and "Multiple version
    /// requirements".
    #[test]
    fn comparison_requirements() {
        check(">= 1.2.0", &["1.2.0", "1.2.1", "9.0.0"], &["1.1.9"]);
        check("> 1", &["2.0.0", "3.1.4"], &["1.0.0", "1.9.9", "0.9.0"]);
        check("< 2", &["1.9.9", "0.0.1"], &["2.0.0", "2.0.1"]);
        check("= 1.2.3", &["1.2.3"], &["1.2.4", "1.2.2"]);
        check("<=1.2", &["1.2.0", "1.2.9", "1.1.0", "0.1.0"], &["1.3.0"]);
        check(">1.2", &["1.3.0", "2.0.0"], &["1.2.0", "1.2.9"]);
        check(">=1.2", &["1.2.0", "1.2.9", "1.3.0"], &["1.1.9"]);
        check("<1.2", &["1.1.9", "0.9.0"], &["1.2.0", "1.2.1"]);
        check("=1.2", &["1.2.0", "1.2.9"], &["1.3.0", "1.1.9"]);
        check("=1", &["1.0.0", "1.9.9"], &["2.0.0", "0.9.9"]);
        check("<=1", &["1.9.9", "0.1.0"], &["2.0.0"]);

        check(
            ">=1.2, <1.5",
            &["1.2.0", "1.4.9"],
            &["1.1.9", "1.5.0", "2.0.0"],
        );
        check(">0.2.0, <0.2.5, >0.2.2", &["0.2.3", "0.2.4"], &["0.2.2"]);
        check("<1.0.0, >2.0.0", &[], &["0.5.0", "1.5.0", "2.5.0"]);
        assert_eq!(req(">=1.2,<1.5").to_string(), ">=1.2, <1.5");
        assert_eq!(req("  >= 1.2.0 ,  < 1.5  ").to_string(), ">=1.2.0, <1.5");
    }

    /// A pre-release only matches a comparator that names a pre-release of
    /// the same `major.minor.patch`.
    #[test]
    fn prerelease_requirements() {
        check(
            "1.0.0-alpha.2",
            &[
                "1.0.0-alpha.2",
                "1.0.0-alpha.3",
                "1.0.0-beta",
                "1.0.0",
                "1.5.0",
            ],
            &[
                "1.0.0-alpha.1",
                "1.0.1-alpha.3",
                "1.1.0-beta",
                "2.0.0-alpha",
            ],
        );
        check("1.0", &["1.0.0", "1.2.0"], &["1.0.0-rc.1", "1.2.0-rc.1"]);
        check(
            ">=1.0.0-rc.1",
            &["1.0.0-rc.1", "1.0.0-rc.2", "1.0.0", "2.0.0"],
            &["1.0.0-beta", "2.0.0-rc.1", "1.0.1-rc.1"],
        );
        check(
            "<1.0.0-rc.3",
            &["1.0.0-rc.1", "0.9.0"],
            &["1.0.0-rc.3", "1.0.0", "0.9.0-rc.1"],
        );
        check(
            ">=1.0.0-rc.1, <1.0.0",
            &["1.0.0-rc.1", "1.0.0-rc.9"],
            &["1.0.0", "1.0.0-beta"],
        );
        check(
            "=1.0.0-rc.1",
            &["1.0.0-rc.1", "1.0.0-rc.1+b"],
            &["1.0.0", "1.0.0-rc.2"],
        );
        check("=1.0.0", &["1.0.0"], &["1.0.0-rc.1"]);
        check(
            "~1.0.0-rc.1",
            &["1.0.0-rc.1", "1.0.0-rc.2", "1.0.0", "1.0.9"],
            &["1.0.0-beta", "1.0.9-rc.1", "1.1.0"],
        );
        check(
            "0.1.0-beta.1",
            &["0.1.0-beta.1", "0.1.0-beta.2", "0.1.0", "0.1.5"],
            &["0.1.0-alpha", "0.1.5-beta.1", "0.2.0"],
        );
        check(
            "0.0.1-beta.1",
            &["0.0.1-beta.1", "0.0.1"],
            &["0.0.2", "0.0.1-alpha"],
        );
        check("*", &[], &["1.0.0-rc.1", "0.0.0-0"]);
        check("1.*", &[], &["1.0.0-rc.1"]);
        // One comparator opting in is enough.
        check(
            ">=1.0.0-rc.1, <2",
            &["1.0.0-rc.1", "1.5.0"],
            &["1.5.0-rc.1", "2.0.0"],
        );

        assert_eq!(req("1.0.0-alpha.2").to_string(), "^1.0.0-alpha.2");
        assert_eq!(req(">=1.0.0-rc.1").to_string(), ">=1.0.0-rc.1");
    }

    #[test]
    fn single_comparators() {
        let comparator = Comparator::parse(">= 1.2").unwrap();
        assert_eq!(comparator.op, Op::GreaterEq);
        assert_eq!((comparator.major, comparator.minor), (1, Some(2)));
        assert_eq!(comparator.patch, None);
        assert!(comparator.matches(&v("1.2.0")));
        assert!(!comparator.matches(&v("1.3.0-rc.1")));
        assert!(
            Comparator::parse(">=1.3.0-rc.0")
                .unwrap()
                .matches(&v("1.3.0-rc.1"))
        );
        assert_eq!(
            Comparator::parse("1.2.3, 2").unwrap_err().to_string(),
            "unexpected character ',' after patch version number"
        );
        assert!("*".parse::<Comparator>().is_err());
    }

    #[test]
    fn exact_requirement_for_a_locked_version() {
        let version = v("1.2.3-rc.1+build");
        let req = VersionReq::exact(&version);
        assert_eq!(req.to_string(), "=1.2.3-rc.1");
        assert!(req.matches(&version));
        assert!(!req.matches(&v("1.2.3")));
        assert!(!req.matches(&v("1.2.4")));
    }

    #[test]
    fn requirement_errors() {
        assert_eq!(
            req_err(""),
            "unexpected end of input while parsing major version number"
        );
        assert_eq!(
            req_err("   "),
            "unexpected end of input while parsing major version number"
        );
        assert_eq!(
            req_err(">= >= 0.0.2"),
            "unexpected character '>' while parsing major version number"
        );
        assert_eq!(
            req_err(">== 0.0.2"),
            "unexpected character '=' while parsing major version number"
        );
        assert_eq!(
            req_err("a.0.0"),
            "unexpected character 'a' while parsing major version number"
        );
        assert_eq!(
            req_err("1.0.0-"),
            "empty identifier segment in pre-release identifier"
        );
        assert_eq!(
            req_err(">="),
            "unexpected end of input while parsing major version number"
        );
        assert_eq!(
            req_err("1.0.0 2"),
            "expected comma after patch version number, found '2'"
        );
        assert_eq!(
            req_err("1.0,"),
            "unexpected end of input while parsing major version number"
        );
        assert_eq!(
            req_err("*.1"),
            "unexpected character after wildcard in version req"
        );
        assert_eq!(
            req_err("1.*.3"),
            "unexpected character after wildcard in version req"
        );
        assert_eq!(
            req_err("*, 1"),
            "wildcard req (*) must be the only comparator in the version req"
        );
        assert_eq!(
            req_err("1, *"),
            "wildcard req (*) must be the only comparator in the version req"
        );
        assert_eq!(
            req_err("1, x"),
            "wildcard req (x) must be the only comparator in the version req"
        );
        assert_eq!(
            req_err(">=*"),
            "unexpected character '*' while parsing major version number"
        );
        assert_eq!(
            req_err("01"),
            "invalid leading zero in major version number"
        );
        // A partial version takes no pre-release, and tabs are not spaces.
        for text in ["1.0-rc", "1-rc", "\t1", "1.2.3.4", "1 .2", "^^1", "1..2"] {
            assert!(
                VersionReq::parse(text).is_err(),
                "{text:?} should not parse"
            );
        }

        let many = vec!["1"; 32].join(", ");
        assert_eq!(req(&many).comparators.len(), 32);
        assert_eq!(
            req_err(&vec!["1"; 33].join(", ")),
            "excessive number of version comparators"
        );
    }

    #[test]
    fn requirement_display_parses_back() {
        for text in [
            "*",
            "1",
            "1.2",
            "1.2.3",
            "^0.0.3",
            "~1.2",
            "=1.2.3",
            "=1",
            ">1.2.3-rc.1",
            ">=1.2, <1.5",
            "1.*",
            "1.2.*",
            "1.*.*",
            "<=1.2.3, >0.1, ~1",
            "  ^ 1.2 , = 3 ",
        ] {
            let parsed = req(text);
            let shown = parsed.to_string();
            assert_eq!(req(&shown), parsed, "{text:?} shown as {shown:?}");
            assert_eq!(shown.parse::<VersionReq>().unwrap().to_string(), shown);
        }
    }
}
