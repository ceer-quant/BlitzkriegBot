---
title: 运行与升级
description: 日常启动、数据目录、版本查看、配置迁移和升级时要注意的安全默认。
outline: [2, 3]
---

# 运行与升级

> **这页解决什么**：把机器人当作一套要长期跑的系统来维护。
> **适合谁**：已经能启动面板，需要关心数据、升级和配置的人。
> **读完你能做什么**：按默认 dry 模式运行，知道数据在哪、升级时什么不能丢，以及出问题先看哪些门禁。

## 启动与模式

首次部署推荐运行 `bash scripts/install.sh` 完成环境检查与 `.env` 交互配置（含是否开启 WebUI 外部访问 `0.0.0.0:51888`）。日常启动：

```bash
blitzkrieg run
```

工作目录里需要有 `.env`（由安装器生成或从 `.env.example` 复制）。启动后面板默认在 [http://127.0.0.1:51888/panel](http://127.0.0.1:51888/panel)（开启外部访问时监听 `0.0.0.0:51888`）。

| 模式 | 如何进入 | 含义 |
|---|---|---|
| dry | 出厂默认 | 模拟交易，不向真实场地发送会动用真钱的订单 |
| live | 你明确设置 `DRY_RUN=false` 或 `--mode live` | 实盘。本页不演示打开它 |
| readonly | `--readonly` | 结构性只读，连下单通道都不构造 |

查看版本用 `blitzkrieg version`（以及面板设置页里的版本信息）。版本号的唯一人工来源是仓库根目录 `Cargo.toml` 的 `[workspace.package].version`，当前发布线是 **0.4.6**。完整设计见附录里的 [版本管理体系](/VERSIONING)。

## 数据放在哪里

运行数据默认在工作目录的 `data/` 下（SQLite 账本、日志和相关状态）。升级、备份或搬家时，先复制 `data/`，不要在没有备份的情况下删除。

`.env` 被 git 忽略，凭证不要入库。账户凭证在数据库里加密存放，主密钥通过环境变量提供；缺失时应当拒绝解密，而不是静默退回明文。

## 升级

源码部署的官方升级路径是 `scripts/upgrade.sh`（装了 shim 后就是 `blitzkrieg upgrade`）。它按固定流水线执行：fetch 源 → 在 `target/bk-main-build` 里构建 → 本地门禁 → 暂存并报告漂移 → 停栈 → 换装并校验 → 起栈并验证身份；失败会自动回到上一代。完整教程见 [升级（官方路径）](/upgrade)。

先预检，再真升级：

```bash
sh scripts/upgrade.sh --check   # 构建 + 门禁 + 暂存，不动线上栈
sh scripts/upgrade.sh           # 停机、换装、起栈、身份校验，失败自动回滚
```

几个要点：

- 升级**不备份 `data/`**，也**不改写 `.env`**。需要数据保险时先跑 `blitzkrieg backup`（或 `blitzkrieg backup --light`），并用 `blitzkrieg backup --status` 确认正常。
- 一次发布不只换二进制：还会同步策略 cdylib 和 Vue 面板 `ui/webapp/webui/dist`；策略 cdylib/Lua 包要纳入时用 `--full`，强制清空重建前端产物用 `--rebuild-webui`（或 `--force-webui`），全量工作区编译/全量核心门禁用 `--full-workspace` / `--full-gate`，怀疑缓存损坏时用 `--clean`。
- 替换前的版本保存在 `target/rollback-<ts>`（保留三份）；新内核在 `BLITZKRIEG_UPGRADE_DEADLINE`（默认 120 秒）内没有通过 `.core-lock` 身份校验就自动恢复。
- 升级期间不要手工改 `target/release`，也不要删除 `target/bk-main-build`。

发版前建议先读[更新日志](/changelog)与当前[发布说明](/release-notes-v0.4.6)；从旧配置迁到「以 `.env` 为配置真值」的历史说明见[配置迁移](/ENV_MIGRATION)。

## 建议的观察期

第一次启用或大改参数之后，先按 [72 小时 dry-run 清单](/soak-72h) 观察，再考虑任何实盘计划。实盘小资金的配置清单见 [100 USDC 实盘配置](/live-100u)，仍然需要你本人授权。

## 门禁

开发者和准备发版的人，在提交或发布前应跑本地等价 CI：

```bash
bash scripts/ci-local.sh
```

它覆盖契约、测试、格式、clippy、版本守卫和面板检查等。文档站可在 `docs/` 下用 `npm run build` 单独构建。脚本手册见仓库 `scripts/README.md`。
