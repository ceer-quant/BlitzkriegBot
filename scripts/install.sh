#!/usr/bin/env bash
# BlitzkriegBot 一键交互式安装与环境配置程序
# 支持 Linux (x86_64) 与 macOS (Apple Silicon / aarch64)
#
# 用法:
#   bash scripts/install.sh
#   bash scripts/install.sh --help

set -euo pipefail

REPO_URL="https://github.com/BlitzkriegBot/BlitzkriegBot"
REPO_GIT_URL="https://github.com/BlitzkriegBot/BlitzkriegBot.git"
RELEASES_URL="https://github.com/BlitzkriegBot/BlitzkriegBot/releases"
RUSTUP_URL="https://sh.rustup.rs"

# 颜色与输出辅助
if [ -t 1 ]; then
  C_RESET='\033[0m'
  C_BOLD='\033[1m'
  C_GREEN='\033[0;32m'
  C_YELLOW='\033[0;33m'
  C_RED='\033[0;31m'
  C_CYAN='\033[0;36m'
else
  C_RESET=''
  C_BOLD=''
  C_GREEN=''
  C_YELLOW=''
  C_RED=''
  C_CYAN=''
fi

info()  { printf "${C_CYAN}[INFO]${C_RESET} %s\n" "$*"; }
ok()    { printf "${C_GREEN}[OK]${C_RESET}   %s\n" "$*"; }
warn()  { printf "${C_YELLOW}[WARN]${C_RESET} %s\n" "$*"; }
err()   { printf "${C_RED}[ERR]${C_RESET}  %s\n" "$*" >&2; }
step()  { printf "\n${C_BOLD}==> %s${C_RESET}\n" "$*"; }

usage() {
  cat <<'EOF'
BlitzkriegBot 一键交互式安装程序

用法:
  bash scripts/install.sh [选项]

选项:
  -h, --help      显示本帮助信息
  --dir <path>    指定安装或源码目录（默认交互询问）

功能:
  1. 自动检测系统架构（Linux x86_64 / macOS arm64）与 WSL2 环境
  2. 自动检测并按需安装/更新系统依赖（curl、tar、openssl、git、Rust、Node.js、低内存 Swap）
  3. 交互选择「预编译发行包（推荐，免编译）」或「源码编译安装（含 Vue WebUI）」
  4. 交互式配置 .env（自动生成加密主密钥 BLITZKRIEG_DB_KEY、面板账号密码，询问是否开启 WebUI 外部访问 0.0.0.0:51888 及代理）
  5. 可选一键安装系统服务或后台启动（默认 dry 模拟模式）
EOF
}

TARGET_DIR_ARG=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    -h|--help)
      usage
      exit 0
      ;;
    --dir)
      shift
      TARGET_DIR_ARG="${1:-}"
      [ -n "$TARGET_DIR_ARG" ] || { err "--dir 需要指定路径"; exit 2; }
      ;;
    *)
      err "未知参数: $1"
      usage
      exit 2
      ;;
  esac
  shift
done

# ── 交互输入辅助（兼容 curl | bash 管道场景） ───────────────────────────────
read_tty() {
  local __var_name="$1"
  local __prompt="$2"
  local __silent="${3:-0}"
  local __val=""
  if [ -t 0 ]; then
    if [ "$__silent" -eq 1 ]; then
      printf "%s" "$__prompt"
      read -rs __val || true
      printf "\n"
    else
      printf "%s" "$__prompt"
      read -r __val || true
    fi
  elif [ -r /dev/tty ]; then
    if [ "$__silent" -eq 1 ]; then
      printf "%s" "$__prompt" >/dev/tty
      read -rs __val </dev/tty || true
      printf "\n" >/dev/tty
    else
      printf "%s" "$__prompt" >/dev/tty
      read -r __val </dev/tty || true
    fi
  else
    __val=""
  fi
  printf -v "$__var_name" '%s' "$__val"
}

ask_yes_no() {
  local prompt="$1"
  local default="${2:-Y}" # Y 或 N
  local hint="[Y/n]"
  [ "$default" = "N" ] && hint="[y/N]"
  local ans=""
  while true; do
    read_tty ans "${prompt} ${hint}: "
    ans="${ans:-$default}"
    case "$ans" in
      [Yy]|[Yy][Ee][Ss]) return 0 ;;
      [Nn]|[Nn][Oo])     return 1 ;;
      *) echo "请输入 y 或 n。" ;;
    esac
  done
}

ask_input() {
  local __var="$1"
  local prompt="$2"
  local default="${3:-}"
  local val=""
  if [ -n "$default" ]; then
    read_tty val "${prompt} [默认: ${default}]: "
    val="${val:-$default}"
  else
    read_tty val "${prompt}: "
  fi
  printf -v "$__var" '%s' "$val"
}

# ── 环境与权限辅助 ────────────────────────────────────────────────────────────
run_priv() {
  if [ "$(id -u)" -eq 0 ]; then
    "$@"
  elif command -v sudo >/dev/null 2>&1; then
    sudo "$@"
  else
    err "需要 root 或 sudo 权限执行: $*"
    return 1
  fi
}

run_priv_env() {
  if [ "$(id -u)" -eq 0 ]; then
    "$@"
  elif command -v sudo >/dev/null 2>&1; then
    sudo -E "$@"
  else
    err "需要 root 或 sudo 权限执行: $*"
    return 1
  fi
}

detect_pkg_mgr() {
  if command -v apt-get >/dev/null 2>&1; then
    echo "apt"
  elif command -v dnf >/dev/null 2>&1; then
    echo "dnf"
  elif command -v yum >/dev/null 2>&1; then
    echo "yum"
  elif command -v pacman >/dev/null 2>&1; then
    echo "pacman"
  elif command -v apk >/dev/null 2>&1; then
    echo "apk"
  elif command -v brew >/dev/null 2>&1; then
    echo "brew"
  else
    echo "unknown"
  fi
}

install_sys_packages() {
  local pkgs=("$@")
  [ "${#pkgs[@]}" -eq 0 ] && return 0
  local mgr
  mgr="$(detect_pkg_mgr)"
  case "$mgr" in
    apt)
      run_priv apt-get update -y
      run_priv apt-get install -y "${pkgs[@]}"
      ;;
    dnf)
      run_priv dnf install -y "${pkgs[@]}"
      ;;
    yum)
      run_priv yum install -y "${pkgs[@]}"
      ;;
    pacman)
      run_priv pacman -Sy --noconfirm "${pkgs[@]}"
      ;;
    apk)
      run_priv apk add --no-cache "${pkgs[@]}"
      ;;
    brew)
      brew install "${pkgs[@]}"
      ;;
    *)
      err "未能识别包管理器，请手动安装: ${pkgs[*]}"
      return 1
      ;;
  esac
}

get_ram_mb() {
  if [ -r /proc/meminfo ]; then
    awk '/MemTotal:/ {printf "%d", $2/1024}' /proc/meminfo
  elif command -v sysctl >/dev/null 2>&1; then
    local bytes
    bytes="$(sysctl -n hw.memsize 2>/dev/null || echo 0)"
    echo $((bytes / 1024 / 1024))
  else
    echo 0
  fi
}

has_swap() {
  if [ -r /proc/swaps ]; then
    [ "$(wc -l < /proc/swaps)" -gt 1 ]
  else
    return 0
  fi
}

# ── 1. 系统检测 ──────────────────────────────────────────────────────────────
step "1/5 检测系统环境"

OS_RAW="$(uname -s)"
ARCH_RAW="$(uname -m)"
TARGET_TRIPLE=""
IS_WSL=0

case "${OS_RAW}:${ARCH_RAW}" in
  Linux:x86_64|Linux:amd64)
    TARGET_TRIPLE="x86_64-unknown-linux-gnu"
    ;;
  Darwin:arm64|Darwin:aarch64)
    TARGET_TRIPLE="aarch64-apple-darwin"
    ;;
  Darwin:x86_64)
    warn "检测到 macOS Intel (x86_64)：官方预编译包仅提供 Apple Silicon (aarch64) 与 Linux x86_64，建议使用源码编译。"
    ;;
  *)
    warn "当前平台 (${OS_RAW} / ${ARCH_RAW}) 暂无官方预编译包，仅支持尝试源码编译。"
    ;;
esac

if [ "$OS_RAW" = "Linux" ] && grep -qiE 'microsoft|wsl' /proc/version 2>/dev/null; then
  IS_WSL=1
  info "检测到 WSL2 环境。"
  case "$PWD" in
    /mnt/[a-zA-Z]/*)
      warn "当前目录位于 Windows 挂载盘 ($PWD)，I/O 性能极慢。强烈建议在 WSL 家目录 (~/) 下安装！"
      ;;
  esac
fi

RAM_MB="$(get_ram_mb)"
ok "系统: ${OS_RAW} ${ARCH_RAW} | 内存: ${RAM_MB} MB | 目标架构: ${TARGET_TRIPLE:-源码自建}"

# ── 2. 基础工具与运行环境检查 ────────────────────────────────────────────────
step "2/5 检查并准备基础环境"

MISSING_BASE=()
for cmd in curl tar openssl; do
  command -v "$cmd" >/dev/null 2>&1 || MISSING_BASE+=("$cmd")
done

if [ "${#MISSING_BASE[@]}" -gt 0 ]; then
  warn "缺少基础工具: ${MISSING_BASE[*]}"
  if ask_yes_no "是否立即自动安装缺少的基础工具？" "Y"; then
    install_sys_packages "${MISSING_BASE[@]}"
    ok "基础工具安装完成。"
  else
    err "缺少基础工具无法继续，请先安装: ${MISSING_BASE[*]}"
    exit 1
  fi
else
  ok "基础工具 (curl / tar / openssl) 已就绪。"
fi

# 检查当前目录是否已在 BlitzkriegBot 源码仓库中
IN_SOURCE_REPO=0
if [ -f "Cargo.toml" ] && grep -q 'name = "blitzkrieg-launcher"' Cargo.toml 2>/dev/null && [ -f "scripts/upgrade.sh" ]; then
  IN_SOURCE_REPO=1
  info "检测到当前目录已是 BlitzkriegBot 源码仓库: $PWD"
fi

# ── 3. 选择安装方式 ──────────────────────────────────────────────────────────
step "3/5 选择安装方式"

INSTALL_MODE="release"
if [ "$IN_SOURCE_REPO" -eq 1 ]; then
  echo "  [1] 运行官方升级脚本 scripts/upgrade.sh（当前仓库已是源码目录）"
  echo "  [2] 重新源码编译并交互配置环境（含 Vue WebUI 与 blitzkrieg 命令）"
  echo "  [3] 下载最新预编译发行包到指定目录"
  mode_choice=""
  ask_input mode_choice "请选择 [1/2/3]" "2"
  case "$mode_choice" in
    1) INSTALL_MODE="upgrade" ;;
    2) INSTALL_MODE="source" ;;
    3) INSTALL_MODE="release" ;;
    *) warn "无效输入，默认选择 [2] 源码编译配置"; INSTALL_MODE="source" ;;
  esac
else
  if [ -n "$TARGET_TRIPLE" ]; then
    echo "  [1] 下载预编译发行包（推荐：免编译、无需 Rust/Node.js，约 10 秒完成）"
    echo "  [2] 从源码编译安装（自动安装 Rust / Node.js / 构建工具，适合开发者）"
    mode_choice=""
    ask_input mode_choice "请选择 [1/2]" "1"
    case "$mode_choice" in
      1) INSTALL_MODE="release" ;;
      2) INSTALL_MODE="source" ;;
      *) warn "无效输入，默认选择 [1] 预编译发行包"; INSTALL_MODE="release" ;;
    esac
  else
    warn "当前架构无官方预编译包，将使用 [2] 从源码编译安装。"
    INSTALL_MODE="source"
  fi
fi

if [ "$INSTALL_MODE" = "upgrade" ]; then
  if ask_yes_no "是否先运行 blitzkrieg upgrade（scripts/upgrade.sh）完成升级？" "Y"; then
    bash scripts/upgrade.sh
  fi
  WORK_DIR="$PWD"
fi

# ── 3A. 预编译发行包安装 ─────────────────────────────────────────────────────
if [ "$INSTALL_MODE" = "release" ]; then
  DEFAULT_INSTALL_DIR="$HOME/BlitzkriegBot"
  [ -n "$TARGET_DIR_ARG" ] && DEFAULT_INSTALL_DIR="$TARGET_DIR_ARG"
  ask_input WORK_DIR "请输入安装目录" "$DEFAULT_INSTALL_DIR"
  mkdir -p "$WORK_DIR"
  WORK_DIR="$(cd "$WORK_DIR" && pwd)"

  info "正在查询最新 Release 版本..."
  LATEST_URL="$(printf '%s/%s' "$RELEASES_URL" "latest")"
  EFFECTIVE_URL="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "$LATEST_URL" || true)"
  TAG="${EFFECTIVE_URL##*/}"
  if [ -z "$TAG" ] || [ "$TAG" = "latest" ]; then
    err "无法从 ${LATEST_URL} 获取最新版本号，请检查网络或代理后重试。"
    exit 1
  fi
  VERSION="${TAG#v}"
  ASSET_NAME="blitzkrieg-${VERSION}-${TARGET_TRIPLE}.tar.gz"
  ASSET_URL="$(printf '%s/download/%s/%s' "$RELEASES_URL" "$TAG" "$ASSET_NAME")"
  SUMS_URL="$(printf '%s/download/%s/%s' "$RELEASES_URL" "$TAG" "SHA256SUMS")"

  info "最新版本: ${TAG} | 安装包: ${ASSET_NAME}"
  TMP_DL="$(mktemp -d)"
  trap 'rm -rf "$TMP_DL"' EXIT

  info "正在下载发行包与校验文件..."
  curl -fL --progress-bar -o "${TMP_DL}/${ASSET_NAME}" "$ASSET_URL"
  if curl -fsSL -o "${TMP_DL}/SHA256SUMS" "$SUMS_URL"; then
    expected_sha="$(grep " ${ASSET_NAME}\$" "${TMP_DL}/SHA256SUMS" | awk '{print $1}' || true)"
    if [ -n "$expected_sha" ]; then
      if command -v sha256sum >/dev/null 2>&1; then
        actual_sha="$(sha256sum "${TMP_DL}/${ASSET_NAME}" | awk '{print $1}')"
      else
        actual_sha="$(shasum -a 256 "${TMP_DL}/${ASSET_NAME}" | awk '{print $1}')"
      fi
      if [ "$expected_sha" != "$actual_sha" ]; then
        err "SHA256 校验失败！预期: ${expected_sha}，实际: ${actual_sha}"
        exit 1
      fi
      ok "SHA256 校验通过。"
    fi
  else
    warn "未获取到 SHA256SUMS，跳过校验。"
  fi

  if [ -d "${WORK_DIR}/data" ] || [ -f "${WORK_DIR}/.env" ]; then
    info "检测到已有 data/ 或 .env，将完整保留现有数据与配置。"
  fi

  info "正在解压到 ${WORK_DIR}..."
  tar -xzf "${TMP_DL}/${ASSET_NAME}" -C "${TMP_DL}"
  # 发行包可能带顶层目录或直接平铺
  EXTRACT_SRC="$TMP_DL"
  if [ ! -x "${TMP_DL}/bin/blitzkrieg" ]; then
    sub_dir="$(find "$TMP_DL" -maxdepth 2 -type f -name "blitzkrieg" -path "*/bin/blitzkrieg" | head -n1 | xargs -I{} dirname "{}" | xargs -I{} dirname "{}" || true)"
    [ -n "$sub_dir" ] && EXTRACT_SRC="$sub_dir"
  fi

  if [ -x "${EXTRACT_SRC}/bin/blitzkrieg" ]; then
    mkdir -p "${WORK_DIR}/bin"
    cp -Rf "${EXTRACT_SRC}/bin/"* "${WORK_DIR}/bin/"
    [ -f "${EXTRACT_SRC}/.env.example" ] && cp -f "${EXTRACT_SRC}/.env.example" "${WORK_DIR}/.env.example"
    [ -d "${EXTRACT_SRC}/user_layer" ] && cp -Rf "${EXTRACT_SRC}/user_layer" "${WORK_DIR}/"
    [ -d "${EXTRACT_SRC}/ui" ] && cp -Rf "${EXTRACT_SRC}/ui" "${WORK_DIR}/"
  else
    # 兜底全量同步（不覆盖已有 .env 和 data）
    cp -Rf "${EXTRACT_SRC}/"* "${WORK_DIR}/" 2>/dev/null || true
    rm -f "${WORK_DIR}/${ASSET_NAME}" "${WORK_DIR}/SHA256SUMS"
  fi
  ok "发行包安装完成: ${WORK_DIR}"

  if ask_yes_no "是否将 blitzkrieg 命令快捷方式安装到 ~/.local/bin（方便全局直接运行）？" "Y"; then
    mkdir -p "$HOME/.local/bin"
    cat > "$HOME/.local/bin/blitzkrieg" <<EOF
#!/bin/sh
# BlitzkriegBot release shim — generated by scripts/install.sh
cd "$WORK_DIR" || exit 1
exec "$WORK_DIR/bin/blitzkrieg" "\$@"
EOF
    chmod +x "$HOME/.local/bin/blitzkrieg"
    ok "已安装命令: $HOME/.local/bin/blitzkrieg"
    case ":$PATH:" in
      *":$HOME/.local/bin:"*) ;;
      *) warn "请将 ~/.local/bin 加入 PATH：export PATH=\"\$HOME/.local/bin:\$PATH\"" ;;
    esac
  fi
fi

# ── 3B. 源码编译安装 ─────────────────────────────────────────────────────────
if [ "$INSTALL_MODE" = "source" ]; then
  # 检查 git 与系统编译依赖
  BUILD_DEPS=()
  command -v git >/dev/null 2>&1 || BUILD_DEPS+=(git)
  if [ "$OS_RAW" = "Linux" ]; then
    mgr="$(detect_pkg_mgr)"
    case "$mgr" in
      apt)
        command -v gcc >/dev/null 2>&1 || BUILD_DEPS+=(build-essential)
        command -v pkg-config >/dev/null 2>&1 || BUILD_DEPS+=(pkg-config)
        dpkg -s libssl-dev >/dev/null 2>&1 || BUILD_DEPS+=(libssl-dev)
        ;;
      dnf|yum)
        command -v gcc >/dev/null 2>&1 || BUILD_DEPS+=(gcc gcc-c++ make)
        command -v pkg-config >/dev/null 2>&1 || BUILD_DEPS+=(pkgconfig)
        rpm -q openssl-devel >/dev/null 2>&1 || BUILD_DEPS+=(openssl-devel)
        ;;
    esac
  elif [ "$OS_RAW" = "Darwin" ]; then
    if ! xcode-select -p >/dev/null 2>&1; then
      warn "未检测到 Xcode Command Line Tools，正在触发安装（请在弹窗中点击安装）..."
      xcode-select --install || true
    fi
  fi

  if [ "${#BUILD_DEPS[@]}" -gt 0 ]; then
    warn "缺少源码编译所需系统依赖: ${BUILD_DEPS[*]}"
    if ask_yes_no "是否自动安装上述系统编译依赖？" "Y"; then
      install_sys_packages "${BUILD_DEPS[@]}"
      ok "系统编译依赖已就绪。"
    else
      err "缺少编译依赖，无法继续。"
      exit 1
    fi
  fi

  # 低内存 VPS Swap 检查
  if [ "$OS_RAW" = "Linux" ] && [ "$RAM_MB" -gt 0 ] && [ "$RAM_MB" -le 4096 ] && ! has_swap; then
    warn "检测到物理内存为 ${RAM_MB} MB（≤ 4 GB）且未配置 Swap，链接阶段可能 OOM。"
    if ask_yes_no "是否自动创建 4 GB /swapfile 以防编译内存溢出？" "Y"; then
      run_priv fallocate -l 4G /swapfile || run_priv dd if=/dev/zero of=/swapfile bs=1M count=4096
      run_priv chmod 600 /swapfile
      run_priv mkswap /swapfile
      run_priv swapon /swapfile
      ok "已启用 4 GB /swapfile。"
    fi
  fi

  # Rust 工具链检查与安装/更新
  [ -f "$HOME/.cargo/env" ] && source "$HOME/.cargo/env"
  if ! command -v cargo >/dev/null 2>&1; then
    warn "未检测到 Rust (cargo / rustc)。"
    if ask_yes_no "是否自动安装 Rust 工具链（rustup）？" "Y"; then
      curl --proto '=https' --tlsv1.2 -sSf "$RUSTUP_URL" | sh -s -- -y
      [ -f "$HOME/.cargo/env" ] && source "$HOME/.cargo/env"
      ok "Rust 安装完成: $(rustc --version)"
    else
      err "缺少 Rust 工具链，无法编译源码。"
      exit 1
    fi
  else
    ok "检测到 Rust: $(rustc --version)"
    if ask_yes_no "是否更新 Rust 工具链 (rustup update)？" "N"; then
      rustup update stable
    fi
  fi

  # Node.js 检查与强制自动升级/重装（项目需要 Node.js 22.6+，支持 --experimental-strip-types 与 Vite 7）
  node_is_ready() {
    command -v node >/dev/null 2>&1 || return 1
    command -v npm >/dev/null 2>&1 || return 1
    local node_major
    node_major="$(node -v 2>/dev/null | sed -E 's/^v([0-9]+).*/\1/')"
    case "$node_major" in
      ''|*[!0-9]*) return 1 ;;
    esac
    [ "$node_major" -ge 22 ] || return 1
    node --experimental-strip-types -e '' >/dev/null 2>&1
  }

  ensure_latest_node() {
    if node_is_ready; then
      ok "检测到 Node.js: $(node -v) (npm $(npm -v))"
      return 0
    fi

    local cur_node
    cur_node="$(node -v 2>/dev/null || echo '未安装')"
    warn "当前 Node.js 版本不满足要求 (${cur_node})，项目构建需要 Node.js 22.6+ (LTS)，正在自动升级/重装最新 Node.js 22 LTS..."

    # 1. 若已安装 nvm，优先通过 nvm 安装并切换到 Node 22 LTS
    if [ -s "${NVM_DIR:-$HOME/.nvm}/nvm.sh" ]; then
      info "检测到 nvm，正在通过 nvm 安装并切换至 Node.js 22 LTS..."
      set +u
      # shellcheck disable=SC1091
      . "${NVM_DIR:-$HOME/.nvm}/nvm.sh"
      nvm install 22 || true
      nvm alias default 22 || true
      nvm use 22 || true
      set -u
      hash -r 2>/dev/null || true
      if node_is_ready; then
        ok "Node.js 已就绪: $(node -v) (npm $(npm -v))"
        return 0
      fi
    fi

    # 2. 按系统包管理器卸载旧版冲突包并安装最新 Node.js 22 LTS
    local mgr
    mgr="$(detect_pkg_mgr)"
    case "$mgr" in
      apt)
        info "正在清理系统旧版 Node.js / npm 发行版包（防止与 NodeSource 冲突或残留 v18）..."
        run_priv apt-get remove -y nodejs npm nodejs-doc libnode-dev 2>/dev/null || true
        run_priv apt-get autoremove -y 2>/dev/null || true
        run_priv apt-get update -y
        run_priv apt-get install -y ca-certificates curl gnupg
        info "正在配置 NodeSource 22.x 仓库并安装最新 Node.js 22 LTS..."
        curl -fsSL https://deb.nodesource.com/setup_22.x | run_priv_env bash -
        run_priv apt-get install -y nodejs
        ;;
      dnf)
        info "正在清理系统旧版 Node.js / npm 发行版包..."
        run_priv dnf remove -y nodejs npm 2>/dev/null || true
        info "正在配置 NodeSource 22.x 仓库并安装最新 Node.js 22 LTS..."
        curl -fsSL https://rpm.nodesource.com/setup_22.x | run_priv_env bash -
        run_priv dnf install -y nodejs
        ;;
      yum)
        info "正在清理系统旧版 Node.js / npm 发行版包..."
        run_priv yum remove -y nodejs npm 2>/dev/null || true
        info "正在配置 NodeSource 22.x 仓库并安装最新 Node.js 22 LTS..."
        curl -fsSL https://rpm.nodesource.com/setup_22.x | run_priv_env bash -
        run_priv yum install -y nodejs
        ;;
      brew)
        info "正在通过 Homebrew 安装/升级最新 Node.js..."
        brew install node || brew upgrade node || true
        hash -r 2>/dev/null || true
        if ! node_is_ready; then
          brew install node@22 || brew upgrade node@22 || true
          local brew_node_prefix
          brew_node_prefix="$(brew --prefix node@22 2>/dev/null || true)"
          if [ -n "$brew_node_prefix" ] && [ -d "$brew_node_prefix/bin" ]; then
            export PATH="${brew_node_prefix}/bin:${PATH}"
          fi
        fi
        ;;
      pacman)
        run_priv pacman -Sy --noconfirm nodejs npm
        ;;
      apk)
        run_priv apk add --no-cache nodejs npm
        ;;
      *)
        err "未能识别包管理器，无法自动安装 Node.js 22 LTS，请手动安装 Node.js 22.6+ 后重试。"
        exit 1
        ;;
    esac

    hash -r 2>/dev/null || true
    # 若 /usr/local/bin 等路径残留旧版 node 遮蔽了系统新装的 /usr/bin/node，优先切到 /usr/bin
    if ! node_is_ready && [ -x /usr/bin/node ] && [ -x /usr/bin/npm ] && /usr/bin/node --experimental-strip-types -e '' >/dev/null 2>&1; then
      warn "检测到 PATH 中存在旧版 Node.js ($(command -v node 2>/dev/null || echo unknown))，当前会话优先使用 /usr/bin/node。"
      export PATH="/usr/bin:${PATH}"
      hash -r 2>/dev/null || true
    fi

    if node_is_ready; then
      ok "Node.js 已就绪: $(node -v) (npm $(npm -v))"
    else
      err "Node.js 自动升级/重装后版本仍不满足要求（当前: $(node -v 2>/dev/null || echo '未安装')，需要 >= 22.6 且包含 npm）。"
      err "请手动清理旧版 Node.js 并安装 Node.js 22 LTS 后重试：https://nodejs.org/"
      exit 1
    fi
  }

  ensure_latest_node

  # 准备源码目录
  if [ "$IN_SOURCE_REPO" -eq 1 ]; then
    WORK_DIR="$PWD"
    if ask_yes_no "是否先拉取最新代码 (git pull --ff-only)？" "N"; then
      git pull --ff-only || warn "git pull 未能快进，将使用当前本地代码继续编译。"
    fi
  else
    DEFAULT_SRC_DIR="$HOME/BlitzkriegBot"
    [ -n "$TARGET_DIR_ARG" ] && DEFAULT_SRC_DIR="$TARGET_DIR_ARG"
    ask_input WORK_DIR "请输入源码克隆与安装目录" "$DEFAULT_SRC_DIR"
    if [ -d "${WORK_DIR}/.git" ]; then
      info "目录已存在 Git 仓库: ${WORK_DIR}"
      cd "$WORK_DIR"
      if ask_yes_no "是否拉取最新代码 (git pull --ff-only)？" "Y"; then
        git pull --ff-only || warn "git pull 失败，使用现有代码继续。"
      fi
    else
      mkdir -p "$(dirname "$WORK_DIR")"
      git clone "$REPO_GIT_URL" "$WORK_DIR"
      cd "$WORK_DIR"
    fi
    WORK_DIR="$(pwd)"
  fi

  # 编译 Rust 与 Vue WebUI
  cd "$WORK_DIR"
  if [ "$RAM_MB" -gt 0 ] && [ "$RAM_MB" -le 4096 ]; then
    info "检测到低内存主机 (${RAM_MB} MB)，自动启用低内存编译参数 (LTO=off, jobs=1)..."
    CARGO_PROFILE_RELEASE_LTO=off \
    CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 \
    CARGO_BUILD_JOBS=1 \
      cargo build --release --locked -p blitzkrieg-launcher -p blitzkrieg-ui-panel -p polymarket-extension
    (cd ui/webapp/webui && NODE_OPTIONS="--max-old-space-size=1024" npm ci && NODE_OPTIONS="--max-old-space-size=1024" npm run build)
  else
    info "正在编译 Rust 工作区 (release)..."
    cargo build --release --workspace --locked
    info "正在构建 Vue WebUI (ui/webapp/webui)..."
    (cd ui/webapp/webui && npm ci && npm run build)
  fi
  ok "源码与 WebUI 编译完成。"

  if ask_yes_no "是否安装全局 blitzkrieg 命令快捷方式 (scripts/install-blitzkrieg-shim.sh)？" "Y"; then
    bash scripts/install-blitzkrieg-shim.sh
  fi
fi

# ── 4. 交互式配置 .env ──────────────────────────────────────────────────────
step "4/5 交互式配置 .env"

cd "$WORK_DIR"
ENV_FILE="${WORK_DIR}/.env"
CONFIGURE_ENV=1

if [ -f "$ENV_FILE" ]; then
  warn "检测到已存在配置文件: ${ENV_FILE}"
  if ! ask_yes_no "是否重新配置 .env（选 No 将保留现有配置不变）？" "N"; then
    CONFIGURE_ENV=0
    ok "保留现有 .env 配置。"
  else
    cp "$ENV_FILE" "${ENV_FILE}.bak.$(date +%Y%m%d%H%M%S)"
    info "已备份原 .env。"
  fi
fi

set_env_kv() {
  local file="$1"
  local key="$2"
  local val="$3"
  local escaped_val
  escaped_val="$(printf '%s' "$val" | sed 's/[&/\]/\\&/g')"
  if grep -qE "^#?[[:space:]]*${key}=" "$file" 2>/dev/null; then
    # 兼容 macOS 与 GNU sed
    local tmp_f="${file}.tmp.$$"
    awk -v k="$key" -v v="$val" '
      BEGIN { done=0 }
      $0 ~ ("^#?[[:space:]]*" k "=") && !done { print k "=" v; done=1; next }
      { print }
      END { if (!done) print k "=" v }
    ' "$file" > "$tmp_f" && mv "$tmp_f" "$file"
  else
    printf '%s=%s\n' "$key" "$val" >> "$file"
  fi
}

PANEL_ADDR_VAL="127.0.0.1:51888"
SHOWN_USER=""
SHOWN_PASS=""

if [ "$CONFIGURE_ENV" -eq 1 ]; then
  if [ -f "${WORK_DIR}/.env.example" ] && [ ! -f "$ENV_FILE" ]; then
    cp "${WORK_DIR}/.env.example" "$ENV_FILE"
  elif [ ! -f "$ENV_FILE" ]; then
    cat > "$ENV_FILE" <<'EOF'
DRY_RUN=true
BLITZKRIEG_PANEL_USER=
BLITZKRIEG_PANEL_PASSWORD=
BLITZKRIEG_DB_KEY=
BLITZKRIEG_PANEL_ADDR=127.0.0.1:51888
EOF
  fi

  # 强制安全默认 DRY_RUN=true
  set_env_kv "$ENV_FILE" "DRY_RUN" "true"
  info "已设置安全默认 DRY_RUN=true（仅模拟运行，不触碰真实资金）。"

  # BLITZKRIEG_DB_KEY
  existing_db_key="$(grep -E '^BLITZKRIEG_DB_KEY=' "$ENV_FILE" 2>/dev/null | head -n1 | cut -d= -f2- || true)"
  if [ -z "$existing_db_key" ]; then
    db_key="$(openssl rand -base64 32)"
    set_env_kv "$ENV_FILE" "BLITZKRIEG_DB_KEY" "$db_key"
    ok "已自动生成 32 字节加密主密钥 BLITZKRIEG_DB_KEY（请妥善备份 .env）。"
  else
    ok "保留现有的 BLITZKRIEG_DB_KEY。"
  fi

  # 面板账号密码
  if ask_yes_no "是否自动生成随机 WebUI 面板登录账号与密码（选 No 可手动输入）？" "Y"; then
    panel_user="bk_panel_$(openssl rand -hex 4)"
    panel_pass="$(openssl rand -hex 12)"
  else
    ask_input panel_user "请输入面板用户名 (BLITZKRIEG_PANEL_USER)" "admin"
    while true; do
      read_tty panel_pass "请输入面板密码 (BLITZKRIEG_PANEL_PASSWORD，输入时隐藏): " 1
      [ -n "$panel_pass" ] && break
      echo "密码不能为空，请重新输入。"
    done
  fi
  set_env_kv "$ENV_FILE" "BLITZKRIEG_PANEL_USER" "$panel_user"
  set_env_kv "$ENV_FILE" "BLITZKRIEG_PANEL_PASSWORD" "$panel_pass"
  SHOWN_USER="$panel_user"
  SHOWN_PASS="$panel_pass"

  # 询问是否开启 WebUI 外部访问 (0.0.0.0:51888)
  if ask_yes_no "是否开启 WebUI 外部访问（改为 0.0.0.0:51888，方便云服务器远程访问；选 No 仅本机 127.0.0.1:51888）？" "N"; then
    PANEL_ADDR_VAL="0.0.0.0:51888"
    set_env_kv "$ENV_FILE" "BLITZKRIEG_PANEL_ADDR" "$PANEL_ADDR_VAL"
    ok "已开启 WebUI 外部访问: BLITZKRIEG_PANEL_ADDR=0.0.0.0:51888"
    warn "请确认服务器防火墙 / 安全组已放行 TCP 51888 端口，并妥善保管面板登录凭证。"
  else
    PANEL_ADDR_VAL="127.0.0.1:51888"
    set_env_kv "$ENV_FILE" "BLITZKRIEG_PANEL_ADDR" "$PANEL_ADDR_VAL"
    ok "WebUI 仅监听本机回环地址: BLITZKRIEG_PANEL_ADDR=127.0.0.1:51888"
  fi

  # 可选代理配置
  if ask_yes_no "服务器是否需要配置网络代理 (HTTP_PROXY / HTTPS_PROXY)？" "N"; then
    proxy_url=""
    ask_input proxy_url "请输入代理地址（例如 127.0.0.1:7890 的 http 代理）" ""
    if [ -n "$proxy_url" ]; then
      set_env_kv "$ENV_FILE" "HTTP_PROXY" "$proxy_url"
      set_env_kv "$ENV_FILE" "HTTPS_PROXY" "$proxy_url"
      ok "已写入 HTTP_PROXY / HTTPS_PROXY。"
    fi
  fi

  chmod 600 "$ENV_FILE"
  ok ".env 配置完成并已设置权限 chmod 600。"
else
  PANEL_ADDR_VAL="$(grep -E '^BLITZKRIEG_PANEL_ADDR=' "$ENV_FILE" 2>/dev/null | head -n1 | cut -d= -f2- || echo '127.0.0.1:51888')"
  [ -z "$PANEL_ADDR_VAL" ] && PANEL_ADDR_VAL="127.0.0.1:51888"
fi

# ── 5. 启动与系统服务托管 ────────────────────────────────────────────────────
step "5/5 启动 BlitzkriegBot"

BK_BIN=""
if command -v blitzkrieg >/dev/null 2>&1; then
  BK_BIN="blitzkrieg"
elif [ -x "${WORK_DIR}/bin/blitzkrieg" ]; then
  BK_BIN="${WORK_DIR}/bin/blitzkrieg"
elif [ -x "${WORK_DIR}/target/release/blitzkrieg" ]; then
  BK_BIN="${WORK_DIR}/target/release/blitzkrieg"
fi

if [ -n "$BK_BIN" ]; then
  if ask_yes_no "是否立即安装为系统服务并以后台 dry 模式启动（支持开机自启与 7x24 运行）？" "Y"; then
    "$BK_BIN" service install --mode dry --replace || {
      warn "系统服务安装未成功，尝试直接后台启动..."
      "$BK_BIN" start --mode dry --replace
    }
  elif ask_yes_no "是否立即以后台进程启动（dry 模式）？" "N"; then
    "$BK_BIN" start --mode dry --replace
  else
    info "已跳过自动启动。稍后可随时运行: ${BK_BIN} run"
  fi
fi

printf "\n${C_GREEN}${C_BOLD}========================================${C_RESET}\n"
printf "${C_GREEN}${C_BOLD}  BlitzkriegBot 安装与配置已完成！${C_RESET}\n"
printf "${C_GREEN}${C_BOLD}========================================${C_RESET}\n"
echo "  安装目录 : ${WORK_DIR}"
echo "  运行模式 : dry（模拟模式，安全默认）"
echo "  监听地址 : ${PANEL_ADDR_VAL}"
if [ "$PANEL_ADDR_VAL" = "0.0.0.0:51888" ]; then
  echo "  面板入口 : 通过服务器公网/局域网 IP 访问 51888 端口 /panel 路径"
else
  echo "  面板入口 : http://127.0.0.1:51888/panel"
fi
if [ -n "$SHOWN_USER" ]; then
  echo "  面板账号 : ${SHOWN_USER}"
  echo "  面板密码 : ${SHOWN_PASS}"
fi
echo ""
echo "  常用命令 :"
echo "    blitzkrieg status     # 查看运行状态"
echo "    blitzkrieg logs -f    # 查看实时日志"
echo "    blitzkrieg doctor     # 环境与行情健康体检"
echo "    blitzkrieg stop       # 优雅停止"
echo "  更多文档 : ${REPO_URL}"
