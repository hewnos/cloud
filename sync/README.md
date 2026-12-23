# hewn-sync

A Rust library that keeps calendars and contacts in step with a server people already have, such as Nextcloud, through the open standards CalDAV and CardDAV. Hewn OS uses it; other programs may too. License: GPL-3.0-or-later (the rest of this repository is AGPL-3.0-or-later).

It has no user interface, starts no threads, writes no log and stores no password. Calls block, within time limits, and can be cancelled.

## What it does

- Finds an account's calendars and address books from the address a person types. An address copied from Nextcloud's web page works too.
- Signs in to Nextcloud through the web browser, so the program gets a password of its own and never sees the person's real one.
- Lists what changed since the last time, reads items, and writes or removes one only if nobody else changed it meanwhile.
- Keeps a folder and a calendar or address book the same, with one `.ics` or `.vcf` file for each item (`sync_folder`).

Try it: `cargo run --example look -- cloud.example.com`

## Security rules

- Encrypted connections only. Plain http can be allowed for tests, and then only to this computer itself.
- The password goes only to the host the person typed, and to others they agreed to. Redirects, lists and sign-in pages that point elsewhere are an error naming that host.
- Certificates: the system's trusted ones. For any other, the error holds its fingerprint and names, so a program can ask the person about that one certificate. Nothing accepts every certificate.
- Answers, items, lists and XML depth have limits. XML with a document type is refused.
- Errors never hold a password, a token or an address beyond the host name.
- Items are passed on as they are, including what this library does not know.

Not supported: Digest sign-in, proxies, client certificates, and finding a server from an e-mail address.

## How a folder is synced

The state (sync token, tags, and a hash of each file) is in a file of its own, wherever the caller wants it, never in the folder.

- A change on one side goes to the other. A change wins over a removal.
- Changed on both sides: the folder gets the server's version, and this computer's is kept as a copy until `settle` is called (this one, the server's, or both).
- When many items would be removed at once, or the folder is gone, nothing is done and `ManyRemovals` is returned. The question is stored; answer it with `Removals::Agreed(count)` or `Removals::Restore`.
- An item the server refuses, or half a file, is reported and does not stop the others.
- File names come from the server's names but hold only letters, digits, `-`, `_` and `.`. Files are written beside and renamed.
- Local edits are found by content, not by time.
- `status` and `conflicts` read what is stored and contact nobody. `stop_syncing` takes a collection out of sync.

Not there yet: files and photos, making or renaming calendars, and a push from the server when something changes.

## What servers really do

- Nextcloud accepts a sync token from the future and says that nothing changed. This happens after a server is restored from a backup. A new token without any change therefore leads to reading the whole list.
- Nextcloud reports an item as removed when it was removed and made again under its name. Every item reported as removed is therefore looked for before it counts as gone.
- Nextcloud also reports the names of the copies in its trash as removed. Ignore names you do not know.
- Nextcloud and Radicale refuse a second item with the same UID (409).
- Radicale changes the order of lines when it saves.

## Tests

`cargo test` needs nothing else. For the tests against real servers, see `../testbed/`.
