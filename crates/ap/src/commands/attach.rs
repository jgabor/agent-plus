//! `ap attach [--gui] <run>`, from SPEC.md's `ap attach` section. It connects
//! to the run's socket, which the run's `ap run` serves, as [`ap::runs`]
//! says, and asks to attach. `ap run` says whether the run is interactive,
//! then, for an interactive run, sends the harness's whole screen, drawn
//! again as `ap run`'s terminal shows it. Then it sends the output it shows
//! from then on. A session is answered as a headless run is, and its output
//! from then on is what the session process adds to the session's log, as
//! `ap logs` prints it. All of it is filtered already, and `ap attach`
//! writes it to its own output.
//!
//! For an interactive run, what you type goes to the harness, as `ap run`'s
//! keys do, and your terminal, if your input is one, is put in raw mode for
//! as long as `ap attach` lasts, as `ap run` puts its own. The run's
//! terminal keeps the size of `ap run`'s. `Ctrl-]` leaves: `ap attach` hangs
//! up, as closing its terminal would, and exits 0. However it ends, it
//! turns off what the harness turned on in your terminal, and puts back how it
//! draws, and any color, tab stop, or alternate scroll the harness changed,
//! because the harness goes on and won't. When a signal ends it, that is left
//! out if your terminal takes no output for [`PUT_BACK_WAIT`]. For a headless
//! run, and a session, `ap attach` reads none of your input.
//!
//! With `--gui`, `ap attach` fails as `ap run --gui` does on a session with
//! no Wayland socket, before it connects. Otherwise it asks `ap run` for the
//! run's screen too, which comes with the answer, as a screen of its own for
//! a window, as [`ap::window::Screens`] gives it. A run with no desktop is
//! refused, and `ap run` says why. `ap attach` opens the window before it
//! puts your terminal in raw mode, and its pointer and keys go on the run's
//! socket, which `ap run` passes on to the desktop. Closing the window
//! leaves `ap attach` attached, and `ap attach` closes it as it ends.
//!
//! `ap run` hangs up once the run has ended, and it has added the run's
//! status to the run's record, so `ap attach` then exits with that
//! status, as `ap ps -a` shows it, or with 125 if there is none. An `ap
//! attach` that falls too far behind the run's output is cut off, and exits
//! with 125. One whose own output loses its reader ends as `ap exec` does.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::{self, IsTerminal, Write};
use std::mem;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::Duration;

use ap::output;
use ap::runs::{self, End, FromRun};
use vte::{Params, Perform};

use super::exec::pass_on;
use super::run::{
    Gui, RawMode, close_window, open_window, pass_keys, take_signals, taken_signals, terminal_size,
};

/// Set once you have typed the key that leaves.
static LEFT: AtomicBool = AtomicBool::new(false);

/// Ends a string, such as a title, that the harness has begun and not ended,
/// in which a terminal would ignore what comes after. A terminal that isn't
/// in one ignores it.
const END_STRING: &[u8] = b"\x1b\\";

/// Turns off the kitty keyboard protocol, by taking off its stack more than
/// any harness puts there, and modifyOtherKeys. The normal and the alternate
/// screen each have a stack, so this is written on the screen that the
/// harness is on, and on the normal one.
const KEYBOARD_OFF: &[u8] = b"\x1b[<9999u\x1b[>4m";

/// Leaves the alternate screen. On the normal screen, it would move the
/// cursor to wherever a program last left that screen. Origin mode goes off
/// first, because tmux would keep it.
const LEAVE_ALTERNATE: &[u8] = b"\x1b[?6l\x1b[?1049l";

/// Goes to the alternate screen from the normal one, takes the keyboard flags
/// off it, and comes back at [`ALTERNATE_LEFT`]. The terminal shows nothing of
/// that screen, because this is one synchronized update (2026). Mode 1049 is
/// the one that every terminal knows, and it puts the cursor back.
const ALTERNATE_KEYBOARD_OFF: &[u8] = b"\x1b[?2026h\x1b[?1049h\x1b[<9999u";
const ALTERNATE_LEFT: &[u8] = b"\x1b[?1049l\x1b[?2026l";

/// Turns off the modes that a harness may have turned on: the application
/// cursor keys (1) and keypad, mouse reports (9, 1000, 1002, and 1003) and
/// how they are written (1005, 1006, 1015, and 1016), focus reports (1004),
/// bracketed paste (2004), and reports of a color scheme (2031). It shows the
/// cursor too. Each is named, because some terminals keep each mouse mode
/// apart. It also leaves an alternate screen entered with mode 1047, and leaves
/// the cursor where it is. That one changes nothing on the normal screen.
const MODES_OFF: &[u8] =
    b"\x1b[?1;9;1000;1002;1003;1004;1005;1006;1015;1016;1047;2004;2031l\x1b>\x1b[?25h";

/// Turns origin mode off, and moves the cursor to the last row, because
/// turning it off moves the cursor to the top, over what the harness drew.
const ORIGIN_OFF: &[u8] = b"\x1b[?6l\x1b[999H";

/// Puts back the default colors and text style, ASCII as both character sets
/// (G0 and G1) with G0 in use, autowrap, and the cursor's shape, and turns
/// reverse screen (5) and insert mode (4) off. It comes after what restores a
/// cursor, which restores some of these too, and after [`KEYBOARD_OFF`], whose
/// end an old terminal may read as underlining.
const DRAWING_OFF: &[u8] = b"\x1b[m\x1b(B\x1b)B\x0f\x1b[?5l\x1b[4l\x1b[?7h\x1b[0 q";

/// Saves alternate scroll (1007), before the harness can change it, because
/// terminals differ in whether it is on at first.
const SAVE_SCROLL: &[u8] = b"\x1b[?1007s";

/// Turns alternate scroll on, as most terminals have it at first.
const SCROLL_ON: &[u8] = b"\x1b[?1007h";

/// Puts back what [`SAVE_SCROLL`] saved. A terminal that can't save a mode,
/// such as Alacritty, ignores both.
const RESTORE_SCROLL: &[u8] = b"\x1b[?1007r";

/// How long a signal that ends `ap attach` waits for your terminal to take
/// what puts it back, so that one that is only slow gets it too.
const PUT_BACK_WAIT: Duration = Duration::from_secs(1);

/// What an interactive run's harness has changed in your terminal, or `None`
/// once [`put_back`] has put it back, and nothing more is written.
type Shown = Mutex<Option<(vte::Parser, Changed)>>;

/// What the harness has changed in your terminal, where what puts it back
/// depends on it. The rest is put back whether the harness changed it or not.
#[derive(Default)]
struct Changed {
    /// The mode that entered the alternate screen, if the harness is on it.
    alternate: Option<u16>,
    /// How many sets of kitty keyboard flags the alternate screen holds.
    alternate_flags: u16,
    /// Whether the harness has turned origin mode on. This stays true once it
    /// turns it off, because a saved cursor can bring it back, and because
    /// terminals differ in whether the two screens share it.
    origin: bool,
    /// The OSC codes of the colors that the harness has set: the palette (4),
    /// the text (10), what is behind it (11), and the cursor (12). The others
    /// may be ones that you set, as a shell's theme does, so they stay.
    colors: BTreeSet<u16>,
    /// Whether the harness has changed alternate scroll.
    scroll: bool,
    /// Whether what [`SAVE_SCROLL`] saved may be gone, because the harness has
    /// saved its own since, or because VTE drops it once it is restored, and at
    /// a full reset.
    scroll_lost: bool,
    /// Whether the harness has put yours back itself, and not changed it since.
    /// A terminal that can't save a mode has ignored that.
    scroll_restored: bool,
    /// Whether the harness has set or cleared a tab stop.
    tabs: bool,
    /// Whether it has while on the alternate screen, which has its own in kitty.
    alternate_tabs: bool,
}

impl Changed {
    fn set_mode(&mut self, mode: u16, on: bool) {
        match (mode, on) {
            (47 | 1047 | 1049, true) => self.alternate = self.alternate.or(Some(mode)),
            (47 | 1047 | 1049, false) => self.alternate = None,
            (6, true) => self.origin = true,
            (1007, _) => (self.scroll, self.scroll_restored) = (true, false),
            _ => {}
        }
    }

    fn change_tabs(&mut self) {
        self.tabs = true;
        self.alternate_tabs |= self.alternate.is_some();
    }
}

impl Perform for Changed {
    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], _ignore: bool, last: char) {
        // A parameter that isn't there is 0, as an empty one is.
        let param = |index| params.iter().nth(index).map_or(0, |param| param[0]);
        match (intermediates, last) {
            (b"?", 'h' | 'l') => {
                for mode in params {
                    self.set_mode(mode[0], last == 'h');
                }
            }
            (b"?", 's') if params.iter().any(|mode| mode == [1007]) => {
                self.scroll_lost = self.scroll && !self.scroll_restored;
            }
            (b"?", 'r') if params.iter().any(|mode| mode == [1007]) => {
                self.scroll |= self.scroll_lost;
                self.scroll_restored = !self.scroll_lost;
                self.scroll_lost = true;
            }
            // Clears tab stops, or changes them as its parameter says.
            (b"", 'g') | (b"" | b"?", 'W') => self.change_tabs(),
            (_, 'u') if self.alternate.is_none() => {}
            (b">", 'u') => self.alternate_flags = self.alternate_flags.saturating_add(1),
            (b"<", 'u') => {
                self.alternate_flags = self.alternate_flags.saturating_sub(param(0).max(1));
            }
            // Changes the flags in use, which are the screen's own when it holds
            // no others: sets exactly these, adds them (2), or takes them off (3).
            (b"=", 'u') => match (param(0), param(1)) {
                (0, 0 | 1) if self.alternate_flags == 1 => self.alternate_flags = 0,
                (0, _) | (_, 3) => {}
                _ => self.alternate_flags = self.alternate_flags.max(1),
            },
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], _ignore: bool, last: u8) {
        match (intermediates, last) {
            // A full reset, which not every terminal resets its colors for.
            ([], b'c') => {
                *self = Changed {
                    colors: mem::take(&mut self.colors),
                    scroll_lost: true,
                    ..Changed::default()
                };
            }
            // Sets a tab stop.
            ([], b'H') => self.change_tabs(),
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell: bool) {
        let Some((code, values)) = params.split_first() else {
            return;
        };
        // `?` asks for a color, and nothing leaves it as it is.
        let sets = |value: &&[u8]| !matches!(*value, b"" | b"?");
        match str::from_utf8(code).map(str::parse::<u16>) {
            // Each color comes after its place in the palette.
            Ok(Ok(4)) if values.iter().skip(1).step_by(2).any(sets) => {
                self.colors.insert(4);
            }
            // A second color is for the next code, and so on.
            Ok(Ok(code @ 10..=12)) => {
                let set = (code..=12).zip(values).filter(|(_, value)| sets(value));
                self.colors.extend(set.map(|(code, _)| code));
            }
            _ => {}
        }
    }
}

/// The arguments of `ap attach`.
pub struct Args {
    /// The run's name.
    name: String,
    /// Whether `--gui` opens the run's desktop in a window.
    gui: bool,
}

/// Reads `ap attach`'s arguments: one run's name, and `--gui` at most once,
/// before or after it. Anything else is bad usage.
pub fn parse(args: &[OsString]) -> Option<Args> {
    let mut name = None;
    let mut gui = false;
    for arg in args {
        if arg == "--gui" && !gui {
            gui = true;
        } else if arg.as_encoded_bytes().starts_with(b"-") || name.is_some() {
            return None;
        } else {
            name = Some(arg.to_str()?.to_owned());
        }
    }
    Some(Args { name: name?, gui })
}

/// Attaches to the run until it ends, and returns the exit status.
pub fn run(args: &Args) -> u8 {
    match attach(args) {
        Ok(status) => status,
        Err(message) => {
            output::eprintln(format_args!("ap: {message}"));
            runs::FAILED_STATUS
        }
    }
}

fn attach(args: &Args) -> Result<u8, String> {
    let name = args.name.as_str();
    // SPEC.md's `ap attach`: `--gui` fails where `ap run --gui` does.
    if args.gui {
        find_socket()?;
    }
    let (runs, mut stream) = super::exec::connect(name)?;
    let lost = || format!("lost run {name}");
    runs::send_attach(&mut stream, args.gui).map_err(|_| lost())?;
    let (first, screen) = match args.gui {
        true => read_screen(&stream),
        false => (runs::read_from_run(&mut stream), None),
    };
    let interactive = match first {
        Ok(Some(FromRun::Attached(interactive))) => interactive,
        // `ap run` refused it, and the run goes on.
        Ok(Some(FromRun::End(End::Failed(status, reason)))) => {
            output::eprintln(format_args!("ap: {reason}"));
            return Ok(status);
        }
        _ => return Err(lost()),
    };
    if args.gui && screen.is_none() {
        return Err(lost());
    }
    let writer = Arc::new(Mutex::new(stream.try_clone().map_err(|_| lost())?));
    let terminal = interactive && io::stdin().is_terminal();
    // What the harness draws goes to a file or a pipe as it is.
    let shown = (interactive && output::stdout().is_terminal())
        .then(|| Arc::new(Mutex::new(Some((vte::Parser::new(), Changed::default())))));
    let signals = terminal || shown.is_some();
    if signals {
        // Blocked before any thread starts, the window's too, so the thread
        // that takes them gets them, and a signal that ends `ap attach` puts
        // your terminal back.
        // SAFETY: the set is valid, and a null old set is allowed.
        unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &taken_signals(), std::ptr::null_mut()) };
    }
    // Its error shows before your terminal is in raw mode.
    let window = match screen {
        Some(screen) => {
            let agent = match runs.get(name) {
                Ok(Some(run)) => run.agent,
                _ => return Err(lost()),
            };
            open_window(&agent, name, screen, &writer)
        }
        None => None,
    };
    let raw = match terminal.then(RawMode::start).transpose() {
        Ok(raw) => raw,
        Err(error) => {
            close_window(window);
            return Err(format!("can't set up your terminal: {error}"));
        }
    };
    if signals {
        let shown = shown.clone();
        take_signals(Vec::new(), move || {
            // Your terminal may take no output, and then neither the relay's
            // write, which holds `shown`, nor this one ends.
            let shown = shown.clone();
            let (written, wait) = mpsc::channel::<()>();
            thread::spawn(move || {
                put_back(shown.as_deref());
                drop(written);
            });
            let _ = wait.recv_timeout(PUT_BACK_WAIT);
        });
    }
    if let Some(shown) = &shown {
        // Held, so that this doesn't come after what puts your terminal back.
        let shown = shown.lock().unwrap_or_else(PoisonError::into_inner);
        if shown.is_some() {
            // If this fails, so does what the relay writes next, which says so.
            let mut stdout = output::stdout();
            let _ = stdout.write_all(SAVE_SCROLL).and_then(|()| stdout.flush());
        }
    }
    if interactive {
        pass_keys(Arc::clone(&writer), false, None, Some(&LEFT));
    }
    let end = relay(&mut stream, shown.as_deref());
    put_back(shown.as_deref());
    // SPEC.md's `ap attach`: ending `ap attach` closes its window.
    close_window(window);
    drop(raw);
    match end {
        Some(End::Exited(status)) => return Ok(status),
        Some(End::Failed(status, reason)) => {
            output::eprintln(format_args!("ap: {reason}"));
            return Ok(status);
        }
        None => {}
    }
    if LEFT.load(Ordering::Relaxed) {
        return Ok(0);
    }
    // `ap run` has hung up, after it recorded how the run ended.
    match runs.get(name) {
        Ok(Some(run)) => run.exited.ok_or_else(lost),
        _ => Err(lost()),
    }
}

/// Fails unless the session has a Wayland socket, as `ap run --gui` does.
#[cfg(target_os = "linux")]
fn find_socket() -> Result<(), String> {
    ap::window::find_socket()
        .map_err(|_| "`ap attach --gui` needs a Wayland socket, and this session has none".into())
}

/// No window opens on macOS yet.
#[cfg(not(target_os = "linux"))]
fn find_socket() -> Result<(), String> {
    Err("`ap attach --gui` is not built yet".into())
}

/// Reads `ap run`'s answer to an attach that asked for the run's screen,
/// and the screen that came with it, if one did. A screen is the file and
/// the stream, and anything else is none.
#[cfg(target_os = "linux")]
fn read_screen(stream: &UnixStream) -> (io::Result<Option<FromRun>>, Option<io::Result<Gui>>) {
    match runs::read_attached(stream) {
        Ok(Some((first, files))) => {
            let screen = <[_; 2]>::try_from(files).ok().map(Gui::try_from);
            (Ok(Some(first)), screen)
        }
        Ok(None) => (Ok(None), None),
        Err(error) => (Err(error), None),
    }
}

/// Nothing asks on macOS, where `--gui` fails before `ap attach` connects.
#[cfg(not(target_os = "linux"))]
fn read_screen(_stream: &UnixStream) -> (io::Result<Option<FromRun>>, Option<io::Result<Gui>>) {
    (Err(ap::not_on_macos()), None)
}

/// Puts a tab stop every 8 columns of your terminal, and no other. Only some
/// terminals have a sequence for that (`CSI ? 5 W`), so this sets each too. On
/// the others, a window that grows later can have none past its size now. The
/// cursor stays in place.
fn reset_tabs() -> Vec<u8> {
    let columns = terminal_size(libc::STDOUT_FILENO).columns;
    let mut reset = b"\x1b7\x1b[3g\x1b[?5W".to_vec();
    for column in (9..=columns).step_by(8) {
        reset.extend(format!("\x1b[{column}G\x1bH").into_bytes());
    }
    reset.extend(b"\x1b8");
    reset
}

/// Leaves the alternate screen, if the harness is on it, turns off the modes
/// it may have turned on, and puts back how your terminal draws, and the
/// colors, tab stops, and alternate scroll that the harness changed, once.
/// Write errors are ignored, because a terminal that went away has nothing to
/// put back, and neither has output that isn't a terminal, which has no
/// `shown`.
fn put_back(shown: Option<&Shown>) {
    // Held until it is all written, so that no output comes after it.
    let mut shown = shown.map(|shown| shown.lock().unwrap_or_else(PoisonError::into_inner));
    let Some((mut parser, mut changed)) = shown.as_mut().and_then(|shown| shown.take()) else {
        return;
    };
    let mut back = [END_STRING, KEYBOARD_OFF].concat();
    // This ends a color that the harness hasn't, which sets it.
    parser.advance(&mut changed, &back);
    let tabs = if changed.tabs {
        reset_tabs()
    } else {
        Vec::new()
    };
    if changed.alternate.is_some() {
        back.extend(&tabs);
        if changed.alternate != Some(1047) {
            back.extend(LEAVE_ALTERNATE);
        }
    } else if changed.alternate_flags > 0 || changed.alternate_tabs {
        back.extend(ALTERNATE_KEYBOARD_OFF);
        back.extend(&tabs);
        back.extend(ALTERNATE_LEFT);
    }
    back.extend([MODES_OFF, KEYBOARD_OFF, output::REGION_OFF.as_bytes()].concat());
    if changed.origin {
        back.extend(ORIGIN_OFF);
    }
    back.extend(&tabs);
    if changed.scroll {
        if changed.scroll_restored {
            back.extend(SAVE_SCROLL);
        }
        back.extend(SCROLL_ON);
        if changed.scroll_restored || !changed.scroll_lost {
            back.extend(RESTORE_SCROLL);
        }
    }
    for code in changed.colors {
        // What resets a color has the code that sets it, and 100 more.
        back.extend(format!("\x1b]{}\x1b\\", code + 100).into_bytes());
    }
    back.extend(DRAWING_OFF);
    let mut stdout = output::stdout();
    let _ = stdout.write_all(&back);
    let _ = stdout.flush();
}

/// Writes the run's output to this process's until `ap run` hangs up, and
/// returns how `ap attach` ends if `ap run` cut it off first, or if what
/// reads the output went away. With `shown`, it is followed there too, and once
/// your terminal has been put back, a signal is ending `ap attach`, and the
/// rest is dropped.
fn relay(stream: &mut UnixStream, shown: Option<&Shown>) -> Option<End> {
    loop {
        let ended = match runs::read_from_run(stream) {
            Ok(Some(FromRun::Stdout(bytes))) => {
                let mut shown =
                    shown.map(|shown| shown.lock().unwrap_or_else(PoisonError::into_inner));
                if let Some(shown) = &mut shown {
                    let Some((parser, changed)) = shown.as_mut() else {
                        continue;
                    };
                    parser.advance(changed, &bytes);
                }
                pass_on(output::stdout(), &bytes)
            }
            Ok(Some(FromRun::Stderr(bytes))) => pass_on(output::stderr(), &bytes),
            Ok(Some(FromRun::End(end))) => Some(end),
            _ => return None,
        };
        if ended.is_some() {
            return ended;
        }
    }
}
