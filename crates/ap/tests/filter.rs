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
}

#[test]
fn other_sequences_pass() {
    assert_passes(b"\x1b[1;31mred\x1b[0m");
    assert_passes(b"\x1b]0;a title\x07");
    assert_passes(b"\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\");
    assert_passes(b"\x1b]520;x\x07");
    assert_passes(b"\x1bP1;2|x\x1b\\");
    assert_passes(b"\x1bc");
    assert_passes(b"\x1b(B");
    assert_passes(b"\x1b_kitty\x1b\\");
}

#[test]
fn a_removed_sequence_inside_a_passed_string_is_still_removed() {
    assert_filters(b"\x1b]0;a\x1b]52;c;aGk=\x07b", b"\x1b]0;a\x1b\\b");
}

#[test]
fn removing_a_sequence_closes_a_string_it_would_have_ended() {
    assert_filters(b"\x1b]0;a\x1b[21tb", b"\x1b]0;a\x1b\\b");
    assert_filters(b"\x1bP1|a\x1bP$qm\x1b\\b", b"\x1bP1|a\x1b\\b");
    assert_filters(b"\x1b]0;a\x1b[1m\x1b[21tb", b"\x1b]0;a\x1b[1m\x1b\\b");
    // BEL ends an OSC but not a DCS, so it never counts as an end.
    assert_filters(b"\x1bP1|a\x07\x1b[21tb", b"\x1bP1|a\x07\x1b\\b");
    assert_filters(b"\x1b_a\x1b[21tb", b"\x1b_a\x1b\\b");
    assert_filters(b"\x98a\x1b[21tb", b"\x98a\x1b\\b");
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
    assert_filters(b"a\x1b]050;monospace\x07b", b"ab");
}

#[test]
fn kittys_clipboard_protocol_is_removed() {
    assert_filters(b"a\x1b]5522;type=read\x07b", b"ab");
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
    // kitty doesn't read this one, but a DCS whose final byte is `@` goes,
    // whatever comes before that byte.
    assert_filters(b"a\x1bP1$@kitty-print|aGk=\x1b\\b", b"ab");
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
    // iTerm2 reads OSC 50 as an alias for OSC 1337.
    assert_filters(b"a\x1b]50;Copy=:aGk=\x07b", b"ab");
}

#[test]
fn a_control_inside_iterm2s_key_does_not_hide_it() {
    assert_filters(b"a\x1b]13\n37;Co\npy=:aGk=\x07b", b"ab");
    assert_filters(b"a\x1b]1337;Co\npy=:aGk=\x07b", b"ab");
}

#[test]
fn other_iterm2_sequences_pass() {
    assert_passes(b"\x1b]1337;SetMark\x07");
    assert_passes(b"\x1b]50;monospace\x07");
    assert_passes(b"\x1b]1337;CurrentDir=/tmp\x1b\\");
    assert_passes(b"\x1b]1337;File=name=Copy=;inline=1:aGk=\x07");
    assert_passes(b"\x1b]1337;copy=:aGk=\x07");
    assert_passes(b"\x1b]1337;Cop\x07");
    assert_passes(b"\x1b]1337;\x07");
    assert_passes(b"\x1b]1338;Copy=:aGk=\x07");
}

#[test]
fn an_unfinished_iterm2_clipboard_sequence_is_not_written() {
    assert_eq!(filtered(b"\x1b]1337;Cop"), b"");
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
        b"\x1bP",
        b"\x1bP$",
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

// spec(Run): A UTF-8 character that another byte cuts short becomes U+FFFD, the replacement character, which is what your terminal would show for it.
#[test]
fn a_character_cut_short_becomes_a_replacement_character() {
    assert_filters(b"\xc3a", "\u{fffd}a".as_bytes());
    assert_filters(b"\xe2\x82\x1b[1m", "\u{fffd}\x1b[1m".as_bytes());
    assert_filters(b"\xc2\xc3\xa9", "\u{fffd}\u{e9}".as_bytes());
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
