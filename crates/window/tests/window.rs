//! A window that no display shows, whose picture AppKit gives back. AppKit
//! draws the picture, and the test works out on its own what has to be in it.
//! The window also gets events that the test makes, as AppKit gives it yours,
//! and the test reads what reaches the desktop.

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
    mac::fails_unless_done();
    mac::keep_caps_lock();
    for (name, check) in mac::CHECKS {
        // AppKit lets go of what a check used when the pool ends.
        objc2::rc::autoreleasepool(|_| check(name));
        println!("{name} ... ok");
    }
    mac::DONE.store(true, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(target_os = "macos")]
mod mac {
    use std::cell::{Cell, RefCell};
    use std::io;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::thread;
    use std::time::Duration;
    use std::{mem, ptr};

    use dispatch2::DispatchQueue;
    use objc2::rc::{Retained, autoreleasepool};
    use objc2::runtime::{AnyClass, Imp, Sel};
    use objc2::{AllocAnyThread, ClassType, MainThreadMarker, MainThreadOnly, sel};
    use objc2_app_kit::{
        NSApplication, NSBitmapFormat, NSBitmapImageRep, NSColorSpace, NSDeviceRGBColorSpace,
        NSEvent, NSEventMask, NSEventModifierFlags, NSEventType, NSView, NSWindow,
        NSWindowDidBecomeKeyNotification, NSWindowDidResignKeyNotification,
    };
    use objc2_core_foundation::{CFRunLoop, CGPoint, kCFRunLoopDefaultMode};
    use objc2_core_graphics::{
        CGEvent, CGEventField, CGEventFlags, CGEventType, CGMouseButton, CGScrollEventUnit,
    };
    use objc2_foundation::{
        NSDefaultRunLoopMode, NSDistributedNotificationCenter, NSNotificationCenter,
        NSNotificationName, NSPoint, NSRect, NSSize, NSString,
    };
    use vmm::input::{Event, Kind, Layout};
    use window::keymap::{CHARACTERS, position};
    use window::{Desktop, Pixels, Window};

    type Check = fn(&str);

    /// Each check, and its name, which is its window's title.
    pub const CHECKS: [(&str, Check); 16] = [
        ("a screen that its memory doesn't hold is refused", refused),
        ("the picture is the screen, at its size and scaled", picture),
        ("a change draws its own part again", change),
        ("you close the window", you_close),
        ("its caller closes the window", caller_closes),
        ("a close ends a loop that waits for an event", close_wakes),
        ("quit closes the window, and not the process", quit),
        ("a dropped window lets go of the screen", dropped),
        ("the pointer is where the screen has it", pointer),
        ("each of three buttons is pressed and released", buttons),
        ("the wheel and a trackpad scroll in steps", scroll),
        ("a key goes by its place, once", keys),
        ("no key stays held under Command", command),
        ("a window without your keyboard holds nothing", blur),
        (
            "the desktop gets the keyboard layout that the Mac has",
            layout,
        ),
        ("the desktop's Caps Lock is the Mac's", caps_lock),
    ];

    const WIDTH: u32 = 320;
    const HEIGHT: u32 = 200;

    /// A screen that this process changes while AppKit may read it.
    struct Memory(Vec<AtomicU32>);

    // SAFETY: the vector never grows, so its `WIDTH` by `HEIGHT` pixels stay
    // where they are until it is dropped.
    unsafe impl Pixels for Memory {
        fn pixels(&self) -> *const [u8] {
            ptr::slice_from_raw_parts(self.0.as_ptr().cast(), self.0.len() * 4)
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

    /// Whether every check passed.
    pub static DONE: AtomicBool = AtomicBool::new(false);

    /// The program fails if a window never closes, and never hangs. It fails
    /// too if AppKit ends it before every check passed, with a status of 0.
    pub fn fails_unless_done() {
        extern "C" fn ended() {
            if !DONE.load(Ordering::Relaxed) {
                eprintln!("the program ended before every check passed");
                // SAFETY: the call takes a plain integer.
                unsafe { libc::_exit(1) };
            }
        }
        // SAFETY: `ended` can run at any exit, and calls no `exit` itself.
        assert_eq!(unsafe { libc::atexit(ended) }, 0);
        thread::spawn(|| {
            thread::park_timeout(Duration::from_secs(60));
            eprintln!("the checks didn't end within a minute");
            std::process::exit(1);
        });
    }

    /// Opens a window, and finds AppKit's own of the same title.
    fn open(title: &str, memory: &Arc<Memory>) -> (Window, Retained<NSWindow>) {
        open_on(title, memory, Heard::default())
    }

    fn open_on(title: &str, memory: &Arc<Memory>, heard: Heard) -> (Window, Retained<NSWindow>) {
        let window = Window::open(title, (WIDTH, HEIGHT), memory.clone(), heard).unwrap();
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
    /// row, with how opaque each is in the top byte.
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
                    ptr::null_mut(),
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
                .map(|&[red, green, blue, alpha]| u32::from_be_bytes([alpha, red, green, blue]))
                .collect();
            Self { width, colors }
        }

        /// Each pixel has to be the screen's pixel under its center.
        fn assert_shows(&self, screen: &Memory) {
            let height = self.colors.len() as u32 / self.width;
            let under = |at: u32, window: u32, screen: u32| (2 * at + 1) * screen / (2 * window);
            for (at, color) in (0..).zip(&self.colors) {
                let (x, y) = (at % self.width, at / self.width);
                let expected =
                    0xff00_0000 | screen.get(under(x, self.width, WIDTH), under(y, height, HEIGHT));
                assert!(
                    *color == expected,
                    "{color:08x} isn't {expected:08x} at {x}, {y} of {}x{height}",
                    self.width
                );
            }
        }
    }

    fn refused(name: &str) {
        let large = (u32::MAX, u32::MAX);
        for size in [(WIDTH, HEIGHT + 1), (WIDTH, HEIGHT - 1), large, (0, 0)] {
            let memory = match size {
                (0, 0) => Arc::new(Memory(Vec::new())),
                _ => Memory::placed(),
            };
            let refused = Window::open(name, size, memory, Heard::default()).err();
            let kind = refused.map(|error| error.kind());
            assert_eq!(kind, Some(io::ErrorKind::InvalidInput), "{size:?}");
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
        // What a click on the window's close button calls.
        closes(name, |appkits| appkits.performClose(None));
    }

    fn quit(name: &str) {
        // What Quit in the Dock calls, and AppKit would end the process.
        closes(name, |appkits| {
            NSApplication::sharedApplication(appkits.mtm()).terminate(None);
        });
    }

    /// The loop goes on until `act`, which it runs, closes the window.
    fn closes(name: &str, act: fn(&NSWindow)) {
        let (window, _appkits) = open(name, &Memory::placed());
        let acted = Arc::new(AtomicBool::new(false));
        let (title, acts) = (name.to_string(), acted.clone());
        DispatchQueue::main().exec_async(move || {
            acts.store(true, Ordering::Relaxed);
            act(&titled(&title));
        });
        window.wait();
        assert!(acted.load(Ordering::Relaxed), "the loop ended on its own");
    }

    /// The loop looks at whether it has to end only after an event.
    fn close_wakes(name: &str) {
        let (window, _appkits) = open(name, &Memory::placed());
        let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
        let next = || {
            // SAFETY: the mode is one that Foundation has.
            let mode = unsafe { NSDefaultRunLoopMode };
            let ours = NSEventMask::ApplicationDefined;
            app.nextEventMatchingMask_untilDate_inMode_dequeue(ours, None, mode, true)
        };
        while next().is_some() {}
        window.handle().close();
        hear();
        assert!(next().is_some(), "no event ends the loop");
    }

    fn dropped(name: &str) {
        let memory = Memory::placed();
        autoreleasepool(|_| {
            let (_window, appkits) = open(name, &memory);
            Picture::of(&appkits.contentView().unwrap()).assert_shows(&memory);
        });
        // AppKit lets go of what it drew from as its loop goes on.
        while Arc::strong_count(&memory) > 1 {
            autoreleasepool(|_| hear());
        }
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

    /// What reached the desktop, in order.
    #[derive(Clone, Default)]
    struct Heard(Rc<RefCell<Vec<Sent>>>);

    #[derive(Clone, Debug, PartialEq)]
    enum Sent {
        /// The pointer's place on the screen.
        At(i32, i32),
        Button(u16, i32),
        /// The wheel's steps, as `REL_WHEEL` or `REL_HWHEEL`.
        Wheel(u16, i32),
        Key(u16, i32),
        Keymap(String),
        Locked(u32),
        Told(String),
    }
    use Sent::{At, Button, Key, Keymap, Locked, Told, Wheel};

    /// The masks of the locks with Caps Lock off, and with it on. XKB has
    /// `Lock` as its second modifier, and `Mod2`, which is Num Lock, as its
    /// fifth.
    const OFF: Sent = Locked(0x10);
    const ON: Sent = Locked(0x12);

    impl Desktop for Heard {
        fn send(&self, device: Kind, events: &[Event]) {
            let fields: Vec<_> = (events.iter())
                .map(|event| (event.kind, event.code, event.value))
                .collect();
            // evdev's numbers, as Linux's `input-event-codes.h` has them.
            let sent = match (device, &fields[..]) {
                (Kind::Pointer, &[(3, 0, x), (3, 1, y)]) => At(x, y),
                (Kind::Pointer, &[(1, code, value)]) => Button(code, value),
                (Kind::Pointer, &[(2, code, value)]) => Wheel(code, value),
                (Kind::Keyboard, &[(1, code, value)]) => Key(code, value),
                _ => panic!("{device:?} {events:?}"),
            };
            self.0.borrow_mut().push(sent);
        }

        fn keymap(&self, keymap: &[u8]) {
            let keymap = String::from_utf8(keymap.to_vec()).unwrap();
            self.0.borrow_mut().push(Keymap(keymap));
        }

        fn lock(&self, locked: u32) {
            self.0.borrow_mut().push(Locked(locked));
        }

        fn tell(&self, message: &str) {
            self.0.borrow_mut().push(Told(message.to_owned()));
        }
    }

    impl Heard {
        fn take(&self) -> Vec<Sent> {
            self.0.take()
        }

        /// Takes what came, which has to be one keymap, and the locks, which
        /// a new keymap turns off.
        fn take_keymap(&self) -> String {
            match &self.take()[..] {
                [Keymap(keymap), OFF] => keymap.clone(),
                other => panic!("{other:?}"),
            }
        }
    }

    /// A window whose desktop's news so far is taken.
    fn heard(name: &str) -> (Window, Retained<NSWindow>, Heard) {
        let heard = Heard::default();
        let (window, appkits) = open_on(name, &Memory::placed(), heard.clone());
        heard.take_keymap();
        (window, appkits, heard)
    }

    /// Has AppKit give `window` a mouse event at `(x, y)`, from the top left
    /// corner of its content. AppKit keeps every click from a window that no
    /// display shows, so the view gets those from here.
    fn mouse(window: &NSWindow, kind: NSEventType, (x, y): (f64, f64)) {
        let height = window.contentView().unwrap().bounds().size.height;
        let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
            kind,
            NSPoint::new(x, height - y),
            NSEventModifierFlags::empty(),
            0.0,
            window.windowNumber(),
            None,
            0,
            1,
            1.0,
        );
        let (view, event) = (window.contentView().unwrap(), event.unwrap());
        match kind {
            NSEventType::LeftMouseDown => {
                assert!(view.acceptsFirstMouse(Some(&event)));
                view.mouseDown(&event);
            }
            NSEventType::LeftMouseDragged => view.mouseDragged(&event),
            NSEventType::LeftMouseUp => view.mouseUp(&event),
            NSEventType::RightMouseDown => view.rightMouseDown(&event),
            NSEventType::RightMouseDragged => view.rightMouseDragged(&event),
            NSEventType::RightMouseUp => view.rightMouseUp(&event),
            _ => window.sendEvent(&event),
        }
    }

    fn pointer(name: &str) {
        let (_window, appkits, heard) = heard(name);
        for (size, at, screen) in [
            ((WIDTH, HEIGHT), (20.0, 30.0), (20, 30)),
            ((WIDTH * 2, HEIGHT * 2), (41.0, 61.5), (20, 30)),
            ((WIDTH / 2, HEIGHT * 3), (159.5, 599.0), (319, 199)),
            ((WIDTH * 2, HEIGHT), (0.0, 0.0), (0, 0)),
        ] {
            appkits.setContentSize(NSSize::new(size.0.into(), size.1.into()));
            mouse(&appkits, NSEventType::MouseMoved, at);
            assert_eq!(heard.take(), [At(screen.0, screen.1)], "{at:?} of {size:?}");
        }
        appkits.setContentSize(NSSize::new(WIDTH.into(), HEIGHT.into()));
        // The title bar is above the screen, and no part of it.
        mouse(&appkits, NSEventType::MouseMoved, (20.0, -10.0));
        assert_eq!(heard.take(), []);
        // A drag goes on past the edge, along it.
        mouse(&appkits, NSEventType::LeftMouseDown, (50.0, 60.0));
        assert_eq!(heard.take()[2..], [At(50, 60), Button(0x110, 1)]);
        for (kind, at, screen) in [
            (NSEventType::LeftMouseDragged, (7.0, 8.0), (7, 8)),
            (NSEventType::LeftMouseDragged, (-50.0, 8.0), (0, 8)),
            (NSEventType::LeftMouseDragged, (1000.0, 900.0), (319, 199)),
        ] {
            mouse(&appkits, kind, at);
            assert_eq!(heard.take(), [At(screen.0, screen.1)], "{at:?}");
        }
    }

    fn buttons(name: &str) {
        let (_window, appkits, heard) = heard(name);
        let view = appkits.contentView().unwrap();
        for (down, dragged, up, code) in [
            (
                NSEventType::LeftMouseDown,
                NSEventType::LeftMouseDragged,
                NSEventType::LeftMouseUp,
                0x110,
            ),
            (
                NSEventType::RightMouseDown,
                NSEventType::RightMouseDragged,
                NSEventType::RightMouseUp,
                0x111,
            ),
        ] {
            mouse(&appkits, down, (30.0, 40.0));
            let sent = heard.take();
            assert!(matches!(sent[0], Keymap(_)), "{sent:?}");
            assert_eq!(sent[1..], [OFF, At(30, 40), Button(code, 1)]);
            mouse(&appkits, dragged, (5.0, 6.0));
            mouse(&appkits, up, (7.0, 8.0));
            assert_eq!(heard.take(), [At(5, 6), At(7, 8), Button(code, 0)]);
        }
        // Only Core Graphics makes an event with a button's number. It has no
        // window, so the view gets it from here.
        let other = |kind, number| {
            let event = CGEvent::new_mouse_event(None, kind, CGPoint::new(0.0, 0.0), number);
            NSEvent::eventWithCGEvent(&event.unwrap()).unwrap()
        };
        for (number, presses) in [(2, true), (3, false)] {
            view.otherMouseDown(&other(CGEventType::OtherMouseDown, CGMouseButton(number)));
            view.otherMouseUp(&other(CGEventType::OtherMouseUp, CGMouseButton(number)));
            let mut sent = heard.take();
            sent.retain(|sent| matches!(sent, Button(..)));
            let expected = [Button(0x112, 1), Button(0x112, 0)];
            assert_eq!(sent, expected[..if presses { 2 } else { 0 }]);
        }
    }

    fn scroll(name: &str) {
        let (_window, appkits, heard) = heard(name);
        let view = appkits.contentView().unwrap();
        // Core Graphics makes an event with no window, whose place is from the
        // top of the main display, and AppKit's is from the bottom of it.
        let place = |event: Option<&CGEvent>, x, y| {
            CGEvent::set_location(event, CGPoint::new(0.0, 0.0));
            let top = NSEvent::eventWithCGEvent(event.unwrap()).unwrap();
            let top = top.locationInWindow().y;
            let height = view.bounds().size.height;
            CGEvent::set_location(event, CGPoint::new(x, top - height + y));
        };
        let turn = |unit, up, left| {
            let event = CGEvent::new_scroll_wheel_event2(None, unit, 2, up, left, 0);
            place(event.as_deref(), -1.0, 20.0);
            let event = NSEvent::eventWithCGEvent(&event.unwrap()).unwrap();
            let smooth = unit == CGScrollEventUnit::Pixel;
            assert_eq!(event.hasPreciseScrollingDeltas(), smooth);
            view.scrollWheel(&event);
        };
        let (vertical, horizontal) = (8, 6);
        // AppKit tells a window without your keyboard of your scrolls, and not
        // of your moves, so a scroll says where the pointer is. The others here
        // are outside the window.
        let line = CGScrollEventUnit::Line;
        let over = CGEvent::new_scroll_wheel_event2(None, line, 1, 1, 0, 0);
        place(over.as_deref(), 30.0, 20.0);
        view.scrollWheel(&NSEvent::eventWithCGEvent(&over.unwrap()).unwrap());
        assert_eq!(heard.take(), [At(30, 20), Wheel(vertical, 1)]);
        for (up, left, steps) in [
            (1, 0, vec![Wheel(vertical, 1)]),
            (-3, 0, vec![Wheel(vertical, -3)]),
            (0, 1, vec![Wheel(horizontal, -1)]),
            (0, -2, vec![Wheel(horizontal, 2)]),
            (2, 2, vec![Wheel(vertical, 2), Wheel(horizontal, -2)]),
        ] {
            turn(CGScrollEventUnit::Line, up, left);
            assert_eq!(heard.take(), steps, "{up} up and {left} left");
        }
        // macOS gives a slow turn of the wheel as a part of a line.
        let slow = CGEvent::new_scroll_wheel_event2(None, CGScrollEventUnit::Line, 1, 1, 0, 0);
        place(slow.as_deref(), -1.0, 20.0);
        let tenth = CGEventField::ScrollWheelEventFixedPtDeltaAxis1;
        CGEvent::set_double_value_field(slow.as_deref(), tenth, 0.1);
        let slow = NSEvent::eventWithCGEvent(&slow.unwrap()).unwrap();
        assert!((0.05..0.15).contains(&slow.scrollingDeltaY()));
        view.scrollWheel(&slow);
        assert_eq!(heard.take(), [Wheel(vertical, 1)]);
        // A step is 15 points, and what is left over counts for the next.
        for (up, left, steps) in [
            (10, 0, vec![]),
            (10, 0, vec![Wheel(vertical, 1)]),
            (10, 0, vec![Wheel(vertical, 1)]),
            (-40, 0, vec![Wheel(vertical, -2)]),
            (10, 31, vec![Wheel(horizontal, -2)]),
        ] {
            turn(CGScrollEventUnit::Pixel, up, left);
            assert_eq!(heard.take(), steps, "{up} up and {left} left");
        }
    }

    fn key_event(
        window: &NSWindow,
        kind: NSEventType,
        code: u16,
        flags: usize,
        repeat: bool,
    ) -> Retained<NSEvent> {
        let none = NSString::new();
        NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
            kind,
            NSPoint::new(0.0, 0.0),
            NSEventModifierFlags(flags),
            0.0,
            window.windowNumber(),
            None,
            &none,
            &none,
            repeat,
            code,
        )
        .unwrap()
    }

    /// Types of keyboards that Apple made, one ANSI and one ISO.
    const ANSI: i64 = 40;
    const ISO: i64 = 41;

    /// A press that came from a keyboard of the type `keyboard`, which macOS
    /// then has as the one that you last typed on.
    fn pressed_on(keyboard: i64, key: u16, flags: usize) -> Retained<NSEvent> {
        let pressed = CGEvent::new_keyboard_event(None, key, true);
        CGEvent::set_flags(pressed.as_deref(), CGEventFlags(flags as u64));
        let field = CGEventField::KeyboardEventKeyboardType;
        CGEvent::set_integer_value_field(pressed.as_deref(), field, keyboard);
        NSEvent::eventWithCGEvent(&pressed.unwrap()).unwrap()
    }

    const DOWN: NSEventType = NSEventType::KeyDown;
    const UP: NSEventType = NSEventType::KeyUp;
    const FLAGS: NSEventType = NSEventType::FlagsChanged;
    /// The flags of an event while the left Command key is held.
    const COMMAND: usize = NSEventModifierFlags::Command.0 | 0x8;

    fn keys(name: &str) {
        pressed_on(ANSI, 0x00, 0);
        let (_window, appkits, heard) = heard(name);
        let send = |kind, code, flags, repeat| {
            appkits.sendEvent(&key_event(&appkits, kind, code, flags, repeat));
        };
        // `kVK_ANSI_A`, `kVK_LeftArrow`, and `kVK_F20`, and Linux's `KEY_A`,
        // `KEY_LEFT`, and `KEY_F20`. Then `kVK_ANSI_Grave` and
        // `kVK_ISO_Section`, and Linux's `KEY_GRAVE` and `KEY_102ND`, which an
        // ISO keyboard has the other way around.
        let same = [(0x00, 30), (0x7b, 105), (0x5a, 190)];
        for (keyboard, swapped) in [
            (ANSI, [(0x32, 41), (0x0a, 86)]),
            (ISO, [(0x32, 86), (0x0a, 41)]),
        ] {
            pressed_on(keyboard, 0x00, 0);
            // The first key from another keyboard brings its keymap.
            send(DOWN, 0x00, 0, false);
            send(UP, 0x00, 0, false);
            let keymaps = (heard.take().iter())
                .filter(|sent| matches!(sent, Keymap(_)))
                .count();
            assert_eq!(keymaps, usize::from(keyboard == ISO));
            for (key, code) in same.into_iter().chain(swapped) {
                send(DOWN, key, 0, false);
                send(DOWN, key, 0, true);
                send(UP, key, 0, false);
                assert_eq!(heard.take(), [Key(code, 1), Key(code, 0)], "{key:#x}");
            }
        }
        // A key that you hold on one keyboard while you type on another.
        send(DOWN, 0x32, 0, false);
        heard.take();
        pressed_on(ANSI, 0x00, 0);
        send(DOWN, 0x00, 0, false);
        let sent = heard.take();
        assert!(
            matches!(sent[..], [Key(86, 0), Keymap(_), OFF, Key(30, 1)]),
            "{sent:?}"
        );
        send(UP, 0x32, 0, false);
        send(UP, 0x00, 0, false);
        assert_eq!(heard.take(), [Key(30, 0)]);
        // A key that another window saw go down, and one that has no place.
        send(UP, 0x00, 0, false);
        send(DOWN, 0x3f, 0, false);
        assert_eq!(heard.take(), []);
        // Each modifier, by its place, and its bits in AppKit's flags and in
        // `IOLLEvent.h`'s.
        let (shift, control) = (1 << 17, 1 << 18);
        let (option, command) = (1 << 19, 1 << 20);
        for (key, code, flag, bit) in [
            (0x38, 42, shift, 0x2),
            (0x3c, 54, shift, 0x4),
            (0x3b, 29, control, 0x1),
            (0x3e, 97, control, 0x2000),
            (0x3a, 56, option, 0x20),
            (0x3d, 100, option, 0x40),
            (0x37, 125, command, 0x8),
            (0x36, 126, command, 0x10),
        ] {
            send(FLAGS, key, flag | bit, false);
            assert_eq!(heard.take(), [Key(code, 1)], "{key:#x}");
            send(FLAGS, key, 0, false);
            assert_eq!(heard.take(), [Key(code, 0)], "{key:#x}");
        }
        // An event that a program made can lack the second.
        for (key, code, flag) in [(0x3c, 54, shift), (0x37, 125, command)] {
            send(FLAGS, key, flag, false);
            send(FLAGS, key, 0, false);
            assert_eq!(heard.take(), [Key(code, 1), Key(code, 0)], "{key:#x}");
        }
        // Another modifier, which you hold, has its bit, and one without it
        // doesn't say which of two goes up.
        send(FLAGS, 0x37, command | 0x8, false);
        send(FLAGS, 0x38, command | 0x8 | shift, false);
        send(FLAGS, 0x3c, command | 0x8 | shift, false);
        send(FLAGS, 0x38, command | 0x8 | shift, false);
        send(FLAGS, 0x3c, command | 0x8, false);
        send(FLAGS, 0x37, 0, false);
        let sent = [(125, 1), (42, 1), (54, 1), (42, 0), (54, 0), (125, 0)];
        assert_eq!(heard.take(), sent.map(|(code, value)| Key(code, value)));
        // The left one goes up while the right one holds the flag.
        send(FLAGS, 0x38, shift | 0x2, false);
        send(FLAGS, 0x3c, shift | 0x6, false);
        send(FLAGS, 0x38, shift | 0x4, false);
        send(FLAGS, 0x3c, 0, false);
        let sent = [Key(42, 1), Key(54, 1), Key(42, 0), Key(54, 0)];
        assert_eq!(heard.take(), sent);
        // Caps Lock goes on, and off again. The desktop's may not have been
        // the same before, so it hears which after the key.
        for (flags, locks) in [(1 << 16, ON), (0, OFF)] {
            send(FLAGS, 0x39, flags, false);
            assert_eq!(heard.take(), [Key(58, 1), Key(58, 0), locks]);
        }
    }

    /// AppKit gives a window no `keyUp:` while Command is held.
    fn command(name: &str) {
        let (_window, appkits, heard) = heard(name);
        let send = |kind, code, flags| {
            appkits.sendEvent(&key_event(&appkits, kind, code, flags, false));
        };
        send(FLAGS, 0x38, 1 << 17 | 0x2);
        send(DOWN, 0x00, 1 << 17 | 0x2);
        heard.take();
        send(FLAGS, 0x37, 1 << 17 | 0x2 | COMMAND);
        assert_eq!(heard.take(), [Key(30, 0), Key(125, 1)]);
        send(DOWN, 0x08, 1 << 17 | 0x2 | COMMAND);
        assert_eq!(heard.take(), [Key(46, 1), Key(46, 0)]);
        appkits.sendEvent(&key_event(&appkits, DOWN, 0x08, COMMAND, true));
        assert_eq!(heard.take(), []);
        send(FLAGS, 0x37, 1 << 17 | 0x2);
        send(FLAGS, 0x38, 0);
        assert_eq!(heard.take(), [Key(125, 0), Key(42, 0)]);
    }

    /// What AppKit says when `window` gets or loses your keyboard.
    fn say(window: &NSWindow, what: &NSNotificationName) {
        // SAFETY: the object is a window, as the notification's has to be.
        unsafe {
            NSNotificationCenter::defaultCenter().postNotificationName_object(what, Some(window));
        }
    }

    fn blur(name: &str) {
        // SAFETY: the name is a constant of AppKit.
        let resigned = unsafe { NSWindowDidResignKeyNotification };
        let blurred: fn(&NSWindow, &NSNotificationName) = say;
        let closed: fn(&NSWindow, &NSNotificationName) = |window, _| window.close();
        for (how, lose) in [("blurred", blurred), ("closed", closed)] {
            let (_window, appkits, heard) = heard(&format!("{name}: {how}"));
            let hold = |kind, code, flags| {
                appkits.sendEvent(&key_event(&appkits, kind, code, flags, false));
            };
            hold(FLAGS, 0x3c, 1 << 17 | 0x4);
            hold(DOWN, 0x00, 1 << 17 | 0x4);
            mouse(&appkits, NSEventType::LeftMouseDown, (30.0, 40.0));
            heard.take();
            lose(&appkits, resigned);
            assert_eq!(heard.take(), [Button(0x110, 0), Key(30, 0), Key(54, 0)]);
            lose(&appkits, resigned);
            assert_eq!(heard.take(), []);
        }
    }

    thread_local! {
        static CAPS_LOCK: Cell<bool> = const { Cell::new(false) };
    }

    /// Has AppKit say that the Mac's Caps Lock is as [`CAPS_LOCK`] has it, from
    /// now on, because changing the real one changes it for the whole Mac.
    pub fn keep_caps_lock() {
        type Flags = extern "C-unwind" fn(&AnyClass, Sel) -> NSEventModifierFlags;
        extern "C-unwind" fn flags(_: &AnyClass, _: Sel) -> NSEventModifierFlags {
            match CAPS_LOCK.get() {
                true => NSEventModifierFlags::CapsLock,
                false => NSEventModifierFlags::empty(),
            }
        }
        let method = NSEvent::class().class_method(sel!(modifierFlags)).unwrap();
        // SAFETY: the function has the signature of `NSEvent`'s class method
        // `modifierFlags`, which only the main thread calls here.
        unsafe { method.set_implementation(mem::transmute::<Flags, Imp>(flags)) };
    }

    fn caps_lock(name: &str) {
        // SAFETY: the names are constants of AppKit.
        let (gained, lost) = unsafe {
            (
                NSWindowDidBecomeKeyNotification,
                NSWindowDidResignKeyNotification,
            )
        };
        let (_window, appkits, heard) = heard(name);
        for (on, locks) in [(true, ON), (false, OFF)] {
            // It changes while another app has the keyboard.
            CAPS_LOCK.set(on);
            assert_eq!(heard.take(), []);
            say(&appkits, gained);
            let sent = heard.take();
            assert!(matches!(sent[0], Keymap(_)), "{sent:?}");
            assert_eq!(sent[1..], [locks], "Caps Lock is on: {on}");
            say(&appkits, lost);
        }
    }

    unsafe extern "C" {
        static kTISNotifySelectedKeyboardInputSourceChanged: &'static NSNotificationName;
    }

    fn layout(name: &str) {
        for keyboard in [ANSI, ISO] {
            layout_on(keyboard, &format!("{name}: {keyboard}"));
        }
    }

    fn layout_on(keyboard: i64, name: &str) {
        pressed_on(keyboard, 0x00, 0);
        let heard = Heard::default();
        let (_window, appkits) = open_on(name, &Memory::placed(), heard.clone());
        let keymap = heard.take_keymap();
        // `ap` finds the keys that an agent's tools press in it too.
        assert!(Layout::from_keymap(&keymap, 0).is_some(), "{keymap}");

        // AppKit says what each key types in the layout that you use, and the
        // accent of a dead key. Each is at most one character in most layouts.
        let (shift, option) = (NSEventModifierFlags::Shift, NSEventModifierFlags::Option);
        let (mut typed, mut dead) = (0, 0);
        for (key, _) in CHARACTERS {
            let event = pressed_on(keyboard, key, 0);
            let code = position(key, keyboard == ISO).unwrap();
            let keysyms = keysyms(&keymap, code);
            let held = [NSEventModifierFlags::empty(), shift, option, shift | option];
            for (at, held) in held.into_iter().enumerate() {
                let text = event.charactersByApplyingModifiers(held).unwrap();
                let text = text.to_string();
                let keysym = keysyms.get(at).copied().unwrap_or("NoSymbol");
                let mut characters = text.chars().filter(|c| !c.is_control());
                let expected = match (characters.next(), characters.next()) {
                    // These have a keysym of their own, which the compositor's
                    // tests check.
                    (Some('Α'..='Ω' | 'α'..='ω' | 'А'..='я'), None) if keysym.starts_with("0x") => {
                        keysym.to_owned()
                    }
                    (Some(character), None) => format!("U{:04X}", u32::from(character)),
                    _ => "NoSymbol".to_owned(),
                };
                // A dead key's event has no characters of its own.
                if ["`", "´", "^", "~", "¨"].contains(&&*text) {
                    let pressed = pressed_on(keyboard, key, held.0);
                    let waits = pressed.characters().unwrap().is_empty();
                    assert_eq!(keysym.starts_with("dead_"), waits, "{key:#x} at {at}");
                }
                if keysym.starts_with("dead_") {
                    assert!(!text.is_empty(), "{key:#x} at {at} is {keysym}");
                    dead += 1;
                } else {
                    assert_eq!(keysym, expected, "{key:#x} at {at} types {text:?}");
                    typed += usize::from(keysym != "NoSymbol");
                }
            }
        }
        assert!(typed > dead, "{typed} characters, and {dead} dead keys");

        // SAFETY: the names are constants of AppKit and Carbon.
        let (gained, lost, selected) = unsafe {
            (
                NSWindowDidBecomeKeyNotification,
                NSWindowDidResignKeyNotification,
                kTISNotifySelectedKeyboardInputSourceChanged,
            )
        };
        // Each time, because another window may have sent its own.
        say(&appkits, gained);
        assert_eq!(heard.take_keymap(), keymap);
        say(&appkits, lost);
        assert_eq!(heard.take(), []);
        mouse(&appkits, NSEventType::LeftMouseDown, (30.0, 40.0));
        assert_eq!(heard.take()[0], Keymap(keymap.clone()));

        // Only the window with your keyboard passes on a change of layout.
        // The test says what macOS says then, and selects no other layout,
        // because that changes it for the whole Mac.
        let focused = Heard::default();
        let other = format!("{name}: the other");
        let (_other, appkits) = open_on(&other, &Memory::placed(), focused.clone());
        say(&appkits, gained);
        focused.take();
        // It reaches the whole Mac, so another run of this test, or you, can
        // send one too, and two come here.
        for _ in 0..2 {
            // SAFETY: the notification has no more than its name.
            unsafe {
                NSDistributedNotificationCenter::defaultCenter()
                    .postNotificationName_object_userInfo_deliverImmediately(
                        selected, None, None, false,
                    );
            }
        }
        // One notice reaches both windows before the loop goes on.
        while focused.0.borrow().is_empty() {
            hear();
        }
        let sent = focused.take();
        assert!(
            (sent.chunks(2)).all(|sent| *sent == [Keymap(keymap.clone()), OFF]),
            "{sent:?}"
        );
        assert_eq!(heard.take(), []);
    }

    /// The keysyms that `keymap` gives the key with the evdev code `code`.
    fn keysyms(keymap: &str, code: u16) -> Vec<&str> {
        let start = format!("key <K{code}> {{ [ ");
        let line = keymap.lines().find_map(|line| line.strip_prefix(&start));
        let list = line.map(|line| line.strip_suffix(" ] };").unwrap());
        list.map(|list| list.split(", ").collect())
            .unwrap_or_default()
    }
}
