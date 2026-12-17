//! macOS CoreMediaIO + VideoToolbox H.264 capture for USB-connected iOS devices.
//! Produces self-contained Annex-B H.264 access units (SPS+PPS in-band on every keyframe)
//! so DroidBridge's WebCodecs viewer plays at 60 FPS with zero extra drivers or certificates.

#import <AVFoundation/AVFoundation.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreMediaIO/CMIOHardware.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <VideoToolbox/VideoToolbox.h>

#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

typedef void (*DbCmioFrameCb)(
    void *ctx,
    const uint8_t *data,
    size_t len,
    uint64_t pts_us,
    int is_key,
    uint32_t width,
    uint32_t height,
    const char *codec
);

typedef void (*DbCmioErrorCb)(void *ctx, const char *msg);

static uint64_t db_now_us(void) {
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000ULL;
}

static void db_write_err(char *buf, size_t len, const char *msg) {
    if (!buf || len == 0) return;
    snprintf(buf, len, "%s", msg ? msg : "unknown error");
}

static NSString *db_norm_udid(NSString *raw) {
    if (!raw) return @"";
    NSMutableString *out = [NSMutableString stringWithCapacity:raw.length];
    for (NSUInteger i = 0; i < raw.length; i++) {
        unichar c = [raw characterAtIndex:i];
        if (c == '-') continue;
        if (c >= 'A' && c <= 'Z') c = (unichar)(c - 'A' + 'a');
        [out appendFormat:@"%C", c];
    }
    return out;
}

static OSStatus g_cmio_allow_status = -1;
static AVCaptureDeviceDiscoverySession *g_cmio_discovery = nil;
static id g_cmio_conn_observer = nil;
static NSThread *g_cmio_thread = nil;
static atomic_int g_main_loop_running = 0;
static atomic_int g_main_loop_stop = 0;

void db_cmio_run_main_loop(void) {
    @autoreleasepool {
        if (atomic_load(&g_main_loop_stop) != 0) {
            return;
        }
        NSRunLoop *rl = [NSRunLoop mainRunLoop];
        [rl addPort:[NSMachPort port] forMode:NSDefaultRunLoopMode];
        atomic_store(&g_main_loop_running, 1);
        while (atomic_load(&g_main_loop_stop) == 0) {
            @autoreleasepool {
                CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.25, false);
            }
        }
        atomic_store(&g_main_loop_running, 0);
    }
}

void db_cmio_stop_main_loop(void) {
    atomic_store(&g_main_loop_stop, 1);
    CFRunLoopStop(CFRunLoopGetMain());
}

static NSArray<AVCaptureDeviceType> *db_external_device_types(void) {
    NSMutableArray<AVCaptureDeviceType> *types = [NSMutableArray array];
    if (@available(macOS 14.0, *)) {
        [types addObject:AVCaptureDeviceTypeExternal];
    } else {
        [types addObject:AVCaptureDeviceTypeExternalUnknown];
    }
    return types;
}

static const char *db_auth_name(AVAuthorizationStatus s) {
    switch (s) {
        case AVAuthorizationStatusAuthorized: return "authorized";
        case AVAuthorizationStatusNotDetermined: return "notDetermined";
        case AVAuthorizationStatusDenied: return "denied";
        case AVAuthorizationStatusRestricted: return "restricted";
    }
    return "unknown";
}

static uint32_t db_cmio_raw_device_count(void) {
    CMIOObjectPropertyAddress prop = {
        kCMIOHardwarePropertyDevices,
        kCMIOObjectPropertyScopeGlobal,
        0
    };
    UInt32 dataSize = 0;
    OSStatus st = CMIOObjectGetPropertyDataSize(kCMIOObjectSystemObject, &prop, 0, NULL, &dataSize);
    if (st != noErr) return 0;
    return dataSize / (UInt32)sizeof(CMIOObjectID);
}

static void db_cmio_setup_here(void) {
    CMIOObjectPropertyAddress prop = {
        kCMIOHardwarePropertyAllowScreenCaptureDevices,
        kCMIOObjectPropertyScopeGlobal,
        0
    };
    UInt32 allow = 1;
    g_cmio_allow_status = CMIOObjectSetPropertyData(
        kCMIOObjectSystemObject,
        &prop,
        0,
        NULL,
        sizeof(allow),
        &allow
    );
    // Register connection observer and trigger an initial warm-up query so
    // macOS wakes up iOSScreenCaptureAssistant for USB-attached iOS devices.
    if (!g_cmio_conn_observer) {
        g_cmio_conn_observer = [[NSNotificationCenter defaultCenter]
            addObserverForName:AVCaptureDeviceWasConnectedNotification
                        object:nil
                         queue:nil
                    usingBlock:^(NSNotification *note) {
                        (void)note;
                    }];
    }
    if (!g_cmio_discovery) {
        g_cmio_discovery =
            [AVCaptureDeviceDiscoverySession discoverySessionWithDeviceTypes:db_external_device_types()
                                                                   mediaType:nil
                                                                    position:AVCaptureDevicePositionUnspecified];
    }
    (void)g_cmio_discovery.devices;
    (void)[AVCaptureDevice devices];
    (void)db_cmio_raw_device_count();
}

@interface DbCmioRunLoopHost : NSObject
- (void)runLoopMain:(id)readySem;
@end

@implementation DbCmioRunLoopHost
- (void)runLoopMain:(id)readySem {
    @autoreleasepool {
        NSRunLoop *rl = [NSRunLoop currentRunLoop];
        [rl addPort:[NSMachPort port] forMode:NSDefaultRunLoopMode];
        db_cmio_setup_here();
        if (readySem) {
            dispatch_semaphore_signal((dispatch_semaphore_t)readySem);
        }
        while (YES) {
            @autoreleasepool {
                [rl runMode:NSDefaultRunLoopMode beforeDate:[NSDate dateWithTimeIntervalSinceNow:1.0]];
            }
        }
    }
}
@end

void db_cmio_init(void) {
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        // Wait briefly if the server main thread is just entering db_cmio_run_main_loop().
        for (int i = 0; i < 20 && atomic_load(&g_main_loop_running) == 0; i++) {
            usleep(10000);
        }
        if (atomic_load(&g_main_loop_running) != 0) {
            if ([NSThread isMainThread]) {
                db_cmio_setup_here();
            } else {
                dispatch_semaphore_t ready = dispatch_semaphore_create(0);
                dispatch_async(dispatch_get_main_queue(), ^{
                    db_cmio_setup_here();
                    dispatch_semaphore_signal(ready);
                });
                dispatch_semaphore_wait(ready, dispatch_time(DISPATCH_TIME_NOW, 3 * NSEC_PER_SEC));
            }
            return;
        }
        dispatch_semaphore_t ready = dispatch_semaphore_create(0);
        DbCmioRunLoopHost *host = [[DbCmioRunLoopHost alloc] init];
        g_cmio_thread = [[NSThread alloc] initWithTarget:host selector:@selector(runLoopMain:) object:ready];
        g_cmio_thread.name = @"droidbridge.cmio.runloop";
        [g_cmio_thread start];
        dispatch_semaphore_wait(ready, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC));
    });
}

static NSArray<AVCaptureDevice *> *db_all_external_devices(void) {
    NSMutableArray<AVCaptureDevice *> *all = [NSMutableArray array];
    NSMutableSet<NSString *> *seen = [NSMutableSet set];
    NSArray<AVCaptureDevice *> *fromGlobal = g_cmio_discovery ? g_cmio_discovery.devices : @[];
    AVCaptureDeviceDiscoverySession *fresh =
        [AVCaptureDeviceDiscoverySession discoverySessionWithDeviceTypes:db_external_device_types()
                                                               mediaType:nil
                                                                position:AVCaptureDevicePositionUnspecified];
    NSArray<AVCaptureDevice *> *legacy = [AVCaptureDevice devices] ?: @[];
    for (NSArray<AVCaptureDevice *> *list in @[fromGlobal, fresh.devices ?: @[], legacy]) {
        for (AVCaptureDevice *dev in list) {
            if (!dev.isConnected) continue;
            NSString *uid = dev.uniqueID ?: @"";
            if ([seen containsObject:uid]) continue;
            [seen addObject:uid];
            [all addObject:dev];
        }
    }
    return all;
}

static BOOL db_is_ios_capture_device(AVCaptureDevice *dev) {
    if (!dev || !dev.isConnected) return NO;
    BOOL hasVideoOrMuxed = [dev hasMediaType:AVMediaTypeMuxed] || [dev hasMediaType:AVMediaTypeVideo];
    if (!hasVideoOrMuxed) return NO;
    NSString *model = dev.modelID ?: @"";
    if ([model rangeOfString:@"iOS" options:NSCaseInsensitiveSearch].location != NSNotFound ||
        [model rangeOfString:@"iPad" options:NSCaseInsensitiveSearch].location != NSNotFound ||
        [model rangeOfString:@"iPhone" options:NSCaseInsensitiveSearch].location != NSNotFound) {
        return YES;
    }
    return [dev hasMediaType:AVMediaTypeMuxed];
}

static AVCaptureDevice *db_find_device(
    NSString *udid,
    NSString *deviceName,
    int totalUsbIos,
    NSString **reasonOut
) {
    NSArray<AVCaptureDevice *> *all = db_all_external_devices();
    NSString *want = db_norm_udid(udid);
    if (want.length > 0) {
        for (AVCaptureDevice *dev in all) {
            if (([dev hasMediaType:AVMediaTypeMuxed] || [dev hasMediaType:AVMediaTypeVideo]) &&
                [db_norm_udid(dev.uniqueID) isEqualToString:want]) {
                return dev;
            }
        }
    }
    NSMutableArray<AVCaptureDevice *> *iosDevices = [NSMutableArray array];
    for (AVCaptureDevice *dev in all) {
        if (db_is_ios_capture_device(dev)) {
            [iosDevices addObject:dev];
        }
    }
    if (iosDevices.count == 0) {
        if (reasonOut) {
            NSMutableArray<NSString *> *desc = [NSMutableArray array];
            for (AVCaptureDevice *d in all) {
                [desc addObject:[NSString stringWithFormat:@"%@(%@,%@,mux=%d)",
                    d.localizedName ?: @"?",
                    d.modelID ?: @"?",
                    d.uniqueID ?: @"?",
                    [d hasMediaType:AVMediaTypeMuxed] ? 1 : 0]];
            }
            AVAuthorizationStatus auth = [AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeVideo];
            *reasonOut = [NSString stringWithFormat:
                @"No macOS CoreMediaIO iOS capture device found (cmio_allow=%d, main_rl=%d, auth=%s, raw_cmio=%u, external=%lu: [%@])",
                (int)g_cmio_allow_status,
                atomic_load(&g_main_loop_running),
                db_auth_name(auth),
                (unsigned)db_cmio_raw_device_count(),
                (unsigned long)all.count,
                [desc componentsJoinedByString:@"; "]];
        }
        return nil;
    }
    // macOS 27+ may expose an opaque UUID instead of the USB UDID.
    // Only bind unambiguously when exactly one USB iOS device and one CMIO device exist.
    if (totalUsbIos == 1 && iosDevices.count == 1) {
        return iosDevices.firstObject;
    }
    if (deviceName.length > 0) {
        AVCaptureDevice *matched = nil;
        for (AVCaptureDevice *dev in iosDevices) {
            if ([dev.localizedName isEqualToString:deviceName]) {
                if (matched != nil) {
                    matched = nil;
                    break;
                }
                matched = dev;
            }
        }
        if (matched != nil) {
            return matched;
        }
    }
    if (reasonOut) {
        *reasonOut = [NSString stringWithFormat:
            @"Ambiguous macOS CoreMediaIO iOS capture devices (%lu visible)",
            (unsigned long)iosDevices.count];
    }
    return nil;
}

int db_cmio_probe(
    const char *udid,
    const char *device_name,
    int total_usb_ios,
    char *err_buf,
    size_t err_len
) {
    @autoreleasepool {
        db_cmio_init();
        AVAuthorizationStatus auth = [AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeVideo];
        if (auth == AVAuthorizationStatusDenied || auth == AVAuthorizationStatusRestricted) {
            db_write_err(
                err_buf,
                err_len,
                "macOS Camera permission denied. Allow Camera access for DroidBridge in System Settings -> Privacy & Security -> Camera."
            );
            return 0;
        }
        NSString *u = udid ? [NSString stringWithUTF8String:udid] : @"";
        NSString *n = device_name ? [NSString stringWithUTF8String:device_name] : @"";
        NSString *reason = nil;
        AVCaptureDevice *dev = nil;
        // Pump briefly on first probe so async CMIO DAL registration can settle.
        for (int attempt = 0; attempt < 6; attempt++) {
            dev = db_find_device(u, n, total_usb_ios, &reason);
            if (dev) break;
            CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.12, false);
        }
        if (!dev) {
            db_write_err(err_buf, err_len, reason ? reason.UTF8String : "iOS capture device not found");
            return 0;
        }
        if (auth == AVAuthorizationStatusNotDetermined) {
            db_write_err(err_buf, err_len, "macOS Camera permission pending");
        }
        return 1;
    }
}

static void db_vt_output_cb(
    void *outputCallbackRefCon,
    void *sourceFrameRefCon,
    OSStatus status,
    VTEncodeInfoFlags infoFlags,
    CMSampleBufferRef sampleBuffer
);

@interface DbCmioRunner : NSObject <AVCaptureVideoDataOutputSampleBufferDelegate> {
@public
    AVCaptureSession *_session;
    AVCaptureDevice *_device;
    AVCaptureVideoDataOutput *_output;
    dispatch_queue_t _captureQueue;
    VTCompressionSessionRef _vt;
    CVPixelBufferRef _lastBuffer;
    uint32_t _srcW;
    uint32_t _srcH;
    uint32_t _encW;
    uint32_t _encH;
    uint32_t _maxSize;
    uint32_t _bitRate;
    uint32_t _maxFps;
    uint64_t _minIntervalUs;
    uint64_t _startUs;
    uint64_t _lastEncodeUs;
    uint64_t _lastPtsUs;
    char _lastCodec[32];
    atomic_int _forceKey;
    atomic_int _stopped;
    atomic_int _useSwEncoder;
    atomic_uint _sampleCount;
    atomic_uint _dropCount;
    atomic_uint _nilImgCount;
    atomic_uint _vtOutCount;
    atomic_int _vtCreateErr;
    atomic_int _vtEncodeErr;
    atomic_int _vtCbErr;
    DbCmioFrameCb _onFrame;
    DbCmioErrorCb _onError;
    void *_ctx;
    id _errObserver;
    id _discObserver;
}
- (BOOL)ensureEncoderForWidth:(uint32_t)w height:(uint32_t)h;
- (void)encodeBuffer:(CVPixelBufferRef)buf forceKey:(BOOL)forceKey nowUs:(uint64_t)nowUs;
- (void)requestKeyframe;
- (void)diagToBuf:(char *)buf len:(size_t)len;
- (void)stop;
@end

@implementation DbCmioRunner

- (void)dealloc {
    if (_vt) {
        VTCompressionSessionInvalidate(_vt);
        CFRelease(_vt);
        _vt = NULL;
    }
    if (_lastBuffer) {
        CVPixelBufferRelease(_lastBuffer);
        _lastBuffer = NULL;
    }
}

- (void)notifyError:(NSString *)msg {
    if (atomic_load(&_stopped)) return;
    if (_onError) {
        _onError(_ctx, msg ? msg.UTF8String : "CoreMediaIO capture error");
    }
}

- (BOOL)ensureEncoderForWidth:(uint32_t)w height:(uint32_t)h {
    if (_vt && _srcW == w && _srcH == h) {
        return YES;
    }
    if (_vt) {
        VTCompressionSessionInvalidate(_vt);
        CFRelease(_vt);
        _vt = NULL;
    }
    uint32_t outW = w;
    uint32_t outH = h;
    if (_maxSize > 0) {
        uint32_t longest = w > h ? w : h;
        if (longest > _maxSize) {
            double scale = (double)_maxSize / (double)longest;
            outW = (uint32_t)(w * scale);
            outH = (uint32_t)(h * scale);
        }
    }
    outW = (outW & ~1u);
    outH = (outH & ~1u);
    if (outW < 16) outW = 16;
    if (outH < 16) outH = 16;

    VTCompressionSessionRef vt = NULL;
    BOOL useSw = atomic_load(&_useSwEncoder) != 0;
    CFDictionaryRef encSpec = NULL;
    if (useSw) {
        const void *keys[] = { kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder };
        const void *vals[] = { kCFBooleanFalse };
        encSpec = CFDictionaryCreate(
            kCFAllocatorDefault,
            keys,
            vals,
            1,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks
        );
    }
    OSStatus st = VTCompressionSessionCreate(
        kCFAllocatorDefault,
        (int32_t)outW,
        (int32_t)outH,
        kCMVideoCodecType_H264,
        encSpec,
        NULL,
        kCFAllocatorDefault,
        db_vt_output_cb,
        (__bridge void *)self,
        &vt
    );
    if (encSpec) CFRelease(encSpec);
    if ((st != noErr || !vt) && !useSw) {
        atomic_store(&_useSwEncoder, 1);
        const void *keys[] = { kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder };
        const void *vals[] = { kCFBooleanFalse };
        encSpec = CFDictionaryCreate(
            kCFAllocatorDefault,
            keys,
            vals,
            1,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks
        );
        st = VTCompressionSessionCreate(
            kCFAllocatorDefault,
            (int32_t)outW,
            (int32_t)outH,
            kCMVideoCodecType_H264,
            encSpec,
            NULL,
            kCFAllocatorDefault,
            db_vt_output_cb,
            (__bridge void *)self,
            &vt
        );
        if (encSpec) CFRelease(encSpec);
    }
    atomic_store(&_vtCreateErr, (int)st);
    if (st != noErr || !vt) {
        [self notifyError:[NSString stringWithFormat:@"VTCompressionSessionCreate failed (%d)", (int)st]];
        return NO;
    }

    VTSessionSetProperty(vt, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
    VTSessionSetProperty(vt, kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse);
    VTSessionSetProperty(vt, kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_High_AutoLevel);
    VTSessionSetProperty(vt, kVTCompressionPropertyKey_H264EntropyMode, kVTH264EntropyMode_CABAC);

    int32_t bitrate = (int32_t)(_bitRate < 1000000 ? 1000000 : (_bitRate > 24000000 ? 24000000 : _bitRate));
    CFNumberRef brNum = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &bitrate);
    if (brNum) {
        VTSessionSetProperty(vt, kVTCompressionPropertyKey_AverageBitRate, brNum);
        CFRelease(brNum);
    }

    int32_t fps = (int32_t)(_maxFps < 15 ? 15 : (_maxFps > 60 ? 60 : _maxFps));
    CFNumberRef fpsNum = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &fps);
    if (fpsNum) {
        VTSessionSetProperty(vt, kVTCompressionPropertyKey_ExpectedFrameRate, fpsNum);
        CFRelease(fpsNum);
    }

    int32_t gop = fps * 2;
    CFNumberRef gopNum = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &gop);
    if (gopNum) {
        VTSessionSetProperty(vt, kVTCompressionPropertyKey_MaxKeyFrameInterval, gopNum);
        CFRelease(gopNum);
    }

    double gopSec = 2.0;
    CFNumberRef secNum = CFNumberCreate(kCFAllocatorDefault, kCFNumberFloat64Type, &gopSec);
    if (secNum) {
        VTSessionSetProperty(vt, kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, secNum);
        CFRelease(secNum);
    }

    VTCompressionSessionPrepareToEncodeFrames(vt);
    _vt = vt;
    _srcW = w;
    _srcH = h;
    _encW = outW;
    _encH = outH;
    atomic_store(&_forceKey, 1);
    return YES;
}

- (void)encodeBuffer:(CVPixelBufferRef)buf forceKey:(BOOL)forceKey nowUs:(uint64_t)nowUs {
    if (atomic_load(&_stopped) || !buf) return;
    uint32_t w = (uint32_t)CVPixelBufferGetWidth(buf);
    uint32_t h = (uint32_t)CVPixelBufferGetHeight(buf);
    if (w < 16 || h < 16) return;

    if (![self ensureEncoderForWidth:w height:h]) return;

    BOOL needKey = forceKey || (atomic_exchange(&_forceKey, 0) != 0);
    if (!needKey && _lastEncodeUs > 0 && _minIntervalUs > 0) {
        if (nowUs > _lastEncodeUs && (nowUs - _lastEncodeUs) < _minIntervalUs) {
            return;
        }
    }

    uint64_t ptsUs = nowUs > _startUs ? (nowUs - _startUs) : 0;
    if (ptsUs <= _lastPtsUs) {
        ptsUs = _lastPtsUs + 1;
    }
    _lastPtsUs = ptsUs;
    _lastEncodeUs = nowUs;

    CFDictionaryRef props = NULL;
    if (needKey) {
        const void *keys[] = { kVTEncodeFrameOptionKey_ForceKeyFrame };
        const void *vals[] = { kCFBooleanTrue };
        props = CFDictionaryCreate(
            kCFAllocatorDefault,
            keys,
            vals,
            1,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks
        );
    }

    CMTime pts = CMTimeMake((int64_t)ptsUs, 1000000);
    OSStatus st = VTCompressionSessionEncodeFrame(_vt, buf, pts, kCMTimeInvalid, props, NULL, NULL);
    if (props) CFRelease(props);
    if (st != noErr) {
        atomic_store(&_vtEncodeErr, (int)st);
        // Fall back to software H.264 encoder on hardware encode failure (e.g. headless Mac).
        atomic_store(&_useSwEncoder, 1);
        if (_vt) {
            VTCompressionSessionInvalidate(_vt);
            CFRelease(_vt);
            _vt = NULL;
        }
        atomic_store(&_forceKey, 1);
    }
}

- (void)captureOutput:(AVCaptureOutput *)output
didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer
       fromConnection:(AVCaptureConnection *)connection {
    (void)output;
    (void)connection;
    if (atomic_load(&_stopped)) return;
    atomic_fetch_add(&_sampleCount, 1);
    CVImageBufferRef img = CMSampleBufferGetImageBuffer(sampleBuffer);
    if (!img) {
        atomic_fetch_add(&_nilImgCount, 1);
        return;
    }
    CVPixelBufferRetain(img);
    if (_lastBuffer) {
        CVPixelBufferRelease(_lastBuffer);
    }
    _lastBuffer = img;
    [self encodeBuffer:img forceKey:NO nowUs:db_now_us()];
}

- (void)captureOutput:(AVCaptureOutput *)output
  didDropSampleBuffer:(CMSampleBufferRef)sampleBuffer
       fromConnection:(AVCaptureConnection *)connection {
    (void)output;
    (void)sampleBuffer;
    (void)connection;
    atomic_fetch_add(&_dropCount, 1);
}

- (void)diagToBuf:(char *)buf len:(size_t)len {
    if (!buf || len == 0) return;
    AVCaptureConnection *conn = _output ? [_output connectionWithMediaType:AVMediaTypeVideo] : nil;
    snprintf(
        buf,
        len,
        "main_rl=%d, running=%d, connected=%d, conn_active=%d, conn_enabled=%d, samples=%u, drops=%u, nil_img=%u, vt_out=%u, vt_create=%d, vt_enc=%d, vt_cb=%d, sw=%d",
        atomic_load(&g_main_loop_running),
        (_session && _session.isRunning) ? 1 : 0,
        (_device && _device.isConnected) ? 1 : 0,
        (conn && conn.isActive) ? 1 : 0,
        (conn && conn.isEnabled) ? 1 : 0,
        atomic_load(&_sampleCount),
        atomic_load(&_dropCount),
        atomic_load(&_nilImgCount),
        atomic_load(&_vtOutCount),
        atomic_load(&_vtCreateErr),
        atomic_load(&_vtEncodeErr),
        atomic_load(&_vtCbErr),
        atomic_load(&_useSwEncoder)
    );
}

- (void)requestKeyframe {
    if (atomic_load(&_stopped)) return;
    atomic_store(&_forceKey, 1);
    dispatch_async(_captureQueue, ^{
        if (atomic_load(&self->_stopped)) return;
        uint64_t nowUs = db_now_us();
        if (self->_lastBuffer && nowUs > self->_lastEncodeUs + 80000ULL) {
            [self encodeBuffer:self->_lastBuffer forceKey:YES nowUs:nowUs];
        }
    });
}

- (void)stop {
    if (atomic_exchange(&_stopped, 1) != 0) return;
    NSNotificationCenter *nc = [NSNotificationCenter defaultCenter];
    if (_errObserver) {
        [nc removeObserver:_errObserver];
        _errObserver = nil;
    }
    if (_discObserver) {
        [nc removeObserver:_discObserver];
        _discObserver = nil;
    }
    if (_output) {
        [_output setSampleBufferDelegate:nil queue:nil];
    }
    if (_session && _session.isRunning) {
        [_session stopRunning];
    }
    if (_captureQueue) {
        dispatch_sync(_captureQueue, ^{
            if (self->_vt) {
                VTCompressionSessionInvalidate(self->_vt);
                CFRelease(self->_vt);
                self->_vt = NULL;
            }
            if (self->_lastBuffer) {
                CVPixelBufferRelease(self->_lastBuffer);
                self->_lastBuffer = NULL;
            }
        });
    }
    _session = nil;
    _output = nil;
    _device = nil;
}

@end

static void db_vt_output_cb(
    void *outputCallbackRefCon,
    void *sourceFrameRefCon,
    OSStatus status,
    VTEncodeInfoFlags infoFlags,
    CMSampleBufferRef sampleBuffer
) {
    (void)sourceFrameRefCon;
    (void)infoFlags;
    DbCmioRunner *runner = (__bridge DbCmioRunner *)outputCallbackRefCon;
    if (status != noErr) {
        if (runner) {
            atomic_store(&runner->_vtCbErr, (int)status);
            atomic_store(&runner->_useSwEncoder, 1);
        }
        return;
    }
    if (!sampleBuffer || !CMSampleBufferDataIsReady(sampleBuffer)) return;
    if (!runner || atomic_load(&runner->_stopped)) return;

    BOOL isKey = YES;
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, false);
    if (attachments && CFArrayGetCount(attachments) > 0) {
        CFDictionaryRef att = (CFDictionaryRef)CFArrayGetValueAtIndex(attachments, 0);
        if (att && CFDictionaryContainsKey(att, kCMSampleAttachmentKey_NotSync)) {
            CFBooleanRef notSync = (CFBooleanRef)CFDictionaryGetValue(att, kCMSampleAttachmentKey_NotSync);
            if (notSync == kCFBooleanTrue) {
                isKey = NO;
            }
        }
    }

    static const uint8_t startCode[4] = { 0x00, 0x00, 0x00, 0x01 };
    CMFormatDescriptionRef fmt = CMSampleBufferGetFormatDescription(sampleBuffer);
    int nalHeaderLen = 4;
    NSMutableData *annexb = [NSMutableData dataWithCapacity:65536];

    if (fmt) {
        size_t psCount = 0;
        CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fmt, 0, NULL, NULL, &psCount, &nalHeaderLen);
        if (nalHeaderLen != 1 && nalHeaderLen != 2 && nalHeaderLen != 4) {
            nalHeaderLen = 4;
        }
        if (isKey) {
            for (size_t i = 0; i < psCount; i++) {
                const uint8_t *psPtr = NULL;
                size_t psLen = 0;
                if (CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fmt, i, &psPtr, &psLen, NULL, NULL) == noErr &&
                    psPtr && psLen > 0) {
                    [annexb appendBytes:startCode length:4];
                    [annexb appendBytes:psPtr length:psLen];
                    if ((psPtr[0] & 0x1F) == 7 && psLen >= 4) {
                        snprintf(
                            runner->_lastCodec,
                            sizeof(runner->_lastCodec),
                            "avc1.%02x%02x%02x",
                            psPtr[1],
                            psPtr[2],
                            psPtr[3]
                        );
                    }
                }
            }
        }
    }

    CMBlockBufferRef block = CMSampleBufferGetDataBuffer(sampleBuffer);
    if (!block) return;
    size_t totalLen = CMBlockBufferGetDataLength(block);
    if (totalLen == 0) return;

    char *contiguous = NULL;
    size_t lengthAtOffset = 0;
    NSMutableData *copied = nil;
    const uint8_t *src = NULL;
    if (CMBlockBufferGetDataPointer(block, 0, &lengthAtOffset, NULL, &contiguous) == kCMBlockBufferNoErr &&
        lengthAtOffset >= totalLen && contiguous != NULL) {
        src = (const uint8_t *)contiguous;
    } else {
        copied = [NSMutableData dataWithLength:totalLen];
        if (CMBlockBufferCopyDataBytes(block, 0, totalLen, copied.mutableBytes) != kCMBlockBufferNoErr) {
            return;
        }
        src = (const uint8_t *)copied.bytes;
    }

    size_t pos = 0;
    while (pos + (size_t)nalHeaderLen <= totalLen) {
        uint32_t naluLen = 0;
        for (int b = 0; b < nalHeaderLen; b++) {
            naluLen = (naluLen << 8) | src[pos + (size_t)b];
        }
        pos += (size_t)nalHeaderLen;
        if (naluLen == 0 || pos + naluLen > totalLen) break;
        [annexb appendBytes:startCode length:4];
        [annexb appendBytes:src + pos length:naluLen];
        pos += naluLen;
    }

    if (annexb.length == 0) return;
    CMTime pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer);
    CMTime ptsUsTime = CMTimeConvertScale(pts, 1000000, kCMTimeRoundingMethod_Default);
    uint64_t ptsUs = ptsUsTime.value > 0 ? (uint64_t)ptsUsTime.value : 0;
    const char *codec = runner->_lastCodec[0] ? runner->_lastCodec : "avc1.64002a";
    atomic_fetch_add(&runner->_vtOutCount, 1);
    if (runner->_onFrame) {
        runner->_onFrame(
            runner->_ctx,
            (const uint8_t *)annexb.bytes,
            annexb.length,
            ptsUs,
            isKey ? 1 : 0,
            runner->_encW,
            runner->_encH,
            codec
        );
    }
}

void *db_cmio_start(
    const char *udid,
    const char *device_name,
    int total_usb_ios,
    uint32_t max_size,
    uint32_t bit_rate,
    uint32_t max_fps,
    DbCmioFrameCb on_frame,
    DbCmioErrorCb on_error,
    void *ctx,
    char *err_buf,
    size_t err_len
) {
    @autoreleasepool {
        db_cmio_init();

        AVAuthorizationStatus auth = [AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeVideo];
        if (auth == AVAuthorizationStatusNotDetermined) {
            dispatch_semaphore_t sem = dispatch_semaphore_create(0);
            __block BOOL granted = NO;
            [AVCaptureDevice requestAccessForMediaType:AVMediaTypeVideo completionHandler:^(BOOL ok) {
                granted = ok;
                dispatch_semaphore_signal(sem);
            }];
            long waited = dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC));
            if (waited != 0 || !granted) {
                db_write_err(
                    err_buf,
                    err_len,
                    "macOS Camera permission required for high-FPS iOS USB capture. Grant Camera access in System Settings -> Privacy & Security -> Camera."
                );
                return NULL;
            }
        } else if (auth != AVAuthorizationStatusAuthorized) {
            db_write_err(
                err_buf,
                err_len,
                "macOS Camera permission denied. Allow Camera access for DroidBridge in System Settings -> Privacy & Security -> Camera."
            );
            return NULL;
        }

        NSString *u = udid ? [NSString stringWithUTF8String:udid] : @"";
        NSString *n = device_name ? [NSString stringWithUTF8String:device_name] : @"";
        NSString *reason = nil;
        AVCaptureDevice *device = nil;
        // CoreMediaIO populates iOS devices asynchronously right after enabling the property.
        for (int attempt = 0; attempt < 15; attempt++) {
            device = db_find_device(u, n, total_usb_ios, &reason);
            if (device) break;
            CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.15, false);
        }
        if (!device) {
            db_write_err(err_buf, err_len, reason ? reason.UTF8String : "iOS capture device not found");
            return NULL;
        }

        NSError *inputErr = nil;
        AVCaptureDeviceInput *input = [AVCaptureDeviceInput deviceInputWithDevice:device error:&inputErr];
        if (!input) {
            db_write_err(
                err_buf,
                err_len,
                inputErr ? inputErr.localizedDescription.UTF8String : "Failed to open iOS capture input"
            );
            return NULL;
        }

        AVCaptureSession *session = [[AVCaptureSession alloc] init];
        [session beginConfiguration];
        if (![session canAddInput:input]) {
            [session commitConfiguration];
            db_write_err(err_buf, err_len, "AVCaptureSession cannot add iOS input");
            return NULL;
        }
        [session addInput:input];

        AVCaptureVideoDataOutput *output = [[AVCaptureVideoDataOutput alloc] init];
        output.videoSettings = @{
            (NSString *)kCVPixelBufferPixelFormatTypeKey: @(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange)
        };
        output.alwaysDiscardsLateVideoFrames = YES;
        if (![session canAddOutput:output]) {
            [session commitConfiguration];
            db_write_err(err_buf, err_len, "AVCaptureSession cannot add video output");
            return NULL;
        }
        [session addOutput:output];
        AVCaptureConnection *conn = [output connectionWithMediaType:AVMediaTypeVideo];
        if (conn) {
            conn.enabled = YES;
        }
        [session commitConfiguration];

        DbCmioRunner *runner = [[DbCmioRunner alloc] init];
        runner->_session = session;
        runner->_device = device;
        runner->_output = output;
        runner->_captureQueue = dispatch_queue_create("droidbridge.ios.cmio", DISPATCH_QUEUE_SERIAL);
        runner->_maxSize = max_size;
        runner->_bitRate = bit_rate > 0 ? bit_rate : 8000000;
        uint32_t fps = max_fps > 0 ? (max_fps > 60 ? 60 : max_fps) : 60;
        runner->_maxFps = fps;
        runner->_minIntervalUs = fps >= 60 ? 0 : (1000000ULL / fps) * 9 / 10;
        runner->_startUs = db_now_us();
        atomic_init(&runner->_forceKey, 1);
        atomic_init(&runner->_stopped, 0);
        atomic_init(&runner->_useSwEncoder, 0);
        atomic_init(&runner->_sampleCount, 0);
        atomic_init(&runner->_dropCount, 0);
        atomic_init(&runner->_nilImgCount, 0);
        atomic_init(&runner->_vtOutCount, 0);
        atomic_init(&runner->_vtCreateErr, 0);
        atomic_init(&runner->_vtEncodeErr, 0);
        atomic_init(&runner->_vtCbErr, 0);
        runner->_onFrame = on_frame;
        runner->_onError = on_error;
        runner->_ctx = ctx;

        __weak DbCmioRunner *weakRunner = runner;
        NSNotificationCenter *nc = [NSNotificationCenter defaultCenter];
        runner->_errObserver = [nc addObserverForName:AVCaptureSessionRuntimeErrorNotification
                                               object:session
                                                queue:nil
                                           usingBlock:^(NSNotification *note) {
            DbCmioRunner *r = weakRunner;
            if (!r) return;
            NSError *e = note.userInfo[AVCaptureSessionErrorKey];
            [r notifyError:e ? e.localizedDescription : @"AVCaptureSession runtime error"];
        }];
        runner->_discObserver = [nc addObserverForName:AVCaptureDeviceWasDisconnectedNotification
                                                object:device
                                                 queue:nil
                                            usingBlock:^(NSNotification *note) {
            (void)note;
            DbCmioRunner *r = weakRunner;
            if (!r) return;
            [r notifyError:@"iOS USB capture device disconnected"];
        }];

        [output setSampleBufferDelegate:runner queue:runner->_captureQueue];
        [session startRunning];
        return (void *)CFBridgingRetain(runner);
    }
}

void db_cmio_request_keyframe(void *handle) {
    if (!handle) return;
    @autoreleasepool {
        DbCmioRunner *runner = (__bridge DbCmioRunner *)handle;
        [runner requestKeyframe];
    }
}

void db_cmio_diag(void *handle, char *buf, size_t len) {
    if (!buf || len == 0) return;
    buf[0] = '\0';
    if (!handle) return;
    @autoreleasepool {
        DbCmioRunner *runner = (__bridge DbCmioRunner *)handle;
        [runner diagToBuf:buf len:len];
    }
}

void db_cmio_stop(void *handle) {
    if (!handle) return;
    @autoreleasepool {
        DbCmioRunner *runner = (DbCmioRunner *)CFBridgingRelease(handle);
        [runner stop];
    }
}
