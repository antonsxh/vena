#!/usr/bin/env python3
"""Measures Matrix clients side by side on the server and data of seed.py.

    bench.py WORK --vena NAME=PROGRAM [--vena NAME=PROGRAM ...] [--iamb PROGRAM] [--gomuks PROGRAM]
             [--commander PROGRAM] [--commander-rs PROGRAM] [--account small|large] [--only PART ...] [--runs N]

The first --vena also writes the messages the others receive. Results are added to
WORK/results.jsonl, one line a measurement; report.py makes tables of them."""
import argparse, json, os, random, shutil, sys, time
from pathlib import Path

from clients import Commander, CommanderRs, Gomuks, Iamb, Vena, VenaMcp
from drive import Failed, Lines, cpu_of, disk_of, memory_of, switches_of, tree
from seed import PASSWORD, PORT, Served, Synapse, User, build, sentence

HZ = os.sysconf("SC_CLK_TCK")


def busy():
    """Seconds of processor time the whole machine has spent."""
    n = [int(x) for x in open("/proc/stat").readline().split()[1:]]
    return (sum(n[:8]) - n[3] - n[4]) / HZ


class World:
    """The server as the clients see it, and someone who writes to them."""

    def __init__(self, work, account, writer, new):
        self.work, self.account = Path(work), account
        self.about = json.loads((self.work / "seed/done.json").read_text())
        self.recovery, self.rooms = self.about["recovery"][account], self.about["counts"][account]
        self.names = {room: name for name, room in self.about["rooms"].items()}
        self.history = self.about["rooms"][f"{account} history"]
        # What the measured devices send stays out of the room that is read: Vena gives no keys to
        # the unverified matrix-commander, and no newer device gets those of a first message.
        self.outbox = self.about["rooms"][f"{account} room 0"]
        self.dice, self.n, self.last = random.Random(), 0, (None, 0)
        self.writer, self.home = writer, self.work / "run" / f"talker-{account}"
        saved = self.work / "saved" / account
        # Everything goes on from the same state: that of the seed, or that after the logins.
        fresh = [(self.work / "seed/home-talker", self.home)] if new else [
            (saved / "talker", self.home), *[(folder, self.work / "run" / account / folder.name)
                                             for folder in saved.iterdir() if folder.name not in ("server", "talker")]]
        for source, target in fresh:
            shutil.rmtree(target, ignore_errors=True)
            shutil.copytree(source, target)
        self.server = Synapse(self.work / "seed/server" if new else saved / "server").load()
        self.me = User(account, self.about[account])
        self.wake()

    def wake(self):
        self.server.start()
        self.talker = Served(self.writer, self.home, PORT + 1)
        self.ears = Lines(self.talker.http.stream("/v1/events"))
        self.ears.until(": connected")
        self.talker.do("status")

    def name_of(self, room):
        return self.names[room]

    def marker(self):
        self.n += 1
        return f"mark{self.dice.randrange(16 ** 8):08x}n{self.n}"

    def say(self, room=None, text=None):
        """The talker writes. Returns the text and the time the server has for it, in seconds."""
        text = text or self.marker()
        self.talker.do("send", room=room or self.history, body=text, format="plain")
        return text, self.heard(text)

    def heard(self, text, terminal=None):
        """When the server got the message `text`, once it has arrived with the talker, readable."""
        if self.last[0] == text:
            return self.last[1]
        if terminal:
            end = time.time() + 60
            while time.time() < end:
                terminal.look(0.01)
                if any(text.encode() in line for _, line in list(self.ears.seen)):
                    break
        _, line = self.ears.until(text)
        event = json.loads(line.split(b":", 1)[1])
        if not event["message"]["body"].strip() == text:
            raise Failed(f"arrived changed: {event}")
        self.last = text, event["message"]["ts"] / 1000
        return self.last[1]

    def devices(self):
        return {d["device_id"] for d in self.me.ask("GET", "devices")["devices"]}

    def forget(self, devices):
        auth = {"type": "m.login.password", "identifier": {"type": "m.id.user", "user": self.account}, "password": PASSWORD}
        if devices:
            self.me.ask("POST", "delete_devices", {"devices": sorted(devices), "auth": auth})

    def end(self):
        self.talker.stop()
        self.server.end()


class Bench:
    def __init__(self, options):
        self.work, self.o = Path(options.work), options
        self.out = open(self.work / "results.jsonl", "a")
        self.only = options.only
        # A copy, because PSS would share the pages of the program between this one and a measured one.
        writer = self.work / "writer"
        shutil.copy2(options.vena[0][1], writer)
        self.world = World(options.work, options.account, writer, "login" in options.only)
        run = self.work / "run" / options.account
        make = lambda kind, name, binary, at: kind(name, Path(binary).resolve(), run / name, self.world, PORT + 10 + at)
        self.venas = [make(Vena, name, binary, at) for at, (name, binary) in enumerate(options.vena)]
        others = [("iamb", Iamb, options.iamb), ("gomuks", Gomuks, options.gomuks), ("matrix-commander", Commander, options.commander),
                  ("matrix-commander-rs", CommanderRs, options.commander_rs)]
        self.others = {name: make(kind, name, binary, 20 + at) for at, (name, kind, binary) in enumerate(others) if binary}
        self.clients = self.venas + list(self.others.values())
        self.dice = random.Random()

    def note(self, part, client, **values):
        line = {"part": part, "client": client, "account": self.o.account, "load": round(os.getloadavg()[0], 2),
                "at": round(time.time()), **values}
        self.out.write(json.dumps(line) + "\n")
        self.out.flush()
        shown = " ".join(f"{k}={v:.4g}" if isinstance(v, float) else f"{k}={v}" for k, v in values.items())
        print(f"  {part:9} {client:18} {shown}", file=sys.stderr, flush=True)

    def watch(self):
        """Starts to look at what others do with the machine. The function returned says how many
        processors they kept busy since; `mine` is what the measured program took itself."""
        def ours():
            return cpu_of([self.world.server.p.pid, *tree(self.world.talker.running.pid)]) + time.process_time()
        began, everybody, own = time.perf_counter(), busy(), ours()
        return lambda mine=0.0: max(0.0, (busy() - everybody - (ours() - own) - mine) / (time.perf_counter() - began))

    def calm(self):
        """Waits for a quiet second, but not for ever."""
        for _ in range(self.o.patience):
            others = self.watch()
            time.sleep(1)
            if others() < self.o.noise:
                return

    def undisturbed(self, work, tries=3):
        """Runs `work` again while others are in the way. It returns the processor time the measured
        programs took, and what to do with the result. A run that stays disturbed is marked."""
        for attempt in range(tries):
            self.calm()
            others = self.watch()
            mine, keep = work()
            others = others(mine)
            if others < self.o.noise or attempt == tries - 1:
                return keep(others=round(others, 2), disturbed=others >= self.o.noise)

    def measured(self, part, client, work):
        """`work` returns its cost, and more to write down."""
        def once():
            cost, more = work()
            return cost["cpu"], lambda **noise: self.note(part, client, **cost, **more, **noise)
        self.undisturbed(once)

    def rounds(self, runs, *jobs):
        """Every job once a round, in an order drawn anew each time."""
        for _ in range(runs):
            for job in self.dice.sample(jobs, len(jobs)):
                job()

    # The parts.

    def login(self):
        """An empty folder until the first encrypted message is sent. The devices of the last round
        are the ones everything else is measured with."""
        def one(client):
            def work():
                self.world.forget(self.world.devices() - self.keep)
                client.wipe()
                text = self.world.marker()
                cost, parts = client.login(self.world.outbox, text)
                self.world.heard(text)
                return cost, {**parts, "disk": disk_of(client.home)}
            self.measured("login", client.name, work)
            # What was there before this device, whose keys come from the backup.
            if hasattr(client, "serve") and "old" in self.o.only:
                self.old(client)
        self.keep = self.world.devices()
        for last in [False] * (self.o.logins - 1) + [True]:
            for client in self.dice.sample(self.clients, len(self.clients)):
                one(client)
                if last:
                    self.keep |= self.world.devices()
        # Messages everyone has the keys of: they were sent while all of these devices existed.
        for n in range(230):
            self.world.talker.do("send", room=self.world.history, body=sentence(self.dice), format="plain")
        self.world.say()

    def old(self, client):
        server = client.serve()
        try:
            server.listen()
            limit = 400 if self.o.account == "small" else 1000
            for again in ["old", "old again"]:
                pid = [server.running.pid]
                self.calm()
                others, began, cpu = self.watch(), time.perf_counter(), cpu_of(pid)
                server.read(self.world.history, limit)
                wall, used = time.perf_counter() - began, cpu_of(pid) - cpu
                # It cannot be repeated on this device, whose keys are there now.
                noise = others(used)
                self.note(again, client.name, wall=wall, cpu=used, peak=memory_of(pid)["peak"], messages=limit,
                          others=round(noise, 2), disturbed=noise >= self.o.noise)
        finally:
            server.stop()

    def sending(self, client):
        def work():
            text = self.world.marker()
            cost = client.send(self.world.outbox, text)
            self.world.heard(text)
            return cost, {}
        return lambda: self.measured("send", client.name, work)

    def catching_up(self, client):
        def work():
            for _ in range(3):
                self.world.say()
            text = self.world.marker()
            synced = {"sync": True} if isinstance(client, CommanderRs) else {}
            return client.send(self.world.outbox, text, **synced), {}
        return lambda: self.measured("send news", client.name, work)

    def reading(self, client, limit, part):
        def work():
            marker, _ = self.world.say()
            return client.read(self.world.history, limit, marker), {}
        return lambda: self.measured(part, client.name, work)

    def oneshot(self):
        tools = [c for c in self.clients if isinstance(c, (Vena, Commander, CommanderRs))]
        self.rounds(self.o.runs, *[self.sending(c) for c in tools], *[self.catching_up(c) for c in tools],
                    *[self.reading(c, 30, "read 30") for c in tools],
                    *[self.reading(c, 200, "read 200") for c in tools])

    def many(self):
        """Many messages, one after the other: through a process each, and through one that stays."""
        count = 20

        def series(name, part, start, send, stop, pid):
            def work():
                it = start()
                try:
                    texts = [self.world.marker() for _ in range(count)]
                    send(it, self.world.marker())
                    pids = tree(pid(it))
                    began, cpu = time.perf_counter(), cpu_of(pids)
                    for text in texts:
                        send(it, text)
                    cost = {"wall": time.perf_counter() - began, "cpu": cpu_of(pids) - cpu, "peak": memory_of(pids)["peak"]}
                finally:
                    stop(it)
                self.world.heard(texts[-1])
                return cost, {"messages": count}
            return lambda: self.measured(part, name, work)

        def beside(client):
            """A command each, while another process has the account open."""
            def work():
                server = client.serve()
                try:
                    server.read(self.world.history, 30)
                    costs = [client.send(self.world.outbox, self.world.marker()) for _ in range(count)]
                finally:
                    server.stop()
                return {"wall": sum(c["wall"] for c in costs), "cpu": sum(c["cpu"] for c in costs), "peak": max(c["peak"] for c in costs)}, {"messages": count}
            return lambda: self.measured("send beside", client.name, work)

        room, stop, pid = self.world.outbox, lambda s: s.stop(), lambda s: s.running.pid
        send = lambda s, text: s.send(room, text)
        jobs = [series(c.name, "send http", c.serve, send, stop, pid) for c in self.clients if hasattr(c, "serve")]
        jobs += [series(c.name, "send mcp", lambda c=c: VenaMcp(c), send, stop, pid) for c in self.venas]
        jobs += [beside(c) for c in self.venas]
        def in_one(client):
            def work():
                texts = [self.world.marker() for _ in range(count)]
                cost = client.send(room, *texts)
                self.world.heard(texts[-1])
                return cost, {"messages": count}
            return lambda: self.measured("send in one", client.name, work)
        jobs += [in_one(c) for c in self.clients if isinstance(c, (Commander, CommanderRs))]
        self.rounds(self.o.runs, *jobs)

    def restart(self):
        """A message arrives while the program does not run; it is started and has to show it."""
        def server(client):
            def work():
                marker, _ = self.world.say()
                s = client.serve()
                try:
                    s.news(self.world.history, marker)
                    return s.running.cost(), {}
                finally:
                    s.stop()
            return lambda: self.measured("restart server", client.name, work)

        def terminal(client):
            def work():
                marker, _ = self.world.say()
                t = client.tui(self.world.history)
                try:
                    t.until(marker)
                    return t.cost(), {}
                finally:
                    t.stop()
            return lambda: self.measured("restart tui", client.name, work)
        self.rounds(self.o.runs, *[server(c) for c in self.clients if hasattr(c, "serve")],
                    *[terminal(c) for c in self.clients if hasattr(c, "tui")])

    def history(self):
        """The 200 newest messages from the homeserver, through a process that runs already."""
        def job(client):
            def work():
                s = client.serve()
                try:
                    s.listen()
                    s.read(self.world.history, 200)
                    pids = tree(s.running.pid)
                    began, cpu = time.perf_counter(), cpu_of(pids)
                    s.read(self.world.history, 200)
                    return {"wall": time.perf_counter() - began, "cpu": cpu_of(pids) - cpu, "peak": memory_of(pids)["peak"]}, {}
                finally:
                    s.stop()
            return lambda: self.measured("history http", client.name, work)
        self.rounds(self.o.runs, *[job(c) for c in self.clients if hasattr(c, "serve")])

    def latency(self):
        """From the moment the server has a message to the moment the client gives it out, readable,
        and for the terminals from the Enter key to the server."""
        count = 15

        def note(client, part, delays, noise):
            for delay in delays:
                self.note(part, client.name, wall=delay, **noise)

        def pause():
            time.sleep(self.dice.uniform(0.2, 0.5))

        def lines(client, part, start):
            def job():
                it = start()
                try:
                    running = getattr(it, "running", it)
                    # It has to have caught up before the clock runs.
                    end = time.time() + 60
                    while True:
                        text, _ = self.world.say()
                        try:
                            it.lines.until(text, 3)
                            break
                        except Failed:
                            if time.time() > end:
                                raise
                    cpu, delays = cpu_of(tree(running.pid)), []
                    for _ in range(count):
                        pause()
                        text, sent = self.world.say()
                        delays.append(it.lines.until(text)[0] - sent)
                    used = cpu_of(tree(running.pid)) - cpu

                    def keep(**noise):
                        note(client, part, delays, noise)
                        self.note(part + " cpu", client.name, cpu=used / count, **noise)
                    return used, keep
                finally:
                    it.stop()
            return job

        def serving(client):
            def start():
                s = client.serve()
                s.listen()
                return s
            return start

        def terminal(client):
            def job():
                t = client.tui(self.world.history)
                try:
                    text, _ = self.world.say()
                    t.until(text)
                    delays, sends, cpu = [], [], cpu_of(tree(t.pid))
                    for _ in range(count):
                        t.rest_for(self.dice.uniform(0.2, 0.5))
                        text = self.world.marker()
                        self.world.talker.do("send", room=self.world.history, body=text, format="plain")
                        shown = t.until(text)
                        seen = time.time() - (time.perf_counter() - shown)
                        delays.append(seen - self.world.heard(text))
                    for _ in range(count):
                        text = self.world.marker()
                        t.compose(text)
                        t.rest_for(0.4)
                        began = time.time()
                        t.type("\r")
                        sends.append(self.world.heard(text, t) - began)

                    def keep(**noise):
                        note(client, "receive tui", delays, noise)
                        note(client, "send tui", sends, noise)
                    return cpu_of(tree(t.pid)) - cpu, keep
                finally:
                    t.stop()
            return job
        jobs = [lines(c, "receive http", serving(c)) for c in self.clients if hasattr(c, "serve")]
        jobs += [lines(c, "receive listen", c.listen) for c in self.clients if hasattr(c, "listen")]
        jobs += [terminal(c) for c in self.clients if hasattr(c, "tui")]
        self.rounds(max(1, self.o.runs // 3), *[lambda job=job: self.undisturbed(job) for job in jobs])

    def idle(self):
        """A minute in which nothing happens on the server. Programs that hold different devices are
        watched at the same time, which gives them the same minute; the ways into Vena share a
        device and take turns."""
        def quiet(name, part, start, settle=lambda it: None):
            it = start()
            settle(it)
            return name, part, it, getattr(it, "running", it).pid

        def used(it):
            if hasattr(it, "read"):
                it.read(self.world.history, 30)
                it.listen()
            elif hasattr(it, "news"):
                it.news(self.world.history, "")

        shifts = [[(c.name, "idle server", c.serve, used) for c in self.clients if hasattr(c, "serve")]
                  + [(c.name, "idle listen", c.listen) for c in self.clients if isinstance(c, (Commander, CommanderRs))],
                  [(c.name, "idle tui", lambda c=c: c.tui(self.world.history)) for c in self.clients if hasattr(c, "tui")],
                  [(c.name, "idle mcp", lambda c=c: VenaMcp(c), used) for c in self.venas]]
        def watched(shift):
            running = []
            try:
                for job in shift:
                    running.append(quiet(*job))

                def rest(seconds):
                    end = time.time() + seconds
                    while time.time() < end:
                        for _, _, it, _ in running:
                            if hasattr(it, "look"):
                                it.look(0)
                        time.sleep(0.25)
                rest(20)
                before = {pid: (cpu_of(tree(pid)), switches_of(tree(pid))) for _, _, _, pid in running}
                began = time.perf_counter()
                rest(self.o.idle)
                took = time.perf_counter() - began
                found, total = [], 0
                for name, part, _, pid in running:
                    pids = tree(pid)
                    cpu, waking = cpu_of(pids) - before[pid][0], switches_of(pids)
                    wakes = sum(n - before[pid][1].get(task, 0) for task, n in waking.items())
                    total += cpu
                    found.append((part, name, {"cpu": cpu / took, "wakeups": wakes / took, **memory_of(pids), "threads": len(waking), "processes": len(pids)}))
                return total, lambda **noise: [self.note(part, name, **values, **noise) for part, name, values in found]
            finally:
                for _, _, it, _ in running:
                    it.stop()
        for shift in shifts:
            self.undisturbed(lambda: watched(shift))

    def disk(self):
        for c in self.clients:
            self.note("disk", c.name, disk=disk_of(c.home))

    # The state after the logins, so that parts can be measured one at a time.

    def save(self):
        self.world.talker.stop()
        self.world.server.stop()
        saved = self.work / "saved" / self.o.account
        shutil.rmtree(saved, ignore_errors=True)
        shutil.copytree(self.world.server.folder, saved / "server")
        shutil.copytree(self.work / "run" / f"talker-{self.o.account}", saved / "talker", ignore=shutil.ignore_patterns("*.sock"))
        for c in self.clients:
            shutil.copytree(c.home, saved / c.name, ignore=shutil.ignore_patterns("*.sock"))


PARTS = ["login", "oneshot", "many", "restart", "history", "latency", "idle", "disk"]


def pair(text):
    name, _, program = text.partition("=")
    return name, program


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("work")
    p.add_argument("--vena", action="append", type=pair, required=True)
    p.add_argument("--iamb")
    p.add_argument("--gomuks")
    p.add_argument("--commander")
    p.add_argument("--commander-rs")
    p.add_argument("--account", choices=["small", "large"], default="small")
    p.add_argument("--only", nargs="+", default=[*PARTS, "old"], choices=[*PARTS, "old"],
                   help="without `login` it goes on from the state the last logins left; `old` goes with `login`")
    p.add_argument("--runs", type=int, default=7)
    p.add_argument("--logins", type=int, default=5)
    p.add_argument("--idle", type=int, default=60, help="seconds")
    p.add_argument("--noise", type=float, default=2, help="repeat what was measured while others kept more than so many processors busy")
    p.add_argument("--patience", type=int, default=60, help="seconds to wait for a quiet moment before each measurement")
    o = p.parse_args()
    if len(str(Path(o.work).resolve())) > 50:
        raise SystemExit("WORK needs a shorter path: processes of Vena share an account through a socket in its folder")
    build(o.work, o.vena[0][1])
    bench = Bench(o)
    try:
        for part in PARTS:
            if part in o.only:
                print(part, file=sys.stderr, flush=True)
                getattr(bench, part)()
                if part == "login":
                    bench.save()
                    bench.world.wake()
    finally:
        bench.world.end()


if __name__ == "__main__":
    main()
