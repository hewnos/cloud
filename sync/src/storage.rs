// SPDX-License-Identifier: GPL-3.0-or-later
//! Files on the server (WebDAV, RFC 4918, and what Nextcloud adds): finding
//! them, and getting, sending, moving and removing one at a time. A file is
//! changed or removed only in the version the caller knows, a folder removed
//! only when it is empty.

use std::cell::RefCell;
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use url::Url;

use crate::address::{folder, item, name_in, same_place, usable_name};
use crate::dav::{Client, multistatus};
use crate::error::{Error, Result};
use crate::http::{Call, Cancel, Piece, check};
use crate::xml::Ns;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryType {
    /// Its size is missing when the server does not say.
    File { size: Option<u64> },
    Folder,
}

/// A file or folder as the server lists it. The name comes from the server
/// and may hold anything but control characters, a slash too: look at it
/// before using it on a disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub entry_type: EntryType,
    /// Stands for this version. Nextcloud gives a folder a new one when
    /// anything inside it changes, however deep. Other servers do not.
    pub etag: Option<String>,
    /// The server's number for it, which stays when it is renamed or moved.
    pub id: Option<String>,
    pub modified: Option<SystemTime>,
    /// Whether it may be written: for a folder, whether files and folders
    /// may be made in it. True when the server does not say.
    pub can_write: bool,
    pub can_remove: bool,
    pub can_move: bool,
    /// Encrypted by another program on the person's devices: the server has
    /// neither its name nor its contents.
    pub encrypted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderList {
    /// The folder's own tag.
    pub etag: Option<String>,
    pub entries: Vec<Entry>,
    /// Names of entries the server could not say anything about just now.
    /// They are neither there nor gone.
    pub unreadable: Vec<String>,
    /// Entries whose names cannot be used.
    pub skipped: usize,
}

/// What a file is written over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Only<'a> {
    /// Nothing: there is no file of this name yet.
    New,
    /// This version.
    Version(&'a str),
}

const NO_VERSION: Error = Error::BadAnswer("a file without a tag");

impl Client {
    /// The address of the folder with all of the account's files.
    pub fn files(&self) -> Result<String> {
        let mut places = Vec::new();
        // On Nextcloud: from …/principals/users/ID/ to …/files/ID/. ID is
        // not always the name the person signs in with.
        let principals = self.principals();
        for principal in principals.iter().flatten() {
            let mut place = principal.clone();
            if let Some((before, id)) = principal.path().trim_end_matches('/').rsplit_once("/principals/users/") {
                place.set_path(&format!("{before}/files/{id}/"));
                places.push(place);
            }
        }
        places.push(self.http.home().clone());
        for place in &places {
            match self.list_folder(place.as_str(), false) {
                Ok(_) => return Ok(folder(place.clone()).into()),
                Err(Error::NotFound | Error::Forbidden | Error::Status(_) | Error::BadAnswer(_)) => {}
                Err(e) => return Err(e),
            }
        }
        // A server with files only has no principals: that is no news.
        match principals {
            Err(e) if e != Error::NothingToSync => Err(e),
            _ => Err(Error::NothingToSync),
        }
    }

    /// What is directly inside a folder.
    pub fn folder(&self, address: &str) -> Result<FolderList> {
        self.list_folder(address, true)
    }

    fn list_folder(&self, address: &str, inside: bool) -> Result<FolderList> {
        const PROPS: &str = "<d:resourcetype/><d:getetag/><d:getcontentlength/><d:getlastmodified/><o:fileid/><o:permissions/><n:is-encrypted/>";
        let url = self.place(address)?;
        let answer = self.propfind(&url, u8::from(inside), PROPS)?;
        let mut list = FolderList { etag: None, entries: Vec::new(), unreadable: Vec::new(), skipped: 0 };
        let mut itself = false;
        for response in multistatus(&answer)?.responses() {
            // Something was left out: it would look removed.
            if response.status == Some(507) {
                return Err(Error::TooLarge);
            }
            let place = self.http.resolve(&answer.url, response.href)?;
            let is_folder = response.found(Ns::Dav, "resourcetype").is_some_and(|t| t.child(Ns::Dav, "collection").is_some());
            if same_place(&place, &answer.url) {
                if !is_folder {
                    return Err(Error::BadAnswer("not a folder"));
                }
                (itself, list.etag) = (true, response.etag());
                continue;
            }
            let Some(name) = name_in(&answer.url, &place)? else {
                list.skipped += 1;
                continue;
            };
            // Without a type it is one the server could not look at.
            if response.found(Ns::Dav, "resourcetype").is_none() {
                list.unreadable.push(name);
                continue;
            }
            let text = |ns, name| response.found(ns, name).map(|e| e.text.trim()).filter(|t| !t.is_empty());
            let entry_type = if is_folder { EntryType::Folder } else { EntryType::File { size: text(Ns::Dav, "getcontentlength").and_then(|t| t.parse().ok()) } };
            let may = |letters: &str| text(Ns::OwnCloud, "permissions").is_none_or(|p| letters.chars().all(|l| p.contains(l)));
            list.entries.push(Entry {
                name,
                entry_type,
                etag: response.etag(),
                id: text(Ns::OwnCloud, "fileid").map(str::to_owned),
                modified: text(Ns::Dav, "getlastmodified").and_then(read_date),
                can_write: may(if is_folder { "CK" } else { "W" }),
                can_remove: may("D"),
                can_move: may("NV"),
                encrypted: text(Ns::Nextcloud, "is-encrypted") == Some("1"),
            });
            if list.entries.len() > self.options().max_items {
                return Err(Error::TooLarge);
            }
        }
        // An answer about nothing is not an empty folder.
        if itself { Ok(list) } else { Err(Error::BadAnswer("a folder without itself")) }
    }

    /// Gets a file as it was listed and writes it to `to` piece by piece.
    /// `ChangedOnServer` when it is another version by now, also when that
    /// shows only at the end: what was written is good only after an `Ok`.
    pub fn get_file(&self, folder: &str, entry: &Entry, to: &mut dyn Write) -> Result<()> {
        self.get_rest(folder, entry, 0, to)
    }

    /// The same from a byte on. `BadAnswer` when the server cannot do that:
    /// get all of it then.
    pub(crate) fn get_rest(&self, folder: &str, entry: &Entry, from: u64, to: &mut dyn Write) -> Result<()> {
        let EntryType::File { size } = entry.entry_type else { return Err(Error::BadAnswer("not a file")) };
        // The version is compared with the answer's. To ask for it as well is
        // too much for Apache, which knows no version within a second of a
        // change. Only the rest of a file must be of the same one.
        let mut headers = Vec::new();
        if from > 0 {
            headers.extend(entry.etag.iter().map(|e| ("If-Match", e.clone())));
            headers.push(("Range", format!("bytes={from}-")));
        }
        let answer = self.http.get_file(&self.inside(folder, &entry.name)?, &Call { method: "GET", headers, body: Vec::new() }, from, size, entry.etag.as_deref(), to)?;
        check(answer.status)?;
        if matches!(answer.status, 200 | 206) { Ok(()) } else { Err(Error::BadAnswer("not the whole file")) }
    }

    /// Sends the first `size` bytes of `file` and returns the new version's
    /// tag, if the server gives one; if not, list the folder. With it comes
    /// the SHA-256 of what was sent. A file that is written while it is sent
    /// arrives as a mixture: compare afterward.
    pub fn send_file(&self, folder: &str, name: &str, only: Only<'_>, file: &File, size: u64, modified: Option<SystemTime>) -> Result<(Option<String>, [u8; 32])> {
        let mut headers = vec![("Content-Type", "application/octet-stream".to_owned())];
        headers.push(match only {
            Only::New => ("If-None-Match", "*".to_owned()),
            Only::Version(etag) => ("If-Match", etag.to_owned()),
        });
        if let Some(time) = modified.and_then(|m| m.duration_since(UNIX_EPOCH).ok()) {
            headers.push(("X-OC-MTime", time.as_secs().to_string()));
        }
        let sha: RefCell<Sha256> = RefCell::default();
        let answer = self.http.send_file(&self.inside(folder, name)?, &Call { method: "PUT", headers, body: Vec::new() }, Piece { file, from: 0, size, sha: &sha })?;
        no_folder(answer.status)?;
        Ok((answer.etag, sha.into_inner().finalize().into()))
    }

    /// Sends a large file in pieces, as Nextcloud takes them: into a folder
    /// of its own among the account's uploads and then all at once to its
    /// place. Pieces that are there from an earlier try are not sent again.
    /// `None` when the server does not know this way.
    pub(crate) fn send_in_pieces(&self, folder: &str, name: &str, only: Only<'_>, large: &Large<'_>) -> Result<Option<Sent>> {
        let Large { file, size, modified, session, same } = *large;
        let to = self.inside(folder, name)?;
        let Some(place) = uploads(&to) else { return Ok(None) };
        let place = self::folder(item(&place, session));
        let destination = || ("Destination", to.to_string());
        // The pieces are numbered from 1 to 10,000.
        let piece = self.options().piece.max(size.div_ceil(9_000)).max(1);
        let there: Vec<Entry> = match self.folder(place.as_str()) {
            Ok(list) => list.entries,
            Err(Error::NotFound) => {
                let made = self.http.send(&place, &Call { method: "MKCOL", headers: vec![destination()], body: Vec::new() })?.status;
                if !(200..300).contains(&made) {
                    return Ok(None);
                }
                Vec::new()
            }
            Err(Error::Forbidden | Error::Status(_) | Error::BadAnswer(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        let give_up = |e: Error| {
            // Its room is needed, or it is good for nothing. The server
            // clears old ones away by itself, too.
            let _ = self.http.send(&place, &Call { method: "DELETE", ..Call::default() });
            Err(e)
        };
        let sha: RefCell<Sha256> = RefCell::default();
        for number in 1..=size.div_ceil(piece) {
            let name = format!("{number:05}");
            let from = (number - 1) * piece;
            let part = Piece { file, from, size: piece.min(size - from), sha: &sha };
            if there.iter().any(|e| e.name == name && e.entry_type == EntryType::File { size: Some(part.size) }) {
                add_up(part, &self.options().cancel)?;
                continue;
            }
            let headers = vec![destination(), ("OC-Total-Length", size.to_string()), ("Content-Type", "application/octet-stream".to_owned())];
            match check(self.http.send_file(&item(&place, &name), &Call { method: "PUT", headers, body: Vec::new() }, part)?.status) {
                Ok(()) => {}
                Err(Error::ServerFull) => return give_up(Error::ServerFull),
                Err(e) => return Err(e),
            }
        }
        if !same() {
            return give_up(Error::Disk(ErrorKind::UnexpectedEof));
        }
        let mut headers = vec![destination(), ("OC-Total-Length", size.to_string())];
        headers.push(match only {
            Only::New => ("Overwrite", "F".to_owned()),
            // `If-Match` would be about the pieces.
            Only::Version(etag) => ("If", format!("<{to}> ([{etag}])")),
        });
        if let Some(time) = modified.and_then(|m| m.duration_since(UNIX_EPOCH).ok()) {
            headers.push(("X-OC-MTime", time.as_secs().to_string()));
        }
        let answer = self.http.send_and_wait(&item(&place, ".file"), &Call { method: "MOVE", headers, body: Vec::new() }, size)?;
        match no_folder(answer.status) {
            Ok(()) => Ok(Some((answer.etag, sha.into_inner().finalize().into()))),
            Err(e) => give_up(e),
        }
    }

    /// `ChangedOnServer` when something has this name already.
    pub fn make_folder(&self, folder: &str, name: &str) -> Result<()> {
        match self.http.send(&self.inside(folder, name)?, &Call { method: "MKCOL", ..Call::default() })?.status {
            405 => Err(Error::ChangedOnServer),
            status => no_folder(status),
        }
    }

    /// Moves or renames a file or folder, never over another. The answer is
    /// `ChangedOnServer` when the new name is taken, too. For a folder there
    /// is no version to go by: Nextcloud knows none here, and a move loses
    /// nothing.
    pub fn move_entry(&self, folder: &str, entry: &Entry, to_folder: &str, to_name: &str) -> Result<()> {
        let to = self.inside(to_folder, to_name)?;
        let mut headers = vec![("Destination", to.into()), ("Overwrite", "F".to_owned())];
        if entry.entry_type != EntryType::Folder {
            headers.push(("If-Match", entry.etag.clone().ok_or(NO_VERSION)?));
        }
        match self.http.send(&self.inside(folder, &entry.name)?, &Call { method: "MOVE", headers, body: Vec::new() })?.status {
            // Some of it stayed where it was.
            207 => Err(Error::Forbidden),
            status => no_folder(status),
        }
    }

    /// Removes a file, but only the version that was listed.
    pub fn remove_file(&self, folder: &str, entry: &Entry) -> Result<()> {
        if entry.entry_type == EntryType::Folder {
            return Err(Error::BadAnswer("not a file"));
        }
        let headers = vec![("If-Match", entry.etag.clone().ok_or(NO_VERSION)?)];
        match self.http.send(&self.inside(folder, &entry.name)?, &Call { method: "DELETE", headers, body: Vec::new() })?.status {
            // It is still there, or some of it.
            207 => Err(Error::Forbidden),
            status => check(status),
        }
    }

    /// Removes a folder that is empty; `ChangedOnServer` when it is not.
    /// Servers remove a folder with all that is in it, and Nextcloud cannot
    /// be told "only this version" of a folder. So it is looked at right
    /// before. What somebody puts there in that moment goes to the server's
    /// trash, if it has one.
    pub fn remove_empty_folder(&self, folder: &str, name: &str) -> Result<()> {
        let url = self.inside(folder, name)?;
        let list = self.folder(url.as_str())?;
        if !list.entries.is_empty() || !list.unreadable.is_empty() || list.skipped > 0 {
            return Err(Error::ChangedOnServer);
        }
        match self.http.send(&url, &Call { method: "DELETE", ..Call::default() })?.status {
            // Some of it stayed.
            207 => Err(Error::Forbidden),
            status => check(status),
        }
    }

    /// The address of what is at `path`, names parted by `/`, below a folder.
    pub(crate) fn below(&self, folder: &str, path: &str) -> Result<String> {
        let mut url = self.place(folder)?;
        for name in path.split('/').filter(|name| !name.is_empty()) {
            url = self::folder(self.inside(url.as_str(), name)?);
        }
        Ok(url.into())
    }

    fn place(&self, address: &str) -> Result<Url> {
        let url = Url::parse(address).map_err(|_| Error::Address("it is not a web address"))?;
        self.http.allowed(&url)?;
        Ok(folder(url))
    }

    fn inside(&self, folder: &str, name: &str) -> Result<Url> {
        let url = self.place(folder)?;
        if usable_name(name) { Ok(item(&url, name)) } else { Err(Error::Address("the name cannot be used")) }
    }
}

/// A large file on its way out.
pub(crate) struct Large<'a> {
    pub file: &'a File,
    pub size: u64,
    pub modified: Option<SystemTime>,
    /// The name of the folder for its pieces: another one for any other
    /// contents or place.
    pub session: &'a str,
    /// Whether the file is still as it was. It is asked before the pieces
    /// are put together, so that no mixture of two versions arrives.
    pub same: &'a dyn Fn() -> bool,
}

/// A new version's tag, if the server gives one, and the SHA-256 of what was
/// sent.
pub(crate) type Sent = (Option<String>, [u8; 32]);

/// Where Nextcloud takes pieces: from …/dav/files/ID/… to …/dav/uploads/ID/.
fn uploads(file: &Url) -> Option<Url> {
    let (before, after) = file.path().split_once("/dav/files/")?;
    let id = after.split('/').next().filter(|id| !id.is_empty())?;
    let mut url = file.clone();
    url.set_path(&format!("{before}/dav/uploads/{id}/"));
    Some(url)
}

/// Reads a piece that need not be sent, for the sum of the whole.
fn add_up(piece: Piece<'_>, cancel: &Cancel) -> Result<()> {
    let mut file = piece.file;
    file.seek(SeekFrom::Start(piece.from))?;
    let (mut left, mut bytes) = (piece.size, vec![0; 256 << 10]);
    while left > 0 {
        cancel.check()?;
        let most = bytes.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        match file.read(&mut bytes[..most]) {
            Ok(0) => return Err(Error::Disk(ErrorKind::UnexpectedEof)),
            Ok(n) => {
                piece.sha.borrow_mut().update(&bytes[..n]);
                left -= n as u64;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// 409 is how WebDAV says that the folder around it is missing.
fn no_folder(status: u16) -> Result<()> {
    if status == 409 { Err(Error::NotFound) } else { check(status) }
}

/// `Tue, 14 Nov 2023 22:13:20 GMT`, the only way servers write dates today.
fn read_date(text: &str) -> Option<SystemTime> {
    let words: Vec<&str> = text.split([' ', ':']).collect();
    let [_, day, month, year, hour, minute, second, "GMT"] = words[..] else { return None };
    let number = |t: &str, most: u64| t.parse::<u64>().ok().filter(|n| *n <= most);
    let month = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"].iter().position(|m| *m == month)? as u64;
    let (day, year) = (number(day, 31)?.checked_sub(1)?, number(year, 9999)?);
    // Years that begin in March end with the day that is not always there.
    let (year, month) = if month < 2 { (year.checked_sub(1)?, month + 10) } else { (year, month - 2) };
    let days = (365 * year + year / 4 - year / 100 + year / 400 + (153 * month + 2) / 5 + day).checked_sub(719_468)?;
    UNIX_EPOCH.checked_add(Duration::from_secs(days * 86_400 + number(hour, 23)? * 3600 + number(minute, 59)? * 60 + number(second, 60)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        let seconds = |t: &str| read_date(t).map(|d| d.duration_since(UNIX_EPOCH).unwrap().as_secs());
        assert_eq!(seconds("Tue, 14 Nov 2023 22:13:20 GMT"), Some(1_700_000_000));
        assert_eq!(seconds("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(seconds("Thu, 29 Feb 2024 12:00:00 GMT"), Some(1_709_208_000));
        assert_eq!(seconds("Fri, 01 Mar 2024 00:00:00 GMT"), Some(1_709_251_200));
        for bad in ["", "yesterday", "Tue, 00 Nov 2023 22:13:20 GMT", "Tue, 14 Nov 1950 22:13:20 GMT", "Tue, 14 Nov 2023 99:13:20 GMT", "Tue, 14 Nov 99999999999 22:13:20 GMT"] {
            assert_eq!(seconds(bad), None, "{bad}");
        }
    }
}
