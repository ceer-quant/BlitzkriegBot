<script setup lang="ts">
/**
 * 策略页顶部卡片：自动选择合适策略进行交易（依赖影子引擎 2.0 + 市场状态感知器）。
 *
 * 职责边界：
 * - 轮询 `/api/strategy-auto-route` 展示实时市场状态（正常信心 / 低流动性 / 极端恐慌）、
 *   信心指数（0-100）、当前自动路由决策、推荐策略与后台影子榜最强变体。
 * - 提供一键开关（`/api/strategy-auto-route/set`）控制自动路由启停；不绕过 LossBreaker
 *   与系统资金风控，平仓与止损始终放行。
 */
import { computed, onMounted, ref, watch } from 'vue'
import { Activity, Compass, ShieldAlert, Sparkles, Zap } from 'lucide-vue-next'
import { api } from '@/api/client'
import type { StrategyAutoRouteStatusDoc } from '@/api/strategy'
import { usePanelStore } from '@/stores/panel'
import { pct, signedMoney } from '@/lib/format'
import { isOrdinaryStrategy } from '@/lib/strategy-modes'
import Card from '@/components/ui/card/Card.vue'
import Badge from '@/components/ui/badge/Badge.vue'
import Button from '@/components/ui/button/Button.vue'
import Switch from '@/components/ui/switch/Switch.vue'
import RollingNumber from '@/components/ui/roll/RollingNumber.vue'

const props = defineProps<{
  refreshSeq?: number
}>()

const store = usePanelStore()

const status = ref<StrategyAutoRouteStatusDoc | null>(null)
const loading = ref(false)
const toggling = ref(false)
const loadError = ref<string | null>(null)
let lastFetchMs = 0

async function refresh(force = false): Promise<void> {
  const now = Date.now()
  if (loading.value || (!force && now - lastFetchMs < 4000)) return
  loading.value = true
  lastFetchMs = now
  try {
    const res = await api.strategyAutoRoute(store.activeAccount)
    if (res.error) {
      loadError.value = String(res.error)
      return
    }
    status.value = res
    loadError.value = null
  } catch (e) {
    loadError.value = e instanceof Error ? e.message : String(e)
  } finally {
    loading.value = false
  }
}

async function toggleAutoRoute(next: boolean): Promise<void> {
  toggling.value = true
  try {
    const res = await api.setStrategyAutoRoute(next, store.activeAccount)
    if (res.error) {
      throw new Error(String(res.error))
    }
    if (status.value) {
      status.value = {
        ...status.value,
        enabled: res.enabled,
        regime: res.regime,
        marketPattern: res.marketPattern,
        patternConfidence: res.patternConfidence,
        patternReason: res.patternReason,
        patternHoldRemainingSecs: res.patternHoldRemainingSecs,
        patternMetrics: res.patternMetrics,
        confidenceIndex: res.confidenceIndex,
        reason: res.reason,
        cooldownRemainingSecs: res.cooldownRemainingSecs,
      }
    }
    await Promise.all([refresh(true), store.refresh()])
  } catch (e) {
    loadError.value = e instanceof Error ? e.message : String(e)
  } finally {
    toggling.value = false
  }
}

const versionMismatchHint = computed(() => {
  const err = loadError.value ?? ''
  if (!err) return null
  if (
    err.includes('Unexpected token') ||
    err.includes('-32601') ||
    err.toLowerCase().includes('unknown method')
  ) {
    return '当前运行的后端内核或网关尚未包含自动路由接口，请重新编译并重启 blitzkrieg 后刷新页面。'
  }
  return null
})

const switchLabel = computed(() => {
  if (!status.value) {
    return loadError.value ? '内核未同步' : '状态同步中…'
  }
  return status.value.enabled ? '自动路由已开启' : '自动路由已关闭'
})

const regimeMeta = computed(() => {
  if (!status.value) {
    return {
      label: loadError.value ? '内核未同步' : '状态同步中…',
      badge: 'outline' as const,
      barColor: 'var(--line)',
      summary: loadError.value
        ? (versionMismatchHint.value ?? '暂未获取到内核市场状态，请检查内核连接或稍后重试。')
        : '正在连接内核获取实时市场状态与影子引擎决策…',
    }
  }
  const r = status.value.regime ?? 'normal_confidence'
  if (r === 'extreme_panic') {
    return {
      label: '极端恐慌 · Extreme_Panic',
      badge: 'down' as const,
      barColor: 'var(--down)',
      summary: status.value.enabled
        ? '系统已识别到极端恐慌，动量与尾盘信心策略已自动暂停新开仓（平仓/止损不受影响），仅放行恐慌防守与反抽策略。'
        : '系统已识别到极端恐慌，但自动路由开关已关闭 —— 建议立刻开启以自动保护本金。',
    }
  }
  if (r === 'unsure') {
    return {
      label: '信号不明 / 空仓观望 · Unsure',
      badge: 'gold' as const,
      barColor: 'var(--primary)',
      summary: status.value.enabled
        ? '当前市场结构不清晰，智能路由已主动暂停新开仓分配（持仓平仓与止损不受影响），待信号恢复清晰后自动切回策略。'
        : '当前市场结构不清晰，自动路由未开启 —— 策略按手动配置运行。',
    }
  }
  if (r === 'low_liquidity') {
    return {
      label: '低流动性 / 高波动 · Low_Liquidity',
      badge: 'gold' as const,
      barColor: 'var(--primary)',
      summary: status.value.enabled
        ? `市场波动放大，系统已自动将常规策略开仓规模缩减至 ${Math.round(Number(status.value.elevatedSizeScale ?? 0.5) * 100)}%，优先路由高频点差与反抽剥头皮。`
        : '市场波动放大，自动路由未开启 —— 策略按原始仓位运行。',
    }
  }
  return {
    label: '正常信心 · Normal_Confidence',
    badge: 'up' as const,
    barColor: 'var(--up)',
    summary: status.value.enabled
      ? '市场信心正常，影子引擎 2.0 正在后台实时练兵并监控盘口深度与现货波动，按行情自动路由合适策略。'
      : '市场信心正常，当前为手动选策模式；开启后系统将根据行情与影子引擎自动切换与熔断策略。',
  }
})

const confidencePct = computed(() => {
  if (!status.value) return null
  const v = Number(status.value.confidenceIndex)
  if (!Number.isFinite(v)) return null
  return Math.max(0, Math.min(100, Math.round(v)))
})

const patternMeta = computed(() => {
  if (!status.value?.marketPattern) return null
  const p = status.value.marketPattern
  const map: Record<string, { label: string; badge: 'up' | 'down' | 'gold' | 'outline' }> = {
    trending: { label: '单边趋势 · Trending', badge: 'up' },
    chop_whipsaw: { label: '震荡洗盘 · Chop', badge: 'down' },
    vol_squeeze: { label: '波动挤压 · Squeeze', badge: 'gold' },
    divergence: { label: '跨币分化 · Divergence', badge: 'gold' },
    thin_book_stress: { label: '盘口失衡 · ThinBook', badge: 'down' },
    balanced: { label: '温和均衡 · Balanced', badge: 'outline' },
  }
  const info = map[p] ?? { label: p, badge: 'outline' as const }
  const confRaw = Number(status.value.patternConfidence)
  const confPct = Number.isFinite(confRaw) ? Math.max(0, Math.min(100, Math.round(confRaw))) : null
  return {
    ...info,
    confPct,
    holdSecs: Math.max(0, Math.round(Number(status.value.patternHoldRemainingSecs ?? 0))),
    reason: status.value.patternReason ?? '',
  }
})

const patternMetricChips = computed(() => {
  const m = status.value?.patternMetrics
  if (!m) return []
  const num = (v: unknown, digits = 2) => {
    const n = Number(v)
    return Number.isFinite(n) ? n.toFixed(digits) : '—'
  }
  const flips = Number.isFinite(Number(m.whipsawFlips)) ? Math.round(Number(m.whipsawFlips)) : 0
  const aligned = Number.isFinite(Number(m.consensusAligned)) ? Math.round(Number(m.consensusAligned)) : 0
  const tracked = Number.isFinite(Number(m.consensusTracked)) ? Math.round(Number(m.consensusTracked)) : 0
  return [
    { k: '效率 ER', v: num(m.efficiencyRatio, 2) },
    { k: '穿越 Flips', v: `${flips}次` },
    { k: '压缩比', v: num(m.volCompression, 2) },
    { k: '离散', v: `${num(m.crossAssetDispersionBps, 1)} bps` },
    { k: '共识', v: `${aligned}/${tracked}` },
  ]
})

function formatFilteredReason(reason: string): string {
  switch (reason) {
    case 'lifecycle_retired':
      return '生命周期已退役'
    case 'toxic_paused':
      return '逆向毒流暂避'
    case 'liquidity_cliff':
      return '流动性悬崖保护'
    default:
      return reason
  }
}

const recommendedStrategies = computed(() =>
  (status.value?.recommendedStrategies ?? []).filter((name) => isOrdinaryStrategy(name)),
)

const hedgeOnlyRecommended = computed(() =>
  (status.value?.recommendedStrategies ?? []).filter((name) => !isOrdinaryStrategy(name)),
)

const filteredOrdinaryStrategies = computed(() =>
  (status.value?.filteredStrategies ?? [])
    .filter((item) => isOrdinaryStrategy(item.strategy))
    .map((item) => ({
      strategy: item.strategy,
      reason: item.reason,
      label: formatFilteredReason(item.reason),
      detail: item.detail ?? '',
    })),
)

const emptyAllocationNotice = computed(() => {
  if (!status.value || recommendedStrategies.value.length > 0) return null
  const warnBoxClass = 'border-primary/40 bg-primary/5 text-fg'
  const mutedBoxClass = 'border-line/70 bg-panel/50 text-muted-fg'
  if (filteredOrdinaryStrategies.value.length > 0) {
    const hasRetired = filteredOrdinaryStrategies.value.some(
      (item) => item.reason === 'lifecycle_retired',
    )
    const hasCliff = filteredOrdinaryStrategies.value.some(
      (item) => item.reason === 'liquidity_cliff',
    )
    return {
      title: '当前行情下普通策略均已被风控过滤（暂未分配）',
      hint: hasRetired
        ? '存在处于墓地黑名单中的策略，可在下方「策略墓地 / 黑名单」卡片中移出恢复或关闭墓地机制，也可在设置页执行「重置交易环境」。'
        : hasCliff
          ? '盘口深度短时骤降，流动性恢复后将自动重新分配策略。'
          : '策略暂因逆向毒流保护被过滤，待冷却窗口结束后将自动重新分配。',
      boxClass: warnBoxClass,
    }
  }
  if (status.value.regime === 'unsure') {
    return {
      title: '当前市场结构不明（Unsure），智能路由已主动空仓观望',
      hint: '待现货波动与盘口结构恢复清晰后将自动恢复分配策略。',
      boxClass: mutedBoxClass,
    }
  }
  if (hedgeOnlyRecommended.value.length > 0) {
    return {
      title: '当前行情仅分配了对冲类策略（普通策略暂未分配）',
      hint: '请前往「对冲模式」页面查看当前生效的对冲策略。',
      boxClass: mutedBoxClass,
    }
  }
  return {
    title: '当前行情下暂无匹配的已安装普通策略',
    hint: '请确认普通策略包已加载且与当前交易场馆兼容。',
    boxClass: mutedBoxClass,
  }
})

const topVariants = computed(() =>
  (status.value?.topVariants ?? []).filter((v) => isOrdinaryStrategy(v.strategy)).slice(0, 3),
)

function openEvolution(): void {
  store.requestNav('evolution')
}

onMounted(() => {
  void refresh(true)
})

watch(
  () => store.lastUpdated,
  () => {
    void refresh()
  },
)

watch(
  () => store.activeAccount,
  () => {
    void refresh(true)
  },
)

watch(
  () => props.refreshSeq,
  () => {
    void refresh(true)
  },
)
</script>

<template>
  <Card class="mb-3.5" dense>
    <div class="flex flex-col gap-3 sm:flex-row sm:flex-wrap sm:items-start sm:justify-between">
      <div class="min-w-0 sm:flex-1">
        <div class="flex flex-wrap items-center gap-2">
          <Sparkles class="size-4 shrink-0 text-primary" />
          <span class="text-[14px] font-semibold tracking-tight">自动选择合适策略进行交易</span>
          <Badge :variant="regimeMeta.badge" :dot="Boolean(status)">{{ regimeMeta.label }}</Badge>
          <Badge v-if="patternMeta" :variant="patternMeta.badge" :title="patternMeta.reason">
            {{ patternMeta.label }}
          </Badge>
          <Badge v-if="status?.shadowEnabled" variant="outline">影子引擎 2.0 运行中</Badge>
          <Badge v-if="status?.shadowFrozenByPanic" variant="down">恐慌期进化已冻结</Badge>
        </div>
        <p class="mt-1 text-[12px] leading-relaxed text-muted-fg">
          依赖全新影子引擎 2.0 与市场状态感知器（Regime Detector），实时捕获现货急跌与全市场盘口深度抽干，自动按行情结构切换或静默策略。
        </p>
      </div>

      <div class="flex shrink-0 items-center justify-between gap-2.5 sm:justify-start">
        <span class="text-[12px]" :class="loadError && !status ? 'text-down' : 'text-muted-fg'">
          {{ switchLabel }}
        </span>
        <Switch
          :model-value="status?.enabled ?? false"
          :disabled="toggling || !status"
          title="开启后由影子引擎与市场状态感知器自动按行情切换/静默策略"
          @update:model-value="toggleAutoRoute"
        />
      </div>
    </div>

    <div class="mt-3 grid min-w-0 gap-3 lg:grid-cols-3">
      <!-- 信心指数与实时路由决策 -->
      <div class="min-w-0 overflow-hidden rounded-md border border-line bg-panel-2/60 p-3 lg:col-span-2">
        <div class="flex flex-wrap items-center justify-between gap-2 text-[12px]">
          <span class="inline-flex min-w-0 items-center gap-1.5 font-medium">
            <Activity class="size-3.5 shrink-0 text-primary" />
            <span class="truncate">市场信心指数（Confidence Index）</span>
          </span>
          <span class="num shrink-0 font-semibold">
            <template v-if="confidencePct !== null">
              <RollingNumber :value="confidencePct" /> / 100
            </template>
            <template v-else>— / 100</template>
            <span
              v-if="status && status.cooldownRemainingSecs > 0"
              class="ml-2 text-[11px] font-normal text-muted-fg"
            >
              冷却剩余 {{ status.cooldownRemainingSecs }}s
            </span>
          </span>
        </div>
        <div class="mt-2 h-1.5 w-full overflow-hidden rounded-full bg-line/60">
          <div
            class="h-full rounded-full transition-all duration-300"
            :style="{ width: `${confidencePct ?? 0}%`, background: regimeMeta.barColor }"
          />
        </div>
        <div class="mt-2.5 flex items-start gap-2 text-[12px] leading-snug text-fg">
          <ShieldAlert
            v-if="status?.regime === 'extreme_panic'"
            class="mt-0.5 size-3.5 shrink-0 text-down"
          />
          <Zap v-else class="mt-0.5 size-3.5 shrink-0 text-primary" />
          <div class="min-w-0 flex-1 break-words">
            <div>{{ regimeMeta.summary }}</div>
            <div v-if="status?.reason" class="mt-1 break-all font-mono text-[11px] text-muted-fg">
              触发依据：{{ status.reason }}
            </div>
          </div>
        </div>
        <div
          v-if="patternMeta && patternMetricChips.length"
          class="mt-2.5 flex flex-wrap items-center gap-x-3 gap-y-1 rounded border border-line/70 bg-panel/50 px-2.5 py-1.5 text-[11px]"
        >
          <span class="inline-flex items-center gap-1 font-medium text-fg">
            <Compass class="size-3 shrink-0 text-primary" />
            形态指标
            <span v-if="patternMeta.confPct !== null" class="num text-muted-fg">
              ({{ patternMeta.confPct }}%)
            </span>
          </span>
          <span
            v-for="chip in patternMetricChips"
            :key="chip.k"
            class="num text-muted-fg"
          >
            {{ chip.k }}
            <span class="ml-0.5 font-mono text-fg">{{ chip.v }}</span>
          </span>
          <span v-if="patternMeta.holdSecs > 0" class="num text-faint-fg">
            滞回 {{ patternMeta.holdSecs }}s
          </span>
        </div>
        <div v-if="recommendedStrategies.length" class="mt-2.5 flex flex-wrap items-center gap-1.5">
          <span class="text-[11px] text-faint-fg">当前行情适配策略：</span>
          <Badge
            v-for="name in recommendedStrategies"
            :key="name"
            variant="outline"
            class="max-w-full break-all font-mono text-[11px]"
          >
            {{ name }}
          </Badge>
        </div>
        <div
          v-else-if="emptyAllocationNotice"
          class="mt-2.5 rounded border px-2.5 py-2 text-[11px]"
          :class="emptyAllocationNotice.boxClass"
        >
          <div class="font-medium">{{ emptyAllocationNotice.title }}</div>
          <div class="mt-0.5 text-muted-fg">{{ emptyAllocationNotice.hint }}</div>
          <div
            v-if="filteredOrdinaryStrategies.length"
            class="mt-1.5 flex flex-wrap items-center gap-1.5"
          >
            <Badge
              v-for="item in filteredOrdinaryStrategies"
              :key="`${item.strategy}-${item.reason}`"
              variant="outline"
              class="max-w-full break-all font-mono text-[11px]"
              :title="item.detail || item.reason"
            >
              {{ item.strategy }} · {{ item.label }}
            </Badge>
          </div>
        </div>
        <div
          v-if="recommendedStrategies.length && filteredOrdinaryStrategies.length"
          class="mt-2 flex flex-wrap items-center gap-1.5"
        >
          <span class="text-[11px] text-faint-fg">已过滤策略：</span>
          <Badge
            v-for="item in filteredOrdinaryStrategies"
            :key="`${item.strategy}-${item.reason}`"
            variant="outline"
            class="max-w-full break-all font-mono text-[11px] text-muted-fg"
            :title="item.detail || item.reason"
          >
            {{ item.strategy }} · {{ item.label }}
          </Badge>
        </div>
      </div>

      <!-- 影子榜：后台最强变体 -->
      <div class="flex min-w-0 flex-col justify-between overflow-hidden rounded-md border border-line bg-panel-2/60 p-3">
        <div class="min-w-0">
          <div class="flex flex-wrap items-center justify-between gap-2">
            <span class="text-[12px] font-medium">影子榜（后台最强变体）</span>
            <Button variant="ghost" size="sm" class="shrink-0" @click="openEvolution">查看进化</Button>
          </div>
          <div v-if="topVariants.length" class="mt-2 space-y-2">
            <div
              v-for="v in topVariants"
              :key="`${v.strategy}-${v.id}`"
              class="flex min-w-0 flex-col gap-0.5 text-[11px] sm:flex-row sm:items-center sm:justify-between sm:gap-2"
            >
              <span class="min-w-0 truncate font-mono text-fg" :title="`${v.strategy} · ${v.label}`">
                {{ v.strategy }}
                <span class="text-faint-fg">({{ v.isBaseline ? '基线' : v.label }})</span>
              </span>
              <span class="num shrink-0 whitespace-nowrap text-muted-fg">
                WR {{ pct(Number(v.winRate)) }} ·
                <span :class="Number(v.totalPnlUsd) >= 0 ? 'text-up' : 'text-down'">
                  {{ signedMoney(v.totalPnlUsd) }}
                </span>
              </span>
            </div>
          </div>
          <p v-else class="mt-2 text-[11px] leading-snug text-faint-fg">
            影子引擎正在后台积累样本，达到最小样本数后将在此展示各策略最强变体。
          </p>
        </div>
        <div v-if="loadError" class="mt-2 text-[11px] text-down">
          状态拉取异常：{{ loadError }}
        </div>
      </div>
    </div>
  </Card>
</template>
