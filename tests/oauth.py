#!/usr/bin/env python3
"""Logs vena in with OAuth, confirming the code the way a person does in a browser."""
import html, json, os, re, shutil, subprocess, sys, tempfile, time, urllib.parse, urllib.request
from http.cookiejar import CookieJar
from pathlib import Path

BIN = str(Path(__file__).resolve().parent.parent / "vena")
SERVER, ACCOUNTS, USER, PASSWORD = sys.argv[1:5]
HOME = tempfile.mkdtemp(prefix="vena-")
browser = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(CookieJar()))


def vena(*args, env=None):
    r = subprocess.run([BIN, "--home", HOME, *args], capture_output=True, text=True, timeout=30, stdin=subprocess.DEVNULL,
                       env={**os.environ, **(env or {})})
    return r.returncode, json.loads(r.stdout or r.stderr)


def confirm(url, user_code):
    """Goes through the pages from the address to the end: the code, the login, the consent."""
    page = browser.open(url, timeout=20)
    for _ in range(8):
        text = page.read().decode()
        forms = re.findall(r"<form.*?</form>", text, re.S)
        # Once it is done, the pages have at most a button to log out.
        form = next((f for f in forms if "logout" not in f.split(">")[0]), None)
        if form is None:
            return
        fields = {}
        for tag in re.findall(r"<(?:input|button)[^>]*>", form):
            name, value = (re.search(rf'\b{a}="([^"]*)"', tag) for a in ("name", "value"))
            if name and name[1]:
                fields.setdefault(name[1], html.unescape(value[1]) if value else "")
        fields.update({k: v for k, v in {"code": user_code, "username": USER, "password": PASSWORD}.items() if k in fields})
        action = re.search(r'action="([^"]*)"', form.split(">")[0])
        target = urllib.parse.urljoin(page.url, html.unescape(action[1])) if action else page.url
        page = browser.open(target, urllib.parse.urlencode(fields).encode(), timeout=20)
        trail.append((page.url, sorted(fields)))


trail = []
code, error = vena("login", f"@{USER}:localhost", "--homeserver", SERVER, env={"VENA_PASSWORD": PASSWORD})
assert code == 0 or "--oauth" in error["error"].get("hint", ""), error
if code == 0:
    vena("logout")

def log_in(*options):
    """Logs in with a person at the browser, and returns the first step shown and the outcome."""
    login = subprocess.Popen([BIN, "--home", HOME, "login", "--oauth", *options, "--homeserver", SERVER], text=True,
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    step = json.loads(login.stderr.readline())
    assert step["type"] == "login" and step["url"].startswith(ACCOUNTS), step
    confirm(step["url"], step.get("code"))
    try:
        out, err = login.communicate(timeout=30)
    except subprocess.TimeoutExpired:
        login.kill()
        sys.exit(f"the login was never confirmed; the browser went: {trail}")
    assert login.returncode == 0, (out, err, trail)
    status = json.loads(out)
    assert status["logged_in"] and status["user_id"] == f"@{USER}:localhost" and status["synced"], status
    return step


step = log_in()
assert step["kind"] == "oauth" and step["qr"], step

saved = json.loads(Path(HOME, "session.json").read_text())
assert saved["oauth"]["refresh_token"] and "session" not in saved
room = vena("create", "--name", "oauth")[1]["room_id"]
assert vena("send", room, "hello")[0] == 0

# An access token that has run out is renewed, and the new one written down.
old = saved["oauth"]["access_token"]
saved["oauth"]["access_token"] = old[:-4] + "AAAA"
Path(HOME, "session.json").write_text(json.dumps(saved))
code, answer = vena("send", room, "after renewal")
assert code == 0, answer
new = json.loads(Path(HOME, "session.json").read_text())["oauth"]
assert new["access_token"] not in (old, saved["oauth"]["access_token"]), "the renewed token was not saved"
assert [m["body"] for m in vena("messages", room)[1]["messages"]] == ["hello", "after renewal"]

code, error = vena("sign-out", "--device", "NOSUCH", env={"VENA_PASSWORD": "x"})
assert (code, error["error"]["code"]) == (4, "not_found"), error
code, answer = vena("logout")
assert code == 0, answer
assert not list(Path(HOME).glob("store-*")) and not Path(HOME, "session.json").exists()
print("ok    oauth with a code")

# The browser comes back to a port of vena's own. It is the same browser, so it knows the person already.
step = log_in("--browser")
assert step["kind"] == "browser" and "code" not in step, step
assert "127.0.0.1" in trail[-1][0] or "[::1]" in trail[-1][0], trail[-1]
# A new device of an account that has one already: it has to be verified before it writes.
assert vena("send", room, "too early")[1]["error"]["code"] == "device_not_verified"
code, error = vena("login", "--browser")
assert (code, error["error"]["code"]) == (2, "invalid_args"), error
assert vena("logout")[0] == 0
shutil.rmtree(HOME)
print("ok    oauth through a browser here")
