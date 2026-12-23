#!/bin/sh
# Stops the test servers and removes them with everything in them.
set -eu
cd "$(dirname "$0")"
docker compose down -v
