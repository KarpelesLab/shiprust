//! Installs a missing Rust toolchain, without rustup.
//!
//! rustup installs a toolchain by downloading tarballs from Rust's
//! distribution server and laying them out under
//! `$RUSTUP_HOME/toolchains/<name>`. [`install_with`] does the same, with the same
//! names (`1.95-<host>`, `stable-<host>`, `nightly-2026-01-01-<host>`), layout
//! and bookkeeping files, so that a toolchain installed here is one rustup
//! knows too, and the other way round.
//!
//! How it goes:
//!
//! 1. The channel manifest `dist/channel-rust-<channel>.toml` (under
//!    `dist/<date>/` for a dated toolchain) is downloaded and checked against
//!    its `.sha256` file. Like rustup, `ship` does not check the manifest's
//!    GPG signature: the manifest is trusted because it came over HTTPS from
//!    the distribution server.
//! 2. The components to install are taken from the manifest's `[profiles]`
//!    (see `toolchain-profile` below).
//! 3. Each component's tarball is downloaded to a temporary file, and its
//!    SHA-256 compared with the manifest's before anything reads it. It is
//!    then unpacked ([`tar`], [`unpack`]) and its files moved, as its
//!    `manifest.in` lists them, into the new toolchain.
//! 4. All of this happens in `$RUSTUP_HOME/tmp/ship-install-<name>.*`; the
//!    finished toolchain is renamed to its final name in one step, so an
//!    interrupted installation leaves nothing under `toolchains`. A lock file
//!    makes a second `ship` asking for the same toolchain wait for the first
//!    and then use what it installed.
//!
//! Configuration (`[ship]` in cargo's `config.toml`, or `SHIP_*`):
//!
//! - `auto-install` (`true`): whether `ship` may install a toolchain that is
//!   missing. When `false`, asking for one is an error.
//! - `toolchain-profile` (`default`): `minimal` installs rustc and the
//!   standard library; `default` adds clippy and rustfmt. Two components of
//!   rustup's profiles are left out: the documentation (`rust-docs`) and
//!   `cargo`, which `ship` never runs. rustup still loads such a toolchain,
//!   but its `cargo` command does not work with it until the component is
//!   added (`ship component add cargo`, or `rustup component add cargo`).
//! - `toolchain-components` (unset): the components to install in the place
//!   of the profile's, as a list (`["rustc", "rust-std", "clippy"]`; in
//!   `SHIP_TOOLCHAIN_COMPONENTS`, separated by commas). It must name `rustc`
//!   and `rust-std`; naming `cargo` installs it with every toolchain.
//!
//! # Components
//!
//! What a toolchain lacks can be added to it later ([`component`]): a
//! component (`clippy`, `rustfmt`, `rust-src`, `rust-docs`, ...) or the
//! standard library of another target. `ship` does it when a command needs
//! one (`ship clippy`, `ship fmt`, `--target`), and on request
//! (`ship component add`, `ship target add`).
//!
//! The `RUSTUP_DIST_SERVER` environment variable names another distribution
//! server, as it does for rustup.

pub mod component;
pub mod download;
pub mod manifest;
pub mod tar;
pub mod unpack;

#[cfg(test)]
mod tests;

use crate::config::Config;
use manifest::{Format, Manifest, Package, Profile};
use std::fs::{self, File};
use std::io::{self, IsTerminal, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};
use toctou::Dir;
use toctou::oscall::ErrorKind;
use unpack::Made;

/// Rust's distribution server.
pub const DEFAULT_DIST_SERVER: &str = "https://static.rust-lang.org";

/// The most a channel manifest may weigh (they are under 1 MiB).
const MAX_MANIFEST: u64 = 64 << 20;
/// The most a component tarball may weigh (the largest are some 200 MiB).
const MAX_TARBALL: u64 = 4 << 30;

/// What to install and where from.
#[derive(Debug, Clone)]
pub struct Options {
    /// The distribution server, without a trailing `/`.
    pub dist_server: String,
    pub profile: Profile,
    /// `[ship] toolchain-components`: the components to install in the
    /// place of the profile's.
    pub only: Option<Vec<String>>,
    /// Components to install besides the profile's, for the host (as a
    /// `rust-toolchain.toml` lists them: `rust-src`, `llvm-tools`).
    pub components: Vec<String>,
    /// Targets to install the standard library for, besides the host.
    pub targets: Vec<String>,
    /// `[ship] auto-install`.
    pub auto_install: bool,
    /// Print nothing.
    pub quiet: bool,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            dist_server: DEFAULT_DIST_SERVER.to_string(),
            profile: Profile::Default,
            only: None,
            components: Vec::new(),
            targets: Vec::new(),
            auto_install: true,
            quiet: false,
        }
    }
}

impl Options {
    /// The options the configuration and the environment ask for.
    pub fn from_config(cfg: &Config) -> Result<Options, String> {
        let mut options = Options::default();
        if let Ok(server) = std::env::var("RUSTUP_DIST_SERVER")
            && !server.is_empty()
        {
            options.dist_server = server.trim_end_matches('/').to_string();
        }
        if let Some(profile) = cfg.ship_str("toolchain-profile") {
            options.profile = Profile::parse(&profile)?;
        }
        match cfg.ship("toolchain-components") {
            None => {}
            Some(toml::Value::Array(names)) => {
                let names = names.iter().map(|name| name.as_str().map(str::to_string));
                let names: Option<Vec<String>> = names.collect();
                options.only =
                    Some(names.ok_or("[ship] toolchain-components must be a list of names")?);
            }
            Some(toml::Value::String(names)) => {
                let names = names.split(',').map(str::trim).filter(|n| !n.is_empty());
                options.only = Some(names.map(str::to_string).collect());
            }
            Some(_) => return Err("[ship] toolchain-components must be a list of names".into()),
        }
        if cfg.ship("auto-install").is_some() {
            options.auto_install = cfg
                .ship_bool("auto-install")
                .ok_or("[ship] auto-install must be true or false")?;
        }
        Ok(options)
    }
}

/// A toolchain to install, as written after `+`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    /// `stable`, `beta`, `nightly` or a version (`1.95`, `1.95.0`,
    /// `1.95.0-beta.2`).
    pub channel: String,
    /// The date of a dated toolchain, `2026-01-01`.
    pub date: Option<String>,
    /// The host triple, when the spec names one.
    pub host: Option<String>,
}

impl Spec {
    pub fn parse(spec: &str) -> Result<Spec, String> {
        let bad = || {
            format!(
                "'{spec}' is not a toolchain ship can install (expected stable, beta, nightly or a version such as 1.95, optionally followed by a date and a host)"
            )
        };
        let mut parts: Vec<&str> = spec.split('-').collect();
        let mut channel = parts.remove(0).to_string();
        let is_version = {
            let numbers: Vec<&str> = channel.split('.').collect();
            (2..=3).contains(&numbers.len())
                && numbers
                    .iter()
                    .all(|n| !n.is_empty() && n.len() <= 6 && n.bytes().all(|b| b.is_ascii_digit()))
        };
        if !is_version && !matches!(channel.as_str(), "stable" | "beta" | "nightly") {
            return Err(bad());
        }
        // `1.95.0-beta` and `1.95.0-beta.2` are versions too.
        if is_version
            && let Some(pre) = parts.first()
            && let Some(number) = pre.strip_prefix("beta")
            && (number.is_empty()
                || number
                    .strip_prefix('.')
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())))
        {
            channel = format!("{channel}-{}", parts.remove(0));
        }
        let digits = |s: &str, len: usize| s.len() == len && s.bytes().all(|b| b.is_ascii_digit());
        let date = if parts.len() >= 3
            && digits(parts[0], 4)
            && digits(parts[1], 2)
            && digits(parts[2], 2)
        {
            Some(parts.drain(..3).collect::<Vec<_>>().join("-"))
        } else {
            None
        };
        let host = if parts.is_empty() {
            None
        } else {
            let host = parts.join("-");
            check_triple(&host).map_err(|_| bad())?;
            Some(host)
        };
        Ok(Spec {
            channel,
            date,
            host,
        })
    }

    /// The directory name of the toolchain under `toolchains`, as rustup
    /// names it.
    pub fn dir_name(&self, host: &str) -> String {
        match &self.date {
            Some(date) => format!("{}-{date}-{host}", self.channel),
            None => format!("{}-{host}", self.channel),
        }
    }

    /// The URL of the channel manifest.
    pub fn manifest_url(&self, dist_server: &str) -> String {
        match &self.date {
            Some(date) => format!(
                "{dist_server}/dist/{date}/channel-rust-{}.toml",
                self.channel
            ),
            None => format!("{dist_server}/dist/channel-rust-{}.toml", self.channel),
        }
    }

    /// The spec without its host.
    fn short(&self) -> String {
        match &self.date {
            Some(date) => format!("{}-{date}", self.channel),
            None => self.channel.clone(),
        }
    }
}

/// Checks that `triple` looks like a target triple, so that it can be part
/// of a file name and of a manifest lookup.
fn check_triple(triple: &str) -> Result<(), String> {
    let ok = !triple.is_empty()
        && triple.len() <= 100
        && triple.contains('-')
        && triple.starts_with(|c: char| c.is_ascii_alphanumeric())
        && triple
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if ok {
        Ok(())
    } else {
        Err(format!("'{triple}' is not a target triple"))
    }
}

/// Installs the toolchain `spec` names, with explicit options.
pub fn install_with(
    options: &Options,
    spec: &str,
    host: &str,
    rustup_home: &Path,
) -> Result<PathBuf, String> {
    let spec = Spec::parse(spec)?;
    let host = spec.host.as_deref().unwrap_or(host);
    check_triple(host)?;
    for target in &options.targets {
        check_triple(target)?;
    }
    let name = spec.dir_name(host);
    let toolchains_path = rustup_home.join("toolchains");
    let final_path = toolchains_path.join(&name);

    if exists(&final_path) {
        return usable(final_path);
    }
    if !options.auto_install {
        return Err(format!(
            "toolchain '{name}' is not installed, and ship is told not to install toolchains: \
             set [ship] auto-install = true (or SHIP_AUTO_INSTALL=true), or install it with rustup"
        ));
    }

    let tmp_path = rustup_home.join("tmp");
    for dir in [&toolchains_path, &tmp_path] {
        fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }

    let stem = format!("ship-install-{name}.");
    let lock = lock_toolchain(&tmp_path, &name, options.quiet)?;
    let toolchains = unpack::open_dir(&toolchains_path)?;
    // The other ship may have installed it while this one waited.
    match toolchains.symlink_metadata(name.as_str()) {
        Ok(_) => return usable(final_path),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(format!("cannot check {}: {e}", final_path.display())),
    }

    // What an interrupted installation of this toolchain left behind: with
    // the lock held, nobody is using it.
    if let Ok(entries) = fs::read_dir(&tmp_path) {
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            if file_name.to_string_lossy().starts_with(&stem)
                && entry.file_type().is_ok_and(|t| t.is_dir())
            {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }

    // The manifest, checked against its .sha256 file.
    let manifest_url = spec.manifest_url(&options.dist_server);
    let (manifest_bytes, manifest_hash) = download::fetch_bytes(&manifest_url, MAX_MANIFEST)
        .map_err(|e| match e {
            download::Error::NotFound => format!(
                "toolchain '{}' does not exist on {} ({manifest_url}: not found)",
                spec.short(),
                options.dist_server
            ),
            other => other.message(&manifest_url),
        })?;
    let hash_url = format!("{manifest_url}.sha256");
    let (expected, _) = download::fetch_bytes(&hash_url, 4096).map_err(|e| e.message(&hash_url))?;
    let expected = String::from_utf8_lossy(&expected);
    let expected = expected.split_whitespace().next().unwrap_or("");
    if !expected.eq_ignore_ascii_case(&manifest_hash) {
        return Err(format!(
            "{manifest_url} does not match its checksum (expected {expected}, got {manifest_hash})"
        ));
    }
    let manifest_text = String::from_utf8(manifest_bytes)
        .map_err(|_| format!("{manifest_url} is not valid UTF-8"))?;
    let manifest = Manifest::parse(&manifest_text)?;
    let packages = manifest
        .select(
            options.profile,
            options.only.as_deref(),
            host,
            &options.components,
            &options.targets,
        )
        .map_err(|e| format!("cannot install toolchain '{}': {e}", spec.short()))?;

    let mut ui = Ui::new(options.quiet);
    if !options.quiet {
        let names: Vec<String> = packages.iter().map(|p| p.display_name(host)).collect();
        eprintln!(
            "ship: installing toolchain {} for {host} ({})",
            manifest.version().unwrap_or(&spec.channel),
            names.join(", ")
        );
    }

    // Everything is built in a directory of its own next to `toolchains`
    // (same filesystem), removed whatever happens.
    let work = Scratch(tmp_path.join(format!("{stem}{}", unique())));
    fs::create_dir(&work.0).map_err(|e| format!("cannot create {}: {e}", work.0.display()))?;
    let work_dir = unpack::open_dir(&work.0)?;
    work_dir
        .create_dir("toolchain", 0o755)
        .map_err(|e| format!("cannot create the toolchain directory: {e}"))?;
    let toolchain = work_dir
        .open_dir("toolchain")
        .map_err(|e| format!("cannot open the toolchain directory: {e}"))?;

    let mut made = Made::default();
    let mut installed: Vec<&Package> = Vec::new();
    for package in &packages {
        let label = package.display_name(host);
        let lines = install_package(
            options, package, &label, &work, &work_dir, &toolchain, &mut made, &mut ui,
        )
        .map_err(|e| {
            ui.clear();
            format!("cannot install {label}: {e}")
        })?;
        // What rustup keeps for each component: the list of its files.
        let record = format!("lib/rustlib/manifest-{}", package.component_name());
        write_text(&toolchain, &record, &(lines.join("\n") + "\n"), &mut made)?;
        installed.push(package);
    }
    ui.clear();

    // rustup's bookkeeping: the components installed, the manifest they came
    // from, and what was asked for.
    let mut components = String::new();
    let mut config = String::from("config_version = \"1\"\n");
    for package in &installed {
        components.push_str(&package.component_name());
        components.push('\n');
        config.push_str(&format!(
            "\n[[components]]\npkg = \"{}\"\ntarget = \"{}\"\n",
            package.pkg, package.target
        ));
    }
    write_text(&toolchain, "lib/rustlib/components", &components, &mut made)?;
    write_text(
        &toolchain,
        "lib/rustlib/rust-installer-version",
        "3\n",
        &mut made,
    )?;
    write_text(
        &toolchain,
        "lib/rustlib/multirust-channel-manifest.toml",
        &manifest_text,
        &mut made,
    )?;
    write_text(
        &toolchain,
        "lib/rustlib/multirust-config.toml",
        &config,
        &mut made,
    )?;

    // Into place, in one step (Windows does not rename an open directory).
    drop(toolchain);
    work_dir
        .rename("toolchain", &toolchains, name.as_str())
        .map_err(|e| format!("cannot move the toolchain to {}: {e}", final_path.display()))?;

    // rustup compares this with the server's .sha256 to tell whether a
    // channel has moved on. Not having it only costs rustup a download.
    let hashes = rustup_home.join("update-hashes");
    if fs::create_dir_all(&hashes).is_ok() {
        let _ = fs::write(hashes.join(&name), &manifest_hash);
    }
    drop(lock);
    Ok(final_path)
}

/// Takes the lock of the toolchain `name`: one `ship` at a time installs it
/// or changes what it holds. The lock file (in `tmp_path`, which must
/// exist) stays: it cannot be removed without a race between two waiting
/// processes.
fn lock_toolchain(tmp_path: &Path, name: &str, quiet: bool) -> Result<File, String> {
    let lock_path = tmp_path.join(format!("ship-install-{name}.lock"));
    let lock = File::create(&lock_path)
        .map_err(|e| format!("cannot create {}: {e}", lock_path.display()))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => {
            if !quiet {
                eprintln!("ship: waiting for another ship that is working on toolchain {name}");
            }
            lock.lock()
                .map_err(|e| format!("cannot lock {}: {e}", lock_path.display()))?;
        }
        Err(fs::TryLockError::Error(e)) => {
            return Err(format!("cannot lock {}: {e}", lock_path.display()));
        }
    }
    Ok(lock)
}

/// A name for a scratch directory of this process, different each time.
fn unique() -> String {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    format!("{}-{nanos:09}", std::process::id())
}

/// Whether anything has this name, a dangling link included.
fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// What is under a toolchain's final name was put there whole (by rustup,
/// by `ship`, or linked by the user): it is used as it is, if it looks like
/// a toolchain at all.
fn usable(path: PathBuf) -> Result<PathBuf, String> {
    if path.join("bin").is_dir() || path.join("lib").is_dir() {
        Ok(path)
    } else {
        Err(format!(
            "{} exists but is not a toolchain; remove it to let ship install it",
            path.display()
        ))
    }
}

/// A directory removed when dropped.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Creates a small text file in the toolchain.
fn write_text(toolchain: &Dir, path: &str, text: &str, made: &mut Made) -> Result<(), String> {
    unpack::make_parents(toolchain, path, made)?;
    unpack::write_file(toolchain, path, false, &mut text.as_bytes())
}

/// The URL to download `url` of the manifest from: the manifest always
/// names Rust's own server, which another distribution server replaces.
fn rewrite_url(url: &str, dist_server: &str) -> Result<String, String> {
    let url = match url.strip_prefix(DEFAULT_DIST_SERVER) {
        Some(rest) if rest.starts_with('/') => format!("{dist_server}{rest}"),
        _ => url.to_string(),
    };
    // A manifest fetched over HTTPS must not send us to plain HTTP.
    let secure = url.starts_with("https://");
    let plain_allowed = dist_server.starts_with("http://") && url.starts_with("http://");
    if secure || plain_allowed {
        Ok(url)
    } else {
        Err(format!("refusing to download {url}: not an https URL"))
    }
}

/// Downloads, checks and unpacks one tarball, and moves its components into
/// `toolchain`. Returns the `file:`/`dir:` lines of what was installed.
#[allow(clippy::too_many_arguments)]
fn install_package(
    options: &Options,
    package: &Package,
    label: &str,
    work: &Scratch,
    work_dir: &Dir,
    toolchain: &Dir,
    made: &mut Made,
    ui: &mut Ui,
) -> Result<Vec<String>, String> {
    let url = rewrite_url(&package.url, &options.dist_server)?;

    // Download to a file, hashing on the way; nothing reads the tarball
    // until its hash is the manifest's.
    let handle = work_dir
        .create_file("download", 0o600)
        .map_err(|e| format!("cannot create the download file: {e}"))?;
    let mut file = unpack::into_file(handle);
    let hash = download::fetch(
        &url,
        &mut file,
        MAX_TARBALL,
        &mut |file| {
            file.set_len(0)?;
            file.rewind()
        },
        &mut |received, total| ui.downloading(label, received, total),
    )
    .map_err(|e| e.message(&url))?;
    if hash != package.hash {
        return Err(format!(
            "{url} does not match the checksum in the channel manifest (expected {}, got {hash}); nothing was installed",
            package.hash
        ));
    }
    drop(file);

    ui.status(label, "unpacking");
    let handle = work_dir
        .open_file("download")
        .map_err(|e| format!("cannot reopen the download file: {e}"))?;
    let file = io::BufReader::with_capacity(256 * 1024, unpack::into_file(handle));
    work_dir
        .create_dir("pkg", 0o755)
        .map_err(|e| format!("cannot create the unpack directory: {e}"))?;
    let pkg = work_dir
        .open_dir("pkg")
        .map_err(|e| format!("cannot open the unpack directory: {e}"))?;
    let entries = match package.format {
        Format::Xz => unpack_stream(
            compcol::io::DecoderReader::new(file, compcol::xz::Decoder::new()),
            &pkg,
        ),
        Format::Gz => unpack_stream(
            compcol::io::DecoderReader::new(file, compcol::gzip::Decoder::new()),
            &pkg,
        ),
    }?;

    let lines = install_components(&pkg, &entries, toolchain, made)?;

    drop(pkg);
    let _ = work_dir.remove_file("download");
    fs::remove_dir_all(work.0.join("pkg"))
        .map_err(|e| format!("cannot remove the unpack directory: {e}"))?;
    Ok(lines)
}

/// Unpacks a decompressed tar stream under `dest`, then reads the stream to
/// its end so that the decompressor checks the integrity of all of it.
fn unpack_stream<R: Read>(stream: R, dest: &Dir) -> Result<Vec<(String, bool)>, String> {
    let stream = io::BufReader::with_capacity(256 * 1024, stream);
    let (entries, mut rest) = unpack::unpack(stream, dest)?;
    io::copy(&mut rest, &mut io::sink()).map_err(|e| format!("corrupt archive: {e}"))?;
    Ok(entries)
}

/// Moves the components of an unpacked rust-installer tarball into
/// `toolchain`.
///
/// The tarball holds one directory, `<pkg>-<version>-<target>`, with a
/// `components` file naming its components and, for each, a directory with a
/// `manifest.in` listing what to install: `file:<path>` and `dir:<path>`,
/// relative to both the component's directory and the toolchain.
fn install_components(
    pkg: &Dir,
    entries: &[(String, bool)],
    toolchain: &Dir,
    made: &mut Made,
) -> Result<Vec<String>, String> {
    let top = entries
        .first()
        .map(|(path, _)| path.split('/').next().unwrap_or(path))
        .ok_or("the archive is empty")?;
    if let Ok(version) = unpack::read_file(pkg, &format!("{top}/rust-installer-version"))
        && version.trim() != "3"
    {
        return Err(format!(
            "unsupported rust-installer version {}",
            version.trim()
        ));
    }
    let components = unpack::read_file(pkg, &format!("{top}/components"))
        .map_err(|e| format!("not a rust-installer archive: {e}"))?;
    let mut lines = Vec::new();
    for component in components.lines().map(str::trim).filter(|c| !c.is_empty()) {
        if component.contains(['/', '\\']) || component.starts_with('.') {
            return Err(format!("bad component name {component:?}"));
        }
        let base = format!("{top}/{component}");
        let list = unpack::read_file(pkg, &format!("{base}/manifest.in"))?;
        for line in list.lines().filter(|l| !l.trim().is_empty()) {
            let move_one = |from: &str, to: &str, made: &mut Made| {
                unpack::make_parents(toolchain, to, made)?;
                pkg.rename(from, toolchain, to)
                    .map_err(|e| format!("cannot install {to}: {e}"))
            };
            if let Some(path) = line.strip_prefix("file:") {
                let path = unpack::clean_path(path)?;
                move_one(&format!("{base}/{path}"), &path, made)?;
                lines.push(format!("file:{path}"));
            } else if let Some(path) = line.strip_prefix("dir:") {
                let path = unpack::clean_path(path)?;
                let from = format!("{base}/{path}");
                match toolchain.symlink_metadata(path.as_str()) {
                    // The usual case: the directory moves as a whole.
                    Err(e) if e.kind() == ErrorKind::NotFound => move_one(&from, &path, made)?,
                    Err(e) => return Err(format!("cannot check {path}: {e}")),
                    // Another component has files there: merge, and record
                    // the files, so that removing this component does not
                    // take the other's along.
                    Ok(_) => {
                        let prefix = format!("{from}/");
                        for (entry, is_dir) in entries {
                            let Some(rest) = entry.strip_prefix(&prefix) else {
                                continue;
                            };
                            let to = format!("{path}/{rest}");
                            if *is_dir {
                                unpack::make_dirs(toolchain, &to, made)?;
                            } else {
                                move_one(entry, &to, made)?;
                                lines.push(format!("file:{to}"));
                            }
                        }
                        continue;
                    }
                }
                lines.push(format!("dir:{path}"));
            } else {
                return Err(format!("unknown line in {base}/manifest.in: {line:?}"));
            }
        }
    }
    Ok(lines)
}

/// Progress on stderr: one line, rewritten in place, and only on a terminal.
struct Ui {
    tty: bool,
    last: Option<Instant>,
}

impl Ui {
    fn new(quiet: bool) -> Ui {
        Ui {
            tty: !quiet && io::stderr().is_terminal(),
            last: None,
        }
    }

    fn downloading(&mut self, label: &str, received: u64, total: Option<u64>) {
        if !self.tty {
            return;
        }
        let now = Instant::now();
        let done = total == Some(received);
        if !done
            && self
                .last
                .is_some_and(|last| now.duration_since(last) < Duration::from_millis(100))
        {
            return;
        }
        self.last = Some(now);
        let mib = |bytes: u64| bytes as f64 / (1 << 20) as f64;
        match total {
            Some(total) => self.status(
                label,
                &format!("{:.1} / {:.1} MiB", mib(received), mib(total)),
            ),
            None => self.status(label, &format!("{:.1} MiB", mib(received))),
        }
    }

    fn status(&mut self, label: &str, what: &str) {
        if self.tty {
            eprint!("\r\x1b[K  {label}: {what}");
            let _ = io::stderr().flush();
        }
    }

    fn clear(&mut self) {
        if self.tty {
            eprint!("\r\x1b[K");
            let _ = io::stderr().flush();
        }
    }
}
