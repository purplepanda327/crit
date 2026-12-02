// Regression tests for the local emulator fixes listed in the crate docs.
use crate::parser::MAX_OSC_LEN;
use crate::{Callbacks, Cell, Color, Parser, Screen};
use std::time::{Duration, Instant};

#[test]
fn resizing_an_unused_grid_keeps_it_lazy_until_first_entry() {
    use crate::grid::{Grid, Size};
    let mut alternate = Grid::new(Size::new(4, 20), 0);
    alternate.set_size(Size::new(8, 12));
    assert_eq!(alternate.visible_rows().count(), 0);
    alternate.allocate_rows();
    assert_eq!(alternate.visible_rows().count(), 8);
    assert!(alternate
        .visible_rows()
        .all(|row| row.cells().count() == 12));

    let mut parser = Parser::new(4, 20, 10);
    parser.screen_mut().set_size(8, 12);
    parser.process(b"normal\x1b[?47h\x1b[8;12HX\x1b[?47l");
    assert_eq!(parser.screen().cell(0, 0).unwrap().contents(), "n");
    parser.screen_mut().set_size(9, 14);
    parser.process(b"\x1b[?47h");
    assert_eq!(parser.screen().cell(7, 11).unwrap().contents(), "X");
    assert!(parser.screen().cell(8, 13).is_some());
}

#[test]
fn widening_pads_scrollback_rows() {
    let mut parser = Parser::new(4, 10, 100);
    for line in 0..20 {
        parser.process(format!("line-{line:02}\r\n").as_bytes());
    }
    parser.screen_mut().set_size(4, 20);
    parser.screen_mut().set_scrollback(6);
    for row in 0..4 {
        for col in 0..20 {
            assert!(
                parser.screen().cell(row, col).is_some(),
                "cell({row}, {col})"
            );
        }
        assert!(parser.screen().cell(row, 20).is_none());
    }
    assert_eq!(
        parser.screen().contents(),
        "line-11\nline-12\nline-13\nline-14"
    );

    // history is only padded: narrowing must not cut it, so that widening
    // again shows the text again
    parser.screen_mut().set_size(4, 5);
    assert_eq!(parser.screen().contents(), "line-\nline-\nline-\nline-");
    parser.screen_mut().set_size(4, 10);
    assert_eq!(
        parser.screen().contents(),
        "line-11\nline-12\nline-13\nline-14"
    );

    // rows that a shrinking resize moves into history are padded as well
    let mut parser = Parser::new(6, 10, 100);
    parser.process(b"a\r\nb\r\nc\r\nd\r\ne\r\nf");
    parser.screen_mut().set_size(3, 20);
    parser.screen_mut().set_scrollback(3);
    assert_eq!(parser.screen().contents(), "a\nb\nc");
    for row in 0..3 {
        assert!(parser.screen().cell(row, 19).is_some());
    }
}

#[test]
fn shrinking_moves_the_top_rows_into_scrollback() {
    let mut parser = Parser::new(5, 20, 100);
    parser.process(b"out1\r\nout2\r\nout3\r\nERROR: build failed\r\n$ ");
    parser.screen_mut().set_size(4, 20);
    assert_eq!(
        parser.screen().contents(),
        "out2\nout3\nERROR: build failed\n$ "
    );
    assert_eq!(parser.screen().cursor_position(), (3, 2));
    assert_eq!(parser.screen().history_rows(), 1);
    parser.screen_mut().set_scrollback(1);
    assert_eq!(
        parser.screen().contents(),
        "out1\nout2\nout3\nERROR: build failed"
    );

    let mut parser = Parser::new(6, 20, 100);
    parser.process(b"a\r\nb\r\nc\r\nd\r\ne\r\nf");
    parser.screen_mut().set_size(3, 20);
    assert_eq!(parser.screen().contents(), "d\ne\nf");
    assert_eq!(parser.screen().cursor_position(), (2, 1));
    assert_eq!(parser.screen().history_rows(), 3);
    parser.screen_mut().set_scrollback(3);
    assert_eq!(parser.screen().contents(), "a\nb\nc");

    // the alternate screen has no scrollback: the rows are dropped
    let mut parser = Parser::new(4, 10, 100);
    parser.process(b"\x1b[?1049h\x1b[1;1Ha\x1b[2;1Hb\x1b[3;1Hc\x1b[4;1Hd");
    parser.screen_mut().set_size(2, 10);
    assert_eq!(parser.screen().contents(), "c\nd");
    assert_eq!(parser.screen().cursor_position(), (1, 1));
    assert_eq!(parser.screen().history_rows(), 0);
}

#[test]
fn shrinking_keeps_a_scrolled_back_view_in_place() {
    let mut parser = Parser::new(4, 10, 100);
    for line in 0..10 {
        parser.process(format!("line-{line}\r\n").as_bytes());
    }
    parser.screen_mut().set_scrollback(2);
    assert_eq!(parser.screen().contents(), "line-5\nline-6\nline-7\nline-8");
    parser.screen_mut().set_size(3, 10);
    assert_eq!(parser.screen().scrollback(), 3);
    assert_eq!(parser.screen().contents(), "line-5\nline-6\nline-7");
}

fn filled(rows: u16, cols: u16) -> Parser {
    let mut parser = Parser::new(rows, cols, 0);
    let lines: Vec<String> = (0..rows)
        .map(|row| format!("row-{row:02} {}", "x".repeat(usize::from(cols) - 7)))
        .collect();
    parser.process(lines.join("\r\n").as_bytes());
    parser
}

#[test]
fn huge_ich_il_and_sd_counts_are_clamped() {
    // the counts past the row or the scroll region change nothing
    let run = |ops: &str| {
        let mut parser = filled(24, 80);
        parser.process(ops.as_bytes());
        parser.screen().contents_formatted()
    };
    for (huge, exact) in [
        ("\x1b[5;10H\x1b[65535@", "\x1b[5;10H\x1b[80@"),
        (
            "\x1b[3;20r\x1b[5;1H\x1b[65535L",
            "\x1b[3;20r\x1b[5;1H\x1b[24L",
        ),
        ("\x1b[3;20r\x1b[65535T", "\x1b[3;20r\x1b[24T"),
    ] {
        assert_eq!(run(huge), run(exact), "{huge:?}");
    }

    // unclamped, the ICH alone takes over a second
    let mut parser = filled(24, 80);
    let start = Instant::now();
    parser.process(b"\x1b[65535@\x1b[65535L\x1b[65535T");
    let elapsed = start.elapsed();
    assert!(elapsed < Duration::from_millis(500), "{elapsed:?}");
    assert_eq!(
        parser.screen().contents_formatted(),
        run("\x1b[80@\x1b[24L\x1b[24T")
    );
}

#[test]
fn one_row_and_one_column_terminals_do_not_panic() {
    for scrollback in [0, 100] {
        let mut parser = Parser::new(1, 10, scrollback);
        parser.process(b"12345678901");
        assert_eq!(parser.screen().contents(), "1");
    }

    // a wide character cannot be placed, the rest wraps normally
    let mut parser = Parser::new(5, 1, 0);
    parser.process("界abc".as_bytes());
    assert_eq!(parser.screen().contents(), "abc");

    let mut parser = Parser::new(24, 80, 100);
    parser.process(b"hello\r\n");
    parser.screen_mut().set_size(1, 80);
    parser.process(&[b'x'; 81]);
    assert_eq!(parser.screen().contents(), "x");
}

#[test]
fn il_dl_and_ri_outside_the_scroll_region_leave_the_rows_alone() {
    let run = |ops: &str| {
        let mut parser = Parser::new(6, 10, 0);
        parser.process(b"r0\r\nr1\r\nr2\r\nr3\r\nr4\r\nr5");
        parser.process(ops.as_bytes());
        parser.screen().contents()
    };
    let unchanged = "r0\nr1\nr2\nr3\nr4\nr5";
    // IL below the region, DL below the region and RI above the region
    assert_eq!(run("\x1b[2;3r\x1b[6;1H\x1b[L"), unchanged);
    assert_eq!(run("\x1b[2;3r\x1b[5;1H\x1b[M"), unchanged);
    assert_eq!(run("\x1b[4;6r\x1b[H\x1bM"), unchanged);

    // they still work inside of it
    assert_eq!(run("\x1b[2;3r\x1b[2;1H\x1b[L"), "r0\n\nr1\nr3\nr4\nr5");
    assert_eq!(run("\x1b[2;3r\x1b[2;1H\x1b[M"), "r0\nr2\n\nr3\nr4\nr5");
    assert_eq!(run("\x1b[2;3r\x1b[2;1H\x1bM"), "r0\n\nr1\nr3\nr4\nr5");
}

#[test]
fn decstbm_homes_the_cursor_like_cup() {
    let mut parser = Parser::new(10, 10, 0);
    parser.process(b"\x1b[3;3H\x1b[5;8r");
    assert_eq!(parser.screen().cursor_position(), (0, 0));

    // with origin mode on, home is the top of the new region
    let mut parser = Parser::new(10, 10, 0);
    parser.process(b"\x1b[3;3H\x1b[?6h\x1b[5;8r");
    assert_eq!(parser.screen().cursor_position(), (4, 0));
}

#[test]
fn decsc_attributes_are_saved_per_buffer() {
    let mut parser = Parser::new(5, 40, 0);
    parser.process(b"$ tui\r\n\x1b[?1049h\x1b[31;1m\x1b7\x1b[0mTUI\x1b[?1049l");
    parser.process(b"$ ls\r\nfile.txt\r\n");
    for row in [1, 2] {
        let cell = parser.screen().cell(row, 0).unwrap();
        assert_eq!(cell.fgcolor(), Color::Default);
        assert!(!cell.bold());
    }

    // inside the alternate screen DECSC and DECRC still pair up
    parser.process(b"\x1b[?1049h\x1b[H\x1b[32m\x1b7\x1b[0m\x1b8x");
    let cell = parser.screen().cell(0, 0).unwrap();
    assert_eq!(cell.contents(), "x");
    assert_eq!(cell.fgcolor(), Color::Idx(2));
}

#[test]
fn csi_3_j_clears_the_scrollback() {
    let fill = || {
        let mut parser = Parser::new(3, 20, 100);
        for line in 0..10 {
            parser.process(format!("secret-{line}\r\n").as_bytes());
        }
        parser
    };
    let mut parser = fill();
    assert!(parser.screen().history_rows() > 0);
    parser.process(b"\x1b[H\x1b[2J\x1b[3J");
    assert_eq!(parser.screen().history_rows(), 0);
    parser.screen_mut().set_scrollback(usize::MAX);
    assert_eq!(parser.screen().contents(), "");

    // the view returns to the live screen, also for the DEC variant
    let mut parser = fill();
    parser.screen_mut().set_scrollback(2);
    parser.process(b"\x1b[?3J");
    assert_eq!(parser.screen().scrollback(), 0);
    assert_eq!(parser.screen().history_rows(), 0);
}

#[test]
fn reused_rows_are_blank_and_match_the_current_width() {
    let mut parser = Parser::new(3, 12, 2);
    parser.process(b"\x1b]8;;https://example.com/\x1b\\\x1b[31;1m");
    for _ in 0..6 {
        parser.process(b"LINKLINKLINK\r\n");
    }
    parser.process(b"\x1b]8;;\x1b\\\x1b[0m");
    // the two rows left in history are 12 columns wide, and still styled
    // and linked, when two scrolls evict them and hand them to the screen
    parser.screen_mut().set_size(3, 6);
    parser.process(b"a\r\nb\r\n");
    assert_eq!(parser.screen().contents(), "a\nb");
    for row in 0..3 {
        for col in 0..6 {
            let cell = parser.screen().cell(row, col).unwrap();
            assert_eq!(cell.hyperlink(), None, "cell({row}, {col})");
        }
        assert!(parser.screen().cell(row, 6).is_none());
    }
}

#[test]
fn rows_that_il_dl_and_sd_push_out_come_back_blank() {
    // (the operation, and the row of the scroll region it leaves blank)
    for (ops, blank) in [
        ("\x1b[2;1H\x1b[L", 1),
        ("\x1b[2;1H\x1b[M", 2),
        ("\x1b[T", 1),
        ("\x1b[2;1H\x1bM", 1),
    ] {
        let mut parser = Parser::new(4, 6, 0);
        // every row is styled and linked, and all but the last are wrapped
        parser.process(b"\x1b]8;;https://example.com/\x1b\\\x1b[31;1;44m");
        parser.process(b"AAAAAABBBBBBCCCCCCDDDDDD");
        parser.process(b"\x1b]8;;\x1b\\\x1b[0m\x1b[2;3r");
        parser.process(ops.as_bytes());
        let screen = parser.screen();
        assert!(!screen.row_wrapped(blank), "{ops:?}");
        for col in 0..6 {
            let cell = screen.cell(blank, col).unwrap();
            assert!(!cell.has_contents(), "{ops:?} cell({blank}, {col})");
            assert_eq!(cell.hyperlink(), None);
            assert_eq!(cell.bgcolor(), Color::Default);
            assert!(!cell.bold());
        }
        assert!(screen.cell(blank, 6).is_none());
    }
}

#[derive(Default)]
struct Recorder {
    /// The type and the length of the data of every OSC 52 copy.
    copies: Vec<(Vec<u8>, usize)>,
    titles: Vec<Vec<u8>>,
    /// The first intermediate, the parameters and the final character of
    /// every unhandled CSI sequence.
    csis: Vec<(Option<u8>, Vec<Vec<u16>>, char)>,
}

impl Callbacks for Recorder {
    fn copy_to_clipboard(&mut self, _: &mut Screen, ty: &[u8], data: &[u8]) {
        self.copies.push((ty.to_vec(), data.len()));
    }

    fn set_window_title(&mut self, _: &mut Screen, title: &[u8]) {
        self.titles.push(title.to_vec());
    }

    fn unhandled_csi(
        &mut self,
        _: &mut Screen,
        i1: Option<u8>,
        _: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let params = params.iter().map(|param| param.to_vec()).collect();
        self.csis.push((i1, params, c));
    }
}

/// The start of an OSC 52 copy with `len` bytes of base64 data, unterminated.
fn osc52(introducer: &[u8], len: usize) -> Vec<u8> {
    let mut bytes = introducer.to_vec();
    bytes.extend_from_slice(b"52;c;");
    bytes.resize(bytes.len() + len, b'A');
    bytes
}

#[test]
fn oversized_osc_strings_are_dropped_without_dispatch() {
    // (introducer, terminator, size of the pieces the output is processed in)
    for (introducer, end, piece) in [
        (&b"\x1b]"[..], &b"\x07"[..], usize::MAX),
        (&b"\x1b]"[..], &b"\x1b\\"[..], 65_539),
        // vte stays in its escape state through DEL, and SUB ends the string
        (&b"\x1b\x7f]"[..], &b"\x1a"[..], 1 << 20),
    ] {
        let mut input = osc52(introducer, MAX_OSC_LEN);
        input.extend_from_slice(end);
        input.extend_from_slice(b"ok\x1b]2;t\x07");
        let mut parser = Parser::new_with_callbacks(3, 20, 0, Recorder::default());
        for chunk in input.chunks(piece) {
            parser.process(chunk);
        }
        assert_eq!(parser.callbacks().copies.len(), 0);
        assert_eq!(parser.screen().contents(), "ok");
        assert_eq!(parser.callbacks().titles, [b"t".to_vec()]);
    }
}

#[test]
fn osc_introducers_follow_vtes_escape_state() {
    // the cap tracks vte's escape state: these are the bytes after an ESC
    // that leave vte waiting for a final byte (so that `]` opens an OSC)
    for (prefix, opens) in [
        (&b"\x1b"[..], true),
        (b"\x1b\x1b", true),
        (b"\x1b\n", true),
        (b"\x1b\x7f", true),
        (b"\x1b\x80", true),
        ("\x1b\u{e9}".as_bytes(), true),
        (b"\x1b\x18", false),
        (b"\x1b\x1a", false),
        (b"\x1b(", false),
        (b"\x1b[", false),
    ] {
        let mut parser = Parser::new_with_callbacks(3, 20, 0, Recorder::default());
        parser.process(prefix);
        parser.process(b"]2;t\x07");
        let titles = parser.callbacks().titles.len();
        assert_eq!(titles, usize::from(opens), "{prefix:?}");
    }
}

#[test]
fn osc_strings_under_the_cap_are_dispatched() {
    let mut input = osc52(b"\x1b]", 1 << 20);
    input.push(7);
    let mut parser = Parser::new_with_callbacks(3, 20, 0, Recorder::default());
    for chunk in input.chunks(4093) {
        parser.process(chunk);
    }
    assert_eq!(parser.callbacks().copies, [(b"c".to_vec(), 1 << 20)]);

    // the introducer and the body may arrive one byte at a time
    for byte in b"\x1b]2;title\x1b\\" {
        parser.process(std::slice::from_ref(byte));
    }
    assert_eq!(parser.callbacks().titles, [b"title".to_vec()]);
}

#[test]
fn unhandled_csi_sequences_keep_their_parameters() {
    let mut parser = Parser::new_with_callbacks(3, 20, 0, Recorder::default());
    parser.process(b"\x1b[>1;2:3;4u\x1b[?25;2026l\x1b[18t\x1b[q");
    // vte keeps the first 32 parameters
    parser.process(format!("\x1b[{}x", ["7"; 40].join(";")).as_bytes());
    assert_eq!(
        parser.callbacks().csis,
        [
            (Some(b'>'), vec![vec![1], vec![2, 3], vec![4]], 'u'),
            (Some(b'?'), vec![vec![25], vec![2026]], 'l'),
            (None, vec![vec![18]], 't'),
            (None, vec![vec![0]], 'q'),
            (None, vec![vec![7]; 32], 'x'),
        ]
    );
}

#[test]
fn visible_rows_follow_the_scrollback_offset_like_cell() {
    let mut parser = Parser::new(4, 10, 100);
    parser.process(b"wrapped-row-text\r\n");
    for line in 0..6 {
        parser.process(format!("line-{line}\r\n").as_bytes());
    }
    // (scrollback offset, the text of the rows in view)
    for (offset, shown) in [
        (0, ["line-3", "line-4", "line-5", ""]),
        (2, ["line-1", "line-2", "line-3", "line-4"]),
        (5, ["wrapped-ro", "w-text", "line-0", "line-1"]),
        (100, ["wrapped-ro", "w-text", "line-0", "line-1"]),
    ] {
        parser.screen_mut().set_scrollback(offset);
        let screen = parser.screen();
        let rows: Vec<_> = screen.visible_rows().collect();
        let text: Vec<String> = rows
            .iter()
            .map(|row| row.cells().map(Cell::contents).collect())
            .collect();
        assert_eq!(text, shown, "offset {offset}");
        assert_eq!(rows[0].wrapped(), offset >= 5);
        for (row, cells) in (0..).zip(&rows) {
            assert_eq!(cells.wrapped(), screen.row_wrapped(row));
            assert_eq!(cells.cells().count(), 10);
            for (col, cell) in (0..).zip(cells.cells()) {
                assert_eq!(Some(cell), screen.cell(row, col), "({row}, {col})");
            }
        }
    }
}

#[test]
fn has_text_agrees_with_contents() {
    // whether the screen shows text, checked against `contents`
    fn shows(parser: &Parser) -> bool {
        let screen = parser.screen();
        let contents = screen.contents();
        let text = contents.chars().any(|c| !c.is_whitespace());
        assert_eq!(screen.has_text(), text, "{contents:?}");
        text
    }
    let mut parser = Parser::new(3, 10, 10);
    assert!(!shows(&parser));
    // blanks are not text, whatever their colour
    parser.process(b"   \t  \r\n\x1b[41m    \x1b[K\x1b[0m");
    assert!(!shows(&parser));
    parser.process("\r\n界".as_bytes());
    assert!(shows(&parser));

    // the alternate screen is honoured both ways
    parser.process(b"\x1b[?1049h");
    assert!(!shows(&parser));
    parser.process(b"alt");
    assert!(shows(&parser));
    parser.process(b"\x1b[2J");
    assert!(!shows(&parser));
    parser.process(b"\x1b[?1049l");
    assert!(shows(&parser));

    // text in the history counts while it is scrolled into view
    parser.process(b"\r\n\r\n\r\n\r\n\r\n\r\n");
    assert!(!shows(&parser));
    parser.screen_mut().set_scrollback(3);
    assert!(!shows(&parser));
    parser.screen_mut().set_scrollback(4);
    assert!(shows(&parser));
}

#[test]
fn height_only_resizes_preserve_wrapped_text() {
    let mut parser = Parser::new(3, 4, 10);
    parser.process(b"abcdef");
    for rows in [4, 2, 5] {
        parser.screen_mut().set_size(rows, 4);
        assert!(parser.screen().row_wrapped(0));
        assert_eq!(parser.screen().contents(), "abcdef");
    }
}

#[test]
fn height_only_resize_preserves_pending_wrap_and_saved_cursor() {
    for save in [false, true] {
        let mut parser = Parser::new(3, 4, 10);
        parser.process(b"abcd");
        if save {
            parser.process(b"\x1b7\r");
        }
        parser.screen_mut().set_size(4, 4);
        if save {
            parser.process(b"\x1b8");
        }
        parser.process(b"e");
        assert_eq!(parser.screen().contents(), "abcde");
        assert!(parser.screen().row_wrapped(0));
    }
}

#[test]
fn history_and_subranges_respect_the_current_viewport() {
    let mut parser = Parser::new(0, 4, 10);
    parser.process(b"abcdef");
    parser.screen_mut().set_scrollback(1);
    assert!(parser.screen().row_wrapped(0));
    parser.screen_mut().set_size(2, 0);
    let screen = parser.screen();
    assert_eq!(screen.size(), (2, 1));
    assert_eq!(screen.rows(0, 10).next().unwrap(), "a");
    assert!(screen.cell(0, 1).is_none());
    assert!(screen.rows_formatted(5, 3).all(|row| row.is_empty()));
    assert!(screen.rows_diff(screen, 5, 3).all(|row| row.is_empty()));
    assert_eq!(screen.contents_between(0, 5, 1, 2), "e");
}

#[test]
fn xterm_direct_sgr_accepts_the_default_colour_space() {
    let mut parser = Parser::new(2, 10, 0);
    parser.process(b"\x1b[38:2::17:34:51;48:2::68:85:102mx");
    let cell = parser.screen().cell(0, 0).unwrap();
    assert_eq!(cell.fgcolor(), Color::Rgb(17, 34, 51));
    assert_eq!(cell.bgcolor(), Color::Rgb(68, 85, 102));
}

#[test]
fn erasing_a_range_clears_wide_glyphs_that_cross_either_edge() {
    let mut parser = Parser::new(2, 6, 0);
    // The right glyph reaches the margin and wraps into the second row.
    parser.process("\x1b[31m界bc界d".as_bytes());
    assert!(parser.screen().row_wrapped(0));
    parser.process(b"\x1b[1;2H\x1b[42m\x1b]8;;https://example.org\x07\x1b[4X");
    let screen = parser.screen();
    for col in 0..6 {
        let cell = screen.cell(0, col).unwrap();
        assert!(!cell.has_contents() && !cell.is_wide() && !cell.is_wide_continuation());
        assert_eq!(cell.hyperlink(), None);
        let expected = if (1..5).contains(&col) {
            Color::Idx(2)
        } else {
            Color::Default
        };
        assert_eq!(cell.bgcolor(), expected);
    }
    assert!(!screen.row_wrapped(0));
    assert_eq!(screen.cell(0, 0).unwrap().fgcolor(), Color::Idx(1));
    assert_eq!(screen.cell(1, 0).unwrap().contents(), "d");
}

#[test]
fn formatted_subrange_erase_preserves_the_rest_of_the_row() {
    let mut parser = Parser::new(2, 6, 0);
    parser.process(b"abcdef");
    let previous = parser.screen().clone();
    parser.process(b"\x1b[3G\x1b[45m\x1b[2X");
    for change in [
        parser.screen().rows_formatted(2, 2).next().unwrap(),
        parser.screen().rows_diff(&previous, 2, 2).next().unwrap(),
    ] {
        let mut display = Parser::new(2, 6, 0);
        display.process(b"abcdef\x1b[3G");
        display.process(&change);
        assert_eq!(display.screen().contents(), "ab  ef");
        assert_eq!(
            display.screen().cell(0, 3).unwrap().bgcolor(),
            Color::Idx(5)
        );
    }
}

#[test]
fn formatting_a_subrange_clips_half_a_wide_character() {
    let mut parser = Parser::new(2, 5, 3);
    let before = parser.screen().clone();
    parser.process("ab界".as_bytes());
    assert_eq!(parser.screen().rows(0, 3).next().unwrap(), "ab");
    for change in [
        parser.screen().rows_formatted(0, 3).next().unwrap(),
        parser.screen().rows_diff(&before, 0, 3).next().unwrap(),
    ] {
        let mut replay = Parser::new(2, 5, 0);
        replay.process(b"   X\r");
        replay.process(&change);
        assert_eq!(replay.screen().contents(), "ab X");
    }
}

#[test]
fn subrange_diffs_include_cells_revealed_by_resizing() {
    let mut parser = Parser::new(2, 3, 0);
    parser.process(b"ab");
    let before = parser.screen().clone();
    parser.screen_mut().set_size(3, 6);
    parser.process(b"\x1b[1;5Hx\x1b[3;5Hy");

    let mut replay = Parser::new(2, 3, 0);
    replay.process(&before.contents_formatted());
    replay.screen_mut().set_size(3, 6);
    for (row, update) in parser.screen().rows_diff(&before, 3, 3).enumerate() {
        replay.process(format!("\x1b[{};4H", row + 1).as_bytes());
        replay.process(&update);
    }
    assert_eq!(replay.screen().contents(), parser.screen().contents());
}

#[test]
fn disabled_autowrap_overwrites_the_margin_and_restores_with_the_cursor() {
    let mut parser = Parser::new(3, 4, 0);
    parser.process(b"\x1b[?7labcde");
    assert_eq!(parser.screen().contents(), "abce");
    assert!(!parser.screen().row_wrapped(0));
    parser.process(b"\x1b7\x1b[?7h\x1b8f");
    assert_eq!(parser.screen().contents(), "abcf");
    parser.process(b"\x1b[?7hg");
    assert_eq!(parser.screen().contents(), "abcfg");
    assert!(parser.screen().row_wrapped(0));
    parser.process(b"\x1bcabcde");
    assert_eq!(parser.screen().contents(), "abcde");
    assert!(parser.screen().row_wrapped(0));
}

#[test]
fn disabled_autowrap_keeps_wide_characters_inside_the_grid() {
    let mut parser = Parser::new(2, 4, 0);
    parser.process("\x1b[?7lab界x".as_bytes());
    assert_eq!(parser.screen().cell(0, 2).unwrap().contents(), "");
    assert_eq!(parser.screen().cell(0, 3).unwrap().contents(), "x");
    parser.process("界".as_bytes());
    assert_eq!(parser.screen().cell(1, 0).unwrap().contents(), "");
}

#[test]
fn inserted_deleted_and_scrolled_blanks_keep_the_erase_background_without_links() {
    for (sequence, row, col) in [
        ("\x1b[H\x1b[@", 0, 0),
        ("\x1b[H\x1b[P", 0, 3),
        ("\x1b[H\x1b[L", 0, 0),
        ("\x1b[H\x1b[M", 2, 0),
        ("\x1b[S", 2, 0),
        ("\x1b[T", 0, 0),
        ("\x1b[3;1H\n", 2, 0),
        ("\x1b[H\x1bM", 0, 0),
        ("\x1b[3;4Hxy", 2, 1),
    ] {
        for history in [0, 10] {
            let mut parser = Parser::new(3, 4, history);
            parser.process(b"\x1b[44m\x1b[2J\x1b]8;;https://example.com\x1b\\");
            parser.process(sequence.as_bytes());
            let cell = parser.screen().cell(row, col).unwrap();
            assert_eq!(cell.bgcolor(), Color::Idx(4), "{sequence:?}");
            assert!(cell.hyperlink().is_none(), "{sequence:?}");
        }
    }
}
