# Matrix client benchmarks

[Back to the README](../README.md#benchmarks)

The two runs used different computers. Compare times **within each table**. Only the first run included other clients, so the results do not establish how the optimized build ranks against them.

## Four clients on the same homeserver

The benchmark used a local Synapse on Ubuntu 24.04 with an Intel Xeon E5-2630 v4. The small account had ten rooms. Each cell gives the median elapsed time in milliseconds. A dash means the test did not cover that client. None of the measurements below were flagged as disturbed.

| Task | Vena [169c3c6](https://github.com/antonsxh/vena/commit/169c3c65b10210bd0937c1b40b95cf9872043fff) | matrix-commander 8.0.6 | iamb 0.13.1 | gomuks 0.2612.0 | Runs per client |
|---|---:|---:|---:|---:|---:|
| Empty folder to first encrypted send | 1813 | 3941 | 1633 | 3008 | 5 |
| CLI, send one message | 253 | 1863 | — | — | 7 |
| CLI, read 200 messages | 457 | 2060 | — | — | 7 |
| Terminal, restart until a missed message appears | 287 | — | 193 | — | 7 |
| Terminal, show an incoming message | 131 | — | 1609 | — | 30 |
| Server, read 400 older messages with keys from backup | 1077 | — | — | 2271 | 5 |
| Server, fetch the latest 200 messages again | 202 | — | — | 101 | 7 |
| Server, send 20 messages in sequence | 1623 | — | — | 1597 | 7 |
| Server, deliver a live event | 131 | — | — | 75 | 30 |

The CLI tests include starting a new process. The terminal and server latency tests start when the homeserver receives a message. They end when the message appears on screen or reaches the server's event stream. The gomuks tests use its backend without a browser.

The 300-room run stopped while waiting for gomuks to deliver decrypted events. The chart omits that incomplete comparison.

## Vena before and after the read optimizations

Both builds ran on the same four logical CPUs of a Xeon E5-2699 v3. Synapse and the clients' working directories were in RAM. Each build used its own Matrix device. The table gives medians in milliseconds for the same three tasks at two account sizes.

| Rooms | Task | Before [169c3c6](https://github.com/antonsxh/vena/commit/169c3c65b10210bd0937c1b40b95cf9872043fff) | After [8400697](https://github.com/antonsxh/vena/commit/840069715ce969905e2fd9d7e65e6b63a78e2da0) | Runs per build |
|---:|---|---:|---:|---:|
| 10 | CLI, read 200 messages | 294 | 195 | 7 |
| 10 | Server, read 400 older messages with keys from backup | 956 | 461 | 3 |
| 10 | Server, fetch the latest 200 messages again | 195 | 46 | 3 |
| 300 | CLI, read 200 messages | 357 | 251 | 7 |
| 300 | Server, read 1000 older messages with keys from backup | 3643 | 2256 | 3 |
| 300 | Server, fetch the latest 200 messages again | 193 | 55 | 3 |

For the repeated read, the server first reads 200 messages, then fetches the same page from Synapse again. Only the second request is timed. The optimized build can reuse messages it has already decrypted.

## Running the benchmark

On a quiet Linux x86-64 machine, [build Vena](../README.md#build) and run [`bench/run.sh`](../bench/run.sh) from the repository root. It downloads the other clients, creates a local Synapse with both test accounts and prints the tables. Run it at the earlier Vena commit to repeat the first comparison.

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

The default run uses more repetitions than the shorter Vena-only run above. The [report](../bench/report.py) includes ranges and counts of measurements flagged for competing CPU use.
