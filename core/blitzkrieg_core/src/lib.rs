//! blitzkrieg-core: the Rust trading core.
//!
//! All funds / orders / risk / state consistency live in this crate. Node is a
//! thin shell that drives the binary over a Unix-domain-socket JSON-RPC channel.
//!
//! P0 module map:
//!  - `decimal`  money-safe wire (de)serialisation
//!  - `model`    orders, fills, statuses, structured error codes, events
//!  - `ome`      authoritative order state machine + idempotent fill ledger
//!  - `ledger`   USDC reservation / release (prevents overspend)
//!  - `risk`     kill switch + per-order notional gate
//!  - `sim`      dry-mode book-crossing matcher (shares OME with live)
//!  - `service`  typed command layer assembling ome/ledger/risk/sim
//!  - `ipc`      UDS JSON-RPC 2.0 schema + transport

// The engine.stats view (service.rs) is one huge `serde_json::json!` literal
// — each new key deepens the macro's expansion, and the accountGates key
// (account-scoped kill switch) blew past the default 128.
#![recursion_limit = "256"]

pub mod account;
/// Feature Store and automated 100-candidate/day Alpha Factory funnel.
pub mod alpha_factory;
/// Orthogonal Alpha taxonomy, Jaccard clone deduplication, and Binance N(d2) skewed pricer.
pub mod alpha_taxonomy;
/// Six-way anti-overfitting gate (IS/OOS/Rolling/Month/Asset/Market + DSR/FDR) and Alpha Half-Life engine.
pub mod anti_overfit;
/// v0.3 E25 (#331): the four-gate suggestion→decision pipeline (§3). The
/// strategy advises; the kernel adjudicates; every suggestion is audited.
pub mod arbitration;
pub mod async_persist;
pub mod attribution;
pub mod backtest;
/// #353: the in-kernel backtest job registry — the WebUI's 拉数据→配置→回测→
/// 看结果 flow runs as tokio tasks inside the core process, addressed over
/// IPC; no subprocess, no filesystem writes from the WebUI.
pub mod backtest_jobs;
/// #361: the blueprint JSON → three-stage compile → Lua strategy surface.
pub mod blueprint;
/// Queue-position, multi-horizon markout (+1s/+5s/+30s/+60s), and 6-tier capacity curve simulator.
pub mod capacity_sim;
pub mod cli;
/// Strategy ↔ plugin compatibility handshake (DEV_V0_3 §7.5/§8.2) — hoisted
/// from `market/` to the crate top (#824 cycle 2): a pure leaf that never
/// needed the market seam, consumed by service-side handshake sites.
pub mod compat;
pub mod config;
/// v0.4.3 architecture contracts, frozen (Gitea #190 / T0).
///
/// Definition-only: traits/structs/enums plus docs — no call sites, no
/// behaviour change. Each contract names the defect it abolishes and the task
/// that consumes it; wiring lands in T1–T11 after operator approval.
pub mod contracts;
pub mod data_lock;
pub mod data_quota;
pub mod data_source;
/// #1189: SQLite persistence — credential encryption (AES-256-GCM, one random
/// nonce per record, `nonce || ciphertext || tag`) with `.env` fallback.
/// Lands first because no plaintext credential may enter the DB file before
/// its encryption exists.
pub mod db;
/// #1189: the one-shot legacy-data importer — the Node-era `data/` files and
/// `.env` knobs folded into the SQLite database, exactly once.
pub mod db_import;
/// `.env` READ helpers only (操作者裁决 2026-11-14，#1199 第六轮：内核对
/// `.env` 只读，写入路径已整体废除；读侧契约与 launcher 的
/// `ui_kit_panel::env_file` 同一份).
pub mod env_file;
/// .env file watcher for hot reload.
pub use blitzkrieg_market_api::decimal;
/// The cockpit families' carrier is the store seam (operator ruling
/// 2026-11-08, restated for the #1199 store seam): with the DB open (the
/// default since PR-2) the SQLite database is the cockpit truth and `.env`
/// is read-only at runtime; without a DB there is no durable carrier (the
/// in-memory config is all there is — the env-only backend was deleted
/// 2026-11-14).
pub mod cockpit;
pub mod engine;
/// #363: the account-isolated execution policy rule engine. Strategy emits
/// signals; THIS module decides whether an entry may place and with what
/// budget, per account, under the operator's `execution_policy.toml`.
pub mod execution_policy;
pub mod exit_fees;
pub mod exit_policy;
pub mod extension;
pub mod fair_value;
pub mod fee_audit;
/// #426: cross-venue hedge execution — the atomic two-leg state machine,
/// the fully-fee-loaded feasibility gate, and the hedge audit trail. The
/// stage-3 mapping (`blitzkrieg_market_api::unified`) is the ONLY way in:
/// an event not confirmed (or discrepancy-marked) by the ledger never
/// reaches a hedge.
pub mod hedge;
/// Host CPU/RAM detection and automatic low-spec VPS overhead shedding.
pub mod host_profile;
pub mod ipc;
pub(crate) mod jsonl;
pub mod kline;
pub mod ledger;
pub mod lifecycle_gate;
pub mod logging;
pub mod maintenance;
pub mod market;
pub mod marketdata;
/// issue #181: the ONE carrier of the win-rate formula (`Tally`). Every
/// win-rate exit (`trade_db`, `trade_summary`, `backtest`) folds through it so
/// the wire cannot carry two definitions again — see the module comment for
/// the flat-trade and unit rulings.
pub mod metrics;
pub mod model;
pub mod ome;
pub mod round_id;
pub mod round_id_migrate;
pub mod spot_panic;
// #648 C: the #352 on-chain pull (Polymarket Data/Gamma/CLOB APIs → the
// backtest JSONL event stream, with resume + cache + SHA256 manifests) MOVED
// to the `blitzkrieg-onchain-pull` crate. The kernel keeps only the
// `--onchain-pull` CLI entry (main.rs) and the IPC pull jobs
// (backtest_jobs.rs); both call into the crate.
pub mod canonical_baseline;
/// 环境差异排查探针（任务二 1-3）：SNTP 时钟偏差 / tick 断流 / spot 失效。
/// 只观测：日志 + 计数器；NTP 网络任务仅生产 `server::run()` 启动。
pub mod notify;
pub mod notify_bot;
pub mod order;
pub mod order_db;
/// RFC 568 阶段一：内核侧跨所套利配对状态簿（PairBook）。事实事件驱动的
/// 观察者账本：declare 受理策略层声明、on_order_event 吸收 OME 事实、
/// retire_before 轮次清退；经济身份 = (asset, slot)，进程内 BTreeMap，
/// 不持久化（#559 3c 的口径见模块注释）。
pub mod pair;
pub mod position;
pub mod position_db;
/// #176: the typed price-observation state — "never quoted" as a first-class
/// state, so the entry price can never masquerade as a market observation.
pub mod price_state;
pub mod probe;
pub mod reconcile;
pub mod regime_classifier_audit;
pub mod regime_eval;
/// Bayesian HMM regime detector, strategy portfolio optimizer, and real-time strategy router.
pub mod regime_router;
pub mod registry;
pub mod risk;
/// #824 cycle-1: the runtime-config persistence helpers (market plugin /
/// round duration / credentials cells) hoisted to the crate top level — they
/// are DTO/persistence helpers the service layer shares, not IPC-transport
/// state.
pub mod runtime_config;
/// Staged 1,000-trades/day capacity and live-shadow stress validator.
pub mod scale_stress;
pub mod scanner;
/// #824 cycle-1: the single serde contract between the Rust core and Node,
/// hoisted to the crate top level so the service layer stops reaching through
/// the `ipc` transport module for it.
pub mod schema;
pub mod service;
pub mod settlement;
pub mod shadow;
pub mod shadow_daily_report;
pub mod shadow_evolution;
pub mod signal;
pub mod sim;
/// Phase 0 latency-tolerant passive market making (Slow-MM, 200ms–1000ms RTT).
pub mod slow_mm;
pub mod sre;
/// #1199: the storage seam — business writes go through [`store::StoreApi`]
/// instead of naming `.env` files and env keys. `.env` is read-only at
/// runtime; SQLite (`config.db_path`) is the durable write face.
pub mod store;
pub mod strategies;
pub mod strategy_attribution;
pub mod strategy_engine;
pub mod strategy_lifecycle;
pub mod strategy_state;
#[cfg(test)]
pub(crate) mod test_fixtures;
pub mod trade;

// The JSONL CARRIER (`trade_db`) is retired. Schema v4 made the closed-trade
// ledger a SQL domain: `db::trades` is the carrier, `contracts::trades` the
// frozen seam, and `trade` the surviving ROW SHAPE plus the export path
// spelling. Nothing reads a trade from a file on the boot/query path any more.

// The one runtime spelling of the build provenance (VERSIONING.md §3.4):
// stamped by build.rs into blitzkrieg-build-info, re-exported here so every
// consumer (IPC, --version, the banner) names the same code.
pub use blitzkrieg_build_info::BUILD_INFO;
pub const CORE_VERSION: &str = BUILD_INFO.version;
