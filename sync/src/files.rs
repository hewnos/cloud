// SPDX-License-Identifier: GPL-3.0-or-later
//! Changing files that other programs change too. Two rules hold for every
//! function here:
//!
//! - What is replaced or removed is looked at after it was moved out of the
//!   way, not before, so an edit made in the last moment is seen.
//! - Whatever is not known to be saved elsewhere is moved to the conflicts
//!   folder, never deleted.

use std::cell::Cell;
use std::collections::HashSet;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::{CWD, OFlags, RenameFlags, renameat_with};
use sha2::{Digest, Sha256};

pub(crate) type Hash = [u8; 32];

/// A file half written.
const PART: &str = ".hewn-sync.part";
/// `.hewn-sync-HASH.tmp`: a file on its way in or out. If its contents have
/// that hash it can go; if not, it is somebody's edit (see `recover`).
const MOVING: &str = ".hewn-sync-";
/// Shows that this folder was synced before. Without it, a folder that
/// looks empty may be the place where a drive is not connected.
const MARK: &str = ".hewn-sync";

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

/// A folder of items, and the folder for copies from conflicts.
pub(crate) struct Place {
    pub folder: PathBuf,
    pub conflicts: PathBuf,
    pub max: usize,
    /// Changed since the last `settle_down`.
    changed: Cell<bool>,
    /// Whether to try exchanging two files; tests turn it off.
    exchange: bool,
}

impl Place {
    pub fn new(folder: &Path, conflicts: PathBuf, max: usize) -> Self {
        Self { folder: folder.to_owned(), conflicts, max, changed: Cell::new(false), exchange: true }
    }

    pub fn look(&self, file: &str) -> io::Result<Look> {
        look(&self.folder.join(file), self.max)
    }

    pub fn is_marked(&self) -> bool {
        self.folder.join(MARK).symlink_metadata().is_ok()
    }

    /// Makes the folder and marks it.
    pub fn mark(&self) -> io::Result<()> {
        if !self.is_marked() {
            private_folder(&self.folder)?;
            OpenOptions::new().write(true).create_new(true).mode(0o600).open(self.folder.join(MARK))?;
        }
        Ok(())
    }

    /// Removes the mark and, when nothing else is in it, the folder.
    pub fn unmark(&self) {
        let _ = fs::remove_file(self.folder.join(MARK));
        let _ = fs::remove_dir(&self.folder);
    }

    /// Puts contents under a name. What was there may be dropped only when
    /// its hash is among `droppable`, or it was the same.
    pub fn put(&self, file: &str, fill: Fill<'_>, droppable: &[Hash]) -> io::Result<Put> {
        private_folder(&self.folder)?;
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
                        Look::File { hash, .. } if hash == new || droppable.contains(&hash) => fs::remove_file(moving).map(|()| Put::Done),
                        Look::File { hash, .. } => self.keep_copy(moving, file, &hash).map(Put::Kept),
                    };
                }
                Err(rustix::io::Errno::NOENT) => {}
                Err(rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS | rustix::io::Errno::NOTSUP) => {
                    // A file system that cannot exchange: copy first.
                    let kept = match look(target, 0)? {
                        Look::Missing => continue,
                        Look::NotAFile => return Ok(Put::NotAFile),
                        Look::File { hash, .. } if hash == new || droppable.contains(&hash) => Put::Done,
                        Look::File { hash, .. } => Put::Kept(self.copy_to_conflicts(target, file, &hash)?),
                    };
                    fs::rename(moving, target)?;
                    return Ok(kept);
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(ErrorKind::ResourceBusy.into())
    }

    /// Removes a file, but only with the contents that are known.
    pub fn take_away(&self, file: &str, known: &Hash) -> io::Result<Taken> {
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
                fs::remove_file(&moving)?;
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

    /// After a run that was cut off: finds edits that lie between two
    /// places and keeps them as copies.
    pub fn recover(&self, known: &HashSet<Hash>, extension: &str) -> io::Result<()> {
        let entries = match fs::read_dir(&self.folder) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            other => other?,
        };
        let names: Vec<String> = entries.flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
        for name in &names {
            let path = self.folder.join(name);
            if name == PART {
                fs::remove_file(&path)?;
                continue;
            }
            let Some(expected) = name.strip_prefix(MOVING).and_then(|n| n.strip_suffix(".tmp")) else { continue };
            let Look::File { hash, .. } = look(&path, 0)? else { continue };
            if hex(&hash) == expected || known.contains(&hash) {
                fs::remove_file(&path)?;
                continue;
            }
            // The file whose new contents it made room for.
            let has = |n: &&String| !n.starts_with('.') && matches!(self.look(n), Ok(Look::File { hash, .. }) if hex(&hash) == expected);
            let file = names.iter().find(has).cloned().unwrap_or_else(|| format!("recovered.{extension}"));
            self.keep_copy(&path, &file, &hash)?;
        }
        Ok(())
    }

    /// Makes sure that what was done in the folder survives a power cut.
    /// Call it before the state is saved: a state that knows files the disk
    /// lost would read as "removed here".
    pub fn settle_down(&self) -> io::Result<()> {
        if self.changed.replace(false) { sync_folder_entry(&self.folder) } else { Ok(()) }
    }

    fn moving(&self, expected: &Hash) -> PathBuf {
        self.folder.join(format!("{MOVING}{}.tmp", hex(expected)))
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
    fn copy_place(&self, file: &str, hash: &Hash) -> io::Result<PathBuf> {
        let folder = self.conflicts.join(&hex(hash)[..16]);
        private_folder(&folder)?;
        Ok(folder.join(file))
    }

    fn keep_copy(&self, from: &Path, file: &str, hash: &Hash) -> io::Result<PathBuf> {
        let copy = self.copy_place(file, hash)?;
        match fs::rename(from, &copy) {
            Err(e) if e.kind() == ErrorKind::CrossesDevices => {
                self.copy_to_conflicts(from, file, hash)?;
                fs::remove_file(from)?;
            }
            other => other?,
        }
        self.sync_copy(&copy)?;
        Ok(copy)
    }

    fn copy_to_conflicts(&self, from: &Path, file: &str, hash: &Hash) -> io::Result<PathBuf> {
        let copy = self.copy_place(file, hash)?;
        let part = copy.with_file_name(PART);
        write_new(&part, Fill::File(from))?;
        fs::rename(part, &copy)?;
        self.sync_copy(&copy)?;
        Ok(copy)
    }

    fn sync_copy(&self, copy: &Path) -> io::Result<()> {
        sync_folder_entry(copy.parent().expect("made with a parent"))?;
        sync_folder_entry(&self.conflicts)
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
    let (mut hasher, mut data, mut piece) = (Sha256::new(), Some(Vec::new()), vec![0; 64 << 10]);
    loop {
        let n = match file.read(&mut piece) {
            Ok(0) => return Ok(Look::File { hash: hasher.finalize().into(), data }),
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
    let mut hasher = Sha256::new();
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
    Ok(hasher.finalize().into())
}

/// Replaces a file only this library writes.
pub(crate) fn replace_own(path: &Path, data: &[u8]) -> io::Result<()> {
    let new = beside(path, "new");
    write_new(&new, Fill::Bytes(data))?;
    fs::rename(&new, path)?;
    sync_folder_entry(path.parent().unwrap_or(Path::new(".")))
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
    Sha256::digest(data).into()
}

pub(crate) fn hex(hash: &Hash) -> String {
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn putting_and_taking_with_and_without_exchange() {
        for exchange in [true, false] {
            let base = std::env::temp_dir().join(format!("hewn-sync-files-{}-{exchange}", std::process::id()));
            let _ = fs::remove_dir_all(&base);
            let mut place = Place::new(&base.join("folder"), base.join("conflicts"), 100);
            place.exchange = exchange;
            let file = place.folder.join("a.ics");
            assert!(matches!(place.put("a.ics", Fill::Bytes(b"one"), &[]).unwrap(), Put::Done));
            assert!(matches!(place.put("a.ics", Fill::Bytes(b"two"), &[hash(b"one")]).unwrap(), Put::Done));
            assert!(!place.conflicts.exists());
            fs::write(&file, "edited").unwrap();
            let Put::Kept(copy) = place.put("a.ics", Fill::Bytes(b"three"), &[hash(b"two")]).unwrap() else { panic!() };
            assert_eq!((fs::read(copy).unwrap(), fs::read(&file).unwrap()), (b"edited".to_vec(), b"three".to_vec()));

            assert!(matches!(place.take_away("a.ics", &hash(b"two")).unwrap(), Taken::Edited));
            assert_eq!(fs::read(&file).unwrap(), b"three");
            assert!(matches!(place.take_away("a.ics", &hash(b"three")).unwrap(), Taken::Done));
            assert!(matches!(place.take_away("a.ics", &hash(b"three")).unwrap(), Taken::Done));

            std::os::unix::fs::symlink("elsewhere", &file).unwrap();
            assert!(matches!(place.put("a.ics", Fill::Bytes(b"four"), &[]).unwrap(), Put::NotAFile));
            fs::remove_file(&file).unwrap();
            assert_eq!(fs::read_dir(&place.folder).unwrap().count(), 0);
            fs::remove_dir_all(&base).unwrap();
        }
    }
}
