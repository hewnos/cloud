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
//!   asks the person. What is removed or replaced here is kept for some
//!   weeks.
//! - The folder must be the one from the last time, by its mark. Any other
//!   is never taken for a folder in which things were changed or removed.
//!
//! An item is known by its UID as well as by its name: names differ between
//! servers and folders, and two different items may have the same one.
//!
//! What is decided or not yet certain is noted with each item, not with the
//! run, so that a run cut short or a single failure loses none of it.
//!
//! Work that touches the person's files goes through [`crate::files`].

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use rustix::fs::OFlags;

use crate::address::usable_name;
use crate::dav::{Changes, Client, Collection, CollectionType, Item};
use crate::error::{Error, Fingerprint, Result, Side};
#[cfg(feature = "files")]
use crate::filesync;
use crate::files::{Fill, Hash, Held, Look, Mark, Place, Put, Ready, Taken, beside, hash, hex, is_failing, is_state_of_files, parent, private_folder, removed_at, replace_own, seconds, sync_folder_entry, write_mark};
use crate::shape::Shape;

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

/// Files removed or replaced here stay beside the state for this long.
pub(crate) const KEEP_REMOVED: u64 = 30 * 24 * 60 * 60;
/// An item the server says it takes and never has is sent this often, then
/// once a month: a server that gives items names and UIDs of its own would
/// get one more each time.
const TRIES: u32 = 5;
const MONTH: u64 = 30 * DAY;
/// What the server cannot give out is not replaced or removed there for so
/// long: nobody knows what it is. After that it goes, or a person could never
/// be rid of a broken item.
const WEEK: u64 = 7 * DAY;
const DAY: u64 = 24 * 60 * 60;
/// So many failures in a row are not about single items.
const FAILURES: usize = 10;
/// How often the whole list is read although the server gives changes: some
/// changes are never named, as after a server was restored from a backup.
const WHOLE_LIST: u64 = 7 * 24 * 60 * 60;
/// After so long without a sync, or when time went backward, the clock may
/// have been wrong: what is kept for some weeks is counted from now.
const CLOCK_JUMP: u64 = 14 * DAY;
/// In place of a time: this run found a reason to read the whole list.
const LIST_WANTED: u64 = u64::MAX;

/// The person's answer to a question of an earlier sync. It is noted with
/// each item it is about and needs to be given only once. When both sides
/// have a question, they come one after the other.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Answer {
    /// Nothing to answer. If there is a question, the sync stops with
    /// [`Error::ManyRemovals`] or [`Error::OtherFolder`] before anything is
    /// done.
    #[default]
    None,
    /// To `ManyRemovals`: remove the items the question was about on this
    /// side. It does not cover others that are missing by now.
    Remove { side: Side },
    /// To `ManyRemovals`: remove nothing on this side. The items are put
    /// back on the other, where they are gone, however many runs it takes.
    /// Files that would be replaced go over the server's versions.
    Restore { side: Side },
    /// To `OtherFolder` and `FolderTaken`: sync this folder from now on. Nothing is removed on
    /// either side. Where a file and its item differ, the server's version
    /// stays and the file's is kept as a conflict.
    UseThisFolder,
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
    /// The question that waits for an answer; see [`Answer`]. For
    /// `OtherFolder` look at `last_error`.
    pub question: Option<Question>,
    /// Items the last sync left out, a hundred at most.
    pub problems: Vec<StoredProblem>,
    /// When kept versions last went before their thirty days were over,
    /// because there were too many. For calendars and contacts: of the removed
    /// or of the replaced ones five thousand files, or half a gigabyte, not
    /// counting what was removed within a day. For files: a tenth of the disk,
    /// or because it is nearly full.
    pub copies_dropped: Option<SystemTime>,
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
    ///
    /// One exception: without a UID, and with just these contents in another
    /// item's file here, it is that item, which got a file of its own. Then
    /// the server's version stays beside it, and the copy goes to the
    /// replaced files.
    Mine,
    /// The version in the folder stays; the copy goes to the replaced files.
    Theirs,
    /// The copy becomes an item of its own, or a file with another name.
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
    /// Files and folders that were moved, here or on the server, because
    /// they were on the other side: from where, and to where. Only
    /// [`sync_files`](crate::sync_files) moves.
    pub moved: Vec<(String, String)>,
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
    /// Several contacts or appointments in one file. A server would keep
    /// the first only, so each needs a file of its own.
    SeveralItems,
    /// The server gives no versions of its items, so changing one could
    /// overwrite someone else's change.
    NoVersions,
    /// A folder, a link or something else has the item's name.
    NotAFile,
    /// The name cannot be used.
    UnusableName,
    /// The file changed while the sync ran, or a change was refused because
    /// the item changed on the server. It is sent the next time.
    ChangedMeanwhile,
    /// The server has the item in its list but does not give it out, or said
    /// that it took it and did not keep it.
    NotDelivered,
    /// Another drive is there; it is not synced.
    OtherDrive,
    /// More folders inside each other than this library follows.
    TooDeep,
    /// Encrypted on the person's devices by another program. Only that one
    /// can read it.
    Encrypted,
    /// The folder is gone on one side, but something that is not synced is
    /// still in it on the other.
    NotEmpty,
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
            Self::SeveralItems => "several-items",
            Self::NoVersions => "no-versions",
            Self::NotAFile => "not-a-file",
            Self::UnusableName => "unusable-name",
            Self::ChangedMeanwhile => "changed-meanwhile",
            Self::NotDelivered => "not-delivered",
            Self::OtherDrive => "other-drive",
            Self::TooDeep => "too-deep",
            Self::Encrypted => "encrypted",
            Self::NotEmpty => "not-empty",
            Self::Disk(_) => "disk",
            Self::Server(e) => e.code(),
        }
    }
}

/// What is known about one item from the last time.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Known {
    file: String,
    /// Empty when the server gives none, or gave none when it was sent.
    etag: String,
    hash: Hash,
    uid: Option<String>,
    /// This version was written on this computer.
    mine: bool,
    /// The server was seen to have it, not only said that it took it.
    seen: bool,
    decided: Option<Decided>,
    /// While it is not seen: what the server had before.
    before: Option<Hash>,
    /// How often these contents were sent without being seen there, and when
    /// last.
    tries: u32,
    tried: u64,
}

/// What the person wants for an item that is missing on one side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decided {
    /// Remove it on this side too.
    Remove(Side),
    /// Put it back.
    Restore,
}

/// Removals on one side that nobody was asked about.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Removed {
    since: u64,
    /// Items at the start of the window.
    of: usize,
    count: usize,
}

struct State {
    path: PathBuf,
    url: String,
    token: Option<String>,
    /// By the item's name on the server.
    items: BTreeMap<String, Known>,
    /// The mark of the folder: its number, and how many syncs changed it.
    folder: Option<(String, u64)>,
    /// Seconds since 1970, as all times here.
    last_success: Option<u64>,
    last_whole_list: u64,
    /// Items on the server with a change that could not be dealt with. The
    /// server will not mention them again, so they are looked at each time.
    left: BTreeSet<String>,
    /// The server gives tokens and so can say what was removed.
    names_removals: bool,
    last_error: Option<(String, u64)>,
    /// With the names of the items it is about.
    question: Option<(Question, Vec<String>)>,
    problems: Vec<StoredProblem>,
    here: Removed,
    server: Removed,
    /// Since when the clock has run without a jump, and its last time.
    clock: (u64, u64),
    copies_dropped: Option<u64>,
    /// Items with a change here that the server cannot give out, and since
    /// when. The others are asked for first.
    unread: BTreeMap<String, u64>,
    /// Items whose edits wait because the server may have them under another
    /// name, and since when.
    waits: BTreeMap<String, u64>,
    /// Seconds in which the server was looked at, and when it was last. The
    /// two maps above hold the first of these.
    looking: (u64, u64),
}

/// Syncs `folder` with `collection` once. The state goes to `state`, a file
/// of this collection's own outside the folder; copies from conflicts go to
/// a folder beside it, with `.conflicts` added to its name.
///
/// An error stops the sync part way. Nothing is lost then, and the next run
/// goes on from there.
pub fn sync_folder(client: &Client, collection: &Collection, folder: &Path, state: &Path, answer: Answer) -> Result<Report> {
    let _lock = lock(state)?;
    // Left from a `stop_syncing` cut short: this is a new start.
    remove_own(&beside(state, "stopping"))?;
    let place = Place::new(folder, state, client.options().max_item);
    let mut state = State::load(state, Some(&collection.url))?;
    state.look_at_clock(seconds());
    place.forget_old(KEEP_REMOVED, state.clock.0);
    let files = Names::of(state.items.values().map(|k| k.file.as_str()));
    let mut run = Run { client, collection, place, state, files, report: Report::default(), left: BTreeSet::new(), unsaved: 0, unknown: Unknown::default(), ready: HashMap::new(), mark: None, at_hand: HashMap::new(), theirs: HashMap::new(), unreadable: HashSet::new(), received: 0, counted: false, unread: false, not_asked: HashSet::new(), pending: HashSet::new(), unsure: HashSet::new(), no_room: false, trouble: None, edited: Vec::new(), just_sent: HashSet::new(), not_right: None, on_their_way: HashSet::new() };
    let result = run.go(answer);
    let now = seconds();
    run.state.problems = run.report.problems.iter().take(MAX_PROBLEMS).map(|p| StoredProblem { file: p.file.clone(), code: p.reason.code().to_owned() }).collect();
    // What was done so far is kept, whatever stopped the rest.
    match &result {
        Ok(()) => (run.state.last_success, run.state.last_error, run.state.question) = (Some(now), None, None),
        Err(e) => {
            run.state.last_error = Some((e.code().to_owned(), now));
        }
    }
    if run.place.trim() {
        run.state.copies_dropped = Some(now);
    }
    let saved = run.save();
    // What the folder's disk refused is not in the state, but that it did
    // is said there: `status` is all a program shows.
    if let Err(e) = &saved && let Ok(mut last) = State::load(&run.state.path, Some(&collection.url)) {
        last.last_error = Some((e.code().to_owned(), now));
        let _ = last.save();
    }
    result.and(saved).map(|()| run.report)
}

#[cfg(not(feature = "files"))]
const NO_FILES: Error = Error::State("it is of a folder of files, which this program does not sync");

/// What is known about a collection from its state file. The server is not
/// asked, and a sync may be running.
pub fn status(state: &Path) -> Result<Status> {
    if is_state_of_files(state) {
        #[cfg(not(feature = "files"))]
        return Err(NO_FILES);
        #[cfg(feature = "files")]
        {
            return filesync::status(state);
        }
    }
    let state = State::load(state, None)?;
    let time = |s: u64| UNIX_EPOCH.checked_add(Duration::from_secs(s)).unwrap_or(UNIX_EPOCH);
    Ok(Status {
        items: state.items.len(),
        last_success: state.last_success.map(time),
        last_error: state.last_error.map(|(code, at)| LastError { code, at: time(at) }),
        question: state.question.map(|q| q.0),
        problems: state.problems,
        copies_dropped: state.copies_dropped.map(time),
    })
}

/// The conflicts that are not settled yet.
pub fn conflicts(state: &Path) -> Result<Vec<Conflict>> {
    let mut found = Vec::new();
    for (_, group) in entries(&beside(state, "conflicts"))? {
        found.extend(kept_in(&group, of_files(state))?.into_iter().map(|(file, copy)| Conflict { file, copy }));
    }
    found.sort_by(|a, b| (&a.file, &a.copy).cmp(&(&b.file, &b.copy)));
    Ok(found)
}

/// Whether what is kept beside a state may be from a folder of files. If the
/// state is gone, nobody knows.
fn of_files(state: &Path) -> bool {
    cfg!(feature = "files") && (is_state_of_files(state) || !state.exists())
}

/// What is kept in one group, with its path in the folder it is from.
pub(crate) fn kept_in(group: &Path, of_files: bool) -> Result<Vec<(String, PathBuf)>> {
    let mut found = Vec::new();
    // Beside the groups anybody may have left a file.
    if !group.is_dir() {
        return Ok(found);
    }
    let mut open = vec![(String::new(), group.to_owned())];
    while let Some((path, folder)) = open.pop() {
        for (name, place) in entries(&folder)? {
            let path = format!("{path}{name}");
            // Files of calendars and contacts have no hidden names and lie in no
            // folder of their own. What a file manager leaves is not ours.
            if !of_files && name.starts_with('.') {
                continue;
            }
            match place.symlink_metadata() {
                Ok(m) if m.is_dir() && of_files => open.push((format!("{path}/"), place)),
                // Half a copy, from one that was cut off.
                Ok(m) if m.is_file() && !name.starts_with(".hewn-sync") => found.push((path, place)),
                _ => {}
            }
        }
    }
    Ok(found)
}

/// Removes a kept copy, if it is still there, and the folders that are empty
/// then.
pub(crate) fn drop_copy(copy: &Path, state: &Path) -> Result<()> {
    remove_own(copy)?;
    for folder in copy.ancestors().skip(1).take_while(|f| parent(state) != *f) {
        if fs::remove_dir(folder).is_err() {
            break;
        }
    }
    Ok(())
}

pub(crate) fn entries(folder: &Path) -> Result<Vec<(String, PathBuf)>> {
    match fs::read_dir(folder) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
        Ok(entries) => Ok(entries.collect::<std::io::Result<Vec<_>>>()?.into_iter().filter_map(|e| Some((e.file_name().into_string().ok()?, e.path()))).collect()),
    }
}

/// A file that was removed because its item was gone on the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovedFile {
    pub file: String,
    pub copy: PathBuf,
    pub at: SystemTime,
}

/// The files that syncs removed here in the last thirty days, the latest
/// first.
pub fn removed_files(state: &Path) -> Result<Vec<RemovedFile>> {
    dated(&beside(state, "removed"), of_files(state))
}

/// Earlier versions of files that syncs replaced here in the last thirty
/// days, the latest first. Most were simply out of date; but after the server
/// was restored from a backup, an edit made here may be nowhere else. To
/// bring one back, save its contents in the item's file.
pub fn replaced_files(state: &Path) -> Result<Vec<RemovedFile>> {
    dated(&beside(state, "replaced"), of_files(state))
}

fn dated(base: &Path, of_files: bool) -> Result<Vec<RemovedFile>> {
    let mut found = Vec::new();
    for (name, group) in entries(base)? {
        let Some(at) = removed_at(&name).and_then(|s| UNIX_EPOCH.checked_add(Duration::from_secs(s))) else { continue };
        found.extend(kept_in(&group, of_files)?.into_iter().map(|(file, copy)| RemovedFile { file, copy, at }));
    }
    found.sort_by(|a, b| (b.at, &a.copy).cmp(&(a.at, &b.copy)));
    Ok(found)
}

/// Deletes for good what is kept beside the state: copies of conflicts,
/// removed and replaced files. For when a collection was taken out of sync
/// and the person wants nothing kept.
pub fn delete_copies(state: &Path) -> Result<()> {
    let _lock = lock(state)?;
    for what in ["conflicts", "removed", "replaced"] {
        match fs::remove_dir_all(beside(state, what)) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    Ok(())
}

/// The name itself if it is free, or one with a number.
fn free_name(folder: &Path, file: &str) -> String {
    let path = Path::new(file);
    let part = |p: Option<&std::ffi::OsStr>| p.and_then(|p| p.to_str()).unwrap_or_default().to_owned();
    let (stem, extension) = (safe(&part(path.file_stem())), part(path.extension()));
    let free = |name: &String| folder.join(name).symlink_metadata().is_err_and(|e| e.kind() == ErrorKind::NotFound);
    std::iter::once(file.to_owned()).chain((2..10_000).map(|n| format!("{stem}-{n}.{extension}"))).find(free).unwrap_or_else(|| file.to_owned())
}

/// The UID of an item of either type.
fn uid_of(data: &[u8]) -> Option<String> {
    ["VCALENDAR", "VCARD"].iter().map(|what| Shape::of(data, what)).find(|s| s.whole).and_then(|s| s.uid().map(str::to_owned))
}

/// Puts a removed file back into the folder. The next sync sends it to the
/// server as a new one. If its name is taken by now, it gets another.
pub fn put_back(folder: &Path, state: &Path, removed: &RemovedFile) -> Result<()> {
    let _lock = lock(state)?;
    if !removed_files(state)?.contains(removed) {
        return Err(Error::Disk(ErrorKind::NotFound));
    }
    if is_state_of_files(state) {
        #[cfg(not(feature = "files"))]
        return Err(NO_FILES);
        #[cfg(feature = "files")]
        {
            filesync::put_beside(folder, state, &removed.file, &removed.copy)?;
            return drop_copy(&removed.copy, state);
        }
    }
    let place = Place::new(folder, state, 0);
    if !State::load(state, None)?.is_folder(place.mark().as_ref()) {
        return Err(Error::OtherFolder);
    }
    let name = free_name(folder, &removed.file);
    if matches!(place.put(&name, Fill::File(&removed.copy), &[], false)?, Put::NotAFile) {
        return Err(Error::Disk(ErrorKind::AlreadyExists));
    }
    place.settle_down()?;
    drop_copy(&removed.copy, state)
}

/// Settles one conflict in the folder. The next sync tells the server.
pub fn settle(folder: &Path, state: &Path, conflict: &Conflict, how: Settle) -> Result<()> {
    let _lock = lock(state)?;
    // Only a conflict that is really there, so that no other path is used.
    if !conflicts(state)?.contains(conflict) {
        return Err(Error::Disk(ErrorKind::NotFound));
    }
    if is_state_of_files(state) {
        #[cfg(not(feature = "files"))]
        return Err(NO_FILES);
        #[cfg(feature = "files")]
        {
            match how {
                Settle::Theirs => filesync::set_aside(state, conflict)?,
                Settle::Mine => filesync::put_over(folder, state, conflict)?,
                Settle::Both => filesync::put_beside(folder, state, &conflict.file, &conflict.copy)?,
            }
            return drop_copy(&conflict.copy, state);
        }
    }
    let place = Place::new(folder, state, 8 << 20);
    let known = State::load(state, None)?;
    if how != Settle::Theirs && !known.is_folder(place.mark().as_ref()) {
        return Err(Error::OtherFolder);
    }
    let done = match how {
        // Without a UID the contents say which item it is. If it has another
        // file by now, it is not to be there twice.
        Settle::Mine if is_in_another(&place, conflict)? => {
            place.set_aside(&conflict.copy, &conflict.file)?;
            Put::Done
        }
        Settle::Theirs => {
            place.set_aside(&conflict.copy, &conflict.file)?;
            Put::Done
        }
        Settle::Mine => {
            // The item may have another file by now, and the file another
            // item.
            let uid = uid_of(&fs::read(&conflict.copy)?);
            let same = known.items.values().filter(|k| uid.is_some() && k.uid == uid);
            let file = match same.max_by_key(|k| k.file == conflict.file) {
                Some(item) => file_of(&place, item, uid.as_deref())?,
                None => match place.look(&conflict.file) {
                    // One with a UID and one without are two items as well.
                    Ok(Look::File { .. }) if uid_of(&fs::read(folder.join(&conflict.file))?) != uid => free_name(folder, &conflict.file),
                    _ => conflict.file.clone(),
                },
            };
            // What the last sync left there is no edit.
            let synced: Vec<Hash> = known.items.values().filter(|k| k.file == file && k.seen).map(|k| k.hash).collect();
            place.put(&file, Fill::File(&conflict.copy), &synced, true)?
        }
        Settle::Both => {
            let data = fs::read(&conflict.copy)?;
            // Servers refuse two items with one identity.
            let id = &hex(&hash(&[data.as_slice(), conflict.copy.as_os_str().as_encoded_bytes()].concat()))[..32];
            let extension = Path::new(&conflict.file).extension().and_then(|e| e.to_str()).unwrap_or("ics");
            place.put(&format!("{id}.{extension}"), Fill::Bytes(&with_uid(&data, id)), &[], false)?
        }
    };
    if matches!(done, Put::NotAFile) {
        return Err(Error::Disk(ErrorKind::AlreadyExists));
    }
    place.settle_down()?;
    drop_copy(&conflict.copy, state)
}

/// Whether the copy has no UID and another item's file has just its contents.
/// A file with another ending is no item.
fn is_in_another(place: &Place, conflict: &Conflict) -> Result<bool> {
    let data = fs::read(&conflict.copy)?;
    if uid_of(&data).is_some() {
        return Ok(false);
    }
    let its = hash(&data);
    let ending = |name: &str| Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or_default().to_owned();
    let mut names = entries(&place.folder)?.into_iter().map(|e| e.0).filter(|n| !n.starts_with('.') && *n != conflict.file && ending(n).eq_ignore_ascii_case(&ending(&conflict.file)));
    Ok(names.any(|n| matches!(place.look(&n), Ok(Look::File { hash, .. }) if hash == its)))
}

/// The file an item has now: it may have been renamed since the last sync.
fn file_of(place: &Place, item: &Known, uid: Option<&str>) -> Result<String> {
    let has = |file: &str| matches!(place.look(file), Ok(Look::File { data: Some(data), .. }) if uid_of(&data).as_deref() == uid);
    if has(&item.file) {
        return Ok(item.file.clone());
    }
    let ending = Path::new(&item.file).extension();
    let mut names = entries(&place.folder)?.into_iter().map(|e| e.0).filter(|n| !n.starts_with('.') && Path::new(n).extension() == ending);
    Ok(names.find(|n| has(n)).unwrap_or_else(|| item.file.clone()))
}

/// Takes a collection, or a folder of files, out of sync. The server keeps
/// everything. With
/// `keep_files` the folder stays as it is. Without, the files are moved to
/// the removed files ([`removed_files`]), except those the server does not
/// have like this: edited, never sent, not readable, or gone on the server.
/// Their names are returned, with those of hidden files
/// (`.hewn-sync-….tmp`) that a sync cut short left and that could not be put
/// back. If the folder is not there, that
/// is `OtherFolder`; stop with `keep_files` then.
///
/// Everything kept beside the state stays, and nothing deletes it later:
/// call [`delete_copies`] when the person wants nothing kept.
///
/// From the first moment on, a later sync starts anew and does not take
/// files removed here for removed items, even if this is cut short.
pub fn stop_syncing(folder: &Path, state: &Path, keep_files: bool) -> Result<Vec<String>> {
    let _lock = lock(state)?;
    let stopping = beside(state, "stopping");
    if is_state_of_files(if state.exists() { state } else { &stopping }) {
        #[cfg(not(feature = "files"))]
        return Err(NO_FILES);
        #[cfg(feature = "files")]
        {
            return filesync::stop(folder, state, &stopping, keep_files);
        }
    }
    let place = Place::new(folder, state, 0);
    // With a damaged state no file is taken away, and no mark.
    let before = State::load(if state.exists() { state } else { &stopping }, None).ok();
    let ours = before.as_ref().is_some_and(|k| k.is_folder(place.mark().as_ref()));
    let no_folder_known = before.is_none_or(|k| k.folder.is_none());
    if !keep_files && !ours && !no_folder_known {
        return Err(Error::OtherFolder);
    }
    match fs::rename(state, &stopping) {
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        other => {
            other?;
            sync_folder_entry(parent(state))?;
        }
    }
    let mut left = BTreeSet::new();
    // A damaged state names no files: then all of them stay.
    let (known, asked, unsure) = State::load(&stopping, None).map(|s| (s.items, s.question.map(|q| q.1).unwrap_or_default(), s.left)).unwrap_or_default();
    let extensions: HashSet<String> = known.values().filter_map(|k| Some(Path::new(&k.file).extension()?.to_str()?.to_owned())).chain(["ics".into(), "vcf".into()]).collect();
    // Files on their way stay hidden otherwise. In another folder they are
    // not ours.
    if ours || no_folder_known {
        let _ = place.recover(&known.values().map(|k| (k.file.as_str(), k.hash, k.seen)).collect::<Vec<_>>(), &[]);
    }
    // One that could not be put back.
    left.extend(entries(folder)?.into_iter().map(|e| e.0).filter(|n| n.starts_with(".hewn-sync-") && (ours || no_folder_known)));
    if !keep_files {
        for (name, known) in &known {
            // The server may have lost it.
            let doubtful = !known.seen || known.decided.is_some() || asked.contains(name) || unsure.contains(name);
            if doubtful || !matches!(place.take_away(&known.file, &known.hash), Ok(Taken::Done)) {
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
    }
    place.settle_down()?;
    if ours {
        place.unmark();
    }
    if !keep_files {
        // Goes only when nothing else is in it.
        let _ = fs::remove_dir(folder);
    }
    let _ = fs::remove_dir(&place.conflicts);
    remove_own(&stopping)?;
    Ok(left.into_iter().collect())
}

pub(crate) fn remove_own(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// One sync, or one change to the state, at a time. The empty lock file
/// stays: removing it would let two programs hold "the" lock.
pub(crate) fn lock(state: &Path) -> Result<Held> {
    private_folder(parent(state))?;
    let lock = OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(beside(state, "lock"))?;
    match lock.try_lock() {
        Ok(()) => Ok(Held::new(lock)),
        Err(fs::TryLockError::WouldBlock) => Err(Error::AlreadyRunning),
        Err(fs::TryLockError::Error(e)) => Err(e.into()),
    }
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

/// Whether two versions of an item differ in nothing but the UID.
fn same_but_uid(a: &[u8], b: &[u8]) -> bool {
    let without = |data: &[u8]| hash(&with_uid(data, "").split_inclusive(|b| *b == b'\n').filter(|line| *line != b"UID:\r\n").collect::<Vec<_>>().concat());
    without(a) == without(b)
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

/// A file in the folder.
struct Content {
    hash: Hash,
    /// A complete item, or several. Of files that are new or changed.
    whole: bool,
    /// Of files that are new or changed: more than one for several items.
    uids: BTreeSet<String>,
}

impl Content {
    fn uid(&self) -> Option<&str> {
        self.uids.first().filter(|_| self.uids.len() == 1).map(String::as_str)
    }
}

/// Files the state does not know.
#[derive(Default)]
struct Unknown {
    /// By the names they have or would get on the server.
    by_name: BTreeMap<String, String>,
    by_uid: HashMap<String, String>,
    /// Those without a UID by their contents: nothing else tells what they
    /// are. Several with the same, by name.
    by_hash: HashMap<Hash, Vec<String>>,
    /// UIDs by file.
    uids: HashMap<String, String>,
}

impl Unknown {
    fn may_be(&self, file: &str, uid: Option<&str>) -> bool {
        // One with a UID and one without are two.
        self.uids.get(file).map(String::as_str) == uid
    }
}

type Files = BTreeMap<String, std::result::Result<Content, ProblemReason>>;

/// File names in use, also compared without case, for folders copied to
/// other systems.
#[derive(Default)]
struct Names {
    exact: HashSet<String>,
    lower: HashMap<String, usize>,
}

impl Names {
    fn of<'a>(names: impl Iterator<Item = &'a str>) -> Self {
        let mut all = Self::default();
        names.for_each(|n| all.add(n));
        all
    }

    fn add(&mut self, name: &str) {
        if self.exact.insert(name.to_owned()) {
            *self.lower.entry(name.to_ascii_lowercase()).or_default() += 1;
        }
    }

    fn remove(&mut self, name: &str) {
        if self.exact.remove(name)
            && let Some(n) = self.lower.get_mut(&name.to_ascii_lowercase())
        {
            *n -= 1;
        }
    }

    fn has(&self, name: &str) -> bool {
        self.exact.contains(name)
    }

    fn has_like(&self, name: &str) -> bool {
        self.lower.get(&name.to_ascii_lowercase()).is_some_and(|n| *n > 0)
    }
}

struct Listing {
    there: BTreeMap<String, There>,
    token: Option<String>,
    skipped: usize,
    /// What the server named as gone, and did not just leave out.
    named: HashSet<String>,
    /// Gone without a word, though the server can say so.
    doubted: HashSet<String>,
    /// Known items for which the server cannot say whether it has them.
    unsure: Vec<String>,
    whole: bool,
}

struct Run<'a> {
    client: &'a Client,
    collection: &'a Collection,
    place: Place,
    state: State,
    report: Report,
    /// Items whose change on the server could not be dealt with.
    left: BTreeSet<String>,
    unsaved: usize,
    unknown: Unknown,
    /// New versions of items, written but not in their place yet.
    ready: HashMap<String, Ready>,
    /// The folder's mark, locked to the end of the run.
    mark: Option<Held>,
    /// New versions that were read before their turn.
    at_hand: HashMap<String, Item>,
    /// What the server has where this run will write or remove.
    theirs: HashMap<String, Peek>,
    /// Those of them the server could not give out.
    unreadable: HashSet<String>,
    /// Bytes received in this run.
    received: u64,
    /// This run changed something and has noted it; see `count_on`.
    counted: bool,
    /// The server has new items that it does not give out.
    unread: bool,
    /// Items this run gave up on before it knew which they are.
    not_asked: HashSet<String>,
    /// Items with something to be done, but for those removed here.
    pending: HashSet<String>,
    /// Items of which nobody knows in this run whether the server has them.
    /// They look as if nothing was to be done.
    unsure: HashSet<String>,
    /// The server is full. Everything but sending goes on.
    no_room: bool,
    /// The server failed over many items in a row: the rest was left.
    trouble: Option<Error>,
    /// Names of files the state knows.
    files: Names,
    /// Items with an edit here whose version on the server turned out to be
    /// the known one after all: the edit is still to be sent.
    edited: Vec<String>,
    /// Items sent in this run. If the server's version differs right after,
    /// it mostly wrote it in its own way.
    just_sent: HashSet<String>,
    /// Why a file that an earlier run left between two places is still there.
    not_right: Option<ErrorKind>,
    /// Files that lie under a hidden name; see `scan`.
    on_their_way: HashSet<String>,
}

impl Run<'_> {
    fn go(&mut self, answer: Answer) -> Result<()> {
        self.mark = Some(self.attach(answer)?);
        self.note(answer);
        let mut files = self.scan()?;
        // Something known is not here: only if the disk is.
        if self.state.items.values().any(|known| !files.contains_key(&known.file)) {
            self.prove()?;
        }
        let whole = !within(self.state.last_whole_list, WHOLE_LIST);
        let mut listing = self.changes_there(whole)?;
        // Which file and which item on the server belong to which known item
        // is settled here, before anything is taken for new or for gone.
        self.unsure = listing.unsure.iter().cloned().collect();
        self.pair_files(&files);
        self.pair_items(&files, &mut listing)?;
        self.give_back(&files, &listing)?;

        let mut plan: Vec<Step> = Vec::new();
        for (name, known) in &self.state.items {
            let here = match files.get(&known.file) {
                None => Here::Gone,
                Some(Ok(content)) if content.hash == known.hash => Here::Same,
                Some(Ok(_)) => Here::Changed,
                Some(Err(reason)) => Here::Blocked(reason.clone()),
            };
            let there = listing.there.remove(name).unwrap_or(There::Same);
            if there != There::Same || here != Here::Same {
                plan.push(Step { name: name.clone(), there, here });
            }
        }
        self.question(&plan, answer, &listing)?;
        self.state.look(seconds());
        self.pending = plan.iter().filter(|step| step.here != Here::Gone).map(|step| &step.name).chain(&self.unsure).cloned().collect();

        // Files that hold several items, with what is in them.
        let together: HashMap<String, String> = files.iter().filter_map(|(f, c)| Some((f, c.as_ref().ok()?))).filter(|(_, c)| c.uids.len() > 1).flat_map(|(f, c)| c.uids.iter().map(|u| (u.clone(), f.clone()))).collect();
        files.retain(|file, _| !self.files.has(file));
        for (file, content) in &files {
            if let Ok(content) = content {
                let mut names = server_names(file, self.extension(), content.uid(), &content.hash);
                let first = names.next();
                self.unknown.by_name.entry(names.next().unwrap_or_default()).or_insert_with(|| file.clone());
                self.unknown.by_name.insert(first.unwrap_or_default(), file.clone());
                if content.uids.is_empty() {
                    self.unknown.by_hash.entry(content.hash).or_default().push(file.clone());
                }
                if let Some(uid) = content.uid() {
                    self.unknown.by_uid.insert(uid.to_owned(), file.clone());
                    self.unknown.uids.insert(file.clone(), uid.to_owned());
                }
            }
        }
        if listing.skipped > 0 {
            self.report.problems.push(Problem { file: String::new(), reason: ProblemReason::UnusableName });
        }
        let mut fetch: Vec<String> = listing.there.iter().filter(|(_, t)| **t == There::Changed).map(|(name, _)| name.clone()).collect();

        // Others' changes first: they arrive even when sending fails.
        let mut rest = Vec::new();
        for Step { name, there, here } in plan {
            let known = &self.state.items[&name];
            let restore = known.decided == Some(Decided::Restore);
            match (there, here) {
                (_, Here::Blocked(reason)) => {
                    let file = known.file.clone();
                    self.problem(file, reason, (there != There::Same).then_some(name.as_str()));
                }
                (There::Changed, _) => fetch.push(name),
                (There::Same, Here::Gone) if restore => fetch.push(name),
                // The server took it but was never seen to have it: this may
                // be the only one there is.
                (There::Gone, Here::Same) if restore || !known.seen && !listing.named.contains(&name) => rest.push((name, There::Gone, Here::Changed)),
                (there, here) => rest.push((name, there, here)),
            }
        }
        // Items whose name on the server is somebody else's now: their files
        // go first, so that the new ones get the names.
        let (lost, mut rest): (Vec<_>, Vec<_>) = rest.into_iter().partition(|(name, there, here)| is_lost(name) && (*there, here) == (There::Gone, &Here::Same));
        for (name, _, _) in lost {
            self.remove_here(&name)?;
        }
        fetch.retain(|name| !self.not_asked.contains(name));
        self.left.extend(self.not_asked.iter().cloned());
        fetch.sort_by_cached_key(|name| turn(self.state.left.contains(name), name));
        self.receive(&fetch)?;

        let mut again = Vec::new();
        // Removals on the server come last, when nothing sent can still turn
        // out to need the item.
        rest.sort_by_key(|(_, there, here)| (*there, here) == (There::Same, &Here::Gone));
        let removals = rest.iter().position(|(_, there, here)| (*there, here) == (There::Same, &Here::Gone)).unwrap_or(rest.len());
        let removals = rest.split_off(removals);
        if !self.collection.read_only {
            let mut over: Vec<String> = rest.iter().chain(&removals).filter(|(_, there, here)| *there == There::Same && *here != Here::Same).map(|(name, _, _)| name.clone()).collect();
            over.sort_by_cached_key(|name| turn(self.state.unread.contains_key(name), name));
            self.look_at_theirs(&over)?;
        }
        for (name, there, here) in rest {
            match (there, here) {
                (There::Gone, Here::Same) => self.remove_here(&name)?,
                (There::Gone, Here::Gone) => self.forget(&name)?,
                (There::Same, Here::Changed) => self.send(&name, false, &mut again)?,
                (There::Gone, Here::Changed) => self.send(&name, true, &mut again)?,
                (There::Changed, _) | (There::Same, _) | (_, Here::Blocked(_)) => {}
            }
        }
        for (file, content) in &files {
            if self.files.has(file) {
                continue;
            }
            match content {
                Ok(_) => self.send_new(file, &mut again)?,
                // Links and folders the state never knew are not ours.
                Err(ProblemReason::NotAFile) => {}
                Err(reason) => self.problem(file.clone(), reason.clone(), None),
            }
        }
        for (name, _, _) in removals {
            let Some(known) = self.state.items.get(&name) else { continue };
            match known.uid.as_ref().and_then(|u| together.get(u)) {
                // It is not gone here, but put into a file with others.
                Some(file) => self.problem(file.clone(), ProblemReason::SeveralItems, None),
                None => self.remove_there(&name, &mut again)?,
            }
        }
        self.receive(&again)?;
        for name in std::mem::take(&mut self.edited) {
            let mut later = Vec::new();
            self.send(&name, false, &mut later)?;
            // A change that is even newer waits for the next run.
            if let Some(name) = later.first() {
                let file = self.file_for(name, None);
                self.problem(file, ProblemReason::ChangedMeanwhile, Some(name));
            }
        }
        // Also of those that took another way this time: a wait goes on until
        // the edit is sent.
        self.state.waits.retain(|name, _| self.pending.contains(name) && self.state.items.contains_key(name));
        self.state.token = listing.token;
        self.state.left = std::mem::take(&mut self.left);
        if listing.whole && self.state.last_whole_list != LIST_WANTED {
            self.state.last_whole_list = seconds();
        } else if self.state.last_whole_list == LIST_WANTED {
            self.state.last_whole_list = 0;
        }
        // Of the two, the one that the person can do something about.
        if self.no_room {
            return Err(Error::ServerFull);
        }
        self.trouble.take().map_or(Ok(()), Err)
    }

    /// Reads what the server has where this run will write or remove.
    fn look_at_theirs(&mut self, over: &[String]) -> Result<()> {
        let now = self.state.looking.0;
        let (theirs, unread) = self.peek(over)?;
        self.theirs = theirs.into_iter().map(|item| (item.name.clone(), item)).collect();
        let mut before = std::mem::take(&mut self.state.unread);
        for name in over.iter().filter(|name| !self.theirs.contains_key(*name)) {
            let mut since = now;
            if unread.not_asked.contains(name) {
                if let Some(before) = before.get(name) {
                    self.state.unread.insert(name.clone(), *before);
                }
            } else {
                since = before.get(name).copied().unwrap_or(now);
                self.state.unread.insert(name.clone(), since);
                if !unread.failed.contains(name) {
                    // Left out without a word: gone, or not given out. The
                    // whole list tells.
                    self.state.last_whole_list = LIST_WANTED;
                }
            }
            if self.state.is_early(since) {
                self.unreadable.insert(name.clone());
            }
        }
        // Those that took another way this time wait on.
        before.retain(|name, _| self.pending.contains(name) && self.state.items.contains_key(name) && !over.contains(name));
        self.state.unread.append(&mut before);
        // As in `receive`: not about single items any more.
        if let Some(e) = unread.gave_up {
            self.trouble = Some(e);
        }
        Ok(())
    }

    /// Notes with each item what the person answered, before anything can
    /// fail.
    fn note(&mut self, answer: Answer) {
        let (side, decided) = match answer {
            Answer::Remove { side } => (side, Decided::Remove(side)),
            Answer::Restore { side } => (side, Decided::Restore),
            Answer::None | Answer::UseThisFolder => return,
        };
        if let Some((_, names)) = self.state.question.take_if(|q| q.0.side == side) {
            for name in names {
                if let Some(known) = self.state.items.get_mut(&name) {
                    known.decided = Some(decided);
                }
            }
        }
    }

    /// Notes in the folder and in the state, once, that this run changes
    /// something. Call it before a change in the folder and before one is
    /// noted in the state: a copy of the folder made earlier then shows. A
    /// run that changes nothing must not write to the folder, or a program
    /// that watches it would never stop syncing.
    fn count_on(&mut self) -> Result<()> {
        if self.counted {
            return Ok(());
        }
        self.counted = true;
        // A run cut short here left the mark one ahead. The state catches up
        // first, so it is never two ahead, however often that happens.
        let there = self.place.mark().map_or(0, |m| m.count);
        if let Some((_, count)) = self.state.folder.as_mut().filter(|(_, count)| *count < there) {
            *count = there;
            self.save()?;
        }
        if let (Some((id, count)), Some(mark)) = (&mut self.state.folder, &self.mark) {
            let next = *count + 1;
            write_mark(&mark.0, &Mark { id: id.clone(), collection: collection_id(&self.state.url), count: next })?;
            *count = next;
        }
        self.save()
    }

    /// Makes sure that this is the folder of the last time, or makes it the
    /// folder from now on.
    fn attach(&mut self, answer: Answer) -> Result<Held> {
        let mark = self.place.mark();
        let ours = collection_id(&self.state.url);
        let result = if self.state.is_folder(mark.as_ref()) {
            let held = self.place.hold();
            if !self.state.is_folder(self.place.mark().as_ref()) {
                return Err(Error::OtherFolder);
            }
            held
        } else {
            if !self.state.items.is_empty() && answer != Answer::UseThisFolder && !self.is_all_there()? {
                return Err(Error::OtherFolder);
            }
            if answer != Answer::UseThisFolder && mark.is_some_and(|m| m.collection != ours) {
                return Err(Error::FolderTaken);
            }
            if answer == Answer::UseThisFolder {
                // As with a lost state: compare everything, remove nothing.
                let fresh = State::new(&self.state.path, &self.state.url);
                self.state = State { last_success: self.state.last_success, clock: self.state.clock, ..fresh };
                self.files = Names::default();
            }
            let id = new_id()?;
            let held = self.place.set_mark(&Mark { id: id.clone(), collection: ours, count: 0 });
            if held.is_ok() {
                self.state.folder = Some((id, 0));
            }
            held
        };
        let held = match result {
            Err(e) if e.kind() == ErrorKind::ResourceBusy => return Err(Error::AlreadyRunning),
            other => other?,
        };
        let known: Vec<(&str, Hash, bool)> = self.state.items.values().map(|k| (k.file.as_str(), k.hash, k.seen)).collect();
        // One that cannot be put right does not stop the sync each time. See
        // `scan`: it is not removed either.
        if let Err(e) = self.place.recover(&known, &[]) {
            if is_failing(&e) || matches!(e.kind(), ErrorKind::StorageFull | ErrorKind::QuotaExceeded | ErrorKind::ReadOnlyFilesystem) {
                return Err(e.into());
            }
            self.not_right = Some(e.kind());
        }
        Ok(held)
    }

    /// Whether the folder holds just what the state says. Then only its
    /// mark was lost.
    fn is_all_there(&self) -> Result<bool> {
        for known in self.state.items.values() {
            self.client.options().cancel.check()?;
            if !matches!(self.place.look(&known.file), Ok(Look::File { hash, .. }) if hash == known.hash) {
                return Ok(false);
            }
        }
        // Others may be older ones that were removed since.
        let ours = |name: &std::ffi::OsStr| Path::new(name).extension().is_some_and(|e| e.eq_ignore_ascii_case(self.extension())) && !name.as_encoded_bytes().starts_with(b".");
        let count = fs::read_dir(&self.place.folder)?.filter(|e| e.as_ref().is_ok_and(|e| ours(&e.file_name()))).count();
        Ok(count == self.state.items.len())
    }

    /// Call right before each change, here or there, that rests on what is
    /// in the folder.
    fn still_here(&self) -> Result<()> {
        if self.state.is_folder(self.place.mark().as_ref()) { Ok(()) } else { Err(Error::OtherFolder) }
    }

    /// The items' files in the folder with their contents' hashes, or why
    /// they cannot be read. Hidden and other files are left alone.
    fn scan(&mut self) -> Result<Files> {
        let mut files = BTreeMap::new();
        let known: HashMap<&str, Hash> = self.state.items.values().map(|k| (k.file.as_str(), k.hash)).collect();
        let mut unusable = Vec::new();
        for entry in fs::read_dir(&self.place.folder)? {
            self.client.options().cancel.check()?;
            let name = entry?.file_name();
            let ours = Path::new(&name).extension().is_some_and(|e| e.eq_ignore_ascii_case(self.extension()));
            if !ours || name.as_encoded_bytes().starts_with(b".") {
                continue;
            }
            let name = match name.into_string() {
                Ok(name) => name,
                Err(name) => {
                    unusable.push(name.to_string_lossy().into_owned());
                    continue;
                }
            };
            let content = match self.place.look(&name) {
                Ok(Look::Missing) => continue,
                Ok(Look::File { hash, data }) => {
                    let known = known.get(name.as_str()) == Some(&hash);
                    let shape = data.filter(|_| !known).map(|d| Shape::of(&d, self.block())).unwrap_or_default();
                    Ok(Content { hash, whole: shape.whole, uids: shape.uids })
                }
                Ok(Look::NotAFile) => Err(ProblemReason::NotAFile),
                Err(e) => Err(ProblemReason::Disk(e.kind())),
            };
            files.insert(name, content);
            if files.len() > self.client.options().max_items {
                return Err(Error::TooLarge);
            }
        }
        for name in unusable {
            self.problem(name, ProblemReason::UnusableName, None);
        }
        let missing = self.state.items.values().map(|k| k.file.as_str()).filter(|file| !files.contains_key(*file));
        let (on_their_way, others) = self.place.on_their_way(missing)?;
        let on_their_way: Vec<String> = on_their_way.into_iter().map(str::to_owned).collect();
        if (others || on_their_way.is_empty()) && let Some(kind) = self.not_right {
            self.problem(String::new(), ProblemReason::Disk(kind), None);
        }
        for file in on_their_way {
            self.on_their_way.insert(file.clone());
            files.insert(file, Err(ProblemReason::Disk(self.not_right.unwrap_or(ErrorKind::ResourceBusy))));
        }
        self.still_here()?;
        Ok(files)
    }

    /// Finds the file of each known item. A file under another name is the
    /// same item: nothing to remove and to make anew, which would look like a
    /// cancellation to others. A file that holds another UID by now is not
    /// the item's any more, nor is one that has none while the item has one:
    /// that is another contact, saved over the first. An item without a UID
    /// keeps a file that has one now only if that is nobody else's, and one with
    /// other contents only if they are not those of an item that has lost its
    /// file. So files may be renamed in a chain, exchanged, or moved over one
    /// another.
    fn pair_files(&mut self, files: &Files) {
        // Items without a UID whose own file is gone or has something else
        // now. A file with just their contents is theirs, moved over another.
        let holds = |known: &Known| matches!(files.get(&known.file), Some(Ok(content)) if content.hash == known.hash);
        let moved: HashSet<Hash> = self.state.items.values().filter(|known| known.uid.is_none() && !holds(known)).map(|known| known.hash).collect();
        // One that is on its way, and was written anew under another name.
        let anew: HashSet<&str> = files.iter().filter(|(file, _)| !self.files.has(file)).filter_map(|(_, c)| c.as_ref().ok()?.uid()).collect();
        let at_home = |known: &Known| match files.get(&known.file) {
            None => false,
            Some(Err(_)) if self.on_their_way.contains(&known.file) => known.uid.as_deref().is_none_or(|uid| !anew.contains(uid)),
            Some(Err(_)) => true,
            Some(Ok(content)) => holds(known) || !content.whole || content.uids.len() > 1 || content.uid() == known.uid.as_deref() && !(content.uid().is_none() && moved.contains(&content.hash)),
        };
        let perhaps = |known: &Known| known.uid.is_none() && files.contains_key(&known.file);
        let (home, away): (Vec<_>, Vec<_>) = self.state.items.iter().partition(|(_, known)| at_home(known));
        let mut names = Names::of(home.iter().map(|(_, known)| known.file.as_str()));
        let free: Vec<(&String, &Content)> = files.iter().filter_map(|(f, c)| Some((f, c.as_ref().ok()?))).filter(|(f, _)| !names.has(f)).collect();
        let away: Vec<(String, Known)> = away.into_iter().map(|(name, known)| (name.clone(), known.clone())).collect();
        let found = pair(away.iter().map(|(_, known)| (known.hash, known.uid.as_deref())), free.iter().map(|(_, content)| (content.hash, content.uid())));
        let mut found: Vec<Option<&String>> = found.into_iter().map(|at| at.map(|at| free[at].0)).collect();
        let taken: HashSet<&String> = found.iter().flatten().copied().collect();
        for ((_, known), found) in away.iter().zip(&mut found) {
            if found.is_none() && perhaps(known) && !taken.contains(&known.file) {
                *found = Some(&known.file);
            }
        }
        for ((_, known), file) in away.iter().zip(&found) {
            if let Some(file) = file {
                names.add(file);
            } else if !files.contains_key(&known.file) || self.on_their_way.contains(&known.file) {
                names.add(&known.file);
            }
        }
        self.files = names;
        for ((name, known), file) in away.iter().zip(found) {
            let file = match file {
                Some(file) => file.clone(),
                None if !files.contains_key(&known.file) || self.on_their_way.contains(&known.file) => continue,
                // Gone, and its name is another item's. This is where it
                // goes if it comes back.
                None => self.marked_name(name),
            };
            self.files.add(&file);
            if let Some(known) = self.state.items.get_mut(name) {
                known.file = file;
            }
        }
    }

    /// Finds known items that have another name on the server now: it gave
    /// them one when they were sent, or was filled anew from an export. Also
    /// finds out whether an item really changed there or only its tag did,
    /// and whether its name belongs to another one now.
    fn pair_items(&mut self, files: &Files, listing: &mut Listing) -> Result<()> {
        let items = self.state.items.clone();
        let mut gone: Vec<String> = items.keys().filter(|name| listing.there.get(*name) == Some(&There::Gone) || listing.unsure.contains(name)).cloned().collect();
        let changed = |name: &&String| listing.there.get(*name) == Some(&There::Changed);
        // First those that are known: they may show that others are gone.
        let known: Vec<String> = items.keys().filter(changed).cloned().collect();
        // A UID that another known item has, or another file here, shows whose
        // the item is: two may differ in nothing else.
        let mut owners: HashMap<&str, Vec<&str>> = HashMap::new();
        let known_uids = items.values().filter_map(|known| Some((known.uid.as_deref()?, known.file.as_str())));
        let new_uids = files.iter().filter_map(|(file, content)| Some((file, content.as_ref().ok()?))).flat_map(|(file, content)| content.uids.iter().map(|uid| (uid.as_str(), file.as_str())));
        known_uids.chain(new_uids).for_each(|(uid, file)| owners.entry(uid).or_default().push(file));
        // Between one with a UID and one without the name of the other must
        // have something else now, too, or be gone: they changed places.
        let moved: Vec<&Known> = items.iter().filter(|(name, _)| listing.there.contains_key(*name)).map(|(_, known)| known).collect();
        let (by_uid, by_hash): (HashMap<&str, &str>, HashMap<Hash, &str>) = (moved.iter().filter_map(|k| Some((k.uid.as_deref()?, k.file.as_str()))).collect(), moved.iter().filter(|k| k.uid.is_none()).map(|k| (k.hash, k.file.as_str())).collect());
        // (Two without a UID are asked about in `pair_files` only.)
        let is_anothers = |known: &Known, item: &Peek| match (known.uid.is_some(), item.uid.as_deref()) {
            (true, Some(uid)) => owners.get(uid).is_some_and(|files| files.iter().any(|file| *file != known.file)),
            (false, Some(uid)) => by_uid.get(uid).is_some_and(|file| *file != known.file),
            (true, None) => by_hash.get(&item.hash).is_some_and(|file| *file != known.file),
            (false, None) => false,
        };
        // Not somebody else's: the server gave it another UID or took it
        // away. Or it took it away while an edit waits here; then `keep`
        // makes a conflict of the two, and there is still one item.
        let stays = |place: &Place, known: &Known, item: &Peek| match place.look(&known.file) {
            Ok(Look::File { hash: now, data }) => item.uid.is_none() && now != known.hash || data.zip(item.data.as_ref()).is_some_and(|(ours, theirs)| same_but_uid(&ours, theirs)),
            _ => false,
        };
        // It gave it another UID while an edit waits here, unless the item is
        // found under another name.
        let mut perhaps = HashSet::new();
        let mut new = Vec::new();
        for item in self.peek_all(known)? {
            let Some(known) = self.state.items.get_mut(&item.name) else { continue };
            // Half an item shows nothing about whose the name is, and one
            // just sent may have got another UID there: `keep` sees to both.
            // An edit that did not arrive is for `keep`, if it is still here.
            if known.is_still(&item) && (item.hash == known.hash || !files.contains_key(&known.file)) {
                known.found(&item);
                listing.there.remove(&item.name);
            } else if item.whole && known.uid != item.uid && (is_anothers(known, &item) || known.uid.is_some() && known.seen && !stays(&self.place, known, &item)) {
                if !is_anothers(known, &item) && known.uid.as_ref().zip(item.data.as_ref()).is_some_and(|(uid, theirs)| hash(&with_uid(theirs, uid)) == known.hash) {
                    perhaps.insert(item.name.clone());
                }
                gone.push(item.name.clone());
                new.push(item);
            } else {
                self.at_hand.extend(item.into_item());
            }
        }
        let unknown: Vec<String> = listing.there.keys().filter(|name| !gone.is_empty() && !self.state.items.contains_key(*name)).cloned().collect();
        let all = unknown.len();
        let read = self.peek_all(unknown)?;
        self.unread = all > read.len();
        new.extend(read);

        // All at once, since one may have another's name.
        let gone: Vec<(String, Known)> = gone.into_iter().filter_map(|name| self.state.items.remove_entry(&name)).collect();
        let found = pair(gone.iter().map(|(_, known)| (known.hash, known.uid.as_deref())), new.iter().map(|item| (item.hash, item.uid.as_deref())));
        let mut rest = Vec::new();
        for ((old, mut known), at) in gone.into_iter().zip(found) {
            let Some(item) = at.map(|at| &new[at]) else {
                rest.push((old, known));
                continue;
            };
            if listing.there.get(&old) == Some(&There::Gone) {
                listing.there.remove(&old);
            }
            listing.unsure.retain(|name| *name != old);
            if known.is_still(item) {
                known.found(item);
                listing.there.remove(&item.name);
            }
            self.state.items.insert(item.name.clone(), known);
        }
        for (old, known) in rest {
            // Still under its own name, or somebody else is there now.
            let taken = !perhaps.contains(&old) && new.iter().any(|item| item.name == old);
            let name = if taken { lost_name(&old, |name| self.state.items.contains_key(name)) } else { old };
            if taken {
                listing.there.insert(name.clone(), There::Gone);
            }
            self.state.items.insert(name, known);
        }
        self.at_hand.extend(new.into_iter().filter_map(Peek::into_item));
        for name in std::mem::take(&mut listing.unsure) {
            let file = self.file_for(&name, None);
            self.problem(file, ProblemReason::NotDelivered, Some(&name));
        }
        Ok(())
    }

    /// An item without a UID keeps a file that has one now: a program may
    /// have added it. But if the server has a new item with this UID, the
    /// file is that one's, saved over the first. It was sent from here, and
    /// this computer never learned that it arrived. Without a UID the
    /// contents tell the same.
    fn give_back(&mut self, files: &Files, listing: &Listing) -> Result<()> {
        let which = |uid: Option<&str>, hash: Hash| uid.map(str::to_owned).ok_or(hash);
        let holds = |known: &Known| match files.get(&known.file) {
            Some(Ok(content)) if known.uid.is_none() && content.hash != known.hash && content.whole && content.uids.len() < 2 => Some(which(content.uid(), content.hash)),
            _ => None,
        };
        let claimed: HashMap<std::result::Result<String, Hash>, String> = self.state.items.iter().filter_map(|(name, known)| Some((holds(known)?, name.clone()))).collect();
        if claimed.is_empty() {
            return Ok(());
        }
        let unknown: Vec<String> = listing.there.keys().filter(|name| !self.state.items.contains_key(*name)).cloned().collect();
        for item in self.peek_all(unknown)? {
            if let Some(name) = claimed.get(&which(item.uid.as_deref(), item.hash)) {
                let free = self.marked_name(name);
                if let Some(known) = self.state.items.get_mut(name) {
                    self.files.remove(&known.file);
                    self.files.add(&free);
                    known.file = free;
                }
            }
            self.at_hand.extend(item.into_item());
        }
        Ok(())
    }

    /// Reads items to see which known ones they are. What this run did not ask
    /// for waits for the next one: taken for new or for changed, a known item
    /// under another name would be there twice.
    fn peek_all(&mut self, mut names: Vec<String>) -> Result<Vec<Peek>> {
        names.sort_by_cached_key(|name| turn(self.state.left.contains(name), name));
        let (found, unread) = self.peek(&names)?;
        // An earlier look in this run may have given up before them.
        for item in &found {
            self.not_asked.remove(&item.name);
        }
        if unread.gave_up.is_some() {
            self.trouble = unread.gave_up;
            self.not_asked.extend(unread.not_asked);
        }
        Ok(found)
    }

    /// Reads items without keeping them. With them come the names of those
    /// for which the server failed; `receive` says why. The contents come along as long as they are
    /// not too much for the memory.
    fn peek(&self, names: &[String]) -> Result<(Vec<Peek>, Unread)> {
        let (mut found, mut unread) = (Vec::new(), Unread::default());
        let mut room = 32_usize << 20;
        let mut add = |items: Vec<Item>| {
            for i in items {
                let left = room.checked_sub(i.data.len());
                room = left.unwrap_or(room);
                let shape = Shape::of(&i.data, self.block());
                found.push(Peek { hash: hash(&i.data), whole: shape.whole && shape.is_single(), uid: shape.uid().map(str::to_owned), etag: i.etag.unwrap_or_default(), name: i.name, data: left.map(|_| i.data) });
            }
        };
        let mut failures = 0;
        for part in names.chunks(SAVE_EVERY) {
            if failures >= FAILURES {
                unread.not_asked.extend(part.iter().cloned());
                continue;
            }
            match self.client.read(self.collection, part) {
                Ok(items) => {
                    add(items);
                    failures = 0;
                }
                Err(e) if !about_one_item(&e) => return Err(e),
                Err(_) => {
                    for name in part {
                        // Not about the items any more.
                        if failures >= FAILURES {
                            unread.not_asked.insert(name.clone());
                            continue;
                        }
                        match self.client.read(self.collection, std::slice::from_ref(name)) {
                            Ok(items) => {
                                add(items);
                                failures = 0;
                            }
                            Err(e) if about_one_item(&e) => {
                                unread.failed.insert(name.clone());
                                failures += usize::from(e != Error::TooLarge);
                                if failures >= FAILURES {
                                    unread.gave_up = Some(e);
                                }
                            }
                            Err(e) => return Err(e),
                        }
                    }
                }
            }
        }
        // The last ones: nothing was left undone.
        unread.gave_up = unread.gave_up.filter(|_| !unread.not_asked.is_empty());
        Ok((found, unread))
    }

    fn block(&self) -> &'static str {
        match self.collection.collection_type {
            CollectionType::Calendar => "VCALENDAR",
            CollectionType::AddressBook => "VCARD",
        }
    }

    fn extension(&self) -> &'static str {
        match self.collection.collection_type {
            CollectionType::Calendar => "ics",
            CollectionType::AddressBook => "vcf",
        }
    }

    fn changes_there(&mut self, whole: bool) -> Result<Listing> {
        let mut named = HashSet::new();
        let mut result = self.client.changes(self.collection, self.state.token.as_deref())?;
        // What is removed is asked for first and the whole list then: so it
        // shows what the server does not say.
        let could_name = self.state.names_removals;
        if let Changes::Since { removed, .. } = &result {
            named.extend(removed.iter().cloned());
            if whole {
                result = self.client.changes(self.collection, None)?;
            }
        }
        let (listed, token, skipped, whole) = match result {
            Changes::Since { changed, token, skipped, .. } => (changed, Some(token), skipped, false),
            Changes::Everything { items, token, skipped } => (items, token, skipped, true),
        };
        self.state.names_removals |= token.is_some();
        let mut listed: BTreeMap<String, Option<String>> = listed.into_iter().map(|i| (i.name, i.etag)).collect();
        let known: BTreeMap<&String, &Known> = self.state.items.iter().filter(|(name, _)| !is_lost(name)).collect();
        // Never take a list's word for it that something is gone.
        let missing = known.keys().filter(|k| (whole || named.contains(**k)) && !listed.contains_key(**k));
        let mut look: BTreeSet<String> = missing.map(|k| (*k).clone()).collect();
        look.extend(self.state.left.iter().filter(|l| !listed.contains_key(*l)).cloned());
        // A good server names each item sent from here in the next list. One
        // it does not name was perhaps never kept.
        look.extend(known.iter().filter(|(name, k)| !k.seen && !listed.contains_key(**name)).map(|(name, _)| (*name).clone()));
        // Names the server calls removed and nobody here knows are mostly
        // copies in its trash. But when something is missing they may be its
        // new names.
        let strange: Vec<String> = named.iter().filter(|name| !known.contains_key(name) && !listed.contains_key(*name)).cloned().collect();
        let Alive { found: mut alive, mut unsure, mut not_asked, mut gave_up } = self.alive(look.iter().cloned().collect())?;
        if alive.len() + unsure.len() < look.len() && !strange.is_empty() {
            let more = self.alive(strange)?;
            alive.extend(more.found);
            unsure.extend(more.unsure);
            not_asked.extend(more.not_asked);
            gave_up = gave_up.or(more.gave_up);
        }
        for (name, etag) in alive {
            look.remove(&name);
            listed.insert(name, etag);
        }
        // It waits from an earlier run, and now the server does not have it or
        // says nothing about it. The whole list tells which.
        let silent: Vec<String> = look.iter().filter(|name| !whole && self.state.left.contains(*name) && !unsure.contains(name)).cloned().collect();
        if !silent.is_empty() {
            let (Changes::Since { changed: all, .. } | Changes::Everything { items: all, .. }) = self.client.changes(self.collection, None)?;
            for item in all.into_iter().filter(|item| silent.contains(&item.name)) {
                look.remove(&item.name);
                listed.insert(item.name, item.etag);
            }
        }
        for name in &unsure {
            look.remove(name);
        }
        // Names nobody here knows may be new ones of known items.
        self.not_asked.extend(not_asked.into_iter().filter(|name| !self.state.items.contains_key(name)));
        let known = &mut self.state.items;
        look.retain(|name| known.contains_key(name));
        let doubted = look.iter().filter(|g| could_name && !named.contains(*g) && !self.state.left.contains(*g)).cloned().collect();
        look.extend(known.keys().filter(|name| is_lost(name)).cloned());
        let mut there: BTreeMap<String, There> = look.into_iter().map(|g| (g, There::Gone)).collect();
        for (name, etag) in listed {
            match known.get_mut(&name) {
                Some(k) if !k.etag.is_empty() && Some(&k.etag) == etag.as_ref() => (k.seen, k.tries) = (true, 0),
                _ => {
                    there.insert(name, There::Changed);
                }
            }
        }
        // Some were not even asked for. That is no success.
        self.trouble = gave_up;
        Ok(Listing { there, token, skipped, named, doubted, unsure, whole })
    }

    /// Which of these the server has, and for which it cannot say.
    fn alive(&self, mut names: Vec<String>) -> Result<Alive> {
        names.sort_by_cached_key(|name| turn(self.state.left.contains(name), name));
        let mut result = Alive::default();
        let Alive { found: alive, unsure, not_asked, gave_up } = &mut result;
        let (mut failures, mut last) = (0, None);
        for part in names.chunks(SAVE_EVERY) {
            if failures >= FAILURES {
                not_asked.extend(part.iter().cloned());
                continue;
            }
            match self.client.still_there(self.collection, part) {
                Ok(found) => {
                    alive.extend(found.into_iter().map(|l| (l.name, l.etag)));
                    failures = 0;
                }
                Err(e) if !about_one_item(&e) => return Err(e),
                Err(_) => {
                    for name in part {
                        // Not about the items any more.
                        if failures >= FAILURES {
                            not_asked.push(name.clone());
                            continue;
                        }
                        match self.client.still_there(self.collection, std::slice::from_ref(name)) {
                            Ok(found) => {
                                alive.extend(found.into_iter().map(|l| (l.name, l.etag)));
                                failures = 0;
                            }
                            Err(e) if about_one_item(&e) => {
                                unsure.push(name.clone());
                                failures += 1;
                                last = Some(e);
                            }
                            Err(e) => return Err(e),
                        }
                    }
                }
            }
        }
        unsure.extend(not_asked.iter().cloned());
        *gave_up = last.filter(|_| !not_asked.is_empty());
        Ok(result)
    }

    /// Stops before an unusual share of the
    /// items on one side would go.
    fn question(&mut self, plan: &[Step], answer: Answer, listing: &Listing) -> Result<()> {
        let total = self.state.items.len();
        let now = seconds();
        self.state.question = None;
        for side in [Side::ThisComputer, Side::Server] {
            let unseen = |s: &Step| side == Side::ThisComputer && !listing.named.contains(&s.name) && !self.state.items[&s.name].seen;
            let missing = |s: &&Step| match side {
                Side::ThisComputer => s.there == There::Gone && !unseen(s),
                Side::Server => s.here == Here::Gone && !self.collection.read_only,
            };
            let goes = |s: &&Step| match side {
                Side::ThisComputer => s.here == Here::Same,
                Side::Server => s.there == There::Same,
            };
            // `missing` is all that the other side lacks, also where a
            // change will bring it back: that is what looks unusual.
            let all_missing: Vec<String> = plan.iter().filter(missing).map(|s| s.name.clone()).collect();
            let mut going: Vec<String> = plan.iter().filter(missing).filter(goes).map(|s| s.name.clone()).collect();
            // "Put them back" is for all that are missing by now.
            if answer == (Answer::Restore { side }) {
                for name in &going {
                    if let Some(known) = self.state.items.get_mut(name) {
                        known.decided = Some(Decided::Restore);
                    }
                }
            }
            let undecided = |name: &String| !matches!(self.state.items[name].decided, Some(Decided::Restore)) && self.state.items[name].decided != Some(Decided::Remove(side));
            let open = all_missing.iter().filter(|n| undecided(n)).count();
            going.retain(undecided);
            let past = self.state.removed(side);
            if now < past.since || now - past.since > WINDOW {
                *past = Removed { since: now, of: total, count: 0 };
            }
            past.of = past.of.max(total);
            if going.is_empty() {
                continue;
            }
            // The server can say what was removed and did not: it may have
            // been restored from a backup.
            let doubtful = side == Side::ThisComputer && going.iter().any(|n| listing.doubted.contains(n));
            let together = past.count + open;
            if doubtful || all_missing.len() == total && total > 1 || unusual(together, past.of) {
                let question = Question { side, removed: going.len(), total };
                self.state.question = Some((question, going));
                return Err(Error::ManyRemovals { side, removed: question.removed, total });
            }
        }
        // A decision is about an item that is missing. One that is back is
        // like any other. "Put it back" also holds for
        // one that may still be missing.
        let missing: HashSet<&String> = plan.iter().filter(|s| s.there == There::Gone || s.here == Here::Gone).map(|s| &s.name).collect();
        for (name, known) in &mut self.state.items {
            let holds = self.unsure.contains(name) && known.decided == Some(Decided::Restore);
            if !missing.contains(name) && !holds {
                known.decided = None;
            }
        }
        Ok(())
    }

    fn receive(&mut self, names: &[String]) -> Result<()> {
        // Good for this one time only: later the server may have others.
        let mut at_hand = std::mem::take(&mut self.at_hand);
        let mut failures = 0;
        for (at, part) in names.chunks(SAVE_EVERY).enumerate() {
            let have: Vec<Item> = part.iter().filter_map(|name| at_hand.remove(name)).collect();
            let ask: Vec<String> = part.iter().filter(|name| !have.iter().any(|item| item.name == **name)).cloned().collect();
            let read = if ask.is_empty() { Ok(Vec::new()) } else { self.client.read(self.collection, &ask) };
            match read {
                Ok(mut items) => {
                    items.extend(have);
                    self.take(part, items)?;
                    failures = 0;
                }
                Err(e) if !about_one_item(&e) => return Err(e),
                // One item spoils the answer: ask for each by itself.
                Err(_) => {
                    for (within, name) in part.iter().enumerate() {
                        match self.client.read(self.collection, std::slice::from_ref(name)) {
                            Ok(items) => {
                                self.take(std::slice::from_ref(name), items)?;
                                failures = 0;
                            }
                            Err(e) if about_one_item(&e) => {
                                let file = self.file_for(name, None);
                                self.problem(file, server_problem(&e), Some(name));
                                if e == Error::TooLarge {
                                    // At least so much came before it was cut off.
                                    self.received += self.client.options().max_item as u64;
                                } else {
                                    failures += 1;
                                }
                                let rest = &names[at * SAVE_EVERY + within + 1..];
                                if (failures >= FAILURES || self.received > self.client.options().max_sync) && !rest.is_empty() {
                                    // Not about the items. The rest waits for
                                    // the next run; sending goes on.
                                    self.left.extend(rest.iter().cloned());
                                    self.trouble = Some(e);
                                    return Ok(());
                                }
                            }
                            Err(e) => return Err(e),
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn take(&mut self, names: &[String], mut items: Vec<Item>) -> Result<()> {
        // One given out twice counts once, or the contents written ahead
        // are not those the state is told of.
        let mut seen = HashSet::new();
        items.retain(|i| seen.insert(i.name.clone()));
        self.write_ahead(&items)?;
        let result = self.keep_all(names, items);
        for (_, ready) in self.ready.drain() {
            self.place.throw_away(ready);
        }
        result
    }

    /// Writes the contents that will most likely be needed together, which
    /// is much faster than one by one. If that fails, each is written when
    /// its turn comes, and what is wrong is said about that one.
    fn write_ahead(&mut self, items: &[Item]) -> Result<()> {
        let new = |i: &&Item| i.data.len() <= self.client.options().max_item && Shape::of(&i.data, self.block()).whole && self.state.items.get(&i.name).is_none_or(|k| {
            let its = hash(&i.data);
            // Known, or what the server had before it took an edit.
            k.hash != its && (k.seen || k.before != Some(its))
        });
        let new: Vec<&Item> = items.iter().filter(new).collect();
        if new.len() > 1 {
            self.still_here()?;
            if let Ok(all) = self.place.write_all(&new.iter().map(|i| i.data.as_slice()).collect::<Vec<_>>()) {
                self.ready = new.iter().map(|i| i.name.clone()).zip(all).collect();
            }
        }
        Ok(())
    }

    fn keep_all(&mut self, names: &[String], mut items: Vec<Item>) -> Result<()> {
        for name in names {
            match items.iter().position(|i| i.name == *name) {
                Some(at) => self.keep(items.swap_remove(at))?,
                None => {
                    // Listed or known, but not given out. Perhaps it is not
                    // the only one the server lost: read the whole list next.
                    self.state.last_whole_list = LIST_WANTED;
                    let file = self.file_for(name, None);
                    self.problem(file, ProblemReason::NotDelivered, Some(name));
                }
            }
        }
        Ok(())
    }

    fn file_for(&self, name: &str, uid: Option<&str>) -> String {
        self.state.items.get(name).map_or_else(|| self.file_name(name, uid), |k| k.file.clone())
    }

    /// Puts the server's version into the folder.
    fn keep(&mut self, item: Item) -> Result<()> {
        // All that came counts, also what is not kept. One by one: what is
        // kept before the limit need not come again, so the next run gets on.
        self.received += item.data.len() as u64;
        if self.received > self.client.options().max_sync {
            return Err(Error::TooLarge);
        }
        let shape = Shape::of(&item.data, self.block());
        let new = hash(&item.data);
        // Sent from here, and this computer never learned that it arrived.
        // Of several the one with its name comes first, or each would take
        // the other's file.
        let is_new = shape.uid().is_none() && !self.state.items.contains_key(&item.name);
        let same: Vec<&String> = self.unknown.by_hash.get(&new).into_iter().flatten().filter(|file| is_new && !self.files.has(file)).collect();
        let named = self.unknown.by_name.get(&item.name).filter(|file| same.contains(file));
        let file = named.or(same.first().copied()).cloned().unwrap_or_else(|| self.file_for(&item.name, shape.uid()));
        if item.data.len() > self.client.options().max_item || !shape.whole {
            self.problem(file, if shape.whole { ProblemReason::TooLarge } else { ProblemReason::NotAnItem }, Some(&item.name));
            return Ok(());
        }
        let known = self.state.items.get(&item.name).cloned();
        let look = match self.place.look(&file) {
            Ok(look) => look,
            Err(e) => return self.disk_problem(file, e, Some(&item.name)),
        };
        let current = match &look {
            Look::File { hash, .. } => Some(*hash),
            Look::Missing => None,
            Look::NotAFile => {
                self.problem(file, ProblemReason::NotAFile, Some(&item.name));
                return Ok(());
            }
        };
        let mut row = Known { file: file.clone(), etag: item.etag.unwrap_or_default(), hash: new, uid: shape.uid().map(str::to_owned), mine: false, seen: true, decided: None, before: None, tries: 0, tried: 0 };
        let known_there = known.as_ref().is_some_and(|k| k.hash == new);
        if known_there && current.is_some_and(|c| c != new) {
            // Only its tag is new; the edit here is made from this version.
            self.edited.push(item.name.clone());
        } else if current.is_some_and(|c| c != new) && known.as_ref().is_some_and(|k| !k.seen && k.before == Some(new)) {
            // The server said it took the edit and still has the version
            // from before. The edit stays and is sent again next time.
            self.problem(file.clone(), ProblemReason::NotDelivered, None);
        } else if current != Some(new) {
            let mut synced: Vec<Hash> = known.iter().map(|k| k.hash).collect();
            // Sent from here, but the server was never seen to have it: what
            // it has now may be someone else's, or less than it was given.
            let unseen = known.as_ref().filter(|k| !k.seen);
            let just_sent = self.just_sent.contains(&item.name);
            let less = matches!(&look, Look::File { data: Some(old), .. } if Shape::of(old, self.block()).parts > shape.parts);
            // Perhaps somebody else's, or the server gave it another UID:
            // they look the same, so both stay.
            let alike = matches!(&look, Look::File { data: Some(old), .. } if same_but_uid(old, &item.data));
            let another = |k: &Known| k.uid.is_some() && k.uid != row.uid && !alike;
            if unseen.is_some_and(|k| less || !just_sent && (k.etag.is_empty() || another(k))) {
                synced.clear();
            }
            self.still_here()?;
            self.count_on()?;
            let mine = known.as_ref().is_some_and(|k| k.mine);
            let fill = self.ready.remove(&item.name).map_or(Fill::Bytes(&item.data), Fill::Ready);
            match self.place.put(&file, fill, &synced, mine) {
                Ok(Put::Done) => {}
                Ok(Put::Kept(copy)) => self.report.conflicts.push(Conflict { file: file.clone(), copy }),
                Ok(Put::NotAFile) => {
                    self.problem(file, ProblemReason::NotAFile, Some(&item.name));
                    return Ok(());
                }
                Err(e) => return self.disk_problem(file, e, Some(&item.name)),
            }
            self.report.received.push(file.clone());
        } else {
            row.mine = known.as_ref().is_some_and(|k| k.mine && k.hash == new);
        }
        if known.as_ref() != Some(&row) {
            self.count_on()?;
        }
        self.files.add(&file);
        self.state.items.insert(item.name, row);
        self.done()
    }

    /// Before the server's version is replaced or removed. A server that was
    /// restored from a backup can use a tag again for another version, one
    /// nobody here has seen: that one is kept. No conflict is made of it,
    /// since some servers write everything in their own way.
    fn keep_theirs(&mut self, name: &str, known: &Known) -> Result<()> {
        let Some(item) = self.theirs.remove(name).filter(|item| item.etag == known.etag && item.hash != known.hash) else { return Ok(()) };
        let data = match item.data {
            Some(data) => data,
            None => match self.client.read(self.collection, &[name.to_owned()])?.pop() {
                Some(item) => item.data,
                None => return Ok(()),
            },
        };
        Ok(self.place.keep_version(&known.file, &data)?)
    }

    /// Whether an edit can wait until it is clear what the server has. Not
    /// for ever: after a week two copies are better than one on one disk.
    fn may_wait(&mut self, name: &str) -> bool {
        let now = self.state.looking.0;
        let since = *self.state.waits.entry(name.to_owned()).or_insert(now);
        self.state.is_early(since)
    }

    /// Sends a known file. `anew`: the item is no longer on the server.
    fn send(&mut self, name: &str, anew: bool, again: &mut Vec<String>) -> Result<()> {
        let known = self.state.items[name].clone();
        // It may be among those the server has and does not give out now,
        // under a name of the server's own, or among those this run did not
        // get to. Another copy helps nobody.
        let lost = is_lost(name);
        let perhaps_there = !self.not_asked.is_empty() || !lost && !known.seen && self.unread;
        if (anew || lost) && perhaps_there && self.may_wait(name) {
            self.problem(known.file, ProblemReason::NotDelivered, (!lost).then_some(name));
            return Ok(());
        }
        if lost {
            // It needs another name there, like a new one.
            self.forget(name)?;
            return self.send_new(&known.file, again);
        }
        if !anew && known.etag.is_empty() && !self.collection.read_only {
            self.problem(known.file, ProblemReason::NoVersions, None);
            return Ok(());
        }
        // Nobody knows what would be replaced: the next time.
        if !anew && self.unreadable.contains(name) {
            self.problem(known.file, ProblemReason::NotDelivered, None);
            return Ok(());
        }
        let Some((data, hash)) = self.sendable(&known.file)? else {
            if anew {
                self.left.insert(name.to_owned());
            }
            return Ok(());
        };
        if known.uid.is_none() && hash != known.hash && self.has_just_moved(&known.file, hash) {
            self.problem(known.file, ProblemReason::ChangedMeanwhile, anew.then_some(name));
            return Ok(());
        }
        // The file may be another item's that was not asked for: `give_back`.
        // (Not so if it has no UID: then every edit of a contact without one
        // would wait while a server cannot give out some items.)
        if !anew && known.uid.is_none() && !self.not_asked.is_empty() && Shape::of(&data, self.block()).uid().is_some() && self.may_wait(name) {
            self.problem(known.file, ProblemReason::NotDelivered, None);
            return Ok(());
        }
        // Without a UID nothing tells whether each try made one more item
        // there, so there is an end to it.
        if anew && !known.seen && known.hash == hash && known.tries >= TRIES && (known.uid.is_none() || within(known.tried, MONTH)) {
            self.problem(known.file, ProblemReason::NotDelivered, Some(name));
            return Ok(());
        }
        let result = match anew {
            true => self.client.create(self.collection, name, &data),
            false => {
                self.keep_theirs(name, &known)?;
                self.client.update(self.collection, name, &known.etag, &data)
            }
        };
        self.sent(name, known.file, (hash, &data), result, anew, again)
    }

    /// Whether a known item was renamed to this file since the run looked.
    /// The next run sees which one it is.
    fn has_just_moved(&self, file: &str, hash: Hash) -> bool {
        self.state.items.values().any(|known| known.hash == hash && known.file != file && matches!(self.place.look(&known.file), Ok(Look::Missing)))
    }

    fn send_new(&mut self, file: &str, again: &mut Vec<String>) -> Result<()> {
        let Some((data, hash)) = self.sendable(file)? else { return Ok(()) };
        if self.has_just_moved(file, hash) {
            self.problem(file.to_owned(), ProblemReason::ChangedMeanwhile, None);
            return Ok(());
        }
        // A name that is always the same for this file, so that a run cut
        // short after sending finds the item again. The first may be taken
        // by an item that has another file here.
        let shape = Shape::of(&data, self.block());
        let name = server_names(file, self.extension(), shape.uid(), &hash).find(|n| !self.state.items.contains_key(n)).expect("there is no end of names");
        // If it is taken on the server, its item belongs to this file.
        self.unknown.by_name.insert(name.clone(), file.to_owned());
        let result = self.client.create(self.collection, &name, &data);
        self.sent(&name, file.to_owned(), (hash, &data), result, false, again)
    }

    fn sent(&mut self, name: &str, file: String, (hash, data): (Hash, &[u8]), result: Result<Option<String>>, anew: bool, again: &mut Vec<String>) -> Result<()> {
        match result {
            Ok(etag) => {
                self.count_on()?;
                if etag.is_none() {
                    // The server changed it while saving: take its version.
                    again.push(name.to_owned());
                }
                let uid = Shape::of(data, self.block()).uid().map(str::to_owned);
                self.files.add(&file);
                let old = self.state.items.get(name);
                let before = old.map(|k| k.hash).filter(|_| !anew);
                let tries = old.filter(|k| anew && !k.seen && k.hash == hash).map_or(1, |k| k.tries.saturating_add(1));
                self.just_sent.insert(name.to_owned());
                self.state.waits.remove(name);
                self.state.items.insert(name.to_owned(), Known { file: file.clone(), etag: etag.unwrap_or_default(), hash, uid, mine: true, seen: false, decided: None, before, tries, tried: seconds() });
                // Programs mostly do not wait for the disk. After a power cut an
                // old version would be here, and that would look like an edit.
                let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK;
                if let Ok(file) = OpenOptions::new().read(true).custom_flags(flags.bits() as i32).open(self.place.at(&file)) {
                    self.settled(file.sync_all())?;
                }
                self.place.has_changed();
                self.report.sent.push(file);
                self.done()
            }
            // Someone was faster: this is a change on both sides now. Some
            // servers say 404 when the item is gone.
            Err(Error::ChangedOnServer) => {
                again.push(name.to_owned());
                Ok(())
            }
            Err(Error::NotFound) if self.state.items.contains_key(name) && !anew => {
                again.push(name.to_owned());
                Ok(())
            }
            Err(Error::ServerFull) => {
                self.no_room = true;
                self.problem(file, ProblemReason::Server(Error::ServerFull), anew.then_some(name));
                Ok(())
            }
            Err(e) if about_one_item(&e) => {
                self.problem(file, server_problem(&e), anew.then_some(name));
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
                Ok(Look::File { data: None, .. }) => ProblemReason::TooLarge,
                Ok(Look::File { hash, data: Some(data) }) => {
                    let shape = Shape::of(&data, self.block());
                    if shape.whole && shape.is_single() {
                        self.still_here()?;
                        return Ok(Some((data, hash)));
                    }
                    if shape.whole { ProblemReason::SeveralItems } else { ProblemReason::NotAnItem }
                }
                Ok(Look::Missing) => ProblemReason::ChangedMeanwhile,
                Ok(Look::NotAFile) => ProblemReason::NotAFile,
                Err(e) => ProblemReason::Disk(e.kind()),
            }
        };
        self.problem(file.to_owned(), reason, None);
        Ok(None)
    }

    fn remove_here(&mut self, name: &str) -> Result<()> {
        let known = self.state.items[name].clone();
        self.still_here()?;
        self.count_on()?;
        match self.place.take_away(&known.file, &known.hash) {
            Ok(Taken::Done) => {
                self.state.here.count += usize::from(known.decided.is_none());
                self.report.removed_here.push(known.file);
                self.forget(name)
            }
            // Edited since the scan: the edit wins, at the next run.
            Ok(Taken::Edited) => {
                self.problem(known.file, ProblemReason::ChangedMeanwhile, Some(name));
                Ok(())
            }
            Ok(Taken::NotAFile) => {
                self.problem(known.file, ProblemReason::NotAFile, Some(name));
                Ok(())
            }
            Err(e) => self.disk_problem(known.file, e, Some(name)),
        }
    }

    fn remove_there(&mut self, name: &str, again: &mut Vec<String>) -> Result<()> {
        let known = self.state.items[name].clone();
        // In a collection that can only be read, the file comes back.
        if self.collection.read_only || known.etag.is_empty() {
            if !self.collection.read_only {
                self.problem(known.file, ProblemReason::NoVersions, None);
            }
            again.push(name.to_owned());
            return Ok(());
        }
        // Many programs save by removing and writing anew.
        if !matches!(self.place.look(&known.file), Ok(Look::Missing)) {
            self.problem(known.file, ProblemReason::ChangedMeanwhile, None);
            return Ok(());
        }
        if self.unreadable.contains(name) {
            self.problem(known.file, ProblemReason::NotDelivered, None);
            return Ok(());
        }
        self.still_here()?;
        self.keep_theirs(name, &known)?;
        match self.client.remove(self.collection, name, &known.etag) {
            Ok(()) | Err(Error::NotFound) => {
                self.state.server.count += usize::from(known.decided.is_none());
                self.report.removed_there.push(known.file);
                self.forget(name)
            }
            // Changed there in the meantime: the change wins.
            Err(Error::ChangedOnServer) => {
                again.push(name.to_owned());
                Ok(())
            }
            Err(e) if about_one_item(&e) => {
                self.problem(known.file, server_problem(&e), None);
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    fn forget(&mut self, name: &str) -> Result<()> {
        self.count_on()?;
        if let Some(known) = self.state.items.remove(name) {
            self.files.remove(&known.file);
        }
        self.state.waits.remove(name);
        self.done()
    }

    /// `left`: the item, when it is about a change on the server that is
    /// still to be dealt with.
    fn problem(&mut self, file: String, reason: ProblemReason, left: Option<&str>) {
        // The server knows nothing of a name that is lost.
        self.left.extend(left.filter(|name| !is_lost(name)).map(str::to_owned));
        self.report.problems.push(Problem { file, reason });
    }

    /// Trouble with one file does not stop the others; a full or read-only
    /// disk does.
    fn disk_problem(&mut self, file: String, e: std::io::Error, left: Option<&str>) -> Result<()> {
        if matches!(e.kind(), ErrorKind::StorageFull | ErrorKind::QuotaExceeded | ErrorKind::ReadOnlyFilesystem) {
            return Err(e.into());
        }
        if is_failing(&e) {
            return Err(self.mark.as_ref().map_or(e.kind().into(), |mark| mark.trust::<()>(Err(e)).unwrap_err()).into());
        }
        self.problem(file, ProblemReason::Disk(e.kind()), left);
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

    /// See [`Held::prove`].
    fn prove(&self) -> Result<()> {
        Ok(self.mark.as_ref().map_or(Ok(()), Held::prove)?)
    }

    fn settled(&self, result: std::io::Result<()>) -> Result<()> {
        match &self.mark {
            Some(mark) => mark.trust(result)?,
            None => result?,
        }
        Ok(())
    }

    fn save(&self) -> Result<()> {
        self.settled(self.place.settle_down())?;
        if self.counted {
            self.prove()?;
        }
        self.state.save()
    }

    /// The file for an item that is new here.
    fn file_name(&self, name: &str, uid: Option<&str>) -> String {
        let extension = self.extension();
        // A file made here whose item reached the server without this
        // computer learning of it, or from a lost state file. `keep`
        // compares the two.
        let by_uid = uid.and_then(|u| self.unknown.by_uid.get(u));
        let by_name = self.unknown.by_name.get(name).filter(|f| self.unknown.may_be(f, uid));
        // Some servers allow two items with one UID: then the name decides.
        let by_both = by_name.filter(|f| uid.is_some() && self.unknown.uids.get(*f).map(String::as_str) == uid);
        if let Some(file) = by_both.into_iter().chain(by_uid).chain(by_name).find(|f| !self.files.has(f)) {
            return file.clone();
        }
        // Only this very item gets this name, so it is from a lost state.
        let marked = marked(name, extension, 0);
        if self.there(&marked) == Some(true) && !self.files.has_like(&marked) && self.unknown.may_be(&marked, uid) {
            return marked;
        }
        // The same name only for the same name: every other one is marked,
        // so that a lost state finds each file's item again.
        let safe = safe(stem(name, extension));
        if format!("{safe}.{extension}") == name && !safe.is_empty() && self.is_free(name) {
            return name.to_owned();
        }
        self.marked_name(name)
    }

    fn marked_name(&self, name: &str) -> String {
        (0..).map(|n| marked(name, self.extension(), n)).find(|f| self.is_free(f)).expect("some number is free")
    }

    fn is_free(&self, file: &str) -> bool {
        !self.files.has_like(file) && self.there(file).is_none()
    }

    /// Whether something has this name, and whether it is a file.
    fn there(&self, file: &str) -> Option<bool> {
        self.place.folder.join(file).symlink_metadata().ok().map(|m| m.is_file())
    }
}

/// A collection's address, as short as a mark needs it and unreadable for
/// others.
pub(crate) fn collection_id(url: &str) -> String {
    hex(&hash(url.as_bytes()))[..32].to_owned()
}

pub(crate) fn new_id() -> Result<String> {
    let mut bytes = [0; 32];
    File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes))?;
    Ok(hex(&bytes)[..32].to_owned())
}

/// Trouble that may be about a single item. Some servers fail with 500 over
/// one they dislike; 502 and 504 come from a proxy, and then the server
/// itself is away.
pub(crate) fn about_one_item(e: &Error) -> bool {
    matches!(e, Error::Forbidden | Error::NotFound | Error::TooLarge | Error::Address(_) | Error::BadAnswer(_) | Error::Status(400..=501))
}

pub(crate) fn server_problem(e: &Error) -> ProblemReason {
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

/// A file name for an item whose own cannot be used or is taken.
fn marked(name: &str, extension: &str, n: usize) -> String {
    let (safe, mark) = (safe(stem(name, extension)), &hex(&hash(name.as_bytes()))[..12]);
    if n == 0 { format!("{safe}-{mark}.{extension}") } else { format!("{safe}-{mark}-{n}.{extension}") }
}

/// The names a file may get on the server, without end: its own, then others
/// for when that is taken or cannot be used. They depend only on the file's
/// name and its UID, or its contents if it has none.
fn server_names(file: &str, extension: &str, uid: Option<&str>, contents: &Hash) -> impl Iterator<Item = String> {
    let id = uid.map_or_else(|| hex(contents), str::to_owned);
    let start = safe(stem(file, extension));
    let (file, extension) = (file.to_owned(), extension.to_owned());
    let own = usable_name(&file).then(|| file.clone());
    own.into_iter().chain((0..).map(move |n: usize| format!("{start}-{}.{extension}", &hex(&hash(format!("here:{n}:{file}:{id}").as_bytes()))[..16])))
}

/// Whether a time is at most so many seconds ago. One that is still to come
/// is from a clock that was wrong.
pub(crate) fn within(time: u64, length: u64) -> bool {
    seconds().checked_sub(time).is_some_and(|age| age <= length)
}

/// Sorts items by their turn: those that failed before come last, and among
/// them in another order each second. After ten failures in a row a run gives
/// up, and the same ten would keep all others from their turn each time.
fn turn(failed: bool, name: &str) -> Option<Hash> {
    failed.then(|| turn_at(seconds(), name))
}

fn turn_at(now: u64, name: &str) -> Hash {
    hash(format!("{now} {name}").as_bytes())
}

/// What the server said about names that were missing somewhere.
#[derive(Default)]
struct Alive {
    /// With their tags.
    found: Vec<(String, Option<String>)>,
    /// It cannot say.
    unsure: Vec<String>,
    /// Those of them it was not even asked for.
    not_asked: Vec<String>,
    /// Why not all were asked for.
    gave_up: Option<Error>,
}

/// Items `peek` could not bring.
#[derive(Default)]
struct Unread {
    failed: HashSet<String>,
    /// After so many failures the rest was not tried.
    not_asked: HashSet<String>,
    gave_up: Option<Error>,
}

/// An item on the server, with its contents if there was room.
struct Peek {
    name: String,
    etag: String,
    uid: Option<String>,
    /// One complete item.
    whole: bool,
    hash: Hash,
    data: Option<Vec<u8>>,
}

impl Peek {
    fn into_item(self) -> Option<(String, Item)> {
        let etag = Some(self.etag).filter(|e| !e.is_empty());
        Some((self.name.clone(), Item { name: self.name, etag, data: self.data? }))
    }
}

/// Stands in the state for the name of an item whose own is somebody else's
/// on the server now. No item there can have it: see `usable_name`.
fn lost_name(name: &str, taken: impl Fn(&str) -> bool) -> String {
    let mut lost = format!("\u{1}{name}");
    while taken(&lost) {
        lost.insert(0, '\u{1}');
    }
    lost
}

fn is_lost(name: &str) -> bool {
    name.starts_with('\u{1}')
}

impl Known {
    /// The server has the version this computer knows or, if the last one
    /// sent did not arrive, the one before.
    fn is_still(&self, item: &Peek) -> bool {
        !item.etag.is_empty() && (item.hash == self.hash || !self.seen && self.before == Some(item.hash))
    }

    fn found(&mut self, item: &Peek) {
        self.mine &= self.hash == item.hash;
        (self.etag, self.hash, self.seen, self.before, self.tries) = (item.etag.clone(), item.hash, true, None, 0);
    }
}

/// For each of `these`, by contents and UID, the place of at most one of
/// `those`: first of all that have the same contents, then of those with the
/// same UID.
fn pair<'a>(these: impl Iterator<Item = (Hash, Option<&'a str>)>, those: impl Iterator<Item = (Hash, Option<&'a str>)>) -> Vec<Option<usize>> {
    let mut by_hash: HashMap<Hash, Vec<usize>> = HashMap::new();
    let mut by_uid: HashMap<&str, Vec<usize>> = HashMap::new();
    let those: Vec<_> = those.collect();
    // From the back, so that the first is taken first.
    for (at, (hash, uid)) in those.iter().enumerate().rev() {
        by_hash.entry(*hash).or_default().push(at);
        if let Some(uid) = uid {
            by_uid.entry(uid).or_default().push(at);
        }
    }
    let these: Vec<_> = these.collect();
    let mut found: Vec<Option<usize>> = these.iter().map(|(hash, _)| by_hash.get_mut(hash)?.pop()).collect();
    let mut used: HashSet<usize> = found.iter().flatten().copied().collect();
    for ((_, uid), found) in these.iter().zip(&mut found) {
        let Some(left) = uid.and_then(|uid| by_uid.get_mut(uid)).filter(|_| found.is_none()) else { continue };
        while let Some(at) = left.pop() {
            if used.insert(at) {
                *found = Some(at);
                break;
            }
        }
    }
    found
}

/// Whether so many removals within a day are more than a person mostly makes.
pub(crate) fn unusual(removals: usize, of: usize) -> bool {
    removals >= 5 && removals * 4 > of || removals >= 3 && removals * 2 > of || removals >= MANY
}

/// Since when the clock has run without a jump, and its last time.
pub(crate) fn clock_after((since, last): (u64, u64), now: u64) -> (u64, u64) {
    let jumped = now.checked_sub(last).is_none_or(|passed| passed > CLOCK_JUMP);
    (if jumped { now } else { since }, now)
}

impl State {
    fn look_at_clock(&mut self, now: u64) {
        self.clock = clock_after(self.clock, now);
    }

    /// A run looks at the server. Between two that do a day counts at most:
    /// the computer was off, or its clock was wrong.
    fn look(&mut self, now: u64) {
        let (looking, last) = self.looking;
        self.looking = (looking + now.saturating_sub(last).min(DAY), now);
    }

    /// Whether a week of looking has not passed since then.
    fn is_early(&self, since: u64) -> bool {
        self.looking.0.saturating_sub(since) < WEEK
    }

    fn removed(&mut self, side: Side) -> &mut Removed {
        match side {
            Side::ThisComputer => &mut self.here,
            Side::Server => &mut self.server,
        }
    }

    /// Whether this is the folder of the last time, as it was then. The
    /// mark is written before the state, so it may be one ahead.
    fn is_folder(&self, mark: Option<&Mark>) -> bool {
        matches!((&self.folder, mark), (Some((id, count)), Some(m)) if m.id == *id && (m.count == *count || m.count == count + 1))
    }

    fn new(path: &Path, url: &str) -> Self {
        Self {
            path: path.to_owned(),
            url: url.to_owned(),
            token: None,
            items: BTreeMap::new(),
            folder: None,
            last_success: None,
            last_whole_list: 0,
            left: BTreeSet::new(),
            names_removals: false,
            last_error: None,
            question: None,
            problems: Vec::new(),
            here: Removed::default(),
            server: Removed::default(),
            clock: (0, 0),
            copies_dropped: None,
            unread: BTreeMap::new(),
            waits: BTreeMap::new(),
            looking: (0, 0),
        }
    }

    /// Without `url`, the state of whichever collection it is.
    fn load(path: &Path, url: Option<&str>) -> Result<Self> {
        const BROKEN: Error = Error::State("it is damaged");
        let mut state = Self::new(path, url.unwrap_or_default());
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
        state.folder = text(&json["folder"]["id"]).zip(json["folder"]["count"].as_u64());
        state.last_whole_list = json["last_whole_list"].as_u64().unwrap_or(0);
        state.left = json["left"].as_array().into_iter().flatten().filter_map(text).collect();
        state.names_removals = json["names_removals"] == true;
        state.last_success = json["last_success"].as_u64();
        state.copies_dropped = json["copies_dropped"].as_u64();
        let times = |what: &str| json[what].as_object().into_iter().flatten().filter_map(|(name, since)| Some((name.clone(), since.as_u64()?))).collect();
        state.looking = (json["looking"]["seconds"].as_u64().unwrap_or(0), json["looking"]["last"].as_u64().unwrap_or(0));
        (state.unread, state.waits) = (times("unread"), times("waits"));
        // Older states have times of the day there: they begin anew.
        state.unread.values_mut().chain(state.waits.values_mut()).for_each(|since| *since = (*since).min(state.looking.0));
        state.clock = (json["clock"]["since"].as_u64().unwrap_or(0), json["clock"]["last"].as_u64().unwrap_or(0));
        state.last_error = text(&json["last_error"]["code"]).zip(json["last_error"]["at"].as_u64());
        let asked = &json["question"];
        let side = match asked["side"].as_str() {
            Some("server") => Some(Side::Server),
            Some("this-computer") => Some(Side::ThisComputer),
            _ => None,
        };
        if let (Some(side), Some(removed), Some(total)) = (side, count(&asked["removed"]), count(&asked["total"])) {
            let names = asked["items"].as_array().into_iter().flatten().filter_map(text).collect();
            state.question = Some((Question { side, removed, total }, names));
        }
        for problem in json["problems"].as_array().into_iter().flatten().take(MAX_PROBLEMS) {
            if let (Some(file), Some(code)) = (text(&problem["file"]), text(&problem["code"])) {
                state.problems.push(StoredProblem { file, code });
            }
        }
        for (key, side) in [("removed_here", Side::ThisComputer), ("removed_there", Side::Server)] {
            let past = &json[key];
            *state.removed(side) = Removed { since: past["since"].as_u64().unwrap_or(0), of: count(&past["of"]).unwrap_or(0), count: count(&past["count"]).unwrap_or(0) };
        }
        let mut files = HashSet::new();
        for (name, item) in json["items"].as_object().ok_or(BROKEN)? {
            let file = text(&item["file"]).ok_or(BROKEN)?;
            // The state decides which files are replaced and removed.
            if file.contains('/') || file.starts_with('.') || file.is_empty() || !files.insert(file.clone()) {
                return Err(BROKEN);
            }
            let hash = |v: &Value| text(v).and_then(|h| Fingerprint::parse(&h)).map(|h| h.0);
            let (hash, before) = (hash(&item["sha256"]).ok_or(BROKEN)?, hash(&item["before"]));
            let decided = match item["decided"].as_str() {
                Some("remove-here") => Some(Decided::Remove(Side::ThisComputer)),
                Some("remove-there") => Some(Decided::Remove(Side::Server)),
                Some("restore") => Some(Decided::Restore),
                _ => None,
            };
            let known = Known { file, etag: text(&item["etag"]).ok_or(BROKEN)?, hash, uid: text(&item["uid"]), mine: item["mine"] == true, seen: item["seen"] != false, decided, before, tries: item["tries"].as_u64().map_or(0, |n| n.min(1000) as u32), tried: item["tried"].as_u64().unwrap_or(0) };
            state.items.insert(name.clone(), known);
        }
        Ok(state)
    }

    fn save(&self) -> Result<()> {
        let item = |k: &Known| {
            let mut row = json!({ "file": k.file, "etag": k.etag, "sha256": hex(&k.hash) });
            if let Some(uid) = &k.uid {
                row["uid"] = uid.as_str().into();
            }
            if k.mine {
                row["mine"] = true.into();
            }
            if !k.seen {
                row["seen"] = false.into();
                row["tries"] = k.tries.into();
                row["tried"] = k.tried.into();
                if let Some(before) = &k.before {
                    row["before"] = hex(before).into();
                }
            }
            match k.decided {
                None => {}
                Some(Decided::Remove(Side::ThisComputer)) => row["decided"] = "remove-here".into(),
                Some(Decided::Remove(Side::Server)) => row["decided"] = "remove-there".into(),
                Some(Decided::Restore) => row["decided"] = "restore".into(),
            }
            row
        };
        let items: serde_json::Map<String, Value> = self.items.iter().map(|(name, k)| (name.clone(), item(k))).collect();
        let error = self.last_error.as_ref().map(|(code, at)| json!({ "code": code, "at": at }));
        let question = self.question.as_ref().map(|(q, names)| json!({ "side": if q.side == Side::Server { "server" } else { "this-computer" }, "removed": q.removed, "total": q.total, "items": names }));
        let problems: Vec<Value> = self.problems.iter().map(|p| json!({ "file": p.file, "code": p.code })).collect();
        let removed = |r: &Removed| json!({ "since": r.since, "of": r.of, "count": r.count });
        let folder = self.folder.as_ref().map(|(id, count)| json!({ "id": id, "count": count }));
        let json = json!({
            "version": 1,
            "collection": self.url,
            "token": self.token,
            "folder": folder,
            "last_whole_list": if self.last_whole_list == LIST_WANTED { 0 } else { self.last_whole_list },
            "left": self.left,
            "names_removals": self.names_removals,
            "last_success": self.last_success,
            "clock": { "since": self.clock.0, "last": self.clock.1 },
            "copies_dropped": self.copies_dropped,
            "unread": self.unread,
            "waits": self.waits,
            "looking": { "seconds": self.looking.0, "last": self.looking.1 },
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

    /// A week of looking: not of a computer that is off or of a clock that
    /// jumps, but nothing that was waited is lost.
    #[test]
    fn what_counts_as_waited() {
        let start = 1_800_000_000;
        let day = DAY as f64;
        // Days from one look to the next, and the days waited after the last.
        for (gaps, waited) in [(&[1.0, 1.0, 0.5][..], 2.5), (&[30.0], 1.0), (&[10.0], 1.0), (&[3.0, -20.0, 0.5], 1.5), (&[20.0, 0.25, 20.0, 0.25], 2.5), (&[-400.0, 400.0], 1.0)] {
            let mut state = State::new(Path::new("/nowhere"), "");
            state.look(start);
            let (since, mut now) = (state.looking.0, start);
            for gap in gaps {
                now = now.checked_add_signed((gap * day) as i64).unwrap();
                state.look(now);
            }
            assert_eq!(state.looking.0 - since, (waited * day) as u64, "{gaps:?}");
        }
        let mut state = State::new(Path::new("/nowhere"), "");
        state.look(start);
        let since = state.looking.0;
        for days in 1..=7 {
            assert!(state.is_early(since), "{days}");
            state.look(start + days * DAY);
        }
        assert!(!state.is_early(since));
    }

    /// Each time others come first, or the same would wait for ever.
    #[test]
    fn everybody_has_a_turn() {
        assert_eq!(turn(false, "a"), None);
        let first = |now| (0..40).map(|n| n.to_string()).min_by_key(|name| turn_at(now, name)).unwrap();
        assert!((0..400).map(first).collect::<BTreeSet<_>>().len() > 35);
        let now = turn(true, "a");
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert_ne!(turn(true, "a"), now);
    }

    #[test]
    fn another_uid_everywhere() {
        let item = b"BEGIN:VCALENDAR\r\nUID:long\r\n er\r\nSUMMARY:UID:x \xe9\r\n folded\r\nUID;X=1:long\r\n\ter\r\nEND:VCALENDAR\r\n";
        let new = b"BEGIN:VCALENDAR\r\nUID:n\r\nSUMMARY:UID:x \xe9\r\n folded\r\nUID:n\r\nEND:VCALENDAR\r\n";
        assert_eq!(with_uid(item, "n"), new);
        let without = b"BEGIN:VCALENDAR\nSUMMARY:UID:x \xe9\n folded\nEND:VCALENDAR\n";
        assert!(same_but_uid(item, new) && same_but_uid(item, without) && !same_but_uid(item, b"BEGIN:VCALENDAR\r\nUID:n\r\nEND:VCALENDAR\r\n"));
    }

    #[test]
    fn names_for_the_server() {
        let names = |file, uid| server_names(file, "ics", uid, &[0; 32]).take(3).collect::<Vec<_>>();
        let lunch = names("Team lunch.ics", Some("a"));
        assert_eq!(lunch[0], "Team lunch.ics");
        assert!(lunch[1] != lunch[2] && lunch[1] != names("Team lunch.ics", Some("b"))[1] && lunch[1] != names("Team lunch.ics", None)[1]);
        let odd = names("a\u{1}b.ics", Some("a"));
        assert!(odd.iter().all(|n| usable_name(n) && n.starts_with("a_b-")));
    }
}
