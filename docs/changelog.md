---
title: 更新日志
description: BlitzkriegBot 的版本记录。0.4.6、0.4.5、0.4.4 与 0.4.3 正文与仓库根目录 CHANGELOG.md 同步。
outline: [2, 3]
---

# 更新日志

本页的 0.4.6、0.4.5、0.4.4 与 0.4.3 正文与仓库根目录 `CHANGELOG.md` 同步，格式遵循 [Keep a Changelog](https://keepachangelog.com)，版本号遵循 SemVer。更完整的历史条目仍保留在仓库根目录的 `CHANGELOG.md`。

当前发布版本是 **[0.4.6](/release-notes-v0.4.6)**（2026-12-19）。若你想先看摘要，请读 [0.4.6 发布说明](/release-notes-v0.4.6)。

## [0.4.6] - 2026-12-19 {#v0.4.6}

0.4.5 → 0.4.6 共合入 **255 个 PR（722 个提交，PR #541–#824）**，六大核心升级主线：

- **智能合成对冲止损、洗盘棘轮 / 逆共识护盾与重仓分级止损（PR #546–#548、#690–#692、#698、#721、#764、#769、#775–#776、#790、#807、#814、#817、#822–#823）**：
  - 默认启用智能合成对冲止损（`hedge_exit_enabled = true`）：保护性退出时对比卖持仓腿 vs 买对侧腿锁定 `$1.00` 结算，择优路由并在成对后自动链上 Merge 释放保证金（含 PAIR UI）；新增对侧冲击上限（`5c`）、合并成本硬顶（`$1.38`）与 0% 费率 Maker 逃生通道。
  - 关闭默认 `+5%` Taker 保本锁（`holder_breakeven_trigger_pct = 0`）改由 0% 费率盈利对冲 Maker 守护（`+75%` 直触 / `+35%` 回落 `10pp` 步进）；`holder_stop_pct` 校准为 `80%`（配 `exit_grace_sec = 15`、`stop_max_spread = 0.05` 与持续穿价/灾难性旁路 `stop_require_spot_flip = true`）。
  - 默认上线洗盘止损棘轮（`BK_WHIPSAW_EXIT_MODE=stop_wide`，50%/30%）、跨资产逆共识止损护盾（`BK_COUNTER_CONSENSUS_EXIT_MODE=stop_strict`，25%）与尺度不变重仓分级止损 S4c（`BK_HEAVY_POS_STOP_MODE=on`，1.5x–2.2x 封顶 50%、≥2.2x 封顶 35%）。
- **11 套 `l2-delay` 验真正交 Maker、6 大微观形态与微波动路由 v2（PR #699–#701、#779–#781、#785、#789、#796、#798、#800、#802、#805、#809、#818–#820）**：
  - 淘汰 20 套实证负期望策略，收敛 `user_layer/strategies_lua/` 与 `SpotPanicGuard::CANONICAL_MANAGED_STRATEGIES` 为 **11 套正交纯 Maker 策略**，并内嵌规范部署量化基线消除跨主机漂移。
  - 在宏观 4 态下叠加 3 分钟微波动路由 v2（`18/28 bps` + 60s 滞回）与 6 大微观形态实时识别（防御形态 0 延迟抢占），`Panic` / `Unsure` 执行严格 fail-closed 空池；新增 L2 盘口深度/点差/冲击/逆向 OBI 准入门与同轮洗盘（≥3 次翻转）/ 零共识否决门。
- **4 舱资金隔离（含 15% 对冲保险储备金）与双侧价格带风险平价定寸（PR #678、#685、#710、#786、#794、#821）**：
  - 默认开启 4 舱动态资金隔离并锁定 `15%` 独立对冲保险储备金（`BK_RISK_BULKHEAD_HEDGE_RESERVE_PCT=0.15`）与单舱 `15%` 回撤熔断。
  - 落地双侧价格带风险平价定寸（`<0.40: 0.85x`、`0.40–0.60: 0.45x`、`0.60–0.75: 0.60x`、`0.75–0.85: 0.50x`、`>0.85: 0.30x`）、完全集对冲单笔 `8%` 权益上限、`1/sqrt(N_eff)` 相关性仓位缩放及 Taker BUY L2 卖盘深度 `35%` 参与率封顶。
- **2H2G 高性能内核重构、链上自动 Redeem/Merge、数据源与 Node.js 22 LTS 安装器加固（PR #544、#553、#562–#567、#682–#683、#686、#696、#771–#772、#777、#812、#815–#816、#824）**：
  - 完成 2H2G 低配 VPS 高性能重构（热路径卸载、Intent 异步落盘、盘口合并、`engine.stats` ReadCache 与 40ms 撤单快通道）；Polymarket 新增原子批量/全撤单、1-of-1 Gnosis Safe 串行 Nonce 自动 Redeem/Merge、CLOB REST 游标分页对账与单 Feed 单 WS 客户端修复。
  - 补齐 `StoreApi` SQLite 全域持久化与 Binance 现货 WS 地理封锁回退；`scripts/install.sh` 强制检测并自动升级/重装 **Node.js 22 LTS**。
- **做市模式（Slow-MM）实盘控制面与西蒙斯全自动自愈闭环（PR #677、#679–#680、#684、#687、#703、#706–#709、#711–#715、#763、#785、#793）**：
  - 交付 Slow-MM 实盘控制面、`MarketMakingPage.vue` 工作台与 Phase 0 影子准入门；打通实盘滑点与无偏 5s Maker Markout 反向校准至实盘报价与 Stone 验真，消除 27d 回测前视偏差与 OOS 折叠泄露。
  - 生命周期门升级为 5m 分块自举并强制挖掘策略走 fail-closed Probation 与墓地防重开，冻结 ShadowEvolution 自动晋升；新增 7 天可证伪探针 GO/NO-GO 门禁脚本。
- **多交易所数据面与回测口径收口（PR #542–#543、#681、#689、#694、#717、#782）**：
  - 恢复 Kalshi / PredictFun / PolySimulator 5m 默认行情加载，修复 Polymarket 静默盘口被误丢弃与中断会话 JSONL 归档行边界完整性；回测改用基于权益解耦的最大回撤计算。

## [0.4.5] - 2026-12-05 {#v0.4.5}

0.4.4 → 0.4.5 聚焦 **度量与选拔层（PR #535）** 与 **西蒙斯（Simons）策略挖掘引擎 64 策略全兼容智能路由池（PR #530–#534）**：

- **P0 账本还账与严格现金闭合（PR #535）**：
  - 产出 12-02 红旗只读取证报告 `docs/audit-2026-12-02-red-flags.md`。
  - 全面移除 `fallback.rs` 与 `settlement.rs`（`force_close`）的 `fallback_binary_price` 伪判决路径，默认收敛为 `UnverifiedExpiryPolicy::Receivable` + `price_source = "unobserved"` 保守 `$0` 入账，由 `reconcile` 按真实资金流水回填。
  - live 现金闭合差额非零时一律 fail-closed 并告警（禁止静默抹平）；`JournalKind::Realign` 强制携带来源口径。
- **策略归因基建与相关性矩阵（PR #535）**：
  - 新增唯一 EV 真值源 `attribution::compute_strategy_ev`（拆分毛利、费用、可追溯滑点、结算 vs 盘中收益、净 EV/笔、经验 P99 单笔亏损与逐笔 `trades.id` 溯源）。
  - 新增滚动 ≥200 笔日收益相关性矩阵，相关系数 `r > 0.70` 标注 **伪分散**，并通过只读 IPC `strategy.attribution` 暴露查询。
- **体制分类器 `Unsure` 一等状态与战绩审计（PR #535）**：
  - `SpotPanicGuard` 输出体制置信度，低置信度进入 `Unsure` 执行 fail-closed（降敞口/只平不开）；新增 `regime_classifier_audit` 历史分笔回放统计判对率与误判代价。
- **统计晋升 / 退役自动门（PR #535）**：
  - 新增 `lifecycle_gate`：新策略默认 `probation`（0.25 仓位），基于 95% Bootstrap CI + 回撤惩罚自动晋升或退役归档，运营者覆盖严格只严不松（禁止绕过）。
- **西蒙斯策略挖掘引擎与 64 策略全兼容智能路由池（PR #530–#534）**：
  - 挖掘并签名 49 个样本外双正纯 Maker 策略（18 + 31），使 `SpotPanicGuard::managed_strategies()` 达到 **64 / 64 全兼容**（Normal 28 / Elevated 22 / Panic 19 全豁免），彻底清理 14 个负期望策略与 8 个不兼容智能路由策略。
  - 纯 `@almach` 结算优先默认风控（关闭持有到期强制止损/移动止盈误杀），到期前 `< 45s` 自动豁免 `bid_depth_vacuum` 误熔断。

## [0.4.4] - 2026-12-05 {#v0.4.4}

0.4.3 → 0.4.4 共合入 140 个 PR（256 个提交，含 #411–#514），六大升级主线：

- **风控一致性与 `$0.15` 绝对地板止损价（PR #509、#512、#513、#514）**：
  - 统一 `holds_to_settlement` 在模拟盘与实盘下的退出路径（单一真源 `ExitConfig::holder_view()`），修补多账户退出策略隔离等 6 项内核风控隐患。
  - 关闭持有到期策略百分比止损（`HOLDS_STOP_PCT = 0`），新增与 `ceiling_tp_price`（`$0.98`）对称的 `floor_stop_price`（默认 `$0.15`，`0` = 关闭），并接入 WebUI「生效风控 → 地板止损价」。
  - 通过 `EngineConfig.default_trading_windows` 下发账户级 00:00–04:00（UTC+8）默认交易黑名单，覆盖所有未显式覆盖的已有与新建账户。
  - 出厂启用完整退出梯并在 `exit_grace_sec` 内过滤盘口初始价差导致的瞬时误止损。
- **独立策略挖掘引擎与统一工具类插件 API（PR #497–#500、#503、#504）**：
  - 新增 `extensions/strategy_miner`（`blitzkrieg-strategy-miner`），提供 8 大行情机制种子库、确定性变异、合规 Lua 策略包生成与签名、Stone 权威 `+EV` 回测淘汰及内核 IPC 热重载闭环；详见 [西蒙斯 · 策略挖掘引擎与工具类插件](/strategy-miner)。
  - 在 `core/bk_contract/src/tool.rs` 新增 `ToolPlugin` / `ToolPluginRegistry` 契约，将 `extensions/strategy_miner` 与 `extensions/onchain_pull` 统一迁入 `extensions/` 并退役 `tools/`；WebUI 进化页新增策略挖掘控制台，插件页新增只读工具插件清单与实时健康探测。
- **影子引擎与影子进化引擎 2.0 + 行情体制自动路由（PR #480、#481、#486、#487、#489–#491、#504–#506）**：
  - 出厂默认开启影子进化 2.0（本机真实延迟飞行撮合、反事实轨迹、Bootstrap `+EV` 统计晋升铁门与金丝雀自动回滚）。
  - 新增现货恐慌熔断器与 `Calm / Choppy / Trending / Panic` 按账户自动路由，精简已证伪的负期望中段剥头皮策略。
- **插件化告警、微信 ClawBot 与双向 ChatOps（PR #452、#462–#469、#510）**：
  - 新增零 I/O `NotifyPlugin` 契约与零阻塞 `NotifyDispatcher`，重构 `notify_telegram`（`teloxide-core 0.13`），以微信 `notify_clawbot`（iLink Bot 扫码绑定）替代企业微信，支持统一双向 ChatOps 指令及 `/accounts`、`/switch` 多账户切换。
- **交易所 SDK 升级、内核热路径性能与 SRE 容灾（PR #451、#454、#456、#458–#461、#474、#478、#482、#485、#496、#511）**：
  - Polymarket 全面委托 `rs-clob-client-v2` SDK 并预留 Nex 引擎适配层；补齐 12/14 极速撤单与反接盘护栏、CLOB 空小数字符串对账容错与 `LTE=` 游标护栏。
  - 优化 `engine_on_data`、`KlineAggregator`、`cycle_pair_views` 与 `Core::tick` 热路径内存分配；落地开仓滑点守卫（`BK_MAX_SLIPPAGE_TOLERANCE=0.02`）、`MainLoopWatchdog` 看门狗、`BK_MAX_TICK_LAG_MS=500`、`BK_STARTUP_WARMUP_MS=15000` 及 `data/` 默认 `5120MB` 循环配额上限。
  - 升级脚本支持自举更新、`--rebuild-webui`、自动构建扩展二进制与低配 VPS 优化；新增一键导出脱敏交易分析文件。
- **WebUI 升级与全仓 Clippy 清零（PR #446–#453、#475–#477、#501–#503、#507、#508）**：
  - 统一 `.glass` 毛玻璃卡片、新增 3 卡式 `CreateStrategyDialog` 与 Microsoft Fluent 3D 图标规范（标准 UI 控件保持 `lucide-vue-next`）；WebUI 开启 `.gz` 预压缩与 `SseHub` 单共享广播；清零全 workspace Clippy 告警。

## [0.4.3] - 2026-12-01 {#v0.4.3}

0.4.2 → 0.4.3 的核心升级主线：

- **智能交易完整闭环（Smart Money Reverse-to-Strategy）**：
  - 落地 `extensions/onchain_pull/src/radar.rs`、`smart_money.scan` / `smart_money.analyze` 只读 IPC、网关 `/api/smart-money/scan` & `/api/smart-money/analyze`、前端 `SmartTradingPage.vue` 完整四步量化研究流（全网雷达扫榜 → 单地址行为指纹逆向 → Blueprint JSON 合成落盘 → 样本外 `mode=verify, slippageTicks=1` 回测验真）。
  - 全面迁移至 Polymarket Data API v2（`/v2/leaderboard`、`/v2/trades`、`data` 信封与 `snake_case` 字段），钱包成交拉取升级为 6 并发，并为网关配置 45s/30s IPC 读取超时预算。
- **蓝图策略 v2 与全仓迁移**：
  - 统一 `BlueprintSchema`（`blueprint.schema` IPC + `GET /api/blueprint/schema`）、`UnifiedTickView` 与原生 Rust `BlueprintStrategy`，将仓库内 20 个策略迁移为等效 v2 蓝图，以 `late_favorite` 作为默认新手模板，并修复画布预载拒绝 v2 文档的问题。
- **核心稳定性与资金口径修复**：
  - **账户权益 SSOT 全链路修复**：内核 `AccountView.equity`（现金 + 在途持仓市值）经网关与 `stores/panel.ts` 原样透传至总览/行情页，消除账户权益渲染为「—」的问题。
  - **多交易所跨周期行情修复**：修复 `engine/evaluate.rs` 跨周期换轮清理误用轮次结束时间导致 `polymarket` 1h/daily 到达时清空 `kalshi`、`polysimulator` 等非 `polymarket` 活跃行情的缺陷。
  - **策略启动权威与回测隔离**：`EventBacktester::new` 彻底剥离所有生产写盘路径；`system.reset_trading` 与 SQLite 策略表同步并刷新启动镜像，WebUI 显式标识未运行策略。
- **WebUI 组件系统化与移动端体验修复**：
  - 统一 `Button`、`Input`、`Select`、`SegmentedControl`、`FormField` 高度阶梯（`h-8 / h-9 / h-10`），保留经典大圆角胶囊导航。
  - 修复策略页 `CardHeader` 移动端标题挤压与工具栏溢出、重构行情页倒计时卡片桌面/移动端对称布局、修复设置页 Token 卡片宽度与移动端排版、移除表单弹窗灰色遮罩误触关闭。

### 0.4.3 收口增量（11-27 → 11-30 · 218 提交 / 119 个合并 PR：#283–#379）

- **HFT 延迟与执行热路径**（#363、#367、#372、#373、#377、#378、#379）：
  - 下单出口改为场地事件驱动零丢唤醒、即时 polysim 成交、WS 全链路 `TCP_NODELAY`、非阻塞日志（#363、#373）；Phase 2 HFT 内核与 taker 滑点容忍、拒单历史隐藏、live 账户重置一次性并线（#364、#365、#366 经 #367）。
  - 全四所执行器解耦后台对账、消除 429 阻塞 sleep、WS 强制 `TCP_NODELAY`、Lua 缓冲复用，并接入 7 项 HFT CI 硬门禁（#377）；审计与 near-miss 落盘全异步化、撤单队列零锁原子短路径（#378）；polysimulator 1-tick taker 滑点测试期望对齐并补三条护栏（#372）。
  - CI 重构为三层架构并接入 HFT 热路径门禁、修复 clippy 警告（#379）。
- **风控纪律**（#289、#308、#310、#312、#315、#318、#346、#351、#352、#354、#366、#369、#370）：
  - 风控写入强制 `accountId`，非 default 账户定寸回放，日志/重置故障 fail-closed（#271、#272、#277；PR #289）。
  - 账户级与单策略「交易时段门」+ DST 时区路由（#308、#310）。
  - 日亏基线在重置/解冻/重启时按当前总权益重锚，`roll_daily_budget` 计入在途持仓成本（#312、#318），恢复日亏重启上限完整性（#351）。
  - `WouldCross` 盘口踏空拒单豁免连续拒单冻结、消除幽灵冻结，新增 `risk.auditHalt` 分桶（#315、#346）。
  - `venue_fee_usd` 全链路贯通、`BK_TAKER_FEE_RATE` 覆盖、live 费用模型赤字重锚（#352）；解冻保留审计锚点、暴露正剩余遥测（#347、#348 经 #354）。
  - live 账户可重置回初始状态；重置后按 `fold_venue_free` 重锚场地余额与 opened equity，期初权益计入未平仓成本（#366、#369、#370）。
- **结算与出场**（#291、#294、#311、#313、#316、#317、#321、#333、#336、#362、#371）：
  - 到期兜底恢复直接现金入账（#294）；兜底等待从 60s 缩短至 20s（#333）；`settlement_key` 纳入 `account_id`，防跨账户同毫秒碰撞（#291）。
  - 新增 0.98 价格天花板止盈（#316）；保护性止损扫 bid 深度、尾盘策略 `confirm_ms` 归零（#336）；`holds_to_settlement` 策略豁免 scanner `min_time_left_sec` TimeExit（#313）。
  - WebUI 同步 `ExitConfig` 全部 35 项退出配置，支持热读写与持久化（#317）。
  - 尾盘 `thesis_death_exit` 增加确认延迟并加速 active fill sweep（#362）；`bk.spot` 现货透传与 3s 防抖（#321）。
- **策略参数与尾盘逻辑**（#305、#307、#309、#334、#338、#371）：
  - late_favorite / fresh_breakout / twap_sniper 统一 -35% 宽止损（500ms 防抖），consensus_favorite 对齐同口径（0ms 确认）（#334、#338）。
  - 尾盘策略恢复持有到结算并收紧入场价格带（#371）；`fresh_breakout` 窗口收紧至 45–60s 并要求 4s 突破确认驻留（#305）。
  - 尾盘策略补 thesis-death 出场、方向性现货缓冲与更紧价格上限（#307）；亚洲时段 4 个 favorite/breakout 策略默认参数调优（#309）。
- **跨所套利**（#295、#299、#301、#302、#303）：
  - `cross_venue_arb` 端到端 boot replay、多族配对与准入修复（#295）；套利配置作用域、共享 token 槽位、journal 同步、按账户定寸（#299）。
  - 新增独立套利工作台、公共轮次时长锁定与重置清理（#301）；移除策略页冗余的单腿/套利子菜单（#302）；arb 阈值对齐并补 arb 文档（#303）。
- **账本、审计与持久化真相**（#286、#287、#288、#300、#319、#320、#324、#337、#341）：
  - journal / order log / applied-fill log 走 fail-closed 持久化门（#277 系，PR #300）；`reset_trading` 在策略撤销时 fail-closed（#286）。
  - DRY/ReadOnly 期初本金优先读账本 `seeded_total`（#320）；多账户记账审计盲区、fallback 对账 SQLite 持久化（#319）；已对账未核实总额对齐、账本缺失 fail-closed（#329、#332 经 #337）。
  - 非 default 账户策略不再经 strategy-state 污染，重启时清理空策略账户僵尸 scope（#324）。
  - 模拟场地跳过 `trade_ledger_identity` 费用漂移判定，仅显示紧急横幅（#341）。
- **智能交易与蓝图运行时**（#287、#288、#293、#303、#326）：
  - 原生 Rust blueprint runtime 接线，`budget_ratio` / `action_sell` 生效，缺失 tick 字段不再伪造（#274–#276 经 #287；#303）。
  - WebUI 停止伪造未知值、权益曲线基准隔离（#278、#282 经 #288）；智能交易预载已保存策略后跳转 blueprint canvas（#293）。
  - Smart Money 适配 15m 轮次尾盘分类阈值、并入成交量榜并自动翻页补齐样本（#326）。
- **行情、venue 与订单**（#304、#306、#323、#358、#359、#360、#361）：
  - WS 更新保留 venue `min_order_size` 并拦低于最小份额的申报（#306）；polysimulator 接受 trades 行的 `maker_orders` 对象映射（#304）。
  - 现货/盘口新鲜度门、Taker FAK 与深度前置、429 退避、回执手续费通道及持久化告警（#323）。
  - venue 拒单回滚 placed 计数、回传订单时间戳/原因、`filled-before-cancel` 竞态防护（#358）。
  - Chainlink RTDS 主题改为不过滤订阅、本地按配置资产过滤（#359）；CLI 默认静音逐 tick 策略决策日志（#360）；fingerprint low-bit salt 测试改为确定性 KAT（#361）。
- **升级与打包**（#283、#327、#330、#335、#368）：
  - 升级按包同步官方 Lua 策略目录并保留用户自建蓝图策略（#327）；`--full` 全量重编译、`--full` scope 正交化与 `--clean` 增量构建（#330、#335）。
  - NonBlockingStderr 启动死锁修复、升级产物补 commit/build date 戳（#368）；嵌套 workspace lock 刷新并加漂移守卫（#283）。
- **配置与门禁**（#290、#314、#331、#345、#353、#355、#356、#357）：
  - `BK_SEED_BALANCE` 模拟金额可配、默认 1000（#331）；启动器清除 `SupervisorConfig` 隐藏默认参数，内核完全遵循配置（#314）。
  - 新增语句级 store/SQL 棘轮、`gate.yml` fmt+test、Rust-TS schema 漂移检查（#279–#281 经 #290）；`INTERFACES.md` 补 4 个 IPC 方法（#353）；CI 红灯修复链 F1–F15（#345、#355、#356、#357）。
- **WebUI 与文档**（#292、#298、#301、#317、#322、#325、#340）：
  - 倒计时卡场地名直接用 `identityVenue`、状态置于不换行的 age 之前（#325、#292）；倒计时轮次链接、Kalshi 15m 标签锁定与 5m 时间窗缩放（#298）。
  - 前端手续费硬编码归零、空行情提示条件写反、策略注册现货补喂与均持仓分母修正（#322）。
  - VitePress 站 Apple Pro × Fintech 视觉重构、Bento 栅格、CopyCodeBlock、`/community` 与截图更新（#340）。

### 0.4.3 延迟与带宽收口（11-30 → 12-01 · PR #380、#390–#399、#397、#402–#409）

- **Venue 交易/查询双通道**（#390）：下单与撤单走独立任务，对账或结算查询不再堵住交易；成交、挂单生效与撤单回报单独分发，不必排在未完成的下单后面。请求次数与流量不变。
- **维护循环按截止时间唤醒**（#391）：有挂单、持仓、未处理成交或正在执行的吃单腿时，仍按 10ms 节奏维护；空闲时最多睡 250ms 等到下一个截止点，空闲维护从每秒约 100 次降到 6 次以内。代价：空闲状态下从面板手动下的单，或没有行情时进来的成交，最多多等 250ms 才会被处理。
- **本机时钟签名与新轮预热**（#392）：下单和撤单改用本机时钟签名，每单从两次往返减到一次。启动时测量一次本机与交易所的时钟偏差，之后借用盘口轮询本身带回的时间戳持续校准，不额外发请求；偏差超过 2 秒则自动退回服务器时间并记一条日志。新一轮 token 出现时，在后台提前查询 `tick_size` 与 `neg_risk`，本轮第一单不必再串行等待这两次查询。
- **异步落盘告警与崩溃窗口**（#393）：开启后台落盘后，持仓连续两次以上写入失败也会发出风控告警（与同步路径一致）；并写明崩溃窗口与恢复方式，见 [异步落盘与崩溃窗口](/perf/async-persistence)。
- **意图审计后台写入与日志丢行计数**（#394）：每条 intent 的审计日志与日志文件轮转改由后台写入，顺序不变；日志队列满时不再悄悄丢行，会累计丢弃数量并在后续日志中写出。
- **热路径分配收敛**（#395）：盘口相关路径改成按 token 直接查订单，不再全表扫描；每帧 Chainlink 数据只解析一次 JSON；准入检查不再为每笔订单复制一遍账户 ID。
- **意图账本预编译语句缓存**（#396）：intent 账本 SQLite 语句改用 `hashlink` 预编译缓存，claim 路径不再重复编译 SQL，语义不变。
- **Chainlink RTDS 僵尸流修复**（#397）：传输层 PONG 续命不再把已经没有价格 tick 的订阅当成活的；无价格 tick 超过 20 秒强制重连。
- **盘口 gzip 与线上字节计数**（#398，#389 P0+P1）：盘口 `POST /books` 开启 gzip；并加上真实字节计数（本身不耗额外流量）。实测单次响应从约 40 KB 降到约 7 KB（约 82%）。按 300ms 轮询估算，日流量从约 6 GB 降到约 0.6–1.2 GB（估算，上线后以计数为准）。
- **自适应盘口轮询与审计折叠**（#399，#389 P3+P5）：按离回合结束的时间、是否有挂单和持仓自动调快或调慢轮询，在高频与流量之间折中；叠加 gzip 后日流量估算约 0.4–0.7 GB。未采用 WebSocket 全量行情（注释中的量级约为每天 33–40 GB）。相同决策被重复拒绝时，审计日志折叠为一条并记下重复次数。
- **PolySimulator 拒单与行情滞后**（#380）：默认 Taker 滑点改为 3 ticks，空闲对账降频以避免 429 争抢，行情轮询锚定起点，并保持 RTDS 心跳。
- **Chainlink 公共源双源兜底**（#402）：保留 PolyBolt 主通道并增加建连/鉴权失败自动降级，将已退役的公共 RTDS 替换为免凭证 Binance + Coinbase 现货 60s TWAP 双源兜底。
- **尾盘策略价格带与价差过滤收口**（#403、#407、#409）：`late_favorite`、`consensus_favorite`、`fresh_breakout`、`twap_sniper` 统一默认价格带为 `0.85–0.96`，补齐 `max_spread`（默认 `0.02`）十进制价差过滤并修复 `dec_parse` 调用，`consensus_favorite` 共识门槛调优为 2。
- **引擎计数按账户分桶展示**（#406）：`CoreStats.by_account` 按账户拆分信号与拒单统计，WebUI 总览页按当前选中账户筛选展示。
- **文档站顶栏精简**（#405）：VitePress 顶栏收口为开始、文档、社群三个直链。

## 更早的版本

下列版本的逐条记录见仓库根目录 `CHANGELOG.md`。其中 0.4.2 另有一份面向读者的 [发布说明](/release-notes-v0.4.2)。

- **0.4.2**（2026-11-08）
- **0.4.1**（2026-10-25）
- **0.4.0**（2026-10-12）
- **0.3.0**（2026-09-29）
- **0.2.1**（2026-09-25）
- **0.2.0**（2026-09-17）
