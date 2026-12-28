//! `ship fix` and `ship clippy --fix`: apply the fixes the compiler (or
//! clippy) suggests.
//!
//! The command is a `ship check` of the selected packages, of the same
//! targets (the library and the programs unless others are named, as
//! cargo 1.101 does: `--all-targets` reaches the tests too), whose
//! diagnostics are read instead of shown. The suggestions the compiler marks `MachineApplicable` are
//! written into the source files, and the check is run again on what
//! changed: a fix may uncover another one. This goes on until nothing
//! more applies, four times at most, as in cargo. Then the files are said
//! (`Fixed src/lib.rs (2 fixes)`) and a last check shows what is left.
//!
//! The rules are cargo's (which takes them from `rustfix`):
//!
//! - a suggestion is the replacements of every `help` below one
//!   diagnostic, and is applied whole or not at all: all of them must be
//!   in one file, and none may touch what another suggestion already
//!   replaced. A suggestion that says exactly what another said is the
//!   same fix and is counted once;
//! - only the packages the command selects are fixed, never their
//!   dependencies;
//! - a crate that does not compile is left alone, unless `--broken-code`;
//! - a crate that compiled before its fixes and no longer does afterwards
//!   gets its files back as they were, with cargo's message (`errors
//!   present after applying fixes to crate ...`) and the diagnostics of
//!   before the fixes; the command still succeeds. With `--broken-code`
//!   the files stay as fixed;
//! - nothing is touched when the working directory has uncommitted
//!   changes, or is in no git repository: `--allow-dirty`,
//!   `--allow-staged` and `--allow-no-vcs` say otherwise.
//!
//! `--edition` fixes what the lints that prepare the code for the next
//! edition find, and nothing else (`--cap-lints=allow --force-warn
//! rust-2024-compatibility`), `--edition-idioms` adds the lints of
//! the idioms of the 2018 edition, as cargo does; the `edition` of the
//! manifest is for the user to change afterwards, as with cargo.
//!
//! # What differs from cargo
//!
//! - Cargo fixes while it compiles, crate by crate, through a compiler
//!   proxy; here the whole check is run again after each round of fixes,
//!   which only compiles what the fixes changed. The files end up the
//!   same. The `Fixed` lines come sorted by file, one per file, where
//!   cargo may print two for a file that two targets share.
//! - `--edition` does not rewrite the manifest for the next edition
//!   (cargo renames the keys the 2024 edition no longer reads, such as
//!   `dev_dependencies`, and says `Fixed Cargo.toml`): the selected
//!   packages must all be on the same edition. The `Migrating` line is
//!   said of each manifest, not of each source file as well. Neither
//!   cargo nor `ship` changes `edition` in the manifest: that is left to
//!   do by hand once the migration is done.
//! - With `--broken-code`, fixes that break a crate are kept and the last
//!   check shows the errors of the files as they now are, and fails;
//!   cargo keeps them too, but shows the diagnostics of before the fixes
//!   and succeeds.
//! - Only git is looked for as version control.

use super::compile::{self, Capture, Lower, Prepared};
use super::select::{self, Roots};
use super::{Failure, Outcome, Session};
use crate::build::{self, Intent};
use crate::cli::{BuildArgs, FixArgs, FixOptions};
use crate::json;
use crate::manifest::Edition;
use crate::rustc::diag::Diagnostic;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// How many times fixes are applied before the last check.
const ROUNDS: usize = 4;

/// One piece of text to put in place of a range of a file.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Replacement {
    /// The file, as the compiler names it.
    pub file: String,
    /// The first byte to replace.
    pub start: usize,
    /// The byte after the last to replace; `start` for an insertion.
    pub end: usize,
    /// What to put there.
    pub text: String,
}

/// What a diagnostic suggests: every replacement below it that can be
/// applied without looking.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Suggestion {
    /// The replacements, in the order the compiler gave them.
    pub replacements: Vec<Replacement>,
}

impl Suggestion {
    /// The suggestion of `diagnostic`: the `MachineApplicable` spans of
    /// its children. `None` when it has none.
    pub fn of(diagnostic: &Diagnostic) -> Option<Suggestion> {
        let mut replacements = Vec::new();
        for child in &diagnostic.children {
            for span in &child.spans {
                if span.suggestion_applicability.as_deref() != Some("MachineApplicable") {
                    continue;
                }
                let Some(text) = &span.suggested_replacement else {
                    continue;
                };
                replacements.push(Replacement {
                    file: span.file_name.clone(),
                    start: span.byte_start,
                    end: span.byte_end,
                    text: text.clone(),
                });
            }
        }
        (!replacements.is_empty()).then_some(Suggestion { replacements })
    }

    /// The one file the suggestion changes; `None` when it changes
    /// several, which is not done.
    pub fn file(&self) -> Option<&str> {
        let first = self.replacements.first()?;
        self.replacements
            .iter()
            .all(|r| r.file == first.file)
            .then_some(first.file.as_str())
    }
}

/// Why a replacement was not made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// The same range already has the same replacement.
    Identical,
    /// The range touches what was replaced already, or is not in the
    /// file.
    Conflict,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    /// As in the file.
    Initial,
    /// Replaced by this text.
    Replaced(String),
    /// Text put between two bytes of the file.
    Inserted(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Part {
    start: usize,
    end: usize,
    state: State,
}

/// The text of a file with the replacements made so far: `rustfix`'s
/// model, where the file is a run of parts, each as it was, replaced or
/// inserted, and a replacement must fall inside one part that is still as
/// it was.
#[derive(Debug, Clone)]
pub struct Fixer<'a> {
    original: &'a [u8],
    parts: Vec<Part>,
}

impl<'a> Fixer<'a> {
    /// The text `original`, unchanged.
    pub fn new(original: &'a [u8]) -> Fixer<'a> {
        Fixer {
            original,
            parts: vec![Part {
                start: 0,
                end: original.len(),
                state: State::Initial,
            }],
        }
    }

    /// Puts `text` in place of the bytes `start..end` of the original.
    pub fn replace(&mut self, start: usize, end: usize, text: &str) -> Result<(), Refused> {
        if start > end || end > self.original.len() {
            return Err(Refused::Conflict);
        }
        // The first part that is of the file and holds the range. Several
        // insertions at one place each go before the earlier ones.
        let index = self
            .parts
            .iter()
            .position(|part| {
                !matches!(part.state, State::Inserted(_)) && part.start <= start && part.end >= end
            })
            .ok_or(Refused::Conflict)?;
        let part = &self.parts[index];
        match &part.state {
            State::Initial => {}
            State::Replaced(already)
                if part.start == start && part.end == end && already == text =>
            {
                return Err(Refused::Identical);
            }
            _ => return Err(Refused::Conflict),
        }
        let (before, after) = (part.start, part.end);
        let mut parts = Vec::with_capacity(3);
        if start > before {
            parts.push(Part {
                start: before,
                end: start,
                state: State::Initial,
            });
        }
        parts.push(Part {
            start,
            end,
            state: if start == end {
                State::Inserted(text.to_string())
            } else {
                State::Replaced(text.to_string())
            },
        });
        if end < after {
            parts.push(Part {
                start: end,
                end: after,
                state: State::Initial,
            });
        }
        self.parts.splice(index..=index, parts);
        Ok(())
    }

    /// Makes every replacement of `suggestion`, or none of them.
    pub fn apply(&mut self, suggestion: &Suggestion) -> Result<(), Refused> {
        let saved = self.parts.clone();
        for replacement in &suggestion.replacements {
            if let Err(refused) =
                self.replace(replacement.start, replacement.end, &replacement.text)
            {
                self.parts = saved;
                return Err(refused);
            }
        }
        Ok(())
    }

    /// The text with the replacements made.
    pub fn finish(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.original.len());
        for part in &self.parts {
            match &part.state {
                State::Initial => out.extend_from_slice(&self.original[part.start..part.end]),
                State::Replaced(text) | State::Inserted(text) => {
                    out.extend_from_slice(text.as_bytes())
                }
            }
        }
        out
    }
}

/// A crate, as far as fixing goes: the package and the target of a
/// compiler message.
type Crate = (String, String, String);

/// A diagnostic of a build, with the crate it is about.
struct Message {
    of: Crate,
    diagnostic: Diagnostic,
}

/// The diagnostics among the JSON messages of a build that are about the
/// packages `ids`.
fn messages(lines: &[String], ids: &[String]) -> Vec<Message> {
    let mut found = Vec::new();
    for line in lines {
        let Ok(value) = json::parse(line) else {
            continue;
        };
        if value.str("reason") != Some("compiler-message") {
            continue;
        }
        let Some(package) = value.str("package_id") else {
            continue;
        };
        if !ids.iter().any(|id| id == package) {
            continue;
        }
        let Some(target) = value.get("target") else {
            continue;
        };
        let name = target.str("name").unwrap_or_default().to_string();
        let kinds: Vec<&str> = target
            .get("kind")
            .and_then(json::Value::as_array)
            .unwrap_or(&[])
            .iter()
            .filter_map(json::Value::as_str)
            .collect();
        let Some(diagnostic) = value.get("message").and_then(Diagnostic::from_json) else {
            continue;
        };
        found.push(Message {
            of: (package.to_string(), name, kinds.join(",")),
            diagnostic,
        });
    }
    found
}

/// A file that was fixed.
struct Fixed {
    /// Where it is.
    path: PathBuf,
    /// Its text before the command touched it.
    original: Vec<u8>,
    /// How many fixes were applied to it.
    fixes: usize,
    /// The crates whose diagnostics asked for them.
    crates: HashSet<Crate>,
}

/// Refuses to touch files that version control could not bring back, as
/// `cargo fix` does: `dir`, the directory the command is run in, must be
/// in a git repository without uncommitted changes, unless `options` say
/// otherwise. To be asked before anything is written (the lock file).
pub fn check_vcs(dir: &Path, options: &FixOptions) -> Result<(), Failure> {
    if options.allow_no_vcs {
        return Ok(());
    }
    let Ok(repo) = puregit::Repository::open(dir) else {
        return Err(Failure::new(
            "no VCS found for this package and `ship fix` can potentially perform destructive \
             changes; if you'd like to suppress this error pass `--allow-no-vcs`",
        ));
    };
    if options.allow_dirty || repo.work_tree().is_none() {
        return Ok(());
    }
    let status = puregit::status::status(&repo).map_err(|e| {
        Failure::new(format!(
            "cannot tell whether the working directory has uncommitted changes ({e}); pass \
             `--allow-dirty` to fix anyway"
        ))
    })?;
    let name = |path: &[u8]| String::from_utf8_lossy(path).into_owned();
    let mut dirty: BTreeSet<String> = status.unstaged.iter().map(|(p, _)| name(p)).collect();
    dirty.extend(status.untracked.iter().map(|p| name(p)));
    let staged: BTreeSet<String> = if options.allow_staged {
        BTreeSet::new()
    } else {
        status.staged.iter().map(|(p, _)| name(p)).collect()
    };
    if dirty.is_empty() && staged.is_empty() {
        return Ok(());
    }
    let mut files = String::new();
    for file in &dirty {
        files.push_str(&format!("  * {file} (dirty)\n"));
    }
    for file in &staged {
        files.push_str(&format!("  * {file} (staged)\n"));
    }
    Err(Failure::new(format!(
        "the working directory of this package has uncommitted changes, and `ship fix` can \
         potentially perform destructive changes; if you'd like to suppress this error pass \
         `--allow-dirty`, or commit the changes to these files:\n\n{files}\n"
    )))
}

/// The lints `--edition` and `--edition-idioms` add for the selected
/// packages, said as cargo says the migration.
fn edition_args(
    session: &mut Session,
    prepared: &Prepared,
    options: &FixOptions,
) -> Result<Vec<String>, Failure> {
    let mut args = Vec::new();
    if !options.edition && !options.edition_idioms {
        return Ok(args);
    }
    let members = &prepared.packages.members;
    let editions: BTreeSet<&'static str> = members
        .iter()
        .flat_map(|member| member.manifest.targets.iter())
        .map(|target| target.edition.as_str())
        .collect();
    let mut editions = editions.into_iter();
    let (Some(edition), None) = (editions.next(), editions.next()) else {
        return Err(Failure::new(
            "`--edition` and `--edition-idioms` for packages or targets on several editions \
             at once are not supported yet: select the packages of one edition with `-p`",
        ));
    };
    if options.edition {
        let next = match Edition::parse(edition) {
            Some(Edition::E2015) => Some("2018"),
            Some(Edition::E2018) => Some("2021"),
            Some(Edition::E2021) => Some("2024"),
            _ => None,
        };
        for member in members {
            let name = &member.id.name;
            match next {
                Some(next) => {
                    let manifest = &member.manifest.manifest_path;
                    let shown = manifest
                        .strip_prefix(&session.ctx.cwd)
                        .unwrap_or(manifest)
                        .display();
                    session.shell.status(
                        "Migrating",
                        format_args!("{shown} from {edition} edition to {next}"),
                    );
                }
                None => session.shell.note(format_args!(
                    "`{name}` is already on the latest edition ({edition}), unable to migrate \
                     further"
                )),
            }
        }
        if let Some(next) = next {
            // The lints of the migration and no other, as in cargo: a fix
            // of another lint that fails to apply would stop it.
            args.push("--cap-lints=allow".to_string());
            args.push("--force-warn".to_string());
            args.push(format!("rust-{next}-compatibility"));
        }
    }
    // As in cargo, 2018 is the one edition with a lint group of idioms.
    if options.edition_idioms && edition == "2018" {
        args.push("-Wrust-2018-idioms".to_string());
    }
    Ok(args)
}

/// The files a rendered diagnostic points at: its ` --> file:line:column`
/// lines.
fn pointed_at(rendered: &str) -> Vec<String> {
    crate::rustc::diag::strip_ansi(rendered)
        .lines()
        .filter_map(|line| line.trim().strip_prefix("--> "))
        .filter_map(|place| {
            let mut parts = place.rsplitn(3, ':');
            let numbers = [parts.next()?, parts.next()?];
            let file = parts.next()?;
            numbers
                .iter()
                .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                .then(|| file.to_string())
        })
        .collect()
}

/// The message of cargo for fixes that broke a crate: `files` are the ones
/// the compiler's errors are in, `errors` everything the compiler said, as
/// it rendered it.
fn failure_text(name: &str, files: &[String], errors: &[String]) -> String {
    let mut text = format!(
        "errors present after applying fixes to crate `{}`\n",
        name.replace('-', "_")
    );
    for file in files {
        text.push_str(&format!(" --> {file}\n"));
    }
    // One cause, its lines below one another (also the empty ones, as
    // cargo's renderer leaves them).
    let cause = errors.join("\n");
    let cause = cause.trim_end().replace('\n', "\n           ");
    text.push_str(&format!("  = cause: {cause}"));
    text
}

/// Says that the fixes of a crate broke it, as cargo does.
fn report_failure(session: &mut Session, name: &str, files: &[String], errors: &[String]) {
    session.shell.error(failure_text(name, files, errors));
    session.shell.help(
        "to report this as a bug, open an issue at https://github.com/rust-lang/rust/issues, \
         quoting the full output of this command",
    );
    session
        .shell
        .help("to possibly apply more fixes, pass in the `--broken-code` flag");
    session.shell.note("original diagnostics will follow:");
}

/// `ship fix`.
pub fn fix(session: &mut Session, args: &FixArgs) -> Outcome {
    check_vcs(&session.ctx.cwd, &args.fix)?;
    let prepared = compile::prepare(session, &args.build, Intent::Check)?;
    run(session, prepared, &args.build, &args.fix)
}

/// Fixes what the check of `prepared` suggests: `ship fix`, and `ship
/// clippy --fix` once the driver is in place. [`check_vcs`] comes first.
pub fn run(
    session: &mut Session,
    mut prepared: Prepared,
    build_args: &BuildArgs,
    options: &FixOptions,
) -> Outcome {
    prepared
        .primary_args
        .extend(edition_args(session, &prepared, options)?);
    let roots: Roots = select::targets(&prepared.packages, &build_args.targets, Intent::Check)?;
    let ids = compile::message_ids(&prepared);
    let root = prepared.ws.root_dir.clone();
    let color = session.shell.color();

    let mut fixed: BTreeMap<String, Fixed> = BTreeMap::new();
    // The crates whose fixes were taken back: not tried again.
    let mut given_up: HashSet<Crate> = HashSet::new();
    for round in 0..=ROUNDS {
        let capture = Capture {
            announce: round == 0,
            ..Capture::default()
        };
        let outcome = compile::build_captured(
            session,
            &prepared,
            build_args,
            roots.clone(),
            Lower::Everything,
            Some(&capture),
        )?;
        if outcome.status == build::Status::Interrupted {
            return Err(compile::failed(&outcome));
        }
        let lines = capture
            .lines
            .into_inner()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let found = messages(&lines, &ids);
        let broken: HashSet<&Crate> = found
            .iter()
            .filter(|message| message.diagnostic.is_error())
            .map(|message| &message.of)
            .collect();

        // The fixes that broke a crate are taken back.
        let mut reverted = false;
        if !options.broken_code {
            let culprits: Vec<&Crate> = broken
                .iter()
                .copied()
                .filter(|of| {
                    !given_up.contains(*of) && fixed.values().any(|f| f.crates.contains(*of))
                })
                .collect();
            for of in culprits {
                let files: Vec<String> = fixed
                    .iter()
                    .filter(|(_, file)| file.crates.contains(of))
                    .map(|(name, _)| name.clone())
                    .collect();
                for name in &files {
                    if let Some(file) = fixed.remove(name) {
                        std::fs::write(&file.path, &file.original).map_err(|e| {
                            Failure::new(format!("failed to write `{}`: {e}", file.path.display()))
                        })?;
                    }
                }
                // Everything the compiler said of the crate, and the files
                // it points at: what cargo takes from the compiler's output.
                let said: Vec<&Diagnostic> = found
                    .iter()
                    .filter(|message| message.of == *of)
                    .map(|message| &message.diagnostic)
                    .collect();
                let mut errors: Vec<String> = said.iter().map(|d| d.text(color)).collect();
                // The compiler's own count, which a build leaves out of
                // its messages, goes where the compiler puts it: before
                // its closing notes.
                let count = |n: usize, noun: &str| crate::ui::plural(n, noun);
                let failed = said.iter().filter(|d| d.is_error()).count();
                let warned = said.iter().filter(|d| d.is_warning()).count();
                let mut summary =
                    format!("error: aborting due to {}", count(failed, "previous error"));
                if warned > 0 {
                    summary.push_str(&format!("; {} emitted", count(warned, "warning")));
                }
                summary.push_str("\n\n");
                let at = said
                    .iter()
                    .position(|d| d.level == "failure-note")
                    .unwrap_or(errors.len());
                errors.insert(at, summary);
                let places: BTreeSet<String> =
                    errors.iter().flat_map(|text| pointed_at(text)).collect();
                let places: Vec<String> = places.into_iter().collect();
                report_failure(session, &of.1, &places, &errors);
                given_up.insert(of.clone());
                reverted = true;
            }
        }
        if round == ROUNDS {
            break;
        }

        // What is suggested, file by file, each suggestion once.
        let mut by_file: BTreeMap<String, Vec<(Suggestion, &Crate)>> = BTreeMap::new();
        let mut seen: HashSet<Suggestion> = HashSet::new();
        for message in &found {
            if given_up.contains(&message.of)
                || (broken.contains(&message.of) && !options.broken_code)
            {
                continue;
            }
            let Some(suggestion) = Suggestion::of(&message.diagnostic) else {
                continue;
            };
            let Some(file) = suggestion.file().map(str::to_string) else {
                continue;
            };
            if seen.insert(suggestion.clone()) {
                by_file
                    .entry(file)
                    .or_default()
                    .push((suggestion, &message.of));
            }
        }
        let mut changed = false;
        for (name, suggestions) in by_file {
            let path = root.join(&name);
            let Ok(text) = std::fs::read(&path) else {
                continue;
            };
            let mut fixer = Fixer::new(&text);
            let mut applied = 0;
            let mut crates = HashSet::new();
            for (suggestion, of) in suggestions.iter().rev() {
                if fixer.apply(suggestion).is_ok() {
                    applied += 1;
                    crates.insert((*of).clone());
                }
            }
            let new = fixer.finish();
            if applied == 0 || new == text {
                continue;
            }
            std::fs::write(&path, &new)
                .map_err(|e| Failure::new(format!("failed to write `{}`: {e}", path.display())))?;
            let entry = fixed.entry(name).or_insert_with(|| Fixed {
                path,
                original: text,
                fixes: 0,
                crates: HashSet::new(),
            });
            entry.fixes += applied;
            entry.crates.extend(crates);
            changed = true;
        }
        if !changed && !reverted {
            break;
        }
    }

    for (name, file) in &fixed {
        let noun = if file.fixes == 1 { "fix" } else { "fixes" };
        session
            .shell
            .status("Fixed", format_args!("{name} ({} {noun})", file.fixes));
    }
    // What is left, shown as a check shows it.
    let outcome = compile::build(session, &prepared, build_args, roots, Lower::Everything)?;
    match outcome.status {
        build::Status::Success => Ok(ExitCode::SUCCESS),
        _ => Err(compile::failed(&outcome)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Applies `suggestions`, all about one file whose text is `original`,
    /// the last one first as the command does. Returns the new text and
    /// how many were applied.
    fn apply_all(original: &[u8], suggestions: &[Suggestion]) -> (Vec<u8>, usize) {
        let mut fixer = Fixer::new(original);
        let mut applied = 0;
        for suggestion in suggestions.iter().rev() {
            if fixer.apply(suggestion).is_ok() {
                applied += 1;
            }
        }
        (fixer.finish(), applied)
    }

    fn replacement(start: usize, end: usize, text: &str) -> Replacement {
        Replacement {
            file: "src/lib.rs".to_string(),
            start,
            end,
            text: text.to_string(),
        }
    }

    fn suggestion(replacements: &[(usize, usize, &str)]) -> Suggestion {
        Suggestion {
            replacements: replacements
                .iter()
                .map(|(start, end, text)| replacement(*start, *end, text))
                .collect(),
        }
    }

    fn fixed(text: &str, suggestions: &[Suggestion]) -> (String, usize) {
        let (out, applied) = apply_all(text.as_bytes(), suggestions);
        (String::from_utf8(out).unwrap(), applied)
    }

    #[test]
    fn replacements_and_insertions() {
        let text = "let x = 1; return x;";
        //          01234567890123456789
        assert_eq!(fixed(text, &[]), (text.to_string(), 0));
        assert_eq!(
            fixed(text, &[suggestion(&[(4, 5, "_x")])]),
            ("let _x = 1; return x;".to_string(), 1)
        );
        // Two that do not touch, and one that removes.
        assert_eq!(
            fixed(
                text,
                &[suggestion(&[(4, 5, "y")]), suggestion(&[(11, 18, "")]),]
            ),
            ("let y = 1; x;".to_string(), 2)
        );
        // Next to each other is not touching.
        assert_eq!(
            fixed(
                text,
                &[suggestion(&[(0, 3, "LET")]), suggestion(&[(3, 4, "_")])]
            ),
            ("LET_x = 1; return x;".to_string(), 2)
        );
        // Insertions at one place come out in the order they were given,
        // and before a replacement that starts there.
        assert_eq!(
            fixed(
                text,
                &[
                    suggestion(&[(4, 4, "a")]),
                    suggestion(&[(4, 4, "b")]),
                    suggestion(&[(4, 5, "X")]),
                ]
            ),
            ("let abX = 1; return x;".to_string(), 3)
        );
        // At both ends of the file, and outside of it.
        assert_eq!(
            fixed(
                text,
                &[
                    suggestion(&[(0, 0, "{ ")]),
                    suggestion(&[(20, 20, " }")]),
                    suggestion(&[(20, 21, "?")]),
                    suggestion(&[(5, 4, "?")]),
                ]
            ),
            ("{ let x = 1; return x; }".to_string(), 2)
        );
        assert_eq!(fixed("", &[suggestion(&[(0, 0, "x")])]).0, "x");
    }

    #[test]
    fn overlapping_suggestions() {
        let text = "use a::{b, c};";
        //          01234567890123
        // The last one given is applied first; what overlaps it is left
        // for the next round.
        assert_eq!(
            fixed(
                text,
                &[suggestion(&[(8, 11, "")]), suggestion(&[(0, 14, "")])]
            ),
            (String::new(), 1)
        );
        assert_eq!(
            fixed(
                text,
                &[suggestion(&[(0, 14, "")]), suggestion(&[(8, 11, "")])]
            ),
            ("use a::{c};".to_string(), 1)
        );
        // An insertion inside what was replaced, and a replacement around
        // an insertion.
        assert_eq!(
            fixed(
                text,
                &[suggestion(&[(9, 9, "x")]), suggestion(&[(8, 11, "")])]
            )
            .1,
            1
        );
        assert_eq!(
            fixed(
                text,
                &[suggestion(&[(8, 11, "")]), suggestion(&[(9, 9, "x")])]
            ),
            ("use a::{bx, c};".to_string(), 1)
        );
        // The same thing said twice is one fix: cargo's count.
        let mut fixer = Fixer::new(text.as_bytes());
        assert_eq!(fixer.replace(8, 9, "B"), Ok(()));
        assert_eq!(fixer.replace(8, 9, "B"), Err(Refused::Identical));
        assert_eq!(fixer.replace(8, 9, "C"), Err(Refused::Conflict));
        assert_eq!(fixer.replace(7, 10, "C"), Err(Refused::Conflict));
        assert_eq!(fixer.finish(), b"use a::{B, c};");
    }

    #[test]
    fn suggestions_are_applied_whole() {
        let text = "fn f(a: u8) -> u8 { return a; }";
        //          0123456789012345678901234567890
        // Two spans of one suggestion (`return a;` to `a`).
        let needless_return = suggestion(&[(20, 27, ""), (28, 29, "")]);
        assert_eq!(
            fixed(text, std::slice::from_ref(&needless_return)),
            ("fn f(a: u8) -> u8 { a }".to_string(), 1)
        );
        // Its second span is taken: the first is not made either.
        let other = suggestion(&[(27, 29, "b;")]);
        assert_eq!(
            fixed(text, &[needless_return.clone(), other.clone()]),
            ("fn f(a: u8) -> u8 { return b; }".to_string(), 1)
        );
        let mut fixer = Fixer::new(text.as_bytes());
        fixer.apply(&other).unwrap();
        assert_eq!(fixer.apply(&needless_return), Err(Refused::Conflict));
        assert_eq!(fixer.finish(), b"fn f(a: u8) -> u8 { return b; }");
        assert_eq!(fixer.apply(&suggestion(&[(3, 4, "g")])), Ok(()));
        assert_eq!(fixer.finish(), b"fn g(a: u8) -> u8 { return b; }");
    }

    #[test]
    fn suggestions_of_diagnostics() {
        let line = r#"{"reason":"compiler-message","package_id":"path+file:///ws/app#0.1.0","manifest_path":"/ws/app/Cargo.toml","target":{"kind":["lib"],"crate_types":["lib"],"name":"app","src_path":"/ws/app/src/lib.rs","edition":"2021","doc":true,"doctest":true,"test":true},"message":{"rendered":"warning: unused import","$message_type":"diagnostic","children":[{"children":[],"code":null,"level":"note","message":"`#[warn(unused_imports)]` on by default","rendered":null,"spans":[]},{"children":[],"code":null,"level":"help","message":"remove the whole `use` item","rendered":null,"spans":[{"byte_end":25,"byte_start":0,"column_end":1,"column_start":1,"expansion":null,"file_name":"app/src/lib.rs","is_primary":true,"label":null,"line_end":2,"line_start":1,"suggested_replacement":"","suggestion_applicability":"MachineApplicable","text":[]}]},{"children":[],"code":null,"level":"help","message":"or this","rendered":null,"spans":[{"byte_end":3,"byte_start":0,"column_end":1,"column_start":1,"expansion":null,"file_name":"app/src/lib.rs","is_primary":true,"label":null,"line_end":2,"line_start":1,"suggested_replacement":"pub use","suggestion_applicability":"MaybeIncorrect","text":[]}]}],"code":{"code":"unused_imports","explanation":null},"level":"warning","message":"unused import: `std::fmt`","spans":[]}}"#;
        let ids = vec!["path+file:///ws/app#0.1.0".to_string()];
        let found = messages(&[line.to_string(), "{}".to_string()], &ids);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].of.1, "app");
        assert_eq!(found[0].of.2, "lib");
        let suggestion = Suggestion::of(&found[0].diagnostic).unwrap();
        // Only what can be applied without looking.
        assert_eq!(
            suggestion.replacements,
            [Replacement {
                file: "app/src/lib.rs".to_string(),
                start: 0,
                end: 25,
                text: String::new(),
            }]
        );
        assert_eq!(suggestion.file(), Some("app/src/lib.rs"));
        // Another package's diagnostics are not for this command.
        assert!(messages(&[line.to_string()], &["other".to_string()]).is_empty());
        // Two files in one suggestion: not applied.
        let mut two = suggestion.clone();
        two.replacements.push(Replacement {
            file: "app/src/other.rs".to_string(),
            start: 0,
            end: 1,
            text: String::new(),
        });
        assert_eq!(two.file(), None);
    }
}
