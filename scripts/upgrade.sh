#!/bin/sh
# upgrade.sh — the 傻白甜 one-shot production upgrade (shim verb: `blitzkrieg upgrade`).
#
# Full pipeline, aborts on the first failure — never deploys a red tree, and
# never leaves the stack stopped:
#   0. fetch the upgrade remote and resolve the source (default: origin/main on
#      BLITZKRIEG_UPGRADE_REMOTE_URL, which defaults to the GitHub mirror — the
#      deploy line moved to main with v0.3.0; it used to be the
#      feat/trading-safety-selfcheck branch, which stalled at Wave 0 and left
#      every upgrade a no-op at 0.2.1).
#      override with BLITZKRIEG_UPGRADE_SOURCE
#   1. put the production build worktree target/bk-main-build on the source,
#      creating it if it is gone (detached checkout — the branch refs and the
#      main checkout stay untouched)
#   2. build: release workspace + the reference strategy cdylib + the panel's
#      webui bundle
#   3. LOCAL GATES: built binary smoke check (default; opt-in --unit-gate / --full-gate
#      for blitzkrieg-core lib tests without fat-LTO) AND the panel's check:all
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

script_dir=$(cd "$(dirname "$0")" && pwd)
repo_root="${BLITZKRIEG_UPGRADE_ROOT:-$(cd "$script_dir/.." && pwd)}"
build_wt="$repo_root/target/bk-main-build"
release="$repo_root/target/release"
# The upgrade SOURCE is two knobs, because a local Gitea runs ahead of the
# GitHub mirror during development: point UPGRADE_REMOTE_URL at the Gitea
# clone to upgrade production from local main, or leave it at the GitHub
# mirror for a release upgrade. The remote is a URL so the build worktree does
# not depend on whatever remotes the operator's checkout happens to have.
UPGRADE_REMOTE_URL="${BLITZKRIEG_UPGRADE_REMOTE_URL:-https://github.com/BlitzkriegBot/BlitzkriegBot.git}"
SOURCE_REF="${BLITZKRIEG_UPGRADE_SOURCE:-main}"
UPGRADE_REMOTE_NAME="upgrade"
RUN_LOG="/tmp/blitzkrieg-run.log"
READY_DEADLINE="${BLITZKRIEG_UPGRADE_DEADLINE:-120}"   # seconds to reach identity

# .env 是运行时配置，不进版本库（见 R2）。只把它当作升级远端的额外来源，
# 不把任何凭证导入环境：只提取两个升级专用键。
if [ -f "$repo_root/.env" ]; then
  ENV_URL=$(grep -E '^BLITZKRIEG_UPGRADE_REMOTE_URL=' "$repo_root/.env" 2>/dev/null | head -1 | cut -d= -f2- | sed -e 's/^["'"'"']//' -e 's/["'"'"']$//') || true
  ENV_REF=$(grep -E '^BLITZKRIEG_UPGRADE_SOURCE=' "$repo_root/.env" 2>/dev/null | head -1 | cut -d= -f2- | sed -e 's/^["'"'"']//' -e 's/["'"'"']$//') || true
  [ -n "$ENV_URL" ] && UPGRADE_REMOTE_URL="$ENV_URL"
  [ -n "$ENV_REF" ] && SOURCE_REF="$ENV_REF"
fi

# Ensure common user toolchain directories (cargo/local) are on PATH for
# non-interactive shells, cron, and VPS root sessions.
for _p in "$HOME/.cargo/bin" "$HOME/.local/bin"; do
  if [ -d "$_p" ]; then
    case ":$PATH:" in
      *":$_p:"*) ;;
      *) PATH="$_p:$PATH" ;;
    esac
  fi
done
export PATH

# The launcher, the kernel, the venue extension the kernel dlopens, and the
# terminal panel binary this checkout ships. All four are built by the workspace.
case "$(uname -s)" in
  Darwin) DYLIB_EXT="dylib" ;;
  *)      DYLIB_EXT="so" ;;
esac
ARTIFACTS="blitzkrieg blitzkrieg-core libpolymarket_extension.$DYLIB_EXT ui_kit_panel"
EXT_BIN_PKGS=""
# Checkout-relative trees that ship with a release but are not built here (#252).
# `user_layer/strategies` is absent because that tree ships no strategies any
# more: it is the empty drop-point for an operator's own crate (see its README),
# and there is nothing to stage out of it. `parity_strategy` stays — it is the
# reference C ABI v2 implementation the loader tests load, and it is the cdylib
# this release ships.
DYLIB_DIRS="user_layer/parity_strategy/target/release"
DIST_DIR="ui/webapp/webui/dist"
LUA_STRATEGIES_DIR="user_layer/strategies_lua"
UPGRADE_SCRIPTS="scripts/upgrade.sh scripts/lib/upgrade-artifacts.sh scripts/lib/upgrade-worktree.sh"

step() { printf '\n==> %s\n' "$1"; }
die() { printf 'ERROR: %s\n' "$1" >&2; exit 1; }

# Run a build command with its output both on the terminal and in a log file,
# returning the COMMAND's status — not tee's. POSIX sh has no pipefail, so the
# status is smuggled out through a side file written inside the pipeline.
# `tee` matters because a cold release build on 1-2 vCPU is a multi-hour run
# whose only visible sign of life is cargo's own "Compiling ..." line.
build_logged() { # build_logged <workdir> <logfile> <cmd...>
  _wd=$1; _log=$2; shift 2
  _rcf="$_log.rc"
  rm -f "$_rcf"
  ( cd "$_wd" && "$@" && echo 0 >"$_rcf" || echo $? >"$_rcf" ) 2>&1 | tee -a "$_log"
  _rc=$(cat "$_rcf" 2>/dev/null || printf '1')
  rm -f "$_rcf"
  return "$_rc"
}

# A silent build is indistinguishable from a hung one: on a 1 GB VPS the link
# step prints nothing for tens of minutes, and operators kill healthy builds.
# One line a minute, naming where the log lives, is the whole fix.
_hb_pid=""
heartbeat_start() { # heartbeat_start <logfile>
  [ "${BLITZKRIEG_UPGRADE_BUILD_HEARTBEAT:-1}" != "0" ] || return 0
  heartbeat_stop
  _hb_log="${1:-}"
  ( while :; do
      sleep 60
      printf '  .... still building (%s UTC); live log: tail -f %s\n' "$(date -u +%H:%M:%SZ)" "$_hb_log"
    done ) &
  _hb_pid=$!
}
heartbeat_stop() {
  if [ -n "${_hb_pid:-}" ]; then
    kill "$_hb_pid" 2>/dev/null || true
    _hb_pid=""
  fi
}
trap 'heartbeat_stop' EXIT INT TERM

ua_mark_deployed() {
  mkdir -p "$repo_root/data/update"
  printf '%s\n' "$SRC_SHA" > "$DEPLOYED_SHA_FILE"
  if [ "$INCLUDE_STRATEGIES" = "1" ]; then
    printf '%s\n' "$SRC_SHA" > "$DEPLOYED_STRAT_SHA_FILE"
  fi
}
# The sourced library's fatal reporter — its contract puts it on the caller
# (the propagate test defines one too). Without it, any of the library's
# fatal paths dies as "ua_die: command not found" and the real diagnosis
# is lost.
ua_die() { die "$1"; }

# Fetch <url> into the remote named <name> of checkout <dir>, replacing whatever
# that name pointed at before. Upgrading from a URL rather than a pre-existing
# remote name is deliberate: during development the local Gitea runs ahead of
# the GitHub mirror, and an operator should not have to hand-edit `git remote`
# in two checkouts (the main one and the build worktree) to switch between them.
# A URL also means the build worktree cannot silently keep fetching the remote it
# was created with while the main checkout moved on.
ua_remote_fetch() {
  dir=$1; name=$2; url=$3

  [ -n "$dir" ] && [ -n "$name" ] && [ -n "$url" ] ||
    die "ua_remote_fetch needs <dir> <remote_name> <url>"

  git -C "$dir" remote get-url "$name" >/dev/null 2>&1 &&
    git -C "$dir" remote set-url "$name" "$url" ||
    git -C "$dir" remote add "$name" "$url"
  git -C "$dir" fetch "$name" --quiet ||
    die "cannot fetch $url — check the URL and that the credential helper can reach it"
}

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

# Check whether Node.js + npm meet the project minimum (Node 22.6+ with
# --experimental-strip-types, required by Vite 7 and WebUI check:all gates).
node_ready() {
  command -v node >/dev/null 2>&1 || return 1
  command -v npm >/dev/null 2>&1 || return 1
  _nm=$(node -v 2>/dev/null | sed -E 's/^v([0-9]+).*/\1/')
  case "$_nm" in
    ''|*[!0-9]*) return 1 ;;
  esac
  [ "$_nm" -ge 22 ] || return 1
  node --experimental-strip-types -e '' >/dev/null 2>&1
}

# Automatically ensure Node.js 22+ is available when WebUI is in the upgrade
# plan (enabled by default; disable with BLITZKRIEG_UPGRADE_AUTO_ENV=0).
ensure_node_env() {
  if node_ready; then
    return 0
  fi
  cur_node=$(node -v 2>/dev/null || echo 'missing')
  echo "node env: current Node.js ($cur_node) does not meet requirement (requires Node 22.6+ with npm)"

  # 1. Try existing nvm installation first.
  if [ -s "${NVM_DIR:-$HOME/.nvm}/nvm.sh" ]; then
    echo "node env: activating Node 22 via nvm"
    . "${NVM_DIR:-$HOME/.nvm}/nvm.sh"
    if ! nvm use 22 >/dev/null 2>&1; then
      nvm install 22 >/dev/null 2>&1 && nvm alias default 22 >/dev/null 2>&1 && nvm use 22 >/dev/null 2>&1 || true
    fi
    hash -r 2>/dev/null || true
    if node_ready; then
      echo "node env: ready ($(node -v))"
      return 0
    fi
  fi

  if [ "$AUTO_ENV" != "1" ]; then
    die "Node.js 22.6+ is required for WebUI build/gates (current: $cur_node); upgrade Node.js to 22 LTS or rerun without BLITZKRIEG_UPGRADE_AUTO_ENV=0"
  fi

  # 2. Auto-upgrade Node.js to 22 LTS using platform package manager, removing
  # conflicting old distro packages (e.g. Ubuntu's nodejs 18 + npm) first.
  os_name=$(uname -s)
  if [ "$os_name" = "Linux" ]; then
    if [ "$(id -u)" -eq 0 ]; then
      if command -v apt-get >/dev/null 2>&1; then
        echo "node env: removing old distro nodejs/npm and installing Node.js 22 LTS via NodeSource (apt-get)"
        apt-get remove -y nodejs npm nodejs-doc libnode-dev >/dev/null 2>&1 || true
        apt-get autoremove -y >/dev/null 2>&1 || true
        apt-get update -y && apt-get install -y ca-certificates curl gnupg || true
        curl -fsSL https://deb.nodesource.com/setup_22.x | bash - && apt-get install -y nodejs || true
      elif command -v dnf >/dev/null 2>&1; then
        echo "node env: removing old distro nodejs/npm and installing Node.js 22 LTS via NodeSource (dnf)"
        dnf remove -y nodejs npm >/dev/null 2>&1 || true
        curl -fsSL https://rpm.nodesource.com/setup_22.x | bash - && dnf install -y nodejs || true
      elif command -v yum >/dev/null 2>&1; then
        echo "node env: removing old distro nodejs/npm and installing Node.js 22 LTS via NodeSource (yum)"
        yum remove -y nodejs npm >/dev/null 2>&1 || true
        curl -fsSL https://rpm.nodesource.com/setup_22.x | bash - && yum install -y nodejs || true
      fi
    elif command -v sudo >/dev/null 2>&1 && sudo -n true >/dev/null 2>&1; then
      if command -v apt-get >/dev/null 2>&1; then
        echo "node env: removing old distro nodejs/npm and installing Node.js 22 LTS via NodeSource (sudo apt-get)"
        sudo apt-get remove -y nodejs npm nodejs-doc libnode-dev >/dev/null 2>&1 || true
        sudo apt-get autoremove -y >/dev/null 2>&1 || true
        sudo apt-get update -y && sudo apt-get install -y ca-certificates curl gnupg || true
        curl -fsSL https://deb.nodesource.com/setup_22.x | sudo -E bash - && sudo apt-get install -y nodejs || true
      elif command -v dnf >/dev/null 2>&1; then
        echo "node env: removing old distro nodejs/npm and installing Node.js 22 LTS via NodeSource (sudo dnf)"
        sudo dnf remove -y nodejs npm >/dev/null 2>&1 || true
        curl -fsSL https://rpm.nodesource.com/setup_22.x | sudo -E bash - && sudo dnf install -y nodejs || true
      elif command -v yum >/dev/null 2>&1; then
        echo "node env: removing old distro nodejs/npm and installing Node.js 22 LTS via NodeSource (sudo yum)"
        sudo yum remove -y nodejs npm >/dev/null 2>&1 || true
        curl -fsSL https://rpm.nodesource.com/setup_22.x | sudo -E bash - && sudo yum install -y nodejs || true
      fi
    fi
  elif [ "$os_name" = "Darwin" ] && command -v brew >/dev/null 2>&1; then
    echo "node env: installing Node.js 22 via Homebrew"
    brew install node@22 || brew upgrade node@22 || true
    brew_node_prefix=$(brew --prefix node@22 2>/dev/null || true)
    if [ -n "$brew_node_prefix" ] && [ -d "$brew_node_prefix/bin" ]; then
      PATH="$brew_node_prefix/bin:$PATH"
      export PATH
    fi
  fi

  hash -r 2>/dev/null || true
  if ! node_ready && [ -x /usr/bin/node ] && [ -x /usr/bin/npm ] && /usr/bin/node --experimental-strip-types -e '' >/dev/null 2>&1; then
    echo "node env: preferring /usr/bin/node over shadowed $(command -v node 2>/dev/null || echo unknown)"
    PATH="/usr/bin:$PATH"
    export PATH
    hash -r 2>/dev/null || true
  fi

  if node_ready; then
    echo "node env: upgraded and ready ($(node -v), npm $(npm -v))"
    return 0
  fi

  die "auto-upgrade to Node.js 22.6+ did not succeed (current: $(node -v 2>/dev/null || echo missing)); install Node.js 22 LTS manually and rerun"
}

# Detect how the live stack is supervised so stop/start/rollback never fight
# systemd (Restart=on-failure), launchd (KeepAlive=true), or `blitzkrieg start`.
detect_runtime_manager() {
  os_name=$(uname -s)
  if [ "$os_name" = "Linux" ] && command -v systemctl >/dev/null 2>&1; then
    if [ "$(id -u)" -eq 0 ]; then
      if systemctl is-active --quiet blitzkrieg.service 2>/dev/null || systemctl is-enabled --quiet blitzkrieg.service 2>/dev/null; then
        echo "systemd-system"
        return 0
      fi
    else
      if systemctl --user is-active --quiet blitzkrieg.service 2>/dev/null || systemctl --user is-enabled --quiet blitzkrieg.service 2>/dev/null; then
        echo "systemd-user"
        return 0
      fi
    fi
  elif [ "$os_name" = "Darwin" ] && command -v launchctl >/dev/null 2>&1; then
    if launchctl print "gui/$(id -u)/com.blitzkrieg.bot" >/dev/null 2>&1; then
      echo "launchd"
      return 0
    fi
  fi
  if [ -f "$repo_root/data/blitzkrieg.pid" ]; then
    echo "daemon"
    return 0
  fi
  echo "run"
}

stop_live_stack() {
  case "$RUNTIME_MGR" in
    systemd-system)
      systemctl stop blitzkrieg.service || true
      "$release/blitzkrieg" stop || true
      ;;
    systemd-user)
      systemctl --user stop blitzkrieg.service || true
      "$release/blitzkrieg" stop || true
      ;;
    launchd)
      launchctl bootout "gui/$(id -u)/com.blitzkrieg.bot" >/dev/null 2>&1 || true
      "$release/blitzkrieg" stop || true
      ;;
    *)
      "$release/blitzkrieg" stop || true
      ;;
  esac
}

start_live_stack() {
  case "$RUNTIME_MGR" in
    systemd-system)
      systemctl start blitzkrieg.service
      ;;
    systemd-user)
      systemctl --user start blitzkrieg.service
      ;;
    launchd)
      launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/com.blitzkrieg.bot.plist"
      ;;
    daemon)
      "$release/blitzkrieg" start --replace
      ;;
    *)
      rotate_run_log
      nohup "$release/blitzkrieg" run >> "$RUN_LOG" 2>&1 &
      ;;
  esac
}

CHECK_ONLY=0
INCLUDE_STRATEGIES=0
CLEAN_BUILD=0
REBUILD_WEBUI="${BLITZKRIEG_UPGRADE_REBUILD_WEBUI:-0}"
FULL_WORKSPACE="${BLITZKRIEG_UPGRADE_FULL_WORKSPACE:-0}"
GATE_MODE="${BLITZKRIEG_UPGRADE_GATE_MODE:-smoke}"
AUTO_ENV="${BLITZKRIEG_UPGRADE_AUTO_ENV:-1}"
LOW_MEM="${BLITZKRIEG_UPGRADE_LOW_MEM:-auto}"

while [ $# -gt 0 ]; do
  case "$1" in
    --check) CHECK_ONLY=1 ;;
    --full) INCLUDE_STRATEGIES=1 ;;
    --clean) CLEAN_BUILD=1 ;;
    --rebuild-webui|--force-webui) REBUILD_WEBUI=1 ;;
    --unit-gate) GATE_MODE="unit" ;;
    --full-gate) GATE_MODE="full" ;;
    --skip-gate) GATE_MODE="skip" ;;
    --full-workspace) FULL_WORKSPACE=1 ;;
    --low-mem) LOW_MEM="1" ;;
    --no-low-mem) LOW_MEM="0" ;;
    -h|--help) echo "usage: blitzkrieg upgrade [--check] [--full] [--clean] [--rebuild-webui] [--unit-gate|--full-gate|--skip-gate] [--full-workspace] [--low-mem|--no-low-mem]" >&2; exit 0 ;;
    *) echo "error: unknown option: $1" >&2; exit 2 ;;
  esac
  shift
done

scope_label="core"
[ "$INCLUDE_STRATEGIES" = "1" ] && scope_label="full"
mode_label="incremental"
[ "$CLEAN_BUILD" = "1" ] && mode_label="clean"

cd "$repo_root"

# The propagation helpers read this contract from the environment; keeping it in
# variables here is what makes them testable on their own.
REPO_ROOT="$repo_root"
BUILD_WT="$build_wt"
export REPO_ROOT BUILD_WT INCLUDE_STRATEGIES CLEAN_BUILD REBUILD_WEBUI ARTIFACTS DYLIB_DIRS DIST_DIR LUA_STRATEGIES_DIR UPGRADE_SCRIPTS
lib="$script_dir/lib/upgrade-artifacts.sh"
[ -f "$lib" ] || die "$lib is missing — this checkout is incomplete"
. "$lib"
wtlib="$script_dir/lib/upgrade-worktree.sh"
[ -f "$wtlib" ] || die "$wtlib is missing — this checkout is incomplete"
. "$wtlib"

if [ "${BLITZKRIEG_UPGRADE_REEXECED:-0}" != "1" ]; then
  step "0. fetch $UPGRADE_REMOTE_NAME ($UPGRADE_REMOTE_URL), resolve source"
  ua_remote_fetch "$repo_root" "$UPGRADE_REMOTE_NAME" "$UPGRADE_REMOTE_URL"
fi
SRC_SHA=$(git -C "$repo_root" rev-parse "$UPGRADE_REMOTE_NAME/$SOURCE_REF")
# --short=12 because that is what the build stamps into the binary: build.rs
# (the core/build_info crate's) runs `git rev-parse --short=12 HEAD`. A plain
# `--short` (7) can never equal the
# `g<sha>` in `.core-lock`, which would turn the identity check in step 7 into a
# guaranteed failure — every upgrade would build, install, then roll itself back.
SRC_SHORT=$(git rev-parse --short=12 "$SRC_SHA")
if [ "${BLITZKRIEG_UPGRADE_REEXECED:-0}" != "1" ]; then
  echo "source: $UPGRADE_REMOTE_NAME/$SOURCE_REF @ $SRC_SHORT (scope=$scope_label, mode=$mode_label)"

  step "1. production build worktree → source"
  # Create it when it is gone (or recreate a broken one) before touching it: the
  # worktree lives under target/, so a clean-up between upgrades must cost a cold
  # build, not the deploy. A worktree belonging to a different repository is
  # refused rather than built from.
  ua_wt_ensure "$repo_root" "$build_wt" "$SRC_SHA"
  ua_remote_fetch "$build_wt" "$UPGRADE_REMOTE_NAME" "$UPGRADE_REMOTE_URL"
  git -C "$build_wt" checkout --detach "$SRC_SHA"
  # #1199 eleventh audit: a clean tree builds a clean version stamp. The detached
  # checkout resets tracked files, but leftover untracked files from a previous
  # build (or a partial run) would make build_info stamp `dirty` into the binary.
  # git clean -fd (NOT -x) removes untracked non-ignored files while keeping the
  # target/ and node_modules caches that make repeated upgrades fast.
  git -C "$build_wt" reset --hard --quiet
  git -C "$build_wt" clean -fd --quiet

  # Self-bootstrap: if the target commit updated any upgrade script, re-exec
  # directly from the newly checked-out build worktree so the current run
  # immediately uses the latest build/gate/env/restart pipeline.
  if [ -f "$build_wt/scripts/upgrade.sh" ]; then
    _self_changed=0
    for _rel in $UPGRADE_SCRIPTS; do
      if [ -f "$build_wt/$_rel" ]; then
        if [ ! -f "$repo_root/$_rel" ] || ! cmp -s "$repo_root/$_rel" "$build_wt/$_rel"; then
          _self_changed=1
          break
        fi
      fi
    done
    if [ "$_self_changed" = "1" ]; then
      step "1a. self-update upgrade scripts → re-execing from source ($SRC_SHORT)"
      set --
      [ "$CHECK_ONLY" = "1" ] && set -- "$@" --check
      [ "$INCLUDE_STRATEGIES" = "1" ] && set -- "$@" --full
      [ "$CLEAN_BUILD" = "1" ] && set -- "$@" --clean
      [ "$REBUILD_WEBUI" = "1" ] && set -- "$@" --rebuild-webui
      [ "$FULL_WORKSPACE" = "1" ] && set -- "$@" --full-workspace
      case "$LOW_MEM" in
        1|on|true|yes) set -- "$@" --low-mem ;;
        0|off|false|no) set -- "$@" --no-low-mem ;;
      esac
      case "$GATE_MODE" in
        unit) set -- "$@" --unit-gate ;;
        full) set -- "$@" --full-gate ;;
        skip) set -- "$@" --skip-gate ;;
      esac
      exec env BLITZKRIEG_UPGRADE_REEXECED=1 BLITZKRIEG_UPGRADE_ROOT="$repo_root" sh "$build_wt/scripts/upgrade.sh" "$@"
    fi
  fi
fi

step "1b. plan ($scope_label / $mode_label)"
DEPLOYED_SHA_FILE="$repo_root/data/update/deployed-sha"
DEPLOYED_STRAT_SHA_FILE="$repo_root/data/update/deployed-strategies-sha"
old_core_sha=""
old_strat_sha=""
[ -f "$DEPLOYED_SHA_FILE" ] && old_core_sha=$(tr -d '[:space:]' < "$DEPLOYED_SHA_FILE")
[ -f "$DEPLOYED_STRAT_SHA_FILE" ] && old_strat_sha=$(tr -d '[:space:]' < "$DEPLOYED_STRAT_SHA_FILE")

ua_discover_extension_bins "$build_wt"
if [ -n "${EXT_BIN_ARTIFACTS:-}" ]; then
  ARTIFACTS="$ARTIFACTS $EXT_BIN_ARTIFACTS"
  export ARTIFACTS
  echo "extension plugin binaries (auto-discovered): $EXT_BIN_ARTIFACTS"
fi
ua_compute_plan "$build_wt" "$old_core_sha" "$old_strat_sha" "$SRC_SHA"
export NEED_CORE NEED_WEBUI NEED_RUST_STRATEGIES NEED_LUA_STRATEGIES NEED_SCRIPTS
echo "reason: $PLAN_REASON"
echo "buckets: core=$NEED_CORE webui=$NEED_WEBUI rust_strategies=$NEED_RUST_STRATEGIES lua_strategies=$NEED_LUA_STRATEGIES scripts=$NEED_SCRIPTS"

if [ "$NEED_CORE" = "0" ] && [ "$NEED_WEBUI" = "0" ] && \
   [ "$NEED_RUST_STRATEGIES" = "0" ] && [ "$NEED_LUA_STRATEGIES" = "0" ] && \
   [ "$NEED_SCRIPTS" = "0" ]; then
  if [ "$CHECK_ONLY" = "1" ]; then
    printf '\nUPGRADE --check OK (already up to date at %s for scope=%s; nothing to build or install)\n' \
      "$SRC_SHORT" "$scope_label"
  else
    ua_mark_deployed
    printf '\nUPGRADE OK — already up to date at %s (scope=%s; nothing changed, live stack untouched)\n' \
      "$SRC_SHORT" "$scope_label"
  fi
  exit 0
fi

step "2. build (scope=$scope_label, mode=$mode_label)"
HOST_MEM_MB=$(ua_host_mem_mb)
if ua_low_mem_decide "$LOW_MEM" "$HOST_MEM_MB"; then
  # Root Cargo.toml enables lto="fat" + codegen-units=1 for official releases,
  # which spikes LLVM linker RAM to 3-6 GB and hangs/OOMs <= 4 GB VPSs.
  # Standard Cargo env overrides keep artifacts in target/release/ while
  # capping peak RSS under ~800 MB.
  export CARGO_PROFILE_RELEASE_LTO="${CARGO_PROFILE_RELEASE_LTO:-off}"
  export CARGO_PROFILE_RELEASE_CODEGEN_UNITS="${CARGO_PROFILE_RELEASE_CODEGEN_UNITS:-16}"
  export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
  # aws-lc-sys builds its C half through cmake, which does NOT inherit
  # CARGO_BUILD_JOBS: without this it still fans out to every host core and can
  # OOM inside a job count of 1. Same for the bundled SQLite and vendored Lua.
  export CMAKE_BUILD_PARALLEL_LEVEL="${CMAKE_BUILD_PARALLEL_LEVEL:-1}"
  case " ${NODE_OPTIONS:-} " in
    *"--max-old-space-size="*) ;;
    *)
      _node_mb=1024
      [ "$HOST_MEM_MB" -gt 0 ] && [ "$HOST_MEM_MB" -le 2048 ] && _node_mb=768
      export NODE_OPTIONS="${NODE_OPTIONS:+$NODE_OPTIONS }--max-old-space-size=$_node_mb"
      ;;
  esac
  echo "low-mem build active (ram=${HOST_MEM_MB}MB, mode=$LOW_MEM): lto=$CARGO_PROFILE_RELEASE_LTO codegen-units=$CARGO_PROFILE_RELEASE_CODEGEN_UNITS jobs=$CARGO_BUILD_JOBS cmake=$CMAKE_BUILD_PARALLEL_LEVEL NODE_OPTIONS='$NODE_OPTIONS'"
  echo "NOTE: artifacts from this profile are NOT byte-identical to the CI release profile (fat LTO). Runtime behaviour is the same; the build profile is recorded in the stage."
  BUILD_PROFILE="low-mem"
  if [ "$(uname -s)" = "Linux" ] && [ "$HOST_MEM_MB" -gt 0 ]; then
    HOST_SWAP_MB=$(ua_host_swap_mb)
    verdict_rc=0
    verdict=$(ua_build_mem_verdict "$HOST_MEM_MB" "$HOST_SWAP_MB") || verdict_rc=$?
    case "$verdict_rc" in
      2)
        # Not a warning: below this line the linker is killed by the OOM killer
        # after the entire dependency graph has been compiled, which on a 1 GB
        # VPS is 40-90 minutes of silence followed by exit 137. Refuse now and
        # print the exact commands, so the failure is one line the operator can
        # act on instead of a hang they have to diagnose.
        printf 'ERROR: not enough memory to compile (%s).\n' "$verdict" >&2
        printf '       The linker needs ~1.5GB of RAM+swap even with low-mem overrides.\n' >&2
        printf '       Add swap, then re-run:\n' >&2
        printf '         sudo fallocate -l 4G /swapfile && sudo chmod 600 /swapfile \\\n' >&2
        printf '           sudo mkswap /swapfile && sudo swapon /swapfile\n' >&2
        printf '       Or upgrade from a prebuilt release archive instead of source.\n' >&2
        die "insufficient memory for a source build"
        ;;
      1)
        echo "note: ${verdict}; the build will run Swap-backed and can take 1-3 hours on 1-2 vCPU."
        echo "      Add swap for headroom: sudo fallocate -l 4G /swapfile && sudo chmod 600 /swapfile && sudo mkswap /swapfile && sudo swapon /swapfile"
        ;;
    esac
  fi
fi
if [ "$NEED_CORE" = "1" ]; then
  if [ "$CLEAN_BUILD" = "1" ]; then
    echo "clean mode: cleaning workspace release artifacts"
    ( cd "$build_wt" && cargo clean --release 2>/dev/null || true )
  fi
  # Pass BLITZKRIEG_GIT_SHA, BLITZKRIEG_GIT_DIRTY=0, and BLITZKRIEG_BUILD_DATE
  # explicitly so Cargo always re-runs build_info/build.rs (via
  # rerun-if-env-changed) and stamps a clean target commit + fresh UTC build
  # timestamp into every release binary.
  BUILD_DATE=$(date -u +%Y%m%dT%H%M%SZ)
  BUILD_LOG="$build_wt/target/bk-build.log"
  mkdir -p "$build_wt/target"
  echo "build log: $BUILD_LOG"
  heartbeat_start "$BUILD_LOG"
  if [ "$FULL_WORKSPACE" = "1" ]; then
    build_logged "$build_wt" "$BUILD_LOG" env BLITZKRIEG_GIT_SHA="$SRC_SHORT" BLITZKRIEG_GIT_DIRTY=0 BLITZKRIEG_BUILD_DATE="$BUILD_DATE" cargo build --release --workspace --locked ||
      die "release build failed — see $BUILD_LOG (nothing was stopped or shipped)"
  else
    # Build core runtime packages plus every binary extension auto-discovered under extensions/*.
    # shellcheck disable=SC2086
    build_logged "$build_wt" "$BUILD_LOG" env BLITZKRIEG_GIT_SHA="$SRC_SHORT" BLITZKRIEG_GIT_DIRTY=0 BLITZKRIEG_BUILD_DATE="$BUILD_DATE" cargo build --release --locked -p blitzkrieg-launcher -p blitzkrieg-ui-panel -p polymarket-extension $EXT_BIN_PKGS ||
      die "release build failed — see $BUILD_LOG (nothing was stopped or shipped)"
  fi
  heartbeat_stop
else
  echo "skipping workspace Rust build (unchanged)"
fi

if [ "$NEED_RUST_STRATEGIES" = "1" ]; then
  if [ "$CLEAN_BUILD" = "1" ]; then
    echo "clean mode: cleaning Rust strategy release artifacts"
    ( cd "$build_wt/user_layer/parity_strategy" && cargo clean --release 2>/dev/null || true )
  fi
  STRAT_LOG="$build_wt/user_layer/parity_strategy/target/bk-build.log"
  mkdir -p "$build_wt/user_layer/parity_strategy/target"
  heartbeat_start "$STRAT_LOG"
  build_logged "$build_wt/user_layer/parity_strategy" "$STRAT_LOG" cargo build --release --locked ||
    die "Rust strategy cdylib build failed — see $STRAT_LOG (nothing was stopped or shipped)"
  heartbeat_stop
else
  echo "skipping Rust strategy cdylib build (scope=$scope_label, unchanged)"
fi

if [ "$NEED_WEBUI" = "1" ]; then
  ensure_node_env
  WEBUI_LOG="$build_wt/ui/webapp/webui/bk-webui-build.log"
  heartbeat_start "$WEBUI_LOG"
  (
    cd "$build_wt/ui/webapp/webui"
    if [ "$CLEAN_BUILD" = "1" ] || [ "$REBUILD_WEBUI" = "1" ]; then
      echo "forcing clean WebUI asset rebuild (clearing previous dist/)"
      rm -rf "$build_wt/ui/webapp/webui/dist"
    fi
    if [ "$CLEAN_BUILD" = "1" ] || ua_node_modules_stale "$build_wt/ui/webapp/webui"; then
      build_logged "$build_wt/ui/webapp/webui" "$WEBUI_LOG" npm ci || exit 1
    fi
    build_logged "$build_wt/ui/webapp/webui" "$WEBUI_LOG" npm run build
  ) || die "WebUI build failed — see $WEBUI_LOG (nothing was stopped or shipped)"
  heartbeat_stop
else
  echo "skipping WebUI build (unchanged)"
fi

step "3a. local gate: Rust binary smoke / lib tests (mode=$GATE_MODE)"
if [ "$NEED_CORE" = "1" ] || [ "$NEED_RUST_STRATEGIES" = "1" ]; then
  case "$GATE_MODE" in
    skip)
      echo "skipped Rust local gate (mode=skip)"
      ;;
    smoke|fast)
      # Default fast gate for production/VPS upgrades: avoid compiling a separate
      # cfg(test) harness binary (which under --release triggers whole-program
      # lto="fat" + codegen-units=1 across blitzkrieg-core and can take ~1 hour
      # on low-spec VPSs). CI already gates unit tests on main; here we verify
      # the freshly built release binaries directly in <1s.
      echo "binary smoke gate (skipping cargo test compilation; pass --unit-gate or --full-gate to run Rust lib tests)"
      ;;
    unit)
      # Opt-in unit smoke gate without --release (no fat LTO / codegen-units=1),
      # with debuginfo disabled to keep RAM/disk low, running all 5 core modules
      # in a single cargo test invocation.
      if ! gate_out=$(cd "$build_wt" && CARGO_TARGET_DIR="$build_wt/target" \
          CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_DEV_DEBUG=0 \
          cargo test -p blitzkrieg-core --lib --locked -- \
            sre::tests notify::tests startup_warmup_tests market::host::tests ipc::version::tests 2>&1); then
        printf '%s\n' "$gate_out" | tail -40 >&2
        die "blitzkrieg-core unit smoke gate failed — nothing was stopped or shipped"
      fi
      printf '%s\n' "$gate_out" | grep -E '^test result' | tail -3
      ;;
    full)
      # Opt-in full blitzkrieg-core lib test gate without --release (no fat LTO)
      # and with debuginfo disabled to avoid swap thrashing on low-RAM hosts.
      if ! gate_out=$(cd "$build_wt" && CARGO_TARGET_DIR="$build_wt/target" \
          CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_DEV_DEBUG=0 \
          cargo test -p blitzkrieg-core --lib --locked 2>&1); then
        printf '%s\n' "$gate_out" | tail -40 >&2
        die "blitzkrieg-core lib tests failed — nothing was stopped or shipped"
      fi
      printf '%s\n' "$gate_out" | grep -E '^test result' | tail -3
      ;;
    *)
      die "unknown BLITZKRIEG_UPGRADE_GATE_MODE: $GATE_MODE (expected: smoke, fast, unit, full, skip)"
      ;;
  esac
  if [ "$GATE_MODE" != "skip" ] && [ "$NEED_CORE" = "1" ]; then
    cli_ver=$("$build_wt/target/release/blitzkrieg" --version) ||
      die "built blitzkrieg binary failed --version smoke check"
    core_ver=$("$build_wt/target/release/blitzkrieg-core" --version) ||
      die "built blitzkrieg-core binary failed --version smoke check"
    printf 'binary smoke: blitzkrieg=%s blitzkrieg-core=%s\n' "$cli_ver" "$core_ver"
    case "$cli_ver" in
      *"g$SRC_SHORT"*) ;;
      *) die "blitzkrieg --version ($cli_ver) does not match target commit g$SRC_SHORT" ;;
    esac
    case "$core_ver" in
      *"g$SRC_SHORT"*) ;;
      *) die "blitzkrieg-core --version ($core_ver) does not match target commit g$SRC_SHORT" ;;
    esac
    case "$cli_ver$core_ver" in
      *dirty*) die "built release binaries carry dirty version stamp ($cli_ver / $core_ver)" ;;
    esac
    [ "$cli_ver" = "$core_ver" ] ||
      die "version mismatch between blitzkrieg ($cli_ver) and blitzkrieg-core ($core_ver)"
  fi
else
  echo "skipped (no Rust changes in plan)"
fi

step "3b. local gate: panel check:all"
if [ "$NEED_WEBUI" = "1" ]; then
  if ! panel_out=$(cd "$build_wt/ui/webapp/webui" && npm run check:all 2>&1); then
    printf '%s\n' "$panel_out" | grep -E 'RESULT: FAIL|error|✗' | head -20 >&2
    printf '%s\n' "$panel_out" | tail -20 >&2
    die "panel gates failed — nothing was stopped or shipped"
  fi
  printf '%s\n' "$panel_out" | grep -c 'RESULT: PASS' | sed 's/^/panel gates passed: /'
else
  echo "skipped (no WebUI changes in plan)"
fi

step "4. stage the release and report what it changes"
STAGE="$repo_root/target/upgrade-stage-$(date +%Y%m%dT%H%M%S)"
export STAGE
ua_stage
ua_prune_stages
ua_drift
echo "staged $(find "$STAGE" -type f | wc -l | tr -d ' ') files at $STAGE"

if [ "$CHECK_ONLY" = "1" ]; then
  printf '\nUPGRADE --check OK (built %s, scope=%s, mode=%s, gates green, release staged; live stack untouched)\n' \
    "$SRC_SHORT" "$scope_label" "$mode_label"
  exit 0
fi

NEED_RESTART=0
if [ "$NEED_CORE" = "1" ] || [ "$NEED_WEBUI" = "1" ] || \
   [ "$NEED_RUST_STRATEGIES" = "1" ] || [ "$NEED_LUA_STRATEGIES" = "1" ]; then
  NEED_RESTART=1
fi

RUNTIME_MGR=$(detect_runtime_manager)
ACTIVE_RUN_LOG="$RUN_LOG"
case "$RUNTIME_MGR" in
  daemon|launchd) ACTIVE_RUN_LOG="$repo_root/data/logs/blitzkrieg.log" ;;
esac

lock="$repo_root/data/trades/.core-lock"
if [ "$NEED_RESTART" = "1" ]; then
  step "5. stop the running stack (manager=$RUNTIME_MGR) and wait for the core to exit"
  stop_live_stack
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
else
  step "5. skip stack stop (scripts-only upgrade; live stack stays running)"
fi

step "6. install the release (previous versions kept as the rollback point)"
ROLLBACK="$repo_root/target/rollback-$(date +%Y%m%dT%H%M%S)"
export ROLLBACK
mkdir -p "$ROLLBACK"
printf '%s\n' "$ROLLBACK" > "$repo_root/target/.last-rollback"
ua_prune_rollbacks
ua_install
ua_verify
dylib_cnt=$(wc -l < "$STAGE/dylibs.list" | tr -d ' ')
lua_cnt=0
[ -f "$STAGE/lua_strategies.list" ] && lua_cnt=$(wc -l < "$STAGE/lua_strategies.list" | tr -d ' ')
script_cnt=0
[ -f "$STAGE/scripts.list" ] && script_cnt=$(wc -l < "$STAGE/scripts.list" | tr -d ' ')
echo "installed: core=$NEED_CORE dylibs=$dylib_cnt webui=$NEED_WEBUI lua_packages=$lua_cnt scripts=$script_cnt"
echo "rollback point: $ROLLBACK"

if [ "$NEED_RESTART" = "0" ]; then
  ua_mark_deployed
  printf '\nUPGRADE OK — scripts updated to %s (live stack untouched; rollback: %s)\n' \
    "$SRC_SHORT" "$ROLLBACK"
  exit 0
fi

# Restore the previous set and bring it back up. Used by every failure from here
# on: the stack must never be left stopped by a failed upgrade (#244).
rollback_and_die() {
  printf 'ERROR: %s\n' "$1" >&2
  tail -30 "$ACTIVE_RUN_LOG" >&2 || true
  stop_live_stack
  sleep 2
  ua_rollback
  start_live_stack || true
  sleep 10
  old=$(sed -n 's/.*"version":"\([^"]*\)".*/\1/p' "$lock" 2>/dev/null || true)
  die "$2; the running core is now ${old:-unknown} (rollback: $ROLLBACK)"
}

step "7. start the stack (manager=$RUNTIME_MGR) and verify identity within ${READY_DEADLINE}s"
start_live_stack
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
  if [ "$NEED_CORE" = "1" ]; then
    if grep -q "\"version\":\"[^\"]*g$SRC_SHORT[0-9a-f]*\"" "$lock" 2>/dev/null; then
      ready="$SRC_SHORT"
      break
    fi
  else
    live_pid=$(sed -n 's/.*"pid":\([0-9]*\).*/\1/p' "$lock" 2>/dev/null || true)
    live_ver=$(sed -n 's/.*"version":"\([^"]*\)".*/\1/p' "$lock" 2>/dev/null || true)
    if [ -n "$live_pid" ] && [ -n "$live_ver" ] && kill -0 "$live_pid" 2>/dev/null; then
      ready="$live_ver"
      break
    fi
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
PANEL_ADDR=$(ua_panel_addr "")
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

ua_mark_deployed

printf '\nUPGRADE OK — production now runs %s (scope=%s, mode=%s, rollback: %s)\n' \
  "$SRC_SHORT" "$scope_label" "$mode_label" "$ROLLBACK"
