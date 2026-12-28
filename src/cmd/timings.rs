//! `--timings`: a report of when each unit of a build ran.
//!
//! Cargo writes `cargo-timing.html` into `<target-dir>/cargo-timings/`;
//! `ship` writes `ship-timing.html` there: one page with nothing to load,
//! made of
//!
//! - a few numbers: how long the build took, how many units ran, how many
//!   at once;
//! - a chart with one bar per unit that was compiled, from its start to
//!   its end, in two parts when the unit is a library whose metadata was
//!   ready before its code (the libraries depending on it started at the
//!   seam: [`crate::build`]'s pipelining);
//! - the stretches during which the memory gate, or the lack of a job
//!   token, kept jobs from starting, which cargo does not have;
//! - how many units ran at each moment;
//! - the same as a table.
//!
//! Nothing is said by colour alone: a bar in two parts carries `(metadata
//! 0.50s)` beside it, a failed unit `failed`, and the table has both. The
//! colours have a light and a dark set (`prefers-color-scheme`).
//!
//! Units that were up to date took no time and are only counted.
//!
//! # What differs from cargo
//!
//! - The file is `ship-timing.html`, written anew by each build; there is
//!   no copy with the date in its name.
//! - No CPU usage curve, and nothing is said of the time spent in each
//!   part of the compiler.

use super::compile::{self, Prepared};
use super::{Failure, Session};
use crate::build::{Hold, Outcome, UnitTiming};
use std::fmt::Write;

/// Writes the report of `outcome` and says where it is.
pub fn write(session: &mut Session, prepared: &Prepared, outcome: &Outcome) -> Result<(), Failure> {
    let dir = compile::target_dir(prepared).join("cargo-timings");
    let file = dir.join("ship-timing.html");
    let written = std::fs::create_dir_all(&dir)
        .and_then(|()| std::fs::write(&file, page(outcome, &compile::profile_name(prepared))));
    written.map_err(|e| Failure::new(format!("failed to write `{}`: {e}", file.display())))?;
    session
        .shell
        .status("Timing", format_args!("report saved to {}", file.display()));
    Ok(())
}

/// `text` as HTML text.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            other => out.push(other),
        }
    }
    out
}

/// A duration for people: `0.42s`, `12.3s`, `3m 05s`.
fn seconds(value: f64) -> String {
    if value < 10.0 {
        format!("{value:.2}s")
    } else if value < 60.0 {
        format!("{value:.1}s")
    } else {
        let whole = value.round() as u64;
        format!("{}m {:02}s", whole / 60, whole % 60)
    }
}

/// How many units ran at once, as steps: the time of each change and the
/// count from then on.
fn concurrency(timings: &[UnitTiming]) -> Vec<(f64, usize)> {
    let mut changes: Vec<(f64, i32)> = Vec::new();
    for timing in timings {
        changes.push((timing.start, 1));
        changes.push((timing.end, -1));
    }
    // An end before a start at the same moment: no false peak.
    changes.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    let mut steps = Vec::new();
    let mut running = 0i32;
    for (at, change) in changes {
        running += change;
        steps.push((at, usize::try_from(running).unwrap_or(0)));
    }
    steps
}

/// The distance between the ticks of a time axis that is `total` seconds
/// long.
fn tick_step(total: f64) -> f64 {
    const STEPS: [f64; 14] = [
        0.01, 0.02, 0.05, 0.1, 0.2, 0.5, 1.0, 2.0, 5.0, 10.0, 30.0, 60.0, 300.0, 600.0,
    ];
    STEPS
        .into_iter()
        .find(|step| total / step <= 12.0)
        .unwrap_or(3600.0)
}

const STYLE: &str = "\
:root{--bg:#ffffff;--ink:#191919;--muted:#666666;--grid:#dcdcdc;--front:#257de0;\
--back:#f47230;--failed:#dc3c3d;--hold:#8a6a00;--holdfill:#f2a60026;--line:#4d4d4d}\
@media (prefers-color-scheme:dark){:root{--bg:#191919;--ink:#efefef;--muted:#9c9c9c;\
--grid:#383838;--front:#338ced;--back:#e76624;--failed:#eb6263;--hold:#d28e05;\
--holdfill:#d28e0533;--line:#c4c4c4}}\
body{background:var(--bg);color:var(--ink);font:14px/1.45 system-ui,sans-serif;margin:24px}\
h1{font-size:20px;margin:0 0 4px}h2{font-size:15px;margin:28px 0 8px}\
p.sub{color:var(--muted);margin:0 0 16px}\
.tiles{display:flex;flex-wrap:wrap;gap:12px}\
.tile{border:1px solid var(--grid);border-radius:6px;padding:8px 14px;min-width:110px}\
.tile b{display:block;font-size:20px;font-weight:600}.tile span{color:var(--muted);font-size:12px}\
.legend{display:flex;flex-wrap:wrap;gap:16px;color:var(--muted);font-size:12px;margin:0 0 6px}\
.legend i{display:inline-block;width:12px;height:8px;border-radius:2px;margin-right:6px}\
.scroll{overflow-x:auto}\
svg text{fill:var(--ink);font:11px system-ui,sans-serif}svg text.m{fill:var(--muted)}\
svg .g{stroke:var(--grid);stroke-width:1}\
svg rect.f{fill:var(--front)}svg rect.b{fill:var(--back)}svg rect.x{fill:var(--failed)}\
svg rect.h{fill:var(--holdfill)}svg line.h{stroke:var(--hold);stroke-width:1;stroke-dasharray:3 3}\
svg text.h{fill:var(--ink)}svg path.c{fill:none;stroke:var(--line);stroke-width:2}\
svg g.u:hover rect{opacity:.75}\
table{border-collapse:collapse;font-size:13px}\
th,td{text-align:left;padding:3px 14px 3px 0;border-bottom:1px solid var(--grid)}\
th{color:var(--muted);font-weight:500}td.n,th.n{text-align:right;font-variant-numeric:tabular-nums}";

/// The page.
fn page(outcome: &Outcome, profile: &str) -> String {
    let timings = &outcome.timings;
    let total = outcome
        .timings
        .iter()
        .map(|timing| timing.end)
        .fold(outcome.elapsed, f64::max)
        .max(0.001);
    let steps = concurrency(timings);
    let peak = steps.iter().map(|(_, count)| *count).max().unwrap_or(0);
    let held = outcome
        .holds
        .iter()
        .fold(0.0, |sum, hold| sum + (hold.end - hold.start));

    let mut out = String::new();
    let _ = write!(
        out,
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>ship build timings</title>\n<style>{STYLE}</style>\n</head>\n<body>\n\
         <h1>Build timings</h1>\n<p class=\"sub\">profile <code>{}</code>, {} of {} units \
         up to date</p>\n",
        escape(profile),
        outcome.fresh,
        outcome.units,
    );
    let tile = |out: &mut String, value: &str, label: &str| {
        let _ = write!(
            out,
            "<div class=\"tile\"><b>{}</b><span>{}</span></div>",
            escape(value),
            escape(label)
        );
    };
    out.push_str("<div class=\"tiles\">");
    tile(&mut out, &seconds(outcome.elapsed), "total time");
    tile(&mut out, &timings.len().to_string(), "units built");
    tile(&mut out, &peak.to_string(), "most at once");
    tile(&mut out, &seconds(held), "held back");
    out.push_str("</div>\n");
    if timings.is_empty() {
        out.push_str("<p>Everything was up to date: nothing was compiled.</p>\n</body>\n</html>\n");
        return out;
    }

    // The chart: a row per unit, the time axis on top.
    const LEFT: f64 = 250.0;
    const RIGHT: f64 = 190.0;
    const ROW: f64 = 18.0;
    const TOP: f64 = 22.0;
    let plot = (total * 90.0).clamp(520.0, 1600.0);
    let width = LEFT + plot + RIGHT;
    let x = |at: f64| LEFT + at / total * plot;
    let rows = timings.len() as f64;
    let height = TOP + rows * ROW + 6.0;
    let step = tick_step(total);
    let axis = |out: &mut String, top: f64, bottom: f64| {
        let mut at = 0.0;
        while at <= total + step * 0.001 {
            let _ = write!(
                out,
                "<line class=\"g\" x1=\"{0:.1}\" y1=\"{top}\" x2=\"{0:.1}\" y2=\"{bottom}\"/>\
                 <text class=\"m\" x=\"{0:.1}\" y=\"{1}\" text-anchor=\"middle\">{2}</text>",
                x(at),
                top - 6.0,
                escape(&seconds(at)),
            );
            at += step;
        }
    };
    let bands = |out: &mut String, holds: &[Hold], top: f64, bottom: f64, label: bool| {
        for hold in holds {
            let (from, to) = (x(hold.start), x(hold.end).max(x(hold.start) + 1.0));
            let why = if hold.memory {
                "waiting for memory"
            } else {
                "waiting for a job token"
            };
            let _ = write!(
                out,
                "<g><title>{why}: {} to {}, up to {} job(s) held</title>\
                 <rect class=\"h\" x=\"{from:.1}\" y=\"{top}\" width=\"{:.1}\" height=\"{}\"/>\
                 <line class=\"h\" x1=\"{from:.1}\" y1=\"{top}\" x2=\"{from:.1}\" y2=\"{bottom}\"/>",
                seconds(hold.start),
                seconds(hold.end),
                hold.held,
                to - from,
                bottom - top,
            );
            if label && to - from > 110.0 {
                let _ = write!(
                    out,
                    "<text class=\"h\" x=\"{:.1}\" y=\"{}\">{why}</text>",
                    from + 4.0,
                    top + 11.0
                );
            }
            out.push_str("</g>");
        }
    };

    out.push_str(
        "<h2>Units</h2>\n<div class=\"legend\">\
         <span><i style=\"background:var(--front)\"></i>compiling (to the metadata, for a \
         library)</span>\
         <span><i style=\"background:var(--back)\"></i>generating code, dependents already \
         started</span>\
         <span><i style=\"background:var(--failed)\"></i>\u{2715} failed</span>\
         <span><i style=\"background:var(--holdfill);outline:1px dashed var(--hold)\"></i>jobs \
         held back (memory gate or job tokens)</span></div>\n",
    );
    let _ = write!(
        out,
        "<div class=\"scroll\"><svg role=\"img\" aria-label=\"When each unit was built\" \
         width=\"{width:.0}\" height=\"{height:.0}\" viewBox=\"0 0 {width:.0} {height:.0}\">"
    );
    axis(&mut out, TOP, height - 6.0);
    bands(&mut out, &outcome.holds, TOP, height - 6.0, true);
    for (row, timing) in timings.iter().enumerate() {
        let y = TOP + row as f64 * ROW + 3.0;
        let name = format!("{} ({})", timing.package, timing.unit);
        let duration = timing.end - timing.start;
        let mut tip = format!(
            "{name}: {} to {} ({})",
            seconds(timing.start),
            seconds(timing.end),
            seconds(duration)
        );
        if let Some(metadata) = timing.metadata {
            let _ = write!(tip, ", metadata after {}", seconds(metadata - timing.start));
        }
        if !timing.ok {
            tip.push_str(", failed");
        }
        // The label is cut to what fits before the bars.
        let shown: String = if name.chars().count() > 38 {
            let cut: String = name.chars().take(37).collect();
            format!("{cut}\u{2026}")
        } else {
            name.clone()
        };
        let _ = write!(
            out,
            "<g class=\"u\"><title>{}</title><text x=\"{:.1}\" y=\"{:.1}\" \
             text-anchor=\"end\">{}</text>",
            escape(&tip),
            LEFT - 8.0,
            y + 9.5,
            escape(&shown),
        );
        let (from, to) = (x(timing.start), x(timing.end));
        let class = if timing.ok { "f" } else { "x" };
        let seam = timing
            .metadata
            .map(x)
            .filter(|seam| timing.ok && *seam > from + 1.0 && *seam < to - 3.0);
        match seam {
            // A gap of the surface's colour between the two parts.
            Some(seam) => {
                let _ = write!(
                    out,
                    "<rect class=\"f\" x=\"{from:.1}\" y=\"{y:.1}\" width=\"{:.1}\" \
                     height=\"12\" rx=\"2\"/><rect class=\"b\" x=\"{:.1}\" y=\"{y:.1}\" \
                     width=\"{:.1}\" height=\"12\" rx=\"2\"/>",
                    seam - from,
                    seam + 2.0,
                    (to - seam - 2.0).max(1.0),
                );
            }
            None => {
                let _ = write!(
                    out,
                    "<rect class=\"{class}\" x=\"{from:.1}\" y=\"{y:.1}\" width=\"{:.1}\" \
                     height=\"12\" rx=\"2\"/>",
                    (to - from).max(1.5),
                );
            }
        }
        // In words what the colours say: the seam, and a failure.
        let mut label = seconds(duration);
        if let (Some(_), Some(metadata)) = (seam, timing.metadata) {
            let _ = write!(label, " (metadata {})", seconds(metadata - timing.start));
        }
        if !timing.ok {
            label.push_str(" \u{2715} failed");
        }
        let _ = write!(
            out,
            "<text class=\"m\" x=\"{:.1}\" y=\"{:.1}\">{}</text></g>",
            to.max(from + 1.5) + 5.0,
            y + 9.5,
            escape(&label),
        );
    }
    out.push_str("</svg></div>\n");

    // How many at once.
    const CHART: f64 = 120.0;
    let top = TOP;
    let bottom = top + CHART;
    let scale = peak.max(1) as f64;
    let level = |count: usize| bottom - count as f64 / scale * CHART;
    let _ = write!(
        out,
        "<h2>Units running at once</h2>\n<div class=\"scroll\"><svg role=\"img\" \
         aria-label=\"How many units ran at each moment\" width=\"{width:.0}\" \
         height=\"{0:.0}\" viewBox=\"0 0 {width:.0} {0:.0}\">",
        bottom + 8.0
    );
    axis(&mut out, top, bottom);
    bands(&mut out, &outcome.holds, top, bottom, false);
    let mut levels = vec![0, peak.div_ceil(2), peak];
    levels.dedup();
    for count in levels {
        let _ = write!(
            out,
            "<line class=\"g\" x1=\"{LEFT}\" y1=\"{0:.1}\" x2=\"{1:.1}\" y2=\"{0:.1}\"/>\
             <text class=\"m\" x=\"{2:.1}\" y=\"{3:.1}\" text-anchor=\"end\">{count}</text>",
            level(count),
            LEFT + plot,
            LEFT - 8.0,
            level(count) + 4.0,
        );
    }
    let mut path = format!("M{:.1} {:.1}", x(0.0), level(0));
    let mut last = 0;
    for (at, count) in &steps {
        let _ = write!(
            path,
            " L{0:.1} {1:.1} L{0:.1} {2:.1}",
            x(*at),
            level(last),
            level(*count)
        );
        last = *count;
    }
    let _ = write!(path, " L{:.1} {:.1}", x(total), level(last));
    let _ = writeln!(
        out,
        "<path class=\"c\" d=\"{path}\"><title>at most {peak} at once</title></path></svg></div>"
    );

    // The table.
    out.push_str(
        "<h2>Table</h2>\n<table>\n<tr><th>Unit</th><th class=\"n\">Start</th>\
         <th class=\"n\">Duration</th><th class=\"n\">Metadata after</th>\
         <th>Result</th></tr>\n",
    );
    let mut longest: Vec<&UnitTiming> = timings.iter().collect();
    longest.sort_by(|a, b| (b.end - b.start).total_cmp(&(a.end - a.start)));
    for timing in longest {
        let _ = writeln!(
            out,
            "<tr><td>{} ({})</td><td class=\"n\">{}</td><td class=\"n\">{}</td>\
             <td class=\"n\">{}</td><td>{}</td></tr>",
            escape(&timing.package),
            escape(&timing.unit),
            seconds(timing.start),
            seconds(timing.end - timing.start),
            timing
                .metadata
                .map_or_else(String::new, |at| seconds(at - timing.start)),
            if timing.ok { "ok" } else { "\u{2715} failed" },
        );
    }
    out.push_str("</table>\n");
    if !outcome.holds.is_empty() {
        out.push_str(
            "<h2>Jobs held back</h2>\n<table>\n<tr><th>Why</th><th class=\"n\">From</th>\
             <th class=\"n\">For</th><th class=\"n\">Jobs held</th></tr>\n",
        );
        for hold in &outcome.holds {
            let _ = writeln!(
                out,
                "<tr><td>{}</td><td class=\"n\">{}</td><td class=\"n\">{}</td>\
                 <td class=\"n\">{}</td></tr>",
                if hold.memory {
                    "not enough memory"
                } else {
                    "no job token"
                },
                seconds(hold.start),
                seconds(hold.end - hold.start),
                hold.held,
            );
        }
        out.push_str("</table>\n");
    }
    out.push_str("</body>\n</html>\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::Status;

    fn timing(unit: &str, start: f64, metadata: Option<f64>, end: f64, ok: bool) -> UnitTiming {
        UnitTiming {
            package: "a<b> v0.1.0".to_string(),
            unit: unit.to_string(),
            start,
            metadata,
            end,
            ok,
        }
    }

    fn outcome(timings: Vec<UnitTiming>, holds: Vec<Hold>) -> Outcome {
        Outcome {
            status: Status::Success,
            exit_code: 0,
            artifacts: Vec::new(),
            rebuilt: Vec::new(),
            units: timings.len() + 2,
            fresh: 2,
            warnings: 0,
            timings,
            holds,
            elapsed: 3.0,
        }
    }

    #[test]
    fn steps_of_concurrency() {
        let timings = [
            timing("lib", 0.0, Some(0.5), 1.0, true),
            timing("bin \"a\"", 0.5, None, 2.0, true),
            timing("test", 1.0, None, 1.5, true),
        ];
        let steps = concurrency(&timings);
        assert_eq!(
            steps,
            [(0.0, 1), (0.5, 2), (1.0, 1), (1.0, 2), (1.5, 1), (2.0, 0)]
        );
        assert_eq!(tick_step(3.0), 0.5);
        assert_eq!(tick_step(0.05), 0.01);
        assert_eq!(tick_step(100_000.0), 3600.0);
        assert_eq!(seconds(0.5), "0.50s");
        assert_eq!(seconds(12.34), "12.3s");
        assert_eq!(seconds(185.0), "3m 05s");
    }

    #[test]
    fn the_page_is_whole_and_escaped() {
        let report = outcome(
            vec![
                timing("lib", 0.0, Some(0.5), 1.0, true),
                timing("bin \"a\"", 1.0, None, 2.5, false),
            ],
            vec![Hold {
                start: 0.2,
                end: 0.4,
                memory: true,
                held: 3,
            }],
        );
        let page = page(&report, "dev");
        assert!(page.starts_with("<!DOCTYPE html>"));
        assert!(page.ends_with("</html>\n"));
        // Nothing to load, and names cannot break the markup.
        assert!(!page.contains("http://") && !page.contains("https://"));
        assert!(page.contains("a&lt;b&gt; v0.1.0 (bin &quot;a&quot;)"));
        assert!(!page.contains("a<b>"));
        assert!(page.contains("metadata after 0.50s"));
        assert!(page.contains("waiting for memory"));
        assert!(page.contains("not enough memory"));
        assert!(page.contains(">\u{2715} failed<"));
        assert!(page.contains("1.00s (metadata 0.50s)"));
        assert!(page.contains("prefers-color-scheme:dark"));
        assert_eq!(page.matches("<svg").count(), page.matches("</svg>").count());
        assert_eq!(page.matches("<g").count(), page.matches("</g>").count());

        let nothing = super::page(&outcome(Vec::new(), Vec::new()), "release");
        assert!(nothing.contains("nothing was compiled"));
        assert!(nothing.ends_with("</html>\n"));
    }
}
