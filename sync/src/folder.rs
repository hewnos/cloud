// SPDX-License-Identifier: GPL-3.0-or-later
//! Keeps a folder and a collection the same: one `.ics` or `.vcf` file for
//! each item, readable by any program.
//!
//! What each side did since the last time is found by comparing with the
//! state file. The rules, in order:
//!
//! - Changed on one side: that side's version goes to the other.
//! - Changed on one side and removed on the other: the change wins, so
//!   nobody's work disappears.
//! - Changed on both sides: the server's version stays in the folder and
//!   this computer's is kept as a copy beside the state file.
//! - Before many items would be removed at once: nothing is done, and the
//!   caller asks the person.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::dav::{Changes, Client, Collection, CollectionType, Item};
use crate::error::{Error, Result, Side};

/// Fewer removals than this never need a question.
const FEW: usize = 5;
/// The state is saved after this many items, so that a sync cut short does
/// not start from nothing.
const SAVE_EVERY: usize = 50;

type Hash = [u8; 32];

/// What to do when a sync would remove many items at once. The question
/// stays open, and the collection as it is, until it gets an answer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Removals {
    /// Stop with [`Error::ManyRemovals`].
    #[default]
    Ask,
    /// The person agreed to this many. If it would be more by now, the
    /// question comes again.
    Agreed(usize),
    /// Keep the items: put them back on the side where they are gone.
    Restore,
}

/// What a program can show about a collection without asking the server.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    pub items: usize,
    pub last_success: Option<SystemTime>,
    /// Why the last sync failed; `None` when it went well.
    pub last_error: Option<LastError>,
    /// The question that waits for an answer; see [`Removals`].
    pub question: Option<Question>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastError {
    /// [`Error::code`]
    pub code: String,
    pub at: SystemTime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Question {
    /// Where the items would be removed.
    pub side: Side,
    pub removed: usize,
    pub total: usize,
}

/// How to settle a [`Conflict`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settle {
    /// This computer's version replaces the server's at the next sync.
    Mine,
    /// The server's version stays; the copy is removed.
    Theirs,
    /// The copy becomes an item of its own.
    Both,
}

/// What a sync did. Names are file names in the folder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// Files written or replaced with the server's version.
    pub received: Vec<String>,
    /// Files whose version went to the server.
    pub sent: Vec<String>,
    pub removed_here: Vec<String>,
    /// Files whose item was removed on the server.
    pub removed_there: Vec<String>,
    pub conflicts: Vec<Conflict>,
    /// Items left as they are; the rest went on. They are tried again the
    /// next time.
    pub problems: Vec<Problem>,
}

/// Both sides changed the same item. The folder has the server's version.
/// [`conflicts`] lists them until [`settle`] is called.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub file: String,
    /// This computer's version.
    pub copy: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub file: String,
    pub reason: ProblemReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProblemReason {
    /// Changed here, but the collection can only be read.
    ReadOnly,
    /// The file is not a complete calendar entry or contact.
    NotAnItem,
    /// The file changed while the sync ran.
    ChangedMeanwhile,
    /// The server did not take or give the item.
    Server(Error),
}

/// What is known about one item from the last time.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Known {
    file: String,
    /// Empty when the version on the server is not known for certain; the
    /// item then counts as changed there.
    etag: String,
    hash: Hash,
}

struct State {
    path: PathBuf,
    url: String,
    token: Option<String>,
    /// By the item's name on the server.
    items: BTreeMap<String, Known>,
    /// Seconds since 1970.
    last_success: Option<u64>,
    last_error: Option<(String, u64)>,
    question: Option<Question>,
}

/// Syncs `folder` with `collection` once. The state goes to `state`, a file
/// of this collection's own outside the folder; copies from conflicts go to
/// a folder beside it, with `.conflicts` added to its name.
///
/// An error stops the sync part way. Nothing is lost then, and the next run
/// goes on from there.
pub fn sync_folder(client: &Client, collection: &Collection, folder: &Path, state: &Path, removals: Removals) -> Result<Report> {
    let _lock = lock(state)?;
    let mut run = Run { client, collection, folder, state: State::load(state, Some(&collection.url))?, report: Report::default(), all_done: true, unsaved: 0 };
    let result = run.go(removals);
    let now = seconds();
    // What was done so far is kept, whatever stopped the rest.
    match &result {
        Ok(()) => (run.state.last_success, run.state.last_error, run.state.question) = (Some(now), None, None),
        Err(e) => {
            run.state.last_error = Some((e.code().to_owned(), now));
            if let Error::ManyRemovals { side, removed, total } = *e {
                run.state.question = Some(Question { side, removed, total });
            }
        }
    }
    let saved = run.state.save();
    result.and(saved).map(|()| run.report)
}

/// What is known about a collection from its state file. The server is not
/// asked, and a sync may be running.
pub fn status(state: &Path) -> Result<Status> {
    let state = State::load(state, None)?;
    let time = |s: u64| UNIX_EPOCH + Duration::from_secs(s);
    Ok(Status {
        items: state.items.len(),
        last_success: state.last_success.map(time),
        last_error: state.last_error.map(|(code, at)| LastError { code, at: time(at) }),
        question: state.question,
    })
}

/// The conflicts that are not settled yet.
pub fn conflicts(state: &Path) -> Result<Vec<Conflict>> {
    let entries = match fs::read_dir(beside(state, "conflicts")) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else { continue };
        if let Some((_, file)) = name.split_once('-').filter(|(_, f)| !name.starts_with('.') && !f.is_empty()) {
            found.push(Conflict { file: file.to_owned(), copy: entry.path() });
        }
    }
    found.sort_by(|a, b| (&a.file, &a.copy).cmp(&(&b.file, &b.copy)));
    Ok(found)
}

/// Settles one conflict in the folder. The next sync tells the server.
pub fn settle(folder: &Path, state: &Path, conflict: &Conflict, how: Settle) -> Result<()> {
    let _lock = lock(state)?;
    // Only a conflict that is really there, so that no other path is used.
    if !conflicts(state)?.contains(conflict) {
        return Err(Error::Disk(std::io::ErrorKind::NotFound));
    }
    match how {
        Settle::Mine => write_file(&folder.join(&conflict.file), &fs::read(&conflict.copy)?)?,
        Settle::Theirs => {}
        Settle::Both => {
            let data = fs::read(&conflict.copy)?;
            // Servers refuse two items with one identity.
            let id = &hex(&hash(&[data.as_slice(), conflict.copy.as_os_str().as_encoded_bytes()].concat()))[..32];
            let extension = Path::new(&conflict.file).extension().and_then(|e| e.to_str()).unwrap_or("ics");
            write_file(&folder.join(format!("{id}.{extension}")), &with_uid(&data, id))?;
        }
    }
    Ok(fs::remove_file(&conflict.copy)?)
}

/// Takes a collection out of sync. The server keeps everything. With
/// `keep_files` the folder stays as it is; without, the files are removed,
/// except those with edits the server does not have. Their names are
/// returned, and so stay the copies of open conflicts.
pub fn stop_syncing(folder: &Path, state: &Path, keep_files: bool) -> Result<Vec<String>> {
    let _lock = lock(state)?;
    let mut left = Vec::new();
    if !keep_files {
        for known in State::load(state, None)?.items.into_values() {
            let path = folder.join(&known.file);
            match fs::read(&path) {
                Ok(data) if hash(&data) == known.hash => fs::remove_file(path)?,
                Ok(_) => left.push(known.file),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        // Goes only when nothing is left in it.
        let _ = fs::remove_dir(folder);
    }
    let _ = fs::remove_dir(beside(state, "conflicts"));
    match fs::remove_file(state) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    left.sort();
    Ok(left)
}

/// One sync, or one change to the state, at a time. The empty lock file
/// stays: removing it would let two programs hold "the" lock.
fn lock(state: &Path) -> Result<File> {
    let parent = state.parent().ok_or(Error::State("it has no folder"))?;
    fs::create_dir_all(parent)?;
    let lock = OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(beside(state, "lock"))?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(fs::TryLockError::WouldBlock) => Err(Error::AlreadyRunning),
        Err(fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

fn seconds() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// The item with another UID, everywhere it is named (an appointment that
/// repeats names it once for each exception). A long UID goes on in lines
/// that start with a blank; they go with it.
fn with_uid(data: &[u8], uid: &str) -> Vec<u8> {
    let text = String::from_utf8_lossy(data);
    let mut out = String::with_capacity(text.len());
    let mut in_uid = false;
    for line in text.split_inclusive('\n') {
        if in_uid && line.starts_with([' ', '\t']) {
            continue;
        }
        let name = line.split([':', ';']).next().unwrap_or_default();
        in_uid = name.eq_ignore_ascii_case("UID") && line.len() > 3;
        if in_uid {
            out.push_str(&format!("UID:{uid}\r\n"));
        } else {
            out.push_str(line);
        }
    }
    out.into_bytes()
}

fn beside(state: &Path, what: &str) -> PathBuf {
    let mut name = state.as_os_str().to_owned();
    name.push(".");
    name.push(what);
    name.into()
}

/// What happened to an item on the server since the last time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum There {
    Same,
    Changed,
    Gone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Here {
    Same,
    Changed(Hash),
    Gone,
}

struct Run<'a> {
    client: &'a Client,
    collection: &'a Collection,
    folder: &'a Path,
    state: State,
    report: Report,
    /// Whether every change on the server was dealt with. Only then may the
    /// new token be kept: otherwise the server would not mention the rest
    /// again.
    all_done: bool,
    unsaved: usize,
}

impl Run<'_> {
    fn go(&mut self, removals: Removals) -> Result<()> {
        let files = self.scan()?;
        let (mut there, token) = self.changes_there()?;

        let mut plan: Vec<(String, There, Here)> = Vec::new();
        for (name, known) in &self.state.items {
            let here = match files.get(&known.file) {
                None => Here::Gone,
                Some(hash) if *hash == known.hash => Here::Same,
                Some(hash) => Here::Changed(*hash),
            };
            let there = there.remove(name).unwrap_or(There::Same);
            if (there, here) != (There::Same, Here::Same) {
                plan.push((name.clone(), there, here));
            }
        }
        self.question(&plan, removals)?;
        let restore = removals == Removals::Restore;

        // Items the server has and this computer never had.
        let mut fetch: Vec<String> = there.into_iter().filter(|(_, t)| *t == There::Changed).map(|(name, _)| name).collect();
        let known: HashSet<String> = self.state.items.values().map(|k| k.file.clone()).collect();

        for (name, there, here) in plan {
            match (there, here) {
                (There::Gone, Here::Same) if restore => self.send(&name, true, &mut fetch)?,
                (There::Same, Here::Gone) if restore => fetch.push(name),
                (There::Gone, Here::Same) => self.remove_here(&name)?,
                (There::Gone, Here::Gone) => self.forget(&name)?,
                (There::Same, Here::Gone) => self.remove_there(&name, &mut fetch)?,
                (There::Same, Here::Changed(_)) => self.send(&name, false, &mut fetch)?,
                (There::Gone, Here::Changed(_)) => self.send(&name, true, &mut fetch)?,
                (There::Changed, _) => fetch.push(name),
                (There::Same, Here::Same) => {}
            }
        }
        self.receive(&fetch)?;
        for file in files.keys().filter(|f| !known.contains(*f)) {
            // Written just now by `receive`.
            if !self.state.items.values().any(|k| k.file == *file) {
                self.send_new(file)?;
            }
        }
        if self.all_done {
            self.state.token = token;
        }
        Ok(())
    }

    /// The items' files in the folder with their contents' hashes. Links,
    /// folders, hidden files and other files are left alone.
    fn scan(&self) -> Result<BTreeMap<String, Hash>> {
        let mut files = BTreeMap::new();
        // A folder that is gone (a drive not connected, a mistake) counts
        // as empty, and so leads to the question before removing anything.
        if !self.folder.is_dir() {
            return Ok(files);
        }
        for entry in fs::read_dir(self.folder)? {
            self.client.options().cancel.check()?;
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else { continue };
            let ours = !name.starts_with('.') && Path::new(&name).extension().is_some_and(|e| e.eq_ignore_ascii_case(self.extension()));
            if !ours || !entry.file_type()?.is_file() {
                continue;
            }
            match self.read_file(&name) {
                Ok(data) => {
                    files.insert(name, hash(&data));
                }
                Err(Error::Disk(std::io::ErrorKind::NotFound)) => {}
                Err(e) => return Err(e),
            }
            if files.len() > self.client.options().max_items {
                return Err(Error::TooLarge);
            }
        }
        Ok(files)
    }

    fn extension(&self) -> &'static str {
        match self.collection.collection_type {
            CollectionType::Calendar => "ics",
            CollectionType::AddressBook => "vcf",
        }
    }

    fn read_file(&self, file: &str) -> Result<Vec<u8>> {
        let max = self.client.options().max_item as u64;
        let mut data = Vec::new();
        // One byte over the limit is enough to be refused later on.
        File::open(self.folder.join(file))?.take(max + 1).read_to_end(&mut data)?;
        Ok(data)
    }

    fn changes_there(&self) -> Result<(BTreeMap<String, There>, Option<String>)> {
        let known = &self.state.items;
        let differs = |name: &str, etag: &Option<String>| known.get(name).is_none_or(|k| k.etag.is_empty() || Some(&k.etag) != etag.as_ref());
        let (listed, mut there, token) = match self.client.changes(self.collection, self.state.token.as_deref())? {
            Changes::Since { changed, removed, token } => {
                let gone = removed.into_iter().filter(|r| known.contains_key(r)).map(|r| (r, There::Gone)).collect();
                (changed, gone, Some(token))
            }
            Changes::Everything { items, token } => {
                let mut gone: BTreeMap<_, _> = known.keys().map(|name| (name.clone(), There::Gone)).collect();
                for item in &items {
                    gone.remove(&item.name);
                }
                (items, gone, token)
            }
        };
        for item in listed {
            if differs(&item.name, &item.etag) {
                there.insert(item.name, There::Changed);
            }
        }
        Ok((there, token))
    }

    /// Stops before an unusual share of the items on one side would go.
    fn question(&self, plan: &[(String, There, Here)], removals: Removals) -> Result<()> {
        if removals == Removals::Restore {
            return Ok(());
        }
        let total = self.state.items.len();
        let here = plan.iter().filter(|p| (p.1, p.2) == (There::Gone, Here::Same)).count();
        let there = plan.iter().filter(|p| (p.1, p.2) == (There::Same, Here::Gone)).count();
        let there = if self.collection.read_only { 0 } else { there };
        // A single item is removed without a question, unless its whole
        // folder is gone.
        let alone = if self.folder.is_dir() { 1 } else { 0 };
        let agreed = if let Removals::Agreed(n) = removals { n } else { 0 };
        for (side, removed) in [(Side::ThisComputer, here), (Side::Server, there)] {
            // Everything at once counts from two items on.
            if removed > agreed && (removed >= FEW && removed * 4 > total || removed == total && total > alone) {
                return Err(Error::ManyRemovals { side, removed, total });
            }
        }
        Ok(())
    }

    fn receive(&mut self, names: &[String]) -> Result<()> {
        for part in names.chunks(SAVE_EVERY) {
            let mut items = match self.client.read(self.collection, part) {
                Err(Error::TooLarge) if part.len() > 1 => {
                    for name in part {
                        self.receive(std::slice::from_ref(name))?;
                    }
                    continue;
                }
                Err(Error::TooLarge) => {
                    let file = self.state.items.get(&part[0]).map_or_else(|| self.file_name(&part[0]), |k| k.file.clone());
                    self.problem(file, ProblemReason::Server(Error::TooLarge), true);
                    continue;
                }
                other => other?,
            };
            for name in part {
                match items.iter().position(|i| i.name == *name) {
                    Some(at) => self.keep(items.swap_remove(at))?,
                    // Gone between the list and now: the next run sees it.
                    None => self.all_done = false,
                }
            }
        }
        Ok(())
    }

    /// Puts the server's version into the folder.
    fn keep(&mut self, item: Item) -> Result<()> {
        let known = self.state.items.get(&item.name).cloned();
        let file = known.as_ref().map_or_else(|| self.file_name(&item.name), |k| k.file.clone());
        if !self.whole(&item.data) {
            self.problem(file, ProblemReason::NotAnItem, true);
            return Ok(());
        }
        let new = hash(&item.data);
        // The newest state of the file counts, not that of the scan.
        let current = match self.read_file(&file) {
            Ok(data) => Some(data),
            Err(Error::Disk(std::io::ErrorKind::NotFound)) => None,
            Err(e) => return Err(e),
        };
        let edited = current.as_ref().filter(|c| hash(c) != new && known.as_ref().is_none_or(|k| k.hash != hash(c)));
        if let Some(mine) = edited {
            let copy = self.conflict_copy(&file, mine)?;
            self.report.conflicts.push(Conflict { file: file.clone(), copy });
        }
        if current.as_deref().map(hash) != Some(new) {
            fs::create_dir_all(self.folder)?;
            write_file(&self.folder.join(&file), &item.data)?;
            self.report.received.push(file.clone());
        }
        self.state.items.insert(item.name, Known { file, etag: item.etag.unwrap_or_default(), hash: new });
        self.done()
    }

    fn conflict_copy(&self, file: &str, data: &[u8]) -> Result<PathBuf> {
        let folder = beside(&self.state.path, "conflicts");
        fs::create_dir_all(&folder)?;
        // The same content again gives the same name, not one more copy.
        let copy = folder.join(format!("{}-{file}", &hex(&hash(data))[..12]));
        write_file(&copy, data)?;
        Ok(copy)
    }

    /// Sends a known file. `anew`: the item is no longer on the server.
    fn send(&mut self, name: &str, anew: bool, fetch: &mut Vec<String>) -> Result<()> {
        let known = self.state.items[name].clone();
        if !anew && known.etag.is_empty() && !self.collection.read_only {
            // Which version this edit was made from is not certain.
            fetch.push(name.to_owned());
            return Ok(());
        }
        let Some(data) = self.sendable(&known.file)? else {
            self.all_done &= !anew;
            return Ok(());
        };
        let result = match anew {
            true => self.client.create(self.collection, name, &data),
            false => self.client.update(self.collection, name, &known.etag, &data),
        };
        match result {
            Ok(etag) => {
                let unsure = etag.is_none();
                self.state.items.insert(name.to_owned(), Known { file: known.file.clone(), etag: etag.unwrap_or_default(), hash: hash(&data) });
                self.report.sent.push(known.file);
                if unsure {
                    // The server changed it while saving: take its version.
                    fetch.push(name.to_owned());
                }
                self.done()
            }
            // Someone was faster: this is a change on both sides now.
            Err(Error::ChangedOnServer) => {
                fetch.push(name.to_owned());
                Ok(())
            }
            Err(e) => self.one_item(known.file, e, anew),
        }
    }

    fn send_new(&mut self, file: &str) -> Result<()> {
        let Some(data) = self.sendable(file)? else { return Ok(()) };
        // The file's own name, so that a run cut short after sending finds
        // the same item again instead of making a second one.
        let name = file.to_owned();
        match self.client.create(self.collection, &name, &data) {
            Ok(etag) => {
                let unsure = etag.is_none();
                self.state.items.insert(name.clone(), Known { file: name.clone(), etag: etag.unwrap_or_default(), hash: hash(&data) });
                self.report.sent.push(name.clone());
                if unsure {
                    self.receive(&[name])?;
                }
                self.done()
            }
            Err(Error::ChangedOnServer) => self.receive(&[name]),
            Err(e) => self.one_item(name, e, false),
        }
    }

    /// The contents of a file that may be sent, or nothing after noting why
    /// not.
    fn sendable(&mut self, file: &str) -> Result<Option<Vec<u8>>> {
        if self.collection.read_only {
            self.problem(file.to_owned(), ProblemReason::ReadOnly, false);
            return Ok(None);
        }
        match self.read_file(file) {
            Ok(data) if self.whole(&data) => Ok(Some(data)),
            Ok(_) => {
                self.problem(file.to_owned(), ProblemReason::NotAnItem, false);
                Ok(None)
            }
            Err(Error::Disk(std::io::ErrorKind::NotFound)) => {
                self.problem(file.to_owned(), ProblemReason::ChangedMeanwhile, false);
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// A refusal of one item does not stop the others; trouble with the
    /// server as a whole does.
    fn one_item(&mut self, file: String, e: Error, needed: bool) -> Result<()> {
        match e {
            // Some servers fail with 500 over a single item they dislike.
            // 502 and 504 come from a proxy: the server itself is away.
            Error::Forbidden | Error::NotFound | Error::TooLarge | Error::Address(_) | Error::Status(400..=501) => {
                self.problem(file, ProblemReason::Server(e), needed);
                Ok(())
            }
            e => Err(e),
        }
    }

    fn remove_here(&mut self, name: &str) -> Result<()> {
        let known = self.state.items[name].clone();
        let path = self.folder.join(&known.file);
        // Edited since the scan: the edit wins, at the next run.
        match self.read_file(&known.file) {
            Ok(data) if hash(&data) != known.hash => {
                self.problem(known.file, ProblemReason::ChangedMeanwhile, true);
                return Ok(());
            }
            Ok(_) => fs::remove_file(path)?,
            Err(Error::Disk(std::io::ErrorKind::NotFound)) => {}
            Err(e) => return Err(e),
        }
        self.report.removed_here.push(known.file);
        self.forget(name)
    }

    fn remove_there(&mut self, name: &str, fetch: &mut Vec<String>) -> Result<()> {
        let known = self.state.items[name].clone();
        // In a collection that can only be read, the file comes back.
        if self.collection.read_only || known.etag.is_empty() {
            fetch.push(name.to_owned());
            return Ok(());
        }
        match self.client.remove(self.collection, name, &known.etag) {
            Ok(()) | Err(Error::NotFound) => {
                self.report.removed_there.push(known.file);
                self.forget(name)
            }
            // Changed there in the meantime: the change wins.
            Err(Error::ChangedOnServer) => {
                fetch.push(name.to_owned());
                Ok(())
            }
            Err(e) => self.one_item(known.file, e, false),
        }
    }

    fn forget(&mut self, name: &str) -> Result<()> {
        self.state.items.remove(name);
        self.done()
    }

    fn problem(&mut self, file: String, reason: ProblemReason, about_a_change_there: bool) {
        self.all_done &= !about_a_change_there;
        self.report.problems.push(Problem { file, reason });
    }

    fn done(&mut self) -> Result<()> {
        self.unsaved += 1;
        if self.unsaved >= SAVE_EVERY {
            self.unsaved = 0;
            self.state.save()?;
        }
        Ok(())
    }

    /// Whether this is a complete item, not half a file or an error page.
    fn whole(&self, data: &[u8]) -> bool {
        let what = match self.collection.collection_type {
            CollectionType::Calendar => "VCALENDAR",
            CollectionType::AddressBook => "VCARD",
        };
        let Ok(text) = std::str::from_utf8(data) else { return false };
        let text = text.trim_start_matches('\u{feff}').trim();
        let line = |line: Option<&str>, word: &str| line.is_some_and(|l| l.trim().eq_ignore_ascii_case(&format!("{word}:{what}")));
        data.len() <= self.client.options().max_item && line(text.lines().next(), "BEGIN") && line(text.lines().last(), "END")
    }

    /// A file name made from the server's name for an item: letters, digits,
    /// `-`, `_` and `.` only, not hidden, not long, and not taken.
    fn file_name(&self, name: &str) -> String {
        let extension = self.extension();
        let stem = match name.rsplit_once('.') {
            Some((stem, end)) if end.eq_ignore_ascii_case(extension) => stem,
            _ => name,
        };
        let safe: String = stem.chars().map(|c| if c.is_ascii_alphanumeric() || "-_.".contains(c) { c } else { '_' }).take(100).collect();
        let safe = safe.trim_start_matches('.');
        // A file with this very name that the state does not know is most
        // likely this item, from a lost state file: `keep` compares the
        // two. Names are compared without case, for folders copied to other
        // systems.
        let free = |file: &str| !self.state.items.values().any(|k| k.file.eq_ignore_ascii_case(file)) && !self.folder.join(file).is_symlink();
        let plain = format!("{safe}.{extension}");
        if safe == stem && !safe.is_empty() && free(&plain) {
            return plain;
        }
        let long = &hex(&hash(name.as_bytes()))[..12];
        let numbered = (1..).map(|n| format!("{safe}-{long}-{n}.{extension}"));
        std::iter::once(format!("{safe}-{long}.{extension}")).chain(numbered).find(|f| free(f)).expect("some number is free")
    }
}

impl State {
    /// Without `url`, the state of whichever collection it is.
    fn load(path: &Path, url: Option<&str>) -> Result<Self> {
        const BROKEN: Error = Error::State("it is damaged");
        let mut state = Self { path: path.to_owned(), url: url.unwrap_or_default().to_owned(), token: None, items: BTreeMap::new(), last_success: None, last_error: None, question: None };
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(state),
            Err(e) => return Err(e.into()),
        };
        let json: Value = serde_json::from_slice(&bytes).map_err(|_| BROKEN)?;
        if json["version"] != 1 {
            return Err(Error::State("it is from another version"));
        }
        let its = json["collection"].as_str().ok_or(BROKEN)?;
        if url.is_some_and(|url| url != its) {
            return Err(Error::State("it belongs to another collection"));
        }
        state.url = its.to_owned();
        state.last_success = json["last_success"].as_u64();
        state.last_error = json["last_error"]["code"].as_str().map(str::to_owned).zip(json["last_error"]["at"].as_u64());
        let count = |key: &str| json["question"][key].as_u64().and_then(|n| usize::try_from(n).ok());
        let side = match json["question"]["side"].as_str() {
            Some("server") => Some(Side::Server),
            Some("this-computer") => Some(Side::ThisComputer),
            _ => None,
        };
        if let (Some(side), Some(removed), Some(total)) = (side, count("removed"), count("total")) {
            state.question = Some(Question { side, removed, total });
        }
        state.token = json["token"].as_str().map(str::to_owned);
        for (name, item) in json["items"].as_object().ok_or(BROKEN)? {
            let text = |key: &str| item[key].as_str().map(str::to_owned).ok_or(BROKEN);
            let file = text("file")?;
            // The state decides which files are replaced and removed.
            if file.contains('/') || file.starts_with('.') || file.is_empty() {
                return Err(BROKEN);
            }
            let hash = unhex(&text("sha256")?).ok_or(BROKEN)?;
            state.items.insert(name.clone(), Known { file, etag: text("etag")?, hash });
        }
        Ok(state)
    }

    fn save(&self) -> Result<()> {
        let items: serde_json::Map<String, Value> = self.items.iter().map(|(name, k)| (name.clone(), json!({ "file": k.file, "etag": k.etag, "sha256": hex(&k.hash) }))).collect();
        let error = self.last_error.as_ref().map(|(code, at)| json!({ "code": code, "at": at }));
        let question = self.question.map(|q| json!({ "side": if q.side == Side::Server { "server" } else { "this-computer" }, "removed": q.removed, "total": q.total }));
        let json = json!({ "version": 1, "collection": self.url, "token": self.token, "last_success": self.last_success, "last_error": error, "question": question, "items": items });
        write_file(&self.path, json.to_string().as_bytes())
    }
}

/// Writes beside the file and renames, so that no reader ever sees half of
/// it. Readable by the person only: these are their contacts and plans.
fn write_file(path: &Path, data: &[u8]) -> Result<()> {
    let name = path.file_name().and_then(|n| n.to_str()).ok_or(Error::Disk(std::io::ErrorKind::InvalidInput))?;
    let temporary = path.with_file_name(format!(".{name}.{}.new", std::process::id()));
    // Left over from a crash, or a trap: never written through.
    match fs::remove_file(&temporary) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let written = (|| {
        let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temporary)?;
        file.write_all(data)?;
        file.sync_all()?;
        fs::rename(&temporary, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    Ok(written?)
}

fn hash(data: &[u8]) -> Hash {
    Sha256::digest(data).into()
}

fn hex(hash: &Hash) -> String {
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Option<Hash> {
    crate::error::Fingerprint::parse(text).map(|f| f.0)
}

#[cfg(test)]
mod tests {
    use super::with_uid;

    #[test]
    fn another_uid_everywhere() {
        let item = b"BEGIN:VCALENDAR\r\nUID:long\r\n er\r\nSUMMARY:UID:x\r\n folded\r\nUID;X=1:long\r\n\ter\r\nEND:VCALENDAR\r\n";
        let new = "BEGIN:VCALENDAR\r\nUID:n\r\nSUMMARY:UID:x\r\n folded\r\nUID:n\r\nEND:VCALENDAR\r\n";
        assert_eq!(String::from_utf8(with_uid(item, "n")).unwrap(), new);
    }
}
