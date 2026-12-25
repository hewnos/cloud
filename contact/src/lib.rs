//! Hewn's contact form service.
//!
//! The first POST to /contact/send returns a verification form. Only a
//! verified submission is handed to Postal as one email to Hewn.
//! The final answer is a redirect to a page of the website that says
//! whether it was sent. Nothing is written to disk and nothing is
//! logged about a message: not its text, not the sender's email
//! address. This program is not told the address of the computer that
//! sent the form: it listens on this machine only, behind a web server
//! that passes the request on without it.

mod outward;
pub mod form;
pub mod mail;
mod verification;

use std::io::Read;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tiny_http::{Header, Method, Request, Response, Server};

use form::{MAX_BODY, Message, Problem};

/// At most this many messages in a minute and in a day, from everyone together.
pub struct Limit {
    per_minute: u32,
    per_day: u32,
    minute: u64,
    day: u64,
    in_minute: u32,
    in_day: u32,
}

impl Limit {
    pub fn new(per_minute: u32, per_day: u32) -> Limit {
        Limit { per_minute, per_day, minute: 0, day: 0, in_minute: 0, in_day: 0 }
    }

    pub fn take(&mut self, at: u64) -> bool {
        if at / 60 != self.minute {
            self.minute = at / 60;
            self.in_minute = 0;
        }
        if at / 86_400 != self.day {
            self.day = at / 86_400;
            self.in_day = 0;
        }
        if self.in_minute >= self.per_minute || self.in_day >= self.per_day {
            return false;
        }
        self.in_minute += 1;
        self.in_day += 1;
        true
    }
}

/// Where the mail goes: a Postal server's address and key, and the two mailboxes.
pub struct Postal {
    pub url: String,
    pub key: String,
    pub from: String,
    pub to: String,
}

impl Postal {
    /// Hands one message to Postal. The error says what went wrong, without the message.
    pub fn send(&self, m: &Message) -> Result<(), String> {
        let name = if m.name.is_empty() { "(no name given)" } else { &m.name };
        let body = format!(
            "Sent with the contact form on hewnos.com.\n\nName: {name}\nEmail: {}\nAbout: {}\n\n{}\n",
            m.email, m.topic.1, m.text
        );
        let mail = serde_json::json!({
            "to": [self.to],
            "from": self.from,
            "reply_to": m.email,
            "subject": format!("[hewnos.com] {}", m.topic.1),
            "plain_body": body,
            "html_body": mail::html(m),
        });
        let answer = outward::agent().build().post(&format!("{}/api/v1/send/message", self.url.trim_end_matches('/')))
            .timeout(Duration::from_secs(15))
            .set("X-Server-API-Key", &self.key)
            .set("Content-Type", "application/json")
            .send_string(&mail.to_string())
            .map_err(|e| match e {
                ureq::Error::Status(code, _) => format!("the mail server answered {code}"),
                ureq::Error::Transport(t) => format!("the mail server was not reached: {}", t.kind()),
            })?;
        // Postal answers 200 also when it refuses; its own word says which.
        let said: serde_json::Value = answer
            .into_string()
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .ok_or("the mail server's answer was not understood".to_owned())?;
        match said["status"].as_str() {
            Some("success") => Ok(()),
            // Postal's own word for the reason, such as UnauthenticatedFromAddress. It names no person.
            other => Err(format!(
                "the mail server refused: {} ({})",
                other.unwrap_or("no status"),
                said["data"]["code"].as_str().unwrap_or("no reason given")
            )),
        }
    }
}

pub struct Service {
    pub postal: Postal,
    limit: Mutex<Limit>,
    checks: Mutex<verification::Checks>,
    /// The website's address, for the pages people are sent on to.
    pub site: String,
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

type HttpResponse = Response<std::io::Cursor<Vec<u8>>>;

impl Service {
    pub fn new(postal: Postal, limit: Limit, site: String) -> Self {
        Self { postal, limit: Mutex::new(limit), checks: Mutex::default(), site }
    }

    fn redirect(&self, page: &str) -> HttpResponse {
        Response::from_string("")
            .with_status_code(303)
            .with_header(Header::from_bytes("Location", format!("{}/contact/{page}/", self.site)).unwrap())
    }

    fn take(&self, body: &[u8]) -> HttpResponse {
        let form = match form::read(body) {
            Ok(form) => form,
            Err(Problem::Trap) => return self.redirect("sent"),
            Err(Problem::Missing) => return self.redirect("incomplete"),
        };
        let result = self.checks.lock().unwrap().check(&form, Instant::now());
        match result {
            Ok(Some(prompt)) => Response::from_string(prompt.page(&form))
                .with_header(Header::from_bytes("Content-Type", "text/html; charset=utf-8").unwrap()),
            Ok(None) => self.redirect(self.send(&form.message, now())),
            Err(_) => self.redirect("problem"),
        }
    }

    fn send(&self, message: &Message, at: u64) -> &'static str {
        if !self.limit.lock().unwrap().take(at) {
            return "busy";
        }
        match self.postal.send(message) {
            Ok(()) => "sent",
            Err(e) => {
                eprintln!("hewn-contact-server: a message was not sent: {e}");
                "problem"
            }
        }
    }

    fn answer(&self, request: &mut Request) -> Result<HttpResponse, u16> {
        let path = request.url().split('?').next().unwrap_or("").to_owned();
        match (request.method(), path.as_str()) {
            (Method::Post, "/contact/send") => {
                let form = request.headers().iter().any(|h| {
                    h.field.equiv("Content-Type")
                        && h.value.as_str().split(';').next().unwrap_or("").trim().eq_ignore_ascii_case("application/x-www-form-urlencoded")
                });
                if !form {
                    return Err(415);
                }
                if request.body_length().is_some_and(|n| n > MAX_BODY) {
                    return Err(413);
                }
                let mut body = Vec::new();
                if request.as_reader().take(MAX_BODY as u64 + 1).read_to_end(&mut body).is_err() || body.len() > MAX_BODY {
                    return Err(413);
                }
                Ok(self.take(&body))
            }
            (_, "/contact/send") => Err(405),
            _ => Err(404),
        }
    }

    /// Takes requests until the server is closed. Run it on a few threads.
    pub fn serve(&self, server: &Server) {
        for mut request in server.incoming_requests() {
            let response = match self.answer(&mut request) {
                Ok(response) => response,
                Err(status) => Response::from_string("").with_status_code(status),
            };
            let _ = request.respond(response.with_header(Header::from_bytes("Cache-Control", "no-store").unwrap()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_limit_counts_minutes_and_days() {
        let mut l = Limit::new(2, 3);
        assert!(l.take(100));
        assert!(l.take(101));
        assert!(!l.take(102));
        assert!(l.take(170));
        assert!(!l.take(240), "the day's three are used");
        assert!(l.take(86_400 + 5));
    }
}
