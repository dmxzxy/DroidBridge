# 下载打包所需的第三方组件（不纳入 Git）：
#   third_party/platform-tools   Google Android SDK Platform-Tools（adb），Windows 安装包随附
#   third_party/tailcat          tailcat（跨网络连接，实验性），Windows 安装包随附
# 并校验仓库内置的 scrcpy-server 与官方发布一致。
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
$tp = Join-Path $root 'third_party'

$version = (Get-Content (Join-Path $tp 'scrcpy-version.txt') -Raw).Trim()
$expected = (Get-Content (Join-Path $tp 'scrcpy-server.sha256') -Raw).Trim().Split(' ')[0]
$actual = (Get-FileHash (Join-Path $tp 'scrcpy-server') -Algorithm SHA256).Hash.ToLower()
if ($actual -ne $expected) { throw "scrcpy-server 校验失败：$actual，应为 $expected（scrcpy v$version）" }
Write-Host "scrcpy-server v$version 校验通过"

$pt = Join-Path $tp 'platform-tools'
if (Test-Path (Join-Path $pt 'adb.exe')) {
  Write-Host 'platform-tools 已存在，跳过下载'
} else {
  Write-Host '下载 Android SDK Platform-Tools…'
  $zip = Join-Path $env:TEMP 'platform-tools-latest-windows.zip'
  Invoke-WebRequest https://dl.google.com/android/repository/platform-tools-latest-windows.zip -OutFile $zip -UseBasicParsing
  Expand-Archive $zip -DestinationPath $tp -Force
  Remove-Item $zip
  Write-Host "已解压到 $pt"
}

# tailcat（跨网络连接，实验性）：从 GitHub Releases 下载 Windows 版（amd64 或 arm64，没有 32 位版），按 third_party/tailcat.sha256 校验后解压到 third_party/tailcat
$tc = Join-Path $tp 'tailcat'
if (Test-Path (Join-Path $tc 'tailcat.exe')) {
  Write-Host 'tailcat 已存在，跳过下载'
} else {
  $version = (Get-Content (Join-Path $tp 'tailcat-version.txt') -Raw).Trim()
  $arch = if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64' -or $env:PROCESSOR_ARCHITEW6432 -eq 'ARM64') { 'arm64' } else { 'amd64' }
  $asset = "tailcat_$($version.TrimStart('v'))_windows_$arch.zip"
  $expected = ((Get-Content (Join-Path $tp 'tailcat.sha256')) | Where-Object { $_.EndsWith(" $asset") }) -split ' '
  if (-not $expected) { throw "tailcat.sha256 里没有 $asset 的校验值" }
  Write-Host "下载 tailcat $version…"
  $zip = Join-Path $env:TEMP $asset
  Invoke-WebRequest "https://github.com/tailscale/tailcat/releases/download/$version/$asset" -OutFile $zip -UseBasicParsing
  $actual = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
  if ($actual -ne $expected[0]) { Remove-Item $zip; throw "tailcat 校验失败：$actual，应为 $($expected[0])" }
  Expand-Archive $zip -DestinationPath $tc -Force
  Remove-Item $zip
  Write-Host "已解压到 $tc"
}
