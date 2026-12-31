//! Talking to a remote repository: its references, and fetching objects
//! from it into a database.
//!
//! `puregit`'s own `client::fetch` asks for every reference the remote
//! advertises. A dependency needs one commit, so the request is built here
//! from `puregit`'s protocol pieces: one `want`, the commits the database
//! already holds as `have`s, and `deepen 1`. How it travels is `http` or `ssh`.

use super::http::SmartHttp;
use super::ssh::{self, Address, Ssh};
use puregit::Repository;
use puregit::odb::ObjectDatabase;
use puregit::oid::{HashAlgo, ObjectId};
use puregit::protocol::pktline::{self, Packet};
use puregit::protocol::{AdvertisedRef, FetchRequest, RefAdvertisement};
use puregit::transport::{Service, Transport};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// The most `have` lines sent with a request.
const MAX_HAVES: usize = 256;

/// A connection to the repository a dependency names.
pub(super) struct Remote {
    kind: Kind,
    /// The references of the remote, once asked for.
    advert: Option<RefAdvertisement>,
}

enum Kind {
    /// The smart protocol, over HTTP(S) or SSH (or in-process, in the tests).
    Smart(Box<dyn Transport>),
    /// A repository of this machine (`file://`), read directly.
    Local(Box<Repository>),
}

impl Remote {
    /// Connects to `url`. Nothing is sent until the references are asked
    /// for; `prefixes` are those the caller will look at (`HEAD`,
    /// `refs/heads/`), which a remote that can list fewer is asked for.
    pub(super) fn connect(url: &str, prefixes: &[String]) -> Result<Remote, String> {
        let scheme = url.split_once("://").map(|(scheme, _)| scheme);
        match scheme.map(str::to_ascii_lowercase).as_deref() {
            Some("https" | "http") => Ok(Remote::smart(Box::new(SmartHttp::new(url, prefixes)))),
            Some("file") => {
                let path = file_url_path(url)
                    .ok_or_else(|| format!("{url} does not name a local directory"))?;
                Ok(Remote {
                    kind: Kind::Local(Box::new(open_repository(&path)?)),
                    advert: None,
                })
            }
            Some("ssh") => Ok(Remote::smart(Box::new(Ssh::new(Address::parse(url)?)))),
            Some("git") => Err("ship fetches git dependencies over https and ssh: \
                 git:// is not supported"
                .to_string()),
            Some(scheme) => Err(format!("unsupported URL scheme {scheme}://")),
            None if ssh::is_scp_like(url) => {
                Ok(Remote::smart(Box::new(Ssh::new(Address::parse(url)?))))
            }
            None => Err(
                "a git dependency needs a URL (https://..., ssh://... or file://...)".to_string(),
            ),
        }
    }

    /// A remote reached through `transport`.
    pub(super) fn smart(transport: Box<dyn Transport>) -> Remote {
        Remote {
            kind: Kind::Smart(transport),
            advert: None,
        }
    }

    /// The references of the remote (`HEAD` included, when it has one) and
    /// its object format: what `git ls-remote` shows. Asked once.
    pub(super) fn advert(&mut self) -> Result<&RefAdvertisement, String> {
        if self.advert.is_none() {
            let advert = match &mut self.kind {
                Kind::Smart(transport) => {
                    transport.discover(Service::UploadPack).map_err(explain)?
                }
                Kind::Local(repo) => local_advert(repo)?,
            };
            self.advert = Some(advert);
        }
        Ok(self.advert.as_ref().expect("just set"))
    }

    /// What the reference `name` (`HEAD`, `refs/heads/main`) points at.
    pub(super) fn reference(&mut self, name: &str) -> Result<Option<ObjectId>, String> {
        let advert = self.advert()?;
        let found = advert.refs.iter().find(|r| r.name == name);
        Ok(found.map(|r| r.id).filter(|id| !id.is_zero()))
    }

    /// The object format of the remote.
    pub(super) fn algo(&mut self) -> Result<HashAlgo, String> {
        Ok(self.advert()?.object_format)
    }

    /// Fetches the objects `wants` into `db`: with `shallow`, each commit
    /// without its history; otherwise all of it.
    ///
    /// The commits `haves` (complete in `db`, up to its shallow boundary)
    /// are offered so that the remote sends only what is new. Should what
    /// arrives not be complete, the fetch is done again without them.
    pub(super) fn fetch(
        &mut self,
        db: &mut Repository,
        wants: &[ObjectId],
        haves: &[ObjectId],
        shallow: bool,
    ) -> Result<(), String> {
        let advert = self.advert()?.clone();
        match &mut self.kind {
            Kind::Local(remote) => copy_objects(remote, db, wants),
            Kind::Smart(transport) => {
                let transport = transport.as_mut();
                let haves = &haves[..haves.len().min(MAX_HAVES)];
                smart_fetch(transport, &advert, db, wants, haves, shallow)?;
                if !haves.is_empty() && !complete(db, wants) {
                    smart_fetch(transport, &advert, db, wants, &[], shallow)?;
                }
                Ok(())
            }
        }
    }

    /// The branches and tags of the remote: what a full fetch asks for.
    pub(super) fn branches_and_tags(&mut self) -> Result<Vec<ObjectId>, String> {
        let advert = self.advert()?;
        let wanted = |r: &&AdvertisedRef| {
            !r.id.is_zero()
                && (r.name.starts_with("refs/heads/") || r.name.starts_with("refs/tags/"))
        };
        let ids: BTreeSet<ObjectId> = advert.refs.iter().filter(wanted).map(|r| r.id).collect();
        Ok(ids.into_iter().collect())
    }
}

/// The directory a `file://` URL names on this platform.
fn file_url_path(url: &str) -> Option<PathBuf> {
    local_path(url, cfg!(windows)).map(PathBuf::from)
}

/// The path a `file://` URL names, by the rules of Windows or of the other
/// platforms. `%XX` sequences are decoded, as cargo and git do.
///
/// Elsewhere than on Windows the URL is `file:///path` or
/// `file://localhost/path`, and the path is taken as it is.
///
/// On Windows `/` and `\` are the same, and every form that cargo or git
/// take is taken:
///
/// | URL | path |
/// |---|---|
/// | `file:///C:/dir/repo`, `file://C:/dir/repo`, `file://C:\dir\repo` | `C:\dir\repo` |
/// | `file://localhost/C:/dir/repo` | `C:\dir\repo` |
/// | `file://\\?\C:\dir\repo` (a canonicalised path glued on) | `C:\dir\repo` |
/// | `file://server/share/repo`, `file:////server/share/repo` | `\\server\share\repo` |
/// | `file://\\?\UNC\server\share\repo` | `\\server\share\repo` |
/// | `file:///dir/repo` | `\dir\repo` (on the current drive) |
pub(super) fn local_path(url: &str, windows: bool) -> Option<String> {
    let rest = percent_decode(&url[url.find("://")? + 3..])?;
    if rest.contains('\0') {
        return None;
    }
    if !windows {
        // `file:///path`, or `file://localhost/path`.
        let path = rest.strip_prefix("localhost").unwrap_or(&rest);
        return path.starts_with('/').then(|| path.to_string());
    }

    let rest = rest.replace('\\', "/");
    let starts_with_host = |text: &str, host: &str| {
        text.len() > host.len()
            && text.is_char_boundary(host.len())
            && text[..host.len()].eq_ignore_ascii_case(host)
            && text[host.len()..].starts_with('/')
    };
    let mut body = rest.trim_start_matches('/');
    let mut slashes = rest.len() - body.len();
    if slashes == 0 && starts_with_host(body, "localhost") {
        body = body["localhost".len()..].trim_start_matches('/');
        slashes = 1;
    }
    // The verbatim prefix of a canonicalised path: `\\?\C:\...` or
    // `\\?\UNC\server\share\...`.
    let mut unc = slashes != 1;
    if let Some(verbatim) = body.strip_prefix("?/") {
        body = verbatim;
        unc = false;
        if starts_with_host(body, "UNC") {
            body = &body["UNC/".len()..];
            unc = true;
        }
    }
    if body.is_empty() {
        return None;
    }
    let drive = matches!(body.as_bytes(), [letter, b':'] | [letter, b':', b'/', ..] if letter.is_ascii_alphabetic());
    let path = if drive {
        match body.len() {
            // `C:` alone would be the current directory of the drive.
            2 => format!("{body}/"),
            _ => body.to_string(),
        }
    } else if unc {
        format!("//{body}")
    } else {
        format!("/{body}")
    };
    Some(path.replace('/', "\\"))
}

/// Decodes the `%XX` sequences of a URL; a `%` that does not start one stays.
/// `None` when the result is not UTF-8.
pub(super) fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let digit = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = match bytes[i..] {
            [b'%', high, low, ..] => digit(high).zip(digit(low)),
            _ => None,
        };
        match escaped {
            Some((high, low)) => {
                out.push(high << 4 | low);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// Opens the repository at `path`: a work tree with a `.git` directory, or a
/// bare repository. `puregit` would otherwise look for one in the parent
/// directories.
pub(super) fn open_repository(path: &Path) -> Result<Repository, String> {
    let bare = path.join("HEAD").is_file() && path.join("objects").is_dir();
    // (`.git` is a file in a linked worktree and in a submodule.)
    if !bare && !path.join(".git").exists() {
        return Err(format!("{} is not a git repository", path.display()));
    }
    Repository::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))
}

/// The references of a local repository, as a remote would advertise them.
fn local_advert(repo: &Repository) -> Result<RefAdvertisement, String> {
    let named = repo.refs().list().map_err(|e| e.to_string())?;
    let mut refs = Vec::new();
    if let Ok(id) = repo.head_id() {
        refs.push(AdvertisedRef {
            name: "HEAD".to_string(),
            id,
        });
    }
    refs.extend(
        named
            .into_iter()
            .map(|(name, id)| AdvertisedRef { name, id }),
    );
    Ok(RefAdvertisement {
        refs,
        capabilities: Default::default(),
        object_format: repo.algo(),
    })
}

/// Copies `wants` and everything they reach from one repository of this
/// machine to another.
fn copy_objects(from: &Repository, db: &Repository, wants: &[ObjectId]) -> Result<(), String> {
    let ids = puregit::walk::reachable_objects(from.objects(), wants).map_err(|e| e.to_string())?;
    for id in ids {
        if db.objects().contains(&id) {
            continue;
        }
        let (kind, payload) = from.objects().read(&id).map_err(|e| e.to_string())?;
        db.objects()
            .write(kind, &payload)
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Whether each of `wants` is in `db` with, for a commit, its whole tree.
fn complete(db: &Repository, wants: &[ObjectId]) -> bool {
    wants.iter().all(|id| match super::peel(db, id) {
        Ok((_, tree)) => {
            puregit::walk::missing_tree_objects(db.objects(), &tree).is_ok_and(|m| m.is_empty())
        }
        Err(_) => false,
    })
}

/// One upload-pack request and what comes back, stored in `db`.
fn smart_fetch(
    transport: &mut dyn Transport,
    advert: &RefAdvertisement,
    db: &mut Repository,
    wants: &[ObjectId],
    haves: &[ObjectId],
    shallow: bool,
) -> Result<(), String> {
    let fail = |e: puregit::Error| explain(e);
    // A remote that cannot cut history sends all of it.
    let shallow = shallow && advert.capabilities.has("shallow");
    let boundary = db.shallow().map_err(fail)?;
    let mut flags = vec!["ofs-delta", "side-band-64k", "no-progress"];
    if !haves.is_empty() {
        flags.push("thin-pack");
    }
    let mut request = FetchRequest {
        wants: wants.to_vec(),
        haves: haves.to_vec(),
        deepen: shallow.then_some(1),
        // What `db` lacks behind its commits: without it the remote would
        // take the history of each `have` as present.
        shallows: boundary.clone(),
        capabilities: advert.capabilities.negotiate_flags(&flags),
        ..Default::default()
    };
    request
        .capabilities
        .add_value("object-format", db.algo().name());
    let body = request.encode().map_err(fail)?;
    let response = transport
        .exchange(Service::UploadPack, &body)
        .map_err(fail)?;
    let reply = parse_response(db.algo(), &response)?;

    if !reply.shallow.is_empty() || !reply.unshallow.is_empty() {
        let mut boundary: BTreeSet<ObjectId> = boundary.into_iter().collect();
        boundary.extend(reply.shallow);
        for id in &reply.unshallow {
            boundary.remove(id);
        }
        let boundary: Vec<ObjectId> = boundary.into_iter().collect();
        db.write_shallow(&boundary).map_err(fail)?;
    }
    db.ingest_pack(&reply.pack).map_err(fail)?;
    db.reload_odb().map_err(fail)
}

/// What an upload-pack response holds.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Reply {
    /// The packfile.
    pub(super) pack: Vec<u8>,
    /// Commits whose parents were left out.
    pub(super) shallow: Vec<ObjectId>,
    /// Commits that are no longer cut.
    pub(super) unshallow: Vec<ObjectId>,
}

/// Reads an upload-pack response: `shallow`/`unshallow` lines, `NAK`/`ACK`
/// lines, then the packfile, either raw or in side-band packets.
pub(super) fn parse_response(algo: HashAlgo, response: &[u8]) -> Result<Reply, String> {
    let bad = |what: &str| format!("unexpected answer from the remote: {what}");
    let mut reply = Reply::default();
    let mut rest = response;
    // The number of packets is bounded by the size of the response.
    loop {
        if reply.pack.is_empty() && rest.starts_with(b"PACK") {
            reply.pack = rest.to_vec();
            break;
        }
        let (packet, used) = match pktline::decode(rest) {
            Ok(Some(decoded)) => decoded,
            Ok(None) if rest.is_empty() => break,
            Ok(None) => return Err(bad("it is cut short")),
            Err(e) => return Err(bad(&e.to_string())),
        };
        rest = &rest[used..];
        let data = match packet {
            Packet::Data(data) => data,
            // Before the pack, a flush only ends a section.
            Packet::Flush if !reply.pack.is_empty() => break,
            _ => continue,
        };
        let oid = |hex: &[u8]| {
            let hex = std::str::from_utf8(hex).map_err(|_| bad("a malformed object id"))?;
            ObjectId::from_hex(algo, hex.trim()).map_err(|e| bad(&e.to_string()))
        };
        if let Some(hex) = data.strip_prefix(b"shallow ") {
            reply.shallow.push(oid(hex)?);
        } else if let Some(hex) = data.strip_prefix(b"unshallow ") {
            reply.unshallow.push(oid(hex)?);
        } else if let Some(message) = data.strip_prefix(b"ERR ") {
            let message = String::from_utf8_lossy(message);
            return Err(format!("the remote refused: {}", message.trim()));
        } else {
            match data.split_first() {
                Some((1, pack)) => reply.pack.extend_from_slice(pack),
                Some((3, message)) => {
                    let message = String::from_utf8_lossy(message);
                    return Err(format!("the remote failed: {}", message.trim()));
                }
                // Progress, `NAK`, `ACK ...`.
                _ => {}
            }
        }
    }
    if !reply.pack.starts_with(b"PACK") {
        return Err(bad("no packfile"));
    }
    Ok(reply)
}

/// A transport error, with what to do about the common ones.
fn explain(error: puregit::Error) -> String {
    let text = error.to_string();
    if text.contains("HTTP 401") || text.contains("HTTP 403") {
        format!(
            "{text}: the repository needs authentication, and neither its URL nor a credential \
             helper of the git configuration gave what it accepts (or there is no such repository)"
        )
    } else if text.contains("HTTP 404") {
        format!("{text}: no such repository (or it is private)")
    } else {
        text
    }
}
