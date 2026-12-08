# Changelog

Anything that changes how `matrixnet` shapes traffic, calibrates links, or formats
JSON receipts is listed here so benchmark replays can pin a tag reliably.

## v0.1.0

- First release: `up`, `run`, `set`, `check`, `status`, `profiles`, and `down`
  commands over Linux `ip netns` + `veth` + `bridge` + `tc netem`.
- Built-in presets (`loopback`, `lan` 0.5 ms / 10 Gbps, `cross-az` 2 ms / 1 Gbps)
  and optional `matrixnet.toml` overrides.
- Automatic post-`set` RTT (`ping`) and single-stream TCP throughput calibration
  (built into `matrixnet`, `TCP_NODELAY` always enabled, failing on >10% deviation).
