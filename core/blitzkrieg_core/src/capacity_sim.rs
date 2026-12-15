//! Queue-position, multi-horizon markout, and 6-tier capacity curve simulator.
//!
//! Provides honest execution physics for Polymarket binary orderbooks:
//! - Dynamic binary-option taker fee curve peaking at `p = 0.50` (`0%` maker fee).
//! - Multi-level L2 book sweeping with VWAP, slippage (bps), and liquidity consumption.
//! - Back-of-queue passive fill simulation with queue-ahead depletion and partial fills.
//! - Multi-horizon post-fill markouts at `+1s`, `+5s`, `+30s`, and `+60s`.
//! - 6-tier capacity curve (`1, 5, 10, 50, 100, 1000` shares) with automatic
//!   low-capacity-trap detection.

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// Standard capacity evaluation tiers in shares.
pub const STANDARD_CAPACITY_TIERS: [f64; 6] = [1.0, 5.0, 10.0, 50.0, 100.0, 1000.0];

/// Default peak dynamic taker fee rate at `p = 0.50` (156 bps = 1.56%).
pub const DEFAULT_PEAK_TAKER_FEE_RATE: f64 = 0.0156;

const MARKOUT_1S_MS: i64 = 1_000;
const MARKOUT_5S_MS: i64 = 5_000;
const MARKOUT_30S_MS: i64 = 30_000;
const MARKOUT_60S_MS: i64 = 60_000;

/// Order direction on a binary outcome token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderSide {
    Buy,
    Sell,
}

/// Execution style for a simulated trade intent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    Maker,
    Taker,
}

/// Single L2 price level.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BookLevel {
    pub price: f64,
    pub shares: f64,
}

/// Point-in-time L2 orderbook snapshot with optional observed print volume.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct L2BookSnapshot {
    pub ts_ms: i64,
    /// Descending by price (best bid first).
    pub bids: Vec<BookLevel>,
    /// Ascending by price (best ask first).
    pub asks: Vec<BookLevel>,
    /// Optional last observed trade price during this tick interval.
    pub last_trade_price: Option<f64>,
    /// Optional observed trade volume (shares) at `last_trade_price`.
    pub last_trade_shares: f64,
}

impl L2BookSnapshot {
    pub fn best_bid(&self) -> Option<f64> {
        self.bids
            .iter()
            .filter(|l| l.price.is_finite() && l.shares > 0.0)
            .map(|l| l.price)
            .fold(None, |acc, p| Some(acc.map_or(p, |a: f64| a.max(p))))
    }

    pub fn best_ask(&self) -> Option<f64> {
        self.asks
            .iter()
            .filter(|l| l.price.is_finite() && l.shares > 0.0)
            .map(|l| l.price)
            .fold(None, |acc, p| Some(acc.map_or(p, |a: f64| a.min(p))))
    }

    pub fn mid(&self) -> Option<f64> {
        let b = self.best_bid()?;
        let a = self.best_ask()?;
        if a < b || b <= 0.0 || a <= 0.0 {
            return None;
        }
        Some((b + a) * 0.5)
    }

    pub fn depth_at_price(&self, side: OrderSide, price: f64) -> f64 {
        let levels = match side {
            OrderSide::Buy => &self.bids,
            OrderSide::Sell => &self.asks,
        };
        levels
            .iter()
            .filter(|l| (l.price - price).abs() < 1e-6 && l.shares > 0.0)
            .map(|l| l.shares)
            .sum()
    }

    pub fn total_side_depth(&self, side: OrderSide) -> f64 {
        let levels = match side {
            OrderSide::Buy => &self.asks,
            OrderSide::Sell => &self.bids,
        };
        levels
            .iter()
            .filter(|l| l.shares > 0.0 && l.price.is_finite())
            .map(|l| l.shares)
            .sum()
    }
}

/// Polymarket binary-option dynamic taker fee rate as a fraction of notional.
///
/// Peaks at `peak_rate` when `price = 0.50` and decays symmetrically as
/// `4 * p * (1 - p)` toward the `0.0` and `1.0` boundaries.
pub fn polymarket_taker_fee_rate(price: f64, peak_rate: f64) -> f64 {
    if !price.is_finite() || !peak_rate.is_finite() || peak_rate <= 0.0 {
        return 0.0;
    }
    let p = price.clamp(0.0, 1.0);
    (peak_rate * 4.0 * p * (1.0 - p)).max(0.0)
}

/// Compute fee in USD for a fill at `price` and `shares`.
///
/// Makers pay `0.0` (rebates are tracked separately if enabled); takers pay
/// `notional * polymarket_taker_fee_rate(price, peak_rate)`.
pub fn polymarket_fee_usd(mode: ExecutionMode, price: f64, shares: f64, peak_rate: f64) -> f64 {
    if shares <= 0.0 || !price.is_finite() || price <= 0.0 {
        return 0.0;
    }
    match mode {
        ExecutionMode::Maker => 0.0,
        ExecutionMode::Taker => price * shares * polymarket_taker_fee_rate(price, peak_rate),
    }
}

/// Result of sweeping an L2 orderbook for an aggressive order.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SweepResult {
    pub requested_shares: f64,
    pub filled_shares: f64,
    pub fill_rate: f64,
    pub vwap_price: f64,
    pub touch_price: f64,
    /// Adverse price impact relative to touch price, in basis points.
    pub slippage_bps: f64,
    /// Percentage of total visible opposing-side depth consumed `[0, 100]`.
    pub liquidity_consumption_pct: f64,
}

/// Walk visible L2 book depth to fill `target_shares` aggressively.
pub fn sweep_book(snapshot: &L2BookSnapshot, side: OrderSide, target_shares: f64) -> SweepResult {
    if target_shares <= 0.0 {
        return SweepResult {
            requested_shares: 0.0,
            filled_shares: 0.0,
            fill_rate: 0.0,
            vwap_price: 0.0,
            touch_price: 0.0,
            slippage_bps: 0.0,
            liquidity_consumption_pct: 0.0,
        };
    }

    let mut levels: Vec<BookLevel> = match side {
        OrderSide::Buy => snapshot
            .asks
            .iter()
            .copied()
            .filter(|l| l.price.is_finite() && l.price > 0.0 && l.shares > 0.0)
            .collect(),
        OrderSide::Sell => snapshot
            .bids
            .iter()
            .copied()
            .filter(|l| l.price.is_finite() && l.price > 0.0 && l.shares > 0.0)
            .collect(),
    };

    match side {
        OrderSide::Buy => levels.sort_by(|a, b| a.price.total_cmp(&b.price)),
        OrderSide::Sell => levels.sort_by(|a, b| b.price.total_cmp(&a.price)),
    }

    let total_depth: f64 = levels.iter().map(|l| l.shares).sum();
    let Some(touch_price) = levels.first().map(|l| l.price) else {
        return SweepResult {
            requested_shares: target_shares,
            filled_shares: 0.0,
            fill_rate: 0.0,
            vwap_price: 0.0,
            touch_price: 0.0,
            slippage_bps: 0.0,
            liquidity_consumption_pct: 0.0,
        };
    };

    let mut remaining = target_shares;
    let mut filled = 0.0;
    let mut notional = 0.0;

    for lvl in levels {
        if remaining <= 1e-12 {
            break;
        }
        let take = remaining.min(lvl.shares);
        filled += take;
        notional += take * lvl.price;
        remaining -= take;
    }

    let vwap = if filled > 0.0 {
        notional / filled
    } else {
        touch_price
    };
    let adverse_diff = match side {
        OrderSide::Buy => (vwap - touch_price).max(0.0),
        OrderSide::Sell => (touch_price - vwap).max(0.0),
    };
    let slippage_bps = if touch_price > 0.0 {
        (adverse_diff / touch_price) * 10_000.0
    } else {
        0.0
    };
    let consumption_pct = if total_depth > 0.0 {
        (filled / total_depth * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    };

    SweepResult {
        requested_shares: target_shares,
        filled_shares: filled,
        fill_rate: (filled / target_shares).clamp(0.0, 1.0),
        vwap_price: vwap,
        touch_price,
        slippage_bps,
        liquidity_consumption_pct: consumption_pct,
    }
}

/// Configuration for queue-position passive fill simulation.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueSimConfig {
    /// Fraction of observed resting-level depth decrease attributed to fills
    /// (rather than cancels behind us). Default `0.50` is conservative.
    pub depth_depletion_credit: f64,
    /// Peak dynamic taker fee rate at `p = 0.50`.
    pub peak_taker_fee_rate: f64,
    /// Optional maker rebate in USD per filled share.
    pub maker_rebate_per_share_usd: f64,
    /// Maximum resting lifetime (ms) for a passive order before timeout.
    pub maker_ttl_ms: i64,
}

impl Default for QueueSimConfig {
    fn default() -> Self {
        Self {
            depth_depletion_credit: 0.50,
            peak_taker_fee_rate: DEFAULT_PEAK_TAKER_FEE_RATE,
            maker_rebate_per_share_usd: 0.0,
            maker_ttl_ms: 15_000,
        }
    }
}

/// Multi-horizon post-fill markout summary in cents per share.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkoutSummary {
    pub samples_1s: u64,
    pub samples_5s: u64,
    pub samples_30s: u64,
    pub samples_60s: u64,
    pub mean_1s_cents: f64,
    pub mean_5s_cents: f64,
    pub mean_30s_cents: f64,
    pub mean_60s_cents: f64,
}

#[derive(Debug, Clone)]
struct ActivePassiveOrder {
    side: OrderSide,
    limit_price: f64,
    total_shares: f64,
    remaining_shares: f64,
    queue_ahead_shares: f64,
    last_observed_level_depth: f64,
    placed_at_ms: i64,
    expires_at_ms: i64,
}

#[derive(Debug, Clone)]
struct PendingFillMarkout {
    side: OrderSide,
    fill_price: f64,
    fill_ts_ms: i64,
    done_1s: bool,
    done_5s: bool,
    done_30s: bool,
    done_60s: bool,
}

/// Fill event produced by [`QueuePositionSimulator`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueFillEvent {
    pub ts_ms: i64,
    pub side: OrderSide,
    pub fill_price: f64,
    pub filled_shares: f64,
    pub is_partial: bool,
}

/// Tracks back-of-queue passive fill progression and `+1s/+5s/+30s/+60s` markouts.
#[derive(Debug, Clone)]
pub struct QueuePositionSimulator {
    cfg: QueueSimConfig,
    active: Option<ActivePassiveOrder>,
    pending_markouts: VecDeque<PendingFillMarkout>,
    m1_sum: f64,
    m1_n: u64,
    m5_sum: f64,
    m5_n: u64,
    m30_sum: f64,
    m30_n: u64,
    m60_sum: f64,
    m60_n: u64,
}

impl QueuePositionSimulator {
    pub fn new(cfg: QueueSimConfig) -> Self {
        Self {
            cfg,
            active: None,
            pending_markouts: VecDeque::new(),
            m1_sum: 0.0,
            m1_n: 0,
            m5_sum: 0.0,
            m5_n: 0,
            m30_sum: 0.0,
            m30_n: 0,
            m60_sum: 0.0,
            m60_n: 0,
        }
    }

    /// Submit a passive limit order at `limit_price`, placed behind all visible
    /// depth currently resting at `limit_price`.
    pub fn place_passive(
        &mut self,
        side: OrderSide,
        limit_price: f64,
        shares: f64,
        snapshot: &L2BookSnapshot,
    ) {
        if shares <= 0.0 || !limit_price.is_finite() || limit_price <= 0.0 {
            return;
        }
        let queue_ahead = snapshot.depth_at_price(side, limit_price).max(0.0);
        self.active = Some(ActivePassiveOrder {
            side,
            limit_price,
            total_shares: shares,
            remaining_shares: shares,
            queue_ahead_shares: queue_ahead,
            last_observed_level_depth: queue_ahead,
            placed_at_ms: snapshot.ts_ms,
            expires_at_ms: snapshot.ts_ms.saturating_add(self.cfg.maker_ttl_ms),
        });
    }

    pub fn has_active_order(&self) -> bool {
        self.active.is_some()
    }

    pub fn queue_ahead_shares(&self) -> f64 {
        self.active.as_ref().map_or(0.0, |o| o.queue_ahead_shares)
    }

    pub fn remaining_shares(&self) -> f64 {
        self.active.as_ref().map_or(0.0, |o| o.remaining_shares)
    }

    /// Advance the simulator by one L2 snapshot, updating markouts and returning
    /// any fill (partial or complete) realized on this tick.
    pub fn on_snapshot(&mut self, snapshot: &L2BookSnapshot) -> Option<QueueFillEvent> {
        if let Some(mid) = snapshot.mid() {
            self.evaluate_markouts(snapshot.ts_ms, mid);
        }

        let mut order = self.active.take()?;
        if snapshot.ts_ms <= order.placed_at_ms {
            self.active = Some(order);
            return None;
        }
        if snapshot.ts_ms > order.expires_at_ms {
            return None;
        }

        let best_bid = snapshot.best_bid();
        let best_ask = snapshot.best_ask();
        let traded_through = match order.side {
            OrderSide::Buy => best_ask.is_some_and(|a| a < order.limit_price - 1e-9),
            OrderSide::Sell => best_bid.is_some_and(|b| b > order.limit_price + 1e-9),
        };

        let mut filled_now = 0.0;
        if traded_through {
            order.queue_ahead_shares = 0.0;
            filled_now = order.remaining_shares;
            order.remaining_shares = 0.0;
        } else {
            // 1. Deplete queue from observed print volume at or through limit price.
            let mut print_volume = 0.0;
            if let Some(tp) = snapshot.last_trade_price {
                let qualifies = match order.side {
                    OrderSide::Buy => tp <= order.limit_price + 1e-9,
                    OrderSide::Sell => tp >= order.limit_price - 1e-9,
                };
                if qualifies && snapshot.last_trade_shares > 0.0 {
                    print_volume = snapshot.last_trade_shares;
                }
            }

            // 2. Also credit a conservative fraction of resting-level depth drop.
            let curr_depth = snapshot.depth_at_price(order.side, order.limit_price);
            let depth_drop = (order.last_observed_level_depth - curr_depth).max(0.0);
            order.last_observed_level_depth = curr_depth;
            let inferred_depletion = depth_drop * self.cfg.depth_depletion_credit.clamp(0.0, 1.0);

            // Avoid double-counting print volume and depth drop: take the max.
            let total_flow = print_volume.max(inferred_depletion);
            if total_flow > 0.0 {
                if total_flow <= order.queue_ahead_shares {
                    order.queue_ahead_shares -= total_flow;
                } else {
                    let overflow = total_flow - order.queue_ahead_shares;
                    order.queue_ahead_shares = 0.0;
                    let take = overflow.min(order.remaining_shares);
                    filled_now = take;
                    order.remaining_shares -= take;
                }
            }
        }

        let is_partial = order.remaining_shares > 1e-9;
        if is_partial {
            self.active = Some(order.clone());
        }

        if filled_now > 1e-9 {
            self.pending_markouts.push_back(PendingFillMarkout {
                side: order.side,
                fill_price: order.limit_price,
                fill_ts_ms: snapshot.ts_ms,
                done_1s: false,
                done_5s: false,
                done_30s: false,
                done_60s: false,
            });
            return Some(QueueFillEvent {
                ts_ms: snapshot.ts_ms,
                side: order.side,
                fill_price: order.limit_price,
                filled_shares: filled_now,
                is_partial: filled_now + 1e-9 < order.total_shares,
            });
        }
        None
    }

    /// Record a direct fill (e.g. from a taker sweep) for markout tracking.
    pub fn record_external_fill(&mut self, side: OrderSide, fill_price: f64, ts_ms: i64) {
        self.pending_markouts.push_back(PendingFillMarkout {
            side,
            fill_price,
            fill_ts_ms: ts_ms,
            done_1s: false,
            done_5s: false,
            done_30s: false,
            done_60s: false,
        });
    }

    pub fn markout_summary(&self) -> MarkoutSummary {
        MarkoutSummary {
            samples_1s: self.m1_n,
            samples_5s: self.m5_n,
            samples_30s: self.m30_n,
            samples_60s: self.m60_n,
            mean_1s_cents: round4(avg_cents(self.m1_sum, self.m1_n)),
            mean_5s_cents: round4(avg_cents(self.m5_sum, self.m5_n)),
            mean_30s_cents: round4(avg_cents(self.m30_sum, self.m30_n)),
            mean_60s_cents: round4(avg_cents(self.m60_sum, self.m60_n)),
        }
    }

    fn evaluate_markouts(&mut self, now_ms: i64, current_mid: f64) {
        for pm in &mut self.pending_markouts {
            let elapsed = now_ms.saturating_sub(pm.fill_ts_ms);
            let edge = match pm.side {
                OrderSide::Buy => current_mid - pm.fill_price,
                OrderSide::Sell => pm.fill_price - current_mid,
            };
            if !pm.done_1s && elapsed >= MARKOUT_1S_MS {
                pm.done_1s = true;
                self.m1_sum += edge;
                self.m1_n += 1;
            }
            if !pm.done_5s && elapsed >= MARKOUT_5S_MS {
                pm.done_5s = true;
                self.m5_sum += edge;
                self.m5_n += 1;
            }
            if !pm.done_30s && elapsed >= MARKOUT_30S_MS {
                pm.done_30s = true;
                self.m30_sum += edge;
                self.m30_n += 1;
            }
            if !pm.done_60s && elapsed >= MARKOUT_60S_MS {
                pm.done_60s = true;
                self.m60_sum += edge;
                self.m60_n += 1;
            }
        }
        while self.pending_markouts.front().is_some_and(|m| m.done_60s) {
            self.pending_markouts.pop_front();
        }
    }
}

/// Strategy signal scheduled against an L2 snapshot sequence.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapacitySignal {
    /// Index into the L2 snapshot slice where the signal fires.
    pub snapshot_idx: usize,
    pub side: OrderSide,
    pub mode: ExecutionMode,
    /// Limit price for Maker orders (ignored for Taker sweeps).
    pub limit_price: f64,
    /// Binary settlement payout per share (`1.0` if the token settled in-the-money, `0.0` otherwise).
    pub settlement_payout: f64,
}

/// Metrics for a single share-size tier on the capacity curve.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapacityCurvePoint {
    pub tier_shares: f64,
    pub signals: u64,
    pub filled_trades: u64,
    pub total_filled_shares: f64,
    pub notional_usd: f64,
    pub fill_rate: f64,
    pub avg_slippage_bps: f64,
    pub avg_liquidity_consumption_pct: f64,
    pub total_fees_usd: f64,
    pub gross_profit_usd: f64,
    pub gross_loss_usd: f64,
    pub net_ev_usd: f64,
    pub ev_per_trade_usd: f64,
    pub profit_factor: f64,
    pub markout: MarkoutSummary,
}

/// Full multi-tier capacity, slippage, and liquidity-consumption report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapacityCurveReport {
    pub tiers: Vec<CapacityCurvePoint>,
    /// Largest tier with `net_ev_usd > 0`, `profit_factor > 1.2`, and `fill_rate >= 0.30`.
    pub max_viable_shares: f64,
    /// True if small size (`<= 10` shares) appears profitable while scaling to
    /// `>= 100` shares destroys EV, fill rate, or consumes >50% of visible depth.
    pub low_capacity_trap: bool,
}

/// Evaluate a strategy's signals across an L2 snapshot stream for every share tier.
pub fn simulate_capacity_curve(
    snapshots: &[L2BookSnapshot],
    signals: &[CapacitySignal],
    tiers: &[f64],
    cfg: QueueSimConfig,
) -> CapacityCurveReport {
    let mut points = Vec::with_capacity(tiers.len());

    for &tier_shares in tiers {
        let point = simulate_single_tier(snapshots, signals, tier_shares, cfg);
        points.push(point);
    }

    let max_viable_shares = points
        .iter()
        .filter(|p| p.net_ev_usd > 0.0 && p.profit_factor > 1.20 && p.fill_rate >= 0.30)
        .map(|p| p.tier_shares)
        .fold(0.0, f64::max);

    let small_profitable = points
        .iter()
        .any(|p| p.tier_shares <= 10.0 && p.net_ev_usd > 0.0 && p.profit_factor > 1.0);
    let large_broken = points.iter().any(|p| {
        p.tier_shares >= 100.0
            && (p.net_ev_usd <= 0.0 || p.fill_rate < 0.25 || p.avg_liquidity_consumption_pct > 50.0)
    });

    CapacityCurveReport {
        tiers: points,
        max_viable_shares,
        low_capacity_trap: small_profitable && large_broken,
    }
}

fn simulate_single_tier(
    snapshots: &[L2BookSnapshot],
    signals: &[CapacitySignal],
    tier_shares: f64,
    cfg: QueueSimConfig,
) -> CapacityCurvePoint {
    let mut sim = QueuePositionSimulator::new(cfg);
    let mut filled_trades = 0u64;
    let mut total_filled_shares = 0.0;
    let mut notional_usd = 0.0;
    let mut slippage_sum = 0.0;
    let mut consumption_sum = 0.0;
    let mut total_fees_usd = 0.0;
    let mut gross_profit_usd = 0.0;
    let mut gross_loss_usd = 0.0;

    for sig in signals {
        let Some(entry_snap) = snapshots.get(sig.snapshot_idx) else {
            continue;
        };

        let (filled_shares, fill_price, slippage_bps, consumption_pct) = match sig.mode {
            ExecutionMode::Taker => {
                let sweep = sweep_book(entry_snap, sig.side, tier_shares);
                if sweep.filled_shares > 1e-9 {
                    sim.record_external_fill(sig.side, sweep.vwap_price, entry_snap.ts_ms);
                    // Feed subsequent snapshots so markout windows (+1s/+5s/+30s/+60s) resolve.
                    for snap in &snapshots[sig.snapshot_idx + 1..] {
                        let _ = sim.on_snapshot(snap);
                        if snap.ts_ms.saturating_sub(entry_snap.ts_ms) >= MARKOUT_60S_MS {
                            break;
                        }
                    }
                }
                (
                    sweep.filled_shares,
                    sweep.vwap_price,
                    sweep.slippage_bps,
                    sweep.liquidity_consumption_pct,
                )
            }
            ExecutionMode::Maker => {
                sim.place_passive(sig.side, sig.limit_price, tier_shares, entry_snap);
                let visible_depth = entry_snap
                    .depth_at_price(sig.side, sig.limit_price)
                    .max(1e-9);
                let mut filled_acc = 0.0;
                for snap in &snapshots[sig.snapshot_idx + 1..] {
                    if let Some(ev) = sim.on_snapshot(snap) {
                        filled_acc += ev.filled_shares;
                    }
                    let elapsed = snap.ts_ms.saturating_sub(entry_snap.ts_ms);
                    if !sim.has_active_order() && elapsed >= MARKOUT_60S_MS {
                        break;
                    }
                }
                let cons_pct =
                    (filled_acc / (visible_depth + tier_shares) * 100.0).clamp(0.0, 100.0);
                (filled_acc, sig.limit_price, 0.0, cons_pct)
            }
        };

        if filled_shares <= 1e-9 {
            continue;
        }

        filled_trades += 1;
        total_filled_shares += filled_shares;
        notional_usd += filled_shares * fill_price;
        slippage_sum += slippage_bps;
        consumption_sum += consumption_pct;

        let fee = polymarket_fee_usd(sig.mode, fill_price, filled_shares, cfg.peak_taker_fee_rate);
        let rebate = match sig.mode {
            ExecutionMode::Maker => filled_shares * cfg.maker_rebate_per_share_usd,
            ExecutionMode::Taker => 0.0,
        };
        total_fees_usd += fee;

        let raw_pnl = match sig.side {
            OrderSide::Buy => (sig.settlement_payout - fill_price) * filled_shares,
            OrderSide::Sell => (fill_price - sig.settlement_payout) * filled_shares,
        };
        let net_pnl = raw_pnl - fee + rebate;
        if net_pnl >= 0.0 {
            gross_profit_usd += net_pnl;
        } else {
            gross_loss_usd += -net_pnl;
        }
    }

    let signals_count = signals.len() as u64;
    let total_requested = tier_shares * (signals_count as f64);
    let fill_rate = if total_requested > 0.0 {
        (total_filled_shares / total_requested).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let avg_slippage_bps = if filled_trades > 0 {
        slippage_sum / (filled_trades as f64)
    } else {
        0.0
    };
    let avg_consumption_pct = if filled_trades > 0 {
        consumption_sum / (filled_trades as f64)
    } else {
        0.0
    };
    let net_ev_usd = gross_profit_usd - gross_loss_usd;
    let ev_per_trade_usd = if filled_trades > 0 {
        net_ev_usd / (filled_trades as f64)
    } else {
        0.0
    };
    let profit_factor = if gross_loss_usd > 0.0 {
        gross_profit_usd / gross_loss_usd
    } else if gross_profit_usd > 0.0 {
        99.9
    } else {
        0.0
    };

    CapacityCurvePoint {
        tier_shares,
        signals: signals_count,
        filled_trades,
        total_filled_shares: round4(total_filled_shares),
        notional_usd: round4(notional_usd),
        fill_rate: round4(fill_rate),
        avg_slippage_bps: round4(avg_slippage_bps),
        avg_liquidity_consumption_pct: round4(avg_consumption_pct),
        total_fees_usd: round4(total_fees_usd),
        gross_profit_usd: round4(gross_profit_usd),
        gross_loss_usd: round4(gross_loss_usd),
        net_ev_usd: round4(net_ev_usd),
        ev_per_trade_usd: round4(ev_per_trade_usd),
        profit_factor: round4(profit_factor),
        markout: sim.markout_summary(),
    }
}

fn avg_cents(sum: f64, n: u64) -> f64 {
    if n == 0 {
        0.0
    } else {
        (sum / (n as f64)) * 100.0
    }
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_snap(
        ts_ms: i64,
        bids: &[(f64, f64)],
        asks: &[(f64, f64)],
        trade: Option<(f64, f64)>,
    ) -> L2BookSnapshot {
        L2BookSnapshot {
            ts_ms,
            bids: bids
                .iter()
                .map(|&(price, shares)| BookLevel { price, shares })
                .collect(),
            asks: asks
                .iter()
                .map(|&(price, shares)| BookLevel { price, shares })
                .collect(),
            last_trade_price: trade.map(|t| t.0),
            last_trade_shares: trade.map_or(0.0, |t| t.1),
        }
    }

    #[test]
    fn dynamic_taker_fee_peaks_at_fifty_cents_and_vanishes_at_extremes() {
        let f_mid = polymarket_taker_fee_rate(0.50, DEFAULT_PEAK_TAKER_FEE_RATE);
        let f_30 = polymarket_taker_fee_rate(0.30, DEFAULT_PEAK_TAKER_FEE_RATE);
        let f_70 = polymarket_taker_fee_rate(0.70, DEFAULT_PEAK_TAKER_FEE_RATE);
        let f_95 = polymarket_taker_fee_rate(0.95, DEFAULT_PEAK_TAKER_FEE_RATE);

        assert!((f_mid - DEFAULT_PEAK_TAKER_FEE_RATE).abs() < 1e-9);
        assert!((f_30 - f_70).abs() < 1e-9);
        assert!(f_30 < f_mid);
        assert!(f_95 < f_30);
        assert_eq!(
            polymarket_fee_usd(
                ExecutionMode::Maker,
                0.50,
                100.0,
                DEFAULT_PEAK_TAKER_FEE_RATE
            ),
            0.0
        );
        assert!(
            polymarket_fee_usd(
                ExecutionMode::Taker,
                0.50,
                100.0,
                DEFAULT_PEAK_TAKER_FEE_RATE
            ) > 0.7
        );
    }

    #[test]
    fn l2_sweep_slippage_and_consumption_increase_monotonically_with_size() {
        let snap = mk_snap(
            1_000,
            &[(0.49, 50.0), (0.48, 100.0)],
            &[(0.51, 10.0), (0.53, 40.0), (0.58, 100.0)],
            None,
        );
        let s1 = sweep_book(&snap, OrderSide::Buy, 1.0);
        let s50 = sweep_book(&snap, OrderSide::Buy, 50.0);
        let s1000 = sweep_book(&snap, OrderSide::Buy, 1000.0);

        assert!((s1.vwap_price - 0.51).abs() < 1e-9);
        assert_eq!(s1.slippage_bps, 0.0);
        assert!(s50.vwap_price > s1.vwap_price);
        assert!(s50.slippage_bps > 0.0);
        assert!(s50.liquidity_consumption_pct > s1.liquidity_consumption_pct);
        assert!((s1000.filled_shares - 150.0).abs() < 1e-9);
        assert!(s1000.fill_rate < 0.20);
        assert!((s1000.liquidity_consumption_pct - 100.0).abs() < 1e-9);
    }

    #[test]
    fn queue_position_requires_queue_ahead_depletion_before_filling() {
        let mut sim = QueuePositionSimulator::new(QueueSimConfig::default());
        let s0 = mk_snap(0, &[(0.50, 40.0)], &[(0.52, 50.0)], None);
        sim.place_passive(OrderSide::Buy, 0.50, 20.0, &s0);
        assert!((sim.queue_ahead_shares() - 40.0).abs() < 1e-9);

        // Trade of 25 shares at 0.50 depletes queue from 40 -> 15 (zero fill yet).
        let s1 = mk_snap(1_000, &[(0.50, 15.0)], &[(0.52, 50.0)], Some((0.50, 25.0)));
        assert!(sim.on_snapshot(&s1).is_none());
        assert!((sim.queue_ahead_shares() - 15.0).abs() < 1e-9);

        // Next trade of 25 shares at 0.50 clears remaining 15 ahead + fills 10 of our 20 (partial).
        let s2 = mk_snap(2_000, &[(0.50, 10.0)], &[(0.52, 50.0)], Some((0.50, 25.0)));
        let ev1 = sim.on_snapshot(&s2).expect("expected partial fill");
        assert!((ev1.filled_shares - 10.0).abs() < 1e-9);
        assert!(ev1.is_partial);
        assert!((sim.remaining_shares() - 10.0).abs() < 1e-9);

        // Strict trade-through (ask drops to 0.49 < 0.50) fills remaining 10 shares.
        let s3 = mk_snap(3_000, &[(0.48, 30.0)], &[(0.49, 20.0)], Some((0.49, 5.0)));
        let ev2 = sim.on_snapshot(&s3).expect("expected remaining fill");
        assert!((ev2.filled_shares - 10.0).abs() < 1e-9);
        assert!(!sim.has_active_order());
    }

    #[test]
    fn multi_horizon_markout_tracks_1s_5s_30s_60s_accurately() {
        let mut sim = QueuePositionSimulator::new(QueueSimConfig::default());
        sim.record_external_fill(OrderSide::Buy, 0.50, 0);

        // Mid moves to 0.52 (+2c at +1s), 0.54 (+4c at +5s), 0.48 (-2c at +30s), 0.45 (-5c at +60s)
        let snaps = [
            mk_snap(1_000, &[(0.51, 50.0)], &[(0.53, 50.0)], None),
            mk_snap(5_000, &[(0.53, 50.0)], &[(0.55, 50.0)], None),
            mk_snap(30_000, &[(0.47, 50.0)], &[(0.49, 50.0)], None),
            mk_snap(60_000, &[(0.44, 50.0)], &[(0.46, 50.0)], None),
        ];
        for s in &snaps {
            let _ = sim.on_snapshot(s);
        }
        let m = sim.markout_summary();
        assert_eq!(m.samples_1s, 1);
        assert_eq!(m.samples_5s, 1);
        assert_eq!(m.samples_30s, 1);
        assert_eq!(m.samples_60s, 1);
        assert!((m.mean_1s_cents - 2.0).abs() < 1e-6);
        assert!((m.mean_5s_cents - 4.0).abs() < 1e-6);
        assert!((m.mean_30s_cents - (-2.0)).abs() < 1e-6);
        assert!((m.mean_60s_cents - (-5.0)).abs() < 1e-6);
    }

    #[test]
    fn six_tier_capacity_curve_flags_low_capacity_trap_on_thin_book() {
        // Thin L2 ask book: 10 shares cheap at 0.52, then steep wall at 0.85 (200 shares).
        // With 60% win rate (3 wins, 2 losses), 1-10 shares are profitable at 0.52,
        // while >= 100 shares sweep into 0.85 and flip negative EV.
        let mut snaps = Vec::new();
        let mut signals = Vec::new();
        let outcomes = [1.0, 1.0, 1.0, 0.0, 0.0];

        for (i, &payout) in outcomes.iter().enumerate() {
            let base_ts = (i as i64) * 120_000;
            let idx = snaps.len();
            snaps.push(mk_snap(
                base_ts,
                &[(0.50, 50.0)],
                &[(0.52, 10.0), (0.85, 200.0)],
                None,
            ));
            snaps.push(mk_snap(
                base_ts + 60_000,
                &[(0.51, 50.0)],
                &[(0.53, 50.0)],
                None,
            ));
            signals.push(CapacitySignal {
                snapshot_idx: idx,
                side: OrderSide::Buy,
                mode: ExecutionMode::Taker,
                limit_price: 0.52,
                settlement_payout: payout,
            });
        }

        let report = simulate_capacity_curve(
            &snaps,
            &signals,
            &STANDARD_CAPACITY_TIERS,
            QueueSimConfig::default(),
        );
        assert_eq!(report.tiers.len(), 6);
        assert!(report.tiers[0].net_ev_usd > 0.0, "1-share tier must be +EV");
        assert!(
            report.tiers[2].net_ev_usd > 0.0,
            "10-share tier must be +EV"
        );
        assert!(
            report.tiers[4].net_ev_usd < 0.0,
            "100-share tier must turn -EV from L2 slippage"
        );
        assert!(report.low_capacity_trap);
        assert!(report.max_viable_shares <= 10.0);
    }
}
