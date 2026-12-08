// Copyright 2026 GooseDB Developers
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Linux `ip netns` + `veth` + `bridge` + `tc netem` orchestration.

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

use crate::config::{
    DEFAULT_NETEM_LIMIT, ProfileSpec, Subnet24, format_tc_rate, validate_cluster_name,
};
use crate::probe::{CheckReport, TcpProbeResult, evaluate_check, parse_ping_rtt};
use crate::state::{ClusterState, NodeState};

fn ensure_linux() -> Result<(), String> {
    if cfg!(target_os = "linux") {
        Ok(())
    } else {
        Err(
            "matrixnet network namespace operations require Linux (ip, tc, ping with root or CAP_NET_ADMIN)"
                .to_owned(),
        )
    }
}

fn run_cmd(program: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("failed to execute `{program} {}`: {e}", args.join(" ")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        return Err(format!(
            "`{program} {}` exited with {}: {}{}",
            args.join(" "),
            out.status,
            stderr.trim(),
            if stderr.trim().is_empty() {
                stdout.trim()
            } else {
                ""
            }
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn run_cmd_ignore(program: &str, args: &[&str]) {
    let _ = Command::new(program)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Tears down an existing cluster (idempotent).
pub fn down(cluster: &str) -> Result<(), String> {
    ensure_linux()?;
    validate_cluster_name(cluster)?;

    if let Ok(state) = ClusterState::load(cluster) {
        for node in &state.nodes {
            run_cmd_ignore("ip", &["netns", "del", &node.netns]);
            run_cmd_ignore("ip", &["link", "del", &node.veth_host]);
        }
        run_cmd_ignore("ip", &["link", "del", &state.bridge]);
    } else {
        let bridge = format!("br-{cluster}");
        run_cmd_ignore("ip", &["link", "del", &bridge]);
    }
    ClusterState::remove(cluster);
    Ok(())
}

/// Creates a Linux bridge + `node_count` isolated network namespaces connected via veth pairs.
pub fn up(
    cluster: &str,
    node_count: usize,
    subnet_raw: &str,
    mtu: u32,
) -> Result<ClusterState, String> {
    ensure_linux()?;
    validate_cluster_name(cluster)?;
    if node_count == 0 || node_count > 240 {
        return Err(format!(
            "--nodes must be between 1 and 240 (got {node_count})"
        ));
    }
    let subnet = Subnet24::parse(subnet_raw)?;

    let _ = down(cluster);

    let bridge = format!("br-{cluster}");
    let gateway_ip = subnet.gateway_ip();
    let gw_cidr = format!("{gateway_ip}/24");
    let mtu_str = mtu.to_string();

    run_cmd("ip", &["link", "add", &bridge, "type", "bridge"])?;
    if let Err(e) = (|| -> Result<(), String> {
        run_cmd("ip", &["addr", "add", &gw_cidr, "dev", &bridge])?;
        run_cmd("ip", &["link", "set", &bridge, "mtu", &mtu_str, "up"])?;
        Ok(())
    })() {
        let _ = down(cluster);
        return Err(e);
    }

    let mut nodes: Vec<NodeState> = Vec::with_capacity(node_count);
    for idx in 1..=node_count {
        let id = format!("n{idx}");
        let netns = format!("{cluster}-n{idx}");
        let veth_host = format!("v{cluster}h{idx}");
        let veth_ns = "eth0".to_owned();
        let ip = subnet.node_ip(idx)?;
        let ip_cidr = format!("{ip}/24");

        let setup_res = (|| -> Result<(), String> {
            run_cmd_ignore("ip", &["netns", "del", &netns]);
            run_cmd_ignore("ip", &["link", "del", &veth_host]);
            run_cmd("ip", &["netns", "add", &netns])?;
            run_cmd(
                "ip",
                &[
                    "link", "add", &veth_host, "type", "veth", "peer", "name", &veth_ns, "netns",
                    &netns,
                ],
            )?;
            run_cmd(
                "ip",
                &[
                    "link", "set", &veth_host, "master", &bridge, "mtu", &mtu_str, "up",
                ],
            )?;
            run_cmd(
                "ip",
                &["netns", "exec", &netns, "ip", "link", "set", "lo", "up"],
            )?;
            run_cmd(
                "ip",
                &[
                    "netns", "exec", &netns, "ip", "addr", "add", &ip_cidr, "dev", &veth_ns,
                ],
            )?;
            run_cmd(
                "ip",
                &[
                    "netns", "exec", &netns, "ip", "link", "set", &veth_ns, "mtu", &mtu_str, "up",
                ],
            )?;
            Ok(())
        })();

        if let Err(e) = setup_res {
            for created in &nodes {
                run_cmd_ignore("ip", &["netns", "del", &created.netns]);
                run_cmd_ignore("ip", &["link", "del", &created.veth_host]);
            }
            run_cmd_ignore("ip", &["netns", "del", &netns]);
            run_cmd_ignore("ip", &["link", "del", &veth_host]);
            run_cmd_ignore("ip", &["link", "del", &bridge]);
            return Err(e);
        }

        nodes.push(NodeState {
            id,
            index: idx,
            netns,
            veth_host,
            veth_ns,
            ip,
            profile: "loopback".to_owned(),
            rtt_ms: 0.0,
            rate_bps: None,
            limit: DEFAULT_NETEM_LIMIT,
        });
    }

    let state = ClusterState {
        version: 1,
        name: cluster.to_owned(),
        bridge,
        subnet: subnet.cidr(),
        gateway_ip,
        mtu,
        nodes,
        last_check: None,
    };
    state.save()?;
    Ok(state)
}

/// Executes an arbitrary command inside a node's network namespace, returning its exit code.
pub fn run_in_node(cluster: &str, node_selector: &str, cmd: &[String]) -> Result<i32, String> {
    ensure_linux()?;
    if cmd.is_empty() {
        return Err(
            "missing command after `--` (usage: matrixnet run <node> -- <cmd> [args...])"
                .to_owned(),
        );
    }
    let state = ClusterState::load(cluster)?;
    if matches!(node_selector, "host" | "bridge") {
        let status = Command::new(&cmd[0])
            .args(&cmd[1..])
            .status()
            .map_err(|e| format!("failed to run `{}`: {e}", cmd[0]))?;
        return Ok(status.code().unwrap_or(1));
    }
    let node = state.find_node(node_selector)?;
    let status = Command::new("ip")
        .args(["netns", "exec", &node.netns])
        .args(cmd)
        .status()
        .map_err(|e| format!("failed to run `{}` in {}: {e}", cmd[0], node.netns))?;
    Ok(status.code().unwrap_or(1))
}

fn apply_node_tc(
    node: &NodeState,
    rtt_ms: f64,
    rate_bps: Option<u64>,
    limit: u32,
) -> Result<(), String> {
    if rtt_ms <= 0.0 && rate_bps.is_none() {
        run_cmd_ignore(
            "ip",
            &[
                "netns",
                "exec",
                &node.netns,
                "tc",
                "qdisc",
                "del",
                "dev",
                &node.veth_ns,
                "root",
            ],
        );
        return Ok(());
    }
    let mut args: Vec<String> = vec![
        "netns".into(),
        "exec".into(),
        node.netns.clone(),
        "tc".into(),
        "qdisc".into(),
        "replace".into(),
        "dev".into(),
        node.veth_ns.clone(),
        "root".into(),
        "netem".into(),
    ];
    if rtt_ms > 0.0 {
        let one_way_ms = rtt_ms / 2.0;
        args.push("delay".into());
        args.push(format!("{one_way_ms:.3}ms"));
    }
    if let Some(bps) = rate_bps {
        args.push("rate".into());
        args.push(format_tc_rate(bps));
    }
    args.push("limit".into());
    args.push(limit.to_string());

    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_cmd("ip", &refs)?;
    Ok(())
}

/// Applies shaping (`ProfileSpec`) to `"all"` or a single node, updating state.
pub fn set_shaping(
    cluster: &str,
    target: &str,
    spec: &ProfileSpec,
) -> Result<ClusterState, String> {
    ensure_linux()?;
    let mut state = ClusterState::load(cluster)?;
    if target == "all" {
        for node in &mut state.nodes {
            apply_node_tc(node, spec.rtt_ms, spec.rate_bps, spec.limit)?;
            node.profile = spec.name.clone();
            node.rtt_ms = spec.rtt_ms;
            node.rate_bps = spec.rate_bps;
            node.limit = spec.limit;
        }
    } else {
        let node = state.find_node_mut(target)?;
        apply_node_tc(node, spec.rtt_ms, spec.rate_bps, spec.limit)?;
        node.profile = spec.name.clone();
        node.rtt_ms = spec.rtt_ms;
        node.rate_bps = spec.rate_bps;
        node.limit = spec.limit;
    }
    state.save()?;
    Ok(state)
}

/// Runs live RTT (`ping`) + built-in single-stream TCP throughput calibration between two nodes.
pub fn check_cluster(
    cluster: &str,
    from_sel: Option<&str>,
    to_sel: Option<&str>,
    probe_bytes: Option<u64>,
    pings: u32,
    tolerance_pct: f64,
) -> Result<CheckReport, String> {
    ensure_linux()?;
    let mut state = ClusterState::load(cluster)?;
    if state.nodes.len() < 2 {
        return Err(format!(
            "cluster '{}' has only {} node(s); need at least 2 nodes to calibrate",
            state.name,
            state.nodes.len()
        ));
    }
    let from = state.find_node(from_sel.unwrap_or("n1"))?.clone();
    let to = state.find_node(to_sel.unwrap_or("n2"))?.clone();
    if from.id == to.id {
        return Err(format!(
            "--from and --to must be distinct nodes (both '{}')",
            from.id
        ));
    }

    let ping_count = pings.to_string();
    let ping_out = run_cmd(
        "ip",
        &[
            "netns",
            "exec",
            &from.netns,
            "ping",
            "-c",
            &ping_count,
            "-i",
            "0.02",
            &to.ip,
        ],
    )?;
    let ping_rtt = parse_ping_rtt(&ping_out)?;

    let exe = std::env::current_exe()
        .map_err(|e| format!("failed to locate current matrixnet executable: {e}"))?;
    let exe_str = exe
        .to_str()
        .ok_or_else(|| "non-UTF8 matrixnet executable path".to_owned())?;

    let default_bytes = match from.rate_bps {
        Some(bps) if bps < 500_000_000 => 32 * 1024 * 1024,
        _ => 128 * 1024 * 1024,
    };
    let bytes = probe_bytes.unwrap_or(default_bytes);
    let bind_arg = format!("{}:0", to.ip);

    let mut srv = Command::new("ip")
        .args([
            "netns",
            "exec",
            &to.netns,
            exe_str,
            "__probe-server",
            &bind_arg,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn probe server in {}: {e}", to.netns))?;

    let srv_stdout = srv
        .stdout
        .take()
        .ok_or_else(|| "missing probe server stdout".to_owned())?;
    let mut reader = BufReader::new(srv_stdout);
    let mut ready_line = String::new();
    let target_addr = match reader.read_line(&mut ready_line) {
        Ok(n) if n > 0 && ready_line.starts_with("READY ") => {
            ready_line.trim_start_matches("READY ").trim().to_owned()
        }
        _ => {
            let _ = srv.kill();
            let out = srv.wait_with_output();
            let stderr = out
                .map(|o| String::from_utf8_lossy(&o.stderr).into_owned())
                .unwrap_or_default();
            return Err(format!("probe server failed to start: {stderr}"));
        }
    };

    let bytes_str = bytes.to_string();
    let cli_out = run_cmd(
        "ip",
        &[
            "netns",
            "exec",
            &from.netns,
            exe_str,
            "__probe-client",
            &target_addr,
            &bytes_str,
        ],
    );
    let _ = srv.wait();
    let cli_json = cli_out?;
    let tcp: TcpProbeResult = serde_json::from_str(cli_json.trim())
        .map_err(|e| format!("failed to parse probe client output '{cli_json}': {e}"))?;

    let expected_rtt_ms = (from.rtt_ms / 2.0) + (to.rtt_ms / 2.0);
    let expected_rate_bps = from.rate_bps;
    let report = evaluate_check(
        &from.id,
        &to.id,
        expected_rtt_ms,
        expected_rate_bps,
        tolerance_pct,
        ping_rtt,
        tcp,
    );

    state.last_check = Some(report.clone());
    state.save()?;
    Ok(report)
}
