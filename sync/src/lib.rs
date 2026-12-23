// SPDX-License-Identifier: GPL-3.0-or-later
//! Keeps calendars and contacts in step with a server people already have,
//! such as Nextcloud, through CalDAV and CardDAV. Files, through WebDAV, are
//! being built: see `docs/file-sync.md`.
//!
//! The library has no user interface, writes no log and stores no password.
//! It starts no threads of its own; ureq uses one for each name lookup. Calls block, within the time limits in [`Options`].

mod address;
mod dav;
mod error;
mod files;
mod folder;
mod http;
mod login;
#[allow(dead_code)] // Used from the next step of file sync on.
mod plan;
mod shape;
mod storage;
mod tls;
#[allow(dead_code)] // Used from the next step of file sync on.
mod tree;
mod xml;

pub use dav::{Changes, Client, Collection, CollectionType, Item, Listed};
pub use error::{CertificateProblem, CertificateReason, Error, Fingerprint, Result, Side, TrustedCertificate};
pub use folder::{Answer, Conflict, LastError, Problem, ProblemReason, Question, RemovedFile, Report, Settle, Status, StoredProblem, conflicts, delete_copies, put_back, removed_files, replaced_files, settle, status, stop_syncing, sync_folder};
pub use http::{Cancel, Options, Secret};
pub use storage::{Entry, EntryType, FolderList, Only};
pub use login::{BrowserSignIn, SignedIn};
