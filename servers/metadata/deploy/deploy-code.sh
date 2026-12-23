#!/usr/bin/env bash
# Install a server binary using the indexed source catalogue.
set -euo pipefail
if [[ $# != 2 || ! -x $1 || ! -f $2 ]]; then
    echo 'usage: deploy-code.sh /path/to/metadata-server /path/to/taxonomy.sqlite3' >&2
    exit 1
fi
catalogue_root=/home/johan/data/openlibrary
incoming=/var/lib/bokheim-deploy/metadata-incoming
exec 9>"${catalogue_root}/v3/metadata-release.lock"
flock -n 9 || { echo 'Another metadata release is running' >&2; exit 1; }
test -r "${catalogue_root}/works-current.sqlite"
mkdir -- "${incoming}"
trap 'rm -f -- "${incoming}/metadata-server" "${incoming}/taxonomy.sqlite3"; rmdir -- "${incoming}" 2>/dev/null || true' EXIT
install -m 0755 -- "$1" "${incoming}/metadata-server"
install -m 0644 -- "$2" "${incoming}/taxonomy.sqlite3"
sudo -n /usr/local/sbin/bokheim-deploy-metadata
