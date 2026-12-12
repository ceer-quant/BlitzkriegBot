<script setup lang="ts">
/**
 * 抗延迟分层做市（Slow-MM, 200ms–1000ms RTT）工作台。
 *
 * Phase 0 影子验证面（零实盘资金风险）：
 *  - 实时接入内核活盘口流，按设定的 RTT 模拟单程下单/撤单在途延迟；
 *  - 计算延迟安全垫（k_lat * sigma_1s * sqrt(RTT_p95)）+ A-S 库存偏斜双边报价；
 *  - 诚实记录在途撤单被扫次数、+5s / +30s Markout 与估算返佣后净 EV；
 *  - 供操作员完成 48 小时 Phase 0 达标验证后再决定是否推进小额实盘。
 */
import { computed, onMounted, ref, watch } from 'vue'
import {
  Activity,
  Gauge,
  RefreshCw,
  RotateCcw,
  ShieldCheck,
  SlidersHorizontal,
} from 'lucide-vue-next'
import {
  api,
  type SlowMmPreset,
  type SlowMmPullReason,
  type SlowMmStatusDoc,
} from '@/api/client'
import { usePanelStore } from '@/stores/panel'
import { clockTime, num, signedMoney } from '@/lib/format'
import Card from '@/components/ui/card/Card.vue'
import CardHeader from '@/components/ui/card/CardHeader.vue'
import Badge from '@/components/ui/badge/Badge.vue'
import Button from '@/components/ui/button/Button.vue'
import Switch from '@/components/ui/switch/Switch.vue'
import StatTile from '@/components/ui/stat/StatTile.vue'
import EmptyState from '@/components/ui/empty/EmptyState.vue'
import AlertBanner from '@/components/ui/alert/AlertBanner.vue'
import RollingNumber from '@/components/ui/roll/RollingNumber.vue'

interface PresetMeta {
  id: SlowMmPreset
  label: string
  hint: string
}

const PRESETS: PresetMeta[] = [
  {
    id: 'conservative_high_latency',
    label: '保守防守',
    hint: '500–1000ms RTT · 宽半价差与高安全垫',
  },
  {
    id: 'balanced_mid_latency',
    label: '均衡做市',
    hint: '200–500ms RTT · 标准 A-S 库存偏斜',
  },
  {
    id: 'reward_harvester',
    label: '奖励收割',
    hint: '200–600ms RTT · 小单紧贴奖励带',
  },
]

const PULL_REASON_LABELS: Record<SlowMmPullReason, string> = {
  regime_trend_shock: '单边趋势撤单',
  expiry_gamma_shield: '临近到期保护',
  dead_man_rtt_exceeded: 'RTT 超限熔断',
  toxicity_cooldown: '毒流冷却期',
  invalid_book: '盘口无效',
}

const store = usePanelStore()

const status = ref<SlowMmStatusDoc | null>(null)
const loading = ref(true)
const saving = ref(false)
const error = ref<string | null>(null)
const flash = ref<{ tone: 'info' | 'error'; msg: string } | null>(null)
const rttInput = ref<number>(450)

async function loadStatus(silent = false): Promise<void> {
  if (!silent) loading.value = true
  try {
    const doc = await api.slowMmStatus()
    if (doc.error) {
      error.value = doc.error
    } else {
      status.value = doc
      if (!saving.value) {
        rttInput.value = doc.simulatedRttMs
      }
      error.value = null
    }
  } catch (e) {
    error.value = e instanceof Error ? e.message : String(e)
  } finally {
    loading.value = false
  }
}

watch(
  () => store.lastUpdated,
  () => {
    void loadStatus(true)
  },
)
onMounted(() => {
  void loadStatus()
})

const regimeBadge = computed<{ label: string; variant: 'up' | 'gold' | 'down' | 'outline' }>(() => {
  const r = status.value?.regime ?? ''
  if (r === 'chop') return { label: '震荡允许挂单', variant: 'up' }
  if (r === 'transition') return { label: '过渡降档收紧', variant: 'gold' }
  if (r === 'trend_shock') return { label: '单边冲击全撤', variant: 'down' }
  return { label: '等待行情', variant: 'outline' }
})

const elapsedLabel = computed(() => {
  const sec = status.value?.elapsedSec ?? 0
  const h = Math.floor(sec / 3600)
  const m = Math.floor((sec % 3600) / 60)
  const s = sec % 60
  if (h > 0) return `${h}h ${m}m`
  if (m > 0) return `${m}m ${s}s`
  return `${s}s`
})

function formatCents(v: number | null | undefined): string {
  if (v == null || !Number.isFinite(v)) return '—'
  return `${(v * 100).toFixed(1)}¢`
}

function formatSignedCents(v: number | null | undefined): string {
  if (v == null || !Number.isFinite(v)) return '—'
  return `${v >= 0 ? '+' : ''}${v.toFixed(2)}¢`
}

function shortToken(id: string): string {
  if (id.length <= 14) return id
  return `${id.slice(0, 6)}…${id.slice(-4)}`
}

async function toggleEnabled(next: boolean): Promise<void> {
  if (saving.value) return
  saving.value = true
  flash.value = null
  try {
    const doc = await api.slowMmSetConfig({ enabled: next })
    if (doc.error) throw new Error(doc.error)
    status.value = doc
    flash.value = {
      tone: 'info',
      msg: next ? '已启用 Slow-MM Phase 0 实时影子观察。' : '已暂停 Slow-MM 影子观察。',
    }
  } catch (e) {
    flash.value = {
      tone: 'error',
      msg: `更新开关失败：${e instanceof Error ? e.message : String(e)}`,
    }
  } finally {
    saving.value = false
  }
}

async function selectPreset(preset: SlowMmPreset): Promise<void> {
  if (saving.value || status.value?.config.preset === preset) return
  saving.value = true
  flash.value = null
  try {
    const doc = await api.slowMmSetConfig({ preset })
    if (doc.error) throw new Error(doc.error)
    status.value = doc
    const label = PRESETS.find((p) => p.id === preset)?.label ?? preset
    flash.value = {
      tone: 'info',
      msg: `已切换至「${label}」预设并重置影子统计窗口。`,
    }
  } catch (e) {
    flash.value = {
      tone: 'error',
      msg: `切换预设失败：${e instanceof Error ? e.message : String(e)}`,
    }
  } finally {
    saving.value = false
  }
}

async function applySimulatedRtt(): Promise<void> {
  if (saving.value) return
  const clamped = Math.max(50, Math.min(3000, Math.round(Number(rttInput.value) || 450)))
  rttInput.value = clamped
  saving.value = true
  flash.value = null
  try {
    const doc = await api.slowMmSetConfig({ simulatedRttMs: clamped })
    if (doc.error) throw new Error(doc.error)
    status.value = doc
    flash.value = {
      tone: 'info',
      msg: `模拟网络 RTT 已更新为 ${clamped} ms（单程在途延迟 ${Math.round(clamped / 2)} ms）。`,
    }
  } catch (e) {
    flash.value = {
      tone: 'error',
      msg: `更新模拟 RTT 失败：${e instanceof Error ? e.message : String(e)}`,
    }
  } finally {
    saving.value = false
  }
}

async function resetShadowStats(): Promise<void> {
  if (saving.value) return
  saving.value = true
  flash.value = null
  try {
    const doc = await api.slowMmReset()
    if (doc.error) throw new Error(doc.error)
    status.value = doc
    flash.value = {
      tone: 'info',
      msg: '已清零 Slow-MM 影子验证计数与各盘口模拟库存。',
    }
  } catch (e) {
    flash.value = {
      tone: 'error',
      msg: `重置失败：${e instanceof Error ? e.message : String(e)}`,
    }
  } finally {
    saving.value = false
  }
}
</script>

<template>
  <div class="rise-in space-y-3.5">
    <AlertBanner v-if="error" tone="error" title="做市状态读取失败">
      {{ error }}
    </AlertBanner>

    <AlertBanner
      v-if="flash"
      :tone="flash.tone"
      title="做市配置回执"
      dismissible
      @dismiss="flash = null"
    >
      {{ flash.msg }}
    </AlertBanner>

    <!-- 顶部控制条与预设选择 -->
    <Card dense>
      <CardHeader label="抗延迟做市（Slow-MM · Phase 0 影子验证）">
        <template #action>
          <div class="flex flex-wrap items-center gap-2">
            <Badge :variant="status?.liveEntriesAllowed ? 'up' : 'gold'" dot>
              {{ status?.liveEntriesAllowed ? '实盘做市已解锁' : 'Phase 0 影子学习 · 禁止开仓' }}
            </Badge>
            <Badge :variant="regimeBadge.variant">{{ regimeBadge.label }}</Badge>
            <div class="flex items-center gap-2 rounded-md border border-line bg-panel-2 px-2.5 py-1">
              <span class="text-[12px] text-muted-fg">影子采集中</span>
              <Switch
                :model-value="Boolean(status?.enabled)"
                :disabled="saving"
                @update:model-value="toggleEnabled"
              />
            </div>
            <Button variant="outline" size="sm" :disabled="saving" @click="resetShadowStats">
              <RotateCcw class="size-3.5" />重置统计
            </Button>
            <Button variant="ghost" size="icon-sm" title="刷新状态" @click="loadStatus()">
              <RefreshCw class="size-3.5" :class="loading && 'animate-spin'" />
            </Button>
          </div>
        </template>
      </CardHeader>

      <div class="grid gap-3 lg:grid-cols-[1fr_auto] lg:items-center">
        <!-- 三档预设按钮 -->
        <div class="grid gap-2 sm:grid-cols-3">
          <button
            v-for="p in PRESETS"
            :key="p.id"
            type="button"
            :disabled="saving"
            class="rounded-lg border px-3 py-2 text-left transition-colors"
            :class="
              status?.config.preset === p.id
                ? 'border-primary bg-panel-2 text-fg'
                : 'border-line bg-panel-2/50 text-muted-fg hover:border-line-strong hover:text-fg'
            "
            @click="selectPreset(p.id)"
          >
            <div class="flex items-center justify-between gap-2">
              <span class="text-[13px] font-semibold">{{ p.label }}</span>
              <Badge v-if="status?.config.preset === p.id" variant="gold">当前</Badge>
            </div>
            <p class="mt-0.5 text-[11.5px] text-faint-fg">{{ p.hint }}</p>
          </button>
        </div>

        <!-- 模拟 RTT 控制 -->
        <div class="flex flex-wrap items-center gap-2 rounded-lg border border-line bg-panel-2 px-3 py-2">
          <Gauge class="size-4 text-muted-fg" />
          <label for="slow-mm-rtt" class="text-[12px] text-muted-fg">模拟 RTT (ms)</label>
          <input
            id="slow-mm-rtt"
            v-model.number="rttInput"
            type="number"
            min="50"
            max="3000"
            step="50"
            class="num w-20 rounded border border-line bg-panel px-2 py-1 text-right text-[13px] text-fg focus:border-primary focus:outline-none"
          >
          <Button variant="gold" size="sm" :disabled="saving" @click="applySimulatedRtt">
            <SlidersHorizontal class="size-3.5" />应用
          </Button>
        </div>
      </div>

      <!-- 当前核心参数摘要 -->
      <div
        v-if="status"
        class="mt-3 flex flex-wrap items-center gap-x-4 gap-y-1.5 rounded-lg border border-line bg-panel-2/60 px-3 py-2 text-[12px] text-muted-fg"
      >
        <span class="figures">最小半价差 {{ formatCents(status.config.minHalfSpread) }}</span>
        <span class="figures">延迟安全垫 k={{ status.config.latencyCushionK.toFixed(1) }}</span>
        <span class="figures">改单死区 {{ formatCents(status.config.requoteDeadband) }}</span>
        <span class="figures">单笔挂单 {{ status.config.baseOrderShares }} 份</span>
        <span class="figures">单盘库存上限 {{ status.config.maxInventoryShares }} 份</span>
        <span class="figures">到期禁挂 &lt;{{ status.config.expiryCutoffSec }}s</span>
        <span class="figures">RTT 熔断 &gt;{{ status.config.deadManRttMs }}ms</span>
        <span class="figures ml-auto text-faint-fg">已观测 {{ elapsedLabel }}</span>
      </div>
    </Card>

    <template v-if="status">
      <!-- Phase 0 通关判定横幅 -->
      <AlertBanner
        :tone="status.totalFills === 0 ? 'info' : status.goNoGoPassed ? 'info' : 'warn'"
        :title="status.goNoGoPassed ? 'Phase 0 影子验证当前达标' : 'Phase 0 影子验证进度'"
      >
        {{ status.goNoGoSummary }}
      </AlertBanner>

      <!-- 4 张核心 KPI 卡片 -->
      <div class="grid gap-3.5 sm:grid-cols-2 xl:grid-cols-4">
        <StatTile label="活跃做市盘口" :value="num(status.activeMarkets)" tone="gold">
          <template #sub>
            累计行情 <span class="figures font-semibold"><RollingNumber :value="status.totalTicks" /></span> tick
            · 报单 <span class="figures"><RollingNumber :value="status.quotesSubmitted" /></span>
            · 撤单 <span class="figures"><RollingNumber :value="status.quotesCancelled" /></span>
          </template>
        </StatTile>

        <StatTile
          label="模拟成交 / 在途被扫"
          :value="`${num(status.totalFills)} / ${num(status.inFlightAdverseFills)}`"
          :tone="status.inFlightAdverseFills > 0 ? 'down' : 'default'"
        >
          <template #sub>
            Post-Only 拒单 <span class="figures"><RollingNumber :value="status.postOnlyRejects" /></span>
            · 净库存 <span class="figures">{{ status.netInventoryShares.toFixed(1) }}</span> 份
          </template>
        </StatTile>

        <StatTile
          label="估算净 EV（含返佣）"
          :value="signedMoney(status.netEvWithRebateUsd)"
          :tone="status.netEvWithRebateUsd >= 0 ? 'up' : 'down'"
        >
          <template #sub>
            价差 MTM <span class="figures">{{ signedMoney(status.realizedAndMtmPnlUsd) }}</span>
            · 估算返佣 <span class="figures">{{ signedMoney(status.estMakerRebateUsd) }}</span>
          </template>
        </StatTile>

        <StatTile
          label="平均 Markout（+5s / +30s）"
          :value="`${formatSignedCents(status.meanMarkout5sCents)} / ${formatSignedCents(status.meanMarkout30sCents)}`"
          :tone="status.meanMarkout30sCents >= 0 ? 'up' : status.meanMarkout30sCents >= -0.5 ? 'gold' : 'down'"
        >
          <template #sub>
            RTT p50/p95 <span class="figures">{{ status.rttP50Ms }} / {{ status.rttP95Ms }} ms</span>
          </template>
        </StatTile>
      </div>

      <!-- 各盘口实时做市与 Markout 诊断表 -->
      <Card dense>
        <CardHeader label="实时盘口报价与 Markout 审计">
          <template #action>
            <div class="flex items-center gap-2 text-[11.5px] text-faint-fg">
              <Activity class="size-3.5" />
              <span>Phase 0 达标门控：净 EV &gt; 0 且 +30s Markout ≥ -0.50¢</span>
            </div>
          </template>
        </CardHeader>

        <div v-if="status.markets.length" class="-mx-2 overflow-x-auto">
          <table class="w-full min-w-[920px] text-[13px]">
            <thead>
              <tr class="text-left">
                <th class="label-micro px-2 pb-2">标的 / Token</th>
                <th class="label-micro px-2 pb-2 text-right">盘口 Bid / Ask</th>
                <th class="label-micro px-2 pb-2 text-right">我方报价 Bid / Ask</th>
                <th class="label-micro px-2 pb-2 text-right">安全垫半价差</th>
                <th class="label-micro px-2 pb-2 text-right">库存</th>
                <th class="label-micro px-2 pb-2 text-right">成交 / 在途被扫</th>
                <th class="label-micro px-2 pb-2 text-right">+5s / +30s Markout</th>
                <th class="label-micro px-2 pb-2 text-right">净 EV</th>
                <th class="label-micro px-2 pb-2 text-right">状态 / 更新</th>
              </tr>
            </thead>
            <tbody>
              <tr
                v-for="row in status.markets"
                :key="row.tokenId"
                class="border-t border-line hover:bg-panel-2"
              >
                <td class="px-2 py-2.5">
                  <div class="font-semibold">{{ row.asset }}</div>
                  <div class="num text-[11px] text-faint-fg">{{ shortToken(row.tokenId) }}</div>
                </td>
                <td class="px-2 py-2.5 text-right num text-muted-fg">
                  {{ formatCents(row.marketBid) }} / {{ formatCents(row.marketAsk) }}
                </td>
                <td class="px-2 py-2.5 text-right num font-semibold">
                  <span v-if="row.pullReason" class="text-down font-normal">
                    {{ PULL_REASON_LABELS[row.pullReason] }}
                  </span>
                  <span v-else>
                    {{ formatCents(row.quoteBid) }} / {{ formatCents(row.quoteAsk) }}
                  </span>
                </td>
                <td class="px-2 py-2.5 text-right num text-muted-fg">
                  {{ formatCents(row.halfSpread) }}
                  <span v-if="row.toxicityMultiplier > 1.01" class="ml-1 text-[11px] text-gold">
                    ×{{ row.toxicityMultiplier.toFixed(2) }}
                  </span>
                </td>
                <td class="px-2 py-2.5 text-right num">
                  {{ row.inventoryShares.toFixed(1) }}
                </td>
                <td class="px-2 py-2.5 text-right num">
                  <span>{{ row.totalFills }}</span>
                  <span class="mx-1 text-faint-fg">/</span>
                  <span :class="row.inFlightAdverseFills > 0 ? 'text-down font-semibold' : 'text-muted-fg'">
                    {{ row.inFlightAdverseFills }}
                  </span>
                </td>
                <td class="px-2 py-2.5 text-right num">
                  <span :class="row.meanMarkout5sCents >= 0 ? 'text-up' : 'text-down'">
                    {{ formatSignedCents(row.meanMarkout5sCents) }}
                  </span>
                  <span class="mx-1 text-faint-fg">/</span>
                  <span :class="row.meanMarkout30sCents >= 0 ? 'text-up' : 'text-down'">
                    {{ formatSignedCents(row.meanMarkout30sCents) }}
                  </span>
                </td>
                <td
                  class="px-2 py-2.5 text-right num font-semibold"
                  :class="row.netEvWithRebateUsd >= 0 ? 'text-up' : 'text-down'"
                >
                  {{ signedMoney(row.netEvWithRebateUsd) }}
                </td>
                <td class="px-2 py-2.5 text-right">
                  <div class="flex items-center justify-end gap-1.5">
                    <Badge
                      v-if="row.totalFills === 0"
                      variant="outline"
                    >
                      观测中
                    </Badge>
                    <Badge
                      v-else
                      :variant="row.goNoGoPassed ? 'up' : 'down'"
                    >
                      <ShieldCheck v-if="row.goNoGoPassed" class="mr-1 size-3" />
                      {{ row.goNoGoPassed ? '达标' : '未达标' }}
                    </Badge>
                    <span class="num text-[11px] text-faint-fg">{{ clockTime(row.lastTsMs) }}</span>
                  </div>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
        <EmptyState
          v-else
          :loading="loading"
          text="等待实时盘口数据接入"
          hint="当内核收到 Polymarket/Kalshi 实时 L2 盘口后，Phase 0 影子做市引擎会自动在此展示各盘口延迟安全垫报价、在途撤单风控与 Markout 统计。"
        />
      </Card>
    </template>
  </div>
</template>
