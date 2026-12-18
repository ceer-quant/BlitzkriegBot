# panic_early_btc_eth_shock_maker

**Panic Early BTC+ETH Shock Maker** — `Panic (130-275s Left)`

- **Execution**: Pure 0%-fee Maker entry (`entry_maker = true`) + `@almach` hold-to-settlement (`holds_to_settlement = true`, `bk_thesis_death = false`).
- **Signal**: Panic-exempt early Maker (0.44-0.84) when BTC & ETH both shock >= 10 bps (15s) with open >= 10 bps.
- **107-Round 5m OOS Backtest (50/50 Train/Val, 10 shares, conservative touch-fill)**: N=33 (25/8), 93.9% WR, +55.90 (Tr +54.00 / Va +1.90), PF 4.35.
