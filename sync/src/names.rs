// SPDX-License-Identifier: GPL-3.0-or-later
//! Names that are two to one side and one to the other.
//!
//! Disks such as FAT and exFAT, and many network folders, take `Readme` and
//! `readme` for one name. Nextcloud stores letters with accents as one sign,
//! while files from a Mac or from some archives have them as two. Without
//! care a file would go over another one, or look removed.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use unicode_normalization::{UnicodeNormalization, is_nfc};

use crate::files::Hash;
use crate::plan::{There, Trouble};
use crate::tree::{Found, Here, Tree, What, Why};

/// What the disk with the folder does with names.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Rules {
    /// It does not tell large letters from small ones. Such disks also drop
    /// dots and blanks at the end, and some signs they do not have.
    pub folds: bool,
}

impl Rules {
    /// Looks for the mark of the folder by another name.
    pub fn of(folder: &Path) -> Self {
        // Not by the file's number: some network folders give one for each
        // name.
        let other = ".HEWN-Sync";
        Self { folds: cfg!(feature = "pretend-fat") || folder.join(other).symlink_metadata().is_ok() && !is_listed(folder, other) }
    }

    /// The same for all names that are one here or on some servers.
    fn key(self, name: &str) -> String {
        let name: Cow<'_, str> = if is_nfc(name) { name.into() } else { name.nfc().collect::<String>().into() };
        if self.folds { name.chars().map(large).collect() } else { name.into_owned() }
    }

    fn cannot_be(self, name: &str) -> bool {
        self.folds && (name.ends_with(['.', ' ']) || name.contains(['"', '*', ':', '<', '>', '?', '\\', '|']))
    }
}

/// A file or folder here that must take the server's way to write its name,
/// before anything else is decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Respell {
    pub from: String,
    pub to: String,
}

/// As such disks do it: they compare large letters, so two small ones can be
/// one. A letter always stays one letter.
fn large(c: char) -> char {
    let mut all = c.to_uppercase();
    if all.len() == 1 { all.next().unwrap_or(c) } else { c }
}

fn join(folder: &str, name: &str) -> String {
    if folder.is_empty() { name.to_owned() } else { format!("{folder}/{name}") }
}

/// Finds them, and notes as trouble what cannot be side by side.
pub(crate) fn straighten(rules: Rules, tree: &Tree, here: &mut Here, there: &mut There) -> (Vec<Respell>, Vec<(Hash, String)>) {
    let mut held = Vec::new();
    let mut inside: HashMap<&str, Vec<&str>> = HashMap::new();
    for path in here.keys() {
        let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
        inside.entry(folder).or_default().push(name);
    }
    let (mut respell, mut stuck_here, mut stuck_there) = (Vec::new(), Vec::new(), Vec::new());
    let unlisted = tree.iter().filter(|(_, node)| matches!(node.what, What::Folder { .. })).filter_map(|(number, _)| {
        let path = tree.names(number)?.join("/");
        // Not listed: what is known is there.
        (!there.listed.contains_key(&path) && !there.failed.contains(&path)).then(|| (path, tree.inside(number).map(|(name, _)| name).collect::<BTreeSet<_>>()))
    });
    let all: Vec<(String, BTreeSet<&str>)> = there.listed.iter().map(|(path, entries)| (path.clone(), entries.keys().map(String::as_str).collect())).chain(unlisted).collect();
    for (folder, entries) in &all {
        let number = folder.split('/').filter(|n| !n.is_empty()).try_fold(crate::tree::ROOT, |at, name| tree.find(at, name));
        let is_known = |name: &str| number.is_some_and(|n| tree.find(n, name).is_some());
        let ours: &[&str] = inside.get(folder.as_str()).map_or(&[], Vec::as_slice);
        let mut groups: BTreeMap<String, Vec<&str>> = BTreeMap::new();
        for name in entries {
            if rules.cannot_be(name) {
                stuck_there.push((folder.clone(), (*name).to_owned()));
            } else {
                groups.entry(rules.key(name)).or_default().push(name);
            }
        }
        // One of several keeps the name: the known one, or the one that is
        // here.
        let mut winners: HashMap<String, &str> = HashMap::new();
        for (key, names) in groups {
            let winner = names.iter().find(|n| is_known(n)).or_else(|| names.iter().find(|n| ours.contains(*n))).unwrap_or(&names[0]);
            if rules.folds {
                stuck_there.extend(names.iter().filter(|n| *n != winner).map(|n| (folder.clone(), (*n).to_owned())));
            }
            winners.insert(key, winner);
        }
        for name in ours.iter().filter(|name| !entries.contains(**name)) {
            let Some(theirs) = winners.get(&rules.key(name)) else { continue };
            if ours.contains(theirs) {
                // Both are here. The server can have only one of them.
                if !is_known(name) {
                    stuck_here.push(join(folder, name));
                }
            } else if !is_known(theirs) || !is_known(name) && name.nfc().eq(theirs.nfc()) {
                respell.push(Respell { from: join(folder, name), to: join(folder, theirs) });
            }
            // Else it was given other letters here, which goes there; or both
            // are known, as two files, and each has lost its other side.
        }
    }
    for path in stuck_here {
        if let Some(Found::File { hash, .. }) = here.insert(path.clone(), Found::Blocked(Why::Name)) {
            held.push((hash, path));
        }
    }
    for (folder, name) in stuck_there {
        there.stuck.entry(folder).or_default().insert(name, Trouble::Name);
    }
    (respell, held)
}

/// Whether a folder has an entry of just this name.
pub(crate) fn is_listed(folder: &Path, name: &str) -> bool {
    std::fs::read_dir(folder).is_ok_and(|mut all| all.any(|e| e.is_ok_and(|e| e.file_name() == name)))
}

/// Stands in tests for a disk that folds names: a name leads to the entry
/// that is there already.
#[cfg(feature = "pretend-fat")]
pub(crate) fn on_disk<'a>(folder: &Path, name: &'a str) -> Cow<'a, str> {
    let all = std::fs::read_dir(folder).into_iter().flatten().flatten().filter_map(|e| e.file_name().into_string().ok());
    let mut same = all.filter(|n| n.to_uppercase() == name.to_uppercase());
    same.next().map_or(name.into(), Cow::Owned)
}

#[cfg(not(feature = "pretend-fat"))]
pub(crate) fn on_disk<'a>(_: &Path, name: &'a str) -> Cow<'a, str> {
    name.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{Entry, EntryType};
    use crate::tree::{Node, ROOT};

    /// Which of several keeps the name: the known one, else the one that is
    /// here, else the first.
    #[test]
    fn who_keeps_the_name() {
        let base = std::env::temp_dir().join(format!("hewn-sync-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let entry = |name: &str| (name.to_owned(), Entry { name: name.into(), entry_type: EntryType::File { size: None }, etag: Some("1".into()), id: None, modified: None, can_write: true, can_remove: true, can_move: true, encrypted: false });
        let stuck = |known: Option<&str>, ours: Option<&str>, folds| {
            let mut tree = Tree::load(&base.join("state"), Some("/files/")).unwrap();
            if let Some(name) = known {
                tree.add(Node { parent: ROOT, name: name.into(), id: None, what: What::File { hash: [1; 32], stamp: None, etag: "1".into(), seen: true } });
            }
            let mut here: Here = ours.into_iter().map(|name| (name.to_owned(), Found::File { hash: [1; 32], stamp: None })).collect();
            let mut there = There { listed: [(String::new(), ["NAME", "Name", "name"].map(entry).into())].into(), ..There::default() };
            straighten(Rules { folds }, &tree, &mut here, &mut there);
            there.stuck.remove("").unwrap_or_default().into_keys().collect::<Vec<_>>()
        };
        assert_eq!(stuck(None, None, true), ["Name", "name"]);
        assert_eq!(stuck(None, Some("Name"), true), ["NAME", "name"]);
        assert_eq!(stuck(Some("name"), Some("Name"), true), ["NAME", "Name"]);
        assert_eq!(stuck(Some("name"), Some("Name"), false), [""; 0]);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn letters_that_are_one() {
        let rules = Rules { folds: true };
        for (a, b) in [("Readme", "README"), ("10 \u{b5}F", "10 \u{3bc}F"), ("\u{3c2}", "\u{3c3}"), ("e\u{301}", "\u{c9}")] {
            assert_eq!(rules.key(a), rules.key(b));
        }
        assert_ne!(rules.key("stra\u{df}e"), rules.key("strasse"));
        assert_ne!(Rules { folds: false }.key("a"), Rules { folds: false }.key("A"));
    }
}
