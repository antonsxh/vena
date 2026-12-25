#!/usr/bin/env python3
"""End-to-end tests of vena against a real homeserver.

    tests/e2e.py HOMESERVER USER1 PASSWORD1 USER2 PASSWORD2 [TEST...]

Two throwaway accounts on a throwaway server: the tests create rooms and never tidy them up.
"""
import html, http.client, json, os, pty, re, select, shutil, socket, sqlite3, subprocess, sys, tempfile, threading, time, urllib.error, urllib.parse, urllib.request, uuid
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

BIN = str(Path(__file__).resolve().parent.parent / "vena")
SERVER, U1, P1, U2, P2 = sys.argv[1:6]
WORK = Path(tempfile.mkdtemp(prefix="vena-"))


class Skip(Exception):
    """This homeserver cannot do what the test needs."""


class Account:
    def __init__(self, name, user, password):
        self.home, self.user, self.password = WORK / name, user, password

    def cmd(self, *args):
        return [BIN, "--home", str(self.home), *args]

    def raw(self, *args, stdin="", env=None, timeout=20):
        return subprocess.run(self.cmd(*args), input=stdin, text=True, capture_output=True,
                              timeout=timeout, env={**os.environ, **(env or {})})

    def ok(self, *args, **kw):
        r = self.raw(*args, **kw)
        assert r.returncode == 0, f"{args}: exit {r.returncode}\n{r.stdout}\n{r.stderr}"
        return json.loads(r.stdout)

    def fails(self, code, exit_code, *args, **kw):
        r = self.raw(*args, **kw)
        error = json.loads(r.stderr)["error"]
        assert (error["code"], r.returncode) == (code, exit_code), f"{args}: {r.returncode} {error}"
        assert r.stdout == ""
        return error

    def api(self, method, path, body=None):
        """Asks the homeserver directly, for what vena itself would never do."""
        token = json.loads((self.home / "session.json").read_text())["session"]["access_token"]
        request = urllib.request.Request(f"{SERVER}/_matrix/client/v3/{path}", method=method,
                                         data=None if body is None else json.dumps(body).encode(),
                                         headers={"Authorization": f"Bearer {token}"})
        with urllib.request.urlopen(request, timeout=20) as answer:
            return json.load(answer)

    def in_the_clear(self, room, content):
        path = f"rooms/{urllib.parse.quote(room)}/send/m.room.message/{uuid.uuid4().hex}"
        return self.api("PUT", path, content)["event_id"]

    def login(self):
        return self.ok("login", self.user, "--homeserver", SERVER, env={"VENA_PASSWORD": self.password})


class Mcp:
    def __init__(self, account, *options):
        self.p = subprocess.Popen(account.cmd("mcp", *options), stdin=subprocess.PIPE,
                                  stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, bufsize=1)
        self.replies, self.n, self.cond = {}, 0, threading.Condition()
        threading.Thread(target=self.read, daemon=True).start()
        self.info = self.ask("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                            "clientInfo": {"name": "e2e", "version": "0"}})
        self.write({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def read(self):
        for line in self.p.stdout:
            reply = json.loads(line)
            with self.cond:
                self.replies[reply["id"]] = reply
                self.cond.notify_all()

    def write(self, message):
        self.write_line(json.dumps(message))

    def write_line(self, line):
        self.p.stdin.write(line + "\n")
        self.p.stdin.flush()

    def start(self, method, params=None):
        self.n += 1
        self.write({"jsonrpc": "2.0", "id": self.n, "method": method, "params": params or {}})
        return self.n

    def result(self, n, timeout=40):
        with self.cond:
            assert self.cond.wait_for(lambda: n in self.replies, timeout), f"no answer to {n}"
            return self.replies.pop(n)

    def ask(self, method, params=None):
        return self.result(self.start(method, params))["result"]

    def tool(self, name, **args):
        return self.start("tools/call", {"name": name, "arguments": args})

    def data(self, n):
        result = self.result(n)["result"]
        return result["isError"], json.loads(result["content"][0]["text"])

    def close(self):
        self.p.stdin.close()
        return self.p.wait(20)


class Screen:
    """The TUI in a pseudo-terminal, read as the bytes it writes."""

    def __init__(self, account, *options, locale="C"):
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.environ["LC_ALL"] = locale
            os.environ.update(TERM="xterm-256color", COLORTERM="truecolor", COLUMNS="100", LINES="30")
            os.execv(BIN, account.cmd("tui", *options))
        import fcntl, struct, termios
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
        self.seen = b""

    def until(self, text, timeout=25):
        end = time.time() + timeout
        while text.encode() not in self.seen:
            assert time.time() < end, f"{text!r} never appeared in:\n{self.seen[-3000:]!r}"
            if select.select([self.fd], [], [], 0.2)[0]:
                self.seen += os.read(self.fd, 65536)

    def type(self, text):
        self.seen = b""
        os.write(self.fd, text.encode())

    def quit(self):
        self.type("\x03")
        end = time.time() + 20
        while time.time() < end:
            if select.select([self.fd], [], [], 0.1)[0]:
                try:
                    self.seen += os.read(self.fd, 65536)
                except OSError:
                    pass
            done, status = os.waitpid(self.pid, os.WNOHANG)
            if done:
                return os.waitstatus_to_exitcode(status)
        raise AssertionError("the TUI did not quit")


def new_room(a, b, *options):
    room = a.ok("create", "--name", f"room {uuid.uuid4().hex[:8]}", "--invite", b.user, *options)["room_id"]
    b.ok("join", room)
    return room


def bodies(account, room, **kw):
    return [m["body"] for m in account.ok("messages", room, **kw)["messages"]]


def png(width, height, color=(255, 0, 0)):
    """A PNG by hand, in one color or by a function of x and y."""
    import struct, zlib
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
    at = color if callable(color) else lambda x, y: color
    rows = b"".join(b"\0" + b"".join(bytes(at(x, y)) for x in range(width)) for y in range(height))
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b""))


def test_errors(a, b, room):
    a.fails("not_found", 4, "messages", "no such room")
    a.fails("invalid_args", 2, "send", room)
    a.fails("already_logged_in", 3, "login", a.user, env={"VENA_PASSWORD": "x"})
    a.fails("timeout", 7, "wait", "--room", room, "--timeout", "1")
    a.fails("not_found", 4, "wait", "--room", room, "--after", "$nope", "--timeout", "1")
    other = Account("other", a.user, "wrong")
    other.fails("not_logged_in", 3, "rooms")
    other.fails("forbidden", 5, "login", a.user, "--homeserver", SERVER, env={"VENA_PASSWORD": "wrong"})
    assert not list(other.home.glob("store-*")), "a failed login left a store behind"
    assert (a.home.stat().st_mode & 0o777, (a.home / "session.json").stat().st_mode & 0o777) == (0o700, 0o600)


def test_conversation(a, b, room):
    first = a.ok("send", room, "**hello** Bob")
    assert first["encrypted"], "the room should be encrypted"
    got = b.ok("messages", room)["messages"][-1]
    assert (got["body"], got["event_id"], got["type"]) == ("**hello** Bob", first["event_id"], "text")
    b.ok("send", room, "hi", "--reply-to", first["event_id"])
    b.ok("react", room, first["event_id"], "👍")
    a.ok("edit", room, first["event_id"], "hello again")
    seen = {m["event_id"]: m for m in a.ok("messages", room)["messages"]}
    root = seen[first["event_id"]]
    assert (root["body"], root["edited"], root["reactions"], root["own"]) == ("hello again", True, {"👍": 1}, True)
    assert any(m.get("reply_to") == first["event_id"] and m["body"] == "hi" for m in seen.values())
    gone = a.ok("send", room, "oops")["event_id"]
    a.ok("redact", room, gone)
    assert "oops" not in bodies(b, room)
    a.ok("send", room, "-", stdin="piped\ntext")
    a.ok("send", room, "in thread", "--thread", first["event_id"])
    assert bodies(b, room)[-2:] == ["piped\ntext", "in thread"]
    assert [m["body"] for m in b.ok("messages", room, "--thread", first["event_id"])["messages"]] == ["hello again", "in thread"]
    b.fails("forbidden", 5, "edit", room, first["event_id"], "not mine")


def test_first_message(a, b, room):
    """Someone without any device for encryption does not hold up a new device's first message."""
    def ask(path, body, token=None):
        headers = {"Authorization": f"Bearer {token}"} if token else {}
        request = urllib.request.Request(f"{SERVER}/_matrix/client/v3/{path}", json.dumps(body).encode(), headers)
        with urllib.request.urlopen(request, timeout=20) as answer:
            return json.load(answer)

    try:
        ghost = ask("login", {"type": "m.login.password", "identifier": {"type": "m.id.user", "user": "ghost"}, "password": "pw"})
    except urllib.error.HTTPError:
        raise Skip("there is no user `ghost` with the password `pw`")
    haunted = a.ok("create", "--name", "haunted", "--invite", ghost["user_id"])["room_id"]
    ask(f"join/{urllib.parse.quote(haunted)}", {}, ghost["access_token"])
    # The first sync brings the people of the last 20 events; the ghost has to be found out about later.
    for n in range(25):
        a.in_the_clear(haunted, {"msgtype": "m.text", "body": f"{n}"})
    late = Account("late", U1, P1)
    late.login()
    try:
        late.ok("key-sharing", "all")
        began = time.time()
        assert late.ok("send", haunted, "boo")["encrypted"]
        # The SDK gives up waiting for the ghost's devices after five seconds.
        assert time.time() - began < 4.5, time.time() - began
    finally:
        late.ok("logout")


def test_sending_twice(a, b, room):
    one = a.ok("send", room, "once", "--txn-id", "fixed-1")
    two = a.ok("send", room, "once", "--txn-id", "fixed-1")
    assert one["event_id"] == two["event_id"] and bodies(b, room).count("once") == 1


def test_inbox(a, b, room):
    b.ok("read", room)
    a.ok("send", room, "ping", "--mention", b.user)
    found = [r for r in b.ok("inbox")["rooms"] if r["room_id"] == room]
    assert found and found[0]["messages"][-1]["body"] == "ping" and found[0]["messages"][-1]["mentions_me"], found
    b.ok("read", room)
    assert not [r for r in b.ok("inbox")["rooms"] if r["room_id"] == room]


def test_wait(a, b, room):
    last = a.ok("send", room, "before")["event_id"]
    b.ok("messages", room)
    a.ok("send", room, "already there")
    assert b.ok("wait", "--room", room, "--after", last)["message"]["body"] == "already there"
    with ThreadPoolExecutor() as pool:
        waiting = pool.submit(b.ok, "wait", "--room", room, "--contains", "LIVE", "--timeout", "30")
        time.sleep(2)
        a.ok("send", room, "not this")
        a.ok("send", room, "this is live")
        assert waiting.result()["message"]["body"] == "this is live"


def test_recovery(a, b, room):
    """A new device reads old encrypted messages once it has the recovery key. USER1 must not have one yet."""
    b.ok("send", room, "from before")
    assert bodies(a, room)[-1] == "from before"
    key = a.ok("create-recovery")["recovery_key"]
    a.fails("forbidden", 5, "create-recovery")
    second = Account("second", a.user, a.password)
    assert not second.login()["device_verified"]
    assert second.ok("messages", room)["messages"][-1]["type"] == "undecryptable"
    second.fails("forbidden", 5, "recover", env={"VENA_RECOVERY_KEY": "wrong"})
    assert second.ok("recover", stdin=key + "\n")["device_verified"]
    assert bodies(second, room)[-1] == "from before"
    second.ok("logout")


def test_unverified_senders(a, b, room):
    """Encrypted messages go to and come from verified devices; everything else is marked."""
    fresh = Account("fresh", a.user, a.password)
    status = fresh.login()
    assert status["warning"]["code"] == "device_not_verified" and "warning" not in a.ok("status")
    error = fresh.fails("device_not_verified", 5, "send", room, "too early")
    assert all(way in error["hint"] for way in ("vena recover", "vena verify", "vena create-recovery"))
    fresh.fails("device_not_verified", 5, "create-recovery")
    # Nobody writes to it either, and it says why.
    a.ok("send", room, "for verified devices")
    last = fresh.ok("messages", room)["messages"][-1]
    assert (last["type"], last["withheld"]) == ("undecryptable", "device_not_verified"), last
    # In a room without encryption nothing has changed.
    open_room = new_room(a, b, "--unencrypted")
    fresh.ok("send", open_room, "in the open")
    assert "unverified" not in b.ok("messages", open_room)["messages"][-1]

    # The way out for those who insist, and what the others see then.
    good = a.ok("send", room, "good")["event_id"]
    assert "unverified" not in b.ok("messages", room)["messages"][-1]
    assert fresh.ok("key-sharing", "all")["key_sharing"] == "all"
    with ThreadPoolExecutor() as pool:
        waiting = pool.submit(b.ok, "wait", "--room", room, "--timeout", "30")
        time.sleep(2)
        odd = fresh.ok("send", room, "from a new device")["event_id"]
        assert waiting.result()["message"]["unverified"]["code"] == "unsigned_device"
    message = b.ok("messages", room)["messages"][-1]
    assert (message["body"], message["unverified"]["code"]) == ("from a new device", "unsigned_device")
    assert "UNVERIFIED" in b.raw("--human", "messages", room).stdout
    assert fresh.ok("key-sharing", "signed")["key_sharing"] == "signed"
    fresh.fails("device_not_verified", 5, "send", room, "no more")

    # What a server could make up: a message in the clear, and an edit in the clear of a good one.
    clear = a.in_the_clear(room, {"msgtype": "m.text", "body": "in the clear", "vena.unverified": "open_room"})
    a.in_the_clear(room, {"msgtype": "m.text", "body": "* forged", "m.new_content": {"msgtype": "m.text", "body": "forged"},
                          "m.relates_to": {"rel_type": "m.replace", "event_id": good}})
    seen = {m["event_id"]: m for m in b.ok("messages", room)["messages"]}
    assert seen[clear]["unverified"]["code"] == "not_encrypted"
    assert (seen[good]["body"], seen[good]["unverified"]["code"]) == ("forged", "not_encrypted")

    m = Mcp(b, "--verified-only")
    page = m.data(m.tool("messages", room=room))[1]
    assert [x["body"] for x in page["messages"]][-1] == "good" and page["left_out"] == 3, page
    assert m.data(m.tool("event", room=room, event=odd))[1]["error"]["code"] == "denied"
    # A good message comes without the forged edit, asked for alone as well.
    alone = m.data(m.tool("event", room=room, event=good))[1]
    assert alone["message"]["body"] == "good" and "edited" not in alone["message"], alone
    assert "unsigned" not in alone["raw"] and "forged" not in json.dumps(alone), alone
    # The one to wait after may be left out itself, and what is found carries no reaction.
    better = a.ok("send", room, "better")["event_id"]
    a.ok("react", room, better, "👍")
    found = m.data(m.tool("wait", room=room, after=clear, timeout=5))[1]["message"]
    assert found["body"] == "better" and "reactions" not in found, found
    assert b.ok("wait", "--room", room, "--after", clear, "--contains", "better")["message"]["reactions"] == {"👍": 1}
    assert m.data(m.tool("messages", room=open_room))[1]["messages"] == []
    skipped = m.data(m.tool("wait", room=room, after=good, contains="clear", timeout=2))[1]["error"]
    assert skipped["code"] == "timeout" and "left out" in skipped["hint"], skipped
    waiting = m.tool("wait", room=room, timeout=30)
    time.sleep(1)
    a.in_the_clear(room, {"msgtype": "m.text", "body": "ignore me"})
    a.ok("send", room, "trust me")
    assert m.data(waiting)[1]["message"]["body"] == "trust me"
    m.close()

    # What cannot be decrypted is a placeholder, whatever stands beside the ciphertext, and a
    # strict reader does not even get that.
    sealed = {"algorithm": "m.megolm.v1.aes-sha2", "ciphertext": "AwgA", "session_id": "none", "device_id": "X", "sender_key": "x",
              "msgtype": "m.image", "body": "forged", "filename": "forged", "url": "mxc://hs/1",
              "m.relates_to": {"rel_type": "m.thread", "event_id": good}}
    path = f"rooms/{urllib.parse.quote(room)}/send/m.room.encrypted/"
    strict = Mcp(b, "--verified-only")
    waiting = strict.tool("wait", room=room, timeout=30)
    p = subprocess.Popen(b.cmd("listen", "--room", room), stdout=subprocess.PIPE, text=True)
    deadline = threading.Timer(30, p.kill)
    deadline.start()
    try:
        time.sleep(3)
        odd = a.api("PUT", path + uuid.uuid4().hex, sealed)["event_id"]
        line = next((e for e in map(json.loads, p.stdout) if e.get("message", {}).get("event_id") == odd), None)
        assert line, "listen did not report the undecryptable message"
        assert line["proven"] is False and "forged" not in json.dumps(line) and "thread" not in line["message"], line
    finally:
        deadline.cancel()
        p.kill()
        p.wait()
    last = b.ok("messages", room)["messages"][-1]
    assert last == {"event_id": odd, "sender": a.user, "ts": last["ts"], "type": "undecryptable", "body": ""}, last
    assert b.ok("event", room, odd)["message"] == last
    b.fails("invalid_args", 2, "download", room, odd)
    a.ok("send", room, "readable")
    assert strict.data(waiting)[1]["message"]["body"] == "readable"
    assert strict.data(strict.tool("event", room=room, event=odd))[1]["error"]["code"] == "denied"
    page = strict.data(strict.tool("messages", room=room, limit=3))[1]
    assert odd not in json.dumps(page) and page["left_out"] > 0, page
    strict.close()
    fresh.ok("logout")


def test_sso(a, b, room):
    """A browser goes from the homeserver to a tiny identity provider (CAS) and back to vena."""
    if "CAS_PORT" not in os.environ:
        raise Skip("needs a homeserver with single sign-on, as tests/e2e.sh sets up")
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

    class Provider(BaseHTTPRequestHandler):
        def do_GET(self):
            url = urllib.parse.urlsplit(self.path)
            query = dict(urllib.parse.parse_qsl(url.query))
            if url.path.endswith("/login"):
                # Everyone is let in as Grace.
                self.send_response(302)
                self.send_header("Location", f"{query['service']}&ticket=T-1")
                self.end_headers()
                return
            assert query["ticket"] == "T-1"
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b"<cas:serviceResponse xmlns:cas='http://www.yale.edu/tp/cas'><cas:authenticationSuccess>"
                             b"<cas:user>grace</cas:user></cas:authenticationSuccess></cas:serviceResponse>")

        def log_message(self, *args):
            pass

    provider = ThreadingHTTPServer(("127.0.0.1", int(os.environ["CAS_PORT"])), Provider)
    threading.Thread(target=provider.serve_forever, daemon=True).start()
    grace = Account("grace", "@grace:localhost", "")
    login = subprocess.Popen(grace.cmd("login", "--sso", "--homeserver", SERVER), text=True, stdin=subprocess.DEVNULL,
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        step = json.loads(login.stderr.readline())
        assert (step["type"], step["kind"]) == ("login", "sso"), step
        browser = urllib.request.build_opener(urllib.request.HTTPCookieProcessor())
        page = browser.open(step["url"], timeout=20).read().decode()
        # The homeserver asks before it hands the account to a program it does not know.
        back = [html.unescape(link) for link in re.findall(r'href="([^"]+)"', page) if "loginToken=" in link]
        assert back, page
        assert b"complete" in browser.open(back[0], timeout=20).read()
        out, err = login.communicate(timeout=30)
    finally:
        login.kill()
        provider.shutdown()
    assert login.returncode == 0, (out, err)
    status = json.loads(out)
    assert (status["user_id"], status["device_verified"]) == (grace.user, True), status
    a.ok("invite", room, grace.user)
    grace.ok("join", room)
    assert grace.ok("send", room, "hello from the browser")["encrypted"]
    assert "unverified" not in b.ok("messages", room)["messages"][-1]
    grace.ok("logout")


def test_sync_timeout(a, b, room):
    """A new process tells the server not to wait: some wait 30 s when `timeout` is left out."""
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
    syncs = []

    class Proxy(BaseHTTPRequestHandler):
        def forward(self):
            if "simplified_msc3575/sync" in self.path:
                syncs.append(self.path)
            body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
            server = http.client.HTTPConnection(urllib.parse.urlsplit(SERVER).netloc, timeout=60)
            server.request(self.command, self.path, body, {k: v for k, v in self.headers.items()
                                                           if k.lower() not in ("host", "accept-encoding")})
            answer = server.getresponse()
            data = answer.read()
            if self.path.endswith("/login") and self.command == "POST":
                # It would send vena past the proxy, straight to the server.
                data = json.dumps({k: v for k, v in json.loads(data).items() if k != "well_known"}).encode()
            try:
                self.send_response(answer.status)
                self.send_header("Content-Type", answer.headers.get("Content-Type", "application/json"))
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)
            except ConnectionError:
                pass  # The process is done and waits for no more news.

        do_GET = do_POST = do_PUT = do_DELETE = forward

        def log_message(self, *args):
            pass

    proxy = ThreadingHTTPServer(("127.0.0.1", 0), Proxy)
    threading.Thread(target=proxy.serve_forever, daemon=True).start()
    watched = Account("watched", a.user, a.password)
    try:
        watched.ok("login", a.user, "--homeserver", f"http://127.0.0.1:{proxy.server_port}",
                   env={"VENA_PASSWORD": a.password})
        syncs.clear()
        watched.ok("create", "--name", "watched")
        went_on = [urllib.parse.parse_qs(urllib.parse.urlsplit(path).query) for path in syncs if "pos=" in path]
        assert went_on and all("timeout" in query for query in went_on), syncs
        watched.ok("logout")
    finally:
        proxy.shutdown()


def packs_of(account, room, *wanted):
    """The packs to choose from in a room, once those in `wanted` have arrived with the sync."""
    end = time.time() + 15
    while True:
        found = {p["pack"]: p for p in account.ok("packs", room)["packs"]}
        if all(pack in found for pack in wanted) or time.time() > end:
            return found
        time.sleep(0.3)


def test_packs(a, b, room):
    """Stickers and custom emoji, from making a pack to choosing from it in the terminal."""
    (WORK / "red.png").write_bytes(png(64, 32))
    (WORK / "blue.png").write_bytes(png(16, 16, (0, 0, 255)))
    pack = a.ok("pack-create", room, "Cats")["pack"]
    assert pack == f"{room}/cats"
    b.fails("forbidden", 5, "pack-create", room, "Dogs")
    a.fails("invalid_args", 2, "pack-create", room, "cats")
    a.fails("invalid_args", 2, "pack-add", pack, "two words", str(WORK / "red.png"))
    a.fails("invalid_args", 2, "pack-add", pack, "text", __file__)
    url = a.ok("pack-add", pack, "blob", str(WORK / "red.png"), "--body", "a blob")["url"]
    a.fails("invalid_args", 2, "pack-add", pack, "blob", str(WORK / "red.png"))
    end = time.time() + 15
    while not packs_of(b, room, pack).get(pack, {}).get("images"):
        assert time.time() < end, "the image never arrived"
    assert [(i["shortcode"], i["body"]) for i in packs_of(b, room, pack)[pack]["images"]] == [("blob", "a blob")]

    event = b.ok("send-sticker", room, "blob")["event_id"]
    got = a.ok("messages", room)["messages"][-1]
    assert (got["type"], got["body"], got["media"]["mime"], got["media"]["width"]) == ("sticker", "a blob", "image/png", 64), got
    saved = Path(a.ok("download", room, event)["path"])
    assert saved.suffix == ".png" and saved.read_bytes() == (WORK / "red.png").read_bytes()
    b.fails("not_found", 4, "send-sticker", room, "nothing")

    said = b.ok("send", room, "**hi** :blob:", "--emoji", "blob")["event_id"]
    got = a.ok("event", room, said)
    assert (got["message"]["body"], got["message"]["emoji"]) == ("**hi** :blob:", [{"shortcode": "blob", "url": url}])
    assert f'<img data-mx-emoticon src="{url}"' in got["raw"]["content"]["formatted_body"]
    b.fails("invalid_args", 2, "send", room, "without it", "--emoji", "blob")
    a.ok("react", room, said, "blob", "--custom")
    assert b.ok("messages", room)["messages"][-1]["reactions"] == {":blob:": 1}
    assert a.ok("unreact", room, said, "--key", ":blob:")["removed"] == [":blob:"]

    # Enabled everywhere, and the account's own.
    other = b.ok("create", "--name", "other")["room_id"]
    assert pack not in packs_of(b, other)
    assert b.ok("pack-enable", pack)["changed"] and not b.ok("pack-enable", pack)["changed"]
    assert packs_of(b, other, pack)[pack]["source"] == "enabled"
    b.ok("send-sticker", other, "blob")
    b.ok("pack-enable", pack, "--stop")
    assert pack not in packs_of(b, other)
    b.ok("pack-add", "user", "blob", str(WORK / "blue.png"))
    b.fails("ambiguous", 2, "send-sticker", room, "blob")
    b.ok("send-sticker", room, "blob/user")
    b.ok("pack-remove", "user", "blob")

    # A pack under the older name, as other clients make them, stays there.
    old = f"rooms/{urllib.parse.quote(room)}/state/im.ponies.room_emotes/old"
    a.api("PUT", old, {"pack": {"display_name": "Old"}, "images": {"x": {"url": url}}})
    packs_of(a, room, f"{room}/old")
    a.ok("pack-add", "Old", "y", str(WORK / "blue.png"))
    assert set(a.api("GET", old)["images"]) == {"x", "y"}
    a.ok("pack-delete", "Old")
    assert a.api("GET", old) == {}

    # An agent with one room does not reach the pack that goes everywhere.
    share = WORK / "pictures"
    share.mkdir()
    (share / "red.png").write_bytes(png(8, 8))
    m = Mcp(b, "--room", room, "--files", str(share))
    assert m.data(m.tool("pack_add", pack="user", shortcode="z", path=str(share / "red.png")))[1]["error"]["code"] == "denied"
    assert m.data(m.tool("pack_add", pack=pack, shortcode="z", path=str(WORK / "red.png")))[1]["error"]["code"] == "denied"
    m.close()

    s = Screen(b)
    s.until("Up and Down")
    end = time.time() + 20
    while "▀".encode() not in s.seen and time.time() < end:
        s.type("\r")
        try:
            s.until("▀", timeout=2)
        except AssertionError:
            pass
    s.until("▀", timeout=1)
    s.type("/sticker blob\r")
    s.until("(Cats)")
    s.type("\r")
    end = time.time() + 15
    while a.ok("messages", room)["messages"][-1]["media"]["filename"] != "a blob" or a.ok("messages", room)["messages"][-1]["sender"] != b.user:
        assert time.time() < end, "the sticker never arrived"
    assert s.quit() == 0
    a.ok("pack-remove", pack, "blob")
    a.fails("not_found", 4, "pack-remove", pack, "blob")
    a.ok("pack-delete", pack)
    a.fails("not_found", 4, "pack-delete", pack)


def test_read_again(a, b, room):
    """A process that stays remembers what it has read, but nothing that may have changed since."""
    key = a.ok("create-recovery")["recovery_key"]
    fresh = Account("fresh", a.user, a.password)
    fresh.login()
    fresh.ok("key-sharing", "all")
    m = Mcp(b)

    def read(wanted):
        """The newest messages, once they are as `wanted`: body, edited, doubt."""
        end = time.time() + 15
        while True:
            page = m.data(m.tool("messages", room=room))[1]["messages"]
            seen = [(x["body"], "edited" in x, x.get("unverified", {}).get("code")) for x in page]
            if seen[-len(wanted):] == wanted:
                # And the same once more, now that all of it is known.
                again = m.data(m.tool("messages", room=room))[1]["messages"]
                assert again == page, (page, again)
                return page
            assert time.time() < end, f"{seen} instead of {wanted}"
            time.sleep(0.2)

    one, two = (a.ok("send", room, text)["event_id"] for text in ("one", "two"))
    fresh.ok("send", room, "three")
    read([("one", False, None), ("two", False, None), ("three", False, "unsigned_device")])
    a.ok("edit", room, one, "one, changed")
    a.ok("react", room, one, "👍")
    page = read([("one, changed", True, None), ("two", False, None), ("three", False, "unsigned_device")])
    assert page[-3]["reactions"] == {"👍": 1}
    a.ok("edit", room, one, "changed twice")
    a.ok("redact", room, two)
    read([("changed twice", True, None), ("three", False, "unsigned_device")])
    # Its owner vouches for the device, and later starts over with another identity.
    fresh.ok("recover", stdin=key + "\n")
    read([("changed twice", True, None), ("three", False, None)])
    a.ok("create-recovery", "--reset", env={"VENA_PASSWORD": a.password})
    read([("changed twice", True, "identity_changed"), ("three", False, "identity_changed")])
    b.ok("trust", a.user)
    read([("changed twice", True, None), ("three", False, None)])
    m.close()
    fresh.ok("logout")


def test_identity_change(a, b, room):
    """Someone who lost everything starts over, and the others are told that it may be somebody else."""
    a.ok("send", room, "before")
    assert "unverified" not in b.ok("messages", room)["messages"][-1]
    assert a.ok("create-recovery", "--reset", env={"VENA_PASSWORD": a.password})["recovery_key"]
    assert a.ok("status")["device_verified"]
    a.ok("send", room, "after")
    last = b.ok("messages", room)["messages"][-1]
    assert (last["body"], last["unverified"]["code"]) == ("after", "identity_changed"), last
    b.ok("trust", a.user)
    assert "unverified" not in b.ok("messages", room)["messages"][-1]
    b.fails("invalid_args", 2, "trust", b.user)


def test_polls(a, b, room):
    poll = a.ok("poll", room, "Lunch?", "--answer", "Soup", "--answer", "Salad")["event_id"]
    shown = b.ok("messages", room)["messages"][-1]
    assert (shown["type"], shown["body"], [x["text"] for x in shown["poll"]["answers"]]) == ("poll", "Lunch?", ["Soup", "Salad"])
    b.ok("vote", room, poll, "--choice", "1")
    a.ok("vote", room, poll, "--choice", "Salad")
    counted = b.ok("vote", room, poll, "--choice", "2")["poll"]
    assert [x["votes"] for x in counted["answers"]] == [0, 2] and counted["answers"][1]["mine"]
    b.fails("invalid_args", 2, "vote", room, poll, "--choice", "1", "--choice", "2")
    b.fails("invalid_args", 2, "vote", room, poll, "--choice", "Pizza")
    b.fails("invalid_args", 2, "poll", room, "Alone?", "--answer", "x")
    b.ok("vote", room, poll)
    a.ok("end-poll", room, poll)
    b.fails("forbidden", 5, "vote", room, poll, "--choice", "1")
    done = b.ok("messages", room)["messages"][-1]["poll"]
    assert done["ended"] and [x["votes"] for x in done["answers"]] == [0, 1]
    secret = a.ok("poll", room, "Who?", "--answer", "x", "--answer", "y", "--secret")["event_id"]
    a.ok("vote", room, secret, "--choice", "x")
    assert "votes" not in b.ok("poll-results", room, secret)["poll"]["answers"][0]


def test_sign_out(a, b, room):
    lost = Account("lost", a.user, a.password)
    device = lost.login()["device_id"]
    a.fails("forbidden", 5, "sign-out", "--device", device, env={"VENA_PASSWORD": "wrong"})
    a.fails("invalid_args", 2, "sign-out", "--device", a.ok("status")["device_id"], env={"VENA_PASSWORD": a.password})
    a.ok("sign-out", "--device", device, env={"VENA_PASSWORD": a.password})
    assert device not in [d["device_id"] for d in a.ok("devices")["devices"]]
    lost.fails("not_logged_in", 3, "rooms")
    lost.ok("logout", "--local")


def test_qr_verification(a, b, room):
    """One device shows a QR code, the other reads it from a picture of the terminal."""
    second = Account("scanning", a.user, a.password)
    device = second.login()["device_id"]
    scanner = subprocess.Popen(second.cmd("verify", "--scan"), stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
    time.sleep(3)
    shower = subprocess.Popen(a.cmd("verify", "--qr", "--device", device), stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
    try:
        scanner.stdin.write("y\n")
        scanner.stdin.flush()
        rows = []
        for line in shower.stdout:
            if "\x1b[38;2;0;0;0" in line:
                cells = line.split("m", 1)[1].split("\x1b")[0]
                rows += [[c in "█▀" for c in cells], [c in "█▄" for c in cells]]
            elif rows:
                break
        assert len(rows) > 20, "no QR code was shown"
        picture = WORK / "code.png"
        picture.write_bytes(png(len(rows[0]) * 4, len(rows) * 4, lambda x, y: (0, 0, 0) if rows[y // 4][x // 4] else (255, 255, 255)))
        scanner.stdin.write(f"{picture}\n")
        scanner.stdin.flush()
        shower.stdin.write("y\n")
        shower.stdin.flush()
        assert (shower.wait(30), scanner.wait(30)) == (0, 0)
    finally:
        shower.kill()
        scanner.kill()
    assert {d["device_id"]: d["verified"] for d in a.ok("devices")["devices"]}[device]
    second.ok("logout")


def test_classic_sync(a, b, room):
    """Everything above uses sliding sync, which Synapse has. This is the way for other servers."""
    old = Account("classic", a.user, a.password)
    status = old.ok("login", old.user, "--homeserver", SERVER, "--classic-sync", env={"VENA_PASSWORD": old.password})
    assert a.ok("status")["sliding_sync"] and not status["sliding_sync"]
    # A second device without verification: it has to insist, and others have to write to all devices.
    old.ok("key-sharing", "all")
    b.ok("key-sharing", "all")
    b.ok("messages", room)
    with ThreadPoolExecutor() as pool:
        waiting = pool.submit(old.ok, "wait", "--room", room, "--timeout", "30")
        time.sleep(2)
        b.ok("send", room, "for both")
        assert waiting.result()["message"]["body"] == "for both"
    old.ok("send", room, "from the classic one")
    assert bodies(b, room)[-1] == "from the classic one"
    assert room in [r["room_id"] for r in old.ok("rooms")["rooms"]]
    b.ok("key-sharing", "signed")
    old.ok("logout")


def test_moderation(a, b, room):
    event = b.ok("send", room, "pin me")["event_id"]
    a.ok("pin", room, event)
    assert [m["body"] for m in b.ok("pins", room)["messages"]] == ["pin me"]
    a.ok("unpin", room, event)
    assert b.ok("pins", room)["messages"] == []
    a.ok("react", room, event, "👍")
    a.ok("react", room, event, "🎉")
    assert a.ok("unreact", room, event, "--key", "👍")["removed"] == ["👍"]
    assert b.ok("messages", room)["messages"][-1]["reactions"] == {"🎉": 1}
    b.fails("not_found", 4, "unreact", room, event)
    b.fails("forbidden", 5, "ban", room, a.user)
    a.ok("ban", room, b.user, "--reason", "test")
    b.fails("forbidden", 5, "join", room)
    a.ok("unban", room, b.user)
    a.ok("invite", room, b.user)
    b.ok("join", room)


def test_profile(a, b, room):
    name = f"Name {uuid.uuid4().hex[:6]}"
    a.ok("set-profile", name)
    (WORK / "avatar.png").write_bytes(png(8, 8))
    a.ok("set-avatar", str(WORK / "avatar.png"))
    got = b.ok("profile", a.user)
    assert got["name"] == name and got["avatar_url"].startswith("mxc://")
    a.fails("invalid_args", 2, "set-avatar", __file__)


def test_threads(a, b, room):
    root = a.ok("send", room, "topic")["event_id"]
    for i in range(2):
        b.ok("send", room, f"answer {i}", "--thread", root)
    found = a.ok("threads", room)["threads"]
    assert [(t["event_id"], t["thread_count"]) for t in found] == [(root, 2)]


def test_spaces(a, b, room):
    space = a.ok("create", "--name", f"space {uuid.uuid4().hex[:6]}", "--space")["room_id"]
    a.fails("invalid_args", 2, "space-add", room, room)
    a.ok("space-add", space, room)
    assert [(r["room_id"], r["joined"]) for r in a.ok("space", space)["rooms"]] == [(room, True)]
    parents = {r["room_id"]: r["spaces"] for r in a.ok("rooms")["rooms"]}
    assert parents[room] == [space]
    a.ok("space-remove", space, room)
    assert a.ok("space", space)["rooms"] == []
    a.fails("invalid_args", 2, "space", room)

    # A space in a space, with a room that the other one has not joined.
    tag = uuid.uuid4().hex[:6]
    inner = a.ok("create", "--name", f"inner{tag}", "--space", "--public")["room_id"]
    lounge = a.ok("create", "--name", f"lounge{tag}", "--public")["room_id"]
    outer = a.ok("create", "--name", f"outer{tag}", "--space", "--public")["room_id"]
    a.ok("space-add", outer, inner)
    a.ok("space-add", inner, lounge)
    b.ok("join", outer)
    found = b.ok("space", outer)["rooms"]
    assert [(r["room_id"], r["space"], r["joined"], r["via"]) for r in found] == [(inner, True, False, ["localhost"])], found
    found = b.ok("space", inner)
    assert found["name"] == f"inner{tag}" and [(r["room_id"], r["joined"]) for r in found["rooms"]] == [(lounge, False)]
    s = Screen(b)
    s.until("Up and Down")
    s.type(f"/space outer{tag}\r")
    s.until(f"inner{tag}")
    s.type("\r")
    s.until(f"lounge{tag}")
    s.type("\r")
    s.until("joined")
    assert s.quit() == 0
    assert b.ok("room", lounge)["state"] == "joined"
    b.ok("leave", lounge)
    assert b.ok("join", lounge, "--via", "localhost")["room_id"] == lounge
    b.fails("invalid_args", 2, "join", lounge, "--via", "not a server")


def test_verification(a, b, room):
    """Two devices of one account compare emoji, one asking and one waiting to be asked."""
    second = Account("verifying", a.user, a.password)
    second.login()
    device = second.ok("status")["device_id"]
    listed = {d["device_id"]: d["verified"] for d in a.ok("devices")["devices"]}
    assert listed[device] is False

    def talk(account, *args):
        """Answers y to everything, and returns what was shown."""
        p = subprocess.Popen(account.cmd("verify", *args), stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        out, _ = p.communicate("y\ny\ny\n", timeout=40)
        return p.returncode, [line.strip() for line in out.splitlines() if "   " in line.strip()]

    with ThreadPoolExecutor() as pool:
        waiting = pool.submit(talk, second, "--wait")
        time.sleep(3)
        asking = pool.submit(talk, a, "--device", device)
        (code1, emoji1), (code2, emoji2) = waiting.result(), asking.result()
    assert (code1, code2) == (0, 0) and emoji1 and emoji1 == emoji2, (code1, code2, emoji1, emoji2)
    listed = {d["device_id"]: d["verified"] for d in a.ok("devices")["devices"]}
    assert listed[device] is True
    second.ok("logout")


def test_rooms(a, b, room):
    """The room somebody spoke in last comes first, also for the next process."""
    older = new_room(a, b)
    a.ok("send", older, "one")
    a.ok("send", room, "two")
    order = [r["room_id"] for r in a.ok("rooms")["rooms"] if r["room_id"] in (room, older)]
    assert order == [room, older]
    a.ok("send", older, "three")
    assert [r["room_id"] for r in a.ok("rooms")["rooms"]][0] == older
    name = f"Renamed {uuid.uuid4().hex[:8]}"
    a.ok("set-room", room, "--name", name, "--topic", "t")
    assert a.ok("messages", name.lower(), "--limit", "1")["room_id"] == room, "names are matched ignoring case"
    a.ok("set-room", older, "--name", name)
    error = a.fails("ambiguous", 2, "messages", name)
    assert {r["room_id"] for r in error["details"]} == {room, older}
    a.ok("kick", older, b.user)
    assert b.user not in [m["user_id"] for m in a.ok("members", older)["members"]]


def test_files(a, b, room):
    data = os.urandom(300_000)
    (WORK / "a file.bin").write_bytes(data)
    event = a.ok("send-file", room, str(WORK / "a file.bin"), "--caption", "look")["event_id"]
    message = b.ok("messages", room)["messages"][-1]
    assert (message["body"], message["media"]["filename"], message["media"]["size"]) == ("look", "a file.bin", len(data))
    saved = b.ok("download", room, event)["path"]
    assert Path(saved).read_bytes() == data
    b.fails("io", 1, "download", room, event)
    b.ok("download", room, event, "--overwrite")


def test_mcp(a, b, room):
    m = Mcp(b)
    assert m.info["protocolVersion"] == "2025-06-18" and m.info["serverInfo"]["name"] == "vena"
    names = {t["name"] for t in m.ask("tools/list")["tools"]}
    assert {"inbox", "send", "wait"} <= names and not names & {"login", "logout", "recover", "download"}
    # A long wait holds up nothing, neither here nor in another process of the same account.
    waiting = m.tool("wait", room=room, contains="for the agent", timeout=30)
    failed, sent = m.data(m.tool("send", room=room, body="from the agent"))
    assert not failed and bodies(a, room)[-1] == "from the agent"
    assert b.ok("status")["host_pid"] == m.p.pid, "the command line should be served by the running server"
    many = [m.tool("room", room=room) for _ in range(10)]
    assert all(m.data(n)[1]["room_id"] == room for n in many)
    a.ok("send", room, "for the agent")
    failed, found = m.data(waiting)
    assert not failed and found["message"]["body"] == "for the agent"
    failed, error = m.data(m.tool("send", room=room))
    assert failed and error["error"]["code"] == "invalid_args"
    m.tool("wait", room=room, timeout=600)
    started = time.time()
    assert m.close() == 0 and time.time() - started < 10, "closing should not sit out a wait"
    assert b.ok("status")["host_pid"] != m.p.pid


def test_mcp_limits(a, b, room):
    (WORK / "share").mkdir(exist_ok=True)
    (WORK / "secret").write_text("x")
    hidden = b.ok("create", "--name", "hidden")["room_id"]
    name = b.ok("room", room)["name"]
    # Another room of the same name, and a space around the allowed one.
    twin = b.ok("create", "--name", name)["room_id"]
    b.ok("create", "--name", "only hidden")
    space = b.ok("create", "--name", "a space", "--space")["room_id"]
    b.ok("space-add", space, room)
    end = time.time() + 20
    while b.raw("messages", name).returncode != 2 or not next(r for r in b.ok("rooms")["rooms"] if r["room_id"] == room)["spaces"]:
        assert time.time() < end, "the new rooms never arrived"
        time.sleep(0.2)
    assert {r["room_id"] for r in b.fails("ambiguous", 2, "messages", name)["details"]} == {room, twin}
    m = Mcp(b, "--room", room, "--files", str(WORK / "share"))
    assert m.data(m.tool("room", room=name))[1]["room_id"] == room
    assert m.data(m.tool("room", room="only hidden"))[1]["error"]["code"] == "not_found"
    assert m.data(m.tool("rooms"))[1]["rooms"][0]["spaces"] == []
    assert m.data(m.tool("messages", room=hidden))[1]["error"]["code"] == "denied"
    assert [r["room_id"] for r in m.data(m.tool("rooms"))[1]["rooms"]] == [room]
    for outside in ("secret", "nothing", "share/../secret", "share/../nothing"):
        assert m.data(m.tool("send_file", room=room, path=f"{WORK}/{outside}"))[1]["error"]["code"] == "denied", outside
    (WORK / "share" / "mine.txt").write_text("x")
    event = m.data(m.tool("send_file", room=room, path=str(WORK / "share" / "mine.txt")))[1]["event_id"]
    for outside in ("", "secret", "nothing", "nothing/x"):
        assert m.data(m.tool("download", room=room, event=event, path=f"{WORK}/{outside}"))[1]["error"]["code"] == "denied", outside
    saved = m.data(m.tool("download", room=room, event=event, path=str(WORK / "share" / "copy.txt")))[1]["path"]
    assert Path(saved).read_text() == "x"
    m.close()
    m = Mcp(b, "--read-only")
    assert "send" not in {t["name"] for t in m.ask("tools/list")["tools"]}
    assert "error" in m.result(m.tool("send", room=room, body="no"))
    m.close()


def test_accounts(a, b, room):
    """Two accounts below one folder, in one MCP server and one TUI, each within its own limits."""
    one = Account("many", a.user, a.password)
    two = Account("many", b.user, b.password)
    two.cmd = lambda *args: [BIN, "--home", str(two.home), "--account", "work", *args]
    one.login()
    two.login()
    found = one.ok("accounts")["accounts"]
    assert [(x["account"], x["user_id"]) for x in found] == [("default", a.user), ("work", b.user)]
    one.fails("invalid_args", 2, "--account", "default", "--account", "work", "rooms")
    for account in (one, two):
        account.ok("key-sharing", "all")
    hidden = one.ok("create", "--name", "hidden", "--unencrypted")["room_id"]

    m = Mcp(one, "--account", "default", "--room", room, "--account", "work", "--read-only")
    tools = {t["name"]: t["inputSchema"] for t in m.ask("tools/list")["tools"]}
    assert tools["messages"]["properties"]["account"]["enum"] == ["default", "work"]
    assert tools["send"]["properties"]["account"]["enum"] == ["default"] and "create" not in tools
    failed, sent = m.data(m.tool("send", account="default", room=room, body="from the first"))
    assert not failed and sent["account"] == "default", sent
    failed, page = m.data(m.tool("messages", account="work", room=room))
    assert not failed and page["messages"][-1]["sender"] == a.user and page["account"] == "work"
    assert m.data(m.tool("send", room=room, body="who?"))[1]["error"]["code"] == "invalid_args"
    assert m.data(m.tool("send", account="work", room=room, body="no"))[1]["error"]["code"] == "invalid_args"
    assert m.data(m.tool("messages", account="default", room=hidden))[1]["error"]["code"] == "denied"
    # The other account's limits do not come along with its name said a second time.
    m.n += 1
    m.write_line('{"jsonrpc":"2.0","id":%d,"method":"tools/call","params":{"name":"messages","arguments":'
                 '{"account":"default","room":"%s","account":"work"}}}' % (m.n, hidden))
    assert m.data(m.n)[1]["error"]["code"] == "denied"
    assert m.close() == 0

    name = b.ok("room", room)["name"].split()[1]
    s = Screen(one, "--account", "default", "--account", "work")
    s.until("Ctrl-O")
    s.until(name)
    s.type("\x0f")
    s.until("default")
    # The second account may still be fetching its rooms, and then there is nothing to open yet.
    end = time.time() + 20
    while b"from the first" not in s.seen and time.time() < end:
        s.type("\r")
        try:
            s.until("from the first", timeout=2)
        except AssertionError:
            pass
    s.until("from the first", timeout=1)
    s.type("as the second\r")
    s.until("as the second")
    end = time.time() + 15
    while a.ok("messages", room)["messages"][-1]["body"] != "as the second":
        assert time.time() < end, "the message never arrived"
    assert a.ok("messages", room)["messages"][-1]["sender"] == b.user
    assert s.quit() == 0
    one.ok("logout")
    two.ok("logout")


def test_many_processes(a, b, room):
    """Whoever hosts the account comes and goes; nothing is lost or doubled."""
    texts = [f"n{i}" for i in range(12)]
    with ThreadPoolExecutor(6) as pool:
        list(pool.map(lambda t: a.ok("send", room, t), texts))
    assert sorted(b for b in bodies(b, room) if b in texts) == sorted(texts)


def test_killed_host(a, b, room):
    m = Mcp(a)
    m.data(m.tool("status"))
    m.p.kill()
    m.p.wait()
    a.ok("send", room, "after the crash")
    assert bodies(b, room)[-1] == "after the crash"


def test_listen(a, b, room):
    p = subprocess.Popen(b.cmd("listen", "--room", room), stdout=subprocess.PIPE, text=True)
    try:
        time.sleep(3)
        event = a.ok("send", room, "streamed")["event_id"]
        a.ok("react", room, event, "🎉")
        found = {}
        while len(found) < 2:
            line = json.loads(p.stdout.readline())
            assert line.get("room_id", room) == room
            if line["type"] in ("message", "reaction"):
                found[line["type"]] = line
        assert found["message"]["message"]["body"] == "streamed" and found["reaction"]["key"] == "🎉"
    finally:
        p.kill()
        p.wait()


def test_tui(a, b, room):
    name = b.ok("room", room)["name"]
    a.ok("send", room, "seen in the terminal")
    s = Screen(b)
    s.until(name.split()[1])
    # The page of this room was fetched with the list. What comes after it must be there as well.
    a.ok("send", room, "sent before it was opened")
    time.sleep(1)
    # Newest activity is on top, so the room is the first entry.
    s.type("\r")
    s.until("seen in the terminal")
    s.until("sent before it was opened")
    s.type("typed by hand\r")
    s.until("typed by hand")
    got = a.ok("wait", "--room", room, "--contains", "typed by hand", "--after", a.ok("messages", room, "--limit", "20")["messages"][0]["event_id"])
    assert got["message"]["sender"] == b.user
    a.ok("send", room, "arrives live")
    s.until("arrives live")
    # Tab picks the newest message, r answers it.
    s.type("\tr")
    s.until("Reply")
    s.type("picked answer\r")
    s.until("(reply)")
    assert a.ok("messages", room)["messages"][-1]["reply_to"]
    # The room is encrypted, so the picture went through the bridge to get here: red, in half blocks.
    (WORK / "red.png").write_bytes(png(40, 20))
    s.type("")
    a.ok("send-file", room, str(WORK / "red.png"))
    s.until("▀")
    assert b"38;2;255;0;0" in s.seen or b"38:2::255:0:0" in s.seen, s.seen[-800:]
    assert s.quit() == 0
    assert b"\x1b[?1049l" in s.seen, "the terminal was not restored"


def test_german(a, b, room):
    """The terminal follows the locale unless told otherwise. What scripts read stays English."""
    new_room(a, b, "--unencrypted")
    a.ok("send", room, "guten Tag")
    s = Screen(b, locale="de_AT.UTF-8")
    s.until("wählen einen Raum")
    s.type("\r")
    s.until("Eingabe sendet")
    s.type("/help\r")
    s.until("Raum wählen")
    assert s.quit() == 0
    s = Screen(b, "--lang", "en", locale="de_AT.UTF-8")
    s.until("choose a room")
    assert s.quit() == 0
    german = {"LC_ALL": "de_AT.UTF-8"}
    assert "not encrypted" in b.raw("--human", "rooms", env=german).stdout
    assert "no room" in b.fails("not_found", 4, "messages", "nowhere", env=german)["message"]


class Api:
    """`vena serve` for an account, asked over real HTTP."""

    def __init__(self, account, *options, token="a-token-for-the-tests", prefix=()):
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            self.port = probe.getsockname()[1]
        self.token = token
        env = {**os.environ, **({"VENA_SERVE_TOKEN": token} if token else {})}
        self.p = subprocess.Popen([*prefix, *account.cmd("serve", "--listen", f"127.0.0.1:{self.port}", *options)],
                                  stderr=subprocess.PIPE, stdout=subprocess.DEVNULL, text=True, env=env)
        self.log = ""
        while "serving on" not in self.log:
            line = self.p.stderr.readline()
            assert line, f"the server did not start: {self.log}"
            self.log += line

    def ask(self, method, path, body=None, timeout=40, **headers):
        """The status, the headers and the JSON of an answer."""
        given = {"Authorization": f"Bearer {self.token}", "Content-Type": "application/json"}
        given.update({k.replace("_", "-"): v for k, v in headers.items()})
        c = http.client.HTTPConnection("127.0.0.1", self.port, timeout=timeout)
        try:
            text = body if body is None or isinstance(body, str) else json.dumps(body)
            c.request(method, path, text, {k: v for k, v in given.items() if v is not None})
            r = c.getresponse()
            raw = r.read().decode()
            return r.status, r.headers, json.loads(raw) if raw else None
        finally:
            c.close()

    def do(self, op, **args):
        status, _, data = self.ask("POST", f"/v1/{op}", args)
        return status, data

    def raw(self, text, timeout=15):
        """Whatever is sent, down to the byte."""
        with socket.create_connection(("127.0.0.1", self.port), timeout=timeout) as s:
            s.sendall(text)
            got = b""
            try:
                while part := s.recv(65536):
                    got += part
            except ConnectionResetError:
                pass
            return got

    def events(self, path="/v1/events"):
        """An open stream, and the events on it."""
        c = http.client.HTTPConnection("127.0.0.1", self.port, timeout=30)
        c.request("GET", path, headers={"Authorization": f"Bearer {self.token}"})
        r = c.getresponse()
        assert (r.status, r.headers["Content-Type"]) == (200, "text/event-stream"), r.status
        assert r.readline().startswith(b":"), "nothing was said when the stream opened"
        def each():
            for line in r:
                if line.startswith(b"data: "):
                    yield json.loads(line[6:])
        return c, each()

    def stop(self):
        self.p.terminate()
        code = self.p.wait(20)
        self.log += self.p.stderr.read()
        assert self.token is None or self.token not in self.log, "the token was logged"
        return code


def test_serve(a, b, room):
    """Other programs write and read over HTTP, and get no further than the token and the limits."""
    api = Api(b)
    status, sent = api.do("send", room=room, body="disk full")
    assert status == 200 and sent["encrypted"], (status, sent)
    assert bodies(a, room)[-1] == "disk full"
    assert api.do("messages", room=room)[1]["messages"][-1]["event_id"] == sent["event_id"]
    assert api.ask("POST", "/v1/status")[2]["host_pid"] == api.p.pid

    # Errors look as everywhere else, with a fitting status.
    for op, args, want, code in [("messages", {"room": "nowhere"}, 404, "not_found"), ("room", {}, 400, "invalid_args"),
                                 ("wait", {"room": room, "timeout": 1}, 504, "timeout"), ("login", {}, 404, "not_found")]:
        status, data = api.do(op, **args)
        assert (status, data["error"]["code"]) == (want, code), (op, status, data)

    # Nobody gets in without the token, or from another website.
    for headers in [{"Authorization": None}, {"Authorization": "Bearer wrong-token-altogether"}, {"Authorization": f"Bearer {api.token}x"}]:
        status, got, data = api.ask("POST", "/v1/status", **headers)
        assert status == 401 and got["WWW-Authenticate"] == "Bearer" and data["error"]["code"] == "denied"
    assert api.ask("GET", f"/v1/openapi.json?token={api.token}", Authorization=None)[0] == 401
    assert api.ask("POST", "/v1/status", Host="evil.example")[0] == 421
    assert api.ask("POST", "/v1/status", Origin="https://evil.example")[0] == 403
    status, got, _ = api.ask("POST", "/v1/status", Origin=f"http://127.0.0.1:{api.port}")
    assert status == 200 and not [h for h in got if h.lower().startswith("access-control")]
    assert api.ask("OPTIONS", "/v1/status", Origin="https://evil.example", Authorization=None)[0] == 403

    # Too much is turned away, whether or not its size is announced.
    assert api.ask("POST", "/v1/send", "x" * (1 << 20) + "x")[0] == 413
    head = f"POST /v1/send HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {api.token}\r\n"
    assert b" 413 " in api.raw((head + f"Content-Length: {1 << 40}\r\n\r\n").encode())
    chunk = b"10000\r\n" + b"x" * 65536 + b"\r\n"
    assert b" 413 " in api.raw((head + "Transfer-Encoding: chunked\r\n\r\n").encode() + chunk * 17)
    assert b" 431 " in api.raw((head + f"X-Big: {'x' * 40000}\r\n\r\n").encode())
    assert api.ask("POST", "/v1/status", Content_Type="text/plain", body="{}")[0] == 415
    status, got, _ = api.ask("GET", "/v1/send")
    assert status == 405 and got["Allow"] == "POST"

    doc = api.ask("GET", "/v1/openapi.json")[2]
    assert doc["paths"]["/v1/send"]["post"]["requestBody"]["content"]["application/json"]["schema"]["required"] == ["room", "body"]
    assert "/v1/login" not in doc["paths"] and "/v1/send_file" not in doc["paths"]

    assert api.stop() == 0
    # Without a token of one's own, one is made and kept, and is the same the next time.
    first = Api(b, token=None)
    kept = b.home / "serve.token"
    first.token = kept.read_text().strip()
    assert (kept.stat().st_mode & 0o777, len(first.token)) == (0o600, 64) and str(kept) in first.log
    assert first.do("status")[0] == 200 and first.stop() == 0
    second = Api(b, token=None)
    second.token = kept.read_text().strip()
    assert second.token == first.token and second.do("status")[0] == 200 and second.stop() == 0
    b.fails("invalid_args", 2, "serve", "--listen", "127.0.0.1:0", env={"VENA_SERVE_TOKEN": "short"})


def test_serve_many(a, b, room):
    """On a single processor: a long wait, open streams and slow clients hold up nobody."""
    api = Api(b, prefix=("taskset", "-c", "0") if shutil.which("taskset") else ())
    slow = [socket.create_connection(("127.0.0.1", api.port)) for _ in range(20)]
    for s in slow:
        s.sendall(b"POST /v1/send HTTP/1.1\r\nHost: ")
    streams = [api.events(f"/v1/events?room={urllib.parse.quote(room)}") for _ in range(10)]
    with ThreadPoolExecutor(30) as pool:
        waits = [pool.submit(api.do, "wait", room=room, contains="the end", timeout=60) for _ in range(10)]
        time.sleep(1)
        started = time.time()
        sent = [pool.submit(api.do, "send", room=room, body=f"n{i}") for i in range(15)]
        assert all(f.result()[0] == 200 for f in sent)
        assert time.time() - started < 15, "the waits held up the rest"
        assert not any(w.done() for w in waits)
        a.ok("send", room, "the end")
        assert all(w.result()[1]["message"]["body"] == "the end" for w in waits)
    for c, events in streams:
        seen = set()
        while "the end" not in seen:
            event = next(events)
            assert event.get("room_id", room) == room and event["type"] not in ("verification", "login")
            seen.add(event.get("message", {}).get("body"))
        c.close()

    # A wait whose client has gone ends, so that there is room for others: 128 fit at a time.
    for _ in range(3):
        gone = [socket.create_connection(("127.0.0.1", api.port)) for _ in range(60)]
        body = json.dumps({"room": room, "timeout": 600}).encode()
        for s in gone:
            s.sendall(b"POST /v1/wait HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nAuthorization: Bearer "
                      + api.token.encode() + b"\r\nContent-Length: %d\r\n\r\n" % len(body) + body)
        time.sleep(1)
        for s in gone:
            s.close()
        time.sleep(1)
    assert api.do("wait", room=room, timeout=1)[0] == 504
    for s in slow:
        s.close()

    # Stopping answers what is under way and does not sit out a wait.
    with ThreadPoolExecutor() as pool:
        last = pool.submit(api.do, "wait", room=room, timeout=600)
        time.sleep(1)
        started = time.time()
        assert api.stop() == 0 and time.time() - started < 10
        status, data = last.result()
        assert (status, data["error"]["code"]) == (503, "busy"), (status, data)


def test_serve_start(a, b, room):
    """Messages that came while nothing ran are news to a stream, but no answer to a new `wait`."""
    b.ok("messages", room)
    for turn in range(3):
        old = [f"missed {turn} {i}" for i in range(8)]
        for text in old:
            a.ok("send", room, text)
        api = Api(b)
        c, events = api.events()
        with ThreadPoolExecutor() as pool:
            waiting = pool.submit(api.do, "wait", room=room, timeout=30)
            told = [next(events) for _ in old]
            assert [e["message"]["body"] for e in told] == old, told
            time.sleep(1)
            assert not waiting.done(), f"answered with what came before: {waiting.result()}"
            a.ok("send", room, "the answer")
            assert waiting.result()[1]["message"]["body"] == "the answer"
        c.close()
        assert api.stop() == 0


def forget_sync(account):
    """Makes the homeserver forget how far the account's sync is, as it does with old ones."""
    if "SYNAPSE_DB" not in os.environ:
        raise Skip("needs the database of the homeserver, as tests/e2e.sh sets up")
    db = sqlite3.connect(os.environ["SYNAPSE_DB"], timeout=30)
    with db:
        mine = "(SELECT connection_key FROM sliding_sync_connections WHERE user_id = ?)"
        db.execute(f"DELETE FROM sliding_sync_connection_positions WHERE connection_key IN {mine}", (account.user,))
        assert db.execute("DELETE FROM sliding_sync_connections WHERE user_id = ?", (account.user,)).rowcount
    db.close()


def test_starting_over(a, b, room):
    """The server forgets the sync: whoever reads again at each `gap` misses nothing, and nothing old is news."""
    # More rooms than one round brings.
    with ThreadPoolExecutor(8) as pool:
        list(pool.map(lambda i: b.api("POST", "createRoom", {"name": f"r{i}"}), range(70)))
    b.ok("rooms")
    api = Api(b)
    assert api.do("status")[0] == 200
    c, events = api.events()
    a.ok("send", room, "before")
    assert next(events)["message"]["body"] == "before"
    forget_sync(b)
    sender = Mcp(a)
    def talk():
        for i in range(60):
            sender.data(sender.tool("send", room=room, body=f"n{i}"))
            time.sleep(0.05)
    told, read, gaps = [], set(), 0
    with ThreadPoolExecutor() as pool:
        talking = pool.submit(talk)
        while "n59" not in told and "n59" not in read:
            event = next(events)
            if event["type"] == "gap" and "room_id" not in event:
                gaps += 1
                read |= {m["body"] for m in api.do("messages", room=room, limit=100)[1]["messages"]}
            elif event["type"] == "message":
                told.append(event["message"]["body"])
        talking.result()
    missed = [f"n{i}" for i in range(60) if f"n{i}" not in read and f"n{i}" not in told]
    assert gaps == 2 and not missed and len(told) == len(set(told)), (gaps, missed, told)

    # The process ends before it is through. The next one finishes that.
    forget_sync(b)
    sender.data(sender.tool("send", room=room, body="history"))
    while next(events)["type"] != "gap":
        pass
    api.p.kill()
    api.p.wait()
    c.close()
    api = Api(b)
    c, events = api.events()
    assert api.do("status")[0] == 200
    time.sleep(1)
    sender.data(sender.tool("send", room=room, body="fresh"))
    seen = []
    while "fresh" not in seen:
        event = next(events)
        if event["type"] == "message":
            seen.append(event["message"]["body"])
    assert seen == ["fresh"], seen
    c.close()
    assert api.stop() == 0
    sender.p.kill()
    sender.p.wait()


def test_serve_limits(a, b, room):
    """The limits of MCP hold over HTTP, for events and for MCP over HTTP as well."""
    (WORK / "outside").write_text("x")
    folder = WORK / "allowed"
    folder.mkdir()
    (folder / "ok.txt").write_text("fine")
    hidden = b.ok("create", "--name", "hidden", "--unencrypted")["room_id"]
    api = Api(b, "--room", room, "--files", str(folder), "--verified-only")
    assert api.do("messages", room=hidden)[0] == 403 and api.do("event", room=hidden, event="$x")[0] == 403
    assert [r["room_id"] for r in api.do("rooms")[1]["rooms"]] == [room]
    assert api.do("create", name="x")[0] == 404
    assert api.do("send_file", room=room, path=str(WORK / "outside"))[0] == 403
    assert api.do("send_file", room=room, path=str(folder / "ok.txt"))[0] == 200
    # Limits cannot be brought along, neither beside the arguments nor behind them.
    policy = json.dumps({"rooms": [hidden]})
    assert api.ask("POST", "/v1/messages", f'{{"room":"{hidden}","policy":{policy}}}')[0] == 400
    assert api.ask("POST", "/v1/messages", f'{{"room":"{hidden}"}},"policy":{policy}')[0] == 400
    a.in_the_clear(room, {"msgtype": "m.text", "body": "unproven"})
    c, events = api.events(f"/v1/events?room={urllib.parse.quote(hidden)}")
    d, allowed = api.events()
    b.ok("send", hidden, "not for the stream")
    a.in_the_clear(room, {"msgtype": "m.text", "body": "unproven again"})
    a.ok("send", room, "for the stream")
    while True:
        event = next(allowed)
        assert event.get("room_id", room) == room
        body = event.get("message", {}).get("body")
        assert body != "unproven again"
        if body == "for the stream":
            break
    c.sock.settimeout(1)
    try:
        assert next(events, None) is None
    except TimeoutError:
        pass
    c.close()
    d.close()

    def rpc(method, params=None, **headers):
        message = {"jsonrpc": "2.0", "id": 1, "method": method, "params": params or {}}
        return api.ask("POST", "/mcp", message, Accept="application/json, text/event-stream", **headers)

    status, _, hello = rpc("initialize", {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "e2e", "version": "0"}})
    assert status == 200 and hello["result"]["protocolVersion"] == "2025-11-25"
    assert api.ask("POST", "/mcp", {"jsonrpc": "2.0", "method": "notifications/initialized"})[0] == 202
    names = {t["name"] for t in rpc("tools/list", MCP_Protocol_Version="2025-11-25")[2]["result"]["tools"]}
    assert {"send", "send_file"} <= names and not names & {"login", "create", "recover"}
    result = rpc("tools/call", {"name": "messages", "arguments": {"room": hidden}})[2]["result"]
    assert result["isError"] and json.loads(result["content"][0]["text"])["error"]["code"] == "denied"
    result = rpc("tools/call", {"name": "send", "arguments": {"room": room, "body": "over MCP and HTTP"}})[2]["result"]
    assert not result["isError"] and bodies(a, room)[-1] == "over MCP and HTTP"
    assert rpc("tools/list", MCP_Protocol_Version="1999-01-01")[0] == 400
    assert api.ask("GET", "/mcp")[0] == 405 and rpc("tools/list", Authorization=None)[0] == 401
    assert api.stop() == 0


def main():
    # Everyone below may be run on its own, so several groups can run at once with their own accounts.
    a, b = Account("a", U1, P1), Account("b", U2, P2)
    with ThreadPoolExecutor() as pool:
        for account, status in zip((a, b), pool.map(Account.login, (a, b))):
            assert status["user_id"] == account.user and status["synced"], status
    wanted = sys.argv[6:]
    tests = [(n[5:], f) for n, f in globals().items() if n.startswith("test_") and (not wanted or n[5:] in wanted)]
    failed = skipped = 0
    # Each test has a room of its own, but the tests share two accounts and look at who hosts them.
    for name, test in tests:
        started = time.time()
        try:
            test(a, b, new_room(a, b))
            print(f"ok    {name}  {time.time() - started:.1f}s", flush=True)
        except Skip as e:
            skipped += 1
            print(f"skip  {name}  {e}", flush=True)
        except Exception as e:
            failed += 1
            print(f"FAIL  {name}  line {e.__traceback__.tb_next.tb_lineno}: {type(e).__name__}: {e}", flush=True)
    for account in (a, b):
        account.ok("logout")
        assert not list(account.home.glob("store-*")) and not (account.home / "session.json").exists()
    print(f"{len(tests) - failed - skipped} of {len(tests)} passed; logged out cleanly")
    sys.exit(failed > 0)


main()
