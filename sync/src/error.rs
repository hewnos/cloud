// SPDX-License-Identifier: GPL-3.0-or-later
//! What can go wrong, in types a program can act on. No error holds a
//! password, a token or a full address: at most a host name.

use std::fmt;
use std::time::Duration;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The typed address cannot be used; the text says why.
    Address(&'static str),
    /// The address, or a place the server pointed to, is not encrypted.
    NotEncrypted { host: String },
    /// The server points to another host. Nothing was sent there. Ask the
    /// person, then add `offered` to [`Options::also_allowed`](crate::Options)
    /// and try again.
    OtherHost { asked: String, offered: String },
    /// The server's certificate is not trusted. Ask the person, then add its
    /// host and fingerprint to [`Options::trusted_certificates`](crate::Options).
    Certificate(Box<CertificateProblem>),
    /// The server did not accept the name and password.
    SignInRefused,
    /// The server wants a way of signing in this library does not have.
    SignInMethod,
    /// Signed in, but not allowed to do this.
    Forbidden,
    NotFound,
    /// The item changed on the server since it was last read (or, for a new
    /// item, one with its name is already there). Nothing was written.
    ChangedOnServer,
    /// The server answers, but offers neither calendars nor contacts here.
    NothingToSync,
    /// The server asks to come back later.
    Busy { retry_after: Option<Duration> },
    /// No room left on the server.
    ServerFull,
    Unreachable { host: String },
    TimedOut { host: String },
    Cancelled,
    /// An answer or an item went over the limits in `Options`.
    TooLarge,
    /// The server's answer makes no sense; the text says where.
    BadAnswer(&'static str),
    /// Any other HTTP status.
    Status(u16),
    /// A sync would remove an unusual share of the items on one side or, in a
    /// folder of files, replace nearly all with other contents from the
    /// server. Nothing was done. Ask the person, then run again allowing it.
    ManyRemovals { side: Side, removed: usize, total: usize },
    /// The folder is not the one that was synced before: it is missing, its
    /// drive is not connected, or it was put back from a backup. Nothing was
    /// done. Try again when the right one is there, or answer with
    /// [`Answer::UseThisFolder`](crate::Answer::UseThisFolder).
    OtherFolder,
    /// The folder is synced with another calendar or address book.
    FolderTaken,
    /// Another sync of the same folder is running.
    AlreadyRunning,
    /// Reading or writing on this computer failed.
    Disk(std::io::ErrorKind),
    /// The state file cannot be read or belongs to another collection.
    State(&'static str),
    /// The program's log is set to take every byte that is sent (level
    /// trace for `ureq_proto`), the password too. Nothing was sent.
    PasswordInLog,
}

/// Where items would be removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    ThisComputer,
    Server,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CertificateProblem {
    pub host: String,
    /// SHA-256 of the certificate.
    pub fingerprint: Fingerprint,
    /// The names the certificate is made out to, as the server claims them.
    pub names: Vec<String>,
    pub reason: CertificateReason,
}

/// A certificate the person agreed to, for the host they were asked about
/// and no other. It stays good when it expires: what counts is that it is
/// this very certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedCertificate {
    /// [`CertificateProblem::host`]
    pub host: String,
    pub fingerprint: Fingerprint,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CertificateReason {
    /// Signed by nobody this computer trusts; usual for a home server.
    UnknownIssuer,
    /// Made out to another name.
    WrongName,
    Expired,
    NotYetValid,
    Revoked,
    Other,
}

/// SHA-256 of a certificate, shown as `AB:CD:…`.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint(pub [u8; 32]);

impl Fingerprint {
    /// Reads 64 hexadecimal digits, with or without colons.
    pub fn parse(text: &str) -> Option<Self> {
        let digits: Vec<u8> = text
            .chars()
            .filter(|c| *c != ':')
            .map(|c| c.to_digit(16).map(|d| d as u8))
            .collect::<Option<_>>()?;
        let bytes: Vec<u8> = digits.as_chunks().0.iter().map(|[a, b]| a << 4 | b).collect();
        (digits.len() == 64).then(|| Self(bytes.try_into().expect("64 digits are 32 bytes")))
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, byte) in self.0.iter().enumerate() {
            write!(f, "{}{byte:02X}", if i == 0 { "" } else { ":" })?;
        }
        Ok(())
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl fmt::Display for Error {
    /// Plain English for logs. Programs show their own, translated words.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Address(why) => write!(f, "the address cannot be used: {why}"),
            Self::NotEncrypted { host } => write!(f, "the connection to {host} would not be encrypted"),
            Self::OtherHost { asked, offered } => write!(f, "{asked} points to another server, {offered}"),
            Self::Certificate(p) => write!(f, "the certificate of {} is not trusted ({:?})", p.host, p.reason),
            Self::SignInRefused => f.write_str("the server did not accept the name and password"),
            Self::SignInMethod => f.write_str("the server wants an unsupported way of signing in"),
            Self::Forbidden => f.write_str("the server does not allow this"),
            Self::NotFound => f.write_str("not found on the server"),
            Self::ChangedOnServer => f.write_str("changed on the server in the meantime"),
            Self::NothingToSync => f.write_str("no calendars or contacts found at this address"),
            Self::Busy { .. } => f.write_str("the server is busy"),
            Self::ServerFull => f.write_str("the server has no room left"),
            Self::Unreachable { host } => write!(f, "{host} cannot be reached"),
            Self::TimedOut { host } => write!(f, "{host} took too long"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::TooLarge => f.write_str("larger than allowed"),
            Self::BadAnswer(what) => write!(f, "the server's answer makes no sense: {what}"),
            Self::Status(code) => write!(f, "the server answered with status {code}"),
            Self::ManyRemovals { side, removed, total } => {
                let side = if *side == Side::Server { "on the server" } else { "on this computer" };
                write!(f, "{removed} of {total} items would be removed {side}")
            }
            Self::OtherFolder => f.write_str("this is not the folder that was synced before"),
            Self::FolderTaken => f.write_str("the folder is synced with something else"),
            Self::AlreadyRunning => f.write_str("a sync of this folder is already running"),
            Self::Disk(kind) => write!(f, "reading or writing on this computer failed: {kind}"),
            Self::PasswordInLog => f.write_str("the program's log would hold the password: switch off level trace for ureq_proto"),
            Self::State(why) => write!(f, "the sync state cannot be used: {why}"),
        }
    }
}

impl Error {
    /// A short word for each error that stays the same between versions, to
    /// store and to pick translated words by.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Address(_) => "address",
            Self::NotEncrypted { .. } => "not-encrypted",
            Self::OtherHost { .. } => "other-host",
            Self::Certificate(_) => "certificate",
            Self::SignInRefused => "sign-in-refused",
            Self::SignInMethod => "sign-in-method",
            Self::Forbidden => "forbidden",
            Self::NotFound => "not-found",
            Self::ChangedOnServer => "changed-on-server",
            Self::NothingToSync => "nothing-to-sync",
            Self::Busy { .. } => "busy",
            Self::ServerFull => "server-full",
            Self::Unreachable { .. } => "unreachable",
            Self::TimedOut { .. } => "timed-out",
            Self::Cancelled => "cancelled",
            Self::TooLarge => "too-large",
            Self::BadAnswer(_) => "bad-answer",
            Self::Status(_) => "status",
            Self::ManyRemovals { .. } => "many-removals",
            Self::OtherFolder => "other-folder",
            Self::FolderTaken => "folder-taken",
            Self::AlreadyRunning => "already-running",
            Self::Disk(_) => "disk",
            Self::PasswordInLog => "password-in-log",
            Self::State(_) => "state",
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::Disk(e.kind())
    }
}
