// SPDX-License-Identifier: GPL-3.0-or-later
//! What is known about a tree of files from the last sync, and what is in the
//! folder now.
//!
//! The state is a journal: one line for each change, so that a sync of a
//! hundred thousand files does not write them all again for every fifty. A
//! line holds the start of its own hash. One cut off by a power cut at the end is
//! as good as never written; one that is wrong anywhere else means that the
//! file is damaged.
//!
//! Each file and folder has a number and knows its folder by that, so a
//! folder that is renamed is one line, however much is in it.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::{CWD, Mode, OFlags, openat};
use rustix::path::Arg;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::error::{Error, Fingerprint, Result};
use crate::files::{Hash, hex, replace_own};
use crate::http::Cancel;

/// The note with the next number to be given.
const NEXT: &str = "next";
/// The folder that is synced. Every other number is larger.
pub(crate) const ROOT: u64 = 0;
/// Folders inside folders.
pub(crate) const MAX_DEPTH: usize = 100;
/// A file changed again so soon after it was read may look the same. Clocks
/// move in steps, on some disks of two seconds. And what a program writes
/// through a mapping moves the times only once until the page is written to
/// the disk, for which the system takes half a minute or a little more.
const SETTLED: i128 = 60_000_000_000;

/// The number of a file or folder on its disk, to compare with what the state
/// has. A FAT disk has none: the system gives them out anew, from the first,
/// when the disk was taken out or the computer started again.
#[cfg(not(feature = "pretend-new-numbers"))]
pub(crate) fn number_on_disk(inode: u64) -> u64 {
    inode
}

#[cfg(feature = "pretend-new-numbers")]
thread_local!(static NUMBERS: std::cell::RefCell<std::collections::HashMap<u64, u64>> = Default::default());

#[cfg(feature = "pretend-new-numbers")]
pub(crate) fn number_on_disk(inode: u64) -> u64 {
    NUMBERS.with_borrow_mut(|all| {
        let next = all.len() as u64 + 1;
        *all.entry(inode).or_insert(next)
    })
}

/// Stands in tests for a disk that is put in anew.
#[cfg(feature = "pretend-new-numbers")]
pub(crate) fn new_numbers() {
    NUMBERS.with_borrow_mut(std::collections::HashMap::clear);
}

/// What a file looks like without reading it. A change of the contents sets
/// `changed`, but see `SETTLED`, and programs cannot set it back.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Stamp {
    pub size: u64,
    /// Nanoseconds since 1970, as `changed`.
    pub modified: i128,
    pub changed: i128,
    pub inode: u64,
}

impl Stamp {
    pub fn of(m: &Metadata) -> Self {
        let time = |s: i64, n: i64| i128::from(s) * 1_000_000_000 + i128::from(n);
        Self { size: m.len(), modified: time(m.mtime(), m.mtime_nsec()), changed: time(m.ctime(), m.ctime_nsec()), inode: number_on_disk(m.ino()) }
    }

    /// From a disk that knows whole seconds only, most likely.
    pub fn is_coarse(&self) -> bool {
        self.changed % 1_000_000_000 == 0
    }

    /// The stamp of a file that is as it was at `before`, if it is worth
    /// keeping.
    pub fn if_settled(before: &Metadata, file: &File) -> io::Result<Option<Self>> {
        Ok(settled(before, file, SystemTime::now())?.flatten())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum What {
    Folder {
        /// The server's tag of the folder when all below it was dealt with.
        /// With the same tag nothing below it changed there.
        done: Option<String>,
        /// Its number on this disk.
        inode: Option<u64>,
    },
    File {
        hash: Hash,
        /// `None`: read it, whatever it looks like.
        stamp: Option<Stamp>,
        etag: String,
        /// The server was seen to have it, not only said that it took it.
        seen: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Node {
    pub parent: u64,
    pub name: String,
    /// The server's number for it.
    pub id: Option<String>,
    pub what: What,
}

/// The state file.
pub(crate) struct Tree {
    path: PathBuf,
    /// The address of the folder on the server.
    root: String,
    nodes: BTreeMap<u64, Node>,
    inside: HashMap<u64, BTreeMap<String, u64>>,
    /// Anything else to be remembered, by name.
    notes: BTreeMap<String, Value>,
    next: u64,
    /// Lines not written yet.
    waiting: String,
    /// Lines in the file; 0 when it must be written anew.
    lines: usize,
}

const DAMAGED: Error = Error::State("it is damaged");

impl Tree {
    /// Reads the state, or starts one that is written at the first `save`.
    /// Without `root`, the state of whichever folder it is.
    pub fn load(path: &Path, root: Option<&str>) -> Result<Self> {
        let mut tree = Self { path: path.to_owned(), root: root.unwrap_or_default().to_owned(), nodes: BTreeMap::new(), inside: HashMap::new(), notes: BTreeMap::new(), next: ROOT + 1, waiting: String::new(), lines: 0 };
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(tree),
            Err(e) => return Err(e.into()),
        };
        let mut lines: Vec<&[u8]> = bytes.split(|b| *b == b'\n').collect();
        // After the last line end: nothing, or a line cut off.
        let cut = lines.pop().is_some_and(|l| !l.is_empty());
        let count = lines.len();
        let mut good = Vec::with_capacity(count);
        for (n, line) in lines.into_iter().enumerate() {
            match unseal(line) {
                Some(line) => good.push(line),
                // A power cut can leave zeros where the last line should be.
                None if n + 1 == count && n > 0 => break,
                None => return Err(DAMAGED),
            }
        }
        let torn = cut || good.len() < count;
        let mut good = good.into_iter();
        let head = good.next().ok_or(DAMAGED)?;
        if head["version"] != 1 || head["what"] != "hewn-sync files" {
            return Err(Error::State("it is from another version"));
        }
        let its = head["root"].as_str().ok_or(DAMAGED)?;
        if root.is_some_and(|root| root != its) {
            return Err(Error::State("it belongs to another folder"));
        }
        tree.root = its.to_owned();
        for line in good {
            tree.replay(&line).ok_or(DAMAGED)?;
        }
        tree.check()?;
        // Never write after half a line.
        tree.lines = if torn { 0 } else { count };
        Ok(tree)
    }

    fn replay(&mut self, line: &Value) -> Option<()> {
        if let Some(name) = line["note"].as_str() {
            if name == NEXT {
                self.next = self.next.max(line["is"].as_u64()?);
            }
            self.notes.insert(name.to_owned(), line["is"].clone());
        } else if let Some(number) = line["gone"].as_u64() {
            self.take_out(number)?;
        } else {
            let number = line["put"].as_u64().filter(|n| *n > ROOT)?;
            self.put_in(number, read_node(line)?)?;
        }
        Some(())
    }

    /// Every node hangs in a folder that is there, and none in itself.
    fn check(&self) -> Result<()> {
        for number in self.nodes.keys() {
            self.names(*number).ok_or(DAMAGED)?;
        }
        Ok(())
    }

    fn put_in(&mut self, number: u64, node: Node) -> Option<()> {
        if let Some(old) = self.nodes.get(&number) {
            self.inside.get_mut(&old.parent)?.remove(&old.name);
        }
        let taken = self.inside.entry(node.parent).or_default().insert(node.name.clone(), number);
        self.nodes.insert(number, node);
        self.next = self.next.max(number.checked_add(1)?);
        // Two with one name cannot be.
        taken.is_none().then_some(())
    }

    fn take_out(&mut self, number: u64) -> Option<()> {
        if self.inside.get(&number).is_some_and(|i| !i.is_empty()) {
            return None;
        }
        let node = self.nodes.remove(&number)?;
        self.inside.get_mut(&node.parent)?.remove(&node.name);
        self.inside.remove(&number);
        Some(())
    }

    pub fn get(&self, number: u64) -> Option<&Node> {
        self.nodes.get(&number)
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = (u64, &Node)> {
        self.nodes.iter().map(|(number, node)| (*number, node))
    }

    /// What is known directly inside a folder.
    pub fn inside(&self, folder: u64) -> impl Iterator<Item = (&str, u64)> {
        self.inside.get(&folder).into_iter().flatten().map(|(name, number)| (name.as_str(), *number))
    }

    pub fn find(&self, folder: u64, name: &str) -> Option<u64> {
        self.inside.get(&folder)?.get(name).copied()
    }

    /// The names from the top down to it. `None` when it hangs nowhere.
    pub fn names(&self, mut number: u64) -> Option<Vec<&str>> {
        let mut names = Vec::new();
        while number != ROOT {
            let node = self.nodes.get(&number)?;
            names.push(node.name.as_str());
            if names.len() > MAX_DEPTH + 1 || node.parent != ROOT && !matches!(self.nodes.get(&node.parent)?.what, What::Folder { .. }) {
                return None;
            }
            number = node.parent;
        }
        names.reverse();
        Some(names)
    }

    /// How many levels there are below it.
    pub fn height(&self, number: u64) -> usize {
        let mut level: Vec<u64> = self.inside(number).map(|(_, n)| n).collect();
        let mut height = 0;
        while !level.is_empty() {
            height += 1;
            level = level.into_iter().flat_map(|n| self.inside(n)).map(|(_, n)| n).collect();
        }
        height
    }

    /// Forgets everything but the notes, and of those what was decided about
    /// files.
    pub fn clear(&mut self) {
        for name in ["question", "remove", "restore", "mine", "theirs", "held"] {
            self.notes.remove(name);
        }
        self.nodes.clear();
        self.inside.clear();
        // Written anew at the next `save`.
        self.lines = 0;
    }

    pub fn note(&self, name: &str) -> &Value {
        self.notes.get(name).unwrap_or(&Value::Null)
    }

    pub fn set_note(&mut self, name: &str, value: Value) {
        if self.note(name) != &value {
            self.write(&json!({ "note": name, "is": value }));
            self.notes.insert(name.to_owned(), value);
        }
    }

    pub fn add(&mut self, node: Node) -> u64 {
        let number = self.next;
        self.set(number, node);
        number
    }

    /// Changes what is known of one, also its name or folder. The caller
    /// sees to it that the name is free there. If it is not, nothing changes:
    /// a state with two of one name could never be read again.
    pub fn set(&mut self, number: u64, node: Node) {
        if self.nodes.get(&number) == Some(&node) {
            return;
        }
        if self.find(node.parent, &node.name).is_some_and(|other| other != number) {
            debug_assert!(false, "two with one name");
            return;
        }
        self.write(&show_node(number, &node));
        self.put_in(number, node);
    }

    /// Forgets one. A folder must be empty.
    pub fn forget(&mut self, number: u64) {
        let empty = self.take_out(number).is_some();
        debug_assert!(empty, "something is in it");
        if empty {
            self.write(&json!({ "gone": number }));
        }
    }

    fn write(&mut self, line: &Value) {
        self.waiting.push_str(&seal(line));
        self.lines += usize::from(self.lines > 0);
    }

    /// Makes all changes so far last. Call it after what they tell of is
    /// safe on the disk.
    pub fn save(&mut self) -> Result<()> {
        // Now and then without the lines that later ones made useless.
        if self.lines == 0 || self.lines > 2 * (self.nodes.len() + self.notes.len()) + 1000 {
            // A number is never given twice, also when the last ones are gone:
            // decisions name files by number.
            self.notes.insert(NEXT.to_owned(), self.next.into());
            let mut all = seal(&json!({ "version": 1, "what": "hewn-sync files", "root": self.root }));
            self.notes.iter().for_each(|(name, value)| all.push_str(&seal(&json!({ "note": name, "is": value }))));
            self.nodes.iter().for_each(|(number, node)| all.push_str(&seal(&show_node(*number, node))));
            // If this fails, nobody knows which file is there: then all is
            // written anew the next time, too.
            self.lines = 0;
            replace_own(&self.path, all.as_bytes())?;
            self.lines = 1 + self.notes.len() + self.nodes.len();
        } else if !self.waiting.is_empty() {
            let written = OpenOptions::new().append(true).custom_flags(OFlags::NOFOLLOW.bits() as i32).open(&self.path).and_then(|mut file| {
                file.write_all(self.waiting.as_bytes())?;
                file.sync_all()
            });
            if let Err(e) = written {
                // Part of it may be there: write all anew the next time.
                self.lines = 0;
                return Err(e.into());
            }
        }
        self.waiting.clear();
        Ok(())
    }
}

/// `HASH JSON`, with a line end.
fn seal(line: &Value) -> String {
    let text = line.to_string();
    format!("{} {text}\n", mark(text.as_bytes()))
}

fn unseal(line: &[u8]) -> Option<Value> {
    let (its, text) = line.split_at_checked(17)?;
    (its[16] == b' ' && its[..16] == *mark(text).as_bytes()).then(|| serde_json::from_slice(text).ok())?
}

fn mark(text: &[u8]) -> String {
    hex(&Sha256::digest(text).into())[..16].to_owned()
}

fn show_node(number: u64, node: &Node) -> Value {
    let mut line = json!({ "put": number, "in": node.parent, "name": node.name });
    if let Some(id) = &node.id {
        line["id"] = id.as_str().into();
    }
    match &node.what {
        What::Folder { done, inode } => {
            line["folder"] = true.into();
            if let Some(inode) = inode {
                line["inode"] = (*inode).into();
            }
            if let Some(done) = done {
                line["done"] = done.as_str().into();
            }
        }
        What::File { hash, stamp, etag, seen } => {
            line["sha256"] = hex(hash).into();
            line["etag"] = etag.as_str().into();
            if !seen {
                line["seen"] = false.into();
            }
            if let Some(s) = stamp {
                line["stamp"] = json!([s.size, s.modified.to_string(), s.changed.to_string(), s.inode]);
            }
        }
    }
    line
}

fn read_node(line: &Value) -> Option<Node> {
    let text = |v: &Value| v.as_str().map(str::to_owned);
    let name = text(&line["name"]).filter(|n| usable_here(n))?;
    let what = if line["folder"] == true {
        What::Folder { done: text(&line["done"]), inode: line["inode"].as_u64() }
    } else {
        let stamp = line["stamp"].as_array().and_then(|s| Some(Stamp { size: s.first()?.as_u64()?, modified: s.get(1)?.as_str()?.parse().ok()?, changed: s.get(2)?.as_str()?.parse().ok()?, inode: s.get(3)?.as_u64()? }));
        What::File { hash: Fingerprint::parse(line["sha256"].as_str()?)?.0, stamp, etag: text(&line["etag"])?, seen: line["seen"] != false }
    };
    Some(Node { parent: line["in"].as_u64()?, name, id: text(&line["id"]), what })
}

/// Whether a file here may have this name, whoever it comes from. It also
/// keeps the state, which decides what is replaced and removed, from naming
/// anything outside its folder.
pub(crate) fn usable_here(name: &str) -> bool {
    !name.is_empty() && name.len() <= 255 && name != "." && name != ".." && !name.contains(|c: char| c == '/' || c.is_control())
}

/// What programs keep for a moment while they work, and what is ours.
pub(crate) fn passing(name: &str) -> bool {
    name.starts_with(".hewn-sync") || name.starts_with(".~lock.") && name.ends_with('#') || name.starts_with("~$") || name.starts_with(".nfs") || name.starts_with(".Trash-") || [".part", ".crdownload", ".swp"].iter().any(|end| name.ends_with(end))
}

/// Something in the folder now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Found {
    Folder { inode: u64 },
    File { hash: Hash, stamp: Option<Stamp> },
    /// There, but not to be synced or not to be read. Nothing may be done
    /// about it or anything below it, on either side.
    Blocked(Why),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Why {
    /// A link, a pipe, a device.
    NotAFile,
    /// Another drive is there.
    OtherDrive,
    Name,
    TooDeep,
    /// Written while it was read.
    Changing,
    Disk(ErrorKind),
}

/// The folder as it is now, by path. Names in a path are parted by `/`, which
/// no name can hold.
pub(crate) type Here = BTreeMap<String, Found>;

/// Looks at everything in the folder. Only files that do not look like the
/// last time are read.
pub(crate) fn look_around(folder: &Path, tree: &Tree, max: usize, cancel: &Cancel) -> Result<Here> {
    let root = folder.symlink_metadata()?;
    if !root.is_dir() {
        return Err(Error::Disk(ErrorKind::NotADirectory));
    }
    let top = open_folder(CWD, folder)?;
    let mut here = Here::new();
    let mut open = vec![(String::new(), Some(ROOT), 0)];
    while let Some((path, known, depth)) = open.pop() {
        // By way of the open folders above it: one that was exchanged for a
        // link since it was seen leads nowhere.
        let folder = match below(&top, &path) {
            Ok(folder) => folder,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                here.remove(&path);
                continue;
            }
            Err(e) => {
                let link = e.kind() == ErrorKind::NotADirectory || e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error());
                here.insert(path, Found::Blocked(if link { Why::NotAFile } else { Why::Disk(e.kind()) }));
                continue;
            }
        };
        let entries = match fs::read_dir(path_of(&folder)).and_then(Iterator::collect::<io::Result<Vec<_>>>) {
            Ok(entries) => entries,
            // The top must be read, or everything would look removed.
            Err(e) if depth == 0 => return Err(e.into()),
            // Removed just now: so it is not here.
            Err(e) if e.kind() == ErrorKind::NotFound => {
                here.remove(&path);
                continue;
            }
            Err(e) => {
                here.insert(path, Found::Blocked(Why::Disk(e.kind())));
                continue;
            }
        };
        for entry in entries {
            cancel.check()?;
            let raw = entry.file_name();
            let shown = raw.to_string_lossy();
            if passing(&shown) {
                continue;
            }
            let inner = if path.is_empty() { shown.to_string() } else { format!("{path}/{shown}") };
            let known = known.and_then(|k| tree.find(k, &shown));
            let found = match entry.path().symlink_metadata() {
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => Found::Blocked(Why::Disk(e.kind())),
                Ok(_) if raw.to_str().is_none_or(|n| !usable_here(n)) => Found::Blocked(Why::Name),
                Ok(m) if m.is_dir() && m.dev() != root.dev() => Found::Blocked(Why::OtherDrive),
                Ok(m) if m.is_dir() && depth + 1 >= MAX_DEPTH => Found::Blocked(Why::TooDeep),
                Ok(m) if m.is_dir() => {
                    open.push((inner.clone(), known, depth + 1));
                    Found::Folder { inode: number_on_disk(m.ino()) }
                }
                Ok(m) if m.is_file() => match known.and_then(|k| tree.get(k)).map(|n| &n.what) {
                    Some(What::File { hash, stamp: Some(stamp), .. }) if *stamp == Stamp::of(&m) => Found::File { hash: *hash, stamp: Some(*stamp) },
                    _ => match read_through(&entry.path(), cancel)? {
                        Some(found) => found,
                        None => continue,
                    },
                },
                Ok(_) => Found::Blocked(Why::NotAFile),
            };
            here.insert(inner, found);
            if here.len() > max {
                return Err(Error::TooLarge);
            }
        }
    }
    Ok(here)
}

/// Opens a folder, and not what a link points to.
pub(crate) fn open_folder(around: impl AsFd, name: impl Arg) -> io::Result<OwnedFd> {
    Ok(openat(around, name, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())?)
}

/// The same for one further down, name by name.
pub(crate) fn below(top: &OwnedFd, path: &str) -> io::Result<OwnedFd> {
    let mut folder = open_folder(top, ".")?;
    for name in path.split('/').filter(|name| !name.is_empty()) {
        folder = open_folder(&folder, name)?;
    }
    Ok(folder)
}

/// The path of an open folder. It stays right when the folder is moved.
pub(crate) fn path_of(folder: &OwnedFd) -> PathBuf {
    // The dot makes it the folder, not a link to it.
    format!("/proc/self/fd/{}/.", folder.as_raw_fd()).into()
}

/// Reads a file for its hash. `None` when it is gone.
pub(crate) fn read_through(path: &Path, cancel: &Cancel) -> Result<Option<Found>> {
    let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let mut file = match OpenOptions::new().read(true).custom_flags(flags.bits() as i32).open(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) if e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) => return Ok(Some(Found::Blocked(Why::NotAFile))),
        Err(e) => return Ok(Some(Found::Blocked(Why::Disk(e.kind())))),
        Ok(file) => file,
    };
    let mut hash_it = || -> io::Result<Option<Found>> {
        let before = file.metadata()?;
        if !before.is_file() {
            return Ok(Some(Found::Blocked(Why::NotAFile)));
        }
        let (mut sha, mut piece) = (Sha256::new(), vec![0; 256 << 10]);
        loop {
            if cancel.check().is_err() {
                return Ok(None);
            }
            match file.read(&mut piece) {
                Ok(0) => break,
                Ok(n) => sha.update(&piece[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(Some(match settled(&before, &file, SystemTime::now())? {
            None => Found::Blocked(Why::Changing),
            Some(stamp) => Found::File { hash: sha.finalize().into(), stamp },
        }))
    };
    let found = hash_it().unwrap_or_else(|e| Some(Found::Blocked(Why::Disk(e.kind()))));
    cancel.check()?;
    Ok(found)
}

/// `None` when the file changed since `before`. Its stamp is not worth
/// keeping when it changed so lately that another change might not show.
fn settled(before: &Metadata, file: &File, now: SystemTime) -> io::Result<Option<Option<Stamp>>> {
    let stamp = Stamp::of(&file.metadata()?);
    if stamp != Stamp::of(before) {
        return Ok(None);
    }
    let now = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as i128);
    Ok(Some(Some(stamp).filter(|s| now - s.changed > SETTLED)))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Room(PathBuf);

    impl Room {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("hewn-sync-tree-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(path.join("folder")).unwrap();
            Self(path)
        }

        fn state(&self) -> PathBuf {
            self.0.join("state")
        }

        fn load(&self) -> Result<Tree> {
            Tree::load(&self.state(), Some("https://example.com/files/"))
        }

        fn at(&self, path: &str) -> PathBuf {
            self.0.join("folder").join(path)
        }

        fn look(&self, tree: &Tree) -> Here {
            look_around(&self.0.join("folder"), tree, 1000, &Cancel::default()).unwrap()
        }
    }

    impl Drop for Room {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn folder(parent: u64, name: &str) -> Node {
        Node { parent, name: name.into(), id: Some("7".into()), what: What::Folder { done: Some("\"t\"".into()), inode: Some(u64::MAX) } }
    }

    fn file(parent: u64, name: &str) -> Node {
        let stamp = Stamp { size: 5, modified: -1, changed: 1_700_000_000_123_456_789, inode: u64::MAX };
        Node { parent, name: name.into(), id: None, what: What::File { hash: [7; 32], stamp: Some(stamp), etag: "\"e\"".into(), seen: false } }
    }

    fn same(a: &Tree, b: &Tree) -> bool {
        a.nodes == b.nodes && a.notes == b.notes
    }

    #[test]
    fn the_state_is_read_as_it_was_written() {
        let room = Room::new("state");
        let mut tree = room.load().unwrap();
        let a = tree.add(folder(ROOT, "Träume & \"more\""));
        let b = tree.add(folder(a, "inner"));
        let c = tree.add(file(b, "c.txt"));
        tree.set_note("clock", json!([1, 2]));
        tree.save().unwrap();
        assert!(same(&tree, &room.load().unwrap()));
        // Changes are added, and a folder moves with all that is in it.
        let size = fs::metadata(room.state()).unwrap().len();
        tree.set(b, folder(ROOT, "moved"));
        let d = tree.add(file(a, "d.txt"));
        tree.forget(d);
        tree.save().unwrap();
        assert!(fs::metadata(room.state()).unwrap().len() > size);
        let read = room.load().unwrap();
        assert!(same(&tree, &read));
        assert_eq!((read.names(c).unwrap(), read.find(a, "inner"), read.inside(a).count(), read.len()), (vec!["moved", "c.txt"], None, 0, 3));
        // Nothing new writes nothing.
        let before = fs::read(room.state()).unwrap();
        tree.set(b, folder(ROOT, "moved"));
        tree.set_note("clock", json!([1, 2]));
        tree.save().unwrap();
        assert_eq!(fs::read(room.state()).unwrap(), before);
        assert!(Tree::load(&room.state(), Some("https://example.com/other/")).is_err());
    }

    /// Cut off at every byte: what was saved before is there, and nothing
    /// that was written later comes after half a line.
    #[test]
    fn a_line_cut_off_was_never_written() {
        let room = Room::new("cut");
        let mut tree = room.load().unwrap();
        tree.add(folder(ROOT, "a"));
        tree.save().unwrap();
        let first = fs::read(room.state()).unwrap();
        tree.add(file(ROOT, "b"));
        tree.save().unwrap();
        let all = fs::read(room.state()).unwrap();
        for end in (first.len()..all.len()).step_by(9).chain([all.len() - 1]) {
            for zeros in [0, all.len() - end] {
                let mut cut = all[..end].to_vec();
                cut.resize(end + zeros, 0);
                if zeros > 0 && end % 2 == 0 {
                    cut.push(b'\n');
                }
                fs::write(room.state(), &cut).unwrap();
                let mut read = room.load().unwrap();
                assert_eq!(read.len(), 1, "{end}");
                read.add(file(ROOT, "c"));
                read.save().unwrap();
                let again = room.load().unwrap();
                assert!(same(&again, &read) && again.find(ROOT, "c").is_some(), "{end}");
            }
        }
        // Wrong before the end is damage, and no guess is made.
        for at in [0, 20, first.len() - 5, first.len() + 5] {
            let mut bad = all.clone();
            bad.extend_from_slice(seal(&json!({ "gone": 2 })).as_bytes());
            bad[at] ^= 1;
            fs::write(room.state(), bad).unwrap();
            assert!(matches!(room.load(), Err(Error::State(_))), "{at}");
        }
        fs::write(room.state(), "").unwrap();
        assert!(room.load().is_err());
    }

    /// The state decides what is written and removed here.
    #[test]
    fn a_state_that_makes_no_sense() {
        let room = Room::new("sense");
        for lines in [
            vec![show_node(1, &file(ROOT, "../x"))],
            vec![show_node(1, &file(ROOT, "a/b"))],
            vec![show_node(1, &file(5, "a"))],
            vec![show_node(0, &file(ROOT, "a"))],
            vec![show_node(1, &file(ROOT, "a")), show_node(2, &file(1, "b"))],
            vec![show_node(1, &file(ROOT, "a")), show_node(2, &file(ROOT, "a"))],
            vec![show_node(1, &folder(ROOT, "a")), show_node(2, &folder(1, "b")), show_node(1, &folder(2, "a"))],
            vec![show_node(1, &folder(ROOT, "a")), show_node(2, &folder(1, "b")), json!({ "gone": 1 })],
            vec![json!({ "gone": 1 })],
            vec![show_node(u64::MAX, &file(ROOT, "a"))],
        ] {
            let text: String = std::iter::once(json!({ "version": 1, "what": "hewn-sync files", "root": "https://example.com/files/" })).chain(lines.clone()).map(|l| seal(&l)).collect();
            fs::write(room.state(), text).unwrap();
            assert_eq!(room.load().err(), Some(DAMAGED), "{lines:?}");
        }
    }

    #[test]
    fn the_state_does_not_grow_for_ever() {
        let room = Room::new("grow");
        let mut tree = room.load().unwrap();
        let a = tree.add(folder(ROOT, "0"));
        for n in 1..5000 {
            tree.set(a, folder(ROOT, &n.to_string()));
            if n % 100 == 0 {
                tree.save().unwrap();
            }
        }
        tree.save().unwrap();
        let read = room.load().unwrap();
        assert!(same(&read, &tree) && read.lines < 1100, "{}", read.lines);
        // After a failure everything is there again.
        for way in ["gone", "a folder"] {
            fs::rename(room.state(), room.0.join(way)).unwrap();
            if way == "a folder" {
                fs::create_dir(room.state()).unwrap();
            }
            let b = tree.add(folder(ROOT, "for a moment"));
            tree.forget(b);
            tree.set(a, folder(ROOT, way));
            assert!(tree.save().is_err());
            if way == "a folder" {
                assert!(tree.save().is_err());
                fs::remove_dir(room.state()).unwrap();
            }
            tree.save().unwrap();
            assert!(same(&room.load().unwrap(), &tree));
        }
    }

    /// Notes everything found as known, as a sync would.
    fn learn(tree: &mut Tree, here: &Here) {
        for (path, found) in here {
            let mut parent = ROOT;
            let names: Vec<&str> = path.split('/').collect();
            for name in &names[..names.len() - 1] {
                parent = tree.find(parent, name).unwrap();
            }
            let what = match found {
                Found::Folder { .. } => What::Folder { done: None, inode: None },
                Found::File { hash, stamp } => What::File { hash: *hash, stamp: *stamp, etag: String::new(), seen: true },
                Found::Blocked(_) => continue,
            };
            let node = Node { parent, name: names[names.len() - 1].into(), id: None, what };
            match tree.find(parent, &node.name) {
                Some(number) => tree.set(number, node),
                None => drop(tree.add(node)),
            }
        }
    }

    #[test]
    fn what_is_in_the_folder() {
        let room = Room::new("look");
        fs::create_dir_all(room.at("a/b")).unwrap();
        fs::write(room.at("a/b/c.txt"), "hello").unwrap();
        fs::write(room.at("top.txt"), "").unwrap();
        for hidden in [".hewn-sync", ".~lock.a.odt#", "~$a.docx", "film.mp4.part"] {
            fs::write(room.at(hidden), "x").unwrap();
        }
        std::os::unix::fs::symlink("/etc", room.at("a/link")).unwrap();
        assert!(std::process::Command::new("mkfifo").arg(room.at("a/pipe")).status().unwrap().success());
        fs::write(room.0.join("folder").join(std::ffi::OsStr::new("line\nend")), "x").unwrap();
        let odd: &std::ffi::OsStr = std::os::unix::ffi::OsStrExt::from_bytes(b"caf\xe9");
        fs::write(room.0.join("folder").join(odd), "x").unwrap();
        let tree = room.load().unwrap();
        let here = room.look(&tree);
        let names: Vec<&str> = here.keys().map(String::as_str).collect();
        assert_eq!(names, ["a", "a/b", "a/b/c.txt", "a/link", "a/pipe", "caf\u{fffd}", "line\nend", "top.txt"]);
        assert!(matches!(&here["a/b/c.txt"], Found::File { hash, .. } if *hash == <[u8; 32]>::from(Sha256::digest("hello"))));
        assert_eq!((&here["a/link"], &here["a/pipe"]), (&Found::Blocked(Why::NotAFile), &Found::Blocked(Why::NotAFile)));
        assert_eq!((&here["caf\u{fffd}"], &here["line\nend"]), (&Found::Blocked(Why::Name), &Found::Blocked(Why::Name)));
        assert!(look_around(&room.at("missing"), &tree, 9, &Cancel::default()).is_err());
        assert!(look_around(&room.at("top.txt"), &tree, 9, &Cancel::default()).is_err());
        assert_eq!(look_around(&room.0.join("folder"), &tree, 3, &Cancel::default()), Err(Error::TooLarge));
        let cancel = Cancel::default();
        cancel.cancel();
        assert_eq!(look_around(&room.0.join("folder"), &tree, 1000, &cancel), Err(Error::Cancelled));
    }

    /// Decisions name files by number: none is given twice.
    #[test]
    fn a_number_is_given_once() {
        let room = Room::new("numbers");
        let mut tree = room.load().unwrap();
        let file = |name: &str| Node { parent: ROOT, name: name.into(), id: None, what: What::File { hash: [1; 32], stamp: None, etag: String::new(), seen: true } };
        tree.add(file("a"));
        let last = tree.add(file("b"));
        tree.set_note("remove", json!([last]));
        tree.forget(last);
        // Written anew, without a word of the last one.
        tree.lines = 0;
        tree.save().unwrap();
        let mut tree = room.load().unwrap();
        assert_eq!(tree.add(file("c")), last + 1);
        tree.clear();
        assert_eq!(tree.note("remove"), &Value::Null);
        assert_eq!(tree.add(file("d")), last + 2);
        // A name that is taken changes nothing, on the disk either.
        tree.save().unwrap();
        let (number, taken) = (tree.add(file("e")), file("d"));
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| tree.set(number, taken)));
        assert_eq!(done.is_err(), cfg!(debug_assertions));
        tree.save().unwrap();
        assert!(room.load().unwrap().find(ROOT, "e").is_some());
    }

    /// A file that looks the same is not read; one that was changed is, also
    /// when its size and the time a program can set are as before.
    #[test]
    fn only_what_looks_different_is_read() {
        let room = Room::new("stamps");
        fs::write(room.at("a.txt"), "one").unwrap();
        let mut tree = room.load().unwrap();
        let first = room.look(&tree);
        // So soon after it was written the stamp is not good enough.
        assert!(matches!(first["a.txt"], Found::File { stamp: None, .. }));
        let file = File::open(room.at("a.txt")).unwrap();
        let before = file.metadata().unwrap();
        let after = |seconds| settled(&before, &file, before.modified().unwrap() + std::time::Duration::from_secs(seconds)).unwrap().unwrap();
        assert_eq!((after(59), after(61)), (None, Some(Stamp::of(&before))));
        learn(&mut tree, &first);
        // To show that it is not read, the state is told another hash.
        let number = tree.find(ROOT, "a.txt").unwrap();
        let mut node = tree.get(number).unwrap().clone();
        if let What::File { hash, stamp, .. } = &mut node.what {
            (*hash, *stamp) = ([1; 32], after(61));
        }
        tree.set(number, node);
        assert!(matches!(room.look(&tree)["a.txt"], Found::File { hash, .. } if hash == [1; 32]));

        let modified = fs::metadata(room.at("a.txt")).unwrap().modified().unwrap();
        fs::write(room.at("a.txt"), "two").unwrap();
        File::options().write(true).open(room.at("a.txt")).unwrap().set_modified(modified).unwrap();
        assert!(matches!(room.look(&tree)["a.txt"], Found::File { hash, .. } if hash == <[u8; 32]>::from(Sha256::digest("two"))));
    }

    #[test]
    fn a_folder_that_cannot_be_read_is_not_empty() {
        use std::os::unix::fs::PermissionsExt;
        let room = Room::new("closed");
        fs::create_dir(room.at("a")).unwrap();
        fs::write(room.at("a/b"), "x").unwrap();
        let tree = room.load().unwrap();
        fs::set_permissions(room.at("a"), fs::Permissions::from_mode(0o000)).unwrap();
        let here = room.look(&tree);
        let top = look_around(&room.at("a"), &tree, 9, &Cancel::default());
        fs::set_permissions(room.at("a"), fs::Permissions::from_mode(0o700)).unwrap();
        // Whoever may read everything sees it all the same.
        if !here.contains_key("a/b") {
            assert_eq!(here["a"], Found::Blocked(Why::Disk(ErrorKind::PermissionDenied)));
            assert!(top.is_err());
        }
    }
}
