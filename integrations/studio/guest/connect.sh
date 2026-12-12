#!/bin/sh
set -eu
d="${STUDIO_ROOT:-$HOME/.local/share/samos-studio}/guest"
exec ssh -F /dev/null -T -p 18695 -i "$d/key" -o BatchMode=yes -o IdentitiesOnly=yes -o StrictHostKeyChecking=yes -o UserKnownHostsFile="$d/known_hosts" -o ConnectTimeout=8 -o ControlMaster=auto -o ControlPersist=120 -o ControlPath="$d/mux" root@127.0.0.1 "$@"
