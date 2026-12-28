//! Whether to colour, and what that means for the compiler's command line.
//!
//! In order, the first that says something decides:
//!
//! 1. `--color auto|always|never` on `ship`'s command line;
//! 2. the environment variable `SHIP_TERM_COLOR`, then `CARGO_TERM_COLOR`
//!    (so that a setup made for cargo keeps working), with the same three
//!    values; a value that is none of them is ignored;
//! 3. `auto`.
//!
//! `auto` colours when stderr is a terminal, with the conventions other
//! tools follow, in cargo's order: a non-empty `NO_COLOR` turns colour off;
//! else `CLICOLOR_FORCE` set to anything but `0` turns it on, terminal or
//! not; else `CLICOLOR=0` turns it off; else a terminal gets colour unless
//! `TERM` is `dumb`.
//!
//! The configuration file's `term.color` belongs between 2 and 3; reading
//! it is not this module's job: give its value as the choice when the
//! command line has none and neither variable is set.
//!
//! The compiler is always asked for coloured diagnostics in its JSON, and
//! the colours are taken out when showing them without (see
//! [`super::diag`]): what a build stores to show again later then serves
//! both a terminal and a pipe.

/// A `--color` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorChoice {
    /// Colour when it will be seen.
    Auto,
    /// Colour.
    Always,
    /// No colour.
    Never,
}

impl ColorChoice {
    /// Reads `auto`, `always` or `never`.
    pub fn from_name(name: &str) -> Option<ColorChoice> {
        match name {
            "auto" => Some(ColorChoice::Auto),
            "always" => Some(ColorChoice::Always),
            "never" => Some(ColorChoice::Never),
            _ => None,
        }
    }

    /// `auto`, `always` or `never`.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn as_str(self) -> &'static str {
        match self {
            ColorChoice::Auto => "auto",
            ColorChoice::Always => "always",
            ColorChoice::Never => "never",
        }
    }
}

/// The environment variables that choose, in order of precedence.
pub const COLOR_ENV: [&str; 2] = ["SHIP_TERM_COLOR", "CARGO_TERM_COLOR"];

/// The choice in force: `flag` from the command line, else the environment
/// (see [`COLOR_ENV`]), else `auto`. `env` looks a variable up.
pub fn color_choice(
    flag: Option<ColorChoice>,
    env: impl Fn(&str) -> Option<String>,
) -> ColorChoice {
    flag.or_else(|| {
        COLOR_ENV
            .iter()
            .find_map(|name| ColorChoice::from_name(env(name)?.trim()))
    })
    .unwrap_or(ColorChoice::Auto)
}

/// Whether to colour what goes to stderr.
///
/// `choice` is [`color_choice`]'s; `env` looks a variable up;
/// `stderr_is_terminal` is `std::io::stderr().is_terminal()`.
pub fn use_color(
    choice: ColorChoice,
    env: impl Fn(&str) -> Option<String>,
    stderr_is_terminal: bool,
) -> bool {
    match choice {
        ColorChoice::Always => true,
        ColorChoice::Never => false,
        ColorChoice::Auto => {
            let set = |name: &str| env(name).filter(|v| !v.is_empty());
            if set("NO_COLOR").is_some() {
                false
            } else if set("CLICOLOR_FORCE").is_some_and(|v| v != "0") {
                true
            } else if set("CLICOLOR").is_some_and(|v| v == "0") {
                false
            } else {
                stderr_is_terminal && env("TERM").as_deref() != Some("dumb")
            }
        }
    }
}

/// How to run the compiler so that [`super::diag`] can read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompilerArgs {
    /// `--error-format=json` and the `--json=` that goes with it.
    pub args: Vec<String>,
}

/// The diagnostics arguments of a compiler run whose stderr `ship` reads.
///
/// `short` asks for one line per diagnostic (`--message-format short`).
/// The rendering is always the coloured one; show it with
/// [`super::diag::Diagnostic::text`], or [`super::diag::UnitOutput::line`],
/// giving them [`use_color`]'s answer, and the colours are removed when
/// they should not be there.
pub fn compiler_args(short: bool) -> CompilerArgs {
    let rendering = if short {
        "diagnostic-short,diagnostic-rendered-ansi"
    } else {
        "diagnostic-rendered-ansi"
    };
    CompilerArgs {
        args: vec![
            "--error-format=json".to_string(),
            format!("--json={rendering},artifacts,future-incompat"),
        ],
    }
}

/// The `--color` argument for a program whose output `ship` does not read
/// but lets through (`rustdoc --test`, a compiler run without JSON):
/// `--color=always` or `--color=never`, since that program does not see the
/// terminal `ship` sees when its output is piped.
#[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
pub fn color_arg(color: bool) -> &'static str {
    if color {
        "--color=always"
    } else {
        "--color=never"
    }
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
    fn choice_precedence() {
        use ColorChoice::{Always, Auto, Never};
        assert_eq!(color_choice(None, env(&[])), Auto);
        assert_eq!(
            color_choice(Some(Never), env(&[("SHIP_TERM_COLOR", "always")])),
            Never
        );
        assert_eq!(
            color_choice(
                None,
                env(&[("CARGO_TERM_COLOR", "never"), ("SHIP_TERM_COLOR", "always")])
            ),
            Always
        );
        assert_eq!(
            color_choice(None, env(&[("CARGO_TERM_COLOR", "never")])),
            Never
        );
        // A value that means nothing leaves the decision to the next.
        assert_eq!(
            color_choice(
                None,
                env(&[("SHIP_TERM_COLOR", "yes"), ("CARGO_TERM_COLOR", " always ")])
            ),
            Always
        );
        assert_eq!(color_choice(None, env(&[("SHIP_TERM_COLOR", "")])), Auto);
        for choice in [Auto, Always, Never] {
            assert_eq!(ColorChoice::from_name(choice.as_str()), Some(choice));
        }
        assert_eq!(ColorChoice::from_name("Always"), None);
    }

    #[test]
    fn auto_follows_the_terminal_and_the_conventions() {
        use ColorChoice::{Always, Auto, Never};
        assert!(use_color(Always, env(&[("NO_COLOR", "1")]), false));
        assert!(!use_color(Never, env(&[("CLICOLOR_FORCE", "1")]), true));
        assert!(use_color(Auto, env(&[]), true));
        assert!(!use_color(Auto, env(&[]), false));
        assert!(use_color(Auto, env(&[("TERM", "xterm-256color")]), true));
        assert!(!use_color(Auto, env(&[("TERM", "dumb")]), true));
        assert!(!use_color(Auto, env(&[("NO_COLOR", "1")]), true));
        assert!(use_color(Auto, env(&[("NO_COLOR", "")]), true));
        assert!(use_color(Auto, env(&[("CLICOLOR_FORCE", "1")]), false));
        assert!(!use_color(Auto, env(&[("CLICOLOR_FORCE", "0")]), false));
        assert!(!use_color(
            Auto,
            env(&[("CLICOLOR_FORCE", "1"), ("NO_COLOR", "1")]),
            true
        ));
        assert!(!use_color(Auto, env(&[("CLICOLOR", "0")]), true));
        assert!(use_color(Auto, env(&[("CLICOLOR", "1")]), true));
        assert!(!use_color(Auto, env(&[("CLICOLOR", "1")]), false));
        assert!(use_color(
            Auto,
            env(&[("CLICOLOR", "0"), ("CLICOLOR_FORCE", "1")]),
            false
        ));
    }

    #[test]
    fn arguments() {
        assert_eq!(
            compiler_args(false).args,
            [
                "--error-format=json",
                "--json=diagnostic-rendered-ansi,artifacts,future-incompat"
            ]
        );
        assert_eq!(
            compiler_args(true).args[1],
            "--json=diagnostic-short,diagnostic-rendered-ansi,artifacts,future-incompat"
        );
        assert_eq!(color_arg(true), "--color=always");
        assert_eq!(color_arg(false), "--color=never");
    }
}
