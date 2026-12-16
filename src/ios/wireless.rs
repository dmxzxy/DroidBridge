//! Wireless (Wi-Fi) iOS device transport deduplication and lockdown configuration.

use crate::{AppState, adb::Device};
use idevice::{
    IdeviceError, IdeviceService,
    lockdown::LockdownClient,
    provider::{IdeviceProvider, UsbmuxdProvider},
};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::timeout;

const WIRELESS_DOMAIN: &str = "com.apple.mobile.wireless_lockdown";
const WIFI_KEY: &str = "EnableWifiDebugging";

fn transport_tag(d: &Device) -> String {
    let prefix = if d.wireless { "wifi" } else { "usb" };
    if d.transport_id.is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix}:{}", d.transport_id)
    }
}

fn push_unique(also: &mut Vec<String>, entry: String) {
    if !entry.is_empty() && !also.contains(&entry) {
        also.push(entry);
    }
}

/// Deduplicate iOS devices that appear on both USB and Network transports in `usbmuxd`.
///
/// Prefers USB (`wireless == false`) over Network (`wireless == true`) for the same
/// `serial` (`ios:<UDID>`), recording secondary transports in `also` (e.g. `wifi:<transport_id>`)
/// so the UI shows a single entry while keeping fallback transport info.
pub(super) fn merge_transports(devices: Vec<Device>) -> Vec<Device> {
    let rank = |d: &Device| (d.state == "device", !d.wireless);
    let mut out: Vec<Device> = Vec::with_capacity(devices.len());
    for mut dev in devices {
        let Some(i) = out.iter().position(|o| o.serial == dev.serial) else {
            out.push(dev);
            continue;
        };
        if rank(&dev) > rank(&out[i]) {
            std::mem::swap(&mut dev, &mut out[i]);
        }
        if out[i].model.is_empty() && !dev.model.is_empty() {
            out[i].model = dev.model.clone();
        }
        if out[i].product.is_empty() && !dev.product.is_empty() {
            out[i].product = dev.product.clone();
        }
        let tag = transport_tag(&dev);
        push_unique(&mut out[i].also, tag);
        for extra in dev.also {
            push_unique(&mut out[i].also, extra);
        }
    }
    out
}

async fn lockdown_session(provider: &UsbmuxdProvider) -> Result<LockdownClient, String> {
    let mut client = LockdownClient::connect(provider)
        .await
        .map_err(|e| e.to_string())?;
    let pairing = provider
        .get_pairing_file()
        .await
        .map_err(|e| e.to_string())?;
    client
        .start_session(&pairing)
        .await
        .map_err(|e| e.to_string())?;
    Ok(client)
}

/// Query whether Wi-Fi debugging / wireless lockdown is enabled on the device.
pub(super) async fn wifi_enabled(provider: &UsbmuxdProvider) -> Option<bool> {
    let mut client = timeout(Duration::from_secs(5), lockdown_session(provider))
        .await
        .ok()?
        .ok()?;
    let res = timeout(
        Duration::from_secs(5),
        client.get_value(Some(WIFI_KEY), Some(WIRELESS_DOMAIN)),
    )
    .await
    .ok()?;
    match res {
        Ok(val) => val.as_boolean(),
        // Fresh devices without the key return a response omitting "Value" (or MissingValue).
        Err(IdeviceError::UnexpectedResponse(msg)) if msg.contains("missing Value") => Some(false),
        Err(IdeviceError::UnknownErrorType(msg)) if msg.contains("MissingValue") => Some(false),
        Err(_) => None,
    }
}

/// Enable Wi-Fi wireless connection (`EnableWifiDebugging = true`) via Lockdown,
/// preferring the device's USB connection.
pub(crate) async fn enable_wifi(st: &AppState, serial: &str) -> Result<Value, String> {
    let provider = super::provider_for(st, serial).await?;
    let mut client = timeout(Duration::from_secs(8), lockdown_session(&provider))
        .await
        .map_err(|_| {
            crate::tr!(
                "连接 iOS 设备超时，请确认手机已解锁并信任此电脑",
                "Timed out connecting to iOS device. Unlock the phone and trust this computer."
            )
        })??;
    timeout(
        Duration::from_secs(8),
        client.set_value(
            WIFI_KEY,
            plist::Value::Boolean(true),
            Some(WIRELESS_DOMAIN),
        ),
    )
    .await
    .map_err(|_| {
        crate::tr!(
            "开启 iOS Wi-Fi 连接超时",
            "Timed out enabling iOS Wi-Fi connection"
        )
    })?
    .map_err(|e| {
        crate::tr!(
            "开启 iOS Wi-Fi 连接失败（请先通过 USB 连接并信任电脑）：{e}",
            "Failed to enable iOS Wi-Fi connection (connect via USB and trust this computer first): {e}"
        )
    })?;
    let _ = timeout(Duration::from_secs(2), client.stop_session()).await;
    Ok(json!({
        "ok": true,
        "wifi_enabled": true,
        "msg": crate::tr!(
            "已开启 Wi-Fi 无线连接，同局域网下拔掉数据线也可连接（高帧率投屏需 iOS 27+）",
            "Wi-Fi connection enabled. Unplug on the same LAN to connect wirelessly (high-FPS video requires iOS 27+)."
        ),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adb::DeviceKind;

    fn mock_ios(udid: &str, wireless: bool, transport_id: &str, model: &str) -> Device {
        let serial = format!("ios:{udid}");
        Device {
            serial: serial.clone(),
            uid: serial,
            state: "device".into(),
            model: model.into(),
            product: "27.0".into(),
            device: "coredevice".into(),
            transport_id: transport_id.into(),
            wireless,
            also: vec![],
            kind: DeviceKind::Ios,
        }
    }

    #[test]
    fn usb_only_passes_through() {
        let merged = merge_transports(vec![mock_ios("AAA", false, "3", "iPhone 16")]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].serial, "ios:AAA");
        assert!(!merged[0].wireless);
        assert_eq!(merged[0].transport_id, "3");
        assert!(merged[0].also.is_empty());
    }

    #[test]
    fn wifi_only_keeps_wireless_flag() {
        let merged = merge_transports(vec![mock_ios("AAA", true, "7", "iPhone 16")]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].serial, "ios:AAA");
        assert!(merged[0].wireless);
        assert_eq!(merged[0].transport_id, "7");
        assert!(merged[0].also.is_empty());
    }

    #[test]
    fn usb_and_wifi_dedups_preferring_usb_regardless_of_order() {
        // USB first, Wi-Fi second
        let merged = merge_transports(vec![
            mock_ios("AAA", false, "3", "iPhone 16"),
            mock_ios("AAA", true, "7", "iPhone 16"),
        ]);
        assert_eq!(merged.len(), 1);
        assert!(!merged[0].wireless);
        assert_eq!(merged[0].transport_id, "3");
        assert_eq!(merged[0].also, vec!["wifi:7"]);

        // Wi-Fi first, USB second
        let merged = merge_transports(vec![
            mock_ios("AAA", true, "7", "iPhone 16"),
            mock_ios("AAA", false, "3", "iPhone 16"),
        ]);
        assert_eq!(merged.len(), 1);
        assert!(!merged[0].wireless);
        assert_eq!(merged[0].transport_id, "3");
        assert_eq!(merged[0].also, vec!["wifi:7"]);
    }

    #[test]
    fn preserves_distinct_devices_and_merges_duplicates() {
        let merged = merge_transports(vec![
            mock_ios("AAA", true, "11", "iPhone A"),
            mock_ios("BBB", true, "12", "iPhone B"),
            mock_ios("AAA", false, "4", "iPhone A"),
            mock_ios("CCC", false, "5", "iPad C"),
        ]);
        assert_eq!(merged.len(), 3);

        assert_eq!(merged[0].serial, "ios:AAA");
        assert!(!merged[0].wireless);
        assert_eq!(merged[0].transport_id, "4");
        assert_eq!(merged[0].also, vec!["wifi:11"]);

        assert_eq!(merged[1].serial, "ios:BBB");
        assert!(merged[1].wireless);
        assert_eq!(merged[1].transport_id, "12");
        assert!(merged[1].also.is_empty());

        assert_eq!(merged[2].serial, "ios:CCC");
        assert!(!merged[2].wireless);
        assert_eq!(merged[2].transport_id, "5");
        assert!(merged[2].also.is_empty());
    }
}
