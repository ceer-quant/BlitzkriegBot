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
  assets: string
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
  longOnlyInventory: boolean
}

export interface SlowMmLivePositionDoc {
  accountId: string
  strategy: string
  asset: string
  tokenId: string
  direction: string
  shares: number
  entryPrice: number
  currentPrice: number
  costUsd: number
  unrealizedPnlUsd: number
  enteredAtMs: number
}

export interface SlowMmLiveOrderDoc {
  orderId: string
  accountId: string
  strategy: string
  asset: string
  tokenId: string
  side: 'BUY' | 'SELL' | string
  direction: string
  price: number
  size: number
  filledSize: number
  status: string
  submittedAtMs: number
}

export interface SlowMmLiveSummaryDoc {
  strategyEnabled: boolean
  deadManTriggered: boolean
  trendShockActive: boolean
  measuredRttSamples: number
  measuredRttP50Ms: number
  measuredRttP95Ms: number
  openPositionsCount: number
  restingOrdersCount: number
  openNotionalUsd: number
  restingBuyNotionalUsd: number
  liveRealizedPnlUsd: number
  liveClosedTrades: number
  liveWins: number
  liveLosses: number
  bulkheadEnabled: boolean
  bulkheadAllocationPct: number
  bulkheadCapUsd: number
  bulkheadUsedUsd: number
  bulkheadRealizedPnlUsd: number
  bulkheadMaxLossUsd: number
  bulkheadHalted: boolean
  lastPullReason: string | null
  lastPullCancelledCount: number
  lastPullAtMs: number
  openPositions: SlowMmLivePositionDoc[]
  restingOrders: SlowMmLiveOrderDoc[]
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
  live?: SlowMmLiveSummaryDoc
  error?: string
}

export interface SlowMmConfigPatchBody {
  enabled?: boolean
  liveEntriesAllowed?: boolean
  preset?: SlowMmPreset
  assets?: string
  simulatedRttMs?: number
  minHalfSpread?: number
  latencyCushionK?: number
  requoteDeadband?: number
  baseOrderShares?: number
  maxInventoryShares?: number
  expiryCutoffSec?: number
  deadManRttMs?: number
  longOnlyInventory?: boolean
  pullQuotes?: boolean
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
