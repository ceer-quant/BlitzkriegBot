//! Strategy genome representation, market regime taxonomy, seed library,
//! evolutionary mutation/crossover, and genealogy tracking.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Distinct market microstructure regimes targeted by the Strategy Mining Engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarketRegime {
    CalmLowVol,
    OpeningMicrostructure,
    MidRoundTrend,
    LateRoundSettlement,
    ElevatedVolatility,
    PanicExtremeVol,
    CrossAssetSync,
    UnderdogValue,
}

impl MarketRegime {
    pub const ALL: [MarketRegime; 8] = [
        Self::CalmLowVol,
        Self::OpeningMicrostructure,
        Self::MidRoundTrend,
        Self::LateRoundSettlement,
        Self::ElevatedVolatility,
        Self::PanicExtremeVol,
        Self::CrossAssetSync,
        Self::UnderdogValue,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::CalmLowVol => "Calm / Low-Vol",
            Self::OpeningMicrostructure => "Opening Microstructure",
            Self::MidRoundTrend => "Mid-Round Trend",
            Self::LateRoundSettlement => "Late-Round Settlement",
            Self::ElevatedVolatility => "Elevated Volatility",
            Self::PanicExtremeVol => "Panic / Extreme Vol",
            Self::CrossAssetSync => "Cross-Asset Sync",
            Self::UnderdogValue => "Underdog Value",
        }
    }

    pub fn slug(self) -> &'static str {
        match self {
            Self::CalmLowVol => "calm",
            Self::OpeningMicrostructure => "open",
            Self::MidRoundTrend => "mid",
            Self::LateRoundSettlement => "late",
            Self::ElevatedVolatility => "elev",
            Self::PanicExtremeVol => "panic",
            Self::CrossAssetSync => "xasset",
            Self::UnderdogValue => "underdog",
        }
    }
}

/// Asset scope filter for a strategy genome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetFilter {
    Any,
    BtcOnly,
    EthOnly,
    SolOnly,
    BtcOrEth,
    AltsOnly,
}

/// Execution style for emitted Lua strategies.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    /// Pure 0%-fee Maker entry at best bid + hold-to-settlement.
    #[default]
    MakerHoldToSettlement,
    /// Passive 0%-fee Maker resting `maker_offset_ticks` below best bid to capture
    /// adverse-selection cushion and dip-rebound payoff skew.
    MakerStepDownPassive,
    /// Aggressive Taker crossing best ask on short-lived spot/cross-asset impulse
    /// spillover, guarded by a spot-reversal `bk_thesis_death` exit.
    TakerImpulseHold,
}

impl ExecutionMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::MakerHoldToSettlement => "Pure-Maker Hold-to-Settlement",
            Self::MakerStepDownPassive => "Passive Step-Down Maker Hold-to-Settlement",
            Self::TakerImpulseHold => "Taker Impulse Hold (Spot-Reversal Guard)",
        }
    }

    pub fn is_maker(self) -> bool {
        matches!(
            self,
            Self::MakerHoldToSettlement | Self::MakerStepDownPassive
        )
    }

    pub fn has_thesis_death(self) -> bool {
        matches!(self, Self::TakerImpulseHold)
    }
}

/// Declarative, evolvable strategy genome that compiles deterministically into
/// a signed Lua strategy package + blueprint v2 + Shadow-Evolution tunables.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StrategyGenome {
    pub id: String,
    pub title: String,
    pub regime: MarketRegime,
    #[serde(default)]
    pub execution_mode: ExecutionMode,
    pub asset_filter: AssetFilter,
    pub min_px: f64,
    pub max_px: f64,
    pub min_time_left: i64,
    pub max_time_left: i64,
    pub max_spread: f64,
    pub max_entries_per_round: i64,

    // Mode-specific execution parameters (optional for backwards compatibility)
    #[serde(default)]
    pub maker_offset_ticks: Option<i64>,
    #[serde(default)]
    pub thesis_death_reversal_bps: Option<f64>,

    // Spot volatility & momentum predicates (optional thresholds)
    pub min_vol60_bps: Option<f64>,
    pub max_vol60_bps: Option<f64>,
    pub min_sr5_bps: Option<f64>,
    pub min_sr15_bps: Option<f64>,
    pub min_sr30_bps: Option<f64>,
    pub min_s_open_bps: Option<f64>,

    // Orderbook microstructure predicates
    pub min_drop25: Option<f64>,
    pub max_range25: Option<f64>,
    pub min_above_mean25: Option<f64>,
    pub min_obi: Option<f64>,
    #[serde(default)]
    pub min_obi_delta15: Option<f64>,
    #[serde(default)]
    pub min_mom_div_bps: Option<f64>,

    // Cross-asset predicates
    pub min_btc_sr15_bps: Option<f64>,
    pub min_eth_sr15_bps: Option<f64>,
    pub min_sol_sr15_bps: Option<f64>,
    pub min_btc_open_bps: Option<f64>,
    pub min_alt_outperform_bps: Option<f64>,
    pub min_aligned_fav_cnt: Option<i64>,

    // Evolutionary lineage
    pub generation: u32,
    pub parent_id: Option<String>,
    pub mutation_note: String,
}

/// Price, round-time, and spread window bounds for a `StrategyGenome`.
#[derive(Debug, Clone, Copy)]
pub struct PriceTimeWindow {
    pub min_px: f64,
    pub max_px: f64,
    pub min_time_left: i64,
    pub max_time_left: i64,
    pub max_spread: f64,
}

impl StrategyGenome {
    pub fn base(id: &str, title: &str, regime: MarketRegime, window: PriceTimeWindow) -> Self {
        Self {
            id: id.to_string(),
            title: title.to_string(),
            regime,
            execution_mode: ExecutionMode::MakerHoldToSettlement,
            asset_filter: AssetFilter::Any,
            min_px: window.min_px,
            max_px: window.max_px,
            min_time_left: window.min_time_left,
            max_time_left: window.max_time_left,
            max_spread: window.max_spread,
            max_entries_per_round: 1,
            maker_offset_ticks: None,
            thesis_death_reversal_bps: None,
            min_vol60_bps: None,
            max_vol60_bps: None,
            min_sr5_bps: None,
            min_sr15_bps: None,
            min_sr30_bps: None,
            min_s_open_bps: None,
            min_drop25: None,
            max_range25: None,
            min_above_mean25: None,
            min_obi: None,
            min_obi_delta15: None,
            min_mom_div_bps: None,
            min_btc_sr15_bps: None,
            min_eth_sr15_bps: None,
            min_sol_sr15_bps: None,
            min_btc_open_bps: None,
            min_alt_outperform_bps: None,
            min_aligned_fav_cnt: None,
            generation: 0,
            parent_id: None,
            mutation_note: "seed".to_string(),
        }
    }

    /// Human-readable description of the signal predicates for manifests & docs.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        parts.push(format!(
            "px [{:.2}, {:.2}], time_left [{}, {}]s, spread <= {:.2}",
            self.min_px, self.max_px, self.min_time_left, self.max_time_left, self.max_spread
        ));
        if let Some(v) = self.max_vol60_bps {
            parts.push(format!("vol60 <= {v:.0} bps"));
        }
        if let Some(v) = self.min_vol60_bps {
            parts.push(format!("vol60 >= {v:.0} bps"));
        }
        if let Some(v) = self.min_s_open_bps {
            parts.push(format!("s_open >= {v:.0} bps"));
        }
        if let Some(v) = self.min_sr15_bps {
            parts.push(format!("sr15 >= {v:.0} bps"));
        }
        if let Some(v) = self.min_sr5_bps {
            parts.push(format!("sr5 >= {v:.0} bps"));
        }
        if let Some(v) = self.min_sr30_bps {
            parts.push(format!("sr30 >= {v:.0} bps"));
        }
        if let Some(v) = self.min_drop25 {
            parts.push(format!("drop25 >= {v:.3}"));
        }
        if let Some(v) = self.max_range25 {
            parts.push(format!("range25 <= {v:.3}"));
        }
        if let Some(v) = self.min_above_mean25 {
            parts.push(format!("mid >= avg25 + {v:.3}"));
        }
        if let Some(v) = self.min_obi_delta15 {
            parts.push(format!("obi_delta15 >= {v:.2}"));
        }
        if let Some(v) = self.min_mom_div_bps {
            parts.push(format!("mom_div >= {v:.1} bps"));
        }
        if let Some(v) = self.min_btc_sr15_bps {
            parts.push(format!("btc_sr15 >= {v:.0} bps"));
        }
        if let Some(v) = self.min_eth_sr15_bps {
            parts.push(format!("eth_sr15 >= {v:.0} bps"));
        }
        if let Some(v) = self.min_sol_sr15_bps {
            parts.push(format!("sol_sr15 >= {v:.0} bps"));
        }
        if let Some(v) = self.min_alt_outperform_bps {
            parts.push(format!("alt_vs_btc >= {v:.0} bps"));
        }
        if let Some(v) = self.min_aligned_fav_cnt {
            parts.push(format!("aligned_fav >= {v}"));
        }
        if let Some(t) = self.maker_offset_ticks {
            parts.push(format!("offset_ticks={t}"));
        }
        if let Some(r) = self.thesis_death_reversal_bps {
            parts.push(format!("thesis_rev>={r:.1} bps"));
        }
        format!(
            "[{}] {} ({})",
            self.regime.label(),
            self.execution_mode.label(),
            parts.join(", ")
        )
    }
}

/// Curated seed library spanning all 8 market microstructure regimes.
pub fn seed_genomes() -> Vec<StrategyGenome> {
    let mut seeds = Vec::with_capacity(28);

    // 1. Calm / Low-Vol
    let mut g = StrategyGenome::base(
        "mined_calm_late_lockin",
        "Calm Late-Window Settlement Lock-In",
        MarketRegime::CalmLowVol,
        PriceTimeWindow {
            min_px: 0.65,
            max_px: 0.88,
            min_time_left: 15,
            max_time_left: 95,
            max_spread: 0.04,
        },
    );
    g.max_vol60_bps = Some(24.0);
    g.min_s_open_bps = Some(5.0);
    seeds.push(g);

    let mut g = StrategyGenome::base(
        "mined_calm_mid_drift",
        "Calm Mid-Band Spot Drift",
        MarketRegime::CalmLowVol,
        PriceTimeWindow {
            min_px: 0.45,
            max_px: 0.78,
            min_time_left: 40,
            max_time_left: 250,
            max_spread: 0.04,
        },
    );
    g.max_vol60_bps = Some(20.0);
    g.min_sr15_bps = Some(6.0);
    g.min_sr5_bps = Some(2.0);
    seeds.push(g);

    let mut g = StrategyGenome::base(
        "mined_calm_mean_reclaim",
        "Calm Above-Mean Spot Reclaim",
        MarketRegime::CalmLowVol,
        PriceTimeWindow {
            min_px: 0.50,
            max_px: 0.82,
            min_time_left: 35,
            max_time_left: 250,
            max_spread: 0.04,
        },
    );
    g.max_vol60_bps = Some(22.0);
    g.min_above_mean25 = Some(0.015);
    g.min_sr15_bps = Some(5.0);
    seeds.push(g);

    let mut g = StrategyGenome::base(
        "mined_calm_range_breakout",
        "Calm Range-Compression Breakout",
        MarketRegime::CalmLowVol,
        PriceTimeWindow {
            min_px: 0.48,
            max_px: 0.84,
            min_time_left: 35,
            max_time_left: 260,
            max_spread: 0.04,
        },
    );
    g.max_vol60_bps = Some(24.0);
    g.max_range25 = Some(0.07);
    g.min_sr15_bps = Some(7.0);
    seeds.push(g);

    // 2. Opening Microstructure
    let mut g = StrategyGenome::base(
        "mined_open_spot_jump",
        "Opening Early Spot-Jump",
        MarketRegime::OpeningMicrostructure,
        PriceTimeWindow {
            min_px: 0.50,
            max_px: 0.82,
            min_time_left: 180,
            max_time_left: 285,
            max_spread: 0.05,
        },
    );
    g.min_s_open_bps = Some(8.0);
    g.min_sr15_bps = Some(6.0);
    seeds.push(g);

    let mut g = StrategyGenome::base(
        "mined_open_dip_reclaim",
        "Opening Dip Spot-Reclaim",
        MarketRegime::OpeningMicrostructure,
        PriceTimeWindow {
            min_px: 0.42,
            max_px: 0.80,
            min_time_left: 150,
            max_time_left: 285,
            max_spread: 0.05,
        },
    );
    g.min_drop25 = Some(0.02);
    g.min_sr15_bps = Some(7.0);
    g.min_sr5_bps = Some(2.0);
    seeds.push(g);

    let mut g = StrategyGenome::base(
        "mined_open_mean_pop",
        "Opening Above-Mean Pop",
        MarketRegime::OpeningMicrostructure,
        PriceTimeWindow {
            min_px: 0.48,
            max_px: 0.82,
            min_time_left: 160,
            max_time_left: 285,
            max_spread: 0.05,
        },
    );
    g.min_above_mean25 = Some(0.02);
    g.min_s_open_bps = Some(6.0);
    seeds.push(g);

    // 3. Mid-Round Trend & Reversal
    let mut g = StrategyGenome::base(
        "mined_mid_spot_accel",
        "Mid-Round Spot Acceleration",
        MarketRegime::MidRoundTrend,
        PriceTimeWindow {
            min_px: 0.55,
            max_px: 0.86,
            min_time_left: 80,
            max_time_left: 200,
            max_spread: 0.05,
        },
    );
    g.min_s_open_bps = Some(10.0);
    g.min_sr15_bps = Some(6.0);
    seeds.push(g);

    let mut g = StrategyGenome::base(
        "mined_mid_mean_reclaim",
        "Mid-Round Above-Mean Reclaim",
        MarketRegime::MidRoundTrend,
        PriceTimeWindow {
            min_px: 0.52,
            max_px: 0.85,
            min_time_left: 75,
            max_time_left: 200,
            max_spread: 0.04,
        },
    );
    g.min_above_mean25 = Some(0.02);
    g.min_sr15_bps = Some(6.0);
    seeds.push(g);

    let mut g = StrategyGenome::base(
        "mined_mid_open_lag",
        "Mid-Round Spot-Open Fair-Value Lag",
        MarketRegime::MidRoundTrend,
        PriceTimeWindow {
            min_px: 0.45,
            max_px: 0.76,
            min_time_left: 70,
            max_time_left: 210,
            max_spread: 0.05,
        },
    );
    g.min_s_open_bps = Some(12.0);
    g.min_sr15_bps = Some(5.0);
    seeds.push(g);

    let mut g = StrategyGenome::base(
        "mined_mid_dip_snapback",
        "Mid-Round Book-Dip Snapback",
        MarketRegime::MidRoundTrend,
        PriceTimeWindow {
            min_px: 0.42,
            max_px: 0.82,
            min_time_left: 75,
            max_time_left: 205,
            max_spread: 0.05,
        },
    );
    g.min_drop25 = Some(0.03);
    g.min_sr15_bps = Some(8.0);
    g.min_sr5_bps = Some(2.0);
    seeds.push(g);

    // 4. Late-Round Settlement
    let mut g = StrategyGenome::base(
        "mined_late_fav_lockin",
        "Late-Window Spot-Backed Lock-In",
        MarketRegime::LateRoundSettlement,
        PriceTimeWindow {
            min_px: 0.65,
            max_px: 0.88,
            min_time_left: 15,
            max_time_left: 90,
            max_spread: 0.04,
        },
    );
    g.min_s_open_bps = Some(5.0);
    seeds.push(g);

    let mut g = StrategyGenome::base(
        "mined_late_mean_hold",
        "Late-Window Above-Mean Hold",
        MarketRegime::LateRoundSettlement,
        PriceTimeWindow {
            min_px: 0.62,
            max_px: 0.88,
            min_time_left: 15,
            max_time_left: 95,
            max_spread: 0.04,
        },
    );
    g.min_above_mean25 = Some(0.01);
    g.min_s_open_bps = Some(6.0);
    seeds.push(g);

    let mut g = StrategyGenome::base(
        "mined_late_btc_anchor",
        "Late-Window BTC Anchor Settlement",
        MarketRegime::LateRoundSettlement,
        PriceTimeWindow {
            min_px: 0.62,
            max_px: 0.90,
            min_time_left: 15,
            max_time_left: 110,
            max_spread: 0.04,
        },
    );
    g.asset_filter = AssetFilter::BtcOnly;
    g.min_s_open_bps = Some(6.0);
    seeds.push(g);

    // 5. Elevated Volatility
    let mut g = StrategyGenome::base(
        "mined_elev_vol_snapback",
        "Elevated-Vol Book-Lag Snapback",
        MarketRegime::ElevatedVolatility,
        PriceTimeWindow {
            min_px: 0.40,
            max_px: 0.85,
            min_time_left: 30,
            max_time_left: 260,
            max_spread: 0.05,
        },
    );
    g.min_vol60_bps = Some(15.0);
    g.min_drop25 = Some(0.03);
    g.min_sr15_bps = Some(8.0);
    seeds.push(g);

    let mut g = StrategyGenome::base(
        "mined_elev_open_leader",
        "Elevated-Vol Open-Lead Continuation",
        MarketRegime::ElevatedVolatility,
        PriceTimeWindow {
            min_px: 0.56,
            max_px: 0.88,
            min_time_left: 25,
            max_time_left: 250,
            max_spread: 0.05,
        },
    );
    g.min_vol60_bps = Some(16.0);
    g.min_s_open_bps = Some(10.0);
    g.min_sr15_bps = Some(5.0);
    seeds.push(g);

    let mut g = StrategyGenome::base(
        "mined_elev_late_winner",
        "Elevated-Vol Late Winner Lock",
        MarketRegime::ElevatedVolatility,
        PriceTimeWindow {
            min_px: 0.64,
            max_px: 0.90,
            min_time_left: 15,
            max_time_left: 110,
            max_spread: 0.05,
        },
    );
    g.min_vol60_bps = Some(15.0);
    g.min_s_open_bps = Some(8.0);
    seeds.push(g);

    // 6. Panic / Extreme Volatility
    let mut g = StrategyGenome::base(
        "mined_panic_flight_winner",
        "Panic Flight-to-Winner Settlement",
        MarketRegime::PanicExtremeVol,
        PriceTimeWindow {
            min_px: 0.60,
            max_px: 0.92,
            min_time_left: 20,
            max_time_left: 240,
            max_spread: 0.06,
        },
    );
    g.min_vol60_bps = Some(25.0);
    g.min_s_open_bps = Some(10.0);
    seeds.push(g);

    let mut g = StrategyGenome::base(
        "mined_panic_spot_crush",
        "Panic 30s-Impulse Spot Crush",
        MarketRegime::PanicExtremeVol,
        PriceTimeWindow {
            min_px: 0.58,
            max_px: 0.90,
            min_time_left: 20,
            max_time_left: 240,
            max_spread: 0.06,
        },
    );
    g.min_vol60_bps = Some(24.0);
    g.min_sr30_bps = Some(12.0);
    g.min_s_open_bps = Some(10.0);
    seeds.push(g);

    let mut g = StrategyGenome::base(
        "mined_panic_v_reversal",
        "Panic Deep-Drop V-Reversal",
        MarketRegime::PanicExtremeVol,
        PriceTimeWindow {
            min_px: 0.35,
            max_px: 0.82,
            min_time_left: 30,
            max_time_left: 260,
            max_spread: 0.06,
        },
    );
    g.min_drop25 = Some(0.05);
    g.min_sr15_bps = Some(8.0);
    g.min_sr5_bps = Some(3.0);
    seeds.push(g);

    // 7. Cross-Asset Sync & Lead-Lag
    let mut g = StrategyGenome::base(
        "mined_tri_asset_sync",
        "BTC+ETH+SOL Tri-Asset Spot Sync",
        MarketRegime::CrossAssetSync,
        PriceTimeWindow {
            min_px: 0.50,
            max_px: 0.90,
            min_time_left: 25,
            max_time_left: 260,
            max_spread: 0.05,
        },
    );
    g.min_btc_sr15_bps = Some(8.0);
    g.min_eth_sr15_bps = Some(8.0);
    g.min_sol_sr15_bps = Some(8.0);
    seeds.push(g);

    let mut g = StrategyGenome::base(
        "mined_btc_eth_sync",
        "BTC+ETH Dual-Major Spot Sync",
        MarketRegime::CrossAssetSync,
        PriceTimeWindow {
            min_px: 0.50,
            max_px: 0.88,
            min_time_left: 25,
            max_time_left: 260,
            max_spread: 0.05,
        },
    );
    g.asset_filter = AssetFilter::BtcOrEth;
    g.min_btc_sr15_bps = Some(10.0);
    g.min_eth_sr15_bps = Some(10.0);
    seeds.push(g);

    let mut g = StrategyGenome::base(
        "mined_btc_lead_alt",
        "BTC-Lead Altcoin Catch-Up",
        MarketRegime::CrossAssetSync,
        PriceTimeWindow {
            min_px: 0.52,
            max_px: 0.86,
            min_time_left: 25,
            max_time_left: 250,
            max_spread: 0.05,
        },
    );
    g.asset_filter = AssetFilter::AltsOnly;
    g.min_btc_open_bps = Some(10.0);
    g.min_btc_sr15_bps = Some(6.0);
    g.min_sr5_bps = Some(2.0);
    seeds.push(g);

    let mut g = StrategyGenome::base(
        "mined_alt_beta_outperform",
        "High-Beta Altcoin Spot Outperformer",
        MarketRegime::CrossAssetSync,
        PriceTimeWindow {
            min_px: 0.48,
            max_px: 0.86,
            min_time_left: 25,
            max_time_left: 250,
            max_spread: 0.05,
        },
    );
    g.asset_filter = AssetFilter::AltsOnly;
    g.min_sr15_bps = Some(10.0);
    g.min_alt_outperform_bps = Some(4.0);
    g.min_sr5_bps = Some(3.0);
    seeds.push(g);

    // 8. Asset-Specific Anchor & Underdog Value
    let mut g = StrategyGenome::base(
        "mined_btc_anchor_trend",
        "BTC Primary-Anchor Spot Trend",
        MarketRegime::LateRoundSettlement,
        PriceTimeWindow {
            min_px: 0.58,
            max_px: 0.90,
            min_time_left: 25,
            max_time_left: 240,
            max_spread: 0.04,
        },
    );
    g.asset_filter = AssetFilter::BtcOnly;
    g.min_s_open_bps = Some(8.0);
    seeds.push(g);

    let mut g = StrategyGenome::base(
        "mined_underdog_spot_rev",
        "Asymmetric Underdog Spot-Reversal",
        MarketRegime::UnderdogValue,
        PriceTimeWindow {
            min_px: 0.20,
            max_px: 0.45,
            min_time_left: 40,
            max_time_left: 250,
            max_spread: 0.05,
        },
    );
    g.min_sr15_bps = Some(8.0);
    g.min_sr5_bps = Some(3.0);
    seeds.push(g);

    let mut g = StrategyGenome::base(
        "mined_mean_reclaim_drift",
        "All-Regime Above-Mean Spot Drift",
        MarketRegime::MidRoundTrend,
        PriceTimeWindow {
            min_px: 0.52,
            max_px: 0.86,
            min_time_left: 30,
            max_time_left: 250,
            max_spread: 0.04,
        },
    );
    g.min_above_mean25 = Some(0.02);
    g.min_sr15_bps = Some(6.0);
    seeds.push(g);

    // 9. Multi-mechanism execution seeds (Taker impulse + Passive step-down maker)
    let mut g = StrategyGenome::base(
        "mined_taker_btc_lead_spillover",
        "BTC-to-Alt Taker Impulse Spillover",
        MarketRegime::CrossAssetSync,
        PriceTimeWindow {
            min_px: 0.35,
            max_px: 0.68,
            min_time_left: 35,
            max_time_left: 240,
            max_spread: 0.02,
        },
    );
    g.execution_mode = ExecutionMode::TakerImpulseHold;
    g.asset_filter = AssetFilter::AltsOnly;
    g.min_btc_sr15_bps = Some(10.0);
    g.min_sr5_bps = Some(3.0);
    g.thesis_death_reversal_bps = Some(6.0);
    seeds.push(g);

    let mut g = StrategyGenome::base(
        "mined_taker_panic_impulse",
        "Panic Spot-Impulse Taker",
        MarketRegime::PanicExtremeVol,
        PriceTimeWindow {
            min_px: 0.45,
            max_px: 0.78,
            min_time_left: 30,
            max_time_left: 220,
            max_spread: 0.03,
        },
    );
    g.execution_mode = ExecutionMode::TakerImpulseHold;
    g.min_vol60_bps = Some(24.0);
    g.min_sr15_bps = Some(10.0);
    g.min_s_open_bps = Some(10.0);
    g.thesis_death_reversal_bps = Some(8.0);
    seeds.push(g);

    let mut g = StrategyGenome::base(
        "mined_passive_dip_cushion",
        "Step-Down Passive Dip-Rebound Maker",
        MarketRegime::OpeningMicrostructure,
        PriceTimeWindow {
            min_px: 0.45,
            max_px: 0.84,
            min_time_left: 30,
            max_time_left: 260,
            max_spread: 0.04,
        },
    );
    g.execution_mode = ExecutionMode::MakerStepDownPassive;
    g.maker_offset_ticks = Some(1);
    g.min_drop25 = Some(0.03);
    g.min_s_open_bps = Some(6.0);
    seeds.push(g);

    let mut g = StrategyGenome::base(
        "mined_passive_panic_vacuum",
        "Panic Liquidity-Vacuum Step-Down Maker",
        MarketRegime::PanicExtremeVol,
        PriceTimeWindow {
            min_px: 0.40,
            max_px: 0.85,
            min_time_left: 25,
            max_time_left: 240,
            max_spread: 0.06,
        },
    );
    g.execution_mode = ExecutionMode::MakerStepDownPassive;
    g.maker_offset_ticks = Some(2);
    g.min_vol60_bps = Some(22.0);
    g.min_drop25 = Some(0.04);
    seeds.push(g);

    // 10. Orthogonal L2 depth-flow & multi-horizon momentum-divergence seeds
    let mut g = StrategyGenome::base(
        "mined_l2_obi_surge_maker",
        "L2 Orderbook Imbalance Surge Maker",
        MarketRegime::OpeningMicrostructure,
        PriceTimeWindow {
            min_px: 0.45,
            max_px: 0.82,
            min_time_left: 40,
            max_time_left: 270,
            max_spread: 0.04,
        },
    );
    g.min_obi_delta15 = Some(0.20);
    g.min_obi = Some(0.05);
    seeds.push(g);

    let mut g = StrategyGenome::base(
        "mined_l2_depth_sweep_taker",
        "L2 Depth Sweep & Impulse Taker",
        MarketRegime::ElevatedVolatility,
        PriceTimeWindow {
            min_px: 0.42,
            max_px: 0.78,
            min_time_left: 30,
            max_time_left: 240,
            max_spread: 0.03,
        },
    );
    g.execution_mode = ExecutionMode::TakerImpulseHold;
    g.min_obi_delta15 = Some(0.25);
    g.min_mom_div_bps = Some(3.0);
    g.thesis_death_reversal_bps = Some(6.0);
    seeds.push(g);

    let mut g = StrategyGenome::base(
        "mined_mom_div_inflection_maker",
        "Multi-Horizon Momentum Inflection Step-Down Maker",
        MarketRegime::UnderdogValue,
        PriceTimeWindow {
            min_px: 0.22,
            max_px: 0.50,
            min_time_left: 40,
            max_time_left: 250,
            max_spread: 0.05,
        },
    );
    g.execution_mode = ExecutionMode::MakerStepDownPassive;
    g.maker_offset_ticks = Some(1);
    g.min_mom_div_bps = Some(4.0);
    seeds.push(g);

    seeds
}

/// Deterministic PRNG (xorshift64*) for reproducible evolutionary mutations.
#[derive(Debug, Clone)]
pub struct DeterministicRng(u64);

impl DeterministicRng {
    pub fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9E37_79B9_7F4A_7C15
        } else {
            seed
        })
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / ((1u64 << 53) as f64)
    }

    pub fn range_f64(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.next_f64()
    }
}

/// Mutate a parent genome into a new child generation with bounded parameter perturbations.
pub fn mutate_genome(
    parent: &StrategyGenome,
    child_idx: usize,
    rng: &mut DeterministicRng,
) -> StrategyGenome {
    let mut child = parent.clone();
    child.generation = parent.generation + 1;
    child.parent_id = Some(parent.id.clone());
    child.id = format!(
        "{}_g{}_{}",
        parent
            .id
            .trim_end_matches(|c: char| c.is_ascii_digit() || c == '_' || c == 'g'),
        child.generation,
        child_idx
    );

    let d_min_px = (rng.range_f64(-0.04, 0.04) * 100.0).round() / 100.0;
    let d_max_px = (rng.range_f64(-0.03, 0.03) * 100.0).round() / 100.0;
    child.min_px = (parent.min_px + d_min_px).clamp(0.15, 0.85);
    child.max_px = (parent.max_px + d_max_px).clamp(child.min_px + 0.10, 0.94);

    let d_tl = (rng.range_f64(-15.0, 15.0)).round() as i64;
    child.min_time_left = (parent.min_time_left + d_tl).clamp(12, 220);
    child.max_time_left = (parent.max_time_left + d_tl).clamp(child.min_time_left + 30, 290);

    let mut notes = Vec::new();
    notes.push(format!("px[{:.2},{:.2}]", child.min_px, child.max_px));
    notes.push(format!(
        "tl[{},{}]",
        child.min_time_left, child.max_time_left
    ));

    if let Some(v) = parent.min_sr15_bps {
        let nv = (v + rng.range_f64(-2.0, 3.0)).round().clamp(3.0, 20.0);
        child.min_sr15_bps = Some(nv);
        notes.push(format!("sr15>={nv:.0}"));
    }
    if let Some(v) = parent.min_s_open_bps {
        let nv = (v + rng.range_f64(-2.0, 3.0)).round().clamp(3.0, 25.0);
        child.min_s_open_bps = Some(nv);
        notes.push(format!("open>={nv:.0}"));
    }
    if let Some(v) = parent.max_vol60_bps {
        let nv = (v + rng.range_f64(-4.0, 4.0)).round().clamp(12.0, 40.0);
        child.max_vol60_bps = Some(nv);
        notes.push(format!("vol<={nv:.0}"));
    }
    if let Some(v) = parent.min_vol60_bps {
        let nv = (v + rng.range_f64(-3.0, 4.0)).round().clamp(10.0, 35.0);
        child.min_vol60_bps = Some(nv);
        notes.push(format!("vol>={nv:.0}"));
    }
    if let Some(v) = parent.min_obi_delta15 {
        let nv = ((v + rng.range_f64(-0.08, 0.08)) * 100.0).round() / 100.0;
        let nv = nv.clamp(0.05, 0.60);
        child.min_obi_delta15 = Some(nv);
        notes.push(format!("obi_d15>={nv:.2}"));
    }
    if let Some(v) = parent.min_mom_div_bps {
        let nv = (v + rng.range_f64(-2.0, 2.5)).round().clamp(1.0, 15.0);
        child.min_mom_div_bps = Some(nv);
        notes.push(format!("mom_div>={nv:.0}"));
    }
    // Occasionally explore an adjacent execution mechanism so evolution can
    // compare passive maker, step-down maker, and impulse taker empirically.
    if rng.next_f64() < 0.15 {
        let has_impulse = child.min_sr15_bps.is_some()
            || child.min_sr5_bps.is_some()
            || child.min_btc_sr15_bps.is_some();
        child.execution_mode = match parent.execution_mode {
            ExecutionMode::MakerHoldToSettlement if has_impulse && rng.next_f64() < 0.5 => {
                ExecutionMode::TakerImpulseHold
            }
            ExecutionMode::MakerHoldToSettlement => ExecutionMode::MakerStepDownPassive,
            ExecutionMode::MakerStepDownPassive => ExecutionMode::MakerHoldToSettlement,
            ExecutionMode::TakerImpulseHold => ExecutionMode::MakerHoldToSettlement,
        };
        notes.push(format!("mode={:?}", child.execution_mode));
    }
    match child.execution_mode {
        ExecutionMode::MakerHoldToSettlement => {
            child.maker_offset_ticks = None;
            child.thesis_death_reversal_bps = None;
        }
        ExecutionMode::MakerStepDownPassive => {
            let base = child.maker_offset_ticks.unwrap_or(1);
            let delta = if rng.next_f64() < 0.5 { -1 } else { 1 };
            let nt = (base + delta).clamp(1, 3);
            child.maker_offset_ticks = Some(nt);
            child.thesis_death_reversal_bps = None;
            notes.push(format!("offset_ticks={nt}"));
        }
        ExecutionMode::TakerImpulseHold => {
            let base = child.thesis_death_reversal_bps.unwrap_or(6.0);
            let nr = (base + rng.range_f64(-2.0, 2.0)).round().clamp(3.0, 15.0);
            child.thesis_death_reversal_bps = Some(nr);
            child.maker_offset_ticks = None;
            notes.push(format!("thesis_rev>={nr:.0}"));
        }
    }
    child.mutation_note = notes.join(", ");
    child
}

/// Persistent evolutionary genealogy ledger saved across mining cycles.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GenealogyLedger {
    pub total_cycles: u64,
    /// Cumulative number of strategy genomes / hypotheses evaluated across all
    /// historical mining cycles (feeds Deflated Sharpe Ratio & BH-FDR / Holm
    /// multiple-testing correction to prevent adaptive multi-round overfitting).
    #[serde(default)]
    pub cumulative_trials: usize,
    pub last_cycle_ts_ms: i64,
    pub champions: BTreeMap<String, ChampionRecord>,
    pub retired: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChampionRecord {
    pub genome: StrategyGenome,
    pub stone_trades: usize,
    pub stone_wins: usize,
    pub stone_net_pnl_usd: f64,
    pub stone_ev_usd: f64,
    pub stone_profit_factor: f64,
    pub stone_max_dd_usd: f64,
    pub promoted_at_ms: i64,
}
