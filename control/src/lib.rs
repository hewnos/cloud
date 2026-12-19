//! Hewn Mission Control.
//!
//! The project's own page for reading feedback reports and seeing
//! whether its services answer. People sign in with GitHub, and only
//! accounts an owner has put in the list get in; everyone else can ask.
//! Pages are plain HTML made here, with no scripts.

pub mod pages;
pub mod people;
pub mod reports;

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tiny_http::{Header, Method, Request, Response, Server};

use people::{Entry, Level, People};
use reports::Reports;

const MAX_BODY: usize = 16 * 1024;
/// How long a sign-in lasts.
const SESSION: u64 = 12 * 60 * 60;
/// How long the trip to GitHub and back may take.
const TRIP: u64 = 10 * 60;
/// How long an answer about the services is reused.
const CHECK_LIFE: u64 = 30;

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// The UTC day of a moment, as 2026-12-10.
pub fn day_name(secs: u64) -> String {
    // Howard Hinnant's days-to-civil.
    let z = (secs / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{:04}-{m:02}-{d:02}", yoe + era * 400 + i64::from(m <= 2))
}

fn minute_name(secs: u64) -> String {
    format!("{} {:02}:{:02}", day_name(secs), secs % 86_400 / 3600, secs % 3600 / 60)
}

/// Writes a file whole or not at all, readable only by this program's account.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("part");
    let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    fs::rename(&tmp, path)
}

fn token() -> String {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).expect("the system gives random bytes");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Compares two secrets without stopping at the first difference.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' => {
                let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8(out).ok()
}

/// The fields of a form or of an address's question part.
pub fn fields(s: &str) -> HashMap<String, String> {
    s.split('&')
        .filter_map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            Some((decode(k)?, decode(v)?))
        })
        .collect()
}

fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

pub struct Settings {
    /// This page's own address, such as https://control.hewnos.com.
    pub public: String,
    /// GitHub's addresses, and this page's name and secret there.
    pub github: String,
    pub github_api: String,
    pub client_id: String,
    pub client_secret: String,
    /// The feedback service's address and the key of its team addresses.
    pub feedback: String,
    pub feedback_key: String,
    /// The services to watch: a name and an address that answers when all is well.
    pub checks: Vec<(String, String)>,
}

struct Session {
    name: String,
    id: u64,
    /// Goes into every form, so another site cannot press this page's buttons.
    form: String,
    until: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Check {
    pub name: String,
    pub address: String,
    pub well: bool,
    pub said: String,
    pub millis: u128,
}

struct State {
    people: People,
    reports: Reports,
    sessions: HashMap<String, Session>,
    /// Trips to GitHub that have not come back yet.
    trips: HashMap<String, u64>,
    log: PathBuf,
}

impl State {
    /// One line in the record of what was done here: when, who, what.
    fn record(&self, at: u64, who: &str, what: &str) {
        let line = format!("{} {who} {what}\n", minute_name(at));
        if let Ok(mut f) = fs::OpenOptions::new().append(true).create(true).mode(0o600).open(&self.log) {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

pub struct Service {
    settings: Settings,
    state: Mutex<State>,
    checked: Mutex<(u64, Vec<Check>)>,
}

/// What goes back to the browser.
pub struct Answer {
    pub status: u16,
    pub kind: &'static str,
    pub body: String,
    /// A picture, sent in place of the text.
    pub data: Option<Vec<u8>>,
    pub location: Option<String>,
    pub cookies: Vec<String>,
}

impl Answer {
    fn page(status: u16, body: String) -> Answer {
        Answer { status, kind: "text/html; charset=utf-8", body, data: None, location: None, cookies: Vec::new() }
    }

    fn to(location: &str) -> Answer {
        Answer { status: 303, kind: "text/plain; charset=utf-8", body: String::new(), data: None, location: Some(location.into()), cookies: Vec::new() }
    }
}

/// Who is asking: the account, its level if it is in the list, and its form secret.
pub struct Who {
    pub name: String,
    pub id: u64,
    pub level: Option<Level>,
    pub form: String,
}

impl Service {
    pub fn open(settings: Settings, own: &Path, first_owner: &str) -> io::Result<Service> {
        fs::create_dir_all(own)?;
        let people = People::open(own, first_owner, &day_name(now()))?;
        let reports = Reports::open(&settings.feedback, &settings.feedback_key, own)?;
        let state = State { people, reports, sessions: HashMap::new(), trips: HashMap::new(), log: own.join("activity.log") };
        Ok(Service { settings, state: Mutex::new(state), checked: Mutex::new((0, Vec::new())) })
    }

    fn secure(&self) -> bool {
        self.settings.public.starts_with("https://")
    }

    fn cookie_name(&self, what: &str) -> String {
        // A __Host- cookie is only ever sent back to this exact address, over HTTPS.
        if self.secure() { format!("__Host-hewn-{what}") } else { format!("hewn-{what}") }
    }

    fn cookie(&self, what: &str, value: &str, seconds: u64) -> String {
        format!(
            "{}={value}; Path=/; Max-Age={seconds}; HttpOnly; SameSite=Lax{}",
            self.cookie_name(what),
            if self.secure() { "; Secure" } else { "" }
        )
    }

    fn read_cookie(&self, header: &str, what: &str) -> Option<String> {
        let name = self.cookie_name(what);
        header.split(';').filter_map(|c| c.trim().split_once('=')).find(|(k, _)| *k == name).map(|(_, v)| v.to_owned())
    }

    /// Asks every watched service once, all at the same time.
    pub fn checks(&self, at: u64) -> Vec<Check> {
        {
            let c = self.checked.lock().unwrap();
            if c.0 + CHECK_LIFE > at && !c.1.is_empty() {
                return c.1.clone();
            }
        }
        let asked: Vec<_> = self
            .settings
            .checks
            .iter()
            .cloned()
            .map(|(name, address)| {
                thread::spawn(move || {
                    let started = std::time::Instant::now();
                    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(5)).redirects(0).build();
                    let (well, said) = match agent.get(&address).call() {
                        Ok(r) => (r.status() < 400, format!("Answered {}", r.status())),
                        Err(ureq::Error::Status(code, _)) => (false, format!("Answered {code}")),
                        Err(ureq::Error::Transport(t)) => (false, format!("No answer: {}", t.kind())),
                    };
                    Check { name, address, well, said, millis: started.elapsed().as_millis() }
                })
            })
            .collect();
        let got: Vec<Check> = asked.into_iter().filter_map(|t| t.join().ok()).collect();
        *self.checked.lock().unwrap() = (at, got.clone());
        got
    }

    /// Asks GitHub who came back with this code: the account's name and number.
    fn github_account(&self, code: &str) -> Result<(String, u64), String> {
        let s = &self.settings;
        let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(15)).build();
        let said = agent
            .post(&format!("{}/login/oauth/access_token", s.github))
            .set("Accept", "application/json")
            .send_form(&[
                ("client_id", s.client_id.as_str()),
                ("client_secret", s.client_secret.as_str()),
                ("code", code),
                ("redirect_uri", &format!("{}/sign-in/back", s.public)),
            ])
            .map_err(|_| "GitHub did not take the sign-in")?
            .into_string()
            .map_err(|_| "GitHub's answer was not read")?;
        let v: serde_json::Value = serde_json::from_str(&said).map_err(|_| "GitHub's answer was not understood")?;
        let key = v["access_token"].as_str().ok_or("GitHub did not accept the sign-in")?;
        let said = agent
            .get(&format!("{}/user", s.github_api))
            .set("Authorization", &format!("Bearer {key}"))
            .set("Accept", "application/vnd.github+json")
            .set("User-Agent", "hewn-control-server")
            .call()
            .map_err(|_| "GitHub did not say who signed in")?
            .into_string()
            .map_err(|_| "GitHub's answer was not read")?;
        let v: serde_json::Value = serde_json::from_str(&said).map_err(|_| "GitHub's answer was not understood")?;
        let name = v["login"].as_str().and_then(people::account).ok_or("GitHub gave no account name")?;
        let id = v["id"].as_u64().ok_or("GitHub gave no account number")?;
        Ok((name, id))
    }

    fn who(&self, state: &mut State, cookies: &str, at: u64) -> Option<Who> {
        state.sessions.retain(|_, s| s.until > at);
        let key = self.read_cookie(cookies, "session")?;
        let s = state.sessions.get(&key)?;
        // The level is looked up each time, so taking someone out of the list works at once.
        let level = state.people.members.get(&s.name).filter(|m| m.id == Some(s.id)).map(|m| m.level);
        Some(Who { name: s.name.clone(), id: s.id, level, form: s.form.clone() })
    }

    /// Answers one request. `cookies` is the Cookie header, `body` a form.
    pub fn answer(&self, method: &Method, url: &str, cookies: &str, body: &str, at: u64) -> Answer {
        let (path, question) = url.split_once('?').unwrap_or((url, ""));
        let asked = fields(question);
        let form = fields(body);
        let get = *method == Method::Get;
        let post = *method == Method::Post;
        if !get && !post {
            return Answer::page(405, pages::problem(None, "That is not possible here."));
        }
        if get && path == "/style.css" {
            return Answer { status: 200, kind: "text/css; charset=utf-8", body: pages::STYLE.into(), data: None, location: None, cookies: Vec::new() };
        }

        // The trip to GitHub and back happens before anyone is known.
        if get && path == "/sign-in" {
            let mut state = self.state.lock().unwrap();
            state.trips.retain(|_, until| *until > at);
            if state.trips.len() > 500 {
                return Answer::page(503, pages::problem(None, "Too many sign-ins are under way. Try again in a few minutes."));
            }
            let trip = token();
            state.trips.insert(trip.clone(), at + TRIP);
            let s = &self.settings;
            let mut a = Answer::to(&format!(
                "{}/login/oauth/authorize?client_id={}&redirect_uri={}&state={trip}",
                s.github,
                encode(&s.client_id),
                encode(&format!("{}/sign-in/back", s.public))
            ));
            a.cookies.push(self.cookie("trip", &trip, TRIP));
            return a;
        }
        if get && path == "/sign-in/back" {
            let trip = asked.get("state").cloned().unwrap_or_default();
            let ours = self.read_cookie(cookies, "trip").unwrap_or_default();
            let known = {
                let mut state = self.state.lock().unwrap();
                state.trips.retain(|_, until| *until > at);
                !trip.is_empty() && same(&trip, &ours) && state.trips.remove(&trip).is_some()
            };
            let Some(code) = asked.get("code").filter(|_| known) else {
                return Answer::page(400, pages::problem(None, "That sign-in did not start here, or it took too long. Start again."));
            };
            // Not under the lock: this waits for GitHub.
            let (name, id) = match self.github_account(code) {
                Ok(x) => x,
                Err(e) => return Answer::page(502, pages::problem(None, &format!("{e}. Try again."))),
            };
            let mut state = self.state.lock().unwrap();
            match state.people.enter(&name, id) {
                Ok(Entry::Changed) => {
                    state.record(at, &name, "was refused: the name is in the list under another account number");
                    return Answer::page(403, pages::problem(None, "This account name is in the list, but for a different GitHub account. Ask an owner."));
                }
                Ok(Entry::Member(_)) => state.record(at, &name, "signed in"),
                Ok(Entry::Stranger) => {}
                Err(_) => return Answer::page(500, pages::problem(None, "The list of people could not be saved.")),
            }
            let key = token();
            state.sessions.insert(key.clone(), Session { name, id, form: token(), until: at + SESSION });
            let mut a = Answer::to("/");
            a.cookies.push(self.cookie("session", &key, SESSION));
            a.cookies.push(self.cookie("trip", "", 0));
            return a;
        }

        let mut state = self.state.lock().unwrap();
        let Some(who) = self.who(&mut state, cookies, at) else {
            return if get && path == "/" { Answer::page(200, pages::welcome()) } else { Answer::to("/") };
        };
        // Every button carries the session's own secret.
        if post && !form.get("form").is_some_and(|f| same(f, &who.form)) {
            return Answer::page(403, pages::problem(Some(&who), "That page was open too long. Go back, reload it and try again."));
        }
        if post && path == "/sign-out" {
            if let Some(key) = self.read_cookie(cookies, "session") {
                state.sessions.remove(&key);
            }
            let mut a = Answer::to("/");
            a.cookies.push(self.cookie("session", "", 0));
            return a;
        }
        let Some(level) = who.level else {
            if post && path == "/ask" {
                let note = form.get("note").map_or("", String::as_str);
                if let Ok(true) = state.people.ask(&who.name, who.id, note, &day_name(at)) {
                    state.record(at, &who.name, "asked to be let in");
                }
                return Answer::to("/");
            }
            let asked = state.people.asking.contains_key(&who.name);
            return if get && path == "/" { Answer::page(200, pages::outside(&who, asked)) } else { Answer::to("/") };
        };
        let day = day_name(at);
        let refuse = || Answer::page(403, pages::problem(Some(&who), "Your level does not include that."));
        let missing = || Answer::page(404, pages::problem(Some(&who), "There is nothing at that address."));
        let away = |e: &str| Answer::page(502, pages::problem(Some(&who), &format!("{e}.")));

        if get && path == "/" {
            // None: not this level's to see. Err: the feedback service is away.
            let counts = (level >= Level::Support).then(|| {
                state.reports.all().map(|all| ["new", "open", "done"].map(|s| all.iter().filter(|r| state.reports.state(&r.reference) == s).count()))
            });
            let waiting = if level == Level::Owner { state.people.asking.len() } else { 0 };
            drop(state);
            return Answer::page(200, pages::overview(&who, level, &self.checks(at), counts, waiting));
        }

        if let Some(rest) = path.strip_prefix("/reports") {
            if level < Level::Support {
                return refuse();
            }
            let parts: Vec<&str> = rest.split('/').filter(|p| !p.is_empty()).collect();
            return match (get, parts.as_slice()) {
                (true, []) => {
                    let show = asked.get("show").map_or("new", String::as_str);
                    let all = match state.reports.all() {
                        Ok(a) => a,
                        Err(e) => return away(&e),
                    };
                    let list: Vec<_> = all.into_iter().map(|r| (state.reports.state(&r.reference).to_owned(), r)).collect();
                    Answer::page(200, pages::reports(&who, level, show, &list))
                }
                (true, [name]) => match state.reports.one(name) {
                    Ok(Some(r)) => {
                        let mark = state.reports.marks.get(*name).cloned().unwrap_or_default();
                        Answer::page(200, pages::report(&who, level, &r, &mark))
                    }
                    Ok(None) => missing(),
                    Err(e) => away(&e),
                },
                (true, [name, "pictures", n]) => match state.reports.picture(name, n) {
                    Ok(Some(png)) => Answer { status: 200, kind: "image/png", body: String::new(), data: Some(png), location: None, cookies: Vec::new() },
                    Ok(None) => missing(),
                    Err(e) => away(&e),
                },
                (false, [name, "state"]) => {
                    let to = form.get("state").map_or("", String::as_str);
                    match state.reports.set_state(name, to) {
                        Ok(true) => {
                            state.record(at, &who.name, &format!("marked {name} as {to}"));
                            Answer::to(&format!("/reports/{name}"))
                        }
                        Ok(false) => missing(),
                        Err(e) => away(&e),
                    }
                }
                (false, [name, "reply"]) => match state.reports.reply(name, form.get("reply").map_or("", String::as_str)) {
                    Ok(true) => {
                        state.record(at, &who.name, &format!("wrote the reply to the sender of {name}"));
                        Answer::to(&format!("/reports/{name}"))
                    }
                    Ok(false) => Answer::page(400, pages::problem(Some(&who), "The reply was not saved. It can be at most 500 characters.")),
                    Err(e) => away(&e),
                },
                (false, [name, "note"]) => match state.reports.note(name, &who.name, &day, form.get("text").map_or("", String::as_str)) {
                    Ok(true) => {
                        state.record(at, &who.name, &format!("wrote a note on {name}"));
                        Answer::to(&format!("/reports/{name}"))
                    }
                    Ok(false) => Answer::to(&format!("/reports/{name}")),
                    Err(e) => away(&e),
                },
                (_, [name, "delete"]) => {
                    if level < Level::Maintainer {
                        return refuse();
                    }
                    if get {
                        return match state.reports.one(name) {
                            Ok(Some(r)) => Answer::page(200, pages::delete(&who, level, &r)),
                            Ok(None) => missing(),
                            Err(e) => away(&e),
                        };
                    }
                    match state.reports.delete(name) {
                        Ok(true) => {
                            state.record(at, &who.name, &format!("deleted {name}"));
                            Answer::to("/reports?show=all")
                        }
                        Ok(false) => missing(),
                        Err(e) => away(&e),
                    }
                }
                _ => missing(),
            };
        }

        if path == "/people" || path.starts_with("/people/") {
            if level < Level::Owner {
                return refuse();
            }
            if get && path == "/people" {
                return Answer::page(200, pages::people(&who, &state.people));
            }
            let Some(name) = form.get("name").and_then(|n| people::account(n)) else {
                return Answer::page(400, pages::problem(Some(&who), "That is not a GitHub account name."));
            };
            let done = match (post, path) {
                (true, "/people/set") => match form.get("level").and_then(|l| Level::read(l)) {
                    Some(l) => state.people.set(&name, l, &who.name, &day).map(|ok| ok.then(|| format!("gave {name} the level {}", l.word()))),
                    None => Ok(None),
                },
                (true, "/people/remove") => state.people.remove(&name).map(|ok| ok.then(|| format!("took {name} out of the list"))),
                _ => return missing(),
            };
            return match done {
                Ok(Some(what)) => {
                    // Whoever was taken out or changed signs in again.
                    state.sessions.retain(|_, s| s.name != name);
                    state.record(at, &who.name, &what);
                    Answer::to("/people")
                }
                Ok(None) => Answer::page(400, pages::problem(Some(&who), "That cannot be changed. The first owner comes from the settings and stays an owner.")),
                Err(_) => Answer::page(500, pages::problem(Some(&who), "The list of people could not be saved.")),
            };
        }

        if get && path == "/activity" {
            if level < Level::Owner {
                return refuse();
            }
            let text = fs::read_to_string(&state.log).unwrap_or_default();
            let lines: Vec<&str> = text.lines().rev().take(300).collect();
            return Answer::page(200, pages::activity(&who, &lines));
        }
        missing()
    }

    fn take(&self, request: &mut Request) -> Answer {
        let cookies: String =
            request.headers().iter().filter(|h| h.field.equiv("Cookie")).map(|h| h.value.as_str().to_owned()).collect::<Vec<_>>().join("; ");
        let mut body = String::new();
        if *request.method() == Method::Post {
            let form = request.headers().iter().any(|h| {
                h.field.equiv("Content-Type")
                    && h.value.as_str().split(';').next().unwrap_or("").trim().eq_ignore_ascii_case("application/x-www-form-urlencoded")
            });
            let mut bytes = Vec::new();
            let read = request.as_reader().take(MAX_BODY as u64 + 1).read_to_end(&mut bytes).is_ok();
            if !form || !read || bytes.len() > MAX_BODY {
                return Answer::page(400, pages::problem(None, "That form could not be read."));
            }
            body = String::from_utf8(bytes).unwrap_or_default();
        }
        let method = request.method().clone();
        let url = request.url().to_owned();
        self.answer(&method, &url, &cookies, &body, now())
    }

    /// Takes requests until the server is closed. Run it on a few threads.
    pub fn serve(&self, server: &Server) {
        const ALWAYS: [(&str, &str); 6] = [
            ("Cache-Control", "no-store"),
            ("Content-Security-Policy", "default-src 'none'; style-src 'self'; img-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'"),
            ("X-Content-Type-Options", "nosniff"),
            ("Referrer-Policy", "no-referrer"),
            ("X-Frame-Options", "DENY"),
            ("X-Robots-Tag", "noindex, nofollow"),
        ];
        for mut request in server.incoming_requests() {
            let a = self.take(&mut request);
            let mut response = Response::from_data(a.data.unwrap_or_else(|| a.body.into_bytes())).with_status_code(a.status).with_header(Header::from_bytes("Content-Type", a.kind).unwrap());
            for (k, v) in ALWAYS {
                response.add_header(Header::from_bytes(k, v).unwrap());
            }
            if let Some(l) = a.location {
                response.add_header(Header::from_bytes("Location", l).unwrap());
            }
            for c in a.cookies {
                response.add_header(Header::from_bytes("Set-Cookie", c).unwrap());
            }
            let _ = request.respond(response);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_and_minutes() {
        assert_eq!(day_name(0), "1970-01-01");
        assert_eq!(minute_name(1_796_893_200 + 5 * 60), "2026-12-10 09:05");
    }

    #[test]
    fn forms_and_secrets() {
        let f = fields("name=Some+One&note=a%26b%0Ac&empty=&bad=%zz");
        assert_eq!(f["name"], "Some One");
        assert_eq!(f["note"], "a&b\nc");
        assert_eq!(f["empty"], "");
        assert!(!f.contains_key("bad"));
        assert_eq!(encode("https://a.b/c d"), "https%3A%2F%2Fa.b%2Fc%20d");
        assert!(same("abc", "abc") && !same("abc", "abd") && !same("abc", "ab"));
        assert_ne!(token(), token());
        assert_eq!(token().len(), 64);
    }
}
