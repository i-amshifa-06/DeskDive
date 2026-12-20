#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>

typedef void (^CaptureCompletion)(CGImageRef, NSError *);

enum {
    CaptureSuccess,
    CaptureLateImage,
    CaptureLateSignal,
    CaptureDisplayError,
    CaptureHidePanel,
    CaptureMissingPanel,
};

// Keep in sync with CaptureStats in screen.rs.
typedef struct {
    uint32_t lookups, starts, excluded[2], completed, late, failure;
} CaptureStats;

typedef struct {
    CaptureStats *stats;
    const CGImageRef *images;
    CaptureCompletion callbacks[2];
    dispatch_time_t now;
    uint32_t scenario;
    uint32_t delivered;
} Fixture;

static _Thread_local Fixture *fixture;
static const dispatch_time_t start = NSEC_PER_SEC;
static const dispatch_time_t onTime = 2500 * NSEC_PER_MSEC;
static const dispatch_time_t late = 3500 * NSEC_PER_MSEC;

@interface FixtureDisplay : NSObject
@property uint32_t displayID;
@end
@implementation FixtureDisplay
@end

@interface FixtureWindow : NSObject
@property uint32_t windowID;
@end
@implementation FixtureWindow
@end

@interface FixtureContent : NSObject
@property NSArray<FixtureDisplay *> *displays;
@property NSArray<FixtureWindow *> *windows;
@end
@implementation FixtureContent
+ (void)getShareableContentExcludingDesktopWindows:(BOOL)exclude onScreenWindowsOnly:(BOOL)onScreen
    completionHandler:(void (^)(FixtureContent *, NSError *))handler {
    ++fixture->stats->lookups;
    fixture->now += 2 * NSEC_PER_SEC;
    FixtureContent *content = [FixtureContent new];
    FixtureDisplay *left = [FixtureDisplay new], *right = [FixtureDisplay new];
    left.displayID = 1;
    right.displayID = 2;
    content.displays = @[right, left];
    FixtureWindow *canvas = [FixtureWindow new], *pill = [FixtureWindow new];
    FixtureWindow *other = [FixtureWindow new];
    canvas.windowID = 1;
    pill.windowID = 2;
    other.windowID = 3;
    content.windows = fixture->scenario == CaptureMissingPanel || fixture->delivered
        ? @[pill, canvas] : @[pill, other, canvas];
    handler(content, nil);
}
@end

@interface FixtureFilter : NSObject
@property uint32_t display;
@end
@implementation FixtureFilter
- (instancetype)initWithDisplay:(FixtureDisplay *)display excludingWindows:(NSArray<FixtureWindow *> *)windows {
    if ((self = [super init])) {
        _display = display.displayID;
        uint32_t mask = 0;
        for (FixtureWindow *window in windows) mask |= 1U << (window.windowID - 1);
        fixture->stats->excluded[_display - 1] = mask;
    }
    return self;
}
@end

@interface FixtureConfiguration : NSObject
@property size_t width, height;
@property BOOL showsCursor;
@end
@implementation FixtureConfiguration
@end

@interface FixtureManager : NSObject
@end
@implementation FixtureManager
+ (void)captureImageWithFilter:(FixtureFilter *)filter configuration:(FixtureConfiguration *)config
    completionHandler:(CaptureCompletion)handler {
    ++fixture->stats->starts;
    size_t index = filter.display - 1;
    CGImageRef image = fixture->images[index];
    if (config.width != CGImageGetWidth(image) || config.height != CGImageGetHeight(image) || config.showsCursor) {
        handler(NULL, nil);
        return;
    }
    fixture->callbacks[index] = handler;
}
@end

static void deliver(size_t index) {
    CaptureCompletion callback = fixture->callbacks[index];
    if (!callback) return;
    fixture->callbacks[index] = nil;
    ++fixture->delivered;
    if (fixture->scenario == CaptureDisplayError && index == 1) {
        callback(NULL, [NSError errorWithDomain:@"fixture" code:42 userInfo:nil]);
    } else {
        callback(fixture->images[index], nil);
    }
}

static dispatch_time_t fixture_time(dispatch_time_t when, int64_t delta) {
    return (when == DISPATCH_TIME_NOW ? fixture->now : when) + delta;
}

// Both requests must be in flight. A fresh capture budget would admit the late image.
static long fixture_wait(dispatch_semaphore_t done, dispatch_time_t deadline) {
    if (dispatch_semaphore_wait(done, DISPATCH_TIME_NOW) == 0) return 0;
    if (fixture->callbacks[0] && fixture->callbacks[1]) {
        bool forward = fixture->scenario == CaptureLateImage || fixture->scenario == CaptureDisplayError;
        for (size_t order = 0; order < 2; ++order) {
            size_t index = forward ? order : 1 - order;
            dispatch_time_t ready = start + (fixture->scenario == CaptureLateImage && index == 1 ? late : onTime);
            if (ready >= deadline) break;
            fixture->now = ready;
            deliver(index);
            // The final image reached the batch before the waiter saw its signal.
            if (fixture->scenario == CaptureLateSignal && order == 1) break;
            if (dispatch_semaphore_wait(done, DISPATCH_TIME_NOW) == 0) return 0;
        }
    }
    fixture->now = deadline;
    return 1;
}

// Compile the production bridge with scripted ScreenCaptureKit and a virtual clock.
#define SCDisplay FixtureDisplay
#define SCWindow FixtureWindow
#define SCShareableContent FixtureContent
#define SCContentFilter FixtureFilter
#define SCStreamConfiguration FixtureConfiguration
#define SCScreenshotManager FixtureManager
#define DDFilterEntry DDFixtureFilterEntry
#define DDCaptureBatch DDFixtureCaptureBatch
#define dd_has_screenshots dd_fixture_has_screenshots
#define dd_screenshots dd_fixture_screenshots
#define dispatch_time fixture_time
#define dispatch_semaphore_wait fixture_wait
#include "../../src/desktop/macos/screenshot.m"

int64_t dd_test_capture(DDScreenshot *screens, const CGImageRef *images, const uint32_t *ids,
                        size_t count, uint32_t scenario, CaptureStats *stats) {
    @synchronized ([FixtureManager class]) {
        @autoreleasepool {
            filters = nil;
            *stats = (CaptureStats){0};
            Fixture state = {.stats = stats, .images = images, .now = start, .scenario = scenario};
            fixture = &state;
            int64_t status = dd_fixture_screenshots(screens, 2, ids, count, &stats->failure);
            if (scenario == CaptureHidePanel || scenario == CaptureMissingPanel) {
                const uint32_t visible[] = {1, 2, 3};
                for (size_t step = 0; step < 2 && !status; ++step) {
                    for (size_t i = 0; i < 2; ++i) {
                        CGImageRelease(screens[i].image);
                        screens[i].image = NULL;
                        ++screens[i].generation;
                    }
                    state.now = start;
                    size_t active = scenario == CaptureMissingPanel ? 3 : (step ? 0 : 2);
                    status = dd_fixture_screenshots(screens, 2, visible, active, &stats->failure);
                }
            }
            stats->completed = state.delivered;
            // An expired callback can run after the caller has already received an error.
            state.now = start + late;
            deliver(0);
            deliver(1);
            stats->late = state.delivered - stats->completed;
            filters = nil;
            fixture = NULL;
            return status;
        }
    }
}
