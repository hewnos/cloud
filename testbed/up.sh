#!/bin/sh
# Starts the test servers and makes the made-up account "anna" on each.
# Safe to run again.
set -eu
cd "$(dirname "$0")"
docker compose up -d

wait_for() {
    n=0
    until curl -fsS -o /dev/null "$1" 2>/dev/null; do
        n=$((n + 1))
        if [ "$n" -gt 120 ]; then echo "$1 did not answer" >&2; exit 1; fi
        sleep 1
    done
}
occ() { docker compose exec -T -u www-data nextcloud php occ "$@"; }

n=0
until occ status 2>/dev/null | grep -q "installed: true"; do
    n=$((n + 1))
    if [ "$n" -gt 180 ]; then echo "Nextcloud did not finish installing" >&2; exit 1; fi
    sleep 1
done
wait_for http://127.0.0.1:18901/status.php
wait_for http://127.0.0.1:18902/.web/
# It answers when it asks for the password.
n=0
until curl -s -o /dev/null http://127.0.0.1:18903/dav/; do
    n=$((n + 1))
    if [ "$n" -gt 60 ]; then echo "the WebDAV server did not answer" >&2; exit 1; fi
    sleep 1
done

for person in anna ben; do
    if ! occ user:info $person >/dev/null 2>&1; then
        docker compose exec -T -u www-data -e OC_PASS=only-for-the-testbed nextcloud \
            php occ user:add --password-from-env --display-name "$person (made up)" $person
    fi
done
# Repeated runs of the tests sign in many times from one address.
occ config:system:set auth.bruteforce.protection.enabled --value=false --type=boolean >/dev/null
occ config:system:set ratelimit.protection.enabled --value=false --type=boolean >/dev/null

echo "Nextcloud  http://127.0.0.1:18901   anna / only-for-the-testbed"
echo "WebDAV     http://127.0.0.1:18903/dav/   anna / only-for-the-testbed"
echo "Radicale   http://127.0.0.1:18902   anna / only-for-the-testbed"
