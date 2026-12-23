// SPDX-License-Identifier: GPL-3.0-or-later
//! Getting and sending files, with servers made up here that stand still,
//! stop early, refuse or mislead.

use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hewn_sync::*;
use sha2::Digest;

/// Hands each connection over with its head, the body still unread.
fn server(answer: impl Fn(&str, &mut BufReader<TcpStream>) + Send + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}/files/", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let (mut head, mut line) = (String::new(), String::new());
            while reader.read_line(&mut line).unwrap_or(0) > 2 {
                head.push_str(&line);
                line.clear();
            }
            answer(&head.to_lowercase(), &mut reader);
        }
    });
    address
}

fn say(reader: &mut BufReader<TcpStream>, text: &str) {
    let _ = reader.get_mut().write_all(text.as_bytes());
    let _ = reader.get_mut().flush();
}

fn length(head: &str) -> u64 {
    head.lines().find_map(|l| l.strip_prefix("content-length: ")).map_or(0, |l| l.trim().parse().unwrap())
}

fn client(address: &str, options: Options) -> Client {
    Client::new(address, "anna", &Secret::new("top-secret"), Options { allow_plain_http_to_this_computer: true, ..options }).unwrap()
}

/// Gives up after half a second of standing still.
fn hasty() -> Options {
    Options { request_timeout: Duration::from_millis(500), ..Options::default() }
}

fn entry(size: u64) -> Entry {
    Entry { name: "a.txt".into(), entry_type: EntryType::File { size: Some(size) }, etag: Some("\"1\"".into()), id: None, modified: None, can_write: true, can_remove: true, can_move: true, encrypted: false }
}

fn a_file(contents: &[u8]) -> (PathBuf, File) {
    static NUMBER: AtomicU32 = AtomicU32::new(0);
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("storage-{}-{}", std::process::id(), NUMBER.fetch_add(1, Ordering::Relaxed)));
    std::fs::write(&path, contents).unwrap();
    let file = File::open(&path).unwrap();
    (path, file)
}

fn get(address: &str, options: Options, size: u64) -> (Result<()>, Vec<u8>) {
    let mut got = Vec::new();
    let result = client(address, options).get_file(address, &entry(size), &mut got);
    (result, got)
}

#[test]
fn a_file_arrives_whole_or_not_at_all() {
    for (said, sent, listed, tag, means) in [
        (5, "hello", 5, "\"1\"", Ok(())),
        (0, "", 0, "\"1\"", Ok(())),
        (5, "hello", 6, "\"1\"", Err(Error::BadAnswer("a file cut short"))),
        (5, "hello", 4, "\"1\"", Err(Error::BadAnswer("a file longer than it said"))),
        (5, "hello", 5, "\"2\"", Err(Error::ChangedOnServer)),
        // A proxy that marks tags as weak.
        (5, "hello", 5, "W/\"1\"", Ok(())),
    ] {
        let address = server(move |head, stream| {
            assert!(head.starts_with("get /files/a.txt "), "{head}");
            say(stream, &format!("HTTP/1.1 200 OK\r\nETag: {tag}\r\nContent-Length: {said}\r\nConnection: close\r\n\r\n{sent}"));
        });
        let (result, got) = get(&address, Options::default(), listed);
        assert_eq!(result, means, "{said} {sent} {listed} {tag}");
        if result.is_ok() {
            assert_eq!(got, sent.as_bytes());
        }
    }
    // The connection ends before what was announced has come.
    let address = server(|_, stream| say(stream, "HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nhello"));
    assert!(get(&address, Options::default(), 10).0.is_err());
    // Without a size there is only the connection's end to go by.
    let address = server(|_, stream| say(stream, "HTTP/1.1 206 Partial Content\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello"));
    assert_eq!(get(&address, Options::default(), 5).0, Err(Error::BadAnswer("not the whole file")));
}

#[test]
fn slow_is_fine_and_standing_still_is_not() {
    let address = server(|_, stream| {
        say(stream, "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n");
        for _ in 0..10 {
            std::thread::sleep(Duration::from_millis(150));
            say(stream, "x");
        }
    });
    assert_eq!(get(&address, hasty(), 10), (Ok(()), b"xxxxxxxxxx".to_vec()));

    let address = server(|_, stream| {
        say(stream, "HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nhello");
        std::thread::sleep(Duration::from_secs(20));
    });
    let start = Instant::now();
    assert!(matches!(get(&address, hasty(), 10).0, Err(Error::TimedOut { .. })));
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_full_disk_here_is_not_the_servers_fault() {
    struct Full;
    impl Write for Full {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(ErrorKind::StorageFull.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let address = server(|_, stream| say(stream, "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello"));
    assert_eq!(client(&address, Options::default()).get_file(&address, &entry(5), &mut Full), Err(Error::Disk(ErrorKind::StorageFull)));
}

/// Reads and forgets the body; says how much it was and what the head said.
fn taking(pause: Duration, answer: &'static str) -> (String, Arc<AtomicU64>, Arc<Mutex<String>>) {
    let (count, heads) = (Arc::new(AtomicU64::new(0)), Arc::new(Mutex::new(String::new())));
    let (counted, noted) = (count.clone(), heads.clone());
    let address = server(move |head, stream| {
        *noted.lock().unwrap() = head.to_owned();
        if head.contains("100-continue") {
            say(stream, "HTTP/1.1 100 Continue\r\n\r\n");
        }
        let mut left = length(head);
        let mut piece = vec![0; 256 << 10];
        while left > 0 {
            let most = piece.len().min(left as usize);
            match stream.read(&mut piece[..most]) {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    left -= n as u64;
                    counted.fetch_add(n as u64, Ordering::Relaxed);
                }
            }
            std::thread::sleep(pause);
        }
        say(stream, answer);
    });
    (address, count, heads)
}

const TAKEN: &str = "HTTP/1.1 201 Created\r\nETag: \"new\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

#[test]
fn files_of_any_size_are_sent() {
    for size in [0, 5, (1 << 20) + 1, 20 << 20] {
        let (path, file) = a_file(&vec![b'x'; size]);
        let (address, count, heads) = taking(Duration::ZERO, TAKEN);
        let modified = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        // It is sent from its start, wherever it was read to before.
        (&file).read_to_end(&mut Vec::new()).unwrap();
        let sent = client(&address, Options::default()).send_file(&address, "ü b.txt", Only::New, &file, size as u64, Some(modified));
        assert_eq!((sent, count.load(Ordering::Relaxed)), (Ok((Some("\"new\"".into()), sha2::Sha256::digest(vec![b'x'; size]).into())), size as u64));
        let head = heads.lock().unwrap().clone();
        assert!(head.starts_with("put /files/%c3%bc%20b.txt ") && head.contains("if-none-match: *") && head.contains("x-oc-mtime: 1700000000"), "{head}");
        assert_eq!(length(&head), size as u64);
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn a_slow_server_gets_the_whole_file() {
    let (path, file) = a_file(&vec![b'x'; 8 << 20]);
    let (address, count, _) = taking(Duration::from_millis(40), TAKEN);
    let start = Instant::now();
    client(&address, hasty()).send_file(&address, "a.txt", Only::Version("\"1\""), &file, 8 << 20, None).unwrap();
    assert!(start.elapsed() > Duration::from_millis(500), "faster than this test means it to be");
    assert_eq!(count.load(Ordering::Relaxed), 8 << 20);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_refusal_comes_before_a_large_file_is_sent() {
    for (status, means) in [("507 Insufficient Storage", Error::ServerFull), ("412 Precondition Failed", Error::ChangedOnServer), ("409 Conflict", Error::NotFound), ("413 Too Large", Error::TooLarge)] {
        let (path, file) = a_file(&vec![b'x'; 8 << 20]);
        let address = server(move |head, stream| {
            assert!(head.contains("expect: 100-continue"));
            say(stream, &format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"));
        });
        let result = client(&address, Options::default()).send_file(&address, "a.txt", Only::New, &file, 8 << 20, None);
        assert_eq!(result, Err(means));
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn a_file_made_shorter_while_it_is_sent() {
    let (path, file) = a_file(b"hello");
    let (address, _, _) = taking(Duration::ZERO, TAKEN);
    let result = client(&address, Options::default()).send_file(&address, "a.txt", Only::New, &file, 9, None);
    assert_eq!(result, Err(Error::Disk(ErrorKind::UnexpectedEof)));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn sending_can_be_cancelled() {
    let (path, file) = a_file(&vec![b'x'; 64 << 20]);
    let (address, count, _) = taking(Duration::from_millis(50), TAKEN);
    let options = Options::default();
    let cancel = options.cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        cancel.cancel();
    });
    let result = client(&address, options).send_file(&address, "a.txt", Only::New, &file, 64 << 20, None);
    assert_eq!(result, Err(Error::Cancelled));
    assert!(count.load(Ordering::Relaxed) < 64 << 20);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn a_file_is_not_sent_to_another_host() {
    let (path, file) = a_file(b"private");
    let (other, count, _) = taking(Duration::ZERO, TAKEN);
    let to = other.clone();
    let address = server(move |_, stream| say(stream, &format!("HTTP/1.1 307 X\r\nLocation: {to}a.txt\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")));
    let client = client(&address, Options::default());
    assert!(matches!(client.send_file(&address, "a.txt", Only::New, &file, 7, None), Err(Error::OtherHost { .. })));
    assert!(matches!(client.move_entry(&address, &entry(7), &other, "a.txt"), Err(Error::OtherHost { .. })));
    assert_eq!(count.load(Ordering::Relaxed), 0);
    std::fs::remove_file(path).unwrap();
}

/// The answer never comes: that, too, has an end.
#[test]
fn a_server_that_takes_a_file_and_says_nothing() {
    let (path, file) = a_file(b"hello");
    let address = server(|_, _| std::thread::sleep(Duration::from_secs(20)));
    let start = Instant::now();
    assert!(matches!(client(&address, hasty()).send_file(&address, "a.txt", Only::New, &file, 5, None), Err(Error::TimedOut { .. })));
    assert!(start.elapsed() < Duration::from_secs(10));
    std::fs::remove_file(path).unwrap();
}

/// A redirect within the server: the file is sent again from its start.
#[test]
fn a_file_after_a_redirect() {
    let (path, file) = a_file(b"hello");
    let got = Arc::new(Mutex::new(Vec::new()));
    let taken = got.clone();
    let address = server(move |head, stream| {
        let mut body = vec![0; length(head) as usize];
        let _ = stream.read_exact(&mut body);
        if head.starts_with("put /files/ ") || head.starts_with("put /files/a.txt ") {
            say(stream, "HTTP/1.1 307 X\r\nLocation: /real/a.txt\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        } else {
            *taken.lock().unwrap() = body;
            say(stream, TAKEN);
        }
    });
    client(&address, Options::default()).send_file(&address, "a.txt", Only::New, &file, 5, None).unwrap();
    assert_eq!(*got.lock().unwrap(), b"hello");
    std::fs::remove_file(path).unwrap();
}

fn listing(inner: &'static str) -> Result<FolderList> {
    let address = server(move |head, stream| {
        let _ = stream.read_exact(&mut vec![0; length(head) as usize]);
        let body = format!(r#"<d:multistatus xmlns:d="DAV:" xmlns:o="http://owncloud.org/ns" xmlns:n="http://nextcloud.org/ns">{inner}</d:multistatus>"#);
        say(stream, &format!("HTTP/1.1 207 X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()));
    });
    client(&address, Options::default()).folder(&address)
}

#[test]
fn a_folder_is_listed() {
    let list = listing(
        r#"<d:response><d:href>/files/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype><d:getetag>"9"</d:getetag></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>
        <d:response><d:href>/files/Tr%C3%A4ume%20%2F..%2F/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype><d:getetag>"1"</d:getetag><o:fileid>12</o:fileid><o:permissions>SRGDNVCK</o:permissions><n:is-encrypted>1</n:is-encrypted></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>
        <d:response><d:href>/files/a.txt</d:href><d:propstat><d:prop><d:resourcetype/><d:getcontentlength>5</d:getcontentlength><d:getlastmodified>Tue, 14 Nov 2023 22:13:20 GMT</d:getlastmodified><o:permissions>SRG</o:permissions></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>
        <d:response><d:href>/files/b%0A.txt</d:href><d:propstat><d:prop><d:resourcetype/></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>
        <d:response><d:href>/files/broken</d:href><d:status>HTTP/1.1 500 X</d:status></d:response>"#,
    )
    .unwrap();
    assert_eq!((list.etag.as_deref(), list.skipped, list.entries.len()), (Some("\"9\""), 1, 2));
    assert_eq!(list.unreadable, ["broken"]);
    let [folder, file] = &list.entries[..] else { panic!() };
    // An odd name stays one name.
    assert_eq!((folder.name.as_str(), folder.entry_type, folder.id.as_deref()), ("Träume /../", EntryType::Folder, Some("12")));
    assert!(folder.can_write && folder.can_remove && folder.can_move && folder.encrypted);
    assert_eq!((file.name.as_str(), file.entry_type, &file.etag), ("a.txt", EntryType::File { size: Some(5) }, &None));
    assert_eq!(file.modified, Some(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000)));
    assert!(!file.can_write && !file.can_remove && !file.can_move && !file.encrypted);
}

/// Looked at first, and left alone when anything is in it, also something
/// whose name cannot be used here.
#[test]
fn only_an_empty_folder_is_removed() {
    for (inside, goes) in [("", true), ("a.txt", false), ("b%0A.txt", false)] {
        let removed = Arc::new(AtomicU32::new(0));
        let count = removed.clone();
        let address = server(move |head, stream| {
            let _ = stream.read_exact(&mut vec![0; length(head) as usize]);
            if head.starts_with("delete /files/old ") {
                count.fetch_add(1, Ordering::Relaxed);
                return say(stream, "HTTP/1.1 204 X\r\nConnection: close\r\n\r\n");
            }
            assert!(head.starts_with("propfind /files/old/ "), "{head}");
            let found = |name: &str, what: &str| format!("<d:response><d:href>/files/old/{name}</d:href><d:propstat><d:prop><d:resourcetype>{what}</d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>");
            let body = format!(r#"<d:multistatus xmlns:d="DAV:">{}{}</d:multistatus>"#, found("", "<d:collection/>"), if inside.is_empty() { String::new() } else { found(inside, "") });
            say(stream, &format!("HTTP/1.1 207 X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()));
        });
        let result = client(&address, Options::default()).remove_empty_folder(&address, "old");
        assert_eq!((result, removed.load(Ordering::Relaxed)), if goes { (Ok(()), 1) } else { (Err(Error::ChangedOnServer), 0) }, "{inside}");
    }
}

/// Whatever is no list of this folder must not read as an empty one.
#[test]
fn a_list_that_is_none() {
    const ITSELF: &str = r#"<d:response><d:href>/files/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"#;
    assert_eq!(listing(ITSELF).unwrap().entries, []);
    for bad in [
        "",
        r#"<d:response><d:href>/files/</d:href><d:propstat><d:prop><d:resourcetype/></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"#,
        r#"<d:response><d:href>/files/</d:href><d:status>HTTP/1.1 507 X</d:status></d:response>"#,
        r#"<d:response><d:href>/other/x</d:href><d:propstat><d:prop><d:resourcetype/></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"#,
    ] {
        assert!(listing(bad).is_err(), "{bad}");
    }
}
