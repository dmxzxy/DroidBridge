#!/bin/sh
# 打包 macOS：DroidBridge.app（桌面版）与服务版，输出到 dist/
#   tools/package-mac.sh <版本号> [二进制目录]
# 二进制目录中应有 droidbridge 与 droidbridge-desktop（默认 target/release）；
# CI 中为 lipo 合并后的通用二进制（Apple Silicon + Intel）。
set -eu
VERSION=${1:?version}
BIN=${2:-target/release}
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
OUT=dist
TMP=$(mktemp -d)
mkdir -p "$OUT"

echo "Downloading platform-tools (macOS)…"
curl -fsSL -o "$TMP/pt.zip" https://dl.google.com/android/repository/platform-tools-latest-darwin.zip
unzip -q "$TMP/pt.zip" -d "$TMP"

cargo run -q --release --example icons -- "$TMP/icons"

# tailcat（跨网络连接，实验性）：没有 macOS 预编译包，用 Go 从固定版本的源码构建（编译参数与官方发布相同，见 third_party/tailcat-gotags.txt）；
# 没有 Go 时退回到 Homebrew 装的那个（brew install tailcat）；都没有就不附带（DROIDBRIDGE_REQUIRE_TAILCAT=1 时视为失败）
TCV=$(sed 's/^v//' third_party/tailcat-version.txt)
TCGOV=$(tr -d '[:space:]' < third_party/tailcat-go-version.txt)
TC="$TMP/tailcat"
if command -v go >/dev/null 2>&1; then
  # tailcat 的 go.mod 要求的 Go 版本：太旧的 Go 会直接拒绝编译，提前说明原因
  TCHAVE=$(go env GOVERSION 2>/dev/null | sed 's/^go//; s/rc[0-9]*$//')
  if [ -z "$TCHAVE" ] || ! printf '%s\n%s\n' "$TCGOV" "$TCHAVE" | awk -F. 'NR == 1 { for (i = 1; i <= 3; i++) r[i] = $i + 0; next } { for (i = 1; i <= 3; i++) { h = $i + 0; if (h > r[i]) { good = 1; exit } if (h < r[i]) exit } good = 1 } END { exit !good }'; then
    echo "ERROR: building tailcat v$TCV needs Go $TCGOV or newer, found ${TCHAVE:-unknown}; install it (e.g. brew install go) or set DROIDBRIDGE_TAILCAT" >&2
    exit 1
  fi
  echo "Building tailcat v$TCV from source (universal) with Go ${TCHAVE}…"
  mkdir -p "$TC"
  # 文件头部的注释不是 UTF-8，BSD sed 在 UTF-8 locale 下会报 illegal byte sequence，按字节处理
  TC_TAGS=$(LC_ALL=C sed -n 's/^tagged=//p' third_party/tailcat-gotags.txt)
  TC_MODCACHE=$(go env GOMODCACHE)
  for arch in arm64 amd64; do
    mkdir -p "$TMP/tc-$arch"
    # 跨架构编译时 Go 不允许设置 GOBIN，改用 GOPATH 输出到 bin/ 或 bin/darwin_<arch>/
    CGO_ENABLED=0 GOOS=darwin GOARCH="$arch" GOPATH="$TMP/tc-$arch" GOMODCACHE="$TC_MODCACHE" GOBIN="" \
      go install -tags "$TC_TAGS" -ldflags "-s -w" "github.com/tailscale/tailcat/cmd/tailcat@v$TCV"
    if [ -f "$TMP/tc-$arch/bin/darwin_$arch/tailcat" ]; then
      mv "$TMP/tc-$arch/bin/darwin_$arch/tailcat" "$TMP/tc-$arch/tailcat"
    else
      mv "$TMP/tc-$arch/bin/tailcat" "$TMP/tc-$arch/tailcat"
    fi
  done
  lipo -create -output "$TC/tailcat" "$TMP/tc-arm64/tailcat" "$TMP/tc-amd64/tailcat"
  cp "$TC_MODCACHE/github.com/tailscale/tailcat@v$TCV/LICENSE" "$TC/LICENSE"
elif command -v tailcat >/dev/null 2>&1; then
  echo "WARNING: Go not found; using the Homebrew tailcat" >&2
  mkdir -p "$TC" && cp "$(python3 -c 'import os,shutil; print(os.path.realpath(shutil.which("tailcat")))')" "$TC/tailcat"
  curl -fsSL -o "$TC/LICENSE" https://raw.githubusercontent.com/tailscale/tailcat/v$TCV/LICENSE
else
  if [ "${DROIDBRIDGE_REQUIRE_TAILCAT:-}" = 1 ]; then
    echo "ERROR: neither Go nor tailcat is available, so tailcat cannot be packaged; install Go $TCGOV or newer (https://go.dev/dl) or brew install tailcat" >&2
    exit 1
  fi
  echo "WARNING: neither Go nor tailcat is available; the cross-network connection will be unavailable" >&2
fi
if [ -d "$TC" ] && [ ! -x "$TC/tailcat" ]; then
  echo "ERROR: $TC/tailcat is missing or not executable" >&2
  exit 1
fi
# 冒烟检查：构建出的通用二进制能在这台机器上运行（不联网的命令）
if [ -d "$TC" ]; then
  lipo -info "$TC/tailcat"
  "$TC/tailcat" --help >/dev/null || { echo "ERROR: $TC/tailcat does not run on this machine" >&2; exit 1; }
fi
# ---- DroidBridge.app ----
APP="$OUT/DroidBridge.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN/droidbridge-desktop" "$APP/Contents/MacOS/DroidBridge"
cp "$TMP/icons/AppIcon.icns" "$APP/Contents/Resources/AppIcon.icns"
cp -R "$TMP/platform-tools" "$APP/Contents/Resources/platform-tools"
[ -d "$TC" ] && cp -R "$TC" "$APP/Contents/Resources/tailcat"
cat > "$APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>DroidBridge</string>
  <key>CFBundleDisplayName</key><string>DroidBridge</string>
  <key>CFBundleIdentifier</key><string>io.github.dmxzxy.droidbridge</string>
  <key>CFBundleExecutable</key><string>DroidBridge</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>${VERSION}</string>
  <key>CFBundleVersion</key><string>${VERSION}</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSCameraUsageDescription</key><string>DroidBridge captures USB-connected iPhone and iPad screens via macOS CoreMediaIO.</string>
  <key>NSLocalNetworkUsageDescription</key><string>DroidBridge connects to other computers on your local network to show their Android devices.</string>
</dict>
</plist>
EOF
# 未签名：使用临时签名，便于在 Apple Silicon 上运行
codesign --force --deep --sign - "$APP" 2>/dev/null || true
ditto -c -k --keepParent "$APP" "$OUT/DroidBridge-$VERSION-macos-universal.zip"

# ---- 服务版 ----
SRV="$TMP/droidbridge-server-$VERSION-macos-universal"
mkdir -p "$SRV"
cp "$BIN/droidbridge" "$SRV/droidbridge"
cp -R "$TMP/platform-tools" "$SRV/platform-tools"
[ -d "$TC" ] && cp -R "$TC" "$SRV/tailcat"
cp README.md LICENSE "$SRV/"
cp third_party/scrcpy-LICENSE "$SRV/scrcpy-LICENSE.txt"
cp third_party/hosscrcpy/LICENSE "$SRV/hosscrcpy-LICENSE.txt"
tar -C "$TMP" -czf "$OUT/droidbridge-server-$VERSION-macos-universal.tar.gz" "$(basename "$SRV")"

rm -rf "$TMP"
ls -la "$OUT"
