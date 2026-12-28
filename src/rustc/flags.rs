//! Extra compiler flags from the environment.
//!
//! Two variables carry them, as for cargo:
//!
//! - `CARGO_ENCODED_RUSTFLAGS`: the arguments separated by the byte `0x1f`,
//!   so that an argument can hold a space. An empty value is no arguments.
//! - `RUSTFLAGS`: the arguments separated by spaces, with no quoting.
//!
//! The encoded one wins when both are set. A variable that is set, even to
//! nothing, hides the flags of the configuration files
//! (`target.<triple>.rustflags`, `target.<cfg>.rustflags`,
//! `build.rustflags`, in that order, the first that exists); those are for
//! the caller to read when [`env_flags`] returns `None`. The sources never
//! add up.
//!
//! `RUSTDOCFLAGS` and `CARGO_ENCODED_RUSTDOCFLAGS` work the same for
//! `rustdoc`.
//!
//! As in cargo, when a build names a `--target` the flags go to the
//! target's crates only, not to build scripts and procedural macros; that
//! is the caller's to apply.

/// The byte that separates the arguments of an encoded flags variable.
pub const SEPARATOR: char = '\u{1f}';

/// Which program the flags are for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    /// The compiler: `RUSTFLAGS`.
    Rustc,
    /// The documentation tool: `RUSTDOCFLAGS`.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    Rustdoc,
}

impl Tool {
    /// The variable with the arguments separated by spaces.
    pub fn plain_var(self) -> &'static str {
        match self {
            Tool::Rustc => "RUSTFLAGS",
            Tool::Rustdoc => "RUSTDOCFLAGS",
        }
    }

    /// The variable with the arguments separated by [`SEPARATOR`].
    pub fn encoded_var(self) -> &'static str {
        match self {
            Tool::Rustc => "CARGO_ENCODED_RUSTFLAGS",
            Tool::Rustdoc => "CARGO_ENCODED_RUSTDOCFLAGS",
        }
    }
}

/// The arguments of a `RUSTFLAGS`-style value: split at spaces, empty
/// pieces dropped.
pub fn split_flags(value: &str) -> Vec<String> {
    value
        .split(' ')
        .map(str::trim)
        .filter(|arg| !arg.is_empty())
        .map(str::to_string)
        .collect()
}

/// The arguments of a `CARGO_ENCODED_RUSTFLAGS`-style value.
pub fn decode_flags(value: &str) -> Vec<String> {
    if value.is_empty() {
        return Vec::new();
    }
    value.split(SEPARATOR).map(str::to_string).collect()
}

/// The `CARGO_ENCODED_RUSTFLAGS`-style value for these arguments, to hand
/// to a build script or another tool.
pub fn encode_flags(args: &[String]) -> String {
    args.join("\u{1f}")
}

/// The flags the environment gives for `tool`, or `None` when it has
/// neither variable and the configuration files are to be asked. `env`
/// looks a variable up.
pub fn env_flags(tool: Tool, env: impl Fn(&str) -> Option<String>) -> Option<Vec<String>> {
    if let Some(encoded) = env(tool.encoded_var()) {
        return Some(decode_flags(&encoded));
    }
    env(tool.plain_var()).map(|plain| split_flags(&plain))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            vars.iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn splits_at_spaces() {
        assert_eq!(
            split_flags("  -C target-cpu=native   --cfg foo\t "),
            ["-C", "target-cpu=native", "--cfg", "foo"]
        );
        assert_eq!(split_flags(""), Vec::<String>::new());
        assert_eq!(split_flags("   "), Vec::<String>::new());
        // No quoting: this is why the encoded form exists.
        assert_eq!(split_flags("--cfg 'a b'"), ["--cfg", "'a", "b'"]);
    }

    #[test]
    fn decodes_and_encodes() {
        assert_eq!(decode_flags(""), Vec::<String>::new());
        assert_eq!(
            decode_flags("--cfg\u{1f}feature=\"a b\"\u{1f}-Clink-arg=-s"),
            ["--cfg", "feature=\"a b\"", "-Clink-arg=-s"]
        );
        assert_eq!(decode_flags("a\u{1f}\u{1f}b"), ["a", "", "b"]);
        let args = ["--cfg".to_string(), "x=\"a b\"".to_string()];
        assert_eq!(decode_flags(&encode_flags(&args)), args);
        assert_eq!(encode_flags(&[]), "");
    }

    #[test]
    fn encoded_wins_and_set_hides_config() {
        assert_eq!(env_flags(Tool::Rustc, env(&[])), None);
        assert_eq!(
            env_flags(Tool::Rustc, env(&[("RUSTFLAGS", "-g  -O")])).unwrap(),
            ["-g", "-O"]
        );
        assert_eq!(
            env_flags(
                Tool::Rustc,
                env(&[
                    ("RUSTFLAGS", "-g"),
                    ("CARGO_ENCODED_RUSTFLAGS", "-O\u{1f}-C\u{1f}a b")
                ])
            )
            .unwrap(),
            ["-O", "-C", "a b"]
        );
        assert_eq!(
            env_flags(
                Tool::Rustc,
                env(&[("RUSTFLAGS", "-g"), ("CARGO_ENCODED_RUSTFLAGS", "")])
            ),
            Some(Vec::new())
        );
        assert_eq!(
            env_flags(Tool::Rustc, env(&[("RUSTFLAGS", "")])),
            Some(Vec::new())
        );
        assert_eq!(
            env_flags(Tool::Rustc, env(&[("RUSTDOCFLAGS", "-D warnings")])),
            None
        );
        assert_eq!(
            env_flags(Tool::Rustdoc, env(&[("RUSTDOCFLAGS", "-D warnings")])).unwrap(),
            ["-D", "warnings"]
        );
        assert_eq!(
            env_flags(
                Tool::Rustdoc,
                env(&[("CARGO_ENCODED_RUSTDOCFLAGS", "--cfg\u{1f}docsrs")])
            )
            .unwrap(),
            ["--cfg", "docsrs"]
        );
    }
}
