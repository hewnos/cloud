// SPDX-License-Identifier: GPL-3.0-or-later
//! Changing files that other programs change too. Two rules hold for every
//! function here:
//!
//! - What is replaced or removed is looked at after it was moved out of the
//!   way, not before, so an edit made in the last moment is seen.
//! - Nothing that was in the folder is deleted. An edit nobody else has goes
//!   to the conflicts folder. What is replaced or removed goes to folders
//!   where it stays for some weeks, also when the server is thought to have
//!   it: a server can be restored from a backup.
//!
//! The folder itself is known by its mark, a small file with a number that
//! the state has too. A place where a drive is not connected has another
//! mark or none.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::{Advice, CWD, OFlags, RenameFlags, fadvise, renameat_with};
use sha2::{Digest, Sha256};

#[cfg(feature = "files")]
use crate::names::on_disk;

pub(crate) type Hash = [u8; 32];

/// A file half written, or not yet in use: `.hewn-sync.part`, and
/// `.hewn-sync.N.part` for several at once. What is in one came from
/// elsewhere and is still there, so `recover` deletes it.
const PART: &str = ".hewn-sync.part";
/// `.hewn-sync-HASH-FILE-N.tmp`: a file on its way in or out. HASH is that
/// of the contents expected there, FILE stands for the name it belongs to
/// (see `recover`).
const MOVING: &str = ".hewn-sync-";
const MARK: &str = ".hewn-sync";

/// Which folder this is, and of which collection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mark {
    pub id: String,
    pub collection: String,
    /// Counts the syncs that changed something. A folder put back from a
    /// backup has an earlier one.
    pub count: u64,
}

impl Mark {
    fn read(text: &str) -> Option<Self> {
        let mut words = text.split_ascii_whitespace();
        (words.next()? == "hewn-sync").then_some(())?;
        Some(Self { id: words.next()?.to_owned(), collection: words.next()?.to_owned(), count: words.next()?.parse().ok()? })
    }

    /// Always the same length, so that it can be written over in place.
    fn text(&self) -> String {
        format!("hewn-sync {} {} {:020}\n", self.id, self.collection, self.count)
    }
}

pub(crate) enum Look {
    Missing,
    /// A folder, a link, a pipe: nothing to read or replace.
    NotAFile,
    /// `data` is missing when it is larger than an item may be.
    File { hash: Hash, data: Option<Vec<u8>> },
}

pub(crate) enum Put {
    Done,
    /// Something else was there; it is now at this place.
    Kept(PathBuf),
    NotAFile,
}

pub(crate) enum Taken {
    Done,
    /// Not the known contents: left where it was.
    Edited,
    NotAFile,
}

pub(crate) enum Fill<'a> {
    /// From `write_all`.
    Ready(Ready),
    Bytes(&'a [u8]),
    File(&'a Path),
}

/// Contents that are safely on the disk but not in their place yet.
pub(crate) struct Ready {
    pub path: PathBuf,
    pub hash: Hash,
}

/// A folder of items, and the folders for copies from conflicts, for what
/// was removed, and for versions that were replaced.
pub(crate) struct Place {
    pub folder: PathBuf,
    pub conflicts: PathBuf,
    pub removed: PathBuf,
    pub replaced: PathBuf,
    pub max: usize,
    /// Every byte counts, line ends too.
    exact: bool,
    /// Where the folder is within the one that is synced. Kept files stay
    /// apart by it.
    below: PathBuf,
    /// Changed since the last `settle_down`.
    changed: Cell<bool>,
    /// Folders beside the state that got files since then.
    filled: RefCell<BTreeSet<PathBuf>>,
    /// How many files, and how many bytes, are kept beside the state: half
    /// of it for removed files, half for replaced ones.
    most: (usize, u64),
    /// Whether to try exchanging two files; tests turn it off.
    exchange: bool,
    /// Whether to try renaming into another folder; tests turn it off.
    rename_out: bool,
}

impl Place {
    pub fn new(folder: &Path, state: &Path, max: usize) -> Self {
        Self { folder: folder.to_owned(), conflicts: beside(state, "conflicts"), removed: beside(state, "removed"), replaced: beside(state, "replaced"), max, exact: false, below: PathBuf::new(), changed: Cell::new(false), filled: RefCell::default(), most: (10_000, 1 << 30), exchange: true, rename_out: true }
    }

    /// A folder of files of any type, `below` the top of the one synced.
    pub fn of_files(folder: &Path, state: &Path, below: &str) -> Self {
        Self { exact: true, below: below.into(), ..Self::new(folder, state, 0) }
    }

    fn view(&self, path: &Path, max: usize) -> io::Result<Look> {
        look_as(path, max, self.exact)
    }

    /// Where the disk has a file of this name.
    pub fn at(&self, file: &str) -> PathBuf {
        #[cfg(feature = "files")]
        let file = &*on_disk(&self.folder, file);
        self.folder.join(file)
    }

    pub fn look(&self, file: &str) -> io::Result<Look> {
        self.view(&self.at(file), self.max)
    }

    pub fn mark(&self) -> Option<Mark> {
        match look(&self.folder.join(MARK), 1024) {
            Ok(Look::File { data: Some(data), .. }) => Mark::read(std::str::from_utf8(&data).ok()?),
            _ => None,
        }
    }

    /// Makes the folder if need be and gives it a new mark.
    pub fn set_mark(&self, mark: &Mark) -> io::Result<Held> {
        private_folder(&self.folder)?;
        let path = self.folder.join(MARK);
        if self.mark().is_none() {
            // Not a mark at all: nothing that has to stay.
            write_new(&path, Fill::Bytes(mark.text().as_bytes()))?;
            sync_folder_entry(&self.folder)?;
        }
        let file = self.hold()?;
        write_mark(&file.0, mark)?;
        Ok(file)
    }

    /// Opens the mark of a folder that has one. The open file holds a lock
    /// on the folder, and keeps its drive from being put away meanwhile.
    pub fn hold(&self) -> io::Result<Held> {
        let file = OpenOptions::new().read(true).write(true).custom_flags(OFlags::NOFOLLOW.bits() as i32).open(self.folder.join(MARK))?;
        match file.try_lock() {
            Err(fs::TryLockError::WouldBlock) => Err(ErrorKind::ResourceBusy.into()),
            // Some network file systems have no locks.
            Err(fs::TryLockError::Error(_)) | Ok(()) => Ok(Held::new(file)),
        }
    }

    pub fn unmark(&self) {
        let _ = fs::remove_file(self.folder.join(MARK));
    }

    /// Puts contents under a name. What was there goes to the replaced files
    /// when its hash is among `known`, and else to the conflicts. `mine`: it
    /// was written on this computer.
    pub fn put(&self, file: &str, fill: Fill<'_>, known: &[Hash], mine: bool) -> io::Result<Put> {
        let known = &Synced { known, mine };
        let target = self.at(file);
        if matches!(target.symlink_metadata(), Ok(m) if !m.is_file()) {
            return Ok(Put::NotAFile);
        }
        let (moving, new) = self.prepare(fill, file)?;
        let result = self.swap(&moving, &target, file, new, known);
        if result.is_err() || matches!(result, Ok(Put::NotAFile)) {
            // Only what was brought here may be thrown away.
            if matches!(self.view(&moving, 0)?, Look::File { hash, .. } if hash == new) {
                fs::remove_file(&moving)?;
            }
        }
        self.changed.set(true);
        result
    }

    fn swap(&self, moving: &Path, target: &Path, file: &str, new: Hash, known: &Synced<'_>) -> io::Result<Put> {
        for _ in 0..5 {
            match rename_new(moving, target) {
                Ok(()) => return Ok(Put::Done),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
            let exchanged = if self.exchange { renameat_with(CWD, moving, CWD, target, RenameFlags::EXCHANGE) } else { Err(rustix::io::Errno::NOTSUP) };
            match exchanged {
                Ok(()) => {
                    // Now the new contents are in place, and what was there
                    // lies at `moving`.
                    return match self.view(moving, 0)? {
                        Look::Missing => Ok(Put::Done),
                        Look::NotAFile => {
                            renameat_with(CWD, moving, CWD, target, RenameFlags::EXCHANGE)?;
                            Ok(Put::NotAFile)
                        }
                        Look::File { hash, .. } => self.retire(moving, file, &hash, new, known),
                    };
                }
                Err(rustix::io::Errno::NOENT) => {}
                Err(rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS | rustix::io::Errno::NOTSUP) => {
                    // A file system that cannot exchange: the old one moves
                    // out of the way first. If all stops between the two,
                    // `recover` puts it back.
                    let aside = self.moving(known.known.first().unwrap_or(&new), file)?;
                    match move_out(target, &aside) {
                        Err(e) if e.kind() == ErrorKind::NotFound => continue,
                        other => other?,
                    }
                    if let Err(e) = rename_new(moving, target) {
                        // Somebody wrote the file anew, or the disk fails.
                        let _ = rename_new(&aside, target);
                        if e.kind() == ErrorKind::AlreadyExists {
                            if let Look::File { hash, .. } = self.view(&aside, 0)? {
                                self.retire(&aside, file, &hash, new, known)?;
                            }
                            continue;
                        }
                        return Err(e);
                    }
                    return match self.view(&aside, 0)? {
                        Look::File { hash, .. } => self.retire(&aside, file, &hash, new, known),
                        Look::Missing => Ok(Put::Done),
                        Look::NotAFile => {
                            fs::rename(target, moving)?;
                            fs::rename(aside, target)?;
                            Ok(Put::NotAFile)
                        }
                    };
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(ErrorKind::ResourceBusy.into())
    }

    /// Moves a file to the removed files, but only with the contents that
    /// are known.
    pub fn take_away(&self, file: &str, known: &Hash) -> io::Result<Taken> {
        let target = self.at(file);
        match target.symlink_metadata() {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Taken::Done),
            Err(e) => return Err(e),
            Ok(m) if !m.is_file() => return Ok(Taken::NotAFile),
            Ok(_) => {}
        }
        let moving = self.moving(known, file)?;
        move_out(&target, &moving)?;
        self.changed.set(true);
        let edited = match self.view(&moving, 0) {
            Ok(Look::File { hash, .. }) if hash == *known => {
                self.keep_dated(&self.removed, &moving, file, &hash, false)?;
                return Ok(Taken::Done);
            }
            Ok(Look::File { hash, .. }) => Some(hash),
            _ => None,
        };
        match (rename_new(&moving, &target), edited) {
            (Ok(()), _) => Ok(Taken::Edited),
            // Yet another file is there by now.
            (Err(_), Some(hash)) => self.keep_copy(&moving, file, &hash).map(|_| Taken::Edited),
            (Err(e), None) => Err(e),
        }
    }

    /// After a run that was cut off: puts back a known file that is missing
    /// from its place, and keeps everything else that lies between two places:
    /// edits as conflicts, the rest with the replaced files. `known` are the
    /// files' names and contents, and whether the server was seen to have
    /// them. It may be empty after the state was lost, so nothing here rests
    /// on it alone. What cannot be read stays where it is.
    ///
    /// `partial`: half files that a later run goes on with.
    pub fn recover(&self, known: &[(&str, Hash, bool)], partial: &[String]) -> io::Result<()> {
        let entries = match fs::read_dir(&self.folder) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            other => other?,
        };
        let names: Vec<String> = entries.flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
        let own = if self.exact { ".hewn-sync" } else { "." };
        let mut trouble = Ok(());
        for name in &names {
            let path = self.folder.join(name);
            if partial.contains(name) {
                continue;
            }
            if name == PART || name.starts_with(".hewn-sync.") && name.ends_with(".part") {
                let _ = fs::remove_file(&path);
                continue;
            }
            // Trouble with one does not stop the others.
            if let Err(e) = self.put_right(name, &names, known, own) {
                if is_failing(&e) {
                    return Err(e);
                }
                trouble = trouble.and(Err(e));
            }
        }
        trouble
    }

    fn put_right(&self, name: &str, names: &[String], known: &[(&str, Hash, bool)], own: &str) -> io::Result<()> {
        let path = self.folder.join(name);
        let Some(rest) = name.strip_prefix(MOVING).and_then(|n| n.strip_suffix(".tmp")) else { return Ok(()) };
        let mut parts = rest.split('-');
        let (expected, its_file) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
        let hash = match self.view(&path, 0) {
            Ok(Look::File { hash, .. }) => hash,
            Ok(_) => return Ok(()),
            // Not as an error of the disk itself: a bad spot in one file must
            // not end each sync.
            Err(e) => return Err(e.kind().into()),
        };
        let file = known.iter().map(|k| k.0).find(|f| name_mark(f) == its_file);
        if let Some(file) = file.filter(|f| matches!(self.look(f), Ok(Look::Missing))) {
            rename_new(&path, &self.folder.join(file))?;
            self.changed.set(true);
            return Ok(());
        }
        // Cut off between a second name and the end of the first: the
        // file is in its place as well.
        let inode = |path: &Path| path.symlink_metadata().ok().filter(|m| m.nlink() > 1).map(|m| (m.dev(), m.ino()));
        let its = inode(&path);
        if its.is_some() && names.iter().any(|n| !n.starts_with(own) && name_mark(n) == its_file && inode(&self.folder.join(n)) == its) {
            fs::remove_file(&path)?;
            self.changed.set(true);
            return Ok(());
        }
        let unseen = known.iter().any(|k| k.1 == hash) && !known.iter().any(|k| k.1 == hash && k.2);
        let saved = known.iter().any(|k| k.1 == hash && k.2);
        let made_room = |n: &&String| !n.starts_with(own) && name_mark(n) == its_file;
        let file = file.map(str::to_owned).or_else(|| names.iter().find(made_room).cloned()).unwrap_or_else(|| if self.exact { "recovered".to_owned() } else { format!("recovered.{}", extension(&path)) });
        if saved || hex(&hash) == expected && !unseen {
            self.keep_dated(&self.replaced, &path, &file, &hash, true)?;
        } else {
            self.keep_copy(&path, &file, &hash)?;
        }
        Ok(())
    }

    /// Which of these files still lie under a hidden name after `recover`: they
    /// are not in their place, and nobody removed them. And whether anything
    /// else lies there.
    pub fn on_their_way<'a>(&self, files: impl Iterator<Item = &'a str>) -> io::Result<(Vec<&'a str>, bool)> {
        let mut marks = HashSet::new();
        for entry in fs::read_dir(&self.folder)? {
            let name = entry?.file_name();
            let rest = name.to_str().and_then(|n| n.strip_prefix(MOVING)?.strip_suffix(".tmp"));
            marks.extend(rest.and_then(|rest| rest.split('-').nth(1)).map(str::to_owned));
        }
        // Mostly there is none, and then no name is added up.
        if marks.is_empty() {
            return Ok((Vec::new(), false));
        }
        let found: Vec<&str> = files.filter(|file| marks.contains(&name_mark(file))).collect();
        for file in &found {
            marks.remove(&name_mark(file));
        }
        Ok((found, !marks.is_empty()))
    }

    /// Deletes files that were removed or replaced longer than `age` seconds
    /// ago. Before `since` the clock may have been wrong, so such times count
    /// from then, as do times still to come.
    pub fn forget_old(&self, age: u64, since: u64) {
        let now = seconds();
        for base in [&self.removed, &self.replaced] {
            for group in fs::read_dir(base).into_iter().flatten().flatten() {
                let Some(at) = group.file_name().to_str().and_then(removed_at) else { continue };
                let from = if at > now { since } else { at.max(since) };
                if now.saturating_sub(from) > age {
                    let _ = fs::remove_dir_all(group.path());
                }
            }
        }
    }

    /// Gives a file or folder another name, perhaps in another folder, but
    /// never one that is taken. An edit saved in that moment goes along.
    pub fn rename(&self, file: &str, to: &Self, name: &str) -> io::Result<()> {
        let (from, target) = (self.at(file), to.folder.join(name));
        // Other letters for the same: to the disk it is taken, by itself.
        let number = |path: &Path| path.symlink_metadata().ok().map(|m| (m.dev(), m.ino()));
        if number(&from).is_some() && number(&from) == number(&to.at(name)) && self.folder == to.folder {
            self.changed.set(true);
            return fs::rename(&from, &target);
        }
        if number(&to.at(name)).is_some() {
            return Err(ErrorKind::AlreadyExists.into());
        }
        self.changed.set(true);
        to.changed.set(true);
        match renameat_with(CWD, &from, CWD, &target, RenameFlags::NOREPLACE) {
            Err(rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS | rustix::io::Errno::NOTSUP) => {}
            other => return Ok(other?),
        }
        // A folder never replaces anything but an empty one.
        if from.symlink_metadata()?.is_dir() {
            return match target.symlink_metadata() {
                Ok(_) => Err(ErrorKind::AlreadyExists.into()),
                Err(e) if e.kind() == ErrorKind::NotFound => fs::rename(from, target),
                Err(e) => Err(e),
            };
        }
        // A file by way of a hidden name: see `move_out`. If all stops
        // between the two, `recover` puts it back. It does not know folders.
        let aside = self.moving(&[0; 32], file)?;
        move_out(&from, &aside)?;
        rename_new(&aside, &target).inspect_err(|_| drop(rename_new(&aside, &from)))
    }

    /// Something was made in the folder by other means.
    pub fn has_changed(&self) {
        self.changed.set(true);
    }

    /// Makes sure that what was done in the folder survives a power cut.
    /// Call it before the state is saved: a state that knows files the disk
    /// lost would read as "removed here".
    pub fn settle_down(&self) -> io::Result<()> {
        // First where files went, then where they came from.
        // What failed is still to be done when this is called again.
        for folder in self.filled.borrow().iter() {
            match sync_folder_entry(folder) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        self.filled.borrow_mut().clear();
        if self.changed.get() {
            sync_folder_entry(&self.folder)?;
            self.changed.set(false);
        }
        Ok(())
    }

    /// A name nothing has: what `recover` could not read may still be there.
    fn moving(&self, expected: &Hash, file: &str) -> io::Result<PathBuf> {
        for n in 0..1000 {
            let path = self.folder.join(format!("{MOVING}{}-{}-{n}.tmp", hex(expected), name_mark(file)));
            match path.symlink_metadata() {
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(path),
                Err(e) => return Err(e),
                Ok(_) => {}
            }
        }
        Err(ErrorKind::ResourceBusy.into())
    }

    fn prepare(&self, fill: Fill<'_>, file: &str) -> io::Result<(PathBuf, Hash)> {
        let (part, hash) = match fill {
            Fill::Ready(ready) => (ready.path, ready.hash),
            fill => {
                let part = self.folder.join(PART);
                let (file, hash) = write_open(&part, fill, self.exact)?;
                synced(&part, &file)?;
                (part, hash)
            }
        };
        let moving = self.moving(&hash, file)?;
        rename_new(&part, &moving)?;
        Ok((moving, hash))
    }

    /// Writes many contents at once for `put`, each as safe as one written
    /// by itself: the disk is told about all of them before the first is
    /// waited for, which takes a fraction of the time. Either all are there
    /// afterward or none.
    pub fn write_all(&self, all: &[&[u8]]) -> io::Result<Vec<Ready>> {
        let path = |n: usize| self.folder.join(format!(".hewn-sync.{n}.part"));
        let write = || {
            let mut open = Vec::with_capacity(all.len());
            for (n, bytes) in all.iter().enumerate() {
                let (file, hash) = write_open(&path(n), Fill::Bytes(bytes), self.exact)?;
                // Starts the writing and does not wait. Only a hint.
                let _ = fadvise(&file, 0, None, Advice::DontNeed);
                open.push((file, Ready { path: path(n), hash }));
            }
            open.into_iter().map(|(file, ready)| file.sync_all().map(|()| ready)).collect()
        };
        let result: io::Result<Vec<Ready>> = write();
        if result.is_err() {
            (0..all.len()).for_each(|n| drop(fs::remove_file(path(n))));
        }
        result
    }

    /// For one that was not needed after all.
    pub fn throw_away(&self, ready: Ready) {
        let _ = fs::remove_file(ready.path);
    }

    /// `conflicts/HASH/NAME`: the same contents again take the same place.
    fn keep_copy(&self, from: &Path, file: &str, hash: &Hash) -> io::Result<PathBuf> {
        let copy = self.move_to(from, &self.conflicts, self.conflicts.join(&hex(hash)[..16]), file)?;
        // An edit nobody else has: do not wait for `settle_down`. Nor did
        // whoever wrote it wait for the disk.
        File::open(&copy)?.sync_all()?;
        self.settle_down()?;
        Ok(copy)
    }

    /// `replaced/SECONDS-HASH/NAME`, with `-mine` for those that go last.
    fn keep_dated(&self, base: &Path, from: &Path, file: &str, hash: &Hash, mine: bool) -> io::Result<PathBuf> {
        self.move_to(from, base, base.join(format!("{}-{}{}", seconds(), &hex(hash)[..16], if mine { MINE } else { "" })), file)
    }

    /// Moves a conflict's copy to the replaced files.
    pub fn set_aside(&self, copy: &Path, file: &str) -> io::Result<()> {
        if let Look::File { hash, .. } = self.view(copy, 0)? {
            self.keep_dated(&self.replaced, copy, file, &hash, true)?;
        }
        Ok(())
    }

    /// Keeps a version that never was in the folder with the replaced files,
    /// unless it is there already.
    pub fn keep_version(&self, file: &str, data: &[u8]) -> io::Result<()> {
        let mark = hex(&hash(data))[..16].to_owned();
        let there = fs::read_dir(&self.replaced).into_iter().flatten().flatten().any(|group| group.file_name().to_string_lossy().contains(&mark) && group.path().join(file).exists());
        if there {
            return Ok(());
        }
        let group = self.replaced.join(format!("{}-{mark}{MINE}", seconds()));
        private_folder(&group)?;
        let part = group.join(PART);
        write_new(&part, Fill::Bytes(data))?;
        fs::rename(part, group.join(file))?;
        sync_folder_entry(&group)?;
        sync_folder_entry(&self.replaced)
    }

    /// Holds what is kept beside the state within its limits: of each file
    /// the ten latest versions that came from the server, and so much of
    /// removed and of replaced files, each by itself: many of one must not
    /// push out the other. The oldest go first, and those written on this
    /// computer after the server's. What was removed within a day stays in
    /// any case. Whether any went for the second reason.
    pub fn trim(&self) -> bool {
        // Both, whatever the first says.
        self.trim_one(&self.removed, usize::MAX, seconds().saturating_sub(24 * 60 * 60)) | self.trim_one(&self.replaced, 10, u64::MAX)
    }

    /// `until`: what was put there later stays.
    fn trim_one(&self, base: &Path, versions: usize, until: u64) -> bool {
        let mut all = Vec::new();
        for group in fs::read_dir(base).into_iter().flatten().flatten() {
            let name = group.file_name().to_string_lossy().into_owned();
            let Some(at) = removed_at(&name).filter(|at| *at < until) else { continue };
            for file in fs::read_dir(group.path()).into_iter().flatten().flatten() {
                all.push((name.ends_with(MINE), at, file.metadata().map_or(0, |m| m.len()), file.file_name(), file.path()));
            }
        }
        all.sort();
        let drop = |path: &Path| {
            let _ = fs::remove_file(path);
            let _ = fs::remove_dir(parent(path));
        };
        let mut of_one: HashMap<OsString, usize> = HashMap::new();
        let mut kept = Vec::new();
        for (mine, _, size, file, path) in all.into_iter().rev() {
            let count = of_one.entry(file).or_default();
            *count += usize::from(!mine);
            if *count > versions && !mine {
                drop(&path);
            } else {
                kept.push((size, path));
            }
        }
        let (mut files, mut bytes) = (kept.len(), kept.iter().map(|k| k.0).sum::<u64>());
        let mut any = false;
        while files > self.most.0 / 2 || bytes > self.most.1 / 2 {
            let Some((size, path)) = kept.pop() else { break };
            drop(&path);
            (files, bytes, any) = (files - 1, bytes - size, true);
        }
        any
    }

    /// For the old version once the new one is in its place.
    fn retire(&self, old: &Path, file: &str, hash: &Hash, new: Hash, synced: &Synced<'_>) -> io::Result<Put> {
        if *hash == new {
            fs::remove_file(old)?;
        } else if synced.known.contains(hash) {
            self.keep_dated(&self.replaced, old, file, hash, synced.mine)?;
        } else {
            return self.keep_copy(old, file, hash).map(Put::Kept);
        }
        Ok(Put::Done)
    }

    fn move_to(&self, from: &Path, base: &Path, group: PathBuf, file: &str) -> io::Result<PathBuf> {
        let name = group.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let (stem, end) = name.strip_suffix(MINE).map_or((name.as_str(), ""), |stem| (stem, MINE));
        let mut moved = self.move_into(from, base, group.clone(), file);
        for n in 2..100 {
            // An older copy is in the way: a file where a folder has to be, or
            // the other way round. Then beside it.
            match &moved {
                Err(e) if matches!(e.kind(), ErrorKind::AlreadyExists | ErrorKind::NotADirectory | ErrorKind::IsADirectory | ErrorKind::DirectoryNotEmpty) => {}
                _ => break,
            }
            moved = self.move_into(from, base, group.with_file_name(format!("{stem}~{n}{end}")), file);
        }
        moved
    }

    fn move_into(&self, from: &Path, base: &Path, group: PathBuf, file: &str) -> io::Result<PathBuf> {
        let mut copy = group.join(&self.below).join(file);
        if copy.as_os_str().len() > LONGEST {
            // The system takes no longer path, though a folder can be so deep.
            // What was in it matters more than where. Not under its bare name:
            // that would be a file at the top.
            let around = hex(&hash(self.below.as_os_str().as_encoded_bytes()));
            copy = group.join(format!("deep-{}", &around[..16])).join(file);
        }
        private_folder(parent(&copy))?;
        let moved = if self.rename_out { fs::rename(from, &copy) } else { Err(ErrorKind::CrossesDevices.into()) };
        match moved {
            Err(e) if e.kind() == ErrorKind::CrossesDevices => {
                let part = parent(&copy).join(PART);
                let (file, _) = write_open(&part, Fill::File(from), self.exact)?;
                synced(&part, &file)?;
                fs::rename(part, &copy)?;
                sync_folder_entry(parent(&copy))?;
                fs::remove_file(from)?;
            }
            other => other?,
        }
        self.filled.borrow_mut().extend(copy.ancestors().skip(1).take_while(|a| a.starts_with(base)).map(Path::to_owned));
        Ok(copy)
    }
}

/// What the last sync left in a place, and whether it was written on this
/// computer.
struct Synced<'a> {
    known: &'a [Hash],
    mine: bool,
}

const MINE: &str = "-mine";
/// Linux takes 4096 bytes. Beside it lies a file with a longer name at times.
const LONGEST: usize = 3800;

/// The ending for a file whose name is not known any more.
fn extension(path: &Path) -> &'static str {
    let mut start = Vec::new();
    let _ = File::open(path).and_then(|f| f.take(64).read_to_end(&mut start));
    if String::from_utf8_lossy(&start).to_ascii_uppercase().contains("BEGIN:VCARD") { "vcf" } else { "ics" }
}

/// Stands for a file's name in the name of a file on its way.
fn name_mark(file: &str) -> String {
    hex(&hash(file.as_bytes()))[..16].to_owned()
}

/// When a file was removed, from the name of its group.
pub(crate) fn removed_at(group: &str) -> Option<u64> {
    group.split_once('-')?.0.parse().ok()
}

/// Whether a group holds a version that was written on this computer.
pub(crate) fn is_mine(group: &str) -> bool {
    group.ends_with(MINE)
}

pub(crate) fn seconds() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// SHA-256 that takes CRLF and LF for the same: servers and programs change
/// line ends, and both formats mean the same with either.
#[derive(Default)]
struct Hasher {
    sha: Sha256,
    exact: bool,
    /// A CR was read and it is not known yet what follows.
    cr: bool,
}

impl Hasher {
    fn update(&mut self, mut bytes: &[u8]) {
        if self.exact {
            return self.sha.update(bytes);
        }
        while let Some(first) = bytes.first() {
            if self.cr {
                self.cr = false;
                if *first != b'\n' {
                    self.sha.update(b"\r");
                }
            }
            let end = bytes.iter().position(|b| *b == b'\r').unwrap_or(bytes.len());
            self.sha.update(&bytes[..end]);
            self.cr = end < bytes.len();
            bytes = &bytes[(end + 1).min(bytes.len())..];
        }
    }

    fn finish(mut self) -> Hash {
        if self.cr {
            self.sha.update(b"\r");
        }
        self.sha.finalize().into()
    }
}

/// Reads without following links and without waiting for a pipe.
fn look(path: &Path, max: usize) -> io::Result<Look> {
    look_as(path, max, false)
}

fn look_as(path: &Path, max: usize, exact: bool) -> io::Result<Look> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Look::Missing),
        Err(e) => return Err(e),
        Ok(m) if !m.is_file() => return Ok(Look::NotAFile),
        Ok(_) => {}
    }
    let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let mut file = match OpenOptions::new().read(true).custom_flags(flags.bits() as i32).open(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Look::Missing),
        Err(e) if e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) => return Ok(Look::NotAFile),
        other => other?,
    };
    // It may have been exchanged since the first look.
    if !file.metadata()?.is_file() {
        return Ok(Look::NotAFile);
    }
    let (mut hasher, mut data, mut piece) = (Hasher { exact, ..Hasher::default() }, Some(Vec::new()), vec![0; 64 << 10]);
    loop {
        let n = match file.read(&mut piece) {
            Ok(0) => return Ok(Look::File { hash: hasher.finish(), data }),
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hasher.update(&piece[..n]);
        data = data.filter(|d| d.len() + n <= max);
        if let Some(data) = &mut data {
            data.extend_from_slice(&piece[..n]);
        }
    }
}

/// Moves a person's file to a hidden name of ours, which nobody else makes
/// (see `moving`). Never by a second name: a file saved over the first in
/// that moment would be removed with it.
fn move_out(from: &Path, to: &Path) -> io::Result<()> {
    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        Err(rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS | rustix::io::Errno::NOTSUP) => fs::rename(from, to),
        other => Ok(other?),
    }
}

/// `rename_new` for disks that cannot do it in one step.
fn link_new(from: &Path, to: &Path) -> io::Result<()> {
    match fs::hard_link(from, to) {
        // If this fails there are two names, which `recover` sees. The new
        // one may be somebody's newer file by now: leave it.
        Ok(()) => fs::remove_file(from),
        Err(e) if matches!(e.kind(), ErrorKind::AlreadyExists | ErrorKind::NotFound | ErrorKind::StorageFull) => Err(e),
        Err(_) => match to.symlink_metadata() {
            Ok(_) => Err(ErrorKind::AlreadyExists.into()),
            Err(e) if e.kind() == ErrorKind::NotFound => fs::rename(from, to),
            Err(e) => Err(e),
        },
    }
}

/// Renames only if nothing has the new name.
fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        // A second name is never made over a file either. Without those too
        // there is only looking first.
        Err(rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS | rustix::io::Errno::NOTSUP) => link_new(from, to),
        other => Ok(other?),
    }
}

/// Writes a file that must not be there yet, readable by the person only:
/// these are their contacts and plans. A leftover or a link with its name
/// is removed, never written through.
fn write_new(path: &Path, fill: Fill<'_>) -> io::Result<Hash> {
    let (file, hash) = write_open(path, fill, false)?;
    synced(path, &file)?;
    Ok(hash)
}

/// Makes a file just written last, or removes it.
fn synced(path: &Path, file: &File) -> io::Result<()> {
    file.sync_all().inspect_err(|_| drop(fs::remove_file(path)))
}

/// The same, but not yet safe from a power cut: call `sync_all`.
fn write_open(path: &Path, fill: Fill<'_>, exact: bool) -> io::Result<(File, Hash)> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    // A copy of a person's own file stays as open to others as it was.
    let like = if let (true, Fill::File(from)) = (exact, &fill) { Some(fs::metadata(from)?) } else { None };
    let mut file = OpenOptions::new().write(true).create_new(true).mode(like.as_ref().map_or(0o600, |m| m.mode() & 0o777)).open(path)?;
    let mut hasher = Hasher { exact, ..Hasher::default() };
    let mut add = |bytes: &[u8]| {
        hasher.update(bytes);
        file.write_all(bytes)
    };
    let written = match fill {
        Fill::Ready(ready) => return Err(io::Error::new(ErrorKind::InvalidInput, format!("{} is written", ready.path.display()))),
        Fill::Bytes(bytes) => add(bytes),
        Fill::File(from) => File::open(from).and_then(|mut from| {
            let mut piece = vec![0; 64 << 10];
            loop {
                match from.read(&mut piece)? {
                    0 => return Ok(()),
                    n => add(&piece[..n])?,
                }
            }
        }),
    };
    if let Err(e) = written {
        let _ = fs::remove_file(path);
        return Err(e);
    }
    if let Some(time) = like.and_then(|m| m.modified().ok()) {
        let _ = file.set_modified(time);
    }
    Ok((file, hasher.finish()))
}

/// Replaces a file only this library writes.
pub(crate) fn replace_own(path: &Path, data: &[u8]) -> io::Result<()> {
    let new = beside(path, "new");
    write_new(&new, Fill::Bytes(data))?;
    fs::rename(&new, path)?;
    sync_folder_entry(parent(path))
}

/// An open file with a lock on it. The lock is given back at once and not
/// only when the file is closed everywhere: a program that is just being
/// started has it open for a moment too.
pub(crate) struct Held(pub File, Cell<Option<ErrorKind>>);

impl Held {
    pub fn new(file: File) -> Self {
        Self(file, Cell::new(None))
    }

    /// Whether the disk of this file is still there, by writing to it.
    ///
    /// A stick that was pulled out can look alive for a long time: a FAT disk
    /// shows its folders as empty, and an error in writing is told once and
    /// then never again. So this goes before anything rests on what is, or is
    /// not, in the folder. After a first failure it is over for this run.
    pub fn prove(&self) -> io::Result<()> {
        if let Some(kind) = self.1.get() {
            return Err(kind.into());
        }
        let written = || {
            let mut first = [0];
            self.0.read_exact_at(&mut first, 0)?;
            self.0.write_all_at(&first, 0)?;
            self.0.sync_all()
        };
        self.trust(written())
    }

    /// Remembers that something could not be made safe on the disk.
    pub fn trust<T>(&self, result: io::Result<T>) -> io::Result<T> {
        if let Err(e) = &result {
            self.1.set(Some(e.kind()));
        }
        result
    }
}

/// The disk itself fails, or is gone.
pub(crate) fn is_failing(e: &io::Error) -> bool {
    use rustix::io::Errno;
    // As the kernel names what a disk reports (`blk_status_to_errno`).
    [Errno::IO, Errno::NODEV, Errno::NXIO, Errno::REMOTEIO, Errno::NODATA, Errno::TIMEDOUT, Errno::NOLINK, Errno::ILSEQ, Errno::STALE, Errno::NOMEDIUM].iter().any(|n| e.raw_os_error() == Some(n.raw_os_error()))
}

impl Drop for Held {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub(crate) fn write_mark(file: &File, mark: &Mark) -> io::Result<()> {
    let text = mark.text();
    file.write_all_at(text.as_bytes(), 0)?;
    file.set_len(text.len() as u64)?;
    file.sync_all()
}

/// The folder a file is in, also for a bare name.
pub(crate) fn parent(path: &Path) -> &Path {
    path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."))
}

/// `state` with `.what` added to its name.
pub(crate) fn beside(state: &Path, what: &str) -> PathBuf {
    let mut name = state.as_os_str().to_owned();
    name.push(".");
    name.push(what);
    name.into()
}

/// Makes a folder and those above it, for the person only.
pub(crate) fn private_folder(path: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)
}

/// Whether a state file is of a folder with files, and not of a collection.
pub(crate) fn is_state_of_files(state: &Path) -> bool {
    let mut start = Vec::new();
    let _ = File::open(state).and_then(|f| f.take(200).read_to_end(&mut start));
    String::from_utf8_lossy(&start).lines().next().is_some_and(|line| line.contains("\"what\":\"hewn-sync files\""))
}

/// What `statfs` calls the disks on which an fsync of a folder is known to
/// make renames in it last: ext4 and those before it, XFS, Btrfs, F2FS, NTFS
/// by the system's own driver, and memory.
const ORDERLY: [rustix::fs::FsWord; 6] = [0xEF53, 0x5846_5342, 0x9123_683E, 0xF2F5_2010, 0x7366_746E, 0x0102_1994];

/// Makes renames and removals in a folder last.
pub(crate) fn sync_folder_entry(folder: &Path) -> io::Result<()> {
    let folder = File::open(folder)?;
    // On FAT and exFAT it is not enough, seen with Linux 6.12: a file that was
    // renamed is empty on a FAT disk until the system writes out more, and on
    // exFAT has a wrong checksum, for which a repair throws it away. Only
    // writing out all of the disk helps. So for any disk that is not known.
    if !rustix::fs::fstatfs(&folder).is_ok_and(|disk| ORDERLY.contains(&disk.f_type)) {
        match rustix::fs::syncfs(&folder) {
            Err(rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS | rustix::io::Errno::OPNOTSUPP) => {}
            other => other?,
        }
    }
    match folder.sync_all() {
        // Some network file systems cannot; they have rules of their own.
        Err(e) if matches!(e.kind(), ErrorKind::InvalidInput | ErrorKind::Unsupported) => Ok(()),
        other => other,
    }
}

pub(crate) fn hash(data: &[u8]) -> Hash {
    let mut hasher = Hasher::default();
    hasher.update(data);
    hasher.finish()
}

pub(crate) fn hex(hash: &Hash) -> String {
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_ends_do_not_count() {
        assert_eq!(hash(b"a\r\nb\r\n"), hash(b"a\nb\n"));
        assert_ne!(hash(b"a\rb"), hash(b"ab"));
        assert_ne!(hash(b"a\r"), hash(b"a"));
        let mut parts = Hasher::default();
        for part in [&b"a\r"[..], b"\nb\r", b"\r", b"\n"] {
            parts.update(part);
        }
        assert_eq!(parts.finish(), hash(b"a\nb\r\r\n"));
    }

    #[test]
    fn many_at_once_are_all_there_or_none() {
        let base = std::env::temp_dir().join(format!("hewn-sync-many-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let place = Place::new(&base.join("folder"), &base.join("state"), 100);
        private_folder(&place.folder).unwrap();
        let left = || fs::read_dir(&place.folder).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect::<Vec<_>>();
        let mut all = place.write_all(&[b"one", b"two", b"three"]).unwrap();
        assert_eq!(left().len(), 3);
        // One is used, one not needed, one left behind by a crash.
        place.throw_away(all.pop().unwrap());
        assert!(matches!(place.put("b.ics", Fill::Ready(all.pop().unwrap()), &[], false).unwrap(), Put::Done));
        assert_eq!(fs::read(place.folder.join("b.ics")).unwrap(), b"two");
        place.recover(&[], &[]).unwrap();
        assert_eq!(left(), ["b.ics"]);
        assert!(!place.replaced.exists() && !place.conflicts.exists());
        // The third cannot be written.
        private_folder(&place.folder.join(".hewn-sync.2.part")).unwrap();
        assert!(place.write_all(&[b"one", b"two", b"three"]).is_err());
        assert_eq!(left().len(), 2);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn another_name_and_another_folder() {
        let base = std::env::temp_dir().join(format!("hewn-sync-rename-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let place = |name: &str| Place::of_files(&base.join(name), &base.join("state"), name);
        let (a, b) = (place("a"), place("b"));
        fs::create_dir_all(a.folder.join("inner/x")).unwrap();
        fs::create_dir(&b.folder).unwrap();
        fs::write(a.folder.join("f"), "one").unwrap();
        fs::write(b.folder.join("taken"), "two").unwrap();
        a.rename("inner", &b, "moved").unwrap();
        a.rename("f", &b, "g").unwrap();
        assert!(b.folder.join("moved/x").is_dir() && fs::read(b.folder.join("g")).unwrap() == b"one");
        assert_eq!(b.rename("g", &b, "taken").unwrap_err().kind(), ErrorKind::AlreadyExists);
        assert_eq!(b.rename("g", &b, "moved").unwrap_err().kind(), ErrorKind::AlreadyExists);
        assert_eq!((fs::read(b.folder.join("g")).unwrap(), fs::read(b.folder.join("taken")).unwrap()), (b"one".to_vec(), b"two".to_vec()));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_new_name_is_never_made_over_a_file() {
        let base = std::env::temp_dir().join(format!("hewn-sync-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let (a, b) = (base.join("a"), base.join("b"));
        for way in [rename_new, link_new] {
            fs::write(&a, "a").unwrap();
            fs::write(&b, "b").unwrap();
            assert_eq!(way(&a, &b).unwrap_err().kind(), ErrorKind::AlreadyExists);
            assert_eq!((fs::read(&a).unwrap(), fs::read(&b).unwrap()), (b"a".to_vec(), b"b".to_vec()));
            fs::remove_file(&b).unwrap();
            way(&a, &b).unwrap();
            assert!(!a.exists() && fs::read(&b).unwrap() == b"a");
        }
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn files_of_any_type() {
        let base = std::env::temp_dir().join(format!("hewn-sync-any-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let place = Place::of_files(&base.join("folder"), &base.join("state"), "in/side");
        private_folder(&place.folder).unwrap();
        let exactly = |bytes: &[u8]| Hash::from(Sha256::digest(bytes));
        // Line ends are contents.
        place.put("a", Fill::Bytes(b"1\r\n"), &[], false).unwrap();
        assert!(matches!(place.look("a").unwrap(), Look::File { hash, .. } if hash == exactly(b"1\r\n")));
        assert!(matches!(place.take_away("a", &exactly(b"1\n")).unwrap(), Taken::Edited));
        let Put::Kept(copy) = place.put("a", Fill::Bytes(b"1\n"), &[exactly(b"1\n")], false).unwrap() else { panic!() };
        // Kept with the folder it was in.
        assert!(copy.starts_with(&place.conflicts) && copy.ends_with("in/side/a") && fs::read(copy).unwrap() == b"1\r\n");
        fs::write(place.folder.join(".hidden"), "x").unwrap();
        fs::rename(place.folder.join(".hidden"), place.moving(&exactly(b"x"), ".hidden").unwrap()).unwrap();
        place.recover(&[(".hidden", exactly(b"x"), true)], &[]).unwrap();
        assert!(place.folder.join(".hidden").exists());
        place.settle_down().unwrap();
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_second_name_left_behind_goes() {
        let base = std::env::temp_dir().join(format!("hewn-sync-second-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let place = Place::new(&base.join("folder"), &base.join("state"), 100);
        private_folder(&place.folder).unwrap();
        let file = place.folder.join("a.ics");
        fs::write(&file, "one").unwrap();
        let aside = place.moving(&hash(b"two"), "a.ics").unwrap();
        fs::hard_link(&file, &aside).unwrap();
        place.recover(&[("a.ics", hash(b"one"), true)], &[]).unwrap();
        assert!(!aside.exists() && fs::read(&file).unwrap() == b"one" && !place.replaced.exists() && !place.conflicts.exists());
        // Another file with the same contents is no second name.
        fs::write(&aside, "one").unwrap();
        place.recover(&[("a.ics", hash(b"one"), true)], &[]).unwrap();
        assert!(!aside.exists() && place.replaced.exists());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn what_is_kept_has_limits() {
        let base = std::env::temp_dir().join(format!("hewn-sync-trim-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let mut place = Place::new(&base.join("folder"), &base.join("state"), 100);
        let keep = |base: &Path, at: u64, mine: &str, file: &str| {
            let group = base.join(format!("{at}-{file}{at}{mine}"));
            private_folder(&group).unwrap();
            fs::write(group.join(file), b"12345").unwrap();
        };
        let left = |base: &Path| {
            let mut all: Vec<u64> = fs::read_dir(base).unwrap().map(|g| removed_at(g.unwrap().file_name().to_str().unwrap()).unwrap()).collect();
            all.sort_unstable();
            all
        };
        // Of one file the ten latest of the server's, and all from here.
        (0..15).for_each(|at| keep(&place.replaced, at, "", "a.ics"));
        (20..35).for_each(|at| keep(&place.replaced, at, MINE, "a.ics"));
        keep(&place.replaced, 1, "", "b.ics");
        (0..5).for_each(|at| keep(&place.removed, at, "", "a.ics"));
        assert!(!place.trim());
        assert_eq!(left(&place.replaced), [vec![1], (5..15).collect(), (20..35).collect()].concat());
        // Of all together: the server's go first, then those from here.
        // Removed files have room of their own.
        place.most = (26, 1000);
        assert!(place.trim());
        assert_eq!((left(&place.replaced), left(&place.removed).len()), ((22..35).collect(), 5));
        place.most = (1000, 5 * 4);
        (0..9).for_each(|n| keep(&place.removed, seconds(), "", &format!("today{n}")));
        assert!(place.trim() && !place.trim());
        let (today, before) = left(&place.removed).into_iter().partition::<Vec<u64>, _>(|at| *at > 100);
        assert_eq!((today.len(), before), (9, vec![3, 4]));
        fs::remove_dir_all(&place.removed).unwrap();
        [3, 4].into_iter().for_each(|at| keep(&place.removed, at, "", "a.ics"));
        assert_eq!((left(&place.replaced), left(&place.removed)), (vec![33, 34], vec![3, 4]));
        // The same version is kept once.
        place.keep_version("a.ics", b"theirs").unwrap();
        place.keep_version("a.ics", b"theirs").unwrap();
        assert_eq!(left(&place.replaced).len(), 3);
        fs::remove_dir_all(&base).unwrap();
    }

    /// An error in writing is told once by the system. Here it stays.
    #[test]
    fn what_failed_once_is_not_taken_for_done() {
        let base = std::env::temp_dir().join(format!("hewn-sync-failed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("folder")).unwrap();
        let place = Place::of_files(&base.join("folder"), &base.join("state"), "");
        place.has_changed();
        fs::rename(base.join("folder"), base.join("away")).unwrap();
        assert!(place.settle_down().is_err() && place.settle_down().is_err());
        fs::rename(base.join("away"), base.join("folder")).unwrap();
        place.settle_down().unwrap();

        let path = base.join("mark");
        fs::write(&path, "a mark").unwrap();
        let open = || Held::new(OpenOptions::new().read(true).write(true).open(&path).unwrap());
        let held = open();
        held.prove().unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"a mark");
        assert!(held.trust::<()>(Err(rustix::io::Errno::IO.into())).is_err());
        assert!(held.prove().is_err() && held.prove().is_err());
        open().prove().unwrap();
        // One that takes no writing is no proof.
        assert!(Held::new(File::open(&path).unwrap()).prove().is_err());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn putting_and_taking_with_and_without_exchange() {
        for (exchange, rename_out) in [(true, true), (false, true), (true, false)] {
            let base = std::env::temp_dir().join(format!("hewn-sync-files-{}-{exchange}-{rename_out}", std::process::id()));
            let _ = fs::remove_dir_all(&base);
            let mut place = Place::new(&base.join("folder"), &base.join("state"), 100);
            private_folder(&place.folder).unwrap();
            (place.exchange, place.rename_out) = (exchange, rename_out);
            let file = place.folder.join("a.ics");
            assert!(matches!(place.put("a.ics", Fill::Bytes(b"one"), &[], false).unwrap(), Put::Done));
            assert!(matches!(place.put("a.ics", Fill::Bytes(b"two"), &[hash(b"one")], false).unwrap(), Put::Done));
            assert!(!place.conflicts.exists());
            let group = fs::read_dir(&place.replaced).unwrap().next().unwrap().unwrap().path();
            assert_eq!(fs::read(group.join("a.ics")).unwrap(), b"one");
            fs::write(&file, "edited").unwrap();
            let Put::Kept(copy) = place.put("a.ics", Fill::Bytes(b"three"), &[hash(b"two")], false).unwrap() else { panic!() };
            assert_eq!((fs::read(copy).unwrap(), fs::read(&file).unwrap()), (b"edited".to_vec(), b"three".to_vec()));

            assert!(matches!(place.take_away("a.ics", &hash(b"two")).unwrap(), Taken::Edited));
            assert_eq!(fs::read(&file).unwrap(), b"three");
            assert!(matches!(place.take_away("a.ics", &hash(b"three")).unwrap(), Taken::Done));
            assert!(matches!(place.take_away("a.ics", &hash(b"three")).unwrap(), Taken::Done));

            let group = fs::read_dir(&place.removed).unwrap().next().unwrap().unwrap().path();
            assert_eq!(fs::read(group.join("a.ics")).unwrap(), b"three");
            // From a time when the clock was wrong: not deleted at once.
            for (at, since, left) in [(100, seconds() - 50, 1), (seconds() + 9000, seconds() - 50, 1), (seconds() - 50, 0, 1), (seconds() + 9000, seconds() - 70, 0), (seconds() - 70, seconds() - 70, 0)] {
                let _ = fs::remove_dir_all(&place.removed);
                private_folder(&place.removed.join("0-aa")).unwrap();
                fs::rename(place.removed.join("0-aa"), place.removed.join(format!("{at}-aa"))).unwrap();
                place.forget_old(60, since);
                assert_eq!(fs::read_dir(&place.removed).unwrap().count(), left);
            }

            std::os::unix::fs::symlink("elsewhere", &file).unwrap();
            assert!(matches!(place.put("a.ics", Fill::Bytes(b"four"), &[], false).unwrap(), Put::NotAFile));
            fs::remove_file(&file).unwrap();
            assert_eq!(fs::read_dir(&place.folder).unwrap().count(), 0);
            fs::remove_dir_all(&base).unwrap();
        }
    }
}
