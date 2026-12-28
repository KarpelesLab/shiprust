//! The glob patterns of `workspace.members`: `*`, `?` and `[...]` within a
//! path component, and `**` for any number of directories.

use std::path::{Path, PathBuf};

/// Whether `pattern` has anything for [`expand`] to match rather than follow.
pub(super) fn is_pattern(pattern: &str) -> bool {
    pattern.contains(['*', '?', '['])
}

/// Whether one path component matches a pattern of `*` (any run of
/// characters), `?` (any one character) and `[abc]`, `[a-z]`, `[!abc]`
/// (one character in, or with `!` not in, the set). A `[` that is never
/// closed stands for itself.
pub(super) fn matches(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    match_from(&pattern, &name)
}

fn match_from(pattern: &[char], name: &[char]) -> bool {
    let Some(&first) = pattern.first() else {
        return name.is_empty();
    };
    match first {
        '*' => (0..=name.len()).any(|skip| match_from(&pattern[1..], &name[skip..])),
        '?' => !name.is_empty() && match_from(&pattern[1..], &name[1..]),
        '[' => match class(&pattern[1..]) {
            Some((negated, set, rest)) => {
                let Some(&c) = name.first() else {
                    return false;
                };
                in_class(set, c) != negated && match_from(rest, &name[1..])
            }
            None => name.first() == Some(&'[') && match_from(&pattern[1..], &name[1..]),
        },
        c => name.first() == Some(&c) && match_from(&pattern[1..], &name[1..]),
    }
}

/// Splits what follows a `[` into (negated, the set, what follows the `]`).
/// A `]` right after the opening is a member of the set.
fn class(after: &[char]) -> Option<(bool, &[char], &[char])> {
    let negated = after.first() == Some(&'!');
    let set = if negated { &after[1..] } else { after };
    let end = set.iter().skip(1).position(|&c| c == ']')? + 1;
    Some((negated, &set[..end], &set[end + 1..]))
}

fn in_class(set: &[char], c: char) -> bool {
    let mut i = 0;
    while i < set.len() {
        if i + 2 < set.len() && set[i + 1] == '-' {
            if set[i] <= c && c <= set[i + 2] {
                return true;
            }
            i += 3;
        } else {
            if set[i] == c {
                return true;
            }
            i += 1;
        }
    }
    false
}

/// The existing paths `pattern` (relative to `root`, or absolute) stands
/// for, sorted. A pattern without wildcards gives its path when it exists.
pub(super) fn expand(root: &Path, pattern: &str) -> Vec<PathBuf> {
    let mut found = vec![root.to_path_buf()];
    let separators: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };
    for (i, part) in pattern.split(separators).enumerate() {
        if part.is_empty() {
            if i == 0 && pattern.starts_with('/') {
                found = vec![PathBuf::from("/")];
            }
            continue;
        }
        let mut next = Vec::new();
        for dir in found {
            if part == "**" {
                all_dirs(&dir, &mut next);
            } else if is_pattern(part) {
                next.extend(
                    children(&dir)
                        .into_iter()
                        .filter(|(name, _)| matches(part, name))
                        .map(|(_, path)| path),
                );
            } else {
                // `Path::join` replaces `dir` when `part` is a Windows prefix
                // such as `C:`, which is what an absolute pattern needs.
                let path = dir.join(part);
                if path.exists() {
                    next.push(path);
                }
            }
        }
        found = next;
    }
    found.sort();
    found.dedup();
    found
}

/// The entries of `dir` with their names, sorted.
fn children(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<(String, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|e| Some((e.file_name().into_string().ok()?, e.path())))
        .collect();
    out.sort();
    out
}

/// `dir` and every directory below it (not following symbolic links).
fn all_dirs(dir: &Path, out: &mut Vec<PathBuf>) {
    out.push(dir.to_path_buf());
    for (_, path) in children(dir) {
        let is_dir = std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir());
        if is_dir {
            all_dirs(&path, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn components() {
        assert!(matches("*", "anything"));
        assert!(matches("*", ""));
        assert!(matches("ship-*", "ship-core"));
        assert!(!matches("ship-*", "shop-core"));
        assert!(matches("*-core", "ship-core"));
        assert!(matches("a*b*c", "aXXbYYc"));
        assert!(!matches("a*b*c", "aXXbYY"));
        assert!(matches("?at", "cat"));
        assert!(!matches("?at", "at"));
        assert!(matches("[bc]at", "cat"));
        assert!(!matches("[bc]at", "rat"));
        assert!(matches("[a-c]at", "bat"));
        assert!(!matches("[a-c]at", "dat"));
        assert!(matches("[!a-c]at", "dat"));
        assert!(!matches("[!a-c]at", "bat"));
        assert!(matches("[]]x", "]x"));
        assert!(matches("[x", "[x"));
        assert!(!matches("[x", "x"));
        assert!(matches("crate[0-9][0-9]", "crate42"));
    }

    #[test]
    fn detects_patterns() {
        assert!(is_pattern("crates/*"));
        assert!(is_pattern("a?"));
        assert!(is_pattern("[ab]"));
        assert!(!is_pattern("crates/core"));
    }
}
