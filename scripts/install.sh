#!/usr/bin/env bash
set -euo pipefail

GITHUB_REPO="${GOLDBOT_GITHUB_REPO:-GOLDhjy/GoldBot}"
REPO_URL="${GOLDBOT_REPO_URL:-https://github.com/GOLDhjy/GoldBot.git}"
VERSION="${GOLDBOT_VERSION:-latest}"
MODE="binary"
BUNDLE_DIR=""
BIN_NAME="goldbot"
BIN_DIR="${INSTALL_BIN_DIR:-$HOME/.local/bin}"
TARGET_DIR="${CARGO_TARGET_DIR:-/tmp/goldbot-target}"
SCRIPT_SOURCE="${BASH_SOURCE[0]-$0}"
ROOT_DIR=""
TMP_DIRS=()

cleanup_tmp_dirs() {
  local dir
  for dir in "${TMP_DIRS[@]-}"; do
    [[ -n "$dir" && -d "$dir" ]] && rm -rf "$dir"
  done || true
  return 0
}

register_tmp_dir() {
  TMP_DIRS+=("$1")
}

trap cleanup_tmp_dirs EXIT

if [[ "$SCRIPT_SOURCE" != "bash" && "$SCRIPT_SOURCE" != "-" ]]; then
  ROOT_DIR="$(cd "$(dirname "$SCRIPT_SOURCE")/.." && pwd 2>/dev/null || true)"
  if [[ -f "$SCRIPT_SOURCE" ]]; then
    BUNDLE_DIR="$(cd "$(dirname "$SCRIPT_SOURCE")" && pwd)"
    if [[ -f "$BUNDLE_DIR/goldbot" || -f "$BUNDLE_DIR/goldesk" ]]; then MODE="bundle"; fi
  fi
fi

usage() {
  cat <<'USAGE'
Usage: bash scripts/install.sh [options]

Options:
  --version <tag>   Install a specific release tag (e.g. v0.2.0). Default: latest
  --source          Build both executables from source
  --bundle <dir>    Install an extracted release offline
  --repo <git-url>  Source repository URL used with --source
USAGE
}

require_cmd() {
  local cmd="$1"
  if ! command -v "$cmd" >/dev/null 2>&1; then
    echo "Missing required command: $cmd"
    exit 1
  fi
}

detect_suffix() {
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  case "$os" in
    Darwin)
      case "$arch" in
        arm64|aarch64) echo "macos-aarch64" ;;
        x86_64) echo "macos-x86_64" ;;
        *) return 1 ;;
      esac
      ;;
    Linux)
      case "$arch" in
        x86_64) echo "linux-x86_64" ;;
        *) return 1 ;;
      esac
      ;;
    MINGW*|MSYS*|CYGWIN*)
      echo "windows-x86_64"
      ;;
    *)
      return 1
      ;;
  esac
}

latest_tag() {
  local resolved
  resolved="$(curl -fsSL -o /dev/null -w '%{url_effective}' "https://github.com/$GITHUB_REPO/releases/latest")"
  printf '%s\n' "${resolved##*/}"
}

resolve_tag() {
  local tag="$VERSION"
  if [[ "$tag" == "latest" ]]; then
    tag="$(latest_tag)"
  fi
  if [[ -z "$tag" || "$tag" != v* ]]; then
    echo "Failed to resolve release tag. Got: ${tag:-<empty>}"
    return 1
  fi
  printf '%s\n' "$tag"
}

download_file() {
  local url="$1"
  local out="$2"
  curl -fL --retry 3 --retry-delay 1 -o "$out" "$url"
}

# 两个入口先在目标分区内完成复制和校验，再一起替换。失败时恢复原有版本。
install_pair() (
  local cli="$1" desk="$2" name stage replacing=0 committed=0
  if [[ ! -f "$cli" || ! -s "$cli" || ! -f "$desk" || ! -s "$desk" ]]; then
    echo "This installation requires both goldbot and goldesk." >&2
    return 1
  fi
  mkdir -p "$BIN_DIR"
  BIN_DIR="$(cd "$BIN_DIR" && pwd -P)"
  for name in goldbot goldesk; do
    [[ ! -d "$BIN_DIR/$name" ]] || { echo "Cannot replace directory $BIN_DIR/$name" >&2; return 1; }
  done
  # 在目标文件系统中独占一个目录，兼容未安装 flock 的 macOS。
  stage="$BIN_DIR/.goldbot-install.lock"
  if ! (umask 077 && mkdir "$stage"); then
    echo "Another install or an interrupted upgrade needs attention in $stage" >&2
    return 1
  fi
  finish_pair() {
    local name
    if [[ "$replacing" == 1 && "$committed" == 0 ]]; then
      for name in goldbot goldesk; do
        if [[ -e "$stage/$name.old" || -L "$stage/$name.old" ]]; then
          mv -f "$stage/$name.old" "$BIN_DIR/$name" || {
            echo "Restore the previous version manually from $stage/$name.old" >&2
            return 1
          }
        elif [[ ! -f "$stage/$name" ]]; then
          rm -f "$BIN_DIR/$name"
        fi
      done
      echo "Upgrade interrupted. Previous versions restored." >&2
    fi
    rm -f "$stage/goldbot" "$stage/goldesk" "$stage/goldbot.old" "$stage/goldesk.old"
    rmdir "$stage"
  }
  trap finish_pair EXIT
  trap 'exit 130' HUP INT TERM
  install -m 755 "$cli" "$stage/goldbot"
  install -m 755 "$desk" "$stage/goldesk"
  cmp -s "$cli" "$stage/goldbot"
  cmp -s "$desk" "$stage/goldesk"
  replacing=1
  for name in goldbot goldesk; do
    if [[ -e "$BIN_DIR/$name" || -L "$BIN_DIR/$name" ]]; then
      mv "$BIN_DIR/$name" "$stage/$name.old"
    fi
  done
  for name in goldbot goldesk; do
    mv "$stage/$name" "$BIN_DIR/$name"
  done
  committed=1
)

install_launcher() {
  if [[ "${GOLDBOT_NO_SHORTCUT:-0}" == 1 ]]; then return 0; fi
  local path apps app
  case "$(uname -s)" in
    Linux)
      apps="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
      mkdir -p "$apps"
      path="$(printf '%s' "$BIN_DIR/goldesk" | sed 's/[\\$`"]/\\&/g; s/%/%%/g; s/\\/\\\\/g')"
      cat > "$apps/goldesk.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Goldesk
Comment=GoldBot Desktop
Exec="$path"
Icon=applications-development
Terminal=false
Categories=Development;
EOF
      ;;
    Darwin)
      app="$HOME/Applications/Goldesk.app/Contents"
      mkdir -p "$app/MacOS"
      ln -sfn "$BIN_DIR/goldesk" "$app/MacOS/Goldesk"
      cat > "$app/Info.plist" <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>com.goldbot.goldesk</string>
<key>CFBundleExecutable</key><string>Goldesk</string>
<key>CFBundleName</key><string>Goldesk</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>NSHighResolutionCapable</key><true/>
</dict></plist>
EOF
      ;;
  esac
}

print_success() {
  echo "Installed $BIN_DIR/goldbot and $BIN_DIR/goldesk"
  echo "If needed, add this to your shell rc:"
  echo "  export PATH=\"$BIN_DIR:\$PATH\""
  echo "Run 'goldbot' for the terminal or 'goldbot gui' to open this project in Goldesk."
}

install_from_binary() {
  require_cmd curl
  require_cmd tar
  local suffix tag asset base_url tmp_dir asset_file expected actual
  suffix="$(detect_suffix)" || { echo "Unsupported platform for prebuilt binaries." >&2; return 1; }
  if [[ "$suffix" == windows-* ]]; then
    echo "On Windows use the PowerShell installer." >&2
    return 1
  fi
  tag="$(resolve_tag)"
  [[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+([-+][a-zA-Z0-9.-]+)?$ ]] || { echo "Invalid release tag." >&2; return 1; }
  asset="${BIN_NAME}-${tag}-${suffix}.tar.gz"
  base_url="https://github.com/$GITHUB_REPO/releases/download/$tag"
  tmp_dir="$(mktemp -d)"
  register_tmp_dir "$tmp_dir"
  asset_file="$tmp_dir/$asset"
  echo "Downloading release $tag ($suffix)..."
  download_file "$base_url/$asset" "$asset_file"
  download_file "$base_url/SHA256SUMS.txt" "$tmp_dir/SHA256SUMS.txt"
  expected="$(awk -v name="$asset" '$2 == name || $2 == "dist/" name { print $1 }' "$tmp_dir/SHA256SUMS.txt")"
  if command -v sha256sum >/dev/null; then
    actual="$(sha256sum "$asset_file" | awk '{print $1}')"
  else
    actual="$(shasum -a 256 "$asset_file" | awk '{print $1}')"
  fi
  [[ "$expected" == "$actual" && -n "$actual" ]] || { echo "Archive checksum mismatch." >&2; return 1; }
  local pkg="${asset%.tar.gz}"
  tar -xzf "$asset_file" -C "$tmp_dir" "$pkg/goldbot" "$pkg/goldesk"
  install_pair "$tmp_dir/$pkg/goldbot" "$tmp_dir/$pkg/goldesk"
}

install_from_source() {
  require_cmd cargo
  require_cmd git

  local source_root tmp_dir tag built_bin
  if [[ -n "$ROOT_DIR" && -f "$ROOT_DIR/Cargo.toml" ]]; then
    source_root="$ROOT_DIR"
  else
    tag="$(resolve_tag)" || return 1
    tmp_dir="$(mktemp -d)"
    register_tmp_dir "$tmp_dir"
    echo "Cloning repository: $REPO_URL ($tag)"
    git clone --depth 1 --branch "$tag" "$REPO_URL" "$tmp_dir/GoldBot"
    source_root="$tmp_dir/GoldBot"
  fi

  echo "Building $BIN_NAME from source..."
  CARGO_INCREMENTAL=0 CARGO_TARGET_DIR="$TARGET_DIR" \
    cargo build --locked --release -p goldbot-cli -p goldesk --manifest-path "$source_root/Cargo.toml"

  if [[ -f "$TARGET_DIR/release/GoldBot" ]]; then
    built_bin="$TARGET_DIR/release/GoldBot"
  else
    echo "Build succeeded but binary not found in $TARGET_DIR/release"
    return 1
  fi

  install_pair "$built_bin" "$TARGET_DIR/release/goldesk"
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --version)
      VERSION="${2:-}"
      shift 2
      ;;
    --bundle)
      MODE="bundle"
      BUNDLE_DIR="${2:?Missing bundle directory}"
      shift 2
      ;;
    --source)
      MODE="source"
      shift
      ;;
    --repo)
      REPO_URL="${2:-$REPO_URL}"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown argument: $1"
      usage
      exit 1
      ;;
  esac
done

case "$MODE" in
  source) install_from_source ;;
  bundle) install_pair "$BUNDLE_DIR/goldbot" "$BUNDLE_DIR/goldesk" ;;
  binary) install_from_binary ;;
esac
BIN_DIR="$(cd "$BIN_DIR" && pwd -P)"
install_launcher
print_success
