//! Counts page views of Hewn's website, on the server.
//!
//! The web server tells this program about each request it answered,
//! as one line over a socket on this machine. This program keeps the
//! ones that are a person opening a page and passes on, to an analytics
//! service (Matomo): the page's address, the site the person came from,
//! the browser's own description of itself, and a visitor number.
//!
//! When it has a list of places, it also looks up where the address is,
//! as far as the town, here on this machine, and passes on the place.
//!
//! What it never does: run anything in the visitor's browser, set a
//! cookie, keep a visitor's network address, or pass that address on.
//! The visitor number is made from the address, the browser's
//! description and a random value that is thrown away every day (UTC)
//! and never written down, so the same person gets another number the
//! next day and nobody can turn a number back into an address.
//!
//! A browser that says it does not want to be tracked (Global Privacy
//! Control or Do Not Track) is not counted at all.

mod outward;
pub mod places;

use std::time::Duration;

use places::{Place, Places};

use serde_json::Value;
use sha2::{Digest, Sha256};

/// One page view, as it is passed on.
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct View {
    /// The page, without anything after a question mark.
    pub url: String,
    /// Where the person came from, without anything after a question mark. Empty if unknown or the site itself.
    pub from: String,
    /// The browser's description of itself.
    pub browser: String,
    /// The day's visitor number: 16 hexadecimal digits.
    pub visitor: String,
    /// Whether this is a file being downloaded, not a page being opened.
    pub download: bool,
    /// Where the visitor is, as far as the town. Empty if unknown.
    pub place: Place,
}

/// What a downloaded file's name ends with: install images and the like.
const DOWNLOADS: [&str; 7] = [".iso", ".img", ".xz", ".zst", ".zip", ".gz", ".torrent"];

/// The random value of the day. It lives in memory only.
pub struct Salt {
    day: u64,
    value: [u8; 32],
}

impl Salt {
    pub fn new(at: u64) -> Salt {
        let mut value = [0u8; 32];
        getrandom::fill(&mut value).expect("no random numbers");
        Salt { day: at / 86_400, value }
    }

    /// The visitor number for an address and a browser at this moment.
    pub fn visitor(&mut self, at: u64, address: &str, browser: &str) -> String {
        if at / 86_400 != self.day {
            *self = Salt::new(at);
        }
        let mut h = Sha256::new();
        h.update(self.value);
        h.update(address.as_bytes());
        h.update([0]);
        h.update(browser.as_bytes());
        h.finalize()[..8].iter().map(|b| format!("{b:02x}")).collect()
    }
}

fn header<'a>(headers: &'a Value, name: &str) -> &'a str {
    headers.as_object().into_iter().flatten().find(|(k, _)| k.eq_ignore_ascii_case(name)).and_then(|(_, v)| v[0].as_str()).unwrap_or("")
}

/// An address without what follows a question mark or a hash sign, and
/// without control characters. At most 500 characters.
fn plain(address: &str) -> String {
    address.split(['?', '#']).next().unwrap_or("").chars().filter(|c| !c.is_control()).take(500).collect()
}

/// Reads one line of the web server's request log. `Some` when it is a
/// person opening a page of `host` and they have not asked not to be counted.
pub fn view(line: &str, host: &str, salt: &mut Salt, places: &Places, at: u64) -> Option<View> {
    let v: Value = serde_json::from_str(line).ok()?;
    let r = &v["request"];
    if r["method"] != "GET" || v["status"] != 200 || r["host"].as_str()? != host {
        return None;
    }
    let path = plain(r["uri"].as_str()?);
    if !path.starts_with('/') {
        return None;
    }
    let download = DOWNLOADS.iter().any(|d| path.to_ascii_lowercase().ends_with(d));
    if !download && !header(&v["resp_headers"], "Content-Type").starts_with("text/html") {
        return None;
    }
    let h = &r["headers"];
    if header(h, "Sec-GPC") == "1" || header(h, "DNT") == "1" {
        return None;
    }
    let browser: String = header(h, "User-Agent").chars().filter(|c| !c.is_control()).take(300).collect();
    if browser.is_empty() {
        return None;
    }
    let address = r["client_ip"].as_str().or(r["remote_ip"].as_str())?;
    let mut from = plain(header(h, "Referer"));
    let own = format!("https://{host}");
    if from == own || from.starts_with(&format!("{own}/")) || !(from.starts_with("https://") || from.starts_with("http://")) {
        from.clear();
    }
    Some(View { url: format!("{own}{path}"), from, visitor: salt.visitor(at, address, &browser), place: places.of(address), browser, download })
}

/// The form fields of one page view for Matomo's tracking address. The
/// service takes a place from us only with its access token.
pub fn fields(view: &View, site: u32, token: Option<&str>) -> Vec<(&'static str, String)> {
    let mut f = vec![
        ("idsite", site.to_string()),
        ("rec", "1".into()),
        ("apiv", "1".into()),
        ("send_image", "0".into()),
        ("url", view.url.clone()),
        ("_id", view.visitor.clone()),
        ("ua", view.browser.clone()),
        // No cookie exists; this tells the service not to expect one.
        ("cookie", "0".into()),
    ];
    if !view.from.is_empty() {
        f.push(("urlref", view.from.clone()));
    }
    if view.download {
        f.push(("download", view.url.clone()));
    }
    let p = &view.place;
    if let Some(token) = token.filter(|_| !p.country.is_empty()) {
        for (name, value) in [("country", &p.country), ("region", &p.region), ("city", &p.city), ("lat", &p.latitude), ("long", &p.longitude)] {
            if !value.is_empty() {
                f.push((name, value.clone()));
            }
        }
        f.push(("token_auth", token.to_owned()));
    }
    f
}

/// Passes one page view on. Errors are for the journal; nothing is tried again.
pub fn send(service: &str, site: u32, token: Option<&str>, view: &View) -> Result<(), String> {
    let agent = outward::agent().timeout(Duration::from_secs(6)).redirects(0).build();
    let f = fields(view, site, token);
    let pairs: Vec<(&str, &str)> = f.iter().map(|(k, v)| (*k, v.as_str())).collect();
    // The browser's description also goes as the request's own, which is what the service reads to leave out robots.
    match agent.post(&format!("{}/matomo.php", service.trim_end_matches('/'))).set("User-Agent", &view.browser).send_form(&pairs) {
        Ok(_) => Ok(()),
        Err(ureq::Error::Status(code, _)) => Err(format!("the analytics service answered {code}")),
        Err(_) => Err("the analytics service did not answer".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DAY: u64 = 1_797_033_600;

    fn line(change: impl Fn(&mut Value)) -> String {
        let mut v = json!({
            "status": 200,
            "request": {
                "method": "GET", "host": "hewnos.com", "uri": "/roadmap/?utm=x#who", "remote_ip": "203.0.113.7", "client_ip": "203.0.113.7",
                "headers": {"User-Agent": ["Mozilla/5.0 (X11; Linux x86_64) Firefox/140.0"], "Referer": ["https://example.org/post?id=5"]}
            },
            "resp_headers": {"Content-Type": ["text/html; charset=utf-8"]}
        });
        change(&mut v);
        v.to_string()
    }

    #[test]
    fn a_page_view_carries_no_address_and_no_question_part() {
        let mut salt = Salt::new(DAY);
        let v = view(&line(|_| {}), "hewnos.com", &mut salt, &Places::none(), DAY).unwrap();
        assert_eq!(v.url, "https://hewnos.com/roadmap/");
        assert_eq!(v.from, "https://example.org/post");
        assert_eq!(v.visitor.len(), 16);
        let all = format!("{:?} {:?}", v, fields(&v, 3, None));
        assert!(!all.contains("203.0.113") && !all.contains("utm") && !all.contains("id=5"));
        assert!(fields(&v, 3, None).contains(&("idsite", "3".into())));
    }

    #[test]
    fn what_is_not_a_person_opening_a_page_is_left_out() {
        let mut salt = Salt::new(DAY);
        let mut gone = |change: &dyn Fn(&mut Value)| view(&line(change), "hewnos.com", &mut salt, &Places::none(), DAY).is_none();
        assert!(gone(&|v| v["status"] = json!(404)));
        assert!(gone(&|v| v["request"]["method"] = json!("POST")));
        assert!(gone(&|v| v["request"]["host"] = json!("control.hewnos.com")));
        assert!(gone(&|v| v["resp_headers"]["Content-Type"] = json!(["text/css"])));
        assert!(gone(&|v| v["request"]["headers"]["User-Agent"] = json!([""])));
        assert!(gone(&|v| v["request"]["headers"]["Sec-Gpc"] = json!(["1"])));
        assert!(gone(&|v| v["request"]["headers"]["Dnt"] = json!(["1"])));
        assert!(!gone(&|_| {}));
        assert!(view("not json", "hewnos.com", &mut salt, &Places::none(), DAY).is_none());
    }

    #[test]
    fn a_downloaded_file_is_counted_as_a_download() {
        let mut salt = Salt::new(DAY);
        let l = line(|v| {
            v["request"]["uri"] = json!("/downloads/Hewn-1.0.ISO?mirror=2");
            v["resp_headers"]["Content-Type"] = json!(["application/octet-stream"]);
        });
        let v = view(&l, "hewnos.com", &mut salt, &Places::none(), DAY).unwrap();
        assert!(v.download);
        assert!(fields(&v, 8, None).contains(&("download", "https://hewnos.com/downloads/Hewn-1.0.ISO".into())));
        // A started download that was not answered whole (206) or a picture is not one.
        assert!(view(&line(|v| { v["request"]["uri"] = json!("/a.iso"); v["status"] = json!(206); }), "hewnos.com", &mut salt, &Places::none(), DAY).is_none());
        let page = view(&line(|_| {}), "hewnos.com", &mut salt, &Places::none(), DAY).unwrap();
        assert!(!page.download && !fields(&page, 8, None).iter().any(|(k, _)| *k == "download"));
    }

    #[test]
    fn the_place_goes_and_the_address_does_not() {
        let mut salt = Salt::new(DAY);
        let mut v = view(&line(|_| {}), "hewnos.com", &mut salt, &Places::none(), DAY).unwrap();
        // Without a place, or without a token, nothing about one is sent.
        assert!(!fields(&v, 8, Some("secret-token")).iter().any(|(k, _)| ["country", "city", "token_auth"].contains(k)));
        v.place = Place { country: "nl".into(), region: "NH".into(), city: "Amsterdam".into(), latitude: "52.37".into(), longitude: "4.89".into() };
        assert!(!fields(&v, 8, None).iter().any(|(k, _)| ["country", "region", "city", "lat", "long", "token_auth"].contains(k)));
        let f = fields(&v, 8, Some("secret-token"));
        for want in [("country", "nl"), ("region", "NH"), ("city", "Amsterdam"), ("lat", "52.37"), ("long", "4.89"), ("token_auth", "secret-token")] {
            assert!(f.contains(&(want.0, want.1.into())), "{want:?}");
        }
        assert!(!format!("{f:?}").contains("203.0.113") && !f.iter().any(|(k, _)| *k == "cip"));
        // A country alone is fine.
        v.place = Place { country: "nl".into(), ..Place::default() };
        let f = fields(&v, 8, Some("secret-token"));
        assert!(f.contains(&("country", "nl".into())) && !f.iter().any(|(k, _)| ["region", "city", "lat"].contains(k)));
    }

    #[test]
    fn the_site_itself_is_not_where_someone_came_from() {
        let mut salt = Salt::new(DAY);
        for from in ["https://hewnos.com/why/", "https://hewnos.com", "android-app://x", ""] {
            let v = view(&line(|v| v["request"]["headers"]["Referer"] = json!([from])), "hewnos.com", &mut salt, &Places::none(), DAY).unwrap();
            assert_eq!(v.from, "", "{from}");
            assert!(!fields(&v, 1, None).iter().any(|(k, _)| *k == "urlref"));
        }
    }

    #[test]
    fn the_visitor_number_holds_for_a_day_and_no_longer() {
        let mut salt = Salt::new(DAY);
        let a = salt.visitor(DAY + 10, "203.0.113.7", "Firefox");
        assert_eq!(salt.visitor(DAY + 80_000, "203.0.113.7", "Firefox"), a);
        assert_ne!(salt.visitor(DAY + 20, "203.0.113.8", "Firefox"), a);
        assert_ne!(salt.visitor(DAY + 20, "203.0.113.7", "Chrome"), a);
        assert_ne!(salt.visitor(DAY + 86_400, "203.0.113.7", "Firefox"), a);
        // Another start of the program is another random value.
        assert_ne!(Salt::new(DAY).visitor(DAY + 10, "203.0.113.7", "Firefox"), a);
    }

    #[test]
    fn a_view_reaches_the_service_as_a_form() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let at = format!("http://{}/", server.server_addr());
        let got = std::thread::spawn(move || {
            let mut r = server.recv().unwrap();
            let mut body = String::new();
            r.as_reader().read_to_string(&mut body).unwrap();
            let seen = (r.url().to_owned(), r.headers().iter().find(|h| h.field.equiv("User-Agent")).map(|h| h.value.to_string()), body);
            r.respond(tiny_http::Response::empty(204)).unwrap();
            seen
        });
        let v = View { url: "https://hewnos.com/".into(), from: "https://example.org/a b".into(), browser: "Firefox test".into(), visitor: "0123456789abcdef".into(), download: false, place: Place::default() };
        send(&at, 7, None, &v).unwrap();
        let (url, browser, body) = got.join().unwrap();
        assert_eq!(url, "/matomo.php");
        assert_eq!(browser.as_deref(), Some("Firefox test"));
        assert!(body.contains("idsite=7") && body.contains("_id=0123456789abcdef") && body.contains("url=https%3A%2F%2Fhewnos.com%2F") && body.contains("urlref=https%3A%2F%2Fexample.org%2Fa"), "{body}");
        assert!(!body.contains("token_auth") && !body.contains("country"));
        assert!(send("http://127.0.0.1:9", 7, None, &v).is_err());
    }
}
