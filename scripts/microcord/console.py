"""Interactive test actions for the local Microcord guest."""
import base64
import json
import os
import re
import subprocess
import time
from http.client import HTTPConnection
from pathlib import Path

from fixture import join, request


def dispatch(account, name, data):
    """Send one transient dispatch to the test client via Microcord's PostgreSQL bus."""
    if not isinstance(data, (dict, list)):
        raise ValueError("Expected an event name and a JSON object or array")
    if os.environ.get("DCB__BUS__KIND") != "postgres" or Path(os.environ["PGHOST"]) != Path.cwd() / "pg":
        raise RuntimeError("Requires the local Microcord guest")
    if not re.fullmatch(r"[A-Z][A-Z0-9_]{0,95}", name):
        raise ValueError("Use an uppercase gateway event name")
    before = latest(name)
    # Microcord's bus::Wire. NOTIFY sends directly to the gateway without storing event data.
    wire = json.dumps(dict(node=0, target=dict(k="User", v=account), name=name, data=data),
                      separators=(",", ":"), ensure_ascii=False, allow_nan=False).encode()
    if len(wire) > 7800:
        raise ValueError("Event exceeds Microcord's 7800-byte notification limit")
    encoded = base64.b64encode(wire).decode()
    result = subprocess.run(
        ["psql", "-Xq", "-h", os.environ["PGHOST"], "-d", "postgres", "-v", "ON_ERROR_STOP=1"],
        input=f"SELECT pg_notify('dcb_events', convert_from(decode('{encoded}','base64'),'UTF8'));",
        text=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    if result.returncode:
        raise RuntimeError("Microcord bus notification failed")
    return before


def latest(name):
    """Only inspect event metadata from the local debug shell."""
    conn = HTTPConnection("127.0.0.1", 4242, timeout=3)
    try:
        token = Path("data/sunbird/debug-shell-token").read_text().strip()
        conn.request("GET", "/events?match=" + name, headers={"X-Sunbird-Token": token})
        return max((row["id"] for row in json.load(conn.getresponse())
                    if row.get("event") == name), default=0)
    finally:
        conn.close()


HELP = """user NAME     say NAME TEXT     edit NAME TEXT     delete NAME     typing NAME
event EVENT_NAME JSON     users     help     quit
Use "$channel", "$guild" or "$NAME" in JSON. Edits and deletes use that user's latest message."""


def run(test):
    users = {name: test[name] for name in ("me", "friend", "stranger")}
    ids = {name: request("GET", "/users/@me", token)["id"] for name, token in users.items()}
    ids.update(guild=str(test["server"]), channel=str(test["channel"]))
    channel = "/channels/" + ids["channel"]
    messages = channel + "/messages"
    last = {}
    print(HELP)
    while True:
        try:
            line = input("microcord> ").strip()
            cmd, _, args = line.partition(" ")
            name, _, text = args.strip().partition(" ")
            if cmd in ("quit", "exit"):
                return 0
            if cmd == "users":
                print(" ".join(users))
            elif cmd == "user":
                if not name or name in ids or text:
                    raise ValueError("Choose one unused name")
                token = join(name, users["me"], test["channel"])
                ids[name] = request("GET", "/users/@me", token)["id"]
                users[name] = token
                print("Joined", name)
            elif cmd == "say":
                last[name] = request("POST", messages, users[name], {"content": text})["id"]
                print("Sent", last[name])
            elif cmd == "edit":
                request("PATCH", messages + "/" + last[name], users[name], {"content": text})
                print("Edited", last[name])
            elif cmd == "delete":
                request("DELETE", messages + "/" + last[name], users[name])
                print("Deleted", last.pop(name))
            elif cmd == "typing":
                request("POST", channel + "/typing", users[name])
                print("Typing", name)
            elif cmd == "event":
                data = json.loads(re.sub(r'"\$([\w.]+)"', lambda m: json.dumps(ids[m[1]]), text))
                before = dispatch(test["account"], name, data)
                for _ in range(40):
                    if latest(name) > before:
                        print("Phoenix received", name)
                        break
                    time.sleep(.05)
                else:
                    print("Published, delivery unconfirmed")
            elif cmd:
                print(HELP)
        except (EOFError, KeyboardInterrupt):
            return 0
        except KeyError:
            print("Unknown user, placeholder or missing message")
        except (ValueError, RuntimeError, OSError) as error:
            print("Error", error)
