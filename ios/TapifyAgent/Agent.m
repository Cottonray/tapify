// The iOS side of tapify: an XCUITest that never finishes. It listens on 127.0.0.1:<port>
// (TAPIFY_PORT, default 8123) and answers one JSON request per line with one JSON reply
// per line — the same protocol as the Android agent:
//
//   → {"op":"tapOn","text":"General","timeout":10000}
//   ← {"ok":true,"value":{…},"us":5120}
//
// Why it is faster than WebDriverAgent behind Appium:
//   * one hop (tapify → agent) instead of two HTTP hops (client → Appium → WDA);
//   * waiting for an element happens here, in one request, not as a client-side retry loop;
//   * a find is one snapshot of the app walked in memory, not an XCUIElementQuery per try;
//   * a tap is sent straight to the event synthesizer, without waiting for the app to idle
//     first (the next find waits for what it needs instead).
//
// A simulator shares the Mac's network: the agent listens on loopback only. A device is
// reached through the CoreDevice tunnel Xcode keeps to it (USB or Wi-Fi), so there the agent
// listens on every interface but answers only peers on loopback or a ULA (fd00::/8) address,
// which is what tunnel addresses are, and hangs up on anyone else (the phone's Wi-Fi LAN).

#import <XCTest/XCTest.h>
#import <arpa/inet.h>
#import <netinet/in.h>
#import <netinet/tcp.h>
#import <sys/socket.h>

// ── Private XCTest classes (the ones WebDriverAgent uses), looked up at run time ──
@interface XCPointerEventPath : NSObject
- (instancetype)initForTouchAtPoint:(CGPoint)point offset:(double)offset;
- (instancetype)initForTextInput;
- (void)liftUpAtOffset:(double)offset;
- (void)moveToPoint:(CGPoint)point atOffset:(double)offset;
- (void)typeText:(NSString *)text atOffset:(double)offset typingSpeed:(NSUInteger)speed shouldRedact:(BOOL)redact;
@end
@interface XCSynthesizedEventRecord : NSObject
- (instancetype)initWithName:(NSString *)name interfaceOrientation:(NSInteger)orientation;
- (void)addPointerEventPath:(XCPointerEventPath *)path;
@end
@protocol TapifyEventSynthesizing <NSObject>
- (id)synthesizeEvent:(XCSynthesizedEventRecord *)event completion:(void (^)(BOOL, NSError *))completion;
@end
@protocol TapifyAccessibility <NSObject>
- (id)requestSnapshotForElement:(id)element attributes:(NSArray *)attributes parameters:(NSDictionary *)parameters error:(NSError **)error;
- (NSDictionary *)attributesForElement:(id)element attributes:(NSArray *)attributes error:(NSError **)error;
@end
@interface XCUIDevice (TapifyPrivate)
- (id<TapifyEventSynthesizing>)eventSynthesizer;
- (id<TapifyAccessibility>)accessibilityInterface;
@end

/// What a snapshot asks of every element: XCTest's own list without the size classes.
static NSArray *SnapshotAttributes(void) {
    static NSArray *names;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        NSMutableArray *a = [NSMutableArray array];
        for (NSString *n in @[ @"ElementBaseType", @"ElementType", @"AutomationType", @"Traits", @"Frame", @"Label", @"Value", @"Identifier",
                               @"PlaceholderValue", @"HasNativeFocus", @"WindowDisplayId", @"WindowContextId" ])
            [a addObject:[@"XC_kAXXCAttribute" stringByAppendingString:n]];
        names = a;
    });
    return names;
}

/// XCTest's accessibility client, or nil where it lacks what is called here.
static id<TapifyAccessibility> Accessibility(void) {
    static id<TapifyAccessibility> client;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        XCUIDevice *device = XCUIDevice.sharedDevice;
        id<TapifyAccessibility> c = [device respondsToSelector:@selector(accessibilityInterface)] ? device.accessibilityInterface : nil;
        if ([c respondsToSelector:@selector(requestSnapshotForElement:attributes:parameters:error:)] &&
            [c respondsToSelector:@selector(attributesForElement:attributes:error:)]) client = c;
    });
    return client;
}

static NSString *const kTypeNames[] = {
    @"Any", @"Other", @"Application", @"Group", @"Window", @"Sheet", @"Drawer", @"Alert", @"Dialog",
    @"Button", @"RadioButton", @"RadioGroup", @"CheckBox", @"DisclosureTriangle", @"PopUpButton",
    @"ComboBox", @"MenuButton", @"ToolbarButton", @"Popover", @"Keyboard", @"Key", @"NavigationBar",
    @"TabBar", @"TabGroup", @"Toolbar", @"StatusBar", @"Table", @"TableRow", @"TableColumn", @"Outline",
    @"OutlineRow", @"Browser", @"CollectionView", @"Slider", @"PageIndicator", @"ProgressIndicator",
    @"ActivityIndicator", @"SegmentedControl", @"Picker", @"PickerWheel", @"Switch", @"Toggle", @"Link",
    @"Image", @"Icon", @"SearchField", @"ScrollView", @"ScrollBar", @"StaticText", @"TextField",
    @"SecureTextField", @"DatePicker", @"TextView", @"Menu", @"MenuItem", @"MenuBar", @"MenuBarItem",
    @"Map", @"WebView", @"IncrementArrow", @"DecrementArrow", @"Timeline", @"RatingIndicator",
    @"ValueIndicator", @"SplitGroup", @"Splitter", @"RelevanceIndicator", @"ColorWell", @"HelpTag",
    @"Matte", @"DockItem", @"Ruler", @"RulerMarker", @"Grid", @"LevelIndicator", @"Cell", @"LayoutArea",
    @"LayoutItem", @"Handle", @"Stepper", @"Tab", @"TouchBar", @"StatusItem",
};

static NSString *TypeName(XCUIElementType t) {
    NSUInteger n = sizeof(kTypeNames) / sizeof(kTypeNames[0]);
    return (NSUInteger)t < n ? kTypeNames[t] : [NSString stringWithFormat:@"%lu", (unsigned long)t];
}

static BOOL Near(CGRect a, CGRect b) {
    if (CGRectIsNull(a) || CGRectIsNull(b)) return NO;
    return fabs(CGRectGetMidX(a) - CGRectGetMidX(b)) < 4 && fabs(CGRectGetMidY(a) - CGRectGetMidY(b)) < 4 &&
           fabs(a.size.width - b.size.width) < 4 && fabs(a.size.height - b.size.height) < 4;
}

static NSString *AlertTitle(id<XCUIElementSnapshot> alert);
static id<XCUIElementSnapshot> Snapshot(XCUIApplication *app, NSError **err);
static id<XCUIElementSnapshot> FindAlert(id<XCUIElementSnapshot> s);

/// A tap is a 10 ms touch; longer only makes the call slower.
static const double kTap = 0.01;
/// How long an element must stay in place before it is tapped: one that was there all along, and
/// one that appeared, moved or was preceded by an input. The latter comes with a screen transition, and
/// the app drops touches for a moment after it (Settings' search bar: 0 of 11 taps took after
/// 50 ms, 1 of 4 after 75, 17 of 17 after 100 to 150).
static const double kStill = 0.05, kSettled = 0.12;
/// A screen may still be changing this long after an input, even if the element is already there.
static const double kRecent = 1;

static NSString *Str(id v) {
    if ([v isKindOfClass:NSString.class]) return v;
    if ([v isKindOfClass:NSNumber.class]) return [v stringValue];
    return @"";
}

typedef NS_ENUM(int, Rest) { RestUnknown, RestStill, RestMoved };

@interface TapifyAgent : XCTestCase
@end

@implementation TapifyAgent {
    XCUIApplication *_app;
    XCUIApplication *_springboard; // shows the system's own alerts, such as permission requests
    NSDate *_lastInput; // when a touch or key was last sent
    id<XCUIElementSnapshot> _lastRoot; // the snapshot waitFor found its match in
    BOOL _quit;
    int _pending; // synthesized events whose completion has not come back yet
}

// Loopback, or a ULA address (fd00::/8) — CoreDevice tunnels use those.
static BOOL Trusted(const struct sockaddr_storage *peer) {
    if (peer->ss_family == AF_INET) {
        return ntohl(((const struct sockaddr_in *)peer)->sin_addr.s_addr) >> 24 == 127;
    }
    if (peer->ss_family != AF_INET6) return NO;
    const struct in6_addr *a = &((const struct sockaddr_in6 *)peer)->sin6_addr;
    if (IN6_IS_ADDR_LOOPBACK(a)) return YES;
    if (IN6_IS_ADDR_V4MAPPED(a)) return a->s6_addr[12] == 127;
    return a->s6_addr[0] == 0xfd;
}

- (void)testServe {
    self.continueAfterFailure = YES;
    _app = _springboard = [[XCUIApplication alloc] initWithBundleIdentifier:@"com.apple.springboard"];

    int port = [NSProcessInfo.processInfo.environment[@"TAPIFY_PORT"] intValue] ?: 8123;
    int one = 1;
#if TARGET_OS_SIMULATOR
    int srv = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in addr = {.sin_len = sizeof addr, .sin_family = AF_INET, .sin_port = htons(port)};
    addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
#else
    int srv = socket(AF_INET6, SOCK_STREAM, 0);
    struct sockaddr_in6 addr = {.sin6_len = sizeof addr, .sin6_family = AF_INET6, .sin6_port = htons(port)};
    addr.sin6_addr = in6addr_any;
#endif
    setsockopt(srv, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    if (bind(srv, (struct sockaddr *)&addr, sizeof addr) != 0 || listen(srv, 4) != 0) {
        XCTFail(@"tapify agent cannot listen on %d: %s", port, strerror(errno));
        return;
    }
    NSLog(@"tapify agent listening on %d", port);

    while (!_quit) {
        struct sockaddr_storage peer;
        socklen_t peerLen = sizeof peer;
        int c = accept(srv, (struct sockaddr *)&peer, &peerLen);
        if (c < 0) continue;
        if (!Trusted(&peer)) {
            close(c);
            continue;
        }
        setsockopt(c, IPPROTO_TCP, TCP_NODELAY, &one, sizeof one);
        FILE *in = fdopen(c, "r");
        char *line = NULL;
        size_t cap = 0;
        while (!_quit && getline(&line, &cap, in) > 0) {
            @autoreleasepool {
                NSData *reply = [self answer:[NSData dataWithBytes:line length:strlen(line)]];
                const char *p = reply.bytes;
                size_t left = reply.length;
                while (left > 0) {
                    ssize_t w = write(c, p, left);
                    if (w <= 0) break;
                    p += w;
                    left -= (size_t)w;
                }
            }
        }
        free(line);
        fclose(in);
    }
    close(srv);
}

- (NSData *)answer:(NSData *)raw {
    uint64_t t0 = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
    NSMutableDictionary *reply = [NSMutableDictionary dictionary];
    @try {
        NSDictionary *req = [NSJSONSerialization JSONObjectWithData:raw options:0 error:nil];
        if (![req isKindOfClass:NSDictionary.class]) @throw [NSException exceptionWithName:@"tapify" reason:@"not a JSON object" userInfo:nil];
        reply[@"value"] = [self handle:req] ?: NSNull.null;
        reply[@"ok"] = @YES;
    } @catch (NSException *e) {
        reply[@"ok"] = @NO;
        reply[@"error"] = e.reason ?: e.name;
    }
    reply[@"us"] = @((clock_gettime_nsec_np(CLOCK_UPTIME_RAW) - t0) / 1000);
    NSMutableData *out = [[NSJSONSerialization dataWithJSONObject:reply options:0 error:nil] mutableCopy];
    [out appendBytes:"\n" length:1];
    return out;
}

static void Fail(NSString *fmt, ...) NS_FORMAT_FUNCTION(1, 2);
static void Fail(NSString *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    NSString *s = [[NSString alloc] initWithFormat:fmt arguments:ap];
    va_end(ap);
    @throw [NSException exceptionWithName:@"tapify" reason:s userInfo:nil];
}

- (id)handle:(NSDictionary *)r {
    NSString *op = Str(r[@"op"]);
    double timeout = r[@"timeout"] ? [r[@"timeout"] doubleValue] / 1000.0 : 10.0;

    if ([op isEqualToString:@"ping"]) return @"pong";
    if ([op isEqualToString:@"quit"]) {
        _quit = YES;
        return @"bye";
    }
    if ([op isEqualToString:@"app"] || [op isEqualToString:@"launch"] || [op isEqualToString:@"activate"]) {
        NSString *bundle = Str(r[@"bundleId"]);
        if (!bundle.length) Fail(@"%@ needs bundleId", op);
        _app = [[XCUIApplication alloc] initWithBundleIdentifier:bundle];
        if ([op isEqualToString:@"launch"]) [_app launch];
        // activate waits for the app to go idle even when it is already in front (seconds on
        // a device); skip it then.
        if ([op isEqualToString:@"activate"] && _app.state != XCUIApplicationStateRunningForeground) [_app activate];
        return bundle;
    }
    if ([op isEqualToString:@"find"]) {
        id<XCUIElementSnapshot> s = [self waitFor:r timeout:timeout steady:NO];
        return s ? [self describe:s] : NSNull.null;
    }
    BOOL longPress = [op isEqualToString:@"longPress"];
    double hold = longPress ? (r[@"ms"] ? [r[@"ms"] doubleValue] : 600) / 1000.0 : kTap;
    if (longPress && !Str(r[@"text"]).length) {
        if (!r[@"x"] || !r[@"y"]) Fail(@"longPress needs text, or x and y");
        [self press:CGPointMake([r[@"x"] doubleValue], [r[@"y"] doubleValue]) seconds:hold];
        return NSNull.null;
    }
    if (longPress || [op isEqualToString:@"tapOn"] || [op isEqualToString:@"click"]) {
        // A match can be on screen yet under a bar that floats over the list (the search bar
        // at the bottom of iOS 26's Settings), whose touch area reaches ~30 pt past its
        // outline — and XCTest's own hit test still calls the spot hittable. Tap the part
        // of the match clear of it, or scroll the match toward the middle and look again.
        double lastY = NAN;
        for (int scrolls = 0;; scrolls++) {
            id<XCUIElementSnapshot> s = [self waitFor:r timeout:timeout steady:YES];
            if (!s) {
                id<XCUIElementSnapshot> alert = [self alertIn:_springboard];
                Fail(@"no visible element with text \"%@\"%@", Str(r[@"text"]),
                     alert ? [NSString stringWithFormat:@"; the alert \"%@\" is in front", AlertTitle(alert)] : @"");
            }
            CGRect f = s.frame;
            CGPoint p = CGPointMake(CGRectGetMidX(f), CGRectGetMidY(f));
            BOOL clear = [self clearPoint:&p of:f in:_lastRoot];
            _lastRoot = nil; // don't keep a whole snapshot alive between requests
            if (!clear && scrolls < 2 && f.origin.y != lastY) {
                lastY = f.origin.y;
                [self scrollToMiddle:p.y];
                continue;
            }
            [self press:p seconds:hold];
            return [self describe:s];
        }
    }
    if ([op isEqualToString:@"alert"]) return [self alert:r[@"button"] timeout:timeout] ?: NSNull.null;
    if ([op isEqualToString:@"swipe"]) {
        double ms = r[@"duration"] ? [r[@"duration"] doubleValue] : 300;
        [self dragFrom:CGPointMake([r[@"x1"] doubleValue], [r[@"y1"] doubleValue])
                    to:CGPointMake([r[@"x2"] doubleValue], [r[@"y2"] doubleValue])
               seconds:ms / 1000.0];
        return NSNull.null;
    }
    if ([op isEqualToString:@"scroll"]) {
        [self scroll:Str(r[@"direction"]) by:r[@"amount"] ? [r[@"amount"] doubleValue] : 0];
        return NSNull.null;
    }
    if ([op isEqualToString:@"scrollTo"]) {
        int max = r[@"max"] ? [r[@"max"] intValue] : 20;
        for (int page = 0;; page++) {
            id<XCUIElementSnapshot> s = [self waitFor:r timeout:0 steady:NO];
            _lastRoot = nil;
            if (s) return [self describe:s];
            if (page >= max) return NSNull.null;
            NSString *before = [self places:[self snapshot]];
            [self scroll:Str(r[@"direction"]) by:0];
            // Past the end the list springs back; judge it once it rests.
            NSString *now = nil, *last;
            int looks = 0;
            do {
                last = now;
                [self pause:0.1];
                now = [self places:[self snapshot]];
            } while (![now isEqual:last] && ++looks < 20);
            if ([now isEqual:before]) return NSNull.null;
        }
    }
    if ([op isEqualToString:@"tap"]) {
        [self tapAt:CGPointMake([r[@"x"] doubleValue], [r[@"y"] doubleValue])];
        return NSNull.null;
    }
    if ([op isEqualToString:@"type"] || [op isEqualToString:@"setText"]) {
        [self type:Str(r[@"text"]) timeout:timeout];
        return NSNull.null;
    }
    if ([op isEqualToString:@"key"]) {
        NSString *name = Str(r[@"name"] ?: r[@"key"]);
        if ([name isEqualToString:@"home"]) {
            [XCUIDevice.sharedDevice pressButton:XCUIDeviceButtonHome];
        } else if ([name isEqualToString:@"back"]) {
            [self back];
        } else if ([name isEqualToString:@"enter"] || [name isEqualToString:@"return"]) {
            [_app typeText:@"\n"];
        } else {
            Fail(@"unknown key \"%@\" (home, back, enter)", name);
        }
        return NSNull.null;
    }
    if ([op isEqualToString:@"dump"] || [op isEqualToString:@"source"]) {
        return [self tree:[self snapshot]];
    }
    if ([op isEqualToString:@"screenshot"]) {
        return [XCUIScreen.mainScreen.screenshot.PNGRepresentation base64EncodedStringWithOptions:0];
    }
    Fail(@"unknown op \"%@\"", op);
    return nil;
}

// ── Finding ──

- (id<XCUIElementSnapshot>)snapshot {
    NSError *err = nil;
    id<XCUIElementSnapshot> s = Snapshot(_app, &err);
    if (!s) Fail(@"snapshot of %@ failed: %@", _app, err.localizedDescription);
    return s;
}

/// The app's tree, asked of the accessibility client directly: -snapshotWithError: makes the
/// same request and spends another 18 ms around it (51 ms against 33 for 167 elements).
static id<XCUIElementSnapshot> Snapshot(XCUIApplication *app, NSError **err) {
    @try {
        id<TapifyAccessibility> ax = Accessibility();
        id element = ax && app.state == XCUIApplicationStateRunningForeground ? [(id)app valueForKey:@"accessibilityElement"] : nil;
        id result = element ? [ax requestSnapshotForElement:element attributes:SnapshotAttributes() parameters:nil error:nil] : nil;
        id root = [result valueForKey:@"_rootElementSnapshot"];
        if ([root conformsToProtocol:@protocol(XCUIElementSnapshot)]) return root;
    } @catch (NSException *e) {
        // Another Xcode may name these differently.
    }
    return [app snapshotWithError:err];
}

/// Snapshot and search until a visible match turns up or the time runs out. A snapshot
/// costs tens of milliseconds, so there is no sleep between tries.
///
/// `steady` (for taps) also asks that the match stay where it is, give or take a few points: a
/// screen that is still sliding in would otherwise take the tap at a stale position, while the
/// sub-point tail of a spring animation is no reason to wait. This stands in for XCTest's
/// wait-for-idle, which waits for every animation in the app.
- (id<XCUIElementSnapshot>)waitFor:(NSDictionary *)r timeout:(double)timeout steady:(BOOL)steady {
    NSString *text = Str(r[@"text"]);
    if (!text.length) Fail(@"%@ needs text", Str(r[@"op"]));
    BOOL exact = r[@"exact"] ? [r[@"exact"] boolValue] : YES;
    NSString *type = Str(r[@"type"]);
    NSDate *until = [NSDate dateWithTimeIntervalSinceNow:timeout];
    CGRect last = CGRectNull;
    BOOL waited = NO;
    for (;;) {
        id<XCUIElementSnapshot> root = nil;
        BOOL moved = NO;
        @try {
            root = [self snapshot];
        } @catch (NSException *e) {
            // The app is between screens or relaunching: try again.
        }
        if (root) {
            id<XCUIElementSnapshot> hit = [self search:root text:text exact:exact type:type screen:root.frame];
            // Two snapshots that agree will do as well: a lone frame may come in other coordinates.
            Rest rest = !hit || !steady ? RestUnknown : [self watch:hit for:waited || -_lastInput.timeIntervalSinceNow < kRecent ? kSettled : kStill until:until];
            if (hit && (!steady || rest == RestStill || Near(hit.frame, last))) {
                _lastRoot = root;
                return hit;
            }
            moved = rest == RestMoved;
            waited |= moved || !hit;
            last = hit ? hit.frame : CGRectNull;
        }
        if ([until timeIntervalSinceNow] <= 0) return nil;
        if (moved) continue; // it has come to rest elsewhere: look at once
        // Back-to-back snapshots keep the app's main thread busy answering them and slow
        // down the very screen being waited for (measured: 1.6 s → 1.0 s with this pause).
        [self pause:0.05];
    }
}

/// Watch one element until it has not moved for `still` seconds. Asking for one frame takes
/// 0.4 ms, where comparing two snapshots of the whole screen took 100. RestUnknown: it could not be asked.
- (Rest)watch:(id<XCUIElementSnapshot>)s for:(double)still until:(NSDate *)until {
    static NSString *const kFrame = @"XC_kAXXCAttributeFrame";
    id element = nil;
    @try {
        element = Accessibility() ? [(id)s valueForKey:@"accessibilityElement"] : nil;
    } @catch (NSException *e) {
    }
    if (!element) return RestUnknown;
    CGRect first = CGRectNull, rested = CGRectNull;
    NSDate *since = nil;
    for (;;) {
        NSDictionary *v = nil;
        @try {
            v = [Accessibility() attributesForElement:element attributes:@[ kFrame ] error:nil][kFrame];
        } @catch (NSException *e) {
        }
        CGRect now;
        if (![v isKindOfClass:NSDictionary.class] || !CGRectMakeWithDictionaryRepresentation((CFDictionaryRef)v, &now)) return RestUnknown;
        if (CGRectIsNull(first)) first = now;
        if (!Near(now, rested)) {
            if (!CGRectIsNull(rested)) still = MAX(still, kSettled);
            rested = now;
            since = [NSDate date];
        } else if (-since.timeIntervalSinceNow >= still) {
            // `first` was read a moment after the snapshot; it may have moved in between.
            return Near(now, first) && Near(now, s.frame) ? RestStill : RestMoved;
        }
        if ([until timeIntervalSinceNow] <= 0) return RestMoved;
        [self pause:0.008];
    }
}

/// The innermost visible element whose label, identifier, value, placeholder or title is
/// the text (or, with exact false, contains it ignoring case), of the given type if any.
- (id<XCUIElementSnapshot>)search:(id<XCUIElementSnapshot>)s text:(NSString *)text exact:(BOOL)exact type:(NSString *)type screen:(CGRect)screen {
    for (id<XCUIElementSnapshot> c in s.children) {
        id<XCUIElementSnapshot> hit = [self search:c text:text exact:exact type:type screen:screen];
        if (hit) return hit;
    }
    if (type.length && ![TypeName(s.elementType) isEqualToString:type]) return nil;
    CGRect f = s.frame;
    if (f.size.width <= 0 || f.size.height <= 0) return nil;
    if (!CGRectContainsPoint(screen, CGPointMake(CGRectGetMidX(f), CGRectGetMidY(f)))) return nil;
    for (NSString *v in @[ s.label ?: @"", s.identifier ?: @"", Str(s.value), s.placeholderValue ?: @"", s.title ?: @"" ]) {
        if (!v.length) continue;
        if (exact ? [v isEqualToString:text] : [v rangeOfString:text options:NSCaseInsensitiveSearch].location != NSNotFound) return s;
    }
    return nil;
}

- (NSDictionary *)describe:(id<XCUIElementSnapshot>)s {
    CGRect f = s.frame;
    NSMutableDictionary *d = [@{
        @"type" : TypeName(s.elementType),
        @"frame" : @[ @(f.origin.x), @(f.origin.y), @(f.size.width), @(f.size.height) ],
    } mutableCopy];
    if (s.label.length) d[@"label"] = s.label;
    if (s.identifier.length) d[@"identifier"] = s.identifier;
    if (Str(s.value).length) d[@"value"] = Str(s.value);
    if (s.placeholderValue.length) d[@"placeholder"] = s.placeholderValue;
    if (!s.enabled) d[@"enabled"] = @NO;
    if (s.selected) d[@"selected"] = @YES;
    if (s.hasFocus) d[@"focused"] = @YES;
    return d;
}

- (NSDictionary *)tree:(id<XCUIElementSnapshot>)s {
    NSMutableDictionary *d = [[self describe:s] mutableCopy];
    if (s.children.count) {
        NSMutableArray *kids = [NSMutableArray arrayWithCapacity:s.children.count];
        for (id<XCUIElementSnapshot> c in s.children) [kids addObject:[self tree:c]];
        d[@"children"] = kids;
    }
    return d;
}

/// Where everything is, leaving out containers and scroll bars, which fade in and out.
- (NSString *)places:(id<XCUIElementSnapshot>)s {
    NSMutableString *out = [NSMutableString string];
    if (s.elementType != XCUIElementTypeOther && s.elementType != XCUIElementTypeScrollBar)
        [out appendFormat:@"%@ %.0f %.0f;", s.label, s.frame.origin.x, s.frame.origin.y];
    for (id<XCUIElementSnapshot> c in s.children) [out appendString:[self places:c]];
    return out;
}

// ── Alerts ──

/// The alert `app` is showing, or nil.
- (id<XCUIElementSnapshot>)alertIn:(XCUIApplication *)app {
    id<XCUIElementSnapshot> root = Snapshot(app, nil);
    return root ? FindAlert(root) : nil;
}

static id<XCUIElementSnapshot> FindAlert(id<XCUIElementSnapshot> s) {
    for (id<XCUIElementSnapshot> c in s.children) {
        // Safari draws the alerts of a web page itself.
        BOOL alert = c.elementType == XCUIElementTypeAlert || [c.identifier isEqualToString:@"SFDialogView"];
        id<XCUIElementSnapshot> hit = alert && c.frame.size.width > 0 ? c : FindAlert(c);
        if (hit) return hit;
    }
    return nil;
}

/// An alert's buttons, and the texts that are not a button's own.
static void ReadAlert(id<XCUIElementSnapshot> s, NSMutableArray<id<XCUIElementSnapshot>> *buttons, NSMutableArray<NSString *> *texts) {
    for (id<XCUIElementSnapshot> c in s.children) {
        XCUIElementType t = c.elementType;
        if (t == XCUIElementTypeButton) {
            if (c.frame.size.width > 0) [buttons addObject:c];
            continue;
        }
        if ((t == XCUIElementTypeStaticText || t == XCUIElementTypeTextView) && c.label.length) [texts addObject:c.label];
        ReadAlert(c, buttons, texts);
    }
}

static NSString *AlertTitle(id<XCUIElementSnapshot> alert) {
    if (alert.label.length) return alert.label;
    NSMutableArray *texts = [NSMutableArray array];
    ReadAlert(alert, [NSMutableArray array], texts);
    return texts.firstObject ?: @"";
}

/// iOS writes "Don’t Allow" with a curly apostrophe; a straight one means the same.
static NSString *Plain(NSString *s) {
    return [s stringByReplacingOccurrencesOfString:@"\u2019" withString:@"'"];
}

/// Waits for an alert, the system's before the app's own since it covers it, and says what it
/// is: nil when none comes. With `button`, a name or a position from 0, presses that button
/// and waits for the alert to leave. There is no "accept": which button that would be differs
/// (the last of a location request is the one that refuses).
- (NSDictionary *)alert:(id)button timeout:(double)timeout {
    if (button == NSNull.null) button = nil;
    NSDate *until = [NSDate dateWithTimeIntervalSinceNow:timeout];
    CGRect last = CGRectNull;
    for (;;) {
        BOOL system = YES;
        id<XCUIElementSnapshot> alert = [self alertIn:_springboard];
        if (!alert && _app != _springboard) {
            system = NO;
            alert = [self alertIn:_app];
        }
        // Still growing into place, its buttons are not yet where they will take a tap.
        if (alert && Near(alert.frame, last)) return [self alert:alert system:system press:button];
        last = alert ? alert.frame : CGRectNull;
        if (!alert && [until timeIntervalSinceNow] <= 0) break;
        [self pause:0.05];
    }
    if (button) Fail(@"no alert is showing");
    return nil;
}

- (NSDictionary *)alert:(id<XCUIElementSnapshot>)alert system:(BOOL)system press:(id)button {
    NSMutableArray<id<XCUIElementSnapshot>> *buttons = [NSMutableArray array];
    NSMutableArray<NSString *> *texts = [NSMutableArray array];
    ReadAlert(alert, buttons, texts);
    NSString *title = AlertTitle(alert);
    NSArray<NSString *> *names = [buttons valueForKey:@"label"];
    NSMutableDictionary *d = [@{
        @"title" : title,
        @"texts" : texts,
        @"buttons" : names,
        @"system" : @(system),
    } mutableCopy];
    if (!button) return d;

    NSUInteger at = NSNotFound;
    if ([button isKindOfClass:NSNumber.class]) {
        if ([button integerValue] >= 0) at = [button unsignedIntegerValue];
    } else {
        NSString *want = Plain(Str(button));
        at = [names indexOfObjectPassingTest:^BOOL(NSString *n, NSUInteger i, BOOL *stop) { return [Plain(n) isEqualToString:want]; }];
    }
    if (at >= buttons.count) Fail(@"the alert \"%@\" has no button %@; it has: %@", title, button, [names componentsJoinedByString:@", "]);
    if (!buttons[at].enabled) Fail(@"the button \"%@\" is disabled", names[at]);
    CGRect f = buttons[at].frame;
    d[@"pressed"] = names[at];
    // An alert ignores touches until it has finished appearing, though a snapshot already shows
    // it in place (0 of 15 presses took; 15 of 15 a second later). One that took makes the alert
    // leave, so while it has not been seen gone, press again. Another alert may follow at once.
    NSDate *until = [NSDate dateWithTimeIntervalSinceNow:3], *again = NSDate.distantPast;
    for (;;) {
        if ([again timeIntervalSinceNow] <= 0) {
            [self tapAt:CGPointMake(CGRectGetMidX(f), CGRectGetMidY(f))];
            again = [NSDate dateWithTimeIntervalSinceNow:0.5];
        }
        id<XCUIElementSnapshot> now = [self alertIn:system ? _springboard : _app];
        NSMutableArray<NSString *> *said = [NSMutableArray array];
        if (now) ReadAlert(now, [NSMutableArray array], said);
        if (!now || ![said isEqual:texts]) return d;
        if ([until timeIntervalSinceNow] <= 0) Fail(@"pressed \"%@\", but the alert \"%@\" is still there", names[at], title);
        [self pause:0.05];
    }
}

// ── Acting ──

/// The back button of the top navigation bar, like WebDriverAgent's /back.
- (void)back {
    id<XCUIElementSnapshot> bar = [self first:[self snapshot] type:XCUIElementTypeNavigationBar];
    id<XCUIElementSnapshot> button = bar ? [self first:bar type:XCUIElementTypeButton] : nil;
    if (!button) Fail(@"no navigation bar back button");
    CGRect f = button.frame;
    [self tapAt:CGPointMake(CGRectGetMidX(f), CGRectGetMidY(f))];
}

- (id<XCUIElementSnapshot>)first:(id<XCUIElementSnapshot>)s type:(XCUIElementType)type {
    for (id<XCUIElementSnapshot> c in s.children) {
        if (c.elementType == type && c.frame.size.width > 0) return c;
        id<XCUIElementSnapshot> hit = [self first:c type:type];
        if (hit) return hit;
    }
    return nil;
}

/// Type into whatever has focus, once a keyboard is up. Keys go straight to the event
/// synthesizer at 60 a second (WebDriverAgent's default); XCTest's own -typeText: is
/// several times slower.
- (void)type:(NSString *)text timeout:(double)timeout {
    NSDate *until = [NSDate dateWithTimeIntervalSinceNow:timeout];
    while (![self first:[self snapshot] type:XCUIElementTypeKeyboard]) {
        if ([until timeIntervalSinceNow] < 0) Fail(@"no keyboard is up to type into");
        [self pause:0.05];
    }
    Class Path = NSClassFromString(@"XCPointerEventPath");
    Class Record = NSClassFromString(@"XCSynthesizedEventRecord");
    if (!Path || !Record || ![XCUIDevice.sharedDevice respondsToSelector:@selector(eventSynthesizer)]) {
        [_app typeText:text];
        return;
    }
    XCPointerEventPath *path = [[Path alloc] initForTextInput];
    [path typeText:text atOffset:0 typingSpeed:60 shouldRedact:NO];
    XCSynthesizedEventRecord *record = [[Record alloc] initWithName:@"tapify type" interfaceOrientation:UIInterfaceOrientationPortrait];
    [record addPointerEventPath:path];
    // Return once the keys should be out; the next event still waits for them.
    [self synthesize:record within:text.length / 60.0 + 0.06];
}

/// Send an event and wait for the synthesizer to report it done, but no longer than
/// `within`. A tap's completion comes back ~200 ms after its 10 ms touch is over; waiting for
/// it gains nothing, because what the touch does shows up later anyway and the next find
/// waits for that. The next event still waits for this one, so events never overlap.
- (void)synthesize:(XCSynthesizedEventRecord *)record within:(double)within {
    NSDate *drain = [NSDate dateWithTimeIntervalSinceNow:5];
    while (_pending > 0 && [drain timeIntervalSinceNow] > 0) [self spin];
    __block NSError *error = nil;
    __block BOOL done = NO;
    _pending++;
    __weak TapifyAgent *weakSelf = self;
    _lastInput = [NSDate dateWithTimeIntervalSinceNow:within]; // when it will have been sent
    [[XCUIDevice.sharedDevice eventSynthesizer] synthesizeEvent:record completion:^(BOOL ok, NSError *err) {
        dispatch_async(dispatch_get_main_queue(), ^{
            TapifyAgent *me = weakSelf;
            if (me) me->_pending--;
            error = err;
            done = YES;
        });
    }];
    NSDate *until = [NSDate dateWithTimeIntervalSinceNow:within];
    while (!done && [until timeIntervalSinceNow] > 0) [self spin];
    if (error) Fail(@"event failed: %@", error.localizedDescription);
}

/// Sleep while still letting event completions in.
- (void)pause:(double)seconds {
    NSDate *until = [NSDate dateWithTimeIntervalSinceNow:seconds];
    while ([until timeIntervalSinceNow] > 0) [self spin];
}

- (void)spin {
    [NSRunLoop.currentRunLoop runMode:NSDefaultRunLoopMode beforeDate:[NSDate dateWithTimeIntervalSinceNow:0.002]];
}

/// Bars that float over content, and how far past their outline they take touches.
static const double kBarReach = 32;

/// A bar is short: iOS 26 also reports screen-sized toolbar containers, which are not
/// bars and hold the real ones further down.
static void CollectBars(id<XCUIElementSnapshot> s, double screenHeight, NSMutableArray<NSValue *> *bars) {
    XCUIElementType t = s.elementType;
    BOOL barType = t == XCUIElementTypeSearchField || t == XCUIElementTypeTabBar || t == XCUIElementTypeToolbar;
    if (barType && s.frame.size.height < screenHeight / 4) {
        [bars addObject:[NSValue valueWithCGRect:s.frame]];
        return;
    }
    for (id<XCUIElementSnapshot> c in s.children) CollectBars(c, screenHeight, bars);
}

/// Move `p` (the centre of frame `f`) out of any bar's reach, staying inside `f`. NO when
/// too little of `f` (under 8 pt) is clear.
- (BOOL)clearPoint:(CGPoint *)p of:(CGRect)f in:(id<XCUIElementSnapshot>)root {
    if (!root) return YES;
    NSMutableArray<NSValue *> *bars = [NSMutableArray array];
    CollectBars(root, root.frame.size.height, bars);
    double top = CGRectGetMinY(f), bottom = CGRectGetMaxY(f);
    for (NSValue *v in bars) {
        CGRect b = v.CGRectValue;
        if (CGRectContainsRect(b, f) || CGRectContainsRect(f, b)) continue; // the bar itself, inside it, or around it
        if (p->x < CGRectGetMinX(b) || p->x > CGRectGetMaxX(b)) continue;
        if (CGRectGetMidY(b) > CGRectGetMidY(f)) {
            bottom = MIN(bottom, CGRectGetMinY(b) - kBarReach);
        } else {
            top = MAX(top, CGRectGetMaxY(b) + kBarReach);
        }
    }
    if (bottom - top < 8) return NO;
    p->y = MIN(MAX(p->y, top + 4), bottom - 4);
    return YES;
}

/// Drag the screen's middle so that `y` ends up near the middle. Slow, with a pause before
/// the lift, so the list stops where it was put instead of flinging on.
- (void)scrollToMiddle:(double)y {
    // A snapshot's frame, not _app.frame: that is a fresh query (slow on a device, and
    // CGRectZero when it fails to resolve, which made this drag nothing).
    CGRect screen = [self snapshot].frame;
    double mid = CGRectGetMidY(screen), x = CGRectGetMidX(screen);
    double d = MAX(-screen.size.height * 0.35, MIN(screen.size.height * 0.35, y - mid));
    [self dragFrom:CGPointMake(x, mid + d / 2) to:CGPointMake(x, mid - d / 2) seconds:0.3];
}

/// Move the content by `amount` points (0: one page, 80% of the screen), in strokes that stay
/// clear of the bars. Each makes up for the 10 pt a finger moves before a list follows it.
- (void)scroll:(NSString *)direction by:(double)amount {
    CGRect screen = [self snapshot].frame;
    double sign = [direction isEqualToString:@"up"] ? -1 : 1;
    double left = amount > 0 ? amount : screen.size.height * 0.8;
    while (left >= 1) {
        double step = MIN(left, screen.size.height * 0.4), half = sign * (step + 11) / 2;
        double x = CGRectGetMidX(screen), mid = CGRectGetMidY(screen);
        [self dragFrom:CGPointMake(x, mid + half) to:CGPointMake(x, mid - half) seconds:0.4];
        left -= step;
    }
}

- (void)dragFrom:(CGPoint)a to:(CGPoint)b seconds:(double)seconds {
    XCPointerEventPath *path = [[NSClassFromString(@"XCPointerEventPath") alloc] initForTouchAtPoint:a offset:0];
    // Cross the 10 pt before a list follows slowly, or a whole fast step goes missing with them.
    double length = hypot(b.x - a.x, b.y - a.y), k = MIN(1, 11 / MAX(length, 1));
    [path moveToPoint:CGPointMake(a.x + (b.x - a.x) * k, a.y + (b.y - a.y) * k) atOffset:0.1];
    [path moveToPoint:b atOffset:seconds];
    // Resting has to be said: with no point between the last move and the lift, the drag's
    // speed is still there at the lift and the list flings on (200 pt became 341).
    for (int i = 1; i <= 5; i++) [path moveToPoint:CGPointMake(b.x, b.y + (i % 2) * 0.5) atOffset:seconds + i * 0.03];
    [path liftUpAtOffset:seconds + 0.18];
    XCSynthesizedEventRecord *record = [[NSClassFromString(@"XCSynthesizedEventRecord") alloc] initWithName:@"tapify drag" interfaceOrientation:UIInterfaceOrientationPortrait];
    [record addPointerEventPath:path];
    [self synthesize:record within:seconds + 0.5];
}

- (void)tapAt:(CGPoint)p {
    [self press:p seconds:kTap];
}

- (void)press:(CGPoint)p seconds:(double)seconds {
    Class Path = NSClassFromString(@"XCPointerEventPath");
    Class Record = NSClassFromString(@"XCSynthesizedEventRecord");
    XCUIDevice *device = XCUIDevice.sharedDevice;
    if (Path && Record && [device respondsToSelector:@selector(eventSynthesizer)]) {
        XCPointerEventPath *path = [[Path alloc] initForTouchAtPoint:p offset:0];
        [path liftUpAtOffset:seconds];
        XCSynthesizedEventRecord *record = [[Record alloc] initWithName:@"tapify tap" interfaceOrientation:UIInterfaceOrientationPortrait];
        [record addPointerEventPath:path];
        [self synthesize:record within:seconds + 0.05];
        return;
    }
    XCUICoordinate *origin = [_app coordinateWithNormalizedOffset:CGVectorMake(0, 0)];
    [[origin coordinateWithOffset:CGVectorMake(p.x, p.y)] pressForDuration:seconds];
}

@end
