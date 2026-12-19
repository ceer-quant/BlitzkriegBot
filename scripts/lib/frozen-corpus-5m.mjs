/**
 * Frozen 5-minute L2 + spot replay corpus for exit-economics verification.
 *
 * Four 30-minute slices (each with 5-minute lead-in, top-3 book levels, pure
 * 300s round family + matching tokens + spot ticks) captured from live
 * Polymarket 5m markets on 2026-12-18/19 and pinned by uncompressed sha256.
 *
 * A corpus file whose bytes do not hash to its pin is a refusal (exit 2),
 * never a warning.
 */
import { createHash } from 'crypto';
import { existsSync, mkdtempSync, readFileSync, writeFileSync } from 'fs';
import { gunzipSync } from 'zlib';
import { join } from 'path';
import { tmpdir } from 'os';

/** Lead-in before the window: warms the replayed 5m rounds and spot/book buffers. */
export const LEAD_MS = 5 * 60 * 1000;
/** Window length replayed. */
export const SPAN_MS = 30 * 60 * 1000;
/** Book levels kept per side. */
export const TOP_LEVELS = 3;
/** Where the committed 5m corpus lives, relative to the repo root. */
export const CORPUS_REL_DIR = join('docs', 'reports', 'data', 'exit-economics-5m');

/**
 * The frozen 5m windows. `sha256` is over the DECOMPRESSED jsonl.
 * Spans four distinct UTC sessions (three positive-PnL windows and one adverse
 * window for vol_squeeze_5m_maker) so exit-reachability regressions are caught
 * across both favorable and adverse 5m regimes.
 */
export const WINDOWS = [
  {
    name: '5m-20261218T2100Z',
    at: '2026-12-18T21:00:00Z',
    regime: 'favorable',
    basis: '2026-12-18 21:00Z 30m 5m-L2 slice (vol_squeeze_5m_maker: 6 closes, +$2.5922)',
    sha256: '5bea3aeef73a8bff858eeec0f9cde70780a436908026cd7c45654fb3bf17b5ee',
  },
  {
    name: '5m-20261219T0000Z',
    at: '2026-12-19T00:00:00Z',
    regime: 'favorable',
    basis: '2026-12-19 00:00Z 30m 5m-L2 slice (vol_squeeze_5m_maker: 4 closes, +$2.6656)',
    sha256: 'e94a18f89e5a2580587cd295666b17cb72a2b742e9985b78b5fc28ee4ead8813',
  },
  {
    name: '5m-20261219T0200Z',
    at: '2026-12-19T02:00:00Z',
    regime: 'adverse',
    basis: '2026-12-19 02:00Z 30m 5m-L2 slice (vol_squeeze_5m_maker: 8 closes, -$2.5187)',
    sha256: '01a66c17200de9cbd8a5f0b88b6aadfb80be25fd07f14e49a0588bc088a4fea6',
  },
  {
    name: '5m-20261219T0500Z',
    at: '2026-12-19T05:00:00Z',
    regime: 'favorable',
    basis: '2026-12-19 05:00Z 30m 5m-L2 slice (vol_squeeze_5m_maker: 7 closes, +$4.9002)',
    sha256: 'd530620f243dbd2f3da5b014c4e8c5061ea54be6a859a7473dc0ad778ee8cbc5',
  },
];

/** Path of one committed 5m corpus file, from the repo root. */
export function corpusPath(root, w) {
  return join(root, CORPUS_REL_DIR, `${w.name}.jsonl.gz`);
}

/**
 * Verify the committed file against its sha256 pin and write the decompressed
 * jsonl to a scratch dir. Exits 2 on missing file or hash mismatch.
 */
export function materialize(root, w) {
  const gz = corpusPath(root, w);
  if (!existsSync(gz)) {
    console.error(`missing 5m corpus ${gz}`);
    process.exit(2);
  }
  const buf = gunzipSync(readFileSync(gz));
  const sha = createHash('sha256').update(buf).digest('hex');
  if (sha !== w.sha256) {
    console.error(`${w.name}: corpus sha256 ${sha} != pinned ${w.sha256} — refusing to report on a changed corpus`);
    process.exit(2);
  }
  const dir = mkdtempSync(join(tmpdir(), 'bk-corpus-5m-'));
  const path = join(dir, `${w.name}.jsonl`);
  writeFileSync(path, buf);
  return { path, dir, sha };
}
