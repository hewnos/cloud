// SPDX-License-Identifier: GPL-3.0-or-later
//! Addresses: what a person types, and what a server answers with.

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use url::{Host, Url};

use crate::error::{Error, Result};

const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');

/// Reads what a person typed: `cloud.example.com`, with or without
/// `https://` and a folder. An address copied from Nextcloud's web page
/// works too.
pub(crate) fn typed(text: &str, plain_http_here: bool) -> Result<Url> {
    let text = text.trim();
    if text.is_empty() {
        return Err(Error::Address("it is empty"));
    }
    let full = if text.contains("://") { text.to_owned() } else { format!("https://{text}") };
    let mut url = Url::parse(&full).map_err(|_| Error::Address("it is not a web address"))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Error::Address("it holds a user name or password"));
    }
    if url.host().is_none() || !matches!(url.scheme(), "https" | "http") {
        return Err(Error::Address("it is not a web address"));
    }
    encrypted(&url, plain_http_here)?;
    url.set_query(None);
    url.set_fragment(None);
    // The address bar of Nextcloud's calendar: /index.php/apps/calendar/…,
    // or without index.php. Other folders may be called "apps" as well.
    let mut path = url.path().to_owned();
    let pages = ["calendar", "contacts", "dashboard", "files", "mail", "notes", "photos", "tasks"].map(|app| format!("/apps/{app}"));
    for page in std::iter::once("/index.php").chain(pages.iter().map(String::as_str)) {
        if let Some(at) = path.find(page) {
            path.truncate(at);
        }
    }
    if !path.ends_with('/') {
        path.push('/');
    }
    url.set_path(&path);
    Ok(url)
}

/// Plain http passes only where the caller allowed it, and only to this
/// computer itself.
pub(crate) fn encrypted(url: &Url, plain_http_here: bool) -> Result<()> {
    let here = match url.host() {
        Some(Host::Domain(name)) => name == "localhost",
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    if url.scheme() == "https" || (url.scheme() == "http" && plain_http_here && here) {
        Ok(())
    } else {
        Err(Error::NotEncrypted { host: host(url) })
    }
}

/// Host, with the port when it is not the usual one.
pub(crate) fn host(url: &Url) -> String {
    match (url.host_str(), url.port()) {
        (Some(h), Some(p)) => format!("{h}:{p}"),
        (h, _) => h.unwrap_or_default().to_owned(),
    }
}

/// Servers behind a proxy often do not know that they are reached over
/// https and answer with http addresses of themselves. Such an address is
/// used with https; it is never followed as it stands.
pub(crate) fn keep_encrypted(from: &Url, to: &mut Url) {
    if from.scheme() == "https" && to.scheme() == "http" && from.host() == to.host() && (to.port().is_none() || to.port() == from.port()) {
        let _ = to.set_scheme("https");
        let _ = to.set_port(from.port());
    }
}

/// The folder's address with a slash at its end.
pub(crate) fn folder(mut url: Url) -> Url {
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }
    url
}

fn segments(url: &Url) -> Option<Vec<String>> {
    url.path_segments()?
        .filter(|s| !s.is_empty())
        .map(|s| percent_decode_str(s).decode_utf8().ok().map(|s| s.into_owned()))
        .collect()
}

/// Whether both name the same place, however they are written: servers
/// differ in what they write as `%40`.
pub(crate) fn same_place(a: &Url, b: &Url) -> bool {
    a.origin() == b.origin() && segments(a).is_some() && segments(a) == segments(b)
}

/// The name of an item directly inside a collection, decoded. `None`: it is
/// there, but its name cannot be used. An address anywhere else is an error.
pub(crate) fn name_in(collection: &Url, item: &Url) -> Result<Option<String>> {
    const ELSEWHERE: Error = Error::BadAnswer("an item outside its collection");
    let name = item.path_segments().and_then(|mut s| s.rfind(|s| !s.is_empty())).ok_or(ELSEWHERE)?;
    let outer = item.path().trim_end_matches('/');
    let mut around = item.clone();
    around.set_path(&outer[..outer.len() - name.len()]);
    if !same_place(collection, &around) {
        return Err(ELSEWHERE);
    }
    Ok(percent_decode_str(name).decode_utf8().ok().map(|n| n.into_owned()).filter(|n| usable_name(n)))
}

pub(crate) fn usable_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 1024 && name != "." && name != ".." && !name.contains(|c: char| c.is_control())
}

pub(crate) fn item(collection: &Url, name: &str) -> Url {
    let mut url = folder(collection.clone());
    let path = format!("{}{}", url.path(), utf8_percent_encode(name, SEGMENT));
    url.set_path(&path);
    url
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn typed_addresses() {
        for (typed_as, means) in [
            ("cloud.example.com", "https://cloud.example.com/"),
            ("  https://cloud.example.com/nextcloud ", "https://cloud.example.com/nextcloud/"),
            ("cloud.example.com:8443", "https://cloud.example.com:8443/"),
            ("https://cloud.example.com/index.php/apps/calendar/dayGridMonth/now?x=1#y", "https://cloud.example.com/"),
            ("https://example.com/nc/apps/files/", "https://example.com/nc/"),
            ("example.com/apps/nextcloud", "https://example.com/apps/nextcloud/"),
            ("https://cloud.example.com/remote.php/dav", "https://cloud.example.com/remote.php/dav/"),
        ] {
            assert_eq!(typed(typed_as, false).unwrap().as_str(), means);
        }
        for bad in ["", "ftp://example.com", "https://anna:secret@example.com", "https://"] {
            assert!(matches!(typed(bad, false), Err(Error::Address(_))), "{bad}");
        }
    }

    #[test]
    fn plain_http_only_here_and_only_when_allowed() {
        assert!(matches!(typed("http://127.0.0.1:1", false), Err(Error::NotEncrypted { .. })));
        assert!(typed("http://127.0.0.1:1", true).is_ok());
        for elsewhere in ["http://example.com", "http://192.168.1.4", "http://localhost.example.com"] {
            assert!(matches!(typed(elsewhere, true), Err(Error::NotEncrypted { .. })), "{elsewhere}");
        }
    }

    #[test]
    fn http_answers_of_the_same_server_are_used_with_https() {
        let from = url("https://example.com:8443/");
        let mut to = url("http://example.com/dav");
        keep_encrypted(&from, &mut to);
        assert_eq!(to.as_str(), "https://example.com:8443/dav");
        let mut other = url("http://other.example.com/dav");
        keep_encrypted(&from, &mut other);
        assert_eq!(other.scheme(), "http");
    }

    #[test]
    fn names_of_items() {
        let c = url("https://example.com/dav/anna%40example.com/personal/");
        assert_eq!(name_in(&c, &url("https://example.com/dav/anna@example.com/personal/a%20b.ics")).unwrap().as_deref(), Some("a b.ics"));
        // An escaped slash or dots stay one odd name, never a path.
        assert_eq!(name_in(&c, &url("https://example.com/dav/anna@example.com/personal/..%2F..%2Fx")).unwrap().as_deref(), Some("../../x"));
        for elsewhere in ["https://example.com/dav/other/x.ics", "https://evil.example/dav/anna@example.com/personal/x.ics", "https://example.com/dav/anna@example.com/personal/deep/x.ics"] {
            assert!(name_in(&c, &url(elsewhere)).is_err(), "{elsewhere}");
        }
        for unusable in ["%00", "a%01b.ics", "%FF.ics"] {
            assert_eq!(name_in(&c, &url(&format!("{c}{unusable}"))), Ok(None), "{unusable}");
        }
        assert_eq!(item(&c, "../a b/ü.ics").as_str(), "https://example.com/dav/anna%40example.com/personal/..%2Fa%20b%2F%C3%BC.ics");
        assert!(same_place(&c, &url("https://example.com/dav/anna@example.com/personal")));
    }
}
