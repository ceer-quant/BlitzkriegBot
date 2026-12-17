import { roundEndSec } from './round-id.ts'

/** Shared shaping for the closed-trade rows the gateway hands the panel. */

/**
 * 持仓过期判定（issue 733 单源）：按钮态（清除 vs 强平）与清除动词分流
 * 共用这一处，两处判据分叉会把同一行送错动词。轮次号匹配（遗留槽位 N 覆盖 [N·dur, (N+1)·dur)，
 * 交易所开始时间戳 S 覆盖 [S, S+dur)），族长优先用行自带的 roundDurationSec（内核按本仓
 * 三态回落解析，与 force_close 门同源）——页面级族长属于身份 venue 的族，
 * 多族部署下对别的族是错钟。行缺轮次号/族长（老内核）回落倒计时符号
 * （remaining_sec 整数除法把到期前不足 1 秒截成 0，边界差由内核门兜住：
 * 两动词都过内核判定，分错只会被拒不会误清）。
 */
export function positionExpired(p: {
  roundSlot?: number
  roundDurationSec?: number
  remainingSec?: number
}, fallbackDurSec: number): boolean {
  if (p.roundSlot !== undefined && p.roundSlot > 0) {
    const dur = p.roundDurationSec && p.roundDurationSec > 0
      ? p.roundDurationSec
      : fallbackDurSec
    return Date.now() / 1000 >= roundEndSec(p.roundSlot, dur)
  }
  return p.remainingSec !== undefined && p.remainingSec <= 0
}

/**
 * The identity of a *trade*, as opposed to the id the row carries.
 *
 * `hft-N` is an in-process counter that restarts at 1 on every boot, and the
 * trade log is append-only across restarts — so the same id names a different
 * trade in every run. Measured on the live log (2026-09-16): 267 rows, 240
 * distinct ids, and `hft-1` alone stood for six different trades (different
 * tokens, entry prices and timestamps). The id is therefore not an identity and
 * must never be used as one.
 *
 * What actually identifies a trade is its own timestamps and asset. Keying on
 * those collapses a genuine re-append of one trade while leaving the distinct
 * trades that merely share a counter value alone.
 */
export function tradeIdentity(r: {
  id: string
  asset?: string
  entryTime?: number
  exitTime?: number
}): string {
  if (r.entryTime !== undefined && r.exitTime !== undefined) {
    return `t:${r.asset ?? ''}:${r.entryTime}:${r.exitTime}`
  }
  // A core older than the timestamp fields cannot be identified by time, so the
  // counter is the only key left. Better a possible over-collapse than treating
  // every row as a fresh trade when the log's rows are not distinguishable.
  return `i:${r.id}`
}

/**
 * Collapse closed-trade rows that describe the SAME trade, keeping the last
 * write. Insertion order is preserved, so the equity curve stays chronological.
 *
 * Keyed on `tradeIdentity`, not on the row's `id`: the id is a per-boot counter
 * (see above), so keying on it deletes real trades. On the live log that was
 * 267 rows collapsing to 240 — 27 trades and $9.24 of net PnL silently dropped
 * from the equity curve, which then ended at $38.72 while the summary printed
 * directly above it said $47.96.
 */
export function dedupeTrades<T extends { id: string }>(rows: readonly T[]): T[] {
  const byTrade = new Map<string, T>()
  for (const r of rows) byTrade.set(tradeIdentity(r), r)
  return [...byTrade.values()]
}

/**
 * 现金真相红线（issue 1199 P0-4）：一行的 `netPnlUsd` 是否是**有效数字** ——
 * 非 null/undefined/NaN/''/Infinity，即可以参与胜负与净额算术的读数。
 *
 * 折叠（`Number(x) || 0`）把「未知」读成 0：既不算赢也不算未知，直接
 * 稀释胜率与当日净额（unverifiable_expiry 的 fallback 记账行、缺字段的
 * 老内核行、合成死单行都落这条）。任何「胜负分母 / 净额汇总」必须先用
 * 本谓词过闸，未知行单独计数、单独展示，绝不许进分母。
 *
 * 有意只认数值有效性，不认 exitReason —— 退出原因是行的叙事标签
 * （`unverifiable_expiry` 行内核也发数值 netPnlUsd），把它当未知判据会
 * 在标签拼写漂移时静默吞行。行的「未知」就是「读数缺失/非法」这一件事。
 */
export function isKnownPnl(t: { netPnlUsd?: unknown }): boolean {
  if (t.netPnlUsd === null || t.netPnlUsd === undefined || t.netPnlUsd === '') return false
  const n = Number(t.netPnlUsd)
  return Number.isFinite(n)
}

/**
 * The three-way win/loss/flat split the kernel already uses
 * (`metrics::Outcome`: `net > 0` win, `net < 0` loss, `net == 0` FLAT — flat is
 * excluded from the win-rate denominator, `metrics.rs`).
 *
 * Pages used to fold with `losses = known − wins`, which silently classifies
 * every break-even trade as a LOSS: 4 wins + 6 flat displayed 40% instead of
 * the kernel's 100%. The kernel's rule was never wrong — it just never reached
 * the wire (`trades.history` rows carry no flat marker), so the fold had to
 * re-derive the split from the sign, and the sign has THREE outcomes.
 * Every fold must use this, never `known.length - wins`.
 */
export function winLossFlat(rows: readonly { netPnlUsd?: unknown }[]): {
  wins: number
  losses: number
  flats: number
} {
  let wins = 0
  let losses = 0
  let flats = 0
  for (const t of rows) {
    if (!isKnownPnl(t)) continue
    const n = Number(t.netPnlUsd)
    if (n > 0) wins++
    else if (n < 0) losses++
    else flats++
  }
  return { wins, losses, flats }
}

/** When a trade closed, falling back to when it opened (a row always has one). */
function closeStamp(r: { exitTime?: number; entryTime?: number }): number {
  return Number(r.exitTime ?? r.entryTime ?? 0) || 0
}

/**
 * Newest close first — the display ORDER for the history table.
 *
 * The rows arrive in trade-log order, and that log is append-only, so it reads
 * oldest first. On the live log that put 9/14 trades in the first page of 275
 * and left the newest trade nine pages down, which made the table look stale
 * beside the summary printed directly above it. Newest-first is also the
 * direction the waterfall should grow: scrolling down loads older trades.
 *
 * Display-only. The equity curve reads the unsorted list, which has to stay
 * chronological, so never sort `tradeRows` itself.
 */
export function newestFirst<T extends { exitTime?: number; entryTime?: number }>(
  rows: readonly T[],
): T[] {
  return [...rows].sort((a, b) => closeStamp(b) - closeStamp(a))
}

interface PairCollapsibleRow {
  id: string
  strategy?: string
  asset: string
  direction: string
  entryPrice: number
  exitPrice: number
  shares: number
  netPnlUsd: number
  netPnlPct?: number
  feesUsd?: number
  exitReason?: string
  holdTimeSec?: number
  entryTime?: number
  exitTime?: number
  venue?: string
  accountId?: string
  conditionId?: string
  orderStatus?: string
  pairLegCount?: number
  pairBreakdown?: string
  pairKind?: 'pair_merge' | 'hedge_exit'
}

function isPairOrHedgeStrategyName(strategy?: string): boolean {
  const s = (strategy ?? '').toLowerCase()
  return (
    s.startsWith('pair_') ||
    s.startsWith('hedge_') ||
    s === 'single_leg_pair' ||
    s === 'postonly_pair' ||
    s === 'maker_pair'
  )
}

export function pairConditionKey(r: {
  accountId?: string
  strategy?: string
  conditionId?: string
}): string | null {
  if (!r.conditionId) return null
  return `c:${r.accountId ?? ''}|${r.strategy ?? ''}|${r.conditionId}`
}

export function pairMergeKey(r: PairCollapsibleRow): string {
  const byCond = pairConditionKey(r)
  if (byCond) return byCond
  const acct = r.accountId ?? ''
  const strat = r.strategy ?? ''
  const bucket = Math.floor(closeStamp(r) / 300_000)
  return `b:${acct}|${strat}|${r.asset}|${bucket}`
}

/**
 * Auto-merge `merge` legs belonging to the same pair condition — as well as
 * opposite-direction (`UP` + `DOWN`) hedge-exit legs closed on the same
 * `(accountId, strategy, conditionId)` via `merge`, `settlement`, or
 * `unverifiable_expiry` — into a single `PAIR` display row so operators
 * immediately see the combined pair cost (`UP + DOWN`), `$1.000` collateral
 * redemption, total fees, true order count, and true combined win rate instead
 * of artificial per-leg wins/losses.
 *
 * Pure and non-mutating. Unpaired rows pass through untouched; merged rows sit
 * at the chronological position of their latest leg.
 */
export function collapsePairTrades<T extends PairCollapsibleRow>(rows: readonly T[]): T[] {
  const groups = new Map<string, { indices: number[]; legs: T[] }>()
  for (let i = 0; i < rows.length; i++) {
    const r = rows[i]
    if (r.orderStatus !== undefined) continue
    const reason = (r.exitReason ?? '').toLowerCase()
    const isMerge = reason === 'merge'
    const isSettledHedgeCandidate =
      Boolean(r.conditionId) &&
      (reason === 'settlement' || reason === 'unverifiable_expiry')
    if (!isMerge && !isSettledHedgeCandidate) continue
    const key = pairMergeKey(r)
    const entry = groups.get(key)
    if (entry) {
      entry.indices.push(i)
      entry.legs.push(r)
    } else {
      groups.set(key, { indices: [i], legs: [r] })
    }
  }

  const collapsedByLastIndex = new Map<number, T>()
  const skipIndices = new Set<number>()

  for (const { indices, legs } of groups.values()) {
    if (legs.length < 2) continue
    const allMerge = legs.every((l) => (l.exitReason ?? '').toLowerCase() === 'merge')
    const hasUp = legs.some((l) => (l.direction ?? '').toLowerCase() === 'up')
    const hasDown = legs.some((l) => (l.direction ?? '').toLowerCase() === 'down')
    // Non-merge settlement rows ONLY collapse when BOTH opposite legs (UP + DOWN)
    // exist on the same (accountId, strategy, conditionId) — i.e., a genuine
    // hedge-exit pair, never two same-side entries.
    if (!allMerge && !(hasUp && hasDown)) continue

    const lastIdx = indices[indices.length - 1]
    for (let k = 0; k < indices.length - 1; k++) {
      skipIndices.add(indices[k])
    }

    let upShares = 0
    let upCost = 0
    let downShares = 0
    let downCost = 0
    let totalCost = 0
    let totalShares = 0
    let totalFees = 0
    let totalNetPnl = 0
    let minEntry = Number.POSITIVE_INFINITY
    let maxExit = 0
    let allKnownPnl = true

    for (const leg of legs) {
      const sh = Number(leg.shares) || 0
      const px = Number(leg.entryPrice) || 0
      const cost = px * sh
      totalShares += sh
      totalCost += cost
      totalFees += Number(leg.feesUsd) || 0
      if (isKnownPnl(leg)) {
        totalNetPnl += Number(leg.netPnlUsd)
      } else {
        allKnownPnl = false
      }
      const dir = (leg.direction ?? '').toLowerCase()
      if (dir === 'up') {
        upShares += sh
        upCost += cost
      } else if (dir === 'down') {
        downShares += sh
        downCost += cost
      }
      const et = Number(leg.entryTime)
      if (Number.isFinite(et) && et > 0 && et < minEntry) minEntry = et
      const xt = Number(leg.exitTime)
      if (Number.isFinite(xt) && xt > maxExit) maxExit = xt
    }

    const base = legs[legs.length - 1]
    const pairKind: 'pair_merge' | 'hedge_exit' = isPairOrHedgeStrategyName(base.strategy)
      ? 'pair_merge'
      : 'hedge_exit'
    const labelTag = pairKind === 'hedge_exit' ? '对冲合并' : '腿合并'
    const hasBothSides = upShares > 0 && downShares > 0
    const upVwap = upShares > 0 ? upCost / upShares : 0
    const downVwap = downShares > 0 ? downCost / downShares : 0
    const pairedShares = hasBothSides
      ? Math.min(upShares, downShares)
      : totalShares / 2
    const combinedEntryPrice = hasBothSides
      ? upVwap + downVwap
      : (pairedShares > 0 ? totalCost / pairedShares : 0)
    const netPnlPct = totalCost > 0 ? (totalNetPnl / totalCost) * 100 : 0
    const entryTime = Number.isFinite(minEntry) ? minEntry : legs[0].entryTime
    const exitTime = maxExit > 0 ? maxExit : legs[legs.length - 1].exitTime
    const holdTimeSec =
      entryTime && exitTime && exitTime >= entryTime
        ? Math.round((exitTime - entryTime) / 1000)
        : legs[legs.length - 1].holdTimeSec
    const breakdown = hasBothSides
      ? `UP ${upVwap.toFixed(3)} × ${upShares.toFixed(1)} + DOWN ${downVwap.toFixed(3)} × ${downShares.toFixed(1)} = ${(upVwap + downVwap).toFixed(3)}（${legs.length}${labelTag}）`
      : `${legs.length} ${labelTag}，合计成本 ${combinedEntryPrice.toFixed(3)}`

    collapsedByLastIndex.set(lastIdx, {
      ...base,
      id: legs[0].id,
      direction: 'pair',
      exitReason: 'merge',
      entryPrice: Number(combinedEntryPrice.toFixed(6)),
      exitPrice: 1,
      shares: Number(pairedShares.toFixed(4)),
      feesUsd: Number(totalFees.toFixed(6)),
      netPnlUsd: allKnownPnl ? Number(totalNetPnl.toFixed(6)) : Number.NaN,
      netPnlPct: Number(netPnlPct.toFixed(4)),
      entryTime,
      exitTime,
      holdTimeSec,
      pairLegCount: legs.length,
      pairBreakdown: breakdown,
      pairKind,
    })
  }

  const out: T[] = []
  for (let i = 0; i < rows.length; i++) {
    if (skipIndices.has(i)) continue
    out.push(collapsedByLastIndex.get(i) ?? rows[i])
  }
  return out
}

interface PairCollapsiblePosition {
  id: string
  asset: string
  direction: string
  entryPrice: number
  currentPrice: number
  markObserved?: boolean
  unrealizedPct: number
  shares?: number
  strategy?: string
  remainingSec?: number
  roundSlot?: number
  roundDurationSec?: number
  venue?: string
  accountId?: string
  conditionId?: string
  pairLegCount?: number
  pairBreakdown?: string
  pairLegIds?: string[]
}

function positionPairKey(p: PairCollapsiblePosition): string | null {
  const acct = p.accountId ?? ''
  const strat = p.strategy ?? ''
  if (p.conditionId) {
    return `c:${acct}|${strat}|${p.conditionId}`
  }
  if (p.roundSlot && p.roundSlot > 0) {
    return `r:${acct}|${strat}|${p.asset}|${p.roundSlot}`
  }
  return null
}

/**
 * Collapse live open `UP` + `DOWN` legs belonging to the same hedged condition
 * (`(accountId, strategy, conditionId)` or `(accountId, strategy, asset, roundSlot)`)
 * into a single locked `PAIR` position row so hedge-exit pairs appear as one
 * hedged position with combined cost (`UP + DOWN`) and `$1.000` locked value.
 */
export function collapsePairPositions<T extends PairCollapsiblePosition>(rows: readonly T[]): T[] {
  const groups = new Map<string, { indices: number[]; legs: T[] }>()
  for (let i = 0; i < rows.length; i++) {
    const p = rows[i]
    const key = positionPairKey(p)
    if (!key) continue
    const entry = groups.get(key)
    if (entry) {
      entry.indices.push(i)
      entry.legs.push(p)
    } else {
      groups.set(key, { indices: [i], legs: [p] })
    }
  }

  const collapsedByFirstIndex = new Map<number, T>()
  const skipIndices = new Set<number>()

  for (const { indices, legs } of groups.values()) {
    if (legs.length < 2) continue
    const hasUp = legs.some((l) => (l.direction ?? '').toLowerCase() === 'up')
    const hasDown = legs.some((l) => (l.direction ?? '').toLowerCase() === 'down')
    if (!hasUp || !hasDown) continue

    const firstIdx = indices[0]
    for (let k = 1; k < indices.length; k++) {
      skipIndices.add(indices[k])
    }

    let upShares = 0
    let upCost = 0
    let downShares = 0
    let downCost = 0
    for (const leg of legs) {
      const sh = Number(leg.shares) || 0
      const px = Number(leg.entryPrice) || 0
      const dir = (leg.direction ?? '').toLowerCase()
      if (dir === 'up') {
        upShares += sh
        upCost += px * sh
      } else if (dir === 'down') {
        downShares += sh
        downCost += px * sh
      }
    }

    const upVwap = upShares > 0 ? upCost / upShares : 0
    const downVwap = downShares > 0 ? downCost / downShares : 0
    const combinedEntry = upVwap + downVwap
    const pairedShares = Math.min(upShares, downShares)
    const lockedPct = combinedEntry > 0 ? ((1 - combinedEntry) / combinedEntry) * 100 : 0
    const breakdown = `UP ${upVwap.toFixed(3)} × ${upShares.toFixed(1)} + DOWN ${downVwap.toFixed(3)} × ${downShares.toFixed(1)} = ${combinedEntry.toFixed(3)}（对冲锁定）`
    const base = legs[0]

    collapsedByFirstIndex.set(firstIdx, {
      ...base,
      direction: 'pair',
      entryPrice: Number(combinedEntry.toFixed(6)),
      currentPrice: 1,
      markObserved: true,
      shares: Number(pairedShares.toFixed(4)),
      unrealizedPct: Number(lockedPct.toFixed(4)),
      pairLegCount: legs.length,
      pairBreakdown: breakdown,
      pairLegIds: legs.map((l) => l.id),
    })
  }

  const out: T[] = []
  for (let i = 0; i < rows.length; i++) {
    if (skipIndices.has(i)) continue
    out.push(collapsedByFirstIndex.get(i) ?? rows[i])
  }
  return out
}
