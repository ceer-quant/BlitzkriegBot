//! End-to-end closed-loop Strategy Mining Engine orchestrator.
//!
//! Coordinates:
//!   1. Corpus ingestion / cleaning & regime profiling
//!   2. Optional live kernel telemetry via IPC (Shadow Engine / Shadow Evolution / Smart Trading)
//!   3. Evolutionary genome synthesis (seed library + mutated champions targeting regime gaps)
//!   4. Millisecond empirical pre-screening
//!   5. Compliant Lua package emission + SHA-256 signing + Blueprint v2
//!   6. Authoritative Stone backtest verification & strict `+EV` pruning
//!   7. Closed-loop IPC hot-reload & Shadow Evolution / Smart Trading registration
//!   8. Persistent genealogy ledger & cycle report output

use crate::corpus::{CorpusProfile, build_clean_corpus, parse_corpus};
use crate::emitter::{emit_strategy_package, load_decimal_lib};
use crate::genome::{
    ChampionRecord, DeterministicRng, GenealogyLedger, MarketRegime, StrategyGenome, mutate_genome,
    seed_genomes,
};
use crate::ipc_bridge::{KernelIpcClient, LiveKernelTelemetry, RegistrationOutcome};
use crate::screener::{
    ExecutionFrictionCalibration, ScreenMetrics, select_diverse_candidates_with_friction,
};
use crate::stone_verifier::{
    AcceptanceGate, StoneMetrics, StoneVerifyJob, apply_execution_friction_calibration,
    apply_multiple_testing_correction, deduplicate_correlated_winners, prune_failed_candidates,
    verify_candidates_with_stone,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Configuration for a Strategy Mining Engine run or continuous self-iterating daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MiningConfig {
    /// Pre-cleaned single-family corpus JSONL path (optional if `archive_dir` is given).
    pub corpus_path: Option<PathBuf>,
    /// Raw archive directory (`data/archive`) to filter into a clean corpus.
    pub archive_dir: Option<PathBuf>,
    /// Target `user_layer/strategies_lua` output directory for verified `+EV` packages.
    pub lua_strategy_dir: PathBuf,
    /// Path to the `blitzkrieg-core` binary for authoritative Stone verification.
    pub blitzkrieg_bin: PathBuf,
    /// Optional running kernel Unix socket for closed-loop IPC hot-reload & Shadow Evolution.
    pub kernel_socket: Option<PathBuf>,
    /// Directory for mining cycle reports, clean corpora, and genealogy ledger.
    pub state_dir: PathBuf,
    /// Round cadence in seconds (300 for 5m markets, 900 for 15m markets).
    pub round_sec: i64,
    /// Stone backtest tick interval in ms (default 1000).
    pub stone_tick_ms: u64,
    /// Strategies per parallel Stone batch.
    pub stone_batch_size: usize,
    /// Maximum candidates to send to Stone verification per cycle.
    pub max_candidates: usize,
    /// Max candidates per regime to guarantee multi-regime diversity.
    pub max_per_regime: usize,
    /// Number of evolutionary children mutated per existing champion each cycle.
    pub mutations_per_champion: usize,
    /// Strict `+EV` acceptance gate for Stone verification.
    pub gate: AcceptanceGate,
    /// Opt-in: automatically enable newly verified `+EV` strategies in live/smart-trading.
    pub auto_enable_in_kernel: bool,
    /// Opt-in: automatically activate Shadow Evolution auto-evolve on verified winners.
    pub enable_shadow_evolution: bool,
    /// Skip Stone subprocess verification (dry-run / unit-test mode only).
    pub skip_stone_verify: bool,
    /// Optional loop interval in seconds (`None` = single cycle).
    pub loop_interval_sec: Option<u64>,
    /// Optional conservative floor (price units/share) for Taker slippage calibration.
    #[serde(default)]
    pub min_taker_slippage_px: f64,
    /// Optional conservative floor (price units/share) for 5s Maker adverse markout calibration.
    #[serde(default)]
    pub min_maker_adverse_cost_px: f64,
}

/// Complete audit report emitted at the end of every mining & evolution cycle.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MiningCycleReport {
    pub cycle_seq: u64,
    pub timestamp_ms: i64,
    pub corpus_profile: CorpusProfile,
    pub live_telemetry: Option<LiveKernelTelemetry>,
    /// Live/shadow-calibrated Taker slippage & 5s Maker adverse-selection markout applied this cycle.
    #[serde(default)]
    pub execution_friction: Option<ExecutionFrictionCalibration>,
    pub genomes_evaluated: usize,
    /// Cumulative strategy hypotheses evaluated across all cycles (multiple-testing `M`).
    #[serde(default)]
    pub cumulative_trials: usize,
    /// Chronological rolling OOS round-index window `(start_round, end_round)` verified this cycle.
    #[serde(default)]
    pub oos_fold_rounds: Option<(usize, usize)>,
    pub pre_screened: Vec<ScreenMetrics>,
    pub stone_verified: Vec<StoneMetrics>,
    pub promoted_winners: Vec<String>,
    pub pruned_candidates: Vec<String>,
    pub ipc_registration: Option<RegistrationOutcome>,
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn load_genealogy(path: &PathBuf) -> GenealogyLedger {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_genealogy(path: &PathBuf, ledger: &GenealogyLedger) -> Result<()> {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p)?;
    }
    fs::write(path, format!("{}\n", serde_json::to_string_pretty(ledger)?))?;
    Ok(())
}

fn resolve_corpus_path(cfg: &MiningConfig) -> Result<PathBuf> {
    if let Some(p) = &cfg.corpus_path
        && p.exists()
    {
        return Ok(p.clone());
    }
    if let Some(adir) = &cfg.archive_dir {
        let mut files: Vec<PathBuf> = fs::read_dir(adir)
            .with_context(|| format!("read archive dir {}", adir.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with("events") && n.ends_with(".jsonl"))
                    .unwrap_or(false)
            })
            .collect();
        files.sort();
        if files.is_empty() {
            anyhow::bail!("no events*.jsonl files found in {}", adir.display());
        }
        let clean_path = cfg
            .state_dir
            .join(format!("clean_poly_{}s_top10.jsonl", cfg.round_sec));
        build_clean_corpus(&files, &clean_path, cfg.round_sec, 10)?;
        return Ok(clean_path);
    }
    anyhow::bail!("either --corpus or --archive-dir must be provided")
}

/// Chronologically partition a JSONL corpus into 70% Train (pre-screening) and
/// 30% Out-Of-Sample holdout (authoritative Stone verification) along round
/// boundaries so mined candidates are never validated on the same rounds they
/// were selected on. Returns `Ok(false)` when fewer than 4 rounds exist.
pub fn split_corpus_train_oos(
    corpus_path: &Path,
    train_out: &Path,
    oos_out: &Path,
) -> Result<bool> {
    let f = File::open(corpus_path)
        .with_context(|| format!("open corpus for OOS split {}", corpus_path.display()))?;
    let lines: Vec<String> = BufReader::new(f)
        .lines()
        .map_while(Result::ok)
        .filter(|l| !l.trim().is_empty())
        .collect();
    let round_indices: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter_map(|(idx, line)| {
            let v: serde_json::Value = serde_json::from_str(line).ok()?;
            (v.get("k").and_then(|k| k.as_str()) == Some("round")).then_some(idx)
        })
        .collect();
    if round_indices.len() < 4 {
        return Ok(false);
    }
    let split_round = ((round_indices.len() * 70) / 100)
        .max(2)
        .min(round_indices.len() - 1);
    let split_line = round_indices[split_round];
    if let Some(p) = train_out.parent() {
        fs::create_dir_all(p)?;
    }
    if let Some(p) = oos_out.parent() {
        fs::create_dir_all(p)?;
    }
    let mut train_w = BufWriter::new(File::create(train_out)?);
    let mut oos_w = BufWriter::new(File::create(oos_out)?);
    for (idx, line) in lines.iter().enumerate() {
        if idx < split_line {
            writeln!(train_w, "{line}")?;
        } else {
            writeln!(oos_w, "{line}")?;
        }
    }
    train_w.flush()?;
    oos_w.flush()?;
    Ok(true)
}

/// Chronological expanding-train / rolling-forward OOS fold splitter across multi-round
/// mining cycles (`cycle_seq = 1, 2, 3, ...`) so repeated evolutionary cycles never
/// validate over the exact same frozen 30% OOS slice.
///
/// When at least 6 rounds exist, advances monotonically through 3 disjoint
/// chronological OOS folds without wrapping back onto previously trained
/// history, and purges 1 boundary round between Train and OOS to prevent
/// rolling-feature leakage across adjacent rounds:
/// - Fold 0 (`cycle == 1`): Train `[0%, 40%)` (purged), OOS `[40%, 60%)`
/// - Fold 1 (`cycle == 2`): Train `[0%, 60%)` (purged), OOS `[60%, 80%)`
/// - Fold 2 (`cycle >= 3`): Train `[0%, 80%)` (purged), OOS `[80%, 100%)`
///
/// Monotonic clamping (`.min(2)` instead of `% 3`) prevents cycle 4+ from
/// re-evaluating already-trained `[40%, 60%)` folds as pseudo-OOS.
/// Falls back to a 70/30 chronological split when `4 <= rounds < 6`.
pub fn split_corpus_rolling_oos(
    corpus_path: &Path,
    train_out: &Path,
    oos_out: &Path,
    cycle_seq: u64,
) -> Result<Option<(usize, usize)>> {
    let f = File::open(corpus_path).with_context(|| {
        format!(
            "open corpus for rolling OOS split {}",
            corpus_path.display()
        )
    })?;
    let lines: Vec<String> = BufReader::new(f)
        .lines()
        .map_while(Result::ok)
        .filter(|l| !l.trim().is_empty())
        .collect();
    let round_indices: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter_map(|(idx, line)| {
            let v: serde_json::Value = serde_json::from_str(line).ok()?;
            (v.get("k").and_then(|k| k.as_str()) == Some("round")).then_some(idx)
        })
        .collect();
    let n_rounds = round_indices.len();
    if n_rounds < 4 {
        return Ok(None);
    }

    let (oos_start_round, oos_end_round) = if n_rounds >= 6 {
        let fold = cycle_seq.saturating_sub(1).min(2) as usize;
        let (start_pct, end_pct) = match fold {
            0 => (40usize, 60usize),
            1 => (60usize, 80usize),
            _ => (80usize, 100usize),
        };
        let s = ((n_rounds * start_pct) / 100).max(2).min(n_rounds - 1);
        let e = if end_pct >= 100 {
            n_rounds
        } else {
            ((n_rounds * end_pct) / 100).max(s + 1).min(n_rounds)
        };
        (s, e)
    } else {
        let s = ((n_rounds * 70) / 100).max(2).min(n_rounds - 1);
        (s, n_rounds)
    };

    // Purge 1 boundary round immediately before OOS start when sufficient
    // training rounds remain so overlapping rolling windows cannot leak.
    let train_end_round = if oos_start_round >= 3 {
        oos_start_round - 1
    } else {
        oos_start_round
    };
    let train_end_line = round_indices[train_end_round];
    let oos_start_line = round_indices[oos_start_round];
    let oos_end_line = if oos_end_round < n_rounds {
        round_indices[oos_end_round]
    } else {
        lines.len()
    };

    if let Some(p) = train_out.parent() {
        fs::create_dir_all(p)?;
    }
    if let Some(p) = oos_out.parent() {
        fs::create_dir_all(p)?;
    }
    let mut train_w = BufWriter::new(File::create(train_out)?);
    let mut oos_w = BufWriter::new(File::create(oos_out)?);
    for (idx, line) in lines.iter().enumerate() {
        if idx < train_end_line {
            writeln!(train_w, "{line}")?;
        } else if idx >= oos_start_line && idx < oos_end_line {
            writeln!(oos_w, "{line}")?;
        }
    }
    train_w.flush()?;
    oos_w.flush()?;
    Ok(Some((oos_start_round, oos_end_round)))
}

/// Execute one full self-mining, verification, and closed-loop registration cycle.
pub async fn run_mining_cycle(cfg: &MiningConfig) -> Result<MiningCycleReport> {
    fs::create_dir_all(&cfg.state_dir)?;
    let now_ms = now_epoch_ms();
    let genealogy_path = cfg.state_dir.join("genealogy.json");
    let mut genealogy = load_genealogy(&genealogy_path);
    genealogy.total_cycles += 1;
    let cycle_seq = genealogy.total_cycles;

    // 1. Live telemetry & execution-friction calibration (if kernel socket is reachable)
    let (live_telemetry, live_friction) = if let Some(sock) = &cfg.kernel_socket {
        let mut client = KernelIpcClient::new(sock);
        let telemetry = client.fetch_telemetry().await.ok();
        let friction = client
            .call("quant.telemetry", serde_json::json!({}))
            .await
            .ok()
            .map(|v| ExecutionFrictionCalibration::from_quant_telemetry_json(&v))
            .unwrap_or_default();
        (telemetry, friction)
    } else {
        (None, ExecutionFrictionCalibration::default())
    };
    let execution_friction =
        live_friction.with_floors(cfg.min_taker_slippage_px, cfg.min_maker_adverse_cost_px);

    // 2. Corpus ingestion & rolling-forward chronological Train/OOS fold split
    let corpus_path = resolve_corpus_path(cfg)?;
    let train_corpus_path = cfg.state_dir.join(format!("cycle-{cycle_seq}-train.jsonl"));
    let oos_corpus_path = cfg.state_dir.join(format!("cycle-{cycle_seq}-oos.jsonl"));
    let oos_fold_rounds = split_corpus_rolling_oos(
        &corpus_path,
        &train_corpus_path,
        &oos_corpus_path,
        cycle_seq,
    )?;
    let has_oos_split = oos_fold_rounds.is_some();
    let screen_corpus = if has_oos_split {
        &train_corpus_path
    } else {
        &corpus_path
    };
    let verify_corpus = if has_oos_split {
        &oos_corpus_path
    } else {
        &corpus_path
    };
    let parsed = parse_corpus(screen_corpus, cfg.round_sec)?;

    // 3. Evolutionary candidate pool: seed library + mutated champions
    let mut pool: Vec<StrategyGenome> = seed_genomes();
    let mut seen_ids: HashSet<String> = pool.iter().map(|g| g.id.clone()).collect();
    let mut rng = DeterministicRng::new((now_ms as u64) ^ (cycle_seq * 0x9E37_79B9));

    for champ in genealogy.champions.values() {
        for m_idx in 0..cfg.mutations_per_champion {
            let child = mutate_genome(&champ.genome, m_idx, &mut rng);
            if seen_ids.insert(child.id.clone()) {
                pool.push(child);
            }
        }
    }
    // Also mutate top seeds across regimes on cycle 1 to broaden search
    if genealogy.champions.is_empty() {
        let base_seeds = pool.clone();
        for regime in MarketRegime::ALL {
            if let Some(parent) = base_seeds.iter().find(|g| g.regime == regime) {
                let child = mutate_genome(parent, 1, &mut rng);
                if seen_ids.insert(child.id.clone()) {
                    pool.push(child);
                }
            }
        }
    }

    // 4. Fast empirical pre-screening
    let genomes_evaluated = pool.len();
    genealogy.cumulative_trials = genealogy
        .cumulative_trials
        .saturating_add(genomes_evaluated);
    let cumulative_trials = genealogy.cumulative_trials;
    let screened = select_diverse_candidates_with_friction(
        &pool,
        &parsed,
        cfg.gate.min_trades.min(2),
        0.0,
        cfg.max_per_regime,
        cfg.max_candidates,
        &execution_friction,
    );
    let pre_screened: Vec<ScreenMetrics> = screened.iter().map(|(_, m)| m.clone()).collect();

    // 5. Emit compliant signed Lua packages for all pre-screened candidates
    let decimal_lib = load_decimal_lib(&cfg.lua_strategy_dir);
    let mut candidate_names = Vec::with_capacity(screened.len());
    let mut genome_by_name = std::collections::HashMap::new();
    for (g, m) in &screened {
        emit_strategy_package(g, &cfg.lua_strategy_dir, &decimal_lib, Some(m), now_ms)?;
        candidate_names.push(g.id.clone());
        genome_by_name.insert(g.id.clone(), g.clone());
    }

    // 6. Authoritative Stone backtest verification, multiple-testing correction & strict +EV pruning
    let (stone_verified, pruned_candidates) = if cfg.skip_stone_verify || candidate_names.is_empty()
    {
        (Vec::new(), Vec::new())
    } else {
        let batch_report_dir = cfg.state_dir.join(format!("cycle-{cycle_seq}-stone"));
        let mut metrics = verify_candidates_with_stone(&StoneVerifyJob {
            blitzkrieg_bin: &cfg.blitzkrieg_bin,
            corpus_path: verify_corpus,
            lua_strategy_dir: &cfg.lua_strategy_dir,
            candidate_names: &candidate_names,
            round_sec: cfg.round_sec,
            tick_ms: cfg.stone_tick_ms,
            batch_size: cfg.stone_batch_size,
            report_dir: &batch_report_dir,
            gate: &cfg.gate,
        })
        .await?;
        let mode_by_strategy: std::collections::HashMap<String, crate::genome::ExecutionMode> =
            genome_by_name
                .iter()
                .map(|(k, g)| (k.clone(), g.execution_mode))
                .collect();
        apply_execution_friction_calibration(
            &mut metrics,
            &mode_by_strategy,
            &execution_friction,
            &cfg.gate,
        );
        apply_multiple_testing_correction(&mut metrics, cumulative_trials, &cfg.gate);
        deduplicate_correlated_winners(&mut metrics, &cfg.gate);
        let pruned = prune_failed_candidates(&cfg.lua_strategy_dir, &metrics)?;
        (metrics, pruned)
    };

    let promoted_winners: Vec<String> = if cfg.skip_stone_verify {
        candidate_names.clone()
    } else {
        stone_verified
            .iter()
            .filter(|m| m.passed_gate)
            .map(|m| m.strategy.clone())
            .collect()
    };

    // Update persistent genealogy ledger with verified champions
    for m in &stone_verified {
        if m.passed_gate
            && let Some(g) = genome_by_name.get(&m.strategy)
        {
            genealogy.champions.insert(
                m.strategy.clone(),
                ChampionRecord {
                    genome: g.clone(),
                    stone_trades: m.closed_trades,
                    stone_wins: m.wins,
                    stone_net_pnl_usd: m.net_pnl_usd,
                    stone_ev_usd: m.ev_per_trade_usd,
                    stone_profit_factor: m.profit_factor,
                    stone_max_dd_usd: m.max_drawdown_usd,
                    promoted_at_ms: now_ms,
                },
            );
        }
    }
    genealogy.last_cycle_ts_ms = now_ms;
    save_genealogy(&genealogy_path, &genealogy)?;

    // 7. Closed-loop IPC registration (hot-reload + Shadow Evolution + Smart Trading)
    let ipc_registration = if let Some(sock) = &cfg.kernel_socket {
        if !promoted_winners.is_empty() {
            let mut client = KernelIpcClient::new(sock);
            client
                .register_verified_strategies(
                    &promoted_winners,
                    cfg.auto_enable_in_kernel,
                    cfg.enable_shadow_evolution,
                )
                .await
                .ok()
        } else {
            None
        }
    } else {
        None
    };

    // 8. Persist structured cycle report
    let report = MiningCycleReport {
        cycle_seq,
        timestamp_ms: now_ms,
        corpus_profile: parsed.profile,
        live_telemetry,
        execution_friction: execution_friction.is_active().then_some(execution_friction),
        genomes_evaluated,
        cumulative_trials,
        oos_fold_rounds,
        pre_screened,
        stone_verified,
        promoted_winners,
        pruned_candidates,
        ipc_registration,
    };
    let report_path = cfg
        .state_dir
        .join(format!("cycle-{cycle_seq}-{now_ms}.json"));
    fs::write(
        &report_path,
        format!("{}\n", serde_json::to_string_pretty(&report)?),
    )?;

    Ok(report)
}

/// Run the Strategy Mining Engine continuously on a timer (self-iterating daemon mode).
pub async fn run_mining_loop(cfg: &MiningConfig) -> Result<()> {
    let interval = cfg.loop_interval_sec.unwrap_or(0);
    loop {
        match run_mining_cycle(cfg).await {
            Ok(rep) => {
                tracing::info!(
                    cycle = rep.cycle_seq,
                    evaluated = rep.genomes_evaluated,
                    winners = rep.promoted_winners.len(),
                    pruned = rep.pruned_candidates.len(),
                    "strategy mining cycle completed"
                );
            }
            Err(e) => {
                tracing::error!(error = %e, "strategy mining cycle failed");
                if interval == 0 {
                    return Err(e);
                }
            }
        }
        if interval == 0 {
            break;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(interval)) => {}
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("strategy miner received shutdown signal");
                break;
            }
        }
    }
    Ok(())
}
