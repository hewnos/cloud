# File sync: plan and progress

In development. `hewn-sync` keeps calendars and contacts in step already; this adds files.

## What it does

A person picks folders on their server and a place for each on the computer. Every file in them is on the computer in full, so all programs can open them and they are there without a connection. Showing files that download when opened may come later.

## Rules

The same as for calendars and contacts, and for the same reasons:

- A change on one side goes to the other. A change wins over a removal.
- Changed on both sides: both versions stay, and the person chooses.
- Nothing is deleted for good at once. What a sync removes or replaces here stays for thirty days, or until its room is needed: a tenth of the disk at most, ten versions of a file, and less when the disk is nearly full. Then the oldest goes first, but never a conflict or a version written here that the server was not seen to have.
- Many removals need an answer first. So does a folder that is not the one from the last time.
- The server's version is replaced only if it is the one this computer knows (`If-Match`).
- Links, pipes and devices are left alone, and nothing is ever written through a link.

## What is different with files

- Contents are never whole in memory: they stream between the disk and the connection.
- A transfer has no limit in total, only on standing still.
- Folders are inside folders. The server's tag of a folder changes when anything in it does, so only folders with a new tag are listed.
- A file or folder that was renamed is known by the server's own number for it, or here by the file's number and contents, and is moved, not sent again.
- A folder is removed only when everything in it was known and is gone, and it is empty. Its files go one by one, each with a check of its version.
- Files are looked at for changes by size and times first, and read only when those differ.
- Names that the other side cannot have are reported and left alone. So are names that differ only in case where the disk here takes them for one: the first of them is synced. Letters with accents, written as one sign or as two, count as the same name, and the file here takes the server's way.
- If nearly all files have other contents on the server at once, that is a question too: another account behind the same address, an old backup, or files made unreadable by a bad program.

## What servers really do

A plain Apache 2.4:

- It gives no tag for what was sent, so the file is read back once to know its version.
- Within a second of a change its tags are weak (`W/`) and match nothing. Sending over such a file waits for the next sync.
- Its folders say nothing of what changed deep inside, so all are listed each time.

Nextcloud 34:

- It checks `If-Match` for sending, moving and removing a file. For a folder it answers 412 whatever the tag is, right or wrong; the `If` header is no better.
- A move keeps a file's tag and number. Removing goes to the trash.
- A folder's tag changes when something deep inside it does. Plain WebDAV servers do not do this, so their folders are all listed each time.
- Pieces of a file go into a folder under `uploads` and are then moved to their place. `If-Match` is about the pieces there; `If: <address> (["tag"])` guards the file. A wrong total is refused (400), and pieces that arrived can be listed after a break.
- Names it refuses: with a backslash or a line break and those ending in `.part` (400), `.htaccess` (500).

## Steps

- [x] 1. The server side of files: find an account's files, list a folder, get and send a file as a stream, make a folder, move, remove. Tests against a server that misbehaves and against Nextcloud.
- [x] 2. Many files at once: measure where the time goes and write to the disk less often without losing safety. This helps calendars and contacts too. (Nearly all of it was waiting for each file to be safe on the disk. Fifty are written and started at once now, then waited for: 1,000 new items take 1 s instead of 41 s on a busy computer.)
- [x] 3. The state for a tree of folders, and the looking for changes on this computer. (`tree.rs`: a journal with a hash for each line, so a large tree is not written anew each time.)
- [x] 4. Deciding: one function without disk or network from (known, here, there) to what is to be done, tested with every combination. (`plan.rs`: 6,750 combinations and random trees.)
- [x] 5. Doing it, with every stop and every disk fault tested, as for calendars.
  - [x] The engine (`filesync.rs`), with tests at random for two computers.
  - [x] Every stop (365) and every disk fault (221).
  - [x] What programs call: conflicts, settling, putting back, stopping: the same functions as for calendars.
  - [x] Against real Nextcloud.
- [x] 6. Renames and moves on both sides. (`moves.rs`. What is in doubt is removed and sent again.)
- [x] 7. Room: the limit for kept versions, a full disk, a full server. (`room.rs`, tried on a real disk of 20 MB.)
- [x] 8. Large files in pieces, which go on where they stopped, in both directions.
- [ ] 9. The last checks.
  - [x] Two computers at random against real Nextcloud and a plain WebDAV server (Apache).
  - [x] What the README says about files.
  - [x] An independent review: four readings on 2026-12-23, the last one "yes".
  - [x] The long runs on the newest version (on 2026-12-24): 400 random runs with kills and 800 without, every step cut off, every call to the disk failing once, Nextcloud, Apache.
  - [ ] A real USB stick with FAT32 and exFAT. Pulled out again and again on 2026-12-24. Repaired since: the system tells an error in writing only once; a FAT disk that is gone shows empty folders; what was sent, and what was the same on both sides, was not yet safe on the disk; on FAT and exFAT a renamed file is not safe until the whole disk is written out. Open: once twelve files had older contents after a cut, the reason is not known.
  - [x] A second independent review, of these repairs (2026-12-24): eight findings on files, five on calendars and contacts. All repaired but one on calendars: hidden half files stay when somebody goes back to an older version of this library in the middle of a sync.
  - [ ] A network folder, and a real power cut.
