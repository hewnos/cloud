// SPDX-License-Identifier: GPL-3.0-or-later
//! Reads the XML that servers answer with into a small tree, within limits.
//! Document types are refused, so there are no entities to expand beyond
//! XML's own five and character numbers.

use quick_xml::events::{BytesStart, Event};
use quick_xml::name::ResolveResult;
use quick_xml::reader::NsReader;

use crate::error::{Error, Result};

const MAX_DEPTH: usize = 32;
const MAX_ELEMENTS: usize = 2_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ns {
    Dav,
    CalDav,
    CardDav,
    Apple,
    OwnCloud,
    Nextcloud,
    Other,
}

#[derive(Debug)]
pub(crate) struct Element {
    ns: Ns,
    name: String,
    /// The value of a `name` attribute, the only one that is needed.
    pub name_attr: Option<String>,
    pub text: String,
    pub children: Vec<Element>,
}

impl Element {
    pub fn is(&self, ns: Ns, name: &str) -> bool {
        self.ns == ns && self.name == name
    }

    pub fn all<'a>(&'a self, ns: Ns, name: &'a str) -> impl Iterator<Item = &'a Element> {
        self.children.iter().filter(move |c| c.is(ns, name))
    }

    pub fn child(&self, ns: Ns, name: &str) -> Option<&Element> {
        self.children.iter().find(|c| c.is(ns, name))
    }

    /// The text of a child, trimmed; nothing when empty.
    pub fn child_text(&self, ns: Ns, name: &str) -> Option<&str> {
        self.child(ns, name).map(|c| c.text.trim()).filter(|t| !t.is_empty())
    }

    /// Whether an element with this name is anywhere below.
    pub fn contains(&self, ns: Ns, name: &str) -> bool {
        self.children.iter().any(|c| c.is(ns, name) || c.contains(ns, name))
    }
}

pub(crate) fn parse(bytes: &[u8]) -> Result<Element> {
    const BAD: Error = Error::BadAnswer("not well-formed XML");
    let text = std::str::from_utf8(bytes).map_err(|_| Error::BadAnswer("XML that is not UTF-8"))?;
    let mut reader = NsReader::from_str(text.trim_start_matches('\u{feff}'));
    let mut open: Vec<Element> = Vec::new();
    let mut count = 0;
    loop {
        let (ns, event) = reader.read_resolved_event().map_err(|_| BAD)?;
        let closed = match event {
            Event::Start(ref start) | Event::Empty(ref start) => {
                count += 1;
                if open.len() >= MAX_DEPTH || count > MAX_ELEMENTS {
                    return Err(Error::TooLarge);
                }
                let element = element(known(&ns), start)?;
                if matches!(event, Event::Start(_)) {
                    open.push(element);
                    continue;
                }
                element
            }
            Event::End(_) => open.pop().ok_or(BAD)?,
            Event::Text(t) => {
                if let Some(e) = open.last_mut() {
                    e.text.push_str(&t.xml10_content());
                }
                continue;
            }
            Event::CData(t) => {
                if let Some(e) = open.last_mut() {
                    e.text.push_str(&t.xml10_content());
                }
                continue;
            }
            Event::GeneralRef(r) => {
                let c = match r.resolve_char_ref().map_err(|_| BAD)? {
                    Some(c) => c,
                    None => match &*r.xml10_content() {
                        "amp" => '&',
                        "lt" => '<',
                        "gt" => '>',
                        "quot" => '"',
                        "apos" => '\'',
                        _ => return Err(Error::BadAnswer("XML with an unknown entity")),
                    },
                };
                if let Some(e) = open.last_mut() {
                    e.text.push(c);
                }
                continue;
            }
            Event::DocType(_) => return Err(Error::BadAnswer("XML with a document type")),
            Event::Eof => return Err(BAD),
            Event::Decl(_) | Event::PI(_) | Event::Comment(_) => continue,
        };
        match open.last_mut() {
            Some(parent) => parent.children.push(closed),
            None => return Ok(closed),
        }
    }
}

fn known(ns: &ResolveResult<'_>) -> Ns {
    match ns {
        ResolveResult::Bound(ns) => match ns.as_ref() {
            "DAV:" => Ns::Dav,
            "urn:ietf:params:xml:ns:caldav" => Ns::CalDav,
            "urn:ietf:params:xml:ns:carddav" => Ns::CardDav,
            "http://apple.com/ns/ical/" => Ns::Apple,
            "http://owncloud.org/ns" => Ns::OwnCloud,
            "http://nextcloud.org/ns" => Ns::Nextcloud,
            _ => Ns::Other,
        },
        _ => Ns::Other,
    }
}

fn element(ns: Ns, start: &BytesStart<'_>) -> Result<Element> {
    let name_attr = start
        .try_get_attribute("name")
        .ok()
        .flatten()
        .and_then(|a| a.normalized_value(quick_xml::XmlVersion::Implicit1_0).ok().map(|v| v.into_owned()));
    Ok(Element { ns, name: start.local_name().as_ref().to_owned(), name_attr, text: String::new(), children: Vec::new() })
}

/// Text made safe to put between tags.
pub(crate) fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_namespaces_whatever_the_prefix() {
        let e = parse(br#"<?xml version="1.0"?><multistatus xmlns="DAV:" xmlns:X="urn:ietf:params:xml:ns:caldav"><X:comp name="VEVENT"/><href>/a&amp;b&#13;&#x41;<![CDATA[<c>]]></href></multistatus>"#).unwrap();
        assert!(e.is(Ns::Dav, "multistatus"));
        assert_eq!(e.child(Ns::CalDav, "comp").unwrap().name_attr.as_deref(), Some("VEVENT"));
        assert_eq!(e.child(Ns::Dav, "href").unwrap().text, "/a&b\rA<c>");
        assert!(e.child(Ns::Other, "href").is_none());
    }

    #[test]
    fn refuses_document_types_and_entities() {
        let bomb = br#"<!DOCTYPE a [<!ENTITY b "bbbb">]><a>&b;</a>"#;
        assert_eq!(parse(bomb).unwrap_err(), Error::BadAnswer("XML with a document type"));
        assert_eq!(parse(b"<a>&b;</a>").unwrap_err(), Error::BadAnswer("XML with an unknown entity"));
    }

    #[test]
    fn refuses_deep_and_broken_xml() {
        assert_eq!(parse("<a>".repeat(40).as_bytes()).unwrap_err(), Error::TooLarge);
        for bad in ["", "<a>", "<a></b>", "plain", "</a>"] {
            assert!(parse(bad.as_bytes()).is_err(), "{bad:?}");
        }
    }
}
