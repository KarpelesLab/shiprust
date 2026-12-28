//! What a build shows: status lines and the progress bar, as cargo draws
//! them.
//!
//! A [`Shell`] owns everything that goes to stderr while `ship` works:
//!
//! - status lines, a bold green verb right-aligned in twelve columns and a
//!   message (`   Compiling foo v1.0.0`), [`Shell::status`];
//! - `warning:`, `error:` and `note:` lines;
//! - the diagnostics of the compiler, as they come, [`Shell::diagnostics`];
//! - on a terminal, a progress bar on the last line
//!   (`    Building [=====>      ] 12/104: foo, bar(build)`), redrawn in
//!   place: [`Shell::build_progress`], [`Shell::download_progress`]. While
//!   the scheduler holds jobs back for memory the bar says so
//!   ([`Shell::waiting_for_memory`]); where there is no bar nothing is said,
//!   so that logs stay quiet.
//!
//! Whatever is printed while the bar is shown erases it first and draws it
//! again after, and every call writes once (one `write_all`): two things
//! printed through the same `Shell` never interleave, and nothing is ever
//! printed in the middle of the bar. The `Shell` is for one thread, the one
//! the scheduler delivers its events on.
//!
//! [`Verbosity::Quiet`] (`-q`) prints errors and diagnostics only;
//! [`Verbosity::Verbose`] (`-v`) adds the lines of
//! [`Shell::verbose_status`] (`Fresh`, ``Running `rustc ...` ``).
//!
//! # Configuration
//!
//! Colour is decided by [`crate::rustc::color`], with `term.color` of the
//! cargo configuration where that module says it belongs. The bar follows
//! cargo's `term.progress.when` (`auto`, `always`, `never`) and
//! `term.progress.width`, or the variables `SHIP_TERM_PROGRESS_WHEN` and
//! `SHIP_TERM_PROGRESS_WIDTH`, then cargo's `CARGO_TERM_PROGRESS_WHEN` and
//! `CARGO_TERM_PROGRESS_WIDTH`, which win over the file. `auto` draws it
//! when stderr is a terminal, `TERM` is not `dumb` and the build is not
//! running in CI (`CI` or `TF_BUILD` set). There is no `[ship]` key: what
//! is set for cargo is right for `ship`.
//!
//! # What differs from cargo
//!
//! - After printing a line while the bar is shown, the bar is drawn again
//!   at once; cargo waits for its next update.
//! - Sizes are written with a space and binary units (`1.2 MiB`).
//! - The width of a character is taken to be one column (crate names are
//!   ASCII); cargo measures Unicode widths.
//! - cargo also reports progress to the terminal's taskbar (`OSC 9;4`);
//!   `ship` does not.

use crate::config::Config;
use crate::rustc::color::{COLOR_ENV, ColorChoice, color_choice, use_color};
use std::ffi::OsStr;
use std::fmt::Display;
use std::io::Write;
use std::time::{Duration, Instant};

/// How much to say.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Verbosity {
    /// `-q`: errors and the compiler's diagnostics only.
    Quiet,
    /// The default.
    Normal,
    /// `-v`: also what was fresh and the commands run.
    Verbose,
    /// `-vv`: also what build scripts and dependencies print (which is for
    /// whoever shows those to ask about: see [`Shell::verbosity`]).
    VeryVerbose,
}

impl Verbosity {
    /// The verbosity for a number of `-v` and whether `-q` was given (the
    /// command line refuses both together; `-q` wins here).
    pub fn from_flags(verbose: u8, quiet: bool) -> Verbosity {
        match (quiet, verbose) {
            (true, _) => Verbosity::Quiet,
            (false, 0) => Verbosity::Normal,
            (false, 1) => Verbosity::Verbose,
            (false, _) => Verbosity::VeryVerbose,
        }
    }
}

/// What a [`Shell`] needs to know of where it writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Term {
    /// Whether to colour.
    pub color: bool,
    /// Whether to draw the progress bar.
    pub progress: bool,
    /// `term.progress.width`: the width to draw the bar for, instead of
    /// the terminal's.
    pub width: Option<usize>,
}

impl Term {
    /// Decides colour and progress bar as the module documentation says.
    ///
    /// `flag` is `--color`, `cfg` the cargo configuration, `env` looks a
    /// variable up and `is_terminal` says whether stderr is a terminal.
    pub fn detect(
        flag: Option<ColorChoice>,
        cfg: &Config,
        env: impl Fn(&str) -> Option<String>,
        is_terminal: bool,
    ) -> Term {
        let text = |path: &str| cfg.get(path).and_then(|v| v.as_str()).map(str::to_string);
        // `term.color` counts after the variables: see `rustc::color`.
        let in_env = COLOR_ENV
            .iter()
            .any(|name| env(name).is_some_and(|v| ColorChoice::from_name(v.trim()).is_some()));
        let flag = flag.or_else(|| {
            (!in_env)
                .then(|| text("term.color"))
                .flatten()
                .and_then(|name| ColorChoice::from_name(&name))
        });
        let color = use_color(color_choice(flag, &env), &env, is_terminal);

        let setting = |name: &str| {
            ["SHIP", "CARGO"]
                .iter()
                .find_map(|tool| env(&format!("{tool}_TERM_PROGRESS_{name}")))
        };
        let when = setting("WHEN").or_else(|| text("term.progress.when"));
        let progress = match when.as_deref().map(str::trim) {
            Some("always") => true,
            Some("never") => false,
            _ => {
                is_terminal
                    && env("TERM").as_deref() != Some("dumb")
                    && env("CI").is_none()
                    && env("TF_BUILD").is_none()
            }
        };
        let width = setting("WIDTH")
            .and_then(|v| v.trim().parse::<usize>().ok())
            .or_else(|| {
                cfg.get("term.progress.width")
                    .and_then(|v| v.as_integer())
                    .and_then(|v| usize::try_from(v).ok())
            })
            .filter(|width| *width > 0);
        Term {
            color,
            progress,
            width,
        }
    }
}

/// The width of the terminal stderr is open on, in columns; `None` when
/// stderr is not a terminal or the terminal does not know.
pub fn terminal_width() -> Option<usize> {
    #[cfg(any(unix, windows))]
    {
        let size = oscall::io::terminal_size(oscall::io::stderr()?).ok()?;
        Some(usize::from(size.columns())).filter(|columns| *columns > 0)
    }
    #[cfg(not(any(unix, windows)))]
    None
}

/// The width to draw for when the terminal does not tell.
const DEFAULT_WIDTH: usize = 80;

/// How long a terminal width is believed.
const WIDTH_TTL: Duration = Duration::from_secs(1);

/// The bar is not drawn for work shorter than this, as in cargo.
const FIRST_DRAW: Duration = Duration::from_millis(500);

/// The bar is drawn again at most this often, as in cargo.
const REDRAW: Duration = Duration::from_millis(100);

/// The columns of the verb and the space after it.
const HEADER: usize = 13;

/// Erases from the cursor to the end of the line.
const ERASE: &str = "\x1b[K";
const RESET: &str = "\x1b[0m";
const GREEN: &str = "\x1b[1m\x1b[92m";
const CYAN: &str = "\x1b[1m\x1b[96m";
const YELLOW: &str = "\x1b[1m\x1b[33m";
const RED: &str = "\x1b[1m\x1b[91m";

/// What the bar counts.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Bar {
    /// `Building` or `Downloading`.
    verb: &'static str,
    done: usize,
    total: usize,
    /// What follows the count, before any cutting (`: foo, bar`).
    detail: String,
    /// When this kind of progress began.
    started: Instant,
}

/// Everything `ship` prints for people while it works: see the module
/// documentation.
pub struct Shell {
    out: Box<dyn Write + Send>,
    verbosity: Verbosity,
    color: bool,
    progress: bool,
    fixed_width: Option<usize>,
    /// Asks the terminal for its width.
    width: Box<dyn FnMut() -> Option<usize> + Send>,
    /// The last answer worth keeping, and when it was given.
    width_cache: Option<(Instant, usize)>,
    now: Box<dyn FnMut() -> Instant + Send>,
    /// The progress to show, if any is under way.
    bar: Option<Bar>,
    /// Jobs held back for memory: how many, and the bytes available.
    waiting: Option<(usize, u64)>,
    /// The bar as it is on the terminal now, when it is.
    drawn: Option<String>,
    last_draw: Option<Instant>,
}

impl Shell {
    /// A shell on stderr: `verbosity` from the command line, `color` its
    /// `--color`, `cfg` the cargo configuration.
    pub fn stderr(verbosity: Verbosity, color: Option<ColorChoice>, cfg: &Config) -> Shell {
        use std::io::IsTerminal;
        let stderr = std::io::stderr();
        let term = Term::detect(
            color,
            cfg,
            |name| std::env::var(name).ok(),
            stderr.is_terminal(),
        );
        Shell::new(Box::new(stderr), verbosity, term)
    }

    /// A shell writing to `out`, which is told by `term` what it may do.
    /// The clock is the system's and the width the terminal's, `COLUMNS`
    /// or 80: see [`Shell::with_clock`] and [`Shell::with_width`].
    pub fn new(out: Box<dyn Write + Send>, verbosity: Verbosity, term: Term) -> Shell {
        Shell {
            out,
            verbosity,
            color: term.color,
            progress: term.progress && verbosity != Verbosity::Quiet,
            fixed_width: term.width,
            width: Box::new(|| {
                terminal_width().or_else(|| {
                    let columns = std::env::var("COLUMNS").ok()?;
                    columns.trim().parse().ok().filter(|c: &usize| *c > 0)
                })
            }),
            width_cache: None,
            now: Box::new(Instant::now),
            bar: None,
            waiting: None,
            drawn: None,
            last_draw: None,
        }
    }

    /// Replaces the clock (for tests).
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn with_clock(mut self, now: impl FnMut() -> Instant + Send + 'static) -> Shell {
        self.now = Box::new(now);
        self
    }

    /// Replaces what asks the terminal for its width (for tests). It is
    /// asked once a second at most while the bar is drawn; `None` means 80
    /// columns.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn with_width(mut self, width: impl FnMut() -> Option<usize> + Send + 'static) -> Shell {
        self.width = Box::new(width);
        self
    }

    /// How much is being said.
    pub fn verbosity(&self) -> Verbosity {
        self.verbosity
    }

    /// Whether what is printed is coloured: what to give
    /// [`crate::rustc::diag`] when rendering for [`Shell::diagnostics`].
    pub fn color(&self) -> bool {
        self.color
    }

    /// A status line: `verb` in bold green, right-aligned in twelve
    /// columns, then `message`. Not when quiet.
    pub fn status(&mut self, verb: &str, message: impl Display) {
        if self.verbosity != Verbosity::Quiet {
            let line = format!("{} {message}\n", self.header(verb, GREEN));
            self.print(&line);
        }
    }

    /// A status line for `-v` only.
    pub fn verbose_status(&mut self, verb: &str, message: impl Display) {
        if self.verbosity >= Verbosity::Verbose {
            self.status(verb, message);
        }
    }

    /// `   Compiling foo v1.0.0 (/path)`: `what` is the package as cargo
    /// names it.
    pub fn compiling(&mut self, what: impl Display) {
        self.status("Compiling", what);
    }

    /// `    Checking foo v1.0.0 (/path)`.
    pub fn checking(&mut self, what: impl Display) {
        self.status("Checking", what);
    }

    /// `       Fresh foo v1.0.0`: nothing to do for a package. `-v` only.
    pub fn fresh(&mut self, what: impl Display) {
        self.verbose_status("Fresh", what);
    }

    /// ``     Running `target/debug/app args` ``: the program `ship run` or
    /// `ship test` starts, its arguments escaped for a shell
    /// ([`command_line`]).
    pub fn running<A: AsRef<OsStr>>(&mut self, program: &OsStr, args: &[A]) {
        self.status("Running", format_args!("`{}`", command_line(program, args)));
    }

    /// ``     Running `rustc --crate-name foo ...` ``: a command of the
    /// build. `-v` only.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn running_verbose<A: AsRef<OsStr>>(&mut self, program: &OsStr, args: &[A]) {
        if self.verbosity >= Verbosity::Verbose {
            self.running(program, args);
        }
    }

    /// ``    Finished `dev` profile [unoptimized + debuginfo] target(s) in
    /// 1.23s``: `profile` is the name, `description` what is between the
    /// brackets.
    pub fn finished(&mut self, profile: &str, description: &str, elapsed: Duration) {
        self.status(
            "Finished",
            format_args!(
                "`{profile}` profile [{description}] target(s) in {}",
                human_duration(elapsed)
            ),
        );
    }

    /// Whether a progress bar is drawn: the terminal is one and nothing
    /// turned the bar off.
    pub fn shows_progress(&self) -> bool {
        self.progress
    }

    /// `  Downloaded 12 crates (1.2 MiB) in 0.40s`.
    pub fn downloaded(&mut self, crates: usize, bytes: u64, elapsed: Duration) {
        self.status(
            "Downloaded",
            format_args!(
                "{} ({}) in {}",
                plural(crates, "crate"),
                human_bytes(bytes),
                human_duration(elapsed)
            ),
        );
    }

    /// `warning: message`, the word in bold yellow. Not when quiet.
    pub fn warning(&mut self, message: impl Display) {
        if self.verbosity != Verbosity::Quiet {
            self.labelled("warning", YELLOW, &message);
        }
    }

    /// `error: message`, the word in bold red. Always printed.
    pub fn error(&mut self, message: impl Display) {
        self.labelled("error", RED, &message);
    }

    /// `note: message`, the word in bold cyan. Not when quiet.
    pub fn note(&mut self, message: impl Display) {
        if self.verbosity != Verbosity::Quiet {
            self.labelled("note", CYAN, &message);
        }
    }

    /// `help: message`, the word in bold cyan, as cargo writes the advice
    /// below an error or a warning. Not when quiet.
    pub fn help(&mut self, message: impl Display) {
        if self.verbosity != Verbosity::Quiet {
            self.labelled("help", CYAN, &message);
        }
    }

    /// `info: message`, the word in bold, as rustup says what it does. Not
    /// when quiet.
    pub fn info(&mut self, message: impl Display) {
        if self.verbosity != Verbosity::Quiet {
            self.labelled("info", "\x1b[1m", &message);
        }
    }

    /// Prints text made elsewhere as it is: the diagnostics of a compiler
    /// run, already rendered with or without colour (see
    /// [`Shell::color`]), or what a build script wrote. A newline is added
    /// when the text does not end with one; empty text prints nothing.
    /// Printed whatever the verbosity: a quiet build still shows what the
    /// compiler has to say.
    pub fn diagnostics(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if text.ends_with('\n') {
            self.print(text);
        } else {
            self.print(&format!("{text}\n"));
        }
    }

    /// Where the build stands: `done` jobs out of `total` are over, and
    /// `active` are the names of those running (`foo`, `bar(build)`).
    /// Draws or updates the bar when there is one, not more often than
    /// cargo does.
    pub fn build_progress(&mut self, done: usize, total: usize, active: &[&str]) {
        let detail = if active.is_empty() {
            String::new()
        } else {
            format!(": {}", active.join(", "))
        };
        self.set_bar("Building", done, total, detail);
    }

    /// Where the downloads stand: `done` crates out of `total` have
    /// arrived, and `bytes` have been received so far.
    pub fn download_progress(&mut self, done: usize, total: usize, bytes: u64) {
        let detail = format!(": {}", human_bytes(bytes));
        self.set_bar("Downloading", done, total, detail);
    }

    /// The scheduler holds `held` jobs back until more than `available`
    /// bytes of memory are free (its `Event::Waiting` with `Hold::Memory`).
    /// Shown at the end of the bar, ` (3 waiting for memory, 1.1 GiB
    /// free)`; nothing is printed where there is no bar.
    pub fn waiting_for_memory(&mut self, held: usize, available: u64) {
        self.waiting = Some((held, available));
        self.tick();
    }

    /// Nothing is held back any more (the scheduler's `Event::Resumed`).
    pub fn resumed(&mut self) {
        self.waiting = None;
        self.tick();
    }

    /// The work the bar was for is over: takes it off the terminal.
    pub fn finish_progress(&mut self) {
        self.bar = None;
        self.waiting = None;
        self.last_draw = None;
        if self.drawn.take().is_some() {
            self.write(ERASE);
        }
    }

    /// `verb` right-aligned in twelve columns, coloured if colour is on.
    fn header(&self, verb: &str, color: &str) -> String {
        if self.color {
            format!("{color}{verb:>12}{RESET}")
        } else {
            format!("{verb:>12}")
        }
    }

    fn labelled(&mut self, label: &str, color: &str, message: &dyn Display) {
        let line = if self.color {
            format!("{color}{label}{RESET}: {message}\n")
        } else {
            format!("{label}: {message}\n")
        };
        self.print(&line);
    }

    /// Writes `text`, which ends with a newline, above the bar: in one
    /// write, the bar is erased, the text printed and the bar drawn again.
    fn print(&mut self, text: &str) {
        match &self.drawn {
            None => self.write(text),
            Some(bar) => {
                let all = format!("{ERASE}{text}{bar}\r");
                self.write(&all);
            }
        }
    }

    /// One write. An error (stderr closed) is nothing to report, and there
    /// would be nowhere to report it.
    fn write(&mut self, text: &str) {
        let _ = self.out.write_all(text.as_bytes());
        let _ = self.out.flush();
    }

    fn set_bar(&mut self, verb: &'static str, done: usize, total: usize, detail: String) {
        if !self.progress {
            return;
        }
        let started = match &self.bar {
            Some(bar) if bar.verb == verb => bar.started,
            _ => {
                // Another kind of work: its bar waits its turn like the
                // first.
                self.last_draw = None;
                (self.now)()
            }
        };
        self.bar = Some(Bar {
            verb,
            done,
            total,
            detail,
            started,
        });
        self.tick();
    }

    /// Draws the bar if there is one to draw, it changed, and it is time.
    fn tick(&mut self) {
        if !self.progress {
            return;
        }
        let Some(bar) = &self.bar else {
            return;
        };
        let now = (self.now)();
        let due = match self.last_draw {
            None => now.saturating_duration_since(bar.started) >= FIRST_DRAW,
            Some(last) => now.saturating_duration_since(last) >= REDRAW,
        };
        if !due {
            return;
        }
        let width = self.terminal_columns(now);
        let Some(bar) = &self.bar else {
            return;
        };
        let Some(line) = bar_line(bar, self.waiting, width) else {
            return;
        };
        let line = format!("{} {line}", self.header(bar.verb, CYAN));
        self.last_draw = Some(now);
        if self.drawn.as_ref() != Some(&line) {
            let all = format!("{ERASE}{line}\r");
            self.write(&all);
            self.drawn = Some(line);
        }
    }

    /// The width to draw for: the configured one, or the terminal's, asked
    /// once in a while.
    fn terminal_columns(&mut self, now: Instant) -> usize {
        if let Some(width) = self.fixed_width {
            return width;
        }
        match self.width_cache {
            Some((at, width)) if now.saturating_duration_since(at) < WIDTH_TTL => width,
            _ => {
                let width = (self.width)().unwrap_or(DEFAULT_WIDTH);
                self.width_cache = Some((now, width));
                width
            }
        }
    }
}

/// The bar after its verb, for a terminal of `width` columns: cargo's
/// `[=====>     ] 12/104: names...`. `None` when the terminal is too narrow
/// for any bar.
fn bar_line(bar: &Bar, waiting: Option<(usize, u64)>, width: usize) -> Option<String> {
    // As cargo lays it out: the bar and its count within 50 columns, the
    // names in what is left, two columns kept free.
    let stats = format!(" {}/{}", bar.done, bar.total);
    let inner = width.min(50).checked_sub(stats.len() + 2 + HEADER + 2)?;
    let ratio = if bar.total == 0 {
        0.0
    } else {
        (bar.done as f64 / bar.total as f64).min(1.0)
    };
    let filled = (inner as f64 * ratio) as usize;
    let mut line = String::with_capacity(width);
    line.push('[');
    if filled > 0 {
        line.push_str(&"=".repeat(filled - 1));
        line.push(if bar.done >= bar.total { '=' } else { '>' });
    }
    line.push_str(&" ".repeat(inner - filled));
    line.push(']');
    line.push_str(&stats);

    let room = width.saturating_sub(line.len() + HEADER + 2);
    let waiting = waiting.map(|(held, available)| {
        format!(
            " ({held} waiting for memory, {} free)",
            human_bytes(available)
        )
    });
    match waiting {
        // The wait matters more than the names: they give way to it.
        Some(waiting) if waiting.len() <= room => {
            line.push_str(&shorten(&bar.detail, room - waiting.len()));
            line.push_str(&waiting);
        }
        _ => line.push_str(&shorten(&bar.detail, room)),
    }
    Some(line)
}

/// `text` if it fits in `room` columns, else as much of it as fits before
/// `...`; nothing when there is no room for more than the dots.
fn shorten(text: &str, room: usize) -> String {
    if room <= 3 {
        return String::new();
    }
    if text.chars().count() <= room {
        return text.to_string();
    }
    let mut short: String = text.chars().take(room - 3).collect();
    short.push_str("...");
    short
}

/// A duration as cargo writes it: `1.23s`, and `2m 03s` from a minute on.
pub fn human_duration(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    if secs >= 60 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{}.{:02}s", secs, elapsed.subsec_nanos() / 10_000_000)
    }
}

/// A size in bytes for people: `512 B`, `1.2 MiB`, `3.4 GiB`.
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    // 1023.95 and more would print as "1024.0".
    while value >= 1023.95 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// A count and its noun, in the plural unless there is one: `1 crate`,
/// `12 crates`, `0 crates`.
pub fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("{count} {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

/// A command as cargo shows it between backticks: the program and its
/// arguments, each escaped for the shell of the platform where it needs to
/// be ([`escape_unix`], [`escape_windows`]), with spaces between.
pub fn command_line<A: AsRef<OsStr>>(program: &OsStr, args: &[A]) -> String {
    let escape = if cfg!(windows) {
        escape_windows
    } else {
        escape_unix
    };
    let mut line = escape(&program.to_string_lossy());
    for arg in args {
        line.push(' ');
        line.push_str(&escape(&arg.as_ref().to_string_lossy()));
    }
    line
}

/// An argument for a POSIX shell, as cargo escapes it: as it is when made
/// of letters, digits and `-_=/,.+` only, else between single quotes, with
/// `'` and `!` taken out of the quotes and escaped.
pub fn escape_unix(arg: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_=/,.+".contains(c);
    if !arg.is_empty() && arg.chars().all(plain) {
        return arg.to_string();
    }
    let mut escaped = String::with_capacity(arg.len() + 2);
    escaped.push('\'');
    for c in arg.chars() {
        if c == '\'' || c == '!' {
            escaped.push_str("'\\");
            escaped.push(c);
            escaped.push('\'');
        } else {
            escaped.push(c);
        }
    }
    escaped.push('\'');
    escaped
}

/// An argument for a Windows command line, as cargo escapes it: as it is
/// unless empty or holding a space, a tab, a newline or a `"`, else
/// between double quotes, with `"` and the backslashes before one escaped
/// by backslashes.
pub fn escape_windows(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '"']) {
        return arg.to_string();
    }
    let mut escaped = String::with_capacity(arg.len() + 2);
    escaped.push('"');
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                escaped.push_str(&"\\".repeat(backslashes * 2 + 1));
                escaped.push('"');
                backslashes = 0;
            }
            _ => {
                escaped.push_str(&"\\".repeat(backslashes));
                escaped.push(c);
                backslashes = 0;
            }
        }
    }
    // Those before the closing quote would escape it.
    escaped.push_str(&"\\".repeat(backslashes * 2));
    escaped.push('"');
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// What a test shell wrote, write by write.
    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<String>>>);

    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let text = String::from_utf8(buf.to_vec()).unwrap();
            self.0.lock().unwrap().push(text);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Sink {
        /// The writes since the last call.
        fn take(&self) -> Vec<String> {
            std::mem::take(&mut self.0.lock().unwrap())
        }
    }

    /// A clock that tests move.
    #[derive(Clone)]
    struct Clock(Arc<Mutex<Instant>>);

    impl Clock {
        fn advance(&self, millis: u64) {
            *self.0.lock().unwrap() += Duration::from_millis(millis);
        }
    }

    const PLAIN: Term = Term {
        color: false,
        progress: false,
        width: None,
    };

    const BAR: Term = Term {
        color: false,
        progress: true,
        width: None,
    };

    fn shell(verbosity: Verbosity, term: Term, width: usize) -> (Shell, Sink, Clock) {
        let sink = Sink::default();
        let clock = Clock(Arc::new(Mutex::new(Instant::now())));
        let time = clock.clone();
        let shell = Shell::new(Box::new(sink.clone()), verbosity, term)
            .with_clock(move || *time.0.lock().unwrap())
            .with_width(move || Some(width));
        (shell, sink, clock)
    }

    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            vars.iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn status_lines_without_colour() {
        let (mut sh, out, _) = shell(Verbosity::Normal, PLAIN, 80);
        sh.compiling("foo v1.0.0 (/path)");
        sh.checking("bar v0.1.0");
        sh.finished(
            "dev",
            "unoptimized + debuginfo",
            Duration::from_millis(1234),
        );
        sh.running(OsStr::new("target/debug/app"), &["--flag", "c"]);
        sh.downloaded(12, 1_258_291, Duration::from_millis(400));
        sh.downloaded(1, 100, Duration::from_secs(123));
        sh.status("Installing", "toolchain 1.95.0");
        sh.warning("unused manifest key: x");
        sh.error("could not compile `foo`");
        sh.note("see above");
        assert_eq!(
            out.take(),
            [
                "   Compiling foo v1.0.0 (/path)\n",
                "    Checking bar v0.1.0\n",
                "    Finished `dev` profile [unoptimized + debuginfo] target(s) in 1.23s\n",
                "     Running `target/debug/app --flag c`\n",
                "  Downloaded 12 crates (1.2 MiB) in 0.40s\n",
                "  Downloaded 1 crate (100 B) in 2m 03s\n",
                "  Installing toolchain 1.95.0\n",
                "warning: unused manifest key: x\n",
                "error: could not compile `foo`\n",
                "note: see above\n",
            ]
        );
    }

    #[test]
    fn status_lines_with_colour() {
        let term = Term {
            color: true,
            ..PLAIN
        };
        let (mut sh, out, _) = shell(Verbosity::Normal, term, 80);
        assert!(sh.color());
        sh.compiling("foo v1.0.0");
        sh.warning("w");
        sh.error("e");
        sh.note("n");
        sh.diagnostics("\x1b[1merror\x1b[0m: as given\n");
        assert_eq!(
            out.take(),
            [
                "\x1b[1m\x1b[92m   Compiling\x1b[0m foo v1.0.0\n",
                "\x1b[1m\x1b[33mwarning\x1b[0m: w\n",
                "\x1b[1m\x1b[91merror\x1b[0m: e\n",
                "\x1b[1m\x1b[96mnote\x1b[0m: n\n",
                "\x1b[1merror\x1b[0m: as given\n",
            ]
        );
    }

    #[test]
    fn quiet_prints_errors_and_diagnostics_only() {
        let (mut sh, out, clock) = shell(Verbosity::Quiet, BAR, 80);
        sh.compiling("foo");
        sh.fresh("foo");
        sh.running(OsStr::new("x"), &[] as &[&str]);
        sh.running_verbose(OsStr::new("x"), &[] as &[&str]);
        sh.finished("dev", "x", Duration::ZERO);
        sh.warning("w");
        sh.note("n");
        sh.build_progress(1, 2, &["foo"]);
        clock.advance(1000);
        sh.build_progress(1, 2, &["foo"]);
        sh.waiting_for_memory(1, 0);
        sh.finish_progress();
        assert_eq!(out.take(), [] as [&str; 0]);
        sh.error("e");
        sh.diagnostics("warning: unused\n --> src/lib.rs:1:1");
        sh.diagnostics("");
        assert_eq!(
            out.take(),
            ["error: e\n", "warning: unused\n --> src/lib.rs:1:1\n"]
        );
    }

    #[test]
    fn verbose_adds_fresh_and_commands() {
        let (mut sh, out, _) = shell(Verbosity::Normal, PLAIN, 80);
        sh.fresh("foo v1.0.0");
        sh.running_verbose(OsStr::new("rustc"), &["--crate-name", "foo"]);
        sh.verbose_status("Dirty", "foo");
        assert_eq!(out.take(), [] as [&str; 0]);

        for verbosity in [Verbosity::Verbose, Verbosity::VeryVerbose] {
            let (mut sh, out, _) = shell(verbosity, PLAIN, 80);
            assert_eq!(sh.verbosity(), verbosity);
            sh.fresh("foo v1.0.0");
            sh.running_verbose(
                OsStr::new("rustc"),
                &["--crate-name", "foo", "--cfg", "feature=\"std\"", ""],
            );
            let expected = if cfg!(windows) {
                "     Running `rustc --crate-name foo --cfg \"feature=\\\"std\\\"\" \"\"`\n"
            } else {
                "     Running `rustc --crate-name foo --cfg 'feature=\"std\"' ''`\n"
            };
            assert_eq!(out.take(), ["       Fresh foo v1.0.0\n", expected]);
        }
    }

    #[test]
    fn verbosity_from_flags() {
        assert_eq!(Verbosity::from_flags(0, false), Verbosity::Normal);
        assert_eq!(Verbosity::from_flags(1, false), Verbosity::Verbose);
        assert_eq!(Verbosity::from_flags(2, false), Verbosity::VeryVerbose);
        assert_eq!(Verbosity::from_flags(9, false), Verbosity::VeryVerbose);
        assert_eq!(Verbosity::from_flags(0, true), Verbosity::Quiet);
        assert_eq!(Verbosity::from_flags(1, true), Verbosity::Quiet);
    }

    #[test]
    fn no_bar_where_it_is_off() {
        let (mut sh, out, clock) = shell(Verbosity::Normal, PLAIN, 80);
        sh.build_progress(0, 10, &["foo"]);
        clock.advance(1000);
        sh.build_progress(1, 10, &["foo"]);
        sh.download_progress(1, 3, 100);
        sh.waiting_for_memory(3, 1 << 30);
        sh.resumed();
        sh.compiling("foo");
        sh.finish_progress();
        // Not a word about the wait, and no escape sequence at all.
        assert_eq!(out.take(), ["   Compiling foo\n"]);
    }

    #[test]
    fn bar_is_drawn_after_half_a_second_then_every_tenth() {
        let (mut sh, out, clock) = shell(Verbosity::Normal, BAR, 80);
        sh.build_progress(0, 104, &["foo"]);
        clock.advance(499);
        sh.build_progress(1, 104, &["foo"]);
        assert_eq!(out.take(), [] as [&str; 0]);
        clock.advance(1);
        sh.build_progress(12, 104, &["foo", "bar(build)", "baz"]);
        // 48 columns for the verb, the bar and the count; the names after.
        let first =
            "\x1b[K    Building [==>                       ] 12/104: foo, bar(build), baz\r";
        assert_eq!(out.take(), [first]);
        assert_eq!(
            first.len() - "\x1b[K\r".len(),
            48 + ": foo, bar(build), baz".len()
        );

        // Too soon.
        clock.advance(99);
        sh.build_progress(13, 104, &["foo"]);
        assert_eq!(out.take(), [] as [&str; 0]);
        clock.advance(1);
        sh.build_progress(52, 104, &["foo"]);
        assert_eq!(
            out.take(),
            ["\x1b[K    Building [============>             ] 52/104: foo\r"]
        );
        // Nothing changed: nothing written.
        clock.advance(500);
        sh.build_progress(52, 104, &["foo"]);
        assert_eq!(out.take(), [] as [&str; 0]);
        clock.advance(500);
        sh.build_progress(104, 104, &[]);
        assert_eq!(
            out.take(),
            ["\x1b[K    Building [=========================] 104/104\r"]
        );
        sh.finish_progress();
        assert_eq!(out.take(), ["\x1b[K"]);
        // Once.
        sh.finish_progress();
        assert_eq!(out.take(), [] as [&str; 0]);
    }

    #[test]
    fn quick_work_never_shows_a_bar() {
        let (mut sh, out, clock) = shell(Verbosity::Normal, BAR, 80);
        sh.build_progress(0, 3, &["a"]);
        clock.advance(200);
        sh.compiling("a");
        sh.build_progress(3, 3, &[]);
        sh.finish_progress();
        assert_eq!(out.take(), ["   Compiling a\n"]);
    }

    #[test]
    fn lines_go_above_the_bar_in_one_write() {
        let term = Term { color: true, ..BAR };
        let (mut sh, out, clock) = shell(Verbosity::Normal, term, 80);
        sh.build_progress(0, 4, &["foo"]);
        clock.advance(500);
        sh.build_progress(1, 4, &["foo"]);
        let bar = "\x1b[1m\x1b[96m    Building\x1b[0m [======>                      ] 1/4: foo";
        assert_eq!(out.take(), [format!("\x1b[K{bar}\r")]);

        sh.compiling("bar v1.0.0");
        sh.diagnostics("warning: unused variable\n  |\n");
        sh.error("boom");
        assert_eq!(
            out.take(),
            [
                format!("\x1b[K\x1b[1m\x1b[92m   Compiling\x1b[0m bar v1.0.0\n{bar}\r"),
                format!("\x1b[Kwarning: unused variable\n  |\n{bar}\r"),
                format!("\x1b[K\x1b[1m\x1b[91merror\x1b[0m: boom\n{bar}\r"),
            ]
        );

        // Once the bar is gone, lines are plain lines again.
        sh.finish_progress();
        sh.finished("dev", "unoptimized", Duration::from_secs(61));
        assert_eq!(
            out.take(),
            [
                "\x1b[K",
                "\x1b[1m\x1b[92m    Finished\x1b[0m `dev` profile [unoptimized] target(s) in 1m 01s\n"
            ]
        );
    }

    #[test]
    fn names_are_cut_to_the_width() {
        let draw = |width: usize, names: &[&str]| {
            let (mut sh, out, clock) = shell(Verbosity::Normal, BAR, width);
            sh.build_progress(0, 104, names);
            clock.advance(500);
            sh.build_progress(12, 104, names);
            let mut writes = out.take();
            assert!(writes.len() <= 1);
            writes.pop().map(|w| {
                let line = w
                    .strip_prefix("\x1b[K")
                    .unwrap()
                    .strip_suffix('\r')
                    .unwrap();
                assert!(line.len() <= width, "{line:?} is wider than {width}");
                line.to_string()
            })
        };
        let names = ["foo", "bar(build)", "baz", "a-long-crate-name"];
        assert_eq!(
            draw(200, &names).unwrap(),
            "    Building [==>                       ] 12/104: foo, bar(build), baz, a-long-crate-name"
        );
        assert_eq!(
            draw(80, &names).unwrap(),
            "    Building [==>                       ] 12/104: foo, bar(build), baz, a-l..."
        );
        assert_eq!(
            draw(60, &names).unwrap(),
            "    Building [==>                       ] 12/104: foo, ..."
        );
        // No room for more than the dots: no names.
        assert_eq!(
            draw(53, &names).unwrap(),
            "    Building [==>                       ] 12/104"
        );
        // Narrower than cargo's 50 columns: a shorter bar.
        assert_eq!(draw(30, &names).unwrap(), "    Building [      ] 12/104");
        assert_eq!(draw(25, &names).unwrap(), "    Building [ ] 12/104");
        assert_eq!(draw(24, &names).unwrap(), "    Building [] 12/104");
        // Too narrow for a bar.
        assert_eq!(draw(23, &names), None);
        assert_eq!(draw(1, &names), None);
    }

    #[test]
    fn width_is_asked_once_a_second_and_may_be_fixed() {
        let sink = Sink::default();
        let clock = Clock(Arc::new(Mutex::new(Instant::now())));
        let time = clock.clone();
        let asked = Arc::new(Mutex::new(0));
        let count = asked.clone();
        let mut sh = Shell::new(Box::new(sink.clone()), Verbosity::Normal, BAR)
            .with_clock(move || *time.0.lock().unwrap())
            .with_width(move || {
                *count.lock().unwrap() += 1;
                None
            });
        sh.build_progress(0, 9, &[]);
        for done in 1..=9 {
            clock.advance(500);
            sh.build_progress(done, 9, &[]);
        }
        // Nine draws over four seconds and a half.
        assert_eq!(sink.take().len(), 9);
        assert_eq!(*asked.lock().unwrap(), 5);

        // `term.progress.width` is not the terminal's to change.
        let term = Term {
            width: Some(40),
            ..BAR
        };
        let (mut sh, out, clock) = shell(Verbosity::Normal, term, 200);
        sh.build_progress(0, 104, &["foo", "bar"]);
        clock.advance(500);
        sh.build_progress(12, 104, &["foo", "bar", "baz", "quux"]);
        assert_eq!(
            out.take(),
            ["\x1b[K    Building [>               ] 12/104\r"]
        );
    }

    #[test]
    fn memory_wait_is_shown_on_the_bar() {
        let (mut sh, out, clock) = shell(Verbosity::Normal, BAR, 120);
        sh.build_progress(0, 104, &["foo"]);
        clock.advance(500);
        sh.build_progress(12, 104, &["foo", "bar(build)"]);
        out.take();
        clock.advance(100);
        sh.waiting_for_memory(3, 1_181_116_006);
        assert_eq!(
            out.take(),
            [
                "\x1b[K    Building [==>                       ] 12/104: foo, bar(build) (3 waiting for memory, 1.1 GiB free)\r"
            ]
        );
        // Rate limited like the rest.
        sh.waiting_for_memory(3, 2 << 30);
        assert_eq!(out.take(), [] as [&str; 0]);
        clock.advance(100);
        sh.resumed();
        assert_eq!(
            out.take(),
            ["\x1b[K    Building [==>                       ] 12/104: foo, bar(build)\r"]
        );

        // The names give way to it.
        let (mut sh, out, clock) = shell(Verbosity::Normal, BAR, 100);
        sh.waiting_for_memory(2, 512 << 20);
        sh.build_progress(0, 104, &[]);
        clock.advance(500);
        sh.build_progress(12, 104, &["foo", "bar(build)", "a-long-crate-name"]);
        let writes = out.take();
        assert_eq!(
            writes,
            [
                "\x1b[K    Building [==>                       ] 12/104: foo, b... (2 waiting for memory, 512.0 MiB free)\r"
            ]
        );
        assert_eq!(writes[0].len() - "\x1b[K\r".len(), 98);
        // And it goes when even it does not fit.
        let (mut sh, out, clock) = shell(Verbosity::Normal, BAR, 60);
        sh.waiting_for_memory(2, 512 << 20);
        sh.build_progress(0, 104, &[]);
        clock.advance(500);
        sh.build_progress(12, 104, &["foo"]);
        assert_eq!(
            out.take(),
            ["\x1b[K    Building [==>                       ] 12/104: foo\r"]
        );
        // The wait is over with the work.
        sh.finish_progress();
        sh.build_progress(0, 2, &[]);
        clock.advance(500);
        sh.build_progress(1, 2, &[]);
        assert_eq!(
            out.take(),
            [
                "\x1b[K",
                "\x1b[K    Building [=============>               ] 1/2\r"
            ]
        );
    }

    #[test]
    fn downloads_have_their_bar() {
        let (mut sh, out, clock) = shell(Verbosity::Normal, BAR, 80);
        sh.download_progress(0, 12, 0);
        clock.advance(500);
        sh.download_progress(3, 12, 1_258_291);
        assert_eq!(
            out.take(),
            ["\x1b[K Downloading [======>                     ] 3/12: 1.2 MiB\r"]
        );
        // The build that follows starts its own half second.
        clock.advance(100);
        sh.build_progress(0, 5, &["foo"]);
        assert_eq!(out.take(), [] as [&str; 0]);
        clock.advance(500);
        sh.build_progress(0, 5, &["foo"]);
        assert_eq!(
            out.take(),
            ["\x1b[K    Building [                             ] 0/5: foo\r"]
        );
        // An empty graph is not a division by zero.
        clock.advance(100);
        sh.build_progress(0, 0, &[]);
        assert_eq!(
            out.take(),
            ["\x1b[K    Building [                             ] 0/0\r"]
        );
    }

    #[test]
    fn detection() {
        let none = Config::default();
        // A terminal gets colour and a bar; a pipe neither.
        assert_eq!(
            Term::detect(None, &none, env(&[]), true),
            Term {
                color: true,
                progress: true,
                width: None
            }
        );
        assert_eq!(Term::detect(None, &none, env(&[]), false), PLAIN);
        // Not a dumb terminal, and not in CI.
        assert_eq!(
            Term::detect(None, &none, env(&[("TERM", "dumb")]), true),
            PLAIN
        );
        for ci in ["CI", "TF_BUILD"] {
            let term = Term::detect(None, &none, env(&[(ci, "true")]), true);
            assert!(term.color && !term.progress);
        }
        // Unless forced, by a variable or by the file; the variable wins,
        // and ship's over cargo's.
        let term = Term::detect(
            None,
            &none,
            env(&[("CI", "1"), ("CARGO_TERM_PROGRESS_WHEN", "always")]),
            false,
        );
        assert!(term.progress && !term.color);
        let cfg = Config::from_toml("[term]\nprogress = { when = 'always', width = 60 }").unwrap();
        assert_eq!(
            Term::detect(None, &cfg, env(&[]), false),
            Term {
                color: false,
                progress: true,
                width: Some(60)
            }
        );
        let term = Term::detect(
            None,
            &cfg,
            env(&[
                ("CARGO_TERM_PROGRESS_WHEN", "never"),
                ("CARGO_TERM_PROGRESS_WIDTH", "100"),
                ("SHIP_TERM_PROGRESS_WIDTH", "120"),
            ]),
            true,
        );
        assert_eq!(
            term,
            Term {
                color: true,
                progress: false,
                width: Some(120)
            }
        );
        let cfg = Config::from_toml("[term]\nprogress.when = 'never'\nprogress.width = 0").unwrap();
        assert_eq!(
            Term::detect(None, &cfg, env(&[]), true),
            Term {
                color: true,
                progress: false,
                width: None
            }
        );

        // `term.color`: after the flag and the variables, before `auto`.
        let cfg = Config::from_toml("[term]\ncolor = 'always'").unwrap();
        assert!(Term::detect(None, &cfg, env(&[]), false).color);
        assert!(!Term::detect(Some(ColorChoice::Never), &cfg, env(&[]), true).color);
        assert!(!Term::detect(None, &cfg, env(&[("CARGO_TERM_COLOR", "never")]), true).color);
        assert!(Term::detect(None, &cfg, env(&[("CARGO_TERM_COLOR", "what")]), false).color);
        let cfg = Config::from_toml("[term]\ncolor = 'never'").unwrap();
        assert!(!Term::detect(None, &cfg, env(&[]), true).color);
        assert!(Term::detect(Some(ColorChoice::Always), &cfg, env(&[]), false).color);
    }

    #[test]
    fn durations() {
        assert_eq!(human_duration(Duration::ZERO), "0.00s");
        assert_eq!(human_duration(Duration::from_millis(1234)), "1.23s");
        assert_eq!(human_duration(Duration::from_millis(1239)), "1.23s");
        assert_eq!(human_duration(Duration::from_millis(59_999)), "59.99s");
        assert_eq!(human_duration(Duration::from_secs(60)), "1m 00s");
        assert_eq!(human_duration(Duration::from_secs(123)), "2m 03s");
        assert_eq!(human_duration(Duration::from_secs(3723)), "62m 03s");
    }

    #[test]
    fn sizes_and_plurals() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(1024), "1.0 KiB");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(1_258_291), "1.2 MiB");
        assert_eq!(human_bytes(1024 * 1024 - 1), "1.0 MiB");
        assert_eq!(human_bytes(3 << 30), "3.0 GiB");
        assert_eq!(human_bytes(u64::MAX), "16.0 EiB");
        assert_eq!(plural(0, "crate"), "0 crates");
        assert_eq!(plural(1, "crate"), "1 crate");
        assert_eq!(plural(12, "crate"), "12 crates");
    }

    #[test]
    fn escaping() {
        for (arg, unix, windows) in [
            ("rustc", "rustc", "rustc"),
            ("--edition=2024", "--edition=2024", "--edition=2024"),
            ("a/b,c.d+e_f-g", "a/b,c.d+e_f-g", "a/b,c.d+e_f-g"),
            ("", "''", "\"\""),
            ("a b", "'a b'", "\"a b\""),
            (
                "feature=\"std\"",
                "'feature=\"std\"'",
                "\"feature=\\\"std\\\"\"",
            ),
            ("it's", "'it'\\''s'", "it's"),
            ("wow!", "'wow'\\!''", "wow!"),
            ("C:\\x\\y", "'C:\\x\\y'", "C:\\x\\y"),
            ("C:\\a b\\", "'C:\\a b\\'", "\"C:\\a b\\\\\""),
            ("a\\\"b c", "'a\\\"b c'", "\"a\\\\\\\"b c\""),
            ("$HOME", "'$HOME'", "$HOME"),
            ("héllo", "'héllo'", "héllo"),
        ] {
            assert_eq!(escape_unix(arg), unix, "{arg:?}");
            assert_eq!(escape_windows(arg), windows, "{arg:?}");
        }
        let line = command_line(OsStr::new("rustc"), &["-C", "opt-level=3"]);
        assert_eq!(line, "rustc -C opt-level=3");
        assert_eq!(command_line(OsStr::new("app"), &[] as &[&str]), "app");
    }

    #[test]
    fn the_real_shell_can_be_made() {
        // Whatever stderr is here, this must not panic, and a width that
        // is known is not zero.
        let sh = Shell::stderr(
            Verbosity::Normal,
            Some(ColorChoice::Never),
            &Config::default(),
        );
        assert!(!sh.color());
        assert_ne!(terminal_width(), Some(0));
    }
}
