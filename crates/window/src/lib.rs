//! A native window on a Mac, which shows a screen that another thread or
//! another process draws in memory. It speaks to AppKit through the `objc2`
//! crates, which are Rust all the way down to the system's own libraries.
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
//! On Linux, this crate is empty.
#![cfg(target_os = "macos")]

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::io;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate,
    NSApplicationTerminateReply, NSBackingStoreType, NSEvent, NSEventModifierFlags, NSEventType,
    NSGraphicsContext, NSView, NSWindow, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::{
    CGBitmapInfo, CGColorRenderingIntent, CGColorSpace, CGContext, CGDataProvider, CGImage,
    CGImageAlphaInfo, CGImageByteOrderInfo, CGInterpolationQuality, CGSessionCopyCurrentDictionary,
    kCGColorSpaceSRGB,
};
use objc2_foundation::{
    NSNotification, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString,
};

/// The bytes of a pixel, which are blue, green, red, and one that means
/// nothing.
const PIXEL: usize = 4;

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
    /// holds, `size` pixels wide and high. No display shows it before
    /// [`Window::show`]. With no desktop, the error's kind is `NotFound`, and
    /// when `pixels` isn't exactly that large, it is `InvalidInput`.
    pub fn open(title: &str, size: (u32, u32), pixels: Arc<dyn Pixels>) -> io::Result<Self> {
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
    }

    // SAFETY: the signature is the protocol's.
    unsafe impl NSWindowDelegate for View {
        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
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
