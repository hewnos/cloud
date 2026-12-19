//! The service end to end, with a stand-in for Postal on this machine.

use std::sync::{Arc, mpsc};
use std::thread;

use hewn_contact_server::{Limit, Postal, Service};

/// A pretend Postal: answers with `status`, and passes on what it was sent.
fn postal(status: &'static str) -> (String, mpsc::Receiver<(String, String)>) {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://{}", server.server_addr());
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for mut r in server.incoming_requests() {
            let key = r.headers().iter().find(|h| h.field.equiv("X-Server-API-Key")).map(|h| h.value.to_string()).unwrap_or_default();
            let mut body = String::new();
            r.as_reader().read_to_string(&mut body).unwrap();
            assert_eq!(r.url(), "/api/v1/send/message");
            let _ = tx.send((key, body));
            let _ = r.respond(tiny_http::Response::from_string(format!("{{\"status\":\"{status}\",\"data\":{{}}}}")));
        }
    });
    (url, rx)
}

fn service(url: String, per_minute: u32) -> String {
    let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
    let at = format!("http://{}", server.server_addr());
    let postal = Postal { url, key: "test-key".into(), from: "website@example.org".into(), to: "hello@example.org".into() };
    let service = Service::new(postal, Limit::new(per_minute, 100), "https://site.example".into());
    thread::spawn(move || service.serve(&server));
    at
}

fn post(at: &str, body: &str) -> (u16, String) {
    let agent = ureq::AgentBuilder::new().redirects(0).build();
    match agent.post(&format!("{at}/contact/send")).set("Content-Type", "application/x-www-form-urlencoded").send_string(body) {
        Ok(r) if r.status() == 200 => {
            assert_eq!(r.header("Cache-Control"), Some("no-store"));
            assert_eq!(r.header("Content-Type"), Some("text/html; charset=utf-8"));
            (200, r.into_string().unwrap())
        }
        Ok(r) => (r.status(), r.header("Location").unwrap_or("").to_owned()),
        Err(ureq::Error::Status(c, r)) => (c, r.header("Location").unwrap_or("").to_owned()),
        Err(e) => panic!("{e}"),
    }
}

const GOOD: &str = "name=Sam&email=sam%40example.org&topic=press&message=Hello+from+the+test+form&company=";

fn verified(at: &str) -> String {
    let (status, page) = post(at, GOOD);
    assert_eq!(status, 200);
    let id = page.split_once("name=\"challenge\" value=\"").unwrap().1.split('"').next().unwrap();
    let prompt = page.split_once("id=\"code\">").unwrap().1.split('<').next().unwrap();
    let digits = ["zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine"];
    let answer: String = prompt.split(", ").map(|word| {
        let digit = digits.iter().position(|d| *d == word).unwrap();
        char::from(b'0' + digit as u8)
    }).collect();
    assert_eq!(answer.len(), 6);
    format!("{GOOD}&challenge={id}&answer={answer}")
}

#[test]
fn only_a_fresh_answer_for_the_same_message_can_send() {
    let (url, seen) = postal("success");
    let at = service(url, 1);
    let first = verified(&at);
    assert_eq!(post(&at, &first.replace("answer=", "answer=wrong")).0, 200);
    assert_eq!(post(&at, &first).0, 200);
    let second = verified(&at);
    assert_eq!(post(&at, &second.replace("topic=press", "topic=website")).0, 200);
    assert_eq!(post(&at, &verified(&at).replace("Hello", "Changed")).0, 200);
    assert_eq!(post(&at, &verified(&at).replace("sam%40", "other%40")).0, 200);
    assert!(seen.try_recv().is_err());

    let valid = verified(&at);
    assert_eq!(post(&at, &valid).1, "https://site.example/contact/sent/");
    assert_eq!(post(&at, &valid).0, 200);
    assert_eq!(seen.try_iter().count(), 1);
}

#[test]
fn the_prompt_escapes_everything_the_visitor_typed() {
    let (url, _seen) = postal("success");
    let at = service(url, 5);
    let (status, page) = post(&at, &GOOD.replace("Sam", "%22%3E%3Cimg%3E").replace("Hello", "%3Cscript%3E"));
    assert_eq!(status, 200);
    assert!(page.contains("&quot;&gt;&lt;img&gt;"));
    assert!(page.contains("&lt;script&gt;"));
    assert!(!page.contains("<script>"));
}

#[test]
fn a_message_reaches_postal_and_the_person_is_sent_on() {
    let (url, seen) = postal("success");
    let at = service(url, 5);
    assert_eq!(post(&at, &verified(&at)), (303, "https://site.example/contact/sent/".into()));
    let (key, body) = seen.recv().unwrap();
    assert_eq!(key, "test-key");
    let mail: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(mail["to"][0], "hello@example.org");
    assert_eq!(mail["from"], "website@example.org");
    assert_eq!(mail["reply_to"], "sam@example.org");
    assert_eq!(mail["subject"], "[hewnos.com] Press");
    assert!(mail["plain_body"].as_str().unwrap().contains("Hello from the test form"));
    let page = mail["html_body"].as_str().unwrap();
    assert!(page.starts_with("<!doctype html>") && page.contains("Hello from the test form"));
}

#[test]
fn a_refusal_by_postal_is_a_problem_page() {
    let (url, _seen) = postal("parameter-error");
    let at = service(url, 5);
    assert_eq!(post(&at, &verified(&at)).1, "https://site.example/contact/problem/");
}

#[test]
fn the_trap_and_the_limit_send_nothing() {
    let (url, seen) = postal("success");
    let at = service(url, 1);
    assert_eq!(post(&at, &GOOD.replace("company=", "company=Acme")).1, "https://site.example/contact/sent/");
    assert!(seen.try_recv().is_err(), "the trap sent mail");
    assert_eq!(post(&at, "email=x&topic=press&message=short").1, "https://site.example/contact/incomplete/");
    assert_eq!(post(&at, &verified(&at)).1, "https://site.example/contact/sent/");
    assert_eq!(post(&at, &verified(&at)).1, "https://site.example/contact/busy/");
    assert_eq!(seen.iter().take(1).count(), 1);
    assert!(seen.try_recv().is_err(), "more than one message was sent");
}

#[test]
fn other_requests_are_refused() {
    let (url, _seen) = postal("success");
    let at = service(url, 5);
    let agent = ureq::AgentBuilder::new().redirects(0).build();
    assert!(matches!(agent.get(&format!("{at}/contact/send")).call(), Err(ureq::Error::Status(405, _))));
    assert!(matches!(agent.post(&format!("{at}/contact/send")).set("Content-Type", "application/json").send_string("{}"), Err(ureq::Error::Status(415, _))));
    assert!(matches!(agent.get(&format!("{at}/")).call(), Err(ureq::Error::Status(404, _))));
}
