//! Who may come in, and how far.
//!
//! Nobody gets in by signing in alone. A person is in the list because
//! an owner put them there, by name beforehand or by approving their
//! request. The list is one file.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// The levels, lowest first. Each can do what the ones before it can.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// Sees whether the services are running.
    Contributor,
    /// Also reads reports, marks them and writes notes.
    Support,
    /// Also deletes reports.
    Maintainer,
    /// Also decides who is in the list.
    Owner,
}

impl Level {
    pub const ALL: [Level; 4] = [Level::Contributor, Level::Support, Level::Maintainer, Level::Owner];

    pub fn word(self) -> &'static str {
        match self {
            Level::Contributor => "contributor",
            Level::Support => "support",
            Level::Maintainer => "maintainer",
            Level::Owner => "owner",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Level::Contributor => "Contributor",
            Level::Support => "Support",
            Level::Maintainer => "Maintainer",
            Level::Owner => "Owner",
        }
    }

    pub fn can(self) -> &'static str {
        match self {
            Level::Contributor => "Sees whether the services are running.",
            Level::Support => "Also reads feedback reports, marks them and writes notes.",
            Level::Maintainer => "Also deletes reports.",
            Level::Owner => "Also decides who is in this list.",
        }
    }

    pub fn read(s: &str) -> Option<Level> {
        Level::ALL.into_iter().find(|l| l.word() == s)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Member {
    pub level: Level,
    /// GitHub's number for the account, known from the first sign-in on.
    /// A name can change hands on GitHub; the number cannot.
    pub id: Option<u64>,
    pub by: String,
    pub day: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Asking {
    pub id: u64,
    pub note: String,
    pub day: String,
}

/// What a sign-in from GitHub leads to.
#[derive(Debug, PartialEq)]
pub enum Entry {
    Member(Level),
    /// Not in the list.
    Stranger,
    /// The name is in the list, but it now belongs to a different account.
    Changed,
}

pub struct People {
    file: PathBuf,
    /// The account that is always an owner, from the settings.
    first: String,
    pub members: BTreeMap<String, Member>,
    pub asking: BTreeMap<String, Asking>,
}

/// A GitHub account name: letters, digits and single hyphens, at most 39.
pub fn account(s: &str) -> Option<String> {
    let s = s.trim().trim_start_matches('@').to_ascii_lowercase();
    let ok = !s.is_empty()
        && s.len() <= 39
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !s.starts_with('-')
        && !s.ends_with('-')
        && !s.contains("--");
    ok.then_some(s)
}

impl People {
    pub fn open(dir: &Path, first: &str, day: &str) -> io::Result<People> {
        let first = account(first).ok_or_else(|| io::Error::other("the first owner is not a GitHub account name"))?;
        let mut p = People { file: dir.join("people.json"), first: first.clone(), members: BTreeMap::new(), asking: BTreeMap::new() };
        if let Ok(text) = fs::read_to_string(&p.file) {
            let v: Value = serde_json::from_str(&text).map_err(io::Error::other)?;
            for (name, m) in v["members"].as_object().into_iter().flatten() {
                if let Some(level) = m["level"].as_str().and_then(Level::read) {
                    p.members.insert(
                        name.clone(),
                        Member { level, id: m["id"].as_u64(), by: m["by"].as_str().unwrap_or("").into(), day: m["day"].as_str().unwrap_or("").into() },
                    );
                }
            }
            for (name, a) in v["asking"].as_object().into_iter().flatten() {
                if let Some(id) = a["id"].as_u64() {
                    p.asking.insert(name.clone(), Asking { id, note: a["note"].as_str().unwrap_or("").into(), day: a["day"].as_str().unwrap_or("").into() });
                }
            }
        }
        let m = p.members.entry(first).or_insert(Member { level: Level::Owner, id: None, by: "the settings".into(), day: day.into() });
        m.level = Level::Owner;
        p.save()?;
        Ok(p)
    }

    fn save(&self) -> io::Result<()> {
        let members: serde_json::Map<String, Value> =
            self.members.iter().map(|(n, m)| (n.clone(), json!({"level": m.level.word(), "id": m.id, "by": m.by, "day": m.day}))).collect();
        let asking: serde_json::Map<String, Value> =
            self.asking.iter().map(|(n, a)| (n.clone(), json!({"id": a.id, "note": a.note, "day": a.day}))).collect();
        let mut text = serde_json::to_string_pretty(&json!({"members": members, "asking": asking})).map_err(io::Error::other)?;
        text.push('\n');
        crate::write_private(&self.file, text.as_bytes())
    }

    /// A sign-in: the account's name and GitHub's number for it.
    pub fn enter(&mut self, name: &str, id: u64) -> io::Result<Entry> {
        let Some(m) = self.members.get_mut(name) else { return Ok(Entry::Stranger) };
        match m.id {
            Some(known) if known != id => Ok(Entry::Changed),
            Some(_) => Ok(Entry::Member(m.level)),
            None => {
                m.id = Some(id);
                let level = m.level;
                self.asking.remove(name);
                self.save()?;
                Ok(Entry::Member(level))
            }
        }
    }

    pub fn level(&self, name: &str) -> Option<Level> {
        self.members.get(name).map(|m| m.level)
    }

    pub fn is_first(&self, name: &str) -> bool {
        name == self.first
    }

    /// Someone who is not in the list asks to be. At most 50 wait at once.
    pub fn ask(&mut self, name: &str, id: u64, note: &str, day: &str) -> io::Result<bool> {
        if self.members.contains_key(name) || (self.asking.len() >= 50 && !self.asking.contains_key(name)) {
            return Ok(false);
        }
        let note: String = note.chars().filter(|c| !c.is_control()).take(300).collect();
        self.asking.insert(name.into(), Asking { id, note: note.trim().into(), day: day.into() });
        self.save()?;
        Ok(true)
    }

    /// Puts an account in the list, or changes its level. The first owner stays an owner.
    pub fn set(&mut self, name: &str, level: Level, by: &str, day: &str) -> io::Result<bool> {
        if self.is_first(name) {
            return Ok(false);
        }
        let id = self.asking.remove(name).map(|a| a.id);
        match self.members.get_mut(name) {
            Some(m) => m.level = level,
            None => {
                self.members.insert(name.into(), Member { level, id, by: by.into(), day: day.into() });
            }
        }
        self.save()?;
        Ok(true)
    }

    /// Takes an account out of the list, or turns its request down.
    pub fn remove(&mut self, name: &str) -> io::Result<bool> {
        if self.is_first(name) {
            return Ok(false);
        }
        let was = self.members.remove(name).is_some() | self.asking.remove(name).is_some();
        if was {
            self.save()?;
        }
        Ok(was)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("hewn-control-people-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn account_names() {
        assert_eq!(account(" @Some-One "), Some("some-one".into()));
        for bad in ["", "-a", "a-", "a--b", "a b", "a/b", &"a".repeat(40)] {
            assert_eq!(account(bad), None, "{bad}");
        }
    }

    #[test]
    fn levels_are_ordered() {
        assert!(Level::Owner > Level::Maintainer && Level::Maintainer > Level::Support && Level::Support > Level::Contributor);
        for l in Level::ALL {
            assert_eq!(Level::read(l.word()), Some(l));
        }
    }

    #[test]
    fn only_listed_accounts_get_in_and_the_number_is_kept() {
        let d = dir("enter");
        let mut p = People::open(&d, "First", "2026-12-10").unwrap();
        assert_eq!(p.enter("first", 1).unwrap(), Entry::Member(Level::Owner));
        assert_eq!(p.enter("someone", 2).unwrap(), Entry::Stranger);
        assert!(p.set("someone", Level::Support, "first", "2026-12-10").unwrap());
        assert_eq!(p.enter("someone", 2).unwrap(), Entry::Member(Level::Support));
        // The same name, now another account.
        assert_eq!(p.enter("someone", 3).unwrap(), Entry::Changed);
        // Kept across a restart.
        let mut again = People::open(&d, "first", "2026-12-11").unwrap();
        assert_eq!(again.enter("someone", 2).unwrap(), Entry::Member(Level::Support));
        assert_eq!(again.enter("first", 9).unwrap(), Entry::Changed);
    }

    #[test]
    fn asking_approving_and_the_first_owner() {
        let d = dir("ask");
        let mut p = People::open(&d, "first", "2026-12-10").unwrap();
        assert!(p.ask("new", 7, "I test \u{7}hardware", "2026-12-10").unwrap());
        assert_eq!(p.asking["new"].note, "I test hardware");
        assert!(p.set("new", Level::Contributor, "first", "2026-12-10").unwrap());
        assert!(p.asking.is_empty());
        // Approved with the number they asked with: another account of that name stays out.
        assert_eq!(p.enter("new", 8).unwrap(), Entry::Changed);
        assert_eq!(p.enter("new", 7).unwrap(), Entry::Member(Level::Contributor));
        assert!(!p.ask("new", 7, "", "2026-12-10").unwrap(), "a member does not ask");
        assert!(!p.set("first", Level::Contributor, "new", "2026-12-10").unwrap());
        assert!(!p.remove("first").unwrap());
        assert!(p.remove("new").unwrap());
        assert_eq!(p.level("new"), None);
    }
}
