//! The reports the feedback service keeps, and what the team has
//! marked on them.
//!
//! The reports stay with the feedback service, wherever it runs: this
//! program asks it for them over its team addresses, with a key, and
//! asks it to delete one. What the team adds (handled or not, notes) is
//! kept here, in its own file, so a report is never changed.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

/// The longest reply to a sender, in characters. The feedback service refuses more.
pub const MAX_REPLY: usize = 500;

/// The most screenshots a report carries, and the largest one in bytes.
/// The feedback service refuses more.
pub const MAX_PICTURES: usize = 3;
pub const MAX_PICTURE: usize = 1024 * 1024;

pub const STATES: [(&str, &str); 3] = [("new", "New"), ("open", "Being looked at"), ("done", "Handled")];

#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    pub reference: String,
    pub day: String,
    pub flags: Vec<String>,
    pub kind: String,
    pub about: String,
    pub title: String,
    pub happened: String,
    pub expected: String,
    pub language: String,
    pub details: Vec<(String, String)>,
    /// Whether the sender kept a way to ask what became of it.
    pub followed: bool,
    /// How many screenshots came with it.
    pub pictures: usize,
    /// The text files that came with it: name and text.
    pub texts: Vec<(String, String)>,
    /// Whether its screenshots and text files were removed after it was handled.
    pub removed: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Mark {
    pub state: String,
    /// What the sender is told, beside the state. Plain text.
    pub reply: String,
    /// Who, which day, what.
    pub notes: Vec<(String, String, String)>,
}

/// A report's number: HF- and six of the feedback service's letters and digits.
pub fn reference(s: &str) -> bool {
    s.len() == 9 && s.starts_with("HF-") && s[3..].bytes().all(|b| b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ".contains(&b))
}

pub struct Reports {
    /// The feedback service's address and the team key.
    url: String,
    key: String,
    file: PathBuf,
    pub marks: BTreeMap<String, Mark>,
}

const AWAY: &str = "The feedback service did not answer";

impl Reports {
    pub fn open(url: &str, key: &str, own: &Path) -> io::Result<Reports> {
        let mut r = Reports { url: url.trim_end_matches('/').to_owned(), key: key.to_owned(), file: own.join("marks.json"), marks: BTreeMap::new() };
        if let Ok(text) = fs::read_to_string(&r.file) {
            let v: Value = serde_json::from_str(&text).map_err(io::Error::other)?;
            for (name, m) in v.as_object().into_iter().flatten() {
                let notes = m["notes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|n| (n["by"].as_str().unwrap_or("").to_owned(), n["day"].as_str().unwrap_or("").to_owned(), n["text"].as_str().unwrap_or("").to_owned()))
                    .collect();
                r.marks.insert(name.clone(), Mark { state: m["state"].as_str().unwrap_or("new").into(), reply: m["reply"].as_str().unwrap_or("").into(), notes });
            }
        }
        Ok(r)
    }

    fn save(&self) -> Result<(), String> {
        let all: serde_json::Map<String, Value> = self
            .marks
            .iter()
            .map(|(n, m)| {
                let notes: Vec<Value> = m.notes.iter().map(|(by, day, text)| json!({"by": by, "day": day, "text": text})).collect();
                (n.clone(), json!({"state": m.state, "reply": m.reply, "notes": notes}))
            })
            .collect();
        let mut text = Value::Object(all).to_string();
        text.push('\n');
        crate::write_private(&self.file, text.as_bytes()).map_err(|_| "That could not be saved".to_owned())
    }

    /// Asks the feedback service. `Ok(None)` is its "there is no such report".
    fn ask(&self, method: &str, path: &str) -> Result<Option<Value>, String> {
        self.send(method, path, None)
    }

    fn send(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Option<Value>, String> {
        let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(6)).redirects(0).build();
        let request = agent.request(method, &format!("{}/team/reports{path}", self.url)).set("Authorization", &format!("Bearer {}", self.key));
        let answer = match body {
            Some(b) => request.set("Content-Type", "application/json").send_string(&b.to_string()),
            None => request.call(),
        };
        match answer {
            Ok(r) => r.into_string().ok().and_then(|t| serde_json::from_str(&t).ok()).map(Some).ok_or(AWAY.to_owned()),
            Err(ureq::Error::Status(404, _)) => Ok(None),
            Err(ureq::Error::Status(401, _)) => Err("The feedback service did not accept this page's key".into()),
            Err(_) => Err(AWAY.into()),
        }
    }

    fn read(v: &Value) -> Option<Report> {
        let r = &v["report"];
        let text = |x: &Value| x.as_str().unwrap_or("").to_owned();
        Some(Report {
            reference: v["reference"].as_str().filter(|n| reference(n))?.to_owned(),
            day: text(&v["day"]),
            flags: v["flags"].as_array().into_iter().flatten().map(text).collect(),
            kind: text(&r["type"]),
            about: text(&r["about"]),
            title: text(&r["title"]),
            happened: text(&r["happened"]),
            expected: text(&r["expected"]),
            language: text(&r["language"]),
            details: r["details"].as_array().into_iter().flatten().map(|d| (text(&d["name"]), text(&d["text"]))).collect(),
            followed: v["followed"].as_bool().unwrap_or(false),
            pictures: (v["pictures"].as_u64().unwrap_or(0) as usize).min(MAX_PICTURES),
            texts: r["texts"].as_array().into_iter().flatten().map(|d| (text(&d["name"]), text(&d["text"]))).collect(),
            removed: v["removed"].is_object(),
        })
    }

    /// Every report, newest day first. What the team marked on a report
    /// that is no longer there (its sender deleted it) is forgotten, so
    /// nothing about it remains here.
    pub fn all(&mut self) -> Result<Vec<Report>, String> {
        let v = self.ask("GET", "")?.ok_or(AWAY)?;
        let list = v.as_array().ok_or(AWAY)?;
        let mut out: Vec<Report> = list.iter().filter_map(Reports::read).collect();
        // Only when every entry was understood: a half-read list forgets nothing.
        if out.len() == list.len() {
            let before = self.marks.len();
            self.marks.retain(|name, _| out.iter().any(|r| &r.reference == name));
            if self.marks.len() != before {
                self.save()?;
            }
        }
        out.sort_by(|a, b| b.day.cmp(&a.day).then(a.reference.cmp(&b.reference)));
        Ok(out)
    }

    pub fn one(&self, name: &str) -> Result<Option<Report>, String> {
        if !reference(name) {
            return Ok(None);
        }
        Ok(self.ask("GET", &format!("/{name}"))?.as_ref().and_then(Reports::read))
    }

    /// One of a report's screenshots, counted from 1. Passed on only if
    /// it is a PNG file of a size the feedback service would have kept.
    pub fn picture(&self, name: &str, n: &str) -> Result<Option<Vec<u8>>, String> {
        if !reference(name) || !matches!(n, "1" | "2" | "3") {
            return Ok(None);
        }
        let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(6)).redirects(0).build();
        match agent.get(&format!("{}/team/reports/{name}/pictures/{n}", self.url)).set("Authorization", &format!("Bearer {}", self.key)).call() {
            Ok(r) => {
                use std::io::Read;
                let mut png = Vec::new();
                r.into_reader().take(MAX_PICTURE as u64 + 1).read_to_end(&mut png).map_err(|_| AWAY.to_owned())?;
                if png.len() > MAX_PICTURE || !png.starts_with(b"\x89PNG\r\n\x1a\n") {
                    return Err(AWAY.into());
                }
                Ok(Some(png))
            }
            Err(ureq::Error::Status(404, _)) => Ok(None),
            Err(ureq::Error::Status(401, _)) => Err("The feedback service did not accept this page's key".into()),
            Err(_) => Err(AWAY.into()),
        }
    }

    pub fn state(&self, name: &str) -> &str {
        self.marks.get(name).map_or("new", |m| m.state.as_str())
    }

    pub fn set_state(&mut self, name: &str, state: &str) -> Result<bool, String> {
        if !STATES.iter().any(|(s, _)| *s == state) || self.one(name)?.is_none() {
            return Ok(false);
        }
        let reply = self.marks.get(name).map_or(String::new(), |m| m.reply.clone());
        self.tell(name, state, &reply)?;
        self.marks.entry(name.into()).or_default().state = state.into();
        self.save()?;
        Ok(true)
    }

    /// Hands the state and the reply to the feedback service, which is
    /// where a sender asks for them.
    fn tell(&self, name: &str, state: &str, reply: &str) -> Result<(), String> {
        match self.send("PUT", &format!("/{name}/status"), Some(&json!({"state": state, "reply": reply}))) {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err("The feedback service no longer has this report".into()),
            Err(e) => Err(e),
        }
    }

    /// Sets what the sender is told beside the state. Empty takes it away.
    pub fn reply(&mut self, name: &str, text: &str) -> Result<bool, String> {
        let text: String = text.chars().filter(|c| !c.is_control() || *c == '\n').collect();
        let text = text.trim();
        if text.chars().count() > MAX_REPLY || self.one(name)?.is_none() {
            return Ok(false);
        }
        let state = self.state(name).to_owned();
        self.tell(name, &state, text)?;
        let m = self.marks.entry(name.into()).or_default();
        if m.state.is_empty() {
            m.state = "new".into();
        }
        m.reply = text.into();
        self.save()?;
        Ok(true)
    }

    pub fn note(&mut self, name: &str, by: &str, day: &str, text: &str) -> Result<bool, String> {
        let text: String = text.chars().filter(|c| !c.is_control() || *c == '\n').take(2000).collect();
        if text.trim().is_empty() || self.one(name)?.is_none() {
            return Ok(false);
        }
        let m = self.marks.entry(name.into()).or_default();
        if m.state.is_empty() {
            m.state = "new".into();
        }
        m.notes.push((by.into(), day.into(), text.trim().into()));
        self.save()?;
        Ok(true)
    }

    /// Has the feedback service delete a report, and forgets what was marked on it.
    pub fn delete(&mut self, name: &str) -> Result<bool, String> {
        if !reference(name) || self.ask("DELETE", &format!("/{name}"))?.is_none() {
            return Ok(false);
        }
        if self.marks.remove(name).is_some() {
            self.save()?;
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_numbers() {
        assert!(reference("HF-TAKC8W"));
        for bad in ["HF-TAKC8", "HF-takc8w", "HF-TAKC81", "XX-TAKC8W", "HF-../..x"] {
            assert!(!reference(bad), "{bad}");
        }
    }
}
