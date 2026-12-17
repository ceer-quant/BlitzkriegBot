use super::prelude::*;
use crate::schema::*;
use crate::slow_mm::SlowMmConfigPatch;

pub(crate) async fn handle_slow_mm(
    method: &str,
    core: &Arc<AsyncMutex<Core>>,
    params: Value,
) -> Result<Value, (i32, String, Option<ErrorData>)> {
    match method {
        method::SLOW_MM_STATUS => {
            let c = core.lock().await;
            serde_json::to_value(c.slow_mm_status()).map_err(|e| {
                (
                    Failure::APPLICATION,
                    format!("serialize slow_mm status: {e}"),
                    None,
                )
            })
        }
        method::SLOW_MM_CONFIG_SET => {
            let patch: SlowMmConfigPatch = match serde_json::from_value(params) {
                Ok(p) => p,
                Err(e) => {
                    return Err((
                        Failure::PARSE_ERROR,
                        format!("invalid slow_mm.config.set params: {e}"),
                        None,
                    ));
                }
            };
            let mut c = core.lock().await;
            let status = c
                .slow_mm_set_config_persisting(patch)
                .map_err(|e| (Failure::APPLICATION, e.to_string(), None))?;
            serde_json::to_value(status).map_err(|e| {
                (
                    Failure::APPLICATION,
                    format!("serialize slow_mm status: {e}"),
                    None,
                )
            })
        }
        method::SLOW_MM_RESET => {
            let mut c = core.lock().await;
            let status = c
                .slow_mm_reset_persisting()
                .map_err(|e| (Failure::APPLICATION, e.to_string(), None))?;
            serde_json::to_value(status).map_err(|e| {
                (
                    Failure::APPLICATION,
                    format!("serialize slow_mm status: {e}"),
                    None,
                )
            })
        }
        _ => Err((
            Failure::METHOD_NOT_FOUND,
            format!("unknown slow_mm method: {method}"),
            None,
        )),
    }
}
