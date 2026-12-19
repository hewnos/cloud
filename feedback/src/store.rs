//! Where reports are kept: one file each, in a folder per day.
//!
//! A stored report holds the report, the day it arrived (UTC) and its
//! flags. No time of day and nothing about who sent it: this program is
//! never told the sender's address.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::report::Accepted;

/// How long a repeated press is recognized.
pub const ATTEMPT_LIFE: u64 = 24 * 60 * 60;
/// How long pictures and text files stay after a report is marked handled.
pub const ATTACHMENT_LIFE: u64 = 90 * 24 * 60 * 60;
/// Letters and digits that are not mistaken for each other when read aloud or typed.
const ALPHABET: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";

/// The UTC day of a moment, as (year, month, day).
pub fn day_of(secs: u64) -> (i64, u32, u32) {
    // Howard Hinnant's days-to-civil.
    let z = (secs / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

pub fn day_name(secs: u64) -> String {
    let (y, m, d) = day_of(secs);
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn new_reference() -> io::Result<String> {
    let mut b = [0u8; 6];
    getrandom::fill(&mut b).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(format!("HF-{}", b.iter().map(|x| ALPHABET[(x & 31) as usize] as char).collect::<String>()))
}

pub enum Stored {
    New(String),
    /// The same attempt arrived before; this is the reference it got then.
    Again(String),
    /// Today's limit is reached.
    Full,
}

pub struct Store {
    dir: PathBuf,
    per_day: usize,
    attempts: HashMap<String, (u64, String)>,
    today: (String, usize),
}

impl Store {
    pub fn open(dir: &Path, per_day: usize) -> io::Result<Store> {
        Store::open_at(dir, per_day, now())
    }

    /// As `open`, at a given moment.
    pub fn open_at(dir: &Path, per_day: usize, t: u64) -> io::Result<Store> {
        fs::create_dir_all(dir.join("reports"))?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        let mut s = Store { dir: dir.to_owned(), per_day, attempts: HashMap::new(), today: (String::new(), 0) };
        if let Ok(text) = fs::read_to_string(s.attempts_file()) {
            for line in text.lines() {
                let mut p = line.split(' ');
                if let (Some(at), Some(attempt), Some(reference)) = (p.next().and_then(|x| x.parse::<u64>().ok()), p.next(), p.next())
                    && at + ATTEMPT_LIFE > t
                {
                    s.attempts.insert(attempt.to_owned(), (at, reference.to_owned()));
                }
            }
        }
        s.write_attempts()?;
        Ok(s)
    }

    fn attempts_file(&self) -> PathBuf {
        self.dir.join("attempts")
    }

    fn write_attempts(&self) -> io::Result<()> {
        let text: String = self.attempts.iter().map(|(a, (at, r))| format!("{at} {a} {r}\n")).collect();
        write_private(&self.attempts_file(), text.as_bytes(), None)
    }

    fn count_today(&mut self, day: &str) -> usize {
        if self.today.0 != day {
            // Reports only: a report's pictures lie in the same folder.
            let n = fs::read_dir(self.dir.join("reports").join(day)).map_or(0, |d| d.flatten().filter(|f| f.path().extension().is_some_and(|e| e == "json")).count());
            self.today = (day.to_owned(), n);
        }
        self.today.1
    }

    /// Stores an accepted report, once per attempt.
    pub fn keep(&mut self, a: Accepted, at: u64) -> io::Result<Stored> {
        let before = self.attempts.len();
        self.attempts.retain(|_, (t, _)| *t + ATTEMPT_LIFE > at);
        if let Some((_, reference)) = self.attempts.get(&a.attempt) {
            return Ok(Stored::Again(reference.clone()));
        }
        let day = day_name(at);
        if self.count_today(&day) >= self.per_day {
            if self.attempts.len() != before {
                self.write_attempts()?;
            }
            return Ok(Stored::Full);
        }
        let folder = self.dir.join("reports").join(&day);
        fs::create_dir_all(&folder)?;
        let (reference, file) = loop {
            let r = new_reference()?;
            let f = folder.join(format!("{r}.json"));
            if !f.exists() {
                break (r, f);
            }
        };
        let mut stored = json!({ "reference": reference, "day": day, "flags": a.flags, "report": a.report });
        if let Some(key) = &a.status_key {
            stored["status_key"] = json!(key);
        }
        if !a.pictures.is_empty() {
            stored["pictures"] = json!(a.pictures.len());
        }
        let mut text = serde_json::to_string_pretty(&stored).map_err(io::Error::other)?;
        text.push('\n');
        // The file's own date says the day and nothing finer.
        let midnight = UNIX_EPOCH + Duration::from_secs(at - at % 86_400);
        // Pictures first: a report is never there without the pictures it names.
        let kept = (a.pictures.iter().zip(1..)).try_for_each(|(p, n)| write_private(&picture_file(&file, n), p, Some(midnight))).and_then(|()| write_private(&file, text.as_bytes(), Some(midnight)));
        if let Err(e) = kept {
            remove_pictures(&file);
            return Err(e);
        }
        self.today.1 += 1;
        // Remembered to the hour, so this list does not say when a report came.
        self.attempts.insert(a.attempt, (at - at % 3600, reference.clone()));
        self.write_attempts()?;
        Ok(Stored::New(reference))
    }
}

/// Compares two secrets without stopping at the first difference.
pub fn same(a: &str, b: &str) -> bool {
    !b.is_empty() && a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A report's reference: HF- and six letters or digits of the alphabet above.
pub fn reference(s: &str) -> bool {
    s.len() == 9 && s.starts_with("HF-") && s[3..].bytes().all(|b| ALPHABET.contains(&b))
}

impl Store {
    fn files(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for day in fs::read_dir(self.dir.join("reports")).into_iter().flatten().flatten() {
            for f in fs::read_dir(day.path()).into_iter().flatten().flatten() {
                let p = f.path();
                if p.extension().is_some_and(|e| e == "json") && p.file_stem().and_then(|s| s.to_str()).is_some_and(reference) {
                    out.push(p);
                }
            }
        }
        out
    }

    fn read(p: &Path) -> Option<Value> {
        serde_json::from_str(&fs::read_to_string(p).ok()?).ok()
    }

    /// A stored report as the team's page gets it: without the sender's
    /// status key, and with a word on whether the sender can ask about it.
    fn for_team(mut v: Value) -> Value {
        let followed = v.as_object_mut().and_then(|o| o.remove("status_key")).is_some();
        v["followed"] = json!(followed);
        v
    }

    /// Every stored report, for the team's page.
    pub fn all(&self) -> Vec<Value> {
        self.files().iter().filter_map(|p| Store::read(p)).map(Store::for_team).collect()
    }

    fn file_of(&self, name: &str) -> Option<PathBuf> {
        self.files().into_iter().find(|p| p.file_stem().is_some_and(|s| s == name))
    }

    pub fn one(&self, name: &str) -> Option<Value> {
        Store::read(&self.file_of(name)?).map(Store::for_team)
    }

    /// The report a sender's key belongs to.
    fn by_key(&self, key: &str) -> Option<Value> {
        self.files().iter().filter_map(|p| Store::read(p)).find(|v| v["status_key"].as_str().is_some_and(|k| same(k, key)))
    }

    /// One of a report's pictures, counted from 1, for the team's page.
    pub fn picture(&self, name: &str, n: usize) -> Option<Vec<u8>> {
        let p = self.file_of(name)?;
        let count = Store::read(&p)?["pictures"].as_u64().unwrap_or(0) as usize;
        if n == 0 || n > count {
            return None;
        }
        fs::read(picture_file(&p, n)).ok()
    }

    /// What a sender is told about their report: its state and the team's reply.
    pub fn status(&self, key: &str) -> Option<Value> {
        let v = self.by_key(key)?;
        let s = &v["status"];
        Some(json!({
            "reference": v["reference"],
            "state": s["state"].as_str().unwrap_or("new"),
            "reply": s["reply"].as_str().unwrap_or(""),
            "day": s["day"].as_str().or(v["day"].as_str()).unwrap_or(""),
        }))
    }

    /// The team sets what the sender is told. The report itself is not touched.
    pub fn set_status(&mut self, name: &str, state: &str, reply: &str, at: u64) -> io::Result<bool> {
        let Some(p) = self.file_of(name) else { return Ok(false) };
        let Some(mut v) = Store::read(&p) else { return Ok(false) };
        let old = (v["status"]["state"].as_str().unwrap_or("new").to_owned(), v["status"]["reply"].as_str().unwrap_or("").to_owned());
        if old.0 == state && old.1 == reply {
            return Ok(true);
        }
        v["status"] = json!({ "state": state, "reply": reply, "day": day_name(at) });
        // The day it was marked handled, from which its pictures and text
        // files are counted down. Opened again, the count starts over.
        if state != "done" {
            v.as_object_mut().map(|o| o.remove("handled"));
        } else if old.0 != "done" {
            v["handled"] = json!(day_name(at));
        }
        let mut text = serde_json::to_string_pretty(&v).map_err(io::Error::other)?;
        text.push('\n');
        // The file keeps the date it had: the day the report arrived.
        let modified = fs::metadata(&p).and_then(|m| m.modified()).ok();
        write_private(&p, text.as_bytes(), modified)?;
        Ok(true)
    }

    /// Removes the pictures and text files of reports marked handled
    /// `ATTACHMENT_LIFE` ago or longer. The reports stay, with a word on
    /// what was removed. Returns how many reports were changed.
    pub fn prune(&mut self, at: u64) -> io::Result<usize> {
        let last = day_name(at.saturating_sub(ATTACHMENT_LIFE));
        let mut changed = 0;
        for p in self.files() {
            let Some(mut v) = Store::read(&p) else { continue };
            if !v["handled"].as_str().is_some_and(|d| d <= last.as_str()) {
                continue;
            }
            let pictures = v.as_object_mut().and_then(|o| o.remove("pictures")).and_then(|n| n.as_u64()).unwrap_or(0);
            let texts = v["report"].as_object_mut().and_then(|o| o.remove("texts")).and_then(|t| t.as_array().map(Vec::len)).unwrap_or(0);
            if pictures == 0 && texts == 0 {
                continue;
            }
            v["removed"] = json!({ "pictures": pictures, "texts": texts, "day": day_name(at) });
            let mut text = serde_json::to_string_pretty(&v).map_err(io::Error::other)?;
            text.push('\n');
            let modified = fs::metadata(&p).and_then(|m| m.modified()).ok();
            // The report first: it never names pictures that are gone.
            write_private(&p, text.as_bytes(), modified)?;
            remove_pictures(&p);
            changed += 1;
        }
        Ok(changed)
    }

    /// The sender deletes their own report.
    pub fn remove_by_key(&mut self, key: &str) -> io::Result<bool> {
        match self.by_key(key).and_then(|v| v["reference"].as_str().map(str::to_owned)) {
            Some(name) => self.remove(&name),
            None => Ok(false),
        }
    }

    /// Deletes one report, and its day's folder when that was the last one in it.
    pub fn remove(&mut self, name: &str) -> io::Result<bool> {
        let Some(p) = self.files().into_iter().find(|p| p.file_stem().is_some_and(|s| s == name)) else { return Ok(false) };
        fs::remove_file(&p)?;
        remove_pictures(&p);
        if let Some(day) = p.parent() {
            let _ = fs::remove_dir(day);
        }
        // The list of repeated presses no longer needs to name it.
        let before = self.attempts.len();
        self.attempts.retain(|_, (_, r)| r != name);
        if self.attempts.len() != before {
            self.write_attempts()?;
        }
        Ok(true)
    }
}

/// Where picture `n` of the report in `report_file` is kept: `HF-….n.png`.
fn picture_file(report_file: &Path, n: usize) -> PathBuf {
    report_file.with_extension(format!("{n}.png"))
}

/// Deletes whatever pictures lie beside a report, and half-written ones.
fn remove_pictures(report_file: &Path) {
    for n in 1..=crate::picture::MAX_PICTURES {
        let p = picture_file(report_file, n);
        let _ = fs::remove_file(&p);
        let _ = fs::remove_file(p.with_extension("part"));
    }
}

/// Writes a file whole or not at all, readable only by this program's account.
fn write_private(path: &Path, bytes: &[u8], modified: Option<SystemTime>) -> io::Result<()> {
    let tmp = path.with_extension("part");
    let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    f.write_all(bytes)?;
    if let Some(m) = modified {
        f.set_modified(m)?;
    }
    f.sync_all()?;
    fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::check;

    fn body(attempt: &str) -> Vec<u8> {
        format!(r#"{{"format":1,"type":"idea","about":"other","title":"T","happened":"H","expected":"","details":[],"language":"en","attempt":"{attempt}"}}"#).into_bytes()
    }

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("hewn-feedback-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    const A: &str = "000000000000000000000000000000aa";
    const B: &str = "000000000000000000000000000000bb";
    const DAY: u64 = 1_796_601_600; // 2026-12-07 00:00:00 UTC

    #[test]
    fn days() {
        assert_eq!(day_name(0), "1970-01-01");
        assert_eq!(day_name(DAY), "2026-12-07");
        assert_eq!(day_name(DAY - 1), "2026-12-06");
        assert_eq!(day_name(951_782_400), "2000-02-29");
    }

    #[test]
    fn a_report_is_stored_once_per_attempt_and_survives_a_restart() {
        let dir = temp("once");
        let mut s = Store::open_at(&dir, 100, DAY).unwrap();
        let Stored::New(r) = s.keep(check(&body(A)).unwrap(), DAY + 5000).unwrap() else { panic!() };
        assert!(r.starts_with("HF-") && r.len() == 9);
        let file = dir.join("reports/2026-12-07").join(format!("{r}.json"));
        let text = fs::read_to_string(&file).unwrap();
        assert!(text.contains("\"day\": \"2026-12-07\"") && !text.contains(A));
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), UNIX_EPOCH + Duration::from_secs(DAY));

        let mut s = Store::open_at(&dir, 100, DAY + 5500).unwrap();
        let Stored::Again(again) = s.keep(check(&body(A)).unwrap(), DAY + 6000).unwrap() else { panic!() };
        assert_eq!(again, r);
        assert_eq!(fs::read_dir(dir.join("reports/2026-12-07")).unwrap().count(), 1);
        // A day later the attempt is forgotten.
        assert!(matches!(s.keep(check(&body(A)).unwrap(), DAY + 3600 + ATTEMPT_LIFE).unwrap(), Stored::New(_)));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_team_reads_and_deletes() {
        let dir = temp("team");
        let mut s = Store::open_at(&dir, 100, DAY).unwrap();
        let Stored::New(r) = s.keep(check(&body(A)).unwrap(), DAY + 10).unwrap() else { panic!() };
        fs::write(dir.join("reports/2026-12-07/other.txt"), "x").unwrap();
        assert_eq!(s.all().len(), 1);
        assert_eq!(s.one(&r).unwrap()["report"]["title"], "T");
        assert!(s.one("HF-222222").is_none());
        assert!(!s.remove("HF-222222").unwrap());
        assert!(s.remove(&r).unwrap());
        assert!(s.all().is_empty() && !fs::read_to_string(dir.join("attempts")).unwrap().contains(&r));
        // The same press after a deletion is a new report.
        assert!(matches!(s.keep(check(&body(A)).unwrap(), DAY + 20).unwrap(), Stored::New(_)));
        assert!(reference("HF-TAKC8W") && !reference("HF-takc8w") && !reference("HF-../..x") && !reference("HF-TAKC81"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_sender_with_a_key_sees_the_state_and_can_delete() {
        let dir = temp("status");
        let mut s = Store::open_at(&dir, 100, DAY).unwrap();
        let key = "cd".repeat(32);
        let mut a = check(&body(A)).unwrap();
        a.status_key = Some(key.clone());
        let Stored::New(r) = s.keep(a, DAY + 10).unwrap() else { panic!() };
        let Stored::New(plain) = s.keep(check(&body(B)).unwrap(), DAY + 11).unwrap() else { panic!() };
        // The team is told a sender follows it, and never gets the key.
        let seen = s.one(&r).unwrap();
        assert_eq!(seen["followed"], true);
        assert!(!seen.to_string().contains(&key));
        assert_eq!(s.one(&plain).unwrap()["followed"], false);

        assert_eq!(s.status(&key).unwrap(), json!({"reference": r, "state": "new", "reply": "", "day": "2026-12-07"}));
        assert!(s.status(&"ee".repeat(32)).is_none());
        assert!(s.set_status(&r, "done", "Fixed in the next update.", DAY + 2 * 86_400).unwrap());
        assert!(!s.set_status("HF-222222", "done", "", DAY).unwrap());
        assert_eq!(s.status(&key).unwrap(), json!({"reference": r, "state": "done", "reply": "Fixed in the next update.", "day": "2026-12-09"}));
        // The report and the date of its file are as they were.
        let file = dir.join("reports/2026-12-07").join(format!("{r}.json"));
        assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), UNIX_EPOCH + Duration::from_secs(DAY));
        assert_eq!(s.one(&r).unwrap()["report"]["title"], "T");

        assert!(!s.remove_by_key(&"ee".repeat(32)).unwrap());
        assert!(s.remove_by_key(&key).unwrap());
        assert!(s.status(&key).is_none() && s.one(&r).is_none() && s.one(&plain).is_some());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pictures_are_kept_beside_the_report_and_go_with_it() {
        use crate::picture::sample;
        let dir = temp("pictures");
        let mut s = Store::open_at(&dir, 2, DAY).unwrap();
        let key = "cd".repeat(32);
        let mut a = check(&body(A)).unwrap();
        a.status_key = Some(key.clone());
        a.pictures = vec![sample(3, 3), sample(5, 5)];
        let Stored::New(r) = s.keep(a, DAY + 10).unwrap() else { panic!() };
        let folder = dir.join("reports/2026-12-07");
        let first = folder.join(format!("{r}.1.png"));
        assert_eq!(fs::read(&first).unwrap(), sample(3, 3));
        assert_eq!(fs::metadata(&first).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(&first).unwrap().modified().unwrap(), UNIX_EPOCH + Duration::from_secs(DAY));
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 3);
        // The team is told how many there are and can read each.
        assert_eq!(s.all().len(), 1);
        assert_eq!(s.one(&r).unwrap()["pictures"], 2);
        assert_eq!(s.picture(&r, 2).unwrap(), sample(5, 5));
        assert!(s.picture(&r, 0).is_none() && s.picture(&r, 3).is_none() && s.picture("HF-222222", 1).is_none());
        // Pictures do not count toward the day's limit of reports.
        let mut s = Store::open_at(&dir, 2, DAY + 20).unwrap();
        assert!(matches!(s.keep(check(&body(B)).unwrap(), DAY + 30).unwrap(), Stored::New(_)));
        // The sender takes the report back: the pictures go too.
        assert!(s.remove_by_key(&key).unwrap());
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pictures_and_text_files_go_ninety_days_after_a_report_is_handled() {
        let dir = temp("prune");
        let mut s = Store::open_at(&dir, 10, DAY).unwrap();
        let with = |attempt: &str| {
            let mut a = check(&body(attempt)).unwrap();
            a.report.insert("texts".into(), json!([{"name": "a.conf", "text": "x"}]));
            a.pictures = vec![crate::picture::sample(3, 3)];
            a
        };
        let Stored::New(done) = s.keep(with(A), DAY).unwrap() else { panic!() };
        let Stored::New(open) = s.keep(with(B), DAY).unwrap() else { panic!() };
        let day = 86_400;
        s.set_status(&done, "done", "", DAY + day).unwrap();
        s.set_status(&open, "open", "", DAY + day).unwrap();
        // A reply written later does not move the day it was handled.
        s.set_status(&done, "done", "Fixed.", DAY + 50 * day).unwrap();
        assert_eq!(s.prune(DAY + 90 * day).unwrap(), 0);
        assert_eq!(s.prune(DAY + 91 * day).unwrap(), 1);
        let folder = dir.join("reports/2026-12-07");
        let v = s.one(&done).unwrap();
        assert!(v.get("pictures").is_none() && v["report"].get("texts").is_none() && v["report"]["title"] == "T");
        assert_eq!(v["removed"], json!({"pictures": 1, "texts": 1, "day": day_name(DAY + 91 * day)}));
        assert!(!folder.join(format!("{done}.1.png")).exists() && s.picture(&done, 1).is_none());
        assert_eq!(fs::metadata(folder.join(format!("{done}.json"))).unwrap().modified().unwrap(), UNIX_EPOCH + Duration::from_secs(DAY));
        // One still open keeps everything, and nothing is done twice.
        assert!(s.picture(&open, 1).is_some() && s.one(&open).unwrap()["report"]["texts"][0]["name"] == "a.conf");
        assert_eq!(s.prune(DAY + 200 * day).unwrap(), 0);
        // Opened again and handled again, the count starts over.
        s.set_status(&open, "done", "", DAY + 100 * day).unwrap();
        s.set_status(&open, "open", "", DAY + 101 * day).unwrap();
        s.set_status(&open, "done", "", DAY + 150 * day).unwrap();
        assert_eq!(s.prune(DAY + 239 * day).unwrap(), 0);
        assert_eq!(s.prune(DAY + 240 * day).unwrap(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_day_has_a_limit() {
        let dir = temp("limit");
        let mut s = Store::open(&dir, 1).unwrap();
        assert!(matches!(s.keep(check(&body(A)).unwrap(), DAY).unwrap(), Stored::New(_)));
        assert!(matches!(s.keep(check(&body(B)).unwrap(), DAY + 1).unwrap(), Stored::Full));
        assert!(matches!(s.keep(check(&body(A)).unwrap(), DAY + 2).unwrap(), Stored::Again(_)));
        assert!(matches!(s.keep(check(&body(B)).unwrap(), DAY + 86_400).unwrap(), Stored::New(_)));
        fs::remove_dir_all(dir).unwrap();
    }
}
