//! The commands about the dependency graph: `tree`, `metadata`,
//! `generate-lockfile`, `fetch`, `pkgid` and `locate-project`. Their
//! option tables, in the order of cargo's help, and what each was given.

use super::{
    Arity, CliError, Command, Heading, Id, Mode, Opt, Parsed, common_options, lock_options,
    manifest_path_option, package_option, package_specs, utf8,
};
use std::path::PathBuf;

/// The commands about the dependency graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DepsKind {
    /// `tree`.
    Tree,
    /// `metadata`.
    Metadata,
    /// `generate-lockfile`.
    GenerateLockfile,
    /// `fetch`.
    Fetch,
    /// `pkgid`.
    Pkgid,
    /// `locate-project`.
    LocateProject,
}

impl DepsKind {
    /// The name of the command.
    pub fn name(self) -> &'static str {
        match self {
            DepsKind::Tree => "tree",
            DepsKind::Metadata => "metadata",
            DepsKind::GenerateLockfile => "generate-lockfile",
            DepsKind::Fetch => "fetch",
            DepsKind::Pkgid => "pkgid",
            DepsKind::LocateProject => "locate-project",
        }
    }

    /// The usage line of the command, without `Usage: `.
    pub fn usage(self) -> &'static str {
        match self {
            DepsKind::Tree => "ship tree [OPTIONS]",
            DepsKind::Metadata => "ship metadata [OPTIONS]",
            DepsKind::GenerateLockfile => "ship generate-lockfile [OPTIONS]",
            DepsKind::Fetch => "ship fetch [OPTIONS]",
            DepsKind::Pkgid => "ship pkgid [OPTIONS] [SPEC]",
            DepsKind::LocateProject => "ship locate-project [OPTIONS]",
        }
    }

    /// What the command does with arguments that are not options.
    pub(super) fn mode(self) -> Mode {
        match self {
            DepsKind::Pkgid => Mode::Specs,
            _ => Mode::NoPositional,
        }
    }

    /// The `Arguments:` part of the help, if the command has arguments.
    pub(super) fn arguments(self) -> &'static str {
        match self {
            DepsKind::Pkgid => {
                "\nArguments:\n  [SPEC]  The package to print the specification of\n"
            }
            _ => "",
        }
    }
}

/// A command about the dependency graph, with what it was given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DepsCommand {
    /// `ship tree`.
    Tree(TreeArgs),
    /// `ship metadata`.
    Metadata(MetadataArgs),
    /// `ship generate-lockfile`.
    GenerateLockfile(LockfileArgs),
    /// `ship fetch`.
    Fetch(FetchArgs),
    /// `ship pkgid`.
    Pkgid(PkgidArgs),
    /// `ship locate-project`.
    LocateProject(LocateArgs),
}

/// The features a command line asks for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FeatureArgs {
    /// `-F`/`--features`, split at commas and spaces.
    pub features: Vec<String>,
    /// `--all-features`.
    pub all_features: bool,
    /// `--no-default-features`.
    pub no_default_features: bool,
}

/// `ship tree`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeArgs {
    /// `-e`/`--edges`: the kinds, split at commas.
    pub edges: Vec<String>,
    /// `-i`/`--invert` was given.
    pub invert: bool,
    /// The packages `-i <SPEC>` names.
    pub invert_specs: Vec<String>,
    /// `--prune`.
    pub prune: Vec<String>,
    /// `--depth`.
    pub depth: Option<String>,
    /// `--prefix`.
    pub prefix: Option<String>,
    /// `--no-dedupe`.
    pub no_dedupe: bool,
    /// `-d`/`--duplicates`.
    pub duplicates: bool,
    /// `--charset`.
    pub charset: Option<String>,
    /// `-f`/`--format`.
    pub format: Option<String>,
    /// `-p`/`--package`.
    pub packages: Vec<String>,
    /// `--workspace`.
    pub workspace: bool,
    /// `--exclude`.
    pub exclude: Vec<String>,
    /// The features.
    pub features: FeatureArgs,
    /// `--target`, each a triple or `all`.
    pub targets: Vec<String>,
    /// `--manifest-path`.
    pub manifest_path: Option<PathBuf>,
}

/// `ship metadata`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetadataArgs {
    /// `--filter-platform`.
    pub filter_platform: Vec<String>,
    /// `--no-deps`.
    pub no_deps: bool,
    /// `--format-version`.
    pub format_version: Option<String>,
    /// The features.
    pub features: FeatureArgs,
    /// `--manifest-path`.
    pub manifest_path: Option<PathBuf>,
}

/// `ship generate-lockfile`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LockfileArgs {
    /// `--manifest-path`.
    pub manifest_path: Option<PathBuf>,
    /// `--ignore-rust-version`.
    pub ignore_rust_version: bool,
}

/// `ship fetch`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FetchArgs {
    /// `--target`: only what these platforms need.
    pub targets: Vec<String>,
    /// `--manifest-path`.
    pub manifest_path: Option<PathBuf>,
}

/// `ship pkgid`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PkgidArgs {
    /// The package, as `[SPEC]` or `-p`.
    pub spec: Option<String>,
    /// `--manifest-path`.
    pub manifest_path: Option<PathBuf>,
}

/// `ship locate-project`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocateArgs {
    /// `--workspace`: the root manifest of the workspace.
    pub workspace: bool,
    /// `--message-format plain` (the default is `json`).
    pub plain: bool,
    /// `--manifest-path`.
    pub manifest_path: Option<PathBuf>,
}

/// The three feature options.
fn feature_options() -> Vec<Opt> {
    vec![
        Opt::new(
            Id::Features,
            Some('F'),
            "features",
            "Space or comma separated list of features to activate",
        )
        .value("FEATURES")
        .multiple()
        .under(Heading::Feature),
        Opt::new(
            Id::AllFeatures,
            None,
            "all-features",
            "Activate all available features",
        )
        .under(Heading::Feature),
        Opt::new(
            Id::NoDefaultFeatures,
            None,
            "no-default-features",
            "Do not activate the `default` feature",
        )
        .under(Heading::Feature),
    ]
}

/// `--target [<TUPLE>]`.
fn target_option(help: &'static str) -> Opt {
    let mut opt = Opt::new(Id::Target, None, "target", help)
        .multiple()
        .under(Heading::Compilation);
    opt.arity = Arity::Optional;
    opt.value = "TUPLE";
    opt
}

/// The options of the command, in the order of cargo's help.
pub(super) fn options(kind: DepsKind) -> Vec<Opt> {
    let quiet = "Do not print ship log messages";
    let mut opts = Vec::new();
    match kind {
        DepsKind::Tree => {
            opts.extend([
                Opt::new(
                    Id::Edges,
                    Some('e'),
                    "edges",
                    "The kinds of dependencies to display [possible values: all, normal, build, \
                     dev, features, no-normal, no-build, no-dev, no-proc-macro]",
                )
                .value("KINDS")
                .multiple(),
                Opt::new(
                    Id::Invert,
                    Some('i'),
                    "invert",
                    "Invert the tree direction and focus on the given package",
                )
                .optional("SPEC")
                .multiple(),
                Opt::new(
                    Id::Prune,
                    None,
                    "prune",
                    "Prune the given package from the display of the dependency tree",
                )
                .value("SPEC")
                .multiple(),
                Opt::new(
                    Id::Depth,
                    None,
                    "depth",
                    "Maximum display depth of the dependency tree",
                )
                .value("DEPTH"),
                Opt::new(
                    Id::Prefix,
                    None,
                    "prefix",
                    "Change the prefix (indentation) of how each entry is displayed [default: \
                     indent] [possible values: depth, indent, none]",
                )
                .value("PREFIX"),
                Opt::new(
                    Id::NoDedupe,
                    None,
                    "no-dedupe",
                    "Do not de-duplicate (repeats all shared dependencies)",
                ),
                Opt::new(
                    Id::Duplicates,
                    Some('d'),
                    "duplicates",
                    "Show only dependencies which come in multiple versions (implies -i)",
                ),
                Opt::new(
                    Id::Charset,
                    None,
                    "charset",
                    "Character set to use in output [possible values: utf8, ascii]",
                )
                .value("CHARSET"),
                Opt::new(
                    Id::Format,
                    Some('f'),
                    "format",
                    "Format string used for printing dependencies [default: {p}]",
                )
                .value("FORMAT"),
            ]);
            opts.extend(common_options(quiet));
            opts.push(package_option("Package to be used as the root of the tree"));
            opts.push(
                Opt::new(
                    Id::Workspace,
                    None,
                    "workspace",
                    "Display the tree for all packages in the workspace",
                )
                .under(Heading::Package),
            );
            opts.push(
                Opt::new(
                    Id::Exclude,
                    None,
                    "exclude",
                    "Exclude specific workspace members",
                )
                .value("SPEC")
                .multiple()
                .under(Heading::Package),
            );
            opts.extend(feature_options());
            opts.push(target_option(
                "Filter dependencies matching the given target tuple (default host platform). \
                 Pass `all` to include all targets.",
            ));
        }
        DepsKind::Metadata => {
            opts.extend([
                Opt::new(
                    Id::FilterPlatform,
                    None,
                    "filter-platform",
                    "Only include resolve dependencies matching the given target tuple",
                )
                .value("TUPLE")
                .multiple(),
                Opt::new(
                    Id::NoDeps,
                    None,
                    "no-deps",
                    "Output information only about the workspace members and don't fetch \
                     dependencies",
                ),
                Opt::new(
                    Id::FormatVersion,
                    None,
                    "format-version",
                    "Format version [possible values: 1]",
                )
                .value("VERSION"),
            ]);
            opts.extend(common_options(quiet));
            opts.extend(feature_options());
        }
        DepsKind::GenerateLockfile | DepsKind::Fetch => {
            opts.extend(common_options(quiet));
            if kind == DepsKind::Fetch {
                opts.push(target_option("Fetch dependencies for the target tuple"));
            }
        }
        DepsKind::Pkgid => {
            opts.extend(common_options(quiet));
            opts.push(package_option(
                "Argument to get the package ID specifier for",
            ));
        }
        DepsKind::LocateProject => {
            opts.extend([
                Opt::new(
                    Id::Workspace,
                    None,
                    "workspace",
                    "Locate Cargo.toml of the workspace root",
                ),
                Opt::new(
                    Id::LocateFormat,
                    None,
                    "message-format",
                    "Output representation [possible values: json, plain]",
                )
                .value("FMT"),
            ]);
            opts.extend(common_options(quiet));
        }
    }
    opts.push(manifest_path_option(Heading::Manifest));
    if kind == DepsKind::GenerateLockfile {
        opts.push(
            Opt::new(
                Id::IgnoreRustVersion,
                None,
                "ignore-rust-version",
                "Ignore `rust-version` specification in packages",
            )
            .under(Heading::Manifest),
        );
    }
    opts.extend(lock_options(Heading::Manifest));
    opts
}

/// The values of an option that are lists: split at commas (and spaces
/// when `spaces`), without the empty ones.
fn list(
    parsed: &Parsed,
    id: Id,
    spaces: bool,
    usage: &'static str,
) -> Result<Vec<String>, CliError> {
    Ok(parsed
        .strings(id, usage)?
        .iter()
        .flat_map(|list| list.split(|c: char| c == ',' || (spaces && c.is_whitespace())))
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect())
}

fn features(parsed: &Parsed, usage: &'static str) -> Result<FeatureArgs, CliError> {
    Ok(FeatureArgs {
        features: list(parsed, Id::Features, true, usage)?,
        all_features: parsed.has(Id::AllFeatures),
        no_default_features: parsed.has(Id::NoDefaultFeatures),
    })
}

/// `--target` values, each of which must be there.
fn targets(parsed: &Parsed, usage: &'static str) -> Result<Vec<String>, CliError> {
    if parsed.values(Id::Target).any(|value| value.is_none()) {
        return Err(CliError::Invalid(
            "\"--target\" takes a target architecture as an argument.".into(),
        ));
    }
    let mut targets = parsed.strings(Id::Target, usage)?;
    targets.sort_unstable();
    targets.dedup();
    Ok(targets)
}

/// What the command was given.
pub(super) fn args(
    kind: DepsKind,
    parsed: &Parsed,
    usage: &'static str,
) -> Result<Command, CliError> {
    let manifest_path = parsed.os(Id::ManifestPath).map(PathBuf::from);
    let command = match kind {
        DepsKind::Tree => {
            let exclude = parsed.strings(Id::Exclude, usage)?;
            if !exclude.is_empty() && !parsed.has(Id::Workspace) {
                return Err(CliError::Invalid(
                    "--exclude can only be used together with --workspace".into(),
                ));
            }
            DepsCommand::Tree(TreeArgs {
                edges: list(parsed, Id::Edges, false, usage)?,
                invert: parsed.has(Id::Invert),
                invert_specs: parsed
                    .values(Id::Invert)
                    .flatten()
                    .map(|value| utf8(value, usage))
                    .collect::<Result<_, _>>()?,
                prune: parsed.strings(Id::Prune, usage)?,
                depth: parsed.string(Id::Depth, usage)?,
                prefix: parsed.string(Id::Prefix, usage)?,
                no_dedupe: parsed.has(Id::NoDedupe),
                duplicates: parsed.has(Id::Duplicates),
                charset: parsed.string(Id::Charset, usage)?,
                format: parsed.string(Id::Format, usage)?,
                packages: package_specs(parsed, usage)?,
                workspace: parsed.has(Id::Workspace),
                exclude,
                features: features(parsed, usage)?,
                targets: targets(parsed, usage)?,
                manifest_path,
            })
        }
        DepsKind::Metadata => DepsCommand::Metadata(MetadataArgs {
            filter_platform: parsed.strings(Id::FilterPlatform, usage)?,
            no_deps: parsed.has(Id::NoDeps),
            format_version: parsed.string(Id::FormatVersion, usage)?,
            features: features(parsed, usage)?,
            manifest_path,
        }),
        DepsKind::GenerateLockfile => DepsCommand::GenerateLockfile(LockfileArgs {
            manifest_path,
            ignore_rust_version: parsed.has(Id::IgnoreRustVersion),
        }),
        DepsKind::Fetch => DepsCommand::Fetch(FetchArgs {
            targets: targets(parsed, usage)?,
            manifest_path,
        }),
        DepsKind::Pkgid => {
            let mut specs = package_specs(parsed, usage)?;
            for spec in &parsed.positionals {
                specs.push(utf8(spec, usage)?);
            }
            if specs.len() > 1 {
                return Err(CliError::Invalid(
                    "`ship pkgid` takes one package specification".into(),
                ));
            }
            DepsCommand::Pkgid(PkgidArgs {
                spec: specs.pop(),
                manifest_path,
            })
        }
        DepsKind::LocateProject => {
            let plain = match parsed.string(Id::LocateFormat, usage)?.as_deref() {
                None | Some("json") => false,
                Some("plain") => true,
                Some(other) => {
                    return Err(CliError::InvalidValue {
                        value: other.to_string(),
                        option: "--message-format <FMT>".into(),
                        possible: &["json", "plain"],
                    });
                }
            };
            DepsCommand::LocateProject(LocateArgs {
                workspace: parsed.has(Id::Workspace),
                plain,
                manifest_path,
            })
        }
    };
    Ok(Command::Deps(command))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, parse};
    use std::ffi::OsString;

    fn cli(args: &[&str]) -> Cli {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        parse(&args).unwrap_or_else(|e| panic!("{args:?}: {e}"))
    }

    #[test]
    fn tree_options() {
        let Command::Deps(DepsCommand::Tree(tree)) = cli(&[
            "tree",
            "-e",
            "features,no-dev",
            "-i",
            "serde",
            "--depth=2",
            "-p",
            "app",
            "-d",
            "--prefix",
            "none",
            "-f",
            "{p}",
            "--target",
            "all",
            "--all-features",
        ])
        .command
        else {
            panic!("not a tree");
        };
        assert_eq!(tree.edges, ["features", "no-dev"]);
        assert!(tree.invert && tree.duplicates && tree.features.all_features);
        assert_eq!(tree.invert_specs, ["serde"]);
        assert_eq!(tree.depth.as_deref(), Some("2"));
        assert_eq!(tree.packages, ["app"]);
        assert_eq!(tree.prefix.as_deref(), Some("none"));
        assert_eq!(tree.format.as_deref(), Some("{p}"));
        assert_eq!(tree.targets, ["all"]);
        // `-i` alone inverts what `-p` names.
        let Command::Deps(DepsCommand::Tree(tree)) = cli(&["tree", "-i", "-p", "app"]).command
        else {
            panic!("not a tree");
        };
        assert!(tree.invert && tree.invert_specs.is_empty());
    }

    #[test]
    fn the_other_commands() {
        let Command::Deps(DepsCommand::Metadata(metadata)) = cli(&[
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--filter-platform",
            "wasm32-wasip1",
        ])
        .command
        else {
            panic!("not metadata");
        };
        assert!(metadata.no_deps);
        assert_eq!(metadata.format_version.as_deref(), Some("1"));
        assert_eq!(metadata.filter_platform, ["wasm32-wasip1"]);
        let Command::Deps(DepsCommand::Pkgid(pkgid)) = cli(&["pkgid", "serde@1"]).command else {
            panic!("not pkgid");
        };
        assert_eq!(pkgid.spec.as_deref(), Some("serde@1"));
        let Command::Deps(DepsCommand::LocateProject(locate)) =
            cli(&["locate-project", "--workspace", "--message-format=plain"]).command
        else {
            panic!("not locate-project");
        };
        assert!(locate.workspace && locate.plain);
        assert!(matches!(
            cli(&["generate-lockfile"]).command,
            Command::Deps(DepsCommand::GenerateLockfile(_))
        ));
        assert!(matches!(
            cli(&["fetch", "--target", "x86_64-pc-windows-msvc"]).command,
            Command::Deps(DepsCommand::Fetch(_))
        ));
    }
}
