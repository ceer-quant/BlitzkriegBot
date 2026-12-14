//! Durable JSON file persistence for [`SlowMmPersistedConfig`] under the
//! sanctioned `store/` boundary.

use crate::model::{CoreError, CoreErrorCode, CoreResult};
use crate::slow_mm::SlowMmPersistedConfig;
use std::path::Path;

pub(crate) fn load_slow_mm_config(path: Option<&Path>) -> SlowMmPersistedConfig {
    let Some(p) = path else {
        return SlowMmPersistedConfig::default();
    };
    match std::fs::read_to_string(p) {
        Ok(raw) => serde_json::from_str::<SlowMmPersistedConfig>(&raw)
            .map(SlowMmPersistedConfig::sanitized)
            .unwrap_or_default(),
        Err(_) => SlowMmPersistedConfig::default(),
    }
}

pub(crate) fn save_slow_mm_config(path: &Path, cfg: &SlowMmPersistedConfig) -> CoreResult<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            CoreError::new(
                CoreErrorCode::Internal,
                format!("create slow-mm config dir: {e}"),
            )
        })?;
    }
    let json = serde_json::to_string_pretty(cfg).map_err(|e| {
        CoreError::new(
            CoreErrorCode::Internal,
            format!("serialize slow-mm config: {e}"),
        )
    })?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, format!("{json}\n")).map_err(|e| {
        CoreError::new(
            CoreErrorCode::Internal,
            format!("write slow-mm config tmp: {e}"),
        )
    })?;
    std::fs::rename(&tmp, path).map_err(|e| {
        CoreError::new(
            CoreErrorCode::Internal,
            format!("rename slow-mm config: {e}"),
        )
    })?;
    Ok(())
}
