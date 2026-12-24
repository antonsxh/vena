#!/usr/bin/env python3
"""A Synapse of its own with the same rooms and messages every time.

    seed.py WORK VENA     builds WORK/seed; needs `synapse_homeserver` on the PATH

Two accounts are measured: `small` in 10 rooms, `large` in 300 of them. `talker` writes, 200 more
people only sit in the large rooms. Texts and sizes come from a fixed seed; only IDs, keys and times
differ from one build to the next. VENA encrypts what is seeded, because the server cannot."""
import atexit, concurrent.futures, hashlib, hmac, json, os, random, re, shutil, signal, socket, subprocess, sys, tempfile, threading, time, urllib.parse
from pathlib import Path

from drive import Failed, Http, Running, once

PORT = int(os.environ.get("BENCH_PORT", 8218))
URL = f"http://127.0.0.1:{PORT}"
ACCOUNTS = os.environ.get("BENCH_ACCOUNTS", "small large").split()
PASSWORD = "bench-password"
WORDS = ("release build server queue deploy alert metric latency cache ticket review branch merge test "
         "please could you check the again it is now done and we should look at this tomorrow with team "
         "Größe später für über mañana café 発表 問題 ok thanks great").split()

LIMITS = "{per_second: 100000, burst_count: 100000}"
CONFIG = f"""
# matrix-commander refuses the room IDs of version 12, which name no server.
default_room_version: "11"
bcrypt_rounds: 4
presence: {{enabled: false}}
suppress_key_server_warning: true
trusted_key_servers: []
rc_message: {LIMITS}
rc_registration: {LIMITS}
rc_login: {{address: {LIMITS}, account: {LIMITS}, failed_attempts: {LIMITS}}}
rc_room_creation: {LIMITS}
rc_joins: {{local: {LIMITS}, remote: {LIMITS}}}
rc_joins_per_room: {LIMITS}
rc_invites: {{per_room: {LIMITS}, per_user: {LIMITS}, per_issuer: {LIMITS}}}
rc_key_requests: {LIMITS}
rc_presence: {{per_user: {LIMITS}}}
"""


# So that ending a run ends the servers it started, too.
signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))


class Synapse:
    """Runs in memory where there is room for it: it waits for the disk at every message, which would
    hide what the clients do. `kept` is where its files lie when it does not run."""

    def __init__(self, kept):
        self.kept = Path(kept)
        base = os.environ.get("BENCH_MEMORY", "/dev/shm")
        self.folder = Path(tempfile.mkdtemp(prefix="vena-bench-", dir=base if os.path.isdir(base) else None))
        self.p = None
        atexit.register(self.end)

    def end(self):
        self.stop()
        shutil.rmtree(self.folder, ignore_errors=True)

    def load(self):
        shutil.copytree(self.kept, self.folder, dirs_exist_ok=True)
        # Synapse writes down where it was set up.
        for name in ["hs.yaml", "localhost.log.config"]:
            file = self.folder / name
            file.write_text(re.sub(r"/[^\s\"']*/vena-bench-\w+", str(self.folder), file.read_text()))
        return self

    def keep(self):
        shutil.copytree(self.folder, self.kept)

    def make(self):
        subprocess.run(["synapse_homeserver", "--server-name", "localhost", "--config-path", "hs.yaml", "--data-directory", ".",
                        "--generate-config", "--report-stats=no"], cwd=self.folder, check=True, capture_output=True)
        config = self.folder / "hs.yaml"
        config.write_text(config.read_text().replace("port: 8008", f"port: {PORT}") + "\n" + CONFIG)
        # Only what goes wrong, so that writing the log is not part of what is measured.
        log = self.folder / "localhost.log.config"
        log.write_text(log.read_text().replace("level: INFO", "level: WARNING"))

    def start(self):
        with socket.socket() as probe:
            if probe.connect_ex(("127.0.0.1", PORT)) == 0:
                raise SystemExit(f"something listens on port {PORT} already; choose another with BENCH_PORT")
        log = open(self.folder / "out.log", "ab")
        self.p = subprocess.Popen(["synapse_homeserver", "--config-path", "hs.yaml"], cwd=self.folder, stdout=log, stderr=log)
        Http(PORT).when_up("/health")

    def stop(self):
        if self.p:
            self.p.send_signal(signal.SIGTERM)
            self.p.wait(30)
            self.p = None


def quoted(text):
    return urllib.parse.quote(text, safe="")


class User:
    """An account, asked directly over the client API. One connection for each thread."""

    def __init__(self, name, token=None):
        self.name, self.id, self.token, self.local, self.n = name, f"@{name}:localhost", token, threading.local(), 0

    def ask(self, method, path, body=None, version="v3"):
        if not hasattr(self.local, "http"):
            self.local.http = Http(PORT, {"Authorization": f"Bearer {self.token}"} if self.token else {})
        return self.local.http.ask(method, f"/_matrix/client/{version}/{path}", body)

    def say(self, room, content, n):
        return self.ask("PUT", f"rooms/{quoted(room)}/send/m.room.message/seed{n}", content)["event_id"]


def register(folder, name):
    secret = next(line.split('"')[1] for line in open(folder / "hs.yaml") if line.startswith("registration_shared_secret"))
    http = Http(PORT)
    nonce = http.ask("GET", "/_synapse/admin/v1/register")["nonce"]
    mac = hmac.new(secret.encode(), "\0".join([nonce, name, PASSWORD, "notadmin"]).encode(), hashlib.sha1).hexdigest()
    got = http.ask("POST", "/_synapse/admin/v1/register", {"nonce": nonce, "username": name, "password": PASSWORD, "admin": False, "mac": mac})
    return User(name, got["access_token"])


def vena_env(home):
    return {**os.environ, "VENA_HOME": str(home), "VENA_PASSWORD": PASSWORD, "LC_ALL": "C.UTF-8"}


def vena(binary, home, *args):
    return json.loads(once([str(binary), *args], vena_env(home))[0])


class Served:
    """`vena serve` for an account, as the one who writes encrypted messages."""

    def __init__(self, binary, home, port):
        token = "benchmark-token-0123456789"
        self.running = Running([str(binary), "serve", "--listen", f"127.0.0.1:{port}"], {**vena_env(home), "VENA_SERVE_TOKEN": token})
        self.http = Http(port, {"Authorization": f"Bearer {token}"})
        self.http.when_up("/v1/openapi.json")

    def do(self, op, **args):
        return self.http.ask("POST", f"/v1/{op}", args)

    def stop(self):
        self.running.stop()


def sentence(dice):
    return " ".join(dice.choice(WORDS) for _ in range(dice.randint(3, 30)))


def rooms_of(account):
    """Name, members beside the two, encrypted, messages. The numbers add up to 10 and 300 rooms."""
    if account == "small":
        plan = [("history", 0, True, 500), ("busy", 20, False, 500)]
        plan += [(f"room {n}", 2, n % 2 == 0, 30) for n in range(8)]
    else:
        plan = [("history", 0, True, 2000), ("archive", 2, True, 1000), ("logs", 0, False, 2000), ("builds", 3, False, 1000)]
        plan += [("town", 200, False, 300), ("hall", 200, False, 300), ("staff", 200, True, 200), ("guild", 100, True, 100)]
        plan += [(f"room {n}", n % 4, n % 2 == 0, 5 + n % 20) for n in range(292)]
    return [(f"{account} {name}", *rest) for name, *rest in plan]


def build(work, binary):
    seed = Path(work) / "seed"
    if (seed / "done.json").exists():
        return
    if seed.exists():
        raise SystemExit(f"{seed} is there but unfinished: remove it and start again")
    server = Synapse(seed / "server")
    server.make()
    server.start()
    pool = concurrent.futures.ThreadPoolExecutor(8)
    began = time.time()
    step = lambda text: print(f"  {time.time() - began:4.0f} s  {text}", file=sys.stderr, flush=True)
    try:
        step("accounts")
        users = {u.name: u for u in pool.map(lambda n: register(server.folder, n), ["talker", *ACCOUNTS] + [f"m{n:03}" for n in range(200)])}
        talker = users["talker"]
        crowd = [users[f"m{n:03}"] for n in range(200)]
        # These devices come first, so that every encrypted message is readable for them. Theirs is
        # the recovery key and the backup that the measured programs get their old keys from.
        keys = {}
        for name in ["talker", *ACCOUNTS]:
            home = seed / f"home-{name}"
            vena(binary, home, "login", f"@{name}:localhost", "--homeserver", URL)
            if name == "talker":
                # matrix-commander cannot be verified without a person, and is to read as well.
                vena(binary, home, "key-sharing", "all")
            else:
                keys[name] = vena(binary, home, "create-recovery")["recovery_key"]
        step("rooms")
        dice = random.Random(1)
        plan, rooms = [], {}
        for account in ACCOUNTS:
            for name, members, encrypted, messages in rooms_of(account):
                plan.append((account, name, dice.sample(crowd, members), encrypted, [sentence(dice) for _ in range(messages)]))

        def make(entry):
            account, name, members, encrypted, _ = entry
            state = [{"type": "m.room.encryption", "state_key": "", "content": {"algorithm": "m.megolm.v1.aes-sha2"}}] if encrypted else []
            room = talker.ask("POST", "createRoom", {"name": name, "preset": "public_chat", "initial_state": state})["room_id"]
            for member in [users[account], *members]:
                member.ask("POST", f"rooms/{quoted(room)}/join", {})
            return name, room
        rooms = dict(pool.map(make, plan))

        step("messages in the clear")
        plain = [(rooms[name], text) for _, name, _, encrypted, texts in plan if not encrypted for text in texts]
        # One thread a room, so that the order in each stays the same.
        by_room = {}
        for n, (room, text) in enumerate(plain):
            by_room.setdefault(room, []).append((n, text))
        list(pool.map(lambda item: [talker.say(item[0], {"msgtype": "m.text", "body": text}, n) for n, text in item[1]], by_room.items()))

        step("encrypted messages")
        ports = {name: PORT + 1 + n for n, name in enumerate(["talker", *ACCOUNTS])}
        served = {name: Served(binary, seed / f"home-{name}", port) for name, port in ports.items()}
        # They joined while Vena did not run, and it learns of 50 rooms at a time.
        for name, count in {"talker": len(plan), **{a: len(rooms_of(a)) for a in ACCOUNTS}}.items():
            while served[name].do("status")["rooms_joined"] < count:
                time.sleep(0.2)
        secret = [(rooms[name], texts) for _, name, _, encrypted, texts in plan if encrypted]

        def whisper(entry):
            http = Http(ports["talker"], served["talker"].http.headers)
            for text in entry[1]:
                if not http.ask("POST", "/v1/send", {"room": entry[0], "body": text, "format": "plain"})["encrypted"]:
                    raise Failed(f"not encrypted in {entry[0]}")
        list(pool.map(whisper, secret))

        step("key backup")
        for name in ACCOUNTS:
            wanted = sum(1 for account, _, _, encrypted, _ in plan if encrypted and account == name)
            kept = (-1, 0)
            # The backup is written in the background; it is done when it stops growing.
            while kept[1] < 5:
                count = users[name].ask("GET", "room_keys/version")["count"]
                kept = (count, kept[1] + 1 if count == kept[0] and count >= wanted else 0)
                time.sleep(1)
            step(f"{kept[0]} keys of {name}")
        for name, one in served.items():
            one.stop()
        for name in ACCOUNTS:
            vena(binary, seed / f"home-{name}", "logout")
            shutil.rmtree(seed / f"home-{name}")
        server.stop()
        server.keep()
    finally:
        server.end()
    about = {"rooms": rooms, "recovery": keys, **{name: users[name].token for name in ["talker", *ACCOUNTS]},
             "counts": {a: len(rooms_of(a)) for a in ACCOUNTS},
             "messages": {a: sum(len(texts) for account, _, _, _, texts in plan if account == a) for a in ACCOUNTS}}
    (seed / "done.json").write_text(json.dumps(about, indent=1))
    step("done")


if __name__ == "__main__":
    build(sys.argv[1], sys.argv[2])
