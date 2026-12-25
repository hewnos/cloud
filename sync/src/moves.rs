// SPDX-License-Identifier: GPL-3.0-or-later
//! Finds what was renamed or moved, so that it is moved on the other side
//! too and not removed and sent again. Like [`crate::plan`], this touches
//! neither a disk nor a network.
//!
//! On the server a file or folder is known by the server's number for it.
//! Here a file is known by its contents, a folder by its number on the disk
//! together with something that is still in it: a disk gives the numbers of
//! removed folders to new ones. Whatever is in doubt is no move. Then it is
//! removed and sent again, which is slower and just as right.

use std::collections::{HashMap, HashSet};

use sha2::{Digest, Sha256};

use crate::error::Side;
use crate::files::Hash;
use crate::plan::There;
use crate::storage::{Entry, EntryType};
use crate::tree::{Found, Here, Node, ROOT, Tree, What, passing, usable_here};

/// `from` and `to` are paths on the side where it is to be done. With no
/// side both have moved it already, and only the state must learn of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Move {
    pub number: u64,
    pub side: Option<Side>,
    pub from: String,
    pub to: String,
}

/// Those that can be done one after the other without getting in each
/// other's way. Others show when these are done.
pub(crate) fn moves(tree: &Tree, here: &Here, there: &There, leave: &HashSet<u64>) -> Vec<Move> {
    let mut known: Vec<(String, u64, &Node)> = tree.iter().filter_map(|(number, node)| Some((tree.names(number)?.join("/"), number, node))).collect();
    // What is in a folder that moved is found again when that is done.
    known.sort_by_key(|(path, ..)| (path.split('/').count(), path.clone()));
    let paths: HashSet<&str> = known.iter().map(|(path, ..)| path.as_str()).collect();
    let mut places = Places::new(here, there, &paths);
    let mut found: Vec<Move> = Vec::new();
    let mut taken = Taken::default();
    for (path, number, node) in &known {
        if leave.contains(number) || taken.touches(path) {
            continue;
        }
        let (Some(at_here), Some(at_there)) = (places.here(tree, path, *number, node), places.there(tree, path, node)) else { continue };
        let (side, from, to) = match (&at_here == path, &at_there == path) {
            (true, true) => continue,
            (false, true) => (Some(Side::Server), path.clone(), at_here),
            (true, false) => (Some(Side::ThisComputer), path.clone(), at_there),
            _ if at_here == at_there => (None, path.clone(), at_here),
            // Moved to two places: the server's counts.
            _ => (Some(Side::ThisComputer), at_here, at_there),
        };
        // Into itself, or where something else is or was.
        let free = match side {
            Some(Side::ThisComputer) => !here.contains_key(&to),
            Some(Side::Server) => places.entry(&to).is_none(),
            None => true,
        };
        if !free || paths.contains(to.as_str()) || inside(&from, &to) || taken.touches(&to) || taken.touches(&from) {
            continue;
        }
        taken.add(&from);
        taken.add(&to);
        found.push(Move { number: *number, side, from, to });
    }
    found
}

fn inside(outer: &str, inner: &str) -> bool {
    inner.strip_prefix(outer).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The places of moves so far, and the folders around them.
#[derive(Default)]
struct Taken {
    places: HashSet<String>,
    around: HashSet<String>,
}

impl Taken {
    fn add(&mut self, path: &str) {
        self.around.extend(path.match_indices('/').map(|(at, _)| path[..at].to_owned()));
        self.places.insert(path.to_owned());
    }

    /// Whether a path is one of them, in one or around one.
    fn touches(&self, path: &str) -> bool {
        self.around.contains(path) || self.places.contains(path) || path.match_indices('/').any(|(at, _)| self.places.contains(&path[..at]))
    }
}

struct Places<'a> {
    here: &'a Here,
    there: &'a There,
    /// Files and folders here that the state does not know.
    files: HashMap<Hash, Vec<&'a str>>,
    folders: HashMap<u64, &'a str>,
    /// Paths on the server by number.
    numbers: HashMap<&'a str, Vec<(String, EntryType)>>,
}

impl<'a> Places<'a> {
    fn new(here: &'a Here, there: &'a There, known: &HashSet<&str>) -> Self {
        // Empty files are all the same.
        let empty = Hash::from(Sha256::digest(b""));
        let mut files: HashMap<Hash, Vec<&str>> = HashMap::new();
        let mut folders = HashMap::new();
        for (path, found) in here.iter().filter(|(path, _)| !known.contains(path.as_str())) {
            match found {
                Found::File { hash, .. } if *hash != empty => files.entry(*hash).or_default().push(path),
                Found::Folder { inode } => drop(folders.insert(*inode, path.as_str())),
                _ => {}
            }
        }
        let mut numbers: HashMap<&str, Vec<(String, EntryType)>> = HashMap::new();
        for (folder, entries) in &there.listed {
            for (name, entry) in entries.iter().filter(|(name, entry)| usable_here(name) && !passing(name) && !entry.encrypted) {
                if let Some(id) = &entry.id {
                    let path = if folder.is_empty() { name.clone() } else { format!("{folder}/{name}") };
                    let entry_type = if entry.entry_type == EntryType::Folder { EntryType::Folder } else { EntryType::File { size: None } };
                    numbers.entry(id).or_default().push((path, entry_type));
                }
            }
        }
        Self { here, there, files, folders, numbers }
    }

    /// Where a known file or folder is here now.
    fn here(&mut self, tree: &Tree, path: &str, number: u64, node: &Node) -> Option<String> {
        // In its place, or nothing can be said.
        for at in path.match_indices('/').map(|(at, _)| &path[..at]).chain([path]) {
            match (self.here.get(at), &node.what) {
                (Some(Found::Blocked(_)), _) => return None,
                (Some(Found::File { .. }), What::File { .. }) | (Some(Found::Folder { .. }), What::Folder { .. }) if at == path => return Some(path.to_owned()),
                _ => {}
            }
        }
        match &node.what {
            What::File { hash, stamp, .. } => {
                let paths = self.files.get_mut(hash)?;
                let name = path.rsplit('/').next();
                let inode = |p: &str| if let Some(Found::File { stamp: Some(stamp), .. }) = self.here.get(p) { Some(stamp.inode) } else { None };
                let best = |p: &&str| (stamp.is_some() && inode(p) == stamp.map(|s| s.inode), p.rsplit('/').next() == name);
                let at = (0..paths.len()).max_by_key(|at| best(&paths[*at]))?;
                Some(paths.swap_remove(at).to_owned())
            }
            What::Folder { inode, .. } => {
                let at = *self.folders.get(&(*inode)?)?;
                let still = |(name, child): (&str, u64)| match (self.here.get(&format!("{at}/{name}")), tree.get(child).map(|c| &c.what)) {
                    (Some(Found::File { hash, .. }), Some(What::File { hash: its, .. })) => hash == its,
                    (Some(Found::Folder { inode }), Some(What::Folder { inode: its, .. })) => Some(*inode) == *its,
                    _ => false,
                };
                tree.inside(number).any(still).then(|| at.to_owned())
            }
        }
    }

    /// Where it is on the server.
    fn there(&self, tree: &Tree, path: &str, node: &Node) -> Option<String> {
        let mut at = ROOT;
        let mut folder = String::new();
        for name in path.split('/') {
            if self.there.failed.contains(&folder) || self.stuck(&folder, name) {
                return None;
            }
            // Not listed: nothing in it changed.
            let Some(entries) = self.there.listed.get(&folder) else { return Some(path.to_owned()) };
            at = tree.find(at, name)?;
            let its = tree.get(at)?;
            // Without a number at least the type tells.
            let same_type = |entry: &Entry| (entry.entry_type == EntryType::Folder) == matches!(its.what, What::Folder { .. });
            match entries.get(name).filter(|entry| same_type(entry)) {
                Some(entry) if its.id.is_none() || entry.id.is_none() || entry.id == its.id => {}
                _ => {
                    let is_folder = matches!(node.what, What::Folder { .. });
                    // More than one: a mount or a share. That is in doubt.
                    let [(place, entry_type)] = self.numbers.get(node.id.as_deref()?)?.as_slice() else { return None };
                    return ((*entry_type == EntryType::Folder) == is_folder).then(|| place.clone());
                }
            }
            folder = if folder.is_empty() { name.to_owned() } else { format!("{folder}/{name}") };
        }
        Some(path.to_owned())
    }

    fn stuck(&self, folder: &str, name: &str) -> bool {
        self.there.stuck.get(folder).is_some_and(|all| all.contains_key(name))
    }

    /// Whether the server has something at a path, as far as was listed.
    fn entry(&self, path: &str) -> Option<()> {
        let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
        let there = self.there.listed.get(folder).is_some_and(|entries| entries.contains_key(name)) || self.stuck(folder, name);
        there.then_some(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::tree::{Stamp, Why};

    /// Paths that end with `/` are folders. A file is its contents, or its
    /// number on the disk after a `@`; a folder is its number.
    type All<'a> = &'a [(&'a str, &'a str)];

    fn hash(text: &str) -> Hash {
        Sha256::digest(text.split('@').next().unwrap()).into()
    }

    fn stamp(text: &str) -> Option<Stamp> {
        Some(Stamp { inode: text.split_once('@')?.1.parse().ok()?, ..Stamp::default() })
    }

    /// What was: its number on the server is its place in the list.
    fn known(side: All<'_>) -> Tree {
        let mut tree = Tree::load(std::path::Path::new("/nowhere/at/all"), Some("x")).unwrap();
        for (n, (path, thing)) in side.iter().enumerate() {
            let path = path.trim_end_matches('/');
            let parent = path.rsplit_once('/').map_or(ROOT, |(up, _)| up.split('/').try_fold(ROOT, |at, name| tree.find(at, name)).unwrap());
            let what = match thing.parse() {
                Ok(inode) => What::Folder { done: None, inode: Some(inode) },
                Err(_) => What::File { hash: hash(thing), stamp: stamp(thing), etag: "e".into(), seen: true },
            };
            tree.add(Node { parent, name: path.rsplit('/').next().unwrap().into(), id: Some(n.to_string()), what });
        }
        tree
    }

    fn here(side: All<'_>) -> Here {
        side.iter().map(|(path, thing)| {
            let found = match thing.parse() {
                Ok(inode) => Found::Folder { inode },
                Err(_) if *thing == "?" => Found::Blocked(Why::Changing),
                Err(_) => Found::File { hash: hash(thing), stamp: stamp(thing) },
            };
            (path.trim_end_matches('/').to_owned(), found)
        }).collect()
    }

    /// Path and number of everything on the server.
    fn there(side: All<'_>) -> There {
        let mut there = There::default();
        there.listed.insert(String::new(), BTreeMap::new());
        for (path, id) in side {
            let entry_type = if path.ends_with('/') { EntryType::Folder } else { EntryType::File { size: Some(1) } };
            let path = path.trim_end_matches('/');
            let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
            if entry_type == EntryType::Folder {
                there.listed.entry(path.to_owned()).or_default();
            }
            let entry = Entry { name: name.into(), entry_type, etag: None, id: Some((*id).into()), modified: None, can_write: true, can_remove: true, can_move: true, encrypted: false };
            there.listed.entry(folder.to_owned()).or_default().insert(name.to_owned(), entry);
        }
        there
    }

    fn found(was: All<'_>, now_here: All<'_>, now_there: All<'_>) -> Vec<String> {
        moves(&known(was), &here(now_here), &there(now_there), &HashSet::new()).into_iter().map(|m| format!("{} {} > {}", match m.side { Some(Side::ThisComputer) => "here", Some(Side::Server) => "there", None => "both" }, m.from, m.to)).collect()
    }

    const NONE: [&str; 0] = [];

    #[test]
    fn files() {
        let was: All = &[("a", "one@1"), ("b", "two@2")];
        let same: All = &[("a", "0"), ("b", "1")];
        assert_eq!(found(was, was, same), NONE);
        assert_eq!(found(was, &[("c", "one@1"), ("b", "two@2")], same), ["there a > c"]);
        assert_eq!(found(was, was, &[("c", "0"), ("b", "1")]), ["here a > c"]);
        assert_eq!(found(was, &[("c", "one@1"), ("b", "two@2")], &[("c", "0"), ("b", "1")]), ["both a > c"]);
        assert_eq!(found(was, &[("c", "one@1"), ("b", "two@2")], &[("d", "0"), ("b", "1")]), ["here c > d"]);
        // Edited here and moved there still moves; edited and moved here is
        // in doubt.
        assert_eq!(found(was, &[("a", "edited@1"), ("b", "two@2")], &[("c", "0"), ("b", "1")]), ["here a > c"]);
        assert_eq!(found(was, &[("c", "edited@1"), ("b", "two@2")], same), NONE);
        // Moved on one side and removed on the other.
        assert_eq!(found(was, &[("b", "two@2")], &[("c", "0"), ("b", "1")]), NONE);
        assert_eq!(found(was, &[("c", "one@1"), ("b", "two@2")], &[("b", "1")]), NONE);
        // Somebody made another one where it was.
        assert_eq!(found(was, was, &[("a", "9"), ("b", "1"), ("c", "0")]), ["here a > c"]);
        // Two that change places, and a place that is taken.
        assert_eq!(found(was, was, &[("a", "1"), ("b", "0")]), NONE);
        assert_eq!(found(was, &[("a", "one@1"), ("b", "two@2"), ("c", "x@3")], &[("c", "0"), ("b", "1")]), NONE);
        assert_eq!(found(was, &[("c", "one@1"), ("b", "two@2")], &[("a", "0"), ("b", "1"), ("c", "9")]), NONE);
        // The place of something known that is gone.
        assert_eq!(found(was, &[("a", "one@1")], &[("b", "0")]), NONE);
        // A copy of one that is still there.
        assert_eq!(found(was, &[("a", "one@1"), ("b", "two@2"), ("c", "one@5")], same), NONE);
    }

    /// The same answer as by comparing with each one before.
    #[test]
    fn places_that_touch() {
        let one = |a: &str, b: &str| inside(a, b) || inside(b, a);
        let mut x: u64 = 9;
        let mut path = || {
            let mut parts = Vec::new();
            loop {
                x ^= x << 13; x ^= x >> 7; x ^= x << 17;
                parts.push(["a", "b", "ab", "a b"][(x % 4) as usize]);
                if (x >> 8).is_multiple_of(3) || parts.len() > 5 { return parts.join("/") }
            }
        };
        let mut both = [0, 0];
        for _ in 0..500 {
            let (mut taken, mut all) = (Taken::default(), Vec::new());
            for _ in 0..6 {
                let next = path();
                let slow = all.iter().any(|p: &String| one(p, &next));
                assert_eq!(taken.touches(&next), slow, "{next} {all:?}");
                both[usize::from(slow)] += 1;
                taken.add(&next);
                all.push(next);
            }
        }
        assert!(both.iter().all(|n| *n > 300), "{both:?}");
    }

    /// Many files moved one by one: it must not grow with the square.
    #[test]
    fn very_many() {
        let time = |count: usize| {
            let names: Vec<(String, String, String, String)> = (0..count).map(|n| (format!("a/{n}"), format!("b/{n}"), format!("t{n}@{}", n + 10), (n + 2).to_string())).collect();
            let was: Vec<(&str, &str)> = [("a/", "7"), ("b/", "8")].into_iter().chain(names.iter().map(|n| (n.0.as_str(), n.2.as_str()))).collect();
            let now: Vec<(&str, &str)> = [("a/", "7"), ("b/", "8")].into_iter().chain(names.iter().map(|n| (n.1.as_str(), n.2.as_str()))).collect();
            let same: Vec<(&str, &str)> = [("a/", "0"), ("b/", "1")].into_iter().chain(names.iter().map(|n| (n.0.as_str(), n.3.as_str()))).collect();
            let (tree, here, there) = (known(&was), here(&now), there(&same));
            let start = std::time::Instant::now();
            assert_eq!(moves(&tree, &here, &there, &HashSet::new()).len(), count);
            start.elapsed()
        };
        let (small, large) = (time(2_000), time(20_000));
        println!("2,000: {small:?}, 20,000: {large:?}");
        assert!(large < small * 40 + std::time::Duration::from_millis(200), "{small:?} {large:?}");
    }

    #[test]
    fn which_of_several() {
        // The same contents twice: the disk's number decides, then the name.
        let was: All = &[("x/", "7"), ("a", "one@1"), ("b", "one@2")];
        let same: All = &[("x/", "0"), ("a", "1"), ("b", "2")];
        assert_eq!(found(was, &[("x/", "7"), ("c", "one@2"), ("d", "one@1")], same), ["there a > d", "there b > c"]);
        assert_eq!(found(was, &[("x/", "7"), ("x/b", "one"), ("x/a", "one")], same), ["there a > x/a", "there b > x/b"]);
        // Empty files are all the same.
        assert_eq!(found(&[("a", "")], &[("c", "")], &[("a", "0")]), NONE);
        // One number in two places is a share or a mount.
        assert_eq!(found(&[("a", "one@1")], &[("a", "one@1")], &[("c", "0"), ("d", "0")]), NONE);
        // A number that now stands for the other type.
        assert_eq!(found(&[("a", "one@1")], &[("a", "one@1")], &[("c/", "0")]), NONE);
    }

    #[test]
    fn folders() {
        let was: All = &[("a/", "7"), ("a/1", "one@1"), ("a/b/", "8"), ("a/b/2", "two@2")];
        let same: All = &[("a/", "0"), ("a/1", "1"), ("a/b/", "2"), ("a/b/2", "3")];
        // As one, not by the piece.
        assert_eq!(found(was, &[("z/", "7"), ("z/1", "one@1"), ("z/b/", "8"), ("z/b/2", "two@2")], same), ["there a > z"]);
        assert_eq!(found(was, was, &[("z/", "0"), ("z/1", "1"), ("z/b/", "2"), ("z/b/2", "3")]), ["here a > z"]);
        assert_eq!(found(was, &[("a/", "7"), ("a/1", "one@1"), ("c/", "8"), ("c/2", "two@2")], same), ["there a/b > c"]);
        // The disk's number alone is not enough: nothing known is in it.
        assert_eq!(found(was, &[("z/", "7"), ("z/new", "x@9")], same), NONE);
        assert_eq!(found(was, &[("z/", "7"), ("z/1", "another@9")], same), NONE);
        // Something in it is enough, even if the rest was changed.
        assert_eq!(found(was, &[("z/", "7"), ("z/1", "another@9"), ("z/b/", "8")], same), ["there a > z"]);
        // Never into itself, by way of a new folder with the old name; what
        // is in it moves.
        assert_eq!(found(&[("a/", "7"), ("a/1", "one@1")], &[("a/", "7"), ("a/1", "one@1")], &[("a/", "9"), ("a/in/", "0"), ("a/in/1", "1")]), ["here a/1 > a/in/1"]);
        // Two that would meet: the second waits for the next round.
        assert_eq!(found(&[("a/", "7"), ("a/1", "one@1"), ("f", "two@2")], &[("a/", "7"), ("a/1", "one@1"), ("f", "two@2")], &[("z/", "0"), ("z/1", "1"), ("z/f", "2")]), ["here a > z"]);
    }

    /// Made here a moment ago, so its number on the server is not known yet,
    /// and somebody has put something of the other type there since.
    #[test]
    fn without_a_number() {
        for (was, now_here, now_there) in [(&[("a/", "7"), ("a/1", "one@1")][..], &[("z/", "7"), ("z/1", "one@1")][..], ("a", "5")), (&[("a", "one@1")], &[("z", "one@1")], ("a/", "5"))] {
            let mut tree = known(was);
            let node = Node { id: None, ..tree.get(1).unwrap().clone() };
            tree.set(1, node);
            assert!(moves(&tree, &here(now_here), &there(&[now_there]), &HashSet::new()).iter().all(|m| m.number != 1));
        }
    }

    #[test]
    fn in_doubt() {
        let was: All = &[("a/", "7"), ("a/1", "one@1"), ("b/", "8"), ("b/2", "two@2")];
        // The folder it was in cannot be read here.
        assert_eq!(found(was, &[("a", "?"), ("b/", "8"), ("b/2", "two@2"), ("c", "one@5")], &[("a/", "0"), ("a/1", "1"), ("b/", "2"), ("b/2", "3")]), NONE);
        // Or could not be listed there.
        let mut now = there(&[("a/", "0"), ("b/", "2"), ("b/2", "3"), ("c", "1")]);
        assert_eq!(moves(&known(was), &here(was), &now, &HashSet::new()).len(), 1);
        now.listed.remove("a");
        now.failed.insert("a".into());
        assert_eq!(moves(&known(was), &here(was), &now, &HashSet::new()), []);
        // Moved here, but nobody knows whether it is still there.
        let moved = here(&[("a/", "7"), ("c", "one@1"), ("b/", "8"), ("b/2", "two@2")]);
        let without_c = |mut there: There| {
            there.listed.get_mut("").unwrap().remove("c");
            there
        };
        let mut now = without_c(now);
        assert_eq!(moves(&known(was), &moved, &now, &HashSet::new()), []);
        // Not listed because nothing changed in it: it is where it was.
        now.failed.clear();
        assert_eq!(moves(&known(was), &here(was), &now, &HashSet::new()), []);
        assert_eq!(moves(&known(was), &moved, &now, &HashSet::new()).len(), 1);
        // One that could not be moved before is left to the other way.
        let now = there(&[("a/", "0"), ("a/one", "1"), ("b/", "2"), ("b/2", "3")]);
        assert_eq!(moves(&known(was), &here(was), &now, &HashSet::new()).len(), 1);
        assert_eq!(moves(&known(was), &here(was), &now, &HashSet::from([2])), []);
    }
}
