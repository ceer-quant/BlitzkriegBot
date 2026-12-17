/**
 * Self-check for pair-aware alert sound cues (hedge-exit / pair-merge PnL accuracy).
 */
import assert from 'node:assert/strict'
import { AlertSoundEngine, PAIR_SETTLE_GRACE_MS } from '../src/lib/alert-sound-engine.ts'

const EMPTY = new Set()

function frame(overrides = {}) {
  return {
    scopeKey: 'dry::default::polymarket',
    rows: [],
    positions: [],
    halted: false,
    dailyTripped: EMPTY,
    gatesBlocked: EMPTY,
    ...overrides,
  }
}

function trade(overrides) {
  return {
    id: 't1',
    strategy: 'reversion_fade_5m_maker',
    asset: 'BTC',
    direction: 'up',
    entryPrice: 0.45,
    exitPrice: 1,
    shares: 20,
    netPnlUsd: 11,
    feesUsd: 0,
    exitReason: 'settlement',
    entryTime: 1_700_000_000_000,
    exitTime: 1_700_000_300_000,
    accountId: 'default',
    conditionId: 'cond-1',
    ...overrides,
  }
}

function pos(overrides) {
  return {
    id: 'p1',
    asset: 'BTC',
    direction: 'up',
    entryPrice: 0.45,
    currentPrice: 0.55,
    unrealizedPct: 22.2,
    shares: 20,
    strategy: 'reversion_fade_5m_maker',
    accountId: 'default',
    conditionId: 'cond-1',
    ...overrides,
  }
}

// 1. Same-frame hedge-exit settlement: net PROFIT (+12 and -8 => +4) -> ONE profit cue only
{
  const engine = new AlertSoundEngine()
  const base = engine.evaluate(frame(), 1000)
  assert.deepEqual(base.cues, [], 'first frame primes silently')

  const out = engine.evaluate(
    frame({
      rows: [
        trade({ id: 'h1', direction: 'up', entryPrice: 0.40, exitPrice: 1.0, netPnlUsd: 12 }),
        trade({ id: 'h2', direction: 'down', entryPrice: 0.40, exitPrice: 0.0, netPnlUsd: -8 }),
      ],
    }),
    2000,
  )
  assert.deepEqual(out.cues, ['profit'], 'net-positive hedged settlement emits exactly one profit cue')
}

// 2. Same-frame hedge-exit settlement: net LOSS (+5 and -9 => -4) -> ONE loss cue only
{
  const engine = new AlertSoundEngine()
  engine.evaluate(frame(), 1000)

  const out = engine.evaluate(
    frame({
      rows: [
        trade({ id: 'h1', direction: 'up', entryPrice: 0.75, exitPrice: 1.0, netPnlUsd: 5 }),
        trade({ id: 'h2', direction: 'down', entryPrice: 0.45, exitPrice: 0.0, netPnlUsd: -9 }),
      ],
    }),
    2000,
  )
  assert.deepEqual(out.cues, ['loss'], 'net-negative hedged settlement emits exactly one loss cue')
}

// 3. Same-frame pair merge: net PROFIT / net LOSS -> ONE combined cue
{
  const engine = new AlertSoundEngine()
  engine.evaluate(frame(), 1000)

  const out = engine.evaluate(
    frame({
      rows: [
        trade({ id: 'm1', strategy: 'pair_passive_5m_maker', direction: 'up', exitReason: 'merge', netPnlUsd: 1.8, conditionId: 'cond-m' }),
        trade({ id: 'm2', strategy: 'pair_passive_5m_maker', direction: 'down', exitReason: 'merge', netPnlUsd: -0.3, conditionId: 'cond-m' }),
      ],
    }),
    2000,
  )
  assert.deepEqual(out.cues, ['profit'], 'pair merge emits one cue matching combined net PnL')
}

// 4. Cross-frame hedge-exit settlement: leg 1 closes while leg 2 is still open -> silent;
//    leg 2 closes next frame -> ONE combined profit cue, zero false loss cue
{
  const engine = new AlertSoundEngine()
  engine.evaluate(
    frame({
      positions: [
        pos({ id: 'p-up', direction: 'up', conditionId: 'cond-cross' }),
        pos({ id: 'p-dn', direction: 'down', conditionId: 'cond-cross' }),
      ],
    }),
    1000,
  )

  const leg1 = trade({ id: 'c1', direction: 'down', exitPrice: 0, netPnlUsd: -7, conditionId: 'cond-cross' })
  const f1 = engine.evaluate(
    frame({
      rows: [leg1],
      positions: [pos({ id: 'p-up', direction: 'up', conditionId: 'cond-cross' })],
    }),
    2000,
  )
  assert.deepEqual(f1.cues, [], 'first leg of hedged pair defers while opposite leg is still open')
  assert.equal(f1.nextFlushInMs, null, 'no grace countdown while opposite leg remains open')

  const leg2 = trade({ id: 'c2', direction: 'up', exitPrice: 1, netPnlUsd: 11, conditionId: 'cond-cross', exitTime: 1_700_000_300_500 })
  const f2 = engine.evaluate(
    frame({
      rows: [leg1, leg2],
      positions: [],
    }),
    2500,
  )
  assert.deepEqual(f2.cues, ['profit'], 'once second leg arrives, emits one combined profit cue')

  // Subsequent identical frame must not re-emit
  const f3 = engine.evaluate(frame({ rows: [leg1, leg2], positions: [] }), 3000)
  assert.deepEqual(f3.cues, [], 'already-emitted pair never replays')
}

// 5. Cross-frame orphan merge leg flushes after PAIR_SETTLE_GRACE_MS so it never stays silent forever
{
  const engine = new AlertSoundEngine()
  engine.evaluate(frame(), 1000)

  const orphan = trade({ id: 'o1', exitReason: 'merge', netPnlUsd: -2.5, conditionId: 'cond-orphan' })
  const f1 = engine.evaluate(frame({ rows: [orphan] }), 2000)
  assert.deepEqual(f1.cues, [], 'merge leg waits briefly for counterpart')
  assert.equal(f1.nextFlushInMs, PAIR_SETTLE_GRACE_MS)

  const f2 = engine.flushPending(2000 + PAIR_SETTLE_GRACE_MS)
  assert.deepEqual(f2.cues, ['loss'], 'orphan leg flushes with its true PnL after grace period')
  assert.equal(f2.nextFlushInMs, null)
}

// 6. Break-even close (0 net PnL) emits flat, never loss
{
  const engine = new AlertSoundEngine()
  engine.evaluate(frame(), 1000)

  const out = engine.evaluate(
    frame({
      rows: [
        trade({ id: 'b1', direction: 'up', netPnlUsd: 5, conditionId: 'cond-be' }),
        trade({ id: 'b2', direction: 'down', netPnlUsd: -5, conditionId: 'cond-be' }),
      ],
    }),
    2000,
  )
  assert.deepEqual(out.cues, ['flat'], 'break-even hedged pair emits flat cue instead of loss')
}

// 7. Plain single-leg stop_loss / take_profit emits immediately (0ms delay)
{
  const engine = new AlertSoundEngine()
  engine.evaluate(frame(), 1000)

  const out = engine.evaluate(
    frame({
      rows: [
        trade({ id: 's1', exitReason: 'stop_loss', netPnlUsd: -3.2, conditionId: 'cond-sl' }),
      ],
    }),
    2000,
  )
  assert.deepEqual(out.cues, ['loss'], 'ordinary single-leg stop_loss plays immediately')
  assert.equal(out.nextFlushInMs, null)
}

// 8. Scope switch clears pending buffer and re-primes silently
{
  const engine = new AlertSoundEngine()
  engine.evaluate(frame(), 1000)
  engine.evaluate(
    frame({
      rows: [trade({ id: 'p-old', exitReason: 'merge', netPnlUsd: 4, conditionId: 'cond-sw' })],
    }),
    2000,
  )
  const switched = engine.evaluate(
    frame({
      scopeKey: 'dry::acc2::polymarket',
      rows: [trade({ id: 'p-new', accountId: 'acc2', exitReason: 'stop_loss', netPnlUsd: -1 })],
    }),
    2100,
  )
  assert.deepEqual(switched.cues, [], 'scope switch re-primes silently')
  assert.equal(switched.nextFlushInMs, null, 'scope switch drops stale pending timers')
}

console.log('alert-sounds.check: PASS (8/8 scenarios)')
