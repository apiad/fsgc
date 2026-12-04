#!/bin/bash
# Mount two private test filesystems and run the installed CLI without elevation.
set -euo pipefail

cli=$1
fixture=$2
uid=$3
gid=$4
scratch=$5
mkdir "$scratch/volume" "$scratch/alias"
mount -t tmpfs -o "size=4000k,uid=$uid,gid=$gid,mode=0700" tmpfs "$scratch/volume"
mkdir "$scratch/volume/first"
chown "$uid:$gid" "$scratch/volume/first"
mount --bind "$scratch/volume/first" "$scratch/alias"
mount -t tmpfs -o size=4m,mode=1777 tmpfs /tmp
exec setpriv --reuid "$uid" --regid "$gid" --init-groups \
    /usr/bin/python3 "$fixture" "$cli" "$scratch/volume" "$scratch"
