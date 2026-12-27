#!/usr/bin/env bash
# 测试两份程序的安装和替换。CI 传入原生归档，本地也可用小型测试程序运行。
set -euo pipefail
script_dir="$(cd "$(dirname "$0")" && pwd)"
root="$(mktemp -d "${TMPDIR:-/tmp}/goldbot-test-XXXXXXXX")"
root="$(cd "$root" && pwd -P)"
cleanup_goldbot_test() {
  if [[ -n "$root" && "$root" == /*/goldbot-test-???????? && -d "$root" ]]; then
    rm -rf -- "$root"
  fi
}
trap cleanup_goldbot_test EXIT
export HOME="$root/example user"
export XDG_DATA_HOME="$HOME/data"
export INSTALL_BIN_DIR="$HOME/my bin"
mkdir -p "$HOME"
if [[ $# -gt 0 ]]; then
  archive="$1"
  tar -xzf "$archive" -C "$root"
  dir="$root/$(basename "$archive" .tar.gz)"
else
  dir="$root/bundle"
  mkdir -p "$dir"
  cp "$script_dir/install.sh" "$dir/install.sh"
  printf '%s\n' '#!/usr/bin/env bash' 'if [[ "$1" == gui ]]; then exec "$(dirname "$0")/goldesk" --version; fi' 'echo GoldBot 1.2.3' > "$dir/goldbot"
  printf '%s\n' '#!/usr/bin/env bash' 'echo Goldesk 1.2.3' > "$dir/goldesk"
fi
bash "$dir/install.sh"
cli="$INSTALL_BIN_DIR/goldbot"
desk="$INSTALL_BIN_DIR/goldesk"
version="$("$cli" --version)"
[[ "$version" == "GoldBot "* && "$("$desk" --version)" == "Goldesk ${version#GoldBot }" ]]
[[ "$("$cli" gui --version)" == "$("$desk" --version)" ]]
if [[ "$(uname -s)" == Linux ]]; then
  grep -Fq "Exec=\"$desk\"" "$XDG_DATA_HOME/applications/goldesk.desktop"
elif [[ "$(uname -s)" == Darwin ]]; then
  [[ -x "$HOME/Applications/Goldesk.app/Contents/MacOS/Goldesk" ]]
fi
printf 'old' > "$cli"
printf 'old' > "$desk"
bash "$script_dir/install.sh" --bundle "$dir"
cmp "$dir/goldbot" "$cli"
cmp "$dir/goldesk" "$desk"
mkdir "$root/incomplete"
printf 'bad' > "$root/incomplete/goldbot"
if bash "$script_dir/install.sh" --bundle "$root/incomplete"; then
  echo "Incomplete package accepted." >&2
  exit 1
fi
cmp "$dir/goldbot" "$cli"
cmp "$dir/goldesk" "$desk"
mkdir "$INSTALL_BIN_DIR/.goldbot-install.lock"
if bash "$script_dir/install.sh" --bundle "$dir"; then
  echo "Concurrent upgrade was not rejected." >&2
  exit 1
fi
rmdir "$INSTALL_BIN_DIR/.goldbot-install.lock"


# 离线模拟发布下载，在没有图形环境的构建机上也能检查两种启动入口和校验失败。
mkdir -p "$root/remote" "$root/shims"
export GOLDBOT_MIRROR="$root/remote"
cat > "$root/shims/curl" <<'CURL'
#!/usr/bin/env bash
set -eu
while [[ $# -gt 0 && "$1" != "-o" ]]; do shift; done
[[ $# == 3 && "$3" == https://github.com/*/releases/download/v1.2.3/* ]] || exit 1
cp "$GOLDBOT_MIRROR/${3##*/}" "$2"
CURL
cat > "$root/shims/uname" <<'UNAME'
#!/usr/bin/env bash
if [[ "$1" == -s ]]; then echo "$GOLDBOT_TEST_OS"; else echo "$GOLDBOT_TEST_ARCH"; fi
UNAME
chmod +x "$root/shims/curl" "$root/shims/uname"
for os in Linux Darwin; do
  if [[ "$os" == Linux ]]; then
    arch=x86_64
    target=linux-x86_64
  else
    arch=arm64
    target=macos-aarch64
  fi
  pkg="goldbot-v1.2.3-$target"
  mkdir "$root/$pkg"
  cp "$dir/goldbot" "$dir/goldesk" "$root/$pkg/"
  tar -czf "$GOLDBOT_MIRROR/$pkg.tar.gz" -C "$root" "$pkg"
  if command -v sha256sum >/dev/null; then
    digest="$(sha256sum "$GOLDBOT_MIRROR/$pkg.tar.gz" | awk '{print $1}')"
  else
    digest="$(shasum -a 256 "$GOLDBOT_MIRROR/$pkg.tar.gz" | awk '{print $1}')"
  fi
  printf '%s  dist/%s.tar.gz\n' "$digest" "$pkg" > "$GOLDBOT_MIRROR/SHA256SUMS.txt"
  PATH="$root/shims:$PATH" GOLDBOT_TEST_OS="$os" GOLDBOT_TEST_ARCH="$arch" bash "$script_dir/install.sh" --version v1.2.3
  cmp "$dir/goldbot" "$cli"
  cmp "$dir/goldesk" "$desk"
  if [[ "$os" == Linux ]]; then
    grep -Fq "Exec=\"$desk\"" "$XDG_DATA_HOME/applications/goldesk.desktop"
  else
    cmp "$desk" "$HOME/Applications/Goldesk.app/Contents/MacOS/Goldesk"
  fi
done
printf 'wrong  dist/%s.tar.gz\n' "$pkg" > "$GOLDBOT_MIRROR/SHA256SUMS.txt"
if PATH="$root/shims:$PATH" GOLDBOT_TEST_OS=Darwin GOLDBOT_TEST_ARCH=arm64 bash "$script_dir/install.sh" --version v1.2.3; then
  echo "Accepted an invalid remote checksum." >&2
  exit 1
fi
if PATH="$root/shims:$PATH" GOLDBOT_TEST_OS=Darwin GOLDBOT_TEST_ARCH=x86_64 bash "$script_dir/install.sh" --version v1.2.3 2>"$root/unsupported"; then
  echo "Unexpected prebuilt installation on unsupported macOS architecture." >&2
  exit 1
fi
grep -Fq -- '--source' "$root/unsupported"
cmp "$dir/goldbot" "$cli"
cmp "$dir/goldesk" "$desk"

# 在发布第二个程序时模拟失败，验证已替换的第一个文件也能还原。
mkdir "$root/tools"
export GOLDBOT_TEST_MV
GOLDBOT_TEST_MV="$(command -v mv)"
cat > "$root/tools/mv" <<'STUB'
#!/usr/bin/env bash
if [[ "$1" == */.goldbot-install.lock/goldesk ]]; then exit 1; fi
exec "$GOLDBOT_TEST_MV" "$@"
STUB
chmod +x "$root/tools/mv"
printf 'previous cli' > "$cli"
printf 'previous desktop' > "$desk"
if PATH="$root/tools:$PATH" bash "$script_dir/install.sh" --bundle "$dir"; then
  echo "Expected a simulated failure." >&2
  exit 1
fi
[[ "$(cat "$cli")" == 'previous cli' && "$(cat "$desk")" == 'previous desktop' ]]
[[ ! -e "$INSTALL_BIN_DIR/.goldbot-install.lock" ]]
echo "OK: pair, local and remote upgrade, launchers, checksum, incomplete package, concurrent installer and rollback."
