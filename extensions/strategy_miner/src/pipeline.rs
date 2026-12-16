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
    ExecutionFrictionCalibration, ScreenMetrics, select_diverse_candidates_with_regime_gaps,
};
use crate::stone_verifier::{
    AcceptanceGate, StoneMetrics, StoneVerifyJob, apply_execution_friction_calibration,
    apply_multiple_testing_correction, deduplicate_correlated_winners, prune_failed_candidates,
    verify_candidates_with_stone,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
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
    /// Optional live active strategy floor below which the daemon accelerates self-healing cycles.
    #[serde(default)]
    pub min_active_strategies: usize,
}

/// Live strategy lifecycle, market-regime, kernel-health & live-correlation snapshot
/// pulled from `blitzkrieg-core` (`quant.telemetry`) to close the Strategy Graveyard,
/// live-promotion, regime-gap, crowding-admission, and circuit-breaker feedback loops.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LiveLifecycleFeedback {
    #[serde(default)]
    pub active: Vec<String>,
    #[serde(default)]
    pub probation: Vec<String>,
    #[serde(default)]
    pub retired: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub market_regime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub market_pattern: Option<String>,
    #[serde(default)]
    pub kernel_killed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub correlated_pairs: Vec<(String, String, f64)>,
}

impl LiveLifecycleFeedback {
    pub fn from_quant_telemetry_json(v: &serde_json::Value) -> Self {
        let parse_list = |key: &str| -> Vec<String> {
            let mut out: Vec<String> = v
                .get(key)
                .and_then(|x| x.as_array())
                .into_iter()
                .flatten()
                .filter_map(|item| item.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .collect();
            out.sort();
            out.dedup();
            out
        };
        let parse_opt_str = |key: &str| -> Option<String> {
            v.get(key)
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_ascii_lowercase)
        };
        let mut correlated_pairs: Vec<(String, String, f64)> = v
            .get("correlatedStrategyPairs")
            .and_then(|x| x.as_array())
            .into_iter()
            .flatten()
            .filter_map(|item| {
                let a = item.get("strategyA")?.as_str()?.trim();
                let b = item.get("strategyB")?.as_str()?.trim();
                let r = item.get("pearsonR")?.as_f64()?;
                if a.is_empty() || b.is_empty() || !r.is_finite() {
                    return None;
                }
                Some((a.to_string(), b.to_string(), r))
            })
            .collect();
        correlated_pairs.sort_by(|x, y| x.0.cmp(&y.0).then_with(|| x.1.cmp(&y.1)));
        Self {
            active: parse_list("lifecycleActive"),
            probation: parse_list("lifecycleProbation"),
            retired: parse_list("lifecycleRetired"),
            market_regime: parse_opt_str("marketRegime"),
            market_pattern: parse_opt_str("marketPattern"),
            kernel_killed: v
                .get("kernelKilled")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
            correlated_pairs,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.active.is_empty()
            && self.probation.is_empty()
            && self.retired.is_empty()
            && self.market_regime.is_none()
            && self.market_pattern.is_none()
            && !self.kernel_killed
            && self.correlated_pairs.is_empty()
    }
}

/// Fail-closed kernel health & circuit-breaker gate:
/// withholds IPC hot-reload / live registration whenever the kernel kill-switch
/// is active or the live market regime classifier is in `"unsure"` degraded mode.
pub fn kernel_registration_block_reason(feedback: &LiveLifecycleFeedback) -> Option<String> {
    if feedback.kernel_killed {
        return Some("kernel_kill_switch_active".to_string());
    }
    if feedback.market_regime.as_deref() == Some("unsure") {
        return Some("kernel_market_regime_unsure".to_string());
    }
    None
}

/// Marginal orthogonality & live-portfolio crowding admission gate applied
/// before IPC registration:
/// - Defers a promoted candidate if it (or its evolutionary `parent_id`) has
///   live realized Pearson correlation `r > 0.70` with an already-live Active strategy.
/// - Defers a promoted candidate if its `MarketRegime` already meets or exceeds
///   `max_active_per_regime` among live Active + Probation strategies.
pub fn filter_live_portfolio_crowding(
    promoted: &[String],
    genome_by_name: &std::collections::HashMap<String, StrategyGenome>,
    genealogy: &GenealogyLedger,
    feedback: &LiveLifecycleFeedback,
    max_active_per_regime: usize,
) -> (Vec<String>, Vec<String>) {
    const LIVE_CORR_CAP: f64 = 0.70;
    let live_active: HashSet<&str> = feedback.active.iter().map(String::as_str).collect();
    let live_occupied: HashSet<&str> = feedback
        .active
        .iter()
        .chain(feedback.probation.iter())
        .map(String::as_str)
        .collect();

    let mut regime_counts: std::collections::BTreeMap<MarketRegime, usize> = Default::default();
    for live_id in &live_occupied {
        if let Some(champ) = genealogy.champions.get(*live_id) {
            *regime_counts.entry(champ.genome.regime).or_insert(0) += 1;
        }
    }

    let is_collinear_with_live_active = |id: &str| -> bool {
        feedback.correlated_pairs.iter().any(|(a, b, r)| {
            *r > LIVE_CORR_CAP
                && ((a == id && live_active.contains(b.as_str()) && b != id)
                    || (b == id && live_active.contains(a.as_str()) && a != id))
        })
    };

    let mut admitted = Vec::new();
    let mut deferred = Vec::new();
    for cand_id in promoted {
        let parent_id = genome_by_name
            .get(cand_id)
            .and_then(|g| g.parent_id.as_deref());
        let collinear = is_collinear_with_live_active(cand_id)
            || parent_id.is_some_and(is_collinear_with_live_active);
        if collinear {
            deferred.push(cand_id.clone());
            continue;
        }
        if max_active_per_regime > 0
            && let Some(genome) = genome_by_name.get(cand_id)
        {
            let already_live = live_occupied.contains(cand_id.as_str());
            let current_cnt = regime_counts.get(&genome.regime).copied().unwrap_or(0);
            if !already_live && current_cnt >= max_active_per_regime {
                deferred.push(cand_id.clone());
                continue;
            }
            if !already_live {
                *regime_counts.entry(genome.regime).or_insert(0) += 1;
            }
        }
        admitted.push(cand_id.clone());
    }
    (admitted, deferred)
}

/// Identify under-covered and live-stressed `MarketRegime`s that the next
/// evolutionary cycle should prioritize:
/// - Maps live `market_regime` (`elevated`, `panic`) and `market_pattern`
///   (`trending`, `vol_squeeze`, `chop_whipsaw`, `divergence`, `thin_book_stress`)
///   to target regimes; any live-mapped regime with `< 2` active champions is a gap.
/// - Whenever the champion ledger or live active set is non-empty, any regime in
///   `MarketRegime::ALL` with `0` active champions is also flagged as a blind spot.
pub fn compute_regime_gaps(
    genealogy: &GenealogyLedger,
    feedback: &LiveLifecycleFeedback,
) -> Vec<MarketRegime> {
    let retired_set: HashSet<&str> = genealogy.retired.iter().map(String::as_str).collect();
    let live_active_set: HashSet<&str> = feedback.active.iter().map(String::as_str).collect();
    let use_live_active = !live_active_set.is_empty();

    let mut coverage: std::collections::BTreeMap<MarketRegime, usize> = Default::default();
    for (id, rec) in &genealogy.champions {
        if retired_set.contains(id.as_str()) {
            continue;
        }
        if use_live_active && !live_active_set.contains(id.as_str()) {
            continue;
        }
        *coverage.entry(rec.genome.regime).or_insert(0) += 1;
    }

    let mut live_targets: HashSet<MarketRegime> = HashSet::new();
    if let Some(reg) = feedback.market_regime.as_deref() {
        match reg {
            "panic" => {
                live_targets.insert(MarketRegime::PanicExtremeVol);
            }
            "elevated" => {
                live_targets.insert(MarketRegime::ElevatedVolatility);
            }
            _ => {}
        }
    }
    if let Some(pat) = feedback.market_pattern.as_deref() {
        match pat {
            "trending" => {
                live_targets.insert(MarketRegime::MidRoundTrend);
                live_targets.insert(MarketRegime::CrossAssetSync);
            }
            "vol_squeeze" => {
                live_targets.insert(MarketRegime::CalmLowVol);
            }
            "chop_whipsaw" => {
                live_targets.insert(MarketRegime::OpeningMicrostructure);
                live_targets.insert(MarketRegime::UnderdogValue);
            }
            "divergence" => {
                live_targets.insert(MarketRegime::CrossAssetSync);
            }
            "thin_book_stress" => {
                live_targets.insert(MarketRegime::PanicExtremeVol);
                live_targets.insert(MarketRegime::ElevatedVolatility);
            }
            _ => {}
        }
    }

    let has_portfolio = !genealogy.champions.is_empty() || use_live_active;
    let mut gaps = Vec::new();
    for regime in MarketRegime::ALL {
        let cov = coverage.get(&regime).copied().unwrap_or(0);
        let live_under = live_targets.contains(&regime) && cov < 2;
        let structural_zero = has_portfolio && cov == 0;
        if live_under || structural_zero {
            gaps.push(regime);
        }
    }
    gaps
}

/// Synchronize live Strategy Graveyard retirements into the miner's genealogy ledger:
/// - Persists retired IDs into `genealogy.retired` (sorted & deduped)
/// - Evicts retired strategies from `genealogy.champions` so dead lineages stop mutating
/// - Removes stale `mined_*` Lua directories on disk (never touches non-`mined_*` packages)
pub fn sync_lifecycle_graveyard(
    genealogy: &mut GenealogyLedger,
    feedback: &LiveLifecycleFeedback,
    lua_strategy_dir: &Path,
) -> Vec<String> {
    let mut evicted = Vec::new();
    for strat in &feedback.retired {
        let mut touched = false;
        if !genealogy.retired.iter().any(|r| r == strat) {
            genealogy.retired.push(strat.clone());
            touched = true;
        }
        if genealogy.champions.remove(strat).is_some() {
            touched = true;
        }
        if strat.starts_with("mined_") {
            let pkg_dir = lua_strategy_dir.join(strat);
            if pkg_dir.is_dir() && fs::remove_dir_all(&pkg_dir).is_ok() {
                touched = true;
            }
        }
        if touched {
            evicted.push(strat.clone());
        }
    }
    genealogy.retired.sort();
    genealogy.retired.dedup();
    evicted.sort();
    evicted.dedup();
    evicted
}

/// Build the evolutionary candidate pool for a mining cycle:
/// - Excludes every strategy ID buried in `genealogy.retired` from both seeds and mutants
/// - Prioritizes live-promoted `Active` champions with `+1` extra mutation slot over
///   unpromoted/probation-only champions
pub fn build_evolutionary_pool(
    genealogy: &GenealogyLedger,
    live_active: &HashSet<String>,
    mutations_per_champion: usize,
    rng: &mut DeterministicRng,
) -> Vec<StrategyGenome> {
    build_evolutionary_pool_with_regime_gaps(
        genealogy,
        live_active,
        &HashSet::new(),
        mutations_per_champion,
        rng,
    )
}

/// Build the evolutionary candidate pool with live regime-gap targeting:
/// in addition to live-active champion prioritization and graveyard exclusion,
/// spawns up to 2 exploratory seed mutants per regime in `regime_gaps`.
pub fn build_evolutionary_pool_with_regime_gaps(
    genealogy: &GenealogyLedger,
    live_active: &HashSet<String>,
    regime_gaps: &HashSet<MarketRegime>,
    mutations_per_champion: usize,
    rng: &mut DeterministicRng,
) -> Vec<StrategyGenome> {
    let retired_set: HashSet<&str> = genealogy.retired.iter().map(String::as_str).collect();
    let base_seeds: Vec<StrategyGenome> = seed_genomes()
        .into_iter()
        .filter(|g| !retired_set.contains(g.id.as_str()))
        .collect();
    let mut pool: Vec<StrategyGenome> = base_seeds.clone();
    let mut seen_ids: HashSet<String> = pool.iter().map(|g| g.id.clone()).collect();

    let mut champs: Vec<(&String, &ChampionRecord)> = genealogy
        .champions
        .iter()
        .filter(|(id, _)| !retired_set.contains(id.as_str()))
        .collect();
    champs.sort_by(|(id_a, rec_a), (id_b, rec_b)| {
        let active_a = live_active.contains(*id_a);
        let active_b = live_active.contains(*id_b);
        active_b
            .cmp(&active_a)
            .then_with(|| rec_b.stone_ev_usd.total_cmp(&rec_a.stone_ev_usd))
            .then_with(|| id_a.cmp(id_b))
    });

    for (id, champ) in champs {
        let budget = if live_active.contains(id) {
            mutations_per_champion.saturating_add(1)
        } else {
            mutations_per_champion
        };
        for m_idx in 0..budget {
            let child = mutate_genome(&champ.genome, m_idx, rng);
            if !retired_set.contains(child.id.as_str()) && seen_ids.insert(child.id.clone()) {
                pool.push(child);
            }
        }
    }
    if genealogy.champions.is_empty() {
        for regime in MarketRegime::ALL {
            if let Some(parent) = base_seeds.iter().find(|g| g.regime == regime) {
                let child = mutate_genome(parent, 1, rng);
                if !retired_set.contains(child.id.as_str()) && seen_ids.insert(child.id.clone()) {
                    pool.push(child);
                }
            }
        }
    }
    for regime in MarketRegime::ALL {
        if !regime_gaps.contains(&regime) {
            continue;
        }
        for (idx, parent) in base_seeds
            .iter()
            .filter(|g| g.regime == regime)
            .take(2)
            .enumerate()
        {
            let child = mutate_genome(parent, 100 + idx, rng);
            if !retired_set.contains(child.id.as_str()) && seen_ids.insert(child.id.clone()) {
                pool.push(child);
            }
        }
    }
    pool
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
    /// Live strategy lifecycle snapshot pulled from `blitzkrieg-core` this cycle.
    #[serde(default)]
    pub lifecycle_feedback: Option<LiveLifecycleFeedback>,
    /// Graveyard strategies evicted from the champion gene pool / disk this cycle.
    #[serde(default)]
    pub graveyard_evicted: Vec<String>,
    /// Under-covered or live-stressed market regimes prioritized this cycle.
    #[serde(default)]
    pub targeted_regime_gaps: Vec<MarketRegime>,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deferred_crowded_winners: Vec<String>,
    pub pruned_candidates: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration_blocked_reason: Option<String>,
    pub ipc_registration: Option<RegistrationOutcome>,
}

/// Event-driven adaptive self-healing scheduler:
/// accelerates the next mining cycle to `(base / 4).max(30).min(base)` when
/// Strategy Graveyard evictions occurred, live active strategies dropped below
/// `min_active_strategies`, or a targeted regime gap remains unfulfilled.
/// Backs off to full `base_interval_sec` when kernel registration is blocked.
pub fn next_loop_sleep_sec(
    base_interval_sec: u64,
    report: &MiningCycleReport,
    min_active_strategies: usize,
) -> u64 {
    if base_interval_sec == 0 {
        return 0;
    }
    if report.registration_blocked_reason.is_some() {
        return base_interval_sec;
    }
    let evicted = !report.graveyard_evicted.is_empty();
    let active_shortfall = min_active_strategies > 0
        && report
            .lifecycle_feedback
            .as_ref()
            .is_some_and(|fb| fb.active.len() < min_active_strategies);
    let unfulfilled_gap =
        !report.targeted_regime_gaps.is_empty() && report.promoted_winners.is_empty();
    if evicted || active_shortfall || unfulfilled_gap {
        (base_interval_sec / 4).max(30).min(base_interval_sec)
    } else {
        base_interval_sec
    }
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

    // 1. Live telemetry, execution-friction calibration & lifecycle feedback
    let (live_telemetry, live_friction, lifecycle_feedback) = if let Some(sock) = &cfg.kernel_socket
    {
        let mut client = KernelIpcClient::new(sock);
        let telemetry = client.fetch_telemetry().await.ok();
        let quant_json = client
            .call("quant.telemetry", serde_json::json!({}))
            .await
            .ok();
        let friction = quant_json
            .as_ref()
            .map(ExecutionFrictionCalibration::from_quant_telemetry_json)
            .unwrap_or_default();
        let lifecycle = quant_json
            .as_ref()
            .map(LiveLifecycleFeedback::from_quant_telemetry_json)
            .unwrap_or_default();
        (telemetry, friction, lifecycle)
    } else {
        (
            None,
            ExecutionFrictionCalibration::default(),
            LiveLifecycleFeedback::default(),
        )
    };
    let execution_friction =
        live_friction.with_floors(cfg.min_taker_slippage_px, cfg.min_maker_adverse_cost_px);
    let graveyard_evicted =
        sync_lifecycle_graveyard(&mut genealogy, &lifecycle_feedback, &cfg.lua_strategy_dir);
    let live_active_set: HashSet<String> = lifecycle_feedback.active.iter().cloned().collect();
    let targeted_regime_gaps = compute_regime_gaps(&genealogy, &lifecycle_feedback);
    let regime_gap_set: HashSet<MarketRegime> = targeted_regime_gaps.iter().copied().collect();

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

    // 3. Evolutionary candidate pool: non-retired seeds + live-prioritized champions + gap mutants
    let mut rng = DeterministicRng::new((now_ms as u64) ^ (cycle_seq * 0x9E37_79B9));
    let pool = build_evolutionary_pool_with_regime_gaps(
        &genealogy,
        &live_active_set,
        &regime_gap_set,
        cfg.mutations_per_champion,
        &mut rng,
    );

    // 4. Fast empirical pre-screening with live regime-gap priority
    let genomes_evaluated = pool.len();
    genealogy.cumulative_trials = genealogy
        .cumulative_trials
        .saturating_add(genomes_evaluated);
    let cumulative_trials = genealogy.cumulative_trials;
    let screened = select_diverse_candidates_with_regime_gaps(
        &pool,
        &parsed,
        cfg.gate.min_trades.min(2),
        0.0,
        cfg.max_per_regime,
        cfg.max_candidates,
        &execution_friction,
        &regime_gap_set,
    );
    let pre_screened: Vec<ScreenMetrics> = screened.iter().map(|(_, m)| m.clone()).collect();

    // 5. Emit compliant signed Lua packages for all pre-screened candidates
    let decimal_lib = load_decimal_lib(&cfg.lua_strategy_dir);
    let mut candidate_names = Vec::with_capacity(screened.len());
    let mut newly_created_candidates = BTreeSet::new();
    let mut genome_by_name = std::collections::HashMap::new();
    for (g, m) in &screened {
        let existed_before = cfg.lua_strategy_dir.join(&g.id).exists();
        emit_strategy_package(g, &cfg.lua_strategy_dir, &decimal_lib, Some(m), now_ms)?;
        if !existed_before {
            newly_created_candidates.insert(g.id.clone());
        }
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
        let pruned =
            prune_failed_candidates(&cfg.lua_strategy_dir, &metrics, &newly_created_candidates)?;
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

    // Update persistent genealogy ledger with verified non-retired champions
    for m in &stone_verified {
        if m.passed_gate
            && !genealogy.retired.iter().any(|r| r == &m.strategy)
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

    // 7. Live-portfolio crowding gate + fail-closed kernel circuit-breaker + IPC registration
    let (admitted_winners, deferred_crowded_winners) = filter_live_portfolio_crowding(
        &promoted_winners,
        &genome_by_name,
        &genealogy,
        &lifecycle_feedback,
        cfg.max_per_regime,
    );
    let registration_blocked_reason = kernel_registration_block_reason(&lifecycle_feedback);
    let ipc_registration = if let Some(sock) = &cfg.kernel_socket {
        if registration_blocked_reason.is_none() && !admitted_winners.is_empty() {
            let mut client = KernelIpcClient::new(sock);
            client
                .register_verified_strategies(
                    &admitted_winners,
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
        lifecycle_feedback: (!lifecycle_feedback.is_empty()).then_some(lifecycle_feedback),
        graveyard_evicted,
        targeted_regime_gaps,
        genomes_evaluated,
        cumulative_trials,
        oos_fold_rounds,
        pre_screened,
        stone_verified,
        promoted_winners: admitted_winners,
        deferred_crowded_winners,
        pruned_candidates,
        registration_blocked_reason,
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

/// Run the Strategy Mining Engine continuously on an adaptive self-healing timer.
pub async fn run_mining_loop(cfg: &MiningConfig) -> Result<()> {
    let base_interval = cfg.loop_interval_sec.unwrap_or(0);
    loop {
        let next_sleep = match run_mining_cycle(cfg).await {
            Ok(rep) => {
                let sleep_sec = next_loop_sleep_sec(base_interval, &rep, cfg.min_active_strategies);
                tracing::info!(
                    cycle = rep.cycle_seq,
                    evaluated = rep.genomes_evaluated,
                    winners = rep.promoted_winners.len(),
                    deferred_crowded = rep.deferred_crowded_winners.len(),
                    pruned = rep.pruned_candidates.len(),
                    blocked = rep.registration_blocked_reason.as_deref().unwrap_or("none"),
                    next_sleep_sec = sleep_sec,
                    "strategy mining cycle completed"
                );
                sleep_sec
            }
            Err(e) => {
                tracing::error!(error = %e, "strategy mining cycle failed");
                if base_interval == 0 {
                    return Err(e);
                }
                base_interval
            }
        };
        if base_interval == 0 {
            break;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(next_sleep)) => {}
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("strategy miner received shutdown signal");
                break;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::genome::seed_genomes;

    fn sample_champion(genome: StrategyGenome, ev: f64) -> ChampionRecord {
        ChampionRecord {
            genome,
            stone_trades: 40,
            stone_wins: 28,
            stone_net_pnl_usd: ev * 40.0,
            stone_ev_usd: ev,
            stone_profit_factor: 1.8,
            stone_max_dd_usd: 4.0,
            promoted_at_ms: 1_700_000_000_000,
        }
    }

    #[test]
    fn lifecycle_feedback_parses_trims_and_dedups_quant_telemetry_json() {
        let raw = serde_json::json!({
            "lifecycleActive": [" mined_alpha ", "mined_alpha", ""],
            "lifecycleProbation": ["mined_beta", "mined_gamma"],
            "lifecycleRetired": ["mined_dead_b", "mined_dead_a", "mined_dead_b"],
            "marketRegime": " Elevated ",
            "marketPattern": "Thin_Book_Stress"
        });
        let fb = LiveLifecycleFeedback::from_quant_telemetry_json(&raw);
        assert!(!fb.is_empty());
        assert_eq!(fb.active, vec!["mined_alpha".to_string()]);
        assert_eq!(
            fb.probation,
            vec!["mined_beta".to_string(), "mined_gamma".to_string()]
        );
        assert_eq!(
            fb.retired,
            vec!["mined_dead_a".to_string(), "mined_dead_b".to_string()]
        );
        assert_eq!(fb.market_regime.as_deref(), Some("elevated"));
        assert_eq!(fb.market_pattern.as_deref(), Some("thin_book_stress"));
        assert!(
            LiveLifecycleFeedback::from_quant_telemetry_json(&serde_json::json!({})).is_empty()
        );
    }

    #[test]
    fn sync_lifecycle_graveyard_evicts_champions_and_prunes_only_mined_dirs() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("bk_graveyard_sync_{nanos}"));
        let lua_dir = dir.join("strategies_lua");
        fs::create_dir_all(lua_dir.join("mined_dead_strat")).unwrap();
        fs::create_dir_all(lua_dir.join("consensus_favorite")).unwrap();
        fs::create_dir_all(lua_dir.join("mined_alive_strat")).unwrap();

        let seeds = seed_genomes();
        let mut dead_genome = seeds[0].clone();
        dead_genome.id = "mined_dead_strat".to_string();
        let mut alive_genome = seeds[1].clone();
        alive_genome.id = "mined_alive_strat".to_string();

        let mut genealogy = GenealogyLedger::default();
        genealogy
            .champions
            .insert(dead_genome.id.clone(), sample_champion(dead_genome, 0.25));
        genealogy
            .champions
            .insert(alive_genome.id.clone(), sample_champion(alive_genome, 0.30));

        let fb = LiveLifecycleFeedback {
            active: vec!["mined_alive_strat".to_string()],
            probation: vec![],
            retired: vec![
                "mined_dead_strat".to_string(),
                "consensus_favorite".to_string(),
            ],
            ..Default::default()
        };
        let evicted = sync_lifecycle_graveyard(&mut genealogy, &fb, &lua_dir);

        assert_eq!(
            evicted,
            vec![
                "consensus_favorite".to_string(),
                "mined_dead_strat".to_string()
            ]
        );
        assert!(genealogy.retired.contains(&"mined_dead_strat".to_string()));
        assert!(
            genealogy
                .retired
                .contains(&"consensus_favorite".to_string())
        );
        assert!(!genealogy.champions.contains_key("mined_dead_strat"));
        assert!(genealogy.champions.contains_key("mined_alive_strat"));
        assert!(!lua_dir.join("mined_dead_strat").exists());
        assert!(
            lua_dir.join("consensus_favorite").is_dir(),
            "non-mined_* strategy directories must never be deleted on disk"
        );
        assert!(lua_dir.join("mined_alive_strat").is_dir());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn evolutionary_pool_excludes_retired_and_boosts_live_active_champions() {
        let seeds = seed_genomes();
        let retired_seed_id = seeds[0].id.clone();

        let mut active_champ = seeds[1].clone();
        active_champ.id = "mined_live_active".to_string();
        let mut probation_champ = seeds[2].clone();
        probation_champ.id = "mined_probation_only".to_string();
        let mut retired_champ = seeds[3].clone();
        retired_champ.id = "mined_retired_champ".to_string();

        let mut genealogy = GenealogyLedger::default();
        genealogy.retired.push(retired_seed_id.clone());
        genealogy.retired.push(retired_champ.id.clone());
        genealogy.champions.insert(
            active_champ.id.clone(),
            sample_champion(active_champ.clone(), 0.20),
        );
        genealogy.champions.insert(
            probation_champ.id.clone(),
            sample_champion(probation_champ.clone(), 0.40),
        );
        genealogy.champions.insert(
            retired_champ.id.clone(),
            sample_champion(retired_champ.clone(), 0.90),
        );

        let mut live_active = HashSet::new();
        live_active.insert(active_champ.id.clone());

        let mut rng = DeterministicRng::new(2026);
        let pool = build_evolutionary_pool(&genealogy, &live_active, 2, &mut rng);

        assert!(
            !pool.iter().any(|g| g.id == retired_seed_id),
            "retired seed must be excluded from evolutionary pool"
        );
        assert!(
            !pool
                .iter()
                .any(|g| g.parent_id.as_deref() == Some(retired_champ.id.as_str())),
            "retired champion must not spawn mutants"
        );

        let active_children = pool
            .iter()
            .filter(|g| g.parent_id.as_deref() == Some(active_champ.id.as_str()))
            .count();
        let probation_children = pool
            .iter()
            .filter(|g| g.parent_id.as_deref() == Some(probation_champ.id.as_str()))
            .count();
        assert_eq!(
            active_children, 3,
            "live-active champion should receive mutations_per_champion + 1 slots"
        );
        assert_eq!(
            probation_children, 2,
            "probation-only champion should receive base mutations_per_champion slots"
        );
    }

    #[test]
    fn regime_gap_targeting_detects_live_stress_and_spawns_exploratory_mutants() {
        let seeds = seed_genomes();
        let calm_seed = seeds
            .iter()
            .find(|g| g.regime == MarketRegime::CalmLowVol)
            .unwrap()
            .clone();
        let mut calm_champ = calm_seed.clone();
        calm_champ.id = "mined_calm_active".to_string();

        let mut genealogy = GenealogyLedger::default();
        genealogy
            .champions
            .insert(calm_champ.id.clone(), sample_champion(calm_champ, 0.30));

        let fb = LiveLifecycleFeedback {
            active: vec!["mined_calm_active".to_string()],
            market_regime: Some("panic".to_string()),
            market_pattern: Some("thin_book_stress".to_string()),
            ..Default::default()
        };
        let gaps = compute_regime_gaps(&genealogy, &fb);
        assert!(gaps.contains(&MarketRegime::PanicExtremeVol));
        assert!(gaps.contains(&MarketRegime::ElevatedVolatility));
        assert!(
            !gaps.contains(&MarketRegime::CalmLowVol),
            "CalmLowVol already has a live active champion and is not live-stressed"
        );

        let mut gap_set = HashSet::new();
        gap_set.insert(MarketRegime::PanicExtremeVol);
        let mut rng_base = DeterministicRng::new(77);
        let mut rng_gap = DeterministicRng::new(77);
        let live_active: HashSet<String> = fb.active.iter().cloned().collect();
        let pool_base = build_evolutionary_pool(&genealogy, &live_active, 1, &mut rng_base);
        let pool_gap = build_evolutionary_pool_with_regime_gaps(
            &genealogy,
            &live_active,
            &gap_set,
            1,
            &mut rng_gap,
        );
        let panic_base = pool_base
            .iter()
            .filter(|g| g.regime == MarketRegime::PanicExtremeVol)
            .count();
        let panic_gap = pool_gap
            .iter()
            .filter(|g| g.regime == MarketRegime::PanicExtremeVol)
            .count();
        assert_eq!(
            panic_gap,
            panic_base + 2,
            "gap targeting should add 2 exploratory mutants for PanicExtremeVol"
        );
    }

    #[test]
    fn kernel_health_gate_and_adaptive_self_healing_scheduler() {
        let raw_killed = serde_json::json!({
            "kernelKilled": true,
            "marketRegime": "normal",
            "correlatedStrategyPairs": [
                { "strategyA": "mined_a", "strategyB": "mined_b", "pearsonR": 0.85 }
            ]
        });
        let fb_killed = LiveLifecycleFeedback::from_quant_telemetry_json(&raw_killed);
        assert!(fb_killed.kernel_killed);
        assert_eq!(fb_killed.correlated_pairs.len(), 1);
        assert_eq!(
            kernel_registration_block_reason(&fb_killed).as_deref(),
            Some("kernel_kill_switch_active")
        );

        let fb_unsure = LiveLifecycleFeedback {
            market_regime: Some("unsure".to_string()),
            ..Default::default()
        };
        assert_eq!(
            kernel_registration_block_reason(&fb_unsure).as_deref(),
            Some("kernel_market_regime_unsure")
        );

        let fb_healthy = LiveLifecycleFeedback {
            active: vec!["mined_a".to_string()],
            market_regime: Some("normal".to_string()),
            ..Default::default()
        };
        assert!(kernel_registration_block_reason(&fb_healthy).is_none());

        let base_report = MiningCycleReport {
            cycle_seq: 1,
            timestamp_ms: 0,
            corpus_profile: CorpusProfile {
                corpus_path: String::new(),
                total_events: 0,
                rounds: 0,
                tokens: 0,
                settled_tokens: 0,
                snapshots: 0,
                regime_ticks: Default::default(),
            },
            live_telemetry: None,
            execution_friction: None,
            lifecycle_feedback: Some(fb_healthy),
            graveyard_evicted: Vec::new(),
            targeted_regime_gaps: Vec::new(),
            genomes_evaluated: 10,
            cumulative_trials: 10,
            oos_fold_rounds: None,
            pre_screened: Vec::new(),
            stone_verified: Vec::new(),
            promoted_winners: vec!["mined_new".to_string()],
            deferred_crowded_winners: Vec::new(),
            pruned_candidates: Vec::new(),
            registration_blocked_reason: None,
            ipc_registration: None,
        };
        // Healthy cycle with sufficient active count keeps base cadence
        assert_eq!(next_loop_sleep_sec(600, &base_report, 1), 600);
        // Active count below floor triggers 4x self-healing acceleration
        assert_eq!(next_loop_sleep_sec(600, &base_report, 3), 150);
        // Graveyard eviction triggers acceleration even when min_active_strategies == 0
        let mut evicted_report = base_report.clone();
        evicted_report.graveyard_evicted = vec!["mined_dead".to_string()];
        assert_eq!(next_loop_sleep_sec(600, &evicted_report, 0), 150);
        // Blocked kernel registration backs off to full base interval
        evicted_report.registration_blocked_reason = Some("kernel_kill_switch_active".to_string());
        assert_eq!(next_loop_sleep_sec(600, &evicted_report, 3), 600);
    }

    #[test]
    fn live_portfolio_crowding_gate_defers_collinear_and_regime_saturated_candidates() {
        let seeds = seed_genomes();
        let calm_seed = seeds
            .iter()
            .find(|g| g.regime == MarketRegime::CalmLowVol)
            .unwrap()
            .clone();
        let panic_seed = seeds
            .iter()
            .find(|g| g.regime == MarketRegime::PanicExtremeVol)
            .unwrap()
            .clone();

        let mut live_calm = calm_seed.clone();
        live_calm.id = "mined_live_calm".to_string();
        let mut cand_calm_cap = calm_seed.clone();
        cand_calm_cap.id = "mined_cand_calm_cap".to_string();

        let mut cand_collinear_child = panic_seed.clone();
        cand_collinear_child.id = "mined_cand_collinear_child".to_string();
        cand_collinear_child.parent_id = Some("mined_parent_corr".to_string());

        let mut cand_orthogonal = panic_seed.clone();
        cand_orthogonal.id = "mined_cand_orthogonal".to_string();

        let mut genealogy = GenealogyLedger::default();
        genealogy
            .champions
            .insert(live_calm.id.clone(), sample_champion(live_calm, 0.25));

        let mut genome_by_name = std::collections::HashMap::new();
        genome_by_name.insert(cand_calm_cap.id.clone(), cand_calm_cap.clone());
        genome_by_name.insert(
            cand_collinear_child.id.clone(),
            cand_collinear_child.clone(),
        );
        genome_by_name.insert(cand_orthogonal.id.clone(), cand_orthogonal.clone());

        let fb = LiveLifecycleFeedback {
            active: vec!["mined_live_calm".to_string()],
            correlated_pairs: vec![(
                "mined_live_calm".to_string(),
                "mined_parent_corr".to_string(),
                0.82,
            )],
            ..Default::default()
        };
        let promoted = vec![
            cand_calm_cap.id.clone(),
            cand_collinear_child.id.clone(),
            cand_orthogonal.id.clone(),
        ];
        let (admitted, deferred) =
            filter_live_portfolio_crowding(&promoted, &genome_by_name, &genealogy, &fb, 1);
        assert_eq!(admitted, vec!["mined_cand_orthogonal".to_string()]);
        assert_eq!(
            deferred,
            vec![
                "mined_cand_calm_cap".to_string(),
                "mined_cand_collinear_child".to_string(),
            ]
        );
    }

    #[cfg(unix)]
    fn write_synthetic_30_round_corpus(path: &Path) {
        let mut out = String::new();
        for i in 0..30_i64 {
            let t = 1_800_000_000_000_i64 + 300_000 * i;
            let a = format!("{}", 10_000 + 2 * i);
            let b = format!("{}", 10_001 + 2 * i);
            let cid = format!("0x{:064x}", 1000 + i);
            let qid = format!("0x{:064x}", 2000 + i);
            out.push_str(&format!(
                "{{\"at\":{t},\"k\":\"round\",\"m\":[{{\"asset\":\"BTC\",\"conditionId\":\"{cid}\",\"downPrice\":0.3,\"downTokenId\":\"{b}\",\"expiresAtMs\":{},\"negRisk\":false,\"question\":\"BTC Up or Down?\",\"questionId\":\"{qid}\",\"roundSlot\":{},\"roundDurationSec\":300,\"upPrice\":0.7,\"upTokenId\":\"{a}\",\"venue\":\"polymarket\"}}]}}\n",
                t + 300_000,
                t / 300_000 + 1
            ));
            for dt in (0..300_i64).step_by(5) {
                let spot_t = t + dt * 1_000 + 2;
                let book_t = t + dt * 1_000 + 3;
                let u = if dt < 290 { 70_i64 } else { 97_i64 };
                let dn = 99 - u;
                out.push_str(&format!(
                    "{{\"at\":{spot_t},\"k\":\"spot\",\"s\":\"BTC\",\"p\":\"{}\"}}\n",
                    90_000 + dt
                ));
                out.push_str(&format!(
                    "{{\"at\":{book_t},\"k\":\"books\",\"books\":[{{\"t\":\"{a}\",\"b\":[[\"{:.2}\",\"100\"]],\"a\":[[\"{:.2}\",\"100\"]]}},{{\"t\":\"{b}\",\"b\":[[\"{:.2}\",\"100\"]],\"a\":[[\"{:.2}\",\"100\"]]}}]}}\n",
                    u as f64 / 100.0,
                    (u + 1) as f64 / 100.0,
                    dn as f64 / 100.0,
                    (dn + 1) as f64 / 100.0
                ));
            }
        }
        fs::write(path, out).unwrap();
    }

    #[cfg(unix)]
    fn write_executable_script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        fs::write(path, body).unwrap();
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_mining_cycle_preserves_existing_pool_and_prunes_only_newly_created_failures() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "bk_miner_preserve_pool_{}_{}",
            std::process::id(),
            nanos
        ));
        let lua_dir = root.join("strategies_lua");
        let state_dir = root.join("state");
        let corpus_path = root.join("corpus.jsonl");
        let fake_bin = root.join("fake-blitzkrieg-core.sh");
        fs::create_dir_all(&lua_dir).unwrap();
        fs::create_dir_all(&state_dir).unwrap();

        let existing_pool = [
            "obi_pressure_5m_maker",
            "pair_tight_5m_maker",
            "reversion_fade_5m_maker",
        ];
        for name in existing_pool {
            let d = lua_dir.join(name);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("manifest.json"), format!("{{\"name\":\"{name}\"}}")).unwrap();
        }
        write_synthetic_30_round_corpus(&corpus_path);
        write_executable_script(
            &fake_bin,
            r#"#!/bin/sh
set -eu
report=""
no_state=0
enabled=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --auto-route)
      echo "unexpected --auto-route" >&2
      exit 11
      ;;
    --no-strategy-state)
      no_state=1
      shift
      ;;
    --enable-strategy)
      enabled="$enabled $2"
      shift 2
      ;;
    --backtest-report)
      report="$2"
      shift 2
      ;;
    *)
      shift
      ;;
  esac
done
if [ "$no_state" -ne 1 ]; then
  echo "missing --no-strategy-state" >&2
  exit 12
fi
mkdir -p "$(dirname "$report")"
{
  printf '{"forcedDry":true,"strategies":['
  first=1
  for s in $enabled; do
    if [ "$first" -eq 0 ]; then printf ','; fi
    first=0
    printf '{"name":"%s","enabled":true,"closedTrades":0,"wins":0,"losses":0,"netPnlUsd":0.0,"feesUsd":0.0,"ordersRejected":0}' "$s"
  done
  printf '],"tradeLines":[]}\n'
} > "$report"
"#,
        );

        let cfg = MiningConfig {
            corpus_path: Some(corpus_path.clone()),
            archive_dir: None,
            lua_strategy_dir: lua_dir.clone(),
            blitzkrieg_bin: fake_bin.clone(),
            kernel_socket: None,
            state_dir: state_dir.clone(),
            round_sec: 300,
            stone_tick_ms: 1000,
            stone_batch_size: 4,
            max_candidates: 1,
            max_per_regime: 4,
            mutations_per_champion: 0,
            gate: AcceptanceGate::default(),
            auto_enable_in_kernel: false,
            enable_shadow_evolution: false,
            skip_stone_verify: false,
            loop_interval_sec: None,
            min_taker_slippage_px: 0.0,
            min_maker_adverse_cost_px: 0.0,
            min_active_strategies: 0,
        };

        // Cycle 1: candidate directory is newly created, fails min_trades, and is pruned;
        // every pre-existing original strategy directory stays intact.
        let rep1 = run_mining_cycle(&cfg).await.unwrap();
        assert_eq!(rep1.pre_screened.len(), 1);
        let cand_id = rep1.pre_screened[0].genome_id.clone();
        assert_eq!(rep1.pruned_candidates, vec![cand_id.clone()]);
        assert!(!lua_dir.join(&cand_id).exists());
        for name in existing_pool {
            assert!(
                lua_dir.join(name).join("manifest.json").is_file(),
                "original strategy {name} must be preserved"
            );
        }

        // Cycle 2: if a directory with that candidate's name already existed before the cycle,
        // failing Stone must NEVER delete the pre-existing directory.
        fs::create_dir_all(lua_dir.join(&cand_id)).unwrap();
        fs::write(lua_dir.join(&cand_id).join("keep.marker"), "preexisting").unwrap();
        let rep2 = run_mining_cycle(&cfg).await.unwrap();
        assert!(
            rep2.pruned_candidates.is_empty(),
            "pre-existing directory must not be pruned: {:?}",
            rep2.pruned_candidates
        );
        assert!(lua_dir.join(&cand_id).join("keep.marker").is_file());
        for name in existing_pool {
            assert!(lua_dir.join(name).join("manifest.json").is_file());
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_mining_cycle_aborts_without_pruning_on_stone_identity_mismatch() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "bk_miner_mismatch_guard_{}_{}",
            std::process::id(),
            nanos
        ));
        let lua_dir = root.join("strategies_lua");
        let state_dir = root.join("state");
        let corpus_path = root.join("corpus.jsonl");
        let fake_bin = root.join("fake-mismatch-core.sh");
        fs::create_dir_all(&lua_dir).unwrap();
        fs::create_dir_all(&state_dir).unwrap();

        for name in ["obi_pressure_5m_maker", "pair_tight_5m_maker"] {
            let d = lua_dir.join(name);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("manifest.json"), format!("{{\"name\":\"{name}\"}}")).unwrap();
        }
        write_synthetic_30_round_corpus(&corpus_path);
        write_executable_script(
            &fake_bin,
            r#"#!/bin/sh
set -eu
report=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --backtest-report)
      report="$2"
      shift 2
      ;;
    *)
      shift
      ;;
  esac
done
mkdir -p "$(dirname "$report")"
cat > "$report" <<'JSON'
{
  "forcedDry": true,
  "strategies": [
    {"name":"obi_pressure_5m_maker","enabled":true,"closedTrades":0,"wins":0,"losses":0,"netPnlUsd":0.0,"feesUsd":0.0,"ordersRejected":0},
    {"name":"pair_tight_5m_maker","enabled":true,"closedTrades":0,"wins":0,"losses":0,"netPnlUsd":0.0,"feesUsd":0.0,"ordersRejected":0},
    {"name":"mined_calm_late_lockin","enabled":false,"closedTrades":0,"wins":0,"losses":0,"netPnlUsd":0.0,"feesUsd":0.0,"ordersRejected":0}
  ],
  "tradeLines": []
}
JSON
"#,
        );

        let cfg = MiningConfig {
            corpus_path: Some(corpus_path),
            archive_dir: None,
            lua_strategy_dir: lua_dir.clone(),
            blitzkrieg_bin: fake_bin,
            kernel_socket: None,
            state_dir,
            round_sec: 300,
            stone_tick_ms: 1000,
            stone_batch_size: 4,
            max_candidates: 1,
            max_per_regime: 4,
            mutations_per_champion: 0,
            gate: AcceptanceGate::default(),
            auto_enable_in_kernel: false,
            enable_shadow_evolution: false,
            skip_stone_verify: false,
            loop_interval_sec: None,
            min_taker_slippage_px: 0.0,
            min_maker_adverse_cost_px: 0.0,
            min_active_strategies: 0,
        };

        let err = run_mining_cycle(&cfg)
            .await
            .expect_err("identity mismatch must abort before pruning");
        let msg = err.to_string();
        assert!(
            msg.contains("identity mismatch"),
            "expected identity mismatch error, got: {msg}"
        );
        assert!(msg.contains("obi_pressure_5m_maker"));
        assert!(
            lua_dir
                .join("obi_pressure_5m_maker")
                .join("manifest.json")
                .is_file()
        );
        assert!(
            lua_dir
                .join("pair_tight_5m_maker")
                .join("manifest.json")
                .is_file()
        );

        let _ = fs::remove_dir_all(&root);
    }
}
