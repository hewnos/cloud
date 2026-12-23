// SPDX-License-Identifier: GPL-3.0-or-later
//! The little this library reads inside an item: where its parts begin and
//! end, and its UID. Everything else is passed on unread.

use std::collections::BTreeSet;

use crate::files::{hash, hex};

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Shape {
    /// Outermost blocks: one in a proper item.
    pub blocks: usize,
    /// All blocks, inner ones too.
    pub parts: usize,
    /// UIDs of a contact, or of the entries in a calendar.
    pub uids: BTreeSet<String>,
    /// Starts and ends as `what`, and every block is closed.
    pub whole: bool,
}

impl Shape {
    /// `what`: `VCALENDAR` or `VCARD`.
    pub fn of(data: &[u8], what: &str) -> Self {
        let mut shape = Self::default();
        let Ok(text) = std::str::from_utf8(data) else { return shape };
        let text = text.trim_start_matches('\u{feff}').trim();
        let uid_depth = if what == "VCALENDAR" { 2 } else { 1 };
        let (mut open, mut good): (Vec<String>, bool) = (Vec::new(), !text.is_empty());
        let mut lines = text.lines().peekable();
        while let Some(line) = lines.next() {
            let word = line.trim_end();
            if let Some(name) = after(word, "BEGIN:") {
                if open.is_empty() {
                    shape.blocks += 1;
                    good &= name.eq_ignore_ascii_case(what);
                }
                shape.parts += 1;
                open.push(name.to_ascii_uppercase());
            } else if let Some(name) = after(word, "END:") {
                good &= open.pop().is_some_and(|o| name.eq_ignore_ascii_case(&o));
            } else if open.is_empty() {
                good &= word.is_empty();
            } else if open.len() == uid_depth && (after(word, "UID:").is_some() || after(word, "UID;").is_some()) {
                let mut uid = word.split_once(':').map_or("", |(_, uid)| uid).to_owned();
                while let Some(more) = lines.next_if(|l| l.starts_with([' ', '\t'])) {
                    uid.push_str(more[1..].trim_end_matches('\r'));
                }
                // An empty one says nothing: such items are not the same.
                let uid = uid.trim();
                if !uid.is_empty() {
                    // They are kept in the state, so a server may not make
                    // them as long as it likes.
                    shape.uids.insert(if uid.len() > 255 { format!("sha256 {}", hex(&hash(uid.as_bytes()))) } else { uid.to_owned() });
                }
            }
        }
        shape.whole = good && open.is_empty();
        shape
    }

    /// One contact, or one appointment with its exceptions.
    pub fn is_single(&self) -> bool {
        self.blocks == 1 && self.uids.len() <= 1
    }

    pub fn uid(&self) -> Option<&str> {
        self.uids.first().map(String::as_str).filter(|_| self.uids.len() == 1)
    }
}

fn after<'a>(line: &'a str, start: &str) -> Option<&'a str> {
    let (head, rest) = line.split_at_checked(start.len())?;
    head.eq_ignore_ascii_case(start).then_some(rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn calendar(inner: &str) -> Shape {
        Shape::of(format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\n{inner}END:VCALENDAR\r\n").as_bytes(), "VCALENDAR")
    }

    #[test]
    fn single_and_several() {
        let event = |uid: &str| format!("BEGIN:VEVENT\r\nUID:{uid}\r\nBEGIN:VALARM\r\nUID:alarm\r\nEND:VALARM\r\nEND:VEVENT\r\n");
        let one = calendar(&(event("a") + &event("a")));
        assert!(one.whole && one.is_single() && one.uid() == Some("a") && one.parts == 5);
        assert!(!calendar(&(event("a") + &event("b"))).is_single());
        let folded = calendar("begin:vevent\r\nUID;X=1:lo\r\n ng\r\nend:VEVENT\r\n");
        assert!(folded.whole && folded.uid() == Some("long"));
        assert_eq!(calendar(&event(" ")).uid(), None);
        let long = |end: &str| calendar(&event(&("x".repeat(1000) + end))).uid().unwrap().to_owned();
        assert!(long("a").len() < 100 && long("a") != long("b"));
        let cards = "BEGIN:VCARD\nUID:a\nEND:VCARD\nBEGIN:VCARD\nUID:b\nEND:VCARD\n";
        assert!(Shape::of(cards.as_bytes(), "VCARD").whole && !Shape::of(cards.as_bytes(), "VCARD").is_single());
    }

    #[test]
    fn not_whole() {
        for bad in ["", "BEGIN:VCALENDAR\r\nVERSION", "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nEND:VCALENDAR\r\n", "<html>", "BEGIN:VCARD\r\nEND:VCARD\r\n", "x\r\nBEGIN:VCALENDAR\r\nEND:VCALENDAR"] {
            assert!(!Shape::of(bad.as_bytes(), "VCALENDAR").whole, "{bad:?}");
        }
        assert!(!Shape::of(b"BEGIN:VCALENDAR\r\nX:\xe9\r\nEND:VCALENDAR", "VCALENDAR").whole);
    }
}
