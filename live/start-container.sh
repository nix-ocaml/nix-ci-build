#!/bin/sh
set -eu
# Fly mounts the volume and writes the App key as root at boot.
umask 077
chown node:node /data /run/github-app.pem
chmod 0700 /data
chmod 0400 /run/github-app.pem
exec setpriv --reuid=node --regid=node --clear-groups --no-new-privs "$@"
