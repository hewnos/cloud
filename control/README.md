# Hewn Mission Control

The Hewn project's own page: read feedback reports, mark them, write
notes, delete them, and see whether the project's services answer.

- **Sign-in** is with GitHub, and only for accounts in the list. An
  owner puts an account there by name, or approves a request. Signing in
  alone lets nobody in. The page learns a person's GitHub account name
  and number, nothing else, and asks GitHub for no permissions.
- **Levels**: contributor (sees service state), support (also reads
  reports, marks them, writes notes), maintainer (also deletes reports),
  owner (also decides who is in the list). One account, named in the
  settings, is always an owner.
- **No scripts.** Plain HTML and one style sheet, made by this program.
- **Built to be split up.** It reads nothing from another service's
  disk. Reports come from the feedback service over its team addresses
  (`/team/reports`, with a key), and services are watched by asking
  their addresses. Any of them can move to another server by changing an
  address in the settings.

What it keeps, in its own folder: the list of people (`people.json`),
what the team marked on reports (`marks.json`) and a record of what was
done here (`activity.log`). Sign-ins are held in memory and end after 12
hours or when the service restarts.

## Try it

    cargo test
    cargo run --example preview -- 127.0.0.1

The preview uses a pretend GitHub where you choose who you are, and
made-up reports. Open http://127.0.0.1:8790/.

## Put it on a server

1. In GitHub, create an OAuth app for the organization with the callback
   `https://control.hewnos.com/sign-in/back`. Note its client ID and
   make a client secret.
2. Give the feedback service a team key (`HEWN_FEEDBACK_TEAM_KEY`, from
   `openssl rand -hex 32`) and restart it.
3. Write `/etc/hewn/control.env` from `deploy/control.env.example`.
4. Install the program as `/usr/local/bin/hewn-control-server` and
   `deploy/hewn-control.service`, then add `deploy/Caddyfile` to the web
   server.

Settings are listed at the top of `src/main.rs`.
