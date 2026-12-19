# Hewn feedback receiving service

Receives the reports that Hewn Feedback sends when a person presses Send (Feedback Send, format 1; approved by Igor on 2026-12-06, without a contact email field). Version 0.1.0. Installed on Hewn's server on 2026-12-07 and running there, reachable only from the machine itself until its name is set up.

The rule it is built around: a report carries only what the person saw on screen, and the service keeps nothing about who sent it.

## The request

`POST https://hewnos.com/v1/reports`, `Content-Type: application/json`, at most 64 KB:

```json
{
  "format": 1,
  "type": "problem",
  "about": "files",
  "title": "Files does not show a new folder",
  "happened": "I made a folder and it did not appear.",
  "expected": "The folder appears.",
  "details": [{ "name": "versions", "text": "Hewn OS 1.0.0-dev" }],
  "language": "en",
  "attempt": "0123456789abcdef0123456789abcdef"
}
```

| Field | Rule |
|---|---|
| `format` | `1` to `4` (see below) |
| `type` | `problem` or `idea` |
| `about` | the part of Hewn, as Feedback's word for it: lowercase letters, digits and `-`, at most 40 |
| `title` | one line, not empty, at most 200 characters |
| `happened` | not empty |
| `expected` | text, may be empty |
| `details` | a list of `{name, text}`; `name` is one of `versions`, `computer`, `recent-errors`, each at most once |
| `language` | a language tag such as `en` or `pt-BR` |
| `attempt` | 128 random bits as 32 lowercase hex digits, new for each report, the same when the same report is sent again |

Any other field, and any other detail name, is refused. That is on purpose: a changed client cannot add a serial number or an address of its own.

## Following a report (format 2)

Format 2 is format 1 with one more field that may be left out: `status_key`, 64 lowercase hex digits, the SHA-256 of a 64-character secret that only the sender's computer keeps. `status_key` with format 1 is refused as `unknown-field`; a wrong shape is refused as `status-key`.

- `POST /v1/reports/status`, body `{"secrets":["…"]}` (1 to 50, at most 8 KiB): answers `{"reports":[…]}`, one entry per secret in the same order, each `null` or `{"reference","state","reply","day"}`. The state is `new`, `open` or `done`.
- `POST /v1/reports/delete`, body `{"secret":"…"}`: answers `{"deleted":true}`, or 404 `not-found`.

The secret travels in the body, never in an address. The stored report holds the key, not the secret, and the team's page is told only whether a report is followed.

## Screenshots (format 3)

Format 3 is format 2 with one more field that may be left out: `pictures`, a list of 1 to 3 strings, each the standard base64 (with padding, without line breaks) of one PNG file. `pictures` with format 1 or 2 is refused as `unknown-field`. A request in format 3 may be up to 4,500,000 bytes; formats 1 and 2 stay at 64 KB.

The app writes each picture anew from pixels. The service does not trust that. It reads the file's structure, never its pixels (no image library runs here), and accepts only:

- the PNG signature, then the chunks `IHDR`, one or more `IDAT`, `IEND`, in that order, each with a correct checksum, and nothing after;
- 8 bits a channel, color type 2 (RGB) or 6 (RGBA), not interlaced;
- each side 1 to 1920 pixels, the file at most 1 MiB.

Text, time, color profile and every other chunk are refused. One refused picture refuses the whole report, and nothing is stored.

| Word | Meaning |
|---|---|
| `pictures` | Not a list of 1 to 3 strings. |
| `picture-encoding` | A string is not valid base64. |
| `picture-size` | A picture is larger than 1 MiB. |
| `picture-format` | Not a PNG of the form above. |

Pictures are kept beside the report as `HF-XXXXXX.1.png` and so on, readable only by the service's own account, with the same date as the report. The stored report says how many there are. They are deleted with the report, whoever deletes it, and are given out only to the team's page: `GET /team/reports/HF-XXXXXX/pictures/1`, as `image/png`. Nothing under `/v1` gives a picture back.

Reports with pictures have their own, lower limits (`HEWN_FEEDBACK_PICTURES_PER_MINUTE`, `HEWN_FEEDBACK_PICTURES_PER_DAY`), because pictures are what fills a disk. Over a limit the answer is the same 429 `busy`. The limit for the day is counted in memory and starts again when the service restarts.

The web server in front must let `/v1/reports`, and only that address, carry 4,500,000 bytes.

## Text files (format 4)

Format 4 is format 3 with one more field that may be left out: `texts`, a list of 1 to 3 objects `{"name","text"}`. `texts` with formats 1 to 3 is refused as `unknown-field`. Without pictures a request in format 4 may be up to 500,000 bytes; with pictures, 4,500,000.

- `name`: 1 to 64 of `A-Z a-z 0-9 . _ -`, not starting with a full stop, different from the other names in the report without regard to case. It is a label. The texts are stored inside the report's own file, so a name is never used as a path.
- `text`: not empty, at most 65,536 bytes, no control characters other than newline and tab (no carriage return either).

| Word | Meaning |
|---|---|
| `texts` | Not a list of 1 to 3 `{name, text}`. |
| `text-name` | A name breaks the rule above, or two are the same. |
| `text-size` | A text is empty or larger than 65,536 bytes. |
| `text-characters` | A text holds a control character. |

The app screens a text file before sending it. The service treats it as untrusted all the same: it is flagged like the rest of the report, never rewritten, and shown to the team as plain text only. A report with text files counts under the same lower limits as one with pictures.

## How long pictures and text files are kept

90 days after a report is marked handled (state `done`), its pictures and text files are removed; the report itself stays, with a `removed` entry saying how many of each went and on which day. A report opened again starts the count over when it is handled again. The service looks once at its start and then every hour.

## The answer

| Status | Body | Meaning |
|---|---|---|
| 201 | `{"reference":"HF-7K2M9Q"}` | Stored. The same `attempt` within a day gets the same reference and is stored once. |
| 400 | `{"error":"WORD"}` | Refused; the word names the field (`title`, `detail-name`, `unknown-field`, `not-json` and so on). |
| 413 | `{"error":"too-large"}` | More than 64 KB, or more than the limit of formats 3 and 4 (see below). |
| 415 | `{"error":"not-json"}` | The content type is not `application/json`. |
| 429 | `{"error":"busy"}` | Too many reports just now; `Retry-After` says how many seconds to wait. |
| 500 | `{"error":"storage"}` | The report could not be stored. |

There are no redirects and no cookies. `GET /v1/health` answers 200 for monitoring.

## What is kept

One file per report, `reports/YYYY-MM-DD/HF-XXXXXX.json`, readable only by the service's own account:

```json
{ "reference": "HF-7K2M9Q", "day": "2026-12-07", "flags": [], "report": { ... } }
```

- The report is stored as it arrived. Nothing is rewritten or removed.
- `flags` tell the person triaging what to look at: `email-address`, `network-address`, `link`, `control-characters`.
- The day (UTC) is kept, not the time. The file's own date is set to the start of the day.
- The `attempt` is not in the stored report. It is kept beside it in `attempts`, with the hour, for one day.

What is not kept, anywhere: the sender's address. The service listens on the machine itself and is never told it. The web server in front must not log requests for this site and must not pass the address on; `deploy/Caddyfile` is the starting point for that.

Known limits, to settle when the server exists:

- The limit on reports per minute is for everyone together, because the service does not know senders apart. A limit per sender, if wanted, belongs in the web server, held in memory only.
- A day's folder carries the time of its last change, which is the time the day's last report arrived.
- Reading and answering reports (triage) is not built. Today that means reading the files.

## Running it

```
cargo build --release
HEWN_FEEDBACK_DIR=/tmp/reports HEWN_FEEDBACK_LISTEN=127.0.0.1:8787 target/release/hewn-feedback-server
```

| Setting | Default |
|---|---|
| `HEWN_FEEDBACK_LISTEN` | `127.0.0.1:8787` |
| `HEWN_FEEDBACK_DIR` | `/var/lib/hewn-feedback` |
| `HEWN_FEEDBACK_PER_MINUTE` | `30` |
| `HEWN_FEEDBACK_PER_DAY` | `2000` |
| `HEWN_FEEDBACK_ASKS_PER_MINUTE` | `120` |
| `HEWN_FEEDBACK_PICTURES_PER_MINUTE` | `6` |
| `HEWN_FEEDBACK_PICTURES_PER_DAY` | `200` |

`deploy/hewn-feedback.service` runs it under systemd with its own account and no network beyond the machine itself.

## Tests

`cargo test` checks the rules above one by one (`src/report.rs`), storing once per attempt and across a restart (`src/store.rs`), and the service over HTTP (`tests/http.rs`).

## License

AGPL-3.0-or-later, as all of Hewn's server software.

## For the team's page

When `HEWN_FEEDBACK_TEAM_KEY` is set (32 characters or more), Mission Control can read and delete reports at `/team/reports`, with `Authorization: Bearer KEY`. Without a key these addresses do not exist. The web server passes on only `/v1/reports` and `/v1/health` from outside, so the team addresses are reached from this machine or a private network only.
