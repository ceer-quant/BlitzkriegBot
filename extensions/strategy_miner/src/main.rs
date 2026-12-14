//! Standalone CLI binary for the BlitzkriegBot Strategy Mining Engine plugin.

use anyhow::Result;
use blitzkrieg_strategy_miner::{AcceptanceGate, MiningConfig, run_mining_loop};
use std::path::PathBuf;

fn print_help() {
    eprintln!(
        r#"blitzkrieg-strategy-miner — Autonomous Strategy Mining & Evolution Plugin

USAGE:
  blitzkrieg-strategy-miner [OPTIONS]

OPTIONS:
  --corpus <path>              Pre-cleaned single-family JSONL corpus
  --archive-dir <dir>          Raw data/archive directory (auto-filtered into clean corpus)
  --lua-strategy-dir <dir>     Output directory for signed Lua packages (default: user_layer/strategies_lua)
  --blitzkrieg-bin <path>      Path to blitzkrieg-core binary (default: target/release/blitzkrieg-core)
  --socket <path>              Running blitzkrieg-core Unix IPC socket for hot-reload & Shadow Evolution
  --state-dir <dir>            Directory for cycle reports & genealogy ledger (default: data/strategy_miner)
  --round-sec <sec>            Market cadence in seconds (default: 300)
  --stone-tick-ms <ms>         Stone backtest tick interval in ms (default: 1000)
  --stone-batch-size <n>       Candidates per parallel Stone batch (default: 4)
  --max-candidates <n>         Max candidates sent to Stone per cycle (default: 24)
  --max-per-regime <n>         Max candidates per market regime (default: 4)
  --mutations <n>              Evolutionary mutations per champion per cycle (default: 2)
  --min-trades <n>             Minimum closed Stone trades to accept (default: 3)
  --min-ev <usd>               Minimum Stone EV/trade in USD (default: 0.005)
  --min-pf <ratio>             Minimum Stone Profit Factor (default: 1.05)
  --max-dd <usd>               Maximum Stone Max Drawdown in USD (default: 50.0)
  --min-taker-slippage <px>    Floor for live-calibrated Taker slippage per share (default: 0.0)
  --min-maker-adverse <px>     Floor for live-calibrated 5s Maker adverse markout per share (default: 0.0)
  --auto-enable                Automatically enable verified +EV strategies via kernel IPC
  --enable-shadow-evolution    Activate Shadow Evolution auto-evolve via kernel IPC
  --skip-stone-verify          Dry-run: skip Stone subprocess verification (screen + emit only)
  --loop-interval-sec <sec>    Continuous self-iterating daemon interval in seconds (0 = one-shot)
  --min-active-strategies <n>  Minimum live active strategies before accelerating self-healing cycles (default: 0)
  -h, --help                   Show this help
"#
    );
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let mut cfg = MiningConfig {
        corpus_path: None,
        archive_dir: None,
        lua_strategy_dir: PathBuf::from("user_layer/strategies_lua"),
        blitzkrieg_bin: PathBuf::from("target/release/blitzkrieg-core"),
        kernel_socket: None,
        state_dir: PathBuf::from("data/strategy_miner"),
        round_sec: 300,
        stone_tick_ms: 1000,
        stone_batch_size: 4,
        max_candidates: 24,
        max_per_regime: 4,
        mutations_per_champion: 2,
        gate: AcceptanceGate::default(),
        auto_enable_in_kernel: false,
        enable_shadow_evolution: false,
        skip_stone_verify: false,
        loop_interval_sec: None,
        min_taker_slippage_px: 0.0,
        min_maker_adverse_cost_px: 0.0,
        min_active_strategies: 0,
    };

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print_help();
                return Ok(());
            }
            "--corpus" => cfg.corpus_path = Some(PathBuf::from(args.next().unwrap_or_default())),
            "--archive-dir" => {
                cfg.archive_dir = Some(PathBuf::from(args.next().unwrap_or_default()))
            }
            "--lua-strategy-dir" => {
                cfg.lua_strategy_dir = PathBuf::from(args.next().unwrap_or_default())
            }
            "--blitzkrieg-bin" => {
                cfg.blitzkrieg_bin = PathBuf::from(args.next().unwrap_or_default())
            }
            "--socket" => cfg.kernel_socket = Some(PathBuf::from(args.next().unwrap_or_default())),
            "--state-dir" => cfg.state_dir = PathBuf::from(args.next().unwrap_or_default()),
            "--round-sec" => cfg.round_sec = args.next().unwrap_or_default().parse()?,
            "--stone-tick-ms" => cfg.stone_tick_ms = args.next().unwrap_or_default().parse()?,
            "--stone-batch-size" => {
                cfg.stone_batch_size = args.next().unwrap_or_default().parse()?
            }
            "--max-candidates" => cfg.max_candidates = args.next().unwrap_or_default().parse()?,
            "--max-per-regime" => cfg.max_per_regime = args.next().unwrap_or_default().parse()?,
            "--mutations" => {
                cfg.mutations_per_champion = args.next().unwrap_or_default().parse()?
            }
            "--min-trades" => cfg.gate.min_trades = args.next().unwrap_or_default().parse()?,
            "--min-ev" => {
                cfg.gate.min_ev_per_trade_usd = args.next().unwrap_or_default().parse()?
            }
            "--min-pf" => cfg.gate.min_profit_factor = args.next().unwrap_or_default().parse()?,
            "--max-dd" => cfg.gate.max_drawdown_usd = args.next().unwrap_or_default().parse()?,
            "--min-taker-slippage" => {
                cfg.min_taker_slippage_px = args.next().unwrap_or_default().parse()?
            }
            "--min-maker-adverse" => {
                cfg.min_maker_adverse_cost_px = args.next().unwrap_or_default().parse()?
            }
            "--auto-enable" => cfg.auto_enable_in_kernel = true,
            "--enable-shadow-evolution" => cfg.enable_shadow_evolution = true,
            "--skip-stone-verify" => cfg.skip_stone_verify = true,
            "--loop-interval-sec" => {
                let sec: u64 = args.next().unwrap_or_default().parse()?;
                cfg.loop_interval_sec = if sec > 0 { Some(sec) } else { None };
            }
            "--min-active-strategies" => {
                cfg.min_active_strategies = args.next().unwrap_or_default().parse()?;
            }
            other => anyhow::bail!("unknown argument: {other} (run with --help)"),
        }
    }

    run_mining_loop(&cfg).await
}
