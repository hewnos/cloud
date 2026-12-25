# hewn-sync

A Rust library that keeps calendars, contacts and folders of files in step with a server people already have, such as Nextcloud, through the open standards CalDAV, CardDAV and WebDAV. It is made for Hewn OS; other programs may use it too. License: GPL-3.0-or-later, see `LICENSE` (the rest of this repository is AGPL-3.0-or-later).

**In development.** No released program uses it yet, and the interface can still change. It is tested against Nextcloud, Radicale and a plain WebDAV server (Apache). Keep a backup of what you try it with.

**Do not sync a folder on a USB stick or another disk that can be pulled out yet.** Several ways to lose a file on the server when that happens were found and repaired in December 2026. One case is still open: once, after a real FAT32 stick was cut off some seconds after a sync had ended, twelve files on it had the right name and size but older contents, and the next sync sent those to the server. It did not happen again, and it is not known yet whether the stick or this library is at fault.

The part for files has to be asked for: `features = ["files"]`. Without it the library is for calendars and contacts, and nothing of that part is compiled.

It has no user interface, writes no log and stores no password. It starts no threads of its own; ureq uses one for each name lookup. Calls block, within time limits, and can be cancelled.

## What it does

- Finds an account's calendars and address books from the address a person types. An address copied from Nextcloud's web page works too.
- Signs in to Nextcloud through the web browser, so the program gets a password of its own and never sees the person's real one.
- Lists what changed since the last time, reads items, and writes or removes one only if nobody else changed it meanwhile.
- Keeps a folder and a calendar or address book the same, with one `.ics` or `.vcf` file for each item (`sync_folder`).
- Keeps a folder with files of any type, and folders in it, the same as one on the server (`sync_files`).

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
- An item is known by its UID as well as by its name. A renamed file stays the same item, also when files exchange their names. A server may give items names of its own, or new names later. Two different items with one file name stay two. Another item saved over a file removes the item that was there, and counts as a removal. The same goes for the server: when a name there belongs to another UID now, or to none, the item that had it counts as removed. If nothing but the UID differs, it is still the same item: some servers change UIDs.
- Changed on both sides: the folder gets the server's version, and this computer's is kept as a copy until `settle` is called (this one, the server's, or both).
- A removal on the server moves the file here to a folder beside the state, where it stays for thirty days (`removed_files`, `put_back`).
- Every version that a sync replaces here is kept for thirty days too (`replaced_files`), and so is a conflict's copy after `Settle::Theirs`. Nothing is deleted because the server is thought to have it: a server can be restored from a backup and lose it again. There is a limit: of each file the ten latest versions that came from the server, and five thousand files or half a gigabyte, for removed and for replaced files each. The oldest go first, and the server's versions before those written here; what was removed within a day always stays; `Status::copies_dropped` says when that last happened.
- An item counts as saved only when the server was seen to have it. Until then it is never removed here. If the server has something else with another UID under its name by then, ours is kept as a conflict: it may be somebody else's. An item the server says it takes and never has is sent five times, then once a month (without a UID, five times only).

What needs an answer first; until then nothing is done:

- Many removals (`ManyRemovals`): all of two or more, more than half of three or more, more than a quarter of five or more, or fifty. Removals within a day count together. Also any removal here that the server did not name although it can, as after it was restored from a backup. `Answer::Remove` holds for the items in the question and no others; for one that the server could not tell of then, it may be asked again. `Answer::Restore` holds for each item until it is back.
- Another folder (`OtherFolder`): the folder has a small hidden file, `.hewn-sync`, with a number that the state has too. If it is missing, different or older, the drive may not be connected or the folder was put back from a backup. With `Answer::UseThisFolder` the two sides are compared anew and nothing is removed. Never answer that without asking: with a drive away it fills the empty place. The same answer takes over a folder that belongs to another collection (`FolderTaken`).

An item the server cannot give out is not replaced or removed there for a week (see below) after the first failure, since nobody can say what would be lost. Until then it is in the problems (`not-delivered`). After that an edit or a removal made here goes there, and the server's version goes without a copy. If its tag changed as well, it stays as it is and is reported until the server gives it out.

What is left out is in `Report::problems` and `Status::problems`, and does not stop the rest: half a file, several contacts in one file, an item the server refuses or does not keep, a link in a file's place. Look at them besides `last_success`. Such items are tried again at each sync. After ten failures in a row a sync leaves the other items that failed before, or were never asked for, for the next time and ends with an error; each time others come first. So with more than ten items that the server can never give out, every sync ends with an error and `last_success` stands still, though all else is in step: show the problems too. Some edits wait too when new items there could not all be read, since the item may be among them under another name: of items removed elsewhere, of items sent from here that the server was never seen to have, of items whose name there is another one's now, and of contacts that just got a UID. They are sent after a week of looking: only syncs count that reach the server and stop at no question, and between two of them a day at most. A computer that syncs once a week sends them at the seventh sync after the first. The item may be there twice after that; a server that refuses a second UID refuses it at each sync, which is said. Files that are new here do not wait.

An item that got another name there and was not read yet goes to the removed files here at once and comes back when it is read. If the server never gives it out, that file goes after thirty days as any other. While an item that failed before is gone on the server and something about it is still to be done here, each sync reads the whole list.

On the disk:

- A file is replaced by exchanging it with the new one, and only then is the old one looked at. If it holds an edit nobody has, it becomes a conflict copy. The same goes for removing.
- File names come from the server's names but hold only letters, digits, `-`, `_` and `.`. Files made here keep their names.
- Local edits are found by content, not by time. Line ends do not count.
- `status`, `conflicts` and `removed_files` read what is stored and contact nobody. `stop_syncing` takes a collection out of sync and never leads to removals on the server. What is kept beside the state then stays until `delete_copies` is called.

A run that changes nothing writes nothing to the folder. After the computer's clock jumped, the thirty days start again.

Not there yet: making or renaming calendars, and a push from the server when something changes.

## How a folder of files is synced

`Client::files` gives the address of all of an account's files, `Client::folder` what is in a folder. `sync_files` keeps one of them and a folder here the same, in full: every file is on this computer. What is said above holds here too: the questions, the mark in the folder, conflicts, what is kept and for how long. The same functions show and settle it all (`status`, `conflicts`, `settle`, `removed_files`, `replaced_files`, `put_back`, `stop_syncing`, `delete_copies`); files are named by their path in the folder.

What is different:

- Every byte counts, line ends too. Whether a file changed is seen by its size, times and number on the disk; only one that looks different is read.
- What was renamed or moved on one side is moved on the other (`Report::moved`). What is in doubt is removed and sent again.
- A folder goes only when it is empty. If something not synced is still in it here, it stays (`not-empty`). On the server it is looked at right before; what somebody puts there in that very moment goes with it, to the server's trash if it has one.
- New files and folders from the server get the permissions the account gives to any new file, so others on the computer may read them. (Calendars and contacts can be read by the person only.)
- In a folder on the server that may only be read, a removed file comes back, and an edited or new one is a problem (`forbidden`) and stays here.
- Where a file and a folder have one name, the server's keeps it and the other gets a number.
- Links, pipes and other drives inside the folder are left alone, and nothing is written through a link. Files of the moment are not synced: `.part`, `.crdownload`, `.swp`, `.~lock.…#`, `~$…`, `.nfs…`, `.Trash-…`.
- A new version of a file keeps the permissions of the old one. Permissions, owners and extended attributes are not synced; the time of the last change is.
- Files over ten megabytes (`Options::piece`) go to Nextcloud in pieces. A broken transfer goes on where it stopped, in both directions. A transfer may take any time, but not stand still longer than `Options::request_timeout`.
- Kept versions take a tenth of the disk at most, ten for each file, and make way when the disk is nearly full, but not those of the last day. Conflicts stay, and so does what the server was never seen to have.
- A file that does not fit, here or on the server, is a problem of its own; smaller ones go on. The run then ends with `Disk(StorageFull)` or `ServerFull`.

Good to know:

- The first sync reads every file that is on both sides already, from the server as well.
- A file that is written all the time, such as a disk of a virtual machine, is reported as `changed-meanwhile`. Where a large file goes in pieces (Nextcloud), it is never put together from two versions. Elsewhere, and for a small file, a half written version may be sent; the next sync sends it again.
- On a disk that takes `Readme` and `readme` for one name (FAT, exFAT, many network folders) only one of them can be here. The other is reported as `unusable-name` and stays as it is on the server. Tried on a real USB stick with FAT32 and exFAT, and with a stand-in for such a disk (`--features pretend-fat`).
- What is done against a disk that is pulled out: before anything is noted as saved, and before anything counts as removed here, the disk has to show by a write that it is still there. On disks where an fsync of a folder is not known to be enough, FAT and exFAT among them, all of the disk is written out. Tried with a real stick and with disks in a file (FAT32, exFAT, ext4), cut off right after each thing a sync can do, and with the stick also in the middle; for what is open, see the top. Put sticks away properly all the same.
- After such a stick is put in again, every file on it is read once, and a folder that was renamed meanwhile is moved file by file. If one of its files was edited on another computer as well, both versions stay.
- FAT32 keeps times in steps of two seconds. A large file that is changed twice within that time without changing its length, while it is sent, may be put together from two versions; the next sync sends it again.
- `ManyRemovals` also comes when nearly all files have other contents on the server: all of five or more, or more than half and at least twenty. `Answer::Remove` takes the server's, `Answer::Restore` sends the ones here over them. Both hold for the versions of the question and no later ones. The other way there is no question: many files changed here at once are sent.
- On a plain WebDAV server every folder is listed at each sync, and a file that was sent is read back once: such a server does not say what its version is. If a server gives no tags at all, every file is fetched at each sync and an edit made here is not sent (`no-versions`): nobody could tell what it would replace. A server that gives two versions one tag is believed.
- A copy of a file that lies more than some thousand letters deep is kept, listed and put back in a folder `deep-…` in place of its own. Take such a conflict from `conflicts`, not from the report, to settle it.
- Nextcloud's end-to-end encrypted folders are left alone (`encrypted`).

`docs/file-sync.md` in this repository has the plan and what was found out about servers.

## What servers really do

- Nextcloud accepts a sync token from the future and says that nothing changed. This happens after a server is restored from a backup. A new token without any change therefore leads to reading the whole list.
- Nextcloud reports an item as removed when it was removed and made again under its name. Every item reported as removed is therefore looked for before it counts as gone. If the server leaves it out of that answer, or gives an error for this one inside an answer that is otherwise good, it does count as gone: its file goes to the removed files and comes back with the next whole list, after a week at most.
- Nextcloud also reports the names of the copies in its trash as removed. Ignore names you do not know.
- Nextcloud and Radicale refuse a second item with the same UID (409).
- Nextcloud takes a file with several contacts as one item; Radicale refuses it (400). This library does not send one.
- Radicale changes the order of lines when it saves.
- Items should keep their UID. Most servers see to that; this library makes the best of one that does not, but an item can be there twice, never lost: when a server changes or drops UIDs and the item is edited, here or elsewhere, or a conflict about it is settled with `Settle::Mine`, or a new item was sent and the answer was lost. Several edits elsewhere within a day can also bring the question about many removals; "put them back" then doubles them.
- An item without a UID, contact or calendar entry, is known by its contents alone. Moved, renamed or sent unnoticed it is found again; if it is also edited in the same moment, it can be there twice. Two with the same contents stay two, but nothing tells them apart: which file belongs to which may change, and `Settle::Mine` leaves the server's version alone if another file here has just the contents of the copy. The same can happen with a UID when the server gave an item another name and fails when asked for it just then.
- A server whose tags only count can use a tag again after it was restored from a backup, for other contents. This library sees that only when the item is changed or removed here: then the server's version is read first and goes to `replaced_files`. Until that, or a change there, the two sides differ.

## For programs that use it

- Show each question. While one is open, nothing is synced.
- Read `conflicts`, not only the report: after an error there is no report.
- `AlreadyRunning`: try again a little later.
- `PasswordInLog`: at log level trace, `ureq_proto` writes every byte that is sent, the password too. The library then sends nothing. Leave `ureq_proto` out of the program's trace log.
- One state path for each collection, outside the folder, and never used again for another.
- Call `stop_syncing` when an account is removed; do not just delete the state. Without `keep_files` it also removes the folder itself when nothing is left in it.
- Show `replaced_files` too, as earlier versions and not as a warning: most are simply out of date. After a server was restored from a backup, an edit made here may be only there.
- `Error::State`: the state is damaged. It must be deleted to go on, and the sync then starts anew without a question. Items removed elsewhere meanwhile come back, on the server and on every computer. Tell the person.
- After `Answer::UseThisFolder`, edits not sent yet are in the conflicts, and items whose removal was not sent yet come back.
- A server with a new address is another collection: `stop_syncing`, a new state path, and then the answer to `FolderTaken`.
- After a long time away one ordinary removal can bring the question, when the server has forgotten the token.

About the folder, for people and for programs that work in it:

- Moving a file away removes its item for everybody. So does moving it into a folder inside the folder, giving it another ending, or starting its name with a dot.
- When watching the folder for changes, ignore names that start with `.hewn-sync`.
- Files are exchanged for new ones, not written over: open a file again after a sync. Calendar entries and contacts from the server can be read by the person only.
- To save a file, write the whole of it under another ending and rename it.
- A newer version of an invitation has the UID of the first. Saved beside it, it is refused by most servers (`status` in the problems); it has to replace the first file.

## Tests

`cargo test --features files` needs nothing else; without the feature the tests for files are left out. `HEWN_SYNC_SEEDS=400` makes the random test longer. `cargo test --features files --test folder -- --ignored --test-threads=1 r3_`, and `cargo test --features files --test files -- --ignored --test-threads=1` for files, stops a sync at every step and lets every call to the disk fail once; it needs `strace` and takes a while. For the tests against real servers, see `../testbed/`.

What no test can show: servers that ignore `If-Match`, and real power cuts.
