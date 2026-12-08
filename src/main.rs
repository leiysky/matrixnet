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

//! CLI entry point for `matrixnet` — local Linux multi-node overlay network simulator.

use std::path::PathBuf;
use std::process::ExitCode;

use matrixnet::config::{
    DEFAULT_CLUSTER, DEFAULT_MTU, DEFAULT_NETEM_LIMIT, DEFAULT_SUBNET, DEFAULT_TOLERANCE_PCT,
    ProfileSpec, load_profiles, parse_duration_ms, parse_rate_bps, resolve_profile,
};
use matrixnet::net;
use matrixnet::probe::{CheckReport, run_probe_client, run_probe_server};
use matrixnet::state::ClusterState;

const USAGE: &str = "\
matrixnet — local Linux multi-node overlay network simulator

USAGE:
  matrixnet up --nodes <N> [--name <cluster>] [--subnet <CIDR>] [--mtu <bytes>] [--profile <name>] [--config <path>] [--json]
  matrixnet run <node> [--name <cluster>] -- <cmd> [args...]
  matrixnet set <all|node> (--profile <name> | [--rtt <dur>] [--rate <rate>]) [--name <cluster>] [--config <path>] [--tolerance <pct>] [--no-check] [--json]
  matrixnet check [--name <cluster>] [--from <node>] [--to <node>] [--bytes <N>] [--pings <N>] [--tolerance <pct>] [--json]
  matrixnet status [--name <cluster>] [--json]
  matrixnet profiles [--config <path>] [--json]
  matrixnet down [--name <cluster>]

PRESET PROFILES:
  loopback   Unconstrained namespace baseline (0 ms, unlimited)
  lan        Same datacenter / same AZ (0.5 ms RTT, 10 gbit)
  cross-az   Cross-AZ / constrained link (2 ms RTT, 1 gbit)
";

fn default_config_path(explicit: Option<PathBuf>) -> Option<PathBuf> {
    if explicit.is_some() {
        return explicit;
    }
    let local = PathBuf::from("matrixnet.toml");
    local.is_file().then_some(local)
}

fn format_rate_human(bps: Option<u64>) -> String {
    match bps {
        None => "unlimited".to_owned(),
        Some(v) if v >= 1_000_000_000 => format!("{:.2} Gbps", v as f64 / 1e9),
        Some(v) if v >= 1_000_000 => format!("{:.1} Mbps", v as f64 / 1e6),
        Some(v) => format!("{v} bps"),
    }
}

fn print_cluster(state: &ClusterState, json: bool) {
    if json {
        println!("{}", serde_json::to_string_pretty(state).unwrap());
        return;
    }
    println!(
        "cluster={} bridge={} gateway={} subnet={} mtu={}",
        state.name, state.bridge, state.gateway_ip, state.subnet, state.mtu
    );
    for n in &state.nodes {
        println!(
            "  {:<4} ip={:<13} netns={:<10} profile={:<10} rtt={:.2}ms rate={}",
            n.id,
            n.ip,
            n.netns,
            n.profile,
            n.rtt_ms,
            format_rate_human(n.rate_bps)
        );
    }
}

fn print_check(report: &CheckReport, json: bool) {
    if json {
        println!("{}", serde_json::to_string_pretty(report).unwrap());
        return;
    }
    let verdict = if report.passed { "PASS" } else { "FAIL" };
    println!(
        "[{verdict}] {} -> {} | RTT min={:.3}ms avg={:.3}ms (target {:.2}ms) | TCP {:.3} Gbps ({:.0} MiB in {:.3}s, target {}) | tol=±{:.0}%",
        report.from,
        report.to,
        report.ping_rtt.min_ms,
        report.ping_rtt.avg_ms,
        report.expected_rtt_ms,
        report.tcp.gbps,
        report.tcp.bytes_sent as f64 / (1024.0 * 1024.0),
        report.tcp.wall_s,
        format_rate_human(report.expected_rate_bps),
        report.tolerance_pct,
    );
    for d in &report.diagnostics {
        eprintln!("  diagnostic: {d}");
    }
}

fn next_arg(args: &[String], i: &mut usize, flag: &str) -> Result<String, String> {
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    if matches!(args[0].as_str(), "-V" | "--version") {
        println!("matrixnet {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    match dispatch(&args[0], &args[1..]) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn dispatch(sub: &str, args: &[String]) -> Result<ExitCode, String> {
    match sub {
        "__probe-server" => {
            let bind = args
                .first()
                .ok_or_else(|| "usage: matrixnet __probe-server <ip:port>".to_owned())?;
            run_probe_server(bind)?;
            Ok(ExitCode::SUCCESS)
        }
        "__probe-client" => {
            if args.len() < 2 {
                return Err("usage: matrixnet __probe-client <ip:port> <bytes>".to_owned());
            }
            let bytes: u64 = args[1]
                .parse()
                .map_err(|_| format!("invalid byte count '{}'", args[1]))?;
            let res = run_probe_client(&args[0], bytes)?;
            println!("{}", serde_json::to_string(&res).unwrap());
            Ok(ExitCode::SUCCESS)
        }
        "up" => cmd_up(args),
        "run" => cmd_run(args),
        "set" => cmd_set(args),
        "check" => cmd_check(args),
        "status" => cmd_status(args),
        "profiles" => cmd_profiles(args),
        "down" => cmd_down(args),
        other => Err(format!("unknown subcommand '{other}'\n\n{USAGE}")),
    }
}

fn cmd_up(args: &[String]) -> Result<ExitCode, String> {
    let mut nodes: Option<usize> = None;
    let mut cluster = DEFAULT_CLUSTER.to_owned();
    let mut subnet = DEFAULT_SUBNET.to_owned();
    let mut mtu = DEFAULT_MTU;
    let mut profile: Option<String> = None;
    let mut config: Option<PathBuf> = None;
    let mut tolerance = DEFAULT_TOLERANCE_PCT;
    let mut no_check = false;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--nodes" | "-n" => {
                let v = next_arg(args, &mut i, "--nodes")?;
                nodes = Some(v.parse().map_err(|_| format!("invalid --nodes '{v}'"))?);
            }
            "--name" => cluster = next_arg(args, &mut i, "--name")?,
            "--subnet" => subnet = next_arg(args, &mut i, "--subnet")?,
            "--mtu" => {
                let v = next_arg(args, &mut i, "--mtu")?;
                mtu = v.parse().map_err(|_| format!("invalid --mtu '{v}'"))?;
            }
            "--profile" => profile = Some(next_arg(args, &mut i, "--profile")?),
            "--config" => config = Some(PathBuf::from(next_arg(args, &mut i, "--config")?)),
            "--tolerance" => {
                let v = next_arg(args, &mut i, "--tolerance")?;
                tolerance = v
                    .parse()
                    .map_err(|_| format!("invalid --tolerance '{v}'"))?;
            }
            "--no-check" => no_check = true,
            "--json" => json = true,
            other => return Err(format!("unknown flag '{other}' for `matrixnet up`")),
        }
        i += 1;
    }

    let node_count = nodes.ok_or_else(|| "missing required `--nodes <N>`".to_owned())?;
    let mut state = net::up(&cluster, node_count, &subnet, mtu)?;

    if let Some(prof_name) = profile {
        let cfg = default_config_path(config);
        let profiles = load_profiles(cfg.as_deref())?;
        let spec = resolve_profile(&profiles, &prof_name)?;
        state = net::set_shaping(&cluster, "all", &spec)?;
        if !no_check && state.nodes.len() >= 2 {
            let report = net::check_cluster(&cluster, None, None, None, 20, tolerance)?;
            print_cluster(&ClusterState::load(&cluster)?, json);
            if !json {
                print_check(&report, false);
            }
            return Ok(if report.passed {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            });
        }
    }

    print_cluster(&state, json);
    Ok(ExitCode::SUCCESS)
}

fn cmd_run(args: &[String]) -> Result<ExitCode, String> {
    if args.is_empty() {
        return Err("usage: matrixnet run <node> [--name <cluster>] -- <cmd> [args...]".to_owned());
    }
    let node = args[0].clone();
    let mut cluster = DEFAULT_CLUSTER.to_owned();
    let mut cmd_start: Option<usize> = None;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--" => {
                cmd_start = Some(i + 1);
                break;
            }
            "--name" => cluster = next_arg(args, &mut i, "--name")?,
            _ => {
                cmd_start = Some(i);
                break;
            }
        }
        i += 1;
    }
    let cmd = cmd_start.map(|s| args[s..].to_vec()).unwrap_or_default();
    let code = net::run_in_node(&cluster, &node, &cmd)?;
    Ok(ExitCode::from(u8::try_from(code).unwrap_or(1)))
}

fn cmd_set(args: &[String]) -> Result<ExitCode, String> {
    if args.is_empty() {
        return Err(
            "usage: matrixnet set <all|node> (--profile <name> | --rtt <dur> --rate <rate>)"
                .to_owned(),
        );
    }
    let target = args[0].clone();
    let mut cluster = DEFAULT_CLUSTER.to_owned();
    let mut profile_name: Option<String> = None;
    let mut rtt_raw: Option<String> = None;
    let mut rate_raw: Option<String> = None;
    let mut limit = DEFAULT_NETEM_LIMIT;
    let mut config: Option<PathBuf> = None;
    let mut tolerance = DEFAULT_TOLERANCE_PCT;
    let mut no_check = false;
    let mut json = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--name" => cluster = next_arg(args, &mut i, "--name")?,
            "--profile" => profile_name = Some(next_arg(args, &mut i, "--profile")?),
            "--rtt" => rtt_raw = Some(next_arg(args, &mut i, "--rtt")?),
            "--rate" => rate_raw = Some(next_arg(args, &mut i, "--rate")?),
            "--limit" => {
                let v = next_arg(args, &mut i, "--limit")?;
                limit = v.parse().map_err(|_| format!("invalid --limit '{v}'"))?;
            }
            "--config" => config = Some(PathBuf::from(next_arg(args, &mut i, "--config")?)),
            "--tolerance" => {
                let v = next_arg(args, &mut i, "--tolerance")?;
                tolerance = v
                    .parse()
                    .map_err(|_| format!("invalid --tolerance '{v}'"))?;
            }
            "--no-check" => no_check = true,
            "--json" => json = true,
            other => return Err(format!("unknown flag '{other}' for `matrixnet set`")),
        }
        i += 1;
    }

    let spec = if let Some(pname) = profile_name {
        let cfg = default_config_path(config);
        let profiles = load_profiles(cfg.as_deref())?;
        let mut s = resolve_profile(&profiles, &pname)?;
        if let Some(r) = rtt_raw {
            s.rtt_ms = parse_duration_ms(&r)?;
        }
        if let Some(r) = rate_raw {
            s.rate_bps = parse_rate_bps(&r)?;
        }
        s
    } else {
        if rtt_raw.is_none() && rate_raw.is_none() {
            return Err(
                "specify `--profile <name>` or at least one of `--rtt` / `--rate`".to_owned(),
            );
        }
        let rtt_ms = match rtt_raw.as_deref() {
            Some(r) => parse_duration_ms(r)?,
            None => 0.0,
        };
        let rate_bps = match rate_raw.as_deref() {
            Some(r) => parse_rate_bps(r)?,
            None => None,
        };
        ProfileSpec {
            name: "custom".to_owned(),
            description: "Custom CLI shaping".to_owned(),
            rtt_ms,
            rate_bps,
            mtu: DEFAULT_MTU,
            limit,
        }
    };

    let state = net::set_shaping(&cluster, &target, &spec)?;
    if !no_check && state.nodes.len() >= 2 {
        let from_node = if target == "all" {
            None
        } else {
            Some(target.as_str())
        };
        let to_node = if target == "all" {
            None
        } else {
            state
                .nodes
                .iter()
                .find(|n| n.id != target && n.index.to_string() != target)
                .map(|n| n.id.as_str())
        };
        let report = net::check_cluster(&cluster, from_node, to_node, None, 20, tolerance)?;
        print_check(&report, json);
        return Ok(if report.passed {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }

    print_cluster(&state, json);
    Ok(ExitCode::SUCCESS)
}

fn cmd_check(args: &[String]) -> Result<ExitCode, String> {
    let mut cluster = DEFAULT_CLUSTER.to_owned();
    let mut from: Option<String> = None;
    let mut to: Option<String> = None;
    let mut bytes: Option<u64> = None;
    let mut pings: u32 = 20;
    let mut tolerance = DEFAULT_TOLERANCE_PCT;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--name" => cluster = next_arg(args, &mut i, "--name")?,
            "--from" => from = Some(next_arg(args, &mut i, "--from")?),
            "--to" => to = Some(next_arg(args, &mut i, "--to")?),
            "--bytes" => {
                let v = next_arg(args, &mut i, "--bytes")?;
                bytes = Some(v.parse().map_err(|_| format!("invalid --bytes '{v}'"))?);
            }
            "--pings" => {
                let v = next_arg(args, &mut i, "--pings")?;
                pings = v.parse().map_err(|_| format!("invalid --pings '{v}'"))?;
            }
            "--tolerance" => {
                let v = next_arg(args, &mut i, "--tolerance")?;
                tolerance = v
                    .parse()
                    .map_err(|_| format!("invalid --tolerance '{v}'"))?;
            }
            "--json" => json = true,
            other => return Err(format!("unknown flag '{other}' for `matrixnet check`")),
        }
        i += 1;
    }

    let report = net::check_cluster(
        &cluster,
        from.as_deref(),
        to.as_deref(),
        bytes,
        pings,
        tolerance,
    )?;
    print_check(&report, json);
    Ok(if report.passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn cmd_status(args: &[String]) -> Result<ExitCode, String> {
    let mut cluster = DEFAULT_CLUSTER.to_owned();
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--name" => cluster = next_arg(args, &mut i, "--name")?,
            "--json" => json = true,
            other => return Err(format!("unknown flag '{other}' for `matrixnet status`")),
        }
        i += 1;
    }
    let state = ClusterState::load(&cluster)?;
    print_cluster(&state, json);
    if !json && let Some(ref chk) = state.last_check {
        print_check(chk, false);
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_profiles(args: &[String]) -> Result<ExitCode, String> {
    let mut config: Option<PathBuf> = None;
    let mut json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => config = Some(PathBuf::from(next_arg(args, &mut i, "--config")?)),
            "--json" => json = true,
            other => return Err(format!("unknown flag '{other}' for `matrixnet profiles`")),
        }
        i += 1;
    }
    let cfg = default_config_path(config);
    let profiles = load_profiles(cfg.as_deref())?;
    if json {
        println!("{}", serde_json::to_string_pretty(&profiles).unwrap());
    } else {
        for p in profiles.values() {
            println!(
                "{:<12} rtt={:<7} rate={:<12} mtu={}  {}",
                p.name,
                format!("{:.2}ms", p.rtt_ms),
                format_rate_human(p.rate_bps),
                p.mtu,
                p.description
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_down(args: &[String]) -> Result<ExitCode, String> {
    let mut cluster = DEFAULT_CLUSTER.to_owned();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--name" => cluster = next_arg(args, &mut i, "--name")?,
            other => return Err(format!("unknown flag '{other}' for `matrixnet down`")),
        }
        i += 1;
    }
    net::down(&cluster)?;
    println!("cluster '{cluster}' torn down");
    Ok(ExitCode::SUCCESS)
}
