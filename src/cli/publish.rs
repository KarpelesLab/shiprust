//! The commands about packaging and registries: `package`, `publish`,
//! `login`, `logout`, `search`, `info`, `owner`, `yank` and `vendor`. Their option
//! tables, in the order of cargo's help, and what each was given.
//!
//! # What differs from cargo
//!
//! - `ship package --message-format` (unstable in cargo) does not exist.
//! - `ship login -- <args>` (arguments for a credential provider) is
//!   refused: only cargo's built-in `cargo:token` provider is supported.

use super::{
    BuildArgs, CliError, Command, Heading, Id, Mode, Opt, Parsed, build_args, common_options,
    lock_options, manifest_path_option, package_option, utf8,
};
use std::path::PathBuf;

/// The commands about packaging and registries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PubKind {
    /// `package`.
    Package,
    /// `publish`.
    Publish,
    /// `login`.
    Login,
    /// `logout`.
    Logout,
    /// `search`.
    Search,
    /// `info`.
    Info,
    /// `owner`.
    Owner,
    /// `yank`.
    Yank,
    /// `vendor`.
    Vendor,
}

impl PubKind {
    /// The name of the command.
    pub fn name(self) -> &'static str {
        match self {
            PubKind::Package => "package",
            PubKind::Publish => "publish",
            PubKind::Login => "login",
            PubKind::Logout => "logout",
            PubKind::Search => "search",
            PubKind::Info => "info",
            PubKind::Owner => "owner",
            PubKind::Yank => "yank",
            PubKind::Vendor => "vendor",
        }
    }

    /// The usage line of the command, without `Usage: `.
    pub fn usage(self) -> &'static str {
        match self {
            PubKind::Package => "ship package [OPTIONS]",
            PubKind::Publish => "ship publish [OPTIONS]",
            PubKind::Login => "ship login [OPTIONS] [TOKEN]",
            PubKind::Logout => "ship logout [OPTIONS]",
            PubKind::Search => "ship search [OPTIONS] [QUERY]...",
            PubKind::Info => "ship info [OPTIONS] <SPEC>",
            PubKind::Owner => "ship owner [OPTIONS] [CRATE]",
            PubKind::Yank => "ship yank [OPTIONS] [CRATE]",
            PubKind::Vendor => "ship vendor [OPTIONS] [path]",
        }
    }

    /// What the command does with arguments that are not options.
    pub(super) fn mode(self) -> Mode {
        match self {
            PubKind::Package | PubKind::Publish | PubKind::Logout => Mode::NoPositional,
            _ => Mode::Specs,
        }
    }

    /// The `Arguments:` part of the help, if the command has arguments.
    pub(super) fn arguments(self) -> &'static str {
        match self {
            PubKind::Login => {
                "\nArguments:\n  [TOKEN]  The API token; read from standard input when absent\n"
            }
            PubKind::Search => "\nArguments:\n  [QUERY]...  What to search for\n",
            PubKind::Info => {
                "\nArguments:\n  <SPEC>  Package to inspect: `name` or `name@version`\n"
            }
            PubKind::Owner | PubKind::Yank => {
                "\nArguments:\n  [CRATE]  The crate; the package of the current directory when \
                 absent\n"
            }
            PubKind::Vendor => {
                "\nArguments:\n  [path]  Where to vendor crates (`vendor` by default)\n"
            }
            _ => "",
        }
    }
}

/// A command about packaging or a registry, with what it was given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PubCommand {
    /// `ship package`.
    Package(PackageArgs),
    /// `ship publish`.
    Publish(PublishArgs),
    /// `ship login`.
    Login(LoginArgs),
    /// `ship logout`.
    Logout(RegistryArgs),
    /// `ship search`.
    Search(SearchArgs),
    /// `ship info`.
    Info(InfoArgs),
    /// `ship owner`.
    Owner(OwnerArgs),
    /// `ship yank`.
    Yank(YankArgs),
    /// `ship vendor`.
    Vendor(VendorArgs),
}

/// Which registry a command is about.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RegistryArgs {
    /// `--registry`: a name of the configuration.
    pub registry: Option<String>,
    /// `--index`: the URL of an index.
    pub index: Option<String>,
    /// `--token`.
    pub token: Option<String>,
}

/// `ship package`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageArgs {
    /// Package selection, features, jobs, the target directory: what the
    /// verification build is given.
    pub build: BuildArgs,
    /// `--registry` and `--index`: where the package is meant for.
    pub registry: RegistryArgs,
    /// `-l`/`--list`.
    pub list: bool,
    /// `--no-verify`.
    pub no_verify: bool,
    /// `--no-metadata`.
    pub no_metadata: bool,
    /// `--allow-dirty`.
    pub allow_dirty: bool,
    /// `--exclude-lockfile`.
    pub exclude_lockfile: bool,
}

/// `ship publish`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PublishArgs {
    /// What `ship package` takes too.
    pub package: PackageArgs,
    /// `-n`/`--dry-run`.
    pub dry_run: bool,
}

/// `ship login`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoginArgs {
    /// `--registry`.
    pub registry: RegistryArgs,
    /// The token given as an argument.
    pub token: Option<String>,
}

/// `ship search`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchArgs {
    /// `--registry` and `--index`.
    pub registry: RegistryArgs,
    /// The words to search for.
    pub query: Vec<String>,
    /// `--limit`.
    pub limit: Option<u32>,
}

/// `ship info`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InfoArgs {
    /// `--registry` and `--index`.
    pub registry: RegistryArgs,
    /// The package: `name` or `name@version`.
    pub spec: String,
}

/// `ship owner`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OwnerArgs {
    /// `--registry`, `--index` and `--token`.
    pub registry: RegistryArgs,
    /// The crate.
    pub krate: Option<String>,
    /// `-a`/`--add`, each one given.
    pub add: Vec<String>,
    /// `-r`/`--remove`, each one given.
    pub remove: Vec<String>,
    /// `-l`/`--list`.
    pub list: bool,
}

/// `ship yank`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct YankArgs {
    /// `--registry`, `--index` and `--token`.
    pub registry: RegistryArgs,
    /// The crate, which may be `name@version`.
    pub krate: Option<String>,
    /// `--version`.
    pub version: Option<String>,
    /// `--undo`.
    pub undo: bool,
}

/// `ship vendor`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VendorArgs {
    /// Where to vendor.
    pub path: Option<PathBuf>,
    /// `--no-delete`.
    pub no_delete: bool,
    /// `-s`/`--sync`, each one given.
    pub sync: Vec<PathBuf>,
    /// `--respect-source-config`.
    pub respect_source_config: bool,
    /// `--versioned-dirs`.
    pub versioned_dirs: bool,
    /// `--manifest-path`.
    pub manifest_path: Option<PathBuf>,
}

/// `--index` and `--registry`, with what the command does there.
fn registry_options(what: &str, index: bool) -> Vec<Opt> {
    let mut opts = Vec::new();
    if index {
        opts.push(
            Opt::new(
                Id::Index,
                None,
                "index",
                format!("Registry index URL to {what}"),
            )
            .value("INDEX"),
        );
    }
    opts.push(
        Opt::new(
            Id::Registry,
            None,
            "registry",
            format!("Registry to {what}"),
        )
        .value("REGISTRY"),
    );
    opts
}

/// `--token`.
fn token_option() -> Opt {
    Opt::new(
        Id::Token,
        None,
        "token",
        "API token to use when authenticating",
    )
    .value("TOKEN")
}

/// The options of the command, in the order of cargo's help.
pub(super) fn options(kind: PubKind) -> Vec<Opt> {
    let quiet = "Do not print ship log messages";
    let mut opts = Vec::new();
    match kind {
        PubKind::Package | PubKind::Publish => {
            let publish = kind == PubKind::Publish;
            let (what, verb) = if publish {
                ("upload the package to", "publish")
            } else {
                ("prepare the package for", "assemble")
            };
            if publish {
                opts.push(Opt::new(
                    Id::DryRun,
                    Some('n'),
                    "dry-run",
                    "Perform all checks without uploading",
                ));
            }
            opts.extend(registry_options(what, true));
            if publish {
                opts.push(token_option().hidden());
            } else {
                opts.push(Opt::new(
                    Id::List,
                    Some('l'),
                    "list",
                    "Print files included in a package without making one",
                ));
            }
            opts.push(Opt::new(
                Id::NoVerify,
                None,
                "no-verify",
                "Don't verify the contents by building them",
            ));
            if !publish {
                opts.push(Opt::new(
                    Id::NoMetadata,
                    None,
                    "no-metadata",
                    "Ignore warnings about a lack of human-usable metadata",
                ));
            }
            opts.push(Opt::new(
                Id::AllowDirty,
                None,
                "allow-dirty",
                "Allow dirty working directories to be packaged",
            ));
            if !publish {
                opts.push(Opt::new(
                    Id::ExcludeLockfile,
                    None,
                    "exclude-lockfile",
                    "Don't include the lock file when packaging",
                ));
            }
            opts.extend(common_options(quiet));
            let capital = if publish { "Publish" } else { "Assemble" };
            opts.push(package_option(if publish {
                "Package(s) to publish"
            } else {
                "Package(s) to assemble"
            }));
            opts.push(
                Opt::new(
                    Id::Workspace,
                    None,
                    "workspace",
                    format!("{capital} all packages in the workspace"),
                )
                .under(Heading::Package),
            );
            opts.push(
                Opt::new(
                    Id::Exclude,
                    None,
                    "exclude",
                    format!("Don't {verb} specified packages"),
                )
                .value("SPEC")
                .multiple()
                .under(Heading::Package),
            );
            opts.extend([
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
                Opt::new(Id::Target, None, "target", "Build for the target tuple")
                    .optional("TUPLE")
                    .multiple()
                    .under(Heading::Compilation),
                Opt::new(
                    Id::TargetDir,
                    None,
                    "target-dir",
                    "Directory for all generated artifacts",
                )
                .value("DIRECTORY")
                .under(Heading::Compilation),
                Opt::new(
                    Id::Jobs,
                    Some('j'),
                    "jobs",
                    "Number of parallel jobs, defaults to # of CPUs.",
                )
                .value("N")
                .under(Heading::Compilation),
                Opt::new(
                    Id::KeepGoing,
                    None,
                    "keep-going",
                    "Do not abort the build as soon as there is an error",
                )
                .under(Heading::Compilation),
            ]);
            opts.push(manifest_path_option(Heading::Manifest));
        }
        PubKind::Login | PubKind::Logout => {
            opts.extend(registry_options("use", false));
            opts.extend(common_options(quiet));
        }
        PubKind::Search => {
            opts.push(
                Opt::new(
                    Id::Limit,
                    None,
                    "limit",
                    "Limit the number of results (default: 10, max: 100)",
                )
                .value("LIMIT"),
            );
            opts.extend(registry_options("search packages in", true));
            opts.extend(common_options(quiet));
        }
        PubKind::Info => {
            opts.extend(registry_options("search packages in", true));
            opts.extend(common_options(quiet));
        }
        PubKind::Owner => {
            opts.extend([
                Opt::new(
                    Id::OwnerAdd,
                    Some('a'),
                    "add",
                    "Name of a user or team to invite as an owner",
                )
                .value("LOGIN")
                .multiple(),
                Opt::new(
                    Id::OwnerRemove,
                    Some('r'),
                    "remove",
                    "Name of a user or team to remove as an owner",
                )
                .value("LOGIN")
                .multiple(),
                Opt::new(Id::List, Some('l'), "list", "List owners of a crate"),
            ]);
            opts.extend(registry_options("modify owners for", true));
            opts.push(token_option());
            opts.extend(common_options(quiet));
        }
        PubKind::Yank => {
            opts.extend([
                Opt::new(
                    Id::YankVersion,
                    None,
                    "version",
                    "The version to yank or un-yank",
                )
                .value("VERSION"),
                Opt::new(
                    Id::Undo,
                    None,
                    "undo",
                    "Undo a yank, putting a version back into the index",
                ),
            ]);
            opts.extend(registry_options("yank from", true));
            opts.push(token_option());
            opts.extend(common_options(quiet));
        }
        PubKind::Vendor => {
            opts.extend([
                Opt::new(
                    Id::NoDelete,
                    None,
                    "no-delete",
                    "Don't delete older crates in the vendor directory",
                ),
                Opt::new(
                    Id::Sync,
                    Some('s'),
                    "sync",
                    "Additional `Cargo.toml` to sync and vendor",
                )
                .value("TOML")
                .multiple(),
                Opt::new(
                    Id::RespectSourceConfig,
                    None,
                    "respect-source-config",
                    "Respect `[source]` config in `.cargo/config`",
                ),
                Opt::new(
                    Id::VersionedDirs,
                    None,
                    "versioned-dirs",
                    "Always include version in subdir name",
                ),
            ]);
            opts.extend(common_options(quiet));
            opts.push(manifest_path_option(Heading::Manifest));
        }
    }
    opts.extend(lock_options(Heading::Manifest));
    opts
}

/// `--registry`, `--index` and `--token`, which cargo does not take
/// together.
fn registry(parsed: &Parsed, usage: &'static str) -> Result<RegistryArgs, CliError> {
    if parsed.has(Id::Registry) && parsed.has(Id::Index) {
        return Err(CliError::Conflict {
            option: "--index <INDEX>".into(),
            other: "--registry <REGISTRY>".into(),
            usage,
        });
    }
    Ok(RegistryArgs {
        registry: parsed.string(Id::Registry, usage)?,
        index: parsed.string(Id::Index, usage)?,
        token: parsed.string(Id::Token, usage)?,
    })
}

/// The one argument the command takes at most.
fn one(parsed: &Parsed, usage: &'static str) -> Result<Option<String>, CliError> {
    match parsed.positionals.as_slice() {
        [] => Ok(None),
        [one] => utf8(one, usage).map(Some),
        [_, extra, ..] => Err(CliError::UnexpectedArgument {
            tips: Vec::new(),
            arg: extra.to_string_lossy().into_owned(),
            usage,
        }),
    }
}

/// What the command was given.
pub(super) fn args(
    kind: PubKind,
    parsed: &Parsed,
    usage: &'static str,
) -> Result<Command, CliError> {
    let package = |parsed: &Parsed| -> Result<PackageArgs, CliError> {
        Ok(PackageArgs {
            build: build_args(parsed, usage)?,
            registry: registry(parsed, usage)?,
            list: parsed.has(Id::List),
            no_verify: parsed.has(Id::NoVerify),
            no_metadata: parsed.has(Id::NoMetadata),
            allow_dirty: parsed.has(Id::AllowDirty),
            exclude_lockfile: parsed.has(Id::ExcludeLockfile),
        })
    };
    let command = match kind {
        PubKind::Package => PubCommand::Package(package(parsed)?),
        PubKind::Publish => PubCommand::Publish(PublishArgs {
            package: package(parsed)?,
            dry_run: parsed.has(Id::DryRun),
        }),
        PubKind::Login => PubCommand::Login(LoginArgs {
            registry: registry(parsed, usage)?,
            token: one(parsed, usage)?,
        }),
        PubKind::Logout => PubCommand::Logout(registry(parsed, usage)?),
        PubKind::Search => {
            let limit = match parsed.string(Id::Limit, usage)? {
                None => None,
                Some(text) => Some(text.parse::<u32>().map_err(|e| {
                    CliError::Invalid(format!("invalid value '{text}' for '--limit <LIMIT>': {e}"))
                })?),
            };
            PubCommand::Search(SearchArgs {
                registry: registry(parsed, usage)?,
                query: parsed
                    .positionals
                    .iter()
                    .map(|word| utf8(word, usage))
                    .collect::<Result<_, _>>()?,
                limit,
            })
        }
        PubKind::Info => PubCommand::Info(InfoArgs {
            registry: registry(parsed, usage)?,
            spec: one(parsed, usage)?.ok_or_else(|| {
                CliError::Invalid(format!(
                    "the following required arguments were not provided:\n  <SPEC>\n\n\
                     Usage: {usage}\n\nFor more information, try '--help'."
                ))
            })?,
        }),
        PubKind::Owner => PubCommand::Owner(OwnerArgs {
            registry: registry(parsed, usage)?,
            krate: one(parsed, usage)?,
            add: parsed.strings(Id::OwnerAdd, usage)?,
            remove: parsed.strings(Id::OwnerRemove, usage)?,
            list: parsed.has(Id::List),
        }),
        PubKind::Yank => PubCommand::Yank(YankArgs {
            registry: registry(parsed, usage)?,
            krate: one(parsed, usage)?,
            version: parsed.string(Id::YankVersion, usage)?,
            undo: parsed.has(Id::Undo),
        }),
        PubKind::Vendor => {
            if parsed.positionals.len() > 1 {
                return Err(CliError::UnexpectedArgument {
                    tips: Vec::new(),
                    arg: parsed.positionals[1].to_string_lossy().into_owned(),
                    usage,
                });
            }
            PubCommand::Vendor(VendorArgs {
                path: parsed.positionals.first().map(PathBuf::from),
                no_delete: parsed.has(Id::NoDelete),
                sync: parsed
                    .values(Id::Sync)
                    .flatten()
                    .map(PathBuf::from)
                    .collect(),
                respect_source_config: parsed.has(Id::RespectSourceConfig),
                versioned_dirs: parsed.has(Id::VersionedDirs),
                manifest_path: parsed.os(Id::ManifestPath).map(PathBuf::from),
            })
        }
    };
    Ok(Command::Publishing(command))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, parse};
    use std::ffi::OsString;

    fn cli(args: &[&str]) -> Result<Cli, CliError> {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        parse(&args)
    }

    fn command(args: &[&str]) -> PubCommand {
        match cli(args).unwrap().command {
            Command::Publishing(command) => command,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn package_and_publish() {
        let PubCommand::Package(args) = command(&[
            "package",
            "-l",
            "--no-verify",
            "--allow-dirty",
            "-p",
            "a",
            "-j2",
            "--registry",
            "mine",
        ]) else {
            panic!()
        };
        assert!(args.list && args.no_verify && args.allow_dirty && !args.no_metadata);
        assert_eq!(args.build.packages, ["a"]);
        assert_eq!(args.registry.registry.as_deref(), Some("mine"));
        let PubCommand::Publish(args) = command(&[
            "publish",
            "-n",
            "--token",
            "t",
            "--index",
            "sparse+http://x/",
        ]) else {
            panic!()
        };
        assert!(args.dry_run);
        assert_eq!(args.package.registry.token.as_deref(), Some("t"));
        assert_eq!(
            args.package.registry.index.as_deref(),
            Some("sparse+http://x/")
        );
        assert!(cli(&["publish", "--index", "x", "--registry", "y"]).is_err());
        assert!(cli(&["package", "extra"]).is_err());
    }

    #[test]
    fn the_registry_commands() {
        let PubCommand::Login(args) = command(&["login", "--registry", "r", "tok"]) else {
            panic!()
        };
        assert_eq!(args.token.as_deref(), Some("tok"));
        assert_eq!(args.registry.registry.as_deref(), Some("r"));
        let PubCommand::Search(args) = command(&["search", "a", "b", "--limit", "3"]) else {
            panic!()
        };
        assert_eq!(args.query, ["a", "b"]);
        assert_eq!(args.limit, Some(3));
        let PubCommand::Owner(args) = command(&["owner", "-a", "x", "-a", "y", "-r", "z", "krate"])
        else {
            panic!()
        };
        assert_eq!((args.add.len(), args.remove.len()), (2, 1));
        assert_eq!(args.krate.as_deref(), Some("krate"));
        let PubCommand::Yank(args) = command(&["yank", "k@1.0.0", "--undo"]) else {
            panic!()
        };
        assert!(args.undo && args.version.is_none());
        let PubCommand::Vendor(args) =
            command(&["vendor", "--versioned-dirs", "-s", "x.toml", "d"])
        else {
            panic!()
        };
        assert!(args.versioned_dirs);
        assert_eq!(args.path, Some(PathBuf::from("d")));
        assert_eq!(args.sync, [PathBuf::from("x.toml")]);
        assert!(cli(&["yank", "a", "b"]).is_err());
    }
}
