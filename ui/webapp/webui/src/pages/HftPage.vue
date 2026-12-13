<script setup lang="ts">
/**
 * 行情面板 — 事件合约通用模板页（源自 ui/hft.html）。倒计时条、行情卡、
 * 权益曲线、胜率分布、交易统计、持仓/历史瀑布流（全量、过滤器、分页），
 * 以及 hft.html 的提示音（盈/亏/开仓/熔断）。数据全部来自 /api/snapshot。
 *
 * issue 781：脚本按职责拆成四个 domain composable（useAlertSounds /
 * useTradeBook / useEngineControl / useOrders；issue 1199 D10 后 useAlertSounds
 * 的挂载点在 App.vue 壳层，本页不再调用）。**身份与 venue 跟随链留在
 * 本页**：identityVenue / activeVenue / venue* 门 / visiblePrices /
 * visibleBooks / venueRound / identityDurSec / balanceAccount* 被
 * hft-venue-switch、account-venue、round-header、display-account、
 * account-rounds、history-tab 等门禁按逐字源码形状钉住 —— 搬走即门禁红灯，
 * 不是瘦身。页面仍是这些读数的唯一出口，模板绑定逐字未动。
 */
import { computed, onUnmounted, ref, watch } from 'vue'
import { useIntervalFn, useIntersectionObserver } from '@vueuse/core'
import { Activity, Play, Square, Bell, BellOff, X, Clock, Filter, Info, Timer, RefreshCw, Download } from 'lucide-vue-next'
import { api, marketTypeLabel, type MarketPrice, type Position, type TradeRow, type AssetBook, type OrderRow, type NetCheckDoc } from '@/api/client'
import { accountFrozen, lastErrorBanner } from '@/lib/safety'
import { usePanelStore } from '@/stores/panel'
import { useCadenceStore } from '@/stores/cadence'
import { useTheme } from '@/lib/theme'
import {
  num, money, signedMoney, winRateOf, winRateValue, pct, signedPct, cents, mmss, duration,
} from '@/lib/format'
import { useAccountBalance } from '@/lib/account-balance'
import { filterByAccount, filterByVenue } from '@/lib/account-filter'
import { newestFirst, positionExpired, isKnownPnl, winLossFlat, collapsePairTrades, collapsePairPositions } from '@/lib/trades'
import { roundEndSec, exchangeUpdownUrl } from '@/lib/round-id'
import { selectCurrentRound, currentRoundBarFraction, currentRoundSpanSec, currentRoundLeftSec } from '@/lib/current-round'
import { stepCountdownSelfHeal, emptyHealState } from '@/lib/countdown-self-heal'
import { feedStaleness } from '@/lib/feed'
import { useRoundDuration } from '@/lib/round-duration'
import { useTradeBook } from '@/composables/useTradeBook'
import { useEngineControl } from '@/composables/useEngineControl'
import { useOrders } from '@/composables/useOrders'
import Card from '@/components/ui/card/Card.vue'
import CardHeader from '@/components/ui/card/CardHeader.vue'
import Badge from '@/components/ui/badge/Badge.vue'
import Button from '@/components/ui/button/Button.vue'
import SegmentedControl from '@/components/ui/segmented/SegmentedControl.vue'
import EmptyState from '@/components/ui/empty/EmptyState.vue'
import AlertBanner from '@/components/ui/alert/AlertBanner.vue'
import Tooltip from '@/components/ui/tooltip/Tooltip.vue'
import RollingNumber from '@/components/ui/roll/RollingNumber.vue'
import ConfirmWordDialog from '@/components/ui/confirm/ConfirmWordDialog.vue'
import PriceGrid from '@/components/hft/PriceGrid.vue'
import DepthCard from '@/components/hft/DepthCard.vue'
import KlineCard from '@/components/hft/KlineCard.vue'
import StatsRow from '@/components/hft/StatsRow.vue'
import JournalCard from '@/components/hft/JournalCard.vue'
import TradesTables from '@/components/hft/TradesTables.vue'

const store = usePanelStore()
const { sound, toggleSound } = useTheme()
const snap = computed(() => store.snapshot)
/** Market-section SSOT: one kernel-published object per account. */
const currentRound = computed(() =>
  selectCurrentRound(snap.value, store.activeAccount ?? 'default'),
)
const healState = ref(emptyHealState())
const healMsg = ref('')
const lastHealRoundId = ref<number | undefined>(undefined)


// issue 1294：成交面降级信号（raw 快照字段，旧内核缺失 → undefined = 健康）。
// 任何 history/曲线/统计视图在它非空时都不能把空行读成「没有成交」。
const tradesDegrade = computed(() => snap.value?.tradesDegrade ?? null)

// Fast tick: shared 2s snapshot cadence (HFT pacing), faster than the shell's 15s.
// Pacing is a persisted preference (E8-d 设置); off turns this tab watch-only.
// The timer lives in the cadence store so the K-line chart can share the beat.
const cadence = useCadenceStore()
cadence.startSnapshotWatch()
onUnmounted(() => { cadence.stopSnapshotWatch() })

// ── alert sounds ─────────────────────────────────────────────────────────────
// issue 1199 D10：挂载点已提升到 App.vue 壳层（本页无 KeepAlive，切页即卸
// 载 —— 唯一挂载点留在这页时总览/设置页全程无声）。差分逻辑仍在
// composables/useAlertSounds.ts（成交/持仓/交易冻结/日亏熔断/账户冻结门），
// 本页不再调用。

// ── market identity ─────────────────────────────────────────────────────────
// 倒计时卡的身份行（徽章/名字/slot/已过秒数）的身份唯一源（issue 559，随
// issue 561 收敛）：显示账户 —— 内核快照顶层的 displayAccount/displayVenue
// （内核 durable 存储持久化 + 运行时生效的独立事实）。issue 561（面板唯
// 一可信账户源裁决）后 store.activeAccountVenue 本身就派生自快照
// displayVenue（account.list 行派生仅作快照缺字段时的回落），回落链合流为
// 一条：快照在场全听内核的 —— 包括 displayVenue 为空串（显示账户未绑定 =
// 可交易任意交易所，回落全局读数）；字段没来（老内核）才退回绑定派生。
// （该段只换账户源引用；倒计时重建逻辑本批留白 —— 并行批次在改，主会话
// merge。）
const identityVenue = computed<string>(() => {
  const s = snap.value
  if (s?.displayAccount !== undefined || s?.displayVenue !== undefined) {
    return s?.displayVenue ?? ''
  }
  return store.activeAccountVenue
})

// issue 943 ③：本页倒计时跟随的账户（快照 displayAccount 直接读，与
// identityVenue 同一显示指针；老内核缺字段回落 null → 永不冻结）。
const identityAccount = computed<string | null>(
  () => snap.value?.displayAccount ?? null,
)
// 该账户被冻结时倒计时必须停下：内核的轮钟照跑（平仓还在流），但挂钟读数
// 会把「没在交易」读成「一切正常」。停法 = 本地插值不再前进（serverLeft/
// serverAt 冻在场值，leftSec 钉在冻结瞬间的残值），新钟首帧也不换锚 ——
// 解锁瞬间从钉住的残值继续本地插值，等下一帧 server 值自然校准。
const lastError = computed(() => lastErrorBanner(snap.value?.stats, false))
// issue 943 ③：日损失限额（RISK_REJECTED）由内核只写 lastError、不一定置
// accountFreezes，所以 accountFrozen() 可能读不到。把 lastErrorBanner 的
// RISK_REJECTED 紧急横幅也并入 frozenClock，让倒计时在日损失限额触发时
// 同步停走，与 Overview 的红色冻结横幅保持同一判据。
const frozenClock = computed(() =>
  accountFrozen(snap.value?.stats, identityAccount.value) ||
  (lastError.value?.urgent && lastError.value?.code === 'RISK_REJECTED')
)
const marketName = computed(() => {
  if (!identityVenue.value) return snap.value?.marketActiveName ?? null
  return identityVenue.value
})
/**
 * 倒计时卡徽章的短文案：prediction 在徽章里只说「事件合约」——徽章宽度
 * 换取行情名可读空间；其余类型维持全称。MARKET_TYPE_LABELS 的全称仍是
 * 其他消费方（插件页 identity 徽章等）的口径，这里只做本卡的展示缩短。
 */
function shortMarketType(label: string): string {
  return label === '事件合约' ? '事件合约' : label
}
const marketTypeText = computed(() => {
  if (!identityVenue.value) return shortMarketType(marketTypeLabel(snap.value?.marketActiveType ?? null))
  const row = snap.value?.marketPlugins?.find((p) => p.name === identityVenue.value)
  return row
    ? shortMarketType(marketTypeLabel(row.type ?? row.kind ?? null))
    : shortMarketType(marketTypeLabel(snap.value?.marketActiveType ?? null))
})
const isDry = computed(() => snap.value?.mode === 'dry')

/**
 * Whether the engine is up.
 *
 * `connected` is the gateway's "core is reachable on the socket" flag, and the
 * core *is* the engine — 启动 spawns it, 停止 kills it — so reachability is the
 * running state. It stays accurate on a failed poll too: the web adapter answers
 * 200 with `connected: false` rather than erroring, so the store never keeps a
 * stale `true`. Declared beside the countdown state (not down at the engine
 * control block) because the lifecycle re-arm watcher below needs it before
 * that block runs.
 */
const engineUp = computed(() => snap.value?.connected ?? false)

// ── countdown: interpolate locally between server answers ────────────────────
// issue 550（症状②）根因修复（显示链半边）：轮次钟必须随「行情身份」重绑
// 定 —— 显示账户绑定 venue X 时，倒计时读 X 自己的钟（快照
// `round.venueRounds` 行，trading 侧 per-candidate 门同一口径），不再永远
// 读全局保守钟标量块（各 venue 到期最小值 = 通常是先接入的那个所）。
// issue 559 起「行情身份」的源是显示账户（identityVenue：displayVenue
// 优先，老内核回落账户绑定链）—— 卡的身份行与钟同一跟随规则，永远指向
// 内核显示面真正在跑的那个所。老内核没有 venueRounds（空表）→
// feature-detect 降级回全局标量块，现行为。venue 变化时旧钟的本地插值
// 残值必须清掉（serverLeft/serverAt/leftSec 归零再等新钟首帧），否则切到
// 无行情的新所时旧倒计时被本地时钟永远续跳。
// （本块引用 identityVenue —— 声明在其上方，快照字段缺省时回落
// activeVenue；init 惰性、watch 回调运行时才解引用，安全。）
const serverLeft = ref(0)
const serverAt = ref(0)
const countForVenue = ref('')
// 同一所并行多个轮次族时，切档位（5m↔15m）不改 venue，必须另记档位键，
// 否则倒计时在 deliberate 切换后仍沿用旧家族的插值值。
// dur 可为 undefined（roundSwitch.doc 尚未落地前），所以带 undefined 联合。
const countForDur = ref<number | undefined>(0)
const countForRound = ref<number | undefined>(undefined)
// 渲染值必须与插值锚点同区声明：immediate watch 的回调在 setup 同步段执行，
// 它会触碰 leftSec —— 声明落在 watch 之后时，带着在场快照挂载（重挂载路径）
// 会直接 ReferenceError（TDZ），整页挂载失败，只有刷新能救。这也是「行情页
// 空白、刷新才恢复」的另一种成因。
const leftSec = ref(0)

// 轮次读数/写路径（round_duration.get/set）：该账户 per-account 覆盖优先，
// 缺省回落 default 网格。doc 经 api.roundDuration() 异步落地，setup 期间为 null；
// 声明必须置于 venueRound 与立即 watch(snap) 之前，否则 setup 同步段读
// roundSwitch.doc.value 会命中 TDZ 并把整页挂载垮掉（ReferenceError 'O'）。
const roundSwitch = useRoundDuration()

/**
 * The round clock row of the identity venue (显示账户的 venue，老内核回落
 * active 账户绑定), if this core speaks venueRounds and the venue has an
 * observed clock. Empty binding (unbound display account) → no row: the
 * countdown follows the global scalar block like it always did.
 */
const venueRound = computed(() => {
  const v = identityVenue.value
  if (!v) return null
  const rows = snap.value?.round?.venueRounds
  if (!Array.isArray(rows) || rows.length === 0) return null
  // 同一交易所可并行多个轮次族（5m/15m…）：必须按该账户当前锚定的档位选
  // 行，否则 find 返回先进池的那个所（通常是先接入的 15m），把 15m 的钟
  // 标到切了 5m 的账户头上（行情切换 split-brain）。roundSwitch.doc 独立
  // 于 venueRound，这里不构成 computed 环；缺读数前退回 venue-only 选行。
  const dur =
    roundSwitch.doc.value?.perAccount?.[store.activeAccount ?? 'default'] ??
    roundSwitch.doc.value?.engineActiveSec ??
    roundSwitch.doc.value?.effectiveSec
  const exact =
    typeof dur === 'number' && dur > 0
      ? rows.find((r) => r.venue === v && r.durationSec === dur)
      : null
  // 缺读数（doc 尚未落地）时才退回 venue-only；档位已知但该族钟行还没到
  // 时必须返回 null，绝不能退回同 venue 的另一族（否则 5m↔15m 切换后
  // 倒计时和行情卡仍钉在先进池的那一族，切换控件看起来形同虚设）。
  if (typeof dur === 'number' && dur > 0) return exact ?? null
  return rows.find((r) => r.venue === v) ?? null
})

/**
 * 引擎生命周期重臂（本修复的扳机）。
 *
 * 行情页的 启动/停止 驱动的是引擎进程本身（网关 Supervisor spawn/kill）。
 * 停止后新内核从零启动：scanner 的内存轮钟（actual_end_time_ms）清零，要等
 * 新进程首批 in-band 到期声明（RoundMarkets → observe_end_time_for_venue）
 * 才有 venueRounds 行。这条边界上没有任何「身份 venue 变化」事件 ——
 * identityVenue 停机期间翻成空串、重启后又翻回来 —— 现有的
 * watch(identityVenue) 重绑链（issue 550/559 建）整个不触发，countForVenue
 * 与本地插值残值跨进程存活：fallback 分支被残留的真值键门死，倒计时停在
 * 上次状态或 00:00，直到浏览器刷新（重挂载重置组件状态）才恢复。
 *
 * 处置：引擎上线（false→true，含崩溃自愈）即把倒计时拨回「全新挂载」的
 * 起点清零。键清成 '' 让 fallback 分支立即用新内核的全局格钟接管（老内核
 * 无 venueRounds 时倒计时也能恢复）；等身份所自己的钟行到达，venue 分支
 * 按 countForVenue 卫兵照常重绑。watcher 必须建在下面的 watch(snap) 之前
 * —— 前端 watcher 按创建序 flush，保证先清残值、后喂新钟，同一帧不闪跳。
 */
watch(engineUp, (up, was) => {
  if (up && !was) {
    countForVenue.value = ''
    countForRound.value = undefined
    serverLeft.value = 0
    serverAt.value = 0
    leftSec.value = 0
  }
})

watch(snap, (s) => {
  // issue 943：冻结账户的钟不喂新值 —— serverLeft/serverAt 钉在冻结瞬间的
  // 场值（冻结后内核的 venue 钟照跑，但那不是交易在跑的钟）；解锁后下一帧
  // server 值自然重新校准。换 venue 的 key 清链照走（识别残值属 venue，不属
  // 冻结）。
  if (frozenClock.value) return
  const cur = currentRound.value
  if (!cur) {
    // No kernel currentRound yet: leave the market clock blank. Never fall
    // back to the process-default 15m `round` scalar (that is what made a
    // 5m account's bar walk a 15m length).
    return
  }
  const dur = cur.durationSec
  const roundKey = cur.roundId > 0 ? cur.roundId : cur.slot
  if (countForVenue.value !== identityVenue.value || countForDur.value !== dur || countForRound.value !== roundKey) {
    // Rebind when the account, family, or venue round id changes — including
    // a same-family roll (5m → next 5m). The old anti-bounce gate rejected
    // the new window's ~300s left after local interpolation had hit 00:00,
    // so the card stuck until a full remount.
    countForVenue.value = identityVenue.value
    countForDur.value = dur
    countForRound.value = roundKey
    serverLeft.value = 0
    serverAt.value = 0
    leftSec.value = 0
    healState.value = emptyHealState()
    healMsg.value = ''
    lastHealRoundId.value = roundKey
  }
  const nowMs = Date.now()
  const publishedLeft = currentRoundLeftSec(cur, nowMs)
  const interpolated = Math.max(0, Math.round(serverLeft.value - (nowMs - serverAt.value) / 1000))
  const justBound = serverAt.value === 0
  if (justBound || publishedLeft <= interpolated) {
    serverLeft.value = publishedLeft
    serverAt.value = nowMs
    leftSec.value = publishedLeft
  }
}, { immediate: true })

const { pause: stopTick } = useIntervalFn(() => {
  // issue 943：冻结期间本地插值不再前进 —— 挂钟上倒数的读数会把「没在交易」
  // 读成「一切正常」。leftSec 钉在冻结瞬间的残值；解锁后从场值续走，等下一
  // 帧 server 值重新校准（场值泄漏 ≤1 tick）。
  const nowMs = Date.now()
  if (!frozenClock.value) {
    leftSec.value = Math.max(0, Math.round(serverLeft.value - (nowMs - serverAt.value) / 1000))
  }
  const rid = currentRound.value?.roundId
  if (rid && rid !== lastHealRoundId.value) {
    lastHealRoundId.value = rid
    healState.value = emptyHealState()
    healMsg.value = ''
  }
  const step = stepCountdownSelfHeal({
    leftSec: leftSec.value,
    frozen: !!frozenClock.value,
    nowMs,
    state: healState.value,
  })
  healState.value = step.state
  if (step.action === 'heal') {
    healMsg.value = step.message ?? ''
    void store.refresh()
    store.reconnectLive()
  } else if (step.action === 'give-up') {
    healMsg.value = step.message ?? ''
  } else if (step.action === 'idle') {
    healMsg.value = ''
  } else if (step.message) {
    healMsg.value = step.message
  }
}, 500)
onUnmounted(() => { stopTick() })

const round = computed(() => snap.value?.round ?? null)
/**
 * 倒计时卡身份行读的轮次块：身份 venue（显示账户，老内核回落账户绑定）
 * 有自己的 venueRounds 行时读它（slot/已过秒随该所的钟），否则回落全局
 * 标量块（老行为）。与倒计时数字同一跟随规则 —— 全局块是各 venue 最早
 * 到期的保守钟，多插件下通常是先接入那个所的，直接显示会把新所轮次标成
 * 旧所的 slot。
 */
const roundDisplay = computed(() => {
  const cur = currentRound.value
  if (!cur) return null
  const span = currentRoundSpanSec(cur)
  const age = span > 0 ? Math.max(0, span - leftSec.value) : cur.ageSec
  return { slot: cur.slot, ageSec: age }
})
const leftText = computed(() => mmss(leftSec.value))
/** Fraction of the round still to run — drives the progress ring/bar. */
const leftFraction = computed(() => currentRoundBarFraction(currentRound.value, leftSec.value))
const urgent = computed(() => leftSec.value > 0 && leftSec.value <= 60)

// ── 盘口深度 (E8-c, engine.books) ───────────────────────────────────────────
const books = computed<AssetBook[]>(() => snap.value?.books ?? [])
/**
 * Whether THIS core serves depth at all: the field is absent on cores older
 * than the engine.books verb, and that must read differently from "the feed
 * hasn't delivered a book yet" — otherwise an old core's panel shows an
 * eternally loading chart instead of a stated capability boundary.
 */
const hasDepthData = computed(() => snap.value?.books !== undefined)

// venue 层（显示账户绑定交易所的下游过滤）：账户切换器就是交易所切换器 ——
// display 账户绑定了 venue X 时，页面只显示 X 的行；未绑定 = 可交易任意
// 交易所，页面也就显示全部。这层过滤按行数据的 venue 字段（issue 427）走，
// 与 accountId 过滤互补：pre-E28 无归属的旧行同样能被 venue 层过滤到。
// issue 561：venue 源 = store.activeAccountVenue，其内部已 display 优先
// （快照 displayVenue → account.list 行派生）—— 消费点不改写法。
const activeVenue = computed(() => store.activeAccountVenue)

// ── venue 跟随的 Loading 门（账户↔venue 解耦，2026-10 裁决）────────────────
// 切换账户且绑定交易所变化时：旧所的行情行必须立刻消失、显示 Loading，
// 新所首行数据到达才渲染 —— 决不允许旧所盘口残留被误读成新所报价。
//
// 实现是一个纯派生门：venue 变化即开（本地时间戳），此后快照里出现
// 「带新 venue 标签的行」才关。老内核/网关剥掉 venue 标签时
// （feature-detect：行无 venue 字段）走不了该判定 → 不显示 Loading、
// 行全显（无标签行不归属任何所）——永不因降级而卡死在加载态。
const venueSwitchAt = ref(0)
const venueSwitchFrom = ref('')
// 残值清理的统一扳机是「行情身份变化」而不是「账户切换」（issue 559）：
// 显示账户被面板切换器改写（display.account.set）或内核侧改了显示账户，
// 快照下一拍带来新 displayVenue —— identityVenue 变化即清键与本地插值
// 残值，等新所自己的钟行首帧重新起跳。账户绑定变化（老内核回落链）同样
// 流经这条 watch：两源合一，行为对老内核与 issue 550 完全保持。
watch(identityVenue, (nv, ov) => {
  if (nv === ov) return
  // 首帧挂载（ov===undefined）不开 Loading —— 没有旧可清。
  if (ov === undefined) return
  venueSwitchAt.value = Date.now()
  venueSwitchFrom.value = ov
  // issue 550（症状②）+ issue 561（裁决 4）倒计时重绑的扳机：身份 venue
  // 变化即【无条件】清倒计时的键与本地插值残值 —— 下一帧快照带新 venue
  // 自己的钟行，从它的首帧重新起跳；旧 venue 的残值（本地 500ms 插值在两
  // 次快照间会续跳）绝不跨 venue 存活。曾以「本帧快照存在钟行」作清键前
  // 提：切到一个「快照尚无钟行」的所时整段被跳过，countForVenue 仍钉在
  // 旧所——其残键为真值，watch(snap) 的 fallback 门（`!countForVenue.value`）
  // 永远进不去，倒计时愣在 00:00。清键对老内核同样安全：老内核的
  // countForVenue 从未被赋过键，清零是幂等空操作；fallback 分支只在「从未
  // 绑定过」时可达的语义不变（键仍是新 venue 名，不是 ''）。watch(snap) 内
  // `countForVenue.value !== identityVenue.value` 的选行键卫兵保持原样 ——
  // 本处只动清键窗口这一处。
  countForVenue.value = nv
  countForRound.value = undefined
  serverLeft.value = 0
  serverAt.value = 0
  leftSec.value = 0
})

/**
 * 「切换后新所数据已到达」的判定：本帧快照里存在 venue 标签 === 新绑定
 * 的行情行（prices 或 books 任一）。行不带标签（降级显示全部）时该判定
 * 恒 false —— 但那种核本就走不了 venue 过滤，Loading 门也随之不启用。
 */
const venueDataArrived = computed(() => {
  const v = activeVenue.value
  if (!v) return true
  const tagged = (rows: { venue?: string }[]) =>
    rows.some((r) => typeof r.venue === 'string' && r.venue !== '' && r.venue === v)
  return tagged(snap.value?.round?.prices ?? []) || tagged(snap.value?.books ?? [])
})

/**
 * Loading 门开着 = venue 已切换、新所数据未到、且行数据带 venue 标签
 * （feature-detect：无标签的降级面没有「等新所数据」可言，门永不开）。
 *
 * 轮次告警三修（2026-10-23）：门加 15s 超时释放 —— 数据永远不来（该所在
 * 当前轮次档位下 discovery 拿到空集）时不能永锁转圈；超时释放门后，
 * venueDiscoveryEmpty 的空判信号接手显示「可能不支持」提示（而不是永远
 * Loading）。超时窗口足够长：正常切换一拍（2s 快照）就到数据，15s 都没到
 * 只有「该所根本没有这种轮次的市场」一种解释。
 */
const VENUE_LOADING_TIMEOUT_MS = 15_000
const venueLoading = computed(() => {
  if (!venueSwitchAt.value) return false
  if (!activeVenue.value) return false
  const anyTagged =
    (snap.value?.round?.prices ?? []).some((r) => typeof r.venue === 'string' && r.venue !== '') ||
    (snap.value?.books ?? []).some((r) => typeof r.venue === 'string' && r.venue !== '')
  if (!anyTagged) return false
  if (venueDataArrived.value) return false
  // nowMs（2s tick）是重算驱动：快照静止时超时窗口也要能走完。
  return nowMs.value - venueSwitchAt.value < VENUE_LOADING_TIMEOUT_MS
})

/** 身份所轮长（round_duration.get 生效值）：该 ref 同时是挂单过期链的回落源
 * （identityDurSec）—— 一份读数两个消费点。读数落地前为 null，orderExpired
 * 在逐单当拍取值，无需重绑。声明必须置于 visiblePrices 与立即
 * watch([..., visiblePrices, ...]) 之前，否则 setup 同步段读 identityDurSec
 * 会命中 TDZ（ReferenceError 'tt'）。 */
// 身份所轮长回落源：跟 useRoundDuration 同一份 round_duration.get 读数，
// 随账户与写入后的 load() 一起更新。此前是一次性 then 赋值的 ref，保存
// 成功后行情卡/倒计时仍按旧档过滤，切换看起来没有生效。
const roundDurHintSec = computed<number | null>(() => {
  const acct = store.activeAccount ?? 'default'
  const declared = store.plugins?.marketPlugins.find((p) => p.name === activeVenue.value)?.supportedRoundSecs
  const raw =
    roundSwitch.doc.value?.perAccount?.[acct]
    ?? roundSwitch.doc.value?.engineActiveSec
    ?? roundSwitch.doc.value?.effectiveSec
    ?? null
  if (Array.isArray(declared) && declared.length > 0) {
    if (declared.length === 1) return declared[0]
    if (raw !== null && declared.includes(raw)) return raw
    const curDur = currentRound.value?.durationSec
    if (typeof curDur === 'number' && curDur > 0 && declared.includes(curDur)) return curDur
    return declared[0]
  }
  return raw
})

/** 身份所轮长：venueRound 行有 durationSec 就用它，缺席回落 roundDurHintSec，
 * 再缺省（读数未到）回落 900（orderExpired 逐单当拍取值，无需重绑）。 */
const identityDurSec = computed<number | null>(() => {
  const fromCurrent = currentRound.value?.durationSec
  if (typeof fromCurrent === 'number' && fromCurrent > 0) return fromCurrent
  const d = venueRound.value?.durationSec
  if (typeof d === 'number' && d > 0) return d
  return roundDurHintSec.value
})

/** 行情卡的可见行：Loading 门开着 = 清空（绝不残留旧所盘口）。 */
const visiblePrices = computed<MarketPrice[]>(() => {
  if (venueLoading.value) return []
  return currentRound.value?.prices ?? []
})

/** Exchange start-ts shown in the round header (and used as the event link). */
const roundIdDisplay = computed(() => {
  const id = currentRound.value?.roundId
  return (typeof id === 'number' && id > 0) ? id : null
})
const roundHref = computed(() => {
  const id = roundIdDisplay.value
  const dur = currentRound.value?.durationSec ?? 0
  const first = visiblePrices.value[0]
  const asset = first?.asset
  const venue = currentRound.value?.venue || identityVenue.value || marketName.value || ''
  if (!id || !dur || !asset || !venue) return null
  return exchangeUpdownUrl(asset, dur, id, venue, first?.conditionId)
})


/** 盘口深度卡的可见行：同一 Loading 门。 */
const visibleBooks = computed<AssetBook[]>(() => {
  if (venueLoading.value) return []
  return currentRound.value?.books ?? []
})

/** 未绑定态（''/undefined）：显示「该账户未绑定交易所」空态，不显示任何
 *  行情数据（旧行清空，指引去账户切换器绑定）。老面板/单账户（无账户读
 *  数）不算未绑定 —— 它们保持旧行为显示全部。issue 561：id 读 display 源
 *  （store.activeAccount 是 display 的兼容读数）。 */
const venueUnbound = computed(() => {
  const id = store.activeAccount
  if (!id) return false
  return activeVenue.value === ''
})

// ── 盘口/K线选中态（issue 781：搬到了 composables/useTradeBook.ts）────────────
// depthAsset / depthToken / activeBook / klineReady / klineSymbol 五件套在该
// composable 里；输入是页面钉住的 visibleBooks（venue Loading 门 + 过滤的
// 唯一出口），所以选中项随可见行重绑的行为不变。immediate watch 在调用点
// 同步建立（与搬出前的声明位置一致 —— 渲染值的 TDZ 时序未动）。
const { depthAsset, depthToken, activeBook, klineReady, klineSymbol } = useTradeBook(snap, visibleBooks)

/**
 * Feed liveness, so a stalled market-data feed cannot masquerade as a quiet market.
 *
 * The prices below are whatever the core last received; it keeps serving them
 * indefinitely. `feedStaleness` watches the orderbook counters (the only signal
 * that moves *with* the feed — see `lib/feed.ts`) and this page states the outage
 * instead of quoting stale prices as current.
 *
 * `nowMs` is ticked locally rather than read from the snapshot, so the banner
 * appears on its own a few seconds after the feed dies instead of waiting for the
 * poll that would have revealed it.
 */
const nowMs = ref(Date.now())
useIntervalFn(() => { nowMs.value = Date.now() }, 2000)
const feed = computed(() => feedStaleness(store.feedAt, nowMs.value))

// ── cumulative all-time totals (core summary preferred, rows as fallback) ────
// E28 (§9.5): the history is scoped to the panel's account — issue 561: that
// account is the DISPLAY account (唯一可信源; store.activeAccount reads it).
// issue 1282: 行源换深路径 store.fullHistoryRows（分页全史，分工见 store 注释）
// —— 快照顶层 tradeRows 只装最新 200 行（首屏背压），历史 tab / cumStats
// 行折叠读它会静默截断全史口径。历史 tab 的翻页仍是浏览器内瀑布分页
// （check:history 钉住），只是数据源不再依赖快照行数。
// `accountFilter.rows` is the account's slice of the log (unattributed rows
// from a pre-E28 core stay visible, see lib/account-filter). Every
// history-derived view (cumulative header, equity curve, filters, stats)
// reads the filtered list so the page cannot mix two accounts in one number.
const accountFilter = computed(() => filterByAccount(store.fullHistoryRows, store.activeAccount))
// （activeVenue 与 venue 跟随的 Loading 门在本文件上方定义 —— 行情/盘口/
// 历史/持仓共用同一 venue 视图。）
const historyRows = computed<TradeRow[]>(() =>
  filterByVenue(accountFilter.value.rows, activeVenue.value).rows,
)
/** Pair `merge` legs auto-collapsed into one PAIR row per condition for display & win/loss filtering. */
const displayHistoryRows = computed<TradeRow[]>(() => collapsePairTrades(historyRows.value))
const cumStats = computed(() => {
  // PR H (账户筛选修复): the kernel's per-account summary
  // (`/api/trades-summary` with the display account, issue 561) is the FIRST
  // choice — the log headline was global all-time and printed every account's
  // PnL under this page's account filter. The account-scoped read is
  // kernel-filtered, so it agrees with the rows on screen; the row-sum
  // fallback stays for older cores.
  // issue 282: 只认当前显示账户切片，绝不回落到全进程全局 snap.value.tradeSummary。
  // 当存在 pair `merge` 合并订单时，按合并后的 displayHistoryRows 统计胜率、
  // 盈亏笔数与最佳/最差单笔，避免 $0.50 拆腿把盈利配对误算成一盈一亏（拉低胜率至 50%）。
  const s = store.accountTradeSummary
  const hasSummary = Boolean(s && (s.totalTrades ?? 0) > 0)
  const rows = displayHistoryRows.value
  const hasPairMerges = rows.length < historyRows.value.length
  if (s && hasSummary && !hasPairMerges) {
    return {
      total: s.totalTrades ?? rows.length,
      gross: s.attributedGrossPnl ?? 0,
      fees: s.totalFees ?? 0,
      net: s.attributedNetPnl ?? 0,
      wins: s.wins ?? 0,
      losses: s.losses ?? 0,
      // 操作者裁决 2026-11-14：全站只有一种胜率口径 —— 与总览页「已平仓交易」
      // 卡同源（`wins / (wins + losses)`，0 笔 = 0.0%）。服务端 summary 缺
      // winRate 字段（老内核）时按同一公式由它自己的盈/亏计数复算，绝不把
      // 「不知道」写成形容词：分母为 0 时比值就是 0.0%，页面同时给出 0 盈 0 亏。
      winRate: winRateValue(s.winRate, s.wins ?? 0, s.losses ?? 0),
      // 服务端 summary 是已裁决的聚合：没有「未知盈亏行」的口径可言
      // （未知盈亏的行根本不进 summary 的 fold，是内核侧职责）。
      unknownPnlCount: 0,
      avgHold: s.avgHoldTimeSec,
      bestTradePnl: s.bestTradePnl,
      worstTradePnl: s.worstTradePnl,
      fromSummary: true,
    }
  }
  // 行折叠口径（含 pair 合并口径与老内核无 summary 回落）：未知盈亏（netPnlUsd
  // 读数缺失/非法）的行单独计数、不进分母 —— 折叠成 0 会稀释胜率与净额
  // （issue 1199 P0-4 现金真相红线）。net/gross 只汇总已知行；胜负计数同分母。
  const known = rows.filter(isKnownPnl)
  const unknownPnlCount = rows.length - known.length
  const net = known.reduce((x, t) => x + Number(t.netPnlUsd), 0)
  // 三分口径：平手笔（净利恰为 0）不进胜负分母，与内核 `metrics::Outcome` 同源。
  const split = winLossFlat(known)
  const wins = split.wins
  const fees = known.reduce((x, t) => x + (Number(t.feesUsd) || 0), 0)
  // 最佳/最差单笔与 summary 同口径（USD 净额），不再折叠 netPnlPct 百分数：
  // 百分数与美元金额不是同一量纲，折叠口径混用会把「最佳单笔」读成百分数，
  // 与 trade_summary 的 bestTradePnl/worstTradePnl 对不上。
  const usds = known.map((t) => Number(t.netPnlUsd)).filter((v): v is number => Number.isFinite(v))
  const holds = rows.map((t) => Number(t.holdTimeSec)).filter((v): v is number => Number.isFinite(v) && v > 0)
  const avgHold = holds.length
    ? holds.reduce((a, b) => a + b, 0) / holds.length
    : s?.avgHoldTimeSec
  return {
    total: rows.length,
    // `netPnlUsd` is already after fees, so gross is net plus the fees back —
    // NOT net itself, which would print the post-cost figure under a pre-cost
    // label and make the cost invisible.
    gross: net + fees,
    fees,
    net,
    wins,
    losses: split.losses,
    winRate: winRateOf(split.wins, split.losses),
    unknownPnlCount,
    avgHold,
    bestTradePnl: usds.length ? Math.max(...usds) : undefined,
    worstTradePnl: usds.length ? Math.min(...usds) : undefined,
    fromSummary: hasSummary,
  }
})

// ── balance (账户自有账本，唯一来源：useAccountBalance)
// issue 561（裁决 1）：瓦片换源到显示账户自有账本 —— account.list 行
// （内核 account_views 按 ledger_of(id) 读该账户账本），不再读快照顶层的
// 进程级 ledger.balance。切户后下一拍 refreshAccounts 镜像带回新账户的
// balance/available/reserved，读数随显示账户走；行未到的一拍回落空默认。
// issue 179：净利只认账本 SSOT（cumulativeNetPnl），权益（equity）恒为
// null → 显示「—」，禁止 seed + net 或拿现金账冒充（R7.1 L5）。
const accountBalance = computed(() => {
  const row = store.activeAccountRow
  if (!row) return null
  return useAccountBalance(row, cumStats.value.fees)
})
// 兜底一拍的诚实标注：行未到（或单账户部署）才说「进程级”；账户行在场
// 时读数就是显示账户的自有账本，不再有「显示账户的名字 + 进程级的钱」的
// 错位（issue 561 裁决 1 要消除的正是一句标注遮不住的错位本身）。
const balanceAccountNote = computed(() => {
  if (store.activeAccountRow) return ''
  const id = store.activeAccount
  if (!id || store.accounts.length <= 1) return ''
  return ` 当前读数是进程级账本的兜底显示（账户行未到）——下一拍账户簿到达后即随显示账户。`
})
const balanceAccountSuffix = (label: string): string => {
  const id = store.activeAccount
  if (!id || store.accounts.length <= 1) return label
  return `${label} · ${id}`
}
// issue 179：标签不再按「权益是否可算」切换（equity 恒为 null，兜底已删）。
// 卡片恒叫「账户权益」，未知时显示「—」—— 标签与读数不再有第二种含义。
const balanceLabel = computed(() => balanceAccountSuffix('账户权益'))

// 与 StatsRow 的 recon 接口保持兼容：始终存在一个 BalanceView 形状的对象，
// 账户行未到时给出空默认（不渲染编造的数字）。issue 179：equity 恒为 null
// （后端无该字段）→ 卡片显示「—」；cash 只作字段透传，不作为权益兜底。
const recon = computed(() => accountBalance.value ?? {
  net: null, fees: 0, gross: null, equity: null, cash: 0, reserved: 0, available: 0,
})

// ── history filters ─────────────────────────────────────────────────────────
const fTime = ref<'all' | 'today' | '7d'>('all')
const fAsset = ref('all')
const fOutcome = ref<'all' | 'win' | 'loss'>('all')
const fStrategy = ref('all')

const assetOptions = computed(() => [...new Set(historyRows.value.map((t) => t.asset).filter(Boolean))].sort())
const strategyOptions = computed(() =>
  [...new Set(historyRows.value.map((t) => t.strategy ?? '').filter(Boolean))].sort(),
)
const hasFilters = computed(
  () => fTime.value !== 'all' || fAsset.value !== 'all' || fOutcome.value !== 'all' || fStrategy.value !== 'all',
)
function resetFilters(): void {
  fTime.value = 'all'; fAsset.value = 'all'; fOutcome.value = 'all'; fStrategy.value = 'all'
}

const filteredRows = computed<TradeRow[]>(() => {
  const now = Date.now()
  const dayStart = new Date(new Date().setHours(0, 0, 0, 0)).getTime()
  const week = now - 7 * 86_400_000
  // 显示集 = 自动合并配对后的成交行 + 终态死单合成行（上方 terminalOrderRows）：
  // 先合并配对再按盈亏筛选，避免 $0.50 拆腿把盈利配对误判成一盈一亏。
  const kept = [...displayHistoryRows.value, ...terminalOrderRows.value].filter((t) => {
    const ts = t.exitTime ?? t.entryTime ?? 0
    if (fTime.value === 'today' && ts < dayStart) return false
    if (fTime.value === '7d' && ts < week) return false
    if (fAsset.value !== 'all' && t.asset !== fAsset.value) return false
    if (fStrategy.value !== 'all' && (t.strategy ?? '') !== fStrategy.value) return false
    // issue 1199 P0-4：未知盈亏的行（netPnlUsd 读数缺失/非法）既不进「仅
    // 盈利」也不进「仅亏损」—— 折叠成 0 会把它读成亏损，只在「全部」里出现。
    if (fOutcome.value !== 'all' && !isKnownPnl(t)) return false
    const pnl = Number(t.netPnlUsd)
    if (fOutcome.value === 'win' && !(isKnownPnl(t) && pnl > 0)) return false
    if (fOutcome.value === 'loss' && !(isKnownPnl(t) && pnl < 0)) return false
    return true
  })
  // Newest first for display; the totals below are order-independent.
  return newestFirst(kept)
})

const filteredStats = computed(() => {
  const rows = filteredRows.value
  // issue 1199 P0-4：净额/胜负只汇总未知盈亏之外的行；未知行单独计数（下方
  // 「含 N 笔未知盈亏」标注）。折叠成 0 会把它读成打平。
  const known = rows.filter(isKnownPnl)
  const net = known.reduce((a, t) => a + Number(t.netPnlUsd), 0)
  // 三分口径：平手笔不进胜负分母（同 `metrics::Outcome`）。
  const split = winLossFlat(known)
  return {
    count: rows.length,
    net,
    wins: split.wins,
    losses: split.losses,
    unknownPnlCount: rows.length - known.length,
  }
})

// ── waterfall pagination (30 per page, sentinel auto-loads) ─────────────────
const PAGE = 30
const visibleCount = ref(PAGE)
const sentinel = ref<HTMLElement | null>(null)
const hasMore = computed(() => visibleCount.value < filteredRows.value.length)
const visibleRows = computed(() => filteredRows.value.slice(0, visibleCount.value))

// Rewind to the first page when the FILTER changes — never when the data does.
// Watching `filteredRows` looked equivalent but is not: it is derived from the
// snapshot, and the 2s poll hands it a fresh array identity every tick, so the
// watcher fired on every poll and sent the operator's page count back to 30
// seconds after they clicked 加载更多.
watch([fTime, fAsset, fOutcome, fStrategy], () => { visibleCount.value = PAGE })

useIntersectionObserver(sentinel, ([entry]) => {
  if (entry?.isIntersecting && hasMore.value) visibleCount.value += PAGE
}, { rootMargin: '200px' })

// ── win-rate band distribution ──────────────────────────────────────────────
const winBands = computed(() => {
  const rows = displayHistoryRows.value
  const bands = [
    { label: '≥ +$1.00', tone: 'up' as const, test: (v: number) => v >= 1 },
    { label: '$0 – $1', tone: 'up' as const, test: (v: number) => v >= 0.01 && v < 1 },
    { label: '–$1 – $0', tone: 'down' as const, test: (v: number) => v <= -0.01 && v > -1 },
    { label: '≤ –$1.00', tone: 'down' as const, test: (v: number) => v <= -1 },
  ]
  // issue 1199 P0-4：未知盈亏的行不进任何 band（折叠成 0 会落进「–$1–$0」
  // 读成打平）。分布只画已知行；未知笔数由统计卡的「含 N 笔未知盈亏」
  // 披露（cumStats.unknownPnlCount，同一 historyRows）。
  const known = rows.filter(isKnownPnl)
  const counts = bands.map((b) => known.filter((t) => b.test(Number(t.netPnlUsd))).length)
  const max = Math.max(...counts, 1)
  return bands.map((b, i) => ({ ...b, count: counts[i], frac: counts[i] / max }))
})

// ── engine control（issue 781：搬到了 composables/useEngineControl.ts）────────
// busy / cmdMsg / control（--manage 与领养核的按钮可用性）/ exit + exitText
// （E12-c 崩溃告知）/ startHint / stopHint / send 的推导在该 composable 里；
// `engineUp` 仍由上方倒计时块持有（重臂 watch 必须先于 watch(snap) 建立，
// composable 只消费它）。在这里调用：snap 与 engineUp 均已声明，模板绑定的
// 名字逐字不变。
const { busy, cmdMsg, control, exit, exitText, startHint, stopHint, send } = useEngineControl(snap, engineUp)
// engineUp 已上移到倒计时块（引擎生命周期重臂 watch 需要它先于该块声明）。

// ── 空行情的判因（issue 488 空态的轮次分支）────────────────────────────────
// 行情卡空 + 插件已接入 + 引擎在跑时，有两条互斥的真相：网络/代理拦了数据源
// （issue 488 的原判读），或者交易所连得上但当前轮次档位根本没有市场——某些
// 所只带 15m/daily 两个轮次系列，其余档位 discovery 拿到的是空集（插件侧
// 「找不到」是诚实行为）。
//
// 判据用插件自己的 `net.check` 探针（缓存于网关，TTL 20s）：探针全通过 =
// 连接正常，空卡的原因指向轮次档位。不在前端硬编码任何交易所的支持表——
// 档位支持面是插件边界内的知识，面板只读探针的结论。
const roundHintDoc = ref<NetCheckDoc | null>(null)
const roundHintAsked = ref(false)
async function askRoundHint(): Promise<void> {
  if (roundHintAsked.value) return
  roundHintAsked.value = true
  try {
    roundHintDoc.value = await api.netCheck()
  } catch {
    roundHintDoc.value = null // 探针拿不到 → 维持 issue 488 的网络判读
  }
}
/** 空行情且判因已回答时是否走「轮次档位」文案。 */
const venueRoundUnsupported = computed(() => {
  if (visiblePrices.value.length > 0 || venueLoading.value) return false
  if (!marketName.value || !engineUp.value) return false
  // 轮次告警三修（2026-10-23）：快照空判信号（A-lite，零内核改动）——
  // 该 venue 既无 venueRounds 行（没开口钟 = discovery 从未带回该所在此
  // 轮次族的市场）又无该 venue 的 marketPrices 行（没行情），两条件同时
  // 成立且持续一个稳定窗口（VENUE_DISCOVERY_EMPTY_MS，防轮界瞬间合法为
  // 空的误报）→「当前交易所可能不支持此轮次」。原判据（netCheck 报告 ok）
  // 只证明连通性，证明不了「该所在当前轮长族下能发现市场」，保留为或支。
  if (venueDiscoveryEmpty.value) return true
  const rep = roundHintDoc.value?.report
  if (!rep) return false
  return rep.ok === true
})

/**
 * discovery 空判信号（三修之 1）：当前查看 venue 的钟行与行情行双缺席，
 * 自发现首拍起持续满 8s 才为真。轮界瞬间（旧轮到期、新轮市场尚未被
 * discovery 带回）两个集合可以合法地暂时为空 —— 稳定窗口滤掉这种抖动。
 * nowMs（2s tick）驱动重算：快照静止时窗口也要能走满。
 */
const VENUE_DISCOVERY_EMPTY_MS = 8_000
const venueDiscoveryEmptySince = ref(0)
const venueDiscoveryEmpty = computed(() => {
  if (!activeVenue.value || !engineUp.value || !marketName.value) {
    venueDiscoveryEmptySince.value = 0
    return false
  }
  if (visiblePrices.value.length || venueLoading.value || venueUnbound.value) {
    venueDiscoveryEmptySince.value = 0
    return false
  }
  const v = activeVenue.value
  const hasClockRow = (snap.value?.round?.venueRounds ?? []).some((r) => r.venue === v)
  const hasPriceRow = (snap.value?.round?.prices ?? []).some(
    (r) => typeof r.venue === 'string' && r.venue !== '' && r.venue === v,
  )
  if (hasClockRow || hasPriceRow) {
    venueDiscoveryEmptySince.value = 0
    return false
  }
  if (venueDiscoveryEmptySince.value === 0) {
    venueDiscoveryEmptySince.value = nowMs.value
    return false
  }
  return nowMs.value - venueDiscoveryEmptySince.value >= VENUE_DISCOVERY_EMPTY_MS
})

// 空行情卡出现时问一次探针；离开空态（数据到了）就复位 one-shot，让下一次
// 空态重新判因。探针缓存在网关侧（TTL 20s），重复触发不放大真实拨测。
watch([venueUnbound, venueLoading, visiblePrices, engineUp], () => {
  if (venueUnbound.value || venueLoading.value || visiblePrices.value.length || !engineUp.value) {
    roundHintAsked.value = false
    return
  }
  if (!marketName.value) return
  void askRoundHint()
}, { immediate: true })

/** 空态文案里的当前轮次档位名（5m/15m/1h/…）；非标档位回退秒数。
 *  读 `round_duration.get` 的生效值（config 驱动），不拿 age+left 反推。
 *  （ref 本身在 setup 早期已声明，见 visiblePrices 上方。） */
const roundDurLabel = computed(() => {
  const sec = roundDurHintSec.value
  if (!sec) return '当前档位'
  const labels: Record<number, string> = { 300: '5m', 900: '15m', 3600: '1h', 14400: '4h', 86400: 'daily' }
  return labels[sec] ?? `${sec}s`
})

/**
 * 轮次时间周期切换卡（2026-10-24 操作者指令：切换入口从设置 · 通用 挪到
 * 本卡 —— 盯盘时切周期不离开监视语境；设置页保留同源的第二卡面，共享
 * lib/round-duration.ts 一份读数与写路径）。点选档位即撤单/强平并切网格；
 * cli_or_env 显式参数在场时写入不赢，提示条如实说明。
 */

// 本单（立即生效，写入与清除同一确认门）：先查当前账户在途仓位，有则必弹
// 确认框（N 仓位 + 滑点警告 + 挂单一并撤销），无仓位直接写；flagLocked 时
// 整条路径禁用。写入一律立即撤单+市价强平+切网格，不存在「下次会话生效」。
// 账户 id 在探测时冻结进确认态：确认框停留期间切账户，确认后写的仍是探测
// 时的那个账户（否则会平掉另一个账户，审计 P2-7）。
const hftRoundConfirmOpen = ref(false)
const hftRoundConfirmN = ref(0)
const hftRoundConfirmSec = ref(0)
const hftRoundConfirmKind = ref<'set' | 'reset'>('set')
const hftRoundConfirmAccount = ref('default')

/** 写入与清除共用的「有仓必弹确认」前置：探测冻结账户的在途仓位，有仓弹
 * 确认框（kind 区分 set/reset 文案），无仓直接写。 */
async function confirmThenWrite(kind: 'set' | 'reset'): Promise<void> {
  const accountId = store.activeAccount ?? 'default'
  try {
    // Fresh read through the store (single source). Fail closed if this
    // refresh does not land a snapshot — never skip the flatten confirm
    // because a stale empty copy said there were no positions.
    const ok = await store.refresh()
    const snap = store.snapshot
    if (!ok || !snap) {
      roundSwitch.err.value = store.error || '快照不可用'
      return
    }
    const n = (snap.positions ?? []).filter(
      (p: Position) => p.accountId === accountId && (p.shares ?? 0) > 0,
    ).length
    if (n > 0) {
      hftRoundConfirmN.value = n
      hftRoundConfirmSec.value = Number(roundSwitch.value.value)
      hftRoundConfirmKind.value = kind
      hftRoundConfirmAccount.value = accountId
      hftRoundConfirmOpen.value = true
      return
    }
  } catch (e) {
    roundSwitch.err.value = e instanceof Error ? e.message : String(e)
    return
  }
  await writeRound(kind, accountId)
}

/** 按冻结的 kind 与账户 id 执行写入（确认框确认后走这里，不再重读 store）。 */
async function writeRound(kind: 'set' | 'reset', accountId: string): Promise<void> {
  if (kind === 'set') {
    await roundSwitch.save(accountId)
  } else {
    await roundSwitch.reset(accountId)
  }
}

/**
 * 倒计时卡档位是切换按钮本身：点选即进入写入路径（有仓先确认、无仓直接
 * 秒切）。点回当前档或 flagLocked 时不写；写入失败把错误写在横幅上，
 * 再点同一档即可重试，不再另设保存按钮。
 */
async function onPickRound(sec: string): Promise<void> {
  if (roundSwitch.flagLocked.value || roundSwitch.busy.value) return
  roundSwitch.value.value = sec
  if (!roundSwitch.dirty.value) return
  await confirmThenWrite('set')
}

// 清除该账户的轮次设置，回落到启动参数解析（issue 1155：设置页轮次卡删除后，
// 行情页保留唯一的清除入口，不让 reset 沦为仅 API 可达）。清除与写入同一
// 确认门：内核对 reset 同样撤单+市价强平（trading_reset.rs 先强平再分支）。
async function doClearRound(): Promise<void> {
  await confirmThenWrite('reset')
}

// 倒计时卡的周期切换按当前账户 venue 的插件声明筛档（2026-10-26 操作者
// 指令，与账户卡 AccountSwitcher.declaredRoundSecs 同一声明面、同一宽容
// 语义）：未声明（predictfun / 寄生 polysimulator / 老内核缺字段）不筛，
// 面板不发明 venue→周期表；声明唯一档（仅一档的交易所）时切换器退化为
// 静态档位标签 —— 无档可切，即「锁定在唯一支持的轮次」。
const venueRoundSecs = computed(
  () => store.plugins?.marketPlugins.find((p) => p.name === activeVenue.value)?.supportedRoundSecs,
)
const switcherSegments = computed(() => {
  const declared = venueRoundSecs.value
  if (!declared) return roundSwitch.segments.value
  return roundSwitch.segments.value.filter((s) => declared.includes(Number(s.id)))
})
const switcherLocked = computed(
  () => venueRoundSecs.value !== undefined && switcherSegments.value.length <= 1,
)

// control / exit / exitText / startHint / stopHint / send 已在上方
// useEngineControl(snap, engineUp) 调用点声明（issue 781 拆分）。
// issue 456/52: 单笔仓位强平改用 ConfirmWordDialog（逐字输入 FORCE），
// 不再用阻塞式 window.confirm；两分支（已结束市场兜底价清除 / 正常 flatten）
// 共用同一确认门，确认后按过期标记分别调对应动词。
const forceCloseConfirmOpen = ref(false)
const forceCloseTarget = ref<Position | null>(null)
const forceCloseExpired = ref(false)

async function forceClose(position: Position): Promise<void> {
  if (!control.value.canStop || busy.value) return
  forceCloseTarget.value = position
  forceCloseExpired.value = identityDurSec.value != null && identityDurSec.value > 0
    ? positionExpired(position, identityDurSec.value)
    : false
  forceCloseConfirmOpen.value = true
}

async function runForceClose(): Promise<void> {
  const position = forceCloseTarget.value
  forceCloseTarget.value = null
  forceCloseConfirmOpen.value = false
  if (!position) return
  busy.value = true
  cmdMsg.value = null
  const legIds = position.pairLegIds && position.pairLegIds.length > 0 ? position.pairLegIds : [position.id]
  try {
    if (forceCloseExpired.value) {
      // 已结束市场：下单通道已关，按兜底价平账入历史（写人工审计）。
      let lastPrice = 0
      for (const legId of legIds) {
        const res = await api.forceClosePosition({ positionId: legId })
        lastPrice = Number(res.price)
      }
      cmdMsg.value = legIds.length > 1
        ? `已清除 ${position.asset} 对冲配对（${legIds.length} 腿）`
        : `已清除 ${position.asset}（兜底价 ${lastPrice.toFixed(3)}）`
    } else {
      let lastMsg: string | undefined
      for (const legId of legIds) {
        const res = await api.flatten(legId)
        if (res.message) lastMsg = res.message
      }
      cmdMsg.value = legIds.length > 1
        ? `已请求平仓 ${position.asset} 对冲配对（${legIds.length} 腿）`
        : (lastMsg ?? `已请求平仓 ${position.asset}`)
    }
    await store.refresh()
  } catch (e) {
    cmdMsg.value = e instanceof Error ? e.message : String(e)
  } finally {
    busy.value = false
    setTimeout(() => { cmdMsg.value = null }, 5000)
  }
}

// ── trade volume / averages ─────────────────────────────────────────────────
const tradeStats = computed(() => {
  const rows = displayHistoryRows.value
  const dayStart = new Date(new Date().setHours(0, 0, 0, 0)).getTime()
  const todays = rows.filter((t) => (t.exitTime ?? 0) >= dayStart)
  const totalVol = rows.reduce((x, t) => x + (Number(t.entryPrice) * Number(t.shares) || 0), 0)
  // issue 1199 P0-4：当日净额跳过未知盈亏的行（折叠成 0 = 当日打平，是编造
  // 的读数）。全部未知时净额显示「未知」（null），部分未知时如实给出
  // 已知行的净额并披露未知笔数 —— 卡片两条标注同源。
  const todayKnown = todays.filter(isKnownPnl)
  const todayUnknown = todays.length - todayKnown.length
  return {
    count: rows.length,
    today: todays.length,
    todayNet: todayKnown.length || todayUnknown === 0 ? todayKnown.reduce((x, t) => x + Number(t.netPnlUsd), 0) : null,
    todayUnknownPnlCount: todayUnknown,
    volume: totalVol,
    avg: rows.length ? totalVol / rows.length : 0,
  }
})

const tab = ref<'positions' | 'orders' | 'history'>('positions')
// E28 (§9.5) + issue 561: positions follow the display account — same filter
// discipline as the history rows (unattributed rows from a pre-E28 core stay
// issue 981: snap.positions 只来自内核 open_positions()（全是活跃持仓），
// PositionView 不含 closed/exitRole/status 字段，此前的三分支过滤恒为空转。
// 直接用按场地/账户过滤后的结果即可。
const positions = computed(() =>
  filterByVenue(
    filterByAccount(snap.value?.positions ?? [], store.activeAccount).rows,
    activeVenue.value,
  ).rows,
)
/** Collapse paired UP+DOWN legs on the same (account, strategy, condition) into one PAIR row. */
const displayPositions = computed<Position[]>(() => collapsePairPositions(positions.value))

// ── issue 456: 挂单簿 + 强平 ────────────────────────────────────────────────
// 轮次是否已过期：与内核 `round_id::round_end_sec` 同一公式（遗留槽位
// N 覆盖 [N·dur, (N+1)·dur)，交易所开始时间戳 S 覆盖 [S, S+dur)）；
// slot 0（无轮次）不参与（内核同样豁免它）。过期与否只决定按钮
// 可用性 —— 真判定在内核，按钮点了也过不了活轮拒绝。
//
// 轮长不再写死：轮次多族（issue 550/559）下每 venue 自己的族长在快照
// round.venueRounds 行的 durationSec（B1a 增量字段）——身份所（venueRound）
// 有行就读它，行缺席（老内核 venueRounds 全缺省 = 还是全局块）回落
// round_duration.get 的生效值（roundDurHintSec，下方空态文案同源），再缺
// 省（读数未到）回落 900 保持现行为。orderExpired 是函数，逐单调用的当拍
// 取值 —— venue 变化后下一拍即按新族长算，无需重绑。
function orderExpired(o: OrderRow): boolean {
  // issue 278: 轮次时长未知时不按 900s 猜测，避免把在途挂单误判为已过期。
  const dur = identityDurSec.value
  if (dur == null || dur <= 0) return false
  return o.roundSlot > 0 && Date.now() / 1000 >= roundEndSec(o.roundSlot, dur)
}

/**
 * E28 (§9.5): the account these 挂单/历史 rows belong to. issue 561: that
 * account is the DISPLAY account (面板唯一可信源) — the switcher's
 * display.account.set moves that context, the next poll re-pulls everything
 * through it, and the rows are filtered locally (lib/account-filter) to the
 * display account. `filtered` is true only when the kernel actually
 * attributes rows (E28): on a pre-E28 core every row is unattributed and
 * nothing is filtered — the label below says 范围, not 已过滤, accordingly.
 * Null id = book never fetched.
 */

// ── 挂单簿与强平动作（issue 781：搬到了 composables/useOrders.ts）─────────────
// orderRows（账户→venue 双过滤）/ openOrderRows（内核 is_live 三态）/
// terminalOrderRows（终态死单合成历史行）/ accountBadge / accountFiltered /
// venueFiltered 与强平动作（askForceClose / doForceClose / doSweepExpired，
// 确认词门 + 逐单审计）在该 composable 里。页面保留轮长回落链
//（identityDurSec / orderExpired —— account-rounds 门禁逐字钉住）与过期行
// 计算 expiredOrderRows，以 getter 传给 composable：批量清理点击时才读，
// 无创建序耦合。
const {
  orderRows,
  openOrderRows,
  terminalOrderRows,
  accountBadge,
  accountFiltered,
  venueFiltered,
  orderBusy,
  orderErr,
  orderMsg,
  forceOpen,
  forceTarget,
  sweepOpen,
  askForceClose,
  doForceClose,
  doSweepExpired,
} = useOrders(snap, activeVenue, () => expiredOrderRows.value)

const expiredOrderRows = computed(() => orderRows.value.filter((o) => o.status === 'LIVE' || o.status === 'PARTIALLY_FILLED' || o.status === 'PENDING').filter(orderExpired))
const positionUnrealized = computed(() =>
  positions.value.reduce(
    (a, p) => {
      // 无报价行的 `currentPrice` 是 0 哨兵，不是价格：折进合计会把「没报价」
      // 画成「本金全亏」。老内核不带 markObserved（undefined）按已观测处理。
      if (p.markObserved === false) return a
      const shares = Number(p.shares) || 0
      return a + ((Number(p.currentPrice) - Number(p.entryPrice)) * shares || 0)
    },
    0,
  ),
)

// ── 现金流水卡（account.journal）—— 卡体与九类标签映射拆到
// components/hft/JournalCard.vue（issue 717）；展开状态留在页面（折叠态是
// 操作者的会话语境，页级持有让卡片重排不影响它）。
const journalOpen = ref(false)

const exportingAnalysis = ref(false)
const exportAnalysisErr = ref<string | null>(null)

// ── 全部撤单（orders.cancel_all）────────────────────────────────────────────
const cancelAllOpen = ref(false)
const cancelAllBusy = ref(false)
const cancelAllErr = ref<string | null>(null)
const cancelAllMsg = ref<string | null>(null)

async function runCancelAllOrders(): Promise<void> {
  if (cancelAllBusy.value) return
  cancelAllBusy.value = true
  cancelAllErr.value = null
  cancelAllMsg.value = null
  try {
    const res = await api.cancelAllOrders()
    cancelAllOpen.value = false
    cancelAllMsg.value = `已撤销 ${res.cancelled ?? 0} 笔在途挂单`
    await store.refresh()
    setTimeout(() => { cancelAllMsg.value = null }, 5000)
  } catch (e) {
    cancelAllErr.value = e instanceof Error ? e.message : String(e)
  } finally {
    cancelAllBusy.value = false
  }
}

async function downloadTradeAnalysis(): Promise<void> {
  if (exportingAnalysis.value) return
  exportingAnalysis.value = true
  exportAnalysisErr.value = null
  try {
    const accountId = store.activeAccount || undefined
    const payload = await api.exportTradeAnalysis({ accountId })
    const stamp = new Date().toISOString().replace(/[:.]/g, '-').slice(0, 19)
    const scope = (accountId ?? 'all').replace(/[^a-zA-Z0-9_-]/g, '_')
    const blob = new Blob([JSON.stringify(payload, null, 2)], { type: 'application/json;charset=utf-8' })
    const url = URL.createObjectURL(blob)
    const a = document.createElement('a')
    a.href = url
    a.download = `blitzkrieg-analysis-${scope}-${stamp}.json`
    document.body.appendChild(a)
    a.click()
    a.remove()
    URL.revokeObjectURL(url)
  } catch (e) {
    exportAnalysisErr.value = e instanceof Error ? e.message : String(e)
  } finally {
    exportingAnalysis.value = false
  }
}
</script>

<template>
  <template v-if="snap">
    <!-- ── round bar ─────────────────────────────────────────────────────── -->
    <Card class="rise-in relative overflow-hidden">
      <!-- time-remaining hairline across the card top -->
      <div
        class="absolute inset-x-0 top-0 h-[2px] origin-left transition-[width,background] duration-500"
        :style="{
          width: `${leftFraction * 100}%`,
          background: urgent
            ? 'linear-gradient(90deg, var(--down), oklch(0.72 0.18 40))'
            : 'linear-gradient(90deg, var(--primary), var(--primary-hi))',
        }"
      />
      <div class="grid gap-4 lg:grid-cols-[1fr_auto_1fr] lg:items-center">
        <!-- 左区：市场与轮次身份 -->
        <div class="min-w-0">
          <div class="flex flex-wrap items-center gap-2">
            <Badge variant="gold">{{ marketTypeText || '市场' }}</Badge>
            <span class="truncate text-[13.5px] font-semibold">{{ marketName ?? '等待行情接入' }}</span>
            <a
              v-if="roundHref"
              class="label-micro"
              :href="roundHref"
              target="_blank"
              rel="noopener noreferrer"
            >#{{ roundIdDisplay ?? '—' }}</a>
            <span v-else class="label-micro">#{{ roundIdDisplay ?? '—' }}</span>
          </div>
          <div class="mt-1.5 flex items-center gap-2 whitespace-nowrap text-[11.5px] text-faint-fg">
            <Clock class="size-3.5 shrink-0" />
            <!-- issue 943：倒计时随冻结停走 —— FROZEN 优先于其他两态。 -->
            <span
              v-if="frozenClock"
              class="shrink-0 font-semibold text-down"
              title="该账户已被风控冻结（设置 · 风控可解锁）：倒计时暂停，新单被拒绝"
            >FROZEN</span>
            <span v-else class="shrink-0" :class="currentRound?.canTrade ? 'text-up font-semibold' : 'text-primary'">
              {{ currentRound?.canTrade ? 'TRADING' : 'WAITING' }}
            </span>
            <span class="shrink-0 opacity-40">·</span>
            <!--
              Status sits to the left of the age so variable-length counts
              (up to 5 digits on daily rounds) grow rightward without shifting
              TRADING/WAITING or wrapping onto two lines.
            -->
            <span class="inline-flex shrink-0 items-baseline whitespace-nowrap tabular-nums">
              <RollingNumber :value="roundDisplay?.ageSec ?? '—'" :duration="320" />
              <span class="ml-0.5">s 已过</span>
            </span>
          </div>
        </div>

        <!-- 中区：数学严格居中的倒计时主读数 -->
        <div class="rounded-md border border-line/60 bg-panel-2/40 px-4 py-3 text-center lg:border-0 lg:bg-transparent lg:p-0">
          <!--
            320ms roll on a 1s countdown, so the digits settle well before the
            next tick.
          -->
          <RollingNumber
            :value="leftText"
            :duration="320"
            class="stat-num text-[40px] leading-none sm:text-[44px]"
            :class="urgent ? 'text-down' : 'grad-gold'"
          />
          <div class="label-micro mt-1.5">剩余时间</div>
          <div
            v-if="healMsg"
            class="label-micro mx-auto mt-1 max-w-[28ch] text-balance text-down"
            role="status"
          >{{ healMsg }}</div>
        </div>

        <!-- 右区：引擎启停与提示音控制（统一 sm / h-8 等高） -->
        <div class="flex items-center gap-2 lg:justify-end">
          <Tooltip :content="sound ? '关闭提示音' : '开启提示音'">
            <Button variant="outline" size="icon-sm" class="shrink-0" @click="toggleSound">
              <Bell v-if="sound" /><BellOff v-else class="opacity-60" />
            </Button>
          </Tooltip>
          <!--
            Exactly one of these carries the next move. While the engine runs
            that is 停止, so it takes the solid deep fill and 启动 goes pale and
            inert; when the engine is down the pair swaps.
          -->
          <Button
            size="sm"
            class="flex-1 lg:flex-none"
            :variant="control.canStart ? 'up' : 'idle'"
            :disabled="busy || !control.canStart"
            :title="startHint"
            @click="send('start')"
          >
            <Play class="size-3.5" />启动
          </Button>
          <Button
            size="sm"
            class="flex-1 lg:flex-none"
            :variant="control.canStop ? 'danger-solid' : 'idle'"
            :disabled="busy || !control.canStop"
            :title="stopHint"
            @click="send('stop')"
          >
            <Square class="size-3.5" />停止
          </Button>
        </div>
      </div>

      <!-- 底栏：轮次周期切换与清除（与主读数分区，全控件严格 h-8 等高） -->
      <div class="mt-3.5 flex flex-wrap items-center justify-between gap-2 border-t border-line/60 pt-3">
        <!-- 轮次时间周期切换（2026-10-24 操作者指令：入口从设置 · 通用 挪到
             倒计时卡 —— 盯盘时切周期不离开监视语境；与设置卡共享
             lib/round-duration.ts 同一份读数与写路径）。 -->
        <Tooltip
          v-if="!switcherLocked"
          :content="roundSwitch.flagLocked.value
            ? `轮次由启动参数（--round-sec / BK_ROUND_SEC）显式指定，面板切换不会赢。当前档位 ${roundDurLabel}。`
            : `轮次周期坐标系：切换立即撤单该账户在途单、按市价真实强平其仓位，再切入新网格；其他账户的周期族在账户卡配置。`"
        >
          <div class="flex min-w-0 items-center gap-2">
            <span class="hidden items-center gap-1.5 text-[11.5px] text-faint-fg sm:inline-flex">
              <Timer class="size-3.5" />
              <span class="label-micro">轮次周期</span>
            </span>
            <SegmentedControl
              :model-value="roundSwitch.value.value"
              :segments="switcherSegments"
              size="sm"
              :disabled="roundSwitch.busy.value || roundSwitch.flagLocked.value"
              @update:model-value="onPickRound"
            />
          </div>
        </Tooltip>
        <Tooltip
          v-else
          :content="`该交易所（${activeVenue}）只支持 ${roundDurLabel} 轮次，已锁定 —— 轮次网格与账户实时周期族由声明面决定，无档可切。`"
        >
          <div class="flex items-center gap-1.5">
            <Timer class="size-3.5 text-faint-fg" />
            <span class="label-micro">轮次周期</span>
            <span class="text-[12px] font-medium tabular-nums text-faint-fg">{{ roundDurLabel }}</span>
          </div>
        </Tooltip>

        <Button
          v-if="!roundSwitch.flagLocked.value"
          variant="outline"
          size="sm"
          class="shrink-0"
          :disabled="roundSwitch.busy.value || roundSwitch.doc.value?.perAccount?.[store.activeAccount ?? 'default'] === undefined"
          title="清除该账户的轮次设置，回落 default 网格；立即撤单该账户在途单、按市价真实强平其仓位（有在途仓位时先弹此确认）"
          @click="doClearRound"
        >
          <RefreshCw class="size-3.5" />清除
        </Button>

        <!-- 写入与清除共用同一确认门：有在途仓位时必弹，N 仓位 + 滑点警告 +
             挂单一并撤销；kind 区分 set/reset 文案；账户 id 冻结进确认态。 -->
        <ConfirmWordDialog
          v-model:open="hftRoundConfirmOpen"
          word="YES"
          :title="hftRoundConfirmKind === 'set' ? '立即切换轮次' : '清除轮次设置'"
          :lines="[
            `将立即撤单该账户全部在途挂单，并平掉 ${hftRoundConfirmN} 个在途仓位（账户 ${hftRoundConfirmAccount}），`,
            hftRoundConfirmKind === 'set'
              ? `随后按 ${roundSwitch.roundLabel(hftRoundConfirmSec)}s 开新轮；`
              : '随后回落 default 网格；',
            '强平按市价成交，可能产生滑点损失；已成交部分如实入账，不静默。',
          ]"
          :action-label="hftRoundConfirmKind === 'set' ? '确认立即切换' : '确认清除并强平'"
          :busy="roundSwitch.busy.value"
          :error="roundSwitch.err.value"
          @confirm="writeRound(hftRoundConfirmKind, hftRoundConfirmAccount)"
        />
      </div>

      <!--
        An inert pair with no explanation is the bug being fixed here, so when
        neither control can act, say which of the two reasons applies.
      -->
      <div
        v-if="!control.usable && control.blockedReason"
        class="mt-3 flex items-start gap-2 rounded-md border border-line bg-panel-2 px-3 py-2 text-[11.5px] leading-snug text-muted-fg"
      >
        <Info class="mt-px size-3.5 shrink-0 text-faint-fg" />
        <span>{{ control.blockedReason }}</span>
      </div>

      <!-- 轮次周期切换的落定反馈（与设置 · 通用 卡同一组横幅；next_session
           写入后 10s 自动重启，可立即/取消）。 -->
      <AlertBanner v-if="roundSwitch.err.value" class="mt-3" tone="warn">{{ roundSwitch.err.value }}（再点档位可重试）</AlertBanner>
      <AlertBanner v-if="roundSwitch.msg.value" class="mt-3" tone="info">{{ roundSwitch.msg.value }}</AlertBanner>

      <!--
        A crash is stated in the panel rather than left to be inferred from a
        启动 button that suddenly looks clickable. It outlives the restart that
        fixed it (the wording changes), because a core that silently came back
        is a core that crashed, and the operator is the one who decides whether
        that is a fluke or a pattern.
      -->
      <AlertBanner
        v-if="exit"
        class="mt-3"
        :tone="exit.kind === 'crash' ? 'error' : 'info'"
      >{{ exitText }}</AlertBanner>

      <Transition name="fade">
        <div v-if="cmdMsg" class="mt-3 rounded-md border border-line bg-panel-2 px-3 py-2 text-[12px] text-muted-fg">
          {{ cmdMsg }}
        </div>
      </Transition>
    </Card>

    <!-- ── market price cards ────────────────────────────────────────────── -->
    <!--
      Says the feed stopped. Without this the cards below are indistinguishable
      from a live market: the core republishes its last book forever and the round
      countdown keeps running off the local clock. Stated above the prices rather
      than inside them so it is read before the numbers are.
    -->
    <!--
      A stale feed is an alert, so it is the kit's `AlertBanner` and not a
      page-local tint (issue 260): the hand-rolled `border-down/35 bg-down/8` was the
      same semantics at a second concentration.
    -->
    <AlertBanner
      v-if="feed.stale"
      class="mt-3.5"
      tone="error"
      :title="feed.label"
    >下面的报价是内核最后收到的行情，并非当前市场。轮次与倒计时按本地时钟推进，所以看起来仍在跳动；
      引擎也会因为行情过期而拒绝开仓。请检查行情插件与网络连接。</AlertBanner>

    <div v-if="!venueUnbound && !venueLoading && visiblePrices.length" class="mt-3.5 flex items-center gap-2">
      <Activity class="size-3.5" :class="feed.stale ? 'text-down' : 'text-faint-fg'" />
      <span
        class="text-[11px] num"
        :class="feed.stale ? 'font-semibold text-down' : 'text-faint-fg'"
      >{{ feed.ageLabel }}</span>
      <Tooltip content="行情数据的新鲜度：内核里订单簿计数最后一次增长到现在的时间。轮次与倒计时按本地时钟走，所以它们会继续跳动，不能用来判断行情是否还在到达。">
        <span class="cursor-help text-[11px] text-faint-fg underline decoration-dotted decoration-line underline-offset-2">
          数据新鲜度
        </span>
      </Tooltip>
    </div>

    <!-- 未绑定 / Loading / 行情网格 / 空态 —— 四个互斥卡面拆到
         components/hft/PriceGrid.vue（issue 717）；数据面消费点仍是页面
         的 visiblePrices（Loading 门清空 + venue 过滤的唯一出口）。 -->
    <PriceGrid
      :visible-prices="visiblePrices"
      :visible-books="visibleBooks"
      :venue-unbound="venueUnbound"
      :venue-loading="venueLoading"
      :active-venue="activeVenue"
      :venue-switch-from="venueSwitchFrom"
      :market-name="marketName"
      :venue-round-unsupported="venueRoundUnsupported"
      :round-dur-label="roundDurLabel"
    />

    <!-- ── 盘口深度 (E8-c) + K线 (E29) ─────────────────────────────────────
      Both cards share the depth card's asset/token pickers (defineModel) so
      one selection drives both charts; the token-id readiness (E29) stays on
      the page — the card hides rather than queries a wrong key.
    -->
    <DepthCard
      v-model:asset="depthAsset"
      v-model:token="depthToken"
      :visible-books="visibleBooks"
      :has-depth-data="hasDepthData"
      :active-book="activeBook"
    />
    <KlineCard
      v-if="klineReady && klineSymbol"
      v-model:asset="depthAsset"
      v-model:token="depthToken"
      :visible-books="visibleBooks"
      :kline-symbol="klineSymbol"
    />

    <!-- ── stats row ─────────────────────────────────────────────────────── -->
    <!-- 四张统计卡拆到 components/hft/StatsRow.vue（issue 717）；口径派生
         （cumStats/tradeStats/recon/winBands）留在页面 —— 单一来源。 -->
    <StatsRow
      :history-rows="displayHistoryRows"
      :cum-stats="cumStats"
      :win-bands="winBands"
      :trade-stats="tradeStats"
      :recon="recon"
      :position-unrealized="positionUnrealized"
      :mode="snap.mode ?? '—'"
      :is-dry="isDry"
      :round-markets="round?.markets"
      :balance-label="balanceLabel"
      :balance-account-note="balanceAccountNote"
    />

    <!-- ── 现金流水（account.journal）──────────────────────────────────────
      卡体拆到 components/hft/JournalCard.vue（issue 717）；展开状态留在页面。
    -->
    <JournalCard v-model:open="journalOpen" />

    <!-- ── positions / orders / history ─────────────────────────────────── -->
    <Card class="mt-3.5" dense>
      <div class="mb-3.5 flex flex-wrap items-center gap-3 min-w-0">
        <div class="max-w-full overflow-x-auto no-scrollbar">
          <SegmentedControl
            v-model="tab"
            :segments="[
              { id: 'positions', label: '当前持仓', badge: displayPositions.length },
              { id: 'orders', label: '当前挂单', badge: openOrderRows.length },
              { id: 'history', label: '历史订单', badge: cumStats.total },
            ]"
            size="sm"
            class="min-w-max"
          />
        </div>
        <!-- E28：账户范围标注。真过滤生效（内核带 accountId）时说「已过滤」；
             老内核/旧记录（accountId 空）只说「范围」，行全显不过滤。 -->
        <span
          v-if="accountBadge"
          class="text-[11.5px] text-faint-fg"
          :title="accountFiltered
            ? '本面板连接的默认账户（顶栏可切换）；持仓、挂单与历史已按该账户过滤，无归属的旧行仍然显示'
            : '本面板连接的默认账户（顶栏可切换）；当前内核未标注行归属，以下为全部行'"
        >
          <Info class="mr-1 inline size-3 align-[-1px]" />{{ accountFiltered ? '已按账户过滤' : '账户' }}
          <span class="text-fg">{{ accountBadge }}</span>
        </span>
        <span
          v-if="venueFiltered"
          class="text-[11.5px] text-faint-fg"
          :title="'当前账户绑定了交易所（顶栏账户卡可改绑定）；以下只显示该交易所的行情与交易'"
        >
          <Info class="mr-1 inline size-3 align-[-1px]" />已按账户绑定的交易所过滤：<span class="text-fg">{{ activeVenue }}</span>
        </span>
        <Button
          v-if="tab === 'orders' && openOrderRows.length > 0"
          :class="expiredOrderRows.length > 0 ? '' : 'ml-auto'"
          variant="outline"
          size="sm"
          :disabled="cancelAllBusy || orderBusy"
          title="撤销全部在途活单（orders.cancel_all，需输入确认词）"
          @click="cancelAllOpen = true"
        >
          全部撤单（{{ openOrderRows.length }}）
        </Button>
        <!-- issue 456: 批量清理过期挂单 —— 逐单调 orders.force_close，内核
             逐单拒绝仍活着的轮次，逐单写审计。只清理「轮次已过期」的行，
             活跃挂单原样保留（强平只兜幽灵，不做无差别撤单）。 -->
        <Button
          v-if="tab === 'orders' && expiredOrderRows.length > 0"
          :class="openOrderRows.length > 0 ? '' : 'ml-auto'"
          variant="danger"
          size="sm"
          :disabled="orderBusy"
          :title="`对 ${expiredOrderRows.length} 笔轮次已过期的挂单逐笔强平（活跃挂单不动）`"
          @click="sweepOpen = true"
        >
          清理过期挂单（{{ expiredOrderRows.length }}）
        </Button>
        <div v-if="tab === 'history'" class="ml-auto flex flex-wrap items-center gap-2">
          <select v-model="fTime" class="filter-select">
            <option value="all">全部时间</option>
            <option value="today">今日</option>
            <option value="7d">近 7 天</option>
          </select>
          <select v-model="fAsset" class="filter-select">
            <option value="all">全部币种</option>
            <option v-for="a in assetOptions" :key="a" :value="a">{{ a }}</option>
          </select>
          <select v-model="fOutcome" class="filter-select">
            <option value="all">全部盈亏</option>
            <option value="win">仅盈利</option>
            <option value="loss">仅亏损</option>
          </select>
          <select v-model="fStrategy" class="filter-select">
            <option value="all">全部策略</option>
            <option v-for="s in strategyOptions" :key="s" :value="s">{{ s }}</option>
          </select>
          <Button v-if="hasFilters" variant="ghost" size="sm" @click="resetFilters">
            <X class="size-3.5" />重置
          </Button>
        </div>
        <Button
          :class="tab === 'history' || (tab === 'orders' && expiredOrderRows.length > 0) ? '' : 'ml-auto'"
          variant="outline"
          size="sm"
          :disabled="exportingAnalysis"
          title="导出脱敏交易分析 JSON（含成交、挂单、持仓、策略统计与风控参数，不含凭证）"
          @click="downloadTradeAnalysis"
        >
          <Download class="size-3.5" />
          {{ exportingAnalysis ? '导出中…' : '导出分析' }}
        </Button>
      </div>
      <AlertBanner v-if="cancelAllMsg" class="mb-3" tone="info" dismissible @dismiss="cancelAllMsg = null">
        {{ cancelAllMsg }}
      </AlertBanner>
      <AlertBanner v-if="exportAnalysisErr" class="mb-3" tone="error">
        导出交易分析失败：{{ exportAnalysisErr }}
      </AlertBanner>

      <!-- cumulative header + filtered subtotal -->
      <template v-if="tab === 'history'">
        <div class="mb-3.5 grid grid-cols-2 gap-3 rounded-lg border border-line bg-panel-2 p-3 sm:grid-cols-4">
          <div>
            <div class="label-micro">累计订单</div>
            <div class="stat-num mt-1 text-[22px] leading-none"><RollingNumber :value="cumStats.total" /></div>
          </div>
          <div>
            <div class="label-micro">累计净 PnL（账本口径）</div>
          <div class="stat-num mt-1 text-[22px] leading-none"
            :class="store.cumulativeNetPnl === null ? 'text-faint-fg' : (store.cumulativeNetPnl >= 0 ? 'text-up' : 'text-down')">
            <span v-if="store.cumulativeNetPnl === null">未知（未记录期初权益）</span>
            <span v-else><RollingNumber :value="signedMoney(store.cumulativeNetPnl)" /></span>
          </div>
          </div>
          <div>
            <div class="label-micro">累计胜率</div>
            <div class="stat-num mt-1 text-[22px] leading-none">
              <!-- 操作者裁决 2026-11-14：与总览页同一口径，胜率永远是数值
                   （0 笔 = 0.0%），不出现「未知」。 -->
              <RollingNumber :value="pct(cumStats.winRate)" />
            </div>
          </div>
          <div>
            <div class="label-micro">盈利 / 亏损</div>
            <div class="stat-num mt-1 text-[22px] leading-none">
              <span class="text-up"><RollingNumber :value="cumStats.wins" /></span>
              <span class="text-faint-fg"> / </span>
              <span class="text-down"><RollingNumber :value="cumStats.losses" /></span>
            </div>
            <div v-if="cumStats.unknownPnlCount > 0" class="mt-1 text-[10.5px] text-faint-fg">
              含 <span class="num"><RollingNumber :value="cumStats.unknownPnlCount" /></span> 笔未知盈亏（不进胜负分母）
            </div>
          </div>
        </div>
        <p v-if="!cumStats.fromSummary" class="mb-3 text-[10.5px] text-faint-fg">
          累计值由已加载的行汇总（旧内核未提供全史 summary）。
        </p>
        <div v-if="hasFilters" class="mb-3 flex flex-wrap items-center gap-2 text-[11.5px] text-faint-fg">
          <Filter class="size-3.5" />
          已筛选 <span class="num text-fg"><RollingNumber :value="filteredStats.count" /></span> 笔 ·
          净利 <span class="stat-num" :class="filteredStats.net >= 0 ? 'text-up' : 'text-down'"><RollingNumber
            :value="signedMoney(filteredStats.net)"
          /></span>
          · 盈 <span class="text-up num"><RollingNumber :value="filteredStats.wins" /></span>
          / 亏 <span class="text-down num"><RollingNumber :value="filteredStats.losses" /></span>
          <!-- issue 1199 P0-4：筛选集里的未知盈亏笔数 —— 不进上面的净利/胜负。 -->
          <span v-if="filteredStats.unknownPnlCount > 0">· 含 <span class="num text-fg"><RollingNumber
            :value="filteredStats.unknownPnlCount"
          /></span> 笔未知盈亏</span>
        </div>
      </template>

      <!-- issue 1294：成交面降级 —— 空/短的 tradeRows 不能被读成「没有成交」。
           内核有数据而面板解析不了时必须明说，否则曲线与统计静默归零。
           旧内核快照无此字段 → undefined，等同于健康，横幅不出现。 -->
      <AlertBanner v-if="tradesDegrade" class="mb-3" :tone="tradesDegrade.unavailable ? 'error' : 'warn'">
        <template v-if="tradesDegrade.unavailable">
          成交数据不可用 —— 下面的历史、曲线与统计不代表完整成交，请检查内核连接。
        </template>
        <template v-else>
          有 {{ tradesDegrade.skippedRows }} 行成交数据无法解析，已跳过；下面的历史与统计不含这些行。
        </template>
      </AlertBanner>

      <!-- 三表（持仓/挂单/历史）拆到 components/hft/TradesTables.vue
           （issue 717）；表头控件（tab 徽标/账户与 venue 标注/清理按钮/
           筛选器）读页级状态，留在本卡。 -->
      <TradesTables
        :tab="tab"
        :positions="displayPositions"
        :open-order-rows="openOrderRows"
        :visible-rows="visibleRows"
        :filtered-rows="filteredRows"
        :has-more="hasMore"
        :page="PAGE"
        :venue-filtered="venueFiltered"
        :active-venue="activeVenue"
        :busy="busy"
        :order-busy="orderBusy"
        :control-can-stop="control.canStop"
        :control-blocked-reason="control.blockedReason"
        :identity-dur-sec="identityDurSec"
        @force-close="forceClose"
        @ask-force-close="askForceClose"
        @load-more="visibleCount += PAGE"
      >
        <template #waterfall>
          <div ref="sentinel" class="h-px" />
        </template>
      </TradesTables>
    </Card>
  </template>

  <Card v-else class="rise-in">
    <EmptyState
      :loading="store.loading"
      text="暂无快照数据"
      hint="网关在线时会自动拉取；持续为空请确认 blitzkrieg-core 已启动。"
    />
  </Card>

  <!-- issue 456: 单笔强平确认词门 —— 逐字输入 FORCE 才解锁执行。 -->
  <ConfirmWordDialog
    v-model:open="forceOpen"
    word="FORCE"
    title="强平挂单"
    :lines="forceTarget ? [
      `订单 ${forceTarget.orderId}（${forceTarget.asset} ${forceTarget.direction.toUpperCase()} · ${Number(forceTarget.price).toFixed(3)} × ${Number(forceTarget.size).toFixed(1)}）`,
      '动作 = 撤场地侧残留 + 终态 ForceClosed（不可恢复）',
      '每次强平内核写一条 force_close 审计（订单/策略/轮次/原因）',
      '轮次仍活着的挂单会被内核拒绝 —— 强平只兜幽灵，不做无差别撤单',
    ] : []"
    action-label="确认强平"
    :busy="orderBusy"
    :error="orderErr"
    @confirm="doForceClose"
  />

  <!-- 全部撤单确认词门（orders.cancel_all） -->
  <ConfirmWordDialog
    v-model:open="cancelAllOpen"
    word="CANCEL"
    title="撤销全部在途挂单"
    :lines="[
      `将调用内核 orders.cancel_all，撤销当前全部 ${openOrderRows.length} 笔在途挂单。`,
      '已成交仓位不受影响；撤销结果以场地回报为准。',
    ]"
    action-label="确认全部撤单"
    :busy="cancelAllBusy"
    :error="cancelAllErr"
    @confirm="runCancelAllOrders"
  />

  <!-- issue 456: 批量清理过期挂单确认词门 —— 同一门，逐单审计。 -->
  <ConfirmWordDialog
    v-model:open="sweepOpen"
    word="FORCE"
    title="清理过期挂单"
    :lines="[
      `对 ${expiredOrderRows.length} 笔轮次已过期的挂单逐笔强平`,
      '活跃挂单不在清理范围（按钮只统计已过期的行）',
      '逐单调用 orders.force_close，逐单写审计；个别被拒不挡其余',
      '被内核拒绝的订单会在结果里点名',
    ]"
    action-label="确认清理"
    :busy="orderBusy"
    :error="orderErr"
    @confirm="doSweepExpired"
  />

  <!-- issue 52: 单笔仓位强平确认词门 —— 逐字输入 FORCE，取代 window.confirm。 -->
  <ConfirmWordDialog
    v-model:open="forceCloseConfirmOpen"
    word="FORCE"
    title="强平仓位"
    :lines="forceCloseTarget ? [
      `${forceCloseTarget.asset} ${forceCloseTarget.direction.toUpperCase()} · ${Number(forceCloseTarget.shares).toFixed(3)} 份`,
      forceCloseExpired
        ? '该市场已结算，下单通道已关：按兜底价平账入历史（写人工审计），现金真值由对账 sweep 跟平。'
        : '该操作会以人工退出原因记录，实盘将等待成交回报。',
    ] : []"
    action-label="确认强平"
    :busy="busy"
    @confirm="runForceClose"
  />
</template>

<style scoped>
.filter-select {
  height: 28px;
  border-radius: 8px;
  border: 1px solid var(--line);
  background: var(--panel-2);
  color: var(--fg);
  font-size: 11.5px;
  font-family: inherit;
  padding: 0 8px;
  outline: none;
  transition: border-color 0.15s;
}
.filter-select:hover { border-color: var(--line-strong); }
.filter-select:focus { border-color: oklch(0.78 0.16 68 / 0.55); }
.filter-select option { background: var(--panel-solid); color: var(--fg); }

.fade-enter-active, .fade-leave-active { transition: opacity 0.25s; }
.fade-enter-from, .fade-leave-to { opacity: 0; }
</style>
