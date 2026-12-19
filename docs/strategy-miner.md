---
title: 西蒙斯 · 策略挖掘引擎与工具类插件
description: 西蒙斯（Simons）自主策略挖掘引擎（blitzkrieg-strategy-miner）、现役 11 套 l2-delay 验真正交智能路由策略池、度量与选拔层闭环及统一工具类插件契约（bk_contract::ToolPlugin）。
outline: [2, 3]
---

# 西蒙斯（Simons）策略挖掘引擎与工具类插件

> **这页解决什么**：说明 **西蒙斯（Simons）策略挖掘引擎**（`extensions/strategy_miner`）如何以文艺复兴式样本外统计纪律挖掘、验真并维护智能路由策略池（v0.4.6 起收敛为现役 11 套 `l2-delay` 验真正交纯 Maker），如何与度量与选拔层（统一 EV 归因、相关性去伪分散、5m 分块自举 `Probation` 统计自动门）构成闭环，以及 BlitzkriegBot 统一的工具类插件契约（`bk_contract::ToolPlugin`）。
> **适合谁**：希望自动批量挖掘多行情体制 `+EV` 策略的交易员，以及需要基于 `ToolPlugin` 开发或接入独立工具插件的开发者。
> **证据边界**：西蒙斯策略挖掘引擎的语料清洗、基因组变异、合规 Lua 生成与签名、Stone 回测优胜劣汰与 IPC 闭环（PR #498 / #499）、v0.4.6 现役 11 套正交 Maker 收敛以及 5m 分块自举统计选拔门（PR #535 / #707 / #800 / #818–#820）均已通过离线单元测试与门禁验证。离线 `+EV` 回测结果不代表实盘承诺，`DRY_RUN` 出厂默认保持 `true`。

## 1. 架构定位：为什么抽象为工具类插件

BlitzkriegBot 坚持 **微内核 + 契约化插件** 原则：交易内核（`core/blitzkrieg_core`）只负责订单引擎、风控、账本与撮合状态机，绝不混入离线语料清洗、批量回测编排或链上数据拉取等重型外围任务。

随着 `tools/` 目录演化出多个独立工具（如策略挖掘引擎 `extensions/strategy_miner` 与链上历史拉取器 `extensions/onchain_pull`），系统在无 I/O 叶子契约 `core/bk_contract/src/tool.rs` 中引入了统一的 **`ToolPlugin` API**（配套 `ToolPluginRegistry` 与 `ExtensionType::Tool`），与市场插件（`MarketPlugin`）、通知插件（`NotifyPlugin`）并列成为三大标准插件面：

| 插件面 | 契约位置 | 职责边界 | 典型实现 |
| --- | --- | --- | --- |
| **市场插件** `MarketPlugin` | `core/bk_contract` + `core/market_api` | 行情、发现、下单、对账 | `extensions/polymarket`、`kalshi`、`predictfun`、`polysimulator` |
| **通知插件** `NotifyPlugin` | `core/bk_contract/src/notify.rs` | 异步告警推送与冷却防轰炸 | `extensions/notify_telegram`、`extensions/notify_wecom` |
| **工具插件** `ToolPlugin` | `core/bk_contract/src/tool.rs` | 离线研究、策略挖掘、链上数据拉取与只读健康探测 | `extensions/strategy_miner`、`extensions/onchain_pull` |

`ToolPlugin` 运行时只接收窄化的 `ToolContext`（`workspace_root`、`state_dir`、可选 `kernel_socket`、`dry_run`），**永远拿不到**账户私钥、签名器、OME 内部状态或直接下单能力。

## 2. 策略挖掘引擎五步闭环

`blitzkrieg-strategy-miner`（`extensions/strategy_miner`）将策略挖掘抽象为可单次执行（one-shot）或按周期后台守护（`--loop-interval-sec`）的五步流水线：

1. **语料清洗与行情画像（`corpus.rs`）**：从 `--archive-dir`（如 `data/archive`）自动过滤单一轮次族（默认 `300s`），或直接读取 `--corpus` 预清洗 JSONL，还原每轮结算真值并统计各行情机制 Tick 分布。
2. **8 大行情机制种子库与确定性变异（`genome.rs`）**：内置覆盖 8 种市场机制（冷静开盘锚定、中盘均值回归、盘口失衡微回归、现货领先动量、尾盘共识锁定、高 Gamma 做市点差、恐慌尾部反转、低波动稳态做市）的种子基因组；每轮从历史冠军谱系（`data/strategy_miner/genealogy.json`）派生确定性变异体（`--mutations`）。
3. **经验预筛与多样性配额（`screener.rs`）**：对候选基因组执行快速经验预筛，按行情机制分配配额（`--max-per-regime`）并截断至总候选上限（`--max-candidates`），避免单一机制扎堆。
4. **合规 Lua 策略包生成与签名（`emitter.rs`）**：自动生成符合内核沙箱与全部门禁要求的 `strategy.lua`（内联 `common/decimal.lua`、声明 `bk_thesis_death`、纯 Maker 持有至结算）、`manifest.json`（含 `sha256`、`holds_to_settlement: true`、`entry_maker: true`）与 v2 `blueprint.json`。
5. **Stone 权威 `+EV` 回测淘汰与 IPC 闭环（`stone_verifier.rs`、`ipc_bridge.rs`）**：
   - 分批调用真实的 `blitzkrieg-core --backtest`（Stone 回测器）对候选包进行权威验证；
   - 仅保留同时满足 `--min-trades`、`--min-ev`、`--min-pf`、`--max-dd` 且严格 `+EV` 的策略，不达标的候选包自动清理（`prune_failed_candidates`）；
   - 当提供 `--socket` 时，通过 JSON-RPC 2.0 触发 `strategy.packages.reload` 热重载；如显式开启 `--auto-enable` 与 `--enable-shadow-evolution`，可进一步启用通过验证的策略并激活影子进化自动迭代。

## 3. CLI 用法与关键参数

构建并运行单次挖掘（仅生成与 Stone 验真，不改动运行中内核）：

```bash
cargo build --release --bin blitzkrieg-core --bin blitzkrieg-strategy-miner
./target/release/blitzkrieg-strategy-miner \
  --archive-dir data/archive \
  --lua-strategy-dir user_layer/strategies_lua \
  --state-dir data/strategy_miner \
  --max-candidates 24 \
  --max-per-regime 4 \
  --min-trades 3 \
  --min-ev 0.005 \
  --min-pf 1.05 \
  --max-dd 50.0
```

常用参数一览（与 `extensions/strategy_miner/src/main.rs` 逐项对齐）：

| 参数 | 默认值 | 说明 |
| --- | --- | --- |
| `--corpus <path>` | 无 | 指定预清洗的单一轮次族 JSONL 语料 |
| `--archive-dir <dir>` | 无 | 原始归档目录（自动过滤生成干净语料） |
| `--lua-strategy-dir <dir>` | `user_layer/strategies_lua` | 签名后的 Lua 策略包输出目录 |
| `--blitzkrieg-bin <path>` | `target/release/blitzkrieg-core` | 用于 Stone 权威回测的内核二进制路径 |
| `--socket <path>` | 无 | 运行中内核的 UDS 路径（用于热重载与影子进化联动） |
| `--state-dir <dir>` | `data/strategy_miner` | 冠军谱系 `genealogy.json` 与每轮报告 `cycle-*.json` 目录 |
| `--round-sec <sec>` | `300` | 目标轮次周期（秒） |
| `--stone-tick-ms <ms>` | `1000` | Stone 回测步进间隔（毫秒） |
| `--stone-batch-size <n>` | `4` | 每批并行 Stone 验真的候选数 |
| `--max-candidates <n>` | `24` | 每轮送入 Stone 的最大候选策略数 |
| `--max-per-regime <n>` | `4` | 每个行情机制最多保留的候选数 |
| `--mutations <n>` | `2` | 每个历史冠军每轮派生的变异体数量 |
| `--min-trades` / `--min-ev` / `--min-pf` / `--max-dd` | `3` / `0.005` / `1.05` / `50.0` | Stone 权威回测准入门槛（未通过即自动淘汰） |
| `--auto-enable` | `false` | 经 IPC 自动启用通过验证的 `+EV` 策略 |
| `--enable-shadow-evolution` | `false` | 经 IPC 激活影子进化自动迭代 |
| `--skip-stone-verify` | `false` | 干跑模式：跳过 Stone 子进程验证（仅预筛与生成） |
| `--loop-interval-sec <sec>` | `0`（单次） | 持续自迭代守护间隔秒数（`0` 表示单次运行） |

## 4. 已迁移的工具类插件与 WebUI 入口

当前 `tools/` 目录下的全部工具均已实现 `bk_contract::ToolPlugin`：

- **`strategy_miner`**（`extensions/strategy_miner/src/tool_plugin.rs`，分类 `strategy_mining`）：声明动作 `status`、`seeds`、`screen`、`mine`；支持单次执行、后台守护、IPC 闭环、读取归档与生成策略。
- **`onchain_pull`**（`extensions/onchain_pull/src/tool_plugin.rs`，分类 `data_acquisition`）：声明动作 `list`、`pull`；封装 Polymarket Data / Gamma / CLOB 链上历史拉取与回测 JSONL 转换。

在 WebUI 中，这两项能力分为清晰的只读与控制入口：

- **控制入口（策略 → 进化页 `EvolutionPage.vue`）**：内置「西蒙斯策略挖掘引擎」控制台（`StrategyMinerCard.vue`），通过本机鉴权网关 `/api/strategy-miner/status`、`POST /api/strategy-miner/run` 与 `POST /api/strategy-miner/stop` 启动/停止挖掘任务，实时查看冠军谱系、最近一轮 Stone 回测结果与日志尾部。
- **只读注册表与健康探针（插件页 `Plugins.vue`）**：通过 `GET /api/tool-plugins` 展示全部注册工具插件的版本、分类、健康状态（`健康` / `异常`）、声明能力与动作清单及本地探针详情，严格保持插件页「绑定即启用、零写动词」的只读治理约束。

## 5. 西蒙斯方法论、现役 11 套正交策略池与选拔闭环

从 v0.4.5 起，西蒙斯策略挖掘引擎不再只输出静态脚本，而是直接与 **智能路由池** 和 **度量与选拔层** 形成端到端闭环：

1. **严格样本外准入**：所有候选策略均在时序切分与 `l2-delay` 多窗 OOS 的 **5m（`300s`）** 真实盘口语料上按保守触价 Maker 成交、0% Maker 费率 + `@almach` 持有至结算规则验证，必须同时满足样本内外双正、低重叠度配额才允许进入 `user_layer/strategies_lua/`。
2. **现役 11 套正交智能路由池（v0.4.6 收敛）**：在 v0.4.5 64 策略池的基础上，v0.4.6 经全量实证审计永久移除了 20 套负期望包，将生产目录 `user_layer/strategies_lua/` 收敛为 **11 套 100% 开源**、经 `l2-delay` OOS 验真的正交纯 Maker 策略包（与 `SpotPanicGuard` 及微波动路由 v2 100% 兼容，`Panic` 与 `Unsure` 体制均保持 fail-closed 空池）。
3. **度量与选拔层闭环（PR #535、#707、#711）**：
   - **Probation 观察期**：新挖掘策略强制 fail-closed 进入 `probation`（`probation_size_scale = 0.25`）小仓位运行，禁止手工开关绕过统计门，并建立墓地策略防误重开护栏。
   - **相关性去伪分散**：通过只读 IPC `strategy.attribution` 在 ≥200 笔滚动窗口上输出策略间日收益 Pearson 相关性矩阵，相关系数 `r > 0.70` 的策略对标注为 **伪分散**。
   - **统计晋升与退役**：基于 `attribution::compute_strategy_ev` 唯一 EV 真值源与 5m 轮次分块自举（Clustered Bootstrap）95% CI + 回撤惩罚自动判定转正（`Active`）或停用归档（`Retired`）。

## 6. 现役 11 套开源策略包路径与正确复现前提

**全部 11 套现役策略的完整代码与参数均已在仓库公开**，位置统一为 `user_layer/strategies_lua/<策略名>/`（每一套均包含 `strategy.lua` 完整执行逻辑、`manifest.json` 全部可调参数/默认值/范围/SHA-256 签名，以及 `blueprint.json`），不存在“只给名字不公开参数”的黑箱。完整 11 套策略清单与 v0.4.5 历史 64 策略盲测归档对照见 [策略库总览](/strategies/)。

::: warning 正确复现与评估的硬性前提
1. **必须跑官方 Stone 回测引擎**：验证任意策略请编译并运行 `blitzkrieg-core --backtest --backtest-mode verify --round-sec 300 --lua-strategy-dir user_layer/strategies_lua`（与实盘共享同一套撮合、延迟、费用与账本内核）。脱离 Rust 内核自行用脚本重写的近似逻辑无法还原真实队列、点差与风控闸门行为。
2. **必须使用 5 分钟（`300s`）完整盘口语料**：现役 11 套策略全部面向 **5m 轮次**设计，请先通过 [快速开始](/getting-started) 配置可达交易所的网络环境（`blitzkrieg net-check` 验证）并录制 `data/archive/` 5m 归档。历史上遗留的 15m 3 档快照或测试夹具已过期，不可用于评估当前策略池。
:::

关于自定义工具类插件的 Rust Trait 签名与注册表用法，见 [扩展开发指南 §2.7](/rust-core/EXTENSION_GUIDE#tool-plugin)。
