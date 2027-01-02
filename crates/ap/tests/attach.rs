//! `ap attach`, from SPEC.md's `ap attach` section, against a fake run.
//! Nothing here boots: a test makes a run active the way a run process does,
//! by holding the lock on its record, and plays the run's `ap run` on its
//! socket. Two terminals on one run in a VM are checked in `t1`.

#[cfg(target_os = "linux")]
use std::io::Read;
#[cfg(target_os = "linux")]
use std::net::Shutdown;
#[cfg(target_os = "linux")]
use std::os::unix::net::UnixListener;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::{fs, io, process, thread};

#[cfg(target_os = "linux")]
use ap::runs::{End, FromExec, FromRun, read_from_exec, send_attached, send_to_exec};
use common::fake_run::Scratch;
#[cfg(target_os = "linux")]
use common::fake_run::{HANG, send_until_hung_up};
#[cfg(target_os = "linux")]
use guest::linux::open_terminal;
#[cfg(target_os = "linux")]
use guest::protocol::Size;

mod common;

/// The status `ap attach` exits with when `ap` fails.
#[cfg(target_os = "linux")]
const FAILED: u8 = 125;

// spec(ap attach): For a headless run, it streams the output from then on, and sends no input.
// spec(ap attach): When the run ends, `ap attach` exits with the run's exit status.
#[cfg(target_os = "linux")]
#[test]
fn ap_attach_streams_a_headless_run_s_output_and_exits_with_its_status() {
    let scratch = Scratch::new("headless");
    let (name, record, listener) = scratch.run();
    let run = thread::spawn(move || {
        let mut stream = listener.accept().unwrap().0;
        let asked = read_from_exec(&mut stream).unwrap();
        for message in [
            FromRun::Attached(false),
            FromRun::Stdout(b"to stdout".to_vec()),
            FromRun::Stderr(b"to stderr".to_vec()),
        ] {
            send_to_exec(&mut stream, &message).unwrap();
        }
        // The run ends: its `ap run` records its status, then hangs up as it
        // exits.
        store::record_exit(&record, 7).unwrap();
        drop(record);
        stream.shutdown(Shutdown::Write).unwrap();
        // All `ap attach` sends after it asks is the end of its stream.
        (asked, read_from_exec(&mut stream).unwrap())
    });

    let output = scratch.ap(&["attach", &name], b"typed\n");
    // Checked before the fake run is joined, which waits for a connection
    // that an `ap attach` that failed at once never makes.
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert_eq!(output.stdout, b"to stdout", "{output:?}");
    assert_eq!(output.stderr, b"to stderr", "{output:?}");
    let (asked, after) = run.join().unwrap();
    assert_eq!(asked, Some(FromExec::Attach(false)), "{output:?}");
    assert_eq!(after, None, "{output:?}");
}

/// `Ctrl-]` leaves an interactive run's `ap attach`, which hangs up and exits
/// 0. What came before it reaches the run, and nothing after it does. The
/// harness's keyboard modes make a terminal send it as a sequence. The run
/// checked in `t1` does this in a terminal.
#[cfg(target_os = "linux")]
#[test]
fn ctrl_close_bracket_leaves_an_interactive_run_s_attach_with_status_0() {
    for key in ["\x1d", "\x1b[93;5u", "\x1b[27;5;93~"] {
        let scratch = Scratch::new("leave");
        let (name, _record, listener) = scratch.run();
        let run = thread::spawn(move || {
            let mut stream = listener.accept().unwrap().0;
            // A guard against a hang: an `ap attach` that never leaves would
            // wait for the run, and the run for it, forever. Hung up on, it
            // fails.
            stream.set_read_timeout(Some(HANG)).unwrap();
            let asked = read_from_exec(&mut stream).unwrap();
            send_to_exec(&mut stream, &FromRun::Attached(true)).unwrap();
            let mut typed = Vec::new();
            while let Some(message) = read_from_exec(&mut stream).unwrap() {
                match message {
                    FromExec::Input(bytes) => typed.extend(bytes),
                    other => panic!("{other:?}"),
                }
            }
            (asked, typed)
        });

        let typing = format!("before{key}after");
        let output = scratch.ap(&["attach", &name], typing.as_bytes());
        // Checked before the fake run is joined, which waits for a connection
        // that an `ap attach` that failed at once never makes.
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let (asked, typed) = run.join().unwrap();
        assert_eq!(asked, Some(FromExec::Attach(false)), "{output:?}");
        assert_eq!(typed, b"before", "{output:?}");
    }
}

// spec(Commands): A command fails when the agent or the run that it acts on doesn't exist.
// spec(Commands): One that fails says why on standard error, and exits with status 125 if it is `ap run`, `ap attach`, `ap exec`, `ap acp`, `ap api`, `ap mcp`, `ap boot`, or `ap inspect --network`, and with status 1 if it is any other.
// spec(Commands): `ap attach`, `ap exec`, and `ap mcp` do the same for a run that has finished.
#[cfg(target_os = "linux")]
#[test]
fn attaching_to_a_run_that_has_finished_or_does_not_exist_fails_with_125() {
    let scratch = Scratch::new("gone");
    let (finished, record, listener) = scratch.run();
    drop(record);
    drop(listener);
    for (run, says) in [
        (finished.as_str(), format!("run {finished} has finished")),
        ("nosuchrun", "no run is named nosuchrun".to_owned()),
        ("not/a/run", "no run is named not/a/run".to_owned()),
    ] {
        let output = scratch.ap(&["attach", run], b"");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(FAILED.into()), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert!(stderr.contains(&says), "{stderr}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn attaching_to_a_run_whose_ap_run_hangs_up_with_no_status_fails_with_125() {
    let scratch = Scratch::new("lost");
    let (name, record, listener) = scratch.run();
    let run = thread::spawn(move || {
        let mut stream = listener.accept().unwrap().0;
        read_from_exec(&mut stream).unwrap();
        send_to_exec(&mut stream, &FromRun::Attached(false)).unwrap();
        // Killed, `ap run` records nothing.
        drop(record);
    });
    let output = scratch.ap(&["attach", &name], b"");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(FAILED.into()), "{output:?}");
    assert!(stderr.contains(&format!("lost run {name}")), "{stderr}");
    run.join().unwrap();
}

// spec(ap attach): If `ap attach` falls too far behind the run's output, it says so on standard error and exits with status 125, and the run goes on.
#[cfg(target_os = "linux")]
#[test]
fn an_attach_that_ap_run_cuts_off_says_why_and_fails_with_125() {
    let scratch = Scratch::new("behind");
    let (name, _record, listener) = scratch.run();
    let run = thread::spawn(move || {
        let mut stream = listener.accept().unwrap().0;
        read_from_exec(&mut stream).unwrap();
        let behind = "fell too far behind the run's output".to_owned();
        for message in [
            FromRun::Attached(false),
            FromRun::End(End::Failed(FAILED, behind)),
        ] {
            send_to_exec(&mut stream, &message).unwrap();
        }
        stream.shutdown(Shutdown::Both).unwrap();
    });
    let output = scratch.ap(&["attach", &name], b"");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(FAILED.into()), "{output:?}");
    assert_eq!(stderr, "ap: fell too far behind the run's output\n");
    run.join().unwrap();
}

// spec(Commands): If what reads the standard output or standard error of `ap attach` or `ap exec` goes away, the command exits with status 141 when the run, or the command that `ap exec` runs, next writes there.
#[cfg(target_os = "linux")]
#[test]
fn ap_attach_hangs_up_and_exits_with_141_once_the_reader_of_its_output_goes_away() {
    let scratch = Scratch::new("reader");
    for output in [FromRun::Stdout, FromRun::Stderr] {
        let (name, _record, listener) = scratch.run();
        let run = thread::spawn(move || {
            let mut stream = listener.accept().unwrap().0;
            read_from_exec(&mut stream).unwrap();
            send_to_exec(&mut stream, &FromRun::Attached(false)).unwrap();
            send_until_hung_up(stream, &output(b"y\n".to_vec()))
        });
        let status = scratch.ap_whose_reader_leaves(&["attach", &name]);
        assert!(run.join().unwrap(), "{status:?}");
        assert_eq!(status.code(), Some(141), "{status:?}");
    }
}

/// All that `ap attach` adds to what a harness has drawn, when it leaves the
/// run. `t1` checks it against a harness in a VM.
// spec(ap attach): This leaves its cursor in place, except that it can move to the last row if the harness turned on origin mode.
// spec(ap attach): When `ap attach` to an interactive run ends, your terminal also leaves insert mode and reverse screen, and turns off a kitty keyboard protocol that the harness left on for an alternate screen it is no longer on.
// spec(ap attach): If the harness changed the palette, or the default text, background, or cursor color, each one it changed goes back to the one in your terminal's own settings, and the others stay as they are.
// spec(ap attach): When `ap attach` to an interactive run ends, your terminal also turns off reports of a color scheme.
// spec(ap attach): If the harness changed alternate scroll, it goes back to what it was, or on if your terminal may have lost that.
// spec(ap attach): If the harness set or cleared a tab stop, your terminal has one every 8 columns again.
#[cfg(target_os = "linux")]
#[test]
fn ap_attach_puts_a_terminal_back_and_adds_nothing_to_a_pipe() {
    let scratch = Scratch::new("put-back");
    let size = Size {
        rows: 24,
        columns: 80,
    };
    let title = "\x1b[5;3Htext\x1b]0;half a title";
    let alternate = format!("\x1b[?1049h{title}");
    let region = "\x1b[5;10r\x1b[3;3Htext";
    let origin = format!("\x1b[?6h{region}");
    // tmux still has origin mode on once the harness has left this screen.
    let left_origin = format!("\x1b[?1049h\x1b[?6h\x1b[?1049l{region}");
    // It does once the harness has been on that screen again too.
    let left_again = format!("\x1b[?1049h\x1b[?6h\x1b[?1049l\x1b[?1049h\x1b[?1049l{region}");
    // The harness leaves that screen with keyboard flags on it, or without.
    let left_flags = "\x1b[?1049h\x1b[>1u\x1b[>5u\x1b[<u\x1b[?1049l\x1b[3;3Htext";
    let set_flags = "\x1b[?1047h\x1b[=5u\x1b[?1047l\x1b[3;3Htext";
    let no_flags = "\x1b[>1u\x1b[?1049h\x1b[>5u\x1b[<u\x1b[?1049l\x1b[3;3Htext";
    let unset_flags = "\x1b[?1049h\x1b[=5u\x1b[=0u\x1b[=31;3u\x1b[?1049l\x1b[3;3Htext";
    // This sets the flags in use to none, and others are still under them.
    let flags_under = "\x1b[?1049h\x1b[>1u\x1b[>5u\x1b[=0u\x1b[?1049l\x1b[3;3Htext";
    let flags_off = "\x1b[?2026h\x1b[?1049h\x1b[<9999u\x1b[?1049l\x1b[?2026l";
    // A second color is for the next code, and `?` asks for one.
    let colors = "\x1b]4;1;?;2;red\x1b\\\x1b]10;red;?;blue\x07\x1b[3;3Htext";
    let asked = "\x1b]4;1;?\x1b\\\x1b]10;?\x07\x1b]11;?\x07\x1b]12;?\x07\x1b[3;3Htext";
    // Ending a color that the harness hasn't ended sets it.
    let half_a_color = "\x1b[3;3Htext\x1b]11;blue";
    // A full reset leaves a color set on some terminals, and nothing else.
    let reset = "\x1b]11;blue\x07\x1b[?6h\x1b[?1049h\x1b[>1u\x1bc\x1b[3;3Htext";
    // An emoji that doesn't fit in the last column, then a wide character
    // where it was.
    let emoji = "\x1b[24;80H\u{2764}\u{fe0f}\x1b[23;79H中\x1b[3;3Htext";
    // This terminal saves alternate scroll before the harness can change it.
    let scroll = "\x1b[?1007h\x1b[3;3Htext";
    let scroll_back = "\x1b[?1007h\x1b[?1007r";
    // The harness puts it back itself, which Alacritty ignores, and VTE does
    // only once for each time it is saved. Or it saves its own over yours.
    let scroll_restored = "\x1b[?1007s\x1b[?1007l\x1b[?1007r\x1b[3;3Htext";
    let scroll_saved = "\x1b[?1007s\x1b[?1007h\x1b[?1007r";
    let scroll_again = "\x1b[?1007s\x1b[?1007l\x1b[?1007r\x1b[?1007s\x1b[?1007l\x1b[3;3Htext";
    let scroll_dropped = "\x1b[?1007s\x1b[?1007l\x1b[?1007r\x1b[?1007l\x1b[3;3Htext";
    let scroll_twice = "\x1b[?1007l\x1b[?1007r\x1b[?1007r\x1b[3;3Htext";
    let scroll_kept = "\x1b[?1007r\x1b[3;3Htext";
    let scroll_lost = "\x1b[?1007l\x1b[?1007s\x1b[?1007h\x1b[3;3Htext";
    // A full reset puts it back, and some terminals forget what they saved.
    let scroll_reset = "\x1b[?1007l\x1bc\x1b[3;3Htext";
    let reset_restored = "\x1bc\x1b[?1007r\x1b[3;3Htext";
    let reset_scroll = "\x1bc\x1b[?1007l\x1b[3;3Htext";
    let set_tab = "\x1b[3;3H\x1bHtext";
    let cleared_tabs = "\x1b[3g\x1b[3;3Htext";
    let current_tab = "\x1b[W\x1b[3;3Htext";
    let default_tabs = "\x1b[?5W\x1b[3;3Htext";
    let tab_reset = "\x1b[3g\x1bc\x1b[3;3Htext";
    let alternate_tab = format!("\x1b[?1049h{set_tab}");
    // kitty keeps the tab stops of the alternate screen for the next program.
    let left_tab = format!("\x1b[?1049h\x1bH\x1b[?1049l{set_tab}");
    let stops: String = (9..80)
        .step_by(8)
        .map(|column| format!("\x1b[{column}G\x1bH"))
        .collect();
    let tabs = format!("\x1b7\x1b[3g\x1b[?5W{stops}\x1b8");
    let leave_tabs = format!("{tabs}\x1b[?6l\x1b[?1049l");
    let tabs_off = format!("\x1b[?2026h\x1b[?1049h\x1b[<9999u{tabs}\x1b[?1049l\x1b[?2026l");
    // What it adds for the alternate screen, origin mode, and the rest, and where
    // the cursor is then: where the harness left it on the normal screen,
    // unless the harness turned on origin mode and is on that screen.
    let leave = "\x1b[?6l\x1b[?1049l";
    let last_row = "\x1b[?6l\x1b[999H";
    for (drawn, leaves, homes, resets, cursor) in [
        (title, "", "", "", (4, 6)),
        (&alternate, leave, "", "", (0, 0)),
        (region, "", "", "", (2, 6)),
        (emoji, "", "", "", (2, 6)),
        (&origin, "", last_row, "", (23, 0)),
        (&left_origin, "", last_row, "", (23, 0)),
        (&left_again, "", last_row, "", (23, 0)),
        (left_flags, flags_off, "", "", (2, 6)),
        (set_flags, flags_off, "", "", (2, 6)),
        (no_flags, "", "", "", (2, 6)),
        (unset_flags, "", "", "", (2, 6)),
        (flags_under, flags_off, "", "", (2, 6)),
        (
            colors,
            "",
            "",
            "\x1b]104\x1b\\\x1b]110\x1b\\\x1b]112\x1b\\",
            (2, 6),
        ),
        (asked, "", "", "", (2, 6)),
        (half_a_color, "", "", "\x1b]111\x1b\\", (2, 6)),
        (reset, "", "", "\x1b]111\x1b\\", (2, 6)),
        (scroll, "", "", scroll_back, (2, 6)),
        (scroll_restored, "", "", scroll_saved, (2, 6)),
        (scroll_again, "", "", scroll_back, (2, 6)),
        (scroll_dropped, "", "", "\x1b[?1007h", (2, 6)),
        (scroll_twice, "", "", "\x1b[?1007h", (2, 6)),
        (scroll_kept, "", "", "", (2, 6)),
        (scroll_lost, "", "", "\x1b[?1007h", (2, 6)),
        (scroll_reset, "", "", "", (2, 6)),
        (reset_restored, "", "", "\x1b[?1007h", (2, 6)),
        (reset_scroll, "", "", "\x1b[?1007h", (2, 6)),
        (set_tab, "", "", &tabs, (2, 6)),
        (cleared_tabs, "", "", &tabs, (2, 6)),
        (current_tab, "", "", &tabs, (2, 6)),
        (default_tabs, "", "", &tabs, (2, 6)),
        (tab_reset, "", "", "", (2, 6)),
        (&alternate_tab, &leave_tabs, "", &tabs, (0, 0)),
        (&left_tab, &tabs_off, "", &tabs, (2, 6)),
    ] {
        let back = format!(
            "\x1b\\\x1b[<9999u\x1b[>4m{leaves}\
             \x1b[?1;9;1000;1002;1003;1004;1005;1006;1015;1016;1047;2004;2031l\x1b>\x1b[?25h\
             \x1b[<9999u\x1b[>4m\x1b7\x1b[?6l\x1b[?69l\x1b[r\x1b8{homes}{resets}\
             \x1b[m\x1b(B\x1b)B\x0f\x1b[?5l\x1b[4l\x1b[?7h\x1b[0 q"
        );
        // `vt100` can panic on the emoji, which moves the cursor only until
        // the next sequence puts it somewhere.
        let modeled = format!("{drawn}{back}").replace('\u{fe0f}', "");
        let mut model = vt100::Parser::default();
        model.process(modeled.as_bytes());
        assert_eq!(model.screen().cursor_position(), cursor, "{drawn:?}");
        // `vt100` has no tab stops to set.
        let tabbed = |shown: &str| {
            let mut model = avt::Terminal::new(80, 24).unwrap();
            model.feed(format!("{shown}\x1b[2J\x1b[H\ta\tb\tc\td\te\tf\tg\th\ti"));
            model.screen().text()
        };
        assert_eq!(tabbed(&modeled), tabbed(""), "{drawn:?}");
        for (in_terminal, saved, added) in [(true, "\x1b[?1007s", back.as_str()), (false, "", "")] {
            let (name, _record, listener) = scratch.run();
            let shown = FromRun::Stdout(drawn.as_bytes().to_vec());
            let run = thread::spawn(move || {
                let mut stream = listener.accept().unwrap().0;
                read_from_exec(&mut stream).unwrap();
                let end = FromRun::End(End::Failed(FAILED, "cut off".to_owned()));
                for message in [FromRun::Attached(true), shown, end] {
                    send_to_exec(&mut stream, &message).unwrap();
                }
                stream.shutdown(Shutdown::Both).unwrap();
            });
            let (mut controller, terminal) = open_terminal(size).unwrap();
            let mut command = scratch.command(&["attach", &name]);
            command.stdin(process::Stdio::null());
            if in_terminal {
                command.stdout(terminal.try_clone().unwrap());
            }
            let output = command.output().unwrap();
            assert_eq!(output.status.code(), Some(FAILED.into()), "{output:?}");
            run.join().unwrap();
            // With nothing left that holds the terminal, a read fails once
            // it has returned all that was written.
            drop((command, terminal));
            let mut written = output.stdout;
            let _ = controller.read_to_end(&mut written);
            let written = String::from_utf8(written).unwrap();
            assert_eq!(written, format!("{saved}{drawn}{added}"));
        }
    }
}

#[test]
fn ap_attach_takes_one_run_and_gui_at_most_once() {
    let scratch = Scratch::new("usage");
    for args in [
        &["attach"][..],
        &["attach", "a", "b"],
        &["attach", "-x"],
        &["attach", "--gui"],
        &["attach", "--gui", "a", "--gui"],
    ] {
        let output = scratch.ap(args, b"");
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("ap attach [--gui] run"),
            "{output:?}"
        );
    }
}

/// `--gui` on a session with no Wayland socket fails before `ap attach`
/// connects, so the run hears nothing of it. The real run's checks are in
/// `t1`.
#[cfg(target_os = "linux")]
#[test]
fn ap_attach_gui_needs_a_wayland_socket_before_it_connects() {
    let scratch = Scratch::new("no-socket");
    let (name, _record, listener) = scratch.run();
    let runtime = scratch.home.join("session");
    fs::create_dir_all(&runtime).unwrap();
    let needs = "ap: `ap attach --gui` needs a Wayland socket, and this session has none\n";
    for args in [["attach", "--gui", &name], ["attach", &name, "--gui"]] {
        // No variable names a socket, or they name one that is missing.
        for session in [
            &[][..],
            &[
                ("XDG_RUNTIME_DIR", &runtime),
                ("WAYLAND_DISPLAY", &runtime.join("wayland-0")),
            ],
        ] {
            let output = scratch
                .command(&args)
                .envs(session.iter().copied())
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(FAILED.into()), "{output:?}");
            assert_eq!(String::from_utf8_lossy(&output.stderr), needs);
        }
    }
    listener.set_nonblocking(true).unwrap();
    let error = listener.accept().unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
}

// spec(ap attach): If its window can't open, `ap attach` says why, and stays attached.
#[cfg(target_os = "linux")]
#[test]
fn an_attach_whose_window_can_t_open_says_why_and_stays_attached() {
    let scratch = Scratch::new("no-window");
    let (name, record, listener) = scratch.run();
    // The session's runtime directory holds a socket where its display
    // should be, which closes each connection before it says anything. A
    // socket's address holds about 104 bytes, fewer than a deep checkout's
    // target directory needs, so the directory has a short link.
    let runtime = scratch.home.join("session");
    fs::create_dir_all(&runtime).unwrap();
    let short = PathBuf::from(format!("/tmp/ap-attach-{}", process::id()));
    let _ = fs::remove_file(&short);
    std::os::unix::fs::symlink(&runtime, &short).unwrap();
    let display = UnixListener::bind(short.join("wayland-0")).unwrap();
    thread::spawn(move || {
        for connection in display.incoming() {
            drop(connection);
        }
    });
    let run = thread::spawn(move || {
        let stream = listener.accept().unwrap().0;
        let asked = read_from_exec(&mut &stream).unwrap();
        let (screen, _sharing) = ap::window::Screen::new().unwrap();
        send_attached(&stream, false, Some(screen.into())).unwrap();
        send_to_exec(&mut &stream, &FromRun::Stdout(b"out".to_vec())).unwrap();
        store::record_exit(&record, 7).unwrap();
        drop(record);
        stream.shutdown(Shutdown::Write).unwrap();
        asked
    });

    let output = scratch
        .command(&["attach", "--gui", &name])
        .env("XDG_RUNTIME_DIR", &short)
        .env("WAYLAND_DISPLAY", "wayland-0")
        .output()
        .unwrap();
    fs::remove_file(&short).unwrap();
    // Checked before the fake run is joined, which waits for a connection
    // that an `ap attach` that failed at once never makes.
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("ap: can't open the window: "),
        "{output:?}"
    );
    assert_eq!(output.stdout, b"out", "{output:?}");
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert_eq!(run.join().unwrap(), Some(FromExec::Attach(true)));
}
