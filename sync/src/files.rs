// SPDX-License-Identifier: GPL-3.0-or-later
//! Changing files that other programs change too. Two rules hold for every
//! function here:
//!
//! - What is replaced or removed is looked at after it was moved out of the
//!   way, not before, so an edit made in the last moment is seen.
//! - Whatever is not known to be saved elsewhere is moved to the conflicts
//!   folder, never deleted. What is removed goes to a folder where it stays
//!   for some weeks.
//!
//! The folder itself is known by its mark, a small file with a number that
//! the state has too. A place where a drive is not connected has another
//! mark or none.

use std::cell::Cell;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::{CWD, OFlags, RenameFlags, renameat_with};
use sha2::{Digest, Sha256};

pub(crate) type Hash = [u8; 32];

/// A file half written.
const PART: &str = ".hewn-sync.part";
/// `.hewn-sync-HASH-N.tmp`: a file on its way in or out. If its contents
/// have that hash it can go; if not, it is somebody's edit (see `recover`).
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
    Bytes(&'a [u8]),
    File(&'a Path),
}

/// A folder of items, and the folders for copies from conflicts and for
/// what was removed.
pub(crate) struct Place {
    pub folder: PathBuf,
    pub conflicts: PathBuf,
    pub removed: PathBuf,
    pub max: usize,
    /// Whether `put` moves what it may drop to the removed files instead.
    pub retire: Cell<bool>,
    /// Changed since the last `settle_down`.
    changed: Cell<bool>,
    /// Whether to try exchanging two files; tests turn it off.
    exchange: bool,
}

impl Place {
    pub fn new(folder: &Path, state: &Path, max: usize) -> Self {
        Self { folder: folder.to_owned(), conflicts: beside(state, "conflicts"), removed: beside(state, "removed"), max, retire: Cell::new(false), changed: Cell::new(false), exchange: true }
    }

    pub fn look(&self, file: &str) -> io::Result<Look> {
        look(&self.folder.join(file), self.max)
    }

    pub fn mark(&self) -> Option<Mark> {
        match look(&self.folder.join(MARK), 1024) {
            Ok(Look::File { data: Some(data), .. }) => Mark::read(std::str::from_utf8(&data).ok()?),
            _ => None,
        }
    }

    /// Makes the folder if need be and gives it a new mark.
    pub fn set_mark(&self, mark: &Mark) -> io::Result<File> {
        private_folder(&self.folder)?;
        let path = self.folder.join(MARK);
        if self.mark().is_none() {
            // Not a mark at all: nothing that has to stay.
            write_new(&path, Fill::Bytes(mark.text().as_bytes()))?;
            sync_folder_entry(&self.folder)?;
        }
        let file = self.hold()?;
        write_mark(&file, mark)?;
        Ok(file)
    }

    /// Opens the mark of a folder that has one. The open file holds a lock
    /// on the folder, and keeps its drive from being put away meanwhile.
    pub fn hold(&self) -> io::Result<File> {
        let file = OpenOptions::new().read(true).write(true).custom_flags(OFlags::NOFOLLOW.bits() as i32).open(self.folder.join(MARK))?;
        match file.try_lock() {
            Err(fs::TryLockError::WouldBlock) => Err(ErrorKind::ResourceBusy.into()),
            // Some network file systems have no locks.
            Err(fs::TryLockError::Error(_)) | Ok(()) => Ok(file),
        }
    }

    pub fn unmark(&self) {
        let _ = fs::remove_file(self.folder.join(MARK));
    }

    /// Puts contents under a name. What was there may be dropped only when
    /// its hash is among `droppable`, or it was the same.
    pub fn put(&self, file: &str, fill: Fill<'_>, droppable: &[Hash]) -> io::Result<Put> {
        let target = self.folder.join(file);
        if matches!(target.symlink_metadata(), Ok(m) if !m.is_file()) {
            return Ok(Put::NotAFile);
        }
        let (moving, new) = self.prepare(fill)?;
        let result = self.swap(&moving, &target, file, new, droppable);
        if result.is_err() || matches!(result, Ok(Put::NotAFile)) {
            // Only what was brought here may be thrown away.
            self.drop_if(&moving, &[new])?;
        }
        self.changed.set(true);
        result
    }

    fn swap(&self, moving: &Path, target: &Path, file: &str, new: Hash, droppable: &[Hash]) -> io::Result<Put> {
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
                    return match look(moving, 0)? {
                        Look::Missing => Ok(Put::Done),
                        Look::NotAFile => {
                            renameat_with(CWD, moving, CWD, target, RenameFlags::EXCHANGE)?;
                            Ok(Put::NotAFile)
                        }
                        Look::File { hash, .. } if hash == new || droppable.contains(&hash) => self.drop_old(moving, file, &hash, new).map(|()| Put::Done),
                        Look::File { hash, .. } => self.keep_copy(moving, file, &hash).map(Put::Kept),
                    };
                }
                Err(rustix::io::Errno::NOENT) => {}
                Err(rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS | rustix::io::Errno::NOTSUP) => {
                    // A file system that cannot exchange: the old one moves
                    // out of the way first. If all stops between the two,
                    // `recover` puts it back.
                    let aside = self.moving(&new);
                    match fs::rename(target, &aside) {
                        Err(e) if e.kind() == ErrorKind::NotFound => continue,
                        other => other?,
                    }
                    if let Err(e) = rename_new(moving, target) {
                        // Somebody wrote the file anew, or the disk fails.
                        let _ = rename_new(&aside, target);
                        if e.kind() == ErrorKind::AlreadyExists {
                            if let Look::File { hash, .. } = look(&aside, 0)? {
                                self.drop_if(&aside, droppable)?;
                                if aside.symlink_metadata().is_ok() {
                                    self.keep_copy(&aside, file, &hash)?;
                                }
                            }
                            continue;
                        }
                        return Err(e);
                    }
                    return match look(&aside, 0)? {
                        Look::File { hash, .. } if hash == new || droppable.contains(&hash) => self.drop_old(&aside, file, &hash, new).map(|()| Put::Done),
                        Look::File { hash, .. } => self.keep_copy(&aside, file, &hash).map(Put::Kept),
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

    /// Removes a file, but only with the contents that are known. With
    /// `keep` it goes to the folder for removed files.
    pub fn take_away(&self, file: &str, known: &Hash, keep: bool) -> io::Result<Taken> {
        let target = self.folder.join(file);
        match target.symlink_metadata() {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Taken::Done),
            Err(e) => return Err(e),
            Ok(m) if !m.is_file() => return Ok(Taken::NotAFile),
            Ok(_) => {}
        }
        let moving = self.moving(known);
        fs::rename(&target, &moving)?;
        self.changed.set(true);
        let edited = match look(&moving, 0) {
            Ok(Look::File { hash, .. }) if hash == *known => {
                if keep {
                    self.keep_removed(&moving, file, &hash)?;
                } else {
                    fs::remove_file(&moving)?;
                }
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
    /// from its place, and keeps edits that lie between two places as copies.
    /// What cannot be read stays where it is.
    pub fn recover(&self, known: &[(&str, Hash)], extension: &str) -> io::Result<()> {
        let entries = match fs::read_dir(&self.folder) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            other => other?,
        };
        let names: Vec<String> = entries.flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
        for name in &names {
            let path = self.folder.join(name);
            if name == PART {
                let _ = fs::remove_file(&path);
                continue;
            }
            let Some(expected) = name.strip_prefix(MOVING).and_then(|n| n.strip_suffix(".tmp")).and_then(|n| n.split('-').next()) else { continue };
            let Ok(Look::File { hash, .. }) = look(&path, 0) else { continue };
            let its: Vec<&str> = known.iter().filter(|k| k.1 == hash).map(|k| k.0).collect();
            if let Some(file) = its.iter().find(|f| matches!(self.look(f), Ok(Look::Missing))) {
                rename_new(&path, &self.folder.join(file))?;
                self.changed.set(true);
            } else if hex(&hash) == expected || !its.is_empty() {
                fs::remove_file(&path)?;
            } else {
                // The file whose new contents it made room for.
                let has = |n: &&String| !n.starts_with('.') && matches!(self.look(n), Ok(Look::File { hash, .. }) if hex(&hash) == expected);
                let file = names.iter().find(has).cloned().unwrap_or_else(|| format!("recovered.{extension}"));
                self.keep_copy(&path, &file, &hash)?;
            }
        }
        Ok(())
    }

    /// Deletes files that were removed longer than `age` seconds ago.
    pub fn forget_removed(&self, age: u64) {
        for group in fs::read_dir(&self.removed).into_iter().flatten().flatten() {
            let at = group.file_name().to_str().and_then(removed_at);
            if at.is_some_and(|at| seconds().saturating_sub(at) > age) {
                let _ = fs::remove_dir_all(group.path());
            }
        }
    }

    /// Makes sure that what was done in the folder survives a power cut.
    /// Call it before the state is saved: a state that knows files the disk
    /// lost would read as "removed here".
    pub fn settle_down(&self) -> io::Result<()> {
        if self.changed.replace(false) { sync_folder_entry(&self.folder) } else { Ok(()) }
    }

    /// A name nothing has: what `recover` could not read may still be there.
    fn moving(&self, expected: &Hash) -> PathBuf {
        let name = |n: u32| self.folder.join(format!("{MOVING}{}-{n}.tmp", hex(expected)));
        (0..).map(name).find(|p| p.symlink_metadata().is_err()).expect("some number is free")
    }

    fn prepare(&self, fill: Fill<'_>) -> io::Result<(PathBuf, Hash)> {
        let part = self.folder.join(PART);
        let hash = write_new(&part, fill)?;
        let moving = self.moving(&hash);
        fs::rename(part, &moving)?;
        Ok((moving, hash))
    }

    fn drop_if(&self, path: &Path, droppable: &[Hash]) -> io::Result<()> {
        match look(path, 0)? {
            Look::File { hash, .. } if droppable.contains(&hash) => fs::remove_file(path),
            _ => Ok(()),
        }
    }

    /// `conflicts/HASH/NAME`: the same contents again take the same place.
    fn keep_copy(&self, from: &Path, file: &str, hash: &Hash) -> io::Result<PathBuf> {
        self.move_to(from, &self.conflicts, self.conflicts.join(&hex(hash)[..16]), file)
    }

    fn keep_removed(&self, from: &Path, file: &str, hash: &Hash) -> io::Result<PathBuf> {
        self.move_to(from, &self.removed, self.removed.join(format!("{}-{}", seconds(), &hex(hash)[..16])), file)
    }

    fn drop_old(&self, old: &Path, file: &str, hash: &Hash, new: Hash) -> io::Result<()> {
        if self.retire.get() && *hash != new { self.keep_removed(old, file, hash).map(|_| ()) } else { fs::remove_file(old) }
    }

    fn move_to(&self, from: &Path, base: &Path, group: PathBuf, file: &str) -> io::Result<PathBuf> {
        private_folder(&group)?;
        let copy = group.join(file);
        match fs::rename(from, &copy) {
            Err(e) if e.kind() == ErrorKind::CrossesDevices => {
                let part = group.join(PART);
                write_new(&part, Fill::File(from))?;
                fs::rename(part, &copy)?;
                sync_folder_entry(&group)?;
                fs::remove_file(from)?;
            }
            other => {
                other?;
                sync_folder_entry(&group)?;
            }
        }
        sync_folder_entry(base)?;
        Ok(copy)
    }
}

/// When a file was removed, from the name of its group.
pub(crate) fn removed_at(group: &str) -> Option<u64> {
    group.split_once('-')?.0.parse().ok()
}

pub(crate) fn seconds() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// SHA-256 that takes CRLF and LF for the same: servers and programs change
/// line ends, and both formats mean the same with either.
#[derive(Default)]
struct Hasher {
    sha: Sha256,
    /// A CR was read and it is not known yet what follows.
    cr: bool,
}

impl Hasher {
    fn update(&mut self, mut bytes: &[u8]) {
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
    let (mut hasher, mut data, mut piece) = (Hasher::default(), Some(Vec::new()), vec![0; 64 << 10]);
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

/// Renames only if nothing has the new name.
fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        Err(rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS | rustix::io::Errno::NOTSUP) => match to.symlink_metadata() {
            Ok(_) => Err(ErrorKind::AlreadyExists.into()),
            Err(e) if e.kind() == ErrorKind::NotFound => fs::rename(from, to),
            Err(e) => Err(e),
        },
        other => Ok(other?),
    }
}

/// Writes a file that must not be there yet, readable by the person only:
/// these are their contacts and plans. A leftover or a link with its name
/// is removed, never written through.
fn write_new(path: &Path, fill: Fill<'_>) -> io::Result<Hash> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    let mut hasher = Hasher::default();
    let mut add = |bytes: &[u8]| {
        hasher.update(bytes);
        file.write_all(bytes)
    };
    let written = match fill {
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
    if let Err(e) = written.and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(path);
        return Err(e);
    }
    Ok(hasher.finish())
}

/// Replaces a file only this library writes.
pub(crate) fn replace_own(path: &Path, data: &[u8]) -> io::Result<()> {
    let new = beside(path, "new");
    write_new(&new, Fill::Bytes(data))?;
    fs::rename(&new, path)?;
    sync_folder_entry(parent(path))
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

/// Makes renames and removals in a folder last.
pub(crate) fn sync_folder_entry(folder: &Path) -> io::Result<()> {
    match File::open(folder)?.sync_all() {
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
    fn putting_and_taking_with_and_without_exchange() {
        for exchange in [true, false] {
            let base = std::env::temp_dir().join(format!("hewn-sync-files-{}-{exchange}", std::process::id()));
            let _ = fs::remove_dir_all(&base);
            let mut place = Place::new(&base.join("folder"), &base.join("state"), 100);
            private_folder(&place.folder).unwrap();
            place.exchange = exchange;
            let file = place.folder.join("a.ics");
            assert!(matches!(place.put("a.ics", Fill::Bytes(b"one"), &[]).unwrap(), Put::Done));
            assert!(matches!(place.put("a.ics", Fill::Bytes(b"two"), &[hash(b"one")]).unwrap(), Put::Done));
            assert!(!place.conflicts.exists());
            fs::write(&file, "edited").unwrap();
            let Put::Kept(copy) = place.put("a.ics", Fill::Bytes(b"three"), &[hash(b"two")]).unwrap() else { panic!() };
            assert_eq!((fs::read(copy).unwrap(), fs::read(&file).unwrap()), (b"edited".to_vec(), b"three".to_vec()));

            assert!(matches!(place.take_away("a.ics", &hash(b"two"), true).unwrap(), Taken::Edited));
            assert_eq!(fs::read(&file).unwrap(), b"three");
            assert!(matches!(place.take_away("a.ics", &hash(b"three"), true).unwrap(), Taken::Done));
            assert!(matches!(place.take_away("a.ics", &hash(b"three"), true).unwrap(), Taken::Done));

            assert_eq!(fs::read_dir(&place.removed).unwrap().count(), 1);
            place.forget_removed(60);
            assert_eq!(fs::read_dir(&place.removed).unwrap().count(), 1);

            std::os::unix::fs::symlink("elsewhere", &file).unwrap();
            assert!(matches!(place.put("a.ics", Fill::Bytes(b"four"), &[]).unwrap(), Put::NotAFile));
            fs::remove_file(&file).unwrap();
            assert_eq!(fs::read_dir(&place.folder).unwrap().count(), 0);
            fs::remove_dir_all(&base).unwrap();
        }
    }
}
