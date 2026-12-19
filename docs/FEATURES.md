---
title: 功能与验证范围
description: 功能清单以及每一项被何种证据验证过。
outline: [2, 3]
---

> 这是功能与证据的详细清单。若你想先建立整体图景，请从 [架构与运行模型](/architecture) 和 [快速开始](/getting-started) 读起。

# 功能清单与完成度（FEATURES）

> **本文是「这个项目现在能做什么、做到什么程度、证据在哪」的权威盘点。**
>
> 阅读约定 —— 每个功能都标了**证据等级**，请按等级理解「完成」的含金量：
>
> | 等级 | 含义 |
> | --- | --- |
> | **✅ 已模拟实况验证（dry）** | 在真实 dry 内核上跑过、有运行日志/面板数据 |
> | **✅ 已验证（离线）** | 有确定性离线证据（测试 / 回放 / 门禁），**未在 dry 实况下长期运行** |
> | **✅ 已实现（测试覆盖）** | 有实现与单测/集成测试，**无实况或回放证据** |
> | **⚠️ 已实现（未验证）** | 有代码，**任何环境下都没跑通验证** |
> | **🚧 部分实现** | 做了主体，有明确缺口 |
> | **📋 规划中** | 设计已定，未实现 |
>
> 最关键的阅读提示：**Live 必须按场地与链路分别看证据，不能视为全链路已验收**。§4 的 Polymarket 条目记录了部分真实下单/撤单验证，成交捕获仍标注待复验；dry 实况与离线门禁不等同于真实资金链路验证。
> 详见 [`KNOWN_ISSUES.md`](KNOWN_ISSUES.md) §1。
>
> 2026-10-29：修正总览与既有分项证据的冲突（#731）；本次文档校订未新增实盘验证。
> 历史核对：2026-09-18（KI-1/KI-7/KI-10/KI-11/KI-23 已关闭；**E12 全验收项闭环**：
> 崩溃上报 §60 + 一体化启动 §64 / PR #115）。

---

## 0. 一句话总览

BlitzkriegBot 是独立交易者的 TradingOS：**Build Once, Trade Everywhere** —— 用 Rust 重构散户高频交易基础设施，策略迭代（策略包可换）、市场扩展（一个场地一个 crate）、风控执行与账务全部统一在一个稳定的交易内核里。当前形态是面向 **Polymarket 加密事件合约（UP/DOWN）市场**的自动化交易系统：
**Rust 交易内核 + 可插拔市场扩展 + 多策略宿主 + 影子进化 + Vue 面板 / TUI**。

- **核心交易链路**：已跑通并有实况 dry 证据。
- **多策略与影子进化**：已实现，有离线对照实验证据，实况下**尚未长期运行**。
- **跨所套利工作台（Cross-Venue Arbitrage）**：独立于单交易所策略页的跨所双腿套利控制面（`arb.config.set/get/clear` + `arb.status`），支持 A/B 交易所共同时间轮次交集锁定、6 项运行就绪体检、扣双腿手续费净空间扫盘（对齐 `spread_open_pct` 真实开仓阈值）以及跨 A/B 账户合并的 PairBook/订单/成交账务。详见 [`arbitrage.md`](arbitrage.md)。
- **智能交易（聪明钱逆向工作台，0.4.3 新增）**：已实现完整四步闭环（Polymarket Data API v2 6 并发雷达扫榜 → 单地址行为指纹逆向 → Blueprint 策略包合成保存 → 样本外 `verify + 1 tick` 回测验真），有单测与前端门禁覆盖；只生成策略包，不自动开启实盘。详见 [`smart-trading.md`](smart-trading.md)。
- **策略挖掘引擎与统一工具类插件（ToolPlugin API）**：已验证（离线）。`extensions/strategy_miner` 与 `extensions/onchain_pull` 统一接入无 I/O 叶子契约 `bk_contract::ToolPlugin`，支持 8 大行情机制种子变异、合规 Lua 签名生成、Stone 权威 `+EV` 回测淘汰、进化页控制台与插件页只读健康探针。详见 [`strategy-miner.md`](strategy-miner.md)。
- **Live 交易**：已实现；§4 记录部分 Polymarket 真实下单/撤单验证，成交捕获待复验。其余场地与完整成交、结算链路须逐项确认，不作全量已验证声明。
- **产品化程度**：Vue 面板（总览/行情/回测/策略/插件/设置）与 TUI 可用；多市场数据面
  （polymarket/kalshi/predict.fun，0.4.1 起全默认；polysimulator 为寄生模拟执行插件，
  行情跟随 polymarket）与多账户（每账户独立
  账本 + 绑定交易所 + 「账户 × 策略」启停复合键）已落地（#502/#510-512/#517/#532）；
  「面向多用户 / 多人协作」仍是进行中的 Epic（#59）。

---

## 1. Rust 交易内核（`core/blitzkrieg_core`）

架构与模块职责见 [内核架构说明](/rust-core/ARCHITECTURE)。

| 功能 | 状态 | 证据 |
| --- | --- | --- |
| **订单引擎（OME）**：意图 → 挂单 → 成交 → 撤单 全生命周期状态机 | ✅ 已模拟实况验证（dry） | `data/orders/orders.jsonl` 落盘（含终态）；`scripts/core-parity.mjs` 22 项 |
| **资金账本（Ledger）**：可用/冻结、费用计支出、本金＋净利润口径 | ✅ 已模拟实况验证（dry） | 面板余额卡与真实余额对账；`MIGRATION_LOG §7`（费用记账统一） |
| **持仓管理**：开仓 / 实时重估 / 部分平仓 / 移动止盈 | ✅ 已模拟实况验证（dry） | 面板持仓表实时价格与盈亏；`cycle-check.mjs` 全链路 |
| **风控引擎（RiskGate）**：单笔名义额、持仓数、单 token 去重、`NoMarkets` 结构前提 | ✅ 已模拟实况验证（dry） | 实况中确实拒绝过超限订单（日志 `--max-positions 2` 拒单） |
| **连亏熔断（LossBreaker）** | ✅ 已验证（离线） | **按策略分片**（KI-10 / D-18 A，`c06c4ba9`）：任一腿连亏不再冻结全核；日亏上限与 kill switch 仍为全局 |
| **配置文件（TOML）** | 🚫 已退役（issue #967） | TOML 层已从生效链删除：`BK_CONFIG` / `--config` / `--no-config` 传入即未知参数（exit 2），`user_layer/configs/*.toml` 只作历史存档。读序是 **CLI > `BK_*` env > 编译默认**；风控与退出只有 `BK_RISK_*` / `BK_EXIT_*` 生效 |
| **kill switch**（`risk.kill` / `risk.resume`） | ✅ 已实现（测试覆盖） | IPC 命令面；TUI 有醒目红条提醒 |
| **受限配置热加载**（`risk.setLimits`）：只改开仓限额 | ✅ 已实现（测试覆盖） | 白名单 = 每笔/组合名义上限 + 开仓股数区间，白名单外**明确拒绝**并要求重启（退出阈值/日亏熔断/凭据/账本一律不许热改）；**只改内存、不落盘**（重启回落启动参数）；审计走 `target: "risk"` INFO 日志（actor/字段/旧值/新值/reason）。`ipc/schema.rs` 的 `SetRiskLimitsParams` + 单测/集成测试；见 [`rust-core/INTERFACES.md §2.5`](rust-core/INTERFACES.md) |
| **出场策略（ExitConfig）**：止损 12% / 移动止盈 arm 15% 回吐下限 8% / 时间兜底 | ✅ 已模拟实况验证（dry） | `dev-docs/reports/HFT_OPTIMIZATION_REPORT.md`（内部）；冻结留出段 walk-forward |
| **行情接入（`--feed-ws`）**：Polymarket 走 REST 轮询，Binance 现货走 WS | ✅ 已模拟实况验证（dry） | 实况行情跳动；`MIGRATION_LOG §57`（REST 轮询替代 WS 通道，流量降 95%） |
| **轮盘发现（Gamma）** | ✅ 已模拟实况验证（dry） | 面板轮次头部实时刷新 |
| **崩溃恢复：订单**（孤儿订单防护） | ✅ 已验证（离线） | `scripts/order-recovery-check.mjs`；启动孤儿清算（`startup sweep cancelled N orphan order(s)`） |
| **崩溃恢复：持仓**（失管防护） | ✅ 已验证（离线） | `position_db.rs` + `restore_positions()`；`scripts/position-recovery-check.mjs` |
| **内核接管（adopt）**：重复客户端不重启风暴 | ✅ 已验证（离线） | `scripts/core-adopt-check.mjs`；socket 改名后可发现并领养旧名 |
| **事件驱动回测器（`--backtest`）** | ✅ 已验证（离线） | `backtest.rs` 单元测试。**逐位相等的端到端门禁仍退役**：旧 `scripts/backtest-check.mjs` 回放的是已删除的 cdylib。替代物是费用+滑点扫描 `scripts/cost-adjusted-edge.mjs`（#865），它不声称逐位回放，当前结论是 NO-GO，见 [`reports/cost-adjusted-edge-72h.md`](reports/cost-adjusted-edge-72h.md) |
| **行情归档（默认开启）**：分段轮转 256MB、无会话上限、<5GB 停录、单写者锁 | ✅ 已模拟实况验证（dry） | 真实 feed 13 分钟 / 1,025,963 事件 / 145.7 MB 重放一致 |
| **UDS + JSON-RPC 2.0 IPC** | ✅ 已模拟实况验证（dry） | **118** 个方法常量，由 `scripts/interfaces-methods-check.mjs` 与 `rust-core/INTERFACES.md` 强制 1:1 对账 |
| **C ABI v2 策略接口** | ✅ 已验证（离线） | CI 真构建并驱动两个真实 cdylib；`foreign_parity.rs` 逐信号对拍 |

### 1.1 IPC 方法面（118 个）

内核派发表共定义 **118** 个 JSON-RPC 2.0 方法（覆盖健康/版本、盘口/K 线、订单/持仓/成交与脱敏导出 `trades.export`、风控/执行策略、多账户与凭据管理、跨所套利 `arb.*`、蓝图编译与智能交易 `blueprint.*`/`smart_money.*`、通知告警热更新 `notify.status`/`notify.set`/`notify.test`、影子进化等）。`core.event` 是推送事件名，不计入可调用方法。

完整方法表与字段契约以 [`rust-core/INTERFACES.md`](rust-core/INTERFACES.md) 为唯一权威来源（CI 通过 `node scripts/interfaces-methods-check.mjs` 防止漂移）。

---

## 2. 策略

### 2.1 策略目录为空（内核零策略）

内核**不含任何策略实现**，`strategy.list` 在出厂状态下返回空。它曾经自带 5 个
（`spread_arb` 抄底、`trend_follow` 追涨、`mean_reversion` 逆向、`pair_arb` 配对套利、
`dog` 疯狗）——2026-09-23 全部删除，因为它们的实测结论一致为负且互相纠缠到无法维护。
每个策略的实测数字、随之退役的门禁、算法留在哪里，见 [更新日志](/changelog)。

策略仍完全可用，只是**全部来自外挂包**：树里另带 **11 套经 `l2-delay` 样本外验真、与 `SpotPanicGuard` / 微波动路由 v2 / `MarketPattern` 智能路由 100% 兼容的官方开源正交纯 Maker Lua 策略包**
（`user_layer/strategies_lua/`，每个包均完整公开 `strategy.lua`、`manifest.json` 的 api 版本/sha256/全部 tunables 参数声明以及 `blueprint.json`），也可以写 cdylib 调用 `user_layer/strategy_logic` 里的纯逻辑，走 C ABI v2 加载。
`user_layer/parity_strategy/` 是 cdylib 范例。落地与验收流程见
[`rust-core/STRATEGY_GUIDE.md`](rust-core/STRATEGY_GUIDE.md)，现役 11 套策略清单见 [策略库总览](/strategies/)，Stone 回测复现与挖掘方式见 [`strategy-miner.md`](strategy-miner.md)。

> **默认禁用是刻意的安全属性**：升级内核**不会**改变在运行会话的交易行为。
> 启用是显式的运维动作（`strategy.enable`）。
>
> 门禁豁免（`GateExemptions`）机制**仍在**：策略可以声明 `timing` / `momentum` 豁免，
> 例如「现货正逆着持仓走」正是某个逆向策略要入场的情形。豁免**只作用于声明它的那个策略的
> 候选单**，且安全边界物理上不可豁免。曾经的端到端验证脚本
> `scripts/strategy-gate-check.mjs` 随被删策略一起退役；现在的覆盖在
> `core/blitzkrieg_core/src/engine.rs` 的豁免单元测试上（不需要 cdylib）。

### 2.2 旋钮（可进化参数）

**旋钮由策略自证**：trait `evolvable_knobs()`（外挂为可选符号 `bk_strategy_evolvable_knobs`）。
**不声明 = 明确不可进化**。配置若落在默认取值域之外，取值域会**自动扩宽以包含现值**
（声明一个自己都不符合的box 会让每次提案都成域违规）。

内核自身不再注册任何声明旋钮的策略，可运行范例在测试里：
`core/blitzkrieg_core/src/strategies/test_support.rs` 的 `TestSpreadArb`，以及
`tests/shadow_evolution_per_strategy.rs` 的两个合成策略。被删三个策略的旋钮名仍在内核 CLI 上
（`--spread-arb-*` / `--trend-*`），因为它们的纯逻辑仍在 `user_layer/strategy_logic/`。

### 2.3 策略工程化

| 功能 | 状态 | 证据 |
| --- | --- | --- |
| 按策略资金分配（sizing / `max_positions` / 配额） | ✅ 已验证（离线） | 内核单元测试；`scripts/strategy-limit-check.mjs` 已随被删策略退役（E2-a / #26） |
| 按策略门禁豁免（`GateExemptions` + 可选符号） | ✅ 已验证（离线） | `engine.rs` 豁免单测；端到端脚本 `strategy-gate-check.mjs` 已退役（E2-b / #27） |
| 影子进化按策略化（参数/孪生/审计/回滚四维隔离） | ✅ 已验证（离线） | `tests/shadow_evolution_per_strategy.rs`；`strategy-evolution-check.mjs` 已退役（E2-c / #28） |
| 策略生命周期：`strategy.load` / `unload` / `reload`（木马式原子交换，带审计） | ✅ 已验证（离线） | E9-b / #64；PR #64 |
| 一键脚手架（零 unsafe 的 `SafeStrategy`） | ✅ 已验证（离线） | `node scripts/blitzkrieg-new-strategy.mjs`；E9-a / #60 |
| 开发者全链路门禁（模板→构建→load→enable→信号→旋钮→孪生） | ✅ 已验证（离线） | `node scripts/strategy-devcheck.mjs`；PR #63 |
| 拒绝原因分布（策略侧自助排障） | ✅ 已验证（离线） | `engine.stats.strategies[].rejectionCauses`；E9-c / #65 |
| 启动期策略选择（`--enable-strategy` / `--disable-strategy`） | ✅ 已验证（离线） | E4-a；与 IPC `strategy.enable` 同一入口 |

---

## 3. 影子进化（Shadow Evolution）

| 项 | 状态 |
| --- | --- |
| 机制 | ✅ 已验证（离线）——**默认 `enabled: false`**（opt-in） |
| 对照实验框架（A/B：对照组关 / 实验组开） | ✅ 已验证（离线）——`core/blitzkrieg_core/examples/shadow_evolution_ab.rs` |
| 无停机热更新（`ArcSwap` 原子交换，按策略独立 cell） | ✅ 已验证（离线）——`ParamRegistry`，每策略一格 |
| 安全锁一：参数渐变 ≤ ±5%（超限跳变被硬拒） | ✅ 已验证（离线）——报告 §2.3 梯度探测 |
| 安全锁二：底层风控不可进化（`ImmutableConfig` 不可达） | ✅ 已验证（离线） |
| 审计：按策略分文件 `data/evolution/&lt;strategy&gt;.jsonl` | ✅ 已验证（离线） |
| `apply` / `rollback` 按策略独立 | ✅ 已验证（离线） |
| **实况长期运行** | ⚠️ **未做**——生产从未开启（`enabled=false`），**在跑会话中从未真实进化过** |

**A/B 结论**（[影子进化](/rust-core/SHADOW_EVOLUTION)）：
修复三处建模保真度缺陷后，整机 A/B 中**进化真实触发 1 次并带来增益**——
B 组净盈亏 +12.66、胜率 +6.6pt、回撤不变，参数单调收敛一步（cap 0.45→0.4365）。

> 读这份报告务必先看它的 **§0 相对首版的更正**：首版结论「0 触发」曾被误当作工况偶然，
> 实为三处建模缺陷（D-2/D-3）所致。

---

## 4. 市场与通知扩展

| 扩展 | 提供 | 状态 |
| --- | --- | --- |
| `extensions/polymarket/` | 基于官方 [`rs-clob-client-v2`](https://github.com/Polymarket/rs-clob-client-v2) 的薄封装（CLOB 下单/撤单/自检/扫盘、`clob::ws::Client` 行情与用户 WS、CTF 链上赎回）、Protocol V2/V3 `position_id` 签名路由、Nex 引擎适配层与 `POLYMARKET_CLOSE_ONLY` 切量保护、gzip `POST /books` 轮询与 Gamma 轮盘发现 | ✅ 实盘已验证：下单/撤单全生命周期（2026-09-20 真实落所）+ 5s 余额对账；成交（fill）捕获已修复（maker 成交上报 + 全量 user-WS 订阅），待下一笔真实成交复验 |
| `extensions/kalshi/` | Kalshi 预测市场接入（自研 RSA-PSS 签名、令牌桶限流、REST 行情/发现/执行；Kalshi 无官方 Rust SDK） | ✅ 已实现（单测与离线门禁覆盖）；实盘未验收 |
| `extensions/predictfun/` | predict.fun 预测市场接入（自研 `alloy` EIP-712 签名、JWT/API-Key 鉴权、REST 行情/发现/执行；predict.fun 无官方 Rust SDK） | ✅ 已实现（单测与离线门禁覆盖）；实盘未验收 |
| `extensions/polysimulator/` | 寄生本地仿真撮合执行器（行情跟随 Polymarket，用于可控撮合演练） | ✅ 已验证（离线） |
| `extensions/chainlink/` | Chainlink 60s TWAP 结算参考价流（替代原 `binance_spot`） | ✅ 已验证（单元/离线编译） |
| `extensions/notify_telegram/` | Telegram Bot 告警推送插件（支持设置页热更新与测试推送） | ✅ 已实现（测试覆盖） |
| `extensions/notify_wecom/` | 企业微信 Webhook 告警推送插件（支持设置页热更新与测试推送） | ✅ 已实现（测试覆盖） |

**扩展契约**（`core/market_api`，**内核零市场代码**）：
`DataFeed` · `MarketDiscovery` · `OrderExecutor` · `MarketPlugin` · `MarketHost`。
新增交易所 = 写一个 crate + 用 Cargo feature 注册，**内核不改一行**。
指南：[扩展开发指南](/rust-core/EXTENSION_GUIDE)。

**扩展配置**（`extensions/&lt;name&gt;/config.toml`）：`[meta]` 已被内核读取并与已链接的
扩展做漂移校验（KI-11 / §59）；`[market]`/`[risk]`/`[dependencies]` 被识别但
**无适配器读取**，启动时明确报告为 `declared_only`。**无热加载**。

---

## 5. 界面

### 5.1 Vue 面板（`ui/webapp/webui`，服务在 `/panel`）

技术栈：Vue 3 + TS + Vite + Tailwind v4 + shadcn-vue 风格本地组件 + Reka UI +
ECharts + Pinia + VueUse。设计基调：Apple 风格、金橙主调、全站统一 `.glass` 半透明毛玻璃卡片（已移除 `.glass-dense` / `.glass-solid`）。

| 页面 | 内容 | 状态 |
| --- | --- | --- |
| **总览** `Overview.vue` | 余额卡（dry 模拟 / live 交易所）、权益曲线、引擎统计、策略与持仓摘要 | ✅ 已实盘验证 |
| **行情面板** `HftPage.vue` | 轮次头部（倒计时 + 状态固定槽位）、筹码价格、持仓表、历史订单（分页/筛选/重置）、一键「导出分析」（脱敏导出） | ✅ 已实盘验证 |
| **回放复盘** `BacktestPage.vue` | `--backtest` 报告：KPI、策略表、拒单归因、极值、风险/错误徽标 | ✅ 已验证（离线） |
| **策略** `Strategies.vue` | 按策略分账、配额、旋钮；按「账户 × 策略」启用 | ✅ 已实盘验证 |
| **套利** `ArbitragePage.vue` | 跨所双腿工作台：配置、就绪体检、状态 | 面板入口存在（验收见 [跨所套利](/arbitrage)） |
| **蓝图** `BlueprintPage.vue` | 节点式策略搭建与编译 | 面板入口存在（验收见 STRATEGY_GUIDE） |
| **智能交易** `SmartTradingPage.vue` | 聪明钱扫榜与逆向出蓝图 | 面板入口存在（验收见 [智能交易](/smart-trading)） |
| **裁决流** `Decisions.vue` | 决策、意图与拒绝原因 | 面板入口存在 |
| **进化** `EvolutionPage.vue` | 参数进化、影子评估与策略挖掘引擎控制台（`StrategyMinerCard.vue`） | ✅ 已验证（离线） |
| **插件** `Plugins.vue` | 扩展 / 行情 / 工具（`ToolPlugin` API）三类只读注册表与实时健康探测（绑定即启用，无写动词） | ✅ 已验证（`check:plugins-readonly`） |
| **设置** `SettingsPage.vue` | 通用、网关与网络、版本与更新、风控与策略、**通知告警**（`SettingsNotify.vue`） | ✅ 已验证 |

主导航按「总览 / 行情 / 回测 / 策略组（策略、套利、蓝图、智能交易、裁决流、进化）/ 插件 / 设置」分组；设置页有「通用 / 网关与网络 / 版本与更新 / 风控与策略 / 通知告警」五个标签。页面与路由的对照见 [面板与 API](/panel-and-api)。

**面板能力**

| 功能 | 状态 | 说明 |
| --- | --- | --- |
| 会话制鉴权（登录页 + CSPRNG 凭证 + 可吊销） | ✅ 已验证 | 参照 freqtrade 设计；`/api/snapshot` 未鉴权返回 401 |
| 凭证只来自 env（不由程序生成） | ✅ 已验证 | 环境变量提供；PR #83 |
| 主题跟随系统（深浅双主题） | ✅ 已验证 | `check:theme`（含 Safari <14 旧 API 分支） |
| 会话失效恢复 | ✅ 已验证 | `check:session`——401 是**状态**不是**错误**，自动回登录页 |
| 数字滚动动画（几乎所有数字） | ✅ 已验证 | `check:round` 33 项；实测基线误差 0.00px |
| 响应式（360→1440 八档无横向溢出） | ✅ 已验证 | 移动端行情页已防订单/表格撑窄视口；手机端内容上边距 32px |
| 行情存活检测（feed-dead 提示） | ✅ 已验证 | `check:feed` |
| 网络诊断（设置页卡片） | ✅ 已验证 | `check:net` 12 项；`GET /api/netcheck` 读缓存 + `POST /api/netcheck/probe` 强制重探（`blitzkrieg net-check` 的同一份报告） |
| 拒单归因可视化 | ✅ 已验证 | `check:rejections` + `RejectionChart.vue` |
| 余额口径（本金＋净利润、费用计支出） | ✅ 已验证 | `check:balance` 15 项 |
| 引擎启停控制 | ✅ 已验证 | `check:lifecycle` |
| 告警音效 | ✅ 已验证 | `composables/alertSounds.ts` |
| 通知告警热配置（Telegram / 企业微信） | ✅ 已验证 | 设置页「通知告警」标签使用标准 `Switch` 开关，经 `/api/notify-status`、`/api/notify-set`、`/api/notify-test` 热更新与测试推送 |
| 一键导出脱敏交易分析文件 | ✅ 已验证 | 行情页「导出分析」按钮调用只读 `/api/trades-export`（`trades.export`），不含凭据 |
| **策略/插件管理入口的完全对等（E9-g）** | 🚧 部分 | 面板已有 Plugins 页；Epic #59 要求与 TUI Plugins 页**完全对等**（列表/启停/审计/热参查看） |
| **Tauri 桌面打包的端到端验收** | ✅ 已验证 | 壳窗口指向内嵌只读 WebServer 的 `/panel/`；`desktop_snapshot` / `desktop_command` 对真 dry 内核全链路绿（`ui:webapp` 的 `cargo test --test chain`，测试自带内核） |

### 5.2 TUI（`ui/ui_kit_panel`，ratatui + crossterm）

| 功能 | 状态 |
| --- | --- |
| 4 个 tab：Overview / Positions / Trades / Plugins | ✅ 已验证（PTY 冒烟） |
| `:` 命令行、滚动日志 | ✅ 已验证 |
| 首启 self-check 清单（逐项点亮，失败给排查命令） | ✅ 已验证（E9-f / #61） |
| 底部 hint 条轮播、`?` 帮助浮层 | ✅ 已验证 |
| 命令历史（↑/↓）与补全（Tab） | ✅ 已验证 |
| 失败命令带原因 + 建议动作；`risk.kill` 全屏红条 | ✅ 已验证 |
| 内核生命周期管理（`--manage`） | ✅ 已验证 |
| `n` 网络诊断浮层（四条路径逐条点灯，`netcheck` 命令同源） | ✅ 已验证 |

一键启动：`bash scripts/tui-demo.sh` / `bash scripts/tui-demo.sh --manage`；门禁 `node scripts/tui-demo-check.mjs`。

### 5.3 UI Kit（`ui/ui_kit`）

| 契约 | 状态 |
| --- | --- |
| 纯展示层 + 网关命令通道（core / web / tui / app 四层，**无交易逻辑**） | ✅ |
| **零 GUI 依赖**（不许引 tauri） | ✅ 有断言（`ui:webapp`） |
| 命令通道：`Supervisor`（spawn/stop/**adopt**，绝不重复起核）+ `Dispatcher` | ✅ `scripts/ui-kit-gateway-check.mjs` PASS |
| 崩溃上报与替换：区分「崩溃 / 主动停止」、有限预算（5 次）指数退避、面板显示崩溃横幅 | ✅ E12-c / #94，`scripts/gateway-crash-recovery-check.mjs` PASS（16 项） |
| **无任何下单 API** | ✅ 设计约束 |
| 事件推送（`EventBus` 取代纯轮询，保留轮询兜底） | ✅ E5-b / #33 |

### 5.3.1 单二进制分发与一体化启动（`blitzkrieg`，E12 / #94）

| 契约 | 状态 | 证据 |
| --- | --- | --- |
| **单二进制多命令分发**（`run`、`start`、`stop`、`restart`、`status`、`logs`、`service`、`core`、`tui`、`web`、`net-check`、`doctor`、`version`、`update`；shim 另有 `backup`、`upgrade`） | ✅ 已验证 | `scripts/unified-launcher-check.mjs`；`net-check` 退出码 0 全通过 / 1 有失败 / 2 探测跑不起来。逐条用法见 [常用命令与脚本](/cli-reference) |
| **部分启动模式**（`run` 默认 Web、`run --tui`/`-tui` 仅 TUI、`tui --attach` 只连接） | ✅ 已实现 | 统一启动器参数与共享 Dispatcher |
| **一体化默认托管**（`blitzkrieg run` 一键同时起内核与 UI，默认 `lifecycle: on`） | ✅ 已验证 | PPID 严格归属 launcher，孤儿守护 |
| **终端显式接管**（`blitzkrieg tui --attach`） | ✅ 已验证 | 仅监视现有内核，绝不杀死非本进程拉起的内核 |
| **父进程监控与零僵尸**（`SIGINT`/`SIGTERM` 级联清理，`Supervisor::stop()`） | ✅ 已验证 | SIGTERM 优雅退出后无僵尸进程、socket 自动解绑 |
| **结构性只读模式**（`--readonly` 穿透至内核） | ✅ 已验证 | 不构造出网桥梁，`mode: "readonly"` |
| **发布包体积预算**（≤ 50MB 单二进制，≤ 500MB 发布包） | ✅ 已验证 | `blitzkrieg` 1.81 MB (3.6%)，发布包 20.40 MB (4.1%) |

### 5.4 Node 层（**已删除**，见 §4 / D-24）

**此处不再有 Node 应用外壳。** 0.2 期间旧 Node 交易域与随后残留的源码层
（`src/`、`tests/`、`package.json`、`tsconfig.json`）已整体删除（`81dd253e`、
`62b16c88`）。生产栈 100% 是 Rust：`blitzkrieg-core` 引擎与 Polymarket 扩展由
`ui_kit_web` 拉起并监管，后者同时服务 Vue 面板及其 API。

Node **仅**作为验收门禁的驱动存在（`scripts/*.mjs`，**零依赖、只用 stdlib**，
根目录无需 `npm install`）。这些脚本会拉起临时隔离的内核并通过 UDS JSON-RPC 与其
通信——它们是「验证工具」，不是产品的一部分。详见
仓库内的 `scripts/README.md`。


---

## 6. 运维与可观测性

| 功能 | 状态 | 证据 |
| --- | --- | --- |
| 行情归档常开（分段轮转 + 磁盘护栏 + 单写者锁） | ✅ 已实盘验证 | `MIGRATION_LOG §36/§37` |
| 账本/成交/订单/持仓落盘（JSONL + SQLite） | ✅ 已实盘验证 | `data/` 下各文件 |
| 引擎统计（`engine.stats`）：按策略分账、配额占用、拒单归因、门禁计数 | ✅ 已实盘验证 | 面板策略页 |
| **网络诊断（`net.check`）**：「是它还是我们？」 | ✅ 已验证 | 四条路径（CLOB REST / Gamma 发现 / Binance 现货 / CLOB 成交流）逐条走 解析→TCP→TLS→一次便宜请求；CLI `blitzkrieg net-check [--json]`、TUI `n`、WebUI 设置页；只读、不碰订单与账本 |
| 巡检脚本（`scripts/soak-health.sh`，含归档新鲜度） | ✅ 已验证 | 零 token 巡检；可挂 launchd/cron |
| soak 监控（`scripts/soak-monitor.mjs`） | ✅ 已验证 | 长跑采样 |
| 微信 CI 通知（`WECHAT_WEBHOOK`，未配则安全跳过） | 🚧 未配置 | `notify (wechat)` 作业已在 CI 中 |
| **性能基准（延迟 P50 < 10ms / P99 < 100ms）** | ⚠️ **未做** | 属 0.5 里程碑，见 [`KNOWN_ISSUES.md`](KNOWN_ISSUES.md) §5 |
| **故障注入测试**（断线重连 / 部分成交 / 幽灵单 / 限频） | 🚧 部分 | 崩溃恢复已覆盖（订单/持仓/接管）；断线重连、限频仅部分覆盖 |

---

## 7. 仓库治理与工程基建

| 项 | 状态 | 证据 |
| --- | --- | --- |
| CI 四类门禁 + 通知（6 项检查） | ✅ 全绿 | `main` 上 6/6 success |
| 密钥扫描（工作树阻塞 + 每周全历史 + gitleaks） | ✅ | `scripts/secret-scan.sh` |
| Issue / PR 模板 + 标签体系（44 个） | ✅ | `.github/ISSUE_TEMPLATE/`、`.github/labels.yml` |
| 分支保护 / 规则集 / Push Protection | ❌ **平台限制** | GitHub Free 私有仓库不可用（D-8） |
| rustfmt / clippy 门禁 | ✅ 已强制 | CI 强制 `cargo fmt --all -- --check` 与 `clippy -D warnings` 清零 |
| 文档层（规范 / 状态 / 架构 / 历史） | ✅ | 历史规范文档（`DEVELOPMENT.md` 已不再收录于本站） |

---

## 8. 0.1 里程碑（E1–E7）

GitHub Milestone **v0.1 #1 已关闭**（22 个 Issue 全关）。

| 史诗 | 内容 | 状态 |
| --- | --- | --- |
| **E1** Blitzkrieg 清零 | 运行时零遗留品牌相关性（pre-takeover brand） | ✅ 完成（socket/env/协议/化妆项/remote 全部处理；加密盐与链上备注按用户裁决**有意保留**，见 D-13） |
| **E2** 多策略底座 | 按策略资金 / 门禁 opt-out / 影子进化按策略化 | ✅ 完成（#26/#27/#28） |
| **E3** 策略重构（疯狗 / HFT） | 用影子进化优化主策略 | ✅ 完成——**结论是「保持基线不改」**：F1/F3/F4 三个候选在留出段上**均不落地**（#29） |
| **E4** 对冲策略 | ≥1 趋势 + ≥1 逆向 | ✅ 完成（trend_follow #30、mean_reversion #31；两个策略 2026-09-23 已随其余三个一起删除） |
| **E5** TUI + 插件管理器 | 完整 TUI 与插件管理 | ✅ 完成（#32/#33/#34） |
| **E6** Tauri WebUI | Tauri 完成 WebUI | ✅ 壳窗口指向内嵌只读 WebServer 的 `/panel/`，`desktop_snapshot` / `desktop_command` 对真 dry 内核全链路已验（`cargo test --test chain`） |
| **E7** 策略接口全功能化 | C ABI v2 + 外挂标准化 | ✅ 完成（#38） |

> **E3 的「不改」是交付，不是失败。** `ROADMAP_V0_1.md §4.2` 明确写了
> 「若无稳健改进，**如实报告「不改」**——不为了交付而调参」。三项候选均被留出段证伪：
> F1 确认窗下调决策中性、F3 自适应 trailing 压回吐但毛利和降 21%、F4 子轮再入场整体毛利为负。

---

## 9. 进行中的 Epic（**开放，勿关**）

### 9.1 #57 — E8 Web 前端重构

shadcn-vue + ECharts + Pinia + VueUse 重建 Web 前端，替换旧的 `ui/hft.html` 单文件面板
（该文件已随 0.2 的遗留清理删除，见 §4）。
子任务 E8-a（骨架）/ b（快照驾驶舱）/ c（图表层）/ d（指令面 & 打包）。

**实际进度**：主体已落地（Vue 面板 5 页 + ECharts + 主题 token + liquid glass），
但作为 Epic **未正式收口**——旧 hft.html 的信息面对照清单（该文件现已不存在，
只能对照 git 历史）未逐项验收，
Tauri 打包（`frontendDist` 指 `dist/`，窗口运行时指向内嵌只读服务器的 `/panel/`）与
`desktop_snapshot` / `desktop_command` 全链路已验（`ui:webapp` 门禁 `cargo test --test chain`）。

### 9.2 #59 — E9 产品化补完

「API 必须全功能、易于开发；TUI/WebUI 必须傻子都会用。」原则：
**任何新面世面 must 全功能且有人用得起来的完整闭环 = API + 文档 + 示例 + 门禁 + UI 呈现 五件套。**

| 子项 | 内容 | 状态 |
| --- | --- | --- |
| E9-a | 策略 SDK 脚手架（一键生成 + 门禁） | ✅ 完成（#60 / PR #63） |
| E9-b | 开发回环：`reload` / `unload` 原子交换带审计 | ✅ 完成（PR #64） |
| E9-c | 调试可见性：`rejectionCauses` | ✅ 完成（PR #65） |
| E9-d | 类型安全：`SafeStrategy` trait 包装层 | ✅ **已实现**（`user_layer/strategy_api/src/safe.rs`） |
| E9-e | TUI hint 条 + `?` 帮助浮层 + 历史/补全 | ✅ 完成（E9-f / #61 同批） |
| E9-f | 错误反馈带 next-step + 首启 self-check | ✅ 完成（#61 / PR #62） |
| E9-g | WebUI 策略/插件管理与 TUI **完全对等** | 🚧 部分 |
| E9-h | 策略开发者签名页（浏览器加载本地 dylib） | 📋 **延期到 0.3**（浏览器无法直连 UDS） |

> ⚠️ **E9 的验收标准里有一条现在没有落点**：原文要求「`dog_strategy` 改为 `SafeStrategy`
> 示例后 LOC ≤ 40」。该改写**曾经达成**（KI-7：53 行、零 `unsafe`），但那个示例
> 2026-09-23 随 5 个策略一起删除，于是 `SafeStrategy`（`user_layer/strategy_api/src/safe.rs`）
> 在树里**没有任何范例**——它仍然可用、仍有单元测试，只是没有可照抄的模板。
> 详见 [`KNOWN_ISSUES.md`](KNOWN_ISSUES.md) §3.3 与 KI-7。

### 9.3 规模化压测

| 门禁 | 目标 | 状态 |
| --- | --- | --- |
| `node scripts/scale-plugins-check.mjs` | 50 策略 × 100 插件注册表读取 < 100ms | ✅ 已有门禁 |
| `node scripts/feed-scale-check.mjs` | 40 连接 10 分钟行情推送丢包率 0 | ✅ 已有门禁 |

---

## 10. 功能缺口速查（按重要性）

| # | 缺口 | 影响 | 详见 |
| --- | --- | --- | --- |
| 1 | **Live 链路从未验证** | 所有「能赚钱」的结论都建立在 dry 之上 | [`KNOWN_ISSUES.md`](KNOWN_ISSUES.md) §1 |
| 2 | **影子进化实况从未开启** | 进化的真实收益只有离线 A/B 证据 | §3.2 |
| 3 | ~~**E6 Tauri 端到端未验**~~ | ✅ 已验证（见 §5.1，`cargo test --test chain`） | §5.1 |
| 4 | **性能基准未做** | 无法证明「低延迟」 | §6 |
| 5 | **E9-g / E9-h 未完成** | 面板与 TUI 能力不对等 | §9.2 |
| 6 | ~~**E12 一体化启动**~~ | ✅ 已完成（#94，单二进制 `blitzkrieg` 多命令、默认生命周期管理、零僵尸退出） | §5.3.1 |
| 7 | ~~**fmt/clippy 债未清**~~ | ✅ 已清零并纳入 CI 门禁 | §7 |

---

_维护者：ceer_quant · 相关（内部，`dev-docs/` 不公开）：`dev-docs/KNOWN_ISSUES.md` · `dev-docs/DECISIONS_PENDING.md` · `dev-docs/ROADMAP_V0_1.md`_
