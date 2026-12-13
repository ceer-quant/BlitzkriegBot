/**
 * E11 design-language self-audit — the「统一设计语言」验收, executable.
 *
 * The panel has a token vocabulary (gold primary, glass surfaces, label-micro
 * headers, stat-num figures, EmptyState/AlertBanner/Card primitives). This walk
 * over every page plus the shell pins three properties:
 *
 *   1. NO ad-hoc colors: a page may not hard-code a hex, rgb(), or Tailwind
 *      palette class (`text-red-500`) — color must come from the theme tokens
 *      (`--primary`, `text-up`, `bg-panel-2`, …), or the two themes diverge the
 *      moment one page is edited. Decorative `drop-shadow-…rgba(0,0,0,…)` is
 *      allowlisted: it is a shadow, not a surface color, and is identical in
 *      both themes.
 *   2. NO orphan styling: every page composes the shared kit (imports from
 *      `components/ui/`) and surfaces empty/error states through EmptyState /
 *      AlertBanner rather than hand-rolled prose.
 *   3. NO hand-rolled alert tint: an alert strip is `border-<tone>/N` +
 *      `bg-<tone>/N` + `text-<tone>` on one element — i.e. the AlertBanner
 *      recipe, copied into the page. Six such copies existed at different
 *      concentrations (`/35 /8` against the primitive's `/30 /10`), which is how
 *      the panel ended up with two reds for one meaning (#260). The kit owns the
 *      recipe; a page composes the primitive or a Badge variant instead.
 *   4. E8's layout vocabulary is still in use where it belongs (`glass`,
 *      `label-micro`, `rise-in`) — a page drifting off it breaks the 10-second
 *      information hierarchy the issue demands.
 *
 *   cd ui/webapp/webui && npm run check:design
 */
import assert from 'node:assert/strict'
import { existsSync, readdirSync, readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

const here = dirname(fileURLToPath(import.meta.url))
const read = (...p) => readFileSync(join(here, '..', ...p), 'utf8')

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

/** Shell + login + all pages = the 界面 of the issue (回测 included).
 * #381: settings is an IA shell + domain sub-pages — the split files walk the
 * same audit, and the shell counts as one of them. */
const FILES = [
  ['App.vue', 'src', 'App.vue'],
  ['LoginView', 'src', 'components', 'LoginView.vue'],
  ['Overview', 'src', 'pages', 'Overview.vue'],
  ['行情面板', 'src', 'pages', 'HftPage.vue'],
  // issue 717 面板瘦身：行情页拆出的组件面走同一设计语言审计。
  ['行情·网格', 'src', 'components', 'hft', 'PriceGrid.vue'],
  ['行情·盘口', 'src', 'components', 'hft', 'DepthCard.vue'],
  ['行情·K线', 'src', 'components', 'hft', 'KlineCard.vue'],
  ['行情·统计行', 'src', 'components', 'hft', 'StatsRow.vue'],
  ['行情·流水卡', 'src', 'components', 'hft', 'JournalCard.vue'],
  ['行情·三表', 'src', 'components', 'hft', 'TradesTables.vue'],
  ['回测', 'src', 'pages', 'BacktestPage.vue'],
  ['蓝图', 'src', 'pages', 'BlueprintPage.vue'],
  ['智能交易', 'src', 'pages', 'SmartTradingPage.vue'],
  ['策略', 'src', 'pages', 'Strategies.vue'],
  ['套利', 'src', 'pages', 'ArbitragePage.vue'],
  ['插件', 'src', 'pages', 'Plugins.vue'],
  ['设置壳', 'src', 'pages', 'SettingsPage.vue'],
  ['设置·通用', 'src', 'pages', 'settings', 'SettingsGeneral.vue'],
  ['设置·网关与网络', 'src', 'pages', 'settings', 'SettingsGateway.vue'],
  ['设置·版本与更新', 'src', 'pages', 'settings', 'SettingsVersion.vue'],
  ['设置·风控与策略', 'src', 'pages', 'settings', 'SettingsRisk.vue'],
  ['设置·风控读数', 'src', 'pages', 'settings', 'SettingsRiskLimits.vue'],
  ['设置·规则编辑器', 'src', 'pages', 'settings', 'PolicyRulesEditor.vue'],
  ['设置·通知告警', 'src', 'pages', 'settings', 'SettingsNotify.vue'],
].map(([name, ...p]) => ({ name, src: read(...p) }))

// Tailwind's palette, with and without a shade suffix: `text-red-500`,
// `bg-blue-300`, but NOT `text-up` / `bg-panel-2` / `text-muted-fg`.
const PALETTE =
  /(?:text|bg|border|ring|fill|stroke|shadow|from|to|via|decoration|outline|divide|accent|caret)-(?:black|white|slate|gray|zinc|neutral|stone|red|orange|amber|yellow|lime|green|emerald|teal|cyan|sky|blue|indigo|violet|purple|fuchsia|pink|rose)(?:-\d{2,3})?\b/

/** Bare hex/rgb color, anywhere outside a decorative drop-shadow. */
const RAW_COLOR = /(?:#[0-9a-fA-F]{3,8}\b|(?<!drop-shadow-\[[^\]]{0,80})\brgba?\()/

console.log('ad-hoc colors — token vocabulary only')

for (const f of FILES) {
  check(`${f.name}: no palette classes or raw colors`, () => {
    const palette = f.src.match(new RegExp(PALETTE, 'g'))
    assert.equal(palette, null, `palette classes: ${palette?.join(', ')}`)
    // Walk line by line so the allowlist can see the drop-shadow context.
    const offenders = f.src.split('\n').filter((line) => {
      if (!RAW_COLOR.test(line)) return false
      // A shadow is identical in both themes and reads as depth, not color.
      return !/drop-shadow-\[[^\]]*rgba?\(/.test(line)
    })
    assert.deepEqual(offenders, [], `raw color lines:\n${offenders.join('\n')}`)
  })
}

console.log('shared kit — no orphan styling')

for (const f of FILES) {
  const kits = [...f.src.matchAll(/from '(?:@\/|\.\.?\/)components\/(ui|charts)\//g)].map((m) => m[1])
  check(`${f.name}: composes the shared kit (≥2 ui imports)`, () => {
    // Shell-like surfaces compose PAGES instead (App renders one, the settings
    // shell renders domain sub-pages, the risk orchestrator composes two
    // cards) — the kit composition duty sits on the pages they render.
    const shellLike = ['App.vue', 'LoginView', '设置壳', '设置·风控与策略'].includes(f.name)
    assert.ok(shellLike || kits.length >= 2, `only ${kits.length} kit imports`)
  })
}

for (const f of FILES) {
  check(`${f.name}: states empty/loading via EmptyState or is exempt`, () => {
    // Exempt: the shell, the login gate, and the settings domain — the desk
    // has no tabular-data empty state; its "unavailable/loading" readings go
    // through AlertBanner (the rule below), before and after #381.
    const exempt = ['App.vue', 'LoginView'].includes(f.name) || f.name.startsWith('设置')
      // issue 717 拆出的纯读数卡面：K线卡只在 klineReady 时挂载（页面判定），
      // 统计行是四张常驻统计卡 —— 两者没有自己的数据空态；空态归
      // PriceGrid/JournalCard/TradesTables（各自在 FILES 里被审计）。
      || ['行情·K线', '行情·统计行'].includes(f.name)
    const hasEmpty = /EmptyState/.test(f.src)
    assert.ok(hasEmpty || exempt, 'page renders data but has no EmptyState usage')
  })
}

console.log('alert tint — the recipe lives in the kit, not in the page')

/**
 * A hand-rolled alert: ONE element whose class string carries a tone border, a
 * tone background and a tone text — `border-down/35 bg-down/8 text-down`. That
 * is AlertBanner's recipe copied into a page, and it is what let one meaning
 * acquire two concentrations (`/35 /8` beside the primitive's `/30 /10`, #260).
 *
 * The three parts must appear in a single quoted class literal, so the rule
 * cannot fire on the two shapes that legitimately live in pages:
 *   * a directional stat tile (`border-down/25 bg-down/8`) — a surface, no
 *     tone text on the box itself, and not an alert;
 *   * a token-coloured span (`text-down`) — text, not a surface.
 * Both are asserted below so the rule cannot silently grow teeth it did not have.
 */
const ALERT_TINT =
  /border-(up|down|primary|info|gold)\/\d+[^"']*bg-\1\/\d+[^"']*text-\1(?![\w-])/g

for (const f of FILES) {
  check(`${f.name}: no hand-rolled alert tint (use AlertBanner / Badge)`, () => {
    const offenders = f.src
      .split('\n')
      .map((line, i) => [i + 1, line.match(ALERT_TINT)])
      .filter(([, m]) => m)
      .map(([n, m]) => `${f.name}:${n} ${m.join(', ')}`)
    assert.deepEqual(
      offenders,
      [],
      `hand-rolled alert tint — compose AlertBanner or a Badge variant instead:\n${offenders.join('\n')}`,
    )
  })
}

// The rule above must not be the only reason a page has no alert tint: the
// primitive has to actually be the thing that replaced it. Shell-like surfaces
// (the app shell, the login gate, the settings IA shell and its orchestrator)
// compose pages instead; the settings domain (通用) surfaces its readings
// through Badges/AlertBanner on the cards that own them.
// issue 717 拆出的行情组件面不各自持告警条：告警（feed 过期/内核退出/
// 指令反馈）语义归页面 round bar 与 feed 区（HftPage 仍被审计）；组件面
// 的非数据态走 EmptyState（上面那条已钉）。
// 设置·执行策略 是纯卡片壳（CardHeader + 描述 + `#rules` 槽），自身没有
// 任何告警状态：规则编辑器的非法输入上抛 `invalid`、保存失败上抛 `save`，
// 都由编排壳 SettingsRisk 的唯一 AlertBanner 呈现。原先进回执横幅是唯一
// 的 AlertBanner，2026-11-17 操作者指令删除「已保存」回执后本卡不再持有
// 告警面 —— 豁免的是「壳不持告警」这一事实，不是放宽告警必须走原语的规则。
// 设置·规则编辑器与设置·风控与策略同理：规则编辑器把校验/内核错误经 invalid
// 上抛，由页面壳顶部的 AlertBanner 统一呈现，自身不持告警状态。
for (const f of FILES.filter((f) => !['App.vue', 'LoginView', '设置壳', '设置·风控与策略', '设置·通用', '设置·规则编辑器'].includes(f.name) && !f.name.startsWith('行情·'))) {
  check(`${f.name}: surfaces its alerts through the AlertBanner primitive`, () => {
    assert.ok(/<AlertBanner/.test(f.src), 'no AlertBanner usage')
  })
}

// Guard the rule's own edges: a directional tile and a tone-coloured span are
// not alerts, and a rule that started failing on them would be a false positive
// that gets allowlisted instead of fixed.
check('the alert-tint rule does not fire on a tile or a bare tone span', () => {
  const tile = `<div class="rounded-md border border-down/25 bg-down/8 px-2.5 py-2">`
  const span = `<span class="stat-num text-[15px] text-down">`
  const alert = `<div class="rounded-md border border-down/35 bg-down/8 text-down">`
  assert.equal(tile.match(ALERT_TINT), null, 'a directional tile is not an alert')
  assert.equal(span.match(ALERT_TINT), null, 'a tone span is not an alert')
  assert.notEqual(alert.match(ALERT_TINT), null, 'the rule must still catch a real alert')
})

console.log('E8 vocabulary still in use')

// Per-page, the vocabulary every data page shares. #381 split the settings
// desk into domain cards: the E8 header/figure vocabulary was calibrated on
// the WHOLE page and now distributes by card (the gateway card owns the
// rolling figures, the risk cards own the micro-labels), so the desk files
// are exempt as a domain — the data pages are not.
for (const f of FILES.filter((f) => !['LoginView', 'App.vue'].includes(f.name) && !f.name.startsWith('设置'))) {
  check(`${f.name}: surfaces via glass or the Card primitive`, () => {
    // 行情·三表是页内 dense Card 的表体碎片（Card 由页面持有）—— 豁免。
    const exempt = f.name === '行情·三表'
    assert.ok(exempt || /glass|<Card/.test(f.src), 'neither glass nor Card')
  })
  check(`${f.name}: uses the micro-label header style`, () => {
    // 行情·网格是纯瓦片网格、行情·盘口的标签在 CardHeader（label 形参），
    // 页内没有裸 label-micro —— 瓦片/图表卡面豁免（统计行/流水卡/三表仍钉）。
    const exempt = ['行情·网格', '行情·盘口', '行情·K线'].includes(f.name)
    assert.ok(exempt || /label-micro/.test(f.src), 'no label-micro')
  })
  check(`${f.name}: figures use stat-num / RollingNumber`, () => {
    // 行情·K线只嵌图表（无数字位）—— 数字位在统计行/三表/流水卡，仍被钉。
    const exempt = f.name === '行情·K线'
    assert.ok(exempt || /stat-num|RollingNumber/.test(f.src), 'no figure vocabulary')
  })
}

// Panel-wide: the entrance motion is part of the identity, not a per-page duty.
check('entrance motion (rise-in) is alive across the panel', () => {
  const users = FILES.filter((f) => /rise-in/.test(f.src)).length
  assert.ok(users >= 4, `only ${users} surfaces use rise-in`)
})

console.log('global tokens — the theme contract is real')

check('styles carry the token palette the pages consume', () => {
  const styles = read('src', 'styles', 'theme.css')
  for (const token of ['--primary', '--panel', '--line', '--up', '--down']) {
    assert.ok(styles.includes(token), `missing ${token} in styles/theme.css`)
  }
})

console.log('component library — unified control height, mobile header wrap & modal safety')

check('form controls (Button/Input/Select/SegmentedControl) share h-8 (sm) and h-9 (default)', () => {
  const controls = [
    ['Button', read('src', 'components', 'ui', 'button', 'index.ts')],
    ['Input', read('src', 'components', 'ui', 'input', 'Input.vue')],
    ['Select', read('src', 'components', 'ui', 'select', 'Select.vue')],
    ['SegmentedControl', read('src', 'components', 'ui', 'segmented', 'SegmentedControl.vue')],
  ]
  for (const [name, src] of controls) {
    assert.ok(/\bh-8\b/.test(src), `${name} missing sm height h-8 (32px)`)
    assert.ok(/\bh-9\b/.test(src), `${name} missing default height h-9 (36px)`)
  }
})

check('CardHeader wraps cleanly on mobile without shrink-0 overflow', () => {
  const header = read('src', 'components', 'ui', 'card', 'CardHeader.vue')
  assert.ok(/<header[^>]*flex-wrap/.test(header), 'CardHeader <header> must allow flex-wrap on narrow screens')
})

check('modal dialogs keep backdrop non-dismissible to prevent accidental form loss', () => {
  const modals = [
    ['AddAccountDialog', read('src', 'components', 'AddAccountDialog.vue')],
    ['CreateArbDialog', read('src', 'components', 'CreateArbDialog.vue')],
    ['CreateStrategyDialog', read('src', 'components', 'strategies', 'CreateStrategyDialog.vue')],
    ['ConfirmWordDialog', read('src', 'components', 'ui', 'confirm', 'ConfirmWordDialog.vue')],
    ['ConfirmDialog', read('src', 'components', 'ui', 'confirm', 'ConfirmDialog.vue')],
  ]
  for (const [name, src] of modals) {
    assert.ok(!/@click\.self=/.test(src), `${name} must not dismiss on backdrop click.self`)
  }
})

console.log('iconography — zero raw Unicode emoji; Fluent 3D icons backed by local SVGs')

function walkSrc(dir, out = []) {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = join(dir, entry.name)
    if (entry.isDirectory()) walkSrc(full, out)
    else if (/\.(vue|ts|css)$/.test(entry.name)) out.push(full)
  }
  return out
}

const srcRoot = join(here, '..', 'src')
const allSrcFiles = walkSrc(srcRoot)

check('zero Unicode emoji across webui/src (use Microsoft Fluent 3D icons via @/components/ui/icons instead)', () => {
  const EMOJI_RE = /[\u{1F300}-\u{1FAFF}\u{2600}-\u{26FF}\u{23E9}-\u{23FA}\u{2B50}\u{FE0F}]/u
  const offenders = []
  for (const file of allSrcFiles) {
    const lines = readFileSync(file, 'utf8').split('\n')
    lines.forEach((line, idx) => {
      if (EMOJI_RE.test(line)) {
        offenders.push(`${file.slice(srcRoot.length + 1)}:${idx + 1}: ${line.trim().slice(0, 80)}`)
      }
    })
  }
  assert.deepEqual(offenders, [], `Unicode emoji found:\n${offenders.join('\n')}`)
})

check('every Microsoft Fluent 3D icon slug in icons/index.ts exists in public/icons/fluent/', () => {
  const iconIndex = read('src', 'components', 'ui', 'icons', 'index.ts')
  const slugs = [...iconIndex.matchAll(/createFluentIcon\('([^']+)'/g)].map((m) => m[1])
  assert.ok(slugs.length > 0, 'no Fluent 3D icons registered in icons/index.ts')
  const missing = slugs.filter((s) => !existsSync(join(here, '..', 'public', 'icons', 'fluent', `${s}.svg`)))
  assert.deepEqual(missing, [], `missing local Microsoft Fluent 3D SVGs: ${missing.join(', ')}`)
})

console.log(failures === 0 ? '\nRESULT: PASS' : `\nRESULT: FAIL (${failures})`)
process.exit(failures === 0 ? 0 : 1)
