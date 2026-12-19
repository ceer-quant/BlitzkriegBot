//! Host CPU/RAM resource detection and configuration-driven Elastic Architecture
//! (`PerformanceConfig` + `ResourceProfile`).
//!
//! Low-spec VPSs (e.g. 1–2 vCPU or <= 4 GB RAM) can starve `core.lock()` when
//! non-trading observability features (full orderbook JSON archiving,
//! near-miss disk logging, shadow-evolution twins, 1s kline preview
//! broadcasts, 100ms UI cache churn, INFO-level poll log spam, 10ms
//! housekeeping ticks) run on the hot path.
//!
//! `ResourceProfile::LowSpec` automatically sheds ONLY non-trading overhead at
//! startup while keeping DataFeed -> OME -> Executor, strategy evaluation,
//! risk gates, exit rules, and ledger durability 100% equivalent to `Standard`.
//!
//! Override via:
//! - `BK_RESOURCE_PROFILE`: `auto` (default) | `low` | `standard`
//! - Optional `[performance]` TOML file via `BK_PERFORMANCE_CONFIG=<path>`
//! - Fine-grained env vars: `BK_PERF_ENABLE_SHADOW`, `BK_PERF_ENABLE_ML`,
//!   `BK_PERF_ENABLE_EVENT_ARCHIVE`, `BK_PERF_ENABLE_NEAR_MISS`,
//!   `BK_PERF_UI_POLLING_INTERVAL_MS`, `BK_PERF_LOG_LEVEL`,
//!   `BK_PERF_MAX_DB_CONNECTIONS`.

use serde::{Deserialize, Serialize};

/// Threshold: hosts with `<= 2` logical CPU cores trigger `LowSpec` in `auto` mode.
pub const LOW_SPEC_MAX_CORES: usize = 2;

/// Threshold: hosts with `<= 4096` MiB physical RAM trigger `LowSpec` in `auto` mode.
pub const LOW_SPEC_MAX_RAM_MB: u64 = 4096;

/// Trading hot-path invariants shared by BOTH `Standard` and `LowSpec`.
/// Low-spec compatibility MUST shed only non-trading observability/UI overhead
/// and NEVER throttle orderbook ingestion, strategy evaluation, or maintenance
/// cadence compared to `Standard`.
pub const STANDARD_HOUSEKEEPING_TICK_MS: u64 = 10;
pub const STANDARD_BOOK_COALESCE_MS: u64 = 20;
pub const STANDARD_EVAL_MIN_INTERVAL_MS: u64 = 20;

/// Legacy alias retained for callers importing `LOW_SPEC_MIN_TICK_MS`; pinned
/// to `STANDARD_HOUSEKEEPING_TICK_MS` so `LowSpec` never degrades trading tick
/// precision relative to `Standard`.
pub const LOW_SPEC_MIN_TICK_MS: u64 = STANDARD_HOUSEKEEPING_TICK_MS;

/// Periodic 3-way accounting audit cadence (sec) under `LowSpec` (vs 30s default).
pub const LOW_SPEC_AUDIT_INTERVAL_SEC: i64 = 60;

/// UI read-cache / broadcast throttle interval (ms) under `LowSpec`.
pub const LOW_SPEC_UI_POLLING_INTERVAL_MS: u64 = 5_000;

/// Max Tokio blocking pool threads under `LowSpec` (vs Tokio default 512).
/// Keeps headroom for concurrent DNS lookups (WS reconnects) + SQLite
/// `spawn_blocking` reads without starving `trades.history` or feed reconnects.
pub const LOW_SPEC_MAX_BLOCKING_THREADS: usize = 8;

/// Default max Tokio blocking pool threads under `Standard`.
pub const STANDARD_MAX_BLOCKING_THREADS: usize = 16;

/// Configuration-driven feature flags for non-trading auxiliary modules
/// (`[performance]` section in optional TOML config or `BK_PERF_*` env vars).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PerformanceConfig {
    /// Whether the shadow-evolution twin engine is initialized and ticked.
    pub enable_shadow_engine: bool,
    /// Whether auxiliary ML inference hooks are enabled.
    pub enable_ml_inference: bool,
    /// Whether full orderbook/spot JSONL event archiving is enabled.
    pub enable_event_archive: bool,
    /// Whether near-miss blocked-signal JSONL recording is enabled.
    pub enable_near_miss: bool,
    /// Whether cosmetic 1s still-growing kline preview broadcasts are enabled
    /// (closed kline bars always push losslessly regardless of this flag).
    pub enable_kline_preview: bool,
    /// UI read-cache TTL & non-critical broadcast throttle interval (ms).
    pub ui_polling_interval_ms: u64,
    /// Default tracing log level when `RUST_LOG` is not explicitly set.
    pub log_level: String,
    /// SQLite connection pool upper bound (bounds RAM on low-spec hosts).
    pub max_db_connections: u32,
    /// Background housekeeping tick floor (ms). Does not delay `eval_notify`.
    pub housekeeping_tick_ms: u64,
    /// Periodic 3-way accounting audit interval (seconds).
    pub audit_interval_sec: i64,
    /// Tokio blocking thread-pool cap to isolate trading workers from disk/DNS I/O.
    pub max_blocking_threads: usize,
    /// Coalescing window (ms) for WS orderbook/top-of-book updates before
    /// acquiring `core.lock()`. `0` = immediate per-frame lock.
    pub book_coalesce_ms: u64,
    /// Minimum interval (ms) between non-urgent `engine_evaluate` passes.
    /// Bypassed immediately on SpotPanic or pending venue cancels.
    pub eval_min_interval_ms: u64,
    /// Per-session IPC outbound frame queue cap (bounds worst-case RAM).
    pub outbound_queue_cap: usize,
    /// When true (`LowSpec`), discovery only admits round families anchored by
    /// an active account or the boot default, shedding unused 15m/1h/daily churn.
    pub only_active_warm_families: bool,
}

impl PerformanceConfig {
    /// Standard workstation / server profile: all auxiliary observability enabled.
    pub fn standard() -> Self {
        Self {
            enable_shadow_engine: true,
            enable_ml_inference: false,
            enable_event_archive: true,
            enable_near_miss: true,
            enable_kline_preview: true,
            ui_polling_interval_ms: 100,
            log_level: "info".to_string(),
            max_db_connections: 4,
            housekeeping_tick_ms: STANDARD_HOUSEKEEPING_TICK_MS,
            audit_interval_sec: 30,
            max_blocking_threads: STANDARD_MAX_BLOCKING_THREADS,
            book_coalesce_ms: STANDARD_BOOK_COALESCE_MS,
            eval_min_interval_ms: STANDARD_EVAL_MIN_INTERVAL_MS,
            outbound_queue_cap: 1024,
            only_active_warm_families: false,
        }
    }

    /// Low-spec VPS profile (<= 2 vCPU or <= 4 GB RAM): sheds heavy non-trading
    /// overhead while keeping trading execution, book ingestion, evaluation
    /// cadence, exits, risk gates, and ledger durability 100% equivalent to
    /// `Standard`.
    pub fn low_spec() -> Self {
        Self {
            enable_shadow_engine: false,
            enable_ml_inference: false,
            enable_event_archive: false,
            enable_near_miss: false,
            enable_kline_preview: false,
            ui_polling_interval_ms: LOW_SPEC_UI_POLLING_INTERVAL_MS,
            log_level: "warn".to_string(),
            max_db_connections: 2,
            housekeeping_tick_ms: STANDARD_HOUSEKEEPING_TICK_MS,
            audit_interval_sec: LOW_SPEC_AUDIT_INTERVAL_SEC,
            max_blocking_threads: LOW_SPEC_MAX_BLOCKING_THREADS,
            book_coalesce_ms: STANDARD_BOOK_COALESCE_MS,
            eval_min_interval_ms: STANDARD_EVAL_MIN_INTERVAL_MS,
            outbound_queue_cap: 256,
            only_active_warm_families: true,
        }
    }

    /// Parse an optional `[performance]` table from a TOML string.
    pub fn parse_toml_section(content: &str) -> Result<Option<Self>, String> {
        #[derive(Deserialize)]
        struct Wrapper {
            performance: Option<PerformanceConfig>,
        }
        let parsed: Wrapper =
            toml::from_str(content).map_err(|e| format!("invalid [performance] TOML: {e}"))?;
        Ok(parsed.performance)
    }

    /// Load `[performance]` from a TOML file if it exists.
    pub fn load_from_toml_path(path: &std::path::Path) -> Result<Option<Self>, String> {
        if !path.is_file() {
            return Ok(None);
        }
        let content = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        Self::parse_toml_section(&content)
    }

    /// Resolve effective `PerformanceConfig` from host profile, optional TOML
    /// `[performance]` table, and `BK_PERF_*` env overrides.
    ///
    /// Fail-Safe Auto-Tune: when `decision.profile == LowSpec` and
    /// `decision.source == "auto"` (hardware <= 2 vCPU or <= 4 GB RAM), heavy
    /// non-trading switches are clamped to low-spec safe defaults unless the
    /// operator explicitly opted out with `BK_RESOURCE_PROFILE=standard`.
    pub fn resolve<F>(
        decision: ResourceProfileDecision,
        toml_cfg: Option<Self>,
        env_lookup: F,
    ) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let mut cfg = if decision.profile.is_low_spec() {
            Self::low_spec()
        } else {
            toml_cfg.unwrap_or_else(Self::standard)
        };

        if let Some(v) = parse_env_bool(env_lookup("BK_PERF_ENABLE_SHADOW")) {
            cfg.enable_shadow_engine = v;
        }
        if let Some(v) = parse_env_bool(env_lookup("BK_PERF_ENABLE_ML")) {
            cfg.enable_ml_inference = v;
        }
        if let Some(v) = parse_env_bool(env_lookup("BK_PERF_ENABLE_EVENT_ARCHIVE")) {
            cfg.enable_event_archive = v;
        }
        if let Some(v) = parse_env_bool(env_lookup("BK_PERF_ENABLE_NEAR_MISS")) {
            cfg.enable_near_miss = v;
        }
        if let Some(v) = parse_env_bool(env_lookup("BK_PERF_ENABLE_KLINE_PREVIEW")) {
            cfg.enable_kline_preview = v;
        }
        if let Some(v) = env_lookup("BK_PERF_UI_POLLING_INTERVAL_MS")
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|&v| v >= 100)
        {
            cfg.ui_polling_interval_ms = v;
        }
        if let Some(level) = env_lookup("BK_PERF_LOG_LEVEL")
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| matches!(s.as_str(), "error" | "warn" | "info" | "debug" | "trace"))
        {
            cfg.log_level = level;
        }
        if let Some(v) = env_lookup("BK_PERF_MAX_DB_CONNECTIONS")
            .and_then(|s| s.trim().parse::<u32>().ok())
            .filter(|&v| v >= 1)
        {
            cfg.max_db_connections = v;
        }
        if let Some(v) =
            env_lookup("BK_PERF_BOOK_COALESCE_MS").and_then(|s| s.trim().parse::<u64>().ok())
        {
            cfg.book_coalesce_ms = v;
        }
        if let Some(v) =
            env_lookup("BK_PERF_EVAL_MIN_INTERVAL_MS").and_then(|s| s.trim().parse::<u64>().ok())
        {
            cfg.eval_min_interval_ms = v;
        }
        if let Some(v) = env_lookup("BK_PERF_OUTBOUND_QUEUE_CAP")
            .and_then(|s| s.trim().parse::<usize>().ok())
            .filter(|&v| v >= 64)
        {
            cfg.outbound_queue_cap = v;
        }
        if let Some(v) = parse_env_bool(env_lookup("BK_PERF_ONLY_ACTIVE_WARM_FAMILIES")) {
            cfg.only_active_warm_families = v;
        }
        cfg
    }
}

impl Default for PerformanceConfig {
    fn default() -> Self {
        Self::standard()
    }
}

fn parse_env_bool(raw: Option<String>) -> Option<bool> {
    let s = raw?;
    match s.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostResources {
    pub cpu_cores: usize,
    /// Total physical RAM in MiB (`0` when unreadable on the current OS).
    pub ram_mb: u64,
}

impl HostResources {
    /// Detect logical CPU count and total physical RAM without external crates.
    pub fn detect() -> Self {
        let cpu_cores = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1);
        let ram_mb = detect_ram_mb();
        Self { cpu_cores, ram_mb }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceProfile {
    /// Full workstation / server profile: all observability & archive features
    /// follow their standard defaults.
    Standard,
    /// Low-spec VPS profile (`<= 2` vCPU or `<= 4 GB` RAM): automatically sheds
    /// heavy non-trading overhead while preserving 100% equivalent trading logic.
    LowSpec,
}

impl ResourceProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::LowSpec => "low-spec",
        }
    }

    pub fn is_low_spec(self) -> bool {
        matches!(self, Self::LowSpec)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceProfileDecision {
    pub profile: ResourceProfile,
    pub resources: HostResources,
    pub source: &'static str,
}

impl ResourceProfileDecision {
    /// Classify a host given its detected resources and an optional
    /// `BK_RESOURCE_PROFILE` env value.
    pub fn resolve(resources: HostResources, env_override: Option<&str>) -> Self {
        if let Some(raw) = env_override.map(str::trim).filter(|s| !s.is_empty()) {
            match raw.to_ascii_lowercase().as_str() {
                "low" | "low-spec" | "low_spec" | "vps" | "1" | "true" | "on" => {
                    return Self {
                        profile: ResourceProfile::LowSpec,
                        resources,
                        source: "BK_RESOURCE_PROFILE",
                    };
                }
                "standard" | "full" | "high" | "0" | "false" | "off" => {
                    return Self {
                        profile: ResourceProfile::Standard,
                        resources,
                        source: "BK_RESOURCE_PROFILE",
                    };
                }
                "auto" => {}
                _ => {}
            }
        }
        let low = resources.cpu_cores <= LOW_SPEC_MAX_CORES
            || (resources.ram_mb > 0 && resources.ram_mb <= LOW_SPEC_MAX_RAM_MB);
        Self {
            profile: if low {
                ResourceProfile::LowSpec
            } else {
                ResourceProfile::Standard
            },
            resources,
            source: "auto",
        }
    }

    /// Detect live host resources and resolve against `BK_RESOURCE_PROFILE`.
    pub fn detect_from_env() -> Self {
        let resources = HostResources::detect();
        let env_val = std::env::var("BK_RESOURCE_PROFILE").ok();
        Self::resolve(resources, env_val.as_deref())
    }
}

/// Parse Linux `/proc/meminfo` content and return `MemTotal` in MiB.
pub fn parse_proc_meminfo_mb(content: &str) -> u64 {
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:")
            && let Some(kb_str) = rest.split_whitespace().next()
            && let Ok(kb) = kb_str.parse::<u64>()
        {
            return kb / 1024;
        }
    }
    0
}

fn detect_ram_mb() -> u64 {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/meminfo")
            .ok()
            .map(|s| parse_proc_meminfo_mb(&s))
            .unwrap_or(0)
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("sysctl")
            .args(["-n", "hw.memsize"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|bytes| bytes / (1024 * 1024))
            .unwrap_or(0)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_linux_proc_meminfo_memtotal_in_mb() {
        let sample = "\
MemTotal:        1986560 kB
MemFree:          412340 kB
MemAvailable:    1102400 kB
";
        assert_eq!(parse_proc_meminfo_mb(sample), 1940);
        assert_eq!(parse_proc_meminfo_mb("MemFree: 1000 kB\n"), 0);
    }

    #[test]
    fn auto_profile_selects_low_spec_on_low_cpu_or_low_ram() {
        let d1 = ResourceProfileDecision::resolve(
            HostResources {
                cpu_cores: 2,
                ram_mb: 2048,
            },
            None,
        );
        assert_eq!(d1.profile, ResourceProfile::LowSpec);
        assert_eq!(d1.source, "auto");

        let d2 = ResourceProfileDecision::resolve(
            HostResources {
                cpu_cores: 2,
                ram_mb: 8192,
            },
            Some("auto"),
        );
        assert_eq!(d2.profile, ResourceProfile::LowSpec);

        let d3 = ResourceProfileDecision::resolve(
            HostResources {
                cpu_cores: 4,
                ram_mb: 4096,
            },
            None,
        );
        assert_eq!(d3.profile, ResourceProfile::LowSpec);

        let d4 = ResourceProfileDecision::resolve(
            HostResources {
                cpu_cores: 4,
                ram_mb: 8192,
            },
            None,
        );
        assert_eq!(d4.profile, ResourceProfile::Standard);

        let d5 = ResourceProfileDecision::resolve(
            HostResources {
                cpu_cores: 8,
                ram_mb: 0,
            },
            None,
        );
        assert_eq!(d5.profile, ResourceProfile::Standard);
    }

    #[test]
    fn env_override_takes_precedence_over_auto_detection() {
        let big_host = HostResources {
            cpu_cores: 16,
            ram_mb: 32_768,
        };
        let forced_low = ResourceProfileDecision::resolve(big_host, Some("low"));
        assert_eq!(forced_low.profile, ResourceProfile::LowSpec);
        assert_eq!(forced_low.source, "BK_RESOURCE_PROFILE");

        let tiny_host = HostResources {
            cpu_cores: 1,
            ram_mb: 1024,
        };
        let forced_std = ResourceProfileDecision::resolve(tiny_host, Some("standard"));
        assert_eq!(forced_std.profile, ResourceProfile::Standard);
        assert_eq!(forced_std.source, "BK_RESOURCE_PROFILE");
    }

    #[test]
    fn performance_config_parses_toml_and_enforces_low_spec_override() {
        let toml_text = r#"
[performance]
enable_shadow_engine = true
enable_ml_inference = true
ui_polling_interval_ms = 2500
log_level = "debug"
max_db_connections = 6
"#;
        let parsed = PerformanceConfig::parse_toml_section(toml_text)
            .expect("valid TOML")
            .expect("has [performance]");
        assert!(parsed.enable_shadow_engine);
        assert!(parsed.enable_ml_inference);
        assert_eq!(parsed.ui_polling_interval_ms, 2500);
        assert_eq!(parsed.log_level, "debug");
        assert_eq!(parsed.max_db_connections, 6);

        // On a 2H2G LowSpec host, auto-tune overrides heavy TOML settings to LowSpec defaults.
        let low_decision = ResourceProfileDecision::resolve(
            HostResources {
                cpu_cores: 2,
                ram_mb: 2048,
            },
            None,
        );
        let eff_low = PerformanceConfig::resolve(low_decision, Some(parsed.clone()), |_| None);
        assert!(!eff_low.enable_shadow_engine);
        assert!(!eff_low.enable_ml_inference);
        assert!(!eff_low.enable_event_archive);
        assert!(!eff_low.enable_near_miss);
        assert!(!eff_low.enable_kline_preview);
        assert_eq!(eff_low.ui_polling_interval_ms, 5_000);
        assert_eq!(eff_low.log_level, "warn");
        assert_eq!(eff_low.max_db_connections, 2);
        assert_eq!(eff_low.max_blocking_threads, LOW_SPEC_MAX_BLOCKING_THREADS);
        assert_eq!(eff_low.housekeeping_tick_ms, STANDARD_HOUSEKEEPING_TICK_MS);
        assert_eq!(eff_low.book_coalesce_ms, STANDARD_BOOK_COALESCE_MS);
        assert_eq!(eff_low.eval_min_interval_ms, STANDARD_EVAL_MIN_INTERVAL_MS);
        assert_eq!(eff_low.outbound_queue_cap, 256);
        assert!(eff_low.only_active_warm_families);

        // On a Standard host, the TOML [performance] settings apply directly.
        let std_decision = ResourceProfileDecision::resolve(
            HostResources {
                cpu_cores: 8,
                ram_mb: 16_384,
            },
            None,
        );
        let eff_std = PerformanceConfig::resolve(std_decision, Some(parsed), |_| None);
        assert!(eff_std.enable_shadow_engine);
        assert!(eff_std.enable_ml_inference);
        assert_eq!(eff_std.ui_polling_interval_ms, 2500);
        assert_eq!(eff_std.log_level, "debug");
        assert_eq!(eff_std.max_db_connections, 6);
        assert_eq!(eff_std.housekeeping_tick_ms, STANDARD_HOUSEKEEPING_TICK_MS);
        assert_eq!(eff_std.book_coalesce_ms, STANDARD_BOOK_COALESCE_MS);
        assert_eq!(eff_std.eval_min_interval_ms, STANDARD_EVAL_MIN_INTERVAL_MS);
        assert_eq!(eff_std.outbound_queue_cap, 1024);
        assert!(!eff_std.only_active_warm_families);
    }

    #[test]
    fn low_spec_preserves_trading_hot_path_parity_with_standard() {
        let low = PerformanceConfig::low_spec();
        let std = PerformanceConfig::standard();
        assert_eq!(
            low.book_coalesce_ms, std.book_coalesce_ms,
            "LowSpec must never delay orderbook ingestion relative to Standard"
        );
        assert_eq!(
            low.eval_min_interval_ms, std.eval_min_interval_ms,
            "LowSpec must never throttle strategy evaluation relative to Standard"
        );
        assert_eq!(
            low.housekeeping_tick_ms, std.housekeeping_tick_ms,
            "LowSpec must never slow trading housekeeping/exit cadence relative to Standard"
        );
    }
}
