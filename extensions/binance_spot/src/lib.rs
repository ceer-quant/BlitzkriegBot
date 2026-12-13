//! Binance spot real-time reference-price extension for the Blitzkrieg trading core.
//!
//! Provides a standalone, credential-free `DataFeed` streaming the Binance
//! combined `@trade` WebSocket feed (`wss://stream.binance.com:9443/ws/...`)
//! as a low-latency leading spot price indicator alongside `extensions/chainlink`.
//!
//! Everything Binance-spot-specific lives here: the feed (`feed`), the plugin
//! registration (`plugin`), and the proxy tunnel (`proxy`). The composition root
//! (`core/blitzkrieg_launcher`) links this crate via its `binance_spot` feature
//! and the core sees only the `MarketPlugin` trait object.

use blitzkrieg_bk_contract::event_api::EventApi;
use blitzkrieg_bk_contract::execution_api::ExecutionApi;
use blitzkrieg_bk_contract::market_data_api::MarketDataApi;
use blitzkrieg_bk_contract::strategy_api::StrategyApi;
use blitzkrieg_bk_contract::types::PendingOrder;
use blitzkrieg_bk_contract::{BoxFuture, CoreError, CoreErrorCode, TokenId, TopOfBookUpdate};
use rust_decimal::Decimal;

pub mod feed;
pub mod plugin;
mod proxy;

pub use plugin::BinanceSpotPlugin;

/// Read-only spot reference feed: no orderbook surface.
#[derive(Debug, Default)]
pub struct BinanceSpotMarketData;

impl MarketDataApi for BinanceSpotMarketData {
    fn subscribe(&self, _tokens: Vec<TokenId>) -> BoxFuture<'_, Result<(), CoreError>> {
        Box::pin(async move {
            Err(CoreError::new(
                CoreErrorCode::Internal,
                "market_data_api::subscribe: binance_spot is a reference price feed only",
            ))
        })
    }

    fn best_bid_ask(&self, _token_id: &TokenId) -> Result<Option<(Decimal, Decimal)>, CoreError> {
        Err(CoreError::new(
            CoreErrorCode::Internal,
            "market_data_api::best_bid_ask: binance_spot is a reference price feed only",
        ))
    }

    fn top_of_book(&self, _token_id: &TokenId) -> Result<Option<TopOfBookUpdate>, CoreError> {
        Err(CoreError::new(
            CoreErrorCode::Internal,
            "market_data_api::top_of_book: binance_spot is a reference price feed only",
        ))
    }
}

/// Binance spot is a reference price source, never an execution venue here.
#[derive(Debug, Default)]
pub struct BinanceSpotExecutionApi;

impl ExecutionApi for BinanceSpotExecutionApi {
    fn place_order(&self, _order: &PendingOrder) -> BoxFuture<'_, Result<String, CoreError>> {
        Box::pin(async move {
            Err(CoreError::new(
                CoreErrorCode::Internal,
                "execution_api::place_order: binance_spot is a reference price feed only"
                    .to_string(),
            ))
        })
    }

    fn cancel_order(&self, _core_order_id: &str) -> BoxFuture<'_, Result<(), CoreError>> {
        Box::pin(async move {
            Err(CoreError::new(
                CoreErrorCode::Internal,
                "execution_api::cancel_order: binance_spot is a reference price feed only"
                    .to_string(),
            ))
        })
    }
}

/// Strategy lifecycle stub: Binance spot hosts no strategies.
#[derive(Debug, Default)]
pub struct BinanceSpotStrategyApi;

impl StrategyApi for BinanceSpotStrategyApi {
    fn load_strategy(&self, _name: &str) -> Result<(), CoreError> {
        Err(CoreError::new(
            CoreErrorCode::Internal,
            "strategy_api::load_strategy: no backend implements this yet".to_string(),
        ))
    }

    fn enable_strategy(&self, _name: &str) -> Result<(), CoreError> {
        Err(CoreError::new(
            CoreErrorCode::Internal,
            "strategy_api::enable_strategy: no backend implements this yet".to_string(),
        ))
    }
}

/// Event bus stub: Binance spot pushes ticks via `MarketHost::on_spot`.
#[derive(Debug, Default)]
pub struct BinanceSpotEventApi;

impl EventApi for BinanceSpotEventApi {
    fn publish(&self, topic: &str, payload: &str) -> Result<(), CoreError> {
        let _ = (topic, payload);
        Err(CoreError::new(
            CoreErrorCode::Internal,
            "event_api::publish: no backend implements this yet",
        ))
    }

    fn subscribe(&self, topic: &str) -> Result<(), CoreError> {
        let _ = topic;
        Err(CoreError::new(
            CoreErrorCode::Internal,
            "event_api::subscribe: no backend implements this yet",
        ))
    }
}
