// SPDX-License-Identifier: GPL-3.0-or-later
//! One place for every request: who may be asked, how long it may take and
//! how much may come back.

use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ureq::http::{Request, header};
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
    /// For one whole request with its answer.
    pub request_timeout: Duration,
    /// Largest answer, in bytes.
    pub max_answer: usize,
    /// Largest single calendar entry or contact, in bytes.
    pub max_item: usize,
    /// Most items in one collection.
    pub max_items: usize,
    /// Most bytes one sync may get, so that a server cannot fill the disk.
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
            max_sync: 4 << 30,
            cancel: Cancel::default(),
        }
    }
}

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
        // ureq hides the password in its own lines, but not in this one.
        if ["ureq_proto", "ureq_proto::util"].iter().any(|target| log::log_enabled!(target: *target, log::Level::Trace)) {
            return Err(Error::PasswordInLog);
        }
        let mut url = url.clone();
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
            let request = request.body(call.body.as_slice()).map_err(|_| Error::Address("it cannot be sent"))?;
            let mut response = self.agent.run(request).map_err(|e| failed(e, &url))?;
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
            let etag = text(header::ETAG).and_then(|t| strong(&t));
            let body = self.read(response.body_mut(), &url)?;
            return Ok(Answer { status, etag, body, url });
        }
        Err(Error::BadAnswer("too many redirects"))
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
