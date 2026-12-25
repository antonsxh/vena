#!/usr/bin/env python3
"""Tests a built vena without a homeserver, on every system: tests/smoke.py PROGRAM

Shows that the program starts, that both halves of it understand each other, and that processes
share an account. What needs a server is in e2e.py.
"""
import json, os, subprocess, sys, tempfile
from pathlib import Path

BIN = str(Path(sys.argv[1]).resolve())


def run(*args, code=0, env=None, stdin=""):
    r = subprocess.run([BIN, *args], input=stdin, capture_output=True, encoding="utf-8", timeout=60,
                       env={**os.environ, **(env or {})})
    assert r.returncode == code, f"{args}: exit {r.returncode}\n{r.stdout}\n{r.stderr}"
    return r.stdout if code == 0 else r.stderr


def mcp(home):
    p = subprocess.Popen([BIN, "--home", str(home), "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                         encoding="utf-8")

    def ask(n, method, params):
        p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": n, "method": method, "params": params}) + "\n")
        p.stdin.flush()
        reply = json.loads(p.stdout.readline())
        assert reply["id"] == n, reply
        return reply["result"]

    ask(1, "initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                          "clientInfo": {"name": "smoke", "version": "0"}})
    status = ask(2, "tools/call", {"name": "status", "arguments": {}})
    assert json.loads(status["content"][0]["text"])["logged_in"] is False
    return p


with tempfile.TemporaryDirectory(prefix="vena-", dir=None if os.name == "nt" else "/tmp") as folder:
    # A name no old code page has, to see that paths arrive whole.
    home = Path(folder) / "Vénä 漢"
    assert run("--version").startswith("vena ")
    assert len(json.loads(run("schema"))["operations"]) > 20

    status = json.loads(run("--home", str(home), "status"))
    assert status["logged_in"] is False and os.path.samefile(status["data_dir"], home), status
    assert json.loads(run("--home", str(home), "rooms", code=3))["error"]["code"] == "not_logged_in"
    assert json.loads(run("--home", str(home), "nonsense", code=2))["error"]["code"] == "invalid_args"

    # Without --home, the account is in the system's usual place.
    base = Path(folder) / "base"
    clean = {"VENA_HOME": "", "XDG_DATA_HOME": "", "HOME": str(base), "LOCALAPPDATA": str(base) if os.name == "nt" else ""}
    where = json.loads(run("status", env=clean))["data_dir"]
    assert os.path.samefile(where, base / ("vena" if os.name == "nt" else ".local/share/vena")), where

    # The server holds the lock, so other processes can only have their answers from it.
    host = mcp(home)
    others = [subprocess.Popen([BIN, "--home", str(home), "status"], stdout=subprocess.PIPE, encoding="utf-8")
              for _ in range(8)]
    for other in others:
        assert json.loads(other.communicate(timeout=60)[0])["logged_in"] is False
        assert other.returncode == 0
    guest = mcp(home)
    # Killed, it leaves its socket behind; the next one has to take over all the same.
    host.kill()
    host.wait()
    assert json.loads(run("--home", str(home), "status"))["logged_in"] is False
    guest.stdin.close()
    assert guest.wait(60) == 0

print("smoke tests passed")
