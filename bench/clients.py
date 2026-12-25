"""How each measured program is logged in, asked and listened to. Every method ends when the thing
is proven done, and raises `Failed` otherwise."""
import json, os, re, shutil, subprocess, time
from pathlib import Path

from drive import Failed, Http, Lines, Running, Terminal, from_pipe, once
from seed import PASSWORD, URL, quoted, vena_env

TOKEN = "benchmark-token-0123456789"


def add(*costs):
    return {"wall": sum(c["wall"] for c in costs), "cpu": sum(c["cpu"] for c in costs), "peak": max(c["peak"] for c in costs)}


class Client:
    """One device of the measured account, kept in `home`. `world` says what is on the server."""

    def __init__(self, name, binary, home, world, port):
        self.name, self.binary, self.home, self.world, self.port = name, str(binary), Path(home), world, port

    def env(self):
        # Nothing of the person who runs this is read or written.
        folders = {f"XDG_{kind}_HOME": str(self.home / kind.lower()) for kind in ["CONFIG", "DATA", "CACHE", "STATE"]}
        return {"PATH": os.environ["PATH"], "HOME": str(self.home), "LC_ALL": "C.UTF-8", **folders}

    def wipe(self):
        shutil.rmtree(self.home, ignore_errors=True)
        self.home.mkdir(parents=True)


class Vena(Client):
    def env(self):
        return {**super().env(), **{k: v for k, v in vena_env(self.home).items() if k.startswith("VENA_")}, "VENA_SERVE_TOKEN": TOKEN}

    def run(self, *args, **kw):
        out, cost = once([self.binary, *args], self.env(), **kw)
        return json.loads(out), cost

    def login(self, room, text):
        """Log in, prove the device with the recovery key, and send the first encrypted message."""
        got, first = self.run("login", f"@{self.world.account}:localhost", "--homeserver", URL)
        if got["rooms_joined"] != self.world.rooms:
            raise Failed(f"{got['rooms_joined']} rooms instead of {self.world.rooms}")
        got, second = self.run("recover", stdin=self.world.recovery)
        if not got["device_verified"]:
            raise Failed("not verified")
        return add(first, second, self.send(room, text)), {"login": first["wall"], "recover": second["wall"]}

    def send(self, room, text):
        got, cost = self.run("send", room, text, "--format", "plain")
        if not got["encrypted"]:
            raise Failed("not encrypted")
        return cost

    def read(self, room, limit, marker):
        got, cost = self.run("messages", room, "--limit", str(limit))
        check([m["body"] for m in got["messages"] if m["type"] != "undecryptable"], limit, marker)
        return cost

    def serve(self):
        return VenaServer(self)

    def listen(self):
        p = Running([self.binary, "listen"], self.env(), stdout=subprocess.PIPE)
        p.lines = Lines(from_pipe(p.p.stdout))
        return p

    def tui(self, room):
        t = Terminal([self.binary, "tui", "--no-images", "--no-notify"], self.env())
        # The room with the newest message is on top, and that is always the one being used.
        t.until("Enter opens it")
        t.type("\r")
        t.until("Enter sends")
        t.compose = lambda text: t.type(text)
        return t


def check(bodies, limit, marker):
    if len(bodies) < limit:
        raise Failed(f"{len(bodies)} readable messages instead of {limit}")
    if marker and not any(marker in b for b in bodies):
        raise Failed(f"{marker} is not among the messages")


class VenaServer:
    def __init__(self, client):
        self.running = Running([client.binary, "serve", "--listen", f"127.0.0.1:{client.port}"], client.env())
        self.http = Http(client.port, {"Authorization": f"Bearer {TOKEN}"})
        self.http.when_up("/v1/openapi.json")

    def send(self, room, text):
        if not self.http.ask("POST", "/v1/send", {"room": room, "body": text, "format": "plain"})["encrypted"]:
            raise Failed("not encrypted")

    def read(self, room, limit, marker=None):
        """The newest messages, from the homeserver, as many pages as it takes."""
        bodies, before = [], {}
        while len(bodies) < limit:
            got = self.http.ask("POST", "/v1/messages", {"room": room, "limit": min(200, limit - len(bodies)), **before})
            bodies += [m["body"] for m in got["messages"] if m["type"] != "undecryptable"]
            if not got["before"]:
                break
            before = {"before": got["before"]}
        check(bodies, limit, marker)

    def news(self, room, marker):
        self.read(room, 30, marker)

    def listen(self):
        self.lines = Lines(self.http.stream("/v1/events"))
        self.lines.until(": connected")

    def stop(self):
        self.running.stop()


class VenaMcp:
    def __init__(self, client):
        self.running = Running([client.binary, "mcp"], client.env(), stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        self.n = 0
        self.ask("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "bench", "version": "0"}})

    def ask(self, method, params):
        self.n += 1
        self.running.p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.n, "method": method, "params": params}).encode() + b"\n")
        self.running.p.stdin.flush()
        return json.loads(self.running.p.stdout.readline())["result"]

    def tool(self, name, **args):
        got = self.ask("tools/call", {"name": name, "arguments": args})
        if got["isError"]:
            raise Failed(got["content"][0]["text"])
        return json.loads(got["content"][0]["text"])

    def send(self, room, text):
        if not self.tool("send", room=room, body=text, format="plain")["encrypted"]:
            raise Failed("not encrypted")

    def news(self, room, marker):
        check([m["body"] for m in self.tool("messages", room=room, limit=30)["messages"]], 30, marker)

    def stop(self):
        self.running.p.stdin.close()
        self.running.stop()


class Gomuks(Client):
    """The backend alone, over its own HTTP interface. Its login to the web page is switched off, and
    everything else is as it comes, including its log, which it writes at debug level."""

    def env(self):
        return {**super().env(), "GOMUKS_ROOT": str(self.home)}

    def login(self, room, text):
        config = self.home / "config" / "config.yaml"
        config.parent.mkdir(parents=True)
        config.write_text(f'web:\n  listen_address: "127.0.0.1:{self.port}"\n  username: bench\n  password_hash: unused\n'
                          "  disable_auth_because_i_want_my_account_to_be_hacked: true\n")
        server = GomuksServer(self)
        try:
            server.lines = Lines(server.http.stream("/_gomuks/sse"))
            # It answers before its database is there, and fails or ends when asked for more too early.
            server.lines.until('"is_initialized":true')
            server.do("login", homeserver_url=URL, username=self.world.account, password=PASSWORD)
            logged_in = server.running.cost()["wall"]
            # It does not sync before it is verified.
            server.do("verify", recovery_key=self.world.recovery)
            verified = server.running.cost()["wall"]
            server.rooms(self.world.rooms)
            server.send(room, text)
            cost = server.running.cost()
            # It still opens what the first sync brought, and does not come back to that when stopped.
            time.sleep(4)
            return cost, {"login": logged_in, "recover": verified - logged_in}
        finally:
            server.stop()

    def serve(self):
        return GomuksServer(self)


class GomuksServer:
    def __init__(self, client):
        self.running = Running([client.binary], client.env(), errors=f"{client.home}.errors")
        self.http = Http(client.port)
        self.http.when_up("/_gomuks/codeblock/none")
        self.lines = None

    def do(self, command, **data):
        return self.http.ask("POST", f"/_gomuks/exec/{command}", data)

    def rooms(self, wanted):
        """Waits for the sync that brings the rooms."""
        seen = set()
        while len(seen) < wanted:
            _, line = self.lines.until("sync_complete", 300)
            seen.update(json.loads(line.split(b":", 1)[1] if line.startswith(b"data:") else line)["data"].get("rooms") or {})

    def listen(self):
        if not self.lines:
            self.lines = Lines(self.http.stream("/_gomuks/sse"))
            self.lines.until("init_complete")

    def send(self, room, text):
        self.listen()
        # The answer comes before the message is sent; the outcome is an event.
        self.do("send_message", room_id=room, text=text)
        while True:
            _, line = self.lines.until("send_complete")
            if text.encode() in line:
                break
        event = json.loads(line.split(b":", 1)[1])["data"]
        if event.get("error") or event["event"]["type"] != "m.room.encrypted":
            raise Failed(line[:500])

    def read(self, room, limit, marker=None):
        """The newest messages, from the homeserver: `reset` makes it forget where it was, though not
        what it has decrypted already. Keys from the backup come later, and so do the messages they open."""
        self.listen()
        bodies, locked, oldest = [], set(), 0

        def take(events):
            for event in events:
                if event.get("decrypted"):
                    bodies.append(event["decrypted"].get("body", ""))
                    locked.discard(event["event_id"])
                elif event["type"] == "m.room.encrypted":
                    locked.add(event["event_id"])
        while len(bodies) + len(locked) < limit:
            page = min(200, limit - len(bodies) - len(locked))
            got = self.do("paginate", room_id=room, limit=page, **({"max_timeline_id": oldest} if oldest else {"reset": True}))
            take(got["events"])
            if not got["events"] or not got["has_more"]:
                break
            oldest = min(e["timeline_rowid"] for e in got["events"])
        while locked:
            _, line = self.lines.until("events_decrypted")
            take([e for e in json.loads(line.split(b":", 1)[1])["data"]["events"] if e["event_id"] in locked])
        check(bodies, limit, marker)

    def news(self, room, marker):
        """The room as a frontend gets to see it: what is kept, and what the first sync brings."""
        self.listen_for(marker)
        got = self.do("paginate", room_id=room, limit=30)
        check([e["decrypted"].get("body", "") for e in got["events"] if e.get("decrypted")], 30, marker)

    def listen_for(self, marker):
        self.lines = Lines(self.http.stream("/_gomuks/sse"))
        self.lines.until(marker)

    def stop(self):
        self.running.stop()


class Iamb(Client):
    def configure(self, room):
        folder = self.home / "config" / "iamb"
        folder.mkdir(parents=True, exist_ok=True)
        (self.home / "password").write_text(PASSWORD)
        (folder / "config.toml").write_text(
            f'default_profile = "bench"\n[profiles.bench]\nuser_id = "@{self.world.account}:localhost"\nurl = "{URL}"\n'
            f'password_file = "{self.home}/password"\n[settings]\ndefault_room = "{room}"\nread_receipt_send = true\n')

    def login(self, room, text):
        self.configure(room)
        t = Terminal([self.binary], self.env())
        try:
            t.until(self.world.name_of(room), 600)
            shown = t.cost()["wall"]
            t.type(f":verify recover {self.world.recovery}\r")
            t.until("this session is now verified")
            verified = t.cost()["wall"]
            self.write(t)
            t.type(text)
            t.until(text)
            t.type("\r")
            self.world.heard(text, t)
            return t.cost(), {"login": shown, "recover": verified - shown}
        finally:
            t.stop()

    def write(self, t):
        t.type("i")
        t.until("-- INSERT --")

    def tui(self, room):
        self.configure(room)
        t = Terminal([self.binary], self.env())
        t.until(self.world.name_of(room), 300)
        self.write(t)
        t.compose = lambda text: t.type(text)
        return t


class Commander(Client):
    """matrix-commander, the one in Python. It cannot be verified without a person who compares
    emoji, so its device stays unverified; it has no way to old keys either."""

    def argv(self, *args):
        return [self.binary, "--credentials", str(self.home / "credentials.json"), "--store", str(self.home / "store"), *args]

    def login(self, room, text):
        _, first = once(self.argv("--login", "password", "--homeserver", URL, "--user-login", f"@{self.world.account}:localhost",
                                  "--password", PASSWORD, "--device", "bench", "--room-default", room), self.env())
        return add(first, self.send(room, text)), {"login": first["wall"]}

    def send(self, room, *texts):
        out, cost = once(self.argv("--room", room, "--print-event-id", "--message", *texts), self.env())
        if out.count("$") < len(texts):
            raise Failed(out)
        return cost

    def read(self, room, limit, marker):
        out, cost = once(self.argv("--room", room, "--listen", "tail", "--tail", str(limit), "--listen-self", "--output", "json"), self.env())
        lines = [json.loads(line) for line in out.splitlines() if line.startswith("{")]
        check([line["source"]["content"].get("body", "") for line in lines if line["source"]["type"] == "m.room.message"], limit, marker)
        return cost

    def listen(self):
        env = {**self.env(), "PYTHONUNBUFFERED": "1"}
        p = Running(self.argv("--listen", "forever", "--output", "json"), env, stdout=subprocess.PIPE)
        p.lines = Lines(from_pipe(p.p.stdout))
        return p


class CommanderRs(Client):
    """matrix-commander-rs, a program of its own in Rust. It takes no recovery key, so it gets no old keys.
    It can be verified by comparing emoji, at a keyboard; `--bootstrap` would replace the account's
    identity and with it what verifies the other devices. So its device stays unverified."""

    def argv(self, *args):
        return [self.binary, "--credentials", str(self.home / "credentials.json"), "--store", str(self.home / "store"), *args]

    def login(self, room, text):
        _, first = once(self.argv("--login", "password", "--homeserver", URL, "--user-login", f"@{self.world.account}:localhost",
                                  "--password", PASSWORD, "--device", "bench", "--room-default", room), self.env())
        return add(first, self.send(room, text)), {"login": first["wall"]}

    def send(self, room, *texts, sync=False):
        # Without a sync first, which the program offers for speed: the default waits for the server
        # to have news, up to a minute. `sync` is for when there are some.
        choice = [] if sync else ["--sync", "off"]
        _, cost = once(self.argv("--room", room, *choice, "--message", *texts), self.env())
        # It prints nothing, so the server is asked, after the clock has stopped.
        device = json.loads((self.home / "credentials.json").read_text())["device_id"]
        sent = self.world.me.ask("GET", f"rooms/{quoted(room)}/messages?dir=b&limit={len(texts)}")["chunk"]
        if [(e["type"], e["content"].get("device_id")) for e in sent] != [("m.room.encrypted", device)] * len(texts):
            raise Failed(f"not sent encrypted: {sent}")
        return cost

    def read(self, room, limit, marker):
        # `tail` does not sync, and prints text whatever --output says.
        def tail():
            out, cost = once(self.argv("--room", room, "--listen", "tail", "--tail", str(limit), "--listen-self"), self.env())
            return re.findall(r'^Message: type \w+: body "((?:[^"\\]|\\.)*)"', out, re.M), cost
        bodies, cost = tail()
        if len(bodies) < limit or marker and marker not in bodies[-1]:
            # The key has not been fetched yet: what a person would do is to sync and ask again.
            _, sync = once(self.argv("--listen", "once"), self.env())
            bodies, again = tail()
            cost = add(cost, sync, again)
        check(bodies, limit, marker)
        return cost

    def listen(self):
        p = Running(self.argv("--listen", "forever", "--output", "json"), self.env(), stdout=subprocess.PIPE)
        p.lines = Lines(from_pipe(p.p.stdout))
        return p
