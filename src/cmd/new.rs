//! `ship new` and `ship init`: a new package, with the files cargo makes.
//!
//! `ship new <path>` makes the directory; `ship init [path]` uses one that
//! exists (the current one by default) and keeps the sources it finds
//! there (`src/main.rs`, `main.rs`, `src/<name>.rs`, `<name>.rs`,
//! `src/lib.rs`, `lib.rs`), naming them in the manifest when they are not
//! where cargo looks. The package is a program (`--bin`, the default) or a
//! library (`--lib`); its name is the directory's, or `--name`; its
//! edition is 2024, or `--edition`.
//!
//! Inside a workspace, the package is added to `workspace.members` unless
//! a pattern there or in `exclude` has it already, and it inherits the
//! keys of `[workspace.package]`, as with cargo.
//!
//! `--vcs git` (the default outside a repository; `cargo-new.vcs` in the
//! configuration) makes an empty git repository, through the `puregit`
//! crate, and a `.gitignore`; `--vcs none` makes neither. The repository
//! has what `git init` leaves (`description`, `info/exclude`, an empty
//! `hooks`), and its branch is the `init.defaultBranch` of the user's git
//! configuration, `master` without one. That configuration is the file
//! `$GIT_CONFIG_GLOBAL` names, or else `$XDG_CONFIG_HOME/git/config`
//! (`~/.config/git/config`) and then `~/.gitconfig`.
//!
//! # What differs from cargo
//!
//! - The system's git configuration (`/etc/gitconfig`), files a
//!   configuration includes, and `GIT_CONFIG_COUNT` are not read for the
//!   branch. No sample hooks are written.
//! - `--vcs hg`, `pijul` and `fossil`, and `--registry`, are not supported.
//! - The workspace is not loaded to check that the new member fits it.
//! - cargo checks a name against Unicode's XID classes, from a table.
//!   Here the standard library's letters and numbers stand for them, with
//!   the common combining marks and `·`: among the characters outside
//!   ASCII, some rare numbers (`⅕`, `①`) are let through, and the
//!   combining marks of some scripts are refused. Either way the name
//!   gets cargo's warning that Rust supports no such crate name.

use super::{Failure, Outcome, Session};
use crate::cli::NewArgs;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use toml::Table;

/// The edition of a new package.
const DEFAULT_EDITION: &str = "2024";
/// The editions there are.
const EDITIONS: [&str; 4] = ["2015", "2018", "2021", "2024"];

const MAIN_RS: &str = "fn main() {\n    println!(\"Hello, world!\");\n}\n";
const LIB_RS: &str = "pub fn add(left: u64, right: u64) -> u64 {\n    left + right\n}\n\n\
#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn it_works() {\n        \
let result = add(2, 2);\n        assert_eq!(result, 4);\n    }\n}\n";

/// Rust's keywords, which a package cannot be named after.
const KEYWORDS: &[&str] = &[
    "Self", "abstract", "as", "async", "await", "become", "box", "break", "const", "continue",
    "crate", "do", "dyn", "else", "enum", "extern", "false", "final", "fn", "for", "gen", "if",
    "impl", "in", "let", "loop", "macro", "match", "mod", "move", "mut", "override", "priv", "pub",
    "ref", "return", "self", "static", "struct", "super", "trait", "true", "try", "type", "typeof",
    "unsafe", "unsized", "use", "virtual", "where", "while", "yield",
];

/// The directories of a target directory, which a program's name would
/// collide with.
const BUILD_DIRS: &[&str] = &["deps", "examples", "build", "incremental"];

/// Whether Windows keeps the name for a device.
fn is_windows_reserved(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let numbered = |prefix: &str| {
        name.strip_prefix(prefix)
            .is_some_and(|rest| rest.len() == 1 && matches!(rest.as_bytes()[0], b'1'..=b'9'))
    };
    matches!(name.as_str(), "con" | "prn" | "aux" | "nul") || numbered("com") || numbered("lpt")
}

/// Whether `c` is one of the marks that combine with the letter before:
/// what a decomposed `é` is made of. The blocks of them that serve many
/// scripts, not every mark there is.
fn is_combining_mark(c: char) -> bool {
    matches!(
        c,
        '\u{300}'..='\u{36f}'
            | '\u{1ab0}'..='\u{1abd}'
            | '\u{1dc0}'..='\u{1dff}'
            | '\u{20d0}'..='\u{20dc}'
            | '\u{fe20}'..='\u{fe2f}'
    )
}

/// Whether a name may start with `c`: near enough Unicode's `XID_Start`,
/// or `_`.
fn starts_name(c: char) -> bool {
    c == '_' || (c.is_alphabetic() && !is_combining_mark(c))
}

/// Whether a name may go on with `c`: near enough Unicode's
/// `XID_Continue`, or `-`.
fn continues_name(c: char) -> bool {
    // The numbers of Latin-1 that are no digits: `²`, `³`, `¹`, `¼`..
    let fraction = matches!(c, '\u{b2}' | '\u{b3}' | '\u{b9}' | '\u{bc}'..='\u{be}');
    c == '-'
        || c == '_'
        || c == '\u{b7}'
        || is_combining_mark(c)
        || (c.is_alphanumeric() && !fraction)
}

/// The branch of a new repository: `init.defaultBranch` of the user's
/// git configuration, `master` without one or when it cannot name a
/// branch.
fn default_branch() -> String {
    let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    let files: Vec<PathBuf> = match var("GIT_CONFIG_GLOBAL") {
        Some(file) => vec![PathBuf::from(file)],
        None => {
            let home = std::env::home_dir();
            let xdg = match var("XDG_CONFIG_HOME") {
                Some(dir) => Some(PathBuf::from(dir)),
                None => home.as_ref().map(|home| home.join(".config")),
            };
            let xdg = xdg.map(|dir| dir.join("git").join("config"));
            // The later one wins, as in git.
            let own = home.map(|home| home.join(".gitconfig"));
            xdg.into_iter().chain(own).collect()
        }
    };
    let found = files
        .iter()
        .filter_map(|file| fs::read_to_string(file).ok())
        .filter_map(|text| git_config_value(&text, "init", "defaultbranch"))
        .next_back();
    found
        .filter(|branch| is_branch_name(branch))
        .unwrap_or_else(|| "master".to_string())
}

/// The last value of `key` in the section `section` (both in lower case)
/// of a git configuration: `[init]`, then `defaultBranch = name`, with
/// git's quotes and comments. Sections with a subsection, and included
/// files, are not looked at.
fn git_config_value(text: &str, section: &str, key: &str) -> Option<String> {
    let mut inside = false;
    let mut found = None;
    for line in text.lines() {
        let mut line = line.trim();
        if let Some(rest) = line.strip_prefix('[') {
            let Some((name, rest)) = rest.split_once(']') else {
                inside = false;
                continue;
            };
            inside = name.trim().eq_ignore_ascii_case(section);
            // A value may follow the header on its line.
            line = rest.trim();
        }
        if !inside || line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case(key) {
            continue;
        }
        let mut out = String::new();
        let mut quoted = false;
        let mut chars = value.trim().chars();
        while let Some(c) = chars.next() {
            match c {
                '"' => quoted = !quoted,
                '\\' => out.extend(chars.next()),
                '#' | ';' if !quoted => break,
                c => out.push(c),
            }
        }
        found = Some(out.trim_end().to_string());
    }
    found
}

/// Whether git would take `name` for a branch: the rules of
/// `git check-ref-format` that matter for one written by hand.
fn is_branch_name(name: &str) -> bool {
    let bad = |c: char| c.is_control() || " ~^:?*[\\".contains(c);
    !name.is_empty()
        && !name.contains(bad)
        && !name.contains("..")
        && !name.contains("@{")
        && !name.contains("//")
        && !name.starts_with(['-', '/', '.'])
        && !name.ends_with(['/', '.'])
        && !name.ends_with(".lock")
        && !name.contains("/.")
        && name != "@"
        && name != "HEAD"
}

/// Makes the git repository of a new package in `dir`: what `git init`
/// leaves there, on the branch of [`default_branch`].
fn init_repository(dir: &Path) -> Result<(), Failure> {
    puregit::Repository::init(dir)
        .map_err(|e| Failure::new(format!("failed to make a git repository: {e}")))?;
    let git = dir.join(".git");
    write(
        &git.join("HEAD"),
        &format!("ref: refs/heads/{}\n", default_branch()),
    )?;
    write(
        &git.join("description"),
        "Unnamed repository; edit this file 'description' to name the repository.\n",
    )?;
    write(
        &git.join("info").join("exclude"),
        "# git ls-files --others --exclude-from=.git/info/exclude\n\
         # Lines that start with '#' are comments.\n",
    )?;
    fs::create_dir_all(git.join("hooks"))
        .map_err(|e| Failure::new(format!("failed to make `.git/hooks`: {e}")))?;
    // As `git init`: a repository with files keeps a log of its branches.
    let config = git.join("config");
    if let Ok(text) = fs::read_to_string(&config)
        && !text.to_ascii_lowercase().contains("logallrefupdates")
        && let Some(at) = text.find("[core]\n")
    {
        let mut text = text;
        text.insert_str(at + "[core]\n".len(), "\tlogallrefupdates = true\n");
        write(&config, &text)?;
    }
    Ok(())
}

/// What is wrong with `name` as a package name, as cargo says it.
fn invalid_name(name: &str) -> Option<String> {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return Some("package name cannot be empty".to_string());
    };
    if first.is_ascii_digit() {
        return Some(format!(
            "invalid character `{first}` in package name: `{name}`, the name cannot start with a \
             digit"
        ));
    }
    if !starts_name(first) {
        return Some(format!(
            "invalid character `{first}` in package name: `{name}`, the first character must be a \
             Unicode XID start character (most letters or `_`)"
        ));
    }
    chars.find(|&c| !continues_name(c)).map(|c| {
        format!(
            "invalid character `{c}` in package name: `{name}`, characters must be Unicode \
                 XID characters (numbers, `-`, `_`, or most letters)"
        )
    })
}

/// Checks the name of the new package: an error, or warnings to show.
fn check_name(name: &str, from_dir: bool, bin: bool) -> Result<Vec<String>, Failure> {
    // What to do about it, after the error or the warning.
    let help = |with_bin: bool| {
        let mut help = String::new();
        if from_dir {
            help.push_str(
                "\nnote: the directory name is used as the package name\n\
                 help: to override the package name, pass `--name <pkgname>`",
            );
        }
        if bin && with_bin {
            help.push_str(&format!(
                "\nhelp: to name the binary \"{name}\", use a valid package name, and set the \
                 binary name to be different from the package. This can be done by setting the \
                 binary filename to `src/bin/{name}.rs` or change the name in Cargo.toml with:\n\n    \
                 [[bin]]\n    name = \"{name}\"\n    path = \"src/main.rs\"\n"
            ));
        }
        help
    };
    if name.is_empty() {
        return Err(Failure::new("package name cannot be empty"));
    }
    if let Some(why) = invalid_name(name) {
        // A name no binary could have either is not offered as one.
        let as_bin = name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_');
        return Err(Failure::new(format!("{why}{}", help(as_bin))));
    }
    let refused = if KEYWORDS.contains(&name) {
        Some((true, "it is a Rust keyword"))
    } else if name == "test" {
        Some((true, "it conflicts with Rust's built-in test library"))
    } else if bin && BUILD_DIRS.contains(&name) {
        Some((false, "it conflicts with cargo's build directory names"))
    } else {
        None
    };
    if let Some((with_bin, why)) = refused {
        return Err(Failure::new(format!(
            "invalid package name `{name}`: {why}{}",
            help(with_bin)
        )));
    }
    if cfg!(windows) && is_windows_reserved(name) {
        return Err(Failure::new(format!(
            "cannot use name `{name}`, it is a reserved Windows filename{}",
            help(true)
        )));
    }
    let mut warnings = Vec::new();
    if !bin && BUILD_DIRS.contains(&name) {
        warnings.push(format!(
            "package `{name}` will not support binary executables with that name, it conflicts \
             with cargo's build directory names"
        ));
    }
    if ["core", "std", "alloc", "proc_macro", "proc-macro"].contains(&name) {
        warnings.push(format!(
            "package name `{name}` may be confused with the package with that name in Rust's \
             standard library\nIt is recommended to use a different name to avoid problems.{}",
            help(true)
        ));
    }
    if is_windows_reserved(name) {
        warnings.push(format!(
            "package name `{name}` is a reserved Windows filename\n\
             This package will not work on Windows platforms."
        ));
    }
    if !name.is_ascii() {
        warnings.push(format!(
            "invalid package name `{name}`: contains non-ASCII characters\n\
             Non-ASCII crate names are not supported by Rust."
        ));
    } else if name.chars().any(|c| c.is_ascii_uppercase()) {
        warnings.push(format!(
            "package name `{name}` is not snake_case or kebab-case which is recommended for \
             package names, consider `{}`",
            name.to_ascii_lowercase()
        ));
    }
    Ok(warnings)
}

/// A string as TOML writes it.
fn quoted(text: &str) -> String {
    toml::Value::String(text.to_string()).to_string()
}

/// The lines of the table `[header]` in the text of a manifest: the index
/// of the first and one past the last.
fn section(lines: &[&str], header: &str) -> Option<(usize, usize)> {
    let is_header = |line: &str| line.trim_start().starts_with('[');
    let wanted = format!("[{header}]");
    let start = lines.iter().position(|line| {
        let line = line.split('#').next().unwrap_or_default();
        line.split_whitespace().collect::<String>() == wanted
    })?;
    let len = lines[start + 1..]
        .iter()
        .position(|line| is_header(line))
        .unwrap_or(lines.len() - start - 1);
    Some((start + 1, start + 1 + len))
}

/// The keys of `[workspace.package]`, in the order of the file.
fn inherited_keys(text: &str, manifest: &Table) -> Vec<String> {
    let table = manifest
        .get("workspace")
        .and_then(|workspace| workspace.get("package"))
        .and_then(toml::Value::as_table);
    let Some(table) = table else {
        return Vec::new();
    };
    let lines: Vec<&str> = text.lines().collect();
    let mut keys: Vec<String> = Vec::new();
    if let Some((from, to)) = section(&lines, "workspace.package") {
        for line in &lines[from..to] {
            let key = line.split(['=', '.']).next().unwrap_or_default().trim();
            let key = key.trim_matches(['"', '\'']);
            if table.contains_key(key) && !keys.iter().any(|have| have == key) {
                keys.push(key.to_string());
            }
        }
    }
    // Written some other way (an inline table): the table's own order.
    for key in table.keys() {
        if !keys.contains(key) {
            keys.push(key.clone());
        }
    }
    keys
}

/// Whether the pattern `pattern` of `members` or `exclude` (`crates/*`)
/// names the path `path`, both with `/`.
fn glob_matches(pattern: &str, path: &str) -> bool {
    fn component(pattern: &[u8], text: &[u8]) -> bool {
        match (pattern.first(), text.first()) {
            (None, None) => true,
            (Some(b'*'), _) => {
                component(&pattern[1..], text)
                    || (!text.is_empty() && component(pattern, &text[1..]))
            }
            (Some(b'?'), Some(_)) => component(&pattern[1..], &text[1..]),
            (Some(a), Some(b)) if a == b => component(&pattern[1..], &text[1..]),
            _ => false,
        }
    }
    let clean = |text: &str| -> Vec<String> {
        let parts = text
            .split('/')
            .filter(|part| !part.is_empty() && *part != ".");
        parts.map(str::to_string).collect()
    };
    let (pattern, path) = (clean(pattern), clean(path));
    pattern.len() == path.len()
        && pattern
            .iter()
            .zip(&path)
            .all(|(pattern, part)| component(pattern.as_bytes(), part.as_bytes()))
}

/// `text`, the manifest of a workspace root, with `member` added to
/// `workspace.members`; `None` when the text is not written in a way this
/// knows how to change.
fn with_member(text: &str, member: &str) -> Option<String> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let (from, to) = section(&lines, "workspace")?;
    let offset = |line: usize| -> usize { lines[..line].iter().map(|line| line.len()).sum() };
    let entry = quoted(member);
    let key_line = (from..to).find(|&index| {
        lines[index]
            .trim_start()
            .strip_prefix("members")
            .is_some_and(|rest| rest.trim_start().starts_with('='))
    });
    let Some(key_line) = key_line else {
        // No `members` yet: after the last key of the table.
        let last = (from..to)
            .rev()
            .find(|&index| !lines[index].trim().is_empty());
        let at = offset(last.map_or(from, |last| last + 1));
        let mut out = text[..at].to_string();
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format!("members = [{entry}]\n"));
        out.push_str(&text[at..]);
        return Some(out);
    };
    // The array: from its `[` to the `]` that closes it, strings and
    // comments stepped over; the new member goes after the last element.
    let start = offset(key_line) + lines[key_line].find('[')?;
    let bytes = text.as_bytes();
    let mut last_element = None;
    let mut index = start + 1;
    let close = loop {
        match *bytes.get(index)? {
            b']' => break index,
            quote @ (b'"' | b'\'') => {
                index += 1;
                while *bytes.get(index)? != quote {
                    if bytes[index] == b'\\' && quote == b'"' {
                        index += 1;
                    }
                    index += 1;
                }
                last_element = Some(index + 1);
            }
            b'#' => {
                while *bytes.get(index)? != b'\n' {
                    index += 1;
                }
            }
            _ => {}
        }
        index += 1;
    };
    let (at, added) = match last_element {
        Some(at) => (at, format!(", {entry}")),
        None => (start + 1, entry),
    };
    debug_assert!(at <= close);
    Some(format!("{}{added}{}", &text[..at], &text[at..]))
}

/// The workspace a package in `dir` would be part of: the manifest of the
/// nearest directory above that has a `[workspace]` table, with its text.
fn workspace_above(dir: &Path) -> Option<(PathBuf, String, Table)> {
    for above in dir.ancestors().skip(1) {
        let path = above.join("Cargo.toml");
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(table) = text.parse::<Table>() else {
            return None;
        };
        if table.get("workspace").is_some_and(toml::Value::is_table) {
            return Some((path, text, table));
        }
    }
    None
}

/// `.gitignore` for a new package, after what the file holds already.
fn gitignore(existing: Option<&str>) -> String {
    let item = "/target";
    let Some(existing) = existing else {
        return format!("{item}\n");
    };
    let mut out = existing.to_string();
    let have = existing.lines().any(|line| line.trim() == item);
    out.push_str("\n\n# Added by cargo\n");
    if have {
        out.push_str("#\n# already existing elements were commented out\n");
    }
    out.push('\n');
    out.push_str(&format!("{}{item}\n", if have { "#" } else { "" }));
    out
}

/// The sources `ship init` finds: the program's and the library's, each
/// relative to the directory.
fn existing_sources(dir: &Path, name: &str) -> Result<(Option<String>, Option<String>), Failure> {
    let named = format!("{name}.rs");
    let bins: Vec<String> = [
        "src/main.rs".to_string(),
        "main.rs".to_string(),
        format!("src/{named}"),
        named,
    ]
    .into_iter()
    .filter(|path| dir.join(path).is_file())
    .collect();
    let lib = ["src/lib.rs", "lib.rs"]
        .into_iter()
        .find(|path| dir.join(path).is_file());
    if bins.len() > 1 {
        return Err(Failure::new(format!(
            "multiple possible binary sources found:\n  {}\ncannot automatically generate \
             Cargo.toml as the main target would be ambiguous",
            bins.join("\n  ")
        )));
    }
    Ok((bins.into_iter().next(), lib.map(str::to_string)))
}

/// Writes `text` to the new file `path`, with its directory.
fn write(path: &Path, text: &str) -> Result<(), Failure> {
    let fail = |e: std::io::Error| format!("failed to write `{}`: {e}", path.display());
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(fail)?;
    }
    fs::write(path, text).map_err(fail)?;
    Ok(())
}

/// `ship new`, and `ship init` with `init`.
pub fn new(session: &mut Session, args: &NewArgs, init: bool) -> Outcome {
    let command = if init { "init" } else { "new" };
    if args.bin && args.lib {
        return Err(Failure::new("can't specify both lib and binary outputs"));
    }
    let bin = !args.lib;
    let edition = args.edition.as_deref().unwrap_or(DEFAULT_EDITION);
    if !EDITIONS.contains(&edition) {
        return Err(Failure {
            message: Some(format!(
                "invalid value '{edition}' for '--edition <YEAR>'\n  [possible values: {}]\n\n\
                 For more information, try '--help'.",
                EDITIONS.join(", ")
            )),
            code: 1,
        });
    }
    let cwd = session.ctx.cwd.clone();
    let dir = match (&args.path, init) {
        (Some(path), _) => cwd.join(path),
        (None, true) => cwd.clone(),
        (None, false) => {
            return Err(Failure {
                message: Some(
                    "the following required arguments were not provided:\n  <PATH>\n\n\
                     Usage: ship new <PATH>\n\nFor more information, try '--help'."
                        .to_string(),
                ),
                code: 1,
            });
        }
    };
    // The name: `--name`, or the directory's.
    let dir_name = || -> Result<String, Failure> {
        let whole = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        let name = whole.file_name().or(dir.file_name()).ok_or_else(|| {
            Failure::new(format!(
                "cannot auto-detect package name from path {:?} ; use --name to override",
                dir.as_os_str()
            ))
        })?;
        name.to_str().map(str::to_string).ok_or_else(|| {
            Failure::new(format!(
                "cannot create package with a non-unicode name: {name:?}"
            ))
        })
    };
    let name = match &args.name {
        Some(name) => name.clone(),
        None => dir_name()?,
    };
    // The sources: those that are there (`init`), or cargo's first ones.
    let (bin_source, lib_source) = match init {
        true => existing_sources(&dir, &name)?,
        false => (None, None),
    };
    let kind = if bin {
        "binary (application)"
    } else {
        "library"
    };
    if init {
        session
            .shell
            .status("Creating", format_args!("{kind} package"));
    } else {
        session
            .shell
            .status("Creating", format_args!("{kind} `{name}` package"));
    }
    if init {
        if dir.join("Cargo.toml").exists() {
            return Err(Failure::new(
                "`ship init` cannot be run on existing Cargo packages\n\
                 help: use `ship new` to create a package in a new subdirectory",
            ));
        }
    } else if fs::symlink_metadata(&dir).is_ok() {
        return Err(Failure::new(format!(
            "destination `{}` already exists\n\nUse `ship init` to initialize the directory",
            dir.display()
        )));
    }
    let warnings = check_name(&name, args.name.is_none(), bin)?;
    for warning in warnings {
        session.shell.warning(warning);
    }

    // The version control: asked for, configured, or git where there is
    // no repository yet.
    let configured = session.ctx.cfg.cargo_str("cargo-new.vcs");
    let in_repository = || {
        dir.ancestors()
            .skip(1)
            .any(|above| above.join(".git").exists())
    };
    let git = match args.vcs.as_deref().or(configured.as_deref()) {
        Some("git") => true,
        Some("none") => false,
        Some(other) => {
            return Err(Failure::new(format!(
                "`--vcs {other}` is not supported yet: `git` and `none` are"
            )));
        }
        None => dir.join(".git").exists() || !in_repository(),
    };

    let found_any = bin_source.is_some() || lib_source.is_some();

    // The manifest, with what the workspace above gives.
    let workspace = workspace_above(&dir);
    let inherited = match &workspace {
        Some((_, text, table)) => inherited_keys(text, table),
        None => Vec::new(),
    };
    let mut manifest = format!("[package]\nname = {}\n", quoted(&name));
    for (key, value) in [("version", "0.1.0"), ("edition", edition)] {
        if !inherited.iter().any(|have| have == key) {
            manifest.push_str(&format!("{key} = {}\n", quoted(value)));
        }
    }
    for key in &inherited {
        manifest.push_str(&format!("{key}.workspace = true\n"));
    }
    manifest.push_str("\n[dependencies]\n");
    if let Some(path) = bin_source.as_deref().filter(|path| *path != "src/main.rs") {
        manifest.push_str(&format!(
            "\n[[bin]]\nname = {}\npath = {}\n",
            quoted(&name),
            quoted(path)
        ));
    }
    if let Some(path) = lib_source.as_deref().filter(|path| *path != "src/lib.rs") {
        manifest.push_str(&format!("\n[lib]\npath = {}\n", quoted(path)));
    }

    let failed = |failure: Failure| {
        let what = failure.message.unwrap_or_default();
        Failure::new(format!(
            "failed to create package `{name}` at `{}`\n\nCaused by:\n  {what}",
            dir.display()
        ))
    };
    fs::create_dir_all(&dir)
        .map_err(|e| failed(Failure::new(format!("failed to create the directory: {e}"))))?;
    if git {
        if !dir.join(".git").exists() {
            init_repository(&dir).map_err(failed)?;
        }
        let ignore = dir.join(".gitignore");
        let existing = fs::read_to_string(&ignore).ok();
        write(&ignore, &gitignore(existing.as_deref())).map_err(failed)?;
    }
    if !found_any {
        let (path, text) = match bin {
            true => ("src/main.rs", MAIN_RS),
            false => ("src/lib.rs", LIB_RS),
        };
        write(&dir.join(path), text).map_err(failed)?;
    }
    write(&dir.join("Cargo.toml"), &manifest).map_err(failed)?;

    // Into the workspace, unless it has the package already or does not
    // want it.
    if let Some((path, text, table)) = &workspace {
        let root = path.parent().unwrap_or(Path::new(""));
        let whole = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        let root_whole = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        if let Ok(relative) = whole.strip_prefix(&root_whole) {
            let relative = relative.to_string_lossy().replace('\\', "/");
            let patterns = |key: &str| -> Vec<String> {
                let list = table
                    .get("workspace")
                    .and_then(|workspace| workspace.get(key));
                let items = list.and_then(toml::Value::as_array).into_iter().flatten();
                items
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect()
            };
            let listed = patterns("members")
                .iter()
                .chain(&patterns("exclude"))
                .any(|pattern| glob_matches(pattern, &relative));
            if !listed {
                match with_member(text, &relative) {
                    Some(changed) => {
                        session.shell.status(
                            "Adding",
                            format_args!(
                                "`{}` as member of workspace at `{}`",
                                whole.file_name().unwrap_or_default().to_string_lossy(),
                                root.display()
                            ),
                        );
                        write(path, &changed)?;
                    }
                    None => session.shell.warning(format_args!(
                        "`ship {command}` could not add `{relative}` to `workspace.members` of \
                         `{}`: add it there",
                        path.display()
                    )),
                }
            }
        }
    }
    session.shell.note(
        "see more `Cargo.toml` keys and their definitions at \
         https://doc.rust-lang.org/cargo/reference/manifest.html",
    );
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        let error =
            |name: &str, bin: bool| check_name(name, true, bin).unwrap_err().message.unwrap();
        assert!(error("1bad", true).starts_with(
            "invalid character `1` in package name: `1bad`, the name cannot start with a digit\n\
             note: the directory name is used as the package name\n\
             help: to override the package name, pass `--name <pkgname>`\n\
             help: to name the binary \"1bad\", use a valid package name"
        ));
        assert_eq!(
            error("a b", true),
            "invalid character ` ` in package name: `a b`, characters must be Unicode XID \
             characters (numbers, `-`, `_`, or most letters)\n\
             note: the directory name is used as the package name\n\
             help: to override the package name, pass `--name <pkgname>`"
        );
        assert!(
            error("fn", false).starts_with("invalid package name `fn`: it is a Rust keyword\n")
        );
        assert!(error("test", true).contains("it conflicts with Rust's built-in test library"));
        assert!(error("deps", true).contains("it conflicts with cargo's build directory names"));
        assert!(error("-x", true).contains("the first character must be a Unicode XID start"));
        assert_eq!(
            check_name("", false, true).unwrap_err().message.unwrap(),
            "package name cannot be empty"
        );
        let warnings = |name: &str, bin: bool| check_name(name, false, bin).unwrap();
        assert!(warnings("a-b_c1", true).is_empty() && warnings("_", true).is_empty());
        assert_eq!(
            warnings("Upper", true),
            [
                "package name `Upper` is not snake_case or kebab-case which is recommended for \
              package names, consider `upper`"
            ]
        );
        // Outside ASCII: what cargo takes, with its warning.
        for name in ["héllo", "日本", "a·b", "ªb", "a٣", "ⅷ", "e\u{301}"] {
            assert!(warnings(name, true)[0].contains("contains non-ASCII characters"));
        }
        assert!(error("x²", true).contains("characters must be Unicode XID characters"));
        for name in ["٣abc", "\u{301}e", "·a"] {
            assert!(error(name, true).contains("must be a Unicode XID start character"));
        }
        assert!(warnings("build", false)[0].contains("will not support binary executables"));
        assert!(warnings("core", true)[0].contains("may be confused with the package"));
        if cfg!(not(windows)) {
            assert!(warnings("con", true)[0].contains("is a reserved Windows filename"));
        }
    }

    #[test]
    fn workspace_members() {
        // As cargo 1.101 leaves each of these.
        assert_eq!(
            with_member("[workspace]\nresolver = \"3\"\nmembers = [\"m1\"]\n", "m2").unwrap(),
            "[workspace]\nresolver = \"3\"\nmembers = [\"m1\", \"m2\"]\n"
        );
        assert_eq!(
            with_member(
                "[workspace]\nmembers = [\n    \"m0\",\n]\n\n[workspace.package]\n",
                "m1"
            )
            .unwrap(),
            "[workspace]\nmembers = [\n    \"m0\", \"m1\",\n]\n\n[workspace.package]\n"
        );
        assert_eq!(
            with_member("[workspace]\nmembers = []\n", "deep/m1").unwrap(),
            "[workspace]\nmembers = [\"deep/m1\"]\n"
        );
        assert_eq!(
            with_member(
                "[workspace]\nresolver = \"3\"\n\n[workspace.package]\nedition = \"2021\"\n",
                "w1"
            )
            .unwrap(),
            "[workspace]\nresolver = \"3\"\nmembers = [\"w1\"]\n\n[workspace.package]\nedition = \"2021\"\n"
        );
        assert_eq!(
            with_member("[package]\nname = \"root\"\n\n[workspace]\n", "m2").unwrap(),
            "[package]\nname = \"root\"\n\n[workspace]\nmembers = [\"m2\"]\n"
        );
        assert_eq!(with_member("workspace.members = []\n", "x"), None);

        assert!(glob_matches("crates/*", "crates/c1") && glob_matches("./m1/", "m1"));
        assert!(!glob_matches("crates/*", "crates/a/b") && !glob_matches("m1", "m2"));

        let text = "[workspace]\n[workspace.package]\nlicense = \"MIT\"\nauthors = [\"a\"]\nrust-version = \"1.80\"\n";
        let table: Table = text.parse().unwrap();
        assert_eq!(
            inherited_keys(text, &table),
            ["license", "authors", "rust-version"]
        );
    }

    #[test]
    fn ignore_file() {
        assert_eq!(gitignore(None), "/target\n");
        assert_eq!(
            gitignore(Some("foo\n")),
            "foo\n\n\n# Added by cargo\n\n/target\n"
        );
        assert_eq!(
            gitignore(Some("/target\nfoo")),
            "/target\nfoo\n\n# Added by cargo\n#\n# already existing elements were commented \
             out\n\n#/target\n"
        );
    }

    #[test]
    fn the_branch_of_gits_configuration() {
        let value = |text: &str| git_config_value(text, "init", "defaultbranch");
        assert_eq!(
            value("[init]\n\tdefaultBranch = trunk\n").as_deref(),
            Some("trunk")
        );
        assert_eq!(
            value("[user]\nname = x\n[INIT] defaultbranch=\"a b\" # no\n[core]\nx = 1\n")
                .as_deref(),
            Some("a b")
        );
        // The last one wins; another section's key is not this one.
        let text = "[init]\ndefaultBranch = one\n[init \"x\"]\ndefaultBranch = no\n\
                    [init]\n; defaultBranch = no\ndefaultBranch = two ; yes\n";
        assert_eq!(value(text).as_deref(), Some("two"));
        assert_eq!(value("[core]\ndefaultBranch = x\n"), None);
        assert!(is_branch_name("main") && is_branch_name("feature/x-1"));
        for bad in ["", "a b", "-x", "a..b", "x.lock", "a/", "HEAD", "a:b"] {
            assert!(!is_branch_name(bad), "{bad}");
        }
    }
}
