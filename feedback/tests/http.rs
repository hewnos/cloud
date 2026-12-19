//! The service as the Feedback app meets it: over HTTP.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::{fs, thread};

use hewn_feedback_server::store::Store;
use hewn_feedback_server::picture::{sample, to_base64};
use hewn_feedback_server::{Limit, PictureLimits, Service};

const GOOD: &str = r#"{"format":1,"type":"problem","about":"files","title":"A title","happened":"It broke.","expected":"It works.","details":[{"name":"versions","text":"Hewn OS 1.0.0-dev"}],"language":"en","attempt":"ATTEMPT"}"#;

const KEY: &str = "0123456789abcdef0123456789abcdef";

struct Running {
    port: u16,
    dir: std::path::PathBuf,
}

fn start(name: &str, per_minute: u32) -> Running {
    let dir = std::env::temp_dir().join(format!("hewn-feedback-http-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
    let port = server.server_addr().to_ip().unwrap().port();
    let service = Arc::new(Service { store: Mutex::new(Store::open(&dir, 100).unwrap()), limit: Mutex::new(Limit::new(per_minute)), ask_limit: Mutex::new(Limit::new(per_minute)), picture_limit: Mutex::new(PictureLimits::new(2, 100)), team_key: name.starts_with("team").then(|| KEY.to_owned()) });
    thread::spawn(move || service.serve(&server));
    Running { port, dir }
}

/// Sends one request and returns (status, headers, body).
fn send(port: u16, method: &str, path: &str, kind: Option<&str>, body: &[u8]) -> (u16, String, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: feedback\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
    if let Some(k) = kind {
        head.push_str(&format!("Content-Type: {k}\r\n"));
    }
    head.push_str("\r\n");
    s.write_all(head.as_bytes()).unwrap();
    // The server may answer and close before a too-large body is all written.
    let _ = s.write_all(body);
    let mut text = String::new();
    let _ = s.read_to_string(&mut text);
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head.split(' ').nth(1).and_then(|x| x.parse().ok()).unwrap_or(0);
    (status, head.to_ascii_lowercase(), body.to_owned())
}

fn post(port: u16, body: &str) -> (u16, String, String) {
    send(port, "POST", "/v1/reports", Some("application/json"), body.as_bytes())
}

fn report(attempt: u8) -> String {
    GOOD.replace("ATTEMPT", &format!("{attempt:032x}"))
}

fn stored(r: &Running) -> usize {
    fs::read_dir(r.dir.join("reports")).unwrap().flat_map(|d| fs::read_dir(d.unwrap().path()).unwrap()).count()
}

#[test]
fn a_report_gets_a_reference_and_a_repeat_gets_the_same_one() {
    let r = start("reference", 100);
    let (status, head, body) = post(r.port, &report(1));
    assert_eq!(status, 201, "{body}");
    assert!(body.starts_with("{\"reference\":\"HF-") && body.len() == 25, "{body}");
    assert!(head.contains("content-type: application/json") && head.contains("cache-control: no-store"));
    assert!(!head.contains("set-cookie") && !head.contains("location:"));
    assert_eq!(post(r.port, &report(1)).2, body);
    assert_ne!(post(r.port, &report(2)).2, body);
    assert_eq!(stored(&r), 2);
    fs::remove_dir_all(&r.dir).unwrap();
}

#[test]
fn what_is_wrong_is_refused_and_not_stored() {
    let r = start("refused", 100);
    assert_eq!(post(r.port, "{").0, 400);
    assert_eq!(post(r.port, &report(1).replace("\"format\":1", "\"format\":1,\"machine\":\"x\"")).2, "{\"error\":\"unknown-field\"}");
    assert_eq!(send(r.port, "POST", "/v1/reports", Some("text/plain"), report(1).as_bytes()).0, 415);
    assert_eq!(send(r.port, "POST", "/v1/reports", None, report(1).as_bytes()).0, 415);
    let big = report(1).replace("It broke.", &"x".repeat(70_000));
    assert_eq!(post(r.port, &big).0, 413);
    let (status, head, _) = send(r.port, "GET", "/v1/reports", None, b"");
    assert_eq!(status, 405);
    assert!(head.contains("allow: post"));
    assert_eq!(send(r.port, "GET", "/", None, b"").0, 404);
    assert_eq!(send(r.port, "GET", "/v1/health", None, b"").0, 200);
    assert_eq!(stored(&r), 0);
    fs::remove_dir_all(&r.dir).unwrap();
}

#[test]
fn too_many_in_a_minute_are_asked_to_wait() {
    let r = start("busy", 2);
    // Three in a row; if the minute turns in between, the third is taken, so try again.
    for round in 0..3u8 {
        let answers: Vec<_> = (0..3).map(|i| post(r.port, &report(round * 10 + i))).collect();
        if let Some((_, head, body)) = answers.iter().find(|a| a.0 == 429) {
            assert!(head.contains("retry-after: "), "{head}");
            assert_eq!(body, "{\"error\":\"busy\"}");
            fs::remove_dir_all(&r.dir).unwrap();
            return;
        }
    }
    panic!("never asked to wait");
}

/// A request to the team's addresses, with a key or without.
fn team(port: u16, method: &str, path: &str, key: Option<&str>) -> (u16, String) {
    let extra = key.map(|k| format!("text/plain\r\nAuthorization: Bearer {k}"));
    let (status, _, body) = send(port, method, path, extra.as_deref(), b"");
    (status, body)
}

#[test]
fn the_team_addresses_need_the_key_and_do_not_exist_without_one() {
    let closed = start("no-team", 10);
    assert_eq!(team(closed.port, "GET", "/team/reports", Some(KEY)).0, 404);

    let r = start("team", 10);
    let (_, _, body) = post(r.port, &report(1));
    let name = body.split('"').nth(3).unwrap().to_owned();
    assert_eq!(team(r.port, "GET", "/team/reports", None).0, 401);
    assert_eq!(team(r.port, "GET", "/team/reports", Some("0123456789abcdef0123456789abcdeX")).0, 401);
    assert_eq!(team(r.port, "DELETE", &format!("/team/reports/{name}"), None).0, 401);
    assert_eq!(stored(&r), 1);

    let (status, list) = team(r.port, "GET", "/team/reports", Some(KEY));
    assert_eq!(status, 200);
    assert!(list.contains(&name) && list.contains("A title") && !list.contains("attempt"));
    let (status, one) = team(r.port, "GET", &format!("/team/reports/{name}"), Some(KEY));
    assert!(status == 200 && one.contains("It broke."));
    assert_eq!(team(r.port, "GET", "/team/reports/HF-222222", Some(KEY)).0, 404);
    assert_eq!(team(r.port, "GET", "/team/reports/..%2Fattempts", Some(KEY)).0, 404);
    assert_eq!(team(r.port, "DELETE", &format!("/team/reports/{name}"), Some(KEY)).0, 200);
    assert_eq!(team(r.port, "DELETE", &format!("/team/reports/{name}"), Some(KEY)).0, 404);
    assert_eq!(team(r.port, "GET", "/team/reports", Some(KEY)).1, "[]");
}

/// A JSON request with a body, as a sender or (with the key) as the team.
fn json(port: u16, method: &str, path: &str, key: Option<&str>, body: &str) -> (u16, String) {
    let kind = match key {
        Some(k) => format!("application/json\r\nAuthorization: Bearer {k}"),
        None => "application/json".to_owned(),
    };
    let (status, head, text) = send(port, method, path, Some(&kind), body.as_bytes());
    assert!(!head.contains("set-cookie") && !head.contains("location:"));
    (status, text)
}

#[test]
fn a_sender_asks_about_their_report_and_takes_it_back() {
    let r = start("team-status", 100);
    let secret = "5a".repeat(32);
    let other = "6b".repeat(32);
    let key = hewn_feedback_server::key_of(&secret);
    // What `printf %s SECRET | sha256sum` gives.
    assert_eq!(hewn_feedback_server::key_of("abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");

    let two = report(1).replace("\"format\":1", &format!("\"format\":2,\"status_key\":\"{key}\""));
    let (status, _, body) = post(r.port, &two);
    assert_eq!(status, 201, "{body}");
    let name = body.split('"').nth(3).unwrap().to_owned();
    assert_eq!(post(r.port, &report(2).replace("\"format\":1", &format!("\"format\":1,\"status_key\":\"{key}\""))).2, "{\"error\":\"unknown-field\"}");

    // The team never sees the key or the secret.
    let (_, list) = team(r.port, "GET", "/team/reports", Some(KEY));
    assert!(list.contains("\"followed\":true") && !list.contains(&key) && !list.contains(&secret), "{list}");

    let ask = format!("{{\"secrets\":[\"{secret}\",\"{other}\"]}}");
    let (status, told) = json(r.port, "POST", "/v1/reports/status", None, &ask);
    assert_eq!(status, 200);
    assert!(told.contains(&format!("\"reference\":\"{name}\"")) && told.contains("\"state\":\"new\"") && told.ends_with(",null]}"), "{told}");
    // The key itself opens nothing, and neither does the secret in an address.
    assert!(json(r.port, "POST", "/v1/reports/status", None, &format!("{{\"secrets\":[\"{key}\"]}}")).1.ends_with("[null]}"));
    assert_eq!(send(r.port, "GET", &format!("/v1/reports/status?secret={secret}"), None, b"").0, 405);
    for bad in ["{}", "{\"secrets\":[]}", "{\"secrets\":[\"abc\"]}", "{\"secrets\":\"x\"}", &format!("{{\"secrets\":[\"{secret}\"],\"more\":1}}")] {
        assert_eq!(json(r.port, "POST", "/v1/reports/status", None, bad).0, 400, "{bad}");
    }
    let many = format!("{{\"secrets\":[{}]}}", vec![format!("\"{other}\""); 51].join(","));
    assert_eq!(json(r.port, "POST", "/v1/reports/status", None, &many).0, 400);
    assert_eq!(json(r.port, "POST", "/v1/reports/status", None, &format!("{{\"secrets\":[\"{}\"]}}", "x".repeat(9000))).0, 413);

    // Only the team sets the state and the reply.
    let set = format!("/team/reports/{name}/status");
    assert_eq!(json(r.port, "PUT", &set, None, "{\"state\":\"done\"}").0, 401);
    assert_eq!(json(r.port, "PUT", &set, Some(KEY), "{\"state\":\"fixed\"}").0, 400);
    assert_eq!(json(r.port, "PUT", &set, Some(KEY), &format!("{{\"state\":\"done\",\"reply\":\"{}\"}}", "x".repeat(501))).0, 400);
    assert_eq!(json(r.port, "PUT", "/team/reports/HF-222222/status", Some(KEY), "{\"state\":\"done\"}").0, 404);
    assert_eq!(json(r.port, "PUT", &set, Some(KEY), "{\"state\":\"done\",\"reply\":\"Fixed in the next update.\"}").0, 200);
    let (_, told) = json(r.port, "POST", "/v1/reports/status", None, &ask);
    assert!(told.contains("\"state\":\"done\"") && told.contains("Fixed in the next update."), "{told}");

    assert_eq!(json(r.port, "POST", "/v1/reports/delete", None, &format!("{{\"secret\":\"{other}\"}}")).0, 404);
    assert_eq!(json(r.port, "POST", "/v1/reports/delete", None, "{\"secret\":\"abc\"}").0, 400);
    assert_eq!(stored(&r), 1);
    assert_eq!(json(r.port, "POST", "/v1/reports/delete", None, &format!("{{\"secret\":\"{secret}\"}}")), (200, "{\"deleted\":true}".to_owned()));
    assert_eq!(stored(&r), 0);
    assert!(json(r.port, "POST", "/v1/reports/status", None, &ask).1.ends_with("[null,null]}"));
    let _ = fs::remove_dir_all(&r.dir);
}

/// A team request whose answer is not text: the whole answer as bytes.
fn team_bytes(port: u16, path: &str, key: &str) -> Vec<u8> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    // HTTP/1.0, so a large answer comes in one piece.
    s.write_all(format!("GET {path} HTTP/1.0\r\nHost: feedback\r\nConnection: close\r\nAuthorization: Bearer {key}\r\n\r\n").as_bytes()).unwrap();
    let mut all = Vec::new();
    let _ = s.read_to_end(&mut all);
    all
}

#[test]
fn a_report_carries_pictures_to_the_team_and_they_go_when_it_is_deleted() {
    let r = start("team-pictures", 100);
    let secret = "5".repeat(64);
    let key = hewn_feedback_server::key_of(&secret);
    let (small, large) = (sample(16, 9), sample(600, 400));
    let with = |attempt: u8, format: u8, pictures: &str| report(attempt).replace("\"format\":1", &format!("\"format\":{format},\"status_key\":\"{key}\",\"pictures\":{pictures}"));

    // Refused whole, with the word for it, and nothing kept.
    assert_eq!(post(r.port, &with(1, 2, &format!("[\"{}\"]", to_base64(&small)))).2, "{\"error\":\"unknown-field\"}");
    assert_eq!(post(r.port, &with(1, 3, "[]")).2, "{\"error\":\"pictures\"}");
    assert_eq!(post(r.port, &with(1, 3, &format!("[\"{}\",\"%%%%\"]", to_base64(&small)))).2, "{\"error\":\"picture-encoding\"}");
    let mut noted = small[..33].to_vec();
    noted.extend(hewn_feedback_server::picture::chunk(b"tEXt", b"Author\0someone"));
    noted.extend_from_slice(&small[33..]);
    let (status, _, body) = post(r.port, &with(1, 3, &format!("[\"{}\"]", to_base64(&noted))));
    assert_eq!((status, body.as_str()), (400, "{\"error\":\"picture-format\"}"));
    assert_eq!(post(r.port, &with(1, 3, &format!("[\"{}\"]", to_base64(&vec![0u8; 1024 * 1024 + 1])))).2, "{\"error\":\"picture-size\"}");
    assert_eq!(stored(&r), 0);

    // Kept: the report and its two pictures.
    let (status, _, body) = post(r.port, &with(2, 3, &format!("[\"{}\",\"{}\"]", to_base64(&small), to_base64(&large))));
    assert_eq!(status, 201, "{body}");
    let name = body[14..23].to_owned();
    assert_eq!(stored(&r), 3);
    let (_, one) = team(r.port, "GET", &format!("/team/reports/{name}"), Some(KEY));
    assert!(one.contains("\"pictures\":2") && !one.contains("iVBOR"), "{one}");

    // Only the team reads them, as PNG and nothing else.
    let answer = team_bytes(r.port, &format!("/team/reports/{name}/pictures/2"), KEY);
    let head = String::from_utf8_lossy(&answer[..answer.len() - large.len()]).to_ascii_lowercase();
    assert!(head.split(' ').nth(1) == Some("200") && head.contains("content-type: image/png") && head.contains("x-content-type-options: nosniff") && head.contains("cache-control: no-store"), "{head}");
    assert!(answer.ends_with(&large));
    assert!(team_bytes(r.port, &format!("/team/reports/{name}/pictures/1"), KEY).ends_with(&small));
    for path in [format!("/team/reports/{name}/pictures/3"), format!("/team/reports/{name}/pictures/0"), format!("/team/reports/{name}/pictures/01"), "/team/reports/HF-222222/pictures/1".to_owned(), format!("/team/reports/{name}/pictures/../1")] {
        assert_eq!(team(r.port, "GET", &path, Some(KEY)).0, 404, "{path}");
    }
    assert_eq!(team(r.port, "GET", &format!("/team/reports/{name}/pictures/1"), Some("wrong")).0, 401);
    assert_eq!(send(r.port, "GET", &format!("/v1/reports/{name}/pictures/1"), None, b"").0, 404);

    // The sender takes the report back, and the pictures with it.
    assert_eq!(json(r.port, "POST", "/v1/reports/delete", None, &format!("{{\"secret\":\"{secret}\"}}")).0, 200);
    assert_eq!(stored(&r), 0);
    assert_eq!(team(r.port, "GET", &format!("/team/reports/{name}/pictures/1"), Some(KEY)).0, 404);

    // Reports with pictures have their own, lower limit (two a minute here).
    for round in 0..3u8 {
        let answers: Vec<_> = (0..3).map(|i| post(r.port, &with(10 + round * 10 + i, 3, &format!("[\"{}\"]", to_base64(&small))))).collect();
        if answers.iter().any(|a| a.0 == 429 && a.1.contains("retry-after: ")) {
            // Reports without pictures are still taken.
            assert_eq!(post(r.port, &report(99)).0, 201);
            let _ = fs::remove_dir_all(&r.dir);
            return;
        }
    }
    panic!("never asked to wait");
}
