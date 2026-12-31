//! Typed access to TOML tables that remembers which keys were read, so the
//! rest can be reported as `unused manifest key`.

use super::package::Edition;
use super::{Error, Stage, Unsupported, Warning};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use toml::{Table, Value};

/// The warnings and unsupported findings collected while reading one file.
pub(super) struct Diag {
    pub file: PathBuf,
    pub warnings: Vec<Warning>,
    pub unsupported: Vec<Unsupported>,
}

impl Diag {
    pub fn new(file: &Path) -> Diag {
        Diag {
            file: file.to_path_buf(),
            warnings: Vec::new(),
            unsupported: Vec::new(),
        }
    }

    pub fn warn(&mut self, stage: Stage, message: impl Into<String>) {
        self.warnings.push(Warning {
            file: self.file.clone(),
            message: message.into(),
            stage,
        });
    }

    /// The warnings in the order cargo prints them.
    pub fn sorted(warnings: Vec<Warning>) -> Vec<Warning> {
        let mut warnings = warnings;
        warnings.sort_by(|a, b| {
            a.stage.cmp(&b.stage).then_with(|| match a.stage {
                Stage::Keys => a.message.cmp(&b.message),
                _ => std::cmp::Ordering::Equal,
            })
        });
        warnings
    }

    /// Reports the key at `path` as unknown.
    pub fn unused(&mut self, stage: Stage, path: &str) {
        self.warn(stage, format!("unused manifest key: {path}"));
    }

    /// Reports the underscore spelling `old` of the key `new` in `tbl`, if
    /// it is there: a warning, or an error from the 2024 edition on.
    /// `place` is what the table is of, such as ``the `serde` dependency``.
    pub fn underscore(
        &mut self,
        stage: Stage,
        edition: Edition,
        tbl: &Tbl<'_>,
        (old, new): (&str, &str),
        place: &str,
    ) -> Result<(), Error> {
        if !tbl.contains(old) {
            return Ok(());
        }
        if edition >= Edition::E2024 {
            return Err(tbl.err(
                old,
                format!(
                    "`{old}` is unsupported as of the 2024 edition; instead use `{new}`\n(in \
                     {place})"
                ),
            ));
        }
        self.warn(
            stage,
            if tbl.contains(new) {
                format!("`{old}` is redundant with `{new}`, preferring `{new}` in {place}")
            } else {
                format!(
                    "`{old}` is deprecated in favor of `{new}` and will not work in the 2024 \
                     edition\n(in {place})"
                )
            },
        );
        Ok(())
    }

    pub fn unsupported(&mut self, key: impl Into<String>, what: impl Into<String>) {
        self.unsupported.push(Unsupported {
            file: self.file.clone(),
            key: key.into(),
            what: what.into(),
        });
    }
}

/// `path.key`, quoting `key` when it is not a bare TOML key.
pub(super) fn join_key(path: &str, key: &str) -> String {
    let bare = !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    let key = if bare {
        key.to_string()
    } else if key.contains('\'') {
        format!("{key:?}")
    } else {
        format!("'{key}'")
    };
    if path.is_empty() {
        key
    } else {
        format!("{path}.{key}")
    }
}

/// A human name for the type of a TOML value.
fn type_name(value: &Value) -> &'static str {
    match value {
        Value::String(_) => "a string",
        Value::Integer(_) => "an integer",
        Value::Float(_) => "a float",
        Value::Boolean(_) => "a boolean",
        Value::Datetime(_) => "a date",
        Value::Array(_) => "an array",
        Value::Table(_) => "a table",
    }
}

/// `expected <what>, found <type of value>`.
pub(super) fn expected(what: &str, value: &Value) -> String {
    format!("expected {what}, found {}", type_name(value))
}

/// An array of strings, or the message saying it is not one.
pub(super) fn string_array(value: &Value) -> Result<Vec<String>, String> {
    let Value::Array(items) = value else {
        return Err(expected("an array of strings", value));
    };
    items
        .iter()
        .map(|item| match item {
            Value::String(s) => Ok(s.clone()),
            other => Err(expected("an array of strings", other).replace("found", "found in it")),
        })
        .collect()
}

/// A table of a manifest, at a dotted path, tracking the keys that are read.
pub(super) struct Tbl<'a> {
    file: &'a Path,
    path: String,
    /// The path without any quotes, as cargo names unknown keys.
    plain: String,
    table: &'a Table,
    used: RefCell<Vec<&'a str>>,
}

impl<'a> Tbl<'a> {
    pub fn new(file: &'a Path, path: impl Into<String>, table: &'a Table) -> Tbl<'a> {
        let path = path.into();
        Tbl {
            file,
            plain: path.clone(),
            path,
            table,
            used: RefCell::new(Vec::new()),
        }
    }

    /// The table `table` that is at `key` in this one.
    pub fn sub<'b>(&self, key: &str, table: &'b Table) -> Tbl<'b>
    where
        'a: 'b,
    {
        Tbl {
            plain: self.plain_key(key),
            ..Tbl::new(self.file, self.key(key), table)
        }
    }

    /// This table, with its unknown keys named as if it was at `path`:
    /// cargo knows a deprecated section by its new name.
    pub fn as_if_at(mut self, path: String) -> Tbl<'a> {
        self.plain = path;
        self
    }

    /// The dotted path of `key` in this table, without any quotes.
    pub fn plain_key(&self, key: &str) -> String {
        match self.plain.as_str() {
            "" => key.to_string(),
            plain => format!("{plain}.{key}"),
        }
    }

    /// The dotted path of `key` in this table.
    pub fn key(&self, key: &str) -> String {
        join_key(&self.path, key)
    }

    /// The manifest this table is in.
    pub fn file(&self) -> &'a Path {
        self.file
    }

    pub fn err(&self, key: &str, message: impl Into<String>) -> Error {
        Error::new(self.file, Some(self.key(key)), message)
    }

    /// An error about the table itself.
    pub fn err_here(&self, message: impl Into<String>) -> Error {
        let key = (!self.path.is_empty()).then(|| self.path.clone());
        Error::new(self.file, key, message)
    }

    pub fn contains(&self, key: &str) -> bool {
        self.table.contains_key(key)
    }

    pub fn is_empty(&self) -> bool {
        self.table.is_empty()
    }

    /// The value of `key`, which counts as read from now on.
    pub fn get(&self, key: &str) -> Option<&'a Value> {
        let (name, value) = self.table.get_key_value(key)?;
        self.used.borrow_mut().push(name);
        Some(value)
    }

    /// Marks `key` as read without looking at it.
    pub fn ignore(&self, key: &str) {
        let _ = self.get(key);
    }

    pub fn str(&self, key: &str) -> Result<Option<&'a str>, Error> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s)),
            Some(other) => Err(self.err(key, expected("a string", other))),
        }
    }

    pub fn string(&self, key: &str) -> Result<Option<String>, Error> {
        Ok(self.str(key)?.map(str::to_string))
    }

    pub fn bool(&self, key: &str) -> Result<Option<bool>, Error> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::Boolean(b)) => Ok(Some(*b)),
            Some(other) => Err(self.err(key, expected("a boolean", other))),
        }
    }

    pub fn int(&self, key: &str) -> Result<Option<i64>, Error> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::Integer(i)) => Ok(Some(*i)),
            Some(other) => Err(self.err(key, expected("an integer", other))),
        }
    }

    pub fn strings(&self, key: &str) -> Result<Option<Vec<String>>, Error> {
        match self.get(key) {
            None => Ok(None),
            Some(value) => string_array(value)
                .map(Some)
                .map_err(|message| self.err(key, message)),
        }
    }

    /// The table at `key`.
    pub fn table(&self, key: &str) -> Result<Option<Tbl<'a>>, Error> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::Table(table)) => Ok(Some(self.sub(key, table))),
            Some(other) => Err(self.err(key, expected("a table", other))),
        }
    }

    /// The array of tables at `key` (`[[bin]]`); `None` when the key is
    /// absent. Entry `n` is at the path `key.n`.
    pub fn tables(&self, key: &str) -> Result<Option<Vec<Tbl<'a>>>, Error> {
        let items = match self.get(key) {
            None => return Ok(None),
            Some(Value::Array(items)) => items,
            Some(other) => return Err(self.err(key, expected("an array of tables", other))),
        };
        let mut out = Vec::new();
        for (i, item) in items.iter().enumerate() {
            match item {
                Value::Table(table) => {
                    out.push(Tbl::new(self.file, format!("{}.{i}", self.key(key)), table));
                }
                other => return Err(self.err(key, expected("an array of tables", other))),
            }
        }
        Ok(Some(out))
    }

    /// Every entry, all of which count as read.
    pub fn entries(&self) -> impl Iterator<Item = (&'a str, &'a Value)> + use<'a> {
        let mut used = self.used.borrow_mut();
        used.clear();
        used.extend(self.table.keys().map(String::as_str));
        self.table.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// Every entry, none of which counts as read for that.
    pub fn entries_unread(&self) -> impl Iterator<Item = (&'a str, &'a Value)> + use<'a> {
        self.table.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// Reports the keys that were never read, as cargo does.
    pub fn finish(&self, stage: Stage, diag: &mut Diag) {
        let used = self.used.borrow();
        for key in self.table.keys() {
            if !used.contains(&key.as_str()) {
                diag.unused(stage, &self.plain_key(key));
            }
        }
    }
}
