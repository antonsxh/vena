"""Runs programs and says what they cost: processes, terminals and HTTP, with the standard library only."""
import atexit, base64, fcntl, http.client, json, os, pty, re, select, signal, struct, subprocess, termios, threading, time
import unicodedata


def tree(pid):
    """The process and everything it started that still runs."""
    out, todo = [], [pid]
    while todo:
        pid = todo.pop()
        out.append(pid)
        try:
            for task in os.listdir(f"/proc/{pid}/task"):
                todo += map(int, open(f"/proc/{pid}/task/{task}/children").read().split())
        except OSError:
            pass
    return out


def cpu_of(pids):
    """Seconds of processor time so far, in nanosecond steps, ended threads included."""
    total = 0.0
    for pid in pids:
        try:
            total += time.clock_gettime((~pid << 3) | 2)
        except OSError:
            pass
    return total


def fields(path, *names):
    out = dict.fromkeys(names, 0)
    try:
        for line in open(path):
            name, _, value = line.partition(":")
            if name in out:
                out[name] = int(value.split()[0])
    except OSError:
        pass
    return out


def memory_of(pids):
    """KiB: RSS and PSS now, and the highest RSS so far (summed over the processes)."""
    out = {"rss": 0, "pss": 0, "peak": 0}
    for pid in pids:
        now = fields(f"/proc/{pid}/smaps_rollup", "Rss", "Pss")
        out["rss"] += now["Rss"]
        out["pss"] += now["Pss"]
        out["peak"] += fields(f"/proc/{pid}/status", "VmHWM")["VmHWM"]
    return out


def switches_of(pids):
    """How often each thread gave up the processor by itself: every wakeup from sleep is one."""
    out = {}
    for pid in pids:
        try:
            for task in os.listdir(f"/proc/{pid}/task"):
                out[task] = fields(f"/proc/{pid}/task/{task}/status", "voluntary_ctxt_switches")["voluntary_ctxt_switches"]
        except OSError:
            pass
    return out


def disk_of(folder):
    """Bytes the files occupy."""
    total = 0
    for root, _, names in os.walk(folder):
        for name in names:
            try:
                total += os.lstat(os.path.join(root, name)).st_blocks * 512
            except OSError:
                pass
    return total


class Failed(Exception):
    """The program did not do what was measured, so there is no number."""


def once(argv, env, stdin=None, timeout=300, ok=(0,)):
    """Runs a program to its end: its output, and what it took, children included.

    ru_maxrss is that of the largest process. A child starts with this script's own size as its
    peak, which is about 30 MB and below every program measured here."""
    began = time.perf_counter()
    p = subprocess.Popen(argv, env=env, stdin=subprocess.PIPE if stdin is not None else subprocess.DEVNULL,
                         stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    err = []
    drain = threading.Thread(target=lambda: err.append(p.stderr.read()))
    drain.start()
    timer = threading.Timer(timeout, p.kill)
    timer.start()
    if stdin is not None:
        p.stdin.write(stdin.encode())
        p.stdin.close()
    out = p.stdout.read()
    _, status, used = os.wait4(p.pid, 0)
    wall = time.perf_counter() - began
    timer.cancel()
    drain.join()
    p.returncode = os.waitstatus_to_exitcode(status)
    if p.returncode not in ok:
        raise Failed(f"{argv}: exit {p.returncode}\n{out[-2000:].decode()}\n{err[0][-2000:].decode()}")
    cost = {"wall": wall, "cpu": used.ru_utime + used.ru_stime, "peak": used.ru_maxrss}
    return out.decode(), cost


class Running:
    """A program that stays: started in a session of its own, with its output in a file or a pipe."""

    def __init__(self, argv, env, stdout=subprocess.DEVNULL, stdin=subprocess.DEVNULL, errors=os.devnull):
        self.began = time.perf_counter()
        self.p = subprocess.Popen(argv, env=env, stdin=stdin, stdout=stdout, stderr=open(errors, "wb"), start_new_session=True)
        self.pid = self.p.pid
        # Nothing is left behind when a measurement fails.
        atexit.register(self.stop)

    def cost(self):
        """What it took since it was started."""
        pids = tree(self.pid)
        return {"wall": time.perf_counter() - self.began, "cpu": cpu_of(pids), "peak": memory_of(pids)["peak"]}

    def stop(self, how=signal.SIGTERM):
        atexit.unregister(self.stop)
        if self.p.poll() is None:
            self.p.send_signal(how)
            try:
                self.p.wait(20)
            except subprocess.TimeoutExpired:
                os.killpg(self.pid, signal.SIGKILL)
                self.p.wait()


class Terminal:
    """A program in a pseudo-terminal, and what its screen shows. Knows the sequences the measured
    programs use; whatever only changes colours is skipped."""

    ROWS, COLS = 40, 140
    CSI = re.compile(rb"\x1b\[([<=>?]?)([0-9;:]*)[ -/]*([@-~])")
    STRING = re.compile(rb"\x1b[\]P_^X].*?(?:\x07|\x1b\\)", re.S)

    def __init__(self, argv, env):
        self.began = time.perf_counter()
        env = {**env, "TERM": "xterm-256color", "COLORTERM": "truecolor"}
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", self.ROWS, self.COLS, 0, 0))
            os.execve(argv[0], argv, env)
        atexit.register(self.stop)
        self.cells = [[" "] * self.COLS for _ in range(self.ROWS)]
        self.row = self.col = 0
        self.saved, self.region, self.rest, self.written = (0, 0), (0, self.ROWS - 1), b"", 0

    cost = Running.cost

    def text(self):
        return "\n".join("".join(row).rstrip() for row in self.cells)

    def type(self, text):
        os.write(self.fd, text.encode())

    def look(self, wait):
        """Reads what has been written; False when nothing came in time."""
        if not select.select([self.fd], [], [], wait)[0]:
            return False
        try:
            data = os.read(self.fd, 1 << 18)
        except OSError:
            raise Failed(f"the terminal program ended:\n{self.text()}")
        self.written += len(data)
        self.feed(data)
        return True

    def until(self, wanted, timeout=30):
        """The moment `wanted` (a text, or a test of the screen) shows."""
        test = wanted if callable(wanted) else lambda text: wanted in text
        end = time.perf_counter() + timeout
        while not test(self.text()):
            if time.perf_counter() > end:
                raise Failed(f"{wanted!r} never appeared on:\n{self.text()}")
            self.look(0.5)
        return time.perf_counter()

    def rest_for(self, seconds):
        """Goes on reading, as a terminal does."""
        end = time.perf_counter() + seconds
        while (left := end - time.perf_counter()) > 0:
            self.look(left)

    def stop(self):
        atexit.unregister(self.stop)
        for how in (signal.SIGTERM, signal.SIGKILL):
            try:
                os.kill(self.pid, how)
            except ProcessLookupError:
                break
            for _ in range(100):
                try:
                    if select.select([self.fd], [], [], 0)[0]:
                        os.read(self.fd, 65536)
                except OSError:
                    pass
                if os.waitpid(self.pid, os.WNOHANG)[0]:
                    os.close(self.fd)
                    return
                time.sleep(0.05)

    def feed(self, data):
        data, self.rest = self.rest + data, b""
        at, size = 0, len(data)
        while at < size:
            byte = data[at]
            if byte == 0x1b:
                if at + 1 >= size:
                    break
                kind = data[at + 1]
                if kind == 0x5b:
                    found = self.CSI.match(data, at)
                    if not found:
                        if size - at < 64:
                            break
                        at += 2
                        continue
                    self.control(found[1], found[2], found[3])
                    at = found.end()
                elif kind in b"]P_^X":
                    found = self.STRING.match(data, at)
                    if not found:
                        break
                    at = found.end()
                elif kind in b"()*+#%":
                    at += 3
                else:
                    self.escape(kind)
                    at += 2
            elif byte < 0x20 or byte == 0x7f:
                if byte == 10:
                    self.down()
                elif byte == 13:
                    self.col = 0
                elif byte == 8:
                    self.col = max(0, self.col - 1)
                at += 1
            else:
                end = at + 1
                while end < size and data[end] >= 0x20 and data[end] != 0x7f:
                    end += 1
                run = data[at:end]
                try:
                    text = run.decode()
                except UnicodeDecodeError as e:
                    if end == size and e.start >= len(run) - 3:
                        self.write(run[:e.start].decode())
                        at += e.start
                        break
                    text = run.decode(errors="replace")
                self.write(text)
                at = end
        self.rest = data[at:]

    def write(self, text):
        for char in text:
            if char < "\u0300":
                width = 1
            elif unicodedata.combining(char) or char in "\u200d\ufe0f":
                continue
            else:
                width = 2 if unicodedata.east_asian_width(char) in "WF" else 1
            if self.col + width > self.COLS:
                self.col = 0
                self.down()
            self.cells[self.row][self.col] = char
            if width == 2:
                self.cells[self.row][self.col + 1] = ""
            self.col += width

    def down(self):
        if self.row == self.region[1]:
            self.scroll(1)
        elif self.row < self.ROWS - 1:
            self.row += 1

    def scroll(self, by, top=None):
        top, bottom = self.region[0] if top is None else top, self.region[1]
        for _ in range(min(abs(by), bottom - top + 1)):
            del self.cells[top if by > 0 else bottom]
            self.cells.insert(bottom if by > 0 else top, [" "] * self.COLS)

    def escape(self, kind):
        if kind == ord("7"):
            self.saved = (self.row, self.col)
        elif kind == ord("8"):
            self.row, self.col = self.saved
        elif kind == ord("M"):
            if self.row == self.region[0]:
                self.scroll(-1)
            else:
                self.row = max(0, self.row - 1)
        elif kind in b"DE":
            self.down()
            if kind == ord("E"):
                self.col = 0

    def control(self, private, numbers, kind):
        kind = chr(kind[0])
        if private:
            if private == b"?" and kind == "u":
                self.type("\x1b[?0u")
            return
        n = [int(x.split(b":")[0] or 0) for x in numbers.split(b";")]
        first = max(1, n[0])
        blank = lambda row, a, b: self.cells[row].__setitem__(slice(a, b), [" "] * (b - a))
        if kind in "Hf":
            self.row, self.col = first - 1, max(1, n[1] if len(n) > 1 else 1) - 1
        elif kind == "A":
            self.row -= first
        elif kind in "Be":
            self.row += first
        elif kind in "Ca":
            self.col += first
        elif kind == "D":
            self.col -= first
        elif kind in "EF":
            self.row, self.col = self.row + (first if kind == "E" else -first), 0
        elif kind in "G`":
            self.col = first - 1
        elif kind == "d":
            self.row = first - 1
        elif kind == "J":
            if n[0] == 0:
                blank(self.row, self.col, self.COLS)
            for row in range(self.ROWS):
                if n[0] in (2, 3) or (n[0] == 0 and row > self.row) or (n[0] == 1 and row < self.row):
                    blank(row, 0, self.COLS)
        elif kind == "K":
            blank(self.row, 0 if n[0] else self.col, self.col + 1 if n[0] == 1 else self.COLS)
        elif kind == "X":
            blank(self.row, self.col, min(self.COLS, self.col + first))
        elif kind == "P":
            line = self.cells[self.row]
            del line[self.col:self.col + first]
            line += [" "] * (self.COLS - len(line))
        elif kind == "@":
            line = self.cells[self.row]
            line[self.col:self.col] = [" "] * first
            del line[self.COLS:]
        elif kind in "LM":
            self.scroll(first if kind == "M" else -first, self.row)
        elif kind in "ST":
            self.scroll(first if kind == "S" else -first)
        elif kind == "r":
            self.region = (first - 1, (n[1] if len(n) > 1 and n[1] else self.ROWS) - 1)
            self.row = self.col = 0
        elif kind == "s":
            self.saved = (self.row, self.col)
        elif kind == "u":
            self.row, self.col = self.saved
        elif kind == "c":
            self.type("\x1b[?62;22c")
        elif kind == "n":
            self.type(f"\x1b[{self.row + 1};{self.col + 1}R" if n[0] == 6 else "\x1b[0n")
        self.row, self.col = min(max(self.row, 0), self.ROWS - 1), min(max(self.col, 0), self.COLS - 1)


class Http:
    """One connection that is kept open."""

    def __init__(self, port, headers=None):
        self.port, self.headers = port, {"Content-Type": "application/json", **(headers or {})}
        self.connection, self.used = http.client.HTTPConnection("127.0.0.1", port, timeout=300), 0

    def ask(self, method, path, body=None):
        data = None if body is None else json.dumps(body).encode()
        # Servers hang up on connections that rest, Vena after ten seconds.
        if time.monotonic() - self.used > 5:
            self.connection.close()
        self.connection.request(method, path, data, self.headers)
        answer = self.connection.getresponse()
        text = answer.read()
        self.used = time.monotonic()
        if answer.status >= 300:
            raise Failed(f"{method} {path}: {answer.status} {text[:500].decode(errors='replace')}")
        return json.loads(text) if text else {}

    def when_up(self, path="/", timeout=60):
        """Waits for the port and for any answer at all."""
        end = time.perf_counter() + timeout
        while True:
            try:
                self.connection.request("GET", path, headers=self.headers)
                self.connection.getresponse().read()
                return
            except (OSError, http.client.HTTPException):
                self.connection.close()
                if time.perf_counter() > end:
                    raise Failed(f"nothing listens on {self.port}")
                time.sleep(0.002)

    def stream(self, path):
        """Lines of a stream that goes on, each with the moment it came."""
        connection = http.client.HTTPConnection("127.0.0.1", self.port, timeout=300)
        connection.request("GET", path, headers=self.headers)
        answer = connection.getresponse()
        if answer.status != 200:
            raise Failed(f"GET {path}: {answer.status}")
        while line := answer.readline():
            yield time.time(), line


def basic(user, password):
    return {"Authorization": "Basic " + base64.b64encode(f"{user}:{password}".encode()).decode()}


class Lines:
    """Lines that arrive in the background, to be searched for a text."""

    def __init__(self, source):
        self.seen, self.news = [], threading.Condition()
        self.ended = False
        threading.Thread(target=self.read, args=(source,), daemon=True).start()

    def read(self, source):
        try:
            for when, line in source:
                with self.news:
                    self.seen.append((when, line))
                    self.news.notify_all()
        except (OSError, ValueError, http.client.HTTPException, AttributeError):
            pass
        with self.news:
            self.ended = True
            self.news.notify_all()

    def until(self, wanted, timeout=30):
        """When the first line with `wanted` came. Lines before it are forgotten."""
        wanted, at = wanted.encode(), 0
        end = time.time() + timeout
        with self.news:
            while True:
                while at < len(self.seen):
                    when, line = self.seen[at]
                    at += 1
                    if wanted in line:
                        del self.seen[:at]
                        return when, line
                if self.ended or time.time() > end:
                    raise Failed(f"{wanted!r} never came")
                self.news.wait(max(0.01, end - time.time()))


def from_pipe(pipe):
    return ((time.time(), line) for line in iter(pipe.readline, b""))
