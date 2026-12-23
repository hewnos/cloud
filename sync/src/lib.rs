// SPDX-License-Identifier: GPL-3.0-or-later
//! Keeps calendars and contacts in step with a server people already have,
//! such as Nextcloud, through CalDAV and CardDAV.
//!
//! The library has no user interface, starts no threads, writes no log and
//! stores no password. Calls block, within the time limits in [`Options`].

mod address;
mod dav;
mod error;
mod folder;
mod http;
mod login;
mod tls;
mod xml;

pub use dav::{Changes, Client, Collection, CollectionType, Item, Listed};
pub use error::{CertificateProblem, CertificateReason, Error, Fingerprint, Result, Side};
pub use folder::{Conflict, LastError, Problem, ProblemReason, Question, Removals, Report, Settle, Status, conflicts, settle, status, stop_syncing, sync_folder};
pub use http::{Cancel, Options, Secret};
pub use login::{BrowserSignIn, SignedIn};
