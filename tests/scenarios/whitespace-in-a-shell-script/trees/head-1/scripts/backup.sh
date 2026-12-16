#!/usr/bin/env bash
# Backs up the photo library to the archive disk, keeping the last seven copies.
set -euo pipefail

library="${HOME}/Pictures/library"
archive="/mnt/archive/photos"

prune_old_copies() {
    local keep=7
    ls -1dt "${archive}"/library-* | tail -n "+$((keep + 1))" | while read -r old; do
        echo "removing ${old}"
        rm -rf -- "${old}"
    done
}

stamp=$(date +%Y-%m-%d)
rsync -a --delete "${library}/" "${archive}/library-${stamp}/"
prune_old_copies
