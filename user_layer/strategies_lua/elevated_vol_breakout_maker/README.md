# elevated_vol_breakout_maker

**Elevated-Vol High-Momentum Breakout Maker** — `Elevated Volatility (60-230s Left)`

- **Execution**: Pure 0%-fee Maker entry (`entry_maker = true`) + `@almach` hold-to-settlement (`holds_to_settlement = true`, `bk_thesis_death = false`).
- **Signal**: Elevated-volatility pure Maker (0.48-0.84) targeting high-vol breakouts (vol60 >= 18 bps, sr15 >= 10 bps, sr5 >= 3 bps, open >= 8 bps).
- **107-Round 5m OOS Backtest (50/50 Train/Val, 10 shares, conservative touch-fill)**: N=29 (26/3), 89.7% WR, +$36.90 (Tr +$29.40 / Va +$7.50), PF 2.63.
