# Hewn cloud

Hewn's server software (the `hewnos/cloud` repository). Everything here is optional for a Hewn computer: nothing is contacted unless the person switches it on.

- `feedback/`: the feedback receiving service, for Feedback's Send button.
- `contact/`, `control/`, `count/`, `forum/`: the contact form, Mission Control, page counting and the forum's setup.
- `search/`: Hewn Search at search.hewnos.com, SearXNG with Hewn's templates, styles and settings.
- `sync/`: a library that keeps calendars, contacts and files in step with a server people already have, such as Nextcloud. In development. `testbed/` holds the servers it is tested against.
- `server/`: the server's own web server and firewall settings. Kept private, not in this repository; the `deploy/` folder of each service shows its part.

License: AGPL-3.0-or-later, except `sync/`, which is GPL-3.0-or-later so that Hewn OS can use it.
