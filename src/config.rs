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

//! Network profile definitions, unit parsers, and TOML config loading.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::Path;

use serde::{Deserialize, Serialize};

pub const DEFAULT_CLUSTER: &str = "mnet";
pub const DEFAULT_MTU: u32 = 1500;
pub const DEFAULT_NETEM_LIMIT: u32 = 20_000;
pub const DEFAULT_SUBNET: &str = "10.209.0.0/24";
pub const DEFAULT_TOLERANCE_PCT: f64 = 10.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfileSpec {
    pub name: String,
    pub description: String,
    /// Target bidirectional node-to-node RTT in milliseconds (0.0 means no injected delay).
    pub rtt_ms: f64,
    /// Target per-node egress bandwidth cap in bits/sec (`None` means unlimited).
    pub rate_bps: Option<u64>,
    pub mtu: u32,
    pub limit: u32,
}

#[derive(Debug, Clone, Deserialize)]
struct FileConfig {
    #[serde(default)]
    profiles: BTreeMap<String, RawProfile>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawProfile {
    #[serde(default)]
    description: String,
    #[serde(default)]
    rtt: Option<String>,
    #[serde(default)]
    rate: Option<String>,
    #[serde(default)]
    mtu: Option<u32>,
    #[serde(default)]
    limit: Option<u32>,
}

/// Built-in network presets shipped with `matrixnet`.
pub fn builtin_profiles() -> BTreeMap<String, ProfileSpec> {
    let mut map = BTreeMap::new();
    for spec in [
        ProfileSpec {
            name: "loopback".to_owned(),
            description: "Unconstrained namespace baseline (no injected RTT or rate cap)"
                .to_owned(),
            rtt_ms: 0.0,
            rate_bps: None,
            mtu: DEFAULT_MTU,
            limit: DEFAULT_NETEM_LIMIT,
        },
        ProfileSpec {
            name: "lan".to_owned(),
            description: "Same datacenter / same AZ (0.5 ms RTT, 10 Gbps)".to_owned(),
            rtt_ms: 0.5,
            rate_bps: Some(10_000_000_000),
            mtu: DEFAULT_MTU,
            limit: DEFAULT_NETEM_LIMIT,
        },
        ProfileSpec {
            name: "cross-az".to_owned(),
            description: "Cross-AZ or constrained link (2 ms RTT, 1 Gbps)".to_owned(),
            rtt_ms: 2.0,
            rate_bps: Some(1_000_000_000),
            mtu: DEFAULT_MTU,
            limit: DEFAULT_NETEM_LIMIT,
        },
    ] {
        map.insert(spec.name.clone(), spec);
    }
    map
}

/// Loads built-in presets merged with an optional TOML config file.
pub fn load_profiles(config_path: Option<&Path>) -> Result<BTreeMap<String, ProfileSpec>, String> {
    let mut profiles = builtin_profiles();
    if let Some(path) = config_path {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read config '{}': {e}", path.display()))?;
        let parsed: FileConfig = toml::from_str(&raw)
            .map_err(|e| format!("failed to parse TOML config '{}': {e}", path.display()))?;
        for (name, p) in parsed.profiles {
            let rtt_ms = match p.rtt.as_deref() {
                Some(s) => parse_duration_ms(s)?,
                None => 0.0,
            };
            let rate_bps = match p.rate.as_deref() {
                Some(s) => parse_rate_bps(s)?,
                None => None,
            };
            let spec = ProfileSpec {
                name: name.clone(),
                description: if p.description.is_empty() {
                    format!("Custom profile '{name}' from {}", path.display())
                } else {
                    p.description
                },
                rtt_ms,
                rate_bps,
                mtu: p.mtu.unwrap_or(DEFAULT_MTU),
                limit: p.limit.unwrap_or(DEFAULT_NETEM_LIMIT),
            };
            profiles.insert(name, spec);
        }
    }
    Ok(profiles)
}

/// Resolves a profile name (including friendly aliases like `unconstrained` -> `loopback`).
pub fn resolve_profile(
    profiles: &BTreeMap<String, ProfileSpec>,
    name: &str,
) -> Result<ProfileSpec, String> {
    let key = match name {
        "unconstrained" | "none" => "loopback",
        other => other,
    };
    profiles.get(key).cloned().ok_or_else(|| {
        let names: Vec<_> = profiles.keys().map(String::as_str).collect();
        format!("unknown profile '{name}'; available: {}", names.join(", "))
    })
}

/// Parses a duration string into milliseconds (e.g. `0.5ms`, `2ms`, `500us`, `0.01s`, `0`).
pub fn parse_duration_ms(raw: &str) -> Result<f64, String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return Err("empty duration".to_owned());
    }
    let (num_str, mult) = if let Some(v) = s.strip_suffix("ms") {
        (v, 1.0)
    } else if let Some(v) = s.strip_suffix("us") {
        (v, 0.001)
    } else if let Some(v) = s.strip_suffix("µs") {
        (v, 0.001)
    } else if let Some(v) = s.strip_suffix('s') {
        (v, 1000.0)
    } else {
        (s.as_str(), 1.0)
    };
    let val: f64 = num_str
        .trim()
        .parse()
        .map_err(|_| format!("invalid duration '{raw}' (expected e.g. 0.5ms, 2ms, 500us)"))?;
    if !val.is_finite() || val < 0.0 {
        return Err(format!("duration must be non-negative finite, got '{raw}'"));
    }
    Ok(val * mult)
}

/// Parses a bandwidth rate string into bits/sec (`None` for `unlimited` / `none` / `0`).
pub fn parse_rate_bps(raw: &str) -> Result<Option<u64>, String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return Err("empty rate".to_owned());
    }
    if matches!(s.as_str(), "unlimited" | "none" | "off" | "0") {
        return Ok(None);
    }
    let suffixes: &[(&str, f64)] = &[
        ("gbit", 1e9),
        ("gbps", 1e9),
        ("g", 1e9),
        ("mbit", 1e6),
        ("mbps", 1e6),
        ("m", 1e6),
        ("kbit", 1e3),
        ("kbps", 1e3),
        ("k", 1e3),
        ("bit", 1.0),
        ("bps", 1.0),
    ];
    for (suf, mult) in suffixes {
        if let Some(num_str) = s.strip_suffix(suf) {
            let val: f64 = num_str.trim().parse().map_err(|_| {
                format!("invalid rate '{raw}' (expected e.g. 10gbit, 1gbit, 500mbit)")
            })?;
            if !val.is_finite() || val < 0.0 {
                return Err(format!("rate must be non-negative finite, got '{raw}'"));
            }
            if val == 0.0 {
                return Ok(None);
            }
            return Ok(Some((val * mult).round() as u64));
        }
    }
    Err(format!(
        "invalid rate '{raw}' (expected unit like gbit, mbit, kbit, gbps, mbps, or unlimited)"
    ))
}

/// Formats a bits/sec value into a `tc netem rate` argument (e.g. `10gbit`, `1gbit`, `500mbit`).
pub fn format_tc_rate(bps: u64) -> String {
    if bps.is_multiple_of(1_000_000_000) {
        format!("{}gbit", bps / 1_000_000_000)
    } else if bps.is_multiple_of(1_000_000) {
        format!("{}mbit", bps / 1_000_000)
    } else if bps.is_multiple_of(1_000) {
        format!("{}kbit", bps / 1_000)
    } else {
        format!("{bps}bit")
    }
}

/// Parses a `/24` IPv4 subnet (e.g. `10.209.0.0/24`) for bridge + node addressing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Subnet24 {
    pub octets: [u8; 3],
}

impl Subnet24 {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let (ip_str, prefix_str) = raw
            .split_once('/')
            .ok_or_else(|| format!("invalid subnet '{raw}' (expected CIDR like 10.209.0.0/24)"))?;
        if prefix_str != "24" {
            return Err(format!(
                "subnet '{raw}' must be a /24 prefix (got /{prefix_str})"
            ));
        }
        let ip: Ipv4Addr = ip_str
            .parse()
            .map_err(|_| format!("invalid IPv4 address in subnet '{raw}'"))?;
        let [a, b, c, _] = ip.octets();
        Ok(Self { octets: [a, b, c] })
    }

    pub fn gateway_ip(&self) -> String {
        format!("{}.{}.{}.1", self.octets[0], self.octets[1], self.octets[2])
    }

    pub fn node_ip(&self, index_1based: usize) -> Result<String, String> {
        let last = 10usize
            .checked_add(index_1based)
            .filter(|&v| v <= 254)
            .ok_or_else(|| format!("too many nodes ({index_1based}) for /24 subnet"))?;
        Ok(format!(
            "{}.{}.{}.{last}",
            self.octets[0], self.octets[1], self.octets[2]
        ))
    }

    pub fn cidr(&self) -> String {
        format!(
            "{}.{}.{}.0/24",
            self.octets[0], self.octets[1], self.octets[2]
        )
    }
}

/// Validates a short cluster name suitable for Linux bridge/veth interface names (<= 6 chars).
pub fn validate_cluster_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 6 {
        return Err(format!(
            "cluster name '{name}' must be 1..=6 ASCII alphanumeric chars (Linux IFNAMSIZ limit)"
        ));
    }
    if !name.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(format!(
            "cluster name '{name}' must contain only ASCII letters and digits"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_durations_and_rates() {
        assert!((parse_duration_ms("0.5ms").unwrap() - 0.5).abs() < 1e-9);
        assert!((parse_duration_ms("2ms").unwrap() - 2.0).abs() < 1e-9);
        assert!((parse_duration_ms("500us").unwrap() - 0.5).abs() < 1e-9);
        assert!((parse_duration_ms("0.01s").unwrap() - 10.0).abs() < 1e-9);
        assert_eq!(parse_duration_ms("0").unwrap(), 0.0);
        assert!(parse_duration_ms("-1ms").is_err());

        assert_eq!(parse_rate_bps("10gbit").unwrap(), Some(10_000_000_000));
        assert_eq!(parse_rate_bps("1Gbps").unwrap(), Some(1_000_000_000));
        assert_eq!(parse_rate_bps("500mbit").unwrap(), Some(500_000_000));
        assert_eq!(parse_rate_bps("unlimited").unwrap(), None);
        assert_eq!(parse_rate_bps("0").unwrap(), None);
        assert_eq!(format_tc_rate(10_000_000_000), "10gbit");
        assert_eq!(format_tc_rate(1_000_000_000), "1gbit");
        assert_eq!(format_tc_rate(500_000_000), "500mbit");
    }

    #[test]
    fn loads_builtin_and_toml_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("matrixnet.toml");
        std::fs::write(
            &cfg,
            r#"
[profiles.wan]
description = "Cross-region link"
rtt = "20ms"
rate = "500mbit"
"#,
        )
        .unwrap();
        let profiles = load_profiles(Some(&cfg)).unwrap();
        assert_eq!(profiles["lan"].rtt_ms, 0.5);
        assert_eq!(profiles["lan"].rate_bps, Some(10_000_000_000));
        assert_eq!(profiles["cross-az"].rtt_ms, 2.0);
        assert_eq!(profiles["cross-az"].rate_bps, Some(1_000_000_000));
        assert_eq!(profiles["wan"].rtt_ms, 20.0);
        assert_eq!(profiles["wan"].rate_bps, Some(500_000_000));
        assert_eq!(
            resolve_profile(&profiles, "unconstrained").unwrap().name,
            "loopback"
        );
    }

    #[test]
    fn parses_subnet_and_validates_names() {
        let s = Subnet24::parse("10.209.0.0/24").unwrap();
        assert_eq!(s.gateway_ip(), "10.209.0.1");
        assert_eq!(s.node_ip(1).unwrap(), "10.209.0.11");
        assert_eq!(s.node_ip(8).unwrap(), "10.209.0.18");
        assert!(Subnet24::parse("10.209.0.0/16").is_err());
        assert!(validate_cluster_name("mnet").is_ok());
        assert!(validate_cluster_name("toolongname").is_err());
        assert!(validate_cluster_name("bad-name").is_err());
    }
}
