//! Edits a `Cargo.toml` in place, leaving everything that is not edited
//! exactly as the user wrote it: comments, blank lines, the spelling of
//! keys and values, the line endings.
//!
//! A [`Document`] is the text of a manifest. Each edit parses the text
//! with `toml` ([`toml::de::DeTable`], which knows where every key and
//! value is), works out the bytes to replace, and replaces only those.
//! Then the result is parsed again and compared with what the edit means
//! (the same change made to the parsed value): an edit that would give
//! anything else is refused and the document stays as it was. So a shape
//! of manifest this module does not know how to edit is an error, never a
//! damaged file.
//!
//! What goes with an entry is what cargo (`toml_edit`) takes it to be: the
//! comment and blank lines above it, and the comment at the end of its
//! line. They are removed with it; a new entry goes right under the entry
//! it follows.
//!
//! # Tables without a header
//!
//! An entry is added to a table however it is written, where cargo puts
//! it:
//!
//! - with a header (`[dependencies]`): a line under it;
//! - with dotted keys (`dependencies.foo = "1"`, at the top of the file or
//!   under `[target.x]`): one more such line;
//! - inline (`dependencies = { foo = "1" }`): one more entry, last;
//! - known only by its sub-tables (`[dependencies.foo]`): a header of its
//!   own, above the first of them.
//!
//! A key is renamed where it is written, everywhere it is written
//! ([`Document::rename_key`]): in the headers of the tables below it and
//! in the dotted keys that go through it.
//!
//! An inline table that is changed is written again on one line
//! (`{ a = 1, b = 2 }`), as `toml_edit` formats it for cargo: one that
//! spanned several lines loses its line breaks and comments, and keeps its
//! trailing comma with what followed it.
//!
//! # Not supported yet
//!
//! Each is refused with an error:
//!
//! - changing an inline table whose keys are dotted (`{ a.b = 1 }`);
//! - adding an entry to an inline table that ends with a comma;
//! - removing an entry that shares its line with something else.

use std::ops::Range;
use toml::de::{DeTable, DeValue};
use toml::{Table, Value};

/// How a value is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// A string.
    Str,
    /// An array of values: `[1, 2]`.
    Array,
    /// An inline table: `{ a = 1 }`.
    Inline,
    /// A table with a header of its own: `[a]`.
    Header,
    /// A table made by dotted keys: `a.b = 1`.
    Dotted,
    /// A table that only exists as part of the headers of others: the `a`
    /// of `[a.b]`.
    Implicit,
    /// Anything else: a number, a boolean, a date, an array of tables.
    Other,
}

/// A key and its value, with where they are in the text.
#[derive(Debug, Clone)]
struct Node {
    /// The key as written, quotes included.
    key: Range<usize>,
    /// The value; for a table with a header, the header; for a dotted or
    /// implicit table, the key.
    value: Range<usize>,
    shape: Shape,
    /// The entries of a table, in the order of the text.
    children: Vec<(String, Node)>,
    /// The elements of an array.
    elems: Vec<Elem>,
    /// The tables of an array of tables; a path names them by their index.
    tables: Vec<Node>,
}

/// An element of an array.
#[derive(Debug, Clone)]
struct Elem {
    span: Range<usize>,
    /// Its value when it is a string.
    string: Option<String>,
}

impl Node {
    fn child(&self, key: &str) -> Option<&Node> {
        self.children
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, node)| node)
            .or_else(|| self.tables.get(key.parse::<usize>().ok()?))
    }

    /// Whether this is a table whose entries are lines of their own.
    fn is_section(&self) -> bool {
        matches!(self.shape, Shape::Header | Shape::Implicit)
    }

    /// Where what is written of this value under its own header ends: a
    /// table with a header of its own below it does not count.
    fn last_end(&self) -> usize {
        let own = self
            .children
            .iter()
            .filter(|(_, child)| !child.is_section())
            .map(|(_, child)| child.last_end())
            .max()
            .unwrap_or(0);
        match self.shape {
            Shape::Dotted | Shape::Implicit => own,
            _ => own.max(self.value.end),
        }
    }
}

/// Why an edit was not made.
pub type EditError = String;

fn unsupported(what: impl std::fmt::Display) -> EditError {
    format!("editing {what} is not supported yet")
}

/// The text of a TOML document that can be edited in place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Document {
    text: String,
}

/// An array being edited: see [`Document::edit_array`].
#[derive(Debug, Clone)]
pub struct ArrayEdit {
    items: Vec<Item>,
    trailing_comma: bool,
    /// What is between the last comma (or the last element) and the `]`.
    trailing: String,
}

#[derive(Debug, Clone)]
struct Item {
    /// What is between the comma before (or the `[`) and the element.
    prefix: String,
    raw: String,
    /// What is between the element and the comma after it.
    suffix: String,
    string: Option<String>,
}

impl ArrayEdit {
    /// The elements that are strings, with their index.
    pub fn strings(&self) -> Vec<(usize, String)> {
        self.items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| Some((index, item.string.clone()?)))
            .collect()
    }

    /// Removes the element `index`. The comment lines around it move to
    /// what follows, as cargo moves them.
    pub fn remove(&mut self, index: usize) {
        let item = self.items.remove(index);
        let lines_of = |text: &str| text.rsplit_once('\n').map(|(lines, _)| lines.to_string());
        let mut merged = String::new();
        for lines in [lines_of(&item.prefix), lines_of(&item.suffix)]
            .into_iter()
            .flatten()
        {
            merged.push_str(&lines);
            merged.push('\n');
        }
        match self.items.get_mut(index) {
            Some(next) => next.prefix.insert_str(0, &merged),
            None => self.trailing.insert_str(0, &merged),
        }
    }

    /// Makes the element `index` the string `value`.
    pub fn set_string(&mut self, index: usize, value: &str) {
        self.items[index].raw = string_text(value);
        self.items[index].string = Some(value.to_string());
    }

    fn render(&self) -> String {
        let mut out = String::from("[");
        for (index, item) in self.items.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            out.push_str(&item.prefix);
            out.push_str(&item.raw);
            out.push_str(&item.suffix);
        }
        if self.trailing_comma && !self.items.is_empty() {
            out.push(',');
        }
        out.push_str(&self.trailing);
        out.push(']');
        out
    }
}

/// `value` as a TOML basic string.
pub fn string_text(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `key` as a TOML key: bare when it can be, else quoted the way cargo
/// quotes it.
pub fn key_text(key: &str) -> String {
    let bare = !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if bare {
        key.to_string()
    } else if !key.contains('\'')
        && (key.contains('"') || key.contains('\\'))
        && !key.chars().any(char::is_control)
    {
        format!("'{key}'")
    } else {
        string_text(key)
    }
}

/// Where the parts of the dotted key at the start of `text` are; nothing
/// when it is not one.
fn key_parts(text: &str) -> Vec<Range<usize>> {
    let mut parts = Vec::new();
    let mut at = 0;
    loop {
        at += text[at..].len() - text[at..].trim_start().len();
        let rest = &text[at..];
        let len = match rest.chars().next() {
            Some(quote @ ('"' | '\'')) => {
                let mut escaped = false;
                let end = rest[1..].find(|c| {
                    let closes = c == quote && !escaped;
                    escaped = c == '\\' && quote == '"' && !escaped;
                    closes
                });
                match end {
                    Some(end) => end + 2,
                    None => return Vec::new(),
                }
            }
            _ => rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
                .unwrap_or(rest.len()),
        };
        if len == 0 {
            return Vec::new();
        }
        parts.push(at..at + len);
        let after = &text[at + len..];
        let next = after.trim_start();
        if !next.starts_with('.') {
            return parts;
        }
        at = text.len() - next.len() + 1;
    }
}

/// The table at `path` in `root`, made on the way when `create` is set.
fn table_at<'a>(root: &'a mut Table, path: &[&str], create: bool) -> Option<&'a mut Table> {
    let mut table = root;
    let mut path = path.iter();
    while let Some(key) = path.next() {
        if create && !table.contains_key(*key) {
            table.insert((*key).to_string(), Value::Table(Table::new()));
        }
        table = match table.get_mut(*key)? {
            Value::Array(items) => items
                .get_mut(path.next()?.parse::<usize>().ok()?)?
                .as_table_mut()?,
            value => value.as_table_mut()?,
        };
    }
    Some(table)
}

/// The value `raw` stands for.
pub fn parse_value(raw: &str) -> Result<Value, EditError> {
    let table: Table = format!("v = {raw}")
        .parse()
        .map_err(|e| format!("`{raw}` is not a TOML value: {e}"))?;
    table
        .get("v")
        .cloned()
        .ok_or_else(|| format!("`{raw}` is not a TOML value"))
}

impl Document {
    /// A document with the text `text`, which must be TOML.
    pub fn parse(text: &str) -> Result<Document, EditError> {
        text.parse::<Table>().map_err(|e| e.to_string())?;
        Ok(Document {
            text: text.to_string(),
        })
    }

    /// The text, with the edits made so far.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// What the text means.
    pub fn value(&self) -> Table {
        self.text.parse().unwrap_or_default()
    }

    /// The line ending the document uses.
    fn newline(&self) -> &'static str {
        if self.text.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        }
    }

    fn root(&self) -> Result<Node, EditError> {
        let parsed = DeTable::parse(&self.text).map_err(|e| e.to_string())?;
        Ok(Node {
            key: 0..0,
            value: 0..0,
            shape: Shape::Implicit,
            children: self.children(parsed.get_ref()),
            elems: Vec::new(),
            tables: Vec::new(),
        })
    }

    fn children(&self, table: &DeTable<'_>) -> Vec<(String, Node)> {
        let mut out: Vec<(String, Node)> = table
            .iter()
            .map(|(key, value)| {
                let span = value.span();
                let written = &self.text[span.clone()];
                let (shape, children, elems) = match value.get_ref() {
                    DeValue::String(_) => (Shape::Str, Vec::new(), Vec::new()),
                    DeValue::Table(inner) => {
                        let shape = if written.starts_with('{') {
                            Shape::Inline
                        } else if written.starts_with('[') {
                            Shape::Header
                        } else if self.text[self.line_start(span.start)..span.start]
                            .trim_start()
                            .starts_with('[')
                        {
                            Shape::Implicit
                        } else {
                            Shape::Dotted
                        };
                        (shape, self.children(inner), Vec::new())
                    }
                    DeValue::Array(items) if !written.starts_with("[[") => {
                        let elems = items
                            .iter()
                            .map(|item| Elem {
                                span: item.span(),
                                string: match item.get_ref() {
                                    DeValue::String(text) => Some(text.to_string()),
                                    _ => None,
                                },
                            })
                            .collect();
                        (Shape::Array, Vec::new(), elems)
                    }
                    _ => (Shape::Other, Vec::new(), Vec::new()),
                };
                let tables = match value.get_ref() {
                    DeValue::Array(items) => self.tables(items, &key.span()),
                    _ => Vec::new(),
                };
                let node = Node {
                    key: key.span(),
                    value: span,
                    shape,
                    children,
                    elems,
                    tables,
                };
                (key.get_ref().to_string(), node)
            })
            .collect();
        out.sort_by_key(|(_, node)| node.key.start);
        out
    }

    /// The tables among the `items` of the array at `key`; none when there
    /// is anything else.
    fn tables(&self, items: &[toml::Spanned<DeValue<'_>>], key: &Range<usize>) -> Vec<Node> {
        let tables = items.iter().map(|item| {
            let DeValue::Table(inner) = item.get_ref() else {
                return None;
            };
            let value = item.span();
            Some(Node {
                key: key.clone(),
                shape: if self.text[value.clone()].starts_with('{') {
                    Shape::Inline
                } else {
                    Shape::Header
                },
                value,
                children: self.children(inner),
                elems: Vec::new(),
                tables: Vec::new(),
            })
        });
        tables.collect::<Option<_>>().unwrap_or_default()
    }

    fn find(&self, path: &[&str]) -> Result<Option<Node>, EditError> {
        let mut node = self.root()?;
        for key in path {
            match node.child(key) {
                Some(child) => node = child.clone(),
                None => return Ok(None),
            }
        }
        Ok(Some(node))
    }

    fn need(&self, path: &[&str]) -> Result<Node, EditError> {
        self.find(path)?
            .ok_or_else(|| format!("`{}` is not in the manifest", path.join(".")))
    }

    /// How the value at `path` is written, if there is one.
    pub fn shape(&self, path: &[&str]) -> Option<Shape> {
        self.find(path).ok().flatten().map(|node| node.shape)
    }

    /// The keys of the table at `path` that are not tables with a header
    /// of their own, in the order of the text.
    pub fn entry_keys(&self, path: &[&str]) -> Vec<String> {
        match self.find(path) {
            Ok(Some(node)) => node
                .children
                .iter()
                .filter(|(_, child)| !child.is_section())
                .map(|(key, _)| key.clone())
                .collect(),
            _ => Vec::new(),
        }
    }

    fn line_start(&self, pos: usize) -> usize {
        self.text[..pos].rfind('\n').map_or(0, |at| at + 1)
    }

    /// Just after the line `pos` is on, its line break included.
    fn line_end(&self, pos: usize) -> usize {
        self.text[pos..]
            .find('\n')
            .map_or(self.text.len(), |at| pos + at + 1)
    }

    /// Where the comment and blank lines right above the line of `pos`
    /// start: what goes with the entry at `pos`.
    fn prefix_start(&self, pos: usize) -> usize {
        let mut start = self.line_start(pos);
        while start > 0 {
            let previous = self.line_start(start - 1);
            let line = self.text[previous..start].trim();
            if line.is_empty() || line.starts_with('#') {
                start = previous;
            } else {
                break;
            }
        }
        start
    }

    /// Whether nothing else is on the lines of the entry whose key starts
    /// at `start` and whose value ends at `end`; `dotted` when the key is
    /// the last part of a dotted one.
    fn alone(&self, start: usize, end: usize, dotted: bool) -> bool {
        let before = self.text[self.line_start(start)..start].trim();
        let before_ok = if dotted {
            before.ends_with('.') && !before.contains(['{', ',', '=', '['])
        } else {
            before.is_empty()
        };
        let after = self.text[end..self.line_end(end)].trim();
        before_ok && (after.is_empty() || after.starts_with('#'))
    }

    /// The bytes to delete to remove `node`.
    fn removal(
        &self,
        node: &Node,
        dotted: bool,
        out: &mut Vec<Range<usize>>,
    ) -> Result<(), EditError> {
        match node.shape {
            Shape::Dotted => {
                for (_, child) in &node.children {
                    self.removal(child, true, out)?;
                }
            }
            Shape::Implicit => {
                for (_, child) in &node.children {
                    self.removal(child, false, out)?;
                }
            }
            Shape::Header => {
                out.push(self.prefix_start(node.value.start)..self.line_end(node.last_end()));
                for (_, child) in node.children.iter().filter(|(_, c)| c.is_section()) {
                    self.removal(child, false, out)?;
                }
            }
            _ => {
                if !self.alone(node.key.start, node.value.end, dotted) {
                    return Err(unsupported("an entry that shares its line"));
                }
                out.push(self.prefix_start(node.key.start)..self.line_end(node.value.end));
            }
        }
        Ok(())
    }

    /// Replaces `edits` (bytes, new text) and checks that the result means
    /// `expected`.
    fn commit(
        &mut self,
        mut edits: Vec<(Range<usize>, String)>,
        expected: Table,
    ) -> Result<(), EditError> {
        edits.sort_by_key(|(range, _)| (range.start, range.end));
        let mut text = String::with_capacity(self.text.len() + 64);
        let mut at = 0;
        for (range, new) in &edits {
            // Ranges to delete may overlap (the lines above an entry).
            let start = range.start.max(at);
            if start > at {
                text.push_str(&self.text[at..start]);
            }
            text.push_str(new);
            at = range.end.max(at);
        }
        text.push_str(&self.text[at..]);
        match text.parse::<Table>() {
            Ok(got) if got == expected => {
                self.text = text;
                Ok(())
            }
            _ => Err(unsupported("this part of the manifest in place")),
        }
    }

    /// Adds `key = raw` to the table at `table`, which gets a header at
    /// the end of the document if it has none. `key` is one key, or
    /// several for a dotted one (`foo.workspace`). With `sorted`, the
    /// entry goes where it keeps a sorted table sorted; else last.
    pub fn insert(
        &mut self,
        table: &[&str],
        key: &[&str],
        raw: &str,
        sorted: bool,
    ) -> Result<(), EditError> {
        let mut expected = self.value();
        let mut full: Vec<&str> = table.to_vec();
        full.extend(&key[..key.len() - 1]);
        let last = key[key.len() - 1];
        let Some(target) = table_at(&mut expected, &full, true) else {
            return Err(format!("`{}` is not a table", full.join(".")));
        };
        if target.contains_key(last) {
            return Err(format!("`{}` is already there", key.join(".")));
        }
        target.insert(last.to_string(), parse_value(raw)?);

        let nl = self.newline();
        let keys: Vec<String> = key.iter().map(|k| key_text(k)).collect();
        let line = format!("{} = {raw}{nl}", keys.join("."));
        let node = self.find(table)?;
        let edit = match node {
            Some(node) if node.shape == Shape::Header => {
                let entries: Vec<&(String, Node)> = node
                    .children
                    .iter()
                    .filter(|(_, child)| !child.is_section())
                    .collect();
                let anchor = if sorted {
                    entries
                        .iter()
                        .rev()
                        .find(|(name, _)| name.as_str() <= key[0])
                } else {
                    entries.last()
                };
                let after = match anchor {
                    Some((_, entry)) => entry.last_end(),
                    None => node.value.end,
                };
                let at = self.line_end(after);
                let glue = if at > 0 && !self.text[..at].ends_with('\n') {
                    nl
                } else {
                    ""
                };
                (at..at, format!("{glue}{line}"))
            }
            None => self.new_table(table, &line),
            Some(node) if node.shape == Shape::Implicit => {
                match self.header_above_sections(&node, &line) {
                    Some(edit) => edit,
                    None => self.new_table(table, &line),
                }
            }
            Some(node) if node.shape == Shape::Dotted => {
                let entries: Vec<&(String, Node)> = node.children.iter().collect();
                let anchor = if sorted {
                    entries
                        .iter()
                        .rev()
                        .find(|(name, _)| name.as_str() <= key[0])
                } else {
                    entries.last()
                };
                let at = match (anchor, entries.first()) {
                    (Some((_, entry)), _) => self.line_end(entry.last_end()),
                    // Before every entry, and what is written above them.
                    (None, Some((_, first))) => self.prefix_start(first.key.start),
                    (None, None) => return Err(unsupported("an empty table")),
                };
                let glue = if at > 0 && !self.text[..at].ends_with('\n') {
                    nl
                } else {
                    ""
                };
                let prefix = self.dotted_prefix(&node)?;
                (at..at, format!("{glue}{prefix}.{line}"))
            }
            Some(node) if node.shape == Shape::Inline => {
                let entry = format!("{} = {raw}", keys.join("."));
                let close = node.value.end - 1;
                match node.children.iter().map(|(_, c)| c.last_end()).max() {
                    None => (node.value.clone(), format!("{{ {entry} }}")),
                    Some(last) => {
                        if comma_at(&self.text[last..close]).is_some() {
                            return Err(unsupported("an inline table that ends with a comma"));
                        }
                        (close..close, format!(", {entry} "))
                    }
                }
            }
            Some(_) => {
                return Err(format!("`{}` is not a table", table.join(".")));
            }
        };
        self.commit(vec![edit], expected)
    }

    /// Where the first table with a header under `node` starts.
    fn first_section(node: &Node) -> Option<&Node> {
        node.children
            .iter()
            .filter_map(|(_, child)| match child.shape {
                Shape::Header => Some(child),
                Shape::Implicit => Self::first_section(child),
                _ => None,
            })
            .min_by_key(|child| child.value.start)
    }

    /// The edit that gives the table `node`, known only by its sub-tables,
    /// a header of its own holding `line`: above the first sub-table, as
    /// cargo places it, and spelled as that one spells it.
    fn header_above_sections(&self, node: &Node, line: &str) -> Option<(Range<usize>, String)> {
        let first = node
            .children
            .iter()
            .filter(|(_, child)| child.shape == Shape::Header)
            .map(|(_, child)| child)
            .min_by_key(|child| child.value.start)?;
        if Self::first_section(node)?.value.start != first.value.start {
            return None;
        }
        let header = self.parent_header(first)?;
        let at = self.prefix_start(first.value.start);
        let nl = self.newline();
        let glue = if at > 0 { nl } else { "" };
        Some((at..at, format!("{glue}{header}{nl}{line}")))
    }

    /// `[a.b]` for the table `child` written `[a.b.c]`.
    fn parent_header(&self, child: &Node) -> Option<String> {
        if child.key.start <= child.value.start || child.key.end > child.value.end {
            return None;
        }
        let before = self.text[child.value.start..child.key.start].trim_end();
        let before = before.strip_suffix('.')?.trim_end();
        (before.starts_with('[') && !before.starts_with("[[")).then(|| format!("{before}]"))
    }

    /// Writes the table at `path`, which has a header of its own and one
    /// key, as the inline table `raw` in the table above it: what cargo
    /// does of such a table when it changes it. The comments of the table
    /// go; the key is followed by `=` without a space, as `toml_edit`
    /// leaves it. With `sorted`, see [`Document::insert`].
    pub fn inline_header(
        &mut self,
        path: &[&str],
        raw: &str,
        sorted: bool,
    ) -> Result<(), EditError> {
        let node = self.need(path)?;
        let (last, table) = path.split_last().ok_or("no key")?;
        let parent = self.need(table)?;
        if node.shape != Shape::Header || node.children.iter().any(|(_, c)| c.is_section()) {
            return Err(unsupported("this table as an inline one"));
        }
        let mut expected = self.value();
        let target = table_at(&mut expected, table, false).ok_or("not a table")?;
        target.insert((*last).to_string(), parse_value(raw)?);

        let nl = self.newline();
        let line = format!("{}= {raw}{nl}", &self.text[node.key.clone()]);
        let gone = self.prefix_start(node.value.start)..self.line_end(node.last_end());
        let edits = match parent.shape {
            Shape::Header => {
                let entries: Vec<&(String, Node)> = parent
                    .children
                    .iter()
                    .filter(|(_, child)| !child.is_section())
                    .collect();
                let anchor = if sorted {
                    entries
                        .iter()
                        .rev()
                        .find(|(name, _)| name.as_str() <= *last)
                } else {
                    entries.last()
                };
                let after = match anchor {
                    Some((_, entry)) => entry.last_end(),
                    None => parent.value.end,
                };
                let at = self.line_end(after);
                let glue = if at > 0 && !self.text[..at].ends_with('\n') {
                    nl
                } else {
                    ""
                };
                vec![(at..at, format!("{glue}{line}")), (gone, String::new())]
            }
            Shape::Implicit => {
                let (at, new) = self
                    .header_above_sections(&parent, &line)
                    .ok_or_else(|| unsupported("this table as an inline one"))?;
                if at.start == gone.start {
                    vec![(gone, new)]
                } else {
                    vec![(at, new), (gone, String::new())]
                }
            }
            _ => return Err(unsupported("this table as an inline one")),
        };
        self.commit(edits, expected)
    }

    /// Takes the header of the table at `path` away when the table holds
    /// nothing of its own: its sub-tables stay, and a table without any
    /// goes. What `toml_edit` does of a table cargo marks implicit.
    pub fn hide_header(&mut self, path: &[&str]) -> Result<(), EditError> {
        let Some(node) = self.find(path)? else {
            return Ok(());
        };
        if node.shape != Shape::Header || node.children.iter().any(|(_, c)| !c.is_section()) {
            return Ok(());
        }
        let mut expected = self.value();
        if node.children.is_empty() {
            // Nothing is left of it, nor of what only led to it.
            for depth in (1..=path.len()).rev() {
                let Some(up) = table_at(&mut expected, &path[..depth - 1], false) else {
                    break;
                };
                let key = path[depth - 1];
                let empty = matches!(up.get(key), Some(Value::Table(inner)) if inner.is_empty());
                let implicit =
                    depth == path.len() || self.need(&path[..depth])?.shape == Shape::Implicit;
                if !(empty && implicit) {
                    break;
                }
                up.remove(key);
            }
        }
        let gone = self.prefix_start(node.value.start)..self.line_end(node.value.end);
        self.commit(vec![(gone, String::new())], expected)
    }

    /// The edit that adds, at the end, a table `path` holding `line`.
    fn new_table(&self, path: &[&str], line: &str) -> (Range<usize>, String) {
        let nl = self.newline();
        let end = self.text.len();
        let mut new = String::new();
        if !self.text.is_empty() {
            if !self.text.ends_with('\n') {
                new.push_str(nl);
            }
            new.push_str(nl);
        }
        let keys: Vec<String> = path.iter().map(|k| key_text(k)).collect();
        new.push_str(&format!("[{}]{nl}{line}", keys.join(".")));
        (end..end, new)
    }

    /// Writes `raw` in place of the value at `path`.
    pub fn replace_value(&mut self, path: &[&str], raw: &str) -> Result<(), EditError> {
        let node = self.need(path)?;
        if node.is_section() || node.shape == Shape::Dotted {
            return Err(unsupported("a table that is not inline as one value"));
        }
        let mut expected = self.value();
        let (last, parent) = path.split_last().ok_or("no key")?;
        let table = table_at(&mut expected, parent, false).ok_or("not a table")?;
        table.insert((*last).to_string(), parse_value(raw)?);
        self.commit(vec![(node.value, raw.to_string())], expected)
    }

    /// Writes the entry at `path` again, as `<key> = raw`, or as
    /// `<key>.<sub> = raw` when `sub` is given. The entry is a value, or a
    /// table of dotted keys holding one value. The key stays as written.
    pub fn rewrite(
        &mut self,
        path: &[&str],
        sub: Option<&str>,
        raw: &str,
    ) -> Result<(), EditError> {
        let node = self.need(path)?;
        let end = match node.shape {
            Shape::Header | Shape::Implicit => {
                return Err(unsupported("a table with a header as one value"));
            }
            Shape::Dotted => {
                let mut leaf = &node;
                while leaf.shape == Shape::Dotted {
                    match leaf.children.as_slice() {
                        [(_, only)] => leaf = only,
                        _ => return Err(unsupported("several dotted keys as one value")),
                    }
                }
                leaf.value.end
            }
            _ => node.value.end,
        };
        let mut expected = self.value();
        let (last, parent) = path.split_last().ok_or("no key")?;
        let table = table_at(&mut expected, parent, false).ok_or("not a table")?;
        let value = parse_value(raw)?;
        let (tail, value) = match sub {
            Some(sub) => {
                let mut inner = Table::new();
                inner.insert(sub.to_string(), value);
                (format!(".{} = {raw}", key_text(sub)), Value::Table(inner))
            }
            None => (format!(" = {raw}"), value),
        };
        table.insert((*last).to_string(), value);
        self.commit(vec![(node.key.end..end, tail)], expected)
    }

    /// Sets `key` to `raw` in the table at `path`, which is inline, has a
    /// header, or is made of dotted keys: the value is replaced where it
    /// is, or the key is added last.
    pub fn set_key(&mut self, path: &[&str], key: &str, raw: &str) -> Result<(), EditError> {
        let node = self.need(path)?;
        let mut expected = self.value();
        let table = table_at(&mut expected, path, false).ok_or("not a table")?;
        table.insert(key.to_string(), parse_value(raw)?);
        let nl = self.newline();
        let edit = match (node.shape, node.child(key)) {
            (Shape::Inline, _) => {
                let (mut entries, tail) = self.inline_entries(&node)?;
                match entries.iter_mut().find(|(name, _, _)| name == key) {
                    Some(entry) => entry.2 = raw.to_string(),
                    None => entries.push((key.to_string(), key_text(key), raw.to_string())),
                }
                (node.value.clone(), inline_text(&entries, tail.as_deref()))
            }
            (Shape::Header | Shape::Dotted, Some(child))
                if !child.is_section() && child.shape != Shape::Dotted =>
            {
                (child.value.clone(), raw.to_string())
            }
            (Shape::Header, None) => {
                let at = self.line_end(node.last_end());
                let glue = if self.text[..at].ends_with('\n') {
                    ""
                } else {
                    nl
                };
                (at..at, format!("{glue}{} = {raw}{nl}", key_text(key)))
            }
            (Shape::Dotted, None) => {
                let at = self.line_end(node.last_end());
                let glue = if self.text[..at].ends_with('\n') {
                    ""
                } else {
                    nl
                };
                let prefix = self.dotted_prefix(&node)?;
                (
                    at..at,
                    format!("{glue}{prefix}.{} = {raw}{nl}", key_text(key)),
                )
            }
            _ => return Err(unsupported("a key of this table")),
        };
        self.commit(vec![edit], expected)
    }

    /// What is written before the keys of the dotted table `node` on its
    /// first line: `foo` for `foo.version = "1"`, with the indentation.
    fn dotted_prefix(&self, node: &Node) -> Result<String, EditError> {
        let (_, first) = node.children.first().ok_or("an empty table")?;
        let before = &self.text[self.line_start(first.key.start)..first.key.start];
        match before.trim_end().strip_suffix('.') {
            Some(prefix) if !prefix.contains(['{', ',', '=', '[']) => Ok(prefix.to_string()),
            _ => Err(unsupported("dotted keys inside another value")),
        }
    }

    /// The entries of the inline table `node` (key, key as written, value
    /// as written) and, when a comma follows the last one, what is
    /// between that comma and the `}`.
    fn inline_entries(&self, node: &Node) -> Result<(InlineEntries, Option<String>), EditError> {
        let entries: InlineEntries = node
            .children
            .iter()
            .map(|(name, child)| {
                if child.shape == Shape::Dotted {
                    return Err(unsupported("an inline table with dotted keys"));
                }
                Ok((
                    name.clone(),
                    self.text[child.key.clone()].to_string(),
                    self.text[child.value.clone()].to_string(),
                ))
            })
            .collect::<Result<_, EditError>>()?;
        let close = node.value.end - 1;
        let tail = node
            .children
            .iter()
            .map(|(_, child)| child.value.end)
            .max()
            .and_then(|last| {
                let rest = &self.text[last..close];
                comma_at(rest).map(|comma| rest[comma + 1..].to_string())
            });
        Ok((entries, tail))
    }

    /// Removes `key` from the table at `path` (see [`Document::set_key`]),
    /// if it is there.
    pub fn remove_key(&mut self, path: &[&str], key: &str) -> Result<(), EditError> {
        let node = self.need(path)?;
        let Some(child) = node.child(key) else {
            return Ok(());
        };
        let mut expected = self.value();
        let table = table_at(&mut expected, path, false).ok_or("not a table")?;
        table.remove(key);
        let edits = match node.shape {
            Shape::Inline => {
                let (mut entries, tail) = self.inline_entries(&node)?;
                entries.retain(|(name, _, _)| name != key);
                vec![(node.value.clone(), inline_text(&entries, tail.as_deref()))]
            }
            Shape::Header | Shape::Dotted => {
                let mut ranges = Vec::new();
                self.removal(child, node.shape == Shape::Dotted, &mut ranges)?;
                ranges.into_iter().map(|r| (r, String::new())).collect()
            }
            _ => return Err(unsupported("a key of this table")),
        };
        self.commit(edits, expected)
    }

    /// Removes the entry `key` of the inline table `node`, at `path`,
    /// leaving what is written around the other entries as it is: what
    /// `toml_edit` does when cargo removes a key without formatting the
    /// table (`{ a = 1, b = 2 }` without `b` is `{ a = 1}`).
    fn remove_inline_entry(
        &mut self,
        node: &Node,
        path: &[&str],
        key: &str,
    ) -> Result<(), EditError> {
        let mut expected = self.value();
        let table = table_at(&mut expected, path, false).ok_or("not a table")?;
        table.remove(key);
        if node.children.iter().any(|(_, c)| c.shape == Shape::Dotted) {
            return Err(unsupported("an inline table with dotted keys"));
        }
        let close = node.value.end - 1;
        let mut kept = Vec::new();
        let mut at = node.value.start + 1;
        let mut tail = None;
        for (index, (name, child)) in node.children.iter().enumerate() {
            let limit = match node.children.get(index + 1) {
                Some((_, next)) => next.key.start,
                None => close,
            };
            let comma = comma_at(&self.text[child.value.end..limit]);
            let end = match comma {
                Some(comma) => child.value.end + comma,
                None => limit,
            };
            if name != key {
                kept.push(&self.text[at..end]);
            }
            at = match comma {
                Some(_) => end + 1,
                None => end,
            };
            if index + 1 == node.children.len() && comma.is_some() {
                tail = Some(&self.text[at..close]);
            }
        }
        let new = match (kept.is_empty(), tail) {
            (true, _) => "{}".to_string(),
            (false, Some(tail)) => format!("{{{},{tail}}}", kept.join(",")),
            (false, None) => format!("{{{}}}", kept.join(",")),
        };
        self.commit(vec![(node.value.clone(), new)], expected)
    }

    /// Removes the entry at `path` with the comment lines above it; a
    /// table goes with everything in it. With `prune_empty`, the table it
    /// was in goes too when nothing is left in it.
    pub fn remove(&mut self, path: &[&str], prune_empty: bool) -> Result<(), EditError> {
        let node = self.need(path)?;
        let (last, parent) = path.split_last().ok_or("no key")?;
        let parent_node = self.need(parent)?;
        if parent_node.shape == Shape::Inline {
            // An inline table that held nothing else goes with it.
            if prune_empty && parent_node.children.len() == 1 && !parent.is_empty() {
                return self.remove(parent, prune_empty);
            }
            return self.remove_inline_entry(&parent_node, parent, last);
        }
        let mut expected = self.value();
        let table = table_at(&mut expected, parent, false).ok_or("not a table")?;
        table.remove(*last);
        let mut ranges = Vec::new();
        self.removal(&node, parent_node.shape == Shape::Dotted, &mut ranges)?;
        if prune_empty {
            // The table that held nothing else goes too, header and the
            // lines above it; then what only existed as its parents.
            for depth in (1..=parent.len()).rev() {
                let direct = depth == parent.len();
                let shape = self.need(&parent[..depth])?.shape;
                let removable = match shape {
                    Shape::Implicit | Shape::Dotted => true,
                    Shape::Header => direct,
                    _ => false,
                };
                let Some(up) = table_at(&mut expected, &parent[..depth - 1], false) else {
                    break;
                };
                let key = parent[depth - 1];
                match up.get(key) {
                    Some(Value::Table(inner)) if inner.is_empty() && removable => {
                        up.remove(key);
                    }
                    _ => break,
                }
                if shape == Shape::Header {
                    ranges.push(
                        self.prefix_start(parent_node.value.start)
                            ..self.line_end(parent_node.value.end),
                    );
                }
            }
        }
        let edits = ranges.into_iter().map(|r| (r, String::new())).collect();
        self.commit(edits, expected)
    }

    /// Renames the key `old` of the table at `path` to `new`, in place. When
    /// `new` is there already, `old` is removed with its value. Says whether
    /// `old` was there.
    pub fn rename_key(&mut self, path: &[&str], old: &str, new: &str) -> Result<bool, EditError> {
        let mut full = path.to_vec();
        full.push(old);
        let Some(node) = self.find(&full)? else {
            return Ok(false);
        };
        if self.need(path)?.child(new).is_some() {
            return self.remove(&full, false).map(|()| true);
        }
        let mut expected = self.value();
        let table = table_at(&mut expected, path, false).ok_or("not a table")?;
        let value = table.remove(old).ok_or("no such key")?;
        table.insert(new.to_string(), value);
        // An index is not written in the keys.
        let depth = path.iter().filter(|p| p.parse::<usize>().is_err()).count();
        let mut places = Vec::new();
        match node.shape {
            Shape::Header | Shape::Implicit | Shape::Dotted => {
                self.places(&node, depth, depth + 1, &mut places)?;
            }
            _ if !node.tables.is_empty() && self.text[node.value.clone()].starts_with("[[") => {
                self.places(&node, depth, depth + 1, &mut places)?;
            }
            _ => places.push(node.key.clone()),
        }
        places.sort_by_key(|range| range.start);
        places.dedup();
        let edits = places.into_iter().map(|r| (r, key_text(new))).collect();
        self.commit(edits, expected)?;
        Ok(true)
    }

    /// Where the part `depth` of the keys that lead to `node` and to what is
    /// in it is written; `node` is at a key of `len` parts.
    fn places(
        &self,
        node: &Node,
        depth: usize,
        len: usize,
        out: &mut Vec<Range<usize>>,
    ) -> Result<(), EditError> {
        let mut found = |start: usize, len: usize| -> Result<(), EditError> {
            let parts = key_parts(&self.text[start..]);
            // A dotted key counts from the header it is under.
            let part = (depth + parts.len())
                .checked_sub(len)
                .and_then(|index| parts.get(index))
                .ok_or_else(|| unsupported("this key"))?;
            out.push(start + part.start..start + part.end);
            Ok(())
        };
        match node.shape {
            Shape::Header => {
                let header = &self.text[node.value.start..];
                let inner = header.trim_start_matches('[');
                found(node.value.start + header.len() - inner.len(), len)?;
            }
            Shape::Implicit | Shape::Dotted => {}
            _ if !node.tables.is_empty() => {
                for table in &node.tables {
                    self.places(table, depth, len, out)?;
                }
                return Ok(());
            }
            _ => {
                let start = self.text[..node.key.start]
                    .rfind(['\n', '{', ','])
                    .map_or(0, |at| at + 1);
                return found(start, len);
            }
        }
        for (_, child) in &node.children {
            // What is under a header does not repeat it.
            let section = child.is_section()
                || !child.tables.is_empty() && self.text[child.value.clone()].starts_with("[[");
            if section || node.shape != Shape::Header {
                self.places(child, depth, len + 1, out)?;
            }
        }
        Ok(())
    }

    /// Changes the array at `path` with `change`.
    pub fn edit_array(
        &mut self,
        path: &[&str],
        change: impl FnOnce(&mut ArrayEdit),
    ) -> Result<(), EditError> {
        let node = self.need(path)?;
        if node.shape != Shape::Array {
            return Err(format!("`{}` is not an array", path.join(".")));
        }
        let mut array = self.array(&node)?;
        let before = array.render();
        if before != self.text[node.value.clone()] {
            return Err(unsupported("this array"));
        }
        change(&mut array);
        let raw = array.render();
        let mut expected = self.value();
        let (last, parent) = path.split_last().ok_or("no key")?;
        let table = table_at(&mut expected, parent, false).ok_or("not a table")?;
        table.insert((*last).to_string(), parse_value(&raw)?);
        self.commit(vec![(node.value, raw)], expected)
    }

    /// The array `node`, cut into its elements and what is around them.
    fn array(&self, node: &Node) -> Result<ArrayEdit, EditError> {
        let bad = || unsupported("this array");
        let end = node.value.end - 1;
        let mut at = node.value.start + 1;
        let mut items = Vec::new();
        let mut trailing_comma = false;
        for elem in &node.elems {
            if elem.span.start < at || elem.span.end > end {
                return Err(bad());
            }
            let prefix = self.text[at..elem.span.start].to_string();
            let rest = &self.text[elem.span.end..end];
            let comma = comma_at(rest);
            let suffix = match comma {
                Some(comma) => &rest[..comma],
                None => rest,
            };
            items.push(Item {
                prefix,
                raw: self.text[elem.span.clone()].to_string(),
                suffix: suffix.to_string(),
                string: elem.string.clone(),
            });
            trailing_comma = comma.is_some();
            at = match comma {
                Some(comma) => elem.span.end + comma + 1,
                None => end,
            };
        }
        Ok(ArrayEdit {
            items,
            trailing_comma,
            trailing: self.text[at..end].to_string(),
        })
    }
}

/// Where the first comma of `text` is, comments aside; `None` when
/// something else comes first.
fn comma_at(text: &str) -> Option<usize> {
    let mut in_comment = false;
    for (at, c) in text.char_indices() {
        match c {
            '\n' => in_comment = false,
            _ if in_comment => {}
            '#' => in_comment = true,
            ',' => return Some(at),
            c if c.is_whitespace() => {}
            _ => return None,
        }
    }
    None
}

/// The entries of an inline table: key, key as written, value as written.
type InlineEntries = Vec<(String, String, String)>;

/// An inline table of `entries`, the way cargo writes one: on one line,
/// and, when a comma followed the last entry, that comma and what was
/// between it and the `}` (`tail`) after a space, as `toml_edit` leaves
/// them.
fn inline_text(entries: &[(String, String, String)], tail: Option<&str>) -> String {
    if entries.is_empty() {
        return "{}".to_string();
    }
    let list: Vec<String> = entries
        .iter()
        .map(|(_, key, value)| format!("{key} = {value}"))
        .collect();
    match tail {
        Some(tail) => format!("{{ {} ,{tail}}}", list.join(", ")),
        None => format!("{{ {} }}", list.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(text: &str) -> Document {
        Document::parse(text).unwrap()
    }

    const TRICKY: &str = "\
[package]
name = \"o3\"

[dependencies]
# first
alpha_x = { path = \"m\", package = \"m\" } # trailing

# about cfg-if
cfg-if = \"1\"   # why
itoa.workspace = true

[dependencies.ryu]
version = \"1\"
features = [\"small\"]

[features]
default = [\"x\"]
x = [
    \"dep:opt\",   # c1
    \"opt?/f\",
    \"ryu/small\", \"cfg-if/core\"
]
# tail comment

[target.'cfg(windows)'.dependencies]
opt = { version = \"1\", optional = true, package = \"itoa\" }
";

    #[test]
    fn shapes() {
        let d = doc(TRICKY);
        assert_eq!(d.shape(&["dependencies"]), Some(Shape::Header));
        assert_eq!(d.shape(&["dependencies", "alpha_x"]), Some(Shape::Inline));
        assert_eq!(d.shape(&["dependencies", "cfg-if"]), Some(Shape::Str));
        assert_eq!(d.shape(&["dependencies", "itoa"]), Some(Shape::Dotted));
        assert_eq!(d.shape(&["dependencies", "ryu"]), Some(Shape::Header));
        assert_eq!(d.shape(&["target"]), Some(Shape::Implicit));
        assert_eq!(d.shape(&["features", "x"]), Some(Shape::Array));
        assert_eq!(d.shape(&["nope"]), None);
        assert_eq!(
            d.entry_keys(&["dependencies"]),
            ["alpha_x", "cfg-if", "itoa"]
        );
    }

    // What cargo 1.101 writes for the same edits of the same file.
    #[test]
    fn inserts_as_cargo() {
        let mut d = doc(TRICKY);
        d.insert(
            &["dependencies"],
            &["m"],
            "{ version = \"0.2.0\", path = \"m\" }",
            true,
        )
        .unwrap();
        assert_eq!(
            d.text(),
            TRICKY.replace(
                "itoa.workspace = true\n",
                "itoa.workspace = true\nm = { version = \"0.2.0\", path = \"m\" }\n"
            )
        );
        // Sorted: under the entry before it, above the comment of the next.
        let mut d = doc(TRICKY);
        d.insert(&["dependencies"], &["beta"], "\"2\"", true)
            .unwrap();
        assert!(
            d.text()
                .contains("# trailing\nbeta = \"2\"\n\n# about cfg-if\n")
        );
        // First of all: right under the header.
        let mut d = doc(TRICKY);
        d.insert(&["dependencies"], &["aaa", "workspace"], "true", true)
            .unwrap();
        assert!(
            d.text()
                .contains("[dependencies]\naaa.workspace = true\n# first\n")
        );
        // A new table, at the end.
        let mut d = doc(TRICKY);
        d.insert(&["dev-dependencies"], &["m"], "{ path = \"m\" }", true)
            .unwrap();
        assert_eq!(
            d.text(),
            format!("{TRICKY}\n[dev-dependencies]\nm = {{ path = \"m\" }}\n")
        );
        let mut d = doc(TRICKY);
        d.insert(
            &["target", "cfg(unix)", "dependencies"],
            &["libc"],
            "\"1\"",
            true,
        )
        .unwrap();
        assert!(
            d.text()
                .ends_with("\n\n[target.\"cfg(unix)\".dependencies]\nlibc = \"1\"\n")
        );
        // The end of a table is its last entry, not the comments after.
        let mut d = doc(TRICKY);
        d.insert(&["features"], &["ryu"], "[\"dep:ryu\"]", false)
            .unwrap();
        assert!(
            d.text()
                .contains("\n]\nryu = [\"dep:ryu\"]\n# tail comment\n")
        );
    }

    #[test]
    fn unsorted_tables_get_new_entries_last() {
        let mut d = doc("[dependencies]\nzeta = \"1\"\nalpha = \"1\"\n\n[features]\n");
        d.insert(&["dependencies"], &["clap"], "\"4\"", false)
            .unwrap();
        assert_eq!(
            d.text(),
            "[dependencies]\nzeta = \"1\"\nalpha = \"1\"\nclap = \"4\"\n\n[features]\n"
        );
    }

    #[test]
    fn no_final_newline_empty_and_crlf() {
        let mut d = doc("[dependencies]\na = \"1\"");
        d.insert(&["dependencies"], &["b"], "\"2\"", true).unwrap();
        assert_eq!(d.text(), "[dependencies]\na = \"1\"\nb = \"2\"\n");
        let mut d = doc("[package]\nname = \"x\"");
        d.insert(&["dependencies"], &["b"], "\"2\"", true).unwrap();
        assert_eq!(
            d.text(),
            "[package]\nname = \"x\"\n\n[dependencies]\nb = \"2\"\n"
        );
        let mut d = doc("");
        d.insert(&["dependencies"], &["b"], "\"2\"", true).unwrap();
        assert_eq!(d.text(), "[dependencies]\nb = \"2\"\n");
        let mut d = doc("[dependencies] # deps\r\nb = \"2\" # b\r\n\r\n[features]\r\n");
        d.insert(&["dependencies"], &["a"], "\"1\"", true).unwrap();
        d.insert(&["dependencies"], &["c"], "\"3\"", true).unwrap();
        d.insert(&["dev-dependencies"], &["d"], "\"4\"", true)
            .unwrap();
        assert_eq!(
            d.text(),
            "[dependencies] # deps\r\na = \"1\"\r\nb = \"2\" # b\r\nc = \"3\"\r\n\r\n[features]\r\n\
             \r\n[dev-dependencies]\r\nd = \"4\"\r\n"
        );
        d.remove(&["dependencies", "b"], true).unwrap();
        assert!(
            d.text()
                .starts_with("[dependencies] # deps\r\na = \"1\"\r\nc = \"3\"\r\n")
        );
    }

    // Each of these is what cargo 1.101 writes for the same manifest.
    #[test]
    fn a_table_known_only_by_its_subtables_gets_a_header() {
        let mut d = doc("[dependencies.a]\nversion = \"1\"\n");
        d.insert(&["dependencies"], &["b"], "\"2\"", true).unwrap();
        assert_eq!(
            d.text(),
            "[dependencies]\nb = \"2\"\n[dependencies.a]\nversion = \"1\"\n"
        );
        // Above the first of them, and what is written above it.
        let mut d = doc(
            "[features]\nx = []\n\n# first\n[target.'cfg(unix)'.dependencies.a]\nversion = \"1\"\n\n[lints]\n",
        );
        let table = ["target", "cfg(unix)", "dependencies"];
        d.insert(&table, &["b"], "\"2\"", true).unwrap();
        assert_eq!(
            d.text(),
            "[features]\nx = []\n\n[target.'cfg(unix)'.dependencies]\nb = \"2\"\n\n# first\n\
             [target.'cfg(unix)'.dependencies.a]\nversion = \"1\"\n\n[lints]\n"
        );
    }

    #[test]
    fn tables_without_a_header_get_entries_where_cargo_puts_them() {
        // Dotted keys: one more line, in order, with the same prefix.
        let text = "dependencies.a = \"1\" # c1\n# c2\ndependencies.z = \"1\"\nlints.x = 1\n";
        let mut d = doc(text);
        d.insert(&["dependencies"], &["o"], "\"2\"", true).unwrap();
        assert_eq!(
            d.text(),
            "dependencies.a = \"1\" # c1\ndependencies.o = \"2\"\n# c2\n\
             dependencies.z = \"1\"\nlints.x = 1\n"
        );
        let key = ["w", "workspace"];
        d.insert(&["dependencies"], &key, "true", false).unwrap();
        assert!(
            d.text()
                .contains("dependencies.z = \"1\"\ndependencies.w.workspace = true\nlints"),
            "{}",
            d.text()
        );
        let mut d = doc("[target.x]\ndependencies.b = \"1\"\n\n[features]\n");
        d.insert(&["target", "x", "dependencies"], &["a"], "\"2\"", true)
            .unwrap();
        assert_eq!(
            d.text(),
            "[target.x]\ndependencies.a = \"2\"\ndependencies.b = \"1\"\n\n[features]\n"
        );

        // Inline: one more entry, last, the others as they are.
        let mut d = doc("dependencies = { a = \"1\" }\n");
        d.insert(&["dependencies"], &["b"], "\"2\"", true).unwrap();
        assert_eq!(d.text(), "dependencies = { a = \"1\" , b = \"2\" }\n");
        let mut d = doc("dependencies = {}\n");
        d.insert(&["dependencies"], &["b"], "\"2\"", true).unwrap();
        assert_eq!(d.text(), "dependencies = { b = \"2\" }\n");
        // Removing keeps what is around the others; the last one takes
        // the table with it when asked to.
        let two = "dependencies = { a = \"1\", b = \"2\" }\n\n[package]\n";
        let mut d = doc(two);
        d.remove(&["dependencies", "b"], true).unwrap();
        assert_eq!(d.text(), "dependencies = { a = \"1\"}\n\n[package]\n");
        let mut d = doc(two);
        d.remove(&["dependencies", "a"], true).unwrap();
        assert_eq!(d.text(), "dependencies = { b = \"2\" }\n\n[package]\n");
        d.remove(&["dependencies", "b"], true).unwrap();
        assert_eq!(d.text(), "\n[package]\n");
        let mut d = doc("dependencies = { a = \"1\" }\n");
        d.remove(&["dependencies", "a"], false).unwrap();
        assert_eq!(d.text(), "dependencies = {}\n");
        // A comma after the last entry: not guessed at.
        let text = "dependencies = { a = \"1\", }\n";
        let mut d = doc(text);
        assert!(d.insert(&["dependencies"], &["b"], "\"2\"", true).is_err());
        assert_eq!(d.text(), text);
    }

    #[test]
    fn a_table_of_one_key_becomes_inline() {
        // Under the header of its parent, sorted when that is.
        let mut d = doc(
            "[dependencies]\nother = \"1\"\n\n[features]\nx = []\n\n# about dep\n\
             [dependencies.dep] # trailing\npath = \"../dep\" # why\n\n[lints]\n",
        );
        let raw = "{ path = \"../dep\", features = [\"a\"] }";
        d.inline_header(&["dependencies", "dep"], raw, true)
            .unwrap();
        assert_eq!(
            d.text(),
            "[dependencies]\ndep= { path = \"../dep\", features = [\"a\"] }\nother = \"1\"\n\n\
             [features]\nx = []\n\n[lints]\n"
        );
        // In place of its own header when the parent has none.
        let mut d = doc(
            "[package]\nname = \"p\"\n\n# about dep\n[dependencies.dep]\npath = \"../dep\"\n\n[features]\n",
        );
        d.inline_header(&["dependencies", "dep"], raw, true)
            .unwrap();
        assert_eq!(
            d.text(),
            "[package]\nname = \"p\"\n\n[dependencies]\ndep= { path = \"../dep\", features = [\"a\"] }\n\n[features]\n"
        );
        // Above the first table of the parent when that is another one.
        let mut d = doc(
            "[features]\n\n[dependencies.other]\npath = \"../other\"\n\n[lints]\n\n# c\n\
             [dependencies.dep]\npath = \"../dep\"\n",
        );
        d.inline_header(&["dependencies", "dep"], "{ workspace = true }", true)
            .unwrap();
        assert_eq!(
            d.text(),
            "[features]\n\n[dependencies]\ndep= { workspace = true }\n\n[dependencies.other]\n\
             path = \"../other\"\n\n[lints]\n"
        );
    }

    #[test]
    fn headers_that_hold_nothing_go() {
        let mut d = doc("[profile.dev]\nopt-level = 1\n\n# r\n[profile.release]\n\n\
             [profile.release.package.a]\nopt-level = 3\n\n[replace]\n");
        d.hide_header(&["profile", "dev"]).unwrap();
        d.hide_header(&["profile", "release"]).unwrap();
        d.hide_header(&["profile", "nope"]).unwrap();
        d.hide_header(&["replace"]).unwrap();
        assert_eq!(
            d.text(),
            "[profile.dev]\nopt-level = 1\n\n[profile.release.package.a]\nopt-level = 3\n"
        );
    }

    #[test]
    fn values_and_keys_in_place() {
        let mut d = doc(TRICKY);
        d.replace_value(
            &["dependencies", "cfg-if"],
            "{ version = \"1\", default-features = false }",
        )
        .unwrap();
        assert!(
            d.text()
                .contains("cfg-if = { version = \"1\", default-features = false }   # why\n")
        );
        // An inline table: values where they are, new keys last.
        d.set_key(&["dependencies", "alpha_x"], "features", "[\"a\"]")
            .unwrap();
        d.set_key(&["dependencies", "alpha_x"], "path", "\"../m\"")
            .unwrap();
        d.remove_key(&["dependencies", "alpha_x"], "package")
            .unwrap();
        assert!(
            d.text()
                .contains("alpha_x = { path = \"../m\", features = [\"a\"] } # trailing\n")
        );
        // A table with a header.
        d.set_key(
            &["dependencies", "ryu"],
            "features",
            "[\"no-panic\", \"small\"]",
        )
        .unwrap();
        d.set_key(&["dependencies", "ryu"], "optional", "true")
            .unwrap();
        assert!(d.text().contains(
            "[dependencies.ryu]\nversion = \"1\"\nfeatures = [\"no-panic\", \"small\"]\n\
             optional = true\n\n[features]"
        ));
        d.remove_key(&["dependencies", "ryu"], "features").unwrap();
        assert!(
            d.text()
                .contains("[dependencies.ryu]\nversion = \"1\"\noptional = true\n\n")
        );
        // Dotted keys.
        d.rewrite(&["dependencies", "itoa"], None, "\"1.0\"")
            .unwrap();
        assert!(d.text().contains("\nitoa = \"1.0\"\n"));
        d.rewrite(&["dependencies", "itoa"], Some("workspace"), "true")
            .unwrap();
        assert!(d.text().contains("\nitoa.workspace = true\n"));
        d.set_key(&["dependencies", "itoa"], "features", "[\"x\"]")
            .unwrap();
        assert!(
            d.text()
                .contains("\nitoa.workspace = true\nitoa.features = [\"x\"]\n")
        );
        d.remove_key(&["dependencies", "itoa"], "workspace")
            .unwrap();
        assert!(d.text().contains("# why\nitoa.features = [\"x\"]\n"));
    }

    // What cargo 1.101 leaves of the same file.
    #[test]
    fn removes_as_cargo() {
        let mut d = doc(TRICKY);
        d.remove(&["dependencies", "cfg-if"], true).unwrap();
        assert_eq!(
            d.text(),
            TRICKY.replace("\n# about cfg-if\ncfg-if = \"1\"   # why\n", "")
        );
        let mut d = doc(TRICKY);
        d.remove(&["dependencies", "ryu"], true).unwrap();
        assert_eq!(
            d.text(),
            TRICKY.replace(
                "\n[dependencies.ryu]\nversion = \"1\"\nfeatures = [\"small\"]\n",
                ""
            )
        );
        let mut d = doc(TRICKY);
        d.remove(&["dependencies", "alpha_x"], true).unwrap();
        assert_eq!(
            d.text(),
            TRICKY.replace(
                "# first\nalpha_x = { path = \"m\", package = \"m\" } # trailing\n",
                ""
            )
        );
        // The last entry of a table takes the table with it, and the
        // comment above its header.
        let mut d = doc(TRICKY);
        d.remove(&["target", "cfg(windows)", "dependencies", "opt"], true)
            .unwrap();
        assert!(d.text().ends_with("\"ryu/small\", \"cfg-if/core\"\n]\n"));
        assert!(!d.value().contains_key("target"));
        // Everything of `[dependencies]`, its subtable included.
        let mut d = doc(TRICKY);
        for name in ["alpha_x", "cfg-if", "itoa", "ryu"] {
            d.remove(&["dependencies", name], true).unwrap();
        }
        assert!(
            d.text()
                .starts_with("[package]\nname = \"o3\"\n\n[features]\n")
        );
    }

    #[test]
    fn entries_sharing_a_line_are_refused() {
        let text = "[a]\nb = { c = 1, d.e = 2 }\n";
        let mut d = doc(text);
        assert!(d.set_key(&["a", "b"], "f", "3").is_err());
        assert!(d.remove(&["a", "b", "d", "e"], false).is_err());
        assert_eq!(d.text(), text);
    }

    /// An inline table on several lines is written on one, as cargo
    /// (`toml_edit`'s `fmt`) leaves it: comments go, and a comma after the
    /// last entry stays with what followed it.
    #[test]
    fn inline_tables_on_several_lines() {
        let mut d = doc("[a]\nb = {\n  c = 1, # why\n  d = [2],\n}\n");
        d.set_key(&["a", "b"], "d", "[2, 3]").unwrap();
        assert_eq!(d.text(), "[a]\nb = { c = 1, d = [2, 3] ,\n}\n");
        let mut d = doc("[a]\nb = {\n  c = 1,\n  d = 2\n}\ne = 3\n");
        d.set_key(&["a", "b"], "f", "true").unwrap();
        assert_eq!(d.text(), "[a]\nb = { c = 1, d = 2, f = true }\ne = 3\n");
        d.remove_key(&["a", "b"], "c").unwrap();
        assert_eq!(d.text(), "[a]\nb = { d = 2, f = true }\ne = 3\n");
    }

    #[test]
    fn arrays_as_cargo() {
        let remove = |d: &mut Document, path: &[&str], gone: &[&str]| {
            d.edit_array(path, |array| {
                let found: Vec<usize> = array
                    .strings()
                    .into_iter()
                    .filter(|(_, value)| gone.contains(&value.as_str()))
                    .map(|(index, _)| index)
                    .collect();
                for index in found.into_iter().rev() {
                    array.remove(index);
                }
            })
            .unwrap();
        };
        let mut d = doc(TRICKY);
        remove(&mut d, &["features", "x"], &["cfg-if/core"]);
        assert!(
            d.text().contains(
                "x = [\n    \"dep:opt\",   # c1\n    \"opt?/f\",\n    \"ryu/small\"\n]\n"
            )
        );
        let mut d = doc(TRICKY);
        remove(&mut d, &["features", "x"], &["ryu/small"]);
        assert!(d.text().contains("    \"opt?/f\",\n \"cfg-if/core\"\n]\n"));
        let mut d = doc(TRICKY);
        remove(&mut d, &["features", "x"], &["dep:opt", "opt?/f"]);
        assert!(
            d.text()
                .contains("x = [\n   # c1\n\n    \"ryu/small\", \"cfg-if/core\"\n]\n")
        );
        let mut d = doc(TRICKY);
        remove(&mut d, &["features", "x"], &["ryu/small", "cfg-if/core"]);
        assert!(
            d.text()
                .contains("x = [\n    \"dep:opt\",   # c1\n    \"opt?/f\"\n\n]\n")
        );
        let mut d = doc(
            "[features]\na = [\"dep:a\"]\nb = [\"x\", \"dep:a\",]\nc = [ \"dep:a\" , \"y\" ]\n",
        );
        for name in ["a", "b", "c"] {
            remove(&mut d, &["features", name], &["dep:a"]);
        }
        assert_eq!(
            d.text(),
            "[features]\na = []\nb = [\"x\",]\nc = [ \"y\" ]\n"
        );
        d.edit_array(&["features", "c"], |array| array.set_string(0, "z/w"))
            .unwrap();
        assert!(d.text().ends_with("c = [ \"z/w\" ]\n"));
    }

    #[test]
    fn keys_are_quoted_as_cargo_quotes_them() {
        assert_eq!(key_text("a-b_1"), "a-b_1");
        assert_eq!(key_text("cfg(unix)"), "\"cfg(unix)\"");
        assert_eq!(
            key_text("cfg(target_os = \"linux\")"),
            "'cfg(target_os = \"linux\")'"
        );
        assert_eq!(key_text(""), "\"\"");
    }
}
