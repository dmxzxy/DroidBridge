//! CoreDevice over a userspace USB tunnel. No OS tunnel, external decoder or local HTTP server.
use super::{LIMIT, Point, Result, err};
use bytes::{BufMut, Bytes, BytesMut};
use idevice::{
    IdeviceService, ReadWrite,
    core_device::{self as cd, display_stream as dsp},
    core_device_proxy::CoreDeviceProxy,
    provider::UsbmuxdProvider,
    rsd::RsdHandshake,
    tcp::handle::{AdapterHandle, UdpSocketHandle},
};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, broadcast, watch};
use tokio::time::{sleep, timeout};
use uuid::Uuid;

type Wire = Box<dyn ReadWrite>;
type Video = std::result::Result<(Bytes, bool), String>;

pub(super) struct Core {
    adapter: AdapterHandle,
    handshake: RsdHandshake,
    touch: Mutex<cd::UniversalHidServiceClient<Wire>>,
    buttons: Mutex<Option<cd::IndigoHidClient<Wire>>>,
    reset: watch::Sender<()>,
    frames: broadcast::Sender<Video>,
}

// Keep the service type monomorphic across the async trait boundary.
fn connect<T: idevice::RsdService + Send + 'static>(
    rsd: &RsdHandshake,
    adapter: &AdapterHandle,
) -> impl Future<Output = Result<T>> + Send + 'static + use<T> {
    let mut handshake = rsd.clone();
    let mut handle = adapter.clone();
    async move { handshake.connect::<T>(&mut handle).await.map_err(err) }
}

impl Core {
    pub async fn open(provider: &UsbmuxdProvider) -> Result<Self> {
        let proxy = CoreDeviceProxy::connect(provider).await.map_err(err)?;
        let port = proxy.tunnel_info().server_rsd_port;
        let mut adapter = proxy
            .create_software_tunnel()
            .map_err(err)?
            .to_async_handle();
        let mut handshake = RsdHandshake::new(adapter.connect(port).await.map_err(err)?)
            .await
            .map_err(err)?;
        let media = Media::start(&mut adapter, &mut handshake).await?;
        let touch = connect(&handshake, &adapter).await?;
        let (frames, _) = broadcast::channel(4);
        let (reset, rx) = watch::channel(());
        let tx = frames.clone();
        tokio::spawn(async move {
            if let Err(e) = media.pump(&tx, rx).await {
                let _ = tx.send(Err(e));
            }
        });
        Ok(Self {
            adapter,
            handshake,
            touch: Mutex::new(touch),
            buttons: Mutex::new(None),
            frames,
            reset,
        })
    }

    pub fn reset(&self) {
        self.reset.send_replace(());
    }
    pub fn closed(&self) -> bool {
        self.reset.is_closed()
    }
    pub async fn stream(&self, m: &crate::mirror::Mirror) -> Result<()> {
        let mut rx = self.frames.subscribe();
        self.reset();
        let mut need_key = true;
        loop {
            let item = tokio::select! {
                _=self.reset.closed()=>return Err("CoreDevice display disconnected".into()),
                v=rx.recv()=>v,
            };
            match item {
                Ok(Ok((frame, key))) => {
                    if need_key && !key {
                        continue;
                    }
                    need_key = false;
                    m.publish_video(frame, false, key);
                }
                Ok(Err(e)) => return Err(e),
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    need_key = true;
                    self.reset();
                }
                Err(_) => return Err("CoreDevice stream closed".into()),
            }
        }
    }
    pub async fn image(&self) -> Result<Vec<u8>> {
        let mut service: cd::ScreenCaptureServiceClient<Wire> =
            connect(&self.handshake, &self.adapter).await?;
        service
            .take_screenshot(None, cd::ImageFormat::Png)
            .await
            .map_err(err)
    }
    pub async fn contact(&self, end: bool, p: Point) -> Result<()> {
        let (x, y) = units(p);
        let state = if end {
            cd::TOUCHSCREEN_STATE_RELEASE
        } else {
            cd::TOUCHSCREEN_STATE_CONTACT
        };
        self.touch
            .lock()
            .await
            .send_touchscreen(state, x, y, None)
            .await
            .map_err(err)
    }
    pub async fn gesture(&self, a: Point, b: Point, ms: u32) -> Result<()> {
        let (x, y) = units(a);
        let (u, v) = units(b);
        let mut hid = self.touch.lock().await;
        if ms == 0 {
            return hid.tap(x, y).await.map_err(err);
        }
        let steps = if a == b { 1 } else { (ms / 16).clamp(2, 120) };
        hid.drag(x, y, u, v, steps, (ms / steps) as u64)
            .await
            .map_err(err)
    }

    async fn keyboard(&self, codes: &[u16]) -> Result<()> {
        let usages = codes
            .iter()
            .map(|&code| cd::KeyboardUsage::new(code))
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(err)?;
        let mut hid = self.touch.lock().await;
        let mut kb = hid.create_main_keyboard().await.map_err(err)?;
        let result = hid
            .set_main_keyboard_usages(&mut kb, usages)
            .await
            .map_err(err);
        sleep(Duration::from_millis(30)).await;
        let release = hid.reset_main_keyboard(&mut kb).await.map_err(err);
        let removed = hid.remove_main_keyboard(&mut kb).await.map_err(err);
        result.and(release).and(removed)
    }
    pub async fn text(&self, s: &str) -> Result<()> {
        let mut board: cd::PasteboardServiceClient<Wire> =
            connect(&self.handshake, &self.adapter).await?;
        board
            .set_text(s, cd::GENERAL_PASTEBOARD)
            .await
            .map_err(err)?;
        self.keyboard(&[227, 25]).await
    }
    pub async fn key(&self, key: u32) -> Result<()> {
        let (page, code) = match key {
            3 => (12, 64),
            24 => (12, 233),
            25 => (12, 234),
            26 => (1, 129),
            66 => return self.keyboard(&[40]).await,
            67 => return self.keyboard(&[42]).await,
            _ => return Err("Unsupported iOS key".into()),
        };
        let mut buttons = self.buttons.lock().await;
        if buttons.is_none() {
            *buttons = Some(connect(&self.handshake, &self.adapter).await?);
        }
        let service = buttons.as_mut().unwrap();
        service
            .send_button(page, code, cd::ButtonState::Down)
            .await
            .map_err(err)?;
        sleep(Duration::from_millis(50)).await;
        service
            .send_button(page, code, cd::ButtonState::Up)
            .await
            .map_err(err)
    }
}
fn units((x, y): Point) -> (u16, u16) {
    let norm = |v: f64| (65535. * v.clamp(0., 1.)).round() as u16;
    (norm(x), norm(y))
}

struct Media {
    display: dsp::DisplayServiceClient<Wire>,
    video: UdpSocketHandle,
    audio: UdpSocketHandle,
    ssrc: u32,
}
impl Media {
    async fn start(adapter: &mut AdapterHandle, rsd: &mut RsdHandshake) -> Result<Self> {
        let mut display: dsp::DisplayServiceClient<Wire> = connect(rsd, adapter).await?;
        let audio = adapter.bind_udp(0).await.map_err(err)?;
        let video = adapter.bind_udp(0).await.map_err(err)?;
        // Wire profile and feature mask from the idevice-tools CoreDevice example.
        // Both offers must share a session. HID becomes available after video starts.
        let profile = dsp::CallInfoBlob {
            call_id: 0,
            client_version: 1,
            device_type: "Mac17,7".into(),
            framework_version: "2205.3.1".into(),
            os_version: "25F71".into(),
            device_name: None,
            audio_device_uid: None,
        };
        let session = Uuid::new_v4();
        let ssrc = crate::util::random_scid();
        let call = || Uuid::new_v4().to_string().to_uppercase();
        let host = adapter.host_ip().to_string();
        let peer = adapter.peer_ip().to_string();
        let sound = dsp::build_screen_audio_offer(&call(), &profile).map_err(err)?;
        let picture = dsp::build_screen_video_offer(&call(), &profile, ssrc).map_err(err)?;
        const FEATURES: u64 = 140;
        display
            .start_media_stream(dsp::build_start_audio_parameters(
                &host,
                audio.local_port(),
                &peer,
                50000,
                sound,
                FEATURES,
                session,
            ))
            .await
            .map_err(err)?;
        display
            .start_media_stream(dsp::build_start_video_parameters(
                &host,
                video.local_port(),
                &peer,
                50001,
                picture,
                FEATURES,
                1,
                session,
            ))
            .await
            .map_err(err)?;
        Ok(Self {
            display,
            video,
            audio,
            ssrc,
        })
    }

    async fn pump(
        mut self,
        tx: &broadcast::Sender<Video>,
        mut reset: watch::Receiver<()>,
    ) -> Result<()> {
        let mut frames = Frames::default();
        let mut source = None;
        let mut need_key = true;
        let mut last_pli = None::<Instant>;
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_video = Instant::now();
        loop {
            tokio::select! {
                event=reset.changed()=> {
                    if event.is_err(){break;}
                    need_key=true;
                }
                // Audio is required for negotiation. Drain it without retaining or forwarding it.
                packet=self.audio.recv()=> {packet.map_err(err)?;}
                _=tick.tick()=>{
                    if last_video.elapsed()>Duration::from_secs(20) {return Err("CoreDevice video timeout".into());}
                    if let Some((port,_))=source {
                        self.video.send_to(port,dsp::build_liveness(self.ssrc,"DroidBridge",&[])).await.map_err(err)?;
                    }
                }
                packet=self.video.recv()=>{
                    let dg=packet.map_err(err)?;
                    last_video=Instant::now();
                    if dsp::is_rtcp(&dg.data){continue;}
                    let Some(pkt)=dsp::RtpPacket::parse(&dg.data) else{continue};
                    if pkt.version!=2 || pkt.payload_type!=100 {continue;}
                    source=Some((dg.source_port,pkt.ssrc));
                    if let Some((frame,key))=frames.push(&pkt)? {
                        if key {need_key=false;}
                        let _=tx.send(Ok((frame,key)));
                    }
                }
            }
            if need_key
                && let Some((port, id)) = source
                && last_pli.is_none_or(|t| t.elapsed() > Duration::from_millis(800))
            {
                self.video
                    .send_to(port, dsp::build_pli(self.ssrc, id))
                    .await
                    .map_err(err)?;
                last_pli = Some(Instant::now());
            }
        }
        let _ = timeout(Duration::from_secs(2), self.display.stop_media_stream()).await;
        Ok(())
    }
}

#[derive(Default)]
struct Frames {
    depay: dsp::HevcDepacketizer,
    size: usize,
    last: Option<u32>,
    pts: u64,
}
impl Frames {
    fn push(&mut self, p: &dsp::RtpPacket<'_>) -> Result<Option<(Bytes, bool)>> {
        self.size += p.payload.len();
        if self.size > LIMIT {
            return Err("CoreDevice frame exceeds size limit".into());
        }
        self.depay.push(p.sequence_number, p.timestamp, p.payload);
        if !p.marker {
            return Ok(None);
        }
        self.size = 0;
        let data = self.depay.take_output();
        if !self.depay.has_parameter_sets() || data.is_empty() {
            return Ok(None);
        }
        let mut key = false;
        let mut vcl = false;
        for prefix in data.windows(4) {
            if prefix[..3] == [0, 0, 1] {
                let kind = (prefix[3] >> 1) & 63;
                if kind <= 31 {
                    vcl = true;
                    key = (16..=23).contains(&kind);
                    break;
                }
            }
        }
        if !vcl {
            return Ok(None);
        }
        if let Some(last) = self.last {
            let delta = p.timestamp.wrapping_sub(last);
            self.pts += if delta > 0 && delta < 900_000 {
                delta as u64 * 100 / 9
            } else {
                16667
            };
        }
        self.last = Some(p.timestamp);
        let mut frame = BytesMut::with_capacity(data.len() + 9);
        frame.put_u8(if key { 2 } else { 0 });
        frame.put_u64(self.pts);
        frame.extend_from_slice(&data);
        Ok(Some((frame.freeze(), key)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hid_normalized_coords() {
        assert_eq!(units((-1., 1.2)), (0, 65535));
        assert_eq!(units((0.5, 0.25)), (32768, 16384));
    }

    #[test]
    fn annex_b_frames_retain_parameter_sets_and_wrap_time() {
        let mut frames = Frames::default();
        let mut seq = u16::MAX - 2;
        let mut packet = |t: u32, marker: bool, nal: u8| {
            let mut bytes = vec![128, 100 | if marker { 128 } else { 0 }];
            bytes.extend_from_slice(&seq.to_be_bytes());
            seq = seq.wrapping_add(1);
            bytes.extend_from_slice(&t.to_be_bytes());
            bytes.extend_from_slice(&[0, 0, 0, 1, nal << 1, 1, 128]);
            frames
                .push(&dsp::RtpPacket::parse(&bytes).unwrap())
                .unwrap()
        };
        let start = u32::MAX - 899;
        for nal in [32, 33, 34] {
            assert!(packet(start, false, nal).is_none());
        }
        let (key, flag) = packet(start, true, 19).unwrap();
        assert!(flag);
        assert_eq!(key[0], 2);
        assert!(key[9..].windows(4).any(|p| p == [0, 0, 1, 64]));
        let (delta, flag) = packet(900, true, 1).unwrap();
        assert!(!flag);
        assert_eq!(u64::from_be_bytes(delta[1..9].try_into().unwrap()), 20000);
        let (repeated, _) = packet(2700, true, 19).unwrap();
        assert!(repeated[9..].windows(4).any(|p| p == [0, 0, 1, 64]));
    }
}
