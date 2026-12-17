/**
 * Pure state machine for alert sound decisions.
 *
 * Pair-aware PnL cues:
 * - Collapsed hedge-exit / pair-merge legs (`collapsePairTrades`) emit ONE cue
 *   based on the COMBINED net PnL (`> 0` profit, `< 0` loss, `=== 0` flat),
 *   instead of firing conflicting win + loss cues for each individual leg.
 * - Cross-frame leg deferral: when one leg of a known hedged condition or
 *   `merge` closes before its counterpart arrives in `tradeRows`, it is held
 *   briefly until the pair collapses (or flushed after `PAIR_SETTLE_GRACE_MS`
 *   once no opposite open leg remains).
 * - Break-even closes (`netPnlUsd === 0`) emit `'flat'` rather than `'loss'`.
 */
import type { Position, TradeRow } from '../api/snapshot.ts'
import { collapsePairTrades, isKnownPnl, pairConditionKey, pairMergeKey } from './trades.ts'

export type SoundCue = 'profit' | 'loss' | 'flat' | 'order' | 'wuwu' | 'ding'

export const MAX_SEEN_TRADES = 2000
export const MAX_CUES_PER_KIND = 3
export const RESURFACE_WINDOW_MS = 60_000
export const PAIR_SETTLE_GRACE_MS = 2_500

export interface AlertFrameInput {
  scopeKey: string
  rows: readonly TradeRow[]
  positions: readonly Position[]
  halted: boolean
  dailyTripped: ReadonlySet<string>
  gatesBlocked: ReadonlySet<string>
}

export interface AlertFrameOutput {
  cues: SoundCue[]
  /** Milliseconds until the earliest deferred single leg should flush, if any. */
  nextFlushInMs: number | null
}

interface PendingLeg {
  row: TradeRow
  tradeKey: string
  groupKey: string
  firstSeenMs: number
}

function tradeKey(t: TradeRow): string {
  return `${t.accountId ?? ''}::${t.id ?? ''}::${t.exitTime ?? ''}`
}

function orderIdentityKey(x: {
  accountId?: string
  id?: string
  asset?: string
  direction?: string
  entryPrice?: number
}): string {
  const px = Number.isFinite(Number(x.entryPrice)) ? Number(x.entryPrice).toFixed(4) : ''
  return `${x.accountId ?? ''}::${x.id ?? ''}::${x.asset ?? ''}::${x.direction ?? ''}::${px}`
}

function isPairRow(t: TradeRow): boolean {
  return (t.direction ?? '').toLowerCase() === 'pair' || (t.pairLegCount ?? 0) >= 2
}

function oppositeDir(dir?: string): 'up' | 'down' | null {
  const d = (dir ?? '').toLowerCase()
  if (d === 'up') return 'down'
  if (d === 'down') return 'up'
  return null
}

function pnlCue(t: TradeRow): 'profit' | 'loss' | 'flat' | null {
  if (!isKnownPnl(t)) return null
  const n = Number(t.netPnlUsd)
  if (n > 0) return 'profit'
  if (n < 0) return 'loss'
  return 'flat'
}

function pruneSet(set: Set<string>, limit: number): void {
  if (set.size <= limit) return
  const drop = set.size - limit
  let removed = 0
  for (const key of set) {
    set.delete(key)
    removed++
    if (removed >= drop) break
  }
}

function isHedgePairCandidate(t: TradeRow): boolean {
  if (t.orderStatus !== undefined) return false
  const reason = (t.exitReason ?? '').toLowerCase()
  if (reason === 'merge') return true
  return Boolean(t.conditionId) && (reason === 'settlement' || reason === 'unverifiable_expiry')
}

export class AlertSoundEngine {
  private primed = false
  private lastScopeKey = ''
  private seenTradeKeys = new Set<string>()
  private seenClosedKeys = new Set<string>()
  private emittedPairGroups = new Set<string>()
  private knownHedgedGroups = new Set<string>()
  private pendingPairs = new Map<string, PendingLeg>()
  private openGroupDirs = new Map<string, Set<string>>()
  private maxSeenExitTime = 0
  private seenPositionKeys = new Set<string>()
  private wasHalted = false
  private trippedAccounts = new Set<string>()
  private blockedAccounts = new Set<string>()

  private updateOpenGroups(positions: readonly Position[]): void {
    const dirsByGroup = new Map<string, Set<string>>()
    for (const p of positions) {
      const gk = pairConditionKey(p)
      if (!gk) continue
      const dir = (p.direction ?? '').toLowerCase()
      let set = dirsByGroup.get(gk)
      if (!set) {
        set = new Set<string>()
        dirsByGroup.set(gk, set)
      }
      if (dir) set.add(dir)
      if (dir === 'pair' || (set.has('up') && set.has('down'))) {
        this.knownHedgedGroups.add(gk)
      }
    }
    this.openGroupDirs = dirsByGroup
    pruneSet(this.knownHedgedGroups, MAX_SEEN_TRADES)
  }

  private hasOppositeOpenLeg(groupKey: string, dir?: string): boolean {
    const opp = oppositeDir(dir)
    if (!opp) return false
    return this.openGroupDirs.get(groupKey)?.has(opp) ?? false
  }

  private nextFlushDelay(nowMs: number): number | null {
    let minRemaining: number | null = null
    for (const entry of this.pendingPairs.values()) {
      if (this.hasOppositeOpenLeg(entry.groupKey, entry.row.direction)) continue
      const remaining = Math.max(0, PAIR_SETTLE_GRACE_MS - (nowMs - entry.firstSeenMs))
      if (minRemaining === null || remaining < minRemaining) {
        minRemaining = remaining
      }
    }
    return minRemaining
  }

  evaluate(input: AlertFrameInput, nowMs = Date.now()): AlertFrameOutput {
    const { scopeKey, rows, positions, halted, dailyTripped, gatesBlocked } = input
    const collapsed = collapsePairTrades(rows)

    if (!this.primed || scopeKey !== this.lastScopeKey) {
      this.primed = true
      this.lastScopeKey = scopeKey
      this.seenTradeKeys = new Set<string>()
      this.seenClosedKeys = new Set<string>()
      this.emittedPairGroups = new Set<string>()
      this.knownHedgedGroups = new Set<string>()
      this.pendingPairs.clear()
      this.maxSeenExitTime = 0

      this.updateOpenGroups(positions)
      for (const r of rows) {
        if (r.id) this.seenClosedKeys.add(orderIdentityKey(r))
      }
      for (const t of collapsed) {
        this.seenTradeKeys.add(tradeKey(t))
        if (isPairRow(t)) {
          this.emittedPairGroups.add(pairMergeKey(t))
        }
        const et = Number(t.exitTime ?? 0)
        if (Number.isFinite(et) && et > this.maxSeenExitTime) this.maxSeenExitTime = et
      }
      this.seenPositionKeys = new Set<string>()
      for (const p of positions) {
        if (p.id) this.seenPositionKeys.add(orderIdentityKey(p))
      }
      this.wasHalted = halted
      this.trippedAccounts = new Set(dailyTripped)
      this.blockedAccounts = new Set(gatesBlocked)
      return { cues: [], nextFlushInMs: null }
    }

    this.updateOpenGroups(positions)
    for (const r of rows) {
      if (r.id) this.seenClosedKeys.add(orderIdentityKey(r))
    }

    let newWins = 0
    let newLosses = 0
    let newFlats = 0
    let frameMaxExit = this.maxSeenExitTime

    const recordPnlCue = (t: TradeRow) => {
      const cue = pnlCue(t)
      if (cue === 'profit') newWins++
      else if (cue === 'loss') newLosses++
      else if (cue === 'flat') newFlats++
    }

    for (const t of collapsed) {
      const et = Number(t.exitTime ?? 0)
      if (Number.isFinite(et) && et > frameMaxExit) frameMaxExit = et
      const isAncient =
        this.maxSeenExitTime > 0 &&
        Number.isFinite(et) &&
        et > 0 &&
        et + RESURFACE_WINDOW_MS < this.maxSeenExitTime

      if (isPairRow(t)) {
        const gk = pairMergeKey(t)
        if (this.emittedPairGroups.has(gk)) continue
        this.emittedPairGroups.add(gk)
        this.seenTradeKeys.add(tradeKey(t))
        this.pendingPairs.delete(gk)
        if (!isAncient) recordPnlCue(t)
        continue
      }

      const k = tradeKey(t)
      const gk = pairMergeKey(t)
      if (this.seenTradeKeys.has(k) || this.emittedPairGroups.has(gk)) continue

      if (isAncient) {
        this.seenTradeKeys.add(k)
        continue
      }

      const reason = (t.exitReason ?? '').toLowerCase()
      const defer =
        isHedgePairCandidate(t) &&
        (reason === 'merge' ||
          this.knownHedgedGroups.has(gk) ||
          this.hasOppositeOpenLeg(gk, t.direction))

      if (defer) {
        const existing = this.pendingPairs.get(gk)
        const waitingOnOpenOpp = this.hasOppositeOpenLeg(gk, t.direction)
        this.pendingPairs.set(gk, {
          row: t,
          tradeKey: k,
          groupKey: gk,
          // Keep timer fresh while the counterpart leg is still open in positions.
          firstSeenMs: waitingOnOpenOpp || !existing ? nowMs : existing.firstSeenMs,
        })
        continue
      }

      this.seenTradeKeys.add(k)
      recordPnlCue(t)
    }

    // Flush any deferred single legs whose counterpart never arrived after the grace window.
    for (const [gk, entry] of this.pendingPairs) {
      if (this.emittedPairGroups.has(gk)) {
        this.pendingPairs.delete(gk)
        continue
      }
      if (this.hasOppositeOpenLeg(gk, entry.row.direction)) {
        entry.firstSeenMs = nowMs
        continue
      }
      if (nowMs - entry.firstSeenMs >= PAIR_SETTLE_GRACE_MS) {
        this.pendingPairs.delete(gk)
        this.seenTradeKeys.add(entry.tradeKey)
        recordPnlCue(entry.row)
      }
    }

    this.maxSeenExitTime = frameMaxExit
    pruneSet(this.seenTradeKeys, MAX_SEEN_TRADES)
    pruneSet(this.seenClosedKeys, MAX_SEEN_TRADES)
    pruneSet(this.emittedPairGroups, MAX_SEEN_TRADES)

    let newOrders = 0
    for (const p of positions) {
      if (!p.id) continue
      const pk = orderIdentityKey(p)
      if (this.seenPositionKeys.has(pk) || this.seenClosedKeys.has(pk)) continue
      this.seenPositionKeys.add(pk)
      newOrders++
    }
    pruneSet(this.seenPositionKeys, MAX_SEEN_TRADES)

    const cues: SoundCue[] = []
    for (let i = 0; i < Math.min(newWins, MAX_CUES_PER_KIND); i++) cues.push('profit')
    for (let i = 0; i < Math.min(newLosses, MAX_CUES_PER_KIND); i++) cues.push('loss')
    for (let i = 0; i < Math.min(newFlats, MAX_CUES_PER_KIND); i++) cues.push('flat')
    for (let i = 0; i < Math.min(newOrders, MAX_CUES_PER_KIND); i++) cues.push('order')

    if (halted && !this.wasHalted) cues.push('wuwu')
    else if (!halted && this.wasHalted) cues.push('ding')
    this.wasHalted = halted

    let sounded = 0
    for (const id of dailyTripped) {
      if (sounded >= MAX_CUES_PER_KIND) break
      if (this.trippedAccounts.has(id) || this.blockedAccounts.has(id)) continue
      cues.push('wuwu')
      sounded++
    }
    for (const id of gatesBlocked) {
      if (sounded >= MAX_CUES_PER_KIND) break
      if (this.blockedAccounts.has(id) || dailyTripped.has(id)) continue
      cues.push('wuwu')
      sounded++
    }
    this.trippedAccounts = new Set(dailyTripped)
    this.blockedAccounts = new Set(gatesBlocked)

    return { cues, nextFlushInMs: this.nextFlushDelay(nowMs) }
  }

  /** Flush any deferred legs that have elapsed the grace window without a new snapshot. */
  flushPending(nowMs = Date.now()): AlertFrameOutput {
    let newWins = 0
    let newLosses = 0
    let newFlats = 0

    for (const [gk, entry] of this.pendingPairs) {
      if (this.emittedPairGroups.has(gk)) {
        this.pendingPairs.delete(gk)
        continue
      }
      if (this.hasOppositeOpenLeg(gk, entry.row.direction)) {
        entry.firstSeenMs = nowMs
        continue
      }
      if (nowMs - entry.firstSeenMs >= PAIR_SETTLE_GRACE_MS) {
        this.pendingPairs.delete(gk)
        this.seenTradeKeys.add(entry.tradeKey)
        const cue = pnlCue(entry.row)
        if (cue === 'profit') newWins++
        else if (cue === 'loss') newLosses++
        else if (cue === 'flat') newFlats++
      }
    }

    const cues: SoundCue[] = []
    for (let i = 0; i < Math.min(newWins, MAX_CUES_PER_KIND); i++) cues.push('profit')
    for (let i = 0; i < Math.min(newLosses, MAX_CUES_PER_KIND); i++) cues.push('loss')
    for (let i = 0; i < Math.min(newFlats, MAX_CUES_PER_KIND); i++) cues.push('flat')

    return { cues, nextFlushInMs: this.nextFlushDelay(nowMs) }
  }
}
