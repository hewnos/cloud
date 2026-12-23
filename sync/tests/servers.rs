// SPDX-License-Identifier: GPL-3.0-or-later
//! Against the real servers of `../testbed`. Start them with
//! `testbed/up.sh`, then run
//! `HEWN_SYNC_TESTBED=1 cargo test --test servers -- --test-threads=1`.
//! Without the variable these tests do nothing.

use hewn_sync::*;

const USER: &str = "anna";
const PASSWORD: &str = "only-for-the-testbed";
const NEXTCLOUD: &str = "http://127.0.0.1:18901";
const RADICALE: &str = "http://127.0.0.1:18902";

fn on() -> bool {
    std::env::var_os("HEWN_SYNC_TESTBED").is_some()
}

fn options() -> Options {
    Options { allow_plain_http_to_this_computer: true, ..Options::default() }
}

fn client(address: &str) -> Client {
    Client::new(address, USER, &Secret::new(PASSWORD), options()).unwrap()
}

fn event(uid: &str, title: &str) -> Vec<u8> {
    format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Hewn//Test//EN\r\nBEGIN:VEVENT\r\nUID:{uid}\r\nDTSTAMP:20261222T120000Z\r\nDTSTART:20270105T090000Z\r\nDTEND:20270105T100000Z\r\nSUMMARY:{title}\r\nX-SOMEBODY-ELSES:kept & <as it is>\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n").into_bytes()
}

fn card(uid: &str, name: &str) -> Vec<u8> {
    format!("BEGIN:VCARD\r\nVERSION:3.0\r\nUID:{uid}\r\nFN:{name}\r\nN:{name};;;;\r\nX-SOMEBODY-ELSES:kept\r\nEND:VCARD\r\n").into_bytes()
}

/// Radicale starts with nothing; Nextcloud makes both by itself.
fn make_radicale_collections() {
    for (name, inner) in [
        ("personal", r#"<d:resourcetype><d:collection/><c:calendar/></d:resourcetype><d:displayname>Personal</d:displayname><i:calendar-color>#0082c9ff</i:calendar-color>"#),
        ("contacts", r#"<d:resourcetype><d:collection/><a:addressbook/></d:resourcetype><d:displayname>Contacts</d:displayname>"#),
    ] {
        let body = format!(r#"<d:mkcol xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:a="urn:ietf:params:xml:ns:carddav" xmlns:i="http://apple.com/ns/ical/"><d:set><d:prop>{inner}</d:prop></d:set></d:mkcol>"#);
        let _ = std::process::Command::new("curl").args(["-s", "-o", "/dev/null", "-u", &format!("{USER}:{PASSWORD}"), "-X", "MKCOL", "-d", &body, &format!("{RADICALE}/anna/{name}/")]).status().unwrap();
    }
}

fn of(all: &[Collection], collection_type: CollectionType) -> Collection {
    all.iter().find(|c| c.collection_type == collection_type && !c.read_only).expect("one of each").clone()
}

fn everything(client: &Client, c: &Collection) -> (Vec<Listed>, String) {
    match client.changes(c, None).unwrap() {
        Changes::Everything { items, token, .. } => (items, token.expect("a sync token")),
        other => panic!("{other:?}"),
    }
}

/// Changes since a token. Nextcloud also names the copies in its trash.
fn since(client: &Client, c: &Collection, token: &str) -> (Vec<Listed>, Vec<String>, String) {
    match client.changes(c, Some(token)).unwrap() {
        Changes::Since { mut changed, mut removed, token, .. } => {
            removed.retain(|r| !r.contains("-deleted."));
            let alive = client.still_there(c, &removed).unwrap();
            removed.retain(|r| !alive.iter().any(|a| a.name == *r));
            changed.extend(alive);
            (changed, removed, token)
        }
        other => panic!("{other:?}"),
    }
}

fn round_trip(client: &Client, c: &Collection, name: &str, first: Vec<u8>, second: Vec<u8>) {
    if let Some(old) = everything(client, c).0.iter().find(|i| i.name == name) {
        client.remove(c, name, old.etag.as_deref().unwrap()).unwrap();
    }
    let (_, token) = everything(client, c);

    client.create(c, name, &first).unwrap();
    assert_eq!(client.create(c, name, &first).unwrap_err(), Error::ChangedOnServer);
    let (changed, removed, token) = since(client, c, &token);
    assert_eq!((changed.len(), removed.len()), (1, 0), "{changed:?} {removed:?}");
    assert_eq!(changed[0].name, name);

    let read = client.read(c, &[name.to_owned(), "not-there.ics".to_owned()]).unwrap();
    assert_eq!(read.len(), 1);
    assert_eq!(read[0].etag, changed[0].etag);
    let text = String::from_utf8(read[0].data.clone()).unwrap();
    assert!(text.contains("X-SOMEBODY-ELSES:kept"), "{text}");
    assert!(!text.replace("\r\n", "").contains(['\r', '\n']), "{text:?}");

    let etag = read[0].etag.clone().unwrap();
    client.update(c, name, &etag, &second).unwrap();
    assert_eq!(client.update(c, name, &etag, &first).unwrap_err(), Error::ChangedOnServer);
    assert_eq!(client.remove(c, name, &etag).unwrap_err(), Error::ChangedOnServer);

    let (changed, _, token) = since(client, c, &token);
    client.remove(c, name, changed[0].etag.as_deref().unwrap()).unwrap();
    let (changed, removed, token) = since(client, c, &token);
    assert_eq!((changed, removed), (vec![], vec![name.to_owned()]));
    let (changed, removed, _) = since(client, c, &token);
    assert_eq!((changed, removed), (vec![], vec![]));

    // Removed and made again under the same name: it is there.
    client.create(c, name, &first).unwrap();
    let (changed, _, token) = since(client, c, &token);
    client.remove(c, name, changed[0].etag.as_deref().unwrap()).unwrap();
    client.create(c, name, &second).unwrap();
    let (changed, removed, _) = since(client, c, &token);
    assert_eq!((changed.len(), removed.len()), (1, 0), "{changed:?} {removed:?}");
    client.remove(c, name, changed[0].etag.as_deref().unwrap()).unwrap();

    // A token the server never gave: the whole list, not an error.
    assert!(matches!(client.changes(c, Some("http://sabre.io/ns/sync/999999")).unwrap(), Changes::Everything { .. }));
}

fn both(address: &str) {
    let client = client(address);
    let all = client.collections().unwrap();
    let calendar = of(&all, CollectionType::Calendar);
    assert_eq!(calendar.name, "Personal");
    assert!(calendar.events);
    assert!(calendar.color.is_some());
    // A name with everything that has to be written as %XX.
    round_trip(&client, &calendar, "hewn test ü@&%.ics", event("hewn-test-1", "Dentist"), event("hewn-test-1", "Dentist & coffee"));
    round_trip(&client, &of(&all, CollectionType::AddressBook), "hewn-test-1.vcf", card("hewn-test-1", "Ben Example"), card("hewn-test-1", "Ben B. Example"));
}

#[test]
fn nextcloud() {
    if on() {
        both(NEXTCLOUD);
    }
}

#[test]
fn radicale() {
    if on() {
        make_radicale_collections();
        both(RADICALE);
    }
}

#[test]
fn any_address_a_person_may_copy() {
    if !on() {
        return;
    }
    for path in ["/", "/index.php/apps/calendar/dayGridMonth/now", "/remote.php/dav", "/remote.php/dav/calendars/anna/personal/"] {
        let all = client(&format!("{NEXTCLOUD}{path}")).collections().unwrap();
        assert!(all.iter().any(|c| c.collection_type == CollectionType::AddressBook), "{path}");
    }
}

#[test]
fn a_wrong_password() {
    if !on() {
        return;
    }
    for address in [NEXTCLOUD, RADICALE] {
        let client = Client::new(address, USER, &Secret::new("wrong"), options()).unwrap();
        assert_eq!(client.collections().unwrap_err(), Error::SignInRefused, "{address}");
    }
}

#[test]
fn browser_sign_in_starts_and_waits() {
    if !on() {
        return;
    }
    let sign_in = BrowserSignIn::start(NEXTCLOUD, options()).unwrap();
    assert!(sign_in.page().starts_with(NEXTCLOUD));
    assert!(sign_in.finished().unwrap().is_none());
    assert!(BrowserSignIn::start(RADICALE, options()).is_err());
}

/// An app password from Nextcloud's own command, handed over in the
/// environment, is revoked and then no longer works.
#[test]
fn an_app_password_is_taken_back() {
    let Ok(password) = std::env::var("HEWN_SYNC_APP_PASSWORD") else { return };
    let own = client(NEXTCLOUD);
    assert_eq!(own.revoke_app_password().unwrap_err(), Error::Forbidden);
    let app = Client::new(NEXTCLOUD, USER, &Secret::new(password), options()).unwrap();
    app.collections().unwrap();
    app.revoke_app_password().unwrap();
    assert_eq!(app.collections().unwrap_err(), Error::SignInRefused);
    own.collections().unwrap();
}

/// What a second review said from memory: a file with several contacts is
/// cut to its first one. The library must not send one; this shows what the
/// server would do.
#[test]
fn several_contacts_in_one_file() {
    if !on() {
        return;
    }
    for address in [NEXTCLOUD, RADICALE] {
        let client = client(address);
        let book = of(&client.collections().unwrap(), CollectionType::AddressBook);
        let name = "hewn-several.vcf";
        if let Some(old) = client.still_there(&book, &[name.to_owned()]).unwrap().pop() {
            client.remove(&book, name, &old.etag.unwrap()).unwrap();
        }
        let both = [card("hewn-a", "Anna A"), card("hewn-b", "Ben B")].concat();
        let answer = client.create(&book, name, &both);
        let kept = client.read(&book, &[name.to_owned()]).unwrap().pop().map(|i| String::from_utf8(i.data).unwrap().matches("BEGIN:VCARD").count());
        println!("{address}: {answer:?}, cards kept: {kept:?}");
    }
}
