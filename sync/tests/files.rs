// SPDX-License-Identifier: GPL-3.0-or-later
//! Syncing folders with files, against a small WebDAV server made up here.
//! Its folders have tags that change with everything below them, as
//! Nextcloud's do.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use hewn_sync::*;

#[derive(Clone, PartialEq, Debug)]
enum Thing {
    /// Its version and contents.
    File(u64, Vec<u8>),
    Folder(u64),
}

type Change = fn(&mut Data);
type Hook = Box<dyn FnOnce(&mut Data) + Send>;

#[derive(Default)]
struct Data {
    /// By path; the top is "".
    things: BTreeMap<String, Thing>,
    /// Numbers that stay when something is moved.
    ids: BTreeMap<String, u64>,
    count: u64,
    /// Method and path of each request.
    log: Vec<String>,
    /// Runs before the first request that starts with this.
    hook: Option<(String, Hook)>,
    /// Answers this status to requests that start with this.
    refuses: Option<(String, u16)>,
    /// Goes away after so many more requests.
    requests_left: Option<u32>,
    /// Saves a file but loses the answer, once.
    loses_answer: bool,
    /// A plain server: no numbers, and a folder's tag tells only of what is
    /// directly in it.
    plain: bool,
    /// Has the addresses of a Nextcloud, and takes files in pieces.
    pieces: bool,
    sessions: BTreeMap<String, BTreeMap<String, Vec<u8>>>,
    /// Has the addresses, but takes no pieces.
    no_uploads: bool,
    /// Breaks off after so many bytes of a file, so many times.
    cuts: Option<(usize, u32)>,
    /// Knows nothing of parts of a file.
    no_ranges: bool,
    /// Asked for a part, gives the whole and calls it one.
    wrong_range: bool,
    /// Refuses files larger than this: there is no more room.
    quota: Option<usize>,
    /// Gives no tag for what is sent.
    no_tag: bool,
    /// Lets nothing be changed.
    read_only: bool,
    /// Lists something whose name nobody can use.
    odd: bool,
    /// Cannot look at this one just now: only a status in lists.
    broken: Option<String>,
    /// As Nextcloud, writes letters with accents as one sign.
    composes: bool,
    /// gives no tags for files at all.
    tagless: bool,
    /// says yes to a PUT that starts so, with a tag, and keeps nothing.
    forgets: Option<&'static str>,
    /// What no name may have in it (400).
    bad_name: Option<&'static str>,
}

type Shared = Arc<Mutex<Data>>;

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

impl Data {
    fn touch(&mut self, path: &str) {
        let mut at = path;
        while !at.is_empty() {
            at = split(at).0;
            self.count += 1;
            self.things.insert(at.to_owned(), Thing::Folder(self.count));
            if self.plain {
                break;
            }
        }
    }

    fn number(&mut self, path: &str) {
        self.count += 1;
        self.ids.entry(path.to_owned()).or_insert(self.count);
    }

    fn shift(&mut self, from: &str, to: &str) {
        fn renamed<T>(all: &mut BTreeMap<String, T>, from: &str, to: &str) {
            let inner = format!("{from}/");
            let paths: Vec<String> = all.keys().filter(|p| *p == from || p.starts_with(&inner)).cloned().collect();
            for path in paths {
                let thing = all.remove(&path).unwrap();
                all.insert(path.replacen(from, to, 1), thing);
            }
        }
        renamed(&mut self.things, from, to);
        renamed(&mut self.ids, from, to);
        self.touch(from);
        self.touch(to);
    }

    fn put(&mut self, path: &str, contents: &[u8]) {
        self.number(path);
        self.count += 1;
        self.things.insert(path.into(), Thing::File(self.count, contents.into()));
        self.touch(path);
    }

    fn folder(&mut self, path: &str) {
        self.number(path);
        self.count += 1;
        self.things.insert(path.into(), Thing::Folder(self.count));
        self.touch(path);
    }

    fn remove(&mut self, path: &str) {
        let inner = format!("{path}/");
        self.things.retain(|p, _| p != path && !p.starts_with(&inner));
        self.ids.retain(|p, _| p != path && !p.starts_with(&inner));
        self.touch(path);
    }

    /// Everything but the versions.
    fn all(&self) -> BTreeMap<String, Option<Vec<u8>>> {
        self.things.iter().filter(|(path, _)| !path.is_empty()).map(|(path, thing)| (path.clone(), if let Thing::File(_, contents) = thing { Some(contents.clone()) } else { None })).collect()
    }
}

fn encode(path: &str) -> String {
    path.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_./".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn decode(text: &str) -> String {
    let (mut out, mut bytes) = (Vec::new(), text.bytes());
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let hex = [bytes.next().unwrap(), bytes.next().unwrap()];
            out.push(u8::from_str_radix(std::str::from_utf8(&hex).unwrap(), 16).unwrap());
        } else {
            out.push(b);
        }
    }
    String::from_utf8(out).unwrap()
}

fn serve(data: &Shared) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}/files/", listener.local_addr().unwrap());
    let data = data.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            one(stream, &mut data.lock().unwrap());
        }
    });
    address
}

fn one(stream: TcpStream, data: &mut Data) {
    if let Some(left) = &mut data.requests_left {
        if *left == 0 {
            return;
        }
        *left -= 1;
    }
    let mut reader = BufReader::new(stream);
    let (mut head, mut line) = (Vec::new(), String::new());
    while reader.read_line(&mut line).unwrap_or(0) > 2 {
        head.push(line.trim().to_owned());
        line.clear();
    }
    let Some(first) = head.first() else { return };
    let header = |name: &str| head.iter().find_map(|h| h.split_once(": ").filter(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.to_owned()));
    if header("expect").is_some() {
        let _ = reader.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
    }
    let mut body = vec![0; header("content-length").map_or(0, |l| l.parse().unwrap())];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let mut words = first.split(' ');
    let (method, path) = (words.next().unwrap(), words.next().unwrap());
    if let Some(path) = path.strip_prefix("/dav/uploads/anna/") {
        let (status, headers, answer) = piece(data, method, path.trim_end_matches('/'), &header, body);
        let _ = write!(reader.get_mut(), "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{answer}", answer.len());
        return;
    }
    let top = if data.pieces { "/dav/files/anna/" } else { "/files/" };
    let path = decode(path.strip_prefix(top).unwrap()).trim_end_matches('/').to_owned();
    let path = if data.composes { path.replace("e\u{301}", "\u{e9}") } else { path };
    let request = format!("{method} {path}");
    data.log.push(request.clone());
    if let Some((_, hook)) = data.hook.take_if(|(at, _)| request.starts_with(at.as_str())) {
        hook(data);
    }
    let tag = data.things.get(&path).and_then(|t| if let Thing::File(n, _) = t { Some(format!("\"{n}\"")) } else { None });
    let folder_there = matches!(data.things.get(split(&path).0), Some(Thing::Folder(_)));
    let nothing = |status: u16| (status, String::new(), Vec::new());
    let (status, headers, answer) = match method {
        _ if data.refuses.as_ref().is_some_and(|(at, _)| request.starts_with(at.as_str())) => nothing(data.refuses.as_ref().unwrap().1),
        "PUT" | "MOVE" | "DELETE" | "MKCOL" if data.read_only && folder_there => nothing(403),
        "PROPFIND" => match data.things.get(&path) {
            Some(Thing::Folder(_)) => {
                let entry = |p: &str, thing: &Thing| match thing {
                    _ if data.broken.as_deref() == Some(p) => format!("<d:response><d:href>/files/{}</d:href><d:status>HTTP/1.1 500 X</d:status></d:response>", encode(p)),
                    Thing::File(n, contents) => format!("<d:response><d:href>/files/{}</d:href><d:propstat><d:prop><d:resourcetype/><d:getetag>\"{n}\"</d:getetag><d:getcontentlength>{}</d:getcontentlength><d:getlastmodified>Tue, 14 Nov 2023 22:13:20 GMT</d:getlastmodified></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>", encode(p), contents.len()),
                    Thing::Folder(n) => format!("<d:response><d:href>/files/{}/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype><d:getetag>\"{n}\"</d:getetag></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>", encode(p)),
                };
                let number = |p: &str| if data.plain { String::new() } else { format!("<o:fileid xmlns:o=\"http://owncloud.org/ns\">{}</o:fileid>", data.ids[p]) };
                let inside: String = data.things.iter().filter(|(p, _)| **p == path || !p.is_empty() && split(p).0 == path).map(|(p, t)| entry(p, t).replace("</d:prop>", &format!("{}</d:prop>", number(p)))).collect();
                let inside = if data.odd { inside + &format!("<d:response><d:href>/files/{}/a%FF</d:href><d:propstat><d:prop><d:resourcetype/></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>", encode(&path)) } else { inside };
                let inside = if data.tagless { let mut out = String::new(); for (i, part) in inside.split("<d:getetag>").enumerate() { out += if i == 0 { part } else { part.split_once("</d:getetag>").unwrap().1 } } out } else { inside };
                (207, String::new(), format!(r#"<d:multistatus xmlns:d="DAV:">{}</d:multistatus>"#, inside.replace("/files//", "/files/").replace("/files/", top)).into_bytes())
            }
            _ => nothing(404),
        },
        _ if header("if-match").is_some_and(|m| Some(m) != tag) || header("if-none-match").is_some() && data.things.contains_key(&path) => nothing(412),
        "GET" => match data.things.get(&path) {
            Some(Thing::File(n, contents)) => {
                let from = header("range").filter(|_| !data.no_ranges).map_or(0, |r| r.trim_start_matches("bytes=").trim_end_matches('-').parse().unwrap());
                let wrong = data.wrong_range && from > 0;
                let from = if wrong { 0 } else { from };
                let (status, range) = if from > 0 || wrong { (206, format!("Content-Range: bytes {from}-{}/{}\r\n", contents.len() - 1, contents.len())) } else { (200, String::new()) };
                let rest = contents[from..].to_vec();
                if from > 0 {
                    data.log.push(format!("from {from}"));
                }
                if let Some((after, times)) = data.cuts.take_if(|(after, _)| rest.len() > *after) {
                    data.cuts = (times > 1).then_some((after, times - 1));
                    let _ = write!(reader.get_mut(), "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nETag: \"{n}\"\r\n{range}\r\n", rest.len());
                    let _ = reader.get_mut().write_all(&rest[..after]);
                    return;
                }
                (status, format!("ETag: \"{n}\"\r\n{range}"), rest)
            }
            _ => nothing(404),
        },
        "PUT" if data.bad_name.is_some_and(|b| path.contains(b)) => nothing(400),
        "MOVE" if data.bad_name.is_some_and(|b| decode(&header("destination").unwrap()).contains(b)) => nothing(400),
        "PUT" if !folder_there => nothing(409),
        "PUT" if data.quota.is_some_and(|q| body.len() > q) => nothing(507),
        "PUT" if data.forgets.is_some_and(|f| path.starts_with(f)) => (201, "ETag: \"lost\"\r\n".to_owned(), Vec::new()),
        "PUT" => {
            data.put(&path, &body);
            if std::mem::take(&mut data.loses_answer) {
                return;
            }
            let Thing::File(n, _) = data.things[&path] else { panic!() };
            (201, if data.no_tag { String::new() } else { format!("ETag: \"{n}\"\r\n") }, Vec::new())
        }
        "MKCOL" if data.things.contains_key(&path) => nothing(405),
        "MKCOL" if !folder_there => nothing(409),
        "MKCOL" => {
            data.folder(&path);
            nothing(201)
        }
        "MOVE" => {
            let to = header("destination").unwrap();
            let to = decode(to.split_once(top).unwrap().1).trim_end_matches('/').to_owned();
            let to = if data.composes { to.replace("e\u{301}", "\u{e9}") } else { to };
            if !data.things.contains_key(&path) {
                nothing(404)
            } else if data.things.contains_key(&to) {
                nothing(412)
            } else if !matches!(data.things.get(split(&to).0), Some(Thing::Folder(_))) {
                nothing(409)
            } else {
                data.shift(&path, &to);
                nothing(201)
            }
        }
        "DELETE" if !data.things.contains_key(&path) => nothing(404),
        "DELETE" => {
            data.remove(&path);
            nothing(204)
        }
        _ => nothing(405),
    };
    let headers = if data.tagless && headers.starts_with("ETag") { String::new() } else { headers };
    let _ = write!(reader.get_mut(), "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n", answer.len());
    let _ = reader.get_mut().write_all(&answer);
}

/// Nextcloud's folders for pieces.
fn piece(data: &mut Data, method: &str, path: &str, header: &dyn Fn(&str) -> Option<String>, body: Vec<u8>) -> (u16, String, String) {
    let (session, name) = path.split_once('/').unwrap_or((path, ""));
    data.log.push(format!("{method} piece {name}"));
    let nothing = |status: u16| (status, String::new(), String::new());
    if !data.pieces || data.no_uploads {
        return nothing(404);
    }
    assert!(method == "PROPFIND" || method == "DELETE" || header("destination").is_some());
    if let Some((_, hook)) = data.hook.take_if(|(at, _)| data.log.last().unwrap().starts_with(at.as_str())) {
        hook(data);
    }
    match (method, data.sessions.get_mut(session)) {
        ("MKCOL", None) => {
            data.sessions.insert(session.into(), BTreeMap::new());
            nothing(201)
        }
        ("DELETE", Some(_)) => {
            data.sessions.remove(session);
            nothing(204)
        }
        (_, None) => nothing(404),
        ("PROPFIND", Some(pieces)) => {
            let entry = |name: &str, inner: &str| format!("<d:response><d:href>/dav/uploads/anna/{session}/{name}</d:href><d:propstat><d:prop>{inner}</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>");
            let all: String = pieces.iter().map(|(name, p)| entry(name, &format!("<d:resourcetype/><d:getcontentlength>{}</d:getcontentlength>", p.len()))).collect();
            (207, String::new(), format!(r#"<d:multistatus xmlns:d="DAV:">{}{all}</d:multistatus>"#, entry("", "<d:resourcetype><d:collection/></d:resourcetype>")))
        }
        ("PUT", Some(pieces)) if data.quota.is_some_and(|q| pieces.values().map(Vec::len).sum::<usize>() + body.len() > q) => nothing(507),
        ("PUT", Some(pieces)) => {
            pieces.insert(name.into(), body);
            nothing(201)
        }
        ("MOVE", Some(pieces)) => {
            let contents = pieces.values().flatten().copied().collect::<Vec<u8>>();
            let to = header("destination").unwrap();
            let to_path = decode(to.split_once("/dav/files/anna/").unwrap().1);
            let to_path = if data.composes { to_path.replace("e\u{301}", "\u{e9}") } else { to_path };
            let tag = data.things.get(&to_path).and_then(|t| if let Thing::File(n, _) = t { Some(format!("\"{n}\"")) } else { None });
            let fits = match header("if") {
                Some(only) => tag.is_some_and(|tag| only == format!("<{to}> ([{tag}])")),
                None => header("overwrite").as_deref() == Some("F") && !data.things.contains_key(&to_path),
            };
            if header("oc-total-length").unwrap() != contents.len().to_string() {
                nothing(400)
            } else if !fits {
                nothing(412)
            } else if !matches!(data.things.get(split(&to_path).0), Some(Thing::Folder(_))) {
                nothing(409)
            } else {
                data.sessions.remove(session);
                data.put(&to_path, &contents);
                let Thing::File(n, _) = data.things[&to_path] else { panic!() };
                (201, format!("ETag: \"{n}\"\r\n"), String::new())
            }
        }
        _ => nothing(405),
    }
}

struct Computer {
    base: PathBuf,
    client: Client,
    remote: String,
}

const HERE: Side = Side::ThisComputer;

impl Computer {
    fn new(address: &str) -> Self {
        static NUMBER: AtomicU32 = AtomicU32::new(0);
        let base = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("files-{}-{}", std::process::id(), NUMBER.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        Self::at(base, address)
    }

    fn at(base: PathBuf, address: &str) -> Self {
        let options = Options { allow_plain_http_to_this_computer: true, ..Options::default() };
        Self { base, client: Client::new(address, "anna", &Secret::new("only-for-the-testbed"), options).unwrap(), remote: address.into() }
    }

    fn folder(&self) -> PathBuf {
        self.base.join("folder")
    }

    fn state(&self) -> PathBuf {
        self.base.join("state/files")
    }

    fn file(&self, path: &str) -> PathBuf {
        self.folder().join(path)
    }

    fn write(&self, path: &str, contents: &str) {
        fs::create_dir_all(self.file(path).parent().unwrap()).unwrap();
        fs::write(self.file(path), contents).unwrap();
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.file(path)).unwrap()
    }

    fn sync_with(&self, answer: Answer) -> Result<Report> {
        sync_files(&self.client, &self.remote, &self.folder(), &self.state(), answer)
    }

    fn sync(&self) -> Report {
        self.sync_with(Answer::None).unwrap()
    }

    /// Says yes to every question.
    fn agree(&self) -> Result<Report> {
        let mut answer = Answer::None;
        loop {
            match self.sync_with(answer) {
                Err(Error::ManyRemovals { side, .. }) => answer = Answer::Remove { side },
                other => return other,
            }
        }
    }

    fn all(&self) -> BTreeMap<String, Option<Vec<u8>>> {
        walk(&self.folder()).into_iter().filter(|(path, _)| !path.contains(".hewn-sync")).collect()
    }

    fn hidden(&self) -> Vec<String> {
        walk(&self.folder()).into_keys().filter(|path| path.contains(".hewn-sync") && path != ".hewn-sync").collect()
    }

    /// Contents kept beside the state.
    fn kept(&self, what: &str) -> BTreeMap<String, String> {
        walk(&self.base.join(format!("state/files.{what}"))).into_iter().filter_map(|(path, contents)| Some((path.split_once('/')?.1.to_owned(), String::from_utf8(contents?).unwrap()))).collect()
    }

    fn status(&self) -> Status {
        status(&self.state()).unwrap()
    }
}

impl Computer {
    /// As if the last run had noted this.
    fn change_note(&self, name: &str, is: &str) {
        use sha2::Digest;
        let line = format!(r#"{{"is":{is},"note":"{name}"}}"#);
        let mark: String = sha2::Sha256::digest(&line).iter().take(8).map(|b| format!("{b:02x}")).collect();
        writeln!(fs::OpenOptions::new().append(true).open(self.state()).unwrap(), "{mark} {line}").unwrap();
    }
}

impl Drop for Computer {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn walk(top: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    let mut all = BTreeMap::new();
    let mut open = vec![(top.to_owned(), String::new())];
    while let Some((folder, path)) = open.pop() {
        for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
            let path = format!("{path}{}", entry.file_name().into_string().unwrap());
            if entry.file_type().unwrap().is_dir() {
                open.push((entry.path(), format!("{path}/")));
                all.insert(path, None);
            } else if entry.file_type().unwrap().is_file() {
                all.insert(path, Some(fs::read(entry.path()).unwrap()));
            }
        }
    }
    all
}

fn start(files: &[&str]) -> (Shared, Computer) {
    let data = Shared::default();
    {
        let mut data = data.lock().unwrap();
        data.folder("");
        for path in files {
            let mut at = String::new();
            for name in split(path).0.split('/').filter(|n| !n.is_empty()) {
                at = if at.is_empty() { name.to_owned() } else { format!("{at}/{name}") };
                if !data.things.contains_key(&at) {
                    data.folder(&at);
                }
            }
            data.put(path, format!("first {path}").as_bytes());
        }
    }
    let address = serve(&data);
    (data, Computer::new(&address))
}

fn same(data: &Shared, a: &Computer) {
    assert_eq!(a.all(), data.lock().unwrap().all());
    assert_eq!(a.hidden(), Vec::<String>::new());
}

fn quiet(data: &Shared, a: &Computer) {
    same(data, a);
    assert_eq!(a.sync(), Report::default());
    same(data, a);
}

#[test]
fn both_ways() {
    let (data, a) = start(&["a.txt", "Fotos/2023/Träume #1.jpg", "Fotos/b.txt", "c/d.txt"]);
    data.lock().unwrap().folder("empty");
    data.lock().unwrap().put("nothing", b"");
    assert_eq!(a.sync().received.len(), 5);
    quiet(&data, &a);
    // The time it was changed comes along.
    let modified = fs::metadata(a.file("a.txt")).unwrap().modified().unwrap();
    assert_eq!(modified.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(), 1_700_000_000);

    a.write("a.txt", "edited\r\nhere");
    a.write("new/deep/er/x.bin", "x");
    fs::create_dir(a.file("new/empty")).unwrap();
    fs::remove_file(a.file("c/d.txt")).unwrap();
    data.lock().unwrap().put("Fotos/b.txt", b"edited there");
    data.lock().unwrap().remove("Fotos/2023");
    let report = a.sync();
    assert_eq!((report.sent, report.received), (vec!["a.txt".to_owned(), "new/deep/er/x.bin".into()], vec!["Fotos/b.txt".to_owned()]));
    assert_eq!((report.removed_here, report.removed_there), (vec!["Fotos/2023/Träume #1.jpg".to_owned()], vec!["c/d.txt".to_owned()]));
    assert_eq!((report.conflicts.len(), report.problems.len()), (0, 0));
    quiet(&data, &a);
    assert_eq!(a.kept("removed"), BTreeMap::from([("Fotos/2023/Träume #1.jpg".to_owned(), "first Fotos/2023/Träume #1.jpg".to_owned())]));
    assert_eq!(a.kept("replaced"), BTreeMap::from([("Fotos/b.txt".to_owned(), "first Fotos/b.txt".to_owned())]));
    // A line end is a change.
    a.write("a.txt", "edited\nhere");
    assert_eq!(a.sync().sent, ["a.txt"]);
    quiet(&data, &a);
}

/// Folders in which nothing changed are not listed again.
#[test]
fn only_what_changed_is_asked_for() {
    let (data, a) = start(&["a/1", "a/b/2", "c/3", "c/d/4", "e/5"]);
    a.sync();
    a.sync();
    data.lock().unwrap().log.clear();
    a.sync();
    assert_eq!(data.lock().unwrap().log, ["PROPFIND "]);
    data.lock().unwrap().put("c/d/4", b"new");
    data.lock().unwrap().log.clear();
    a.sync();
    let log = std::mem::take(&mut data.lock().unwrap().log);
    assert_eq!(log, ["PROPFIND ", "PROPFIND c", "PROPFIND c/d", "GET c/d/4"]);
    quiet(&data, &a);
}

#[test]
fn changed_on_both_sides() {
    let (data, a) = start(&["x/a.txt", "x/b.txt", "x/c.txt"]);
    a.sync();
    a.write("x/a.txt", "mine");
    data.lock().unwrap().put("x/a.txt", b"theirs");
    // Changed on one side, removed on the other: the change stays.
    a.write("x/b.txt", "mine");
    data.lock().unwrap().remove("x/b.txt");
    fs::remove_file(a.file("x/c.txt")).unwrap();
    data.lock().unwrap().put("x/c.txt", b"theirs");
    let report = a.sync();
    assert_eq!((report.conflicts.len(), report.conflicts[0].file.as_str(), fs::read_to_string(&report.conflicts[0].copy).unwrap()), (1, "x/a.txt", "mine".to_owned()));
    assert_eq!((a.read("x/a.txt"), a.read("x/b.txt"), a.read("x/c.txt")), ("theirs".into(), "mine".into(), "theirs".into()));
    quiet(&data, &a);
}

/// The first sync with files on both sides removes nothing.
#[test]
fn a_folder_that_is_there_already() {
    let (data, a) = start(&["same.txt", "other.txt", "x/there.txt"]);
    a.write("same.txt", "first same.txt");
    a.write("other.txt", "mine");
    a.write("x/here.txt", "mine");
    let report = a.sync();
    assert_eq!((report.conflicts.len(), report.removed_here.len(), report.removed_there.len()), (1, 0, 0));
    quiet(&data, &a);
    assert_eq!(a.all().len(), 5);
    // And so after the state is lost.
    fs::remove_file(a.state()).unwrap();
    a.sync();
    quiet(&data, &a);
}

#[test]
fn a_file_for_a_folder_and_the_other_way_round() {
    let (data, a) = start(&["a", "b/x", "c", "d/x", "e", "f/x", "k1", "k2", "k3", "k4", "k5", "k6", "k7", "k8", "k9", "k10", "k11", "k12"]);
    a.sync();
    fs::remove_file(a.file("a")).unwrap();
    a.write("a/new", "in a folder now");
    fs::remove_dir_all(a.file("b")).unwrap();
    a.write("b", "a file now");
    {
        let mut data = data.lock().unwrap();
        data.remove("c");
        data.folder("c");
        data.put("c/new", b"in a folder now");
        data.remove("d");
        data.put("d", b"a file now");
        // Both at once, against each other.
        data.remove("e");
        data.folder("e");
        data.put("e/new", b"in a folder now");
        data.remove("f");
        data.put("f", b"a file now");
    }
    a.write("e", "edited");
    a.write("f/x", "edited");
    let report = a.agree().unwrap();
    assert_eq!(report.problems, []);
    quiet(&data, &a);
    assert_eq!((a.read("a/new"), a.read("b"), a.read("c/new"), a.read("d")), ("in a folder now".into(), "a file now".into(), "in a folder now".into(), "a file now".into()));
    assert_eq!((a.read("e-2"), a.read("f-2/x"), a.read("f"), a.read("e/new")), ("edited".into(), "edited".into(), "a file now".into(), "in a folder now".into()));
}

#[test]
fn many_removals_are_a_question() {
    for (restore, here) in [(false, true), (true, true), (false, false), (true, false)] {
        let (data, a) = start(&["a/1", "a/2", "a/b/3", "4", "5", "6"]);
        a.sync();
        a.sync();
        let side = if here { HERE } else { Side::Server };
        if here {
            data.lock().unwrap().remove("a");
        } else {
            fs::remove_dir_all(a.file("a")).unwrap();
        }
        let asked = Err(Error::ManyRemovals { side, removed: 3, total: 6 });
        // Half of six is a quarter of them and more, but not five.
        assert_ne!(a.sync_with(Answer::None), asked);
        quiet(&data, &a);
        if here {
            data.lock().unwrap().remove("4");
        } else {
            fs::remove_file(a.file("4")).unwrap();
        }
        assert_eq!(a.sync_with(Answer::None), Err(Error::ManyRemovals { side, removed: 1, total: 3 }));
        let question = a.status().question.unwrap();
        assert_eq!((question.side, question.removed, question.total, a.status().last_error.unwrap().code.as_str()), (side, 1, 3, "many-removals"));
        // An answer about the other side is none.
        let other = if here { Side::Server } else { HERE };
        assert!(a.sync_with(Answer::Remove { side: other }).is_err());
        // The answer holds although the run fails.
        data.lock().unwrap().requests_left = Some(0);
        assert!(a.sync_with(if restore { Answer::Restore { side } } else { Answer::Remove { side } }).is_err());
        data.lock().unwrap().requests_left = None;
        a.sync();
        assert_eq!(a.file("4").exists(), restore);
        quiet(&data, &a);
        assert_eq!(a.status().question, None);
    }
}

/// All folders come back too, also empty ones.
#[test]
fn putting_a_tree_back() {
    for here in [true, false] {
        let (data, a) = start(&["a/1", "a/b/2", "a/b/c/3"]);
        data.lock().unwrap().folder("a/empty");
        a.sync();
        a.sync();
        let before = a.all();
        if here {
            data.lock().unwrap().remove("a");
        } else {
            fs::remove_dir_all(a.file("a")).unwrap();
        }
        let side = if here { HERE } else { Side::Server };
        assert_eq!(a.sync_with(Answer::None), Err(Error::ManyRemovals { side, removed: 3, total: 3 }));
        a.sync_with(Answer::Restore { side }).unwrap();
        assert_eq!(a.all(), before);
        quiet(&data, &a);
    }
}

#[test]
fn another_folder_is_no_empty_one() {
    let (data, a) = start(&["a/1", "2"]);
    a.sync();
    fs::rename(a.folder(), a.base.join("drive")).unwrap();
    assert_eq!(a.sync_with(Answer::None), Err(Error::OtherFolder));
    assert!(!a.folder().exists(), "made in its place");
    fs::create_dir(a.folder()).unwrap();
    assert_eq!(a.sync_with(Answer::None), Err(Error::OtherFolder));
    assert_eq!(a.status().last_error.unwrap().code, "other-folder");
    assert_eq!(data.lock().unwrap().all().len(), 3);
    fs::remove_dir(a.folder()).unwrap();
    fs::rename(a.base.join("drive"), a.folder()).unwrap();
    quiet(&data, &a);

    // Put back from a backup: older than the state.
    assert!(std::process::Command::new("cp").arg("-a").arg(a.folder()).arg(a.base.join("backup")).status().unwrap().success());
    data.lock().unwrap().put("2", b"newer");
    a.sync();
    fs::rename(a.folder(), a.base.join("broken")).unwrap();
    fs::rename(a.base.join("backup"), a.folder()).unwrap();
    assert_eq!(a.sync_with(Answer::None), Err(Error::OtherFolder));
    a.sync_with(Answer::UseThisFolder).unwrap();
    assert_eq!((a.read("2"), a.kept("conflicts")["2"].as_str()), ("newer".into(), "first 2"));
    quiet(&data, &a);
    // Only the mark is lost: all else shows that it is the one.
    fs::remove_file(a.file(".hewn-sync")).unwrap();
    quiet(&data, &a);

    // Another part of the server may not have it.
    let other = Computer::at(a.base.join("other"), &format!("{}a/", a.remote));
    fs::create_dir_all(&other.base).unwrap();
    assert_eq!(sync_files(&other.client, &other.remote, &a.folder(), &other.state(), Answer::None), Err(Error::FolderTaken));
}

/// Changed by somebody in the very moment.
#[test]
fn someone_is_quicker() {
    let there: [(&str, Change); 6] = [
        ("PUT x/a", |d| d.put("x/a", b"quicker")),
        ("DELETE x/b", |d| d.put("x/b", b"quicker")),
        ("GET x/c", |d| d.put("x/c", b"quicker")),
        ("GET x/c", |d| d.remove("x/c")),
        ("PUT x/new", |d| d.put("x/new", b"quicker")),
        ("PUT x/a", |d| d.remove("x")),
    ];
    for (n, (at, hook)) in there.into_iter().enumerate() {
        let puts = ![3, 5].contains(&n);
        let (data, a) = start(&["x/a", "x/b", "x/c", "y1", "y2", "y3", "y4", "y5", "y6", "y7", "y8", "y9"]);
        a.sync();
        a.write("x/a", "mine");
        a.write("x/new", "mine");
        fs::remove_file(a.file("x/b")).unwrap();
        data.lock().unwrap().put("x/c", b"theirs");
        data.lock().unwrap().hook = Some((at.into(), Box::new(hook)));
        a.agree().unwrap();
        a.agree().unwrap();
        assert!(data.lock().unwrap().hook.is_none(), "{at}");
        quiet(&data, &a);
        let all: Vec<String> = a.all().into_values().flatten().map(|c| String::from_utf8(c).unwrap()).chain(a.kept("conflicts").into_values()).collect();
        assert_eq!(all.iter().filter(|c| *c == "mine").count(), 2, "{at}: {all:?}");
        // What the other one wrote is there, and not only kept somewhere.
        let theirs = data.lock().unwrap().all().values().flatten().filter(|c| *c == b"quicker").count();
        assert_eq!(theirs, usize::from(puts), "{at}: overwritten there");
    }
}

/// Changed here while the run is at work.
#[test]
fn edits_during_a_sync() {
    let (data, a) = start(&["x/a", "x/b", "x/c", "y1", "y2", "y3", "y4", "y5", "y6"]);
    a.sync();
    data.lock().unwrap().put("x/a", b"theirs");
    data.lock().unwrap().remove("x/b");
    a.write("x/c", "one");
    let folder = a.folder();
    data.lock().unwrap().hook = Some(("GET x/a".into(), Box::new(move |_| {
        for name in ["a", "b", "c"] {
            fs::write(folder.join("x").join(name), format!("late {name}")).unwrap();
        }
    })));
    a.sync();
    a.sync();
    quiet(&data, &a);
    assert_eq!((a.read("x/a"), a.kept("conflicts")["x/a"].as_str()), ("theirs".into(), "late a"));
    assert_eq!((a.read("x/b"), a.read("x/c")), ("late b".into(), "late c".into()));
}

/// The folder a file goes to is exchanged for a link just then.
#[test]
fn nothing_is_written_through_a_link() {
    let (data, a) = start(&["x/a", "y"]);
    a.sync();
    let outside = a.base.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("a"), "not ours").unwrap();
    data.lock().unwrap().put("x/a", b"theirs");
    data.lock().unwrap().put("x/new", b"theirs");
    let (folder, target) = (a.folder(), outside.clone());
    data.lock().unwrap().hook = Some(("PROPFIND x".into(), Box::new(move |_| {
        fs::rename(folder.join("x"), folder.join("moved")).unwrap();
        std::os::unix::fs::symlink(target, folder.join("x")).unwrap();
    })));
    let report = a.sync();
    assert!(report.problems.iter().any(|p| p.file == "x" && p.reason == ProblemReason::NotAFile), "{report:?}");
    assert_eq!(walk(&outside), BTreeMap::from([("a".to_owned(), Some(b"not ours".to_vec()))]));
    assert_eq!(data.lock().unwrap().all()["x/a"].as_deref(), Some(&b"theirs"[..]), "removed there");
}

#[test]
fn one_failure_does_not_stop_the_rest() {
    let (data, a) = start(&["x/a", "x/b", "y/c"]);
    a.sync();
    data.lock().unwrap().put("x/a", b"theirs");
    data.lock().unwrap().put("y/c", b"theirs");
    a.write("x/b", "mine");
    a.write("y/new", "mine");
    data.lock().unwrap().refuses = Some(("GET x/a".into(), 403));
    let report = a.sync();
    assert_eq!(report.problems, [Problem { file: "x/a".into(), reason: ProblemReason::Server(Error::Forbidden) }]);
    assert_eq!((report.sent.len(), report.received.len(), a.status().problems[0].code.as_str()), (2, 1, "forbidden"));
    // It is not forgotten, although the folders look the same by now.
    a.sync();
    data.lock().unwrap().refuses = None;
    assert_eq!(a.sync().received, ["x/a"]);
    quiet(&data, &a);
    // A folder that cannot be listed is not empty.
    data.lock().unwrap().put("y/c", b"again");
    data.lock().unwrap().refuses = Some(("PROPFIND y".into(), 500));
    let report = a.sync();
    assert_eq!((report.removed_here.len(), report.problems.is_empty()), (0, false));
    data.lock().unwrap().refuses = None;
    a.sync();
    quiet(&data, &a);
    // The server is full: what it has still comes.
    data.lock().unwrap().refuses = Some(("PUT".into(), 507));
    data.lock().unwrap().put("y/c", b"once more");
    a.write("1", "mine");
    a.write("2", "mine");
    assert_eq!(a.sync_with(Answer::None), Err(Error::ServerFull));
    assert_eq!(a.read("y/c"), "once more");
    data.lock().unwrap().refuses = None;
    a.sync();
    quiet(&data, &a);
}

#[test]
fn things_that_are_no_files() {
    let (data, a) = start(&["x/a", "y"]);
    a.sync();
    std::os::unix::fs::symlink("/etc/hostname", a.file("link")).unwrap();
    a.write("x/film.part", "half");
    assert_eq!(a.sync(), Report::default());
    fs::remove_file(a.file("y")).unwrap();
    std::os::unix::fs::symlink("/etc/hostname", a.file("y")).unwrap();
    let report = a.sync();
    assert_eq!(report.problems, [Problem { file: "y".into(), reason: ProblemReason::NotAFile }]);
    assert!(data.lock().unwrap().all().contains_key("y"));
    fs::remove_file(a.file("y")).unwrap();
    fs::remove_file(a.file("link")).unwrap();
    // The folder is gone there, but something not synced is in it here.
    data.lock().unwrap().remove("x");
    data.lock().unwrap().remove("y");
    let report = a.agree().unwrap();
    assert_eq!(report.problems, [Problem { file: "x".into(), reason: ProblemReason::NotEmpty }]);
    a.sync();
    assert!(a.file("x/film.part").exists() && data.lock().unwrap().all().is_empty());
    fs::remove_file(a.file("x/film.part")).unwrap();
    a.sync();
    quiet(&data, &a);
}

/// Permissions of a file stay when a new version comes.
#[test]
fn permissions_stay() {
    use std::os::unix::fs::PermissionsExt;
    let (data, a) = start(&["run.sh"]);
    a.sync();
    fs::set_permissions(a.file("run.sh"), fs::Permissions::from_mode(0o750)).unwrap();
    data.lock().unwrap().put("run.sh", b"newer");
    a.sync();
    assert_eq!((a.read("run.sh").as_str(), fs::metadata(a.file("run.sh")).unwrap().permissions().mode() & 0o777), ("newer", 0o750));
    quiet(&data, &a);
}

#[test]
fn an_answer_that_never_came() {
    let (data, a) = start(&["x"]);
    a.sync();
    a.write("new", "mine");
    data.lock().unwrap().loses_answer = true;
    let _ = a.sync_with(Answer::None);
    let report = a.sync();
    assert_eq!((report.conflicts.len(), report.problems.len()), (0, 0));
    quiet(&data, &a);
    // No tag for what was sent.
    data.lock().unwrap().no_tag = true;
    a.write("new", "again");
    a.sync();
    a.sync();
    quiet(&data, &a);
    assert_eq!(a.kept("conflicts").len(), 0);
}

/// More files than are made safe at once.
#[test]
fn many_files() {
    let names: Vec<String> = (0..130).map(|i| format!("{}/{i}.txt", i % 7)).collect();
    let (data, a) = start(&names.iter().map(String::as_str).collect::<Vec<_>>());
    assert_eq!(a.sync().received.len(), 130);
    quiet(&data, &a);
    names.iter().for_each(|name| a.write(name, "edited"));
    assert_eq!(a.sync().sent.len(), 130);
    quiet(&data, &a);
}

/// Two computers change things at random, with a server that fails now and
/// then. In the end all are the same, and no text that nobody removed is
/// lost.
#[test]
fn two_computers_at_random() {
    let number = |what: &str, or: u64| std::env::var(what).map_or(or, |s| s.parse().unwrap());
    let first = number("HEWN_SYNC_FIRST_SEED", 1);
    for seed in first..first + number("HEWN_SYNC_SEEDS", 15) {
        let mut x: u64 = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % n as u64) as usize
        };
        let (data, a) = start(&["p", "q/p", "q/q/r", "r/r"]);
        let b = Computer::new(&a.remote);
        a.sync();
        b.sync();
        let mut live: BTreeSet<String> = BTreeSet::new();
        let mut log = Vec::new();
        for step in 0..40 {
            let c = if next(2) == 0 { &a } else { &b };
            let folders: Vec<String> = std::iter::once(String::new()).chain(c.all().into_iter().filter(|(_, t)| t.is_none()).map(|(p, _)| format!("{p}/"))).collect();
            let path = format!("{}{}", folders[next(folders.len())], ["p", "q", "r"][next(3)]);
            let what = next(10);
            log.push(format!("{step}: {} {what} {path}", if std::ptr::eq(c, &a) { "a" } else { "b" }));
            let gone = |live: &mut BTreeSet<String>| {
                let inner = format!("{path}/");
                for (p, t) in c.all() {
                    if p == path || p.starts_with(&inner) {
                        t.map(|t| live.remove(std::str::from_utf8(&t).unwrap()));
                    }
                }
                let _ = fs::remove_file(c.file(&path));
                let _ = fs::remove_dir_all(c.file(&path));
            };
            match what {
                0..=2 => {
                    gone(&mut live);
                    let text = format!("{seed}-{step}");
                    c.write(&path, &text);
                    live.insert(text);
                }
                3 => {
                    gone(&mut live);
                    fs::create_dir(c.file(&path)).unwrap();
                }
                4 => gone(&mut live),
                5 => {
                    let to = c.file(["p", "q", "r"][next(3)]);
                    if !to.exists() {
                        let _ = fs::rename(c.file(&path), to);
                    }
                }
                _ => {
                    data.lock().unwrap().requests_left = (next(4) == 0).then(|| next(8) as u32);
                    log.push(format!("   {:?}", c.agree()));
                    data.lock().unwrap().requests_left = None;
                }
            }
            let everything: BTreeSet<String> = [&a, &b].iter().flat_map(|c| c.all().into_values().flatten().map(|t| String::from_utf8(t).unwrap()).chain(["conflicts", "removed", "replaced"].iter().flat_map(|k| walk(&c.base.join(format!("state/files.{k}"))).into_values().flatten().map(|t| String::from_utf8(t).unwrap()))).collect::<Vec<_>>()).chain(data.lock().unwrap().all().into_values().flatten().map(|t| String::from_utf8(t).unwrap())).collect();
            let lost: Vec<&String> = live.iter().filter(|t| !everything.contains(*t)).collect();
            assert!(lost.is_empty(), "seed {seed}: lost {lost:?}\n{}", log.join("\n"));
        }
        for _ in 0..3 {
            for c in [&a, &b] {
                log.push(format!("end {:?}", c.agree()));
            }
        }
        assert_eq!(a.all(), b.all(), "seed {seed}\n{}", log.join("\n"));
        same(&data, &a);
        assert_eq!((a.agree(), b.agree()), (Ok(Report::default()), Ok(Report::default())), "seed {seed}\n{}", log.join("\n"));
    }
}

/// A file became an empty folder: nothing but the folder itself tells.
#[test]
fn a_file_becomes_an_empty_folder() {
    let (data, a) = start(&["x/a", "x/b", "x/c", "x/d", "x/e", "x/f", "x/g", "x/h", "x/i"]);
    let b = Computer::new(&a.remote);
    a.sync();
    b.sync();
    fs::remove_file(a.file("x/a")).unwrap();
    fs::create_dir(a.file("x/a")).unwrap();
    a.sync();
    b.sync();
    assert_eq!(b.all()["x/a"], None);
    quiet(&data, &a);
    quiet(&data, &b);
}

/// Only for `cut_off_at_every_step`: one sync in a process of its own.
#[test]
fn child() {
    let Ok(base) = std::env::var("FILES_BASE") else { return };
    let a = Computer::at(base.into(), &std::env::var("FILES_ADDRESS").unwrap());
    println!("child: {:?}", a.agree());
    std::mem::forget(a);
}

/// Something of everything a sync can have to do.
fn prepare() -> (Shared, Computer) {
    let (data, a) = start(&["a/get", "a/send", "a/both", "a/gone here", "a/gone there", "b/c/gone there", "d/gone here", "file", "e/x", "s/move", "t/x", "t/y", "k1", "k2", "k3", "k4", "k5", "k6", "k7", "k8", "k9"]);
    a.sync();
    {
        let mut data = data.lock().unwrap();
        data.put("a/get", b"get theirs");
        data.put("a/both", b"both theirs");
        data.remove("a/gone there");
        data.remove("b");
        data.folder("n");
        data.put("n/new", b"new theirs");
        data.remove("e");
        data.put("e", b"file theirs");
        data.shift("t", "n/u");
    }
    fs::rename(a.file("s/move"), a.file("s/moved")).unwrap();
    fs::rename(a.file("s"), a.file("v")).unwrap();
    a.write("a/send", "send mine");
    a.write("a/both", "both mine");
    fs::remove_file(a.file("a/gone here")).unwrap();
    fs::remove_dir_all(a.file("d")).unwrap();
    a.write("m/new", "new mine");
    fs::remove_file(a.file("file")).unwrap();
    a.write("file/in", "in a folder mine");
    a.write("e/x", "aside mine");
    (data, a)
}

/// What must be so in the end, whatever happened on the way.
fn check(data: &Shared, a: &Computer, at: &str, bad: &mut Vec<String>) {
    let mut results = Vec::new();
    for _ in 0..3 {
        results.push(a.agree());
    }
    let mut must = |good: bool, what: &str| if !good { bad.push(format!("{at}: {what} {results:?}")) };
    let there = data.lock().unwrap().all();
    must(results[2] == Ok(Report::default()), "not quiet");
    must(a.all() == there, "the sides differ");
    must(a.hidden().is_empty(), "something hidden is left");
    let text = |path: &str| there.get(path).and_then(|t| t.clone()).map(|t| String::from_utf8(t).unwrap()).unwrap_or_default();
    for (path, contents) in [("a/get", "get theirs"), ("a/send", "send mine"), ("a/both", "both theirs"), ("n/new", "new theirs"), ("m/new", "new mine"), ("file/in", "in a folder mine"), ("e", "file theirs"), ("e-2/x", "aside mine"), ("v/moved", "first s/move"), ("n/u/x", "first t/x")] {
        must(text(path) == contents, path);
    }
    must(there.len() == 27, &format!("{} things there: {:?}", there.len(), there.keys()));
    let copies = a.kept("conflicts");
    must(copies.len() == 1 && copies.get("a/both").is_some_and(|c| c == "both mine"), &format!("the copies: {copies:?}"));
    let removed = a.kept("removed");
    must(removed.contains_key("a/gone there") && removed.contains_key("b/c/gone there"), &format!("the removed files: {:?}", removed.keys()));
}

/// Runs the child with a call to the system killed, or failing.
fn strace(a: &Computer, call: &str, inject: &str, n: usize, exchange: bool) -> bool {
    let trace = a.base.join("trace");
    let mut s = std::process::Command::new("strace");
    s.args(["-f", "-o"]).arg(&trace).args(["-e", &format!("trace={call},renameat2")]);
    if !exchange {
        s.args(["-e", "inject=renameat2:error=EINVAL"]);
    }
    s.args(["-e", &format!("inject={call}:{inject}:when={n}")]);
    s.arg(std::env::current_exe().unwrap()).args(["--exact", "child", "--nocapture"]);
    s.env("FILES_BASE", &a.base).env("FILES_ADDRESS", &a.remote);
    let out = s.output().unwrap();
    if inject.starts_with("signal") {
        !String::from_utf8_lossy(&out.stdout).contains("child: ")
    } else {
        fs::read_to_string(trace).unwrap().lines().any(|l| l.contains("INJECTED") && l.contains(inject.trim_start_matches("error=")) && l.contains(&format!("{call}(")))
    }
}

fn at_every_step(calls: &[(&str, &str)]) {
    let (mut bad, mut count) = (Vec::new(), 0);
    for exchange in [true, false] {
        for (call, inject) in calls {
            if !exchange && *call == "renameat2" {
                continue;
            }
            for n in 1..600 {
                let (data, a) = prepare();
                let hit = strace(&a, call, inject, n, exchange);
                check(&data, &a, &format!("exchange {exchange} {call} {inject} {n}"), &mut bad);
                if !hit {
                    println!("exchange {exchange} {call} {inject}: {n} calls");
                    break;
                }
                count += 1;
            }
        }
    }
    println!("{count} times");
    bad.iter().for_each(|b| println!("BAD {b}"));
    assert!(bad.is_empty());
}

#[test]
fn prepared_and_not_cut_off() {
    let (data, a) = prepare();
    let mut bad = Vec::new();
    check(&data, &a, "whole", &mut bad);
    assert!(bad.is_empty(), "{bad:?}");
}

#[test]
#[ignore = "takes minutes and needs strace"]
fn cut_off_at_every_step() {
    at_every_step(&["renameat2", "rename", "unlink", "unlinkat", "linkat", "link", "mkdir", "mkdirat", "fsync", "pwrite64", "ftruncate", "connect", "recvfrom"].map(|call| (call, "signal=KILL")));
}

#[test]
#[ignore = "takes minutes and needs strace"]
fn every_call_to_the_disk_fails_once() {
    at_every_step(&[("renameat2", "error=EIO"), ("rename", "error=ENOSPC"), ("rename", "error=EXDEV"), ("unlink", "error=EIO"), ("unlinkat", "error=EIO"), ("mkdir", "error=ENOSPC"), ("mkdirat", "error=ENOSPC"), ("fsync", "error=EIO"), ("fsync", "error=ENOSPC"), ("pwrite64", "error=ENOSPC"), ("fchmod", "error=EPERM")]);
}

#[test]
fn settling_a_conflict() {
    for how in [Settle::Mine, Settle::Theirs, Settle::Both] {
        let (data, a) = start(&["x/a.txt", "y"]);
        a.sync();
        a.write("x/a.txt", "mine\r\n");
        data.lock().unwrap().put("x/a.txt", b"theirs");
        a.sync();
        let found = conflicts(&a.state()).unwrap();
        assert_eq!((found.len(), found[0].file.as_str()), (1, "x/a.txt"));
        settle(&a.folder(), &a.state(), &found[0], how).unwrap();
        assert_eq!(conflicts(&a.state()).unwrap(), []);
        a.sync();
        quiet(&data, &a);
        let replaced = a.kept("replaced");
        match how {
            Settle::Mine => assert_eq!((a.read("x/a.txt"), replaced["x/a.txt"].as_str()), ("mine\r\n".into(), "theirs")),
            Settle::Theirs => assert!(a.read("x/a.txt") == "theirs" && walk(&a.base.join("state/files.replaced")).values().flatten().any(|c| c == b"mine\r\n")),
            Settle::Both => assert_eq!((a.read("x/a.txt"), a.read("x/a-2.txt")), ("theirs".into(), "mine\r\n".into())),
        }
        // Nothing empty is left beside the state.
        assert_eq!(walk(&a.base.join("state/files.conflicts")).len(), 0);
        // Only a conflict that is really there.
        assert!(settle(&a.folder(), &a.state(), &found[0], how).is_err());
    }
}

/// The folder it was in is gone, and later something else has its name.
#[test]
fn removed_files_come_back_where_they_were() {
    use std::os::unix::fs::PermissionsExt;
    let (data, a) = start(&["x/y/run.sh", "k1", "k2", "k3", "k4", "k5", "k6"]);
    a.sync();
    fs::set_permissions(a.file("x/y/run.sh"), fs::Permissions::from_mode(0o700)).unwrap();
    let modified = fs::metadata(a.file("x/y/run.sh")).unwrap().modified().unwrap();
    data.lock().unwrap().remove("x");
    a.sync();
    assert!(!a.file("x").exists());
    let removed = removed_files(&a.state()).unwrap();
    assert_eq!((removed.len(), removed[0].file.as_str()), (1, "x/y/run.sh"));
    put_back(&a.folder(), &a.state(), &removed[0]).unwrap();
    let m = fs::metadata(a.file("x/y/run.sh")).unwrap();
    assert_eq!((m.permissions().mode() & 0o777, m.modified().unwrap(), removed_files(&a.state()).unwrap().len()), (0o700, modified, 0));
    assert_eq!(a.sync().sent, ["x/y/run.sh"]);
    quiet(&data, &a);

    data.lock().unwrap().remove("x");
    a.sync();
    a.write("x", "a file now");
    let removed = removed_files(&a.state()).unwrap();
    assert_eq!(put_back(&a.folder(), &a.state(), &removed[0]), Err(Error::Disk(ErrorKind::AlreadyExists)));
    assert_eq!((a.read("x").as_str(), removed_files(&a.state()).unwrap().len()), ("a file now", 1));
    // A link leads nowhere.
    let outside = a.base.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::remove_file(a.file("x")).unwrap();
    std::os::unix::fs::symlink(&outside, a.file("x")).unwrap();
    assert!(put_back(&a.folder(), &a.state(), &removed[0]).is_err());
    assert_eq!(walk(&outside).len(), 0);
    // Not in another folder either.
    fs::rename(a.folder(), a.base.join("away")).unwrap();
    fs::create_dir(a.folder()).unwrap();
    assert_eq!(put_back(&a.folder(), &a.state(), &removed[0]), Err(Error::OtherFolder));
}

#[test]
fn stopping() {
    for keep in [true, false] {
        let (data, a) = start(&["a/1", "a/b/2", "a/b/3", "c/4", "5"]);
        a.sync();
        a.sync();
        let before = a.all();
        a.write("a/1", "edited");
        a.write("c/new", "never sent");
        a.write("c/film.part", "half");
        std::os::unix::fs::symlink("/etc", a.file("link")).unwrap();
        let left = stop_syncing(&a.folder(), &a.state(), keep).unwrap();
        assert_eq!(data.lock().unwrap().all().len(), before.len(), "nothing is removed there");
        assert!(!a.state().exists() && !a.file(".hewn-sync").exists());
        if keep {
            assert_eq!((left, a.all().len()), (vec![], before.len() + 2));
        } else {
            assert_eq!(left, ["a/1", "c/film.part", "c/new", "link"]);
            assert_eq!(a.all().into_keys().collect::<Vec<_>>(), ["a", "a/1", "c", "c/film.part", "c/new"]);
            assert_eq!(a.kept("removed").into_keys().collect::<Vec<_>>(), ["5", "a/b/2", "a/b/3", "c/4"]);
            delete_copies(&a.state()).unwrap();
            assert_eq!(removed_files(&a.state()).unwrap(), []);
        }
        // A new start takes nothing for removed.
        fs::remove_file(a.file("link")).unwrap();
        a.sync();
        assert_eq!(data.lock().unwrap().all().len(), before.len() + 1);
    }
    // Everything goes, and the folder too.
    let (_data, a) = start(&["a/1", "a/b/2"]);
    a.sync();
    a.sync();
    assert_eq!(stop_syncing(&a.folder(), &a.state(), false).unwrap(), Vec::<String>::new());
    assert!(!a.folder().exists());
}

#[test]
fn stopping_without_the_folder_or_a_good_state() {
    let (data, a) = start(&["a/1", "2"]);
    a.sync();
    a.sync();
    fs::rename(a.folder(), a.base.join("drive")).unwrap();
    assert_eq!(stop_syncing(&a.folder(), &a.state(), false), Err(Error::OtherFolder));
    fs::create_dir(a.folder()).unwrap();
    a.write("not ours", "x");
    assert_eq!(stop_syncing(&a.folder(), &a.state(), false), Err(Error::OtherFolder));
    assert_eq!(a.read("not ours"), "x");
    fs::remove_dir_all(a.folder()).unwrap();
    fs::rename(a.base.join("drive"), a.folder()).unwrap();
    // Damaged in the middle: nothing is taken away.
    let mut state = fs::read(a.state()).unwrap();
    let at = state.iter().position(|b| *b == b'\n').unwrap() + 30;
    state[at] ^= 1;
    fs::write(a.state(), state).unwrap();
    assert!(matches!(a.sync_with(Answer::None), Err(Error::State(_))));
    assert_eq!(stop_syncing(&a.folder(), &a.state(), false).unwrap(), ["2", "a/1"]);
    a.sync_with(Answer::UseThisFolder).unwrap();
    quiet(&data, &a);
}

/// A server whose folders do not tell what changed deep inside them.
#[test]
fn a_plain_server() {
    let (data, a) = start(&["a/b/c/1", "a/b/c/2"]);
    data.lock().unwrap().plain = true;
    a.sync();
    a.sync();
    data.lock().unwrap().put("a/b/c/1", b"theirs");
    assert_eq!(a.sync().received, ["a/b/c/1"]);
    quiet(&data, &a);
}

/// Nothing is sent, received or removed: it is moved.
fn only_moved(data: &Shared, a: &Computer, moved: &[(&str, &str)]) {
    data.lock().unwrap().log.clear();
    let report = a.sync();
    let mut now = report.moved.clone();
    now.sort();
    let mut must: Vec<(String, String)> = moved.iter().map(|(from, to)| ((*from).to_owned(), (*to).to_owned())).collect();
    must.sort();
    assert_eq!(now, must);
    assert_eq!(Report { moved: Vec::new(), ..report }, Report::default());
    let log = std::mem::take(&mut data.lock().unwrap().log);
    assert!(!log.iter().any(|l| ["GET", "PUT", "DELETE"].iter().any(|m| l.starts_with(m))), "{log:?}");
    quiet(data, a);
}

#[test]
fn moved_on_the_server() {
    let (data, a) = start(&["a/1", "a/b/2", "a/b/3", "c/4", "5"]);
    a.sync();
    let shift = |from: &str, to: &str| data.lock().unwrap().shift(from, to);
    shift("a/1", "a/one");
    only_moved(&data, &a, &[("a/1", "a/one")]);
    shift("a", "z");
    only_moved(&data, &a, &[("a", "z")]);
    data.lock().unwrap().folder("new");
    data.lock().unwrap().folder("new/deep");
    shift("z/b", "new/deep/b");
    shift("5", "new/5");
    only_moved(&data, &a, &[("z/b", "new/deep/b"), ("5", "new/5")]);
    // A folder and something in it, one after the other.
    shift("new", "old");
    shift("old/deep/b/2", "2");
    only_moved(&data, &a, &[("new", "old"), ("old/deep/b/2", "2")]);
    // What is open here and not synced moves along.
    a.write("old/deep/film.part", "half");
    shift("old/deep", "deep");
    assert_eq!(a.sync().moved, [("old/deep".to_owned(), "deep".to_owned())]);
    assert_eq!(a.read("deep/film.part"), "half");
}

// With new numbers a folder is moved file by file.
#[cfg(not(feature = "pretend-new-numbers"))]
#[test]
fn moved_here() {
    let (data, a) = start(&["a/1", "a/b/2", "a/b/3", "c/4", "5"]);
    a.sync();
    a.sync();
    let shift = |from: &str, to: &str| fs::rename(a.file(from), a.file(to)).unwrap();
    shift("a/1", "a/one");
    only_moved(&data, &a, &[("a/1", "a/one")]);
    shift("a", "z");
    only_moved(&data, &a, &[("a", "z")]);
    fs::create_dir_all(a.file("new/deep")).unwrap();
    shift("z/b", "new/deep/b");
    shift("5", "new/5");
    only_moved(&data, &a, &[("z/b", "new/deep/b"), ("5", "new/5")]);
    shift("new", "old");
    shift("old/deep/b/2", "2");
    only_moved(&data, &a, &[("new", "old"), ("old/deep/b/2", "2")]);
}

/// Moved and changed at once, on one side or on both. With new numbers it is
/// not seen that a folder was moved: then what was edited is there twice.
#[cfg(not(feature = "pretend-new-numbers"))]
#[test]
fn moved_and_changed() {
    let (data, a) = start(&["a/1", "a/2", "a/3", "b/4", "c/5", "c/6", "7", "8", "9"]);
    a.sync();
    a.sync();
    // Moved here, edited there, and the other way round.
    fs::rename(a.file("a"), a.file("x")).unwrap();
    data.lock().unwrap().put("a/1", b"theirs");
    data.lock().unwrap().shift("b", "y");
    a.write("b/4", "mine");
    // To the same place on both sides, and to two places.
    fs::rename(a.file("7"), a.file("seven")).unwrap();
    data.lock().unwrap().shift("7", "seven");
    fs::rename(a.file("8"), a.file("eight here")).unwrap();
    data.lock().unwrap().shift("8", "eight there");
    // Moved there, removed here.
    data.lock().unwrap().shift("c/5", "c/five");
    fs::remove_file(a.file("c/5")).unwrap();
    // Moved here, removed there.
    fs::rename(a.file("c/6"), a.file("c/six")).unwrap();
    data.lock().unwrap().remove("c/6");
    let report = a.sync();
    assert_eq!((report.conflicts.len(), report.problems.len()), (0, 0));
    quiet(&data, &a);
    let paths: Vec<String> = a.all().into_keys().collect();
    assert_eq!(paths, ["9", "c", "c/five", "c/six", "eight there", "seven", "x", "x/1", "x/2", "x/3", "y", "y/4"]);
    assert_eq!((a.read("x/1"), a.read("y/4")), ("theirs".into(), "mine".into()));
}

/// Two exchange their names: nothing is lost, whether it is seen as a move
/// or not.
#[test]
fn exchanged_names() {
    for here in [true, false] {
        let (data, a) = start(&["a", "b", "c/1", "d/2", "k1", "k2", "k3", "k4", "k5", "k6", "k7", "k8"]);
        a.sync();
        a.sync();
        let names = [("a", "t"), ("b", "a"), ("t", "b"), ("c", "t"), ("d", "c"), ("t", "d")];
        for (from, to) in names {
            if here { fs::rename(a.file(from), a.file(to)).unwrap() } else { data.lock().unwrap().shift(from, to) }
        }
        a.sync();
        quiet(&data, &a);
        assert_eq!((a.read("a"), a.read("b"), a.read("c/2"), a.read("d/1")), ("first b".into(), "first a".into(), "first d/2".into(), "first c/1".into()));
    }
}

/// A new folder that has the number of one just removed is another folder.
#[test]
fn a_number_used_again() {
    let (data, a) = start(&["old/1", "old/2", "k1", "k2", "k3", "k4", "k5", "k6", "k7", "k8", "k9"]);
    a.sync();
    a.sync();
    fs::remove_dir_all(a.file("old")).unwrap();
    // Most disks give the same number at once.
    for i in 0..20 {
        a.write(&format!("new{i}/x"), "x");
    }
    let report = a.sync();
    assert_eq!((report.moved.len(), report.removed_there.len(), report.sent.len()), (0, 2, 20));
    quiet(&data, &a);
}

/// A folder made here, moved here, and a file with its old name there.
#[test]
fn a_new_folder_moved_and_its_name_taken() {
    let (data, a) = start(&["k1", "k2", "k3", "k4", "k5", "k6", "k7", "k8", "k9"]);
    a.sync();
    a.write("p/1", "mine");
    a.sync();
    fs::rename(a.file("p"), a.file("q")).unwrap();
    data.lock().unwrap().remove("p");
    data.lock().unwrap().put("p", b"theirs");
    a.sync();
    quiet(&data, &a);
    assert_eq!((a.read("p"), a.read("q/1"), a.all().len()), ("theirs".into(), "mine".into(), 12));
}

/// The server does not move, or somebody is quicker.
#[test]
fn a_move_that_does_not_work() {
    let (data, a) = start(&["a", "b", "k1", "k2", "k3", "k4", "k5", "k6", "k7", "k8", "k9"]);
    a.sync();
    a.sync();
    fs::rename(a.file("a"), a.file("z")).unwrap();
    data.lock().unwrap().refuses = Some(("MOVE".into(), 403));
    let report = a.sync();
    assert_eq!((report.moved.len(), report.sent, report.removed_there, report.problems.len()), (0, vec!["z".to_owned()], vec!["a".to_owned()], 0));
    assert_eq!(data.lock().unwrap().log.iter().filter(|l| l.starts_with("MOVE")).count(), 1, "tried again and again");
    data.lock().unwrap().refuses = None;
    quiet(&data, &a);
    fs::rename(a.file("b"), a.file("y")).unwrap();
    data.lock().unwrap().hook = Some(("MOVE b".into(), Box::new(|d| d.put("b", b"quicker"))));
    a.sync();
    quiet(&data, &a);
    assert_eq!((a.read("b"), a.read("y")), ("quicker".into(), "first b".into()));
}

/// A large file does not fit on the server; small ones still do.
#[test]
fn a_server_that_is_nearly_full() {
    let (data, a) = start(&["x"]);
    a.sync();
    data.lock().unwrap().quota = Some(1000);
    a.write("a large", &"x".repeat(5000));
    a.write("b larger", &"x".repeat(6000));
    a.write("c/small", "x");
    assert_eq!(a.sync_with(Answer::None), Err(Error::ServerFull));
    let there = data.lock().unwrap().all();
    assert!(there.contains_key("c/small") && !there.contains_key("a large"));
    let log = std::mem::take(&mut data.lock().unwrap().log);
    assert!(!log.contains(&"PUT b larger".to_owned()), "tried in vain");
    let problems: Vec<String> = a.status().problems.into_iter().map(|p| format!("{} {}", p.file, p.code)).collect();
    assert_eq!((problems, a.status().last_error.unwrap().code.as_str()), (vec!["a large server-full".to_owned(), "b larger server-full".into()], "server-full"));
    data.lock().unwrap().quota = None;
    a.sync();
    quiet(&data, &a);
}

/// Only for `a_disk_that_is_nearly_full`: at work on a disk of 20 MB.
#[test]
fn child_on_a_small_disk() {
    let Ok(base) = std::env::var("FILES_SMALL_DISK") else { return };
    let a = Computer::at(PathBuf::from(base).join("a"), &std::env::var("FILES_ADDRESS").unwrap());
    fs::create_dir_all(&a.base).unwrap();
    let mb = |n: usize, with: char| with.to_string().repeat(n << 20);
    // Versions pile up, then a file comes that needs their room.
    for with in ['1', '2', '3'] {
        a.write("changing", &mb(2, with));
        a.sync();
        a.sync();
        a.write("signal", &format!("change {with}"));
        a.sync();
        a.sync();
    }
    // As if that had been last week: what was kept today stays.
    for what in ["removed", "replaced"] {
        for group in fs::read_dir(a.base.join(format!("state/files.{what}"))).into_iter().flatten().flatten() {
            let name = group.file_name().into_string().unwrap();
            let (at, rest) = name.split_once('-').unwrap();
            fs::rename(group.path(), group.path().with_file_name(format!("{}-{rest}", at.parse::<u64>().unwrap() - 7 * 86_400))).unwrap();
        }
    }
    println!("kept {:?}", removed_files(&a.state()).unwrap().len() + replaced_files(&a.state()).unwrap().len());
    a.write("signal", "large");
    let result = a.sync_with(Answer::None);
    println!("{result:?}");
    let result = a.sync_with(Answer::None);
    println!("{result:?} {:?}", a.status());
    // 17 MB came, for which old versions had to go; 30 MB can not, and a small one comes all the same.
    assert!(a.file("17 MB").exists() && !a.file("30 MB").exists() && a.read("small") == "small");
    assert_eq!(result, Err(Error::Disk(ErrorKind::StorageFull)));
    let status = a.status();
    assert_eq!((status.problems.len(), status.problems[0].file.as_str(), status.problems[0].code.as_str()), (1, "30 MB", "disk"));
    assert!(status.copies_dropped.is_some() && a.hidden().is_empty());
    // Sending goes on.
    a.write("from here", "x");
    a.sync_with(Answer::None).unwrap_err();
    a.write("signal", "take it away");
    let _ = a.sync_with(Answer::None);
    assert_eq!((a.sync_with(Answer::None).unwrap().problems, a.status().problems, a.sync()), (vec![], vec![], Report::default()));
    println!("child: well done");
    std::mem::forget(a);
}

#[test]
fn a_disk_that_is_nearly_full() {
    let (data, a) = start(&["signal"]);
    fs::create_dir_all(a.base.join("small")).unwrap();
    // The server answers what the child writes into "signal".
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (over, watched) = (stop.clone(), data.clone());
    let watcher = std::thread::spawn(move || {
        let mut last = Vec::new();
        while !over.load(Ordering::Relaxed) {
            let mut data = watched.lock().unwrap();
            if let Some(Thing::File(_, now)) = data.things.get("signal").cloned()
                && now != last
            {
                match now.as_slice() {
                    b"large" => {
                        data.put("17 MB", &vec![b'x'; 17 << 20]);
                        data.put("30 MB", &vec![b'x'; 30 << 20]);
                        data.put("small", b"small");
                    }
                    b"take it away" => data.remove("30 MB"),
                    _ if now.starts_with(b"change") => data.put("changing", &vec![b't'; 2 << 20]),
                    _ => {}
                }
                last = now;
            }
            drop(data);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    });
    let mut s = std::process::Command::new("unshare");
    s.args(["-rm", "sh", "-c", "mount -t tmpfs -o size=20m tmpfs \"$0\" && exec \"$1\" --exact child_on_a_small_disk --nocapture"]);
    s.arg(a.base.join("small")).arg(std::env::current_exe().unwrap());
    s.env("FILES_SMALL_DISK", a.base.join("small")).env("FILES_ADDRESS", &a.remote);
    let out = s.output();
    stop.store(true, Ordering::Relaxed);
    watcher.join().unwrap();
    let out = out.unwrap();
    let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    // Some systems let nobody but root mount anything.
    if said.contains("unshare") || said.contains("mount:") {
        println!("not tried: {said}");
        return;
    }
    assert!(said.contains("child: well done"), "{said}");
    let data = data.lock().unwrap();
    assert!(data.things.contains_key("from here"));
    assert!(!data.log.contains(&"GET 30 MB".to_owned()), "asked for in vain");
}

/// A version the server was never seen to have is marked: when room is
/// needed it does not go.
#[test]
fn a_version_only_this_computer_had() {
    let (data, a) = start(&["x", "y"]);
    a.sync();
    a.write("x", "mine");
    a.sync();
    data.lock().unwrap().put("x", b"theirs");
    data.lock().unwrap().put("y", b"theirs");
    a.sync();
    let marked: Vec<(String, bool)> = replaced_files(&a.state()).unwrap().into_iter().map(|r| (fs::read_to_string(&r.copy).unwrap(), r.copy.parent().unwrap().to_str().unwrap().ends_with("-mine"))).collect();
    assert_eq!(marked.iter().filter(|m| m.1).map(|m| m.0.as_str()).collect::<Vec<_>>(), ["mine"], "{marked:?}");
}

/// A Nextcloud, and a computer that sends pieces of 1,000 bytes.
fn with_pieces(files: &[&str]) -> (Shared, Computer) {
    let (data, mut a) = start(files);
    data.lock().unwrap().pieces = true;
    a.remote = a.remote.replace("/files/", "/dav/files/anna/");
    let options = Options { allow_plain_http_to_this_computer: true, piece: 1000, ..Options::default() };
    a.client = Client::new(&a.remote, "anna", &Secret::new("only-for-the-testbed"), options).unwrap();
    a.sync();
    (data, a)
}

fn large(size: usize, start: u32) -> String {
    (start..).map(|n| format!("{n} ")).flat_map(|s| s.chars().collect::<Vec<_>>()).take(size).collect()
}

fn log_of(data: &Shared, what: &str) -> Vec<String> {
    std::mem::take(&mut data.lock().unwrap().log).into_iter().filter(|l| l.contains(what)).collect()
}

#[test]
fn a_large_file_goes_in_pieces() {
    let (data, a) = with_pieces(&["x/small", "k1", "k2"]);
    for (round, size) in [(0, 3500), (1, 3000), (2, 1001)] {
        a.write("x/large", &large(size, round));
        a.write("x/small", &large(1000, round));
        data.lock().unwrap().log.clear();
        assert_eq!(a.sync().sent, ["x/large", "x/small"]);
        assert_eq!(log_of(&data, "PUT").len(), size.div_ceil(1000) + 1);
        quiet(&data, &a);
        assert!(data.lock().unwrap().sessions.is_empty());
    }
}

/// The connection breaks at every request in turn. What arrived is not sent
/// again.
#[test]
fn sending_goes_on_where_it_stopped() {
    let mut most = 0;
    for after in 1..12 {
        let (data, a) = with_pieces(&["x"]);
        a.write("large", &large(4500, 7));
        data.lock().unwrap().log.clear();
        data.lock().unwrap().requests_left = Some(after);
        let broke = a.sync_with(Answer::None).is_err();
        data.lock().unwrap().requests_left = None;
        a.sync();
        quiet(&data, &a);
        assert_eq!(a.read("large"), large(4500, 7));
        let sent = log_of(&data, "PUT piece").len();
        assert_eq!(sent, 5, "after {after}");
        most += usize::from(broke);
        // It is known by its true contents: the same again is no change.
        a.write("large", &large(4500, 7));
        assert_eq!(a.sync(), Report::default());
        assert!(a.kept("conflicts").is_empty());
    }
    assert!(most > 7);
}

#[test]
fn a_large_file_that_changes_while_it_is_sent() {
    // Here: nothing of the mixture arrives.
    let (data, a) = with_pieces(&["x"]);
    a.write("large", &large(4500, 1));
    let file = a.file("large");
    data.lock().unwrap().hook = Some(("PUT piece 00003".into(), Box::new(move |_| fs::write(file, large(4500, 5000)).unwrap())));
    let report = a.sync();
    assert_eq!(report.problems, [Problem { file: "large".into(), reason: ProblemReason::ChangedMeanwhile }]);
    assert!(!data.lock().unwrap().things.contains_key("large"));
    a.sync();
    quiet(&data, &a);
    assert_eq!(a.read("large"), large(4500, 5000));
    // Between two runs: the old pieces are not used.
    a.write("large", &large(4500, 9000));
    data.lock().unwrap().requests_left = Some(5);
    assert!(a.sync_with(Answer::None).is_err());
    data.lock().unwrap().requests_left = None;
    a.write("large", &large(4500, 20000));
    a.sync();
    quiet(&data, &a);
    // There: ours becomes a conflict.
    a.write("large", &large(4500, 30000));
    data.lock().unwrap().hook = Some(("MOVE piece".into(), Box::new(|d| d.put("large", b"quicker"))));
    a.sync();
    a.sync();
    quiet(&data, &a);
    assert_eq!((a.read("large"), a.kept("conflicts")["large"].len()), ("quicker".into(), 4500));
}

/// A piece of which only a part arrived is sent once more, and pieces do
/// not take the room of a server that is full.
#[test]
fn half_a_piece_and_a_full_server() {
    let (data, a) = with_pieces(&["x"]);
    a.write("large", &large(4500, 1));
    data.lock().unwrap().hook = Some(("PUT piece 00004".into(), Box::new(|d| d.requests_left = Some(0))));
    assert!(a.sync_with(Answer::None).is_err());
    data.lock().unwrap().requests_left = None;
    data.lock().unwrap().sessions.values_mut().next().unwrap().get_mut("00002").unwrap().truncate(10);
    a.sync();
    quiet(&data, &a);
    a.write("large", &large(6000, 50));
    data.lock().unwrap().quota = Some(3000);
    assert_eq!(a.sync_with(Answer::None), Err(Error::ServerFull));
    assert!(data.lock().unwrap().sessions.is_empty());
}

#[test]
fn a_server_without_pieces() {
    let (plain, mut b) = start(&["x"]);
    b.client = Client::new(&b.remote, "anna", &Secret::new("only-for-the-testbed"), Options { allow_plain_http_to_this_computer: true, piece: 1000, ..Options::default() }).unwrap();
    b.write("large", &large(4500, 1));
    b.sync();
    quiet(&plain, &b);
    let (data, a) = with_pieces(&["x"]);
    data.lock().unwrap().no_uploads = true;
    a.write("large", &large(4500, 1));
    a.sync();
    quiet(&data, &a);
}

#[test]
fn getting_goes_on_where_it_stopped() {
    for (case, asks) in [("the same", "from 2500"), ("changed", ""), ("no ranges", ""), ("wrong part", ""), ("short file", ""), ("longer", "from 2500")] {
        let (data, a) = with_pieces(&["x/a"]);
        data.lock().unwrap().put("x/large", large(6000, 1).as_bytes());
        data.lock().unwrap().cuts = Some((2500, 1));
        data.lock().unwrap().log.clear();
        assert!(matches!(a.sync_with(Answer::None), Err(Error::Unreachable { .. })));
        let [part] = &a.hidden()[..] else { panic!("{:?}", a.hidden()) };
        assert_eq!(fs::metadata(a.file(part)).unwrap().len(), 2500);
        let mut to = large(6000, 1);
        match case {
            "changed" => {
                to = large(6000, 100);
                data.lock().unwrap().put("x/large", to.as_bytes());
            }
            "no ranges" => data.lock().unwrap().no_ranges = true,
            "wrong part" => data.lock().unwrap().wrong_range = true,
            // As when the power went before all of it was safe.
            "longer" => fs::write(a.file(part), large(2500, 1) + "never safe").unwrap(),
            "short file" => fs::write(a.file(part), "short").unwrap(),
            _ => {}
        }
        a.sync();
        assert_eq!(a.read("x/large"), to, "{case}");
        assert_eq!(log_of(&data, "from").concat(), asks, "{case}");
        quiet(&data, &a);
    }
    // Broken again and again.
    let (data, a) = with_pieces(&["x"]);
    data.lock().unwrap().put("large", large(9000, 1).as_bytes());
    data.lock().unwrap().cuts = Some((2000, 4));
    for _ in 0..4 {
        assert!(a.sync_with(Answer::None).is_err());
    }
    a.sync();
    assert_eq!(log_of(&data, "from"), ["from 2000", "from 4000", "from 6000", "from 8000"]);
    quiet(&data, &a);
    // Not wanted any more: no half stays.
    data.lock().unwrap().put("other", large(9000, 1).as_bytes());
    data.lock().unwrap().cuts = Some((2000, 1));
    assert!(a.sync_with(Answer::None).is_err());
    data.lock().unwrap().remove("other");
    a.sync();
    quiet(&data, &a);
}

/// How long many small files take:
/// `cargo test --release --features files --test files -- --ignored --nocapture how_long`.
#[test]
#[ignore = "measures only"]
fn how_long() {
    let count: usize = std::env::var("HEWN_SYNC_ITEMS").map_or(2000, |s| s.parse().unwrap());
    let names: Vec<String> = (0..count).map(|i| format!("{}/{}/{i}.txt", i % 10, i % 100)).collect();
    let (data, a) = start(&names.iter().map(String::as_str).collect::<Vec<_>>());
    let time = |what: &str| {
        let start = std::time::Instant::now();
        a.agree().unwrap();
        println!("{what}: {:.1} s, {:.2} ms for each", start.elapsed().as_secs_f32(), start.elapsed().as_secs_f32() * 1000.0 / count as f32);
    };
    time("all new");
    time("nothing to do");
    names.iter().for_each(|name| data.lock().unwrap().put(name, b"changed there"));
    time("all changed there");
    names.iter().for_each(|name| a.write(name, "changed here"));
    time("all changed here");
    (0..10).for_each(|i| fs::rename(a.file(&i.to_string()), a.file(&format!("moved {i}"))).unwrap());
    time("ten folders renamed here");
    names.iter().for_each(|name| fs::remove_file(a.file(&format!("moved {name}"))).unwrap());
    time("all removed here");
}

/// In a folder that may only be read, what is removed here comes back.
#[test]
fn a_removal_that_is_not_allowed() {
    let (data, a) = start(&["x/a", "x/b/c", "y1", "y2", "y3", "y4", "y5", "y6", "y7"]);
    data.lock().unwrap().folder("x/empty");
    a.sync();
    a.sync();
    data.lock().unwrap().refuses = Some(("DELETE x".into(), 403));
    fs::remove_dir_all(a.file("x")).unwrap();
    let report = a.agree().unwrap();
    assert_eq!((report.received.len(), report.problems.len(), report.removed_there.len()), (2, 0, 0));
    quiet(&data, &a);
    assert!(a.file("x/empty").is_dir());
}

/// Written anew while it is on its way: the new contents follow, although
/// the size is the same.
#[test]
fn edited_while_it_is_sent() {
    let (data, a) = start(&["x"]);
    a.sync();
    a.write("x", "one");
    let file = a.file("x");
    data.lock().unwrap().hook = Some(("PUT x".into(), Box::new(move |_| fs::write(file, "two").unwrap())));
    a.sync();
    a.sync();
    assert_eq!(data.lock().unwrap().all()["x"].as_deref(), Some(&b"two"[..]));
    quiet(&data, &a);
}

/// A file is exchanged for a link after it was looked at: what the link
/// points to is not sent.
#[test]
fn nothing_is_sent_through_a_link() {
    let (data, a) = start(&["y"]);
    a.sync();
    let secret = a.base.join("secret");
    fs::write(&secret, "not to be sent").unwrap();
    a.write("a first", "1");
    a.write("b second", "2");
    let file = a.file("b second");
    data.lock().unwrap().hook = Some(("PUT a first".into(), Box::new(move |_| {
        fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(secret, file).unwrap();
    })));
    a.sync();
    a.sync();
    assert!(!data.lock().unwrap().all().values().flatten().any(|c| c == b"not to be sent"));
}

/// Many programs save by removing a file and writing it anew. If a sync
/// looks in between, the file is not removed on the server.
#[test]
fn a_file_that_is_back_in_a_moment() {
    let (data, a) = start(&["x", "y1", "y2", "y3", "y4", "y5"]);
    a.sync();
    fs::remove_file(a.file("x")).unwrap();
    let file = a.file("x");
    data.lock().unwrap().hook = Some(("PROPFIND ".into(), Box::new(move |_| fs::write(file, "saved").unwrap())));
    let report = a.sync();
    assert_eq!((report.removed_there.len(), data.lock().unwrap().log.iter().filter(|l| l.starts_with("DELETE")).count()), (0, 0));
    a.sync();
    quiet(&data, &a);
    assert_eq!(a.read("x"), "saved");
}

/// "Put them back" is for all that are missing by now, and for this time.
#[test]
fn an_answer_is_for_now() {
    let names = ["a", "b", "c", "d", "e", "f", "g", "h"];
    let (data, a) = start(&names);
    a.sync();
    a.sync();
    names[..5].iter().for_each(|n| data.lock().unwrap().remove(n));
    assert!(a.sync_with(Answer::None).is_err());
    names[5..6].iter().for_each(|n| data.lock().unwrap().remove(n));
    a.sync_with(Answer::Restore { side: HERE }).unwrap();
    quiet(&data, &a);
    assert_eq!(a.all().len(), 8);
    // Later one of them is removed like any other.
    data.lock().unwrap().remove("a");
    assert_eq!(a.sync().removed_here, ["a"]);
    fs::remove_file(a.file("e")).unwrap();
    assert_eq!(a.sync().removed_there, ["e"]);
    quiet(&data, &a);
    // And a yes to a removal is not one to the next.
    names[1..4].iter().for_each(|n| data.lock().unwrap().remove(n));
    a.agree().unwrap();
    names[5..8].iter().for_each(|n| data.lock().unwrap().remove(n));
    assert!(a.sync_with(Answer::None).is_err());
}

/// A change the folders' tags do not tell of, as with drives from elsewhere:
/// once a week everything is listed.
#[test]
fn once_a_week_everything_is_listed() {
    use sha2::Digest;
    let (data, a) = start(&["x/y/a", "b"]);
    a.sync();
    a.sync();
    data.lock().unwrap().things.insert("x/y/a".into(), Thing::File(100_000, b"changed without a word".to_vec()));
    assert_eq!(a.sync(), Report::default());
    let line = r#"{"is":1,"note":"whole_list"}"#;
    let mark: String = sha2::Sha256::digest(line).iter().take(8).map(|b| format!("{b:02x}")).collect();
    let mut state = fs::OpenOptions::new().append(true).open(a.state()).unwrap();
    writeln!(state, "{mark} {line}").unwrap();
    assert_eq!(a.sync().received, ["x/y/a"]);
    quiet(&data, &a);
}

/// A folder that is synced too, but is another one, such as on another
/// drive: with as many syncs behind it as ours.
#[test]
fn another_synced_folder_in_its_place() {
    let (data, a) = start(&["x", "y", "z"]);
    let b = Computer::new(&a.remote);
    a.sync();
    b.sync();
    b.write("x", "of the other one");
    fs::rename(a.folder(), a.base.join("away")).unwrap();
    fs::rename(b.folder(), a.folder()).unwrap();
    assert_eq!(a.sync_with(Answer::None), Err(Error::OtherFolder));
    assert_eq!(data.lock().unwrap().all()["x"].as_deref(), Some(&b"first x"[..]));
}

/// What the server may not have stays here when syncing is stopped: sent but
/// not seen there yet, and missing there while a question is open.
#[test]
fn what_the_server_may_not_have_stays_when_stopping() {
    let names = ["a", "b", "c", "d", "e", "f", "g"];
    let (data, a) = start(&names);
    a.sync();
    a.write("new", "sent a moment ago");
    a.sync();
    names[..5].iter().for_each(|n| data.lock().unwrap().remove(n));
    assert!(a.sync_with(Answer::None).is_err());
    let left = stop_syncing(&a.folder(), &a.state(), false).unwrap();
    // The new one too: that run ended with the question.
    assert_eq!(left, ["a", "b", "c", "d", "e", "new"]);

    let (_data, a) = start(&names);
    a.sync();
    a.write("new", "sent a moment ago");
    a.sync();
    assert_eq!(stop_syncing(&a.folder(), &a.state(), false).unwrap(), ["new"]);
    assert_eq!(a.read("new"), "sent a moment ago");
}

/// A server that says "changed" each time: the run ends and says so.
#[test]
fn a_server_that_never_agrees() {
    let (data, a) = start(&["x"]);
    a.sync();
    a.write("x", "mine");
    data.lock().unwrap().refuses = Some(("PUT x".into(), 412));
    assert_eq!(a.sync().problems, [Problem { file: "x".into(), reason: ProblemReason::ChangedMeanwhile }]);
    data.lock().unwrap().refuses = None;
    a.sync();
    quiet(&data, &a);
}

// Found by the first independent review.

/// After a break the names of half files are used twice in one folder.
#[test]
fn two_large_files_after_a_break() {
    let (data, a) = with_pieces(&["x"]);
    data.lock().unwrap().put("a", large(6000, 1).as_bytes());
    data.lock().unwrap().put("b", large(5000, 9000).as_bytes());
    let before = data.lock().unwrap().all();
    data.lock().unwrap().cuts = Some((2500, 1));
    println!("first: {:?}", a.sync_with(Answer::None));
    data.lock().unwrap().log.clear();
    println!("second: {:?}", a.sync_with(Answer::None));
    println!("log {:?}", data.lock().unwrap().log);
    println!("third: {:?}", a.sync_with(Answer::None));
    println!("conflicts {:?} replaced {:?}", a.kept("conflicts").keys(), a.kept("replaced").keys());
    let now = data.lock().unwrap().all();
    for name in ["a", "b"] {
        println!("{name}: server {} here {}", now[name] == before[name], fs::read(a.file(name)).unwrap() == before[name].clone().unwrap());
    }
    assert!(now == before, "the server's files changed though nobody changed anything");
}

/// The same, but the new one comes before the one that is resumed.
#[test]
fn a_new_file_before_the_resumed_one() {
    let (data, a) = with_pieces(&["x"]);
    data.lock().unwrap().put("m", large(6000, 1).as_bytes());
    data.lock().unwrap().cuts = Some((2500, 1));
    println!("first: {:?}", a.sync_with(Answer::None));
    data.lock().unwrap().put("a", large(5000, 9000).as_bytes());
    let second = a.sync();
    assert_eq!((second.received.len(), second.problems), (2, vec![]));
    println!("third: {:?}", a.sync_with(Answer::None));
    let there = data.lock().unwrap().all();
    assert_eq!(a.read("a"), large(5000, 9000), "a is wrong here");
    assert_eq!(a.read("m"), large(6000, 1), "m is wrong here");
    assert_eq!(there["a"].as_deref(), Some(large(5000, 9000).as_bytes()), "a is wrong there");
}

/// The server cannot look at one file for a moment.
#[test]
fn a_file_the_server_cannot_look_at() {
    let (data, a) = start(&["x/a", "x/b", "x/c", "x/d", "x/e", "x/f"]);
    a.sync();
    a.sync();
    data.lock().unwrap().touch("x/a");
    data.lock().unwrap().broken = Some("x/a".into());
    println!("{:?}", a.sync());
    println!("{:?}", a.sync());
    let gone = !a.file("x/a").exists();
    data.lock().unwrap().broken = None;
    println!("healed: {:?}", a.sync());
    println!("removed at first: {gone}; there after it healed: {}", a.file("x/a").exists());
    assert!(!gone);
    quiet(&data, &a);
}

/// A server that gives no tag for what is sent (Apache): one edit after
/// another, with a sync after each.
#[test]
fn two_edits_and_no_tags() {
    let (data, a) = start(&["note", "k"]);
    data.lock().unwrap().plain = true;
    data.lock().unwrap().no_tag = true;
    a.sync();
    a.write("note", "one");
    println!("{:?}", a.sync());
    a.write("note", "one two");
    println!("{:?}", a.sync());
    println!("here {:?} there {:?} conflicts {:?}", a.read("note"), data.lock().unwrap().all()["note"].as_ref().map(|b| String::from_utf8_lossy(b).into_owned()), a.kept("conflicts"));
    assert_eq!(a.read("note"), "one two", "the older version is over the newer one");
    a.sync();
    quiet(&data, &a);
    assert!(a.kept("conflicts").is_empty());
}

/// Renamed here to what the server refuses.
#[test]
fn renamed_to_a_name_the_server_refuses() {
    let (data, a) = start(&["thesis", "k1", "k2", "k3", "k4"]);
    a.sync();
    a.sync();
    data.lock().unwrap().bad_name = Some("\\");
    fs::rename(a.file("thesis"), a.file("the\\sis")).unwrap();
    println!("{:?}", a.sync());
    let there = data.lock().unwrap().all();
    println!("{:?}", there.keys());
    assert!(there.contains_key("thesis"), "its only copy on the server is gone");
    // With another name it goes on.
    a.sync();
    fs::rename(a.file("the\\sis"), a.file("the sis")).unwrap();
    a.sync();
    quiet(&data, &a);
    assert!(data.lock().unwrap().things.contains_key("the sis") && a.all().len() == 5);
}

/// An edit in place while the old version is being hashed.
#[test]
fn an_edit_while_the_old_version_is_put_away() {
    let (data, a) = start(&["log", "k"]);
    data.lock().unwrap().put("log", &vec![b'x'; 150 << 20]);
    a.sync();
    a.sync();
    data.lock().unwrap().put("log", b"new from there\n");
    let path = a.file("log");
    let t = std::thread::spawn(move || loop {
        if fs::metadata(&path).is_ok_and(|m| m.len() == 15) {
            let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"a line of mine\n").unwrap();
            return;
        }
    });
    println!("{:?}", a.sync());
    t.join().unwrap();
    println!("{:?}", a.sync());
    println!("{:?}", a.sync());
    let there = data.lock().unwrap().all()["log"].clone().unwrap();
    println!("here {:?} there {:?}", a.read("log"), String::from_utf8_lossy(&there));
    assert_eq!(a.read("log").as_bytes(), there, "an edit that is never seen");
}

/// Is a new folder made to last before the state knows it?
#[test]
#[ignore = "needs strace"]
fn made_folders_last() {
    let (data, a) = start(&["k"]);
    a.sync();
    data.lock().unwrap().folder("new");
    data.lock().unwrap().put("new/f", b"x");
    let trace = a.base.join("trace");
    let out = std::process::Command::new("strace").args(["-f", "-y", "-o"]).arg(&trace).args(["-e", "trace=mkdirat,fsync"]).arg(std::env::current_exe().unwrap()).args(["--exact", "child", "--nocapture"]).env("FILES_BASE", &a.base).env("FILES_ADDRESS", &a.remote).output().unwrap();
    println!("{}", String::from_utf8_lossy(&out.stdout));
    let trace = fs::read_to_string(trace).unwrap();
    let lines: Vec<&str> = trace.lines().filter(|l| l.contains("mkdirat") || l.contains("fsync")).collect();
    println!("{}", lines.join("\n"));
    let made = lines.iter().position(|l| l.contains("mkdirat") && l.contains("\"new\"")).unwrap();
    let top = format!("{}>", a.folder().display());
    assert!(lines[made..].iter().any(|l| l.contains("fsync") && l.contains(&top)), "the folder it was made in is never made safe");
    // Every file that came was safe before it got its name.
    assert!(lines[made..].iter().any(|l| l.contains("fsync") && l.contains(".part>")), "contents are never made safe");
}

/// As the first, with the sizes and settings a program really uses.
#[test]
fn two_large_files_with_the_usual_settings() {
    let (data, mut a) = with_pieces(&["x"]);
    a.client = Client::new(&a.remote, "anna", &Secret::new("only-for-the-testbed"), Options { allow_plain_http_to_this_computer: true, ..Options::default() }).unwrap();
    data.lock().unwrap().put("film 1", &vec![b'1'; 30 << 20]);
    data.lock().unwrap().put("film 2", &vec![b'2'; 12 << 20]);
    data.lock().unwrap().cuts = Some((15 << 20, 1));
    println!("first: {:?}", a.sync_with(Answer::None));
    println!("second: {:?}", a.sync_with(Answer::None));
    let there = data.lock().unwrap().all()["film 1"].clone().unwrap();
    println!("film 1 on the server: {} MB of {:?}; kept here {:?} {:?} {:?}", there.len() >> 20, there[0] as char, a.kept("conflicts").len(), a.kept("replaced").len(), a.kept("removed").len());
    assert_eq!((there.len() >> 20, there[0]), (30, b'1'));
}

/// A folder becomes a link to an empty place while a large file is read.
#[test]
fn a_folder_exchanged_for_a_link_while_looking() {
    let (data, a) = start(&["x/a", "x/b", "k1", "k2", "k3", "k4", "k5", "k6", "k7", "k8", "k9"]);
    a.sync();
    a.sync();
    fs::write(a.file("large"), vec![b'x'; 200 << 20]).unwrap();
    let (folder, base) = (a.folder(), a.base.clone());
    let t = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(400));
        fs::create_dir(base.join("outside")).unwrap();
        fs::write(base.join("outside/secret"), "private").unwrap();
        fs::rename(folder.join("x"), base.join("moved away")).unwrap();
        std::os::unix::fs::symlink(base.join("outside"), folder.join("x")).unwrap();
    });
    println!("{:?}", a.sync_with(Answer::None));
    t.join().unwrap();
    let there = data.lock().unwrap().all();
    println!("{:?}", there.keys());
    assert!(!there.contains_key("x/secret"), "sent from outside");
    assert!(there.contains_key("x/a"), "removed there");
}

/// How many files and folders of this test are open.
fn open_in(base: &Path) -> usize {
    fs::read_dir("/proc/self/fd").unwrap().flatten().filter(|e| fs::read_link(e.path()).is_ok_and(|to| to.starts_with(base))).count()
}

/// How many folders are open at once.
#[test]
fn open_folders() {
    let mut names = Vec::new();
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    for i in 0..1500 {
        x ^= x << 13; x ^= x >> 7; x ^= x << 17;
        (0..1 + x % 3).for_each(|n| names.push(format!("d{i}/{n}")));
    }
    let (_data, a) = start(&names.iter().map(String::as_str).collect::<Vec<_>>());
    let over = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (stop, base) = (over.clone(), a.base.clone());
    let t = std::thread::spawn(move || {
        let mut most = 0;
        while !stop.load(Ordering::Relaxed) {
            most = most.max(open_in(&base));
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        most
    });
    let report = a.sync_with(Answer::None);
    over.store(true, Ordering::Relaxed);
    let most = t.join().unwrap();
    assert!(most < 400 && report.is_ok(), "{most} open");
}

/// Two computers at random, with large files in pieces, broken transfers,
/// and (every other seed) a plain server that gives no tags.
#[test]
fn at_random_with_large_files() {
    let number = |what: &str, or: u64| std::env::var(what).map_or(or, |s| s.parse().unwrap());
    let first = number("HEWN_SYNC_FIRST_SEED", 1);
    for seed in first..first + number("HEWN_SYNC_SEEDS", 30) {
        let mut x: u64 = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = |n: usize| {
            x ^= x << 13; x ^= x >> 7; x ^= x << 17;
            (x % n as u64) as usize
        };
        let (data, a) = with_pieces(&["p", "q/p", "q/q/r", "r/r"]);
        let mut b = Computer::new(&a.remote);
        b.client = Client::new(&a.remote, "anna", &Secret::new("only-for-the-testbed"), Options { allow_plain_http_to_this_computer: true, piece: 1000, ..Options::default() }).unwrap();
        if seed % 2 == 0 {
            let mut d = data.lock().unwrap();
            (d.plain, d.no_tag, d.no_uploads) = (true, true, true);
        }
        b.sync();
        let mut live: BTreeSet<String> = BTreeSet::new();
        let mut log = Vec::new();
        let short = |t: &str| format!("{}..{}", t.split(' ').next().unwrap(), t.len());
        for step in 0..60 {
            let c = if next(2) == 0 { &a } else { &b };
            let folders: Vec<String> = std::iter::once(String::new()).chain(c.all().into_iter().filter(|(_, t)| t.is_none()).map(|(p, _)| format!("{p}/"))).collect();
            let path = format!("{}{}", folders[next(folders.len())], ["p", "q", "r", "s"][next(4)]);
            let what = next(10);
            log.push(format!("{step}: {} {what} {path}", if std::ptr::eq(c, &a) { "a" } else { "b" }));
            let gone = |live: &mut BTreeSet<String>| {
                let inner = format!("{path}/");
                for (p, t) in c.all() {
                    if p == path || p.starts_with(&inner) {
                        t.map(|t| live.remove(std::str::from_utf8(&t).unwrap()));
                    }
                }
                let _ = fs::remove_file(c.file(&path));
                let _ = fs::remove_dir_all(c.file(&path));
            };
            match what {
                0..=3 => {
                    gone(&mut live);
                    let text = format!("{seed}-{step} {}", large([10, 1500, 3500, 6000][next(4)], step as u32));
                    c.write(&path, &text);
                    live.insert(text);
                }
                4 => gone(&mut live),
                5 => {
                    let to = c.file(["p", "q", "r", "s"][next(4)]);
                    if !to.exists() { let _ = fs::rename(c.file(&path), to); }
                }
                _ => {
                    {
                        let mut d = data.lock().unwrap();
                        d.requests_left = (next(5) == 0).then(|| next(12) as u32);
                        d.cuts = (next(2) == 0).then(|| (1200 + next(3000), 1));
                        d.loses_answer = next(12) == 0;
                    }
                    log.push(format!("   {:?}", c.agree()));
                    let mut d = data.lock().unwrap();
                    (d.requests_left, d.cuts, d.loses_answer) = (None, None, false);
                }
            }
            let everything: BTreeSet<String> = [&a, &b].iter().flat_map(|c| c.all().into_values().flatten().map(|t| String::from_utf8(t).unwrap()).chain(["conflicts", "removed", "replaced"].iter().flat_map(|k| walk(&c.base.join(format!("state/files.{k}"))).into_values().flatten().map(|t| String::from_utf8(t).unwrap()))).collect::<Vec<_>>()).chain(data.lock().unwrap().all().into_values().flatten().map(|t| String::from_utf8(t).unwrap())).collect();
            let lost: Vec<String> = live.iter().filter(|t| !everything.contains(*t)).map(|t| short(t)).collect();
            assert!(lost.is_empty(), "seed {seed}: lost {lost:?}\n{}", log.join("\n"));
        }
        for _ in 0..4 { for c in [&a, &b] { log.push(format!("end {:?}", c.agree())); } }
        assert!(a.all() == b.all(), "seed {seed}: differ\n{}", log.join("\n"));
        assert!(a.all() == data.lock().unwrap().all(), "seed {seed}: server differs\n{}", log.join("\n"));
        assert_eq!((a.agree(), b.agree()), (Ok(Report::default()), Ok(Report::default())), "seed {seed}\n{}", log.join("\n"));
    }
}

/// A half file in a folder that is removed on the server.
#[test]
fn a_half_file_in_a_folder_that_goes() {
    let (data, a) = with_pieces(&["x/small", "k1", "k2", "k3", "k4"]);
    data.lock().unwrap().put("x/large", large(6000, 1).as_bytes());
    data.lock().unwrap().cuts = Some((2500, 1));
    println!("{:?}", a.sync_with(Answer::None));
    data.lock().unwrap().remove("x");
    for _ in 0..4 { println!("{:?} {:?}", a.sync_with(Answer::None), a.hidden()); }
    assert_eq!(a.sync_with(Answer::None), Ok(Report::default()));
}

/// A folder removed here, with a file of the moment in it there.
#[test]
fn a_file_of_the_moment_there() {
    let (data, a) = start(&["x/a", "k1", "k2", "k3", "k4"]);
    a.sync();
    data.lock().unwrap().put("x/film.part", b"half");
    a.sync();
    fs::remove_dir_all(a.file("x")).unwrap();
    for _ in 0..3 { println!("{:?}", a.sync_with(Answer::None)); }
    data.lock().unwrap().log.clear();
    let _ = a.sync();
    let requests = data.lock().unwrap().log.len();
    assert!(requests < 6, "{requests} requests in each sync");
    // It is said, and the folder stays there.
    assert_eq!(a.sync().problems, [Problem { file: "x".into(), reason: ProblemReason::NotEmpty }]);
    data.lock().unwrap().remove("x/film.part");
    a.sync();
    quiet(&data, &a);
}

/// A program has a file open and adds to it. Nobody else changed anything;
/// the server only gives no tag for what is sent (Apache).
#[test]
fn a_file_that_stays_open() {
    let (data, a) = start(&["k"]);
    data.lock().unwrap().plain = true;
    data.lock().unwrap().no_tag = true;
    a.sync();
    a.write("log", "one\n");
    let mut open = fs::OpenOptions::new().append(true).open(a.file("log")).unwrap();
    println!("{:?}", a.sync());
    println!("{:?}", a.sync());
    open.write_all(b"two\n").unwrap();
    println!("{:?}", a.sync());
    println!("here {:?} kept {:?} {:?}", a.read("log"), a.kept("replaced"), a.kept("conflicts"));
    assert_eq!(a.read("log"), "one\ntwo\n");
}

/// A folder of a mount that is away answers 503. The others should go on.
#[test]
fn one_folder_that_is_away() {
    let (data, a) = start(&["mount/a", "y"]);
    a.sync();
    a.sync();
    data.lock().unwrap().put("mount/a", b"changed");
    data.lock().unwrap().refuses = Some(("PROPFIND mount".into(), 503));
    a.write("work", "mine");
    let result = a.sync_with(Answer::None);
    println!("{result:?}");
    assert!(data.lock().unwrap().things.contains_key("work"), "nothing at all is synced");
    data.lock().unwrap().refuses = None;
    assert_eq!(a.sync().received, ["mount/a"]);
    quiet(&data, &a);
}

/// A folder of which only a part was moved there.
#[test]
fn a_server_that_moves_only_a_part() {
    let (data, a) = start(&["x/a", "x/b", "k1", "k2", "k3", "k4", "k5", "k6", "k7", "k8", "k9"]);
    a.sync();
    a.sync();
    // 207: something of it stayed. That is no move.
    data.lock().unwrap().refuses = Some(("MOVE".into(), 207));
    fs::rename(a.file("x"), a.file("y")).unwrap();
    let report = a.sync();
    assert_eq!((report.moved.len(), report.sent.len()), (0, 2));
    data.lock().unwrap().refuses = None;
    quiet(&data, &a);
}

/// Nearly everything has other contents on the server: a question, and both
/// answers work.
#[test]
fn everything_replaced_there() {
    for keep_mine in [false, true] {
        let names: Vec<String> = (0..30).map(|i| format!("f{i}")).collect();
        let (data, a) = start(&names.iter().map(String::as_str).collect::<Vec<_>>());
        a.sync();
        a.sync();
        names[..25].iter().for_each(|n| data.lock().unwrap().put(n, b"another account's"));
        assert_eq!(a.sync_with(Answer::None), Err(Error::ManyRemovals { side: HERE, removed: 25, total: 30 }));
        assert_eq!((a.read("f3").as_str(), a.status().question.unwrap().removed), ("first f3", 25));
        let answer = if keep_mine { Answer::Restore { side: HERE } } else { Answer::Remove { side: HERE } };
        // It holds over a failed run.
        data.lock().unwrap().requests_left = Some(1);
        assert!(a.sync_with(answer).is_err());
        data.lock().unwrap().requests_left = None;
        a.sync();
        assert_eq!(a.read("f3"), if keep_mine { "first f3" } else { "another account's" });
        quiet(&data, &a);
        // One more is like any other.
        data.lock().unwrap().put("f1", b"one");
        assert_eq!(a.sync().received, ["f1"]);
    }
    // Fewer, or few in all, are no question.
    let (data, a) = start(&["a", "b", "c", "d"]);
    a.sync();
    ["a", "b", "c", "d"].iter().for_each(|n| data.lock().unwrap().put(n, b"new"));
    assert_eq!(a.sync().received.len(), 4);
}

/// Letters with accents as two signs, on a server that stores them as one.
#[test]
fn accents_as_two_signs() {
    let (data, a) = start(&["k"]);
    data.lock().unwrap().composes = true;
    a.sync();
    a.write("Cafe\u{301}/menu\u{301}", "mine");
    a.write("Cafe\u{301}/vide\u{301}/x", "mine");
    data.lock().unwrap().put("th\u{e9}", b"theirs");
    a.write("th\u{e9}", "theirs");
    (0..3).for_each(|_| drop(a.sync()));
    quiet(&data, &a);
    assert!(a.file("Caf\u{e9}/vid\u{e9}/x").exists());
    a.write("Caf\u{e9}/menu\u{301}", "mine, edited");
    a.sync();
    quiet(&data, &a);
    // Both ways to write it, side by side: one can not be there, and is said.
    a.write("the\u{301}", "other");
    let report = a.sync();
    assert_eq!(report.problems, [Problem { file: "the\u{301}".into(), reason: ProblemReason::UnusableName }]);
    assert_eq!((a.read("th\u{e9}"), a.read("the\u{301}")), ("theirs".into(), "other".into()));
    fs::remove_file(a.file("the\u{301}")).unwrap();
    a.sync();
    quiet(&data, &a);
}

/// Written through a mapping: the time of change does not move again until
/// the page was written to the disk.
#[test]
fn written_through_a_mapping() {
    let (data, a) = start(&["db", "k"]);
    data.lock().unwrap().put("db", &vec![b'0'; 4096]);
    a.sync();
    a.sync();
    let mut p = std::process::Command::new("python3").args(["-I", "-c", "import mmap,sys\nf=open(sys.argv[1],'r+b');m=mmap.mmap(f.fileno(),0)\nfor l in sys.stdin:\n m[0:1]=l[:1].encode();print('ok',flush=True)\nm.flush()"]).arg(a.file("db")).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
    let mut said = BufReader::new(p.stdout.take().unwrap());
    let mut put = p.stdin.take().unwrap();
    let mut set = |c: &str| { put.write_all(c.as_bytes()).unwrap(); let mut l = String::new(); said.read_line(&mut l).unwrap(); };
    set("1\n");
    std::thread::sleep(std::time::Duration::from_millis(200));
    println!("{:?}", a.sync());
    println!("{:?}", a.sync());
    set("2\n");
    drop(put);
    p.wait().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    println!("{:?}", a.sync());
    let there = data.lock().unwrap().all()["db"].clone().unwrap();
    assert_eq!(a.read("db").as_bytes()[0] as char, there[0] as char, "a change that is never seen");
}

/// A folder that may only be read: what was removed or renamed comes back,
/// also several files with the same contents.
#[test]
fn where_nothing_may_be_changed() {
    let names = ["b", "c", "f/g", "f/h", "k1", "k2", "k3", "k4", "k5", "k6"];
    let (data, a) = start(&names);
    names.iter().for_each(|n| data.lock().unwrap().put(n, if n.starts_with("f/") { b"other" } else { b"Ben's" }));
    a.sync();
    a.sync();
    data.lock().unwrap().read_only = true;
    fs::remove_file(a.file("b")).unwrap();
    fs::rename(a.file("c"), a.file("moved")).unwrap();
    fs::rename(a.file("f"), a.file("folder")).unwrap();
    (0..3).for_each(|_| drop(a.sync()));
    assert!(names.iter().all(|n| a.file(n).exists()), "{:?}", a.all().keys());
    let report = a.sync();
    assert_eq!(report.problems.iter().map(|p| (p.file.as_str(), &p.reason)).collect::<Vec<_>>(), ["folder", "moved"].map(|p| (p, &ProblemReason::Server(Error::Forbidden))));
    assert_eq!((report.received, data.lock().unwrap().all().len()), (vec![], 11));
}

/// A name in the list that nobody can use is said and changes nothing.
#[test]
fn an_odd_name_in_the_list() {
    let (data, a) = start(&["a"]);
    a.sync();
    data.lock().unwrap().odd = true;
    let report = a.sync();
    assert_eq!(report, Report { problems: vec![Problem { file: String::new(), reason: ProblemReason::UnusableName }], ..Report::default() });
}

/// Renamed here to a name the server can say nothing about just now.
#[test]
fn renamed_to_what_cannot_be_looked_at() {
    let (data, a) = start(&["a", "k1", "k2", "k3", "k4"]);
    a.sync();
    a.sync();
    data.lock().unwrap().put("b", b"another");
    data.lock().unwrap().broken = Some("b".into());
    fs::rename(a.file("a"), a.file("b")).unwrap();
    data.lock().unwrap().log.clear();
    a.sync();
    assert!(!data.lock().unwrap().log.iter().any(|l| l.starts_with("MOVE") || l.starts_with("PUT")), "{:?}", data.lock().unwrap().log);
    data.lock().unwrap().broken = None;
    (0..3).for_each(|_| drop(a.agree()));
    quiet(&data, &a);
    let all: Vec<String> = a.all().into_values().chain(a.kept("conflicts").into_values().map(|t| Some(t.into_bytes()))).flatten().map(|t| String::from_utf8(t).unwrap()).collect();
    assert!(["first a", "another"].iter().all(|t| all.iter().any(|a| a == t)), "{all:?}");
}

/// When all folders answer "busy", the server itself is.
#[test]
fn a_server_that_is_busy_everywhere() {
    let names: Vec<String> = (0..30).map(|i| format!("m{i}/x")).collect();
    let (data, a) = start(&names.iter().map(String::as_str).collect::<Vec<_>>());
    a.sync();
    a.sync();
    names.iter().for_each(|n| data.lock().unwrap().touch(n));
    data.lock().unwrap().refuses = Some(("PROPFIND m".into(), 503));
    data.lock().unwrap().log.clear();
    assert!(matches!(a.sync_with(Answer::None), Err(Error::Busy { .. })));
    assert!(data.lock().unwrap().log.len() < 15);
    data.lock().unwrap().refuses = None;
    a.sync();
    quiet(&data, &a);
}

/// A half file is exchanged for something else before it gets its place.
#[test]
fn another_file_under_the_name_of_a_half() {
    let (data, a) = start(&["k"]);
    a.sync();
    data.lock().unwrap().put("a", b"right");
    data.lock().unwrap().put("b", b"b");
    let folder = a.folder();
    data.lock().unwrap().hook = Some(("GET b".into(), Box::new(move |_| {
        let half = fs::read_dir(&folder).unwrap().flatten().find(|e| e.file_name().to_string_lossy().ends_with(".part") && fs::read(e.path()).unwrap() == b"right").unwrap().path();
        fs::remove_file(&half).unwrap();
        fs::write(&half, "wrong").unwrap();
    })));
    a.sync();
    assert_eq!((a.read("a").as_str(), a.read("b").as_str()), ("right", "b"));
    a.sync();
    quiet(&data, &a);
}

/// A folder that is open from one move gets another name by the next, and a
/// new one comes under the old name.
#[test]
fn an_open_folder_that_moves() {
    let (data, a) = start(&["x/a", "x/b", "y/c", "k1", "k2", "k3", "k4"]);
    a.sync();
    a.sync();
    {
        let mut d = data.lock().unwrap();
        d.shift("y", "w");
        d.shift("x", "y");
        d.shift("y/a", "z");
        d.folder("x");
        d.put("x/n", b"new");
    }
    let report = a.sync();
    assert_eq!((report.moved.len(), a.read("x/n").as_str(), a.file("y/n").exists()), (3, "new", false));
    a.sync();
    quiet(&data, &a);
}

/// Replaced by something shorter or longer between the list and the
/// download: the same sync gets the new one.
#[test]
fn another_length_at_the_last_moment() {
    for new in ["x", "much longer than it was"] {
        let (data, a) = start(&["k"]);
        a.sync();
        data.lock().unwrap().put("a", b"as listed");
        data.lock().unwrap().hook = Some(("GET a".into(), Box::new(move |d| d.put("a", new.as_bytes()))));
        let report = a.sync();
        assert_eq!((a.read("a").as_str(), report.problems), (new, vec![]));
        quiet(&data, &a);
    }
}

/// `cargo test --features pretend-fat --test files on_fat`: names lead to the
/// entry that differs only in large and small letters.
#[cfg(feature = "pretend-fat")]
mod on_fat {
    use super::*;

    #[test]
    fn two_names_that_differ_in_case() {
        let (data, a) = start(&["Readme.txt", "readme.txt", "x/A/1", "x/a/2", "k1", "k2", "end.", "why?", "k5"]);
        let before = data.lock().unwrap().all();
        for _ in 0..4 {
            let report = a.sync_with(Answer::None).unwrap();
            let names: Vec<&str> = report.problems.iter().map(|p| p.file.as_str()).collect();
            assert_eq!(names, ["end.", "readme.txt", "why?", "x/a"]);
            assert!(report.problems.iter().all(|p| p.reason == ProblemReason::UnusableName));
        }
        assert_eq!(data.lock().unwrap().all(), before);
        assert_eq!((a.read("Readme.txt"), a.read("x/A/1"), a.all().len()), ("first Readme.txt".into(), "first x/A/1".into(), 7));
        // The one that is here goes on being synced; the other may take its
        // place when it is gone.
        a.write("Readme.txt", "edited");
        a.sync();
        assert_eq!(data.lock().unwrap().all()["Readme.txt"].as_deref(), Some(&b"edited"[..]));
        assert_eq!(data.lock().unwrap().all()["readme.txt"].as_deref(), Some(&b"first readme.txt"[..]));
        data.lock().unwrap().remove("Readme.txt");
        for _ in 0..3 {
            a.agree().unwrap();
        }
        assert!(data.lock().unwrap().all().contains_key("readme.txt") && a.read("readme.txt") == "first readme.txt");
    }

    /// Other letters for the same name, on either side, by a server that
    /// numbers its files and by one that does not.
    #[test]
    fn only_the_case_changed() {
        for plain in [false, true] {
            let (data, a) = start(&["readme.txt", "x/1", "k1", "k2", "k3", "k4", "k5"]);
            (data.lock().unwrap().plain, data.lock().unwrap().no_tag) = (plain, plain);
            a.sync();
            a.sync();
            data.lock().unwrap().shift("readme.txt", "Readme.txt");
            data.lock().unwrap().shift("x", "X");
            for _ in 0..3 {
                a.agree().unwrap();
            }
            quiet(&data, &a);
            assert_eq!((a.read("Readme.txt"), a.all().contains_key("X/1"), a.all().len()), ("first readme.txt".into(), true, 8));
            fs::rename(a.file("Readme.txt"), a.file("README.txt")).unwrap();
            fs::rename(a.file("X"), a.file("x")).unwrap();
            for _ in 0..3 {
                a.agree().unwrap();
            }
            quiet(&data, &a);
            assert!(data.lock().unwrap().all().contains_key("README.txt") && a.all().contains_key("x/1"));
        }
    }

    /// The same where the server cannot rename: it is sent anew, and the old
    /// name goes there.
    #[test]
    fn only_the_case_changed_and_no_moves() {
        let (data, a) = start(&["readme.txt", "k1", "k2", "k3", "k4", "k5"]);
        a.sync();
        a.sync();
        data.lock().unwrap().refuses = Some(("MOVE".into(), 403));
        fs::rename(a.file("readme.txt"), a.file("Readme.txt")).unwrap();
        (0..2).for_each(|_| drop(a.agree()));
        let names: Vec<String> = data.lock().unwrap().all().into_keys().filter(|n| n.contains("eadme")).collect();
        assert_eq!((names, a.read("Readme.txt").as_str()), (vec!["Readme.txt".to_owned()], "first readme.txt"));
        quiet(&data, &a);
    }

    /// The first sync, with the same names here in other letters.
    #[test]
    fn there_already_in_other_letters() {
        let (data, a) = start(&["Same", "Other", "Folder/x"]);
        a.write("same", "first Same");
        a.write("other", "mine");
        a.write("folder/y", "mine");
        for _ in 0..3 {
            a.agree().unwrap();
        }
        quiet(&data, &a);
        assert_eq!((a.all().into_keys().collect::<Vec<_>>(), a.kept("conflicts").into_values().collect::<Vec<_>>()), (vec!["Folder".to_owned(), "Folder/x".into(), "Folder/y".into(), "Other".into(), "Same".into()], vec!["mine".to_owned()]));
    }
}

// Found by the second independent review.


fn there(data: &Shared, path: &str) -> Option<String> {
    data.lock().unwrap().all().get(path).cloned().flatten().map(|b| String::from_utf8(b).unwrap())
}

/// As a plain Apache.
fn apache(data: &Shared) {
    let mut d = data.lock().unwrap();
    (d.plain, d.no_tag) = (true, true);
}

/// A folder is synced to Apache for the first time. Nobody else is there.
#[test]
fn the_first_upload_to_apache_is_no_question() {
    let (data, a) = start(&[]);
    apache(&data);
    for i in 0..6 {
        a.write(&format!("f{i}"), &format!("mine {i}"));
    }
    println!("{:?}", a.sync_with(Answer::None));
    assert_eq!(a.sync_with(Answer::None).map(|r| r.problems), Ok(vec![]));
}

/// The same for many files edited at once.
#[test]
fn many_edits_and_apache_are_no_question() {
    let names: Vec<String> = (0..30).map(|i| format!("f{i}")).collect();
    let (data, a) = start(&names.iter().map(String::as_str).collect::<Vec<_>>());
    apache(&data);
    a.sync();
    names[..20].iter().for_each(|n| a.write(n, "edited"));
    a.sync();
    assert_eq!(a.sync_with(Answer::None).map(|r| r.problems), Ok(vec![]));
}

/// "Keep mine" was for the versions of that day. What somebody writes later
/// is not overwritten.
#[test]
fn keep_mine_is_for_once_on_apache() {
    let names: Vec<String> = (0..6).map(|i| format!("f{i}")).collect();
    let (data, a) = start(&names.iter().map(String::as_str).collect::<Vec<_>>());
    apache(&data);
    a.sync();
    names.iter().for_each(|n| data.lock().unwrap().put(n, b"bad"));
    println!("{:?}", a.sync_with(Answer::None));
    println!("{:?}", a.sync_with(Answer::Restore { side: HERE }));
    for n in 0..4 {
        println!("{n} sent {:?}", a.sync_with(Answer::None).map(|r| r.sent.len()));
    }
    data.lock().unwrap().put("f3", b"a new version by somebody else");
    println!("{:?}", a.sync_with(Answer::None));
    println!("here {:?} there {:?} conflicts {:?} replaced {:?}", a.read("f3"), there(&data, "f3"), a.kept("conflicts"), a.kept("replaced"));
    assert_eq!(there(&data, "f3").as_deref(), Some("a new version by somebody else"), "overwritten there, without a copy");
}

/// The same on a Nextcloud, with a lasting problem anywhere.
#[test]
fn keep_mine_is_for_once_beside_a_problem() {
    let names: Vec<String> = (0..8).map(|i| format!("f{i}")).collect();
    let (data, a) = start(&names.iter().map(String::as_str).collect::<Vec<_>>());
    a.sync();
    a.sync();
    data.lock().unwrap().bad_name = Some("\\");
    a.write("a\\b", "the server does not take this name");
    a.sync();
    names.iter().for_each(|n| data.lock().unwrap().put(n, b"bad"));
    println!("{:?}", a.sync_with(Answer::None));
    println!("{:?}", a.sync_with(Answer::Restore { side: HERE }));
    data.lock().unwrap().put("f3", b"a new version by somebody else");
    println!("{:?}", a.sync_with(Answer::None));
    assert_eq!(there(&data, "f3").as_deref(), Some("a new version by somebody else"), "overwritten there, without a copy");
}

/// A server set up anew, with other files that have the old numbers.
#[test]
fn nothing_is_moved_before_the_question() {
    let (data, a) = start(&["a", "b", "c", "d", "e", "f"]);
    a.sync();
    a.sync();
    let before = a.all();
    {
        let mut d = data.lock().unwrap();
        for (old, new) in [("a", "u"), ("b", "v"), ("c", "w"), ("d", "x"), ("e", "y"), ("f", "z")] {
            d.shift(old, new);
            d.put(new, format!("somebody else's {new}").as_bytes());
        }
    }
    let result = a.sync_with(Answer::None);
    println!("{result:?}\n{:?}", a.all().keys());
    assert!(matches!(result, Err(Error::ManyRemovals { .. })));
    assert_eq!(a.all(), before, "files here have other names, before anything was asked");
}

/// The server took a new file and lost it again (a crash, a backup). It was
/// never seen there.
#[test]
fn a_new_file_the_server_lost() {
    use sha2::Digest;
    let (data, a) = start(&["x/a", "x/b", "k1", "k2", "k3", "k4"]);
    a.sync();
    a.sync();
    data.lock().unwrap().forgets = Some("x/new");
    a.write("x/new", "my only one");
    println!("{:?}", a.sync_with(Answer::None));
    data.lock().unwrap().forgets = None;
    println!("{:?}", a.sync_with(Answer::None));
    println!("{:?}", a.sync_with(Answer::None));
    // A week later, or as soon as anything in the folder changes.
    let line = r#"{"is":1,"note":"whole_list"}"#;
    let mark: String = sha2::Sha256::digest(line).iter().take(8).map(|b| format!("{b:02x}")).collect();
    writeln!(fs::OpenOptions::new().append(true).open(a.state()).unwrap(), "{mark} {line}").unwrap();
    println!("a week later {:?}", a.sync_with(Answer::None));
    assert!(a.file("x/new").exists(), "removed here, though the server never had it");
    assert_eq!(there(&data, "x/new").as_deref(), Some("my only one"));
}

/// A name nobody can use, in a folder below the top: it is not synced, and
/// that is said each time, not once.
#[test]
fn an_odd_name_is_said_each_time() {
    let (data, a) = start(&["x/a"]);
    data.lock().unwrap().odd = true;
    let said: Vec<Vec<String>> = (0..3).map(|_| a.sync_with(Answer::None).unwrap().problems.into_iter().map(|p| p.file).collect()).collect();
    println!("{said:?}");
    assert!(said.iter().all(|s| s.contains(&"x".to_owned())), "{said:?}");
}

/// The server says 207 to a DELETE: something of it stayed. That is no
/// removal.
#[test]
fn a_removal_answered_207() {
    let (data, a) = start(&["x/a", "k1", "k2", "k3"]);
    a.sync();
    a.sync();
    data.lock().unwrap().refuses = Some(("DELETE x/a".into(), 207));
    fs::remove_file(a.file("x/a")).unwrap();
    let report = a.sync_with(Answer::None).unwrap();
    println!("{report:?} {:?}", a.sync_with(Answer::None));
    assert!(there(&data, "x/a").is_some());
    assert_eq!(report.removed_there, Vec::<String>::new());
    assert!(!report.problems.is_empty() || a.file("x/a").exists(), "neither said nor back");
}

/// A server without any tags: nobody can say whether a version is the known
/// one. An edit here must not make way for the older version.
#[test]
fn an_edit_and_a_server_without_tags() {
    let (data, a) = start(&["note", "k"]);
    data.lock().unwrap().tagless = true;
    println!("{:?}", a.sync_with(Answer::None));
    println!("{:?}", a.sync_with(Answer::None));
    a.write("note", "edited here");
    println!("{:?}", a.sync_with(Answer::None));
    println!("here {:?} there {:?} conflicts {:?}", a.read("note"), there(&data, "note"), a.kept("conflicts"));
    assert_eq!(a.read("note"), "edited here", "the version from before is over the edit");
}

/// Everything was replaced on the server and the question is open. Syncing
/// is stopped: the versions here may be the only good ones.
#[test]
fn stopping_while_replaced_is_a_question() {
    let names = ["a", "b", "c", "d", "e", "f"];
    let (data, a) = start(&names);
    a.sync();
    a.sync();
    names.iter().for_each(|n| data.lock().unwrap().put(n, b"made unreadable"));
    assert!(a.sync_with(Answer::None).is_err());
    let left = stop_syncing(&a.folder(), &a.state(), false).unwrap();
    println!("left {left:?} removed {:?}", a.kept("removed"));
    assert_eq!(left, names);
}

/// Renamed here to a name that is left alone: what the server has stays, as
/// for a name it refuses.
#[test]
fn renamed_to_a_name_that_is_left_alone() {
    // The server can say nothing about the new name just now.
    let (data, a) = start(&["a", "k1", "k2", "k3", "k4"]);
    a.sync();
    a.sync();
    data.lock().unwrap().put("b", b"another");
    data.lock().unwrap().broken = Some("b".into());
    fs::rename(a.file("a"), a.file("b")).unwrap();
    println!("{:?}", a.sync_with(Answer::None));
    let one = there(&data, "a").is_some();
    // A name with a line break, and one that is not UTF-8.
    let (data, a) = start(&["a", "b", "k1", "k2", "k3", "k4"]);
    a.sync();
    a.sync();
    fs::rename(a.file("a"), a.file("a\nb")).unwrap();
    fs::rename(a.file("b"), a.folder().join(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(b"caf\xe9"))).unwrap();
    println!("{:?}", a.sync_with(Answer::None));
    let two = there(&data, "a").is_some() && there(&data, "b").is_some();
    // The other way to write one that is there.
    let (data, a) = start(&["a", "th\u{e9}", "k1", "k2", "k3", "k4"]);
    a.sync();
    a.sync();
    fs::rename(a.file("a"), a.file("the\u{301}")).unwrap();
    println!("{:?}", a.sync_with(Answer::None));
    println!("{:?}", a.sync_with(Answer::None));
    let three = there(&data, "a").is_some();
    assert_eq!((one, two, three), (true, true, true), "the only copy on the server is gone");
}

/// Renamed here while a program adds to it all the time.
#[test]
fn renamed_and_written() {
    let (data, a) = start(&["log", "k1", "k2", "k3", "k4"]);
    a.sync();
    a.sync();
    fs::rename(a.file("log"), a.file("log 2")).unwrap();
    // Large enough that it changes while it is read.
    let mut f = fs::OpenOptions::new().append(true).open(a.file("log 2")).unwrap();
    f.write_all(&vec![b'x'; 30 << 20]).unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let over = stop.clone();
    let t = std::thread::spawn(move || while !over.load(Ordering::Relaxed) { f.write_all(b"line\n").unwrap(); std::thread::sleep(std::time::Duration::from_millis(1)); });
    println!("{:?}", a.sync_with(Answer::None));
    stop.store(true, Ordering::Relaxed);
    t.join().unwrap();
    assert!(there(&data, "log").is_some(), "the only copy on the server is gone");
}

/// Files with accents as two signs in many folders.
#[test]
fn accents_in_many_folders() {
    let (data, a) = start(&["k"]);
    data.lock().unwrap().composes = true;
    a.sync();
    for i in 0..1500 {
        a.write(&format!("d{i}/e\u{301}"), &format!("mine {i}"));
    }
    let over = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (stop, base) = (over.clone(), a.base.clone());
    let t = std::thread::spawn(move || {
        let mut most = 0;
        while !stop.load(Ordering::Relaxed) {
            most = most.max(open_in(&base));
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        most
    });
    for _ in 0..3 {
        println!("{:?}", a.sync_with(Answer::None).map(|r| (r.sent.len(), r.moved.len(), r.problems.len())));
    }
    over.store(true, Ordering::Relaxed);
    let most = t.join().unwrap();
    assert!(most < 400, "{most} open");
    quiet(&data, &a);
}

/// `--features pretend-fat`, with the disk's own table for large and small
/// letters: it makes large ones of all, so more names are one.
#[cfg(feature = "pretend-fat")]
#[test]
fn letters_with_two_small_forms() {
    // Micro sign and Greek mu; both sigmas.
    let (data, a) = start(&["10 \u{b5}F", "10 \u{3bc}F", "\u{3bd}\u{3bf}\u{3bc}\u{3bf}\u{3c2}", "\u{3bd}\u{3bf}\u{3bc}\u{3bf}\u{3c3}", "k1", "k2"]);
    let before = data.lock().unwrap().all();
    for _ in 0..4 {
        println!("{:?}", a.sync_with(Answer::None));
    }
    assert_eq!(data.lock().unwrap().all(), before, "files on the server changed by getting them");
}

/// The folder's own mark, and a download of a browser, in other letters.
#[cfg(feature = "pretend-fat")]
#[test]
fn hidden_names_in_other_letters() {
    let (data, a) = start(&["k1", "k2"]);
    a.sync();
    a.write("film.part", "a browser is at work");
    data.lock().unwrap().put("FILM.PART", b"theirs");
    data.lock().unwrap().put(".HEWN-SYNC", b"theirs");
    let before = data.lock().unwrap().all();
    for _ in 0..3 {
        println!("{:?}", a.sync_with(Answer::None));
    }
    assert_eq!(a.read("film.part"), "a browser is at work");
    assert_eq!(data.lock().unwrap().all(), before);
}

/// Only for `at_random_with_kills`: a sync in a process of its own.
#[test]
fn child2() {
    let Ok(base) = std::env::var("R2_BASE") else { return };
    let mut a = Computer::at(base.into(), &std::env::var("R2_ADDRESS").unwrap());
    a.client = small_pieces(&a.remote);
    println!("child: {:?}", a.agree());
    std::mem::forget(a);
}

fn small_pieces(remote: &str) -> Client {
    Client::new(remote, "anna", &Secret::new("only-for-the-testbed"), Options { allow_plain_http_to_this_computer: true, piece: 1000, ..Options::default() }).unwrap()
}

/// Two computers and somebody who works on the server itself, at random:
/// runs killed at any moment, connections that break, files written while a
/// sync runs, copies of one file, folders moved, accents, three types of
/// servers. Nothing that nobody removed is lost, and all come to rest.
#[test]
fn at_random_with_kills() {
    // Is there anybody to kill?
    let (_data, one) = start(&["a"]);
    let out = std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact", "child2", "--nocapture"]).env("R2_BASE", &one.base).env("R2_ADDRESS", &one.remote).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("child: Ok"), "{out:?}");
    let number = |what: &str, or: u64| std::env::var(what).map_or(or, |s| s.parse().unwrap());
    let first = number("HEWN_SYNC_FIRST_SEED", 1);
    for seed in first..first + number("HEWN_SYNC_SEEDS", 3) {
        let mut x: u64 = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = |n: usize| {
            x ^= x << 13; x ^= x >> 7; x ^= x << 17;
            (x % n as u64) as usize
        };
        let (data, a) = with_pieces(&["p", "q/p", "q/q/r", "r/r"]);
        let mut b = Computer::new(&a.remote);
        b.client = small_pieces(&a.remote);
        {
            let mut d = data.lock().unwrap();
            match seed % 3 {
                0 => (d.plain, d.no_tag, d.no_uploads) = (true, true, true),
                1 => d.composes = true,
                _ => d.bad_name = Some("bad"),
            }
        }
        b.sync();
        let names: &[&str] = match seed % 3 { 1 => &["p", "q", "r", "e\u{301}"], 2 => &["p", "q", "r", "bad"], _ => &["p", "q", "r", "s"] };
        let mut live: BTreeSet<String> = BTreeSet::new();
        let mut log = Vec::new();
        for step in 0..70 {
            let c = if next(2) == 0 { &a } else { &b };
            let folders: Vec<String> = std::iter::once(String::new()).chain(c.all().into_iter().filter(|(_, t)| t.is_none()).map(|(p, _)| format!("{p}/"))).collect();
            let path = format!("{}{}", folders[next(folders.len())], names[next(names.len())]);
            let what = next(14);
            log.push(format!("{step}: {} {what} {path}", if std::ptr::eq(c, &a) { "a" } else { "b" }));
            let gone = |live: &mut BTreeSet<String>, path: &str| {
                let inner = format!("{path}/");
                for (p, t) in c.all() {
                    if p == path || p.starts_with(&inner) {
                        t.map(|t| live.remove(std::str::from_utf8(&t).unwrap()));
                    }
                }
                let _ = fs::remove_file(c.file(path));
                let _ = fs::remove_dir_all(c.file(path));
            };
            let size = [10, 1500, 3500, 6000][next(4)];
            let text = format!("{seed}-{step} {}", large(size, step as u32));
            match what {
                0..=2 => {
                    gone(&mut live, &path);
                    c.write(&path, &text);
                    live.insert(text);
                }
                3 => {
                    gone(&mut live, &path);
                    c.write(&path, "a copy of one thing");
                }
                4 => gone(&mut live, &path),
                5 | 6 => {
                    let to = c.file(&format!("{}{}", folders[next(folders.len())], names[next(names.len())]));
                    if !to.exists() { let _ = fs::rename(c.file(&path), to); }
                }
                7 => {
                    // Somebody on the server itself.
                    let mut d = data.lock().unwrap();
                    let files: Vec<(String, Vec<u8>)> = d.all().into_iter().filter_map(|(p, t)| Some((p, t?))).collect();
                    if !files.is_empty() {
                        let (p, old) = files[next(files.len())].clone();
                        let to = format!("{}-{}", p, next(3));
                        match next(3) {
                            0 => {
                                live.remove(std::str::from_utf8(&old).unwrap());
                                d.put(&p, text.as_bytes());
                                live.insert(text);
                            }
                            1 if !d.things.contains_key(&to) => d.shift(&p, &to),
                            _ => {
                                live.remove(std::str::from_utf8(&old).unwrap());
                                d.remove(&p);
                            }
                        }
                        log.push(format!("   there: {p}"));
                    }
                }
                8 | 9 => {
                    // Killed at any moment.
                    let mut child = std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact", "child2", "--nocapture"]).env("R2_BASE", &c.base).env("R2_ADDRESS", &c.remote).stdout(std::process::Stdio::null()).spawn().unwrap();
                    let after = 5 + next(90);
                    std::thread::sleep(std::time::Duration::from_millis(after as u64));
                    let _ = child.kill();
                    child.wait().unwrap();
                    log.push(format!("   killed after {after}"));
                }
                _ => {
                    {
                        let mut d = data.lock().unwrap();
                        d.requests_left = (next(5) == 0).then(|| next(12) as u32);
                        d.cuts = (next(3) == 0).then(|| (1200 + next(3000), 1));
                        d.loses_answer = next(12) == 0;
                    }
                    // A file is written while the sync runs.
                    let mut late = None;
                    if next(3) == 0 {
                        let files: Vec<(String, Vec<u8>)> = c.all().into_iter().filter_map(|(p, t)| Some((p, t?))).collect();
                        if !files.is_empty() {
                            let at = c.file(&files[next(files.len())].0);
                            let (wait, whole, text) = (next(40), next(2) == 0, text.clone());
                            log.push(format!("   to be written after {wait}: {}", at.strip_prefix(c.folder()).unwrap().display()));
                            late = Some(std::thread::spawn(move || {
                                std::thread::sleep(std::time::Duration::from_millis(wait as u64));
                                let Ok(old) = fs::read(&at) else { return None };
                                if whole {
                                    let part = at.with_file_name("saving.part");
                                    fs::write(&part, &text).ok()?;
                                    // Its folder may have moved.
                                    fs::rename(&part, &at).inspect_err(|_| drop(fs::remove_file(&part))).ok()?;
                                } else {
                                    let mut f = fs::OpenOptions::new().write(true).open(&at).ok()?;
                                    let all = [text.as_bytes(), &vec![b'~'; 7000]].concat();
                                    f.write_all(&all).ok()?;
                                    f.set_len(all.len() as u64).ok()?;
                                }
                                Some((old, whole))
                            }));
                        }
                    }
                    log.push(format!("   {:?}", c.agree()));
                    if let Some(Some((old, whole))) = late.map(|t| t.join().unwrap()) {
                        log.push(format!("   written meanwhile, over {} {whole}", String::from_utf8_lossy(&old).split(' ').next().unwrap()));
                        live.remove(std::str::from_utf8(&old).unwrap_or_default());
                        live.insert(if whole { text } else { text + &"~".repeat(7000) });
                    }
                    let mut d = data.lock().unwrap();
                    (d.requests_left, d.cuts, d.loses_answer) = (None, None, false);
                }
            }
            let everything: BTreeSet<String> = [&a, &b].iter().flat_map(|c| walk(&c.base).into_values().flatten().map(|t| String::from_utf8_lossy(&t).into_owned()).collect::<Vec<_>>()).chain(data.lock().unwrap().all().into_values().flatten().map(|t| String::from_utf8_lossy(&t).into_owned())).collect();
            let lost: Vec<String> = live.iter().filter(|t| !everything.contains(*t)).map(|t| format!("{}..{}", t.split(' ').next().unwrap(), t.len())).collect();
            assert!(lost.is_empty(), "seed {seed}: lost {lost:?}\n{}", log.join("\n"));
        }
        // Names that cannot be on the server get others: which is a problem
        // of the names, not of the engine.
        let odd = |p: &str| p.contains("bad") || p.contains("e\u{301}");
        // What a cut off run left goes first, or such a folder is not empty.
        for _ in 0..2 { for c in [&a, &b] { log.push(format!("before {:?}", c.agree())); } }
        for (n, c) in [&a, &b].into_iter().enumerate() {
            for (p, t) in c.all() { if t.is_some() && odd(&p) { fs::rename(c.file(&p), c.file(&format!("{n}{}", p.replace('/', "+").replace("bad", "good").replace("e\u{301}", "e")))).unwrap(); } }
            for (p, t) in c.all().into_iter().rev() { if t.is_none() && odd(&p) { let _ = fs::remove_dir(c.file(&p)); } }
        }
        for _ in 0..5 { for c in [&a, &b] { log.push(format!("end {:?}", c.agree())); } }
        assert!(a.all() == b.all(), "seed {seed}: differ\n{}", log.join("\n"));
        assert!(a.all() == data.lock().unwrap().all(), "seed {seed}: server differs\n{}", log.join("\n"));
        assert_eq!((a.agree(), b.agree()), (Ok(Report::default()), Ok(Report::default())), "seed {seed}\n{}", log.join("\n"));
        assert!(a.hidden().is_empty() && b.hidden().is_empty(), "seed {seed}: hidden {:?} {:?}", a.hidden(), b.hidden());
    }
}

/// Another way to write a name that is there, in a folder whose tag is the
/// same: it is said what is wrong, without five rounds each time.
#[test]
fn the_other_way_to_write_it_below_the_top() {
    let (data, a) = start(&["x/th\u{e9}", "k1", "k2"]);
    data.lock().unwrap().composes = true;
    a.sync();
    a.sync();
    a.write("x/the\u{301}", "other");
    for _ in 0..2 {
        data.lock().unwrap().log.clear();
        let report = a.sync();
        println!("{:?} {:?}", report.problems, data.lock().unwrap().log);
        // Seen before anything is sent.
        assert!(!data.lock().unwrap().log.iter().any(|l| l.starts_with("PUT")));
        assert_eq!(report.problems, [Problem { file: "x/the\u{301}".into(), reason: ProblemReason::UnusableName }]);
    }
}

/// Half of a large file is in a folder that gets another name.
#[test]
fn a_half_file_in_a_folder_that_moves() {
    for here in [false, true] {
        let (data, a) = with_pieces(&["x/small", "k1", "k2", "k3", "k4"]);
        a.sync();
        data.lock().unwrap().put("x/large", large(6000, 1).as_bytes());
        data.lock().unwrap().cuts = Some((2500, 1));
        println!("{:?}", a.sync_with(Answer::None));
        assert_eq!(a.hidden().len(), 1);
        if here { fs::rename(a.file("x"), a.file("y")).unwrap() } else { data.lock().unwrap().shift("x", "y") }
        for _ in 0..3 { println!("{:?} {:?}", a.sync_with(Answer::None), a.hidden()); }
        assert_eq!(a.hidden(), Vec::<String>::new(), "moved here: {here}");
        quiet(&data, &a);
    }
}

/// A folder is put here again from a Mac: the same name, with the accent as
/// a sign of its own. The server takes both for one. Then a file in it is
/// edited.
#[test]
fn a_known_folder_with_the_accent_written_the_other_way() {
    for around in ["", "s/"] {
        let (data, a) = start(&[&format!("{around}Caf\u{e9}/menu"), &format!("{around}Caf\u{e9}/list"), "k1", "k2", "k3", "k4", "k5", "k6", "k7"]);
        data.lock().unwrap().composes = true;
        a.sync();
        a.sync();
        fs::rename(a.file(&format!("{around}Caf\u{e9}")), a.file(&format!("{around}Cafe\u{301}"))).unwrap();
        println!("{:?}", a.sync_with(Answer::None));
        a.write(&format!("{}/menu", if a.file(&format!("{around}Caf\u{e9}")).exists() { format!("{around}Caf\u{e9}") } else { format!("{around}Cafe\u{301}") }), "edited");
        for _ in 0..3 { println!("{:?}", a.sync_with(Answer::None)); }
        assert_eq!(there(&data, &format!("{around}Caf\u{e9}/menu")).as_deref(), Some("edited"));
        assert_eq!(there(&data, &format!("{around}Caf\u{e9}/list")).as_deref(), Some(format!("first {around}Caf\u{e9}/list").as_str()));
    }
}

/// Renamed here to what the server refuses, and edited a day later. The old
/// version must not go there before the new one can come.
/// (Not on a stand-in for FAT: no file there can have such a name.)
#[cfg(not(feature = "pretend-fat"))]
#[test]
fn renamed_to_a_refused_name_and_then_edited() {
    let (data, a) = start(&["thesis", "f/1", "k1", "k2", "k3", "k4"]);
    a.sync();
    a.sync();
    data.lock().unwrap().bad_name = Some("\\");
    fs::rename(a.file("thesis"), a.file("the\\sis")).unwrap();
    fs::create_dir(a.file("g\\h")).unwrap();
    fs::rename(a.file("f/1"), a.file("g\\h/1")).unwrap();
    println!("{:?}", a.sync_with(Answer::None));
    let first = there(&data, "thesis").is_some();
    a.write("the\\sis", "one more line");
    a.write("g\\h/1", "one more line here too");
    println!("{:?}", a.sync_with(Answer::None));
    println!("{:?}", a.sync_with(Answer::None));
    assert_eq!((first, there(&data, "thesis").is_some(), there(&data, "f/1").is_some()), (true, true, true), "the only copy on the server is gone");
    fs::rename(a.file("the\\sis"), a.file("the sis")).unwrap();
    fs::rename(a.file("g\\h"), a.file("g h")).unwrap();
    a.sync();
    quiet(&data, &a);
    assert_eq!((there(&data, "thesis"), there(&data, "the sis").as_deref(), there(&data, "g h/1").as_deref()), (None, Some("one more line"), Some("one more line here too")));
}

/// "Keep mine" is about the versions of the question. Somebody writes a new
/// one between the question and the answer: that is no part of it.
#[test]
fn keep_mine_is_for_the_versions_of_the_question() {
    let names = ["a", "b", "c", "d", "e", "f"];
    let (data, a) = start(&names);
    a.sync();
    a.sync();
    names.iter().for_each(|n| data.lock().unwrap().put(n, b"bad"));
    assert!(matches!(a.sync_with(Answer::None), Err(Error::ManyRemovals { removed: 6, .. })));
    data.lock().unwrap().put("c", b"new work");
    a.write("d", "edited here");
    a.sync_with(Answer::Restore { side: HERE }).unwrap();
    (0..2).for_each(|_| drop(a.sync()));
    quiet(&data, &a);
    // The answer is used up: the last word of the state on it is "nothing".
    let state = fs::read_to_string(a.state()).unwrap();
    let last = state.lines().rfind(|line| line.contains("\"note\":\"mine\""));
    assert!(last.is_none_or(|line| !line.contains('[')), "{last:?}");
    let all: Vec<String> = names.iter().map(|n| there(&data, n).unwrap()).collect();
    assert_eq!(all, ["first a", "first b", "new work", "edited here", "first e", "first f"]);
    // Taking the server's holds for those versions too.
    names.iter().for_each(|n| data.lock().unwrap().put(n, b"bad"));
    assert!(a.sync_with(Answer::None).is_err());
    a.sync_with(Answer::Remove { side: HERE }).unwrap();
    names.iter().for_each(|n| data.lock().unwrap().put(n, b"worse"));
    assert!(matches!(a.sync_with(Answer::None), Err(Error::ManyRemovals { removed: 6, .. })));
}

/// The same file is on both sides at the first sync, and a program has it
/// open. It is not exchanged. If it changes at that moment, that is seen.
#[test]
fn equal_files_at_the_first_sync() {
    let (data, a) = start(&["log", "k"]);
    a.write("log", "first log");
    let mut open = fs::OpenOptions::new().append(true).open(a.file("log")).unwrap();
    let before = std::os::unix::fs::MetadataExt::ino(&fs::metadata(a.file("log")).unwrap());
    assert_eq!(a.sync().conflicts.len(), 0);
    assert_eq!(std::os::unix::fs::MetadataExt::ino(&fs::metadata(a.file("log")).unwrap()), before);
    open.write_all(b", more").unwrap();
    a.sync();
    assert_eq!(there(&data, "log").as_deref(), Some("first log, more"));

    let (data, a) = start(&["log", "k"]);
    a.write("log", "first log");
    let path = a.file("log");
    // Of the same length.
    data.lock().unwrap().hook = Some(("GET log".into(), Box::new(move |_| fs::write(path, "first LOG").unwrap())));
    a.sync();
    a.sync();
    let kept: Vec<String> = a.kept("conflicts").into_values().chain([a.read("log")]).collect();
    assert!(kept.contains(&"first LOG".to_owned()) && kept.contains(&"first log".to_owned()), "{kept:?}");
}

/// A folder's DELETE answered 207: something of it stayed.
#[test]
fn a_folders_removal_answered_207() {
    let (data, a) = start(&["x/a", "k1", "k2", "k3"]);
    data.lock().unwrap().folder("empty");
    a.sync();
    a.sync();
    data.lock().unwrap().refuses = Some(("DELETE empty".into(), 207));
    fs::remove_dir(a.file("empty")).unwrap();
    // It comes back at once: the server does not let it go.
    a.sync();
    assert!(data.lock().unwrap().all().contains_key("empty") && a.file("empty").is_dir(), "gone here only, and not said");
}

/// As `renamed_to_a_name_that_is_left_alone`, but copied there and removed
/// here, as between two disks: only the contents tell that it is the same.
/// A day later a program saves it anew, and then not even they do.
#[cfg(not(feature = "pretend-fat"))]
#[test]
fn copied_to_a_name_that_does_not_get_there() {
    for (case, to) in [("refused", "the\\sis"), ("other accent", "the\u{301}"), ("cannot be looked at", "b")] {
        let (data, a) = start(&["thesis", "th\u{e9}", "k1", "k2", "k3", "k4"]);
        a.sync();
        a.sync();
        match case {
            "refused" => data.lock().unwrap().bad_name = Some("\\"),
            "cannot be looked at" => {
                data.lock().unwrap().put("b", b"another");
                data.lock().unwrap().broken = Some("b".into());
            }
            _ => {}
        }
        fs::copy(a.file("thesis"), a.file(to)).unwrap();
        fs::remove_file(a.file("thesis")).unwrap();
        a.sync();
        assert_eq!(there(&data, "thesis").as_deref(), Some("first thesis"), "{case}");
        // Saved as many programs do it: another file under the same name.
        fs::write(a.base.join("saved"), "one more line").unwrap();
        fs::rename(a.base.join("saved"), a.file(to)).unwrap();
        for _ in 0..2 {
            a.sync();
            assert_eq!(there(&data, "thesis").as_deref(), Some("first thesis"), "{case}, saved anew");
        }
        // With a name that can be there all is well.
        data.lock().unwrap().broken = None;
        fs::rename(a.file(to), a.file("the sis")).unwrap();
        (0..2).for_each(|_| drop(a.sync()));
        quiet(&data, &a);
        assert_eq!((there(&data, "thesis"), there(&data, "the sis").as_deref()), (None, Some("one more line")), "{case}");
    }
}

/// "Keep mine" was said, but the server went away before it was done. The
/// versions here may still be the only good ones when syncing is stopped.
#[test]
fn stopping_before_mine_was_sent() {
    let names = ["a", "b", "c", "d", "e", "f"];
    let (data, a) = start(&names);
    a.sync();
    a.sync();
    names.iter().for_each(|n| data.lock().unwrap().put(n, b"bad"));
    assert!(a.sync_with(Answer::None).is_err());
    data.lock().unwrap().requests_left = Some(1);
    assert!(a.sync_with(Answer::Restore { side: HERE }).is_err());
    assert_eq!(stop_syncing(&a.folder(), &a.state(), false).unwrap(), names);
}

/// A server without numbers writes a folder's name in the other way, while
/// half of a file in it is here.
#[test]
fn a_half_file_in_a_folder_that_is_written_anew() {
    let (data, a) = with_pieces(&["Cafe\u{301}/small", "k1", "k2", "k3", "k4"]);
    data.lock().unwrap().plain = true;
    a.sync();
    data.lock().unwrap().put("Cafe\u{301}/large", large(6000, 1).as_bytes());
    data.lock().unwrap().cuts = Some((2500, 1));
    let _ = a.sync_with(Answer::None);
    assert_eq!(a.hidden().len(), 1);
    data.lock().unwrap().shift("Cafe\u{301}", "Caf\u{e9}");
    data.lock().unwrap().log.clear();
    (0..2).for_each(|_| drop(a.sync()));
    assert_eq!((a.hidden(), a.read("Caf\u{e9}/large")), (Vec::<String>::new(), large(6000, 1)));
    assert!(data.lock().unwrap().log.contains(&"from 2500".to_owned()), "begun anew");
    quiet(&data, &a);
}

/// The server gives a file a new tag and the same contents. In the moment it
/// is fetched the file is edited here: that is an edit and no conflict.
#[test]
fn edited_while_the_same_comes_again() {
    let (data, a) = start(&["log", "k"]);
    a.sync();
    a.sync();
    data.lock().unwrap().put("log", b"first log");
    let path = a.file("log");
    data.lock().unwrap().hook = Some(("GET log".into(), Box::new(move |_| fs::write(path, "first LOG").unwrap())));
    (0..2).for_each(|_| drop(a.sync()));
    assert_eq!((there(&data, "log").as_deref(), a.read("log").as_str(), a.kept("conflicts").len()), (Some("first LOG"), "first LOG", 0));
    quiet(&data, &a);
}

/// A file changed on the server, but the tag of its folder did not. An edit
/// here is refused, and then the folder is looked at all the same.
#[test]
fn a_change_the_folders_tag_does_not_tell() {
    let (data, a) = start(&["x/a", "k"]);
    a.sync();
    a.sync();
    {
        let mut d = data.lock().unwrap();
        let folders: Vec<(String, u64)> = d.things.iter().filter_map(|(p, t)| if let Thing::Folder(n) = t { Some((p.clone(), *n)) } else { None }).collect();
        d.put("x/a", b"theirs");
        for (path, n) in folders {
            d.things.insert(path, Thing::Folder(n));
        }
    }
    a.write("x/a", "mine");
    let report = a.sync();
    assert_eq!((report.problems, report.conflicts.len()), (vec![], 1));
    assert_eq!((a.read("x/a").as_str(), a.kept("conflicts").into_values().collect::<Vec<_>>()), ("theirs", vec!["mine".to_owned()]));
    a.sync();
    quiet(&data, &a);
}

// Found by the third independent review.

/// The server keeps both ways to write an accent as two files, and both are
/// here. One is removed here, the other there: both go, and the state can
/// still be read.
#[cfg(not(feature = "pretend-fat"))]
#[test]
fn both_ways_to_write_it_and_one_goes_on_each_side() {
    for around in ["", "x/"] {
        let (one, two) = (format!("{around}Caf\u{e9}"), format!("{around}Cafe\u{301}"));
        for (here, away) in [(&one, &two), (&two, &one)] {
            let (data, a) = start(&[&one, &two, "k1", "k2", "k3", "k4", "k5", "k6"]);
            a.sync();
            a.sync();
            fs::remove_file(a.file(here)).unwrap();
            data.lock().unwrap().remove(away);
            let report = a.sync();
            assert_eq!((report.moved, report.sent, report.conflicts), (vec![], vec![], vec![]));
            quiet(&data, &a);
            assert!(!a.file(&one).exists() && !a.file(&two).exists());
            assert_eq!(a.kept("removed").into_values().collect::<Vec<_>>(), [format!("first {away}")]);
        }
    }
}

/// Folders so deep that no path leads there any more. An old version is kept
/// all the same, and the next syncs go on.
#[test]
fn deeper_than_a_path_can_be() {
    let (data, a) = start(&["k1", "k2", "k3", "k4"]);
    let mut path = String::new();
    for n in 0..20 {
        path += &format!("{n}{}", "d".repeat(230));
        data.lock().unwrap().folder(&path);
        path += "/";
    }
    let file = format!("{path}file");
    data.lock().unwrap().put(&file, b"one");
    assert_eq!(a.sync().problems, []);
    data.lock().unwrap().put(&file, b"two");
    let report = a.sync();
    assert_eq!((report.received, report.problems), (vec![file.clone()], vec![]));
    assert_eq!(a.kept("replaced").into_iter().map(|(name, text)| (name.rsplit('/').next().unwrap().to_owned(), text)).collect::<Vec<_>>(), [("file".to_owned(), "one".to_owned())]);
    data.lock().unwrap().remove(&file);
    a.sync();
    assert!(a.kept("removed").into_values().any(|text| text == "two"));
    assert_eq!(a.sync(), Report::default());
}

/// A conflict down there, and a file of the same name at the top: settling
/// the one does not touch the other.
#[test]
fn a_conflict_deeper_than_a_path_can_be() {
    let (data, a) = start(&["file", "k1", "k2"]);
    let mut path = String::new();
    for n in 0..20 {
        path += &format!("{n}{}", "d".repeat(230));
        data.lock().unwrap().folder(&path);
        path += "/";
    }
    let file = format!("{path}file");
    data.lock().unwrap().put(&file, b"one");
    a.sync();
    // Edited on both sides, here by way of open folders.
    let mut around = fs::File::open(a.folder()).unwrap();
    for name in path.split('/').filter(|n| !n.is_empty()) {
        around = fs::File::open(format!("/proc/self/fd/{}/{name}", std::os::fd::AsRawFd::as_raw_fd(&around))).unwrap();
    }
    fs::write(format!("/proc/self/fd/{}/file", std::os::fd::AsRawFd::as_raw_fd(&around)), "mine").unwrap();
    data.lock().unwrap().put(&file, b"theirs");
    a.sync();
    let kept = conflicts(&a.state()).unwrap();
    assert_eq!((kept.len(), fs::read_to_string(&kept[0].copy).unwrap()), (1, "mine".to_owned()));
    assert!(kept[0].file.starts_with("deep-") && kept[0].file.ends_with("/file"), "{}", kept[0].file);
    settle(&a.folder(), &a.state(), &kept[0], Settle::Mine).unwrap();
    a.sync();
    assert_eq!((a.read("file").as_str(), a.read(&kept[0].file).as_str()), ("first file", "mine"));
    assert_eq!(there(&data, "file").as_deref(), Some("first file"));
    assert_eq!(a.sync(), Report::default());
}

/// The person's version goes over the server's, which the server still has:
/// so it may make way like any other.
#[test]
fn what_mine_replaces_is_not_mine() {
    let (data, a) = start(&["a", "k"]);
    a.sync();
    a.sync();
    a.write("a", "mine");
    data.lock().unwrap().put("a", b"theirs");
    let conflict = a.sync().conflicts.remove(0);
    a.sync();
    settle(&a.folder(), &a.state(), &conflict, Settle::Mine).unwrap();
    let groups: Vec<String> = replaced_files(&a.state()).unwrap().iter().map(|r| r.copy.parent().unwrap().file_name().unwrap().to_str().unwrap().to_owned()).collect();
    assert_eq!((groups.len(), groups[0].ends_with("-mine")), (1, false));
}

/// Half of a large file is here, and its folder cannot be listed for a while.
#[test]
fn a_half_file_in_a_folder_that_is_away() {
    let (data, a) = with_pieces(&["x/y/small", "k"]);
    data.lock().unwrap().put("x/y/large", large(6000, 1).as_bytes());
    data.lock().unwrap().cuts = Some((2500, 1));
    let _ = a.sync_with(Answer::None);
    assert_eq!(a.hidden().len(), 1);
    data.lock().unwrap().refuses = Some(("PROPFIND x".into(), 503));
    a.sync();
    assert_eq!(a.hidden().len(), 1, "thrown away");
    data.lock().unwrap().refuses = None;
    data.lock().unwrap().log.clear();
    assert_eq!(a.sync().received, ["x/y/large"]);
    assert!(data.lock().unwrap().log.contains(&"from 2500".to_owned()));
    assert!(a.hidden().is_empty());
}

/// Many syncs, each with a client of its own: none leaves a file, a folder
/// or a connection open. (Run by itself: it counts those of the program.)
#[test]
#[ignore = "counts what the whole program has open"]
fn nothing_stays_open() {
    let (data, a) = start(&["x/a", "y/b", "c"]);
    let open = || fs::read_dir("/proc/self/fd").unwrap().count();
    let mut before = 0;
    for n in 0..60 {
        let client = Client::new(&a.remote, "anna", &Secret::new("only-for-the-testbed"), Options { allow_plain_http_to_this_computer: true, ..Options::default() }).unwrap();
        a.write("x/a", &format!("edit {n}"));
        data.lock().unwrap().put("y/b", format!("there {n}").as_bytes());
        sync_files(&client, &a.remote, &a.folder(), &a.state(), Answer::None).unwrap();
        drop(client);
        if n == 9 {
            before = open();
        }
    }
    let after = open();
    assert!(after <= before + 3, "{before} open after ten syncs, {after} after sixty");
}

/// Half of a large file is in a folder that the person gives a name that
/// cannot be on the server, or puts away and makes anew: no run finds it
/// where it was. It does not stay for good.
#[test]
fn a_half_file_that_went_astray() {
    for changed in [false, true] {
        let (data, a) = with_pieces(&["x/small", "k1", "k2", "k3", "k4"]);
        data.lock().unwrap().put("x/large", large(6000, 1).as_bytes());
        data.lock().unwrap().cuts = Some((2500, 1));
        let _ = a.sync_with(Answer::None);
        assert_eq!(a.hidden().len(), 1);
        if changed {
            data.lock().unwrap().put("x/large", large(5000, 7).as_bytes());
        }
        fs::rename(a.file("x"), a.file("line\nend")).unwrap();
        (0..3).for_each(|_| drop(a.sync()));
        assert_eq!(a.hidden(), Vec::<String>::new(), "changed {changed}");
        let nothing = data.lock().unwrap().log.len();
        a.sync();
        assert!(data.lock().unwrap().log.len() < nothing + 5);
    }
}

/// Half of a large file in a folder that was copied under another name, with
/// all that is hidden in it, and then removed. All goes well otherwise, so
/// only the note that it is astray brings it to light.
#[test]
fn a_half_file_that_was_copied_along() {
    use std::os::unix::fs::PermissionsExt;
    for (gone, closed) in [(false, false), (false, true), (true, false), (true, true)] {
        let (data, a) = with_pieces(&["x/small", "k1", "k2", "k3", "k4"]);
        a.sync();
        data.lock().unwrap().put("x/large", large(6000, 1).as_bytes());
        data.lock().unwrap().cuts = Some((2500, 1));
        let _ = a.sync_with(Answer::None);
        assert_eq!(a.hidden().len(), 1);
        fs::create_dir(a.file("y")).unwrap();
        for entry in fs::read_dir(a.file("x")).unwrap().flatten() {
            fs::copy(entry.path(), a.file("y").join(entry.file_name())).unwrap();
        }
        fs::remove_dir_all(a.file("x")).unwrap();
        if gone {
            // Nobody asks for it any more.
            data.lock().unwrap().remove("x/large");
        }
        assert_eq!(a.sync().problems, []);
        assert_eq!(a.hidden().len(), 1);
        if closed {
            // Nobody can look into it at the next start.
            fs::set_permissions(a.file("y"), fs::Permissions::from_mode(0o000)).unwrap();
            a.sync();
            fs::set_permissions(a.file("y"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        (0..2).for_each(|_| drop(a.sync()));
        assert_eq!(a.hidden(), Vec::<String>::new(), "gone {gone} closed {closed}");
        quiet(&data, &a);
    }
}

/// A folder in the folder that is synced by itself, with hidden files of its
/// own sync: looking for ours does not touch them.
#[test]
fn what_another_sync_left_is_not_ours() {
    let (_data, a) = with_pieces(&["x/small", "k"]);
    fs::create_dir(a.file("own")).unwrap();
    fs::copy(a.file(".hewn-sync"), a.file("own/.hewn-sync")).unwrap();
    let theirs = ["own/.hewn-sync.0123456789ab-1.part", "own/.hewn-sync-0123.tmp"];
    theirs.iter().for_each(|name| a.write(name, "half of theirs"));
    a.write("x/.hewn-sync.0123456789ab-1.part", "half of ours");
    a.change_note("busy", "true");
    a.sync();
    assert!(theirs.iter().all(|name| a.read(name) == "half of theirs"));
    assert!(!a.file("x/.hewn-sync.0123456789ab-1.part").exists());
    assert!(a.kept("conflicts").is_empty());
}

/// On a real stick, taken out and put in between the syncs. The state is on
/// the computer. `HEWN_SYNC_STICK` is a folder on it, `HEWN_SYNC_STICK_CTL` a
/// program that takes it `out`, puts it `in`, or does both (`replug`).
#[test]
fn real_stick() {
    let Ok(stick) = std::env::var("HEWN_SYNC_STICK") else { return };
    let ctl = |what: &str| assert!(std::process::Command::new(std::env::var("HEWN_SYNC_STICK_CTL").unwrap()).arg(what).status().unwrap().success(), "{what}");
    let (data, a) = start(&[]);
    let folder = Path::new(&stick).join("folder");
    let state = a.state();
    let go = |answer| sync_files(&a.client, &a.remote, &folder, &state, answer);
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder).unwrap();
    for f in ["Photos", "Docs", "Docs/Old", "Music"] {
        fs::create_dir_all(folder.join(f)).unwrap();
        for i in 0..5 { fs::write(folder.join(f).join(format!("n{i}.txt")), format!("{f} {i}")).unwrap(); }
    }
    let r = go(Answer::None).unwrap();
    assert_eq!((r.sent.len(), r.problems.len()), (20, 0), "{r:?}");
    ctl("replug");
    assert_eq!(go(Answer::None), Ok(Report::default()));
    // Out: nothing is taken for removed.
    let before = data.lock().unwrap().all();
    ctl("out");
    println!("stick out: {:?}", go(Answer::None));
    assert_eq!(data.lock().unwrap().all(), before);
    ctl("in");
    assert_eq!(go(Answer::None), Ok(Report::default()));
    // Changed on another computer meanwhile, and here on yet another one.
    ctl("replug");
    fs::write(folder.join("Docs/n1.txt"), "changed").unwrap();
    fs::rename(folder.join("Music"), folder.join("Songs")).unwrap();
    fs::remove_file(folder.join("Photos/n4.txt")).unwrap();
    data.lock().unwrap().put("Docs/Old/n2.txt", b"theirs");
    ctl("replug");
    let r = go(Answer::None).unwrap();
    println!("after all that: {r:?}");
    for _ in 0..3 { go(Answer::None).unwrap(); }
    let there = data.lock().unwrap().all();
    let here: BTreeMap<_, _> = walk(&folder).into_iter().filter(|(p, _)| !p.contains(".hewn-sync")).collect();
    assert_eq!(here, there);
    assert!(there.contains_key("Songs/n3.txt") && !there.contains_key("Music") && !there.contains_key("Photos/n4.txt"));
    assert_eq!((there["Docs/n1.txt"].as_deref(), there["Docs/Old/n2.txt"].as_deref()), (Some(&b"changed"[..]), Some(&b"theirs"[..])));
    // Other letters for a name, there. On such a disk the system may keep the
    // old ones; nothing is lost and it comes to rest.
    data.lock().unwrap().shift("Photos/n0.txt", "Photos/N0.txt");
    for _ in 0..3 { go(Answer::None).unwrap(); }
    ctl("replug");
    assert_eq!((go(Answer::None), fs::read_to_string(folder.join("Photos/N0.txt")).unwrap()), (Ok(Report::default()), "Photos 0".into()));
    assert_eq!(data.lock().unwrap().all().keys().filter(|p| p.eq_ignore_ascii_case("Photos/n0.txt")).count(), 1);
    // Names that the disk cannot have, or not both: said, and left alone there.
    for name in ["Docs/README", "Docs/readme", "Docs/why?", "Docs/end."] {
        data.lock().unwrap().put(name, name.as_bytes());
    }
    let there = data.lock().unwrap().all();
    for _ in 0..2 {
        let names: Vec<String> = go(Answer::None).unwrap().problems.into_iter().map(|p| p.file).collect();
        assert_eq!(names, ["Docs/end.", "Docs/readme", "Docs/why?"]);
        ctl("replug");
    }
    assert_eq!((data.lock().unwrap().all(), fs::read_to_string(folder.join("Docs/README")).unwrap()), (there, "Docs/README".into()));
    for name in ["Docs/readme", "Docs/why?", "Docs/end."] {
        data.lock().unwrap().remove(name);
    }
    go(Answer::None).unwrap();
    // Large, there and back.
    data.lock().unwrap().put("Songs/big", &vec![7; 20_000_000]);
    go(Answer::None).unwrap();
    ctl("replug");
    assert_eq!(fs::read(folder.join("Songs/big")).unwrap(), vec![7; 20_000_000]);
    assert_eq!(go(Answer::None), Ok(Report::default()));
}

/// Pulled out while a sync writes to it. What the server has must not become
/// half a file, and nothing goes there. The program above also does `pull` and
/// `back`.
#[test]
fn real_stick_pulled_out() {
    let (Ok(stick), Ok(ctl)) = (std::env::var("HEWN_SYNC_STICK"), std::env::var("HEWN_SYNC_STICK_CTL")) else { return };
    let run = |what: &str| assert!(std::process::Command::new(&ctl).arg(what).status().unwrap().success(), "{what}");
    let number = |what: &str, or: u64| std::env::var(what).map_or(or, |s| s.parse().unwrap());
    let (data, a) = start(&[]);
    let folder = Path::new(&stick).join("pulled");
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder).unwrap();
    let go = || sync_files(&a.client, &a.remote, &folder, &a.state(), Answer::None);
    go().unwrap();
    let mut must: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for round in 0..number("HEWN_SYNC_SEEDS", 8) {
        for i in 0..40u64 {
            // New ones, and new versions of old ones.
            let (path, size) = (format!("d{}/f{}", i % 3, (round * 7 + i) % 60), [300, 40_000, 900_000, 3_000_000][(i % 4) as usize]);
            let contents: Vec<u8> = format!("{round} {i} ").into_bytes().into_iter().cycle().take(size).collect();
            data.lock().unwrap().folder(&format!("d{}", i % 3));
            data.lock().unwrap().put(&path, &contents);
            must.insert(path, contents);
        }
        let (program, wait) = (ctl.clone(), number("HEWN_SYNC_PULL_AFTER", 100) + round * number("HEWN_SYNC_PULL_STEP", 700));
        let t = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(wait));
            std::process::Command::new(program).arg("pull").status().unwrap()
        });
        let result = go();
        assert!(t.join().unwrap().success());
        let short = match &result { Ok(r) => format!("ok, {} received, {} problems", r.received.len(), r.problems.len()), Err(e) => format!("{e:?}") };
        let out = go();
        run("back");
        let sent = |r: &Report| r.sent.len() + r.removed_there.len() + r.conflicts.len() + r.moved.len();
        let after: Vec<Report> = (0..3).map(|_| go().unwrap()).collect();
        println!("round {round}, pulled after {wait} ms: {short}; while out: {:?}; then received {:?}, sent, removed or in conflict {:?}", out.map(|r| r.problems.len()), after.iter().map(|r| r.received.len()).collect::<Vec<_>>(), after.iter().map(sent).collect::<Vec<_>>());
        let files = |all: BTreeMap<String, Option<Vec<u8>>>| all.into_iter().filter(|(p, _)| !p.contains(".hewn-sync")).filter_map(|(p, c)| Some((p, c?))).collect::<BTreeMap<_, _>>();
        let (there, here) = (files(data.lock().unwrap().all()), files(walk(&folder)));
        let wrong = |all: &BTreeMap<String, Vec<u8>>| must.iter().filter(|(p, c)| all.get(*p) != Some(c)).map(|(p, c)| format!("{p}: {:?} of {}", all.get(p).map(Vec::len), c.len())).collect::<Vec<_>>();
        assert_eq!((wrong(&there), wrong(&here)), (vec![], vec![]), "round {round}: wrong there, wrong here");
        assert_eq!((there.len(), here.len()), (must.len(), must.len()), "round {round}");
    }
}

/// Changed here by a program that does not wait for the disk, sent, and
/// pulled out right then: what the server got stays there.
#[test]
fn real_stick_sent_and_pulled_out() {
    let (Ok(stick), Ok(ctl)) = (std::env::var("HEWN_SYNC_STICK"), std::env::var("HEWN_SYNC_STICK_CTL")) else { return };
    let run = |what: &str| assert!(std::process::Command::new(&ctl).arg(what).status().unwrap().success(), "{what}");
    let (data, a) = start(&[]);
    let folder = Path::new(&stick).join("sent");
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder).unwrap();
    let go = || sync_files(&a.client, &a.remote, &folder, &a.state(), Answer::None);
    let files = |all: BTreeMap<String, Option<Vec<u8>>>| all.into_iter().filter(|(p, _)| !p.contains(".hewn-sync")).filter_map(|(p, c)| Some((p, c?.len()))).collect::<BTreeMap<_, _>>();
    let rounds = std::env::var("HEWN_SYNC_SEEDS").map_or(4, |s| s.parse().unwrap());
    for round in 0..rounds {
        for i in 0..12 {
            let place = folder.join(format!("d{}", i % 3));
            fs::create_dir_all(&place).unwrap();
            // Written over, new, saved by way of another name, and renamed.
            fs::write(place.join(format!("over{i}")), vec![b'a' + round as u8; 5000 + 100 * round]).unwrap();
            fs::write(place.join(format!("new{round}-{i}")), vec![b'n'; 3000 + i]).unwrap();
            fs::write(place.join("saving~"), vec![b's'; 9000 + 100 * round + i]).unwrap();
            fs::rename(place.join("saving~"), place.join(format!("saved{i}"))).unwrap();
            if round > 0 {
                fs::rename(place.join(format!("new{}-{i}", round - 1)), place.join(format!("moved{}-{i}", round - 1))).unwrap();
            }
        }
        fs::create_dir_all(folder.join(format!("folder{round}/inner"))).unwrap();
        fs::write(folder.join(format!("folder{round}/inner/x")), format!("in {round}")).unwrap();
        let must = files(walk(&folder));
        let first = go().unwrap();
        run("pull");
        run("back");
        let after: Vec<Report> = (0..3).map(|_| go().unwrap()).collect();
        println!("round {round}: {} sent, {} moved, {} problems; then sent {:?}, removed there {:?}, received {:?}", first.sent.len(), first.moved.len(), first.problems.len(), after.iter().map(|r| r.sent.len()).collect::<Vec<_>>(), after.iter().map(|r| r.removed_there.len()).collect::<Vec<_>>(), after.iter().map(|r| r.received.len()).collect::<Vec<_>>());
        assert!(files(data.lock().unwrap().all()) == must, "round {round}: the server has something else");
        assert!(files(walk(&folder)) == must, "round {round}: the stick has something else");
    }
}

/// The disk is cut off the moment a sync has ended, after each thing a sync can
/// do: the server keeps what it has and the disk has it all. See `real_stick`;
/// a disk in a file does as well, copied at `pull` and mounted from the copy at
/// `back`.
#[test]
fn real_stick_cut_off_right_after() {
    let (Ok(stick), Ok(ctl)) = (std::env::var("HEWN_SYNC_STICK"), std::env::var("HEWN_SYNC_STICK_CTL")) else { return };
    let run = |what: &str| assert!(std::process::Command::new(&ctl).arg(what).status().unwrap().success(), "{what}");
    type Step = fn(&Shared, &Path);
    let all: [(&str, Step); 12] = [
        ("a new file came", |d, _| d.lock().unwrap().put("a/new", &vec![b'n'; 70_000])),
        ("a new version came", |d, _| d.lock().unwrap().put("a/old", &vec![b'2'; 70_000])),
        ("moved on the server", |d, _| d.lock().unwrap().shift("a/old", "a/moved")),
        ("renamed here", |_, f| fs::rename(f.join("a/old"), f.join("a/renamed")).unwrap()),
        ("a folder moved on the server", |d, _| d.lock().unwrap().shift("b", "c")),
        ("the same new file on both sides", |d, f| {
            d.lock().unwrap().put("a/both", &vec![b'b'; 70_000]);
            fs::write(f.join("a/both"), vec![b'b'; 70_000]).unwrap();
        }),
        ("edited here", |_, f| fs::write(f.join("a/old"), vec![b'e'; 60_000]).unwrap()),
        ("a new file here", |_, f| fs::write(f.join("a/mine"), vec![b'm'; 60_000]).unwrap()),
        ("a removed file put back", |d, _| d.lock().unwrap().remove("a/old")),
        ("a conflict settled for mine", |d, f| {
            d.lock().unwrap().put("a/old", &vec![b's'; 50_000]);
            fs::write(f.join("a/old"), vec![b'e'; 60_000]).unwrap();
        }),
        ("a new folder came", |d, _| {
            let mut d = d.lock().unwrap();
            d.folder("c");
            d.put("c/one", &vec![b'1'; 70_000]);
            d.put("c/two", &vec![b'2'; 70_000]);
        }),
        ("a new folder here", |_, f| {
            fs::create_dir(f.join("c")).unwrap();
            fs::write(f.join("c/one"), vec![b'1'; 70_000]).unwrap();
            fs::write(f.join("c/two"), vec![b'2'; 70_000]).unwrap();
        }),
    ];
    let mut bad = Vec::new();
    for (name, step) in all {
        let (data, a) = start(&["a/x", "b/y", "b/z", "k1", "k2", "k3", "k4", "k5", "k6", "k7", "k8"]);
        data.lock().unwrap().put("a/old", &vec![b'1'; 50_000]);
        let folder = Path::new(&stick).join("right after");
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        let go = || sync_files(&a.client, &a.remote, &folder, &a.state(), Answer::None);
        go().unwrap();
        go().unwrap();
        run("sync");
        step(&data, &folder);
        go().unwrap();
        let mut must = data.lock().unwrap().all();
        if name.contains("put back") {
            run("sync");
            put_back(&folder, &a.state(), &removed_files(&a.state()).unwrap()[0]).unwrap();
            must.insert("a/old".into(), Some(vec![b'1'; 50_000]));
        }
        if name.contains("settled") {
            run("sync");
            settle(&folder, &a.state(), &conflicts(&a.state()).unwrap()[0], Settle::Mine).unwrap();
            must.insert("a/old".into(), Some(vec![b'e'; 60_000]));
        }
        run("pull");
        run("back");
        let after: Vec<_> = (0..3).map(|_| go()).collect();
        let here: BTreeMap<_, _> = walk(&folder).into_iter().filter(|(p, _)| !p.contains(".hewn-sync")).collect();
        let sizes = |all: &BTreeMap<String, Option<Vec<u8>>>| all.iter().filter(|(p, _)| !p.starts_with('k')).filter_map(|(p, c)| Some(format!("{p}={}", c.as_ref()?.len()))).collect::<Vec<_>>().join(" ");
        let there = data.lock().unwrap().all();
        let right = there == must && here == must;
        println!("{} {name}", if right { "right" } else { "WRONG" });
        if !right {
            println!("   must be: {}\n   server:  {}\n   disk:    {}\n   {after:?}", sizes(&must), sizes(&there), sizes(&here));
            bad.push(name);
        }
    }
    assert!(bad.is_empty(), "{bad:?}");
}

/// Runs a sync in a process of its own with one call to the disk failing for
/// one path only.
fn fails_at(a: &Computer, path: &Path, inject: &str) -> String {
    let trace = a.base.join("trace");
    let out = std::process::Command::new("strace").args(["-f", "-y", "-o"]).arg(&trace).arg("-P").arg(path).args(["-e", &format!("trace={}", inject.split(':').next().unwrap()), "-e", &format!("inject={inject}")]).arg(std::env::current_exe().unwrap()).args(["--exact", "child", "--nocapture"]).env("FILES_BASE", &a.base).env("FILES_ADDRESS", &a.remote).output().unwrap();
    let trace = fs::read_to_string(trace).unwrap();
    assert!(trace.contains("INJECTED"), "{trace}");
    String::from_utf8_lossy(&out.stdout).lines().find(|l| l.starts_with("child: ")).unwrap_or_default().to_owned()
}

/// The disk says that what was sent did not get onto it, with one of the
/// errors a dying stick gives other than EIO (`blk_status_to_errno`:
/// "critical target error" is EREMOTEIO, "critical medium error" ENODATA).
/// Then the old contents are still there. They must not go over the new ones.
#[test]
fn sent_but_not_safe_here() {
    let mut bad = Vec::new();
    for errno in ["EIO", "EREMOTEIO", "ENODATA", "ETIMEDOUT", "ENOLINK", "EILSEQ", "ESTALE", "ENOMEDIUM"] {
        let (data, a) = start(&["f", "g", "h"]);
        a.sync();
        a.write("f", "new and only good one");
        let said = fails_at(&a, &a.file("f"), &format!("fsync:error={errno}"));
        assert_eq!(there(&data, "f").unwrap(), "new and only good one");
        // Put in again: the disk has what it had before.
        a.write("f", "first f");
        let _ = a.sync_with(Answer::None);
        let now = there(&data, "f").unwrap();
        println!("{errno}: {said}\n  the server then has {now:?}");
        if now != "new and only good one" {
            bad.push(errno);
        }
    }
    assert!(bad.is_empty(), "the old version went over the new one after {bad:?}");
}

/// The same file on both sides: is it made safe here before the state knows
/// it? If not, and the disk is pulled out, it looks removed or edited here.
#[test]
fn the_same_on_both_sides_is_made_safe() {
    let (data, a) = start(&["k", "l", "m"]);
    a.sync();
    data.lock().unwrap().put("both", b"the same");
    a.write("both", "the same");
    let trace = a.base.join("trace");
    std::process::Command::new("strace").args(["-f", "-y", "-o"]).arg(&trace).args(["-e", "trace=fsync,fdatasync,syncfs,sync"]).arg(std::env::current_exe().unwrap()).args(["--exact", "child", "--nocapture"]).env("FILES_BASE", &a.base).env("FILES_ADDRESS", &a.remote).output().unwrap();
    let trace = fs::read_to_string(trace).unwrap();
    println!("{trace}");
    assert!(fs::read_to_string(a.state()).unwrap().contains("\"both\""));
    let (file, folder) = (format!("{}>", a.file("both").display()), format!("{}>", a.folder().display()));
    assert!(trace.contains(&file) && trace.contains(&folder), "the state knows it, and nothing was made safe");
}

/// The same for a folder made on both sides.
#[test]
fn a_folder_on_both_sides_is_made_safe() {
    let (data, a) = start(&["k", "l", "m"]);
    a.sync();
    data.lock().unwrap().folder("both");
    fs::create_dir(a.file("both")).unwrap();
    let trace = a.base.join("trace");
    std::process::Command::new("strace").args(["-f", "-y", "-o"]).arg(&trace).args(["-e", "trace=fsync,fdatasync,syncfs,sync"]).arg(std::env::current_exe().unwrap()).args(["--exact", "child", "--nocapture"]).env("FILES_BASE", &a.base).env("FILES_ADDRESS", &a.remote).output().unwrap();
    let trace = fs::read_to_string(trace).unwrap();
    println!("{trace}");
    assert!(fs::read_to_string(a.state()).unwrap().contains("\"both\""));
    assert!(trace.contains(&format!("{}>", a.folder().display())), "the state knows it, and nothing was made safe, nor was the disk asked");
}

/// A deep folder is moved into another deep one, here or there: together
/// deeper than the state can be. The next sync must still be able to start.
#[test]
fn moved_deeper_than_the_state_can_be() {
    let mut bad = Vec::new();
    for on_server in [true, false] {
        let (one, two) = (vec!["a"; 60].join("/"), vec!["b"; 60].join("/"));
        let (data, a) = start(&[&format!("{one}/x"), &format!("{two}/y"), "k"]);
        a.sync();
        if on_server {
            data.lock().unwrap().shift("a", &format!("{two}/a"));
        } else {
            fs::rename(a.file("a"), a.file(&two).join("a")).unwrap();
        }
        let results: Vec<_> = (0..3).map(|_| a.sync_with(Answer::None).map(|r| r.moved.len())).collect();
        println!("moved on the server: {on_server}: {results:?}");
        if results.iter().any(|r| matches!(r, Err(Error::State(_)))) {
            bad.push(on_server);
        }
    }
    assert!(bad.is_empty(), "no sync can start any more: {bad:?}");
}

/// One hidden file left in a folder that may only be read by now.
#[test]
fn one_folder_that_cannot_be_put_right() {
    use std::os::unix::fs::PermissionsExt;
    let (data, a) = start(&["a/x", "b/y", "k"]);
    a.sync();
    fs::write(a.file("a/.hewn-sync-00-00-0.tmp"), "left by a run that was cut off").unwrap();
    a.change_note("busy", "true");
    fs::set_permissions(a.file("a"), fs::Permissions::from_mode(0o555)).unwrap();
    let mut results = Vec::new();
    for i in 0..3 {
        data.lock().unwrap().put("b/y", format!("news {i}").as_bytes());
        results.push(a.sync_with(Answer::None));
    }
    let b = a.read("b/y");
    fs::set_permissions(a.file("a"), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(b, "news 2", "nothing else is synced any more: {results:?}");
}

/// Cut off between moving a file out and the new one in, and then it cannot be
/// put back, or not even read. Its contents are here: nobody removed it.
#[test]
fn a_file_on_its_way_is_not_removed_there() {
    use sha2::Digest;
    use std::os::unix::fs::PermissionsExt;
    let hex = |text: &str, n: usize| -> String { sha2::Sha256::digest(text).iter().take(n).map(|b| format!("{b:02x}")).collect() };
    for unreadable in [false, true] {
        for around in ["", "a/"] {
            let (data, a) = start(&[&format!("{around}x"), &format!("{around}y"), "k", "l", "m", "n", "o"]);
            a.sync();
            a.sync();
            let hidden = a.file(&format!("{around}.hewn-sync-{}-{}-0.tmp", hex(&format!("first {around}x"), 32), hex("x", 8)));
            fs::rename(a.file(&format!("{around}x")), &hidden).unwrap();
            a.change_note("busy", "true");
            let (what, mode, back) = if unreadable { (hidden, 0o000, 0o644) } else { (a.file(around), 0o555, 0o755) };
            let may = |mode| fs::set_permissions(&what, fs::Permissions::from_mode(mode)).unwrap();
            may(mode);
            let first = a.sync_with(Answer::None);
            let second = a.sync_with(Answer::None);
            may(back);
            assert!(there(&data, &format!("{around}x")).is_some(), "{unreadable} {around}: {first:?} {second:?}");
            if let Ok(report) = &second {
                assert_eq!(report.problems.iter().map(|p| p.file.clone()).collect::<Vec<_>>(), [format!("{around}x")]);
            }
            a.sync();
            a.sync();
            assert_eq!(a.read(&format!("{around}x")), format!("first {around}x"), "{unreadable} {around}");
            assert_eq!(a.hidden(), Vec::<String>::new());
            quiet(&data, &a);
        }
    }
}

/// A conflict's copy stands where the folder for another one has to be: both
/// have the same contents, and a file became a folder.
#[test]
fn a_conflict_where_a_copy_is() {
    let (data, a) = start(&["a", "k", "l", "m"]);
    a.sync();
    a.write("a", "");
    data.lock().unwrap().put("a", b"theirs");
    assert_eq!(a.sync().conflicts.len(), 1);
    // Later it is a folder, on both sides.
    fs::remove_file(a.file("a")).unwrap();
    a.sync();
    a.write("a/in", "one");
    a.sync();
    a.write("a/in", "");
    data.lock().unwrap().put("a/in", b"theirs too");
    data.lock().unwrap().put("k", b"news");
    let results: Vec<_> = (0..3).map(|_| a.sync_with(Answer::None)).collect();
    println!("{results:?}\n{:?} {:?}", a.kept("conflicts"), a.hidden());
    assert!(results[2].is_ok() && a.hidden().is_empty(), "{results:?}");
}

/// A bad spot on the disk (EIO) while a file is read to be sent: that is told,
/// the others go on, and the server keeps what it has. Whether the disk itself
/// is gone is asked of the mark; see the next one.
#[test]
fn eio_while_sending() {
    for when in 1..=2 {
        let (data, a) = start(&["f", "g"]);
        a.sync();
        a.write("f", "edited");
        a.write("new", "new");
        let said = fails_at(&a, &a.file("f"), &format!("read:error=EIO:when={when}"));
        assert!(said.contains("Err") || said.contains("problems: [Problem"), "{when}: {said}");
        assert!(matches!(there(&data, "f").as_deref(), Some("first f" | "edited")), "{when}: {said}");
        a.sync();
        a.sync();
        assert_eq!((there(&data, "f").as_deref(), there(&data, "new").as_deref()), (Some("edited"), Some("new")), "{when}: {said}");
        quiet(&data, &a);
    }
}

/// The disk no longer takes what is written to the mark, by any of the errors
/// it may give: nothing is removed on the server and nothing is noted.
#[test]
fn a_disk_that_does_not_answer() {
    for (call, error) in [("pwrite64", "EIO"), ("pwrite64", "EROFS"), ("fsync", "EIO"), ("fsync", "EREMOTEIO")] {
        let (data, a) = start(&["f", "g", "h", "i", "k", "l"]);
        a.sync();
        let state = fs::read(a.state()).unwrap();
        fs::remove_file(a.file("f")).unwrap();
        let said = fails_at(&a, &a.file(".hewn-sync"), &format!("{call}:error={error}"));
        assert!(said.contains("Err"), "{call} {error}: {said}");
        assert_eq!(there(&data, "f").as_deref(), Some("first f"), "{call} {error}: {said}");
        // And with something that came: the state does not know it.
        a.write("f", "first f");
        data.lock().unwrap().put("new", b"new");
        let said = fails_at(&a, &a.file(".hewn-sync"), &format!("{call}:error={error}"));
        assert!(said.contains("Err"), "{call} {error}: {said}");
        let now = String::from_utf8(fs::read(a.state()).unwrap()).unwrap();
        assert!(!now.contains("\"name\":\"new\"") && now.len() < state.len() + 2000, "{call} {error}: {now}");
        a.sync();
        a.sync();
        quiet(&data, &a);
    }
}

/// The same for an empty folder, and for a disk that goes away in the middle:
/// the mark could be written once, but no more when the state is saved.
#[test]
fn a_disk_that_does_not_answer_any_more() {
    let (data, a) = start(&["f", "g", "h"]);
    data.lock().unwrap().folder("empty");
    a.sync();
    a.sync();
    fs::remove_dir(a.file("empty")).unwrap();
    let said = fails_at(&a, &a.file(".hewn-sync"), "pwrite64:error=EIO");
    assert!(said.contains("Err") && data.lock().unwrap().things.contains_key("empty"), "{said}");
    fs::create_dir(a.file("empty")).unwrap();
    a.sync();
    data.lock().unwrap().put("new", b"new");
    let said = fails_at(&a, &a.file(".hewn-sync"), "pwrite64:error=EIO:when=2+");
    assert!(said.contains("Err"), "{said}");
    // The disk lost what came. That is no removal.
    fs::remove_file(a.file("new")).unwrap();
    a.sync();
    a.sync();
    assert_eq!((there(&data, "new").as_deref(), a.read("new").as_str()), (Some("new"), "new"), "{said}");
    assert!(data.lock().unwrap().things.contains_key("empty"));
    quiet(&data, &a);
}

/// A folder gets a name here that nobody can use, or goes deeper than is
/// synced. As for a single file: the server's stays, it is the only one there.
#[test]
fn a_folder_renamed_to_what_is_left_alone() {
    use std::os::unix::ffi::OsStrExt;
    let mut bad = Vec::new();
    for case in ["no text", "a control character", "of the moment", "too deep"] {
        let deep = vec!["b"; 98].join("/");
        let (data, a) = start(&["old/x", "old/in/y", &format!("{deep}/k"), "k1", "k2", "k3", "k4", "k5", "k6"]);
        a.sync();
        let to = match case {
            "no text" => a.folder().join(std::ffi::OsStr::from_bytes(b"B\xfccher")),
            "a control character" => a.file("old\u{1}"),
            "of the moment" => a.file("old.part"),
            _ => a.file(&deep).join("old"),
        };
        fs::rename(a.file("old"), &to).unwrap();
        let first = a.sync_with(Answer::None);
        assert!(to.join("in/y").exists());
        println!("{case}: {first:?}\n  there: {:?} {:?}", there(&data, "old/x"), there(&data, "old/in/y"));
        // Where it can be there, it may have moved along.
        let all: Vec<Vec<u8>> = data.lock().unwrap().all().into_values().flatten().collect();
        if ["first old/x", "first old/in/y"].iter().any(|text| !all.iter().any(|t| t == text.as_bytes())) {
            bad.push(case);
        }
    }
    assert!(bad.is_empty(), "removed on the server while they are here: {bad:?}");
}

/// Proof of the reading of 69ecf70..c2f4e82: cut off between two places, and
/// then the person gives the folder around it another name.
#[test]
fn w7_the_folder_of_a_file_on_its_way_is_renamed() {
    use sha2::Digest;
    use std::os::unix::fs::PermissionsExt;
    let hex = |text: &str, n: usize| -> String { sha2::Sha256::digest(text).iter().take(n).map(|b| format!("{b:02x}")).collect() };
    let mut bad = Vec::new();
    for unreadable in [true, false] {
        let (data, a) = start(&["a/x", "a/y", "a/z", "k", "l", "m", "n", "o"]);
        a.sync();
        a.sync();
        let name = format!(".hewn-sync-{}-{}-0.tmp", hex("first a/x", 32), hex("x", 8));
        fs::rename(a.file("a/x"), a.file("a").join(&name)).unwrap();
        a.change_note("busy", "true");
        if unreadable { fs::set_permissions(a.file("a").join(&name), fs::Permissions::from_mode(0o000)).unwrap(); }
        fs::rename(a.file("a"), a.file("b")).unwrap();
        for _ in 0..2 { println!("unreadable {unreadable}: {:?}", a.sync_with(Answer::None)); }
        if unreadable { fs::set_permissions(a.file("b").join(&name), fs::Permissions::from_mode(0o644)).unwrap(); }
        for _ in 0..2 { println!("   then {:?}", a.sync_with(Answer::None)); }
        println!("   there {:?}, replaced {:?}", data.lock().unwrap().all().keys(), replaced_files(&a.state()).unwrap().iter().map(|r| r.file.clone()).collect::<Vec<_>>());
        if there(&data, "b/x").is_none() { bad.push(format!("unreadable {unreadable}: x is removed on the server")); }
    }
    assert!(bad.is_empty(), "{bad:?}");
}
