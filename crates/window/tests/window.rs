//! A window that no display shows, whose picture AppKit gives back. AppKit
//! draws the picture, and the test works out on its own what has to be in it.

#[cfg(not(target_os = "macos"))]
fn main() {}

/// Each check runs here in turn, on the main thread. They need a desktop that
/// someone is signed in to, and say so without one.
#[cfg(target_os = "macos")]
fn main() {
    if let Err(error) = window::find_desktop() {
        println!("nothing is checked, because {error}");
        return;
    }
    mac::ends_within_a_minute();
    for (name, check) in mac::CHECKS {
        // AppKit lets go of what a check used when the pool ends.
        objc2::rc::autoreleasepool(|_| check(name));
        println!("{name} ... ok");
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::cell::{Cell, RefCell};
    use std::mem;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::thread;
    use std::time::Duration;

    use dispatch2::DispatchQueue;
    use objc2::rc::Retained;
    use objc2::runtime::{Imp, Sel};
    use objc2::{AllocAnyThread, MainThreadMarker, sel};
    use objc2_app_kit::{
        NSApplication, NSBitmapFormat, NSBitmapImageRep, NSColorSpace, NSDeviceRGBColorSpace,
        NSView, NSWindow,
    };
    use objc2_core_foundation::{CFRunLoop, kCFRunLoopDefaultMode};
    use objc2_foundation::{NSRect, NSSize};
    use window::{Pixels, Window};

    type Check = fn(&str);

    /// Each check, and its name, which is its window's title.
    pub const CHECKS: [(&str, Check); 4] = [
        ("the picture is the screen, at its size and scaled", picture),
        ("a change draws its own part again", change),
        ("you close the window", you_close),
        ("its caller closes the window", caller_closes),
    ];

    const WIDTH: u32 = 320;
    const HEIGHT: u32 = 200;

    /// A screen that this process changes while AppKit may read it.
    struct Memory(Vec<AtomicU32>);

    // SAFETY: the vector never grows, so its `WIDTH` by `HEIGHT` pixels stay
    // where they are until it is dropped.
    unsafe impl Pixels for Memory {
        fn pixels(&self) -> *const u8 {
            self.0.as_ptr().cast()
        }
    }

    impl Memory {
        /// A screen on which a pixel's color says where it is. Its fourth
        /// byte means nothing, so it isn't the 0 or 255 that an alpha has.
        fn placed() -> Arc<Self> {
            let pixel = |at| AtomicU32::new(0x5a00_0000 | color(at % WIDTH, at / WIDTH));
            Arc::new(Self((0..WIDTH * HEIGHT).map(pixel).collect()))
        }

        fn invert(&self, x: u32, y: u32) {
            self.0[(y * WIDTH + x) as usize].fetch_xor(0xff_ffff, Ordering::Relaxed);
        }

        fn get(&self, x: u32, y: u32) -> u32 {
            self.0[(y * WIDTH + x) as usize].load(Ordering::Relaxed) & 0xff_ffff
        }
    }

    /// Red, green, and blue, from the top byte down, which are B, G, and R in
    /// memory.
    fn color(x: u32, y: u32) -> u32 {
        (((x * 7 + y * 13) % 256) << 16) | ((y % 256) << 8) | (x % 256)
    }

    /// The program fails if a window never closes, and never hangs.
    pub fn ends_within_a_minute() {
        thread::spawn(|| {
            thread::park_timeout(Duration::from_secs(60));
            eprintln!("a check didn't end within a minute");
            std::process::exit(1);
        });
    }

    /// Opens a window, and finds AppKit's own of the same title.
    fn open(title: &str, memory: &Arc<Memory>) -> (Window, Retained<NSWindow>) {
        let window = Window::open(title, (WIDTH, HEIGHT), memory.clone()).unwrap();
        let appkits = titled(title);
        assert!(!appkits.isVisible(), "a display shows the window");
        // AppKit draws into a layer. It gives the view one when a display
        // shows it, and before that only when asked.
        appkits.contentView().unwrap().setWantsLayer(true);
        (window, appkits)
    }

    fn titled(title: &str) -> Retained<NSWindow> {
        let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
        (app.windows().iter())
            .find(|window| window.title().to_string() == title)
            .expect("AppKit has a window with the caller's title")
    }

    /// What AppKit draws when it is asked for a view's picture, as colors by
    /// row.
    struct Picture {
        width: u32,
        colors: Vec<u32>,
    }

    impl Picture {
        fn of(view: &NSView) -> Self {
            let size = view.bounds().size;
            // SAFETY: with no planes given, AppKit allocates them, and the
            // layout is one that it can draw into.
            let bitmap = unsafe {
                NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bitmapFormat_bytesPerRow_bitsPerPixel(
                    NSBitmapImageRep::alloc(),
                    std::ptr::null_mut(),
                    size.width as isize,
                    size.height as isize,
                    8,
                    4,
                    true,
                    false,
                    NSDeviceRGBColorSpace,
                    NSBitmapFormat(0),
                    size.width as isize * 4,
                    32,
                )
            }
            .unwrap();
            let bitmap = bitmap
                .bitmapImageRepByRetaggingWithColorSpace(&NSColorSpace::sRGBColorSpace())
                .unwrap();
            view.cacheDisplayInRect_toBitmapImageRep(view.bounds(), &bitmap);
            let (width, height) = (size.width as u32, size.height as u32);
            // SAFETY: the bitmap has `height` rows of `width` pixels of 4
            // bytes, and lives until the end of this function.
            let bytes = unsafe {
                std::slice::from_raw_parts(bitmap.bitmapData(), (width * height * 4) as usize)
            };
            let colors = (bytes.as_chunks().0.iter())
                .map(|&[red, green, blue, _]| u32::from_be_bytes([0, red, green, blue]))
                .collect();
            Self { width, colors }
        }

        /// Each pixel has to be the screen's pixel under its center.
        fn assert_shows(&self, screen: &Memory) {
            let height = self.colors.len() as u32 / self.width;
            let under = |at: u32, window: u32, screen: u32| (2 * at + 1) * screen / (2 * window);
            for (at, color) in (0..).zip(&self.colors) {
                let (x, y) = (at % self.width, at / self.width);
                let expected = screen.get(under(x, self.width, WIDTH), under(y, height, HEIGHT));
                assert!(
                    *color == expected,
                    "{color:06x} isn't {expected:06x} at {x}, {y} of {}x{height}",
                    self.width
                );
            }
        }
    }

    fn picture(name: &str) {
        let memory = Memory::placed();
        let (_window, appkits) = open(name, &memory);
        let view = appkits.contentView().unwrap();
        // No pixel's center is on the line between two of the screen's.
        for (width, height) in [
            (WIDTH, HEIGHT),
            (WIDTH * 2, HEIGHT * 2),
            (WIDTH * 7 / 5, HEIGHT * 3),
            (WIDTH * 3 / 5, HEIGHT * 3 / 5),
        ] {
            appkits.setContentSize(NSSize::new(width.into(), height.into()));
            let drawn = Picture::of(&view);
            assert_eq!(drawn.colors.len() as u32, width * height);
            drawn.assert_shows(&memory);
        }
    }

    /// What AppKit asks the view to draw once something changed.
    fn change(name: &str) {
        let memory = Memory::placed();
        let (window, appkits) = open(name, &memory);
        let view = appkits.contentView().unwrap();
        let asked = Asked::of(&view);
        let (one, two) = ([20, 30, 1, 1], [60, 40, 10, 5]);
        // Each window's size, what changes at once, and the part of the
        // window that shows it, from the bottom left.
        for (size, changes, part) in [
            ((WIDTH, HEIGHT), vec![one], [20, 169, 1, 1]),
            ((WIDTH * 2, HEIGHT * 2), vec![one], [40, 338, 2, 2]),
            ((WIDTH * 7 / 5, HEIGHT * 7 / 5), vec![one], [28, 236, 2, 2]),
            ((WIDTH, HEIGHT), vec![one, two], [20, 155, 50, 15]),
        ] {
            appkits.setContentSize(NSSize::new(size.0.into(), size.1.into()));
            view.display();
            asked.take();
            for &[left, top, width, height] in &changes {
                for at in 0..width * height {
                    memory.invert(left + at % width, top + at / width);
                }
            }
            let handle = window.handle();
            thread::spawn(move || changes.into_iter().for_each(|part| handle.changed(part)))
                .join()
                .unwrap();
            hear();
            view.displayIfNeeded();
            assert_eq!(asked.take(), [part.map(f64::from)], "at {size:?}");
            Picture::of(&view).assert_shows(&memory);
        }
    }

    /// The parts that AppKit asked views to draw, as left, bottom, width, and
    /// height.
    struct Asked;

    type DrawRect = unsafe extern "C-unwind" fn(&NSView, Sel, NSRect);

    thread_local! {
        static PARTS: RefCell<Vec<[f64; 4]>> = const { RefCell::new(Vec::new()) };
        static DRAW_RECT: Cell<Option<DrawRect>> = const { Cell::new(None) };
    }

    impl Asked {
        /// Has the class of `view` say what it is asked to draw, from now on.
        fn of(view: &NSView) -> Self {
            unsafe extern "C-unwind" fn heard(view: &NSView, selector: Sel, part: NSRect) {
                let (at, size) = (part.origin, part.size);
                PARTS.with_borrow_mut(|parts| parts.push([at.x, at.y, size.width, size.height]));
                let draw_rect = DRAW_RECT.get().expect("the class had a `drawRect:`");
                // SAFETY: this is what the view would have called.
                unsafe { draw_rect(view, selector, part) };
            }
            let method = view.class().instance_method(sel!(drawRect:)).unwrap();
            // SAFETY: both functions have the signature of `drawRect:`, which
            // only the main thread calls.
            unsafe {
                let before = method.set_implementation(mem::transmute::<DrawRect, Imp>(heard));
                DRAW_RECT.set(Some(mem::transmute::<Imp, DrawRect>(before)));
            }
            Self
        }

        fn take(&self) -> Vec<[f64; 4]> {
            PARTS.take()
        }
    }

    /// Runs what waits for the main thread by now, as the window's loop does.
    fn hear() {
        let heard = Arc::new(AtomicBool::new(false));
        let last = heard.clone();
        DispatchQueue::main().exec_async(move || last.store(true, Ordering::Relaxed));
        while !heard.load(Ordering::Relaxed) {
            // SAFETY: the mode is one that Core Foundation has.
            CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, 1.0, true);
        }
    }

    fn you_close(name: &str) {
        let (window, _appkits) = open(name, &Memory::placed());
        // What a click on the window's close button calls.
        let title = name.to_string();
        DispatchQueue::main().exec_async(move || titled(&title).performClose(None));
        window.wait();
    }

    fn caller_closes(name: &str) {
        let (window, _appkits) = open(name, &Memory::placed());
        let handle = window.handle();
        let other = handle.clone();
        thread::spawn(move || other.close());
        window.wait();
        // A handle outlives its window, and then does nothing.
        handle.changed([0, 0, WIDTH, HEIGHT]);
        handle.close();
        hear();
    }
}
