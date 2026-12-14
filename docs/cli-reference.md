---
title: 常用命令与脚本
description: 面向使用者的 blitzkrieg 命令面与运维脚本速查，每条命令都对应仓库里的真实实现。
outline: [2, 3]
---

# 常用命令与脚本

> **这页解决什么**：把日常真正会用到的命令集中到一页，避免去读开发者向的 `scripts/README.md`。
> **适合谁**：已经能用 `blitzkrieg run` 起栈，接下来要做后台托管、备份、观察和升级的人。
> **读完你能做什么**：查到每个 verb / flag / 脚本的真实用法、默认值和退出码，并知道哪些动作有破坏性前提。

## 1. 统一入口 `blitzkrieg`

首次装机推荐直接运行交互式安装程序（自动检测/安装环境、拉取发行包或编译源码、交互式配置 `.env` 含 `BLITZKRIEG_PANEL_ADDR=0.0.0.0:51888` 外部访问开关并安装 `blitzkrieg` 命令）：

```bash
bash scripts/install.sh
```

所有命令都走同一个二进制（源码构建后是 `target/release/blitzkrieg`）。如仅需单独安装 shim，可执行：

```bash
bash scripts/install-blitzkrieg-shim.sh
```

shim 会记住它生成时所在的 checkout，所以不会因为目录变化而跑到旧代码。安装目录按 PATH 命中顺序从 `~/.local/bin`、`/opt/homebrew/bin`、`/usr/local/bin` 中选第一个，可用 `BLITZKRIEG_SHIM_DIR` 覆盖。shim 还额外拦截两个 verb：`backup` 转给 `scripts/data-backup-cli.sh`，`upgrade` 转给 `scripts/upgrade.sh`；其余 verb 原样转给二进制。因此 **`blitzkrieg backup` / `blitzkrieg upgrade` 只有装了 shim 才存在**。

| verb | 作用 |
|---|---|
| `run`（默认） | 前台同时起内核和 UI；用 `--web` / `--tui` 选择面板 |
| `start` | 后台托管：`setsid` 脱离终端，PID 写 `data/blitzkrieg.pid`，日志写 `data/logs/blitzkrieg.log` |
| `stop` | 停止 PID 记录里的整个进程组，并等内核退出（宽限 15 秒） |
| `restart` | 先 `stop` 再 `start`（带 `--replace` 语义） |
| `status` | 打印 PID / PGID / 模式 / uptime / socket / IPC 状态 |
| `logs` | 看后台日志；`-f/--follow` 跟随，`-n/--lines N` 指定行数（默认 100） |
| `service` | 系统服务：`install [--mode dry\|live] [--replace]`、`uninstall`、`status`、`restart` |
| `core` | 只跑交易内核 |
| `tui [--attach]` | 终端面板；`--attach` 只观察已运行的内核，不启停 |
| `web` | 只跑网关 / 浏览器面板，不自动起内核 |
| `net-check` | 让内核对每条行情 / 下单网络路径做只读探测；`--json` 供脚本消费 |
| `doctor` | 读运行中内核的环境探针（时钟偏移、feed 健康、现货新鲜度、K 线丢包、账户切换） |
| `version` | 打印版本 / git hash / 构建日期 / target；`--json`、`--core`（问运行中的内核）、`--socket` |
| `update` | `--check` 查更新（只读）；`--install` 尚未提供，会以退出码 1 结束并提示改用 `blitzkrieg upgrade` |
| `backup` | **shim 提供**：`data/` 备份，见 §5 |
| `upgrade` | **shim 提供**：官方升级流水线，见 §6 |
| `help` | 帮助文本 |

未知 flag 或未知子命令 **不会静默降级**：打印错误并以退出码 2 结束，避免拼错的安全参数悄悄起栈。

## 2. 常用 flag

以下 flag 适用于 `blitzkrieg` / `blitzkrieg run` / `blitzkrieg core`：

| flag | 含义 |
|---|---|
| `--socket <path>` | 内核 UDS 路径；默认 `$TMPDIR/blitzkrieg-core-$USER.sock` |
| `--mode <dry\|live>` | 交易模式；只接受这两个值。默认取 `.env` 的 `DRY_RUN`，最后回落 dry |
| `--readonly` | 结构性只读：连下单通道都不构造，优先级高于 live |
| `--assets <list>` | 资产列表，默认 `BTC,ETH,SOL,XRP` |
| `--tick-ms <N>` | 引擎 tick 间隔，默认 10 ms |
| `--seed-balance <N>` | dry 初始资金，默认 1000；**显式传入时压过 `BK_SEED_BALANCE`** |
| `--max-order-notional <N>` | 单笔名义额上限 |
| `--round-sec <N>` | 轮次时长（秒），默认 900，压过 `HFT_ROUND_SEC` |
| `--min-round-age <N>` / `--min-time-left <N>` | 进场的最小轮龄 / 最小剩余秒数 |
| `--max-positions <N>` | 并发持仓上限，默认 2 |
| `--min-shares <N>` / `--max-shares <N>` | 下单股数区间，默认 10 / 10 |
| `--addr <ip:port>` | 面板监听地址，默认 `127.0.0.1:51888`；`BLITZKRIEG_PANEL_ADDR` 可覆盖 |
| `--allowed-origin <url>` | 额外允许的面板来源，可重复；也可用逗号分隔的 `BLITZKRIEG_ALLOWED_ORIGINS` |
| `--tui` / `-tui` / `--web` | 选择终端面板或浏览器面板（默认 web） |
| `--interval-ms <N>` | TUI 快照刷新间隔，默认 1000 |
| `--manage` / `--no-lifecycle` / `--attach` | 拥有内核 / 关闭进程监督（只接管）/ 只附加不启动；`--manage` 与 `--attach` 互斥 |

启动参数与 `.env` 的优先级是 **CLI flag > `BK_*` / `HFT_*` 环境变量 > 编译默认值**。launcher 会自读当前目录的 `.env`，但进程环境里已有的值永远赢。`.env` 缺失时，运行栈会自动创建一份（随机面板用户名 / 密码、随机 `BLITZKRIEG_DB_KEY`，权限 0600），密码不会打印到终端。

## 3. 后台与系统服务

```bash
blitzkrieg start --mode dry          # 后台起栈
blitzkrieg status                    # 看 PID / 模式 / IPC
blitzkrieg logs -f                   # 跟随日志
blitzkrieg logs -n 300               # 最近 300 行
blitzkrieg restart                   # 停止后重新拉起
blitzkrieg stop                      # 整组停止
```

`start` 发现 PID 或 socket 已被占用时会拒绝启动；传 `--replace` 才会先优雅收掉旧进程组。日志按 10 MiB 轮转、保留 3 份。

VPS 长期托管用系统服务：

```bash
blitzkrieg service install --mode dry --replace
blitzkrieg service status
blitzkrieg service restart
blitzkrieg service uninstall
```

- Linux：root 写 `/etc/systemd/system/blitzkrieg.service`，非 root 写 `~/.config/systemd/user/blitzkrieg.service`；单元内置 `Restart=on-failure`、`KillMode=control-group`、`TimeoutStopSec=15`、`LimitNOFILE=65535`。
- macOS：写 `~/Library/LaunchAgents/com.blitzkrieg.bot.plist`，`KeepAlive` 常驻。
- 后台守护和系统服务都读工作目录的 `.env`，不继承交互式 shell 里临时 `export` 的变量；代理要写进 `.env`。

## 4. 诊断

```bash
blitzkrieg net-check            # 只读探测所有网络路径
blitzkrieg net-check --json     # 脚本消费；0 全通过 / 1 有失败 / 2 没有内核应答
blitzkrieg doctor               # 环境探针：时钟、feed、现货、K 线、账户切换
blitzkrieg doctor --json        # 0 在容差内 / 1 有需要关注的结果 / 2 没有内核应答
blitzkrieg version              # 当前二进制
blitzkrieg version --json --core  # 问运行中的内核，核对是否同一构建
blitzkrieg update --check       # 只读查发布源
```

排查顺序建议：`status` 看栈是否活着 → `doctor` 判断是场地、主机还是自己的问题 → `net-check` 看具体链路。健康检查脚本见 §7。

## 5. 数据备份

通过 shim 调用（也可直接跑 `scripts/data-backup-cli.sh`）：

| 命令 | 行为 |
|---|---|
| `blitzkrieg backup` | 全量备份 `data/`（含 archive），保留最新 4 份 |
| `blitzkrieg backup --light` | 轻量备份：跳过 `archive/`，保留最新 7 份 |
| `blitzkrieg backup --list` | 列出已有备份，最新在前 |
| `blitzkrieg backup --verify` | 校验最新全量备份；可跟目录 `--verify <dir>` |
| `blitzkrieg backup --status` | 一行显示两层各自最新备份的新鲜度与最后一次自动尝试；某层过期或调度器失败时退出 1 |
| `blitzkrieg backup --status --quiet` | 机器可读形式 |

默认目的地是 `/Volumes/Hard Disk/BlitzkriegBotBackup`（`BLITZKRIEG_BACKUP_DIR` 覆盖），`light/` 与 `full/` 分开存放、各自按保留数裁剪。`BK_REPO_ROOT` 可指向别的 checkout。

要让它自动跑：

```bash
bash scripts/data-backup-install.sh              # macOS launchd：每天 04:00 light、周日 04:30 full
bash scripts/data-backup-install.sh --no-verify  # 跳过安装后的探测
bash scripts/data-backup-install.sh --uninstall
bash scripts/data-backup-loop.sh start           # 无 launchd 的替代：常驻循环，同样的时刻表
bash scripts/data-backup-loop.sh start --once    # 立即跑一次 light 后退出
bash scripts/data-backup-loop.sh status
bash scripts/data-backup-loop.sh stop
```

launchd 路线在 macOS 上需要给 `/bin/sh` 授予 Full Disk Access，否则每次计划任务都会被 TCC 拒绝；常驻循环不需要改安全姿态，但**不跨重启存活**。升级过程本身不备份 `data/`，所以升级前先跑一次 `blitzkrieg backup`。

## 6. 升级

```bash
blitzkrieg upgrade --check   # 只做步骤 0–4：拉源、构建、门禁、暂存并报告差异
blitzkrieg upgrade           # 停机、换装、起栈、身份校验；失败自动回滚
blitzkrieg upgrade --full    # 一并纳入策略 cdylib 与 Lua 包
blitzkrieg upgrade --clean   # 冷构建
```

相关环境变量：`BLITZKRIEG_UPGRADE_REMOTE_URL`（默认 GitHub 镜像）、`BLITZKRIEG_UPGRADE_SOURCE`（默认 `main`）、`BLITZKRIEG_UPGRADE_DEADLINE`（默认 120 秒身份校验窗口）。替换前的文件保存在 `target/rollback-<ts>`（保留 3 份），构建工作树是 `target/bk-main-build`（不要删除）。升级**不备份 `data/`**，也**不改写 `.env`**。

## 7. 观察与验收

72 小时 dry-run 预检与打分（`--trades` 现在必须显式给）：

```bash
node scripts/soak-72h-check.mjs --self-test
node scripts/soak-72h-check.mjs --preflight
node scripts/soak-72h-check.mjs --trades path/to/trades.jsonl
```

健康检查与采样：

```bash
scripts/soak-health.sh --quiet        # 零 token；0 健康 / 1 异常 / 2 不在仓库根
scripts/soak-health-loop.sh --interval-sec 1800   # 常驻；异常写 data/soak/HEALTH_ALERT
scripts/soak-resident.sh start        # 同时拉起 health loop 与 soak monitor
scripts/soak-resident.sh status
scripts/soak-resident.sh stop
node scripts/soak-monitor.mjs --hours 12          # 有限窗口，到时退出 0
node scripts/soak-monitor.mjs --forever --interval-sec 600  # 常驻
```

单轮实时观察（强制 DRY；若进程环境里 `DRY_RUN=false`，不加 `--force` 会拒绝运行）：

```bash
node scripts/dry-observe.mjs --assets BTC,ETH --duration-sec 900 --strategy <name>
```

按策略出报表（只读；`--trades` 必填，缺省会以退出码 1 拒绝）：

```bash
node scripts/dryrun-report.mjs --trades path/to/trades.jsonl --days 7 --json
```

实盘前的只读预检：

```bash
node scripts/live-100u-preflight.mjs --self-test
node scripts/live-100u-preflight.mjs --config
POLYMARKET_FUNDER_ADDRESS=0x... node scripts/live-100u-preflight.mjs --chain
```

`--chain` 还会读可选的 `POLYGON_RPC_URL`（默认公共 RPC）。预检不签名、不读私钥、不启停下单进程。

## 8. 开发与发版

```bash
bash scripts/ci-local.sh                         # 本地复刻 CI 的 23 个步骤
node scripts/package-release.mjs --out <dir>     # 组装发行包并检查 500 MB 上限
node scripts/package-release.mjs --out <dir> --keep
bash scripts/migrate-config-to-env.sh [ROOT]     # 迁移旧 TOML 配置到 .env；ROOT 可指向演练目录
```

打包脚本会**先删除 `--out` 目录再打包**，只接受 scratch 目录或仓库 `target/` 下的路径；不要指向源码树。

## 相关页面

- [快速开始](/getting-started)
- [运行与升级](/operations)
- [72 小时 dry-run 清单](/soak-72h)
- [100 USDC 实盘配置](/live-100u)
- [配置迁移](/ENV_MIGRATION)
