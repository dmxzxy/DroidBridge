//! USB management is explicit. Never enable Developer Mode or reboot a phone.
use super::{core::Core, ddi::Bundle, *};
use idevice::{
    amfi::AmfiClient,
    cryptexd::{self, CryptexdClient},
    mobile_image_mounter::ImageMounter,
    provider::{IdeviceProvider, UsbmuxdProvider},
};
use std::path::Path;
type Cryptex = CryptexdClient<Box<dyn idevice::ReadWrite>>;

// The daemon handles one operation per connection. Keep the concrete service
// type at Core::service so these futures can run on axum's multithread runtime.
async fn installed(core: &Core) -> Result<Option<cryptexd::InstalledCryptex>> {
    Ok(core
        .service::<Cryptex>()
        .await?
        .copy_installed()
        .await
        .map_err(err)?
        .into_iter()
        .find(|c| c.identifier == "com.apple.MobileAsset.DDI"))
}
async fn install(
    core: &Core,
    assets: cryptexd::Cryptex1Assets,
) -> Result<cryptexd::InstalledCryptex> {
    let ids = core
        .service::<Cryptex>()
        .await?
        .read_personalization_identifiers()
        .await
        .map_err(err)?;
    let nonce = core
        .service::<Cryptex>()
        .await?
        .cryptex_nonce(assets.nonce_domain().map_err(err)?)
        .await
        .map_err(err)?;
    let mut tss = idevice::tss::TSSRequest::new();
    tss.add_cryptex1_tags(&assets.build_identity, &ids, &nonce)
        .map_err(err)?;
    let reply = tss.send().await.map_err(err)?;
    let dict = reply.as_dictionary().ok_or("Invalid TSS response")?;
    let ticket = dict
        .get("Cryptex1,Ticket")
        .or_else(|| dict.get("ApImg4Ticket"))
        .and_then(plist::Value::as_data)
        .ok_or("Missing Cryptex ticket")?;
    let props = assets.cryptex1_properties().map_err(err)?;
    let request = cryptexd::CryptexInstallRequest::new(
        assets.image,
        assets.trustcache,
        ticket.to_vec(),
        assets.info,
        assets.volumehash,
        props,
    );
    core.service::<Cryptex>()
        .await?
        .install(request)
        .await
        .map_err(err)?;
    installed(core)
        .await?
        .ok_or_else(|| "Cryptex DDI verification failed".into())
}

async fn mounter(provider: &UsbmuxdProvider) -> Result<(ImageMounter, LockdownClient)> {
    let m = ImageMounter::connect(provider).await.map_err(err)?;
    // ImageMounter requires a fresh lockdown query after starting the service.
    let mut ld = LockdownClient::connect(provider).await.map_err(err)?;
    ld.get_value(Some("ProductVersion"), None)
        .await
        .map_err(err)?;
    Ok((m, ld))
}

#[derive(Debug, Default, PartialEq)]
struct Mounted {
    mounted: bool,
    version: Option<String>,
}
fn personalized(entries: &[plist::Value]) -> Mounted {
    for d in entries.iter().filter_map(plist::Value::as_dictionary) {
        let value = |name: &str| d.get(name).and_then(plist::Value::as_string);
        if value("DiskImageType").or_else(|| value("ImageType")) != Some("Personalized")
            || d.get("IsMounted").and_then(plist::Value::as_boolean) == Some(false)
        {
            continue;
        }
        let version = value("ProductBuildVersion")
            .or_else(|| value("BuildVersion"))
            .or_else(|| {
                d.get("ImageInfoPlist")?
                    .as_dictionary()?
                    .get("ProductBuildVersion")?
                    .as_string()
            });
        return Mounted {
            mounted: true,
            version: version.map(String::from),
        };
    }
    Mounted::default()
}
async fn current(m: &mut ImageMounter) -> Result<Mounted> {
    Ok(personalized(&m.copy_devices().await.map_err(err)?))
}

async fn developer(provider: &UsbmuxdProvider) -> Option<bool> {
    if let Ok(mut client) = AmfiClient::connect(provider).await
        && let Ok(v) = client.get_developer_mode_status().await
    {
        return Some(v);
    }
    mounter(provider)
        .await
        .ok()?
        .0
        .query_developer_mode_status()
        .await
        .ok()
}

async fn status(provider: &UsbmuxdProvider, version: &str) -> Value {
    let enabled = timeout(Duration::from_secs(5), developer(provider))
        .await
        .ok()
        .flatten();
    let mut warnings = vec![];
    let mut mounted = match timeout(Duration::from_secs(6), async {
        current(&mut mounter(provider).await?.0).await
    })
    .await
    .map_err(err)
    .and_then(|r| r)
    {
        Ok(m) => m,
        Err(e) => {
            warnings.push(format!("DDI: {e}"));
            Mounted::default()
        }
    };
    let mut services = core::Services::default();
    if enabled != Some(false) {
        match timeout(Duration::from_secs(8), Core::open(provider))
            .await
            .map_err(err)
            .and_then(|r| r)
        {
            Ok(core) => {
                services = core.services();
                if supports_cryptex(version) && core.has::<Cryptex>() {
                    match timeout(Duration::from_secs(6), installed(&core)).await {
                        Ok(Ok(Some(c))) => {
                            mounted = Mounted {
                                mounted: true,
                                version: Some(c.version),
                            }
                        }
                        Ok(Ok(None)) => (),
                        Ok(Err(e)) => warnings.push(format!("Cryptex: {e}")),
                        Err(_) => warnings.push("Cryptex timeout".into()),
                    }
                }
            }
            Err(e) => warnings.push(core::setup_error(e)),
        }
    }
    json!({"developer_mode":enabled,"ddi_mounted":mounted.mounted,"ddi_version":mounted.version,
        "services":services,"warnings":warnings,"ddi_kind":if use_cryptex(version){"Cryptex"}else{"Personalized"}})
}

fn use_cryptex(version: &str) -> bool {
    version
        .split('.')
        .next()
        .and_then(|n| n.parse::<u32>().ok())
        .is_some_and(|major| major >= 27)
}
fn supports_cryptex(version: &str) -> bool {
    use_cryptex(version)
        || version
            .strip_prefix("26.")
            .and_then(|s| s.split('.').next()?.parse::<u32>().ok())
            .is_some_and(|minor| minor >= 4)
}

async fn unmount_dmg(m: &mut ImageMounter) -> Result<()> {
    m.unmount_image("/System/Developer").await.map_err(err)?;
    if current(m).await?.mounted {
        return Err("Old DDI is still mounted".into());
    }
    Ok(())
}

async fn mount(
    provider: &UsbmuxdProvider,
    version: &str,
    data: &Path,
    body: bytes::Bytes,
) -> Result<()> {
    if developer(provider).await == Some(false) {
        return Err(tr!(
            "请先在手机上开启开发者模式",
            "Enable Developer Mode on the phone first"
        ));
    }
    let cryptex = use_cryptex(version);
    let dir = data.to_owned();
    let bundle = tokio::task::spawn_blocking(move || ddi::prepare(&dir, cryptex, &body))
        .await
        .map_err(err)??;
    let (mut m, mut ld) = mounter(provider).await?;
    // A PersonalizedDMG can be mounted before the first RSD connection.
    // Only inspect cryptexd on 26.x when replacing an existing image.
    let mut old = current(&mut m).await?;
    let tunnel = if cryptex || (old.mounted && supports_cryptex(version)) {
        Some(Core::open(provider).await?)
    } else {
        None
    };
    if let Some(core) = tunnel.as_ref()
        && core.has::<Cryptex>()
        && let Some(c) = installed(core).await?
    {
        if c.version == ddi::CRYPTEX_VERSION {
            return Ok(());
        }
        core.service::<Cryptex>()
            .await?
            .uninstall(&c.identifier, Some(&c.version))
            .await
            .map_err(err)?;
        if installed(core).await?.is_some() {
            return Err("Old Cryptex DDI is still installed".into());
        }
        // The same mount can also be reported by the image mounter.
        old = current(&mut m).await?;
    }
    match bundle {
        Bundle::Dmg {
            manifest,
            image,
            trust,
        } => {
            if old.version.as_deref() == Some(ddi::BUILD) {
                return Ok(());
            }
            ld.start_session(&provider.get_pairing_file().await.map_err(err)?)
                .await
                .map_err(err)?;
            let ecid = ld
                .get_value(Some("UniqueChipID"), None)
                .await
                .map_err(err)?
                .as_unsigned_integer()
                .ok_or("Missing ECID")?;
            let ids = m
                .query_personalization_identifiers(None)
                .await
                .map_err(err)?;
            let id = |key: &str| {
                ids.get(key)
                    .and_then(plist::Value::as_unsigned_integer)
                    .ok_or_else(|| format!("Missing {key}"))
            };
            let dict = plist::from_bytes(&manifest).map_err(err)?;
            idevice::tss::select_build_identity(&dict, id("BoardId")?, id("ChipID")?, None)
                .map_err(err)?;
            if old.mounted {
                unmount_dmg(&mut m).await?;
            }
            m.mount_personalized_with_callback(
                provider,
                image,
                trust,
                &manifest,
                None,
                ecid,
                |_| async {},
                (),
            )
            .await
            .map_err(|e| format!("DDI / Apple TSS: {e}"))?;
            let mounted = current(&mut m).await?;
            if !mounted.mounted || mounted.version.as_deref().is_some_and(|v| v != ddi::BUILD) {
                return Err("DDI mount verification failed".into());
            }
        }
        Bundle::Cryptex(assets) => {
            let core = tunnel
                .as_ref()
                .filter(|c| c.has::<Cryptex>())
                .ok_or("DDI: cryptexd unavailable")?;
            if old.mounted {
                unmount_dmg(&mut m).await?;
            }
            let result = install(core, assets)
                .await
                .map_err(|e| format!("Cryptex DDI / Apple TSS: {e}"))?;
            if result.version != ddi::CRYPTEX_VERSION {
                return Err(format!("Unexpected Cryptex DDI version {}", result.version));
            }
        }
    }
    Ok(())
}

async fn reveal(provider: &UsbmuxdProvider) -> Result<()> {
    AmfiClient::connect(provider)
        .await
        .map_err(err)?
        .reveal_developer_mode_option_in_ui()
        .await
        .map_err(err)
}

pub(crate) async fn execute(
    st: &AppState,
    serial: &str,
    action: &str,
    body: bytes::Bytes,
) -> Result<Value> {
    let hub = &st.mirrors.ios;
    let dev = hub.find(serial)?;
    let device = address()
        .connect(1)
        .await
        .map_err(err)?
        .get_devices()
        .await
        .map_err(err)?
        .into_iter()
        .find(|d| {
            d.connection_type == Connection::Usb
                && d.udid == serial[4..]
                && d.device_id.to_string() == dev.transport_id
        })
        .ok_or(OFFLINE)?;
    let p = device.to_provider(address(), "DroidBridge");
    match action {
        "reveal" => {
            reveal(&p).await?;
            Ok(json!({"revealed":true}))
        }
        "status" => Ok(status(&p, &dev.product).await),
        "mount_ddi" => {
            let slot = hub
                .slots
                .lock()
                .unwrap()
                .entry(serial.into())
                .or_default()
                .clone();
            let link = slot.try_lock().map_err(|_| "iOS device busy")?;
            if link.upgrade().is_some() {
                return Err(tr!(
                    "请先关闭投屏并等待 MCP 会话释放（约 15 秒）",
                    "Close the mirror and wait about 15 seconds for idle MCP sessions to end"
                ));
            }
            mount(&p, &dev.product, &st.cfg.data_dir, body).await?;
            sleep(Duration::from_millis(800)).await;
            Ok(status(&p, &dev.product).await)
        }
        _ => Err("Unknown iOS action".into()),
    }
}

pub async fn probe(args: Vec<String>) -> Result<()> {
    let mut args = args.into_iter();
    let (mut do_mount, mut do_reveal, mut frames, mut tap, mut serial) =
        (false, false, false, None, None);
    let mut data = crate::default_data_dir();
    while let Some(arg) = args.next() {
        match arg.as_str(){
            "--mount"=>do_mount=true,
            "--reveal"=>do_reveal=true,
            "--frames"=>frames=true,
            "--serial"=>serial=Some(args.next().ok_or("Missing serial")?),
            "--data"=>data=args.next().ok_or("Missing data directory")?.into(),
            "--tap"=>{
                let mut coordinate=||args.next().and_then(|s|s.parse::<f64>().ok()).filter(|n|(0.0..=1.0).contains(n)).ok_or("Use normalized X Y in [0,1]");
                tap=Some((coordinate()?,coordinate()?));
            }
            _=>return Err("Usage: ios_probe [--serial UDID] [--reveal] [--data DIR] [--mount] [--frames] [--tap X Y]".into())
        }
    }
    let mut devices = address()
        .connect(1)
        .await
        .map_err(err)?
        .get_devices()
        .await
        .map_err(err)?
        .into_iter()
        .filter(|d| {
            d.connection_type == Connection::Usb && serial.as_ref().is_none_or(|s| s == &d.udid)
        });
    let device = devices.next().ok_or(OFFLINE)?;
    if devices.next().is_some() {
        return Err("Multiple USB devices, specify --serial UDID".into());
    }
    let provider = device.to_provider(address(), "DroidBridge");
    let mut ld = LockdownClient::connect(&provider).await.map_err(err)?;
    let info = ld.get_value(None, None).await.map_err(err)?;
    let dict = info.as_dictionary().ok_or(OFFLINE)?;
    let field = |k: &str| dict.get(k).and_then(plist::Value::as_string);
    let version = field("ProductVersion").ok_or(OFFLINE)?;
    if !matches!(field("DeviceClass"), Some("iPhone" | "iPad"))
        || version
            .split('.')
            .next()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or_default()
            < 18
    {
        return Err("Requires iOS / iPadOS 18+".into());
    }
    println!("iOS {version}");
    if do_reveal {
        reveal(&provider).await?;
    }
    if do_mount {
        mount(&provider, version, &data, bytes::Bytes::new()).await?;
        sleep(Duration::from_secs(1)).await;
    }
    println!("{}", status(&provider, version).await);
    let core = Core::open(&provider).await?;
    let mut names: Vec<_> = core.handshake.services.keys().collect();
    names.sort();
    println!("RSD ({}): {names:?}", names.len());
    if core.services().hid {
        match core.hid().await {
            Ok(mut hid) => println!(
                "HID surfaces without DisplayService: {:?}",
                hid.list_connected_services().await.map(|v| v.len())
            ),
            Err(e) => println!("HID: {e}"),
        }
    }
    if let Some(p) = tap {
        core.gesture(p, p, 0).await?;
        println!("HID tap sent");
    }
    if frames {
        let mut capture = core.capture().await?;
        let start = Instant::now();
        for n in 1..=10 {
            let (bytes, size) = capture.next(&core).await?;
            println!(
                "Frame {n}: {:?} {size:?} {} bytes",
                image::guess_format(&bytes).map_err(err)?,
                bytes.len()
            );
        }
        println!(
            "10 frames in {:?}, {:.2} FPS",
            start.elapsed(),
            10.0 / start.elapsed().as_secs_f64()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn detect_mounted_ddi_even_without_signature() {
        let list:Vec<plist::Value>=serde_json::from_value(json!([
            {"DiskImageType":"Other","IsMounted":true},
            {"DiskImageType":"Personalized","IsMounted":false},
            {"DiskImageType":"Personalized","IsMounted":true,"ImageInfoPlist":{"ProductBuildVersion":"27B52"}}
        ])).unwrap();
        assert_eq!(personalized(&list[..2]), Mounted::default());
        assert_eq!(
            personalized(&list),
            Mounted {
                mounted: true,
                version: Some(ddi::BUILD.into())
            }
        );
    }
    #[test]
    fn ddi_routes_do_not_select_video() {
        assert!(!supports_cryptex("18.3"));
        assert!(supports_cryptex("26.6"));
        assert!(!use_cryptex("26.6"));
        assert!(use_cryptex("27.0"));
    }
}
