// SPDX-License-Identifier: GPL-3.0-or-later
//! Syncing folders, against a small CalDAV server kept in memory, whose
//! data the tests can change directly. With `HEWN_SYNC_TESTBED=1` the long
//! test also runs against the real servers of `../testbed`.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use hewn_sync::*;

const HERE: Side = Side::ThisComputer;
const SERVER: Side = Side::Server;

#[derive(Default)]
struct Data {
    items: BTreeMap<String, (u64, String)>,
    /// Item and the count at which it last changed or went.
    log: Vec<(u64, String)>,
    count: u64,
    /// Tokens up to this one are forgotten.
    forgotten: u64,
    no_tokens: bool,
    /// Adds a line to what is saved and gives no tag back.
    rewrites: bool,
    /// Answers this status to a PUT of an item with this name.
    dislikes: Option<(String, u16)>,
    /// Goes away after this many more requests.
    requests_left: Option<u32>,
    /// Saves the item with this name but loses the answer, once.
    lose_answer: Option<String>,
    /// Lists only so many and says that there is more.
    list_only: Option<usize>,
    /// Lists an item whose name has a control character.
    weird: bool,
    full: bool,
    /// answers 201 without a tag and saves nothing.
    swallows: bool,
    /// Keeps the first card of a file and gives no tag.
    keeps_first: bool,
    /// never gives a tag, anywhere.
    no_tags: bool,
    /// Fails when asked for this item, alone or with others.
    poison: Option<String>,
    /// Calls items removed that are there.
    lies: bool,
    /// stores a new item under a name of its own.
    own_names: bool,
    /// runs before the nth request from now.
    at_request: Option<(u32, Box<dyn FnOnce() + Send>)>,
    /// Somebody else is quicker: runs before the nth request from now.
    quicker: Option<(u32, Change)>,
    /// Every update is answered 412.
    never_matches: bool,
    /// fails when asked for any of these.
    poisons: Vec<String>,
    /// refuses a second item with a UID (409).
    one_uid: bool,
    /// Refuses to change the UID of an item (409).
    fixed_uid: bool,
    /// Answers 201 with a tag and saves nothing.
    swallows_with_tag: bool,
    /// every change changes a line of the item and gives no tag.
    stamps: bool,
    requests: u32,
    /// How often it did that.
    puts: u32,
    /// The poisoned items fail only when their contents are asked for.
    poison_contents: bool,
    /// Does what the nth request from now asks and loses the answer.
    lose_in: Option<u32>,
    /// Leaves these out when asked for single items, without an error.
    omits: Vec<String>,
    /// Takes the UID out of what it saves, and gives a tag.
    drops_uids: bool,
    /// Gives every saved item a UID of its own, and gives a tag.
    changes_uids: bool,
    /// Answers 500 to every request for single items.
    no_items: bool,
    /// Lists nothing any more, but has it.
    unlisted: bool,
    /// Every item is new at each list.
    churn: bool,
    /// Runs before the next list is made.
    hook: Option<Box<dyn FnOnce() + Send>>,
    /// After so many requests for single items, so many fail (500).
    fails: Option<(u32, u32)>,
    /// Gives this item out twice in one answer, the second time with these
    /// contents, so many times.
    twice: Option<(String, String, usize)>,
}

impl Data {
    fn put(&mut self, name: &str, text: &str) {
        self.count += 1;
        self.items.insert(name.into(), (self.count, text.into()));
        self.log.push((self.count, name.into()));
    }

    fn delete(&mut self, name: &str) {
        self.count += 1;
        self.items.remove(name);
        self.log.push((self.count, name.into()));
    }
}

type Change = fn(&mut Data);
type Shared = Arc<Mutex<Data>>;

fn encode(name: &str) -> String {
    name.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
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

fn xml(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('\r', "&#13;")
}

fn serve(data: &Shared) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}/", listener.local_addr().unwrap());
    let data = data.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            one(stream, &mut data.lock().unwrap());
        }
    });
    address
}

fn one(stream: TcpStream, data: &mut Data) {
    data.requests += 1;
    if let Some(left) = &mut data.requests_left {
        if *left == 0 {
            return;
        }
        *left -= 1;
    }
    match data.quicker.take() {
        Some((0, change)) => change(data),
        Some((left, change)) => data.quicker = Some((left - 1, change)),
        None => {}
    }
    if let Some((left, hook)) = data.at_request.take() {
        if left == 0 { hook(); } else { data.at_request = Some((left - 1, hook)); }
    }
    let mut reader = BufReader::new(stream);
    let (mut head, mut line) = (Vec::new(), String::new());
    while reader.read_line(&mut line).unwrap_or(0) > 2 {
        head.push(line.trim().to_owned());
        line.clear();
    }
    let Some(first) = head.first() else { return };
    let header = |name: &str| head.iter().find_map(|h| h.split_once(": ").filter(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.to_owned()));
    let mut body = vec![0; header("content-length").map_or(0, |l| l.parse().unwrap())];
    if reader.read_exact(&mut body).is_err() { return; }
    let body = String::from_utf8(body).unwrap();
    let mut words = first.split(' ');
    let (method, path) = (words.next().unwrap(), words.next().unwrap());
    let name = decode(path.strip_prefix("/cal/").unwrap());

    let entry = |name: &str, tag: u64, text: Option<&str>| {
        let text = text.map(|t| format!("<c:calendar-data>{0}</c:calendar-data><x:address-data xmlns:x=\"urn:ietf:params:xml:ns:carddav\">{0}</x:address-data>", xml(t))).unwrap_or_default();
        format!("<d:response><d:href>/cal/{}</d:href><d:propstat><d:prop><d:getetag>\"{tag}\"</d:getetag>{text}</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>", encode(name))
    };
    let list = |inner: String| (207, String::new(), format!(r#"<d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">{inner}</d:multistatus>"#));
    let tag = data.items.get(&name).map(|i| format!("\"{}\"", i.0));
    let (status, headers, body) = match method {
        "REPORT" if body.contains("sync-collection") => {
            if let Some(hook) = data.hook.take() {
                hook();
            }
            if data.churn {
                let all: Vec<String> = data.items.keys().cloned().collect();
                let n = data.count;
                for name in all {
                    let uid = uid_of(&data.items[&name].1);
                    data.put(&name, &event(&uid, &format!("made at {n}")));
                }
            }
            let token = body.split("<d:sync-token>").nth(1).unwrap().split('<').next().unwrap();
            if data.no_tokens {
                (415, String::new(), String::new())
            } else if token.is_empty() {
                let all: String = data.items.iter().filter(|_| !data.unlisted).map(|(n, i)| entry(n, i.0, None)).collect();
                list(format!("{all}<d:sync-token>{}</d:sync-token>", data.count))
            } else if token.parse::<u64>().unwrap() < data.forgotten {
                (403, String::new(), "<d:error xmlns:d=\"DAV:\"><d:valid-sync-token/></d:error>".into())
            } else {
                let since = token.parse::<u64>().unwrap();
                let names: std::collections::BTreeSet<_> = data.log.iter().filter(|l| l.0 > since).map(|l| &l.1).collect();
                let all: String = names
                    .into_iter()
                    .map(|n| match data.items.get(n) {
                        Some(i) if !data.lies => entry(n, i.0, None),
                        _ => format!("<d:response><d:href>/cal/{}</d:href><d:status>HTTP/1.1 404 Not Found</d:status></d:response>", encode(n)),
                    })
                    .collect();
                list(format!("{all}<d:sync-token>{}</d:sync-token>", data.count))
            }
        }
        "REPORT" => {
            let names: Vec<String> = body.split("<d:href>/cal/").skip(1).map(|p| decode(p.split('<').next().unwrap())).collect();
            let spoiled = data.poison.as_ref().is_some_and(|p| names.contains(p)) || data.poisons.iter().any(|p| names.contains(p));
            let names = names.into_iter();
            let failing = match data.fails { Some((0, 0)) | None => { data.fails = None; false } Some((0, n)) => { data.fails = Some((0, n - 1)); true } Some((skip, n)) => { data.fails = Some((skip - 1, n)); false } };
            if failing || spoiled && (!data.poison_contents || body.contains("-data/>")) || data.no_items { (500, String::new(), String::new()) } else { list(names.filter(|n| !data.omits.contains(n)).filter_map(|n| data.items.get(&n).map(|i| {
                let again = data.twice.as_ref().filter(|t| t.0 == n).map(|t| entry(&n, i.0, Some(&t.1)).repeat(t.2)).unwrap_or_default();
                entry(&n, i.0, Some(&i.1)) + &again
            })).collect()) }
        }
        "PROPFIND" => {
            let mut all: String = data.items.iter().take(data.list_only.unwrap_or(usize::MAX)).map(|(n, i)| entry(n, i.0, None)).collect();
            if data.list_only.is_some() {
                all.push_str("<d:response><d:href>/cal/</d:href><d:status>HTTP/1.1 507 Insufficient Storage</d:status></d:response>");
            }
            if data.weird {
                all.push_str("<d:response><d:href>/cal/a%01b.ics</d:href><d:propstat><d:prop><d:getetag>\"1\"</d:getetag></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>");
            }
            list(all)
        }
        "PUT" if data.full => (507, String::new(), String::new()),
        "PUT" if data.dislikes.as_ref().is_some_and(|d| d.0 == name) => (data.dislikes.as_ref().unwrap().1, String::new(), String::new()),
        "PUT" | "DELETE" if header("if-match").is_some_and(|m| Some(m) != tag) || header("if-none-match").is_some() && tag.is_some() => (412, String::new(), String::new()),
        "PUT" if data.never_matches && header("if-match").is_some() => (412, String::new(), String::new()),
        "PUT" if data.one_uid && !uid_of(&body).is_empty() && data.items.iter().any(|(n, i)| *n != name && uid_of(&i.1) == uid_of(&body)) => (409, String::new(), String::new()),
        "PUT" if data.fixed_uid && data.items.get(&name).is_some_and(|i| uid_of(&i.1) != uid_of(&body)) => (409, String::new(), String::new()),
        "PUT" if data.swallows_with_tag => {
            data.puts += 1;
            (201, "ETag: \"9999\"\r\n".into(), String::new())
        }
        "PUT" if data.own_names && tag.is_none() => {
            let own = format!("srv{}.{}", data.count + 1, name.rsplit('.').next().unwrap());
            data.put(&own, &body);
            (201, format!("ETag: \"{}\"\r\n", data.count), String::new())
        }
        "PUT" if data.stamps => {
            let n = data.count;
            data.put(&name, &body.replace("DTSTAMP:2026", &format!("DTSTAMP:{}", 3000 + n)));
            (201, String::new(), String::new())
        }
        "PUT" if data.drops_uids || data.changes_uids => {
            let uid = if data.changes_uids { format!("UID:own{}\r\n", data.count) } else { String::new() };
            let text: String = body.split_inclusive('\n').map(|l| if l.starts_with("UID:") { uid.clone() } else { l.to_owned() }).collect();
            if data.rewrites {
                data.put(&name, &text.replace("END:VCALENDAR", "X-SERVER:was here\r\nEND:VCALENDAR"));
                return drop(write!(reader.get_mut(), "HTTP/1.1 201 X\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"));
            }
            data.put(&name, &text);
            (201, format!("ETag: \"{}\"\r\n", data.count), String::new())
        }
        "PUT" if data.swallows => (201, String::new(), String::new()),
        "PUT" if data.keeps_first => {
            let end = body.find("END:VCARD").unwrap() + 11;
            data.put(&name, &body[..end]);
            (201, String::new(), String::new())
        }
        "PUT" if data.rewrites => {
            data.put(&name, &body.replace("END:VCALENDAR", "X-SERVER:was here\r\nEND:VCALENDAR"));
            (201, String::new(), String::new())
        }
        "PUT" => {
            data.put(&name, &body);
            if data.lose_answer.as_ref() == Some(&name) {
                data.lose_answer = None;
                return;
            }
            (201, format!("ETag: \"{}\"\r\n", data.count), String::new())
        }
        "DELETE" => {
            data.delete(&name);
            (204, String::new(), String::new())
        }
        _ => (405, String::new(), String::new()),
    };
    let (headers, body) = if data.no_tags { (String::new(), body.split("<d:getetag>").enumerate().map(|(i, p)| if i == 0 { p } else { p.split_once("</d:getetag>").unwrap().1 }).collect::<String>()) } else { (headers, body) };
    match data.lose_in.take() {
        Some(0) => return,
        left => data.lose_in = left.map(|n| n - 1),
    }
    let _ = write!(reader.get_mut(), "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}", body.len());
}

/// A computer: a folder and its state.
struct Computer {
    base: PathBuf,
    client: Client,
    collection: Collection,
}

impl Computer {
    fn new(address: &str) -> Self {
        Self::with(address, Options::default())
    }

    fn with(address: &str, options: Options) -> Self {
        let collection = Collection { collection_type: CollectionType::Calendar, url: format!("{address}cal/"), name: String::new(), color: None, read_only: false, events: true, tasks: true };
        Self::at(address, collection, options)
    }

    fn at(address: &str, collection: Collection, options: Options) -> Self {
        static NUMBER: AtomicU32 = AtomicU32::new(0);
        let base = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("computer-{}-{}", std::process::id(), NUMBER.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("folder")).unwrap();
        let options = Options { allow_plain_http_to_this_computer: true, ..options };
        let client = Client::new(address, "anna", &Secret::new("only-for-the-testbed"), options).unwrap();
        Self { base, client, collection }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.base.join("folder").join(name)
    }

    fn state(&self) -> PathBuf {
        self.base.join("state/calendar.json")
    }

    fn write(&self, name: &str, text: &str) {
        fs::write(self.file(name), text).unwrap();
    }

    fn text(&self, name: &str) -> String {
        fs::read_to_string(self.file(name)).unwrap()
    }

    fn files(&self) -> BTreeMap<String, String> {
        fs::read_dir(self.base.join("folder")).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).filter(|n| !n.starts_with('.')).map(|n| (n.clone(), self.text(&n))).collect()
    }

    /// `agreed`: says yes to every question, as a person would.
    fn try_sync(&self, agreed: bool) -> Result<Report> {
        let mut answer = Answer::None;
        loop {
            match self.sync_with(answer) {
                Err(Error::ManyRemovals { side, .. }) if agreed => answer = Answer::Remove { side },
                Err(Error::OtherFolder) if agreed => answer = Answer::UseThisFolder,
                other => return other,
            }
        }
    }

    /// Puts something else in the folder's place, as when its drive goes.
    fn swap(&self, away: &str, instead: Option<&str>) {
        fs::rename(self.folder(), self.base.join(away)).unwrap();
        match instead {
            Some(back) => fs::rename(self.base.join(back), self.folder()).unwrap(),
            None => fs::create_dir(self.folder()).unwrap(),
        }
    }

    fn change_state(&self, mut change: impl FnMut(&mut serde_json::Value)) {
        let mut state = serde_json::from_slice(&fs::read(self.state()).unwrap()).unwrap();
        change(&mut state);
        fs::write(self.state(), state.to_string()).unwrap();
    }

    fn removed(&self) -> Vec<String> {
        removed_files(&self.state()).unwrap().iter().map(|r| fs::read_to_string(&r.copy).unwrap()).collect()
    }

    fn folder(&self) -> PathBuf {
        self.base.join("folder")
    }

    fn copies(&self) -> Vec<String> {
        conflicts(&self.state()).unwrap().iter().map(|c| fs::read_to_string(&c.copy).unwrap()).collect()
    }

    fn sync_with(&self, answer: Answer) -> Result<Report> {
        sync_folder(&self.client, &self.collection, &self.base.join("folder"), &self.state(), answer)
    }

    fn status(&self) -> Status {
        status(&self.state()).unwrap()
    }

    fn sync(&self) -> Report {
        self.try_sync(false).unwrap()
    }
}

impl Drop for Computer {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn event(uid: &str, title: &str) -> String {
    format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Hewn//Test//EN\r\nBEGIN:VEVENT\r\nUID:{uid}\r\nDTSTAMP:20261222T120000Z\r\nDTSTART:20270105T090000Z\r\nSUMMARY:{title}\r\nX-OTHER:kept & <so>\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n")
}

fn start(count: usize) -> (Shared, Computer, String) {
    let data = Shared::default();
    for i in 0..count {
        data.lock().unwrap().put(&format!("e{i}.ics"), &event(&format!("e{i}"), "first"));
    }
    let address = serve(&data);
    (data, Computer::new(&address), address)
}

fn nothing() -> Report {
    Report::default()
}

#[test]
fn both_ways() {
    let (data, a, _) = start(3);
    assert_eq!(a.sync().received.len(), 3);
    assert_eq!(a.text("e1.ics"), event("e1", "first"));
    assert_eq!(a.sync(), nothing());

    a.write("e0.ics", &event("e0", "edited here"));
    a.write("new.ics", &event("new", "made here"));
    fs::remove_file(a.file("e2.ics")).unwrap();
    data.lock().unwrap().put("e1.ics", &event("e1", "edited there"));
    data.lock().unwrap().put("other.ics", &event("other", "made there"));
    let report = a.sync();
    assert_eq!(report.sent, ["e0.ics", "new.ics"]);
    assert_eq!(report.received, ["other.ics", "e1.ics"]);
    assert_eq!(report.removed_there, ["e2.ics"]);
    assert_eq!((report.conflicts.len(), report.problems.len()), (0, 0));
    let there: BTreeMap<_, _> = data.lock().unwrap().items.iter().map(|(n, i)| (n.clone(), i.1.clone())).collect();
    assert_eq!(there, a.files());
    assert_eq!(a.sync(), nothing());

    data.lock().unwrap().delete("e0.ics");
    assert_eq!(a.sync().removed_here, ["e0.ics"]);
    assert!(!a.file("e0.ics").exists());
}

#[test]
fn an_edit_on_both_sides_keeps_both() {
    let (data, a, _) = start(1);
    a.sync();
    a.write("e0.ics", &event("e0", "mine"));
    data.lock().unwrap().put("e0.ics", &event("e0", "theirs"));
    let report = a.sync();
    assert_eq!(a.text("e0.ics"), event("e0", "theirs"));
    assert_eq!(report.conflicts.len(), 1);
    assert_eq!(fs::read_to_string(&report.conflicts[0].copy).unwrap(), event("e0", "mine"));
    assert_eq!(a.sync(), nothing());

    // The same edit on both sides is no conflict.
    a.write("e0.ics", &event("e0", "agreed"));
    data.lock().unwrap().put("e0.ics", &event("e0", "agreed"));
    assert_eq!(a.sync(), nothing());
}

#[test]
fn an_edit_wins_over_a_removal() {
    let (data, a, _) = start(4);
    a.sync();
    a.write("e0.ics", &event("e0", "still wanted"));
    data.lock().unwrap().delete("e0.ics");
    fs::remove_file(a.file("e1.ics")).unwrap();
    data.lock().unwrap().put("e1.ics", &event("e1", "still wanted"));
    a.sync();
    assert_eq!(data.lock().unwrap().items["e0.ics"].1, event("e0", "still wanted"));
    assert_eq!(a.text("e1.ics"), event("e1", "still wanted"));
    assert_eq!(a.sync(), nothing());
}

#[test]
fn many_removals_ask_first() {
    let (data, a, _) = start(8);
    a.sync();
    let before = a.files();
    let items = std::mem::take(&mut data.lock().unwrap().items);
    data.lock().unwrap().forgotten = u64::MAX;
    let ask = Error::ManyRemovals { side: HERE, removed: 8, total: 8 };
    assert_eq!(a.try_sync(false).unwrap_err(), ask);
    assert_eq!(a.files(), before);

    // The server is well again: as if nothing had been.
    data.lock().unwrap().items = items;
    assert_eq!(a.sync(), nothing());

    // All files are removed, in the folder that was synced.
    for file in before.keys() {
        fs::remove_file(a.file(file)).unwrap();
    }
    let ask = Error::ManyRemovals { side: SERVER, removed: 8, total: 8 };
    assert_eq!(a.try_sync(false).unwrap_err(), ask);
    assert_eq!(data.lock().unwrap().items.len(), 8);
    assert_eq!(a.try_sync(true).unwrap().removed_there.len(), 8);
    assert_eq!(data.lock().unwrap().items.len(), 0);
}

#[test]
fn names_from_the_server_stay_in_the_folder() {
    let (data, a, _) = start(0);
    let long = format!("{}.ics", "x".repeat(400));
    let names = ["../../escape.ics", "/etc/passwd", ".hidden.ics", "ü mlaut.ics", "same.ics", "SAME.ics", "no-ending", &long];
    for name in names {
        data.lock().unwrap().put(name, &event(name, "x"));
    }
    a.sync();
    let files = a.files();
    assert_eq!(files.len(), names.len());
    for file in files.keys() {
        assert!(file.len() < 130 && !file.starts_with('.') && file.ends_with(".ics") && file.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)), "{file}");
    }
    let around: Vec<_> = fs::read_dir(&a.base).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(around.len(), 2, "{around:?}");

    // An edit goes back to the server's own name.
    let (file, _) = files.iter().find(|(_, text)| text.contains("escape")).unwrap();
    a.write(file, &event("../../escape.ics", "edited"));
    a.sync();
    assert_eq!(data.lock().unwrap().items["../../escape.ics"].1, event("../../escape.ics", "edited"));

    // The state file is lost: nothing doubles, nothing is in conflict.
    fs::remove_file(a.state()).unwrap();
    let report = a.sync();
    assert_eq!((report.sent.len(), report.conflicts.len()), (0, 0));
    assert_eq!(a.files().len(), names.len());
    assert_eq!(data.lock().unwrap().items.len(), names.len());
}

#[test]
fn servers_without_tokens_tags_or_manners() {
    let (data, a, _) = start(2);
    data.lock().unwrap().no_tokens = true;
    a.sync();
    data.lock().unwrap().delete("e0.ics");
    data.lock().unwrap().put("e1.ics", &event("e1", "edited there"));
    let report = a.sync();
    assert_eq!((report.removed_here.len(), report.received.len()), (1, 1));

    data.lock().unwrap().rewrites = true;
    a.write("e1.ics", &event("e1", "edited here"));
    a.write("e9.ics", &event("e9", "new here"));
    let report = a.sync();
    assert_eq!((report.sent.len(), report.conflicts.len()), (2, 0));
    assert!(a.text("e1.ics").contains("X-SERVER:was here") && a.text("e9.ics").contains("X-SERVER:was here"));
    assert_eq!(a.sync(), nothing());
}

#[test]
fn one_bad_item_does_not_stop_the_rest() {
    for status in [400, 403, 415, 500] {
        let (data, a, _) = start(1);
        a.sync();
        data.lock().unwrap().dislikes = Some(("bad.ics".into(), status));
        a.write("bad.ics", &event("bad", "x"));
        a.write("half.ics", "BEGIN:VCALENDAR\r\nVERSION");
        a.write("good.ics", &event("good", "x"));
        a.write("notes.txt", "not ours");
        let report = a.sync();
        assert_eq!(report.sent, ["good.ics"]);
        assert_eq!(report.problems.len(), 2);
        assert_eq!(data.lock().unwrap().items.len(), 2);
    }
    let (data, a, address) = start(3);
    data.lock().unwrap().put("huge.ics", &event("huge", &"x".repeat(20_000)));
    let mut small = Computer::with(&address, Options { max_item: 10_000, ..Options::default() });
    let report = small.sync();
    assert_eq!(report.received.len(), 3);
    assert_eq!(report.problems, [Problem { file: "huge.ics".into(), reason: ProblemReason::TooLarge }]);
    assert_eq!(a.sync().received.len(), 4);
    // An item left out is not forgotten: it comes as soon as it can.
    let roomy = Options { allow_plain_http_to_this_computer: true, ..Options::default() };
    small.client = Client::new(&address, "anna", &Secret::new("x"), roomy).unwrap();
    assert_eq!(small.sync().received, ["huge.ics"]);
}

#[test]
fn a_collection_that_can_only_be_read() {
    let (data, mut a, _) = start(3);
    a.collection.read_only = true;
    a.sync();
    a.write("e0.ics", &event("e0", "mine"));
    fs::remove_file(a.file("e1.ics")).unwrap();
    let report = a.sync();
    assert_eq!(report.problems, [Problem { file: "e0.ics".into(), reason: ProblemReason::ReadOnly }]);
    assert_eq!(report.received, ["e1.ics"]);
    assert_eq!(data.lock().unwrap().count, 3);
}

#[test]
fn a_state_file_is_checked() {
    let (_, mut a, _) = start(1);
    a.sync();
    let good = fs::read_to_string(a.state()).unwrap();
    for bad in ["", "{}", &good.replace("e0.ics\",", "../e0.ics\",")] {
        fs::write(a.state(), bad).unwrap();
        assert!(matches!(a.try_sync(false).unwrap_err(), Error::State(_)), "{bad}");
    }
    fs::write(a.state(), good).unwrap();
    a.sync();
    a.collection.url.push_str("other/");
    assert!(matches!(a.try_sync(false).unwrap_err(), Error::State(_)));
}

#[test]
fn an_open_question_waits_for_its_answer() {
    let (data, a, _) = start(8);
    assert_eq!(a.status(), Status::default());
    a.sync();
    let status = a.status();
    assert_eq!((status.items, status.last_error, status.question, status.problems), (8, None, None, vec![]));
    assert!(status.last_success.unwrap().elapsed().unwrap().as_secs() < 60);

    for i in 0..6 {
        data.lock().unwrap().delete(&format!("e{i}.ics"));
    }
    for _ in 0..2 {
        assert!(a.try_sync(false).is_err());
        let status = a.status();
        assert_eq!(status.question, Some(Question { side: HERE, removed: 6, total: 8 }));
        assert_eq!(status.last_error.unwrap().code, "many-removals");
        assert!(status.last_success.is_some());
    }
    // An answer to another question changes nothing.
    assert!(a.sync_with(Answer::Remove { side: SERVER }).is_err());
    // "Put them back" is for all that are missing by now.
    data.lock().unwrap().delete("e6.ics");
    assert_eq!(a.sync_with(Answer::Restore { side: HERE }).unwrap().sent.len(), 7);
    assert_eq!((data.lock().unwrap().items.len(), a.files().len(), a.status().question), (8, 8, None));

    for i in 0..6 {
        fs::remove_file(a.file(&format!("e{i}.ics"))).unwrap();
    }
    assert!(a.try_sync(false).is_err());
    assert_eq!(a.status().question, Some(Question { side: SERVER, removed: 6, total: 8 }));
    assert_eq!(a.sync_with(Answer::Restore { side: SERVER }).unwrap().received.len(), 6);
    assert_eq!((data.lock().unwrap().items.len(), a.files().len()), (8, 8));
    assert_eq!(a.sync(), nothing());
}


#[test]
fn settling_conflicts() {
    for (how, there, count) in [(Settle::Mine, "mine", 1), (Settle::Theirs, "theirs", 1), (Settle::Both, "theirs", 2)] {
        let (data, a, _) = start(1);
        a.sync();
        a.write("e0.ics", &event("e0", "mine"));
        data.lock().unwrap().put("e0.ics", &event("e0", "theirs"));
        let made = a.sync().conflicts;
        assert_eq!(conflicts(&a.state()).unwrap(), made);
        let folder = a.base.join("folder");
        let elsewhere = Conflict { file: "e0.ics".into(), copy: a.state() };
        assert!(settle(&folder, &a.state(), &elsewhere, Settle::Theirs).is_err());
        settle(&folder, &a.state(), &made[0], how).unwrap();
        assert_eq!(conflicts(&a.state()).unwrap(), []);
        a.sync();
        let data = data.lock().unwrap();
        assert_eq!(data.items["e0.ics"].1, event("e0", there));
        assert_eq!(data.items.len(), count);
        if let Some((_, (_, other))) = data.items.iter().find(|(n, _)| *n != "e0.ics") {
            assert!(other.contains("SUMMARY:mine") && !other.contains("UID:e0"));
        }
    }
}

#[test]
fn taking_a_collection_out_of_sync() {
    let (data, a, _) = start(3);
    a.sync();
    a.write("e0.ics", &event("e0", "not sent"));
    let folder = a.base.join("folder");
    assert_eq!(stop_syncing(&folder, &a.state(), false).unwrap(), ["e0.ics"]);
    assert_eq!(a.files().len(), 1);
    assert_eq!(a.status(), Status::default());
    assert_eq!(data.lock().unwrap().items.len(), 3);

    let (_, b, _) = start(3);
    b.sync();
    assert_eq!(stop_syncing(&b.base.join("folder"), &b.state(), true).unwrap(), [""; 0]);
    assert_eq!(b.files().len(), 3);
}

// What an independent review found on 2026-12-23, one test for each.

#[test]
fn an_answer_lost_on_the_way_does_not_double_a_file() {
    for name in ["Team lunch.ics", "Größe.ics", "plain.ics", "a\u{1}b.ics"] {
        let (data, a, _) = start(1);
        a.sync();
        a.write(name, &event("u1", "v1"));
        // Under its own name, or the one made for it.
        let there = |data: &Shared| data.lock().unwrap().items.iter().find(|(_, i)| i.1.contains("UID:u1")).map(|(n, i)| (n.clone(), i.1.clone()));
        a.sync();
        let (on_server, _) = there(&data).unwrap();
        data.lock().unwrap().delete(&on_server);
        a.sync();
        a.write(name, &event("u1", "v1"));
        data.lock().unwrap().lose_answer = Some(on_server.clone());
        assert!(a.try_sync(false).is_err());
        assert_eq!(there(&data).unwrap().0, on_server);
        assert_eq!(a.sync(), nothing(), "{name:?}");
        assert_eq!(a.files().len(), 2, "{name:?}: {:?}", a.files().keys());
        a.write(name, &event("u1", "edited"));
        assert_eq!(a.sync().sent, [name]);
        assert_eq!(there(&data).unwrap().1, event("u1", "edited"));

        // The state is lost.
        fs::remove_file(a.state()).unwrap();
        assert_eq!(a.sync(), nothing(), "{name:?}");
        assert_eq!((a.files().len(), data.lock().unwrap().items.len()), (2, 2));
    }
}

#[test]
fn a_file_named_like_an_item_with_another_file() {
    let (data, a, _) = start(1);
    data.lock().unwrap().put("Team lunch.ics", &event("theirs", "x"));
    a.sync();
    a.write("Team lunch.ics", &event("mine", "x"));
    for _ in 0..2 {
        a.sync();
        assert_eq!((a.files().len(), data.lock().unwrap().items.len(), a.copies().len()), (3, 3, 0));
    }
    a.write("Team lunch.ics", &event("mine", "edited"));
    a.sync();
    assert!(data.lock().unwrap().items.values().any(|i| i.1 == event("mine", "edited")));
}

#[test]
fn another_folder_is_no_folder_with_everything_removed() {
    for n in [1usize, 2, 5] {
        let (data, a, _) = start(n);
        a.sync();
        fs::remove_dir_all(a.folder()).unwrap();
        if n > 1 {
            data.lock().unwrap().put("e1.ics", &event("e1", "edited there"));
        }
        for _ in 0..2 {
            assert_eq!(a.sync_with(Answer::None).unwrap_err(), Error::OtherFolder);
            assert_eq!(a.sync_with(Answer::Remove { side: SERVER }).unwrap_err(), Error::OtherFolder);
            assert_eq!(a.status().last_error.unwrap().code, "other-folder");
            // An empty folder in its place, as where a drive is missing.
            let _ = fs::create_dir(a.folder());
        }
        assert_eq!((data.lock().unwrap().items.len(), a.files().len()), (n, 0));
        a.sync_with(Answer::UseThisFolder).unwrap();
        assert_eq!((a.files().len(), data.lock().unwrap().items.len()), (n, n));
        // A person removing a single file is not asked.
        fs::remove_file(a.file("e0.ics")).unwrap();
        assert_eq!(a.sync_with(Answer::None).unwrap().removed_there, ["e0.ics"]);
    }
    // Everything there but the mark: nothing to ask.
    let (_, a, _) = start(3);
    a.sync();
    fs::remove_file(a.file(".hewn-sync")).unwrap();
    assert_eq!((a.sync(), a.sync()), (nothing(), nothing()));
}

#[test]
fn an_empty_list_asks_even_when_an_edit_comes_back() {
    for n in [2, 5] {
        let (data, a, _) = start(n);
        // Without tokens, so that only the share counts.
        data.lock().unwrap().no_tokens = true;
        a.sync();
        a.write("e1.ics", &event("e1", "edited here"));
        data.lock().unwrap().items.clear();
        assert!(matches!(a.try_sync(false), Err(Error::ManyRemovals { side: HERE, .. })));
        assert_eq!(a.files().len(), n);
    }
}

#[test]
fn a_folder_has_one_collection() {
    let (_, a, address) = start(3);
    a.sync();
    let mut b = Computer::new(&address);
    b.collection.url = format!("{address}cal//");
    let other = |answer| sync_folder(&b.client, &b.collection, &a.folder(), &b.state(), answer);
    assert_eq!(other(Answer::None).unwrap_err(), Error::FolderTaken);
    assert_eq!(a.sync(), nothing());
    // Free again after the first has left.
    stop_syncing(&a.folder(), &a.state(), true).unwrap();
    assert_ne!(other(Answer::None).err(), Some(Error::FolderTaken));
}

#[test]
fn an_edit_the_server_took_and_did_not_keep() {
    let (data, a, _) = start(3);
    a.sync();
    data.lock().unwrap().swallows = true;
    a.write("e0.ics", &event("e0", "my edit"));
    for _ in 0..2 {
        assert_eq!(a.sync().problems, [Problem { file: "e0.ics".into(), reason: ProblemReason::NotDelivered }]);
        assert_eq!(a.text("e0.ics"), event("e0", "my edit"));
    }
    // Another version arrives before it could be sent again.
    a.write("new.ics", &event("new", "mine"));
    a.sync();
    data.lock().unwrap().swallows = false;
    data.lock().unwrap().put("new.ics", &event("new", "theirs"));
    a.sync();
    assert_eq!(data.lock().unwrap().items["e0.ics"].1, event("e0", "my edit"));
    assert_eq!((a.text("new.ics"), a.copies()), (event("new", "theirs"), vec![event("new", "mine")]));
}

#[test]
fn a_yes_is_for_the_items_in_the_question() {
    let (data, a, _) = start(20);
    a.sync();
    for i in 0..6 {
        fs::remove_file(a.file(&format!("e{i}.ics"))).unwrap();
    }
    assert_eq!(a.sync_with(Answer::None).unwrap_err(), Error::ManyRemovals { side: SERVER, removed: 6, total: 20 });
    // While the person thinks, more go.
    for i in 6..14 {
        fs::remove_file(a.file(&format!("e{i}.ics"))).unwrap();
    }
    assert_eq!(a.sync_with(Answer::Remove { side: SERVER }).unwrap_err(), Error::ManyRemovals { side: SERVER, removed: 8, total: 20 });
    assert_eq!(data.lock().unwrap().items.len(), 20);
    assert_eq!(a.sync_with(Answer::Remove { side: SERVER }).unwrap().removed_there.len(), 14);
}

#[test]
fn several_items_in_one_file_are_not_sent() {
    let (data, a, _) = start(1);
    a.sync();
    let two = event("a", "x").replace("END:VCALENDAR\r\n", "") + event("b", "y").split_once("PRODID:-//Hewn//Test//EN\r\n").unwrap().1;
    a.write("import.ics", &two);
    for _ in 0..2 {
        assert_eq!(a.sync().problems, [Problem { file: "import.ics".into(), reason: ProblemReason::SeveralItems }]);
    }
    assert_eq!((a.text("import.ics"), data.lock().unwrap().items.len()), (two, 1));
}

#[test]
fn nothing_is_settled_in_a_stand_in_for_the_folder() {
    let (data, a, _) = start(3);
    a.sync();
    a.write("e0.ics", &event("e0", "mine"));
    data.lock().unwrap().put("e0.ics", &event("e0", "theirs"));
    data.lock().unwrap().delete("e1.ics");
    let made = a.sync().conflicts;
    let removed = removed_files(&a.state()).unwrap();
    a.swap("drive", None);
    for how in [Settle::Mine, Settle::Both] {
        assert_eq!(settle(&a.folder(), &a.state(), &made[0], how).unwrap_err(), Error::OtherFolder);
    }
    assert_eq!(put_back(&a.folder(), &a.state(), &removed[0]).unwrap_err(), Error::OtherFolder);
    assert_eq!(stop_syncing(&a.folder(), &a.state(), false).unwrap_err(), Error::OtherFolder);
    assert_eq!((a.copies().len(), a.removed().len(), a.files().len()), (1, 1, 0));
}

#[test]
fn someone_is_quicker() {
    // Between the list and the removal.
    let (data, a, _) = start(3);
    a.sync();
    fs::remove_file(a.file("e0.ics")).unwrap();
    data.lock().unwrap().quicker = Some((1, |d| d.put("e0.ics", &event("e0", "newer"))));
    assert_eq!(a.sync().removed_there, [""; 0]);
    assert_eq!((a.text("e0.ics"), data.lock().unwrap().items.len()), (event("e0", "newer"), 3));

    // Between the list and a new item of the same name.
    a.write("new.ics", &event("new", "mine"));
    data.lock().unwrap().quicker = Some((1, |d| d.put("new.ics", &event("new", "theirs"))));
    a.sync();
    assert_eq!(data.lock().unwrap().items["new.ics"].1, event("new", "theirs"));
    assert_eq!((a.text("new.ics"), a.copies()), (event("new", "theirs"), vec![event("new", "mine")]));

    // Between the list and an edit.
    a.write("e1.ics", &event("e1", "mine"));
    data.lock().unwrap().quicker = Some((1, |d| d.put("e1.ics", &event("e1", "theirs"))));
    a.sync();
    assert_eq!((data.lock().unwrap().items["e1.ics"].1.clone(), a.copies().len()), (event("e1", "theirs"), 2));
}

#[test]
fn a_renamed_and_edited_file_is_the_same_item() {
    let (data, a, _) = start(3);
    data.lock().unwrap().one_uid = true;
    a.sync();
    fs::remove_file(a.file("e0.ics")).unwrap();
    a.write("Lunch.ics", &event("e0", "edited"));
    let report = a.sync();
    assert_eq!((report.sent, report.removed_there, report.problems), (vec!["Lunch.ics".to_owned()], vec![], vec![]));
    assert_eq!(data.lock().unwrap().items["e0.ics"].1, event("e0", "edited"));
}

#[test]
fn a_server_that_keeps_less_than_it_was_given() {
    let (data, a, _) = start(0);
    let mut a = a;
    a.collection.collection_type = CollectionType::AddressBook;
    a.sync();
    data.lock().unwrap().keeps_first = true;
    let card = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:a\r\nFN:A\r\nBEGIN:X-PART\r\nEND:X-PART\r\nNOTE:long\r\nEND:VCARD\r\n";
    a.write("a.vcf", card);
    a.sync();
    assert_eq!(a.copies(), [""; 0]);
    // The server drops the inner part and the note.
    data.lock().unwrap().put("a.vcf", "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:a\r\nFN:A\r\nEND:VCARD\r\n");
    a.sync();
    a.write("b.vcf", &card.replace("UID:a", "UID:b"));
    data.lock().unwrap().quicker = Some((2, |d| d.put("b.vcf", "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:b\r\nFN:A\r\nEND:VCARD\r\n")));
    a.sync();
    assert_eq!(a.copies(), [card.replace("UID:a", "UID:b")]);
}

#[test]
fn a_sent_version_replaced_before_it_was_seen_there() {
    let (data, a, _) = start(1);
    a.sync();
    a.write("new.ics", &event("new", "mine"));
    a.sync();
    data.lock().unwrap().put("new.ics", &event("new", "changed on the phone"));
    let report = a.sync();
    assert_eq!((report.received.len(), report.conflicts.len(), a.removed().len()), (1, 0, 0));
    let replaced = replaced_files(&a.state()).unwrap();
    assert_eq!(fs::read_to_string(&replaced[0].copy).unwrap(), event("new", "mine"));
    delete_copies(&a.state()).unwrap();
    assert_eq!(replaced_files(&a.state()).unwrap(), []);
}

#[test]
fn a_new_file_the_server_was_not_seen_to_have_stays_when_stopping() {
    let (data, a, _) = start(1);
    a.sync();
    data.lock().unwrap().swallows = true;
    a.write("new.ics", &event("new", "only one"));
    a.sync();
    assert_eq!(stop_syncing(&a.folder(), &a.state(), false).unwrap(), ["new.ics"]);
    assert_eq!((a.text("new.ics"), a.removed().len()), (event("new", "only one"), 1));
}

#[test]
fn what_the_server_may_not_have_stays_when_stopping() {
    let gone = ["e0.ics", "e1.ics", "e2.ics", "e3.ics", "e4.ics", "e5.ics"];
    let asked = || {
        let (data, a, address) = start(8);
        a.sync();
        gone.iter().for_each(|f| data.lock().unwrap().delete(f));
        assert!(a.try_sync(false).is_err());
        (data, a, address)
    };
    // The question is open.
    let (_, a, _) = asked();
    assert_eq!(stop_syncing(&a.folder(), &a.state(), false).unwrap(), gone);
    // It is answered, but nothing came of it yet.
    let (data, a, _) = asked();
    data.lock().unwrap().requests_left = Some(0);
    assert!(a.sync_with(Answer::Restore { side: HERE }).is_err());
    assert_eq!(a.status().question, None);
    assert_eq!(stop_syncing(&a.folder(), &a.state(), false).unwrap(), gone);
    assert_eq!((a.files().len(), a.removed().len()), (6, 2));
    // Sent, and not seen there since.
    let (_, a, _) = start(1);
    a.sync();
    a.write("new.ics", &event("new", "x"));
    a.sync();
    assert_eq!(stop_syncing(&a.folder(), &a.state(), false).unwrap(), ["new.ics"]);
}

#[test]
fn a_mark_one_ahead_and_a_folder_in_use() {
    let (_, a, address) = start(3);
    a.sync();
    a.write("e0.ics", &event("e0", "edited"));
    // Cut off between the mark and the state.
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(a.state()).unwrap()).unwrap();
    json["folder"]["count"] = (json["folder"]["count"].as_u64().unwrap() - 1).into();
    fs::write(a.state(), json.to_string()).unwrap();
    assert_eq!(a.sync().sent, ["e0.ics"]);

    let mark = fs::OpenOptions::new().read(true).write(true).open(a.file(".hewn-sync")).unwrap();
    mark.try_lock().unwrap();
    assert_eq!(a.sync_with(Answer::None).unwrap_err(), Error::AlreadyRunning);
    let b = Computer::new(&address);
    assert_eq!(sync_folder(&b.client, &b.collection, &a.folder(), &b.state(), Answer::UseThisFolder).unwrap_err(), Error::AlreadyRunning);
    mark.unlock().unwrap();
    a.sync();
}

#[test]
fn a_folder_put_back_from_a_backup() {
    let (data, a, _) = start(4);
    a.sync();
    assert!(std::process::Command::new("cp").arg("-a").arg(a.folder()).arg(a.base.join("backup")).status().unwrap().success());
    data.lock().unwrap().put("e0.ics", &event("e0", "newer"));
    a.write("e1.ics", &event("e1", "newer"));
    a.sync();
    a.swap("broken", Some("backup"));
    assert_eq!(a.sync_with(Answer::None).unwrap_err(), Error::OtherFolder);
    a.sync_with(Answer::UseThisFolder).unwrap();
    for name in ["e0", "e1"] {
        assert_eq!(data.lock().unwrap().items[&format!("{name}.ics")].1, event(name, "newer"));
        assert_eq!(a.text(&format!("{name}.ics")), event(name, "newer"));
    }
    assert_eq!(a.copies().len(), 2);
}

#[test]
fn removed_files_can_be_put_back() {
    let (data, a, _) = start(4);
    a.sync();
    data.lock().unwrap().delete("e0.ics");
    a.sync();
    let removed = removed_files(&a.state()).unwrap();
    assert_eq!((removed.len(), removed[0].file.as_str(), a.removed()), (1, "e0.ics", vec![event("e0", "first")]));
    a.write("e0.ics", &event("other", "x"));
    put_back(&a.folder(), &a.state(), &removed[0]).unwrap();
    assert_eq!((a.removed().len(), a.text("e0-2.ics")), (0, event("e0", "first")));
    a.sync();
    assert_eq!(data.lock().unwrap().items.len(), 5);

    // They go for good after a month.
    data.lock().unwrap().delete("e1.ics");
    a.sync();
    let base = a.base.join("state/calendar.json.removed");
    let group = fs::read_dir(&base).unwrap().next().unwrap().unwrap().file_name().into_string().unwrap();
    let (at, rest) = group.split_once('-').unwrap();
    let age = |days: u64| format!("{}-{rest}", at.parse::<u64>().unwrap() - days * 24 * 60 * 60);
    fs::rename(base.join(&group), base.join(age(29))).unwrap();
    a.change_state(|state| state["clock"]["since"] = 1.into());
    a.sync();
    assert_eq!(a.removed().len(), 1);
    fs::rename(base.join(age(29)), base.join(age(31))).unwrap();
    a.sync();
    assert_eq!(a.removed().len(), 0);
}

#[test]
fn a_server_that_counts_past_a_restored_backup_is_found_out() {
    let (data, a, _) = start(12);
    a.sync();
    // Rolled back without a word, and counting on.
    data.lock().unwrap().items.remove("e5.ics");
    data.lock().unwrap().put("e1.ics", &event("e1", "later"));
    assert_eq!(a.sync().removed_here, [""; 0]);
    // A week later the whole list is read.
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(a.state()).unwrap()).unwrap();
    json["last_whole_list"] = (json["last_whole_list"].as_u64().unwrap() - 8 * 24 * 60 * 60).into();
    fs::write(a.state(), json.to_string()).unwrap();
    assert_eq!(a.sync_with(Answer::None).unwrap_err(), Error::ManyRemovals { side: HERE, removed: 1, total: 12 });
    assert_eq!(a.sync_with(Answer::Restore { side: HERE }).unwrap().sent, ["e5.ics"]);
    assert_eq!(a.sync(), nothing());
}

#[test]
fn an_answer_is_for_one_side() {
    let (data, a, _) = start(16);
    a.sync();
    for i in 0..6 {
        data.lock().unwrap().delete(&format!("e{i}.ics"));
        fs::remove_file(a.file(&format!("e{}.ics", i + 6))).unwrap();
    }
    let here = Error::ManyRemovals { side: HERE, removed: 6, total: 16 };
    let server = Error::ManyRemovals { side: SERVER, removed: 6, total: 16 };
    assert_eq!(a.sync_with(Answer::None).unwrap_err(), here);
    assert_eq!(a.sync_with(Answer::Remove { side: HERE }).unwrap_err(), server);
    assert_eq!((a.files().len(), data.lock().unwrap().items.len()), (10, 10));
    // The first answer is remembered while the second question waits.
    assert_eq!(a.sync_with(Answer::None).unwrap_err(), server);
    let report = a.sync_with(Answer::Restore { side: SERVER }).unwrap();
    assert_eq!((report.removed_here.len(), report.received.len(), report.removed_there.len()), (6, 6, 0));
    assert_eq!((a.files().len(), data.lock().unwrap().items.len()), (10, 10));
}

#[test]
fn stopping_part_way_removes_nothing_on_the_server() {
    let (data, a, _) = start(30);
    a.sync();
    fs::remove_file(a.file("e14.ics")).unwrap();
    fs::create_dir(a.file("e14.ics")).unwrap();
    a.write("e2.ics", &event("e2", "not sent"));
    a.write("new.ics", &event("new", "never sent"));
    assert_eq!(stop_syncing(&a.folder(), &a.state(), false).unwrap(), ["e14.ics", "e2.ics", "new.ics"]);
    assert!(a.file("e14.ics").is_dir() && !a.file("e3.ics").exists());

    // Cut short right after it began, then synced again.
    let (data2, b, _) = start(30);
    b.sync();
    fs::rename(b.state(), b.base.join("state/calendar.json.stopping")).unwrap();
    for i in 0..7 {
        fs::remove_file(b.file(&format!("e{i}.ics"))).unwrap();
    }
    assert_eq!(b.sync().received.len(), 7);
    assert_eq!((data.lock().unwrap().items.len(), data2.lock().unwrap().items.len()), (30, 30));

    // Or stopped again: it goes on.
    fs::rename(b.state(), b.base.join("state/calendar.json.stopping")).unwrap();
    assert_eq!(stop_syncing(&b.folder(), &b.state(), false).unwrap(), [""; 0]);
    assert!(!b.folder().exists());
}

#[test]
fn a_large_file_is_kept_whole() {
    let (data, _, address) = start(1);
    let a = Computer::with(&address, Options { max_item: 10_000, ..Options::default() });
    a.sync();
    let mine = event("e0", &format!("{}THE END", "x".repeat(200_000)));
    a.write("e0.ics", &mine);
    let report = a.sync();
    assert_eq!(report.problems, [Problem { file: "e0.ics".into(), reason: ProblemReason::TooLarge }]);
    data.lock().unwrap().put("e0.ics", &event("e0", "theirs"));
    a.sync();
    assert_eq!((a.text("e0.ics"), a.copies()), (event("e0", "theirs"), vec![mine]));
}

#[test]
fn a_merge_made_by_hand_survives_settling() {
    let (data, a, _) = start(1);
    a.sync();
    a.write("e0.ics", &event("e0", "mine"));
    data.lock().unwrap().put("e0.ics", &event("e0", "theirs"));
    let made = a.sync().conflicts;
    a.write("e0.ics", &event("e0", "merged by hand"));
    settle(&a.folder(), &a.state(), &made[0], Settle::Mine).unwrap();
    assert_eq!((a.text("e0.ics"), a.copies()), (event("e0", "mine"), vec![event("e0", "merged by hand")]));
}

#[test]
fn a_list_cut_off_removes_nothing() {
    let (data, a, _) = start(20);
    data.lock().unwrap().no_tokens = true;
    a.sync();
    data.lock().unwrap().list_only = Some(16);
    assert_eq!(a.try_sync(true).unwrap_err(), Error::TooLarge);
    assert_eq!(a.files().len(), 20);
}

#[test]
fn what_the_server_calls_removed_is_looked_for() {
    let (data, a, _) = start(3);
    a.sync();
    data.lock().unwrap().lies = true;
    data.lock().unwrap().put("e0.ics", &event("e0", "made again"));
    let report = a.sync();
    assert_eq!((report.received.len(), report.removed_here.len()), (1, 0));
}

#[test]
fn an_edit_of_an_item_that_vanished_quietly_is_sent() {
    let (data, a, _) = start(3);
    a.sync();
    data.lock().unwrap().items.remove("e0.ics");
    a.write("e0.ics", &event("e0", "my edit"));
    assert_eq!(a.sync().problems, [Problem { file: "e0.ics".into(), reason: ProblemReason::NotDelivered }]);
    assert_eq!(a.status().problems, [StoredProblem { file: "e0.ics".into(), code: "not-delivered".into() }]);
    assert_eq!(a.sync().sent, ["e0.ics"]);
    assert_eq!(data.lock().unwrap().items["e0.ics"].1, event("e0", "my edit"));
    assert_eq!(a.status().problems, []);
}

#[test]
fn many_small_removals_are_counted_together() {
    let (data, a, _) = start(400);
    a.sync();
    let mut asked = false;
    for i in 0..400 {
        fs::remove_file(a.file(&format!("e{i}.ics"))).unwrap();
        if i % 10 == 9
            && let Err(e) = a.sync_with(Answer::None)
        {
            assert!(matches!(e, Error::ManyRemovals { side: Side::Server, .. }));
            asked = true;
            break;
        }
    }
    assert!(asked && data.lock().unwrap().items.len() >= 350);
    // Agreeing settles it, and the count starts anew.
    a.try_sync(true).unwrap();
    fs::remove_file(a.file("e399.ics")).unwrap();
    assert_eq!(a.sync_with(Answer::None).unwrap().removed_there.len(), 1);

    let (_, b, _) = start(4);
    b.sync();
    for i in 0..3 {
        fs::remove_file(b.file(&format!("e{i}.ics"))).unwrap();
    }
    assert!(b.sync_with(Answer::None).is_err());
}

#[test]
fn a_link_or_folder_in_place_of_a_file_changes_nothing() {
    let (data, a, _) = start(4);
    a.sync();
    fs::rename(a.file("e0.ics"), a.base.join("moved")).unwrap();
    std::os::unix::fs::symlink(a.base.join("moved"), a.file("e0.ics")).unwrap();
    fs::remove_file(a.file("e1.ics")).unwrap();
    fs::create_dir(a.file("e1.ics")).unwrap();
    data.lock().unwrap().put("e0.ics", &event("e0", "edited there"));
    data.lock().unwrap().delete("e1.ics");
    let problem = |f: &str| Problem { file: f.into(), reason: ProblemReason::NotAFile };
    for _ in 0..2 {
        assert_eq!(a.sync().problems, [problem("e0.ics"), problem("e1.ics")]);
    }
    assert_eq!(fs::read_to_string(a.base.join("moved")).unwrap(), event("e0", "first"));
    assert!(a.file("e1.ics").is_dir());
    // Out of the way again, the change there arrives after all.
    fs::remove_file(a.file("e0.ics")).unwrap();
    fs::remove_dir(a.file("e1.ics")).unwrap();
    a.sync();
    assert_eq!(a.text("e0.ics"), event("e0", "edited there"));
    assert_eq!(data.lock().unwrap().items.len(), 3);
}

#[test]
fn a_file_back_before_its_item_is_removed() {
    let (data, a, _) = start(3);
    a.sync();
    let (file, text) = (a.file("e0.ics"), event("e0", "saved again"));
    fs::remove_file(&file).unwrap();
    data.lock().unwrap().hook = Some(Box::new(move || fs::write(file, text).unwrap()));
    assert_eq!(a.sync().removed_there, [""; 0]);
    assert_eq!(a.sync().sent, ["e0.ics"]);
    assert_eq!(data.lock().unwrap().items["e0.ics"].1, event("e0", "saved again"));
}

#[test]
fn an_edit_made_while_the_sync_runs() {
    // The server changed or removed it; the edit comes after the scan.
    for gone in [false, true] {
        let (data, a, _) = start(3);
        a.sync();
        let file = a.file("e0.ics");
        match gone {
            true => data.lock().unwrap().delete("e0.ics"),
            false => data.lock().unwrap().put("e0.ics", &event("e0", "theirs")),
        }
        data.lock().unwrap().hook = Some(Box::new(move || fs::write(file, event("e0", "just now")).unwrap()));
        a.sync();
        a.sync();
        let kept = if gone { data.lock().unwrap().items["e0.ics"].1.clone() } else { a.copies()[0].clone() };
        assert_eq!(kept, event("e0", "just now"));
    }
}

#[test]
fn a_pipe_does_not_block() {
    let (data, a, _) = start(1);
    a.sync();
    for name in ["new.ics", "e0.ics"] {
        let _ = fs::remove_file(a.file(name));
        assert!(std::process::Command::new("mkfifo").arg(a.file(name)).status().unwrap().success());
        data.lock().unwrap().put(name, &event(name.trim_end_matches(".ics"), "x"));
    }
    let start = std::time::Instant::now();
    let report = a.sync();
    assert!(start.elapsed().as_secs() < 5);
    assert_eq!(report.problems, [Problem { file: "e0.ics".into(), reason: ProblemReason::NotAFile }]);
    // The new one gets another name.
    assert_eq!(report.received.len(), 1);
}

#[test]
fn one_odd_item_does_not_stop_the_collection() {
    // A name as long as the file system allows.
    let (data, a, _) = start(1);
    a.sync();
    let name = format!("{}.ics", "n".repeat(250));
    a.write(&name, &event("long", "x"));
    a.sync();
    data.lock().unwrap().put(&name, &event("long", "changed there"));
    a.write("e0.ics", &event("e0", "changed here"));
    let report = a.sync();
    assert_eq!((report.received, report.sent, report.problems), (vec![name], vec!["e0.ics".to_owned()], vec![]));

    // A folder with the name of a new item.
    fs::create_dir(a.file("new.ics")).unwrap();
    data.lock().unwrap().put("new.ics", &event("new", "x"));
    assert_eq!(a.sync().received.len(), 1);

    // A name with a control character, in a list and without tokens.
    let (data, a, _) = start(3);
    (data.lock().unwrap().no_tokens, data.lock().unwrap().weird) = (true, true);
    let report = a.sync();
    assert_eq!((report.received.len(), report.problems), (3, vec![Problem { file: String::new(), reason: ProblemReason::UnusableName }]));

    // One the server fails over, even among others.
    let (data, a, _) = start(20);
    data.lock().unwrap().poison = Some("e7.ics".into());
    let report = a.sync();
    assert_eq!((report.received.len(), report.problems), (19, vec![Problem { file: "e7.ics".into(), reason: ProblemReason::Server(Error::Status(500)) }]));
    data.lock().unwrap().poison = None;
    assert_eq!(a.sync().received, ["e7.ics"]);
}

#[test]
fn a_file_that_cannot_be_read() {
    use std::os::unix::fs::PermissionsExt;
    let (data, a, _) = start(3);
    a.sync();
    fs::set_permissions(a.file("e0.ics"), fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(a.file("e0.ics")).is_ok() {
        return; // root reads everything
    }
    data.lock().unwrap().put("e1.ics", &event("e1", "there"));
    let report = a.sync();
    assert_eq!((report.received, report.problems.len()), (vec!["e1.ics".to_owned()], 1));
    assert_eq!(data.lock().unwrap().items.len(), 3);
    fs::set_permissions(a.file("e0.ics"), fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn a_full_server_still_gives() {
    let (data, a, _) = start(3);
    a.sync();
    data.lock().unwrap().full = true;
    a.write("e0.ics", &event("e0", "here"));
    data.lock().unwrap().put("e1.ics", &event("e1", "there"));
    assert_eq!(a.try_sync(false).unwrap_err(), Error::ServerFull);
    assert_eq!(a.text("e1.ics"), event("e1", "there"));
    data.lock().unwrap().full = false;
    assert_eq!(a.sync().sent, ["e0.ics"]);
}

#[test]
fn both_versions_even_when_one_is_not_utf8() {
    let (data, a, _) = start(1);
    a.sync();
    let mut mine = event("e0", "caf#").into_bytes();
    *mine.iter_mut().find(|b| **b == b'#').unwrap() = 0xE9;
    fs::write(a.file("e0.ics"), &mine).unwrap();
    data.lock().unwrap().put("e0.ics", &event("e0", "theirs"));
    let made = a.sync().conflicts;
    settle(&a.folder(), &a.state(), &made[0], Settle::Both).unwrap();
    let all: Vec<Vec<u8>> = fs::read_dir(a.folder()).unwrap().map(|e| fs::read(e.unwrap().path()).unwrap()).collect();
    assert!(all.iter().any(|f| f.windows(5).any(|w| w == b"caf\xE9\r")));
}

#[test]
fn a_state_with_impossible_times() {
    let (_, a, _) = start(1);
    a.sync();
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(a.state()).unwrap()).unwrap();
    json["last_success"] = u64::MAX.into();
    json["removed_there"]["since"] = u64::MAX.into();
    fs::write(a.state(), json.to_string()).unwrap();
    a.status();
    a.sync();
}

#[test]
fn after_a_crash_nothing_is_left_or_lost() {
    use std::os::unix::fs::PermissionsExt;
    let (data, a, _) = start(2);
    a.sync();
    // Half written; done with; and an edit that had just made room for e0.
    let hash = |file: &str| {
        let json: serde_json::Value = serde_json::from_slice(&fs::read(a.state()).unwrap()).unwrap();
        json["items"][file]["sha256"].as_str().unwrap().to_owned()
    };
    let on_its_way = |contents: &str, file: &str, n: u32| {
        use sha2::Digest;
        let name: String = sha2::Sha256::digest(file).iter().take(8).map(|b| format!("{b:02x}")).collect();
        format!(".hewn-sync-{}-{name}-{n}.tmp", hash(contents))
    };
    a.write(".hewn-sync.part", "half");
    a.write(".hewn-sync.7.part", "half");
    a.write(&on_its_way("e1.ics", "e1.ics", 0), &event("e1", "first"));
    a.write(&on_its_way("e0.ics", "e0.ics", 0), &event("e0", "an edit"));
    // One that cannot be read stops nothing.
    std::os::unix::fs::symlink("nowhere", a.file(&on_its_way("e0.ics", "e0.ics", 1))).unwrap();
    assert_eq!(a.sync(), nothing());
    assert_eq!(conflicts(&a.state()).unwrap()[0].file, "e0.ics");
    assert_eq!(a.copies(), [event("e0", "an edit")]);
    let names: Vec<_> = fs::read_dir(a.folder()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names.len(), 4, "{names:?}");
    // Cut off between moving a file out of the way and the new one in: the
    // file comes back, edited or not.
    for text in [event("e1", "first"), event("e1", "edited")] {
        fs::remove_file(a.file("e1.ics")).unwrap();
        a.write(&on_its_way("e0.ics", "e1.ics", 0), &text);
        a.sync();
        assert_eq!(a.text("e1.ics"), text);
    }
    // Nobody else on the computer sees the names of the files.
    for folder in [a.base.join("state"), a.base.join("state/calendar.json.conflicts")] {
        assert_eq!(fs::metadata(folder).unwrap().permissions().mode() & 0o777, 0o700);
    }
    assert_eq!(data.lock().unwrap().items.len(), 2);
}

/// Two computers and other apps change things at random, calendars and
/// contacts, with names of every sort. Connections break, answers get lost,
/// drives come and go, and the server forgets tokens, calls living items
/// removed, loses some without a word, refuses some, shortens some and
/// takes some without keeping them. In the end all agree, nothing goes
/// while a question is open, and each text ever written here was replaced
/// by someone who had seen it or is kept.
#[test]
fn everyone_agrees_in_the_end() {
    const NAMES: [&str; 9] = ["e0", "e1", "Team lunch", "Größe", "größe", "SAME", "same", "a & b %41", "x.y"];
    let number = |name: &str, or: u64| std::env::var(name).map_or(or, |s| s.parse().unwrap());
    let first = number("HEWN_SYNC_FIRST_SEED", 1);
    for seed in first..first + number("HEWN_SYNC_SEEDS", 40) {
        let mut random: u64 = seed;
        let mut next = |below: u64| {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            random % below
        };
        let contacts = seed % 2 == 0;
        let make = |name: &str, title: &str| match contacts {
            true => format!("BEGIN:VCARD\r\nVERSION:3.0\r\nUID:{name}\r\nFN:{title}\r\nBEGIN:X-PART\r\nX:1\r\nEND:X-PART\r\nEND:VCARD\r\n"),
            false => event(name, title),
        };
        let end = if contacts { "vcf" } else { "ics" };
        let data = Shared::default();
        let address = serve(&data);
        let computer = || {
            let mut c = Computer::new(&address);
            c.collection.collection_type = if contacts { CollectionType::AddressBook } else { CollectionType::Calendar };
            c
        };
        let computers = [computer(), computer()];
        let of = |c: &Computer, name: &str| c.files().into_iter().find(|(_, t)| t.contains(&format!("UID:{name}\r"))).map(|(f, _)| f);
        let on_server = |text: &str| data.lock().unwrap().items.values().any(|i| i.1 == text);
        // By whom, of which item, what.
        let mut unseen: Vec<(usize, &str, String)> = Vec::new();
        // On which computer the drive is away.
        let mut away = [false; 2];
        for step in 0..100 {
            let who = next(2) as usize;
            let c = &computers[who];
            let name = NAMES[next(9) as usize];
            let file = format!("{name}.{end}");
            let text = make(name, &format!("step {step}"));
            let what = next(12);
            if std::env::var_os("HEWN_SYNC_TRACE").is_some() {
                println!("{step}: computer {who} {name:?} action {what}, away {away:?}, files {:?}, copies {}", c.files().keys(), c.copies().len());
            }
            match what {
                0 | 1 if !away[who] => {
                    c.write(&of(c, name).unwrap_or(file), &text);
                    unseen.retain(|u| (u.0, u.1) != (who, name));
                    unseen.push((who, name, text));
                }
                2 if !away[who] => {
                    if let Some(file) = of(c, name) {
                        match next(3) {
                            0 => fs::rename(c.file(&file), c.file(&format!("moved {step}.{end}"))).unwrap(),
                            _ => {
                                fs::remove_file(c.file(&file)).unwrap();
                                unseen.retain(|u| (u.0, u.1) != (who, name));
                            }
                        }
                    }
                }
                3 => data.lock().unwrap().put(&file, &text),
                4 => {
                    let mut data = data.lock().unwrap();
                    if data.items.contains_key(&file) {
                        data.delete(&file);
                    }
                }
                5 => {
                    let mut data = data.lock().unwrap();
                    match next(12) {
                        0 => data.forgotten = data.count,
                        1 => data.no_tokens = !data.no_tokens,
                        2 => data.lies = !data.lies,
                        3 => drop(data.items.remove(&file)),
                        4 => drop(fs::remove_file(c.state())),
                        5 => data.lose_answer = Some(file),
                        6 => data.dislikes = (next(2) == 0).then_some((file, 500)),
                        7 => data.swallows = !data.swallows,
                        8 => data.own_names = !data.own_names,
                        9 => data.poison = (next(2) == 0).then_some(file),
                        10 => data.never_matches = !data.never_matches,
                        _ => data.full = !data.full,
                    }
                }
                6 => {
                    // The drive goes, or comes back.
                    match away[who] {
                        false => c.swap("drive", None),
                        true => {
                            let _ = fs::remove_dir_all(c.base.join("under"));
                            c.swap("under", Some("drive"));
                        }
                    }
                    away[who] = !away[who];
                }
                7 => {
                    if let Some(conflict) = conflicts(&c.state()).unwrap().first() {
                        let how = if next(2) == 0 { Settle::Mine } else { Settle::Both };
                        let text = fs::read_to_string(&conflict.copy).unwrap();
                        match settle(&c.folder(), &c.state(), conflict, how) {
                            // As if written now. (In a stand-in for the
                            // drive it goes when the drive comes back.)
                            Ok(()) if how == Settle::Mine && !away[who] => {
                                // An item of its own from "both" has none.
                                let uid = text.split("UID:").nth(1).and_then(|t| t.lines().next()).unwrap_or_default();
                                let name = NAMES.into_iter().find(|n| *n == uid).unwrap_or("another");
                                unseen.retain(|u| (u.0, u.1) != (who, name));
                                unseen.push((who, name, text));
                            }
                            Ok(()) => {}
                            Err(e) => {
                                assert_eq!(e, Error::OtherFolder);
                                assert!(conflict.copy.exists());
                            }
                        }
                    }
                }
                _ => {
                    data.lock().unwrap().requests_left = (next(3) == 0).then(|| next(8) as u32);
                    let before = (c.files(), data.lock().unwrap().count);
                    let mut result = c.sync_with(Answer::None);
                    loop {
                        let answer = match result {
                            Err(Error::ManyRemovals { side, .. }) if next(2) == 0 => Answer::Remove { side },
                            Err(Error::ManyRemovals { side, .. }) => Answer::Restore { side },
                            Err(Error::OtherFolder) => Answer::UseThisFolder,
                            _ => break,
                        };
                        assert_eq!((c.files(), data.lock().unwrap().count), before, "seed {seed}: done before the answer");
                        if next(3) == 0 {
                            break;
                        }
                        result = c.sync_with(answer);
                    }
                    if std::env::var_os("HEWN_SYNC_TRACE").is_some() {
                        println!("    {result:?}");
                    }
                    data.lock().unwrap().requests_left = None;
                    let copies = [c.copies(), c.removed()].concat();
                    let drive = c.base.join("drive");
                    let mut files: Vec<String> = c.files().into_values().collect();
                    if away[who] {
                        files.extend(fs::read_dir(drive).unwrap().map(|e| fs::read_to_string(e.unwrap().path()).unwrap()));
                    }
                    for (_, _, text) in unseen.iter().filter(|u| u.0 == who) {
                        assert!(copies.contains(text) || on_server(text) || files.contains(text), "seed {seed}, step {step}: lost {text}");
                    }
                    unseen.retain(|u| u.0 != who || !(copies.contains(&u.2) || on_server(&u.2)));
                }
            }
        }
        for (c, away) in computers.iter().zip(away) {
            if away {
                c.swap("last under", Some("drive"));
            }
        }
        {
            let mut data = data.lock().unwrap();
            (data.lies, data.swallows, data.full) = (false, false, false);
            (data.own_names, data.never_matches, data.poison) = (false, false, None);
            (data.lose_answer, data.dislikes) = (None, None);
            data.forgotten = data.count + 1;
        }
        // A day later: what was sent in vain is sent again.
        for c in &computers {
            if let Ok(state) = fs::read_to_string(c.state()) {
                let mut json: serde_json::Value = serde_json::from_str(&state).unwrap();
                for item in json["items"].as_object_mut().unwrap().values_mut() {
                    item["tried"] = 0.into();
                }
                fs::write(c.state(), json.to_string()).unwrap();
            }
        }
        for _ in 0..4 {
            for c in &computers {
                let report = c.try_sync(true).unwrap();
                if std::env::var_os("HEWN_SYNC_TRACE").is_some() {
                    println!("end: {report:?}");
                }
            }
        }
        for (who, _, text) in &unseen {
            let c = &computers[*who];
            let holding: Vec<PathBuf> = fs::read_dir(c.folder()).unwrap().map(|e| e.unwrap().path()).filter(|p| fs::read_to_string(p).is_ok_and(|t| t == *text)).collect();
            if !holding.is_empty() || replaced(c).contains(text) { println!("still here, seed {seed}: {holding:?}, replaced {}", replaced(c).contains(text)); }
            assert!(c.copies().contains(text) || c.removed().contains(text) || on_server(text), "seed {seed}: never sent {text}");
        }
        let sorted = |mut texts: Vec<String>| {
            texts.sort();
            texts
        };
        let there = sorted(data.lock().unwrap().items.values().map(|i| i.1.clone()).collect());
        for c in &computers {
            assert_eq!(sorted(c.files().into_values().collect()), there, "seed {seed}");
        }
        data.lock().unwrap().forgotten = 0;
        assert_eq!(computers[0].sync(), nothing(), "seed {seed}");
    }
}

/// Two computers with a real server.
#[test]
fn real_servers() {
    if std::env::var_os("HEWN_SYNC_TESTBED").is_none() {
        return;
    }
    for address in ["http://127.0.0.1:18901", "http://127.0.0.1:18902"] {
        let options = || Options { allow_plain_http_to_this_computer: true, ..Options::default() };
        let client = Client::new(address, "anna", &Secret::new("only-for-the-testbed"), options()).unwrap();
        let calendar = client.collections().unwrap().into_iter().find(|c| c.events && !c.read_only).unwrap();
        let (a, b) = (Computer::at(address, calendar.clone(), options()), Computer::at(address, calendar, options()));
        a.try_sync(true).unwrap();
        for file in a.files().keys() {
            fs::remove_file(a.file(file)).unwrap();
        }
        a.try_sync(true).unwrap();
        let run = std::process::id();
        let names: Vec<String> = (0..120).map(|i| format!("two computers {run} {i}.ics")).collect();
        for name in &names {
            a.write(name, &event(name, "made on a"));
        }
        assert_eq!(a.sync().sent.len(), 120, "{address}");
        b.sync();
        assert_eq!(b.files().len(), 120, "{address}");

        let on_b = b.files().into_iter().find(|(_, text)| text.contains(&format!("UID:{}\r", names[0]))).unwrap().0;
        a.write(&names[0], &event(&names[0], "a's"));
        b.write(&on_b, &event(&names[0], "b's"));
        assert_eq!(a.sync().conflicts.len(), 0);
        assert_eq!(b.sync().conflicts.len(), 1, "{address}");
        assert!(b.text(&on_b).contains("a's"));

        // Removed and made again between two syncs of the other computer.
        fs::remove_file(a.file(&names[1])).unwrap();
        a.sync();
        a.write(&names[1], &event(&names[1], "made again"));
        a.sync();
        let report = b.sync();
        assert_eq!((report.received.len(), report.removed_here.len()), (1, 0), "{address}: {report:?}");

        // The same appointment under a second name: servers refuse it.
        a.write("twin.ics", &event(&names[2], "twin"));
        println!("{address}: a second item with the same UID: {:?}", a.sync().problems);
        fs::remove_file(a.file("twin.ics")).unwrap();
        a.sync();
        b.sync();
        assert_eq!((a.sync(), b.sync()), (nothing(), nothing()), "{address}");
        // Radicale saves the lines in an order of its own.
        let lines = |text: String| {
            let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
            lines.sort();
            lines
        };
        let texts = |c: &Computer| c.files().into_values().map(lines).collect::<std::collections::BTreeSet<_>>();
        assert_eq!(texts(&a), texts(&b), "{address}");
    }
}

// What a second review found on the same day; its own tests, with the answers
// as they are now.

#[test]
fn r2_restore_on_server_then_refused_item_is_deleted_here() {
    let (data, a, _) = start(8);
    a.sync();
    for i in 0..8 { data.lock().unwrap().delete(&format!("e{i}.ics")); }
    assert!(a.try_sync(false).is_err());
    data.lock().unwrap().dislikes = Some(("e3.ics".into(), 500));
    let _ = a.sync_with(Answer::Restore { side: Side::ThisComputer }).unwrap();
    assert!(a.file("e3.ics").exists());
    let _ = a.sync_with(Answer::None);
    assert!(a.file("e3.ics").exists(), "the file the person asked to restore was deleted");
}

#[test]
fn r2_restore_here_then_undelivered_item_is_deleted_there() {
    let (data, a, _) = start(8);
    a.sync();
    for i in 0..8 { fs::remove_file(a.file(&format!("e{i}.ics"))).unwrap(); }
    assert!(a.try_sync(false).is_err());
    data.lock().unwrap().poison = Some("e3.ics".into());
    let _r = a.sync_with(Answer::Restore { side: Side::Server }).unwrap();
    data.lock().unwrap().poison = None;
    let _r = a.sync_with(Answer::None);
    assert!(data.lock().unwrap().items.contains_key("e3.ics"), "the item the person asked to restore was deleted on the server");
}

#[test]
fn r2_an_agreement_is_used_twice() {
    let (data, a, _) = start(10);
    a.sync();
    for i in 0..6 { fs::remove_file(a.file(&format!("e{i}.ics"))).unwrap(); }
    a.write("new.ics", &event("new", "x"));
    assert!(a.try_sync(false).is_err());
    data.lock().unwrap().full = true;
    assert_eq!(a.sync_with(Answer::Remove { side: Side::Server }).unwrap_err(), Error::ServerFull);
    assert_eq!(data.lock().unwrap().items.len(), 4);
    // The drive is not connected.
    fs::rename(a.folder(), a.base.join("away")).unwrap();
    fs::create_dir(a.folder()).unwrap();
    let _ = a.sync_with(Answer::None);
    assert_eq!(data.lock().unwrap().items.len(), 4, "removed on the server without a question");
}

#[test]
fn r2_a_file_with_several_contacts() {
    let data = Shared::default();
    let address = serve(&data);
    let mut a = Computer::new(&address);
    a.collection.collection_type = CollectionType::AddressBook;
    a.sync();
    data.lock().unwrap().keeps_first = true;
    let card = |n: &str| format!("BEGIN:VCARD\r\nVERSION:3.0\r\nUID:{n}\r\nFN:{n}\r\nN:{n};;;;\r\nEND:VCARD\r\n");
    let all: String = ["anna", "ben", "carla"].map(card).concat();
    a.write("contacts.vcf", &all);
    let _ = a.sync_with(Answer::None);
    assert!(a.text("contacts.vcf").contains("carla") || a.copies().iter().any(|c| c.contains("carla")), "contacts are gone: {}", a.text("contacts.vcf"));
}

#[test]
fn r2_an_accepted_item_that_was_never_kept() {
    let (data, a, _) = start(3);
    a.sync();
    data.lock().unwrap().swallows = true;
    a.write("new.ics", &event("new", "only copy"));
    let _ = a.sync_with(Answer::None);
    let _ = a.sync_with(Answer::None);
    assert!(a.file("new.ics").exists(), "the only copy was deleted");
}

#[test]
fn r2_a_drive_comes_back_with_old_files() {
    let (data, a, _) = start(3);
    a.sync();
    // Not connected; someone edits e0 elsewhere; the person has the files put back.
    fs::rename(a.folder(), a.base.join("drive")).unwrap();
    fs::create_dir(a.folder()).unwrap();
    data.lock().unwrap().put("e0.ics", &event("e0", "newer, made elsewhere"));
    assert!(a.sync_with(Answer::None).is_err());
    a.sync_with(Answer::UseThisFolder).unwrap();
    // Connected again.
    fs::rename(a.folder(), a.base.join("under the mount")).unwrap();
    fs::rename(a.base.join("drive"), a.folder()).unwrap();
    assert_eq!(a.sync_with(Answer::None).unwrap_err(), Error::OtherFolder);
    a.sync_with(Answer::UseThisFolder).unwrap();
    assert_eq!((a.text("e0.ics"), a.copies()), (event("e0", "newer, made elsewhere"), vec![event("e0", "first")]));
    assert_eq!(data.lock().unwrap().items["e0.ics"].1, event("e0", "newer, made elsewhere"), "old contents replaced newer ones on the server; copies: {:?}", a.copies());
}

#[test]
fn r2_the_folder_vanishes_during_a_sync() {
    let (data, a, _) = start(3);
    a.sync();
    let (folder, drive) = (a.folder(), a.base.join("drive"));
    let (f, d) = (folder.clone(), drive.clone());
    data.lock().unwrap().put("e0.ics", &event("e0", "newer, made elsewhere"));
    data.lock().unwrap().hook = Some(Box::new(move || { fs::rename(&f, &d).unwrap(); fs::create_dir(&f).unwrap(); }));
    let _ = a.sync_with(Answer::None);
    fs::rename(&folder, a.base.join("under the mount")).unwrap();
    fs::rename(&drive, &folder).unwrap();
    let _ = a.sync_with(Answer::None);
    assert_eq!(data.lock().unwrap().items["e0.ics"].1, event("e0", "newer, made elsewhere"), "old contents replaced newer ones on the server");
}

#[test]
fn r2_new_tag_same_contents() {
    let (data, a, _) = start(3);
    a.sync();
    a.write("e0.ics", &event("e0", "my edit"));
    data.lock().unwrap().put("e0.ics", &event("e0", "first"));
    let _r = a.sync();
    assert_eq!(a.text("e0.ics"), event("e0", "my edit"));
}

#[test]
fn r2_a_server_restored_from_a_backup() {
    let (data, a, _) = start(10);
    a.sync();
    a.write("n1.ics", &event("n1", "made today"));
    a.write("n2.ics", &event("n2", "made today"));
    a.sync();
    a.sync();
    { let mut d = data.lock().unwrap(); d.items.remove("n1.ics"); d.items.remove("n2.ics"); d.count = 10; d.log.truncate(10); }
    let _r = a.sync_with(Answer::None);
    assert!(a.file("n1.ics").exists(), "deleted for good, unasked; copies {:?}", a.copies());
}

#[test]
fn r2_plain_line_ends_and_a_lost_state() {
    let (_, a, _) = start(1);
    a.sync();
    a.write("lf.ics", &event("lf", "x").replace("\r\n", "\n"));
    assert_eq!(a.sync().sent, ["lf.ics"]);
    fs::remove_file(a.state()).unwrap();
    assert_eq!(a.sync().conflicts, []);
}

#[test]
fn r2_a_rename_removes_on_the_server() {
    let (data, a, _) = start(3);
    a.sync();
    fs::rename(a.file("e0.ics"), a.file("Lunch.ics")).unwrap();
    let _ = a.sync_with(Answer::None);
    // A server that then refuses the new one is left without the item.
    fs::rename(a.file("e1.ics"), a.file("Dinner.ics")).unwrap();
    data.lock().unwrap().dislikes = Some(("Dinner.ics".into(), 409));
    let _ = a.sync_with(Answer::None);
    assert!(data.lock().unwrap().items.values().any(|i| i.1.contains("UID:e1")));
}

#[test]
fn r2_settling_in_a_folder_that_is_not_there() {
    let (data, a, _) = start(3);
    a.sync();
    a.write("e0.ics", &event("e0", "mine"));
    data.lock().unwrap().put("e0.ics", &event("e0", "theirs"));
    let made = a.sync().conflicts;
    fs::rename(a.folder(), a.base.join("drive")).unwrap();
    let _ = settle(&a.folder(), &a.state(), &made[0], Settle::Mine);
    let _ = fs::rename(a.folder(), a.base.join("under the mount"));
    fs::rename(a.base.join("drive"), a.folder()).unwrap();
    a.sync();
    assert!(a.copies().contains(&event("e0", "mine")) || data.lock().unwrap().items["e0.ics"].1.contains("mine"));
}

#[test]
fn r2_a_server_that_gives_no_tags_ever() {
    let (data, a, _) = start(2);
    data.lock().unwrap().no_tags = true;
    a.sync();
    a.write("e0.ics", &event("e0", "mine"));
    // It cannot be sent safely: it stays, and is said to.
    for _ in 0..2 {
        let report = a.sync_with(Answer::None).unwrap();
        assert_eq!((report.problems, report.conflicts), (vec![Problem { file: "e0.ics".into(), reason: ProblemReason::NoVersions }], vec![]));
        assert_eq!(a.text("e0.ics"), event("e0", "mine"));
    }
    // New items are no trouble, and a removed one comes back.
    a.write("new.ics", &event("new", "x"));
    fs::remove_file(a.file("e1.ics")).unwrap();
    a.sync();
    assert!(a.file("e1.ics").exists() && data.lock().unwrap().items.len() == 3);
}

#[test]
fn r2_an_ordinary_removal_is_no_problem() {
    let (data, a, _) = start(8);
    a.sync();
    data.lock().unwrap().delete("e0.ics");
    let r = a.sync();
    assert_eq!((r.removed_here.len(), r.problems), (1, vec![]));
}

#[test]
fn r2_the_mount_point_was_filled_once() {
    let (data, a, _) = start(8);
    a.sync();
    let (drive, under) = (a.base.join("drive"), a.base.join("under"));
    // Once, the files were put back while the drive was away.
    fs::rename(a.folder(), &drive).unwrap();
    a.sync_with(Answer::UseThisFolder).unwrap();
    fs::rename(a.folder(), &under).unwrap();
    fs::rename(&drive, a.folder()).unwrap();
    a.try_sync(true).unwrap();
    // Life goes on with the drive.
    a.write("later.ics", &event("later", "made later"));
    a.write("e0.ics", &event("e0", "changed later"));
    a.sync();
    // The drive is away again.
    fs::rename(a.folder(), &drive).unwrap();
    fs::rename(&under, a.folder()).unwrap();
    let _ = a.sync_with(Answer::None);
    let d = data.lock().unwrap();
    assert!(d.items.contains_key("later.ics") && d.items["e0.ics"].1.contains("changed later"), "{:?}", d.items);
}


// Third review.

fn uid_of(text: &str) -> String {
    text.lines().find_map(|l| l.strip_prefix("UID:")).unwrap_or_default().trim().to_owned()
}

/// The server lost everything; the person sees the question and takes the
/// account out instead.
#[test]
fn r3_stop_syncing_after_the_server_lost_items() {
    let (data, a, _) = start(8);
    a.sync();
    data.lock().unwrap().items.clear();
    data.lock().unwrap().forgotten = u64::MAX;
    assert!(a.try_sync(false).is_err());
    let left = stop_syncing(&a.folder(), &a.state(), false).unwrap();
    println!("left {left:?} removed {:?}", a.removed().len());
    assert!(a.folder().exists() && a.files().len() == 8 || a.removed().len() == 8, "all copies are gone; left: {left:?}");
}

/// The same with "put them back" already answered and one refused.
#[test]
fn r3_stop_syncing_after_restore_refused() {
    let (data, a, _) = start(8);
    a.sync();
    for i in 0..8 { data.lock().unwrap().delete(&format!("e{i}.ics")); }
    assert!(a.try_sync(false).is_err());
    data.lock().unwrap().dislikes = Some(("e3.ics".into(), 500));
    a.sync_with(Answer::Restore { side: HERE }).unwrap();
    let left = stop_syncing(&a.folder(), &a.state(), false).unwrap();
    assert!(left.contains(&"e3.ics".to_owned()) && a.file("e3.ics").exists(), "gone everywhere: {left:?}");
}

/// Rolled back server, found out by an edit that gets no answer.
#[test]
fn r3_backup_question_skipped_after_not_delivered() {
    let (data, a, _) = start(12);
    a.sync();
    a.sync();
    { let mut d = data.lock().unwrap(); d.items.remove("e0.ics"); d.items.remove("e1.ics"); d.items.remove("e2.ics"); }
    a.write("e0.ics", &event("e0", "my edit"));
    println!("{:?}", a.sync());
    let r = a.sync_with(Answer::None);
    println!("{r:?}");
    assert!(a.file("e1.ics").exists(), "removed unasked");
}

/// One item that never arrives keeps the token away for good.
#[test]
fn r3_backup_question_never_with_one_bad_item() {
    let (data, a, _) = start(12);
    data.lock().unwrap().poison = Some("e11.ics".into());
    a.sync();
    a.sync();
    { let mut d = data.lock().unwrap(); d.items.remove("e1.ics"); d.items.remove("e2.ics"); d.count = 5; }
    let r = a.sync_with(Answer::None);
    println!("{r:?}");
    assert!(a.file("e1.ics").exists(), "removed unasked");
}

/// A server that gives new items names of its own.
#[test]
fn r3_a_server_that_names_items_itself() {
    for no_tokens in [false, true] {
        let (data, a, _) = start(1);
        data.lock().unwrap().own_names = true;
        data.lock().unwrap().no_tokens = no_tokens;
        a.sync();
        a.write("lunch.ics", &event("lunch", "x"));
        for i in 0..6 {
            let r = a.sync_with(Answer::None);
            println!("{no_tokens} {i}: {r:?}\n   files {:?} server {:?}", a.files().keys(), data.lock().unwrap().items.keys());
        }
    }
    let (data, a, _) = start(1);
    data.lock().unwrap().own_names = true;
    data.lock().unwrap().no_tokens = true;
    a.sync();
    a.write("lunch.ics", &event("lunch", "x"));
    for _ in 0..6 { let _ = a.sync_with(Answer::None); }
    let n = data.lock().unwrap().items.len();
    assert!(n <= 3, "{n} items");
}

/// Files renamed here, then the folder is adopted anew.
#[test]
fn r3_renamed_files_and_use_this_folder() {
    for one_uid in [true, false] {
        let (data, a, _) = start(4);
        data.lock().unwrap().one_uid = one_uid;
        a.sync();
        for i in 0..3 { fs::rename(a.file(&format!("e{i}.ics")), a.file(&format!("Lunch {i}.ics"))).unwrap(); }
        a.sync();
        assert_eq!(data.lock().unwrap().items.len(), 4);
        fs::remove_file(a.state()).unwrap();
        for _ in 0..2 { println!("{one_uid}: {:?}", a.sync_with(Answer::None)); }
        println!("files {:?}\nserver {:?}", a.files().keys(), data.lock().unwrap().items.keys());
        assert_eq!((a.files().len(), data.lock().unwrap().items.len()), (4, 4), "one_uid {one_uid}");
    }
}

/// Two different appointments whose files have the same name.
#[test]
fn r3_same_name_different_item() {
    let (data, a, _) = start(1);
    a.sync();
    a.write("Meeting.ics", &event("mine", "dentist"));
    data.lock().unwrap().put("Meeting.ics", &event("theirs", "funeral"));
    let r = a.sync();
    println!("{r:?}");
    if let Some(c) = r.conflicts.first() {
        settle(&a.folder(), &a.state(), c, Settle::Mine).unwrap();
        println!("{:?}", a.sync());
        let there = data.lock().unwrap().items.values().any(|i| i.1.contains("funeral"));
        println!("kept anywhere: server {there}, copies {:?}, removed {:?}", a.copies().len(), a.removed().len());
    }
    assert!(r.conflicts.is_empty(), "two items taken for one");
}

/// Always 412 for an edit.
#[test]
fn r3_an_edit_that_never_matches_is_said() {
    let (data, a, _) = start(3);
    a.sync();
    data.lock().unwrap().never_matches = true;
    a.write("e0.ics", &event("e0", "my edit"));
    for _ in 0..3 {
        let r = a.sync();
        println!("{r:?} {:?}", a.status());
        assert!(!r.problems.is_empty(), "the edit never arrives and nothing says so");
    }
}

/// Ten items the server fails over.
#[test]
fn r3_ten_bad_items_stop_everything() {
    let (data, a, _) = start(30);
    data.lock().unwrap().poisons = (0..10).map(|i| format!("e{i}.ics")).collect();
    println!("{:?}", a.sync_with(Answer::None).map(|r| (r.received.len(), r.problems.len())));
    a.write("new.ics", &event("new", "x"));
    a.write("e20.ics", &event("e20", "edited"));
    for _ in 0..3 { println!("{:?}", a.sync_with(Answer::None)); }
    assert!(data.lock().unwrap().items.contains_key("new.ics"), "nothing is sent any more");
}

/// A server that stamps each item.
#[test]
fn r3_removed_files_of_items_that_are_there() {
    let (data, a, _) = start(1);
    a.sync();
    data.lock().unwrap().stamps = true;
    a.write("e0.ics", &event("e0", "edited"));
    a.sync();
    let removed = removed_files(&a.state()).unwrap();
    println!("{removed:?}");
    assert!(removed.is_empty(), "an item that is there is listed as removed");
}

/// Old drive with files removed since, everything else the same.
#[test]
fn r3_an_older_copy_brings_removed_items_back_unasked() {
    let (data, a, _) = start(8);
    a.sync();
    assert!(std::process::Command::new("cp").arg("-a").arg(a.folder()).arg(a.base.join("backup")).status().unwrap().success());
    for i in 0..3 { fs::remove_file(a.file(&format!("e{i}.ics"))).unwrap(); a.try_sync(true).unwrap(); }
    assert_eq!(data.lock().unwrap().items.len(), 5);
    a.swap("broken", Some("backup"));
    let r = a.sync_with(Answer::None);
    println!("{r:?}");
    assert_eq!(data.lock().unwrap().items.len(), 5, "back without a question");
}

/// Conflict, then the file is renamed, then Mine.
#[test]
fn r3_settle_mine_after_a_rename() {
    let (data, a, _) = start(3);
    data.lock().unwrap().one_uid = true;
    a.sync();
    a.write("e0.ics", &event("e0", "mine"));
    data.lock().unwrap().put("e0.ics", &event("e0", "theirs"));
    let c = a.sync().conflicts;
    fs::rename(a.file("e0.ics"), a.file("Lunch.ics")).unwrap();
    a.sync();
    settle(&a.folder(), &a.state(), &c[0], Settle::Mine).unwrap();
    println!("{:?}", a.sync());
    println!("{:?}", a.sync());
    assert_eq!(data.lock().unwrap().items["e0.ics"].1, event("e0", "mine"));
}

/// A state that is damaged leaves its mark in the folder.
#[test]
fn r3_the_mark_stays_for_good() {
    let (_, a, address) = start(3);
    a.sync();
    fs::write(a.state(), "{").unwrap();
    println!("{:?}", stop_syncing(&a.folder(), &a.state(), true));
    let mut b = Computer::new(&address);
    b.collection.url = format!("{address}cal//");
    let r = sync_folder(&b.client, &b.collection, &a.folder(), &b.state(), Answer::UseThisFolder);
    assert_ne!(r.err(), Some(Error::FolderTaken));
}

/// Unseen + cut off right after the exchange.
#[test]
fn r3_crash_after_exchange_of_an_unseen_item() {
    let (data, a, _) = start(3);
    a.sync();
    data.lock().unwrap().swallows = true;
    a.write("new.ics", &event("new", "mine"));
    a.sync();
    data.lock().unwrap().swallows = false;
    let theirs = event("new", "theirs");
    data.lock().unwrap().put("new.ics", &theirs);
    // As `swap` leaves it: theirs in place, mine under the hash of theirs.
    let probe = Computer::new("http://127.0.0.1:1/");
    drop(probe);
    let out = std::process::Command::new("sh").arg("-c").arg("tr -d '\\r' | sha256sum").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
    let mut out = out;
    out.stdin.take().unwrap().write_all(theirs.as_bytes()).unwrap();
    let hash = String::from_utf8(out.wait_with_output().unwrap().stdout).unwrap()[..64].to_owned();
    fs::rename(a.file("new.ics"), a.file(&format!(".hewn-sync-{hash}-0.tmp"))).unwrap();
    a.write("new.ics", &theirs);
    println!("{:?}", a.sync());
    assert!(a.copies().contains(&event("new", "mine")) || a.removed().contains(&event("new", "mine")), "the only copy is gone");
}

/// Weekly list: an ordinary removal asks.
#[test]
fn r3_an_ordinary_removal_in_the_weekly_list() {
    let (data, a, _) = start(12);
    a.sync();
    data.lock().unwrap().delete("e5.ics");
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(a.state()).unwrap()).unwrap();
    json["last_whole_list"] = 1.into();
    fs::write(a.state(), json.to_string()).unwrap();
    assert!(a.sync_with(Answer::None).is_ok(), "one ordinary removal became a question");
}

/// Replace one file by another with mv.
#[test]
fn r3_one_file_moved_over_another() {
    let (data, a, _) = start(4);
    data.lock().unwrap().one_uid = true;
    a.sync();
    data.lock().unwrap().dislikes = Some(("e1.ics".into(), 403));
    fs::rename(a.file("e0.ics"), a.file("e1.ics")).unwrap();
    println!("{:?}", a.sync());
    assert!(data.lock().unwrap().items.values().any(|i| uid_of(&i.1) == "e0"), "e0 is gone on the server");
}

/// The server fails over an item it was asked about that is gone.
#[test]
fn r3_still_there_fails_for_a_gone_item() {
    let (data, a, _) = start(10);
    a.sync();
    data.lock().unwrap().delete("e0.ics");
    data.lock().unwrap().put("e1.ics", &event("e1", "new"));
    data.lock().unwrap().poison = Some("e0.ics".into());
    println!("{:?}", a.sync_with(Answer::None));
    assert_eq!(a.text("e1.ics"), event("e1", "new"));
}

/// The state is a day older than the folder.
#[test]
fn r3_an_answer_given_while_offline() {
    let (data, a, _) = start(8);
    a.sync();
    for i in 0..6 { data.lock().unwrap().delete(&format!("e{i}.ics")); }
    assert!(a.try_sync(false).is_err());
    data.lock().unwrap().requests_left = Some(0);
    println!("{:?}", a.sync_with(Answer::Remove { side: HERE }));
    data.lock().unwrap().requests_left = None;
    let r = a.sync_with(Answer::None);
    println!("{r:?}");
    assert!(r.is_ok(), "the answer was forgotten");
}

/// The child of the crash test: one call on a folder made by the parent.
#[test]
fn r3_child() {
    let Ok(base) = std::env::var("R3_BASE") else { return };
    let address = std::env::var("R3_ADDRESS").unwrap();
    let mut c = Computer::new(&address);
    let _ = fs::remove_dir_all(&c.base);
    c.base = base.into();
    if std::env::var_os("R5_CARDS").is_some() {
        c.collection.collection_type = CollectionType::AddressBook;
    }
    match std::env::var("R3_DO").unwrap().as_str() {
        "sync" => println!("child: {:?}", c.sync_with(Answer::None)),
        "adopt" => println!("child: {:?}", c.sync_with(Answer::UseThisFolder)),
        "mine" => println!("child: {:?}", settle(&c.folder(), &c.state(), &conflicts(&c.state()).unwrap()[0], Settle::Mine)),
        "both" => println!("child: {:?}", settle(&c.folder(), &c.state(), &conflicts(&c.state()).unwrap()[0], Settle::Both)),
        "back" => println!("child: {:?}", put_back(&c.folder(), &c.state(), &removed_files(&c.state()).unwrap()[0])),
        "stop" => println!("child: {:?}", stop_syncing(&c.folder(), &c.state(), false)),
        _ => panic!(),
    }
    std::mem::forget(c);
}

/// Kills `what` before its nth call of `syscall`. False when it came to its end.
fn r3_killed(a: &Computer, address: &str, what: &str, syscall: &str, n: usize, exchange: bool) -> bool {
    let mut s = std::process::Command::new("strace");
    s.args(["-f", "-qq", "-o", "/dev/null", "-e", &format!("trace={syscall},renameat2")]);
    if !exchange {
        s.args(["-e", "inject=renameat2:error=EINVAL"]);
    }
    s.args(["-e", &format!("inject={syscall}:signal=KILL:when={n}")]);
    s.arg(std::env::current_exe().unwrap()).args(["--exact", "r3_child", "--nocapture"]);
    s.env("R3_BASE", &a.base).env("R3_ADDRESS", address).env("R3_DO", what);
    let out = s.output().unwrap();
    !String::from_utf8_lossy(&out.stdout).contains("child: ")
}

fn r3_prepare() -> (Shared, Computer, String) {
    let (data, a, address) = start(14);
    a.sync();
    // Sent and not kept, then somebody else's under that name.
    data.lock().unwrap().swallows = true;
    a.write("unseen.ics", &event("unseen", "unseen mine"));
    a.sync();
    { let mut d = data.lock().unwrap(); d.swallows = false; d.put("unseen.ics", &event("unseen", "unseen theirs")); }
    data.lock().unwrap().put("e0.ics", &event("e0", "theirs"));
    a.write("e1.ics", &event("e1", "edit mine"));
    data.lock().unwrap().delete("e2.ics");
    fs::remove_file(a.file("e3.ics")).unwrap();
    a.write("e4.ics", &event("e4", "conflict mine"));
    data.lock().unwrap().put("e4.ics", &event("e4", "conflict theirs"));
    a.write("n ew.ics", &event("new", "new mine"));
    data.lock().unwrap().put("other.ics", &event("other", "new theirs"));
    fs::rename(a.file("e5.ics"), a.file("Lunch.ics")).unwrap();
    fs::rename(a.file("e6.ics"), a.file("Dinner.ics")).unwrap();
    a.write("Dinner.ics", &event("e6", "dinner mine"));
    a.write("e7.ics", &event("e7", "wins mine"));
    data.lock().unwrap().delete("e7.ics");
    (data, a, address)
}

#[test]
#[ignore = "takes minutes and needs strace"]
fn r3_crash_every_step() {
    let mut bad: Vec<String> = Vec::new();
    let mut kills = 0;
    let exchanges: &[bool] = &[true, false];
    for &exchange in exchanges {
        for syscall in ["rename", "renameat2", "unlink", "fsync", "mkdir", "pwrite64", "ftruncate", "connect", "recvfrom", "statx"] {
            if !exchange && syscall == "renameat2" { continue; }
            let step = if syscall == "statx" { 5 } else { 1 };
            for n in (1..400).step_by(step) {
                let (data, a, address) = r3_prepare();
                let killed = r3_killed(&a, &address, "sync", syscall, n, exchange);
                kills += usize::from(killed);
                let at = format!("exchange {exchange} {syscall} {n}");
                let mut results = Vec::new();
                for _ in 0..3 {
                    let r = a.sync_with(Answer::None);
                    if let Err(e) = &r { bad.push(format!("{at}: {e:?}")); }
                    results.push(r);
                }
                let there = data.lock().unwrap().items.values().map(|i| i.1.clone()).collect::<Vec<_>>();
                let has = |all: &[String], t: &str| all.iter().any(|x| x.contains(t));
                let (copies, removed) = (a.copies(), a.removed());
                for t in ["edit mine", "new mine", "dinner mine", "wins mine", "SUMMARY:theirs", "new theirs", "conflict theirs", "unseen theirs"] {
                    if !has(&there, t) { bad.push(format!("{at}: not on server: {t}")); }
                }
                for t in ["conflict mine", "unseen mine"] {
                    if !has(&copies, t) && !has(&removed, t) && !has(&there, t) { bad.push(format!("{at}: lost: {t}")); }
                }
                if !has(&removed, "UID:e2\r") { bad.push(format!("{at}: removed file of e2 not kept")); }
                if there.len() != 15 { bad.push(format!("{at}: {} items on the server", there.len())); }
                if copies.len() > 2 { bad.push(format!("{at}: {} copies", copies.len())); }
                let mut mine: Vec<String> = a.files().into_values().collect();
                let mut theirs = there.clone();
                mine.sort(); theirs.sort();
                if mine != theirs { bad.push(format!("{at}: the sides differ")); }
                let hidden: Vec<_> = fs::read_dir(a.folder()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).filter(|n| n.starts_with(".hewn-sync") && n != ".hewn-sync").collect();
                if !hidden.is_empty() { bad.push(format!("{at}: left {hidden:?}")); }
                if results.last().unwrap().as_ref().ok() != Some(&nothing()) { bad.push(format!("{at}: not quiet: {:?}", results.last())); }
                if !killed { println!("exchange {exchange} {syscall}: {n} calls"); break; }
            }
        }
    }
    println!("{kills} kills");
    for b in &bad { println!("BAD {b}"); }
    assert!(bad.is_empty());
}

#[test]
#[ignore = "takes minutes and needs strace"]
fn r3_fault_every_step() {
    let mut bad: Vec<String> = Vec::new();
    let mut kills = 0;
    let exchanges: &[bool] = &[true, false];
    for &exchange in exchanges {
        for (syscall, error) in [("rename", "EXDEV"), ("rename", "ENOSPC"), ("fsync", "ENOSPC"), ("fsync", "EIO"), ("unlink", "EIO"), ("mkdir", "ENOSPC"), ("write", "ENOSPC"), ("renameat2", "EIO"), ("statx", "EIO")] {
            if !exchange && syscall == "renameat2" { continue; }
            let step = if syscall == "statx" { 5 } else { 1 };
            for n in (1..400).step_by(step) {
                let (data, a, address) = r3_prepare();
                let mut s = std::process::Command::new("strace");
                s.args(["-f", "-o"]).arg(a.base.join("trace"));
                s.args(["-e", &format!("trace={syscall},renameat2")]);
                if !exchange { s.args(["-e", "inject=renameat2:error=EINVAL"]); }
                s.args(["-e", &format!("inject={syscall}:error={error}:when={n}")]);
                s.arg(std::env::current_exe().unwrap()).args(["--exact", "r3_child", "--nocapture"]);
                s.env("R3_BASE", &a.base).env("R3_ADDRESS", &address).env("R3_DO", "sync");
                let out = String::from_utf8_lossy(&s.output().unwrap().stdout).into_owned();
                let Ok(trace) = fs::read_to_string(a.base.join("trace")) else { continue };
                let hit = trace.lines().rfind(|l| l.contains(&format!("{error} ")) && l.contains("INJECTED")).unwrap_or_default().to_owned();
                let killed = !hit.is_empty();
                if error == "EXDEV" { println!("{n}: {} => {}", hit.replace(a.base.to_str().unwrap(), ""), out.lines().find(|l| l.contains("child: ")).unwrap_or("none").chars().take(260).collect::<String>()); }
                kills += usize::from(killed);
                let at = format!("exchange {exchange} {syscall} {error} {n} ({})", hit.replace(a.base.to_str().unwrap(), ""));
                let mut results = Vec::new();
                for _ in 0..3 {
                    let r = a.sync_with(Answer::None);
                    if let Err(e) = &r { bad.push(format!("{at}: {e:?}")); }
                    results.push(r);
                }
                let there = data.lock().unwrap().items.values().map(|i| i.1.clone()).collect::<Vec<_>>();
                let has = |all: &[String], t: &str| all.iter().any(|x| x.contains(t));
                let (copies, removed) = (a.copies(), a.removed());
                for t in ["edit mine", "new mine", "dinner mine", "wins mine", "SUMMARY:theirs", "new theirs", "conflict theirs", "unseen theirs"] {
                    if !has(&there, t) { bad.push(format!("{at}: not on server: {t}")); }
                }
                for t in ["conflict mine", "unseen mine"] {
                    if !has(&copies, t) && !has(&removed, t) && !has(&there, t) { bad.push(format!("{at}: lost: {t}")); }
                }
                if !has(&removed, "UID:e2\r") { bad.push(format!("{at}: removed file of e2 not kept")); }
                if there.len() != 15 { bad.push(format!("{at}: {} items on the server", there.len())); }
                if copies.len() > 2 { bad.push(format!("{at}: {} copies", copies.len())); }
                let mut mine: Vec<String> = a.files().into_values().collect();
                let mut theirs = there.clone();
                mine.sort(); theirs.sort();
                if mine != theirs { bad.push(format!("{at}: the sides differ")); }
                let hidden: Vec<_> = fs::read_dir(a.folder()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).filter(|n| n.starts_with(".hewn-sync") && n != ".hewn-sync").collect();
                if !hidden.is_empty() { bad.push(format!("{at}: left {hidden:?}")); }
                if results.last().unwrap().as_ref().ok() != Some(&nothing()) { bad.push(format!("{at}: not quiet: {:?}", results.last())); }
                if !killed { println!("exchange {exchange} {syscall}: {n} calls"); break; }
            }
        }
    }
    println!("{kills} kills");
    for b in &bad { println!("BAD {b}"); }
    assert!(bad.is_empty());
}

#[test]
#[ignore = "takes minutes and needs strace"]
fn r3_crash_in_the_other_calls() {
    let mut bad: Vec<String> = Vec::new();
    for exchange in [true, false] {
        for what in ["mine", "both", "back", "stop"] {
            for syscall in ["rename", "renameat2", "unlink", "fsync", "mkdir", "rmdir"] {
                if !exchange && syscall == "renameat2" { continue; }
                for n in 1..60 {
                    let (data, a, address) = start(14);
                    a.sync();
                    a.write("e4.ics", &event("e4", "conflict mine"));
                    { let mut d = data.lock().unwrap(); d.put("e4.ics", &event("e4", "conflict theirs")); d.delete("e2.ics"); }
                    a.sync();
                    a.write("e4.ics", &event("e4", "edited since"));
                    a.write("e5.ics", &event("e5", "not sent"));
                    let killed = r3_killed(&a, &address, what, syscall, n, exchange);
                    let at = format!("exchange {exchange} {what} {syscall} {n}");
                    if what == "stop" {
                        let all = |a: &Computer| [a.copies(), if a.folder().exists() { fs::read_dir(a.folder()).unwrap().map(|e| fs::read_to_string(e.unwrap().path()).unwrap_or_default()).collect() } else { vec![] }].concat();
                        for t in ["not sent", "edited since", "conflict mine"] {
                            if !all(&a).iter().any(|x| x.contains(t)) { bad.push(format!("{at}: lost {t}")); }
                        }
                    }
                    for _ in 0..3 { if let Err(e) = a.sync_with(Answer::None) { bad.push(format!("{at}: {e:?}")); } }
                    let mut all: Vec<String> = data.lock().unwrap().items.values().map(|i| i.1.clone()).collect();
                    let n_there = all.len();
                    all.extend(a.copies());
                    all.extend(a.removed());
                    for t in ["not sent", "edited since", "conflict mine", "UID:e2\r"] {
                        if !all.iter().any(|x| x.contains(t)) { bad.push(format!("{at}: lost {t}")); }
                    }
                    let most = if matches!(what, "both" | "back") { 14 } else { 13 };
                    if n_there < 13 || n_there > most { bad.push(format!("{at}: {n_there} items")); }
                    if !killed { println!("{what} {syscall}: {n}"); break; }
                }
            }
        }
    }
    for b in &bad { println!("BAD {b}"); }
    assert!(bad.is_empty());
}

/// The drive goes before each request in turn, and comes back afterwards.
#[test]
fn r3_the_folder_goes_at_every_request() {
    for back_first in [false, true] {
        for n in 0..25 {
            let (data, a, _) = r3_prepare();
            let (folder, drive) = (a.folder(), a.base.join("drive"));
            let (f, d) = (folder.clone(), drive.clone());
            data.lock().unwrap().at_request = Some((n, Box::new(move || { fs::rename(&f, &d).unwrap(); fs::create_dir(&f).unwrap(); })));
            let r = a.sync_with(Answer::None);
            let gone = data.lock().unwrap().at_request.is_none();
            if n < 9 || !gone { println!("{n} {gone} {:?} stand-in: {:?}", r.as_ref().map(|r| r.sent.len()), a.files().keys()); }
            if gone {
                if !back_first { println!("   then {:?}", a.sync_with(Answer::None).err()); }
                fs::rename(&folder, a.base.join("under")).unwrap();
                fs::rename(&drive, &folder).unwrap();
            }
            for i in 0..4 { let r = a.sync_with(Answer::None); if i == 0 && gone { println!("   back: {:?}", r.as_ref().err()); }
                if r == Err(Error::OtherFolder) { a.sync_with(Answer::UseThisFolder).unwrap(); } else { r.unwrap(); } }
            let there: Vec<String> = data.lock().unwrap().items.values().map(|i| i.1.clone()).collect();
            let all = [a.copies(), a.removed(), there.clone(), fs::read_dir(a.base.join("under")).into_iter().flatten().map(|e| fs::read_to_string(e.unwrap().path()).unwrap()).collect()].concat();
            for t in ["edit mine", "new mine", "dinner mine", "wins mine", "conflict mine", "unseen mine"] {
                assert!(all.iter().any(|x| x.contains(t)), "{back_first} {n}: lost {t}");
            }
            for t in ["SUMMARY:theirs", "conflict theirs", "new theirs", "unseen theirs"] {
                assert!(there.iter().any(|x| x.contains(t)), "{back_first} {n}: overwritten {t}");
            }
            println!("   {} items there, {} files", there.len(), a.files().len());
            if !gone { break; }
        }
    }
}

/// A run that was cut off, a backup, a run, and the backup put back.
#[test]
fn r3_an_older_copy_with_the_same_count() {
    let (data, a, _) = start(4);
    a.sync();
    // Cut off after the mark was written: the state is one behind.
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(a.state()).unwrap()).unwrap();
    json["folder"]["count"] = (json["folder"]["count"].as_u64().unwrap() - 1).into();
    fs::write(a.state(), json.to_string()).unwrap();
    assert!(std::process::Command::new("cp").arg("-a").arg(a.folder()).arg(a.base.join("backup")).status().unwrap().success());
    data.lock().unwrap().put("e0.ics", &event("e0", "newer"));
    a.sync();
    a.swap("broken", Some("backup"));
    println!("{:?}", a.sync_with(Answer::None));
    assert_eq!(data.lock().unwrap().items["e0.ics"].1, event("e0", "newer"), "old contents over newer ones, unasked");
}

#[test]
fn r3_two_at_once() {
    // Slow enough to overlap: many items, one state or two.
    for two_states in [false, true] {
        let (data, a, address) = start(120);
        for i in 0..60 { a.write(&format!("n{i}.ics"), &event(&format!("n{i}"), "x")); }
        let other = a.base.join("state/second.json");
        let results: Vec<_> = std::thread::scope(|s| {
            let hands: Vec<_> = (0..4).map(|i| { let (a, address, other) = (&a, &address, &other); s.spawn(move || {
                let c = Computer::new(address);
                let state = if two_states && i % 2 == 1 { other.clone() } else { a.state() };
                (0..6).map(|_| sync_folder(&c.client, &c.collection, &a.folder(), &state, Answer::None).map(|r| (r.sent.len(), r.received.len(), r.conflicts.len()))).collect::<Vec<_>>()
            }) }).collect();
            hands.into_iter().map(|h| h.join().unwrap()).collect()
        });
        println!("{two_states}: {results:?}");
        a.try_sync(true).unwrap();
        assert_eq!((a.files().len(), data.lock().unwrap().items.len()), (180, 180));
        assert_eq!(a.copies().len(), 0);
    }
}

/// With tokens, a server that names items itself gets another one each week.
#[test]
fn r3_own_names_and_the_weekly_list() {
    let (data, a, _) = start(1);
    data.lock().unwrap().own_names = true;
    a.sync();
    a.write("lunch.ics", &event("lunch", "x"));
    for week in 0..4 {
        a.sync(); a.sync();
        let mut json: serde_json::Value = serde_json::from_slice(&fs::read(a.state()).unwrap()).unwrap();
        json["last_whole_list"] = 1.into();
        fs::write(a.state(), json.to_string()).unwrap();
        println!("week {week}: {} items", data.lock().unwrap().items.len());
    }
    assert!(data.lock().unwrap().items.len() <= 3);
}

/// Several files made one: the items go, the new file is refused.
#[test]
fn r3_items_put_together_in_one_file() {
    let (data, a, _) = start(10);
    a.sync();
    let two = event("e0", "x").replace("END:VCALENDAR\r\n", "") + event("e1", "y").split_once("PRODID:-//Hewn//Test//EN\r\n").unwrap().1;
    a.write("all.ics", &two);
    for f in ["e0.ics", "e1.ics"] { fs::remove_file(a.file(f)).unwrap(); }
    println!("{:?}", a.sync());
    assert_eq!(data.lock().unwrap().items.len(), 10);
}

/// The conflict of an item is settled after its name went to another.
#[test]
fn r3_settle_mine_after_the_name_was_used_again() {
    let (data, a, _) = start(8);
    a.sync();
    a.write("e0.ics", &event("e0", "mine"));
    data.lock().unwrap().put("e0.ics", &event("e0", "theirs"));
    let c = a.sync().conflicts;
    data.lock().unwrap().delete("e0.ics");
    a.sync();
    data.lock().unwrap().put("e0.ics", &event("another", "funeral"));
    a.sync();
    println!("{:?}", settle(&a.folder(), &a.state(), &c[0], Settle::Mine));
    a.sync();
    assert!(data.lock().unwrap().items.values().any(|i| i.1.contains("funeral")) || a.copies().iter().chain(&a.removed()).any(|t| t.contains("funeral")), "another appointment is gone");
}

/// Another thread starts programs, as a desktop does.
#[test]
fn r3_starting_programs_meanwhile() {
    let (_, a, _) = start(1);
    a.sync();
    let stop = std::sync::atomic::AtomicBool::new(false);
    let mut busy = 0;
    std::thread::scope(|s| {
        for _ in 0..2 { s.spawn(|| while !stop.load(Ordering::Relaxed) { let _ = std::process::Command::new("true").status(); }); }
        for _ in 0..600 { match a.sync_with(Answer::None) { Err(Error::AlreadyRunning) => busy += 1, r => drop(r.unwrap()) } }
        stop.store(true, Ordering::Relaxed);
    });
    assert_eq!(busy, 0, "nothing else was syncing");
}

// Found by the fourth review.

/// Every text there is, on either side or kept beside the state.
fn everywhere(a: &Computer, data: &Shared) -> Vec<String> {
    let replaced = replaced_files(&a.state()).unwrap().iter().map(|r| fs::read_to_string(&r.copy).unwrap()).collect();
    let there = data.lock().unwrap().items.values().map(|i| i.1.clone()).collect();
    [a.files().into_values().collect(), a.copies(), a.removed(), replaced, there].concat()
}

fn card(uid: Option<&str>, name: &str) -> String {
    format!("BEGIN:VCARD\r\nVERSION:3.0\r\n{}FN:{name}\r\nEND:VCARD\r\n", uid.map_or(String::new(), |u| format!("UID:{u}\r\n")))
}

fn contacts() -> (Shared, Computer) {
    let data = Shared::default();
    let mut a = Computer::new(&serve(&data));
    a.collection.collection_type = CollectionType::AddressBook;
    (data, a)
}

fn on_its_way(a: &Computer) -> bool {
    fs::read_dir(a.folder()).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().ends_with(".tmp"))
}

/// Yesterday's backup of the server is put back after an edit was sent and
/// seen there, and perhaps a new item too.
#[test]
fn r4_an_edit_older_than_the_servers_backup_is_kept() {
    for with_new in [false, true] {
        let (data, a, _) = start(10);
        a.sync();
        let old = data.lock().unwrap().items.clone();
        a.write("e0.ics", &event("e0", "an hour of work today"));
        if with_new {
            a.write("new.ics", &event("new", "made today"));
        }
        a.sync();
        a.sync();
        {
            let mut data = data.lock().unwrap();
            data.items = old;
            data.count = 10;
            data.log.truncate(10);
        }
        let result = a.sync_with(Answer::None);
        assert_eq!(result.is_err(), with_new);
        if with_new {
            a.sync_with(Answer::Restore { side: HERE }).unwrap();
            assert!(a.file("new.ics").exists());
        }
        let replaced = replaced_files(&a.state()).unwrap();
        assert!(replaced.iter().any(|r| r.file == "e0.ics" && fs::read_to_string(&r.copy).unwrap() == event("e0", "an hour of work today")), "{with_new}: {replaced:?}");
    }
}

/// A sync stopped while the file of a removed item is on its way out: the
/// only copy there is.
fn stopped_while_removing() -> (Shared, Computer) {
    for n in 1..12 {
        let (data, a, address) = start(8);
        a.sync();
        data.lock().unwrap().delete("e0.ics");
        assert!(r3_killed(&a, &address, "sync", "rename", n, true));
        if on_its_way(&a) {
            return (data, a);
        }
    }
    panic!("never stopped at the right step");
}

#[test]
fn r4_a_file_on_its_way_outlives_the_state() {
    for case in ["nothing", "lost", "another folder", "stop and keep", "damaged and stop", "damaged, stop and keep"] {
        let (data, a) = stopped_while_removing();
        match case {
            "nothing" => drop(a.sync()),
            "lost" => {
                fs::remove_file(a.state()).unwrap();
                a.sync();
            }
            "another folder" => {
                fs::remove_file(a.file(".hewn-sync")).unwrap();
                assert_eq!(a.sync_with(Answer::None), Err(Error::OtherFolder));
                a.sync_with(Answer::UseThisFolder).unwrap();
            }
            "stop and keep" => drop(stop_syncing(&a.folder(), &a.state(), true).unwrap()),
            _ => {
                fs::write(a.state(), "{").unwrap();
                stop_syncing(&a.folder(), &a.state(), case.ends_with("keep")).unwrap();
            }
        }
        assert!(everywhere(&a, &data).contains(&event("e0", "first")), "{case}: the last copy is gone");
        assert!(!on_its_way(&a), "{case}: hidden, and nobody is told");
    }
}

/// Another folder's files on their way are not ours to move.
#[test]
fn r4_stopping_leaves_another_folder_alone() {
    let (_data, a, _) = start(3);
    a.sync();
    a.swap("drive", None);
    a.write(".hewn-sync-00-00-0.tmp", "of another program");
    stop_syncing(&a.folder(), &a.state(), true).unwrap();
    assert!(on_its_way(&a));
}

/// "This computer's version" of a contact whose name on the server belongs
/// to somebody else.
#[test]
fn r4_mine_is_an_item_of_its_own_when_only_one_has_a_uid() {
    for (here, there) in [(None, Some("z")), (Some("a"), None)] {
        let (data, a) = contacts();
        a.sync();
        a.write("contact.vcf", &card(here, "Anna"));
        data.lock().unwrap().put("contact.vcf", &card(there, "Zoe"));
        let conflicts = a.sync().conflicts;
        for conflict in &conflicts {
            settle(&a.folder(), &a.state(), conflict, Settle::Mine).unwrap();
        }
        a.sync();
        let mut texts: Vec<String> = data.lock().unwrap().items.values().map(|i| i.1.clone()).collect();
        texts.sort_by_key(|t| t.contains("Zoe"));
        assert_eq!(texts, [card(here, "Anna"), card(there, "Zoe")], "{conflicts:?}");
    }
}

/// Neither has a UID, so nothing tells the two apart. What is replaced is
/// kept.
#[test]
fn r4_mine_without_any_uid_keeps_what_it_replaces() {
    let (data, a) = contacts();
    for n in ["a", "b", "c", "d"] {
        data.lock().unwrap().put(&format!("{n}.vcf"), &card(None, n));
    }
    a.sync();
    a.write("a.vcf", &card(None, "Anna here"));
    data.lock().unwrap().put("a.vcf", &card(None, "Anna there"));
    let conflicts = a.sync().conflicts;
    data.lock().unwrap().delete("a.vcf");
    a.sync();
    data.lock().unwrap().put("a.vcf", &card(None, "Zoe"));
    a.sync();
    a.sync();
    settle(&a.folder(), &a.state(), &conflicts[0], Settle::Mine).unwrap();
    a.sync();
    let all = everywhere(&a, &data);
    assert!(all.contains(&card(None, "Zoe")) && all.contains(&card(None, "Anna here")));
}

/// An empty UID is none: two such items are not the same.
#[test]
fn r4_an_empty_uid_is_none() {
    let (data, a, _) = start(1);
    data.lock().unwrap().put("p.ics", &event("", "funeral"));
    data.lock().unwrap().put("q.ics", &event("", "dentist"));
    a.sync();
    a.write("q.ics", &event("", "dentist, moved"));
    data.lock().unwrap().put("q.ics", &event("", "dentist, elsewhere"));
    let conflicts = a.sync().conflicts;
    settle(&a.folder(), &a.state(), &conflicts[0], Settle::Mine).unwrap();
    a.sync();
    let data = data.lock().unwrap();
    assert_eq!((&data.items["p.ics"].1, &data.items["q.ics"].1), (&event("", "funeral"), &event("", "dentist, moved")));
}

fn swap_files(a: &Computer, one: &str, other: &str) {
    fs::rename(a.file(one), a.file("aside")).unwrap();
    fs::rename(a.file(other), a.file(one)).unwrap();
    fs::rename(a.file("aside"), a.file(other)).unwrap();
}

/// By UID.
fn on_the_server(data: &Shared) -> BTreeMap<String, String> {
    data.lock().unwrap().items.values().map(|i| (uid_of(&i.1), i.1.clone())).collect()
}

/// Nothing is sent, removed or refused when files only change names.
#[test]
fn r4_files_that_only_change_names() {
    for (one_uid, fixed_uid) in [(false, false), (true, false), (false, true)] {
        let (data, a, _) = start(8);
        a.sync();
        a.sync();
        let before = data.lock().unwrap().items.clone();
        (data.lock().unwrap().one_uid, data.lock().unwrap().fixed_uid) = (one_uid, fixed_uid);
        fs::rename(a.file("e1.ics"), a.file("Lunch.ics")).unwrap();
        fs::rename(a.file("e0.ics"), a.file("e1.ics")).unwrap();
        assert_eq!(a.sync(), nothing(), "a chain");
        swap_files(&a, "e2.ics", "e3.ics");
        assert_eq!(a.sync(), nothing(), "two exchanged");
        assert_eq!(data.lock().unwrap().items, before);
        // And each edit goes to its own item.
        a.write("e2.ics", &event("e3", "edited"));
        a.write("Lunch.ics", &event("e1", "edited"));
        a.sync();
        let there = on_the_server(&data);
        assert_eq!((there.len(), &there["e3"], &there["e1"], &there["e2"]), (8, &event("e3", "edited"), &event("e1", "edited"), &event("e2", "first")));
        assert_eq!(a.sync(), nothing());
    }
}

/// Exchanged and edited at once: the UID tells which is which.
#[test]
fn r4_two_files_exchanged_and_edited() {
    let (data, a, _) = start(8);
    data.lock().unwrap().one_uid = true;
    a.sync();
    a.write("e0.ics", &event("e1", "edited"));
    a.write("e1.ics", &event("e0", "edited"));
    assert_eq!(a.sync().problems, []);
    let there = on_the_server(&data);
    assert_eq!((there.len(), &there["e0"], &there["e1"]), (8, &event("e0", "edited"), &event("e1", "edited")));
}

/// A file with another item saved over it: the old item goes, the new comes.
#[test]
fn r4_another_item_saved_over_a_file() {
    for fixed_uid in [false, true] {
        let (data, a, _) = start(8);
        a.sync();
        data.lock().unwrap().fixed_uid = fixed_uid;
        a.write("e0.ics", &event("another", "dentist"));
        let report = a.sync();
        assert_eq!((report.problems, report.removed_there.len()), (vec![], 1));
        let there = on_the_server(&data);
        assert!(there.len() == 8 && there.contains_key("another") && !there.contains_key("e0"));
        assert_eq!(a.sync(), nothing());
        assert_eq!(a.text("e0.ics"), event("another", "dentist"));
    }
}

/// The same for ten of ten is a question, and "put them back" works.
#[test]
fn r4_all_files_replaced_by_other_items() {
    let (data, a, _) = start(10);
    a.sync();
    for i in 0..10 {
        a.write(&format!("e{i}.ics"), &event(&format!("other {i}"), "from another calendar"));
    }
    assert_eq!(a.sync_with(Answer::None), Err(Error::ManyRemovals { side: Side::Server, removed: 10, total: 10 }));
    a.sync_with(Answer::Restore { side: Side::Server }).unwrap();
    assert_eq!((a.files().len(), data.lock().unwrap().items.len()), (20, 20));
    assert_eq!(a.sync(), nothing());
}

/// A calendar emptied and filled again from an export: the same items under
/// other names. Edits made here meanwhile arrive.
#[test]
fn r4_the_server_gives_items_new_names() {
    for one_uid in [true, false] {
        let (data, a, _) = start(6);
        a.sync();
        a.sync();
        a.write("e0.ics", &event("e0", "edited here"));
        a.write("e1.ics", &event("e1", "edited here"));
        {
            let mut data = data.lock().unwrap();
            data.one_uid = one_uid;
            for i in 0..6 {
                let (name, text) = (format!("e{i}.ics"), event(&format!("e{i}"), if matches!(i, 1 | 2) { "edited there" } else { "first" }));
                data.delete(&name);
                data.put(&format!("srv{i}.ics"), &text);
            }
        }
        let report = a.sync();
        assert_eq!((report.conflicts.len(), report.problems), (1, vec![]));
        assert_eq!((a.files().len(), data.lock().unwrap().items.len()), (6, 6));
        assert_eq!((a.text("e1.ics"), a.text("e2.ics"), a.copies()), (event("e1", "edited there"), event("e2", "edited there"), vec![event("e1", "edited here")]));
        assert_eq!(on_the_server(&data)["e0"], event("e0", "edited here"));
        assert_eq!(a.sync(), nothing());
    }
}

/// Taken with a tag and not kept: noticed at the next sync.
#[test]
fn r4_taken_with_a_tag_and_not_kept() {
    let (data, a, _) = start(3);
    a.sync();
    data.lock().unwrap().swallows_with_tag = true;
    a.write("new.ics", &event("new", "only copy"));
    a.write("e0.ics", &event("e0", "edited"));
    a.sync();
    let report = a.sync();
    assert!(report.problems.iter().any(|p| p.file == "e0.ics" && p.reason == ProblemReason::NotDelivered), "{report:?}");
    assert_eq!((a.text("e0.ics"), a.text("new.ics")), (event("e0", "edited"), event("new", "only copy")));
    data.lock().unwrap().swallows_with_tag = false;
    a.sync();
    a.sync();
    let there = on_the_server(&data);
    assert_eq!((&there["e0"], &there["new"]), (&event("e0", "edited"), &event("new", "only copy")));
    assert_eq!(a.sync(), nothing());
}

/// Sent five times, then once a day, also after the clock was ahead.
#[test]
fn r4_an_item_that_is_never_kept_is_not_sent_for_ever() {
    let (data, a, _) = start(3);
    a.sync();
    data.lock().unwrap().swallows = true;
    a.write("new.ics", &event("new", "only copy"));
    let sent: usize = (0..10).map(|_| a.sync().sent.len()).sum();
    assert_eq!(sent, 5);
    assert_eq!(a.status().problems[0].code, "not-delivered");
    a.write("new.ics", &event("new", "changed"));
    let sent: usize = (0..10).map(|_| a.sync().sent.len()).sum();
    assert_eq!(sent, 5, "an edit starts the count anew");
    data.lock().unwrap().swallows = false;
    a.change_state(|state| (state["items"]["new.ics"]["tries"], state["items"]["new.ics"]["tried"]) = (5.into(), 2_500_000_000_u64.into()));
    a.sync();
    assert!(on_the_server(&data).contains_key("new"));
}

/// One file name for one item after another.
#[test]
fn r4_a_file_name_used_again_and_again() {
    let (data, a, _) = start(1);
    a.sync();
    for i in 0..5 {
        a.write("invite.ics", &event(&format!("u{i}"), "x"));
        assert_eq!(a.sync().problems, []);
        fs::rename(a.file("invite.ics"), a.file(&format!("Lunch {i}.ics"))).unwrap();
        a.sync();
    }
    assert_eq!((data.lock().unwrap().items.len(), a.files().len()), (6, 6));
}

/// Without a UID an item is known by its contents, and when the server
/// changes those as well, sending has an end.
#[test]
fn r4_the_servers_own_names_and_no_uid() {
    for stamps in [false, true] {
        let (data, a) = contacts();
        (data.lock().unwrap().own_names, data.lock().unwrap().no_tokens) = (true, true);
        a.sync();
        a.write("anna.vcf", &card(None, "Anna"));
        for _ in 0..12 {
            a.sync();
            if stamps {
                // The server's version is never what was sent.
                let mut data = data.lock().unwrap();
                let names: Vec<String> = data.items.keys().cloned().collect();
                for name in &names {
                    data.put(name, &card(None, &format!("Anna, {name}")));
                }
            }
            a.change_state(|state| {
                for item in state["items"].as_object_mut().unwrap().values_mut().filter(|i| i["tried"].is_u64()) {
                    item["tried"] = 1.into();
                }
            });
        }
        let there = data.lock().unwrap().items.len();
        assert!(there <= if stamps { 5 } else { 1 }, "{there}");
    }
}

/// The server took an item under a name of its own and cannot give it out.
#[test]
fn r4_the_servers_own_name_and_an_item_that_fails() {
    let (data, a, _) = start(2);
    (data.lock().unwrap().own_names, data.lock().unwrap().no_tokens) = (true, true);
    a.sync();
    a.write("lunch.ics", &event("lunch", "x"));
    a.sync();
    let own = data.lock().unwrap().items.keys().find(|n| n.starts_with("srv")).unwrap().clone();
    data.lock().unwrap().poisons = vec![own];
    for _ in 0..4 {
        let _ = a.sync_with(Answer::None);
    }
    assert_eq!(data.lock().unwrap().items.len(), 3);
    data.lock().unwrap().poisons.clear();
    a.sync();
    assert_eq!((a.files().len(), a.sync()), (3, nothing()));
}

/// A removal here stays one when only the tag changed on the server, and
/// when the server's own name for the item was not known yet.
#[test]
fn r4_removed_items_stay_removed() {
    let (data, a, _) = start(8);
    data.lock().unwrap().own_names = true;
    a.sync();
    a.write("lunch.ics", &event("lunch", "x"));
    a.sync();
    fs::remove_file(a.file("lunch.ics")).unwrap();
    fs::remove_file(a.file("e0.ics")).unwrap();
    data.lock().unwrap().put("e0.ics", &event("e0", "first"));
    a.sync();
    let there = on_the_server(&data);
    assert!(there.len() == 7 && !there.contains_key("lunch") && !there.contains_key("e0"));
    assert_eq!((a.files().len(), a.sync()), (7, nothing()));
    // A change there still wins.
    fs::remove_file(a.file("e1.ics")).unwrap();
    data.lock().unwrap().put("e1.ics", &event("e1", "changed"));
    a.sync();
    assert_eq!(a.text("e1.ics"), event("e1", "changed"));
}

/// Some servers allow two items with one UID. After the state is lost, each
/// file still finds its own.
#[test]
fn r4_two_items_with_one_uid_and_a_lost_state() {
    let (data, a, _) = start(1);
    data.lock().unwrap().put("p.ics", &event("same", "one"));
    data.lock().unwrap().put("q.ics", &event("same", "two"));
    a.sync();
    for _ in 0..3 {
        fs::remove_file(a.state()).unwrap();
        a.sync();
        assert_eq!((a.files().len(), data.lock().unwrap().items.len(), a.copies().len()), (3, 3, 0));
    }
}

/// A program that syncs whenever the folder changes must come to rest.
#[test]
fn r4_a_refused_file_does_not_touch_the_folder() {
    let (data, a, _) = start(3);
    a.sync();
    data.lock().unwrap().dislikes = Some(("bad.ics".into(), 403));
    a.write("bad.ics", &event("bad", "x"));
    a.write("half.ics", "BEGIN:VCALENDAR");
    a.sync();
    let mark = fs::read(a.file(".hewn-sync")).unwrap();
    a.sync();
    assert_eq!(fs::read(a.file(".hewn-sync")).unwrap(), mark);
    data.lock().unwrap().put("e0.ics", &event("e0", "changed"));
    a.sync();
    assert_ne!(fs::read(a.file(".hewn-sync")).unwrap(), mark, "a copy of the folder made before would not show");
}

/// What is kept for a month is kept, whatever the clock did.
#[test]
fn r4_a_clock_that_was_wrong() {
    let (data, a, _) = start(8);
    a.sync();
    data.lock().unwrap().delete("e0.ics");
    a.sync();
    let base = a.base.join("state/calendar.json.removed");
    let group = || fs::read_dir(&base).unwrap().next().unwrap().unwrap().path();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    // Removed when the clock said 2022; the last sync was then, too.
    fs::rename(group(), base.join("1641038400-aa")).unwrap();
    a.change_state(|state| state["clock"] = serde_json::json!({ "since": 1_641_000_000, "last": 1_641_038_400 }));
    a.sync();
    a.sync();
    assert_eq!(a.removed().len(), 1);
    // The clock was a month ahead for the last sync.
    a.change_state(|state| state["clock"] = serde_json::json!({ "since": 1, "last": now + 40 * 86_400 }));
    a.sync();
    a.sync();
    assert_eq!(a.removed().len(), 1);
    // Starting anew with the folder says nothing about the clock.
    a.change_state(|state| state["clock"] = serde_json::json!({ "since": now - 31 * 86_400, "last": now }));
    fs::remove_file(a.file(".hewn-sync")).unwrap();
    a.write("e1.ics", &event("e1", "edited"));
    let since = |a: &Computer| serde_json::from_slice::<serde_json::Value>(&fs::read(a.state()).unwrap()).unwrap()["clock"]["since"].as_u64();
    a.sync_with(Answer::UseThisFolder).unwrap();
    assert_eq!(since(&a), Some(now - 31 * 86_400));
    a.sync();
    assert_eq!(a.removed().len(), 0);
}

/// A server that fails over everything is left alone after ten items.
#[test]
fn r4_ten_failures_end_the_reading() {
    let (data, a, _) = start(40);
    data.lock().unwrap().poisons = (0..40).map(|i| format!("e{i}.ics")).collect();
    data.lock().unwrap().requests_left = Some(1000);
    assert!(a.sync_with(Answer::None).is_err());
    let used = 1000 - data.lock().unwrap().requests_left.unwrap();
    assert!(used < 20, "{used} requests");
}

/// Files renamed, exchanged, copied, moved over one another, edited and
/// removed at random, with changes on the server: after each round two syncs
/// make both sides the same, and nothing is left to do.
#[test]
fn r4_file_names_at_random() {
    let number = |what: &str, or: u64| std::env::var(what).map_or(or, |s| s.parse().unwrap());
    let first = number("HEWN_SYNC_FIRST_SEED", 1);
    for seed in first..first + number("HEWN_SYNC_SEEDS", 10) {
        let mut x: u64 = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % n as u64) as usize
        };
        let (data, a, _) = start(6);
        data.lock().unwrap().no_tokens = seed % 3 == 0;
        a.sync();
        let mut log = Vec::new();
        for step in 0..25 {
            for _ in 0..=next(4) {
                let files: Vec<String> = a.files().into_keys().collect();
                let there: Vec<String> = data.lock().unwrap().items.keys().cloned().collect();
                if files.len() < 2 || there.is_empty() {
                    break;
                }
                let (one, other, item) = (&files[next(files.len())], &files[next(files.len())], &there[next(there.len())]);
                let (what, n) = (next(10), next(6));
                log.push(format!("{step}: {what} {one} {other} {item} {n}"));
                match what {
                    0 => a.write(&format!("n{n}.ics"), &event(&format!("u{seed}-{}", log.len()), &format!("{step}"))),
                    1 | 2 => a.write(one, &event(&uid_of(&a.text(one)), &format!("edit {step}"))),
                    3 => fs::rename(a.file(one), a.file(&format!("n{n}.ics"))).unwrap(),
                    4 if one != other => swap_files(&a, one, other),
                    5 => fs::rename(a.file(one), a.file(other)).unwrap(),
                    6 => a.write(&format!("copy{}.ics", n % 3), &a.text(one)),
                    7 => fs::remove_file(a.file(one)).unwrap(),
                    8 => {
                        let mut data = data.lock().unwrap();
                        let uid = uid_of(&data.items[item].1);
                        data.put(item, &event(&uid, &format!("there {step}")));
                    }
                    9 => data.lock().unwrap().delete(item),
                    _ => {}
                }
            }
            for _ in 0..2 {
                log.push(format!("   {:?}", a.try_sync(true)));
            }
            let mut here: Vec<String> = a.files().into_values().collect();
            let mut there: Vec<String> = data.lock().unwrap().items.values().map(|i| i.1.clone()).collect();
            here.sort();
            there.sort();
            assert!(here == there, "seed {seed}: {} files, {} items\n{}", here.len(), there.len(), log.join("\n"));
            assert_eq!(a.try_sync(true), Ok(nothing()), "seed {seed}\n{}", log.join("\n"));
        }
    }
}

/// Without a UID a renamed file is known by its contents, and nothing else
/// without one is taken for it.
#[test]
fn r4_other_names_without_a_uid() {
    let (data, a) = contacts();
    for name in ["Anna", "Ben", "Cleo", "Dora", "Emil"] {
        data.lock().unwrap().put(&format!("{name}.vcf"), &card(None, name));
    }
    a.sync();
    fs::rename(a.file("Anna.vcf"), a.file("sister.vcf")).unwrap();
    assert_eq!(a.sync(), nothing());
    // Ben is removed there and Zoe is new: two people.
    data.lock().unwrap().delete("Ben.vcf");
    data.lock().unwrap().put("Zoe.vcf", &card(None, "Zoe"));
    let report = a.sync();
    assert_eq!((report.removed_here, report.received), (vec!["Ben.vcf".to_owned()], vec!["Zoe.vcf".to_owned()]));
}

/// An edit the server did not keep, and then the file is removed: that is a
/// removal, not a change on the server.
#[test]
fn r4_removed_after_an_edit_that_was_not_kept() {
    let (data, a, _) = start(8);
    a.sync();
    data.lock().unwrap().swallows_with_tag = true;
    a.write("e0.ics", &event("e0", "edited"));
    a.sync();
    data.lock().unwrap().swallows_with_tag = false;
    fs::remove_file(a.file("e0.ics")).unwrap();
    a.sync();
    assert!(!a.file("e0.ics").exists() && !on_the_server(&data).contains_key("e0"));
}

/// A copy of the folder from before a file was sent is an older one.
#[test]
fn r4_an_older_copy_from_before_a_file_was_sent() {
    let (data, a, _) = start(8);
    a.sync();
    a.sync();
    let copy = a.files();
    let mark = fs::read(a.file(".hewn-sync")).unwrap();
    for i in 0..2 {
        a.write(&format!("new{i}.ics"), &event(&format!("new{i}"), "x"));
        a.sync();
    }
    a.swap("away", None);
    copy.iter().for_each(|(name, text)| a.write(name, text));
    fs::write(a.file(".hewn-sync"), mark).unwrap();
    assert_eq!(a.sync_with(Answer::None), Err(Error::OtherFolder));
    assert_eq!(data.lock().unwrap().items.len(), 10);
}

/// An older version of the library writes the state without what it does not know.
#[test]
fn a_state_without_the_newer_fields() {
    let (data, a, _) = start(8);
    a.sync();
    data.lock().unwrap().delete("e1.ics");
    a.sync();
    data.lock().unwrap().swallows_with_tag = true;
    a.write("e0.ics", &event("e0", "edited"));
    a.sync();
    data.lock().unwrap().swallows_with_tag = false;
    let base = a.base.join("state/calendar.json.removed");
    let group = fs::read_dir(&base).unwrap().next().unwrap().unwrap().path();
    fs::rename(group, base.join("1641038400-aa")).unwrap();
    a.change_state(|state| {
        state.as_object_mut().unwrap().remove("clock").unwrap();
        state["items"]["e0.ics"].as_object_mut().unwrap().remove("before").unwrap();
    });
    a.sync();
    a.sync();
    // The edit is taken back as an ordinary change, and kept.
    assert_eq!(a.removed().len(), 1);
    assert!(everywhere(&a, &data).contains(&event("e0", "edited")));
}

/// When several cannot be written at once, each is written by itself, and
/// nothing is left behind.
#[test]
fn items_arrive_when_they_cannot_be_written_at_once() {
    let (data, a, _) = start(5);
    fs::create_dir(a.file(".hewn-sync.3.part")).unwrap();
    assert_eq!(a.sync().received.len(), 5);
    fs::remove_dir(a.file(".hewn-sync.3.part")).unwrap();
    data.lock().unwrap().put("e0.ics", &event("e0", "changed"));
    data.lock().unwrap().put("e1.ics", "BEGIN:VCALENDAR");
    a.sync();
    let hidden: Vec<String> = fs::read_dir(a.folder()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).filter(|n| n.starts_with('.')).collect();
    assert_eq!(hidden, [".hewn-sync"]);
    assert_eq!(a.text("e0.ics"), event("e0", "changed"));
}

/// How long many items take: `cargo test --release --test folder -- --ignored --nocapture how_long`.
#[test]
#[ignore = "measures only"]
fn how_long() {
    let count: usize = std::env::var("HEWN_SYNC_ITEMS").map_or(1000, |s| s.parse().unwrap());
    let (data, a, _) = start(count);
    let time = |what: &str| {
        let start = std::time::Instant::now();
        a.sync();
        println!("{what}: {:.1} s, {:.1} ms for each", start.elapsed().as_secs_f32(), start.elapsed().as_secs_f32() * 1000.0 / count as f32);
    };
    time("all new");
    time("nothing to do");
    for i in 0..count {
        data.lock().unwrap().put(&format!("e{i}.ics"), &event(&format!("e{i}"), "changed"));
    }
    time("all changed there");
    for i in 0..count {
        a.write(&format!("e{i}.ics"), &event(&format!("e{i}"), "changed here"));
    }
    time("all changed here");
}

// Found by the fifth review.

fn json(a: &Computer) -> serde_json::Value { serde_json::from_slice(&fs::read(a.state()).unwrap()).unwrap() }
fn there(data: &Shared) -> Vec<(String, String)> { data.lock().unwrap().items.iter().map(|(n, i)| (n.clone(), i.1.lines().filter(|l| l.starts_with("UID") || l.starts_with("SUMMARY") || l.starts_with("FN")).collect::<Vec<_>>().join(" "))).collect() }
fn has(all: &[String], text: &str) -> bool { all.iter().any(|t| t == text) }

/// The disk with the state is full for two syncs; the folder can be written.
#[test]
fn r5_state_disk_full_twice() {
    use std::os::unix::fs::PermissionsExt;
    let (data, a, _) = start(8);
    a.sync(); a.sync();
    a.write("e1.ics", &event("e1", "an edit that waits"));
    let state = a.base.join("state");
    for i in 0..3 {
        data.lock().unwrap().put("e0.ics", &event("e0", &format!("there {i}")));
        fs::set_permissions(&state, fs::Permissions::from_mode(0o500)).unwrap();
        println!("full {i}: {:?}  mark {}", a.sync_with(Answer::None), a.text(".hewn-sync").trim());
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let r = a.sync_with(Answer::None);
    println!("room again: {r:?} state {}", json(&a)["folder"]);
    assert!(r.is_ok(), "its own folder is taken for another: {r:?}");
}

/// A server that makes its items anew at every request (a time stamp in each).
#[test]
fn r5_kept_versions_without_end() {
    let (data, a, _) = start(20);
    data.lock().unwrap().churn = true;
    for _ in 0..30 { a.sync(); }
    let kept = replaced_files(&a.state()).unwrap().len();
    println!("{kept} kept versions of 20 items after 30 syncs");
    assert!(kept <= 20 * 10, "{kept}");
}

/// All items on the server become other people's, under the same names.
#[test]
fn r5_the_server_replaces_all_items_under_their_names() {
    let (data, a, _) = start(10);
    a.sync(); a.sync();
    for i in 0..10 { data.lock().unwrap().put(&format!("e{i}.ics"), &event(&format!("other {i}"), "somebody else's")); }
    let r = a.sync_with(Answer::None);
    println!("{:?}", r.as_ref().map(|r| (&r.received, &r.removed_here, &r.problems)));
    println!("removed {} replaced {}", a.removed().len(), replaced_files(&a.state()).unwrap().len());
    assert!(r.is_err(), "ten items are gone here, unasked, and not in removed_here");
}

/// UIDs of a megabyte: they are all kept in the state.
#[test]
fn r5_long_uids_fill_the_state() {
    let (data, a, _) = start(0);
    for i in 0..60 { data.lock().unwrap().put(&format!("e{i}.ics"), &event(&format!("{i}-{}", "x".repeat(1 << 20)), "x")); }
    a.sync();
    let size = fs::metadata(a.state()).unwrap().len();
    println!("state: {size}");
    assert!(size < 1 << 20, "{size}");
}

/// The file is renamed after the conflict and before the answer.
#[test]
fn r5_mine_after_a_rename_that_is_not_synced() {
    for one_uid in [true, false] {
        let (data, a, _) = start(8);
        a.sync();
        data.lock().unwrap().one_uid = one_uid;
        a.write("e0.ics", &event("e0", "mine"));
        data.lock().unwrap().put("e0.ics", &event("e0", "theirs"));
        let c = a.sync().conflicts;
        fs::rename(a.file("e0.ics"), a.file("Lunch.ics")).unwrap();
        settle(&a.folder(), &a.state(), &c[0], Settle::Mine).unwrap();
        for _ in 0..2 { println!("{one_uid} {:?}", a.sync()); }
        println!("{:?} {:?} {:?}", a.files().keys(), there(&data), a.status().problems);
        assert_eq!((a.files().len(), a.status().problems.len()), (8, 0), "{one_uid}: doubled");
    }
}

/// Two people, one file name; the one here has no UID.
#[test]
fn r5_two_people_one_conflict_and_theirs() {
    let (data, a) = contacts();
    a.sync();
    a.write("contact.vcf", &card(None, "Anna"));
    data.lock().unwrap().put("contact.vcf", &card(Some("z"), "Zoe"));
    let c = a.sync().conflicts;
    println!("{c:?}");
    if let Some(c) = c.first() { settle(&a.folder(), &a.state(), c, Settle::Theirs).unwrap(); }
    a.sync();
    assert!(has(&everywhere(&a, &data), &card(None, "Anna")), "Anna is nowhere: the question was not about her");
}

/// A run that changes nothing, with a server that gives no tags and no tokens.
#[test]
fn r5_a_run_that_changes_nothing_writes_nothing() {
    let (data, a, _) = start(3);
    { let mut d = data.lock().unwrap(); (d.no_tags, d.no_tokens) = (true, true); }
    a.sync(); a.sync();
    let before = fs::read(a.file(".hewn-sync")).unwrap();
    println!("{:?}", a.sync());
    assert_eq!(before, fs::read(a.file(".hewn-sync")).unwrap());
}

/// The server lists nothing and fails over single items.
#[test]
fn r5_requests_of_a_server_that_fails() {
    let (data, a, _) = start(1000);
    a.sync(); a.sync();
    { let mut d = data.lock().unwrap(); d.no_items = true; d.unlisted = true; d.forgotten = d.count + 1; d.requests = 0; }
    let r = a.sync_with(Answer::None);
    let n = data.lock().unwrap().requests;
    println!("{n} requests, {:?}", r.map(|r| r.problems.len()));
    assert!(n < 40, "{n} requests in one sync, all failing");
}

/// A server that gives items a name and a UID of its own.
#[test]
fn r5_own_names_and_own_uids() {
    let (data, a, _) = start(1);
    data.lock().unwrap().own_names = true;
    a.sync();
    a.write("lunch.ics", &event("lunch", "x"));
    for day in 0..12 {
        a.sync();
        let mut d = data.lock().unwrap();
        for (n, i) in d.items.iter_mut() { if n.starts_with("srv") { i.1 = i.1.replace("UID:lunch", &format!("UID:{n}")); } }
        drop(d);
        a.change_state(|s| for i in s["items"].as_object_mut().unwrap().values_mut() { if i["tried"].is_u64() { i["tried"] = (i["tried"].as_u64().unwrap() - 86_400).into(); } });
        println!("{day}: {} there", there(&data).len());
    }
    assert!(there(&data).len() <= 7, "one more each day: {}", there(&data).len());
}

/// Many items under new names: how long does pairing take?
#[test]
#[ignore = "measures only"]
fn r5_pairing_many() {
    let n = std::env::var("R5_N").map_or(3000, |s| s.parse().unwrap());
    let (data, a, _) = start(n);
    a.sync(); a.sync();
    { let mut d = data.lock().unwrap(); let items = std::mem::take(&mut d.items); d.forgotten = d.count + 1;
      for (name, i) in items { d.count += 1; let c = d.count; let h = (name.len() as u64 + c).wrapping_mul(0x9E37_79B9_7F4A_7C15); d.items.insert(format!("{h:016x}.ics"), (c, i.1.replace("first", "again"))); } }
    let t = std::time::Instant::now();
    let r = a.sync_with(Answer::None);
    println!("{n}: {:?} {:?}", t.elapsed(), r.map(|r| r.received.len()));
}

/// Changes at random on both sides, also in the middle of a sync, with every
/// bad habit of the server. Every text that nobody removed or replaced
/// himself is somewhere after each step.
#[test]
fn r5_nothing_is_lost_at_random() {
    use std::collections::BTreeSet;
    let number = |what: &str, or: u64| std::env::var(what).map_or(or, |s| s.parse().unwrap());
    let first = number("R5_FIRST", 1);
    let mut bad: Vec<String> = Vec::new();
    let kills = std::env::var_os("R5_KILLS").is_some();
    let (mut syncs, mut conflicts_seen, mut questions) = (0, 0, 0);
    let (begun, seconds, mut seeds) = (std::time::Instant::now(), number("R5_SECONDS", 500), 0);
    for seed in first..first + number("R5_SEEDS", 25) {
        if begun.elapsed().as_secs() > seconds { break; }
        seeds += 1;
        let mut x: u64 = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = move |n: usize| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; (x % n as u64) as usize };
        let data = Shared::default();
        let address = serve(&data);
        let mut a = Computer::new(&address);
        a.collection.collection_type = CollectionType::AddressBook;
        let live: Arc<Mutex<BTreeSet<String>>> = Arc::default();
        let no_uids = seed % 3 != 0;
        let mut count = 0;
        let mut log: Vec<String> = Vec::new();
        for i in 0..6 { let t = card((i % 2 == 0 || !no_uids).then_some(&format!("e{i}")), &format!("first {i}")); live.lock().unwrap().insert(t.clone()); data.lock().unwrap().put(&format!("e{i}.vcf"), &t); }
        { let mut d = data.lock().unwrap(); d.no_tokens = next(4) == 0; d.one_uid = next(2) == 0; }
        let _ = a.try_sync(true);
        let mut backup = { let d = data.lock().unwrap(); (d.items.clone(), d.count, d.log.len()) };
        let kept = |a: &Computer| -> Vec<String> { [a.copies(), a.removed(), replaced_files(&a.state()).unwrap().iter().map(|r| fs::read_to_string(&r.copy).unwrap()).collect()].concat() };
        // The person takes a text away.
        let gone_here = |a: &Computer, text: &str| { if !a.files().values().any(|t| t == text) { live.lock().unwrap().remove(text); } };
        'steps: for step in 0..60 {
            let files: Vec<String> = a.files().into_keys().collect();
            let names: Vec<String> = data.lock().unwrap().items.keys().cloned().collect();
            let what = match (std::env::var_os("R5_DOUBLES").is_some(), next(22)) { (true, 16) => 18, (_, w) => w };
            count += 1;
            let title = format!("t{seed}-{count}");
            if files.len() >= 2 && names.len() >= 2 {
                let (f, g) = (files[next(files.len())].clone(), files[next(files.len())].clone());
                let (m, k) = (names[next(names.len())].clone(), names[next(names.len())].clone());
                log.push(format!("{step}: {what} {f} {g} | {m} {k} {title}"));
                let uid_line = |t: &str| t.lines().find(|l| l.starts_with("UID:")).map(|l| l[4..].to_owned());
                match what {
                    0 | 1 => { // a new item, perhaps over another
                        let uid = (next(3) > 0 || !no_uids).then(|| format!("u{seed}-{count}"));
                        let n = format!("n{}.vcf", next(6)); let t = card(uid.as_deref(), &title);
                        let old = a.files().get(&n).cloned(); a.write(&n, &t); live.lock().unwrap().insert(t); if let Some(o) = old { gone_here(&a, &o); } }
                    2..=4 => { let old = a.text(&f); let t = card(uid_line(&old).as_deref(), &title); a.write(&f, &t); live.lock().unwrap().insert(t); gone_here(&a, &old); }
                    5 => { let n = a.file(&format!("n{}.vcf", next(6))); let old = fs::read_to_string(&n).ok(); fs::rename(a.file(&f), n).unwrap(); if let Some(o) = old { gone_here(&a, &o); } }
                    6 if f != g => swap_files(&a, &f, &g),
                    7 if f != g => { let old = a.text(&g); fs::rename(a.file(&f), a.file(&g)).unwrap(); gone_here(&a, &old); }
                    8 => { let old = a.text(&f); fs::remove_file(a.file(&f)).unwrap(); gone_here(&a, &old); }
                    9..=13 => {
                        let mut d = data.lock().unwrap();
                        let before: Vec<String> = d.items.values().map(|i| i.1.clone()).collect();
                        match (what, next(4)) {
                            (9, 0) => { backup = (d.items.clone(), d.count, d.log.len()); }
                            (9, 1) => { let (i, c, l) = backup.clone(); d.items = i; d.count = if std::env::var_os("R5_REUSE").is_some() { c } else { d.count + 1000 * next(2) as u64 }; d.log.truncate(l); log.push("   restored".into()); }
                            (9, 2) => { let items = std::mem::take(&mut d.items); for (n, i) in items { d.count += 1; let c = d.count; d.log.push((c, n)); d.put(&format!("r{c}.vcf"), &i.1); } log.push("   all renamed there".into()); }
                            (9, _) => { d.forgotten = d.count; }
                            (10 | 11, _) => { let u = uid_line(&d.items[&m].1); let t = card(u.as_deref(), &title); live.lock().unwrap().insert(t.clone()); d.put(&m, &t); }
                            (12, 0 | 1) => { let uid = (next(3) > 0 || !no_uids).then(|| format!("s{seed}-{count}")); let t = card(uid.as_deref(), &title); live.lock().unwrap().insert(t.clone()); d.put(&format!("n{}.vcf", next(6)), &t); }
                            (12, _) => { let (p, q) = (d.items[&m].1.clone(), d.items[&k].1.clone()); d.put(&m, &q); d.put(&k, &p); }
                            (_, 0) => { let t = d.items[&m].1.clone(); d.delete(&m); let c = d.count; d.put(&format!("r{c}.vcf"), &t); }
                            _ => d.delete(&m),
                        }
                        let after: Vec<String> = d.items.values().map(|i| i.1.clone()).collect();
                        let mine: Vec<String> = [a.files().into_values().collect(), kept(&a)].concat();
                        for t in before { if !after.contains(&t) && !mine.contains(&t) { live.lock().unwrap().remove(&t); } }
                    }
                    14 => {
                        let mut d = data.lock().unwrap();
                        let n = next(11);
                        log.push(format!("   habit {n}"));
                        match n {
                            0 => d.swallows ^= true, 1 => d.swallows_with_tag ^= true, 2 => d.own_names ^= true, 3 => d.lies ^= true,
                            4 => d.full ^= true, 5 => d.never_matches ^= true, 6 => d.no_tokens ^= true, 7 => d.fixed_uid ^= true,
                            8 => d.lose_answer = Some(format!("n{}.vcf", next(6))),
                            9 => d.dislikes = (next(2) == 0).then(|| (f.clone(), [403, 409, 500][next(3)])),
                            _ => d.poison = (next(2) == 0).then(|| m.clone()),
                        }
                    }
                    15 => if let Some(c) = conflicts(&a.state()).unwrap().first() {
                        let how = [Settle::Mine, Settle::Both, Settle::Theirs][next(3)];
                        let t = fs::read_to_string(&c.copy).unwrap();
                        log.push(format!("   settle {c:?} {how:?}"));
                        let ok = settle(&a.folder(), &a.state(), c, how).is_ok();
                        if ok && how != Settle::Mine { live.lock().unwrap().remove(&t); }
                    }
                    16 => if let Some(r) = removed_files(&a.state()).unwrap().first() { let r2 = put_back(&a.folder(), &a.state(), r); log.push(format!("   put back {} {r2:?}", r.file)); }
                    17 if next(3) == 0 => { let _ = fs::remove_file(a.state()); log.push("   state lost".into()); }
                    _ => {
                        if next(4) == 0 { data.lock().unwrap().requests_left = Some(next(8) as u32); }
                        else if next(3) == 0 {
                            // Somebody edits, removes or renames in the middle.
                            let (folder, live, t2, n, how) = (a.folder(), live.clone(), title.clone(), next(8) as u32, next(4));
                            log.push(format!("   at request {n}: {how} {f} {g}"));
                            data.lock().unwrap().at_request = Some((n, Box::new(move || {
                                let Ok(old) = fs::read_to_string(folder.join(&f)) else { return };
                                let t = card(old.lines().find(|l| l.starts_with("UID:")).map(|l| &l[4..]), &t2);
                                let over = fs::read_to_string(folder.join(&g)).ok();
                                match how {
                                    0 | 1 => { fs::write(folder.join("new.tmp"), &t).unwrap(); fs::rename(folder.join("new.tmp"), folder.join(&f)).unwrap(); live.lock().unwrap().insert(t); }
                                    2 => fs::remove_file(folder.join(&f)).unwrap(),
                                    _ => fs::rename(folder.join(&f), folder.join(&g)).unwrap(),
                                }
                                let now: Vec<String> = fs::read_dir(&folder).unwrap().filter_map(|e| fs::read_to_string(e.unwrap().path()).ok()).collect();
                                for o in [Some(old), over].into_iter().flatten() { if !now.contains(&o) { live.lock().unwrap().remove(&o); } }
                            })));
                        }
                        // The server fails for a while, and is well again within the run.
                        if std::env::var_os("R10_FAILS").is_some() && next(2) == 0 { let f = (next(5) as u32, 8 + next(20) as u32); log.push(format!("   fails {f:?}")); data.lock().unwrap().fails = Some(f); }
                        if kills && next(3) == 0 {
                            let (call, n, exchange) = (["rename", "renameat2", "unlink", "mkdir", "connect", "pwrite64"][next(6)], 1 + next(14), next(3) > 0);
                            // SAFETY of a test: read by the child only.
                            let died = r5_killed(&a, &address, call, n, exchange);
                            syncs += 1;
                            if std::env::var_os("R5_TRACE").is_some() { log.push(picture(&a, &data)); }
                            log.push(format!("   killed at {call} {n} exchange {exchange}: {died}"));
                        }
                        let mut answer = Answer::None;
                        for _ in 0..if kills && next(3) == 0 { 0 } else { 4 } {
                            let r = a.sync_with(answer);
                            syncs += 1;
                            log.push(format!("   {answer:?}: {r:?}"));
                            if let Ok(r) = &r { conflicts_seen += r.conflicts.len(); }
                            answer = match r {
                                Err(Error::ManyRemovals { side, .. }) => { questions += 1; if next(2) == 0 { Answer::Remove { side } } else { Answer::Restore { side } } }
                                Err(Error::OtherFolder) => { log.push("   OTHER FOLDER".into()); Answer::UseThisFolder }
                                _ => break,
                            };
                        }
                        { let mut d = data.lock().unwrap(); d.requests_left = None; d.at_request = None; }
                        for c in conflicts(&a.state()).unwrap() {
                            let (mine, theirs) = (uid_line(&fs::read_to_string(&c.copy).unwrap()), a.files().get(&c.file).and_then(|t| uid_line(t)));
                            if mine.is_some() && theirs.is_some() && mine != theirs && !log.iter().any(|l| l.starts_with("   settle") || l.contains("X")) { log.push("   (conflict file holds another by now)".into()); }
                        }
                    }
                }
            }
            if std::env::var_os("R5_TRACE").is_some() { log.push(picture(&a, &data)); }
            let mut all = everywhere(&a, &data);
            all.extend(fs::read_dir(a.folder()).unwrap().map(|e| e.unwrap()).filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).map(|e| fs::read_to_string(e.path()).unwrap()));
            let lost: Vec<String> = live.lock().unwrap().iter().filter(|t| !all.contains(t)).cloned().collect();
            if !lost.is_empty() { bad.push(format!("seed {seed} step {step}: LOST {lost:?}\n{}", log.join("\n"))); break 'steps; }
        }
        // All habits off: do both sides agree in the end?
        { let mut d = data.lock().unwrap(); (d.swallows, d.swallows_with_tag, d.own_names, d.lies, d.full, d.never_matches, d.fixed_uid) = Default::default(); (d.poison, d.dislikes, d.lose_answer) = Default::default(); d.one_uid = false; d.forgotten = d.count + 1; }
        for _ in 0..4 {
            if a.state().exists() { a.change_state(|s| for i in s["items"].as_object_mut().unwrap().values_mut() { if i["tried"].is_u64() { i["tried"] = 0.into(); i["tries"] = 1.into(); } }); }
            let r = a.try_sync(true); log.push(format!("end: {r:?}"));
            if std::env::var_os("R5_TRACE").is_some() { log.push(picture(&a, &data)); }
        }
        let sorted = |mut v: Vec<String>| { v.sort(); v };
        let (mine, theirs) = (sorted(a.files().into_values().collect()), sorted(data.lock().unwrap().items.values().map(|i| i.1.clone()).collect()));
        if mine != theirs { bad.push(format!("seed {seed}: SIDES DIFFER {} {}\n mine {:?}\n theirs {:?}\n{}", mine.len(), theirs.len(), mine.iter().filter(|t| !theirs.contains(t)).collect::<Vec<_>>(), theirs.iter().filter(|t| !mine.contains(t)).collect::<Vec<_>>(), log.join("\n"))); }
        let doubled: Vec<&String> = theirs.iter().enumerate().filter(|(i, t)| theirs[..*i].contains(t)).map(|(_, t)| t).collect();
        if std::env::var_os("R5_DOUBLES").is_some() && !doubled.is_empty() && !["put back", "state lost", "restored", "habit 0", "habit 1", "habit 2", "OTHER"].iter().any(|w| log.iter().any(|l| l.contains(w) && !l.starts_with("end"))) {
            bad.push(format!("seed {seed}: DOUBLED {doubled:?}\n{}", log.join("\n")));
        }
        let all = everywhere(&a, &data);
        let lost: Vec<String> = live.lock().unwrap().iter().filter(|t| !all.contains(t)).cloned().collect();
        if !lost.is_empty() { bad.push(format!("seed {seed} end: LOST {lost:?}\n{}", log.join("\n"))); }
        if log.iter().any(|l| l.contains("OTHER FOLDER")) { bad.push(format!("seed {seed}: OTHERFOLDER\n{}", log.join("\n"))); }
    }
    println!("{seeds} seeds, {syncs} syncs, {conflicts_seen} conflicts, {questions} questions, {} bad", bad.len());
    bad.sort_by_key(|b| b.len());
    for b in &bad { println!("BAD {}", b.lines().next().unwrap()); }
    for b in bad.iter().take(3) { println!("---- {b}"); }
    assert!(bad.is_empty());
}

fn r5_killed(a: &Computer, address: &str, syscall: &str, n: usize, exchange: bool) -> bool {
    let mut s = std::process::Command::new("strace");
    s.args(["-f", "-qq", "-o", "/dev/null", "-e", &format!("trace={syscall},renameat2")]);
    if !exchange { s.args(["-e", "inject=renameat2:error=EINVAL"]); }
    s.args(["-e", &format!("inject={syscall}:signal=KILL:when={n}")]);
    s.arg(std::env::current_exe().unwrap()).args(["--exact", "r3_child", "--nocapture"]);
    s.env("R3_BASE", &a.base).env("R3_ADDRESS", address).env("R3_DO", "sync").env("R5_CARDS", "1");
    !String::from_utf8_lossy(&s.output().unwrap().stdout).contains("child: ")
}

fn short(t: &str) -> String { t.lines().filter(|l| l.starts_with("UID") || l.starts_with("FN")).collect::<Vec<_>>().join(" ") }
fn picture(a: &Computer, data: &Shared) -> String {
    let files: Vec<String> = fs::read_dir(a.folder()).unwrap().map(|e| e.unwrap()).filter(|e| e.file_name() != ".hewn-sync").map(|e| format!("{}={}", e.file_name().to_string_lossy(), short(&fs::read_to_string(e.path()).unwrap()))).collect();
    let state: Vec<String> = if a.state().exists() { json(a)["items"].as_object().unwrap().iter().map(|(n, i)| format!("{n}->{} tag {} uid {} seen {} {}", i["file"], i["etag"], i["uid"], i["seen"], &i["sha256"].as_str().unwrap()[..6])).collect() } else { vec![] };
    let server: Vec<String> = data.lock().unwrap().items.iter().map(|(n, i)| format!("{n}#{}={}", i.0, short(&i.1))).collect();
    format!("      FILES {files:?}\n      STATE {state:?}\n      SERVER {server:?}")
}

/// Tags that count for each item (as SOGo's, from memory): after a restored
/// backup the tag this computer knows stands for somebody else's version,
/// and an edit here replaces that one, unseen.
#[test]
fn r5_a_tag_used_twice_and_an_edit() {
    let (data, a, _) = start(10);
    a.sync();
    let old = data.lock().unwrap().items.clone();
    a.write("e0.ics", &event("e0", "mine, yesterday"));
    a.sync(); a.sync();
    { let mut d = data.lock().unwrap(); d.items = old; d.count = 10; d.log.truncate(10); d.put("e0.ics", &event("e0", "an hour of somebody else's work")); }
    a.sync();
    a.write("e0.ics", &event("e0", "mine, today"));
    println!("{:?}", a.sync());
    assert!(has(&everywhere(&a, &data), &event("e0", "an hour of somebody else's work")), "overwritten on the server without a copy");
}

/// On the server Zoe takes the place of Anna, who was edited here.
#[test]
fn r5_somebody_else_in_her_place() {
    let (data, a) = contacts();
    for n in ["a", "b", "c", "d", "e"] { data.lock().unwrap().put(&format!("{n}.vcf"), &card(Some(n), n)); }
    a.sync(); a.sync();
    a.write("a.vcf", &card(Some("a"), "Anna, new number"));
    data.lock().unwrap().put("a.vcf", &card(Some("z"), "Zoe"));
    let r = a.sync();
    println!("{r:?}");
    for c in &r.conflicts { settle(&a.folder(), &a.state(), c, Settle::Theirs).unwrap(); }
    a.sync();
    println!("{:?} {:?}", there(&data), a.files().keys());
    assert!(everywhere(&a, &data).iter().any(|t| t.contains("UID:a\r")), "Anna is nowhere");
}

/// Ten exports without a UID copied over ten contacts.
#[test]
fn r5_ten_without_uid_over_ten_others() {
    let (data, a) = contacts();
    for i in 0..10 { data.lock().unwrap().put(&format!("c{i}.vcf"), &card(Some(&format!("u{i}")), &format!("old {i}"))); }
    a.sync(); a.sync();
    for i in 0..10 { a.write(&format!("c{i}.vcf"), &card(None, &format!("telephone {i}"))); }
    let r = a.sync_with(Answer::None);
    println!("{:?} there {:?}", r, there(&data));
    assert!(r.is_err(), "ten contacts replaced on the server, unasked");
}

/// Names on the server that belong to somebody else now, with everything
/// that can have happened here meanwhile.
#[test]
fn r5_names_taken_by_others() {
    let (data, a) = contacts();
    for i in 0..12 {
        data.lock().unwrap().put(&format!("c{i}.vcf"), &card(Some(&format!("u{i}")), &format!("old {i}")));
    }
    a.sync();
    a.sync();
    a.write("c1.vcf", &card(Some("u1"), "edited"));
    fs::remove_file(a.file("c2.vcf")).unwrap();
    {
        let mut data = data.lock().unwrap();
        for i in 0..3 {
            data.put(&format!("c{i}.vcf"), &card(Some(&format!("other {i}")), "other"));
        }
        // These two only changed places.
        data.put("c5.vcf", &card(Some("u6"), "old 6"));
        data.put("c6.vcf", &card(Some("u5"), "old 5"));
        // This one moved on, and somebody else has its place.
        data.put("c7.vcf", &card(Some("other 7"), "other"));
        data.put("new.vcf", &card(Some("u7"), "old 7"));
    }
    let report = a.sync();
    assert_eq!((report.removed_here.as_slice(), report.sent.as_slice(), report.removed_there.len()), (&["c0.vcf".to_owned()][..], &["c1.vcf".to_owned()][..], 0));
    assert_eq!((report.received.len(), report.conflicts.len(), report.problems), (4, 0, vec![]));
    assert_eq!(a.removed(), [card(Some("u0"), "old 0")]);
    // The name was free again by then.
    assert_eq!(a.text("c0.vcf"), card(Some("other 0"), "other"));
    assert_eq!((a.text("c5.vcf"), a.text("c7.vcf")), (card(Some("u5"), "old 5"), card(Some("u7"), "old 7")));
    let there = on_the_server(&data);
    assert_eq!((a.files().len(), there.len(), &there["u1"]), (14, 14, &card(Some("u1"), "edited")));
    assert_eq!(a.sync(), nothing());
}

/// All names taken by others is a question, which holds over a failed run,
/// and both answers work.
#[test]
fn r5_all_names_taken_by_others() {
    for restore in [false, true] {
        let (data, a, _) = start(10);
        a.sync();
        a.sync();
        for i in 0..10 {
            data.lock().unwrap().put(&format!("e{i}.ics"), &event(&format!("other {i}"), "other"));
        }
        let asked = Err(Error::ManyRemovals { side: HERE, removed: 10, total: 10 });
        assert_eq!(a.sync_with(Answer::None), asked);
        assert_eq!(a.sync_with(Answer::None), asked, "asked again");
        assert_eq!((a.files().len(), a.text("e3.ics")), (10, event("e3", "first")));
        let answer = if restore { Answer::Restore { side: HERE } } else { Answer::Remove { side: HERE } };
        data.lock().unwrap().requests_left = Some(1);
        assert!(a.sync_with(answer).is_err());
        data.lock().unwrap().requests_left = None;
        a.sync_with(Answer::None).unwrap();
        let count = if restore { 20 } else { 10 };
        assert_eq!((a.files().len(), data.lock().unwrap().items.len(), a.removed().len()), (count, count, 20 - count));
        assert_eq!(a.sync(), nothing());
    }
}

/// Also what is removed there may be another version than the known one.
#[test]
fn r5_a_tag_used_twice_and_a_removal() {
    let (data, a, _) = start(10);
    a.sync();
    a.sync();
    let tag = data.lock().unwrap().items["e0.ics"].0;
    data.lock().unwrap().items.insert("e0.ics".into(), (tag, event("e0", "somebody else's")));
    fs::remove_file(a.file("e0.ics")).unwrap();
    a.sync();
    assert_eq!(data.lock().unwrap().items.len(), 9);
    assert!(everywhere(&a, &data).contains(&event("e0", "somebody else's")));
}

/// A server that writes everything in its own way gives one more kept
/// version for each edit, not for each sync.
#[test]
fn r5_an_edit_that_is_refused_again_and_again() {
    let (data, a, _) = start(3);
    data.lock().unwrap().rewrites = true;
    a.sync();
    a.write("e0.ics", &event("e0", "one"));
    a.sync();
    let tag = data.lock().unwrap().items["e0.ics"].0;
    data.lock().unwrap().items.insert("e0.ics".into(), (tag, event("e0", "in its own way")));
    data.lock().unwrap().dislikes = Some(("e0.ics".into(), 403));
    a.write("e0.ics", &event("e0", "two"));
    let before = replaced_files(&a.state()).unwrap().len();
    for _ in 0..5 {
        a.sync();
    }
    assert_eq!(replaced_files(&a.state()).unwrap().len(), before + 1);
}

/// A server cannot fill the disk in one sync, nor the memory in one round.
#[test]
fn r5_limits_for_a_sync() {
    let (data, _, address) = start(0);
    for i in 0..60 {
        data.lock().unwrap().put(&format!("e{i}.ics"), &event(&format!("e{i}"), &"x".repeat(10_000)));
    }
    let a = Computer::with(&address, Options { max_sync: 300_000, ..Options::default() });
    assert_eq!(a.sync_with(Answer::None), Err(Error::TooLarge));
    assert!(a.files().len() < 40);
    // Rounds that are too large come one by one.
    let b = Computer::with(&address, Options { max_answer: 100_000, ..Options::default() });
    assert_eq!((b.sync().received.len(), b.sync()), (60, nothing()));
}

/// After "the server's version" the copy can still be found.
#[test]
fn r5_the_copy_not_wanted_is_kept_for_a_while() {
    let (data, a, _) = start(3);
    a.sync();
    a.write("e0.ics", &event("e0", "mine"));
    data.lock().unwrap().put("e0.ics", &event("e0", "theirs"));
    let conflicts = a.sync().conflicts;
    settle(&a.folder(), &a.state(), &conflicts[0], Settle::Theirs).unwrap();
    assert_eq!((a.copies().len(), a.text("e0.ics")), (0, event("e0", "theirs")));
    assert!(replaced_files(&a.state()).unwrap().iter().any(|r| r.file == "e0.ics" && fs::read_to_string(&r.copy).unwrap() == event("e0", "mine")));
}

/// Two people with one file name, one of them without a UID, never meet in
/// a conflict: both stay.
#[test]
fn r5_two_people_are_no_conflict() {
    for (here, there) in [(None, Some("z")), (Some("a"), None), (Some("a"), Some("z"))] {
        let (data, a) = contacts();
        a.sync();
        a.write("contact.vcf", &card(here, "Anna"));
        data.lock().unwrap().put("contact.vcf", &card(there, "Zoe"));
        let report = a.sync();
        assert_eq!((report.conflicts, report.problems), (vec![], vec![]));
        let mut files: Vec<String> = a.files().into_values().collect();
        files.sort_by_key(|t| t.contains("Zoe"));
        assert_eq!((files, data.lock().unwrap().items.len()), (vec![card(here, "Anna"), card(there, "Zoe")], 2));
        assert_eq!(a.sync(), nothing());
    }
}

/// Two others in a file are no reason to remove the item that was in it.
#[test]
fn r5_several_others_in_a_known_file() {
    let (data, a) = contacts();
    for i in 0..5 {
        data.lock().unwrap().put(&format!("c{i}.vcf"), &card(Some(&format!("u{i}")), "x"));
    }
    a.sync();
    a.write("c0.vcf", &(card(Some("other"), "one") + &card(Some("another"), "two")));
    let report = a.sync();
    assert_eq!(report.problems, [Problem { file: "c0.vcf".into(), reason: ProblemReason::SeveralItems }]);
    assert_eq!((report.removed_there.len(), data.lock().unwrap().items.len()), (0, 5));
}

/// A server that gives a new item another UID under the same name: it is
/// the same item, and is not sent again.
#[test]
fn r5_a_new_uid_for_an_item_just_sent() {
    let (data, a, _) = start(5);
    a.sync();
    a.write("lunch.ics", &event("lunch", "x"));
    a.sync();
    data.lock().unwrap().put("lunch.ics", &event("the server's own", "x"));
    a.sync();
    assert_eq!((data.lock().unwrap().items.len(), a.files().len(), a.text("lunch.ics")), (6, 6, event("the server's own", "x")));
    assert_eq!((a.copies().len(), a.sync()), (0, nothing()));
}

/// What was written here is marked, so that it goes after the server's when
/// there is too much.
#[test]
fn r5_versions_from_here_are_marked() {
    let (data, a, _) = start(3);
    a.sync();
    a.write("e0.ics", &event("e0", "mine"));
    a.sync();
    a.sync();
    for name in ["e0", "e1"] {
        data.lock().unwrap().put(&format!("{name}.ics"), &event(name, "theirs"));
    }
    a.sync();
    for replaced in replaced_files(&a.state()).unwrap() {
        let group = replaced.copy.parent().unwrap().to_str().unwrap().to_owned();
        assert_eq!(group.ends_with("-mine"), fs::read_to_string(&replaced.copy).unwrap() == event("e0", "mine"), "{group}");
    }
}

#[test]
fn r5_reading_many_large_items() {
    let (data, _, address) = start(0);
    let names: Vec<String> = (0..60).map(|i| format!("e{i}.ics")).collect();
    names.iter().for_each(|name| data.lock().unwrap().put(name, &event(name, &"x".repeat(10_000))));
    let a = Computer::with(&address, Options { max_answer: 550_000, ..Options::default() });
    assert_eq!(a.client.read(&a.collection, &names), Err(Error::TooLarge));
    assert_eq!(a.client.read(&a.collection, &names[..50]).unwrap().len(), 50);
    assert_eq!(a.sync().received.len(), 60);
}

/// Two contacts exchange their files and only one has a UID.
#[test]
fn r5_files_exchanged_and_only_one_has_a_uid() {
    let (data, a) = contacts();
    for (name, uid) in [("a", Some("a")), ("b", None), ("c", Some("c")), ("d", Some("d")), ("e", None)] {
        data.lock().unwrap().put(&format!("{name}.vcf"), &card(uid, name));
    }
    a.sync();
    a.sync();
    swap_files(&a, "a.vcf", "b.vcf");
    assert_eq!(a.sync(), nothing());
    // One that gets a UID is still the same.
    a.write("e.vcf", &card(Some("e"), "with a UID now"));
    assert_eq!((a.sync().sent, data.lock().unwrap().items.len()), (vec!["e.vcf".to_owned()], 5));
}

/// New names that the server calls removed.
#[test]
fn r5_new_names_that_are_called_removed() {
    let (data, a, _) = start(6);
    a.sync();
    a.sync();
    {
        let mut data = data.lock().unwrap();
        for i in 0..6 {
            data.delete(&format!("e{i}.ics"));
            data.put(&format!("srv{i}.ics"), &event(&format!("e{i}"), "first"));
        }
        data.delete("in the trash.ics");
        data.lies = true;
    }
    assert_eq!(a.sync(), nothing());
    assert_eq!((a.files().len(), data.lock().unwrap().items.len()), (6, 6));
}

// Found by the sixth review.

fn replaced(a: &Computer) -> Vec<String> { replaced_files(&a.state()).unwrap().iter().map(|r| fs::read_to_string(&r.copy).unwrap()).collect() }

/// Anna is made here and sent. Before the next sync the server is put back
/// from a backup and somebody makes Zoe under the same name. Nobody removed
/// Anna, and she was never seen on the server.
#[test]
fn r6_somebody_else_in_the_place_of_a_new_item() {
    let (data, a) = contacts();
    for n in ["p", "q", "r"] { data.lock().unwrap().put(&format!("{n}.vcf"), &card(Some(n), n)); }
    a.sync(); a.sync();
    let backup = { let d = data.lock().unwrap(); d.items.clone() };
    a.write("contact.vcf", &card(Some("anna"), "Anna"));
    a.sync();
    { let mut d = data.lock().unwrap(); d.items = backup; d.put("contact.vcf", &card(Some("zoe"), "Zoe")); }
    for _ in 0..3 { println!("{:?}", a.sync()); }
    println!("files {:?}\nthere {:?}\nremoved {} replaced {}", a.files().keys(), there(&data), a.removed().len(), replaced(&a).len());
    let anna = card(Some("anna"), "Anna");
    assert!(a.files().values().any(|t| *t == anna) || a.removed().contains(&anna) || a.copies().contains(&anna), "Anna went without a word");
}

/// The same for ten at once: no question.
#[test]
fn r6_ten_new_items_replaced_unasked() {
    let (data, a) = contacts();
    a.sync();
    for i in 0..10 { a.write(&format!("c{i}.vcf"), &card(Some(&format!("u{i}")), &format!("mine {i}"))); }
    a.sync();
    { let mut d = data.lock().unwrap(); d.items.clear(); for i in 0..10 { d.put(&format!("c{i}.vcf"), &card(Some(&format!("z{i}")), &format!("theirs {i}"))); } }
    let r = a.sync_with(Answer::None);
    println!("{r:?} removed {} replaced {}", a.removed().len(), replaced(&a).len());
    assert!(r.is_err() || a.files().len() == 20 || a.copies().len() == 10, "ten contacts replaced here, unasked");
}

/// Ten contacts with UIDs, replaced on the server by ten others without.
#[test]
fn r6_ten_without_uid_on_the_server() {
    let (data, a) = contacts();
    for i in 0..10 { data.lock().unwrap().put(&format!("c{i}.vcf"), &card(Some(&format!("u{i}")), &format!("old {i}"))); }
    a.sync(); a.sync();
    for i in 0..10 { data.lock().unwrap().put(&format!("c{i}.vcf"), &card(None, &format!("others {i}"))); }
    let r = a.sync_with(Answer::None);
    println!("{r:?} removed {} replaced {}", a.removed().len(), replaced(&a).len());
    assert!(r.is_err(), "ten contacts replaced here, unasked");
}

/// The server gives out half an item, cut off within its UID.
#[test]
fn r6_half_an_item_removes_the_whole_one() {
    let (data, a, _) = start(8);
    a.sync(); a.sync();
    let whole = event("e0", "first");
    let cut = whole.find("UID:e0").unwrap() + 5;
    data.lock().unwrap().put("e0.ics", &whole[..cut]);
    println!("{:?}\n{:?}", a.try_sync(false), a.files().keys());
    assert!(a.file("e0.ics").exists(), "the good file went, and nothing came for it");
}

/// The server gives ten broken items: only the question is in the way.
#[test]
fn r6_two_half_items_a_day() {
    let (data, a, _) = start(40);
    a.sync(); a.sync();
    for i in 0..9 { data.lock().unwrap().put(&format!("e{i}.ics"), "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:e"); }
    println!("{:?}", a.try_sync(false).map(|r| (r.removed_here, r.problems.len())));
    assert_eq!(a.files().len(), 40);
}

/// A file system without "rename only if free" (NFS): the person saves the
/// file between the second name and the end of the first.
#[test]
fn r6_saved_between_link_and_unlink_removing() { r6_race(true); }
#[test]
fn r6_saved_between_link_and_unlink_replacing() { r6_race(false); }
fn r6_race(remove: bool) {
    use std::os::unix::fs::MetadataExt;
    let (data, a, address) = start(8);
    a.sync(); a.sync();
    if remove { data.lock().unwrap().delete("e0.ics"); } else { data.lock().unwrap().put("e0.ics", &event("e0", "theirs")); }
    let mut s = std::process::Command::new("strace");
    s.args(["-f", "-qq", "-o", "/dev/null", "-e", "trace=unlink,renameat2", "-e", "inject=renameat2:error=EINVAL", "-e", "inject=unlink:delay_enter=700000"]);
    s.arg(std::env::current_exe().unwrap()).args(["--exact", "r3_child", "--nocapture"]);
    s.env("R3_BASE", &a.base).env("R3_ADDRESS", &address).env("R3_DO", "sync").stdout(std::process::Stdio::piped());
    let child = s.spawn().unwrap();
    let edit = event("e0", "an hour of work");
    fs::write(a.base.join("new"), &edit).unwrap();
    let begun = std::time::Instant::now();
    let mut done = false;
    while begun.elapsed().as_secs() < 40 && !done {
        let ino = fs::symlink_metadata(a.file("e0.ics")).map(|m| m.ino()).ok();
        let twice = fs::read_dir(a.folder()).unwrap().flatten().any(|e| e.file_name().to_string_lossy().ends_with(".tmp") && e.metadata().ok().map(|m| m.ino()) == ino && ino.is_some());
        if twice { fs::rename(a.base.join("new"), a.file("e0.ics")).unwrap(); done = true; }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let out = child.wait_with_output().unwrap();
    println!("{done} {}", String::from_utf8_lossy(&out.stdout).lines().find(|l| l.contains("child: ")).unwrap_or("-"));
    // With a plain move there are never two names, and nothing to try.
    if !done { return; }
    let mut all = everywhere(&a, &data); all.extend(replaced(&a));
    all.extend(fs::read_dir(a.folder()).unwrap().flatten().filter_map(|e| fs::read_to_string(e.path()).ok()));
    assert!(has(&all, &edit), "the edit saved meanwhile is nowhere");
}


/// The version the server has cannot be read just now, and its tag is one
/// used twice: the update goes out all the same.
#[test]
fn r6_a_tag_used_twice_and_not_readable() {
    let (data, a, _) = start(10);
    a.sync();
    let old = data.lock().unwrap().items.clone();
    a.write("e0.ics", &event("e0", "mine, yesterday"));
    a.sync(); a.sync();
    { let mut d = data.lock().unwrap(); d.items = old; d.count = 10; d.log.truncate(10); d.put("e0.ics", &event("e0", "an hour of somebody else's work")); }
    a.sync();
    data.lock().unwrap().poison = Some("e0.ics".into());
    a.write("e0.ics", &event("e0", "mine, today"));
    println!("{:?}", a.sync());
    let mut all = everywhere(&a, &data); all.extend(replaced(&a));
    assert!(has(&all, &event("e0", "an hour of somebody else's work")), "overwritten on the server without a copy");
}

/// Ten thousand removed files are kept. From then on nothing else is.
#[test]
fn r6_many_removed_files_push_out_everything_else() {
    let (data, a, _) = start(3);
    a.sync(); a.sync();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let base = a.base.join("state/calendar.json.removed");
    for i in 0..10_000 { let g = base.join(format!("{now}-{i:016x}")); fs::create_dir_all(&g).unwrap(); fs::write(g.join(format!("old{i}.ics")), "x").unwrap(); }
    a.write("e0.ics", &event("e0", "mine"));
    data.lock().unwrap().put("e0.ics", &event("e0", "theirs"));
    let r = a.sync();
    settle(&a.folder(), &a.state(), &r.conflicts[0], Settle::Theirs).unwrap();
    let before = replaced(&a).len();
    let began = std::time::Instant::now();
    a.sync();
    println!("kept {before} -> {} after the next sync ({:?}); {:?}", replaced(&a).len(), began.elapsed(), a.status().copies_dropped);
    assert!(has(&replaced(&a), &event("e0", "mine")), "the copy set aside a moment ago is gone");
}



/// The fifth review's test of a server that gives names and UIDs of its own,
/// with a day between two syncs.
#[test]
fn r6_own_names_and_own_uids_day_by_day() {
    let (data, a, _) = start(1);
    data.lock().unwrap().own_names = true;
    a.sync();
    a.write("lunch.ics", &event("lunch", "x"));
    for _ in 0..12 {
        a.sync();
        for (n, i) in data.lock().unwrap().items.iter_mut() { if n.starts_with("srv") { i.1 = i.1.replace("UID:lunch", &format!("UID:{n}")); } }
        a.change_state(|s| for i in s["items"].as_object_mut().unwrap().values_mut() { if let Some(t) = i["tried"].as_u64() { i["tried"] = (t - 86_400).into(); } });
    }
    assert!(there(&data).len() <= 7);
}

/// A folder has the place of a file whose item is another one's now, and the
/// server fails when it is asked for the name that stands in the state.
#[test]
fn r6_a_lost_name_stays_a_problem() {
    let (data, a, _) = start(8);
    a.sync(); a.sync();
    data.lock().unwrap().put("e0.ics", &event("other", "x"));
    data.lock().unwrap().poisons = vec!["\u{1}e0.ics".into()];
    fs::remove_file(a.file("e0.ics")).unwrap();
    fs::create_dir(a.file("e0.ics")).unwrap();
    println!("{:?}", a.sync());
    fs::remove_dir(a.file("e0.ics")).unwrap();
    for _ in 0..3 { println!("{:?}", a.sync()); }
    assert!(a.sync().problems.is_empty());
}

/// Anna comes back beside Zoe when the person says so.
#[test]
fn r6_anna_comes_back_beside_zoe() {
    let (data, a) = contacts();
    a.sync();
    a.write("contact.vcf", &card(Some("anna"), "Anna"));
    a.sync();
    data.lock().unwrap().put("contact.vcf", &card(Some("zoe"), "Zoe"));
    let conflicts = a.sync().conflicts;
    settle(&a.folder(), &a.state(), &conflicts[0], Settle::Mine).unwrap();
    a.sync();
    let there = on_the_server(&data);
    assert_eq!((there.len(), &there["anna"], &there["zoe"]), (2, &card(Some("anna"), "Anna"), &card(Some("zoe"), "Zoe")));
    assert_eq!((a.files().len(), a.sync()), (2, nothing()));
}

// Found by the seventh review.

fn no_uid(text: &str) -> String { text.split_inclusive('\n').filter(|l| !l.starts_with("UID:")).collect() }

/// The server saves without the UID and gives a tag. A contact is edited on
/// both sides: is it one contact afterwards?
#[test]
fn r7_a_server_that_drops_uids_edited_on_both_sides() {
    let (data, a) = contacts();
    data.lock().unwrap().drops_uids = true;
    for i in 0..6 { a.write(&format!("c{i}.vcf"), &card(Some(&format!("u{i}")), &format!("c{i}"))); }
    a.sync(); a.sync(); assert_eq!(a.sync(), nothing());
    println!("{:?}\n{:?}", a.files().values().map(|t| short(t)).collect::<Vec<_>>(), there(&data));
    for round in 0..4 {
        let now = a.text("c0.vcf");
        a.write("c0.vcf", &now.replace("END:", &format!("NOTE:mine {round}\r\nEND:")));
        let old = data.lock().unwrap().items["c0.vcf"].1.clone();
        data.lock().unwrap().put("c0.vcf", &old.replace("END:", &format!("TEL:{round}\r\nEND:")));
        let r = a.sync();
        println!("{round}: {r:?}\n   there {:?}\n   conflicts {}", there(&data), a.copies().len());
        a.sync();
    }
    assert_eq!(data.lock().unwrap().items.len(), 6, "one contact became several on the server");
}

/// The server drops the UID of a known contact once, with an edit waiting.
#[test]
fn r7_a_uid_dropped_with_an_edit_waiting() {
    let (data, a, _) = start(8);
    a.sync(); a.sync();
    data.lock().unwrap().put("e0.ics", &no_uid(&event("e0", "first")));
    a.write("e0.ics", &event("e0", "mine"));
    println!("{:?}\n{:?}\n{:?}", a.sync(), a.files().keys(), there(&data));
    println!("{:?}", a.sync());
    assert!(has(&everywhere(&a, &data), &event("e0", "mine")));
    assert_eq!((a.files().len(), data.lock().unwrap().items.len()), (8, 8), "doubled");
}

/// All UIDs dropped at once, and nothing else: they are the same items.
#[test]
fn r7_all_uids_dropped_is_no_question() {
    let (data, a, _) = start(10);
    a.sync();
    a.sync();
    let all = data.lock().unwrap().items.clone();
    for (n, i) in &all {
        data.lock().unwrap().put(n, &no_uid(&i.1));
    }
    let report = a.sync();
    assert_eq!((report.received.len(), report.removed_here.len(), report.conflicts.len()), (10, 0, 0));
    assert_eq!((a.files().len(), data.lock().unwrap().items.len()), (10, 10));
    assert_eq!(a.sync(), nothing());
}

/// One UID dropped a day, for as long as it takes; then they come back.
#[test]
fn r7_uids_dropped_and_back_again() {
    let (data, a, _) = start(12);
    a.sync(); a.sync();
    for round in 0..3 {
        for i in 0..12 {
            let n = format!("e{i}.ics");
            data.lock().unwrap().put(&n, &no_uid(&event(&format!("e{i}"), &format!("r{round}"))));
            a.try_sync(true).unwrap();
            data.lock().unwrap().put(&n, &event(&format!("e{i}"), &format!("r{round}")));
            a.try_sync(true).unwrap();
        }
    }
    assert_eq!((a.files().len(), data.lock().unwrap().items.len(), a.copies().len()), (12, 12, 0));
    assert_eq!(a.files().into_values().collect::<Vec<_>>().len(), 12);
    assert_eq!(a.sync(), nothing());
}

/// A server that gives each new item a UID of its own, and a tag with it
/// (as DavMail may, from memory). Every new item is a conflict; the person
/// says "mine" each time.
#[test]
fn r7_a_server_that_changes_uids_and_mine() {
    let (data, a, _) = start(5);
    a.sync();
    data.lock().unwrap().changes_uids = true;
    a.write("lunch.ics", &event("lunch", "x"));
    a.sync();
    for round in 0..4 {
        // Its lists have other tags than its answers.
        let new: Vec<(String, String)> = data.lock().unwrap().items.iter().filter(|(_, i)| i.1.contains("UID:own")).map(|(n, i)| (n.clone(), i.1.clone())).collect();
        for (n, t) in new { data.lock().unwrap().put(&n, &t); }
        let r = a.sync();
        println!("{round}: {} conflicts, {} there, {} here", a.copies().len(), data.lock().unwrap().items.len(), a.files().len());
        let Some(c) = r.conflicts.first() else { continue };
        settle(&a.folder(), &a.state(), c, Settle::Mine).unwrap();
        a.sync();
    }
    assert_eq!(data.lock().unwrap().items.len(), 6, "one appointment became several on the server");
}

/// The same server: ten new items made here, and nobody else in the world.
#[test]
fn r7_a_server_that_changes_uids_is_quiet() {
    for drops in [false, true] {
        let (data, a, _) = start(5);
        a.sync();
        if drops { data.lock().unwrap().drops_uids = true; } else { data.lock().unwrap().changes_uids = true; }
        for i in 0..10 { a.write(&format!("n{i}.ics"), &event(&format!("n{i}"), "x")); }
        a.sync();
        // A tag of its own, as when it is touched there.
        for i in 0..10 { let mut d = data.lock().unwrap(); let t = d.items[&format!("n{i}.ics")].1.clone(); d.put(&format!("n{i}.ics"), &t); }
        let r = a.sync();
        println!("drops {drops}: conflicts {} files {} there {}", r.conflicts.len(), a.files().len(), data.lock().unwrap().items.len());
        assert_eq!((a.files().len(), data.lock().unwrap().items.len(), a.copies().len()), (15, 15, 0));
        assert_eq!(a.sync(), nothing());
    }
}

/// A tag used twice; the server lists the item but leaves it out of the
/// answer instead of failing.
#[test]
fn r7_a_tag_used_twice_and_left_out() {
    let (data, a, _) = start(10);
    a.sync();
    let old = data.lock().unwrap().items.clone();
    a.write("e0.ics", &event("e0", "mine, yesterday"));
    a.sync(); a.sync();
    { let mut d = data.lock().unwrap(); d.items = old; d.count = 10; d.log.truncate(10); d.put("e0.ics", &event("e0", "somebody else's work")); }
    a.sync();
    data.lock().unwrap().omits = vec!["e0.ics".into()];
    a.write("e0.ics", &event("e0", "mine, today"));
    println!("{:?}", a.sync());
    assert!(has(&everywhere(&a, &data), &event("e0", "somebody else's work")), "overwritten on the server without a copy");
}
/// The same with a removal.
#[test]
fn r7_a_tag_used_twice_and_left_out_removing() {
    let (data, a, _) = start(10);
    a.sync();
    let old = data.lock().unwrap().items.clone();
    a.write("e0.ics", &event("e0", "mine, yesterday"));
    a.sync(); a.sync();
    { let mut d = data.lock().unwrap(); d.items = old; d.count = 10; d.log.truncate(10); d.put("e0.ics", &event("e0", "somebody else's work")); }
    a.sync();
    data.lock().unwrap().omits = vec!["e0.ics".into()];
    fs::remove_file(a.file("e0.ics")).unwrap();
    println!("{:?}", a.sync());
    assert!(has(&everywhere(&a, &data), &event("e0", "somebody else's work")), "removed on the server without a copy");
}

/// Ten items the server fails to give out are edited here. Does the
/// eleventh, a good one, ever get there?
#[test]
fn r7_ten_unreadable_edits_hold_up_the_others() {
    let (data, a, _) = start(80);
    a.sync(); a.sync();
    let mut names: Vec<String> = data.lock().unwrap().items.keys().cloned().collect();
    names.sort();
    data.lock().unwrap().poisons = names[..10].to_vec();
    for n in names[..10].iter().chain([&names[70]]) { let t = a.text(n); a.write(n, &t.replace("first", "mine")); }
    for _ in 0..6 { println!("{:?}", a.try_sync(false).map(|r| (r.sent, r.problems.len()))); }
    println!("status {:?}", a.status().last_error);
    assert!(data.lock().unwrap().items[&names[70]].1.contains("mine"), "a good item's edit never goes out");
}

/// The server has an item it cannot give out. The person removes it here,
/// or writes it anew: that waits for a week and then happens.
#[test]
fn r7_a_broken_item_goes_after_a_week() {
    let (data, a, _) = start(10);
    a.sync();
    a.sync();
    data.lock().unwrap().poisons = vec!["e0.ics".into(), "e1.ics".into()];
    fs::remove_file(a.file("e0.ics")).unwrap();
    a.write("e1.ics", &event("e1", "mended"));
    let as_before = |data: &Shared| data.lock().unwrap().items.contains_key("e0.ics") && !data.lock().unwrap().items["e1.ics"].1.contains("mended");
    let wait = |days: u64| days_pass(&a, days);
    for _ in 0..6 {
        assert_eq!(a.sync().problems.len(), 2);
        assert!(as_before(&data));
        wait(1);
    }
    wait(2);
    a.sync();
    assert!(!data.lock().unwrap().items.contains_key("e0.ics") && data.lock().unwrap().items["e1.ics"].1.contains("mended"));
    data.lock().unwrap().poisons.clear();
    a.sync();
    assert_eq!((a.files().len(), a.sync()), (9, nothing()));
}

/// Half an item under a new name, its UID cut to another item's, while that
/// one is gone.
#[test]
fn r7_half_an_item_with_a_cut_uid_under_a_new_name() {
    let (data, a, _) = start(8);
    a.sync(); a.sync();
    let whole = event("e12", "new");
    { let mut d = data.lock().unwrap(); d.delete("e1.ics"); d.put("x.ics", &whole[..whole.find("UID:e1").unwrap() + 6]); }
    println!("{:?} {:?}", a.sync(), a.files().keys());
    data.lock().unwrap().put("x.ics", &whole);
    println!("{:?} {:?}", a.sync(), a.files().keys());
    let mut titles: Vec<String> = a.files().into_values().collect(); titles.sort();
    let mut theirs: Vec<String> = data.lock().unwrap().items.values().map(|i| i.1.clone()).collect(); theirs.sort();
    assert_eq!(titles, theirs);
    assert!(has(&a.removed(), &event("e1", "first")));
    assert_eq!(a.sync(), nothing());
}

/// Half of somebody else's item in a known one's place, then all of it; and
/// the same with an edit waiting here.
#[test]
fn r7_half_of_anothers_and_then_the_whole() {
    for edit in [false, true] {
        let (data, a, _) = start(8);
        a.sync(); a.sync();
        let whole = event("zoe", "hers");
        data.lock().unwrap().put("e0.ics", &whole[..whole.len() - 20]);
        if edit { a.write("e0.ics", &event("e0", "mine")); }
        for _ in 0..2 { println!("{:?}", a.sync()); }
        assert!(a.file("e0.ics").exists());
        data.lock().unwrap().put("e0.ics", &whole);
        println!("{:?}", a.sync());
        let mut mine: Vec<String> = a.files().into_values().collect(); mine.sort();
        let mut theirs: Vec<String> = data.lock().unwrap().items.values().map(|i| i.1.clone()).collect(); theirs.sort();
        assert_eq!(mine, theirs);
        assert!(has(&everywhere(&a, &data), &if edit { event("e0", "mine") } else { event("e0", "first") }));
        assert_eq!(a.sync(), nothing());
    }
}

/// A half file here (being written), while the server drops the UID or puts
/// another item there.
#[test]
fn r7_a_half_file_here_and_another_item_there() {
    for uid in [None, Some("zoe")] {
        let (data, a, _) = start(8);
        a.sync(); a.sync();
        let edit = event("e0", "an hour of work");
        a.write("e0.ics", &edit[..edit.len() - 30]);
        data.lock().unwrap().put("e0.ics", &uid.map_or_else(|| no_uid(&event("e0", "x")), |u| event(u, "x")));
        println!("{:?} {:?}", a.sync(), a.files().keys());
        assert!(everywhere(&a, &data).iter().any(|t| *t == edit[..edit.len() - 30]), "the half file went");
        a.write("e0.ics", &edit);
        a.sync();
        assert!(has(&everywhere(&a, &data), &edit));
        assert_eq!(a.sync(), nothing());
    }
}

/// Killed at each step where a file moves, on a disk without the newer calls
/// and with them. Nothing is hidden or doubled afterwards, also when the
/// person saved the file again before the next sync.
#[test]
#[ignore = "takes minutes and needs strace"]
fn r7_kills_around_a_file_moved_out() {
    let mut bad = Vec::new();
    for exchange in [false, true] {
        for syscall in ["rename", "link", "unlink", "renameat2"] {
            if !exchange && syscall == "renameat2" || exchange && syscall == "link" { continue; }
            for (remove, save) in [(true, false), (true, true), (false, false), (false, true)] {
                for n in 1..12 {
                    let (data, a, address) = start(8);
                    a.sync(); a.sync();
                    if remove { data.lock().unwrap().delete("e0.ics"); } else { data.lock().unwrap().put("e0.ics", &event("e0", "theirs")); }
                    let killed = r3_killed(&a, &address, "sync", syscall, n, exchange);
                    // Saved over the first version itself, it is the person who replaced it.
                    let by_person = save && fs::read_to_string(a.file("e0.ics")).is_ok_and(|t| t == event("e0", "first"));
                    if save { fs::write(a.base.join("n"), event("e0", "saved after")).unwrap(); fs::rename(a.base.join("n"), a.file("e0.ics")).unwrap(); }
                    let at = format!("exchange {exchange} {syscall} {n} remove {remove} save {save}");
                    for _ in 0..3 { if let Err(e) = a.sync_with(Answer::None) { bad.push(format!("{at}: {e:?}")); } }
                    let all = everywhere(&a, &data);
                    if !by_person && !has(&all, &event("e0", "first")) { bad.push(format!("{at}: the first version is nowhere")); }
                    if save && !has(&all, &event("e0", "saved after")) { bad.push(format!("{at}: the edit is nowhere")); }
                    let hidden = fs::read_dir(a.folder()).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with(".hewn-sync-")).count();
                    if hidden > 0 { bad.push(format!("{at}: {hidden} hidden")); }
                    let mut mine: Vec<String> = a.files().into_values().collect(); mine.sort();
                    let mut theirs: Vec<String> = data.lock().unwrap().items.values().map(|i| i.1.clone()).collect(); theirs.sort();
                    if mine != theirs { bad.push(format!("{at}: the sides differ")); }
                    if a.sync() != nothing() { bad.push(format!("{at}: not quiet")); }
                    if !killed { println!("{at}: end"); break; }
                }
            }
        }
    }
    for b in &bad { println!("BAD {b}"); }
    assert!(bad.is_empty());
}

/// As `r6_a_tag_used_twice_and_not_readable`, for a removal: what no test of
/// the change tries.
#[test]
fn r7_a_tag_used_twice_and_not_readable_removing() {
    let (data, a, _) = start(10);
    a.sync();
    let old = data.lock().unwrap().items.clone();
    a.write("e0.ics", &event("e0", "mine, yesterday"));
    a.sync(); a.sync();
    { let mut d = data.lock().unwrap(); d.items = old; d.count = 10; d.log.truncate(10); d.put("e0.ics", &event("e0", "somebody else's work")); }
    a.sync();
    data.lock().unwrap().poison = Some("e0.ics".into());
    fs::remove_file(a.file("e0.ics")).unwrap();
    println!("{:?}", a.sync());
    assert!(has(&everywhere(&a, &data), &event("e0", "somebody else's work")), "removed on the server without a copy");
}

/// The server fails over ten items with an edit here: the run says so, and
/// the others have their turn at the next one.
#[test]
fn r7_ten_unreadable_edits_are_said() {
    let (data, a, _) = start(30);
    a.sync();
    a.sync();
    let names: Vec<String> = data.lock().unwrap().items.keys().cloned().collect();
    data.lock().unwrap().poisons = names[..10].to_vec();
    names.iter().for_each(|n| a.write(n, &a.text(n).replace("first", "mine")));
    assert!(a.sync_with(Answer::None).is_err());
    assert!(a.status().last_error.is_some());
    let _ = a.sync_with(Answer::None);
    let mine = |data: &Shared| data.lock().unwrap().items.values().filter(|i| i.1.contains("mine")).count();
    assert_eq!(mine(&data), 20);
    data.lock().unwrap().poisons.clear();
    a.sync();
    assert_eq!((mine(&data), a.sync()), (30, nothing()));
}

/// Several items in one, on the server: that shows nothing about whose the
/// name is.
#[test]
fn r7_two_items_in_one_on_the_server() {
    let (data, a) = contacts();
    for i in 0..5 {
        data.lock().unwrap().put(&format!("c{i}.vcf"), &card(Some(&format!("u{i}")), "x"));
    }
    a.sync();
    a.sync();
    data.lock().unwrap().put("c0.vcf", &(card(Some("one"), "one") + &card(Some("two"), "two")));
    let report = a.sync();
    assert_eq!((report.removed_here.len(), a.files().len()), (0, 5));
}

/// After ten failures the rest is not asked for: so nobody knows what the
/// server has there, and it is left alone.
#[test]
fn r7_what_was_not_asked_for_is_not_replaced() {
    let (data, a, _) = start(20);
    a.sync();
    a.sync();
    let names: Vec<String> = data.lock().unwrap().items.keys().cloned().collect();
    data.lock().unwrap().poisons = names[..10].to_vec();
    // The tag is the known one, the contents are not.
    let tag = data.lock().unwrap().items[&names[10]].0;
    data.lock().unwrap().items.insert(names[10].clone(), (tag, event("theirs", "somebody else's")));
    names[..11].iter().for_each(|n| a.write(n, &a.text(n).replace("first", "mine")));
    assert!(a.sync_with(Answer::None).is_err());
    assert!(everywhere(&a, &data).contains(&event("theirs", "somebody else's")));
    let _ = a.sync_with(Answer::None);
    assert!(everywhere(&a, &data).contains(&event("theirs", "somebody else's")) && data.lock().unwrap().items[&names[10]].1.contains("mine"));
}

/// More broken items than are asked for in one run: the week goes on for
/// those that did not have their turn.
#[test]
fn r7_many_broken_items_go_after_a_week() {
    let (data, a, _) = start(20);
    a.sync();
    a.sync();
    let names: Vec<String> = data.lock().unwrap().items.keys().cloned().collect();
    data.lock().unwrap().poisons = names[..14].to_vec();
    names[..14].iter().for_each(|n| a.write(n, &a.text(n).replace("first", "mended")));
    for _ in 0..11 {
        let _ = a.sync_with(Answer::None);
        days_pass(&a, 1);
    }
    let mended = data.lock().unwrap().items.values().filter(|i| i.1.contains("mended")).count();
    assert_eq!(mended, 14);
}

/// A server that writes a new item in its own way, UID and all, and says so
/// by giving no tag: that is no conflict.
#[test]
fn r7_an_item_written_anew_while_it_is_sent() {
    let (data, a, _) = start(3);
    a.sync();
    (data.lock().unwrap().changes_uids, data.lock().unwrap().rewrites) = (true, true);
    a.write("lunch.ics", &event("lunch", "x"));
    a.sync();
    a.sync();
    assert!(a.text("lunch.ics").contains("UID:own") && a.text("lunch.ics").contains("X-SERVER"));
    assert_eq!((a.copies().len(), a.files().len(), a.sync()), (0, 4, nothing()));
}

/// Ten that fail, and no other had to wait: each is a problem of its own.
#[test]
fn r7_ten_broken_items_and_no_other() {
    let (data, a, _) = start(20);
    a.sync();
    a.sync();
    let names: Vec<String> = data.lock().unwrap().items.keys().cloned().collect();
    data.lock().unwrap().poisons = names[..10].to_vec();
    names[..10].iter().for_each(|n| a.write(n, &a.text(n).replace("first", "mine")));
    assert_eq!(a.sync().problems.len(), 10);
}

/// A new contact reaches the server, but its answer is lost. Then the file
/// is moved over a contact without a UID.
#[test]
fn r7_sent_unnoticed_and_moved_over_another() {
    let (data, a) = contacts();
    for name in ["a", "b", "c", "d", "e", "f"] {
        data.lock().unwrap().put(&format!("{name}.vcf"), &card(None, name));
    }
    a.sync();
    a.sync();
    a.write("new.vcf", &card(Some("new"), "New"));
    data.lock().unwrap().lose_answer = Some("new.vcf".into());
    assert!(a.sync_with(Answer::None).is_err());
    fs::rename(a.file("new.vcf"), a.file("a.vcf")).unwrap();
    let report = a.sync();
    assert_eq!((report.removed_there.len(), report.sent.len(), report.conflicts.len()), (1, 0, 0));
    assert_eq!((a.files().len(), data.lock().unwrap().items.len()), (6, 6));
    assert_eq!((a.text("a.vcf"), a.sync()), (card(Some("new"), "New"), nothing()));
}

// Eighth review.

fn all_there(data: &Shared) -> usize { data.lock().unwrap().items.len() }
fn days_pass(a: &Computer, days: u64) {
    a.change_state(|state| state["looking"]["seconds"] = (state["looking"]["seconds"].as_u64().unwrap() + days * 86_400).into());
}

/// As if the last look at the server had been so many days ago.
fn off_for(a: &Computer, days: u64) {
    a.change_state(|state| state["looking"]["last"] = (state["looking"]["last"].as_u64().unwrap() - days * 86_400).into());
}

/// The server gives a known item another UID and changes nothing else, while
/// an edit waits here. (The other half of `r7_a_uid_dropped_with_an_edit_waiting`.)
#[test]
fn r8_a_uid_changed_with_an_edit_waiting() {
    let (data, a, _) = start(8);
    a.sync(); a.sync();
    data.lock().unwrap().put("e0.ics", &event("own0", "first"));
    a.write("e0.ics", &event("e0", "mine"));
    println!("{:?}\n{:?}", a.sync(), there(&data));
    println!("{:?}", a.sync());
    assert!(has(&everywhere(&a, &data), &event("e0", "mine")));
    assert_eq!((a.files().len(), all_there(&data)), (8, 8), "doubled");
}

/// Two items that differ in nothing but the UID exchange their names on the
/// server, while one is edited here.
#[test]
fn r8_twins_exchanged_with_an_edit_waiting() {
    for one_uid in [false, true] {
        let (data, a, _) = start(8);
        a.sync(); a.sync();
        data.lock().unwrap().one_uid = one_uid;
        data.lock().unwrap().put("e0.ics", &event("e1", "first"));
        data.lock().unwrap().put("e1.ics", &event("e0", "first"));
        a.write("e0.ics", &event("e0", "mine"));
        for _ in 0..3 { println!("{:?}", a.sync()); }
        println!("{:?}", there(&data));
        assert!(has(&everywhere(&a, &data), &event("e0", "mine")));
        assert!(data.lock().unwrap().items.values().any(|i| i.1.contains("mine")) || !a.copies().is_empty(), "the edit never goes out (one_uid {one_uid})");
        assert_eq!((a.files().len(), all_there(&data)), (8, 8), "doubled (one_uid {one_uid})");
    }
}

/// Fourteen items fail; ten of them for good, and the server refuses them
/// too. The other four are well again the next day.
#[test]
fn r8_those_that_failed_once_have_their_turn() {
    let (data, a, _) = start(30);
    a.sync(); a.sync();
    let names: Vec<String> = data.lock().unwrap().items.keys().cloned().collect();
    data.lock().unwrap().poisons = names[..14].to_vec();
    names[..14].iter().for_each(|n| a.write(n, &a.text(n).replace("first", "mine")));
    for _ in 0..3 { println!("{:?}", a.sync_with(Answer::None).map(|r| r.sent)); }
    // Well again but for ten.
    data.lock().unwrap().poisons = names[..10].to_vec();
    for _ in 0..6 { println!("{:?}", a.sync_with(Answer::None).map(|r| r.sent)); days_pass(&a, 1); }
    let mine = data.lock().unwrap().items.values().filter(|i| i.1.contains("mine")).count();
    println!("status {:?}", a.status().last_error);
    assert_eq!(mine, 4, "good items wait behind ten broken ones");
}

/// `give_back` and the question: a small address book.
#[test]
fn r8_moved_over_another_and_the_question() {
    for restore in [false, true] {
        let (data, a) = contacts();
        for name in ["a", "b"] { data.lock().unwrap().put(&format!("{name}.vcf"), &card(None, name)); }
        a.sync(); a.sync();
        for n in ["n1", "n2"] { a.write(&format!("{n}.vcf"), &card(Some(n), n)); }
        data.lock().unwrap().lose_in = Some(4);
        println!("{:?}", a.sync_with(Answer::None));
        println!("{:?}", there(&data));
        for (n, o) in [("n1", "a"), ("n2", "b")] { fs::rename(a.file(&format!("{n}.vcf")), a.file(&format!("{o}.vcf"))).unwrap(); }
        for _ in 0..4 {
            let r = a.sync_with(Answer::None);
            println!("{r:?}");
            if let Err(Error::ManyRemovals { side, .. }) = r { println!("   {:?}", a.sync_with(if restore { Answer::Restore { side } } else { Answer::Remove { side } })); }
        }
        println!("restore {restore}: {:?}\n{:?}", there(&data), a.files().keys());
        let mut t = there(&data).into_iter().map(|t| t.1).collect::<Vec<_>>(); t.sort(); let n = t.len(); t.dedup();
        assert_eq!(t.len(), n, "doubled");
        assert_eq!(a.files().len(), n);
        assert_eq!(a.sync(), nothing());
    }
}

/// One file copied over two others without a UID.
#[test]
fn r8_copied_over_two_after_a_lost_answer() {
    let (data, a) = contacts();
    for name in ["a", "b", "c", "d", "e", "f", "g", "h", "i"] { data.lock().unwrap().put(&format!("{name}.vcf"), &card(None, name)); }
    a.sync(); a.sync();
    a.write("new.vcf", &card(Some("new"), "New"));
    data.lock().unwrap().lose_answer = Some("new.vcf".into());
    assert!(a.sync_with(Answer::None).is_err());
    fs::copy(a.file("new.vcf"), a.file("a.vcf")).unwrap();
    fs::rename(a.file("new.vcf"), a.file("b.vcf")).unwrap();
    for _ in 0..4 { println!("{:?}", a.sync()); }
    println!("{:?} {:?}", there(&data), a.files().keys());
    assert_eq!(a.files().len(), all_there(&data));
    assert_eq!(a.sync(), nothing());
}

/// Changes at random with the habits this change is about: items left out or
/// not given out, UIDs dropped, changed and added, files moved over others,
/// lost answers, killed runs. Each version has a title of its own and each
/// item an ID the library does not know (`X-ID`). Looked at after each step:
/// no version is gone that nobody replaced. After each rest (all faults off,
/// some syncs): both sides have the same versions, none twice; an item has
/// one version unless a conflict was made of it.
///
/// `R8_MODE`: `uids` (UIDs dropped, changed), `faults` (none of that; an
/// item doubled is a finding), else both by turns.
#[test]
fn r8_at_random() {
    use std::collections::BTreeSet;
    let number = |what: &str, or: u64| std::env::var(what).map_or(or, |s| s.parse().unwrap());
    let kills = std::env::var_os("R8_KILLS").is_some();
    let (begun, limit) = (std::time::Instant::now(), number("R8_SECONDS", 60));
    let (first, mut seeds, mut syncs) = (number("R8_FIRST", 1), 0, 0);
    let mut bad: BTreeMap<String, Vec<(usize, String)>> = BTreeMap::new();
    let field = |t: &str, f: &str| t.lines().find_map(|l| l.strip_prefix(f)).map(str::to_owned);
    for seed in first..first + number("R8_SEEDS", 20) {
        if begun.elapsed().as_secs() > limit { break; }
        seeds += 1;
        let mode = std::env::var("R8_MODE").unwrap_or_else(|_| if seed % 2 == 0 { "uids".into() } else { "faults".into() });
        let uids = mode == "uids";
        let mut x: u64 = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = move |n: usize| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; (x % n as u64) as usize };
        let make = |uid: Option<&str>, id: &str, title: &str| format!("BEGIN:VCARD\r\nVERSION:3.0\r\n{}FN:{title}\r\nX-ID:{id}\r\nEND:VCARD\r\n", uid.map_or(String::new(), |u| format!("UID:{u}\r\n")));
        let data = Shared::default();
        let address = serve(&data);
        let mut a = Computer::new(&address);
        a.collection.collection_type = CollectionType::AddressBook;
        let some_without = seed % 3 == 0;
        // UIDs only go; none is changed into another.
        let drop_only = std::env::var_os("R8_DROP_ONLY").is_some();
        // The server is put back from a backup and uses its tags again.
        let reuse = std::env::var_os("R8_REUSE").is_some();
        let mut live: BTreeSet<String> = BTreeSet::new();
        // Items of which a conflict was made or that lost their UID on the way here.
        let mut excused: BTreeSet<String> = BTreeSet::new();
        let mut log: Vec<String> = Vec::new();
        for i in 0..8 { let t = make((!some_without || i % 2 == 0).then_some(&format!("e{i}")), &format!("i{i}"), &format!("first {i}")); live.insert(format!("first {i}")); data.lock().unwrap().put(&format!("e{i}.vcf"), &t); }
        { let mut d = data.lock().unwrap(); d.no_tokens = next(4) == 0; d.one_uid = next(2) == 0; if uids { match next(4) { 0 => d.drops_uids = true, 1 => d.changes_uids = !drop_only, _ => {} } } log.push(format!("no_tokens {} one_uid {} drops {} changes {}", d.no_tokens, d.one_uid, d.drops_uids, d.changes_uids)); }
        // The ninth review: so many items whose contents fail between two rests.
        let broken: Vec<String> = (0..number("R9_BROKEN", 0)).map(|i| format!("b{i}.vcf")).collect();
        for (i, n) in broken.iter().enumerate() { let title = format!("b {i}"); data.lock().unwrap().put(n, &make(Some(&format!("b{i}")), &format!("ib{i}"), &title)); live.insert(title); }
        if !broken.is_empty() { let mut d = data.lock().unwrap(); d.poison_contents = true; d.poisons = broken.clone(); }
        let _ = a.try_sync(true); let _ = a.try_sync(true);
        let mut backup = { let d = data.lock().unwrap(); (d.items.clone(), d.count, d.log.len()) };
        let titles = |t: Vec<String>| -> Vec<String> { let mut v: Vec<String> = t.iter().filter_map(|t| field(t, "FN:")).collect(); v.sort(); v };
        let mut count = 0;
        let mut failed: Option<(String, String)> = None;
        'steps: for step in 0..70 {
            count += 1;
            let title = format!("t{count}");
            let files: Vec<String> = a.files().into_keys().collect();
            let names: Vec<String> = data.lock().unwrap().items.keys().cloned().collect();
            // Items without a UID that change their names on both sides at
            // once cannot be told apart.
            let what = match next(24) { 9 | 15 if some_without && !uids => 20, 16 if !uids => 11, 9 | 15 if uids => 20, w => w };
            if files.len() >= 3 && names.len() >= 3 {
                let (f, g) = (files[next(files.len())].clone(), files[next(files.len())].clone());
                let (m, k) = (names[next(names.len())].clone(), names[next(names.len())].clone());
                log.push(format!("{step}: {what} {f} {g} | {m} {k} {title}"));
                let anew = |old: &str, uid: Option<Option<String>>, title: &str| make(uid.unwrap_or_else(|| field(old, "UID:")).as_deref(), &field(old, "X-ID:").unwrap(), title);
                let before_here = titles(a.files().into_values().collect());
                let before_there = titles(data.lock().unwrap().items.values().map(|i| i.1.clone()).collect());
                match what {
                    0 | 1 => { let uid = (!some_without || next(2) == 0).then(|| format!("u{count}")); let n = if next(4) == 0 { f.clone() } else { format!("n{}.vcf", next(9)) };
                        a.write(&n, &make(uid.as_deref(), &format!("i-{count}"), &title)); live.insert(title.clone()); }
                    2..=4 => { let t = anew(&a.text(&f), None, &title); a.write(&f, &t); live.insert(title.clone()); }
                    // A program adds a UID.
                    5 => { let old = a.text(&f); if field(&old, "UID:").is_none() { a.write(&f, &anew(&old, Some(Some(format!("p{count}"))), &title)); live.insert(title.clone()); } }
                    6 => { let n = format!("m{}.vcf", next(9)); fs::rename(a.file(&f), a.file(&n)).unwrap(); }
                    7 | 8 if f != g => fs::rename(a.file(&f), a.file(&g)).unwrap(),
                    9 if f != g => swap_files(&a, &f, &g),
                    10 => fs::remove_file(a.file(&f)).unwrap(),
                    11 | 12 => { let mut d = data.lock().unwrap(); let t = anew(&d.items[&m].1, None, &title); d.put(&m, &t); live.insert(title.clone()); }
                    13 => { let mut d = data.lock().unwrap(); let uid = (!some_without || next(2) == 0).then(|| format!("s{count}")); d.put(&format!("n{}.vcf", next(9)), &make(uid.as_deref(), &format!("i-{count}"), &title)); live.insert(title.clone()); }
                    14 => data.lock().unwrap().delete(&m),
                    // Other contents under the tag that is known here; often it cannot be given out either.
                    15 | 21 if reuse => { let mut d = data.lock().unwrap(); let tag = d.items[&m].0; let t = anew(&d.items[&m].1, None, &title); d.items.insert(m.clone(), (tag, t)); live.insert(title.clone());
                        match next(3) { 0 => d.omits = vec![m.clone()], 1 => d.poisons = vec![m.clone()], _ => {} }
                        let now = titles(d.items.values().map(|i| i.1.clone()).collect()); for t in before_there.iter().filter(|t| !now.contains(t)) { live.remove(t); } }
                    15 => { let mut d = data.lock().unwrap(); let t = d.items[&m].1.clone(); d.delete(&m); d.put(&format!("r{count}.vcf"), &t); }
                    16 if uids => { // the UID alone goes or changes, or with an edit
                        let mut d = data.lock().unwrap(); let old = d.items[&m].1.clone(); let uid = (next(2) == 0 && !drop_only).then(|| format!("c{count}"));
                        let same = next(3) > 0; let t = anew(&old, Some(uid), &(if same { field(&old, "FN:").unwrap() } else { title.clone() })); if !same { live.insert(title.clone()); } d.put(&m, &t); }
                    17 => { let mut d = data.lock().unwrap(); let n = next(6); log.push(format!("   habit {n}"));
                        match n { 0 => d.omits = vec![m.clone(), k.clone()], 1 => d.poisons = [vec![m.clone(), k.clone()], broken.clone()].concat(), 2 => { d.omits.clear(); d.poisons = broken.clone(); } 3 => d.own_names ^= true, 4 => d.lose_in = Some(next(12) as u32), _ => d.dislikes = (next(2) == 0).then(|| (f.clone(), [403, 409, 500][next(3)])) } }
                    19 if reuse && next(2) == 0 => { let d = data.lock().unwrap(); backup = (d.items.clone(), d.count, d.log.len()); log.push("   backup".into()); }
                    19 | 20 if reuse => {
                        // What only the server had goes with it: nobody else can keep that.
                        let mut d = data.lock().unwrap(); (d.items, d.count) = (backup.0.clone(), backup.1); d.log.truncate(backup.2); log.push("   restored".into());
                        let now = titles(d.items.values().map(|i| i.1.clone()).collect()); drop(d);
                        let kept = titles(everywhere(&a, &data));
                        for t in before_there.iter().filter(|t| !now.contains(t) && !kept.contains(t)) { live.remove(t); }
                    }
                    18 => if let Some(c) = conflicts(&a.state()).unwrap().first() { let how = [Settle::Mine, Settle::Theirs][next(2)]; let t = fs::read_to_string(&c.copy).unwrap(); excused.insert(field(&t, "X-ID:").unwrap());
                        let r = settle(&a.folder(), &a.state(), c, how); log.push(format!("   settle {} {how:?} {r:?}", c.file)); if how == Settle::Theirs { live.remove(&field(&t, "FN:").unwrap()); } }
                    _ => {
                        if next(3) == 0 { let n = next(8) as u32; log.push(format!("   loses {n}")); data.lock().unwrap().lose_in = Some(n); }
                        if next(6) == 0 { let n = next(9) as u32; log.push(format!("   goes away after {n}")); data.lock().unwrap().requests_left = Some(n); }
                        if kills && next(3) == 0 {
                            let (call, n, exchange) = (["rename", "renameat2", "unlink", "mkdir", "connect", "pwrite64"][next(6)], 1 + next(14), next(3) > 0);
                            let died = r5_killed(&a, &address, call, n, exchange); log.push(format!("   killed at {call} {n} exchange {exchange}: {died}"));
                        } else { let r = a.try_sync(true); log.push(format!("   {r:?}")); }
                        syncs += 1;
                        let mut d = data.lock().unwrap(); d.requests_left = None; d.lose_in = None; d.fails = None;
                    }
                }
                if what < 18 {
                    // What the person took away on one side nobody has to keep.
                    let now_here = titles(a.files().into_values().collect());
                    let now_there = titles(data.lock().unwrap().items.values().map(|i| i.1.clone()).collect());
                    for t in before_here.iter().filter(|t| !now_here.contains(t)).chain(before_there.iter().filter(|t| !now_there.contains(t))) { live.remove(t); }
                }
            }
            if std::env::var_os("R8_TRACE").is_some() { log.push(picture(&a, &data)); }
            let mut all = everywhere(&a, &data);
            all.extend(fs::read_dir(a.folder()).unwrap().map(|e| e.unwrap()).filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).map(|e| fs::read_to_string(e.path()).unwrap()));
            let all = titles(all);
            let lost: Vec<&String> = live.iter().filter(|t| !all.contains(t)).collect();
            if !lost.is_empty() { failed = Some(("LOST".into(), format!("step {step}: {lost:?}"))); break 'steps; }
            if step % 14 == 13 || step == 69 {
                { let mut d = data.lock().unwrap(); d.omits.clear(); d.poisons.clear(); d.own_names = false; d.dislikes = None; d.lose_in = None; }
                let mut last = nothing();
                for i in 0..4 { match a.try_sync(true) { Ok(r) => { log.push(format!("   rest {i}: {r:?}")); last = r; } Err(e) => { failed = Some(("ERROR".into(), format!("{e:?}"))); break 'steps; } } }
                if std::env::var_os("R8_TRACE").is_some() { log.push(picture(&a, &data)); }
                let (here, there): (Vec<String>, Vec<String>) = (a.files().into_values().collect(), data.lock().unwrap().items.values().map(|i| i.1.clone()).collect());
                for t in a.copies() { excused.insert(field(&t, "X-ID:").unwrap()); }
                let (h, t) = (titles(here.clone()), titles(there.clone()));
                if last != nothing() { failed = Some((if last.problems.is_empty() { "NOT QUIET" } else { "PROBLEMS" }.into(), format!("{last:?}"))); break 'steps; }
                data.lock().unwrap().poisons = broken.clone();
                // Broken again, with new tags.
                if step % 28 == 13 { let mut d = data.lock().unwrap(); for n in &broken { if let Some(t) = d.items.get(n).map(|i| i.1.clone()) { d.put(n, &t); } } }
                // Put back, the sides may differ until the next change (README).
                if reuse { continue; }
                if h != t { failed = Some(("SIDES DIFFER".into(), format!("here only {:?}, there only {:?}", h.iter().filter(|x| !t.contains(x)).collect::<Vec<_>>(), t.iter().filter(|x| !h.contains(x)).collect::<Vec<_>>()))); break 'steps; }
                let twice = |v: &[String]| -> Vec<String> { v.iter().enumerate().filter(|(i, t)| v[..*i].contains(t)).map(|(_, t)| t.clone()).collect() };
                if !twice(&t).is_empty() { failed = Some(("SAME VERSION TWICE".into(), format!("{:?}", twice(&t)))); break 'steps; }
                let ids: Vec<String> = there.iter().filter_map(|t| field(t, "X-ID:")).collect();
                let doubled: Vec<String> = twice(&ids).into_iter().filter(|i| !excused.contains(i)).collect();
                if !doubled.is_empty() { let without = there.iter().any(|t| field(t, "UID:").is_none()); failed = Some((format!("ITEM DOUBLED{}", if without { ", some without UID" } else { "" }), format!("{doubled:?}"))); break 'steps; }
            }
        }
        if let Some((what, more)) = failed {
            let habits = &log[0];
            bad.entry(format!("{mode}{}: {what}", if some_without { " some-without" } else { "" })).or_default().push((log.len(), format!("seed {seed} {more}\n   {habits}\n{}", log[1..].join("\n"))));
        }
    }
    println!("{seeds} seeds, {syncs} syncs");
    for (what, all) in &mut bad { all.sort(); println!("BAD {what}: {} seeds, e.g. {}", all.len(), all.iter().take(99).map(|b| b.1.lines().next().unwrap().to_owned()).collect::<Vec<_>>().join("; ")); }
    for (what, all) in &bad { println!("---- {what}\n{}", all[0].1); }
    assert!(bad.is_empty());
}

/// Ten items with names in a row cannot be given out. Do those behind them
/// ever arrive?
#[test]
fn r8_ten_broken_in_a_row_and_what_is_behind_them() {
    let mut bad = Vec::new();
    for (known, contents) in [(false, false), (true, false), (false, true), (true, true)] {
        let (data, a, _) = start(80);
        data.lock().unwrap().poison_contents = contents;
        let mut names: Vec<String> = data.lock().unwrap().items.keys().cloned().collect();
        names.sort();
        if known { a.sync(); a.sync(); for n in &names { let t = data.lock().unwrap().items[n].1.replace("first", "second"); data.lock().unwrap().put(n, &t); } }
        data.lock().unwrap().poisons = names[20..30].to_vec();
        for _ in 0..12 { println!("known {known}, only contents fail {contents}: {:?}", a.try_sync(true).map(|r| (r.received.len(), r.problems.len()))); }
        let here = a.files().values().filter(|t| t.contains(if known { "second" } else { "first" })).count();
        println!("{here} of 70, {:?}", a.status().last_error);
        if here != 70 { bad.push((known, contents, here)); }
    }
    assert!(bad.is_empty(), "good items never arrive: {bad:?}");
}

/// Of two items that differ in nothing but the UID, the server removes one
/// and gives its name to the other, which has an edit here.
#[test]
fn r8_a_twin_takes_the_name_of_the_other() {
    let mut bad = Vec::new();
    for one_uid in [false, true] {
        let (data, a, _) = start(8);
        a.sync(); a.sync();
        { let mut d = data.lock().unwrap(); d.one_uid = one_uid; d.delete("e1.ics"); d.put("e0.ics", &event("e1", "first")); }
        a.write("e1.ics", &event("e1", "mine"));
        for _ in 0..3 { println!("{:?}", a.sync()); }
        println!("{:?}", there(&data));
        if (a.files().len(), all_there(&data), data.lock().unwrap().items["e0.ics"].1.contains("mine")) != (7, 7, true) { bad.push(format!("one_uid {one_uid}: {} here, {} there, last problems {:?}, error {:?}", a.files().len(), all_there(&data), a.status().problems, a.status().last_error)); }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// Thirty of forty items fail. A sync that did not ask for all of them is no
/// success, and the ten good ones come after a while.
#[test]
fn r8_giving_up_is_no_success() {
    let (data, a, _) = start(40);
    let broken: Vec<String> = data.lock().unwrap().items.keys().take(30).cloned().collect();
    data.lock().unwrap().poisons = broken;
    let begun = std::time::Instant::now();
    while a.files().len() < 10 {
        let result = a.sync_with(Answer::None);
        assert!(result.is_err() || a.files().len() == 10, "{result:?}");
        assert_eq!(result.is_err(), a.status().last_error.is_some());
        assert!(begun.elapsed().as_secs() < 60, "the good ones never come");
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    // Now ten in a row are certain.
    assert!(a.sync_with(Answer::None).is_err() && a.status().last_error.is_some());
    data.lock().unwrap().poisons.clear();
    a.sync();
    a.sync();
    assert_eq!((a.files().len(), a.sync()), (40, nothing()));
}

/// While a sync is at work, a contact without a UID gets the name of a new
/// file that this sync is about to send. It is a renamed one, not a new one:
/// there is one of it, also when the next question is answered with "put them
/// back".
#[test]
fn r9_renamed_over_a_new_one_in_the_middle() {
    let (data, a) = contacts();
    for name in ["a", "b", "c", "d"] {
        data.lock().unwrap().put(&format!("{name}.vcf"), &card(None, name));
    }
    a.sync();
    a.sync();
    a.write("n.vcf", &card(None, "new"));
    let (from, to) = (a.file("d.vcf"), a.file("n.vcf"));
    data.lock().unwrap().at_request = Some((0, Box::new(move || fs::rename(&from, &to).unwrap())));
    let report = a.sync();
    assert_eq!((report.sent, report.problems), (vec![], vec![Problem { file: "n.vcf".into(), reason: ProblemReason::ChangedMeanwhile }]));
    ["a.vcf", "b.vcf", "c.vcf"].iter().for_each(|name| fs::remove_file(a.file(name)).unwrap());
    let Err(Error::ManyRemovals { side, .. }) = a.sync_with(Answer::None) else { panic!("no question") };
    a.sync_with(Answer::Restore { side }).unwrap();
    a.sync();
    assert_eq!(a.sync(), nothing());
    assert_eq!((a.files().len(), there(&data).len()), (4, 4));
}

fn mine_there(data: &Shared) -> usize { data.lock().unwrap().items.values().filter(|i| i.1.contains("mine")).count() }

fn with_uid(data: &Shared, uid: &str) -> usize { data.lock().unwrap().items.values().filter(|i| uid_of(&i.1) == uid).count() }

/// Ten items the server never gives out, known to be so. Then it gives a good
/// item another name, while an edit waits here. (Without the ten: `broken` 0.)
#[test]
fn r9_renamed_there_behind_ten_broken_ones() {
    let mut bad = Vec::new();
    for broken in [0, 9, 10] {
        for one_uid in [false, true] {
            let (data, a, _) = start(30);
            { let mut d = data.lock().unwrap(); d.one_uid = one_uid; d.poison_contents = true; }
            a.sync(); a.sync();
            for i in 0..broken { let n = format!("b{i}.ics"); data.lock().unwrap().put(&n, &event(&format!("b{i}"), "first")); data.lock().unwrap().poisons.push(n); }
            for _ in 0..3 { let _ = a.sync_with(Answer::None); }
            assert_eq!(a.files().len(), 30);
            { let mut d = data.lock().unwrap(); let t = d.items["e5.ics"].1.clone(); d.delete("e5.ics"); d.put("z5.ics", &t); }
            a.write("e5.ics", &event("e5", "mine"));
            let mut last = String::new();
            for _ in 0..4 { let r = a.sync_with(Answer::None); println!("broken {broken} one_uid {one_uid}: {r:?}"); last = format!("{:?}", r.map(|r| r.problems.len())); }
            let twice = with_uid(&data, "e5");
            println!("   here {}, there with this UID {twice}, mine there {}, error {:?}", a.files().len(), mine_there(&data), a.status().last_error);
            if (a.files().len(), twice, mine_there(&data)) != (30, 1, 1) { bad.push(format!("broken {broken} one_uid {one_uid}: {} files here, {twice} there with this UID, {} with the edit; last sync {last}, last_error {:?}", a.files().len(), mine_there(&data), a.status().last_error.map(|e| e.code))); }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// The same with a sent and unnoticed contact moved over one without a UID.
#[test]
fn r9_sent_unnoticed_moved_over_behind_ten_broken_ones() {
    let mut bad = Vec::new();
    for broken in [0, 9, 10] {
        let (data, a) = contacts();
        for i in 0..20 { data.lock().unwrap().put(&format!("e{i}.vcf"), &card(None, &format!("e{i}"))); }
        data.lock().unwrap().poison_contents = true;
        a.sync(); a.sync();
        for i in 0..broken { let n = format!("b{i}.vcf"); data.lock().unwrap().put(&n, &card(None, &format!("b{i}"))); data.lock().unwrap().poisons.push(n); }
        for _ in 0..3 { let _ = a.sync_with(Answer::None); }
        a.write("new.vcf", &card(Some("new"), "New"));
        data.lock().unwrap().lose_answer = Some("new.vcf".into());
        assert!(a.sync_with(Answer::None).is_err());
        fs::rename(a.file("new.vcf"), a.file("e1.vcf")).unwrap();
        for _ in 0..4 { println!("broken {broken}: {:?}", a.sync_with(Answer::None)); }
        let n = data.lock().unwrap().items.values().filter(|i| i.1.contains("New")).count();
        if n != 1 { bad.push((broken, n, a.status().last_error)); }
    }
    assert!(bad.is_empty(), "{bad:?}");
}

/// Two items exchange their names on the server, behind ten known ones that
/// changed and cannot be given out; one is edited here.
#[test]
fn r9_exchanged_behind_ten_broken_ones() {
    let mut bad = Vec::new();
    for broken in [0, 10] {
        for to in ["f2.ics", "z.ics"] {
            let (data, a, _) = start(20);
            data.lock().unwrap().poison_contents = true;
            for i in 1..3 { data.lock().unwrap().put(&format!("f{i}.ics"), &event(&format!("f{i}"), &format!("first {i}"))); }
            a.sync(); a.sync();
            { let mut d = data.lock().unwrap(); let names: Vec<String> = d.items.keys().take(broken).cloned().collect(); for n in names { let t = d.items[&n].1.replace("first", "second"); d.put(&n, &t); d.poisons.push(n); } }
            for _ in 0..2 { let _ = a.sync_with(Answer::None); }
            { let mut d = data.lock().unwrap(); let (one, two) = (d.items["f1.ics"].1.clone(), event("other", "somebody else")); if to == "f2.ics" { let two = d.items["f2.ics"].1.clone(); d.put("f1.ics", &two); } else { d.put("f1.ics", &two); } d.put(to, &one); }
            a.write("f1.ics", &event("f1", "mine"));
            for _ in 0..3 { println!("broken {broken} {to}: {:?}", a.sync_with(Answer::None)); }
            let (n, conflicts) = (with_uid(&data, "f1"), a.copies().len());
            println!("   {:?}", there(&data));
            assert!(has(&everywhere(&a, &data), &event("f1", "mine")));
            if (n, conflicts, mine_there(&data)) != (1, 0, 1) { bad.push(format!("broken {broken} to {to}: there with its UID {n}, conflicts {conflicts}, edit there {}", mine_there(&data))); }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// The server has a new item, the same but for its UID, under the name of a
/// known one, which has another name now; an edit waits here.
#[test]
fn r9_a_new_twin_under_the_old_name() {
    let mut bad = Vec::new();
    for edited in [false, true] {
        let (data, a, _) = start(8);
        a.sync(); a.sync();
        { let mut d = data.lock().unwrap(); d.put("e0.ics", &event("brand-new", "first")); d.put("z.ics", &event("e0", "first")); }
        if edited { a.write("e0.ics", &event("e0", "mine")); }
        for _ in 0..3 { println!("{:?}", a.sync()); }
        println!("{:?}", there(&data));
        assert_eq!((a.files().len(), all_there(&data)), (9, 9));
        if edited && (a.copies().len(), mine_there(&data)) != (0, 1) { bad.push(format!("a conflict that is none: {} copies, {} there", a.copies().len(), mine_there(&data))); }
    }
    assert!(bad.is_empty(), "{bad:?}");
}

/// A server that is full and has eleven items it cannot give out: what does
/// the person hear?
#[test]
fn r9_full_and_eleven_broken_ones() {
    let (data, a, _) = start(20);
    for i in 0..11 { let n = format!("b{i}.ics"); data.lock().unwrap().put(&n, &event(&format!("b{i}"), "first")); data.lock().unwrap().poisons.push(n); }
    for _ in 0..3 { println!("{:?}", a.sync_with(Answer::None).map(|r| r.problems.len())); }
    data.lock().unwrap().full = true;
    a.write("new.ics", &event("new", "x"));
    for _ in 0..2 { println!("{:?} {:?}", a.sync_with(Answer::None), a.status().last_error); }
    assert_eq!(a.status().last_error.map(|e| e.code).as_deref(), Some("server-full"));
}

/// Eleven broken items for good: everything else goes on for weeks.
#[test]
fn r9_eleven_broken_ones_and_ordinary_life() {
    let (data, a, _) = start(30);
    for i in 0..11 { let n = format!("b{i}.ics"); data.lock().unwrap().put(&n, &event(&format!("b{i}"), "first")); data.lock().unwrap().poisons.push(n); }
    for _ in 0..2 { let _ = a.sync_with(Answer::None); }
    for round in 0..12 {
        a.write(&format!("e{}.ics", round % 5), &event(&format!("e{}", round % 5), &format!("mine {round}")));
        a.write(&format!("n{round}.ics"), &event(&format!("n{round}"), "made here"));
        { let mut d = data.lock().unwrap(); d.put(&format!("e{}.ics", 5 + round % 5), &event(&format!("e{}", 5 + round % 5), &format!("theirs {round}"))); d.put(&format!("s{round}.ics"), &event(&format!("s{round}"), "made there")); if round < 5 { d.delete(&format!("e{}.ics", 10 + round)); } }
        if round == 6 { fs::remove_file(a.file("e29.ics")).unwrap(); }
        let r = a.sync_with(Answer::None);
        if round == 0 { println!("{r:?}"); }
        let (here, there): (Vec<String>, Vec<String>) = (a.files().into_values().collect(), data.lock().unwrap().items.iter().filter(|(n, _)| !n.starts_with('b')).map(|i| i.1.1.clone()).collect());
        let sorted = |mut v: Vec<String>| { v.sort(); v };
        assert_eq!(sorted(here), sorted(there), "round {round}: {r:?}");
        assert!(r.is_err());
    }
    data.lock().unwrap().poisons.clear();
    a.sync();
    assert_eq!((a.files().len(), a.status().last_error), (all_there(&data), None));
    assert_eq!(a.sync(), nothing());
}

/// More than ten items here that the server answers with an error when asked
/// for their tags, and one that is really gone.
#[test]
fn r9_gone_behind_ten_that_fail() {
    for broken in [10, 11, 25] {
        let (data, a, _) = start(40);
        data.lock().unwrap().no_tokens = true;
        a.sync(); a.sync();
        let names: Vec<String> = data.lock().unwrap().items.keys().cloned().collect();
        // Not listed any more, and an error when asked for.
        let hidden: Vec<(String, (u64, String))> = names[..broken].iter().map(|n| (n.clone(), data.lock().unwrap().items.remove(n).unwrap())).collect();
        data.lock().unwrap().poisons = names[..broken].to_vec();
        data.lock().unwrap().items.remove(&names[39]);
        let before = a.files();
        let begun = std::time::Instant::now();
        loop {
            let r = a.sync_with(Answer::None);
            let gone = !a.files().contains_key(&names[39]);
            println!("broken {broken}: {:?} gone {gone} {:?}", r.as_ref().map(|r| (r.removed_here.clone(), r.problems.len())), a.status().last_error);
            if !gone { assert!(r.is_err(), "success, and the removal was not seen"); }
            for n in &names[..broken] { assert_eq!(a.files().get(n), before.get(n)); }
            if gone { break; }
            assert!(begun.elapsed().as_secs() < 40, "the removal is never seen");
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        data.lock().unwrap().poisons.clear();
        data.lock().unwrap().items.extend(hidden);
        let _ = a.sync_with(Answer::None);
        assert_eq!((a.sync(), a.files().len()), (nothing(), 39));
    }
}

/// The new conflict of a changed UID, killed or failing part way, then again.
#[test]
fn r9_changed_uids_of_all_with_edits_and_lost_answers() {
    for lose in 0..12 {
        for gone in [false, true] {
            let (data, a, _) = start(8);
            a.sync(); a.sync();
            for i in 0..8 { data.lock().unwrap().put(&format!("e{i}.ics"), &event(&format!("own{i}"), "first")); }
            for i in 0..4 { a.write(&format!("e{i}.ics"), &event(&format!("e{i}"), &format!("mine {i}"))); }
            if gone { data.lock().unwrap().requests_left = Some(lose); } else { data.lock().unwrap().lose_in = Some(lose); }
            let _ = a.sync_with(Answer::None);
            { let mut d = data.lock().unwrap(); d.requests_left = None; d.lose_in = None; }
            a.sync(); a.sync();
            assert_eq!((a.sync(), a.files().len(), all_there(&data)), (nothing(), 8, 8), "lose {lose}");
            let all = everywhere(&a, &data);
            for i in 0..4 { assert!(has(&all, &event(&format!("e{i}"), &format!("mine {i}")))); }
            assert_eq!(a.copies().len(), 4, "lose {lose}");
        }
    }
}

/// Two known items with one UID (the server allows it), and the server gives
/// one of them that UID anew, or another.
#[test]
fn r9_two_known_with_one_uid() {
    for case in 0..4 {
        let (data, a, _) = start(6);
        for n in ["x1.ics", "x2.ics"] { data.lock().unwrap().put(n, &event("x", &format!("{n} first"))); }
        a.sync(); a.sync();
        assert_eq!(a.files().len(), 8);
        { let mut d = data.lock().unwrap(); match case {
            0 => d.put("x1.ics", &event("y", "x1.ics first")),
            1 => d.put("e0.ics", &event("x", "first")),
            2 => { d.put("x1.ics", &event("x", "x2.ics first")); d.put("x2.ics", &event("x", "x1.ics first")); }
            _ => { d.delete("x1.ics"); d.put("x2.ics", &event("x", "x1.ics first")); }
        } }
        a.write("x1.ics", &event("x", "mine"));
        for _ in 0..3 { println!("case {case}: {:?}", a.sync_with(Answer::None)); }
        println!("   {:?}", there(&data));
        assert!(has(&everywhere(&a, &data), &event("x", "mine")));
        assert_eq!(a.files().len(), all_there(&data));
        assert_eq!(a.sync(), nothing());
    }
}

/// Twins without a UID, twins of which one gets the other's UID in place.
#[test]
fn r9_twins_and_missing_uids() {
    for case in 0..5 {
        let (data, a) = contacts();
        for i in 0..8 { data.lock().unwrap().put(&format!("e{i}.vcf"), &card((i < 6).then_some(&format!("e{i}")), "same")); }
        a.sync(); a.sync();
        { let mut d = data.lock().unwrap(); match case {
            0 => d.put("e6.vcf", &card(Some("e1"), "same")),
            1 => d.put("e1.vcf", &card(None, "same")),
            2 => { d.put("e6.vcf", &card(Some("e1"), "same")); d.put("e1.vcf", &card(None, "same")); }
            3 => { d.delete("e2.vcf"); d.put("e1.vcf", &card(Some("e2"), "same")); }
            _ => { d.put("e0.vcf", &card(Some("e1"), "same")); d.put("e1.vcf", &card(Some("e2"), "same")); d.put("e2.vcf", &card(Some("e0"), "same")); }
        } }
        let n = if case == 0 { "e6.vcf" } else { "e1.vcf" };
        a.write(n, &a.text(n).replace("same", "mine"));
        for _ in 0..3 { println!("case {case}: {:?}", a.sync_with(Answer::None)); }
        println!("   {:?}", there(&data));
        assert!(everywhere(&a, &data).iter().any(|t| t.contains("mine")));
        assert_eq!((a.files().len(), all_there(&data)), (8, 8), "case {case}");
        assert_eq!(a.sync(), nothing());
    }
}

/// A server that gives new items names of its own, and has ten items whose
/// contents it cannot give out. An appointment is made here.
#[test]
fn r9_own_names_and_ten_broken_ones() {
    let mut bad = Vec::new();
    for broken in [0, 9, 10] {
        for one_uid in [false, true] {
            let (data, a, _) = start(20);
            { let mut d = data.lock().unwrap(); (d.own_names, d.poison_contents, d.one_uid) = (true, true, one_uid); }
            a.sync(); a.sync();
            for i in 0..broken { let n = format!("b{i}.ics"); data.lock().unwrap().put(&n, &event(&format!("b{i}"), "first")); data.lock().unwrap().poisons.push(n); }
            for _ in 0..3 { let _ = a.sync_with(Answer::None); }
            a.write("lunch.ics", &event("lunch", "mine"));
            for _ in 0..6 { println!("broken {broken}: {:?}", a.sync_with(Answer::None)); }
            let here = a.files().values().filter(|t| t.contains("mine")).count();
            if (here, with_uid(&data, "lunch")) != (1, 1) { bad.push(format!("broken {broken} one_uid {one_uid}: {here} here, {} there, last_error {:?}", with_uid(&data, "lunch"), a.status().last_error.map(|e| e.code))); }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// As `r9_renamed_there_behind_ten_broken_ones`, but the ten are new at the
/// same moment (a bad import), so nothing tells them from the others yet.
#[test]
fn r9_renamed_there_together_with_ten_new_broken_ones() {
    let (data, a, _) = start(30);
    data.lock().unwrap().poison_contents = true;
    a.sync(); a.sync();
    for i in 0..10 { let n = format!("b{i}.ics"); data.lock().unwrap().put(&n, &event(&format!("b{i}"), "first")); data.lock().unwrap().poisons.push(n); }
    { let mut d = data.lock().unwrap(); let t = d.items["e5.ics"].1.clone(); d.delete("e5.ics"); d.put("z5.ics", &t); }
    a.write("e5.ics", &event("e5", "mine"));
    // It did not get to the new name, and says so.
    assert!(a.sync_with(Answer::None).is_err() && a.status().last_error.is_some());
    for _ in 0..4 { std::thread::sleep(std::time::Duration::from_millis(1100)); println!("{:?}", a.sync_with(Answer::None)); }
    assert_eq!((a.files().len(), with_uid(&data, "e5"), mine_there(&data)), (30, 1, 1), "{:?}", a.status().last_error);
}

/// An item changes on the server, or is new there. The server first answers
/// 500 for it and later leaves it out of its answers. It is there all the
/// time, and in the list.
#[test]
fn r9_first_an_error_and_then_left_out() {
    let mut bad = Vec::new();
    for name in ["e0", "new"] {
        let (data, a, _) = start(10);
        a.sync(); a.sync();
        let file = format!("{name}.ics");
        data.lock().unwrap().put(&file, &event(name, "second"));
        data.lock().unwrap().poison = Some(file.clone());
        println!("{name}: {:?}", a.sync());
        { let mut d = data.lock().unwrap(); d.poison = None; d.omits = vec![file.clone()]; }
        println!("{:?}", a.sync());
        println!("while left out: here {}, problems {:?}, last_error {:?}", a.files().contains_key(&file), a.status().problems, a.status().last_error);
        data.lock().unwrap().omits.clear();
        for _ in 0..3 { println!("{:?}", a.sync()); }
        if a.files().get(&file) != Some(&event(name, "second")) { bad.push(format!("{name}: {} here, {} there, last_error {:?}, problems {:?}", a.files().len(), all_there(&data), a.status().last_error, a.status().problems)); }
    }
    assert!(bad.is_empty(), "on the server and not here, and the syncs succeed: {bad:#?}");
}

/// At random: items that differ in nothing but the UID, on a server that
/// keeps UIDs, gives names anew, and loses answers. After each rest: no UID
/// twice, both sides the same, no UID gone that nobody removed, no edit lost.
#[test]
fn r9_twins_at_random() {
    use std::collections::BTreeSet;
    let number = |what: &str, or: u64| std::env::var(what).map_or(or, |s| s.parse().unwrap());
    let (begun, first, mut bad, mut seeds) = (std::time::Instant::now(), number("R9_FIRST", 1), Vec::new(), 0);
    let kills = std::env::var_os("R8_KILLS").is_some();
    for seed in first..first + number("R9_SEEDS", 30) {
        if begun.elapsed().as_secs() > number("R9_SECONDS", 60) { break; }
        seeds += 1;
        let mut x: u64 = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = move |n: usize| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; (x % n as u64) as usize };
        let (data, a) = contacts();
        let address = a.collection.url.strip_suffix("cal/").unwrap().to_owned();
        let mut log = Vec::new();
        // `R9_DIFFERENT`: no twins, each item has contents of its own.
        let same = |i: usize| if std::env::var_os("R9_DIFFERENT").is_some() { format!("own {i}") } else { "same".into() };
        for i in 0..10 { data.lock().unwrap().put(&format!("e{i}.vcf"), &card(Some(&format!("e{i}")), &same(i))); }
        { let mut d = data.lock().unwrap(); d.one_uid = next(2) == 0; d.no_tokens = next(3) == 0; }
        a.sync(); a.sync();
        let (mut wanted, mut edits, mut removed): (BTreeSet<String>, Vec<String>, BTreeSet<String>) = ((0..10).map(|i| format!("e{i}")).collect(), Vec::new(), BTreeSet::new());
        let mut why = String::new();
        'steps: for step in 0..48 {
            let files: Vec<String> = a.files().into_keys().collect();
            let names: Vec<String> = data.lock().unwrap().items.keys().cloned().collect();
            if files.len() < 4 || names.len() < 4 { break; }
            let (f, g, m, k) = (files[next(files.len())].clone(), files[next(files.len())].clone(), names[next(names.len())].clone(), names[next(names.len())].clone());
            let what = next(12);
            log.push(format!("{step}: {what} {f} {g} {m} {k}"));
            match what {
                0 | 1 => { let u = uid_of(&a.text(&f)).to_owned(); let t = card(Some(&u), &format!("mine {step}")); a.write(&f, &t); let of = format!("UID:{u}\r"); edits.retain(|e: &String| !e.contains(&of)); edits.push(t); }
                2 if m != k => { let mut d = data.lock().unwrap(); let (t, s) = (d.items[&m].1.clone(), d.items[&k].1.clone()); d.put(&m, &s); d.put(&k, &t); }
                3 | 4 if m != k => { let mut d = data.lock().unwrap(); let (t, s) = (d.items[&m].1.clone(), d.items[&k].1.clone()); removed.insert(uid_of(&s).to_owned()); edits.retain(|e| *e != s); d.delete(&m); d.put(&k, &t); }
                5 => { let mut d = data.lock().unwrap(); let t = d.items[&m].1.clone(); d.delete(&m); d.put(&format!("r{step}.vcf"), &t); }
                6 if f != g => swap_files(&a, &f, &g),
                7 => fs::rename(a.file(&f), a.file(&format!("m{step}.vcf"))).unwrap(),
                // A new twin under the name of a known one, which moves on.
                8 => { let mut d = data.lock().unwrap(); let t = d.items[&m].1.clone(); d.put(&format!("s{step}.vcf"), &t); d.put(&m, &card(Some(&format!("t{step}")), &same(100 + step))); wanted.insert(format!("t{step}")); }
                9 => { a.write(&format!("n{step}.vcf"), &card(Some(&format!("n{step}")), &same(200 + step))); wanted.insert(format!("n{step}")); }
                _ => {
                    match next(4) { 0 => data.lock().unwrap().lose_in = Some(next(8) as u32), 1 => data.lock().unwrap().requests_left = Some(next(8) as u32), _ => {} }
                    if kills && next(2) == 0 { let (call, n) = (["rename", "renameat2", "unlink", "connect", "pwrite64"][next(5)], 1 + next(12)); log.push(format!("   killed at {call} {n}: {}", r5_killed(&a, &address, call, n, true))); } else { log.push(format!("   {:?}", a.try_sync(true))); }
                    let mut d = data.lock().unwrap(); d.requests_left = None; d.lose_in = None;
                }
            }
            if std::env::var_os("R8_TRACE").is_some() { log.push(picture(&a, &data)); }
            if step % 12 == 11 {
                let mut last = nothing();
                for _ in 0..4 { match a.try_sync(true) { Ok(r) => { log.push(format!("   rest {r:?}")); last = r; } Err(e) => { why = format!("error {e:?}"); break 'steps; } } }
                let sorted = |mut v: Vec<String>| { v.sort(); v };
                let (here, there) = (sorted(a.files().into_values().collect()), sorted(data.lock().unwrap().items.values().map(|i| i.1.clone()).collect()));
                let mut uids: Vec<String> = there.iter().map(|t| uid_of(t).to_owned()).collect();
                let n = uids.len(); uids.sort(); uids.dedup();
                let all = everywhere(&a, &data);
                let gone: Vec<&String> = wanted.iter().filter(|u| !uids.contains(u) && !removed.contains(*u)).collect();
                if last != nothing() { why = format!("not quiet {last:?}"); }
                if here != there { why = "sides differ".into(); }
                if uids.len() != n { why = format!("doubled {:?}", there.iter().map(|t| uid_of(t)).collect::<Vec<_>>()); }
                if !gone.is_empty() { why = format!("gone {gone:?}"); }
                if let Some(e) = edits.iter().find(|e| !all.contains(e)) { why = format!("edit lost {e}"); }
                if !a.copies().is_empty() { log.push(format!("   conflicts {}", a.copies().len())); }
                if !why.is_empty() { break; }
            }
        }
        if !why.is_empty() { bad.push((why, seed, log)); }
    }
    println!("{seeds} seeds, {} bad", bad.len());
    for b in &bad { println!("BAD seed {}: {}", b.1, b.0.lines().next().unwrap().chars().take(200).collect::<String>()); }
    if let Some(b) = bad.iter().min_by_key(|b| b.2.len()) { println!("{}\n{}", b.1, b.2.join("\n")); }
    assert!(bad.is_empty());
}

/// The twin whose UID turns up under a known name is a file made here that
/// reached the server unnoticed: no known item has its UID yet.
#[test]
fn r9_a_twin_sent_unnoticed_takes_the_name_of_the_other() {
    let mut bad = Vec::new();
    for one_uid in [false, true] {
        for exchange in [false, true] {
            let (data, a, _) = start(8);
            a.sync(); a.sync();
            data.lock().unwrap().one_uid = one_uid;
            a.write("new.ics", &event("new", "first"));
            data.lock().unwrap().lose_answer = Some("new.ics".into());
            assert!(a.sync_with(Answer::None).is_err());
            { let mut d = data.lock().unwrap(); if exchange { d.put("new.ics", &event("e0", "first")); } else { d.delete("new.ics"); } d.put("e0.ics", &event("new", "first")); }
            for _ in 0..4 { println!("one_uid {one_uid} exchange {exchange}: {:?}", a.sync_with(Answer::None)); }
            println!("   {:?}", there(&data));
            let n = if exchange { 9 } else { 8 };
            let here = a.files().values().filter(|t| uid_of(t) == "new").count();
            if (a.files().len(), all_there(&data), here) != (n, n, 1) { bad.push(format!("one_uid {one_uid} exchange {exchange}: {} here, {} there, {here} files with the UID, last_error {:?}, problems {:?}", a.files().len(), all_there(&data), a.status().last_error, a.status().problems)); }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// Two items are edited here and sent. Before the next sync the server drops
/// one and gives its name to the other. It has no tokens, so it says nothing
/// of removals.
#[test]
fn r9_just_sent_and_under_the_name_of_another_just_sent() {
    let mut bad = Vec::new();
    for one_uid in [false, true] {
        let (data, a, _) = start(8);
        a.sync(); a.sync();
        { let mut d = data.lock().unwrap(); (d.one_uid, d.no_tokens) = (one_uid, true); }
        for n in ["e0", "e1"] { a.write(&format!("{n}.ics"), &event(n, &format!("mine {n}"))); }
        a.sync();
        { let mut d = data.lock().unwrap(); d.delete("e1.ics"); d.put("e0.ics", &event("e1", "mine e1")); }
        for _ in 0..3 { println!("{:?}", a.sync_with(Answer::None)); }
        for n in ["e0", "e1"] { assert!(has(&everywhere(&a, &data), &event(n, &format!("mine {n}")))); }
        let (here, there) = (a.files().values().filter(|t| uid_of(t) == "e1").count(), with_uid(&data, "e1"));
        if (here, there) != (1, 1) { bad.push(format!("one_uid {one_uid}: {here} here, {there} there with its UID, last_error {:?}, problems {:?}", a.status().last_error, a.status().problems)); }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// Copies of a known contact without a UID, made before and in the middle of
/// a sync: none is held back for more than one sync, none is doubled.
#[test]
fn r9_copies_of_a_known_one() {
    for (case, uid) in [(0, false), (1, false), (2, false), (3, false), (4, false), (2, true), (3, true)] {
        let (data, a) = contacts();
        for name in ["a", "b", "c", "d", "e", "f", "g", "h"] { data.lock().unwrap().put(&format!("{name}.vcf"), &card(uid.then_some(name), name)); }
        a.sync(); a.sync();
        let mut want = 9;
        for n in ["n1.vcf", "n2.vcf"] { fs::copy(a.file("d.vcf"), a.file(n)).unwrap(); }
        let d = a.file("d.vcf");
        match case {
            // Two copies beside it.
            0 => want = 10,
            // Two copies and the first is gone: a rename and a new one.
            1 => fs::remove_file(&d).unwrap(),
            // It goes in the middle, at the first request or while sending.
            2 | 3 => { let n = if case == 2 { 0 } else { 2 }; data.lock().unwrap().at_request = Some((n, Box::new(move || { let _ = fs::remove_file(&d); }))); }
            // Edited there, and gone here, meanwhile.
            _ => { fs::remove_file(&d).unwrap(); data.lock().unwrap().put("d.vcf", &card(None, "d, edited there")); }
        }
        let mut last = nothing();
        for _ in 0..4 { last = a.sync(); println!("case {case} uid {uid}: {last:?}"); }
        println!("   {:?}", there(&data));
        let sorted = |mut v: Vec<String>| { v.sort(); v };
        assert_eq!(sorted(a.files().into_values().collect()), sorted(data.lock().unwrap().items.values().map(|i| i.1.clone()).collect()), "case {case}");
        assert_eq!((last, a.files().len()), (nothing(), want), "case {case} uid {uid}");
    }
}

/// The server fails for fifteen names it calls removed and nobody here
/// knows. They may be new names of what is missing: that was not all asked.
#[test]
fn r9_giving_up_over_strange_names() {
    let (data, a, _) = start(20);
    a.sync();
    a.sync();
    {
        let mut d = data.lock().unwrap();
        for i in 0..15 {
            let name = format!("s{i}.ics");
            d.put(&name, &event(&format!("s{i}"), "strange"));
            d.delete(&name);
            d.poisons.push(name);
        }
        d.delete("e0.ics");
    }
    assert!(a.sync_with(Answer::None).is_err());
    assert!(a.status().last_error.is_some());
    data.lock().unwrap().poisons.clear();
    for _ in 0..3 {
        a.sync();
    }
    assert_eq!((a.files().len(), a.sync()), (19, nothing()));
}

/// Ten items fail, but never ten in a row: between them is a request that
/// went well. All were asked for, so the sync comes to its end.
#[test]
fn r9_ten_failures_far_apart() {
    for missing in [false, true] {
        let (data, a, _) = start(150);
        data.lock().unwrap().no_tokens = true;
        a.sync();
        a.sync();
        let names: Vec<String> = data.lock().unwrap().items.keys().cloned().collect();
        let broken: Vec<String> = names[46..51].iter().chain(&names[101..106]).cloned().collect();
        {
            let mut d = data.lock().unwrap();
            // All but one are gone, and for ten the server cannot say so; or
            // all have changed.
            for name in &names[1..] {
                if missing {
                    d.items.remove(name);
                } else {
                    let text = d.items[name].1.replace("first", "second");
                    d.put(name, &text);
                }
            }
            d.poisons = broken.clone();
            d.poison_contents = !missing;
        }
        let mut result = a.sync_with(Answer::None);
        if missing {
            assert!(matches!(result, Err(Error::ManyRemovals { .. })));
            result = a.sync_with(Answer::Remove { side: Side::ThisComputer });
        }
        assert_eq!((result.unwrap().problems.len(), a.status().last_error), (10, None), "missing {missing}");
        let changed = a.files().values().filter(|text| text.contains("second")).count();
        assert_eq!((a.files().len(), changed), if missing { (11, 0) } else { (150, 139) });
    }
}

/// The author's missing test: a run gives up while it looks who is who, and
/// the server is well again before the contents are fetched.
#[test]
fn r10_well_again_between_looking_and_receiving() {
    for one_uid in [false, true] {
        let (data, a, _) = start(30);
        a.sync(); a.sync();
        {
            let mut d = data.lock().unwrap();
            (d.one_uid, d.poison_contents) = (one_uid, true);
            for i in 0..12 { let n = format!("b{i}.ics"); d.put(&n, &event(&format!("b{i}"), "first")); d.poisons.push(n); }
            let t = d.items["e5.ics"].1.clone(); d.delete("e5.ics"); d.put("z5.ics", &t); d.poisons.push("z5.ics".into());
            // The list, one look, fifty at once, ten one by one.
            d.quicker = Some((13, |d| d.poisons.clear()));
        }
        a.write("e5.ics", &event("e5", "mine"));
        println!("{:?}", a.sync_with(Answer::None));
        assert!(data.lock().unwrap().quicker.is_none() && data.lock().unwrap().poisons.is_empty());
        for _ in 0..3 { println!("{:?}", a.sync_with(Answer::None)); }
        println!("{:?}", there(&data));
        assert_eq!((a.files().len(), with_uid(&data, "e5"), mine_there(&data), a.status().last_error), (42, 1, 1, None), "one_uid {one_uid}");
        assert_eq!(a.sync(), nothing());
    }
}

/// The second look (`give_back`) reads what the first did not come to. The
/// file belongs to it, and it is not fetched: is the file sent once more?
#[test]
fn r10_well_again_between_two_looks() {
    let mut bad = Vec::new();
    for one_uid in [false, true] {
        let (data, a) = contacts();
        for i in 0..20 { data.lock().unwrap().put(&format!("e{i}.vcf"), &card(None, &format!("e{i}"))); }
        a.sync(); a.sync();
        a.write("new.vcf", &card(Some("new"), "New"));
        data.lock().unwrap().lose_answer = Some("new.vcf".into());
        assert!(a.sync_with(Answer::None).is_err());
        fs::rename(a.file("new.vcf"), a.file("e1.vcf")).unwrap();
        {
            let mut d = data.lock().unwrap();
            (d.one_uid, d.poison_contents) = (one_uid, true);
            for i in 0..12 { let n = format!("b{i}.vcf"); d.put(&n, &card(None, &format!("b{i}"))); d.poisons.push(n); }
            d.poisons.push("new.vcf".into());
            d.delete("e9.vcf");
            d.quicker = Some((13, |d| d.poisons.clear()));
        }
        for _ in 0..4 { println!("one_uid {one_uid}: {:?}", a.sync_with(Answer::None)); }
        let n = with_uid(&data, "new");
        let here = a.files().values().filter(|t| t.contains("New")).count();
        println!("{:?}", there(&data));
        if (n, here, a.copies().len()) != (1, 1, 0) { bad.push(format!("one_uid {one_uid}: {n} there, {here} here, copies {}, {:?}", a.copies().len(), a.status())); }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// The name of an edited item is another's now, and its own new name was not
/// asked for.
#[test]
fn r10_lost_name_and_not_asked() {
    let mut bad = Vec::new();
    for one_uid in [false, true] {
        let (data, a, _) = start(30);
        a.sync(); a.sync();
        {
            let mut d = data.lock().unwrap();
            (d.one_uid, d.poison_contents) = (one_uid, true);
            for i in 0..12 { let n = format!("b{i}.ics"); d.put(&n, &event(&format!("b{i}"), "first")); d.poisons.push(n); }
            let t = d.items["e5.ics"].1.clone(); d.put("e5.ics", &event("other", "somebody else")); d.put("z5.ics", &t);
        }
        a.write("e5.ics", &event("e5", "mine"));
        println!("{:?}", a.sync_with(Answer::None));
        data.lock().unwrap().poisons.clear();
        for _ in 0..4 { println!("{:?}", a.sync_with(Answer::None)); }
        println!("{:?}", there(&data));
        assert!(has(&everywhere(&a, &data), &event("e5", "mine")));
        if (with_uid(&data, "e5"), mine_there(&data), a.copies().len()) != (1, 1, 0) { bad.push(format!("one_uid {one_uid}: {} there with the UID, edit there {}, conflicts {}, error {:?}", with_uid(&data, "e5"), mine_there(&data), a.copies().len(), a.status().last_error)); }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}


/// The same with forty that fail, so that the new name is not even asked for
/// at the next run: chance decides, so it is tried some times.
#[test]
fn r10_not_asked_twice() {
    let mut bad = Vec::new();
    for round in 0..number_of_rounds() {
        let (data, a, _) = start(30);
        a.sync(); a.sync();
        {
            let mut d = data.lock().unwrap();
            d.poison_contents = true;
            for i in 0..40 { let n = format!("b{i}.ics"); d.put(&n, &event(&format!("b{i}"), "first")); d.poisons.push(n); }
            let t = d.items["e5.ics"].1.clone(); d.delete("e5.ics"); d.put("z5.ics", &t);
        }
        a.write("e5.ics", &event("e5", "mine"));
        assert!(a.sync_with(Answer::None).is_err() && with_uid(&data, "e5") == 1);
        { let mut d = data.lock().unwrap(); d.poison_contents = false; d.poisons.push("z5.ics".into()); }
        let r = a.sync_with(Answer::None);
        assert!(has(&everywhere(&a, &data), &event("e5", "mine")));
        if with_uid(&data, "e5") != 1 { bad.push((round, r.map(|r| r.sent))); }
        std::thread::sleep(std::time::Duration::from_millis(1100));
    }
    assert!(bad.is_empty(), "the edit waited one run and was sent the next, beside the item it belongs to: {bad:?}");
}

fn number_of_rounds() -> u32 { std::env::var("R10_ROUNDS").map_or(12, |n| n.parse().unwrap()) }

/// All items have new names on the server, twelve new ones fail, and the
/// person answers the question with "put them back".
#[test]
fn r10_all_renamed_and_put_back() {
    let (data, a, _) = start(8);
    a.sync(); a.sync();
    {
        let mut d = data.lock().unwrap();
        d.poison_contents = true;
        for i in 0..12 { let n = format!("b{i}.ics"); d.put(&n, &event(&format!("b{i}"), "first")); d.poisons.push(n); }
        for i in 0..8 { let t = d.items[&format!("e{i}.ics")].1.clone(); d.delete(&format!("e{i}.ics")); d.put(&format!("z{i}.ics"), &t); }
    }
    let mut last = String::new();
    for i in 0..30 {
        let r = match a.sync_with(Answer::None) { Err(Error::ManyRemovals { side, removed, .. }) => { println!("{i}: asked about {removed}"); a.sync_with(Answer::Restore { side }) } other => other };
        last = format!("{:?}", r.map(|r| (r.sent, r.removed_here, r.problems.len())));
        println!("{i}: {last}, files {}, there {}", a.files().len(), all_there(&data));
        assert_eq!(all_there(&data), 20, "doubled on the server");
        std::thread::sleep(std::time::Duration::from_millis(400));
        if a.files().len() == 8 && i > 20 { break; }
    }
    data.lock().unwrap().poisons.clear();
    for _ in 0..3 { let _ = a.sync_with(Answer::None); }
    assert_eq!((a.files().len(), all_there(&data), a.sync()), (20, 20, nothing()), "{last}");
}

/// As `r9_sent_unnoticed_moved_over_behind_ten_broken_ones`, but the broken
/// ones are new at the same moment and stay so for one run: neither look
/// comes to the item.
#[test]
fn r10_moved_over_and_not_asked() {
    let (data, a) = contacts();
    for i in 0..20 { data.lock().unwrap().put(&format!("e{i}.vcf"), &card(None, &format!("e{i}"))); }
    a.sync(); a.sync();
    a.write("new.vcf", &card(Some("new"), "New"));
    data.lock().unwrap().lose_answer = Some("new.vcf".into());
    assert!(a.sync_with(Answer::None).is_err());
    fs::rename(a.file("new.vcf"), a.file("e1.vcf")).unwrap();
    { let mut d = data.lock().unwrap(); d.poison_contents = true; for i in 0..12 { let n = format!("b{i}.vcf"); d.put(&n, &card(None, &format!("b{i}"))); d.poisons.push(n); } }
    println!("{:?}", a.sync_with(Answer::None));
    data.lock().unwrap().poisons.clear();
    for _ in 0..3 { println!("{:?}", a.sync_with(Answer::None)); }
    println!("{:?}", there(&data));
    assert_eq!((with_uid(&data, "new"), a.files().values().filter(|t| t.contains("New")).count()), (1, 1));
}

/// Twelve items the server never gives out, and one that is edited here and
/// removed there. It may be one of the twelve, so it waits, but not for ever.
#[test]
fn r10_waits_for_a_week() {
    let (data, a, _) = start(30);
    a.sync();
    a.sync();
    {
        let mut d = data.lock().unwrap();
        d.poison_contents = true;
        for i in 0..12 {
            let name = format!("b{i}.ics");
            d.put(&name, &event(&format!("b{i}"), "first"));
            d.poisons.push(name);
        }
        d.delete("e5.ics");
    }
    a.write("e5.ics", &event("e5", "mine"));
    for day in 0..6 {
        assert!(a.sync_with(Answer::None).is_err());
        assert_eq!(mine_there(&data), 0, "day {day}");
        assert!(a.status().problems.iter().any(|p| p.file == "e5.ics"));
        days_pass(&a, 1);
    }
    days_pass(&a, 2);
    let _ = a.sync_with(Answer::None);
    assert_eq!((mine_there(&data), a.text("e5.ics")), (1, event("e5", "mine")));
    // The next one waits from its own day on.
    let _ = a.sync_with(Answer::None);
    data.lock().unwrap().delete("e5.ics");
    a.write("e5.ics", &event("e5", "mine, again"));
    let _ = a.sync_with(Answer::None);
    assert_eq!(mine_there(&data), 0);
}

/// Contacts or appointments the server fails for, whatever it is asked.
fn broken_for_good(data: &Shared, count: usize, contents_only: bool) {
    let mut d = data.lock().unwrap();
    d.poison_contents = contents_only;
    for i in 0..count {
        let name = format!("b{i}.ics");
        d.put(&name, &event(&format!("b{i}"), "first"));
        d.poisons.push(name);
    }
}

fn since(a: &Computer, what: &str, name: &str) -> Option<u64> {
    let mut found = None;
    a.change_state(|state| found = state[what][name].as_u64());
    found
}

/// The server fails for tags as well, so in some runs nobody gets to ask for
/// the waiting item at all. Its week goes on all the same.
#[test]
fn r11_a_week_is_not_begun_anew() {
    let (data, a, _) = start(30);
    a.sync();
    a.sync();
    // So many that never all are asked for.
    broken_for_good(&data, 25, false);
    data.lock().unwrap().delete("e5.ics");
    a.write("e5.ics", &event("e5", "mine"));
    let (mut begun, mut unread) = (None, None);
    for _ in 0..25 {
        let _ = a.sync_with(Answer::None);
        assert_eq!(mine_there(&data), 0);
        for (what, begun) in [("waits", &mut begun), ("unread", &mut unread)] {
            match (*begun, since(&a, what, "e5.ics")) {
                (None, now) => *begun = now,
                (then, now) => assert_eq!(then, now, "{what} begun anew"),
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(1050));
    }
    // It took both ways.
    assert!(begun.is_some() && unread.is_some());
    days_pass(&a, 8);
    for _ in 0..20 {
        let _ = a.sync_with(Answer::None);
        if mine_there(&data) == 1 {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(1050));
    }
    panic!("never sent");
}

/// Sent after a week, and still never seen there: the next copy has a week
/// of its own. A computer that was off waits all the same.
#[test]
fn r11_one_copy_a_week() {
    let (data, a, _) = start(30);
    a.sync();
    a.sync();
    broken_for_good(&data, 12, true);
    data.lock().unwrap().delete("e5.ics");
    a.write("e5.ics", &event("e5", "mine"));
    let _ = a.sync_with(Answer::None);
    // The computer was off for a month.
    off_for(&a, 30);
    let _ = a.sync_with(Answer::None);
    assert_eq!(mine_there(&data), 0, "sent after one look");
    days_pass(&a, 8);
    // It takes it and never has it.
    data.lock().unwrap().swallows_with_tag = true;
    let puts = || data.lock().unwrap().puts;
    let before = puts();
    for _ in 0..5 {
        let _ = a.sync_with(Answer::None);
    }
    assert_eq!(puts() - before, 1);
}

/// An item that cannot be read is not replaced after one more look, only
/// because the computer was off for a month.
#[test]
fn r11_off_for_a_month() {
    let (data, a, _) = start(10);
    a.sync();
    a.sync();
    data.lock().unwrap().poison = Some("e0.ics".into());
    a.write("e0.ics", &event("e0", "mine"));
    a.sync();
    off_for(&a, 30);
    a.sync();
    assert_eq!(mine_there(&data), 0);
    days_pass(&a, 8);
    a.sync();
    assert_eq!(mine_there(&data), 1);
}

/// A contact without a UID got one here while the run did not get to all
/// that is new there: it may be another one's file. After a week it goes.
#[test]
fn r11_a_uid_added_here_waits_for_a_week() {
    let (data, a) = contacts();
    for name in ["a", "b", "c", "d", "e", "f"] {
        data.lock().unwrap().put(&format!("{name}.vcf"), &card(None, name));
    }
    a.sync();
    a.sync();
    {
        let mut d = data.lock().unwrap();
        d.poison_contents = true;
        for i in 0..12 {
            let name = format!("b{i}.vcf");
            d.put(&name, &card(None, &format!("b{i}")));
            d.poisons.push(name);
        }
    }
    a.write("c.vcf", &card(Some("c"), "with a UID"));
    let there = || data.lock().unwrap().items["c.vcf"].1.contains("with a UID");
    let _ = a.sync_with(Answer::None);
    assert!(!there() && since(&a, "waits", "c.vcf").is_some());
    // Without the edit nothing waits.
    a.write("c.vcf", &card(None, "c"));
    let _ = a.sync_with(Answer::None);
    assert_eq!(since(&a, "waits", "c.vcf"), None);
    a.write("c.vcf", &card(Some("c"), "with a UID"));
    let _ = a.sync_with(Answer::None);
    days_pass(&a, 8);
    let _ = a.sync_with(Answer::None);
    assert!(there());
}

/// An item failed before. Now the server calls it removed and leaves it out
/// of its answer, but has it in the list.
#[test]
fn r11_called_removed_and_left_out() {
    let (data, a, _) = start(10);
    a.sync();
    a.sync();
    {
        let mut d = data.lock().unwrap();
        d.put("e5.ics", &event("e5", "second"));
        d.poison = Some("e5.ics".into());
    }
    let _ = a.sync_with(Answer::None);
    {
        let mut d = data.lock().unwrap();
        d.poison = None;
        d.lies = true;
        d.put("e5.ics", &event("e5", "third"));
        d.omits = vec!["e5.ics".into()];
    }
    let report = a.sync();
    assert_eq!(report.removed_here, [""; 0]);
    assert!(a.file("e5.ics").exists());
}

/// An item made here that the server took and never had. In some runs nobody
/// gets to ask for it, and then nothing seems to be done about it. Its week
/// goes on all the same.
#[test]
fn r12_a_week_of_an_item_never_seen() {
    let (data, a, _) = start(30);
    a.sync();
    a.sync();
    a.write("new.ics", &event("new", "mine"));
    data.lock().unwrap().swallows_with_tag = true;
    a.sync();
    broken_for_good(&data, 25, false);
    let (mut begun, mut runs) = (None, 0);
    for _ in 0..14 {
        let _ = a.sync_with(Answer::None);
        match (begun, since(&a, "waits", "new.ics")) {
            (None, now) => begun = now,
            (then, now) => assert_eq!(then, now, "begun anew after {runs} runs"),
        }
        runs += usize::from(begun.is_some());
        std::thread::sleep(std::time::Duration::from_millis(1050));
    }
    assert!(begun.is_some());
    data.lock().unwrap().swallows_with_tag = false;
    days_pass(&a, 8);
    for _ in 0..20 {
        let _ = a.sync_with(Answer::None);
        if mine_there(&data) == 1 {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(1050));
    }
    panic!("never sent");
}

/// "Put them back" holds until they are back, also when the server cannot
/// tell of one of them for a while. No file leaves the folder.
#[test]
fn r12_put_back_holds_until_it_is_done() {
    let (data, a, _) = start(20);
    a.sync();
    a.sync();
    for i in 0..8 {
        data.lock().unwrap().delete(&format!("e{i}.ics"));
    }
    assert!(matches!(a.sync_with(Answer::None), Err(Error::ManyRemovals { .. })));
    data.lock().unwrap().poisons = vec!["e3.ics".into()];
    a.sync_with(Answer::Restore { side: Side::ThisComputer }).unwrap();
    assert_eq!((a.files().len(), all_there(&data)), (20, 19));
    a.sync_with(Answer::None).unwrap();
    data.lock().unwrap().poisons.clear();
    let report = a.sync_with(Answer::None).unwrap();
    assert_eq!((report.sent, report.removed_here), (vec!["e3.ics".to_owned()], vec![]));
    assert_eq!((a.files().len(), all_there(&data)), (20, 20));
    a.sync();
    assert_eq!(a.sync(), nothing());
}

fn looked(a: &Computer) -> u64 {
    let mut seconds = 0;
    a.change_state(|state| seconds = state["looking"]["seconds"].as_u64().unwrap());
    seconds
}

/// Nine days on, but the server was never reached: an edit does not go
/// after a single look.
#[test]
fn r13_only_looking_counts() {
    let (data, a, _) = start(30);
    a.sync();
    a.sync();
    broken_for_good(&data, 12, true);
    data.lock().unwrap().delete("e5.ics");
    a.write("e5.ics", &event("e5", "mine"));
    let _ = a.sync_with(Answer::None);
    for _ in 0..9 {
        off_for(&a, 1);
        data.lock().unwrap().requests_left = Some(0);
        assert!(a.sync_with(Answer::None).is_err());
    }
    // A try that fails takes nothing away either: a day has passed since the
    // last look.
    let before = looked(&a);
    data.lock().unwrap().requests_left = None;
    let _ = a.sync_with(Answer::None);
    assert_eq!((mine_there(&data), looked(&a) - before), (0, 86_400));
    // With a look each day it does go.
    let mut days = 0;
    while mine_there(&data) == 0 {
        off_for(&a, 1);
        let _ = a.sync_with(Answer::None);
        days += 1;
        assert!(days < 12, "never sent");
    }
    assert_eq!(days, 6, "after the one above");
}

/// A state from before there was a count of looking has times of the day
/// there, or nothing. The week begins anew then, and it ends.
#[test]
fn r14_a_state_from_before_the_count() {
    let (data, a, _) = start(10);
    a.sync();
    a.sync();
    data.lock().unwrap().poison = Some("e0.ics".into());
    a.write("e0.ics", &event("e0", "mine"));
    a.sync();
    a.change_state(|state| {
        let state = state.as_object_mut().unwrap();
        state.remove("looking");
        state.remove("waits");
        state["unread"]["e0.ics"] = 1_700_000_000.into();
    });
    a.sync();
    assert_eq!(mine_there(&data), 0);
    days_pass(&a, 8);
    a.sync();
    assert_eq!(mine_there(&data), 1);
}

/// A sync that stops at a question has not looked at single items.
#[test]
fn r14_a_question_does_not_count() {
    let (data, a, _) = start(10);
    a.sync();
    a.sync();
    let before = looked(&a);
    (0..8).for_each(|i| data.lock().unwrap().delete(&format!("e{i}.ics")));
    off_for(&a, 3);
    assert!(matches!(a.sync_with(Answer::None), Err(Error::ManyRemovals { .. })));
    assert_eq!(looked(&a), before);
    a.sync_with(Answer::Remove { side: Side::ThisComputer }).unwrap();
    assert_eq!(looked(&a), before + 86_400);
}

/// A contact without a UID is edited on both sides. The person also saves
/// the edit under another name, and then settles the conflict with "mine":
/// there is one of it, and the other version stays.
#[test]
fn r18_mine_is_there_already() {
    for other_gone in [false, true] {
        let (data, a) = contacts();
        for name in ["a", "b"] {
            data.lock().unwrap().put(&format!("{name}.vcf"), &card(None, name));
        }
        a.sync();
        a.sync();
        a.write("a.vcf", &card(None, "mine"));
        data.lock().unwrap().put("a.vcf", &card(None, "a, edited there"));
        let conflict = a.sync().conflicts.remove(0);
        a.write("z.vcf", &card(None, "mine"));
        a.sync();
        assert_eq!(a.files().len(), 3);
        if other_gone {
            fs::rename(a.file("a.vcf"), a.file("c.vcf")).unwrap();
        }
        settle(&a.folder(), &a.state(), &conflict, Settle::Mine).unwrap();
        assert!(conflicts(&a.state()).unwrap().is_empty());
        (0..2).for_each(|_| drop(a.sync()));
        let mut there: Vec<String> = data.lock().unwrap().items.values().map(|i| i.1.clone()).collect();
        there.sort();
        assert_eq!(there, [card(None, "a, edited there"), card(None, "b"), card(None, "mine")], "other gone {other_gone}");
        assert_eq!((a.files().len(), a.sync()), (3, nothing()));
        // The copy is not lost either.
        assert!(replaced_files(&a.state()).unwrap().iter().any(|r| fs::read_to_string(&r.copy).unwrap() == card(None, "mine")));
    }
}

/// A file moved over another, neither with a UID, while the phone edits the
/// moved one.
#[test]
fn r8_moved_over_another_and_edited_there_without_uids() {
    for with in [true, false] {
        let (data, a) = contacts();
        for name in ["a", "b", "c", "d", "e", "f"] { data.lock().unwrap().put(&format!("{name}.vcf"), &card(with.then_some(name), name)); }
        a.sync(); a.sync();
        fs::rename(a.file("b.vcf"), a.file("a.vcf")).unwrap();
        data.lock().unwrap().put("b.vcf", &card(with.then_some("b"), "b, with a new number"));
        (0..2).for_each(|_| drop(a.sync()));
        assert_eq!(a.sync(), nothing());
        let mut want: Vec<String> = ["c", "d", "e", "f"].iter().map(|name| card(with.then_some(*name), name)).collect();
        want.push(card(with.then_some("b"), "b, with a new number"));
        assert_eq!(both_sides(&a, &data), (sorted(want.clone()), sorted(want)), "uids {with}");
    }
}

/// A contact without a UID is moved over another one. That one is gone then,
/// and the moved one is there once: also when the question is answered with
/// "put them back", which brings the other one.
#[test]
fn r19_moved_over_another_and_put_back() {
    for restore in [false, true] {
        let (data, a) = contacts();
        for name in ["a", "b", "c", "d"] {
            data.lock().unwrap().put(&format!("{name}.vcf"), &card(None, name));
        }
        a.sync();
        a.sync();
        fs::rename(a.file("b.vcf"), a.file("a.vcf")).unwrap();
        ["c.vcf", "d.vcf"].iter().for_each(|name| fs::remove_file(a.file(name)).unwrap());
        let Err(Error::ManyRemovals { side, removed: 3, .. }) = a.sync_with(Answer::None) else { panic!("no question") };
        a.sync_with(if restore { Answer::Restore { side } } else { Answer::Remove { side } }).unwrap();
        a.sync();
        assert_eq!(a.sync(), nothing());
        let mut there: Vec<String> = data.lock().unwrap().items.values().map(|i| i.1.clone()).collect();
        there.sort();
        let all = ["a", "b", "c", "d"].map(|name| card(None, name));
        assert_eq!(there, if restore { all.to_vec() } else { vec![all[1].clone()] });
        assert_eq!((a.files().len(), a.text("a.vcf")), (there.len(), card(None, "b")));
    }
}

/// Two contacts without a UID change their files, one is copied over a third,
/// and one is just edited: each stays what it is.
#[test]
fn r19_exchanged_copied_and_edited_without_uids() {
    let (data, a) = contacts();
    for name in ["a", "b", "c", "d", "e"] {
        data.lock().unwrap().put(&format!("{name}.vcf"), &card(None, name));
    }
    a.sync();
    a.sync();
    a.write("a.vcf", &card(None, "b"));
    a.write("b.vcf", &card(None, "a"));
    a.write("c.vcf", &card(None, "d"));
    a.write("e.vcf", &card(None, "e, edited"));
    let report = a.sync();
    assert_eq!((report.removed_there, report.conflicts, report.received), (vec![], vec![], vec![]));
    a.sync();
    assert_eq!(a.sync(), nothing());
    let there: BTreeMap<String, String> = data.lock().unwrap().items.iter().map(|(n, i)| (n.clone(), i.1.clone())).collect();
    let want = [("a.vcf", "a"), ("b.vcf", "b"), ("c.vcf", "d"), ("d.vcf", "d"), ("e.vcf", "e, edited")];
    assert_eq!(there, want.iter().map(|(n, t)| ((*n).to_owned(), card(None, t))).collect());
}

/// A new contact without a UID reaches the server, the answer is lost, and
/// the file is renamed, or moved over another one.
#[test]
fn r8_sent_unnoticed_without_a_uid() {
    for over in [None, Some(None), Some(Some("a"))] {
        let (data, a) = contacts();
        for name in ["a", "b", "c", "d", "e", "f"] {
            data.lock().unwrap().put(&format!("{name}.vcf"), &card(match over { Some(Some(_)) => Some(name), _ => None }, name));
        }
        a.sync(); a.sync();
        a.write("new.vcf", &card(None, "New"));
        data.lock().unwrap().lose_answer = Some("new.vcf".into());
        assert!(a.sync_with(Answer::None).is_err());
        fs::rename(a.file("new.vcf"), a.file(if over.is_some() { "a.vcf" } else { "renamed.vcf" })).unwrap();
        (0..2).for_each(|_| drop(a.sync()));
        assert_eq!(a.sync(), nothing());
        let uid = |name| if matches!(over, Some(Some(_))) { Some(name) } else { None };
        let mut want: Vec<String> = ["a", "b", "c", "d", "e", "f"].into_iter().filter(|name| over.is_none() || *name != "a").map(|name| card(uid(name), name)).collect();
        want.push(card(None, "New"));
        assert_eq!(both_sides(&a, &data), (sorted(want.clone()), sorted(want)), "{over:?}");
    }
}

/// The server exchanges the names of two contacts, one with a UID and one
/// without. Each stays one, edited here or not.
#[test]
fn r20_exchanged_there_and_only_one_has_a_uid() {
    for edited in [None, Some("a"), Some("b")] {
        for one_uid in [false, true] {
            let (data, a) = contacts();
            for (name, uid) in [("a", Some("a")), ("b", None), ("c", Some("c")), ("d", None), ("e", Some("e"))] {
                data.lock().unwrap().put(&format!("{name}.vcf"), &card(uid, name));
            }
            a.sync();
            a.sync();
            {
                let mut d = data.lock().unwrap();
                d.one_uid = one_uid;
                let (one, two) = (d.items["a.vcf"].1.clone(), d.items["b.vcf"].1.clone());
                d.put("a.vcf", &two);
                d.put("b.vcf", &one);
            }
            if let Some(name) = edited {
                a.write(&format!("{name}.vcf"), &a.text(&format!("{name}.vcf")).replace(&format!("FN:{name}"), "FN:mine"));
            }
            for _ in 0..3 {
                a.sync();
            }
            assert_eq!(a.sync(), nothing(), "{edited:?}");
            let title = |name: &str| if edited == Some(name) { "mine".to_owned() } else { name.to_owned() };
            let mut want = vec![card(Some("a"), &title("a")), card(None, &title("b")), card(Some("c"), "c"), card(None, "d"), card(Some("e"), "e")];
            want.sort();
            let mut there: Vec<String> = data.lock().unwrap().items.values().map(|i| i.1.clone()).collect();
            there.sort();
            let mut here: Vec<String> = a.files().into_values().collect();
            here.sort();
            assert_eq!((&there, &here), (&want, &want), "{edited:?} {one_uid}");
            assert!(a.copies().is_empty());
        }
    }
}

fn sorted(mut all: Vec<String>) -> Vec<String> {
    all.sort();
    all
}

/// The contents of all items here and there.
fn both_sides(a: &Computer, data: &Shared) -> (Vec<String>, Vec<String>) {
    (sorted(a.files().into_values().collect()), sorted(data.lock().unwrap().items.values().map(|i| i.1.clone()).collect()))
}

/// Two contacts, the same in everything and without a UID, on both sides.
/// The state is lost, or the folder is taken over anew: they stay two.
#[test]
fn r21_twins_without_uids_and_a_new_start() {
    for (one, two) in [("x.vcf", "y.vcf"), ("y.vcf", "x.vcf")] {
        for take_over in [false, true] {
            let (data, a) = contacts();
            for name in [one, two, "z.vcf"] {
                data.lock().unwrap().put(name, &card(None, if name == "z.vcf" { "z" } else { "twin" }));
            }
            a.sync();
            a.sync();
            let files = a.files();
            for _ in 0..3 {
                if take_over {
                    a.sync_with(Answer::UseThisFolder).unwrap();
                } else {
                    fs::remove_file(a.state()).unwrap();
                    a.sync();
                }
                assert_eq!((a.files(), all_there(&data), a.copies().len()), (files.clone(), 3, 0), "taken over: {take_over}");
                // And each keeps its file.
                a.change_state(|state| assert!(state["items"].as_object().unwrap().iter().all(|(name, item)| item["file"] == name.as_str()), "{}", state["items"]));
                assert_eq!(a.sync(), nothing());
            }
        }
    }
}

/// Both were made here and reached the server, but not the state.
#[test]
fn r21_twins_sent_unnoticed_and_renamed() {
    let (data, a) = contacts();
    data.lock().unwrap().put("a.vcf", &card(None, "a"));
    a.sync();
    a.sync();
    for name in ["x.vcf", "y.vcf"] {
        a.write(name, &card(None, "twin"));
        data.lock().unwrap().put(name, &card(None, "twin"));
    }
    fs::rename(a.file("x.vcf"), a.file("v.vcf")).unwrap();
    fs::rename(a.file("y.vcf"), a.file("w.vcf")).unwrap();
    let report = a.sync();
    assert_eq!((report.sent, report.received, report.conflicts), (vec![], vec![], vec![]));
    a.sync();
    assert_eq!((a.files().len(), all_there(&data), a.sync()), (3, 3, nothing()));
}

/// A backup beside the contact is no other contact: "mine" goes there.
#[test]
fn r21_mine_and_a_backup_beside_it() {
    let (data, a) = contacts();
    for name in ["a", "b"] {
        data.lock().unwrap().put(&format!("{name}.vcf"), &card(None, name));
    }
    a.sync();
    a.sync();
    a.write("a.vcf", &card(None, "mine"));
    data.lock().unwrap().put("a.vcf", &card(None, "theirs"));
    let conflict = a.sync().conflicts.remove(0);
    a.write("a.vcf.bak", &card(None, "mine"));
    a.write("a.txt", &card(None, "mine"));
    settle(&a.folder(), &a.state(), &conflict, Settle::Mine).unwrap();
    a.sync();
    a.sync();
    assert_eq!(data.lock().unwrap().items["a.vcf"].1, card(None, "mine"));
    assert_eq!((all_there(&data), a.sync()), (2, nothing()));
}

/// The server puts what another item has under the name of an item, and the
/// other one stays where it is: that is no exchange. The item under its name
/// changed, and the other is not touched.
#[test]
fn r21_only_one_of_the_two_names_changed() {
    for uid_first in [false, true] {
        let (data, a) = contacts();
        for (name, uid) in [("a", Some("a")), ("b", None), ("c", Some("c")), ("d", None)] {
            data.lock().unwrap().put(&format!("{name}.vcf"), &card(uid, name));
        }
        a.sync();
        a.sync();
        // "a" has a UID and "b" has none.
        let (from, to) = if uid_first { ("a.vcf", "b.vcf") } else { ("b.vcf", "a.vcf") };
        let text = data.lock().unwrap().items[from].1.clone();
        data.lock().unwrap().put(to, &text);
        let report = a.sync();
        assert_eq!((report.sent, report.removed_there), (vec![], vec![]));
        a.sync();
        assert_eq!(a.sync(), nothing());
        let want = sorted(vec![text.clone(), text, card(Some("c"), "c"), card(None, "d")]);
        assert_eq!(both_sides(&a, &data), (want.clone(), want), "uid first {uid_first}");
        assert!(a.copies().is_empty());
    }
}

/// As `r9_renamed_over_a_new_one_in_the_middle`, but over the file of a
/// known contact that was edited and is about to be sent.
#[test]
fn r22_renamed_over_a_known_one_in_the_middle() {
    for restore in [false, true] {
        let (data, a) = contacts();
        for name in ["a", "b", "c", "d", "e", "f"] {
            data.lock().unwrap().put(&format!("{name}.vcf"), &card(None, name));
        }
        a.sync();
        a.sync();
        a.write("a.vcf", &card(None, "a, edited"));
        let (from, to) = (a.file("b.vcf"), a.file("a.vcf"));
        data.lock().unwrap().at_request = Some((1, Box::new(move || fs::rename(&from, &to).unwrap())));
        let report = a.sync();
        assert!(data.lock().unwrap().at_request.is_none());
        assert_eq!((report.sent, report.problems), (vec![], vec![Problem { file: "a.vcf".into(), reason: ProblemReason::ChangedMeanwhile }]));
        ["c.vcf", "d.vcf", "e.vcf"].iter().for_each(|name| fs::remove_file(a.file(name)).unwrap());
        let Err(Error::ManyRemovals { side, .. }) = a.sync_with(Answer::None) else { panic!("no question") };
        a.sync_with(if restore { Answer::Restore { side } } else { Answer::Remove { side } }).unwrap();
        a.sync();
        assert_eq!(a.sync(), nothing());
        let want: Vec<String> = (if restore { &["a", "b", "c", "d", "e", "f"][..] } else { &["b", "f"] }).iter().map(|name| card(None, name)).collect();
        assert_eq!(both_sides(&a, &data), (sorted(want.clone()), sorted(want)), "restore {restore}");
    }
}

// Found by the review of 3828d0a to 653e311.

fn hidden(a: &Computer) -> Vec<String> {
    fs::read_dir(a.folder()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).filter(|n| n.starts_with(".hewn-sync") && n != ".hewn-sync").collect()
}

/// A server that names one item twice in an answer: what is in the folder
/// must be what the state says, or the next sync takes the other version for
/// an edit made here and sends it over the item.
#[test]
fn u1_an_item_given_twice_in_one_answer() {
    let (data, a, _) = start(1);
    data.lock().unwrap().twice = Some(("e0.ics".into(), event("e0", "another"), 1));
    a.sync();
    println!("{:?}", a.files());
    println!("left behind: {:?}", hidden(&a));
    data.lock().unwrap().twice = None;
    let second = a.sync();
    let there = data.lock().unwrap().items["e0.ics"].1.clone();
    assert_eq!(there, event("e0", "first"), "nobody edited anything, and the server's version was written over: {second:?}");
    assert_eq!(second, nothing());
}

/// The same contents both times: no wrong version, but nothing left either.
#[test]
fn u1_an_item_given_twice_leaves_no_file_behind() {
    let (data, a, _) = start(1);
    data.lock().unwrap().twice = Some(("e0.ics".into(), event("e0", "first"), 1));
    a.sync();
    assert_eq!(hidden(&a), Vec::<String>::new());
}

/// How many files a server can have made and opened at once by naming one
/// item again and again. Not a limit of the test's: only what is printed.
#[test]
fn u2_an_item_given_very_often_in_one_answer() {
    let (data, a, _) = start(1);
    data.lock().unwrap().twice = Some(("e0.ics".into(), event("e0", "first"), 20_000));
    let begun = std::time::Instant::now();
    let report = a.sync();
    println!("{:?}, {} received, {} left behind", begun.elapsed(), report.received.len(), hidden(&a).len());
    assert_eq!(hidden(&a), Vec::<String>::new());
    assert_eq!(a.text("e0.ics"), event("e0", "first"));
}

/// Two items that can never be taken: a run that changes nothing writes
/// nothing to the folder, says the README.
#[test]
fn u3_items_that_are_left_out_are_not_written_each_time() {
    let (data, a, _) = start(3);
    a.sync();
    { let mut d = data.lock().unwrap(); d.put("half1.ics", "BEGIN:VCALENDAR"); d.put("half2.ics", "BEGIN:VCALENDAR\r\nX:2"); }
    a.sync();
    let changed = || fs::metadata(a.folder()).unwrap().modified().unwrap();
    let before = changed();
    std::thread::sleep(std::time::Duration::from_millis(50));
    let report = a.sync();
    assert_eq!((report.received.len(), report.problems.len()), (0, 2));
    assert_eq!(changed(), before, "files were made in the folder and removed again");
}

/// The disk with the folder takes no more writing, the one with the state
/// does. What `status` says is all a program shows: it has to say so.
#[test]
fn u4_a_disk_that_takes_no_writing_is_said() {
    let (data, a, address) = start(3);
    a.sync();
    data.lock().unwrap().put("e0.ics", &event("e0", "changed"));
    let mut s = std::process::Command::new("strace");
    s.args(["-f", "-qq", "-o", "/dev/null", "-e", "trace=pwrite64", "-e", "inject=pwrite64:error=ENOSPC:when=1+"]);
    s.arg(std::env::current_exe().unwrap()).args(["--exact", "r3_child", "--nocapture"]);
    s.env("R3_BASE", &a.base).env("R3_ADDRESS", &address).env("R3_DO", "sync");
    let out = String::from_utf8_lossy(&s.output().unwrap().stdout).into_owned();
    println!("{}", out.lines().find(|l| l.contains("child: ")).unwrap());
    assert_eq!(a.status().last_error.map(|e| e.code).as_deref(), Some("disk"));
}

/// A file is missing, but the disk takes no writing: it may be gone, and a FAT
/// disk that is gone looks empty. So nothing is removed on the server.
#[test]
fn u5_missing_on_a_disk_that_does_not_answer() {
    for (call, error) in [("pwrite64", "EIO"), ("fsync", "EREMOTEIO")] {
        let (data, a, address) = start(6);
        a.sync();
        a.sync();
        fs::remove_file(a.file("e0.ics")).unwrap();
        let mut s = std::process::Command::new("strace");
        s.args(["-f", "-qq", "-o", "/dev/null", "-P"]).arg(a.file(".hewn-sync")).args(["-e", &format!("trace={call}"), "-e", &format!("inject={call}:error={error}")]);
        s.arg(std::env::current_exe().unwrap()).args(["--exact", "r3_child", "--nocapture"]);
        s.env("R3_BASE", &a.base).env("R3_ADDRESS", &address).env("R3_DO", "sync");
        let out = String::from_utf8_lossy(&s.output().unwrap().stdout).into_owned();
        let said = out.lines().find(|l| l.contains("child: ")).unwrap();
        assert!(said.contains("Err"), "{call} {error}: {said}");
        assert!(data.lock().unwrap().items.contains_key("e0.ics"), "{call} {error}: {said}");
        // The disk is well again: now it was removed here.
        a.sync();
        assert!(!data.lock().unwrap().items.contains_key("e0.ics"));
    }
}

/// Built without files: a state of such a folder is refused, and nothing in the
/// folder or beside the state is touched.
#[cfg(not(feature = "files"))]
#[test]
fn a_folder_of_files_is_not_ours() {
    let base = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("no-files-{}", std::process::id()));
    let (folder, state) = (base.join("folder"), base.join("state"));
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("a.ics"), "somebody's").unwrap();
    let text = "{\"is\":0,\"root\":\"x\",\"version\":1,\"what\":\"hewn-sync files\"}\n";
    fs::write(&state, text).unwrap();
    assert!(matches!(status(&state), Err(Error::State(_))));
    assert!(matches!(stop_syncing(&folder, &state, false), Err(Error::State(_))));
    assert_eq!((fs::read_to_string(folder.join("a.ics")).unwrap(), fs::read_to_string(&state).unwrap()), ("somebody's".into(), text.into()));
    fs::remove_dir_all(&base).unwrap();
}

// Found by the review before the library goes into Hewn (2026-12-25).

fn stopped_between(a: &Computer, file: &str) -> PathBuf {
    use sha2::Digest;
    let hash = json(a)["items"][file]["sha256"].as_str().unwrap().to_owned();
    let name: String = sha2::Sha256::digest(file).iter().take(8).map(|b| format!("{b:02x}")).collect();
    let hidden = a.file(&format!(".hewn-sync-{hash}-{name}-0.tmp"));
    fs::rename(a.file(file), &hidden).unwrap();
    hidden
}

fn may(folder: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(folder, fs::Permissions::from_mode(mode)).unwrap();
}

/// Any file beside the groups, as file managers leave them.
#[test]
fn v1_a_stray_file_beside_the_conflicts() {
    let (data, a, _) = start(3);
    a.sync();
    a.write("e0.ics", &event("e0", "mine"));
    data.lock().unwrap().put("e0.ics", &event("e0", "theirs"));
    a.sync();
    let conflict = conflicts(&a.state()).unwrap().remove(0);
    fs::write(a.base.join("state/calendar.json.conflicts/.directory"), "[Dolphin]").unwrap();
    println!("conflicts: {:?}", conflicts(&a.state()).map(|c| c.len()));
    println!("settle: {:?}", settle(&a.folder(), &a.state(), &conflict, Settle::Mine));
    assert_eq!(conflicts(&a.state()).map(|c| c.len()).unwrap_or(99), 0, "settled, so none is left");
}

/// A hidden file of a file manager's within a group.
#[test]
fn v1_a_hidden_file_is_no_conflict() {
    let (data, a, _) = start(3);
    a.sync();
    a.write("e0.ics", &event("e0", "mine"));
    data.lock().unwrap().put("e0.ics", &event("e0", "theirs"));
    data.lock().unwrap().delete("e1.ics");
    a.sync();
    let group = conflicts(&a.state()).unwrap()[0].copy.parent().unwrap().to_owned();
    fs::write(group.join(".directory"), "[Dolphin]").unwrap();
    let group = removed_files(&a.state()).unwrap()[0].copy.parent().unwrap().to_owned();
    fs::write(group.join(".directory"), "[Dolphin]").unwrap();
    let names = |all: Vec<Conflict>| all.into_iter().map(|c| c.file).collect::<Vec<_>>();
    let removed: Vec<String> = removed_files(&a.state()).unwrap().into_iter().map(|c| c.file).collect();
    assert_eq!((names(conflicts(&a.state()).unwrap()), removed), (vec!["e0.ics".to_owned()], vec!["e1.ics".to_owned()]));
}

/// Cut off between moving a file out and the new one in, and then the file
/// cannot be put back. It is not removed here: its contents are there.
#[test]
fn v2_a_file_that_cannot_be_put_back_is_not_removed_there() {
    let (data, a, _) = start(6);
    a.sync();
    a.sync();
    let hidden = stopped_between(&a, "e1.ics");
    may(&a.folder(), 0o555);
    let first = a.sync_with(Answer::None);
    println!("first: {first:?}");
    may(&a.folder(), 0o755);
    println!("hidden still there: {}, on the server: {:?}", hidden.exists(), on_the_server(&data).keys());
    let second = a.sync_with(Answer::None);
    println!("second: {second:?}\nhere: {:?}, there: {:?}, replaced: {}", a.files().keys(), on_the_server(&data).keys(), replaced(&a).len());
    assert_eq!(data.lock().unwrap().items.len(), 6, "removed on the server, and nobody removed it");
}

/// The same with a program that is really stopped, on a disk that cannot
/// exchange two files, while a conflict is settled.
#[test]
fn v2_settling_is_cut_off_and_the_folder_cannot_be_written() {
    let (data, a, address) = start(6);
    a.sync();
    a.write("e1.ics", &event("e1", "mine"));
    data.lock().unwrap().put("e1.ics", &event("e1", "theirs"));
    a.sync();
    let mut stopped = false;
    for n in 1..8 {
        let killed = r3_killed(&a, &address, "mine", "linkat", n, false) || r3_killed(&a, &address, "mine", "link", n, false);
        println!("{n}: killed {killed}, hidden {:?}, e1 there {}", hidden(&a), a.file("e1.ics").exists());
        if !a.file("e1.ics").exists() { stopped = true; break; }
        if !killed { break; }
    }
    assert!(stopped, "not reached");
    may(&a.folder(), 0o555);
    println!("first: {:?}", a.sync_with(Answer::None));
    may(&a.folder(), 0o755);
    println!("there: {:?}", on_the_server(&data).keys());
    println!("second: {:?}", a.sync_with(Answer::None));
    assert!(on_the_server(&data).contains_key("e1"), "removed on the server for everybody");
}

/// "A run that changes nothing writes nothing to the folder."
#[test]
fn v3_two_edits_that_are_never_kept() {
    let (data, a, _) = start(3);
    a.sync();
    data.lock().unwrap().swallows = true;
    for n in 0..2 { a.write(&format!("e{n}.ics"), &event(&format!("e{n}"), "mine")); }
    a.sync();
    a.sync();
    let changed = || fs::metadata(a.folder()).unwrap().modified().unwrap();
    let before = changed();
    std::thread::sleep(std::time::Duration::from_millis(50));
    let report = a.sync();
    println!("{report:?}");
    assert_eq!(changed(), before, "files were made in the folder and removed again");
}

/// `max_sync`: "most bytes one sync may get".
#[test]
fn v4_items_that_are_too_large_count_too() {
    let data = Shared::default();
    let big = event("x", &"x".repeat(100_000));
    for i in 0..60 { data.lock().unwrap().put(&format!("e{i:02}.ics"), &big); }
    let address = serve(&data);
    let a = Computer::with(&address, Options { max_item: 50_000, max_sync: 200_000, ..Options::default() });
    for _ in 0..2 {
        let before = data.lock().unwrap().requests;
        let result = a.sync_with(Answer::None);
        println!("{:?}, {} requests", result.as_ref().map(|r| r.problems.len()), data.lock().unwrap().requests - before);
    }
    assert!(data.lock().unwrap().requests < 20);
}

/// An account carried over: `v5_before` is run with the library of before
/// (its `src`, this file), `v5_after` with this one, on the same folder.
fn carried_over(new: bool) -> (Shared, Computer, PathBuf) {
    let base = PathBuf::from(std::env::var("V5_BASE").expect("V5_BASE: a folder that stays between the two runs"));
    if new { let _ = fs::remove_dir_all(&base); fs::create_dir_all(base.join("folder")).unwrap(); }
    let data = Shared::default();
    let listener = TcpListener::bind("127.0.0.1:18931").unwrap();
    let served = data.clone();
    std::thread::spawn(move || for stream in listener.incoming().flatten() { one(stream, &mut served.lock().unwrap()); });
    let mut a = Computer::new("http://127.0.0.1:18931/");
    let _ = fs::remove_dir_all(&a.base);
    a.base = base.clone();
    (data, a, base.join("server.json"))
}

#[test]
#[ignore = "run with the library of before"]
fn v5_before() {
    let (data, a, kept) = carried_over(true);
    for i in 0..20 { data.lock().unwrap().put(&format!("e{i}.ics"), &event(&format!("e{i}"), "first")); }
    data.lock().unwrap().put("Größe & co.ics", &event("odd", "odd name"));
    a.sync();
    // Taken and not kept.
    data.lock().unwrap().swallows = true;
    a.write("unseen.ics", &event("unseen", "unseen mine"));
    a.sync();
    data.lock().unwrap().swallows = false;
    a.write("e4.ics", &event("e4", "conflict mine"));
    { let mut d = data.lock().unwrap(); d.put("e4.ics", &event("e4", "conflict theirs")); d.delete("e2.ics"); d.put("e0.ics", &event("e0", "second")); }
    a.sync();
    fs::rename(a.file("e6.ics"), a.file("Lunch.ics")).unwrap();
    a.write("e1.ics", &event("e1", "edit mine"));
    // Broken there, so an edit waits.
    data.lock().unwrap().poison = Some("e3.ics".into());
    a.write("e3.ics", &event("e3", "waits mine"));
    a.sync();
    data.lock().unwrap().poison = None;
    for i in 9..19 { fs::remove_file(a.file(&format!("e{i}.ics"))).unwrap(); }
    println!("{:?}", a.sync_with(Answer::None));
    // Cut off on a disk that cannot exchange: named by the new contents then.
    use sha2::Digest;
    let mark: String = sha2::Sha256::digest("e5.ics").iter().take(8).map(|b| format!("{b:02x}")).collect();
    fs::rename(a.file("e5.ics"), a.file(&format!(".hewn-sync-{}-{mark}-0.tmp", "ab".repeat(32)))).unwrap();
    a.write(".hewn-sync.part", "half");
    println!("{:?}\n{:?} {:?} {}", a.status(), a.copies().len(), a.removed().len(), replaced(&a).len());
    println!("{}", fs::read_to_string(a.state()).unwrap());
    let d = data.lock().unwrap();
    fs::write(kept, serde_json::json!({ "items": d.items, "log": d.log, "count": d.count, "status": format!("{:?} {:?} {:?} {:?}", a.status(), a.copies(), a.removed(), replaced(&a)) }).to_string()).unwrap();
    std::mem::forget(a);
}

#[test]
#[ignore = "run after v5_before"]
fn v5_after() {
    let (data, a, kept) = carried_over(false);
    let json: serde_json::Value = serde_json::from_slice(&fs::read(kept).unwrap()).unwrap();
    {
        let mut d = data.lock().unwrap();
        d.count = json["count"].as_u64().unwrap();
        d.items = json["items"].as_object().unwrap().iter().map(|(n, i)| (n.clone(), (i[0].as_u64().unwrap(), i[1].as_str().unwrap().to_owned()))).collect();
        d.log = json["log"].as_array().unwrap().iter().map(|l| (l[0].as_u64().unwrap(), l[1].as_str().unwrap().to_owned())).collect();
    }
    assert_eq!(format!("{:?} {:?} {:?} {:?}", a.status(), a.copies(), a.removed(), replaced(&a)), json["status"].as_str().unwrap());
    let asked = a.sync_with(Answer::None);
    println!("{asked:?}");
    assert_eq!(asked, Err(Error::ManyRemovals { side: SERVER, removed: 10, total: 21 }));
    println!("{:?}", a.sync_with(Answer::Remove { side: SERVER }));
    for _ in 0..3 { println!("{:?}", a.sync_with(Answer::None)); }
    assert_eq!(a.sync(), nothing());
    let (mine, theirs) = both_sides(&a, &data);
    assert_eq!(mine, theirs);
    println!("{} here; copies {:?}", mine.len(), a.copies().len());
    for text in ["edit mine", "unseen mine", "waits mine", "conflict theirs", "second", "odd name", "UID:e5\r"] { assert!(theirs.iter().any(|t| t.contains(text)), "{text}"); }
    assert!(a.copies().iter().any(|t| t.contains("conflict mine")) && a.removed().iter().any(|t| t.contains("UID:e2\r")));
    assert_eq!(hidden(&a), Vec::<String>::new());
}

/// Lets one call after the other fail, or stops the program there, in a sync
/// with something of everything to do; then three quiet ones. As `r3_…`, for
/// calls that are new here, and with all failing from one on.
fn v6(what: &str, exchange: bool, from_here_on: bool) {
    let syscall = what.split(':').next().unwrap();
    let (mut bad, mut hits) = (Vec::new(), 0);
    for n in 1..2000 {
        let (data, a, address) = r3_prepare();
        let mut s = std::process::Command::new("strace");
        s.args(["-f", "-qq", "-o"]).arg(a.base.join("trace")).args(["-e", &format!("trace={syscall},renameat2")]);
        if !exchange { s.args(["-e", "inject=renameat2:error=EINVAL"]); }
        s.args(["-e", &format!("inject={what}:when={n}{}", if from_here_on { "+" } else { "" })]);
        s.arg(std::env::current_exe().unwrap()).args(["--exact", "r3_child", "--nocapture"]);
        s.env("R3_BASE", &a.base).env("R3_ADDRESS", &address).env("R3_DO", "sync");
        let out = String::from_utf8_lossy(&s.output().unwrap().stdout).into_owned();
        let trace = String::from_utf8_lossy(&fs::read(a.base.join("trace")).unwrap_or_default()).into_owned();
        let hit = trace.lines().find(|l| l.contains("INJECTED") && l.contains(&format!("{syscall}("))).unwrap_or_default().replace(a.base.to_str().unwrap(), "");
        let done = out.lines().find(|l| l.contains("child: ")).unwrap_or("none").to_owned();
        let killed = what.contains("KILL") && done == "none";
        if hit.is_empty() && !killed { println!("{what} exchange {exchange}: {n} calls"); break; }
        hits += 1;
        let at = format!("{n} {hit} => {}", done.chars().take(200).collect::<String>());
        let mut last = None;
        for _ in 0..3 {
            let r = a.sync_with(Answer::None);
            if let Err(e) = &r { bad.push(format!("{at}: {e:?}")); }
            last = r.ok();
        }
        let there: Vec<String> = data.lock().unwrap().items.values().map(|i| i.1.clone()).collect();
        let has = |all: &[String], t: &str| all.iter().any(|x| x.contains(t));
        let (copies, removed) = (a.copies(), a.removed());
        for t in ["edit mine", "new mine", "dinner mine", "wins mine", "SUMMARY:theirs", "new theirs", "conflict theirs", "unseen theirs"] {
            if !has(&there, t) { bad.push(format!("{at}: not on server: {t}")); }
        }
        for t in ["conflict mine", "unseen mine"] {
            if !has(&copies, t) && !has(&removed, t) && !has(&there, t) { bad.push(format!("{at}: lost: {t}")); }
        }
        if !has(&removed, "UID:e2\r") { bad.push(format!("{at}: removed file of e2 not kept")); }
        if there.len() != 15 { bad.push(format!("{at}: {} items on the server", there.len())); }
        if copies.len() > 2 { bad.push(format!("{at}: {} copies", copies.len())); }
        if sorted(a.files().into_values().collect()) != sorted(there) { bad.push(format!("{at}: the sides differ")); }
        if !hidden(&a).is_empty() { bad.push(format!("{at}: left {:?}", hidden(&a))); }
        if last != Some(nothing()) { bad.push(format!("{at}: not quiet: {last:?}")); }
    }
    println!("{what}: {hits} times");
    bad.iter().for_each(|b| println!("BAD {what} {b}"));
    assert!(bad.is_empty());
}

macro_rules! v6 { ($($name:ident $what:literal $exchange:literal $on:literal)*) => { $(#[test] #[ignore = "takes minutes and needs strace"] fn $name() { v6($what, $exchange, $on); })* } }
v6! {
    v6_open_too_many "openat:error=EMFILE" true false
    v6_open_too_many_on "openat:error=EMFILE" true true
    v6_open_denied "openat:error=EACCES" false false
    v6_list "getdents64:error=EIO" true false
    v6_list_on "getdents64:error=EIO" true true
    v6_pwrite "pwrite64:error=EIO" true false
    v6_pwrite_on "pwrite64:error=EROFS" true true
    v6_fsync_on "fsync:error=EIO" true true
    v6_fsync_on_no_exchange "fsync:error=EREMOTEIO" false true
    v6_write_on "write:error=ENOSPC" true true
    v6_read "read:error=EIO" true false
    v6_link "linkat:error=EPERM" false false
    v6_link_on "linkat:error=EPERM" false true
    v6_rename_busy "rename:error=EBUSY" false false
    v6_rename2_busy "renameat2:error=EBUSY" true false
    v6_unlink "unlink:error=EACCES" false false
    v6_kill_open "openat:signal=KILL" true false
    v6_kill_advice "fadvise64:signal=KILL" true false
    v6_kill_link "linkat:signal=KILL" false false
    v6_kill_write "write:signal=KILL" true false
    v6_kill_rename "rename:signal=KILL" false false
    v6_kill_rename2 "renameat2:signal=KILL" true false
    v6_kill_unlink "unlink:signal=KILL" false false
    v6_kill_fsync "fsync:signal=KILL" true false
    v6_kill_send "sendto:signal=KILL" true false
    v6_kill_receive "recvfrom:signal=KILL" true false
}

/// As above; what lies under the hidden name cannot be read just now.
#[test]
fn v2_a_file_on_its_way_that_cannot_be_read() {
    let (data, a, _) = start(6);
    a.sync();
    a.sync();
    let hidden = stopped_between(&a, "e1.ics");
    may(&hidden, 0o000);
    println!("first: {:?}", a.sync_with(Answer::None));
    may(&hidden, 0o644);
    println!("second: {:?}", a.sync_with(Answer::None));
    assert_eq!(data.lock().unwrap().items.len(), 6, "removed on the server, and nobody removed it");
}

// Proofs of the reading of 69ecf70..c2f4e82 (2026-12-25).

/// A batch larger than `max_sync`: does it ever come to an end?
#[test]
fn w1_a_limit_smaller_than_a_batch() {
    let data = Shared::default();
    for i in 0..45 { data.lock().unwrap().put(&format!("e{i:02}.ics"), &event(&format!("e{i:02}"), &"x".repeat(10_000))); }
    let address = serve(&data);
    let a = Computer::with(&address, Options { max_sync: 200_000, ..Options::default() });
    for n in 0..8 {
        let r = a.sync_with(Answer::None);
        println!("{n}: {:?}, {} files here", r.map(|r| r.received.len()), a.files().len());
    }
    assert_eq!(a.files().len(), 45);
}

/// The file cannot be read under its hidden name, and the person (or a
/// program) writes the entry anew under another name.
#[test]
fn w2_written_anew_under_another_name() {
    for one_uid in [false, true] {
        let (data, a, _) = start(6);
        a.sync();
        a.sync();
        data.lock().unwrap().one_uid = one_uid;
        let hidden_file = stopped_between(&a, "e1.ics");
        may(&hidden_file, 0o000);
        println!("missing: {:?}", a.sync_with(Answer::None));
        a.write("again.ics", &event("e1", "written anew"));
        println!("anew: {:?}", a.sync_with(Answer::None));
        may(&hidden_file, 0o644);
        for _ in 0..3 { println!("then: {:?}", a.sync_with(Answer::None)); }
        println!("here {:?}\nthere {:?}", a.files().keys(), data.lock().unwrap().items.keys());
        let n = data.lock().unwrap().items.values().filter(|i| i.1.contains("UID:e1\r")).count();
        println!("one_uid {one_uid}: {n} with this UID on the server");
        if !one_uid { assert_eq!(n, 1, "doubled"); }
    }
}

/// Stuck in every way, with everything that can happen to the item
/// meanwhile, on one side or on both; then it can be put back.
#[test]
fn w3_stuck_and_what_happens_meanwhile() {
    let mut bad = Vec::new();
    for way in ["folder", "file"] {
        for there in ["", "edit", "delete", "rename", "uid", "nouid", "swap", "omits", "poison", "restore"] {
            for here in ["", "anew", "others"] {
                if way == "folder" && !here.is_empty() { continue; }
                for no_tokens in [false, true] {
                    let at = format!("{way} there:{there} here:{here} no_tokens:{no_tokens}");
                    let (data, a, _) = start(9);
                    data.lock().unwrap().no_tokens = no_tokens;
                    a.sync();
                    a.sync();
                    let hidden_file = stopped_between(&a, "e1.ics");
                    let (what, mode, back) = if way == "file" { (hidden_file.clone(), 0o000, 0o644) } else { (a.folder(), 0o555, 0o755) };
                    match here {
                        "anew" => a.write("e1.ics", &event("e1", "edit mine")),
                        "others" => { a.write("e2.ics", &event("e2", "edit mine")); fs::remove_file(a.file("e3.ics")).unwrap(); a.write("n.ics", &event("n", "new mine")); }
                        _ => {}
                    }
                    may(&what, mode);
                    {
                        let mut d = data.lock().unwrap();
                        match there {
                            "edit" => d.put("e1.ics", &event("e1", "theirs")),
                            "delete" => d.delete("e1.ics"),
                            "rename" => { let t = d.items["e1.ics"].1.clone(); d.delete("e1.ics"); d.put("other.ics", &t); }
                            "uid" => d.put("e1.ics", &event("quite-another", "theirs")),
                            "nouid" => { let t = event("e1", "theirs").replace("UID:e1\r\n", ""); d.put("e1.ics", &t); }
                            "swap" => { let (x, y) = (d.items["e1.ics"].1.clone(), d.items["e4.ics"].1.clone()); d.put("e1.ics", &y); d.put("e4.ics", &x); }
                            "omits" => { d.put("e1.ics", &event("e1", "theirs")); d.omits = vec!["e1.ics".into()]; }
                            "poison" => { d.put("e1.ics", &event("e1", "theirs")); d.poison = Some("e1.ics".into()); }
                            "restore" => { let t = event("e1", "first"); d.put("e1.ics", &t); }
                            _ => {}
                        }
                    }
                    for n in 0..3 {
                        let r = a.sync_with(Answer::None);
                        match r {
                            Ok(r) => {
                                if r.removed_there.iter().any(|f| f == "e1.ics") { bad.push(format!("{at} {n}: removed there {r:?}")); }
                                if here != "anew" && !r.problems.iter().any(|p| p.file == "e1.ics" && p.reason.code() == "disk") { bad.push(format!("{at} {n}: not told {r:?}")); }
                            }
                            Err(e) => bad.push(format!("{at} {n}: {e:?}")),
                        }
                    }
                    { let mut d = data.lock().unwrap(); d.omits.clear(); d.poison = None; }
                    if what.exists() { may(&what, back); }
                    let mut last = None;
                    for _ in 0..4 { last = Some(a.sync_with(Answer::None)); }
                    if last != Some(Ok(nothing())) { bad.push(format!("{at}: not quiet {last:?}")); }
                    let on: Vec<String> = data.lock().unwrap().items.values().map(|i| i.1.clone()).collect();
                    if sorted(on.clone()) != sorted(a.files().into_values().collect()) { bad.push(format!("{at}: sides differ {:?} {:?}", a.files().keys(), data.lock().unwrap().items.keys())); }
                    let has = |t: &str| on.iter().any(|x| x.contains(t));
                    let mut want = vec![];
                    if ["edit", "uid", "nouid", "omits", "poison"].contains(&there) { want.push("SUMMARY:theirs"); }
                    if !here.is_empty() { want.push("edit mine"); }
                    if here == "others" { want.push("new mine"); }
                    for t in want { if !has(t) && !a.copies().iter().any(|x| x.contains(t)) { bad.push(format!("{at}: lost {t}")); } }
                    // With another UID and an edit under the old one there are two items.
                    let count = 9 - usize::from(there == "delete" && here != "anew") + usize::from(there == "uid" && here == "anew");
                    if on.len() != count { bad.push(format!("{at}: {} on the server, {count} wanted: {:?}", on.len(), data.lock().unwrap().items.keys())); }
                    if !hidden(&a).is_empty() { bad.push(format!("{at}: left {:?}", hidden(&a))); }
                }
            }
        }
    }
    bad.iter().for_each(|b| println!("BAD {b}"));
    assert!(bad.is_empty(), "{} bad", bad.len());
}

/// Two hidden files at once: one stands for a missing file, the other holds
/// an edit of a file that is in its place and cannot be put to the conflicts.
#[test]
fn w4_the_second_trouble_is_told_too() {
    let (_data, a, _) = start(6);
    a.sync();
    a.sync();
    let first = stopped_between(&a, "e1.ics");
    let second = stopped_between(&a, "e2.ics");
    fs::write(&second, event("e2", "an edit nobody has")).unwrap();
    a.write("e2.ics", &event("e2", "first"));
    may(&first, 0o000);
    may(&second, 0o000);
    let r = a.sync_with(Answer::None).unwrap();
    println!("{r:?}");
    assert_eq!(r.problems.len(), 2, "one is not told");
}

/// The disk has a bad spot in the hidden file, for good.
#[test]
fn w5_a_bad_spot_or_a_failing_rename() {
    let mut bad = Vec::new();
    for (syscall, error) in [("read", "EIO"), ("openat", "EIO"), ("renameat2", "EBUSY"), ("renameat2", "EIO"), ("renameat2", "EROFS"), ("renameat2", "ENOSPC"), ("statx", "EACCES"), ("statx", "EIO")] {
        let (data, a, address) = start(6);
        a.sync();
        a.sync();
        let hidden_file = stopped_between(&a, "e1.ics");
        a.write("e2.ics", &event("e2", "edit mine"));
        data.lock().unwrap().put("e3.ics", &event("e3", "theirs"));
        let mut s = std::process::Command::new("strace");
        s.args(["-f", "-qq", "-o"]).arg(a.base.join("trace")).arg("-P").arg(&hidden_file).args(["-e", &format!("trace={syscall}"), "-e", &format!("inject={syscall}:error={error}")]);
        s.arg(std::env::current_exe().unwrap()).args(["--exact", "r3_child", "--nocapture"]);
        s.env("R3_BASE", &a.base).env("R3_ADDRESS", &address).env("R3_DO", "sync");
        for n in 0..2 {
            let out = String::from_utf8_lossy(&s.output().unwrap().stdout).into_owned();
            let hits = String::from_utf8_lossy(&fs::read(a.base.join("trace")).unwrap()).matches("INJECTED").count();
            println!("{syscall} {error} {n}: {hits} hits, {}", out.lines().find(|l| l.contains("child: ")).unwrap_or("none"));
            if error != "EROFS" && error != "ENOSPC" && (syscall, error) != ("renameat2", "EIO") && !out.contains("child: Ok") { bad.push(format!("{syscall} {error}: one file stops all")); }
            // A full or read-only disk ends the run.
            if ["EROFS", "ENOSPC"].contains(&error) && !out.contains("child: Err") { bad.push(format!("{syscall} {error}: goes on")); }
            if hits == 0 { bad.push(format!("{syscall} {error}: not hit")); }
        }
        if data.lock().unwrap().items.len() != 6 { bad.push(format!("{syscall} {error}: removed there")); }
        println!("   the edit there: {}, theirs here: {}, e1 here: {}", on_the_server(&data).values().any(|t| t.contains("edit mine")), a.files().values().any(|t| t.contains("theirs")), a.file("e1.ics").exists());
        a.sync(); a.sync();
        if a.sync() != nothing() || !a.file("e1.ics").exists() || !hidden(&a).is_empty() { bad.push(format!("{syscall} {error}: not right in the end")); }
    }
    assert!(bad.is_empty(), "{bad:?}");
}

/// `v6`, beginning with a hidden file that cannot be put right.
#[test]
#[ignore = "takes minutes and needs strace"]
fn w6_stopped_while_one_is_stuck() {
    let mut bad = Vec::new();
    for (what, exchange) in [("renameat2:signal=KILL", true), ("rename:signal=KILL", false), ("linkat:signal=KILL", false), ("unlink:signal=KILL", false), ("fsync:signal=KILL", true), ("sendto:signal=KILL", true)] {
        let mut hits = 0;
        for n in 1..400 {
            let (data, a, address) = r3_prepare();
            let hidden_file = stopped_between(&a, "e8.ics");
            may(&hidden_file, 0o000);
            let syscall = what.split(':').next().unwrap();
            let mut s = std::process::Command::new("strace");
            s.args(["-f", "-qq", "-o", "/dev/null", "-e", &format!("trace={syscall},renameat2")]);
            if !exchange { s.args(["-e", "inject=renameat2:error=EINVAL"]); }
            s.args(["-e", &format!("inject={what}:when={n}")]);
            s.arg(std::env::current_exe().unwrap()).args(["--exact", "r3_child", "--nocapture"]);
            s.env("R3_BASE", &a.base).env("R3_ADDRESS", &address).env("R3_DO", "sync");
            let killed = !String::from_utf8_lossy(&s.output().unwrap().stdout).contains("child: ");
            if !killed { break; }
            hits += 1;
            let at = format!("{what} {n}");
            for _ in 0..2 { if let Err(e) = a.sync_with(Answer::None) { bad.push(format!("{at}: {e:?}")); } }
            if !data.lock().unwrap().items.contains_key("e8.ics") { bad.push(format!("{at}: e8 removed there")); }
            may(&hidden_file, 0o644);
            let mut last = None;
            for _ in 0..3 { last = a.sync_with(Answer::None).ok(); }
            let there: Vec<String> = data.lock().unwrap().items.values().map(|i| i.1.clone()).collect();
            if there.len() != 15 { bad.push(format!("{at}: {} items", there.len())); }
            for t in ["edit mine", "new mine", "dinner mine", "wins mine", "SUMMARY:theirs", "new theirs", "conflict theirs", "unseen theirs"] { if !there.iter().any(|x| x.contains(t)) { bad.push(format!("{at}: lost {t}")); } }
            for t in ["conflict mine", "unseen mine"] { if !a.copies().iter().chain(&a.removed()).chain(&there).any(|x| x.contains(t)) { bad.push(format!("{at}: lost {t}")); } }
            if sorted(a.files().into_values().collect()) != sorted(there) || last != Some(nothing()) || !hidden(&a).is_empty() { bad.push(format!("{at}: not at rest {last:?} {:?}", hidden(&a))); }
        }
        println!("{what}: {hits} kills");
    }
    bad.iter().for_each(|b| println!("BAD {b}"));
    assert!(bad.is_empty());
}
