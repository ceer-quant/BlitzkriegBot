//! Durable JSON file persistence for [`HedgeConfig`] under the sanctioned
//! `store/` boundary.

use crate::model::{CoreError, CoreErrorCode, CoreResult};
use crate::service::HedgeConfig;
use std::path::Path;

pub(crate) fn load_hedge_config(path: Option<&Path>) -> HedgeConfig {
    let Some(p) = path else {
        return HedgeConfig::default();
    };
    match std::fs::read_to_string(p) {
        Ok(raw) => match serde_json::from_str::<HedgeConfig>(&raw) {
            Ok(mut cfg) => {
                cfg.profiles.retain(|prof| {
                    crate::service::STANDARD_HEDGE_PROFILES.contains(&prof.name.as_str())
                });
                for &std_name in crate::service::STANDARD_HEDGE_PROFILES {
                    if !cfg.profiles.iter().any(|p| p.name == std_name) {
                        cfg.profiles.push(crate::service::HedgeProfileConfig {
                            name: std_name.to_string(),
                            enabled: false,
                            assets: "BTC,ETH,SOL,XRP".to_string(),
                        });
                    }
                }
                // Standalone hedge mode retired: ensure legacy hedge-config.json
                // files on disk cannot re-enable standalone pair_* strategies.
                cfg.enabled = false;
                for prof in &mut cfg.profiles {
                    prof.enabled = false;
                }
                cfg
            }
            Err(_) => HedgeConfig::default(),
        },
        Err(_) => HedgeConfig::default(),
    }
}

pub(crate) fn save_hedge_config(path: &Path, cfg: &HedgeConfig) -> CoreResult<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            CoreError::new(
                CoreErrorCode::Internal,
                format!("create hedge config dir: {e}"),
            )
        })?;
    }
    let json = serde_json::to_string_pretty(cfg).map_err(|e| {
        CoreError::new(
            CoreErrorCode::Internal,
            format!("serialize hedge config: {e}"),
        )
    })?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, format!("{json}\n")).map_err(|e| {
        CoreError::new(
            CoreErrorCode::Internal,
            format!("write hedge config tmp: {e}"),
        )
    })?;
    std::fs::rename(&tmp, path).map_err(|e| {
        CoreError::new(CoreErrorCode::Internal, format!("rename hedge config: {e}"))
    })?;
    Ok(())
}
