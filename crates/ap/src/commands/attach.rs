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
//! draws, because the harness goes on and won't. When a signal ends it, that
//! is left out if your terminal takes no output for [`PUT_BACK_WAIT`]. For a
//! headless run, and a session, `ap attach` reads none of your input.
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

use std::ffi::OsString;
use std::io::{self, IsTerminal, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::Duration;

use ap::output;
use ap::runs::{self, End, FromRun};

use super::exec::pass_on;
use super::run::{Gui, RawMode, close_window, open_window, pass_keys, take_signals, taken_signals};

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

/// Turns off the modes that a harness may have turned on: the application
/// cursor keys (1) and keypad, mouse reports (9, 1000, 1002, and 1003) and
/// how they are written (1005, 1006, 1015, and 1016), focus reports (1004),
/// and bracketed paste (2004). It shows the cursor too. Each is named,
/// because some terminals keep each mouse mode apart. It also leaves an
/// alternate screen entered with mode 1047, which `vt100` doesn't follow.
/// That one changes nothing on the normal screen.
const MODES_OFF: &[u8] =
    b"\x1b[?1;9;1000;1002;1003;1004;1005;1006;1015;1016;1047;2004l\x1b>\x1b[?25h";

/// Makes the whole screen the scroll region, and turns origin mode off. Each
/// moves the cursor to the top, so this saves the cursor and restores it. If
/// origin mode was on, that turns it on again.
const REGION_OFF: &[u8] = b"\x1b7\x1b[?6l\x1b[r\x1b8";

/// Turns origin mode off, and moves the cursor to the last row, because
/// turning it off moves the cursor to the top, over what the harness drew.
const ORIGIN_OFF: &[u8] = b"\x1b[?6l\x1b[999H";

/// Puts back the default colors and text style, ASCII as both character sets
/// (G0 and G1) with G0 in use, autowrap, and the cursor's shape. It comes
/// after what restores a cursor, which restores some of these too, and after
/// [`KEYBOARD_OFF`], whose end an old terminal may read as underlining.
const DRAWING_OFF: &[u8] = b"\x1b[m\x1b(B\x1b)B\x0f\x1b[?7h\x1b[0 q";

/// How long a signal that ends `ap attach` waits for your terminal to take
/// what puts it back, so that one that is only slow gets it too.
const PUT_BACK_WAIT: Duration = Duration::from_secs(1);

/// Your terminal, as an interactive run's harness has left it, or `None` once
/// [`put_back`] has put it back, and nothing more is drawn. It follows the
/// modes, which are all set in ASCII, so it reads nothing else. An emoji in
/// the last column can make `vt100` 0.18.1 panic.
type Drawn = Mutex<Option<vt100::Parser>>;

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
    let drawn = (interactive && output::stdout().is_terminal())
        .then(|| Arc::new(Mutex::new(Some(vt100::Parser::default()))));
    let signals = terminal || drawn.is_some();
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
        let drawn = drawn.clone();
        take_signals(None, move || {
            // Your terminal may take no output, and then neither the relay's
            // write, which holds `drawn`, nor this one ends.
            let drawn = drawn.clone();
            let (written, wait) = mpsc::channel::<()>();
            thread::spawn(move || {
                put_back(drawn.as_deref());
                drop(written);
            });
            let _ = wait.recv_timeout(PUT_BACK_WAIT);
        });
    }
    if interactive {
        pass_keys(Arc::clone(&writer), false, None, Some(&LEFT));
    }
    let end = relay(&mut stream, drawn.as_deref());
    put_back(drawn.as_deref());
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

/// Leaves the alternate screen, if the harness is on it, turns off the modes
/// it may have turned on, and puts back how your terminal draws, once. Write
/// errors are ignored, because a terminal that went away has nothing to put
/// back, and neither has output that isn't a terminal, which has no `drawn`.
fn put_back(drawn: Option<&Drawn>) {
    // Held until it is all written, so that no output comes after it.
    let mut drawn = drawn.map(|drawn| drawn.lock().unwrap_or_else(PoisonError::into_inner));
    let Some(mut terminal) = drawn.as_mut().and_then(|drawn| drawn.take()) else {
        return;
    };
    let mut back = [END_STRING, KEYBOARD_OFF].concat();
    if terminal.screen().alternate_screen() {
        back.extend(LEAVE_ALTERNATE);
    }
    terminal.process(&back);
    back.extend([MODES_OFF, KEYBOARD_OFF, REGION_OFF].concat());
    if has_origin_mode(terminal) {
        back.extend(ORIGIN_OFF);
    }
    back.extend(DRAWING_OFF);
    let mut stdout = output::stdout();
    let _ = stdout.write_all(&back);
    let _ = stdout.flush();
}

/// Whether origin mode is on in `terminal`, which `vt100` follows and doesn't
/// say. The top left is then the scroll region's, here the second row.
/// `vt100` keeps the mode for each screen, and some terminals, such as tmux,
/// for both at once, so this looks at the normal screen and then the other.
fn has_origin_mode(mut terminal: vt100::Parser) -> bool {
    ["", "\x1b[?47h"].iter().any(|enter| {
        terminal.process(format!("{enter}\x1b[2r\x1b[H").as_bytes());
        terminal.screen().cursor_position().0 == 1
    })
}

/// Writes the run's output to this process's until `ap run` hangs up, and
/// returns how `ap attach` ends if `ap run` cut it off first, or if what
/// reads the output went away. With `drawn`, it is drawn there too, and once
/// your terminal has been put back, a signal is ending `ap attach`, and the
/// rest is dropped.
fn relay(stream: &mut UnixStream, drawn: Option<&Drawn>) -> Option<End> {
    loop {
        let ended = match runs::read_from_run(stream) {
            Ok(Some(FromRun::Stdout(bytes))) => {
                let mut drawn =
                    drawn.map(|drawn| drawn.lock().unwrap_or_else(PoisonError::into_inner));
                if let Some(drawn) = &mut drawn {
                    let Some(terminal) = drawn.as_mut() else {
                        continue;
                    };
                    let ascii: Vec<u8> = bytes.iter().copied().filter(u8::is_ascii).collect();
                    terminal.process(&ascii);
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
