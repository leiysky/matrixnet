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

//! Built-in TCP throughput probe, ping RTT parser, and consistency check evaluator.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

const CHUNK_SIZE: usize = 256 * 1024;
/// Extra RTT slack (ms) to absorb kernel timer jitter on sub-millisecond links.
const RTT_MIN_FLOOR_SLACK_MS: f64 = 0.05;
const RTT_AVG_JITTER_SLACK_MS: f64 = 0.15;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PingRtt {
    pub min_ms: f64,
    pub avg_ms: f64,
    pub max_ms: f64,
    pub mdev_ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TcpProbeResult {
    pub bytes_sent: u64,
    pub wall_s: f64,
    pub gbps: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckReport {
    pub from: String,
    pub to: String,
    pub expected_rtt_ms: f64,
    pub expected_rate_bps: Option<u64>,
    pub tolerance_pct: f64,
    pub ping_rtt: PingRtt,
    pub tcp: TcpProbeResult,
    pub rtt_ok: bool,
    pub rate_ok: bool,
    pub passed: bool,
    pub diagnostics: Vec<String>,
}

/// Runs a one-shot TCP sink server (`matrixnet __probe-server <bind_addr>`).
/// Prints `READY <ip:port>` on stdout once bound so the caller knows when to connect.
pub fn run_probe_server(bind_addr: &str) -> Result<u64, String> {
    let listener = TcpListener::bind(bind_addr)
        .map_err(|e| format!("probe server bind '{bind_addr}' failed: {e}"))?;
    let local = listener
        .local_addr()
        .map_err(|e| format!("probe server local_addr failed: {e}"))?;
    println!("READY {local}");
    let _ = std::io::stdout().flush();

    let (mut stream, _) = listener
        .accept()
        .map_err(|e| format!("probe server accept failed: {e}"))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));

    let mut buf = vec![0u8; CHUNK_SIZE];
    let mut total: u64 = 0;
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => total += n as u64,
            Err(e) => return Err(format!("probe server read failed: {e}")),
        }
    }
    let _ = stream.write_all(&total.to_le_bytes());
    let _ = stream.flush();
    Ok(total)
}

/// Connects to the probe server, streams `total_bytes` with `TCP_NODELAY`, and waits for ACK.
pub fn run_probe_client(target_addr: &str, total_bytes: u64) -> Result<TcpProbeResult, String> {
    let mut stream = TcpStream::connect(target_addr)
        .map_err(|e| format!("probe client connect '{target_addr}' failed: {e}"))?;
    stream
        .set_nodelay(true)
        .map_err(|e| format!("set_nodelay failed: {e}"))?;
    let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));

    let buf = vec![0x5au8; CHUNK_SIZE];
    let start = Instant::now();
    let mut remaining = total_bytes;
    while remaining > 0 {
        let to_send = (remaining as usize).min(buf.len());
        stream
            .write_all(&buf[..to_send])
            .map_err(|e| format!("probe client write failed: {e}"))?;
        remaining -= to_send as u64;
    }
    stream
        .shutdown(std::net::Shutdown::Write)
        .map_err(|e| format!("probe client shutdown(Write) failed: {e}"))?;

    let mut ack = [0u8; 8];
    stream
        .read_exact(&mut ack)
        .map_err(|e| format!("probe client ack read failed: {e}"))?;
    let wall_s = start.elapsed().as_secs_f64();
    let received = u64::from_le_bytes(ack);
    if received != total_bytes {
        return Err(format!(
            "probe byte mismatch: sent {total_bytes}, server received {received}"
        ));
    }
    let gbps = (total_bytes as f64 * 8.0) / wall_s / 1e9;
    Ok(TcpProbeResult {
        bytes_sent: total_bytes,
        wall_s,
        gbps,
    })
}

/// Parses Linux iputils `ping` or macOS BSD `ping` summary line.
pub fn parse_ping_rtt(stdout: &str) -> Result<PingRtt, String> {
    for line in stdout.lines() {
        if let Some((_, rhs)) = line.split_once(" = ") {
            let stats_part = rhs.split_whitespace().next().unwrap_or("");
            let nums: Vec<f64> = stats_part
                .split('/')
                .filter_map(|s| s.parse::<f64>().ok())
                .collect();
            if nums.len() == 4 {
                return Ok(PingRtt {
                    min_ms: nums[0],
                    avg_ms: nums[1],
                    max_ms: nums[2],
                    mdev_ms: nums[3],
                });
            }
        }
    }
    Err(format!("could not parse ping RTT summary from:\n{stdout}"))
}

/// Evaluates measured RTT and TCP throughput against configured targets within `tolerance_pct`.
pub fn evaluate_check(
    from: &str,
    to: &str,
    expected_rtt_ms: f64,
    expected_rate_bps: Option<u64>,
    tolerance_pct: f64,
    ping_rtt: PingRtt,
    tcp: TcpProbeResult,
) -> CheckReport {
    let tol = tolerance_pct / 100.0;
    let mut diagnostics = Vec::new();

    let rtt_ok = if expected_rtt_ms > 0.0 {
        let min_lo = (expected_rtt_ms * (1.0 - tol) - RTT_MIN_FLOOR_SLACK_MS).max(0.0);
        let avg_hi = expected_rtt_ms * (1.0 + tol) + RTT_AVG_JITTER_SLACK_MS;
        let ok_lo = ping_rtt.min_ms >= min_lo;
        let ok_hi = ping_rtt.avg_ms <= avg_hi;
        if !ok_lo {
            diagnostics.push(format!(
                "RTT min {:.3} ms is below expected floor {:.3} ms (target {:.3} ms, -{:.0}%)",
                ping_rtt.min_ms, min_lo, expected_rtt_ms, tolerance_pct
            ));
        }
        if !ok_hi {
            diagnostics.push(format!(
                "RTT avg {:.3} ms exceeds expected ceiling {:.3} ms (target {:.3} ms, +{:.0}%)",
                ping_rtt.avg_ms, avg_hi, expected_rtt_ms, tolerance_pct
            ));
        }
        ok_lo && ok_hi
    } else {
        let ok = ping_rtt.avg_ms <= 2.0;
        if !ok {
            diagnostics.push(format!(
                "unconstrained RTT avg {:.3} ms unexpectedly exceeded 2.0 ms",
                ping_rtt.avg_ms
            ));
        }
        ok
    };

    let rate_ok = match expected_rate_bps {
        Some(cap_bps) => {
            let cap_gbps = cap_bps as f64 / 1e9;
            let lo = cap_gbps * (1.0 - tol);
            let hi = cap_gbps * (1.0 + tol);
            let ok = tcp.gbps >= lo && tcp.gbps <= hi;
            if !ok {
                diagnostics.push(format!(
                    "TCP throughput {:.3} Gbps outside [{:.3}, {:.3}] Gbps (target {:.3} Gbps ±{:.0}%)",
                    tcp.gbps, lo, hi, cap_gbps, tolerance_pct
                ));
            }
            ok
        }
        None => true,
    };

    let passed = rtt_ok && rate_ok;
    CheckReport {
        from: from.to_owned(),
        to: to.to_owned(),
        expected_rtt_ms,
        expected_rate_bps,
        tolerance_pct,
        ping_rtt,
        tcp,
        rtt_ok,
        rate_ok,
        passed,
        diagnostics,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_linux_and_macos_ping() {
        let linux = "rtt min/avg/max/mdev = 0.508/0.539/1.039/0.114 ms\n";
        let r = parse_ping_rtt(linux).unwrap();
        assert!((r.min_ms - 0.508).abs() < 1e-6);
        assert!((r.avg_ms - 0.539).abs() < 1e-6);

        let mac = "round-trip min/avg/max/stddev = 0.042/0.061/0.112/0.021 ms\n";
        let m = parse_ping_rtt(mac).unwrap();
        assert!((m.avg_ms - 0.061).abs() < 1e-6);
    }

    #[test]
    fn evaluates_lan_and_cross_az_within_10_pct() {
        let lan = evaluate_check(
            "n1",
            "n2",
            0.5,
            Some(10_000_000_000),
            10.0,
            PingRtt {
                min_ms: 0.508,
                avg_ms: 0.539,
                max_ms: 1.039,
                mdev_ms: 0.114,
            },
            TcpProbeResult {
                bytes_sent: 134_217_728,
                wall_s: 0.112,
                gbps: 9.565,
            },
        );
        assert!(lan.passed, "{:?}", lan.diagnostics);

        let cross_az = evaluate_check(
            "n1",
            "n2",
            2.0,
            Some(1_000_000_000),
            10.0,
            PingRtt {
                min_ms: 2.009,
                avg_ms: 2.116,
                max_ms: 4.053,
                mdev_ms: 0.444,
            },
            TcpProbeResult {
                bytes_sent: 134_217_728,
                wall_s: 1.108,
                gbps: 0.969,
            },
        );
        assert!(cross_az.passed, "{:?}", cross_az.diagnostics);

        let bad = evaluate_check(
            "n1",
            "n2",
            2.0,
            Some(1_000_000_000),
            10.0,
            PingRtt {
                min_ms: 2.0,
                avg_ms: 42.1,
                max_ms: 45.0,
                mdev_ms: 1.0,
            },
            TcpProbeResult {
                bytes_sent: 134_217_728,
                wall_s: 0.04,
                gbps: 26.8,
            },
        );
        assert!(!bad.passed);
        assert!(!bad.rtt_ok);
        assert!(!bad.rate_ok);
    }

    #[test]
    fn loopback_tcp_probe_round_trip() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = vec![0u8; 64 * 1024];
            let mut total = 0u64;
            loop {
                let n = s.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                total += n as u64;
            }
            s.write_all(&total.to_le_bytes()).unwrap();
            total
        });
        let res = run_probe_client(&addr.to_string(), 4 * 1024 * 1024).unwrap();
        assert_eq!(res.bytes_sent, 4 * 1024 * 1024);
        assert!(res.gbps > 0.0);
        assert_eq!(handle.join().unwrap(), 4 * 1024 * 1024);
    }
}
