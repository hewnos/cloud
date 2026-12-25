// SPDX-License-Identifier: GPL-3.0-or-later
//! Against the real servers of `../testbed`. Start them with
//! `testbed/up.sh`, then run
//! `HEWN_SYNC_TESTBED=1 cargo test --features files --test servers -- --test-threads=1`.
//! Without the variable these tests do nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use hewn_sync::*;

const USER: &str = "anna";
const PASSWORD: &str = "only-for-the-testbed";
const NEXTCLOUD: &str = "http://127.0.0.1:18901";
const RADICALE: &str = "http://127.0.0.1:18902";
/// Apache: no numbers for files, folders whose tags say little, and none
/// for what was just sent.
const WEBDAV: &str = "http://127.0.0.1:18903/dav/";

fn on() -> bool {
    std::env::var_os("HEWN_SYNC_TESTBED").is_some()
}

fn options() -> Options {
    Options { allow_plain_http_to_this_computer: true, ..Options::default() }
}

fn client(address: &str) -> Client {
    Client::new(address, USER, &Secret::new(PASSWORD), options()).unwrap()
}

fn event(uid: &str, title: &str) -> Vec<u8> {
    format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Hewn//Test//EN\r\nBEGIN:VEVENT\r\nUID:{uid}\r\nDTSTAMP:20261222T120000Z\r\nDTSTART:20270105T090000Z\r\nDTEND:20270105T100000Z\r\nSUMMARY:{title}\r\nX-SOMEBODY-ELSES:kept & <as it is>\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n").into_bytes()
}

fn card(uid: &str, name: &str) -> Vec<u8> {
    format!("BEGIN:VCARD\r\nVERSION:3.0\r\nUID:{uid}\r\nFN:{name}\r\nN:{name};;;;\r\nX-SOMEBODY-ELSES:kept\r\nEND:VCARD\r\n").into_bytes()
}

/// Radicale starts with nothing; Nextcloud makes both by itself.
fn make_radicale_collections() {
    for (name, inner) in [
        ("personal", r#"<d:resourcetype><d:collection/><c:calendar/></d:resourcetype><d:displayname>Personal</d:displayname><i:calendar-color>#0082c9ff</i:calendar-color>"#),
        ("contacts", r#"<d:resourcetype><d:collection/><a:addressbook/></d:resourcetype><d:displayname>Contacts</d:displayname>"#),
    ] {
        let body = format!(r#"<d:mkcol xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:a="urn:ietf:params:xml:ns:carddav" xmlns:i="http://apple.com/ns/ical/"><d:set><d:prop>{inner}</d:prop></d:set></d:mkcol>"#);
        let _ = std::process::Command::new("curl").args(["-s", "-o", "/dev/null", "-u", &format!("{USER}:{PASSWORD}"), "-X", "MKCOL", "-d", &body, &format!("{RADICALE}/anna/{name}/")]).status().unwrap();
    }
}

fn of(all: &[Collection], collection_type: CollectionType) -> Collection {
    all.iter().find(|c| c.collection_type == collection_type && !c.read_only).expect("one of each").clone()
}

fn everything(client: &Client, c: &Collection) -> (Vec<Listed>, String) {
    match client.changes(c, None).unwrap() {
        Changes::Everything { items, token, .. } => (items, token.expect("a sync token")),
        other => panic!("{other:?}"),
    }
}

/// Changes since a token. Nextcloud also names the copies in its trash.
fn since(client: &Client, c: &Collection, token: &str) -> (Vec<Listed>, Vec<String>, String) {
    match client.changes(c, Some(token)).unwrap() {
        Changes::Since { mut changed, mut removed, token, .. } => {
            removed.retain(|r| !r.contains("-deleted."));
            let alive = client.still_there(c, &removed).unwrap();
            removed.retain(|r| !alive.iter().any(|a| a.name == *r));
            changed.extend(alive);
            (changed, removed, token)
        }
        other => panic!("{other:?}"),
    }
}

fn round_trip(client: &Client, c: &Collection, name: &str, first: Vec<u8>, second: Vec<u8>) {
    if let Some(old) = everything(client, c).0.iter().find(|i| i.name == name) {
        client.remove(c, name, old.etag.as_deref().unwrap()).unwrap();
    }
    let (_, token) = everything(client, c);

    client.create(c, name, &first).unwrap();
    assert_eq!(client.create(c, name, &first).unwrap_err(), Error::ChangedOnServer);
    let (changed, removed, token) = since(client, c, &token);
    assert_eq!((changed.len(), removed.len()), (1, 0), "{changed:?} {removed:?}");
    assert_eq!(changed[0].name, name);

    let read = client.read(c, &[name.to_owned(), "not-there.ics".to_owned()]).unwrap();
    assert_eq!(read.len(), 1);
    assert_eq!(read[0].etag, changed[0].etag);
    let text = String::from_utf8(read[0].data.clone()).unwrap();
    assert!(text.contains("X-SOMEBODY-ELSES:kept"), "{text}");
    assert!(!text.replace("\r\n", "").contains(['\r', '\n']), "{text:?}");

    let etag = read[0].etag.clone().unwrap();
    client.update(c, name, &etag, &second).unwrap();
    assert_eq!(client.update(c, name, &etag, &first).unwrap_err(), Error::ChangedOnServer);
    assert_eq!(client.remove(c, name, &etag).unwrap_err(), Error::ChangedOnServer);

    let (changed, _, token) = since(client, c, &token);
    client.remove(c, name, changed[0].etag.as_deref().unwrap()).unwrap();
    let (changed, removed, token) = since(client, c, &token);
    assert_eq!((changed, removed), (vec![], vec![name.to_owned()]));
    let (changed, removed, _) = since(client, c, &token);
    assert_eq!((changed, removed), (vec![], vec![]));

    // Removed and made again under the same name: it is there.
    client.create(c, name, &first).unwrap();
    let (changed, _, token) = since(client, c, &token);
    client.remove(c, name, changed[0].etag.as_deref().unwrap()).unwrap();
    client.create(c, name, &second).unwrap();
    let (changed, removed, _) = since(client, c, &token);
    assert_eq!((changed.len(), removed.len()), (1, 0), "{changed:?} {removed:?}");
    client.remove(c, name, changed[0].etag.as_deref().unwrap()).unwrap();

    // A token the server never gave: the whole list, not an error.
    assert!(matches!(client.changes(c, Some("http://sabre.io/ns/sync/999999")).unwrap(), Changes::Everything { .. }));
}

fn both(address: &str) {
    let client = client(address);
    let all = client.collections().unwrap();
    let calendar = of(&all, CollectionType::Calendar);
    assert_eq!(calendar.name, "Personal");
    assert!(calendar.events);
    assert!(calendar.color.is_some());
    // A name with everything that has to be written as %XX.
    round_trip(&client, &calendar, "hewn test ü@&%.ics", event("hewn-test-1", "Dentist"), event("hewn-test-1", "Dentist & coffee"));
    round_trip(&client, &of(&all, CollectionType::AddressBook), "hewn-test-1.vcf", card("hewn-test-1", "Ben Example"), card("hewn-test-1", "Ben B. Example"));
}

#[test]
fn nextcloud() {
    if on() {
        both(NEXTCLOUD);
    }
}

#[test]
fn radicale() {
    if on() {
        make_radicale_collections();
        both(RADICALE);
    }
}

#[test]
fn any_address_a_person_may_copy() {
    if !on() {
        return;
    }
    for path in ["/", "/index.php/apps/calendar/dayGridMonth/now", "/remote.php/dav", "/remote.php/dav/calendars/anna/personal/"] {
        let all = client(&format!("{NEXTCLOUD}{path}")).collections().unwrap();
        assert!(all.iter().any(|c| c.collection_type == CollectionType::AddressBook), "{path}");
    }
}

#[test]
fn a_wrong_password() {
    if !on() {
        return;
    }
    for address in [NEXTCLOUD, RADICALE] {
        let client = Client::new(address, USER, &Secret::new("wrong"), options()).unwrap();
        assert_eq!(client.collections().unwrap_err(), Error::SignInRefused, "{address}");
    }
}

#[test]
fn browser_sign_in_starts_and_waits() {
    if !on() {
        return;
    }
    let sign_in = BrowserSignIn::start(NEXTCLOUD, options()).unwrap();
    assert!(sign_in.page().starts_with(NEXTCLOUD));
    assert!(sign_in.finished().unwrap().is_none());
    assert!(BrowserSignIn::start(RADICALE, options()).is_err());
}

/// An app password from Nextcloud's own command, handed over in the
/// environment, is revoked and then no longer works.
#[test]
fn an_app_password_is_taken_back() {
    let Ok(password) = std::env::var("HEWN_SYNC_APP_PASSWORD") else { return };
    let own = client(NEXTCLOUD);
    assert_eq!(own.revoke_app_password().unwrap_err(), Error::Forbidden);
    let app = Client::new(NEXTCLOUD, USER, &Secret::new(password), options()).unwrap();
    app.collections().unwrap();
    app.revoke_app_password().unwrap();
    assert_eq!(app.collections().unwrap_err(), Error::SignInRefused);
    own.collections().unwrap();
}

/// What a second review said from memory: a file with several contacts is
/// cut to its first one. The library must not send one; this shows what the
/// server would do.
#[test]
fn several_contacts_in_one_file() {
    if !on() {
        return;
    }
    for address in [NEXTCLOUD, RADICALE] {
        let client = client(address);
        let book = of(&client.collections().unwrap(), CollectionType::AddressBook);
        let name = "hewn-several.vcf";
        if let Some(old) = client.still_there(&book, &[name.to_owned()]).unwrap().pop() {
            client.remove(&book, name, &old.etag.unwrap()).unwrap();
        }
        let both = [card("hewn-a", "Anna A"), card("hewn-b", "Ben B")].concat();
        let answer = client.create(&book, name, &both);
        let kept = client.read(&book, &[name.to_owned()]).unwrap().pop().map(|i| String::from_utf8(i.data).unwrap().matches("BEGIN:VCARD").count());
        println!("{address}: {answer:?}, cards kept: {kept:?}");
    }
}

#[test]
fn files_on_nextcloud() {
    if !on() {
        return;
    }
    let client = client(NEXTCLOUD);
    let root = client.files().unwrap();
    assert!(root.ends_with("/remote.php/dav/files/anna/"), "{root}");
    // However the person typed the address.
    assert_eq!(self::client(&format!("{NEXTCLOUD}/apps/files/")).files().unwrap(), root);
    let find = |folder: &str, name: &str| client.folder(folder).unwrap().entries.into_iter().find(|e| e.name == name);
    let base = format!("files {}", std::process::id());
    client.make_folder(&root, &base).unwrap();
    assert_eq!(client.make_folder(&root, &base), Err(Error::ChangedOnServer));
    let folder = format!("{root}{}/", base.replace(' ', "%20"));
    assert_eq!(client.make_folder(&format!("{folder}missing/"), "x"), Err(Error::NotFound));

    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(&base);
    let big: Vec<u8> = (0..30_000_000_u32).map(|n| (n.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
    std::fs::write(&path, &big).unwrap();
    let file = std::fs::File::open(&path).unwrap();
    let size = big.len() as u64;
    let modified = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    let name = "Urlaub & Träume #1 100%.jpg";
    let etag = client.send_file(&folder, name, Only::New, &file, size, Some(modified)).unwrap().0.expect("a tag");
    let entry = find(&folder, name).unwrap();
    assert_eq!((entry.etag.as_ref(), entry.entry_type, entry.modified), (Some(&etag), EntryType::File { size: Some(size) }, Some(modified)));
    assert!(entry.can_write && entry.can_remove && entry.can_move && entry.id.is_some());
    let mut got = Vec::new();
    client.get_file(&folder, &entry, &mut got).unwrap();
    assert!(got == big);

    // Never over what this computer does not know.
    assert_eq!(client.send_file(&folder, name, Only::New, &file, size, None), Err(Error::ChangedOnServer));
    assert_eq!(client.send_file(&folder, name, Only::Version("\"x\""), &file, 5, None), Err(Error::ChangedOnServer));
    assert_eq!(client.send_file(&format!("{folder}missing/"), name, Only::New, &file, 5, None), Err(Error::NotFound));
    let newer = client.send_file(&folder, name, Only::Version(&etag), &file, 5, None).unwrap().0.expect("a tag");
    assert_ne!(newer, etag);
    assert_eq!(client.get_file(&folder, &entry, &mut Vec::new()), Err(Error::ChangedOnServer));

    // A move keeps the number and the tag, and goes over nothing.
    client.make_folder(&folder, "inner").unwrap();
    let inner = format!("{folder}inner/");
    let before = find(&root, &base).unwrap().etag;
    let now = find(&folder, name).unwrap();
    assert_eq!(client.move_entry(&folder, &entry, &inner, "b.jpg"), Err(Error::ChangedOnServer), "an old version");
    client.move_entry(&folder, &now, &inner, "b.jpg").unwrap();
    let moved = find(&inner, "b.jpg").unwrap();
    assert_eq!((&moved.id, &moved.etag), (&entry.id, &Some(newer)));
    client.send_file(&folder, "c.jpg", Only::New, &file, 1, None).unwrap();
    assert_eq!(client.move_entry(&inner, &moved, &folder, "c.jpg"), Err(Error::ChangedOnServer), "over another");
    // A folder's tag changes with what is deep inside it.
    assert_ne!(find(&root, &base).unwrap().etag, before);

    client.move_entry(&folder, &find(&folder, "inner").unwrap(), &folder, "renamed").unwrap();
    let renamed = format!("{folder}renamed/");
    assert_eq!(client.remove_empty_folder(&folder, "renamed"), Err(Error::ChangedOnServer));
    assert_eq!(client.remove_file(&renamed, &Entry { etag: entry.etag, ..moved.clone() }), Err(Error::ChangedOnServer));
    client.remove_file(&renamed, &moved).unwrap();
    client.remove_empty_folder(&folder, "renamed").unwrap();
    client.remove_file(&folder, &find(&folder, "c.jpg").unwrap()).unwrap();
    client.remove_empty_folder(&root, &base).unwrap();
    assert_eq!(client.folder(&folder), Err(Error::NotFound));
    std::fs::remove_file(path).unwrap();
}

/// Everything in a folder but the mark: files with their contents, folders
/// without.
fn walk(top: &Path, path: &str, all: &mut BTreeMap<String, Option<Vec<u8>>>) {
    for entry in fs::read_dir(top.join(path)).unwrap().flatten() {
        let inner = format!("{path}{}", entry.file_name().into_string().unwrap());
        if inner == ".hewn-sync" {
            continue;
        }
        if entry.file_type().unwrap().is_dir() {
            walk(top, &format!("{inner}/"), all);
            all.insert(inner, None);
        } else {
            all.insert(inner, Some(fs::read(entry.path()).unwrap()));
        }
    }
}

/// Two computers and a folder of files on a real Nextcloud.
#[test]
fn a_folder_of_files_on_nextcloud() {
    if !on() {
        return;
    }
    let client = client(NEXTCLOUD);
    let home = client.files().unwrap();
    let name = format!("sync {}", std::process::id());
    client.make_folder(&home, &name).unwrap();
    let remote = format!("{home}{}/", name.replace(' ', "%20"));
    let base = Path::new(env!("CARGO_TARGET_TMPDIR")).join(&name);
    let _ = fs::remove_dir_all(&base);
    let folder = |c: &str| base.join(c).join("folder");
    let state = |c: &str| base.join(c).join("state");
    let sync = |c: &str| {
        let mut answer = Answer::None;
        loop {
            match sync_files(&client, &remote, &folder(c), &state(c), answer) {
                Err(Error::ManyRemovals { side, .. }) => answer = Answer::Remove { side },
                other => return other.unwrap(),
            }
        }
    };
    let all = |c: &str| {
        let mut all = BTreeMap::new();
        walk(&folder(c), "", &mut all);
        all
    };
    let settled = |what: &str| {
        for c in ["a", "b", "a", "b"] {
            sync(c);
        }
        assert_eq!(all("a"), all("b"), "{what}");
        for c in ["a", "b"] {
            assert_eq!(sync(c), Report::default(), "{what}: {c} is not quiet");
        }
    };
    let write = |c: &str, path: &str, contents: &[u8]| {
        let path: PathBuf = folder(c).join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    };
    let big: Vec<u8> = (0..12_000_000_u32).map(|n| (n.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
    for (path, contents) in [("Fotos/Träume & 100% #1?.jpg", &big[..]), ("Fotos/leer", b""), ("Texte/a:b*c.txt", b"1\r\n2\n"), ("Texte/ends.", b"x"), ("Texte/ lead", b"x"), (".config/x/y", b"hidden"), ("日本語/ファイル", b"x"), ("Case", b"1"), ("case", b"2")] {
        write("a", path, contents);
    }
    fs::create_dir_all(folder("a").join("empty/deep")).unwrap();
    let report = sync("a");
    assert_eq!((report.sent.len(), report.problems.as_slice()), (9, &[][..]));
    assert_eq!(sync("b").received.len(), 9);
    assert_eq!(all("a"), all("b"));
    settled("everything new");

    // Nothing changed: one question to the server is enough, and quick.
    let start = std::time::Instant::now();
    sync("a");
    println!("nothing to do: {:?}", start.elapsed());

    write("a", "Texte/ends.", b"mine");
    write("b", "Texte/ends.", b"theirs");
    write("a", "Fotos/leer", b"no more");
    fs::remove_dir_all(folder("b").join(".config")).unwrap();
    fs::remove_file(folder("b").join("Case")).unwrap();
    write("b", "Case/now a folder", b"x");
    fs::remove_dir_all(folder("a").join("empty")).unwrap();
    write("a", "empty", b"now a file");
    settled("changes on both sides");
    assert_eq!(conflicts(&state("a")).unwrap().len() + conflicts(&state("b")).unwrap().len(), 1);
    let now = all("a");
    assert!(now["empty"].as_deref() == Some(b"now a file") && now.contains_key("Case/now a folder") && !now.contains_key(".config"), "{:?}", now.keys());

    // Renamed here: moved there and on the other computer, with no contents
    // sent.
    fs::rename(folder("a").join("Fotos"), folder("a").join("Bilder")).unwrap();
    let moved = vec![("Fotos".to_owned(), "Bilder".to_owned())];
    let report = sync("a");
    assert_eq!((report.moved.clone(), report.sent.len()), (moved.clone(), 0));
    let report = sync("b");
    assert_eq!((report.moved.clone(), report.received.len()), (moved, 0));
    settled("a folder renamed");
    assert_eq!(all("b")["Bilder/Träume & 100% #1?.jpg"].as_deref(), Some(&big[..]));

    // Names Nextcloud refuses stay here, and are said.
    write("a", "back\\slash", b"x");
    write("a", ".htaccess", b"x");
    write("a", "fine", b"x");
    let report = sync("a");
    println!("{:?}", report.problems);
    assert_eq!((report.sent, report.problems.len()), (vec!["fine".to_owned()], 2));
    fs::remove_file(folder("a").join("back\\slash")).unwrap();
    fs::remove_file(folder("a").join(".htaccess")).unwrap();
    settled("without those names");

    for c in ["a", "b"] {
        assert_eq!(stop_syncing(&folder(c), &state(c), false).unwrap(), Vec::<String>::new());
    }
    assert!(client.folder(&remote).unwrap().entries.len() > 4);
    fs::remove_dir_all(&base).unwrap();
}

/// Two computers change files at random. In the end both and the server have
/// the same, and no text that nobody removed is lost.
fn files_at_random(server: &str, seeds: std::ops::Range<u64>, steps: usize) {
    const NAMES: [&str; 5] = ["p", "q q.txt", "Träume #1", "p%20", "-r.."];
    // Pieces of the smallest size Nextcloud takes.
    let client = Client::new(server, USER, &Secret::new(PASSWORD), Options { piece: 5 << 20, ..options() }).unwrap();
    let home = client.files().unwrap();
    for seed in seeds {
        let mut x: u64 = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % n as u64) as usize
        };
        let name = format!("random-{}-{seed}", std::process::id());
        client.make_folder(&home, &name).unwrap();
        let remote = format!("{home}{name}/");
        let base = Path::new(env!("CARGO_TARGET_TMPDIR")).join(&name);
        let _ = fs::remove_dir_all(&base);
        let folder = |c: usize| base.join(["a", "b"][c]).join("folder");
        let state = |c: usize| base.join(["a", "b"][c]).join("state");
        let sync = |c: usize| {
            let mut answer = Answer::None;
            loop {
                match sync_files(&client, &remote, &folder(c), &state(c), answer) {
                    Err(Error::ManyRemovals { side, .. }) => answer = Answer::Remove { side },
                    other => return other,
                }
            }
        };
        let all = |c: usize| {
            let mut all = BTreeMap::new();
            walk(&folder(c), "", &mut all);
            all
        };
        let texts = |c: usize| -> Vec<Vec<u8>> {
            let mut kept = BTreeMap::new();
            for what in ["conflicts", "removed", "replaced"] {
                let top = base.join(["a", "b"][c]).join(format!("state.{what}"));
                if top.exists() {
                    let mut some = BTreeMap::new();
                    walk(&top, "", &mut some);
                    kept.extend(some.into_iter().map(|(path, contents)| (format!("{what} {path}"), contents)));
                }
            }
            kept.into_values().chain(all(c).into_values()).flatten().collect()
        };
        sync(0).unwrap();
        sync(1).unwrap();
        let mut live: BTreeSet<Vec<u8>> = BTreeSet::new();
        let mut log = Vec::new();
        for step in 0..steps {
            let c = next(2);
            let folders: Vec<String> = std::iter::once(String::new()).chain(all(c).into_iter().filter(|(_, t)| t.is_none()).map(|(p, _)| format!("{p}/"))).collect();
            let path = format!("{}{}", folders[next(folders.len())], NAMES[next(NAMES.len())]);
            let at = folder(c).join(&path);
            let what = next(12);
            log.push(format!("{step}: {} {what} {path}", ["a", "b"][c]));
            // The person removes it, or writes over it.
            let clear = |live: &mut BTreeSet<Vec<u8>>| {
                let inner = format!("{path}/");
                for (_, t) in all(c).into_iter().filter(|(p, _)| *p == path || p.starts_with(&inner)) {
                    t.map(|t| live.remove(&t));
                }
                let _ = fs::remove_file(&at);
                let _ = fs::remove_dir_all(&at);
            };
            match what {
                0..=3 => {
                    clear(&mut live);
                    let mut text = format!("{seed} {step} ").into_bytes();
                    if next(8) == 0 {
                        text = text.repeat(6_000_000 / text.len());
                    }
                    fs::write(&at, &text).unwrap();
                    live.insert(text);
                }
                4 => {
                    clear(&mut live);
                    fs::create_dir(&at).unwrap();
                }
                5 => clear(&mut live),
                6 | 7 => {
                    let to = folder(c).join(NAMES[next(NAMES.len())]);
                    if !to.exists() {
                        let _ = fs::rename(&at, to);
                    }
                }
                _ => {
                    // Both at once, now and then.
                    if next(3) == 0 {
                        let (one, other) = std::thread::scope(|s| {
                            let one = s.spawn(|| sync(0));
                            (sync(1), one.join().unwrap())
                        });
                        log.push(format!("   both {other:?}\n        {one:?}"));
                    } else {
                        log.push(format!("   {:?}", sync(c)));
                    }
                }
            }
        }
        // Apache compares no versions within a second of a change.
        for c in [0, 1, 0, 1, 0, 1] {
            std::thread::sleep(std::time::Duration::from_millis(1100));
            log.push(format!("end {:?}", sync(c)));
        }
        let there: BTreeSet<Vec<u8>> = texts(0).into_iter().chain(texts(1)).collect();
        let lost: Vec<String> = live.iter().filter(|t| !there.contains(*t)).map(|t| String::from_utf8_lossy(&t[..t.len().min(12)]).into_owned()).collect();
        let short = |c: usize| all(c).into_iter().map(|(p, t)| format!("{p}={}", t.map_or("folder".into(), |t| format!("{}…{}", String::from_utf8_lossy(&t[..t.len().min(8)]), t.len())))).collect::<Vec<_>>();
        assert!(lost.is_empty(), "{server} seed {seed}: lost {lost:?}\n{}", log.join("\n"));
        assert_eq!(short(0), short(1), "{server} seed {seed}\n{}", log.join("\n"));
        assert_eq!((sync(0), sync(1)), (Ok(Report::default()), Ok(Report::default())), "{server} seed {seed}\n{}", log.join("\n"));
        // A third one that starts now gets just this from the server.
        let third = base.join("c");
        sync_files(&client, &remote, &third.join("folder"), &third.join("state"), Answer::None).unwrap();
        let mut now = BTreeMap::new();
        walk(&third.join("folder"), "", &mut now);
        assert!(now == all(0), "{server} seed {seed}: the server has something else");
        fs::remove_dir_all(&base).unwrap();
    }
}

fn number(what: &str, or: u64) -> u64 {
    std::env::var(what).map_or(or, |s| s.parse().unwrap())
}

#[test]
fn files_at_random_on_nextcloud() {
    if on() {
        let first = number("HEWN_SYNC_FIRST_SEED", 1);
        files_at_random(NEXTCLOUD, first..first + number("HEWN_SYNC_SEEDS", 2), 40);
    }
}

#[test]
fn files_at_random_on_a_plain_server() {
    if on() {
        let first = number("HEWN_SYNC_FIRST_SEED", 1);
        files_at_random(WEBDAV, first..first + number("HEWN_SYNC_SEEDS", 2), 60);
    }
}

/// Ben shares a folder that Anna may only read. What she changes in it stays
/// here and is said; what she removes comes back.
#[test]
fn a_share_that_can_only_be_read() {
    if !on() {
        return;
    }
    let ben = Client::new(NEXTCLOUD, "ben", &Secret::new(PASSWORD), options()).unwrap();
    let anna = client(NEXTCLOUD);
    let name = format!("From Ben {}", std::process::id());
    let home = ben.files().unwrap();
    ben.make_folder(&home, &name).unwrap();
    let base = Path::new(env!("CARGO_TARGET_TMPDIR")).join(&name);
    let _ = fs::remove_dir_all(&base);
    let part = |home: &str| format!("{home}{}/", name.replace(' ', "%20"));
    let sync = |client: &Client, who: &str| sync_files(client, &part(&client.files().unwrap()), &base.join(who).join("folder"), &base.join(who).join("state"), Answer::None);
    sync(&ben, "ben").unwrap();
    for path in ["a", "b", "c", "d", "e", "f/g"] {
        let path = base.join("ben/folder").join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "Ben's").unwrap();
    }
    sync(&ben, "ben").unwrap();
    // Permission 1: to read.
    let share = std::process::Command::new("curl").args(["-s", "-u", &format!("ben:{PASSWORD}"), "-H", "OCS-APIRequest: true", "-d", &format!("path=/{name}&shareType=0&shareWith=anna&permissions=1"), &format!("{NEXTCLOUD}/ocs/v2.php/apps/files_sharing/api/v1/shares")]).output().unwrap();
    assert!(String::from_utf8_lossy(&share.stdout).contains("<status>ok</status>"), "{share:?}");
    assert_eq!(sync(&anna, "anna").unwrap().received.len(), 6);
    let here = base.join("anna/folder");
    fs::write(here.join("a"), "Anna's").unwrap();
    fs::write(here.join("new"), "Anna's").unwrap();
    fs::remove_file(here.join("b")).unwrap();
    fs::rename(here.join("c"), here.join("moved")).unwrap();
    let report = sync(&anna, "anna");
    println!("{report:?}");
    for _ in 0..2 {
        println!("{:?}", sync(&anna, "anna"));
    }
    let read = |path: &str| fs::read_to_string(here.join(path)).unwrap_or_default();
    assert_eq!((read("a"), read("new"), read("b"), read("c"), read("moved")), ("Anna's".into(), "Anna's".into(), "Ben's".into(), "Ben's".into(), "Ben's".into()));
    // What Ben changes still comes.
    fs::write(base.join("ben/folder/d"), "changed").unwrap();
    fs::remove_file(base.join("ben/folder/e")).unwrap();
    let report = sync(&ben, "ben").unwrap();
    assert_eq!((report.sent.as_slice(), report.received.len(), report.removed_here.len()), (&["d".to_owned()][..], 0, 0));
    sync(&anna, "anna").unwrap();
    assert!(read("d") == "changed" && !here.join("e").exists());
    fs::remove_dir_all(&base).unwrap();
}
