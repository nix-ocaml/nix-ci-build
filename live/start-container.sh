#!/bin/sh
set -eu
# Fly mounts the volume and writes the App key as root at boot. Keep the
# existing volume's numeric owner so upgrades can open the same SQLite files.
umask 077
key="${NIX_CI_LIVE_GITHUB_PRIVATE_KEY_FILE:-/run/github-app.pem}"
export NIX_CI_LIVE_GITHUB_PRIVATE_KEY_FILE="$key"
chown 1000:1000 /data "$key"
chmod 0700 /data
chmod 0400 "$key"
exec setpriv --reuid=1000 --regid=1000 --clear-groups --no-new-privs "$@"
