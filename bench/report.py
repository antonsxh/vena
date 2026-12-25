#!/usr/bin/env python3
"""Tables of what bench.py measured.   report.py RESULTS.jsonl [NEWER THAN, in seconds since 1970]

Each cell is the median, and in brackets the lowest and the highest value. `disturbed` counts the
runs during which other programs were in the way until the last attempt; they are included."""
import json, sys
from collections import defaultdict
from statistics import median

PARTS = {
    "login": "Empty folder to first encrypted message sent",
    "send": "One encrypted message, one process (matrix-commander-rs without a sync)",
    "send news": "The same after three missed messages, all with a sync first",
    "read 30": "Read the 30 newest messages, one process",
    "read 200": "Read the 200 newest messages, one process",
    "send beside": "20 messages, one process each, while another process has the account open",
    "send in one": "20 messages in one process, its start included",
    "send http": "20 messages through a running server",
    "send mcp": "20 messages through a running MCP server",
    "restart server": "Start of a server until it gives out a message that arrived while it was off",
    "restart tui": "Start of a terminal client until such a message is on screen",
    "history http": "The 200 newest messages through a running server, fetched from the homeserver",
    "old": "Messages from before the login through a server, keys fetched from the backup",
    "old again": "The same once more, keys there",
    "receive http": "Homeserver has a message until the server's event stream gives it out",
    "receive listen": "The same for a command that prints what arrives",
    "receive tui": "The same until it is on screen",
    "send tui": "Enter key until the homeserver has the message",
    "idle server": "Idle, as a server", "idle mcp": "Idle, as an MCP server",
    "idle listen": "Idle, printing what arrives", "idle tui": "Idle, in the terminal",
    "disk": "Size of the data folder at the end",
}
KIB = lambda v: f"{v / 1024:.0f}"
SHOWN = {
    "wall": ("time, ms", lambda v: f"{v * 1000:.0f}"), "login": ("log in, ms", lambda v: f"{v * 1000:.0f}"),
    "recover": ("recovery key, ms", lambda v: f"{v * 1000:.0f}"), "cpu": ("CPU, ms", lambda v: f"{v * 1000:.0f}"),
    "peak": ("peak RSS, MiB", KIB), "rss": ("RSS, MiB", KIB), "pss": ("PSS, MiB", KIB), "disk": ("disk, MiB", lambda v: f"{v / 2 ** 20:.1f}"),
    "wakeups": ("wakeups/s", lambda v: f"{v:.1f}"), "threads": ("threads", str),
}


def cell(values, show):
    middle, low, high = show(median(values)), show(min(values)), show(max(values))
    return middle if low == high else f"{middle} ({low}–{high})"


def main():
    since = float(sys.argv[2]) if len(sys.argv) > 2 else 0
    found = defaultdict(lambda: defaultdict(list))
    for line in open(sys.argv[1]):
        entry = json.loads(line)
        if entry["at"] >= since:
            found[entry["part"], entry["account"]][entry["client"]].append(entry)
    for part, title in PARTS.items():
        for account in ["small", "large"]:
            rows = found.get((part, account))
            if not rows:
                continue
            # What a message costs in processor time was taken over all of them together.
            for name, entries in found.get((part + " cpu", account), {}).items():
                rows[name] += entries
            keys = [k for k in SHOWN if any(k in e for entries in rows.values() for e in entries)]
            idle = part.startswith("idle")
            names = ["CPU, ms per s" if idle and k == "cpu" else SHOWN[k][0] for k in keys]
            print(f"**{title}** ({account} account)\n\n| | runs | disturbed | " + " | ".join(names) + " |")
            print("|---|---|---|" + "---|" * len(keys))
            for name, entries in rows.items():
                show = lambda k: (lambda v: f"{v * 1000:.2f}") if k == "cpu" and idle else SHOWN[k][1]
                cells = [cell(v, show(k)) if (v := [e[k] for e in entries if k in e]) else "–" for k in keys]
                runs = sum(1 for e in entries if e["part"] == part)
                disturbed = sum(1 for e in entries if e["part"] == part and e.get("disturbed"))
                print(f"| {name} | {runs} | {disturbed} | " + " | ".join(cells) + " |")
            print()


if __name__ == "__main__":
    main()
