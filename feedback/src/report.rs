//! What a report must look like to be accepted (Feedback Send, formats 1 to 4).
//!
//! Format 2 is format 1 with one more field that may be left out:
//! `status_key`, the SHA-256 of a secret only the sender's computer keeps.
//! With it the sender can later ask for the report's state or delete it.
//!
//! Format 3 is format 2 with one more field that may be left out:
//! `pictures`, one to three screenshots (see `picture`). They are kept
//! beside the report as files, not in it.
//!
//! Format 4 is format 3 with one more field that may be left out:
//! `texts`, one to three text files, each a name and its text. They are
//! part of the stored report. The name is a label and never a path.
//!
//! A report is checked and either stored as it arrived or refused.
//! It is never rewritten. Things a person triaging should look at are
//! recorded beside it as flags.

use serde_json::{Map, Value};

/// The largest request body accepted without pictures, in bytes.
pub const MAX_BODY: usize = 64 * 1024;
/// The largest request body of a report in format 3, in bytes.
pub const MAX_BODY_PICTURES: usize = 4_500_000;
/// The largest request body of a report with text files and no pictures, in bytes.
pub const MAX_BODY_TEXTS: usize = 500_000;
/// The most text files one report may carry.
pub const MAX_TEXTS: usize = 3;
/// The largest text file, in bytes.
pub const MAX_TEXT: usize = 65_536;
/// The longest name of a text file, in characters.
pub const MAX_TEXT_NAME: usize = 64;
/// The longest title, in characters.
pub const MAX_TITLE: usize = 200;
/// The names a detail may have. Feedback sends only parts the person
/// left switched On; anything else is refused, so a changed client
/// cannot add its own.
pub const DETAIL_NAMES: &[&str] = &["versions", "computer", "recent-errors"];

const FIELDS: &[&str] = &["format", "type", "about", "title", "happened", "expected", "details", "language", "attempt"];

/// 64 lowercase hexadecimal characters: a secret, or the SHA-256 of one.
pub fn hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Why a report was refused. The word goes back to the app.
#[derive(Debug, PartialEq, Eq)]
pub struct Refused(pub &'static str);

/// A report that passed every check.
#[derive(Debug)]
pub struct Accepted {
    /// The report exactly as its fields arrived.
    pub report: Map<String, Value>,
    pub attempt: String,
    pub flags: Vec<&'static str>,
    /// What lets the sender ask about this report later, if they sent it.
    pub status_key: Option<String>,
    /// The screenshots sent with it, each a checked PNG file.
    pub pictures: Vec<Vec<u8>>,
}

fn text<'a>(o: &'a Map<String, Value>, key: &'static str, missing: &'static str) -> Result<&'a str, Refused> {
    o.get(key).and_then(Value::as_str).ok_or(Refused(missing))
}

fn word(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// A language tag such as `en`, `ru` or `pt-BR`.
fn language(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 35
        && s.split('-').all(|p| !p.is_empty() && p.len() <= 8 && p.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// Checks a request body. `Ok` means it may be stored.
pub fn check(body: &[u8]) -> Result<Accepted, Refused> {
    if body.len() > MAX_BODY_PICTURES {
        return Err(Refused("too-large"));
    }
    let value: Value = serde_json::from_slice(body).map_err(|_| Refused("not-json"))?;
    let Value::Object(mut o) = value else { return Err(Refused("not-an-object")) };
    let format = o.get("format").and_then(Value::as_u64);
    let Some(format @ 1..=4) = format else { return Err(Refused("format")) };
    // Only a report that may carry pictures or text files may be large,
    // and without pictures it has a limit of its own.
    let most = match format {
        1 | 2 => MAX_BODY,
        4 if !o.contains_key("pictures") => MAX_BODY_TEXTS,
        _ => MAX_BODY_PICTURES,
    };
    if body.len() > most {
        return Err(Refused("too-large"));
    }
    if o.keys().any(|k| !FIELDS.contains(&k.as_str()) && !(format >= 2 && k == "status_key") && !(format >= 3 && k == "pictures") && !(format >= 4 && k == "texts")) {
        return Err(Refused("unknown-field"));
    }
    // Taken out first, so the checks below do not carry megabytes along.
    let pictures = o.remove("pictures");
    // Kept beside the report, not in it.
    let status_key = match o.remove("status_key") {
        None => None,
        Some(Value::String(k)) if hex64(&k) => Some(k),
        Some(_) => return Err(Refused("status-key")),
    };
    if !matches!(text(&o, "type", "type")?, "problem" | "idea") {
        return Err(Refused("type"));
    }
    if !word(text(&o, "about", "about")?, 40) {
        return Err(Refused("about"));
    }
    let title = text(&o, "title", "title")?;
    if title.trim().is_empty() || title.chars().count() > MAX_TITLE || title.contains('\n') {
        return Err(Refused("title"));
    }
    if text(&o, "happened", "happened")?.trim().is_empty() {
        return Err(Refused("happened"));
    }
    text(&o, "expected", "expected")?;
    if !language(text(&o, "language", "language")?) {
        return Err(Refused("language"));
    }
    let attempt = text(&o, "attempt", "attempt")?.to_owned();
    if attempt.len() != 32 || !attempt.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err(Refused("attempt"));
    }
    let details = o.get("details").and_then(Value::as_array).ok_or(Refused("details"))?;
    let mut seen = Vec::new();
    for d in details {
        let d = d.as_object().ok_or(Refused("details"))?;
        if d.len() != 2 {
            return Err(Refused("details"));
        }
        let name = d.get("name").and_then(Value::as_str).ok_or(Refused("details"))?;
        d.get("text").and_then(Value::as_str).ok_or(Refused("details"))?;
        if !DETAIL_NAMES.contains(&name) || seen.contains(&name) {
            return Err(Refused("detail-name"));
        }
        seen.push(name);
    }
    if let Some(t) = o.get("texts") {
        texts(t)?;
    }
    // Last, so a report refused for another reason costs no decoding.
    let pictures = match pictures {
        Some(p) => crate::picture::check(&p)?,
        None => Vec::new(),
    };
    let flags = flags(&o);
    // The attempt only stops a repeated press being stored twice. It is
    // kept apart for a day and is not part of the stored report.
    o.remove("attempt");
    Ok(Accepted { report: o, attempt, flags, status_key, pictures })
}

/// Checks the `texts` field: one to three text files.
fn texts(value: &Value) -> Result<(), Refused> {
    let list = value.as_array().filter(|l| (1..=MAX_TEXTS).contains(&l.len())).ok_or(Refused("texts"))?;
    let mut files = Vec::new();
    for t in list {
        let t = t.as_object().filter(|t| t.len() == 2).ok_or(Refused("texts"))?;
        let name = t.get("name").and_then(Value::as_str).ok_or(Refused("texts"))?;
        let text = t.get("text").and_then(Value::as_str).ok_or(Refused("texts"))?;
        files.push((name, text));
    }
    let mut seen: Vec<String> = Vec::new();
    for (name, _) in &files {
        let fine = !name.is_empty() && name.len() <= MAX_TEXT_NAME && !name.starts_with('.') && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        let lower = name.to_ascii_lowercase();
        if !fine || seen.contains(&lower) {
            return Err(Refused("text-name"));
        }
        seen.push(lower);
    }
    for (_, text) in &files {
        if text.trim().is_empty() || text.len() > MAX_TEXT {
            return Err(Refused("text-size"));
        }
        // Newline and tab only: no carriage return, no escape, nothing unseen.
        if text.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\t')) {
            return Err(Refused("text-characters"));
        }
    }
    Ok(())
}

fn all_text(o: &Map<String, Value>) -> String {
    let mut s = String::new();
    for key in ["title", "happened", "expected"] {
        s.push_str(o.get(key).and_then(Value::as_str).unwrap_or(""));
        s.push('\n');
    }
    for d in ["details", "texts"].iter().flat_map(|k| o.get(*k).and_then(Value::as_array).into_iter().flatten()) {
        s.push_str(d.get("text").and_then(Value::as_str).unwrap_or(""));
        s.push('\n');
    }
    s
}

/// Things worth a second look by the person triaging. Nothing is removed.
fn flags(o: &Map<String, Value>) -> Vec<&'static str> {
    let s = all_text(o);
    let mut f = Vec::new();
    if s.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\t' | '\r')) {
        f.push("control-characters");
    }
    if s.split(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '(' | ')' | ',' | ';')).any(looks_like_email) {
        f.push("email-address");
    }
    if s.contains("http://") || s.contains("https://") {
        f.push("link");
    }
    if s.split(|c: char| !(c.is_ascii_digit() || c == '.')).any(looks_like_ipv4) {
        f.push("network-address");
    }
    f
}

fn looks_like_email(w: &str) -> bool {
    match w.split_once('@') {
        Some((a, b)) => !a.is_empty() && b.contains('.') && !b.starts_with('.') && !b.ends_with('.') && !b.contains('@'),
        None => false,
    }
}

fn looks_like_ipv4(w: &str) -> bool {
    let parts: Vec<&str> = w.split('.').collect();
    parts.len() == 4 && parts.iter().all(|p| !p.is_empty() && p.len() <= 3 && p.parse::<u16>().is_ok_and(|n| n <= 255))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    pub fn good() -> Value {
        json!({
            "format": 1, "type": "problem", "about": "files",
            "title": "Files does not show a new folder",
            "happened": "I made a folder and it did not appear.",
            "expected": "The folder appears.",
            "details": [{"name": "versions", "text": "Hewn OS 1.0.0-dev"}],
            "language": "en", "attempt": "0123456789abcdef0123456789abcdef"
        })
    }

    fn with(key: &str, v: Value) -> Vec<u8> {
        let mut g = good();
        g[key] = v;
        g.to_string().into_bytes()
    }

    fn refused(body: &[u8]) -> &'static str {
        check(body).unwrap_err().0
    }

    #[test]
    fn a_good_report_is_kept_as_it_arrived() {
        let a = check(good().to_string().as_bytes()).unwrap();
        assert_eq!(a.attempt, "0123456789abcdef0123456789abcdef");
        assert!(a.flags.is_empty());
        assert!(!a.report.contains_key("attempt"));
        let mut want = good();
        want.as_object_mut().unwrap().remove("attempt");
        assert_eq!(Value::Object(a.report), want);
    }

    #[test]
    fn an_idea_without_details_or_expected_text_is_fine() {
        let mut g = good();
        g["type"] = json!("idea");
        g["expected"] = json!("");
        g["details"] = json!([]);
        g["language"] = json!("pt-BR");
        assert!(check(g.to_string().as_bytes()).is_ok());
    }

    #[test]
    fn what_is_not_a_report_is_refused() {
        assert_eq!(refused(b"hello"), "not-json");
        assert_eq!(refused(b"[1]"), "not-an-object");
        assert_eq!(refused(&vec![b' '; MAX_BODY_PICTURES + 1]), "too-large");
        assert_eq!(refused(&with("happened", json!("x".repeat(MAX_BODY)))), "too-large");
    }

    #[test]
    fn nothing_extra_may_ride_along() {
        assert_eq!(refused(&with("machine", json!("abc"))), "unknown-field");
        assert_eq!(refused(&with("email", json!("a@b.c"))), "unknown-field");
        assert_eq!(refused(&with("details", json!([{"name": "serial", "text": "x"}]))), "detail-name");
        assert_eq!(refused(&with("details", json!([{"name": "versions", "text": "x", "id": 1}]))), "details");
        assert_eq!(refused(&with("details", json!([{"name": "versions", "text": "x"}, {"name": "versions", "text": "y"}]))), "detail-name");
    }

    #[test]
    fn each_field_is_checked() {
        assert_eq!(refused(&with("format", json!(5))), "format");
        assert_eq!(refused(&with("format", json!(0))), "format");
        assert_eq!(refused(&with("type", json!("praise"))), "type");
        assert_eq!(refused(&with("about", json!("Files!"))), "about");
        assert_eq!(refused(&with("title", json!("  "))), "title");
        assert_eq!(refused(&with("title", json!("a\nb"))), "title");
        assert_eq!(refused(&with("title", json!("я".repeat(MAX_TITLE + 1)))), "title");
        assert!(check(&with("title", json!("я".repeat(MAX_TITLE)))).is_ok());
        assert_eq!(refused(&with("happened", json!(""))), "happened");
        assert_eq!(refused(&with("expected", json!(5))), "expected");
        assert_eq!(refused(&with("language", json!("en_US"))), "language");
        assert_eq!(refused(&with("attempt", json!("123"))), "attempt");
        assert_eq!(refused(&with("attempt", json!("0123456789ABCDEF0123456789ABCDEF"))), "attempt");
        assert_eq!(refused(&with("details", json!("none"))), "details");
    }

    #[test]
    fn private_looking_text_is_flagged_and_left_alone() {
        let body = with("happened", json!("Write to me at someone@example.org, my router is 192.168.1.1, see https://example.org\u{7}"));
        let a = check(&body).unwrap();
        assert_eq!(a.flags, ["control-characters", "email-address", "link", "network-address"]);
        assert!(a.report["happened"].as_str().unwrap().contains("someone@example.org"));
    }

    #[test]
    fn format_two_may_carry_a_status_key_and_format_one_may_not() {
        let key = "ab".repeat(32);
        assert_eq!(refused(&with("status_key", json!(key))), "unknown-field");
        let mut g = good();
        g["format"] = json!(2);
        assert!(check(g.to_string().as_bytes()).unwrap().status_key.is_none());
        g["status_key"] = json!(key);
        let a = check(g.to_string().as_bytes()).unwrap();
        assert_eq!(a.status_key.as_deref(), Some(key.as_str()));
        assert!(!a.report.contains_key("status_key"));
        for bad in [json!("abc"), json!("AB".repeat(32)), json!(5), json!("g".repeat(64))] {
            g["status_key"] = bad;
            assert_eq!(refused(g.to_string().as_bytes()), "status-key");
        }
    }

    #[test]
    fn format_three_may_carry_pictures_and_the_others_may_not() {
        use crate::picture::{sample, to_base64};
        let p = to_base64(&sample(8, 8));
        assert_eq!(refused(&with("pictures", json!([p]))), "unknown-field");
        let mut g = good();
        g["format"] = json!(2);
        g["pictures"] = json!([p]);
        assert_eq!(refused(g.to_string().as_bytes()), "unknown-field");
        g["format"] = json!(3);
        let a = check(g.to_string().as_bytes()).unwrap();
        assert_eq!(a.pictures, [sample(8, 8)]);
        assert!(!a.report.contains_key("pictures") && a.status_key.is_none());
        // With a key, and without pictures at all.
        g["status_key"] = json!("ab".repeat(32));
        assert!(check(g.to_string().as_bytes()).unwrap().status_key.is_some());
        g.as_object_mut().unwrap().remove("pictures");
        assert!(check(g.to_string().as_bytes()).unwrap().pictures.is_empty());
        // Format 3 may be large, but only up to its own limit.
        let big = to_base64(&sample(590, 590));
        assert!(big.len() > MAX_BODY);
        g["pictures"] = json!([big, big, big]);
        assert_eq!(check(g.to_string().as_bytes()).unwrap().pictures.len(), 3);
        for (bad, word) in [(json!([]), "pictures"), (json!(["****"]), "picture-encoding"), (json!([to_base64(b"text")]), "picture-format")] {
            g["pictures"] = bad;
            assert_eq!(refused(g.to_string().as_bytes()), word);
        }
        // Another fault is named first.
        g["title"] = json!("");
        assert_eq!(refused(g.to_string().as_bytes()), "title");
    }

    #[test]
    fn format_four_may_carry_text_files_and_the_others_may_not() {
        let file = json!([{"name": "sshd_config", "text": "Port 22\n\tPermitRootLogin no\n"}]);
        let mut g = good();
        g["format"] = json!(3);
        g["texts"] = file.clone();
        assert_eq!(refused(g.to_string().as_bytes()), "unknown-field");
        g["format"] = json!(4);
        let a = check(g.to_string().as_bytes()).unwrap();
        assert_eq!(a.report["texts"], file);
        assert!(a.flags.is_empty() && a.pictures.is_empty());
        // Format 4 without any, and with pictures as well.
        let mut plain = good();
        plain["format"] = json!(4);
        assert!(check(plain.to_string().as_bytes()).is_ok());
        g["pictures"] = json!([crate::picture::to_base64(&crate::picture::sample(4, 4))]);
        let a = check(g.to_string().as_bytes()).unwrap();
        assert!(a.pictures.len() == 1 && a.report.contains_key("texts") && !a.report.contains_key("pictures"));
        g.as_object_mut().unwrap().remove("pictures");

        let t = |name: &str, text: &str| json!({"name": name, "text": text});
        let mut word = |v: Value| {
            g["texts"] = v;
            check(g.to_string().as_bytes()).map(|_| "").unwrap_or_else(|r| r.0)
        };
        assert_eq!(word(json!([t("a.txt", "x"), t("b.conf", "y"), t("c_1-2.log", "z")])), "");
        assert_eq!(word(json!([t(&"n".repeat(64), &"я".repeat(MAX_TEXT / 2))])), "");
        for bad in [json!([]), json!("x"), json!([t("a", "x"), t("b", "x"), t("c", "x"), t("d", "x")]), json!([{"name": "a"}]), json!([{"name": "a", "text": "x", "path": "/"}]), json!([{"name": 1, "text": "x"}]), json!(["a"])] {
            assert_eq!(word(bad), "texts");
        }
        for name in ["", ".bashrc", "..", "a/b", "a b", "ä.txt", "a\\b", &"n".repeat(65)] {
            assert_eq!(word(json!([t(name, "x")])), "text-name", "{name}");
        }
        assert_eq!(word(json!([t("Notes.txt", "x"), t("notes.TXT", "y")])), "text-name");
        assert_eq!(word(json!([t("a", "")])), "text-size");
        assert_eq!(word(json!([t("a", " \n\t")])), "text-size");
        assert_eq!(word(json!([t("a", &"x".repeat(MAX_TEXT + 1))])), "text-size");
        for text in ["a\r\nb", "a\u{0}b", "a\u{1b}[31m", "a\u{7f}", "a\u{85}b"] {
            assert_eq!(word(json!([t("a", text)])), "text-characters", "{text:?}");
        }
        // What looks private in a text file is flagged like the rest.
        g["texts"] = json!([t("hosts", "192.168.1.1 router\nadmin@example.org")]);
        assert_eq!(check(g.to_string().as_bytes()).unwrap().flags, ["email-address", "network-address"]);
        // Without pictures the body has its own limit; with them, the larger one.
        g["happened"] = json!("x".repeat(MAX_BODY_TEXTS));
        assert_eq!(refused(g.to_string().as_bytes()), "too-large");
        g["pictures"] = json!([crate::picture::to_base64(&crate::picture::sample(4, 4))]);
        assert!(check(g.to_string().as_bytes()).is_ok());
    }

    #[test]
    fn versions_are_not_mistaken_for_addresses() {
        let a = check(&with("happened", json!("Hewn 1.0.0 with kernel 6.12.0 and user@host"))).unwrap();
        assert!(a.flags.is_empty(), "{:?}", a.flags);
    }
}
