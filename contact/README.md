# hewn-contact-server

Takes the contact form of hewnos.com and hands each message to a
[Postal](https://docs.postalserver.io) mail server through its HTTP API
(`POST /api/v1/send/message` with `X-Server-API-Key`), as one email to
Hewn with the sender's address as Reply-To.

- `POST /contact/send`, `application/x-www-form-urlencoded`, at most 16 KB.
  Fields: `name` (may be empty), `email`, `topic` (one of `general`,
  `press`, `hardware`, `help`, `website`), `message` (10 to 5000
  characters), and `company`, which people never see: a form with it
  filled in is answered as sent and dropped.
- The first valid submission returns a verification form with a six-digit
  challenge. The browser resubmits the message with `challenge` and `answer`
  to the same endpoint. A code is valid for one attempt and 15 minutes,
  only for the original message and sender. A failed check returns a new
  code and preserves the form fields. Only verified messages count toward
  the sending limits or reach Postal.
- The service holds up to 4,096 pending checks in memory. Each contains
  a random ID, an expiration time, and a digest of the expected submission.
  A restart invalidates pending codes. Run one service instance so both
  requests reach the same process.
- The final answer is `303` to a page of the website: `/contact/sent/`,
  `/contact/incomplete/`, `/contact/busy/` or `/contact/problem/`.
- Nothing is written to disk. The log gets one line when Postal could
  not be reached or refused, without the message or the address.
- It is not told who sent a form: Caddy passes the request on without
  the sender's address, and the limits (5 a minute, 200 a day) count
  everyone together.

Settings are in the environment; `src/main.rs` lists them, and
`deploy/contact.env.example` shows the file the unit reads. The key
belongs only in `/etc/hewn/contact.env` on the server.

    cargo test
    cargo build --release
