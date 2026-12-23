// SPDX-License-Identifier: GPL-3.0-or-later
//! CalDAV (RFC 4791), CardDAV (RFC 6352) and collection sync (RFC 6578):
//! finding what an account has, and reading and writing single items.

use std::time::Instant;

use url::Url;

use crate::address::{self, folder, item, name_in, same_place, usable_name};
use crate::error::{Error, Result};
use crate::http::{Answer, Call, Http, Options, Secret, check, strong};
use crate::xml::{self, Element, Ns, escape};

const NAMESPACES: &str = r#"xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:a="urn:ietf:params:xml:ns:carddav" xmlns:i="http://apple.com/ns/ical/" xmlns:o="http://owncloud.org/ns" xmlns:n="http://nextcloud.org/ns""#;
/// Items asked for in one request.
const BATCH: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CollectionType {
    Calendar,
    AddressBook,
}

/// A calendar or an address book on the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Collection {
    pub collection_type: CollectionType,
    /// Its address: keep it to find the collection again.
    pub url: String,
    /// The name people gave it; may be empty.
    pub name: String,
    /// `#RRGGBB`
    pub color: Option<String>,
    pub read_only: bool,
    /// Calendars only: whether it takes events, and to-do entries.
    pub events: bool,
    pub tasks: bool,
}

/// One item as the server lists it. The name is the item's own within its
/// collection. It comes from the server: never use it as a file name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub name: String,
    pub etag: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub name: String,
    pub etag: Option<String>,
    /// The iCalendar or vCard text exactly as another app wrote it, with
    /// everything this library does not know, and CRLF line ends.
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Changes {
    /// What changed since the token that was given. Look with
    /// [`Client::still_there`] before believing that an item is gone.
    Since { changed: Vec<Listed>, removed: Vec<String>, token: String, skipped: usize },
    /// The whole list: asked for the first time, the server has forgotten
    /// the token, or it knows no tokens (then `token` is `None`). An item
    /// that is missing here is most likely gone; look as above.
    ///
    /// `skipped`, in both: items whose names cannot be used, for example
    /// with control characters.
    Everything { items: Vec<Listed>, token: Option<String>, skipped: usize },
}

/// One account on one server. Calls block; use it from a thread of its own.
pub struct Client {
    pub(crate) http: Http,
}

impl Client {
    /// `address` as the person typed it. Nothing is contacted yet.
    pub fn new(address: &str, user: &str, password: &Secret, options: Options) -> Result<Self> {
        let home = address::typed(address, options.allow_plain_http_to_this_computer)?;
        Ok(Self { http: Http::new(home, Some((user, password)), options) })
    }

    pub(crate) fn options(&self) -> &Options {
        &self.http.options
    }

    /// For an account made with [`BrowserSignIn`](crate::BrowserSignIn):
    /// makes the server forget the app password. Call it when the account
    /// is removed. If it fails, tell the person that the password can be
    /// taken back in Nextcloud's security settings. A person's own password
    /// is never affected: Nextcloud answers `Forbidden`.
    pub fn revoke_app_password(&self) -> Result<()> {
        let url = self.http.home().join("ocs/v2.php/core/apppassword").map_err(|_| Error::Address("it is not a web address"))?;
        let call = Call { method: "DELETE", headers: vec![("OCS-APIRequest", "true".to_owned())], body: Vec::new() };
        check(self.http.send(&url, &call)?.status)
    }

    /// Finds the account's calendars and address books.
    pub fn collections(&self) -> Result<Vec<Collection>> {
        let mut homes: Vec<Url> = Vec::new();
        for principal in self.principals()? {
            let answer = self.propfind(&principal, 0, "<c:calendar-home-set/><a:addressbook-home-set/>")?;
            for response in multistatus(&answer)?.responses() {
                for (ns, set) in [(Ns::CalDav, "calendar-home-set"), (Ns::CardDav, "addressbook-home-set")] {
                    for href in response.found(ns, set).into_iter().flat_map(|s| s.all(Ns::Dav, "href")) {
                        let home = folder(self.http.resolve(&answer.url, &href.text)?);
                        if !homes.iter().any(|h| same_place(h, &home)) {
                            homes.push(home);
                        }
                    }
                }
            }
        }
        let mut found: Vec<Collection> = Vec::new();
        for home in &homes {
            let answer = self.propfind(home, 1, "<d:resourcetype/><d:displayname/><d:current-user-privilege-set/><c:supported-calendar-component-set/><i:calendar-color/>")?;
            for response in multistatus(&answer)?.responses() {
                let Some(collection) = self.collection(&answer.url, &response)? else { continue };
                if !found.iter().any(|c| c.url == collection.url) {
                    found.push(collection);
                }
            }
        }
        if homes.is_empty() { Err(Error::NothingToSync) } else { Ok(found) }
    }

    /// Where the server keeps what it knows about this account. Mostly one
    /// place; two when calendars and contacts are separate services.
    pub(crate) fn principals(&self) -> Result<Vec<Url>> {
        let home = self.http.home();
        let mut found: Vec<Url> = Vec::new();
        let mut elsewhere = None;
        for service in ["caldav", "carddav"] {
            let mut places = Vec::new();
            if home.path() != "/" {
                places.push(home.clone());
                places.extend(home.join("remote.php/dav/"));
            }
            places.extend(home.join(&format!("/.well-known/{service}")));
            places.extend(home.join("/remote.php/dav/"));
            places.extend(home.join("/"));
            for place in places {
                match self.principal(&place) {
                    Ok(Some(principal)) => {
                        if !found.iter().any(|p| same_place(p, &principal)) {
                            found.push(principal);
                        }
                        break;
                    }
                    Ok(None) | Err(Error::NotFound | Error::Forbidden | Error::Status(_) | Error::BadAnswer(_) | Error::TooLarge) => {}
                    // Another place may still answer; if none does, this is
                    // what the person should hear about.
                    Err(e @ (Error::OtherHost { .. } | Error::NotEncrypted { .. })) => elsewhere = elsewhere.or(Some(e)),
                    Err(e) => return Err(e),
                }
            }
        }
        if found.is_empty() { Err(elsewhere.unwrap_or(Error::NothingToSync)) } else { Ok(found) }
    }

    fn principal(&self, place: &Url) -> Result<Option<Url>> {
        let answer = self.propfind(place, 0, "<d:current-user-principal/>")?;
        for response in multistatus(&answer)?.responses() {
            if let Some(principal) = response.found(Ns::Dav, "current-user-principal") {
                if principal.child(Ns::Dav, "unauthenticated").is_some() {
                    return Err(Error::SignInRefused);
                }
                if let Some(href) = principal.child_text(Ns::Dav, "href") {
                    return self.http.resolve(&answer.url, href).map(Some);
                }
            }
        }
        Ok(None)
    }

    fn collection(&self, base: &Url, response: &Response<'_>) -> Result<Option<Collection>> {
        let Some(types) = response.found(Ns::Dav, "resourcetype") else { return Ok(None) };
        let collection_type = if types.child(Ns::CalDav, "calendar").is_some() {
            CollectionType::Calendar
        } else if types.child(Ns::CardDav, "addressbook").is_some() {
            CollectionType::AddressBook
        } else {
            return Ok(None);
        };
        let url = folder(self.http.resolve(base, response.href)?);
        let components = response.found(Ns::CalDav, "supported-calendar-component-set");
        // A server that does not say takes everything (RFC 4791, 5.2.3).
        let takes = |what: &str| {
            collection_type == CollectionType::Calendar && components.is_none_or(|c| c.all(Ns::CalDav, "comp").any(|c| c.name_attr.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(what))))
        };
        let read_only = response
            .found(Ns::Dav, "current-user-privilege-set")
            .is_some_and(|p| !["all", "write", "write-content"].iter().any(|w| p.contains(Ns::Dav, w)));
        Ok(Some(Collection {
            collection_type,
            url: url.into(),
            name: response.found(Ns::Dav, "displayname").map(|n| shown(&n.text)).unwrap_or_default(),
            color: response.found(Ns::Apple, "calendar-color").and_then(|c| color(&c.text)),
            read_only,
            events: takes("VEVENT"),
            tasks: takes("VTODO"),
        }))
    }

    /// What changed in a collection since `token`, the one from the last
    /// call. A token the server no longer knows gives the whole list.
    pub fn changes(&self, collection: &Collection, token: Option<&str>) -> Result<Changes> {
        let url = self.address(collection)?;
        if let Some(token) = token {
            match self.report_changes(&url, token) {
                // A server restored from a backup counts from an earlier
                // point. Nextcloud then takes a token from the future, says
                // that nothing changed and gives a new token.
                Ok((changed, removed, next, 0)) if changed.is_empty() && removed.is_empty() && next != token => {}
                Ok((changed, removed, token, skipped)) => return Ok(Changes::Since { changed, removed, token, skipped }),
                // Refused in many ways: 403, 409 or 412 as in RFC 6578, 400
                // and 500 by others. The whole list settles it.
                Err(Error::Forbidden | Error::ChangedOnServer | Error::Status(_) | Error::BadAnswer(_)) => {}
                Err(e) => return Err(e),
            }
        }
        match self.report_changes(&url, "") {
            Ok((items, _, token, skipped)) => Ok(Changes::Everything { items, token: Some(token), skipped }),
            Err(Error::Forbidden | Error::NotFound | Error::Status(_) | Error::BadAnswer(_)) => {
                let (items, skipped) = self.list(&url)?;
                Ok(Changes::Everything { items, token: None, skipped })
            }
            Err(e) => Err(e),
        }
    }

    fn report_changes(&self, url: &Url, token: &str) -> Result<(Vec<Listed>, Vec<String>, String, usize)> {
        let mut token = token.to_owned();
        let mut changed: Vec<Listed> = Vec::new();
        let mut removed: Vec<String> = Vec::new();
        let mut skipped = 0;
        let start = Instant::now();
        // A server may answer in parts. The last word on an item counts.
        for _ in 0..10_000 {
            if start.elapsed() > self.options().request_timeout.saturating_mul(10) {
                return Err(Error::TimedOut { host: address::host(url) });
            }
            let body = format!("<d:sync-collection {NAMESPACES}><d:sync-token>{}</d:sync-token><d:sync-level>1</d:sync-level><d:prop><d:getetag/></d:prop></d:sync-collection>", escape(&token));
            let answer = self.ask("REPORT", url, 0, body)?;
            let root = multistatus(&answer)?;
            let mut more = false;
            for response in root.responses() {
                let place = self.http.resolve(&answer.url, response.href)?;
                if same_place(&place, url) {
                    more |= response.status == Some(507);
                    continue;
                }
                let Some(name) = name_in(url, &place)? else {
                    skipped += 1;
                    continue;
                };
                if response.status == Some(404) {
                    removed.push(name);
                } else {
                    changed.push(Listed { name, etag: response.etag() });
                }
            }
            if changed.len() + removed.len() > self.options().max_items {
                return Err(Error::TooLarge);
            }
            let next = root.0.child_text(Ns::Dav, "sync-token").ok_or(Error::BadAnswer("no sync token"))?.to_owned();
            if !more {
                let (changed, removed) = settle(changed, removed);
                return Ok((changed, removed, next, skipped));
            }
            if next == token {
                return Err(Error::BadAnswer("a list without an end"));
            }
            token = next;
        }
        Err(Error::BadAnswer("a list without an end"))
    }

    /// The whole list, for servers without sync tokens.
    fn list(&self, url: &Url) -> Result<(Vec<Listed>, usize)> {
        let answer = self.propfind(url, 1, "<d:getetag/><d:resourcetype/>")?;
        let (mut items, mut skipped) = (Vec::new(), 0);
        for response in multistatus(&answer)?.responses() {
            // The server left some out: this list would make them look gone.
            if response.status == Some(507) {
                return Err(Error::TooLarge);
            }
            let place = self.http.resolve(&answer.url, response.href)?;
            let inside = response.found(Ns::Dav, "resourcetype").is_some_and(|t| t.child(Ns::Dav, "collection").is_some());
            if inside || same_place(&place, url) {
                continue;
            }
            match name_in(url, &place)? {
                Some(name) => items.push(Listed { name, etag: response.etag() }),
                None => skipped += 1,
            }
        }
        if items.len() > self.options().max_items { Err(Error::TooLarge) } else { Ok((items, skipped)) }
    }

    /// Those of the named items that are on the server. Servers call items
    /// removed that are not: Nextcloud does when one was removed and made
    /// again under its name.
    pub fn still_there(&self, collection: &Collection, names: &[String]) -> Result<Vec<Listed>> {
        let url = self.address(collection)?;
        let mut found = Vec::new();
        for part in names.chunks(BATCH) {
            self.read_part(collection.collection_type, &url, part, false, &mut |item| found.push(Listed { name: item.name, etag: item.etag }))?;
        }
        Ok(found)
    }

    /// Reads items. Those no longer on the server are left out. `TooLarge`
    /// when they are larger than one answer may be: ask for fewer.
    pub fn read(&self, collection: &Collection, names: &[String]) -> Result<Vec<Item>> {
        let url = self.address(collection)?;
        let mut items = Vec::with_capacity(names.len());
        for part in names.chunks(BATCH) {
            self.read_part(collection.collection_type, &url, part, true, &mut |item| items.push(item))?;
            // As much as one answer may have: more would fill the memory.
            if names.len() > 1 && items.iter().map(|i| i.data.len()).sum::<usize>() > self.options().max_answer {
                return Err(Error::TooLarge);
            }
        }
        Ok(items)
    }

    fn read_part(&self, collection_type: CollectionType, url: &Url, names: &[String], contents: bool, take: &mut dyn FnMut(Item)) -> Result<()> {
        let (report, data) = match collection_type {
            CollectionType::Calendar => ("c:calendar-multiget", "c:calendar-data"),
            CollectionType::AddressBook => ("a:addressbook-multiget", "a:address-data"),
        };
        let data = if contents { format!("<{data}/>") } else { String::new() };
        let hrefs: String = names.iter().map(|n| format!("<d:href>{}</d:href>", escape(item(url, n).path()))).collect();
        let body = format!("<{report} {NAMESPACES}><d:prop><d:getetag/>{data}</d:prop>{hrefs}</{report}>");
        let answer = match self.ask("REPORT", url, 1, body) {
            Err(Error::TooLarge) if names.len() > 1 => {
                let (a, b) = names.split_at(names.len() / 2);
                self.read_part(collection_type, url, a, contents, take)?;
                return self.read_part(collection_type, url, b, contents, take);
            }
            other => other?,
        };
        for response in multistatus(&answer)?.responses() {
            let data = match collection_type {
                CollectionType::Calendar => response.found(Ns::CalDav, "calendar-data"),
                CollectionType::AddressBook => response.found(Ns::CardDav, "address-data"),
            };
            if response.status == Some(507) {
                return Err(Error::TooLarge);
            }
            let found = if contents { data.is_some() } else { response.found(Ns::Dav, "getetag").is_some() };
            if !found {
                continue;
            }
            let place = self.http.resolve(&answer.url, response.href)?;
            let Some(name) = name_in(url, &place)?.filter(|n| names.contains(n)) else { continue };
            let text = data.map_or("", |d| d.text.as_str());
            if text.len() > self.options().max_item {
                return Err(Error::TooLarge);
            }
            take(Item { name, etag: response.etag(), data: crlf(text) });
        }
        Ok(())
    }

    /// Writes a new item under `name` and returns its tag. It is `None` when
    /// the server gives none, mostly because it changed the item while
    /// saving: read it again then. `ChangedOnServer` when the name is taken.
    pub fn create(&self, collection: &Collection, name: &str, data: &[u8]) -> Result<Option<String>> {
        self.write(collection, name, ("If-None-Match", "*"), data)
    }

    /// Writes an item, but only over the version `etag` stands for;
    /// otherwise nothing is written and the answer is `ChangedOnServer`.
    pub fn update(&self, collection: &Collection, name: &str, etag: &str, data: &[u8]) -> Result<Option<String>> {
        self.write(collection, name, ("If-Match", etag), data)
    }

    fn write(&self, collection: &Collection, name: &str, only: (&str, &str), data: &[u8]) -> Result<Option<String>> {
        if data.len() > self.options().max_item {
            return Err(Error::TooLarge);
        }
        let content = match collection.collection_type {
            CollectionType::Calendar => "text/calendar; charset=utf-8",
            CollectionType::AddressBook => "text/vcard; charset=utf-8",
        };
        let call = Call { method: "PUT", headers: vec![(only.0, only.1.to_owned()), ("Content-Type", content.to_owned())], body: data.to_vec() };
        let answer = self.http.send(&self.item(collection, name)?, &call)?;
        check(answer.status)?;
        Ok(answer.etag)
    }

    /// Removes an item, but only the version `etag` stands for.
    pub fn remove(&self, collection: &Collection, name: &str, etag: &str) -> Result<()> {
        let call = Call { method: "DELETE", headers: vec![("If-Match", etag.to_owned())], body: Vec::new() };
        check(self.http.send(&self.item(collection, name)?, &call)?.status)
    }

    fn address(&self, collection: &Collection) -> Result<Url> {
        let url = Url::parse(&collection.url).map_err(|_| Error::Address("it is not a web address"))?;
        self.http.allowed(&url)?;
        Ok(folder(url))
    }

    fn item(&self, collection: &Collection, name: &str) -> Result<Url> {
        let url = self.address(collection)?;
        if usable_name(name) { Ok(item(&url, name)) } else { Err(Error::Address("the item's name cannot be used")) }
    }

    pub(crate) fn propfind(&self, url: &Url, depth: u8, props: &str) -> Result<Answer> {
        self.ask("PROPFIND", url, depth, format!("<d:propfind {NAMESPACES}><d:prop>{props}</d:prop></d:propfind>"))
    }

    fn ask(&self, method: &str, url: &Url, depth: u8, body: String) -> Result<Answer> {
        let headers = vec![("Depth", depth.to_string()), ("Content-Type", "application/xml; charset=utf-8".to_owned())];
        let body = format!("<?xml version=\"1.0\" encoding=\"utf-8\"?>{body}").into_bytes();
        let answer = self.http.send(url, &Call { method, headers, body })?;
        check(answer.status)?;
        Ok(answer)
    }
}

/// Removes repeats: the last mention of an item is the true one. An item
/// both changed and removed in different parts was looked at twice, so it is
/// kept as changed; reading it then shows whether it is still there.
fn settle(changed: Vec<Listed>, removed: Vec<String>) -> (Vec<Listed>, Vec<String>) {
    let changed: std::collections::BTreeMap<String, Option<String>> = changed.into_iter().map(|l| (l.name, l.etag)).collect();
    let mut removed: Vec<String> = removed.into_iter().filter(|r| !changed.contains_key(r)).collect();
    removed.sort();
    removed.dedup();
    (changed.into_iter().map(|(name, etag)| Listed { name, etag }).collect(), removed)
}

pub(crate) struct Multistatus(Element);

impl Multistatus {
    pub(crate) fn responses(&self) -> impl Iterator<Item = Response<'_>> {
        self.0.all(Ns::Dav, "response").filter_map(|element| {
            let href = element.child_text(Ns::Dav, "href")?;
            let status = element.child_text(Ns::Dav, "status").and_then(code);
            Some(Response { element, href, status })
        })
    }
}

pub(crate) struct Response<'a> {
    element: &'a Element,
    pub href: &'a str,
    pub status: Option<u16>,
}

impl<'a> Response<'a> {
    /// A property the server gave with a good status.
    pub(crate) fn found(&self, ns: Ns, name: &str) -> Option<&'a Element> {
        self.element
            .all(Ns::Dav, "propstat")
            .filter(|p| p.child_text(Ns::Dav, "status").and_then(code).is_none_or(|s| (200..300).contains(&s)))
            .find_map(|p| p.child(Ns::Dav, "prop")?.child(ns, name))
    }

    pub(crate) fn etag(&self) -> Option<String> {
        self.found(Ns::Dav, "getetag").and_then(|e| strong(&e.text))
    }
}

/// The number in `HTTP/1.1 200 OK`.
fn code(status: &str) -> Option<u16> {
    status.split_ascii_whitespace().nth(1)?.parse().ok()
}

pub(crate) fn multistatus(answer: &Answer) -> Result<Multistatus> {
    if answer.status != 207 {
        return Err(Error::BadAnswer("not a list"));
    }
    let root = xml::parse(&answer.body)?;
    if root.is(Ns::Dav, "multistatus") { Ok(Multistatus(root)) } else { Err(Error::BadAnswer("not a list")) }
}

fn shown(name: &str) -> String {
    name.trim().chars().filter(|c| !c.is_control()).take(255).collect()
}

/// `#RRGGBB` from that or from Apple's `#RRGGBBAA`.
fn color(text: &str) -> Option<String> {
    let digits = text.trim().strip_prefix('#')?;
    let fine = matches!(digits.len(), 6 | 8) && digits.bytes().all(|b| b.is_ascii_hexdigit());
    fine.then(|| format!("#{}", digits[..6].to_ascii_uppercase()))
}

/// XML turns the line ends of iCalendar and vCard into plain ones; both
/// formats want CRLF.
fn crlf(text: &str) -> Vec<u8> {
    text.replace("\r\n", "\n").replace('\n', "\r\n").into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_and_names() {
        assert_eq!(color(" #0082c9ff\n").as_deref(), Some("#0082C9"));
        assert_eq!(color("#0082C9").as_deref(), Some("#0082C9"));
        assert_eq!(color("red"), None);
        assert_eq!(color("#ééé"), None);
        assert_eq!(shown(" Work\u{7}\n"), "Work");
    }

    #[test]
    fn line_ends() {
        assert_eq!(crlf("A\nB\r\nC"), b"A\r\nB\r\nC");
    }

    #[test]
    fn an_item_named_twice_counts_once() {
        let l = |n: &str, e: &str| Listed { name: n.into(), etag: Some(e.into()) };
        let (changed, removed) = settle(vec![l("a", "1"), l("a", "2"), l("b", "1")], vec!["b".into(), "c".into(), "c".into()]);
        assert_eq!(changed, [l("a", "2"), l("b", "1")]);
        assert_eq!(removed, ["c"]);
    }
}
