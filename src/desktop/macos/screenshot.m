#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#include <errno.h>
#include <os/lock.h>
#include <stdint.h>
#include <stdlib.h>

// Keep in sync with Screenshot in screen.rs.
typedef struct {
    uint32_t display;
    uint32_t width;
    uint32_t height;
    uint64_t generation;
    CGImageRef image;
} DDScreenshot;

// Callbacks may outlive the deadline. They own the batch, never the caller's
// array. The lock protects completion state and ownership of the images.
@interface DDCaptureBatch : NSObject {
    @public
    DDScreenshot *_screens;
    @private
    DDScreenshot _single;
    os_unfair_lock _lock;
    dispatch_semaphore_t _done;
    dispatch_time_t _deadline;
    size_t _pending;
    int64_t _status;
    uint32_t _failedDisplay;
}
- (instancetype)initWithScreens:(const DDScreenshot *)screens
                         count:(size_t)count
                      deadline:(dispatch_time_t)deadline;
- (BOOL)canSubmit;
- (void)fail:(int64_t)status display:(uint32_t)display;
- (void)complete:(size_t)index image:(CGImageRef)image error:(NSError *)error;
- (int64_t)takeImages:(DDScreenshot *)screens count:(size_t)count failure:(uint32_t *)failure;
@end

@implementation DDCaptureBatch
- (instancetype)initWithScreens:(const DDScreenshot *)screens
                         count:(size_t)count
                      deadline:(dispatch_time_t)deadline {
    if (!(self = [super init])) return nil;
    _screens = count == 1 ? &_single : calloc(count, sizeof(*_screens));
    if (!_screens) return nil;
    for (size_t i = 0; i < count; ++i) {
        _screens[i] = (DDScreenshot){screens[i].display, screens[i].width, screens[i].height, screens[i].generation, NULL};
    }
    _lock = OS_UNFAIR_LOCK_INIT;
    _done = dispatch_semaphore_create(0);
    if (!_done) return nil;
    _deadline = deadline;
    _pending = count;
    return self;
}

- (void)dealloc {
    if (_screens != &_single) free(_screens);
}

- (BOOL)canSubmit {
    os_unfair_lock_lock(&_lock);
    BOOL open = _status == 0 && dispatch_time(DISPATCH_TIME_NOW, 0) < _deadline;
    os_unfair_lock_unlock(&_lock);
    return open;
}

- (void)fail:(int64_t)status display:(uint32_t)display {
    os_unfair_lock_lock(&_lock);
    BOOL first = _status == 0;
    if (first) {
        if (dispatch_time(DISPATCH_TIME_NOW, 0) >= _deadline) {
            _status = ETIMEDOUT;
        } else {
            _status = status ? status : EIO;
            _failedDisplay = display;
        }
    }
    os_unfair_lock_unlock(&_lock);
    if (first) dispatch_semaphore_signal(_done);
}

- (void)complete:(size_t)index image:(CGImageRef)image error:(NSError *)error {
    os_unfair_lock_lock(&_lock);
    BOOL finished = NO;
    if (_status == 0) {
        if (dispatch_time(DISPATCH_TIME_NOW, 0) >= _deadline) {
            _status = ETIMEDOUT;
            finished = YES;
        } else if (image && !error) {
            _screens[index].image = CGImageRetain(image);
            finished = --_pending == 0;
        } else {
            int64_t code = error.code;
            _status = code ? code : EIO;
            _failedDisplay = _screens[index].display;
            finished = YES;
        }
    }
    os_unfair_lock_unlock(&_lock);
    if (finished) dispatch_semaphore_signal(_done);
}

- (int64_t)takeImages:(DDScreenshot *)screens count:(size_t)count failure:(uint32_t *)failure {
    if (dispatch_semaphore_wait(_done, _deadline) != 0) {
        os_unfair_lock_lock(&_lock);
        // A completion can reach the lock before the deadline and signal after it.
        if (_status == 0 && _pending != 0) _status = ETIMEDOUT;
        os_unfair_lock_unlock(&_lock);
    }
    int64_t status = _status;
    *failure = _failedDisplay;

    for (size_t i = 0; i < count; ++i) {
        CGImageRef image = _screens[i].image;
        _screens[i].image = NULL;
        if (status == 0) screens[i].image = image;
        else if (image) CGImageRelease(image);
    }
    return status;
}
@end

// ScreenCaptureKit is weak-linked. Check the entry point itself so the
// Quartz fallback also works with linkers that omit Clang's availability shim.
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wunguarded-availability-new"
bool dd_has_screenshots(void) {
    static dispatch_once_t once;
    static bool available;
    dispatch_once(&once, ^{
        available = [SCScreenshotManager respondsToSelector:
            @selector(captureImageWithFilter:configuration:completionHandler:)];
    });
    return available;
}

typedef struct {
    uint64_t generation;
    uint32_t display, ids[3];
} DDFilterKey;
extern bool dd_filter_covers(DDFilterKey old, DDFilterKey next);

@interface DDFilterEntry : NSObject
@property DDFilterKey key;
@property(strong) SCDisplay *display;
@property(strong) SCContentFilter *filter;
@end
@implementation DDFilterEntry
@end

static NSMutableDictionary<NSNumber *, DDFilterEntry *> *filters;
int64_t dd_screenshots(DDScreenshot *screens, size_t count, const uint32_t *excluded_ids,
                       size_t excluded_count, uint32_t *failure) {
    *failure = 0;
    if (!count) return 0;
    if (excluded_count > 3 || (excluded_count && !excluded_ids)) return INT64_MIN;
    @autoreleasepool {
        if (!dd_has_screenshots()) return ENOTSUP;
        dispatch_time_t deadline = dispatch_time(DISPATCH_TIME_NOW, 3 * NSEC_PER_SEC);
        DDCaptureBatch *batch = [[DDCaptureBatch alloc] initWithScreens:screens count:count
            deadline:deadline];
        if (!batch) return ENOMEM;
        DDFilterKey key = {.generation = screens[0].generation};
        for (size_t i = 0; i < excluded_count; ++i) {
            if (!excluded_ids[i]) return INT64_MIN;
            key.ids[i] = excluded_ids[i];
        }
        // Snapshot strong references before leaving the lock. No caller-owned
        // arrays escape into a completion that may run after the timeout.
        NSMutableDictionary<NSNumber *, DDFilterEntry *> *entries = [NSMutableDictionary new];
        @synchronized ([DDFilterEntry class]) {
            if (!filters) filters = [NSMutableDictionary new];
            for (size_t i = 0; i < count; ++i) {
                key.display = screens[i].display;
                NSNumber *number = @(key.display);
                DDFilterEntry *cached = filters[number];
                if (cached && dd_filter_covers(cached.key, key)) {
                    cached.key = key;
                    entries[number] = cached;
                } else {
                    [filters removeObjectForKey:number];
                }
            }
        }
        void (^submit)(SCShareableContent *, NSError *) = ^(SCShareableContent *content, NSError *err) {
            if (![batch canSubmit]) return;
            if (err || (!content && entries.count != count)) {
                [batch fail:err ? err.code : EIO display:0];
                return;
            }
            if (content) {
                NSMutableArray<SCWindow *> *matches = [NSMutableArray arrayWithCapacity:excluded_count];
                for (size_t j = 0; j < excluded_count; ++j) {
                    for (SCWindow *window in content.windows) {
                        if (window.windowID == key.ids[j]) {
                            [matches addObject:window];
                            break;
                        }
                    }
                }
                if (matches.count != excluded_count) {
                    [batch fail:INT64_MIN display:0];
                    return;
                }
                for (SCDisplay *display in content.displays) {
                    NSNumber *number = @(display.displayID);
                    if (entries[number]) continue;
                    DDFilterKey current = key;
                    current.display = display.displayID;
                    DDFilterEntry *entry = [DDFilterEntry new];
                    entry.key = current;
                    entry.display = display;
                    entry.filter = [[SCContentFilter alloc] initWithDisplay:display excludingWindows:matches];
                    if (!entry.filter) {
                        [batch fail:EIO display:display.displayID];
                        return;
                    }
                    entries[number] = entry;
                }
            }
            for (size_t i = 0; i < count; ++i) {
                const DDScreenshot *screen = &batch->_screens[i];
                SCContentFilter *filter = entries[@(screen->display)].filter;
                if (!filter) {
                    [batch fail:ENODEV display:screen->display];
                    return;
                }
                SCStreamConfiguration *config = [SCStreamConfiguration new];
                config.width = screen->width;
                config.height = screen->height;
                config.showsCursor = NO;
                if (!config) {
                    [batch fail:EIO display:screen->display];
                    return;
                }
                if (![batch canSubmit]) return;
                [SCScreenshotManager captureImageWithFilter:filter configuration:config
                    completionHandler:^(CGImageRef image, NSError *error) {
                    [batch complete:i image:image error:error];
                }];
            }
        };
        if (entries.count == count) submit(nil, nil);
        else [SCShareableContent getShareableContentExcludingDesktopWindows:excluded_count == 0
            onScreenWindowsOnly:YES completionHandler:submit];

        int64_t status = [batch takeImages:screens count:count failure:failure];
        @synchronized ([DDFilterEntry class]) {
            for (size_t i = 0; i < count; ++i) {
                NSNumber *number = @(screens[i].display);
                DDFilterEntry *existing = filters[number];
                if (existing && existing.key.generation > key.generation) continue;
                if (!status) filters[number] = entries[number];
                else [filters removeObjectForKey:number];
            }
        }
        return status;
    }
}
#pragma clang diagnostic pop
