import { request } from './core.ts'

export type SlowMmPreset =
  | 'conservative_high_latency'
  | 'balanced_mid_latency'
  | 'reward_harvester'

export type SlowMmPullReason =
  | 'regime_trend_shock'
  | 'expiry_gamma_shield'
  | 'dead_man_rtt_exceeded'
  | 'toxicity_cooldown'
  | 'invalid_book'

export interface SlowMmConfigDoc {
  preset: SlowMmPreset
  minHalfSpread: number
  maxHalfSpread: number
  latencyCushionK: number
  gamma: number
  requoteDeadband: number
  maxQuoteTtlMs: number
  baseOrderShares: number
  maxInventoryShares: number
  expiryCutoffSec: number
  deadManRttMs: number
  estMakerRebatePerShareUsd: number
  toxicityMarkoutFloor: number
  toxicityCooldownMs: number
}

export interface SlowMmMarketRowDoc {
  asset: string
  tokenId: string
  lastTsMs: number
  marketBid: number
  marketAsk: number
  quoteBid: number | null
  quoteAsk: number | null
  halfSpread: number
  sigma1s: number
  pullReason: SlowMmPullReason | null
  inventoryShares: number
  totalTicks: number
  quotesSubmitted: number
  quotesCancelled: number
  postOnlyRejects: number
  totalFills: number
  inFlightAdverseFills: number
  realizedAndMtmPnlUsd: number
  estMakerRebateUsd: number
  netEvWithRebateUsd: number
  meanMarkout5sCents: number
  meanMarkout30sCents: number
  toxicityMultiplier: number
  goNoGoPassed: boolean
}

export interface SlowMmStatusDoc {
  phase: string
  liveEntriesAllowed?: boolean
  enabled: boolean
  simulatedRttMs: number
  startedAtMs: number
  elapsedSec: number
  regime: string
  config: SlowMmConfigDoc
  activeMarkets: number
  totalTicks: number
  quotesSubmitted: number
  quotesCancelled: number
  postOnlyRejects: number
  totalFills: number
  inFlightAdverseFills: number
  netInventoryShares: number
  grossInventoryShares: number
  realizedAndMtmPnlUsd: number
  estMakerRebateUsd: number
  netEvWithRebateUsd: number
  meanMarkout5sCents: number
  meanMarkout30sCents: number
  rttP50Ms: number
  rttP95Ms: number
  goNoGoPassed: boolean
  goNoGoSummary: string
  markets: SlowMmMarketRowDoc[]
  error?: string
}

export interface SlowMmConfigPatchBody {
  enabled?: boolean
  liveEntriesAllowed?: boolean
  preset?: SlowMmPreset
  simulatedRttMs?: number
  minHalfSpread?: number
  latencyCushionK?: number
  requoteDeadband?: number
  baseOrderShares?: number
  maxInventoryShares?: number
  expiryCutoffSec?: number
  deadManRttMs?: number
}

export const slowMmApi = {
  slowMmStatus: () => request<SlowMmStatusDoc>('/slow-mm/status'),
  slowMmSetConfig: (body: SlowMmConfigPatchBody) =>
    request<SlowMmStatusDoc>('/slow-mm/config', {
      method: 'POST',
      body: JSON.stringify(body),
    }),
  slowMmReset: () =>
    request<SlowMmStatusDoc>('/slow-mm/reset', {
      method: 'POST',
      body: JSON.stringify({}),
    }),
}
