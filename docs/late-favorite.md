---
title: late_favorite
description: Polymarket BTC 近结算 taker 策略：当前出厂参数、微观结构过滤、历史回测口径更正与 Stone 复现说明。
outline: [2, 3]
---

# late_favorite

注册名是 `late_favorite`。Lua 加载器不要求 `lua_` 前缀，只要求目录名等于 `manifest.name`。完整源码与全部参数定义开源在仓库 `user_layer/strategies_lua/late_favorite/`（包含 `strategy.lua`、`manifest.json`、`blueprint.json`）。

在 v0.4.5 中，`late_favorite` 是 **64 套与智能路由（`SpotPanicGuard`）100% 兼容的开源策略包之一**，归属 `Normal` 与 `Elevated` 体制池（进入 `Panic` 或 `Unsure` 体制时由内核自动阻断新开仓，不干涉已有持仓平仓）。

::: warning 安全默认与适用范围
- 进程的 `DRY_RUN` 出厂默认是 `true`，启用策略**不会**关闭 dry-run。
- 包注册后不在默认启用列表里；推荐在**面板策略页按「账户 × 策略」启用**。命令行只在内核层提供 `--enable-strategy late_favorite`（统一启动器不解析该 flag，未知参数会以退出码 2 拒绝；托管运行时可通过 `UIKIT_CORE_EXTRA_ARGS="--enable-strategy late_favorite"` 传入）。
- 现役 11 套策略池均面向 **5 分钟（`300s`）轮次**设计（`late_favorite` 已在 v0.4.6 策略库提纯中归档为历史研究参考，当前现役策略清单见 [策略库总览](/strategies/)），且回测/验真必须通过官方 **Stone 回测引擎（`blitzkrieg-core --backtest`）** 在真实 5m L2 盘口归档上运行。任何基于过期 15m 3 档快照或脱离内核自行改写脚本得到的结论，均不代表真实策略行为。
:::

## 出厂参数（与源码 1:1 对齐）

只做 **BTC**。在轮次剩余 30–60 秒内，当买盘强度、盘口深度、点差摩擦、60 秒现货波动率与现货领先缓冲全部满足且连续确认 `2000ms` 后，用 taker 买入卖价落在 `0.85–0.92` 的一边并持有至结算（同时受 `bid + mid` 双重确认的 `bk_thesis_death` 保护）。同一轮次同一市场只尝试一次，成交或撤单后不再重进。

以下参数直接对应 `user_layer/strategies_lua/late_favorite/manifest.json` 与 `strategy.lua` 的当前出厂值：

| 参数 | 出厂默认值 | 含义 |
| --- | --- | --- |
| `maker_entry` | `0` | `0` = 吃卖一（taker，原因 `late-taker`）；`1` = 买一 post-only 挂单，剩余时间低于 `min_time_left` 时撤单 |
| `min_px` / `max_px` | `0.85` / `0.92` | 允许入场的价格区间（v0.4.5 已从早期 `0.95` 收紧至 `0.92`，砍掉盈亏平衡胜率 > 95% 的高价尾区） |
| `min_time_left` / `max_time_left` | `30` / `60` | 允许入场的轮次剩余时间窗口（秒） |
| `max_spread` | `0.03` | 最大允许买卖点差，超过则拒单 |
| `min_spot_bps` | `10` | 现货相对轮次开盘价的最小领先缓冲基点（并随 60s 现货振幅动态抬高至 `max(min_spot_bps, 0.5 × vol_60s)`） |
| `max_spot_vol_60s_bps` | `45` | 过去 60 秒现货振幅上限（bps）；达到或超过即策略层物理静默，与内核 `SpotPanicGuard` 构成双层防线 |
| `min_obi` | `0.15` | 盘口买卖失衡度（OBI）下限 |
| `min_bid_depth` | `50` | 买盘深度承托下限（股） |
| `confirm_ms` | `2000` | 信号连续满足的最短确认时长（毫秒），防单 tick 假信号 |
| `thesis_exit_bid` | `0` | 绝对止损买价下限（`0` 表示关闭，改由下方相对回撤比例控制） |
| `thesis_exit_drop_pct` | `25`（Lua 缺省回落 `35`） | 相对入场价回撤超过该百分比且 `best_bid` 与 `mid` 双重跌破时触发论点死亡退出 |
| `thesis_exit_confirm_ms` | `3000` | 论点死亡跌破需持续确认的毫秒数，防单 tick 买盘空气洞误杀 |

> 以上高维微观结构重构的背景、旧版死因拆解与 1,000 轮蒙特卡洛摩擦对照，见 [全策略 +EV 重构研究报告](/strategy-ev-refactor-report)。

## 历史回测口径更正与作废说明

早期版本文档曾展示过一组 2026-09-26 至 09-30 的历史回放表（`351` 笔、胜率 `97.72%`、盈亏比 `6.741`、净利 `+382.40`），且一度被误标为 `0.94–0.97 / 45–60s` 参数下的结果。**该组历史数字现已正式作废，不再作为当前版本的性能依据**，原因已在仓库审计报告 [late_favorite：现货确认过滤（2026-11）](/reports/late-favorite-spot-filter-2026-11) 中完整公开：

1. **原始口径不同**：那组 `351` 笔数字实际上是在更早的 `0.80–0.90`、剩余 `45–120s` 规则上测得，而不是 `0.94–0.97`（也不包含当前版本的 OBI、买盘深度、60s 波动率静默与动态现货缓冲）。
2. **「最新 200 笔成交」截断失真**：该早期回放每个市场只取最新 200 笔成交，导致 1,536 个市场中有 1,331 个覆盖不到剩余 240 秒，进场被人为推迟到临近结算，从而把胜率抬高到 98%。在补全同一窗口全量磁带后，未过滤的旧版 `0.80–0.90` 规则变为 `854` 笔、胜率 `84.31%`、盈亏比 `0.880`、净利 `−137.23`；在 14 天独立样本外全量磁带上为 `3,233` 笔、胜率 `83.64%`、盈亏比 `0.858`、净利 `−637.29`。
3. **当前版本已重构**：正是基于上述证伪结论，项目在后续版本中对 `late_favorite` 完成了基因级重构（收紧 `max_px = 0.92`、引入 `min_obi` / `min_bid_depth` / `max_spot_vol_60s_bps` / 动态现货缓冲与 `bid + mid` 双确认止损），同时构建了 64 套以 0% 费率纯 Maker 持有至结算为主体的智能路由策略池（见 [西蒙斯策略挖掘引擎](/strategy-miner)）。

## 如何正确复现与评估

不要使用过期的 15m 3 档 L2 测试夹具或手写近似脚本来评估本策略。正确流程为：

1. 先按 [快速开始](/getting-started) 完成 Rust 工具链与网络环境配置，并通过 `blitzkrieg net-check` 与 `blitzkrieg doctor` 确认行情与交易所链路正常。
2. 录制或拉取目标周期的真实 **5m（`300s`）** 盘口归档（`data/archive/`），使用官方 **Stone 回测引擎**（与实盘共享同一套内核、撮合、官方费率与账本代码）运行验证：

```bash
cargo build --release --bin blitzkrieg-core
./target/release/blitzkrieg-core \
  --backtest <path/to/5m-corpus.jsonl> \
  --backtest-mode verify \
  --round-sec 300 \
  --lua-strategy-dir user_layer/strategies_lua \
  --enable-strategy late_favorite \
  --backtest-report /tmp/late-favorite-verify.json
```

3. 离线回测与蒙特卡洛压力测试均不构成实盘收益承诺；进入实盘前须在 `dry` 模式下跑满观测样本，结合 v0.4.5 的 [度量与选拔层](/release-notes-v0.4.5)（`Probation` 观察期、统一 EV 归因与 95% Bootstrap 统计门）独立评估。

## 奖励口径

2026 年 8 月针对 5 分钟、15 分钟和 4 小时加密 TWAP 市场的流动性奖励池，Polymarket 官方文档已写明结束。2026-11-12 实测 `btc-updown-5m` 与 `15m` 市场均无每日流动性奖励额度，`holdingRewardsEnabled` 为 `false`，且 `rewardsMinSize` 为 50 股。加密市场的 maker rebate 仍是该市场 taker 费池的 20%，按全部做市商的 fee-equivalent 分成，因此任何离线回放均不将奖励折算进固定美元收益。

## 相关文档

- [策略库总览（现役 11 套正交策略池）](/strategies/)
- [西蒙斯策略挖掘引擎](/strategy-miner)
- [市场状态检测与自动路由（Regime Detector）](/regime-detector)
- [全策略 +EV 重构研究报告](/strategy-ev-refactor-report)
- [历史审计：late_favorite 现货确认过滤（2026-11）](/reports/late-favorite-spot-filter-2026-11)
