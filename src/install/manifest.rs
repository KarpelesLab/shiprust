//! Rust channel manifests (`channel-rust-<channel>.toml`, manifest version 2)
//! and the choice of what to install from one.

use toml::{Table, Value};

/// The components every toolchain needs; a manifest that lacks one of them
/// for the host cannot be installed.
const REQUIRED: &[&str] = &["rustc", "cargo", "rust-std"];

/// The components a toolchain cannot do without, whatever the user chose
/// (`[ship] toolchain-components`): a compiler and its standard library.
/// cargo is not one of them: `ship` never runs it.
pub const ESSENTIAL: &[&str] = &["rustc", "rust-std"];

/// How much of a toolchain to install: `[ship] toolchain-profile`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Profile {
    /// rustc, cargo and the standard library.
    Minimal,
    /// The manifest's `default` profile without `rust-docs`: `minimal` plus
    /// clippy and rustfmt.
    #[default]
    Default,
}

impl Profile {
    pub fn parse(text: &str) -> Result<Profile, String> {
        match text {
            "minimal" => Ok(Profile::Minimal),
            "default" => Ok(Profile::Default),
            other => Err(format!(
                "unknown [ship] toolchain-profile '{other}' (expected 'minimal' or 'default')"
            )),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Profile::Minimal => "minimal",
            Profile::Default => "default",
        }
    }

    /// The components of the profile when the manifest has no `[profiles]`.
    fn fallback(self) -> &'static [&'static str] {
        match self {
            Profile::Minimal => &["rustc", "cargo", "rust-std", "rust-mingw"],
            Profile::Default => &[
                "rustc",
                "cargo",
                "rust-std",
                "rust-mingw",
                "rustfmt",
                "clippy",
            ],
        }
    }
}

/// The compression of a tarball.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Xz,
    Gz,
}

/// One tarball to download: a component for a target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    /// The package name in the manifest, after renames (`clippy-preview`).
    pub pkg: String,
    /// The target triple, or `*` for a package that has only one build.
    pub target: String,
    pub url: String,
    /// The SHA-256 of the tarball, in lowercase hexadecimal.
    pub hash: String,
    pub format: Format,
}

impl Package {
    /// The name rustup records the component under: `<pkg>-<target>`.
    pub fn component_name(&self) -> String {
        if self.target == "*" {
            self.pkg.clone()
        } else {
            format!("{}-{}", self.pkg, self.target)
        }
    }

    /// The name to show: without `-preview`, and with the target when it is
    /// not the host's.
    pub fn display_name(&self, host: &str) -> String {
        let name = self.pkg.strip_suffix("-preview").unwrap_or(&self.pkg);
        if self.target == "*" || self.target == host {
            name.to_string()
        } else {
            format!("{name} ({})", self.target)
        }
    }
}

/// A parsed channel manifest.
#[derive(Debug, Clone)]
pub struct Manifest {
    root: Table,
}

impl Manifest {
    pub fn parse(text: &str) -> Result<Manifest, String> {
        let root: Table = text
            .parse()
            .map_err(|e| format!("cannot parse channel manifest: {e}"))?;
        match root.get("manifest-version").and_then(Value::as_str) {
            Some("2") => Ok(Manifest { root }),
            Some(other) => Err(format!("unsupported channel manifest version {other}")),
            None => Err("channel manifest has no manifest-version".into()),
        }
    }

    /// The release the manifest describes, such as `1.95.0`; the full version
    /// string for a nightly or beta (`1.97.0-nightly (abc 2026-01-01)`).
    pub fn version(&self) -> Option<&str> {
        let full = self.pkg("rust").or_else(|| self.pkg("rustc"))?;
        let full = full.get("version")?.as_str()?;
        let short = full.split(' ').next().unwrap_or(full);
        Some(if short.contains('-') { full } else { short })
    }

    /// What the compiler of the release says it is, after `rustc `:
    /// `1.95.0 (59807616e 2026-04-14)`.
    pub fn rustc_version(&self) -> Option<&str> {
        self.pkg("rustc")
            .or_else(|| self.pkg("rust"))?
            .get("version")?
            .as_str()
    }

    fn pkg(&self, name: &str) -> Option<&Table> {
        self.root.get("pkg")?.as_table()?.get(name)?.as_table()
    }

    /// The manifest's name for a package: `clippy` is `clippy-preview`.
    fn canonical<'a>(&'a self, name: &'a str) -> &'a str {
        if self.pkg(name).is_some() {
            return name;
        }
        self.root
            .get("renames")
            .and_then(|r| r.get(name))
            .and_then(|r| r.get("to"))
            .and_then(Value::as_str)
            .unwrap_or(name)
    }

    /// The tarball of the component `name` for `target`, if the manifest has
    /// one that is available. Packages with a single build for every target
    /// (`rust-src`) are found whatever the target.
    pub fn package(&self, name: &str, target: &str) -> Result<Option<Package>, String> {
        let pkg = self.canonical(name);
        let Some(targets) = self
            .pkg(pkg)
            .and_then(|p| p.get("target"))
            .and_then(Value::as_table)
        else {
            return Ok(None);
        };
        let (target, entry) = match targets.get(target).and_then(Value::as_table) {
            Some(entry) => (target, entry),
            None => match targets.get("*").and_then(Value::as_table) {
                Some(entry) => ("*", entry),
                None => return Ok(None),
            },
        };
        if entry.get("available").and_then(Value::as_bool) != Some(true) {
            return Ok(None);
        }
        let field = |key: &str| {
            entry
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        };
        let (url, hash, format) = match (field("xz_url"), field("xz_hash")) {
            (Some(url), Some(hash)) => (url, hash, Format::Xz),
            _ => match (field("url"), field("hash")) {
                (Some(url), Some(hash)) => (url, hash, Format::Gz),
                _ => {
                    return Err(format!(
                        "channel manifest: no download for {pkg} ({target})"
                    ));
                }
            },
        };
        let hash = hash.to_ascii_lowercase();
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("channel manifest: bad hash for {pkg} ({target})"));
        }
        Ok(Some(Package {
            pkg: pkg.to_string(),
            target: target.to_string(),
            url: url.to_string(),
            hash,
            format,
        }))
    }

    /// The component names of a profile, as the manifest lists them.
    fn profile(&self, profile: Profile) -> Vec<String> {
        let listed = self
            .root
            .get("profiles")
            .and_then(|p| p.get(profile.name()))
            .and_then(Value::as_array);
        match listed {
            Some(names) => names
                .iter()
                .filter_map(|n| n.as_str().map(str::to_string))
                .collect(),
            None => profile.fallback().iter().map(|n| n.to_string()).collect(),
        }
    }

    /// What to download for `host`: the profile's components (those the
    /// manifest has for the host; never `rust-docs`), then `components` for
    /// the host and `rust-std` for each of `targets`, which must all exist.
    /// With `only`, those components (which must exist too, and include
    /// [`ESSENTIAL`]) take the place of the profile's.
    pub fn select(
        &self,
        profile: Profile,
        only: Option<&[String]>,
        host: &str,
        components: &[String],
        targets: &[String],
    ) -> Result<Vec<Package>, String> {
        let mut packages: Vec<Package> = Vec::new();
        let mut add = |package: Package| {
            if !packages
                .iter()
                .any(|p| p.pkg == package.pkg && p.target == package.target)
            {
                packages.push(package);
            }
        };
        let base = match only {
            Some(_) => Vec::new(),
            None => self.profile(profile),
        };
        let required = if only.is_some() { ESSENTIAL } else { REQUIRED };
        for name in base {
            // The documentation is some 20000 files that a build never
            // reads; ask for `rust-docs` as a component to have it.
            if name == "rust-docs" {
                continue;
            }
            match self.package(&name, host)? {
                Some(package) => add(package),
                None if REQUIRED.contains(&name.as_str()) => {
                    return Err(format!("this toolchain has no {name} for {host}"));
                }
                // Not every host has every component (`rust-mingw`).
                None => {}
            }
        }
        for name in only.unwrap_or_default().iter().chain(components) {
            match self.package(name, host)? {
                Some(package) => add(package),
                None => {
                    return Err(format!(
                        "this toolchain has no component '{name}' for {host}"
                    ));
                }
            }
        }
        for target in targets {
            match self.package("rust-std", target)? {
                Some(package) => add(package),
                None => return Err(format!("this toolchain has no rust-std for {target}")),
            }
        }
        for name in required {
            let pkg = self.canonical(name);
            if !packages.iter().any(|p| p.pkg == pkg) {
                return Err(match only {
                    Some(_) => format!(
                        "[ship] toolchain-components must include `{name}`: a toolchain cannot do without it"
                    ),
                    None => format!("this toolchain has no {name} for {host}"),
                });
            }
        }
        Ok(packages)
    }

    /// What can be installed for a toolchain of `host`, as `(package,
    /// target)` in the manifest's order: the components and extensions the
    /// manifest lists for the `rust` package of that host; when it lists
    /// none (an old or a reduced manifest), every package it has for the
    /// host, for every target (`*`), and every `rust-std`.
    pub fn offered(&self, host: &str) -> Vec<(String, String)> {
        let mut found: Vec<(String, String)> = Vec::new();
        let add = |found: &mut Vec<(String, String)>, pkg: &str, target: &str| {
            let pair = (pkg.to_string(), target.to_string());
            if !found.contains(&pair) {
                found.push(pair);
            }
        };
        let rust = self
            .pkg("rust")
            .and_then(|p| p.get("target")?.get(host)?.as_table());
        for key in ["components", "extensions"] {
            let listed = rust.and_then(|r| r.get(key)?.as_array());
            for entry in listed.into_iter().flatten() {
                if let (Some(pkg), Some(target)) = (
                    entry.get("pkg").and_then(Value::as_str),
                    entry.get("target").and_then(Value::as_str),
                ) {
                    add(&mut found, pkg, target);
                }
            }
        }
        if found.is_empty() {
            let pkgs = self.root.get("pkg").and_then(Value::as_table);
            for (pkg, entry) in pkgs.into_iter().flatten() {
                let targets = entry.get("target").and_then(Value::as_table);
                for (target, _) in targets.into_iter().flatten() {
                    if pkg != "rust" && (target == host || target == "*" || pkg == "rust-std") {
                        add(&mut found, pkg, target);
                    }
                }
            }
        }
        found
            .into_iter()
            .filter(|(pkg, target)| matches!(self.package(pkg, target), Ok(Some(_))))
            .collect()
    }
}
