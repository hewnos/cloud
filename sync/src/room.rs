// SPDX-License-Identifier: GPL-3.0-or-later
//! Room on the disk for a folder of files: how much of it the versions kept
//! beside the state may take, and which go first when it is needed.
//!
//! Conflicts are never touched, nor is a version written on this computer
//! that the server was not seen to have.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rustix::fs::statvfs;

use crate::error::Result;
use crate::files::{beside, is_mine, parent, removed_at, seconds};
use crate::folder::{drop_copy, entries, kept_in};

/// Versions of one file.
const VERSIONS: usize = 10;
const MOST_FILES: usize = 100_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Disk {
    pub total: u64,
    pub free: u64,
}

impl Disk {
    pub fn of(path: &Path) -> io::Result<Self> {
        let s = statvfs(path)?;
        Ok(Self { total: s.f_blocks * s.f_frsize, free: s.f_bavail * s.f_frsize })
    }

    /// Never filled by a sync: programs and the state need some.
    pub fn spare(self) -> u64 {
        (self.total / 100).min(100 << 20)
    }

    /// Kept versions make way when less than this is free.
    fn comfortable(self) -> u64 {
        (self.total / 20).min(2 << 30)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Kept {
    /// When it was put there.
    at: u64,
    size: u64,
    file: String,
    copy: PathBuf,
    replaced: bool,
    mine: bool,
}

/// Lets kept versions go that are too many, and the oldest until `want`
/// bytes fit on their disk as well. Whether any went for want of room.
pub(crate) fn make_room(state: &Path, want: u64) -> Result<bool> {
    match Disk::of(parent(state)) {
        // Nothing was kept yet.
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        disk => clear(state, disk?, want),
    }
}

fn clear(state: &Path, disk: Disk, want: u64) -> Result<bool> {
    let mut all = Vec::new();
    for (base, replaced) in [(beside(state, "removed"), false), (beside(state, "replaced"), true)] {
        for (name, group) in entries(&base)? {
            let Some(at) = removed_at(&name) else { continue };
            for (file, copy) in kept_in(&group, true)? {
                let size = copy.symlink_metadata().map_or(0, |m| m.len());
                all.push(Kept { at, size, file, copy, replaced, mine: is_mine(&name) });
            }
        }
    }
    if all.is_empty() {
        return Ok(false);
    }
    let (go, for_room) = superfluous(all, disk, want, seconds());
    for kept in go {
        drop_copy(&kept.copy, state)?;
    }
    Ok(for_room)
}

/// `now`: what was put there within a day before it stays, but for more than
/// ten versions of one file.
fn superfluous(mut all: Vec<Kept>, disk: Disk, want: u64, now: u64) -> (Vec<Kept>, bool) {
    all.retain(|k| !k.mine);
    // The latest first.
    all.sort_by(|a, b| (b.at, &b.copy).cmp(&(a.at, &a.copy)));
    let mut versions: HashMap<String, usize> = HashMap::new();
    let (mut stay, mut go) = (Vec::new(), Vec::new());
    for kept in all {
        let count = versions.entry(kept.file.clone()).or_default();
        *count += usize::from(kept.replaced);
        if kept.replaced && *count > VERSIONS { go.push(kept) } else { stay.push(kept) }
    }
    let mut bytes: u64 = stay.iter().map(|k| k.size).sum();
    let mut count = stay.len();
    let mut free = disk.free + go.iter().map(|k| k.size).sum::<u64>();
    let before = go.len();
    stay.retain(|k| k.at.saturating_add(24 * 60 * 60) < now);
    // Not in vain: if all of it is not enough, it does not go for this. For a
    // file that comes, just enough will do.
    let most = free + stay.iter().map(|k| k.size).sum::<u64>();
    let comfortable = disk.comfortable().max(disk.spare()).saturating_add(want);
    let just_enough = if want > 0 { disk.spare().saturating_add(want) } else { u64::MAX };
    let goal = [comfortable, just_enough].into_iter().find(|goal| *goal <= most).unwrap_or(0);
    while bytes > disk.total / 10 || count > MOST_FILES || free < goal {
        let Some(oldest) = stay.pop() else { break };
        bytes -= oldest.size;
        free += oldest.size;
        count -= 1;
        go.push(oldest);
    }
    let for_room = go.len() > before;
    (go, for_room)
}

/// Whether two places are on one disk, so that room made at one helps the
/// other.
pub(crate) fn same_disk(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let disk = |p: &Path| fs::metadata(p).ok().map(|m| m.dev());
    disk(a).is_some() && disk(a) == disk(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept(at: u64, size: u64, file: &str, replaced: bool, mine: bool) -> Kept {
        Kept { at, size, file: file.into(), copy: format!("/{file}/{at}").into(), replaced, mine }
    }

    const LATER: u64 = 1_000_000;

    fn times(go: &[Kept]) -> Vec<u64> {
        let mut all: Vec<u64> = go.iter().map(|k| k.at).collect();
        all.sort_unstable();
        all
    }

    #[test]
    fn what_goes_first() {
        let roomy = Disk { total: 1_000_000, free: 500_000 };
        // Ten versions of a file, and any number of files.
        let all: Vec<Kept> = (0..15).map(|at| kept(at, 1, "a", true, false)).chain((20..40).map(|at| kept(at, 1, "b", false, false))).collect();
        let (go, for_room) = superfluous(all, roomy, 0, LATER);
        assert_eq!((times(&go), for_room), (vec![0, 1, 2, 3, 4], false));
        // A tenth of the disk, the oldest first, and never what only this
        // computer had.
        let all: Vec<Kept> = (0..10).map(|at| kept(at, 20_000, &at.to_string(), at % 2 == 0, at == 1)).collect();
        let (go, for_room) = superfluous(all.clone(), roomy, 0, LATER);
        assert_eq!((times(&go), for_room), (vec![0, 2, 3, 4], true));
        // As many as are in the way of a new file.
        let full = Disk { total: 10_000_000, free: 500_000 };
        assert_eq!(times(&superfluous(all.clone(), full, 0, LATER).0), Vec::<u64>::new());
        assert_eq!(times(&superfluous(all.clone(), full, 30_000, LATER).0), [0, 2]);
        // Not at all if that is not enough.
        assert_eq!(times(&superfluous(all.clone(), full, 1 << 40, LATER).0), Vec::<u64>::new());
        assert_eq!(times(&superfluous(all.clone(), full, 180_000, LATER).0), [0, 2, 3, 4, 5, 6, 7, 8, 9]);
        // Enough for the file, but for no more than that.
        assert_eq!(times(&superfluous(all.clone(), full, 560_000, LATER).0), [0, 2, 3, 4, 5, 6, 7, 8]);
        // What was put there today stays.
        assert_eq!(times(&superfluous(all.clone(), full, 30_000, 24 * 60 * 60).0), Vec::<u64>::new());
        assert_eq!(times(&superfluous(all, roomy, 0, 24 * 60 * 60 + 3).0), [0, 2]);
        let disk = Disk { total: 1_000_000_000_000, free: 1_500_000_000 };
        assert_eq!(times(&superfluous(vec![kept(100, 3000, "thesis", false, false)], disk, 0, 200).0), Vec::<u64>::new());
    }

    #[test]
    fn what_only_this_computer_had_stays() {
        let base = std::env::temp_dir().join(format!("hewn-sync-room-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let state = base.join("state");
        for (group, file) in [("removed/5-aa", "a/b"), ("replaced/6-bb", "a/b"), ("replaced/7-cc-mine", "a/b"), ("conflicts/dd", "a/b")] {
            let (what, group) = group.split_once('/').unwrap();
            let copy = beside(&state, what).join(group).join(file);
            fs::create_dir_all(parent(&copy)).unwrap();
            fs::write(copy, "x").unwrap();
        }
        // Two bytes short of comfortable.
        let disk = Disk { total: 1_000_000, free: 49_998 };
        assert!(clear(&state, disk, 0).unwrap());
        let left = |what: &str| fs::read_dir(beside(&state, what)).map_or(0, Iterator::count);
        assert_eq!((left("removed"), left("replaced"), left("conflicts")), (0, 1, 1));
        assert!(beside(&state, "replaced").join("7-cc-mine/a/b").exists());
        assert!(!clear(&state, disk, 0).unwrap());
        fs::remove_dir_all(&base).unwrap();
    }
}
