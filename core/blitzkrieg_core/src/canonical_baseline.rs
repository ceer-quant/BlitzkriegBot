//! Canonical deployment baseline ("unified machine spirit").
//!
//! Fresh and newly upgraded deployments previously started with empty
//! `fair_value_calibration`, `maker_markout`, and `realized_slippage` tables,
//! causing independent nodes (e.g. a fresh VPS vs. a warmed local instance)
//! to size and route strategies differently even with identical code and exit
//! policies.
//!
//! This module embeds a sanitized snapshot of the canonical deployment's
//! quantitative calibration, execution-friction priors, and sizing defaults
//! (`canonical_baseline.json`) and seeds them idempotently once per baseline
//! version via [`StoreApi`] during production DB boot (never touching offline
//! replay or overriding richer local history / operator overrides).

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::fair_value::{FAIR_VALUE_CALIBRATION_SETTING, FairValueCalibrationState};
use crate::lifecycle_gate::{LIFECYCLE_PERSISTENCE_SETTING, LifecyclePersistenceState};
use crate::sre::{ExecutionFrictionState, MAKER_MARKOUT_SETTING, REALIZED_SLIPPAGE_SETTING};
use crate::store::{AccountScope, StoreApi};

/// `account_settings` key recording which canonical baseline version was applied.
pub const CANONICAL_BASELINE_VERSION_SETTING: &str = "quant.canonical_baseline.version";

const CANONICAL_BASELINE_JSON: &str = include_str!("canonical_baseline.json");

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CanonicalBaseline {
    pub version: String,
    pub fair_value_calibration: FairValueCalibrationState,
    pub maker_markout: ExecutionFrictionState,
    pub realized_slippage: ExecutionFrictionState,
    pub graveyard_enabled: bool,
    #[serde(default)]
    pub default_settings: BTreeMap<String, String>,
}

/// Parse the embedded canonical baseline JSON.
pub fn load_canonical_baseline() -> Result<CanonicalBaseline, String> {
    serde_json::from_str(CANONICAL_BASELINE_JSON)
        .map_err(|e| format!("canonical_baseline.json parse failed: {e}"))
}

/// Merge canonical execution-friction priors into `existing` for any strategy
/// that is absent or has fewer samples than the canonical baseline.
pub fn merge_friction_state(
    existing: &mut ExecutionFrictionState,
    baseline: &ExecutionFrictionState,
) -> bool {
    let mut changed = false;
    for (strategy, base_samples) in &baseline.samples {
        let cur_len = existing.samples.get(strategy).map_or(0, Vec::len);
        if cur_len < base_samples.len() {
            existing
                .samples
                .insert(strategy.clone(), base_samples.clone());
            changed = true;
        }
    }
    changed
}

/// Idempotently seed the canonical baseline through [`StoreApi`] for
/// `default_account_id` if this baseline version has not yet been applied.
///
/// Returns `Ok(true)` when seeding ran (and recorded the baseline version), or
/// `Ok(false)` when this baseline version was already applied.
pub fn seed_canonical_baseline_into_store(
    store: &dyn StoreApi,
    existing: Option<&BTreeMap<String, String>>,
    default_account_id: &str,
) -> Result<bool, String> {
    let baseline = load_canonical_baseline()?;
    if existing
        .and_then(|m| m.get(CANONICAL_BASELINE_VERSION_SETTING))
        .is_some_and(|v| v == &baseline.version)
    {
        return Ok(false);
    }

    let acct_id = blitzkrieg_market_api::AccountId::from(default_account_id);
    let scope = AccountScope::new(&acct_id);
    let put = |key: &str, val: &str| {
        store
            .put_setting(scope, key, Some(val))
            .map_err(|e| format!("store put_setting({key}) failed: {e}"))
    };

    // 1. Fair-Value probability calibration samples.
    let existing_fv: FairValueCalibrationState = existing
        .and_then(|m| m.get(FAIR_VALUE_CALIBRATION_SETTING))
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default();
    if existing_fv.samples.len() < baseline.fair_value_calibration.samples.len() {
        let json = serde_json::to_string(&baseline.fair_value_calibration)
            .map_err(|e| format!("serialize canonical fair_value_calibration failed: {e}"))?;
        put(FAIR_VALUE_CALIBRATION_SETTING, &json)?;
    }

    // 2. Maker markout execution-friction priors.
    let mut merged_mm: ExecutionFrictionState = existing
        .and_then(|m| m.get(MAKER_MARKOUT_SETTING))
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default();
    if merge_friction_state(&mut merged_mm, &baseline.maker_markout) {
        let json = serde_json::to_string(&merged_mm)
            .map_err(|e| format!("serialize canonical maker_markout failed: {e}"))?;
        put(MAKER_MARKOUT_SETTING, &json)?;
    }

    // 3. Realized slippage execution-friction priors.
    let mut merged_rs: ExecutionFrictionState = existing
        .and_then(|m| m.get(REALIZED_SLIPPAGE_SETTING))
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default();
    if merge_friction_state(&mut merged_rs, &baseline.realized_slippage) {
        let json = serde_json::to_string(&merged_rs)
            .map_err(|e| format!("serialize canonical realized_slippage failed: {e}"))?;
        put(REALIZED_SLIPPAGE_SETTING, &json)?;
    }

    // 4. Lifecycle graveyard switch (only when operator has not persisted one yet).
    if existing
        .and_then(|m| m.get(LIFECYCLE_PERSISTENCE_SETTING))
        .is_none()
    {
        let state = LifecyclePersistenceState {
            graveyard_enabled: baseline.graveyard_enabled,
            ..LifecyclePersistenceState::default()
        };
        let json = serde_json::to_string(&state)
            .map_err(|e| format!("serialize canonical lifecycle_graveyard failed: {e}"))?;
        put(LIFECYCLE_PERSISTENCE_SETTING, &json)?;
    }

    // 5. Missing default sizing / auto-route settings.
    for (key, value) in &baseline.default_settings {
        let already_set = existing.is_some_and(|m| m.contains_key(key));
        if !already_set {
            put(key, value)?;
        }
    }

    // 6. Stamp version marker so seeding runs once per baseline release.
    put(CANONICAL_BASELINE_VERSION_SETTING, &baseline.version)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::SqliteStore;
    use rust_decimal_macros::dec;

    #[test]
    fn embedded_canonical_baseline_parses_and_contains_expected_priors() {
        let b = load_canonical_baseline().expect("embedded canonical baseline must parse");
        assert!(!b.version.is_empty());
        assert!(
            b.fair_value_calibration.samples.len() >= 100,
            "expected >= 100 FV calibration samples, got {}",
            b.fair_value_calibration.samples.len()
        );
        assert!(
            b.maker_markout
                .samples
                .get("obi_pressure_5m_maker")
                .is_some_and(|v| v.len() >= 10),
            "expected maker_markout prior for obi_pressure_5m_maker"
        );
        assert!(
            b.realized_slippage
                .samples
                .get("obi_pressure_5m_maker")
                .is_some_and(|v| v.len() >= 20),
            "expected realized_slippage prior for obi_pressure_5m_maker"
        );
        assert!(!b.graveyard_enabled);
        assert_eq!(
            b.default_settings.get("BK_SIZE_PCT").map(String::as_str),
            Some("10")
        );
        assert_eq!(
            b.default_settings
                .get("strategy.auto_route")
                .map(String::as_str),
            Some("true")
        );
    }

    #[test]
    fn seed_canonical_baseline_is_idempotent_and_preserves_operator_overrides() {
        let db_path = std::env::temp_dir().join(format!(
            "bk-canonical-baseline-test-{}.sqlite",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&db_path);
        let store = SqliteStore::open(&db_path).expect("open sqlite store");
        let acct_id = blitzkrieg_market_api::AccountId::from("default");
        let scope = AccountScope::new(&acct_id);

        // Pre-populate an explicit operator override that must be preserved.
        store
            .put_setting(scope, "BK_SIZE_PCT", Some("5"))
            .expect("save override");
        // Pre-populate a richer custom friction series that must not be shrunk.
        let mut custom_mm = ExecutionFrictionState::default();
        custom_mm
            .samples
            .insert("custom_strat".to_string(), vec![dec!(0.01); 5]);
        store
            .put_setting(
                scope,
                MAKER_MARKOUT_SETTING,
                Some(&serde_json::to_string(&custom_mm).expect("json")),
            )
            .expect("save custom mm");

        let before = store.risk_db().load_settings().expect("load before");
        let seeded = seed_canonical_baseline_into_store(&store, before.get("default"), "default")
            .expect("first seed");
        assert!(seeded);

        let settings = store.risk_db().load_settings().expect("load settings");
        let def = settings.get("default").expect("default account settings");
        // Operator override preserved.
        assert_eq!(def.get("BK_SIZE_PCT").map(String::as_str), Some("5"));
        // Missing canonical default filled in.
        assert_eq!(
            def.get("strategy.auto_route").map(String::as_str),
            Some("true")
        );
        // Quant priors merged while preserving custom strategy.
        let mm: ExecutionFrictionState =
            serde_json::from_str(def.get(MAKER_MARKOUT_SETTING).expect("mm")).expect("parse mm");
        assert_eq!(mm.samples.get("custom_strat").map(Vec::len), Some(5));
        assert!(
            mm.samples
                .get("obi_pressure_5m_maker")
                .is_some_and(|v| v.len() >= 10)
        );
        // Graveyard default seeded to false.
        let gy: LifecyclePersistenceState =
            serde_json::from_str(def.get(LIFECYCLE_PERSISTENCE_SETTING).expect("gy"))
                .expect("parse gy");
        assert!(!gy.graveyard_enabled);

        // Second call is a no-op (idempotent).
        let seeded_again =
            seed_canonical_baseline_into_store(&store, settings.get("default"), "default")
                .expect("second seed");
        assert!(!seeded_again);
        drop(store);
        let _ = std::fs::remove_file(&db_path);
    }
}
