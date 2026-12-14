<script setup lang="ts">
/**
 * 抗延迟分层做市（Slow-MM）完整控制与监控工作台。
 *
 * 覆盖两层闭环：
 *  1. 实盘做市控制面：
 *     - 显式解锁 / 锁定实盘做市开仓（自动联动 passive_market_maker 启停与参数同步，配置持久化至 slow-mm-config.json）；
 *     - 一键紧急全撤做市挂单（仅撤开仓 BUY，永不阻断平仓 SELL）；
 *     - 实时展示真实做市持仓、真实在途挂单、实盘已实现盈亏、Dead-Man RTT 熔断、TrendShock 防护与 30% 做市舱壁占用；
 *  2. Phase 0 影子验证面：
 *     - 实时盘口模拟延迟安全垫、A-S 库存偏斜、+5s / +30s Markout 与估算返佣后净 EV，辅助参数调优。
 */
import { computed, onMounted, ref, watch } from 'vue'
import {
  Activity,
  AlertTriangle,
  Gauge,
  Layers,
  Lock,
  RefreshCw,
  RotateCcw,
  Save,
  ShieldAlert,
  ShieldCheck,
  SlidersHorizontal,
  Unlock,
} from 'lucide-vue-next'
import {
  api,
  type SlowMmConfigPatchBody,
  type SlowMmPreset,
  type SlowMmPullReason,
  type SlowMmStatusDoc,
} from '@/api/client'
import { usePanelStore } from '@/stores/panel'
import { clockTime, money, num, signedMoney } from '@/lib/format'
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

const LIVE_PULL_REASON_LABELS: Record<string, string> = {
  operator_emergency_pull: '操作员一键紧急撤单',
  live_mode_locked: '锁定实盘做市自动撤单',
  regime_trend_shock: '单边冲击自动撤单',
  dead_man_rtt_exceeded: 'Dead-Man RTT 熔断自动撤单',
}

const store = usePanelStore()

const status = ref<SlowMmStatusDoc | null>(null)
const loading = ref(true)
const saving = ref(false)
const error = ref<string | null>(null)
const flash = ref<{ tone: 'info' | 'error'; msg: string } | null>(null)
const confirmUnlockOpen = ref(false)
const showTuning = ref(false)

// Parameter tuning form state (synced from server unless actively edited)
const formDirty = ref(false)
const formAssets = ref('BTC,ETH,SOL,XRP')
const formMinHalfSpreadCents = ref(2.0)
const formLatencyK = ref(1.6)
const formDeadbandCents = ref(1.5)
const formBaseShares = ref(15)
const formMaxInventory = ref(80)
const formExpiryCutoffSec = ref(45)
const formDeadManRttMs = ref(1200)
const formSimulatedRttMs = ref(450)
const formLongOnly = ref(true)

function syncFormFromDoc(doc: SlowMmStatusDoc): void {
  formAssets.value = doc.config.assets || 'BTC,ETH,SOL,XRP'
  formMinHalfSpreadCents.value = Number((doc.config.minHalfSpread * 100).toFixed(2))
  formLatencyK.value = Number(doc.config.latencyCushionK.toFixed(2))
  formDeadbandCents.value = Number((doc.config.requoteDeadband * 100).toFixed(2))
  formBaseShares.value = doc.config.baseOrderShares
  formMaxInventory.value = doc.config.maxInventoryShares
  formExpiryCutoffSec.value = doc.config.expiryCutoffSec
  formDeadManRttMs.value = doc.config.deadManRttMs
  formSimulatedRttMs.value = doc.simulatedRttMs
  formLongOnly.value = doc.config.longOnlyInventory
  formDirty.value = false
}

async function loadStatus(silent = false): Promise<void> {
  if (!silent) loading.value = true
  try {
    const doc = await api.slowMmStatus()
    if (doc.error) {
      error.value = doc.error
    } else {
      status.value = doc
      if (!saving.value && !formDirty.value) {
        syncFormFromDoc(doc)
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

const live = computed(() => status.value?.live ?? null)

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

const bulkheadUtilPct = computed(() => {
  const cap = live.value?.bulkheadCapUsd ?? 0
  const used = live.value?.bulkheadUsedUsd ?? 0
  if (cap <= 0) return 0
  return Math.min(100, Math.max(0, (used / cap) * 100))
})

const lastPullLabel = computed(() => {
  const reason = live.value?.lastPullReason
  if (!reason) return null
  return LIVE_PULL_REASON_LABELS[reason] ?? reason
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

async function applyPatch(patch: SlowMmConfigPatchBody, successMsg: string): Promise<void> {
  if (saving.value) return
  saving.value = true
  flash.value = null
  try {
    const doc = await api.slowMmSetConfig(patch)
    if (doc.error) throw new Error(doc.error)
    status.value = doc
    syncFormFromDoc(doc)
    flash.value = { tone: 'info', msg: successMsg }
  } catch (e) {
    flash.value = {
      tone: 'error',
      msg: `更新做市配置失败：${e instanceof Error ? e.message : String(e)}`,
    }
  } finally {
    saving.value = false
  }
}

async function toggleEnabled(next: boolean): Promise<void> {
  await applyPatch(
    { enabled: next },
    next ? '已启用 Slow-MM 实时盘口影子观察。' : '已暂停 Slow-MM 影子观察。',
  )
}

function requestLiveToggle(): void {
  if (saving.value) return
  if (status.value?.liveEntriesAllowed) {
    confirmUnlockOpen.value = false
    void applyPatch(
      { liveEntriesAllowed: false },
      '已锁定实盘做市：passive_market_maker 已停用，所有在途做市开仓挂单已自动撤回。',
    )
  } else {
    confirmUnlockOpen.value = true
  }
}

async function confirmUnlockLive(): Promise<void> {
  confirmUnlockOpen.value = false
  await applyPatch(
    { liveEntriesAllowed: true },
    '已解锁实盘做市：passive_market_maker 已启用并同步参数，受 TrendShock、Dead-Man RTT 与 30% 舱壁三重保护。',
  )
}

async function emergencyPullQuotes(): Promise<void> {
  await applyPatch(
    { pullQuotes: true },
    '已触发一键紧急撤单：所有做市开仓 BUY 挂单已下发撤单（平仓 SELL 保持畅通）。',
  )
}

async function selectPreset(preset: SlowMmPreset): Promise<void> {
  if (saving.value || status.value?.config.preset === preset) return
  const label = PRESETS.find((p) => p.id === preset)?.label ?? preset
  await applyPatch(
    { preset },
    `已切换至「${label}」预设，参数已持久化并同步至 passive_market_maker。`,
  )
}

async function saveTuningParams(): Promise<void> {
  const minHalfSpread = Math.max(0.005, Math.min(0.25, (Number(formMinHalfSpreadCents.value) || 2) / 100))
  const requoteDeadband = Math.max(0.005, Math.min(0.10, (Number(formDeadbandCents.value) || 1.5) / 100))
  const latencyCushionK = Math.max(0.2, Math.min(6.0, Number(formLatencyK.value) || 1.6))
  const baseOrderShares = Math.max(1, Math.min(500, Number(formBaseShares.value) || 15))
  const maxInventoryShares = Math.max(5, Math.min(5000, Number(formMaxInventory.value) || 80))
  const expiryCutoffSec = Math.max(10, Math.min(300, Math.round(Number(formExpiryCutoffSec.value) || 45)))
  const deadManRttMs = Math.max(200, Math.min(5000, Math.round(Number(formDeadManRttMs.value) || 1200)))
  const simulatedRttMs = Math.max(50, Math.min(3000, Math.round(Number(formSimulatedRttMs.value) || 450)))

  await applyPatch(
    {
      assets: formAssets.value,
      minHalfSpread,
      latencyCushionK,
      requoteDeadband,
      baseOrderShares,
      maxInventoryShares,
      expiryCutoffSec,
      deadManRttMs,
      simulatedRttMs,
      longOnlyInventory: formLongOnly.value,
    },
    '做市参数已持久化保存并实时同步到 passive_market_maker。',
  )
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
      msg: '已清零 Slow-MM 影子验证计数与各盘口模拟库存（不影响实盘做市持仓）。',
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

    <!-- 二次确认解锁实盘做市 -->
    <AlertBanner
      v-if="confirmUnlockOpen"
      tone="warn"
      title="确认解锁实盘做市开仓？"
    >
      <div class="flex flex-wrap items-center justify-between gap-3">
        <span>
          解锁后将启用 <strong>passive_market_maker</strong> 并放行实盘开仓挂单（受 TrendShock 单边撤单、Dead-Man RTT 超限熔断与 30% 做市资金舱壁保护）。请确认当前标的与风控上限符合预期。
        </span>
        <div class="flex items-center gap-2">
          <Button variant="outline" size="sm" @click="confirmUnlockOpen = false">取消</Button>
          <Button variant="gold" size="sm" :disabled="saving" @click="confirmUnlockLive">
            <Unlock class="size-3.5" />确认解锁实盘
          </Button>
        </div>
      </div>
    </AlertBanner>

    <!-- 顶部控制条与预设选择 -->
    <Card dense>
      <CardHeader label="抗延迟做市（Slow-MM · 实盘控制与影子验证）">
        <template #action>
          <div class="flex flex-wrap items-center gap-2">
            <Badge :variant="status?.liveEntriesAllowed ? 'up' : 'gold'" dot>
              {{ status?.liveEntriesAllowed ? '实盘做市运行中' : 'Phase 0 影子锁定 · 禁止开仓' }}
            </Badge>
            <Badge :variant="regimeBadge.variant">{{ regimeBadge.label }}</Badge>
            <Badge v-if="live?.deadManTriggered" variant="down" dot>
              Dead-Man RTT 熔断
            </Badge>
            <Badge v-if="live?.bulkheadHalted" variant="down" dot>
              30% 舱壁回撤停机
            </Badge>

            <Button
              :variant="status?.liveEntriesAllowed ? 'outline' : 'gold'"
              size="sm"
              :disabled="saving"
              @click="requestLiveToggle"
            >
              <Lock v-if="status?.liveEntriesAllowed" class="size-3.5" />
              <Unlock v-else class="size-3.5" />
              {{ status?.liveEntriesAllowed ? '锁定实盘' : '解锁实盘做市' }}
            </Button>

            <Button
              variant="outline"
              size="sm"
              :disabled="saving"
              @click="emergencyPullQuotes"
            >
              <ShieldAlert class="size-3.5 text-down" />一键全撤挂单
            </Button>

            <div class="flex items-center gap-2 rounded-md border border-line bg-panel-2 px-2.5 py-1">
              <span class="text-[12px] text-muted-fg">影子采集</span>
              <Switch
                :model-value="Boolean(status?.enabled)"
                :disabled="saving"
                @update:model-value="toggleEnabled"
              />
            </div>

            <Button variant="outline" size="sm" :disabled="saving" @click="resetShadowStats">
              <RotateCcw class="size-3.5" />重置影子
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

        <!-- 参数面板展开开关 -->
        <div class="flex items-center gap-2">
          <Button variant="outline" size="sm" @click="showTuning = !showTuning">
            <SlidersHorizontal class="size-3.5" />
            {{ showTuning ? '收起参数调优' : '展开参数调优' }}
          </Button>
        </div>
      </div>

      <!-- 当前核心参数摘要 -->
      <div
        v-if="status"
        class="mt-3 flex flex-wrap items-center gap-x-4 gap-y-1.5 rounded-lg border border-line bg-panel-2/60 px-3 py-2 text-[12px] text-muted-fg"
      >
        <span>标的 <strong class="text-fg">{{ status.config.assets }}</strong></span>
        <span class="figures">最小半价差 {{ formatCents(status.config.minHalfSpread) }}</span>
        <span class="figures">安全垫 k={{ status.config.latencyCushionK.toFixed(1) }}</span>
        <span class="figures">改单死区 {{ formatCents(status.config.requoteDeadband) }}</span>
        <span class="figures">单笔 {{ status.config.baseOrderShares }} 份</span>
        <span class="figures">库存上限 {{ status.config.maxInventoryShares }} 份</span>
        <span class="figures">到期禁挂 &lt;{{ status.config.expiryCutoffSec }}s</span>
        <span class="figures">Dead-Man RTT &gt;{{ status.config.deadManRttMs }}ms</span>
        <span class="figures ml-auto text-faint-fg">已观测 {{ elapsedLabel }}</span>
      </div>

      <!-- 可折叠参数调优表单 -->
      <div
        v-if="showTuning"
        class="mt-3 rounded-lg border border-line bg-panel-2/50 p-3"
      >
        <div class="grid gap-3 sm:grid-cols-2 lg:grid-cols-5">
          <label class="flex flex-col gap-1 text-[12px] text-muted-fg">
            <span>做市标的（逗号分隔）</span>
            <input
              v-model="formAssets"
              type="text"
              placeholder="BTC,ETH,SOL,XRP"
              class="rounded border border-line bg-panel px-2.5 py-1.5 text-[13px] text-fg focus:border-primary focus:outline-none"
              @input="formDirty = true"
            >
          </label>

          <label class="flex flex-col gap-1 text-[12px] text-muted-fg">
            <span>最小半价差 (¢)</span>
            <input
              v-model.number="formMinHalfSpreadCents"
              type="number"
              min="0.5"
              max="25"
              step="0.5"
              class="num rounded border border-line bg-panel px-2.5 py-1.5 text-[13px] text-fg focus:border-primary focus:outline-none"
              @input="formDirty = true"
            >
          </label>

          <label class="flex flex-col gap-1 text-[12px] text-muted-fg">
            <span>延迟安全垫系数 k</span>
            <input
              v-model.number="formLatencyK"
              type="number"
              min="0.2"
              max="6"
              step="0.1"
              class="num rounded border border-line bg-panel px-2.5 py-1.5 text-[13px] text-fg focus:border-primary focus:outline-none"
              @input="formDirty = true"
            >
          </label>

          <label class="flex flex-col gap-1 text-[12px] text-muted-fg">
            <span>改单死区 (¢)</span>
            <input
              v-model.number="formDeadbandCents"
              type="number"
              min="0.5"
              max="10"
              step="0.5"
              class="num rounded border border-line bg-panel px-2.5 py-1.5 text-[13px] text-fg focus:border-primary focus:outline-none"
              @input="formDirty = true"
            >
          </label>

          <label class="flex flex-col gap-1 text-[12px] text-muted-fg">
            <span>单笔挂单份数</span>
            <input
              v-model.number="formBaseShares"
              type="number"
              min="1"
              max="500"
              step="1"
              class="num rounded border border-line bg-panel px-2.5 py-1.5 text-[13px] text-fg focus:border-primary focus:outline-none"
              @input="formDirty = true"
            >
          </label>

          <label class="flex flex-col gap-1 text-[12px] text-muted-fg">
            <span>单盘库存上限（份）</span>
            <input
              v-model.number="formMaxInventory"
              type="number"
              min="5"
              max="5000"
              step="5"
              class="num rounded border border-line bg-panel px-2.5 py-1.5 text-[13px] text-fg focus:border-primary focus:outline-none"
              @input="formDirty = true"
            >
          </label>

          <label class="flex flex-col gap-1 text-[12px] text-muted-fg">
            <span>临近到期禁挂 (秒)</span>
            <input
              v-model.number="formExpiryCutoffSec"
              type="number"
              min="10"
              max="300"
              step="5"
              class="num rounded border border-line bg-panel px-2.5 py-1.5 text-[13px] text-fg focus:border-primary focus:outline-none"
              @input="formDirty = true"
            >
          </label>

          <label class="flex flex-col gap-1 text-[12px] text-muted-fg">
            <span>Dead-Man RTT 熔断 (ms)</span>
            <input
              v-model.number="formDeadManRttMs"
              type="number"
              min="200"
              max="5000"
              step="50"
              class="num rounded border border-line bg-panel px-2.5 py-1.5 text-[13px] text-fg focus:border-primary focus:outline-none"
              @input="formDirty = true"
            >
          </label>

          <label class="flex flex-col gap-1 text-[12px] text-muted-fg">
            <span>影子模拟 RTT (ms)</span>
            <input
              v-model.number="formSimulatedRttMs"
              type="number"
              min="50"
              max="3000"
              step="50"
              class="num rounded border border-line bg-panel px-2.5 py-1.5 text-[13px] text-fg focus:border-primary focus:outline-none"
              @input="formDirty = true"
            >
          </label>

          <div class="flex items-end justify-between gap-2">
            <label class="flex items-center gap-2 text-[12px] text-muted-fg">
              <Switch
                :model-value="formLongOnly"
                :disabled="saving"
                @update:model-value="(v) => { formLongOnly = v; formDirty = true }"
              />
              <span>仅多头库存</span>
            </label>
            <Button variant="gold" size="sm" :disabled="saving" @click="saveTuningParams">
              <Save class="size-3.5" />保存同步
            </Button>
          </div>
        </div>
      </div>
    </Card>

    <template v-if="status">
      <!-- 实盘做市执行与风控工作台 -->
      <Card v-if="live" dense>
        <CardHeader label="实盘做市执行与风控状态">
          <template #action>
            <div class="flex flex-wrap items-center gap-2">
              <Badge :variant="live.strategyEnabled ? 'up' : 'outline'">
                passive_market_maker {{ live.strategyEnabled ? '已启用' : '未启用' }}
              </Badge>
              <Badge
                :variant="live.deadManTriggered ? 'down' : live.measuredRttSamples > 0 ? 'up' : 'outline'"
              >
                <Gauge class="mr-1 size-3" />
                实测 RTT {{ live.measuredRttSamples > 0 ? `${live.measuredRttP50Ms}/${live.measuredRttP95Ms}ms` : '尚无样本' }}
              </Badge>
              <Badge
                v-if="live.bulkheadEnabled"
                :variant="live.bulkheadHalted ? 'down' : 'gold'"
              >
                <Layers class="mr-1 size-3" />
                舱壁 <span class="figures">{{ live.bulkheadAllocationPct.toFixed(0) }}%</span> · {{ live.bulkheadHalted ? '已停机' : '正常' }}
              </Badge>
            </div>
          </template>
        </CardHeader>

        <!-- 最近一次实盘自动/手动撤单审计 -->
        <AlertBanner
          v-if="lastPullLabel"
          :tone="live.lastPullCancelledCount > 0 ? 'warn' : 'info'"
          title="最近一次做市撤单记录"
          class="mb-3"
        >
          {{ lastPullLabel }} · 撤回 <strong class="figures">{{ live.lastPullCancelledCount }}</strong> 笔开仓挂单 · <span class="figures">{{ clockTime(live.lastPullAtMs) }}</span>
        </AlertBanner>

        <!-- 4 张实盘 KPI 卡片 -->
        <div class="grid gap-3.5 sm:grid-cols-2 xl:grid-cols-4">
          <StatTile
            label="实盘在途挂单 / 持仓"
            :value="`${num(live.restingOrdersCount)} / ${num(live.openPositionsCount)}`"
            :tone="live.restingOrdersCount > 0 || live.openPositionsCount > 0 ? 'gold' : 'default'"
          >
            <template #sub>
              挂买名义 <span class="figures">{{ money(live.restingBuyNotionalUsd) }}</span>
              · 持仓成本 <span class="figures">{{ money(live.openNotionalUsd) }}</span>
            </template>
          </StatTile>

          <StatTile
            label="实盘已实现盈亏"
            :value="signedMoney(live.liveRealizedPnlUsd)"
            :tone="live.liveRealizedPnlUsd >= 0 ? 'up' : 'down'"
          >
            <template #sub>
              平仓 <span class="figures">{{ num(live.liveClosedTrades) }}</span> 笔
              · 胜 <span class="figures text-up">{{ num(live.liveWins) }}</span>
              / 负 <span class="figures text-down">{{ num(live.liveLosses) }}</span>
            </template>
          </StatTile>

          <StatTile
            label="做市资金舱壁占用"
            :value="live.bulkheadEnabled ? `${bulkheadUtilPct.toFixed(1)}%` : '未启用'"
            :tone="live.bulkheadHalted ? 'down' : bulkheadUtilPct >= 80 ? 'gold' : 'up'"
          >
            <template #sub>
              已用 <span class="figures">{{ money(live.bulkheadUsedUsd) }}</span>
              / 上限 <span class="figures">{{ money(live.bulkheadCapUsd) }}</span>
            </template>
          </StatTile>

          <StatTile
            label="实时安全守卫"
            :value="live.trendShockActive || live.deadManTriggered || live.bulkheadHalted ? '拦截中' : '放行就绪'"
            :tone="live.trendShockActive || live.deadManTriggered || live.bulkheadHalted ? 'down' : 'up'"
          >
            <template #sub>
              TrendShock: {{ live.trendShockActive ? '触发' : '正常' }}
              · Dead-Man: {{ live.deadManTriggered ? '触发' : '正常' }}
            </template>
          </StatTile>
        </div>

        <!-- 实盘挂单与持仓双表 -->
        <div class="mt-3.5 grid gap-3.5 lg:grid-cols-2">
          <!-- 实盘在途挂单 -->
          <div class="rounded-lg border border-line bg-panel-2/40 p-3">
            <div class="mb-2 flex items-center justify-between">
              <span class="text-[12.5px] font-semibold text-fg">实盘在途做市挂单</span>
              <span class="figures text-[11.5px] text-faint-fg">{{ live.restingOrders.length }} 笔</span>
            </div>
            <div v-if="live.restingOrders.length" class="-mx-1 overflow-x-auto">
              <table class="w-full text-[12.5px]">
                <thead>
                  <tr class="text-left">
                    <th class="label-micro px-1.5 pb-1.5">标的 / 方向</th>
                    <th class="label-micro px-1.5 pb-1.5 text-right">价格</th>
                    <th class="label-micro px-1.5 pb-1.5 text-right">已成 / 总量</th>
                    <th class="label-micro px-1.5 pb-1.5 text-right">状态</th>
                  </tr>
                </thead>
                <tbody>
                  <tr
                    v-for="o in live.restingOrders"
                    :key="o.orderId"
                    class="border-t border-line"
                  >
                    <td class="px-1.5 py-1.5">
                      <span class="font-semibold">{{ o.asset }}</span>
                      <Badge :variant="o.side === 'BUY' ? 'up' : 'down'" class="ml-1.5">
                        {{ o.side }} {{ o.direction.toUpperCase() }}
                      </Badge>
                    </td>
                    <td class="px-1.5 py-1.5 text-right num">{{ formatCents(o.price) }}</td>
                    <td class="px-1.5 py-1.5 text-right num">
                      {{ o.filledSize.toFixed(1) }} / {{ o.size.toFixed(1) }}
                    </td>
                    <td class="px-1.5 py-1.5 text-right text-[11.5px] text-muted-fg">
                      {{ o.status }}
                    </td>
                  </tr>
                </tbody>
              </table>
            </div>
            <p v-else class="py-4 text-center text-[12px] text-faint-fg">
              当前无实盘在途做市挂单
            </p>
          </div>

          <!-- 实盘做市持仓 -->
          <div class="rounded-lg border border-line bg-panel-2/40 p-3">
            <div class="mb-2 flex items-center justify-between">
              <span class="text-[12.5px] font-semibold text-fg">实盘做市持仓</span>
              <span class="figures text-[11.5px] text-faint-fg">{{ live.openPositions.length }} 笔</span>
            </div>
            <div v-if="live.openPositions.length" class="-mx-1 overflow-x-auto">
              <table class="w-full text-[12.5px]">
                <thead>
                  <tr class="text-left">
                    <th class="label-micro px-1.5 pb-1.5">标的 / 方向</th>
                    <th class="label-micro px-1.5 pb-1.5 text-right">份数</th>
                    <th class="label-micro px-1.5 pb-1.5 text-right">均价 / 现价</th>
                    <th class="label-micro px-1.5 pb-1.5 text-right">浮盈</th>
                  </tr>
                </thead>
                <tbody>
                  <tr
                    v-for="p in live.openPositions"
                    :key="`${p.accountId}-${p.tokenId}`"
                    class="border-t border-line"
                  >
                    <td class="px-1.5 py-1.5">
                      <span class="font-semibold">{{ p.asset }}</span>
                      <span class="ml-1.5 text-[11.5px] uppercase text-muted-fg">{{ p.direction }}</span>
                    </td>
                    <td class="px-1.5 py-1.5 text-right num">{{ p.shares.toFixed(2) }}</td>
                    <td class="px-1.5 py-1.5 text-right num text-muted-fg">
                      {{ formatCents(p.entryPrice) }} / {{ formatCents(p.currentPrice) }}
                    </td>
                    <td
                      class="px-1.5 py-1.5 text-right num font-semibold"
                      :class="p.unrealizedPnlUsd >= 0 ? 'text-up' : 'text-down'"
                    >
                      {{ signedMoney(p.unrealizedPnlUsd) }}
                    </td>
                  </tr>
                </tbody>
              </table>
            </div>
            <p v-else class="py-4 text-center text-[12px] text-faint-fg">
              当前无实盘做市持仓
            </p>
          </div>
        </div>
      </Card>

      <!-- Phase 0 通关判定横幅 -->
      <AlertBanner
        :tone="status.totalFills === 0 ? 'info' : status.goNoGoPassed ? 'info' : 'warn'"
        :title="status.goNoGoPassed ? 'Phase 0 影子验证当前达标' : 'Phase 0 影子验证进度'"
      >
        {{ status.goNoGoSummary }}
      </AlertBanner>

      <!-- 4 张影子核心 KPI 卡片 -->
      <div class="grid gap-3.5 sm:grid-cols-2 xl:grid-cols-4">
        <StatTile label="影子活跃盘口" :value="num(status.activeMarkets)" tone="gold">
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
          label="影子估算净 EV（含返佣）"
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
        <CardHeader label="影子盘口报价与 Markout 审计">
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
                  <span v-if="row.pullReason" class="font-normal text-down">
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
                  <span :class="row.inFlightAdverseFills > 0 ? 'font-semibold text-down' : 'text-muted-fg'">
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
                    <Badge v-if="row.totalFills === 0" variant="outline">
                      观测中
                    </Badge>
                    <Badge v-else :variant="row.goNoGoPassed ? 'up' : 'down'">
                      <ShieldCheck v-if="row.goNoGoPassed" class="mr-1 size-3" />
                      <AlertTriangle v-else class="mr-1 size-3" />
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
