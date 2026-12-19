# Hewn Search

The search engine Hewn's browser starts with, at https://search.hewnos.com/.
It is SearXNG (AGPL-3.0-or-later), unchanged, with Hewn's look and settings
on top. Everything here is mounted into the stock image; nothing is built.

| File | What it does |
|---|---|
| `compose.yaml` | SearXNG, pinned by digest. One process with 16 threads, no logs. |
| `settings.yml` | Hewn's settings over SearXNG's defaults: name, links, privacy and speed. |
| `templates/` | Hewn's page layout, front page, shared search form, About and Preferences header, browser search description, and logo. |
| `static/hewn/` | Theme styles, responsive filter controls, the Hewn mark, the Dusk wallpaper, and Inter and Manrope fonts (SIL OFL, licenses included). |
| `static/img/` | Tab and app icons, in place of SearXNG's. |

## Privacy

What the Privacy page promises (https://hewnos.com/privacy/#search), and what makes it true:

- Engines see this server, never the visitor: that is how SearXNG works.
- Searches are not kept: SearXNG keeps none, the web server it runs in
  (Granian) logs no requests by default, and `logging: driver: none`
  drops SearXNG's own error lines, which name blocked addresses.
  **The reverse proxy in front must not log requests either.**
- Pictures and site icons come through this server: `image_proxy`, `favicon_resolver`.
- SearXNG's own bot protection (limiter) is off; flood protection is at
  the front web server, as for the other SearXNG on that host. Turning
  the limiter on needs Valkey and a front server that passes
  `X-Forwarded-For`; the Privacy page would then need its line about
  bot protection back (see git history).
- `query_in_title: false`, `Referrer-Policy: no-referrer`.

## Run it

```sh
printf 'SEARXNG_SECRET=%s\n' "$(openssl rand -hex 32)" > .env
docker compose up -d       # listens on port 8899 (HEWN_SEARCH_PORT)
```

In production it runs in Docker on a container host, with its secret in
`.env` there. In front: nginx with `deploy/nginx-search.hewnos.com.conf`
(put the container host's address in place of `SEARCH_HOST`): no access
log, 30 searches a minute per visitor, certificate from certbot.
Locally, set `HEWN_SEARCH_URL=http://127.0.0.1:8899/` in `.env`.

After changing templates or static files, run `docker compose up -d --force-recreate searxng`
to refresh the mounted files and SearXNG's cached assets.

## Updating SearXNG

The templates in `templates/` are copies of the image's own with small
changes. Before moving the digest in `compose.yaml`, copy the new image's
versions out (`/usr/local/searxng/searx/templates/simple/`), apply the
same changes again, and look at the front page, results, Preferences and
a phone-width window in light and dark.

## License

SearXNG is AGPL-3.0-or-later. Because the templates are changed, people
using the service must be able to get this folder's source; the footer's
"Source code" link must point to it before the service is public.
