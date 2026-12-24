#!/usr/bin/env bash
set -euo pipefail
# The live checks exercise writes. Never run them on the host network.
[[ $HOME == /tmp/home && $(ip -o link show | wc -l) == 1 && -e /tmp/hosts ]]
umask 077
mkdir -p "$XDG_RUNTIME_DIR" "$HOME/data/sunbird/plugins"
cd "$HOME"
export LIBDISCORD_DATA_DIR=$HOME/data SUNBIRD_DEVTOOLS=1
export PATH="$(pg_config --bindir):$PATH"
files=$(dirname "$0")
# Custom scenarios can publish transient events through Microcord's own bus.
if (( $# > 5 )); then export DCB__BUS__KIND=postgres; fi
source "$files/backend.sh"
start_microcord "$1" "$HOME/data" "$files" 18080
export SSL_CERT_FILE=$HOME/ca.pem
openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj /CN=Harness -keyout ca.key -out ca.pem 2>/dev/null
openssl req -newkey rsa:2048 -nodes -subj /CN=discord.com -keyout leaf.key -out leaf.csr 2>/dev/null
echo 'subjectAltName=DNS:discord.com,DNS:*.discord.com,DNS:*.discord.gg,DNS:*.discordapp.com,DNS:*.discordapp.net' >names
openssl x509 -req -in leaf.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 1 -extfile names -out leaf.pem 2>/dev/null
socat OPENSSL-LISTEN:443,bind=127.0.0.1,fork,reuseaddr,cert=leaf.pem,key=leaf.key,verify=0 TCP:127.0.0.1:18080 2>/dev/null &
for plugin in "$5"/*.wasm; do
  [[ ${plugin##*/} == canary.wasm ]] || cp "$plugin" data/sunbird/plugins/
done
echo onboarded=true >data/sunbird/launcher.conf
export DISPLAY=:99
Xvfb "$DISPLAY" -screen 0 1440x900x24 -nolisten tcp >/dev/null 2>&1 &
shift
export DBUS_SESSION_BUS_ADDRESS=unix:path=$XDG_RUNTIME_DIR/bus
dbus-daemon --session --fork --address="$DBUS_SESSION_BUS_ADDRESS" 2>/dev/null
export PYTHONPATH="$files" PYTHONDONTWRITEBYTECODE=1
exec python3 -u "$files/fixture.py" "$@"
