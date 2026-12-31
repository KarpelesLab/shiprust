//! A user name and password for a repository over HTTP(S), from where git
//! and cargo take them: the URL itself, or the credential helpers of the
//! user's git configuration.
//!
//! They are looked for only once a server has answered 401. `ship` never
//! asks at the terminal, keeps nothing, and prints none of it.
//!
//! # Helpers
//!
//! `credential.helper` in the user's and the system's configuration names
//! programs, by the rules of gitcredentials(7); each is run in turn until
//! there is a name and a password:
//!
//! - `name --options` is `git credential-name --options get` (so these need
//!   the `git` program);
//! - an absolute path is that program;
//! - what follows a `!` is a shell command, given `get`.
//!
//! The last two are run by `sh`, which on Windows has to be on the `PATH`
//! (Git for Windows has one). An empty value drops the helpers before it.
//! `credential.<url>.helper`, `.username` and `.useHttpPath` are for the
//! repositories under that URL, and come after what is said for all.
//!
//! A helper is told the protocol, the host, the user name if one is known,
//! and with `useHttpPath` the path; its answer is only used for that host.
//!
//! # What differs from git
//!
//! The settings for a URL are found when it is written as the start of the
//! repository's (`https://host`, `https://user@host`, `https://host/owner`),
//! not with `*` in the host. Of the settings for several such URLs the
//! longest comes last, wherever they stand in the file. As in cargo, helpers
//! are not told whether what they gave worked (`store`, `erase`), so
//! `git-credential-cache` learns nothing from `ship`.

use puregit::config::Config;
use std::borrow::Cow;
use std::io::{Read, Write};
use std::process::{Command, Stdio};

/// The most a helper may answer.
const MAX_ANSWER: u64 = 64 << 10;

/// What to authenticate with. (Not `Debug`: it is not to be printed.)
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Login {
    pub(super) user: String,
    pub(super) password: String,
}

/// A repository, as far as credentials go.
pub(super) struct Place<'a> {
    /// `https` or `http`.
    protocol: &'a str,
    /// The host, with the port if the URL has one.
    host: String,
    /// The path, without the `/` before it.
    path: &'a str,
}

impl Place<'_> {
    /// The place of a URL without a user name (see [`split_user`]).
    pub(super) fn of(url: &str) -> Option<Place<'_>> {
        let (protocol, rest) = url.split_once("://")?;
        let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
        Some(Place {
            protocol,
            host: host.to_ascii_lowercase(),
            path,
        })
    }

    /// Whether credentials for one are good for the other.
    pub(super) fn same_server(&self, other: &Place<'_>) -> bool {
        self.protocol == other.protocol && self.host == other.host
    }

    /// The URLs settings for this place may be written under, the most
    /// general first.
    fn sections(&self, user: Option<&str>) -> Vec<String> {
        let mut found = Vec::new();
        let hosts = [
            Some(self.host.clone()),
            user.map(|user| format!("{user}@{}", self.host)),
        ];
        let hosts: Vec<String> = hosts.into_iter().flatten().collect();
        let path = self.path.trim_end_matches('/');
        let ends = path.match_indices('/').map(|(at, _)| at);
        let paths = ends.chain((!path.is_empty()).then_some(path.len()));
        for end in std::iter::once(0).chain(paths) {
            for host in &hosts {
                let slash = if end == 0 { "" } else { "/" };
                let url = format!("{}://{host}{slash}{}", self.protocol, &path[..end]);
                found.push(format!("{url}/"));
                found.push(url);
            }
        }
        found
    }

    /// The values of `credential.<name>`, then of `credential.<url>.<name>`.
    fn settings(&self, config: &Config, user: Option<&str>, name: &str) -> Vec<String> {
        let own = |section: Option<&str>| {
            let values = config.get_all("credential", section, name);
            values.into_iter().map(str::to_string).collect::<Vec<_>>()
        };
        let mut values = own(None);
        for section in self.sections(user) {
            values.extend(own(Some(&section)));
        }
        values
    }
}

/// Takes the user name and the password out of a URL:
/// `https://user:password@host/path`, both with `%XX` decoded. `None` when
/// they cannot be used (they hold a line break, say).
pub(super) fn split_user(url: &str) -> Option<(String, Option<String>, Option<String>)> {
    let (scheme, rest) = url.split_once("://")?;
    let end = rest.find('/').unwrap_or(rest.len());
    let Some(at) = rest[..end].rfind('@') else {
        return Some((url.to_string(), None, None));
    };
    let (user, password) = match rest[..at].split_once(':') {
        Some((user, password)) => (user, Some(password)),
        None => (&rest[..at], None),
    };
    let decode = |text: &str| {
        let text = super::remote::percent_decode(text)?;
        (!text.contains(|c: char| c.is_control())).then_some(text)
    };
    let user = decode(user)?;
    let password = match password {
        Some(password) => Some(decode(password)?),
        None => None,
    };
    let user = (!user.is_empty()).then_some(user);
    Some((format!("{scheme}://{}", &rest[at + 1..]), user, password))
}

/// `url` as it can be shown: with `***` for a password.
pub(super) fn without_password(url: &str) -> Cow<'_, str> {
    let Some(start) = url.find("://").map(|at| at + 3) else {
        return Cow::Borrowed(url);
    };
    let end = url[start..].find('/').map_or(url.len(), |at| start + at);
    let Some(at) = url[start..end].rfind('@').map(|at| start + at) else {
        return Cow::Borrowed(url);
    };
    match url[start..at].find(':') {
        Some(colon) => Cow::Owned(format!("{}:***{}", &url[..start + colon], &url[at..])),
        None => Cow::Borrowed(url),
    }
}

/// The credentials the user's configuration leads to, for the repository
/// at `url` and the user `user` if the URL named one.
pub(super) fn find(url: &str, user: Option<&str>) -> Option<Login> {
    // The unit tests share a process whose environment cannot be changed,
    // and are not to use the configuration of whoever runs them.
    if cfg!(test) {
        return None;
    }
    from_config(&Config::of_user().ok()?, url, user)
}

/// [`find`], with the configuration given.
pub(super) fn from_config(config: &Config, url: &str, user: Option<&str>) -> Option<Login> {
    // The question to a helper is made of lines: a URL with a line break in
    // it (from a manifest, say) could ask for the password of another host.
    if url.contains(|c: char| c.is_control()) {
        return None;
    }
    let place = Place::of(url)?;
    let last = |name: &str| place.settings(config, user, name).pop();
    let mut user = user.map(str::to_string).or_else(|| last("username"));
    let whole = last("useHttpPath").is_some_and(|value| is_true(&value));

    let mut helpers = Vec::new();
    for helper in place.settings(config, user.as_deref(), "helper") {
        match helper.trim() {
            "" => helpers.clear(),
            helper => helpers.push(helper.to_string()),
        }
    }
    for helper in helpers {
        let mut question = format!("protocol={}\nhost={}\n", place.protocol, place.host);
        if whole && !place.path.is_empty() {
            question.push_str(&format!("path={}\n", place.path));
        }
        if let Some(user) = &user {
            question.push_str(&format!("username={user}\n"));
        }
        question.push('\n');
        // One that cannot be run, or that fails, has nothing to say.
        let Some(answer) = ask(&helper, &question) else {
            continue;
        };
        let value = |name: &str| {
            let lines = answer.lines().take_while(|line| !line.is_empty());
            let mut pairs = lines.filter_map(|line| line.split_once('='));
            pairs.find(|(key, _)| *key == name).map(|(_, v)| v)
        };
        if let Some(name) = value("username") {
            user = Some(name.to_string());
        }
        if let (Some(user), Some(password)) = (&user, value("password")) {
            return Some(Login {
                user: user.clone(),
                password: password.to_string(),
            });
        }
        if value("quit").is_some_and(is_true) {
            return None;
        }
    }
    None
}

/// Git's idea of a true value (a key without one is `true`).
fn is_true(value: &str) -> bool {
    ["true", "yes", "on", "1"]
        .iter()
        .any(|yes| value.eq_ignore_ascii_case(yes))
}

/// The program a helper is, without its last argument.
fn command(helper: &str) -> Command {
    let shell = |line: String| {
        let mut command = Command::new("sh");
        command.arg("-c").arg(line);
        command
    };
    if let Some(line) = helper.strip_prefix('!') {
        return shell(format!("{line} get"));
    }
    if std::path::Path::new(helper).is_absolute() || helper.starts_with('/') {
        return shell(format!("{helper} get"));
    }
    if cfg!(windows) {
        let mut words = helper.split_whitespace();
        let mut command = Command::new("git");
        command.arg(format!("credential-{}", words.next().unwrap_or_default()));
        command.args(words).arg("get");
        return command;
    }
    shell(format!("git credential-{helper} get"))
}

/// Runs a helper. It may talk to the user, so it is waited for.
fn ask(helper: &str, question: &str) -> Option<String> {
    let mut child = command(helper)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    // One that does not read its question may still have an answer.
    let _ = child.stdin.take()?.write_all(question.as_bytes());
    let mut answer = String::new();
    let read = child
        .stdout
        .take()?
        .take(MAX_ANSWER)
        .read_to_string(&mut answer);
    let status = child.wait().ok()?;
    (read.is_ok() && status.success()).then_some(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_user_of_a_url() {
        let split = |url: &str| {
            split_user(url).map(|(url, user, password)| {
                let or = |v: Option<String>| v.unwrap_or("-".into());
                format!("{url} {} {}", or(user), or(password))
            })
        };
        for (url, parts) in [
            ("https://host/a@b", "https://host/a@b - -"),
            ("https://me@host:8443/a", "https://host:8443/a me -"),
            ("https://me:pa%40ss%3A@host", "https://host me pa@ss:"),
            ("https://:token@host/", "https://host/ - token"),
        ] {
            assert_eq!(split(url).as_deref(), Some(parts), "{url}");
        }
        for (url, shown) in [
            ("https://me:p:a@host/a:b@c", "https://me:***@host/a:b@c"),
            ("https://me@host/a:b@c", "https://me@host/a:b@c"),
            ("https://host:81/a@b", "https://host:81/a@b"),
            ("me:x@host", "me:x@host"),
        ] {
            assert_eq!(without_password(url), shown);
        }
        // Not another line of the question to a helper.
        assert_eq!(split("https://a%0ahost=other@host/"), None);
        assert_eq!(split("https://a:b%0d@host/"), None);
    }

    #[test]
    fn settings_for_a_url_come_after_the_general_ones() {
        let config = Config::parse(
            "[credential \"https://host/owner\"]\nhelper = d\n\
             [credential]\nhelper = a\n\
             [credential \"https://me@host\"]\nhelper = c\n\
             [credential \"https://host\"]\nhelper =\nhelper = b\n\
             [credential \"http://host\"]\nhelper = no\n\
             [credential \"https://host/own\"]\nhelper = no\n\
             [credential \"https://host:81\"]\nhelper = no\n",
        )
        .unwrap();
        let place = Place::of("https://HOST/owner/repo.git").unwrap();
        let helpers = |user| place.settings(&config, user, "helper").join(",");
        assert_eq!(helpers(Some("me")), "a,,b,c,d");
        assert_eq!(helpers(None), "a,,b,d");
    }

    #[cfg(unix)]
    #[test]
    fn helpers_are_asked_in_turn() {
        // Each says what it was asked in the password it gives.
        let answer = "tr '\\\\n' ' '; echo; }; f";
        let config = |text: &str| Config::parse(text).unwrap();
        let ask = |text: &str, url: &str, user: Option<&str>| {
            from_config(&config(text), url, user).map(|login| (login.user, login.password))
        };
        let helper = format!("helper = \"!f() {{ echo username=u; printf password=; {answer}\"\n");
        let text = format!("[credential]\n{helper}");
        assert_eq!(
            ask(&text, "https://Host:81/a/b.git", None),
            Some(("u".into(), "protocol=https host=host:81  ".into()))
        );
        let text = format!("[credential]\nuseHttpPath\nusername = w\n{helper}");
        let question = "protocol=http host=host path=a/b.git username=w  ";
        assert_eq!(
            ask(&text, "http://host/a/b.git", None),
            Some(("u".into(), question.into()))
        );
        // One that fails, one that only knows the name, one that knows the
        // password.
        let text = "[credential]\nhelper = \"!false\"\nhelper = /no/such/helper\n\
                    helper = \"!echo username=me;:\"\n\
                    helper = \"!f() { grep -q username=me && echo password=x=y; }; f\"\n";
        assert_eq!(
            ask(text, "https://host/", None),
            Some(("me".into(), "x=y".into()))
        );
        // A line break in the URL is not one more line of the question.
        for url in [
            "https://evil/x\nhost=host",
            "https://evil\nhost=host/x",
            "https://evil/x\rhost=host",
        ] {
            assert_eq!(ask(text, url, None), None);
        }
        // One that says to stop, and none at all.
        let text = "[credential]\nhelper = \"!echo quit=1;:\"\n\
                    helper = \"!printf 'username=a\\\\npassword=b\\\\n';:\"\n";
        assert_eq!(ask(text, "https://host/", None), None);
        assert_eq!(ask("", "https://host/", Some("me")), None);
    }
}
