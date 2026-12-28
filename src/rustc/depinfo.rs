//! The dep-info file the compiler writes for `--emit=dep-info`.
//!
//! It is a Makefile fragment, followed by comments that carry what a
//! Makefile cannot:
//!
//! ```text
//! out/foo-0a1b.d: src/lib.rs src/my\ mod.rs src/data.txt
//!
//! out/libfoo-0a1b.rmeta: src/lib.rs src/my\ mod.rs src/data.txt
//!
//! src/lib.rs:
//! src/my\ mod.rs:
//! src/data.txt:
//!
//! # env-dep:CARGO_PKG_NAME=foo
//! # env-dep:OPTIONAL_VAR
//! ```
//!
//! Each rule lists every file the compiler read: the sources, and what
//! `include_str!` and its like pulled in. A space in a path is written
//! `\ `; nothing else is escaped. `# env-dep:` lines name the environment
//! variables read by `env!` and `option_env!`, with the value seen, or
//! without `=` when the variable was not set; in them `\`, newline and
//! carriage return are written `\\`, `\n` and `\r`. A nightly compiler asked
//! for checksums adds `# checksum:<algorithm>=<hex> file_len:<bytes> <path>`
//! lines.

use std::io;
use std::path::{Path, PathBuf};

/// The checksum of a source file, from a `# checksum:` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checksum {
    /// The file, as on the line: not escaped.
    pub path: PathBuf,
    /// `blake3`, `sha256`, ...
    pub algorithm: String,
    /// The digest, in hexadecimal.
    pub hash: String,
    /// The file's size in bytes.
    pub file_len: u64,
}

/// What a dep-info file says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DepInfo {
    /// The files the rules are for: the outputs of the compiler run.
    pub targets: Vec<PathBuf>,
    /// The files the compiler read, each once, in the order of the file.
    /// Relative paths are relative to where the compiler ran.
    pub files: Vec<PathBuf>,
    /// The environment variables the crate read at compile time, with the
    /// value they had, or `None` when they were not set.
    pub env: Vec<(String, Option<String>)>,
    /// The checksums of the files, when the compiler was asked for them.
    pub checksums: Vec<Checksum>,
}

impl DepInfo {
    /// Reads the text of a dep-info file. Lines that are not understood are
    /// skipped: the format has grown before.
    pub fn parse(text: &str) -> DepInfo {
        let mut info = DepInfo::default();
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("# env-dep:") {
                let (name, value) = match rest.split_once('=') {
                    Some((name, value)) => (name, Some(unescape_env(value))),
                    None => (rest, None),
                };
                info.env.push((unescape_env(name), value));
            } else if let Some(rest) = line.strip_prefix("# checksum:") {
                if let Some(checksum) = parse_checksum(rest) {
                    info.checksums.push(checksum);
                }
            } else if line.starts_with('#') {
                // Another comment.
            } else if let Some(at) = line.find(": ") {
                // `: ` and not `:`, for the drive letter of a Windows path.
                // The rules at the end, one per source, have nothing after
                // the colon.
                info.targets.push(PathBuf::from(unescape_path(&line[..at])));
                for file in split_paths(&line[at + 2..]) {
                    let file = PathBuf::from(file);
                    if !info.files.contains(&file) {
                        info.files.push(file);
                    }
                }
            }
        }
        info
    }

    /// Reads a dep-info file. Bytes that are not UTF-8 are replaced.
    pub fn read(path: &Path) -> io::Result<DepInfo> {
        let bytes = std::fs::read(path)?;
        Ok(DepInfo::parse(&String::from_utf8_lossy(&bytes)))
    }
}

/// The paths of a rule's right-hand side: separated by spaces, with the
/// spaces inside a path written `\ `.
fn split_paths(list: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut parts = list.split(' ');
    while let Some(part) = parts.next() {
        let mut path = part.to_string();
        while path.ends_with('\\') {
            let Some(next) = parts.next() else { break };
            path.pop();
            path.push(' ');
            path.push_str(next);
        }
        if !path.is_empty() {
            paths.push(path);
        }
    }
    paths
}

fn unescape_path(path: &str) -> String {
    path.replace("\\ ", " ")
}

/// Undoes the escaping of an `env-dep` name or value. A backslash before
/// anything else stays as it is.
fn unescape_env(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('\\') => out.push('\\'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

fn parse_checksum(rest: &str) -> Option<Checksum> {
    let mut parts = rest.splitn(3, ' ');
    let (algorithm, hash) = parts.next()?.split_once('=')?;
    let file_len = parts.next()?.strip_prefix("file_len:")?.parse().ok()?;
    let path = parts.next().filter(|p| !p.is_empty())?;
    Some(Checksum {
        path: PathBuf::from(path),
        algorithm: algorithm.to_string(),
        hash: hash.to_string(),
        file_len,
    })
}

#[cfg(test)]
mod tests {
    use super::super::testutil::{self, TempDir};
    use super::*;

    fn paths(list: &[&str]) -> Vec<PathBuf> {
        list.iter().map(PathBuf::from).collect()
    }

    // Written by rustc 1.101.0 on Linux for a crate in `sp ace/`, with
    // `SHIP_T_A` set to `a b\c<newline>d`.
    const LINUX: &str = "out/foo-abc.d: sp\\ ace/src/lib.rs sp\\ ace/src/m.rs sp\\ ace/src/inc\\ #$file.txt\n\
\n\
out/libfoo-abc.rlib: sp\\ ace/src/lib.rs sp\\ ace/src/m.rs sp\\ ace/src/inc\\ #$file.txt\n\
\n\
out/libfoo-abc.rmeta: sp\\ ace/src/lib.rs sp\\ ace/src/m.rs sp\\ ace/src/inc\\ #$file.txt\n\
\n\
sp\\ ace/src/lib.rs:\n\
sp\\ ace/src/m.rs:\n\
sp\\ ace/src/inc\\ #$file.txt:\n\
\n\
# env-dep:SHIP T=C\n\
# env-dep:SHIP_T_A=a b\\\\c\\nd\n\
# env-dep:SHIP_T_B\n";

    #[test]
    fn parses_rustc_output() {
        let info = DepInfo::parse(LINUX);
        assert_eq!(
            info.targets,
            paths(&[
                "out/foo-abc.d",
                "out/libfoo-abc.rlib",
                "out/libfoo-abc.rmeta"
            ])
        );
        assert_eq!(
            info.files,
            paths(&[
                "sp ace/src/lib.rs",
                "sp ace/src/m.rs",
                "sp ace/src/inc #$file.txt"
            ])
        );
        assert_eq!(
            info.env,
            [
                // `option_env!("SHIP T=C")`: the name is cut at its `=`, as
                // by cargo.
                ("SHIP T".to_string(), Some("C".to_string())),
                ("SHIP_T_A".to_string(), Some("a b\\c\nd".to_string())),
                ("SHIP_T_B".to_string(), None),
            ]
        );
        assert_eq!(info.checksums, []);
    }

    #[test]
    fn parses_windows_paths() {
        let text = "C:\\build\\my\\ out\\foo.d: C:\\Users\\a\\ b\\src\\lib.rs src\\m.rs\r\n\
\r\n\
C:\\Users\\a\\ b\\src\\lib.rs:\r\n\
src\\m.rs:\r\n\
\r\n\
# env-dep:TEMP=C:\\\\Temp\r\n";
        let info = DepInfo::parse(text);
        assert_eq!(info.targets, paths(&["C:\\build\\my out\\foo.d"]));
        assert_eq!(
            info.files,
            paths(&["C:\\Users\\a b\\src\\lib.rs", "src\\m.rs"])
        );
        assert_eq!(
            info.env,
            [("TEMP".to_string(), Some("C:\\Temp".to_string()))]
        );
    }

    #[test]
    fn parses_checksums_and_skips_the_unknown() {
        let text = "t.d: a.rs b\\ c.rs\n\
a.rs:\n\
# checksum:blake3=0a1b2c file_len:12 a.rs\n\
# checksum:sha256=ffee file_len:7 b c.rs\n\
# checksum:broken\n\
# checksum:blake3=00 file_len:x a.rs\n\
# something new\n\
#\n\
not a rule\n\
# env-dep:EMPTY=\n\
# env-dep:ODD=a\\tb\\\n";
        let info = DepInfo::parse(text);
        assert_eq!(info.targets, paths(&["t.d"]));
        assert_eq!(info.files, paths(&["a.rs", "b c.rs"]));
        assert_eq!(
            info.checksums,
            [
                Checksum {
                    path: "a.rs".into(),
                    algorithm: "blake3".into(),
                    hash: "0a1b2c".into(),
                    file_len: 12
                },
                Checksum {
                    path: "b c.rs".into(),
                    algorithm: "sha256".into(),
                    hash: "ffee".into(),
                    file_len: 7
                },
            ]
        );
        assert_eq!(
            info.env,
            [
                ("EMPTY".to_string(), Some(String::new())),
                ("ODD".to_string(), Some("a\\tb\\".to_string())),
            ]
        );
        assert_eq!(DepInfo::parse(""), DepInfo::default());
        // A rule without sources, and a path that ends the line escaped.
        assert_eq!(DepInfo::parse("t.d: \n").files, paths(&[]));
        assert_eq!(DepInfo::parse("t.d: a\\\n").files, paths(&["a\\"]));
    }

    /// The compiler's own file for a crate with spaces in its paths,
    /// `env!`, `option_env!`, `include_str!` and a module.
    #[test]
    fn real_dep_info() {
        let dir = TempDir::new("depinfo");
        let src = dir.path().join("my src");
        let out = dir.path().join("out dir");
        std::fs::create_dir(&src).unwrap();
        std::fs::create_dir(&out).unwrap();
        std::fs::write(
            src.join("lib.rs"),
            "pub const A: &str = env!(\"SHIP_TEST_SET\");\n\
             pub const B: Option<&str> = option_env!(\"SHIP_TEST_UNSET\");\n\
             pub const I: &str = include_str!(\"some data.txt\");\n\
             pub mod m;\n",
        )
        .unwrap();
        std::fs::write(src.join("m.rs"), "pub fn g() {}\n").unwrap();
        std::fs::write(src.join("some data.txt"), "data\n").unwrap();
        let value = "a b\\c\nd=e";
        let done = std::process::Command::new(testutil::rustc())
            .arg(src.join("lib.rs"))
            .args(["--crate-name", "dep_test", "--crate-type", "lib"])
            .arg("--emit=dep-info,metadata")
            .arg("--out-dir")
            .arg(&out)
            .env("SHIP_TEST_SET", value)
            .env_remove("SHIP_TEST_UNSET")
            .output()
            .unwrap();
        assert!(
            done.status.success(),
            "{}",
            String::from_utf8_lossy(&done.stderr)
        );
        let info = DepInfo::read(&out.join("dep_test.d")).unwrap();
        assert_eq!(
            info.targets,
            [out.join("dep_test.d"), out.join("libdep_test.rmeta")]
        );
        assert_eq!(
            info.files,
            [
                src.join("lib.rs"),
                src.join("m.rs"),
                src.join("some data.txt")
            ]
        );
        for file in &info.files {
            assert!(file.is_file(), "{}", file.display());
        }
        assert_eq!(
            info.env,
            [
                ("SHIP_TEST_SET".to_string(), Some(value.to_string())),
                ("SHIP_TEST_UNSET".to_string(), None),
            ]
        );
        assert!(DepInfo::read(&out.join("missing.d")).is_err());
    }
}
