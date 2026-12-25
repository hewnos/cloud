# Test servers

Nextcloud, Radicale and a plain WebDAV server (Apache) in containers, with made-up accounts, for testing sync. They listen on 127.0.0.1 only. The passwords in this folder protect nothing: do not use this setup for real data.

    ./up.sh      start, and make the accounts "anna" and, on Nextcloud, "ben"
    ./down.sh    stop and remove everything

    cd ../sync && HEWN_SYNC_TESTBED=1 cargo test --features files --test servers -- --test-threads=1

Nextcloud needs about 300 MB of memory, so stop it when the tests are done.
