# Third-party components / 第三方组件

| File | Source | License |
|---|---|---|
| `scrcpy-server` | [Genymobile/scrcpy](https://github.com/Genymobile/scrcpy) v5.0.1 official release `scrcpy-server-v5.0.1`, unmodified. SHA-256 in `scrcpy-server.sha256` | Apache License 2.0, see `scrcpy-LICENSE` |
| `hosscrcpy/*.z.so`, `hosscrcpy/uitest_agent_1.1.12.so` | [HOScrcpy](https://gitcode.com/OpenHarmonyToolkitsPlaza/HOScrcpy) `hosScrcpy-1.0.18-beta`, unmodified extracts. SHA-256 in `hosscrcpy/SHA256SUMS` | MIT, see `hosscrcpy/LICENSE` |
| `platform-tools/` (not in the repository) | Google Android SDK Platform-Tools, downloaded from dl.google.com by `tools/fetch-deps.ps1` / `tools/package-*.sh` and bundled with release packages | [Android SDK License](https://developer.android.com/studio/terms) |
| `tailcat/` (not in the repository) | [tailscale/tailcat](https://github.com/tailscale/tailcat) `tailcat-v0.8.0` official release binaries, unmodified, for the experimental cross-network connection. Version in `tailcat-version.txt`, SHA-256 in `tailcat.sha256`; downloaded by `tools/fetch-deps.ps1` (Windows amd64/arm64) and `tools/package-linux.sh` (amd64/arm64/armv7); macOS has no prebuilt release, so `tools/package-mac.sh` builds the same version from source with Go (or falls back to the Homebrew build) | BSD-3-Clause, see `LICENSE` inside the archive |

DroidBridge runs the unmodified scrcpy-server on the device and implements a client for scrcpy's public protocol in `src/control.rs` and `src/scrcpy.rs`.

DroidBridge 在设备端运行未修改的 scrcpy-server，并在 `src/control.rs`、`src/scrcpy.rs` 中按 scrcpy 的公开协议实现了客户端。

On HarmonyOS devices DroidBridge pushes the HOScrcpy libraries to `/data/local/tmp` for the duration of a mirroring session and deletes them afterwards.
DroidBridge 在鸿蒙设备上投屏期间把 HOScrcpy 的库推到 `/data/local/tmp`，投屏结束后删除。
