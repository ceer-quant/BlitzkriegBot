#!/bin/sh
# upgrade.sh — the 傻白甜 one-shot production upgrade (shim verb: `blitzkrieg upgrade`).
#
# Full pipeline, aborts on the first failure — never deploys a red tree, and
# never leaves the stack stopped:
#   0. fetch ceer and resolve the source (default: ceer/main — the deploy line
#      moved to main with v0.3.0; it used to be the feat/trading-safety-selfcheck
#      branch, which stalled at Wave 0 and left every upgrade a no-op at 0.2.1),
#      override with BLITZKRIEG_UPGRADE_SOURCE
#   1. put the production build worktree target/bk-main-build on the source,
#      creating it if it is gone (detached checkout — the branch refs and the
#      main checkout stay untouched)
#   2. build: release workspace + the reference strategy cdylib + the panel's
#      webui bundle
#   3. LOCAL GATES: core lib tests AND the panel's check:all — both must be green
#   4. stage the whole release (binaries, cdylibs, panel bundle, config files) and
#      report what differs from what is running, before anything is stopped
#   5. `blitzkrieg stop` (idempotent) and wait for the core to actually exit
#   6. install it, keeping the previous set as the rollback point, and verify
#      byte-for-byte that it landed
#   7. `nohup blitzkrieg run`, then verify IDENTITY (the new build answers) with a
#      deadline; on failure, restore the previous set and start it again
#
# The old step-0 `data/` light backup is gone (2026-10-07, owner call): `data/`
# reached 7.1 GB / 120k+ files (onchain corpus + archive + audit), so the tar
# dominated every upgrade's wall time, while the upgrade itself never writes
# `data/` — binaries, cdylibs, the panel bundle and factory configs only. The
# previous release set kept by step 6 is the rollback insurance; data protection
# stays with the scheduled `blitzkrieg backup` system (KI-24), untouched.
#
# `--check` runs steps 0–4 only: build + gates + stage, no live-stack restart.
#
# WHAT A RELEASE CARRIES (#252, #244). The build happens in target/bk-main-build
# but the kernel RUNS from the main checkout, and it reads more there than the
# binaries — so each of these used to stay at the previous version after a
# successful upgrade, which is how a green deploy kept behaving like the old build:
#   * user_layer/configs/*.toml — the factory values. Since issue 751 (the
#     .env single source) every runtime write face lands in `.env` — the
#     account verbs upsert ACCOUNT_* keys, the shadow-evolution switches write
#     SHADOW_* — so every shipped toml is a factory default and none is a
#     kernel runtime write target anymore. #763 therefore removed the toml
#     carry face from ua_stage entirely, and the operator's live state (`.env`)
#     is not in it either. An older bundle that still stages configs/ is
#     handled by the migration-aware rules (#758): on an UNMIGRATED deployment
#     the legacy toml is operator state and the running copy is preserved; once
#     `.env` confirms that family migrated, the same file is retired residue
#     and is never reinstalled (it would trip the kernel's write gate).
#   * user_layer/*/target/release/*.dylib — strategy code the kernel `dlopen`s
#     out of the running checkout. It is code, not build residue: a stale cdylib
#     makes the running kernel execute a previous build.
#   * ui/webapp/webui/dist — the panel bundle the launcher serves from the
#     exe-relative path; a Rust-only upgrade kept serving the previous JS.
# scripts/lib/upgrade-artifacts.sh owns all three (and is what
# scripts/upgrade-propagate-test.sh exercises without a build).
#
# Why the shape is what it is (#244): a `cargo test … | tail -1` pipeline without
# pipefail reports tail's status, so a red suite shipped; the swap ran unlocked
# after the stop, so a failed `cp` aborted the script with the stack already down;
# a fixed `sleep 8` both raced a slow start and passed a dead one; `self-check
# balance: ok` is emitted by the LIVE venue bridge only, so in dry mode it never
# appears; and the pipeline never built the webui bundle, so the panel kept
# serving the previous JS.
#
# The build worktree target/bk-main-build is the production build's home (do
# NOT delete it); its target/ cache is what makes repeated upgrades fast. It
# lives under target/ all the same, so disk reclamation or a worktree prune can
# take it — which is a cold build, not a failed deploy: step 1 recreates it
# (scripts/lib/upgrade-worktree.sh) instead of dying on git's "cannot change
# to …: No such file or directory".

set -eu

repo_root=$(cd "$(dirname "$0")/.." && pwd)
build_wt="$repo_root/target/bk-main-build"
release="$repo_root/target/release"
SOURCE_REF="${BLITZKRIEG_UPGRADE_SOURCE:-ceer/main}"
RUN_LOG="/tmp/blitzkrieg-run.log"
READY_DEADLINE="${BLITZKRIEG_UPGRADE_DEADLINE:-120}"   # seconds to reach identity

# The launcher, the kernel, the venue extension the kernel dlopens, and the
# terminal panel binary this checkout ships. All four are built by the workspace.
ARTIFACTS="blitzkrieg blitzkrieg-core libpolymarket_extension.dylib ui_kit_panel"
# Checkout-relative trees that ship with a release but are not built here (#252).
# `user_layer/strategies` is absent because that tree ships no strategies any
# more: it is the empty drop-point for an operator's own crate (see its README),
# and there is nothing to stage out of it. `parity_strategy` stays — it is the
# reference C ABI v2 implementation the loader tests load, and it is the cdylib
# this release ships.
DYLIB_DIRS="user_layer/parity_strategy/target/release"
CONFIG_DIR="user_layer/configs"
DIST_DIR="ui/webapp/webui/dist"

step() { printf '\n==> %s\n' "$1"; }
die() { printf 'ERROR: %s\n' "$1" >&2; exit 1; }
# The sourced library's fatal reporter — its contract puts it on the caller
# (the propagate test defines one too). Without it, any of the library's
# fatal paths dies as "ua_die: command not found" and the real diagnosis
# is lost.
ua_die() { die "$1"; }

# Rotate the run log aside instead of truncating it in place (issue 690). Both
# start points below used to `: > "$RUN_LOG"`, so every upgrade — and every
# rollback — destroyed the previous core's entire stdout (the 2026-10-28
# evidence incident left one generation of runtime output unrecoverable). Now
# the previous generation is `mv -f`'d to `.1` first: exactly one old log is
# kept, the next rotation overwrites it, so the disk cost stays bounded at two
# files. Log content, path and everything downstream are unchanged.
rotate_run_log() {
  if [ -f "$RUN_LOG" ]; then mv -f "$RUN_LOG" "$RUN_LOG.1"; fi
  : > "$RUN_LOG"
}

mode="ship"
case "${1:-}" in
  "") ;;
  --check) mode="check" ;;
  -h|--help) echo "usage: blitzkrieg upgrade [--check]" >&2; exit 0 ;;
  *) echo "error: unknown option: $1" >&2; exit 2 ;;
esac

cd "$repo_root"

# The propagation helpers read this contract from the environment; keeping it in
# variables here is what makes them testable on their own.
REPO_ROOT="$repo_root"
BUILD_WT="$build_wt"
export REPO_ROOT BUILD_WT ARTIFACTS DYLIB_DIRS CONFIG_DIR DIST_DIR
lib="$repo_root/scripts/lib/upgrade-artifacts.sh"
[ -f "$lib" ] || die "$lib is missing — this checkout is incomplete"
. "$lib"
wtlib="$repo_root/scripts/lib/upgrade-worktree.sh"
[ -f "$wtlib" ] || die "$wtlib is missing — this checkout is incomplete"
. "$wtlib"

step "0. fetch ceer, resolve source"
git fetch ceer --quiet
SRC_SHA=$(git rev-parse "$SOURCE_REF")
# --short=12 because that is what the build stamps into the binary: build.rs
# (the core/build_info crate's) runs `git rev-parse --short=12 HEAD`. A plain
# `--short` (7) can never equal the
# `g<sha>` in `.core-lock`, which would turn the identity check in step 7 into a
# guaranteed failure — every upgrade would build, install, then roll itself back.
SRC_SHORT=$(git rev-parse --short=12 "$SRC_SHA")
echo "source: $SOURCE_REF @ $SRC_SHORT"

step "1. production build worktree → source"
# Create it when it is gone (or recreate a broken one) before touching it: the
# worktree lives under target/, so a clean-up between upgrades must cost a cold
# build, not the deploy. A worktree belonging to a different repository is
# refused rather than built from.
ua_wt_ensure "$repo_root" "$build_wt" "$SRC_SHA"
git -C "$build_wt" fetch ceer --quiet
git -C "$build_wt" checkout --detach "$SRC_SHA"

step "2. build (release workspace + reference strategy cdylib + panel bin + webui bundle)"
( cd "$build_wt" && cargo build --release --workspace --locked )
( cd "$build_wt/user_layer/parity_strategy" && cargo build --release --locked )
(
  cd "$build_wt/ui/webapp/webui"
  # The panel serves whatever dist/ the build writes, and step 4 installs it into
  # the running checkout — a Rust-only upgrade shipped a stale panel (#244).
  # The bare `[ -d node_modules ]` this replaces skipped the install forever
  # after the first one, so a dependency ADDED to package.json never landed in
  # the build worktree and the upgrade died at this build (2026-10-06: Rollup
  # could not resolve @vue-flow/core). The verdict is the propagation library's
  # file-mtime test — this script still touches no npm internals itself.
  if ua_node_modules_stale "$build_wt/ui/webapp/webui"; then
    npm ci
  fi
  npm run build
)

# #1199 eleventh audit: the built bundle gets its integrity manifest HERE, in
# the build worktree, so ua_stage carries it into the release and the
# post-install --verify below can prove the installed assets are the built
# ones. A dangling index.html reference refuses the upgrade before anything is
# stopped. The script lives in the main checkout (repo_root) — the build
# worktree checks out ceer/main, which does not carry it until this lands.
( cd "$repo_root" && node scripts/dist-asset-check.mjs --dist "$build_wt/$DIST_DIR" )

step "3a. local gate: blitzkrieg-core lib tests"
# NO pipeline: the status must be cargo's own. `| tail -1` reports tail's status,
# which is how a red suite shipped (#244).
if ! gate_out=$(cd "$build_wt" && CARGO_TARGET_DIR="$build_wt/target" \
    cargo test -p blitzkrieg-core --lib 2>&1); then
  printf '%s\n' "$gate_out" | tail -40 >&2
  die "blitzkrieg-core lib tests failed — nothing was stopped or shipped"
fi
printf '%s\n' "$gate_out" | grep -E '^test result' | tail -3

step "3b. local gate: panel check:all"
if ! panel_out=$(cd "$build_wt/ui/webapp/webui" && npm run check:all 2>&1); then
  printf '%s\n' "$panel_out" | grep -E 'RESULT: FAIL|error|✗' | head -20 >&2
  printf '%s\n' "$panel_out" | tail -20 >&2
  die "panel gates failed — nothing was stopped or shipped"
fi
printf '%s\n' "$panel_out" | grep -c 'RESULT: PASS' | sed 's/^/panel gates passed: /'

step "4. stage the release and report what it changes"
STAGE="$repo_root/target/upgrade-stage-$(date +%Y%m%dT%H%M%S)"
export STAGE
ua_stage
ua_drift
echo "staged $(wc -l < "$STAGE/SHA256SUMS" | tr -d ' ') files at $STAGE"

if [ "$mode" = "check" ]; then
  printf '\nUPGRADE --check OK (built %s, gates green, release staged; live stack untouched)\n' \
    "$SRC_SHORT"
  exit 0
fi

step "5. stop the running stack (idempotent) and wait for the core to exit"
"$release/blitzkrieg" stop || true
lock="$repo_root/data/trades/.core-lock"
pid=""
i=0
while [ "$i" -lt 30 ]; do
  pid=$(sed -n 's/.*"pid":\([0-9]*\).*/\1/p' "$lock" 2>/dev/null || true)
  if [ -z "$pid" ] || ! kill -0 "$pid" 2>/dev/null; then break; fi
  sleep 1
  i=$((i + 1))
done
[ "$i" -lt 30 ] || die "the previous core is still alive after 30s (pid $pid) — refusing to swap under a running stack"
echo "stack stopped"

step "6. install the release (previous versions kept as the rollback point)"
ROLLBACK="$repo_root/target/rollback-$(date +%Y%m%dT%H%M%S)"
export ROLLBACK
mkdir -p "$ROLLBACK"
printf '%s\n' "$ROLLBACK" > "$repo_root/target/.last-rollback"
ua_prune_rollbacks
ua_install
ua_verify
echo "installed: $(echo $ARTIFACTS | tr ' ' ',') + $(wc -l < "$STAGE/dylibs.list" | tr -d ' ') cdylibs + the panel bundle + $CONFIG_DIR"
echo "rollback point: $ROLLBACK"

# Restore the previous set and bring it back up. Used by every failure from here
# on: the stack must never be left stopped by a failed upgrade (#244).
rollback_and_die() {
  printf 'ERROR: %s\n' "$1" >&2
  tail -30 "$RUN_LOG" >&2 || true
  "$release/blitzkrieg" stop || true
  sleep 2
  ua_rollback
  # The tail -30 above already happened, so the evidence from the failed
  # generation survives this rotation (issue 690).
  rotate_run_log
  nohup "$release/blitzkrieg" run >> "$RUN_LOG" 2>&1 &
  sleep 10
  old=$(sed -n 's/.*"version":"\([^"]*\)".*/\1/p' "$lock" 2>/dev/null || true)
  die "$2; the running core is now ${old:-unknown} (rollback: $ROLLBACK)"
}

# #1199 eleventh audit: the installed panel must be the built one — every
# asset's sha256 matches the manifest ua_stage carried in. A dirty or mixed
# install refuses here, before the new stack is started (rollback_and_die is
# the recovery).
( cd "$repo_root" && node scripts/dist-asset-check.mjs --verify ) || rollback_and_die \
  "the installed panel bundle does not match its build manifest" \
  "the upgrade was rolled back"

step "7. start the stack and verify identity within ${READY_DEADLINE}s"
rotate_run_log
nohup "$release/blitzkrieg" run >> "$RUN_LOG" 2>&1 &
ready=""
i=0
while [ "$i" -lt "$READY_DEADLINE" ]; do
  # Identity, not liveness: the freshly written .core-lock names the build that is
  # running, so this proves the SWAP took effect rather than that some core is up.
  # `self-check balance: ok` is deliberately not used — the balance probe is
  # emitted by the live venue bridge, so a dry stack never logs it (#244).
  # `[0-9a-f]*` after the token keeps this a prefix match on the sha rather than an
  # exact-length one: a future change to the stamp length must not be able to
  # silently turn this gate back into a guaranteed failure.
  if grep -q "\"version\":\"[^\"]*g$SRC_SHORT[0-9a-f]*\"" "$lock" 2>/dev/null; then
    ready="$SRC_SHORT"
    break
  fi
  sleep 2
  i=$((i + 2))
done
# ── the panel probe (#688) ───────────────────────────────────────────────────
# What the probe must follow and why the old line misreported every upgrade:
#   * ADDRESS. The launcher resolves the listen address the same way
#     (run_unified: --addr > BLITZKRIEG_PANEL_ADDR from the repo .env >
#     127.0.0.1:51888); this deployment binds 0.0.0.0 via .env, so the old
#     hardcoded 127.0.0.1:<default-port> was never the shape to ask. The
#     library helper mirrors that precedence (lib: ua_panel_addr), and a
#     wildcard host is probed as 127.0.0.1 — ua_probe_url's comment explains
#     why `curl http://0.0.0.0/` would be worse than useless.
#   * TIMING. `blitzkrieg run` spawns the core and starts the web thread
#     concurrently: the lock file can already name the new build while the
#     bind is still microseconds away, so the probe retries before it speaks.
#   * HONEST OUTPUT. `$(curl … || echo 000)` used to print curl's own 000 AND
#     the fallback's 000 — the `panel probe 000000` every upgrade logged.
PANEL_ADDR=$(ua_panel_addr "${BLITZKRIEG_PANEL_ARGS_ADDR:-}")
PANEL_URL=$(ua_probe_url "$PANEL_ADDR")
PANEL_PROBE_TRIES="${BLITZKRIEG_PANEL_PROBE_TRIES:-5}"
PANEL_PROBE_TIMEOUT="${BLITZKRIEG_PANEL_PROBE_TIMEOUT:-3}"
code=$(ua_panel_probe "$PANEL_URL" "$PANEL_PROBE_TRIES" "$PANEL_PROBE_TIMEOUT")

if [ -z "$ready" ]; then
  rollback_and_die \
    "the new build ($SRC_SHORT) is not the running core after ${READY_DEADLINE}s" \
    "the upgrade was rolled back"
fi

grep -E '\[core\]' "$RUN_LOG" | tail -3 || true
printf 'core: %s (identity verified via %s)\n' "$ready" "$lock"
# The switches the operator cares about, as the kernel resolved them: a deploy that
# shipped a new config file must be able to show that the value moved. Since #578
# the FILE decides, so the toml lines above are the whole story; state.json is
# bookkeeping only and is printed as such (never as an override).
grep -E 'config shadow_evolution\.(enabled|auto_evolve)=' "$RUN_LOG" | tail -4 || true
if [ -f "$repo_root/data/evolution/state.json" ]; then
  printf 'evolution bookkeeping (state.json, no switch authority since #578): %s\n' \
    "$(cat "$repo_root/data/evolution/state.json")"
fi
printf 'panel: HTTP %s on %s\n' "$code" "$PANEL_URL"
case "$code" in
  200|302|401) ;;
  *)
    echo "note: the panel probe answered $code — the gateway did not answer on $PANEL_URL" >&2
    echo "      (address precedence: --addr > BLITZKRIEG_PANEL_ADDR in $repo_root/.env > 127.0.0.1:51888)." >&2
    echo "      If the panel is actually up, probe that real address by hand:" >&2
    echo "        curl -4 -s -o /dev/null -w '%{http_code}' --connect-timeout 3 $PANEL_URL" >&2
    echo "      If it is genuinely down, check the tail of $RUN_LOG for a web server error" >&2
    echo "      and see the listen address with: lsof -nP -iTCP -sTCP:LISTEN | grep blitzkrieg" >&2
    ;;
esac

printf '\nUPGRADE OK — production now runs %s (rollback: %s)\n' "$SRC_SHORT" "$ROLLBACK"
