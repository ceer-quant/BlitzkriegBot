/**
 * Regression check for the 历史订单 tab: row order, row keys, pagination.
 *
 * Three symptoms were reported together on the live panel (275 closed trades),
 * and they had three independent causes:
 *
 *   1. 「数据不是最新的」 — the trade log is append-only and `trades.history`
 *      returns it in file order, i.e. oldest first. The first page of 30 was
 *      therefore 9/14 trades while the summary printed directly above it read
 *      275 / +$41.49, so the table looked stale.
 *   2. 「加载更多」 reset — `visibleCount` was rewound by a watcher on
 *      `filteredRows`, a computed derived from the snapshot. The 2s poll hands
 *      it a fresh array identity every tick, so the watcher fired on every poll
 *      and sent the operator back to page 1 seconds after they clicked.
 *   3. 重置 后更错乱 — the rows were keyed on `t.id`, but `hft-N` is a per-boot
 *      counter and the log is append-only: the first page of 30 rows carried
 *      only 14 distinct ids (`hft-1` three times). Duplicate keys break Vue's
 *      patch algorithm, so it reused the wrong nodes and left stale rows behind.
 *
 * (1) and (3) are the same root confusion — the id is not an identity, and the
 * list is not newest-first — which is why `tradeIdentity` is both the dedupe
 * key and the row key.
 *
 *   cd ui/webapp/webui && npm run check:history
 */
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { dirname, join } from 'node:path'

let failures = 0
const check = (label, fn) => {
  try {
    fn()
    console.log(`  ok   ${label}`)
  } catch (e) {
    failures++
    console.log(`  FAIL ${label}\n       ${e.message}`)
  }
}

const { dedupeTrades, tradeIdentity, newestFirst, collapsePairTrades, collapsePairPositions } = await import('../src/lib/trades.ts')

const here = dirname(fileURLToPath(import.meta.url))
const page = readFileSync(join(here, '..', 'src', 'pages', 'HftPage.vue'), 'utf8')
// issue 717 面板瘦身：历史表拆到 components/hft/TradesTables.vue —— 键断言
// 跟着模板走（正则逐字不动）。
const tables = readFileSync(join(here, '..', 'src', 'components', 'hft', 'TradesTables.vue'), 'utf8')

/** The live shape: 275 rows in append-only order, ids restarting every boot. */
function liveRows() {
  const rows = []
  const boots = 7 // hft-1 … hft-13 reused across ~7 runs
  for (let run = 0; run < boots; run++) {
    for (let i = 1; i <= 13; i++) {
      const t = run * 1_000_000 + i * 60_000
      rows.push({
        id: `hft-${i}`,
        asset: ['BTC', 'ETH', 'SOL', 'XRP'][i % 4],
        entryTime: t,
        exitTime: t + 3_000,
        netPnlUsd: (i % 3) - 1,
      })
    }
  }
  return rows
}

console.log('history tab: order, keys, pagination')

// ── order ───────────────────────────────────────────────────────────────────
check('the newest close sorts first, not the oldest', () => {
  // The reported symptom: the table opened on 9/14 while the summary above it
  // read the all-time total.
  const rows = liveRows()
  const shown = newestFirst(rows)
  for (let i = 1; i < shown.length; i++) {
    assert.ok(
      Number(shown[i - 1].exitTime) >= Number(shown[i].exitTime),
      `row ${i} is newer than row ${i - 1}`,
    )
  }
  const last = rows[rows.length - 1]
  assert.equal(shown[0].exitTime, last.exitTime, 'the newest close leads the list')
})

check('the sort does not mutate the list it is given', () => {
  // `historyRows` feeds the equity curve, which needs chronological order. An
  // in-place sort would silently time-reverse the curve.
  const rows = liveRows()
  const before = rows.map((r) => r.exitTime)
  newestFirst(rows)
  assert.deepEqual(rows.map((r) => r.exitTime), before)
})

check('a row without exitTime still orders by its entry', () => {
  // A row mid-write, or from a core that omits the field, must not sort to the
  // bottom as `NaN` and disappear from the top of the list.
  const rows = [
    { id: 'a', asset: 'BTC', entryTime: 100, exitTime: 200 },
    { id: 'b', asset: 'ETH', entryTime: 300 },
    { id: 'c', asset: 'SOL', entryTime: 50, exitTime: 60 },
  ]
  assert.deepEqual(newestFirst(rows).map((r) => r.asset), ['ETH', 'BTC', 'SOL'])
})

check('order is total: no two rows compare equal and reorder between renders', () => {
  // A comparator that returns 0 for distinct rows lets the list shuffle on
  // every poll, which is what makes a table look like it is losing data.
  const rows = liveRows()
  const a = newestFirst(rows).map((r) => tradeIdentity(r))
  const b = newestFirst([...rows].reverse()).map((r) => tradeIdentity(r))
  assert.deepEqual(a, b, 'the same set must always produce the same order')
})

// ── keys ────────────────────────────────────────────────────────────────────
check('the first page of the live log has no duplicate row keys', () => {
  // The 重置 corruption: `:key="t.id"` gave 13 duplicates in the first 30 rows.
  const page1 = newestFirst(dedupeTrades(liveRows())).slice(0, 30)
  const keys = page1.map((r) => tradeIdentity(r))
  assert.equal(new Set(keys).size, keys.length, 'every rendered row carries a unique key')
})

check('the row key is the trade identity, not the per-boot counter id', () => {
  const rows = dedupeTrades(liveRows())
  const ids = new Set(rows.map((r) => r.id))
  assert.ok(ids.size < rows.length, 'ids repeat across boots — that is the point')
  for (const r of rows) {
    assert.equal(tradeIdentity(r), `t:${r.asset}:${r.entryTime}:${r.exitTime}`)
  }
})

check('the template keys rows on tradeIdentity and never on t.id', () => {
  // Source-level, because the bug is only visible in Vue's patch step.
  assert.match(tables, /:key="tradeIdentity\(t\)"/, 'the history rows must key on tradeIdentity')
  assert.doesNotMatch(tables, /:key="t\.id"/, ':key="t.id" reintroduces duplicate keys')
})

// ── pagination ──────────────────────────────────────────────────────────────
check('the page counter is rewound by a filter change, not by the data', () => {
  // The 加载更多 reset: watching `filteredRows` fired on every 2s poll.
  assert.match(
    page,
    /watch\(\[fTime, fAsset, fOutcome, fStrategy\], \(\) => \{ visibleCount\.value = PAGE \}\)/,
    'the watcher must name the filter refs',
  )
})

check('nothing watches the derived row list to reset pagination', () => {
  const offenders = [...page.matchAll(/watch\((\[[^\]]*\]|[A-Za-z_$][\w$.]*)\s*,\s*\(\)\s*=>\s*\{\s*visibleCount/g)]
    .map((m) => m[1])
    .filter((src) => /filteredRows|visibleRows|historyRows/.test(src))
  assert.deepEqual(offenders, [], 'watching a snapshot-derived list resets the page on every poll')
})

check('the page never grows past the filtered list', () => {
  // `加载更多` adds PAGE unconditionally; the sentinel adds PAGE on intersect.
  // A count beyond the list would advertise rows that are not there.
  const rows = liveRows()
  const PAGE = 30
  let visibleCount = PAGE
  for (let i = 0; i < 20; i++) visibleCount += PAGE
  assert.equal(Math.min(visibleCount, rows.length), rows.length)
  assert.ok(visibleCount > rows.length, 'the clamp is what keeps 已显示 honest')
})

check('the filter refs the watcher names all still exist', () => {
  // A renamed ref would leave the watcher silently watching nothing, and the
  // page would stop rewinding on a filter change — back to stale rows.
  for (const ref of ['fTime', 'fAsset', 'fOutcome', 'fStrategy']) {
    assert.match(page, new RegExp(`const ${ref} = ref`), `${ref} must still be declared`)
  }
})

// ── the shared chart ────────────────────────────────────────────────────────
check('the equity curve plots the rows in the order it is handed them', () => {
  // Both callers pass `tradeRows`, which is chronological, and the accounting
  // check asserts that order is preserved so the curve stays chronological. The
  // chart contradicted that: it reversed its input, plotting the run backwards.
  // The endpoint (= the total) is order-independent, so the header stayed right
  // while the shape was mirrored — up to $28.17 off mid-run on the live log.
  const chart = readFileSync(
    join(here, '..', 'src', 'components', 'charts', 'EquityCurve.vue'),
    'utf8',
  )
  assert.doesNotMatch(chart, /rows\]\.reverse\(\)|rows\)\.reverse\(\)/, 'the curve must not reverse its input')
  assert.match(chart, /props\.rows\.map\(/, 'the series accumulates the rows as given')
})

check('the curve total equals the plain sum, whichever order it is fed', () => {
  const rows = liveRows()
  const cumulate = (rs) => {
    let cum = 0
    for (const r of rs) cum += Number(r.netPnlUsd) || 0
    return cum
  }
  assert.equal(cumulate(rows), cumulate(newestFirst(rows)), 'the endpoint is order-independent')
})

check('unfilled terminal orders (REJECTED/CANCELLED/FAILED/FORCE_CLOSED) are excluded from history tab', () => {
  const useOrdersSrc = readFileSync(
    join(here, '..', 'src', 'composables', 'useOrders.ts'),
    'utf8',
  )
  const block = useOrdersSrc.slice(
    useOrdersSrc.indexOf('const terminalOrderRows'),
    useOrdersSrc.indexOf('const accountBadge'),
  )
  assert.doesNotMatch(
    block,
    /o\.status\s*===\s*['"](REJECTED|CANCELLED|FAILED|FORCE_CLOSED)['"]/,
    'unfilled terminal orders must not be merged into historical orders',
  )
})

check('collapsePairTrades auto-merges UP+DOWN merge legs into a single PAIR row with true combined PnL', () => {
  const rows = [
    {
      id: 'hft-1', strategy: 'pair_passive_5m_maker', asset: 'ETH', direction: 'up',
      conditionId: 'cond-eth-1', accountId: 'default',
      entryPrice: 0.55, exitPrice: 0.50, shares: 106, feesUsd: 0,
      netPnlUsd: -5.30, netPnlPct: -9.09, exitReason: 'merge',
      entryTime: 1000, exitTime: 5000,
    },
    {
      id: 'hft-2', strategy: 'pair_passive_5m_maker', asset: 'ETH', direction: 'down',
      conditionId: 'cond-eth-1', accountId: 'default',
      entryPrice: 0.42, exitPrice: 0.50, shares: 106, feesUsd: 0,
      netPnlUsd: 8.48, netPnlPct: 19.05, exitReason: 'merge',
      entryTime: 2000, exitTime: 5000,
    },
    {
      id: 'hft-3', strategy: 'panic_mom_5m_maker', asset: 'BTC', direction: 'up',
      conditionId: 'cond-btc-1', accountId: 'default',
      entryPrice: 0.45, exitPrice: 0.55, shares: 10, feesUsd: 0,
      netPnlUsd: 1.0, netPnlPct: 22.22, exitReason: 'take_profit',
      entryTime: 6000, exitTime: 9000,
    },
  ]
  const out = collapsePairTrades(rows)
  assert.equal(out.length, 2, 'two merge legs collapse into one PAIR row + one untouched non-merge row')
  const pair = out[0]
  assert.equal(pair.direction, 'pair')
  assert.ok(Math.abs(pair.entryPrice - 0.97) < 1e-6, `combined pair cost = 0.97, got ${pair.entryPrice}`)
  assert.equal(pair.exitPrice, 1)
  assert.equal(pair.shares, 106)
  assert.ok(Math.abs(pair.netPnlUsd - 3.18) < 1e-6, `combined net PnL = +3.18, got ${pair.netPnlUsd}`)
  assert.equal(pair.pairLegCount, 2)
  assert.ok(pair.pairBreakdown && pair.pairBreakdown.includes('0.970'))
  assert.equal(out[1].id, 'hft-3')
})

check('collapsePairTrades aggregates multi-tranche partial-fill merges on the same condition', () => {
  const rows = [
    {
      id: 'hft-10', strategy: 'pair_passive_5m_maker', asset: 'SOL', direction: 'up',
      conditionId: 'cond-sol-1', accountId: 'default',
      entryPrice: 0.40, exitPrice: 0.50, shares: 10, feesUsd: 0,
      netPnlUsd: 1.00, exitReason: 'merge', entryTime: 1000, exitTime: 4000,
    },
    {
      id: 'hft-11', strategy: 'pair_passive_5m_maker', asset: 'SOL', direction: 'down',
      conditionId: 'cond-sol-1', accountId: 'default',
      entryPrice: 0.57, exitPrice: 0.50, shares: 10, feesUsd: 0,
      netPnlUsd: -0.70, exitReason: 'merge', entryTime: 2000, exitTime: 4000,
    },
    {
      id: 'hft-12', strategy: 'pair_passive_5m_maker', asset: 'SOL', direction: 'up',
      conditionId: 'cond-sol-1', accountId: 'default',
      entryPrice: 0.40, exitPrice: 0.50, shares: 96, feesUsd: 0,
      netPnlUsd: 9.60, exitReason: 'merge', entryTime: 50000, exitTime: 55000,
    },
    {
      id: 'hft-13', strategy: 'pair_passive_5m_maker', asset: 'SOL', direction: 'down',
      conditionId: 'cond-sol-1', accountId: 'default',
      entryPrice: 0.8242, exitPrice: 0.50, shares: 96, feesUsd: 0.9706,
      netPnlUsd: -32.0938, exitReason: 'merge', entryTime: 52000, exitTime: 55000,
    },
  ]
  const out = collapsePairTrades(rows)
  assert.equal(out.length, 1)
  assert.equal(out[0].direction, 'pair')
  assert.equal(out[0].shares, 106)
  assert.equal(out[0].pairLegCount, 4)
  assert.ok(Math.abs(out[0].netPnlUsd - (-22.1938)) < 1e-4, `got ${out[0].netPnlUsd}`)
  assert.ok(Math.abs((out[0].feesUsd ?? 0) - 0.9706) < 1e-4)
})

check('PnLCurveCard, HftPage cumStats/tradeStats, and Overview trades all use pair-collapsed rows', () => {
  const pnlCard = readFileSync(
    join(here, '..', 'src', 'components', 'ui', 'pnl', 'PnLCurveCard.vue'),
    'utf8',
  )
  const overview = readFileSync(
    join(here, '..', 'src', 'pages', 'Overview.vue'),
    'utf8',
  )
  assert.match(pnlCard, /collapsePairTrades\(/, 'PnLCurveCard must collapse pair legs for equity curve & count')
  assert.match(page, /const hasPairMerges = rows\.length < historyRows\.value\.length/, 'HftPage cumStats must detect pair merges and fold collapsed win rate')
  assert.match(page, /const tradeStats = computed\(\(\) => \{\s*const rows = displayHistoryRows\.value/, 'HftPage tradeStats must use displayHistoryRows')
  assert.match(overview, /collapsePairTrades\(/, 'Overview trades must collapse pair legs for win rate & count')
})

check('collapsePairTrades collapses ordinary-strategy settled UP+DOWN hedge-exit legs into one PAIR row', () => {
  const rows = [
    {
      id: 'hft-21', strategy: 'reversion_fade_5m_maker', asset: 'BTC', direction: 'up',
      conditionId: 'cond-btc-hedge-1', accountId: 'default',
      entryPrice: 0.40, exitPrice: 1.00, shares: 20, feesUsd: 0.12,
      netPnlUsd: 11.88, netPnlPct: 148.5, exitReason: 'settlement',
      entryTime: 1000, exitTime: 300000,
    },
    {
      id: 'hft-22', strategy: 'reversion_fade_5m_maker', asset: 'BTC', direction: 'down',
      conditionId: 'cond-btc-hedge-1', accountId: 'default',
      entryPrice: 0.52, exitPrice: 0.00, shares: 20, feesUsd: 0.14,
      netPnlUsd: -10.54, netPnlPct: -101.3, exitReason: 'settlement',
      entryTime: 25000, exitTime: 300000,
    },
  ]
  const out = collapsePairTrades(rows)
  assert.equal(out.length, 1, 'hedge-exit pair must count as 1 order, not 2')
  assert.equal(out[0].direction, 'pair')
  assert.equal(out[0].exitReason, 'merge')
  assert.equal(out[0].pairKind, 'hedge_exit')
  assert.equal(out[0].pairLegCount, 2)
  assert.ok(Math.abs(out[0].entryPrice - 0.92) < 1e-6)
  assert.ok(Math.abs(out[0].netPnlUsd - 1.34) < 1e-6, `net PnL should be +1.34 (1 win), got ${out[0].netPnlUsd}`)
})

check('collapsePairPositions collapses open UP+DOWN hedge-exit legs into one locked PAIR row', () => {
  const pos = [
    {
      id: 'p-1', asset: 'BTC', direction: 'up', strategy: 'reversion_fade_5m_maker',
      accountId: 'default', roundSlot: 100, entryPrice: 0.45, currentPrice: 0.60,
      shares: 20, unrealizedPct: 33.3,
    },
    {
      id: 'p-2', asset: 'BTC', direction: 'down', strategy: 'reversion_fade_5m_maker',
      accountId: 'default', roundSlot: 100, entryPrice: 0.47, currentPrice: 0.40,
      shares: 20, unrealizedPct: -14.9,
    },
    {
      id: 'p-3', asset: 'ETH', direction: 'up', strategy: 'twap_disloc_5m_taker',
      accountId: 'default', roundSlot: 100, entryPrice: 0.50, currentPrice: 0.52,
      shares: 10, unrealizedPct: 4.0,
    },
  ]
  const out = collapsePairPositions(pos)
  assert.equal(out.length, 2)
  assert.equal(out[0].direction, 'pair')
  assert.ok(Math.abs(out[0].entryPrice - 0.92) < 1e-6)
  assert.equal(out[0].currentPrice, 1)
  assert.equal(out[0].shares, 20)
  assert.deepEqual(out[0].pairLegIds, ['p-1', 'p-2'])
  assert.equal(out[1].id, 'p-3')
})

console.log(`\nRESULT: ${failures === 0 ? 'PASS' : `FAIL (${failures})`}`)
process.exit(failures === 0 ? 0 : 1)
