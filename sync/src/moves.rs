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

use std::collections::{BTreeMap, HashMap, HashSet};

use sha2::{Digest, Sha256};

use crate::error::Side;
use crate::files::Hash;
use crate::plan::There;
use crate::storage::EntryType;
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
    for (path, number, node) in &known {
        if leave.contains(number) || found.iter().any(|m| [&m.from, &m.to].iter().any(|p| touches(p, path))) {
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
        if !free || paths.contains(to.as_str()) || inside(&from, &to) || found.iter().any(|m| [&m.from, &m.to].iter().any(|p| touches(p, &to) || touches(p, &from))) {
            continue;
        }
        found.push(Move { number: *number, side, from, to });
    }
    found
}

fn inside(outer: &str, inner: &str) -> bool {
    inner.strip_prefix(outer).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn touches(a: &str, b: &str) -> bool {
    inside(a, b) || inside(b, a)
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
            if self.there.failed.contains(&folder) {
                return None;
            }
            // Not listed: nothing in it changed.
            let Some(entries) = self.there.listed.get(&folder) else { return Some(path.to_owned()) };
            at = tree.find(at, name)?;
            let its = tree.get(at)?;
            match entries.get(name) {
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

    /// Whether the server has something at a path, as far as was listed.
    fn entry(&self, path: &str) -> Option<()> {
        let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
        self.there.listed.get(folder).map(BTreeMap::keys)?.any(|n| n == name).then_some(())
    }
}
