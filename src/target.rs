//! Per-project target directory outside the source tree.
//!
//! By default cargo builds into `<workspace>/target`. `ship` instead gives
//! each project (workspace root) its own directory under a common root that
//! lives in the temporary directory, so build artifacts stay out of source
//! trees, backups and network filesystems, and can be cleaned up in one
//! place. The workspace at `/home/me/projects/app` builds into
//! `/tmp/ship/home-me-projects-app`: its absolute path with the leading
//! separator dropped and the other separators replaced by `-`.
//!
//! It is done by setting `CARGO_TARGET_DIR` for cargo, and only when nothing
//! else chose a target directory: `ship` leaves cargo alone when
//! `CARGO_TARGET_DIR` or `CARGO_BUILD_TARGET_DIR` is set, when `--target-dir`
//! or `--config build.target-dir=...` is given, when `build.target-dir` is in
//! the cargo configuration, when there is no project (no `Cargo.toml` in the
//! current directory or a parent, nor a `--manifest-path`), and for
//! subcommands that do not build a project (`install`, `new`, `init`, ...).
//!
//! # Configuration
//!
//! In the `[ship]` table of a cargo `config.toml`, or as an environment
//! variable:
//!
//! | key           | environment        | default            | meaning |
//! |---------------|--------------------|--------------------|---------|
//! | `target-dir`  | `SHIP_TARGET_DIR`  | `true`             | `false` turns the feature off: cargo uses its own default (`<workspace>/target`). |
//! | `target-root` | `SHIP_TARGET_ROOT` | `<temp dir>/ship`  | The directory holding the per-project target directories. A relative path is taken from the current directory. |
//!
//! # Layout
//!
//! Each target directory holds a `.ship-project` file ([`MARKER`]) with the
//! absolute path of the workspace root it belongs to, followed by a newline.
//! [`gc`](crate::gc) uses it to tell which source tree a directory was built
//! from. The name mapping is lossy (`/a/b-c` and `/a/b/c` map to the same
//! name): when the directory already belongs to another project, a name with
//! a short hash of the path appended is used instead.
//!
//! # Security
//!
//! The temporary directory is shared with other users, who must not be able
//! to plant or replace build artifacts. On unix the root is created with
//! mode `0700` and must be a real directory (not a symbolic link) owned by
//! the current user and not writable by group or others. When the root does
//! not pass, `<root>-<uid>` is tried under the same conditions, and when that
//! fails too `ship` stops with an error instead of building somewhere unsafe.

use crate::Ctx;
use crate::config::Config;
use std::ffi::OsStr;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

/// The file, in each per-project target directory, holding the absolute path
/// of the workspace root the directory belongs to.
pub const MARKER: &str = ".ship-project";

/// Subcommands that do not build the project in the current directory, and
/// so get no target directory. `install` builds in a temporary directory by
/// design.
const NO_PROJECT_COMMANDS: &[&str] = &[
    "install",
    "uninstall",
    "new",
    "init",
    "login",
    "logout",
    "owner",
    "search",
    "yank",
    "help",
    "version",
];

/// Points cargo at the per-project target directory, unless one was chosen
/// explicitly.
pub fn apply(ctx: &Ctx, cmd: &mut Command) -> Result<(), String> {
    if ctx.cfg.ship_bool("target-dir") == Some(false) {
        return Ok(());
    }
    match ctx.subcommand.as_deref() {
        None => return Ok(()),
        Some(sub) if NO_PROJECT_COMMANDS.contains(&sub) => return Ok(()),
        Some(_) => {}
    }
    if explicit_target_dir(ctx, cmd) {
        return Ok(());
    }
    let Some(project) = find_project(ctx) else {
        return Ok(());
    };
    let Some(root) = ensure_root(&ctx.cfg)? else {
        return Ok(());
    };
    match project_dir(&root, &project) {
        Ok(dir) => {
            cmd.env("CARGO_TARGET_DIR", dir);
        }
        Err(e) => warn(&format!(
            "cannot set up a target directory under {}: {e}; using cargo's default",
            root.display()
        )),
    }
    Ok(())
}

fn warn(msg: &str) {
    eprintln!("ship: warning: {msg}");
}

/// Whether the user (or an earlier step) already chose a target directory.
fn explicit_target_dir(ctx: &Ctx, cmd: &Command) -> bool {
    const VARS: [&str; 2] = ["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"];
    for var in VARS {
        // An entry in the command's own environment (set or removed) wins
        // over the one this process would pass on.
        let own = cmd.get_envs().find(|(name, _)| *name == OsStr::new(var));
        let set = match own {
            Some((_, value)) => value.is_some(),
            None => std::env::var_os(var).is_some(),
        };
        if set {
            return true;
        }
    }
    if ctx.option("--target-dir").is_some() || ctx.cfg.get("build.target-dir").is_some() {
        return true;
    }
    // `--config build.target-dir=...` (or `--config 'build = { ... }'`).
    let mut args = ctx.args.iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        let value = if arg == "--config" {
            args.next().and_then(|v| v.to_str())
        } else {
            arg.to_str().and_then(|a| a.strip_prefix("--config="))
        };
        if value.is_some_and(|v| v.trim_start().starts_with("build") && v.contains("target-dir")) {
            return true;
        }
    }
    false
}

/// The directory holding the per-project target directories, as configured:
/// `[ship] target-root`, by default `ship` in the temporary directory.
///
/// The directory is neither created nor checked: see [`existing_roots`] for
/// the directories that are actually in use.
pub fn root(cfg: &Config) -> PathBuf {
    let root = match cfg.ship_str("target-root") {
        Some(root) if !root.is_empty() => PathBuf::from(root),
        _ => std::env::temp_dir().join("ship"),
    };
    std::path::absolute(&root).unwrap_or(root)
}

/// The real user id of this process.
#[cfg(unix)]
fn current_uid() -> u32 {
    #[cfg(target_os = "linux")]
    {
        oscall::process::linux::user_id()
    }
    // LIBC: oscall has no getuid outside Linux.
    #[cfg(not(target_os = "linux"))]
    {
        // SAFETY: getuid has no preconditions and cannot fail.
        unsafe { libc::getuid() }
    }
}

/// The root used when `root` cannot be trusted: `<root>-<uid>`. There is none
/// on platforms without the ownership check.
pub fn fallback_root(root: &Path) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        let mut name = root.file_name()?.to_os_string();
        name.push(format!("-{}", current_uid()));
        Some(root.with_file_name(name))
    }
    #[cfg(not(unix))]
    {
        let _ = root;
        None
    }
}

/// The roots that exist and pass [`check_dir`], among [`root`] and its
/// [`fallback_root`]: where per-project target directories may be found.
/// Nothing is created.
pub fn existing_roots(cfg: &Config) -> Vec<PathBuf> {
    let root = root(cfg);
    let fallback = fallback_root(&root);
    std::iter::once(root)
        .chain(fallback)
        .filter(|dir| check_dir(dir).is_ok())
        .collect()
}

/// Checks that `dir` is safe to build in: a real directory (not a symbolic
/// link) and, on unix, owned by the current user and not writable by group
/// or others.
pub fn check_dir(dir: &Path) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
    if meta.file_type().is_symlink() {
        return Err("it is a symbolic link".into());
    }
    if !meta.is_dir() {
        return Err("it is not a directory".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let uid = current_uid();
        if meta.uid() != uid {
            return Err(format!("it belongs to uid {}, not {uid}", meta.uid()));
        }
        if meta.mode() & 0o022 != 0 {
            return Err(format!(
                "it is writable by other users (mode {:o})",
                meta.mode() & 0o7777
            ));
        }
    }
    Ok(())
}

/// Why a root cannot be used.
enum RootError {
    /// It could not be created.
    Create(String),
    /// It exists but failed [`check_dir`].
    Unsafe(String),
}

/// Creates `dir` (private to the current user) if needed, and checks it.
fn secure_dir(dir: &Path) -> Result<(), RootError> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(dir) {
        Ok(()) => check_dir(dir).map_err(RootError::Unsafe),
        // Something is there that is not a directory (a file, a dangling
        // link): that is not ours to trust either.
        Err(e) if std::fs::symlink_metadata(dir).is_ok() => Err(RootError::Unsafe(e.to_string())),
        Err(e) => Err(RootError::Create(e.to_string())),
    }
}

/// Creates and checks the root: [`root`], or its [`fallback_root`] when the
/// former cannot be used.
///
/// `Ok(None)`, after a warning, when no root could be created (cargo's
/// default is then used); an error when a root exists but is not safe and
/// there is no safe one to use instead.
pub fn ensure_root(cfg: &Config) -> Result<Option<PathBuf>, String> {
    ensure_root_at(&root(cfg))
}

fn ensure_root_at(root: &Path) -> Result<Option<PathBuf>, String> {
    let first = match secure_dir(root) {
        Ok(()) => return Ok(Some(root.to_path_buf())),
        Err(e) => e,
    };
    let second = fallback_root(root).map(|fallback| {
        let result = secure_dir(&fallback);
        (fallback, result)
    });
    match (first, second) {
        (_, Some((fallback, Ok(())))) => Ok(Some(fallback)),
        (RootError::Create(e), None) => {
            warn(&format!(
                "cannot create the target root {}: {e}; using cargo's default",
                root.display()
            ));
            Ok(None)
        }
        (RootError::Create(e), Some((_, Err(RootError::Create(_))))) => {
            warn(&format!(
                "cannot create the target root {}: {e}; using cargo's default",
                root.display()
            ));
            Ok(None)
        }
        (RootError::Unsafe(e), None) => Err(format!(
            "the target root {} is not safe to use: {e}; \
             set [ship] target-root or CARGO_TARGET_DIR",
            root.display()
        )),
        (
            RootError::Create(e) | RootError::Unsafe(e),
            Some((fallback, Err(RootError::Create(e2) | RootError::Unsafe(e2)))),
        ) => Err(format!(
            "no safe target root: {}: {e}; {}: {e2}; \
             set [ship] target-root or CARGO_TARGET_DIR",
            root.display(),
            fallback.display()
        )),
    }
}

/// The directory name for a project: its absolute path with the leading
/// separator dropped and the other separators replaced by `-`, so
/// `/home/me/projects/app` is `home-me-projects-app` and `C:\Users\me\app` is
/// `C-Users-me-app`.
///
/// The mapping is lossy; [`project_dir`] deals with collisions.
pub fn dir_name(project: &Path) -> String {
    name_from_str(&project.to_string_lossy())
}

/// [`dir_name`] on a path as text, with the separators of every platform:
/// `/`, `\` and the `:` of a drive letter all separate components, and the
/// `?` and `.` of Windows verbatim and device prefixes (`\\?\C:\...`) are
/// dropped.
fn name_from_str(path: &str) -> String {
    /// Longest name before it is shortened, in bytes: file names are limited
    /// to 255 on most filesystems.
    const MAX: usize = 200;
    let name = path
        .split(['/', '\\', ':'])
        .filter(|part| !matches!(*part, "" | "?" | "."))
        .collect::<Vec<_>>()
        .join("-");
    if name.is_empty() {
        return "root".into();
    }
    if name.len() <= MAX {
        return name;
    }
    // Keep the end, which tells projects apart best, and make up for the
    // rest with a hash of the whole path.
    let mut start = name.len() - (MAX - 9);
    while !name.is_char_boundary(start) {
        start += 1;
    }
    let tail = name[start..].trim_start_matches('-');
    format!("{tail}-{}", short_hash(path.as_bytes()))
}

/// Eight hexadecimal digits of the FNV-1a hash of `bytes`. It names
/// directories, so it has to stay the same from one version to the next.
fn short_hash(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{:08x}", (hash >> 32) as u32 ^ hash as u32)
}

fn path_bytes(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        path.to_string_lossy().into_owned().into_bytes()
    }
}

/// The project a target directory belongs to, from its [`MARKER`] file.
/// `None` when the file is missing, unreadable or empty.
pub fn read_marker(dir: &Path) -> Option<PathBuf> {
    let mut bytes = std::fs::read(dir.join(MARKER)).ok()?;
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    if bytes.is_empty() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(std::ffi::OsString::from_vec(bytes).into())
    }
    #[cfg(not(unix))]
    {
        Some(String::from_utf8(bytes).ok()?.into())
    }
}

/// Writes the [`MARKER`] file of `dir`, atomically: another `ship` starting
/// at the same time must not read half of it and take the directory for
/// someone else's.
fn write_marker(dir: &Path, project: &Path) -> io::Result<()> {
    let mut bytes = path_bytes(project);
    bytes.push(b'\n');
    let tmp = dir.join(format!("{MARKER}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, dir.join(MARKER)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// The target directory of `project` (an absolute workspace root) under
/// `root`, created and marked as belonging to it.
///
/// It is `<root>/<dir_name>`, unless that directory is marked as belonging
/// to another project: then a short hash of the path is appended to the name.
pub fn project_dir(root: &Path, project: &Path) -> io::Result<PathBuf> {
    let name = dir_name(project);
    let hashed = format!("{name}-{}", short_hash(&path_bytes(project)));
    for candidate in [&name, &hashed] {
        let dir = root.join(candidate);
        match read_marker(&dir) {
            Some(owner) if owner == project => return Ok(dir),
            Some(_) => {}
            None => {
                std::fs::create_dir_all(&dir)?;
                write_marker(&dir, project)?;
                return Ok(dir);
            }
        }
    }
    // Both names are taken by other projects, which takes a hash collision
    // on top of a name collision: take the second one over.
    let dir = root.join(hashed);
    write_marker(&dir, project)?;
    Ok(dir)
}

/// The workspace root of the project this invocation is about: the one of
/// `--manifest-path`, or of the nearest `Cargo.toml` from the current
/// directory up.
fn find_project(ctx: &Ctx) -> Option<PathBuf> {
    let manifest = match ctx.option("--manifest-path") {
        Some(path) => {
            let path = normalize(&ctx.cwd.join(path));
            if path.file_name() == Some(OsStr::new("Cargo.toml")) {
                path
            } else if path.is_dir() {
                path.join("Cargo.toml")
            } else {
                // A single-file script or a mistake: cargo's business.
                return None;
            }
        }
        None => find_manifest(&ctx.cwd)?,
    };
    workspace_root(&manifest, crate::config::cargo_home().as_deref())
}

/// The nearest `Cargo.toml`, from `dir` up.
fn find_manifest(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .map(|dir| dir.join("Cargo.toml"))
        .find(|manifest| manifest.is_file())
}

/// Resolves `.` and `..` components without looking at the filesystem, as
/// cargo does for manifest paths.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                // `..` at the root stays at the root.
                if !out.pop() && !out.has_root() {
                    out.push(component);
                }
            }
            other => out.push(other),
        }
    }
    out
}

fn read_manifest(manifest: &Path) -> Option<toml::Table> {
    std::fs::read_to_string(manifest).ok()?.parse().ok()
}

/// The `package.workspace` key of a manifest: an explicit pointer to the
/// directory of the workspace root.
fn workspace_pointer(manifest: &toml::Table, dir: &Path) -> Option<PathBuf> {
    let pointer = manifest.get("package")?.get("workspace")?.as_str()?;
    Some(normalize(&dir.join(pointer)))
}

/// Whether the workspace at `root` (with the given `[workspace]` table)
/// refuses the package at `manifest`: it is under an `exclude` entry and not
/// under a `members` one. As in cargo, the entries are plain paths here, not
/// glob patterns.
fn excludes(workspace: &toml::Table, root: &Path, manifest: &Path) -> bool {
    let covers = |key: &str| {
        workspace
            .get(key)
            .and_then(|v| v.as_array())
            .is_some_and(|paths| {
                paths
                    .iter()
                    .filter_map(|p| p.as_str())
                    .any(|p| manifest.starts_with(normalize(&root.join(p))))
            })
    };
    covers("exclude") && !covers("members")
}

/// The root directory of the workspace the package at `manifest` (an absolute
/// path to a `Cargo.toml`) belongs to; the package's own directory when it
/// is in no workspace. `None` when the manifest cannot be read.
///
/// This follows what cargo does to find a workspace root, without starting
/// cargo: the manifest is the root if it has a `[workspace]` table; otherwise
/// the root is where `package.workspace` points, or the nearest parent
/// directory whose manifest has a `[workspace]` table that does not exclude
/// the package. Like cargo, the walk does not go above `cargo_home` nor out
/// of a `target/package` directory. Whether `members` really lists the
/// package is not checked: when it does not, cargo fails with an error.
fn workspace_root(manifest: &Path, cargo_home: Option<&Path>) -> Option<PathBuf> {
    let dir = manifest.parent()?;
    let table = read_manifest(manifest)?;
    if table.contains_key("workspace") {
        return Some(dir.to_path_buf());
    }
    if let Some(root) = workspace_pointer(&table, dir) {
        return Some(root);
    }
    let mut last: Option<&Path> = None;
    for curr in dir.ancestors().skip(1) {
        if curr.ends_with("target/package") || (last.is_some() && last == cargo_home) {
            break;
        }
        last = Some(curr);
        // A parent manifest that does not parse makes cargo fail; any answer
        // will do then.
        let Some(parent) = read_manifest(&curr.join("Cargo.toml")) else {
            continue;
        };
        match parent.get("workspace").and_then(|w| w.as_table()) {
            Some(workspace) if !excludes(workspace, curr, manifest) => {
                return Some(curr.to_path_buf());
            }
            Some(_) => {}
            None => {
                if let Some(root) = workspace_pointer(&parent, curr) {
                    return Some(root);
                }
            }
        }
    }
    Some(dir.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// A directory of its own for a test, removed when dropped.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> TempDir {
            let dir = std::env::temp_dir().join(format!(
                "ship-test-target-{tag}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }

        fn write(&self, path: &str, text: &str) -> PathBuf {
            let file = self.0.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, text).unwrap();
            file
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const PACKAGE: &str = "[package]\nname = \"x\"\nversion = \"0.0.0\"\n";

    #[test]
    fn names() {
        assert_eq!(
            name_from_str("/home/magicaltux/projects/shiprust"),
            "home-magicaltux-projects-shiprust"
        );
        assert_eq!(name_from_str("/a/b-c"), name_from_str("/a/b/c"));
        assert_eq!(name_from_str("/a//b/"), "a-b");
        assert_eq!(name_from_str("/with space/é"), "with space-é");
        assert_eq!(name_from_str("/"), "root");
        assert_eq!(name_from_str(r"C:\Users\me\app"), "C-Users-me-app");
        assert_eq!(name_from_str("C:/Users/me/app"), "C-Users-me-app");
        assert_eq!(name_from_str(r"\\?\C:\Users\me"), "C-Users-me");
        assert_eq!(name_from_str(r"\\server\share\app"), "server-share-app");
        assert_eq!(dir_name(Path::new("/srv/app")), "srv-app");
    }

    #[test]
    fn long_names() {
        let long = format!("/{}/app", "é".repeat(300));
        let name = name_from_str(&long);
        assert!(name.len() <= 200, "{}", name.len());
        assert!(name.contains("-app-"), "{name}");
        assert_eq!(name, name_from_str(&long));
        assert_ne!(name, name_from_str(&format!("/x{long}")));
    }

    #[test]
    fn hash_is_stable() {
        assert_eq!(short_hash(b""), "4fd0bfc1");
        assert_eq!(short_hash(b"a"), "296230c0");
        assert_eq!(short_hash(b"/a/b-c").len(), 8);
        assert_ne!(short_hash(b"/a/b-c"), short_hash(b"/a/b/c"));
    }

    #[test]
    fn normalizes() {
        assert_eq!(normalize(Path::new("/a/b/../c/./d")), Path::new("/a/c/d"));
        assert_eq!(normalize(Path::new("/../a")), Path::new("/a"));
    }

    #[test]
    fn root_from_config() {
        let builds = std::env::temp_dir().join("builds");
        let text = format!("[ship]\ntarget-root = '{}'\n", builds.display());
        let cfg = Config::from_toml(&text).unwrap();
        // The environment wins over the configuration; do not depend on it.
        if std::env::var_os("SHIP_TARGET_ROOT").is_none() {
            assert_eq!(root(&cfg), builds);
            assert_eq!(
                root(&Config::default()),
                std::env::temp_dir().join("ship").as_path()
            );
        }
    }

    #[test]
    fn single_package() {
        let tmp = TempDir::new("single");
        let manifest = tmp.write("app/Cargo.toml", PACKAGE);
        tmp.write("app/src/deep/x.rs", "");
        assert_eq!(
            find_manifest(&tmp.0.join("app/src/deep")),
            Some(manifest.clone())
        );
        assert_eq!(workspace_root(&manifest, None), Some(tmp.0.join("app")));
        assert_eq!(find_manifest(&tmp.0.join("app")), Some(manifest));
    }

    #[test]
    fn workspace_member() {
        let tmp = TempDir::new("member");
        let root = tmp.write(
            "ws/Cargo.toml",
            "[workspace]\nmembers = ['crates/*', 'kept/in']\nexclude = ['out', 'kept']\n",
        );
        let member = tmp.write("ws/crates/a/Cargo.toml", PACKAGE);
        let excluded = tmp.write("ws/out/b/Cargo.toml", PACKAGE);
        let kept = tmp.write("ws/kept/in/Cargo.toml", PACKAGE);
        let ws = tmp.0.join("ws");
        assert_eq!(workspace_root(&root, None), Some(ws.clone()));
        assert_eq!(workspace_root(&member, None), Some(ws.clone()));
        assert_eq!(workspace_root(&excluded, None), Some(ws.join("out/b")));
        assert_eq!(workspace_root(&kept, None), Some(ws));
    }

    #[test]
    fn package_that_is_a_workspace() {
        let tmp = TempDir::new("pkgws");
        tmp.write("outer/Cargo.toml", "[workspace]\nmembers = ['inner']\n");
        let inner = tmp.write("outer/inner/Cargo.toml", &format!("{PACKAGE}[workspace]\n"));
        assert_eq!(
            workspace_root(&inner, None),
            Some(tmp.0.join("outer/inner"))
        );
    }

    #[test]
    fn workspace_pointers() {
        let tmp = TempDir::new("pointer");
        tmp.write("ws/Cargo.toml", "[workspace]\nmembers = ['../side']\n");
        let side = tmp.write(
            "side/Cargo.toml",
            "[package]\nname = \"x\"\nversion = \"0.0.0\"\nworkspace = \"../ws\"\n",
        );
        let below = tmp.write("side/below/Cargo.toml", PACKAGE);
        assert_eq!(workspace_root(&side, None), Some(tmp.0.join("ws")));
        // A parent that points elsewhere is followed too.
        assert_eq!(workspace_root(&below, None), Some(tmp.0.join("ws")));
    }

    #[test]
    fn walk_stops() {
        let tmp = TempDir::new("stops");
        tmp.write("ws/Cargo.toml", "[workspace]\n");
        // Not above the cargo home.
        let dep = tmp.write("ws/home/registry/dep/Cargo.toml", PACKAGE);
        let home = tmp.0.join("ws/home");
        assert_eq!(workspace_root(&dep, None), Some(tmp.0.join("ws")));
        assert_eq!(
            workspace_root(&dep, Some(&home)),
            Some(tmp.0.join("ws/home/registry/dep"))
        );
        // Not out of the packages `cargo package` unpacks.
        let packaged = tmp.write("ws/target/package/x-0.0.0/Cargo.toml", PACKAGE);
        assert_eq!(
            workspace_root(&packaged, None),
            Some(tmp.0.join("ws/target/package/x-0.0.0"))
        );
        // A manifest that does not parse: no answer, cargo will complain.
        let broken = tmp.write("ws/broken/Cargo.toml", "[package");
        assert_eq!(workspace_root(&broken, None), None);
    }

    #[test]
    fn project_dirs_and_collisions() {
        let tmp = TempDir::new("dirs");
        let root = tmp.0.join("root");
        let one = Path::new("/a/b-c");
        let two = Path::new("/a/b/c");

        let dir = project_dir(&root, one).unwrap();
        assert_eq!(dir, root.join("a-b-c"));
        assert_eq!(fs::read(dir.join(MARKER)).unwrap(), b"/a/b-c\n");
        assert_eq!(read_marker(&dir).as_deref(), Some(one));

        // Again: same directory, marker left alone.
        let before = fs::metadata(dir.join(MARKER)).unwrap().modified().unwrap();
        assert_eq!(project_dir(&root, one).unwrap(), dir);
        let after = fs::metadata(dir.join(MARKER)).unwrap().modified().unwrap();
        assert_eq!(before, after);

        // Another project with the same name gets a suffix, and keeps it.
        let other = project_dir(&root, two).unwrap();
        assert_ne!(other, dir);
        let name = other.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("a-b-c-") && name.len() == "a-b-c-".len() + 8);
        assert_eq!(read_marker(&other).as_deref(), Some(two));
        assert_eq!(project_dir(&root, two).unwrap(), other);
        assert_eq!(project_dir(&root, one).unwrap(), dir);

        // A directory without a marker is claimed.
        fs::create_dir_all(root.join("d")).unwrap();
        assert_eq!(project_dir(&root, Path::new("/d")).unwrap(), root.join("d"));
        assert_eq!(
            read_marker(&root.join("d")).as_deref(),
            Some(Path::new("/d"))
        );
        // No temporary file is left behind.
        let names: Vec<_> = fs::read_dir(root.join("d"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, [MARKER]);
    }

    #[cfg(unix)]
    mod unix {
        use super::*;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        fn uid() -> u32 {
            current_uid()
        }

        #[test]
        fn root_is_created_private() {
            let tmp = TempDir::new("private");
            let root = tmp.0.join("ship");
            assert_eq!(ensure_root_at(&root).unwrap(), Some(root.clone()));
            assert_eq!(fs::metadata(&root).unwrap().mode() & 0o777, 0o700);
            // And accepted as it is the next time.
            assert_eq!(ensure_root_at(&root).unwrap(), Some(root.clone()));
            assert!(!tmp.0.join(format!("ship-{}", uid())).exists());
        }

        #[test]
        fn writable_root_falls_back() {
            let tmp = TempDir::new("writable");
            let root = tmp.0.join("ship");
            fs::create_dir(&root).unwrap();
            fs::set_permissions(&root, fs::Permissions::from_mode(0o777)).unwrap();
            assert!(check_dir(&root).unwrap_err().contains("writable"));

            let fallback = tmp.0.join(format!("ship-{}", uid()));
            assert_eq!(fallback_root(&root), Some(fallback.clone()));
            assert_eq!(ensure_root_at(&root).unwrap(), Some(fallback.clone()));
            assert_eq!(fs::metadata(&fallback).unwrap().mode() & 0o777, 0o700);

            // Group-writable is refused as well; with both unsafe, an error.
            fs::set_permissions(&fallback, fs::Permissions::from_mode(0o770)).unwrap();
            let err = ensure_root_at(&root).unwrap_err();
            assert!(err.contains("no safe target root"), "{err}");
        }

        #[test]
        fn symlinked_root_falls_back() {
            let tmp = TempDir::new("symlink");
            let real = tmp.0.join("real");
            fs::create_dir(&real).unwrap();
            fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).unwrap();
            let root = tmp.0.join("ship");
            std::os::unix::fs::symlink(&real, &root).unwrap();
            assert!(check_dir(&root).unwrap_err().contains("symbolic link"));
            let fallback = tmp.0.join(format!("ship-{}", uid()));
            assert_eq!(ensure_root_at(&root).unwrap(), Some(fallback.clone()));

            // A dangling link, or a file, where the fallback goes: an error.
            fs::remove_dir(&fallback).unwrap();
            std::os::unix::fs::symlink(tmp.0.join("nowhere"), &fallback).unwrap();
            assert!(ensure_root_at(&root).is_err());
            assert!(!tmp.0.join("nowhere").exists());
            fs::remove_file(&fallback).unwrap();
            fs::write(&fallback, "").unwrap();
            assert!(ensure_root_at(&root).is_err());
        }

        #[test]
        fn root_that_cannot_be_created_is_not_fatal() {
            if uid() == 0 {
                return; // root can write anywhere
            }
            let tmp = TempDir::new("readonly");
            let parent = tmp.0.join("ro");
            fs::create_dir(&parent).unwrap();
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o500)).unwrap();
            assert_eq!(ensure_root_at(&parent.join("ship")).unwrap(), None);
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
}
