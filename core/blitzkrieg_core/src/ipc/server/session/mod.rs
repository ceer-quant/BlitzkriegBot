//! Accept loop and per-connection session wiring (issue #780: split out of
//! the parent module; pure move).

use super::*;

/// Run the UDS server until the shutdown oneshot fires or a signal arrives.
///
/// #841: the market plugins are linked and registered ONLY by the composition
/// root (core/blitzkrieg_launcher) — this server RECEIVES the registry instead
/// of compiling them in. The caller's registry is the whole compiled-in plugin
/// face of this boot: boot enablement, multi-plugin data planes and the IPC
/// readouts all resolve against it.
pub async fn run(
    socket_path: String,
    mut config: CoreConfig,
    tick_ms: u64,
    shutdown: oneshot::Receiver<()>,
    registry: crate::market::registry::MarketPluginRegistry,
) -> anyhow::Result<()> {
    // 任务二 1-3: 启动时间线 — 从 server::run 入口到 IPC 监听就绪，用于定位
    // 面板首屏空白是否在内核 boot 阶段。
    let boot_start = now_ms();
    eprintln!("blitzkrieg-core: boot start t={boot_start}");
    // Event plumbing: Core -> mpsc -> single JSON serialization into Arc<str>
    // -> zero-copy broadcast to every connected IPC session.
    let (evt_tx, mut evt_rx) = mpsc::unbounded_channel::<Event>();
    let (bus_tx, _) = broadcast::channel::<BroadcastFrame>(512);
    {
        let bus_tx = bus_tx.clone();
        tokio::spawn(async move {
            while let Some(ev) = evt_rx.recv().await {
                if let Some(frame) = BroadcastFrame::from_event(ev) {
                    let _ = bus_tx.send(frame);
                }
            }
        });
    }

    // 进化引擎的两个开关：`kernel_meta` 是家（`.env` 的 `SHADOW_*` 只是旧部署
    // 的回退）。必须在 Core 构造前读 —— 它们决定引擎启动时是否 scaffolding。
    //
    // issue #46（fail-closed）：`AccountRiskDb` 打开失败或 `kernel_meta` 读取
    // 失败不得静默回退 `.env` 拼写——那样会让内核在 operator 不察觉的
    // 情况下以旧键启动，而与之对齐的主 boot 路径（下方的
    // `open_account_risk_db`）是拒绝启动的。打开/读取失败一律 `?` 向上
    // 抛结构化错误；只有主键缺失（`Ok(None)`）才不是失败，那时再沿用
    // env 拼写。
    let meta_db_path = crate::db::default_db_path();
    let meta_db = crate::risk::account_store::AccountRiskDb::open(&meta_db_path).map_err(|e| {
        anyhow::anyhow!(
            "account risk DB open failed at {} ({e}) — refusing to boot \
                 (fail-closed: kernel metadata store cannot be read; the env spelling \
                 is not a fallback — issue #46)",
            meta_db_path.display()
        )
    })?;
    let raw = meta_db
        .load_kernel_meta(crate::risk::account_store::SHADOW_ENABLED_META)
        .map_err(|e| {
            anyhow::anyhow!(
                "kernel meta `shadow_enabled` read failed ({e}) — refusing to boot \
                 (fail-closed: env fallback is retired — issue #46)"
            )
        })?;
    if let Some(raw) = raw {
        match raw.trim() {
            "true" => {
                if config.low_spec_mode && !config.shadow_evolution_enabled {
                    eprintln!(
                        "blitzkrieg-core: low-spec profile kept shadow_evolution OFF \
                         (ignoring kernel_meta shadow_enabled=true to protect core.lock; \
                         override via BK_RESOURCE_PROFILE=standard or --shadow-evolution)"
                    );
                } else {
                    config.shadow_evolution_enabled = true;
                }
            }
            "false" => config.shadow_evolution_enabled = false,
            other => eprintln!(
                "blitzkrieg-core: WARNING: kernel_meta shadow_enabled=`{other}` is not \
                 true/false — the env spelling stands"
            ),
        }
    }
    let raw = meta_db
        .load_kernel_meta(crate::risk::account_store::SHADOW_AUTO_EVOLVE_META)
        .map_err(|e| {
            anyhow::anyhow!(
                "kernel meta `shadow_auto_evolve` read failed ({e}) — refusing to boot \
                 (fail-closed: env fallback is retired — issue #46)"
            )
        })?;
    if let Some(raw) = raw {
        match raw.trim() {
            "true" => {
                config
                    .shadow_evolution_tuning
                    .get_or_insert_with(Default::default)
                    .auto_evolve = Some(true)
            }
            "false" => {
                config
                    .shadow_evolution_tuning
                    .get_or_insert_with(Default::default)
                    .auto_evolve = Some(false)
            }
            other => eprintln!(
                "blitzkrieg-core: WARNING: kernel_meta shadow_auto_evolve=`{other}` is not \
                 true/false — the env spelling stands"
            ),
        }
    }
    let stored_heartbeat = meta_db
        .load_settings()
        .ok()
        .and_then(|all| {
            all.get(crate::store::DEFAULTS_ACCOUNT_ID)
                .and_then(|m| m.get(crate::risk::account_store::POLYMARKET_HEARTBEAT_META))
                .cloned()
        })
        .or_else(|| {
            meta_db
                .load_kernel_meta(crate::risk::account_store::POLYMARKET_HEARTBEAT_META)
                .ok()
                .flatten()
        });
    if let Some(raw) = stored_heartbeat {
        match raw.trim() {
            "true" => crate::db::credentials::sync_heartbeat_env(true),
            "false" => crate::db::credentials::sync_heartbeat_env(false),
            other => eprintln!(
                "blitzkrieg-core: WARNING: stored polymarket_heartbeat_enabled=`{other}` is not \
                 true/false — the env spelling stands"
            ),
        }
    }

    // issue #1199 PR-2: the database opens BY DEFAULT. The path comes from
    // `db::default_db_path` — the SAME resolver the launcher's one-shot
    // import uses — so the file the import fills is the file the kernel
    // reads (the split brain that froze the default deployment's DB is dead:
    // the launcher imported into the default path while the session only
    // opened an explicit `BLITZKRIEG_DB_PATH`, so the panel's edits fell
    // back to .env while the DB sat unread). A failure to open is
    // FAIL-CLOSED for BOTH spellings (issue #1189 §5 posture, extended):
    // the kernel refuses to run rather than silently trading on the env
    // fallback while the operator believes the DB is authoritative. The
    // error text distinguishes the two causes — an explicit path that will
    // not open vs. the default path that cannot be created.
    //
    // issue #1199 R2: the DEFAULT spelling is install-root anchored (the exe's
    // ancestors — the #380 convention), so the same binary resolves the SAME
    // database from any cwd: a cwd-relative default used to create a NEW empty
    // database in whatever directory the operator launched from (the empty-DB
    // split brain — the panel then read/wrote the empty file while the
    // deployment's real database sat unread). An explicit relative
    // `BLITZKRIEG_DB_PATH` stays honoured verbatim (the operator's spelling is
    // their choice); only the default is anchored.
    //
    // issue #1199 第六轮（操作者裁决 2026-11-14）：这条路径在 `Core::new`
    // **之前**解析并写进 `config.db_path` —— 装配以它打开 `SqliteStore`（
    // 唯一持久化后端，`.env` 只读），打开失败在装配里 fail-closed。
    let explicit_db = std::env::var(crate::db::DB_PATH_ENV)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let db_path = crate::db::default_db_path();
    config.db_path = Some(db_path.clone());
    if config.startup_entry_warmup_ms == 0 {
        config.startup_entry_warmup_ms = std::env::var("BK_STARTUP_WARMUP_MS")
            .ok()
            .and_then(|v| v.trim().parse::<i64>().ok())
            .filter(|&v| v >= 0)
            .unwrap_or(crate::service::STARTUP_ENTRY_WARMUP_MS_DEFAULT);
    }
    if config.startup_entry_warmup_ms > 0 {
        eprintln!(
            "blitzkrieg-core: startup entry warmup armed for {} ms (exits unaffected; override via BK_STARTUP_WARMUP_MS)",
            config.startup_entry_warmup_ms
        );
    }
    if let Ok(raw) = std::env::var("BK_MAKER_ENTRY_STALE_TTL_MS")
        && let Ok(v) = raw.trim().parse::<i64>()
        && v >= 0
    {
        config.maker_entry_stale_ttl_ms = v;
    }
    if let Ok(raw) = std::env::var("BK_MAKER_ENTRY_MAX_DRIFT")
        && let Ok(v) = raw.trim().parse::<rust_decimal::Decimal>()
        && v >= rust_decimal::Decimal::ZERO
    {
        config.maker_entry_max_drift = v;
    }
    if config.maker_entry_stale_ttl_ms > 0
        || config.maker_entry_max_drift > rust_decimal::Decimal::ZERO
    {
        eprintln!(
            "blitzkrieg-core: single-leg maker adverse-selection guard armed (stale_ttl={}ms max_drift={}; overrides: BK_MAKER_ENTRY_STALE_TTL_MS / BK_MAKER_ENTRY_MAX_DRIFT)",
            config.maker_entry_stale_ttl_ms, config.maker_entry_max_drift
        );
    }
    if config.venue_supported_round_secs.is_empty() {
        config.venue_supported_round_secs = registry.supported_round_secs_by_venue();
    }
    if config.venue_feed_sources.is_empty() {
        config.venue_feed_sources = registry.feed_sources_by_venue();
    }
    let mut core = Core::new(config.clone());
    // issue #1199 R2: was this database file ALREADY on disk before the open?
    // A `false` here means this boot CREATED the file (and possibly its
    // parent directory) — the fact the empty-database WARN must name, so
    // "the panel is about to read and write a brand-new empty database" is
    // never silent (the split-brain root: a cwd-relative default used to
    // create a NEW empty database in whatever directory the operator
    // launched from, while the deployment's real database sat elsewhere).
    let db_file_preexisted = db_path.exists();
    let db_parent_preexisted = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.is_dir())
        .unwrap_or(true);
    if let Err(e) = core.open_account_risk_db(db_path.clone()) {
        return Err(anyhow::anyhow!(match explicit_db {
            Some(_) => format!(
                "account risk DB open failed at {e} — refusing to boot (fail-closed: \
                 fix {env} or point it at a writable file; the env fallback is retired — \
                 issue #1199)",
                env = crate::db::DB_PATH_ENV
            ),
            None => format!(
                "account risk DB open failed at the default path {} ({e}) — refusing to \
                 boot (fail-closed: the default database could not be created or opened — \
                 fix the path or permissions; the env fallback is retired — issue #1199)",
                db_path.display()
            ),
        }));
    }
    core.apply_canonical_baseline_on_boot();
    // 操作者裁决 2026-11-14（#1199 第六轮）：UI 提交的凭证住在加密的
    // `kernel_meta.credential.*` 行里；执行器在 boot 时一次性读进程环境，
    // 所以这里把行注入进程环境（仅内存——绝不写任何文件）。SQL 行压过
    // env 拼写；主键缺失/损坏时 env 拼写原样保留并大声报警。
    if let Some(db) = core.account_risk_db_handle() {
        crate::db::credentials::inject_credentials_into_process_env(&db);
        // 通知告警配置的落盘回读：`notify.set` 把通道开关/冷却/chat/user/base
        // 写进 `account_settings`，token 写进加密 `kernel_meta.credential.*`
        // 并由上一行注入进程环境。这里用同一份落盘值重建 dispatcher，否则
        // UI 保存的配置在重启后只剩 env 拼写。没有任何落盘键时保持 env 原样
        // （首次启动，或从未打开过设置页）。
        match db.load_settings() {
            Ok(all) => {
                let secrets = crate::notify::NotifySecrets::from_process_env();
                // `default` is the legacy scope the first cut of `notify.set`
                // wrote to; reading it as a second choice keeps an already
                // saved config alive across this change. New writes go to the
                // reserved `defaults` scope only.
                let restored = [crate::notify::NOTIFY_SETTINGS_ACCOUNT, "default"]
                    .iter()
                    .filter_map(|account| all.get(*account))
                    .find_map(|saved| {
                        crate::notify::notify_config_update_from_settings(saved, &secrets)
                    });
                if let Some(update) = restored {
                    let status = core.notify_dispatcher().apply_config(update);
                    eprintln!(
                        "blitzkrieg-core: notify config restored from store \
                         (enabled={:?}, mounted={:?})",
                        status.enabled_plugins, status.mounted_plugins
                    );
                }
            }
            // The store is the authority; a read failure must not pass as
            // "nothing was saved". Fall back to the env spelling loudly.
            Err(e) => eprintln!(
                "blitzkrieg-core: WARNING notify config restore skipped — \
                 account_settings read failed ({e}); the env spelling stands"
            ),
        }
    }
    // issue #1199 R2: the empty-database WARN. The open above now ALWAYS runs
    // (the default path resolves against the install root, so it is the same
    // file from any cwd); when the file carries no data at all — zero
    // `account_risk` rows AND no `import_v1` marker — the operator must hear
    // that the panel's reads and writes are about to land in an EMPTY
    // database. A database that already holds data stays silent (this is a
    // boot-shape fact, not a per-boot alarm).
    if !db_file_preexisted || core.account_risk_db_is_empty() {
        let created = if !db_file_preexisted {
            if db_parent_preexisted {
                format!("created {}", db_path.display())
            } else {
                format!(
                    "created {} (and its parent directory — the install-root default \
                     resolved to a directory that did not exist yet)",
                    db_path.display()
                )
            }
        } else {
            format!("opened {}", db_path.display())
        };
        eprintln!(
            "blitzkrieg-core: WARNING 风控库为空 — {created}; 面板读写将落此库 \
             (account_risk 零行、无 import_v1 导入标记)；旧 env 数据请用导入器 \
             (db_import, import_v1)"
        );
    }
    eprintln!(
        "blitzkrieg-core: core constructed t={} dt={} ms",
        now_ms(),
        now_ms().saturating_sub(boot_start)
    );
    core.set_event_sink(evt_tx);
    core.restore_persisted_extensions().await;
    // Crash recovery FIRST: rebuild tracked orders from the durable log so any
    // order still resting at the venue is known (and thus cancellable) rather
    // than becoming an orphan. Done before the engine/feeds start.
    let recovered = core.restore_orders();
    if recovered > 0 {
        eprintln!("blitzkrieg-core: restored {recovered} live order(s) from the order log");
    }
    // Then rebuild the OPEN position book, so a restart keeps valuing and
    // exit-managing positions that were already filled before the restart.
    // Fail-closed: if the closed-trade id tail cannot be read, we refuse to
    // restore positions (and reset the id counter) — the operator must
    // reconcile before new ids are issued.
    let recovered_pos = match core.restore_positions() {
        Ok(n) => n,
        Err(e) => anyhow::bail!("failed to read closed-trade id history at boot: {e:?}"),
    };
    if recovered_pos > 0 {
        eprintln!(
            "blitzkrieg-core: restored {recovered_pos} open position(s) from the position log"
        );
    }
    // Enable off-lock background persistence after crash recovery so disk fsync
    // and SQLite position writes never block Core's mutex on the hot path.
    core.enable_async_persistence();
    // Seed the simulated principal in every mode that settles locally.
    //
    // This site is why `Mode` is an enum and not a `readonly: bool`: as an `==`
    // comparison against `Dry` it was invisible to the compiler, so ReadOnly
    // silently started with a zero balance, reported a seed it did not have
    // (`BalanceResult::seed` was updated separately), and rejected every entry
    // with INSUFFICIENT_FUNDS. Behaviourally that made read-only look like a
    // broken dry mode rather than a promise — the local-settlement guarantee was
    // in place, the ledger it settles into was not.
    //
    // SKIPPED when a durable cash journal replayed inside `Core::new`
    // (`config.ledger_journal_dir` set and at least one journal file on
    // disk): the boot balance is the replayed trail then, and re-seeding
    // here would overwrite it — the exact fault the journal exists to fix
    // (a restart must not vaporize the盈亏 history).
    if config.mode.settles_locally() && !core.boot_replayed_journal() {
        core.set_balance(config.dry_seed_balance);
    }

    // Market plugins: the registry arrives from the composition root
    // (core/blitzkrieg_launcher, #841) — the core drives its components
    // through the market seam without naming any venue.
    // E27 (§8.2): registration at the composition root MUST happen before
    // `install_engine` runs here — it loads and enables strategies, and the
    // startup `--enable-strategy` request and both IPC handshake sites judge
    // against the same declaration snapshot. `None` would leave the handshake
    // inert.
    // The enablement chain resolves here — four layers, first non-empty wins:
    // 1. an explicit `--market-plugin` flag — everything else is ignored
    //    (replays and the corpus baselines pin their plugin this way);
    // 2. 绑定即启用: the account book's venue bindings — adding a venue's API
    //    account IS enabling that venue's plugin; ANY derived set outranks the
    //    persisted cell, which the boot then retires (migration, one INFO
    //    line, inside `boot_enablement`);
    // 3. the persisted cell (the old market.plugin.set write) — kept alive
    //    only while NO binding speaks;
    // 4. first-registered — inside `active_market_plugins`, the historical
    //    fallback.
    let mut plugin = config.market_plugin.clone();
    if plugin.is_none() {
        // Multi-plugin data plane: the value is a comma-separated list
        // ("polymarket,kalshi"; a single name is the historical form). A cell
        // naming ANY plugin that is not compiled in is refused as a whole
        // (same posture as the single-value cell — a stale entry must not
        // silently boot half a data plane), falling back to the next layer.
        let cell = core
            .store
            .as_deref()
            .and_then(|store| {
                crate::runtime_config::load_market_plugin_from(store)
                    .ok()
                    .flatten()
            })
            .filter(|cell| {
                let names = crate::market::parse_plugin_list(&cell.plugin);
                !names.is_empty() && names.iter().all(|n| registry.get(n).is_some())
            });
        if let Some(cell) = &cell {
            eprintln!(
                "blitzkrieg-core: market plugin '{}' (persisted UI setting, \
                 SQLite kernel_meta.runtime_config_json; an explicit --market-plugin and the \
                 accounts' venue bindings outrank it)",
                cell.plugin
            );
        } else {
            // A cell that loaded but did not arm (all-commas junk or an
            // unregistered name) keeps its historical refusal warning — the
            // operator wrote SOMETHING and must hear why it did not apply.
            if let Some(raw) = core
                .store
                .as_deref()
                .and_then(|store| {
                    crate::runtime_config::load_market_plugin_from(store)
                        .ok()
                        .flatten()
                })
                .map(|c| c.plugin)
                .filter(|v| !crate::market::parse_plugin_list(v).is_empty())
            {
                eprintln!(
                    "blitzkrieg-core: persisted market plugin '{}' is not fully compiled in — \
                     the cell is ignored (falling back to the flag/bindings/first-registered)",
                    raw
                );
            }
        }
        // The chain resolves through the shared `boot_enablement` — the same
        // function the readout re-derives with, so `market.plugin.get` can
        // never disagree with this boot: it returns the cell value (layer 3),
        // the DERIVED BINDING SET (layer 2 — the spec every venue's data
        // plane mounts from), or lets the fallback resolution run (layer 4).
        let (resolved, source) =
            crate::market::boot_enablement(&core, &registry, None, cell.as_ref());
        plugin = resolved;
        if source == crate::market::PluginEnableSource::Accounts {
            let venues = crate::market::derived_venue_set(&core);
            eprintln!(
                "blitzkrieg-core: market plugins {venues:?} enabled from the accounts' \
                 venue bindings (绑定即启用) — market.plugin.set is refused while this \
                 derivation is live"
            );
        }
    }
    let actives = crate::market::active_market_plugins(&registry, plugin.as_deref());
    // Strategy handshake, multi-plugin: EVERY selected plugin's declaration is
    // snapshotted and a strategy loads when ANY ONE active plugin can serve
    // it — a venue the strategy cannot serve must not block the venues it
    // can. An empty list (backtester, market-free builds) leaves the
    // handshake inert.
    core.set_plugin_modes(
        actives
            .iter()
            .map(|p| crate::compat::PluginModes::for_plugin(p.as_ref()))
            .collect(),
    );

    if config.engine_enabled {
        // A refusal here (the #265 startup self-check: an explicit
        // `--enable-strategy` that resolved to nothing) ends the boot BEFORE
        // the socket is bound or a feed is started — the failure mode is a
        // kernel that looks healthy and trades none of what it was told to run.
        if let Err(why) = config.install_engine(&mut core) {
            anyhow::bail!("{why}");
        }
        // The accounts source's strategy assignments, applied at boot: every
        // account with a non-empty strategies key gets those scopes
        // instantiated AND enabled (assignment IS enablement). The one-time
        // migration materializes the default account's implicit enabled set
        // into the SQLite `account_settings.strategies` row
        // (`accounts/persist.rs:966-984`), after which that row is the only truth
        // (empty = the account runs nothing). Production-only: the replay/
        // backtest boot goes through `install_engine` alone and its
        // single-default book stays byte-identical (the exit-economics
        // baseline).
        let migrated = core
            .apply_account_strategy_assignments_at_boot()
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        if !migrated.is_empty() {
            eprintln!(
                "blitzkrieg-core: strategy assignment migration — the default account now \
                 explicitly runs {:?} (account_settings.strategies row; empty assignments mean a \
                 strategy-less account, there is no inherit)",
                migrated
            );
        }
        core.apply_hedge_config_to_engine();
        for name in &config.disabled_strategies {
            let _ = core.set_strategy_enabled(name, false);
        }
        {
            let hc = core.hedge_config();
            let enabled_profiles: Vec<&str> = hc
                .profiles
                .iter()
                .filter(|p| hc.enabled && p.enabled)
                .map(|p| p.name.as_str())
                .collect();
            eprintln!(
                "blitzkrieg-core: hedge config applied at boot (enabled={} profiles={:?} maxOrderNotionalUsd={} maxPairCost={} minLegPrice={})",
                hc.enabled,
                enabled_profiles,
                hc.max_order_notional_usd,
                hc.max_pair_cost,
                hc.min_leg_price
            );
        }
        eprintln!("blitzkrieg-core: self-driving engine enabled");
    }
    let ui_cache_ttl_ms =
        i64::try_from(config.performance.ui_polling_interval_ms.max(100)).unwrap_or(i64::MAX);
    let read_cache = Arc::new(ReadCache::with_ttl_ms(ui_cache_ttl_ms));
    read_cache.set_ready_meta(ReadyMeta {
        mode: core.mode(),
        started_at_ms: core.started_at_ms(),
    });
    let core = Arc::new(AsyncMutex::new(core));

    // The env-file watcher (operator ruling 2026-11-08): an EXTERNAL hand
    // edit of the cockpit families in `.env` re-derives the working copies
    // within one poll — a hand edit is a first-class write, never a silent
    // no-op. 2s mtime poll, dependency-free; the derived changes carry the
    // audit line so the operator sees what their edit did. (The re-derive
    // itself is the env-carrier backend's freshness mechanism — see the
    // carrier asymmetry note below.)
    //
    // issue #1199 (the watcher asymmetry): with the SQLite store open the DB
    // is the cockpit carrier, so the cockpit re-derive is DISABLED — back
    // when runtime verbs still rewrote `.env` (an account toggle, a
    // credential save — they all rewrote the same file), an unrelated write
    // re-derived the cockpit working copies FROM THE FILE and clobbered the
    // DB-sourced values with stale keys. Since 操作者裁决 2026-11-14 the
    // kernel never writes `.env`, so only an operator hand edit moves the
    // mtime now; the asymmetry stays because the clobber would still happen
    // on that hand edit. The
    // execution-policy reload stays: POLICY_* keys are resolved SQL-first
    // (SQL outranks the file), and the reload is a pure re-read (no clobber
    // of DB-sourced state) — its carrier is SQLite, the env edit only
    // triggers the re-derive.
    if let Some(watch_path) = core
        .lock()
        .await
        .cockpit_env_path()
        .map(std::path::Path::to_path_buf)
    {
        let core = core.clone();
        tokio::spawn(async move {
            let mut last = std::fs::metadata(&watch_path)
                .and_then(|m| m.modified())
                .ok();
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                let cur = std::fs::metadata(&watch_path)
                    .and_then(|m| m.modified())
                    .ok();
                if cur.is_some() && cur != last {
                    last = cur;
                    let mut c = core.lock().await;
                    // The cockpit re-derive is the env-carrier backend's
                    // freshness mechanism only (see the note above).
                    if c.cockpit_env_rederive_allowed() {
                        match c.refresh_cockpit_from_env_file() {
                            Ok(applied) if !applied.is_empty() => {
                                tracing::info!(
                                    target: "risk",
                                    "cockpit config re-derived from the env file \
                                    (external edit): {}",
                                    applied.join("; ")
                                );
                            }
                            Ok(_) => {}
                            Err(e) => {
                                tracing::warn!("cockpit env-file watch: re-derive failed: {e}")
                            }
                        }
                    }
                    // Same external edit: execution_policy's POLICY_* keys are
                    // resolved SQL-first (`load_for_reload_with_sql`). While a
                    // SQL row exists, a hand edit of the `.env` POLICY_* keys
                    // does NOT take effect — SQL outranks the file. This reload
                    // re-resolves through that priority so a SQL-driven change
                    // lands without a restart; the policy carrier IS SQLite
                    // (no `.env` write face), so this runs regardless of the
                    // cockpit carrier.
                    if let Err(e) = c.reload_execution_policy() {
                        tracing::warn!(
                            "execution_policy env-file watch: reload failed ({e}); \
                             the in-memory policy stands until the next write or restart"
                        );
                    }
                }
            }
        });
    }

    // 任务二 1-3: the NTP clock-offset probe. PRODUCTION-ONLY (the same
    // structural posture as `apply_account_strategy_assignments_at_boot`):
    // this block lives in `server::run`, which the replay/backtest driver
    // NEVER enters — a replay touches no NTP socket. The empty host (the
    // documented `--ntp-host ""` spelling) spawns ZERO tasks via
    // `should_spawn_ntp`; interval 0 likewise. The measurement loop runs on
    // its own thread (blocking UDP, 1.5 s timeout worst case) and only takes
    // the core lock for the instant it reports one result.
    {
        let ntp_host = config.ntp_host.clone();
        let ntp_interval = config.ntp_interval_secs;
        if crate::probe::should_spawn_ntp(&ntp_host) && ntp_interval > 0 {
            let core = core.clone();
            // The probe thread has no reactor: capture the Handle HERE (we are
            // inside the async runtime) and spawn through it from the closure.
            let rt = tokio::runtime::Handle::current();
            crate::probe::spawn_loop(
                ntp_host,
                ntp_interval,
                std::sync::Arc::new(move |offset| {
                    // Fire-and-forget: the probe never blocks trading on NTP.
                    let core = core.clone();
                    rt.spawn(async move {
                        let mut c = core.lock().await;
                        c.note_ntp_offset(offset, now_ms());
                    });
                }),
            );
            eprintln!("blitzkrieg-core: NTP clock-offset probe started (every {ntp_interval}s)");
        }
    }

    // The data plane's runtime handle: feeds/discovery mount THROUGH this
    // host, at boot AND later (account.venue.set re-binding an account to a
    // venue whose plugin never booted mounts that venue's components here —
    // the runtime half of 绑定即启用; see `enable_venue_at_runtime`).
    // The boot-resolved data-plane shape the venue.set write consults: the
    // mount flags and the already-mounted (venue, duration) discovery pairs
    // (idempotence guard) — the global family per boot plugin, plus every
    // account `rounds` row (轮次多族's boot instance pool).
    let account_families: Vec<crate::account::Account> = core
        .lock()
        .await
        .accounts()
        .account_list()
        .into_iter()
        .cloned()
        .collect();
    let data_plane = DataPlaneRuntime::at_boot(&config, &actives, &account_families, &registry);

    // RFC-661 M2: the feed_source reuse plane. The cell lives on the data
    // plane (`at_boot` seeded it with the boot-ACTIVE consumers' declared
    // edges — an inactive plugin registers nothing); the concrete host gets
    // an Arc-shared clone below so its `on_round_markets` fan-out reads the
    // same edges the mount path writes. `mounts` counts every REUSED-stream
    // mount attempt — the falsifiable claim「上游连接一份」reads it (one per
    // source stream, N consumers notwithstanding). A later runtime bind
    // appends its edge through `enable_venue_at_runtime` on the SAME cell.
    {
        let feed_reuse = data_plane.feed_reuse().expect("boot installs the cell");
        let declared_edges = DataPlaneRuntime::declared_feed_edges(&actives, &registry);
        if !declared_edges.is_empty() {
            let edges = feed_reuse.edges.read().expect("feed reuse edges").clone();
            eprintln!(
                "blitzkrieg-core: feed_source reuse active — upstream stream(s) of {:?} \
                 also feed(s) {:?}",
                edges
                    .iter()
                    .map(|e| e.source.as_str())
                    .collect::<std::collections::BTreeSet<_>>(),
                edges
                    .iter()
                    .map(|e| e.consumer.as_str())
                    .collect::<Vec<_>>(),
            );
        }
    }

    // B2 (轮次多族 软卸): the discovery poll-output gate, installed on the
    // CONCRETE CoreHost before it erases into the trait object. Every
    // extension discovery funnels through `CoreHost::on_round_markets`; from
    // here on, a batch whose (venue, duration) family no account declares
    // (and the global family does not cover) is dropped at the host — the
    // soft-unloaded instance keeps polling, its output never reaches the
    // engine. The closure carries the data plane's gauge + active-family
    // computation and the Core handle.
    let concrete_host = {
        let h = crate::market::host::CoreHost::new(core.clone());
        // Untagged round lists (legacy corpora / Node bridge) route their
        // orderbook subscription to the active plugin — the historical
        // single-plugin behaviour, resolved at assembly instead of hardcoded.
        h.set_active_plugin(actives[0].name());
        {
            let gate_core = core.clone();
            let gate_plane = data_plane.clone();
            h.set_poll_admission(std::sync::Arc::new(move |markets: Vec<_>| {
                let core = gate_core.clone();
                let plane = gate_plane.clone();
                // The gate is async now: no std Mutex is held while it awaits
                // the Core lock (host.rs releases it before calling this
                // closure), and there is no `block_in_place` at all — so no
                // worker convoy and no `current_thread` panic surface (#24).
                Box::pin(async move { plane.admit_poll_batch(&core, &markets).await })
            }));
        }
        h
    };
    // The trait-erased handle every feed/discovery/session share. It carries
    // no own-plugin identity ("" = legacy all-take on the scoped settlement
    // drains) but re-sees the SHARED active-plugin cell set above — the
    // untagged-order owner — through the Arc; the executor loop below
    // additionally names each handle with `for_plugin`.
    let host: Arc<dyn blitzkrieg_market_api::MarketHost> = Arc::new(concrete_host.clone());

    // RFC-661 M2: the fan-out rides the CONCRETE host (every clone shares the
    // cell — the same Arc shape as poll_admission), so the upstream feed's
    // pushes and every later runtime mount re-see the same edges. The cell is
    // the DATA PLANE's (the runtime mount path writes through the same
    // Arc-shared edges; this clone makes the host's fan-out read them).
    concrete_host.set_feed_reuse(
        data_plane
            .feed_reuse()
            .expect("boot installs the cell")
            .clone(),
    );
    concrete_host.enable_book_coalescing(config.performance.book_coalesce_ms);

    // P4: Rust-native feeds. Start the Chainlink 60s TWAP reference feed now
    // (symbols known at boot); the orderbook subscriptions are added when
    // `engine.markets` arrives (from Node) or from Rust-native round discovery below.
    //
    // Multi-plugin data plane: EVERY selected plugin's feed starts (each on the
    // shared CoreHost — the Core lock just queues the pushes). Tokens stay
    // per-plugin: each feed only ever receives the tokens its own venue reports.
    //
    // RFC-661 M2 (feed_source 复用管道): a plugin that declares `feed_source`
    // owns NO upstream of its own — its feed/discovery never start (the host's
    // fan-out re-registers the source's batches under its venue identity). The
    // SOURCE's own feed start bumps the reuse mount counter: the falsifiable
    // claim「上游连接一份」reads this counter (one mount per upstream stream,
    // no matter how many consumers enable). A consumer-only enablement (source
    // inactive at boot) mounts the source's DATA plane through the same loop
    // — the source's executor stays out of `actives`, so execution never
    // starts (数据消费与执行启用解耦).
    // RFC-661 M2: the source venues this boot's actives declare as their feed
    // upstream (compiled-in only) — the streams the reuse pipeline must mount
    // EXACTLY once across both the feed and the discovery walks below. Read
    // once here so the two walks agree on what "reused" means.
    let reused_sources: std::collections::BTreeSet<String> = actives
        .iter()
        .filter_map(|p| p.feed_source())
        .filter(|src| registry.get(src).is_some())
        .map(str::to_string)
        .collect();
    if config.feed_ws_enabled {
        let cfg = blitzkrieg_market_api::DataFeedConfig {
            spot_assets: config.spot_assets.clone(),
        };
        // RFC-661 M2: a consumer's own feed NEVER starts (its upstream is the
        // source's stream — a second feed would be the second connection the
        // reuse pipeline exists to prevent). The mounts this boot owes: every
        // active plugin's own feed (consumers skipped), PLUS the source's feed
        // when NO consumer's source is among the actives (consumer-only boot —
        // the data plane is self-sufficient, the executor is not invited).
        // The source is resolved through the DECLARED edges only — a plugin
        // whose feed_source names nothing compiled-in keeps its own feed.
        let feeds_to_start = select_boot_feeds(
            &actives,
            &reused_sources,
            &registry,
            !config.spot_assets.is_empty(),
        );
        // Mount-count discipline: every mount attempt of a REUSED stream
        // (a source some consumer declares) counts once — N consumers of the
        // same source still read 1. The consumer's own (skipped) start never
        // counts: it must not exist.
        let reuse = data_plane.feed_reuse().expect("boot installs the cell");
        for p in &feeds_to_start {
            if reused_sources.contains(p.name()) {
                reuse
                    .mounts
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            if let Some(feed) = p.data_feed() {
                if let Err(e) = feed.start(host.clone(), cfg.clone(), Vec::new()).await {
                    eprintln!(
                        "blitzkrieg-core: data feed start failed for {}: {e}",
                        p.name()
                    );
                } else {
                    eprintln!("blitzkrieg-core: feed started for {}", p.name());
                }
            }
        }
        let started_names: Vec<&str> = feeds_to_start.iter().map(|p| p.name()).collect();
        eprintln!(
            "blitzkrieg-core: rust-native feeds enabled (feeds={started_names:?}; poly on first round)"
        );
    }

    // P5: Rust-native round discovery — the plugin finds its own markets and feeds
    // the engine + orderbook subscriptions, so Node is out of the data path.
    // Per-plugin loops: each discovery reports ONLY its own venue's markets and
    // subscribes only its own tokens.
    //
    // B1d (轮次多族): the loop walks the DECLARED (venue, duration) pairs —
    // the boot's global family on every plugin, plus every account `rounds`
    // row, plus every persisted per-account round-duration override (#1272) —
    // instead of one instance per plugin. Each pair starts its own discovery
    // with that duration baked into the config (the plugin picks its
    // series/slug from it); the pairs were pre-recorded in
    // `data_plane.discovery_mounted` by `at_boot`, and the set walk here is
    // the same information. A single-family deployment declares nothing but
    // the global value, so the walk degenerates to exactly the historical
    // one-instance-per-plugin shape — the replay/corpus byte-identity
    // posture.
    if config.engine_enabled && config.discovery_enabled {
        let pairs: Vec<(String, i64)> = data_plane
            .discovery_mounted
            .lock()
            .expect("data plane mounted set poisoned")
            .iter()
            .cloned()
            .collect();
        // RFC-661 M2: a consumer's (venue, duration) family rides the SOURCE
        // plugin's discovery (one upstream stream). Translate consumer pairs
        // to their source before mounting; the consumer's own plugin supplies
        // no discovery instance (its registrar is the host's fan-out). The
        // translation runs through the DECLARED edges only — a declaration
        // naming nothing compiled-in keeps its own family.
        let resolve_source = |venue: &str| -> String {
            actives
                .iter()
                .find(|p| p.name() == venue)
                .and_then(|p| p.feed_source())
                .filter(|src| registry.get(src).is_some())
                .map(str::to_string)
                .unwrap_or_else(|| venue.to_string())
        };
        let mut pairs: Vec<(String, i64)> = pairs
            .into_iter()
            .map(|(v, d)| (resolve_source(&v), d))
            .collect();
        // Each venue's preferred family sorts FIRST within that venue (prefer
        // 300s/5m when supported, else the venue's own primary duration), and
        // any extra families are additions beside it.
        pairs.sort_by(|a, b| {
            a.0.cmp(&b.0).then_with(|| {
                let pref_a = config.preferred_round_duration_for_venue(&a.0);
                let pref_b = config.preferred_round_duration_for_venue(&b.0);
                (a.1 != pref_a).cmp(&(b.1 != pref_b)).then(a.1.cmp(&b.1))
            })
        });
        pairs.dedup();
        let reuse = data_plane.feed_reuse().expect("boot installs the cell");
        // #1165 L3 (自覆盖), applied at BOOT as well as at the runtime mount:
        // a plugin whose discovery walks its own declared family table
        // (`supported_round_secs`) feeds every family in that table from the
        // ONE instance already started — a second per-family instance would
        // double its upstream queries and duplicate every batch. A family
        // OUTSIDE the table (kalshi's [900]) still takes its own instance, and
        // so does every family of a plugin with no table at all (predictfun,
        // chainlink): those discoveries bake the duration into their config
        // and discover nothing for a family they were not started with.
        let mut covered: std::collections::HashMap<String, Vec<i64>> =
            std::collections::HashMap::new();
        for (venue, duration) in &pairs {
            if covered
                .get(venue)
                .is_some_and(|table| table.contains(duration))
            {
                continue;
            }
            let plugin: std::sync::Arc<dyn blitzkrieg_market_api::MarketPlugin> =
                match actives.iter().find(|p| p.name() == *venue) {
                    Some(p) => std::sync::Arc::clone(p),
                    None => {
                        // Consumer-only enablement: the source plugin is not in
                        // `actives` (its executor must NOT start) but its data
                        // components are the upstream every consumer eats —
                        // mount them from the registry (data-plane
                        // self-sufficiency). `resolve_source` already mapped
                        // the consumer venue to its source, so the miss here
                        // IS the consumer-only shape.
                        match registry.get(venue) {
                            Some(p) => p,
                            None => continue,
                        }
                    }
                };
            let Some(disc) = plugin.discovery() else {
                continue;
            };
            let cfg = blitzkrieg_market_api::DiscoveryConfig {
                assets: config.assets.clone(),
                round_duration_sec: *duration,
                poll_sec: 5,
            };
            // The mount-count discipline mirrors the feed loop above: a REUSED
            // stream's discovery mount (a source some consumer declares)
            // counts once per (source, family).
            if reused_sources.contains(venue) {
                reuse
                    .mounts
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            if let Err(e) = disc.start(host.clone(), cfg).await {
                eprintln!("blitzkrieg-core: discovery start failed for {venue}@{duration}s: {e}");
            } else {
                if *duration == config.preferred_round_duration_for_venue(venue) {
                    eprintln!("blitzkrieg-core: discovery started for {venue}");
                } else {
                    eprintln!(
                        "blitzkrieg-core: discovery started for {venue} @ {duration}s family"
                    );
                }
                if let Some(table) = plugin.supported_round_secs() {
                    covered.insert(venue.clone(), table);
                }
            }
        }
        eprintln!("blitzkrieg-core: rust-native round discovery enabled");
    }

    // Live mode: start the market's order executor (CLOB bridge: submits orders,
    // ingests user-WS fills, periodic REST reconciliation). The executor reads
    // credentials from the environment and stays inert when they are absent.
    //
    // This block IS the structural guarantee (E12-e). Dry never places a real
    // order because the egress object is never constructed — there is no
    // `LiveVenue`, no actor loop, and no consumer of `take_pending_orders`, so a
    // pending order simply accumulates in the OME. `--readonly` is therefore not
    // a second guard bolted on top: it refuses entry to this same block, which is
    // why `may_trade()` is the single predicate rather than a chain of conditions
    // each future edit could widen back open.
    let live_executors = if config.mode.may_trade() {
        LiveExecutorRuntime {
            may_trade: true,
            markets: config.markets.clone(),
            concrete_host: Some(concrete_host.clone()),
            mounted: Default::default(),
        }
    } else {
        LiveExecutorRuntime::default()
    };
    if config.mode.may_trade() {
        // Multi-plugin: EVERY selected plugin with an executor starts its own
        // instance. Orders/cancels drain venue-routed by their `plugin`
        // argument; the settlement drains carry no caller name (frozen ABI),
        // so the executor gets a `for_plugin` host handle whose `own_plugin`
        // names ITSELF (#647) — the redemption/merge queues inside the host
        // are venue-bucketed and this handle pulls only its own venue's
        // claims (plus untagged ones, the single-plugin fallback). The shared
        // `active_plugin` cell is NOT touched (#775): it stays the assembly's
        // `actives[0]`, the one owner untagged ORDERS fall back to. Data-plane
        // handles keep the empty own-plugin (legacy all-take); only the
        // executor is named.
        for p in &actives {
            if let Some(exec) = p.executor() {
                // `markets` is the operator's global `--market` condition-id
                // subscription list, not a per-venue allocation — it gates the
                // user-WS subscribe set and is passed through untouched.
                let cfg = blitzkrieg_market_api::ExecutorConfig {
                    markets: config.markets.clone(),
                };
                match exec
                    .start(Arc::new(concrete_host.for_plugin(p.name())), cfg)
                    .await
                {
                    Ok(()) => {
                        live_executors.mark_mounted(p.name());
                        eprintln!(
                            "blitzkrieg-core: live order executor started for {}",
                            p.name()
                        );
                    }
                    Err(e) => {
                        eprintln!(
                            "blitzkrieg-core: live executor failed to start for {}: {e}",
                            p.name()
                        )
                    }
                }
            }
        }
    } else if config.mode.readonly() {
        eprintln!(
            "blitzkrieg-core: READ-ONLY — venue order egress is not constructed; \
             this process cannot place an order"
        );
    }

    claim_socket_path(&socket_path)?;
    let listener = UnixListener::bind(&socket_path)?;
    // Owner-only, immediately after bind (#187). The mode is reported at boot
    // because "the socket exists" says nothing about who may connect to it — the
    // audit found `srwxr-xr-x`, i.e. the full trading control surface readable
    // and writable by every local user.
    let mode = match restrict_socket(&socket_path) {
        Ok(m) => format!("{m:04o}"),
        Err(e) => {
            // Fail LOUD but keep serving: a filesystem that refuses chmod (some
            // network mounts) still gets the peer-uid check below.
            eprintln!(
                "blitzkrieg-core: WARNING could not restrict {socket_path} to {:04o}: {e} — \
                 the socket may be connectable by other local users",
                SOCKET_MODE
            );
            "unknown".to_string()
        }
    };
    eprintln!(
        "blitzkrieg-core listening on {socket_path} mode={:?} version={} socketMode={mode} peerAuth={} logLevel={} dt={} ms",
        config.mode,
        crate::CORE_VERSION,
        peer_auth_support(),
        // #184: the level this process actually records, on the same banner as the
        // socket mode — "was this run quiet by design or by accident?" is
        // answerable from the run log alone.
        crate::logging::effective_level(),
        now_ms().saturating_sub(boot_start)
    );
    // Log the EFFECTIVE risk/exit tuning at boot: a stale binary silently ran the
    // old wide stop for a whole soak; this makes the deployed parameters visible
    // in the run log without trusting that the running file matches current source.
    let ex = &config.positions.exit;
    eprintln!(
        "exit tuning: stop_loss={}% take_profit={}% trailing={} trail_min={}% trail_arm={}% min_time_left={}s force_exit={}s maker_timeout={}ms",
        ex.stop_loss_pct,
        ex.take_profit_pct,
        ex.trailing_enabled,
        ex.min_trail_pct,
        ex.trailing_min_high_pct,
        ex.min_time_left_sec,
        ex.force_exit_sec,
        config.default_maker_timeout_ms
    );

    // Event-driven evaluation + periodic maintenance loop: fresh book/spot/round
    // arrivals wake `engine_evaluate` immediately via `eval_notify` without waiting
    // for the periodic `tick_ms` housekeeping interval.
    {
        let core = core.clone();
        let eval_notify = core.lock().await.eval_notify();
        let (watchdog_secs, watchdog_notify) = {
            let c = core.lock().await;
            (c.config().watchdog_timeout_secs, c.notify_dispatcher())
        };
        watchdog_notify.spawn_bot_poller(core.clone());
        let watchdog = crate::sre::MainLoopWatchdog::spawn_production(
            watchdog_secs,
            watchdog_notify,
            now_ms(),
        );
        let low_spec_mode = config.low_spec_mode;
        let eval_min_interval_ms = config.performance.eval_min_interval_ms;
        let pending_cancels_len = core.lock().await.pending_cancels_len();
        tokio::spawn(async move {
            // Maintenance is deadline-scheduled: a busy kernel keeps the plain
            // `tick_ms` cadence, a quiet one sleeps to its next clock deadline
            // (`Core::next_live_maintenance_ms`) instead of taking the lock
            // every 10 ms for nothing.
            let tick = tick_ms.max(10);
            let mut next_housekeeping = tokio::time::Instant::now();
            let mut last_eval_at: Option<tokio::time::Instant> = None;
            loop {
                let run_housekeeping = tokio::select! {
                    _ = eval_notify.notified() => tokio::time::Instant::now() >= next_housekeeping,
                    _ = tokio::time::sleep_until(next_housekeeping) => true,
                };
                // Enforce minimum interval between non-urgent evaluations so
                // bursty WebSocket ticks do not saturate CPU on 2H2G hosts.
                // Pending venue cancels (Quote Fade / Stop Loss) bypass this
                // throttle immediately.
                if !run_housekeeping
                    && eval_min_interval_ms > 0
                    && pending_cancels_len.load(std::sync::atomic::Ordering::Acquire) == 0
                    && let Some(prev) = last_eval_at
                {
                    let min_gap = std::time::Duration::from_millis(eval_min_interval_ms);
                    let elapsed = prev.elapsed();
                    if elapsed < min_gap {
                        tokio::time::sleep(min_gap - elapsed).await;
                    }
                }
                let now = now_ms();
                watchdog.beat(now);
                if run_housekeeping {
                    let tick_start = std::time::Instant::now();
                    let core_tick = core.clone();
                    let tick_res = tokio::task::spawn_blocking(move || {
                        let mut c = core_tick.blocking_lock();
                        let res = c.tick(now);
                        // Tell polled feeds how fresh the books must be;
                        // an unchanged tier is dropped by the feed.
                        c.publish_feed_poll_urgency(now);
                        res
                    })
                    .await;
                    match tick_res {
                        Ok(Err(e)) => tracing::warn!(error = %e, "core tick failed"),
                        Err(e) => tracing::warn!(error = %e, "core tick blocking task panicked"),
                        Ok(Ok(())) => {}
                    }
                    tracing::debug!(
                        elapsed_ms = tick_start.elapsed().as_millis(),
                        "maintenance tick housekeeping (offloaded via spawn_blocking)"
                    );
                }
                let eval_start = std::time::Instant::now();
                let core_eval = core.clone();
                let eval_out = tokio::task::spawn_blocking(move || {
                    let mut c = core_eval.blocking_lock();
                    let placed = if c.has_engine() {
                        c.engine_evaluate(now)
                    } else {
                        0
                    };
                    // Re-arm under the same lock: after a pass, sleep per the
                    // kernel's own deadline; after a data wake that left the
                    // kernel busy, never sleep past one plain cadence step.
                    let wake = c.next_live_maintenance_ms(now);
                    let urgent_fast_path = c.spot_panic_guard.level()
                        == crate::spot_panic::SpotPanicLevel::Panic
                        || c.pending_cancels_len()
                            .load(std::sync::atomic::Ordering::Acquire)
                            > 0;
                    (placed, wake, urgent_fast_path)
                })
                .await;
                let (placed, wake, urgent_fast_path) = match eval_out {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::error!(error = %e, "engine_evaluate blocking task panicked");
                        (0, None, false)
                    }
                };
                if placed > 0 {
                    tracing::info!(placed, "engine placed entries");
                }
                last_eval_at = Some(tokio::time::Instant::now());
                // Adaptive lock-relief pacing: never stall behind a sleep when
                // Panic or pending venue cancels (Quote Fade / Stop Loss) are
                // active; otherwise bound lock-relief yield to <= 40ms so
                // queued ingest/IPC tasks acquire `core.lock()` without adding
                // 150ms worst-case cancel tail latency.
                let eval_elapsed_ms = eval_start.elapsed().as_millis() as u64;
                let relief_ms =
                    adaptive_lock_relief_ms(eval_elapsed_ms, low_spec_mode, urgent_fast_path);
                if relief_ms > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(relief_ms)).await;
                } else {
                    tokio::task::yield_now().await;
                }
                let at = tokio::time::Instant::now();
                if run_housekeeping {
                    let delay = crate::service::maintenance_delay_ms(tick, now, wake);
                    next_housekeeping = at + std::time::Duration::from_millis(delay);
                } else if wake.is_none() {
                    next_housekeeping =
                        next_housekeeping.min(at + std::time::Duration::from_millis(tick));
                }
                tracing::debug!(
                    elapsed_ms = eval_start.elapsed().as_millis(),
                    "engine evaluate (decide + place, offloaded via spawn_blocking)"
                );
            }
        });
    }

    // Process-level update state (VERSIONING.md §5.5): deliberately outside
    // `Core`, so version questions never wait behind the trading lock. The
    // initial switches come from the resolved boot config (CLI > env > TOML;
    // built-in default off); the runtime cell persisted in
    // `data/update/state.json` outranks all three and is restored first. The
    // startup check spawns ONLY if the (restored) switch is on — with the
    // shipped defaults this mount is a no-op and the stack makes zero
    // outbound connections.
    let update_state = Arc::new(crate::ipc::version::UpdateState::new(
        config.update_check_enabled,
        config.update_auto,
    ));
    // #379: the automatic-check clock is boot configuration (never written by
    // the UI switches); it rides the same state cell so the scheduler reads it.
    update_state.set_auto_check_interval_secs(config.update_interval_secs);
    crate::ipc::version::load_into(&update_state);
    let github_token = std::env::var("BLITZKRIEG_GITHUB_TOKEN")
        .ok()
        .filter(|t| !t.trim().is_empty());
    crate::ipc::version::spawn_startup_check(
        update_state.clone(),
        crate::ipc::build_info::BUILD_INFO.version.to_string(),
        github_token.clone(),
    );
    // #379 (§7.4): the automatic-check scheduler. A no-op task-less return
    // unless the interval is configured AND the check switch is on — with the
    // shipped defaults (interval 0) nothing is spawned and nothing dials.
    // No shutdown wiring on purpose: the task lives inside this runtime, so
    // it ends when the server's process ends — an extra channel would only
    // widen the surface for a lost wakeup.
    let _auto_check = crate::ipc::version::spawn_auto_check_scheduler(
        update_state.clone(),
        crate::ipc::build_info::BUILD_INFO.version.to_string(),
        github_token.clone(),
        std::future::pending(),
    );
    // The `risk.limits` readout (§4.4) is assembled per answer from the
    // LIVE risk config: `risk.setLimits`/`risk.setSystemic` hot-write the
    // matrix, so the arm takes the Core lock and reads it back rather than
    // serving a boot snapshot that a hot edit would make a lie.

    // #353: the backtest job registry — the WebUI's 拉数据→配置→回测→看结果
    // flow runs as tokio tasks INSIDE this process, addressed over IPC. One
    // registry for the whole server; every session's arms share it.
    let jobs = Arc::new(crate::backtest_jobs::BacktestJobs::new());

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;

    tokio::pin!(shutdown);
    // Report an unavailable peer check once, not per connection.
    let mut peer_warning_logged = false;
    // P0 #670: accept() 的 Err 臂限速 + 指数退避状态。EMFILE 等错误让
    // accept 立刻返回、select 立刻再就绪 → 紧自旋刷日志（外部用户实测
    // 4 行/11μs，journald+syslog 无上限轮转 7 天写满 50G）。三者都在
    // Ok 臂复位；sleep 只在 Err 臂，shutdown 最多多等一个封顶 2s 的退避。
    let mut accept_err = AcceptErrState::default();
    let outbound_queue_cap = config.performance.outbound_queue_cap;
    loop {
        tokio::select! {
            accept = listener.accept() => match accept {
                Ok((stream, _)) => {
                    accept_err.reset_ok();
                    // Authenticate the PEER before serving it (#187): the socket
                    // mode is the file-system control, this is the identity one.
                    let peer = classify_peer(&stream);
                    if !peer.accepted() {
                        // Refused without a single byte read or written, so a
                        // foreign caller learns nothing — not even the protocol.
                        eprintln!(
                            "blitzkrieg-core: refusing IPC connection from {} (this core runs as uid {})",
                            peer.describe(),
                            own_uid()
                        );
                        continue;
                    }
                    if matches!(peer, PeerAuth::Unavailable { .. }) && !peer_warning_logged {
                        peer_warning_logged = true;
                        eprintln!(
                            "blitzkrieg-core: WARNING {} — falling back to the socket file mode alone",
                            peer.describe()
                        );
                    }
                    spawn_session_with_cap(
                        stream,
                        peer,
                        core.clone(),
                        bus_tx.subscribe(),
                        registry.clone(),
                        update_state.clone(),
                        jobs.clone(),
                        host.clone(),
                        data_plane.clone(),
                        read_cache.clone(),
                        live_executors.clone(),
                        outbound_queue_cap,
                    )
                }
                Err(e) => {
                    let now = std::time::Instant::now();
                    let kind = e.kind();
                    let (should_log, suppressed) = accept_err.step(kind, now);
                    if should_log {
                        tracing::warn!(error = %e, suppressed, "accept failed");
                    }
                    if e.raw_os_error() == Some(ACCEPT_EMFILE_ERRNO) && should_log {
                        let c = core.lock().await;
                        c.emit_risk_alert(
                            CoreErrorCode::Internal,
                            format!(
                                "IPC accept hit EMFILE (fd exhaustion): open as many files as \
                                 allowed? suppressed {suppressed} repeat error(s) before this \
                                 alert; details in the log"
                            ),
                        );
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(
                        accept_err.backoff_ms,
                    ))
                    .await;
                }
            },
            _ = sigterm.recv() => break,
            _ = sigint.recv() => break,
            _ = &mut shutdown => break,
        }
    }
    // Drain coalesced orderbook mailbox and background persistence before exiting.
    concrete_host.flush_coalesced_books().await;
    {
        let mut c = core.lock().await;
        c.flush_intent_audit();
        c.flush_persistence();
        c.flush_near_misses();
    }
    let _ = std::fs::remove_file(&socket_path);
    Ok(())
}

/// 单条 IPC 行的最大字节数：客户端发超大、不带换行的一行不得把读
/// 缓冲区撑爆；超限即断开该连接（issue #1199 P1-20）。
/// #1282 已落地手动累积读循环：无换行残留超过本上限即截断断开——
/// 恶意方发 GB 级无换行流最多也只会缓冲 1MB。
// pub(super)：tests/ 的超长行用例直接引用上限断言行为
pub(super) const MAX_LINE_BYTES: usize = 1024 * 1024;

/// 出站通道容量（按条数，#1282 契约 1）。此前 unbounded 在慢/离线客户端
/// 下无限增长（#1199 P1-19 曾试过 bounded(256)+send().await，因阻塞读
/// 循环丢请求被回退——现在两类消息分流，见响应/通知两处注释）。
/// 内存上界估算：1024 条 × 单条 JSON（通知 KB 级；响应受 MAX_LINE_BYTES
/// 1MB 约束的最坏情形仅理论存在，典型快照几十 KB）——典型几 MB、
/// 理论上界 ~1GB，但关键是「有界」：最坏情形不再随时间无限增长。
#[cfg(test)]
const OUTBOUND_QUEUE_CAP: usize = 1024;

/// 写端单次 write_all / 响应入队的等待上限（#1282 契约 2）。超时判定
/// 客户端不可达，只断开该会话——每会话独立任务，绝不无界阻塞，也不
/// 拖累其他会话。30s：正常面板/网关的写抖动远小于此，卡死客户端不该
/// 被无限等待。
const WRITE_STALL: std::time::Duration = std::time::Duration::from_secs(30);

/// 读空闲超时：600s 内一个字节都收不到即断开。要远大于合法客户端的
/// 请求间隔（面板是常驻长连接），又不能永远等——半开连接（对端掉电/
/// 网络静默丢弃）不会有 RST，只能靠超时回收，否则断连的会话随运行
/// 时间无限累积。
const READ_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

/// 满队列丢通知的限频告警节奏：首次丢弃即报，之后每丢 100 条报一次。
/// 慢客户端会持续触发 Full，逐条告警会把日志刷爆（#670 的自旋教训）。
const NOTIFY_DROP_LOG_EVERY: u64 = 100;

/// Pre-serialized IPC broadcast frame shared zero-copy across all connected
/// sessions so `serde_json::to_string` runs once per event instead of N times.
#[derive(Debug, Clone)]
pub(super) struct BroadcastFrame {
    payload: Arc<str>,
    kline_key: Option<(Arc<str>, crate::kline::KlineInterval)>,
}

mod transport;
pub(crate) use transport::select_boot_feeds;
#[cfg(test)]
pub(super) use transport::spawn_session;
pub(super) use transport::spawn_session_with_cap;

/// Compute lock-relief sleep duration (ms) after `engine_evaluate`:
/// - Returns `0` immediately whenever `urgent_fast_path` is active (SpotPanic
///   regime or pending Quote-Fade / Stop-Loss venue cancels) so defensive
///   cancellations never incur artificial sleep latency.
/// - Otherwise caps lock-relief sleep at `40ms` (down from `150ms`), giving
///   queued ingest/IPC tasks fair mutex handoff without bloating tail latency.
pub(crate) fn adaptive_lock_relief_ms(
    eval_elapsed_ms: u64,
    low_spec_mode: bool,
    urgent_fast_path: bool,
) -> u64 {
    if urgent_fast_path {
        return 0;
    }
    let threshold_ms: u64 = if low_spec_mode { 10 } else { 25 };
    if eval_elapsed_ms >= threshold_ms {
        eval_elapsed_ms.min(40)
    } else {
        0
    }
}

#[cfg(test)]
mod lock_relief_tests {
    use super::adaptive_lock_relief_ms;

    #[test]
    fn urgent_cancel_or_panic_always_bypasses_lock_relief_sleep() {
        assert_eq!(adaptive_lock_relief_ms(120, true, true), 0);
        assert_eq!(adaptive_lock_relief_ms(120, false, true), 0);
    }

    #[test]
    fn normal_lock_relief_is_bounded_to_40ms_and_zero_below_threshold() {
        assert_eq!(adaptive_lock_relief_ms(9, true, false), 0);
        assert_eq!(adaptive_lock_relief_ms(15, true, false), 15);
        assert_eq!(adaptive_lock_relief_ms(120, true, false), 40);
        assert_eq!(adaptive_lock_relief_ms(24, false, false), 0);
        assert_eq!(adaptive_lock_relief_ms(80, false, false), 40);
    }
}
