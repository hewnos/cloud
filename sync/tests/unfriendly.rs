// SPDX-License-Identifier: GPL-3.0-or-later
//! Servers that are broken, badly set up or mean, each made up here.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hewn_sync::*;

/// Every request seen: its first line and headers, in lower case.
type Seen = Arc<Mutex<Vec<String>>>;

fn answer(stream: impl Read + Write, seen: &Seen, reply: &dyn Fn(&str) -> String) {
    let mut reader = BufReader::new(stream);
    let (mut head, mut line) = (String::new(), String::new());
    while reader.read_line(&mut line).unwrap_or(0) > 2 {
        head.push_str(&line);
        line.clear();
    }
    let head = head.to_lowercase();
    if head.is_empty() {
        return;
    }
    let length = head.lines().find_map(|l| l.strip_prefix("content-length: ")).map_or(0, |l| l.trim().parse().unwrap());
    let mut body = vec![0; length];
    let _ = reader.read_exact(&mut body);
    seen.lock().unwrap().push(head.clone());
    let _ = reader.get_mut().write_all(reply(&format!("{head}\n{}", String::from_utf8_lossy(&body))).as_bytes());
    let _ = reader.get_mut().flush();
}

fn server(reply: impl Fn(&str) -> String + Send + 'static) -> (String, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let seen = Seen::default();
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            answer(stream, &log, &reply);
        }
    });
    (address, seen)
}

fn reply(status: &str, headers: &str, body: &str) -> String {
    format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}", body.len())
}

fn list(inner: &str) -> String {
    reply("207 Multi-Status", "", &format!(r#"<d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">{inner}</d:multistatus>"#))
}

fn options() -> Options {
    Options { allow_plain_http_to_this_computer: true, request_timeout: Duration::from_secs(5), ..Options::default() }
}

fn client(address: &str, options: Options) -> Client {
    Client::new(address, "anna", &Secret::new("top-secret"), options).unwrap()
}

fn calendar(address: &str) -> Collection {
    Collection { collection_type: CollectionType::Calendar, url: format!("{address}/cal/"), name: String::new(), color: None, read_only: false, events: true, tasks: true }
}

#[test]
fn the_password_does_not_follow_a_redirect_to_another_host() {
    let (other, seen_there) = server(|_| reply("200 OK", "", ""));
    let to = other.clone();
    let (address, _) = server(move |_| reply("302 Found", &format!("Location: {to}/dav/\r\n"), ""));
    let e = client(&address, options()).collections().unwrap_err();
    let bare = |a: &str| a.trim_start_matches("http://").to_owned();
    assert_eq!(e, Error::OtherHost { asked: bare(&address), offered: bare(&other) });
    assert!(seen_there.lock().unwrap().is_empty());
}

#[test]
fn a_list_may_not_point_to_another_host_either() {
    let (address, _) = server(|_| list("<d:response><d:href>https://elsewhere.example/cal/x.ics</d:href><d:propstat><d:prop><d:getetag>\"1\"</d:getetag></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response><d:sync-token>t</d:sync-token>"));
    let e = client(&address, options()).changes(&calendar(&address), None).unwrap_err();
    assert!(matches!(e, Error::OtherHost { offered, .. } if offered == "elsewhere.example"));
}

#[test]
fn a_redirect_to_plain_http_is_not_followed() {
    let (address, _) = server(|_| reply("301 Moved", "Location: http://example.com/dav/\r\n", ""));
    assert_eq!(client(&address, options()).collections().unwrap_err(), Error::NotEncrypted { host: "example.com".into() });
}

#[test]
fn redirects_in_a_circle_end() {
    let (address, seen) = server(|_| reply("302 Found", "Location: /again\r\n", ""));
    assert_eq!(client(&address, options()).changes(&calendar(&address), None).unwrap_err(), Error::BadAnswer("too many redirects"));
    assert!(seen.lock().unwrap().len() < 20);
}

#[test]
fn answers_have_a_limit() {
    let (address, _) = server(|_| reply("207 Multi-Status", "", &"x".repeat(200_000)));
    let small = Options { max_answer: 100_000, ..options() };
    assert_eq!(client(&address, small).changes(&calendar(&address), None).unwrap_err(), Error::TooLarge);
}

#[test]
fn a_list_that_never_ends_is_left() {
    let (address, _) = server(|_| list("<d:response><d:href>/cal/</d:href><d:status>HTTP/1.1 507 Insufficient Storage</d:status></d:response><d:sync-token>same</d:sync-token>"));
    assert_eq!(client(&address, options()).changes(&calendar(&address), Some("same")).unwrap_err(), Error::TooLarge);
}

#[test]
fn a_slow_server_runs_out_of_time_and_can_be_cancelled() {
    let slow = || server(|_| {
        std::thread::sleep(Duration::from_secs(4));
        reply("200 OK", "", "")
    }).0;
    let address = slow();
    let start = Instant::now();
    let hasty = Options { request_timeout: Duration::from_millis(300), ..options() };
    assert!(matches!(client(&address, hasty).changes(&calendar(&address), None).unwrap_err(), Error::TimedOut { .. }));
    assert!(start.elapsed() < Duration::from_secs(2));

    let cancelled = options();
    cancelled.cancel.cancel();
    assert_eq!(client(&address, cancelled).collections().unwrap_err(), Error::Cancelled);
}

#[test]
fn ways_of_signing_in() {
    for (offer, e) in [("Basic realm=\"x\"", Error::SignInRefused), ("Digest realm=\"x\"", Error::SignInMethod)] {
        let (address, _) = server(move |_| reply("401 Unauthorized", &format!("WWW-Authenticate: {offer}\r\n"), ""));
        assert_eq!(client(&address, options()).collections().unwrap_err(), e);
    }
}

#[test]
fn a_busy_server() {
    let (address, _) = server(|_| reply("503 Service Unavailable", "Retry-After: 120\r\n", ""));
    assert_eq!(client(&address, options()).collections().unwrap_err(), Error::Busy { retry_after: Some(Duration::from_secs(120)) });
}

#[test]
fn an_ordinary_website_has_nothing_to_sync() {
    let (address, _) = server(|_| reply("200 OK", "Content-Type: text/html\r\n", "<!doctype html><p>Hello"));
    assert_eq!(client(&address, options()).collections().unwrap_err(), Error::NothingToSync);
}

#[test]
fn a_sign_in_page_on_another_host_is_shown_to_the_caller_as_such() {
    for (page, poll) in [("https://evil.example/login", "/poll"), ("/login", "https://evil.example/poll")] {
        let (address, _) = server(move |_| reply("200 OK", "", &format!(r#"{{"login":"{page}","poll":{{"token":"t0ken","endpoint":"{poll}"}}}}"#)));
        assert!(matches!(BrowserSignIn::start(&address, options()).err(), Some(Error::OtherHost { offered, .. }) if offered == "evil.example"));
    }
}

#[test]
fn errors_hold_no_secrets() {
    let (address, _) = server(|_| reply("302 Found", "Location: https://other.example/private/path?token=t0ken\r\n", ""));
    let e = client(&address, options()).collections().unwrap_err();
    let words = format!("{e} {e:?}");
    for secret in ["top-secret", "anna", "t0ken", "private", "/"] {
        assert!(!words.contains(secret), "{words}");
    }
}

fn tls_server(certificate: &rcgen::Certificate, key: &rcgen::KeyPair) -> (String, Seen) {
    let (address, seen, _) = tls_server_with(certificate, key, rustls::crypto::aws_lc_rs::default_provider().kx_groups);
    (address, seen)
}

type Offered = Arc<std::sync::Mutex<Vec<rustls::NamedGroup>>>;

/// With these ways to agree on a key only. Also what was offered, by whoever came.
fn tls_server_with(certificate: &rcgen::Certificate, key: &rcgen::KeyPair, groups: Vec<&'static dyn rustls::crypto::SupportedKxGroup>) -> (String, Seen, Offered) {
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    #[derive(Debug)]
    struct Always(Arc<rustls::sign::CertifiedKey>, Offered);
    impl rustls::server::ResolvesServerCert for Always {
        fn resolve(&self, hello: rustls::server::ClientHello<'_>) -> Option<Arc<rustls::sign::CertifiedKey>> {
            *self.1.lock().unwrap() = hello.named_groups().unwrap_or_default().to_vec();
            Some(self.0.clone())
        }
    }
    let provider = rustls::crypto::CryptoProvider { kx_groups: groups, ..rustls::crypto::aws_lc_rs::default_provider() };
    let offered = Offered::default();
    let key = provider.key_provider.load_private_key(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()))).unwrap();
    // Not checked to belong together: a thief has no key.
    let both = rustls::sign::CertifiedKey::new(vec![certificate.der().clone()], key);
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider)).with_safe_default_protocol_versions().unwrap().with_no_client_auth();
    let config = Arc::new(config.with_cert_resolver(Arc::new(Always(Arc::new(both), offered.clone()))));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("https://{}", listener.local_addr().unwrap());
    let seen = Seen::default();
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let tls = rustls::StreamOwned::new(rustls::ServerConnection::new(config.clone()).unwrap(), stream);
            answer(tls, &log, &|_| reply("401 Unauthorized", "", ""));
        }
    });
    (address, seen, offered)
}

#[test]
fn a_stolen_certificate_without_its_key() {
    let made = rcgen::generate_simple_self_signed(vec!["home.example".to_owned()]).unwrap();
    let fingerprint = Fingerprint(<sha2::Sha256 as sha2::Digest>::digest(made.cert.der()).into());
    let (address, seen) = tls_server(&made.cert, &rcgen::KeyPair::generate().unwrap());
    let agreed = Options { trusted_certificates: vec![TrustedCertificate { host: "127.0.0.1".into(), fingerprint }], ..options() };
    assert!(client(&address, agreed).collections().is_err());
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn a_certificate_made_with_openssl_req() {
    let mut wanted = rcgen::CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    wanted.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let key = rcgen::KeyPair::generate().unwrap();
    let (address, _) = tls_server(&wanted.self_signed(&key).unwrap(), &key);
    let Error::Certificate(problem) = client(&address, options()).collections().unwrap_err() else { panic!() };
    assert_eq!(problem.reason, CertificateReason::UnknownIssuer);
}

#[test]
fn a_sign_in_whose_server_calls_itself_something_else() {
    let (address, _) = server(|request| match request.starts_with("post /poll") {
        true => reply("200 OK", "", r#"{"server":"https://old-name.example","loginName":"anna","appPassword":"x"}"#),
        false => reply("200 OK", "", r#"{"login":"/login","poll":{"token":"t0ken","endpoint":"/poll"}}"#),
    });
    let done = BrowserSignIn::start(&address, options()).unwrap().finished().unwrap().unwrap();
    assert_eq!((done.address, done.user.as_str()), (format!("{address}/"), "anna"));
}

#[test]
fn a_certificate_nobody_vouches_for() {
    let made = rcgen::generate_simple_self_signed(vec!["home.example".to_owned(), "nas.example".to_owned()]).unwrap();
    let (address, seen) = tls_server(&made.cert, &made.signing_key);

    let Error::Certificate(problem) = client(&address, options()).collections().unwrap_err() else { panic!() };
    assert_eq!(problem.reason, CertificateReason::UnknownIssuer);
    assert_eq!(problem.host, "127.0.0.1");
    assert_eq!(problem.names, ["home.example", "nas.example"]);
    // The password was not sent.
    assert!(seen.lock().unwrap().is_empty());

    // Another certificate's fingerprint does not help.
    // Nor does this one's for another host.
    for (host, fingerprint) in [("127.0.0.1", Fingerprint([7; 32])), ("home.example", problem.fingerprint)] {
        let other = Options { trusted_certificates: vec![TrustedCertificate { host: host.into(), fingerprint }], ..options() };
        assert!(matches!(client(&address, other).collections().unwrap_err(), Error::Certificate(_)));
    }

    let shown = problem.fingerprint.to_string();
    let agreed = Options { trusted_certificates: vec![TrustedCertificate { host: problem.host.clone(), fingerprint: Fingerprint::parse(&shown).unwrap() }], ..options() };
    assert_eq!(client(&address, agreed).collections().unwrap_err(), Error::SignInRefused);
    assert!(seen.lock().unwrap()[0].contains("authorization: basic"));
}

/// The key of a connection is agreed on in a way that a quantum computer cannot
/// undo later, together with the usual one. A server that cannot is still
/// spoken to.
#[test]
fn a_key_that_holds_against_quantum_computers() {
    use rustls::crypto::aws_lc_rs::kx_group::{X25519, X25519MLKEM768};
    let made = rcgen::generate_simple_self_signed(vec!["home.example".to_owned()]).unwrap();
    let fingerprint = Fingerprint(<sha2::Sha256 as sha2::Digest>::digest(made.cert.der()).into());
    let agreed = || Options { trusted_certificates: vec![TrustedCertificate { host: "127.0.0.1".into(), fingerprint }], ..options() };
    for only in [X25519MLKEM768, X25519] {
        let (address, seen, offered) = tls_server_with(&made.cert, &made.signing_key, vec![only]);
        // The server speaks: it is only the password that it refuses.
        assert_eq!(client(&address, agreed()).collections().unwrap_err(), Error::SignInRefused, "{only:?}");
        assert!(!seen.lock().unwrap().is_empty());
        assert_eq!(offered.lock().unwrap()[0], rustls::NamedGroup::X25519MLKEM768);
    }
}
