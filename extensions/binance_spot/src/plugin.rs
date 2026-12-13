//! Binance spot market plugin — registration seam for the core.

use blitzkrieg_bk_contract::{
    BoxFuture, CoreResult, DataFeed, DataFeedConfig, MarketCapabilities, MarketHost, MarketMode,
    MarketPlugin, MarketStructure, MarketType, PluginRole, TokenId,
};
use std::sync::Arc;

pub struct BinanceSpotPlugin;

impl BinanceSpotPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Default for BinanceSpotPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl MarketPlugin for BinanceSpotPlugin {
    fn name(&self) -> &str {
        "binance_spot"
    }

    fn role(&self) -> PluginRole {
        PluginRole::DataFeed
    }

    fn market_type(&self) -> MarketType {
        MarketType::Spot
    }

    /// Capabilities: websocket feed pushing real-time `@trade` ticks to the
    /// host via `on_spot`. No orderbook snapshot and no execution — this is a
    /// low-latency reference price feed only.
    fn declare_modes(&self) -> Vec<MarketMode> {
        vec![MarketMode {
            market_type: MarketType::Spot,
            structure: Some(MarketStructure::CentralLimitOrderBook),
            capabilities: MarketCapabilities::WEBSOCKET_FEED,
        }]
    }

    /// Reference spot feed has no trading rounds of its own.
    fn supported_round_secs(&self) -> Option<Vec<i64>> {
        None
    }

    fn round_labels(&self) -> &[(i64, &'static str)] {
        &[]
    }

    fn data_feed(&self) -> Option<&dyn DataFeed> {
        Some(&BINANCE_SPOT_FEED)
    }

    /// Public Binance `@trade` stream is read-only and credential-free.
    fn required_credential_env(&self) -> &[&str] {
        &[]
    }
}

// ── Data feed ──────────────────────────────────────────────────────────────

struct BinanceSpotDataFeed;

static BINANCE_SPOT_FEED: BinanceSpotDataFeed = BinanceSpotDataFeed;

impl DataFeed for BinanceSpotDataFeed {
    fn name(&self) -> &str {
        "binance-spot"
    }

    fn start<'a>(
        &'a self,
        host: Arc<dyn MarketHost>,
        config: DataFeedConfig,
        _initial_tokens: Vec<TokenId>,
    ) -> BoxFuture<'a, CoreResult<()>> {
        Box::pin(async move {
            if config.spot_assets.is_empty() {
                return Ok(());
            }
            // `binance_spot_loop` never returns (reconnects forever). It must
            // run on a background task so kernel boot is never blocked before
            // the IPC socket is bound.
            tokio::spawn(
                async move { crate::feed::binance_spot_loop(host, config.spot_assets).await },
            );
            Ok(())
        })
    }
}

#[cfg(test)]
mod start_must_return_tests {
    use super::*;

    fn data_feed_impl_src() -> &'static str {
        let src = include_str!("plugin.rs");
        let start = src
            .find("impl DataFeed for BinanceSpotDataFeed")
            .expect("DataFeed impl");
        match src[start..].find("mod start_must_return_tests") {
            Some(rel) => &src[start..start + rel],
            None => &src[start..],
        }
    }

    /// `binance_spot_loop` never returns. Awaiting it in `DataFeed::start`
    /// blocks kernel boot so the IPC socket is never bound.
    #[test]
    fn start_spawns_the_loop_and_does_not_await_it() {
        let src = data_feed_impl_src();
        assert!(
            src.contains("tokio::spawn"),
            "DataFeed::start must spawn the never-returning binance_spot_loop so the kernel can bind its IPC socket"
        );
        assert!(
            !src.contains("match crate::feed::binance_spot_loop(host, config.spot_assets).await"),
            "DataFeed::start must not await binance_spot_loop as its own future"
        );
    }

    #[test]
    fn plugin_declares_data_feed_role_and_zero_credentials() {
        let plugin = BinanceSpotPlugin::new();
        assert_eq!(plugin.name(), "binance_spot");
        assert_eq!(plugin.role(), PluginRole::DataFeed);
        assert_eq!(plugin.market_type(), MarketType::Spot);
        assert!(plugin.required_credential_env().is_empty());
        assert!(plugin.data_feed().is_some());
    }
}
