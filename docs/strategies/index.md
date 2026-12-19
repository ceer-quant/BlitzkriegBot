# 策略库总览（v0.4.6 现役 11 正交 Maker 策略池）

> **v0.4.6 更新说明**：仓库在 0.4.6 完成了全量 SQLite 实证审计与 `l2-delay` 多窗样本外（OOS）验真，永久移除了 20 套实证负期望策略（含旧 `calm_*`、`panic_*_5m_maker`、`pair_*_5m_maker` 等），将 `user_layer/strategies_lua/` 与 `SpotPanicGuard::CANONICAL_MANAGED_STRATEGIES` 收敛为 **11 套正交纯 Maker 策略**（PR #785、#800、#802、#805、#809、#818–#820）。下方仍保留 v0.4.5 的 64 策略历史盲测归档以供对照。

## v0.4.6 现役 11 套策略包（`user_layer/strategies_lua/`）

| 策略包 | 版本 | 类别 / 路由适用 | 核心微观结构信号 |
| --- | :---: | --- | --- |
| `mid_snapback_5m_maker` | `0.1.0` | 微观回归（Normal / Elevated） | 现货 20s 急冲 `>= 10 bps` 后回折 `>= 5 bps` 的 V 型拐点反转 |
| `beta_diverge_5m_maker` | `0.1.0` | 跨资产分化（Normal / Elevated） | 单资产 30s 现货相对强弱分化（价格带 `0.45–0.75`） |
| `vol_squeeze_5m_maker` | `0.1.0` | 波动压缩突破（Normal） | 前 40s 波动压缩后放量扩张突破（价格带 `0.48–0.74`） |
| `obi_pressure_5m_maker` | `0.1.0` | L2 失衡（Normal / Elevated） | Top-3 L2 盘口失衡 + 现货动量确认（`0.36–0.50`，`45–180s`） |
| `ask_exhaustion_5m_maker` | `0.1.0` | L2 卖盘枯竭（Normal / Elevated） | Top-3 卖盘深度枯竭（`<= 80`）与队列吸收（`0.40–0.64`） |
| `elevated_vol_breakout_maker` | `0.1.0` | 高波动专项（Normal / Elevated） | 高波动突破纯 Maker（`0.48–0.84`，`60–230s`） |
| `elevated_range_expand_maker` | `0.1.0` | 高波动专项（Normal / Elevated） | 25s 区间扩张 `>= 0.06` 高波纯 Maker（`0.50–0.85`，`50–210s`） |
| `elevated_sol_eth_open_vol_maker` | `0.1.0` | 高波动专项（Normal / Elevated） | `vol60 >= 12 bps` 且 ETH/SOL 开盘波动共振（`0.46–0.86`，`40–225s`） |
| `mined_mid_spot_accel` | `0.1.0` | `l2-delay` 挖掘（Normal / Elevated） | 中段趋势现货加速纯 Maker 持有结算（`0.55–0.86`，`80–200s`） |
| `mined_panic_flight_winner_g1_1` | `0.2.0` | `l2-delay` 挖掘（Normal / Elevated） | 极端波动步降被动 Maker 持有结算（`0.59–0.94`，`28–240s`） |
| `mined_passive_panic_vacuum` | `0.1.0` | `l2-delay` 挖掘（Normal / Elevated） | 恐慌真空步降被动 Maker 持有结算（`0.40–0.85`，`25–240s`） |

> 注：宏观 `Normal` 放行全部 11 套（高波/极端波动策略内部按 `vol60` / `drop25` 自门控）；`Elevated` 或 3 分钟微波动 `>= 18 bps` / `Trending` 形态下剔除 `vol_squeeze_5m_maker`，保留其余 10 套；宏观 `Panic` 与 `Unsure` 默认执行 **fail-closed 空池**（0 套开仓，除非操作员经 `BK_SPOT_PANIC_EXEMPT_STRATEGIES` 显式豁免）。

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
