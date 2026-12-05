#!/bin/sh
# 打包 Linux：桌面版与服务版，输出到 dist/
#   tools/package-linux.sh <版本号> [架构名，默认 x86_64]
set -eu
VERSION=${1:?version}
ARCH=${2:-x86_64}
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"
OUT=dist
TMP=$(mktemp -d)
mkdir -p "$OUT"

echo "Downloading platform-tools (Linux)…"
curl -fsSL -o "$TMP/pt.zip" https://dl.google.com/android/repository/platform-tools-latest-linux.zip
unzip -q "$TMP/pt.zip" -d "$TMP"

# tailcat（跨网络连接，实验性）：按 third_party/tailcat.sha256 校验；下载不了就不附带，界面里会提示找不到
TCV=$(sed 's/^v//' third_party/tailcat-version.txt)
case "$ARCH" in x86_64|amd64) TCARCH=amd64 ;; aarch64|arm64) TCARCH=arm64 ;; armv7|armhf) TCARCH=armv7 ;; *) TCARCH="" ;; esac
TC="$TMP/tailcat"
if [ -n "$TCARCH" ] && curl -fsSL -o "$TMP/tailcat.tgz" "https://github.com/tailscale/tailcat/releases/download/v$TCV/tailcat_${TCV}_linux_${TCARCH}.tar.gz"; then
  echo "$(grep " tailcat_${TCV}_linux_${TCARCH}.tar.gz\$" third_party/tailcat.sha256 | cut -d' ' -f1)  $TMP/tailcat.tgz" | sha256sum -c - || { echo "tailcat checksum mismatch" >&2; exit 1; }
  mkdir -p "$TC" && tar -xzf "$TMP/tailcat.tgz" -C "$TC" tailcat LICENSE && chmod +x "$TC/tailcat"
else
  echo "WARNING: tailcat for $ARCH was not downloaded; the cross-network connection will be unavailable" >&2
fi
cargo run -q --release --example icons -- "$TMP/icons"

pack() {
  name=$1; shift
  dir="$TMP/$name"
  mkdir -p "$dir"
  for f in "$@"; do cp "$f" "$dir/"; done
  cp -R "$TMP/platform-tools" "$dir/platform-tools"
  [ -d "$TC" ] && cp -R "$TC" "$dir/tailcat"
  cp README.md LICENSE "$dir/"
  cp third_party/scrcpy-LICENSE "$dir/scrcpy-LICENSE.txt"
  cp third_party/hosscrcpy/LICENSE "$dir/hosscrcpy-LICENSE.txt"
  tar -C "$TMP" -czf "$OUT/$name.tar.gz" "$name"
}

pack "droidbridge-server-$VERSION-linux-$ARCH" target/release/droidbridge
if [ -f target/release/droidbridge-desktop ]; then
  cp "$TMP/icons/icon.png" "$TMP/droidbridge.png"
  cat > "$TMP/droidbridge.desktop" <<'EOF'
[Desktop Entry]
Type=Application
Name=DroidBridge
Comment=Mirror and control Android devices
Exec=droidbridge-desktop
Icon=droidbridge
Categories=Development;Utility;
EOF
  pack "droidbridge-desktop-$VERSION-linux-$ARCH" target/release/droidbridge-desktop target/release/droidbridge \
    "$TMP/droidbridge.png" "$TMP/droidbridge.desktop"
fi

rm -rf "$TMP"
ls -la "$OUT"
