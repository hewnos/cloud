# Hewn page view counting service

Counts page views of hewnos.com on the server and passes them to an analytics service (Matomo). Version 0.1.0. Installed on Hewn's server on 2026-12-12.

The rule it is built around: Hewn may know how many people read a page, and never who.

## How it works

The web server tells this program about each request it answered, as one JSON line over UDP on the machine itself (`deploy/Caddyfile`). Nothing runs in the visitor's browser: no script, no cookie, no picture loaded from elsewhere. The visitor's browser never talks to the analytics service.

A request is counted when it is a `GET` for a page of the site that was answered with 200 and HTML, from a browser that names itself.

A request is not counted at all when the browser says it does not want to be tracked (`Sec-GPC: 1` or `DNT: 1`).

## What is passed on

| What | Detail |
|---|---|
| The page | Its address, without anything after `?` or `#`. |
| Where the person came from | The referring address, without anything after `?`, and not when it is the site itself. |
| The browser's description | The `User-Agent` line, which the analytics service uses to tell browsers and systems apart and to leave out robots. |
| A visitor number | 16 hex digits, the same for one visitor during one day (UTC). |
| The place | Country, region, town and the town's own position (two decimals), looked up on this machine. Only with an access token, and only what the list knows. |
| A download | When the request is for an install image or an archive, it is passed on as a download. |

The visitor number is the start of SHA-256 over a random value, the visitor's network address and the browser's description. The random value lives in memory only, is replaced every day and at every start, and is never written down. So a number cannot be turned back into an address, and the same person is someone else the next day.

## What is never kept or passed on

- The visitor's network address. It is used for the visitor number and to look up the place, both here, and dropped. The analytics service sees this server's address on every view.
- Cookies, screen sizes, fonts, or anything else read from the device.
- Anything typed into a form. The feedback and contact addresses are not pages and are not counted.

This program writes nothing to a disk. Its journal lines say only that it started and, now and then, how many views could not be passed on.

## Settings

| Setting | Default |
|---|---|
| `HEWN_COUNT_LISTEN` | `127.0.0.1:8790` (UDP) |
| `HEWN_COUNT_HOST` | `hewnos.com` |
| `HEWN_COUNT_SERVICE` | none: nothing is passed on |
| `HEWN_COUNT_SITE` | the site's number at the analytics service |
| `HEWN_COUNT_TOKEN` | the analytics service's access token; without one no place is passed on |
| `HEWN_COUNT_PLACES` | the list of places; without one no place is looked up |

## The list of places

DB-IP's free city list (IP Geolocation by DB-IP, https://db-ip.com, CC BY 4.0, credited on the website's Privacy page). `deploy/hewn-count-places` fetches the month's list and `hewn-count-places.timer` runs it on the 5th. The list names regions in English without codes; `src/regions.tsv` (from the iso-codes project, LGPL-2.1-or-later) supplies the code where the name matches, which covers US states and many others, and the region is left out where it does not.

When the analytics service is slow or away, views are dropped. The website never waits.

## Tests

`cargo test` checks what counts as a page view, that no address or question part gets through, the visitor number's one-day life, and the request the analytics service receives.

## License

AGPL-3.0-or-later, as all of Hewn's server software.
