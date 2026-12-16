//! BlitzkriegBot Strategy Mining Engine (`blitzkrieg-strategy-miner`).
//!
//! Standalone plugin crate for autonomous strategy discovery, empirical regime
//! screening, compliant Lua package generation & signing, authoritative Stone
//! backtest `+EV` verification, and closed-loop IPC integration with Shadow
//! Engine, Shadow Evolution, and Smart Trading.

pub mod corpus;
pub mod emitter;
pub mod genome;
pub mod ipc_bridge;
pub mod pipeline;
pub mod screener;
pub mod stone_verifier;
pub mod tool_plugin;

pub use pipeline::{
    LiveLifecycleFeedback, MiningConfig, MiningCycleReport, run_mining_cycle, run_mining_loop,
};
pub use stone_verifier::{AcceptanceGate, StoneMetrics};
pub use tool_plugin::StrategyMinerToolPlugin;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::corpus::{build_clean_corpus, parse_corpus};
    use crate::emitter::{emit_strategy_package, sha256_hex};
    use crate::genome::{DeterministicRng, MarketRegime, mutate_genome, seed_genomes};
    use crate::ipc_bridge::KernelIpcClient;
    use crate::screener::select_diverse_candidates;
    use crate::stone_verifier::{parse_stone_report, prune_failed_candidates};
    use serde_json::Value;
    use std::collections::BTreeSet;
    use std::fs;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = std::env::temp_dir().join(format!("bk_miner_test_{tag}_{nanos}"));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn seed_library_covers_all_eight_regimes_and_mutates_deterministically() {
        let seeds = seed_genomes();
        assert!(
            seeds.len() >= 24,
            "expected at least 24 diverse seed genomes"
        );
        for r in MarketRegime::ALL {
            assert!(
                seeds.iter().any(|g| g.regime == r),
                "missing seed genome for regime {:?}",
                r
            );
        }
        let mut rng1 = DeterministicRng::new(42);
        let mut rng2 = DeterministicRng::new(42);
        let c1 = mutate_genome(&seeds[0], 0, &mut rng1);
        let c2 = mutate_genome(&seeds[0], 0, &mut rng2);
        assert_eq!(c1.id, c2.id);
        assert_eq!(c1.generation, 1);
        assert_eq!(c1.parent_id.as_deref(), Some(seeds[0].id.as_str()));
        assert!(c1.min_px < c1.max_px);
        assert!(c1.min_time_left < c1.max_time_left);
    }

    #[test]
    fn corpus_clean_parse_screen_and_emit_signed_package() {
        let dir = temp_dir("e2e");
        let raw_path = dir.join("events_raw.jsonl");
        let clean_path = dir.join("clean_300s.jsonl");
        let lua_dir = dir.join("strategies_lua");
        fs::create_dir_all(&lua_dir).unwrap();

        // Synthetic 1-round Polymarket 300s corpus with ascending bids & winning UP token
        let base_ms: i64 = 1_800_000_000_000; // divisible by 300_000
        let lines = [
            format!(
                r#"{{"at":{},"k":"round","m":[{{"venue":"polymarket","roundSec":300,"asset":"BTC","conditionId":"0xcond1","upTokenId":"tok_up","downTokenId":"tok_dn"}}]}}"#,
                base_ms + 500
            ),
            format!(
                r#"{{"at":{},"k":"spot","s":"BTC","p":"100000.0"}}"#,
                base_ms + 1_000
            ),
            format!(
                r#"{{"at":{},"k":"spot","s":"BTC","p":"100120.0"}}"#,
                base_ms + 240_000
            ),
            format!(
                r#"{{"at":{},"k":"books","books":[{{"t":"tok_up","b":[["0.50","10"],["0.72","25"]],"a":[["0.74","20"],["0.80","50"]]}}]}}"#,
                base_ms + 241_000
            ),
            format!(
                r#"{{"at":{},"k":"spot","s":"BTC","p":"100250.0"}}"#,
                base_ms + 295_000
            ),
            format!(
                r#"{{"at":{},"k":"books","books":[{{"t":"tok_up","b":[["0.95","30"]],"a":[["0.97","20"]]}}]}}"#,
                base_ms + 296_000
            ),
        ];
        fs::write(&raw_path, lines.join("\n") + "\n").unwrap();

        let written = build_clean_corpus(&[raw_path], &clean_path, 300, 10).unwrap();
        assert_eq!(written, 6);

        let parsed = parse_corpus(&clean_path, 300).unwrap();
        assert_eq!(parsed.profile.rounds, 1);
        assert_eq!(parsed.outcomes.get("tok_up").copied(), Some(1.0));
        assert!(!parsed.snapshots.is_empty());

        let seeds = seed_genomes();
        let picked = select_diverse_candidates(&seeds, &parsed, 1, 0.0, 2, 10);
        assert!(!picked.is_empty(), "expected at least one +EV candidate");

        let (g, m) = &picked[0];
        let pkg =
            emit_strategy_package(g, &lua_dir, "-- test decimal lib", Some(m), 12345).unwrap();
        let lua_bytes = fs::read(pkg.dir.join("strategy.lua")).unwrap();
        assert_eq!(sha256_hex(&lua_bytes), pkg.sha256);

        let lua_str = String::from_utf8(lua_bytes).unwrap();
        assert!(lua_str.contains("function bk_thesis_death"));
        assert!(lua_str.contains("-- BEGIN common/decimal.lua"));
        assert!(lua_str.contains("-- END common/decimal.lua"));

        let manifest: Value =
            serde_json::from_str(&fs::read_to_string(pkg.dir.join("manifest.json")).unwrap())
                .unwrap();
        assert_eq!(manifest["sha256"].as_str(), Some(pkg.sha256.as_str()));
        assert_eq!(manifest["holds_to_settlement"].as_bool(), Some(true));
        assert_eq!(manifest["entry_maker"].as_bool(), Some(true));

        let bp: Value =
            serde_json::from_str(&fs::read_to_string(pkg.dir.join("blueprint.json")).unwrap())
                .unwrap();
        assert_eq!(bp["version"].as_u64(), Some(2));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stone_report_parsing_and_strict_ev_pruning() {
        let dir = temp_dir("stone_prune");
        let lua_dir = dir.join("strategies_lua");
        fs::create_dir_all(lua_dir.join("winner_strat")).unwrap();
        fs::create_dir_all(lua_dir.join("lucky_small_strat")).unwrap();
        fs::create_dir_all(lua_dir.join("loser_strat")).unwrap();
        fs::create_dir_all(lua_dir.join("preexisting_prod_strat")).unwrap();

        let mut trade_lines = Vec::new();
        // 30 trades for winner_strat: 22 wins (+0.80), 8 losses (-0.30) => net +15.2, high t-stat
        for i in 0..30 {
            let pnl = if i % 4 == 0 && i < 32 { -0.30 } else { 0.80 };
            trade_lines.push(serde_json::json!({ "strategy": "winner_strat", "netPnlUsd": pnl }));
        }
        // Only 5 trades for lucky_small_strat: must be rejected by default min_trades=30
        for _ in 0..5 {
            trade_lines
                .push(serde_json::json!({ "strategy": "lucky_small_strat", "netPnlUsd": 1.0 }));
        }
        trade_lines.push(serde_json::json!({ "strategy": "loser_strat", "netPnlUsd": -3.1 }));

        let report_path = dir.join("report.json");
        let report = serde_json::json!({
            "strategies": [
                { "name": "winner_strat", "enabled": true, "closedTrades": 30, "wins": 22, "losses": 8, "netPnlUsd": 15.2, "feesUsd": 0.0, "ordersRejected": 0 },
                { "name": "lucky_small_strat", "enabled": true, "closedTrades": 5, "wins": 5, "losses": 0, "netPnlUsd": 5.0, "feesUsd": 0.0, "ordersRejected": 0 },
                { "name": "loser_strat", "enabled": true, "closedTrades": 30, "wins": 10, "losses": 20, "netPnlUsd": -3.1, "feesUsd": 0.0, "ordersRejected": 0 }
            ],
            "tradeLines": trade_lines
        });
        fs::write(&report_path, serde_json::to_string(&report).unwrap()).unwrap();

        let gate = AcceptanceGate::default();
        assert_eq!(gate.min_trades, 30);
        assert!(gate.min_t_stat >= 1.96);
        let metrics = parse_stone_report(&report_path, &gate).unwrap();
        assert_eq!(metrics.len(), 3);
        let win_m = metrics
            .iter()
            .find(|m| m.strategy == "winner_strat")
            .unwrap();
        assert!(
            win_m.passed_gate,
            "winner rejected: {:?}",
            win_m.reject_reason
        );
        assert!(win_m.t_stat >= 1.96);
        assert!(
            !metrics
                .iter()
                .find(|m| m.strategy == "lucky_small_strat")
                .unwrap()
                .passed_gate
        );
        assert!(
            !metrics
                .iter()
                .find(|m| m.strategy == "loser_strat")
                .unwrap()
                .passed_gate
        );

        let prunable: BTreeSet<String> = [
            "winner_strat".to_string(),
            "lucky_small_strat".to_string(),
            "loser_strat".to_string(),
        ]
        .into_iter()
        .collect();
        let pruned = prune_failed_candidates(&lua_dir, &metrics, &prunable).unwrap();
        assert!(pruned.contains(&"lucky_small_strat".to_string()));
        assert!(pruned.contains(&"loser_strat".to_string()));
        assert!(lua_dir.join("winner_strat").exists());
        assert!(lua_dir.join("preexisting_prod_strat").exists());
        assert!(!lua_dir.join("lucky_small_strat").exists());
        assert!(!lua_dir.join("loser_strat").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn chronological_oos_split_separates_train_and_holdout_rounds() {
        let dir = temp_dir("oos_split");
        let corpus = dir.join("corpus.jsonl");
        let train = dir.join("train.jsonl");
        let oos = dir.join("oos.jsonl");
        let mut content = String::new();
        for r in 0..10 {
            content.push_str(&format!(
                "{{\"k\":\"round\",\"ts\":{},\"m\":[]}}\n",
                r * 300_000
            ));
            content.push_str(&format!(
                "{{\"k\":\"spot\",\"ts\":{},\"a\":\"BTC\",\"p\":60000}}\n",
                r * 300_000 + 1000
            ));
        }
        fs::write(&corpus, content).unwrap();
        assert!(pipeline::split_corpus_train_oos(&corpus, &train, &oos).unwrap());
        let train_lines: Vec<String> = fs::read_to_string(&train)
            .unwrap()
            .lines()
            .map(String::from)
            .collect();
        let oos_lines: Vec<String> = fs::read_to_string(&oos)
            .unwrap()
            .lines()
            .map(String::from)
            .collect();
        // 70% of 10 rounds = 7 rounds (14 lines) in Train, 3 rounds (6 lines) in OOS
        assert_eq!(train_lines.len(), 14);
        assert_eq!(oos_lines.len(), 6);
        assert!(train_lines.last().unwrap().contains("1801000"));
        assert!(oos_lines.first().unwrap().contains("2100000"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ipc_bridge_closed_loop_reload_and_shadow_evolution() {
        let dir = temp_dir("ipc");
        let sock_path = dir.join("core.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        // Spawn a mock blitzkrieg-core JSON-RPC 2.0 server
        let server = tokio::spawn(async move {
            for _ in 0..8 {
                let (stream, _) = listener.accept().await.unwrap();
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                let id = req["id"].clone();
                let method = req["method"].as_str().unwrap_or("");
                let resp = if method == "strategy.enable"
                    && req["params"]["name"].as_str() == Some("mined_retired_zombie")
                {
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": -32000,
                            "message": "lifecycle_strategy_retired: strategy `mined_retired_zombie` is retired"
                        }
                    })
                } else {
                    let result = match method {
                        "strategy.list" => serde_json::json!({
                            "strategies": [{ "name": "consensus_favorite", "enabled": true }]
                        }),
                        "shadow_evolution.status" => serde_json::json!({
                            "enabled": true, "autoEvolve": true, "pendingProposals": 1
                        }),
                        "execution_policy.list" => serde_json::json!({ "policies": [{}] }),
                        "strategy.packages.reload" => serde_json::json!({ "reloaded": true }),
                        "strategy.enable" => serde_json::json!({ "applied": true }),
                        "shadow_evolution.enable" => serde_json::json!({ "enabled": true }),
                        "shadow_evolution.set_auto" => serde_json::json!({ "autoEvolve": true }),
                        _ => serde_json::json!({}),
                    };
                    serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result })
                };
                w.write_all(format!("{}\n", resp).as_bytes()).await.unwrap();
            }
        });

        let mut client = KernelIpcClient::new(&sock_path);
        let tel = client.fetch_telemetry().await.unwrap();
        assert_eq!(
            tel.active_strategies,
            vec!["consensus_favorite".to_string()]
        );
        assert!(tel.shadow_evolution_enabled);
        assert_eq!(tel.execution_policies, 1);

        let reg = client
            .register_verified_strategies(
                &[
                    "mined_calm_late_lockin".to_string(),
                    "mined_retired_zombie".to_string(),
                ],
                true,
                true,
            )
            .await
            .unwrap();
        assert!(reg.packages_reloaded);
        assert_eq!(
            reg.enabled_strategies,
            vec!["mined_calm_late_lockin".to_string()]
        );
        assert_eq!(
            reg.retired_skipped,
            vec!["mined_retired_zombie".to_string()]
        );
        assert!(reg.shadow_evolution_activated);

        server.await.unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn tool_plugin_contract_registers_and_invokes_seeds_and_status() {
        use blitzkrieg_bk_contract::{
            ToolCategory, ToolContext, ToolInvokeRequest, ToolPluginRegistry,
        };
        use std::sync::Arc;

        let mut reg = ToolPluginRegistry::new();
        reg.register(Arc::new(StrategyMinerToolPlugin::new()))
            .unwrap();
        let list = reg.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "strategy_miner");
        assert_eq!(list[0].category, ToolCategory::StrategyMining);

        let dir = temp_dir("tool_plugin");
        let ctx = ToolContext {
            workspace_root: dir.clone(),
            state_dir: dir.join("state"),
            kernel_socket: None,
            dry_run: true,
        };
        let resp = reg
            .invoke(
                "strategy_miner",
                &ctx,
                ToolInvokeRequest {
                    action: "seeds".to_string(),
                    params: Value::Null,
                },
            )
            .await
            .unwrap();
        assert!(resp.ok);
        assert!(resp.data.as_array().map(|a| a.len() >= 24).unwrap_or(false));

        let status_resp = reg
            .invoke(
                "strategy_miner",
                &ctx,
                ToolInvokeRequest {
                    action: "status".to_string(),
                    params: Value::Null,
                },
            )
            .await
            .unwrap();
        assert!(status_resp.ok);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn multiple_testing_dsr_bh_fdr_and_holm_reject_spurious_lucky_survivor() {
        use crate::stone_verifier::apply_multiple_testing_correction;

        let dir = temp_dir("mtc");
        let report_path = dir.join("mtc_report.json");
        let mut trade_lines = Vec::new();

        // 1. Marginally "significant" naive survivor (t_stat ~ 2.15, p ~ 0.032):
        // passes single-test min_t_stat=1.96, MUST fail DSR/BH-FDR/Holm across 80 trials.
        for i in 0..40 {
            let pnl = if i % 4 == 0 { -0.52 } else { 0.34 };
            trade_lines.push(serde_json::json!({ "strategy": "lucky_overfit", "netPnlUsd": pnl }));
        }
        // 2. Genuine high-conviction alpha (t_stat > 6.0, high Sharpe): MUST survive 80 trials.
        for i in 0..40 {
            let pnl = if i % 10 == 0 { -0.20 } else { 0.85 };
            trade_lines.push(serde_json::json!({ "strategy": "true_alpha", "netPnlUsd": pnl }));
        }

        let lucky_net: f64 = (0..40).map(|i| if i % 4 == 0 { -0.52 } else { 0.34 }).sum();
        let alpha_net: f64 = (0..40)
            .map(|i| if i % 10 == 0 { -0.20 } else { 0.85 })
            .sum();
        let report = serde_json::json!({
            "strategies": [
                { "name": "lucky_overfit", "enabled": true, "closedTrades": 40, "wins": 30, "losses": 10, "netPnlUsd": lucky_net, "feesUsd": 0.0, "ordersRejected": 0 },
                { "name": "true_alpha", "enabled": true, "closedTrades": 40, "wins": 36, "losses": 4, "netPnlUsd": alpha_net, "feesUsd": 0.0, "ordersRejected": 0 }
            ],
            "tradeLines": trade_lines
        });
        fs::write(&report_path, serde_json::to_string(&report).unwrap()).unwrap();

        let gate = AcceptanceGate::default();
        let mut metrics = parse_stone_report(&report_path, &gate).unwrap();
        // Before multiple-testing control, BOTH pass naive single-test t >= 1.96.
        assert!(metrics.iter().all(|m| m.passed_gate));

        apply_multiple_testing_correction(&mut metrics, 80, &gate);
        let lucky = metrics
            .iter()
            .find(|m| m.strategy == "lucky_overfit")
            .unwrap();
        let alpha = metrics.iter().find(|m| m.strategy == "true_alpha").unwrap();

        assert!(
            !lucky.passed_gate,
            "lucky_overfit (t={:.2}, dsr={:.4}, q={:.4}) must be rejected under M=80 trials",
            lucky.t_stat, lucky.dsr_prob, lucky.bh_fdr_q
        );
        assert!(
            lucky
                .reject_reason
                .as_deref()
                .is_some_and(|r| r.starts_with("multiple_testing_")),
            "expected multiple_testing_* reject reason, got {:?}",
            lucky.reject_reason
        );
        assert!(
            alpha.passed_gate,
            "true_alpha must survive multiple-testing control, got {:?}",
            alpha.reject_reason
        );
        assert!(alpha.dsr_prob >= gate.min_dsr);
        assert!(alpha.bh_fdr_q <= gate.fdr_q);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rolling_oos_split_advances_disjoint_folds_across_cycles() {
        let dir = temp_dir("rolling_oos");
        let corpus = dir.join("corpus.jsonl");
        let mut content = String::new();
        for r in 0..15 {
            content.push_str(&format!(
                "{{\"k\":\"round\",\"ts\":{},\"m\":[]}}\n",
                r * 300_000
            ));
            content.push_str(&format!(
                "{{\"k\":\"spot\",\"ts\":{},\"a\":\"BTC\",\"p\":60000}}\n",
                r * 300_000 + 1000
            ));
        }
        fs::write(&corpus, content).unwrap();

        let mut folds = Vec::new();
        for cycle in 1..=3 {
            let train = dir.join(format!("train_{cycle}.jsonl"));
            let oos = dir.join(format!("oos_{cycle}.jsonl"));
            let fold = pipeline::split_corpus_rolling_oos(&corpus, &train, &oos, cycle)
                .unwrap()
                .expect("15-round corpus must yield rolling OOS fold");
            folds.push(fold);
        }
        assert_eq!(folds, vec![(6, 9), (9, 12), (12, 15)]);
        // Cycle 4+ must stay anchored on the unseen trailing fold (12, 15) and
        // NEVER wrap backward onto previously trained folds (6, 9).
        let train4 = dir.join("train_4.jsonl");
        let oos4 = dir.join("oos_4.jsonl");
        let fold4 = pipeline::split_corpus_rolling_oos(&corpus, &train4, &oos4, 4)
            .unwrap()
            .expect("cycle 4 OOS fold");
        assert_eq!(
            fold4,
            (12, 15),
            "cycle 4+ must not wrap back to previously trained fold (6, 9)"
        );
        // Verify 1-round purge gap: round 11 (ts = 11 * 300_000) is excluded from both train and OOS.
        let train4_txt = fs::read_to_string(&train4).unwrap();
        let oos4_txt = fs::read_to_string(&oos4).unwrap();
        assert!(
            !train4_txt.contains("3300000") && !oos4_txt.contains("3300000"),
            "boundary round 11 must be purged between train and OOS"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_execution_mode_seeds_emit_and_screen_honestly() {
        use crate::corpus::{CorpusProfile, MicroSnapshot, ParsedCorpus};
        use crate::genome::{ExecutionMode, PriceTimeWindow, StrategyGenome};
        use crate::screener::{screen_genome, taker_fee_per_share};
        use std::collections::{HashMap, HashSet};

        let seeds = seed_genomes();
        let modes: HashSet<ExecutionMode> = seeds.iter().map(|g| g.execution_mode).collect();
        assert!(modes.contains(&ExecutionMode::MakerHoldToSettlement));
        assert!(modes.contains(&ExecutionMode::MakerStepDownPassive));
        assert!(modes.contains(&ExecutionMode::TakerImpulseHold));

        let dir = std::env::temp_dir().join(format!("bk_miner_modes_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Verify emitted Lua, manifest, and blueprint for TakerImpulseHold and MakerStepDownPassive.
        let taker_seed = seeds
            .iter()
            .find(|g| g.execution_mode == ExecutionMode::TakerImpulseHold)
            .unwrap();
        let taker_pkg =
            emit_strategy_package(taker_seed, &dir, "-- test decimal", None, 999).unwrap();
        let taker_lua = fs::read_to_string(taker_pkg.dir.join("strategy.lua")).unwrap();
        assert!(taker_lua.contains("price = fmt_px(ask)"));
        assert!(taker_lua.contains("thesis_death_reversal_bps"));
        assert_eq!(sha256_hex(taker_lua.as_bytes()), taker_pkg.sha256);
        let taker_manifest: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(taker_pkg.dir.join("manifest.json")).unwrap())
                .unwrap();
        assert_eq!(taker_manifest["entry_maker"], serde_json::json!(false));
        assert!(taker_manifest["tunables"]["thesis_death_reversal_bps"].is_object());
        let taker_bp: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(taker_pkg.dir.join("blueprint.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(taker_bp["meta"]["entry_maker"], serde_json::json!(false));
        assert_eq!(taker_bp["meta"]["thesis_death"], serde_json::json!(true));

        let passive_seed = seeds
            .iter()
            .find(|g| g.execution_mode == ExecutionMode::MakerStepDownPassive)
            .unwrap();
        let passive_pkg =
            emit_strategy_package(passive_seed, &dir, "-- test decimal", None, 999).unwrap();
        let passive_lua = fs::read_to_string(passive_pkg.dir.join("strategy.lua")).unwrap();
        assert!(passive_lua.contains("maker_offset_ticks"));
        assert!(passive_lua.contains("price = fmt_px(limit_px)"));
        let passive_manifest: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(passive_pkg.dir.join("manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(passive_manifest["entry_maker"], serde_json::json!(true));
        assert!(passive_manifest["tunables"]["maker_offset_ticks"].is_object());

        // Verify screener deducts taker fee for TakerImpulseHold and enforces drop25 for MakerStepDownPassive.
        let mut outcomes = HashMap::new();
        outcomes.insert("tok_up".to_string(), 1.0);
        let snap = MicroSnapshot {
            slot: 1,
            time_left_sec: 90.0,
            asset: "ETH".to_string(),
            condition_id: "cond_1".to_string(),
            token_id: "tok_up".to_string(),
            is_up: true,
            best_bid: 0.50,
            best_ask: 0.51,
            mid: 0.505,
            obi: 0.1,
            obi_delta15: 0.0,
            mom_div_bps: 0.0,
            sr5_bps: 5.0,
            sr15_bps: 12.0,
            sr30_bps: 15.0,
            s_open_bps: 12.0,
            vol60_bps: 20.0,
            drop25: 0.02,
            range25: 0.03,
            avg25: 0.50,
            btc_sr15_bps: 12.0,
            eth_sr15_bps: 12.0,
            sol_sr15_bps: 10.0,
            btc_open_bps: 10.0,
            aligned_fav_cnt: 2,
        };
        let corpus = ParsedCorpus {
            profile: CorpusProfile {
                corpus_path: "test".to_string(),
                total_events: 1,
                rounds: 1,
                tokens: 1,
                settled_tokens: 1,
                snapshots: 1,
                regime_ticks: std::collections::BTreeMap::new(),
            },
            snapshots: vec![snap],
            outcomes,
        };
        let win = PriceTimeWindow {
            min_px: 0.40,
            max_px: 0.70,
            min_time_left: 30,
            max_time_left: 200,
            max_spread: 0.03,
        };
        let maker_g = StrategyGenome::base("m_base", "M", MarketRegime::MidRoundTrend, win);
        let mut taker_g = StrategyGenome::base("t_base", "T", MarketRegime::MidRoundTrend, win);
        taker_g.execution_mode = ExecutionMode::TakerImpulseHold;
        let mut passive_g = StrategyGenome::base("p_base", "P", MarketRegime::MidRoundTrend, win);
        passive_g.execution_mode = ExecutionMode::MakerStepDownPassive;
        passive_g.maker_offset_ticks = Some(2);

        let m_res = screen_genome(&maker_g, &corpus, 10.0);
        let t_res = screen_genome(&taker_g, &corpus, 10.0);
        let p_res = screen_genome(&passive_g, &corpus, 10.0);
        assert_eq!(m_res.trades, 1);
        assert_eq!(t_res.trades, 1);
        assert_eq!(p_res.trades, 1);
        assert!(taker_fee_per_share(0.51) > 0.0);
        assert!(
            t_res.net_pnl_usd < m_res.net_pnl_usd,
            "taker net PnL {} must be below 0%-fee maker {} due to spread + taker fee",
            t_res.net_pnl_usd,
            m_res.net_pnl_usd
        );
        assert!(
            p_res.net_pnl_usd > m_res.net_pnl_usd,
            "step-down passive maker net PnL {} must exceed top-of-book maker {} when filled",
            p_res.net_pnl_usd,
            m_res.net_pnl_usd
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn orthogonal_microstructure_factors_screen_and_emit_lua_identically() {
        use crate::corpus::{CorpusProfile, MicroSnapshot, ParsedCorpus};
        use crate::genome::{PriceTimeWindow, StrategyGenome};
        use crate::screener::screen_genome;
        use std::collections::HashMap;

        let seeds = seed_genomes();
        assert!(seeds.iter().any(|g| g.id == "mined_l2_obi_surge_maker"));
        assert!(seeds.iter().any(|g| g.id == "mined_l2_depth_sweep_taker"));
        assert!(
            seeds
                .iter()
                .any(|g| g.id == "mined_mom_div_inflection_maker")
        );

        let win = PriceTimeWindow {
            min_px: 0.40,
            max_px: 0.70,
            min_time_left: 30,
            max_time_left: 200,
            max_spread: 0.04,
        };
        let mut g = StrategyGenome::base(
            "mined_ortho_test",
            "Ortho",
            MarketRegime::MidRoundTrend,
            win,
        );
        g.min_obi_delta15 = Some(0.18);
        g.min_mom_div_bps = Some(4.5);

        let dir = temp_dir("ortho_factors");
        let pkg = emit_strategy_package(&g, &dir, "-- test decimal", None, 123).unwrap();
        let lua = fs::read_to_string(pkg.dir.join("strategy.lua")).unwrap();
        assert!(lua.contains("obi_delta15 >= 0.180"));
        assert!(lua.contains("mom_div >= 4.50"));
        assert!(lua.contains("local function obi_delta("));
        assert!(lua.contains("local mom_div = sr5 - 0.5 * sr30"));

        let mut outcomes = HashMap::new();
        outcomes.insert("tok_pass".to_string(), 1.0);
        outcomes.insert("tok_fail".to_string(), 1.0);
        let base_snap = MicroSnapshot {
            slot: 1,
            time_left_sec: 100.0,
            asset: "BTC".to_string(),
            condition_id: "cond_pass".to_string(),
            token_id: "tok_pass".to_string(),
            is_up: true,
            best_bid: 0.55,
            best_ask: 0.57,
            mid: 0.56,
            obi: 0.30,
            obi_delta15: 0.22,
            mom_div_bps: 6.0,
            sr5_bps: 10.0,
            sr15_bps: 10.0,
            sr30_bps: 8.0,
            s_open_bps: 10.0,
            vol60_bps: 20.0,
            drop25: 0.0,
            range25: 0.02,
            avg25: 0.55,
            btc_sr15_bps: 10.0,
            eth_sr15_bps: 8.0,
            sol_sr15_bps: 8.0,
            btc_open_bps: 10.0,
            aligned_fav_cnt: 2,
        };
        let mut fail_snap = base_snap.clone();
        fail_snap.condition_id = "cond_fail".to_string();
        fail_snap.token_id = "tok_fail".to_string();
        fail_snap.obi_delta15 = 0.05; // below 0.18
        fail_snap.mom_div_bps = 2.0; // below 4.5

        let corpus = ParsedCorpus {
            profile: CorpusProfile {
                corpus_path: "test".to_string(),
                total_events: 2,
                rounds: 1,
                tokens: 2,
                settled_tokens: 2,
                snapshots: 2,
                regime_ticks: std::collections::BTreeMap::new(),
            },
            snapshots: vec![base_snap, fail_snap],
            outcomes,
        };
        let res = screen_genome(&g, &corpus, 10.0);
        assert_eq!(
            res.trades, 1,
            "only snapshot meeting both obi_delta15 and mom_div_bps should match"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
