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
//! [`default_dir`] gives that directory, and it is only asked when nothing
//! else chose a target directory: `--target-dir`, `CARGO_TARGET_DIR`,
//! `CARGO_BUILD_TARGET_DIR` and `build.target-dir` of the cargo configuration
//! (also as `--config build.target-dir=...`) all come first.
//!
//! # Configuration
//!
//! In the `[ship]` table of a cargo `config.toml`, or as an environment
//! variable:
//!
//! | key           | environment        | default            | meaning |
//! |---------------|--------------------|--------------------|---------|
//! | `target-dir`  | `SHIP_TARGET_DIR`  | `true`             | `false` turns the feature off: the build goes to `<workspace>/target`, as cargo's does. |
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

use crate::config::Config;
use std::io;
use std::path::{Path, PathBuf};

/// The file, in each per-project target directory, holding the absolute path
/// of the workspace root the directory belongs to.
pub const MARKER: &str = ".ship-project";

/// The target directory of the workspace at `workspace_root` (absolute)
/// when nothing else chose one: its directory under the target root,
/// created and marked as belonging to it, or `<workspace_root>/target` when
/// `[ship] target-dir` is `false` or the root cannot be created (after a
/// warning). An error when the root exists and is not safe to build in.
pub fn default_dir(cfg: &Config, workspace_root: &Path) -> Result<PathBuf, String> {
    let in_tree = workspace_root.join("target");
    if cfg.ship_bool("target-dir") == Some(false) {
        return Ok(in_tree);
    }
    let Some(root) = ensure_root(cfg)? else {
        return Ok(in_tree);
    };
    // One project, one directory, however it was reached: through a symbolic
    // link, a Windows short name (`RUNNER~1`) or a verbatim prefix.
    let canonical = std::fs::canonicalize(workspace_root);
    let workspace_root = canonical.as_deref().unwrap_or(workspace_root);
    match project_dir(&root, workspace_root) {
        Ok(dir) => Ok(dir),
        Err(e) => {
            warn(&format!(
                "cannot set up a target directory under {}: {e}; using {}",
                root.display(),
                in_tree.display()
            ));
            Ok(in_tree)
        }
    }
}

fn warn(msg: &str) {
    eprintln!("ship: warning: {msg}");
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
/// `Ok(None)`, after a warning, when no root could be created (the build
/// then goes to `<workspace>/target`); an error when a root exists but is not safe and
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
                "cannot create the target root {}: {e}; building in the source tree",
                root.display()
            ));
            Ok(None)
        }
        (RootError::Create(e), Some((_, Err(RootError::Create(_))))) => {
            warn(&format!(
                "cannot create the target root {}: {e}; building in the source tree",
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
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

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
