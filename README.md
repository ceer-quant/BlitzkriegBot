# BlitzkriegBot

<div align="center">

<img src="assets/logo.png" alt="BlitzkriegBot" width="200"/>

### 独立交易者的 TradingOS

市场可以变化，策略可以迭代，你的交易内核永远稳定可靠。

用 Rust 重构散户高频交易基础设施：策略开发、风控执行、多市场扩展全面统一。

**Build Once, Trade Everywhere.** 让个人拥有机构级交易能力。

**[开始模拟](#quickstart) · [创建第一条策略](#blueprint) · [查看验证范围](./docs/FEATURES.md)**

<img src="assets/screenshots/panel-blueprint.png" alt="Blueprint 策略编辑器：连接节点、调整参数、预览 Lua 并检查编译结果" width="100%"/>

*从节点连线到 Lua 策略包，让交易逻辑看得见、改得动。*

</div>

默认 dry 模拟，策略安装后默认关闭。实盘涉及真实资金风险，需要充分验证与明确授权；本项目不构成投资建议。

仓库 [`user_layer/strategies_lua/`](./user_layer/strategies_lua/) 已完整开源 **11 套经 `l2-delay` 样本外验真、与智能路由（`SpotPanicGuard` + 微波动路由 v2 + `MarketPattern` 六大微观形态）100% 兼容的正交纯 Maker Lua 策略包**（每个策略目录均公开完整 `strategy.lua`、`manifest.json` 全部可调参数与 `blueprint.json`），面向 **5 分钟（`300s`）轮次**设计，配合度量与选拔层（`Probation` 观察期、统一 EV 归因与 5m 分块自举统计门）及 **Stone 官方回测引擎（`blitzkrieg-core --backtest`）** 进行样本外验真。离线回测不代表实盘承诺，`DRY_RUN` 出厂默认 `true`。详见 [策略库总览（11 套现役策略池）](./docs/strategies/index.md)、[西蒙斯策略挖掘引擎](./docs/strategy-miner.md) 与 [智能路由](./docs/regime-detector.md)。

## TradingOS 的分层

**策略层可换，内核不变。**

| 层 | 是什么 | 换掉它意味着什么 |
| --- | --- | --- |
| **策略包**（Blueprint / Lua） | 把交易想法写成可运行的规则 | 迭代想法：改 Lua、调参数、换策略，**内核零改动** |
| **市场扩展**（Polymarket / Kalshi / predict.fun / PolySimulator） | 一个场地一个扩展 crate，接 market_api 契约 | 迁移市场：**写一个扩展 crate，内核不改一行** |
| **交易内核**（Rust） | OME 订单引擎 · 风控 · 持仓 · 结算 · 对账 | **永远稳定可靠**：市场无关、无交易所 SDK、dry/live 同一本账 |

```
市场可以变化 ──────────────► 换扩展 crate
策略可以迭代 ──────────────► 换 Lua 策略包
交易内核 ──────────────────► 永远稳定可靠（Build Once, Trade Everywhere）
```

## 从一个想法开始

**创建策略 → 回测评估 → 模拟运行 → 满足验证与授权条件后实盘**

| 你要做什么 | 在 BlitzkriegBot 中怎么做 |
| --- | --- |
| 把想法写成规则 | 在 Blueprint 连接数据源、条件与动作；需要更灵活的逻辑时编写 Lua。 |
| 检查策略是否值得继续 | 用支持的回放与回测入口评估历史表现，核对费用、回撤和成交假设。 |
| 观察它如何运行 | 在 dry 模式按账户启用，查看订单、持仓、账本与拒单原因。 |
| 决定是否进入实盘 | 对照功能证据与场地限制完成验证，再明确授权；模拟盈利不是实盘收益保证。 |

<a id="blueprint"></a>

## Blueprint：先搭出你的第一条策略

打开蓝图页，从节点面板选择输入、条件、守卫逻辑和动作，连接成一条规则：

```text
数据源 / 常量 → 条件比较 → 且 / 或组合 → 买入 / 卖出 / 持有
```

1. **搭逻辑**：拖入节点、连接端口，在属性面板调整参数。
2. **检查输出**：查看生成的 Lua 与编译结果；编译通过说明代码可加载，不代表策略有效。
3. **保存并试跑**：保存为策略包，在策略页选择账户，在 dry 模式启用并观察结果。

蓝图支持 JSON 导入与导出。手写 Lua 包也可以用源码模式打开，继续编辑。

## 一套策略包，逐步验证

**Build Once**：同一个策略包跨回放、模拟、实盘三个入口复用，改想法不用维护三套实现。核心账务路径有 dry/live 对拍门禁，验证范围见 [功能证据表](./docs/FEATURES.md)。

**复用代码，不等于复现市场。** 实盘仍受流动性、滑点、费用、网络延迟和场地规则影响；离线测试、dry 实况与部分真实下单验证分别说明不同范围，不能替代完整的实盘验收。

## Lua：从现有示例改起

不必先学习 Rust。一个带 `manifest.json` 的目录就是策略包，[官方 Lua 示例](./user_layer/strategies_lua/) 提供配对、动量、做市等逻辑，方便阅读和修改。

- **改策略**：编辑 Lua 与参数声明，由策略宿主加载。
- **管参数**：声明可调参数域后，通过面板调整；支持的参数可用于影子进化。
- **控执行**：内嵌沙箱限制内存与指令预算，帮助限制失控脚本的影响。

示例是研究起点，是否启用应由验证结果决定。

## Risk First：机构级风控，个人可拥有

- **订单先过风控**：持仓数、单笔名义额等限制由内核强制执行，策略不能自行豁免——策略再失控，也超不出你定的边界。
- **默认先模拟**：出厂 dry，策略安装不等于启用，按账户分别控制。
- **异常可追踪**：无法归属的成交与现金异动进入告警和审计，便于核对账本。
- **可以只观察**：`--readonly` 结构性只读，连下单通道都不构造——个人也有 fail-safe。

## 从面板看到策略实际做了什么

Web 面板提供行情、订单、持仓、账本和策略管理；TUI 支持终端查看与操作。账户切换帮助你分别观察不同策略与场地的执行情况——机构级的审计视野，个人也能拥有。

<details>
<summary>查看行情面板</summary>

<img src="assets/screenshots/panel-markets.png" alt="行情面板示例：轮盘倒计时与盘口深度；截图包含账户未绑定提示" width="100%"/>

*行情页展示倒计时与盘口深度。截图中的账户未绑定提示属于配置状态，使用前需完成账户与场地绑定。*

</details>

## Trade Everywhere：一个内核，四个市场

Polymarket、Kalshi、predict.fun、PolySimulator 连接器各自验证范围见 [功能证据表](./docs/FEATURES.md)；换交易所 = 写一个扩展 crate，内核不改一行。技术细节在 [开发者文档](#developer-guide)。

交易核心与服务进程使用 Rust，策略宿主内嵌 Lua，Web 面板使用 Vue。运行预编译发行包无需另装 Node 或 Python；开发与构建依赖见下方文档。

[![CI](https://github.com/BlitzkriegBot/BlitzkriegBot/actions/workflows/ci.yml/badge.svg)](https://github.com/BlitzkriegBot/BlitzkriegBot/actions/workflows/ci.yml)
[![Security](https://github.com/BlitzkriegBot/BlitzkriegBot/actions/workflows/security.yml/badge.svg)](https://github.com/BlitzkriegBot/BlitzkriegBot/actions/workflows/security.yml)
[![Release](https://github.com/BlitzkriegBot/BlitzkriegBot/actions/workflows/release.yml/badge.svg)](https://github.com/BlitzkriegBot/BlitzkriegBot/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](./LICENSE)

<a id="quickstart"></a>

## 开始模拟

**默认推荐：闪电战机器人安装程序（交互式一键安装）**

程序会自动检测系统并安装/更新所需环境，用户只需按提示输入 `y` / `n` 即可完成安装、交互配置 `.env`（含面板凭证、主密钥、是否开启 WebUI 外部访问 `0.0.0.0:51888` 与代理）并启动系统服务：

```bash
git clone https://github.com/BlitzkriegBot/BlitzkriegBot.git
cd BlitzkriegBot
bash scripts/install.sh
```

> 安装程序内置两种模式可选：**预编译发行包（推荐，免编译）** 或 **源码编译（自动准备 Rust / Node.js 22 LTS 自动升级与重装 / 低内存 Swap）**。

<details>
<summary><b>可选方式 A / B：手动安装预编译包或手动源码构建</b></summary>

**可选方式 A：手动运行预编译发行包**

到 [Releases](https://github.com/BlitzkriegBot/BlitzkriegBot/releases) 下载对应平台（Linux x86_64 / macOS aarch64）的 `tar.gz`，解压后：

```bash
cd <解压目录>
cp .env.example .env
# 编辑 .env，填入 BLITZKRIEG_PANEL_USER 与 BLITZKRIEG_PANEL_PASSWORD（不出厂默认凭证）
bin/blitzkrieg run
```

浏览器打开 **<http://127.0.0.1:51888/panel>** 并用 `.env` 里的凭证登录。先核对运行模式为 dry，再在面板配置账户与风控（写入 SQLite `data/blitzkrieg.sqlite`）；启用前不会自动运行策略。

**可选方式 B：手动源码构建（开发者）**

```bash
git clone https://github.com/BlitzkriegBot/BlitzkriegBot.git
cd BlitzkriegBot && cargo build --release --workspace --locked
(cd ui/webapp/webui && npm ci && npm run build)   # 必需：Vue 面板产物 dist 不入库
bash scripts/install-blitzkrieg-shim.sh          # 可选：把 blitzkrieg 装进 PATH
blitzkrieg run
```

> **低配置 VPS（≤ 4 GB 内存）防编译卡死**：优先使用上方**闪电战机器人安装程序**或**预编译发行包**（免编译）。如必须手动源码编译，默认 `[profile.release]` 开启了 `lto = "fat"` + `codegen-units = 1`（链接峰值 3–6 GB 内存），请改用低内存环境变量覆盖（输出仍在 `target/release/`）：
> ```bash
> CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 CARGO_BUILD_JOBS=1 \
>   cargo build --release --locked -p blitzkrieg-launcher -p blitzkrieg-ui-panel -p polymarket-extension
> (cd ui/webapp/webui && NODE_OPTIONS="--max-old-space-size=1024" npm ci && NODE_OPTIONS="--max-old-space-size=1024" npm run build)
> ```
> 2 GB 内存机器建议同时挂载 4 GB Swap；使用 `blitzkrieg upgrade` 时在 ≤ 4 GB 内存主机上会自动启用上述低内存编译参数。

</details>

**下一步**：创建或选择策略，确认账户绑定及 dry 模式，再按账户启用。

### 后台运行与 VPS 7×24 托管

**原生后台守护**（自动脱离终端、写 `data/blitzkrieg.pid`，日志输出至 `data/logs/blitzkrieg.log` 并自动轮转）：

| 命令 | 说明 |
| :--- | :--- |
| `blitzkrieg start --mode dry` | 后台启动（检测到残留旧内核时默认报错拦截） |
| `blitzkrieg start --mode dry --replace` | 先优雅停止残留旧内核/网关再后台启动，避免 WebUI 只读接管 |
| `blitzkrieg status` | 查看网关与内核 PID/PGID、模式、运行时长与 IPC 状态 |
| `blitzkrieg logs -f -n 100` | 实时跟踪最近 100 行后台日志 |
| `blitzkrieg restart` | 沿用上次模式重启整个后台进程组（可加 `--mode live` 切换） |
| `blitzkrieg stop` | 优雅停止后台进程组与残留内核（等待 15s 后兜底强杀并清理 PID 文件） |

**VPS 7×24 系统服务托管**（Linux `systemd` / macOS `launchd` 一键装机，替代手动编写 unit 文件）：

```bash
blitzkrieg service install --mode dry --replace   # 安装并立即启动（内置 KillMode=control-group 与 LimitNOFILE=65535）
blitzkrieg service status                         # 查看系统服务状态
blitzkrieg service restart                        # 重启系统服务
blitzkrieg service uninstall                      # 停止并移除系统服务
```

> **提示**：前台 `run`、后台 `start` 与 `service` 均自动读取工作目录下的 `.env`。如 VPS 需要代理（`HTTP_PROXY` / `HTTPS_PROXY`），请写入 `.env`，不要仅在交互式终端 `export`。

<details>
<summary><b>Windows 用户：用 WSL2 安装</b>（本平台原生不支持 Windows，依赖 Unix 域套接字）</summary>

1. 管理员 PowerShell 执行 `wsl --install`，重启（老机器先确认 `wsl -l -v` 的 VERSION 是 2）。
2. Ubuntu 里装工具链：
   ```bash
   sudo apt update && sudo apt install -y build-essential pkg-config libssl-dev git curl
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
   source "$HOME/.cargo/env"
   ```
3. **代码必须放在 WSL 文件系统里**（`~` 下），不要放 `/mnt/c/...`（9P 跨盘 I/O 慢一个数量级）：
   ```bash
   git clone https://github.com/BlitzkriegBot/BlitzkriegBot.git && cd BlitzkriegBot
   cargo build --release --workspace --locked && bash scripts/install-blitzkrieg-shim.sh && blitzkrieg run
   ```
4. Windows 浏览器直接打开 `http://127.0.0.1:51888/panel`（WSL2 localhost 自动转发，`wsl hostname -I` 的内部 IP 不用）。

三个 WSL 特有坑：**`wsl --shutdown` 或最后一个 WSL 进程退出约 8 秒后会杀掉机器人**（长跑保持 Ubuntu 窗口开着，或用 Windows 任务计划执行 `wsl -e bash -lc "cd ~/BlitzkriegBot && blitzkrieg run"`）；重启电脑后需手动 `blitzkrieg run`；数据在 `\\wsl$\Ubuntu\home\<用户名>\BlitzkriegBot\data\` 可从 Windows 直接备份。内存紧张可在 `%UserProfile%\.wslconfig` 写 `[wsl2]` + `memory=4GB`。

</details>

## 安全默认与红线

- **dry 出厂默认**；唯一碰真钱的开关是 `DRY_RUN=false` / `--mode live`，且需真人明确授权——项目硬性规则。
- **`--readonly` 结构性只读**：压过一切 live 请求，连下单通道都不构造。
- **策略出厂全关**：内核 0 个启用策略；装包只是「已安装」，启用真值是「账户 × 策略」复合键。
- **密钥只走环境变量或数据库**：`.env` 被 git 忽略，绝不入库；账户凭证以 **AES-256-GCM** 密文存入 SQLite（主密钥 `BLITZKRIEG_DB_KEY` 放 `.env`，缺失 = 解密拒绝、绝不静默明文回退）；安全问题走 [`SECURITY.md`](./SECURITY.md) 私下披露。
- **数据与你自己的判断归你**：本项目按「现状」提供，不构成投资建议，不对任何损失负责。

## FAQ

**Q：我要装 Node.js 吗？** 运行预编译发行包不需要。前端开发与源码构建需要 **Node.js 22.6+ (LTS)** 和相应 npm 依赖（运行 `bash scripts/install.sh` 会在版本不匹配时自动升级或卸载旧版后重装 Node.js 22 LTS）；交易核心使用 Rust，Lua 运行时内嵌在策略宿主中。

**Q：面板打不开？** 先 `blitzkrieg stop` 再 `blitzkrieg run`（端口被旧栈占着时新栈绑不上）；地址是 `http://127.0.0.1:51888/panel`。源码克隆若尚未构建前端（`cd ui/webapp/webui && npm ci && npm run build`），`/panel` 会 fail-closed 返回 **HTTP 503**（"Panel unavailable"），不再回退内置 HTML 面板；补跑前端构建后再 `blitzkrieg stop && blitzkrieg run`（或运行 `blitzkrieg upgrade --rebuild-webui`）即可。

**Q：策略装了为什么不动？** 三道门：包在 `user_layer/strategies_lua/`（安装）→ 面板策略页按账户打开开关（启用）→ 请求了策略但一个都没加载成功时内核拒绝启动（保护）。启动日志逐包打印装载与启用状态。

**Q：数据存哪里？** 账户、风控、账本、交易与运行时状态在 SQLite（`data/blitzkrieg.sqlite`，凭证为 AES-256-GCM 密文）；历史 JSONL 文件只读留档。`blitzkrieg backup` 一键备份（每日轻量 + 周日全量）。

**Q：怎么升级？** `blitzkrieg upgrade`（构建 → 停栈 → 换装 → 起栈 → 身份校验，全自动，上一代日志轮转保留）；或 `git pull && cargo build --release --workspace --locked`。正式版本以 [Releases](https://github.com/BlitzkriegBot/BlitzkriegBot/releases) tag 为准（当前 **0.4.6**）。

**Q：能拿真钱跑吗？** 平台实现了 live 模式，但开启需真人明确授权。已有文档记录部分场地下单/撤单验证，不能等同于全部场地、成交和结算链路完成端到端验收；详见 [docs/FEATURES.md](./docs/FEATURES.md)。钱包里放你亏得起的钱，本项目不对任何损失负责。

**Q：支持 Windows 吗？** 原生不支持，唯一受支持用法是 WSL2（见上方折叠节）。

**Q：怎么彻底停掉？** `blitzkrieg stop`——面板与核心一起收，重复执行无害，只碰自己 socket 上的进程族。

## 文档导航

完整文档站按七个章节组织，建议从 [docs/getting-started.md](./docs/getting-started.md) 进入。

| 章节 | 入口 |
| --- | --- |
| 01 快速开始 | [快速开始](./docs/getting-started.md) · [术语表](./docs/glossary.md) |
| 02 核心架构与概念 | [架构与运行模型](./docs/architecture.md) · [多账户与隔离](./docs/accounts.md) · [功能与验证范围](./docs/FEATURES.md) |
| 03 策略与交易引擎 | [策略挖掘引擎](./docs/strategy-miner.md) · [智能路由](./docs/regime-detector.md) · [智能交易](./docs/smart-trading.md) · [跨所套利](./docs/arbitrage.md) · [策略编写指南](./docs/rust-core/STRATEGY_GUIDE.md) |
| 04 风控、账本与资金 | [账本与风控](./docs/risk-and-ledger.md) · [容量与权益](./docs/CAPACITY_AND_EQUITY.md) |
| 05 运维、性能与带宽 | [运行与升级](./docs/operations.md) · [延迟与带宽](./docs/latency-and-bandwidth.md) |
| 06 面板与 API | [面板与 API](./docs/panel-and-api.md) · [接口契约](./docs/rust-core/INTERFACES.md) |
| 07 更新日志与发布 | [0.4.6 发布说明](./docs/release-notes-v0.4.6.md) · [更新日志](./CHANGELOG.md) |
| 开发者补充 | [扩展开发指南](./docs/rust-core/EXTENSION_GUIDE.md) · [版本管理](./docs/VERSIONING.md) · [scripts/README.md](./scripts/README.md) · [CONTRIBUTING.md](./CONTRIBUTING.md) · [.env.example](./.env.example) |

**三大 API**（UI 框架由 `ui/` 下的 BlitzkriegUIKit 提供，含 Web 网关与 Vue 面板）：

<a id="developer-guide"></a>

<details>
<summary><b>给开发者：架构、目录、常用旗标与门禁</b></summary>

### 工作原理

```
┌──────────────────────────────┐        spawn + 生命周期托管
│  blitzkrieg 网关（Rust）      │ ───────────────────────────────┐
│  Vue 面板 · snapshot/命令 API │                                  │
│  127.0.0.1:51888             │ ◀── UDS（$TMPDIR/*.sock）        │
└──────────────────────────────┘     JSON-RPC 2.0，'\n' 分帧       │
                                            ▲                       ▼
┌───────────────────────────────────────────┴───────────────────────────┐
│              blitzkrieg-core  ──  TradingOS 的稳定内核                  │
│  engine/ome · order · position · risk · exit_policy · reconcile        │
│  strategy_engine（cdylib + Lua 热加载，内核 0 策略） · shadow/evolution │
│  hedge（跨平台两腿对冲） · kline · execution_policy                    │
│  market registry（core 市场无关，无任何交易所 SDK）                      │
└────────────────────────────────────────┬───────────────────────────────┘
                                 │ 依 feature 挂接（可换层）
                    ┌────────────┴────────────┐
                    │ extensions/*            │  polymarket / kalshi / predict.fun / polysimulator
                    └─────────────────────────┘
```

- 面板 ↔ 核心：本机 Unix 域套接字 + 换行分帧 JSON-RPC 2.0；IPC 契约唯一来源是 Rust serde 结构体（[`docs/rust-core/INTERFACES.md`](./docs/rust-core/INTERFACES.md)）。
- 市场抽象契约：`core/market_api` 的 `DataFeed` / `MarketDiscovery` / `OrderExecutor` / `MarketPlugin` trait——**Trade Everywhere 的接缝**：换交易所 = 写一个扩展 crate，内核不改一行。

### 目录结构

```
core/                  blitzkrieg_core（交易内核）· blitzkrieg_launcher（组合根）· bk_contract / market_api / data_model
extensions/*           市场：polymarket（封装 rs-clob-client-v2 + Nex 适配）/ kalshi / predictfun / polysimulator
                       数据源与通知：chainlink · notify_telegram · notify_clawbot
                       工具类插件（实现 bk_contract::ToolPlugin）：strategy_miner · onchain_pull
user_layer/            strategy_api · lua_runtime · strategies_lua（官方 Lua 策略包）· configs
ui/                    ui_kit（Web 网关）· ui_kit_panel（TUI + 单二进制启动器）· webapp/webui（WebUI，Vue 3 + Vite）
scripts/               门禁与运维脚本（零 npm 依赖）
docs/ · dev-docs/      公开文档 · 内部文档（不入库）
```

### 配置与旋钮

- 配置口径：**账户与风控在 SQLite（`data/blitzkrieg.sqlite`）**，`.env` 只留全局静态（`DRY_RUN`、面板口令、主密钥 `BLITZKRIEG_DB_KEY`、凭证 fallback）。配置优先级：**命令行参数 > `BK_*` 环境变量 > 代码默认值**（`user_layer/configs/*.toml` 已退休，#967 / #1189）；启动时每个非默认值打印 `key=value (source)`；未知键逐个告警，绝不静默忽略。
- 常用旗标：`--mode dry|live` · `--readonly` · `--engine --feed-ws` · `--assets BTC,ETH,SOL,XRP` · `--round-sec 900 --min-time-left 180` · `--max-positions 2 --max-order-notional 6` · `--seed-balance 1000` · `--socket <path>` · `--enable/disable-strategy` · `--replay`。全表见 `blitzkrieg --help` 与 [`docs/rust-core/ARCHITECTURE.md`](./docs/rust-core/ARCHITECTURE.md)。
- 服务器部署：`BLITZKRIEG_PANEL_ADDR=0.0.0.0:51888`（凭据必需；跨站一律 403）。

### 本地验收门禁（提交前必须全绿）

```bash
cargo build --release --workspace --locked && cargo test --workspace --locked --features blitzkrieg-core/test-support
node scripts/cycle-check.mjs          # 订单链端到端：挂单 → 成交 → 持仓 → 重估
node scripts/core-parity.mjs          # 核心 dry/live 双核对拍
bash scripts/secret-scan.sh           # 零依赖密钥扫描
cd ui/webapp/webui && npm run check:all   # 面板前端检查
```

（`--features blitzkrieg-core/test-support`：集成测试要驱动内核的测试钝
mutator，#825 起该 feature 不再在 default 里——release 构建照旧走 default 面。）

### 分支与版本

`main` 仅经 PR 合入（全绿检查）；版本唯一事实来源是根 `Cargo.toml` 的 `version`（当前 **0.4.6**），tag `v<version>` 由 Release 工作流构建双平台资产，同一 tag 永不覆盖。详见 [`docs/VERSIONING.md`](./docs/VERSIONING.md)。

</details>

## 许可证

[MIT](./LICENSE) © 2026 BlitzkriegBot contributors (ceer-quant)。欢迎贡献：请先读 [`CONTRIBUTING.md`](./CONTRIBUTING.md)。

---

**再次提醒**：预测市场交易有真实资金风险。本项目按「现状」提供，仅供学习与研究——默认 dry 模拟，请勿在未经充分测试与明确授权的情况下接入真实资金。

---

**BlitzkriegBot — Build Once, Trade Everywhere.** 市场可以变化，策略可以迭代，你的交易内核永远稳定可靠。
