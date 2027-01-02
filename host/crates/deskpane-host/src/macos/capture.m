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

static BOOL dp_audio_ready_now(BOOL started, BOOL configured, BOOL capture_audio, BOOL announced, BOOL generation_matches, BOOL live) {
    return live && started && configured && capture_audio && !announced && generation_matches;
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

- (BOOL)acceptAccess:(BOOL)authorized {
    if (atomic_load(&self->stopped) || atomic_load(&self->revoked) || self->callbacks.ctx == NULL) {
        return NO;
    }
    if (authorized) {
        return YES;
    }
    atomic_store(&self->revoked, 1);
    self->captureAudio = 0;
    [self losePicture];
    [self emit:kDpPermission message:"screen-recording-revoked"];
    [self->stream stopCaptureWithCompletionHandler:nil];
    return NO;
}

- (BOOL)checkConsole {
    if (dp_own_console()) return YES;
    if (!atomic_exchange(&self->revoked, 1)) {
        self->captureAudio = 0;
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
    self->captureAudio = 0;
    [self emit:kDpAudioFailed message:"audio-output-failed" generation:generation];
    return NO;
}

// Both readiness conditions land on this queue from different completions
// (startCapture and updateConfiguration), in either order. Announce only
// once both hold, for the registration still current, never after a stop
// or revocation.
- (void)announceAudioReadyIfReady:(uint64_t)generation {
    if (!dp_audio_ready_now(self->started, self->audioConfigured, self->captureAudio,
                            self->audioReadyAnnounced, generation == self->audioGeneration,
                            !atomic_load(&self->stopped) && !atomic_load(&self->revoked))) {
        return;
    }
    self->audioReadyAnnounced = YES;
    [self emit:kDpAudioReady message:"audio-ready" generation:generation];
}

// The single path through which every full-stream configuration
// update flows, whether the change is the rate or the audio plan.
// Each submission takes the next config generation on the capture
// queue; a completion applies its effects only if it is still the
// newest submission and the capture is alive. An audio update
// therefore cannot clobber an in-flight rate change (or vice versa),
// and the final applied rate always matches the final confirmation.
- (void)updateStreamConfigurationWithFps:(uint32_t)fps audioGeneration:(uint64_t)audioGeneration announceAudioReady:(BOOL)ready {
    if (self->stream == nil || atomic_load(&self->stopped) || atomic_load(&self->revoked)) {
        return;
    }
    uint64_t generation = ++self->configGeneration;
    __weak DpCapture *weakSelf = self;
    [self->stream updateConfiguration:[self streamConfigurationForRate:fps] completionHandler:^(NSError *error) {
        DpCapture *strong = weakSelf;
        if (strong == nil) {
            return;
        }
        dispatch_async(strong->queue, ^{
            BOOL live = !atomic_load(&strong->stopped) && !atomic_load(&strong->revoked);
            if (error != nil) {
                if (ready && live && audioGeneration == strong->audioGeneration) {
                    if (generation == strong->configGeneration) {
                        strong->captureAudio = 0;
                        [strong emit:kDpAudioFailed message:"audio-output-failed" generation:audioGeneration];
                    } else {
                        // Superseded before failing: retry against the
                        // newest desired rate so the registration still
                        // converges to one success or failure.
                        [strong updateStreamConfigurationWithFps:atomic_load(&strong->desiredFps) audioGeneration:audioGeneration announceAudioReady:YES];
                    }
                }
                return;
            }
            // A successful completion applies its rate even if a newer
            // submission has since been made, provided no newer update
            // has already succeeded; a later failure must not erase a
            // rate the stream actually adopted.
            if (dp_fps_apply_valid(generation, strong->appliedGeneration, live, YES)) {
                strong->appliedGeneration = generation;
                atomic_store(&strong->fps, fps);
                if (strong->encoder != NULL) {
                    int32_t rate = (int32_t)fps;
                    CFNumberRef n = CFNumberCreate(NULL, kCFNumberSInt32Type, &rate);
                    VTSessionSetProperty(strong->encoder, kVTCompressionPropertyKey_ExpectedFrameRate, n);
                    CFRelease(n);
                }
                if (fps != strong->confirmedFps) {
                    strong->confirmedFps = fps;
                    char text[16];
                    snprintf(text, sizeof(text), "%u", fps);
                    [strong emit:kDpFpsConfirmed message:text generation:0];
                }
            }
            // Audio state is independent of the rate application order.
            if (ready && audioGeneration == strong->audioGeneration) {
                strong->audioConfigured = ready && strong->audioOutput;
                [strong announceAudioReadyIfReady:audioGeneration];
            }
        });
    }];
}

- (void)applyAudio:(uint64_t)generation requested:(BOOL)requested {
    self->audioGeneration = generation;
    self->audioReadyAnnounced = NO;
    if (requested && ![self acceptAccess:CGPreflightScreenCaptureAccess()]) {
        return;
    }
    DpAudioPlan plan = {0};
    plan.requested = requested ? 1 : 0;
    plan.exclusion = dp_audio_exclusion_available();
    plan.stream = self->stream != nil;
    plan.output = self->audioOutput;
    dp_plan_audio(&plan);
    self->audioConfigured = NO;
    if (plan.add_output && ![self registerAudioOutput:generation]) {
        return;
    }
    self->captureAudio = plan.capture_audio ? 1 : 0;
    if (!plan.update_config || self->stream == nil) {
        return;
    }
    BOOL ready = plan.announce_ready;
    [self updateStreamConfigurationWithFps:atomic_load(&self->desiredFps) audioGeneration:generation announceAudioReady:ready];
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
    if (!CGPreflightScreenCaptureAccess()) {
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
        audio = self->captureAudio;
    }
    NSError *addError = nil;
    SCStream *created = [[SCStream alloc] initWithFilter:filter configuration:config delegate:self];
    if (![created addStreamOutput:self type:SCStreamOutputTypeScreen sampleHandlerQueue:self->queue error:&addError]) {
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
        if (strong->stream == NULL) {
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
        BOOL started = NO, configured = NO, capture_audio = YES, announced = NO;
        int ready = 0;
        for (int step = 0; step < 2; step++) {
            BOOL is_config = config_first ? step == 0 : step == 1;
            if (is_config) configured = YES; else started = YES;
            if (dp_audio_ready_now(started, configured, capture_audio, announced, YES, YES)) {
                announced = YES;
                ready++;
            }
        }
        if (ready != 1) return 1;
    }
    // A replacement registration arriving between the completions keeps the
    // old generation from announcing, and announces exactly once itself.
    {
        BOOL started = YES, configured = NO, capture_audio = YES, announced = NO;
        uint64_t current = 1;
        if (dp_audio_ready_now(started, configured, capture_audio, announced, 0 == current, YES)) return 2;
        current = 2;
        announced = NO;
        configured = YES;
        if (!dp_audio_ready_now(started, configured, capture_audio, announced, 2 == current, YES)) return 3;
    }
    // Failure, stop and revocation paths never announce.
    if (dp_audio_ready_now(YES, NO, YES, NO, YES, YES)) return 4;
    if (dp_audio_ready_now(YES, YES, NO, NO, YES, YES)) return 5;

    if (dp_audio_ready_now(YES, YES, YES, NO, YES, NO)) return 7;
    return 0;
}

typedef struct { int ready; uint64_t last_generation; } DpReadyRecord;
static void dp_record_ready(void *ctx, int32_t code, const char *message, uint64_t generation) {
    (void)message;
    if (code == kDpAudioReady) {
        DpReadyRecord *record = ctx;
        record->ready++;
        record->last_generation = generation;
    }
}

// Exercises the production announce method on a real capture instance
// with actual generations: build at 0, register 1 during startup,
// configuration first, then start. The stale build generation must not
// announce; the current one announces exactly once.
int dp_test_audio_ready_generations(void) {
    DpReadyRecord record = {0, 0};
    DpCapture *capture = [DpCapture new];
    capture->callbacks.ctx = &record;
    capture->callbacks.on_event = dp_record_ready;
    int *ready = &record.ready;
    uint64_t *last_generation = &record.last_generation;
    capture->captureAudio = 1;
    capture->audioOutput = 1;
    capture->audioGeneration = 0;
    capture->audioGeneration = 1;
    capture->audioReadyAnnounced = NO;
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
    capture->audioConfigured = YES;
    [capture announceAudioReadyIfReady:1];
    if (*ready != 1) return 5;
    [capture announceAudioReadyIfReady:2];
    if (*ready != 2 || *last_generation != 2) return 6;
    atomic_store(&capture->stopped, 1);
    capture->audioGeneration = 3;
    capture->audioReadyAnnounced = NO;
    [capture announceAudioReadyIfReady:3];
    if (*ready != 2) return 7;
    return 0;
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
