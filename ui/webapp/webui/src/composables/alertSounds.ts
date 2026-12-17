/**
 * Alert sounds — ported from ui/hft.html (Web Audio API, no asset files).
 * One context + master gain + compressor; six cues:
 *
 *   ding   880→1760Hz sine sweep          风控恢复 / 通用确认
 *   dang   220→110Hz sine sweep           亏损单笔 / 对冲净亏
 *   flat   440Hz neutral sine pulse       保本平仓 / 对冲打平
 *   profit C5-E5-G5-C6 triangle arpeggio  盈利单笔 / 对冲净盈
 *   order  880→1320Hz square blip         新开仓
 *   wuwu   400/600Hz saw+square siren     风控熔断
 *
 * Browsers suspend an AudioContext until a user gesture (and may re-suspend
 * after background tab sleep). While suspended, cues are dropped rather than
 * queued so resuming never unleashes a delayed burst of stacked sounds.
 */
import { useTheme } from '../lib/theme'

let ctx: AudioContext | null = null
let master: GainNode | null = null

function enabled(): boolean {
  return useTheme().sound.value
}

function getCtx(): AudioContext | null {
  if (typeof window === 'undefined') return null
  if (!ctx) {
    const AC =
      window.AudioContext ??
      (window as unknown as { webkitAudioContext?: typeof AudioContext }).webkitAudioContext
    if (!AC) return null
    try {
      ctx = new AC()
      master = ctx.createGain()
      master.gain.value = 4
      const comp = ctx.createDynamicsCompressor()
      comp.threshold.value = -10
      comp.knee.value = 10
      comp.ratio.value = 12
      comp.attack.value = 0.003
      comp.release.value = 0.25
      master.connect(comp)
      comp.connect(ctx.destination)
    } catch {
      return null
    }
  }
  if (ctx.state === 'suspended') {
    ctx.resume().catch(() => {})
  }
  return ctx
}

/** Return the running AudioContext, or null if muted / still suspended. */
function readyCtx(): AudioContext | null {
  if (!enabled()) return null
  const c = getCtx()
  if (!c || !master || c.state !== 'running') return null
  return c
}

function osc(
  type: OscillatorType,
  freq: number,
  gain: number,
  dur: number,
  up = true,
  delaySec = 0,
): void {
  const c = readyCtx()
  if (!c || !master) return
  const o = c.createOscillator()
  const g = c.createGain()
  o.connect(g)
  g.connect(master)
  o.type = type
  const t = c.currentTime + Math.max(0, delaySec)
  o.frequency.setValueAtTime(freq, t)
  o.frequency.exponentialRampToValueAtTime(up ? freq * 2 : freq / 2, t + dur * (up ? 0.2 : 0.3))
  g.gain.setValueAtTime(gain, t)
  g.gain.exponentialRampToValueAtTime(0.01, t + dur)
  o.start(t)
  o.stop(t + dur)
}

export function playDing(delaySec = 0): void {
  osc('sine', 880, 0.3, 0.3, true, delaySec)
}

export function playDang(delaySec = 0): void {
  osc('sine', 220, 0.4, 0.5, false, delaySec)
}

/** Neutral short chime for break-even (0 net PnL) closes instead of a loss tone. */
export function playFlat(delaySec = 0): void {
  const c = readyCtx()
  if (!c || !master) return
  const o = c.createOscillator()
  const g = c.createGain()
  o.connect(g)
  g.connect(master)
  o.type = 'sine'
  const t = c.currentTime + Math.max(0, delaySec)
  o.frequency.setValueAtTime(440, t)
  g.gain.setValueAtTime(0.0001, t)
  g.gain.exponentialRampToValueAtTime(0.22, t + 0.015)
  g.gain.exponentialRampToValueAtTime(0.01, t + 0.18)
  o.start(t)
  o.stop(t + 0.2)
}

export function playProfit(delaySec = 0): void {
  const c = readyCtx()
  if (!c || !master) return
  const base = c.currentTime + Math.max(0, delaySec)
  // C5 → E5 → G5 → C6, 90ms apart
  ;[523.25, 659.25, 783.99, 1046.5].forEach((freq, i) => {
    const o = c.createOscillator()
    const g = c.createGain()
    o.connect(g)
    g.connect(master!)
    o.type = 'triangle'
    const t = base + i * 0.09
    o.frequency.setValueAtTime(freq, t)
    g.gain.setValueAtTime(0.0001, t)
    g.gain.exponentialRampToValueAtTime(0.32, t + 0.02)
    g.gain.exponentialRampToValueAtTime(0.01, t + 0.35)
    o.start(t)
    o.stop(t + 0.4)
  })
}

export function playOrder(delaySec = 0): void {
  osc('square', 880, 0.18, 0.13, true, delaySec)
}

export function playWuwu(delaySec = 0): void {
  const c = readyCtx()
  if (!c || !master) return
  // 0.8s siren: sawtooth 400↔600Hz against square 300↔500Hz
  const o1 = c.createOscillator()
  const o2 = c.createOscillator()
  const g = c.createGain()
  o1.connect(g)
  o2.connect(g)
  g.connect(master)
  o1.type = 'sawtooth'
  o2.type = 'square'
  const t = c.currentTime + Math.max(0, delaySec)
  o1.frequency.setValueAtTime(400, t)
  o2.frequency.setValueAtTime(300, t)
  for (let i = 1; i <= 4; i++) {
    const at = t + i * 0.2
    const hi = i % 2 === 1
    o1.frequency.linearRampToValueAtTime(hi ? 600 : 400, at)
    o2.frequency.linearRampToValueAtTime(hi ? 500 : 300, at)
  }
  g.gain.setValueAtTime(0.2, t)
  g.gain.linearRampToValueAtTime(0.01, t + 0.85)
  o1.start(t)
  o2.start(t)
  o1.stop(t + 0.85)
  o2.stop(t + 0.85)
}

/** Unlock/resume the audio context on user gestures (including after tab sleep). */
export function primeAudioOnFirstGesture(): void {
  if (typeof window === 'undefined') return
  const unlock = () => {
    if (!ctx || ctx.state === 'suspended') {
      getCtx()
    }
  }
  window.addEventListener('pointerdown', unlock, { passive: true })
  window.addEventListener('keydown', unlock, { passive: true })
}
