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
//! - Before many items would be removed: nothing is done, and the caller
//!   asks the person.
//!
//! Work that touches the person's files goes through [`crate::files`].

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::address::usable_name;
use crate::dav::{Changes, Client, Collection, CollectionType, Item};
use crate::error::{Error, Fingerprint, Result, Side};
use crate::files::{Fill, Hash, Look, Place, Put, Taken, beside, hash, hex, private_folder, replace_own, sync_folder_entry};

/// The state is saved after this many items, so that a sync cut short does
/// not start from nothing.
const SAVE_EVERY: usize = 50;
/// Removals are counted together for this long, so that many small runs
/// cannot do what one large run would have to ask for.
const WINDOW: u64 = 24 * 60 * 60;
/// This many removals within the window always need a question.
const MANY: usize = 50;
/// Problems kept in the state for `status`.
const MAX_PROBLEMS: usize = 100;

/// An answer to [`Error::ManyRemovals`]. It is remembered until the sync it
/// was meant for is complete; when both sides have a question, they are
/// asked and answered one after the other.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Removals {
    /// Nothing to answer. If there is a question, the sync stops with
    /// [`Error::ManyRemovals`] before anything is done.
    #[default]
    Ask,
    /// The person agreed that this many are removed on this side. If it
    /// would be more by now, the question comes again.
    Agreed { side: Side, count: usize },
    /// Remove nothing on this side: put the items back on the other, where
    /// they are gone.
    Restore { side: Side },
}

/// What a program can show about a collection without asking the server.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    pub items: usize,
    /// When a sync last came to its end. Look at `problems` as well: single
    /// items may have been left out.
    pub last_success: Option<SystemTime>,
    /// Why the last sync failed; `None` when it came to its end.
    pub last_error: Option<LastError>,
    /// The question that waits for an answer; see [`Removals`].
    pub question: Option<Question>,
    /// Items the last sync left out, a hundred at most.
    pub problems: Vec<StoredProblem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastError {
    /// [`Error::code`]
    pub code: String,
    pub at: SystemTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredProblem {
    pub file: String,
    /// [`ProblemReason::code`]
    pub code: String,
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
    /// This computer's version replaces the server's at the next sync. If
    /// the file in the folder was edited since, that edit becomes a conflict
    /// of its own.
    Mine,
    /// The version in the folder stays; the copy is removed.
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
    /// Empty when it is about an item without a usable name.
    pub file: String,
    pub reason: ProblemReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProblemReason {
    /// Changed here, but the collection can only be read.
    ReadOnly,
    /// Not a complete calendar entry or contact.
    NotAnItem,
    /// Larger than `Options::max_item`.
    TooLarge,
    /// A folder, a link or something else has the item's name.
    NotAFile,
    /// The name cannot be used.
    UnusableName,
    /// The file changed while the sync ran.
    ChangedMeanwhile,
    /// The server has the item in its list but does not give it out.
    NotDelivered,
    /// The file could not be read or written.
    Disk(ErrorKind),
    /// The server did not take or give the item.
    Server(Error),
}

impl ProblemReason {
    /// A short word that stays the same between versions; see
    /// [`Error::code`].
    pub fn code(&self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::NotAnItem => "not-an-item",
            Self::TooLarge => "too-large",
            Self::NotAFile => "not-a-file",
            Self::UnusableName => "unusable-name",
            Self::ChangedMeanwhile => "changed-meanwhile",
            Self::NotDelivered => "not-delivered",
            Self::Disk(_) => "disk",
            Self::Server(e) => e.code(),
        }
    }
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

/// What is remembered about removals on one side.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Removed {
    since: u64,
    /// Items at the start of the window.
    of: usize,
    count: usize,
    answer: Option<Answer>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    Agreed(usize),
    Restore,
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
    problems: Vec<StoredProblem>,
    here: Removed,
    server: Removed,
}

/// Syncs `folder` with `collection` once. The state goes to `state`, a file
/// of this collection's own outside the folder; copies from conflicts go to
/// a folder beside it, with `.conflicts` added to its name.
///
/// An error stops the sync part way. Nothing is lost then, and the next run
/// goes on from there.
pub fn sync_folder(client: &Client, collection: &Collection, folder: &Path, state: &Path, removals: Removals) -> Result<Report> {
    let _lock = lock(state)?;
    // Left from a `stop_syncing` cut short: this is a new start.
    remove_own(&beside(state, "stopping"))?;
    let place = Place::new(folder, beside(state, "conflicts"), client.options().max_item);
    let state = State::load(state, Some(&collection.url))?;
    let mut run = Run { client, collection, place, state, report: Report::default(), all_done: true, unsaved: 0, unknown: BTreeMap::new(), no_room: false };
    let result = run.go(removals);
    let now = seconds();
    run.state.problems = run.report.problems.iter().take(MAX_PROBLEMS).map(|p| StoredProblem { file: p.file.clone(), code: p.reason.code().to_owned() }).collect();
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
    let saved = run.save();
    result.and(saved).map(|()| run.report)
}

/// What is known about a collection from its state file. The server is not
/// asked, and a sync may be running.
pub fn status(state: &Path) -> Result<Status> {
    let state = State::load(state, None)?;
    let time = |s: u64| UNIX_EPOCH.checked_add(Duration::from_secs(s)).unwrap_or(UNIX_EPOCH);
    Ok(Status {
        items: state.items.len(),
        last_success: state.last_success.map(time),
        last_error: state.last_error.map(|(code, at)| LastError { code, at: time(at) }),
        question: state.question,
        problems: state.problems,
    })
}

/// The conflicts that are not settled yet.
pub fn conflicts(state: &Path) -> Result<Vec<Conflict>> {
    let mut found = Vec::new();
    for (_, group) in entries(&beside(state, "conflicts"))? {
        if group.is_dir() {
            for (file, copy) in entries(&group)? {
                if !file.starts_with('.') {
                    found.push(Conflict { file, copy });
                }
            }
        }
    }
    found.sort_by(|a, b| (&a.file, &a.copy).cmp(&(&b.file, &b.copy)));
    Ok(found)
}

fn entries(folder: &Path) -> Result<Vec<(String, PathBuf)>> {
    match fs::read_dir(folder) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
        Ok(entries) => Ok(entries.collect::<std::io::Result<Vec<_>>>()?.into_iter().filter_map(|e| Some((e.file_name().into_string().ok()?, e.path()))).collect()),
    }
}

/// Settles one conflict in the folder. The next sync tells the server.
pub fn settle(folder: &Path, state: &Path, conflict: &Conflict, how: Settle) -> Result<()> {
    let _lock = lock(state)?;
    // Only a conflict that is really there, so that no other path is used.
    if !conflicts(state)?.contains(conflict) {
        return Err(Error::Disk(ErrorKind::NotFound));
    }
    let place = Place::new(folder, beside(state, "conflicts"), 0);
    let done = match how {
        Settle::Theirs => Put::Done,
        Settle::Mine => {
            // What the last sync left there is on the server.
            let known: Vec<Hash> = State::load(state, None)?.items.values().filter(|k| k.file == conflict.file).map(|k| k.hash).collect();
            place.put(&conflict.file, Fill::File(&conflict.copy), &known)?
        }
        Settle::Both => {
            let data = fs::read(&conflict.copy)?;
            // Servers refuse two items with one identity.
            let id = &hex(&hash(&[data.as_slice(), conflict.copy.as_os_str().as_encoded_bytes()].concat()))[..32];
            let extension = Path::new(&conflict.file).extension().and_then(|e| e.to_str()).unwrap_or("ics");
            place.put(&format!("{id}.{extension}"), Fill::Bytes(&with_uid(&data, id)), &[])?
        }
    };
    if matches!(done, Put::NotAFile) {
        return Err(Error::Disk(ErrorKind::AlreadyExists));
    }
    place.settle_down()?;
    fs::remove_file(&conflict.copy)?;
    if let Some(group) = conflict.copy.parent() {
        let _ = fs::remove_dir(group);
    }
    Ok(())
}

/// Takes a collection out of sync. The server keeps everything. With
/// `keep_files` the folder stays as it is. Without, the files are removed,
/// except those the server does not have like this: edited, never sent, or
/// not readable. Their names are returned. Copies of open conflicts stay in
/// any case.
///
/// From the first moment on, a later sync starts anew and does not take
/// files removed here for removed items, even if this is cut short.
pub fn stop_syncing(folder: &Path, state: &Path, keep_files: bool) -> Result<Vec<String>> {
    let _lock = lock(state)?;
    let stopping = beside(state, "stopping");
    match fs::rename(state, &stopping) {
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        other => {
            other?;
            sync_folder_entry(state.parent().unwrap_or(Path::new(".")))?;
        }
    }
    let place = Place::new(folder, beside(state, "conflicts"), 0);
    let mut left = BTreeSet::new();
    // A damaged state names no files: then all of them stay.
    let known = State::load(&stopping, None).map(|s| s.items).unwrap_or_default();
    let extensions: HashSet<String> = known.values().filter_map(|k| Some(Path::new(&k.file).extension()?.to_str()?.to_owned())).chain(["ics".into(), "vcf".into()]).collect();
    if !keep_files {
        let _ = place.recover(&known.values().map(|k| k.hash).collect(), "ics");
        for known in known.values() {
            if !matches!(place.take_away(&known.file, &known.hash), Ok(Taken::Done)) {
                left.insert(known.file.clone());
            }
        }
        for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let ours = Path::new(&name).extension().and_then(|e| e.to_str()).is_some_and(|e| extensions.iter().any(|x| x.eq_ignore_ascii_case(e)));
            if ours && !name.starts_with('.') {
                left.insert(name);
            }
        }
        place.unmark();
    }
    let _ = fs::remove_dir(&place.conflicts);
    remove_own(&stopping)?;
    Ok(left.into_iter().collect())
}

fn remove_own(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// One sync, or one change to the state, at a time. The empty lock file
/// stays: removing it would let two programs hold "the" lock.
fn lock(state: &Path) -> Result<File> {
    private_folder(state.parent().ok_or(Error::State("it has no folder"))?)?;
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
/// that start with a blank; they go with it. Every other byte stays.
fn with_uid(data: &[u8], uid: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut in_uid = false;
    for line in data.split_inclusive(|b| *b == b'\n') {
        if in_uid && matches!(line.first(), Some(b' ' | b'\t')) {
            continue;
        }
        in_uid = line.len() > 3 && line[..3].eq_ignore_ascii_case(b"UID") && matches!(line[3], b':' | b';');
        if in_uid {
            out.extend_from_slice(format!("UID:{uid}\r\n").as_bytes());
        } else {
            out.extend_from_slice(line);
        }
    }
    out
}

/// What happened to an item on the server since the last time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum There {
    Same,
    Changed,
    Gone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Here {
    Same,
    Changed,
    Gone,
    /// Something is there that cannot be read. It is neither changed nor
    /// gone: nothing may be done on either side.
    Blocked(ProblemReason),
}

struct Step {
    name: String,
    there: There,
    here: Here,
}

struct Listing {
    there: BTreeMap<String, There>,
    token: Option<String>,
    skipped: usize,
    /// The server named what is gone, and did not just leave it out.
    named: bool,
}

struct Run<'a> {
    client: &'a Client,
    collection: &'a Collection,
    place: Place,
    state: State,
    report: Report,
    /// Whether every change on the server was dealt with. Only then may the
    /// new token be kept: otherwise the server would not mention the rest
    /// again.
    all_done: bool,
    unsaved: usize,
    /// Files the state does not know, by the names they have or would get
    /// on the server.
    unknown: BTreeMap<String, String>,
    /// The server is full. Everything but sending goes on.
    no_room: bool,
}

impl Run<'_> {
    fn go(&mut self, removals: Removals) -> Result<()> {
        self.place.recover(&self.state.items.values().map(|k| k.hash).collect(), self.extension())?;
        match removals {
            Removals::Ask => {}
            Removals::Agreed { side, count } => self.state.removed(side).answer = Some(Answer::Agreed(count)),
            Removals::Restore { side } => self.state.removed(side).answer = Some(Answer::Restore),
        }
        let files = self.scan()?;
        let Listing { mut there, token, skipped, named } = self.changes_there()?;

        let mut plan: Vec<Step> = Vec::new();
        for (name, known) in &self.state.items {
            let here = match files.get(&known.file) {
                None => Here::Gone,
                Some(Ok(hash)) if *hash == known.hash => Here::Same,
                Some(Ok(_)) => Here::Changed,
                Some(Err(reason)) => Here::Blocked(reason.clone()),
            };
            let there = there.remove(name).unwrap_or(There::Same);
            if there != There::Same || here != Here::Same {
                plan.push(Step { name: name.clone(), there, here });
            }
        }
        self.question(&plan, named)?;
        self.place.mark()?;
        let restore_there = self.state.here.answer == Some(Answer::Restore);
        let restore_here = self.state.server.answer == Some(Answer::Restore);

        let mapped: HashSet<&String> = self.state.items.values().map(|k| &k.file).collect();
        for (file, content) in files.iter().filter(|(f, _)| !mapped.contains(f)) {
            if content.is_ok() {
                let [first, second] = server_names(file, self.extension());
                self.unknown.entry(second).or_insert_with(|| file.clone());
                self.unknown.insert(first, file.clone());
            }
        }
        if skipped > 0 {
            self.report.problems.push(Problem { file: String::new(), reason: ProblemReason::UnusableName });
        }

        // Others' changes first: they arrive even when sending fails.
        let mut fetch: Vec<String> = there.into_iter().filter(|(_, t)| *t == There::Changed).map(|(name, _)| name).collect();
        let mut rest = Vec::new();
        for Step { name, there, here } in plan {
            match (there, here) {
                (_, Here::Blocked(reason)) => {
                    let file = self.state.items[&name].file.clone();
                    self.problem(file, reason, there != There::Same);
                }
                (There::Changed, _) => fetch.push(name),
                (There::Same, Here::Gone) if restore_here => fetch.push(name),
                (there, here) => rest.push((name, there, here)),
            }
        }
        self.receive(&fetch)?;

        let mut again = Vec::new();
        for (name, there, here) in rest {
            match (there, here) {
                (There::Gone, Here::Same) if restore_there => self.send(&name, true, &mut again)?,
                (There::Gone, Here::Same) => self.remove_here(&name)?,
                (There::Gone, Here::Gone) => self.forget(&name)?,
                (There::Same, Here::Gone) => self.remove_there(&name, &mut again)?,
                (There::Same, Here::Changed) => self.send(&name, false, &mut again)?,
                (There::Gone, Here::Changed) => self.send(&name, true, &mut again)?,
                (There::Changed, _) | (There::Same, Here::Same) | (_, Here::Blocked(_)) => {}
            }
        }
        for (file, content) in &files {
            if self.state.items.values().any(|k| k.file == *file) {
                continue;
            }
            match content {
                Ok(_) => self.send_new(file, &mut again)?,
                // Links and folders the state never knew are not ours.
                Err(ProblemReason::NotAFile) => {}
                Err(reason) => self.problem(file.clone(), reason.clone(), false),
            }
        }
        self.receive(&again)?;
        if self.all_done {
            self.state.token = token;
        }
        if self.no_room {
            return Err(Error::ServerFull);
        }
        for side in [Side::ThisComputer, Side::Server] {
            let removed = self.state.removed(side);
            if removed.answer.take().is_some() {
                // The person has seen these; count anew from here.
                *removed = Removed::default();
            }
        }
        Ok(())
    }

    /// The items' files in the folder with their contents' hashes, or why
    /// they cannot be read. Hidden and other files are left alone.
    fn scan(&mut self) -> Result<BTreeMap<String, std::result::Result<Hash, ProblemReason>>> {
        let mut files = BTreeMap::new();
        let entries = match fs::read_dir(&self.place.folder) {
            // The question before removing anything deals with this.
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(files),
            other => other?,
        };
        for entry in entries {
            self.client.options().cancel.check()?;
            let name = entry?.file_name();
            let ours = Path::new(&name).extension().is_some_and(|e| e.eq_ignore_ascii_case(self.extension()));
            if !ours || name.as_encoded_bytes().starts_with(b".") {
                continue;
            }
            let name = match name.into_string() {
                Ok(name) => name,
                Err(name) => {
                    self.problem(name.to_string_lossy().into_owned(), ProblemReason::UnusableName, false);
                    continue;
                }
            };
            let content = match self.place.look(&name) {
                Ok(Look::Missing) => continue,
                Ok(Look::File { hash, .. }) => Ok(hash),
                Ok(Look::NotAFile) => Err(ProblemReason::NotAFile),
                Err(e) => Err(ProblemReason::Disk(e.kind())),
            };
            files.insert(name, content);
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

    fn changes_there(&self) -> Result<Listing> {
        let known = &self.state.items;
        let differs = |name: &str, etag: &Option<String>| known.get(name).is_none_or(|k| k.etag.is_empty() || Some(&k.etag) != etag.as_ref());
        let (mut listed, mut gone, token, skipped, named) = match self.client.changes(self.collection, self.state.token.as_deref())? {
            Changes::Since { changed, removed, token, skipped } => {
                // Nextcloud also names copies in its trash.
                let gone: Vec<String> = removed.into_iter().filter(|r| known.contains_key(r)).collect();
                (changed, gone, Some(token), skipped, true)
            }
            Changes::Everything { items, token, skipped } => {
                let listed: HashSet<&String> = items.iter().map(|i| &i.name).collect();
                let gone = known.keys().filter(|k| !listed.contains(k)).cloned().collect();
                (items, gone, token, skipped, false)
            }
        };
        // Never take a list's word for it that something is gone.
        let alive = self.client.still_there(self.collection, &gone)?;
        let alive_names: HashSet<&String> = alive.iter().map(|a| &a.name).collect();
        gone.retain(|g| !alive_names.contains(g));
        listed.extend(alive);
        let mut there: BTreeMap<String, There> = gone.into_iter().map(|g| (g, There::Gone)).collect();
        for item in listed {
            if differs(&item.name, &item.etag) {
                there.insert(item.name, There::Changed);
            }
        }
        Ok(Listing { there, token, skipped, named })
    }

    /// Stops before an unusual share of the items on one side would go.
    fn question(&mut self, plan: &[Step], named: bool) -> Result<()> {
        let total = self.state.items.len();
        let marked = self.place.is_marked();
        let now = seconds();
        for side in [Side::ThisComputer, Side::Server] {
            // `missing` is all that the other side lacks, also where a
            // change will bring it back: that is what looks unusual.
            let (missing, removed) = match side {
                Side::ThisComputer => (plan.iter().filter(|s| s.there == There::Gone).count(), plan.iter().filter(|s| s.there == There::Gone && s.here == Here::Same).count()),
                Side::Server => (plan.iter().filter(|s| s.here == Here::Gone).count(), plan.iter().filter(|s| s.there == There::Same && s.here == Here::Gone).count()),
            };
            let past = self.state.removed(side);
            if now < past.since || now - past.since > WINDOW {
                *past = Removed { since: now, of: total, count: 0, answer: past.answer };
            }
            past.of = past.of.max(total);
            if removed == 0 || (side == Side::Server && self.collection.read_only) {
                past.answer = None;
                continue;
            }
            match past.answer {
                Some(Answer::Restore) => continue,
                Some(Answer::Agreed(count)) if removed <= count => continue,
                _ => past.answer = None,
            }
            // A single item may go without a question, unless there is a
            // sign that the whole place is missing.
            let doubtful = match side {
                Side::ThisComputer => !named,
                Side::Server => !marked,
            };
            let all = missing == total && (total > 1 || doubtful);
            let together = past.count + missing;
            let share = together >= 5 && together * 4 > past.of || together >= 3 && together * 2 > past.of;
            if all || share || together >= MANY || side == Side::Server && !marked {
                return Err(Error::ManyRemovals { side, removed, total });
            }
        }
        Ok(())
    }

    fn receive(&mut self, names: &[String]) -> Result<()> {
        for part in names.chunks(SAVE_EVERY) {
            match self.client.read(self.collection, part) {
                Ok(items) => self.take(part, items)?,
                Err(e) if !about_one_item(&e) => return Err(e),
                // One item spoils the answer: ask for each by itself.
                Err(_) => {
                    let mut failed = 0;
                    let mut last = None;
                    for name in part {
                        match self.client.read(self.collection, std::slice::from_ref(name)) {
                            Ok(items) => self.take(std::slice::from_ref(name), items)?,
                            Err(e) if about_one_item(&e) => {
                                let file = self.file_for(name);
                                self.problem(file, server_problem(&e), true);
                                failed += 1;
                                last = Some(e);
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    // Not one of many: that is not about the items.
                    if let Some(e) = last.filter(|e| failed == part.len() && failed >= 10 && *e != Error::TooLarge) {
                        return Err(e);
                    }
                }
            }
        }
        Ok(())
    }

    fn take(&mut self, names: &[String], mut items: Vec<Item>) -> Result<()> {
        for name in names {
            match items.iter().position(|i| i.name == *name) {
                Some(at) => self.keep(items.swap_remove(at))?,
                None => {
                    // Listed or known, but not given out. Whether it is
                    // still there, only a whole list can tell.
                    self.state.token = None;
                    let file = self.file_for(name);
                    self.problem(file, ProblemReason::NotDelivered, true);
                }
            }
        }
        Ok(())
    }

    fn file_for(&self, name: &str) -> String {
        self.state.items.get(name).map_or_else(|| self.file_name(name), |k| k.file.clone())
    }

    /// Puts the server's version into the folder.
    fn keep(&mut self, item: Item) -> Result<()> {
        let file = self.file_for(&item.name);
        if let Some(reason) = self.fault(Some(&item.data)) {
            self.problem(file, reason, true);
            return Ok(());
        }
        let new = hash(&item.data);
        let put = match self.place.look(&file) {
            Ok(Look::File { hash, .. }) if hash == new => None,
            Ok(_) => {
                let known: Vec<Hash> = self.state.items.get(&item.name).map(|k| k.hash).into_iter().collect();
                match self.place.put(&file, Fill::Bytes(&item.data), &known) {
                    Ok(put) => Some(put),
                    Err(e) => return self.disk_problem(file, e, true),
                }
            }
            Err(e) => return self.disk_problem(file, e, true),
        };
        match put {
            None => {}
            Some(Put::Done) => self.report.received.push(file.clone()),
            Some(Put::Kept(copy)) => {
                self.report.received.push(file.clone());
                self.report.conflicts.push(Conflict { file: file.clone(), copy });
            }
            Some(Put::NotAFile) => {
                self.problem(file, ProblemReason::NotAFile, true);
                return Ok(());
            }
        }
        self.state.items.insert(item.name, Known { file, etag: item.etag.unwrap_or_default(), hash: new });
        self.done()
    }

    /// Sends a known file. `anew`: the item is no longer on the server.
    fn send(&mut self, name: &str, anew: bool, again: &mut Vec<String>) -> Result<()> {
        let known = self.state.items[name].clone();
        if !anew && known.etag.is_empty() && !self.collection.read_only {
            // Which version this edit was made from is not certain.
            again.push(name.to_owned());
            return Ok(());
        }
        let Some((data, hash)) = self.sendable(&known.file)? else {
            self.all_done &= !anew;
            return Ok(());
        };
        let result = match anew {
            true => self.client.create(self.collection, name, &data),
            false => self.client.update(self.collection, name, &known.etag, &data),
        };
        self.sent(name, known.file, hash, result, anew, again)
    }

    fn send_new(&mut self, file: &str, again: &mut Vec<String>) -> Result<()> {
        // A name of the file's own that is always the same, so that a run
        // cut short after sending finds the item again. The first may be
        // taken by an item that has another file here.
        let names = server_names(file, self.extension());
        let Some(name) = names.into_iter().find(|n| !self.state.items.contains_key(n)) else {
            self.problem(file.to_owned(), ProblemReason::UnusableName, false);
            return Ok(());
        };
        let Some((data, hash)) = self.sendable(file)? else { return Ok(()) };
        // If it is taken on the server, its item belongs to this file.
        self.unknown.insert(name.clone(), file.to_owned());
        let result = self.client.create(self.collection, &name, &data);
        self.sent(&name, file.to_owned(), hash, result, false, again)
    }

    fn sent(&mut self, name: &str, file: String, hash: Hash, result: Result<Option<String>>, anew: bool, again: &mut Vec<String>) -> Result<()> {
        match result {
            Ok(etag) => {
                if etag.is_none() {
                    // The server changed it while saving: take its version.
                    again.push(name.to_owned());
                }
                self.state.items.insert(name.to_owned(), Known { file: file.clone(), etag: etag.unwrap_or_default(), hash });
                self.report.sent.push(file);
                self.done()
            }
            // Someone was faster: this is a change on both sides now.
            Err(Error::ChangedOnServer) => {
                again.push(name.to_owned());
                Ok(())
            }
            Err(Error::ServerFull) => {
                self.no_room = true;
                self.problem(file, ProblemReason::Server(Error::ServerFull), anew);
                Ok(())
            }
            Err(e) if about_one_item(&e) => {
                self.problem(file, server_problem(&e), anew);
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// The contents of a file that may be sent, or nothing after noting why
    /// not.
    fn sendable(&mut self, file: &str) -> Result<Option<(Vec<u8>, Hash)>> {
        let reason = if self.collection.read_only {
            ProblemReason::ReadOnly
        } else if self.no_room {
            ProblemReason::Server(Error::ServerFull)
        } else {
            match self.place.look(file) {
                Ok(Look::File { hash, data }) => match (self.fault(data.as_deref()), data) {
                    (None, Some(data)) => return Ok(Some((data, hash))),
                    (reason, _) => reason.unwrap_or(ProblemReason::TooLarge),
                },
                Ok(Look::Missing) => ProblemReason::ChangedMeanwhile,
                Ok(Look::NotAFile) => ProblemReason::NotAFile,
                Err(e) => ProblemReason::Disk(e.kind()),
            }
        };
        self.problem(file.to_owned(), reason, false);
        Ok(None)
    }

    fn remove_here(&mut self, name: &str) -> Result<()> {
        let known = self.state.items[name].clone();
        match self.place.take_away(&known.file, &known.hash) {
            Ok(Taken::Done) => {
                self.state.here.count += 1;
                self.report.removed_here.push(known.file);
                self.forget(name)
            }
            // Edited since the scan: the edit wins, at the next run.
            Ok(Taken::Edited) => {
                self.problem(known.file, ProblemReason::ChangedMeanwhile, true);
                Ok(())
            }
            Ok(Taken::NotAFile) => {
                self.problem(known.file, ProblemReason::NotAFile, true);
                Ok(())
            }
            Err(e) => self.disk_problem(known.file, e, true),
        }
    }

    fn remove_there(&mut self, name: &str, again: &mut Vec<String>) -> Result<()> {
        let known = self.state.items[name].clone();
        // In a collection that can only be read, the file comes back.
        if self.collection.read_only || known.etag.is_empty() {
            again.push(name.to_owned());
            return Ok(());
        }
        // Many programs save by removing and writing anew.
        if !matches!(self.place.look(&known.file), Ok(Look::Missing)) {
            self.problem(known.file, ProblemReason::ChangedMeanwhile, false);
            return Ok(());
        }
        match self.client.remove(self.collection, name, &known.etag) {
            Ok(()) | Err(Error::NotFound) => {
                self.state.server.count += 1;
                self.report.removed_there.push(known.file);
                self.forget(name)
            }
            // Changed there in the meantime: the change wins.
            Err(Error::ChangedOnServer) => {
                again.push(name.to_owned());
                Ok(())
            }
            Err(e) if about_one_item(&e) => {
                self.problem(known.file, server_problem(&e), false);
                Ok(())
            }
            Err(e) => Err(e),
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

    /// Trouble with one file does not stop the others; a full or read-only
    /// disk does.
    fn disk_problem(&mut self, file: String, e: std::io::Error, about_a_change_there: bool) -> Result<()> {
        if matches!(e.kind(), ErrorKind::StorageFull | ErrorKind::QuotaExceeded | ErrorKind::ReadOnlyFilesystem) {
            return Err(e.into());
        }
        self.problem(file, ProblemReason::Disk(e.kind()), about_a_change_there);
        Ok(())
    }

    fn done(&mut self) -> Result<()> {
        self.unsaved += 1;
        if self.unsaved >= SAVE_EVERY {
            self.unsaved = 0;
            self.save()?;
        }
        Ok(())
    }

    fn save(&self) -> Result<()> {
        self.place.settle_down()?;
        self.state.save()
    }

    /// Why this is not an item to pass on: too large, half a file, an error
    /// page. `None`: it is fine.
    fn fault(&self, data: Option<&[u8]>) -> Option<ProblemReason> {
        let what = match self.collection.collection_type {
            CollectionType::Calendar => "VCALENDAR",
            CollectionType::AddressBook => "VCARD",
        };
        let Some(data) = data.filter(|d| d.len() <= self.client.options().max_item) else { return Some(ProblemReason::TooLarge) };
        let Ok(text) = std::str::from_utf8(data) else { return Some(ProblemReason::NotAnItem) };
        let text = text.trim_start_matches('\u{feff}').trim();
        let line = |line: Option<&str>, word: &str| line.is_some_and(|l| l.trim().eq_ignore_ascii_case(&format!("{word}:{what}")));
        let whole = line(text.lines().next(), "BEGIN") && line(text.lines().last(), "END");
        (!whole).then_some(ProblemReason::NotAnItem)
    }

    /// The file for an item that is new here.
    fn file_name(&self, name: &str) -> String {
        let extension = self.extension();
        let mapped = |file: &str| self.state.items.values().any(|k| k.file.eq_ignore_ascii_case(file));
        let there = |file: &str| self.place.folder.join(file).symlink_metadata().ok().map(|m| m.is_file());
        // A file made here whose item reached the server without this
        // computer learning of it, or from a lost state file. `keep`
        // compares the two.
        if let Some(file) = self.unknown.get(name).filter(|f| !self.state.items.values().any(|k| k.file == **f)) {
            return file.clone();
        }
        let safe = safe(stem(name, extension));
        let marked = |n: usize| {
            let mark = &hex(&hash(name.as_bytes()))[..12];
            if n == 0 { format!("{safe}-{mark}.{extension}") } else { format!("{safe}-{mark}-{n}.{extension}") }
        };
        // Only this very item gets this name, so it is from a lost state.
        if there(&marked(0)) == Some(true) && !mapped(&marked(0)) {
            return marked(0);
        }
        // The same name only for the same name: every other one is marked,
        // so that a lost state finds each file's item again.
        if format!("{safe}.{extension}") == name && !safe.is_empty() && !mapped(name) && there(name).is_none() {
            return name.to_owned();
        }
        (0..).map(marked).find(|f| !mapped(f) && there(f).is_none()).expect("some number is free")
    }
}

/// Trouble that may be about a single item. Some servers fail with 500 over
/// one they dislike; 502 and 504 come from a proxy, and then the server
/// itself is away.
fn about_one_item(e: &Error) -> bool {
    matches!(e, Error::Forbidden | Error::NotFound | Error::TooLarge | Error::Address(_) | Error::BadAnswer(_) | Error::Status(400..=501))
}

fn server_problem(e: &Error) -> ProblemReason {
    if *e == Error::TooLarge { ProblemReason::TooLarge } else { ProblemReason::Server(e.clone()) }
}

fn stem<'a>(name: &'a str, extension: &str) -> &'a str {
    match name.rsplit_once('.') {
        Some((stem, end)) if end.eq_ignore_ascii_case(extension) => stem,
        _ => name,
    }
}

/// Letters, digits, `-`, `_` and `.` only, not hidden, not long.
fn safe(stem: &str) -> String {
    let safe: String = stem.chars().map(|c| if c.is_ascii_alphanumeric() || "-_.".contains(c) { c } else { '_' }).take(100).collect();
    safe.trim_start_matches('.').to_owned()
}

/// The names a file may get on the server: its own, and one for when that
/// is taken or cannot be used. Both depend on the file's name only.
fn server_names(file: &str, extension: &str) -> [String; 2] {
    let other = format!("{}-{}.{extension}", safe(stem(file, extension)), &hex(&hash(format!("here:{file}").as_bytes()))[..16]);
    let own = if usable_name(file) { file.to_owned() } else { other.clone() };
    [own, other]
}

impl State {
    fn removed(&mut self, side: Side) -> &mut Removed {
        match side {
            Side::ThisComputer => &mut self.here,
            Side::Server => &mut self.server,
        }
    }

    /// Without `url`, the state of whichever collection it is.
    fn load(path: &Path, url: Option<&str>) -> Result<Self> {
        const BROKEN: Error = Error::State("it is damaged");
        let mut state = Self {
            path: path.to_owned(),
            url: url.unwrap_or_default().to_owned(),
            token: None,
            items: BTreeMap::new(),
            last_success: None,
            last_error: None,
            question: None,
            problems: Vec::new(),
            here: Removed::default(),
            server: Removed::default(),
        };
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(state),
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
        state.token = json["token"].as_str().map(str::to_owned);
        let text = |v: &Value| v.as_str().map(str::to_owned);
        let count = |v: &Value| v.as_u64().and_then(|n| usize::try_from(n).ok());
        state.last_success = json["last_success"].as_u64();
        state.last_error = text(&json["last_error"]["code"]).zip(json["last_error"]["at"].as_u64());
        let asked = &json["question"];
        let side = match asked["side"].as_str() {
            Some("server") => Some(Side::Server),
            Some("this-computer") => Some(Side::ThisComputer),
            _ => None,
        };
        if let (Some(side), Some(removed), Some(total)) = (side, count(&asked["removed"]), count(&asked["total"])) {
            state.question = Some(Question { side, removed, total });
        }
        for problem in json["problems"].as_array().into_iter().flatten().take(MAX_PROBLEMS) {
            if let (Some(file), Some(code)) = (text(&problem["file"]), text(&problem["code"])) {
                state.problems.push(StoredProblem { file, code });
            }
        }
        for (key, side) in [("removed_here", Side::ThisComputer), ("removed_there", Side::Server)] {
            let past = &json[key];
            let answer = match &past["answer"] {
                Value::String(s) if s == "restore" => Some(Answer::Restore),
                n => count(n).map(Answer::Agreed),
            };
            *state.removed(side) = Removed { since: past["since"].as_u64().unwrap_or(0), of: count(&past["of"]).unwrap_or(0), count: count(&past["count"]).unwrap_or(0), answer };
        }
        let mut files = HashSet::new();
        for (name, item) in json["items"].as_object().ok_or(BROKEN)? {
            let file = text(&item["file"]).ok_or(BROKEN)?;
            // The state decides which files are replaced and removed.
            if file.contains('/') || file.starts_with('.') || file.is_empty() || !files.insert(file.clone()) {
                return Err(BROKEN);
            }
            let hash = text(&item["sha256"]).and_then(|h| Fingerprint::parse(&h)).ok_or(BROKEN)?.0;
            state.items.insert(name.clone(), Known { file, etag: text(&item["etag"]).ok_or(BROKEN)?, hash });
        }
        Ok(state)
    }

    fn save(&self) -> Result<()> {
        let items: serde_json::Map<String, Value> = self.items.iter().map(|(name, k)| (name.clone(), json!({ "file": k.file, "etag": k.etag, "sha256": hex(&k.hash) }))).collect();
        let error = self.last_error.as_ref().map(|(code, at)| json!({ "code": code, "at": at }));
        let question = self.question.map(|q| json!({ "side": if q.side == Side::Server { "server" } else { "this-computer" }, "removed": q.removed, "total": q.total }));
        let problems: Vec<Value> = self.problems.iter().map(|p| json!({ "file": p.file, "code": p.code })).collect();
        let removed = |r: &Removed| {
            let answer = match r.answer {
                None => Value::Null,
                Some(Answer::Restore) => "restore".into(),
                Some(Answer::Agreed(n)) => n.into(),
            };
            json!({ "since": r.since, "of": r.of, "count": r.count, "answer": answer })
        };
        let json = json!({
            "version": 1,
            "collection": self.url,
            "token": self.token,
            "last_success": self.last_success,
            "last_error": error,
            "question": question,
            "problems": problems,
            "removed_here": removed(&self.here),
            "removed_there": removed(&self.server),
            "items": items,
        });
        Ok(replace_own(&self.path, json.to_string().as_bytes())?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn another_uid_everywhere() {
        let item = b"BEGIN:VCALENDAR\r\nUID:long\r\n er\r\nSUMMARY:UID:x \xe9\r\n folded\r\nUID;X=1:long\r\n\ter\r\nEND:VCALENDAR\r\n";
        let new = b"BEGIN:VCALENDAR\r\nUID:n\r\nSUMMARY:UID:x \xe9\r\n folded\r\nUID:n\r\nEND:VCALENDAR\r\n";
        assert_eq!(with_uid(item, "n"), new);
    }

    #[test]
    fn names_for_the_server() {
        assert_eq!(server_names("Team lunch.ics", "ics")[0], "Team lunch.ics");
        let [first, second] = server_names("a\u{1}b.ics", "ics");
        assert!(first == second && usable_name(&first) && first.starts_with("a_b-"));
    }
}
