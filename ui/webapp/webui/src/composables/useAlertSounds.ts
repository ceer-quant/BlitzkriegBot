/**
 * 提示音 — 双腿对冲感知 + 唯一 ID 集合差分。
 *
 * 声音合成在 ./alertSounds（Web Audio，单上下文 + gain + compressor）；
 * 决策状态机在 @/lib/alert-sound-engine（与历史订单/盈亏曲线共用 collapsePairTrades）：
 *
 *   盈利 (profit) / 亏损 (dang) / 保本 (flat) ——
 *     - 普通单腿平仓：立即按净盈亏播报 1 声；
 *     - 双腿对冲平仓（merge / 同 conditionId 的 UP+DOWN settlement）：
 *       合并计算双腿总净盈亏后只播报 1 声，避免一腿赢+一腿亏同时乱响；
 *       跨帧到达时自动暂存首腿等待配对，超时（2.5s 且无反向持仓）兜底播报；
 *     - 保本单（netPnlUsd === 0）播报中性平保音（flat），不再误报亏损。
 *   新开仓 (order) —— 新增唯一持仓 ID；
 *   熔断 (wuwu) / 风控恢复 (ding) —— 内核冻结状态或账户级日亏/门禁状态翻转。
 *
 * 动态分包加载状态机与音频模块，避免把双腿合并工具拖入主入口 chunk。
 */
import { onScopeDispose, watch, type ComputedRef } from 'vue'
import type { Snapshot, TradeRow } from '@/api/client'
import { filterByAccount, filterByVenue } from '@/lib/account-filter'
import type { AlertSoundEngine, SoundCue } from '@/lib/alert-sound-engine'

interface LoadedSoundRuntime {
  engine: AlertSoundEngine
  playCues: (cues: readonly SoundCue[]) => void
}

/**
 * @param snap             the live snapshot (the shell's store mirror)
 * @param tradeRows        the deduped closed-trade rows, read at callback time
 * @param activeScope      optional reactive active accountId; filters trade/position
 *                         cues to the viewed account and re-primes silently on switch
 * @param activeVenueScope optional reactive active account venue
 */
export function useAlertSounds(
  snap: ComputedRef<Snapshot | null>,
  tradeRows: () => TradeRow[],
  activeScope?: () => string | null | undefined,
  activeVenueScope?: () => string | null | undefined,
): void {
  let runtime: LoadedSoundRuntime | null = null
  let disposed = false
  let flushTimer: ReturnType<typeof setTimeout> | null = null

  const clearFlushTimer = () => {
    if (flushTimer !== null) {
      clearTimeout(flushTimer)
      flushTimer = null
    }
  }

  const scheduleFlush = (delayMs: number | null) => {
    clearFlushTimer()
    if (delayMs === null || typeof window === 'undefined' || !runtime || disposed) return
    flushTimer = setTimeout(() => {
      flushTimer = null
      if (!runtime || disposed) return
      const out = runtime.engine.flushPending(Date.now())
      if (out.cues.length > 0) runtime.playCues(out.cues)
      scheduleFlush(out.nextFlushInMs)
    }, Math.max(0, delayMs))
  }

  const processSnapshot = (s: Snapshot | null) => {
    if (!s || s.connected === false || !runtime || disposed) return

    const activeAcct = activeScope ? (activeScope() ?? null) : null
    const activeVenue = activeVenueScope ? (activeVenueScope() ?? '') : ''
    const rows = filterByVenue(filterByAccount(tradeRows(), activeAcct).rows, activeVenue).rows
    const positions = filterByVenue(filterByAccount(s.positions ?? [], activeAcct).rows, activeVenue).rows
    const scopeKey = `${s.mode ?? ''}::${activeAcct ?? ''}::${activeVenue}`

    const dailyTripped = new Set<string>()
    for (const row of s.stats?.dailyLoss?.accounts ?? []) {
      if (row?.account && row.tripped === true) dailyTripped.add(row.account)
    }
    const gatesBlocked = new Set<string>()
    for (const gate of s.stats?.accountGates ?? []) {
      if (gate?.account && gate.blocked === true) gatesBlocked.add(gate.account)
    }
    const halted = s.stats?.tradingFrozen?.active === true

    const out = runtime.engine.evaluate(
      {
        scopeKey,
        rows,
        positions,
        halted,
        dailyTripped,
        gatesBlocked,
      },
      Date.now(),
    )
    if (out.cues.length > 0) runtime.playCues(out.cues)
    scheduleFlush(out.nextFlushInMs)
  }

  void Promise.all([
    import('@/lib/alert-sound-engine'),
    import('./alertSounds'),
  ]).then(([engineMod, soundsMod]) => {
    if (disposed) return
    const engine = new engineMod.AlertSoundEngine()
    const playCues = (cues: readonly SoundCue[]) => {
      let cursorSec = 0
      for (const cue of cues) {
        switch (cue) {
          case 'profit':
            soundsMod.playProfit(cursorSec)
            cursorSec += 0.36
            break
          case 'loss':
            soundsMod.playDang(cursorSec)
            cursorSec += 0.3
            break
          case 'flat':
            soundsMod.playFlat(cursorSec)
            cursorSec += 0.22
            break
          case 'order':
            soundsMod.playOrder(cursorSec)
            cursorSec += 0.18
            break
          case 'wuwu':
            soundsMod.playWuwu(cursorSec)
            cursorSec += 0.45
            break
          case 'ding':
            soundsMod.playDing(cursorSec)
            cursorSec += 0.25
            break
        }
      }
    }
    runtime = { engine, playCues }
    if (snap.value) processSnapshot(snap.value)
  })

  onScopeDispose(() => {
    disposed = true
    clearFlushTimer()
  })

  watch(snap, (s) => {
    processSnapshot(s)
  })
}
