# Matrix client benchmarks

[Back to the README](../README.md#benchmarks)

All clients used the same local Synapse 1.167.1 and took turns on the same machine, an Intel Xeon E5-2699 v3 with Debian 13. The homeserver and the clients' folders were in RAM. Each cell gives the median elapsed time in milliseconds, and "Runs" the smallest number of measurements behind one cell of the row. A dash means that there is no measurement, because the client cannot do the task in this form or was left out. Vena 0.2.0 has none in two of the terminal rows, where its run in the second session failed. The commands that send or read once and the incoming messages were measured in a second session, because a build was running during the first. No measurement was flagged as disturbed by other programs.

"Vena" is the optimized build of commit [1c8fc6a](https://github.com/antonsxh/vena/commit/1c8fc6a), and "Vena 0.2.0" the release before it. 0.3.0 adds fixes to that commit. Compared side by side, the two took the same time within the spread between runs. The other clients are matrix-commander-rs 0.14.0, matrix-commander 8.0.6, iamb 0.13.1 and gomuks 0.2612.0.

## 10 rooms

| Task | Vena | Vena 0.2.0 | matrix-commander-rs | matrix-commander | iamb | gomuks | Runs |
|---|---:|---:|---:|---:|---:|---:|---:|
| Empty folder to first encrypted message, device verified | 1107 | 1271 | — | — | 1415 | 2071 | 5 |
| The same, device stays unverified | — | — | 723 | 1550 | — | — | 5 |
| CLI, send one message, with a sync first | 143 | 204 | 191 | 779 | — | — | 11 |
| CLI, send one message, without a sync | — | — | 92 | — | — | — | 11 |
| CLI, read 30 messages | 95 | 190 | 128 | 739 | — | — | 11 |
| CLI, read 200 messages | 157 | 238 | 181 | 836 | — | — | 11 |
| CLI, print an incoming message | 76 | 84 | 83 | 74 | — | — | 15 |
| CLI, send 20 messages in one process | — | — | 1366 | 2058 | — | — | 11 |
| Terminal, restart until a missed message appears | 113 | 173 | — | — | 130 | — | 11 |
| Terminal, show an incoming message | 77 | — | — | — | 1573 | — | 15 |
| Terminal, Enter until the homeserver has the message | 14 | — | — | — | 15 | — | 15 |
| Server, restart until it gives out a missed message | 89 | 141 | — | — | — | 127 | 11 |
| Server, deliver a live event | 74 | 85 | — | — | — | 78 | 15 |
| Server, fetch the latest 200 messages again | 62 | 63 | — | — | — | 103 | 11 |
| Server, read 400 older messages with keys from backup | 499 | 531 | — | — | — | 1728 | 5 |
| Server, read the same 400 again | 142 | 143 | — | — | — | 211 | 5 |
| Server, send 20 messages in sequence | 1463 | 1539 | — | — | — | 1603 | 11 |

## 300 rooms

| Task | Vena | Vena 0.2.0 | matrix-commander-rs | matrix-commander | iamb | Runs |
|---|---:|---:|---:|---:|---:|---:|
| Empty folder to first encrypted message, device verified | 12336 | 15911 | — | — | 13830 | 2 |
| The same, device stays unverified | — | — | 11628 | 9423 | — | 2 |
| CLI, send one message, with a sync first | 207 | 280 | 248 | 2622 | — | 7 |
| CLI, send one message, without a sync | — | — | 126 | — | — | 7 |
| CLI, read 30 messages | 152 | 205 | 151 | 2499 | — | 7 |
| CLI, read 200 messages | 203 | 293 | 221 | 2783 | — | 7 |
| Terminal, restart until a missed message appears | 151 | 239 | — | — | 379 | 7 |
| Server, restart until it gives out a missed message | 126 | 178 | — | — | — | 7 |

An earlier run with 300 rooms stopped while waiting for gomuks to deliver decrypted events, so gomuks was left out here. There were only two logins for each client.

## What the numbers mean

- **Command line:** the time includes starting a new process. Vena always syncs before it sends, so that new members and devices get the key and removed ones do not. matrix-commander-rs does so by default as well, but then waits up to a minute if there is no news. In the row with a sync, three messages had arrived since the last command. With `--sync off` it sends sooner than Vena, without looking for changes first.
- **First login:** Vena, iamb and gomuks proved their device with the recovery key, which also gives them the key backup. The two commanders cannot do that without a person comparing emoji. Their first message is sent from an unverified device, and they have no old keys. That is less work, so it has a row of its own.
- **Sending 20 messages** in one process has no counterpart in Vena's command line. Compare it with care to the server's row: there, Vena syncs all the time.
- **Incoming messages** are timed from the moment the homeserver has accepted the message until it is on screen, printed, or in the server's event stream. Differences of a few milliseconds in these rows are within the spread between runs.
- **gomuks** was measured as a server, without a browser.
- **Old messages:** the first of the two rows fetches the keys from the backup. For the repeated reads, the page comes from the homeserver again, while Vena remembers what it has decrypted.

## Running the benchmark

On a quiet Linux x86-64 machine, [build Vena](../README.md#build) and run [`bench/run.sh`](../bench/run.sh) from the repository root. It downloads the other clients, creates a local Synapse with both test accounts and prints the tables. Add `--vena NAME=PROGRAM` to [`bench.py`](../bench/bench.py) for each further Vena build.

```sh
work=$(mktemp -d)
BENCH_DIR="$work" bench/run.sh
```

To compare just two Vena builds, reuse the test data and Synapse installation in `$work`. Give [`bench.py`](../bench/bench.py) a fresh working directory to keep the previous run's saved devices intact.

```sh
export PATH="$work/tools/synapse/bin:$PATH"
pair=$(mktemp -d)
ln -s "$work/seed" "$pair/seed"
python3 bench/bench.py "$pair" --account small \
  --vena before=/path/to/vena-before --vena after=/path/to/vena-after
python3 bench/report.py "$pair/results.jsonl"
```

The [report](../bench/report.py) includes ranges and counts of measurements flagged for competing CPU use.
