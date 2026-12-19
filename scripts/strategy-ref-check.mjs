#!/usr/bin/env node
/**
 * Static gate: verify every Lua strategy package referenced by integration
 * tests or active gate scripts still exists in `user_layer/strategies_lua/`.
 *
 * Prevents pruning or renaming a strategy package without updating tests or
 * check scripts that load it.
 *
 * Usage:
 *   node scripts/strategy-ref-check.mjs              # scan repo
 *   node scripts/strategy-ref-check.mjs --self-test  # verify detector teeth
 */

import { existsSync, readdirSync, readFileSync } from 'fs';
import { join, relative } from 'path';

const ROOT = process.cwd();
const LIVE_LUA_DIR = join(ROOT, 'user_layer', 'strategies_lua');
const TESTS_DIR = join(ROOT, 'core', 'blitzkrieg_core', 'tests');
const SCRIPTS_DIR = join(ROOT, 'scripts');

/** Return the set of valid Lua strategy package names under a directory. */
export function discoverLuaPackages(luaDir) {
  const names = new Set();
  if (!existsSync(luaDir)) return names;
  for (const entry of readdirSync(luaDir, { withFileTypes: true })) {
    if (!entry.isDirectory()) continue;
    if (existsSync(join(luaDir, entry.name, 'manifest.json'))) {
      names.add(entry.name);
    }
  }
  return names;
}

function stripRustLineComment(line) {
  const idx = line.indexOf('//');
  return idx >= 0 ? line.slice(0, idx) : line;
}

/**
 * Extract strategy package names loaded from `user_layer/strategies_lua` in a
 * Rust integration test file.
 */
export function extractRustTestStrategyRefs(content, fileLabel = '<test>') {
  const refs = [];
  const lines = content.split('\n');
  const usesLiveLuaDir = content.includes('user_layer/strategies_lua');

  for (let i = 0; i < lines.length; i += 1) {
    const lineNo = i + 1;
    const code = stripRustLineComment(lines[i]);
    if (!code.trim()) continue;

    // Direct path reference: user_layer/strategies_lua/<pkg>
    for (const m of code.matchAll(/user_layer\/strategies_lua\/([a-z0-9_]+)/g)) {
      const name = m[1];
      if (name === 'common') continue;
      refs.push({ file: fileLabel, line: lineNo, name, kind: 'path' });
    }

    // Helper calls inside tests that anchor on `user_layer/strategies_lua`
    if (usesLiveLuaDir) {
      for (const m of code.matchAll(/\b(?:load_adapter|strategy_dir)\(\s*"([a-z0-9_]+)"\s*\)/g)) {
        refs.push({ file: fileLabel, line: lineNo, name: m[1], kind: 'helper' });
      }
    }
  }

  // Also inspect string-array loops passed directly to `load_adapter(name)`
  // when the file anchors on `user_layer/strategies_lua`.
  if (usesLiveLuaDir && /for\s+\w+\s+in\s+\[/.test(content)) {
    for (const block of content.matchAll(/for\s+(\w+)\s+in\s+\[([\s\S]*?)\]\s*\{([\s\S]*?)\n\s*\}/g)) {
      const loopVar = block[1];
      const listBody = block[2];
      const loopBody = block[3];
      if (!new RegExp(`\\b(?:load_adapter|strategy_dir)\\(\\s*${loopVar}\\s*\\)`).test(loopBody)) {
        continue;
      }
      const prefixLines = content.slice(0, block.index).split('\n').length;
      for (const item of listBody.matchAll(/"([a-z0-9_]+)"/g)) {
        refs.push({ file: fileLabel, line: prefixLines, name: item[1], kind: 'loop' });
      }
    }
  }

  return refs;
}

/**
 * Extract live `user_layer/strategies_lua` strategy references from active
 * check scripts (`scripts/*-check.mjs`).
 */
export function extractGateScriptStrategyRefs(content, fileLabel = '<script>') {
  const refs = [];
  const anchorsLiveLua =
    content.includes("'user_layer', 'strategies_lua'") ||
    content.includes('"user_layer", "strategies_lua"') ||
    content.includes('user_layer/strategies_lua');
  if (!anchorsLiveLua) return refs;

  const lines = content.split('\n');
  for (let i = 0; i < lines.length; i += 1) {
    const lineNo = i + 1;
    const raw = lines[i];
    const trimmed = raw.trim();
    if (trimmed.startsWith('//') || trimmed.startsWith('*')) continue;

    for (const m of raw.matchAll(/user_layer\/strategies_lua\/([a-z0-9_]+)/g)) {
      if (m[1] === 'common') continue;
      refs.push({ file: fileLabel, line: lineNo, name: m[1], kind: 'script-path' });
    }
    const constMatch = raw.match(/\bconst\s+STRATEGY\s*=\s*['"]([a-z0-9_]+)['"]/);
    if (constMatch) {
      refs.push({ file: fileLabel, line: lineNo, name: constMatch[1], kind: 'script-const' });
    }
  }
  return refs;
}

function walkRsFiles(dir, out = []) {
  if (!existsSync(dir)) return out;
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = join(dir, entry.name);
    if (entry.isDirectory()) {
      walkRsFiles(full, out);
    } else if (entry.name.endsWith('.rs')) {
      out.push(full);
    }
  }
  return out;
}

function checkReferences(refs, livePackages) {
  const missing = [];
  const seen = new Set();
  for (const r of refs) {
    if (livePackages.has(r.name)) continue;
    const key = `${r.file}:${r.line}:${r.name}`;
    if (seen.has(key)) continue;
    seen.add(key);
    missing.push(r);
  }
  return missing;
}

function selfTest() {
  const live = new Set(['vol_squeeze_5m_maker', 'elevated_vol_breakout_maker']);
  let failed = 0;
  const assert = (cond, label) => {
    if (!cond) {
      failed += 1;
      console.error(`  FAIL ${label}`);
    } else {
      console.log(`  ok   ${label}`);
    }
  };

  const goodRs = `
    fn strategy_dir(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../user_layer/strategies_lua").join(name)
    }
    fn t() { let _ = load_adapter("vol_squeeze_5m_maker"); }
  `;
  assert(
    checkReferences(extractRustTestStrategyRefs(goodRs, 'good.rs'), live).length === 0,
    'valid load_adapter ref passes',
  );

  const badRs = `
    fn strategy_dir(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../user_layer/strategies_lua").join(name)
    }
    fn t() {
        let _ = load_adapter("beta_diverge_5m_maker");
        for name in ["elevated_vol_breakout_maker", "mined_mid_spot_accel"] {
            let _ = load_adapter(name);
        }
    }
  `;
  const badRsMiss = checkReferences(extractRustTestStrategyRefs(badRs, 'bad.rs'), live);
  assert(
    badRsMiss.some((m) => m.name === 'beta_diverge_5m_maker') &&
      badRsMiss.some((m) => m.name === 'mined_mid_spot_accel'),
    'dangling helper and loop strategy refs are caught',
  );

  const badPathRs = `
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../user_layer/strategies_lua/mid_snapback_5m_maker");
  `;
  const badPathMiss = checkReferences(extractRustTestStrategyRefs(badPathRs, 'path.rs'), live);
  assert(
    badPathMiss.length === 1 && badPathMiss[0].name === 'mid_snapback_5m_maker',
    'dangling user_layer/strategies_lua/<pkg> path is caught',
  );

  const fixtureOnlyRs = `
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/strategies_lua/spread_arb");
    let _ = load_adapter("spread_arb");
  `;
  assert(
    checkReferences(extractRustTestStrategyRefs(fixtureOnlyRs, 'fixture.rs'), live).length === 0,
    'fixture-only test file is not flagged',
  );

  const badScript = `
    const LUA_DIR = join(ROOT, 'user_layer', 'strategies_lua');
    const STRATEGY = 'spread_arb';
  `;
  const badScriptMiss = checkReferences(extractGateScriptStrategyRefs(badScript, 'gate.mjs'), live);
  assert(
    badScriptMiss.length === 1 && badScriptMiss[0].name === 'spread_arb',
    'dangling STRATEGY const in gate script is caught',
  );

  if (failed > 0) {
    console.error(`\nstrategy-ref-check self-test: ${failed} failed`);
    process.exit(1);
  }
  console.log('\nstrategy-ref-check self-test: 5 fixtures passed');
}

function main() {
  if (process.argv.includes('--self-test')) return selfTest();

  const live = discoverLuaPackages(LIVE_LUA_DIR);
  if (live.size === 0) {
    console.error(`strategy-ref-check: no live Lua packages found under ${LIVE_LUA_DIR}`);
    process.exit(1);
  }

  const allRefs = [];
  const rsFiles = walkRsFiles(TESTS_DIR);
  for (const f of rsFiles) {
    const rel = relative(ROOT, f);
    allRefs.push(...extractRustTestStrategyRefs(readFileSync(f, 'utf8'), rel));
  }

  const gateScripts = readdirSync(SCRIPTS_DIR)
    .filter((f) => f.endsWith('-check.mjs') && f !== 'strategy-ref-check.mjs')
    .map((f) => join(SCRIPTS_DIR, f));
  for (const f of gateScripts) {
    const rel = relative(ROOT, f);
    allRefs.push(...extractGateScriptStrategyRefs(readFileSync(f, 'utf8'), rel));
  }

  const missing = checkReferences(allRefs, live);
  if (missing.length > 0) {
    console.error('strategy-ref-check: FAIL — dangling Lua strategy package reference(s):');
    for (const m of missing) {
      console.error(`  ${m.file}:${m.line} references missing strategy \`${m.name}\` (${m.kind})`);
    }
    console.error(`  live packages (${live.size}): ${[...live].sort().join(', ')}`);
    process.exit(1);
  }

  console.log(
    `strategy-ref-check: PASS — ${allRefs.length} reference(s) across ${rsFiles.length} test file(s) and ${gateScripts.length} gate script(s) all resolve to ${live.size} live Lua package(s)`,
  );
}

main();
