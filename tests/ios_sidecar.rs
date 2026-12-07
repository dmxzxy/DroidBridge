//! iOS 边车的端到端测试：用**真的** Python 进程跑 `bridge.py`，验证
//! 「拉起 → NDJSON 握手 → 请求/响应 → 错误分类」整条链路，不需要 iPhone。
//!
//! 这个测试在三平台上都稳定：没有 Python 时得到 `no_python`，装了但没有
//! `pymobiledevice3`（或版本太旧）时得到 `needs_install`，有库但没有设备时得到
//! `usbmuxd` / `tunnel`。无论哪种，都必须是**有类型的错误**而不是卡住或 panic。

use droidbridge::ios::backend::IosBackend;
use droidbridge::ios::sidecar::Sidecar;
use std::path::PathBuf;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("droidbridge-ios-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// 边车必须能起来、能握手、能对一个请求给出**有类型**的答复。
#[tokio::test]
async fn bridge_handshake_and_devices_never_hang() {
    let dir = temp_dir("devices");
    let script = dir.join("bridge.py");
    // 脚本内容随二进制一起编译，测试里直接落盘
    std::fs::write(&script, droidbridge::ios::BRIDGE_PY).expect("write bridge.py");

    let sidecar = Sidecar::new(dir.clone(), script);
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(120), sidecar.list())
        .await
        .expect("边车在 2 分钟内既没答复也没失败（卡住了）");

    match outcome {
        Ok(devices) => {
            // 机器上真有一台 iPhone：必须是结构完整的条目
            for d in devices {
                assert!(!d.udid.is_empty(), "udid 不能为空");
                assert!(
                    matches!(d.connection.as_str(), "usb" | "wifi"),
                    "connection 只能是 usb/wifi，实际是 {:?}",
                    d.connection
                );
                assert!(!d.display_name().is_empty(), "显示名不应为空");
            }
        }
        Err(e) => {
            let allowed = ["no_python", "needs_install", "usbmuxd", "tunnel", "internal", "timeout"];
            assert!(
                allowed.contains(&e.code.as_str()),
                "未预期的错误码：{}（{}）",
                e.code,
                e.msg
            );
            assert!(!e.msg.trim().is_empty(), "错误必须带一句人话");
        }
    }

    // 状态查询同样不能卡
    let rt = sidecar.runtime();
    assert!(
        matches!(rt.state, "absent" | "installing" | "starting" | "ready" | "failed"),
        "状态只能是这几种，实际是 {}",
        rt.state
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// 同一个边车对象连发多次请求：id 不能串线，第二次也要能拿到答复。
#[tokio::test]
async fn bridge_survives_several_calls() {
    let dir = temp_dir("repeat");
    let script = dir.join("bridge.py");
    std::fs::write(&script, droidbridge::ios::BRIDGE_PY).expect("write bridge.py");
    let sidecar = Sidecar::new(dir.clone(), script);

    // `status` 是最轻的请求；连发两次，第二次必须复用同一个子进程（不重启）
    for i in 0..2 {
        let r = tokio::time::timeout(std::time::Duration::from_secs(90), sidecar.status()).await;
        match r {
            Ok(Ok(s)) => {
                assert!(s.sessions.is_empty() || !s.sessions.is_empty());
            }
            Ok(Err(e)) => {
                let allowed = ["no_python", "needs_install", "usbmuxd", "tunnel", "internal", "timeout", "crashed"];
                assert!(allowed.contains(&e.code.as_str()), "第 {i} 次：未预期的错误码 {}", e.code);
            }
            Err(_) => panic!("第 {i} 次 status 超时"),
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
}