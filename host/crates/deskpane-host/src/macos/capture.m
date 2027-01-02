// ScreenCaptureKit and VideoToolbox for the DeskPane Host.
// Preflight only: this file never requests screen-recording or accessibility
// permission, and it never logs window titles or frame bytes.

#import <Foundation/Foundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <VideoToolbox/VideoToolbox.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <AudioToolbox/AudioToolbox.h>
#import <mach/mach_time.h>
#include <stdatomic.h>
#include <unistd.h>

// A grant belongs to our app, but the foreground console can change while
// that grant remains valid. Fail closed if the login session is unavailable.
static BOOL dp_own_console(void) {
    NSDictionary *session = CFBridgingRelease(CGSessionCopyCurrentDictionary());
    NSNumber *uid = session[(__bridge NSString *)kCGSessionUserIDKey];
    return uid != nil && uid.unsignedIntValue == getuid() &&
        [session[(__bridge NSString *)kCGSessionOnConsoleKey] boolValue] &&
        [session[(__bridge NSString *)kCGSessionLoginDoneKey] boolValue] &&
        ![session[@"CGSSessionScreenIsLocked"] boolValue];
}

static const int kDpFailed = 2;
static const int kDpPermission = 3;
static const int kDpPictureLost = 4;
static const int kDpAudioReady = 5;
static const int kDpAudioFailed = 6;
static const int kDpFpsConfirmed = 7;
static const uint64_t kDpAudioStartTimeoutNs = 5ull * NSEC_PER_SEC;
static const uint32_t kDpAudioMaxConfigRetries = 3;

typedef enum {
    kDpAudioRetryIgnore = 0,
    kDpAudioRetryNow = 1,
    kDpAudioRetryFail = 2,
} DpAudioRetryDecision;

typedef struct {
    int requested;
    int exclusion;
    int stream;
    int output;
    int capture_audio;
    int add_output;
    int update_config;
    int announce_ready;
} DpAudioPlan;

static void dp_plan_audio(DpAudioPlan *plan) {
    int enable = plan->requested && plan->exclusion;
    plan->capture_audio = enable;
    plan->add_output = enable && plan->stream && !plan->output;
    plan->update_config = plan->stream;
    plan->announce_ready = enable && plan->stream && (plan->output || plan->add_output);
}

static int dp_status_retires_picture(SCFrameStatus status) {
    return status == SCFrameStatusBlank || status == SCFrameStatusSuspended || status == SCFrameStatusStopped;
}

// Presentation timestamps live on a fixed 90 kHz clock and advance by
// accumulation, never by dividing a frame count by the current rate.
// Dividing by a rate that just rose would move time backwards.
static int64_t dp_pts_step(int32_t rate) {
    if (rate <= 0) {
        return 1500;
    }
    int64_t step = (90000 + rate / 2) / rate;
    return step > 0 ? step : 1;
}

// Audio is delivered only from a live, authorized capture that still
// wants sound. A revoked or stopped capture drops late samples at once,
// without waiting for the next screen frame.
static int dp_audio_accepted(int stopped, int revoked, int capture_audio, void *ctx) {
    return !stopped && !revoked && capture_audio && ctx != NULL;
}

typedef struct {
    uint32_t id;
    int32_t x;
    int32_t y;
    uint32_t width_pt;
    uint32_t height_pt;
    uint32_t width_px;
    uint32_t height_px;
    uint8_t primary;
} DpDisplay;

typedef struct {
    uint32_t display_id;
    uint32_t width;
    uint32_t height;
    uint32_t fps;
    uint8_t shows_cursor;
    uint8_t capture_audio;
    uint8_t bt709;
    uint64_t audio_generation;
} DpCaptureRequest;

typedef void (*DpVideoFn)(void *, const uint8_t *, size_t, uint8_t, uint8_t, uint32_t, uint32_t, uint64_t);
typedef void (*DpAudioFn)(void *, const float *, uint32_t, uint32_t, uint32_t, uint64_t);
typedef void (*DpEventFn)(void *, int32_t, const char *, uint64_t generation);

typedef struct {
    void *ctx;
    DpVideoFn on_video;
    DpAudioFn on_audio;
    DpEventFn on_event;
} DpCallbacks;

static uint64_t dp_now_us(void) {
    static mach_timebase_info_data_t info;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        mach_timebase_info(&info);
    });
    return mach_absolute_time() * info.numer / info.denom / 1000ull;
}

static uint32_t dp_even(uint32_t value) {
    uint32_t even = value < 2 ? 2 : value;
    return even & ~1u;
}

#pragma mark - Annex-B

static void dp_append_start(NSMutableData *out, const uint8_t *nal, size_t len) {
    static const uint8_t code[4] = {0, 0, 0, 1};
    if (nal == NULL || len == 0) {
        return;
    }
    [out appendBytes:code length:4];
    [out appendBytes:nal length:len];
}

static BOOL dp_sample_to_annex(CMSampleBufferRef sample, NSMutableData *out, BOOL *is_idr) {
    CMFormatDescriptionRef format = CMSampleBufferGetFormatDescription(sample);
    size_t sps_len = 0, pps_len = 0, count = 0;
    int length_size = 4;
    const uint8_t *sps = NULL, *pps = NULL;
    if (format == NULL ||
        CMVideoFormatDescriptionGetH264ParameterSetAtIndex(format, 0, &sps, &sps_len, &count, &length_size) != noErr ||
        CMVideoFormatDescriptionGetH264ParameterSetAtIndex(format, 1, &pps, &pps_len, &count, &length_size) != noErr ||
        length_size <= 0 || length_size > 4) {
        return NO;
    }
    CMBlockBufferRef block = CMSampleBufferGetDataBuffer(sample);
    if (block == NULL) {
        return NO;
    }
    size_t total = CMBlockBufferGetDataLength(block);
    if (total == 0) {
        return NO;
    }
    NSMutableData *owned = [NSMutableData dataWithLength:total];
    if (owned == nil || CMBlockBufferCopyDataBytes(block, 0, total, owned.mutableBytes) != noErr) {
        return NO;
    }
    const uint8_t *bytes = owned.bytes;
    BOOL idr = NO;
    NSMutableData *body = [NSMutableData data];
    size_t offset = 0;
    while (offset + (size_t)length_size <= total) {
        uint32_t nal_len = 0;
        for (size_t i = 0; i < (size_t)length_size; i++) {
            nal_len = (nal_len << 8) | bytes[offset + i];
        }
        offset += (size_t)length_size;
        if (nal_len == 0 || offset + nal_len > total) {
            return NO;
        }
        const uint8_t *nal = bytes + offset;
        uint8_t kind = nal[0] & 0x1f;
        if (kind == 5) {
            idr = YES;
        }
        if (kind != 7 && kind != 8) {
            dp_append_start(body, nal, nal_len);
        }
        offset += nal_len;
    }
    if (offset != total || body.length == 0) {
        return NO;
    }
    if (idr) {
        dp_append_start(out, sps, sps_len);
        dp_append_start(out, pps, pps_len);
    }
    [out appendData:body];
    if (is_idr != NULL) {
        *is_idr = idr;
    }
    return YES;
}

#pragma mark - Encoder

static void dp_set_colors(VTCompressionSessionRef session, BOOL bt709) {
    CFStringRef primaries = bt709 ? kCVImageBufferColorPrimaries_ITU_R_709_2 : kCVImageBufferColorPrimaries_SMPTE_C;
    CFStringRef matrix = bt709 ? kCVImageBufferYCbCrMatrix_ITU_R_709_2 : kCVImageBufferYCbCrMatrix_ITU_R_601_4;
    VTSessionSetProperty(session, kVTCompressionPropertyKey_ColorPrimaries, primaries);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_TransferFunction, kCVImageBufferTransferFunction_ITU_R_709_2);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_YCbCrMatrix, matrix);
}

static BOOL dp_configure_encoder(VTCompressionSessionRef session, int32_t fps) {
    int32_t interval = fps > 0 ? fps * 10 : 600;
    int32_t zero = 0;
    int32_t rate = fps > 0 ? fps : 60;
    CFNumberRef interval_n = CFNumberCreate(NULL, kCFNumberSInt32Type, &interval);
    CFNumberRef zero_n = CFNumberCreate(NULL, kCFNumberSInt32Type, &zero);
    CFNumberRef rate_n = CFNumberCreate(NULL, kCFNumberSInt32Type, &rate);
    OSStatus reorder = VTSessionSetProperty(session, kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_High_AutoLevel);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_H264EntropyMode, kVTH264EntropyMode_CABAC);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_MaxKeyFrameInterval, interval_n);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_MaxFrameDelayCount, zero_n);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_ExpectedFrameRate, rate_n);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality, kCFBooleanTrue);
    CFRelease(interval_n);
    CFRelease(zero_n);
    CFRelease(rate_n);
    return reorder == noErr;
}

static void dp_set_bitrate(VTCompressionSessionRef session, int32_t width, int32_t height) {
    int32_t bps = ((int64_t)width * height >= 2560 * 1440) ? 20000000 : 12000000;
    CFNumberRef n = CFNumberCreate(NULL, kCFNumberSInt32Type, &bps);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_AverageBitRate, n);
    CFRelease(n);
}

@interface DpEncodeWait : NSObject
@property(nonatomic, strong) NSMutableData *data;
@property(nonatomic) BOOL idr;
@property(nonatomic) OSStatus status;
@property(nonatomic) dispatch_semaphore_t sem;
@end

@implementation DpEncodeWait
@end

static void dp_vt_callback(void *output_refcon, void *source_frame, OSStatus status, VTEncodeInfoFlags flags, CMSampleBufferRef sample) {
    (void)output_refcon;
    (void)flags;
    if (source_frame == NULL) {
        return;
    }
    DpEncodeWait *wait = (__bridge DpEncodeWait *)source_frame;
    wait.status = status;
    if (status == noErr && sample != NULL) {
        BOOL idr = NO;
        if (dp_sample_to_annex(sample, wait.data, &idr)) {
            wait.idr = idr;
        } else {
            wait.status = -1;
        }
    }
    dispatch_semaphore_signal(wait.sem);
    CFRelease(source_frame);
}

static VTCompressionSessionRef dp_open_encoder(int32_t width, int32_t height, int32_t fps, BOOL bt709) {
    NSDictionary *attempts[3];
    attempts[0] = @{
        (id)kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder : @YES,
        (id)kVTVideoEncoderSpecification_EnableLowLatencyRateControl : @YES,
    };
    attempts[1] = @{
        (id)kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder : @YES,
    };
    attempts[2] = @{
        (id)kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder : @NO,
    };
    NSDictionary *buffer = @{
        (id)kCVPixelBufferPixelFormatTypeKey : @(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange),
        (id)kCVPixelBufferIOSurfacePropertiesKey : @{},
    };
    for (int i = 0; i < 3; i++) {
        VTCompressionSessionRef session = NULL;
        OSStatus status = VTCompressionSessionCreate(NULL, width, height, kCMVideoCodecType_H264,
            (__bridge CFDictionaryRef)attempts[i], (__bridge CFDictionaryRef)buffer, NULL,
            dp_vt_callback, NULL, &session);
        if (status != noErr || session == NULL) {
            if (session != NULL) {
                VTCompressionSessionInvalidate(session);
                CFRelease(session);
            }
            continue;
        }
        if (!dp_configure_encoder(session, fps)) {
            VTCompressionSessionInvalidate(session);
            CFRelease(session);
            continue;
        }
        dp_set_colors(session, bt709);
        dp_set_bitrate(session, width, height);
        if (VTCompressionSessionPrepareToEncodeFrames(session) != noErr) {
            VTCompressionSessionInvalidate(session);
            CFRelease(session);
            continue;
        }
        return session;
    }
    return NULL;
}

static NSData *dp_encode_frame(VTCompressionSessionRef session, CVPixelBufferRef buffer, CMTime pts, BOOL force_idr, BOOL *is_idr) {
    if (session == NULL || buffer == NULL) {
        return nil;
    }
    DpEncodeWait *wait = [DpEncodeWait new];
    wait.data = [NSMutableData data];
    wait.sem = dispatch_semaphore_create(0);
    wait.status = -1;
    NSDictionary *options = force_idr ? @{(id)kVTEncodeFrameOptionKey_ForceKeyFrame : @YES} : nil;
    CFRetain((__bridge CFTypeRef)wait);
    VTEncodeInfoFlags info = 0;
    OSStatus status = VTCompressionSessionEncodeFrame(session, buffer, pts, kCMTimeInvalid,
        (__bridge CFDictionaryRef)options, (__bridge void *)wait, &info);
    if (status != noErr) {
        CFRelease((__bridge CFTypeRef)wait);
        return nil;
    }
    if (VTCompressionSessionCompleteFrames(session, kCMTimeInvalid) != noErr) {
        return nil;
    }
    long wait_result = dispatch_semaphore_wait(wait.sem, dispatch_time(DISPATCH_TIME_NOW, (int64_t)NSEC_PER_SEC));
    if (wait_result != 0 || wait.status != noErr || wait.data.length == 0) {
        return nil;
    }
    if (is_idr != NULL) {
        *is_idr = wait.idr;
    }
    return wait.data;
}

static CVPixelBufferRef dp_solid_nv12(int32_t width, int32_t height, uint8_t y_value, BOOL bt709) {
    NSDictionary *attrs = @{
        (id)kCVPixelBufferIOSurfacePropertiesKey : @{},
        (id)kCVPixelBufferPixelFormatTypeKey : @(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange),
    };
    CVPixelBufferRef buffer = NULL;
    CVReturn created = CVPixelBufferCreate(NULL, width, height, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
        (__bridge CFDictionaryRef)attrs, &buffer);
    if (created != kCVReturnSuccess || buffer == NULL) {
        return NULL;
    }
    CFStringRef primaries = bt709 ? kCVImageBufferColorPrimaries_ITU_R_709_2 : kCVImageBufferColorPrimaries_SMPTE_C;
    CFStringRef matrix = bt709 ? kCVImageBufferYCbCrMatrix_ITU_R_709_2 : kCVImageBufferYCbCrMatrix_ITU_R_601_4;
    CVBufferSetAttachment(buffer, kCVImageBufferColorPrimariesKey, primaries, kCVAttachmentMode_ShouldPropagate);
    CVBufferSetAttachment(buffer, kCVImageBufferTransferFunctionKey, kCVImageBufferTransferFunction_ITU_R_709_2, kCVAttachmentMode_ShouldPropagate);
    CVBufferSetAttachment(buffer, kCVImageBufferYCbCrMatrixKey, matrix, kCVAttachmentMode_ShouldPropagate);
    CVPixelBufferLockBaseAddress(buffer, 0);
    uint8_t *y = CVPixelBufferGetBaseAddressOfPlane(buffer, 0);
    size_t y_stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, 0);
    for (int32_t row = 0; row < height; row++) {
        memset(y + row * y_stride, y_value, (size_t)width);
    }
    uint8_t *uv = CVPixelBufferGetBaseAddressOfPlane(buffer, 1);
    size_t uv_stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, 1);
    for (int32_t row = 0; row < height / 2; row++) {
        for (int32_t col = 0; col < width / 2; col++) {
            uv[row * uv_stride + col * 2] = 128;
            uv[row * uv_stride + col * 2 + 1] = 128;
        }
    }
    CVPixelBufferUnlockBaseAddress(buffer, 0);
    return buffer;
}

#pragma mark - Decode one synthetic frame

static BOOL dp_collect_nals(const uint8_t *bytes, size_t len, NSMutableData **sps, NSMutableData **pps, NSMutableData *avcc) {
    size_t i = 0;
    while (i + 3 < len) {
        size_t start = len;
        size_t code = 0;
        for (size_t j = i; j + 3 < len; j++) {
            if (bytes[j] == 0 && bytes[j + 1] == 0 && bytes[j + 2] == 1) {
                start = j;
                code = 3;
                break;
            }
            if (j + 4 < len && bytes[j] == 0 && bytes[j + 1] == 0 && bytes[j + 2] == 0 && bytes[j + 3] == 1) {
                start = j;
                code = 4;
                break;
            }
        }
        if (start == len) {
            break;
        }
        size_t nal = start + code;
        size_t next = len;
        for (size_t j = nal; j + 3 < len; j++) {
            if (bytes[j] == 0 && bytes[j + 1] == 0 && (bytes[j + 2] == 1 || (j + 4 < len && bytes[j + 2] == 0 && bytes[j + 3] == 1))) {
                next = j;
                break;
            }
        }
        if (nal >= next) {
            i = next;
            continue;
        }
        const uint8_t *data = bytes + nal;
        size_t nal_len = next - nal;
        uint8_t kind = data[0] & 0x1f;
        if (kind == 7) {
            *sps = [NSMutableData dataWithBytes:data length:nal_len];
        } else if (kind == 8) {
            *pps = [NSMutableData dataWithBytes:data length:nal_len];
        } else if (kind == 1 || kind == 5) {
            uint32_t be = CFSwapInt32HostToBig((uint32_t)nal_len);
            [avcc appendBytes:&be length:4];
            [avcc appendBytes:data length:nal_len];
        }
        i = next;
    }
    return *sps != nil && *pps != nil && avcc.length > 0;
}

static void dp_decode_callback(void *refcon, void *source, OSStatus status, VTDecodeInfoFlags flags, CVImageBufferRef image, CMTime pts, CMTime duration) {
    (void)source;
    (void)flags;
    (void)pts;
    (void)duration;
    DpEncodeWait *wait = (__bridge DpEncodeWait *)refcon;
    wait.status = status;
    if (status == noErr && image != NULL && CVPixelBufferLockBaseAddress(image, kCVPixelBufferLock_ReadOnly) == kCVReturnSuccess) {
        uint8_t *y = CVPixelBufferGetBaseAddressOfPlane(image, 0);
        size_t stride = CVPixelBufferGetBytesPerRowOfPlane(image, 0);
        size_t width = CVPixelBufferGetWidth(image);
        size_t height = CVPixelBufferGetHeight(image);
        uint64_t sum = 0;
        uint64_t count = 0;
        if (y != NULL && width > 0 && height > 0) {
            for (size_t row = 0; row < height; row++) {
                for (size_t col = 0; col < width; col++) {
                    sum += y[row * stride + col];
                    count++;
                }
            }
        }
        if (count > 0) {
            uint8_t average = (uint8_t)(sum / count);
            [wait.data appendBytes:&average length:1];
            uint32_t w = (uint32_t)width;
            uint32_t h = (uint32_t)height;
            [wait.data appendBytes:&w length:4];
            [wait.data appendBytes:&h length:4];
        }
        CVPixelBufferUnlockBaseAddress(image, kCVPixelBufferLock_ReadOnly);
    }
    dispatch_semaphore_signal(wait.sem);
    CFRelease(refcon);
}

#pragma mark - Capture

int dp_audio_exclusion_available(void);

@interface DpCapture : NSObject <SCStreamOutput, SCStreamDelegate> {
@public
    dispatch_queue_t queue;
    SCStream *stream;
    VTCompressionSessionRef encoder;
    CVPixelBufferRef lastFrame;
    DpCallbacks callbacks;
    atomic_int stopped;
    atomic_int forceIdr;
    atomic_int revoked;
    atomic_uint fps;
    uint32_t width;
    uint32_t height;
    uint32_t displayId;
    uint8_t showsCursor;
    uint8_t captureAudio;
    uint8_t audioOutput;
    uint8_t bt709;
    uint64_t audioGeneration;
    atomic_uint desiredFps;
    uint32_t confirmedFps;
    uint64_t configGeneration;
    uint64_t appliedGeneration;
    BOOL started;
    BOOL audioConfigured;
    BOOL audioReadyAnnounced;
    BOOL audioSettled;
    uint64_t audioStartTimeoutNs;
    uint32_t audioMaxConfigRetries;
    uint64_t audioStartDeadlineUs;
    uint32_t audioConfigRetries;
    dispatch_source_t audioStartTimer;
    void (^configSubmitHook)(uint64_t configGen, uint32_t fps, uint64_t audioGen, BOOL ready);
    BOOL sawPicture;
    atomic_int pictureLost;
    int64_t next_pts;
}
@end

// A successful completion applies when it is newer than the last
// successfully applied update. A later submission that fails must not
// erase a rate the stream already adopted, and an older completion
// arriving after a newer success must not regress it.
static BOOL dp_fps_apply_valid(uint64_t generation, uint64_t applied, BOOL live, BOOL succeeded) {
    return live && succeeded && generation > applied;
}

static BOOL dp_audio_ready_now(BOOL started, BOOL configured, BOOL capture_audio, BOOL announced, BOOL settled, BOOL generation_matches, BOOL live) {
    return live && started && configured && capture_audio && !announced && !settled && generation_matches;
}

// Superseded audio configuration failures may retry only within the
// registration's original deadline and retry budget. Continuous FPS
// updates never extend that deadline or reset the budget.
static DpAudioRetryDecision dp_audio_retry_decision(
    BOOL ready,
    BOOL live,
    BOOL capture_audio,
    BOOL settled,
    BOOL generation_matches,
    BOOL is_latest_config,
    uint64_t now_us,
    uint64_t deadline_us,
    uint32_t retries_used,
    uint32_t max_retries
) {
    if (!ready || !live || !capture_audio || settled || !generation_matches) {
        return kDpAudioRetryIgnore;
    }
    if (is_latest_config) {
        return kDpAudioRetryFail;
    }
    if (deadline_us == 0 || now_us >= deadline_us || retries_used >= max_retries) {
        return kDpAudioRetryFail;
    }
    return kDpAudioRetryNow;
}

@implementation DpCapture

- (void)emit:(int)code message:(const char *)message {
    [self emit:code message:message generation:0];
}

- (void)emit:(int)code message:(const char *)message generation:(uint64_t)generation {
    DpEventFn fn = self->callbacks.on_event;
    void *ctx = self->callbacks.ctx;
    if (fn != NULL && ctx != NULL && !atomic_load(&self->stopped)) {
        fn(ctx, code, message, generation);
    }
}

- (void)emitVideo:(NSData *)annex idr:(BOOL)idr reused:(BOOL)reused width:(uint32_t)w height:(uint32_t)h {
    DpVideoFn fn = self->callbacks.on_video;
    void *ctx = self->callbacks.ctx;
    if (fn == NULL || ctx == NULL || annex.length == 0 || atomic_load(&self->stopped)) {
        return;
    }
    atomic_store(&self->pictureLost, 0);
    fn(ctx, annex.bytes, annex.length, idr ? 1 : 0, reused ? 1 : 0, w, h, dp_now_us());
}

- (void)losePicture {
    if (self->lastFrame != NULL) {
        CVPixelBufferRelease(self->lastFrame);
        self->lastFrame = NULL;
    }
    self->sawPicture = NO;
    if (!atomic_exchange(&self->pictureLost, 1)) {
        [self emit:kDpPictureLost message:"picture-lost"];
    }
}

- (uint64_t)effectiveAudioStartTimeoutNs {
    return self->audioStartTimeoutNs > 0 ? self->audioStartTimeoutNs : kDpAudioStartTimeoutNs;
}

- (uint32_t)effectiveAudioMaxConfigRetries {
    return self->audioMaxConfigRetries > 0 ? self->audioMaxConfigRetries : kDpAudioMaxConfigRetries;
}

- (void)clearAudioStartBudget {
    if (self->audioStartTimer != nil) {
        dispatch_source_cancel(self->audioStartTimer);
        self->audioStartTimer = nil;
    }
    self->audioStartDeadlineUs = 0;
    self->audioConfigRetries = 0;
}

- (void)beginAudioStartBudget:(uint64_t)generation {
    [self clearAudioStartBudget];
    if (generation == 0 || atomic_load(&self->stopped) || atomic_load(&self->revoked)) {
        return;
    }
    uint64_t timeoutNs = [self effectiveAudioStartTimeoutNs];
    uint64_t timeoutUs = timeoutNs / 1000ull;
    if (timeoutUs == 0) {
        timeoutUs = 1;
    }
    self->audioStartDeadlineUs = dp_now_us() + timeoutUs;
    self->audioConfigRetries = 0;
    if (self->queue == nil) {
        return;
    }
    dispatch_source_t timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, self->queue);
    if (timer == nil) {
        return;
    }
    uint64_t leewayNs = timeoutNs / 10ull;
    if (leewayNs > 50ull * NSEC_PER_MSEC) {
        leewayNs = 50ull * NSEC_PER_MSEC;
    }
    dispatch_source_set_timer(timer, dispatch_time(DISPATCH_TIME_NOW, (int64_t)timeoutNs), DISPATCH_TIME_FOREVER, leewayNs);
    __weak DpCapture *weakSelf = self;
    dispatch_source_set_event_handler(timer, ^{
        DpCapture *strong = weakSelf;
        if (strong == nil) {
            return;
        }
        [strong handleAudioStartTimeout:generation];
    });
    self->audioStartTimer = timer;
    dispatch_resume(timer);
}

- (void)settleAudioFailed:(uint64_t)generation message:(const char *)message {
    BOOL live = !atomic_load(&self->stopped) && !atomic_load(&self->revoked);
    if (!live || generation == 0 || generation != self->audioGeneration || self->audioSettled) {
        return;
    }
    self->audioSettled = YES;
    self->captureAudio = 0;
    self->audioConfigured = NO;
    [self clearAudioStartBudget];
    [self emit:kDpAudioFailed message:message generation:generation];
}

- (void)handleAudioStartTimeout:(uint64_t)generation {
    [self settleAudioFailed:generation message:"audio-start-timeout"];
}

- (BOOL)acceptAccess:(BOOL)authorized {
    if (atomic_load(&self->stopped) || atomic_load(&self->revoked) || self->callbacks.ctx == NULL) {
        return NO;
    }
    if (authorized) {
        return YES;
    }
    atomic_store(&self->revoked, 1);
    self->captureAudio = 0;
    self->audioSettled = YES;
    [self clearAudioStartBudget];
    [self losePicture];
    [self emit:kDpPermission message:"screen-recording-revoked"];
    [self->stream stopCaptureWithCompletionHandler:nil];
    return NO;
}

- (BOOL)checkConsole {
    if (dp_own_console()) return YES;
    if (!atomic_exchange(&self->revoked, 1)) {
        self->captureAudio = 0;
        self->audioSettled = YES;
        [self clearAudioStartBudget];
        [self losePicture];
        [self emit:kDpFailed message:"capture-stopped"];
        [self->stream stopCaptureWithCompletionHandler:nil];
    }
    return NO;
}

- (BOOL)attachAudioOutput {
    if (self->audioOutput || self->stream == nil) {
        return self->audioOutput;
    }
    if (@available(macOS 13.0, *)) {
        NSError *error = nil;
        if (![self->stream addStreamOutput:self type:SCStreamOutputTypeAudio sampleHandlerQueue:self->queue error:&error]) {
            return NO;
        }
        self->audioOutput = 1;
        return YES;
    }
    return NO;
}

- (BOOL)registerAudioOutput:(uint64_t)generation {
    if ([self attachAudioOutput]) {
        return YES;
    }
    [self settleAudioFailed:generation message:"audio-output-failed"];
    return NO;
}

// Both readiness conditions land on this queue from different completions
// (startCapture and updateConfiguration), in either order. Announce only
// once both hold, for the registration still current, never after a stop,
// timeout, or revocation.
- (void)announceAudioReadyIfReady:(uint64_t)generation {
    if (!dp_audio_ready_now(self->started, self->audioConfigured, self->captureAudio,
                            self->audioReadyAnnounced, self->audioSettled,
                            generation == self->audioGeneration,
                            !atomic_load(&self->stopped) && !atomic_load(&self->revoked))) {
        return;
    }
    self->audioReadyAnnounced = YES;
    self->audioSettled = YES;
    [self clearAudioStartBudget];
    [self emit:kDpAudioReady message:"audio-ready" generation:generation];
}

- (void)handleConfigCompletionForGeneration:(uint64_t)generation
                                        fps:(uint32_t)rate
                            audioGeneration:(uint64_t)audioGen
                         announceAudioReady:(BOOL)ready
                                      error:(BOOL)failed
                                      nowUs:(uint64_t)nowUs {
    BOOL live = !atomic_load(&self->stopped) && !atomic_load(&self->revoked);
    if (failed) {
        DpAudioRetryDecision decision = dp_audio_retry_decision(
            ready,
            live,
            self->captureAudio != 0,
            self->audioSettled,
            audioGen == self->audioGeneration,
            generation == self->configGeneration,
            nowUs,
            self->audioStartDeadlineUs,
            self->audioConfigRetries,
            [self effectiveAudioMaxConfigRetries]
        );
        if (decision == kDpAudioRetryNow) {
            // Superseded before failing while still within this registration's
            // original deadline and retry budget: retry against the newest
            // desired rate without extending the deadline.
            self->audioConfigRetries++;
            [self updateStreamConfigurationWithFps:atomic_load(&self->desiredFps) audioGeneration:audioGen announceAudioReady:YES];
        } else if (decision == kDpAudioRetryFail) {
            [self settleAudioFailed:audioGen message:"audio-output-failed"];
        }
        return;
    }
    // A successful completion applies its rate even if a newer
    // submission has since been made, provided no newer update
    // has already succeeded; a later failure must not erase a
    // rate the stream actually adopted.
    if (dp_fps_apply_valid(generation, self->appliedGeneration, live, YES)) {
        self->appliedGeneration = generation;
        atomic_store(&self->fps, rate);
        if (self->encoder != NULL) {
            int32_t expectedRate = (int32_t)rate;
            CFNumberRef n = CFNumberCreate(NULL, kCFNumberSInt32Type, &expectedRate);
            VTSessionSetProperty(self->encoder, kVTCompressionPropertyKey_ExpectedFrameRate, n);
            CFRelease(n);
        }
        if (rate != self->confirmedFps) {
            self->confirmedFps = rate;
            char text[16];
            snprintf(text, sizeof(text), "%u", rate);
            [self emit:kDpFpsConfirmed message:text generation:0];
        }
    }
    // Audio state is independent of the rate application order.
    if (ready && live && audioGen == self->audioGeneration && !self->audioSettled && self->captureAudio) {
        self->audioConfigured = self->audioOutput != 0;
        [self announceAudioReadyIfReady:audioGen];
    }
}

// The single path through which every full-stream configuration
// update flows, whether the change is the rate or the audio plan.
// Each submission takes the next config generation on the capture
// queue; a completion applies its effects only if it is still the
// newest submission and the capture is alive. An audio update
// therefore cannot clobber an in-flight rate change (or vice versa),
// and the final applied rate always matches the final confirmation.
- (void)updateStreamConfigurationWithFps:(uint32_t)rate audioGeneration:(uint64_t)audioGen announceAudioReady:(BOOL)ready {
    if ((self->stream == nil && self->configSubmitHook == nil) || atomic_load(&self->stopped) || atomic_load(&self->revoked)) {
        return;
    }
    uint64_t generation = ++self->configGeneration;
    if (self->configSubmitHook != nil) {
        self->configSubmitHook(generation, rate, audioGen, ready);
        return;
    }
    __weak DpCapture *weakSelf = self;
    [self->stream updateConfiguration:[self streamConfigurationForRate:rate] completionHandler:^(NSError *error) {
        DpCapture *strong = weakSelf;
        if (strong == nil) {
            return;
        }
        dispatch_async(strong->queue, ^{
            [strong handleConfigCompletionForGeneration:generation
                                                    fps:rate
                                        audioGeneration:audioGen
                                     announceAudioReady:ready
                                                  error:(error != nil)
                                                  nowUs:dp_now_us()];
        });
    }];
}

- (void)applyAudio:(uint64_t)generation requested:(BOOL)requested {
    [self applyAudio:generation requested:requested authorized:CGPreflightScreenCaptureAccess()];
}

- (void)applyAudio:(uint64_t)generation requested:(BOOL)requested authorized:(BOOL)authorized {
    // A late disable or stale request for an older registration must never
    // overwrite or cancel a replacement registration.
    if (generation < self->audioGeneration) {
        return;
    }
    if (!requested) {
        self->audioGeneration = generation;
        self->audioReadyAnnounced = NO;
        self->audioConfigured = NO;
        self->audioSettled = YES;
        self->captureAudio = 0;
        [self clearAudioStartBudget];
        if (self->stream != nil || self->configSubmitHook != nil) {
            [self updateStreamConfigurationWithFps:atomic_load(&self->desiredFps) audioGeneration:0 announceAudioReady:NO];
        }
        return;
    }
    self->audioGeneration = generation;
    self->audioReadyAnnounced = NO;
    self->audioConfigured = NO;
    self->audioSettled = NO;
    [self clearAudioStartBudget];
    if (![self acceptAccess:authorized]) {
        self->audioSettled = YES;
        return;
    }
    DpAudioPlan plan = {0};
    plan.requested = 1;
    plan.exclusion = dp_audio_exclusion_available();
    plan.stream = (self->stream != nil || self->configSubmitHook != nil);
    plan.output = self->audioOutput;
    dp_plan_audio(&plan);
    if (!plan.capture_audio) {
        [self settleAudioFailed:generation message:"audio-output-failed"];
        return;
    }
    [self beginAudioStartBudget:generation];
    if (plan.add_output && ![self registerAudioOutput:generation]) {
        return;
    }
    self->captureAudio = 1;
    if (!plan.update_config || (self->stream == nil && self->configSubmitHook == nil)) {
        return;
    }
    [self updateStreamConfigurationWithFps:atomic_load(&self->desiredFps) audioGeneration:generation announceAudioReady:plan.announce_ready];
}

- (BOOL)ensureEncoder {
    if (self->encoder != NULL) {
        return YES;
    }
    self->encoder = dp_open_encoder((int32_t)self->width, (int32_t)self->height, (int32_t)atomic_load(&self->fps), self->bt709);
    return self->encoder != NULL;
}

- (void)encodeBuffer:(CVPixelBufferRef)buffer force:(BOOL)force reused:(BOOL)reused {
    if (buffer == NULL || atomic_load(&self->stopped) || atomic_load(&self->revoked)) {
        return;
    }
    [self ensureEncoder];
    if (self->lastFrame != buffer) {
        if (self->lastFrame != NULL) {
            CVPixelBufferRelease(self->lastFrame);
        }
        self->lastFrame = CVPixelBufferRetain(buffer);
    }
    uint32_t rate = atomic_load(&self->fps);
    if (rate == 0) {
        rate = 60;
    }
    int64_t pts_value = self->next_pts;
    CMTime pts = CMTimeMake(pts_value, 90000);
    BOOL idr = NO;
    BOOL first = !self->sawPicture;
    NSData *annex = dp_encode_frame(self->encoder, buffer, pts, force || first, &idr);
    if (annex == nil || ((force || first) && !idr)) {
        // A rejected frame or an unsatisfied keyframe request breaks the
        // decoder chain. Retire the picture before reporting the failure.
        atomic_store(&self->revoked, 1);
        self->captureAudio = 0;
        self->audioSettled = YES;
        [self clearAudioStartBudget];
        [self losePicture];
        [self emit:kDpFailed message:"encode-failed"];
        [self->stream stopCaptureWithCompletionHandler:nil];
        return;
    }
    self->next_pts = pts_value + dp_pts_step((int32_t)rate);
    self->sawPicture = YES;
    size_t px_w = CVPixelBufferGetWidth(buffer);
    size_t px_h = CVPixelBufferGetHeight(buffer);
    [self emitVideo:annex idr:idr reused:reused width:(uint32_t)px_w height:(uint32_t)px_h];
}

- (void)openLocked {
    if (atomic_load(&self->stopped)) {
        return;
    }
    if (self->captureAudio && self->audioGeneration != 0 && !self->audioSettled) {
        [self beginAudioStartBudget:self->audioGeneration];
    }
    if (!CGPreflightScreenCaptureAccess()) {
        self->captureAudio = 0;
        self->audioSettled = YES;
        [self clearAudioStartBudget];
        [self emit:kDpPermission message:"screen-recording-missing"];
        return;
    }
    uint32_t wanted = self->displayId;
    [SCShareableContent getShareableContentExcludingDesktopWindows:NO onScreenWindowsOnly:YES completionHandler:^(SCShareableContent *content, NSError *error) {
        dispatch_async(self->queue, ^{
            if (atomic_load(&self->stopped)) {
                return;
            }
            (void)error;
            SCDisplay *found = nil;
            for (SCDisplay *display in content.displays) {
                if (display.displayID == wanted) {
                    found = display;
                    break;
                }
            }
            if (found == nil) {
                self->captureAudio = 0;
                self->audioSettled = YES;
                [self clearAudioStartBudget];
                [self emit:kDpFailed message:"display-unavailable"];
                return;
            }
            [self startStream:found];
        });
    }];
}

- (SCStreamConfiguration *)streamConfiguration {
    return [self streamConfigurationForRate:atomic_load(&self->fps)];
}

- (SCStreamConfiguration *)streamConfigurationForRate:(uint32_t)rate {
    SCStreamConfiguration *config = [SCStreamConfiguration new];
    config.width = self->width;
    config.height = self->height;
    config.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarFullRange;
    config.scalesToFit = YES;
    config.showsCursor = self->showsCursor;
    config.queueDepth = 3;
    if (rate == 0) {
        rate = 60;
    }
    config.minimumFrameInterval = CMTimeMake(1, rate);
    config.colorSpaceName = kCGColorSpaceITUR_709;
    config.colorMatrix = self->bt709 ? kCGDisplayStreamYCbCrMatrix_ITU_R_709_2 : kCGDisplayStreamYCbCrMatrix_ITU_R_601_4;
    if (@available(macOS 13.0, *)) {
        if (self->captureAudio) {
            config.capturesAudio = YES;
            config.excludesCurrentProcessAudio = YES;
            config.sampleRate = 48000;
            config.channelCount = 2;
        }
    }
    return config;
}

- (void)startStream:(SCDisplay *)display {
    if (atomic_load(&self->stopped)) {
        return;
    }
    SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:display excludingWindows:@[]];
    // Freeze the rate this stream is actually built with, along with
    // the configuration generation at build time. Startup completion
    // confirms this value only if no newer update was submitted.
    uint32_t initialFps = atomic_load(&self->desiredFps);
    uint64_t buildGeneration = self->configGeneration;
    self->appliedGeneration = buildGeneration;
    SCStreamConfiguration *config = [self streamConfigurationForRate:initialFps];
    BOOL audio = NO;
    if (@available(macOS 13.0, *)) {
        audio = self->captureAudio && !self->audioSettled;
    }
    NSError *addError = nil;
    SCStream *created = [[SCStream alloc] initWithFilter:filter configuration:config delegate:self];
    if (![created addStreamOutput:self type:SCStreamOutputTypeScreen sampleHandlerQueue:self->queue error:&addError]) {
        self->captureAudio = 0;
        self->audioSettled = YES;
        [self clearAudioStartBudget];
        [self emit:kDpFailed message:"capture-start-failed"];
        return;
    }
    self->stream = created;
    uint64_t generation = self->audioGeneration;
    self->audioReadyAnnounced = NO;
    self->audioConfigured = audio && [self registerAudioOutput:generation];
    __weak DpCapture *weakSelf = self;
    [created startCaptureWithCompletionHandler:^(NSError *startError) {
        DpCapture *strong = weakSelf;
        if (strong == nil || atomic_load(&strong->stopped)) {
            return;
        }
        if (startError == nil) {
            dispatch_async(strong->queue, ^{
                strong->started = YES;
                // Confirm the rate this stream was actually built
                // with, once, but only if no newer update was submitted
                // while starting: a rejected or unconfirmed request
                // must never overwrite a successful newer value.
                // Confirm the built rate unless a newer update has
                // already succeeded and confirmed its own value; a
                // newer update that merely failed must not suppress it.
                if (strong->appliedGeneration == buildGeneration
                    && initialFps != 0 && initialFps != strong->confirmedFps) {
                    strong->confirmedFps = initialFps;
                    atomic_store(&strong->fps, initialFps);
                    char text[16];
                    snprintf(text, sizeof(text), "%u", initialFps);
                    [strong emit:kDpFpsConfirmed message:text generation:0];
                }
                // Announce for the registration current now, not the one
                // captured when the stream was built: audio can register
                // while capture is starting, and its configuration may
                // already have completed. Liveness (stopped/revoked) is
                // checked separately from registration validity.
                [strong announceAudioReadyIfReady:strong->audioGeneration];
            });
            return;
        }
        dispatch_async(strong->queue, ^{
            strong->captureAudio = 0;
            strong->audioSettled = YES;
            [strong clearAudioStartBudget];
            if (!CGPreflightScreenCaptureAccess()) {
                [strong emit:kDpPermission message:"screen-recording-missing"];
            } else {
                [strong emit:kDpFailed message:"capture-start-failed"];
            }
        });
    }];
}

- (void)shutdownLocked {
    self->callbacks.ctx = NULL;
    self->captureAudio = 0;
    self->audioSettled = YES;
    [self clearAudioStartBudget];
    self->configSubmitHook = nil;
    if (self->stream != nil) {
        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        [self->stream stopCaptureWithCompletionHandler:^(NSError *error) {
            (void)error;
            dispatch_semaphore_signal(sem);
        }];
        dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 2 * (int64_t)NSEC_PER_SEC));
        self->stream = nil;
    }
    if (self->encoder != NULL) {
        VTCompressionSessionInvalidate(self->encoder);
        CFRelease(self->encoder);
        self->encoder = NULL;
    }
    if (self->lastFrame != NULL) {
        CVPixelBufferRelease(self->lastFrame);
        self->lastFrame = NULL;
    }
}

- (void)stream:(SCStream *)producing didOutputSampleBuffer:(CMSampleBufferRef)sample ofType:(SCStreamOutputType)type {
    (void)producing;
    if (![self checkConsole]) return;
    [self handleSample:sample ofType:type authorized:CGPreflightScreenCaptureAccess()];
}

- (void)handleSample:(CMSampleBufferRef)sample ofType:(SCStreamOutputType)type authorized:(BOOL)authorized {
    // Audio can arrive without a subsequent screen callback, including
    // on an idle desktop. Check the grant before dispatching either type.
    if (![self acceptAccess:authorized]) {
        return;
    }
    if (type == SCStreamOutputTypeAudio) {
        [self emitAudio:sample];
        return;
    }
    if (type != SCStreamOutputTypeScreen) {
        return;
    }
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sample, false);
    SCFrameStatus status = SCFrameStatusComplete;
    if (attachments != NULL && CFArrayGetCount(attachments) > 0) {
        CFDictionaryRef info = CFArrayGetValueAtIndex(attachments, 0);
        CFNumberRef number = CFDictionaryGetValue(info, (__bridge const void *)SCStreamFrameInfoStatus);
        NSInteger raw = 0;
        if (number != NULL && CFNumberGetValue(number, kCFNumberNSIntegerType, &raw)) {
            status = (SCFrameStatus)raw;
        }
    }
    BOOL want_idr = atomic_exchange(&self->forceIdr, 0);
    if (status == SCFrameStatusComplete || status == SCFrameStatusStarted) {
        CVImageBufferRef image = CMSampleBufferGetImageBuffer(sample);
        if (image == NULL) {
            if (want_idr) {
                atomic_store(&self->forceIdr, 1);
            }
            return;
        }
        [self encodeBuffer:image force:want_idr reused:NO];
        return;
    }
    if (status == SCFrameStatusIdle) {
        if (want_idr && self->lastFrame != NULL) {
            [self encodeBuffer:self->lastFrame force:YES reused:YES];
        } else if (want_idr) {
            atomic_store(&self->forceIdr, 1);
        }
        return;
    }
    if (dp_status_retires_picture(status)) {
        [self losePicture];
    }
    if (want_idr) {
        atomic_store(&self->forceIdr, 1);
    }
}

- (void)emitAudio:(CMSampleBufferRef)sample {
    DpAudioFn fn = self->callbacks.on_audio;
    void *ctx = self->callbacks.ctx;
    if (fn == NULL || atomic_load(&self->pictureLost) || !dp_audio_accepted(atomic_load(&self->stopped), atomic_load(&self->revoked),
                                         self->captureAudio, ctx)) {
        return;
    }
    CMFormatDescriptionRef format = CMSampleBufferGetFormatDescription(sample);
    const AudioStreamBasicDescription *asbd = format == NULL ? NULL : CMAudioFormatDescriptionGetStreamBasicDescription(format);
    if (asbd == NULL || asbd->mSampleRate != 48000.0 || asbd->mFormatID != kAudioFormatLinearPCM ||
        (asbd->mFormatFlags & kAudioFormatFlagIsFloat) == 0) {
        return;
    }
    UInt32 channels = asbd->mChannelsPerFrame;
    if (channels != 1 && channels != 2) {
        return;
    }
    BOOL planar = (asbd->mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0;
    size_t list_size = 0;
    OSStatus size_status = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(sample, &list_size, NULL, 0, NULL, NULL, 0, NULL);
    if (size_status != noErr || list_size == 0) {
        return;
    }
    AudioBufferList *list = calloc(1, list_size);
    if (list == NULL) {
        return;
    }
    CMBlockBufferRef retained = NULL;
    OSStatus status = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sample, NULL, list, list_size, NULL, NULL, kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment, &retained);
    if (status != noErr) {
        free(list);
        return;
    }
    if (!planar) {
        UInt32 frames = list->mBuffers[0].mDataByteSize / (sizeof(float) * channels);
        if (frames > 0 && list->mBuffers[0].mData != NULL) {
            fn(ctx, list->mBuffers[0].mData, frames, channels, 48000, dp_now_us());
        }
    } else if (list->mNumberBuffers >= channels) {
        UInt32 frames = list->mBuffers[0].mDataByteSize / sizeof(float);
        float *interleaved = frames == 0 ? NULL : malloc(sizeof(float) * frames * channels);
        if (interleaved != NULL) {
            for (UInt32 frame = 0; frame < frames; frame++) {
                for (UInt32 channel = 0; channel < channels; channel++) {
                    float *plane = list->mBuffers[channel].mData;
                    interleaved[frame * channels + channel] = plane[frame];
                }
            }
            fn(ctx, interleaved, frames, channels, 48000, dp_now_us());
            free(interleaved);
        }
    }
    if (retained != NULL) {
        CFRelease(retained);
    }
    free(list);
}

- (void)stream:(SCStream *)producing didStopWithError:(NSError *)error {
    (void)producing;
    (void)error;
    if (atomic_load(&self->stopped)) {
        return;
    }
    dispatch_async(self->queue, ^{
        if (atomic_exchange(&self->revoked, 1)) {
            return;
        }
        self->captureAudio = 0;
        self->audioSettled = YES;
        [self clearAudioStartBudget];
        [self losePicture];
        if (!CGPreflightScreenCaptureAccess()) {
            [self emit:kDpPermission message:"screen-recording-revoked"];
        } else {
            [self emit:kDpFailed message:"capture-stopped"];
        }
    });
}

@end

#pragma mark - C API

int dp_screen_recording(void) {
    return CGPreflightScreenCaptureAccess() ? 1 : 0;
}

int dp_accessibility(void) {
    return AXIsProcessTrusted() ? 1 : 0;
}

int dp_audio_exclusion_available(void) {
    if (@available(macOS 13.0, *)) {
        return 1;
    }
    return 0;
}

int dp_list_displays(DpDisplay *out, uint32_t cap, uint32_t *count) {
    if (count == NULL) {
        return 1;
    }
    uint32_t active = 0;
    if (CGGetActiveDisplayList(0, NULL, &active) != kCGErrorSuccess) {
        *count = 0;
        return 1;
    }
    if (active > 32) {
        active = 32;
    }
    CGDirectDisplayID ids[32];
    uint32_t written = 0;
    if (active > 0 && CGGetActiveDisplayList(active, ids, &written) != kCGErrorSuccess) {
        *count = 0;
        return 1;
    }
    CGDirectDisplayID main_id = CGMainDisplayID();
    uint32_t stored = 0;
    for (uint32_t i = 0; i < written && stored < cap; i++) {
        CGRect bounds = CGDisplayBounds(ids[i]);
        uint32_t width_pt = (uint32_t)llround(bounds.size.width);
        uint32_t height_pt = (uint32_t)llround(bounds.size.height);
        if (width_pt == 0 || height_pt == 0) {
            continue;
        }
        if (out != NULL) {
            out[stored].id = ids[i];
            out[stored].x = (int32_t)llround(bounds.origin.x);
            out[stored].y = (int32_t)llround(bounds.origin.y);
            out[stored].width_pt = width_pt;
            out[stored].height_pt = height_pt;
            out[stored].width_px = (uint32_t)CGDisplayPixelsWide(ids[i]);
            out[stored].height_px = (uint32_t)CGDisplayPixelsHigh(ids[i]);
            out[stored].primary = ids[i] == main_id ? 1 : 0;
        }
        stored++;
    }
    *count = stored;
    return 0;
}

void *dp_capture_start(const DpCaptureRequest *request, void *ctx, DpVideoFn on_video, DpAudioFn on_audio, DpEventFn on_event) {
    if (request == NULL || request->width < 2 || request->height < 2) {
        return NULL;
    }
    DpCapture *capture = [DpCapture new];
    capture->queue = dispatch_queue_create("deskpane.capture", DISPATCH_QUEUE_SERIAL);
    capture->callbacks.ctx = ctx;
    capture->callbacks.on_video = on_video;
    capture->callbacks.on_audio = on_audio;
    capture->callbacks.on_event = on_event;
    capture->displayId = request->display_id;
    capture->width = dp_even(request->width);
    capture->height = dp_even(request->height);
    atomic_store(&capture->desiredFps, request->fps == 0 ? 60 : request->fps);
    capture->confirmedFps = atomic_load(&capture->desiredFps);
    atomic_store(&capture->fps, atomic_load(&capture->desiredFps));
    capture->showsCursor = request->shows_cursor;
    capture->audioGeneration = request->audio_generation;
    capture->captureAudio = request->capture_audio;
    capture->bt709 = request->bt709;
    capture->sawPicture = NO;
    CFRetain((__bridge CFTypeRef)capture);
    dispatch_async(capture->queue, ^{
        [capture openLocked];
    });
    return (__bridge void *)capture;
}

void dp_capture_request_idr(void *handle) {
    DpCapture *capture = (__bridge DpCapture *)handle;
    if (capture != NULL) {
        dispatch_async(capture->queue, ^{
            if (![capture checkConsole] || ![capture acceptAccess:CGPreflightScreenCaptureAccess()]) {
                return;
            }
            if (capture->lastFrame != NULL) {
                [capture encodeBuffer:capture->lastFrame force:YES reused:YES];
            } else {
                atomic_store(&capture->forceIdr, 1);
            }
        });
    }
}

void dp_capture_set_fps(void *handle, uint32_t fps) {
    DpCapture *capture = (__bridge DpCapture *)handle;
    if (capture == NULL || fps == 0) {
        return;
    }
    __weak DpCapture *weakSelf = capture;
    dispatch_async(capture->queue, ^{
        DpCapture *strong = weakSelf;
        if (strong == nil || atomic_load(&strong->stopped)) {
            return;
        }
        // Remember the request even before the stream exists; the
        // initial configuration is built from desiredFps.
        atomic_store(&strong->desiredFps, fps);
        if (strong->stream == NULL && strong->configSubmitHook == nil) {
            return;
        }
        [strong updateStreamConfigurationWithFps:fps audioGeneration:0 announceAudioReady:NO];
    });
}

void dp_capture_set_audio(void *handle, uint8_t enabled, uint64_t generation) {
    DpCapture *capture = (__bridge DpCapture *)handle;
    if (capture == NULL) {
        return;
    }
    CFRetain((__bridge CFTypeRef)capture);
    dispatch_async(capture->queue, ^{
        if (!atomic_load(&capture->stopped)) {
            [capture applyAudio:generation requested:enabled ? YES : NO];
        }
        CFRelease((__bridge CFTypeRef)capture);
    });
}

void dp_capture_stop(void *handle) {
    DpCapture *capture = (__bridge DpCapture *)handle;
    if (capture == NULL) {
        return;
    }
    if (atomic_exchange(&capture->stopped, 1)) {
        return;
    }
    dispatch_sync(capture->queue, ^{
        [capture shutdownLocked];
    });
    CFRelease((__bridge CFTypeRef)capture);
}

int dp_encode_synthetic(uint32_t width, uint32_t height, uint8_t y, uint8_t **out_ptr, size_t *out_len, uint32_t *out_w, uint32_t *out_h) {
    if (out_ptr == NULL || out_len == NULL) {
        return 1;
    }
    *out_ptr = NULL;
    *out_len = 0;
    uint32_t w = dp_even(width);
    uint32_t h = dp_even(height);
    CVPixelBufferRef buffer = dp_solid_nv12((int32_t)w, (int32_t)h, y, YES);
    VTCompressionSessionRef session = dp_open_encoder((int32_t)w, (int32_t)h, 30, YES);
    if (buffer == NULL || session == NULL) {
        if (buffer != NULL) {
            CVPixelBufferRelease(buffer);
        }
        if (session != NULL) {
            VTCompressionSessionInvalidate(session);
            CFRelease(session);
        }
        return 1;
    }
    BOOL idr = NO;
    NSData *annex = dp_encode_frame(session, buffer, CMTimeMake(0, 30), YES, &idr);
    CVPixelBufferRelease(buffer);
    VTCompressionSessionInvalidate(session);
    CFRelease(session);
    if (annex == nil || !idr) {
        return 1;
    }
    void *copy = malloc(annex.length);
    if (copy == NULL) {
        return 1;
    }
    memcpy(copy, annex.bytes, annex.length);
    *out_ptr = copy;
    *out_len = annex.length;
    if (out_w != NULL) {
        *out_w = w;
    }
    if (out_h != NULL) {
        *out_h = h;
    }
    return 0;
}

int dp_decode_y_average(const uint8_t *annex_b, size_t len, uint32_t *out_w, uint32_t *out_h, uint8_t *out_y) {
    if (annex_b == NULL || len == 0 || out_y == NULL) {
        return 1;
    }
    NSMutableData *sps = nil;
    NSMutableData *pps = nil;
    NSMutableData *avcc = [NSMutableData data];
    if (!dp_collect_nals(annex_b, len, &sps, &pps, avcc)) {
        return 1;
    }
    const uint8_t *sets[2] = {sps.bytes, pps.bytes};
    size_t sizes[2] = {sps.length, pps.length};
    CMFormatDescriptionRef format = NULL;
    if (CMVideoFormatDescriptionCreateFromH264ParameterSets(NULL, 2, sets, sizes, 4, &format) != noErr) {
        return 1;
    }
    CMBlockBufferRef block = NULL;
    if (CMBlockBufferCreateWithMemoryBlock(NULL, NULL, avcc.length, NULL, NULL, 0, avcc.length, 0, &block) != noErr) {
        CFRelease(format);
        return 1;
    }
    if (CMBlockBufferReplaceDataBytes(avcc.bytes, block, 0, avcc.length) != noErr) {
        CFRelease(block);
        CFRelease(format);
        return 1;
    }
    CMSampleBufferRef sample = NULL;
    CMSampleTimingInfo timing = {.duration = CMTimeMake(1, 30), .presentationTimeStamp = CMTimeMake(0, 30), .decodeTimeStamp = kCMTimeInvalid};
    OSStatus sample_status = CMSampleBufferCreateReady(NULL, block, format, 1, 1, &timing, 0, NULL, &sample);
    CFRelease(block);
    if (sample_status != noErr) {
        CFRelease(format);
        return 1;
    }
    DpEncodeWait *wait = [DpEncodeWait new];
    wait.data = [NSMutableData data];
    wait.sem = dispatch_semaphore_create(0);
    wait.status = -1;
    NSDictionary *destination = @{
        (id)kCVPixelBufferPixelFormatTypeKey : @(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange),
    };
    VTDecompressionSessionRef decoder = NULL;
    OSStatus created = VTDecompressionSessionCreate(NULL, format, NULL, (__bridge CFDictionaryRef)destination, NULL, &decoder);
    CFRelease(format);
    if (created != noErr || decoder == NULL) {
        CFRelease(sample);
        return 1;
    }
    CFRetain((__bridge CFTypeRef)wait);
    VTDecodeFrameFlags decode_flags = 0;
    VTDecodeInfoFlags info = 0;
    OSStatus decoded = VTDecompressionSessionDecodeFrameWithOutputHandler(decoder, sample, decode_flags, &info,
        ^(OSStatus status, VTDecodeInfoFlags flags, CVImageBufferRef image, CMTime pts, CMTime duration) {
            dp_decode_callback((__bridge void *)wait, NULL, status, flags, image, pts, duration);
        });
    CFRelease(sample);
    if (decoded != noErr) {
        CFRelease((__bridge CFTypeRef)wait);
        VTDecompressionSessionInvalidate(decoder);
        CFRelease(decoder);
        return 1;
    }
    VTDecompressionSessionWaitForAsynchronousFrames(decoder);
    dispatch_semaphore_wait(wait.sem, dispatch_time(DISPATCH_TIME_NOW, (int64_t)NSEC_PER_SEC));
    VTDecompressionSessionInvalidate(decoder);
    CFRelease(decoder);
    if (wait.status != noErr || wait.data.length < 9) {
        return 1;
    }
    const uint8_t *raw = wait.data.bytes;
    *out_y = raw[0];
    if (out_w != NULL) {
        memcpy(out_w, raw + 1, 4);
    }
    if (out_h != NULL) {
        memcpy(out_h, raw + 5, 4);
    }
    return 0;
}

void dp_free(void *ptr) {
    free(ptr);
}

int dp_post_key(uint16_t keycode, uint8_t pressed, uint64_t flags) {
    if (!dp_own_console() || !AXIsProcessTrusted()) return 1;
    CGEventRef event = CGEventCreateKeyboardEvent(NULL, (CGKeyCode)keycode, pressed != 0);
    if (event == NULL) {
        return 1;
    }
    CGEventSetFlags(event, (CGEventFlags)flags);
    CGEventPost(kCGHIDEventTap, event);
    CFRelease(event);
    return 0;
}

int dp_post_mouse(int32_t kind, int32_t button, double x, double y) {
    if (!dp_own_console() || !AXIsProcessTrusted()) return 1;
    CGEventType type = kCGEventMouseMoved;
    CGMouseButton mouse = kCGMouseButtonLeft;
    if (button == 1) {
        mouse = kCGMouseButtonRight;
    } else if (button >= 2) {
        mouse = kCGMouseButtonCenter;
    }
    switch (kind) {
    case 1:
        type = button == 0 ? kCGEventLeftMouseDown : button == 1 ? kCGEventRightMouseDown : kCGEventOtherMouseDown;
        break;
    case 2:
        type = button == 0 ? kCGEventLeftMouseUp : button == 1 ? kCGEventRightMouseUp : kCGEventOtherMouseUp;
        break;
    case 3:
        type = button == 0 ? kCGEventLeftMouseDragged : button == 1 ? kCGEventRightMouseDragged : kCGEventOtherMouseDragged;
        break;
    default:
        type = kCGEventMouseMoved;
        break;
    }
    CGEventRef event = CGEventCreateMouseEvent(NULL, type, CGPointMake(x, y), mouse);
    if (event == NULL) {
        return 1;
    }
    if (button > 2) {
        CGEventSetIntegerValueField(event, kCGMouseEventButtonNumber, button);
    }
    CGEventPost(kCGHIDEventTap, event);
    CFRelease(event);
    return 0;
}

int dp_post_scroll(int32_t lines_x, int32_t lines_y) {
    if (!dp_own_console() || !AXIsProcessTrusted()) return 1;
    CGEventRef event = CGEventCreateScrollWheelEvent(NULL, kCGScrollEventUnitLine, 2, lines_y, lines_x);
    if (event == NULL) {
        return 1;
    }
    CGEventPost(kCGHIDEventTap, event);
    CFRelease(event);
    return 0;
}

static int dp_count_nal(NSData *annex, uint8_t kind) {
    const uint8_t *bytes = annex.bytes;
    int count = 0;
    if (bytes == NULL) {
        return 0;
    }
    for (NSUInteger i = 0; i + 4 < annex.length; i++) {
        if (bytes[i] == 0 && bytes[i + 1] == 0 && bytes[i + 2] == 0 && bytes[i + 3] == 1) {
            count += (bytes[i + 4] & 0x1f) == kind;
        }
    }
    return count;
}

static NSData *dp_avcc(NSData *nal) {
    NSMutableData *data = [NSMutableData data];
    uint32_t len = CFSwapInt32HostToBig((uint32_t)nal.length);
    [data appendBytes:&len length:4];
    [data appendData:nal];
    return data;
}

static CMBlockBufferRef dp_block(NSData *data, BOOL split) {
    CMBlockBufferRef block = NULL;
    if (!split) {
        CMBlockBufferCreateWithMemoryBlock(NULL, NULL, data.length, NULL, NULL, 0, data.length, 0, &block);
        if (block != NULL) {
            CMBlockBufferReplaceDataBytes(data.bytes, block, 0, data.length);
        }
        return block;
    }
    size_t half = data.length / 2;
    CMBlockBufferCreateEmpty(NULL, 0, 0, &block);
    if (block == NULL || half == 0) {
        return block;
    }
    void *left = malloc(half);
    void *right = malloc(data.length - half);
    if (left == NULL || right == NULL) {
        free(left);
        free(right);
        CFRelease(block);
        return NULL;
    }
    memcpy(left, data.bytes, half);
    memcpy(right, (const uint8_t *)data.bytes + half, data.length - half);
    CMBlockBufferRef first = NULL;
    CMBlockBufferRef second = NULL;
    CMBlockBufferCreateWithMemoryBlock(NULL, left, half, kCFAllocatorMalloc, NULL, 0, half, 0, &first);
    CMBlockBufferCreateWithMemoryBlock(NULL, right, data.length - half, kCFAllocatorMalloc, NULL, 0, data.length - half, 0, &second);
    if (first == NULL || second == NULL) {
        free(left);
        free(right);
        if (first != NULL) CFRelease(first);
        if (second != NULL) CFRelease(second);
        CFRelease(block);
        return NULL;
    }
    CMBlockBufferAppendBufferReference(block, first, 0, half, 0);
    CMBlockBufferAppendBufferReference(block, second, 0, data.length - half, 0);
    CFRelease(first);
    CFRelease(second);
    return block;
}

static int dp_annex_ok(CMVideoFormatDescriptionRef format, NSData *avcc, BOOL split) {
    CMBlockBufferRef block = dp_block(avcc, split);
    if (block == NULL) {
        return 0;
    }
    CMSampleTimingInfo timing = {kCMTimeInvalid, kCMTimeZero, kCMTimeInvalid};
    size_t sample_size = avcc.length;
    CMSampleBufferRef sample = NULL;
    OSStatus status = CMSampleBufferCreate(NULL, block, true, NULL, NULL, format, 1, 1, &timing, 1, &sample_size, &sample);
    CFRelease(block);
    if (status != noErr || sample == NULL) {
        return 0;
    }
    NSMutableData *annex = [NSMutableData data];
    BOOL idr = NO;
    BOOL converted = dp_sample_to_annex(sample, annex, &idr);
    CFRelease(sample);
    return converted && idr && dp_count_nal(annex, 7) == 1 && dp_count_nal(annex, 8) == 1 && dp_count_nal(annex, 5) == 1;
}

int dp_test_idr_keeps_parameter_sets(void) {
    const uint8_t sps_bytes[] = {0x67, 0x42, 0x00, 0x0a, 0xf8, 0x41, 0xa2};
    const uint8_t pps_bytes[] = {0x68, 0xce, 0x38, 0x80};
    const uint8_t *sets[] = {sps_bytes, pps_bytes};
    const size_t set_sizes[] = {sizeof(sps_bytes), sizeof(pps_bytes)};
    CMVideoFormatDescriptionRef format = NULL;
    if (CMVideoFormatDescriptionCreateFromH264ParameterSets(NULL, 2, sets, set_sizes, 4, &format) != noErr) {
        return 1;
    }
    NSData *sps = [NSData dataWithBytes:sps_bytes length:sizeof(sps_bytes)];
    NSData *pps = [NSData dataWithBytes:pps_bytes length:sizeof(pps_bytes)];
    NSData *idr = [NSData dataWithBytes:(uint8_t[]){0x65, 0x88, 0x84, 0x00} length:4];
    NSMutableData *bare = [NSMutableData data];
    [bare appendData:dp_avcc(idr)];
    NSMutableData *in_band = [NSMutableData data];
    [in_band appendData:dp_avcc(sps)];
    [in_band appendData:dp_avcc(pps)];
    [in_band appendData:dp_avcc(idr)];
    int ok = dp_annex_ok(format, bare, NO) && dp_annex_ok(format, in_band, NO) && dp_annex_ok(format, bare, YES);
    // A malformed tail must reject the whole sample, never submit its prefix.
    NSMutableData *zero_len = [NSMutableData data];
    [zero_len appendData:dp_avcc(idr)];
    [zero_len appendData:[NSData dataWithBytes:(uint8_t[]){0, 0, 0, 0} length:4]];
    NSMutableData *truncated = [NSMutableData data];
    [truncated appendData:dp_avcc(idr)];
    [truncated appendData:[NSData dataWithBytes:(uint8_t[]){0, 0, 0, 6, 0x65, 0x88} length:6]];
    NSMutableData *leftover = [NSMutableData data];
    [leftover appendData:dp_avcc(idr)];
    [leftover appendData:[NSData dataWithBytes:(uint8_t[]){1, 2, 3} length:3]];
    ok = ok && !dp_annex_ok(format, zero_len, NO) && !dp_annex_ok(format, zero_len, YES)
        && !dp_annex_ok(format, truncated, NO) && !dp_annex_ok(format, truncated, YES)
        && !dp_annex_ok(format, leftover, NO) && !dp_annex_ok(format, leftover, YES);
    CFRelease(format);
    return ok ? 0 : 2;
}

int dp_test_idle_keeps_the_picture(void) {
    return !dp_status_retires_picture(SCFrameStatusIdle)
        && !dp_status_retires_picture(SCFrameStatusComplete)
        && !dp_status_retires_picture(SCFrameStatusStarted)
        && dp_status_retires_picture(SCFrameStatusBlank)
        && dp_status_retires_picture(SCFrameStatusSuspended)
        && dp_status_retires_picture(SCFrameStatusStopped);
}

int dp_test_fps_configuration(void) {
    // The configuration handed to SCStream must carry the requested
    // rate, not whatever rate was confirmed before it.
    DpCapture *capture = [DpCapture new];
    capture->width = 640;
    capture->height = 400;
    atomic_store(&capture->fps, 60);
    if ([capture streamConfigurationForRate:15].minimumFrameInterval.timescale != 15) return 1;
    if ([capture streamConfigurationForRate:45].minimumFrameInterval.timescale != 45) return 2;
    if ([capture streamConfiguration].minimumFrameInterval.timescale != 60) return 3;
    if ([capture streamConfigurationForRate:0].minimumFrameInterval.timescale != 60) return 4;
    return 0;
}

int dp_test_fps_order(void) {
    // Built at generation 1. A 30 (generation 2) succeeds, then a 36
    // (generation 3) is rejected: the 30 stays applied.
    uint64_t applied = 1;
    if (!dp_fps_apply_valid(2, applied, YES, YES)) return 1;
    applied = 2;
    if (dp_fps_apply_valid(3, applied, YES, NO)) return 2;
    // Completion order reversed: 36's success lands first, then 30's
    // late success must not regress it.
    applied = 1;
    if (!dp_fps_apply_valid(3, applied, YES, YES)) return 3;
    applied = 3;
    if (dp_fps_apply_valid(2, applied, YES, YES)) return 4;
    // A superseded-but-successful 30 applies when 36 was submitted but
    // not yet applied.
    applied = 1;
    if (!dp_fps_apply_valid(2, applied, YES, YES)) return 5;
    // Rejection and shutdown never apply.
    if (dp_fps_apply_valid(2, applied, YES, NO)) return 6;
    if (dp_fps_apply_valid(3, applied, NO, YES)) return 7;
    return 0;
}

int dp_test_audio_ready_order(void) {
    // Simulate the two completions in both orders against one state each.
    for (int config_first = 0; config_first < 2; config_first++) {
        BOOL started = NO, configured = NO, capture_audio = YES, announced = NO, settled = NO;
        int ready = 0;
        for (int step = 0; step < 2; step++) {
            BOOL is_config = config_first ? step == 0 : step == 1;
            if (is_config) configured = YES; else started = YES;
            if (dp_audio_ready_now(started, configured, capture_audio, announced, settled, YES, YES)) {
                announced = YES;
                settled = YES;
                ready++;
            }
        }
        if (ready != 1) return 1;
    }
    // A replacement registration arriving between the completions keeps the
    // old generation from announcing, and announces exactly once itself.
    {
        BOOL started = YES, configured = NO, capture_audio = YES, announced = NO, settled = NO;
        uint64_t current = 1;
        if (dp_audio_ready_now(started, configured, capture_audio, announced, settled, 0 == current, YES)) return 2;
        current = 2;
        announced = NO;
        configured = YES;
        if (!dp_audio_ready_now(started, configured, capture_audio, announced, settled, 2 == current, YES)) return 3;
    }
    // Failure, stop, settled, and revocation paths never announce.
    if (dp_audio_ready_now(YES, NO, YES, NO, NO, YES, YES)) return 4;
    if (dp_audio_ready_now(YES, YES, NO, NO, NO, YES, YES)) return 5;
    if (dp_audio_ready_now(YES, YES, YES, NO, YES, YES, YES)) return 6;
    if (dp_audio_ready_now(YES, YES, YES, NO, NO, YES, NO)) return 7;
    return 0;
}

typedef struct {
    int ready;
    int failed;
    uint64_t last_ready_generation;
    uint64_t last_failed_generation;
    dispatch_semaphore_t signal;
} DpAudioTestRecord;

static void dp_record_audio_event(void *ctx, int32_t code, const char *message, uint64_t generation) {
    (void)message;
    DpAudioTestRecord *record = ctx;
    if (code == kDpAudioReady) {
        record->ready++;
        record->last_ready_generation = generation;
        if (record->signal != nil) {
            dispatch_semaphore_signal(record->signal);
        }
    } else if (code == kDpAudioFailed) {
        record->failed++;
        record->last_failed_generation = generation;
        if (record->signal != nil) {
            dispatch_semaphore_signal(record->signal);
        }
    }
}

// Exercises the production announce method on a real capture instance
// with actual generations: build at 0, register 1 during startup,
// configuration first, then start. The stale build generation must not
// announce; the current one announces exactly once.
int dp_test_audio_ready_generations(void) {
    DpAudioTestRecord record = {0};
    DpCapture *capture = [DpCapture new];
    capture->callbacks.ctx = &record;
    capture->callbacks.on_event = dp_record_audio_event;
    int *ready = &record.ready;
    uint64_t *last_generation = &record.last_ready_generation;
    capture->captureAudio = 1;
    capture->audioOutput = 1;
    capture->audioGeneration = 0;
    capture->audioGeneration = 1;
    capture->audioReadyAnnounced = NO;
    capture->audioSettled = NO;
    capture->audioConfigured = YES;
    capture->started = NO;
    [capture announceAudioReadyIfReady:1];
    if (*ready != 0) return 1;
    capture->started = YES;
    [capture announceAudioReadyIfReady:0];
    if (*ready != 0) return 2;
    [capture announceAudioReadyIfReady:capture->audioGeneration];
    if (*ready != 1 || *last_generation != 1) return 3;
    [capture announceAudioReadyIfReady:1];
    if (*ready != 1) return 4;
    capture->audioGeneration = 2;
    capture->audioReadyAnnounced = NO;
    capture->audioSettled = NO;
    capture->audioConfigured = YES;
    [capture announceAudioReadyIfReady:1];
    if (*ready != 1) return 5;
    [capture announceAudioReadyIfReady:2];
    if (*ready != 2 || *last_generation != 2) return 6;
    atomic_store(&capture->stopped, 1);
    capture->audioGeneration = 3;
    capture->audioReadyAnnounced = NO;
    capture->audioSettled = NO;
    [capture announceAudioReadyIfReady:3];
    if (*ready != 2) return 7;
    return 0;
}

// Verifies that continuous superseding FPS updates cannot renew an audio
// registration's startup deadline or retry indefinitely, that exhaustion
// settles once and cleans up registration/budget, and that late callbacks
// are ignored.
int dp_test_audio_superseding_bounded(void) {
    // Pure retry decision matrix checks.
    if (dp_audio_retry_decision(YES, YES, YES, NO, YES, NO, 100, 500, 0, 3) != kDpAudioRetryNow) return 1;
    if (dp_audio_retry_decision(YES, YES, YES, NO, YES, NO, 500, 500, 0, 3) != kDpAudioRetryFail) return 2;
    if (dp_audio_retry_decision(YES, YES, YES, NO, YES, NO, 100, 500, 3, 3) != kDpAudioRetryFail) return 3;
    if (dp_audio_retry_decision(YES, YES, YES, NO, YES, YES, 100, 500, 0, 3) != kDpAudioRetryFail) return 4;
    if (dp_audio_retry_decision(YES, YES, YES, YES, YES, NO, 100, 500, 0, 3) != kDpAudioRetryIgnore) return 5;
    if (dp_audio_retry_decision(YES, YES, YES, NO, NO, NO, 100, 500, 0, 3) != kDpAudioRetryIgnore) return 6;

    // 1. Continuous superseding FPS updates hit the retry cap and settle once.
    DpAudioTestRecord record = {0};
    DpAudioTestRecord *rec = &record;
    DpCapture *capture = [DpCapture new];
    capture->queue = dispatch_queue_create("deskpane.test.audio.supersede", DISPATCH_QUEUE_SERIAL);
    capture->callbacks.ctx = rec;
    capture->callbacks.on_event = dp_record_audio_event;
    capture->audioOutput = 1;
    capture->started = YES;
    capture->audioStartTimeoutNs = 5ull * NSEC_PER_SEC;
    capture->audioMaxConfigRetries = 3;
    atomic_store(&capture->desiredFps, 60);

    __block uint64_t lastAudioConfigGen = 0;
    __block int audioSubmissions = 0;
    capture->configSubmitHook = ^(uint64_t configGen, uint32_t fps, uint64_t audioGen, BOOL ready) {
        (void)fps;
        if (ready && audioGen != 0) {
            lastAudioConfigGen = configGen;
            audioSubmissions++;
        }
    };

    __block int result = 0;
    dispatch_sync(capture->queue, ^{
        [capture applyAudio:1 requested:YES authorized:YES];
        uint64_t initialDeadline = capture->audioStartDeadlineUs;
        if (initialDeadline == 0 || audioSubmissions != 1 || capture->audioStartTimer == nil) {
            result = 10;
            return;
        }
        // Supersede each attempt with a new FPS update and fail the superseded audio config.
        for (int attempt = 0; attempt < 4; attempt++) {
            uint64_t pendingAudioGen = lastAudioConfigGen;
            uint32_t nextFps = (uint32_t)(30 + attempt);
            atomic_store(&capture->desiredFps, nextFps);
            [capture updateStreamConfigurationWithFps:nextFps audioGeneration:0 announceAudioReady:NO];
            if (capture->audioStartDeadlineUs != initialDeadline) {
                result = 11;
                return;
            }
            [capture handleConfigCompletionForGeneration:pendingAudioGen
                                                     fps:60
                                         audioGeneration:1
                                      announceAudioReady:YES
                                                   error:YES
                                                   nowUs:(initialDeadline - 100)];
        }
        // Initial submission + 3 bounded retries = 4 total submissions; 4th failure settles once.
        if (audioSubmissions != 4 || rec->failed != 1 || rec->ready != 0 || rec->last_failed_generation != 1) {
            result = 12;
            return;
        }
        if (capture->captureAudio != 0 || !capture->audioSettled || capture->audioStartDeadlineUs != 0
            || capture->audioConfigRetries != 0 || capture->audioStartTimer != nil) {
            result = 13;
            return;
        }
        // Late success and late failure callbacks after settlement are completely inert.
        [capture handleConfigCompletionForGeneration:lastAudioConfigGen
                                                 fps:60
                                     audioGeneration:1
                                  announceAudioReady:YES
                                               error:NO
                                               nowUs:(initialDeadline - 50)];
        [capture handleConfigCompletionForGeneration:lastAudioConfigGen
                                                 fps:60
                                     audioGeneration:1
                                  announceAudioReady:YES
                                               error:YES
                                               nowUs:(initialDeadline - 40)];
        if (rec->failed != 1 || rec->ready != 0 || audioSubmissions != 4) {
            result = 14;
            return;
        }

        // 2. Deadline expiry settles immediately even when retries remain, without renewing.
        [capture applyAudio:2 requested:YES authorized:YES];
        uint64_t deadline2 = capture->audioStartDeadlineUs;
        uint64_t pending2 = lastAudioConfigGen;
        if (deadline2 == 0 || capture->audioConfigRetries != 0 || capture->audioSettled) {
            result = 15;
            return;
        }
        atomic_store(&capture->desiredFps, 45);
        [capture updateStreamConfigurationWithFps:45 audioGeneration:0 announceAudioReady:NO];
        if (capture->audioStartDeadlineUs != deadline2) {
            result = 16;
            return;
        }
        [capture handleConfigCompletionForGeneration:pending2
                                                 fps:60
                                     audioGeneration:2
                                  announceAudioReady:YES
                                               error:YES
                                               nowUs:deadline2];
        if (rec->failed != 2 || rec->last_failed_generation != 2 || audioSubmissions != 5
            || capture->captureAudio != 0 || !capture->audioSettled || capture->audioStartTimer != nil) {
            result = 17;
            return;
        }
        [capture shutdownLocked];
    });
    return result;
}

// Verifies no-callback timeout under continuous FPS overwrites, single
// settlement + budget cleanup, late callback ignoring, and full isolation
// of a replacement registration on the same capture.
int dp_test_audio_timeout_and_replacement(void) {
    DpAudioTestRecord record = {0};
    record.signal = dispatch_semaphore_create(0);
    DpAudioTestRecord *rec = &record;
    DpCapture *capture = [DpCapture new];
    capture->queue = dispatch_queue_create("deskpane.test.audio.timeout", DISPATCH_QUEUE_SERIAL);
    capture->callbacks.ctx = rec;
    capture->callbacks.on_event = dp_record_audio_event;
    capture->audioOutput = 1;
    capture->started = NO;
    capture->audioStartTimeoutNs = 40ull * NSEC_PER_MSEC;
    capture->audioMaxConfigRetries = 3;
    atomic_store(&capture->desiredFps, 60);

    __block uint64_t gen1Config = 0;
    __block uint64_t gen2Config = 0;
    capture->configSubmitHook = ^(uint64_t configGen, uint32_t fps, uint64_t audioGen, BOOL ready) {
        (void)fps;
        if (ready && audioGen == 1) gen1Config = configGen;
        if (ready && audioGen == 2) gen2Config = configGen;
        // Intentionally invoke no completion callback here to simulate a hung stream update.
    };

    __block uint64_t initialDeadline = 0;
    dispatch_sync(capture->queue, ^{
        [capture applyAudio:1 requested:YES authorized:YES];
        initialDeadline = capture->audioStartDeadlineUs;
    });
    if (initialDeadline == 0 || gen1Config == 0) {
        dispatch_sync(capture->queue, ^{ [capture shutdownLocked]; });
        return 1;
    }

    // Continuous FPS overwrites while waiting must never renew the deadline.
    for (uint32_t fps = 20; fps <= 35; fps += 5) {
        dp_capture_set_fps((__bridge void *)capture, fps);
        usleep(5000);
    }
    __block BOOL deadlineUnchanged = NO;
    dispatch_sync(capture->queue, ^{
        deadlineUnchanged = (capture->audioStartDeadlineUs == initialDeadline || capture->audioSettled);
    });
    if (!deadlineUnchanged) {
        dispatch_sync(capture->queue, ^{ [capture shutdownLocked]; });
        return 2;
    }

    // Wait for the per-registration timer to settle generation 1.
    if (dispatch_semaphore_wait(rec->signal, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(500ull * NSEC_PER_MSEC))) != 0) {
        dispatch_sync(capture->queue, ^{ [capture shutdownLocked]; });
        return 3;
    }

    __block int result = 0;
    dispatch_sync(capture->queue, ^{
        if (rec->failed != 1 || rec->ready != 0 || rec->last_failed_generation != 1) {
            result = 4;
            return;
        }
        if (capture->captureAudio != 0 || !capture->audioSettled || capture->audioStartTimer != nil
            || capture->audioStartDeadlineUs != 0 || capture->audioConfigRetries != 0) {
            result = 5;
            return;
        }
        // Late config success, late config error, and late start completion for generation 1 are ignored.
        capture->started = YES;
        [capture handleConfigCompletionForGeneration:gen1Config fps:60 audioGeneration:1 announceAudioReady:YES error:NO nowUs:dp_now_us()];
        [capture handleConfigCompletionForGeneration:gen1Config fps:60 audioGeneration:1 announceAudioReady:YES error:YES nowUs:dp_now_us()];
        [capture announceAudioReadyIfReady:1];
        if (rec->failed != 1 || rec->ready != 0) {
            result = 6;
            return;
        }

        // Start replacement registration 2; stale generation 1 timeout/disable/callbacks cannot affect it.
        capture->audioStartTimeoutNs = 60ull * NSEC_PER_MSEC;
        [capture applyAudio:2 requested:YES authorized:YES];
        if (capture->audioGeneration != 2 || !capture->captureAudio || capture->audioSettled || gen2Config == 0) {
            result = 7;
            return;
        }
        [capture handleAudioStartTimeout:1];
        [capture applyAudio:1 requested:NO authorized:YES];
        [capture handleConfigCompletionForGeneration:gen1Config fps:60 audioGeneration:1 announceAudioReady:YES error:YES nowUs:dp_now_us()];
        if (capture->audioGeneration != 2 || !capture->captureAudio || capture->audioSettled || rec->failed != 1) {
            result = 8;
            return;
        }
        // Completing generation 2 announces ready once and cancels its timer.
        [capture handleConfigCompletionForGeneration:gen2Config fps:60 audioGeneration:2 announceAudioReady:YES error:NO nowUs:dp_now_us()];
        if (rec->ready != 1 || rec->last_ready_generation != 2 || rec->failed != 1
            || !capture->audioSettled || capture->audioStartTimer != nil || capture->audioStartDeadlineUs != 0) {
            result = 9;
            return;
        }
    });
    if (result != 0) {
        dispatch_sync(capture->queue, ^{ [capture shutdownLocked]; });
        return result;
    }

    // Past generation 2's original 60 ms deadline, its cancelled timer must never fire.
    usleep(90000);
    dispatch_sync(capture->queue, ^{
        if (rec->failed != 1 || rec->ready != 1) {
            result = 10;
        }
        [capture shutdownLocked];
    });
    return result;
}

int dp_test_audio_plan(void) {
    DpAudioPlan late = {.requested = 1, .exclusion = 1, .stream = 1, .output = 0};
    dp_plan_audio(&late);
    if (!late.add_output || !late.announce_ready || !late.capture_audio || !late.update_config) {
        return 1;
    }
    DpAudioPlan early = {.requested = 1, .exclusion = 1, .stream = 0, .output = 0};
    dp_plan_audio(&early);
    if (early.add_output || early.announce_ready || early.update_config || !early.capture_audio) {
        return 2;
    }
    DpAudioPlan again = {.requested = 1, .exclusion = 1, .stream = 1, .output = 1};
    dp_plan_audio(&again);
    if (again.add_output || !again.announce_ready || !again.update_config) {
        return 3;
    }
    DpAudioPlan off = {.requested = 0, .exclusion = 1, .stream = 1, .output = 1};
    dp_plan_audio(&off);
    if (off.capture_audio || off.announce_ready || off.add_output || !off.update_config) {
        return 4;
    }
    DpAudioPlan missing = {.requested = 1, .exclusion = 0, .stream = 1, .output = 0};
    dp_plan_audio(&missing);
    if (missing.capture_audio || missing.add_output || missing.announce_ready) {
        return 5;
    }
    return 0;
}

int dp_current_pointer(double *x, double *y) {
    if (x == NULL || y == NULL) {
        return 1;
    }
    CGEventRef event = CGEventCreate(NULL);
    if (event == NULL) {
        return 1;
    }
    CGPoint point = CGEventGetLocation(event);
    CFRelease(event);
    *x = point.x;
    *y = point.y;
    return 0;
}

static void dp_record_error(void *ctx, int32_t code, const char *message, uint64_t generation) {
    (void)message;
    (void)generation;
    *(int *)ctx = code;
}

// Synthetic pixels only. No SCStream or TCC request is created by these probes.
int dp_test_timestamp_monotonic(void) {
    int event = 0;
    DpCapture *capture = [DpCapture new];
    capture->callbacks.ctx = &event;
    capture->callbacks.on_event = dp_record_error;
    capture->width = 640;
    capture->height = 400;
    CVPixelBufferRef buffer = dp_solid_nv12(640, 400, 92, NO);
    if (!buffer) return 1;
    int result = 0;
    uint32_t rates[] = {15, 15, 15, 60, 60, 0};
    int64_t ticks[] = {6000, 12000, 18000, 19500, 21000, 22500};
    for (int i = 0; i < 6; i++) {
        atomic_store(&capture->fps, rates[i]);
        [capture encodeBuffer:buffer force:i == 4 reused:i == 4];
        if (event != 0 || capture->next_pts != ticks[i]) {
            result = 2;
            break;
        }
    }
    if (!result) {
        VTCompressionSessionInvalidate(capture->encoder);
        [capture encodeBuffer:buffer force:YES reused:YES];
        if (event != kDpFailed || capture->lastFrame || capture->sawPicture) result = 3;
    }
    [capture shutdownLocked];
    CVPixelBufferRelease(buffer);
    return result;
}

int dp_test_audio_gating(void *ctx, DpEventFn notify, int registration_failure, uint64_t generation) {
    DpCapture *capture = [DpCapture new];
    capture->callbacks.ctx = ctx;
    capture->callbacks.on_event = notify;
    capture->captureAudio = 1;
    capture->audioGeneration = generation;
    if (registration_failure) {
        // No stream to attach to, exactly the initial registration failure path.
        return [capture registerAudioOutput:generation] || capture->captureAudio;
    }
    [capture handleSample:NULL ofType:SCStreamOutputTypeAudio authorized:NO];
    return capture->captureAudio || [capture acceptAccess:YES];
}
