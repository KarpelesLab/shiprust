//! The web API of a registry: publishing, yanking, owners and search.
//!
//! The protocol is cargo's, described in
//! <https://doc.rust-lang.org/cargo/reference/registry-web-api.html>. The
//! host is the `api` of the registry's `config.json`; every path is under
//! `/api/v1/crates`. A request carries what cargo's carries: `Accept:
//! application/json`, the token alone in `Authorization` when the call
//! needs one, a `Content-Type` with a body, and a `User-Agent` that names
//! `ship` and nothing else.
//!
//! A request is made once: none of these calls is safe to repeat blindly.
//! Redirects are not followed, so the token never leaves the host it was
//! meant for.
//!
//! Failures are worded as cargo words them ([`Api::call`]).

use super::http::header_names;
use crate::install::download::USER_AGENT;
use crate::json::{self, Value};
use std::io::Read;
use std::time::Duration;

/// The most a response may weigh.
const MAX_RESPONSE: u64 = 16 << 20;

/// Writes `value` as JSON, without spaces: what cargo sends.
pub fn write_json(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Value::Number(number) => out.push_str(&number.to_string()),
        Value::String(text) => json::write_string(out, text),
        Value::Array(items) => {
            out.push('[');
            for (at, item) in items.iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                write_json(out, item);
            }
            out.push(']');
        }
        Value::Object(members) => {
            out.push('{');
            for (at, (name, member)) in members.iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                json::write_string(out, name);
                out.push(':');
                write_json(out, member);
            }
            out.push('}');
        }
    }
}

/// `text` as it goes into a URL: everything but letters, digits and
/// `-._~` percent-encoded.
pub fn percent_encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The reason phrase cargo shows after a status.
fn reason(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        413 => "Payload Too Large",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}

/// The web API of one registry.
#[derive(Debug, Clone)]
pub struct Api {
    /// The `api` of the registry's `config.json`, without a trailing `/`.
    host: String,
    /// The token to send with the calls that need one.
    token: Option<String>,
}

/// One crate of a search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// Its name.
    pub name: String,
    /// Its newest version.
    pub max_version: String,
    /// Its description.
    pub description: Option<String>,
}

/// An owner of a crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owner {
    /// The login.
    pub login: String,
    /// The name, when the registry gives one.
    pub name: Option<String>,
}

impl Api {
    /// The API at `host`, with the token to authenticate with.
    pub fn new(host: &str, token: Option<String>) -> Api {
        Api {
            host: host.trim_end_matches('/').to_string(),
            token,
        }
    }

    /// The host, as error messages name the registry.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Makes one request to `path` (under `/api/v1`) and gives the JSON of
    /// the answer. `auth` sends the token.
    ///
    /// The errors are cargo's: a status other than 200 with a JSON body of
    /// `errors` is ``the remote server responded with an error (status 403
    /// Forbidden): <details>``; such a body with status 200 is the same
    /// without the status; any other failure shows the status, the
    /// response headers and the body.
    pub fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<(&str, Vec<u8>)>,
        auth: bool,
    ) -> Result<Value, String> {
        let url = format!("{}/api/v1{path}", self.host);
        let mut request = rsurl::Request::new(method, &url)
            .map_err(|e| e.to_string())?
            .header("User-Agent", USER_AGENT)
            .header("Accept", "application/json")
            // The answers are small, and read as they come.
            .header("Accept-Encoding", "identity")
            .decompress(false)
            .follow_redirects(false)
            .connect_timeout(Duration::from_secs(30))
            .read_timeout(Some(Duration::from_secs(120)));
        if auth {
            let token = self
                .token
                .as_deref()
                .ok_or("no token to authenticate with")?;
            request = request.header("Authorization", token);
        }
        if let Some((content_type, data)) = body {
            request = request.header("Content-Type", content_type).body(data);
        }
        if super::http::proxied(&url) {
            request = request.proxy_resolver(std::sync::Arc::new(rsurl::net::from_env()));
        }
        let mut reader = request.send_reader().map_err(|e| e.to_string())?;
        let status = reader.status();
        let mut data = Vec::new();
        (&mut reader)
            .take(MAX_RESPONSE)
            .read_to_end(&mut data)
            .map_err(|e| format!("failed to read the response: {e}"))?;
        let text = String::from_utf8_lossy(&data).into_owned();
        let parsed = json::parse(&text);
        let details = parsed.as_ref().ok().and_then(|value| {
            let errors = value.get("errors")?.as_array()?;
            let details: Vec<&str> = errors
                .iter()
                .filter_map(|error| error.str("detail"))
                .collect();
            Some(details.join(", "))
        });
        match (status, details, parsed) {
            (200, None, Ok(value)) => Ok(value),
            (200, None, Err(e)) => Err(e.to_string()),
            (200, Some(details), _) => Err(format!(
                "the remote server responded with an error: {details}"
            )),
            (status, Some(details), _) => Err(format!(
                "the remote server responded with an error (status {status} {}): {details}",
                reason(status)
            )),
            (status, None, _) => {
                let mut message =
                    format!("failed to get a 200 OK response, got {status}\nheaders:\n");
                for (name, value) in header_names(&reader) {
                    // What the server said, never what was sent.
                    message.push_str(&format!("\t{name}: {value}\n"));
                }
                message.push_str(&format!("body:\n{text}"));
                Err(message)
            }
        }
    }

    /// `PUT /api/v1/crates/new`: publishes a crate file with its metadata
    /// (`metadata`, JSON). The answer holds the registry's warnings:
    /// invalid categories, invalid badges, and others.
    pub fn publish(&self, metadata: &str, krate: &[u8]) -> Result<Vec<String>, String> {
        let mut body = Vec::with_capacity(8 + metadata.len() + krate.len());
        body.extend_from_slice(&(metadata.len() as u32).to_le_bytes());
        body.extend_from_slice(metadata.as_bytes());
        body.extend_from_slice(&(krate.len() as u32).to_le_bytes());
        body.extend_from_slice(krate);
        let answer = self.call(
            "PUT",
            "/crates/new",
            Some(("application/octet-stream", body)),
            true,
        )?;
        let mut warnings = Vec::new();
        let list = |name: &str| -> Vec<String> {
            answer
                .get("warnings")
                .and_then(|warnings| warnings.get(name))
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default()
        };
        let categories = list("invalid_categories");
        if !categories.is_empty() {
            warnings.push(format!(
                "the following are not valid category slugs and were ignored: {}. Please see \
                 https://crates.io/category_slugs for the list of all category slugs. ",
                categories.join(", ")
            ));
        }
        let badges = list("invalid_badges");
        if !badges.is_empty() {
            warnings.push(format!(
                "the following are not valid badges and were ignored: {}. Either the badge \
                 type specified is unknown or a required attribute is missing. Please see \
                 https://doc.rust-lang.org/cargo/reference/manifest.html#package-metadata for \
                 valid badge types and their required attributes.",
                badges.join(", ")
            ));
        }
        warnings.extend(list("other"));
        Ok(warnings)
    }

    /// `DELETE .../yank`, or `PUT .../unyank` with `undo`.
    pub fn yank(&self, name: &str, version: &str, undo: bool) -> Result<(), String> {
        let (method, action) = if undo {
            ("PUT", "unyank")
        } else {
            ("DELETE", "yank")
        };
        let path = format!("/crates/{name}/{version}/{action}");
        self.call(method, &path, None, true).map(|_| ())
    }

    /// `GET .../owners`.
    pub fn owners(&self, name: &str) -> Result<Vec<Owner>, String> {
        let answer = self.call("GET", &format!("/crates/{name}/owners"), None, true)?;
        let users = answer.get("users").and_then(Value::as_array).unwrap_or(&[]);
        Ok(users
            .iter()
            .filter_map(|user| {
                Some(Owner {
                    login: user.str("login")?.to_string(),
                    name: user.str("name").map(str::to_string),
                })
            })
            .collect())
    }

    /// `PUT .../owners` (or `DELETE` with `remove`): invites or removes
    /// `logins`. The answer is what the registry says of it.
    pub fn change_owners(
        &self,
        name: &str,
        logins: &[String],
        remove: bool,
    ) -> Result<String, String> {
        let users = logins.iter().cloned().map(Value::String).collect();
        let mut body = String::new();
        write_json(
            &mut body,
            &Value::Object(vec![("users".to_string(), Value::Array(users))]),
        );
        let answer = self.call(
            if remove { "DELETE" } else { "PUT" },
            &format!("/crates/{name}/owners"),
            Some(("application/json", body.into_bytes())),
            true,
        )?;
        Ok(answer.str("msg").unwrap_or_default().to_string())
    }

    /// `GET /api/v1/crates?q=`: at most `limit` crates that match
    /// `query`, and how many match in all. No token is sent.
    pub fn search(&self, query: &str, limit: u32) -> Result<(Vec<Found>, u64), String> {
        let path = format!("/crates?q={}&per_page={limit}", percent_encode(query));
        let answer = self.call("GET", &path, None, false)?;
        let crates = answer
            .get("crates")
            .and_then(Value::as_array)
            .unwrap_or(&[]);
        let found = crates
            .iter()
            .filter_map(|krate| {
                Some(Found {
                    name: krate.str("name")?.to_string(),
                    max_version: krate.str("max_version")?.to_string(),
                    description: krate.str("description").map(str::to_string),
                })
            })
            .collect();
        let total = answer
            .get("meta")
            .and_then(|meta| meta.get("total"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        Ok((found, total))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_and_urls() {
        let value = Value::Object(vec![
            (
                "a".into(),
                Value::Array(vec![Value::Null, Value::Bool(true)]),
            ),
            ("b\"".into(), Value::String("x\ny".into())),
        ]);
        let mut out = String::new();
        write_json(&mut out, &value);
        assert_eq!(out, r#"{"a":[null,true],"b\"":"x\ny"}"#);
        assert_eq!(percent_encode("a+b c/é"), "a%2Bb%20c%2F%C3%A9");
    }
}
