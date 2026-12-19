# The Hewn forum

forum.hewnos.com is Discourse (https://www.discourse.org, GPL), installed
the standard way with its Docker installer in `/var/discourse`, behind the
server's Caddy.

- `app.yml`: the container's settings, as `/var/discourse/containers/app.yml`
  (there with the real mail details; here with placeholders).
- `Caddyfile`: the block for `server/Caddyfile`.
- `theme/`: Hewn's colors and shapes as a Discourse theme.

Docker needs the server's firewall to let containers out; see the forward
chain in `server/nftables.conf`. That file replaces only its own table on a
reload, so Docker's tables stay.

After changing `app.yml`: `cd /var/discourse && sudo ./launcher rebuild app`
(the forum is away for some minutes).

## Mail design and wording

`mail/template.html` and `mail/mail.css` are the look of every message the forum sends;
`mail/texts.rb` holds the words of the account messages. To apply them, copy the `mail`
folder to `/var/discourse/shared/standalone/tmp/mail` on the server and run
`mail/apply.rb` with the rails runner (see above). No rebuild is needed. To go back to
the forum's own look, empty the settings `email_custom_template` and `email_custom_css`.
