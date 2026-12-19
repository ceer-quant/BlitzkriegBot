---
title: 快速开始
description: 在本机以 dry 模拟模式启动 BlitzkriegBot，打开面板并看懂下一步该读哪一章。
outline: [2, 3]
---

# 快速开始

> **这页解决什么**：把 BlitzkriegBot 在本机跑起来，打开控制面板。
> **适合谁**：第一次接触本项目的使用者与开发者。
> **读完你能做什么**：以默认的 dry（模拟）模式启动，在浏览器里登录面板，并知道下一章该读什么。

::: warning 安全默认
出厂默认是 **dry 模拟**。唯一会碰到真钱的开关是 `DRY_RUN=false` 或 `--mode live`，必须由你本人明确授权。本文只演示模拟启动，不会指导你打开实盘。
:::

## 文档怎么读

本站按七个章节组织，建议按这个顺序：

1. [快速开始](/getting-started)（本页）→ [术语表](/glossary)
2. [架构与运行模型](/architecture) → [多账户与隔离](/accounts)
3. 策略：[late_favorite](/late-favorite)、[智能交易](/smart-trading)、[跨所套利](/arbitrage)
4. [账本与风控](/risk-and-ledger)
5. [运行与升级](/operations)、[延迟与带宽](/latency-and-bandwidth)
6. [面板与 API](/panel-and-api)
7. [更新日志](/changelog)

约定：提示块使用 VitePress 的 `tip` / `warning` / `info` / `danger`；第一次出现的术语尽量链到[术语表](/glossary)；研究报告、RFC 和验收矩阵在[附录](/FEATURES)之外单独收进侧栏「附录」，不进入主线。

## 1. 闪电战机器人安装程序（默认推荐）

首次安装或在新服务器上部署，推荐直接运行交互式安装程序 `scripts/install.sh`。程序会自动检测系统环境并按需安装/更新依赖，全程只需按提示输入 `y` / `n`（回车即选默认值）即可完成：

```bash
git clone https://github.com/BlitzkriegBot/BlitzkriegBot.git
cd BlitzkriegBot
bash scripts/install.sh
```

安装程序会自动完成以下步骤：

1. **系统与环境自动准备**：检测 Linux `x86_64` / macOS Apple Silicon / WSL2，自动检查并提示安装或更新缺少的工具（`curl`、`tar`、`openssl`、`git`、Rust、**Node.js 22.6+ LTS**——若检测到旧版如 v18/v20 会自动通过 `nvm` 或卸载旧版包后经 NodeSource 22.x 重装），并在 ≤ 4 GB 内存的 Linux VPS 上提示挂载 4 GB Swap、自动开启低内存编译参数。
2. **选择安装方式**：
   - **[1] 预编译发行包（推荐）**：自动拉取最新 Release 压缩包并校验 SHA256，免编译、无需 Rust / Node.js，保留已有 `data/` 与 `.env`。
   - **[2] 源码编译安装**：自动编译 Rust 工作区与 Vue WebUI（`ui/webapp/webui`），并可选安装全局 `blitzkrieg` 命令。
3. **交互式配置 `.env`**：
   - 保持安全默认 `DRY_RUN=true`，自动生成 32 字节加密主密钥 `BLITZKRIEG_DB_KEY` 与面板登录凭证（支持自动随机或手动输入）。
   - **询问是否开启 WebUI 外部访问**：选 `y` 将 `BLITZKRIEG_PANEL_ADDR` 设为 `0.0.0.0:51888`（适合云服务器远程访问，需放行安全组 51888 端口）；选 `n` 保持仅本机回环 `127.0.0.1:51888`。
   - 按需配置网络代理（`HTTP_PROXY` / `HTTPS_PROXY`），并自动设置 `.env` 权限为 `0600`。
4. **一键托管启动**：可选直接安装为 7×24 系统服务（`blitzkrieg service install --mode dry --replace`）或后台启动。

::: tip 小提示
安装完成后，本地访问打开 [http://127.0.0.1:51888/panel](http://127.0.0.1:51888/panel)；若开启了外部访问，则通过服务器 IP 的 `51888` 端口 `/panel` 路径登录。
:::

## 2. 可选方式 A：手动安装预编译发行包

到项目 Releases 下载对应平台（Linux x86_64 / macOS aarch64）的 `tar.gz`，解压后：

```bash
cd <解压目录>
cp .env.example .env
# 编辑 .env，设置面板登录用户名和密码（没有出厂默认凭证）
bin/blitzkrieg run
```

浏览器打开 [http://127.0.0.1:51888/panel](http://127.0.0.1:51888/panel)，用 `.env` 里的面板凭证登录。先确认运行模式是 **dry**，再在面板里配置账户与风控。策略安装后默认关闭，不会自动跑。

预编译包不需要安装 Node.js。

## 3. 可选方式 B：手动从源码构建

需要：Rust 工具链（建议 rustc 1.85+）、**Node.js 22.6+ (LTS)**（用于构建 Vite 7 面板与运行门禁脚本）。

```bash
git clone https://github.com/BlitzkriegBot/BlitzkriegBot.git
cd BlitzkriegBot
cargo build --release --workspace --locked
(cd ui/webapp/webui && npm ci && npm run build)   # 必需：Vue 面板产物 dist 不入库
# 可选：bash scripts/install-blitzkrieg-shim.sh
blitzkrieg run
# 若未安装 shim，使用：./target/release/blitzkrieg run
```

::: tip 为什么必须构建面板
`ui/webapp/webui/dist/` 不进入版本库。跳过 `npm run build` 时，`/panel` 会 fail-closed 返回 **HTTP 503**（"Panel unavailable"），不再回退内置 HTML 面板；补跑前端构建后再重启即可。
:::

::: tip 低配置 VPS（≤ 4 GB 内存）编译防卡死
1H2G / 2H2G 等小内存 VPS 优先使用**闪电战机器人安装程序**或上方**预编译发行包**（零编译，10 秒启动）。若必须源码构建，根 `Cargo.toml` 的 `[profile.release]` 默认开启 `lto = "fat"` + `codegen-units = 1`，链接阶段峰值内存可达 3–6 GB，极易触发 Swap 抖动卡死或 OOM。可通过 Cargo 环境变量关闭 fat-LTO 并限制并发（产物路径仍为 `target/release/`）：

```bash
CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 CARGO_BUILD_JOBS=1 \
  cargo build --release --locked -p blitzkrieg-launcher -p blitzkrieg-ui-panel -p polymarket-extension
(cd ui/webapp/webui && NODE_OPTIONS="--max-old-space-size=1024" npm ci && NODE_OPTIONS="--max-old-space-size=1024" npm run build)
```

若内存 ≤ 2 GB 且尚未配置 Swap，建议先补挂 4 GB Swap（`sudo fallocate -l 4G /swapfile && sudo chmod 600 /swapfile && sudo mkswap /swapfile && sudo swapon /swapfile`）。后续用 `blitzkrieg upgrade` 升级时，脚本会自动识别 ≤ 4 GB 内存主机并启用低内存构建。
:::

把 `.env.example` 复制为 `.env` 后再启动。不要在不了解含义的情况下把 `DRY_RUN` 改成 `false`。

::: tip `.env` 也可以自动生成
如果当前目录没有 `.env`，`blitzkrieg run` / `start` / `restart`（以及裸 flag 启动）会自动创建一份：随机生成面板用户名（`bk_panel_<8 位>`）、24 位密码和 base64 的 32 字节 `BLITZKRIEG_DB_KEY`，权限设为 0600，并且**不会把密码打印到终端**。要用自己的凭证，就在首次启动前先放好 `.env`；已有但不完整的 `.env` 只会告警，不会被改写。`BLITZKRIEG_DB_KEY` 是账户凭证的加密主密钥，务必单独备份。
:::

启动参数与 `.env` 的优先级是 **CLI flag > `BK_*` / `HFT_*` 环境变量 > 编译默认值**；launcher 自读当前目录的 `.env`，但进程环境里已有的值永远赢。完整命令面见[常用命令与脚本](/cli-reference)。

## 4. 登录之后先做什么

1. 在总览页确认模式是 dry，版本是当前构建。
2. 在设置里创建或选择账户，绑定场地（venue），核对风控限额。
3. 在策略页按「账户 × 策略」启用，而不是以为「安装了就在跑」。
4. 到行情页确认盘口和倒计时在更新。

更细的面板说明见 [面板与 API](/panel-and-api)。

## 5. 后台运行与 VPS 7×24 托管

- **本地/终端轻量后台**：使用 `blitzkrieg start --mode dry` 脱离终端运行，日志默认写入 `data/logs/blitzkrieg.log`（超过 10 MB 自动轮转），配合 `blitzkrieg status`、`blitzkrieg logs -f`、`blitzkrieg restart`、`blitzkrieg stop` 管理。
- **VPS 一键系统服务**：执行 `blitzkrieg service install --mode dry --replace` 自动生成并启用系统服务（Linux 写入 `/etc/systemd/system/blitzkrieg.service` 或 `~/.config/systemd/user/blitzkrieg.service`，macOS 写入 `~/Library/LaunchAgents/com.blitzkrieg.bot.plist`），内置 `After=network-online.target`、`KillMode=control-group`、`TimeoutStopSec=15` 与 `LimitNOFILE=65535`。
- **`--replace` 的作用**：启动或装机前若检测到机器上仍有旧内核占着 IPC socket，默认会直接报错；传入 `--replace` 会先优雅收掉旧进程组再拉起新内核，避免 WebUI 出现“内核由其他进程启动，本网关只接管读取”的只读状态。
- **代理与环境变量**：后台守护与系统服务均自动读取工作目录下的 `.env`，不会继承交互式 shell 里临时 `export` 的变量；如需代理，请将 `HTTP_PROXY` / `HTTPS_PROXY` 写入 `.env`。
- **先做数据备份**：`blitzkrieg backup` 全量备份 `data/`（保留 4 份），`--light` 跳过 archive（保留 7 份），`--status` 检查新鲜度；自动调度见[常用命令与脚本](/cli-reference)的备份一节。

## 5.5 体检与版本

```bash
blitzkrieg status          # 栈是否活着、什么模式
blitzkrieg version         # 当前二进制；加 --core 问运行中的内核
blitzkrieg doctor          # 时钟偏移、feed 健康、现货新鲜度、K 线丢包
blitzkrieg net-check       # 只读探测各条网络路径
```

`doctor` 和 `net-check` 都支持 `--json`，适合脚本或值班检查。诊断结果先判断「是场地、主机、还是我们」，再决定要不要重启。

::: info 网络连通与策略回测前提
- 连接 Polymarket / Kalshi / Binance 行情与下单接口需要可达的网络环境（如需代理请将 `HTTP_PROXY` / `HTTPS_PROXY` 写入 `.env`），请先运行 `blitzkrieg net-check` 确认全部路径通过。
- 评估仓库 `user_layer/strategies_lua/` 下的现役 11 套 5m 策略时，请务必使用官方 **Stone 回测引擎（`blitzkrieg-core --backtest`）** 与真实 **5 分钟（`300s`）** 盘口归档，不要在缺少 Rust/内核环境的情况下拿过期 15m 测试夹具或手写脚本替代内核回测。详见 [策略库总览（11 套现役策略池）](/strategies/) 与 [西蒙斯策略挖掘引擎](/strategy-miner)。
:::

## 6. Windows（仅 WSL2）

本项目不提供原生 Windows 运行时，依赖 Unix 域套接字。请在 WSL2 的 Linux 文件系统里构建（不要放在 `/mnt/c/...`）。Windows 浏览器可直接打开 `http://127.0.0.1:51888/panel`。注意：最后一个 WSL 进程退出后，大约 8 秒会杀掉仍在 WSL 里跑的机器人，长跑时请保持发行版会话或改用任务计划拉起。

## 出问题怎么办

- 编译失败：先看 [已知缺口](/KNOWN_ISSUES) 是否已有记录。
- 面板打不开：确认进程仍在跑，地址是 `127.0.0.1:51888/panel`，且 `.env` 里已经设置了面板用户名和密码。
- `/panel` 界面明显不是完整 Vue 面板：补做 `ui/webapp/webui` 的 `npm ci && npm run build`。
- 启动后看不到行情：先确认账户已绑定场地，跑 `blitzkrieg doctor` 看是场地还是本机网络，再看 [运行与升级](/operations)。
- 不知道某个命令或脚本怎么用：[常用命令与脚本](/cli-reference)按场景列了 verb、flag 和默认值。

## 下一步

- 看懂页面上的数字：[术语表](/glossary)
- 理解内核如何分层：[架构与运行模型](/architecture)
- 准备启用第一套策略：[late_favorite](/late-favorite)
- 日常命令速查：[常用命令与脚本](/cli-reference)
