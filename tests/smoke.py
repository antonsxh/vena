#!/usr/bin/env python3
"""Tests a built vena without a homeserver, on every system: tests/smoke.py PROGRAM

Shows that the program starts, that both halves of it understand each other, and that processes
share an account. What needs a server is in e2e.py.
"""
import http.client, json, os, subprocess, sys, tempfile, threading
from pathlib import Path

BIN = str(Path(sys.argv[1]).resolve())


def run(*args, code=0, env=None, stdin=""):
    r = subprocess.run([BIN, *args], input=stdin, capture_output=True, encoding="utf-8", timeout=60,
                       env={**os.environ, **(env or {})})
    assert r.returncode == code, f"{args}: exit {r.returncode}\n{r.stdout}\n{r.stderr}"
    return r.stdout if code == 0 else r.stderr


def windows_permissions(home, *, prepare):
    """Run the README example in a fresh test directory, then check the token Vena creates."""
    script = r"""$ErrorActionPreference = 'Stop'
        $sid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User
        $paths = @($env:VENA_TEST_DIR)
    """
    if prepare:
        script += r"""
        $folder = New-Item -ItemType Directory -Path $env:VENA_TEST_DIR -ErrorAction Stop
        $acl = [System.Security.AccessControl.DirectorySecurity]::new()
        $acl.SetAccessRuleProtection($true, $false)
        $acl.AddAccessRule([System.Security.AccessControl.FileSystemAccessRule]::new(
            $sid, 'FullControl', 'ContainerInherit, ObjectInherit', 'None', 'Allow'))
        Set-Acl -LiteralPath $folder.FullName -AclObject $acl -ErrorAction Stop
        """
    else:
        script += r"""
        $paths += Join-Path $env:VENA_TEST_DIR 'serve.token'
        """
    script += r"""
        foreach ($path in $paths) {
            $acl = Get-Acl -LiteralPath $path
            $rules = @($acl.GetAccessRules($true, $true, [System.Security.Principal.SecurityIdentifier]))
            $isFolder = $path -eq $env:VENA_TEST_DIR
            if ($rules.Count -ne 1 -or $rules[0].IdentityReference.Value -ne $sid.Value -or
                $rules[0].AccessControlType -ne 'Allow' -or $rules[0].FileSystemRights -ne 'FullControl' -or
                $acl.AreAccessRulesProtected -ne $isFolder -or $rules[0].IsInherited -eq $isFolder) {
                throw "Unexpected permissions on $path for $($sid.Value) -- $($acl.Sddl)"
            }
        }
    """
    subprocess.run(["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", script],
                   env={**os.environ, "VENA_TEST_DIR": str(home)}, check=True, timeout=30)


def mcp(home):
    p = subprocess.Popen([BIN, "--home", str(home), "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                         encoding="utf-8")

    def ask(n, method, params):
        p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": n, "method": method, "params": params}) + "\n")
        p.stdin.flush()
        reply = json.loads(p.stdout.readline())
        assert reply["id"] == n, reply
        return reply["result"]

    p.ask = ask
    ask(1, "initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                          "clientInfo": {"name": "smoke", "version": "0"}})
    status = ask(2, "tools/call", {"name": "status", "arguments": {}})
    assert json.loads(status["content"][0]["text"])["logged_in"] is False
    return p


def at_a_terminal(*args):
    """What a person sees who runs vena there."""
    import pty
    main, side = pty.openpty()
    p = subprocess.Popen([BIN, *args], stdin=side, stdout=side, stderr=side)
    os.close(side)
    seen = b""
    try:
        while part := os.read(main, 65536):
            seen += part
    except OSError:
        pass  # Linux says so when the other end is closed.
    os.close(main)
    p.wait(60)
    return seen.decode()


# Half of a character: JSON by its grammar, but no text.
HALF = '{"room": "r", "body": "b", "mention": ["\\ud800"]}'


def refuses_half_a_character(home):
    """Every call is answered, also one that only the Matrix library finds fault with."""
    p = mcp(home)
    deadline = threading.Timer(30, p.kill)
    deadline.start()
    try:
        p.stdin.write('{"jsonrpc":"2.0","id":"half","method":"tools/call","params":{"name":"send","arguments":%s}}\n' % HALF)
        p.stdin.flush()
        reply = json.loads(p.stdout.readline())
        assert reply["id"] == "half" and reply["result"]["isError"], reply
        assert json.loads(reply["result"]["content"][0]["text"])["error"]["code"] == "invalid_args", reply
        assert json.loads(p.ask(3, "tools/call", {"name": "status", "arguments": {}})["content"][0]["text"])["logged_in"] is False
    finally:
        deadline.cancel()
        p.stdin.close()
        assert p.wait(60) == 0

    env = os.environ.copy()
    env.pop("VENA_SERVE_TOKEN", None)
    p = subprocess.Popen([BIN, "--home", str(home), "serve", "--listen", "127.0.0.1:0"], stderr=subprocess.PIPE,
                         encoding="utf-8", env=env)
    try:
        line = ""
        while "serving on" not in line:
            line = p.stderr.readline()
            assert line, "the server did not start"
        port = int(line.split("http://127.0.0.1:")[1].split(",")[0])
        token = (home / "serve.token").read_text().strip()

        def post(path, body):
            c = http.client.HTTPConnection("127.0.0.1", port, timeout=20)
            c.request("POST", path, body, {"Authorization": f"Bearer {token}", "Content-Type": "application/json"})
            r = c.getresponse()
            answer = r.status, json.loads(r.read())
            c.close()
            return answer

        status, answer = post("/v1/send", HALF)
        assert (status, answer["error"]["code"]) == (400, "invalid_args"), answer
        status, answer = post("/mcp", '{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"send","arguments":%s}}' % HALF)
        assert status == 200 and answer["id"] == 7 and answer["result"]["isError"], answer
        assert "invalid_args" in answer["result"]["content"][0]["text"]
        assert post("/v1/status", "{}")[0] == 200
    finally:
        p.terminate()
        p.wait(60)


with tempfile.TemporaryDirectory(prefix="vena-", dir=None if os.name == "nt" else "/tmp") as folder:
    # A name no old code page has, to see that paths arrive whole.
    home = Path(folder) / "Vénä 漢"
    if os.name == "nt":
        windows_permissions(home, prepare=True)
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

    refuses_half_a_character(home)
    if os.name == "nt":
        windows_permissions(home, prepare=False)

    # U+009B begins an escape sequence in one character. At a terminal it is spelled out, and a
    # program that reads the same gets it as it is.
    said = run("--json", "a\x9b2Jb", code=2)
    assert "\x9b" in said and "a\x9b2Jb" in json.loads(said)["error"]["message"]
    if os.name != "nt":
        seen = at_a_terminal("--json", "a\x9b2Jb")
        assert "\x9b" not in seen and "\\u009b" in seen, seen
        assert json.loads(seen) == json.loads(said)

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
