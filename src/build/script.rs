//! What a build script says on its standard output.
//!
//! A script talks to the build through lines that start with `cargo::`
//! (since cargo 1.77) or `cargo:` (before). Every other line is its own
//! business. The same directives exist in both spellings, but for metadata:
//! `cargo::metadata=KEY=VALUE` in the new one, and in the old one any
//! `cargo:KEY=VALUE` whose key is not a directive.
//!
//! The output of a run is stored as it was written and parsed again by the
//! builds that find the run up to date: there is one reader, and nothing to
//! keep in step with it.

use crate::manifest::{Target, TargetKind};
use std::path::PathBuf;

/// Which targets of the package a linker argument is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkArgFor {
    /// `rustc-link-arg`: everything that is linked.
    All,
    /// `rustc-link-arg-cdylib` and `rustc-cdylib-link-arg`: the library,
    /// when it is a `cdylib`. The one kind that also reaches the packages
    /// depending on this one, as cargo has it.
    Cdylib,
    /// `rustc-link-arg-bins`: every binary.
    Bins,
    /// `rustc-link-arg-bin=NAME=ARG`: one binary.
    Bin(String),
    /// `rustc-link-arg-tests`: the integration tests.
    Tests,
    /// `rustc-link-arg-benches`: the benchmarks.
    Benches,
    /// `rustc-link-arg-examples`: the examples.
    Examples,
}

impl LinkArgFor {
    /// Whether the argument is for `target`.
    pub fn applies_to(&self, target: &Target) -> bool {
        match self {
            LinkArgFor::All => true,
            LinkArgFor::Cdylib => {
                target.kind == TargetKind::Lib && target.crate_types.iter().any(|t| t == "cdylib")
            }
            LinkArgFor::Bins => target.kind == TargetKind::Bin,
            LinkArgFor::Bin(name) => target.kind == TargetKind::Bin && target.name == *name,
            LinkArgFor::Tests => target.kind == TargetKind::Test,
            LinkArgFor::Benches => target.kind == TargetKind::Bench,
            LinkArgFor::Examples => {
                target.kind == TargetKind::Example && target.crate_types.iter().any(|t| t == "bin")
            }
        }
    }
}

/// What one run of a build script asked for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildOutput {
    /// `rustc-link-search`: `-L` values (`native=/path`, `/path`).
    pub library_paths: Vec<String>,
    /// `rustc-link-lib`: `-l` values (`static=foo`, `z`).
    pub library_links: Vec<String>,
    /// The linker arguments, each with the targets it is for.
    pub linker_args: Vec<(LinkArgFor, String)>,
    /// `rustc-cfg`: `--cfg` values.
    pub cfgs: Vec<String>,
    /// `rustc-check-cfg`: `--check-cfg` values.
    pub check_cfgs: Vec<String>,
    /// `rustc-env`: variables for the compiler runs of the package.
    pub env: Vec<(String, String)>,
    /// The metadata for the scripts of the packages that depend on this
    /// one: their `DEP_<LINKS>_<KEY>`.
    pub metadata: Vec<(String, String)>,
    /// `rerun-if-changed`: paths, relative to the package directory.
    pub rerun_if_changed: Vec<PathBuf>,
    /// `rerun-if-env-changed`: variable names.
    pub rerun_if_env_changed: Vec<String>,
    /// `warning`: shown for local packages.
    pub warnings: Vec<String>,
    /// `error`: these fail the build.
    pub errors: Vec<String>,
}

impl BuildOutput {
    /// Reads the standard output of a build script. `package` names the
    /// package in errors (`foo v1.0.0`).
    ///
    /// Fails on a `cargo:` line that is not a directive, as cargo does: a
    /// typo must not silently change the build.
    pub fn parse(stdout: &str, package: &str) -> Result<BuildOutput, String> {
        let mut out = BuildOutput::default();
        for line in stdout.lines() {
            let (data, new_syntax) = if let Some(rest) = line.strip_prefix("cargo::") {
                (rest, true)
            } else if let Some(rest) = line.strip_prefix("cargo:") {
                (rest, false)
            } else {
                continue;
            };
            let whence = || format!("invalid output in build script of `{package}`: `{line}`");
            let Some((key, value)) = data.split_once('=') else {
                let syntax = if new_syntax { "cargo::" } else { "cargo:" };
                return Err(format!(
                    "{}\nExpected a line with `{syntax}KEY=VALUE` with an `=` character, but \
                     none was found.",
                    whence()
                ));
            };
            let value = value.trim_end();
            let pair = |what: &str| -> Result<(String, String), String> {
                value
                    .split_once('=')
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .ok_or_else(|| {
                        format!(
                            "{}\nThe value of `{key}` must be `{what}`, with an `=` character.",
                            whence()
                        )
                    })
            };
            let text = value.to_string();
            match key {
                "rustc-flags" => {
                    let (paths, links) = parse_rustc_flags(value)
                        .map_err(|problem| format!("{}\n{problem} in `rustc-flags`.", whence()))?;
                    out.library_paths.extend(paths);
                    out.library_links.extend(links);
                }
                "rustc-link-lib" => out.library_links.push(text),
                "rustc-link-search" => out.library_paths.push(text),
                "rustc-link-arg" => out.linker_args.push((LinkArgFor::All, text)),
                "rustc-link-arg-cdylib" | "rustc-cdylib-link-arg" => {
                    out.linker_args.push((LinkArgFor::Cdylib, text));
                }
                "rustc-link-arg-bins" => out.linker_args.push((LinkArgFor::Bins, text)),
                "rustc-link-arg-bin" => {
                    let (name, arg) = pair("NAME=ARG")?;
                    out.linker_args.push((LinkArgFor::Bin(name), arg));
                }
                "rustc-link-arg-tests" => out.linker_args.push((LinkArgFor::Tests, text)),
                "rustc-link-arg-benches" => out.linker_args.push((LinkArgFor::Benches, text)),
                "rustc-link-arg-examples" => out.linker_args.push((LinkArgFor::Examples, text)),
                "rustc-cfg" => out.cfgs.push(text),
                "rustc-check-cfg" => out.check_cfgs.push(text),
                "rustc-env" => out.env.push(pair("VAR=VALUE")?),
                "warning" => out.warnings.push(text),
                "error" if new_syntax => out.errors.push(text),
                "rerun-if-changed" => out.rerun_if_changed.push(PathBuf::from(value)),
                "rerun-if-env-changed" => out.rerun_if_env_changed.push(text),
                "metadata" if new_syntax => out.metadata.push(pair("KEY=VALUE")?),
                _ if new_syntax => {
                    return Err(format!(
                        "{}\nUnknown key: `{key}`.\nSee \
                         https://doc.rust-lang.org/cargo/reference/build-scripts.html#outputs-of-the-build-script \
                         for more information about build script outputs.",
                        whence()
                    ));
                }
                _ => out.metadata.push((key.to_string(), text)),
            }
        }
        Ok(out)
    }

    /// Whether the script said when it wants to run again. When it did not,
    /// any change in the package runs it again.
    pub fn declares_rerun(&self) -> bool {
        !self.rerun_if_changed.is_empty() || !self.rerun_if_env_changed.is_empty()
    }
}

/// The value of the old `rustc-flags` directive: `-l` and `-L` flags only,
/// with or without a space before their value.
fn parse_rustc_flags(value: &str) -> Result<(Vec<String>, Vec<String>), String> {
    let mut paths = Vec::new();
    let mut links = Vec::new();
    let mut words = value.split_whitespace();
    while let Some(word) = words.next() {
        let (flag, rest) = if let Some(rest) = word.strip_prefix("-l") {
            ('l', rest)
        } else if let Some(rest) = word.strip_prefix("-L") {
            ('L', rest)
        } else {
            return Err(format!(
                "Only `-l` and `-L` flags are allowed, found `{word}`"
            ));
        };
        let value = if rest.is_empty() {
            words
                .next()
                .ok_or_else(|| format!("Flag `-{flag}` has no value"))?
        } else {
            rest
        };
        if flag == 'l' {
            links.push(value.to_string());
        } else {
            paths.push(value.to_string());
        }
    }
    Ok((paths, links))
}

/// A name as it appears in an environment variable: upper case, `_` for
/// `-`.
pub fn envify(name: &str) -> String {
    name.chars()
        .flat_map(char::to_uppercase)
        .map(|c| if c == '-' { '_' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_syntaxes() {
        let out = BuildOutput::parse(
            "hello\n\
             cargo::rustc-link-lib=static=foo\n\
             cargo:rustc-link-lib=z\n\
             cargo::rustc-link-search=native=/opt/lib  \n\
             cargo:rustc-flags=-l bar -L/x -L /y -lbaz\n\
             cargo::rustc-link-arg=-Wl,a\n\
             cargo::rustc-link-arg-cdylib=-Wl,b\n\
             cargo:rustc-cdylib-link-arg=-Wl,c\n\
             cargo::rustc-link-arg-bins=-Wl,d\n\
             cargo::rustc-link-arg-bin=tool=-Wl,e=f\n\
             cargo::rustc-link-arg-tests=-Wl,g\n\
             cargo::rustc-link-arg-benches=-Wl,h\n\
             cargo::rustc-link-arg-examples=-Wl,i\n\
             cargo::rustc-cfg=has_x\n\
             cargo:rustc-cfg=version=\"3\"\n\
             cargo::rustc-check-cfg=cfg(has_x)\n\
             cargo::rustc-env=A=b=c\n\
             cargo::warning=careful\n\
             cargo::rerun-if-changed=src/x.c\n\
             cargo:rerun-if-env-changed=CC\n\
             cargo::metadata=include=/inc\n\
             cargo:root=/legacy\n\
             cargo:error=not an error in the old syntax\n",
            "foo v1.0.0",
        )
        .unwrap();
        assert_eq!(out.library_links, ["static=foo", "z", "bar", "baz"]);
        assert_eq!(out.library_paths, ["native=/opt/lib", "/x", "/y"]);
        assert_eq!(
            out.linker_args,
            [
                (LinkArgFor::All, "-Wl,a".to_string()),
                (LinkArgFor::Cdylib, "-Wl,b".to_string()),
                (LinkArgFor::Cdylib, "-Wl,c".to_string()),
                (LinkArgFor::Bins, "-Wl,d".to_string()),
                (LinkArgFor::Bin("tool".to_string()), "-Wl,e=f".to_string()),
                (LinkArgFor::Tests, "-Wl,g".to_string()),
                (LinkArgFor::Benches, "-Wl,h".to_string()),
                (LinkArgFor::Examples, "-Wl,i".to_string()),
            ]
        );
        assert_eq!(out.cfgs, ["has_x", "version=\"3\""]);
        assert_eq!(out.check_cfgs, ["cfg(has_x)"]);
        assert_eq!(out.env, [("A".to_string(), "b=c".to_string())]);
        assert_eq!(out.warnings, ["careful"]);
        assert_eq!(out.rerun_if_changed, [PathBuf::from("src/x.c")]);
        assert_eq!(out.rerun_if_env_changed, ["CC"]);
        assert_eq!(
            out.metadata,
            [
                ("include".to_string(), "/inc".to_string()),
                ("root".to_string(), "/legacy".to_string()),
                (
                    "error".to_string(),
                    "not an error in the old syntax".to_string()
                ),
            ]
        );
        assert!(out.errors.is_empty());
        assert!(out.declares_rerun());
        assert!(!BuildOutput::default().declares_rerun());
    }

    #[test]
    fn errors() {
        let out = BuildOutput::parse("cargo::error=no compiler\n", "foo v1.0.0").unwrap();
        assert_eq!(out.errors, ["no compiler"]);
        let err = BuildOutput::parse("cargo::rustc-lnk-lib=z\n", "foo v1.0.0").unwrap_err();
        assert!(err.contains("Unknown key: `rustc-lnk-lib`"), "{err}");
        assert!(err.contains("foo v1.0.0"), "{err}");
        let err = BuildOutput::parse("cargo:oops\n", "foo v1.0.0").unwrap_err();
        assert!(err.contains("`cargo:KEY=VALUE`"), "{err}");
        let err = BuildOutput::parse("cargo::rustc-env=NOVALUE\n", "foo v1.0.0").unwrap_err();
        assert!(err.contains("VAR=VALUE"), "{err}");
        let err = BuildOutput::parse("cargo:rustc-flags=-O\n", "foo v1.0.0").unwrap_err();
        assert!(err.contains("Only `-l` and `-L`"), "{err}");
        let err = BuildOutput::parse("cargo:rustc-flags=-l\n", "foo v1.0.0").unwrap_err();
        assert!(err.contains("no value"), "{err}");
    }

    #[test]
    fn link_arg_scopes() {
        let target = |kind, name: &str, types: &[&str]| Target {
            kind,
            name: name.to_string(),
            path: PathBuf::new(),
            crate_types: types.iter().map(|t| t.to_string()).collect(),
            proc_macro: false,
            test: true,
            doctest: true,
            bench: true,
            doc: true,
            harness: true,
            edition: crate::manifest::Edition::E2021,
            required_features: Vec::new(),
        };
        let lib = target(TargetKind::Lib, "a", &["lib"]);
        let cdylib = target(TargetKind::Lib, "a", &["cdylib", "rlib"]);
        let bin = target(TargetKind::Bin, "tool", &["bin"]);
        let other = target(TargetKind::Bin, "other", &["bin"]);
        let test = target(TargetKind::Test, "it", &["bin"]);
        let bench = target(TargetKind::Bench, "b", &["bin"]);
        let example = target(TargetKind::Example, "e", &["bin"]);
        let all = [&lib, &cdylib, &bin, &other, &test, &bench, &example];
        let hits = |scope: LinkArgFor| -> Vec<bool> {
            all.iter().map(|target| scope.applies_to(target)).collect()
        };
        assert_eq!(hits(LinkArgFor::All), [true; 7]);
        assert_eq!(
            hits(LinkArgFor::Cdylib),
            [false, true, false, false, false, false, false]
        );
        assert_eq!(
            hits(LinkArgFor::Bins),
            [false, false, true, true, false, false, false]
        );
        assert_eq!(
            hits(LinkArgFor::Bin("tool".into())),
            [false, false, true, false, false, false, false]
        );
        assert_eq!(
            hits(LinkArgFor::Tests),
            [false, false, false, false, true, false, false]
        );
        assert_eq!(
            hits(LinkArgFor::Benches),
            [false, false, false, false, false, true, false]
        );
        assert_eq!(
            hits(LinkArgFor::Examples),
            [false, false, false, false, false, false, true]
        );
        assert_eq!(envify("my-lib.so"), "MY_LIB.SO");
    }
}
