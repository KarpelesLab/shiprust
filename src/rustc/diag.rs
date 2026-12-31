//! What the compiler writes on stderr when asked for JSON.
//!
//! The compiler is run with `--error-format=json` and
//! `--json=diagnostic-rendered-ansi,artifacts,future-incompat` (see
//! [`super::color::compiler_args`]). Each line of its stderr is then one
//! JSON object, told apart by `$message_type`:
//!
//! - `diagnostic`: a warning or an error, with the text to show in
//!   `rendered`;
//! - `artifact`: a file was written, which is how a build learns that the
//!   metadata is ready before the object code is;
//! - `future_incompat`: the warnings that will become errors, including the
//!   ones a dependency silenced;
//! - `unused_extern`: the `--extern` crates the run did not use, when asked
//!   for (`--json=unused-externs-silent`).
//!
//! Anything else on stderr (a procedural macro printing, the linker) is
//! passed through as it is.
//!
//! [`parse_line`] reads one line. [`UnitOutput`] is what a build keeps per
//! compiler run: it turns lines into [`Event`]s, counts, and records the
//! lines so that a later build that has nothing to recompile can show the
//! same warnings again ([`UnitOutput::replay`]). [`LineSplitter`] cuts the
//! bytes of a pipe into lines.
//!
//! Colour: the compiler is always asked for the coloured rendering, and the
//! escapes are removed when showing without colour ([`strip_ansi`]). That
//! way what is recorded serves both.

use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;

use crate::json::{self, Value};

/// A place in a source file a diagnostic points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    /// The file, as the compiler names it (relative to where it ran, or
    /// absolute).
    pub file_name: String,
    /// The first byte of the span in the file.
    pub byte_start: usize,
    /// The byte after the last of the span.
    pub byte_end: usize,
    /// The line of the first character, from 1.
    pub line_start: usize,
    /// The line of the last character.
    pub line_end: usize,
    /// The column of the first character, from 1.
    pub column_start: usize,
    /// The column after the last character.
    pub column_end: usize,
    /// Whether this is the place the diagnostic is about, not a secondary
    /// one.
    pub is_primary: bool,
    /// The text shown beside the span.
    pub label: Option<String>,
    /// What to put in place of the span to fix the problem.
    pub suggested_replacement: Option<String>,
    /// How sure the suggestion is: `MachineApplicable`, `MaybeIncorrect`,
    /// `HasPlaceholders` or `Unspecified`.
    pub suggestion_applicability: Option<String>,
}

/// A message of the compiler: a warning, an error, or a note below one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    /// `error`, `warning`, `note`, `help`, `failure-note`, or
    /// `error: internal compiler error`.
    pub level: String,
    /// The message, without the level.
    pub message: String,
    /// The error code (`E0308`) or lint name (`unused_variables`).
    pub code: Option<String>,
    /// The whole diagnostic as the compiler would print it; `None` for
    /// children, which are part of their parent's rendering.
    pub rendered: Option<String>,
    /// The places it points at.
    pub spans: Vec<Span>,
    /// The notes and suggestions below it.
    pub children: Vec<Diagnostic>,
}

impl Diagnostic {
    /// Reads a diagnostic object. `None` when it has no level or message.
    pub fn from_json(value: &Value) -> Option<Diagnostic> {
        let list = |name: &str| value.get(name).and_then(Value::as_array).unwrap_or(&[]);
        Some(Diagnostic {
            level: value.str("level")?.to_string(),
            message: value.str("message")?.to_string(),
            code: value
                .get("code")
                .and_then(|c| c.str("code"))
                .map(str::to_string),
            rendered: value.str("rendered").map(str::to_string),
            spans: list("spans").iter().filter_map(span_from_json).collect(),
            children: list("children")
                .iter()
                .filter_map(Diagnostic::from_json)
                .collect(),
        })
    }

    /// Whether this is a warning.
    pub fn is_warning(&self) -> bool {
        self.level == "warning"
    }

    /// Whether this is an error.
    pub fn is_error(&self) -> bool {
        self.level == "error"
    }

    /// Whether this is the compiler's own count at the end of a run
    /// (`aborting due to 2 previous errors`, `3 warnings emitted`), which a
    /// build replaces by its own summary.
    pub fn is_summary(&self) -> bool {
        self.message.starts_with("aborting due to")
            || self.message.ends_with("warning emitted")
            || self.message.ends_with("warnings emitted")
    }

    /// Whether the compiler offers a fix that can be applied without
    /// looking.
    pub fn is_fixable(&self) -> bool {
        self.spans
            .iter()
            .any(|s| s.suggestion_applicability.as_deref() == Some("MachineApplicable"))
            || self.children.iter().any(Diagnostic::is_fixable)
    }

    /// The place the diagnostic is about, if it has one.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn primary_span(&self) -> Option<&Span> {
        self.spans.iter().find(|s| s.is_primary)
    }

    /// The text to show: the compiler's rendering, without its colours
    /// unless `color`. It ends with the newlines the compiler puts after a
    /// diagnostic; write it as it is.
    pub fn text(&self, color: bool) -> String {
        match &self.rendered {
            Some(rendered) if color => rendered.clone(),
            Some(rendered) => strip_ansi(rendered),
            None => format!("{}: {}\n", self.level, self.message),
        }
    }
}

fn span_from_json(value: &Value) -> Option<Span> {
    let number = |name: &str| {
        value
            .get(name)
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(0)
    };
    let text = |name: &str| value.str(name).map(str::to_string);
    Some(Span {
        file_name: value.str("file_name")?.to_string(),
        byte_start: number("byte_start"),
        byte_end: number("byte_end"),
        line_start: number("line_start"),
        line_end: number("line_end"),
        column_start: number("column_start"),
        column_end: number("column_end"),
        is_primary: value
            .get("is_primary")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        label: text("label"),
        suggested_replacement: text("suggested_replacement"),
        suggestion_applicability: text("suggestion_applicability"),
    })
}

/// A file the compiler has finished writing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artifact {
    /// The file, as the compiler names it.
    pub path: PathBuf,
    /// What it is: `dep-info`, `metadata`, `link`, `obj`, `asm`, ...
    pub emit: String,
}

/// One line of the compiler's stderr.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    /// A warning, an error, or one of the compiler's closing remarks.
    Diagnostic(Diagnostic),
    /// A file was written.
    Artifact(Artifact),
    /// The diagnostics of a future-incompatibility report.
    FutureIncompat(Vec<Diagnostic>),
    /// The names of the `--extern` crates the run did not use; empty when
    /// it used them all.
    UnusedExterns(Vec<String>),
    /// A JSON message of a type `ship` does not use; this is its
    /// `$message_type`.
    Other(String),
    /// Not a message of the compiler: the line itself.
    Text(String),
}

/// Reads one line of the compiler's stderr, without its newline.
pub fn parse_line(line: &str) -> Message {
    let text = || Message::Text(line.to_string());
    if !line.trim_start().starts_with('{') {
        return text();
    }
    let Ok(value) = json::parse(line) else {
        return text();
    };
    // Compilers before 1.76 do not say what a message is; its members do.
    let kind = match value.str("$message_type") {
        Some(kind) => kind,
        None if value.get("rendered").is_some() => "diagnostic",
        None if value.get("artifact").is_some() => "artifact",
        None if value.get("future_incompat_report").is_some() => "future_incompat",
        None => return text(),
    };
    let message = match kind {
        "diagnostic" => Diagnostic::from_json(&value).map(Message::Diagnostic),
        "artifact" => value.str("artifact").map(|path| {
            Message::Artifact(Artifact {
                path: PathBuf::from(path),
                emit: value.str("emit").unwrap_or_default().to_string(),
            })
        }),
        "future_incompat" => value
            .get("future_incompat_report")
            .and_then(Value::as_array)
            .map(|items| {
                Message::FutureIncompat(
                    items
                        .iter()
                        .filter_map(|item| item.get("diagnostic"))
                        .filter_map(Diagnostic::from_json)
                        .collect(),
                )
            }),
        "unused_extern" => value
            .get("unused_extern_names")
            .and_then(Value::as_array)
            .map(|names| {
                Message::UnusedExterns(
                    names
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect(),
                )
            }),
        other => Some(Message::Other(other.to_string())),
    };
    message.unwrap_or_else(text)
}

/// Removes the terminal escape sequences from `text`: colours and styles
/// (`ESC [ ... m`), other control sequences, and hyperlinks (`ESC ] ...`).
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.next() {
            // Control sequence: parameters, then one final byte.
            Some('[') => {
                for c in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c) {
                        break;
                    }
                }
            }
            // Operating system command: up to BEL or `ESC \`.
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\u{7}' {
                        break;
                    }
                    if c == '\u{1b}' {
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                }
            }
            // Any other escape is two characters.
            Some(_) | None => {}
        }
    }
    out
}

/// Remembers the diagnostics shown during a build, so that the same one is
/// shown once: a library and its tests are two compiler runs over the same
/// source, and both report its warnings.
///
/// One for the whole build, shared by every unit.
#[derive(Debug, Default)]
pub struct Dedupe {
    seen: HashSet<u64>,
}

impl Dedupe {
    /// Nothing seen yet.
    pub fn new() -> Dedupe {
        Dedupe::default()
    }

    /// Whether `rendered` is shown for the first time, and remembers it.
    /// Colours do not make a difference.
    pub fn first_time(&mut self, rendered: &str) -> bool {
        let mut hasher = DefaultHasher::new();
        if rendered.contains('\u{1b}') {
            strip_ansi(rendered).hash(&mut hasher);
        } else {
            rendered.hash(&mut hasher);
        }
        self.seen.insert(hasher.finish())
    }
}

/// What a line of the compiler's stderr asks the build to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// Write this to stderr as it is; it ends with a newline.
    Print(String),
    /// A file was written.
    Artifact(Artifact),
    /// A future-incompatibility report, to gather for the end of the build.
    FutureIncompat(Vec<Diagnostic>),
    /// Nothing: a duplicate, the compiler's own summary, or a message
    /// `ship` has no use for.
    Nothing,
}

/// The stderr of one compiler run: counts, and the record to replay.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnitOutput {
    /// Warnings, duplicates included.
    pub warnings: usize,
    /// Warnings not shown because another unit had shown the same.
    pub duplicates: usize,
    /// Errors.
    pub errors: usize,
    /// Warnings that come with a fix that can be applied without looking.
    pub fixable: usize,
    /// The `--extern` crates the run did not use; `None` when the compiler
    /// did not say.
    pub unused_externs: Option<Vec<String>>,
    record: String,
}

impl UnitOutput {
    /// Nothing read yet.
    pub fn new() -> UnitOutput {
        UnitOutput::default()
    }

    /// Takes one line of the compiler's stderr, without its newline.
    ///
    /// `dedupe` is the build's; `color` says whether the text of
    /// [`Event::Print`] keeps the compiler's colours.
    pub fn line(&mut self, line: &str, dedupe: &mut Dedupe, color: bool) -> Event {
        match parse_line(line) {
            Message::Diagnostic(diag) => {
                if diag.is_summary() {
                    return Event::Nothing;
                }
                self.keep(line);
                let text = diag.text(color);
                let first = dedupe.first_time(&text);
                if diag.is_warning() {
                    self.warnings += 1;
                    if !first {
                        self.duplicates += 1;
                    } else if diag.is_fixable() {
                        self.fixable += 1;
                    }
                } else if diag.is_error() {
                    self.errors += 1;
                }
                if first {
                    Event::Print(text)
                } else {
                    Event::Nothing
                }
            }
            Message::Artifact(artifact) => Event::Artifact(artifact),
            Message::FutureIncompat(report) => {
                self.keep(line);
                Event::FutureIncompat(report)
            }
            Message::UnusedExterns(names) => {
                self.keep(line);
                self.unused_externs = Some(names);
                Event::Nothing
            }
            Message::Other(_) => Event::Nothing,
            Message::Text(text) => {
                self.keep(line);
                Event::Print(text + "\n")
            }
        }
    }

    fn keep(&mut self, line: &str) {
        self.record.push_str(line);
        self.record.push('\n');
    }

    /// What to store beside a unit's files to show its diagnostics again:
    /// the lines that matter, as the compiler wrote them, one per line.
    /// Artifact notifications are not among them.
    pub fn recorded(&self) -> &str {
        &self.record
    }

    /// Shows again what [`UnitOutput::recorded`] kept from an earlier build,
    /// for a unit that needs no compiling now. Each event goes to `sink`;
    /// the counts come back as from a real run.
    ///
    /// A record that was damaged shows as text; it cannot fail.
    pub fn replay(
        recorded: &str,
        dedupe: &mut Dedupe,
        color: bool,
        mut sink: impl FnMut(Event),
    ) -> UnitOutput {
        let mut unit = UnitOutput::new();
        for line in recorded.lines() {
            match unit.line(line, dedupe, color) {
                Event::Nothing => {}
                event => sink(event),
            }
        }
        unit
    }

    /// The line a build shows after a unit that compiled with warnings,
    /// to follow `warning: `; `None` without warnings.
    ///
    /// `unit` is [`unit_name`]. As cargo:
    /// `` `foo` (lib) generated 3 warnings (1 duplicate) ``. Cargo's hint to
    /// run `cargo fix` is left out; [`UnitOutput::fixable`] has the count.
    pub fn warning_summary(&self, unit: &str) -> Option<String> {
        if self.warnings == 0 {
            return None;
        }
        let mut text = format!("{unit} generated {}", plural(self.warnings, "warning"));
        if self.duplicates > 0 {
            text.push_str(&format!(" ({})", plural(self.duplicates, "duplicate")));
        }
        Some(text)
    }

    /// The line a build shows after a unit that failed to compile, to
    /// follow `error: `. As cargo:
    /// `` could not compile `foo` (lib) due to 2 previous errors; 1 warning emitted ``.
    pub fn error_summary(&self, unit: &str) -> String {
        let mut text = format!("could not compile {unit}");
        if self.errors > 0 {
            text.push_str(&format!(
                " due to {}",
                plural(self.errors, "previous error")
            ));
        }
        if self.warnings > 0 {
            text.push_str(&format!("; {} emitted", plural(self.warnings, "warning")));
        }
        text
    }
}

fn plural(count: usize, what: &str) -> String {
    if count == 1 {
        format!("1 {what}")
    } else {
        format!("{count} {what}s")
    }
}

/// How cargo names a unit in its summaries: `` `foo` (lib) ``,
/// `` `foo` (bin "foo") ``, `` `foo` (lib test) ``, `` `foo` (build script) ``.
/// `target` is what goes in the parentheses.
pub fn unit_name(package: &str, target: &str) -> String {
    format!("`{package}` ({target})")
}

/// Cuts a stream of bytes into lines, as they arrive from a pipe.
///
/// ```ignore
/// let mut lines = LineSplitter::new();
/// while let n @ 1.. = stderr.read(&mut buf)? {
///     lines.push(&buf[..n], |line| handle(unit.line(line, &mut dedupe, color)));
/// }
/// lines.finish(|line| handle(unit.line(line, &mut dedupe, color)));
/// ```
#[derive(Debug, Default)]
pub struct LineSplitter {
    /// The start of a line whose end has not arrived.
    pending: Vec<u8>,
}

impl LineSplitter {
    /// Nothing read yet.
    pub fn new() -> LineSplitter {
        LineSplitter::default()
    }

    /// Takes the next bytes and calls `line` for each line they complete,
    /// without its `\n` or `\r\n`. Bytes that are not UTF-8 are replaced.
    pub fn push(&mut self, mut bytes: &[u8], mut line: impl FnMut(&str)) {
        while let Some(end) = bytes.iter().position(|b| *b == b'\n') {
            let (head, rest) = bytes.split_at(end);
            bytes = &rest[1..];
            if self.pending.is_empty() {
                emit(head, &mut line);
            } else {
                self.pending.extend_from_slice(head);
                emit(&self.pending, &mut line);
                self.pending.clear();
            }
        }
        self.pending.extend_from_slice(bytes);
    }

    /// The stream ended: calls `line` for a last line without a newline.
    pub fn finish(&mut self, mut line: impl FnMut(&str)) {
        if !self.pending.is_empty() {
            emit(&self.pending, &mut line);
            self.pending.clear();
        }
    }
}

fn emit(bytes: &[u8], line: &mut impl FnMut(&str)) {
    let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
    line(&String::from_utf8_lossy(bytes));
}

#[cfg(test)]
mod tests {
    use super::super::cache::Cache;
    use super::super::color::compiler_args;
    use super::super::target::{CrateType, TargetInfo, dep_info_name, rmeta_name};
    use super::super::testutil::{self, TempDir};
    use super::super::version::Version;
    use super::*;

    // Captured from rustc 1.101.0; the explanations of the error codes are
    // shortened.

    const WARNINGS: &str = r##"{"$message_type":"artifact","artifact":"out/foo-abc.d","emit":"dep-info"}
{"$message_type":"diagnostic","message":"unused variable: `x`","code":{"code":"unused_variables","explanation":null},"level":"warning","spans":[{"file_name":"sp ace/src/lib.rs","byte_start":220,"byte_end":221,"line_start":6,"line_end":6,"column_start":18,"column_end":19,"is_primary":true,"text":[{"text":"pub fn f() { let x = 1; }","highlight_start":18,"highlight_end":19}],"label":null,"suggested_replacement":null,"suggestion_applicability":null,"expansion":null}],"children":[{"message":"`#[warn(unused_variables)]` (part of `#[warn(unused)]`) on by default","code":null,"level":"note","spans":[],"children":[],"rendered":null},{"message":"if this is intentional, prefix it with an underscore","code":null,"level":"help","spans":[{"file_name":"sp ace/src/lib.rs","byte_start":220,"byte_end":221,"line_start":6,"line_end":6,"column_start":18,"column_end":19,"is_primary":true,"text":[{"text":"pub fn f() { let x = 1; }","highlight_start":18,"highlight_end":19}],"label":null,"suggested_replacement":"_x","suggestion_applicability":"MachineApplicable","expansion":null}],"children":[],"rendered":null}],"rendered":"\u001b[1m\u001b[33mwarning\u001b[0m\u001b[1m: unused variable: `x`\u001b[0m\n \u001b[1m\u001b[94m--> \u001b[0msp ace/src/lib.rs:6:18\n  \u001b[1m\u001b[94m|\u001b[0m\n\u001b[1m\u001b[94m6\u001b[0m \u001b[1m\u001b[94m|\u001b[0m pub fn f() { let x = 1; }\n  \u001b[1m\u001b[94m|\u001b[0m                  \u001b[1m\u001b[33m^\u001b[0m \u001b[1m\u001b[33mhelp: if this is intentional, prefix it with an underscore: `_x`\u001b[0m\n  \u001b[1m\u001b[94m|\u001b[0m\n  \u001b[1m\u001b[94m= \u001b[0m\u001b[1mnote\u001b[0m: `#[warn(unused_variables)]` (part of `#[warn(unused)]`) on by default\n\n"}
{"$message_type":"diagnostic","message":"function `unused` is never used","code":{"code":"dead_code","explanation":null},"level":"warning","spans":[{"file_name":"sp ace/src/lib.rs","byte_start":232,"byte_end":238,"line_start":7,"line_end":7,"column_start":4,"column_end":10,"is_primary":true,"text":[{"text":"fn unused() {}","highlight_start":4,"highlight_end":10}],"label":null,"suggested_replacement":null,"suggestion_applicability":null,"expansion":null}],"children":[{"message":"`#[warn(dead_code)]` (part of `#[warn(unused)]`) on by default","code":null,"level":"note","spans":[],"children":[],"rendered":null}],"rendered":"\u001b[1m\u001b[33mwarning\u001b[0m\u001b[1m: function `unused` is never used\u001b[0m\n \u001b[1m\u001b[94m--> \u001b[0msp ace/src/lib.rs:7:4\n  \u001b[1m\u001b[94m|\u001b[0m\n\u001b[1m\u001b[94m7\u001b[0m \u001b[1m\u001b[94m|\u001b[0m fn unused() {}\n  \u001b[1m\u001b[94m|\u001b[0m    \u001b[1m\u001b[33m^^^^^^\u001b[0m\n  \u001b[1m\u001b[94m|\u001b[0m\n  \u001b[1m\u001b[94m= \u001b[0m\u001b[1mnote\u001b[0m: `#[warn(dead_code)]` (part of `#[warn(unused)]`) on by default\n\n"}
{"$message_type":"diagnostic","message":"function `g` is never used","code":{"code":"dead_code","explanation":null},"level":"warning","spans":[{"file_name":"sp ace/src/m.rs","byte_start":7,"byte_end":8,"line_start":1,"line_end":1,"column_start":8,"column_end":9,"is_primary":true,"text":[{"text":"pub fn g(){}","highlight_start":8,"highlight_end":9}],"label":null,"suggested_replacement":null,"suggestion_applicability":null,"expansion":null}],"children":[],"rendered":"\u001b[1m\u001b[33mwarning\u001b[0m\u001b[1m: function `g` is never used\u001b[0m\n \u001b[1m\u001b[94m--> \u001b[0msp ace/src/m.rs:1:8\n  \u001b[1m\u001b[94m|\u001b[0m\n\u001b[1m\u001b[94m1\u001b[0m \u001b[1m\u001b[94m|\u001b[0m pub fn g(){}\n  \u001b[1m\u001b[94m|\u001b[0m        \u001b[1m\u001b[33m^\u001b[0m\n\n"}
{"$message_type":"artifact","artifact":"out/libfoo-abc.rmeta","emit":"metadata"}
{"$message_type":"artifact","artifact":"out/libfoo-abc.rlib","emit":"link"}
{"$message_type":"diagnostic","message":"3 warnings emitted","code":null,"level":"warning","spans":[],"children":[],"rendered":"\u001b[1m\u001b[33mwarning\u001b[0m\u001b[1m: 3 warnings emitted\u001b[0m\n\n"}"##;

    const ERRORS: &str = r##"{"$message_type":"artifact","artifact":"o3/err.d","emit":"dep-info"}
{"$message_type":"diagnostic","message":"mismatched types","code":{"code":"E0308","explanation":"Expected type did not match the received type.\n"},"level":"error","spans":[{"file_name":"e/err.rs","byte_start":25,"byte_end":28,"line_start":1,"line_end":1,"column_start":26,"column_end":29,"is_primary":true,"text":[{"text":"fn main() { let x: u32 = \"a\"; undefined(); let y = 1; }","highlight_start":26,"highlight_end":29}],"label":"expected `u32`, found `&str`","suggested_replacement":null,"suggestion_applicability":null,"expansion":null},{"file_name":"e/err.rs","byte_start":19,"byte_end":22,"line_start":1,"line_end":1,"column_start":20,"column_end":23,"is_primary":false,"text":[{"text":"fn main() { let x: u32 = \"a\"; undefined(); let y = 1; }","highlight_start":20,"highlight_end":23}],"label":"expected due to this","suggested_replacement":null,"suggestion_applicability":null,"expansion":null}],"children":[],"rendered":"\u001b[1m\u001b[91merror[E0308]\u001b[0m\u001b[1m: mismatched types\u001b[0m\n \u001b[1m\u001b[94m--> \u001b[0me/err.rs:1:26\n  \u001b[1m\u001b[94m|\u001b[0m\n\u001b[1m\u001b[94m1\u001b[0m \u001b[1m\u001b[94m|\u001b[0m fn main() { let x: u32 = \"a\"; undefined(); let y = 1; }\n  \u001b[1m\u001b[94m|\u001b[0m                    \u001b[1m\u001b[94m---\u001b[0m   \u001b[1m\u001b[91m^^^\u001b[0m \u001b[1m\u001b[91mexpected `u32`, found `&str`\u001b[0m\n  \u001b[1m\u001b[94m|\u001b[0m                    \u001b[1m\u001b[94m|\u001b[0m\n  \u001b[1m\u001b[94m|\u001b[0m                    \u001b[1m\u001b[94mexpected due to this\u001b[0m\n\n"}
{"$message_type":"diagnostic","message":"cannot find function `undefined` in this scope","code":{"code":"E0425","explanation":"Expected type did not match the received type.\n"},"level":"error","spans":[{"file_name":"e/err.rs","byte_start":30,"byte_end":39,"line_start":1,"line_end":1,"column_start":31,"column_end":40,"is_primary":true,"text":[{"text":"fn main() { let x: u32 = \"a\"; undefined(); let y = 1; }","highlight_start":31,"highlight_end":40}],"label":"not found in this scope","suggested_replacement":null,"suggestion_applicability":null,"expansion":null}],"children":[],"rendered":"\u001b[1m\u001b[91merror[E0425]\u001b[0m\u001b[1m: cannot find function `undefined` in this scope\u001b[0m\n \u001b[1m\u001b[94m--> \u001b[0me/err.rs:1:31\n  \u001b[1m\u001b[94m|\u001b[0m\n\u001b[1m\u001b[94m1\u001b[0m \u001b[1m\u001b[94m|\u001b[0m fn main() { let x: u32 = \"a\"; undefined(); let y = 1; }\n  \u001b[1m\u001b[94m|\u001b[0m                               \u001b[1m\u001b[91m^^^^^^^^^\u001b[0m \u001b[1m\u001b[91mnot found in this scope\u001b[0m\n\n"}
{"$message_type":"diagnostic","message":"aborting due to 2 previous errors","code":null,"level":"error","spans":[],"children":[],"rendered":"\u001b[1m\u001b[91merror\u001b[0m\u001b[1m: aborting due to 2 previous errors\u001b[0m\n\n"}
{"$message_type":"diagnostic","message":"Some errors have detailed explanations: E0308, E0425.","code":null,"level":"failure-note","spans":[],"children":[],"rendered":"\u001b[1mSome errors have detailed explanations: E0308, E0425.\u001b[0m\n"}
{"$message_type":"diagnostic","message":"For more information about an error, try `rustc --explain E0308`.","code":null,"level":"failure-note","spans":[],"children":[],"rendered":"\u001b[1mFor more information about an error, try `rustc --explain E0308`.\u001b[0m\n"}"##;

    const SHORT: &str = r##"{"$message_type":"artifact","artifact":"o3/err.d","emit":"dep-info"}
{"$message_type":"diagnostic","message":"mismatched types","code":{"code":"E0308","explanation":"Expected type did not match the received type.\n"},"level":"error","spans":[{"file_name":"e/err.rs","byte_start":25,"byte_end":28,"line_start":1,"line_end":1,"column_start":26,"column_end":29,"is_primary":true,"text":[{"text":"fn main() { let x: u32 = \"a\"; undefined(); let y = 1; }","highlight_start":26,"highlight_end":29}],"label":"expected `u32`, found `&str`","suggested_replacement":null,"suggestion_applicability":null,"expansion":null},{"file_name":"e/err.rs","byte_start":19,"byte_end":22,"line_start":1,"line_end":1,"column_start":20,"column_end":23,"is_primary":false,"text":[{"text":"fn main() { let x: u32 = \"a\"; undefined(); let y = 1; }","highlight_start":20,"highlight_end":23}],"label":"expected due to this","suggested_replacement":null,"suggestion_applicability":null,"expansion":null}],"children":[],"rendered":"e/err.rs:1:26: \u001b[1m\u001b[91merror[E0308]\u001b[0m: mismatched types: expected `u32`, found `&str`\n"}
{"$message_type":"diagnostic","message":"cannot find function `undefined` in this scope","code":{"code":"E0425","explanation":"Expected type did not match the received type.\n"},"level":"error","spans":[{"file_name":"e/err.rs","byte_start":30,"byte_end":39,"line_start":1,"line_end":1,"column_start":31,"column_end":40,"is_primary":true,"text":[{"text":"fn main() { let x: u32 = \"a\"; undefined(); let y = 1; }","highlight_start":31,"highlight_end":40}],"label":"not found in this scope","suggested_replacement":null,"suggestion_applicability":null,"expansion":null}],"children":[],"rendered":"e/err.rs:1:31: \u001b[1m\u001b[91merror[E0425]\u001b[0m: cannot find function `undefined` in this scope: not found in this scope\n"}
{"$message_type":"diagnostic","message":"aborting due to 2 previous errors","code":null,"level":"error","spans":[],"children":[],"rendered":"\u001b[1m\u001b[91merror\u001b[0m: aborting due to 2 previous errors\n"}"##;

    const FUTURE: &str = r##"{"$message_type":"artifact","artifact":"o2/fi/fi","emit":"link"}
{"$message_type":"future_incompat","future_incompat_report":[{"diagnostic":{"$message_type":"diagnostic","message":"trailing semicolon in macro used in expression position","code":{"code":"semicolon_in_expressions_from_macros","explanation":null},"level":"warning","spans":[{"file_name":"e/fi.rs","byte_start":74,"byte_end":75,"line_start":2,"line_end":2,"column_start":27,"column_end":28,"is_primary":true,"text":[{"text":"macro_rules! m { () => { 1; } }","highlight_start":27,"highlight_end":28}],"label":null,"suggested_replacement":null,"suggestion_applicability":null,"expansion":{"span":{"file_name":"e/fi.rs","byte_start":101,"byte_end":105,"line_start":3,"line_end":3,"column_start":22,"column_end":26,"is_primary":false,"text":[{"text":"fn main() { let _x = m!(); }","highlight_start":22,"highlight_end":26}],"label":null,"suggested_replacement":null,"suggestion_applicability":null,"expansion":null},"macro_decl_name":"m!","def_site_span":{"file_name":"e/fi.rs","byte_start":48,"byte_end":62,"line_start":2,"line_end":2,"column_start":1,"column_end":15,"is_primary":false,"text":[{"text":"macro_rules! m { () => { 1; } }","highlight_start":1,"highlight_end":15}],"label":null,"suggested_replacement":null,"suggestion_applicability":null,"expansion":null}}}],"children":[{"message":"this was previously accepted by the compiler but is being phased out; it will become a hard error in a future release!","code":null,"level":"warning","spans":[],"children":[],"rendered":null},{"message":"for more information, see issue #79813 <https://github.com/rust-lang/rust/issues/79813>","code":null,"level":"note","spans":[],"children":[],"rendered":null}],"rendered":"\u001b[1m\u001b[33mwarning\u001b[0m\u001b[1m: trailing semicolon in macro used in expression position\u001b[0m\n \u001b[1m\u001b[94m--> \u001b[0me/fi.rs:2:27\n  \u001b[1m\u001b[94m|\u001b[0m\n\u001b[1m\u001b[94m2\u001b[0m \u001b[1m\u001b[94m|\u001b[0m macro_rules! m { () => { 1; } }\n  \u001b[1m\u001b[94m|\u001b[0m                           \u001b[1m\u001b[33m^\u001b[0m\n\u001b[1m\u001b[94m3\u001b[0m \u001b[1m\u001b[94m|\u001b[0m fn main() { let _x = m!(); }\n  \u001b[1m\u001b[94m|\u001b[0m                      \u001b[1m\u001b[94m----\u001b[0m \u001b[1m\u001b[94min this macro invocation\u001b[0m\n  \u001b[1m\u001b[94m|\u001b[0m\n  \u001b[1m\u001b[94m= \u001b[0m\u001b[1mwarning\u001b[0m: this was previously accepted by the compiler but is being phased out; it will become a hard error in a future release!\n  \u001b[1m\u001b[94m= \u001b[0m\u001b[1mnote\u001b[0m: for more information, see issue #79813 <https://github.com/rust-lang/rust/issues/79813>\n\n"}}]}"##;

    const PLAIN: &str = r##"{"$message_type":"diagnostic","message":"function `unused` is never used","code":{"code":"dead_code","explanation":null},"level":"warning","spans":[{"file_name":"sp ace/src/lib.rs","byte_start":232,"byte_end":238,"line_start":7,"line_end":7,"column_start":4,"column_end":10,"is_primary":true,"text":[{"text":"fn unused() {}","highlight_start":4,"highlight_end":10}],"label":null,"suggested_replacement":null,"suggestion_applicability":null,"expansion":null}],"children":[{"message":"`#[warn(dead_code)]` (part of `#[warn(unused)]`) on by default","code":null,"level":"note","spans":[],"children":[],"rendered":null}],"rendered":"warning: function `unused` is never used\n --> sp ace/src/lib.rs:7:4\n  |\n7 | fn unused() {}\n  |    ^^^^^^\n  |\n  = note: `#[warn(dead_code)]` (part of `#[warn(unused)]`) on by default\n\n"}"##;

    /// Feeds whole text to a unit, and returns the events but `Nothing`.
    fn feed(unit: &mut UnitOutput, text: &str, dedupe: &mut Dedupe, color: bool) -> Vec<Event> {
        text.lines()
            .map(|line| unit.line(line, dedupe, color))
            .filter(|e| *e != Event::Nothing)
            .collect()
    }

    fn printed(events: &[Event]) -> String {
        events
            .iter()
            .filter_map(|e| match e {
                Event::Print(text) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn parses_a_warning() {
        let line = WARNINGS.lines().nth(1).unwrap();
        let Message::Diagnostic(diag) = parse_line(line) else {
            panic!("not a diagnostic");
        };
        assert_eq!(diag.level, "warning");
        assert!(diag.is_warning() && !diag.is_error() && !diag.is_summary());
        assert_eq!(diag.message, "unused variable: `x`");
        assert_eq!(diag.code.as_deref(), Some("unused_variables"));
        let span = diag.primary_span().unwrap();
        assert_eq!(span.file_name, "sp ace/src/lib.rs");
        assert_eq!((span.line_start, span.line_end), (6, 6));
        assert_eq!((span.column_start, span.column_end), (18, 19));
        assert_eq!(span.byte_end - span.byte_start, 1);
        assert_eq!(span.label, None);
        assert_eq!(diag.children.len(), 2);
        assert_eq!(diag.children[0].level, "note");
        assert_eq!(diag.children[0].rendered, None);
        let fix = &diag.children[1].spans[0];
        assert_eq!(fix.suggested_replacement.as_deref(), Some("_x"));
        assert_eq!(
            fix.suggestion_applicability.as_deref(),
            Some("MachineApplicable")
        );
        assert!(diag.is_fixable());
        let colored = diag.text(true);
        assert!(colored.starts_with("\u{1b}[1m\u{1b}[33mwarning"));
        let plain = diag.text(false);
        assert!(!plain.contains('\u{1b}'));
        assert!(
            plain.starts_with("warning: unused variable: `x`\n --> sp ace/src/lib.rs:6:18\n  |\n"),
            "{plain}"
        );
        assert!(plain.ends_with("on by default\n\n"));
    }

    #[test]
    fn parses_the_other_kinds() {
        assert_eq!(
            parse_line(WARNINGS.lines().next().unwrap()),
            Message::Artifact(Artifact {
                path: PathBuf::from("out/foo-abc.d"),
                emit: "dep-info".into()
            })
        );
        let Message::Diagnostic(error) = parse_line(ERRORS.lines().nth(1).unwrap()) else {
            panic!("not a diagnostic");
        };
        assert!(error.is_error() && !error.is_fixable());
        assert_eq!(error.code.as_deref(), Some("E0308"));
        assert_eq!(
            error.primary_span().unwrap().label.as_deref(),
            Some("expected `u32`, found `&str`")
        );
        let Message::FutureIncompat(report) = parse_line(FUTURE.lines().nth(1).unwrap()) else {
            panic!("not a report");
        };
        assert_eq!(report.len(), 1);
        assert_eq!(
            report[0].code.as_deref(),
            Some("semicolon_in_expressions_from_macros")
        );
        assert!(report[0].rendered.is_some());
        let Message::Diagnostic(plain) = parse_line(PLAIN) else {
            panic!("not a diagnostic");
        };
        assert_eq!(plain.text(true), plain.text(false));

        assert_eq!(
            parse_line(
                r#"{"$message_type":"section_timing","event":"start","name":"link","time":1}"#
            ),
            Message::Other("section_timing".into())
        );
        // Kept with the messages of the unit, and shown by none of them.
        let unused = r#"{"$message_type":"unused_extern","lint_level":"force-warn","unused_extern_names":["a","b"]}"#;
        let names = vec!["a".to_string(), "b".to_string()];
        assert_eq!(parse_line(unused), Message::UnusedExterns(names.clone()));
        let mut unit = UnitOutput::new();
        assert_eq!(unit.unused_externs, None);
        assert_eq!(unit.line(unused, &mut Dedupe::new(), true), Event::Nothing);
        let again = UnitOutput::replay(unit.recorded(), &mut Dedupe::new(), true, |event| {
            panic!("{event:?}")
        });
        assert_eq!(again.unused_externs, Some(names));
        // Before `$message_type`.
        assert!(matches!(
            parse_line(
                r#"{"message":"m","code":null,"level":"warning","spans":[],"children":[],"rendered":"warning: m\n\n"}"#
            ),
            Message::Diagnostic(_)
        ));
        assert!(matches!(
            parse_line(r#"{"artifact":"a/libfoo.rmeta","emit":"metadata"}"#),
            Message::Artifact(_)
        ));
        // Not the compiler's.
        for text in [
            "",
            "thread 'rustc' panicked at src/x.rs:1:1:",
            "{ not json",
            r#"{"some":"object"}"#,
            r#"{"$message_type":"diagnostic","message":7}"#,
            r#"{"$message_type":"artifact"}"#,
            "[1,2]",
            "  note: indented",
        ] {
            assert_eq!(parse_line(text), Message::Text(text.into()), "{text}");
        }
    }

    #[test]
    fn counts_warnings_and_skips_the_compilers_summary() {
        let mut dedupe = Dedupe::new();
        let mut unit = UnitOutput::new();
        let events = feed(&mut unit, WARNINGS, &mut dedupe, false);
        assert_eq!(events.len(), 6, "{events:?}");
        assert!(matches!(&events[0], Event::Artifact(a) if a.emit == "dep-info"));
        assert!(matches!(&events[4], Event::Artifact(a) if a.emit == "metadata"));
        assert!(
            matches!(&events[5], Event::Artifact(a) if a.emit == "link" && a.path.ends_with("libfoo-abc.rlib"))
        );
        let text = printed(&events);
        assert!(!text.contains('\u{1b}'));
        assert!(!text.contains("warnings emitted"));
        assert_eq!(text.matches("warning: ").count(), 3);
        assert_eq!(
            (unit.warnings, unit.duplicates, unit.errors, unit.fixable),
            (3, 0, 0, 1)
        );
        let name = unit_name("foo", "lib");
        assert_eq!(
            unit.warning_summary(&name).unwrap(),
            "`foo` (lib) generated 3 warnings"
        );
        assert_eq!(unit.recorded().lines().count(), 3);

        // The same source compiled again, as the library's tests.
        let mut tests = UnitOutput::new();
        let events = feed(&mut tests, WARNINGS, &mut dedupe, true);
        assert_eq!(printed(&events), "");
        assert_eq!((tests.warnings, tests.duplicates, tests.fixable), (3, 3, 0));
        assert_eq!(
            tests
                .warning_summary(&unit_name("foo", "lib test"))
                .unwrap(),
            "`foo` (lib test) generated 3 warnings (3 duplicates)"
        );
    }

    #[test]
    fn counts_errors() {
        let mut dedupe = Dedupe::new();
        let mut unit = UnitOutput::new();
        let events = feed(&mut unit, ERRORS, &mut dedupe, true);
        let text = printed(&events);
        assert!(text.contains("\u{1b}[1m\u{1b}[91merror[E0308]"), "{text}");
        assert!(!text.contains("aborting due to"));
        // The compiler's closing notes are shown.
        assert!(text.contains("For more information about an error, try"));
        assert_eq!((unit.warnings, unit.errors), (0, 2));
        assert_eq!(unit.warning_summary("`err` (bin \"err\")"), None);
        assert_eq!(
            unit.error_summary(&unit_name("err", "bin \"err\"")),
            "could not compile `err` (bin \"err\") due to 2 previous errors"
        );

        let mut short = UnitOutput::new();
        let events = feed(&mut short, SHORT, &mut Dedupe::new(), false);
        assert_eq!(
            printed(&events),
            "e/err.rs:1:26: error[E0308]: mismatched types: expected `u32`, found `&str`\n\
             e/err.rs:1:31: error[E0425]: cannot find function `undefined` in this scope: \
             not found in this scope\n"
        );
        assert_eq!(short.errors, 2);
    }

    #[test]
    fn summary_wording() {
        let unit = |warnings, duplicates, errors| UnitOutput {
            warnings,
            duplicates,
            errors,
            ..UnitOutput::default()
        };
        let name = unit_name("foo", "lib");
        assert_eq!(unit(0, 0, 0).warning_summary(&name), None);
        assert_eq!(
            unit(1, 0, 0).warning_summary(&name).unwrap(),
            "`foo` (lib) generated 1 warning"
        );
        assert_eq!(
            unit(4, 1, 0).warning_summary(&name).unwrap(),
            "`foo` (lib) generated 4 warnings (1 duplicate)"
        );
        assert_eq!(
            unit(0, 0, 0).error_summary(&name),
            "could not compile `foo` (lib)"
        );
        assert_eq!(
            unit(0, 0, 1).error_summary(&name),
            "could not compile `foo` (lib) due to 1 previous error"
        );
        assert_eq!(
            unit(1, 0, 2).error_summary(&name),
            "could not compile `foo` (lib) due to 2 previous errors; 1 warning emitted"
        );
        assert_eq!(
            unit(3, 1, 1).error_summary(&unit_name("foo", "build script")),
            "could not compile `foo` (build script) due to 1 previous error; 3 warnings emitted"
        );
    }

    #[test]
    fn text_passes_through_and_reports_are_handed_over() {
        let mut dedupe = Dedupe::new();
        let mut unit = UnitOutput::new();
        let stderr = format!("macro says hello\n{FUTURE}\nmacro says hello\n");
        let events = feed(&mut unit, &stderr, &mut dedupe, true);
        assert_eq!(events.len(), 4);
        assert_eq!(events[0], Event::Print("macro says hello\n".into()));
        assert!(matches!(&events[1], Event::Artifact(_)));
        assert!(matches!(&events[2], Event::FutureIncompat(r) if r.len() == 1));
        // Plain text is not de-duplicated.
        assert_eq!(events[3], events[0]);
        assert_eq!((unit.warnings, unit.errors), (0, 0));
        assert_eq!(unit.recorded().lines().count(), 3);
    }

    #[test]
    fn replay_shows_the_same_with_and_without_colour() {
        let mut first = UnitOutput::new();
        let stderr = format!("{WARNINGS}\nnote from the linker\n{FUTURE}\n");
        let shown = feed(&mut first, &stderr, &mut Dedupe::new(), true);
        let shown: Vec<Event> = shown
            .into_iter()
            .filter(|e| !matches!(e, Event::Artifact(_)))
            .collect();
        let record = first.recorded().to_string();

        let mut again = Vec::new();
        let unit = UnitOutput::replay(&record, &mut Dedupe::new(), true, |e| again.push(e));
        assert_eq!(again, shown);
        assert_eq!(unit, first);
        assert_eq!(unit.recorded(), record);

        let mut plain = Vec::new();
        let unit = UnitOutput::replay(&record, &mut Dedupe::new(), false, |e| plain.push(e));
        assert_eq!((unit.warnings, unit.fixable), (3, 1));
        assert_eq!(printed(&plain), strip_ansi(&printed(&shown)));
        assert!(printed(&shown).contains('\u{1b}'));

        // A replay is subject to the build's de-duplication like a run.
        let mut dedupe = Dedupe::new();
        UnitOutput::replay(&record, &mut dedupe, false, |_| {});
        let mut second = Vec::new();
        let unit = UnitOutput::replay(&record, &mut dedupe, true, |e| second.push(e));
        assert_eq!(unit.duplicates, 3);
        assert_eq!(printed(&second), "note from the linker\n");

        // A damaged record is shown, not refused.
        let cut = &record[..record.len() / 2];
        let unit = UnitOutput::replay(cut, &mut Dedupe::new(), false, |_| {});
        assert!(unit.warnings <= 3);
    }

    #[test]
    fn strips_escapes() {
        assert_eq!(strip_ansi("plain"), "plain");
        assert_eq!(
            strip_ansi("\u{1b}[1m\u{1b}[38;5;9merror\u{1b}[0m: é\u{1b}[K\n"),
            "error: é\n"
        );
        assert_eq!(
            strip_ansi("\u{1b}]8;;https://doc.rust-lang.org\u{1b}\\E0308\u{1b}]8;;\u{7} end"),
            "E0308 end"
        );
        assert_eq!(strip_ansi("a\u{1b}"), "a");
        assert_eq!(strip_ansi("a\u{1b}[31"), "a");
        assert_eq!(strip_ansi("a\u{1b}cb"), "ab");
    }

    #[test]
    fn dedupe_ignores_colour() {
        let mut dedupe = Dedupe::new();
        assert!(dedupe.first_time("\u{1b}[1mwarning\u{1b}[0m: a\n"));
        assert!(!dedupe.first_time("warning: a\n"));
        assert!(!dedupe.first_time("\u{1b}[1mwarning\u{1b}[0m: a\n"));
        assert!(dedupe.first_time("warning: b\n"));
    }

    #[test]
    fn splits_lines_across_chunks() {
        let text = "first\r\nsecond line\n\nfourth \u{e9}\nno newline";
        for size in [1, 2, 3, 5, 7, 64] {
            let mut lines = Vec::new();
            let mut splitter = LineSplitter::new();
            for chunk in text.as_bytes().chunks(size) {
                splitter.push(chunk, |l| lines.push(l.to_string()));
            }
            assert_eq!(
                lines,
                ["first", "second line", "", "fourth \u{e9}"],
                "{size}"
            );
            splitter.finish(|l| lines.push(l.to_string()));
            assert_eq!(lines.last().unwrap(), "no newline");
            splitter.finish(|_| panic!("nothing is left"));
        }
        let mut lines = Vec::new();
        let mut splitter = LineSplitter::new();
        splitter.push(b"bad \xff byte\n", |l| lines.push(l.to_string()));
        assert_eq!(lines, ["bad \u{fffd} byte"]);
    }

    /// A real compilation, read from the pipe as a build would.
    #[test]
    fn real_compile() {
        use std::io::Read;
        use std::process::{Command, Stdio};

        let rustc = testutil::rustc();
        let mut cache = Cache::disabled();
        let version = Version::query(&rustc, &mut cache).unwrap();
        let info = TargetInfo::query(&rustc, &version.host, None, &[], &mut cache).unwrap();
        let dir = TempDir::new("diag");
        let src = dir.path().join("my lib.rs");
        std::fs::write(&src, "pub fn f() { let x = 1; }\nfn unused() {}\n").unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();

        let compile = |crate_type: &str, extra_source: &str| {
            if !extra_source.is_empty() {
                let mut text = std::fs::read_to_string(&src).unwrap();
                text.push_str(extra_source);
                std::fs::write(&src, text).unwrap();
            }
            let mut child = Command::new(&rustc)
                .arg(&src)
                .args(["--crate-name", "my_lib", "--crate-type", crate_type])
                .args(["-C", "extra-filename=-0a1b"])
                .arg("--emit=dep-info,metadata,link")
                .arg("--out-dir")
                .arg(&out)
                .args(compiler_args(false).args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut stderr = child.stderr.take().unwrap();
            let mut unit = UnitOutput::new();
            let mut dedupe = Dedupe::new();
            let mut events = Vec::new();
            let mut splitter = LineSplitter::new();
            let mut buf = [0u8; 113];
            loop {
                let n = stderr.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                splitter.push(&buf[..n], |l| events.push(unit.line(l, &mut dedupe, false)));
            }
            splitter.finish(|l| events.push(unit.line(l, &mut dedupe, false)));
            (child.wait().unwrap().success(), unit, events)
        };

        let (ok, unit, events) = compile("lib", "");
        assert!(ok, "{events:?}");
        assert_eq!((unit.warnings, unit.errors, unit.duplicates), (2, 0, 0));
        assert_eq!(unit.fixable, 1);
        let text = printed(&events);
        assert!(text.contains("warning: unused variable: `x`"), "{text}");
        assert!(text.contains("my lib.rs:1:18"), "{text}");
        assert!(
            !text.contains('\u{1b}') && !text.contains("warnings emitted"),
            "{text}"
        );
        let artifacts: Vec<(String, String)> = events
            .iter()
            .filter_map(|e| match e {
                Event::Artifact(a) => Some((
                    a.emit.clone(),
                    a.path.file_name().unwrap().to_str().unwrap().to_string(),
                )),
                _ => None,
            })
            .collect();
        let expect = |emit: &str, name: String| (emit.to_string(), name);
        assert_eq!(
            artifacts,
            [
                expect("dep-info", dep_info_name("my_lib", "-0a1b")),
                expect("metadata", rmeta_name("my_lib", "-0a1b")),
                expect(
                    "link",
                    info.file_name(CrateType::Lib, "my_lib", "-0a1b").unwrap()
                ),
            ]
        );
        for (_, name) in &artifacts {
            assert!(out.join(name).is_file(), "{name}");
        }
        assert_eq!(
            unit.warning_summary(&unit_name("my-lib", "lib")).unwrap(),
            "`my-lib` (lib) generated 2 warnings"
        );
        // What was recorded shows the same again, in colour this time.
        let mut again = String::new();
        let replayed = UnitOutput::replay(unit.recorded(), &mut Dedupe::new(), true, |e| {
            if let Event::Print(t) = e {
                again.push_str(&t);
            }
        });
        assert_eq!(replayed, unit);
        assert!(again.contains('\u{1b}'));
        assert_eq!(strip_ansi(&again), text);

        let (ok, unit, events) = compile("lib", "pub fn g() -> u32 { \"a\" }\n");
        assert!(!ok);
        assert_eq!((unit.warnings, unit.errors), (1, 1), "{events:?}");
        let text = printed(&events);
        assert!(text.contains("error[E0308]: mismatched types"), "{text}");
        assert!(!text.contains("aborting due to"), "{text}");
        assert_eq!(
            unit.error_summary(&unit_name("my-lib", "lib")),
            "could not compile `my-lib` (lib) due to 1 previous error; 1 warning emitted"
        );
    }
}
