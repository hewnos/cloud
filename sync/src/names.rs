// SPDX-License-Identifier: GPL-3.0-or-later
//! Names that are two to one side and one to the other.
//!
//! Disks such as FAT and exFAT, and many network folders, take `Readme` and
//! `readme` for one name. Nextcloud stores letters with accents as one sign,
//! while files from a Mac or from some archives have them as two. Without
//! care a file would go over another one, or look removed.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use unicode_normalization::{UnicodeNormalization, is_nfc};

use crate::plan::{There, Trouble};
use crate::tree::{Found, Here, Tree, Why};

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
        use std::os::unix::fs::MetadataExt;
        let number = |name: &str| folder.join(name).symlink_metadata().ok().map(|m| (m.dev(), m.ino()));
        Self { folds: cfg!(feature = "pretend-fat") || number(".hewn-sync").is_some() && number(".hewn-sync") == number(".HEWN-Sync") }
    }

    /// The same for all names that are one here or on some servers.
    fn key(self, name: &str) -> String {
        let name: Cow<'_, str> = if is_nfc(name) { name.into() } else { name.nfc().collect::<String>().into() };
        if self.folds { name.to_lowercase() } else { name.into_owned() }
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

fn join(folder: &str, name: &str) -> String {
    if folder.is_empty() { name.to_owned() } else { format!("{folder}/{name}") }
}

/// Finds them, and notes as trouble what cannot be side by side.
pub(crate) fn straighten(rules: Rules, tree: &Tree, here: &mut Here, there: &mut There) -> Vec<Respell> {
    let mut inside: HashMap<&str, Vec<&str>> = HashMap::new();
    for path in here.keys() {
        let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
        inside.entry(folder).or_default().push(name);
    }
    let (mut respell, mut stuck_here, mut stuck_there) = (Vec::new(), Vec::new(), Vec::new());
    for (folder, entries) in &there.listed {
        let number = folder.split('/').filter(|n| !n.is_empty()).try_fold(crate::tree::ROOT, |at, name| tree.find(at, name));
        let is_known = |name: &str| number.is_some_and(|n| tree.find(n, name).is_some());
        let ours: &[&str] = inside.get(folder.as_str()).map_or(&[], Vec::as_slice);
        let mut groups: BTreeMap<String, Vec<&str>> = BTreeMap::new();
        for name in entries.keys() {
            if rules.cannot_be(name) {
                stuck_there.push((folder.clone(), name.clone()));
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
        for name in ours.iter().filter(|name| !entries.contains_key(**name)) {
            let Some(theirs) = winners.get(&rules.key(name)) else { continue };
            if ours.contains(theirs) {
                // Both are here. The server can have only one of them.
                if !is_known(name) {
                    stuck_here.push(join(folder, name));
                }
            } else if !is_known(theirs) {
                respell.push(Respell { from: join(folder, name), to: join(folder, theirs) });
            }
            // Else it was given other letters here, which goes there.
        }
    }
    for path in stuck_here {
        here.insert(path, Found::Blocked(Why::Name));
    }
    for (folder, name) in stuck_there {
        there.stuck.entry(folder).or_default().insert(name, Trouble::Name);
    }
    respell
}

/// Stands in tests for a disk that folds names: a name leads to the entry
/// that is there already.
#[cfg(feature = "pretend-fat")]
pub(crate) fn on_disk<'a>(folder: &Path, name: &'a str) -> Cow<'a, str> {
    let all = std::fs::read_dir(folder).into_iter().flatten().flatten().filter_map(|e| e.file_name().into_string().ok());
    let mut same = all.filter(|n| n.to_lowercase() == name.to_lowercase());
    same.next().map_or(name.into(), Cow::Owned)
}

#[cfg(not(feature = "pretend-fat"))]
pub(crate) fn on_disk<'a>(_: &Path, name: &'a str) -> Cow<'a, str> {
    name.into()
}
