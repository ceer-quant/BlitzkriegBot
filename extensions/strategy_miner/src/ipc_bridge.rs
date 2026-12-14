//! Closed-loop Unix-domain-socket JSON-RPC 2.0 client bridging the Strategy Mining
//! Engine with a live `blitzkrieg-core` instance (Shadow Engine, Shadow Evolution,
//! and Smart Execution / Smart Trading).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

/// Live telemetry snapshot pulled from `blitzkrieg-core` before a mining cycle.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LiveKernelTelemetry {
    pub active_strategies: Vec<String>,
    pub shadow_evolution_enabled: bool,
    pub shadow_auto_evolve: bool,
    pub shadow_pending_proposals: usize,
    pub execution_policies: usize,
}

/// Outcome of registering newly verified `+EV` strategies into the live kernel.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RegistrationOutcome {
    pub packages_reloaded: bool,
    pub enabled_strategies: Vec<String>,
    #[serde(default)]
    pub retired_skipped: Vec<String>,
    pub shadow_evolution_activated: bool,
    pub notes: Vec<String>,
}

/// Minimal JSON-RPC 2.0 client over `blitzkrieg-core`'s Unix socket.
pub struct KernelIpcClient {
    socket_path: std::path::PathBuf,
    next_id: u64,
}

impl KernelIpcClient {
    pub fn new(socket_path: &Path) -> Self {
        Self {
            socket_path: socket_path.to_path_buf(),
            next_id: 1,
        }
    }

    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let mut stream = UnixStream::connect(&self.socket_path)
            .await
            .with_context(|| format!("connect kernel IPC socket {}", self.socket_path.display()))?;
        let id = self.next_id;
        self.next_id += 1;

        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut line = serde_json::to_string(&req)?;
        line.push('\n');
        stream.write_all(line.as_bytes()).await?;
        stream.flush().await?;

        let mut reader = BufReader::new(stream);
        let mut resp_line = String::new();
        reader.read_line(&mut resp_line).await?;
        if resp_line.trim().is_empty() {
            anyhow::bail!("empty JSON-RPC response from kernel for {method}");
        }
        let resp: Value = serde_json::from_str(&resp_line)?;
        if let Some(err) = resp.get("error") {
            anyhow::bail!("kernel IPC error for {method}: {err}");
        }
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Inspect live strategies, Shadow Evolution status, and Smart Execution policies.
    pub async fn fetch_telemetry(&mut self) -> Result<LiveKernelTelemetry> {
        let mut t = LiveKernelTelemetry::default();

        if let Ok(v) = self.call("strategy.list", json!({})).await
            && let Some(arr) = v.get("strategies").and_then(|x| x.as_array())
        {
            for item in arr {
                if item
                    .get("enabled")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false)
                    && let Some(name) = item.get("name").and_then(|x| x.as_str())
                {
                    t.active_strategies.push(name.to_string());
                }
            }
        }

        if let Ok(v) = self.call("shadow_evolution.status", json!({})).await {
            t.shadow_evolution_enabled =
                v.get("enabled").and_then(|x| x.as_bool()).unwrap_or(false);
            t.shadow_auto_evolve = v
                .get("autoEvolve")
                .and_then(|x| x.as_bool())
                .unwrap_or(false);
            t.shadow_pending_proposals = v
                .get("pendingProposals")
                .and_then(|x| x.as_u64())
                .unwrap_or(0) as usize;
        }

        if let Ok(v) = self.call("execution_policy.list", json!({})).await
            && let Some(arr) = v.get("policies").and_then(|x| x.as_array())
        {
            t.execution_policies = arr.len();
        }

        Ok(t)
    }

    /// Hot-reload newly mined Lua packages and optionally activate them in Smart Trading
    /// and Shadow Evolution for continuous closed-loop self-iteration.
    pub async fn register_verified_strategies(
        &mut self,
        winners: &[String],
        auto_enable: bool,
        enable_shadow_evolution: bool,
    ) -> Result<RegistrationOutcome> {
        let mut out = RegistrationOutcome::default();

        // 1. Hot-reload Lua packages from disk into the running kernel
        self.call("strategy.packages.reload", json!({})).await?;
        out.packages_reloaded = true;
        out.notes
            .push("Reloaded Lua strategy packages via strategy.packages.reload".to_string());

        // 2. Opt-in auto-enable for Smart Trading / live dispatch (enters Probation on core;
        // strategies retired in the lifecycle graveyard are skipped fail-closed).
        if auto_enable {
            for name in winners {
                match self
                    .call("strategy.enable", json!({ "name": name, "enabled": true }))
                    .await
                {
                    Ok(_) => out.enabled_strategies.push(name.clone()),
                    Err(e) => {
                        let msg = e.to_string();
                        if msg.contains("lifecycle_strategy_retired") {
                            out.retired_skipped.push(name.clone());
                        }
                        out.notes.push(format!("enable {name} skipped: {msg}"));
                    }
                }
            }
        }

        // 3. Opt-in Shadow Evolution activation so newly registered tunables self-evolve
        if enable_shadow_evolution {
            let _ = self.call("shadow_evolution.enable", json!({})).await;
            let _ = self
                .call("shadow_evolution.set_auto", json!({ "enabled": true }))
                .await;
            out.shadow_evolution_activated = true;
            out.notes
                .push("Enabled Shadow Evolution auto-evolve loop".to_string());
        }

        Ok(out)
    }
}
