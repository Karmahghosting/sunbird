# Live plugin tests with Microcord

Run Linux Phoenix against [Microcord](https://github.com/microcord/server) on Linux or
WSL2. The same server handles REST, CDN requests and the compressed WebSocket gateway.
The fixture creates three users and seeds one guild with a reserved test ID in a fresh
PostgreSQL database. It uses the API for channels, invites, messages, blocks and settings.
Each API action can trigger normal gateway events, and the live tests wait for the
client to handle them. Microcord is the only live backend. Offline scenarios use in-memory fixtures.

## Run

Use a regular user with sudo for namespace setup. The guest needs Bash, util-linux,
iproute2, procps, PostgreSQL server and client (`pg_config` on PATH), Python 3 with
SQLite, curl, OpenSSL, socat, Xvfb, D-Bus, busctl, gnome-keyring and secret-tool.
Install the usual Linux Phoenix libraries and the Rust and Binaryen tools for Sunbird.
Keep the checkouts, client and binaries outside `/tmp` since the guest mounts its own.

From the Sunbird root, set `PHOENIX` to the installed Linux `discord-phoenix` executable.
The commands below use the Microcord revision tested with Phoenix 2.0.101321.

```bash
git clone https://github.com/microcord/server ../microcord-server
git -C ../microcord-server checkout 54b3e04911da5e87f202f033e71b0af2daaca2a7
export CARGO_TARGET_DIR="$PWD/target"
cargo build --locked --manifest-path ../microcord-server/Cargo.toml --bin dcb
cargo build --locked --profile dev-fast -p phoenix-loader -p plugin-harness -p plugin-pack
bin="$CARGO_TARGET_DIR/dev-fast"
manifests=(plugins/*/Cargo.toml)
"$bin/plugin-pack" "${manifests[@]%/Cargo.toml}" --out "$bin/microcord-plugins"
bash scripts/microcord/run.sh "$CARGO_TARGET_DIR/debug/dcb" "$bin/plugin-harness" \
  "$bin/libphoenix.so" "$PHOENIX" "$bin/microcord-plugins"
```

Set `SUNBIRD_LIVE_SEED` to replay a different sequence. The standard suite needs
canary, game-activity-toggle, clear-urls, block-keywords and no-blocked-messages.
The runner starts a private network with only loopback, a temporary hosts file,
a local TLS certificate, a private session bus, a fresh keyring and a fresh client
profile. These disappear when the command exits. No system trust changes are needed.
Use only trusted local plugins. The guest still has the user's filesystem permissions.
Voice, external services and native Windows or macOS behavior are outside this test.

## Interactive testing

Append `--console` to the Linux command above. The console starts after Phoenix
signs in and opens the test channel. The initial aliases are `me`, `friend` and
`stranger`. Type `help` for commands and `quit` to discard the session.

```text
user alice
say alice Hello from the test server
edit alice Edited text
typing alice
delete alice
```

`user` registers a disposable account and joins it to the guild. These commands
use REST, so the database and gateway stay in sync. Edits and deletes target
the last message sent by that user from the console.

To test a transient dispatch, use `event NAME JSON`. For example, type
`event TYPING_START {"guild_id":"$guild","channel_id":"$channel","user_id":"$alice","timestamp":1797800000}`.
Quoted placeholders expand to test IDs. The console checks for a new event
of that name in Phoenix. This uses Microcord's PostgreSQL bus for the current
test account only. It does not persist the change or create a REST resource.
The notification limit is 7,800 bytes including the envelope.

## Custom scenarios

Append a command to the same invocation to run it in place of the suite. Phoenix
signs in and receives a link to the test channel before the command starts. Wait for
the UI or expected cache row before asserting a result. The working directory is the
temporary home. Use absolute paths for scripts and for outputs you want to keep.

Append `python3 /absolute/path/scenario.py` to run a script like this one. The
helper sends requests directly to Microcord on loopback. The three accounts
use `me`, `friend` and `stranger`. Keep the temporary credentials private.

```python
import json
from pathlib import Path
from fixture import request

test = json.loads(Path("data/microcord.json").read_text())
messages = f"/channels/{test['channel']}/messages"
sent = request("POST", messages, test["me"], {"content": "My own message"})
path = f"{messages}/{sent['id']}"
request("PATCH", path, test["me"], {"content": "Edited by the fixture"})
request("DELETE", path, test["me"])
request("POST", messages, test["friend"], {"content": "Hello from another member"})
```

The Linux, Windows and macOS live checks share the Microcord revision pinned in
`flake.lock`. Linux runs it inside the VM. The Windows and macOS guests reach
the builder's server through QEMU and SSH respectively. The profile files are
temporary test inputs and must stay out of build outputs and logs.
