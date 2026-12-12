<script setup lang="ts">
/**
 * 总览 — the cockpit. KPI tiles (balance / round / trades / mode), a live
 * equity curve, engine counters, rejection attribution and open positions.
 * Every number the old hft.html surfaced is reachable from here or 行情面板.
 */
import { computed, ref } from 'vue'
import {
  ShieldCheck, ArrowUpRight, ArrowDownRight, CircleDot,
} from 'lucide-vue-next'
import { usePanelStore } from '@/stores/panel'
import AlertBanner from '@/components/ui/alert/AlertBanner.vue'
import {
  num, compact, money, signedMoney, winRateOf, winRateValue, pct, shortAddr, duration,
} from '@/lib/format'
import { api } from '@/api/client'
import { useAccountBalance } from '@/lib/account-balance'
import { equityHeadline } from '@/lib/balance'
import type { BalanceView } from '@/lib/balance'
import { filterByAccount, filterByVenue } from '@/lib/account-filter'
import { isKnownPnl, winLossFlat, collapsePairTrades } from '@/lib/trades'
import { isOrdinaryStrategy } from '@/lib/strategy-modes'
import StatTile from '@/components/ui/stat/StatTile.vue'
import Card from '@/components/ui/card/Card.vue'
import CardHeader from '@/components/ui/card/CardHeader.vue'
import Badge from '@/components/ui/badge/Badge.vue'
import PnLCurveCard from '@/components/ui/pnl/PnLCurveCard.vue'
import EmptyState from '@/components/ui/empty/EmptyState.vue'
import EquityCurve from '@/components/charts/EquityCurve.vue'
import RejectionChart from '@/components/charts/RejectionChart.vue'
import RollingNumber from '@/components/ui/roll/RollingNumber.vue'

const store = usePanelStore()

const snap = computed(() => store.snapshot)
const strategyRows = computed(() => store.strategyRows)
const ordinaryStrategyRows = computed(() =>
  strategyRows.value.filter((r) => isOrdinaryStrategy(r.name, r.arbActivePairs)),
)
// 当前账户的启用策略数：只统计普通策略库策略，不计入套利/对冲/做市等模式专属策略。
const accounts = computed(() => store.accounts)
const activeAccountId = computed(() => store.activeAccount)
const activeAccountStrategies = computed(() => {
  const id = activeAccountId.value
  if (!id) return []
  const row = accounts.value.find((a) => a.id === id)
  return Array.isArray(row?.strategies) ? row.strategies : []
})
const activeAccountEnabledStrategyCount = computed(() =>
  activeAccountStrategies.value.filter((name) => isOrdinaryStrategy(name)).length,
)

// ── issue 684 过期持仓清除（positions.force_close）──────────────────────────
// 场地 updown 列表只载未来 ~20h 的未到期轮次，已过期 conditionId 的结算裁决
// 永远等不到 —— 持仓变成幽灵（positions.exit 被场地拒）。仅 remainingSec <= 0
// 的行给「清除」按钮；判定（已过期 / 审计门 / 持仓存在）全部在内核，前端只
// 做确认与反馈。成功/失败的行内文案都来自内核自己的回执/错误。
const clearingId = ref<string | null>(null)
const clearMsg = ref<string | null>(null)
const clearErr = ref<string | null>(null)

async function clearExpiredPosition(positionId: string): Promise<void> {
  if (clearingId.value) return
  if (!confirm(`清除持仓 ${positionId}？仅限已过期且裁决永远等不到的市场；按兜底价平账（不建赎回申索），并写 manual-ops 审计。`)) {
    return
  }
  clearingId.value = positionId
  clearMsg.value = null
  clearErr.value = null
  try {
    const r = await api.forceClosePosition({ positionId })
    clearMsg.value = `已清除 ${r.positionId}（平账价 ${Number(r.price).toFixed(3)}，审计已写）`
    await store.refresh()
  } catch (e) {
    clearErr.value = e instanceof Error ? e.message : String(e)
  } finally {
    clearingId.value = null
    setTimeout(() => { clearMsg.value = null; clearErr.value = null }, 8000)
  }
}

// ── account book (唯一来源：useAccountBalance) ──────
// issue 561（裁决 1）：账户现金瓦片跟随显示账户 —— 读 account.list 行
// （内核 account_views 已按 ledger_of(id) 读该账户自有账本：balance/
// available/reserved），不再读快照顶层的进程级 ledger.balance。
// issue 179：权益（equity）恒为 null —— AccountView 没有该字段，面板不拼
// seed + net（R7.1 L5），显示「—」。净利只认账本 SSOT cumulativeNetPnl。
const isDry = computed(() => snap.value?.mode === 'dry')
const accountBalance = computed<BalanceView>(() => {
  const row = store.activeAccountRow
  const view = row ? useAccountBalance(row, trades.value.fees) : null
  return view ?? {
    net: null, fees: 0, gross: null, equity: null,
    cash: 0, reserved: 0, available: 0,
  }
})
const walletAddr = computed(() => snap.value?.wallet?.funder ?? snap.value?.wallet?.signer ?? null)

// ── trades ─────────────────────────────────────────────────────────────────
// issue 561 同型补漏（真实余额错位，2026-10-23 操作者报告）：issue 571 把瓦片的
// 现金账切到了显示账户的 account.list 行，但这里的净利还在读快照顶层的
// 全局 tradeSummary —— seed+全局净利会把别的账户的亏算进本账户的余额
// （真线实锤：default 现金账 999.33、自账仅 1 笔，瓦片却显示 990.48，
// 因为全局 17 笔里含 kalshi 的 −8.85）。读数源改为与 HftPage cumStats
// 同型：内核账户切片 summary（/api/trades-summary?accountId=display，
// store.accountTradeSummary）优先；切片缺失（老内核/未到一拍）回落到
// 账户过滤后的行求和 —— 回落也必须过滤，不能用全局行。
// issue 1282: 读深路径 store.fullHistoryRows（append-only 日志的分页全史，与
// 快照快路径的合流投影 —— 分工见 store 注释）。快照顶层 tradeRows 在网关
// 侧只装最新 200 行（首屏背压），直接读它会把 200 行之外的成交静默截出
// 权益曲线与行折叠 —— 这是 issue 1282 之前「曲线少一截」缺口的两源修复。
const tradeRows = computed(() => store.fullHistoryRows)
const accountFilteredRows = computed(() => filterByAccount(tradeRows.value, store.activeAccount).rows)
// 权益曲线跟随显示账户（像真实余额一样，2026-10-20 操作者指令）：曲线此前
// 读快照顶层的全局 tradeRows —— 余额瓦片已切到账户自有读数，曲线还画着
// 全进程的成交（跨所跑多账户时 B 账户的曲线里混着 A 的亏），口径劈叉。
// 读数源 = 已平仓交易瓦片同一过滤链（账户切片）再叠 venue 域
// （filterByVenue：显示账户绑定的所；未绑定 = 全域）。无显示账户时全量行
// 即进程级一拍（老行为）。
const equityCurveRows = computed(() => {
  if (!store.activeAccount) return collapsePairTrades(tradeRows.value)
  return collapsePairTrades(filterByVenue(accountFilteredRows.value, store.activeAccountVenue).rows)
})
const trades = computed(() => {
  const rawRows = store.activeAccount ? accountFilteredRows.value : tradeRows.value
  const rows = collapsePairTrades(rawRows)
  const hasPairMerges = rows.length < rawRows.length
  // 切片在场且报了成交数且无配对合并拆腿时用内核 summary（与 HftPage cumStats 同型）；
  // 存在 pair `merge` 合并订单时按合并后的 rows 统计胜率与笔数，避免 $0.50 拆腿失真。
  const scoped = store.accountTradeSummary
  if (scoped && (scoped.totalTrades ?? 0) > 0 && !hasPairMerges) {
    return {
      count: scoped.totalTrades ?? 0,
      net: scoped.attributedNetPnl ?? 0,
      fees: scoped.totalFees ?? 0,
      winRate: winRateValue(scoped.winRate, scoped.wins ?? 0, scoped.losses ?? 0),
      win: scoped.wins ?? 0,
      loss: scoped.losses ?? 0,
    }
  }
  // 现金真相红线：未知盈亏不折叠为 0，不进胜负分母、不算进盈亏汇总；
  // 未知行单独计数并在面板上披露，绝不被「硬塞」为输。
  const known = rows.filter(isKnownPnl)
  const unknownPnlCount = rows.length - known.length
  // 三分口径（与内核 `metrics::Outcome` 同源）：净利恰为 0 的平手笔不进胜负
  // 分母。旧写法 `known.length - win` 把平手算成亏，4 胜 6 平会显示 40%
  // 而不是内核的 100%。
  const split = winLossFlat(known)
  return {
    count: rows.length,
    net: known.reduce((a, t) => a + Number(t.netPnlUsd), 0),
    fees: rows.reduce((a, t) => a + (Number(t.feesUsd) || 0), 0),
    winRate: winRateOf(split.wins, split.losses),
    win: split.wins,
    loss: split.losses,
    unknownPnlCount,
  }
})

/**
 * 权益读数瓦片的标题。issue 179：`AccountView` 没有 `equity` /
 * `opening_equity` 字段，面板无法计算权益（`seed + net` 不是权益恒等式），
 * 所以标题恒为「账户权益」，未知时数值显示「—」。不再按「是否算得出权益」
 * 切换成「内核现金账 / 交易所余额」——那等于用现金账冒充权益。
 * issue 561：读数源是显示账户自有账本（account.list 行）；行未到的兜底
 * 一拍标注「进程级」—— 那是快照顶层字段的口径，如实说出它属于谁。
 */
const balanceTitle = computed(() => {
  if (store.activeAccountRow === null) return '进程级读数'
  return '账户权益'
})

/**
 * E28 (§9.5) + issue 561: WHICH account this tile's figures belong to — the
 * DISPLAY account (面板唯一可信源；store.activeAccount 是它的兼容读数).
 * The switcher's `accounts` fetch mirrors the book into the store; the name
 * comes along so the tile can read 「default · 实盘主账户」 instead of a bare
 * id. Unfetched (or a pre-switcher mount race) renders nothing — never a
 * guessed `default`.
 */
const accountBadge = computed(() => {
  const id = store.activeAccount
  if (!id) return ''
  const row = store.accounts.find((a) => a.id === id)
  const name = row?.name
  if (!name) return id
  // id 与 name 相同时只显示一次，避免「polysimulator · polysimulator」这种重复
  return name === id ? id : `${id} · ${name}`
})

const round = computed(() => snap.value?.round ?? null)

// ── 当前轮次跟随显示账户（像真实余额一样，2026-10-20 操作者指令）────────────
// 全局标量块是各 venue 最早到期的保守钟，多插件（或多族）下通常是先接入
// 那个所/族的钟 —— 显示账户绑着 kalshi 时瓦片却标 polymarket 的 slot，
// 与 HftPage 修过的 issue 550 同一症状。跟随链照抄行情页（issue 550/559
// 建立的口径）：identityVenue（displayVenue 优先，老内核回落账户绑定）
// 有自己的 venueRounds 行时读该行（slot/已过秒随该所的钟），行缺席
// （老内核没有 venueRounds / 该所钟未开口）feature-detect 回落全局块。
const identityVenue = computed<string>(() => {
  const s = snap.value
  if (s?.displayAccount !== undefined || s?.displayVenue !== undefined) {
    return s?.displayVenue ?? ''
  }
  return store.activeAccountVenue
})
const venueRound = computed(() => {
  const v = identityVenue.value
  if (!v) return null
  const rows = snap.value?.round?.venueRounds
  if (!Array.isArray(rows) || rows.length === 0) return null
  return rows.find((r) => r.venue === v) ?? null
})
const roundDisplay = computed(() => {
  const vr = venueRound.value
  if (vr) return { slot: vr.slot, ageSec: vr.ageSec }
  return round.value
})
/**
 * 混钟尾（审计 2026-10-20）：瓦片副行的「剩余」此前永远读全局块的
 * timeLeftSec —— 多族（或多插件）下全局块是各 venue 最早到期的保守钟，
 * 4h 族的瓦片会倒计 15m 族的剩余，同一瓦片里 slot 随身份所、剩余随别家。
 * 修法与 roundDisplay 同一回落链：身份所有 venueRounds 行读行的
 * timeLeftSec（B1a 增量字段同一行），行缺席（老内核无 venueRounds / 该所
 * 钟未开口）feature-detect 回落全局块 —— 单族/老内核逐字节不变。
 */
const roundTimeLeft = computed(() => {
  const vr = venueRound.value
  if (vr) return vr.timeLeftSec
  return round.value?.timeLeftSec ?? 0
})
/**
 * 「可交易」徽章同病：canTrade 是全局「任何一族窗口开着」的或值，多族下
 * 不能标到身份所头上。身份所有自己的钟行时，窗口判定按该行的剩余秒
 * （行在场即该所钟已开口；timeLeftSec>0 = 该所窗口开着）——与 trading 侧
 * per-candidate 门同一口径。行缺席回落全局值（老行为，老内核逐字节不变）。
 */
const roundCanTrade = computed(() => {
  const vr = venueRound.value
  if (vr) return vr.timeLeftSec > 0
  return round.value?.canTrade ?? false
})
/**
 * 轮次瓦片的身份副标（真线报告 2026-10-24：切户后瓦片「看不出跟随」）。
 * 数据层跟随链本身在工作（切户后快照 displayVenue 正确翻转、瓦片读身份
 * 所的 venueRounds 行），但当前生产只有 900s 单族——两所行数字逐字节相同
 * （同一 (venue,duration) 纪元取整必然同值），加上两账户均零成交，切户在
 * 数字上不可见；瓦片标签又写死「当前轮次」四字，没有任何标识说明这口钟
 * 属于谁。补一个与 balanceTitle/accountBadge 同口径的身份标注：身份所在
 * 场（displayVenue 或账户绑定）时标出所名（+ 族时长，行带 durationSec
 * 时），行缺席/老内核回落全局块时如实标「全局」——不猜。
 */
const roundTileTitle = computed(() => {
  const v = identityVenue.value
  const dur = venueRound.value?.durationSec
  if (v) return dur ? `当前轮次 · ${v} · ${Math.round(dur / 60)}m` : `当前轮次 · ${v}`
  return '当前轮次 · 全局'
})
// E28 (§9.5) + issue 561: the 当前持仓 table is scoped to the display account
// (same filter as 行情页; unattributed rows from a pre-E28 core stay visible).
// issue 561（裁决 1）后余额瓦片同样是账户自有读数（account.list 行）——
// 上方「余额瓦片故意不按账户过滤」的旧口径随进程级换源一并废除。
// issue 981: snap.positions 只来自 open_positions()，无 closed/exitRole/status
// 字段，旧过滤恒空转，直接取按账户过滤后的结果。
const positions = computed(() =>
  filterByAccount(snap.value?.positions ?? [], store.activeAccount).rows,
)
const engine = computed(() => snap.value?.stats ?? {})

/**
 * 引擎计数卡的口径标注（真线报告 2026-10-24：切户后「引擎计数没跟随账户」）。
 * 数据链定谳（为什么切不动）：
 *   快照 stats 链 = 内核 CoreStats（service.rs，进程内单份、自 boot 饱和累计，
 *   books/rounds 在 on_book/on_rollover 事件路径上自增、evaluations/signals
 *   在评估循环上自增，均不带 accountId 维度）→ IpcClient::stats（空参
 *   engine.stats）→ UiSnapshot.stats（EngineStatsView）→ 网关 render_json_full
 *   原样透传 → /api/snapshot → Overview 的 counters。内核唯一带账户维的
 *   engine.stats 面是 `strategies` 行（engine.stats?accountId= 的
 *   strategy_stats_for_account 切片），顶层的 books/rounds/evaluations/
 *   signals/placeRejected 是进程级事件计数，切片在内核侧就不成立 —— 强行
 *   按 venue 摊分是把一个事实掰成五个错数。所以修的是归属可见性而不是
 *   数字：issue 592 的死字「进程级」升级为身份标注（与 roundTileTitle/
 *   balanceTitle 同口径）—— 显示账户在场时标出「进程级 · {account}」，
 *   副行点明数字属于内核进程而非该账户；账户未定（快照/账户簿未到的一
 *   拍）回落「进程级」——不猜。未平仓浮动合计仍是例外：读上方已按账户
 *   过滤的持仓集，是账户切片读数。
 */
const hasAccountEngineSlice = computed(
  () => Boolean(store.activeAccount && engine.value.byAccount != null),
)
const accountEngineCounters = computed(() => {
  const id = store.activeAccount
  const map = engine.value.byAccount
  if (!id || !map) return null
  return map[id] ?? { signals: 0, placeRejected: 0, venueRejected: 0 }
})
const engineCounterScope = computed(() => {
  const id = store.activeAccount
  if (id && hasAccountEngineSlice.value) return `账户切片 · ${id}（行情进程级）`
  return id ? `进程级 · ${id}` : '进程级'
})
/** 卡标题：静态四字 + 口径尾巴，与 roundTileTitle 的「当前轮次 · {venue}」
 * 同一形态 —— 标题自己说出口径，不依赖角落里的灰字被看见。 */
const engineCounterLabel = computed(() => `引擎计数 · ${engineCounterScope.value}`)

/**
 * Feed counters (books/spots/rounds/evaluations) are shared process-wide;
 * decision/rejection counters (signals/placeRejected) are sliced by the active
 * account via `stats.byAccount[activeAccount]` when the core supplies it.
 */
const counters = computed(() => {
  const scoped = accountEngineCounters.value
  const signals = scoped ? (scoped.signals ?? 0) : engine.value.signals
  const placeRejected = scoped ? (scoped.placeRejected ?? 0) : engine.value.placeRejected
  return [
    { label: '订单簿', value: compact(engine.value.books), tone: 'default' as const },
    { label: '现货价', value: compact(engine.value.spots), tone: 'default' as const },
    { label: '轮次', value: num(engine.value.rounds), tone: 'default' as const },
    { label: '评估', value: compact(engine.value.evaluations), tone: 'default' as const },
    { label: '信号', value: compact(signals), tone: 'gold' as const },
    {
      label: '下单被拒',
      value: compact(placeRejected),
      tone: (placeRejected ?? 0) > 0 ? ('down' as const) : ('default' as const),
    },
  ]
})

/**
 * 趋势确认 token（TUI Markets 卡 `trend confirmed:` 行的同源数据 —— 引擎
 * `confirmed_tokens()`，wire 上由快照 stats.confirmed 携带，排序在内核侧
 * `engine_stats_at` 做过）。原始 id 是几十位的十进制长串，全量展示不可读，
 * TUI 也只打前缀 —— 这里沿用同一形态：前 8 字符 + 省略号，至多 6 个，
 * 溢出以 +N 收尾，完整列表进 title 悬停可见。老内核/无引擎不带该键 →
 * 空数组 → 整块不渲染（缺省诚实，不冒充「零确认」）。
 */
const confirmedTokens = computed(() => snap.value?.stats?.confirmed ?? [])
const confirmedPreview = computed(() => {
  const take = confirmedTokens.value.slice(0, 6).map((t) => `${t.slice(0, 8)}…`)
  const more = confirmedTokens.value.length > 6
    ? ` (+${confirmedTokens.value.length - 6})`
    : ''
  return `${take.join(', ')}${more}`
})

// 浮动合计读的是上面已按账户过滤后的持仓集合（数字与当前持仓表同口径）。
// 口径必须是美元（issue 744）：内核 `unrealizedPct` 是百分数
// （(现价-入场)/入场*100），那是行内「浮动」列的展示口径；合计若拿百分数
// 乘份额再当钱显示（signedMoney），10 股 @0.50→0.05 会显示 -900「U」而真实
// 只有 -4.50。美元浮盈 = (现价-入场) × 份额。`shares` 老内核可能缺省，
// `Number(p.shares) || 0` 兜底成 0；价格缺位产生的 NaN 也被末尾 `|| 0` 吞掉。
const unrealized = computed(() =>
  positions.value.reduce(
    (a, p) => {
      // `markObserved === false` = 该 token 没有任何 venue 报价，`currentPrice`
      // 只是 0 哨兵。把它折进合计等于宣称「本金全亏」——R7.1 L4 明令禁止
      // 用默认值继续跑。老内核不带此字段（undefined），按已观测处理。
      if (p.markObserved === false) return a
      const shares = Number(p.shares) || 0
      return a + ((Number(p.currentPrice) - Number(p.entryPrice)) * shares || 0)
    },
    0,
  ),
)

/**
 * 新手线索（issue 381 产品化）：面板在跑但还没有任何启用的策略 —— 数据已经能看，
 * 机器人还不能动。一条安静的指路行，与首次引导卡同一规则：指向下一步该去
 * 的页（主导航「策略」项），不自作主张改成别的话术。
 *
 * 「启用」的口径 = (账户,策略) 复合键（issue 552 审计）：非 default 账户
 * 下读 `accounts` 字段（该策略有 live scope = 启用集点名了它），行不带
 * `accounts`（老内核/降级面）才回落 master-power 位 `enabled` —— 全局
 * 开关关着、账户启用集点名了的策略是真在跑的，只读 `enabled` 会误报。
 */
const needsStrategyHint = computed(() => {
  if (snap.value === null) return false
  return activeAccountStrategies.value.length === 0
})

/**
 * issue 1199 R2: the kernel opened its risk database and it is EMPTY (zero
 * rows, no import marker — the boot WARN's fact). The panel's reads and
 * writes land in a fresh file; old `.env` data is not in it. A quiet amber
 * pointer to the fix (import or populate), never a silent "0" — the store
 * being empty is a state, not a value. Older cores omit `dbEmpty`; absent
 * claims nothing.
 */
	const dbEmpty = computed(() => snap.value?.stats?.dbEmpty === true)
</script>

<template>
  <template v-if="snap">
    <!-- beginner hint: the panel is live but the robot is not yet allowed to act -->
    <AlertBanner v-if="needsStrategyHint" tone="info" class="mb-3.5">
      机器人还没有启用任何策略 —— 到
      <span class="font-semibold text-fg">策略</span>
      页内打开开关后，成交与裁决会出现在这里。
    </AlertBanner>

    <!-- issue 1199 R2: the risk DB is open but carries no data — the panel is
         reading/writing a fresh store while the operator believes their old
         settings are live. Amber pointer, never a silent zero. -->
    <AlertBanner v-if="dbEmpty" tone="warn" class="mb-3.5">
      风控数据库为空 —— 面板的读写正在落一个新建的空库，旧 .env
      配置未在其中。用导入器迁移旧数据（import_v1），或直接在面板中重新设置。
    </AlertBanner>

    <!-- KPI row -->
    <div class="grid gap-3.5 sm:grid-cols-2 xl:grid-cols-4">
      <StatTile
        :label="balanceTitle"
        :value="equityHeadline(accountBalance.equity)"
        :tone="isDry ? 'gold' : 'default'"
      >
        <template #sub>
          <!--
            issue 179（R7.1 L5）：`AccountView` 没有 `equity` / `opening_equity`
            字段，面板无法计算权益 —— 所以 headline 恒为「—」，且**不再**用
            `money(cash)` 冒充（那会把「本金 ＋ 本次会话净利」印成账户权益）。
            副行只列两项真实存在的账本读数：累计净利（`cumulativeNetPnl`，
            账本 SSOT）与该账户自有现金的可用/预留。等式文案（本金 ＋ 净利）
            已删除：`seeded_total` 是累计种子入金、不是期初权益，等式不成立。
          -->
          <template v-if="store.activeAccountRow">
            账本净利 <RollingNumber :value="accountBalance.net === null ? '—' : signedMoney(accountBalance.net)" /> ·
            可用 <RollingNumber :value="money(accountBalance.available)" /> · 预留 <RollingNumber :value="money(accountBalance.reserved)" />
          </template>
          <!-- 账户行未到的一拍：读数来自快照顶层的进程级账本，不再逐字段冒充账户级。 -->
          <span v-else>账户行未到 · 本拍为进程级读数</span>
        </template>

        <!--
          No cash-ledger footnote beside the headline: the headline is 「—」
          whenever equity is unknown, and the cash ledger is already spelled out
          on the sub line as 可用/预留. Printing the same cash figure twice under
          two labels is what let one of them pass for equity.
        -->
        <div v-if="isDry" class="mt-2 flex items-center gap-1.5 text-[10.5px] text-faint-fg">
          <CircleDot class="size-3" /> 模拟资金，非真实资产
          <template v-if="accountBadge">
            <span class="opacity-50">·</span>
            <!-- 账户标识符不是读数（不滚动），故不进 num 槽位（round-header 门禁）。truncate 保证长账户名/venue 不换行，宁可截断不出界 -->
            <span class="min-w-0 truncate">{{ accountBadge }}</span>
          </template>
        </div>
        <div v-else-if="accountBadge || walletAddr" class="mt-2 text-[11px] text-faint-fg">
          <!-- 账户标识符不是读数（不滚动），不进 num 槽位（round-header 门禁）；
               num 只包钱包地址这一标识符（TEXT_MARKERS 豁免 shortAddr）。 -->
          <span v-if="accountBadge">{{ accountBadge }}</span>
          <span v-if="accountBadge && walletAddr" class="opacity-50"> · </span>
          <span v-if="walletAddr" class="num">{{ shortAddr(walletAddr) }}</span>
          <!-- 钱包地址目前是快照顶层单值（进程级身份）：显示账户带 venue
               绑定时如实标注，免得读成「每个账户各有一个地址」。 -->
          <span v-if="walletAddr && store.activeAccountVenue" class="opacity-50">
            · {{ store.activeAccountVenue }} 钱包（进程级单值）
          </span>
        </div>
      </StatTile>

      <StatTile
        :label="roundTileTitle"
        :value="roundDisplay ? `#${roundDisplay.slot}` : '—'"
        :roll="false"
        :tone="roundCanTrade ? 'up' : 'gold'"
      >
        <template #sub>
          <span v-if="roundDisplay" class="figures">{{ duration(roundDisplay.ageSec) }} 已过 · {{ duration(roundTimeLeft) }} 剩余</span>
          <!-- issue 488: 行情插件活跃但轮次空 = 数据源没到达（网络/代理），不是「等待插件」。 -->
          <span v-else-if="snap?.marketActiveName">行情插件 {{ snap?.marketActiveName }} 活跃，等待轮次数据</span>
          <span v-else>等待行情插件</span>
        </template>
        <div v-if="roundDisplay" class="mt-2 flex items-center gap-2">
          <Badge :variant="roundCanTrade ? 'up' : 'gold'" dot>{{ roundCanTrade ? '可交易' : '等待窗口' }}</Badge>
        </div>
      </StatTile>

      <!-- 已平仓交易卡：与运行模式卡片同款 StatTile 布局，第四行胜/负徽章独立出 sub，与当前轮次卡片的“可交易”徽章同中轴线 -->
      <StatTile
        label="已平仓交易"
        :value="pct(trades.winRate)"
        :roll="false"
        tone="gold"
      >
        <template #action>
          <Badge variant="default">{{ trades.count }} 笔</Badge>
        </template>
        <template #sub>
          <span class="text-[11px] text-faint-fg">胜率</span>
        </template>
        <div v-if="trades.win !== undefined || trades.loss !== undefined" class="mt-2 flex items-center gap-2">
          <Badge v-if="trades.win !== undefined" variant="up">
            <ArrowUpRight class="size-3" />
            <span>{{ trades.win }}</span>
          </Badge>
          <Badge v-if="trades.loss !== undefined" variant="down">
            <ArrowDownRight class="size-3" />
            <span>{{ trades.loss }}</span>
          </Badge>
        </div>
        <p v-if="trades.unknownPnlCount" class="mt-2 flex items-center gap-1 text-[10px] text-faint-fg">
          <span class="opacity-60">含 {{ trades.unknownPnlCount }} 笔未知盈亏（不计胜负）</span>
        </p>
      </StatTile>

      <!-- Words, not figures: DRY / LIVE never rolls, so it stays plain text. -->
      <StatTile
        label="运行模式"
        :value="(snap.mode ?? '—').toUpperCase()"
        :roll="false"
        :tone="snap.mode === 'dry' ? 'gold' : 'up'"
      >
        <template #sub>
          {{ snap.connected ? '引擎已连接' : '引擎未连接' }}
          <template v-if="positions.length"> · <RollingNumber :value="positions.length" /> 持仓</template>
        </template>
        <div class="mt-2 flex items-center gap-1.5">
          <ShieldCheck class="size-3.5" :style="{ color: snap.mode === 'dry' ? 'var(--primary)' : 'var(--up)' }" />
          <span class="text-[10.5px] text-faint-fg">
            {{ snap.mode === 'live' ? '实盘已连接' : 'Live 交易未启用' }}
          </span>
        </div>
      </StatTile>
    </div>

    <!-- equity + counters -->
    <div class="mt-3.5 grid gap-3.5 xl:grid-cols-[1.55fr_1fr]">
      <PnLCurveCard />

      <Card>
        <CardHeader :label="engineCounterLabel">
          <!-- 引擎计数是内核进程级事实（feed/评估/信号自 boot 起累计），无
               账户切片 —— 与余额/持仓的账户自有读数不同源，如实标注归属
               （engineCounterScope：显示账户在场时点名账户，免得读成该账
               户自己的计数）。未平仓浮动合计是例外：它读上方已按账户过滤
               的持仓集，是账户切片读数。 -->
          <template #action>
            <span class="text-[10px] text-faint-fg">{{ engineCounterScope }}</span>
          </template>
        </CardHeader>
        <div class="grid grid-cols-2 gap-x-5 gap-y-3.5 sm:grid-cols-3 xl:grid-cols-2">
          <div v-for="c in counters" :key="c.label" class="min-w-0">
            <div class="label-micro">{{ c.label }}</div>
            <div
              class="stat-num mt-1 text-[19px] leading-none"
              :class="{
                'text-gold': c.tone === 'gold',
                'text-down': c.tone === 'down',
              }"
            ><RollingNumber :value="c.value" /></div>
          </div>
        </div>
        <div
          v-if="confirmedTokens.length"
          class="mt-4 border-t border-line pt-3"
        >
          <div class="flex items-center justify-between text-[11.5px]">
            <span class="text-faint-fg">趋势确认</span>
            <span class="text-[10.5px] text-faint-fg num"><RollingNumber :value="confirmedTokens.length" /> 币</span>
          </div>
          <div class="mt-1 truncate text-[10.5px] text-faint-fg num" :title="confirmedTokens.join(', ')">
            {{ confirmedPreview }}
          </div>
        </div>
        <div
          v-if="unrealized"
          class="mt-4 flex items-center justify-between border-t border-line pt-3 text-[11.5px]"
        >
          <span class="text-faint-fg">未平仓浮动合计</span>
          <span class="stat-num" :class="unrealized >= 0 ? 'text-up' : 'text-down'">
            <RollingNumber :value="signedMoney(unrealized)" />
          </span>
        </div>
	      </Card>
	    </div>

	    <!-- rejection attribution + positions -->
    <div class="mt-3.5 grid gap-3.5 xl:grid-cols-2">
      <Card>
        <CardHeader label="策略拒单原因分布">
          <template #action>
            <Badge variant="default"><RollingNumber :value="activeAccountEnabledStrategyCount" /> 策略</Badge>
          </template>
        </CardHeader>
        <RejectionChart :rows="ordinaryStrategyRows" :height="210" />
      </Card>

      <Card dense>
        <CardHeader label="当前持仓">
          <template #action>
            <Badge :variant="positions.length ? 'gold' : 'default'"><RollingNumber :value="positions.length" /></Badge>
          </template>
        </CardHeader>
        <div v-if="positions.length" class="-mx-1 overflow-x-auto">
          <table class="w-full text-[13px]">
            <thead>
              <tr class="text-left">
                <th class="label-micro px-2 pb-2">资产</th>
                <th class="label-micro px-2 pb-2">方向</th>
                <th class="label-micro px-2 pb-2 text-right">入场</th>
                <th class="label-micro px-2 pb-2 text-right">现价</th>
                <th class="label-micro px-2 pb-2 text-right">份额</th>
                <th class="label-micro px-2 pb-2 text-right">浮动</th>
                <th class="label-micro px-2 pb-2 text-right">剩余</th>
                <th class="label-micro px-2 pb-2 text-right">操作</th>
              </tr>
            </thead>
            <tbody>
              <tr
                v-for="(p, i) in positions"
                :key="`${p.asset}-${i}`"
                class="border-t border-line transition-colors hover:bg-panel-2"
              >
                <td class="px-2 py-2.5 font-semibold">{{ p.asset }}</td>
                <td class="px-2 py-2.5">
                  <Badge :variant="p.direction === 'up' ? 'up' : 'down'">
                    {{ p.direction.toUpperCase() }}
                  </Badge>
                </td>
                <td class="px-2 py-2.5 text-right num text-muted-fg"><RollingNumber :value="Number(p.entryPrice).toFixed(3)" /></td>
                <td class="px-2 py-2.5 text-right num">
                  <RollingNumber v-if="p.markObserved !== false" :value="Number(p.currentPrice).toFixed(3)" />
                  <span v-else class="text-muted-fg">—</span>
                </td>
                <td class="px-2 py-2.5 text-right num text-muted-fg"><RollingNumber :value="p.shares ?? '—'" /></td>
                <td
                  class="px-2 py-2.5 text-right num font-semibold"
                  :class="p.unrealizedPct >= 0 ? 'text-up' : 'text-down'"
                ><RollingNumber :value="`${Number(p.unrealizedPct) >= 0 ? '+' : ''}${Number(p.unrealizedPct).toFixed(1)}%`" /></td>
                <td class="px-2 py-2.5 text-right num text-faint-fg">
                  <RollingNumber :value="p.remainingSec !== undefined ? duration(p.remainingSec) : '—'" />
                </td>
                <td class="px-2 py-2.5 text-right">
                  <!-- issue 684：仅已过期（remainingSec <= 0）的行给清除 —— 活轮
                       持仓内核拒绝（那是 positions.exit 的活）。判定在内核，
                       按钮只做确认。 -->
                  <button
                    v-if="(p.remainingSec ?? 1) <= 0"
                    class="text-[11.5px] font-medium text-down underline decoration-dotted decoration-line underline-offset-2 transition-colors hover:opacity-80 disabled:opacity-40"
                    :disabled="clearingId !== null"
                    :title="`清除 ${p.id}（已过期且裁决未到，按兜底价平账并写审计）`"
                    @click="clearExpiredPosition(p.id)"
                  >
                    {{ clearingId === p.id ? '清除中…' : '清除' }}
                  </button>
                  <span v-else class="text-faint-fg">—</span>
                </td>
              </tr>
            </tbody>
          </table>
          <!-- issue 684 清除反馈：成功/失败都落在表格正下方，行内文案 = 内核回执。 -->
          <p v-if="clearMsg" class="px-2 pt-2 text-[11.5px] text-up">{{ clearMsg }}</p>
          <p v-if="clearErr" class="px-2 pt-2 text-[11.5px] text-down">{{ clearErr }}</p>
        </div>
        <EmptyState v-else text="无持仓" hint="启用策略后，成交平仓即出现在这里。" compact />
      </Card>
    </div>

  </template>

  <Card v-else class="mt-3.5">
    <EmptyState
      :loading="store.loading"
      text="暂无快照数据"
      hint="网关在线时会自动拉取；持续为空请确认 blitzkrieg-core 已启动。"
    />
  </Card>
</template>
