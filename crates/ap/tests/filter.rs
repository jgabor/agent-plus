//! What guest output may and may not reach the user's terminal.

use ap::filter::Filter;

fn filtered(input: &[u8]) -> Vec<u8> {
    Filter::default().push(input)
}

/// The result must not depend on where the guest's frames happen to split.
#[track_caller]
fn assert_filters(input: &[u8], expected: &[u8]) {
    assert_eq!(filtered(input), expected, "whole: {input:?}");
    let mut filter = Filter::default();
    let mut bytes = Vec::new();
    for byte in input {
        bytes.extend(filter.push(&[*byte]));
    }
    assert_eq!(bytes, expected, "byte by byte: {input:?}");
    for split in 1..input.len() {
        let mut filter = Filter::default();
        let mut bytes = filter.push(&input[..split]);
        bytes.extend(filter.push(&input[split..]));
        assert_eq!(bytes, expected, "split at {split}: {input:?}");
    }
}

#[track_caller]
fn assert_passes(input: &[u8]) {
    assert_filters(input, input);
}

/// Every way to put four of these together, with repeats.
fn mixes<const N: usize>(pieces: [&[u8]; N]) -> Vec<Vec<u8>> {
    let mut inputs = vec![Vec::new()];
    for _ in 0..4 {
        inputs = inputs
            .iter()
            .flat_map(|input| pieces.map(|piece| [input, piece].concat()))
            .collect();
    }
    inputs
}

/// The bodies of the sequences in `input` that the filter must remove, as
/// `kitty/parser.c` of kitty 0.26.5 and 0.32.2 reads them. It drops each byte
/// that isn't UTF-8, and a DCS skips each character outside printable ASCII.
/// kitty only logs a title report, but this counts it. This also reads the
/// body of a PM, which kitty ignores. It counts `ESC % @`, which switches
/// kitty to Latin-1, but reads what follows as UTF-8. It ends an APC at BEL, as
/// kitty 0.32.2 does. kitty 0.26.5 reads on, but then rejects the command. It
/// counts a graphics command with a key that names something on the host, even
/// if kitty would reject the command for another key.
fn kitty_obeys(input: &[u8]) -> Vec<String> {
    #[derive(Clone, Copy, PartialEq)]
    enum State {
        Ground,
        Escape,
        Intermediate,
        Coding,
        Csi,
        Osc,
        Dcs,
        Apc,
    }
    let mut obeyed = Vec::new();
    let mut state = State::Ground;
    let mut body = String::new();
    for character in input.utf8_chunks().flat_map(|chunk| chunk.valid().chars()) {
        if state == State::Dcs
            && body.ends_with('\x1b')
            && matches!(character, '\x1b' | ' '..='[' | ']'..='~')
        {
            state = State::Escape;
        }
        let ended = match state {
            State::Osc | State::Apc => {
                matches!(character, '\x07' | '\u{9c}')
                    || (character == '\\' && body.ends_with('\x1b'))
            }
            State::Dcs => character == '\u{9c}' || (character == '\\' && body.ends_with('\x1b')),
            State::Csi => matches!(character, '@'..='~'),
            _ => false,
        };
        if ended {
            let code: String = body
                .chars()
                .take(5)
                .take_while(char::is_ascii_digit)
                .collect();
            let forbidden = match state {
                State::Osc => matches!(&code[..], "52" | "5522"),
                State::Csi => character == 't' && matches!(&body[..], "20" | "21"),
                State::Dcs => body.starts_with('@') || body.starts_with("$q"),
                State::Apc => names_a_host_object(&body),
                _ => false,
            };
            if forbidden {
                obeyed.push(body.clone());
            }
            state = State::Ground;
            continue;
        }
        match (state, character) {
            (State::Ground | State::Escape, _) => {
                body.clear();
                state = match (state, character) {
                    (State::Ground, '\x1b') => State::Escape,
                    (State::Ground, '\u{9b}') | (State::Escape, '[') => State::Csi,
                    (State::Ground, '\u{9d}') | (State::Escape, ']') => State::Osc,
                    (State::Ground, '\u{90}') | (State::Escape, 'P') => State::Dcs,
                    (State::Ground, '\u{9f}') | (State::Escape, '_') => State::Apc,
                    (State::Escape, '%') => State::Coding,
                    (State::Escape, ' ' | '#' | '('..='+' | '-'..='/') => State::Intermediate,
                    _ => State::Ground,
                };
            }
            (State::Coding, '@') => {
                obeyed.push("%@".to_string());
                state = State::Ground;
            }
            (State::Intermediate | State::Coding, _) => state = State::Ground,
            (State::Csi, '\x07'..='\x0f' | '\u{84}' | '\u{85}' | '\u{88}' | '\u{8d}') => {}
            (State::Csi, ' '..='?') => body.push(character),
            (State::Csi, _) => state = State::Ground,
            (State::Dcs, '\x1b' | ' '..='~') => body.push(character),
            (State::Dcs, _) | (_, '\0' | '\x7f') => {}
            (State::Osc | State::Apc, _) => body.push(character),
        }
    }
    obeyed
}

/// Whether an APC is a graphics command that names a file or shared memory.
/// kitty 0.26.5 keeps only the low byte of a value's character, so U+0173 is an
/// `s` there. Ghostty reads a longer value as a number, so 115 is one too.
fn names_a_host_object(body: &str) -> bool {
    let Some(command) = body.strip_prefix('G') else {
        return false;
    };
    let control = command.split(';').next().unwrap_or_default();
    control.split(',').any(|pair| {
        let value = pair.strip_prefix("t=").unwrap_or_default();
        let codes = [value.chars().next().map(u32::from), value.parse().ok()];
        codes
            .iter()
            .flatten()
            .any(|code| matches!(code & 0xff, 0x66 | 0x73 | 0x74))
    })
}

/// A terminal that reads some sequences a byte at a time, so that one byte of a
/// character can be an 8-bit control there.
#[derive(Clone, Copy, Debug, PartialEq)]
enum ByteReader {
    /// `vtparse/src/transitions.rs` of its main branch in December 2026.
    WezTerm,
    /// `src/terminal/parse_table.zig` of Ghostty 1.2.3.
    Ghostty,
    /// The same file of its main branch in December 2026, where such a byte is
    /// part of a DCS's body.
    GhosttyMain,
}

const BYTE_READERS: [ByteReader; 3] = [
    ByteReader::WezTerm,
    ByteReader::Ghostty,
    ByteReader::GhosttyMain,
];

impl ByteReader {
    /// Each CSI, OSC, DCS, and APC in `input`, as its 8-bit introducer and its
    /// body. A CSI has its final byte only if it is whole. An OSC has U+FFFD for
    /// what is past ASCII, and the others drop it. Ghostty reads an SOS or a PM
    /// as an APC. This counts them as one for WezTerm too, which skips them, and
    /// skips an APC that starts with 0x9F.
    fn reads(self, input: &[u8]) -> Vec<(u8, String)> {
        #[derive(Clone, Copy, PartialEq)]
        enum State {
            Ground,
            Escape,
            Intermediate,
            Sequence(u8),
        }
        const CSI: State = State::Sequence(0x9b);
        const OSC: State = State::Sequence(0x9d);
        const DCS: State = State::Sequence(0x90);
        const APC: State = State::Sequence(0x9f);
        let ghostty = self != ByteReader::WezTerm;
        let mut read = Vec::new();
        let mut state = State::Ground;
        let mut body = String::new();
        let mut rest = input;
        while let Some(&first) = rest.first() {
            // WezTerm reads whole characters in text and in an OSC, and takes
            // U+0080 to U+009F for the 8-bit controls there.
            let start = rest[..rest.len().min(4)].utf8_chunks().next();
            let character = (start.and_then(|chunk| chunk.valid().chars().next()))
                .filter(|_| !ghostty && matches!(state, State::Ground | OSC));
            let byte = character.map_or(first, |c| u8::try_from(c).unwrap_or(u8::MAX));
            rest = &rest[character.map_or(1, char::len_utf8)..];

            let in_body = state == DCS && body.bytes().any(|byte| matches!(byte, b'@'..=b'~'));
            let next = match (state, byte) {
                (_, 0x1b) => Some(State::Escape),
                (_, 0x18 | 0x1a) | (OSC, 0x07) => Some(State::Ground),
                (State::Ground, _) if ghostty => None,
                (OSC, 0x80..) if ghostty => None,
                (_, 0x80..) if in_body && self == ByteReader::GhosttyMain => None,
                (State::Escape, b'[') | (_, 0x9b) => Some(CSI),
                (State::Escape, b']') | (_, 0x9d) => Some(OSC),
                (State::Escape, b'P') | (_, 0x90) => Some(DCS),
                (State::Escape, b'X' | b'^' | b'_') | (_, 0x98 | 0x9e | 0x9f) => Some(APC),
                (State::Escape | State::Intermediate, b' '..=b'/') => Some(State::Intermediate),
                (State::Escape | State::Intermediate, b'0'..=b'~')
                | (CSI, b'@'..=b'~')
                | (_, 0x80..=0x9f) => Some(State::Ground),
                _ => None,
            };
            if matches!(byte, b' '..=0x7f) || (byte < b' ' && state == APC && next.is_none()) {
                body.push(char::from(byte));
            } else if state == OSC && next.is_none() && !byte.is_ascii() {
                body.push(char::REPLACEMENT_CHARACTER);
            }
            if let Some(next) = next {
                if let State::Sequence(introducer) = state {
                    read.push((introducer, std::mem::take(&mut body)));
                }
                body.clear();
                state = next;
            }
        }
        read
    }
}

/// Whether Ghostty opens a file or shared memory as it reads `input`.
fn ghostty_opens_something(input: &[u8]) -> bool {
    (ByteReader::GhosttyMain.reads(input).iter())
        .any(|(introducer, body)| *introducer == 0x9f && names_a_host_object(body))
}

/// How often the Linux console sets or resets its palette as it reads `input`,
/// as `do_con_trol` in `drivers/tty/vt/vt.c` of Linux 5.4 and 6.12 does. The
/// console acts on a control character without leaving the sequence, so BEL
/// ends an OSC only after its first digit.
fn console_palette_changes(input: &[u8]) -> usize {
    #[derive(Clone, Copy)]
    enum State {
        Ground,
        Escape,
        Nonstandard,
        Palette(usize),
        Osc,
    }
    let mut changes = 0;
    let mut state = State::Ground;
    for &byte in input {
        state = match (state, byte) {
            (_, 0x18 | 0x1a | 0x9b) | (State::Osc, 0x07) => State::Ground,
            (_, 0x1b) => State::Escape,
            (_, ..=0x1f | 0x7f) => state,
            (State::Escape, b']') => State::Nonstandard,
            (State::Nonstandard, b'P') => State::Palette(0),
            (State::Nonstandard, b'R') => {
                changes += 1;
                State::Ground
            }
            (State::Nonstandard, b'0'..=b'9') | (State::Osc, _) => State::Osc,
            (State::Palette(6), _) if byte.is_ascii_hexdigit() => {
                changes += 1;
                State::Ground
            }
            (State::Palette(digits), _) if byte.is_ascii_hexdigit() => State::Palette(digits + 1),
            _ => State::Ground,
        };
    }
    changes
}

#[test]
fn plain_output_and_utf8_pass_unchanged() {
    assert_passes(b"hello\r\n\tworld\x07\n");
    assert_passes("ŝ€𝄞 é".as_bytes());
}

#[test]
fn utf8_whose_continuation_bytes_look_like_controls_passes() {
    // U+015D ends in 0x9D, and U+0150 in 0x90, the 8-bit OSC and DCS.
    assert_passes("ŝ52;c;aGk=\x07".as_bytes());
    assert_passes("Ő$q".as_bytes());
}

#[test]
fn clipboard_sequences_are_removed() {
    assert_filters(b"a\x1b]52;c;aGk=\x07b", b"ab");
    assert_filters(b"a\x1b]52;c;aGk=\x1b\\b", b"ab");
    assert_filters(b"a\x1b]52;c;?\x07b", b"ab");
    assert_filters(b"a\x1b]052;c;aGk=\x07b", b"ab");
}

#[test]
fn clipboard_sequences_in_c1_form_are_removed() {
    assert_filters(b"a\x9d52;c;aGk=\x07b", b"ab");
    assert_filters(b"a\xc2\x9d52;c;aGk=\xc2\x9cb", b"ab");
    assert_filters(b"a\x1b]52;c;aGk=\x9cb", b"ab");
}

#[test]
fn a_cancelled_clipboard_sequence_ends_where_the_terminal_ends_it() {
    assert_filters(b"a\x1b]52;c;aGk=\x18b", b"ab");
    assert_filters(b"a\x1b]52;c;aGk=\x1ab", b"ab");
    assert_filters(b"a\x1b]52;c;aGk=\x1b[1mb", b"a\x1b[1mb");
}

#[test]
fn a_clipboard_sequence_of_any_length_is_removed() {
    let mut input = b"a\x1b]52;c;".to_vec();
    input.resize(1 << 20, b'A');
    input.extend(b"\x07b");
    assert_eq!(filtered(&input), b"ab");
}

#[test]
fn a_control_inside_a_sequence_does_not_hide_it() {
    assert_filters(b"\x1b]5\n2;c;aGk=\x07b", b"b");
    assert_filters(b"\x1b]\n52;c;aGk=\x07b", b"b");
    assert_filters(b"\x1b\n[21t", b"");
    assert_filters(b"\x1b[2\n1t", b"");
    assert_filters(b"\x1bP\n$qm\x1b\\b", b"b");
}

#[test]
fn an_osc_code_that_a_control_interrupts_is_removed() {
    // xterm skips the control and reads 521. kitty and st stop at it, and
    // read the clipboard's 52.
    assert_filters(b"a\x1b]52\n1;c;aGk=\x07b", b"ab");
    assert_filters(b"a\x1b]5522\x001;type=read\x07b", b"ab");
    // st skips the newline before the digits, so it reads 52 here too.
    assert_filters(b"a\x1b]\n52\x7f1;c;aGk=\x07b", b"ab");
}

#[test]
fn an_osc_code_that_atoi_reads_as_the_clipboards_is_removed() {
    // st reads the code with atoi, which skips whitespace, then takes a sign.
    assert_filters(b"a\x1b] 52;c;aGk=\x07b", b"ab");
    assert_filters(b"a\x1b]+52;c;aGk=\x07b", b"ab");
    assert_filters(b"a\x1b] \n +52;c;aGk=\x07b", b"ab");
    // glibc's atoi wraps at 32 bits: 2^32 + 52, and 52 - 2^32.
    assert_filters(b"a\x1b]4294967348;c;aGk=\x07b", b"ab");
    assert_filters(b"a\x1b]-4294967244;c;aGk=\x07b", b"ab");
    // Contour 0.8.0 and older wrap at 16 bits: 2^16 + 52.
    assert_filters(b"a\x1b]65588;c;aGk=\x07b", b"ab");
}

#[test]
fn an_osc_code_that_atoi_reads_as_another_passes() {
    assert_passes(b"\x1b] 0;a title\x07");
    assert_passes(b"\x1b]-52;c;aGk=\x07");
    assert_passes(b"\x1b]4294967349;c;aGk=\x07");
    // Nothing but a digit may follow the sign, so atoi reads 0.
    assert_passes(b"\x1b]+ 52;c;aGk=\x07");
    assert_passes(b"\x1b]++52;c;aGk=\x07");
}

#[test]
fn title_reports_are_removed() {
    assert_filters(b"a\x1b[21tb", b"ab");
    assert_filters(b"a\x1b[20tb", b"ab");
    assert_filters(b"a\x1b[021;0tb", b"ab");
    assert_filters(b"a\x9b21tb", b"ab");
    assert_filters(b"a\xc2\x9b21tb", b"ab");
}

// spec(Run): A title report (`CSI 20 t` or `CSI 21 t`) is removed too if two or more bytes from 0x20 to 0x2F come before its `t`, because Contour reads it as one without them.
#[test]
fn a_title_report_that_only_contour_reads_is_removed() {
    for report in ["21!!t", "20!!t", "21  t", "21 !t", "021;0$$$t", "21!\n!t"] {
        for start in [&b"\x1b["[..], b"\x9b", b"\xc2\x9b"] {
            assert_filters(&[b"a", start, report.as_bytes(), b"b"].concat(), b"ab");
        }
    }
    // The first sets the volume of the bell, and Contour knows no such second.
    assert_passes(b"\x1b[20 t\x1b[21!t");
    // A query for the size of the text, and one that reverses a rectangle.
    assert_passes(b"\x1b[18!!t\x1b[1;1;20;21;7$t");
}

#[test]
fn setting_a_status_request_echo_is_removed() {
    assert_filters(b"a\x1bP$qm\x1b\\b", b"ab");
    assert_filters(b"a\x901$q\"p\x9cb", b"ab");
}

// spec(Run): Queries that only report your terminal's own state, such as cursor position and colors, pass through, because full-screen interfaces wait for the answers.
#[test]
fn queries_for_the_terminals_own_state_pass() {
    assert_passes(b"\x1b[6n");
    assert_passes(b"\x1b[c");
    assert_passes(b"\x1b[>c");
    assert_passes(b"\x1b[?6n");
    assert_passes(b"\x1b[18t");
    assert_passes(b"\x1b[14t");
    assert_passes(b"\x1b]11;?\x07");
    assert_passes(b"\x1b]10;?\x1b\\");
    assert_passes(b"\x1b]4;1;?\x07");
    assert_passes(b"\x1b]50;?\x07");
    assert_passes(b"\x1b]50;?\x1b\\");
    assert_passes(b"\x1b]701;?\x07");
    assert_passes(b"\x1b]701;?\x1b\\");
    assert_filters(b"\xc2\x9d701;?\x07", b"\x1b]701;?\x07");
}

#[test]
fn other_sequences_pass() {
    assert_passes(b"\x1b[1;31mred\x1b[0m");
    assert_passes(b"\x1b]0;a title\x07");
    assert_passes(b"\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\");
    assert_passes(b"\x1b]520;x\x07");
    assert_passes(b"\x1bP1;2qx\x1b\\");
    assert_passes(b"\x1bc");
    assert_passes(b"\x1b(B");
}

#[test]
fn a_removed_sequence_inside_a_passed_string_is_still_removed() {
    assert_filters(b"\x1b]0;a\x1b]52;c;aGk=\x07b", b"\x1b]0;a\x1b\\b");
}

#[test]
fn removing_a_sequence_closes_a_string_it_would_have_ended() {
    assert_filters(b"\x1b]0;a\x1b[21tb", b"\x1b]0;a\x1b\\b");
    assert_filters(b"\x1b]0;a\x1b[1m\x1b[21tb", b"\x1b]0;a\x1b[1m\x1b\\b");
    // BEL doesn't end an OSC on every terminal, so it never counts as an end.
    assert_filters(b"\x1b]0;a\x07\x1b[21tb", b"\x1b]0;a\x07\x1b\\b");
    assert_filters(b"\x1b]0;a\x1b_b\x1b\\c", b"\x1b]0;a\x1b\\c");
    assert_filters(b"\x1b]0;a\x98b\x9cc", b"\x1b]0;a\x1b\\c");
}

#[test]
fn a_sequence_cut_short_closes_a_string_it_would_have_ended() {
    for start in [
        &b"\x1b"[..],
        b"\x1b(",
        b"\x1b%",
        b"\x1b[1",
        b"\x1bP1",
        b"\x1bPq#0\x1b",
        b"\x1b_Ga=T;AAAA\x1b",
        b"\x1b]701;?\x1b",
        b"\x1b]60\x1b",
    ] {
        for (rest, written) in [
            ("éb", "éb"),
            ("\u{fffd}b", "\u{fffd}b"),
            ("\u{85}b", "\x1bEb"),
            ("\u{9b}1mb", "\x1b[1mb"),
        ] {
            let input = [b"\x1b]0;a", start, rest.as_bytes()].concat();
            assert_filters(&input, &[b"\x1b]0;a\x1b\\", written.as_bytes()].concat());
        }
    }
}

#[test]
fn a_string_already_ended_is_not_closed_again() {
    assert_filters(b"\x1b]0;a\x1b\\\x1b[21tb", b"\x1b]0;a\x1b\\b");
    assert_filters(b"\x1b]0;a\x18\x1b[21tb", b"\x1b]0;a\x18b");
}

#[test]
fn a_clipboard_code_padded_with_zeros_is_removed() {
    // Some terminals read a fixed number of digits, and take the rest as data.
    assert_filters(b"a\x1b]000520c;?\x07b", b"ab");
    assert_filters(b"a\x1b]050;?\x07b", b"ab");
}

#[test]
fn kittys_clipboard_protocol_is_removed() {
    assert_filters(b"a\x1b]5522;type=read\x07b", b"ab");
}

#[test]
fn minttys_copy_of_the_title_to_the_clipboard_is_removed() {
    // mintty ignores what follows the `;`.
    for copy in ["7721;", "7721;a"] {
        for (start, end) in [("\x1b]", "\x07"), ("\x1b]", "\x1b\\"), ("\u{9d}", "\u{9c}")] {
            assert_filters(format!("a{start}{copy}{end}b").as_bytes(), b"ab");
        }
    }
    assert_filters(b"a\x1b]7721\x07b", b"ab");
    assert_passes(b"\x1b]772;a\x07\x1b]7720;a\x07\x1b]7722;a\x07\x1b]77210;a\x07");
}

// spec(Run): Commands for kitty (DCS sequences whose final byte is `@`) are removed too, because kitty's remote control can run programs on your machine.
#[test]
fn kittys_commands_are_removed() {
    let launch = br#"@kitty-cmd{"cmd":"launch","version":[0,26,0],"payload":{"args":["true"],"type":"background"}}"#;
    // kitty ends a DCS at BEL too, and kitty 0.26 read the 8-bit DCS and ST
    // in UTF-8.
    for (start, end) in [
        (&b"\x1bP"[..], &b"\x1b\\"[..]),
        (b"\x1bP", b"\x07"),
        (b"\x90", b"\x9c"),
        (b"\xc2\x90", b"\xc2\x9c"),
    ] {
        assert_filters(&[b"a", start, &launch[..], end, b"b"].concat(), b"ab");
    }
    // kitty 0.26 skipped NUL, DEL, and other controls in a DCS.
    assert_filters(b"a\x1bP\0\n\x7f@kitty-echo|MTIz\x1b\\b", b"ab");
    // It ends at BEL before its final byte too.
    assert_filters(b"a\x1bP1\x07q#0", b"aq#0");
    // kitty doesn't read this one, but a DCS whose final byte is `@` goes,
    // whatever comes before that byte.
    assert_filters(b"a\x1bP1$@kitty-print|aGk=\x1b\\b", b"ab");
}

// spec(Run): The sequences that set or reset the Linux console's palette (OSC P with up to seven hexadecimal digits after it, and OSC R) are removed, with any control characters inside them, because they could hide the question about a URL, and what follows them still passes.
#[test]
fn the_linux_consoles_palette_sequences_are_removed() {
    assert_filters(b"a\x1b]P0000000b", b"ab");
    assert_filters(b"a\x1b]PFfFaA09b", b"ab");
    assert_filters(b"a\x1b]Rb", b"ab");
    assert_filters(b"a\x9dP0000000b", b"ab");
    assert_filters(b"a\xc2\x9dRb", b"ab");
    assert_filters(
        b"\x1b]P0000000\x1b]P7000000\x1b]PF000000\x1b[1mb",
        b"\x1b[1mb",
    );
    // The digits end at seven, or at the first character that isn't one.
    assert_filters(b"\x1b]P00000001", b"1");
    assert_filters("\x1b]P00é".as_bytes(), "é".as_bytes());
    assert_filters(b"\x1b]P00g0", b"g0");
    assert_filters(b"\x1b]P00\x1b[1mb", b"\x1b[1mb");
    assert_filters(b"\x1b]P00\x18b", b"\x18b");
    // The console acts on a control character, and goes on with the sequence.
    assert_filters(b"a\x1b\n]\n\x7fP00\x07000\n00b", b"ab");
    assert_filters(b"a\x1b]\nRb", b"ab");
    assert_filters(b"\x1b]0;a\x1b]Rb", b"\x1b]0;a\x1b\\b");
    assert_filters(b"\x1b]0;a\x1b]P0000000b", b"\x1b]0;a\x1b\\b");
}

// spec(Run): An OSC with nothing but control characters before its BEL is removed too, because that console reads on past the BEL.
#[test]
fn an_empty_osc_is_removed() {
    assert_filters(b"a\x1b]\x07P0000000b", b"aP0000000b");
    assert_filters(b"a\x1b]\n\x07Rb", b"aRb");
}

#[test]
fn the_linux_console_keeps_its_palette_in_any_mix_of_these() {
    let pieces = [
        &b"\x1b"[..],
        b"]",
        b"\x1b]",
        b"P",
        b"R",
        b"P0000000",
        b"P000",
        b"0000",
        b"0;a",
        b" ",
        b"\n",
        b"\x07",
        b"\x18",
        b"\x7f",
        b"\xff",
        b"\x9d",
        "é".as_bytes(),
        "\u{9d}".as_bytes(),
        b"\x1b\\",
        b"[2",
        b"1t",
    ];
    assert_eq!(console_palette_changes(b"\x1b]\x07P0000000\x1b]R"), 2);
    for input in mixes(pieces) {
        let output = filtered(&input);
        assert_eq!(
            console_palette_changes(&output),
            0,
            "{input:?} gave {output:?}"
        );
    }
}

#[test]
fn iterm2s_clipboard_sequences_are_removed() {
    assert_filters(b"a\x1b]1337;Copy=:aGk=\x07b", b"ab");
    assert_filters(b"a\x1b]1337;Copy=:aGk=\x1b\\b", b"ab");
    assert_filters(b"a\x9d1337;Copy=:aGk=\x9cb", b"ab");
    assert_filters(b"a\xc2\x9d1337;Copy=:aGk=\xc2\x9cb", b"ab");
    assert_filters(b"a\x1b]01337;Copy=:aGk=\x07b", b"ab");
    assert_filters(b"a\x1b]1337;CopyToClipboard=\x07b", b"ab");
    assert_filters(b"a\x1b]1337;EndCopy\x07b", b"ab");
    assert_filters(b"a\x1b]1337;EndCopy\x1b\\b", b"ab");
}

#[test]
fn a_control_inside_iterm2s_key_does_not_hide_it() {
    assert_filters(b"a\x1b]13\n37;Co\npy=:aGk=\x07b", b"ab");
    assert_filters(b"a\x1b]1337;Co\npy=:aGk=\x07b", b"ab");
}

#[test]
fn other_iterm2_sequences_pass() {
    assert_passes(b"\x1b]1337;SetMark\x07");
    assert_passes(b"\x1b]1337;CurrentDir=/tmp\x1b\\");
    assert_passes(b"\x1b]1337;File=type=Copy=;inline=1:aGk=\x07");
    assert_passes(b"\x1b]1337;Filename=a\x07");
    assert_passes(b"\x1b]1337\x07");
    assert_passes(b"\x1b]1337;copy=:aGk=\x07");
    assert_passes(b"\x1b]1337;Cop\x07");
    assert_passes(b"\x1b]1337;\x07");
    assert_passes(b"\x1b]1338;Copy=:aGk=\x07");
}

#[test]
fn an_unfinished_iterm2_clipboard_sequence_is_not_written() {
    assert_eq!(filtered(b"\x1b]1337;Cop"), b"");
}

// spec(Run): An image for iTerm2 (`OSC 1337 ; File=`) is removed if `name=` comes before its data, because mlterm would write the image over its own configuration file of that name on your machine, and then delete that file.
#[test]
fn an_image_that_names_mlterms_configuration_is_removed() {
    // `bWFpbg==` is `main`, mlterm's main configuration file.
    for image in [
        ";File=name=bWFpbg==:aGk=",
        ";File=inline=1;name=bWFpbg==;width=1:aGk=",
        // mlterm needs no `;` after the code, and finds `name=` anywhere.
        "File=name=bWFpbg==:aGk=",
        ";File=filename=bWFpbg==:aGk=",
        ";Fi\nle=na\nme=bWFpbg==:aGk=",
        ";File=name=bWFpbg==",
    ] {
        for (start, end) in [("\x1b]", "\x07"), ("\x1b]", "\x1b\\"), ("\u{9d}", "\u{9c}")] {
            assert_filters(format!("a{start}1337{image}{end}b").as_bytes(), b"ab");
        }
    }
    // mlterm reads on past an 8-bit ST, so the name would still count.
    for (st, written) in [(&b"\x9c"[..], &b"\x9c"[..]), (b"\xc2\x9c", b"\x1b\\")] {
        let input = [b"\x1b]1337;File=inline=1", st, b";name=bWFpbg==:aGk=\x07"].concat();
        assert_filters(&input, &[written, b";name=bWFpbg==:aGk=\x07"].concat());
    }
    // 2^32 + 1337, which wraps at 32 bits.
    assert_filters(b"a\x1b]4294968633;File=name=bWFpbg==:aGk=\x07b", b"ab");
}

#[test]
fn an_image_for_iterm2_without_a_name_passes() {
    assert_passes(b"\x1b]1337;File=:aGk=\x07");
    assert_passes(b"\x1b]1337;File=inline=1;width=50%:aGk=\x1b\\");
    // Only what comes before the data can name a file.
    assert_passes(b"\x1b]1337;File=inline=1:name=\x07");
}

// spec(Run): Such an image is removed too if the `:` before its data isn't within the first 256 bytes of the sequence, because a name could still follow.
#[test]
fn an_image_for_iterm2_with_long_arguments_is_removed() {
    let image = |length: usize| {
        let start = "\x1b]1337;File=";
        let arguments = "a".repeat(length - start.len() - 1);
        format!("{start}{arguments}:aGk=\x07")
    };
    assert_passes(image(256).as_bytes());
    assert_filters(format!("a{}b", image(257)).as_bytes(), b"ab");
    assert_filters(b"a\x1b]1337;File=inline=1\x07b", b"ab");
}

#[test]
fn an_unfinished_sequence_is_never_written() {
    // Whatever is printed next, a shell prompt or the other stream, must not
    // complete what the guest started.
    for start in [
        &b"\x1b"[..],
        b"\x1b[",
        b"\x1b[2",
        b"\x1b]",
        b"\x1b]5",
        b"\x1b]P00",
        b"\x1bP",
        b"\x1bP$",
        b"\x1b%",
        b"\x1b%/",
        b"\x1b(",
        b"\x1bPq#0",
        b"\x1b]701;",
        b"\x1b]701;?",
        b"\x1b]701;?\x1b",
        b"\x9b2",
        b"\xc2",
        b"\xc3",
        b"\xe2\x82",
        b"\xf0\x9d\x84",
    ] {
        assert_eq!(filtered(start), b"", "{start:?}");
    }
}

#[test]
fn a_sequence_cut_short_by_another_is_not_written() {
    assert_filters(b"\x1b[2\x1b[1mb", b"\x1b[1mb");
    assert_filters(b"\x1b\x1b[1mb", b"\x1b[1mb");
    assert_filters(b"\x1b[2\x18b", b"\x18b");
}

#[test]
fn an_oversized_sequence_is_dropped_without_holding_it_all() {
    let mut input = b"\x1b[".to_vec();
    input.resize(1 << 20, b'1');
    input.extend(b"mb");
    assert_eq!(filtered(&input), b"b");
}

#[test]
fn controls_after_the_esc_do_not_lift_the_limit_on_a_sequence() {
    // What starts the sequence, what it takes any amount of, and what ends it.
    for (start, more, end) in [
        (&b"["[..], b'1', &b"m"[..]),
        (b"]", b'1', b"\x07"),
        (b"]1337;", b'\n', b"a=b\x07"),
        (b"P", b'1', b"q\x1b\\"),
        (b"%", b'\n', b"G"),
        (b" ", b'\n', b"F"),
        (b"(", b'\n', b"B"),
        (b"_G", b'1', b"\x1b\\"),
        (b"X", b'1', b"\x1b\\"),
        (b"^", b'1', b"\x1b\\"),
    ] {
        // The last byte of `start` is the first past the limit of 256. An
        // image has a limit of its own, which `more` reaches.
        let mut input = b"a\x1b".to_vec();
        input.resize(input.len() + 256 - start.len(), b'\n');
        input.extend(start);
        input.resize(input.len() + (1 << 20), more);
        input.extend(end);
        input.extend(b"\x1b[1mb");
        let removed = filtered(&input) == b"a\x1b[1mb";
        assert!(removed, "{}", start.escape_ascii());
    }
}

#[test]
fn a_bel_past_the_limit_still_ends_the_sequence() {
    for start in [&b"]1337;"[..], b"P"] {
        let controls = b"\n".repeat(256 - start.len());
        let input = [b"a\x1b", &controls[..], start, b"\x07b"].concat();
        assert_filters(&input, b"ab");
    }
}

#[test]
fn state_lives_in_the_filter_so_each_stream_gets_its_own() {
    let mut stdout = Filter::default();
    let mut stderr = Filter::default();
    assert_eq!(stdout.push(b"\x1b[2"), b"");
    assert_eq!(stderr.push(b"1t"), b"1t");
    assert_eq!(stdout.push(b"1t"), b"");
}

#[test]
fn the_streams_together_bring_nothing_past_the_filter() {
    // Both streams reach one terminal, which reads UTF-8 over them together.
    let mut stdout = Filter::default();
    let mut stderr = Filter::default();
    let mut terminal = stdout.push(b"a\xc3");
    terminal.extend(stderr.push(b"\xc2\x1b"));
    terminal.extend(stdout.push(b"\x9d52;c;aGk=\x07b"));
    assert_eq!(filtered(&terminal), terminal, "{terminal:?}");
}

#[test]
fn a_stream_cannot_make_the_others_query_a_locale() {
    let mut stdout = Filter::default();
    let mut stderr = Filter::default();
    let mut terminal = stdout.push(b"\x1b]701;?");
    terminal.extend(stderr.push(b".ISO-8859-1\x07"));
    terminal.extend(stdout.push(b"\x07"));
    assert_eq!(terminal, b".ISO-8859-1\x07\x1b]701;?\x07");
}

// spec(Run): A UTF-8 character that another byte cuts short becomes U+FFFD, the replacement character, which is what your terminal would show for it.
#[test]
fn a_character_cut_short_becomes_a_replacement_character() {
    assert_filters(b"\xc3a", "\u{fffd}a".as_bytes());
    assert_filters(b"\xe2\x82\x1b[1m", "\u{fffd}\x1b[1m".as_bytes());
    assert_filters(b"\xc2\xc3\xa9", "\u{fffd}\u{e9}".as_bytes());
}

// spec(Run): Any other byte that can't be part of a character where it stands becomes U+FFFD too, unless it is an 8-bit control (0x80 to 0x9F), because kitty 0.32 and older drop such a byte and join what is on each side of it.
#[test]
fn a_byte_that_isnt_utf8_becomes_a_replacement_character() {
    assert_filters(b"a\xffb\xa0c", "a\u{fffd}b\u{fffd}c".as_bytes());
    assert_filters(b"\x1b[1\xffm", "\u{fffd}m".as_bytes());
    // An overlong form, half of a surrogate pair, and a number past the last
    // character aren't UTF-8, whatever their first byte says.
    assert_filters(b"\xc0\xaf", "\u{fffd}\u{fffd}".as_bytes());
    assert_filters(b"\xed\xa0\xa0", "\u{fffd}".repeat(3).as_bytes());
    assert_filters(b"\xf4\xbf\xbf\xbf", "\u{fffd}".repeat(4).as_bytes());
    // The 8-bit OSC can't continue 0xE0, so it starts a sequence.
    assert_filters(b"\xe0\x9d52;c;aGk=\x07b", "\u{fffd}b".as_bytes());
}

// spec(Run): A UTF-8 character from U+0080 to U+009F that passes is written in its 7-bit form, such as `ESC [` for U+009B, because Tera Term reads U+009B as ESC and U+0085 as ENQ, which could hide a sequence that this filter would remove.
#[test]
fn an_8_bit_control_in_utf8_is_written_in_its_7_bit_form() {
    assert_filters("a\u{85}b".as_bytes(), b"a\x1bEb");
    // Tera Term would read these as DECUDK, an OSC 52, and an OSC 21.
    for hidden in ["P1;1|17/69640d\x1b\\b", "]52;c;aGk=\x07b", "]21;a=?\x1b\\b"] {
        let input = format!("a\u{9b}{hidden}");
        assert_filters(input.as_bytes(), format!("a\x1b[{hidden}").as_bytes());
    }
    for byte in 0x80..=0x9f {
        let final_byte = char::from(byte - 0x40);
        for before in ["a", "\x1b]0;a", "\x1b[1"] {
            for after in [
                "b",
                "1mb",
                "21tb",
                "0;b\x07c",
                "52;c;aGk=\x07b",
                "1q\x1b\\b",
            ] {
                let seven_bit = format!("{before}\x1b{final_byte}{after}");
                let eight_bit = format!("{before}{}{after}", char::from(byte));
                let expected = filtered(seven_bit.as_bytes());
                assert_filters(eight_bit.as_bytes(), &expected);
            }
        }
    }
}

// spec(Run): An ESC before a character past ASCII is removed, with any control characters between them, because kitty 0.32 and older can skip those characters and join the ESC to what follows them.
#[test]
fn an_escape_before_a_character_past_ascii_is_removed() {
    assert_filters("a\x1béb".as_bytes(), "aéb".as_bytes());
    assert_filters("a\x1b\néb".as_bytes(), "aéb".as_bytes());
    assert_filters("a\x1b]52;c;aGk=\x1béb".as_bytes(), "aéb".as_bytes());
}

/// A clipboard write for a terminal that reads Latin-1, where the second byte
/// of U+015D is the 8-bit OSC.
const HIDDEN: &[u8] = "ŝ52;c;aGk=\x07".as_bytes();

// spec(Run): Any `ESC %` sequence except `ESC % G`, which selects UTF-8, is removed, with any control characters inside it, because some of these sequences switch your terminal to an encoding in which part of a character starts a sequence.
#[test]
fn a_switch_out_of_utf8_is_removed() {
    for (switch, rest) in [
        (&b"\x1b%@"[..], &b""[..]),
        // kitty 0.32 and older drop the raw 0x85, and join what is around it.
        (b"\x1b%\x85@", b"\x85@"),
        (b"\x1b%\xff@", "\u{fffd}@".as_bytes()),
        ("\x1b%é@".as_bytes(), "é@".as_bytes()),
        (b"\x1b\n%\n@", b""),
        // The Linux console's old form of `ESC % G`.
        (b"\x1b%8", b""),
        // Coding systems that `ESC % @` can't undo.
        (b"\x1b%/B", b""),
        (b"\x1b%/G", b""),
        (b"\x1b%\x18@", b"\x18@"),
        (b"\x1b%\x1b%@", b""),
        (b"\x1b]52;c;aGk=\x1b%@", b""),
        (b"\x1b]0;a\x1b%@", b"\x1b]0;a\x1b\\"),
    ] {
        let expected = [rest, HIDDEN].concat();
        assert_filters(&[switch, HIDDEN].concat(), &expected);
        assert_eq!(kitty_obeys(&expected), [""; 0], "{expected:?}");
    }
    assert_eq!(kitty_obeys(b"\x1b%@"), ["%@"]);
    assert_eq!(kitty_obeys(b"\x1b%\x85@"), ["%@"]);
    assert_passes(b"\x1b%G");
}

// spec(Run): Any OSC 701 is removed too, except the query `701;?` that BEL or `ESC \` ends, because the locale it sets can switch your terminal to such an encoding.
#[test]
fn a_locale_that_could_leave_utf8_is_removed() {
    for (switch, rest) in [
        (&b"\x1b]701;en_US.ISO-8859-1\x07"[..], &b""[..]),
        (b"\x1b]701;en_US.ISO-8859-1\x1b\\", b""),
        (b"\x9d701;en_US.ISO-8859-1\x9c", b""),
        // No locale, which is the terminal's own default.
        (b"\x1b]701\x07", b""),
        (b"\x1b]701;\x07", b""),
        // mintty takes the encoding after the dot, whatever is before it.
        (b"\x1b]701;?.ISO-8859-1\x07", b""),
        (b"\x1b]701;??\x07", b""),
        (b"\x1b]701;?\n\x07", b""),
        ("\x1b]701;?é.ISO-8859-1\x07".as_bytes(), b""),
        // A terminal can add these to a query that has already passed.
        (
            "\x1b]701;?\x1bé.ISO-8859-1\x07".as_bytes(),
            "é.ISO-8859-1\x07".as_bytes(),
        ),
        (b"\x1b]701;?\x1b\x85.ISO-8859-1\x07", b"\x85.ISO-8859-1\x07"),
        (b"\x1b]701;?\x85.ISO-8859-1\x07", b"\x85.ISO-8859-1\x07"),
        // mintty ends a string at BEL and ESC, and not at an 8-bit ST.
        (b"\x1b]701;?\x9c.ISO-8859-1\x07", b"\x9c.ISO-8859-1\x07"),
        (
            b"\x1b]701;?\xc2\x9c.ISO-8859-1\x07",
            b"\x1b\\.ISO-8859-1\x07",
        ),
        (b"\x1b]701;?\x1b[1m", b"\x1b[1m"),
        (b"\x1b]701;?\x18", b"\x18"),
        // 2^32 + 701, which wraps at 32 bits.
        (b"\x1b]4294967997;C\x07", b""),
        (b"\x1b]701\n;C\x07", b""),
        (b"\x1b]0;a\x1b]701;C\x07", b"\x1b]0;a\x1b\\"),
    ] {
        assert_filters(&[switch, HIDDEN].concat(), &[rest, HIDDEN].concat());
    }
}

// spec(Run): Any OSC 50 is removed too, except the query `50;?` that BEL or `ESC \` ends, because the font it sets on xterm could make the question about a URL unreadable.
#[test]
fn a_font_that_could_hide_a_question_is_removed() {
    // The first entry of xterm's font menu is one pixel wide.
    assert_filters(b"a\x1b]50;#1\x07b", b"ab");
    assert_filters(b"a\x1b]50;#+1\x1b\\b", b"ab");
    // A font of arrows and other pointers, with no letters.
    assert_filters(b"a\x1b]50;cursor\x07b", b"ab");
    assert_filters(b"a\x9d50;cursor\x9cb", b"ab");
    assert_filters(b"a\xc2\x9d50;cursor\xc2\x9cb", b"ab");
    assert_filters(b"a\x1b]50\x07b", b"ab");
    assert_filters(b"a\x1b]50;\x07b", b"ab");
    assert_filters(b"a\x1b]50;?1\x07b", b"ab");
    assert_filters(b"a\x1b]50;;?\x07b", b"ab");
    assert_filters(b"a\x1b]50\n;?\x07b", b"ab");
    assert_filters(b"a\x1b]50;?\x9cb", b"a\x9cb");
    assert_filters(b"a\x1b]5\n0;cursor\x07b", b"ab");
    // iTerm2 reads OSC 50 as an alias for OSC 1337.
    assert_filters(b"a\x1b]50;Copy=:aGk=\x07b", b"ab");
    assert_passes(b"\x1b]5;cursor\x07");
    assert_passes(b"\x1b]501;cursor\x07");
}

// spec(Run): Any OSC 710 is removed too, except the query `710;?` that BEL or `ESC \` ends, because the font it sets on rxvt-unicode could make that question unreadable.
#[test]
fn a_font_that_could_hide_a_question_on_rxvt_unicode_is_removed() {
    // A font one pixel high.
    let tiny = "710;xft:DejaVu Sans Mono:pixelsize=1";
    for (start, end) in [("\x1b]", "\x07"), ("\x1b]", "\x1b\\"), ("\u{9d}", "\u{9c}")] {
        assert_filters(format!("a{start}{tiny}{end}b").as_bytes(), b"ab");
    }
    // 2^32 + 710, which wraps at 32 bits.
    assert_filters(b"a\x1b]4294968006;x:5x7\x07b", b"ab");
    assert_filters(b"a\x1b]710\x07b", b"ab");
    assert_filters(b"a\x1b]710;?1\x07b", b"ab");
    assert_filters(b"a\x1b]710;?\x9cb", b"a\x9cb");
    assert_passes(b"\x1b]710;?\x07");
    assert_passes(b"\x1b]710;?\x1b\\");
    // The fonts for bold and italic text, which the question isn't in.
    assert_passes(b"\x1b]711;x:5x7\x07\x1b]712;x:5x7\x07\x1b]713;x:5x7\x07");
}

// spec(Run): Any OSC 7770 or 7777 is removed too, except the queries `7770;?` and `7777;?` that BEL or `ESC \` ends, because the font size it sets on mintty could make that question unreadable.
#[test]
fn a_font_size_that_could_hide_a_question_on_mintty_is_removed() {
    for code in ["7770", "7777"] {
        // The smallest size, set or reached by shrinking the font.
        for size in [";1", ";-99"] {
            for (start, end) in [("\x1b]", "\x07"), ("\x1b]", "\x1b\\"), ("\u{9d}", "\u{9c}")] {
                assert_filters(format!("a{start}{code}{size}{end}b").as_bytes(), b"ab");
            }
        }
        // The default size, which can be one that the user zoomed away from, and
        // more after a query.
        for rest in ["", ";", ";?1"] {
            assert_filters(format!("a\x1b]{code}{rest}\x07b").as_bytes(), b"ab");
        }
        assert_filters(format!("a\x1b]{code};\x1b\\b").as_bytes(), b"a\x1b\\b");
        assert_passes(format!("\x1b]{code};?\x07").as_bytes());
        assert_passes(format!("\x1b]{code};?\x1b\\").as_bytes());
    }
    // Reports which characters the font has, and changes nothing.
    assert_passes(b"\x1b]7771;?;65\x07");
}

// spec(Run): Any OSC 60 is removed too, except the query that BEL or `ESC \` ends right after the `60`, because the font and size it sets on Contour could make that question unreadable.
#[test]
fn a_font_size_that_could_hide_a_question_on_contour_is_removed() {
    // Contour reads the size in hundredths of a point, and the fonts after it.
    for rest in [";1", ";100", ";100;monospace", ";;Symbols", ";", ";?", "?"] {
        for (start, end) in [("\x1b]", "\x07"), ("\u{9d}", "\u{9c}")] {
            assert_filters(format!("a{start}60{rest}{end}b").as_bytes(), b"ab");
        }
    }
    assert_filters(b"a\x1b]60;100\x1b\\b", b"ab");
    assert_filters(b"a\x1b]60\n;100\x07b", b"ab");
    assert_filters(b"a\x1b]60\n\x07b", b"ab");
    assert_filters(b"a\x1b]60\x9cb", b"a\x9cb");
    assert_filters(b"a\x1b]060\x1b\\b", b"a\x1b\\b");
    // 2^16 + 60, which wraps on Contour 0.8.0 and older, and 2^32 + 60.
    assert_filters(b"a\x1b]65596;100\x07b", b"ab");
    assert_filters(b"a\x1b]4294967356;100\x07b", b"ab");
    // The query, which xterm answers with the features it allows.
    assert_passes(b"\x1b]60\x07");
    assert_passes(b"\x1b]60\x1b\\");
    assert_passes(b"\x1b]6;100\x07\x1b]61;allowFontOps\x07\x1b]600;100\x07");
}

// spec(Run): An OSC that starts with a character past ASCII is removed too, because Contour can read that character as the OSC's number, such as 60.
#[test]
fn an_osc_whose_number_is_a_character_past_ascii_is_removed() {
    // A character for every first byte there is. Contour reads 0xC4 as 60, 0xCC
    // as 52, and 0xCE as 50.
    let two_bytes = ('\u{a0}'..='\u{7ff}').step_by(0x20);
    let more_bytes = ('\u{800}'..='\u{10ffff}').step_by(0x800);
    for character in two_bytes.chain(more_bytes) {
        for (start, end) in [
            ("\x1b]", "\x07"),
            ("\x1b]\n", "\x1b\\"),
            ("\u{9d}", "\u{9c}"),
        ] {
            let input = format!("a{start}{character};Symbols{end}b");
            assert_filters(input.as_bytes(), b"ab");
        }
    }
    assert_filters(b"a\x1b]\xc4;Symbols\x07b", b"ab");
    assert_passes("\x1b]0;\u{120}\x07".as_bytes());
}

// spec(Run): Any OSC 720 or 721 is removed too, because the scrolling it does on rxvt-unicode could move that question out of view.
#[test]
fn scrolling_that_could_hide_a_question_on_rxvt_unicode_is_removed() {
    // 720 scrolls up. 721 scrolls down, or up by a negative count.
    for scroll in ["720;50", "721;-50"] {
        for (start, end) in [("\x1b]", "\x07"), ("\x1b]", "\x1b\\"), ("\u{9d}", "\u{9c}")] {
            assert_filters(format!("a{start}{scroll}{end}b").as_bytes(), b"ab");
        }
    }
    // 2^32 + 720, which wraps at 32 bits.
    assert_filters(b"a\x1b]4294968016;50\x07b", b"ab");
    assert_passes(b"\x1b]72;50\x07\x1b]722;50\x07\x1b]7200;50\x07");
}

// spec(Run): Any OSC from 5379 to 5383 is removed too, because mlterm takes its own commands from them, such as one that scrolls that question out of view.
#[test]
fn mlterms_commands_are_removed() {
    for command in [
        "5379;search_prev a",
        "5379;fontsize=1",
        "5379;close_pty",
        // mlterm needs no `;` after the code.
        "5379close_pty",
        // A wrong challenge replies `#forbidden`, which looks typed.
        "5380;1;pwd",
        "5381;fontsize",
        // Older versions saved a setting with it.
        "5382;fontsize=1",
        "5383;1;fontsize=1",
    ] {
        for (start, end) in [("\x1b]", "\x07"), ("\x1b]", "\x1b\\"), ("\u{9d}", "\u{9c}")] {
            assert_filters(format!("a{start}{command}{end}b").as_bytes(), b"ab");
        }
    }
    // 2^32 + 5379, which wraps at 32 bits.
    assert_filters(b"a\x1b]4294972675;close_pty\x07b", b"ab");
    assert_passes(b"\x1b]5378;a\x07\x1b]5384;a\x07\x1b]537;a\x07\x1b]53790;a\x07");
}

// spec(Run): DECDMAC is removed too, because the macro it defines can hold any sequence in hexadecimal, such as one of those commands, for your terminal to read later.
#[test]
fn a_macro_that_could_hide_a_sequence_is_removed() {
    // `OSC 5379 ; close_pty`, in hexadecimal and with escapes.
    for macro_ in [
        "0;0;1!z1b5d353337393b636c6f73655f70747907",
        r"0;0;2!z\x1b]5379;close_pty\x07",
        "!z",
    ] {
        for (start, end) in [("\x1bP", "\x1b\\"), ("\u{90}", "\x1b\\")] {
            assert_filters(format!("a{start}{macro_}{end}b").as_bytes(), b"ab");
        }
    }
    // Other sequences that end with the same bytes, or start the same way.
    assert_passes(b"\x1b[0*z\x1b[!p\x1bP0;1z\x1b\\\x1bP1!x\x1b\\");
}

// spec(Run): Any DCS whose final byte is `|` is removed too, because as DECUDK it gives a function key, such as F6, text that would be typed at your shell if you press that key after the run.
#[test]
fn text_for_a_function_key_is_removed() {
    // `id` and a carriage return, for F6.
    for keys in [
        "0;1|17/69640d",
        "1;1|17/69640D;18/69640D",
        "|17/69640d",
        // The control runs, and is no part of the parameters.
        "0;\n1|17/69640d",
        "0;1|",
        // Contour drops the intermediates when there are two or more.
        "0;1!!|17/69640d",
        "  |17/69640d",
        "0;1!|17/69640d",
    ] {
        for (start, end) in [("\x1bP", "\x1b\\"), ("\u{90}", "\x1b\\")] {
            assert_filters(format!("a{start}{keys}{end}b").as_bytes(), b"ab");
        }
    }
    // A Sixel image that holds the same bytes.
    assert_passes(b"\x1bP0;1q|17/69640d\x1b\\");
}

// spec(Run): Any `DCS $ p` is removed too, whatever its parameters, because the profile that it selects on Contour could make that question unreadable, or give the guest more permissions.
#[test]
fn a_switch_to_another_profile_is_removed() {
    // Contour skips the control, and a parameter after the `$`.
    for profile in [
        "$pmain",
        "$p",
        "0$pmain",
        "1;2$pmain",
        "$\npmain",
        "$0pmain",
    ] {
        for start in [&b"\x1bP"[..], b"\x90", b"\xc2\x90"] {
            assert_filters(
                &[b"a", start, profile.as_bytes(), b"\x1b\\b"].concat(),
                b"ab",
            );
        }
    }
    // A ReGIS image, a request for a mode, and a Sixel image with the same bytes.
    assert_passes(b"\x1bP0pS(E)\x1b\\\x1b[?1$p\x1bPq$pmain\x1b\\");
}

// spec(Run): Any `CSI ? h` that sets mode 38, alone or with other modes, is removed too, because the Tektronix mode it starts on xterm and mintty could make that question unreadable.
#[test]
fn tektronix_mode_is_removed() {
    for modes in [
        "?38", "?038", "?1049;38", "?38;1049", "?38:1", "?1:38", "38?", "3?8", "?3<8", "?=38",
        "?38>", "?3\n8", "?3\x7f8",
    ] {
        for introducer in ["\x1b[", "\u{9b}"] {
            assert_filters(format!("a{introducer}{modes}hb").as_bytes(), b"ab");
        }
    }
    for passed in ["?38l", "?38$p", "38h", "?3;8h", "?138h", "?380h"] {
        assert_passes(format!("\x1b[{passed}").as_bytes());
    }
}

// spec(Run): A `CSI ? h` with more than 16 modes is removed too, because a terminal can read the last ones together as mode 38.
#[test]
fn more_modes_than_a_terminal_keeps_are_removed() {
    // Tera Term keeps 16 modes, xterm 30, and mintty 32.
    for kept in [16, 30, 32] {
        for last in ["3;8", "3;8:1", "1;1"] {
            let input = format!("a\x1b[?{}{last}hb", "1;".repeat(kept - 1));
            assert_filters(input.as_bytes(), b"ab");
        }
    }
    assert_passes(format!("\x1b[?{}8h", "1;".repeat(15)).as_bytes());
    assert_passes(format!("\x1b[?{}8l", "1;".repeat(16)).as_bytes());
}

// spec(Run): RS (0x1E) is removed, because the Tektronix window that a guest can open on Tera Term can ignore everything after it, that question included.
#[test]
fn rs_is_removed() {
    assert_filters(b"a\x1eb", b"ab");
    // Each of these opens that window, where `RS x` would hide the question.
    for opens in ["\x1c", "\x1d", "\x1f", "\x1b\x0c"] {
        assert_filters(
            format!("{opens}\x1ex").as_bytes(),
            format!("{opens}x").as_bytes(),
        );
    }
    // Tera Term acts on it inside a CSI too, and it is removed inside a string.
    assert_filters(b"\x1b[3\x1e1m", b"\x1b[31m");
    assert_filters(b"\x1bPq\x1e#0\x1b\\", b"\x1bPq#0\x1b\\");
    assert_filters(b"\x1b]0;ti\x1etle\x07", b"\x1b]0;title\x07");
    // Removing it brings no sequence past the filter.
    assert_filters(b"\x1b\x1e]52;c;aGk=\x07", b"");
    assert_filters(b"\xc2\x1e\x9d52;c;aGk=\x07", "\u{fffd}".as_bytes());
}

// spec(Run): SYN (0x16) is removed, because after one in a title, rxvt-unicode reads a single byte, so part of a character there could end the title and start a sequence that this filter would remove.
#[test]
fn syn_splits_no_character() {
    // U+171D ends in the bytes of an 8-bit ST and an 8-bit OSC, which
    // rxvt-unicode reads as such only when SYN takes the byte before them.
    for (start, written) in [
        ("\x1b]0;", "\x1b]0;"),
        ("\u{9d}2;", "\x1b]2;"),
        ("\x1b]0;title\x16", "\x1b]0;title"),
    ] {
        assert_filters(
            format!("{start}\x16\u{171d}52;c;aGk=\x07").as_bytes(),
            format!("{written}\u{171d}52;c;aGk=\x07").as_bytes(),
        );
    }
    assert_filters(b"a\x16b", b"ab");
    assert_filters(b"\x1bPq\x16#0\x1b\\", b"\x1bPq#0\x1b\\");
    // Removing it brings no sequence past the filter.
    assert_filters(b"\x1b\x16]52;c;aGk=\x07", b"");
    assert_filters(b"\xc2\x16\x9d52;c;aGk=\x07", "\u{fffd}".as_bytes());
}

// spec(Run): `CSI ? 1010 h` and `CSI ? 1010 l`, which set whether output takes your terminal back to the bottom, pass, because neither scrolls it, so that question can be out of view after you scroll up.
#[test]
fn whether_output_takes_the_terminal_back_to_the_bottom_passes() {
    assert_passes(b"\x1b[?1010h\x1b[?1010l");
}

// spec(Run): Any OSC 21 is removed too, because kitty 0.48.2 and older can answer it with text that the guest chose, such as a command for your shell.
#[test]
fn kittys_color_control_is_removed() {
    for body in [
        &b"nonsense=?"[..],
        b"\ntouch x\n=?",
        // kitty reads a number with Python's `int`, and answers with the key
        // as it came, so a color it knows can carry newlines too.
        b"\n1\n=?",
        b"transparent_background_color\n1\n=?",
        b"foreground=?;nonsense=?",
        b"foreground=?",
        b"foreground=red",
        b"",
    ] {
        for (start, end) in [
            (&b"\x1b]21;"[..], &b"\x07"[..]),
            (b"\x1b]21;", b"\x1b\\"),
            (b"\x9d21;", b"\x9c"),
            (b"\xc2\x9d21;", b"\xc2\x9c"),
        ] {
            assert_filters(&[b"a", start, body, end, b"b"].concat(), b"ab");
        }
    }
    assert_filters(b"a\x1b]21\x07b", b"ab");
    // Only the code 21 is kitty's.
    assert_passes(b"\x1b]2;1\x07");
    assert_passes(b"\x1b]210;nonsense=?\x07");
}

// spec(Run): Any OSC 20 is removed too, because mlterm and rxvt-unicode take a background picture from it, and would open the file or pipe that it names on your machine.
#[test]
fn a_background_picture_is_removed() {
    // rxvt-unicode reads the scale after a `;`, and mlterm also ends the path at
    // a `:`. A path with no `/` first is relative to the terminal's directory.
    for picture in [
        ";/tmp/pipe",
        ";/tmp/a.png;100x100+50+50:op=tile",
        ";/tmp/a.png:op=tile",
        ";a.png",
        // mlterm needs no `;` after the code.
        "/tmp/pipe",
        // rxvt-unicode's query, which mlterm reads as a path.
        ";?",
        // Changes only the scale.
        ";;50x50",
    ] {
        for (start, end) in [("\x1b]", "\x07"), ("\x1b]", "\x1b\\"), ("\u{9d}", "\u{9c}")] {
            assert_filters(format!("a{start}20{picture}{end}b").as_bytes(), b"ab");
        }
    }
    assert_filters(b"a\x1b]20\x07b", b"ab");
    // 2^32 + 20, which wraps at 32 bits.
    assert_filters(b"a\x1b]4294967316;/tmp/pipe\x07b", b"ab");
    assert_passes(b"\x1b]2;/tmp/pipe\x07\x1b]200;/tmp/pipe\x07\x1b]120;/tmp/pipe\x07");
}

// spec(Run): Any CSI that ends in `i` is removed too, because it can save your screen to a new file on mlterm and xterm, and can make rxvt-unicode send that question to a print command instead of showing it.
#[test]
fn a_command_to_print_is_removed() {
    // rxvt-unicode ignores what is between the parameters and the `i`.
    for body in [
        "", "0", "1", "4", "5", "05", "10", "11", "5;1", "?", "?1", "?4", "?5", "?10", "?11", ">5",
        "5 ", "5$", "5\n", "\x7f5",
    ] {
        for introducer in ["\x1b[", "\u{9b}"] {
            assert_filters(format!("a{introducer}{body}ib").as_bytes(), b"ab");
        }
    }
    assert_passes(b"\x1b[5I\x1b[5mi\x1b[?5h\x1bi");
}

// spec(Run): `ESC }` is removed, and the text after it passes, because Terminology takes that text as a command, such as one that opens a file that the guest names on your machine, or saves a new setting.
#[test]
fn a_command_for_terminology_is_only_text() {
    for command in [
        "pn/tmp/a.png",
        "pqhttps://example.com/a.mp4",
        "is#10;5;/tmp/a.png",
        "bt/tmp/a.png",
        "bp/tmp/a.png",
        "apon",
        // Types the size of the window, and a newline.
        "qs",
        "",
    ] {
        // A control after the ESC is removed with it, and a NUL ends the command.
        for introducer in ["\x1b}", "\x1b\0}", "\x1b\n}", "\x1b\x1b}"] {
            assert_filters(
                format!("a{introducer}{command}\0b").as_bytes(),
                format!("a{command}\0b").as_bytes(),
            );
        }
    }
    // `ESC }` would have ended the title, so the filter ends it.
    assert_filters(b"\x1b]0;a\x1b}bt/a\0", b"\x1b]0;a\x1b\\bt/a\0");
    // A sequence in a command is judged as anywhere else.
    assert_filters(b"\x1b}bt\x1b]52;c;aGk=\x07\0", b"bt\0");
    // Removing what is between them doesn't join an ESC to a `}`.
    assert_filters(b"\x1b\x1b[21t}bt/a\0", b"}bt/a\0");
    assert_filters(b"\x1b[21t\x1b\x1e}bt/a\0", b"bt/a\0");
    // Only a `}` right after the ESC starts one.
    assert_passes(b"}\x1b(}\x1b[1}\x1b]0;}\x07");
}

// spec(Run): ENQ (0x05), `CSI 1337 n`, `DCS 1000 p`, and `DCS 2000 p` are removed, because some terminals, such as PuTTY and iTerm2, reply to them with text that looks typed, which could answer that question.
#[test]
fn a_query_whose_reply_looks_typed_is_removed_wherever_it_is() {
    assert_filters(b"a\x1b[1337nb", b"ab");
    assert_filters(b"a\x9b01337\0nb", b"ab");
    assert_filters(b"a\x1b[6;1337nb", b"ab");
    assert_passes(b"\x1b[?1337n\x1b[13;37n\x1b[1337m");
    // What follows tmux's control mode is text for the terminal to act on.
    for start in [
        &b"\x1bP1000p"[..],
        b"\x1bP01000p",
        b"\x1bP1\x00000p",
        b"\x1bP2000p",
        b"\x901000p",
    ] {
        assert_filters(&[b"a", start, b"%begin 1 1 0\n\x1b\\b"].concat(), b"ab");
    }
    // ReGIS graphics.
    assert_passes(b"\x1bP0pS(E)\x1b\\");

    assert_filters(b"a\x05\x05b", b"ab");
    // PuTTY replies to one inside a sequence, or after a cut character, too.
    assert_filters(b"\x1b\x05[3\x051m", b"\x1b[31m");
    assert_filters(b"\x1b]0;ti\x05tle\x07", b"\x1b]0;title\x07");
    assert_filters(b"\xe2\x98\x05", "\u{fffd}".as_bytes());
}

// spec(Run): `ESC SP G` and DECSCL are removed, because the 8-bit controls that they make your terminal send could hide a reply from `ap`, which could then answer that question.
#[test]
fn what_makes_a_terminal_send_8_bit_controls_is_removed() {
    for sequence in [
        "\x1b G",
        "\x1b \0G",
        "\x1b[62\"p",
        "\x1b[62;0\"p",
        "\x1b[62;1\"\0p",
    ] {
        assert_filters(format!("a{sequence}b").as_bytes(), b"ab");
    }
    // 7-bit controls, and other sequences that look like these.
    for sequence in ["\x1b F", "\x1b[!p", "\x1b[?1$p", "\x1b[1\"q", "\x1b(G"] {
        assert_passes(format!("a{sequence}b").as_bytes());
    }
}

// spec(Run): An image for kitty (an APC that starts with `G`) is removed if its `t` key has any value but `d`, because your terminal would open the file or shared memory that the image names on your machine, and could delete it.
#[test]
fn an_image_that_names_something_on_the_host_is_removed() {
    let others = ["a=T", "f=100", "i=31", "z=-1"];
    for medium in [
        "f", "t", "s", "115", "x", "ds", "D", "ų", "\0s", "\x7fs", "",
    ] {
        for place in 0..=others.len() {
            let mut keys = others.map(str::to_string).to_vec();
            keys.insert(place, format!("t={medium}"));
            for (start, end) in [
                (&b"\x1b_G"[..], &b"\x1b\\"[..]),
                (b"\x1b\n_\0\x7fG", b"\x07"),
                ("\x1b_éG".as_bytes(), b"\x1b\\"),
                (b"\x1b_\xffG", b"\x1b\\"),
                (b"\x1bXG", b"\x1b\\"),
                (b"\x1b^G", b"\x1b\\"),
                (b"\x9fG", b"\x9c"),
                (b"\xc2\x9fG", b"\xc2\x9c"),
            ] {
                let keys = keys.join(",");
                let image = [b"a", start, keys.as_bytes(), b";L25hbWU=", end, b"b"].concat();
                assert_filters(&image, b"ab");
            }
        }
    }
    // Terminals disagree on which of two keys counts.
    assert_filters(b"a\x1b_Gt=d,t=s;L25hbWU=\x1b\\b", b"ab");
    assert_filters(b"a\x1b_Gt=s,t=d;L25hbWU=\x1b\\b", b"ab");
    // A later chunk has no `t`, so it can't name anything on its own.
    assert_filters(
        b"\x1b_Gt=s,m=1;L25h\x1b\\\x1b_Gm=0;bWU=\x1b\\",
        b"\x1b_Gm=0;bWU=\x1b\\",
    );
    assert_filters(b"\x1b]0;a\x1b_Gt=s;L25hbWU=\x1b\\b", b"\x1b]0;a\x1b\\b");
}

#[test]
fn an_image_that_the_guest_sends_itself_passes() {
    for command in [
        "Gt=d;AAAA",
        "Ga=T,f=100,t=d,i=31,z=-1;AAAA",
        "Ga=T,f=24,s=1,v=1;AAAA",
        "G;AAAA",
        // The payload names nothing here, whatever it says.
        "Ga=T;,t=s;",
        "Ga=T;AAAA\nAAAA\n",
        // No payload.
        "Ga=d,d=I,I=7",
        "Ga=p,i=31",
        "G",
    ] {
        let passed = format!("a\x1b_{command}\x1b\\b");
        assert_passes(passed.as_bytes());
        let eight_bit = format!("a\u{9f}{command}\x1b\\b");
        assert_filters(eight_bit.as_bytes(), passed.as_bytes());
    }
    for first in ["a=T,t=d,m=1", "a=T,m=1"] {
        let chunks = format!("\x1b_G{first};AAAA\x1b\\\x1b_Gm=1;AAAA\x1b\\\x1b_Gm=0;AA==\x1b\\");
        assert_passes(chunks.as_bytes());
    }
}

// spec(Run): An image is removed too if a key isn't one letter with a value of letters, digits, or minus signs, if it holds a character past ASCII, or if anything but `ESC \` ends it, because terminals differ on how to read those.
#[test]
fn an_image_that_terminals_read_differently_is_removed() {
    for control in [
        "a", "a=", "=T", "a=T,", ",a=T", "a=T,,i=1", "ab=T", "1=T", "a=T=T", "a=T i=1", "a=T:i=1",
        "a=T\n", "a=é",
    ] {
        for payload in [";AAAA", ""] {
            let input = format!("a\x1b_G{control}{payload}\x1b\\b");
            assert_filters(input.as_bytes(), b"ab");
        }
    }
    for image in [&b"a\x1b_Ga=p"[..], b"a\x1b_Ga=T;AAAA"] {
        for (end, rest) in [
            (&b"\x07b"[..], &b"b"[..]),
            (b"\x9cb", b"b"),
            (b"\x1b[1mb", b"\x1b[1mb"),
            (b"\x18b", b"\x18b"),
            ("ß\x1b\\b".as_bytes(), b"b"),
            (b"\xff\x1b\\b", b"b"),
        ] {
            assert_filters(&[image, end].concat(), &[b"a", rest].concat());
        }
    }
}

// spec(Run): An image reaches your terminal only once it is whole, so that no other output can change it, and one longer than 1 MiB is removed.
#[test]
fn an_image_is_written_whole_or_not_at_all() {
    let start = b"\x1b_Ga=T;";
    let mut filter = Filter::default();
    assert_eq!(filter.push(start), b"");
    assert_eq!(filter.push(b"AAAA"), b"");
    assert_eq!(filter.push(b"\x1b"), b"");
    assert_eq!(filter.push(b"\\"), b"\x1b_Ga=T;AAAA\x1b\\");
    for start in [&start[..], b"\x1b_Gi="] {
        let mut image = start.to_vec();
        image.resize((1 << 20) - 2, b'1');
        let whole = [&image[..], b"\x1b\\"].concat();
        assert!(filtered(&whole) == whole);
        image.extend(b"1\x1b\\b");
        assert_eq!(filtered(&image), b"b");
    }
}

// spec(Run): Any other APC is removed, and so is any SOS or PM, because Ghostty can find an image in one.
#[test]
fn a_string_that_only_ghostty_reads_is_removed() {
    for start in [
        &b"\x1b_"[..],
        b"\x1bX",
        b"\x1b^",
        b"\x9f",
        b"\x98",
        b"\x9e",
        b"\xc2\x9f",
        b"\xc2\x98",
        b"\xc2\x9e",
    ] {
        // One byte of `Û` starts a CSI in Ghostty, and one of `ß` an APC.
        for body in ["", "x", "xG", "gt=s;AAAA", "xÛßGt=s;AAAA"] {
            for end in [&b"\x1b\\"[..], b"\x07", b"\x9c"] {
                let input = [b"a", start, body.as_bytes(), end, b"b"].concat();
                assert_filters(&input, b"ab");
            }
        }
    }
}

#[test]
fn a_stream_cannot_change_the_others_image() {
    let mut stdout = Filter::default();
    let mut stderr = Filter::default();
    let mut terminal = Vec::new();
    for (image, other) in [
        (&b"\x1b_Ga=T"[..], ",t=s;"),
        (b";AAAA", "ÛßGt=s;"),
        (b"\x1b", "ÛßGt=s;"),
    ] {
        terminal.extend(stdout.push(image));
        terminal.extend(stderr.push(other.as_bytes()));
    }
    terminal.extend(stdout.push(b"\\"));
    assert_eq!(
        terminal,
        ",t=s;ÛßGt=s;ÛßGt=s;\x1b_Ga=T;AAAA\x1b\\".as_bytes()
    );
}

#[test]
fn a_terminal_opens_nothing_on_the_host_in_any_mix_of_these() {
    let pieces = [
        &b"\x1b"[..],
        b"_",
        b"G",
        b"\x1b_G",
        b"\x1b_Ga=T",
        b"\x1b]0;a",
        b"\x1bX",
        b"\x1b^",
        b"t=s",
        b"t=d",
        b"t=",
        b"s",
        "ų".as_bytes(),
        "Û".as_bytes(),
        "ß".as_bytes(),
        b",",
        b";",
        b"\0",
        b"\x07",
        b"\x18",
        b"\xff",
        "\u{9f}".as_bytes(),
        b"\x1b\\",
    ];
    assert_ne!(kitty_obeys(b"\x1b_Ga=T,t=s;AAAA\x1b\\"), [""; 0]);
    assert_ne!(kitty_obeys("\u{9f}\0Gt=\x7fų\u{9c}".as_bytes()), [""; 0]);
    for opens in [
        &b"\x1b_Ga=T,t=s;AAAA\x1b\\"[..],
        b"\x1b_Gt=115;AAAA\x1b\\",
        "\x1b_éGt=s;AAAA\x1b\\".as_bytes(),
        b"\x1bXGt=s;AAAA\x1b\\",
        b"\x1b^Gt=s;AAAA\x1b\\",
        "\x1b_xÛßGt=s;AAAA\x1b\\".as_bytes(),
    ] {
        assert!(ghostty_opens_something(opens), "{opens:?}");
    }
    for mut input in mixes(pieces) {
        input.extend(b"\x1b\\");
        let output = filtered(&input);
        assert_eq!(kitty_obeys(&output), [""; 0], "{input:?} gave {output:?}");
        assert!(
            !ghostty_opens_something(&output),
            "{input:?} gave {output:?}"
        );
    }
}

#[test]
fn a_query_for_the_locale_ends_the_string_only_at_st() {
    let removed = b"\x1b]52;c;aGk=\x07";
    for (query, closed) in [
        (&b"\x1b]701;?\x1b\\"[..], &b""[..]),
        (b"\x1b]701;?\x07", b"\x1b\\"),
    ] {
        assert_filters(&[query, removed].concat(), &[query, closed].concat());
    }
}

#[test]
fn what_old_kitty_drops_hides_no_sequence() {
    let command = br#"P@kitty-cmd{"cmd":"launch"}"#;
    let replaced = "\u{fffd}".as_bytes();
    for (input, expected) in [
        (
            b"\x1b\xff]52;c;aGk=\x07".to_vec(),
            [replaced, b"]52;c;aGk=\x07"].concat(),
        ),
        (
            b"\x1b]5\xff2;c;aGk=\x07".to_vec(),
            [b"\x1b]5", replaced, b"2;c;aGk=\x07"].concat(),
        ),
        // Contour could read the first byte of U+FFFD as the code.
        (b"\x1b]\xff52;c;aGk=\x07".to_vec(), vec![]),
        (
            [b"\x1b\xff", &command[..], b"\x1b\\"].concat(),
            [replaced, command, b"\x1b\\"].concat(),
        ),
        (
            [b"\x1bPx\x1b\xc3\xa9", &command[..], b"\x1b\\"].concat(),
            ["é".as_bytes(), command, b"\x1b\\"].concat(),
        ),
        // Half of a surrogate pair, which kitty drops a byte at a time.
        (
            b"\x1b\xed\xa0\xa0]52;c;aGk=\x07".to_vec(),
            [&replaced.repeat(3), &b"]52;c;aGk=\x07"[..]].concat(),
        ),
    ] {
        assert_ne!(kitty_obeys(&input), [""; 0], "{input:?}");
        assert_eq!(kitty_obeys(&expected), [""; 0], "{expected:?}");
        assert_filters(&input, &expected);
    }
}

#[test]
fn old_kitty_obeys_nothing_in_any_mix_of_these() {
    let pieces = [
        &b"\x1b"[..],
        b"\xff",
        b"\xe0\x80\x80",
        b"\xf0\x9d",
        b"\x85",
        "é".as_bytes(),
        "\u{85}".as_bytes(),
        "\u{9d}".as_bytes(),
        b"\n",
        b"\0",
        b"\x18",
        b"\x07",
        b"\x1b\\",
        b"\x1bPx",
        b"\x1b]0;a",
        b"\x1b(",
        b"\x1b%",
        b"[2",
        b"1t",
        b"]",
        b"]5",
        b"2;c;aGk=",
        b"52;c;aGk=",
        b"P",
        b"$qm",
        b"@kitty-cmd{}",
        b"P@kitty-cmd{}",
    ];
    for mut input in mixes(pieces) {
        input.extend(b"\x07\x1b\\");
        let output = filtered(&input);
        assert_eq!(kitty_obeys(&output), [""; 0], "{input:?} gave {output:?}");
    }
}

#[test]
fn a_character_ends_after_as_many_bytes_as_it_says() {
    // U+201D is three bytes, and ends in 0x9D, the 8-bit OSC.
    assert_passes("\u{201d}52;c;aGk=\x07".as_bytes());
    // After a whole character, 0x9D is an OSC again.
    assert_filters(b"\xc3\xa9\x9d52;c;aGk=\x07b", "éb".as_bytes());
}

#[test]
fn an_8_bit_string_terminator_passes_and_ends_the_string() {
    assert_passes(b"a\x9cb");
    // The string has ended, so removing what follows doesn't end it again.
    assert_filters(b"\x1b]0;a\x9c\x1b[21tb", b"\x1b]0;a\x9cb");
}

#[test]
fn a_byte_past_ascii_ends_a_sequence_and_is_written() {
    assert_filters("\x1b[1ém".as_bytes(), "ém".as_bytes());
    assert_filters("\x1bPéq".as_bytes(), "éq".as_bytes());
}

#[test]
fn only_a_space_and_above_is_part_of_an_osc_code() {
    // A space ends the code, so this is OSC 5, not the clipboard's 52.
    assert_passes(b"\x1b]5 2;c;aGk=\x07");
}

#[test]
fn sixel_graphics_and_other_lookalikes_pass() {
    assert_passes(b"\x1bPq#0;2;0;0;0#0~~\x1b\\");
    assert_passes(b"\x1b[21m");
    assert_passes(b"\x1b[20 t");
}

/// What the filter removes after an 8-bit introducer. A CSI ends by itself.
const REMOVED: [(u8, &str); 34] = [
    (0x9b, "5i"),
    (0x9b, "?38h"),
    (0x9b, "20t"),
    (0x9b, "21t"),
    (0x9b, "1337n"),
    (0x9b, "62;0\"p"),
    (0x9d, "52;c;aGk="),
    (0x9d, "5522;type=read"),
    (0x9d, "7721;"),
    (0x9d, "1337;Copy=:aGk="),
    (0x9d, "20;a.png"),
    (0x9d, "21;a=?"),
    (0x9d, "50;cursor"),
    (0x9d, "60;100"),
    (0x9d, "701;C"),
    (0x9d, "710;x:5x7"),
    (0x9d, "720;50"),
    (0x9d, "721;-50"),
    (0x9d, "5379;close_pty"),
    (0x9d, "5380;pwd"),
    (0x9d, "5381;pwd"),
    (0x9d, "5382;fontsize=1"),
    (0x9d, "5383;1;fontsize=1"),
    (0x9d, "7770;1"),
    (0x9d, "7777;1"),
    (0x90, "$qm"),
    (0x90, "$pmain"),
    (0x90, "@kitty-cmd{}"),
    (0x90, "1000p"),
    (0x90, "2000p"),
    (0x90, "0;0;1!z1b63"),
    (0x90, "0;1|17/69640d"),
    (0x9f, "Gt=s;L25hbWU="),
    (0x9f, "x"),
];

// spec(Run): A DCS that holds a character past ASCII is removed, because WezTerm and Ghostty can read one byte of that character as the start of a sequence.
// spec(Run): An ESC with any bytes from 0x20 to 0x2F after it, such as `ESC (`, reaches your terminal only with the byte that ends the sequence, and is removed if a character past ASCII comes first, because WezTerm and Ghostty read that character a byte at a time too.
#[test]
fn one_byte_of_a_character_starts_no_sequence_that_the_filter_removes() {
    let strings = ["\x1bPq#0", "\x1bP1q", "\x1bP1:2q", "\u{90}1q"].map(str::to_string);
    let intermediates = (b' '..=b'/').map(|byte| format!("\x1b{}", char::from(byte)));
    let more = ["\x1b((", "\x1b\n(\n", "\x1b$("].map(str::to_string);
    for start in strings.into_iter().chain(intermediates).chain(more) {
        for (introducer, body) in REMOVED {
            // Characters of two, three, and four bytes, such as `⠛`. In one like
            // `”`, the 0x80 ends the sequence first, and Ghostty then reads text.
            for before in [&b"\xc3"[..], b"\xe2\xa0", b"\xf0\x9f\x98"] {
                let character = [before, &[introducer]].concat();
                let hidden = [&character[..], body.as_bytes(), b"\x07\x1b\\"].concat();
                let input = [start.as_bytes(), &hidden].concat();
                let (mut stdout, mut stderr) = (Filter::default(), Filter::default());
                let mut split = stdout.push(start.as_bytes());
                split.extend(stderr.push(&hidden));
                split.extend(stdout.push(b"B\x1b\\"));
                for terminal in BYTE_READERS {
                    let obeys = |bytes: &[u8]| {
                        let read = terminal.reads(bytes);
                        (read.iter()).any(|(kind, read)| {
                            // Ghostty reads on past the BEL in these.
                            *kind == introducer && read.trim_end_matches('\x07') == body
                        })
                    };
                    let in_a_body = start.contains(['P', '\u{90}']);
                    // The 8-bit DCS is only text for Ghostty, and it takes the
                    // character for part of the body on its main branch.
                    let safe = match terminal {
                        ByteReader::WezTerm => false,
                        ByteReader::Ghostty => start.starts_with('\u{90}'),
                        ByteReader::GhosttyMain => in_a_body,
                    };
                    assert_eq!(obeys(&input), !safe, "{terminal:?} reads {input:?}");
                    let output = filtered(&input);
                    assert!(!obeys(&output), "{input:?} gave {terminal:?} {output:?}");
                    assert!(
                        !obeys(&split),
                        "{input:?} in two gave {terminal:?} {split:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn a_terminal_that_reads_bytes_obeys_nothing_in_any_mix_of_these() {
    let pieces = [
        &b"\x1b"[..],
        b"P",
        b"(",
        b"\x1bPq",
        b"\x1b(",
        b"\x1b]0;a",
        // These end in the 8-bit OSC, DCS, CSI, and APC.
        "”".as_bytes(),
        "ŝ".as_bytes(),
        "Ő".as_bytes(),
        "Û".as_bytes(),
        "ß".as_bytes(),
        "\u{9d}".as_bytes(),
        b"\x9d",
        b"\xff",
        b"52;c;aGk=",
        b"21t",
        b"$qm",
        b"Gt=s",
        b"\n",
        b"\x07",
        b"\x18",
        b"\x1b\\",
    ];
    for mut input in mixes(pieces) {
        input.extend(b"\x07\x1b\\");
        let output = filtered(&input);
        for terminal in BYTE_READERS {
            for (introducer, body) in terminal.reads(&output) {
                let obeys = match introducer {
                    0x9b => body == "21t",
                    0x9d => body.starts_with("52;"),
                    0x90 => body.starts_with("$q"),
                    _ => names_a_host_object(&body),
                };
                assert!(!obeys, "{input:?} gave {terminal:?} {output:?}");
            }
        }
    }
}

// spec(Run): A DCS, such as a Sixel image, reaches your terminal only once it is whole too, and one longer than 16 MiB is removed.
#[test]
fn a_dcs_is_written_whole_or_not_at_all() {
    let mut filter = Filter::default();
    assert_eq!(filter.push(b"\x1bPq#0"), b"");
    assert_eq!(filter.push(b";2;0;0;0\n#0~~"), b"");
    assert_eq!(filter.push(b"\x1b"), b"");
    assert_eq!(filter.push(b"\\"), b"\x1bPq#0;2;0;0;0\n#0~~\x1b\\");
    let mut image = b"\x1bPq".to_vec();
    image.resize((16 << 20) - 2, b'~');
    let whole = [&image[..], b"\x1b\\"].concat();
    assert!(filtered(&whole) == whole);
    image.extend(b"~\x1b\\b");
    assert_eq!(filtered(&image), b"b");
}

// spec(Run): A DCS is removed too if anything but `ESC \` ends it, because terminals differ on what else does.
#[test]
fn a_dcs_that_terminals_end_differently_is_removed() {
    for (end, rest) in [
        (&b"\x07b"[..], &b"b"[..]),
        (b"\x9cb", b"b"),
        (b"\xc2\x9cb", b"b"),
        (b"\x85b\x1b\\b", b"\x85b\x1b\\b"),
        (b"\x1b[1mb", b"\x1b[1mb"),
        (b"\x18b", b"\x18b"),
        ("é#0\x1b\\b".as_bytes(), b"b"),
        (b"\xff#0\x1b\\b", b"b"),
    ] {
        let input = [b"a\x1bPq#0", end].concat();
        assert_filters(&input, &[b"a", rest].concat());
        let input = [b"\x1b]0;a\x1bPq#0", end].concat();
        let closed = !rest.starts_with(b"\x1b[") && !rest.starts_with(b"\x18");
        let close = if closed { &b"\x1b\\"[..] } else { b"" };
        assert_filters(&input, &[b"\x1b]0;a", close, rest].concat());
    }
}

#[test]
fn a_sequence_with_intermediates_is_written_whole_or_not_at_all() {
    for sequence in ["\x1b(0", "\x1b#8", "\x1b$(C", "\x1b(%5", "\x1b\n(\nB"] {
        assert_passes(sequence.as_bytes());
        let start = &sequence.as_bytes()[..sequence.len() - 1];
        assert_eq!(filtered(start), b"", "{sequence:?}");
        assert_filters(&[start, "éb".as_bytes()].concat(), "éb".as_bytes());
        assert_filters(&[start, b"\x18b"].concat(), b"\x18b");
        assert_filters(&[start, b"\x1b[1mb"].concat(), b"\x1b[1mb");
    }
}
