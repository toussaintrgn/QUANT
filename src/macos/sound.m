// Core Audio devices, streams and per-app volume for the macOS build.
//
// Sound of other apps is read through process taps (macOS 14.2). The tap API is
// looked up at run time, so QUANT still starts on older systems. Every tap and
// aggregate device is private to this process: when QUANT ends, macOS removes
// them and the apps play normally again.
#import <CoreAudio/CATapDescription.h>
#import <CoreAudio/CoreAudio.h>
#import <Foundation/Foundation.h>
#include <dlfcn.h>
#include <stdatomic.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

enum { QuantTooOld = -1, QuantNoDevice = -2, QuantDenied = -3 };
enum { KindInput = 0, KindSystem = 1, KindOutput = 2, KindApp = 3 };

typedef void (*InputProc)(void *ctx, const float *data, uint32_t frames, uint32_t channels, double rate);
typedef void (*OutputProc)(void *ctx, float *mono, uint32_t frames, double rate);

typedef struct {
    int kind;
    AudioObjectID device, tap, aggregate;
    AudioDeviceIOProcID proc;
    InputProc input;
    OutputProc output;
    void *ctx;
    _Atomic double rate;
    _Atomic float gain;
    float shown;
    float mono[8192];
} Stream;

// ---------------------------------------------------------------------------
// Properties

static AudioObjectPropertyAddress address(UInt32 selector, UInt32 scope, UInt32 element) {
    return (AudioObjectPropertyAddress){selector, scope, element};
}
static AudioObjectPropertyAddress global(UInt32 selector) {
    return address(selector, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain);
}

static NSString *text(AudioObjectID object, UInt32 selector) {
    AudioObjectPropertyAddress a = global(selector);
    CFStringRef value = NULL;
    UInt32 size = sizeof value;
    if (AudioObjectGetPropertyData(object, &a, 0, NULL, &size, &value) || !value)
        return nil;
    return CFBridgingRelease(value);
}

static UInt32 number(AudioObjectID object, UInt32 selector) {
    AudioObjectPropertyAddress a = global(selector);
    UInt32 value = 0, size = sizeof value;
    return AudioObjectGetPropertyData(object, &a, 0, NULL, &size, &value) ? 0 : value;
}

static NSArray<NSNumber *> *objects(UInt32 selector) {
    AudioObjectPropertyAddress a = global(selector);
    UInt32 size = 0;
    if (AudioObjectGetPropertyDataSize(kAudioObjectSystemObject, &a, 0, NULL, &size) || !size)
        return @[];
    AudioObjectID *ids = malloc(size);
    NSMutableArray *out = [NSMutableArray array];
    if (!AudioObjectGetPropertyData(kAudioObjectSystemObject, &a, 0, NULL, &size, ids))
        for (UInt32 i = 0; i < size / sizeof *ids; i++)
            [out addObject:@(ids[i])];
    free(ids);
    return out;
}

static double sample_rate(AudioObjectID device) {
    AudioObjectPropertyAddress a = global(kAudioDevicePropertyNominalSampleRate);
    Float64 value = 0;
    UInt32 size = sizeof value;
    if (AudioObjectGetPropertyData(device, &a, 0, NULL, &size, &value) || value < 1000)
        return 48000;
    return value;
}

static UInt32 scope_of(int input) {
    return input ? kAudioObjectPropertyScopeInput : kAudioObjectPropertyScopeOutput;
}

static BOOL has_streams(AudioObjectID device, int input) {
    AudioObjectPropertyAddress a =
        address(kAudioDevicePropertyStreams, scope_of(input), kAudioObjectPropertyElementMain);
    UInt32 size = 0;
    return !AudioObjectGetPropertyDataSize(device, &a, 0, NULL, &size) && size > 0;
}

static AudioObjectID default_device(int input) {
    return number(kAudioObjectSystemObject, input ? kAudioHardwarePropertyDefaultInputDevice
                                                  : kAudioHardwarePropertyDefaultOutputDevice);
}

static AudioObjectID find_device(const char *uid, int input) {
    if (!uid || !*uid)
        return default_device(input);
    NSString *wanted = @(uid);
    for (NSNumber *n in objects(kAudioHardwarePropertyDevices))
        if ([text(n.unsignedIntValue, kAudioDevicePropertyDeviceUID) isEqual:wanted])
            return n.unsignedIntValue;
    return kAudioObjectUnknown;
}

// The main element when the device has one, otherwise its first two channels.
static int elements(AudioObjectID device, UInt32 selector, int input, UInt32 out[2]) {
    int count = 0;
    for (UInt32 e = 0; e <= 2 && count < 2; e++) {
        AudioObjectPropertyAddress a = address(selector, scope_of(input), e);
        Boolean writable = false;
        if (!AudioObjectHasProperty(device, &a) || AudioObjectIsPropertySettable(device, &a, &writable) ||
            !writable)
            continue;
        out[count++] = e;
        if (e == 0)
            break;
    }
    return count;
}

// Volume from 0 to 1, or -1 when the device has no volume control.
static float volume(AudioObjectID device, int input) {
    UInt32 found[2];
    int count = elements(device, kAudioDevicePropertyVolumeScalar, input, found);
    float top = -1;
    for (int i = 0; i < count; i++) {
        AudioObjectPropertyAddress a = address(kAudioDevicePropertyVolumeScalar, scope_of(input), found[i]);
        Float32 value = 0;
        UInt32 size = sizeof value;
        if (!AudioObjectGetPropertyData(device, &a, 0, NULL, &size, &value) && value > top)
            top = value;
    }
    return top;
}

// 1 or 0, or -1 when the device has no mute switch.
static int muted(AudioObjectID device, int input) {
    UInt32 found[2];
    if (!elements(device, kAudioDevicePropertyMute, input, found))
        return -1;
    AudioObjectPropertyAddress a = address(kAudioDevicePropertyMute, scope_of(input), found[0]);
    UInt32 value = 0, size = sizeof value;
    return AudioObjectGetPropertyData(device, &a, 0, NULL, &size, &value) ? -1 : value != 0;
}

int quant_audio_set_volume(const char *uid, int input, float value) {
    AudioObjectID device = find_device(uid, input);
    UInt32 found[2];
    int count = elements(device, kAudioDevicePropertyVolumeScalar, input, found);
    if (!count)
        return QuantNoDevice;
    OSStatus status = 0;
    for (int i = 0; i < count; i++) {
        AudioObjectPropertyAddress a = address(kAudioDevicePropertyVolumeScalar, scope_of(input), found[i]);
        Float32 v = value;
        OSStatus s = AudioObjectSetPropertyData(device, &a, 0, NULL, sizeof v, &v);
        if (s)
            status = s;
    }
    return status;
}

int quant_audio_set_mute(const char *uid, int input, int on) {
    AudioObjectID device = find_device(uid, input);
    UInt32 found[2];
    int count = elements(device, kAudioDevicePropertyMute, input, found);
    if (!count)
        return QuantNoDevice;
    OSStatus status = 0;
    for (int i = 0; i < count; i++) {
        AudioObjectPropertyAddress a = address(kAudioDevicePropertyMute, scope_of(input), found[i]);
        UInt32 v = on != 0;
        OSStatus s = AudioObjectSetPropertyData(device, &a, 0, NULL, sizeof v, &v);
        if (s)
            status = s;
    }
    return status;
}

// ---------------------------------------------------------------------------
// Apps

// Browsers play from helper processes; macOS knows which app they belong to.
static pid_t owner(pid_t pid) {
    static pid_t (*responsible)(pid_t);
    static dispatch_once_t once;
    dispatch_once(&once, ^{
      responsible = dlsym(RTLD_DEFAULT, "responsibility_get_pid_responsible_for_pid");
    });
    pid_t found = responsible ? responsible(pid) : pid;
    return found > 0 ? found : pid;
}

static NSArray<NSNumber *> *processes(pid_t app) {
    NSMutableArray *out = [NSMutableArray array];
    for (NSNumber *n in objects(kAudioHardwarePropertyProcessObjectList)) {
        pid_t pid = (pid_t)number(n.unsignedIntValue, kAudioProcessPropertyPID);
        if (pid > 0 && pid != getpid() && owner(pid) == app)
            [out addObject:n];
    }
    return [out sortedArrayUsingSelector:@selector(compare:)];
}

static NSArray *devices(int input) {
    NSMutableArray *out = [NSMutableArray array];
    for (NSNumber *n in objects(kAudioHardwarePropertyDevices)) {
        AudioObjectID device = n.unsignedIntValue;
        NSString *uid = text(device, kAudioDevicePropertyDeviceUID);
        if (!uid || [uid hasPrefix:@"quant-"] || !has_streams(device, input))
            continue;
        [out addObject:@{
            @"id" : uid,
            @"name" : text(device, kAudioObjectPropertyName) ?: uid,
            @"volume" : @(volume(device, input)),
            @"muted" : @(muted(device, input)),
        }];
    }
    return out;
}

// JSON with the devices and the apps that play sound. Freed by the caller.
char *quant_audio_list(void) {
    @autoreleasepool {
        NSMutableDictionary *apps = [NSMutableDictionary dictionary];
        for (NSNumber *n in objects(kAudioHardwarePropertyProcessObjectList)) {
            AudioObjectID object = n.unsignedIntValue;
            pid_t pid = (pid_t)number(object, kAudioProcessPropertyPID);
            if (pid <= 0 || pid == getpid())
                continue;
            NSString *key = @(owner(pid)).stringValue;
            BOOL playing = number(object, kAudioProcessPropertyIsRunningOutput) != 0;
            apps[key] = @{
                @"playing" : @(playing || [apps[key][@"playing"] boolValue]),
                @"bundle" : text(object, kAudioProcessPropertyBundleID) ?: @"",
            };
        }
        NSDictionary *all = @{
            @"outputs" : devices(0),
            @"inputs" : devices(1),
            @"input" : text(default_device(1), kAudioDevicePropertyDeviceUID) ?: @"",
            @"apps" : apps,
        };
        NSData *data = [NSJSONSerialization dataWithJSONObject:all options:0 error:nil];
        if (!data)
            return NULL;
        char *out = malloc(data.length + 1);
        memcpy(out, data.bytes, data.length);
        out[data.length] = 0;
        return out;
    }
}

// ---------------------------------------------------------------------------
// Streams

static OSStatus io(AudioObjectID device, const AudioTimeStamp *now, const AudioBufferList *in,
                   const AudioTimeStamp *inTime, AudioBufferList *out, const AudioTimeStamp *outTime,
                   void *context) {
    Stream *s = context;
    double rate = atomic_load_explicit(&s->rate, memory_order_relaxed);
    if (s->kind == KindInput || s->kind == KindSystem) {
        // Taps come after the inputs of the device that drives the clock.
        if (!in || !in->mNumberBuffers)
            return 0;
        const AudioBuffer *b = &in->mBuffers[s->kind == KindSystem ? in->mNumberBuffers - 1 : 0];
        if (b->mData && b->mNumberChannels)
            s->input(s->ctx, b->mData, b->mDataByteSize / 4 / b->mNumberChannels, b->mNumberChannels, rate);
        return 0;
    }
    if (!out || !out->mNumberBuffers)
        return 0;
    UInt32 total = 0;
    for (UInt32 i = 0; i < out->mNumberBuffers; i++)
        total += out->mBuffers[i].mNumberChannels;
    const AudioBuffer *tap = NULL;
    float from = s->shown, to = from, step = 0;
    UInt32 length = 0;
    if (out->mBuffers[0].mNumberChannels)
        length = out->mBuffers[0].mDataByteSize / 4 / out->mBuffers[0].mNumberChannels;
    if (s->kind == KindApp) {
        if (in && in->mNumberBuffers)
            tap = &in->mBuffers[in->mNumberBuffers - 1];
        if (!tap || !tap->mData || !tap->mNumberChannels)
            return 0;
        // Ramp to the new volume over one buffer, so it does not click.
        to = atomic_load_explicit(&s->gain, memory_order_relaxed);
        step = length ? (to - from) / length : 0;
        s->shown = to;
    } else {
        if (length > 8192)
            length = 8192;
        s->output(s->ctx, s->mono, length, rate);
    }
    UInt32 first = 0;
    for (UInt32 i = 0; i < out->mNumberBuffers; i++) {
        AudioBuffer *b = &out->mBuffers[i];
        UInt32 channels = b->mNumberChannels;
        float *data = b->mData;
        if (!data || !channels)
            continue;
        UInt32 frames = b->mDataByteSize / 4 / channels;
        for (UInt32 f = 0; f < frames; f++) {
            for (UInt32 c = 0; c < channels; c++) {
                float x = 0;
                if (first + c < 2) {
                    if (!tap) {
                        x = f < length ? s->mono[f] : 0;
                    } else if (f < tap->mDataByteSize / 4 / tap->mNumberChannels) {
                        const float *t = (const float *)tap->mData + f * tap->mNumberChannels;
                        UInt32 last = tap->mNumberChannels - 1;
                        x = total == 1 ? (t[0] + t[last > 0 ? 1 : 0]) / 2
                                       : t[first + c > last ? last : first + c];
                        x *= from + step * f;
                        x = x > 1 ? 1 : x < -1 ? -1 : x;
                    }
                }
                data[f * channels + c] = x;
            }
        }
        first += channels;
    }
    return 0;
}

static OSStatus rate_changed(AudioObjectID device, UInt32 count, const AudioObjectPropertyAddress *a,
                             void *context) {
    atomic_store(&((Stream *)context)->rate, sample_rate(device));
    return 0;
}

static void close_stream(Stream *s) {
    AudioObjectPropertyAddress a = global(kAudioDevicePropertyNominalSampleRate);
    if (s->proc) {
        AudioDeviceStop(s->device, s->proc);
        AudioDeviceDestroyIOProcID(s->device, s->proc);
        AudioObjectRemovePropertyListener(s->device, &a, rate_changed, s);
    }
    if (s->aggregate)
        AudioHardwareDestroyAggregateDevice(s->aggregate);
    if (s->tap) {
        OSStatus (*destroy)(AudioObjectID) = dlsym(RTLD_DEFAULT, "AudioHardwareDestroyProcessTap");
        if (destroy)
            destroy(s->tap);
    }
    free(s);
}

// macOS gives silence instead of an error when recording sound was refused.
static BOOL refused(void) {
    static int (*preflight)(CFStringRef, CFDictionaryRef);
    static dispatch_once_t once;
    dispatch_once(&once, ^{
      void *lib = dlopen("/System/Library/PrivateFrameworks/TCC.framework/TCC", RTLD_LAZY);
      if (lib)
          preflight = dlsym(lib, "TCCAccessPreflight");
    });
    return preflight && preflight(CFSTR("kTCCServiceAudioCapture"), NULL) == 1;
}

static int add_tap(Stream *s, NSArray<NSNumber *> *list, BOOL everything) {
    OSStatus (*create)(CATapDescription *, AudioObjectID *) =
        dlsym(RTLD_DEFAULT, "AudioHardwareCreateProcessTap");
    Class type = NSClassFromString(@"CATapDescription");
    if (!create || !type)
        return QuantTooOld;
    if (refused())
        return QuantDenied;
    NSString *output = text(default_device(0), kAudioDevicePropertyDeviceUID);
    if (!output)
        return QuantNoDevice;
    CATapDescription *d = everything ? [[type alloc] initStereoGlobalTapButExcludeProcesses:list]
                                     : [[type alloc] initStereoMixdownOfProcesses:list];
    d.name = @"QUANT";
    d.privateTap = YES;
    // An app is only silenced while QUANT plays it at another volume.
    d.muteBehavior = everything ? CATapUnmuted : CATapMutedWhenTapped;
    OSStatus status = create(d, &s->tap);
    if (status)
        return status;
    NSDictionary *aggregate = @{
        @kAudioAggregateDeviceNameKey : @"QUANT",
        @kAudioAggregateDeviceUIDKey : [@"quant-" stringByAppendingString:NSUUID.UUID.UUIDString],
        @kAudioAggregateDeviceMainSubDeviceKey : output,
        @kAudioAggregateDeviceIsPrivateKey : @YES,
        @kAudioAggregateDeviceIsStackedKey : @NO,
        @kAudioAggregateDeviceTapAutoStartKey : @NO,
        @kAudioAggregateDeviceSubDeviceListKey : @[
            @{@kAudioSubDeviceUIDKey : output}
        ],
        @kAudioAggregateDeviceTapListKey : @[
            @{@kAudioSubTapUIDKey : d.UUID.UUIDString,
              @kAudioSubTapDriftCompensationKey : @YES}
        ],
    };
    status = AudioHardwareCreateAggregateDevice((__bridge CFDictionaryRef)aggregate, &s->aggregate);
    s->device = s->aggregate;
    return status;
}

static int start(Stream *s) {
    AudioObjectPropertyAddress a = global(kAudioDevicePropertyNominalSampleRate);
    atomic_store(&s->rate, sample_rate(s->device));
    OSStatus status = AudioDeviceCreateIOProcID(s->device, io, s, &s->proc);
    if (status)
        return status;
    AudioObjectAddPropertyListener(s->device, &a, rate_changed, s);
    return AudioDeviceStart(s->device, s->proc);
}

// Own sound is left out, so the phone never hears QUANT itself.
static NSArray<NSNumber *> *own_process(void) {
    for (NSNumber *n in objects(kAudioHardwarePropertyProcessObjectList))
        if ((pid_t)number(n.unsignedIntValue, kAudioProcessPropertyPID) == getpid())
            return @[ n ];
    return @[];
}

void *quant_audio_open(const char *uid, int kind, InputProc input, OutputProc output, void *ctx,
                       int *status) {
    @autoreleasepool {
        Stream *s = calloc(1, sizeof *s);
        s->kind = kind;
        s->input = input;
        s->output = output;
        s->ctx = ctx;
        if (kind == KindSystem) {
            *status = add_tap(s, own_process(), YES);
        } else {
            s->device = find_device(uid, kind == KindInput);
            *status = s->device ? 0 : QuantNoDevice;
        }
        if (!*status)
            *status = start(s);
        if (!*status)
            return s;
        close_stream(s);
        return NULL;
    }
}

void quant_audio_close(void *stream) {
    if (stream)
        @autoreleasepool {
            close_stream(stream);
        }
}

// ---------------------------------------------------------------------------
// Volume of one app. Everything below runs on one queue.

@interface QuantApp : NSObject {
  @public
    Stream *stream;
    float gain;
    int status;
    NSArray<NSNumber *> *list;
    AudioObjectID output;
}
@end
@implementation QuantApp
@end

static NSMutableDictionary<NSNumber *, QuantApp *> *changed_apps;

static void stop_app(QuantApp *app) {
    if (app->stream)
        close_stream(app->stream);
    app->stream = NULL;
}

static void refresh_app(pid_t pid, QuantApp *app) {
    NSArray *list = processes(pid);
    AudioObjectID output = default_device(0);
    if (app->stream && app->output == output && [app->list isEqual:list]) {
        atomic_store(&app->stream->gain, app->gain);
        return;
    }
    stop_app(app);
    app->list = list;
    app->output = output;
    app->status = 0;
    if (!list.count)
        return;
    Stream *s = calloc(1, sizeof *s);
    s->kind = KindApp;
    s->shown = app->gain;
    atomic_store(&s->gain, app->gain);
    app->status = add_tap(s, list, NO);
    if (!app->status)
        app->status = start(s);
    if (app->status)
        close_stream(s);
    else
        app->stream = s;
}

static dispatch_queue_t apps_queue(void) {
    static dispatch_queue_t queue;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
      queue = dispatch_queue_create("quant.apps", DISPATCH_QUEUE_SERIAL);
      changed_apps = [NSMutableDictionary dictionary];
      // Follow new helper processes and a changed output device.
      for (NSNumber *n in
           @[ @(kAudioHardwarePropertyProcessObjectList), @(kAudioHardwarePropertyDefaultOutputDevice) ]) {
          AudioObjectPropertyAddress a = global(n.unsignedIntValue);
          AudioObjectAddPropertyListenerBlock(kAudioObjectSystemObject, &a, queue,
                                              ^(UInt32 count, const AudioObjectPropertyAddress *which) {
                                                @autoreleasepool {
                                                    for (NSNumber *pid in changed_apps.allKeys)
                                                        refresh_app(pid.intValue, changed_apps[pid]);
                                                }
                                              });
      }
    });
    return queue;
}

// A gain of exactly 1 gives the app back to macOS.
int quant_audio_app(int pid, float gain) {
    __block int status = 0;
    dispatch_sync(apps_queue(), ^{
      @autoreleasepool {
          QuantApp *app = changed_apps[@(pid)];
          if (gain == 1) {
              if (app)
                  stop_app(app);
              [changed_apps removeObjectForKey:@(pid)];
              return;
          }
          if (!app)
              app = [QuantApp new];
          app->gain = gain;
          refresh_app(pid, app);
          status = app->status;
          if (status)
              [changed_apps removeObjectForKey:@(pid)];
          else
              changed_apps[@(pid)] = app;
      }
    });
    return status;
}
