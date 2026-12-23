// SPDX-License-Identifier: GPL-3.0-or-later
//! Keeps calendars, contacts and folders of files in step with a server
//! people already have, such as Nextcloud, through CalDAV, CardDAV and
//! WebDAV. Start with [`Client`], [`sync_folder`] and [`sync_files`].
//!
//! The library has no user interface, writes no log and stores no password.
//! It starts no threads of its own; ureq uses one for each name lookup. Calls block, within the time limits in [`Options`].

mod address;
mod dav;
mod error;
mod files;
mod filesync;
mod folder;
mod http;
mod login;
mod moves;
mod names;
mod plan;
mod room;
mod shape;
mod storage;
mod tls;
mod tree;
mod xml;

pub use dav::{Changes, Client, Collection, CollectionType, Item, Listed};
pub use error::{CertificateProblem, CertificateReason, Error, Fingerprint, Result, Side, TrustedCertificate};
pub use filesync::sync_files;
pub use folder::{Answer, Conflict, LastError, Problem, ProblemReason, Question, RemovedFile, Report, Settle, Status, StoredProblem, conflicts, delete_copies, put_back, removed_files, replaced_files, settle, status, stop_syncing, sync_folder};
pub use http::{Cancel, Options, Secret};
pub use storage::{Entry, EntryType, FolderList, Only};
pub use login::{BrowserSignIn, SignedIn};
