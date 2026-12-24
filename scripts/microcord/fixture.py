"""Seed an isolated Microcord database and prepare a disposable Phoenix profile."""
import base64
import json
import os
import secrets
import socket
import sqlite3
import subprocess as sp
import sys
import time
from http.client import HTTPConnection
from pathlib import Path


def request(method, path, token=None, body=None):
    headers = {"Content-Type": "application/json"}
    if token:
        headers["Authorization"] = token
    conn = HTTPConnection("127.0.0.1", int(os.environ["MICROCORD_PORT"]), timeout=10)
    try:
        conn.request(method, "/api/v9" + path, json.dumps(body) if body is not None else None, headers)
        response = conn.getresponse()
        if not 200 <= response.status < 300:
            raise RuntimeError(f"Microcord {method} {path.split('/')[1]} returned {response.status}")
        data = response.read()
        return json.loads(data) if data else None
    finally:
        conn.close()


def register(name):
    return request("POST", "/auth/register", body={
        "username": name, "email": name + "@example.com", "password": secrets.token_urlsafe(),
        "date_of_birth": "1999-01-01", "consent": True,
    })["token"]


SETTINGS = "/users/@me/settings-proto/1"


def join(name, owner, channel):
    token = register(name)
    invite = request("POST", f"/channels/{channel}/invites", owner, {})
    request("POST", "/invites/" + invite["code"], token, {})
    return token


def seed(data):
    me = register("sunbird")
    user = request("GET", "/users/@me", me)
    # PreloadedUserSettings.status.show_current_game starts enabled.
    request("PATCH", SETTINGS, me, {"settings": base64.b64encode(bytes.fromhex("5a041a020801")).decode()})
    # The harness refuses to press buttons in guilds with real-world snowflake IDs.
    server = 1 << 50
    sp.run(["psql", "-Xq", "-h", os.environ["PGHOST"], "-d", "postgres", "-v", "ON_ERROR_STOP=1",
            "-v", f"guild={server}", "-v", "owner=" + user["id"]], check=True, text=True,
           input="""
        BEGIN;
        INSERT INTO guilds (id, name, owner_id) VALUES (:'guild', 'Sunbird Test', :'owner');
        INSERT INTO members (guild_id, user_id) VALUES (:'guild', :'owner');
        -- View channel, send messages, embed links and read history.
        INSERT INTO roles (id, guild_id, name, permissions)
          VALUES (:'guild', :'guild', '@everyone', (1<<10) | (1<<11) | (1<<14) | (1<<16));
        COMMIT;
    """)
    channel = request("POST", f"/guilds/{server}/channels", me, {"name": "general", "type": 0})
    channel = int(channel["id"])
    messages = f"/channels/{channel}/messages"
    friend = join("sunny", me, channel)
    stranger = join("visitor", me, channel)
    visitor = int(request("GET", "/users/@me", stranger)["id"])
    request("POST", messages, friend, {"content": "Hello from Microcord"})
    uid = user["id"]
    account = {key: user.get(key) for key in ("id", "username", "discriminator", "global_name", "avatar")}
    (data / "accounts.json").write_text(json.dumps([account]))
    (data / "session.json").write_text(json.dumps({"user_id": uid, "server_time_ms": int(time.time() * 1000)}))
    (data / "device_prefs.json").write_text(json.dumps({"desktop.main_account": uid}))
    # Only disposable credentials issued by the local instance. Never put this in a build output.
    profile = dict(account=int(uid), server=server, channel=channel, visitor=visitor,
                   me=me, friend=friend, stranger=stranger)
    # The VM waits for this file before filling its keyring.
    pending = data / "microcord.tmp"
    pending.write_text(json.dumps(profile))
    pending.replace(data / "microcord.json")


def open_channel(phoenix, client, fixture):
    """Wait for READY before starting a custom scenario."""
    cache = Path("data/store") / str(fixture["account"]) / "cache.sqlite"
    deadline = time.monotonic() + 180
    while time.monotonic() < deadline and phoenix.poll() is None:
        if cache.is_file() and Path("data/sunbird/debug-shell-token").is_file():
            try:
                with sqlite3.connect(f"file:{cache}?mode=ro", uri=True) as db:
                    if db.execute("SELECT 1 FROM guilds LIMIT 1").fetchone():
                        link = f"discord://-/channels/{fixture['server']}/{fixture['channel']}"
                        sp.Popen([client, link], stdout=sp.DEVNULL, stderr=sp.DEVNULL)
                        return
            except sqlite3.OperationalError:
                pass  # The cache schema may still be loading.
        time.sleep(.25)
    raise RuntimeError("Phoenix did not sign in to Microcord")


def main(harness, loader, client, plugins, *command):
    if Path.cwd() != Path("/tmp/home") or [name for _, name in socket.if_nameindex()] != ["lo"]:
        raise SystemExit("Use run.sh in an isolated network")
    fixture = json.loads(Path("data/microcord.json").read_text())
    uid = str(fixture["account"])
    quiet = dict(stdout=sp.DEVNULL, stderr=sp.DEVNULL)
    daemon = sp.Popen(["gnome-keyring-daemon", "--foreground", "--unlock", "--components=secrets"],
                      stdin=sp.PIPE, **quiet)
    daemon.stdin.write(secrets.token_bytes(32).hex().encode())
    daemon.stdin.close()
    for _ in range(60):
        if not sp.call(["busctl", "--user", "status", "org.freedesktop.secrets"], **quiet):
            break
        time.sleep(.1)
    for service in ("com.discord.libdiscord.storage", "com.discord.libdiscord.storage.integrated"):
        for key in (uid + ":token", "multi:" + uid + ":token"):
            sp.run(["secret-tool", "store", "--label=Microcord", "application", "rust-keyring",
                    "service", service, "target", "default", "username", key],
                   input=fixture["me"].encode(), check=True, timeout=10, **quiet)
    print("Microcord ready, starting Phoenix")
    phoenix = sp.Popen([client], env=dict(os.environ, LD_PRELOAD=loader), **quiet)
    try:
        if command:
            open_channel(phoenix, client, fixture)
            if command == ("--console",):
                from console import run
                return run(fixture)
            return sp.call(command)
        return sp.call([harness, "live", "127.0.0.1:4242", "data", "127.0.0.1:18080",
                        client, str(Path(plugins) / "canary.wasm")])
    finally:
        phoenix.terminate()


if __name__ == "__main__":
    if sys.argv[1] == "seed":
        seed(Path(sys.argv[2]))
    else:
        sys.exit(main(*sys.argv[1:]))
