import { defineConfig } from 'vitepress'
import { loadReleaseBanner, loadRepoCounts } from './load-release.mts'
import { chineseSearchOptimize, pagefindPlugin } from 'vitepress-plugin-pagefind'

// GitHub Pages 项目站点发布在 /BlitzkriegBot/ 下，由工作流注入；本地开发保持根路径。
// head 里的资源路径不会被 VitePress 自动加 base，必须自己拼，否则 favicon 会指向根域名而 404。
const base = process.env.DOCS_BASE || '/'

const chapterGuide = [
  { text: '01 快速开始', collapsed: false, items: [
    { text: '文档首页', link: '/' },
    { text: '像文艺复兴一样交易', link: '/renaissance-philosophy' },
    { text: '快速开始', link: '/getting-started' },
    { text: '术语表', link: '/glossary' },
    { text: '加入社群', link: '/community' },
  ]},
  { text: '02 核心架构与概念', collapsed: false, items: [
    { text: '架构与运行模型', link: '/architecture' },
    { text: '多账户与隔离', link: '/accounts' },
    { text: '功能与验证范围', link: '/FEATURES' },
    { text: '内核架构说明', link: '/rust-core/ARCHITECTURE' },
    { text: '内核接口契约', link: '/rust-core/INTERFACES' },
  ]},
  { text: '03 策略与交易引擎', collapsed: false, items: [
    { text: '策略编写指南', link: '/rust-core/STRATEGY_GUIDE' },
    { text: '扩展开发指南', link: '/rust-core/EXTENSION_GUIDE' },
    { text: '市场状态检测与自动路由', link: '/regime-detector' },
    { text: 'late_favorite', link: '/late-favorite' },
    { text: '智能交易', link: '/smart-trading' },
      { text: '策略库 (24 现役)', link: '/strategies/' },
      { text: '市场建模', link: '/strategies/market-modeling' },
    { text: '全自动 27 天回测与正期望策略挖掘', link: '/autonomous-backtest-mining' },
    { text: '西蒙斯策略挖掘引擎与工具插件', link: '/strategy-miner' },
    { text: '跨所套利', link: '/arbitrage' },
    { text: '论点死亡', link: '/thesis_death' },
    { text: '影子引擎与进化 2.0（核心卖点）', link: '/shadow-evolution' },
    { text: '策略进化', link: '/STRATEGY_EVOLUTION' },
    { text: '影子进化技术参考', link: '/rust-core/SHADOW_EVOLUTION' },
  ]},
  { text: '04 风控、账本与资金', collapsed: false, items: [
    { text: '账本与风控', link: '/risk-and-ledger' },
    { text: '容量与权益', link: '/CAPACITY_AND_EQUITY' },
    { text: '100 USDC 实盘配置', link: '/live-100u' },
    { text: '已知缺口', link: '/KNOWN_ISSUES' },
  ]},
  { text: '05 运维、性能与带宽', collapsed: false, items: [
    { text: '运行与升级', link: '/operations' },
    { text: '升级（官方路径）', link: '/upgrade' },
    { text: '常用命令与脚本', link: '/cli-reference' },
    { text: '延迟与带宽', link: '/latency-and-bandwidth' },
    { text: '12/14 撮合升级应对手册', link: '/dec14-clob-upgrade' },
    { text: '现货恐慌熔断与高频剥头皮', link: '/spot-panic-and-scalping' },
    { text: '全策略 +EV 重构研究报告', link: '/strategy-ev-refactor-report' },
    { text: '异步落盘与崩溃窗口', link: '/perf/async-persistence' },
    { text: '72 小时 dry-run 清单', link: '/soak-72h' },
    { text: '配置迁移', link: '/ENV_MIGRATION' },
  ]},
  { text: '06 面板与 API', collapsed: false, items: [
    { text: '面板与 API', link: '/panel-and-api' },
  ]},
  { text: '07 更新日志与发布', collapsed: false, items: [
    { text: '更新日志', link: '/changelog' },
    { text: '0.4.6 发布说明', link: '/release-notes-v0.4.6' },
    { text: '0.4.5 发布说明', link: '/release-notes-v0.4.5' },
    { text: '0.4.4 发布说明', link: '/release-notes-v0.4.4' },
    { text: '0.4.3 发布说明', link: '/release-notes-v0.4.3' },
    { text: '0.4.2 发布说明', link: '/release-notes-v0.4.2' },
    { text: '版本管理体系', link: '/VERSIONING' },
  ]},
  { text: '附录', collapsed: true, items: [
    { text: '市场状态机', link: '/MARKET_REGIME' },
    { text: '费用模型迁移', link: '/FEE_MODEL_CONTRACT_MIGRATION' },
    { text: '证据窗预注册', link: '/evidence-window' },
    { text: '多账户解耦验收', link: '/acceptance-account-decouple' },
    { text: 'display account 手册', link: '/acceptance-display-account-runbook' },
    { text: '套利架构验收', link: '/arb-arch-acceptance' },
    { text: '跨所套利验收', link: '/cross-arb-acceptance' },
    { text: '风控卡片 RFC', link: '/RISK_CARD_SIMPLIFICATION_RFC' },
    { text: '智能交易 RFC', link: '/SMART_MONEY_REVERSE_RFC' },
    { text: '影子进化 2.0 RFC', link: '/SHADOW_EVOLUTION_2_RFC' },
    { text: '0.4.1 策略评审', link: '/strategy-review-0.4.1' },
    { text: 'v0.3 开发蓝图', link: '/DEV_V0_3' },
    { text: '事件信封 RFC', link: '/rust-core/RFC-1276-event-envelope' },
    { text: 'StoreApi v2 RFC', link: '/rust-core/RFC-1278-storeapi-v2-contract' },
    { text: '策略身份 RFC', link: '/rust-core/RFC-645-strategy-identity' },
    { text: '场地身份 RFC', link: '/rust-core/RFC-661-venue-identity' },
    { text: '性能存档 E14', link: '/perf/E14' },
    { text: '性能存档 v0.3', link: '/perf/V0_3' },
  ]},
]

export default defineConfig(async () => {
  const [release, counts] = await Promise.all([loadReleaseBanner(), loadRepoCounts()])
  const releaseTag = JSON.stringify(release?.tag ?? '')
  return {
  base,
  title: 'BlitzkriegBot',
  description: 'BlitzkriegBot 文档：快速开始、架构、策略、风控、运维、面板与更新日志',
  lang: 'zh-CN',
  cleanUrls: true,
  lastUpdated: true,
  // 死链必须为零。内部报告仍可访问，但不进入主侧栏。
  ignoreDeadLinks: false,
  // 亮/暗双模式；首次访问默认深色（与 WebUI 一致），之后记住用户选择
  appearance: true,
  head: [
    ['meta', { name: 'theme-color', content: '#11141b' }],
    ['link', { rel: 'icon', type: 'image/png', href: `${base}favicon.png` }],
    [
      'script',
      {},
      "(function(){try{var k='vitepress-theme-appearance',v=localStorage.getItem(k);if(!v){localStorage.setItem(k,'dark');document.documentElement.classList.add('dark')}}catch(e){}})()",
    ],
    [
      'script',
      {},
      "(function(){var d=document,el=null,light='#f6f6f8',dark='#11141b';function sync(){el=el||d.querySelector('meta[name=theme-color]');if(!el)return;el.setAttribute('content',d.documentElement.classList.contains('dark')?dark:light)}d.addEventListener('DOMContentLoaded',sync);new MutationObserver(sync).observe(d.documentElement,{attributes:true,attributeFilter:['class']})})()",
    ],
    [
      'script',
      {},
      `(function(){try{var tag=${releaseTag};if(!tag)return;if(localStorage.getItem('bb-release-dismissed:'+tag)==='1'){document.documentElement.classList.add('bb-release-dismissed');return;}document.documentElement.classList.add('bb-release-open');}catch(e){}})()`,
    ],
  ],
  vite: {
    define: {
      __BB_RELEASE__: JSON.stringify(release),
      __BB_REPO_COUNTS__: JSON.stringify(counts),
    },
    plugins: [
      pagefindPlugin({
        forceLanguage: 'zh-cn',
        customSearchQuery: chineseSearchOptimize,
        btnPlaceholder: '搜索',
        placeholder: '搜索文档（支持中文）',
        emptyText: '没有找到相关内容',
        heading: '共 {{searchResult}} 条结果',
      }),
    ],
  },
  themeConfig: {
    logo: '/logo.png',
    siteTitle: 'BlitzkriegBot',
    outline: { level: [2, 3], label: '本页目录' },
    nav: [
      { text: '开始', link: '/getting-started', activeMatch: '^/getting-started' },
      {
        text: '文档',
        link: '/architecture',
        // 除首页、「开始」「社群」外的文档页都高亮此项；无 items，不出现 hover 下拉。
        activeMatch: '^/(?!($|index(\\.html)?$|(getting-started|community)(/|$)))',
      },
      { text: '社群', link: '/community', activeMatch: '^/community' },
    ],
    docFooter: { prev: '上一篇', next: '下一篇' },
    sidebar: {
      '/': chapterGuide,
    },
    socialLinks: [{ icon: 'github', link: 'https://github.com/BlitzkriegBot/BlitzkriegBot' }],
    footer: {
      message:
        '🎵Song Engine | 🪨 Stone Backtester | 🦄 PonyYiDan UI Kit<br />Build Once, Trade Everywhere. 让个人拥有机构级的交易能力。',
      copyright: 'BlitzkriegBot，Built with ❤️ by fancer',
    },
  },
  }
})
