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
use std::io::{ErrorKind, Read, Seek, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use rustix::fs::{AtFlags, Mode, OFlags, fadvise, mkdirat, openat, unlinkat};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::dav::Client;
use crate::error::{Error, Result, Side};
use crate::files::{Fill, Hash, Held, Mark, Place, Put, Ready, Taken, beside, hex, is_failing, parent, seconds, sync_folder_entry, write_mark};
use crate::folder::{Answer, Conflict, KEEP_REMOVED, LastError, Problem, ProblemReason, Question, Report, Status, StoredProblem, about_one_item, clock_after, collection_id, lock, new_id, remove_own, server_problem, unusual, within};
use crate::http::Cancel;
use crate::moves::{Move, moves};
use crate::names::{Respell, Rules, on_disk, straighten};
use crate::plan::{Act, Plan, Step, There, Trouble, Wanted, plan};
use crate::room::{Disk, make_room, same_disk};
use crate::storage::{Entry, EntryType, Large, Only};
use crate::tree::{Found, Here, MAX_DEPTH, Node, ROOT, Stamp, Tree, What, Why, below, look_around, number_on_disk, passing, path_of, read_through, usable_here};

/// How often a run starts over by itself.
const ROUNDS: usize = 5;
/// Rounds in which things are only moved do not count, up to so many.
const MOVE_ROUNDS: usize = 20;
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
    #[cfg(feature = "pretend-new-numbers")]
    crate::tree::new_numbers();
    let _lock = lock(state)?;
    let remote = client.below(remote, "")?;
    // Left from a `stop_syncing` cut short: this is a new start.
    remove_own(&beside(state, "stopping"))?;
    let mut tree = Tree::load(state, Some(&remote))?;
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
    let mut run = Run { client, remote, state, tree, top, mark: None, counted: false, rooms: HashMap::new(), waiting: Vec::new(), run: new_id()?[..12].to_owned(), parts: 0, rules: Rules::default(), looked: Here::new(), unsent: HashMap::new(), held: Vec::new(), unlisted: HashSet::new(), strays: None, forbidden: HashSet::new(), unsaved: 0, report: Report::default(), tags: HashMap::new(), undone: HashSet::new(), trouble: false, raced: Vec::new(), too_large_there: None, full_here: false, immovable: HashSet::new(), not_right: Vec::new() };
    let result = run.go(answer);
    let now = seconds();
    // What was done so far is kept, whatever stopped the rest.
    let finished = run.flush();
    let result = result.and(finished);
    // Only a run that changed something can have left too much.
    let result = if run.counted { result.and(run.trim(0)) } else { result };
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
    // After any trouble, also in an earlier round, the next run looks for
    // files between two places.
    if result.is_ok() && !run.trouble {
        run.tree.set_note(BUSY, Value::Null);
    }
    let saved = run.save();
    // What the disk refused is not in the state, but that it did is said
    // there: `status` is all a program shows.
    if let Err(e) = &saved
        && let Ok(mut last) = Tree::load(state, Some(&run.remote))
    {
        last.set_note("last_error", json!([e.code(), now]));
        let _ = last.save();
    }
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

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn join(folder: &str, name: &str) -> String {
    if folder.is_empty() { name.to_owned() } else { format!("{folder}/{name}") }
}

/// Files here that the state does not know and that do not get to the server.
#[derive(Default)]
struct Strays {
    by_number: HashMap<u64, String>,
    /// Those that nobody else reads: where, what they are called in a report,
    /// how large, and what is in them once they were read.
    unread: Vec<(PathBuf, String, u64, Option<Hash>)>,
    /// A folder that is left alone and could not be looked through. What is
    /// missing may be in it.
    hidden: Option<String>,
}

impl Strays {
    fn add(&mut self, m: &fs::Metadata, path: String, unread: Option<PathBuf>) {
        if let Some(at) = unread {
            self.unread.push((at, path.clone(), m.len(), None));
        }
        self.by_number.insert(number_on_disk(m.ino()), path);
    }
}

/// An open folder in the synced one.
struct Room {
    folder: OwnedFd,
    place: Place,
}

/// Opens a folder, name by name and never through a link.
fn open_room(top: &OwnedFd, state: &Path, path: &str) -> std::io::Result<Room> {
    let folder = below(top, path)?;
    let place = Place::of_files(&path_of(&folder), state, path);
    Ok(Room { folder, place })
}

/// Whether this is the mark of the folder of the last time, as it was then.
/// It is written before the state, so it may be one ahead.
fn is_the_one(tree: &Tree, mark: Option<&Mark>) -> bool {
    let known = tree.note("folder");
    mark.is_some_and(|m| known[0] == m.id.as_str() && known[1].as_u64().is_some_and(|c| m.count == c || m.count == c + 1))
}

/// After a run that was cut off: puts files that lie between two places
/// where they belong, in every folder. Not on other drives, and not in a
/// folder that is synced by itself: what lies there is not ours. Whether all
/// others could be looked through; those with a name that is no text, and
/// those deeper than any that is synced, do not count.
fn recover(top: &OwnedFd, state: &Path, tree: &Tree, path: &str, cancel: &Cancel, trouble: &mut Vec<(String, ErrorKind)>) -> Result<bool> {
    cancel.check()?;
    let number = path.split('/').filter(|name| !name.is_empty()).try_fold(ROOT, |at, name| tree.find(at, name));
    let room = match open_room(top, state, path) {
        Ok(room) => room,
        Err(e) => return Ok(e.kind() == ErrorKind::NotFound),
    };
    let drive = |folder: &OwnedFd| fs::metadata(path_of(folder)).map(|m| m.dev());
    let (Ok(its), Ok(ours)) = (drive(&room.folder), drive(top)) else { return Ok(false) };
    if !path.is_empty() && (its != ours || room.place.mark().is_some()) {
        return Ok(true);
    }
    let Ok(entries) = fs::read_dir(&room.place.folder) else { return Ok(false) };
    let mut folders = Vec::new();
    let (mut any, mut moving) = (false, false);
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else { continue };
        any |= name.starts_with(".hewn-sync") && name != ".hewn-sync";
        moving |= name.starts_with(".hewn-sync-");
        // Also in one whose name cannot be on the server.
        if !passing(&name) && entry.file_type().is_ok_and(|t| t.is_dir()) {
            folders.push(name);
        }
    }
    if moving && number.is_none() {
        // A folder with another name since: when that is known, its files are.
        trouble.push((path.to_owned(), ErrorKind::ResourceBusy));
    } else if any {
        let known: Vec<(&str, Hash, bool)> = number.into_iter().flat_map(|n| tree.inside(n)).filter_map(|(name, n)| if let What::File { hash, seen, .. } = tree.get(n)?.what { Some((name, hash, seen)) } else { None }).collect();
        let partial: Vec<String> = tree.note("partial").as_array().into_iter().flatten().filter_map(|p| p["part"].as_str().map(str::to_owned)).collect();
        // One that cannot be put right does not stop the sync, now and each
        // time after.
        if let Err(e) = room.place.recover(&known, &partial).and_then(|()| room.place.settle_down()) {
            if is_failing(&e) || matches!(e.kind(), ErrorKind::StorageFull | ErrorKind::QuotaExceeded | ErrorKind::ReadOnlyFilesystem) {
                return Err(e.into());
            }
            trouble.push((path.to_owned(), e.kind()));
        }
    }
    drop(room);
    let mut all = true;
    if path.split('/').count() < MAX_DEPTH {
        for name in folders {
            all &= recover(top, state, tree, &join(path, &name), cancel, trouble)?;
        }
    }
    Ok(all)
}

/// The note that a run was at work. If it is still there, one was cut off.
const BUSY: &str = "busy";
/// The note that a hidden file is somewhere, nobody knows where. It stays
/// until all folders could be looked through; while one can never be opened,
/// each start looks through all.
const ASTRAY: &str = "astray";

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
    /// For the names of half files, which nobody may ever use twice: this
    /// run, and a number.
    run: String,
    parts: usize,
    /// What the disk does with names.
    rules: Rules,
    /// The folder as this round found it.
    looked: Here,
    /// Contents of new files that did not get to the server in this round.
    unsent: HashMap<Hash, Vec<String>>,
    /// Contents here under names that are left alone.
    held: Vec<(Hash, String)>,
    /// Folders the server did not list in this round.
    unlisted: HashSet<String>,
    /// The disk's numbers of files here that are not synced in this round,
    /// with their paths; looked up when first needed.
    strays: Option<Strays>,
    /// Contents at paths where the server allows nothing to be done.
    forbidden: HashSet<Hash>,
    unsaved: usize,
    report: Report,
    /// The tags of the folders listed in this round.
    tags: HashMap<String, Option<String>>,
    /// Folders in which something is left to do, with all around them.
    undone: HashSet<String>,
    /// Something went wrong in one of the rounds.
    trouble: bool,
    /// What changed while the run was at work.
    raced: Vec<String>,
    /// The server is full for files of this size and larger. Smaller ones
    /// and all else go on.
    too_large_there: Option<u64>,
    /// Something did not fit on this disk. All else goes on.
    full_here: bool,
    /// What could not be moved in this run. It is removed and sent.
    immovable: HashSet<u64>,
    /// Folders with a file that an earlier run left between two places and
    /// that could not be put right.
    not_right: Vec<(String, ErrorKind)>,
}

impl Run<'_> {
    fn go(&mut self, answer: Answer) -> Result<()> {
        self.attach(answer)?;
        self.note(answer);
        let mut whole = !within(self.tree.note("whole_list").as_u64().unwrap_or(0), WHOLE_LIST);
        let (mut rounds, mut move_rounds) = (0, 0);
        while rounds < ROUNDS {
            self.report.problems.clear();
            self.undone.clear();
            self.raced.clear();
            let mut here = look_around(&path_of(&self.top), &self.tree, self.client.options().max_items, &self.client.options().cancel)?;
            self.still_on_their_way(&mut here)?;
            // Something known is not here: only if the disk is.
            if here.keys().filter(|path| self.number(path).is_some()).count() < self.tree.len() {
                self.prove()?;
            }
            let mut there = self.list(whole)?;
            self.unlisted.clone_from(&there.failed);
            let (respell, held) = straighten(self.rules, &self.tree, &mut here, &mut there);
            self.held = held;
            self.adopt(&here, &there);
            if move_rounds < MOVE_ROUNDS {
                move_rounds += 1;
                if self.respell(&respell)? || self.make_moves(&here, &there)? {
                    self.tags.clear();
                    self.save()?;
                    continue;
                }
            }
            rounds += 1;
            let mut plan = plan(&self.tree, &here, &there, &self.wanted());
            // "Put them back" is for all that are missing by now.
            if let Answer::Restore { side } = answer {
                let more = going(&plan, side);
                if !more.is_empty() {
                    self.add_numbers("restore", &more);
                    plan = crate::plan::plan(&self.tree, &here, &there, &self.wanted());
                }
            }
            self.question(&plan)?;
            for (path, trouble) in &plan.troubles {
                self.fail(path, trouble_reason(*trouble));
            }
            self.looked = here;
            self.strays = None;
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
        match (self.full_here, self.too_large_there) {
            (true, _) => Err(Error::Disk(ErrorKind::StorageFull)),
            (_, Some(_)) => Err(Error::ServerFull),
            _ => Ok(()),
        }
    }

    /// Makes sure that this is the folder of the last time, or makes it the
    /// folder from now on.
    fn attach(&mut self, answer: Answer) -> Result<()> {
        let place = Place::of_files(&path_of(&self.top), self.state, "");
        let mark = place.mark();
        let ours = collection_id(&self.remote);
        let held = if is_the_one(&self.tree, mark.as_ref()) {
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
            self.tree.set_note(BUSY, true.into());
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
        self.rules = Rules::of(&path_of(&self.top));
        if [BUSY, ASTRAY].iter().any(|note| self.tree.note(note) == &Value::Bool(true)) {
            let all = recover(&self.top, self.state, &self.tree, "", &self.client.options().cancel, &mut self.not_right)?;
            if !self.not_right.is_empty() {
                self.tree.set_note(ASTRAY, true.into());
            } else if all {
                self.tree.set_note(ASTRAY, Value::Null);
            }
        }
        Ok(())
    }

    /// Files that lie under a hidden name since an earlier run and could not be
    /// put back: they are not in their place, and nobody removed them.
    fn still_on_their_way(&mut self, here: &mut Here) -> Result<()> {
        for (folder, kind) in std::mem::take(&mut self.not_right) {
            let known: Vec<String> = self.number(&folder).into_iter().flat_map(|n| self.tree.inside(n)).map(|(name, _)| name.to_owned()).filter(|name| !here.contains_key(&join(&folder, name))).collect();
            let (found, others): (Vec<String>, bool) = match self.room(&folder) {
                Ok(room) => {
                    let (found, others) = room.place.on_their_way(known.iter().map(String::as_str))?;
                    (found.into_iter().map(str::to_owned).collect(), others)
                }
                // The folder went, too: then nobody knows.
                Err(e) if e.kind() == ErrorKind::NotFound => (Vec::new(), false),
                Err(_) => (known, false),
            };
            if others || found.is_empty() {
                self.report.problems.push(Problem { file: folder.clone(), reason: ProblemReason::Disk(kind) });
            }
            here.extend(found.into_iter().map(|name| (join(&folder, &name), Found::Blocked(Why::Disk(kind)))));
            self.not_right.push((folder, kind));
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

    /// The server's folders, as far as their tags are new.
    fn list(&mut self, whole: bool) -> Result<There> {
        let mut there = There::default();
        let mut count = 0;
        let mut open = vec![String::new()];
        let mut busy = 0;
        // Folders with a file the server was not seen to have.
        let mut doubtful = HashSet::new();
        for (_, node) in self.tree.iter().filter(|(_, node)| matches!(node.what, What::File { seen: false, .. })) {
            let mut at = node.parent;
            while at != ROOT && doubtful.insert(at) {
                at = self.tree.get(at).map_or(ROOT, |n| n.parent);
            }
        }
        while let Some(path) = open.pop() {
            let list = match self.client.folder(&self.client.below(&self.remote, &path)?) {
                Ok(list) => list,
                // Nextcloud says "busy" for a drive that is away. If all
                // else says so too, the server itself is.
                Err(e) if !path.is_empty() && (about_one_item(&e) || matches!(e, Error::Busy { .. }) && busy < 10) => {
                    busy += usize::from(matches!(e, Error::Busy { .. }));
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
                // The folder is not done with, so it is said each time.
                self.fail(&path, ProblemReason::UnusableName);
            }
            if !list.unreadable.is_empty() {
                there.stuck.insert(path.clone(), list.unreadable.into_iter().map(|name| (name, Trouble::Unlisted)).collect());
            }
            let mut inside = BTreeMap::new();
            for entry in list.entries {
                if entry.entry_type == EntryType::Folder && usable_here(&entry.name) && !entry.encrypted && !passing(&entry.name) {
                    let inner = join(&path, &entry.name);
                    let node = self.number(&inner).and_then(|n| self.tree.get(n));
                    // Only Nextcloud and its like, which number their files,
                    // give a folder a new tag for a change deep inside it.
                    let same = !whole && !self.number(&inner).is_some_and(|n| doubtful.contains(&n)) && entry.id.is_some() && matches!(node, Some(Node { what: What::Folder { done: Some(done), .. }, .. }) if entry.etag.as_ref() == Some(done));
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

    /// Writes names here as the server does. Whether anything was done.
    fn respell(&mut self, all: &[Respell]) -> Result<bool> {
        let mut any = false;
        for Respell { from, to } in all {
            // What is around it may have got another name just before.
            let ((folder, old), (_, new)) = (split(from), split(to));
            self.count_on()?;
            self.forget_room(from)?;
            if self.room(folder).is_err() || self.rooms[folder].place.rename(old, &self.rooms[folder].place, new).is_err() {
                self.leave(from);
                continue;
            }
            if let Some((number, node)) = self.number(from).and_then(|n| Some((n, self.tree.get(n)?.clone()))) {
                self.tree.set(number, Node { name: new.to_owned(), ..node });
            }
            self.report.moved.push((from.clone(), to.clone()));
            any = true;
            self.halves_moved(from, to);
            self.one_done()?;
        }
        Ok(any)
    }

    fn wanted(&self) -> Wanted {
        Wanted { restore: self.numbers("restore"), mine: self.versions("mine") }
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
            // Only about the versions of the question, not about later ones.
            if question["replaced"].as_array().is_some_and(|all| !all.is_empty()) {
                let (these, others) = if what == "restore" { ("mine", "theirs") } else { ("theirs", "mine") };
                self.tree.set_note(these, question["replaced"].clone());
                self.tree.set_note(others, Value::Null);
            }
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

    /// Files with the tags of the server's versions that an answer is about.
    fn versions(&self, what: &str) -> HashMap<u64, String> {
        self.tree.note(what).as_array().into_iter().flatten().filter_map(|v| Some((v[0].as_u64()?, v[1].as_str()?.to_owned()))).collect()
    }

    fn keep_versions(&mut self, what: &str, keep: impl Fn(u64, &str) -> bool) {
        let left: Vec<Value> = self.tree.note(what).as_array().into_iter().flatten().filter(|v| v[0].as_u64().zip(v[1].as_str()).is_some_and(|(n, etag)| keep(n, etag))).cloned().collect();
        self.tree.set_note(what, if left.is_empty() { Value::Null } else { left.into() });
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
        // These wait only while the server still has the same version.
        let waiting: HashSet<&(u64, String)> = if self.undone.is_empty() { HashSet::new() } else { plan.replaced.iter().collect() };
        for what in ["mine", "theirs"] {
            self.keep_versions(what, |n, etag| waiting.contains(&(n, etag.to_owned())));
        }
    }

    /// Stops before an unusual share of the files on one side would go.
    fn question(&mut self, plan: &Plan) -> Result<()> {
        let total = self.tree.iter().filter(|(_, node)| matches!(node.what, What::File { .. })).count();
        let agreed: HashSet<u64> = &self.numbers("remove") | &self.numbers("restore");
        let answered: HashSet<(u64, String)> = self.versions("mine").into_iter().chain(self.versions("theirs")).collect();
        self.tree.set_note("question", Value::Null);
        for (side, missing) in [(Side::ThisComputer, &plan.missing_there), (Side::Server, &plan.missing_here)] {
            let all = going(plan, side);
            let is_file = |n: &u64| matches!(self.tree.get(*n), Some(Node { what: What::File { .. }, .. }));
            let count = all.iter().filter(|n| is_file(n) && !agreed.contains(n)).count();
            let open = missing.iter().filter(|n| !agreed.contains(n)).count();
            let past = self.past(side, total);
            // Another account behind the same address, a backup put back, or
            // everything made unreadable by a bad program: then nearly all
            // files have other contents there.
            let replaced: Vec<&(u64, String)> = if side == Side::ThisComputer { plan.replaced.iter().filter(|version| !answered.contains(version)).collect() } else { Vec::new() };
            let other = replaced.len() >= 5 && replaced.len() == total || replaced.len() >= 20 && replaced.len() * 2 > total;
            if other || count > 0 && (missing.len() == total && total > 1 || unusual(past.1 + open, past.0)) {
                let replaced = if other { replaced } else { Vec::new() };
                let removed = count + replaced.len();
                let question = json!({ "side": side_word(side), "removed": removed, "total": total, "items": all, "replaced": replaced });
                self.tree.set_note("question", question);
                return Err(Error::ManyRemovals { side, removed, total });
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

    fn count_removal(&mut self, side: Side, number: u64, agreed: &HashSet<u64>) {
        if !agreed.contains(&number) {
            let what = format!("removed_{}", side_word(side));
            let mut note = self.tree.note(&what).clone();
            note[2] = (note[2].as_u64().unwrap_or(0) + 1).into();
            self.tree.set_note(&what, note);
        }
    }

    /// Learns what a look at both sides shows by the way: files that were
    /// read and are as known need not be read again, and numbers show later
    /// what was moved.
    fn adopt(&mut self, here: &Here, there: &There) {
        for (path, found) in here {
            let Some((number, node)) = self.number(path).and_then(|n| Some((n, self.tree.get(n)?.clone()))) else { continue };
            let what = match (node.what, found) {
                (What::File { hash, etag, seen, stamp }, Found::File { hash: now, stamp: new }) if hash == *now => What::File { hash, etag, seen, stamp: new.or(stamp) },
                (What::Folder { done, .. }, Found::Folder { inode }) => What::Folder { done, inode: Some(*inode) },
                _ => continue,
            };
            self.tree.set(number, Node { what, ..node });
        }
        for (folder, entries) in &there.listed {
            let Some(folder) = self.number(folder) else { continue };
            for (name, entry) in entries.iter().filter(|(_, entry)| entry.id.is_some()) {
                let Some((number, node)) = self.tree.find(folder, name).and_then(|n| Some((n, self.tree.get(n)?.clone()))) else { continue };
                let same_type = (entry.entry_type == EntryType::Folder) == matches!(node.what, What::Folder { .. });
                if node.id.is_none() && same_type {
                    self.tree.set(number, Node { id: entry.id.clone(), ..node });
                }
            }
        }
    }

    /// Moves here what was moved there, and the other way round. Whether
    /// anything was done.
    fn make_moves(&mut self, here: &Here, there: &There) -> Result<bool> {
        let mut any = false;
        // Folders made on the way, which neither look showed.
        let mut made = HashSet::new();
        let mut all = moves(&self.tree, here, there, &self.immovable);
        // Moved and with other contents, nearly all of them: more likely
        // another server that counts from one again. That is a question.
        let odd = |m: &Move| {
            let (folder, name) = split(&m.to);
            m.side == Some(Side::ThisComputer) && matches!((self.tree.get(m.number).map(|n| &n.what), there.listed.get(folder).and_then(|e| e.get(name))), (Some(What::File { etag, .. }), Some(entry)) if !etag.is_empty() && entry.etag.as_ref() != Some(etag))
        };
        let total = self.tree.iter().filter(|(_, node)| matches!(node.what, What::File { .. })).count();
        let count = all.iter().filter(|m| odd(m)).count();
        if count >= 5 && count * 2 > total {
            all.retain(|m| !odd(m));
        }
        for step in all {
            self.client.options().cancel.check()?;
            // Deeper than the state can be. Then it is as if it was removed
            // in one place and made in the other.
            if step.to.split('/').count() + self.tree.height(step.number) > MAX_DEPTH {
                self.immovable.insert(step.number);
                continue;
            }
            let (folder, _) = split(&step.to);
            let around = match step.side {
                Some(Side::ThisComputer) => self.folders_here(folder, here, there, &mut made)?,
                Some(Side::Server) => self.folders_there(folder, here, there, &mut made)?,
                None => self.number(folder).is_some(),
            };
            let done = around
                && match step.side {
                    Some(Side::ThisComputer) => self.move_here(&step)?,
                    Some(Side::Server) => self.move_there(&step)?,
                    None => true,
                };
            let parent = self.number(folder);
            let (Some(parent), Some(node), true) = (parent, self.tree.get(step.number).cloned(), done) else {
                self.immovable.insert(step.number);
                continue;
            };
            self.count_on()?;
            if let Some(before) = self.tree.names(step.number).map(|names| names.join("/")) {
                self.halves_moved(&before, &step.to);
            }
            self.tree.set(step.number, Node { parent, name: split(&step.to).1.to_owned(), ..node });
            // Whoever renamed it here did not wait for the disk. The new name
            // must last before the state knows it.
            if step.side != Some(Side::ThisComputer) {
                for folder in [folder, split(&step.from).0] {
                    if let Ok(room) = self.room(folder) {
                        room.place.has_changed();
                    }
                }
            }
            if step.side.is_some() {
                self.report.moved.push((step.from, step.to));
            }
            any = true;
            self.one_done()?;
        }
        Ok(any)
    }

    /// Makes the folders something is to be moved into, if the other side
    /// has them.
    fn folders_here(&mut self, path: &str, here: &Here, there: &There, made: &mut HashSet<String>) -> Result<bool> {
        let mut at = String::new();
        for name in path.split('/').filter(|name| !name.is_empty()) {
            let entry = there.listed.get(&at).and_then(|entries| entries.get(name)).filter(|e| e.entry_type == EntryType::Folder && !e.encrypted);
            at = join(&at, name);
            if made.contains(&at) {
                continue;
            }
            let is_known = self.number(&at).is_some();
            match here.get(&at) {
                Some(Found::Folder { .. }) if is_known => continue,
                Some(Found::Folder { .. }) if entry.is_some() => self.learn_folder(&step(Act::Learn, &at, entry))?,
                None if entry.is_some() && !is_known => self.make_here(&step(Act::MakeHere, &at, entry))?,
                _ => {}
            }
            if self.number(&at).is_none() || is_known && !here.contains_key(&at) {
                return Ok(false);
            }
            made.insert(at.clone());
        }
        Ok(true)
    }

    fn folders_there(&mut self, path: &str, here: &Here, there: &There, made: &mut HashSet<String>) -> Result<bool> {
        let mut at = String::new();
        for name in path.split('/').filter(|name| !name.is_empty()) {
            let entries = there.listed.get(&at);
            let entry = entries.and_then(|entries| entries.get(name));
            at = join(&at, name);
            if made.contains(&at) {
                continue;
            }
            let is_known = self.number(&at).is_some();
            // Known, and there as far as the server was asked.
            if is_known && (entries.is_none() || entry.is_some_and(|e| e.entry_type == EntryType::Folder)) {
                continue;
            }
            match (here.get(&at), entry) {
                (Some(Found::Folder { .. }), Some(e)) if !is_known && e.entry_type == EntryType::Folder => self.learn_folder(&step(Act::Learn, &at, entry))?,
                (Some(Found::Folder { .. }), None) if !is_known => self.make_there(&step(Act::MakeThere, &at, None))?,
                _ => return Ok(false),
            }
            if self.number(&at).is_none() {
                return Ok(false);
            }
            made.insert(at.clone());
        }
        Ok(true)
    }

    fn move_here(&mut self, step: &Move) -> Result<bool> {
        self.count_on()?;
        // Open folders would go on under their old names.
        self.forget_room(&step.from)?;
        let ((from, old), (to, new)) = (split(&step.from), split(&step.to));
        if self.room(from).is_err() || self.room(to).is_err() {
            return Ok(false);
        }
        let moved = self.rooms[from].place.rename(old, &self.rooms[to].place, new).is_ok();
        self.trouble |= !moved;
        Ok(moved)
    }

    fn move_there(&mut self, step: &Move) -> Result<bool> {
        let ((from, old), (to, new)) = (split(&step.from), split(&step.to));
        let Some(node) = self.tree.get(step.number) else { return Ok(false) };
        let (entry_type, etag) = match &node.what {
            What::Folder { .. } => (EntryType::Folder, None),
            What::File { etag, .. } if etag.is_empty() => return Ok(false),
            What::File { etag, .. } => (EntryType::File { size: None }, Some(etag.clone())),
        };
        let entry = Entry { name: old.to_owned(), entry_type, etag, id: None, modified: None, can_write: true, can_remove: true, can_move: true, encrypted: false };
        match self.client.move_entry(&self.client.below(&self.remote, from)?, &entry, &self.client.below(&self.remote, to)?, new) {
            Ok(()) => Ok(true),
            Err(e) if e == Error::ChangedOnServer || e == Error::ServerFull || about_one_item(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn carry_out(&mut self, plan: &Plan) -> Result<()> {
        self.unsent.clear();
        self.forbidden.clear();
        for step in plan.steps.iter().filter(|step| step.act == Act::SendNew) {
            if let Some(Found::File { hash, .. }) = self.looked.get(&step.path) {
                self.unsent.entry(*hash).or_default().push(step.path.clone());
            }
        }
        let held = plan.troubles.iter().filter_map(|(path, _)| if let Some(Found::File { hash, .. }) = self.looked.get(path) { Some((*hash, path.clone())) } else { None });
        for (hash, path) in held.chain(std::mem::take(&mut self.held)).collect::<Vec<_>>() {
            self.unsent.entry(hash).or_default().push(path);
        }
        for step in &plan.steps {
            self.client.options().cancel.check()?;
            // The folder around it could not be made there, which was said.
            if matches!(step.act, Act::SendNew | Act::MakeThere) && self.number(split(&step.path).0).is_none() {
                self.leave(&step.path);
                continue;
            }
            match step.act {
                Act::Learn => self.learn_folder(step)?,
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
        // Every file that is wanted had its turn: halves of others go, or
        // their folders could not be removed.
        self.drop_partial();
        let agreed = self.numbers("remove");
        for step in &plan.removals {
            self.client.options().cancel.check()?;
            let Some(number) = step.node else { continue };
            // Something in it could not be removed.
            if self.tree.inside(number).next().is_some() {
                self.leave(&step.path);
                continue;
            }
            match step.act {
                Act::RemoveHere => self.remove_here(step, number, &agreed)?,
                Act::RemoveThere => self.remove_there(step, number, &agreed)?,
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
        if self.rooms.len() > ROOMS {
            // Files that wait hold their folders open.
            self.flush()?;
            self.save()?;
        } else if self.unsaved >= TOGETHER {
            self.save()?;
        }
        Ok(())
    }

    /// Without a proof that the disk is there nothing is noted: a state that
    /// knows files the disk lost would read as "removed here".
    fn prove(&self) -> Result<()> {
        Ok(self.mark.as_ref().map_or(Ok(()), Held::prove)?)
    }

    fn settled<T>(&self, result: std::io::Result<T>) -> Result<T> {
        Ok(if let Some(mark) = &self.mark { mark.trust(result)? } else { result? })
    }

    fn save(&mut self) -> Result<()> {
        self.unsaved = 0;
        let settled = self.rooms.values().try_for_each(|room| room.place.settle_down());
        self.settled(settled)?;
        if self.counted {
            self.prove()?;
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
        self.tree.set_note(BUSY, true.into());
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

    fn room(&mut self, path: &str) -> std::io::Result<&Room> {
        if !self.rooms.contains_key(path) {
            let room = open_room(&self.top, self.state, path)?;
            self.rooms.insert(path.to_owned(), room);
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
        self.trouble = true;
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
            kind if is_failing(e) => return self.settled(Err(kind.into())),
            kind => self.fail(path, ProblemReason::Disk(kind)),
        }
        Ok(())
    }

    /// The server has something else than its tags told of.
    fn look_again(&mut self, path: &str) {
        let mut at = split(path).0;
        while !at.is_empty() {
            if let Some((number, node)) = self.number(at).and_then(|n| Some((n, self.tree.get(n)?.clone())))
                && let What::Folder { inode, .. } = node.what
            {
                self.tree.set(number, Node { what: What::Folder { done: None, inode }, ..node });
            }
            at = split(at).0;
        }
    }

    /// What to do after the server said no.
    fn refused(&mut self, path: &str, e: Error) -> Result<()> {
        if e == Error::Forbidden {
            let inner = format!("{path}/");
            let below = self.looked.range(inner.clone()..).take_while(|(p, _)| p.starts_with(&inner)).map(|(_, found)| found);
            let hashes = self.looked.get(path).into_iter().chain(below).filter_map(|found| if let Found::File { hash, .. } = found { Some(*hash) } else { None });
            self.forbidden.extend(hashes);
        }
        match e {
            Error::ChangedOnServer | Error::NotFound => {
                self.look_again(path);
                self.race(path);
            }
            Error::ServerFull => {
                self.too_large_there = Some(0);
                self.fail(path, ProblemReason::Server(Error::ServerFull));
            }
            Error::Disk(kind) => {
                // It could not be read. One bad spot does not stop the others,
                // but the disk may be gone.
                self.prove()?;
                self.disk(path, &kind.into())?;
            }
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

    /// One that is on both sides already. Whoever made it here did not wait
    /// for the disk.
    fn learn_folder(&mut self, step: &Step) -> Result<()> {
        self.count_on()?;
        if let Ok(room) = self.room(split(&step.path).0) {
            room.place.has_changed();
        }
        self.know_folder(step);
        Ok(())
    }

    fn know_folder(&mut self, step: &Step) {
        self.set(&step.path, step.node, step.entry.as_ref().and_then(|e| e.id.clone()), What::Folder { done: None, inode: None });
    }

    fn done(&mut self, path: &str, tag: Option<String>) {
        let Some(node) = self.number(path).and_then(|n| self.tree.get(n)).filter(|n| matches!(n.what, What::Folder { .. })) else { return };
        let What::Folder { inode, .. } = node.what else { return };
        let id = node.id.clone();
        self.set(path, self.number(path), id, What::Folder { done: tag, inode });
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
        let made = self.room(folder).and_then(|room| {
            mkdirat(&room.folder, &*on_disk(&room.place.folder, name), Mode::from_raw_mode(0o777))?;
            // The state may not know it before the disk does.
            room.place.has_changed();
            Ok(())
        });
        match made {
            Ok(()) => self.know_folder(step),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => self.race(&step.path),
            Err(e) => self.disk(&step.path, &e)?,
        }
        Ok(())
    }

    fn make_there(&mut self, step: &Step) -> Result<()> {
        if self.too_large_there == Some(0) {
            self.fail(&step.path, ProblemReason::Server(Error::ServerFull));
            return Ok(());
        }
        let (folder, name) = split(&step.path);
        match self.client.make_folder(&self.client.below(&self.remote, folder)?, name) {
            Ok(()) => {
                self.count_on()?;
                self.know_folder(step);
                if let Ok(room) = self.room(folder) {
                    room.place.has_changed();
                }
                Ok(())
            }
            Err(e) => self.refused(&step.path, e),
        }
    }

    /// Whether a file of this size fits, if need be after old versions made
    /// way for it.
    fn fits(&mut self, size: u64) -> Result<bool> {
        let top = path_of(&self.top);
        let enough = |disk: Disk| disk.free >= size.saturating_add(disk.spare());
        if enough(Disk::of(&top)?) {
            return Ok(true);
        }
        if !same_disk(&top, parent(self.state)) {
            return Ok(false);
        }
        // Not in vain: only if it fits then.
        let disk = Disk::of(&top)?;
        if size.saturating_add(disk.spare()) > disk.total {
            return Ok(false);
        }
        self.trim(size)?;
        Ok(enough(Disk::of(&top)?))
    }

    fn trim(&mut self, want: u64) -> Result<()> {
        if make_room(self.state, want)? {
            self.tree.set_note("copies_dropped", seconds().into());
        }
        Ok(())
    }

    fn no_room_here(&mut self, path: &str) {
        self.full_here = true;
        self.fail(path, ProblemReason::Disk(ErrorKind::StorageFull));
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
        let size = if let EntryType::File { size } = entry.entry_type { size.unwrap_or(0) } else { 0 };
        if !self.fits(size)? {
            self.no_room_here(&step.path);
            return Ok(());
        }
        let from = self.client.below(&self.remote, folder)?;
        // One that a broken connection cut off goes on from there.
        let begun = self.take_partial(&step.path, &entry);
        let part = begun.as_ref().map_or_else(|| {
            self.parts += 1;
            format!(".hewn-sync.{}-{}.part", self.run, self.parts)
        }, |(part, _)| part.clone());
        let made = self.room(folder).and_then(|room| {
            let path = room.place.folder.join(&part);
            if begun.is_some() {
                let file = OpenOptions::new().read(true).write(true).custom_flags(OFlags::NOFOLLOW.bits() as i32).open(&path)?;
                return Ok((path, file));
            }
            // A file keeps its permissions over versions.
            let mode = room.place.at(name).symlink_metadata().ok().filter(fs::Metadata::is_file).map(|m| m.mode() & 0o777);
            // Never more open than the old one, not even for a moment. The
            // rest is as the disk allows: some have no permissions at all.
            let file = OpenOptions::new().read(true).write(true).create_new(true).mode(mode.unwrap_or(0o666)).open(&path)?;
            if let Some(mode) = mode {
                let _ = file.set_permissions(Permissions::from_mode(mode));
            }
            Ok((path, file))
        });
        let (path, file) = match made {
            Ok(made) => made,
            // The half file is gone: from the start, the next time.
            Err(_) if begun.is_some() => {
                self.tree.set_note(ASTRAY, true.into());
                return self.raced(&step.path);
            }
            Err(e) => return self.disk(&step.path, &e),
        };
        // A server may say no size and never end.
        let room = Disk::of(&path_of(&self.top)).map_or(u64::MAX, |disk| disk.free.saturating_sub(disk.spare()));
        let mut to = Counted { file: &file, sha: Sha256::new(), size: 0, room };
        let mut got = Ok(());
        let mut whole = begun.is_none();
        if let Some((_, length)) = begun {
            self.client.options().cancel.check()?;
            got = to.go_on(length, &self.client.options().cancel).map_err(Error::from).and_then(|()| self.client.get_rest(&from, &entry, length, &mut to));
            // The server cannot, or the half file is not what it was.
            whole = matches!(got, Err(Error::BadAnswer(_) | Error::Status(_) | Error::Disk(ErrorKind::UnexpectedEof)));
        }
        if whole {
            got = to.start_over().map_err(Error::from).and_then(|()| self.client.get_file(&from, &entry, &mut to));
        }
        let (hash, size) = (Hash::from(to.sha.finalize()), to.size);
        if let Err(e) = got {
            if self.keep_partial(&step.path, &entry, &file, &part, size, &e) {
                return self.refused(&step.path, e);
            }
            let _ = fs::remove_file(&path);
            // Somebody else was faster to fill the disk.
            return if is_full(&e) {
                self.no_room_here(&step.path);
                Ok(())
            } else {
                self.refused(&step.path, e)
            };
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

    /// The half of a large file that came in an earlier run, if it is still
    /// the same version: its name, and how much of it is safely there.
    fn take_partial(&mut self, path: &str, entry: &Entry) -> Option<(String, u64)> {
        let mut all = self.tree.note("partial").as_array().cloned()?;
        let at = all.iter().position(|p| p["file"] == path)?;
        let its = all.swap_remove(at);
        self.tree.set_note("partial", if all.is_empty() { Value::Null } else { all.into() });
        let part = its["part"].as_str()?.to_owned();
        if entry.etag.is_some() && its["etag"].as_str() == entry.etag.as_deref() {
            return Some((part, its["length"].as_u64()?));
        }
        self.drop_half(path, &part);
        None
    }

    /// Keeps what came of a large file when the connection broke. Only what
    /// is safely on the disk counts: after a power cut nobody would see
    /// that something in the middle is missing.
    fn keep_partial(&mut self, path: &str, entry: &Entry, file: &File, part: &str, size: u64, e: &Error) -> bool {
        let broken = matches!(e, Error::Unreachable { .. } | Error::TimedOut { .. } | Error::Busy { .. } | Error::Cancelled);
        if !broken || size < self.client.options().piece || entry.etag.is_none() || file.sync_all().is_err() {
            return false;
        }
        let mut all = self.tree.note("partial").as_array().cloned().unwrap_or_default();
        all.push(json!({ "file": path, "etag": entry.etag, "part": part, "length": size }));
        self.tree.set_note("partial", all.into());
        true
    }

    /// A folder has another name, and with it the half files in it.
    fn halves_moved(&mut self, from: &str, to: &str) {
        let Some(mut all) = self.tree.note("partial").as_array().cloned() else { return };
        for its in &mut all {
            if let Some(rest) = its["file"].as_str().and_then(|f| f.strip_prefix(from)).filter(|rest| rest.starts_with('/')) {
                its["file"] = format!("{to}{rest}").into();
            }
        }
        self.tree.set_note("partial", all.into());
    }

    /// Removes the half of a file. If it is not there, its folder has got
    /// another name, and nobody saw that: the next run looks everywhere, or
    /// it would lie there unseen for good.
    fn drop_half(&mut self, path: &str, part: &str) {
        let removed = self.room(split(path).0).and_then(|room| fs::remove_file(room.place.folder.join(part)));
        if removed.is_err() {
            self.tree.set_note(ASTRAY, true.into());
        }
    }

    /// Nobody waits for these halves any more. They are of earlier runs: one
    /// that leaves a half ends there. But of a folder that could not be
    /// listed nobody knows.
    fn drop_partial(&mut self) {
        let is_unlisted = |path: &str| std::iter::successors(Some(split(path).0), |at| (!at.is_empty()).then(|| split(at).0)).any(|at| self.unlisted.contains(at));
        let (keep, go): (Vec<Value>, Vec<Value>) = self.tree.note("partial").as_array().cloned().into_iter().flatten().partition(|its| its["file"].as_str().is_some_and(is_unlisted));
        for its in go {
            if let (Some(path), Some(part)) = (its["file"].as_str(), its["part"].as_str()) {
                self.drop_half(path, part);
            }
        }
        self.tree.set_note("partial", if keep.is_empty() { Value::Null } else { keep.into() });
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
        // Nobody else makes files of this name. Still: what goes into the
        // place must be what was added up.
        let is_it = |m: &fs::Metadata| file.metadata().is_ok_and(|f| (f.dev(), f.ino()) == (m.dev(), m.ino()));
        if !ready.path.symlink_metadata().is_ok_and(|m| is_it(&m)) {
            return self.raced(&step.path);
        }
        if self.is_the_same(&step, &entry, ready.hash)? {
            let _ = fs::remove_file(&ready.path);
            return Ok(());
        }
        if let Err(e) = file.sync_all() {
            let _ = fs::remove_file(&ready.path);
            return if is_full(&Error::Disk(e.kind())) {
                self.no_room_here(&step.path);
                Ok(())
            } else { self.disk(&step.path, &e) };
        }
        let (folder, name) = split(&step.path);
        let known = step.node.and_then(|n| self.tree.get(n)).and_then(|n| if let What::File { hash, seen, .. } = n.what { Some((hash, seen)) } else { None });
        // Something the server's list did not show as this one: another way
        // to write it, by a rule of the disk that is not known here.
        if self.rules.folds && step.node.is_none() {
            let taken = self.room(folder).is_ok_and(|room| room.place.at(name).symlink_metadata().is_ok() && !crate::names::is_listed(&room.place.folder, name));
            if taken {
                let _ = fs::remove_file(&ready.path);
                self.fail(&step.path, ProblemReason::UnusableName);
                return Ok(());
            }
        }
        // One the server was never seen to have may be the only one.
        let (known, mine): (Vec<Hash>, bool) = (known.iter().map(|k| k.0).collect(), known.is_some_and(|k| !k.1));
        let (hash, part) = (ready.hash, ready.path.clone());
        // The contents are known up to here. Being put in its place changes
        // neither of these, an edit from then on does.
        let looks = |file: &File| file.metadata().ok().map(|m| (m.len(), m.modified().ok()));
        let before = looks(&file);
        let put = match self.room(folder) {
            Ok(room) => room.place.put(name, Fill::Ready(ready), &known, mine),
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
        let stamp = file.metadata().ok().map(|m| Stamp::of(&m)).filter(|s| !s.is_coarse() && looks(&file) == before);
        self.set(&step.path, step.node, entry.id, What::File { hash, stamp, etag: entry.etag.unwrap_or_default(), seen: true });
        self.report.received.push(step.path);
        Ok(())
    }

    /// Whether what came is what is here already, or what was here before.
    /// Then nothing is exchanged: a program may have the file open, and what
    /// it writes would go into one that is thrown away. Only the tag is
    /// noted.
    fn is_the_same(&mut self, step: &Step, entry: &Entry, hash: Hash) -> Result<bool> {
        let (folder, name) = split(&step.path);
        let etag = entry.etag.clone().unwrap_or_default();
        let node = step.node.and_then(|n| Some((n, self.tree.get(n)?.what.clone())));
        let known = node.as_ref().and_then(|(n, what)| if let What::File { hash, stamp, .. } = what { Some((*n, *hash, *stamp)) } else { None });
        let here = match self.looked.get(&step.path) {
            Some(Found::File { hash, stamp }) => Some((*hash, *stamp)),
            _ => None,
        };
        if let Some((its, _)) = here
            && its == hash
        {
            // As it was looked at? If that is not sure, it is read again.
            let Ok(room) = self.room(folder) else { return Ok(false) };
            let path = room.place.at(name);
            let now = path.symlink_metadata().ok().map(|m| Stamp::of(&m));
            let found = match here {
                Some((_, Some(stamp))) if now == Some(stamp) => Some(Some(stamp)),
                _ => match read_through(&path, &self.client.options().cancel)? {
                    Some(Found::File { hash: again, stamp }) if again == hash => Some(stamp),
                    _ => None,
                },
            };
            // Else it was changed since: see below.
            if let Some(stamp) = found {
                self.count_on()?;
                // Whoever wrote it did not wait for the disk either.
                let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK;
                match OpenOptions::new().read(true).custom_flags(flags.bits() as i32).open(&path) {
                    Ok(file) => self.settled(file.sync_all())?,
                    Err(_) => return Ok(false),
                }
                self.room(folder)?.place.has_changed();
                self.set(&step.path, step.node, entry.id.clone(), What::File { hash, stamp, etag, seen: true });
                return Ok(true);
            }
        }
        // The server still has the version from before, under a new tag or
        // under the first one it tells of. So only this side changed, by an
        // edit or a removal, and that goes there in the next round.
        if let Some((number, its, stamp)) = known
            && its == hash
            && step.entry.is_some()
            && !self.numbers("restore").contains(&number)
        {
            if etag.is_empty() {
                self.fail(&step.path, ProblemReason::NoVersions);
                return Ok(true);
            }
            self.count_on()?;
            self.set(&step.path, step.node, entry.id.clone(), What::File { hash, stamp, etag, seen: true });
            self.race(&step.path);
            return Ok(true);
        }
        Ok(false)
    }

    fn send(&mut self, step: &Step) -> Result<()> {
        let (folder, name) = split(&step.path);
        let known = step.node.and_then(|n| self.tree.get(n)).map(|n| n.what.clone());
        let only = match (step.act, &known) {
            (Act::SendNew, _) => Only::New,
            // Over the server's, which the person does not want.
            (_, Some(_)) if let Some(etag) = step.entry.as_ref().and_then(|e| e.etag.as_ref()) => Only::Version(etag),
            (_, Some(What::File { etag, .. })) if !etag.is_empty() => Only::Version(etag),
            _ => {
                self.fail(&step.path, ProblemReason::NoVersions);
                return Ok(());
            }
        };
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let opened = self.room(folder).and_then(|room| {
            let file = File::from(openat(&room.folder, &*on_disk(&room.place.folder, name), flags, Mode::empty())?);
            let m = file.metadata()?;
            Ok((file, m))
        });
        let (file, before) = match opened {
            Ok((_, m)) if !m.is_file() => return self.raced(&step.path),
            Err(e) if e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) => return self.raced(&step.path),
            Err(e) => return self.disk(&step.path, &e),
            Ok(opened) => opened,
        };
        let size = before.len();
        if self.too_large_there.is_some_and(|refused| size >= refused) {
            self.fail(&step.path, ProblemReason::Server(Error::ServerFull));
            return Ok(());
        }
        let to = self.client.below(&self.remote, folder)?;
        let modified = before.modified().ok();
        let sent = if size > self.client.options().piece {
            // Another name for any other version here or there, and for any
            // other computer.
            let stamp = Stamp::of(&before);
            let session = format!("hewn-{}", &hex(&Sha256::digest(format!("{} {} {only:?} {stamp:?}", self.tree.note("folder")[0], step.path)).into())[..32]);
            let same = || file.metadata().is_ok_and(|m| Stamp::of(&m) == stamp);
            match self.client.send_in_pieces(&to, name, only, &Large { file: &file, size, modified, session: &session, same: &same }) {
                Ok(None) => self.client.send_file(&to, name, only, &file, size, modified),
                Ok(Some(sent)) => Ok(sent),
                Err(e) => Err(e),
            }
        } else {
            self.client.send_file(&to, name, only, &file, size, modified)
        };
        let (etag, hash) = match sent {
            Ok(sent) => sent,
            Err(Error::ServerFull) => {
                self.too_large_there = Some(size);
                self.fail(&step.path, ProblemReason::Server(Error::ServerFull));
                return Ok(());
            }
            // Made shorter while it was sent, or changed before all pieces
            // were there.
            Err(Error::Disk(ErrorKind::UnexpectedEof)) if size > self.client.options().piece => {
                // Not at once again: it may be written all the time.
                self.fail(&step.path, ProblemReason::ChangedMeanwhile);
                return Ok(());
            }
            Err(Error::Disk(ErrorKind::UnexpectedEof)) => return self.raced(&step.path),
            Err(e) => return self.refused(&step.path, e),
        };
        self.count_on()?;
        // If it was written meanwhile, its hash will differ from this one.
        let stamp = Stamp::if_settled(&before, &file).ok().flatten();
        // Programs mostly do not wait for the disk. After a power cut an old
        // version would be here, and that would look like an edit.
        self.settled(file.sync_all())?;
        if let Ok(room) = self.room(folder) {
            room.place.has_changed();
        }
        if etag.is_none() {
            // Its tag comes with the next list.
            self.leave(&step.path);
        }
        self.set(&step.path, step.node, None, What::File { hash, stamp, etag: etag.unwrap_or_default(), seen: false });
        self.report.sent.push(step.path.clone());
        if let Some(Found::File { hash, .. }) = self.looked.get(&step.path)
            && let Some(paths) = self.unsent.get_mut(hash)
        {
            paths.retain(|p| *p != step.path);
        }
        Ok(())
    }

    fn remove_here(&mut self, step: &Step, number: u64, agreed: &HashSet<u64>) -> Result<()> {
        self.count_on()?;
        let (folder, name) = split(&step.path);
        let What::File { hash, .. } = self.tree.get(number).map_or(What::Folder { done: None, inode: None }, |n| n.what.clone()) else {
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
                self.count_removal(Side::ThisComputer, number, agreed);
                self.tree.forget(number);
                self.report.removed_here.push(step.path.clone());
            }
            Ok(Taken::Edited | Taken::NotAFile) => self.race(&step.path),
            Err(e) => self.disk(&step.path, &e)?,
        }
        Ok(())
    }

    fn remove_there(&mut self, step: &Step, number: u64, agreed: &HashSet<u64>) -> Result<()> {
        let (folder, name) = split(&step.path);
        // Many programs save by removing and writing anew. Something of the
        // other type in its place does not bring it back.
        let was_file = matches!(self.tree.get(number), Some(Node { what: What::File { .. }, .. }));
        let folds = self.rules.folds;
        let back = self.room(folder).is_ok_and(|room| {
            // With other letters it is there under its new name only.
            let spelled = |e: std::io::Result<fs::DirEntry>| e.is_ok_and(|e| e.file_name() == name);
            let same = !folds || fs::read_dir(&room.place.folder).is_ok_and(|mut all| all.any(spelled));
            same && room.place.at(name).symlink_metadata().is_ok_and(|m| if was_file { m.is_file() } else { m.is_dir() })
        });
        let known_hash = self.tree.get(number).and_then(|n| if let What::File { hash, .. } = n.what { Some(hash) } else { None });
        // By its number on the disk, or by its contents.
        let renamed = if back || !was_file { None } else { self.stray(number)?.or_else(|| self.unsent.get(&known_hash?)?.first().cloned()) };
        let from = self.client.below(&self.remote, folder)?;
        let removed = match self.tree.get(number).map(|n| n.what.clone()) {
            _ if back => return self.raced(&step.path),
            // It has another name here now, and that did not get to the
            // server: what the server has is the only copy there.
            _ if renamed.is_some() => {
                let hashes = [self.looked.get(renamed.as_deref().unwrap_or_default()).and_then(|found| if let Found::File { hash, .. } = found { Some(*hash) } else { None }), known_hash];
                if hashes.iter().flatten().any(|hash| self.forbidden.contains(hash)) {
                    // Where nothing may be changed, it comes back.
                    self.add_numbers("restore", &[number]);
                    return self.raced(&step.path);
                }
                // Of a name for a moment nothing is said otherwise.
                if let Some(path) = renamed.as_deref().filter(|path| !self.looked.contains_key(*path)) {
                    let top = path.split('/').scan(String::new(), |at, name| { *at = join(at, name); Some(at.clone()) }).find(|at| !matches!(self.looked.get(at), Some(Found::Folder { .. })));
                    let said = |file: &String| self.report.problems.iter().any(|p| p.file == *file) || self.looked.contains_key(file);
                    if let Some(top) = top.filter(|top| !said(top)) {
                        self.fail(&top, ProblemReason::UnusableName);
                    }
                }
                self.hold(number, renamed);
                self.leave(&step.path);
                return Ok(());
            }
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
                    self.count_removal(Side::Server, number, agreed);
                    self.report.removed_there.push(step.path.clone());
                }
                self.tree.forget(number);
                Ok(())
            }
            // Something in it is not synced, or came this moment.
            Err(Error::ChangedOnServer) if !was_file => {
                self.fail(&step.path, ProblemReason::NotEmpty);
                Ok(())
            }
            // It may only be read. So it comes back, in the next round.
            Err(Error::Forbidden) => {
                self.add_numbers("restore", &[number]);
                self.raced(&step.path)
            }
            Err(e) => self.refused(&step.path, e),
        }
    }

    /// Where a known file is here now, if it has a name that did not get to
    /// the server: one that nobody can use or that the server refuses, or it
    /// is written all the time.
    fn stray(&mut self, number: u64) -> Result<Option<String>> {
        if self.strays.is_none() {
            let found = self.find_strays()?;
            // Nor is it under another name, if the disk is still there.
            self.prove()?;
            self.strays = Some(found);
        }
        let Some(What::File { stamp, hash, .. }) = self.tree.get(number).map(|n| n.what.clone()) else { return Ok(None) };
        let by_number = stamp.and_then(|stamp| self.strays.as_ref()?.by_number.get(&stamp.inode)).filter(|path| self.number(path).is_none());
        // From an earlier run. Saved anew since, it has another number.
        let from_before = || self.tree.note("held").as_array()?.iter().find(|h| h[0] == number)?[1].as_str().filter(|path| self.number(path).is_none() && (self.looked.contains_key(*path) || self.strays.as_ref().is_some_and(|s| s.unread.iter().any(|u| u.1 == **path)))).map(str::to_owned);
        if let Some(path) = by_number.cloned().or_else(from_before) {
            return Ok(Some(path));
        }
        // The disk may have given out new numbers since: then by its contents.
        let (top, cancel) = (path_of(&self.top), self.client.options().cancel.clone());
        let Some(strays) = &mut self.strays else { return Ok(None) };
        for (at, path, size, its) in &mut strays.unread {
            if stamp.is_some_and(|stamp| stamp.size != *size) {
                continue;
            }
            if its.is_none()
                && let Some(Found::File { hash, .. }) = read_through(&top.join(at), &cancel)?
            {
                *its = Some(hash);
            }
            if *its == Some(hash) {
                return Ok(Some(path.clone()));
            }
        }
        Ok(strays.hidden.clone())
    }

    /// Files that the state does not know, in folders that are synced and in
    /// those that are left alone.
    fn find_strays(&self) -> Result<Strays> {
        let is_stray = |path: &str| matches!(self.looked.get(path), Some(Found::Blocked(_) | Found::File { .. })) && self.number(path).is_none();
        let mut found = Strays::default();
        // Folders nobody syncs, by way of the disk's own names.
        let mut alone: Vec<(PathBuf, String)> = Vec::new();
        let synced = self.looked.iter().filter(|(_, f)| matches!(f, Found::Folder { .. })).map(|(path, _)| path.as_str());
        for folder in std::iter::once("").chain(synced) {
            let Ok(open) = below(&self.top, folder) else { continue };
            for entry in fs::read_dir(path_of(&open)).into_iter().flatten().flatten() {
                self.client.options().cancel.check()?;
                // As `look_around` writes what is no text.
                let raw = entry.file_name();
                let name = raw.to_string_lossy();
                let path = join(folder, &name);
                // What was thrown away on a stick lies in `.Trash-1000`, and is
                // to go on the server. The others are ours and the system's.
                let moment = passing(&name) && ![".Trash-", ".hewn-sync", ".nfs"].iter().any(|start| name.starts_with(start));
                if !moment && !is_stray(&path) {
                    continue;
                }
                let Ok(m) = entry.path().symlink_metadata() else { continue };
                let at = Path::new(folder).join(&raw);
                if m.is_file() {
                    let left_alone = moment || self.looked.get(&path) == Some(&Found::Blocked(Why::Name));
                    found.add(&m, path, left_alone.then_some(at));
                } else if m.is_dir() && (moment || matches!(self.looked.get(&path), Some(Found::Blocked(Why::Name | Why::TooDeep)))) {
                    alone.push((at, path));
                }
            }
        }
        while let Some((at, path)) = alone.pop() {
            self.client.options().cancel.check()?;
            let entries = fs::read_dir(path_of(&self.top).join(&at)).and_then(Iterator::collect::<std::io::Result<Vec<_>>>);
            let Ok(entries) = entries else {
                found.hidden.get_or_insert(path);
                continue;
            };
            for entry in entries {
                let inner = (at.join(entry.file_name()), join(&path, &entry.file_name().to_string_lossy()));
                match entry.metadata() {
                    Ok(m) if m.is_file() => found.add(&m, inner.1, Some(inner.0)),
                    Ok(m) if m.is_dir() => alone.push(inner),
                    _ => {}
                }
            }
        }
        Ok(found)
    }

    /// Remembers under which name a file is here that the server still has
    /// under another.
    fn hold(&mut self, number: u64, path: Option<String>) {
        let mut all: Vec<Value> = self.tree.note("held").as_array().cloned().unwrap_or_default();
        all.retain(|h| h[0] != number && h[0].as_u64().is_some_and(|n| self.tree.get(n).is_some()));
        all.extend(path.map(|p| json!([number, p])));
        self.tree.set_note("held", all.into());
    }

    /// Gives what is here a name that is free, with a number.
    fn move_aside(&mut self, step: &Step) -> Result<()> {
        self.count_on()?;
        self.flush()?;
        self.forget_room(&step.path)?;
        let (folder, name) = split(&step.path);
        let moved = self.room(folder).and_then(|room| {
            for other in other_names(name) {
                match room.place.rename(name, &room.place, &other) {
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                    Ok(()) => return room.place.settle_down(),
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
                self.settled(room.place.settle_down())?;
            }
        }
        Ok(())
    }
}

fn step(act: Act, path: &str, entry: Option<&Entry>) -> Step {
    Step { act, path: path.to_owned(), node: None, entry: entry.cloned() }
}

fn is_full(e: &Error) -> bool {
    matches!(e, Error::Disk(ErrorKind::StorageFull | ErrorKind::QuotaExceeded))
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
    /// So many bytes and no more may still come.
    room: u64,
}

impl Counted<'_> {
    /// Adds up the half that is there and goes on behind it.
    fn go_on(&mut self, length: u64, cancel: &Cancel) -> std::io::Result<()> {
        let mut file = self.file;
        if file.metadata()?.len() < length {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        // What came later was not safe on the disk.
        file.set_len(length)?;
        file.rewind()?;
        let mut piece = vec![0; 256 << 10];
        while self.size < length {
            if cancel.check().is_err() {
                return Err(ErrorKind::Interrupted.into());
            }
            match file.read(&mut piece)? {
                0 => return Err(ErrorKind::UnexpectedEof.into()),
                n => {
                    self.sha.update(&piece[..n]);
                    self.size += n as u64;
                }
            }
        }
        Ok(())
    }

    fn start_over(&mut self) -> std::io::Result<()> {
        let mut file = self.file;
        file.set_len(0)?;
        file.rewind()?;
        (self.sha, self.size) = (Sha256::new(), 0);
        Ok(())
    }
}

impl Write for Counted<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.room = self.room.checked_sub(bytes.len() as u64).ok_or(ErrorKind::StorageFull)?;
        let n = self.file.write(bytes)?;
        self.sha.update(&bytes[..n]);
        self.size += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(crate) fn status(state: &Path) -> Result<Status> {
    let tree = Tree::load(state, None)?;
    let time = |v: &Value| v.as_u64().and_then(|s| UNIX_EPOCH.checked_add(Duration::from_secs(s)));
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let number = |v: &Value| v.as_u64().and_then(|n| usize::try_from(n).ok()).unwrap_or(0);
    let error = tree.note("last_error");
    let asked = tree.note("question");
    Ok(Status {
        items: tree.iter().filter(|(_, node)| matches!(node.what, What::File { .. })).count(),
        last_success: time(tree.note("last_success")),
        last_error: time(&error[1]).map(|at| LastError { code: text(&error[0]), at }),
        question: asked.is_object().then(|| Question { side: if asked["side"] == "there" { Side::Server } else { Side::ThisComputer }, removed: number(&asked["removed"]), total: number(&asked["total"]) }),
        problems: tree.note("problems").as_array().into_iter().flatten().map(|p| StoredProblem { file: text(&p[0]), code: text(&p[1]) }).collect(),
        copies_dropped: time(tree.note("copies_dropped")),
    })
}

/// The folder and what is known of it, if it is the one of the last sync.
fn the_folder(folder: &Path, state: &Path) -> Result<(OwnedFd, Tree)> {
    let tree = Tree::load(state, None)?;
    let top = open_top(folder, &tree)?;
    let mark = Place::of_files(&path_of(&top), state, "").mark();
    if is_the_one(&tree, mark.as_ref()) { Ok((top, tree)) } else { Err(Error::OtherFolder) }
}

/// Opens the folder a file belongs in, and makes it if it is gone.
fn room_for(top: &OwnedFd, state: &Path, path: &str) -> Result<Room> {
    // Something else than a folder may be there.
    let open = |path: &str| open_room(top, state, path).map_err(|e| if e.kind() == ErrorKind::NotADirectory || e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) { Error::Disk(ErrorKind::AlreadyExists) } else { e.into() });
    let mut at = String::new();
    for name in path.split('/').filter(|name| !name.is_empty()) {
        let around = open(&at)?;
        match mkdirat(&around.folder, name, Mode::from_raw_mode(0o777)) {
            Err(e) if e != rustix::io::Errno::EXIST => return Err(std::io::Error::from(e).into()),
            _ => sync_folder_entry(&around.place.folder)?,
        }
        at = join(&at, name);
    }
    open(path)
}

/// Names for something whose own is taken: with a number before the ending.
fn other_names(name: &str) -> impl Iterator<Item = String> {
    let (stem, end) = match name.rsplit_once('.') {
        Some((stem, end)) if !stem.is_empty() => (stem.to_owned(), format!(".{end}")),
        _ => (name.to_owned(), String::new()),
    };
    (2..10_000).map(move |n| format!("{stem}-{n}{end}"))
}

/// Puts a kept copy where it was, or beside what is there now.
pub(crate) fn put_beside(folder: &Path, state: &Path, file: &str, copy: &Path) -> Result<()> {
    let (top, _) = the_folder(folder, state)?;
    let (around, name) = split(file);
    let room = room_for(&top, state, around)?;
    let free = |name: &String| room.place.folder.join(name).symlink_metadata().is_err_and(|e| e.kind() == ErrorKind::NotFound);
    let name = std::iter::once(name.to_owned()).chain(other_names(name)).find(free).ok_or(Error::Disk(ErrorKind::AlreadyExists))?;
    // A file made there in this moment becomes a conflict of its own.
    match room.place.put(&name, Fill::File(copy), &[], true)? {
        Put::NotAFile => Err(Error::Disk(ErrorKind::AlreadyExists)),
        Put::Done | Put::Kept(_) => Ok(room.place.settle_down()?),
    }
}

/// Puts this computer's version of a conflict in the file's place.
pub(crate) fn put_over(folder: &Path, state: &Path, conflict: &Conflict) -> Result<()> {
    let (top, tree) = the_folder(folder, state)?;
    let (around, name) = split(&conflict.file);
    let room = room_for(&top, state, around)?;
    let known = conflict.file.split('/').try_fold(ROOT, |at, name| tree.find(at, name)).and_then(|n| tree.get(n));
    // What the last sync left there is no edit.
    let synced: Vec<Hash> = known.and_then(|n| if let What::File { hash, seen: true, .. } = n.what { Some(hash) } else { None }).into_iter().collect();
    // It is the server's: it was seen there.
    match room.place.put(name, Fill::File(&conflict.copy), &synced, false)? {
        Put::NotAFile => Err(Error::Disk(ErrorKind::AlreadyExists)),
        Put::Done | Put::Kept(_) => Ok(room.place.settle_down()?),
    }
}

/// Moves the copy of a conflict to the replaced files.
pub(crate) fn set_aside(state: &Path, conflict: &Conflict) -> Result<()> {
    let (around, name) = split(&conflict.file);
    let place = Place::of_files(parent(state), state, around);
    place.set_aside(&conflict.copy, name)?;
    Ok(place.settle_down()?)
}

/// See [`stop_syncing`](crate::stop_syncing).
pub(crate) fn stop(folder: &Path, state: &Path, stopping: &Path, keep_files: bool) -> Result<Vec<String>> {
    let now = if state.exists() { state } else { stopping };
    let tree = Tree::load(now, None);
    let top = File::options().read(true).custom_flags(OFlags::DIRECTORY.bits() as i32).open(folder).map(OwnedFd::from);
    let ours = match (&tree, &top) {
        (Ok(tree), Ok(top)) => is_the_one(tree, Place::of_files(&path_of(top), state, "").mark().as_ref()),
        _ => false,
    };
    // With a damaged state no file is taken away: it names none.
    if !keep_files && !ours && tree.is_ok() {
        return Err(Error::OtherFolder);
    }
    if now == state {
        fs::rename(state, stopping)?;
        sync_folder_entry(parent(state))?;
    }
    let mut left = Vec::new();
    if let (Ok(tree), Ok(top), true) = (&tree, &top, ours) {
        let mut trouble = Vec::new();
        recover(top, state, tree, "", &Cancel::default(), &mut trouble)?;
        if let Some((_, kind)) = trouble.pop() {
            return Err(Error::Disk(kind));
        }
        if !keep_files {
            take_all_away(top, state, tree)?;
            left = files_left(&path_of(top));
        }
        Place::of_files(&path_of(top), state, "").unmark();
        if !keep_files {
            // Goes only when nothing else is in it.
            let _ = fs::remove_dir(folder);
        }
    } else if let (false, Ok(top)) = (keep_files, &top) {
        left = files_left(&path_of(top));
    }
    remove_own(stopping)?;
    left.sort();
    Ok(left)
}

fn take_all_away(top: &OwnedFd, state: &Path, tree: &Tree) -> Result<()> {
    // The server may have lost these.
    let question = tree.note("question");
    let lists = [tree.note("remove"), tree.note("restore"), tree.note("mine"), &question["items"], &question["replaced"]];
    // A number, or a number and a version.
    let doubtful: HashSet<u64> = lists.iter().filter_map(|list| list.as_array()).flatten().filter_map(|v| v.as_u64().or_else(|| v[0].as_u64())).collect();
    let mut folders: Vec<(u64, String)> = tree.iter().filter(|(_, node)| matches!(node.what, What::Folder { .. })).filter_map(|(number, _)| Some((number, tree.names(number)?.join("/")))).collect();
    folders.push((ROOT, String::new()));
    // Those inside others first.
    folders.sort_by_key(|(_, path)| std::cmp::Reverse(if path.is_empty() { 0 } else { path.split('/').count() }));
    for (number, path) in &folders {
        let Ok(room) = open_room(top, state, path) else { continue };
        for (name, file) in tree.inside(*number) {
            if let Some(Node { what: What::File { hash, seen: true, .. }, .. }) = tree.get(file)
                && !doubtful.contains(&file)
            {
                // Whatever does not go is in the list of what is left.
                let _ = room.place.take_away(name, hash);
            }
        }
        room.place.settle_down()?;
    }
    for (_, path) in folders.iter().filter(|(_, path)| !path.is_empty()) {
        let (around, name) = split(path);
        if let Ok(room) = open_room(top, state, around) {
            let _ = unlinkat(&room.folder, name, AtFlags::REMOVEDIR);
        }
    }
    Ok(())
}

/// The paths of all files in a folder but the mark, never through a link.
fn files_left(top: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut open = vec![(top.to_owned(), String::new())];
    while let Some((folder, path)) = open.pop() {
        for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
            let inner = join(&path, &entry.file_name().to_string_lossy());
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                open.push((entry.path(), inner));
            } else if inner != ".hewn-sync" {
                found.push(inner);
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A body without end stops before the disk is full.
    #[test]
    fn no_more_than_there_is_room_for() {
        let path = std::env::temp_dir().join(format!("hewn-sync-counted-{}", std::process::id()));
        let file = File::create(&path).unwrap();
        let mut to = Counted { file: &file, sha: Sha256::new(), size: 0, room: 5 };
        to.write_all(b"123").unwrap();
        assert_eq!(to.write_all(b"456").unwrap_err().kind(), ErrorKind::StorageFull);
        assert_eq!((to.size, file.metadata().unwrap().len()), (3, 3));
        fs::remove_file(path).unwrap();
    }
}
