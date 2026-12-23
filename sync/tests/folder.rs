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
    let mut body = vec![0; header("content-length").map_or(0, |l| l.parse().unwrap())];
    reader.read_exact(&mut body).unwrap();
    let body = String::from_utf8(body).unwrap();
    let mut words = first.split(' ');
    let (method, path) = (words.next().unwrap(), words.next().unwrap());
    let name = decode(path.strip_prefix("/cal/").unwrap());

    let entry = |name: &str, tag: u64, text: Option<&str>| {
        let text = text.map(|t| format!("<c:calendar-data>{}</c:calendar-data>", xml(t))).unwrap_or_default();
        format!("<d:response><d:href>/cal/{}</d:href><d:propstat><d:prop><d:getetag>\"{tag}\"</d:getetag>{text}</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>", encode(name))
    };
    let list = |inner: String| (207, String::new(), format!(r#"<d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">{inner}</d:multistatus>"#));
    let tag = data.items.get(&name).map(|i| format!("\"{}\"", i.0));
    let (status, headers, body) = match method {
        "REPORT" if body.contains("sync-collection") => {
            let token = body.split("<d:sync-token>").nth(1).unwrap().split('<').next().unwrap();
            if data.no_tokens {
                (415, String::new(), String::new())
            } else if token.is_empty() {
                let all: String = data.items.iter().map(|(n, i)| entry(n, i.0, None)).collect();
                list(format!("{all}<d:sync-token>{}</d:sync-token>", data.count))
            } else if token.parse::<u64>().unwrap() < data.forgotten {
                (403, String::new(), "<d:error xmlns:d=\"DAV:\"><d:valid-sync-token/></d:error>".into())
            } else {
                let since = token.parse::<u64>().unwrap();
                let names: std::collections::BTreeSet<_> = data.log.iter().filter(|l| l.0 > since).map(|l| &l.1).collect();
                let all: String = names
                    .into_iter()
                    .map(|n| match data.items.get(n) {
                        Some(i) => entry(n, i.0, None),
                        None => format!("<d:response><d:href>/cal/{}</d:href><d:status>HTTP/1.1 404 Not Found</d:status></d:response>", encode(n)),
                    })
                    .collect();
                list(format!("{all}<d:sync-token>{}</d:sync-token>", data.count))
            }
        }
        "REPORT" => {
            let names = body.split("<d:href>/cal/").skip(1).map(|p| decode(p.split('<').next().unwrap()));
            list(names.filter_map(|n| data.items.get(&n).map(|i| entry(&n, i.0, Some(&i.1)))).collect())
        }
        "PROPFIND" => list(data.items.iter().map(|(n, i)| entry(n, i.0, None)).collect()),
        "PUT" if data.dislikes.as_ref().is_some_and(|d| d.0 == name) => (data.dislikes.as_ref().unwrap().1, String::new(), String::new()),
        "PUT" | "DELETE" if header("if-match").is_some_and(|m| Some(m) != tag) || header("if-none-match").is_some() && tag.is_some() => (412, String::new(), String::new()),
        "PUT" if data.rewrites => {
            data.put(&name, &body.replace("END:VCALENDAR", "X-SERVER:was here\r\nEND:VCALENDAR"));
            (201, String::new(), String::new())
        }
        "PUT" => {
            data.put(&name, &body);
            (201, format!("ETag: \"{}\"\r\n", data.count), String::new())
        }
        "DELETE" => {
            data.delete(&name);
            (204, String::new(), String::new())
        }
        _ => (405, String::new(), String::new()),
    };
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
        fs::read_dir(self.base.join("folder")).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).map(|n| (n.clone(), self.text(&n))).collect()
    }

    fn try_sync(&self, agreed: bool) -> Result<Report> {
        self.sync_with(if agreed { Removals::Agreed(usize::MAX) } else { Removals::Ask })
    }

    fn sync_with(&self, removals: Removals) -> Result<Report> {
        sync_folder(&self.client, &self.collection, &self.base.join("folder"), &self.state(), removals)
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
    let ask = Error::ManyRemovals { side: Side::ThisComputer, removed: 8, total: 8 };
    assert_eq!(a.try_sync(false).unwrap_err(), ask);
    assert_eq!(a.files(), before);

    // The server is well again: as if nothing had been.
    data.lock().unwrap().items = items;
    assert_eq!(a.sync(), nothing());

    // The folder is gone, or empty.
    fs::rename(a.base.join("folder"), a.base.join("away")).unwrap();
    let ask = Error::ManyRemovals { side: Side::Server, removed: 8, total: 8 };
    assert_eq!(a.try_sync(false).unwrap_err(), ask);
    fs::create_dir(a.base.join("folder")).unwrap();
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
    assert_eq!(report.problems, [Problem { file: "huge.ics".into(), reason: ProblemReason::Server(Error::TooLarge) }]);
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
    a.collection.url.push_str("other/");
    assert!(matches!(a.try_sync(false).unwrap_err(), Error::State(_)));
}

#[test]
fn an_open_question_waits_for_its_answer() {
    let (data, a, _) = start(8);
    assert_eq!(a.status(), Status::default());
    a.sync();
    let status = a.status();
    assert_eq!((status.items, status.last_error, status.question), (8, None, None));
    assert!(status.last_success.unwrap().elapsed().unwrap().as_secs() < 60);

    for i in 0..6 {
        data.lock().unwrap().delete(&format!("e{i}.ics"));
    }
    for _ in 0..2 {
        assert!(a.try_sync(false).is_err());
        let status = a.status();
        assert_eq!(status.question, Some(Question { side: Side::ThisComputer, removed: 6, total: 8 }));
        assert_eq!(status.last_error.unwrap().code, "many-removals");
        assert!(status.last_success.is_some());
    }
    // An answer counts for what was asked, not for more.
    data.lock().unwrap().delete("e6.ics");
    assert_eq!(a.sync_with(Removals::Agreed(6)).unwrap_err(), Error::ManyRemovals { side: Side::ThisComputer, removed: 7, total: 8 });
    assert_eq!(a.sync_with(Removals::Restore).unwrap().sent.len(), 7);
    assert_eq!((data.lock().unwrap().items.len(), a.files().len(), a.status().question), (8, 8, None));

    // The other way round: the files are gone here.
    fs::remove_dir_all(a.base.join("folder")).unwrap();
    assert!(a.try_sync(false).is_err());
    assert_eq!(a.status().question, Some(Question { side: Side::Server, removed: 8, total: 8 }));
    assert_eq!(a.sync_with(Removals::Restore).unwrap().received.len(), 8);
    assert_eq!((data.lock().unwrap().items.len(), a.files().len()), (8, 8));
    assert_eq!(a.sync(), nothing());
}

#[test]
fn a_missing_folder_with_one_item_removes_nothing() {
    let (data, a, _) = start(1);
    a.sync();
    fs::remove_dir_all(a.base.join("folder")).unwrap();
    assert!(a.try_sync(false).is_err());
    assert_eq!(data.lock().unwrap().items.len(), 1);
    assert_eq!(a.sync_with(Removals::Restore).unwrap().received.len(), 1);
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

/// Two computers and other apps change things at random, and connections
/// break at random. In the end all agree, and each text ever written was
/// replaced by someone who had seen it or is kept as a copy.
#[test]
fn everyone_agrees_in_the_end() {
    for seed in 1..=20u64 {
        let mut random = seed;
        let mut next = |below: u64| {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            random % below
        };
        let (data, a, address) = start(6);
        let b = Computer::new(&address);
        let computers = [a, b];
        let mut conflicts: Vec<String> = Vec::new();
        let mut unseen: Vec<(usize, String, String)> = Vec::new();
        for step in 0..60 {
            let who = next(2) as usize;
            let name = format!("e{}.ics", next(9));
            let text = event(&name, &format!("step {step}"));
            match next(8) {
                0 | 1 => {
                    computers[who].write(&name, &text);
                    unseen.retain(|(w, n, _)| (*w, n) != (who, &name));
                    unseen.push((who, name, text));
                }
                2 => {
                    let _ = fs::remove_file(computers[who].file(&name));
                    unseen.retain(|(w, n, _)| (*w, n) != (who, &name));
                }
                3 => data.lock().unwrap().put(&name, &text),
                4 => {
                    if data.lock().unwrap().items.contains_key(&name) {
                        data.lock().unwrap().delete(&name);
                    }
                }
                5 => {
                    let count = data.lock().unwrap().count;
                    data.lock().unwrap().forgotten = count;
                }
                _ => {
                    data.lock().unwrap().requests_left = (next(3) == 0).then(|| next(6) as u32);
                    let result = computers[who].try_sync(true);
                    data.lock().unwrap().requests_left = None;
                    // What a sync cut short did send has arrived: whoever
                    // replaces it from now on has seen it.
                    unseen.retain(|u| u.0 != who || data.lock().unwrap().items.get(&u.1).is_none_or(|i| i.1 != u.2));
                    if let Ok(report) = result {
                        conflicts.extend(report.conflicts.iter().map(|c| fs::read_to_string(&c.copy).unwrap()));
                        // Each edit made here is on the server or in a copy.
                        let there = data.lock().unwrap();
                        for (_, name, text) in unseen.iter().filter(|u| u.0 == who) {
                            let copies = fs::read_dir(computers[who].base.join("state/calendar.json.conflicts")).into_iter().flatten().flatten().any(|c| fs::read_to_string(c.path()).unwrap() == *text);
                            assert!(copies || there.items.get(name).is_some_and(|i| i.1 == *text), "seed {seed}: {text} was lost");
                        }
                        drop(there);
                        unseen.retain(|u| u.0 != who);
                    }
                }
            }
        }
        for _ in 0..3 {
            for c in &computers {
                c.try_sync(true).unwrap();
            }
        }
        let there: BTreeMap<_, _> = data.lock().unwrap().items.iter().map(|(n, i)| (n.clone(), i.1.clone())).collect();
        assert_eq!(computers[0].files(), there, "seed {seed}");
        assert_eq!(computers[1].files(), there, "seed {seed}");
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
