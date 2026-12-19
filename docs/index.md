---
layout: page
sidebar: false
aside: false
pageClass: bb-landing
title: BlitzkriegBot
description: 独立交易者的 TradingOS —— Market-Agnostic Core、Risk-First Engine、Order Flow Engine。
---

<section class="bb-hero">
  <div class="bb-hero-copy">
    <p class="bb-eyebrow">TradingOS for independent traders</p>
    <h1 class="bb-hero-title">BlitzkriegBot</h1>
    <p class="bb-hero-tag">独立交易者的 TradingOS</p>
    <p class="bb-hero-slogan">Build Once, Trade Everywhere.</p>
    <p class="bb-hero-pitch">不是又一个量化框架。Market-Agnostic Core、Risk-First Engine 与 Order Flow Engine 拼在一起，让个人交易者拥有机构级的交易基础设施。</p>
    <div class="bb-actions">
      <a class="bb-btn bb-btn-brand" href="./getting-started">立即开始</a>
      <a class="bb-btn" href="#docs-chapters">阅读文档</a>
      <a class="bb-btn" href="#architecture">查看架构</a>
      <a class="bb-btn" href="https://github.com/BlitzkriegBot/BlitzkriegBot" target="_blank" rel="noreferrer">GitHub</a>
    </div>
  </div>
  <div class="bb-hero-shot">
    <figure class="bb-shot">
      <img src="./screenshots/panel-blueprint.png" alt="BlitzkriegBot 控制面板：Blueprint 运行视图" loading="lazy" />
      <figcaption>真实运行画面 · Blueprint 面板</figcaption>
    </figure>
  </div>
</section>

<section class="bb-sec" id="v046-highlights">
  <p class="bb-eyebrow">New in v0.4.6 · 旗舰实盘升级</p>
  <h2 class="bb-h2">v0.4.6 核心卖点 · 为真实盘口与低配 VPS 锻造</h2>
  <p class="bb-lede">255 个 PR、722 次提交。从「智能合成对冲止损 + 洗盘/逆共识/重仓分级风控」到「11 套 l2-delay 验真正交 Maker 与微波动路由 v2」、从「4 舱资金隔离与 2H2G 高性能内核」到「链上自动 Redeem/Merge 与做市自愈闭环」，每一刀都直指实盘真实摩擦与回撤根因。</p>
  <div class="bb-bento">
    <article class="bb-bento-card bb-bento-hero-stat is-accent bb-span-5">
      <span class="bb-bento-kicker">Smart Synthetic Hedge-Exit · S4c</span>
      <div class="bb-bento-metric">对冲止损</div>
      <h3>合成对冲止损 + 三道自适应风控</h3>
      <p>急跌时实时对比直接卖出与买入对侧合成 <code>$1.00</code> 结算，择优对冲并自动链上 Merge（含 <code>5c</code> 冲击 / <code>$1.38</code> 成本封顶）；叠加 0% 费率盈利对冲 Maker、洗盘止损棘轮、跨资产逆共识护盾与重仓分级止损 S4c。</p>
    </article>
    <article class="bb-bento-card bb-bento-feature bb-span-7">
      <div class="bb-bento-head">
        <div>
          <span class="bb-bento-kicker">Micro-Vol v2 · 6 Patterns · 11 Orthogonal Makers</span>
          <h3>11 套 l2-delay 验真正交 Maker 与微波动路由 v2</h3>
        </div>
        <a class="bb-bento-link" href="./regime-detector">形态与路由 →</a>
      </div>
      <p>在宏观 4 态下叠加 3 分钟微波动分层（<code>18/28 bps</code>）与 6 大微观形态实时识别，<code>Panic / Unsure</code> 严格 fail-closed 空池；策略库收敛为 11 套 OOS 验真纯 Maker，并接入 L2 深度/点差/逆向 OBI 门与洗盘/零共识否决。</p>
      <div class="bb-bento-chips">
        <span>11 正交 Maker 池</span>
        <span>微波动路由 v2</span>
        <span>L2 质量 + 4 舱隔离</span>
      </div>
    </article>
    <article class="bb-bento-card bb-bento-feature bb-span-7">
      <div class="bb-bento-head">
        <div>
          <span class="bb-bento-kicker">2H2G Kernel Refactor &amp; On-Chain Automation</span>
          <h3>2H2G 高性能内核重构 &amp; Gnosis Safe 链上自动 Redeem/Merge</h3>
        </div>
        <a class="bb-bento-link" href="./release-notes-v0.4.6">0.4.6 发布说明 →</a>
      </div>
      <p>热路径卸载、异步 Intent 落盘、盘口合并与 40ms 撤单快速通道，让 2 核 2G 低配 VPS 也能稳跑实盘；Polymarket 原子批量/全撤单与 1-of-1 Gnosis Safe 串行 Nonce 无人值守自动 Redeem/Merge 全面就绪。</p>
      <div class="bb-bento-chips">
        <span>2H2G 低配稳跑</span>
        <span>40ms 撤单快通道</span>
        <span>Gnosis Safe 自动 Redeem/Merge</span>
      </div>
    </article>
    <article class="bb-bento-card bb-span-5">
      <span class="bb-bento-kicker">Slow-MM &amp; Autonomous Simons</span>
      <div class="bb-bento-metric-sm">做市 + 自愈闭环</div>
      <h3>做市工作台、动态舱壁与 5m 自举自愈</h3>
      <p>交付 Slow-MM 实盘控制面、动态资金舱壁与 <code>1/√N_eff</code> 相关性仓位风控；实盘滑点与无偏 5s Markout 反向校准西蒙斯挖掘与 5m 分块自举 Probation 晋升门。</p>
    </article>
  </div>
</section>

<section class="bb-sec" id="renaissance">
  <p class="bb-eyebrow">Trade Like Renaissance · 像文艺复兴一样交易</p>
  <h2 class="bb-h2">像文艺复兴一样交易 · 把概率优势做成全天候机器</h2>
  <p class="bb-lede">不赌单边方向、不靠情绪盯盘。BlitzkriegBot 把微观订单流、实时行情体制检测、自动策略路由与影子进化引擎合为一体，在 5m / 15m 预测市场里持续捕捉可重复的正期望（+EV）边缘。</p>
  <div class="bb-bento">
    <article class="bb-bento-card bb-bento-hero-stat is-accent bb-span-5">
      <span class="bb-bento-kicker">Regime &amp; Pattern Auto Routing</span>
      <div class="bb-bento-metric">4 × 6 立体体制</div>
      <h3>宏观体制 × 微波动 × 微观形态立体路由</h3>
      <p>宏观识别 <code>Normal / Elevated / Panic / Unsure</code> 四态，叠加 3 分钟微波动与 6 大盘口形态，自动路由 11 套验真正交 Maker，仅豁免跨所套利。</p>
    </article>
    <article class="bb-bento-card bb-bento-feature bb-span-7">
      <div class="bb-bento-head">
        <div>
          <span class="bb-bento-kicker">Multi-Strategy +EV Matrix</span>
          <h3>全天候微观结构策略矩阵</h3>
        </div>
        <a class="bb-bento-link" href="./renaissance-philosophy">交易哲学 →</a>
      </div>
      <p>覆盖冷静开盘锚定、高 Gamma 做市点差、现货领先动量、恐慌尾部反转与盘口失衡微回归；每条剥头皮策略自带硬止损、时间止损与纯 Maker 防追单纪律。</p>
      <div class="bb-bento-chips">
        <span>纯 Maker 挂单</span>
        <span>现货微观领先</span>
        <span>硬止损 + 时间止损</span>
      </div>
    </article>
    <article class="bb-bento-card bb-bento-feature bb-span-7">
      <div class="bb-bento-head">
        <div>
          <span class="bb-bento-kicker">Signal-to-Execution Discipline</span>
          <h3>行情体制切换与零情绪执行</h3>
        </div>
        <a class="bb-bento-link" href="./regime-detector">检测与路由 →</a>
      </div>
      <p>策略启停由内核根据实时波动率、点差与现货动量自动切换，每一笔候选信号必经合法性、风控闸门、资金预占与物理投影四道同步校验。</p>
      <div class="bb-bento-chips">
        <span>实时波动率监测</span>
        <span>自动启停列表</span>
        <span>四道风控闸门</span>
      </div>
    </article>
    <article class="bb-bento-card bb-span-5">
      <span class="bb-bento-kicker">Continuous Edge Discovery</span>
      <div class="bb-bento-metric-sm">+EV 统计晋升</div>
      <h3>让数学淘汰过时参数</h3>
      <p>实盘旁并行运行本机真实延迟的影子孪生体，经配对 Bootstrap 与回撤惩罚检验后才晋升，杜绝过拟合与幸存者偏差。</p>
    </article>
  </div>
</section>

<section class="bb-sec" id="arbitrage">
  <p class="bb-eyebrow">Cross-Venue Arbitrage Workbench</p>
  <h2 class="bb-h2">跨所套利 · 独立双腿工作台</h2>
  <p class="bb-lede">跨越两家交易所账户、自动锁定双方共同支持的时间轮次交集。实时核算双腿 Taker 手续费后的真实净套利空间，统一呈现运行就绪体检、PairBook 活跃配对与双腿合并盈亏。</p>
  <div class="bb-bento">
    <article class="bb-bento-card bb-bento-visual bb-span-7">
      <div class="bb-bento-head">
        <div>
          <span class="bb-bento-kicker">Real-Time Spread Scanner</span>
          <h3>双腿盘口与扣费净套利空间</h3>
        </div>
        <span class="bb-bento-pill">A × B 独立双腿</span>
      </div>
      <div class="bb-bento-media">
        <img src="./screenshots/panel-arbitrage.png" alt="跨所套利工作台：双腿盘口、6 项就绪体检与实时价差扫盘" loading="lazy" />
      </div>
    </article>
    <article class="bb-bento-card bb-bento-hero-stat is-accent bb-span-5">
      <span class="bb-bento-kicker">Round Intersection</span>
      <div class="bb-bento-metric">5m ∩ 15m</div>
      <h3>共同轮次自动锁定</h3>
      <p>自动求取 A/B 交易所支持周期交集（如跟随单周期场地自动锁定 <code>15m</code>），从根源杜绝跨周期错配。</p>
    </article>
    <article class="bb-bento-card bb-span-5">
      <span class="bb-bento-kicker">Pre-Flight Readiness</span>
      <div class="bb-bento-metric-sm">6 / 6 就绪体检</div>
      <h3>发单前全链路校验</h3>
      <p>逐项检查双腿账户、盘口新鲜度与可用额度，严格对照 <code>spread_open_pct</code> 阈值标示可触发机会。</p>
    </article>
    <article class="bb-bento-card bb-bento-feature bb-span-7">
      <div class="bb-bento-head">
        <div>
          <span class="bb-bento-kicker">Atomic Ledger · 策略 → 套利</span>
          <h3>双腿合并账务与原子预占</h3>
        </div>
        <a class="bb-bento-link" href="./arbitrage">使用指南 →</a>
      </div>
      <p>跨 A/B 账户聚合 PairBook、委托与历史成交，双腿原子预占额度避免单腿裸奔，合并核算双边真实净盈亏。</p>
      <div class="bb-bento-chips">
        <span>双腿原子预占</span>
        <span>PairBook 聚合</span>
        <span>合并盈亏核算</span>
      </div>
    </article>
  </div>
</section>

<section class="bb-sec" id="shadow-evolution">
  <p class="bb-eyebrow">Core Differentiator · Shadow Engine &amp; Evolution 2.0</p>
  <h2 class="bb-h2">影子引擎与影子进化引擎 2.0</h2>
  <p class="bb-lede">静态参数在 5m / 15m 预测市场里会迅速老化。BlitzkriegBot 在实盘内核旁并行运行零资金风险的策略孪生体，按本机真实网络延迟撮合、记录全息盘口微观结构并在线建模价格漂移，在 4 道物理安全锁与统计门禁下让策略持续自我进化。</p>
  <div class="bb-bento">
    <article class="bb-bento-card bb-bento-hero-stat is-accent bb-span-5">
      <span class="bb-bento-kicker">Latency-Aware Twin</span>
      <div class="bb-bento-metric">P50 / P90</div>
      <h3>本机真实延迟飞行撮合</h3>
      <p>实时采样本机 WS 行情滞后与下单/撤单 RTT 分位数，把真实飞行延迟注入影子撮合；低延迟主机释放紧窗口，高延迟主机自动拓宽安全边际。</p>
    </article>
    <article class="bb-bento-card bb-bento-feature bb-span-7">
      <div class="bb-bento-head">
        <div>
          <span class="bb-bento-kicker">Microstructure &amp; Price Modeling</span>
          <h3>全息微观结构记录与在线价格建模</h3>
        </div>
        <a class="bb-bento-link" href="./shadow-evolution">核心介绍 →</a>
      </div>
      <p>为每笔影子单、实盘单与 Near-Miss 信号记录双边 OBI、点差、现货领先滞后、MFE/MAE 及 <code>+50ms</code> 至 <code>+5s</code> 多延迟反事实价格轨迹，在线估计延迟窗口内的预期价格偏移与 Alpha 衰减。</p>
      <div class="bb-bento-chips">
        <span>多延迟反事实轨迹</span>
        <span>在线价格漂移模型</span>
        <span>Near-Miss 反向校准</span>
      </div>
    </article>
    <article class="bb-bento-card bb-bento-feature bb-span-7">
      <div class="bb-bento-head">
        <div>
          <span class="bb-bento-kicker">Statistical Gate &amp; Canary Guard</span>
          <h3>智能搜索、统计门禁与金丝雀自动回滚</h3>
        </div>
        <a class="bb-bento-link" href="./SHADOW_EVOLUTION_2_RFC">2.0 架构 RFC →</a>
      </div>
      <p>多臂老虎机轮换防旋钮卡死，配对 Bootstrap 置信检验 + 回撤惩罚过滤短窗噪音；Sim-to-Real 偏差超限自动冻结，上线金丝雀异常自动回滚。</p>
      <div class="bb-bento-chips">
        <span>配对 Bootstrap 检验</span>
        <span>Sim-to-Real 校准门</span>
        <span>金丝雀自动回滚</span>
      </div>
    </article>
    <article class="bb-bento-card bb-span-5">
      <span class="bb-bento-kicker">Safety Spine · Lock 0–3</span>
      <div class="bb-bento-metric-sm">4 道物理安全锁</div>
      <h3>风控永远不可被进化</h3>
      <p>止损、连亏熔断、日亏上限与单笔名义上限在类型系统上与可进化旋钮彻底隔离，出厂默认开启并支持跨重启一键回滚。</p>
    </article>
  </div>
</section>

<section class="bb-sec" id="smart-trading">
  <p class="bb-eyebrow">New in v0.4.3 · Smart Money Reverse-to-Strategy</p>
  <h2 class="bb-h2">智能交易 · 聪明钱逆向工作台</h2>
  <p class="bb-lede">不直接跟单，规避 5m / 15m 轮次的链上延迟与二手盘口滑点。通过「雷达扫榜 → 行为指纹逆向 → 蓝图策略合成 → 样本外带滑点回测验真」四步闭环，把头部地址的可复现交易逻辑转化为你自己的策略包。</p>
  <div class="bb-bento">
    <article class="bb-bento-card bb-bento-hero-stat is-accent bb-span-5">
      <span class="bb-bento-kicker">Polymarket Data API v2</span>
      <div class="bb-bento-metric">6× 并发</div>
      <h3>聪明钱雷达扫榜</h3>
      <p>按 <code>5m / 15m</code> 轮次与时间窗口 6 并发扫榜，自动过滤非加密涨跌噪声市场，锁定高纯度样本。</p>
    </article>
    <article class="bb-bento-card bb-bento-visual bb-span-7">
      <div class="bb-bento-head">
        <div>
          <span class="bb-bento-kicker">Blueprint Synthesis</span>
          <h3>一键合成可编辑蓝图策略</h3>
        </div>
        <span class="bb-bento-pill">Blueprint JSON</span>
      </div>
      <div class="bb-bento-media">
        <img src="./screenshots/panel-smart-trading.png" alt="智能交易工作台：聪明钱雷达扫榜、行为指纹逆向与蓝图合成" loading="lazy" />
      </div>
    </article>
    <article class="bb-bento-card bb-bento-feature bb-span-7">
      <div class="bb-bento-head">
        <div>
          <span class="bb-bento-kicker">Out-of-Sample Verification</span>
          <h3>样本外带滑点回测验真</h3>
        </div>
        <a class="bb-bento-link" href="./smart-trading">使用指南 →</a>
      </div>
      <p>智能交易只生成与验证策略包，绝不自动开启实盘；所有候选策略均以 <code>verify + 1 tick 滑点</code> 跑样本外验真。</p>
      <div class="bb-bento-chips">
        <span>verify + 1 tick 滑点</span>
        <span>干跑隔离</span>
        <span>蓝图可视化编辑</span>
      </div>
    </article>
    <article class="bb-bento-card bb-span-5">
      <span class="bb-bento-kicker">Behavior Fingerprint</span>
      <div class="bb-bento-metric-sm">p25–p90 价带</div>
      <h3>行为指纹与原型归类</h3>
      <p>提取入场价带、剩余时间窗（p10–p90）、双边配对率与持有到期率，按纪律拒收不可逆向样本。</p>
    </article>
  </div>
</section>

<section class="bb-sec" id="strategy-miner">
  <p class="bb-eyebrow">Autonomous Strategy Discovery · ToolPlugin API</p>
  <h2 class="bb-h2">西蒙斯 · 策略挖掘引擎与工具类插件</h2>
  <p class="bb-lede">把策略研究抽象为可自我迭代的工具插件。基于统一 <code>bk_contract::ToolPlugin</code> 契约，在 8 大行情机制下自动完成语料清洗、基因组变异、合规 Lua 签名生成与 Stone 权威 <code>+EV</code> 回测淘汰，并与影子进化及智能交易打通 IPC 闭环。</p>
  <div class="bb-bento">
    <article class="bb-bento-card bb-bento-hero-stat is-accent bb-span-5">
      <span class="bb-bento-kicker">8-Regime Seed &amp; Mutation</span>
      <div class="bb-bento-metric">Stone +EV</div>
      <h3>权威回测优胜劣汰</h3>
      <p>每轮候选包均送入真实 <code>blitzkrieg-core --backtest</code> 验真，不满足期望、盈亏比与回撤门禁的策略自动清理，只保留严格正期望冠军。</p>
    </article>
    <article class="bb-bento-card bb-bento-feature bb-span-7">
      <div class="bb-bento-head">
        <div>
          <span class="bb-bento-kicker">Closed-Loop Self-Iteration</span>
          <h3>与影子进化和智能交易打通闭环</h3>
        </div>
        <a class="bb-bento-link" href="./strategy-miner">使用指南 →</a>
      </div>
      <p>在「策略 → 进化」页一键启动或守护运行策略挖掘，通过内核 IPC 触发策略包热重载并交由影子进化持续校准，全程不接触私钥与实盘开关。</p>
      <div class="bb-bento-chips">
        <span>8 大行情机制</span>
        <span>SHA-256 签名包</span>
        <span>IPC 热重载闭环</span>
      </div>
    </article>
    <article class="bb-bento-card bb-bento-feature bb-span-7">
      <div class="bb-bento-head">
        <div>
          <span class="bb-bento-kicker">Unified ToolPlugin Surface</span>
          <h3>统一工具类插件 API 与健康探测</h3>
        </div>
        <a class="bb-bento-link" href="./rust-core/EXTENSION_GUIDE">扩展开发 →</a>
      </div>
      <p><code>extensions/strategy_miner</code> 与 <code>extensions/onchain_pull</code> 全部迁入 <code>bk_contract::ToolPlugin</code> 契约，插件页新增只读工具清单与实时健康探针。</p>
      <div class="bb-bento-chips">
        <span>ToolPluginRegistry</span>
        <span>只读健康探针</span>
        <span>零内核侵入</span>
      </div>
    </article>
    <article class="bb-bento-card bb-span-5">
      <span class="bb-bento-kicker">Zero-Key Narrow Context</span>
      <div class="bb-bento-metric-sm">窄化沙箱上下文</div>
      <h3>研究与实盘物理隔离</h3>
      <p>工具插件仅接收工作区路径、状态目录与可选 IPC 套接字，物理隔离私钥、签名器与订单引擎内部状态。</p>
    </article>
  </div>
</section>

<section class="bb-sec bb-brands">
  <p class="bb-eyebrow">The stack</p>
  <h2 class="bb-h2">三件法宝</h2>
  <div class="bb-cards">
    <article class="bb-card bb-brand-card">
      <span class="bb-brand-mark is-song" aria-hidden="true"></span>
      <h3 class="bb-brand-name">Song</h3>
      <p class="bb-brand-role">超强性能 · 订单管理</p>
      <p class="bb-brand-desc">Rust 原生，没有 GC、没有虚拟机。参数热路径用 ArcSwap 锁自由读，结构变更只发生在装配时；挂单、改价、撤单、成交与记账走同一条同步路径。</p>
    </article>
    <article class="bb-card bb-brand-card">
      <span class="bb-brand-mark is-stone" aria-hidden="true"></span>
      <h3 class="bb-brand-name">Stone</h3>
      <p class="bb-brand-role">与实盘完全一致 · 回测</p>
      <p class="bb-brand-desc">回测跑的就是实盘那个内核：同一份策略包、同一套撮合与费用、同一本账，只把交易所换成历史盘口重放。回测与实盘，不会各说各话。</p>
    </article>
    <article class="bb-card bb-brand-card">
      <span class="bb-brand-mark is-ui" aria-hidden="true"></span>
      <h3 class="bb-brand-name">PonyYiDan</h3>
      <p class="bb-brand-role">现代好看 · 开箱易用</p>
      <p class="bb-brand-desc">Vue 3 + TypeScript 的 WebUI：玻璃质感、亮暗双主题，鼠标键盘都顺手；服务器上没有图形界面时，纯 Rust 的 TUI 读同一份内核快照。</p>
    </article>
  </div>
  <p class="bb-note">三个名字，一条内核 —— 不是三套系统拼起来的外壳。</p>
</section>

<section class="bb-sec">
  <p class="bb-eyebrow">Why different</p>
  <h2 class="bb-h2">为什么 BlitzkriegBot 不一样？</h2>
  <div class="bb-cards">
    <article class="bb-card">
      <h3>Market-Agnostic Core</h3>
      <p class="bb-card-lead">核心完全不知道市场。</p>
      <ul class="bb-list">
        <li><span class="bb-badge on">已接入</span> Polymarket</li>
        <li><span class="bb-badge on">已接入</span> Kalshi</li>
        <li><span class="bb-badge on">已接入</span> PredictFun</li>
        <li><span class="bb-badge on">已接入</span> PolySimulator（仿真）</li>
        <li><span class="bb-badge off">Roadmap</span> Crypto Spot / Futures / Options / Stocks</li>
      </ul>
      <p class="bb-card-foot">市场在变，交易内核不变。新市场 = 新插件。</p>
    </article>
    <article class="bb-card">
      <h3>Risk First</h3>
      <p class="bb-card-lead">策略不能绕过风控。</p>
      <ul class="bb-list">
        <li>每日亏损熔断（Loss Breaker）</li>
        <li>Readonly / Dry Run 三态</li>
        <li>持仓上限与组合级闸门</li>
        <li>单账户冻结与全局 kill</li>
      </ul>
      <p class="bb-card-foot">先活下来，再赚钱。</p>
    </article>
    <article class="bb-card">
      <h3>Order Flow Native</h3>
      <p class="bb-card-lead">盯着盘口做交易，不是盯着 K 线。</p>
      <ul class="bb-list">
        <li>挂单 / 撤单 / 改价全链路</li>
        <li>盘口深度与队列位置</li>
        <li>成交流与成交概率</li>
        <li>风控拒绝也能看见原因</li>
      </ul>
      <p class="bb-card-foot">Alpha 来自执行质量。</p>
    </article>
  </div>
</section>

<section class="bb-sec" id="architecture">
  <p class="bb-eyebrow">Architecture</p>
  <h2 class="bb-h2">TradingOS Architecture</h2>
  <div class="bb-arch">
    <div class="bb-arch-box"><strong>Strategy Layer</strong><span>Blueprint / Lua</span></div>
    <div class="bb-arrow">↓</div>
    <div class="bb-arch-box"><strong>Risk Engine</strong><span>风控闸门 · 先于下单</span></div>
    <div class="bb-arrow">↓</div>
    <div class="bb-arch-box accent"><strong>Core Engine</strong><span>Rust · 订单与账本唯一真相</span></div>
    <div class="bb-arrow">↓</div>
    <div class="bb-arch-box"><strong>Market API</strong><span>统一市场接口</span></div>
    <div class="bb-arrow">↓</div>
    <div class="bb-markets">
      <span class="bb-market on">Polymarket</span>
      <span class="bb-market on">Kalshi</span>
      <span class="bb-market on">PredictFun</span>
      <span class="bb-market on">PolySimulator</span>
      <span class="bb-market off">Crypto</span>
      <span class="bb-market off">Futures</span>
      <span class="bb-market off">Stocks</span>
    </div>
  </div>
  <p class="bb-note">核心交易引擎永远不依赖具体市场。新市场 = 新插件。</p>
</section>

<section class="bb-sec" id="lifecycle">
  <p class="bb-eyebrow">Lifecycle</p>
  <h2 class="bb-h2">从一个想法到实盘</h2>
  <div class="bb-flow">
    <span class="bb-step">Idea</span>
    <span class="bb-flow-arrow">→</span>
    <span class="bb-step">Blueprint</span>
    <span class="bb-flow-arrow">→</span>
    <span class="bb-step">Backtest</span>
    <span class="bb-flow-arrow">→</span>
    <span class="bb-step">Simulation</span>
    <span class="bb-flow-arrow">→</span>
    <span class="bb-step">Risk Validation</span>
    <span class="bb-flow-arrow">→</span>
    <span class="bb-step accent">Live</span>
  </div>
  <p class="bb-note">同一套策略包贯穿全流程 —— 不是回测一套代码、实盘另一套代码。</p>
</section>

<section class="bb-sec">
  <p class="bb-eyebrow">Order flow</p>
  <h2 class="bb-h2">Order Flow Native</h2>
  <p class="bb-lede">闪电战不是 K 线交易系统，而是订单流交易系统。策略关心的是盘口、深度、队列、流动性与成交概率，而不是指标预测。</p>
  <div class="bb-cards bb-cards-2">
    <article class="bb-card">
      <h3>看得见的执行</h3>
      <ul class="bb-list">
        <li>每一笔挂单都有价格、数量与档位</li>
        <li>撤单与改价不再黑箱</li>
        <li>maker / taker 分开记账</li>
      </ul>
    </article>
    <article class="bb-card">
      <h3>看得见的拒绝</h3>
      <ul class="bb-list">
        <li>被风控拦下的单带着原因与时间</li>
        <li>账户冻结、场地拒单、配置态统一进同一个闸门</li>
        <li>面板与实盘读同一份账本</li>
      </ul>
    </article>
  </div>
</section>

<section class="bb-sec">
  <p class="bb-eyebrow">Real screenshots</p>
  <h2 class="bb-h2">真实运行画面</h2>
  <div class="bb-shots">
    <figure class="bb-shot">
      <img src="./screenshots/panel-blueprint.png" alt="Blueprint 面板" loading="lazy" />
      <figcaption>控制面板 · Blueprint</figcaption>
    </figure>
    <figure class="bb-shot">
      <img src="./screenshots/panel-markets.png" alt="事件市场面板" loading="lazy" />
      <figcaption>事件市场 · BTC UP/DOWN</figcaption>
    </figure>
    <figure class="bb-shot">
      <img src="./screenshots/panel-strategies.png" alt="策略管理面板" loading="lazy" />
      <figcaption>策略管理 · Lua</figcaption>
    </figure>
  </div>
  <p class="bb-note">全部为实际运行截图，不是渲染图。</p>
</section>

<section class="bb-sec">
  <p class="bb-eyebrow">Numbers</p>
  <h2 class="bb-h2">Built Fast. Built Real.</h2>
  <div class="bb-stats">
    <RepoStat kind="commits" label="Commits" />
    <RepoStat kind="pullRequests" label="Pull Requests" />
    <div class="bb-stat"><b data-count="100" data-suffix="%">100%</b><span>Rust Core</span></div>
    <div class="bb-stat"><b data-count="4">4</b><span>已接入市场</span></div>
  </div>
  <p class="bb-note">Commits 是 main 上的全部提交，Pull Requests 是仓库里已合并的全部 PR。构建时从 GitHub 读取，读不到就不显示。Dry → Simulation → Live，同一条链路。</p>
</section>

<section class="bb-sec" id="roadmap">
  <p class="bb-eyebrow">Roadmap</p>
  <h2 class="bb-h2">走到哪了</h2>
  <div class="bb-cards bb-cards-2">
    <article class="bb-card">
      <h3>已交付</h3>
      <ul class="bb-list check">
        <li>Core Engine（2H2G 高性能内核重构）</li>
        <li>Risk Engine（智能合成对冲止损 + 动态资金舱壁）</li>
        <li>Market Making Engine（Slow-MM 实盘工作台）</li>
        <li>Blueprint &amp; 西蒙斯全自动策略挖掘闭环</li>
        <li>Polymarket / Kalshi / PredictFun + Gnosis Safe 自动 Redeem/Merge</li>
        <li>PolySimulator（dry 与回测） &amp; WebUI + TUI</li>
      </ul>
    </article>
    <article class="bb-card">
      <h3>下一步</h3>
      <ul class="bb-list todo">
        <li>Binance Spot</li>
        <li>Futures</li>
        <li>Stocks</li>
        <li>Alpha Marketplace</li>
      </ul>
    </article>
  </div>
</section>

<section class="bb-sec" id="docs-chapters">
  <p class="bb-eyebrow">Documentation</p>
  <h2 class="bb-h2">文档章节</h2>
  <p class="bb-lede">文档按七个章节组织。从「快速开始」进入，研究报告、RFC 与验收矩阵收在附录，不再和主线混在一起。</p>
  <div class="bb-cards">
    <article class="bb-card"><h3>01 快速开始</h3><p class="bb-card-lead">安装、以 dry 模式启动，并查术语。</p><p class="bb-card-foot"><a href="./getting-started">快速开始</a> · <a href="./glossary">术语表</a> · <a href="./community">社群</a></p></article>
    <article class="bb-card"><h3>02 核心架构与概念</h3><p class="bb-card-lead">内核、策略、场地插件和多账户如何共存。</p><p class="bb-card-foot"><a href="./architecture">架构与运行模型</a> · <a href="./accounts">多账户与隔离</a></p></article>
    <article class="bb-card"><h3>03 策略与交易引擎</h3><p class="bb-card-lead">西蒙斯自愈策略挖掘引擎、11 套 l2-delay 验真正交 Maker 与微波动路由 v2、影子进化 2.0、Slow-MM 做市与跨所套利。</p><p class="bb-card-foot"><a href="./strategy-miner">西蒙斯策略挖掘引擎</a> · <a href="./shadow-evolution">影子进化 2.0</a> · <a href="./regime-detector">智能路由</a> · <a href="./arbitrage">跨所套利</a></p></article>
    <article class="bb-card"><h3>04 风控、账本与资金</h3><p class="bb-card-lead">智能合成对冲止损、动态资金舱壁、官方资金口径与 live 严格现金闭合。</p><p class="bb-card-foot"><a href="./risk-and-ledger">账本与风控</a> · <a href="./CAPACITY_AND_EQUITY">容量与权益</a></p></article>
    <article class="bb-card"><h3>05 运维、性能与带宽</h3><p class="bb-card-lead">2H2G 高性能内核、升级、异步落盘，以及延迟与流量优化。</p><p class="bb-card-foot"><a href="./operations">运行与升级</a> · <a href="./latency-and-bandwidth">延迟与带宽</a></p></article>
    <article class="bb-card"><h3>06 面板与 API</h3><p class="bb-card-lead">Vue 面板入口、Slow-MM 做市工作台，以及本机网关如何接到内核。</p><p class="bb-card-foot"><a href="./panel-and-api">面板与 API</a></p></article>
    <article class="bb-card"><h3>07 更新日志与发布</h3><p class="bb-card-lead">当前版本是 0.4.6。</p><p class="bb-card-foot"><a href="./release-notes-v0.4.6">0.4.6 发布说明</a> · <a href="./changelog">更新日志</a></p></article>
  </div>
</section>

<section class="bb-sec">
  <p class="bb-eyebrow">For developers</p>
  <h2 class="bb-h2">For Developers</h2>
  <CopyCodeBlock code="cargo build --release&#10;(cd ui/webapp/webui && npm ci && npm run build)&#10;blitzkrieg run" />
  <div class="bb-tags">
    <span>Blueprint</span><span>Lua</span><span>Market API</span><span>Plugin System</span><span>WebUI</span><span>TUI</span>
  </div>
  <p class="bb-note">Everything Extensible.</p>
</section>

<section class="bb-sec bb-mission">
  <p class="bb-eyebrow">Mission</p>
  <h2 class="bb-h2">为什么叫 BlitzkriegBot？</h2>
  <p>因为我们信奉效率与可靠。闪电战讲的是决策快、执行快，并且在压力下不掉链子 —— 这套标准，我们原样搬进了交易系统。</p>
  <p>今天，机构拥有做市系统、风控系统、仿真系统，而个人交易者手里通常只有指标和 K 线。</p>
  <p>BlitzkriegBot 想改变这件事：用 Rust 写一套订单簿级的高性能交易框架，让个人交易者拿到与机构同一档的执行质量。</p>
  <p class="bb-quote">我们的目标不是制造更多交易机器人，而是为独立交易者提供属于自己的 TradingOS。</p>
</section>
