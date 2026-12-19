# Changelog

All notable changes to BlitzkriegBot are documented here.
Format: [Keep a Changelog](https://keepachangelog.com); versioning: semver.

## [Unreleased]

## [0.4.6] - 2026-12-19

0.4.5 → 0.4.6 共合入 **255 个 PR（722 个提交，PR #541–#824）**，六大核心升级主线：

- **智能合成对冲止损、洗盘棘轮 / 逆共识护盾与重仓分级止损（PR #546–#548、#690–#692、#698、#721、#764、#769、#775–#776、#790、#807、#814、#817、#822–#823）**：默认启用智能合成对冲止损（`hedge_exit_enabled = true`），保护性退出时对比直接卖出与买入对侧合成 `$1.00` 结算并自动链上 Merge 释放保证金（含 PAIR UI），新增对侧冲击上限（`5c`）、合并成本硬顶（`$1.38`）与 0% 费率 Maker 逃生通道；关闭默认 `+5%` Taker 保本锁改由 0% 费率盈利对冲 Maker 守护（`+75%` 直触 / `+35%` 回落 `10pp` 步进）；`holder_stop_pct` 校准为 `80%`（配 `exit_grace_sec = 15`、`stop_max_spread = 0.05` 与持续穿价/灾难性旁路 `stop_require_spot_flip = true`）；默认上线洗盘止损棘轮（`BK_WHIPSAW_EXIT_MODE=stop_wide`，50%/30%）、跨资产逆共识止损护盾（`BK_COUNTER_CONSENSUS_EXIT_MODE=stop_strict`，25%）与尺度不变重仓分级止损 S4c（`BK_HEAVY_POS_STOP_MODE=on`，1.5x–2.2x 封顶 50%、≥2.2x 封顶 35%）。
- **11 套 `l2-delay` 验真正交 Maker、6 大微观形态与微波动路由 v2（PR #699–#701、#779–#781、#785、#789、#796、#798、#800、#802、#805、#809、#818–#820）**：淘汰 20 套实证负期望策略，收敛 `user_layer/strategies_lua/` 与 `SpotPanicGuard::CANONICAL_MANAGED_STRATEGIES` 为 **11 套正交纯 Maker 策略** 并内嵌规范部署量化基线消除跨主机漂移；在宏观 4 态下叠加 3 分钟微波动路由 v2（`18/28 bps` + 60s 滞回）与 6 大微观形态实时识别（防御形态 0 延迟抢占），`Panic` / `Unsure` 执行严格 fail-closed 空池；新增 L2 盘口深度/点差/冲击/逆向 OBI 准入门与同轮洗盘（≥3 次翻转）/ 零共识否决门。
- **4 舱资金隔离（含 15% 对冲保险储备金）与双侧价格带风险平价定寸（PR #678、#685、#710、#786、#794、#821）**：默认开启 4 舱动态资金隔离并锁定 `15%` 独立对冲保险储备金（`BK_RISK_BULKHEAD_HEDGE_RESERVE_PCT=0.15`）与单舱 `15%` 回撤熔断；落地双侧价格带风险平价定寸（`<0.40: 0.85x`、`0.40–0.60: 0.45x`、`0.60–0.75: 0.60x`、`0.75–0.85: 0.50x`、`>0.85: 0.30x`）、完全集对冲单笔 `8%` 权益上限、`1/sqrt(N_eff)` 相关性仓位缩放及 Taker BUY L2 卖盘深度 `35%` 参与率封顶。
- **2H2G 高性能内核重构、链上自动 Redeem/Merge、数据源与 Node.js 22 LTS 安装器加固（PR #544、#553、#562–#567、#682–#683、#686、#696、#771–#772、#777、#812、#815–#816、#824）**：完成 2H2G 低配 VPS 高性能重构（热路径卸载、Intent 异步落盘、盘口合并、`engine.stats` ReadCache 与 40ms 撤单快通道）；Polymarket 新增原子批量/全撤单、1-of-1 Gnosis Safe 串行 Nonce 自动 Redeem/Merge、CLOB REST 游标分页对账与单 Feed 单 WS 客户端修复；补齐 `StoreApi` SQLite 全域持久化与 Binance 现货 WS 地理封锁回退；`scripts/install.sh` 强制检测并自动升级/重装 **Node.js 22 LTS**。
- **做市模式（Slow-MM）实盘控制面与西蒙斯全自动自愈闭环（PR #677、#679–#680、#684、#687、#703、#706–#709、#711–#715、#763、#785、#793）**：交付 Slow-MM 实盘控制面、`MarketMakingPage.vue` 工作台与 Phase 0 影子准入门；打通实盘滑点与无偏 5s Maker Markout 反向校准至实盘报价与 Stone 验真，消除 27d 回测前视偏差与 OOS 折叠泄露；生命周期门升级为 5m 分块自举并强制挖掘策略走 fail-closed Probation 与墓地防重开，冻结 ShadowEvolution 自动晋升；新增 7 天可证伪探针 GO/NO-GO 门禁脚本。
- **多交易所数据面与回测口径收口（PR #542–#543、#681、#689、#694、#717、#782）**：恢复 Kalshi / PredictFun / PolySimulator 5m 默认行情加载，修复 Polymarket 静默盘口被误丢弃与中断会话 JSONL 归档行边界完整性；回测改用基于权益解耦的最大回撤计算。

## [0.4.5] - 2026-12-05

0.4.4 → 0.4.5 聚焦 **度量与选拔层（PR #535）** 与 **西蒙斯（Simons）策略挖掘引擎 64 策略全兼容智能路由池（PR #530–#534）**：

- **P0 账本还账与严格现金闭合（PR #535）**：产出 12-02 红旗只读取证报告 `docs/audit-2026-12-02-red-flags.md`；移除 `fallback.rs` 与 `settlement.rs` 的 `fallback_binary_price` 伪判决路径，默认收敛为 `UnverifiedExpiryPolicy::Receivable` + `price_source = "unobserved"` 保守 `$0` 入账并由 `reconcile` 按场内真实流水回填；live 现金闭合差额非零时 fail-closed 并告警；`JournalKind::Realign` 强制携带显式来源口径。
- **策略归因基建与相关性矩阵（PR #535）**：新增唯一 EV 真值源 `attribution::compute_strategy_ev`（成交/费用/可追溯滑点/结算/净 EV/P99 单笔亏损/逐笔 `trades.id` 溯源）与滚动 ≥200 笔日收益相关性矩阵（`r > 0.70` 标注“伪分散”），暴露只读 IPC `strategy.attribution`。
- **体制分类器 `Unsure` 一等状态与战绩审计（PR #535）**：`SpotPanicGuard` 低置信度进入 `Unsure` 执行 fail-closed（降敞口/只平不开）；新增 `regime_classifier_audit` 历史分笔回放统计判对率与误判代价。
- **统计晋升 / 退役自动门（PR #535）**：新增 `lifecycle_gate`，新策略默认 `probation`（0.25 仓位），基于 95% Bootstrap CI + 回撤惩罚自动晋升或退役归档，运营者覆盖严格只严不松（禁止绕过）。
- **西蒙斯策略挖掘引擎与 64 策略全兼容智能路由池（PR #530–#534）**：新增 49 个样本外双正纯 Maker 策略使智能路由池达 **64 / 64 全兼容**（Normal 28 / Elevated 22 / Panic 19 全豁免），彻底清理 14 个负期望策略与 8 个不兼容旧策略；采用纯 `@almach` 结算优先默认风控与到期前 `< 45s` `bid_depth_vacuum` 豁免。

## [0.4.4] - 2026-12-05

0.4.3 → 0.4.4 共合入 140 个 PR（256 个提交，含 #411–#514），六大升级主线：

### Added

- **风控一致性与绝对地板止损价（PR #509、#512、#513、#514）**：
  - **持有到期策略改用绝对地板止损价（默认 `$0.15`）**：关闭 `holds_to_settlement` 策略的百分比止损（`HOLDS_STOP_PCT` 默认 `0`），新增与 `ceiling_tp_price`（`$0.98`）完全对称的 `ExitConfig.floor_stop_price`（默认 `$0.15`，`0` = 关闭），在高低价入场单上保持一致的尾部底线保护，贯通环境变量、SQLite、IPC（`risk.setExit`）与 WebUI「生效风控 → 地板止损价」控件。
  - **账户级全局风控时段默认黑名单（00:00–04:00 UTC+8）**：通过 `EngineConfig.default_trading_windows` 下发账户级默认拒绝时段（`AccountTradingWindows.account`），已有账户与运行期动态新建账户在未显式覆盖时自动继承，并可在面板按账户独立调整。
  - **默认完整退出梯与开仓宽限期**：出厂启用完整退出梯（`simple_exit_enabled = false`、`trailing_enabled = true`、`ratchet_enabled = true`、`strategy_exit_maker_first = true`），并在 `exit_grace_sec` 内屏蔽仅由初始买卖价差触发的瞬时止损（保留真实下跌保护）。
- **独立策略挖掘引擎与统一工具类插件 API（PR #497–#500、#503、#504）**：
  - 新增独立策略挖掘引擎 `extensions/strategy_miner`（`blitzkrieg-strategy-miner`），实现 8 大行情机制种子库、确定性基因组变异、合规 Lua 策略包生成与 SHA-256 签名、Stone 权威 `+EV` 回测淘汰及与影子进化 / 智能交易的 IPC 热重载闭环（#498）。
  - 在 `core/bk_contract/src/tool.rs` 新增无 I/O 叶子契约 `ToolPlugin` / `ToolPluginRegistry` 与 `ExtensionType::Tool`，将 `extensions/strategy_miner` 与 `extensions/onchain_pull` 统一迁入 `extensions/` 并退役 `tools/`；网关新增 `/api/strategy-miner/{status,run,stop}` 与只读 `GET /api/tool-plugins`，WebUI 进化页新增策略挖掘控制台、插件页新增工具插件注册表与实时健康探测（#499、#504）。
- **影子引擎与影子进化引擎 2.0 + 行情体制自动路由（PR #480、#481、#486、#487、#489–#491、#504–#506）**：
  - 影子引擎与影子进化引擎 2.0 出厂默认开启，引入本机真实延迟飞行撮合、全息盘口微观结构记录、多延迟反事实轨迹、配对 Bootstrap `+EV` 统计晋升铁门与金丝雀自动回滚。
  - 新增现货恐慌熔断器与 `Calm / Choppy / Trending / Panic` 四态按账户自动路由（经 `StoreApi` 持久化，仅豁免 `cross_venue_arb`），精简已证伪的负期望中段剥头皮策略。
- **插件化告警、微信 ClawBot 与双向 ChatOps（PR #452、#462–#469、#510）**：
  - 新增零 I/O `NotifyPlugin` 契约与容量 256 的零阻塞 `NotifyDispatcher`，支持 `extensions/notify_telegram`（基于 `teloxide-core 0.13` 重构）与微信 `extensions/notify_clawbot`（iLink Bot 扫码绑定，替代企业微信），内置 5 分钟防轰炸冷却与设置页热配置/测试推送。
  - 新增全通知插件通用的双向 ChatOps 指令路由、定时汇总及 `/accounts`、`/switch` 多账户切换命令。
- **交易所 SDK 升级与 12/14 撮合反接盘架构（PR #454、#456、#458、#485）**：
  - Polymarket 核心协议与 WS 全面委托 `rs-clob-client-v2` SDK，预留 Nex 引擎适配层与切量仅平仓保护；补齐 Kalshi / Predict.fun 官方 SDK 最佳实践与 12/14 极速撤单/毒流风控/epoch 重置护栏。
- **SRE 容灾、低配 VPS 适配与数据配额（PR #451、#459、#460、#464、#482）**：
  - 新增 `place_gated` 开仓滑点守卫（`BK_MAX_SLIPPAGE_TOLERANCE=0.02`，不拦截止损/平仓）、Live 余额漂移仅告警不冻结、主循环看门狗 `MainLoopWatchdog`、`BK_MAX_TICK_LAG_MS=500`、`BK_STARTUP_WARMUP_MS=15000` 及 `data/` 目录默认 `5120MB` 循环配额上限。
  - 新增一键导出脱敏交易分析文件；升级脚本支持自举更新、`--rebuild-webui`、自动构建扩展二进制及 Linux VPS 低内存构建优化。
- **WebUI 交互与视觉升级（PR #446–#453、#475–#477、#501–#503）**：
  - 统一全站卡片为半透明 `.glass` 毛玻璃样式，新增 3 卡式 `CreateStrategyDialog` 与 Microsoft Fluent 3D 图标规范（标准 UI 控件保持 `lucide-vue-next`）；WebUI 开启 `.gz` 预压缩、`SseHub` 单共享轮询广播与 SQLite 分页读异步卸载。

### Fixed & Performance

- **模拟盘与实盘风控/出场绝对一致（PR #513、#514）**：统一 `holds_to_settlement` 在 dry 与 live 下的退出路径（单一真源 `ExitConfig::holder_view()`），修复多账户退出策略隔离、模拟盘 `risk_admission` 旁路、日亏与熔断边界等 6 项内核风控缺陷。
- **内核热路径零分配优化（PR #511）**：复用 `engine_on_data` 盘口 `Vec` 缓冲、`KlineAggregator` 按 symbol 分组消除每 tick `String` 分配、`cycle_pair_views` 空表短路与 `Core::tick` K 线预览 1s 节流前置。
- **实盘对账、到期撤单与音频/UI 修复（PR #461、#473、#474、#476、#478、#493、#495、#496）**：修复 Polymarket CLOB 空小数字符串对账误冻结并增加 `"LTE="` 终止游标护栏；修复实盘到期扫描撤单保证金锁定期、`thesis_death_exit` 插针保护、FAK 无对手盘误冻结、音频播报爆音及 `workspace` 全部 Clippy 告警清零（#507、#508）。

## [0.4.3] - 2026-12-01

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

### 0.4.3 延迟与带宽收口（11-30 → 12-01 · PR #380、#390–#399、#397）

- **Venue 交易/查询双通道**（#390）：下单与撤单走独立任务，对账或结算查询不再堵住交易；成交、挂单生效与撤单回报单独分发，不必排在未完成的下单后面。请求次数与流量不变。
- **维护循环按截止时间唤醒**（#391）：有挂单、持仓、未处理成交或正在执行的吃单腿时，仍按 10ms 节奏维护；空闲时最多睡 250ms 等到下一个截止点，空闲维护从每秒约 100 次降到 6 次以内。代价：空闲状态下从面板手动下的单，或没有行情时进来的成交，最多多等 250ms 才会被处理。
- **本机时钟签名与新轮预热**（#392）：下单和撤单改用本机时钟签名，每单从两次往返减到一次。启动时测量一次本机与交易所的时钟偏差，之后借用盘口轮询本身带回的时间戳持续校准，不额外发请求；偏差超过 2 秒则自动退回服务器时间并记一条日志。新一轮 token 出现时，在后台提前查询 `tick_size` 与 `neg_risk`，本轮第一单不必再串行等待这两次查询。
- **异步落盘告警与崩溃窗口**（#393）：开启后台落盘后，持仓连续两次以上写入失败也会发出风控告警（与同步路径一致）；并写明崩溃窗口与恢复方式，见 [异步落盘与崩溃窗口](docs/perf/async-persistence.md)。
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

## [0.4.2] - 2026-11-08

> **延迟发布说明（2026-11-13 重打 tag）**：首版 `v0.4.2` tag（`32ab6dde` →
> `1fd2ec6a`，2026-11-09）在发布前撤回 —— lua_momentum 多周期适配暴露
> 后遗症，需 debug 收口后重发（#1047 发布门禁）。收口链：
> #1169 classify threshold 单位 bug（分数比分数，0.04% 噪声不再武装）、
> #1167 网格生命周期契约统一（#1165）+ stats_views 未启用策略零输出与
> WARN 限频（#1164）、#1171 策略实例绑交易族（#1170）、#1172 panel-check
> PTY 补全/回呼断言改 settle 帧轮询（#1168）。
> 相对首版 tag 的增量共 92 个提交（`1fd2ec6a..3856e5d6`）：除上述收口链
> 外，还含 #1030–#1161（账本现金真相续作、lua_momentum 多周期兼容与
> 止损/入场窗、轮次周期账户级化与轮切立即生效、webUI 启动骨架/冻结真相/
> 移动端适配）、**late_favorite** 新策略（#1174，Polymarket BTC 近结算
> 45–120s 吃单持有到结算，决策窗 97.72% WR / 6.74 PF，holdout 预注册
> 报告随 docs 交付）与 docs 站公告/导航更新（#1173/#1175/#1177）。
> 版本号不变（workspace `0.4.2`），CHANGELOG 主体为 11-08 定稿内容。

0.4.1 → 0.4.2 的 ~100 条提交，六大主线：**微内核化与契约冻结**（0.4.2 epic
收官）、**双账本绝对独立**、**风控现金真相**、**策略出场栈一代目**
（thesis_death + maker-first + 时间加权带）、**config 单源 .env**、
**回测坐标系制度**。

### Added

- **微内核化（#839 epic）**：契约冻结 commit `e7f8bbd2` —— canonical 契约
  crate `blitzkrieg-bk-contract`（leaf，依赖白名单 serde/serde_json/
  rust_decimal）承载全部 market contract（PR1 #952）；replay 家址归
  data_model、schema 所有权裁决、22 族 wire golden 锁定 118 项 JSON-RPC
  形状（冻结波 #997）；core 停链 concrete plugins，组合根外移 launcher
  （#841/#958）；统一 capability model——strategy_api / lua_manifest /
  core 同常量同枚举（#843）；依赖方向守卫 + lane-planned CI（#844）。
  此后契约 diff 需 `[CONTRACT-BREAKING]` 标题 + 下游全适配。
- **双账本绝对独立（#941）**：live/dry journal 拆双文件，冻结跟随账本
  模式；per-mode 持仓快照与策略状态默认路径（#953）；dry→live 零继承
  （A/B/E 测试钉死）；#942 id 重发修复。
- **策略出场栈**：`thesis_death_exit` 落内核 + Lua 标准库
  `bk.thesis_death_default`（逻辑死亡当 tick 无条件平仓，#961/#992）；
  LEGACY 14 包收敛——6 接入 8 有理由豁免（#994）；#1003 误杀按包关闭：
  spread_arb / single_leg_pair 形态 B 声明撤销——A/B 实测 death 臂
  净利不劣于基线的验收锚被证伪（spread_arb 误杀 40.45%、
  single_leg_pair 50.84%），manifest 去 thesis_death_* tunables + 版本
  +1 重签 + gate EXEMPT 书面理由，非全局删钩子，新包仍须声明；
  豁免出口落 `docs/thesis_death.md` §0，报告
  THESIS-DEATH-MISFIRE-1003.md（#1009）；#1021 lua_momentum 同形撤销
  （操作员裁决 2026-11-08：thesis_death 声明制启用、非默认）——premise
  flip 盘口抖动秒级触发 + 12%→6% 反转带一个 tick 误杀（实测 ~20% WR
  窗口 vs 72.2% 基线），0.5.1 摘 bk_thesis_death + thesis_death_*
  tunables 重签，gate 加实测理由豁免 + declares() 注释感知（doc 提及
  opt-in 字面量不再计为声明）；同日操作员裁决 **.env 文件=cockpit 域
  唯一真值**（内存降级只读缓存、risk.limits 查询时读文件、boot 文件
  派生、2s watcher 手改热跟随、defaults 写键归一化+幽灵键自愈）；exit wire 加
  `price` 字段——策略报价 maker-TP（profit-side 门 + PnL 守门
  #939/#946/#957）；出场升级钟 250ms maker→taker + 同期出场优先于入场
  （#963）；lua_momentum 0.4.0 时间加权止盈带 + 0.2.1 退出族 + 0.3.0
  双腿&0.15 地板——时间加权移动止盈止损把策略做活，出场工程直接生效；
  coin_flip 出场对照实验 16 点网格全负（#962/#964 框架如实给出负结果，
  证伪的是该具体实验而非出场哲学）。
- **回测坐标系制度**：mine 档钉 0 tick 滑点 + 报告头标注坐标系（#879）；
  `--backtest-knob` 按 tunable 声明类型解析、支持 string（#916）；
  l2-delay 命名预设（真实 L2+150ms 延迟回放，#862）；A/B 出场对照实验
  框架 `ab-exit-964.mjs`（三臂预声明 + 双跑 sha256 确定性 + arm-starved
  结构化归因，#964/#996）；真实语料 A/B 首跑归档——A 臂锁价语料
  结构性饥饿、B/C 净值差确认 #962 归因，23 窗×3 臂×双跑字节级一致
  （#1001）；报告数字可追溯——arm-starved 锁价统计改语料实算、空跑
  确定性判 UNJUDGEABLE 不再充数 PASS（#1008）；cost-adjusted-edge
  `--dig` 候选池（挖掘宽、采用严，#892）。
- **现金真相**：fallback 平仓 `source=fallback` 标注 + 未核实敞口报表
  与已实现 PnL 分列（#987/#988）；reconcile 真价回填改三态
  `source=reconciled`——venue 真价进 reconcile 报告而不冒充平仓价，
  未核实敞口 IPC 查询（#1000）；风控只跟随账户——删除全局限额段
  （#983）；single-market verdict fallback（#956/#960/#985）；
  拒单理由落 orders 行（#930）。
- **config 单源**：risk/exit 归一化 .env（BK_RISK_*/BK_EXIT_*，TOML 层
  断链，#967/#968）；设置持久化 env-only 模型 + 一次性迁移脚本
  （#965/#990/#993）；三 factory tomls 退役（#920）；重启不再全面冻结
  （#928）；风控状态持久化（#861）。
- **多账户**：account.strategies.set 解锁未注册策略 + 策略包 reload RPC
  （#975/#978）；默认开关持久化闸换轴（#926）；冻结按账户可见——红色
  横幅+解锁卡+倒计时暂停（#943）；持仓页撤单恒空转修复（#981/#985）。
- **新策略包**：maker_pair 双腿齐挂或全弃（#871）；postonly_pair
  pairing LOOP（#948）；whale_follow taker 包（#851）；
  smart_money_reverse 证据门反向包+逐位证伪回放（#846）；
  pair_discount_arb v1.3 under-ask（#850）。
- **polysim 写实**：确认窗延迟成交 + maker/taker 角色判定 + 官方 taker
  费率入账（#876）；账本播种并入持仓计价对齐网站权益（#877）；CASH
  通道播种（#909）；平台流动性激励 REWARD 归账（#910）。
- **运营工具**：PolyBolt TWAP/WS 落盘录制器（#860）；官方 TWAP 结算
  真值重建（#859）；corpus label→token 修复工具进仓（#890/#891）；
  证据窗观察簿+周报归账（#854/#947）；poll lag 记录（#888）。
- **品牌与 UI**：启动横幅 OME=Song / backtest=Stone / UI=PonyYiDan
  （#971）；webUI 移动端+i18n 适配（#936/#973）+ 移动端溢出修复
  （#977）；webUI/TUI parity wave 1（#836）；TradingOS 重定位文档
  （#951）。
- **门禁**：文件体积棘轮扩 ui/ 与 webui（#826/#833）；72h dry-run 限额
  +扣费证据门（#869）；live tick 默认 10ms、回放默认 0ms（#887）；
  E24 止损门两刀——先 lab_only 豁免 + 止损语义诚实命名（#1006），
  后按运营裁定改「已声明止损」三档 none/declared/lab_only，
  declared 档仅放行整 RHS 是 dec_param(声明 knob) 的绑定、硬编码
  止损算式任何档位都红（#1007）；corpus verify 抽样去随机化——
  种子随机改确定性步进，Mimosa 低危清零（#1005）。

### Fixed

- polysim discovery 翻页漏记（#878）；predictfun discovery 去重门
  （#899）；pair 裸腿补齐重报豁免（#848）；cancel 竞态幂等成功
  （#885）；positions.exit 参数解析失败不再静默全平（#894/#895）；
  lua_momentum stop_loss floor scaling（#976）；TradeThrough 严格穿透
  深度 + fill-model preset 非 replay 拒绝（#919）。

### Removed

- 全局风控限额段（SystemicRiskLimits.global，#983）；三个工厂 toml
  （accounts/execution_policy/update，#920）；core 内 concrete plugin
  链接（#958）；market_api 孤儿 unified 副本 −755 行（#997）。

## [0.4.1] - 2026-10-25

0.4.0 → 0.4.1 的 ~110 条提交，按主题归并。六大主线：**多账户体系**（账户簿
运行时增删 + 绑定即启用 + 真实记账钱包 + 策略级虚拟账户 + kill switch 按账
户 + 显示账户指针）、**跨所套利**（统一映射账本 + 原子双腿 + 配置化弹窗）、
**轮次多族**（(venue,duration) 族钟全链 + 账户轮次集热管理）、**插件版图**
（Kalshi 真线重建 + PolySimulator 模拟盘 + 多插件数据面 + API 凭据）、
**风控与退出**（trailing 止盈归策略自声明）、**面板与运维**（doctor 探针 +
蓝图导入 + env 唯一可信化 + 网络诊断跟随账户）。

### Added

- **多账户体系**：账户簿运行时增删（`account.create`/`account.remove`，运行
  时铸造账户带注资与 ledger journal 路径，#516/#517/#521/#522）；每账户独立
  启停与持仓账户维度 + 行情跟随绑定（#532）；多账户同时跑策略扇出 + 账户交
  易开关 + 策略分配编辑器（空=不跑，废除 INHERIT，#518/#519/#523）；绑定即
  启用闭环——插件页转只读、boot 启用集从账户绑定派生（#508/#510/#512）；
  真实记账钱包——每账户现金流水 journal + 持久化回放 + 赔付归属 + 面板现金
  流水卡（#509/#511/#513）；显示账户指针配置化（`display.account.set` +
  快照字段 + 账户维重置/余额跟随单源化，#561/#562/#571）；账户级急冻簿 +
  `account.freeze`（#530）；策略级虚拟账户——(account, strategy) 配额簿 +
  配队双腿原子预占 + 终态精确释放（#528）；升级不再覆盖 accounts.toml/
  shadow_evolution.toml（操作员状态运行副本永远赢，#565/#581）。
- **跨所套利**：统一映射账本——自动配对只提议、操作员 confirm 才生效 +
  candidates/confirm/revoke IPC + 回灌（#501）；策略级虚拟账户配队双腿原子
  预占（E-VA）+ `atomic_batch` 接线 + `--virtual-limit` 旗标 + 单腿裸奔看护
  （#528/#531）；跨所套利创建弹窗 v2——配置意图模型、双腿双账户、币对多选、
  凭证门与内核 may_trade 同形（#569/#570/#576）；策略页套利 tab + 套利收益
  合计 + gate 四计数切账户（#577/#579）；凭证轮换运维语义与 RFC 决议落文档
  （#544/#554/#566/#574）。
- **轮次多族**：账户可订阅 (venue, duration) 轮次族集合——accounts.toml
  rounds 声明 + 白名单 fail-closed + `account.rounds.set` 热管理动词（增族即
  挂/移除敞口拒绝/软卸 poll 丢弃，#586/#589/#590/#591/#599）；scanner/入场
  门/rollover/slot 判定全链按族（#598/#600）；面板轮次周期集多选卡 + 周期切
  换入口挪行情页倒计时卡 + 瓦片身份标注（#593/#596/#597/#601/#602）；插件自
  声明轮次族 `supported_round_secs`——面板按声明筛档 + kalshi 14400 静默盲点
  补告警（#604/#605）。
- **插件**：PolySimulator 模拟盘插件全链路（SIMULATED 能力位 + 查询式身份解
  析 + 双腿成交归属，#454/#455/#480）；Kalshi OrderExecutor（cancel-first/
  timeout→reconcile/孤儿清扫，#479）与 predictfun OrderExecutor（EIP-712 签
  名下单，#484）——三组件合同全部收口；插件页开启/停用（extension 启停即时
  生效 + 行情插件 next_session 切换，#486）；多插件并发行情数据面（多 venue
  同时喂数 + feeds per-plugin，#502）；行情插件 API 凭据（`market.credentials.
  status/set` + 凭据卡，#500）；executor per-venue 路由 + PluginModes 多值 +
  账户↔venue 绑定（#505/#506）；`blitzkrieg doctor`——环境探针读数面子命令
  （NTP 时钟偏差/tick 断流/spot 失效，#529）；盘口批次原子化（整批同瞬无撕
  裂）+ 书视图前 10 档挂单与 `bk.vwap_for_size`（#524）。
- **面板**：网络诊断跟随显示账户——探针走操作员正在看的 venue，绑定 venue
  无插件时诚实报 `unsupported`，网关缓存带 venue 维度切户即失效（#612）；蓝
  图编辑器导入 JSON 粘贴闭环 + `in` 操作符成员逐行编辑（#610）；策略启用复
  合键读数修复 + 启停即时反映（#552/#553/#558/#563）；首页全内容跟随账户
  （权益曲线账户×venue 过滤 + 轮次钟身份链 + 引擎计数「进程级」诚实标注 +
  真实余额读账户切片，#585/#592/#608）；挂单强平三端（#477）；交易环境重置
  （#475）；轮次时间周期可设置（#474/#499/#503）；网关 restart 动词 + 10s
  自动重启（#488）；策略 tunables 编辑 + 跨所配对监控（#482）；K 线卡按市场
  类型门控（#495）。
- **发布工程与配置**：发布包与编译包**完全等效**（#491）+ webui 预编译解压
  即启动（#489）；env 唯一可信化 P1——配置面盘点判决书 `docs/ENV_MIGRATION.
  md` + `.env.example` 零漂移对齐 + 4 个死键退役（POLYMARKET_API_*/HFT_CORE，
  #588/#607）；Windows WSL2 安装指南（#467）；全策略评审报告 0.4.1（#473）。

### Fixed

- **多账户风控与审计**：日亏预算按账户分桶——每账户独立日亏限额/触发面/快
  照明细，systemic day_realized = Σ账户桶，旧全局单槽持久化自动迁移（#618）；
  审计身份四字段按 active 账户切片 + daily roll 遍历 ACTIVE 账户（#616/
  #617）；交易台账按账户分桶 + boot 扫描重建 + 结算应收分账户（#617）。
- **PolySimulator 轮钟冻结根因链（四刀全闭合）**：discovery 墙钟守卫改内容
  签名去重——condition-id 集比较，同轮重报不再被误吞（#619）；REST 客户端
  浏览器形 UA——CF 1010 按 UA 波浪封非浏览器客户端导致 discovery/feed 瞬断
  （#620）；发现过滤收口——start 未到批次跳过 + 窗口长度≠插件周期族跳过，
  只喂当前窗口+周期族，目录 token 500+ 喂不饱 8s 新鲜度预算的根因（#621）；
  引擎家族内陈旧批次守卫——slot 落后同族驻留且窗口已过期的迟到批次丢弃，
  多插件交错喂轮 ping-pong 覆写的根因（#622）。
- **账本**：场地现金真值按账户绑定路由——`seed_balance`/`venue_free_balance`
  带venue 名，落进绑定该 venue 的账户簿而非 active 账户（单账户时代路由曾把
  PolySimulator 的 100 USDC 写到 default 账户上冲掉真余额）（#614）。
- **风控**：PolySimulator 场地 429 按 Retry-After 重试——启动突发自愈，不再
  把瞬态限速当成能力失败触发交易冻结/丢余额种子/行情卡顿；自检探针失败原因
  进冻结行（#611）；trailing_enabled 升格 `risk.setExit` 热写 + `trailing_
  exit` 策略自声明三态面（manifest 键，spread_arb 声明 true——出场教义归策
  略不归全局开关，#603/#606）；TP maker 退出单挂买一上方一档——post-only 结
  构性拒单根治（#496/#497）；资金穿透四路封堵（#461/#468）；订单状态机三缺
  陷（#462/#469）；回撤净值口径 + DRY post-only 对齐 + risk.ladder 真接线
  （#464/#471）；过期幽灵订单根因——ForceClosed 终态 + `orders.force_close`
  （#457/#472）。
- **插件与行情**：Kalshi 插件对真线重建——series 发现 + `orderbook_fp` 解析
  + 词边界 + 轮终防线，真线只读验收 30/30（#494）；策略兼容性握手收敛——判
  据收敛为 market_type + 结构两条，能力位退出判定，boot 棘轮不再抹持久格
  （#493）；迟上架轮内补查 + 同 slot 增量合并——币对中途缩减根治（#498）；
  轮次长度持久格抬到 TOML 之上——面板切换形同虚设根治（#499）；行情快照按
  到期 slot 过滤 + (venue,asset) 唯一化——行情页重复币对行根治（#560/#567）；
  PM 盘口批路径归档/探针双盲区（#548/#555）；运行时挂载把 boot discovery
  config 传给插件（#536）；kalshi daily 族禁用（行权阶梯非事件合约）+ polymarket
  1h/daily ET 命名族 slug 解锁（#583/#584）；行情页账户切换重绑定 + 倒计时
  per-venue 重臂（#551/#572）。
- **面板与运维**：长时间空闲后假死——IPC 客户端 64 行跳过上限移除（#476/
  #478）；supervisor 放弃重启告警的 stderr 尾巴竞态（#470）；套利弹窗 dry 豁
  免与执行账户（#539/#546/#576）；审计泄漏三连修 + 空行情轮次判因（#537）；
  建户即挂行情数据面（#535）；strategy.enable 默认分支 scoped 写接管（#563）；
  策略开关读代理失败信封——HTTP 200 {error} 不再弹绿色假成功（#564）；进化文
  件唯一可信源——开关写回 toml、废除面板独立态（#578）；账户删除文案汉化
  （#534）；reset 语义收口 + 倒计时卡随所（#556）。
- **PolySimulator 镜像盘三刀**：PolySimulator 内容镜像 Polymarket（同窗口
  token 逐字节相同），scanner 表按 token 唯一键首中即返使 poly 批被静默吞——
  merge fresh 空臂无条件补写 (venue,duration) 轮钟申报（#627）+ 显示簿
  `shadow_markets` 合成带自己 venue 标签的行情行（仅装配层可读、交易面零接
  触）+ `books_view` 兄弟装配线同族缺口补齐、盘口行直接填行自带 venue 字段
  杜绝反查错标（#628 顺修 5 个门禁 destructured getter 快照 0 的死计数器——
  断言 FAIL 也 exit 0，#629）。
- **PolySimulator 下单/成交合同 live 三修（live 探针逐字节复现后收口）**：
  下单合同原生化——场地只收 `{"order":{tokenId,side,makerAmount,takerAmount}}`
  1e6 缩放信封（BUY price=maker/taker、SELL 反向），平铺表单恒被
  `VALIDATION_FAILED: missing order` 拒绝（#630）；场地 orderID 数字/引号串
  跨 ack 摇摆——三处接缝宽容解析（#631）；成交归属 FILLED 行反查——场地
  trades 行 `taker_order_id`=trade 自身 id 且 `maker_orders` 恒缺使 `our_leg`
  永不命中，每笔真实成交整行丢弃、已成交订单反被判幽灵强平（API 盈利但 UI
  零订单零记录）——`GET /v1/orders?status=FILLED`（自带 order_id/fill_price/
  quantity/filled_at）合成归属走既有 reconcile 管道（#632）；轮次发现 asset
  空值容忍——股票类 daily 行 `"asset": null` 使 500 行查询每 5s serde 炸、
  poly 轮次发现瘫痪（#632）。
- **安全**：面板认证加固——无凭据写面封死 + token 查询通道废除 + 内核只读
  防御（#460/#465）；持久化加固——原子重写统一 + 损坏 fail-loud +
  close_credentials 跨重启（#463/#466）。

## [0.4.0] - 2026-10-12

0.3.0 → 0.4.0 的 66 条提交，按主题归并。三大主线：**0.3.1 回测对标线**（链上
数据管道 + 三模式回测 + @almach 对标与逐策略重校准）、**0.3.3 跨平台线**
（Kalshi / predict.fun 扩展 + 统一事件映射 + 两腿对冲执行）、**0.4.0 审计线**
（#439–#443 五项审计落地 + 热修复）。

### Added

- **回测对标线（0.3.1）**：链上数据管道（Polymarket Data API 拉取 → 确定性
  JSONL 事件流，activity-ledger 全量成交面 + offset 硬顶分段 + CLOB 元数据
  回退 + 有界并发元数据/价格阶段，#360 栈）；订单生命周期三时间戳
  （decision/execute/report）+ InflightTaker 两段式撮合 + 回测三模式 CLI
  （mine / verify / sweep，#356）；回测校准四钉（轮次节奏闸门 fail-closed /
  UMA invalid 0.5 结算双源 / 费率严格等式 / 语料完整性对账，#354）；校准 A/B
  基准工具（`almach-calib` / `almach-ground-truth` / `almach-overlay`，
  #398）；@almach 全窗对标报告——偏差未过 20% 线，逐项如实归因（#360）。
- **跨平台（0.3.3）**：Kalshi + predict.fun 传输层客户端（认证签名 / 令牌桶
  限频 / 幂等对账键，#429）；两个市场插件以 MarketPlugin 形态接入（价格归一化
  在插件边界完成，opt-in feature，默认构建仍是 Polymarket-only，#430）；市场
  无关的统一事件映射层（#431）；两腿原子对冲执行 `hedge/`——可行性门计入
  双腿费率、500ms 每腿提交超时、裸腿按规模差判定 + 保护阶梯（补单→强平）、
  结算双场地三重对齐（容差 1¢，Mismatched 永不静默记平）、联合风控门（#432）；
  `cross_venue_arb` 跨平台套利策略 + venue 全链路呈现（#433）。
- **策略蓝图**：蓝图数据模型 + Rust 编译链（`blueprint.rs`，#365）；面板画布
  编辑器（@vue-flow/core 8 节点调色板 + Lua 预览 + 内联报错，#370）；手写包
  可被编辑入口打开（`blueprint.loadSource`/`saveSource` + 源码模式，#414）；
  codegen 产出 `bk_evaluate` 桥接 §6.5 运行时（#413）。
- **账户执行策略（0.3.1）**：按账户隔离的下单规则引擎（`execution_policy.rs`，
  #366）+ 执行策略 UI（WebUI + TUI 合入「生效风控」，#369）；策略路径解析改为
  相对安装根而非 cwd（#386）；编译默认不再内嵌规则——缺文件即 NEUTRAL 内核
  （#372）。
- **风控可编辑**：九项系统限额热编辑 `risk.setSystemic` + 面板编辑卡（#415）；
  退出纪律（止损/止盈/强平）可编辑 `risk.setExit` + 面板三行输入（#417）；权益
  百分比封顶覆盖 declared-shares 策略路径（#421）。
- **策略与进化**：`single_leg_pair` 单腿轮次参与策略（#394）；`pair_discount_arb`
  补腿闭环——部分成交的腿不再裸奔到结算（内核策略持仓视图 + 终态释放 +
  GAP-FILL 豁免，#420）；全部 Lua 策略包经 manifest 显式参数域加入影子进化
  （69 knobs / 10 包，#401）；设置/策略页产品化六件套 + Lua 进化审计修复
  （#393/#395）。
- **面板**：信息架构重构——两级导航 + SettingsPage 拆分 + TUI 同步（#383），
  评审轮收平（#384）；策略页重设计——状态分组/重叠根除/三卡 KPI/搜索与详情行
  （#422）。
- **自更新**：端到端更新检查调度器 + 下载暂存状态机（内核永不改写正在执行的
  二进制，WebUI + TUI，#379）。
- **结算与事件流**：链上裁决进入回放事件流（REDEEM 行折叠为 per-condition
  verdict，dry ladder 让位，#378）；MAKER_REBATE/REWARD 台账行成为钱包级
  cashflow 事件且回放入账（#388）。
- **0.4.0 审计线新增**：`bk.*` 投影内容键缓存 + 冻结只读代理（#449）；Args
  快照门禁钉死 parse_args 契约（122 行逐字段 + 竞争测试，#451）；oracle_ruler
  9 臂测量层校验（修后 RULER SOUND，#450）；`common/decimal.lua` 单一十进制
  源 + 逐字节门禁（#446）。

### Changed

- **官方 `spread_arb` 是 Lua 策略，仓库不再附带任何 Rust 策略。**
  `user_layer/strategies_lua/spread_arb/` 是 Rust 参考实现的逐位精确移植
  （移植前在冻结语料经济门禁上逐字复现全部 4 窗基线 `75fd8140`，经济性原样
  承接）。旋钮来自 manifest tunables；`--spread-arb-*` CLI 旗标不达 Lua 策略。
  随包修复两处百分数单位 bug（滑坡门返回分数而非百分数 / tracker `move_pct`
  同病）+ 零阈值拒全部入场的边界；滑坡门默认关（截断签名 = 负期望入场集，
  不足以动出厂默认）。
- **策略重普查（#434，#419 修复后全 11 臂回放）**：`lua_momentum` 退役为
  生产危险品（−$17,575 / PF 0.43——单 tick 阈值确认几乎每 tick 开火；manifest
  改 EXAMPLE ONLY，警告头落 README 与 strategy.lua）；`spread_arb` 重点燃为
  负期望（−$475 / WR 10%）；生产组合 `pair_discount_arb`+`single_leg_pair`
  保持采用默认（$240.31 / PF 1.238）。零信号可行性静态分析 + WR/PF 口径
  定义见 #403。
- **出厂默认校准**：`single_leg_pair` 两轮校准（带 0.55–0.88 + 每轮封顶 10，
  #435；min_gap 0.10→0.30 对齐 @almach leader-gap 域，预注册 H1，#436）；
  `pair_discount_arb`/`single_leg_pair` 第二轮校准采纳（#405）。
- **CLI 严格化（#441）**：内核无法兑现的值是启动错误，绝不静默回默认——
  `--mode LIVE` 拼写大写曾静默跑 dry；未知 flag 早已拒绝，未知 value 现在同罪。
- **执行策略（shrink judge #382）**：缩容裁决按记录自身的 bound stop 度量
  （时间感知止损），不再按配置止损重算。
- **备份与升级**：light 档备份提速到 19.7s（排除可再生 onchain 缓存 +
  档案哈希完整性，#416）；upgrade 的 step-0 `data/` 轻备份删除——data/ 长到
  7.1GB 后该步骤主导升级耗时，而升级从不写 data/（#408）；webui lockfile 比
  node_modules 新时强制重建依赖（#391）；shim 接管 `upgrade` 动词（此前
  文档承诺但从未接线）。
- **回放性能**：deadline 驱动的 nofast 调度 + 免生命周期 `BookView` 退出路径
  （#399）；`--backtest-fast` 门控冻结盘口下冗余的维护工作（#375）；kline
  preview pass 回放门控——只喂实时面板的静默 decoration 不再烧回放时钟
  （#418）；OME 三级索引优化（submitted_at_ms 有序索引 / per-token live 索引 /
  增量维护 live 视图，#371/#373/#374）。
- **面板**：扁平导航评审轮（#384）。
- **依赖**：rustls 0.23.45（RUSTSEC-2026-0285）+ source-map-js 1.2.2
  （GHSA-68fv-2mgg-jv7q）+ rsa 审计豁免记录（#444）。

### Fixed

- **#419 锁顶盘口双侧删除**：`update_top` 用严格边界应用 top 更新，best_bid ==
  best_ask 的合法锁顶状态把共享档位从两侧同时删掉——盘口坍缩成单边、mid 被
  F6 规则扣发、所有 mid 依赖的策略状态机永久停摆（v2 语料 100% top 事件流经
  此路径）。修复后保持两侧；非正入场价 fail-closed 守卫。
- **#438 dry 结算读对侧盘口**：dry 结算梯子只看持仓腿的盘口——对手腿已被
  0.99 坚定报价（市场已定价赢家）时输腿永远悬置、过期后占着 max_positions
  名额。对侧盘口证据关闭输腿。
- **#437 过期轮持仓不再占名额**：生产事故（两个过期 12 天的持仓占满全部
  max_positions 名额 6 天）——过期轮位置在轮终态即释放。
- **重启恢复订单 id 计数器跳过恢复 id**——「order already registered」撞车
  （与持仓恢复同形，#a94dd61c）。
- 面板策略规则编辑按钮静默失效（structuredClone vs reactive proxy，#411）。

### Performance

- Lua `bk.*` 投影内容键缓存 + 冻结只读代理（#449，#440 采样定位的
  luaH_newkey/luaS_newlstr 热点）。

### Removed

- **Rust `spread_arb` cdylib 夹具**（`user_layer/strategies/spread_arb` 与
  随附的嵌套 workspace）；`user_layer/strategies/` 保留为操作员 cdylib 投放点；
  `strategy-dylib-freshness.mjs` 随最后一个 cdylib 夹具退役。
- **升级 step-0 data/ 轻备份**（见 Changed）。

## [0.3.0] - 2026-09-29

### Added
- **BlitzkriegStrategy API 1.0**（原 C ABI v2 更名，`BK_ABI_VERSION` 仍为 2）：
  新增可选符号 `bk_strategy_declare_modes`；`SafeStrategy` 增 `declare_modes()` /
  `on_kline()`（均有默认实现，0.2 构建的 dylib 零改动可加载）（E24 / #330）。
- **策略建议 / 内核裁决分离**：`process_intent` 四层裁决流水线 + `Decision`
  （Approved/Modified/Rejected）+ 审计 `data/audit/intents.jsonl` +
  `intent.audit.tail` / `INTENT_DECISION`（E25 / #331）。
- **系统级风控**：账户级 5 项 + 全局级 4 项限额（**默认全部 0 = 关闭**），
  `apply_physics` 把既有出场纪律随单绑定并落审计；`risk.limits` 返回生效值与来源
  （E26 / #332）。
- **市场三层声明**：`MarketType`（+Margin/Earn/Bot）、`MarketStructure`、
  `MarketCapabilities`；插件与策略双向声明 + 加载期兼容性握手（E27 / #333）。
- **多账户一等公民**：`AccountId` 贯穿订单/持仓/账本/成交/事件；`AccountLedgers`
  隔离；`account.list` / `account.switch` / `account.status`（只能收紧）
  （E28 / #334）。
- **K 线兼容**：`Kline` / `KlineInterval` / `KlineAggregator` / `on_kline` /
  `kline.history|subscribe|unsubscribe` / `KLINE_UPDATE`；面板 `KlineChart.vue`
  （E29 / #335）。
- **Lua 5.4 沙箱**（mlua + vendored）：16MB / 1e6 指令配额、投毒语义、`bk.*`
  只读 API、`strategy.lua + manifest.json + README.md` 分发格式、
  `--lua-strategy-dir`（E30 / #336）。
- 9 个新门禁，全部带 `--teeth` 反向验收并接入 CI（`core-gates`）。

### Changed
- 对外命名统一为 BlitzkriegStrategy API 1.0（旧称进入废弃期，符号全部保留）。
- `apply_physics` 使既有出场纪律（止损价 / 时间退出 / 阶梯）**显式可见**：
  写入裁决审计与面板；触发路径未变。

### Deprecated
- "C ABI v2" 名称（仅名称；无代码删除）。

### Not changed（明示）
- `exit_policy` / `position` / `sim` / `ome` 既有行为；所有既有风控默认阈值；
  `frozen-corpus.mjs` 的 sha256；`exit-economics-check.mjs` 的 `BASELINE`。

## [0.2.1] - 2026-09-25

### Added

- **版本单事实来源（docs/VERSIONING.md E-V1..V7）**。全部 workspace 成员继承根
  `Cargo.toml` 的 `[workspace.package].version`（0.2.1），由新增的
  `scripts/version-guard.mjs` 守卫（成员继承 / cargo metadata 一致 / 二进制自述
  比对 / src-tauri 双版本同步），并接进 CI（`release/**` 纳入触发）。构建期盖章
  收敛为 `core/build_support`（一处实现）+ `core/build_info`（运行期唯一出口
  `BUILD_INFO`，零依赖）；`core/blitzkrieg_core/build.rs` 的既有语义（12 位短
  sha、tracked-only 脏位、`nogit` 兜底、显式盖章 `BLITZKRIEG_GIT_SHA`）全部保留。
- **`blitzkrieg version [--json] [--core] [--socket]`** 与 `--version`/`-V`/`-v`
  短路（#228 同形风险：这两个旗标此前会落入启动路径拉起整套交易栈）。
  三种格式（人读 4 行 / camelCase JSON / `<semver>+g<sha>` 单行）各有测试钉住。
- **`system.version` IPC**（只读、不取 Core 锁，数据锁未就绪也可回答）：
  11 字段契约含 `updateAvailable` 三态（`null` = 未检查 ≠ `false` = 已是最新），
  见 `docs/rust-core/INTERFACES.md` §2.1/§4。TUI 第 6 个 tab（Settings）与
  WebUI 设置页「版本与更新」卡片同源展示；`tui-parity.check.mjs` 与新增的
  `version-panel.check.mjs` 双向守卫。
- **更新检查（默认关闭）**：开关来源 CLI > env > `user_layer/configs/update.toml`
  > 内置默认（关）；运行时开关持久化 `data/update/state.json`（原子写、落审计）。
  `checkEnabled=false` 时结构性地一个包都不发（INV-3）。`system.update.check` /
  `system.update.configure` 两个动词；semver 比较只有内核一处
  （`0.10.0 > 0.9.0`，rc 不打扰正式版）。
- **`blitzkrieg update` 动词**：`--check` 经内核询问发布源；校验原语
  （SHA256SUMS 缺条目拒绝 / 全 64 位比对 / 同目录临时文件原子替换+读回自证）
  已落地并带反向测试。**安装能力随发布流水线在 0.2.5 落地**（§12.2：安装需要
  已签名的、带 SHA256SUMS 的发布资产；P26 不为此扩依赖树）。
- **`.github/workflows/release.yml`**：tag 守卫（tag == v + 清单版本、可达性
  判定、复用 --manifest-only 守卫）→ 与 CI 同一套门禁 → 三平台构建 + SHA256SUMS
  + 可选 GPG → Release 去重（同 tag 拒绝覆盖）。`VERSION_RE` 接受 `-rc.N`
  （V8-5：首个 rc 之前必须先修好正则）。

- **The strategy-evolution toolkit (E15 / #97): walk-forward sweep, shadow
  export, A/B verdict.** `scripts/walk-forward-sweep.mjs` splits a frozen event
  archive into equal-event-count folds and replays every candidate × fold
  through the production backtester — candidates are pure config variations
  over the newly CLI-exposed spread_arb entry knobs
  (`--spread-arb-entry-factor`, `--spread-arb-min-obi`,
  `--spread-arb-max-spread-pct`, `--spread-arb-dip-max-pct`,
  `--spread-arb-bounce-min-pct`, `--spread-arb-bounce-window-sec`; defaults
  leave the shipped configuration byte-for-byte, pinned by
  `spread_arb_entry_overrides_flow_through_engine_config`) — then picks on
  fold i and validates on fold i+1 (rolling walk-forward) with the full
  fold×candidate matrix, resume-safe, into `walk-forward.{json,md}`.
  `scripts/shadow-export.mjs` writes a coverage manifest (per-file first/last
  timestamps, event counts, content sha256, per-UTC-day histogram) whose
  verdict line states the 30-day premise honestly — the first run measured the
  frozen corpus at **0.75 days**, so the premise is NOT met and the report says
  so. `scripts/strategy-ab-compare.mjs` verdicts two backtest reports with the
  ≥ `--min-better` (default 2) metrics-better acceptance rule and gateable exit
  codes. Methodology and the honest data-boundary record:
  `docs/STRATEGY_EVOLUTION.md`. The dylib receives the new spreadArb keys
  through `on_config`/`on_params` unchanged.

- **DryRun portfolio layer (E16 / #98, DryRun-only).** 三策略加权资金分配与
  组合级风控落地：`--strategy-limit` 新增第 7 段 `weight`（`策略:权重` 或
  `-` 表示不加权），权重只缩不放——某腿的每笔入场名义 = 自身覆盖或全局
  `size_usd × weight`，钳制在全局上限内；权重 0 = 关闭该腿（份额地板不会
  复活零预算腿，`strategy_size_weight_reweights_but_never_widens`）。
  组合级新增账户开放名义上限 `--max-open-notional-usd`（0 = 关闭）：全部
  持仓成本 + 新入场超过上限即拒绝并计入 `limit.portfolioNotionalCap`
  分桶，读取的是 RiskGate 的**运行时配置**（热更新后仍生效）；
  `portfolio_notional_cap_bounds_total_open_exposure`。逐策略独立账本、
  独立连亏熔断（KI-10/D-18 option A）与日实损上限为既有能力，未动；
  新增 `scripts/dryrun-report.mjs` 从交易总账产出 7 天 DryRun 周报
  （按策略账本 + 逐 UTC 日趋势 + 组合合计 + 窗内熔断/进化事件），并如实
  标注 KI-1 dry 经济性前提。**MarketRegime 状态机**落地为 strategy_logic
  共享参考实现（range/trendUp/trendDown/volatile，tick 口径规则，环形窗 +
  确认滞回，库类型不动 C ABI v2）与 `--regime-eval` 离线评测模式：100 个
  最活跃 token × 300 s 非重叠窗为标注集，离线规则标注 vs 在线状态机窗末
  状态的首轮实测 = **300 窗准确率 97.33%（≥80 验收 PASS**，trend 类
  recall 85.7%、volatile 100%），口径与数据边界记录于
  `docs/MARKET_REGIME.md`。仅 DryRun——实盘属 0.3。

- **Shadow Evolution grows a proposal workflow (E13 / #95).** A winning shadow
  variant no longer silently swaps live parameters: the evaluator now produces
  an **EvolutionProposal** — full baseline-vs-variant 对比 (trades, win rate,
  payoff, profit factor, net PnL), the knob moves, reason, confidence, sample
  count and a 7-day TTL — and the operator decides. Human mode (default) holds
  one pending proposal per strategy in a durable JSONL store and exposes
  accept / reject / defer from all three frontends (a new 进化 page in the
  webui, a fifth Evolution tab in the TUI, and gateway verbs `proposals` /
  `decide <id> accept|reject|defer` / `auto-evolve on|off` /
  `rollback <strategy>`); accepting re-runs the **entire guard chain** (domain
  → gradient → immutable) at decision time before the hot swap. Auto mode
  (`auto_evolve`) applies directly — unattended operation — and every adoption
  is logged to `data/evolution/promotions.jsonl`, which is also the
  cross-restart rollback anchor (one level; a rollback clears the restore
  target and skips only the gradient lock). A 72-hour deep-evolution clock
  (`evolution_cycle_minutes`, compound mutants moving `deep_dims` knobs ±3%
  with a rotating sweep window) re-anchors the variant sets on schedule. The
  switch and clock persist in `data/evolution/state.json`, so 勾选自动进化
  survives a restart, and the persisted runtime state wins over the file
  config.

- **`blitzkrieg stop` — the operator's single switch for a stack on one socket.**
  `run` had no counterpart: stopping meant hand-collecting pids, and a stack
  could outlive its owner (an orphaned core still serving its socket; a
  launcher that adopted it can read but, by the adopt-only restraint, never
  stop it). `stop [--socket <path>] [--timeout <sec>]` scans the process table
  once, decides purely on that table, and signals through `libc::kill` — no
  subprocess, no shell, no string ever crosses a process boundary. It touches
  only blitzkrieg-family processes attached to the named socket, signals
  owners first (they cascade to their own children), then any core still
  alive, never signals the ancestor chain that invoked it or any other
  stranger (reported as "left untouched" instead), treats a zombie as dead,
  escalates to SIGKILL only after the grace period, and removes a stale socket
  file once nothing serves it. A second stop is a no-op.

- **The panel reports and recovers from a kernel crash (E12-c / #94).** A core
  started by an `--manage` gateway is now supervised for liveness, not just
  spawned: the gateway notices it died, says **how** (`lastExit.kind` separates
  a crash from a stop the operator asked for, with the signal named), replaces
  it under a finite budget (5 attempts, 250 ms exponential backoff capped at
  8 s), and keeps a count on the wire so a core that silently came back is
  still visible as one that crashed. A stop the operator asked for is reported
  as clean and never triggers a replacement. The panel shows the crash as a
  banner that survives the restart that repaired it, and says "gave up" when
  the budget is spent. Read-only gateways keep the previous behaviour (adopt
  only, report nothing they did not see). Also fixed two defects this work
  uncovered: `Supervisor::reap` discarded a crashed child's exit status (so the
  UI kept reporting a process that was gone), and `connected` was derived from
  a cached socket handle rather than from a core actually answering — so for
  one poll after a crash the panel showed a running engine with no positions.
- **The kernel reads TOML configuration (KI-11 / D-1).**
  `user_layer/configs/default.toml` and its sibling `shadow_evolution.toml`
  are now parsed at startup instead of being inert documentation. Precedence,
  highest first: command-line flag → `BK_*` environment variable → file →
  compiled-in default. Every value above the default is logged at startup as
  `key=value (source)`, so a running process can be asked where a setting came
  from. `--config <path>` / `--config=<path>` / `--no-config` (or
  `BK_CONFIG=<path>` / `BK_CONFIG=none`) choose the file. A missing file is not
  an error, a malformed one only warns, and **an unrecognised key is reported
  individually** rather than silently ignored. `extensions/<name>/config.toml`
  is read for `[meta]` and checked against the linked extension for drift;
  `[market]`/`[risk]`/`[dependencies]` are reported as declared-but-inert
  because no adapter consumes them. There is no hot reload.

### Changed

- **The plugins page no longer lists strategies (E11 / D-32).** The strategy
  page is the single entry point for strategies — source, toggles, per-strategy
  ledger — so the plugins page keeps only what it is actually about: extension
  and market plugins. The identity strip drops the strategy card and its
  enabled-count KPI; `/api/plugins` still carries the strategies array (the
  strategy page's registry fallback uses it), it is just not rendered here.
  The TUI is out of scope for this change.

- **The kernel starts with ZERO strategies enabled, and the operator's toggles
  persist across restarts.** `blitzkrieg-core` hardcoded `spread_arb` as the
  default-enabled strategy — a pre-PR-B leftover that coupled the kernel to one
  strategy and made every fresh boot trade it whether the operator wanted it or
  not. A fresh boot now registers everything the strategy dir holds and
  enables none of it. What starts enabled is the persisted intent:
  `data/strategy-state.json` is rewritten on every `strategy.enable`/`disable`
  (panel, TUI, CLI toggle) and replayed at the next boot; `--enable-strategy`
  adds on top of it and `--disable-strategy` wins over both. `--strategy-state
  <path>` moves the file, `--no-strategy-state` turns persistence off (the
  backtester runs without it). The file is atomic (tmp + rename), sorted and
  deduplicated, and a missing or malformed one degrades to "nothing enabled" —
  a fresh checkout boots clean and the first panel toggle builds the set.

- **`spread_arb` ships a tuned entry discount: win rate 45% → 74% at a better
  payoff ratio.** The resting bid now sits at `0.88 × mid` instead of
  `0.98 × mid` (`trend_entry_factor`, the strategy's own declared knob — the
  kernel pushes no new keys and grows no flags). The mechanism is anti-adverse
  selection, not a tighter filter: at 0.98 the bid is filled by any downtick
  through it, so entries happened on noise and lost 55% of the time; at 0.88
  the fill requires a real flush, so entries land deep inside confirmed-trend
  dips where the trailing stop's +15% arm is a couple of ticks up and the −12%
  stop several ticks down. Evidence: deterministic replay of the frozen
  2026-09-17..19 archive (9.68M events, spread_arb alone, identity fill model)
  gives 235 closed / 73.62% win / payoff 1.38 / PF 3.86 / net +$126.19 vs the
  0.98 baseline's 149 / 44.97% / 1.18 / 0.96 / −$2.36 on the same corpus, with
  a time-split holdout (first three vs last two segments) at 74.67% / 71.76% —
  both halves clear the target with the payoff ratio above, not below, the
  baseline. The discount grid is monotone (0.90 → 70.3%/1.22, 0.85 →
  82.3%/1.80, 0.80 → 93.7%/1.91); 0.88 ships as the value that clears the goal
  with margin while staying off the declared 0.80 domain floor. Also in this
  change: four high-frequency entry filters (min OBI, max spread, max fade from
  the trend high, min short-window bounce) added to the shared strategy-logic
  evaluator and tracker (`spread_arb_tracker_gates`), defaulting OFF and
  settable through the standard `on_params` hot bag — deliberately NOT declared
  evolvable, because the evolution guard requires strictly positive knob values
  and these ship at 0. The kernel's per-strategy config and CLI stay untouched;
  fixture books in three ledger-identity tests now cross the 0.88 resting bid.

- **A `timing` gate exemption can no longer reach into the closing window of a
  round (D-31).** The exemption used to waive the round-timing window outright,
  which included "too close to expiry" — so an exempt strategy could enter with
  seconds left and the exit policy would flatten it on the very next tick by
  design. Those trades were correctly priced but had no round left to reach a
  target, so they were guaranteed zero-hold exits: noise in the dry ledger that
  dragged the win rate down without reflecting a strategy misjudgement. A
  strategy may now declare a `time_left_sec` floor (`timing_min_time_left_sec`,
  defaulting to the scanner's `min_time_left_sec`), and the exemption is honoured
  only at or above it. "Round too young" still waives as before, because its
  `time_left_sec` is large. `dog_strategy` declares 180 s; `mean_reversion`, which
  only waives the momentum gate, is unaffected. The value crosses the C ABI
  through the **existing** optional `bk_strategy_gate_exemptions` JSON — a
  library that omits the key gets the kernel's stricter default — so
  `BK_ABI_VERSION` stays 2 and no shipped library needs recompiling.
  **`engine.stats` numbers are not comparable across this change**: a candidate
  that used to become a trade in the closing window is now counted under
  `blocked.timing` instead. See `docs/rust-core/STRATEGY_GUIDE.md` §3.5.1.
- `user_layer/configs/default.toml` pins `round_sec = 900`. The file previously
  said `300` while the compiled default, the supervisor's `HFT_ROUND_SEC` and
  `scripts/soak-health.sh` all said 900; with the file now live, `300` would
  have been a silent behaviour change to 5-minute rounds. See
  `DECISIONS_PENDING.md` D-26.
- The consecutive-loss breaker is sharded per strategy (KI-10 / D-18 option A).
  One leg's losing streak no longer freezes entries for the whole core; the
  daily loss cap and kill switch stay global by design.
- **The tree is rustfmt- and clippy-clean, and CI enforces both (KI-13).** The
  format and lint gates in `rust-check` were advisory because of a pre-existing
  backlog; it is now cleared (103 formatting hunks, 121 clippy sites) and both
  steps block. Every file was reformatted with stock `cargo fmt --all`, and the
  lint fixes are behaviour-preserving rewrites — nested `if`s folded into
  edition-2024 let-chains, `&[x.clone()]` to `std::slice::from_ref`, and
  `Default::default()` shuffles into struct literals. Seven sites are narrow,
  commented allows where the fix would have changed a public API (`too_many_
  arguments` on existing strategy/venue entry points, `large_enum_variant` on
  `ReconcileAction`). Contributors now get a red build for a new warning.

### Removed

- **The kernel's five shipped strategies, and everything that only existed to
  exercise them.** `spread_arb`, `trend_follow`, `mean_reversion`, `pair_arb`
  and `dog` are gone as crates: `user_layer/strategies/{Cargo.toml,Cargo.lock}`
  (the nested workspace) and the five member directories with it. The kernel
  now registers **zero** strategies; `strategy.list` is empty on a fresh boot
  and every strategy arrives through the C ABI v2 `dlopen` path. The reason is
  in the measurements, not in taste: all five measured negative and they had
  become entangled past the point of maintenance — the arm matrix put every one
  of the 61 arms below zero under any honest cost model, `pair_arb`'s win rate
  was reachable at 85% while its profit factor capped near 1 because maker
  fills are adversely selected, and the exit-side work that looked like the
  culprit turned out to be entry-side negative expectancy (the P0 defect in
  that path, #267, was fixed and shipped in #274 and the strategies still lost).
  What did **not** change: the algorithms. `user_layer/strategy_logic/` still
  holds `spread_arb` / `trend_follow` / `mean_reversion`'s pure logic, the
  kernel's `--spread-arb-*` / `--trend-*` knobs and `EngineConfig.spread_arb`
  still exist, and `user_layer/parity_strategy/` remains the reference cdylib
  for writing one. Deleting `strategy_logic` is a separate, larger change.

  **Coverage that went with them (not replaced, and not pretended to be):**

  - Eleven acceptance gates deleted: `strategy-gate-check.mjs`,
    `strategy-limit-check.mjs`, `strategy-evolution-check.mjs`,
    `trend-follow-check.mjs`, `mean-reversion-check.mjs`,
    `mean-reversion-gate-evidence.mjs`, `backtest-check.mjs`,
    `fee-model-sensitivity-check.mjs`, `exit-economics-check.mjs`,
    `settlement-redeem-check.mjs`, `lib/strategy-dylib-freshness.mjs`, plus the
    now-orphaned `lib/strategy-leg-harness.mjs`. Each replayed or drove a
    shipped cdylib.
  - **`backtest-check.mjs` is the sharpest loss**: it pinned "same collection,
    live and replay are bit-identical" (net PnL 5.12208717; 1,025,963 real feed
    events over 13 minutes, 19/19). `--backtest` itself survives and has unit
    tests, but that end-to-end assertion has **no substitute** until the tree
    holds a replayable strategy again.
  - **The fee-model decision guard is gone.** `fee-model-sensitivity-check.mjs`
    was the executable answer to "does switching the default schedule to
    `official` flip net PnL's sign?" (`docs/CAPACITY_AND_EQUITY.md §3`). That
    question now has no gate at all; `FeeSchedule`'s unit tests pin the curve,
    not the economics.
  - `strategy-gate-check.mjs` / `strategy-evolution-check.mjs`'s end-to-end
    coverage (real core + real cdylib) falls back to the kernel's own tests:
    `engine.rs`'s exemption tests and
    `tests/shadow_evolution_per_strategy.rs`. Those are real, but they run on
    `cfg(test)` adapters, not on a loaded library.
  - `strategy-devcheck.mjs`, `ui-plugin-check.mjs` and the PTY panel check kept
    their coverage by pointing at `user_layer/parity_strategy` (the reference
    cdylib) and asserting the registry holds **exactly** that one entry — a
    stronger assertion than the old "the three builtins are listed", at the cost
    of one extra cdylib build in two CI jobs.

  **Upgrade note (operators):** the kernel scans `user_layer/strategies/**` for
  cdylibs by default (`default_strategy_dir()` walks up from the executable),
  so a deployment that ever built the old strategies still has five stale
  `*.dylib` files in `user_layer/strategies/target/release/` — and they will
  still be loaded and listed. `rm -rf user_layer/strategies/target` on the
  deployment is what actually makes it zero strategies. The upgrade path
  deliberately does **not** prune that directory: it is the drop-point where an
  operator's own strategies live, and stale build output is indistinguishable
  from a strategy someone put there on purpose.

  Also removed as fossils: the `spread_arb` provenance label the scripts sent
  with their synthetic orders (now `operator` — it was never validated, it just
  echoed back into `engine.stats.strategies[]` and invented a phantom strategy
  row), and `walk-forward-sweep.mjs`'s `EXPECTED_STRATEGIES = ['spread_arb']`
  constant, which is now a required `--strategy <name>` argument — an
  `--enable-strategy` that resolves to nothing refuses to boot (#265), so the
  sweep would have died at startup rather than silently replaying archives
  through a kernel with no trading logic.

## [0.2.0] - 2026-09-17

### Removed

- **Legacy Node application stack (759 files, -322k lines).** The production
  stack is 100% Rust: the `blitzkrieg-core` engine and the Polymarket
  extension plugin are spawned and supervised by `ui_kit_web`, which also
  serves the Vue panel and its API. The legacy Node gateway (agents,
  channels, feeds, execution, strategies, skills, MCP, …) had no running
  consumers. `src/` shrinks to the 5-file IPC verification layer used by
  the `core:*` / `account:*` acceptance gates.
- Legacy tests (22 → 2, both covering the IPC socket contract), legacy
  scripts, npm publish config, and the npm dependency tree (~60 → 4 runtime
  deps: pino, pino-pretty, ws, zod; `node_modules` 46 MB).
- Docs describing the deleted Node subsystems (API, architecture, skills,
  ACP, bittensor, EVM wallet, telemetry, security audit of the old stack, …).

### Changed

- License copyright line moves to `BlitzkriegBot contributors (ceer-quant)`.
- `docs/` reorganized: Rust system documentation stays public
  (`docs/`, `docs/rust-core/`); internal development working documents move
  to `dev-docs/` (not published).

### Verified

- `tsc` clean; 11/11 node tests; build clean; secret-scan clean.
- `cargo test --lib`: 232/232.
- Acceptance gates: shutdown-cleanliness, parent-monitor, readonly-egress
  all PASS against the rebuilt core.
