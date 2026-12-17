//! macOS CoreMediaIO + VideoToolbox hardware H.264 stream for USB-connected iOS devices.
//! On non-macOS platforms this module compiles to lightweight no-op stubs.
use super::Result;
#[cfg(target_os = "macos")]
use super::LIMIT;
use crate::mirror::StreamOpts;
use bytes::Bytes;

pub(super) struct Frame {
    pub data: Bytes,
    pub pts_us: u64,
    pub key: bool,
    pub width: u32,
    pub height: u32,
    pub codec: String,
}

pub(super) const fn supported() -> bool {
    cfg!(target_os = "macos")
}

#[cfg(not(target_os = "macos"))]
pub(super) fn init() {}

#[cfg(not(target_os = "macos"))]
pub(super) fn probe(_udid: &str, _name: &str, _total_usb_ios: usize) -> Result<()> {
    Err("CoreMediaIO is only available on macOS".into())
}

#[cfg(not(target_os = "macos"))]
pub(super) struct Stream;

#[cfg(not(target_os = "macos"))]
impl Stream {
    pub async fn start(
        _udid: &str,
        _name: &str,
        _total_usb_ios: usize,
        _opts: &StreamOpts,
    ) -> Result<Self> {
        Err("CoreMediaIO is only available on macOS".into())
    }
    pub async fn recv(&mut self) -> Result<Frame> {
        Err("CoreMediaIO is only available on macOS".into())
    }
    pub fn request_keyframe(&self) {}
    pub fn diag(&self) -> String {
        String::new()
    }
    pub async fn stop(self) {}
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use std::ffi::{CStr, CString, c_char, c_int, c_void};
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::mpsc;

    type FrameCb = unsafe extern "C" fn(
        ctx: *mut c_void,
        data: *const u8,
        len: usize,
        pts_us: u64,
        is_key: c_int,
        width: u32,
        height: u32,
        codec: *const c_char,
    );
    type ErrorCb = unsafe extern "C" fn(ctx: *mut c_void, msg: *const c_char);

    unsafe extern "C" {
        fn db_cmio_init();
        fn db_cmio_run_main_loop();
        fn db_cmio_stop_main_loop();
        fn db_cmio_probe(
            udid: *const c_char,
            device_name: *const c_char,
            total_usb_ios: c_int,
            err_buf: *mut c_char,
            err_len: usize,
        ) -> c_int;
        fn db_cmio_start(
            udid: *const c_char,
            device_name: *const c_char,
            total_usb_ios: c_int,
            max_size: u32,
            bit_rate: u32,
            max_fps: u32,
            on_frame: FrameCb,
            on_error: ErrorCb,
            ctx: *mut c_void,
            err_buf: *mut c_char,
            err_len: usize,
        ) -> *mut c_void;
        fn db_cmio_request_keyframe(handle: *mut c_void);
        fn db_cmio_diag(handle: *mut c_void, buf: *mut c_char, len: usize);
        fn db_cmio_stop(handle: *mut c_void);
    }

    struct CallbackCtx {
        tx: mpsc::Sender<Result<Frame>>,
        need_key: AtomicBool,
    }

    unsafe extern "C" fn on_frame(
        ctx: *mut c_void,
        data: *const u8,
        len: usize,
        pts_us: u64,
        is_key: c_int,
        width: u32,
        height: u32,
        codec: *const c_char,
    ) {
        if ctx.is_null() || data.is_null() || len == 0 || len > LIMIT {
            return;
        }
        let cb = unsafe { &*(ctx as *const CallbackCtx) };
        let key = is_key != 0;
        if !key && cb.need_key.load(Ordering::Relaxed) {
            return;
        }
        let slice = unsafe { std::slice::from_raw_parts(data, len) };
        let codec = if codec.is_null() {
            "avc1.64002a".to_string()
        } else {
            unsafe { CStr::from_ptr(codec) }
                .to_string_lossy()
                .into_owned()
        };
        let frame = Frame {
            data: Bytes::copy_from_slice(slice),
            pts_us,
            key,
            width,
            height,
            codec,
        };
        match cb.tx.try_send(Ok(frame)) {
            Ok(()) => {
                if key {
                    cb.need_key.store(false, Ordering::Relaxed);
                }
            }
            Err(_) => {
                cb.need_key.store(true, Ordering::Relaxed);
            }
        }
    }

    unsafe extern "C" fn on_error(ctx: *mut c_void, msg: *const c_char) {
        if ctx.is_null() {
            return;
        }
        let cb = unsafe { &*(ctx as *const CallbackCtx) };
        let text = if msg.is_null() {
            "macOS CoreMediaIO capture error".to_string()
        } else {
            unsafe { CStr::from_ptr(msg) }
                .to_string_lossy()
                .into_owned()
        };
        let _ = cb.tx.try_send(Err(text));
    }

    struct RawHandle {
        handle: *mut c_void,
        ctx: *mut CallbackCtx,
    }
    unsafe impl Send for RawHandle {}
    unsafe impl Sync for RawHandle {}

    impl Drop for RawHandle {
        fn drop(&mut self) {
            unsafe {
                if !self.handle.is_null() {
                    db_cmio_stop(self.handle);
                    self.handle = std::ptr::null_mut();
                }
                if !self.ctx.is_null() {
                    drop(Box::from_raw(self.ctx));
                    self.ctx = std::ptr::null_mut();
                }
            }
        }
    }

    pub(crate) fn init() {
        unsafe { db_cmio_init() };
    }

    pub(crate) fn run_main_loop() {
        unsafe { db_cmio_run_main_loop() };
    }

    pub(crate) fn stop_main_loop() {
        unsafe { db_cmio_stop_main_loop() };
    }

    pub(crate) fn probe(udid: &str, name: &str, total_usb_ios: usize) -> Result<()> {
        let c_udid = CString::new(udid).unwrap_or_default();
        let c_name = CString::new(name).unwrap_or_default();
        let mut err_buf = [0 as c_char; 512];
        let ok = unsafe {
            db_cmio_probe(
                c_udid.as_ptr(),
                c_name.as_ptr(),
                total_usb_ios.min(c_int::MAX as usize) as c_int,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if ok != 0 {
            Ok(())
        } else {
            let msg = unsafe { CStr::from_ptr(err_buf.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            Err(if msg.is_empty() {
                "CoreMediaIO device unavailable".into()
            } else {
                msg
            })
        }
    }

    pub(crate) struct Stream {
        raw: RawHandle,
        rx: mpsc::Receiver<Result<Frame>>,
    }

    impl Stream {
        pub async fn start(
            udid: &str,
            name: &str,
            total_usb_ios: usize,
            opts: &StreamOpts,
        ) -> Result<Self> {
            let udid = udid.to_owned();
            let name = name.to_owned();
            let max_size = opts.max_size;
            let bit_rate = opts.bit_rate;
            let max_fps = opts.max_fps;
            let (tx, rx) = mpsc::channel(16);
            let raw = tokio::task::spawn_blocking(move || {
                let c_udid = CString::new(udid).unwrap_or_default();
                let c_name = CString::new(name).unwrap_or_default();
                let ctx = Box::into_raw(Box::new(CallbackCtx {
                    tx,
                    need_key: AtomicBool::new(true),
                }));
                let mut err_buf = [0 as c_char; 512];
                let handle = unsafe {
                    db_cmio_start(
                        c_udid.as_ptr(),
                        c_name.as_ptr(),
                        total_usb_ios.min(c_int::MAX as usize) as c_int,
                        max_size,
                        bit_rate,
                        max_fps,
                        on_frame,
                        on_error,
                        ctx as *mut c_void,
                        err_buf.as_mut_ptr(),
                        err_buf.len(),
                    )
                };
                if handle.is_null() {
                    unsafe { drop(Box::from_raw(ctx)) };
                    let msg = unsafe { CStr::from_ptr(err_buf.as_ptr()) }
                        .to_string_lossy()
                        .into_owned();
                    return Err(if msg.is_empty() {
                        "Failed to start macOS CoreMediaIO capture".into()
                    } else {
                        msg
                    });
                }
                Ok(RawHandle { handle, ctx })
            })
            .await
            .map_err(|e| e.to_string())??;
            Ok(Self { raw, rx })
        }

        pub async fn recv(&mut self) -> Result<Frame> {
            match self.rx.recv().await {
                Some(item) => item,
                None => Err("macOS CoreMediaIO capture stopped".into()),
            }
        }

        pub fn request_keyframe(&self) {
            if !self.raw.handle.is_null() {
                unsafe { db_cmio_request_keyframe(self.raw.handle) };
            }
        }

        pub fn diag(&self) -> String {
            if self.raw.handle.is_null() {
                return String::new();
            }
            let mut buf = [0 as c_char; 512];
            unsafe { db_cmio_diag(self.raw.handle, buf.as_mut_ptr(), buf.len()) };
            unsafe { CStr::from_ptr(buf.as_ptr()) }
                .to_string_lossy()
                .into_owned()
        }

        pub async fn stop(self) {
            let _ = tokio::task::spawn_blocking(move || drop(self)).await;
        }
    }
}

#[cfg(target_os = "macos")]
pub(super) use imp::{Stream, init, probe, run_main_loop, stop_main_loop};
