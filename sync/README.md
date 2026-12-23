# hewn-sync

A Rust library that keeps calendars and contacts in step with a server people already have, such as Nextcloud, through the open standards CalDAV and CardDAV. Hewn OS uses it; other programs may too. License: GPL-3.0-or-later (the rest of this repository is AGPL-3.0-or-later).

It has no user interface, writes no log and stores no password. It starts no threads of its own; ureq uses one for each name lookup. Calls block, within time limits, and can be cancelled.

## What it does

- Finds an account's calendars and address books from the address a person types. An address copied from Nextcloud's web page works too.
- Signs in to Nextcloud through the web browser, so the program gets a password of its own and never sees the person's real one.
- Lists what changed since the last time, reads items, and writes or removes one only if nobody else changed it meanwhile.
- Keeps a folder and a calendar or address book the same, with one `.ics` or `.vcf` file for each item (`sync_folder`).

Try it: `cargo run --example look -- cloud.example.com`

## Security rules

- Encrypted connections only. Plain http can be allowed for tests, and then only to this computer itself.
- The password goes only to the host the person typed, and to others they agreed to. Redirects, lists and sign-in pages that point elsewhere are an error naming that host.
- Certificates: the system's trusted ones. For any other, the error holds its fingerprint and names, so a program can ask the person about that one certificate. A yes counts for that host only, and stays good when the certificate expires. Nothing accepts every certificate.
- Answers, items, lists and XML depth have limits. XML with a document type is refused.
- Errors never hold a password, a token or an address beyond the host name.
- Items are passed on as they are, including what this library does not know.

Not supported: Digest sign-in, proxies, client certificates, and finding a server from an e-mail address.

## How a folder is synced

The state (sync token, tags, a hash of each file, and what was decided about it) is in a file of its own, wherever the caller wants it, never in the folder.

What goes where:

- A change on one side goes to the other. A change wins over a removal.
- An item is known by its UID as well as by its name. A renamed file stays the same item, a server may give an item a name of its own, and two different items with one file name stay two.
- Changed on both sides: the folder gets the server's version, and this computer's is kept as a copy until `settle` is called (this one, the server's, or both).
- A removal on the server moves the file here to a folder beside the state, where it stays for thirty days (`removed_files`, `put_back`).
- An item counts as saved only when the server was seen to have it. Until then it is never removed here, and a version that is replaced is kept (`replaced_files`). An item the server says it takes and never has is sent five times, then once a day.

What needs an answer first; until then nothing is done:

- Many removals (`ManyRemovals`): all of two or more, more than half of three or more, more than a quarter of five or more, or fifty. Removals within a day count together. Also any removal here that the server did not name although it can, as after it was restored from a backup. `Answer::Remove` holds for the items in the question and no others. `Answer::Restore` holds for each item until it is back.
- Another folder (`OtherFolder`): the folder has a small hidden file, `.hewn-sync`, with a number that the state has too. If it is missing, different or older, the drive may not be connected or the folder was put back from a backup. With `Answer::UseThisFolder` the two sides are compared anew and nothing is removed. Never answer that without asking: with a drive away it fills the empty place. The same answer takes over a folder that belongs to another collection (`FolderTaken`).

What is left out is in `Report::problems` and `Status::problems`, and does not stop the rest: half a file, several contacts in one file, an item the server refuses or does not keep, a link in a file's place. Look at them besides `last_success`. Such items are tried again at each sync.

On the disk:

- A file is replaced by exchanging it with the new one, and only then is the old one looked at. If it holds an edit nobody has, it becomes a conflict copy. The same goes for removing.
- File names come from the server's names but hold only letters, digits, `-`, `_` and `.`. Files made here keep their names.
- Local edits are found by content, not by time. Line ends do not count.
- `status`, `conflicts` and `removed_files` read what is stored and contact nobody. `stop_syncing` takes a collection out of sync and never leads to removals on the server. What is kept beside the state then stays until `delete_copies` is called.

Not there yet: files and photos, making or renaming calendars, and a push from the server when something changes.

## What servers really do

- Nextcloud accepts a sync token from the future and says that nothing changed. This happens after a server is restored from a backup. A new token without any change therefore leads to reading the whole list.
- Nextcloud reports an item as removed when it was removed and made again under its name. Every item reported as removed is therefore looked for before it counts as gone.
- Nextcloud also reports the names of the copies in its trash as removed. Ignore names you do not know.
- Nextcloud and Radicale refuse a second item with the same UID (409).
- Nextcloud takes a file with several contacts as one item; Radicale refuses it (400). This library does not send one.
- Radicale changes the order of lines when it saves.

## For programs that use it

- Show each question. While one is open, nothing is synced.
- Read `conflicts`, not only the report: after an error there is no report.
- `AlreadyRunning`: try again a little later.
- One state path for each collection, outside the folder, and never used again for another.
- Call `stop_syncing` when an account is removed; do not just delete the state.

## Tests

`cargo test` needs nothing else. `HEWN_SYNC_SEEDS=400` makes the random test longer. `cargo test --test folder -- --ignored --test-threads=1` stops a sync at every step and lets every call to the disk fail once; it needs `strace` and takes a while. For the tests against real servers, see `../testbed/`.

What no test can show: servers that ignore `If-Match`, and real power cuts.
