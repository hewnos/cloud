// SPDX-License-Identifier: GPL-3.0-or-later
//! Keeps a folder with files of any type, and folders in it, the same as one
//! on the server.
//!
//! A run looks at both sides, lets [`crate::plan`] decide, and does that.
//! When something changed in the meantime, or needs a second step, it starts
//! over, a few times at most. All changes here go through
//! [`crate::files`], by way of open folders: a folder that is exchanged for
//! a link in the last moment leads nowhere else.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{ErrorKind, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustix::fs::{AtFlags, Mode, OFlags, fadvise, mkdirat, openat, unlinkat};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::dav::Client;
use crate::error::{Error, Result, Side};
use crate::files::{Fill, Hash, Held, Mark, Place, Put, Ready, Taken, rename_new, seconds, sync_folder_entry, write_mark};
use crate::folder::{Answer, Conflict, KEEP_REMOVED, Problem, ProblemReason, Report, about_one_item, clock_after, collection_id, lock, new_id, server_problem, unusual, within};
use crate::plan::{Act, Plan, Step, There, Trouble, plan};
use crate::storage::{Entry, EntryType, Only};
use crate::tree::{Found, Here, MAX_DEPTH, Node, ROOT, Stamp, Tree, What, Why, look_around, passing, usable_here};

/// How often a run starts over by itself.
const ROUNDS: usize = 5;
/// The state is saved after this many changes, and so many files that came
/// are made safe on the disk together, or so many bytes.
const TOGETHER: usize = 50;
const TOGETHER_BYTES: u64 = 64 << 20;
/// How often every folder is listed, whatever its tag says.
const WHOLE_LIST: u64 = 7 * 24 * 60 * 60;
/// Open folders kept at hand.
const ROOMS: usize = 100;

/// Syncs `folder` with the folder at `remote` on the server once, with all
/// that is in them. Everything said of [`sync_folder`](crate::sync_folder)
/// holds here too. In the report and beside the state, files are named by
/// their path in the folder.
///
/// `remote`: from [`Client::files`], and below that as
/// [`Client::folder`] lists it.
pub fn sync_files(client: &Client, remote: &str, folder: &Path, state: &Path, answer: Answer) -> Result<Report> {
    let _lock = lock(state)?;
    let remote = client.below(remote, "")?;
    let mut tree = Tree::load(state, &remote)?;
    let clock = clock_after(pair_of(tree.note("clock")), seconds());
    tree.set_note("clock", json!([clock.0, clock.1]));
    Place::of_files(folder, state, "").forget_old(KEEP_REMOVED, clock.0);
    let top = match open_top(folder, &tree) {
        Ok(top) => top,
        Err(e) => {
            tree.set_note("last_error", json!([e.code(), seconds()]));
            tree.save()?;
            return Err(e);
        }
    };
    let mut run = Run { client, remote, state, tree, top, mark: None, counted: false, rooms: HashMap::new(), waiting: Vec::new(), parts: 0, unsaved: 0, report: Report::default(), tags: HashMap::new(), undone: HashSet::new(), raced: Vec::new(), no_room: false };
    let result = run.go(answer);
    let now = seconds();
    // What was done so far is kept, whatever stopped the rest.
    let finished = run.flush();
    let result = result.and(finished);
    match &result {
        Ok(()) => {
            run.tree.set_note("last_success", now.into());
            run.tree.set_note("last_error", Value::Null);
            run.tree.set_note("question", Value::Null);
        }
        Err(e) => run.tree.set_note("last_error", json!([e.code(), now])),
    }
    let problems: Vec<Value> = run.report.problems.iter().take(100).map(|p| json!([p.file, p.reason.code()])).collect();
    run.tree.set_note("problems", problems.into());
    if result.is_ok() {
        run.tree.set_note("busy", Value::Null);
    }
    let saved = run.save();
    result.and(saved).map(|()| run.report)
}

fn open_top(folder: &Path, tree: &Tree) -> Result<OwnedFd> {
    if tree.note("folder").is_null() {
        fs::create_dir_all(folder)?;
    }
    match File::options().read(true).custom_flags(OFlags::DIRECTORY.bits() as i32).open(folder) {
        Ok(file) => Ok(file.into()),
        Err(_) if !tree.note("folder").is_null() => Err(Error::OtherFolder),
        Err(e) => Err(e.into()),
    }
}

fn pair_of(note: &Value) -> (u64, u64) {
    (note[0].as_u64().unwrap_or(0), note[1].as_u64().unwrap_or(0))
}

/// The path of an open folder. It stays right when the folder is moved.
fn path_of(folder: &OwnedFd) -> PathBuf {
    // The dot makes it the folder, not a link to it.
    format!("/proc/self/fd/{}/.", folder.as_raw_fd()).into()
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn join(folder: &str, name: &str) -> String {
    if folder.is_empty() { name.to_owned() } else { format!("{folder}/{name}") }
}

/// An open folder in the synced one.
struct Room {
    folder: OwnedFd,
    place: Place,
}

/// A file that came and is not in its place yet.
struct Arrival {
    step: Step,
    entry: Entry,
    file: File,
    ready: Ready,
    size: u64,
}

struct Run<'a> {
    client: &'a Client,
    remote: String,
    state: &'a Path,
    tree: Tree,
    top: OwnedFd,
    /// The folder's mark, locked to the end of the run.
    mark: Option<Held>,
    /// This run changed something and has noted it.
    counted: bool,
    rooms: HashMap<String, Room>,
    waiting: Vec<Arrival>,
    /// Numbers for half files.
    parts: usize,
    unsaved: usize,
    report: Report,
    /// The tags of the folders listed in this round.
    tags: HashMap<String, Option<String>>,
    /// Folders in which something is left to do, with all around them.
    undone: HashSet<String>,
    /// What changed while the run was at work.
    raced: Vec<String>,
    /// The server is full. Everything but sending goes on.
    no_room: bool,
}

impl Run<'_> {
    fn go(&mut self, answer: Answer) -> Result<()> {
        self.attach(answer)?;
        self.note(answer);
        let mut whole = !within(self.tree.note("whole_list").as_u64().unwrap_or(0), WHOLE_LIST);
        for _ in 0..ROUNDS {
            self.report.problems.clear();
            self.undone.clear();
            self.raced.clear();
            let here = look_around(&path_of(&self.top), &self.tree, self.client.options().max_items, &self.client.options().cancel)?;
            let there = self.list(whole)?;
            let mut plan = plan(&self.tree, &here, &there, &self.numbers("restore"));
            // "Put them back" is for all that are missing by now.
            if let Answer::Restore { side } = answer {
                let more = going(&plan, side);
                if !more.is_empty() {
                    self.add_numbers("restore", &more);
                    plan = crate::plan::plan(&self.tree, &here, &there, &self.numbers("restore"));
                }
            }
            self.question(&plan)?;
            self.adopt_stamps(&here);
            for (path, trouble) in &plan.troubles {
                self.fail(path, trouble_reason(*trouble));
            }
            self.carry_out(&plan)?;
            for (path, tag) in std::mem::take(&mut self.tags) {
                // Before another round nothing is done: it must see all this
                // again.
                if !plan.again && !self.undone.contains(&path) {
                    self.done(&path, tag);
                }
            }
            if whole && self.undone.is_empty() {
                self.tree.set_note("whole_list", seconds().into());
            }
            self.save()?;
            whole = false;
            if !plan.again && self.raced.is_empty() {
                self.settle_decisions(&plan);
                break;
            }
        }
        // It never came to rest: say what it was about.
        let raced = std::mem::take(&mut self.raced);
        self.report.problems.extend(raced.into_iter().map(|file| Problem { file, reason: ProblemReason::ChangedMeanwhile }));
        if self.no_room { Err(Error::ServerFull) } else { Ok(()) }
    }

    /// Makes sure that this is the folder of the last time, or makes it the
    /// folder from now on.
    fn attach(&mut self, answer: Answer) -> Result<()> {
        let place = Place::of_files(&path_of(&self.top), self.state, "");
        let mark = place.mark();
        let ours = collection_id(&self.remote);
        let known = self.tree.note("folder").clone();
        // The mark is written before the state, so it may be one ahead.
        let is_it = mark.as_ref().is_some_and(|m| known[0] == m.id.as_str() && known[1].as_u64().is_some_and(|c| m.count == c || m.count == c + 1));
        let held = if is_it {
            place.hold()
        } else {
            if self.tree.len() > 0 && answer != Answer::UseThisFolder && !self.is_all_there()? {
                return Err(Error::OtherFolder);
            }
            if answer != Answer::UseThisFolder && mark.is_some_and(|m| m.collection != ours) {
                return Err(Error::FolderTaken);
            }
            if answer == Answer::UseThisFolder {
                // As with a lost state: compare everything, remove nothing.
                self.tree.clear();
            }
            self.tree.set_note("busy", true.into());
            let id = new_id()?;
            let held = place.set_mark(&Mark { id: id.clone(), collection: ours, count: 0 });
            if held.is_ok() {
                self.tree.set_note("folder", json!([id, 0]));
            }
            held
        };
        self.mark = Some(match held {
            Err(e) if e.kind() == ErrorKind::ResourceBusy => return Err(Error::AlreadyRunning),
            other => other?,
        });
        if self.tree.note("busy") == &Value::Bool(true) {
            self.recover("")?;
        }
        Ok(())
    }

    /// Whether the folder holds just what the state says. Then only its mark
    /// was lost.
    fn is_all_there(&self) -> Result<bool> {
        let here = look_around(&path_of(&self.top), &self.tree, self.client.options().max_items, &self.client.options().cancel)?;
        let same = |(number, node): (u64, &Node)| {
            let found = self.tree.names(number).and_then(|names| here.get(&names.join("/")));
            match (&node.what, found) {
                (What::Folder { .. }, Some(Found::Folder { .. })) => true,
                (What::File { hash, .. }, Some(Found::File { hash: now, .. })) => hash == now,
                _ => false,
            }
        };
        Ok(here.len() == self.tree.len() && self.tree.iter().all(same))
    }

    /// After a run that was cut off: puts files that lie between two places
    /// where they belong, in every folder.
    fn recover(&mut self, path: &str) -> Result<()> {
        self.client.options().cancel.check()?;
        let number = self.number(path);
        let known: Vec<(String, Hash, bool)> = number.into_iter().flat_map(|n| self.tree.inside(n)).filter_map(|(name, n)| if let What::File { hash, seen, .. } = &self.tree.get(n)?.what { Some((name.to_owned(), *hash, *seen)) } else { None }).collect();
        let Ok(room) = self.room(path) else { return Ok(()) };
        let mut folders = Vec::new();
        let mut any = false;
        for entry in fs::read_dir(&room.place.folder).into_iter().flatten().flatten() {
            let Ok(name) = entry.file_name().into_string() else { continue };
            any |= name.starts_with(".hewn-sync") && name != ".hewn-sync";
            if usable_here(&name) && !passing(&name) && entry.file_type().is_ok_and(|t| t.is_dir()) {
                folders.push(name);
            }
        }
        if any {
            let known: Vec<(&str, Hash, bool)> = known.iter().map(|(name, hash, seen)| (name.as_str(), *hash, *seen)).collect();
            room.place.recover(&known)?;
            room.place.settle_down()?;
        }
        if path.split('/').count() < MAX_DEPTH {
            for name in folders {
                self.recover(&join(path, &name))?;
            }
        }
        Ok(())
    }

    /// The server's folders, as far as their tags are new.
    fn list(&mut self, whole: bool) -> Result<There> {
        let mut there = There::default();
        let mut count = 0;
        let mut open = vec![String::new()];
        while let Some(path) = open.pop() {
            let list = match self.client.folder(&self.client.below(&self.remote, &path)?) {
                Ok(list) => list,
                Err(e) if !path.is_empty() && about_one_item(&e) => {
                    if e != Error::NotFound {
                        self.fail(&path, server_problem(&e));
                    }
                    there.failed.insert(path);
                    continue;
                }
                Err(e) => return Err(e),
            };
            count += list.entries.len();
            if count > self.client.options().max_items {
                return Err(Error::TooLarge);
            }
            if list.skipped > 0 {
                self.report.problems.push(Problem { file: path.clone(), reason: ProblemReason::UnusableName });
            }
            let mut inside = BTreeMap::new();
            for entry in list.entries {
                if entry.entry_type == EntryType::Folder && usable_here(&entry.name) && !entry.encrypted && !passing(&entry.name) {
                    let inner = join(&path, &entry.name);
                    let node = self.number(&inner).and_then(|n| self.tree.get(n));
                    let same = !whole && matches!(node, Some(Node { what: What::Folder { done: Some(done) }, .. }) if entry.etag.as_ref() == Some(done));
                    if inner.split('/').count() > MAX_DEPTH {
                        there.failed.insert(inner);
                    } else if !same {
                        open.push(inner);
                    }
                }
                inside.insert(entry.name.clone(), entry);
            }
            self.tags.insert(path.clone(), list.etag);
            there.listed.insert(path, inside);
        }
        Ok(there)
    }

    /// Notes with each file what the person answered, before anything can
    /// fail.
    fn note(&mut self, answer: Answer) {
        let (side, what) = match answer {
            Answer::Remove { side } => (side, "remove"),
            Answer::Restore { side } => (side, "restore"),
            Answer::None | Answer::UseThisFolder => return,
        };
        let question = self.tree.note("question").clone();
        if question["side"] == side_word(side) {
            let numbers = question["items"].as_array().into_iter().flatten().filter_map(Value::as_u64).collect::<Vec<_>>();
            self.add_numbers(what, &numbers);
            self.tree.set_note("question", Value::Null);
        }
    }

    fn numbers(&self, what: &str) -> HashSet<u64> {
        self.tree.note(what).as_array().into_iter().flatten().filter_map(Value::as_u64).collect()
    }

    fn add_numbers(&mut self, what: &str, more: &[u64]) {
        let mut all: Vec<u64> = self.numbers(what).into_iter().chain(more.iter().copied()).collect();
        all.sort_unstable();
        all.dedup();
        self.tree.set_note(what, all.into());
    }

    /// A decision is about something that is missing. What is back, or gone
    /// for good, is like any other.
    fn settle_decisions(&mut self, plan: &Plan) {
        let left: HashSet<u64> = if self.undone.is_empty() { HashSet::new() } else { plan.missing_here.iter().chain(&plan.missing_there).copied().collect() };
        for what in ["remove", "restore"] {
            let mut still: Vec<u64> = self.numbers(what).into_iter().filter(|n| left.contains(n) && self.tree.get(*n).is_some()).collect();
            still.sort_unstable();
            self.tree.set_note(what, if still.is_empty() { Value::Null } else { still.into() });
        }
    }

    /// Stops before an unusual share of the files on one side would go.
    fn question(&mut self, plan: &Plan) -> Result<()> {
        let total = self.tree.iter().filter(|(_, node)| matches!(node.what, What::File { .. })).count();
        let agreed: HashSet<u64> = &self.numbers("remove") | &self.numbers("restore");
        self.tree.set_note("question", Value::Null);
        for (side, missing) in [(Side::ThisComputer, &plan.missing_there), (Side::Server, &plan.missing_here)] {
            let all = going(plan, side);
            let is_file = |n: &u64| matches!(self.tree.get(*n), Some(Node { what: What::File { .. }, .. }));
            let count = all.iter().filter(|n| is_file(n) && !agreed.contains(n)).count();
            let open = missing.iter().filter(|n| !agreed.contains(n)).count();
            let past = self.past(side, total);
            if count > 0 && (missing.len() == total && total > 1 || unusual(past.1 + open, past.0)) {
                let question = json!({ "side": side_word(side), "removed": count, "total": total, "items": all });
                self.tree.set_note("question", question);
                return Err(Error::ManyRemovals { side, removed: count, total });
            }
        }
        Ok(())
    }

    /// Of how many files how many were removed within a day without a
    /// question.
    fn past(&mut self, side: Side, total: usize) -> (usize, usize) {
        let what = format!("removed_{}", side_word(side));
        let note = self.tree.note(&what).clone();
        let number = |v: &Value| v.as_u64().and_then(|n| usize::try_from(n).ok()).unwrap_or(0);
        let fresh = within(note[0].as_u64().unwrap_or(0), 24 * 60 * 60);
        let (since, of, count) = if fresh { (note[0].clone(), number(&note[1]).max(total), number(&note[2])) } else { (seconds().into(), total, 0) };
        self.tree.set_note(&what, json!([since, of, count]));
        (of, count)
    }

    fn count_removal(&mut self, side: Side, number: u64) {
        if !self.numbers("remove").contains(&number) {
            let what = format!("removed_{}", side_word(side));
            let mut note = self.tree.note(&what).clone();
            note[2] = (note[2].as_u64().unwrap_or(0) + 1).into();
            self.tree.set_note(&what, note);
        }
    }

    /// Files that were read and are as known need not be read again.
    fn adopt_stamps(&mut self, here: &Here) {
        for (path, found) in here {
            let Found::File { hash, stamp: Some(stamp) } = found else { continue };
            let Some(number) = self.number(path) else { continue };
            let Some(node) = self.tree.get(number) else { continue };
            if let What::File { hash: known, stamp: old, etag, seen } = &node.what
                && known == hash
                && *old != Some(*stamp)
            {
                let what = What::File { hash: *hash, stamp: Some(*stamp), etag: etag.clone(), seen: *seen };
                let node = Node { what, ..node.clone() };
                self.tree.set(number, node);
            }
        }
    }

    fn carry_out(&mut self, plan: &Plan) -> Result<()> {
        for step in &plan.steps {
            self.client.options().cancel.check()?;
            match step.act {
                Act::Learn => self.know_folder(step),
                Act::Seen => self.seen(step),
                Act::MakeHere => self.make_here(step)?,
                Act::MakeThere => self.make_there(step)?,
                Act::Get => self.get(step)?,
                Act::Send | Act::SendNew => self.send(step)?,
                Act::MoveAside => self.move_aside(step)?,
                Act::RemoveHere | Act::RemoveThere | Act::Forget => {}
            }
            self.one_done()?;
        }
        self.flush()?;
        for step in &plan.removals {
            self.client.options().cancel.check()?;
            let Some(number) = step.node else { continue };
            // Something in it could not be removed.
            if self.tree.inside(number).next().is_some() {
                self.leave(&step.path);
                continue;
            }
            match step.act {
                Act::RemoveHere => self.remove_here(step, number)?,
                Act::RemoveThere => self.remove_there(step, number)?,
                _ => {
                    self.count_on()?;
                    self.tree.forget(number);
                }
            }
            self.one_done()?;
        }
        Ok(())
    }

    fn one_done(&mut self) -> Result<()> {
        self.unsaved += 1;
        if self.unsaved >= TOGETHER {
            self.save()?;
        }
        Ok(())
    }

    fn save(&mut self) -> Result<()> {
        self.unsaved = 0;
        for room in self.rooms.values() {
            room.place.settle_down()?;
        }
        if self.rooms.len() > ROOMS && self.waiting.is_empty() {
            self.rooms.clear();
        }
        self.tree.save()
    }

    /// Notes in the folder and in the state, once, that this run changes
    /// something: a copy of the folder made earlier then shows. As in
    /// `folder.rs`.
    fn count_on(&mut self) -> Result<()> {
        if self.counted {
            return Ok(());
        }
        self.counted = true;
        let place = Place::of_files(&path_of(&self.top), self.state, "");
        let (id, count) = (self.tree.note("folder")[0].clone(), self.tree.note("folder")[1].as_u64().unwrap_or(0));
        let there = place.mark().map_or(0, |m| m.count).max(count);
        self.tree.set_note("busy", true.into());
        self.tree.set_note("folder", json!([id, there]));
        self.tree.save()?;
        if let (Some(text), Some(mark)) = (id.as_str(), &self.mark) {
            write_mark(&mark.0, &Mark { id: text.to_owned(), collection: collection_id(&self.remote), count: there + 1 })?;
        }
        self.tree.set_note("folder", json!([id, there + 1]));
        self.tree.save()
    }

    /// The number of what is known at a path.
    fn number(&self, path: &str) -> Option<u64> {
        path.split('/').filter(|name| !name.is_empty()).try_fold(ROOT, |at, name| self.tree.find(at, name))
    }

    /// Opens a folder, name by name and never through a link.
    fn room(&mut self, path: &str) -> std::io::Result<&Room> {
        if !self.rooms.contains_key(path) {
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let mut folder = openat(&self.top, ".", flags, Mode::empty())?;
            for name in path.split('/').filter(|name| !name.is_empty()) {
                folder = openat(&folder, name, flags, Mode::empty())?;
            }
            let place = Place::of_files(&path_of(&folder), self.state, path);
            self.rooms.insert(path.to_owned(), Room { folder, place });
        }
        Ok(&self.rooms[path])
    }

    /// Something else than expected is there by now: the next round sees.
    fn race(&mut self, path: &str) {
        self.raced.push(path.to_owned());
        self.leave(path);
    }

    fn raced(&mut self, path: &str) -> Result<()> {
        self.race(path);
        Ok(())
    }

    fn leave(&mut self, path: &str) {
        let mut at = path;
        while !at.is_empty() {
            self.undone.insert(at.to_owned());
            at = split(at).0;
        }
        self.undone.insert(String::new());
    }

    fn fail(&mut self, path: &str, reason: ProblemReason) {
        self.leave(path);
        self.report.problems.push(Problem { file: path.to_owned(), reason });
    }

    /// Trouble with one file does not stop the others; a full or read-only
    /// disk does.
    fn disk(&mut self, path: &str, e: &std::io::Error) -> Result<()> {
        match e.kind() {
            ErrorKind::StorageFull | ErrorKind::QuotaExceeded | ErrorKind::ReadOnlyFilesystem => return Err(Error::Disk(e.kind())),
            ErrorKind::NotFound | ErrorKind::NotADirectory => self.race(path),
            kind => self.fail(path, ProblemReason::Disk(kind)),
        }
        Ok(())
    }

    /// What to do after the server said no.
    fn refused(&mut self, path: &str, e: Error) -> Result<()> {
        match e {
            Error::ChangedOnServer | Error::NotFound => self.race(path),
            Error::ServerFull => {
                self.no_room = true;
                self.fail(path, ProblemReason::Server(Error::ServerFull));
            }
            Error::Disk(kind) => self.disk(path, &kind.into())?,
            e if about_one_item(&e) => self.fail(path, server_problem(&e)),
            e => return Err(e),
        }
        Ok(())
    }

    fn set(&mut self, path: &str, number: Option<u64>, id: Option<String>, what: What) {
        let (folder, name) = split(path);
        let Some(parent) = self.number(folder) else { return self.race(path) };
        let id = id.or_else(|| self.tree.get(number?)?.id.clone());
        let node = Node { parent, name: name.to_owned(), id, what };
        match number {
            Some(number) => self.tree.set(number, node),
            None => drop(self.tree.add(node)),
        }
    }

    fn know_folder(&mut self, step: &Step) {
        self.set(&step.path, step.node, step.entry.as_ref().and_then(|e| e.id.clone()), What::Folder { done: None });
    }

    fn done(&mut self, path: &str, tag: Option<String>) {
        let Some(node) = self.number(path).and_then(|n| self.tree.get(n)).filter(|n| matches!(n.what, What::Folder { .. })) else { return };
        let id = node.id.clone();
        self.set(path, self.number(path), id, What::Folder { done: tag });
    }

    fn seen(&mut self, step: &Step) {
        let Some(node) = step.node.and_then(|n| self.tree.get(n)) else { return };
        if let What::File { hash, stamp, etag, .. } = node.what.clone() {
            self.set(&step.path, step.node, None, What::File { hash, stamp, etag, seen: true });
        }
    }

    fn make_here(&mut self, step: &Step) -> Result<()> {
        self.count_on()?;
        let (folder, name) = split(&step.path);
        let made = self.room(folder).and_then(|room| Ok(mkdirat(&room.folder, name, Mode::from_raw_mode(0o777))?));
        match made {
            Ok(()) => self.know_folder(step),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => self.race(&step.path),
            Err(e) => self.disk(&step.path, &e)?,
        }
        Ok(())
    }

    fn make_there(&mut self, step: &Step) -> Result<()> {
        if self.no_room {
            self.fail(&step.path, ProblemReason::Server(Error::ServerFull));
            return Ok(());
        }
        let (folder, name) = split(&step.path);
        match self.client.make_folder(&self.client.below(&self.remote, folder)?, name) {
            Ok(()) => {
                self.count_on()?;
                self.know_folder(step);
                Ok(())
            }
            Err(e) => self.refused(&step.path, e),
        }
    }

    /// Gets a file and lays it beside its place.
    fn get(&mut self, step: &Step) -> Result<()> {
        self.count_on()?;
        let (folder, name) = split(&step.path);
        let known = step.node.and_then(|n| self.tree.get(n)).map(|n| n.what.clone());
        // Put back as it was: nothing was listed.
        let entry = match (&step.entry, known) {
            (Some(entry), _) => entry.clone(),
            (None, Some(What::File { etag, .. })) => Entry { name: name.to_owned(), entry_type: EntryType::File { size: None }, etag: Some(etag).filter(|e| !e.is_empty()), id: None, modified: None, can_write: true, can_remove: true, can_move: true, encrypted: false },
            _ => return Ok(()),
        };
        let from = self.client.below(&self.remote, folder)?;
        self.parts += 1;
        let part = format!(".hewn-sync.{}.part", self.parts);
        let made = self.room(folder).and_then(|room| {
            let path = room.place.folder.join(&part);
            let _ = fs::remove_file(&path);
            // A file keeps its permissions over versions.
            let mode = room.place.folder.join(name).symlink_metadata().ok().filter(fs::Metadata::is_file).map(|m| m.mode() & 0o777);
            // Never more open than the old one, not even for a moment. The
            // rest is as the disk allows: some have no permissions at all.
            let file = OpenOptions::new().write(true).create_new(true).mode(mode.unwrap_or(0o666)).open(&path)?;
            if let Some(mode) = mode {
                let _ = file.set_permissions(Permissions::from_mode(mode));
            }
            Ok((path, file))
        });
        let (path, file) = match made {
            Ok(made) => made,
            Err(e) => return self.disk(&step.path, &e),
        };
        let mut to = Counted { file: &file, sha: Sha256::new(), size: 0 };
        let got = self.client.get_file(&from, &entry, &mut to);
        let (hash, size) = (Hash::from(to.sha.finalize()), to.size);
        if let Err(e) = got {
            let _ = fs::remove_file(&path);
            return self.refused(&step.path, e);
        }
        if let Some(time) = entry.modified {
            let _ = file.set_modified(time);
        }
        // Starts the writing and does not wait.
        let _ = fadvise(&file, 0, None, rustix::fs::Advice::DontNeed);
        self.waiting.push(Arrival { step: step.clone(), entry, file, ready: Ready { path, hash }, size });
        if self.waiting.len() >= TOGETHER || self.waiting.iter().map(|a| a.size).sum::<u64>() >= TOGETHER_BYTES {
            self.flush()?;
        }
        Ok(())
    }

    /// Puts all files that came into their places.
    fn flush(&mut self) -> Result<()> {
        let waiting = std::mem::take(&mut self.waiting);
        let mut trouble = Ok(());
        for arrival in waiting {
            // After a full disk only what is left is cleared away.
            if trouble.is_ok() {
                trouble = self.put(arrival);
            } else {
                let _ = fs::remove_file(arrival.ready.path);
            }
        }
        trouble
    }

    fn put(&mut self, arrival: Arrival) -> Result<()> {
        let Arrival { step, entry, file, ready, .. } = arrival;
        if let Err(e) = file.sync_all() {
            let _ = fs::remove_file(&ready.path);
            return self.disk(&step.path, &e);
        }
        let (folder, name) = split(&step.path);
        let known: Vec<Hash> = step.node.and_then(|n| self.tree.get(n)).and_then(|n| if let What::File { hash, .. } = n.what { Some(hash) } else { None }).into_iter().collect();
        let (hash, part) = (ready.hash, ready.path.clone());
        let put = match self.room(folder) {
            Ok(room) => room.place.put(name, Fill::Ready(ready), &known, false),
            Err(e) => Err(e),
        };
        match put {
            Ok(Put::Done) => {}
            Ok(Put::Kept(copy)) => self.report.conflicts.push(Conflict { file: step.path.clone(), copy }),
            Ok(Put::NotAFile) => {
                let _ = fs::remove_file(part);
                self.race(&step.path);
                return Ok(());
            }
            Err(e) => {
                let _ = fs::remove_file(part);
                return self.disk(&step.path, &e);
            }
        }
        // It is ours, so its stamp counts at once: an edit from here on
        // gives it another.
        let stamp = file.metadata().ok().map(|m| Stamp::of(&m)).filter(|s| !s.is_coarse());
        self.set(&step.path, step.node, entry.id, What::File { hash, stamp, etag: entry.etag.unwrap_or_default(), seen: true });
        self.report.received.push(step.path);
        Ok(())
    }

    fn send(&mut self, step: &Step) -> Result<()> {
        let (folder, name) = split(&step.path);
        if self.no_room {
            self.fail(&step.path, ProblemReason::Server(Error::ServerFull));
            return Ok(());
        }
        let known = step.node.and_then(|n| self.tree.get(n)).map(|n| n.what.clone());
        let only = match (step.act, &known) {
            (Act::SendNew, _) => Only::New,
            (_, Some(What::File { etag, .. })) if !etag.is_empty() => Only::Version(etag),
            _ => {
                self.fail(&step.path, ProblemReason::NoVersions);
                return Ok(());
            }
        };
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let opened = self.room(folder).and_then(|room| {
            let file = File::from(openat(&room.folder, name, flags, Mode::empty())?);
            let m = file.metadata()?;
            Ok((file, m))
        });
        let (file, before) = match opened {
            Ok((_, m)) if !m.is_file() => return self.raced(&step.path),
            Err(e) if e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) => return self.raced(&step.path),
            Err(e) => return self.disk(&step.path, &e),
            Ok(opened) => opened,
        };
        let to = self.client.below(&self.remote, folder)?;
        let (etag, hash) = match self.client.send_file(&to, name, only, &file, before.len(), before.modified().ok()) {
            Ok(sent) => sent,
            // Made shorter while it was sent.
            Err(Error::Disk(ErrorKind::UnexpectedEof)) => return self.raced(&step.path),
            Err(e) => return self.refused(&step.path, e),
        };
        self.count_on()?;
        // If it was written meanwhile, its hash will differ from this one.
        let stamp = Stamp::if_settled(&before, &file).ok().flatten();
        if etag.is_none() {
            // Its tag comes with the next list.
            self.leave(&step.path);
        }
        self.set(&step.path, step.node, None, What::File { hash, stamp, etag: etag.unwrap_or_default(), seen: false });
        self.report.sent.push(step.path.clone());
        Ok(())
    }

    fn remove_here(&mut self, step: &Step, number: u64) -> Result<()> {
        self.count_on()?;
        let (folder, name) = split(&step.path);
        let What::File { hash, .. } = self.tree.get(number).map_or(What::Folder { done: None }, |n| n.what.clone()) else {
            self.forget_room(&step.path)?;
            let removed = self.room(folder).and_then(|room| Ok(unlinkat(&room.folder, name, AtFlags::REMOVEDIR)?));
            match removed {
                Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty => self.fail(&step.path, ProblemReason::NotEmpty),
                Err(e) if e.kind() != ErrorKind::NotFound => self.disk(&step.path, &e)?,
                _ => self.tree.forget(number),
            }
            return Ok(());
        };
        let taken = match self.room(folder) {
            Ok(room) => room.place.take_away(name, &hash),
            Err(e) => Err(e),
        };
        match taken {
            Ok(Taken::Done) => {
                self.count_removal(Side::ThisComputer, number);
                self.tree.forget(number);
                self.report.removed_here.push(step.path.clone());
            }
            Ok(Taken::Edited | Taken::NotAFile) => self.race(&step.path),
            Err(e) => self.disk(&step.path, &e)?,
        }
        Ok(())
    }

    fn remove_there(&mut self, step: &Step, number: u64) -> Result<()> {
        let (folder, name) = split(&step.path);
        // Many programs save by removing and writing anew. Something of the
        // other type in its place does not bring it back.
        let was_file = matches!(self.tree.get(number), Some(Node { what: What::File { .. }, .. }));
        let back = self.room(folder).is_ok_and(|room| room.place.folder.join(name).symlink_metadata().is_ok_and(|m| if was_file { m.is_file() } else { m.is_dir() }));
        let from = self.client.below(&self.remote, folder)?;
        let removed = match self.tree.get(number).map(|n| n.what.clone()) {
            _ if back => return self.raced(&step.path),
            Some(What::File { etag, .. }) if !etag.is_empty() => {
                let entry = Entry { name: name.to_owned(), entry_type: EntryType::File { size: None }, etag: Some(etag), id: None, modified: None, can_write: true, can_remove: true, can_move: true, encrypted: false };
                self.client.remove_file(&from, &entry)
            }
            Some(What::File { .. }) => {
                self.fail(&step.path, ProblemReason::NoVersions);
                return Ok(());
            }
            _ => self.client.remove_empty_folder(&from, name),
        };
        match removed {
            Ok(()) | Err(Error::NotFound) => {
                self.count_on()?;
                if was_file {
                    self.count_removal(Side::Server, number);
                    self.report.removed_there.push(step.path.clone());
                }
                self.tree.forget(number);
                Ok(())
            }
            Err(e) => self.refused(&step.path, e),
        }
    }

    /// Gives what is here a name that is free, with a number.
    fn move_aside(&mut self, step: &Step) -> Result<()> {
        self.count_on()?;
        self.flush()?;
        self.forget_room(&step.path)?;
        let (folder, name) = split(&step.path);
        let (stem, end) = match name.rsplit_once('.') {
            Some((stem, end)) if !stem.is_empty() => (stem, format!(".{end}")),
            _ => (name, String::new()),
        };
        let moved = self.room(folder).and_then(|room| {
            let base = &room.place.folder;
            for n in 2..10_000 {
                match rename_new(&base.join(name), &base.join(format!("{stem}-{n}{end}"))) {
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                    Ok(()) => return sync_folder_entry(base),
                    Err(e) => return Err(e),
                }
            }
            Err(ErrorKind::AlreadyExists.into())
        });
        // The next round finds it under its new name.
        self.leave(&step.path);
        if let Err(e) = moved { self.disk(&step.path, &e) } else { Ok(()) }
    }

    /// Closes a folder that is moved or removed, and those in it.
    fn forget_room(&mut self, path: &str) -> Result<()> {
        let inner = format!("{path}/");
        let gone: Vec<String> = self.rooms.keys().filter(|p| *p == path || p.starts_with(&inner)).cloned().collect();
        for path in gone {
            if let Some(room) = self.rooms.remove(&path) {
                room.place.settle_down()?;
            }
        }
        Ok(())
    }
}

/// All that would be removed on a side, folders too.
fn going(plan: &Plan, side: Side) -> Vec<u64> {
    let act = if side == Side::ThisComputer { Act::RemoveHere } else { Act::RemoveThere };
    plan.removals.iter().filter(|step| step.act == act).filter_map(|step| step.node).collect()
}

fn side_word(side: Side) -> &'static str {
    match side {
        Side::ThisComputer => "here",
        Side::Server => "there",
    }
}

fn trouble_reason(trouble: Trouble) -> ProblemReason {
    match trouble {
        Trouble::Here(Why::NotAFile) => ProblemReason::NotAFile,
        Trouble::Here(Why::OtherDrive) => ProblemReason::OtherDrive,
        Trouble::Here(Why::Name) | Trouble::Name => ProblemReason::UnusableName,
        Trouble::Here(Why::TooDeep) => ProblemReason::TooDeep,
        Trouble::Here(Why::Changing) => ProblemReason::ChangedMeanwhile,
        Trouble::Here(Why::Disk(kind)) => ProblemReason::Disk(kind),
        Trouble::Encrypted => ProblemReason::Encrypted,
        Trouble::Unlisted => ProblemReason::NotDelivered,
    }
}

/// Adds up what is written.
struct Counted<'a> {
    file: &'a File,
    sha: Sha256,
    size: u64,
}

impl Write for Counted<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let n = self.file.write(bytes)?;
        self.sha.update(&bytes[..n]);
        self.size += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// What a program can show about a synced folder without asking the server;
/// as [`status`](crate::status), for [`sync_files`].
pub fn files_status(remote: &str, state: &Path) -> Result<crate::Status> {
    let tree = Tree::load(state, remote)?;
    let time = |v: &Value| v.as_u64().and_then(|s| UNIX_EPOCH.checked_add(Duration::from_secs(s)));
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let number = |v: &Value| v.as_u64().and_then(|n| usize::try_from(n).ok()).unwrap_or(0);
    let error = tree.note("last_error");
    let asked = tree.note("question");
    Ok(crate::Status {
        items: tree.iter().filter(|(_, node)| matches!(node.what, What::File { .. })).count(),
        last_success: time(tree.note("last_success")),
        last_error: time(&error[1]).map(|at: SystemTime| crate::LastError { code: text(&error[0]), at }),
        question: asked.is_object().then(|| crate::Question { side: if asked["side"] == "there" { Side::Server } else { Side::ThisComputer }, removed: number(&asked["removed"]), total: number(&asked["total"]) }),
        problems: tree.note("problems").as_array().into_iter().flatten().map(|p| crate::StoredProblem { file: text(&p[0]), code: text(&p[1]) }).collect(),
        copies_dropped: time(tree.note("copies_dropped")),
    })
}
