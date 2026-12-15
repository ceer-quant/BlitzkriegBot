<script setup lang="ts">
/**
 * 生效风控卡（傻白甜单真源版 — RFC 241/242/243）：
 *   主视图只保留 3 组 / 8 项高频直觉控件：
 *     1. 每单下多少：下注比例（% + 实时 USD 估算预览）+ 单笔金额范围（最小 ~ 最大 USD）
 *     2. 最多开几单：总并发持仓上限（0=不限）+ 单币种持仓上限
 *     3. 亏了怎么停：当日最大亏损 + 连亏保护（连亏 N 次暂停 M 分钟）+ 止损 % + 止盈 %
 *   低频与专家参数（单笔最大亏损、单仓上限、份额上下限、最低权益、强平秒数、移动止盈、
 *   maker-first、执行策略规则）统一折叠在「高级设置」抽屉内。
 *   整张卡片共用底部唯一「保存」按钮，一次整段提交。
 */
import { computed, onMounted, ref, watch } from 'vue'
import { storeToRefs } from 'pinia'
import { ChevronRight, RefreshCw, RotateCcw, Save, ShieldCheck, Shield } from 'lucide-vue-next'
import { api, type RiskBound, type RiskLimitsDoc } from '@/api/client'
import { finiteNumber } from '@/lib/format'
import { usePanelStore } from '@/stores/panel'
import { useRiskLimitsStore } from '@/stores/risk-limits'
import Card from '@/components/ui/card/Card.vue'
import CardHeader from '@/components/ui/card/CardHeader.vue'
import Badge from '@/components/ui/badge/Badge.vue'
import Button from '@/components/ui/button/Button.vue'
import Input from '@/components/ui/input/Input.vue'
import Switch from '@/components/ui/switch/Switch.vue'
import AlertBanner from '@/components/ui/alert/AlertBanner.vue'
import SettingsExitConfigFields from './SettingsExitConfigFields.vue'
import { buildExitPatchFromBuffers, syncExitBuffers } from './exit-config-fields'

const props = defineProps<{
  /** 当前编辑中的最小下注金额（USD），用于实时估算单笔下单金额预览。 */
  minBudgetUsd?: string
  /** 目标账户 id；缺省时自动跟随全局切换栏选中的账户。 */
  accountId?: string
}>()

const panel = usePanelStore()
const limits = useRiskLimitsStore()
const { riskDoc, riskErr, riskBusy } = storeToRefs(limits)
const riskSaving = ref(false)
const advancedOpen = ref(false)
const effectiveAccountId = computed<string | undefined>(() => props.accountId || panel.activeAccount || undefined)

/** 本卡片是「生效风控」一张表单：由底部唯一保存按钮一次性提交。 */
defineEmits<{
  (e: 'save-all'): void
  (e: 'reset-defaults'): void
}>()

defineExpose({
  buildPatch,
  buildExitPatch,
  buildResetSystemicPatch,
  currentSizePct,
  loadRisk,
  riskSaving,
})

async function loadRisk(): Promise<void> {
  const doc = await limits.load(effectiveAccountId.value)
  if (doc && !doc.error) syncBuffers(doc)
}

watch(effectiveAccountId, () => {
  void loadRisk()
})

function boundArmed(b: RiskBound): boolean {
  return Number(b.value) > 0
}
function boundText(b: RiskBound): string {
  return boundArmed(b) ? b.value : '0'
}

interface RiskRowDef {
  field: string
  label: string
  unit: string
  int: boolean
  max?: number
  hint?: string
  bound: () => RiskBound | undefined
}

const ROW_DEFS: RiskRowDef[] = [
  { field: 'maxSingleLossUsd', label: '单笔最大亏损', unit: 'USD', int: false, hint: '0 = 关闭', bound: () => riskDoc.value?.account.limits.maxSingleLossUsd },
  { field: 'maxDailyDrawdownUsd', label: '当日最大亏损', unit: 'USD', int: false, hint: '0 = 关闭', bound: () => riskDoc.value?.account.limits.maxDailyDrawdownUsd },
  { field: 'maxPositionSize', label: '单仓上限', unit: '股', int: true, hint: '0 = 关闭', bound: () => riskDoc.value?.account.limits.maxPositionSize },
  { field: 'maxConsecutiveLosses', label: '连亏次数', unit: '次', int: true, bound: () => riskDoc.value?.account.limits.maxConsecutiveLosses },
  { field: 'cooldownMinutes', label: '冷静期', unit: '分钟', int: true, bound: () => riskDoc.value?.account.limits.cooldownMinutes },
  { field: 'maxOrderNotionalUsd', label: '单笔最大金额', unit: 'USD', int: false, bound: () => riskDoc.value?.account.limits.maxOrderNotionalUsd },
  {
    field: 'sizePct',
    label: '下注比例',
    unit: '%',
    int: false,
    max: 100,
    bound: () => riskDoc.value?.sizePct !== undefined
      ? { value: String(riskDoc.value.sizePct), source: Number(riskDoc.value.sizePct) > 0 ? 'flag' : 'default' }
      : undefined,
  },
  {
    field: 'maxPositions',
    label: '总并发持仓上限',
    unit: '笔',
    int: true,
    bound: () => riskDoc.value?.maxPositions !== undefined
      ? { value: String(riskDoc.value.maxPositions), source: riskDoc.value.maxPositions > 0 ? 'flag' : 'default' }
      : undefined,
  },
  {
    field: 'minShares',
    label: '单笔最小份额',
    unit: '股',
    int: false,
    hint: '0 = 仅按场地门槛',
    bound: () => riskDoc.value?.minShares !== undefined
      ? { value: String(riskDoc.value.minShares), source: Number(riskDoc.value.minShares) > 0 ? 'flag' : 'default' }
      : undefined,
  },
  {
    field: 'maxShares',
    label: '单笔最大份额',
    unit: '股',
    int: false,
    hint: '0 = 不限（仅受金额上限与余额约束）',
    bound: () => riskDoc.value?.maxShares !== undefined
      ? { value: String(riskDoc.value.maxShares), source: Number(riskDoc.value.maxShares) > 0 ? 'flag' : 'default' }
      : undefined,
  },
  {
    field: 'startupWarmupSec',
    label: '冷启动预热时长',
    unit: '秒',
    int: true,
    max: 600,
    hint: '0 = 关闭',
    bound: () => riskDoc.value?.coldStart !== undefined
      ? { value: String(riskDoc.value.coldStart.warmupSec), source: riskDoc.value.coldStart.warmupSec > 0 ? 'flag' : 'default' }
      : undefined,
  },
]

const ADVANCED_LIMIT_FIELDS = ['maxSingleLossUsd', 'maxPositionSize', 'minShares', 'maxShares'] as const

const editBufs = ref<Record<string, string>>({})

function syncBuffers(d: RiskLimitsDoc): void {
  const next: Record<string, string> = {}
  // issue 278: 读不到限额时留空而非填 '0'（0 在风控语义中代表关闭该限额）。
  for (const r of ROW_DEFS) next[r.field] = r.bound()?.value ?? ''
  syncExitBuffers(d.exit, next)
  editBufs.value = next
}

function setEditBuf(key: string, value: string): void {
  editBufs.value[key] = value
}

function currentSizePct(): number | null {
  return finiteNumber((editBufs.value['sizePct'] ?? '').trim())
}

/** 实时单笔预算预览：按当前展示账户可用余额 × 下注比例，叠加最小/最大金额范围。 */
const liveBudgetPreview = computed<string>(() => {
  const pct = currentSizePct()
  if (pct === null || pct <= 0) return '0 = 关闭比例下单（走固定预算）'
  const bal = finiteNumber(panel.activeAccountRow?.available ?? panel.activeAccountRow?.balance)
  if (bal === null || bal <= 0) return `占可用余额 ${pct}%`
  let est = (bal * pct) / 100
  const minUsd = finiteNumber(props.minBudgetUsd)
  const maxUsd = finiteNumber(editBufs.value['maxOrderNotionalUsd'])
  if (minUsd !== null && minUsd > 0 && est < minUsd) est = minUsd
  if (maxUsd !== null && maxUsd > 0 && est > maxUsd) est = maxUsd
  return `≈ $${est.toFixed(2)} / 单（余额 $${bal.toFixed(2)}）`
})

/** 只发改动过的字段；空串 = 保持不变。maxShares 允许 0（不限）。 */
function buildPatch(): Record<string, string | number> | string {
  const patch: Record<string, string | number> = {}
  for (const r of ROW_DEFS) {
    const raw = (editBufs.value[r.field] ?? '').trim()
    if (raw === '') continue
    const cur = r.bound()?.value ?? '0'
    if (raw === cur) continue
    const n = Number(raw)
    if (!Number.isFinite(n) || n < 0) return `${r.label}：必须是 ≥ 0 的数字（0 = 关闭/不限）`
    if (r.max !== undefined && n > r.max) return `${r.label}：不能超过 ${r.max}`
    if (r.int && !Number.isInteger(n)) return `${r.label}：必须是整数`
    patch[r.field] = (r.field === 'maxPositions' || r.field === 'startupWarmupSec') ? n : raw
  }
  return patch
}

/** 收集需要清回出厂默认（0 = 关闭）的已生效账户系统限额。 */
function buildResetSystemicPatch(): Record<string, string> {
  const patch: Record<string, string> = {}
  const systemicFields = new Set([
    'maxSingleLossUsd',
    'maxDailyDrawdownUsd',
    'maxPositionSize',
    'maxConsecutiveLosses',
    'cooldownMinutes',
    'maxOrderNotionalUsd',
  ])
  for (const r of ROW_DEFS) {
    if (!systemicFields.has(r.field)) continue
    const b = r.bound()
    if (b && boundArmed(b)) patch[r.field] = '0'
  }
  return patch
}

function exitPctText(v: unknown): string {
  const n = finiteNumber(v)
  return n === null ? '—' : `${n}%`
}

function exitPriceText(v: unknown): string {
  const n = finiteNumber(v)
  if (n === null) return '不支持'
  return n <= 0 ? '关闭' : `$${n}`
}

const ceilingTpSupported = computed(() => riskDoc.value?.exit.ceilingTpPrice !== undefined)
const floorStopSupported = computed(() => riskDoc.value?.exit.floorStopPrice !== undefined)
const holderBreakevenSupported = computed(() => riskDoc.value?.exit.holderBreakevenTriggerPct !== undefined)
const coldStartSupported = computed(() => riskDoc.value?.coldStart !== undefined)
const coldStartStatus = computed(() => {
  const cs = riskDoc.value?.coldStart
  if (!cs) return { text: '内核不支持', variant: 'default' as const }
  if (cs.warmupSec <= 0) return { text: '已关闭', variant: 'default' as const }
  if (cs.cooldownRemainingSec > 0) return { text: `早亏冷静 ${cs.cooldownRemainingSec}s`, variant: 'down' as const }
  if (cs.inWarmup) return { text: `预热中 ${cs.warmupRemainingSec}s`, variant: 'gold' as const }
  if (cs.inProbe) return { text: `探针 ${cs.closedTrades}/${cs.probeTradesTarget}`, variant: 'gold' as const }
  return { text: '已就绪', variant: 'up' as const }
})

function trailingOn(): boolean {
  return (editBufs.value['trailingEnabled'] ?? 'false') === 'true'
}
function setTrailing(on: boolean): void {
  editBufs.value['trailingEnabled'] = String(on)
}
const trailingSupported = computed(() => riskDoc.value?.exit.trailingEnabled !== undefined)

function makerFirstOn(): boolean {
  return (editBufs.value['strategyExitMakerFirst'] ?? 'false') === 'true'
}
function setMakerFirst(on: boolean): void {
  editBufs.value['strategyExitMakerFirst'] = String(on)
}
const makerFirstSupported = computed(() => riskDoc.value?.exit.strategyExitMakerFirst !== undefined)

const hedgeExitSupported = computed(() => riskDoc.value?.exit.hedgeExitEnabled !== undefined)
const hedgeExitEnabled = computed(() => riskDoc.value?.exit.hedgeExitEnabled === true)
const hedgeExitBusy = ref(false)

async function toggleHedgeExit(): Promise<void> {
  if (!hedgeExitSupported.value || hedgeExitBusy.value || riskSaving.value || riskBusy.value) return
  const next = !hedgeExitEnabled.value
  hedgeExitBusy.value = true
  riskErr.value = null
  try {
    const res = await api.riskSetExit({
      accountId: effectiveAccountId.value,
      hedgeExitEnabled: next,
      reason: 'webui 顶部按钮：用对冲来止损',
    })
    if (res.error) throw new Error(res.error)
    editBufs.value['hedgeExitEnabled'] = String(next)
    await loadRisk()
  } catch (e) {
    riskErr.value = e instanceof Error ? e.message : String(e)
  } finally {
    hedgeExitBusy.value = false
  }
}

function buildExitPatch(): Record<string, string | number | boolean> | string {
  const e = riskDoc.value?.exit
  if (!e) return '读不到退出纪律当前值'
  const patch = buildExitPatchFromBuffers(e, editBufs.value)
  if (typeof patch === 'string') return patch
  if (e.trailingEnabled !== undefined) {
    const tr = (editBufs.value['trailingEnabled'] ?? 'false') === 'true'
    if (tr !== e.trailingEnabled) patch.trailingEnabled = tr
  }
  return patch
}

const riskRows = computed(() => ROW_DEFS.map((r) => ({ ...r, bound: r.bound() })))
const advancedLimitRows = computed(() =>
  riskRows.value.filter((r) => (ADVANCED_LIMIT_FIELDS as readonly string[]).includes(r.field)),
)
const armedCount = computed(() => riskRows.value.filter((r) => r.bound && boundArmed(r.bound)).length)

const riskBadge = computed(() => {
  if (!riskDoc.value) return { text: '不可用', variant: 'default' as const }
  return armedCount.value > 0
    ? { text: `已生效 ${armedCount.value} 项`, variant: 'gold' as const }
    : { text: '出厂默认', variant: 'up' as const }
})

onMounted(() => void loadRisk())
</script>

<template>
  <Card>
    <CardHeader label="生效风控">
      <template #title>
        <ShieldCheck class="size-4 text-faint-fg" />
      </template>
      <template #action>
        <Badge :variant="riskBadge.variant" dot>{{ riskBadge.text }}</Badge>
      </template>
    </CardHeader>

    <p class="text-[11.5px] leading-snug text-muted-fg">
      只保留 3 组核心风控（每单下多少 / 最多开几单 / 亏了怎么停），修改后点底部「保存」立即生效并持久化。
    </p>

    <AlertBanner v-if="!riskDoc && !riskErr" class="mt-3" tone="info">正在读取风控读数…</AlertBanner>
    <AlertBanner v-else-if="!riskDoc" class="mt-3" tone="warn">
      读不到风控读数（{{ riskErr ?? '内核离线或版本过旧' }}）。
    </AlertBanner>

    <template v-else>
      <!-- 顶部快捷开关：用对冲来止损（智能合成对冲离场） -->
      <div
        class="mt-3 flex flex-wrap items-center justify-between gap-2.5 rounded-lg border px-3 py-2.5 transition-colors"
        :class="hedgeExitEnabled
          ? 'border-up/40 bg-up/10'
          : 'border-line bg-panel-2/40'"
        data-hedge-exit-bar
      >
        <div class="min-w-0 flex-1">
          <div class="flex items-center gap-2">
            <Shield class="size-3.5 shrink-0" :class="hedgeExitEnabled ? 'text-up' : 'text-faint-fg'" />
            <span class="text-[12.5px] font-semibold text-fg">用对冲来止损</span>
            <Badge :variant="hedgeExitEnabled ? 'up' : 'default'" dot>
              {{ hedgeExitSupported ? (hedgeExitEnabled ? '已开启' : '未开启') : '内核不支持' }}
            </Badge>
          </div>
          <p class="mt-0.5 text-[11px] leading-snug text-muted-fg">
            盈利单自动预挂 0% 手续费对手腿 Maker 保险单锁定目标止盈；止损或移动止盈触发时，实时对比直接卖出与买对手腿锁 $1 结算，暴跌买盘空心或净回收更高时自动买对手腿对冲逃生。
          </p>
        </div>
        <Button
          :variant="hedgeExitEnabled ? 'up' : 'outline'"
          size="sm"
          :disabled="!hedgeExitSupported || hedgeExitBusy || riskSaving || riskBusy"
          data-hedge-exit-toggle
          @click="toggleHedgeExit"
        >
          <Shield class="size-3.5" />
          {{ hedgeExitBusy ? '切换中…' : (hedgeExitEnabled ? '用对冲来止损：已开' : '用对冲来止损') }}
        </Button>
      </div>

      <!-- 1. 每单下多少（2 项） -->
      <div class="mt-3" data-risk-group="sizing">
        <div class="label-micro">每单下多少</div>
        <div class="mt-1.5 space-y-2">
          <div class="flex flex-wrap items-center justify-between gap-2 py-1 text-[12px]">
            <div>
              <span class="text-fg">下注比例</span>
              <span class="ml-2 num text-[11px] text-primary">{{ liveBudgetPreview }}</span>
            </div>
            <span class="flex items-center gap-1.5">
              <Input
                v-model="editBufs['sizePct']"
                class="num h-7 w-24 text-right text-[12px]"
                type="text"
                min="0"
                max="100"
                step="any"
                placeholder="如 2"
                aria-label="下注比例"
              />
              <span class="w-8 text-[11px] text-faint-fg">%</span>
            </span>
          </div>

          <div class="flex flex-wrap items-center justify-between gap-2 border-t border-line py-1.5 text-[12px]">
            <div>
              <span class="text-fg">单笔金额范围</span>
              <span class="ml-1.5 text-[10.5px] text-faint-fg">最小 ~ 最大（最大 0 = 不限）</span>
            </div>
            <span class="flex items-center gap-1.5">
              <slot name="sizing-min" />
              <span class="text-[11px] text-faint-fg">~</span>
              <Input
                v-model="editBufs['maxOrderNotionalUsd']"
                class="num h-7 w-24 text-right text-[12px]"
                type="text"
                min="0"
                step="any"
                placeholder="最大 USD"
                aria-label="单笔最大金额"
              />
              <span class="w-8 text-[11px] text-faint-fg">USD</span>
            </span>
          </div>
        </div>
      </div>

      <!-- 2. 最多开几单（2 项） -->
      <div class="mt-3 border-t border-line pt-3" data-risk-group="positions">
        <div class="label-micro">最多开几单</div>
        <div class="mt-1.5 space-y-1.5">
          <div class="flex items-center justify-between gap-3 py-1 text-[12px]">
            <div>
              <span class="text-fg">总并发持仓上限</span>
              <span class="ml-1.5 text-[10.5px] text-faint-fg">0 = 不限</span>
            </div>
            <span class="flex items-center gap-1.5">
              <Input
                v-model="editBufs['maxPositions']"
                class="num h-7 w-24 text-right text-[12px]"
                type="number"
                min="0"
                step="1"
                placeholder="0"
                aria-label="总并发持仓上限"
              />
              <span class="w-8 text-[11px] text-faint-fg">笔</span>
            </span>
          </div>

          <div class="flex items-center justify-between gap-3 border-t border-line py-1.5 text-[12px]">
            <div>
              <span class="text-fg">单币种持仓上限</span>
              <span class="ml-1.5 text-[10.5px] text-faint-fg">同一标的最多同时持有</span>
            </div>
            <span class="flex items-center gap-1.5">
              <slot name="positions-per-asset" />
              <span class="w-8 text-[11px] text-faint-fg">笔</span>
            </span>
          </div>
        </div>
      </div>

      <!-- 3. 亏了怎么停（4 项） -->
      <div class="mt-3 border-t border-line pt-3" data-risk-group="protection">
        <div class="label-micro">亏了怎么停</div>
        <div class="mt-1.5 space-y-1.5">
          <div class="flex items-center justify-between gap-3 py-1 text-[12px]">
            <div>
              <span class="text-fg">当日最大亏损</span>
              <span class="ml-1.5 text-[10.5px] text-faint-fg">达到后当日停止新开仓，0 = 关闭</span>
            </div>
            <span class="flex items-center gap-1.5">
              <Input
                v-model="editBufs['maxDailyDrawdownUsd']"
                class="num h-7 w-24 text-right text-[12px]"
                type="text"
                min="0"
                step="any"
                placeholder="0"
                aria-label="当日最大亏损"
              />
              <span class="w-8 text-[11px] text-faint-fg">USD</span>
            </span>
          </div>

          <div class="flex flex-wrap items-center justify-between gap-2 border-t border-line py-1.5 text-[12px]">
            <div>
              <span class="text-fg">连亏保护</span>
              <span class="ml-1.5 text-[10.5px] text-faint-fg">0 = 关闭（重启后生效）</span>
            </div>
            <span class="flex items-center gap-1.5">
              <span class="text-[11px] text-faint-fg">连亏</span>
              <Input
                v-model="editBufs['maxConsecutiveLosses']"
                class="num h-7 w-16 text-right text-[12px]"
                type="number"
                min="0"
                step="1"
                placeholder="0"
                aria-label="连亏次数"
              />
              <span class="text-[11px] text-faint-fg">次暂停</span>
              <Input
                v-model="editBufs['cooldownMinutes']"
                class="num h-7 w-16 text-right text-[12px]"
                type="number"
                min="0"
                step="1"
                placeholder="0"
                aria-label="冷静期"
              />
              <span class="text-[11px] text-faint-fg">分钟</span>
            </span>
          </div>

          <div class="flex flex-wrap items-center justify-between gap-2 border-t border-line py-1.5 text-[12px]" data-cold-start-row>
            <div class="min-w-0 flex-1">
              <div class="flex items-center gap-1.5">
                <span class="text-fg">冷启动保护</span>
                <Badge :variant="coldStartStatus.variant" dot>{{ coldStartStatus.text }}</Badge>
              </div>
              <p class="mt-0.5 text-[10.5px] leading-snug text-faint-fg">
                开机跳过当前半轮，前 2 笔（或首胜前）仅稳健策略半仓探针，前 15 分钟亏损暂停 1 轮（0 = 关闭）
              </p>
            </div>
            <span class="flex items-center gap-1.5">
              <span class="text-[11px] text-faint-fg">预热</span>
              <Input
                v-model="editBufs['startupWarmupSec']"
                class="num h-7 w-20 text-right text-[12px]"
                type="number"
                min="0"
                max="600"
                step="1"
                :disabled="!coldStartSupported"
                placeholder="60"
                aria-label="冷启动预热时长"
              />
              <span class="w-8 text-[11px] text-faint-fg">秒</span>
            </span>
          </div>

          <div class="flex items-center justify-between gap-3 border-t border-line py-1.5 text-[12px]">
            <div>
              <span class="text-fg">止损</span>
              <span class="ml-1.5 text-[10.5px] text-faint-fg">当前 {{ exitPctText(riskDoc.exit.stopLossPct) }}</span>
            </div>
            <span class="flex items-center gap-1.5">
              <Input
                v-model="editBufs['stopLossPct']"
                class="num h-7 w-24 text-right text-[12px]"
                type="text"
                min="0"
                step="any"
                aria-label="止损"
              />
              <span class="w-8 text-[11px] text-faint-fg">%</span>
            </span>
          </div>

          <div class="flex items-center justify-between gap-3 border-t border-line py-1.5 text-[12px]">
            <div>
              <span class="text-fg">止盈</span>
              <span class="ml-1.5 text-[10.5px] text-faint-fg">当前 {{ exitPctText(riskDoc.exit.takeProfitPct) }}</span>
            </div>
            <span class="flex items-center gap-1.5">
              <Input
                v-model="editBufs['takeProfitPct']"
                class="num h-7 w-24 text-right text-[12px]"
                type="text"
                min="0"
                step="any"
                aria-label="止盈"
              />
              <span class="w-8 text-[11px] text-faint-fg">%</span>
            </span>
          </div>

          <div class="flex items-center justify-between gap-3 border-t border-line py-1.5 text-[12px]">
            <div>
              <span class="text-fg">天花板止盈价</span>
              <span class="ml-1.5 text-[10.5px] text-faint-fg">当前 {{ exitPriceText(riskDoc.exit.ceilingTpPrice) }}（0 = 关闭）</span>
            </div>
            <span class="flex items-center gap-1.5">
              <Input
                v-model="editBufs['ceilingTpPrice']"
                class="num h-7 w-24 text-right text-[12px]"
                type="text"
                min="0"
                max="1"
                step="any"
                :disabled="!ceilingTpSupported"
                placeholder="0.98"
                aria-label="天花板止盈价"
              />
              <span class="w-8 text-[11px] text-faint-fg">USD</span>
            </span>
          </div>

          <div class="flex items-center justify-between gap-3 border-t border-line py-1.5 text-[12px]">
            <div>
              <span class="text-fg">地板止损价</span>
              <span class="ml-1.5 text-[10.5px] text-faint-fg">当前 {{ exitPriceText(riskDoc.exit.floorStopPrice) }}（0 = 关闭）</span>
            </div>
            <span class="flex items-center gap-1.5">
              <Input
                v-model="editBufs['floorStopPrice']"
                class="num h-7 w-24 text-right text-[12px]"
                type="text"
                min="0"
                max="1"
                step="any"
                :disabled="!floorStopSupported"
                placeholder="0.15"
                aria-label="地板止损价"
              />
              <span class="w-8 text-[11px] text-faint-fg">USD</span>
            </span>
          </div>

          <div class="flex items-center justify-between gap-3 border-t border-line py-1.5 text-[12px]">
            <div>
              <span class="text-fg">持仓保本触发浮盈</span>
              <span class="ml-1.5 text-[10.5px] text-faint-fg">当前 {{ exitPctText(riskDoc.exit.holderBreakevenTriggerPct) }}（0 = 关闭，二段锁利：达阈值锁 +5%，+50% 锁 +20%）</span>
            </div>
            <span class="flex items-center gap-1.5">
              <Input
                v-model="editBufs['holderBreakevenTriggerPct']"
                class="num h-7 w-24 text-right text-[12px]"
                type="text"
                min="0"
                step="any"
                :disabled="!holderBreakevenSupported"
                placeholder="30"
                aria-label="持仓保本触发浮盈"
              />
              <span class="w-8 text-[11px] text-faint-fg">%</span>
            </span>
          </div>
        </div>
      </div>

      <!-- 默认折叠：高级设置抽屉 -->
      <div class="mt-3 border-t border-line pt-3" data-risk-drawer="advanced">
        <button
          type="button"
          class="flex w-full items-center justify-between rounded-md px-1 py-1 text-left text-[12px] font-medium text-muted-fg hover:text-fg"
          :aria-expanded="advancedOpen"
          @click="advancedOpen = !advancedOpen"
        >
          <span class="flex items-center gap-1.5">
            <ChevronRight
              class="size-3.5 transition-transform"
              :class="advancedOpen ? 'rotate-90' : ''"
            />
            高级设置（份额上下限 / 单仓限额 / 强平与策略出场 / 执行规则）
          </span>
          <span class="text-[10.5px] text-faint-fg">{{ advancedOpen ? '收起' : '展开' }}</span>
        </button>

        <div v-show="advancedOpen" class="mt-2 space-y-2 rounded-lg border border-line bg-panel-2/30 p-3">
          <div class="label-micro">份额与单仓微调</div>
          <div>
            <div
              v-for="(row, i) in advancedLimitRows"
              :key="row.field"
              class="flex items-center justify-between gap-3 py-1.5 text-[12px]"
              :class="i === 0 ? '' : 'border-t border-line'"
            >
              <span class="text-faint-fg">
                {{ row.label }}
                <span v-if="row.hint" class="ml-1 text-[10.5px] text-faint-fg">{{ row.hint }}</span>
              </span>
              <span class="flex items-center gap-1.5">
                <Input
                  v-model="editBufs[row.field]"
                  class="num h-7 w-24 text-right text-[12px]"
                  :type="row.int ? 'number' : 'text'"
                  :min="0"
                  :step="row.int ? 1 : 'any'"
                  :placeholder="row.bound ? boundText(row.bound) : ''"
                  :aria-label="row.label"
                />
                <span class="w-8 text-[10.5px] text-faint-fg">{{ row.unit }}</span>
              </span>
            </div>
          </div>

          <slot name="advanced-policy" />

          <div class="border-t border-line pt-2">
            <div class="label-micro">核心退出开关</div>
            <div class="mt-1 space-y-1">
              <div class="flex items-center justify-between gap-3 py-1 text-[12px]">
                <span class="text-faint-fg">到期前强平<span class="ml-1 text-[10.5px]">0 = 关闭</span></span>
                <span class="flex items-center gap-1.5">
                  <Input
                    v-model="editBufs['forceExitSec']"
                    class="num h-7 w-24 text-right text-[12px]"
                    type="number"
                    min="0"
                    step="1"
                    aria-label="强平"
                  />
                  <span class="w-8 text-[10.5px] text-faint-fg">秒</span>
                </span>
              </div>
              <div class="flex items-center justify-between gap-3 border-t border-line py-1.5 text-[12px]">
                <span class="text-faint-fg">移动止盈<span class="ml-1 text-[10.5px]">浮盈回吐即锁利离场</span></span>
                <span class="flex items-center gap-2">
                  <Switch
                    :model-value="trailingOn()"
                    :disabled="!trailingSupported"
                    aria-label="移动止盈"
                    @update:model-value="setTrailing"
                  />
                  <span class="w-8 text-[10.5px] text-faint-fg">{{ trailingSupported ? (trailingOn() ? '开' : '关') : '不支持' }}</span>
                </span>
              </div>
              <div class="flex items-center justify-between gap-3 border-t border-line py-1.5 text-[12px]">
                <span class="text-faint-fg">策略出场 maker-first<span class="ml-1 text-[10.5px]">止盈优先挂单，止损不转挂单</span></span>
                <span class="flex items-center gap-2">
                  <Switch
                    :model-value="makerFirstOn()"
                    :disabled="!makerFirstSupported"
                    aria-label="策略出场 maker-first"
                    @update:model-value="setMakerFirst"
                  />
                  <span class="w-8 text-[10.5px] text-faint-fg">{{ makerFirstSupported ? (makerFirstOn() ? '开' : '关') : '不支持' }}</span>
                </span>
              </div>
            </div>
          </div>

          <SettingsExitConfigFields
            :exit="riskDoc.exit"
            :bufs="editBufs"
            @update:field="setEditBuf"
          />

          <!-- 执行策略规则：保留在卡内，共用底部唯一保存按钮。 -->
          <slot name="rules" />
        </div>
      </div>

      <div class="mt-3 flex flex-wrap items-center gap-2">
        <Button
          size="sm"
          :disabled="riskSaving || riskBusy"
          title="把本卡全部风控参数与执行规则一次性提交给内核"
          @click="$emit('save-all')"
        >
          <Save class="size-3.5" />{{ riskSaving ? '保存中…' : '保存' }}
        </Button>
        <Button
          variant="outline"
          size="sm"
          :disabled="riskSaving || riskBusy"
          title="将当前账户的退出风控参数与系统限额一键还原为出厂推荐默认值并持久化"
          @click="$emit('reset-defaults')"
        >
          <RotateCcw class="size-3.5" />还原默认
        </Button>
        <Button
          variant="outline"
          size="sm"
          :disabled="riskBusy"
          title="重新读取内核的风控读数（放弃未保存的编辑）"
          @click="loadRisk"
        >
          <RefreshCw class="size-3.5" />刷新
        </Button>
      </div>
      <p v-if="riskErr" class="mt-2 text-[11px] leading-snug text-down">{{ riskErr }}</p>
    </template>
  </Card>
</template>
