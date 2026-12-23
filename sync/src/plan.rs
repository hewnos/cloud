// SPDX-License-Identifier: GPL-3.0-or-later
//! Decides what a sync of a tree of files does, from what is known, what is
//! here and what is on the server. Nothing here touches a disk or a network,
//! so every combination can be tried in a test.
//!
//! The rules: a change goes to the other side. A change wins over a removal.
//! Changed on both sides, the server's version gets the name and the one
//! here is kept beside. Something that cannot be read or handled is neither
//! changed nor gone: it and the folders around it stay as they are.
//!
//! When a file became a folder or the other way round, the old one goes
//! first and the new one comes in another round (`Plan::again`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::storage::{Entry, EntryType};
use crate::tree::{Found, Here, ROOT, Tree, What, Why, passing, usable_here};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Act {
    /// Both have the folder; from now on it is known.
    Learn,
    /// The server has the version that was sent.
    Seen,
    MakeHere,
    MakeThere,
    /// The server's version comes here. If something else than the known
    /// version is in its place, that is kept as a conflict.
    Get,
    /// Over the known version, or the one listed.
    Send,
    SendNew,
    RemoveHere,
    RemoveThere,
    /// Gone on both sides.
    Forget,
    /// Something of the other type has its name on the server: what is here
    /// gets another name. It has a number only if it is the known one.
    MoveAside,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Step {
    pub act: Act,
    /// Names parted by `/`.
    pub path: String,
    pub node: Option<u64>,
    pub entry: Option<Entry>,
}

/// Why something was left alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Trouble {
    Here(Why),
    /// Its name on the server cannot be a file's name here.
    Name,
    Encrypted,
    /// The server did not list the folder.
    Unlisted,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Plan {
    /// In this order: a folder comes before what is in it.
    pub steps: Vec<Step>,
    /// Then these: a folder comes after what was in it.
    pub removals: Vec<Step>,
    pub troubles: Vec<(String, Trouble)>,
    /// Known files that are missing here, and on the server, also where a
    /// change brings them back.
    pub missing_here: Vec<u64>,
    pub missing_there: Vec<u64>,
    /// Known files for which the server has another version, with its tag.
    pub replaced: Vec<(u64, String)>,
    /// Another round is needed after this one.
    pub again: bool,
}

/// The folders that were listed on the server, by path, with what is in
/// them. A known folder that is not among them has the tag of the last time,
/// so nothing in it changed.
#[derive(Default)]
pub(crate) struct There {
    pub listed: HashMap<String, BTreeMap<String, Entry>>,
    /// Folders the server did not list. Nothing is known about them.
    pub failed: HashSet<String>,
    /// By folder, names that are to be left alone, and why: the server could
    /// say nothing about them, or they cannot be here.
    pub stuck: HashMap<String, BTreeMap<String, Trouble>>,
}

/// A folder here.
#[derive(Default)]
struct Dir<'a>(BTreeMap<&'a str, (&'a Found, Dir<'a>)>);

impl Dir<'_> {
    /// Anything in it, however deep, that must stay where it is.
    fn stuck(&self) -> Option<Why> {
        self.0.values().find_map(|(found, inner)| if let Found::Blocked(why) = found { Some(*why) } else { inner.stuck() })
    }
}

/// One name here.
#[derive(Clone, Copy)]
enum H<'a> {
    Missing,
    Same,
    File,
    Folder(&'a Dir<'a>),
    Stuck(Why),
}

/// One name on the server.
#[derive(Clone, Copy)]
enum T<'a> {
    Missing,
    /// As it is known, with all that is in it. What is not known is not
    /// there.
    Same,
    File(&'a Entry),
    Folder(&'a Entry),
    Stuck(Trouble),
}

/// What is in a folder on the server.
#[derive(Clone, Copy)]
enum Inside<'a> {
    Nothing,
    Same,
    Listed(&'a BTreeMap<String, Entry>),
}

/// What becomes of a folder, by what is in it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum End {
    /// All of it goes, or there is nothing.
    Gone,
    /// Something could not be dealt with. Leave the folder.
    Stuck,
    Stays,
}

/// What the person decided about known files.
#[derive(Default)]
pub(crate) struct Wanted {
    /// To be put back on whichever side they are missing.
    pub restore: HashSet<u64>,
    /// This computer's version goes over the server's with this tag, and over
    /// no other.
    pub mine: HashMap<u64, String>,
}

pub(crate) fn plan(tree: &Tree, here: &Here, there: &There, wanted: &Wanted) -> Plan {
    let mut top = Dir::default();
    for (path, found) in here {
        let (mut at, mut names) = (&mut top, path.split('/').peekable());
        while let Some(name) = names.next() {
            if names.peek().is_none() {
                at.0.insert(name, (found, Dir::default()));
                break;
            }
            // The map is in order, so its folder came before it, unless that
            // vanished while it was read.
            let Some((_, inner)) = at.0.get_mut(name) else { break };
            at = inner;
        }
    }
    let mut planner = Planner { tree, there, wanted, plan: Plan::default() };
    let inside = match there.listed.get("") {
        _ if there.failed.contains("") => {
            planner.trouble("", Trouble::Unlisted);
            return planner.plan;
        }
        Some(entries) => Inside::Listed(entries),
        None => Inside::Same,
    };
    planner.folder(Some(ROOT), "", Some(&top), inside);
    planner.plan
}

struct Planner<'a> {
    tree: &'a Tree,
    there: &'a There,
    wanted: &'a Wanted,
    plan: Plan,
}

impl<'a> Planner<'a> {
    fn step(&mut self, act: Act, path: &str, node: Option<u64>, entry: Option<&Entry>) {
        self.plan.steps.push(Step { act, path: path.to_owned(), node, entry: entry.cloned() });
    }

    fn removal(&mut self, act: Act, path: &str, node: u64) {
        self.plan.removals.push(Step { act, path: path.to_owned(), node: Some(node), entry: None });
    }

    fn trouble(&mut self, path: &str, trouble: Trouble) {
        self.plan.troubles.push((path.to_owned(), trouble));
    }

    /// All that is in a folder, on any side. `known` is its number.
    fn folder(&mut self, known: Option<u64>, path: &str, here: Option<&Dir<'_>>, there: Inside<'a>) -> End {
        let mut names: BTreeSet<&str> = BTreeSet::new();
        names.extend(known.iter().flat_map(|k| self.tree.inside(*k)).map(|(name, _)| name));
        names.extend(here.iter().flat_map(|d| d.0.keys()));
        if let Inside::Listed(entries) = there {
            // Files of the moment are never looked at here, so they would
            // look removed.
            names.extend(entries.keys().map(String::as_str).filter(|name| !passing(name)));
        }
        let stuck = if matches!(there, Inside::Listed(_)) { self.there.stuck.get(path) } else { None };
        names.extend(stuck.into_iter().flat_map(BTreeMap::keys).map(String::as_str).filter(|name| !passing(name)));
        let mut end = End::Gone;
        for name in names {
            let stuck = stuck.and_then(|all| all.get(name));
            let path = if path.is_empty() { name.to_owned() } else { format!("{path}/{name}") };
            let number = known.and_then(|k| self.tree.find(k, name));
            if let Some(trouble) = stuck {
                self.trouble(&path, *trouble);
                end = end.max(End::Stuck);
                continue;
            }
            end = end.max(self.one(number, &path, name, here, there));
        }
        end
    }

    fn one(&mut self, number: Option<u64>, path: &str, name: &str, here: Option<&Dir<'_>>, there: Inside<'a>) -> End {
        let known = number.and_then(|n| Some((n, &self.tree.get(n)?.what)));
        let h = match here.and_then(|d| d.0.get(name)) {
            None => H::Missing,
            Some((Found::Folder { .. }, inner)) => H::Folder(inner),
            Some((Found::File { hash, .. }, _)) => match known {
                Some((_, What::File { hash: its, .. })) if its == hash => H::Same,
                _ => H::File,
            },
            Some((Found::Blocked(why), _)) => H::Stuck(*why),
        };
        let t = match there {
            Inside::Nothing => T::Missing,
            Inside::Same => T::Same,
            Inside::Listed(entries) => match entries.get(name) {
                None => T::Missing,
                Some(_) if !usable_here(name) => T::Stuck(Trouble::Name),
                Some(entry) if entry.encrypted => T::Stuck(Trouble::Encrypted),
                Some(entry) if entry.entry_type == EntryType::Folder => T::Folder(entry),
                Some(entry) => match known {
                    Some((_, What::File { etag, .. })) if entry.etag.as_ref() == Some(etag) => T::Same,
                    _ => T::File(entry),
                },
            },
        };
        match (h, t) {
            (H::Stuck(why), _) => {
                // A link that was never known and is nowhere else is not ours.
                if known.is_some() || !matches!(t, T::Missing) || why != Why::NotAFile {
                    self.trouble(path, Trouble::Here(why));
                }
                return End::Stuck;
            }
            (_, T::Stuck(trouble)) => {
                self.trouble(path, trouble);
                return End::Stuck;
            }
            _ => {}
        }
        match known {
            None => self.unknown(path, h, t),
            Some((number, What::File { seen, etag, .. })) => self.known_file(number, *seen, !etag.is_empty(), path, h, t),
            Some((number, What::Folder { .. })) => self.known_folder(number, path, h, t),
        }
    }

    /// What is in a folder the server has.
    fn listed(&mut self, path: &str, known: bool) -> Option<Inside<'a>> {
        match self.there.listed.get(path) {
            Some(entries) => Some(Inside::Listed(entries)),
            None if known && !self.there.failed.contains(path) => Some(Inside::Same),
            None => {
                self.trouble(path, Trouble::Unlisted);
                None
            }
        }
    }

    fn unknown(&mut self, path: &str, h: H<'_>, t: T<'a>) -> End {
        let (act, entry, inner, inside) = match (h, t) {
            (H::Missing, T::Missing | T::Same) => return End::Gone,
            (H::File | H::Same, T::Missing | T::Same) => (Act::SendNew, None, None, None),
            (_, T::File(entry)) if !matches!(h, H::Folder(_)) => (Act::Get, Some(entry), None, None),
            (H::Folder(inner), T::Missing | T::Same) => (Act::MakeThere, None, Some(inner), Some(Inside::Nothing)),
            (H::Missing, T::Folder(entry)) => {
                let Some(inside) = self.listed(path, false) else { return End::Stuck };
                (Act::MakeHere, Some(entry), None, Some(inside))
            }
            (H::Folder(inner), T::Folder(entry)) => {
                let Some(inside) = self.listed(path, false) else { return End::Stuck };
                (Act::Learn, Some(entry), Some(inner), Some(inside))
            }
            // A file and a folder with one name.
            _ => return self.move_aside(path, None, h),
        };
        self.step(act, path, None, entry);
        if let Some(inside) = inside {
            self.folder(None, path, inner, inside);
        }
        End::Stays
    }

    fn move_aside(&mut self, path: &str, node: Option<u64>, h: H<'_>) -> End {
        if let H::Folder(inner) = h
            && let Some(why) = inner.stuck()
        {
            self.trouble(path, Trouble::Here(why));
            return End::Stuck;
        }
        self.plan.again = true;
        self.step(Act::MoveAside, path, node, None);
        End::Stays
    }

    fn known_file(&mut self, number: u64, seen: bool, tagged: bool, path: &str, h: H<'_>, t: T<'a>) -> End {
        let restore = self.wanted.restore.contains(&number);
        let (gone_here, gone_there) = (matches!(h, H::Missing | H::Folder(_)), matches!(t, T::Missing | T::Folder(_)));
        if gone_here {
            self.plan.missing_here.push(number);
        }
        // Until it was seen there, it may never have arrived.
        if gone_there && seen {
            self.plan.missing_there.push(number);
        }
        // One without a known tag was sent from here to a server that does
        // not tell tags at once: most likely this is it.
        if tagged && let (H::Same | H::File, T::File(Entry { etag: Some(etag), .. })) = (h, t) {
            self.plan.replaced.push((number, etag.clone()));
        }
        let node = Some(number);
        match (h, t) {
            (H::Same | H::File, T::File(entry)) if self.wanted.mine.contains_key(&number) && self.wanted.mine.get(&number) == entry.etag.as_ref() => self.step(Act::Send, path, node, Some(entry)),
            (H::Same, T::Same) if seen => {}
            (H::Same, T::Same) => self.step(Act::Seen, path, node, None),
            (H::File, T::Same) => self.step(Act::Send, path, node, None),
            (H::Missing, T::Same) if restore => self.step(Act::Get, path, node, None),
            (H::Missing, T::Same) => {
                self.removal(Act::RemoveThere, path, number);
                return End::Gone;
            }
            (H::Missing | H::Same | H::File, T::File(entry)) => self.step(Act::Get, path, node, Some(entry)),
            (H::Missing, T::Missing) => {
                self.removal(Act::Forget, path, number);
                return End::Gone;
            }
            (H::Same, T::Missing) if seen && !restore => {
                self.removal(Act::RemoveHere, path, number);
                return End::Gone;
            }
            (H::Same | H::File, T::Missing) => self.step(Act::SendNew, path, node, None),
            // From here on something of the other type is in its place.
            _ => {
                match (h, t) {
                    (H::Folder(_), T::Same) if !restore => self.removal(Act::RemoveThere, path, number),
                    (H::Same, T::Folder(_)) if !restore => self.removal(Act::RemoveHere, path, number),
                    (H::Folder(_), T::Same | T::File(_)) | (H::Same | H::File, T::Folder(_)) => return self.move_aside(path, node.filter(|_| !gone_here), h),
                    _ => self.removal(Act::Forget, path, number),
                }
                self.plan.again = true;
            }
        }
        End::Stays
    }

    fn known_folder(&mut self, number: u64, path: &str, h: H<'_>, t: T<'a>) -> End {
        let inner = if let H::Folder(inner) = h { Some(inner) } else { None };
        let inside = match t {
            T::Same | T::Folder(_) => match self.listed(path, true) {
                Some(inside) => Some(inside),
                None => return End::Stuck,
            },
            _ => None,
        };
        let (steps, removals, troubles) = (self.plan.steps.len(), self.plan.removals.len(), self.plan.troubles.len());
        let mut end = self.folder(Some(number), path, inner, inside.unwrap_or(Inside::Nothing));
        if end == End::Gone && self.wanted.restore.contains(&number) {
            end = End::Stays;
        }
        let entry = if let T::Folder(entry) = t { Some(entry) } else { None };
        let other_type = matches!(h, H::File | H::Same) || matches!(t, T::File(_));
        match (inner.is_some(), inside.is_some(), end) {
            (true, true, _) => return End::Stays,
            (false, false, _) => self.removal(Act::Forget, path, number),
            (_, _, End::Stuck) => return End::Stuck,
            (here, _, End::Gone) => self.removal(if here { Act::RemoveHere } else { Act::RemoveThere }, path, number),
            // Something in it stays, but its name is taken by a file.
            (_, _, End::Stays) if other_type => {
                self.plan.steps.truncate(steps);
                self.plan.removals.truncate(removals);
                self.plan.troubles.truncate(troubles);
                return self.move_aside(path, inner.map(|_| number), h);
            }
            (here, _, End::Stays) => {
                let act = if here { Act::MakeThere } else { Act::MakeHere };
                self.plan.steps.insert(steps, Step { act, path: path.to_owned(), node: Some(number), entry: entry.cloned() });
            }
        }
        self.plan.again |= other_type;
        if other_type { End::Stays } else { end }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::Node;

    /// A file with its contents, or a folder.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum Thing {
        File(u8),
        Folder,
    }
    use Thing::{File, Folder};

    type Side = BTreeMap<String, Thing>;

    /// Two sides, what is known, and what was kept beside.
    struct World {
        tree: Tree,
        here: Side,
        there: Side,
        kept: Vec<u8>,
        wanted: Wanted,
        stuck: HashSet<String>,
    }

    fn side(things: &[(&str, Thing)]) -> Side {
        things.iter().map(|(path, thing)| ((*path).to_owned(), *thing)).collect()
    }

    fn tag(contents: u8) -> String {
        format!("\"{contents}\"")
    }

    fn up(path: &str) -> &str {
        path.rsplit_once('/').map_or("", |(up, _)| up)
    }

    fn last(path: &str) -> &str {
        path.rsplit_once('/').map_or(path, |(_, name)| name)
    }

    impl World {
        fn new(known: &Side, here: Side, there: Side) -> Self {
            let mut world = Self { tree: Tree::load(std::path::Path::new("/nowhere/at/all"), Some("x")).unwrap(), here, there, kept: Vec::new(), wanted: Wanted::default(), stuck: HashSet::new() };
            for (path, thing) in known {
                world.know(path, *thing, true);
            }
            world
        }

        fn number(&self, path: &str) -> Option<u64> {
            path.split('/').filter(|n| !n.is_empty()).try_fold(ROOT, |at, name| self.tree.find(at, name))
        }

        fn know(&mut self, path: &str, thing: Thing, seen: bool) {
            let what = match thing {
                File(contents) => What::File { hash: [contents; 32], stamp: None, etag: tag(contents), seen },
                Folder => What::Folder { done: None, inode: None },
            };
            let node = Node { parent: self.number(up(path)).expect("its folder is known"), name: last(path).into(), id: None, what };
            match self.number(path) {
                Some(number) => self.tree.set(number, node),
                None => drop(self.tree.add(node)),
            }
        }

        fn plan(&self, sparse: bool) -> Plan {
            let mut here: Here = self.here.iter().map(|(path, thing)| (path.clone(), match thing {
                File(contents) => Found::File { hash: [*contents; 32], stamp: None },
                Folder => Found::Folder { inode: 0 },
            })).collect();
            for path in &self.stuck {
                here.insert(path.clone(), Found::Blocked(Why::Changing));
            }
            let mut there = There::default();
            let folders = self.there.iter().filter(|(_, thing)| **thing == Folder).map(|(path, _)| path.as_str());
            for folder in std::iter::once("").chain(folders) {
                let inside: BTreeMap<String, Entry> = self.there.iter().filter(|(path, _)| up(path) == folder).map(|(path, thing)| {
                    let (entry_type, etag) = match thing {
                        File(contents) => (EntryType::File { size: None }, Some(tag(*contents))),
                        Folder => (EntryType::Folder, None),
                    };
                    (last(path).to_owned(), Entry { name: last(path).into(), entry_type, etag, id: None, modified: None, can_write: true, can_remove: true, can_move: true, encrypted: false })
                }).collect();
                // As with a server whose tags show it: a folder in which
                // nothing changed is not listed.
                let below = |path: &str| folder.is_empty() || path.strip_prefix(folder).is_some_and(|rest| rest.starts_with('/'));
                let known: Side = self.tree.iter().map(|(number, node)| (self.tree.names(number).unwrap().join("/"), match &node.what {
                    What::File { hash, .. } => File(hash[0]),
                    What::Folder { .. } => Folder,
                })).filter(|(path, _)| below(path)).collect();
                let now: Side = self.there.iter().filter(|(path, _)| below(path)).map(|(path, thing)| (path.clone(), *thing)).collect();
                let is_known = folder.is_empty() || self.number(folder).is_some_and(|n| matches!(self.tree.get(n).unwrap().what, What::Folder { .. }));
                if !(sparse && is_known && known == now) {
                    there.listed.insert(folder.to_owned(), inside);
                }
            }
            plan(&self.tree, &here, &there, &self.wanted)
        }

        /// Does what the plan says, and complains when it cannot be done.
        fn carry_out(&mut self, plan: &Plan) {
            for step in plan.steps.iter().chain(&plan.removals) {
                let path = step.path.as_str();
                let folder_at = |side: &Side| assert!(up(path).is_empty() || side.get(up(path)) == Some(&Folder), "no folder for {step:?}");
                let empty = |side: &Side| assert!(!side.keys().any(|p| up(p) == path), "not empty: {step:?}");
                assert!(step.act == Act::MoveAside || step.node.is_some() == self.number(path).is_some(), "{step:?}");
                match step.act {
                    Act::Learn => {
                        assert_eq!((self.here[path], self.there[path]), (Folder, Folder));
                        self.know(path, Folder, true);
                    }
                    Act::Seen => self.know(path, self.there[path], true),
                    Act::MakeHere => {
                        folder_at(&self.here);
                        assert_eq!(self.here.insert(path.into(), Folder), None, "{step:?}");
                        self.know(path, Folder, true);
                    }
                    Act::MakeThere => {
                        folder_at(&self.there);
                        assert_eq!(self.there.insert(path.into(), Folder), None, "{step:?}");
                        self.know(path, Folder, true);
                    }
                    Act::Get => {
                        folder_at(&self.here);
                        let new = self.there[path];
                        let known = self.number(path).and_then(|n| if let What::File { hash, .. } = &self.tree.get(n).unwrap().what { Some(hash[0]) } else { None });
                        match self.here.insert(path.into(), new) {
                            Some(File(old)) if Some(old) != known && File(old) != new => self.kept.push(old),
                            Some(Folder) => panic!("a file over a folder: {step:?}"),
                            _ => {}
                        }
                        self.know(path, new, true);
                    }
                    Act::Send | Act::SendNew => {
                        folder_at(&self.there);
                        let old = self.there.insert(path.into(), self.here[path]);
                        assert_eq!(old.is_some(), step.act == Act::Send, "{step:?}");
                        self.know(path, self.here[path], true);
                    }
                    Act::RemoveHere | Act::RemoveThere => {
                        let side = if step.act == Act::RemoveHere { &mut self.here } else { &mut self.there };
                        empty(side);
                        assert!(side.remove(path).is_some(), "{step:?}");
                        self.tree.forget(step.node.unwrap());
                    }
                    Act::Forget => self.tree.forget(step.node.unwrap()),
                    Act::MoveAside => {
                        if let Some(node) = step.node {
                            let is_folder = matches!(self.tree.get(node).unwrap().what, What::Folder { .. });
                            assert_eq!(self.here[path] == Folder, is_folder, "not the known one: {step:?}");
                        }
                        let free = format!("{path}-2");
                        assert!(!self.here.contains_key(&free) && !self.there.contains_key(&free));
                        let moved: Vec<String> = self.here.keys().filter(|p| *p == path || p.starts_with(&format!("{path}/"))).cloned().collect();
                        for old in moved {
                            let thing = self.here.remove(&old).unwrap();
                            self.here.insert(old.replacen(path, &free, 1), thing);
                        }
                    }
                }
            }
        }

        fn sync(&mut self, sparse: bool) -> usize {
            for round in 0..6 {
                let plan = self.plan(sparse);
                assert_eq!(plan.troubles, []);
                if plan.steps.is_empty() && plan.removals.is_empty() {
                    assert!(!plan.again);
                    return round;
                }
                self.carry_out(&plan);
                if !plan.again {
                    // One round is enough, or it said so.
                    let rest = self.plan(sparse);
                    assert_eq!((&rest.steps, &rest.removals), (&vec![], &vec![]), "after {plan:?}");
                }
            }
            panic!("it never comes to rest");
        }

        fn contents(&self) -> BTreeSet<u8> {
            self.here.values().chain(self.there.values()).filter_map(|t| if let File(c) = t { Some(*c) } else { None }).chain(self.kept.iter().copied()).collect()
        }
    }

    /// What can be at one place, with a folder's contents one level down.
    /// Contents from `new` on are not known.
    fn all_sides(new: u8) -> Vec<Side> {
        let mut all = vec![side(&[])];
        for contents in [1, new] {
            all.push(side(&[("a", File(contents))]));
        }
        for x in [None, Some(File(2)), Some(File(new + 1)), Some(Folder)] {
            for y in [None, Some(File(3)), Some(File(new + 2))] {
                let mut one = side(&[("a", Folder)]);
                one.extend(x.map(|x| ("a/x".to_owned(), x)));
                one.extend(y.map(|y| ("a/y".to_owned(), y)));
                all.push(one);
            }
        }
        all
    }

    /// Everything known before against everything here and there: both sides
    /// become the same, and nothing new is lost.
    #[test]
    fn every_combination() {
        let known: Vec<Side> = all_sides(1);
        let mut count = 0;
        for known in &known {
            for here in all_sides(10) {
                for there in all_sides(20) {
                    for sparse in [false, true] {
                        let mut world = World::new(known, here.clone(), there.clone());
                        let case = format!("known {known:?}\nhere {here:?}\nthere {there:?}");
                        let new: Vec<u8> = world.contents().into_iter().filter(|c| *c >= 10).collect();
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| world.sync(sparse)));
                        assert!(result.is_ok(), "{case}");
                        assert_eq!(world.here, world.there, "{case}");
                        for contents in new {
                            assert!(world.contents().contains(&contents), "{contents} is lost\n{case}");
                        }
                        // With one side as before, the other side's is right.
                        for (same, other) in [(&here, &there), (&there, &here)] {
                            if same == known {
                                assert_eq!((&world.here, world.kept.len()), (other, 0), "{case}");
                            }
                        }
                        count += 1;
                    }
                }
            }
        }
        assert!(count > 6000, "{count}");
    }

    #[test]
    fn deep_trees_at_random() {
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = move |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % n as u64) as usize
        };
        for case in 0..3000 {
            let mut known = Side::new();
            let change = |next: &mut dyn FnMut(usize) -> usize, side: &mut Side, times: usize, new: u8| {
                for i in 0..times {
                    let folders: Vec<String> = std::iter::once(String::new()).chain(side.iter().filter(|(_, t)| **t == Folder).map(|(p, _)| p.clone())).collect();
                    let folder = &folders[next(folders.len())];
                    let name = ["p", "q", "r"][next(3)];
                    let path = if folder.is_empty() { name.to_owned() } else { format!("{folder}/{name}") };
                    side.retain(|p, _| *p != path && !p.starts_with(&format!("{path}/")));
                    match next(5) {
                        0 | 1 => drop(side.insert(path, File(new + i as u8))),
                        2 | 3 => drop(side.insert(path, Folder)),
                        _ => {}
                    }
                }
            };
            change(&mut next, &mut known, 12, 1);
            let (mut here, mut there) = (known.clone(), known.clone());
            change(&mut next, &mut here, 4, 100);
            change(&mut next, &mut there, 4, 200);
            let mut world = World::new(&known, here.clone(), there.clone());
            // One thing here cannot be read: nothing touches it, what is in
            // it, or the folders it is in.
            if let Some(stuck) = here.keys().nth(next(here.len().max(1))) {
                world.stuck.insert(stuck.clone());
                let plan = world.plan(case % 2 == 0);
                world.stuck.clear();
                for step in plan.steps.iter().chain(&plan.removals) {
                    let within = |outer: &str, inner: &str| inner == outer || inner.starts_with(&format!("{outer}/"));
                    assert!(!within(stuck, &step.path), "{stuck}: {step:?}");
                    // A known file whose place a folder has now may go there.
                    let was_file = matches!(known.get(&step.path), Some(File(_)));
                    let harms = matches!(step.act, Act::RemoveHere | Act::MoveAside) || step.act == Act::RemoveThere && !was_file;
                    assert!(!harms || !within(&step.path, stuck), "{stuck}: {step:?}");
                }
            }
            let new: Vec<u8> = world.contents().into_iter().filter(|c| *c >= 100).collect();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| world.sync(case % 2 == 0)));
            let all = format!("known {known:?}\nhere {here:?}\nthere {there:?}");
            assert!(result.is_ok() && world.here == world.there, "{all}\nnow {:?}\nand {:?}", world.here, world.there);
            assert!(new.iter().all(|c| world.contents().contains(c)), "{all}\nkept {:?} now {:?}", world.kept, world.here);
        }
    }

    /// What cannot be read is not gone, and the folder it is in stays.
    #[test]
    fn what_is_stuck_stays() {
        let known = side(&[("a", Folder), ("a/x", File(1)), ("a/y", File(2))]);
        // Removed on the server, and one file is being written here.
        let mut world = World::new(&known, known.clone(), side(&[]));
        world.stuck.insert("a/x".into());
        let plan = world.plan(false);
        assert_eq!(plan.troubles, [("a/x".to_owned(), Trouble::Here(Why::Changing))]);
        assert_eq!(plan.removals.iter().map(|s| (s.act, s.path.as_str())).collect::<Vec<_>>(), [(Act::RemoveHere, "a/y")]);
        assert_eq!(plan.steps, []);
        // An edit in the same folder still arrives, and its folder with it.
        world.here.insert("a/y".into(), File(9));
        let plan = world.plan(false);
        assert_eq!(plan.steps.iter().map(|s| (s.act, s.path.as_str())).collect::<Vec<_>>(), [(Act::MakeThere, "a"), (Act::SendNew, "a/y")]);
        // But not where a file has the folder's name.
        world.there = side(&[("a", File(8))]);
        let plan = world.plan(false);
        assert_eq!((plan.steps, plan.removals, plan.troubles), (vec![], vec![], vec![("a".to_owned(), Trouble::Here(Why::Changing))]));
        // The folder itself cannot be read: nothing below it is touched.
        let mut world = World::new(&known, side(&[]), known.clone());
        world.stuck.insert("a".into());
        let plan = world.plan(false);
        assert_eq!((plan.steps.len(), plan.removals.len(), plan.missing_here.len(), plan.troubles.len()), (0, 0, 0, 1));
        // The same on the server.
        for (failed, known_folder) in [("a", true), ("", true), ("a", false)] {
            let world = World::new(&if known_folder { known.clone() } else { Side::new() }, side(&[]), known.clone());
            let mut there = There::default();
            there.failed.insert(failed.into());
            if !failed.is_empty() {
                let entry = Entry { name: "a".into(), entry_type: EntryType::Folder, etag: None, id: None, modified: None, can_write: true, can_remove: true, can_move: true, encrypted: false };
                there.listed.insert(String::new(), BTreeMap::from([("a".to_owned(), entry)]));
            }
            let plan = super::plan(&world.tree, &Here::new(), &there, &Wanted::default());
            assert_eq!((plan.steps.len(), plan.removals.len(), plan.troubles), (0, 0, vec![(failed.to_owned(), Trouble::Unlisted)]));
        }
    }

    #[test]
    fn odd_entries_on_the_server() {
        let entry = |name: &str, encrypted| (name.to_owned(), Entry { name: name.into(), entry_type: EntryType::File { size: None }, etag: None, id: None, modified: None, can_write: true, can_remove: true, can_move: true, encrypted });
        let world = World::new(&side(&[]), side(&[]), side(&[]));
        let mut there = There::default();
        there.listed.insert(String::new(), BTreeMap::from([entry("../up", false), entry("film.part", false), entry("secret", true), entry("fine", false)]));
        // A link here where the server has a file, and one that is only here.
        let here = Here::from([("fine".to_owned(), Found::Blocked(Why::NotAFile)), ("link".to_owned(), Found::Blocked(Why::NotAFile))]);
        let plan = plan(&world.tree, &here, &there, &Wanted::default());
        assert_eq!((plan.steps, plan.removals), (vec![], vec![]));
        assert_eq!(plan.troubles, [("../up".to_owned(), Trouble::Name), ("fine".to_owned(), Trouble::Here(Why::NotAFile)), ("secret".to_owned(), Trouble::Encrypted)]);
    }

    /// Wanted back: all of it, on whichever side it is missing.
    #[test]
    fn put_back_on_either_side() {
        let known = side(&[("a", Folder), ("a/b", Folder), ("a/b/x", File(1)), ("a/empty", Folder), ("y", File(2))]);
        for gone_here in [true, false] {
            let (here, there) = if gone_here { (side(&[]), known.clone()) } else { (known.clone(), side(&[])) };
            let mut world = World::new(&known, here, there);
            let plan = world.plan(false);
            let (missing, none) = if gone_here { (&plan.missing_here, &plan.missing_there) } else { (&plan.missing_there, &plan.missing_here) };
            assert_eq!((missing.len(), none.len(), plan.removals.len(), plan.steps.len()), (2, 0, 5, 0));
            world.wanted.restore = world.tree.iter().map(|(number, _)| number).collect();
            world.sync(false);
            assert_eq!((&world.here, &world.there), (&known, &known));
        }
    }

    /// The server has another version of everything, and the person says that
    /// this is not wanted.
    #[test]
    fn mine_over_theirs() {
        let known = side(&[("a", Folder), ("a/x", File(1)), ("y", File(2))]);
        let mut world = World::new(&known, side(&[("a", Folder), ("a/x", File(1)), ("y", File(5))]), side(&[("a", Folder), ("a/x", File(8)), ("y", File(9))]));
        assert_eq!(world.plan(false).replaced.len(), 2);
        let etags = [("a/x", tag(8)), ("y", tag(9))].map(|(path, tag)| (path.split('/').fold(ROOT, |at, name| world.tree.find(at, name).unwrap()), tag));
        world.wanted.mine = etags.into();
        let plan = world.plan(false);
        assert_eq!(plan.steps.iter().map(|s| (s.act, s.path.as_str(), s.entry.as_ref().and_then(|e| e.etag.clone()))).collect::<Vec<_>>(), [(Act::Send, "a/x", Some(tag(8))), (Act::Send, "y", Some(tag(9)))]);
        world.carry_out(&plan);
        assert_eq!(world.there, world.here);
        assert_eq!(world.contents(), BTreeSet::from([1, 5]));
    }

    /// Sent, but never seen there: not removed here, sent again.
    #[test]
    fn a_file_the_server_was_not_seen_to_have() {
        let one = side(&[("x", File(1))]);
        let mut world = World::new(&Side::new(), one.clone(), side(&[]));
        world.know("x", File(1), false);
        let plan = world.plan(false);
        assert_eq!((plan.steps[0].act, plan.removals.len(), plan.missing_there.len()), (Act::SendNew, 0, 0));
        world.there = one;
        assert_eq!(world.plan(false).steps[0].act, Act::Seen);
        // An edit goes over it.
        world.here = side(&[("x", File(5))]);
        assert_eq!(world.plan(false).steps[0].act, Act::Send);
    }
}
