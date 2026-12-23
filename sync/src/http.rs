// SPDX-License-Identifier: GPL-3.0-or-later
//! One place for every request: who may be asked, how long it may take and
//! how much may come back.

use std::cell::RefCell;
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ureq::{AsSendBody, SendBody};
use ureq::http::{Request, Response, header};
use sha2::{Digest, Sha256};
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{Connector, TcpConnector};
use url::Url;

use crate::address::{encrypted, host, keep_encrypted};
use crate::error::{Error, Result, TrustedCertificate};
use crate::tls;

/// A password or token. It is not shown in debug output and is overwritten
/// before its memory is given back.
#[derive(Clone)]
pub struct Secret(Vec<u8>);

impl Secret {
    pub fn new(text: impl Into<String>) -> Self {
        Self(text.into().into_bytes())
    }

    /// The secret itself, to put it into a keyring.
    pub fn reveal(&self) -> &str {
        std::str::from_utf8(&self.0).unwrap_or_default()
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.fill(0);
        // Keeps the compiler from leaving the overwriting out.
        std::hint::black_box(&self.0);
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret")
    }
}

/// Stops the requests of every client made with a clone of it. A request
/// under way ends at its next piece of data, at the latest when its time is
/// up.
#[derive(Debug, Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub(crate) fn check(&self) -> Result<()> {
        if self.0.load(Ordering::Relaxed) { Err(Error::Cancelled) } else { Ok(()) }
    }
}

#[derive(Debug, Clone)]
pub struct Options {
    /// Sent as the program's name. Nextcloud shows it in its list of
    /// signed-in devices.
    pub program: String,
    /// Other hosts (`host` or `host:port`) the person agreed to, after
    /// [`Error::OtherHost`]. They get the password too.
    pub also_allowed: Vec<String>,
    /// Single certificates the person agreed to, after
    /// [`Error::Certificate`].
    pub trusted_certificates: Vec<TrustedCertificate>,
    /// For tests: plain http to this computer itself (127.0.0.1, ::1,
    /// localhost), never to another.
    pub allow_plain_http_to_this_computer: bool,
    /// For a connection to be made.
    pub connect_timeout: Duration,
    /// For one whole request with its answer. For sending or getting a file:
    /// how long it may stand still.
    pub request_timeout: Duration,
    /// Largest answer, in bytes.
    pub max_answer: usize,
    /// Largest single calendar entry or contact, in bytes.
    pub max_item: usize,
    /// Most items in one collection.
    pub max_items: usize,
    /// Files larger than this are sent in pieces of this size, where the
    /// server can (Nextcloud), and go on where they stopped. Nextcloud wants
    /// at least five megabytes and at most a hundred.
    pub piece: u64,
    /// Most bytes one sync of calendars or contacts may get, so that a server
    /// cannot fill the disk. For files the limit is the room on the disk, less
    /// a reserve.
    pub max_sync: u64,
    pub cancel: Cancel,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            program: "Hewn OS".into(),
            also_allowed: Vec::new(),
            trusted_certificates: Vec::new(),
            allow_plain_http_to_this_computer: false,
            connect_timeout: Duration::from_secs(15),
            request_timeout: Duration::from_secs(120),
            max_answer: 64 << 20,
            max_item: 8 << 20,
            max_items: 100_000,
            piece: 10 << 20,
            max_sync: 4 << 30,
            cancel: Cancel::default(),
        }
    }
}

/// From this size on the server is asked first whether it takes a file.
const WAIT_FROM: u64 = 1 << 20;

/// A week: a server may not ask for more, nor for numbers that break a
/// caller's clock.
const MAX_WAIT: u64 = 7 * 24 * 60 * 60;

#[derive(Default)]
pub(crate) struct Call<'a> {
    pub method: &'a str,
    pub headers: Vec<(&'a str, String)>,
    pub body: Vec<u8>,
}

pub(crate) struct Answer {
    pub status: u16,
    pub etag: Option<String>,
    pub body: Vec<u8>,
    /// Where the answer came from, after redirects.
    pub url: Url,
}

/// What goes out with a request.
#[derive(Clone, Copy)]
enum Out<'a> {
    Bytes(&'a [u8]),
    File(Piece<'a>),
    /// Nothing, but the answer may be long, or take as long as after so many
    /// bytes were sent.
    NothingLong(u64),
}

/// Part of a file, and where to add it up.
#[derive(Clone, Copy)]
pub(crate) struct Piece<'a> {
    pub file: &'a File,
    pub from: u64,
    pub size: u64,
    pub sha: &'a RefCell<Sha256>,
}

pub(crate) struct Http {
    agent: ureq::Agent,
    home: Url,
    sign_in: Option<Secret>,
    pub options: Options,
}

impl Http {
    /// `home` is the address the person typed; only its host, and those in
    /// `also_allowed`, are ever contacted.
    pub fn new(home: Url, sign_in: Option<(&str, &Secret)>, options: Options) -> Self {
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .allow_non_standard_methods(true)
            // Redirects are followed in `send`, where their host is checked.
            .max_redirects(0)
            .max_redirects_will_error(false)
            .proxy(None)
            .user_agent(options.program.as_str())
            .timeout_connect(Some(options.connect_timeout))
            .timeout_global(Some(options.request_timeout))
            .build();
        let connector = ().chain(TcpConnector::default()).chain(tls::TlsConnector(tls::config(&options.trusted_certificates)));
        let agent = ureq::Agent::with_parts(config, connector, DefaultResolver::default());
        let sign_in = sign_in.map(|(user, password)| Secret::new(format!("Basic {}", base64(format!("{user}:{}", password.reveal()).as_bytes()))));
        Self { agent, home, sign_in, options }
    }

    pub fn home(&self) -> &Url {
        &self.home
    }

    /// Refuses any address that is not on an allowed host, encrypted.
    pub fn allowed(&self, url: &Url) -> Result<()> {
        encrypted(url, self.options.allow_plain_http_to_this_computer)?;
        let (asked, offered) = (host(&self.home), host(url));
        if asked == offered && self.home.scheme() == url.scheme() || url.scheme() == "https" && self.options.also_allowed.contains(&offered) {
            Ok(())
        } else {
            Err(Error::OtherHost { asked, offered })
        }
    }

    /// An address the server answered with, made complete and checked.
    pub fn resolve(&self, base: &Url, href: &str) -> Result<Url> {
        let mut url = base.join(href.trim()).map_err(|_| Error::BadAnswer("an address that cannot be read"))?;
        keep_encrypted(base, &mut url);
        self.allowed(&url)?;
        Ok(url)
    }

    /// Sends a request and follows redirects within the allowed hosts.
    /// Every status is returned; see [`check`].
    pub fn send(&self, url: &Url, call: &Call<'_>) -> Result<Answer> {
        let (response, url) = self.open(url, call, Out::Bytes(&call.body))?;
        self.answer(response, url)
    }

    /// The same with a file as the body, which is read as it is sent. A
    /// transfer may take as long as it needs, but not stand still for longer
    /// than `request_timeout`.
    ///
    /// What was sent is added up in `piece.sha`: the file may have changed
    /// since it was looked at.
    pub fn send_file(&self, url: &Url, call: &Call<'_>, piece: Piece<'_>) -> Result<Answer> {
        let (response, url) = self.open(url, call, Out::File(piece))?;
        self.answer(response, url)
    }

    /// For a request without contents that takes the server as long as if so
    /// many bytes were sent.
    pub fn send_and_wait(&self, url: &Url, call: &Call<'_>, sent: u64) -> Result<Answer> {
        let (response, url) = self.open(url, call, Out::NothingLong(sent))?;
        self.answer(response, url)
    }

    /// Asks for a file, or the rest of it, and writes it to `to` as it
    /// arrives: up to `size` bytes if that is known, and never more. Another
    /// version than `known` is not read at all. The time limit is as in
    /// `send_file`.
    pub fn get_file(&self, url: &Url, call: &Call<'_>, from: u64, size: Option<u64>, known: Option<&str>, to: &mut dyn Write) -> Result<Answer> {
        let (mut response, url) = self.open(url, call, Out::NothingLong(0))?;
        let status = response.status().as_u16();
        // A server that does not know about parts sends all of it.
        let starts = |range: &str| range.strip_prefix("bytes ").and_then(|r| r.split_once('-')).is_some_and(|(at, _)| at.parse() == Ok(from));
        let is_it = if from == 0 { status == 200 } else { status == 206 && response.headers().get(header::CONTENT_RANGE).and_then(|r| r.to_str().ok()).is_some_and(starts) };
        if !is_it {
            return if matches!(status, 200 | 206) { Err(Error::BadAnswer(if from == 0 { "not the whole file" } else { "not the rest of the file" })) } else { self.answer(response, url) };
        }
        let mut left = size.map_or(u64::MAX, |size| size.saturating_sub(from));
        let etag = etag(&response);
        if let (Some(known), Some(got)) = (known, &etag)
            && known != got
        {
            return Err(Error::ChangedOnServer);
        }
        let mut reader = response.body_mut().with_config().limit(u64::MAX).reader();
        let mut piece = vec![0; 64 << 10];
        loop {
            self.options.cancel.check()?;
            match reader.read(&mut piece) {
                Ok(0) if left > 0 && size.is_some() => return Err(Error::BadAnswer("a file cut short")),
                Ok(0) => return Ok(Answer { status, etag, body: Vec::new(), url }),
                Ok(n) => {
                    left = left.checked_sub(n as u64).ok_or(Error::BadAnswer("a file longer than it said"))?;
                    to.write_all(&piece[..n])?;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(failed(ureq::Error::from(e), &url)),
            }
        }
    }

    fn answer(&self, mut response: Response<ureq::Body>, url: Url) -> Result<Answer> {
        let body = self.read(response.body_mut(), &url)?;
        Ok(Answer { status: response.status().as_u16(), etag: etag(&response), body, url })
    }

    /// Up to the point where the answer's body begins.
    fn open(&self, url: &Url, call: &Call<'_>, out: Out<'_>) -> Result<(Response<ureq::Body>, Url)> {
        // ureq hides the password in its own lines, but not in this one.
        if ["ureq_proto", "ureq_proto::util"].iter().any(|target| log::log_enabled!(target: *target, log::Level::Trace)) {
            return Err(Error::PasswordInLog);
        }
        let mut url = url.clone();
        let mut started: Option<Sha256> = None;
        for _ in 0..6 {
            self.options.cancel.check()?;
            self.allowed(&url)?;
            let mut request = Request::builder().method(call.method).uri(url.as_str());
            for (name, value) in &call.headers {
                request = request.header(*name, value);
            }
            if let Some(sign_in) = &self.sign_in {
                let mut value = header::HeaderValue::from_str(sign_in.reveal()).map_err(|_| Error::SignInRefused)?;
                value.set_sensitive(true);
                request = request.header(header::AUTHORIZATION, value);
            }
            const UNSENDABLE: Error = Error::Address("it cannot be sent");
            let response = match out {
                Out::Bytes(bytes) => self.agent.run(request.body(bytes).map_err(|_| UNSENDABLE)?).map_err(|e| failed(e, &url))?,
                Out::File(Piece { file, from, size, sha }) => {
                    // After a redirect it is sent once more from its start.
                    let before = started.get_or_insert_with(|| sha.borrow().clone());
                    sha.replace(before.clone());
                    let mut body = Outgoing { file, sha, left: size, cancel: &self.options.cancel, trouble: None };
                    body.file.seek(SeekFrom::Start(from))?;
                    request = request.header(header::CONTENT_LENGTH, size);
                    if size > WAIT_FROM {
                        // So a refusal comes before the contents are sent.
                        request = request.header(header::EXPECT, "100-continue");
                    }
                    let result = self.agent.run(self.long(request.body(SendBody::from_reader(&mut body)).map_err(|_| UNSENDABLE)?, size));
                    match (result, body.trouble) {
                        (_, Some(trouble)) => return Err(trouble),
                        (result, None) => result.map_err(|e| failed(e, &url))?,
                    }
                }
                Out::NothingLong(sent) => self.agent.run(self.long(request.body(()).map_err(|_| UNSENDABLE)?, sent)).map_err(|e| failed(e, &url))?,
            };
            let status = response.status().as_u16();
            let text = |name: header::HeaderName| response.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_owned);
            if matches!(status, 301 | 302 | 307 | 308) {
                let to = text(header::LOCATION).ok_or(Error::BadAnswer("a redirect to nowhere"))?;
                url = self.resolve(&url, &to)?;
                continue;
            }
            match status {
                401 => {
                    // Without Basic among the offers, no password would do.
                    let offers: Vec<_> = response.headers().get_all(header::WWW_AUTHENTICATE).iter().filter_map(|v| v.to_str().ok()).map(str::to_ascii_lowercase).collect();
                    let basic = offers.is_empty() || offers.iter().any(|o| o.contains("basic"));
                    return Err(if basic { Error::SignInRefused } else { Error::SignInMethod });
                }
                429 | 503 => {
                    let retry_after = text(header::RETRY_AFTER).and_then(|t| t.trim().parse::<u64>().ok()).map(|s| Duration::from_secs(s.min(MAX_WAIT)));
                    return Err(Error::Busy { retry_after });
                }
                _ => {}
            }
            return Ok((response, url));
        }
        Err(Error::BadAnswer("too many redirects"))
    }

    /// May take any time in total, but not stand still. After `sent` bytes
    /// the answer may take longer: some megabytes can still be on their way
    /// when the last one was handed over, and the server has to store them.
    fn long<T: AsSendBody>(&self, request: Request<T>, sent: u64) -> Request<T> {
        let still = self.options.request_timeout;
        let answer = if sent > 0 { still.saturating_mul(4).saturating_add(Duration::from_secs(sent >> 20)) } else { still };
        self.agent.configure_request(request).timeout_global(None).timeout_per_read(Some(answer)).timeout_per_write(Some(still)).build()
    }

    fn read(&self, body: &mut ureq::Body, url: &Url) -> Result<Vec<u8>> {
        let max = self.options.max_answer;
        let mut reader = body.with_config().limit(max as u64 + 1).reader();
        let mut bytes = Vec::new();
        let mut piece = vec![0; 32 << 10];
        loop {
            self.options.cancel.check()?;
            match reader.read(&mut piece) {
                Ok(0) => return Ok(bytes),
                Ok(n) if bytes.len() + n > max => return Err(Error::TooLarge),
                Ok(n) => bytes.extend_from_slice(&piece[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(failed(ureq::Error::from(e), url)),
            }
        }
    }
}

/// A file on its way out. What goes wrong with it is told apart from what
/// goes wrong with the connection.
struct Outgoing<'a> {
    file: &'a File,
    sha: &'a RefCell<Sha256>,
    left: u64,
    cancel: &'a Cancel,
    trouble: Option<Error>,
}

impl Read for Outgoing<'_> {
    fn read(&mut self, piece: &mut [u8]) -> std::io::Result<usize> {
        let most = piece.len().min(usize::try_from(self.left).unwrap_or(usize::MAX));
        let result: Result<usize> = match self.cancel.check() {
            Err(e) => Err(e),
            Ok(()) if most == 0 => return Ok(0),
            Ok(()) => match self.file.read(&mut piece[..most]) {
                // Somebody made it shorter meanwhile.
                Ok(0) => Err(Error::Disk(ErrorKind::UnexpectedEof)),
                Ok(n) => {
                    self.sha.borrow_mut().update(&piece[..n]);
                    self.left -= n as u64;
                    return Ok(n);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => return Err(e),
                Err(e) => Err(e.into()),
            },
        };
        self.trouble = result.err();
        Err(ErrorKind::Other.into())
    }
}

fn etag(response: &Response<ureq::Body>) -> Option<String> {
    strong(response.headers().get(header::ETAG)?.to_str().ok()?)
}

/// What a status means where nothing more special applies.
pub(crate) fn check(status: u16) -> Result<()> {
    match status {
        200..=299 => Ok(()),
        403 => Err(Error::Forbidden),
        404 | 410 => Err(Error::NotFound),
        412 => Err(Error::ChangedOnServer),
        413 => Err(Error::TooLarge),
        507 => Err(Error::ServerFull),
        other => Err(Error::Status(other)),
    }
}

/// A proxy that compresses marks tags as weak (`W/"…"`), which a server
/// never accepts in `If-Match`. The tag inside is the server's own.
pub(crate) fn strong(etag: &str) -> Option<String> {
    let etag = etag.trim();
    let etag = etag.strip_prefix("W/").unwrap_or(etag);
    let fine = !etag.is_empty() && etag.len() <= 1024 && etag.bytes().all(|b| (0x20..0x7f).contains(&b));
    fine.then(|| etag.to_owned())
}

fn failed(e: ureq::Error, url: &Url) -> Error {
    let host = host(url);
    match e {
        ureq::Error::Timeout(_) => Error::TimedOut { host },
        ureq::Error::BodyExceedsLimit(_) | ureq::Error::LargeResponseHeader(..) => Error::TooLarge,
        ureq::Error::Protocol(_) | ureq::Error::Http(_) => Error::BadAnswer("not HTTP"),
        ureq::Error::Io(e) => tls::certificate_problem(&e).unwrap_or(match e.kind() {
            std::io::ErrorKind::TimedOut => Error::TimedOut { host },
            _ => Error::Unreachable { host },
        }),
        _ => Error::Unreachable { host },
    }
}

fn base64(bytes: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for part in bytes.chunks(3) {
        let n = part.iter().fold(0u32, |n, b| n << 8 | u32::from(*b)) << (8 * (3 - part.len()));
        for i in 0..4 {
            out.push(if i <= part.len() { LETTERS[(n >> (18 - 6 * i)) as usize & 63] as char } else { '=' });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_of_every_length() {
        for (plain, coded) in [("", ""), ("a", "YQ=="), ("ab", "YWI="), ("abc", "YWJj"), ("anna:pässword", "YW5uYTpww6Rzc3dvcmQ=")] {
            assert_eq!(base64(plain.as_bytes()), coded);
        }
    }

    #[test]
    fn etags() {
        assert_eq!(strong("W/\"a\"").as_deref(), Some("\"a\""));
        assert_eq!(strong("\"a\"").as_deref(), Some("\"a\""));
        assert_eq!(strong("\"a\r\nX: y\""), None);
    }

    #[test]
    fn secrets_are_not_shown() {
        assert_eq!(format!("{:?}", Secret::new("hunter2")), "Secret");
    }
}
