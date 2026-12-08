# matrixnet

A small local Linux multi-node overlay network simulator for tests and benchmarks,
with built-in RTT and throughput calibration.

It creates `N` isolated Linux network namespaces (`ip netns`) wired to a single local
bridge over standard 1500-byte MTU `veth` pairs, shapes each node's egress with
`tc netem`, and automatically verifies the live RTT and single-stream TCP throughput
after every profile change. Processes keep sharing the local filesystem (NVMe, scratch
dirs) while all TCP traffic between them traverses the real kernel network stack.

Companion to [s1](https://github.com/leiysky/s1) (local S3-compatible object store).

## Requirements

- Linux with `root` or `CAP_NET_ADMIN`
- Standard `ip` (`iproute2`), `tc` (`sch_netem`), and `ping`
- No `iperf3`, Docker, or Python required — single-stream TCP throughput probing is
  built directly into the `matrixnet` binary (with `TCP_NODELAY` enabled).

## Installing

```bash
cargo install --locked --git https://github.com/leiysky/matrixnet --tag v0.1.0 matrixnet
```

Or build from source:

```bash
cargo build --release --locked
```

## Preset profiles

Three built-in profiles are included and can be extended or overridden via
`matrixnet.toml` (`--config <path>`):

| profile | bidirectional RTT | per-node rate | MTU | notes |
| --- | --- | --- | --- | --- |
| `loopback` | `0 ms` | unlimited | `1500` | Unconstrained namespace baseline |
| `lan` | `0.5 ms` | `10 gbit` | `1500` | Same datacenter / same AZ |
| `cross-az` | `2.0 ms` | `1 gbit` | `1500` | Cross-AZ or constrained link |

Each node's egress gets `RTT / 2` one-way delay so node-to-node round-trip traffic
experiences the exact configured RTT, and `netem limit 20000` avoids artificial queue
drops at 10 Gbps.

## Usage

```bash
# 1. Create a 4-node local overlay network (bridge gateway 10.209.0.1, nodes .11-.14)
sudo matrixnet up --nodes 4

# 2. Apply a preset profile (automatically runs `check` and fails if >10% off)
sudo matrixnet set all --profile lan
sudo matrixnet set all --profile cross-az

# Or set explicit RTT / bandwidth values
sudo matrixnet set all --rtt 2ms --rate 1gbit

# 3. Run any command inside a node's namespace
sudo matrixnet run n1 -- ip addr show eth0

# 4. Run calibration explicitly (JSON output for benchmark receipts)
sudo matrixnet check --json

# 5. Inspect state or tear down cleanly
sudo matrixnet status
sudo matrixnet down
```

## Example: GooseDB 2-worker cluster over a simulated 1 Gbps / 2 ms link

```bash
# Create 2 worker namespaces and switch to cross-AZ (2 ms RTT, 1 Gbps)
sudo matrixnet up --nodes 2 --profile cross-az

# Start the coordinator on the bridge gateway (10.209.0.1:19100)
goose serve --no-config --allow-local-paths \
  -w ./Goosefile \
  --http 10.209.0.1:19100 \
  --min-workers 2 --max-workers 2 \
  --scale-out-threshold 1B --shuffle-mode direct-tcp &

# Start 2 workers inside isolated network namespaces (10.209.0.11 & 10.209.0.12)
sudo matrixnet run n1 -- taskset -c 0,2 goose worker \
  --join http://10.209.0.1:19100 --id w1 \
  --direct-bind 10.209.0.11:19101 --advertise 10.209.0.11:19101 \
  --threads 2 --memory-limit 12GiB &

sudo matrixnet run n2 -- taskset -c 4,6 goose worker \
  --join http://10.209.0.1:19100 --id w2 \
  --direct-bind 10.209.0.12:19102 --advertise 10.209.0.12:19102 \
  --threads 2 --memory-limit 12GiB &

# Clean up when finished
sudo matrixnet down
```

## Auto-calibration (`check`)

`matrixnet set` automatically runs `check` between two nodes unless `--no-check` is
passed:

- Sends 20 ICMP pings (`-i 0.02`) and verifies measured RTT against the configured
  target within `±10%` (configurable via `--tolerance`).
- Streams 128 MiB (32 MiB below 500 Mbps) over a single `TCP_NODELAY` socket using
  `matrixnet`'s built-in probe server/client and verifies throughput within `±10%`
  (accounting for standard MTU 1500 TCP/IP framing overhead).
- Exits non-zero with diagnostics if either check drifts outside tolerance, catching
  broken shaping or unexpected latency stalls before a benchmark runs.

## License

Apache-2.0.
