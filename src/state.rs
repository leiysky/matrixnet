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

//! Cluster topology state persistence (`/run/matrixnet/<cluster>.json`).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::probe::CheckReport;

pub fn state_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("MATRIXNET_STATE_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    PathBuf::from("/run/matrixnet")
}

pub fn state_path(cluster: &str) -> PathBuf {
    state_dir().join(format!("{cluster}.json"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeState {
    pub id: String,
    pub index: usize,
    pub netns: String,
    pub veth_host: String,
    pub veth_ns: String,
    pub ip: String,
    pub profile: String,
    pub rtt_ms: f64,
    pub rate_bps: Option<u64>,
    pub limit: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterState {
    pub version: u32,
    pub name: String,
    pub bridge: String,
    pub subnet: String,
    pub gateway_ip: String,
    pub mtu: u32,
    pub nodes: Vec<NodeState>,
    #[serde(default)]
    pub last_check: Option<CheckReport>,
}

impl ClusterState {
    pub fn load(cluster: &str) -> Result<Self, String> {
        let path = state_path(cluster);
        let raw = std::fs::read_to_string(&path).map_err(|e| {
            format!(
                "cluster '{cluster}' not found at '{}': {e} (run `matrixnet up --nodes N` first)",
                path.display()
            )
        })?;
        serde_json::from_str(&raw)
            .map_err(|e| format!("corrupted state file '{}': {e}", path.display()))
    }

    pub fn save(&self) -> Result<(), String> {
        let dir = state_dir();
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("failed to create state dir '{}': {e}", dir.display()))?;
        let path = state_path(&self.name);
        let tmp = path.with_extension("json.tmp");
        let payload = serde_json::to_string_pretty(self)
            .map_err(|e| format!("failed to serialize cluster state: {e}"))?;
        std::fs::write(&tmp, payload)
            .map_err(|e| format!("failed to write '{}': {e}", tmp.display()))?;
        std::fs::rename(&tmp, &path)
            .map_err(|e| format!("failed to publish '{}': {e}", path.display()))?;
        Ok(())
    }

    pub fn remove(cluster: &str) {
        let _ = std::fs::remove_file(state_path(cluster));
    }

    /// Resolves `"n1"` or `"1"` to the matching node.
    pub fn find_node(&self, selector: &str) -> Result<&NodeState, String> {
        if let Some(node) = self.nodes.iter().find(|n| n.id == selector) {
            return Ok(node);
        }
        if let Ok(idx) = selector.parse::<usize>()
            && let Some(node) = self.nodes.iter().find(|n| n.index == idx)
        {
            return Ok(node);
        }
        let ids: Vec<_> = self.nodes.iter().map(|n| n.id.as_str()).collect();
        Err(format!(
            "unknown node '{selector}' in cluster '{}'; available: {}",
            self.name,
            ids.join(", ")
        ))
    }

    pub fn find_node_mut(&mut self, selector: &str) -> Result<&mut NodeState, String> {
        let id = self.find_node(selector)?.id.clone();
        Ok(self.nodes.iter_mut().find(|n| n.id == id).unwrap())
    }
}
