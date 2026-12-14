//! `ToolPlugin` implementation for the BlitzkriegBot Strategy Mining Engine.

use crate::corpus::parse_corpus;
use crate::genome::{GenealogyLedger, seed_genomes};
use crate::pipeline::{MiningConfig, run_mining_cycle};
use crate::screener::select_diverse_candidates;
use crate::stone_verifier::AcceptanceGate;
use blitzkrieg_bk_contract::{
    BoxFuture, ToolActionSpec, ToolCapability, ToolCategory, ToolContext, ToolHealth,
    ToolInvokeRequest, ToolInvokeResponse, ToolPlugin,
};
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;

/// Strategy Mining Engine packaged as a canonical [`ToolPlugin`].
#[derive(Debug, Default, Clone)]
pub struct StrategyMinerToolPlugin;

impl StrategyMinerToolPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl ToolPlugin for StrategyMinerToolPlugin {
    fn name(&self) -> &str {
        "strategy_miner"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn category(&self) -> ToolCategory {
        ToolCategory::StrategyMining
    }

    fn summary(&self) -> &str {
        "Autonomous regime-aware strategy mining, Stone +EV backtest verification, and Shadow Evolution / Smart Trading IPC closed-loop plugin."
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![
            ToolCapability::OneShot,
            ToolCapability::BackgroundDaemon,
            ToolCapability::KernelIpcClosedLoop,
            ToolCapability::ReadsArchive,
            ToolCapability::WritesStrategies,
        ]
    }

    fn actions(&self) -> Vec<ToolActionSpec> {
        vec![
            ToolActionSpec {
                name: "status".to_string(),
                summary: "Read persistent champion genealogy and latest mining cycle stats."
                    .to_string(),
                mutating: false,
                params_hint: json!({}),
            },
            ToolActionSpec {
                name: "seeds".to_string(),
                summary: "List built-in 8-regime seed strategy genomes.".to_string(),
                mutating: false,
                params_hint: json!({}),
            },
            ToolActionSpec {
                name: "screen".to_string(),
                summary: "Run fast empirical pre-screening over a single-family JSONL corpus."
                    .to_string(),
                mutating: false,
                params_hint: json!({
                    "corpusPath": "string",
                    "roundSec": 300,
                    "minTrades": 2,
                    "maxCandidates": 24
                }),
            },
            ToolActionSpec {
                name: "mine".to_string(),
                summary: "Execute one full mining, Lua emission, Stone +EV verification, and optional IPC hot-reload cycle.".to_string(),
                mutating: true,
                params_hint: json!({
                    "corpusPath": "string?",
                    "archiveDir": "string?",
                    "maxCandidates": 24,
                    "minTrades": 3,
                    "minEv": 0.01,
                    "minPf": 1.1,
                    "autoEnable": false,
                    "enableShadowEvolution": false,
                    "skipStoneVerify": false
                }),
            },
        ]
    }

    fn health_check<'a>(&'a self, ctx: &'a ToolContext) -> BoxFuture<'a, ToolHealth> {
        Box::pin(async move {
            let lua_dir = ctx.workspace_root.join("user_layer/strategies_lua");
            let healthy = lua_dir.exists() || ctx.dry_run;
            ToolHealth {
                healthy,
                detail: if healthy {
                    "strategy_miner tool plugin ready".to_string()
                } else {
                    format!("lua strategy dir not found: {}", lua_dir.display())
                },
                checked_at_ms: blitzkrieg_bk_contract::net::now_ms(),
            }
        })
    }

    fn invoke<'a>(
        &'a self,
        ctx: &'a ToolContext,
        req: ToolInvokeRequest,
    ) -> BoxFuture<'a, Result<ToolInvokeResponse, String>> {
        Box::pin(async move {
            match req.action.as_str() {
                "seeds" => {
                    let seeds = seed_genomes();
                    let count = seeds.len();
                    Ok(ToolInvokeResponse {
                        ok: true,
                        action: req.action,
                        summary: format!("{count} seed genomes across 8 regimes"),
                        data: serde_json::to_value(&seeds).map_err(|e| e.to_string())?,
                        artifacts: Vec::new(),
                    })
                }
                "status" => {
                    let gpath = ctx.state_dir.join("genealogy.json");
                    let ledger: GenealogyLedger = fs::read_to_string(&gpath)
                        .ok()
                        .and_then(|s| serde_json::from_str(&s).ok())
                        .unwrap_or_default();
                    Ok(ToolInvokeResponse {
                        ok: true,
                        action: req.action,
                        summary: format!(
                            "cycles={}, champions={}",
                            ledger.total_cycles,
                            ledger.champions.len()
                        ),
                        data: serde_json::to_value(&ledger).map_err(|e| e.to_string())?,
                        artifacts: Vec::new(),
                    })
                }
                "screen" => {
                    let corpus = req
                        .params
                        .get("corpusPath")
                        .and_then(Value::as_str)
                        .map(PathBuf::from)
                        .ok_or_else(|| "screen requires `corpusPath`".to_string())?;
                    let round_sec = req
                        .params
                        .get("roundSec")
                        .and_then(Value::as_i64)
                        .unwrap_or(300);
                    let min_trades = req
                        .params
                        .get("minTrades")
                        .and_then(Value::as_u64)
                        .unwrap_or(2) as usize;
                    let max_candidates = req
                        .params
                        .get("maxCandidates")
                        .and_then(Value::as_u64)
                        .unwrap_or(24) as usize;
                    let parsed = parse_corpus(&corpus, round_sec)
                        .map_err(|e| format!("parse_corpus: {e}"))?;
                    let seeds = seed_genomes();
                    let picked = select_diverse_candidates(
                        &seeds,
                        &parsed,
                        min_trades,
                        0.0,
                        4,
                        max_candidates,
                    );
                    let metrics: Vec<_> = picked.into_iter().map(|(_, m)| m).collect();
                    Ok(ToolInvokeResponse {
                        ok: true,
                        action: req.action,
                        summary: format!("screened {} +EV candidates", metrics.len()),
                        data: json!({
                            "corpusProfile": parsed.profile,
                            "candidates": metrics,
                        }),
                        artifacts: Vec::new(),
                    })
                }
                "mine" => {
                    let p = &req.params;
                    let cfg = MiningConfig {
                        corpus_path: p
                            .get("corpusPath")
                            .and_then(Value::as_str)
                            .map(PathBuf::from),
                        archive_dir: p
                            .get("archiveDir")
                            .and_then(Value::as_str)
                            .map(PathBuf::from)
                            .or_else(|| Some(ctx.workspace_root.join("data/archive"))),
                        lua_strategy_dir: p
                            .get("luaStrategyDir")
                            .and_then(Value::as_str)
                            .map(PathBuf::from)
                            .unwrap_or_else(|| {
                                ctx.workspace_root.join("user_layer/strategies_lua")
                            }),
                        blitzkrieg_bin: p
                            .get("blitzkriegBin")
                            .and_then(Value::as_str)
                            .map(PathBuf::from)
                            .unwrap_or_else(|| {
                                ctx.workspace_root.join("target/release/blitzkrieg-core")
                            }),
                        kernel_socket: ctx.kernel_socket.clone(),
                        state_dir: ctx.state_dir.clone(),
                        round_sec: p.get("roundSec").and_then(Value::as_i64).unwrap_or(300),
                        stone_tick_ms: p.get("stoneTickMs").and_then(Value::as_u64).unwrap_or(1000),
                        stone_batch_size: p
                            .get("stoneBatchSize")
                            .and_then(Value::as_u64)
                            .unwrap_or(4) as usize,
                        max_candidates: p.get("maxCandidates").and_then(Value::as_u64).unwrap_or(24)
                            as usize,
                        max_per_regime: p.get("maxPerRegime").and_then(Value::as_u64).unwrap_or(4)
                            as usize,
                        mutations_per_champion: p
                            .get("mutations")
                            .and_then(Value::as_u64)
                            .unwrap_or(2) as usize,
                        gate: AcceptanceGate {
                            min_trades: p.get("minTrades").and_then(Value::as_u64).unwrap_or(30)
                                as usize,
                            min_net_pnl_usd: p
                                .get("minNetPnl")
                                .and_then(Value::as_f64)
                                .unwrap_or(0.01),
                            min_ev_per_trade_usd: p
                                .get("minEv")
                                .and_then(Value::as_f64)
                                .unwrap_or(0.005),
                            min_profit_factor: p
                                .get("minPf")
                                .and_then(Value::as_f64)
                                .unwrap_or(1.05),
                            max_drawdown_usd: p
                                .get("maxDd")
                                .and_then(Value::as_f64)
                                .unwrap_or(50.0),
                            min_t_stat: p.get("minTStat").and_then(Value::as_f64).unwrap_or(1.96),
                            fdr_q: p.get("fdrQ").and_then(Value::as_f64).unwrap_or(0.05),
                            min_dsr: p.get("minDsr").and_then(Value::as_f64).unwrap_or(0.95),
                            max_oos_corr: p
                                .get("maxOosCorr")
                                .and_then(Value::as_f64)
                                .unwrap_or(0.75),
                            max_condition_overlap: p
                                .get("maxConditionOverlap")
                                .and_then(Value::as_f64)
                                .unwrap_or(0.85),
                        },
                        auto_enable_in_kernel: p
                            .get("autoEnable")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        enable_shadow_evolution: p
                            .get("enableShadowEvolution")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        skip_stone_verify: p
                            .get("skipStoneVerify")
                            .and_then(Value::as_bool)
                            .unwrap_or(ctx.dry_run),
                        loop_interval_sec: None,
                        min_taker_slippage_px: p
                            .get("minTakerSlippagePx")
                            .and_then(Value::as_f64)
                            .unwrap_or(0.0),
                        min_maker_adverse_cost_px: p
                            .get("minMakerAdverseCostPx")
                            .and_then(Value::as_f64)
                            .unwrap_or(0.0),
                        min_active_strategies: p
                            .get("minActiveStrategies")
                            .and_then(Value::as_u64)
                            .unwrap_or(0) as usize,
                    };
                    let report = run_mining_cycle(&cfg)
                        .await
                        .map_err(|e| format!("mining cycle failed: {e}"))?;
                    let artifacts = report.promoted_winners.clone();
                    Ok(ToolInvokeResponse {
                        ok: true,
                        action: req.action,
                        summary: format!(
                            "cycle {} promoted {} +EV strategies (pruned {})",
                            report.cycle_seq,
                            report.promoted_winners.len(),
                            report.pruned_candidates.len()
                        ),
                        data: serde_json::to_value(&report).map_err(|e| e.to_string())?,
                        artifacts,
                    })
                }
                other => Err(format!("unsupported strategy_miner action `{other}`")),
            }
        })
    }
}
