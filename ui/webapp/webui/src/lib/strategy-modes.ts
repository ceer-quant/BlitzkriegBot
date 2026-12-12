/**
 * 模式专属策略分类唯一真源（与 Rust 内核 `StrategyCategory::classify` 同源）。
 *
 * 架构边界：
 * - 套利模式（Arbitrage）：`cross_venue_arb`、`*_arb`、`flash_arb`、`spread_arb` 或带 `arbActivePairs` 读数的策略
 * - 对冲模式（Hedge）：`pair_*`、`hedge_*`、`single_leg_pair`、`postonly_pair`、`maker_pair`
 * - 做市模式（Market-Making）：`*market_maker*`、`slow_mm*`、`*_mm_*`、`*_mm`
 *
 * 以上模式专属策略完全归属各自模式页管理，绝不泄露进普通策略库的列表、开关、计数或自动路由推荐中。
 */

export const ARB_STRATEGY = 'cross_venue_arb'

export function isArbitrageStrategy(name: string, arbActivePairs?: number): boolean {
  if (arbActivePairs !== undefined) return true
  const lower = name.trim().toLowerCase()
  return (
    lower === ARB_STRATEGY ||
    lower.includes('_arb') ||
    lower === 'flash_arb' ||
    lower === 'spread_arb'
  )
}

export function isHedgeStrategy(name: string): boolean {
  const lower = name.trim().toLowerCase()
  return (
    lower.startsWith('pair_') ||
    lower.startsWith('hedge_') ||
    lower === 'single_leg_pair' ||
    lower === 'postonly_pair' ||
    lower === 'maker_pair'
  )
}

export function isMarketMakingStrategy(name: string): boolean {
  const lower = name.trim().toLowerCase()
  return (
    lower.includes('market_maker') ||
    lower.startsWith('slow_mm') ||
    lower.includes('_mm_') ||
    lower.endsWith('_mm')
  )
}

export function isModeOwnedStrategy(name: string, arbActivePairs?: number): boolean {
  return (
    isArbitrageStrategy(name, arbActivePairs) ||
    isHedgeStrategy(name) ||
    isMarketMakingStrategy(name)
  )
}

export function isOrdinaryStrategy(name: string, arbActivePairs?: number): boolean {
  return !isModeOwnedStrategy(name, arbActivePairs)
}
