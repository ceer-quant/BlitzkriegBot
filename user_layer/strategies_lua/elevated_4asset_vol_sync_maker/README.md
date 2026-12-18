# elevated_4asset_vol_sync_maker

**Elevated-Vol 4-Asset Full Sync Maker** — `Elevated (45-230s Left)`

- **Execution**: Pure 0%-fee Maker entry (`entry_maker = true`) + `@almach` hold-to-settlement (`holds_to_settlement = true`, `bk_thesis_death = false`).
- **Signal**: Elevated-vol Maker (0.46-0.86) when vol60 >= 12 bps and all 4 assets align >= 5 bps (15s) with self >= 8 bps.
- **107-Round 5m OOS Backtest (50/50 Train/Val, 10 shares, conservative touch-fill)**: N=61 (52/9), 83.6% WR, +67.90 (Tr +47.70 / Va +20.20), PF 2.08.
