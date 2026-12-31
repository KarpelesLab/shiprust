//! The `[profile.*]` tables and what they resolve to for one compilation.

use super::table::{Diag, Tbl, expected};
use super::{Error, Stage, Unsupported, Warning};
use std::collections::BTreeMap;
use std::path::Path;
use toml::{Table, Value};

/// How much debug information to produce (`debug`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DebugInfo {
    /// `0`, `false` or `"none"`.
    None,
    /// `"line-directives-only"`.
    LineDirectivesOnly,
    /// `"line-tables-only"`.
    LineTablesOnly,
    /// `1` or `"limited"`.
    Limited,
    /// `2`, `true` or `"full"`.
    Full,
}

impl DebugInfo {
    /// The value of `-C debuginfo=`; `None` when no flag is needed.
    pub fn rustc_value(self) -> Option<&'static str> {
        match self {
            DebugInfo::None => None,
            DebugInfo::LineDirectivesOnly => Some("line-directives-only"),
            DebugInfo::LineTablesOnly => Some("line-tables-only"),
            DebugInfo::Limited => Some("1"),
            DebugInfo::Full => Some("2"),
        }
    }
}

/// Link-time optimization (`lto`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Lto {
    /// `"off"`: no LTO at all (`-C lto=off`).
    Off,
    /// `false`, the default: only "thin local" LTO within a crate, which is
    /// the compiler's default and needs no flag.
    ThinLocal,
    /// `"thin"`.
    Thin,
    /// `true` or `"fat"`.
    Fat,
}

/// What to strip from the binary (`strip`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Strip {
    /// `false` or `"none"`.
    None,
    /// `"debuginfo"`.
    Debuginfo,
    /// `true` or `"symbols"`.
    Symbols,
}

/// The panic strategy (`panic`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Panic {
    /// `"unwind"`.
    Unwind,
    /// `"abort"`.
    Abort,
}

/// The settings a profile table can give; `None` is "not given here".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Partial {
    opt_level: Option<String>,
    debug: Option<DebugInfo>,
    split_debuginfo: Option<String>,
    strip: Option<Strip>,
    debug_assertions: Option<bool>,
    overflow_checks: Option<bool>,
    lto: Option<Lto>,
    panic: Option<Panic>,
    incremental: Option<bool>,
    codegen_units: Option<u32>,
    rpath: Option<bool>,
}

impl Partial {
    /// Takes every setting `over` gives.
    fn merge(&mut self, over: &Partial) {
        fn take<T: Clone>(into: &mut Option<T>, from: &Option<T>) {
            if from.is_some() {
                into.clone_from(from);
            }
        }
        take(&mut self.opt_level, &over.opt_level);
        take(&mut self.debug, &over.debug);
        take(&mut self.split_debuginfo, &over.split_debuginfo);
        take(&mut self.strip, &over.strip);
        take(&mut self.debug_assertions, &over.debug_assertions);
        take(&mut self.overflow_checks, &over.overflow_checks);
        take(&mut self.lto, &over.lto);
        take(&mut self.panic, &over.panic);
        take(&mut self.incremental, &over.incremental);
        take(&mut self.codegen_units, &over.codegen_units);
        take(&mut self.rpath, &over.rpath);
    }
}

/// One `[profile.<name>]` table.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct RawProfile {
    inherits: Option<String>,
    settings: Partial,
    /// `[profile.<name>.package.<spec>]`, by spec.
    package: BTreeMap<String, Partial>,
    /// `[profile.<name>.build-override]`.
    build_override: Option<Partial>,
}

impl RawProfile {
    fn merge(&mut self, over: &RawProfile) {
        self.settings.merge(&over.settings);
        for (spec, partial) in &over.package {
            self.package.entry(spec.clone()).or_default().merge(partial);
        }
        if let Some(partial) = &over.build_override {
            self.build_override
                .get_or_insert_with(Partial::default)
                .merge(partial);
        }
    }

    /// Puts the same profile of a higher layer (the configuration over the
    /// manifest) on top: as [`RawProfile::merge`], and its `inherits` wins.
    fn overlay(&mut self, over: &RawProfile) {
        if over.inherits.is_some() {
            self.inherits.clone_from(&over.inherits);
        }
        self.merge(over);
    }
}

/// What the profiles of the configuration said besides their settings.
#[derive(Debug, Default)]
pub struct ConfigFindings {
    /// What cargo warns about.
    pub warnings: Vec<Warning>,
    /// What is asked for and not done yet: the command must not go on.
    pub unsupported: Vec<Unsupported>,
}

/// The unit a profile is resolved for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProfileQuery<'a> {
    /// The package being compiled.
    pub package_name: &'a str,
    /// Its version.
    pub package_version: &'a str,
    /// Whether it is a member of the workspace (`package."*"` overrides are
    /// for the others).
    pub is_member: bool,
    /// Whether the unit runs on the host at build time: a build script, a
    /// procedural macro, or a dependency of either. These get
    /// `build-override` and its defaults.
    pub for_host: bool,
    /// Whether the sources are local (a path package). Incremental
    /// compilation is off for registry and git packages.
    pub is_local: bool,
}

/// The settings to compile one unit with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileSettings {
    /// The profile these come from.
    pub name: String,
    /// Whether the root of the profile's `inherits` chain is `release`
    /// (and not `dev`): what a build script is told as `PROFILE`.
    pub release: bool,
    /// `-C opt-level=`: `0`, `1`, `2`, `3`, `s` or `z`.
    pub opt_level: String,
    /// `-C debuginfo=`.
    pub debug: DebugInfo,
    /// For a host unit whose `debug` no `build-override` set: cargo only
    /// applies [`ProfileSettings::debug`] if the very same unit is also
    /// needed with debug information by a non-host unit; otherwise it
    /// builds the unit without any. Treat as `DebugInfo::None` unless units
    /// are shared that way.
    pub debug_deferred: bool,
    /// `-C split-debuginfo=`, when given: `off`, `packed` or `unpacked`.
    pub split_debuginfo: Option<String>,
    /// `-C strip=`.
    pub strip: Strip,
    /// True when no profile set `strip`: cargo then strips debug
    /// information (`Strip::Debuginfo`) from a root unit if nothing in its
    /// dependency graph is built with debug information, as in the default
    /// `release` profile.
    pub strip_deferred: bool,
    /// `-C debug-assertions=`.
    pub debug_assertions: bool,
    /// `-C overflow-checks=`.
    pub overflow_checks: bool,
    /// `-C lto=` and friends.
    pub lto: Lto,
    /// `-C panic=`. Always `Unwind` for host units; the planner must also
    /// use `Unwind` for tests, benchmarks and what they depend on, whatever
    /// this says.
    pub panic: Panic,
    /// Whether to compile incrementally.
    pub incremental: bool,
    /// `-C codegen-units=`, when given; the compiler's default otherwise
    /// (256 when incremental, 16 when not).
    pub codegen_units: Option<u32>,
    /// `-C rpath`.
    pub rpath: bool,
}

/// The profiles of a workspace: cargo's built-in ones with the root
/// manifest's `[profile.*]` tables over them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Profiles {
    raw: BTreeMap<String, RawProfile>,
}

/// The built-in profile a built-in name inherits from; `None` for the two
/// roots and for custom names.
fn builtin_parent(name: &str) -> Option<&'static str> {
    match name {
        "test" | "doc" => Some("dev"),
        "bench" => Some("release"),
        _ => None,
    }
}

fn is_builtin(name: &str) -> bool {
    matches!(name, "dev" | "release" | "test" | "bench" | "doc")
}

impl Profiles {
    /// Reads the `[profile]` table `tbl`.
    pub(super) fn parse(tbl: &Tbl<'_>, diag: &mut Diag) -> Result<Profiles, Error> {
        let mut raw = BTreeMap::new();
        for (name, value) in tbl.entries() {
            let Value::Table(table) = value else {
                return Err(tbl.err(name, expected("a table", value)));
            };
            check_name(name).map_err(|message| tbl.err(name, message))?;
            // Cargo accepts these two tables and does nothing with them.
            if name == "debug" {
                continue;
            }
            if name == "doc" {
                diag.warn(
                    Stage::Profiles,
                    "profile `doc` is deprecated and has no effect",
                );
                continue;
            }
            let profile_tbl = tbl.sub(name, table);
            let profile = raw_profile(name, &profile_tbl, diag)?;
            profile_tbl.finish(Stage::Keys, diag);
            raw.insert(name.to_string(), profile);
        }
        let profiles = Profiles { raw };
        // Every declared profile must have a sound chain.
        for name in profiles.raw.keys() {
            profiles
                .chain(name)
                .map_err(|message| tbl.err(name, message))?;
        }
        Ok(profiles)
    }

    /// Layers the profiles of the cargo configuration over the manifest's,
    /// as cargo does: every profile the manifest declares takes the settings
    /// the configuration gives for it, and the profile `requested` and those
    /// it inherits from may be declared by the configuration alone (a custom
    /// one then needs its `inherits`). A profile only the configuration has
    /// and that the build does not use is not looked at.
    ///
    /// `source` gives the `[profile.<name>]` table of the configuration for
    /// a name, with the environment's values in it, or `None`; `origin` is
    /// what messages name as the file.
    pub fn apply_config(
        &mut self,
        requested: &str,
        origin: &Path,
        source: &mut dyn FnMut(&str) -> Result<Option<Table>, String>,
    ) -> Result<ConfigFindings, Error> {
        let mut diag = Diag::new(origin);
        let mut read = |name: &str, diag: &mut Diag| -> Result<Option<RawProfile>, Error> {
            let fail =
                |message: String| Error::new(origin, Some(format!("profile.{name}")), message);
            let Some(table) = source(name).map_err(fail)? else {
                return Ok(None);
            };
            check_name(name).map_err(fail)?;
            let tbl = Tbl::new(origin, format!("profile.{name}"), &table);
            // Keys cargo does not know are not reported in a configuration.
            raw_profile(name, &tbl, diag).map(Some)
        };
        let declared: Vec<String> = self.raw.keys().cloned().collect();
        for name in &declared {
            if let Some(over) = read(name, &mut diag)?
                && let Some(profile) = self.raw.get_mut(name)
            {
                profile.overlay(&over);
            }
        }
        // The chain of the profile in use, through what the configuration
        // alone declares.
        let mut seen: Vec<String> = Vec::new();
        let mut current = requested.to_string();
        while !seen.contains(&current) && !matches!(current.as_str(), "debug" | "doc") {
            seen.push(current.clone());
            if !declared.contains(&current)
                && let Some(profile) = read(&current, &mut diag)?
            {
                self.raw.insert(current.clone(), profile);
            }
            let parent = match current.as_str() {
                "dev" | "release" => None,
                name => self
                    .raw
                    .get(name)
                    .and_then(|profile| profile.inherits.clone())
                    .or_else(|| builtin_parent(name).map(str::to_string)),
            };
            match parent {
                Some(parent) => current = parent,
                None => break,
            }
        }
        if self.contains(requested) {
            self.chain(requested).map_err(|message| {
                Error::new(origin, Some(format!("profile.{requested}")), message)
            })?;
        }
        Ok(ConfigFindings {
            warnings: diag.warnings,
            unsupported: diag.unsupported,
        })
    }

    /// Whether `name` can be asked for: a built-in profile or one the
    /// manifest declares.
    pub fn contains(&self, name: &str) -> bool {
        is_builtin(name) || self.raw.contains_key(name)
    }

    /// The names of the custom profiles the manifest declares.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn custom_names(&self) -> impl Iterator<Item = &str> {
        self.raw
            .keys()
            .map(String::as_str)
            .filter(|name| !is_builtin(name))
    }

    /// The directory under the target directory the artifacts of a profile
    /// go to: `debug` for `dev` and `test`, `release` for `release` and
    /// `bench`, the profile's own name for a custom one.
    pub fn dir_name<'a>(&self, name: &'a str) -> &'a str {
        match name {
            "dev" | "test" | "doc" => "debug",
            "bench" => "release",
            other => other,
        }
    }

    /// The profiles `name` inherits from, root (`dev` or `release`) first,
    /// `name` itself last.
    fn chain<'a>(&'a self, name: &'a str) -> Result<Vec<&'a str>, String> {
        let mut chain = vec![name];
        let mut current = name;
        loop {
            let declared = self.raw.get(current).and_then(|p| p.inherits.as_deref());
            let parent = match (current, declared) {
                ("dev" | "release", _) => break,
                (_, Some(parent)) => parent,
                (_, None) => match builtin_parent(current) {
                    Some(parent) => parent,
                    None if self.raw.contains_key(current) => {
                        return Err(format!(
                            "profile `{current}` is missing an `inherits` directive (`inherits` \
                             is required for all profiles except `dev` or `release`)"
                        ));
                    }
                    None => return Err(format!("profile `{current}` is not defined")),
                },
            };
            if chain.contains(&parent) {
                return Err(format!(
                    "profile inheritance loop detected with profile `{current}` inheriting \
                     `{parent}`"
                ));
            }
            if !self.contains(parent) {
                return Err(format!(
                    "profile `{current}` inherits from `{parent}`, but that profile is not \
                     defined"
                ));
            }
            chain.push(parent);
            current = parent;
        }
        chain.reverse();
        Ok(chain)
    }

    /// The settings of the profile `name` for one unit: cargo's defaults for
    /// the root profile, the tables of the inheritance chain, then
    /// `build-override` (host units) and the matching `package` overrides.
    ///
    /// Fails when the profile does not exist or two `package` specs match
    /// the unit.
    pub fn resolve(&self, name: &str, query: &ProfileQuery<'_>) -> Result<ProfileSettings, String> {
        let chain = self.chain(name)?;
        let release = chain[0] == "release";
        let mut merged = RawProfile::default();
        for link in &chain {
            if let Some(raw) = self.raw.get(*link) {
                merged.merge(raw);
            }
        }

        let mut settings = ProfileSettings {
            name: name.to_string(),
            release,
            opt_level: if release { "3" } else { "0" }.to_string(),
            debug: if release {
                DebugInfo::None
            } else {
                DebugInfo::Full
            },
            debug_deferred: false,
            split_debuginfo: None,
            strip: Strip::None,
            strip_deferred: true,
            debug_assertions: !release,
            overflow_checks: !release,
            lto: Lto::ThinLocal,
            panic: Panic::Unwind,
            incremental: !release,
            codegen_units: None,
            rpath: false,
        };
        apply(&mut settings, &merged.settings);
        if query.for_host {
            // Build-time code should compile fast; how fast it runs matters
            // little.
            settings.opt_level = "0".to_string();
            settings.codegen_units = None;
            settings.debug_deferred = true;
            if let Some(partial) = &merged.build_override {
                apply(&mut settings, partial);
            }
        }
        if !query.is_member
            && let Some(partial) = merged.package.get("*")
        {
            apply(&mut settings, partial);
        }
        let mut matching = merged
            .package
            .iter()
            .filter(|(spec, _)| spec_matches(spec, query.package_name, query.package_version));
        if let Some((spec, partial)) = matching.next() {
            if let Some((other, _)) = matching.next() {
                return Err(format!(
                    "multiple package overrides in profile `{name}` match package `{} v{}`: \
                     `{spec}` and `{other}`",
                    query.package_name, query.package_version
                ));
            }
            apply(&mut settings, partial);
        }
        if query.for_host {
            settings.panic = Panic::Unwind;
        }
        if !query.is_local {
            settings.incremental = false;
        }
        Ok(settings)
    }
}

/// Puts the settings `partial` gives over `settings`.
fn apply(settings: &mut ProfileSettings, partial: &Partial) {
    if let Some(value) = &partial.opt_level {
        settings.opt_level.clone_from(value);
    }
    if let Some(value) = partial.debug {
        settings.debug = value;
        settings.debug_deferred = false;
    }
    if let Some(value) = &partial.split_debuginfo {
        settings.split_debuginfo = Some(value.clone());
    }
    if let Some(value) = partial.strip {
        settings.strip = value;
        settings.strip_deferred = false;
    }
    if let Some(value) = partial.debug_assertions {
        settings.debug_assertions = value;
    }
    if let Some(value) = partial.overflow_checks {
        settings.overflow_checks = value;
    }
    if let Some(value) = partial.lto {
        settings.lto = value;
    }
    if let Some(value) = partial.panic {
        settings.panic = value;
    }
    if let Some(value) = partial.incremental {
        settings.incremental = value;
    }
    if let Some(value) = partial.codegen_units {
        settings.codegen_units = Some(value);
    }
    if let Some(value) = partial.rpath {
        settings.rpath = value;
    }
}

/// Whether the package spec of a profile override (`name`, `name@1.2`,
/// `name:1.2.3`) designates a package. `*` is handled by the caller.
fn spec_matches(spec: &str, name: &str, version: &str) -> bool {
    let (spec_name, spec_version) = match spec.split_once(['@', ':']) {
        Some((spec_name, spec_version)) => (spec_name, Some(spec_version)),
        None => (spec, None),
    };
    if spec_name != name {
        return false;
    }
    let Some(spec_version) = spec_version else {
        return true;
    };
    // A partial version matches the versions it is a prefix of, component
    // by component; a full one must be equal.
    let wanted: Vec<&str> = spec_version.split('.').collect();
    if wanted.len() >= 3 {
        return spec_version == version;
    }
    let core = version.split(['-', '+']).next().unwrap_or(version);
    let have: Vec<&str> = core.split('.').collect();
    have.len() >= wanted.len() && have[..wanted.len()] == wanted[..]
}

fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("profile name cannot be empty".into());
    }
    if let Some(bad) = name
        .chars()
        .find(|c| !(c.is_alphanumeric() || *c == '-' || *c == '_'))
    {
        return Err(format!(
            "invalid character `{bad}` in profile name `{name}`\nAllowed characters are letters, \
             numbers, underscore, and hyphen."
        ));
    }
    let reserved = matches!(
        name,
        "build"
            | "check"
            | "clean"
            | "config"
            | "fetch"
            | "fix"
            | "install"
            | "metadata"
            | "package"
            | "publish"
            | "report"
            | "root"
            | "run"
            | "rust"
            | "rustc"
            | "rustdoc"
            | "target"
            | "tmp"
            | "uninstall"
    ) || name.starts_with("cargo");
    if reserved {
        return Err(format!(
            "profile name `{name}` is reserved\nPlease choose a different name."
        ));
    }
    Ok(())
}

fn raw_profile(name: &str, tbl: &Tbl<'_>, diag: &mut Diag) -> Result<RawProfile, Error> {
    let mut profile = RawProfile {
        inherits: tbl.string("inherits")?,
        settings: partial(tbl, diag)?,
        ..RawProfile::default()
    };
    if profile.inherits.is_some() && matches!(name, "dev" | "release") {
        return Err(tbl.err(
            "inherits",
            format!("`inherits` must not be specified in root profile `{name}`"),
        ));
    }
    if matches!(name, "test" | "bench") && profile.settings.panic.is_some() {
        diag.warn(
            Stage::Profiles,
            format!("`panic` setting is ignored for `{name}` profile"),
        );
    }
    if let Some(packages) = tbl.table("package")? {
        for (spec, value) in packages.entries() {
            let Value::Table(table) = value else {
                return Err(packages.err(spec, expected("a table", value)));
            };
            if spec.contains('/') {
                diag.unsupported(packages.key(spec), "package ID specifications with a URL");
            }
            let spec_tbl = packages.sub(spec, table);
            profile.package.insert(
                spec.to_string(),
                override_partial(&spec_tbl, "package", diag)?,
            );
            spec_tbl.finish(Stage::Keys, diag);
        }
    }
    if let Some(build) = tbl.table("build-override")? {
        profile.build_override = Some(override_partial(&build, "build-override", diag)?);
        build.finish(Stage::Keys, diag);
    }
    Ok(profile)
}

/// The settings of a `package` or `build-override` table, which may not set
/// what only makes sense for a whole build.
fn override_partial(tbl: &Tbl<'_>, what: &str, diag: &mut Diag) -> Result<Partial, Error> {
    for key in ["package", "build-override"] {
        if tbl.contains(key) {
            return Err(tbl.err(
                key,
                format!("{key} may not be specified in a `{what}` profile"),
            ));
        }
    }
    for key in ["panic", "lto", "rpath"] {
        if tbl.contains(key) {
            return Err(tbl.err(
                key,
                format!("`{key}` may not be specified in a `{what}` profile"),
            ));
        }
    }
    partial(tbl, diag)
}

/// The settings a profile table gives.
fn partial(tbl: &Tbl<'_>, diag: &mut Diag) -> Result<Partial, Error> {
    let mut out = Partial::default();
    if let Some(value) = tbl.get("opt-level") {
        out.opt_level = Some(match value {
            Value::Integer(level @ 0..=3) => level.to_string(),
            Value::String(level) if level == "s" || level == "z" => level.clone(),
            other => {
                return Err(tbl.err(
                    "opt-level",
                    format!("must be `0`, `1`, `2`, `3`, `s` or `z`, but found {other}"),
                ));
            }
        });
    }
    if let Some(value) = tbl.get("debug") {
        out.debug = Some(match value {
            Value::Boolean(false) | Value::Integer(0) => DebugInfo::None,
            Value::Integer(1) => DebugInfo::Limited,
            Value::Boolean(true) | Value::Integer(2) => DebugInfo::Full,
            Value::String(text) => match text.as_str() {
                "none" => DebugInfo::None,
                "limited" => DebugInfo::Limited,
                "full" => DebugInfo::Full,
                "line-directives-only" => DebugInfo::LineDirectivesOnly,
                "line-tables-only" => DebugInfo::LineTablesOnly,
                other => {
                    return Err(tbl.err(
                        "debug",
                        format!(
                            "invalid value `{other}`, expected a boolean, 0, 1, 2, \"none\", \
                             \"limited\", \"full\", \"line-tables-only\", or \
                             \"line-directives-only\""
                        ),
                    ));
                }
            },
            other => {
                return Err(tbl.err(
                    "debug",
                    format!(
                        "invalid value {other}, expected a boolean, 0, 1, 2, \"none\", \
                         \"limited\", \"full\", \"line-tables-only\", or \
                         \"line-directives-only\""
                    ),
                ));
            }
        });
    }
    out.split_debuginfo = tbl.string("split-debuginfo")?;
    if let Some(value) = tbl.get("strip") {
        out.strip = Some(match value {
            Value::Boolean(false) => Strip::None,
            Value::Boolean(true) => Strip::Symbols,
            Value::String(text) => match text.as_str() {
                "none" => Strip::None,
                "debuginfo" => Strip::Debuginfo,
                "symbols" => Strip::Symbols,
                other => {
                    return Err(tbl.err(
                        "strip",
                        format!(
                            "invalid value `{other}`, expected a boolean, \"none\", \
                             \"debuginfo\" or \"symbols\""
                        ),
                    ));
                }
            },
            other => return Err(tbl.err("strip", expected("a boolean or a string", other))),
        });
    }
    out.debug_assertions = tbl.bool("debug-assertions")?;
    out.overflow_checks = tbl.bool("overflow-checks")?;
    if let Some(value) = tbl.get("lto") {
        out.lto = Some(match value {
            Value::Boolean(false) => Lto::ThinLocal,
            Value::Boolean(true) => Lto::Fat,
            Value::String(text) => match text.as_str() {
                "off" | "n" | "no" | "none" => Lto::Off,
                "thin" => Lto::Thin,
                "fat" => Lto::Fat,
                other => {
                    return Err(tbl.err(
                        "lto",
                        format!(
                            "`lto` setting of string `\"{other}\"` is not a valid setting, must \
                             be a boolean (`true`/`false`) or a string \
                             (`\"thin\"`/`\"fat\"`/`\"off\"`) or omitted."
                        ),
                    ));
                }
            },
            other => return Err(tbl.err("lto", expected("a boolean or a string", other))),
        });
    }
    if let Some(text) = tbl.str("panic")? {
        out.panic = Some(match text {
            "unwind" => Panic::Unwind,
            "abort" => Panic::Abort,
            other => {
                return Err(tbl.err(
                    "panic",
                    format!("`panic` setting of `{other}` is not a valid setting, must be `unwind` or `abort`"),
                ));
            }
        });
    }
    out.incremental = tbl.bool("incremental")?;
    if let Some(units) = tbl.int("codegen-units")? {
        out.codegen_units = Some(
            u32::try_from(units)
                .ok()
                .filter(|units| *units > 0)
                .ok_or_else(|| tbl.err("codegen-units", "must be a positive integer"))?,
        );
    }
    out.rpath = tbl.bool("rpath")?;
    // An unstable feature (`profile-rustflags`) that stable cargo refuses.
    if tbl.contains("rustflags") {
        tbl.ignore("rustflags");
        diag.unsupported(tbl.key("rustflags"), "profile `rustflags`");
    }
    // Two more, which stable cargo reads and leaves without effect: the
    // first in silence, the second with a warning.
    if tbl.contains("trim-paths") {
        tbl.ignore("trim-paths");
    }
    if tbl.contains("hint-mostly-unused") {
        tbl.ignore("hint-mostly-unused");
        diag.warn(
            Stage::Profiles,
            "ignoring `hint-mostly-unused` profile option",
        );
    }
    Ok(out)
}
