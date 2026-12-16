#!/bin/sh
# 校验 dist/ 里的发布包都带有可执行的 tailcat（跨网络连接）：缺了就失败，避免再打出不带 tailcat 的包
#   tools/check-release.sh [dist 目录，默认 dist]
# Windows：DroidBridge-*-windows-*.zip 内 tailcat/tailcat.exe（zip 不保存可执行位，只查存在）
# Linux：  droidbridge-*-linux-*.tar.gz 内 <顶层目录>/tailcat/tailcat
# macOS：  DroidBridge-*-macos-*.zip 内 DroidBridge.app/Contents/Resources/tailcat/tailcat，
#          droidbridge-server-*-macos-*.tar.gz 内 <顶层目录>/tailcat/tailcat
set -eu
DIST=${1:-dist}
fail=0

# 列出 zip 条目，统一为正斜杠：优先用 unzip，缺少时（如新版 GitHub Windows runner）退回 PowerShell / Python
list_zip() {
  if command -v unzip >/dev/null 2>&1; then
    unzip -Z1 "$1" | tr '\\' '/'
  elif command -v pwsh >/dev/null 2>&1 || command -v powershell >/dev/null 2>&1; then
    ps=pwsh
    command -v pwsh >/dev/null 2>&1 || ps=powershell
    win_zip="$1"
    if command -v cygpath >/dev/null 2>&1; then win_zip=$(cygpath -w "$1"); fi
    ZIP_FILE="$win_zip" "$ps" -NoProfile -NonInteractive -InputFormat None -Command '
      Add-Type -AssemblyName System.IO.Compression.FileSystem
      $z = [IO.Compression.ZipFile]::OpenRead([IO.Path]::GetFullPath($env:ZIP_FILE))
      try { foreach ($e in $z.Entries) { $e.FullName.Replace("\", "/") } } finally { $z.Dispose() }
    ' </dev/null | tr -d '\r'
  elif command -v python3 >/dev/null 2>&1 || command -v python >/dev/null 2>&1; then
    py=python3
    command -v python3 >/dev/null 2>&1 || py=python
    "$py" -c 'import sys, zipfile
with zipfile.ZipFile(sys.argv[1]) as z:
    for n in z.namelist():
        print(n.replace("\\", "/"))' "$1"
  else
    echo "ERROR: need unzip, pwsh/powershell, or python to inspect $1" >&2
    return 1
  fi
}

# 压缩包里是否有这个条目（zip 用 list_zip，tar.gz 用 tar）
has_entry() {
  case $1 in
    *.zip) list_zip "$1" | grep -qxF "$2" ;;
    *) tar -tzf "$1" | grep -qxF "$2" ;;
  esac
}

# 条目是否带可执行位（zip 用 external attributes，tar 用权限列）
is_executable() {
  case $1 in
    *.zip) unzip -Z "$1" | awk -v e="$2" '$NF == e { print $1 }' | grep -q x ;;
    *) tar -tzvf "$1" | awk -v e="$2" '$NF == e { print $1 }' | grep -q x ;;
  esac
}

# check <压缩包> <条目> <是否检查可执行位>
check() {
  a=$1 e=$2 x=$3
  if ! has_entry "$a" "$e"; then
    echo "MISSING: $a -> $e" >&2; fail=1; return
  fi
  if [ "$x" = 1 ] && ! is_executable "$a" "$e"; then
    echo "NOT EXECUTABLE: $a -> $e" >&2; fail=1; return
  fi
  echo "ok: $a -> $e"
}

# 对 dist/$1 匹配到的每个压缩包执行 check，条目为 <tar.gz 顶层目录>/$3；一个都没有算失败
# tar.gz 的顶层目录名与包名不完全相同，所以从包里读
check_tarballs() {
  pattern=$1 what=$2 sub=$3
  n=0
  for archive in $DIST/$pattern; do
    [ -f "$archive" ] || continue
    n=$((n + 1))
    top=$(tar -tzf "$archive" | head -n 1)
    check "$archive" "${top%/}/$sub" 1
  done
  [ "$n" -gt 0 ] || { echo "MISSING: no $what in $DIST ($pattern)" >&2; fail=1; }
}

check_zips() {
  pattern=$1 what=$2 sub=$3 x=$4
  n=0
  for archive in $DIST/$pattern; do
    [ -f "$archive" ] || continue
    n=$((n + 1))
    check "$archive" "$sub" "$x"
  done
  [ "$n" -gt 0 ] || { echo "MISSING: no $what in $DIST ($pattern)" >&2; fail=1; }
}

case $(uname -s) in
  Linux)
    check_tarballs 'droidbridge-*-linux-*.tar.gz' 'Linux packages' 'tailcat/tailcat' ;;
  Darwin)
    check_zips 'DroidBridge-*-macos-*.zip' 'macOS app archives' 'DroidBridge.app/Contents/Resources/tailcat/tailcat' 1
    check_tarballs 'droidbridge-server-*-macos-*.tar.gz' 'macOS server packages' 'tailcat/tailcat' ;;
  *)
    check_zips 'DroidBridge-*-windows-*.zip' 'Windows packages' 'tailcat/tailcat.exe' 0
    # 安装包：静默安装到临时目录检查。会写当前用户的卸载信息，只在干净的 CI 机器上做（DROIDBRIDGE_TEST_INSTALL=1）
    if [ "${DROIDBRIDGE_TEST_INSTALL:-}" = 1 ]; then
      n=0
      for archive in $DIST/DroidBridge-*-windows-*.exe; do
        [ -f "$archive" ] || continue
        n=$((n + 1))
        work=$(mktemp -d)
        if "$archive" //VERYSILENT //SUPPRESSMSGBOXES //NORESTART //NOICONS "//DIR=$(cygpath -w "$work")" >/dev/null 2>&1; then
          check_exe="$work/tailcat/tailcat.exe"
          if [ -f "$check_exe" ]; then echo "ok: $archive -> tailcat\tailcat.exe (installed)"; else echo "MISSING: $archive -> tailcat\tailcat.exe (installed)" >&2; fail=1; fi
        else
          echo "INSTALL FAILED: $archive" >&2; fail=1
        fi
        "$work/unins000.exe" //VERYSILENT //SUPPRESSMSGBOXES //NORESTART >/dev/null 2>&1 || true
        rm -rf "$work" 2>/dev/null || true
      done
      [ "$n" -gt 0 ] || { echo "MISSING: no Windows installer in $DIST (DroidBridge-*-windows-*.exe)" >&2; fail=1; }
    fi ;;
esac

[ "$fail" = 0 ] || { echo "Release packages are missing tailcat" >&2; exit 1; }
echo "All release packages contain tailcat"
