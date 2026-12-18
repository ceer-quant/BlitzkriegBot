<script setup lang="ts">
/**
 * 策略页卡片：策略墓地 / 黑名单管理（`strategy.graveyard.status` / `strategy.graveyard.set`）。
 *
 * 职责边界：
 * - 允许用户开启或关闭整个策略墓地机制；关闭后不再自动淘汰策略，黑名单拦截也一并暂停。
 * - 将策略墓地作为可管理的黑名单呈现：支持查看拉黑/淘汰记录与原因、手动将已安装策略加入黑名单、
 *   一键移出恢复单个策略或清空全部黑名单与 48h 观察计时。
 */
import { computed, onMounted, ref, shallowRef, watch } from 'vue'
import { Ban, ChevronDown, ChevronUp, RotateCcw, ShieldOff, Trash2 } from 'lucide-vue-next'
import { api } from '@/api/client'
import type { StrategyGraveyardStatusDoc } from '@/api/strategy'
import { usePanelStore } from '@/stores/panel'
import { signedMoney } from '@/lib/format'
import Card from '@/components/ui/card/Card.vue'
import Badge from '@/components/ui/badge/Badge.vue'
import Button from '@/components/ui/button/Button.vue'
import Input from '@/components/ui/input/Input.vue'
import Select, { type SelectOption } from '@/components/ui/select/Select.vue'
import Switch from '@/components/ui/switch/Switch.vue'

const emit = defineEmits<{
  updated: []
}>()

const store = usePanelStore()

const status = ref<StrategyGraveyardStatusDoc | null>(null)
const loading = shallowRef(false)
const saving = shallowRef(false)
const expanded = shallowRef(false)
const autoExpandedOnce = shallowRef(false)
const selectedStrategy = shallowRef('')
const manualReason = shallowRef('')
const loadError = shallowRef<string | null>(null)
const actionError = shallowRef<string | null>(null)
let lastFetchMs = 0
let requestSeq = 0
let activeRefreshSeq = 0

function formatTimestamp(ms: number): string {
  if (!Number.isFinite(ms) || ms <= 0) return '—'
  const d = new Date(ms)
  const pad = (n: number) => String(n).padStart(2, '0')
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`
}

async function refresh(force = false): Promise<void> {
  const now = Date.now()
  if (loading.value || saving.value || (!force && now - lastFetchMs < 5000)) return
  const seq = ++requestSeq
  activeRefreshSeq = seq
  loading.value = true
  lastFetchMs = now
  try {
    const res = await api.strategyGraveyard()
    if (seq !== requestSeq) return
    if (res.error) {
      loadError.value = String(res.error)
      return
    }
    status.value = res
    loadError.value = null
    if (!autoExpandedOnce.value && (res.entries.length > 0 || res.degraded.length > 0)) {
      expanded.value = true
      autoExpandedOnce.value = true
    }
  } catch (e) {
    if (seq !== requestSeq) return
    loadError.value = e instanceof Error ? e.message : String(e)
  } finally {
    if (seq === activeRefreshSeq) {
      loading.value = false
    }
  }
}

async function applyMutation(
  params: Parameters<typeof api.setStrategyGraveyard>[0],
): Promise<boolean> {
  const seq = ++requestSeq
  saving.value = true
  actionError.value = null
  try {
    const res = await api.setStrategyGraveyard(params)
    if (res.error) {
      throw new Error(String(res.error))
    }
    if (seq === requestSeq) {
      status.value = res
      loadError.value = null
      lastFetchMs = Date.now()
    }
    await store.refresh()
    emit('updated')
    return true
  } catch (e) {
    actionError.value = e instanceof Error ? e.message : String(e)
    return false
  } finally {
    saving.value = false
  }
}

async function toggleEnabled(next: boolean): Promise<void> {
  await applyMutation({ enabled: next })
}

async function addToBlacklist(): Promise<void> {
  const target = selectedStrategy.value.trim()
  if (!target) return
  const reason = manualReason.value.trim()
  const ok = await applyMutation({
    action: 'add',
    strategy: target,
    ...(reason ? { reason } : {}),
  })
  if (ok) {
    selectedStrategy.value = ''
    manualReason.value = ''
    expanded.value = true
  }
}

async function reviveStrategy(strategy: string): Promise<void> {
  await applyMutation({ action: 'remove', strategy })
}

async function clearAll(): Promise<void> {
  await applyMutation({ action: 'clear' })
}

const versionMismatchHint = computed(() => {
  const err = loadError.value ?? ''
  if (!err) return null
  if (
    err.includes('Unexpected token') ||
    err.includes('-32601') ||
    err.toLowerCase().includes('unknown method')
  ) {
    return '当前运行的后端内核或网关尚未包含墓地管理接口，请重新编译并重启 blitzkrieg 后刷新页面。'
  }
  return null
})

const entries = computed(() => status.value?.entries ?? [])
const degraded = computed(() => status.value?.degraded ?? [])
const isEnabled = computed(() => status.value?.enabled ?? true)
const persistenceNotice = computed(() =>
  status.value && status.value.persisted === false
    ? '当前内核未挂载 SQLite Store，墓地黑名单变更仅保存在内存，重启后会丢失。'
    : null,
)

const entryRows = computed(() =>
  entries.value.map((item) => ({
    ...item,
    retiredAtLabel: formatTimestamp(item.retiredAtMs),
    pnlLabel: signedMoney(item.verifiedNetPnlUsd),
    pnlToneClass: Number(item.verifiedNetPnlUsd) >= 0 ? 'text-up' : 'text-down',
  })),
)

const degradedRows = computed(() =>
  degraded.value.map((row) => ({
    ...row,
    sinceLabel: formatTimestamp(row.degradedSinceMs),
  })),
)

const statusBadge = computed<{ label: string; variant: 'gold' | 'outline' | 'down' }>(() => {
  if (!status.value) {
    return { label: loadError.value ? '内核未同步' : '同步中…', variant: 'outline' }
  }
  if (!status.value.enabled) {
    return { label: '墓地机制已关闭', variant: 'outline' }
  }
  if (entries.value.length > 0) {
    return { label: `${entries.value.length} 个黑名单`, variant: 'down' }
  }
  if (degraded.value.length > 0) {
    return { label: `${degraded.value.length} 个观察中`, variant: 'gold' }
  }
  return { label: '已开启 · 黑名单为空', variant: 'outline' }
})

const switchLabel = computed(() => {
  if (!status.value) return loadError.value ? '未连接' : '同步中…'
  return status.value.enabled ? '墓地机制已开启' : '墓地机制已关闭'
})

const helperDescription = computed(() => {
  if (!isEnabled.value) {
    return '墓地机制已关闭：系统不会自动淘汰策略，下方黑名单的拦截也已暂停；重新开启后按名单恢复生效。'
  }
  return '类似策略黑名单：名单内的策略会被自动路由与新开仓拦截（已有持仓平仓与止损不受影响）。原生内置策略不会自动进入墓地，可随时在此手动拉黑或一键移出恢复。'
})

const blacklistSelectOptions = computed<SelectOption[]>(() => {
  const blocked = new Set(entries.value.map((e) => e.strategy))
  const names = new Set<string>([
    ...(status.value?.installedStrategies ?? []),
    ...store.strategyRows.map((r) => r.name),
  ])
  const candidates = Array.from(names)
    .filter((name) => Boolean(name) && !blocked.has(name))
    .sort((a, b) => a.localeCompare(b))
  return [
    {
      value: '',
      label: candidates.length ? '选择要加入黑名单的策略…' : '暂无可加入的策略',
      disabled: true,
    },
    ...candidates.map((name) => ({ value: name, label: name })),
  ]
})

const canSubmitBlacklist = computed(
  () => !saving.value && Boolean(status.value) && selectedStrategy.value.trim().length > 0,
)

const hasAnyRecords = computed(() => entries.value.length > 0 || degraded.value.length > 0)

onMounted(() => {
  void refresh(true)
})

watch(
  () => store.lastUpdated,
  () => {
    void refresh()
  },
)
</script>

<template>
  <Card class="mb-3.5" dense>
    <div class="flex flex-col gap-3 sm:flex-row sm:flex-wrap sm:items-center sm:justify-between">
      <div class="min-w-0 sm:flex-1">
        <div class="flex flex-wrap items-center gap-2">
          <Ban v-if="isEnabled" class="size-4 shrink-0 text-primary" />
          <ShieldOff v-else class="size-4 shrink-0 text-muted-fg" />
          <span class="text-[14px] font-semibold tracking-tight">策略墓地 / 黑名单</span>
          <Badge :variant="statusBadge.variant" :dot="Boolean(status) && isEnabled">
            {{ statusBadge.label }}
          </Badge>
        </div>
        <p class="mt-1 text-[12px] leading-relaxed text-muted-fg">
          {{ helperDescription }}
        </p>
      </div>

      <div class="flex shrink-0 flex-wrap items-center gap-2.5 sm:justify-end">
        <span class="text-[12px] text-muted-fg">{{ switchLabel }}</span>
        <Switch
          :model-value="isEnabled"
          :disabled="saving || !status"
          title="开启或关闭策略墓地机制；关闭后不自动淘汰策略，黑名单拦截同步暂停"
          @update:model-value="toggleEnabled"
        />
        <Button
          variant="outline"
          size="sm"
          :disabled="!status"
          @click="expanded = !expanded"
        >
          <ChevronUp v-if="expanded" class="size-3.5" />
          <ChevronDown v-else class="size-3.5" />
          {{ expanded ? '收起管理' : '管理黑名单' }}
        </Button>
      </div>
    </div>

    <div v-if="loadError" class="mt-2 text-[11px] text-down">
      {{ versionMismatchHint ?? `墓地状态拉取失败：${loadError}` }}
    </div>
    <div v-if="actionError" class="mt-2 text-[11px] text-down">
      操作失败：{{ actionError }}
    </div>
    <div v-if="persistenceNotice" class="mt-2 text-[11px] text-gold">
      {{ persistenceNotice }}
    </div>

    <div v-if="expanded && status" class="mt-3 space-y-3 border-t border-line pt-3">
      <!-- 手动加入黑名单与一键清空 -->
      <div class="flex flex-col gap-2 sm:flex-row sm:flex-wrap sm:items-center">
        <Select
          :model-value="selectedStrategy"
          :options="blacklistSelectOptions"
          size="sm"
          aria-label="选择要加入黑名单的策略"
          class="w-full min-w-0 sm:min-w-[210px] sm:flex-1 sm:max-w-[280px]"
          :disabled="saving"
          @update:model-value="selectedStrategy = $event"
        />
        <Input
          :model-value="manualReason"
          size="sm"
          placeholder="拉黑原因（可选，默认手动黑名单）"
          class="w-full min-w-0 sm:min-w-[180px] sm:flex-1 sm:max-w-[260px]"
          :disabled="saving"
          @update:model-value="manualReason = $event"
        />
        <Button
          variant="outline"
          size="sm"
          :disabled="!canSubmitBlacklist"
          @click="addToBlacklist"
        >
          <Ban class="size-3.5" />加入黑名单
        </Button>
        <Button
          v-if="hasAnyRecords"
          variant="ghost"
          size="sm"
          class="ml-auto text-muted-fg hover:text-down"
          :disabled="saving"
          title="移出所有黑名单策略并清空 48h 观察计时"
          @click="clearAll"
        >
          <Trash2 class="size-3.5" />清空全部
        </Button>
      </div>

      <!-- 黑名单列表 -->
      <div v-if="entryRows.length" class="space-y-1.5">
        <div
          v-for="item in entryRows"
          :key="item.strategy"
          class="flex flex-wrap items-center justify-between gap-2 rounded-md border border-line bg-panel-2/60 px-3 py-2 text-[12px]"
        >
          <div class="min-w-0 flex-1">
            <div class="flex flex-wrap items-center gap-2">
              <span class="font-mono font-medium text-fg">{{ item.strategy }}</span>
              <Badge :variant="item.manual ? 'outline' : 'down'">
                {{ item.manual ? '手动黑名单' : '自动淘汰' }}
              </Badge>
              <Badge v-if="!isEnabled" variant="outline">已暂停拦截</Badge>
              <span class="num text-[11px] text-faint-fg">
                {{ item.retiredAtLabel }}
              </span>
              <span
                v-if="item.verifiedTrades > 0"
                class="num text-[11px] text-muted-fg"
              >
                {{ item.verifiedTrades }} 笔 ·
                <span :class="item.pnlToneClass">
                  {{ item.pnlLabel }}
                </span>
              </span>
            </div>
            <div class="mt-0.5 truncate font-mono text-[11px] text-muted-fg" :title="item.reason">
              原因：{{ item.reason }}
            </div>
          </div>
          <Button
            variant="outline"
            size="sm"
            class="shrink-0"
            :disabled="saving"
            title="将该策略移出黑名单并恢复可路由/可启用状态"
            @click="reviveStrategy(item.strategy)"
          >
            <RotateCcw class="size-3.5" />移出恢复
          </Button>
        </div>
      </div>
      <div
        v-else
        class="rounded-md border border-dashed border-line/80 bg-panel-2/30 px-3 py-2.5 text-[12px] text-muted-fg"
      >
        当前黑名单为空，所有已安装策略均不受墓地限制。
      </div>

      <!-- 48h 负 EV 观察计时区 -->
      <div v-if="degradedRows.length" class="space-y-1.5">
        <div class="text-[11px] font-medium text-muted-fg">
          持续负收益观察中（满 48 小时将自动移入黑名单）
        </div>
        <div
          v-for="row in degradedRows"
          :key="row.strategy"
          class="flex flex-wrap items-center justify-between gap-2 rounded-md border border-line/70 bg-panel/50 px-3 py-1.5 text-[12px]"
        >
          <div class="flex flex-wrap items-center gap-2">
            <span class="font-mono text-fg">{{ row.strategy }}</span>
            <Badge variant="gold">已持续 {{ row.elapsedHours }}h</Badge>
            <span class="num text-[11px] text-faint-fg">
              起算 {{ row.sinceLabel }}
            </span>
          </div>
          <Button
            variant="ghost"
            size="sm"
            :disabled="saving"
            @click="reviveStrategy(row.strategy)"
          >
            <RotateCcw class="size-3.5" />重置计时
          </Button>
        </div>
      </div>
    </div>
  </Card>
</template>
