//! `cfg(...)` expressions, as used by target-specific dependencies.
//!
//! The key of a `[target.'<spec>'.dependencies]` table is a [`Platform`]:
//! either a target triple (`x86_64-pc-windows-msvc`) or `cfg(<expr>)`, where
//! the [`CfgExpr`] is made of `all(...)`, `any(...)`, `not(...)`, `true`,
//! `false`, names (`unix`) and `key = "value"` pairs (`target_os = "linux"`).
//!
//! A platform is evaluated against a target: its triple and its [`CfgSet`],
//! the configuration that `rustc --print cfg` reports for it.
//!
//! The syntax is cargo's (its `cargo-platform` crate), which is narrower
//! than rustc's: a string has no escapes and ends at the next `"`, and only
//! spaces may separate tokens, not tabs or line breaks.

use std::collections::HashSet;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::str::FromStr;

/// Why a platform, a cfg expression or the output of `rustc --print cfg`
/// could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CfgError {
    /// The text that was being parsed.
    input: String,
    /// What is wrong with it.
    problem: String,
}

impl CfgError {
    fn new(input: &str, problem: impl Into<String>) -> CfgError {
        CfgError {
            input: input.to_string(),
            problem: problem.into(),
        }
    }
}

impl fmt::Display for CfgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "failed to parse `{}` as a cfg expression: {}",
            self.input, self.problem
        )
    }
}

impl std::error::Error for CfgError {}

/// The name of a cfg: `unix`, `target_os`, or a raw identifier (`r#true`).
///
/// Two identifiers are equal when their names are, raw or not.
#[derive(Debug, Clone, Eq)]
pub struct Ident {
    /// The name, without the `r#` of a raw identifier.
    pub name: String,
    /// Whether it was written as a raw identifier, `r#name`.
    pub raw: bool,
}

impl Ident {
    /// A plain (not raw) identifier. The name is not checked.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn new(name: impl Into<String>) -> Ident {
        Ident {
            name: name.into(),
            raw: false,
        }
    }
}

impl PartialEq for Ident {
    fn eq(&self, other: &Ident) -> bool {
        self.name == other.name
    }
}

impl Hash for Ident {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.name.hash(state);
    }
}

impl fmt::Display for Ident {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.raw {
            f.write_str("r#")?;
        }
        f.write_str(&self.name)
    }
}

/// One cfg: a name that is set (`unix`) or a key with one of its values
/// (`target_os = "linux"`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Cfg {
    /// A name, such as `unix` or `debug_assertions`.
    Name(Ident),
    /// A key and a value, such as `target_os = "linux"`.
    KeyPair(Ident, String),
}

impl Cfg {
    /// The cfg `name`.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn name(name: impl Into<String>) -> Cfg {
        Cfg::Name(Ident::new(name))
    }

    /// The cfg `key = "value"`.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn pair(key: impl Into<String>, value: impl Into<String>) -> Cfg {
        Cfg::KeyPair(Ident::new(key), value.into())
    }
}

impl fmt::Display for Cfg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Cfg::Name(name) => write!(f, "{name}"),
            Cfg::KeyPair(key, value) => write!(f, "{key} = \"{value}\""),
        }
    }
}

impl FromStr for Cfg {
    type Err = CfgError;

    /// Parses `name` or `key = "value"`.
    fn from_str(s: &str) -> Result<Cfg, CfgError> {
        let mut parser = Parser::new(s);
        let cfg = parser.cfg()?;
        parser.finish()?;
        Ok(cfg)
    }
}

/// A cfg expression: what is written inside `cfg(...)`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CfgExpr {
    /// `not(expr)`
    Not(Box<CfgExpr>),
    /// `all(a, b, ...)`: true when empty.
    All(Vec<CfgExpr>),
    /// `any(a, b, ...)`: false when empty.
    Any(Vec<CfgExpr>),
    /// A single cfg, true if the target has it.
    Value(Cfg),
    /// `true`
    True,
    /// `false`
    False,
}

impl CfgExpr {
    /// Parses an expression, without the surrounding `cfg(` and `)`.
    pub fn parse(text: &str) -> Result<CfgExpr, CfgError> {
        let mut parser = Parser::new(text);
        let expr = parser.expr()?;
        parser.finish()?;
        Ok(expr)
    }

    /// Whether the expression holds for a target with these cfgs.
    pub fn matches(&self, cfgs: &CfgSet) -> bool {
        match self {
            CfgExpr::Not(expr) => !expr.matches(cfgs),
            CfgExpr::All(exprs) => exprs.iter().all(|e| e.matches(cfgs)),
            CfgExpr::Any(exprs) => exprs.iter().any(|e| e.matches(cfgs)),
            CfgExpr::Value(cfg) => cfgs.contains(cfg),
            CfgExpr::True => true,
            CfgExpr::False => false,
        }
    }
}

impl fmt::Display for CfgExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fn list(f: &mut fmt::Formatter<'_>, exprs: &[CfgExpr]) -> fmt::Result {
            for (i, expr) in exprs.iter().enumerate() {
                if i > 0 {
                    f.write_str(", ")?;
                }
                write!(f, "{expr}")?;
            }
            Ok(())
        }
        match self {
            CfgExpr::Not(expr) => write!(f, "not({expr})"),
            CfgExpr::All(exprs) => {
                f.write_str("all(")?;
                list(f, exprs)?;
                f.write_str(")")
            }
            CfgExpr::Any(exprs) => {
                f.write_str("any(")?;
                list(f, exprs)?;
                f.write_str(")")
            }
            CfgExpr::Value(cfg) => write!(f, "{cfg}"),
            CfgExpr::True => f.write_str("true"),
            CfgExpr::False => f.write_str("false"),
        }
    }
}

impl FromStr for CfgExpr {
    type Err = CfgError;

    fn from_str(s: &str) -> Result<CfgExpr, CfgError> {
        CfgExpr::parse(s)
    }
}

/// What a target-specific table applies to: a target by name, or every
/// target a cfg expression holds for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Platform {
    /// A target triple, or the name of a custom target.
    Name(String),
    /// `cfg(expr)`
    Cfg(CfgExpr),
}

impl Platform {
    /// Parses the key of a `[target.'<spec>']` table.
    ///
    /// A spec that starts with `cfg(` and ends with `)` is a cfg expression.
    /// Anything else is a target name, made of letters, digits, `_`, `-`
    /// and `.`.
    pub fn parse(text: &str) -> Result<Platform, CfgError> {
        if let Some(inner) = text.strip_prefix("cfg(").and_then(|s| s.strip_suffix(')')) {
            return CfgExpr::parse(inner).map(Platform::Cfg);
        }
        let bad = text
            .chars()
            .find(|&c| !(c.is_alphanumeric() || c == '_' || c == '-' || c == '.'));
        match bad {
            None => Ok(Platform::Name(text.to_string())),
            Some(_) if text.contains('(') => Err(CfgError::new(
                text,
                "invalid target specifier: unexpected `(` character, \
                 cfg expressions must start with `cfg(`",
            )),
            Some(c) => Err(CfgError::new(
                text,
                format!("invalid target specifier: unexpected character {c} in target name"),
            )),
        }
    }

    /// Whether this platform covers the target named `triple`, whose
    /// configuration is `cfgs`.
    pub fn matches(&self, triple: &str, cfgs: &CfgSet) -> bool {
        match self {
            Platform::Name(name) => name == triple,
            Platform::Cfg(expr) => expr.matches(cfgs),
        }
    }

    /// What cargo warns of in a platform that parses but does not mean what
    /// its author wants: `feature = "..."` and the cfgs that depend on the
    /// profile rather than on the target, none of which are set when
    /// target-specific dependencies are selected. One per use.
    pub fn warnings(&self) -> Vec<String> {
        fn walk(expr: &CfgExpr, out: &mut Vec<String>) {
            match expr {
                CfgExpr::Not(expr) => walk(expr, out),
                CfgExpr::All(exprs) | CfgExpr::Any(exprs) => {
                    exprs.iter().for_each(|e| walk(e, out));
                }
                CfgExpr::Value(Cfg::Name(name)) => {
                    if matches!(
                        name.name.as_str(),
                        "test" | "debug_assertions" | "proc_macro"
                    ) {
                        out.push(format!(
                            "Found `{name}` in `target.'cfg(...)'.dependencies`. This value \
                             is not supported for selecting dependencies and will not work as \
                             expected. To learn more visit \
                             https://doc.rust-lang.org/cargo/reference/\
                             specifying-dependencies.html#platform-specific-dependencies"
                        ));
                    }
                }
                CfgExpr::Value(Cfg::KeyPair(key, _)) => {
                    if key.name == "feature" {
                        out.push(
                            "Found `feature = ...` in `target.'cfg(...)'.dependencies`. This \
                             key is not supported for selecting dependencies and will not work \
                             as expected. Use the [features] section instead: \
                             https://doc.rust-lang.org/cargo/reference/features.html"
                                .to_string(),
                        );
                    }
                }
                CfgExpr::True | CfgExpr::False => {}
            }
        }
        let mut out = Vec::new();
        if let Platform::Cfg(expr) = self {
            walk(expr, &mut out);
        }
        out
    }
}

impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Platform::Name(name) => f.write_str(name),
            Platform::Cfg(expr) => write!(f, "cfg({expr})"),
        }
    }
}

impl FromStr for Platform {
    type Err = CfgError;

    fn from_str(s: &str) -> Result<Platform, CfgError> {
        Platform::parse(s)
    }
}

/// The configuration of a target: every cfg that is set for it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CfgSet {
    cfgs: HashSet<Cfg>,
}

impl CfgSet {
    /// A set with no cfg.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn new() -> CfgSet {
        CfgSet::default()
    }

    /// Reads the output of `rustc --print cfg`: one cfg per line, either
    /// `name` or `key="value"`. A key may come on several lines, once per
    /// value.
    ///
    /// rustc writes a value as it is, escaping nothing, so the value is
    /// everything between the first quote and the last one of the line
    /// (`a"b\c` in `key="a"b\c"`). A value holding a line break, which only
    /// a `--cfg` flag can produce, cannot be read back and is an error.
    pub fn from_rustc(output: &str) -> Result<CfgSet, CfgError> {
        let mut cfgs = HashSet::new();
        for line in output.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            cfgs.insert(rustc_line(line)?);
        }
        Ok(CfgSet { cfgs })
    }

    /// Adds a cfg. Returns whether it was not there yet.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn insert(&mut self, cfg: Cfg) -> bool {
        self.cfgs.insert(cfg)
    }

    /// Whether the cfg is set.
    pub fn contains(&self, cfg: &Cfg) -> bool {
        self.cfgs.contains(cfg)
    }

    /// Whether the name is set, as in `cfg(unix)`.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn has_name(&self, name: &str) -> bool {
        self.cfgs.contains(&Cfg::name(name))
    }

    /// Whether the key has this value, as in `cfg(target_os = "linux")`.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn has_pair(&self, key: &str, value: &str) -> bool {
        self.cfgs.contains(&Cfg::pair(key, value))
    }

    /// The values of a key, in no particular order: `target_feature` has
    /// many, `target_os` one.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn values<'a>(&'a self, key: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.cfgs.iter().filter_map(move |cfg| match cfg {
            Cfg::KeyPair(k, value) if k.name == key => Some(value.as_str()),
            _ => None,
        })
    }

    /// Every cfg, in no particular order.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn iter(&self) -> impl Iterator<Item = &Cfg> {
        self.cfgs.iter()
    }

    /// How many cfgs are set.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn len(&self) -> usize {
        self.cfgs.len()
    }

    /// Whether no cfg is set.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn is_empty(&self) -> bool {
        self.cfgs.is_empty()
    }
}

impl FromIterator<Cfg> for CfgSet {
    fn from_iter<I: IntoIterator<Item = Cfg>>(iter: I) -> CfgSet {
        CfgSet {
            cfgs: iter.into_iter().collect(),
        }
    }
}

/// Parses one line of `rustc --print cfg`.
fn rustc_line(line: &str) -> Result<Cfg, CfgError> {
    let (key, value) = match line.split_once('=') {
        Some((key, value)) => (key.trim_end(), Some(value.trim_start())),
        None => (line, None),
    };
    let (name, raw) = match key.strip_prefix("r#") {
        Some(name) => (name, true),
        None => (key, false),
    };
    let mut chars = name.chars();
    let valid = chars.next().is_some_and(is_ident_start) && chars.all(is_ident_rest);
    if !valid {
        return Err(CfgError::new(
            line,
            format!("`{key}` is not a cfg name, in the output of `rustc --print cfg`"),
        ));
    }
    let ident = Ident {
        name: name.to_string(),
        raw,
    };
    let Some(value) = value else {
        return Ok(Cfg::Name(ident));
    };
    // rustc writes the value between quotes as it is, without escaping
    // anything, so it runs up to the last quote of the line.
    let quoted = (value.len() >= 2)
        .then(|| value.strip_prefix('"')?.strip_suffix('"'))
        .flatten();
    match quoted {
        Some(value) => Ok(Cfg::KeyPair(ident, value.to_string())),
        None => Err(CfgError::new(
            line,
            "expected a quoted string after `=`, in the output of `rustc --print cfg`",
        )),
    }
}

fn is_ident_start(c: char) -> bool {
    c == '_' || c.is_ascii_alphabetic()
}

fn is_ident_rest(c: char) -> bool {
    is_ident_start(c) || c.is_ascii_digit()
}

/// A token of a cfg expression.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Token<'a> {
    LeftParen,
    RightParen,
    /// An identifier, and whether it is raw.
    Ident(bool, &'a str),
    Comma,
    Equals,
    String(&'a str),
}

impl Token<'_> {
    /// What the token is, for error messages.
    fn classify(&self) -> &'static str {
        match self {
            Token::LeftParen => "`(`",
            Token::RightParen => "`)`",
            Token::Ident(..) => "an identifier",
            Token::Comma => "`,`",
            Token::Equals => "`=`",
            Token::String(_) => "a string",
        }
    }
}

/// A recursive-descent parser over the tokens of `orig`.
struct Parser<'a> {
    orig: &'a str,
    /// The offset of the next character to read.
    pos: usize,
    /// A token that was read ahead, with the offset it started at.
    peeked: Option<(usize, Token<'a>)>,
}

impl<'a> Parser<'a> {
    fn new(orig: &'a str) -> Parser<'a> {
        Parser {
            orig,
            pos: 0,
            peeked: None,
        }
    }

    fn error(&self, problem: impl Into<String>) -> CfgError {
        CfgError::new(self.orig, problem)
    }

    /// Reads the next token off the text, with the offset it starts at.
    fn lex(&mut self) -> Result<Option<(usize, Token<'a>)>, CfgError> {
        let rest = &self.orig[self.pos..];
        let trimmed = rest.trim_start_matches(' ');
        let start = self.pos + (rest.len() - trimmed.len());
        let Some(c) = trimmed.chars().next() else {
            self.pos = self.orig.len();
            return Ok(None);
        };
        let simple = match c {
            '(' => Some(Token::LeftParen),
            ')' => Some(Token::RightParen),
            ',' => Some(Token::Comma),
            '=' => Some(Token::Equals),
            _ => None,
        };
        if let Some(token) = simple {
            self.pos = start + 1;
            return Ok(Some((start, token)));
        }
        if c == '"' {
            let body = &trimmed[1..];
            let Some(end) = body.find('"') else {
                return Err(self.error("unterminated string in cfg"));
            };
            self.pos = start + 1 + end + 1;
            return Ok(Some((start, Token::String(&body[..end]))));
        }
        if !is_ident_start(c) {
            return Err(self.error(format!(
                "unexpected character `{c}` in cfg, expected parens, a comma, \
                 an identifier, or a string"
            )));
        }
        let (name, raw) = match trimmed.strip_prefix("r#") {
            Some(name) => match name.chars().next() {
                Some(c) if is_ident_start(c) => (name, true),
                Some(c) => {
                    return Err(self.error(format!(
                        "unexpected character `{c}` in cfg, expected parens, a comma, \
                         an identifier, or a string"
                    )));
                }
                None => {
                    return Err(self.error("expected identifier, but cfg expression ended"));
                }
            },
            None => (trimmed, false),
        };
        let len = name.find(|c: char| !is_ident_rest(c)).unwrap_or(name.len());
        let name_start = start + (trimmed.len() - name.len());
        self.pos = name_start + len;
        Ok(Some((start, Token::Ident(raw, &name[..len]))))
    }

    /// The next token, left in place.
    fn peek(&mut self) -> Result<Option<Token<'a>>, CfgError> {
        if self.peeked.is_none() {
            self.peeked = self.lex()?;
        }
        Ok(self.peeked.map(|(_, token)| token))
    }

    /// Takes the next token.
    fn next(&mut self) -> Result<Option<Token<'a>>, CfgError> {
        match self.peeked.take() {
            Some((_, token)) => Ok(Some(token)),
            None => Ok(self.lex()?.map(|(_, token)| token)),
        }
    }

    /// Takes the next token if it is `token`. Text that is no token at all
    /// is left for whoever reads next to report.
    fn eat_if(&mut self, token: Token<'_>) -> bool {
        if matches!(self.peek(), Ok(Some(found)) if found == token) {
            self.peeked = None;
            return true;
        }
        false
    }

    /// Requires the next token to be `token`.
    fn eat(&mut self, token: Token<'_>) -> Result<(), CfgError> {
        match self.next()? {
            Some(found) if found == token => Ok(()),
            Some(found) => Err(self.error(format!(
                "expected {}, found {}",
                token.classify(),
                found.classify()
            ))),
            None => Err(self.error(format!(
                "expected {}, but cfg expression ended",
                token.classify()
            ))),
        }
    }

    fn expr(&mut self) -> Result<CfgExpr, CfgError> {
        match self.peek()? {
            Some(Token::Ident(false, op @ ("all" | "any"))) => {
                self.next()?;
                let mut exprs = Vec::new();
                self.eat(Token::LeftParen)?;
                while !self.eat_if(Token::RightParen) {
                    exprs.push(self.expr()?);
                    if !self.eat_if(Token::Comma) {
                        self.eat(Token::RightParen)?;
                        break;
                    }
                }
                if op == "all" {
                    Ok(CfgExpr::All(exprs))
                } else {
                    Ok(CfgExpr::Any(exprs))
                }
            }
            Some(Token::Ident(false, "not")) => {
                self.next()?;
                self.eat(Token::LeftParen)?;
                let expr = self.expr()?;
                self.eat(Token::RightParen)?;
                Ok(CfgExpr::Not(Box::new(expr)))
            }
            Some(_) => Ok(match self.cfg()? {
                // As in cargo, `r#true` is `true` too, not a cfg named `true`.
                Cfg::Name(name) if name.name == "true" => CfgExpr::True,
                Cfg::Name(name) if name.name == "false" => CfgExpr::False,
                cfg => CfgExpr::Value(cfg),
            }),
            None => Err(self.error("expected start of a cfg expression, but cfg expression ended")),
        }
    }

    fn cfg(&mut self) -> Result<Cfg, CfgError> {
        match self.next()? {
            Some(Token::Ident(raw, name)) => {
                let ident = Ident {
                    name: name.to_string(),
                    raw,
                };
                if !self.eat_if(Token::Equals) {
                    return Ok(Cfg::Name(ident));
                }
                match self.next()? {
                    Some(Token::String(value)) => Ok(Cfg::KeyPair(ident, value.to_string())),
                    Some(found) => {
                        Err(self.error(format!("expected a string, found {}", found.classify())))
                    }
                    None => Err(self.error("expected a string, but cfg expression ended")),
                }
            }
            Some(found) => {
                Err(self.error(format!("expected identifier, found {}", found.classify())))
            }
            None => Err(self.error("expected identifier, but cfg expression ended")),
        }
    }

    /// Requires the text to be used up.
    fn finish(&mut self) -> Result<(), CfgError> {
        match self.peek() {
            Ok(None) => Ok(()),
            Ok(Some(_)) | Err(_) => {
                let rest = match self.peeked {
                    Some((start, _)) => &self.orig[start..],
                    None => self.orig[self.pos..].trim_start_matches(' '),
                };
                Err(self.error(format!(
                    "unexpected content `{rest}` found after cfg expression"
                )))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `rustc --print cfg --target x86_64-unknown-linux-gnu` prints.
    const LINUX: &str = r#"debug_assertions
panic="unwind"
target_abi=""
target_arch="x86_64"
target_endian="little"
target_env="gnu"
target_family="unix"
target_feature="fxsr"
target_feature="sse"
target_feature="sse2"
target_has_atomic="16"
target_has_atomic="32"
target_has_atomic="64"
target_has_atomic="8"
target_has_atomic="ptr"
target_os="linux"
target_pointer_width="64"
target_vendor="unknown"
unix
"#;

    /// The same for `x86_64-pc-windows-msvc`, with Windows line endings.
    const WINDOWS: &str = "debug_assertions\r\npanic=\"unwind\"\r\ntarget_abi=\"\"\r\n\
        target_arch=\"x86_64\"\r\ntarget_endian=\"little\"\r\ntarget_env=\"msvc\"\r\n\
        target_family=\"windows\"\r\ntarget_feature=\"sse2\"\r\ntarget_os=\"windows\"\r\n\
        target_pointer_width=\"64\"\r\ntarget_vendor=\"pc\"\r\nwindows\r\n";

    const LINUX_TRIPLE: &str = "x86_64-unknown-linux-gnu";
    const WINDOWS_TRIPLE: &str = "x86_64-pc-windows-msvc";

    fn linux() -> CfgSet {
        CfgSet::from_rustc(LINUX).unwrap()
    }

    fn windows() -> CfgSet {
        CfgSet::from_rustc(WINDOWS).unwrap()
    }

    fn expr(text: &str) -> CfgExpr {
        CfgExpr::parse(text).unwrap_or_else(|e| panic!("{e}"))
    }

    fn platform(text: &str) -> Platform {
        Platform::parse(text).unwrap_or_else(|e| panic!("{e}"))
    }

    fn value(text: &str) -> CfgExpr {
        CfgExpr::Value(text.parse().unwrap())
    }

    #[track_caller]
    fn expr_err(text: &str, problem: &str) {
        let error = CfgExpr::parse(text).unwrap_err().to_string();
        assert_eq!(
            error,
            format!("failed to parse `{text}` as a cfg expression: {problem}")
        );
    }

    #[test]
    fn parses_single_cfgs() {
        assert_eq!("foo".parse::<Cfg>().unwrap(), Cfg::name("foo"));
        assert_eq!("_bar9".parse::<Cfg>().unwrap(), Cfg::name("_bar9"));
        assert_eq!(" foo ".parse::<Cfg>().unwrap(), Cfg::name("foo"));
        assert_eq!(
            "foo = \"bar\"".parse::<Cfg>().unwrap(),
            Cfg::pair("foo", "bar")
        );
        assert_eq!("foo=\"\"".parse::<Cfg>().unwrap(), Cfg::pair("foo", ""));
        assert_eq!(
            " foo=\" bar, (baz) = \"".parse::<Cfg>().unwrap(),
            Cfg::pair("foo", " bar, (baz) = ")
        );
        let raw: Cfg = "r#foo".parse().unwrap();
        assert_eq!(raw, Cfg::name("foo"));
        assert_eq!(raw.to_string(), "r#foo");
        assert!(matches!(&raw, Cfg::Name(ident) if ident.raw));
        // An `r` on its own is an ordinary name.
        assert_eq!("r".parse::<Cfg>().unwrap(), Cfg::name("r"));
        assert_eq!("r2".parse::<Cfg>().unwrap(), Cfg::name("r2"));

        assert!("".parse::<Cfg>().is_err());
        assert!("foo bar".parse::<Cfg>().is_err());
        assert!("all(foo)".parse::<Cfg>().is_err());
    }

    #[test]
    fn parses_expressions() {
        assert_eq!(expr("foo"), value("foo"));
        assert_eq!(expr("foo = \"bar\""), value("foo = \"bar\""));
        assert_eq!(expr("true"), CfgExpr::True);
        assert_eq!(expr("false"), CfgExpr::False);
        assert_eq!(expr("r#true"), CfgExpr::True);
        assert_eq!(expr("r#false"), CfgExpr::False);
        assert_eq!(expr("r#all"), value("r#all"));
        assert_eq!(expr("all()"), CfgExpr::All(vec![]));
        assert_eq!(expr("any()"), CfgExpr::Any(vec![]));
        assert_eq!(expr("all(a)"), CfgExpr::All(vec![value("a")]));
        assert_eq!(expr("all(a,)"), CfgExpr::All(vec![value("a")]));
        assert_eq!(
            expr("  all ( a , b = \"c\" )  "),
            CfgExpr::All(vec![value("a"), value("b = \"c\"")])
        );
        assert_eq!(expr("not(a)"), CfgExpr::Not(Box::new(value("a"))));
        assert_eq!(
            expr("any(not(unix), all(windows, target_env = \"msvc\"), true)"),
            CfgExpr::Any(vec![
                CfgExpr::Not(Box::new(value("unix"))),
                CfgExpr::All(vec![value("windows"), value("target_env = \"msvc\"")]),
                CfgExpr::True,
            ])
        );
        assert_eq!("a".parse::<CfgExpr>().unwrap(), value("a"));
    }

    #[test]
    fn expression_errors() {
        expr_err(
            "",
            "expected start of a cfg expression, but cfg expression ended",
        );
        expr_err(
            " ",
            "expected start of a cfg expression, but cfg expression ended",
        );
        expr_err(" all", "expected `(`, but cfg expression ended");
        expr_err("all(a", "expected `)`, but cfg expression ended");
        expr_err("all(a b)", "expected `)`, found an identifier");
        expr_err("not", "expected `(`, but cfg expression ended");
        expr_err("not(a", "expected `)`, but cfg expression ended");
        expr_err("not()", "expected identifier, found `)`");
        expr_err("not(a, b)", "expected `)`, found `,`");
        expr_err("a = ", "expected a string, but cfg expression ended");
        expr_err("a = b", "expected a string, found an identifier");
        expr_err("a = true", "expected a string, found an identifier");
        expr_err("all(a = \"b)", "unterminated string in cfg");
        expr_err(
            "all(a, %)",
            "unexpected character `%` in cfg, expected parens, a comma, \
             an identifier, or a string",
        );
        expr_err(
            "target-os",
            "unexpected content `-os` found after cfg expression",
        );
        expr_err(
            "foo bar",
            "unexpected content `bar` found after cfg expression",
        );
        expr_err(
            "foo, bar",
            "unexpected content `, bar` found after cfg expression",
        );
        expr_err("all = \"x\"", "expected `(`, found `=`");
        expr_err("a %", "unexpected content `%` found after cfg expression");
        expr_err(
            "a = \"b\" \"c",
            "unexpected content `\"c` found after cfg expression",
        );
        expr_err("a)", "unexpected content `)` found after cfg expression");
        expr_err("(a)", "expected identifier, found `(`");
        expr_err("\"a\"", "expected identifier, found a string");
        expr_err("= \"a\"", "expected identifier, found `=`");
        expr_err("r#", "expected identifier, but cfg expression ended");
        expr_err(
            "r#1",
            "unexpected character `1` in cfg, expected parens, a comma, \
             an identifier, or a string",
        );
    }

    #[test]
    fn parses_platforms() {
        assert_eq!(
            platform(LINUX_TRIPLE),
            Platform::Name(LINUX_TRIPLE.to_string())
        );
        assert_eq!(
            platform("thumbv7em-none-eabihf"),
            Platform::Name("thumbv7em-none-eabihf".to_string())
        );
        assert_eq!(
            platform("wasm32-wasip1.2"),
            Platform::Name("wasm32-wasip1.2".into())
        );
        assert_eq!(platform("cfg(unix)"), Platform::Cfg(value("unix")));
        assert_eq!(
            platform("cfg(all(unix, not(target_os = \"linux\")))"),
            Platform::Cfg(expr("all(unix, not(target_os = \"linux\"))"))
        );
        assert_eq!(
            "cfg(windows)".parse::<Platform>().unwrap(),
            Platform::Cfg(value("windows"))
        );

        let error = |text: &str| Platform::parse(text).unwrap_err().to_string();
        assert_eq!(
            error("cfg (unix)"),
            "failed to parse `cfg (unix)` as a cfg expression: invalid target specifier: \
             unexpected `(` character, cfg expressions must start with `cfg(`"
        );
        assert_eq!(
            error("all(unix)"),
            "failed to parse `all(unix)` as a cfg expression: invalid target specifier: \
             unexpected `(` character, cfg expressions must start with `cfg(`"
        );
        assert_eq!(
            error("x86_64 linux"),
            "failed to parse `x86_64 linux` as a cfg expression: \
             invalid target specifier: unexpected character   in target name"
        );
        assert_eq!(
            error("cfg()"),
            "failed to parse `` as a cfg expression: \
             expected start of a cfg expression, but cfg expression ended"
        );
        assert!(Platform::parse("cfg(unix").is_err());
        assert!(Platform::parse("cfg(unix) ").is_err());
        assert!(Platform::parse("cfg(unix))").is_err());
    }

    #[test]
    fn display_parses_back() {
        for text in [
            "foo",
            "r#foo",
            "foo = \"bar\"",
            "true",
            "false",
            "all()",
            "any()",
            "all(a)",
            "not(a)",
            "all(unix, not(target_os = \"linux\"))",
            "any(all(a, b = \"c d\"), not(any(e, f)), true, false)",
        ] {
            let parsed = expr(text);
            assert_eq!(parsed.to_string(), text);
            assert_eq!(expr(&parsed.to_string()), parsed);

            let spec = format!("cfg({text})");
            assert_eq!(platform(&spec).to_string(), spec);
        }
        assert_eq!(
            expr(" all( a ,b= \"c\" , ) ").to_string(),
            "all(a, b = \"c\")"
        );
        assert_eq!(platform(WINDOWS_TRIPLE).to_string(), WINDOWS_TRIPLE);
    }

    #[test]
    fn reads_rustc_print_cfg() {
        let cfgs = linux();
        assert_eq!(cfgs.len(), 19);
        assert!(!cfgs.is_empty());
        assert!(cfgs.has_name("unix"));
        assert!(cfgs.has_name("debug_assertions"));
        assert!(!cfgs.has_name("windows"));
        assert!(!cfgs.has_name("target_os"));
        assert!(cfgs.has_pair("target_os", "linux"));
        assert!(cfgs.has_pair("target_abi", ""));
        assert!(!cfgs.has_pair("target_os", "windows"));
        assert!(cfgs.contains(&Cfg::pair("target_feature", "sse2")));
        let mut features: Vec<&str> = cfgs.values("target_feature").collect();
        features.sort_unstable();
        assert_eq!(features, ["fxsr", "sse", "sse2"]);
        assert_eq!(cfgs.values("target_os").collect::<Vec<_>>(), ["linux"]);
        assert_eq!(cfgs.iter().count(), 19);

        let cfgs = windows();
        assert!(cfgs.has_name("windows"));
        assert!(cfgs.has_pair("target_env", "msvc"));
        assert!(cfgs.has_pair("target_vendor", "pc"));

        assert!(CfgSet::from_rustc("").unwrap().is_empty());
        assert!(CfgSet::from_rustc("\n\n").unwrap().is_empty());
    }

    #[test]
    fn rustc_values_are_taken_as_written() {
        // What rustc prints for `--cfg 'quote="a\"b\\c"'`: nothing is escaped.
        let cfgs = CfgSet::from_rustc(concat!(
            "quote=\"a\"b\\c\"\n",
            "slash=\"a\\\"\n",
            "equals=\"a=b\"\n",
            "unicode=\"\u{e9}t\u{e9}\"\n",
            "spaced = \"x\"\n",
            "  indented\n",
            "r#raw\n",
        ))
        .unwrap();
        assert!(cfgs.has_pair("quote", "a\"b\\c"));
        assert!(cfgs.has_pair("slash", "a\\"));
        assert!(cfgs.has_pair("equals", "a=b"));
        assert!(cfgs.has_pair("unicode", "\u{e9}t\u{e9}"));
        assert!(cfgs.has_pair("spaced", "x"));
        assert!(cfgs.has_name("indented"));
        assert!(cfgs.has_name("raw"));
        assert_eq!(cfgs.len(), 7);

        let error = |text: &str| CfgSet::from_rustc(text).unwrap_err().to_string();
        assert_eq!(
            error("unix\ntarget_os=linux\n"),
            "failed to parse `target_os=linux` as a cfg expression: expected a quoted \
             string after `=`, in the output of `rustc --print cfg`"
        );
        assert_eq!(
            error("target-os=\"linux\""),
            "failed to parse `target-os=\"linux\"` as a cfg expression: `target-os` is \
             not a cfg name, in the output of `rustc --print cfg`"
        );
        // A value cut by a line break leaves two lines that are not cfgs.
        assert!(CfgSet::from_rustc("a=\"x\ny\"\n").is_err());
        assert!(CfgSet::from_rustc("a=\"").is_err());
        assert!(CfgSet::from_rustc("a=").is_err());
        assert!(CfgSet::from_rustc("=\"x\"").is_err());
        assert!(CfgSet::from_rustc("9a").is_err());
        assert!(CfgSet::from_rustc("a b").is_err());
    }

    #[test]
    fn evaluates_expressions() {
        let linux = linux();
        let windows = windows();
        let cases = [
            ("unix", true, false),
            ("windows", false, true),
            ("target_os = \"linux\"", true, false),
            ("target_os = \"LINUX\"", false, false),
            ("target_os", false, false),
            ("not(unix)", false, true),
            ("all()", true, true),
            ("any()", false, false),
            ("true", true, true),
            ("false", false, false),
            ("r#true", true, true),
            ("not(false)", true, true),
            ("all(unix, target_pointer_width = \"64\")", true, false),
            ("all(unix, not(target_os = \"linux\"))", false, false),
            ("any(unix, windows)", true, true),
            (
                "any(target_env = \"msvc\", target_env = \"musl\")",
                false,
                true,
            ),
            (
                "all(target_arch = \"x86_64\", any(unix, windows))",
                true,
                true,
            ),
            ("target_feature = \"sse2\"", true, true),
            ("target_feature = \"fxsr\"", true, false),
            ("not(any(unix, windows))", false, false),
            ("all(unix, false)", false, false),
            ("any(windows, true)", true, true),
            ("r#unix", true, false),
            ("feature = \"std\"", false, false),
        ];
        for (text, on_linux, on_windows) in cases {
            let expr = expr(text);
            assert_eq!(expr.matches(&linux), on_linux, "{text} on linux");
            assert_eq!(expr.matches(&windows), on_windows, "{text} on windows");
        }
    }

    #[test]
    fn evaluates_platforms() {
        let linux = linux();
        let windows = windows();

        let named = platform(LINUX_TRIPLE);
        assert!(named.matches(LINUX_TRIPLE, &linux));
        assert!(!named.matches(WINDOWS_TRIPLE, &windows));
        // A name is compared as is, and never looks at the cfgs.
        assert!(!named.matches("x86_64-unknown-linux-musl", &linux));
        assert!(named.matches(LINUX_TRIPLE, &CfgSet::new()));

        let cfg = platform("cfg(all(unix, not(target_os = \"macos\")))");
        assert!(cfg.matches(LINUX_TRIPLE, &linux));
        assert!(!cfg.matches(WINDOWS_TRIPLE, &windows));

        let mut custom = CfgSet::new();
        assert!(custom.insert(Cfg::name("unix")));
        assert!(!custom.insert(Cfg::name("unix")));
        assert!(cfg.matches("my-custom-target", &custom));
        let collected: CfgSet = [Cfg::name("unix")].into_iter().collect();
        assert_eq!(collected, custom);
    }

    #[test]
    fn warns_about_cfgs_that_never_apply() {
        assert!(platform("cfg(unix)").warnings().is_empty());
        assert!(platform(LINUX_TRIPLE).warnings().is_empty());
        assert!(platform("cfg(target_os = \"linux\")").warnings().is_empty());

        let warnings = platform("cfg(all(unix, feature = \"std\"))").warnings();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].starts_with("Found `feature = ...` in"));

        let warnings = platform("cfg(any(test, not(debug_assertions), proc_macro))").warnings();
        assert_eq!(warnings.len(), 3);
        assert!(warnings[0].starts_with("Found `test` in"));
    }
}
