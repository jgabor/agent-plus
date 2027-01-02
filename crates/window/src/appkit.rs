//! The window. It speaks to AppKit through the `objc2` crates, which are Rust
//! all the way down to the system's own libraries. They have none of what says
//! which keyboard layout you use, so that is declared here.
//!
//! AppKit works only on the process's main thread. So [`Window::open`] and
//! [`Window::wait`] run there, and `wait` holds it until the window closes.
//! Every other thread has a [`Handle`], which says what changed on the
//! screen, and closes the window. What it says waits for the main thread,
//! merged, so a screen that changes often holds no more of its memory.
//!
//! The window scales the screen to its own size, as the one on Linux does:
//! each pixel of the window shows the screen's pixel under its center. Its
//! title is the caller's alone.
//!
//! Your pointer, scaled back to the screen, and your keys, as key positions,
//! go to the caller's [`Desktop`], and so do the keymap of your keyboard
//! layout and whether Caps Lock is on, so that those positions type what they
//! type for you. Another window may have sent its own since, and Caps Lock may
//! have changed in another app, so both go again each time the window gets
//! your keyboard or a click.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::c_void;
use std::io;
use std::mem;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate,
    NSApplicationTerminateReply, NSBackingStoreType, NSEvent, NSEventModifierFlags, NSEventType,
    NSGraphicsContext, NSView, NSWindow, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_core_foundation::{CFData, CFRetained, CFString, CFType};
use objc2_core_graphics::{
    CGBitmapInfo, CGColorRenderingIntent, CGColorSpace, CGContext, CGDataProvider, CGImage,
    CGImageAlphaInfo, CGImageByteOrderInfo, CGInterpolationQuality, CGSessionCopyCurrentDictionary,
    kCGColorSpaceSRGB,
};
use objc2_foundation::{
    NSDistributedNotificationCenter, NSNotification, NSNotificationName, NSObject,
    NSObjectProtocol, NSPoint, NSRect, NSSize, NSString,
};
use vmm::input::{
    ABS_X, ABS_Y, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, EV_ABS, EV_KEY, EV_REL, Event, Kind, REL_HWHEEL,
    REL_WHEEL,
};

use crate::keymap::{CHARACTERS, Typed, keymap, locks, placed, position, released_by_command};

/// The bytes of a pixel, which are blue, green, red, and one that means
/// nothing.
const PIXEL: usize = 4;

/// How far a scroll that comes without steps, such as a trackpad's, goes for
/// one step of the wheel, in points.
const WHEEL_STEP: f64 = 15.0;
/// Caps Lock's virtual key code.
const CAPS_LOCK: u16 = 0x39;
/// The virtual key codes of the modifiers, the bit that says that each is held,
/// in the half of an event's flags that depends on the device, and AppKit's own
/// flag, which doesn't tell the left key from the right. IOKit's `IOLLEvent.h`
/// names the bits, such as `NX_DEVICELSHIFTKEYMASK`.
const MODIFIERS: [(u16, usize, NSEventModifierFlags); 8] = [
    (0x3b, 0x1, NSEventModifierFlags::Control),
    (0x38, 0x2, NSEventModifierFlags::Shift),
    (0x3c, 0x4, NSEventModifierFlags::Shift),
    (0x37, 0x8, NSEventModifierFlags::Command),
    (0x36, 0x10, NSEventModifierFlags::Command),
    (0x3a, 0x20, NSEventModifierFlags::Option),
    (0x3d, 0x40, NSEventModifierFlags::Option),
    (0x3e, 0x2000, NSEventModifierFlags::Control),
];

/// What a window passes your pointer, your keys, and your keyboard layout to.
/// The window calls it on the main thread.
pub trait Desktop: 'static {
    /// Sends `events` to the keyboard or the pointer, which reports them as
    /// one.
    fn send(&self, device: Kind, events: &[Event]);
    /// Gives the keyboard your layout's keymap, as XKB text, or its default
    /// layout for an empty one. One that the keyboard has already changes
    /// nothing.
    fn keymap(&self, keymap: &[u8]);
    /// Has Caps Lock and Num Lock on or off as `locked`, a mask of the
    /// modifiers of the keymap that the keyboard last got, has them.
    fn lock(&self, locked: u32);
    /// Tells you what the window did in place of what you asked.
    fn tell(&self, message: &str);
}

/// The memory that holds a screen, as rows of pixels from the top, each from
/// the left, with nothing between two rows.
///
/// # Safety
///
/// [`pixels`](Self::pixels) has to give the same bytes each time. They have
/// to be readable until this is dropped, and can change at any time.
pub unsafe trait Pixels: Send + Sync + 'static {
    fn pixels(&self) -> *const [u8];
}

/// Says whether there is a desktop that a window can open on, which is one
/// that someone is signed in to. With none, the error's kind is `NotFound`.
pub fn find_desktop() -> io::Result<()> {
    match CGSessionCopyCurrentDictionary() {
        Some(_) => Ok(()),
        None => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "a window needs a desktop that someone is signed in to",
        )),
    }
}

thread_local! {
    /// The windows that are open, by number, on the main thread, where a
    /// [`Handle`] finds its own.
    static OPEN: RefCell<BTreeMap<u64, Retained<View>>> = const { RefCell::new(BTreeMap::new()) };
    /// What answers Quit, which AppKit itself doesn't hold.
    static QUIT: OnceCell<Retained<Quit>> = const { OnceCell::new() };
}

/// A window, on the main thread. Dropping it closes it. AppKit lets go of the
/// screen's memory only if the caller has an autorelease pool around it all.
pub struct Window {
    window: Retained<NSWindow>,
    view: Retained<View>,
}

impl Window {
    /// Opens a window titled `title`, which shows the screen that `pixels`
    /// holds, `size` pixels wide and high, and passes your input to `desktop`,
    /// which has your keyboard layout once this returns. No display shows the
    /// window before [`Window::show`]. With no desktop to open on, the error's
    /// kind is `NotFound`, and when `pixels` isn't exactly that large, it is
    /// `InvalidInput`.
    pub fn open(
        title: &str,
        size: (u32, u32),
        pixels: Arc<dyn Pixels>,
        desktop: impl Desktop,
    ) -> io::Result<Self> {
        let Some(main) = MainThreadMarker::new() else {
            return Err(io::Error::other("a window opens only on the main thread"));
        };
        let bytes = (size.0 as usize)
            .checked_mul(size.1 as usize)
            .and_then(|count| count.checked_mul(PIXEL));
        if bytes != Some(pixels.pixels().len()) || bytes == Some(0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a window's memory has to hold its screen, and no more",
            ));
        }
        find_desktop()?;
        // AppKit has to know of the process before its first window.
        let app = NSApplication::sharedApplication(main);
        QUIT.with(|quit| {
            let quit = quit.get_or_init(|| {
                let quit = Quit::alloc(main).set_ivars(());
                // SAFETY: this is `NSObject`'s own initializer.
                unsafe { msg_send![super(quit), init] }
            });
            app.setDelegate(Some(ProtocolObject::from_ref(&**quit)));
        });
        static NUMBER: AtomicU64 = AtomicU64::new(0);
        let shown = Shown {
            number: NUMBER.fetch_add(1, Ordering::Relaxed),
            size,
            pixels,
            changed: Arc::default(),
            closed: Cell::new(false),
            desktop: Box::new(desktop),
            input: RefCell::default(),
        };
        let content = NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(size.0.into(), size.1.into()),
        );
        let view = View::alloc(main).set_ivars(shown);
        // SAFETY: this is `NSView`'s own initializer, and its type is right.
        let view: Retained<View> = unsafe { msg_send![super(view), initWithFrame: content] };
        // SAFETY: the window isn't released when it closes, as set below.
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(main),
                content,
                NSWindowStyleMask::Titled
                    | NSWindowStyleMask::Closable
                    | NSWindowStyleMask::Miniaturizable
                    | NSWindowStyleMask::Resizable,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        // SAFETY: `Window` holds the window, so closing it must not free it.
        unsafe { window.setReleasedWhenClosed(false) };
        window.setTitle(&NSString::from_str(title));
        window.setContentView(Some(&view));
        window.setDelegate(Some(ProtocolObject::from_ref(&*view)));
        window.setAcceptsMouseMovedEvents(true);
        window.makeFirstResponder(Some(&view));
        // SAFETY: the view has the method, and stops listening as it closes.
        unsafe {
            NSDistributedNotificationCenter::defaultCenter().addObserver_selector_name_object(
                &view,
                sel!(layoutChanged:),
                Some(kTISNotifySelectedKeyboardInputSourceChanged),
                None,
            );
        }
        view.use_layout();
        OPEN.with_borrow_mut(|open| open.insert(view.ivars().number, view.clone()));
        Ok(Self { window, view })
    }

    /// What other threads use the window with.
    pub fn handle(&self) -> Handle {
        let shown = self.view.ivars();
        Handle {
            number: shown.number,
            changed: shown.changed.clone(),
        }
    }

    /// Shows the window on the display, in front, and asks for the keyboard,
    /// which macOS may leave with the app that has it.
    pub fn show(&self) {
        let app = NSApplication::sharedApplication(self.window.mtm());
        // A program with no bundle can't have the keyboard until it says that
        // it is an app.
        app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
        self.window.center();
        self.window.makeKeyAndOrderFront(None);
        app.activate();
    }

    /// Runs the window until you close it, or quit the app that it makes of
    /// the process, or [`Handle::close`] closes it.
    pub fn wait(self) {
        let app = NSApplication::sharedApplication(self.window.mtm());
        // Another window that closes ends the loop too.
        while !self.view.ivars().closed.get() {
            app.run();
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        if !self.view.ivars().closed.get() {
            self.window.close();
        }
    }
}

/// A window, for every thread. Once the window has closed, it does nothing.
#[derive(Clone)]
pub struct Handle {
    number: u64,
    changed: Arc<Changed>,
}

impl Handle {
    /// Says that a part of the screen changed, as its left, top, width, and
    /// height in pixels. The window draws it again.
    pub fn changed(&self, [left, top, width, height]: [u32; 4]) {
        let part = [
            left,
            top,
            left.saturating_add(width),
            top.saturating_add(height),
        ];
        let mut changed = self
            .changed
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let told = changed.is_some();
        *changed = Some(changed.map_or(part, |before| union(before, part)));
        drop(changed);
        if !told {
            self.on_main(View::draw_changed);
        }
    }

    /// Closes the window, if it is still open.
    pub fn close(&self) {
        self.on_main(View::close);
    }

    /// Runs `act` on the main thread, if the window is open then.
    fn on_main(&self, act: impl FnOnce(&View) + Send + 'static) {
        let number = self.number;
        DispatchQueue::main().exec_async(move || {
            // The window leaves the list while it closes, in `act`.
            let view = OPEN.with_borrow(|open| open.get(&number).cloned());
            if let Some(view) = view {
                act(&view);
            }
        });
    }
}

/// The part of the screen that changed since the window last heard of one, as
/// its left, top, right, and bottom.
#[derive(Default)]
struct Changed(Mutex<Option<[u32; 4]>>);

fn union(a: [u32; 4], b: [u32; 4]) -> [u32; 4] {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}

/// What a window's view shows.
struct Shown {
    number: u64,
    size: (u32, u32),
    pixels: Arc<dyn Pixels>,
    changed: Arc<Changed>,
    closed: Cell<bool>,
    desktop: Box<dyn Desktop>,
    input: RefCell<Input>,
}

/// What a window knows of your pointer and keys.
#[derive(Default)]
struct Input {
    /// The keys and the buttons that the desktop has heard pressed and not
    /// released.
    keys: BTreeSet<u16>,
    buttons: BTreeSet<u16>,
    /// How far each scroll has gone past its last whole step, vertical first.
    wheel: [f64; 2],
    /// Whether the window has your keyboard.
    focused: bool,
    /// The shape of the keyboard that the desktop has the keymap of.
    shape: u32,
    /// What you last heard of your layout, so that you hear it once.
    told: Option<&'static str>,
}

define_class!(
    // SAFETY: `NSView` can have subclasses, and this one has no `Drop`.
    #[unsafe(super = NSView)]
    #[thread_kind = MainThreadOnly]
    #[name = "AgentPlusView"]
    #[ivars = Shown]
    struct View;

    // SAFETY: the protocol asks for nothing.
    unsafe impl NSObjectProtocol for View {}

    impl View {
        // SAFETY: the signature is `NSView`'s.
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _changed: NSRect) {
            self.draw();
        }

        // SAFETY: the signature is `NSView`'s.
        #[unsafe(method(isOpaque))]
        fn is_opaque(&self) -> bool {
            true
        }

        // SAFETY: the signature is `NSResponder`'s.
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        /// AppKit would keep a click that brings the window to the front.
        // SAFETY: the signature is `NSView`'s.
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        // SAFETY: the signature is `NSResponder`'s.
        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            // The title bar's moves come here too.
            if self.is_over(event) {
                self.point(event);
            }
        }

        // SAFETY: the signature is `NSResponder`'s.
        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            self.point(event);
        }

        // SAFETY: the signature is `NSResponder`'s.
        #[unsafe(method(rightMouseDragged:))]
        fn right_mouse_dragged(&self, event: &NSEvent) {
            self.point(event);
        }

        // SAFETY: the signature is `NSResponder`'s.
        #[unsafe(method(otherMouseDragged:))]
        fn other_mouse_dragged(&self, event: &NSEvent) {
            self.point(event);
        }

        // SAFETY: the signature is `NSResponder`'s.
        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            self.button(event, BTN_LEFT, true);
        }

        // SAFETY: the signature is `NSResponder`'s.
        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            self.button(event, BTN_LEFT, false);
        }

        // SAFETY: the signature is `NSResponder`'s.
        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, event: &NSEvent) {
            self.button(event, BTN_RIGHT, true);
        }

        // SAFETY: the signature is `NSResponder`'s.
        #[unsafe(method(rightMouseUp:))]
        fn right_mouse_up(&self, event: &NSEvent) {
            self.button(event, BTN_RIGHT, false);
        }

        // SAFETY: the signature is `NSResponder`'s.
        #[unsafe(method(otherMouseDown:))]
        fn other_mouse_down(&self, event: &NSEvent) {
            self.other_button(event, true);
        }

        // SAFETY: the signature is `NSResponder`'s.
        #[unsafe(method(otherMouseUp:))]
        fn other_mouse_up(&self, event: &NSEvent) {
            self.other_button(event, false);
        }

        // SAFETY: the signature is `NSResponder`'s.
        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            self.scroll(event);
        }

        // SAFETY: the signature is `NSResponder`'s.
        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            self.press(event);
        }

        // SAFETY: the signature is `NSResponder`'s.
        #[unsafe(method(keyUp:))]
        fn key_up(&self, event: &NSEvent) {
            if let Some(code) = self.position(event.keyCode()) {
                self.key(code, false);
            }
        }

        // SAFETY: the signature is `NSResponder`'s.
        #[unsafe(method(flagsChanged:))]
        fn flags_changed(&self, event: &NSEvent) {
            self.modifier(event);
        }

        // SAFETY: the signature is that of a notification's method.
        #[unsafe(method(layoutChanged:))]
        fn layout_changed(&self, _notification: &NSNotification) {
            // Without your keyboard, another window may have it.
            if self.ivars().input.borrow().focused {
                self.use_layout();
            }
        }
    }

    // SAFETY: the signature is the protocol's.
    unsafe impl NSWindowDelegate for View {
        #[unsafe(method(windowDidBecomeKey:))]
        fn window_did_become_key(&self, _notification: &NSNotification) {
            self.ivars().input.borrow_mut().focused = true;
            self.use_layout();
        }

        #[unsafe(method(windowDidResignKey:))]
        fn window_did_resign_key(&self, _notification: &NSNotification) {
            self.ivars().input.borrow_mut().focused = false;
            self.let_go();
        }

        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            // SAFETY: the view is what listens.
            unsafe { NSDistributedNotificationCenter::defaultCenter().removeObserver(self) };
            self.let_go();
            self.ivars().closed.set(true);
            OPEN.with_borrow_mut(|open| open.remove(&self.ivars().number));
            stop(self.mtm());
        }
    }
);

define_class!(
    // SAFETY: `NSObject` can have subclasses, and this one has no `Drop`.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[name = "AgentPlusQuit"]
    struct Quit;

    // SAFETY: the protocol asks for nothing.
    unsafe impl NSObjectProtocol for Quit {}

    // SAFETY: the signature is the protocol's.
    unsafe impl NSApplicationDelegate for Quit {
        /// AppKit would end the process, and everything else that it does.
        /// Quit closes the windows, and leaves the rest to the caller. A
        /// logout asks the same way, so an open window stops the first one.
        #[unsafe(method(applicationShouldTerminate:))]
        fn should_terminate(&self, _app: &NSApplication) -> NSApplicationTerminateReply {
            let open: Vec<_> = OPEN.with_borrow(|open| open.values().cloned().collect());
            for view in open {
                view.close();
            }
            NSApplicationTerminateReply::TerminateCancel
        }
    }
);

impl View {
    /// Closes the view's window.
    fn close(&self) {
        if let Some(window) = self.window() {
            window.close();
        }
    }

    /// Draws the screen into the view. AppKit keeps what is drawn to the part
    /// that it asked for.
    fn draw(&self) {
        let Some(context) = NSGraphicsContext::currentContext() else {
            return;
        };
        let context = context.CGContext();
        // Without this, a pixel between two of the screen's is a mix of them.
        CGContext::set_interpolation_quality(Some(&context), CGInterpolationQuality::None);
        CGContext::draw_image(Some(&context), self.bounds(), self.image().as_deref());
    }

    /// The screen, as it is now. Core Graphics may keep what it read of an
    /// image, so each drawing has an image of its own.
    fn image(&self) -> Option<CFRetained<CGImage>> {
        let Shown { size, pixels, .. } = self.ivars();
        let (width, height) = (size.0 as usize, size.1 as usize);
        let held = Box::into_raw(Box::new(pixels.clone()));
        // SAFETY: `Pixels` keeps the bytes readable until it is dropped, and
        // `release` drops this clone of it once Core Graphics is done.
        let provider = unsafe {
            CGDataProvider::with_data(
                held.cast(),
                pixels.pixels().cast(),
                pixels.pixels().len(),
                Some(release),
            )
        };
        // SAFETY: the name is a constant of Core Graphics.
        let colors = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }));
        // SAFETY: a null `decode` changes no color, and the provider has all
        // of the bytes that the sizes ask for.
        unsafe {
            CGImage::new(
                width,
                height,
                8,
                8 * PIXEL,
                width * PIXEL,
                colors.as_deref(),
                CGBitmapInfo(
                    CGImageByteOrderInfo::Order32Little.0 | CGImageAlphaInfo::NoneSkipFirst.0,
                ),
                provider.as_deref(),
                ptr::null(),
                false,
                CGColorRenderingIntent::RenderingIntentDefault,
            )
        }
    }

    /// Has AppKit draw the part of the view that shows what changed.
    fn draw_changed(&self) {
        let shown = self.ivars();
        let changed = (shown.changed.0.lock())
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some([left, top, right, bottom]) = changed else {
            return;
        };
        let size = self.bounds().size;
        let across = |at: u32| f64::from(at) * size.width / f64::from(shown.size.0);
        // The view counts from its bottom, and the screen from its top.
        let up = |at: u32| size.height - f64::from(at) * size.height / f64::from(shown.size.1);
        let (left, right) = (across(left).floor(), across(right).ceil());
        let (bottom, top) = (up(bottom).floor(), up(top).ceil());
        self.setNeedsDisplayInRect(NSRect::new(
            NSPoint::new(left, bottom),
            NSSize::new(right - left, top - bottom),
        ));
    }

    fn send(&self, device: Kind, kind: u16, code: u16, value: i32) {
        let event = Event { kind, code, value };
        self.ivars().desktop.send(device, &[event]);
    }

    /// Where the pointer was at `event`, from the view's top left corner.
    fn place(&self, event: &NSEvent) -> (f64, f64) {
        let at = self.convertPoint_fromView(event.locationInWindow(), None);
        (at.x, self.bounds().size.height - at.y)
    }

    fn is_over(&self, event: &NSEvent) -> bool {
        let ((x, y), size) = (self.place(event), self.bounds().size);
        (0.0..size.width).contains(&x) && (0.0..size.height).contains(&y)
    }

    /// Moves the desktop's pointer to the screen's pixel under yours, or the
    /// nearest one while you drag past the window's edge.
    fn point(&self, event: &NSEvent) {
        let ((x, y), window) = (self.place(event), self.bounds().size);
        let screen = self.ivars().size;
        let scaled = |at: f64, window: f64, screen: u32| {
            let at = (at * f64::from(screen) / window.max(1.0)).floor();
            at.clamp(0.0, f64::from(screen - 1)) as i32
        };
        let axis = |code, value| Event {
            kind: EV_ABS,
            code,
            value,
        };
        let events = [
            axis(ABS_X, scaled(x, window.width, screen.0)),
            axis(ABS_Y, scaled(y, window.height, screen.1)),
        ];
        self.ivars().desktop.send(Kind::Pointer, &events);
    }

    fn button(&self, event: &NSEvent, code: u16, pressed: bool) {
        if pressed {
            // The window may have had your keyboard for long, while another
            // sent its layout, so a click says too that you type here now.
            self.use_layout();
        }
        // A click that brings the window to the front comes with no move.
        self.point(event);
        if hold(&mut self.ivars().input.borrow_mut().buttons, code, pressed) {
            self.send(Kind::Pointer, EV_KEY, code, i32::from(pressed));
        }
    }

    /// The desktop's pointer has three buttons, and AppKit counts from 0.
    fn other_button(&self, event: &NSEvent, pressed: bool) {
        if event.buttonNumber() == 2 {
            self.button(event, BTN_MIDDLE, pressed);
        }
    }

    /// Turns the desktop's wheel. AppKit's scroll is positive up and left, and
    /// the wheel's steps are positive up and right.
    fn scroll(&self, event: &NSEvent) {
        // A window without your keyboard gets your scrolls, but not your moves.
        if self.is_over(event) {
            self.point(event);
        }
        let smooth = event.hasPreciseScrollingDeltas();
        for (axis, code, delta) in [
            (0, REL_WHEEL, event.scrollingDeltaY()),
            (1, REL_HWHEEL, -event.scrollingDeltaX()),
        ] {
            let steps = if smooth {
                let turned = &mut self.ivars().input.borrow_mut().wheel[axis];
                *turned += delta;
                let steps = (*turned / WHEEL_STEP).trunc();
                *turned -= steps * WHEEL_STEP;
                steps
            } else if delta == 0.0 {
                0.0
            } else {
                // macOS makes a slow turn's step less than a line.
                delta.signum() * delta.abs().round().max(1.0)
            };
            if steps != 0.0 {
                self.send(Kind::Pointer, EV_REL, code, steps as i32);
            }
        }
    }

    fn key(&self, code: u16, pressed: bool) {
        if hold(&mut self.ivars().input.borrow_mut().keys, code, pressed) {
            self.send(Kind::Keyboard, EV_KEY, code, i32::from(pressed));
        }
    }

    /// Where the keyboard that the desktop has the keymap of has `key`.
    fn position(&self, key: u16) -> Option<u16> {
        position(key, self.ivars().input.borrow().shape == ISO)
    }

    /// Presses the key of a `keyDown:`. The desktop repeats a held key itself.
    fn press(&self, event: &NSEvent) {
        if event.isARepeat() {
            return;
        }
        // You can type on another keyboard than before.
        if shape() != self.ivars().input.borrow().shape {
            self.use_layout();
        }
        let Some(code) = self.position(event.keyCode()) else {
            return;
        };
        self.key(code, true);
        // AppKit says nothing of a key that you release while Command is held.
        let flags = event.modifierFlags();
        if flags.contains(NSEventModifierFlags::Command) && released_by_command(code) {
            self.key(code, false);
        }
    }

    /// Presses or releases the key of a `flagsChanged:`.
    fn modifier(&self, event: &NSEvent) {
        let (key, flags) = (event.keyCode(), event.modifierFlags());
        let Some(code) = self.position(key) else {
            return;
        };
        if key == CAPS_LOCK {
            // This comes once each time that Caps Lock goes on or off. The
            // key changes the desktop's too, which may not have been the same.
            self.key(code, true);
            self.key(code, false);
            self.lock(flags);
        } else if let Some((_, bit, flag)) = MODIFIERS.iter().find(|(known, ..)| *known == key) {
            let mut sides = MODIFIERS.iter().filter(|(.., other)| other == flag);
            if !flags.contains(*flag) {
                let sides: Vec<_> = sides.map(|(key, ..)| self.position(*key)).collect();
                self.let_go_of_keys(|code| sides.contains(&Some(code)));
                return;
            }
            // An event that a program made may have AppKit's flag alone.
            let pressed = flags.0 & bit != 0 || sides.all(|(_, bit, _)| flags.0 & bit == 0);
            if pressed && flags.contains(NSEventModifierFlags::Command) {
                // As in `press`, for the keys that you held before Command.
                self.let_go_of_keys(released_by_command);
            }
            self.key(code, pressed);
        }
    }

    /// Lets go of each key and button that the desktop has heard held, so none
    /// stays down there.
    fn let_go(&self) {
        let buttons = mem::take(&mut self.ivars().input.borrow_mut().buttons);
        for button in buttons {
            self.send(Kind::Pointer, EV_KEY, button, 0);
        }
        self.let_go_of_keys(|_| true);
    }

    fn let_go_of_keys(&self, which: impl Fn(u16) -> bool) {
        let keys = self.ivars().input.borrow().keys.clone();
        for code in keys.into_iter().filter(|code| which(*code)) {
            self.key(code, false);
        }
    }

    /// Has the desktop's locks be as `flags` has Caps Lock.
    fn lock(&self, flags: NSEventModifierFlags) {
        let caps_lock = flags.contains(NSEventModifierFlags::CapsLock);
        self.ivars().desktop.lock(locks(caps_lock));
    }

    /// Has the desktop use your keyboard layout and your Caps Lock, in place
    /// of any other window's, and tells you once if it can't use the layout.
    fn use_layout(&self) {
        let Shown { desktop, input, .. } = self.ivars();
        let shape = shape();
        if mem::replace(&mut input.borrow_mut().shape, shape) != shape {
            // You would release these where the desktop hasn't heard them held.
            self.let_go_of_keys(|code| placed(code, true) != code);
        }
        let iso = shape == ISO;
        let (keymap, why) = match Layout::current() {
            Some(layout) => {
                let typed = |key, shift, option| layout.typed(key, shift, option);
                keymap(Some(&typed), iso)
            }
            None => keymap(None, iso),
        };
        let told = mem::replace(&mut input.borrow_mut().told, why);
        if let Some(why) = why.filter(|_| told != why) {
            desktop.tell(why);
        }
        desktop.keymap(keymap.as_bytes());
        // A new keymap starts with no lock on, so they come after it.
        self.lock(NSEvent::modifierFlags_class());
    }
}

/// Keeps in `held` whether `code` is, and returns whether that changed.
fn hold(held: &mut BTreeSet<u16>, code: u16, pressed: bool) -> bool {
    match pressed {
        true => held.insert(code),
        false => held.remove(&code),
    }
}

// What `TextInputSources.h`, `Events.h`, `Keyboards.h`, and
// `UnicodeUtilities.h` declare. All of it is for the main thread alone.
#[link(name = "Carbon", kind = "framework")]
unsafe extern "C-unwind" {
    static kTISPropertyUnicodeKeyLayoutData: &'static CFString;
    /// A `CFStringRef`, which is an `NSString` too.
    static kTISNotifySelectedKeyboardInputSourceChanged: &'static NSNotificationName;

    /// The caller owns what it returns.
    fn TISCopyCurrentKeyboardLayoutInputSource() -> Option<NonNull<CFType>>;
    /// The source owns what it returns, which is a `CFData` for
    /// [`kTISPropertyUnicodeKeyLayoutData`].
    fn TISGetInputSourceProperty(source: &CFType, key: &CFString) -> Option<NonNull<CFData>>;
    /// The type of the keyboard that the last event came from.
    fn LMGetKbdType() -> u8;
    fn KBGetLayoutType(keyboard: i16) -> u32;
    fn UCKeyTranslate(
        layout: *const u8,
        key: u16,
        action: u16,
        modifiers: u32,
        keyboard: u32,
        options: u32,
        dead_keys: &mut u32,
        most: usize,
        length: &mut usize,
        text: *mut u16,
    ) -> i32;
}

/// `kKeyboardISO`.
const ISO: u32 = u32::from_be_bytes(*b"ISO ");

/// The shape of the keyboard that you last typed on, such as [`ISO`].
fn shape() -> u32 {
    // SAFETY: only a view calls this, on the main thread, and both calls take
    // and return plain integers.
    unsafe { KBGetLayoutType(LMGetKbdType().into()) }
}

/// The data of a keyboard layout, as `UCKeyTranslate` takes it.
struct Layout(CFRetained<CFData>);

impl Layout {
    /// The layout that you selected, or the one that your input method uses.
    /// `None` if macOS has no data for it.
    fn current() -> Option<Self> {
        // SAFETY: only a view calls this, on the main thread. The source is
        // the caller's, and its data is retained before it goes.
        unsafe {
            let source = CFRetained::from_raw(TISCopyCurrentKeyboardLayoutInputSource()?);
            let data = TISGetInputSourceProperty(&source, kTISPropertyUnicodeKeyLayoutData)?;
            Some(Self(CFRetained::retain(data)))
        }
    }

    /// What `key` types with what is held.
    fn typed(&self, key: u16, shift: bool, option: bool) -> Typed {
        const SPACE: u16 = 0x31;
        // `shiftKey` and `optionKey` of `Events.h`, without their low byte.
        let held = u32::from(shift) << 1 | u32::from(option) << 3;
        let mut dead_keys = 0;
        let text = self.translate(key, held, &mut dead_keys);
        if !text.is_empty() || dead_keys == 0 {
            return Typed { text, accent: None };
        }
        let after = |key, mut dead_keys| self.translate(key, 0, &mut dead_keys);
        let apart = |text: String| {
            let text = NSString::from_str(&text);
            text.decomposedStringWithCanonicalMapping().to_string()
        };
        let letters = CHARACTERS
            .iter()
            .map(|(key, _)| (apart(after(*key, 0)), apart(after(*key, dead_keys))));
        Typed::dead(&after(SPACE, dead_keys), letters)
    }

    /// What `key` types after the dead keys in `dead_keys`, which gets those
    /// that wait afterwards.
    fn translate(&self, key: u16, held: u32, dead_keys: &mut u32) -> String {
        /// `kUCKeyActionDown`.
        const DOWN: u16 = 0;
        // `UnicodeUtilities.h` says that no more than 255 ever come.
        let (mut text, mut length) = ([0; 255], 0);
        // SAFETY: the data is a layout's, which `self` holds, and the call
        // writes at most as much as `text` has.
        let status = unsafe {
            UCKeyTranslate(
                self.0.byte_ptr(),
                key,
                DOWN,
                held,
                LMGetKbdType().into(),
                0,
                dead_keys,
                text.len(),
                &mut length,
                text.as_mut_ptr(),
            )
        };
        match status {
            0 => String::from_utf16_lossy(&text[..length]),
            _ => String::new(),
        }
    }
}

/// Lets go of the screen that an image read.
unsafe extern "C-unwind" fn release(held: *mut c_void, _pixels: NonNull<c_void>, _size: usize) {
    // SAFETY: `View::image` made this from a box of the same type, and Core
    // Graphics releases it once.
    drop(unsafe { Box::from_raw(held.cast::<Arc<dyn Pixels>>()) });
}

/// Ends the loop of [`Window::wait`]. It looks only after an event, so this
/// sends it one that means nothing.
fn stop(main: MainThreadMarker) {
    let app = NSApplication::sharedApplication(main);
    app.stop(None);
    let event = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
        NSEventType::ApplicationDefined,
        NSPoint::new(0.0, 0.0),
        NSEventModifierFlags::empty(),
        0.0,
        0,
        None,
        0,
        0,
        0,
    );
    if let Some(event) = event {
        app.postEvent_atStart(&event, true);
    }
}
