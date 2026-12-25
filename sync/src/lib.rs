// SPDX-License-Identifier: GPL-3.0-or-later
//! Keeps calendars, contacts and folders of files in step with a server
//! people already have, such as Nextcloud, through CalDAV, CardDAV and
//! WebDAV. Start with [`Client`], [`sync_folder`] and `sync_files`.
//!
//! The library has no user interface, writes no log and stores no password.
//! It starts no threads of its own; ureq uses one for each name lookup. Calls block, within the time limits in [`Options`].

// They change how names and disks are seen, for tests only.
#[cfg(all(any(feature = "pretend-fat", feature = "pretend-new-numbers"), not(debug_assertions)))]
compile_error!("the features `pretend-...` are for tests, not for a program");

mod address;
mod dav;
mod error;
#[cfg_attr(not(feature = "files"), allow(dead_code))]
mod files;
#[cfg(feature = "files")]
mod filesync;
mod folder;
#[cfg_attr(not(feature = "files"), allow(dead_code))]
mod http;
mod login;
#[cfg(feature = "files")]
mod moves;
#[cfg(feature = "files")]
mod names;
#[cfg(feature = "files")]
mod plan;
#[cfg(feature = "files")]
mod room;
mod shape;
#[cfg(feature = "files")]
mod storage;
mod tls;
#[cfg(feature = "files")]
mod tree;
mod xml;

pub use dav::{Changes, Client, Collection, CollectionType, Item, Listed};
pub use error::{CertificateProblem, CertificateReason, Error, Fingerprint, Result, Side, TrustedCertificate};
#[cfg(feature = "files")]
pub use filesync::sync_files;
pub use folder::{Answer, Conflict, LastError, Problem, ProblemReason, Question, RemovedFile, Report, Settle, Status, StoredProblem, conflicts, delete_copies, put_back, removed_files, replaced_files, settle, status, stop_syncing, sync_folder};
pub use http::{Cancel, Options, Secret};
#[cfg(feature = "files")]
pub use storage::{Entry, EntryType, FolderList, Only};
pub use login::{BrowserSignIn, SignedIn};
