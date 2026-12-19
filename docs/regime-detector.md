---
title: 市场状态感知器（Regime Detector）
description: 结合极端崩盘实证，解析 Spot Panic & Liquidity Drain Guard 如何在恐慌市自动熔断动量开仓，并在信心恢复后平滑路由策略。
outline: [2, 3]
---

# 市场状态感知器（Regime Detector）

> **“不在恐慌市里捡钢镚，因为那是带血的刀片。”**

## 一、为什么单一动量策略会在崩盘中瞬间失效

在正常信心市（`Normal_Confidence`）中，诸如 `late_favorite`、`whale_follow` 等动量与尾盘胜率策略赚的是**市场共识的确定性**——价格一旦建立方向，流动性提供者会持续托底，盘口深度厚实且滑点可控。

但在极端崩盘行情中（例如 BTC 1 分钟暴跌超过 2%，全市场做市商瞬间撤单），市场微结构会发生质变：

1. **流动性真空**：买盘深度在毫秒级被抽干，原本 1 tick 的点差骤扩至 5–15 tick。
2. **逆向选择激增**：你的限价单只会在价格继续雪崩时成交，而在价格反弹时永远踏空。
3. **延迟放大致命伤**：在剧烈单边下跌中，250ms 的网络延迟足以让预期入场价变成接盘价。

**结论**：没有任何一套静态策略能够同时在平稳牛市和极端恐慌市保持正期望。系统必须先看懂大盘所处的宏观状态（Regime），再决定是否允许策略开仓。

## 二、状态机与触发指标

内核内置的 **Spot Panic & Liquidity Drain Guard**（`core/blitzkrieg_core/src/spot_panic.rs`）在每一个行情 Tick 上以零分配、微秒级开销持续计算市场状态：

```mermaid
stateDiagram-v2
    [*] --> Normal_Confidence
    Normal_Confidence --> Low_Liquidity : 盘口深度衰减 / 1h 波动 >= 2%
    Normal_Confidence --> Extreme_Panic : BTC 1m 急跌 >= 2% 或买盘瞬间抽干
    Normal_Confidence --> Unsure : 现货过期 (>60s) 或置信度 < 60%
    Low_Liquidity --> Extreme_Panic : 现货恐慌叠加流动性枯竭
    Extreme_Panic --> Low_Liquidity : 现货止跌且冷却窗期满
    Low_Liquidity --> Normal_Confidence : 深度与点差回归平稳阈值
    Unsure --> Normal_Confidence : 现货恢复新鲜且置信度回升
```

| 市场状态（Regime） | 核心观测维度 | 路由动作（v0.4.6 现役 11 正交 Maker 策略池，`user_layer/strategies_lua/`） |
| --- | --- | --- |
| **Normal（`normal_confidence`）** | 现货波动可控、买盘深度充足、置信度 ≥ 60% | 放行全部 **11 套**正交纯 Maker（高波/极端波动策略内部按 `vol60`/`drop25` 自门控），叠加 3 分钟微波动路由 v2 与下方 6 大微观形态动态过滤 |
| **Elevated（`low_liquidity`）** | 1h 波动 ≥ 2% 或 1m 急跌 ≥ 1%（美盘时段阈值收紧至 `0.70×`），或 3m 微波动 ≥ `18 bps` | 剔除 `vol_squeeze_5m_maker`，保留其余 **10 套**高波兼容 Maker；非豁免策略开仓规模按 `0.50×` 缩放，叠加微观形态与 L2 质量门过滤 |
| **Panic（`extreme_panic`）** | BTC 1m/15m/1h/24h 跌幅触线（2%/3%/3.5%/7%），或 15s 内 ≥4 个非临期 token 买盘抽干 ≥85%（到期前 `< 45s` 自动豁免） | **Fail-closed 空池**：默认推荐 **0 套**策略，物理级切断全部非豁免新开仓（仅放行通过 `BK_SPOT_PANIC_EXEMPT_STRATEGIES` 显式豁免的策略）；宏观安全不变量不可被微观形态覆盖 |
| **Unsure（`unsure`，v0.4.5 新增）** | 锚定现货缺失/过期超过 `60s`，或置信度低于 `60%` | **Fail-closed**：推荐 **0 套**策略，阻断全部新开仓（`size_scale = 0`），绝不强行选策略 |

## 二（续）、第二层：微波动路由 v2、6 大微观市场形态与 L2 准入门（v0.4.6 新增）

在 `Normal` 与 `Elevated` 宏观状态下，内核（`core/blitzkrieg_core/src/spot_panic/mod.rs` 与 `pattern.rs`）以零额外行情源、零热路径分配叠加三层微观过滤：

1. **微波动路由 v2（`MicroVolTier`）**：实时追踪 3 分钟跨资产现货实现区间（`< 18 bps` Calm、`18..28 bps` Elevated、`>= 28 bps` Panic），触发高波立即切换至 10 策略高波池并保持 `60s` 滞回冷却。
2. **L2 盘口质量门与洗盘/零共识否决**：对智能路由方向性开仓强制校验盘口点差（`<= 4c`）、resting bid 深度（`>= $15`）、Taker VWAP 冲击（`<= 2c`）与 Top-3 OBI（`> -0.80`）；同轮现货跨开盘价翻转 `>= 3` 次（洗盘）或 `>= 3` 个主流币中 `0` 个同向确认（零共识）直接否决新开仓。
3. **6 大微观市场形态（`MarketPattern`）**：

| 微观形态（`MarketPattern`） | 实时判定特征 | 切换纪律与路由效果 |
| --- | --- | --- |
| **`Balanced`（均衡常态）** | 无显著趋势、洗盘、压缩、分化或局部抽干 | 保留当前宏观体制完整策略池 |
| **`Trending`（单边趋势）** | 60s 锚定效率比 `ER >= 0.55` 且跨资产方向共识成立 | 切换至高波顺势兼容池（剔除压缩回归类策略） |
| **`ChopWhipsaw`（反复洗盘 · 防御）** | 单轮开盘锚翻转 `>= 2` 次且 `ER < 0.30` | **0 延迟抢占切换**，收敛至拐点回弹与 OBI 压力策略，切断追涨杀跌 |
| **`VolSqueeze`（波动压缩）** | `vol_180s >= 8 bps`、`vol_45s <= 6 bps` 且压缩比 `<= 0.35` | 聚焦 `vol_squeeze_5m_maker`、`mid_snapback_5m_maker` 与 `obi_pressure_5m_maker` |
| **`Divergence`（跨资产分化）** | 60s 跨资产收益离散度 `>= 18 bps` 且方向共识不足半数 | 偏好相对强弱分化策略，抑制依赖跨资产一致性的策略 |
| **`ThinBookStress`（局部薄盘 · 防御）** | 已有非临期 token 买盘抽干但尚未触发宏观 Panic 阈值 | **0 延迟抢占切换**，极度收紧至盘口微结构策略并触发 10s 流动性断崖休眠保护 |

常规形态切换遵循 `30s` 驻留滞回（`PATTERN_DWELL_MS = 30_000`），而防御形态（`ChopWhipsaw` / `ThinBookStress`）可立即抢占非防御形态；在 `Panic` 或 `Unsure` 宏观状态下，微观形态自动让位于宏观安全门。

现役 11 套策略池与历史 64 套归档对照见 [策略库总览](/strategies/)。

## 三、平滑切换：只禁新开仓，绝不干涉平仓

自动路由引擎遵循一条不可违背的安全红线：**只管控入场（Admission），绝不阻断出场（Exit）**。

- 当 `Regime Detector` 判定进入 `Extreme_Panic` 时，`admission.rs` 立即拒绝所有受限策略的新开仓 `OrderIntent`，并记录清晰的审计拒绝原因。
- 已经持有的仓位仍由 `exits.rs`、`LossBreaker` 与 `thesis_death` 持续守护，止损、时间止损与强制平仓通道 100% 畅通。
- 自动路由仅负责“开启 / 休眠 / 切换”策略，**永远无法绕过 `LossBreaker`、单笔名义上限与账户资金风控**。

## 四、策略自动路由控制面

用户无需手动编写脚本即可在 WebUI 与 IPC 层实时掌控市场状态与自动路由：

- **WebUI 顶部状态卡**：在策略页顶部实时展示当前 Regime（绿-正常 / 黄-低流动性 / 红-极端恐慌）、现货 1m 波动、盘口深度健康度以及当前自动路由决策，支持一键开关。
- **IPC 契约接口**：
  - `strategy.auto_route.status`（只读）：查询当前市场状态、恐慌原因、活跃策略集与影子引擎推荐组合。
  - `strategy.auto_route.set`（写）：热切换自动路由开关，立即生效且无需重启内核。

## 五、相关文档

- [现货恐慌熔断与高频剥头皮策略](/spot-panic-and-scalping) —— 五套适配高波与盘口失衡的高频剥头皮策略详解
- [影子进化引擎 2.0](/shadow-evolution) —— 后台影子孪生如何为不同 Regime 赛马选优
- [市场状态机附录](/MARKET_REGIME) —— 历史状态机参数参考
