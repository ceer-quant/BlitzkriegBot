# 策略库总览（v0.4.6 现役 24 正交策略池）

> **v0.4.6 更新说明**：仓库在 0.4.6 中完成了负期望策略清理（永久移除旧 `calm_*` 系列、`thin_bid_rebound`、`range_snap`、`strike_drift`、`flush_bounce`），将 `user_layer/strategies_lua/` 现役生产策略池精炼为覆盖全部 6 种 `MarketPattern` 微观形态、Pair 合并收集与 Slow-MM 做市的 **24 套正交策略**；并为 12 套核心 `*_5m_maker` 策略接入 `passive_reprice` 与 `entry_maker_timeout_ms: 500` 动量 Maker 缓冲（PR #699–#701、#705、#718、#720、#722）。下方仍保留 v0.4.5 的 64 策略历史盲测归档以供对照。

## v0.4.6 现役 24 套策略包（`user_layer/strategies_lua/`）

| 策略家族 | 数量 | 策略包清单 | 执行特征 |
| --- | ---: | --- | --- |
| **回归 / Fade（Maker）** | 6 | `reversion_fade_5m_maker`、`squeeze_fade_5m_maker`、`mid_snapback_5m_maker`、`consensus_fade_5m_maker`、`thin_book_anchor_5m_maker`、`panic_rebound_5m_maker` | `passive_reprice: true`（默认 5000ms） |
| **动量 / 方向（Maker 缓冲）** | 6 | `obi_pressure_5m_maker`、`trend_pullback_5m_maker`、`vol_squeeze_5m_maker`、`late_drift_5m_maker`、`beta_diverge_5m_maker`、`panic_lockin_5m_maker` | `passive_reprice: true` + `entry_maker_timeout_ms: 500` |
| **纯 Taker 领先** | 1 | `btc_lead_lag_5m_taker` | 现货领先脉冲吃单 |
| **Elevated 高波动专项** | 4 | `elevated_agree_5m_maker`、`elevated_dual_5m_maker`、`elevated_mom_5m_maker`、`elevated_snr_5m_maker` | Elevated 体制专项 5m Maker |
| **Panic 极端行情专项** | 3 | `panic_crush_5m_maker`、`panic_dual_5m_maker`、`panic_mom_5m_maker`（另含上方 `panic_lockin` / `panic_rebound` 共 5 套） | Panic 体制全豁免 |
| **Pair 合并收集器** | 3 | `pair_mid_5m_maker`、`pair_passive_5m_maker`、`pair_tight_5m_maker` | 跨形态常驻，豁免二次合成对冲 |
| **做市引擎** | 1 | `passive_market_maker` | Slow-MM 专用做市策略 |

---

## 历史归档：v0.4.5 64 策略全量盲测表（已由 v0.4.6 24 策略池替代）

仓库在 0.4.5 阶段曾维护面向 **智能路由（Normal / Elevated / Panic）** 的 **64 策略全量高胜率低回撤重构**（60 个零相似性 5m Maker + 4 个核心架构策略，搭配尾盘 `<=120s` 1.0x / 早盘 `>120s` 0.50x 自动分层轻仓）：

- **零相似性硬验证**：60 个 5m Maker 策略（20 Normal + 20 Elevated + 20 Panic）在 30% 严格盲测集上全部 **1,770 组两两配对最高 Jaccard 重叠度仅为 `0.190`**（严格低于 `0.20` 零克隆红线）。
- **高胜率低回撤组合表现（Strict Blind 30%，尾盘 1.0x / 早盘 0.50x）**：盲测组合总笔数 **5,293**（尾盘 3,090 + 早盘 2,203），组合胜率 **94.50%**，盈利因子 **PF = 2.11**，单笔期望 **EV = +6.06%**，盲测净收益 **+$25,410**，最大回撤仅 **$752**，收益回撤比 **33.8x**；其中 **19 / 60** 个策略在严格盲测集上实现 **100.0% 零亏损**。
- **尾盘主力 + 分层轻仓**：通过引擎层 `early_entry_size_scale`（默认 `BK_EARLY_ENTRY_CUTOFF_SECS=120`、`BK_EARLY_ENTRY_SIZE_SCALE=0.50`），尾盘高确定性窗口保持全仓，早中盘精英策略自动半仓，大幅削减中盘 V 型反转回撤。
- **全自动研究管线**：详见 [全自动 27 天回测与正期望策略挖掘](/autonomous-backtest-mining)。

## Normal / Calm 路由池（20 个零相似性正交策略）

| 策略 | 价格带 | 时间窗 | Blind 笔数 | Blind 胜率 | Blind PF | Blind 净利 | Blind MaxDD |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: |
| [`calm_sol_dn_dual_20s_maker`](./calm_sol_dn_dual_20s_maker) | 0.84-0.95 | 20-105s | 46 | **100.0%** | **99.90** | +519 | $0 |
| [`calm_maj_dn_snr_30s_maker`](./calm_maj_dn_snr_30s_maker) | 0.85-0.96 | 30-120s | 55 | **100.0%** | **99.90** | +466 | $0 |
| [`calm_sol_both_deepdip_45s_maker`](./calm_sol_both_deepdip_45s_maker) | 0.80-0.92 | 45-160s | 21 | **100.0%** | **99.90** | +383 | $0 |
| [`calm_late_lockin_maker`](./calm_late_lockin_maker) | 0.85-0.96 | 20-100s | 22 | **100.0%** | **99.90** | +192 | $0 |
| [`calm_all_dn_agree4_15s_maker`](./calm_all_dn_agree4_15s_maker) | 0.85-0.96 | 15-65s | 23 | **100.0%** | **99.90** | +192 | $0 |
| [`calm_sol_both_ultra_15s_maker`](./calm_sol_both_ultra_15s_maker) | 0.85-0.96 | 15-65s | 20 | **100.0%** | **99.90** | +174 | $0 |
| [`calm_btc_dn_btclead_30s_maker`](./calm_btc_dn_btclead_30s_maker) | 0.88-0.97 | 30-90s | 18 | **100.0%** | **99.90** | +125 | $0 |
| [`calm_maj_dn_fastreb_180s_maker`](./calm_maj_dn_fastreb_180s_maker) | 0.88-0.97 | 180-275s | 41 | **97.6%** | **3.51** | +251 | $100 |
| [`calm_sol_both_drift_20s_maker`](./calm_sol_both_drift_20s_maker) | 0.80-0.92 | 20-100s | 43 | **95.3%** | **3.06** | +412 | $100 |
| [`calm_all_both_ultra_15s_maker`](./calm_all_both_ultra_15s_maker) | 0.78-0.90 | 15-65s | 32 | **93.8%** | **2.60** | +319 | $110 |
| [`calm_btc_both_lockin_180s_maker`](./calm_btc_both_lockin_180s_maker) | 0.88-0.97 | 180-275s | 81 | **96.3%** | **2.40** | +421 | $100 |
| [`calm_maj_both_agree4_20s_maker`](./calm_maj_both_agree4_20s_maker) | 0.88-0.97 | 20-100s | 67 | **97.0%** | **2.28** | +255 | $100 |
| [`calm_eth_up_lockin_20s_maker`](./calm_eth_up_lockin_20s_maker) | 0.85-0.96 | 20-100s | 72 | **95.8%** | **2.22** | +365 | $164 |
| [`mid_dip_snapback_maker`](./mid_dip_snapback_maker) | 0.80-0.92 | 15-65s | 151 | **93.4%** | **2.08** | +1083 | $313 |
| [`calm_sol_up_snr_45s_maker`](./calm_sol_up_snr_45s_maker) | 0.78-0.90 | 45-160s | 37 | **91.9%** | **2.02** | +305 | $144 |
| [`calm_all_dn_ethlead_45s_maker`](./calm_all_dn_ethlead_45s_maker) | 0.88-0.97 | 45-160s | 224 | **96.4%** | **1.98** | +786 | $194 |
| [`calm_maj_dn_reb_15s_maker`](./calm_maj_dn_reb_15s_maker) | 0.75-0.88 | 15-65s | 39 | **89.7%** | **1.91** | +365 | $236 |
| [`calm_xrp_dn_swarm_45s_maker`](./calm_xrp_dn_swarm_45s_maker) | 0.85-0.96 | 45-160s | 104 | **95.2%** | **1.86** | +431 | $148 |
| [`late_fav_lockin_maker`](./late_fav_lockin_maker) | 0.85-0.96 | 20-100s | 383 | **94.0%** | **1.58** | +1328 | $395 |
| [`calm_alt_both_reb_20s_maker`](./calm_alt_both_reb_20s_maker) | 0.75-0.88 | 20-100s | 163 | **86.5%** | **1.40** | +875 | $360 |

## Elevated 高波动路由池（20 个零相似性正交策略）

| 策略 | 价格带 | 时间窗 | Blind 笔数 | Blind 胜率 | Blind PF | Blind 净利 | Blind MaxDD |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: |
| [`elevated_eth_up_mom_45s_maker`](./elevated_eth_up_mom_45s_maker) | 0.80-0.94 | 45-120s | 34 | **100.0%** | **99.90** | +422 | $0 |
| [`elevated_alt_both_mom_15s_maker`](./elevated_alt_both_mom_15s_maker) | 0.80-0.92 | 15-90s | 31 | **100.0%** | **99.90** | +411 | $0 |
| [`elevated_sol_up_midvol_20s_maker`](./elevated_sol_up_midvol_20s_maker) | 0.82-0.95 | 20-105s | 31 | **100.0%** | **99.90** | +348 | $0 |
| [`elevated_alt_up_snr_20s_maker`](./elevated_alt_up_snr_20s_maker) | 0.78-0.92 | 20-105s | 22 | **100.0%** | **99.90** | +332 | $0 |
| [`elevated_alt_both_agree4_15s_maker`](./elevated_alt_both_agree4_15s_maker) | 0.82-0.95 | 15-45s | 20 | **100.0%** | **99.90** | +219 | $0 |
| [`elevated_all_dn_snr_30s_maker`](./elevated_all_dn_snr_30s_maker) | 0.84-0.95 | 30-90s | 12 | **100.0%** | **99.90** | +102 | $0 |
| [`elevated_btc_dn_reb_180s_maker`](./elevated_btc_dn_reb_180s_maker) | 0.88-0.97 | 180-275s | 72 | **98.6%** | **6.72** | +572 | $100 |
| [`elevated_sol_dn_swarm_20s_maker`](./elevated_sol_dn_swarm_20s_maker) | 0.80-0.92 | 20-100s | 38 | **97.4%** | **5.29** | +429 | $100 |
| [`elevated_sol_both_reb_15s_maker`](./elevated_sol_both_reb_15s_maker) | 0.78-0.92 | 15-75s | 77 | **96.1%** | **4.05** | +916 | $100 |
| [`elevated_eth_dn_snr_180s_maker`](./elevated_eth_dn_snr_180s_maker) | 0.80-0.92 | 180-275s | 36 | **94.4%** | **2.84** | +368 | $115 |
| [`elevated_sol_dn_dual_20s_maker`](./elevated_sol_dn_dual_20s_maker) | 0.75-0.88 | 20-100s | 58 | **93.1%** | **2.77** | +707 | $169 |
| [`elevated_xrp_up_reb_15s_maker`](./elevated_xrp_up_reb_15s_maker) | 0.85-0.96 | 15-65s | 31 | **96.8%** | **2.70** | +170 | $100 |
| [`elevated_eth_dn_snr_45s_maker`](./elevated_eth_dn_snr_45s_maker) | 0.84-0.95 | 45-120s | 27 | **96.3%** | **2.59** | +159 | $100 |
| [`elevated_btc_dn_midvol_90s_maker`](./elevated_btc_dn_midvol_90s_maker) | 0.88-0.97 | 90-240s | 130 | **96.9%** | **2.48** | +592 | $188 |
| [`elevated_xrp_dn_dual_20s_maker`](./elevated_xrp_dn_dual_20s_maker) | 0.80-0.92 | 20-100s | 69 | **94.2%** | **2.30** | +520 | $228 |
| [`elevated_sol_dn_snr_150s_maker`](./elevated_sol_dn_snr_150s_maker) | 0.85-0.96 | 150-260s | 119 | **95.0%** | **1.74** | +447 | $272 |
| [`elevated_eth_dn_mom_180s_maker`](./elevated_eth_dn_mom_180s_maker) | 0.72-0.85 | 180-275s | 98 | **85.7%** | **1.61** | +850 | $307 |
| [`elevated_dual_major_sync_maker`](./elevated_dual_major_sync_maker) | 0.78-0.90 | 20-100s | 341 | **89.7%** | **1.58** | +2017 | $421 |
| [`elevated_maj_both_snr_150s_maker`](./elevated_maj_both_snr_150s_maker) | 0.80-0.92 | 150-260s | 255 | **91.0%** | **1.55** | +1255 | $419 |
| [`elevated_all_dn_reb_15s_maker`](./elevated_all_dn_reb_15s_maker) | 0.85-0.96 | 15-65s | 125 | **93.6%** | **1.51** | +406 | $233 |

## Panic 极端行情路由池（20 个零相似性正交策略）

| 策略 | 价格带 | 时间窗 | Blind 笔数 | Blind 胜率 | Blind PF | Blind 净利 | Blind MaxDD |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: |
| [`panic_4asset_8bps_swarm_maker`](./panic_4asset_8bps_swarm_maker) | 0.85-0.96 | 45-160s | 40 | **100.0%** | **99.90** | +437 | $0 |
| [`panic_flight_winner_maker`](./panic_flight_winner_maker) | 0.85-0.96 | 15-65s | 43 | **100.0%** | **99.90** | +419 | $0 |
| [`panic_spot_crush_maker`](./panic_spot_crush_maker) | 0.85-0.96 | 150-260s | 30 | **100.0%** | **99.90** | +406 | $0 |
| [`panic_xrp_up_crush_30s_maker`](./panic_xrp_up_crush_30s_maker) | 0.84-0.95 | 30-120s | 32 | **100.0%** | **99.90** | +300 | $0 |
| [`panic_xrp_dn_crush_20s_maker`](./panic_xrp_dn_crush_20s_maker) | 0.88-0.97 | 20-100s | 33 | **100.0%** | **99.90** | +226 | $0 |
| [`panic_eth_both_snr_20s_maker`](./panic_eth_both_snr_20s_maker) | 0.84-0.95 | 20-105s | 13 | **100.0%** | **99.90** | +122 | $0 |
| [`panic_eth_both_swarm_15s_maker`](./panic_eth_both_swarm_15s_maker) | 0.78-0.90 | 15-65s | 46 | **97.8%** | **7.78** | +678 | $100 |
| [`panic_sol_both_crush_20s_maker`](./panic_sol_both_crush_20s_maker) | 0.80-0.94 | 20-105s | 32 | **96.9%** | **3.58** | +258 | $100 |
| [`panic_xrp_dn_flight_20s_maker`](./panic_xrp_dn_flight_20s_maker) | 0.82-0.95 | 20-105s | 32 | **96.9%** | **3.12** | +212 | $100 |
| [`panic_btc_dn_snr_180s_maker`](./panic_btc_dn_snr_180s_maker) | 0.72-0.85 | 180-275s | 36 | **91.7%** | **2.89** | +566 | $200 |
| [`panic_maj_up_flush_180s_maker`](./panic_maj_up_flush_180s_maker) | 0.85-0.96 | 180-275s | 67 | **95.5%** | **2.32** | +397 | $136 |
| [`panic_all_both_agree4_15s_maker`](./panic_all_both_agree4_15s_maker) | 0.88-0.97 | 15-65s | 75 | **97.3%** | **2.30** | +259 | $116 |
| [`panic_xrp_up_flush_90s_maker`](./panic_xrp_up_flush_90s_maker) | 0.88-0.97 | 90-240s | 144 | **96.5%** | **2.12** | +559 | $292 |
| [`panic_sol_dn_agree4_180s_maker`](./panic_sol_dn_agree4_180s_maker) | 0.80-0.92 | 180-275s | 108 | **92.6%** | **2.04** | +831 | $125 |
| [`panic_alt_both_crush_20s_maker`](./panic_alt_both_crush_20s_maker) | 0.75-0.88 | 20-100s | 52 | **90.4%** | **1.97** | +487 | $284 |
| [`panic_xrp_dn_alt_150s_maker`](./panic_xrp_dn_alt_150s_maker) | 0.85-0.96 | 150-260s | 215 | **94.4%** | **1.80** | +966 | $276 |
| [`panic_btc_both_flush_90s_maker`](./panic_btc_both_flush_90s_maker) | 0.85-0.96 | 90-240s | 329 | **94.8%** | **1.78** | +1318 | $200 |
| [`panic_eth_dn_snr_90s_maker`](./panic_eth_dn_snr_90s_maker) | 0.85-0.96 | 90-240s | 198 | **95.0%** | **1.78** | +785 | $184 |
| [`panic_alt_both_flight_180s_maker`](./panic_alt_both_flight_180s_maker) | 0.88-0.97 | 180-275s | 213 | **94.8%** | **1.70** | +766 | $324 |
| [`panic_maj_dn_swarm_45s_maker`](./panic_maj_dn_swarm_45s_maker) | 0.85-0.96 | 45-160s | 287 | **94.1%** | **1.53** | +909 | $302 |

## 4 个核心专用架构策略

- [`late_favorite`](./late_favorite) — 经典尾盘确定性锁定核心策略
- [`consensus_favorite`](./consensus_favorite) — 多资产共识方向锁定策略
- [`fresh_breakout`](./fresh_breakout) — 新鲜突破动量策略
- [`whale_follow`](./whale_follow) — 聪明钱与大单跟随策略
