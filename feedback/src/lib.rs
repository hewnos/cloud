//! Hewn's feedback receiving service (Feedback Send, formats 1 to 4).
//!
//! One thing only: `POST /v1/reports` with a JSON report, answered with
//! a reference such as `HF-7K2M9Q`. No account, no cookies, no
//! redirects. This program is not told who sent a report: it listens on
//! this machine only, behind a web server that passes the request on
//! without the sender's address, and it never looks at the address of
//! the connection it is given.
//!
//! A sender who put a status key into the report (format 2) can ask what
//! became of it, `POST /v1/reports/status`, and delete it,
//! `POST /v1/reports/delete`, by showing the secret the key was made from.
//! The secret travels in the body, never in an address.
//!
//! A report in format 3 may carry up to three screenshots. They are
//! checked strictly (see `picture`), kept beside the report, deleted
//! with it, and given out only to the team's page. In format 4 it may
//! also carry up to three text files, kept as part of the report.
//! Pictures and text files are removed 90 days after a report is marked
//! handled (`Store::prune`).
//!
//! Beside that, for Hewn's own team page (Mission Control) and only when
//! a key is set: `GET /team/reports`, `GET /team/reports/HF-…`,
//! `GET /team/reports/HF-…/pictures/1`, `PUT /team/reports/HF-…/status` and `DELETE /team/reports/HF-…`, each
//! with `Authorization: Bearer KEY`.
//! The web server does not pass these addresses on from outside.

pub mod picture;
pub mod report;
pub mod store;

use std::io::Read;
use std::sync::Mutex;

use tiny_http::{Header, Method, Request, Response, Server};

use report::{MAX_BODY, MAX_BODY_PICTURES, check, hex64};
use sha2::{Digest, Sha256};
use store::same;
use store::{Store, Stored};

/// At most this many reports are taken in any minute (or other span
/// of time), from everyone together.
pub struct Limit {
    most: u32,
    span: u64,
    current: u64,
    used: u32,
}

impl Limit {
    pub fn new(per_minute: u32) -> Limit {
        Limit::every(per_minute, 60)
    }

    /// At most `most` in every `span` seconds.
    pub fn every(most: u32, span: u64) -> Limit {
        Limit { most, span: span.max(1), current: 0, used: 0 }
    }

    /// `Err` carries the seconds to wait.
    pub fn take(&mut self, at: u64) -> Result<(), u64> {
        if at / self.span != self.current {
            self.current = at / self.span;
            self.used = 0;
        }
        if self.used >= self.most {
            return Err(self.span - at % self.span);
        }
        self.used += 1;
        Ok(())
    }
}

/// How many reports with pictures or text files are taken, in a minute and in a day.
/// Lower than the limits on reports, because pictures are what fills a disk.
pub struct PictureLimits {
    pub minute: Limit,
    pub day: Limit,
}

impl PictureLimits {
    pub fn new(per_minute: u32, per_day: u32) -> PictureLimits {
        PictureLimits { minute: Limit::new(per_minute), day: Limit::every(per_day, 86_400) }
    }

    fn take(&mut self, at: u64) -> Result<(), u64> {
        self.minute.take(at)?;
        self.day.take(at)
    }
}

pub struct Service {
    pub store: Mutex<Store>,
    pub limit: Mutex<Limit>,
    /// The same, for questions about reports and deletions.
    pub ask_limit: Mutex<Limit>,
    /// The same, for reports that carry pictures.
    pub picture_limit: Mutex<PictureLimits>,
    /// The key of the team's page. Without one, the team addresses do not exist.
    pub team_key: Option<String>,
}

/// What goes back: the status, the JSON, and seconds for `Retry-After`.
type Answer = (u16, String, Option<u64>);

fn refuse(status: u16, word: &str) -> Answer {
    (status, format!("{{\"error\":\"{word}\"}}"), None)
}

/// The largest body of a question about reports, in bytes.
pub const MAX_ASK: usize = 8 * 1024;
/// At most this many reports are asked about at once.
pub const MAX_SECRETS: usize = 50;
/// The longest reply the team can leave for a sender, in characters.
pub const MAX_REPLY: usize = 500;
/// The states a report can be shown in.
pub const STATES: [&str; 3] = ["new", "open", "done"];

/// The status key a secret belongs to: the SHA-256 of its 64 characters.
pub fn key_of(secret: &str) -> String {
    Sha256::digest(secret.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

fn is_json(request: &Request) -> bool {
    request.headers().iter().any(|h| h.field.equiv("Content-Type") && h.value.as_str().split(';').next().unwrap_or("").trim().eq_ignore_ascii_case("application/json"))
}

/// Reads a JSON body of at most `max` bytes.
fn body(request: &mut Request, max: usize) -> Result<Vec<u8>, Answer> {
    if !is_json(request) {
        return Err(refuse(415, "not-json"));
    }
    if request.body_length().is_some_and(|n| n > max) {
        return Err(refuse(413, "too-large"));
    }
    let mut body = Vec::new();
    if request.as_reader().take(max as u64 + 1).read_to_end(&mut body).is_err() {
        return Err(refuse(400, "not-json"));
    }
    if body.len() > max {
        return Err(refuse(413, "too-large"));
    }
    Ok(body)
}

impl Service {
    /// Answers one request to `/v1/reports`, given its body.
    pub fn report(&self, body: &[u8], at: u64) -> Answer {
        if let Err(wait) = self.limit.lock().unwrap().take(at) {
            return (429, "{\"error\":\"busy\"}".into(), Some(wait));
        }
        // A body this large can only be a report with pictures or text files: it is
        // counted before it is read, so reading many costs little.
        let large = body.len() > MAX_BODY;
        if large && let Err(wait) = self.picture_limit.lock().unwrap().take(at) {
            return (429, "{\"error\":\"busy\"}".into(), Some(wait));
        }
        let accepted = match check(body) {
            Ok(a) => a,
            Err(r) => return refuse(if r.0 == "too-large" { 413 } else { 400 }, r.0),
        };
        if !large && (!accepted.pictures.is_empty() || accepted.report.contains_key("texts")) && let Err(wait) = self.picture_limit.lock().unwrap().take(at) {
            return (429, "{\"error\":\"busy\"}".into(), Some(wait));
        }
        match self.store.lock().unwrap().keep(accepted, at) {
            Ok(Stored::New(r)) | Ok(Stored::Again(r)) => (201, format!("{{\"reference\":\"{r}\"}}"), None),
            Ok(Stored::Full) => (429, "{\"error\":\"busy\"}".into(), Some(86_400 - at % 86_400)),
            Err(e) => {
                // The reason stays here; the app is only told to try later.
                eprintln!("hewn-feedback-server: could not store a report: {e}");
                refuse(500, "storage")
            }
        }
    }

    /// Answers `/v1/reports/status`: what became of the reports these secrets belong to.
    pub fn status(&self, body: &[u8], at: u64) -> Answer {
        if let Err(wait) = self.ask_limit.lock().unwrap().take(at) {
            return (429, "{\"error\":\"busy\"}".into(), Some(wait));
        }
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else { return refuse(400, "not-json") };
        let Some(secrets) = v.as_object().filter(|o| o.len() == 1).and_then(|o| o.get("secrets")).and_then(|s| s.as_array()) else { return refuse(400, "secrets") };
        if secrets.is_empty() || secrets.len() > MAX_SECRETS || !secrets.iter().all(|s| s.as_str().is_some_and(hex64)) {
            return refuse(400, "secrets");
        }
        let store = self.store.lock().unwrap();
        let reports: Vec<serde_json::Value> = secrets.iter().map(|s| store.status(&key_of(s.as_str().unwrap_or(""))).unwrap_or(serde_json::Value::Null)).collect();
        (200, serde_json::json!({ "reports": reports }).to_string(), None)
    }

    /// Answers `/v1/reports/delete`: the sender takes their report back.
    pub fn delete(&self, body: &[u8], at: u64) -> Answer {
        if let Err(wait) = self.ask_limit.lock().unwrap().take(at) {
            return (429, "{\"error\":\"busy\"}".into(), Some(wait));
        }
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else { return refuse(400, "not-json") };
        let Some(secret) = v.as_object().filter(|o| o.len() == 1).and_then(|o| o.get("secret")).and_then(|s| s.as_str()).filter(|s| hex64(s)) else { return refuse(400, "secret") };
        match self.store.lock().unwrap().remove_by_key(&key_of(secret)) {
            Ok(true) => (200, "{\"deleted\":true}".into(), None),
            Ok(false) => refuse(404, "not-found"),
            Err(e) => {
                eprintln!("hewn-feedback-server: could not delete a report: {e}");
                refuse(500, "storage")
            }
        }
    }

    /// The team sets what a sender is told: `{"state":"open","reply":"…"}`.
    fn set_status(&self, store: &mut Store, name: &str, body: &[u8], at: u64) -> Answer {
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else { return refuse(400, "not-json") };
        let Some(state) = v["state"].as_str().filter(|s| STATES.contains(s)) else { return refuse(400, "state") };
        let reply: String = v["reply"].as_str().unwrap_or("").chars().filter(|c| !c.is_control() || *c == '\n').collect();
        let reply = reply.trim();
        if reply.chars().count() > MAX_REPLY {
            return refuse(400, "reply");
        }
        match store.set_status(name, state, reply, at) {
            Ok(true) => (200, "{\"saved\":true}".into(), None),
            Ok(false) => refuse(404, "not-found"),
            Err(e) => {
                eprintln!("hewn-feedback-server: could not save a state: {e}");
                refuse(500, "storage")
            }
        }
    }

    /// Whether a request to a team address carries the team's key.
    fn team(&self, request: &Request) -> Result<(), Answer> {
        let Some(key) = self.team_key.as_deref() else { return Err(refuse(404, "not-found")) };
        let given = request.headers().iter().find(|h| h.field.equiv("Authorization")).map(|h| h.value.as_str().to_owned()).unwrap_or_default();
        if !same(given.strip_prefix("Bearer ").unwrap_or(""), key) {
            return Err(refuse(401, "key"));
        }
        Ok(())
    }

    /// One picture for the team's page, when that is what is asked for:
    /// `GET /team/reports/HF-…/pictures/N`.
    fn picture(&self, request: &Request) -> Option<Result<Vec<u8>, Answer>> {
        let path = request.url().split('?').next().unwrap_or("");
        let (name, n) = path.strip_prefix("/team/reports/")?.split_once("/pictures/")?;
        if *request.method() != Method::Get {
            return None;
        }
        if let Err(a) = self.team(request) {
            return Some(Err(a));
        }
        let n = n.parse::<usize>().ok().filter(|_| n.len() == 1 && store::reference(name));
        Some(n.and_then(|n| self.store.lock().unwrap().picture(name, n)).ok_or(refuse(404, "not-found")))
    }

    fn answer(&self, request: &mut Request) -> Answer {
        let path = request.url().split('?').next().unwrap_or("").to_owned();
        match (request.method(), path.as_str()) {
            (Method::Get, "/v1/health") => (200, "{\"ok\":true}".into(), None),
            (Method::Post, "/v1/reports") => match body(request, MAX_BODY_PICTURES) {
                Ok(b) => self.report(&b, store::now()),
                Err(a) => a,
            },
            (Method::Post, "/v1/reports/status") => match body(request, MAX_ASK) {
                Ok(b) => self.status(&b, store::now()),
                Err(a) => a,
            },
            (Method::Post, "/v1/reports/delete") => match body(request, MAX_ASK) {
                Ok(b) => self.delete(&b, store::now()),
                Err(a) => a,
            },
            (_, p) if p == "/team/reports" || p.starts_with("/team/reports/") => {
                let method = request.method().clone();
                let method = &method;
                if let Err(a) = self.team(request) {
                    return a;
                }
                let name = p.strip_prefix("/team/reports").unwrap_or("").trim_start_matches('/').to_owned();
                if let (Method::Put, Some(n)) = (method, name.strip_suffix("/status").filter(|n| store::reference(n))) {
                    return match body(request, MAX_ASK) {
                        Ok(b) => self.set_status(&mut self.store.lock().unwrap(), n, &b, store::now()),
                        Err(a) => a,
                    };
                }
                let mut store = self.store.lock().unwrap();
                match (request.method(), name.as_str()) {
                    (Method::Get, "") => (200, serde_json::Value::Array(store.all()).to_string(), None),
                    (Method::Get, n) if store::reference(n) => match store.one(n) {
                        Some(r) => (200, r.to_string(), None),
                        None => refuse(404, "not-found"),
                    },
                    (Method::Delete, n) if store::reference(n) => match store.remove(n) {
                        Ok(true) => (200, "{\"deleted\":true}".into(), None),
                        Ok(false) => refuse(404, "not-found"),
                        Err(e) => {
                            eprintln!("hewn-feedback-server: could not delete a report: {e}");
                            refuse(500, "storage")
                        }
                    },
                    _ => refuse(404, "not-found"),
                }
            }
            (_, "/v1/reports") | (_, "/v1/reports/status") | (_, "/v1/reports/delete") | (_, "/v1/health") => refuse(405, "method"),
            _ => refuse(404, "not-found"),
        }
    }

    /// Takes requests until the server is closed. Run it on a few threads.
    pub fn serve(&self, server: &Server) {
        for mut request in server.incoming_requests() {
            let (status, body, wait) = match self.picture(&request) {
                Some(Ok(png)) => {
                    let response = Response::from_data(png)
                        .with_header(Header::from_bytes("Content-Type", "image/png").unwrap())
                        .with_header(Header::from_bytes("X-Content-Type-Options", "nosniff").unwrap())
                        .with_header(Header::from_bytes("Cache-Control", "no-store").unwrap());
                    let _ = request.respond(response);
                    continue;
                }
                Some(Err(a)) => a,
                None => self.answer(&mut request),
            };
            let mut response = Response::from_string(body)
                .with_status_code(status)
                .with_header(Header::from_bytes("Content-Type", "application/json").unwrap())
                .with_header(Header::from_bytes("Cache-Control", "no-store").unwrap());
            if let Some(s) = wait {
                response = response.with_header(Header::from_bytes("Retry-After", s.to_string()).unwrap());
            }
            if status == 405 {
                response = response.with_header(Header::from_bytes("Allow", if request.url().starts_with("/v1/health") { "GET" } else { "POST" }).unwrap());
            }
            // A sender that went away is not an error worth a line.
            let _ = request.respond(response);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_limit_opens_again_with_the_next_minute() {
        let mut l = Limit::new(2);
        assert_eq!(l.take(120), Ok(()));
        assert_eq!(l.take(130), Ok(()));
        assert_eq!(l.take(135), Err(45));
        assert_eq!(l.take(180), Ok(()));
    }

    #[test]
    fn reports_with_pictures_have_a_limit_for_the_minute_and_one_for_the_day() {
        let mut l = PictureLimits::new(1, 2);
        assert_eq!(l.take(0), Ok(()));
        assert_eq!(l.take(10), Err(50));
        assert_eq!(l.take(60), Ok(()));
        assert_eq!(l.take(120), Err(86_400 - 120));
        assert_eq!(l.take(86_400), Ok(()));
    }
}
