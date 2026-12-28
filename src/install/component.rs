//! The components of an installed toolchain: listing, adding and removing
//! them, and removing a toolchain.
//!
//! A toolchain installed by rustup or by `ship` records what it holds the
//! way rust-installer and rustup do, in `lib/rustlib`:
//!
//! ```text
//! components                       one component per line: rustc-<host>, rust-src
//! manifest-<component>             its files: `file:<path>` and `dir:<path>` lines
//! multirust-channel-manifest.toml  the channel manifest it was installed from
//! multirust-config.toml            rustup's list: [[components]] pkg, target
//! ```
//!
//! [`Managed::open`] reads them; a toolchain without the channel manifest (a
//! custom toolchain, one linked with `rustup toolchain link`, a
//! distribution's compiler) is not one `ship` can change, and says so.
//! [`add`] downloads a component named by that manifest, checks it against
//! the manifest's hash and moves its files in, as [`super::install_with`]
//! does for a new toolchain; [`remove`] deletes the files its record lists.
//! Both keep the four files in step, so that rustup sees the toolchain as
//! it is.
//!
//! Adding is not one step, as installing a toolchain is: a component whose
//! installation was interrupted has some of its files in the toolchain and
//! is not recorded. Adding it again replaces them.
//!
//! Everything happens with the lock of the toolchain held (the one an
//! installation takes), through an open handle on the toolchain's
//! directory, beneath it and through no symbolic link.

use super::manifest::{ESSENTIAL, Manifest, Package};
use super::unpack::{self, Made};
use super::{Options, Scratch, Ui, install_package, lock_toolchain, unique, write_text};
use std::fs;
use std::path::{Path, PathBuf};
use toctou::Dir;
use toctou::oscall::ErrorKind;

const COMPONENTS: &str = "lib/rustlib/components";
const CHANNEL_MANIFEST: &str = "lib/rustlib/multirust-channel-manifest.toml";
const CONFIG: &str = "lib/rustlib/multirust-config.toml";

/// An installed toolchain whose components `ship` can change.
#[derive(Debug, Clone)]
pub struct Managed {
    /// The name of its directory under `toolchains`.
    pub name: String,
    /// Its directory.
    pub dir: PathBuf,
    /// The rustup home it is in.
    pub home: PathBuf,
    /// The triple it runs on.
    pub host: String,
    /// The channel manifest it was installed from.
    pub manifest: Manifest,
}

/// The lines of a text file under `dir`, trimmed, without the empty ones;
/// none when the file is not there.
fn lines(dir: &Dir, path: &str) -> Vec<String> {
    let text = unpack::read_file(dir, path).unwrap_or_default();
    let lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    lines.map(str::to_string).collect()
}

impl Managed {
    /// The toolchain `name` of `rustup_home`, if it is one `ship` can
    /// change; why not otherwise.
    pub fn open(rustup_home: &Path, name: &str) -> Result<Managed, String> {
        let dir = rustup_home.join("toolchains").join(name);
        let cannot = |why: &str| {
            format!(
                "ship cannot change the components of toolchain '{name}': {why} ({})",
                dir.display()
            )
        };
        if name.is_empty() || name.contains(['/', '\\']) || name.starts_with('.') {
            return Err(format!("'{name}' is not the name of a toolchain"));
        }
        match fs::symlink_metadata(&dir) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(cannot("it is a link to a toolchain kept elsewhere")),
            Err(_) => return Err(format!("toolchain '{name}' is not installed")),
        }
        let handle = unpack::open_dir(&dir)?;
        let text = unpack::read_file(&handle, CHANNEL_MANIFEST).map_err(|_| {
            cannot("it was not installed from a channel of Rust's distribution server")
        })?;
        let manifest = Manifest::parse(&text).map_err(|e| cannot(&e))?;
        // The compiler's component says what the toolchain runs on.
        let host = lines(&handle, COMPONENTS)
            .iter()
            .find_map(|line| line.strip_prefix("rustc-").map(str::to_string))
            .ok_or_else(|| cannot("it does not record a rustc component"))?;
        Ok(Managed {
            name: name.to_string(),
            dir,
            home: rustup_home.to_path_buf(),
            host,
            manifest,
        })
    }

    /// The components installed, as recorded: `rustc-<host>`, `rust-src`.
    pub fn installed(&self) -> Vec<String> {
        match unpack::open_dir(&self.dir) {
            Ok(dir) => lines(&dir, COMPONENTS),
            Err(_) => Vec::new(),
        }
    }

    /// The package of the component `name` (`clippy`, `rust-src`,
    /// `rust-std`) for `target`, the toolchain's host when `None`.
    pub fn package(&self, name: &str, target: Option<&str>) -> Result<Package, String> {
        let target = target.unwrap_or(&self.host);
        if let Some(package) = self.manifest.package(name, target)? {
            return Ok(package);
        }
        // rustup also takes the name and the target in one word:
        // `rust-std-wasm32-unknown-unknown`.
        for (pkg, triple) in self.manifest.offered(&self.host) {
            let short = pkg.strip_suffix("-preview").unwrap_or(&pkg);
            if (name == format!("{pkg}-{triple}") || name == format!("{short}-{triple}"))
                && let Some(package) = self.manifest.package(&pkg, &triple)?
            {
                return Ok(package);
            }
        }
        Err(format!(
            "toolchain '{}' has no component '{name}' for target '{target}'",
            self.name
        ))
    }

    /// Everything that can be installed in this toolchain, with whether it
    /// is: the rows of `ship component list`.
    pub fn offered(&self) -> Vec<(Package, bool)> {
        let installed = self.installed();
        let mut rows = Vec::new();
        for (pkg, target) in self.manifest.offered(&self.host) {
            if let Ok(Some(package)) = self.manifest.package(&pkg, &target) {
                let has = installed.contains(&package.component_name());
                rows.push((package, has));
            }
        }
        rows
    }
}

/// The name of a component as rustup shows it: without `-preview`, with
/// the target unless it has none.
pub fn shown(package: &Package) -> String {
    let name = package.pkg.strip_suffix("-preview").unwrap_or(&package.pkg);
    if package.target == "*" {
        name.to_string()
    } else {
        format!("{name}-{}", package.target)
    }
}

/// The `[[components]]` of rustup's configuration of a toolchain.
fn read_config(dir: &Dir) -> Option<Vec<(String, String)>> {
    let table: toml::Table = unpack::read_file(dir, CONFIG).ok()?.parse().ok()?;
    let mut pairs = Vec::new();
    for entry in table.get("components")?.as_array()? {
        let pkg = entry.get("pkg")?.as_str()?;
        let target = entry.get("target")?.as_str()?;
        pairs.push((pkg.to_string(), target.to_string()));
    }
    Some(pairs)
}

/// Writes the two lists of what the toolchain holds.
fn record(
    dir: &Dir,
    components: &[String],
    config: Option<&[(String, String)]>,
    made: &mut Made,
) -> Result<(), String> {
    let mut text = components.join("\n");
    text.push('\n');
    write_text(dir, COMPONENTS, &text, made)?;
    // A toolchain whose rustup configuration could not be read keeps it.
    if let Some(pairs) = config {
        let mut text = String::from("config_version = \"1\"\n");
        for (pkg, target) in pairs {
            text.push_str(&format!(
                "\n[[components]]\npkg = \"{pkg}\"\ntarget = \"{target}\"\n"
            ));
        }
        write_text(dir, CONFIG, &text, made)?;
    }
    Ok(())
}

/// Installs `packages` into the toolchain, each unless it is there already,
/// and returns those it installed. With `announce`, says what it installs
/// (unless [`Options::quiet`]).
pub fn add(
    options: &Options,
    toolchain: &Managed,
    packages: &[Package],
    announce: bool,
) -> Result<Vec<Package>, String> {
    let tmp_path = toolchain.home.join("tmp");
    fs::create_dir_all(&tmp_path)
        .map_err(|e| format!("cannot create {}: {e}", tmp_path.display()))?;
    let lock = lock_toolchain(&tmp_path, &toolchain.name, options.quiet)?;
    let dir = unpack::open_dir(&toolchain.dir)?;
    let mut components = lines(&dir, COMPONENTS);
    let mut config = read_config(&dir);
    let mut todo: Vec<&Package> = Vec::new();
    for package in packages {
        if !components.contains(&package.component_name()) && !todo.contains(&package) {
            todo.push(package);
        }
    }
    if todo.is_empty() {
        return Ok(Vec::new());
    }

    let stem = format!("ship-install-{}.", toolchain.name);
    let work = Scratch(tmp_path.join(format!("{stem}{}", unique())));
    fs::create_dir(&work.0).map_err(|e| format!("cannot create {}: {e}", work.0.display()))?;
    let work_dir = unpack::open_dir(&work.0)?;
    let mut made = Made::default();
    let mut ui = Ui::new(options.quiet);
    let mut added = Vec::new();
    for package in todo {
        let label = package.display_name(&toolchain.host);
        if announce && !options.quiet {
            eprintln!("ship: installing {label} into toolchain {}", toolchain.name);
        }
        let lines = install_package(
            options, package, &label, &work, &work_dir, &dir, &mut made, &mut ui,
        )
        .map_err(|e| {
            ui.clear();
            format!(
                "cannot install {label} into toolchain {}: {e}",
                toolchain.name
            )
        })?;
        ui.clear();
        let name = package.component_name();
        let list = format!("lib/rustlib/manifest-{name}");
        write_text(&dir, &list, &(lines.join("\n") + "\n"), &mut made)?;
        components.push(name);
        if let Some(pairs) = &mut config {
            pairs.push((package.pkg.clone(), package.target.clone()));
        }
        record(&dir, &components, config.as_deref(), &mut made)?;
        added.push(package.clone());
    }
    drop(lock);
    Ok(added)
}

/// Removes `packages` from the toolchain, and returns those it removed;
/// one that is not installed is an error, and so is one a toolchain cannot
/// do without.
pub fn remove(
    quiet: bool,
    toolchain: &Managed,
    packages: &[Package],
) -> Result<Vec<Package>, String> {
    let tmp_path = toolchain.home.join("tmp");
    fs::create_dir_all(&tmp_path)
        .map_err(|e| format!("cannot create {}: {e}", tmp_path.display()))?;
    let lock = lock_toolchain(&tmp_path, &toolchain.name, quiet)?;
    let dir = unpack::open_dir(&toolchain.dir)?;
    let mut components = lines(&dir, COMPONENTS);
    let mut config = read_config(&dir);
    let mut made = Made::default();
    let mut removed = Vec::new();
    for package in packages {
        let name = package.component_name();
        let target = if package.target == "*" {
            &toolchain.host
        } else {
            &package.target
        };
        let short = package.pkg.strip_suffix("-preview").unwrap_or(&package.pkg);
        if !components.contains(&name) {
            return Err(format!(
                "toolchain '{}' does not have component '{short}' for target '{target}'",
                toolchain.name
            ));
        }
        if ESSENTIAL.contains(&package.pkg.as_str()) && package.target == toolchain.host {
            return Err(format!(
                "component '{short}' for target '{target}' is required for toolchain '{}' and \
                 cannot be removed",
                toolchain.name
            ));
        }
        let list = format!("lib/rustlib/manifest-{name}");
        let entries = lines(&dir, &list);
        // What the other components have: a directory of this one that
        // holds some of it stays.
        let mut others: Vec<String> = Vec::new();
        for other in components.iter().filter(|other| **other != name) {
            for line in lines(&dir, &format!("lib/rustlib/manifest-{other}")) {
                if let Some((_, path)) = line.split_once(':') {
                    others.push(path.to_string());
                }
            }
        }
        for entry in &entries {
            let Some((kind, path)) = entry.split_once(':') else {
                continue;
            };
            let path = unpack::clean_path(path)?;
            if kind == "dir" {
                let inside = format!("{path}/");
                if let Some(other) = others
                    .iter()
                    .find(|o| o.starts_with(&inside) || **o == path)
                {
                    return Err(format!(
                        "cannot remove component '{short}' from toolchain '{}': its directory \
                         {path} also holds {other} of another component",
                        toolchain.name
                    ));
                }
            }
            unpack::remove_tree(&dir, &path)?;
            // The directories left empty go too, as rustup removes them.
            let mut parent = path.as_str();
            while let Some((up, _)) = parent.rsplit_once('/') {
                if up == "lib/rustlib" || dir.remove_dir(up).is_err() {
                    break;
                }
                parent = up;
            }
        }
        match dir.remove_file(list.as_str()) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot remove {list}: {e}")),
        }
        components.retain(|c| *c != name);
        if let Some(pairs) = &mut config {
            pairs.retain(|(pkg, target)| !(*pkg == package.pkg && *target == package.target));
        }
        record(&dir, &components, config.as_deref(), &mut made)?;
        removed.push(package.clone());
    }
    drop(lock);
    Ok(removed)
}

/// Removes the toolchain `name` from `rustup_home`: a directory with
/// everything in it, or the link of a toolchain kept elsewhere (the link
/// alone). Says whether there was one.
///
/// The directory is first renamed out of `toolchains`, in one step, so that
/// no half-removed toolchain is ever found under its name.
pub fn uninstall(rustup_home: &Path, name: &str, quiet: bool) -> Result<bool, String> {
    if name.is_empty() || name.contains(['/', '\\']) || name.starts_with('.') {
        return Err(format!("'{name}' is not the name of a toolchain"));
    }
    let toolchains_path = rustup_home.join("toolchains");
    let tmp_path = rustup_home.join("tmp");
    if fs::symlink_metadata(toolchains_path.join(name)).is_err() {
        return Ok(false);
    }
    fs::create_dir_all(&tmp_path)
        .map_err(|e| format!("cannot create {}: {e}", tmp_path.display()))?;
    let lock = lock_toolchain(&tmp_path, name, quiet)?;
    let toolchains = unpack::open_dir(&toolchains_path)?;
    let fail = |e: toctou::Error| format!("cannot remove toolchain '{name}': {e}");
    let meta = match toolchains.symlink_metadata(name) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(fail(e)),
    };
    if meta.is_dir() {
        let tmp = unpack::open_dir(&tmp_path)?;
        let gone = format!("ship-install-{name}.{}-removed", unique());
        toolchains.rename(name, &tmp, gone.as_str()).map_err(fail)?;
        unpack::remove_tree(&tmp, &gone)?;
    } else {
        unpack::remove_tree(&toolchains, name)?;
    }
    let _ = fs::remove_file(rustup_home.join("update-hashes").join(name));
    drop(lock);
    Ok(true)
}
