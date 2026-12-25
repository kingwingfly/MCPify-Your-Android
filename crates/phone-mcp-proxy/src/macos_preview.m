#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#import <QuartzCore/QuartzCore.h>
#include <stddef.h>
#include <stdint.h>

typedef void (*phone_mcp_preview_action_cb)(int action_code, void *user_data);

static const int ACTION_SWITCH_VD = 1;
static const int ACTION_SILENCE = 2;
static const int ACTION_EMERGENCY_PAUSE = 3;

static NSObject *gStateLock = nil;
static BOOL gStopRequested = NO;
static BOOL gLoopEntered = NO;

static NSString *safeUtf8(const char *s) {
    if (!s) {
        return @"";
    }
    NSString *ns = [NSString stringWithUTF8String:s];
    return ns ?: @"";
}

@interface PrismPendingUpdate : NSObject
@property(nonatomic, assign) BOOL visible;
@property(nonatomic, assign) BOOL redacted;
@property(nonatomic, copy) NSString *title;
@property(nonatomic, copy) NSString *subtitle;
@property(nonatomic, copy) NSString *switchLabel;
@property(nonatomic, strong, nullable) NSData *jpegData;
@end

@implementation PrismPendingUpdate
@end

@interface PrismPillButton : NSButton
@end

@implementation PrismPillButton
- (BOOL)acceptsFirstMouse:(NSEvent *)event {
    (void)event;
    return YES;
}
@end

@interface PrismFloatingPanel : NSPanel
@end

@implementation PrismFloatingPanel
- (BOOL)canBecomeKeyWindow {
    return NO;
}
- (BOOL)canBecomeMainWindow {
    return NO;
}
@end

@interface PrismPreviewController : NSObject
@property(nonatomic, strong) PrismFloatingPanel *panel;
@property(nonatomic, strong) NSView *statusDot;
@property(nonatomic, strong) NSTextField *titleLabel;
@property(nonatomic, strong) NSTextField *subtitleLabel;
@property(nonatomic, strong) PrismPillButton *switchButton;
@property(nonatomic, strong) NSImageView *imageView;
@property(nonatomic, strong) NSTextField *redactedLabel;
@property(nonatomic, strong) PrismPillButton *silenceButton;
@property(nonatomic, strong) PrismPillButton *pauseButton;
@property(nonatomic, assign) phone_mcp_preview_action_cb callback;
@property(nonatomic, assign) void *userData;
@property(nonatomic, strong, nullable) PrismPendingUpdate *pending;
@property(nonatomic, assign) BOOL renderScheduled;
- (instancetype)initWithCallback:(phone_mcp_preview_action_cb)cb userData:(void *)ud;
- (void)enqueueUpdate:(PrismPendingUpdate *)update;
- (void)applyPendingOnMain;
@end

@implementation PrismPreviewController

+ (NSTextField *)makeLabelWithFrame:(NSRect)frame
                           fontSize:(CGFloat)size
                             weight:(NSFontWeight)weight
                              color:(NSColor *)color {
    NSTextField *label = [[NSTextField alloc] initWithFrame:frame];
    label.editable = NO;
    label.selectable = NO;
    label.bezeled = NO;
    label.drawsBackground = NO;
    label.font = [NSFont systemFontOfSize:size weight:weight];
    label.textColor = color;
    label.lineBreakMode = NSLineBreakByTruncatingTail;
    label.maximumNumberOfLines = 1;
    return label;
}

+ (PrismPillButton *)makePillButtonWithFrame:(NSRect)frame
                                       title:(NSString *)title
                                     bgColor:(NSColor *)bgColor
                                   textColor:(NSColor *)textColor
                                      target:(id)target
                                      action:(SEL)action {
    PrismPillButton *btn = [[PrismPillButton alloc] initWithFrame:frame];
    btn.bordered = NO;
    btn.wantsLayer = YES;
    btn.layer.backgroundColor = bgColor.CGColor;
    btn.layer.cornerRadius = 9.0;
    btn.layer.borderWidth = 1.0;
    btn.layer.borderColor = [NSColor colorWithWhite:1.0 alpha:0.12].CGColor;
    NSMutableParagraphStyle *para = [[NSMutableParagraphStyle alloc] init];
    para.alignment = NSTextAlignmentCenter;
    NSAttributedString *attr = [[NSAttributedString alloc]
        initWithString:title
            attributes:@{
                NSForegroundColorAttributeName : textColor,
                NSFontAttributeName : [NSFont systemFontOfSize:11.5 weight:NSFontWeightSemibold],
                NSParagraphStyleAttributeName : para,
            }];
    btn.attributedTitle = attr;
    btn.target = target;
    btn.action = action;
    return btn;
}

- (instancetype)initWithCallback:(phone_mcp_preview_action_cb)cb userData:(void *)ud {
    self = [super init];
    if (!self) {
        return nil;
    }
    _callback = cb;
    _userData = ud;

    const CGFloat cardW = 244.0;
    const CGFloat cardH = 528.0;
    NSRect screenFrame = NSMakeRect(0, 0, 1440, 900);
    NSScreen *mainScreen = [NSScreen mainScreen];
    if (mainScreen) {
        screenFrame = mainScreen.visibleFrame;
    }
    NSRect panelRect = NSMakeRect(
        NSMaxX(screenFrame) - cardW - 20.0,
        NSMinY(screenFrame) + 20.0,
        cardW,
        cardH
    );

    _panel = [[PrismFloatingPanel alloc]
        initWithContentRect:panelRect
                  styleMask:(NSWindowStyleMaskNonactivatingPanel | NSWindowStyleMaskBorderless)
                    backing:NSBackingStoreBuffered
                      defer:NO];
    _panel.floatingPanel = YES;
    _panel.level = NSFloatingWindowLevel;
    _panel.collectionBehavior =
        (NSWindowCollectionBehaviorCanJoinAllSpaces |
         NSWindowCollectionBehaviorFullScreenAuxiliary |
         NSWindowCollectionBehaviorStationary);
    _panel.hidesOnDeactivate = NO;
    _panel.becomesKeyOnlyIfNeeded = YES;
    _panel.movableByWindowBackground = YES;
    _panel.opaque = NO;
    _panel.backgroundColor = [NSColor clearColor];
    _panel.hasShadow = YES;

    NSVisualEffectView *bg =
        [[NSVisualEffectView alloc] initWithFrame:NSMakeRect(0, 0, cardW, cardH)];
    bg.material = NSVisualEffectMaterialHUDWindow;
    bg.blendingMode = NSVisualEffectBlendingModeBehindWindow;
    bg.state = NSVisualEffectStateActive;
    bg.appearance = [NSAppearance appearanceNamed:NSAppearanceNameVibrantDark];
    bg.wantsLayer = YES;
    bg.layer.cornerRadius = 16.0;
    bg.layer.masksToBounds = YES;
    bg.layer.borderWidth = 1.0;
    bg.layer.borderColor = [NSColor colorWithWhite:1.0 alpha:0.14].CGColor;
    bg.layer.backgroundColor = [NSColor colorWithCalibratedRed:0.04 green:0.05 blue:0.08 alpha:0.78].CGColor;

    // Header (top 48 pt: y = cardH - 48 .. cardH)
    _statusDot = [[NSView alloc] initWithFrame:NSMakeRect(14, cardH - 22, 8, 8)];
    _statusDot.wantsLayer = YES;
    _statusDot.layer.cornerRadius = 4.0;
    _statusDot.layer.backgroundColor =
        [NSColor colorWithCalibratedRed:0.16 green:0.84 blue:0.55 alpha:1.0].CGColor;
    [bg addSubview:_statusDot];

    _titleLabel = [PrismPreviewController
        makeLabelWithFrame:NSMakeRect(28, cardH - 25, 142, 16)
                  fontSize:12.0
                    weight:NSFontWeightSemibold
                     color:[NSColor colorWithWhite:0.96 alpha:1.0]];
    _titleLabel.stringValue = @"棱镜 · 副屏预览";
    [bg addSubview:_titleLabel];

    _subtitleLabel = [PrismPreviewController
        makeLabelWithFrame:NSMakeRect(28, cardH - 42, 142, 14)
                  fontSize:10.5
                    weight:NSFontWeightRegular
                     color:[NSColor colorWithWhite:0.68 alpha:1.0]];
    _subtitleLabel.stringValue = @"等待画面...";
    [bg addSubview:_subtitleLabel];

    _switchButton = [PrismPreviewController
        makePillButtonWithFrame:NSMakeRect(cardW - 72, cardH - 38, 60, 24)
                          title:@"切换"
                        bgColor:[NSColor colorWithCalibratedRed:0.16 green:0.20 blue:0.30 alpha:0.90]
                      textColor:[NSColor colorWithWhite:0.94 alpha:1.0]
                         target:self
                         action:@selector(onSwitchPressed:)];
    _switchButton.hidden = YES;
    [bg addSubview:_switchButton];

    // Center viewport bezel (y = 54 .. cardH - 54 -> height 420)
    NSRect frameRect = NSMakeRect(12, 54, cardW - 24, cardH - 108);
    NSView *bezel = [[NSView alloc] initWithFrame:frameRect];
    bezel.wantsLayer = YES;
    bezel.layer.cornerRadius = 12.0;
    bezel.layer.masksToBounds = YES;
    bezel.layer.backgroundColor =
        [NSColor colorWithCalibratedRed:0.035 green:0.045 blue:0.07 alpha:1.0].CGColor;
    bezel.layer.borderWidth = 1.0;
    bezel.layer.borderColor = [NSColor colorWithWhite:1.0 alpha:0.08].CGColor;

    _imageView = [[NSImageView alloc] initWithFrame:bezel.bounds];
    _imageView.imageScaling = NSImageScaleProportionallyUpOrDown;
    _imageView.imageAlignment = NSImageAlignCenter;
    [bezel addSubview:_imageView];

    _redactedLabel = [[NSTextField alloc]
        initWithFrame:NSMakeRect(14, (frameRect.size.height - 64.0) / 2.0, frameRect.size.width - 28.0, 64.0)];
    _redactedLabel.editable = NO;
    _redactedLabel.selectable = NO;
    _redactedLabel.bezeled = NO;
    _redactedLabel.drawsBackground = NO;
    _redactedLabel.alignment = NSTextAlignmentCenter;
    _redactedLabel.font = [NSFont systemFontOfSize:12.5 weight:NSFontWeightMedium];
    _redactedLabel.textColor = [NSColor colorWithCalibratedRed:0.98 green:0.78 blue:0.32 alpha:1.0];
    _redactedLabel.maximumNumberOfLines = 3;
    _redactedLabel.stringValue = @"敏感界面已屏蔽\n金融 / FLAG_SECURE 保护中";
    _redactedLabel.hidden = YES;
    [bezel addSubview:_redactedLabel];
    [bg addSubview:bezel];

    // Bottom buttons (y = 12 .. 42, height 30)
    CGFloat btnW = (cardW - 32.0) / 2.0;
    _silenceButton = [PrismPreviewController
        makePillButtonWithFrame:NSMakeRect(12, 12, btnW, 30)
                          title:@"静默隐藏"
                        bgColor:[NSColor colorWithCalibratedRed:0.15 green:0.17 blue:0.23 alpha:0.95]
                      textColor:[NSColor colorWithWhite:0.92 alpha:1.0]
                         target:self
                         action:@selector(onSilencePressed:)];
    [bg addSubview:_silenceButton];

    _pauseButton = [PrismPreviewController
        makePillButtonWithFrame:NSMakeRect(20 + btnW, 12, btnW, 30)
                          title:@"紧急暂停"
                        bgColor:[NSColor colorWithCalibratedRed:0.78 green:0.16 blue:0.20 alpha:0.95]
                      textColor:[NSColor whiteColor]
                         target:self
                         action:@selector(onPausePressed:)];
    [bg addSubview:_pauseButton];

    _panel.contentView = bg;
    [_panel orderOut:nil];
    return self;
}

- (void)emitAction:(int)actionCode {
    phone_mcp_preview_action_cb cb = NULL;
    void *ud = NULL;
    if (gStateLock) {
        @synchronized(gStateLock) {
            if (!gStopRequested) {
                cb = _callback;
                ud = _userData;
            }
        }
    }
    if (cb) {
        cb(actionCode, ud);
    }
}

- (void)onSwitchPressed:(id)sender {
    (void)sender;
    [self emitAction:ACTION_SWITCH_VD];
}

- (void)onSilencePressed:(id)sender {
    (void)sender;
    [_panel orderOut:nil];
    [self emitAction:ACTION_SILENCE];
}

- (void)onPausePressed:(id)sender {
    (void)sender;
    _subtitleLabel.stringValue = @"正在紧急暂停...";
    [self emitAction:ACTION_EMERGENCY_PAUSE];
}

- (void)enqueueUpdate:(PrismPendingUpdate *)update {
    BOOL shouldSchedule = NO;
    @synchronized(self) {
        _pending = update;
        if (!_renderScheduled) {
            _renderScheduled = YES;
            shouldSchedule = YES;
        }
    }
    if (shouldSchedule) {
        dispatch_async(dispatch_get_main_queue(), ^{
            [self applyPendingOnMain];
        });
    }
}

- (void)applyPendingOnMain {
    PrismPendingUpdate *u = nil;
    @synchronized(self) {
        u = _pending;
        _pending = nil;
        _renderScheduled = NO;
    }
    if (!u) {
        return;
    }
    if (!u.visible) {
        _imageView.image = nil;
        [_panel orderOut:nil];
        return;
    }

    if (u.title.length > 0) {
        _titleLabel.stringValue = u.title;
    }
    if (u.subtitle.length > 0) {
        _subtitleLabel.stringValue = u.subtitle;
    }
    if (u.switchLabel.length > 0) {
        NSMutableParagraphStyle *para = [[NSMutableParagraphStyle alloc] init];
        para.alignment = NSTextAlignmentCenter;
        _switchButton.attributedTitle = [[NSAttributedString alloc]
            initWithString:u.switchLabel
                attributes:@{
                    NSForegroundColorAttributeName : [NSColor colorWithWhite:0.94 alpha:1.0],
                    NSFontAttributeName : [NSFont systemFontOfSize:10.5 weight:NSFontWeightSemibold],
                    NSParagraphStyleAttributeName : para,
                }];
        _switchButton.hidden = NO;
    } else {
        _switchButton.hidden = YES;
    }

    if (u.redacted) {
        _imageView.image = nil;
        _redactedLabel.hidden = NO;
        _statusDot.layer.backgroundColor =
            [NSColor colorWithCalibratedRed:0.98 green:0.72 blue:0.20 alpha:1.0].CGColor;
    } else {
        _redactedLabel.hidden = YES;
        _statusDot.layer.backgroundColor =
            [NSColor colorWithCalibratedRed:0.16 green:0.84 blue:0.55 alpha:1.0].CGColor;
        if (u.jpegData.length > 0) {
            NSImage *img = [[NSImage alloc] initWithData:u.jpegData];
            if (img) {
                _imageView.image = img;
            }
        }
    }

    if (!_panel.isVisible) {
        [_panel orderFrontRegardless];
    }
}

@end

static PrismPreviewController *gPreviewController = nil;

static void tearDownAndStopAppOnMain(void) {
    PrismPreviewController *ctrl = nil;
    if (gStateLock) {
        @synchronized(gStateLock) {
            ctrl = gPreviewController;
            if (ctrl) {
                ctrl.callback = NULL;
                ctrl.userData = NULL;
            }
            gPreviewController = nil;
        }
    }
    if (ctrl) {
        [ctrl.panel orderOut:nil];
    }
    [NSApp stop:nil];
    NSEvent *wakeup = [NSEvent otherEventWithType:NSEventTypeApplicationDefined
                                         location:NSZeroPoint
                                    modifierFlags:0
                                        timestamp:0
                                     windowNumber:0
                                          context:nil
                                          subtype:0
                                            data1:0
                                            data2:0];
    if (wakeup) {
        [NSApp postEvent:wakeup atStart:YES];
    }
}

int phone_mcp_macos_has_gui_session(void) {
    @autoreleasepool {
        CFDictionaryRef dict = CGSessionCopyCurrentDictionary();
        if (!dict) {
            return 0;
        }
        CFRelease(dict);
        return 1;
    }
}

void phone_mcp_preview_init(phone_mcp_preview_action_cb cb, void *user_data) {
    @autoreleasepool {
        static dispatch_once_t onceToken;
        dispatch_once(&onceToken, ^{
            gStateLock = [[NSObject alloc] init];
        });
        @synchronized(gStateLock) {
            gStopRequested = NO;
            gLoopEntered = NO;
        }
        NSApplication *app = [NSApplication sharedApplication];
        [app setActivationPolicy:NSApplicationActivationPolicyAccessory];
        PrismPreviewController *ctrl =
            [[PrismPreviewController alloc] initWithCallback:cb userData:user_data];
        @synchronized(gStateLock) {
            gPreviewController = ctrl;
        }
        [app finishLaunching];
    }
}

void phone_mcp_preview_run_loop(void) {
    @autoreleasepool {
        if (!gStateLock) {
            return;
        }
        BOOL alreadyStopped = NO;
        @synchronized(gStateLock) {
            alreadyStopped = gStopRequested;
        }
        if (alreadyStopped) {
            tearDownAndStopAppOnMain();
            return;
        }

        // Executes on the main queue ONLY after `[NSApp run]` begins pumping events, so
        // `[NSApp stop:nil]` is never lost to `[NSApp run]`'s entry reset.
        dispatch_async(dispatch_get_main_queue(), ^{
            BOOL needStop = NO;
            @synchronized(gStateLock) {
                gLoopEntered = YES;
                needStop = gStopRequested;
            }
            if (needStop) {
                tearDownAndStopAppOnMain();
            }
        });

        [NSApp run];

        PrismPreviewController *ctrl = nil;
        @synchronized(gStateLock) {
            ctrl = gPreviewController;
            if (ctrl) {
                ctrl.callback = NULL;
                ctrl.userData = NULL;
            }
            gPreviewController = nil;
            gLoopEntered = NO;
        }
        if (ctrl) {
            [ctrl.panel orderOut:nil];
        }
    }
}

void phone_mcp_preview_stop(void) {
    if (!gStateLock) {
        return;
    }
    BOOL loopEntered = NO;
    @synchronized(gStateLock) {
        gStopRequested = YES;
        if (gPreviewController) {
            gPreviewController.callback = NULL;
            gPreviewController.userData = NULL;
        }
        loopEntered = gLoopEntered;
    }
    if (loopEntered) {
        dispatch_async(dispatch_get_main_queue(), ^{
            tearDownAndStopAppOnMain();
        });
    }
}

void phone_mcp_preview_update(
    int visible,
    int redacted,
    const char *title_utf8,
    const char *subtitle_utf8,
    const char *switch_label_utf8,
    const unsigned char *jpeg_bytes,
    size_t jpeg_len
) {
    @autoreleasepool {
        if (!gStateLock) {
            return;
        }
        PrismPreviewController *ctrl = nil;
        @synchronized(gStateLock) {
            if (!gStopRequested) {
                ctrl = gPreviewController;
            }
        }
        if (!ctrl) {
            return;
        }
        PrismPendingUpdate *u = [[PrismPendingUpdate alloc] init];
        u.visible = (visible != 0);
        u.redacted = (redacted != 0);
        u.title = safeUtf8(title_utf8);
        u.subtitle = safeUtf8(subtitle_utf8);
        u.switchLabel = safeUtf8(switch_label_utf8);
        if (jpeg_bytes && jpeg_len > 0) {
            u.jpegData = [NSData dataWithBytes:jpeg_bytes length:jpeg_len];
        }
        [ctrl enqueueUpdate:u];
    }
}
