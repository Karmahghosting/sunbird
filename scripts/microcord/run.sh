#!/usr/bin/env bash
# A disposable Linux Phoenix session. Only the namespace setup needs root.
set -euo pipefail

if [[ $# -lt 5 || $EUID == 0 ]]; then
  echo "usage (as a regular user): $0 <dcb> <plugin-harness> <libphoenix.so> <discord-phoenix> <plugins dir> [command ...]" >&2
  exit 2
fi
here=$(realpath "$(dirname "$0")")
paths=()
for path in "${@:1:5}"; do paths+=("$(realpath -e "$path")"); done
shift 5
exec sudo unshare --mount --net --pid --fork --kill-child --mount-proc bash -ec '
  mount -t tmpfs -o mode=1777 tmpfs /tmp
  ip link set lo up
  sysctl -qw net.ipv4.ip_unprivileged_port_start=0
  echo "127.0.0.1 localhost discord.com gateway.discord.gg remote-auth-gateway.discord.gg cdn.discordapp.com media.discordapp.net" >/tmp/hosts
  mount --bind /tmp/hosts /etc/hosts
  user=$1; seed=$2; shift 2
  exec runuser -u "$user" -- env -i PATH=/usr/local/bin:/usr/sbin:/usr/bin:/bin HOME=/tmp/home \
    XDG_RUNTIME_DIR=/tmp/home/run SUNBIRD_LIVE_SEED="$seed" bash "$@"
' _ "$(id -un)" "${SUNBIRD_LIVE_SEED:-1}" "$here/guest.sh" "${paths[@]}" "$@"
