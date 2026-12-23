//! Comprehensive verification for GitHub Issue #12 (Phases 1–5):
//! modern & non-standard terminal-over-SSH extensions.

use rsh::client::filter_output;
use rsh::config::Config;
use rsh::proto::{Reader, Writer};
use rsh::terminal::Terminal;
use rsh::terminal_ext::{
    is_notification_osc, parse_decrpm, unwrap_mux_dcs, GraphicProtocol, MAX_GRAPHICS_BYTES,
    MAX_IMAGES, MAX_OSC52_BYTES, MAX_PLACEMENTS,
};

/// Minimal valid 16x32 PNG encoded in base64 for dimension-sniffing tests.
fn sample_png_base64(width: u32, height: u32) -> String {
    let mut raw = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    raw.extend_from_slice(&13u32.to_be_bytes());
    raw.extend_from_slice(b"IHDR");
    raw.extend_from_slice(&width.to_be_bytes());
    raw.extend_from_slice(&height.to_be_bytes());
    raw.extend_from_slice(&[8, 6, 0, 0, 0]); // bit depth, color type, etc.
    raw.extend_from_slice(&[0u8; 4]); // CRC placeholder
    base64_encode(&raw)
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((triple >> 6) & 0x3f) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(triple & 0x3f) as usize] as char } else { '=' });
    }
    out
}

// ============================================================================
// Phase 1: Stateful OSC Lifecycle, Clean Detach/Reattach, Notifications, OSC 52
// ============================================================================

#[test]
fn phase1_osc_9_4_progress_bar_lifecycle_and_reset() {
    let mut t = Terminal::with_size(80, 24);
    // Clean terminal emits no progress bar reset.
    assert!(!String::from_utf8_lossy(&t.reset_sequence()).contains("\x1b]9;4;0\x07"));

    t.feed(b"\x1b]9;4;1;45\x07");
    assert_eq!(t.side_state().progress, Some((1, 45)));

    // Reattach render restores active progress bar.
    let rendered = String::from_utf8_lossy(&t.render(0)).into_owned();
    assert!(rendered.contains("\x1b]9;4;1;45\x07"), "render missing progress bar: {rendered:?}");

    // Detach reset clears active progress bar so local terminal is never stuck.
    let reset = String::from_utf8_lossy(&t.reset_sequence()).into_owned();
    assert!(reset.contains("\x1b]9;4;0\x07"), "reset missing OSC 9;4;0: {reset:?}");

    // Clearing progress bar (`state = 0`) removes state cleanly.
    t.feed(b"\x1b]9;4;0\x07");
    assert_eq!(t.side_state().progress, None);
    assert!(!String::from_utf8_lossy(&t.render(0)).contains("\x1b]9;4;"));
    assert!(!String::from_utf8_lossy(&t.reset_sequence()).contains("\x1b]9;4;0\x07"));
}

#[test]
fn phase1_cwd_pointer_palette_dynamic_colors_and_iterm2_restore_and_reset() {
    let mut t = Terminal::with_size(80, 24);
    t.feed(
        b"\x1b]7;file://host/home/dev/proj\x07\
          \x1b]22;pointer\x07\
          \x1b]4;1;rgb:ff/00/00\x07\
          \x1b]10;#112233\x07\
          \x1b]11;#000000\x07\
          \x1b]12;#ffffff\x07\
          \x1b]1337;SetBadgeFormat=YmFkZ2U=\x07\
          \x1b]1337;SetUserVar=role=ZGV2\x07",
    );

    assert_eq!(t.side_state().cwd.as_deref(), Some("file://host/home/dev/proj"));
    assert_eq!(t.side_state().pointer_shape.as_deref(), Some("pointer"));
    assert_eq!(t.side_state().palette.get(&1).map(String::as_str), Some("rgb:ff/00/00"));
    assert_eq!(t.side_state().dynamic_colors[0].as_deref(), Some("#112233"));
    assert_eq!(t.side_state().dynamic_colors[1].as_deref(), Some("#000000"));
    assert_eq!(t.side_state().dynamic_colors[2].as_deref(), Some("#ffffff"));
    assert_eq!(t.side_state().iterm_badge.as_deref(), Some("YmFkZ2U="));
    assert_eq!(t.side_state().iterm_user_vars.get("role").map(String::as_str), Some("ZGV2"));

    // Queries (`?`) must NOT overwrite stored state.
    t.feed(b"\x1b]10;?\x07\x1b]11;?\x07\x1b]4;1;?\x07");
    assert_eq!(t.side_state().dynamic_colors[0].as_deref(), Some("#112233"));
    assert_eq!(t.side_state().palette.get(&1).map(String::as_str), Some("rgb:ff/00/00"));

    // Render restores every active side state.
    let rendered = String::from_utf8_lossy(&t.render(0)).into_owned();
    assert!(rendered.contains("\x1b]7;file://host/home/dev/proj\x1b\\"));
    assert!(rendered.contains("\x1b]22;pointer\x1b\\"));
    assert!(rendered.contains("\x1b]4;1;rgb:ff/00/00\x1b\\"));
    assert!(rendered.contains("\x1b]10;#112233\x1b\\"));
    assert!(rendered.contains("\x1b]11;#000000\x1b\\"));
    assert!(rendered.contains("\x1b]12;#ffffff\x1b\\"));
    assert!(rendered.contains("\x1b]1337;SetBadgeFormat=YmFkZ2U=\x07"));
    assert!(rendered.contains("\x1b]1337;SetUserVar=role=ZGV2\x07"));

    // Reset sequence clears every dirty side state on detach/exit.
    let reset = String::from_utf8_lossy(&t.reset_sequence()).into_owned();
    assert!(reset.contains("\x1b]22;\x1b\\"));
    assert!(reset.contains("\x1b]104\x1b\\"));
    assert!(reset.contains("\x1b]110\x1b\\"));
    assert!(reset.contains("\x1b]111\x1b\\"));
    assert!(reset.contains("\x1b]112\x1b\\"));
    assert!(reset.contains("\x1b]1337;SetBadgeFormat=\x07"));
    assert!(reset.contains("\x1b]1337;SetUserVar=role=\x07"));

    // Explicit resets (`OSC 104`, `110`, `9;9`, `1337;CurrentDir`) update state cleanly.
    t.feed(b"\x1b]104;1\x07\x1b]110\x07\x1b]9;9;/tmp/other\x07");
    assert!(!t.side_state().palette.contains_key(&1));
    assert!(t.side_state().dynamic_colors[0].is_none());
    assert_eq!(t.side_state().cwd.as_deref(), Some("/tmp/other"));
}

#[test]
fn phase1_notifications_filter_and_config_parsing() {
    assert!(is_notification_osc(b"9;Build finished"));
    assert!(!is_notification_osc(b"9;4;1;50"));
    assert!(!is_notification_osc(b"9;9;/tmp"));
    assert!(is_notification_osc(b"777;notify;Title;Body"));
    assert!(is_notification_osc(b"99;i=1:d=0;Hello"));
    assert!(is_notification_osc(b"1337;RequestAttention=yes"));
    assert!(!is_notification_osc(b"1337;CurrentDir=/tmp"));

    let stream = b"A\x1b]9;alert\x07B\x1b]9;4;1;80\x07C\x1b]9;9;/tmp\x07D\x1b]777;notify;T;M\x07E\x1b]99;i=1;Hi\x1b\\F\x1b]1337;RequestAttention=fireworks\x07G";
    // Enabled: everything passes through.
    assert_eq!(&*filter_output(stream, false, true), stream);
    // Disabled: notifications stripped while OSC 9;4 progress bar & OSC 9;9 CWD stay intact.
    assert_eq!(
        &*filter_output(stream, false, false),
        b"AB\x1b]9;4;1;80\x07C\x1b]9;9;/tmp\x07DEFG"
    );

    // Config YAML parsing.
    assert!(Config::default().notifications);
    assert!(!Config::parse("notifications: false\n").unwrap().notifications);
    assert!(Config::parse("notifications: true\n").unwrap().notifications);
    assert!(Config::parse("notifications: maybe\n").is_err());
    assert!(Config::parse("notifications: true\nnotifications: false\n").is_err());
}

#[test]
fn phase1_large_osc52_above_256kib_and_hostile_cap() {
    let mut t = Terminal::with_size(80, 24);
    // 512 KiB OSC 52 payload (2x old 256 KiB MAX_SEQUENCE).
    let payload = "A".repeat(512 * 1024);
    let mut seq = format!("BEFORE\x1b]52;c;{payload}\x07AFTER").into_bytes();
    let cut = t.feed_to_ground(&seq);
    assert_eq!(cut, seq.len());
    assert!(t.at_ground());
    assert!(t.screen_line(0).starts_with("BEFOREAFTER"));
    // Client output filter allows large OSC 52 writes while still blocking `?` reads.
    assert_eq!(&*filter_output(&seq, false, true), &seq);
    assert_eq!(&*filter_output(b"X\x1b]52;c;?\x07Y", false, true), b"XY");

    // Hostile payload exceeding MAX_OSC52_BYTES (4 MiB) is cancelled without breaking recovery.
    seq.clear();
    seq.extend_from_slice(b"\x1b]52;c;");
    seq.resize(seq.len() + MAX_OSC52_BYTES + 1024, b'B');
    seq.extend_from_slice(b"\x07\x1b[2;1HRECOVERED");
    let cut = t.feed_to_ground(&seq);
    assert_eq!(cut, seq.len());
    assert!(t.at_ground());
    assert!(t.screen_line(1).starts_with("RECOVERED"));
}

#[test]
fn phase1_rshup5_handoff_preserves_all_extension_state() {
    let mut src = Terminal::with_size(80, 24);
    src.set_cell_px((8, 16));
    let png = sample_png_base64(32, 32);
    src.feed(b"\x1b]9;4;2;77\x07\x1b]7;file://box/app\x07\x1b]22;text\x07\x1b]4;2;rgb:00/ff/00\x07");
    src.feed(b"\x1b[3;1H\x1b]133;A\x07$ \x1b]133;B\x07ls\x1b]133;C\x07\r\n");
    src.feed(format!("\x1b[5;2H\x1b_Ga=T,f=100,i=9,c=4,r=2;{png}\x1b\\").as_bytes());
    src.feed(b"\x1b[8;3H\x1b]66;s=2;BIG\x1b\\");

    let mut w = Writer::new();
    src.save_ext_state(&mut w);
    let blob = w.finish();

    let mut dst = Terminal::with_size(80, 24);
    let mut r = Reader::new(&blob);
    assert!(dst.load_ext_state(&mut r).is_some());
    assert_eq!(dst.side_state(), src.side_state());
    assert_eq!(dst.prompt_marks().visible.len(), src.prompt_marks().visible.len());
    assert_eq!(dst.graphics().images.len(), src.graphics().images.len());
    assert_eq!(dst.graphics().placements.len(), src.graphics().placements.len());
    assert_eq!(dst.sized_text().spans.len(), src.sized_text().spans.len());

    let restored = String::from_utf8_lossy(&dst.render(0)).into_owned();
    assert!(restored.contains("\x1b]9;4;2;77\x07"));
    assert!(restored.contains("\x1b]7;file://box/app\x1b\\"));
    assert!(restored.contains("\x1b[3;1H\x1b]133;A\x07"));
    assert!(restored.contains("\x1b_Ga=t,"));
    assert!(restored.contains("\x1b[8;3H\x1b]66;s=2;BIG\x1b\\"));
}

// ============================================================================
// Phase 2: DECRQM, Modern Modes, Mux DCS Passthrough, Split-Pane Detection
// ============================================================================

#[test]
fn phase2_decrqm_accurate_replies_and_modern_mode_lifecycle() {
    let mut t = Terminal::with_size(80, 24);
    t.capture_events();
    // Query when modes are reset -> status 2 (reset).
    t.feed(b"\x1b[?2026$p\x1b[?2027$p\x1b[?2031$p\x1b[?2048$p\x1b[?1007$p\x1b[?1016$p");
    let ev = t.take_events();
    let replies: Vec<String> = ev
        .into_iter()
        .filter_map(|e| match e {
            alacritty_terminal::event::Event::PtyWrite(s) => Some(s),
            _ => None,
        })
        .collect();
    assert_eq!(
        replies,
        vec![
            "\x1b[?2026;2$y",
            "\x1b[?2027;2$y",
            "\x1b[?2031;2$y",
            "\x1b[?2048;2$y",
            "\x1b[?1007;2$y",
            "\x1b[?1016;2$y",
        ]
    );
    assert_eq!(parse_decrpm(b"\x1b[?69;2$y"), Some((69, 2)));
    assert_eq!(parse_decrpm(b"\x1b[?2048;1$y"), Some((2048, 1)));

    // Enable modern modes and query again -> status 1 (set).
    t.feed(
        b"\x1b[?2026h\x1b[?2027h\x1b[?2031h\x1b[?2048h\x1b[?1007h\x1b[?1016h\
          \x1b[?2026$p\x1b[?2027$p\x1b[?2031$p\x1b[?2048$p\x1b[?1007$p\x1b[?1016$p\x1b[?2026l",
    );
    let ev2 = t.take_events();
    let replies2: Vec<String> = ev2
        .into_iter()
        .filter_map(|e| match e {
            alacritty_terminal::event::Event::PtyWrite(s) => Some(s),
            _ => None,
        })
        .collect();
    assert_eq!(
        replies2,
        vec![
            "\x1b[?2026;1$y",
            "\x1b[?2027;1$y",
            "\x1b[?2031;1$y",
            "\x1b[?2048;1$y",
            "\x1b[?1007;1$y",
            "\x1b[?1016;1$y",
        ]
    );

    assert!(t.mode_enabled(2027));
    assert!(t.mode_enabled(2031));
    assert!(t.mode_enabled(2048));
    let rendered = String::from_utf8_lossy(&t.render(0)).into_owned();
    assert!(rendered.contains("\x1b[?2027h"));
    assert!(rendered.contains("\x1b[?2031h"));
    assert!(rendered.contains("\x1b[?2048h"));

    let reset = String::from_utf8_lossy(&t.reset_sequence()).into_owned();
    assert!(reset.contains("\x1b[?2027l"));
    assert!(reset.contains("\x1b[?2031l"));
    assert!(reset.contains("\x1b[?2048l"));
}

#[test]
fn phase2_mux_dcs_passthrough_unwraps_tmux_and_screen() {
    assert_eq!(
        unwrap_mux_dcs(b"tmux;\x1b\x1b]9;4;1;50\x07"),
        Some(b"\x1b]9;4;1;50\x07".to_vec())
    );
    assert_eq!(
        unwrap_mux_dcs(b"\x1b\x1b]22;wait\x07"),
        Some(b"\x1b]22;wait\x07".to_vec())
    );

    let mut t = Terminal::with_size(80, 24);
    // Feed byte-by-byte to ensure split tmux DCS passthrough works cleanly.
    let tmux_progress = b"\x1bPtmux;\x1b\x1b]9;4;1;75\x07\x1b\\";
    for &b in tmux_progress {
        t.feed(&[b]);
    }
    assert_eq!(t.side_state().progress, Some((1, 75)));

    // Nested Kitty Graphics inside tmux passthrough (with escaped inner ST `\x1b\x1b\\`).
    let png = sample_png_base64(16, 16);
    let tmux_kitty = format!("\x1bPtmux;\x1b\x1b_Ga=T,f=100,i=11,c=2,r=1;{png}\x1b\x1b\\\x1b\\");
    t.feed(tmux_kitty.as_bytes());
    assert_eq!(t.graphics().images.len(), 1);
    assert_eq!(t.graphics().placements.len(), 1);

    // GNU screen passthrough (`DCS \x1b\x1b... ST`).
    t.feed(b"\x1bP\x1b\x1b]22;crosshair\x07\x1b\\");
    assert_eq!(t.side_state().pointer_shape.as_deref(), Some("crosshair"));
}

// ============================================================================
// Phase 3: Position-Anchored Shell Integration (OSC 133 / OSC 633)
// ============================================================================

#[test]
fn phase3_osc133_and_osc633_anchored_coordinates_scroll_and_alt_screen() {
    let mut t = Terminal::with_history(80, 6, 100);
    t.feed(b"\x1b[2;1H\x1b]133;A\x07$ \x1b]133;B\x07echo hi\x1b]133;C\x07\r\nhi\r\n\x1b]133;D;0\x07\x1b]633;A\x07$ ");
    assert!(t.prompt_marks().visible.len() >= 4);

    // Render emits marks at exact (row, col), NOT dumped at row 1 col 1 prologue.
    let rendered = String::from_utf8_lossy(&t.render(0)).into_owned();
    assert!(rendered.contains("\x1b[2;1H\x1b]133;A\x07"), "A mark wrong coord: {rendered:?}");
    assert!(rendered.contains("\x1b[2;3H\x1b]133;B\x07"), "B mark wrong coord: {rendered:?}");
    assert!(rendered.contains("\x1b[4;1H\x1b]133;D;0\x07"), "D mark wrong coord: {rendered:?}");
    assert!(rendered.contains("\x1b[4;1H\x1b]633;A\x07"), "633 mark wrong coord: {rendered:?}");

    // Push marks into scrollback by printing 5 more lines.
    t.feed(b"\r\nL1\r\nL2\r\nL3\r\nL4\r\nL5");
    assert!(!t.prompt_marks().history.is_empty(), "scrolled marks must move into history");

    // Scrolling up into history restores the scrolled-off marks in `render_view()`.
    t.scroll_display(3);
    let view = String::from_utf8_lossy(&t.render_view()).into_owned();
    assert!(view.contains("\x1b]133;A\x07"), "history mark missing in scrolled view: {view:?}");
    t.scroll_display(-3);

    // Entering alternate screen (e.g. vim) and clearing it must NOT wipe primary screen marks.
    let before_count = t.prompt_marks().visible.len();
    t.feed(b"\x1b[?1049h\x1b[2Jalt content\x1b[?1049l");
    assert_eq!(t.prompt_marks().visible.len(), before_count);
}

// ============================================================================
// Phase 4: Inline Graphics (Kitty Graphics, Sixel, iTerm2)
// ============================================================================

#[test]
fn phase4_kitty_graphics_chunked_place_delete_scroll_and_overwrite() {
    let mut t = Terminal::with_size(80, 24);
    t.set_cell_px((8, 16));
    let png = sample_png_base64(32, 32);
    let mid = png.len() / 2;

    // 1. Chunked transmit+place (`m=1` then `m=0`), default cursor advance (`C != 1`).
    t.feed(format!("\x1b[3;5H\x1b_Ga=T,f=100,i=1,c=4,r=2,m=1;{}\x1b\\", &png[..mid]).as_bytes());
    assert_eq!(t.graphics().images.len(), 0, "must wait for final chunk m=0");
    t.feed(format!("\x1b_Gm=0;{}\x1b\\", &png[mid..]).as_bytes());
    assert_eq!(t.graphics().images.len(), 1);
    assert_eq!(t.graphics().placements.len(), 1);
    // Cursor advanced by `r-1 = 1` row down and `c = 4` cols right from (2, 4) -> (3, 8).
    assert_eq!(t.cursor(), (3, 8));

    // Reattach render re-transmits image definition and emits placement at (row 3, col 5).
    let rendered = String::from_utf8_lossy(&t.render(0)).into_owned();
    assert!(rendered.contains("\x1b_Ga=t,"));
    assert!(rendered.contains("\x1b[3;5H\x1b_Ga=p,i=1,"));
    // Detach reset deletes all Kitty images cleanly.
    assert!(String::from_utf8_lossy(&t.reset_sequence()).contains("\x1b_Ga=d,d=A,q=2\x1b\\"));

    // 2. Query (`a=q`) is forwarded without storing an image.
    t.feed(b"\x1b_Gi=99,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\");
    assert_eq!(t.graphics().images.len(), 1);

    // 3. Unicode Placeholder mode (`U=1`): image transmitted and kept even without direct placement.
    t.feed(format!("\x1b_Ga=T,U=1,f=100,i=2,c=3,r=2;{png}\x1b\\").as_bytes());
    assert_eq!(t.graphics().images.len(), 2);
    assert_eq!(t.graphics().placements.len(), 1, "U=1 uses cell grid instead of direct placement");

    // 4. Scroll up shifts direct placement row up by 1 (row 2 -> row 1).
    t.feed(b"\x1b[1S");
    let shifted = String::from_utf8_lossy(&t.render(0)).into_owned();
    assert!(shifted.contains("\x1b[2;5H\x1b_Ga=p,i=1,"), "placement did not shift up: {shifted:?}");

    // 5. Overwriting a cell inside a z>=0 placement invalidates it; z<0 background placement survives.
    t.feed(b"\x1b[2;5HX");
    assert_eq!(t.graphics().placements.len(), 0, "overwritten z>=0 placement must invalidate");

    t.feed(format!("\x1b[5;1H\x1b_Ga=T,f=100,i=3,c=4,r=2,z=-1,C=1;{png}\x1b\\").as_bytes());
    assert_eq!(t.cursor(), (4, 0), "C=1 must not move cursor");
    t.feed(b"\x1b[5;1HOVERLAY");
    assert_eq!(t.graphics().placements.len(), 1, "z<0 background placement survives text overlay");

    // 6. Delete by ID (`a=d,d=i,i=3`) and delete all (`a=d,d=A`).
    t.feed(b"\x1b_Ga=d,d=i,i=3\x1b\\");
    assert_eq!(t.graphics().placements.len(), 0);
    t.feed(b"\x1b_Ga=d,d=A\x1b\\");
    assert_eq!(t.graphics().images.len(), 0);
}

#[test]
fn phase4_sixel_and_iterm2_dimensions_placement_overwrite_and_restore() {
    let mut t = Terminal::with_size(80, 24);
    t.set_cell_px((8, 16));

    // Sixel with raster attributes (`"1;1;40;32` -> 5 cols x 2 rows at 8x16 px).
    t.feed(b"\x1b[4;3H\x1bPq\"1;1;40;32#0;2;100;0;0#0!40~-!40~\x1b\\");
    assert_eq!(t.graphics().images.len(), 1);
    assert_eq!(t.graphics().placements.len(), 1);
    let rendered = String::from_utf8_lossy(&t.render(0)).into_owned();
    assert!(rendered.contains("\x1b[4;3H\x1bPq\"1;1;40;32"));

    // iTerm2 inline image with > 256 KiB base64 payload (320 KiB) & real PNG header.
    let mut big_png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    big_png.extend_from_slice(&13u32.to_be_bytes());
    big_png.extend_from_slice(b"IHDR");
    big_png.extend_from_slice(&64u32.to_be_bytes());
    big_png.extend_from_slice(&48u32.to_be_bytes());
    big_png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    big_png.resize(240 * 1024, 0x42);
    let b64 = base64_encode(&big_png); // ~320 KiB > 256 KiB MAX_SEQUENCE
    assert!(b64.len() > 256 * 1024);
    t.feed(format!("\x1b[10;2H\x1b]1337;File=inline=1;size={}:{b64}\x07", big_png.len()).as_bytes());
    assert_eq!(t.graphics().images.len(), 2);
    assert_eq!(t.graphics().placements.len(), 2);
    let rendered2 = String::from_utf8_lossy(&t.render(0)).into_owned();
    assert!(rendered2.contains("\x1b[10;2H\x1b]1337;File=inline=1;"));

    // Overwriting the Sixel placement invalidates only the Sixel placement.
    t.feed(b"\x1b[4;3HOVER");
    assert_eq!(t.graphics().placements.len(), 1);
}

#[test]
fn phase4_hostile_graphics_flood_is_bounded_by_lru() {
    let mut t = Terminal::with_size(80, 24);
    let big_chunk = "A".repeat(1024 * 1024); // 1 MiB base64 per image
    for i in 1u32..=60 {
        let seq = format!("\x1b[1;1H\x1b_Ga=T,f=100,i={i},c=4,r=2;{big_chunk}\x1b\\");
        t.feed(seq.as_bytes());
    }
    assert!(
        t.graphics().total_bytes() <= MAX_GRAPHICS_BYTES,
        "LRU failed to bound graphics memory: {} > {}",
        t.graphics().total_bytes(),
        MAX_GRAPHICS_BYTES
    );
    assert!(
        t.graphics().pending_bytes() <= MAX_GRAPHICS_BYTES,
        "pending graphics queue exceeded bound: {} > {}",
        t.graphics().pending_bytes(),
        MAX_GRAPHICS_BYTES
    );
    assert!(t.graphics().images.len() <= MAX_IMAGES);
    assert!(t.graphics().placements.len() <= MAX_PLACEMENTS);
}

// ============================================================================
// Phase 5: Kitty Text Sizing (OSC 66) & Mixed-Stream Property Verification
// ============================================================================

#[test]
fn phase5_osc66_text_sizing_anchoring_scroll_overwrite_and_restore() {
    let mut t = Terminal::with_size(80, 24);
    t.feed(b"\x1b[4;5H\x1b]66;s=2;Hi\x1b\\");
    assert_eq!(t.sized_text().spans.len(), 1);
    // "Hi" (2 cells) * scale 2 = 4 cols advance from col 4 -> col 8.
    assert_eq!(t.cursor(), (3, 8));

    let rendered = String::from_utf8_lossy(&t.render(0)).into_owned();
    assert!(rendered.contains("\x1b[4;5H\x1b]66;s=2;Hi\x1b\\"));

    // Scroll up by 1 shifts row 3 -> row 2.
    t.feed(b"\x1b[1S");
    let shifted = String::from_utf8_lossy(&t.render(0)).into_owned();
    assert!(shifted.contains("\x1b[3;5H\x1b]66;s=2;Hi\x1b\\"), "OSC 66 did not shift: {shifted:?}");

    // Overwriting a cell inside the span invalidates it.
    t.feed(b"\x1b[3;6HX");
    assert!(t.sized_text().is_empty());
}

#[test]
fn phase5_property_random_mixed_extension_stream_invariants() {
    // Deterministic xorshift64 PRNG so failures are 100% reproducible.
    let mut seed: u64 = 0x5EED_C0DE_1234_5678;
    let mut next = || -> u64 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };

    let mut t = Terminal::with_history(60, 16, 200);
    t.set_cell_px((8, 16));
    let png = sample_png_base64(16, 16);

    for step in 0..1000 {
        let pick = next() % 18;
        let chunk: Vec<u8> = match pick {
            0..=3 => format!("line{step}\r\n").into_bytes(),
            4 => format!("\x1b]9;4;{};{}\x07", (next() % 5), (next() % 101)).into_bytes(),
            5 => format!("\x1b]7;file://h/dir/{step}\x07").into_bytes(),
            6 => b"\x1b]22;pointer\x07".to_vec(),
            7 => format!("\x1b]4;{};rgb:12/34/56\x07", next() % 16).into_bytes(),
            8 => b"\x1b]133;A\x07$ \x1b]133;B\x07cmd\x1b]133;C\x07\r\n".to_vec(),
            9 => format!("\x1b_Ga=T,f=100,i={},c=2,r=1;{png}\x1b\\", (next() % 16) + 1).into_bytes(),
            10 => b"\x1b_Ga=d,d=a\x1b\\".to_vec(),
            11 => b"\x1bPq\"1;1;16;16#0!16~\x1b\\".to_vec(),
            12 => format!("\x1b]1337;File=inline=1:{png}\x07").into_bytes(),
            13 => b"\x1b]66;s=2;AB\x1b\\".to_vec(),
            14 => b"\x1bPtmux;\x1b\x1b]9;4;1;33\x07\x1b\\".to_vec(),
            15 => b"\x1b[?2027h\x1b[?2031h\x1b[?2048h".to_vec(),
            16 => b"\x1b[?1049hALT\x1b[2J\x1b[?1049l".to_vec(),
            _ => b"\x1b]9;4;1;99\x18ABORTED".to_vec(), // CAN abort mid-OSC
        };
        // Split every third chunk mid-sequence to stress streaming boundaries.
        if step % 3 == 0 && chunk.len() > 4 {
            let cut = (next() as usize % (chunk.len() - 1)) + 1;
            t.feed(&chunk[..cut]);
            t.feed(&chunk[cut..]);
        } else {
            t.feed(&chunk);
        }
        assert!(t.graphics().total_bytes() <= MAX_GRAPHICS_BYTES);
        assert!(t.graphics().images.len() <= MAX_IMAGES);
        assert!(t.graphics().placements.len() <= MAX_PLACEMENTS);
    }

    // Round-trip via render(0) must reproduce the exact cell grid without panicking.
    let rendered = t.render(0);
    let mut replay = Terminal::with_size(60, 16);
    replay.feed(&rendered);
    assert!(t.same_screen(&replay), "rendered screen with extensions must round-trip cleanly");

    // Reset sequence applied to a fresh mirror of `rendered` must leave zero leaked side state or modern modes.
    let reset = t.reset_sequence();
    replay.feed(&reset);
    assert_eq!(replay.side_state().progress, None, "progress bar leaked after reset");
    assert_eq!(replay.side_state().pointer_shape, None, "pointer shape leaked after reset");
    assert!(replay.side_state().palette.is_empty(), "palette leaked after reset");
    assert!(replay.side_state().dynamic_colors.iter().all(Option::is_none), "dynamic colors leaked");
    assert!(replay.side_state().iterm_badge.is_none(), "iterm badge leaked after reset");
    assert!(!replay.mode_enabled(2027));
    assert!(!replay.mode_enabled(2031));
    assert!(!replay.mode_enabled(2048));
    assert_eq!(
        replay
            .graphics()
            .images
            .values()
            .filter(|img| img.protocol == GraphicProtocol::Kitty)
            .count(),
        0,
        "Kitty images leaked after reset"
    );
}

#[test]
fn reviewer_regression_prompt_marks_scrollback_origin_mode_and_wrap_il_dl() {
    // 1. Prompt mark on row 0 scrolls into history; subsequent lines must keep
    //    `history_lines` advancing even after `visible` is empty.
    let mut t = Terminal::with_history(40, 6, 100);
    t.feed(b"\x1b[1;1H\x1b]133;A\x07ROW0\r\n");
    for i in 1..=10 {
        t.feed(format!("LINE{i}\r\n").as_bytes());
    }
    assert!(t.prompt_marks().visible.is_empty());
    assert_eq!(t.prompt_marks().history.len(), 1);
    t.scroll_display(1);
    let view1 = String::from_utf8_lossy(&t.render_view()).into_owned();
    assert!(
        !view1.contains("\x1b[1;1H\x1b]133;A\x07"),
        "stale history mark must not appear at offset=1 after 10 lines: {view1:?}"
    );
    t.scroll_display(-1);

    // 2. Origin mode (`?6h`) + scroll region must NOT misplace anchored marks/OSC 66 in `render(0)`.
    let mut t2 = Terminal::with_size(40, 10);
    t2.feed(b"\x1b[3;8r\x1b[?6h\x1b[1;1H\x1b]133;A\x07$ \x1b]66;s=2;OK\x1b\\");
    let rendered = String::from_utf8_lossy(&t2.render(0)).into_owned();
    let mark_pos = rendered.find("\x1b[3;1H\x1b]133;A\x07").expect("mark at abs row 3");
    let decom_pos = rendered.find("\x1b[?6h").expect("origin mode restored");
    assert!(mark_pos < decom_pos, "anchored extensions must emit before ?6h: {rendered:?}");

    // 3. `CSI 1 L` (IL) and `CSI 1 M` (DL) shift anchored marks accurately.
    let mut t3 = Terminal::with_size(40, 8);
    t3.feed(b"\x1b[3;1H\x1b]133;A\x07");
    t3.feed(b"\x1b[2;1H\x1b[1L"); // insert blank line at row 1 shifts row 2 -> row 3
    assert_eq!(t3.prompt_marks().visible[0].row, 3);
    t3.feed(b"\x1b[2;1H\x1b[1M"); // delete line at row 1 shifts row 3 -> row 2
    assert_eq!(t3.prompt_marks().visible[0].row, 2);
}

#[test]
fn reviewer_regression_kitty_u1_quiet_restore_and_alt_screen_rshup5() {
    let mut t = Terminal::with_size(80, 24);
    let png = sample_png_base64(16, 16);

    // Combined `a=T,U=1` + two-step `a=t` followed by `a=p,U=1`.
    t.feed(format!("\x1b_Ga=T,U=1,f=100,i=42,c=4,r=2;{png}\x1b\\").as_bytes());
    t.feed(format!("\x1b_Ga=t,f=100,i=43;{png}\x1b\\").as_bytes());
    t.feed(b"\x1b_Ga=p,i=43,U=1,c=3,r=2\x1b\\");
    assert_eq!(t.graphics().virtual_placements.len(), 2);

    // Restore re-emits BOTH `a=t` and `a=p,...,U=1,q=2` (silent `q=2`, zero unsolicited OKs).
    let restored = String::from_utf8_lossy(&t.render(0)).into_owned();
    assert!(restored.contains("\x1b_Ga=t,i=42,q=2"), "missing quiet transmit 42: {restored:?}");
    assert!(restored.contains("\x1b_Ga=p,i=42,c=4,r=2,U=1,q=2\x1b\\"), "missing virtual placement 42: {restored:?}");
    assert!(restored.contains("\x1b_Ga=t,i=43,q=2"), "missing quiet transmit 43: {restored:?}");
    assert!(restored.contains("\x1b_Ga=p,i=43,U=1,c=3,r=2,q=2\x1b\\"), "missing virtual placement 43: {restored:?}");

    // Primary mark + enter alt screen -> new alt mark has strictly greater `seq_id`,
    // and RSHUP5 handoff while in alt screen preserves primary screen marks!
    t.feed(b"\x1b[2;1H\x1b]133;A\x07");
    let primary_seq = t.prompt_marks().latest_seq();
    t.feed(b"\x1b[?1049h\x1b[1;1H\x1b]133;A\x07");
    assert!(t.prompt_marks().latest_seq() > primary_seq, "alt-screen seq_id must stay monotonic");

    let mut w = Writer::new();
    t.save_ext_state(&mut w);
    let blob = w.finish();
    let mut t2 = Terminal::with_size(80, 24);
    t2.feed(b"\x1b[?1049h");
    assert!(t2.load_ext_state(&mut Reader::new(&blob)).is_some());
    assert_eq!(t2.graphics().virtual_placements.len(), 2);
    t2.feed(b"\x1b[?1049l");
    assert_eq!(t2.prompt_marks().visible.len(), 1, "primary prompt mark must survive RSHUP5 in alt screen");
    assert_eq!(t2.prompt_marks().visible[0].row, 1);
}

#[test]
fn reviewer_regression_notifications_mux_abort_apc_bel_and_iterm_bounds() {
    // Leading zeros on notification OSCs.
    assert!(is_notification_osc(b"09;alert"));
    assert!(is_notification_osc(b"099;i=1;hello"));
    assert!(!is_notification_osc(b"09;4;1;50"));
    assert!(!is_notification_osc(b"09;9;/tmp"));

    // Unterminated inner OSC inside `DCS tmux;` must not poison outer ground/skip state.
    let mut t = Terminal::with_size(80, 10);
    let seq = b"\x1bPtmux;\x1b\x1b]9;4;1;50\x1b\\NORMAL";
    let cut = t.feed_to_ground(seq);
    assert_eq!(cut, seq.len());
    assert!(t.at_ground());
    assert!(t.screen_line(0).starts_with("NORMAL"));

    // Public `handle_iterm2_osc` must not panic on malformed input without `File=`.
    let _ = t.graphics_mut().handle_iterm2_osc(b":abc", (0, 0), (80, 10), (8, 16));

    // Oversized APC containing BEL (`0x07`) mid-payload must wait for ST and not dump garbage.
    let mut huge_apc = Vec::with_capacity(17 * 1024 * 1024);
    huge_apc.extend_from_slice(b"\x1b_Ga=t;");
    huge_apc.resize(huge_apc.len() + 16 * 1024 * 1024 + 64, b'A');
    huge_apc.push(0x07);
    huge_apc.extend_from_slice(b"MUST_NOT_APPEAR");
    huge_apc.extend_from_slice(b"\x1b\\\x1b[2;1HAFTER_APC");
    let cut2 = t.feed_to_ground(&huge_apc);
    assert_eq!(cut2, huge_apc.len());
    assert!(t.at_ground());
    assert!(!t.screen_line(0).contains("MUST_NOT_APPEAR"));
    assert!(t.screen_line(1).starts_with("AFTER_APC"));
}

#[test]
fn kitty_history_clips_the_requested_source_and_restores_the_anchor() {
    let mut t = Terminal::with_size(40, 8);
    let png = sample_png_base64(64, 100);
    t.feed(format!("\x1b_Ga=t,f=100,i=7;{png}\x1b\\").as_bytes());
    t.feed(b"\x1b_Ga=p,i=7,c=4,r=4,y=10,h=80;\x1b\\");
    t.feed(b"\x1b[2S");
    let live = String::from_utf8(t.render(0)).unwrap();
    assert!(live.contains("\x1b[1;1H\x1b_Ga=p,i=7,c=4,q=2,C=1,y=50,h=40,r=2\x1b\\"), "{live:?}");
    t.feed(b"\x1b[6S");
    assert!(!String::from_utf8(t.render(0)).unwrap().contains("a=p,i=7"));
    t.scroll_display(8);
    let past = String::from_utf8(t.render_view()).unwrap();
    assert!(past.contains("\x1b[1;1H\x1b_Ga=p,i=7,c=4,r=4,y=10,h=80,q=2,C=1\x1b\\"), "{past:?}");
    t.scroll_display(-8);
    t.feed(b"\x1b[3J");
    assert!(t.graphics().placements.is_empty());
}

#[test]
fn height_changes_move_anchors_with_the_grid_even_under_alt_screen() {
    for alternate in [false, true] {
        let mut t = Terminal::with_size(40, 10);
        t.feed(b"\x1b[6;1Hlabel\x1b]133;A\x07\x1b[6;10H\x1b_Ga=T,f=100,i=1,c=3,r=1,C=1;AAAA\x1b\\");
        t.feed(b"\x1b[6;20H\x1b]66;s=2;Hi\x1b\\\x1b[10;1H");
        for (height, row) in [(7, 2), (10, 5), (13, 5)] {
            if alternate { t.feed(b"\x1b[?1049h\x1b[=5u\x1b[2;1Halternate"); }
            t.resize(40, height);
            if alternate {
                assert!(t.screen_line(1).contains("alternate"));
                assert_eq!(t.kitty_flags(), 5);
                t.feed(b"\x1b[?1049l");
            }
            assert!(t.screen_line(row).contains("label"));
            assert_eq!(t.graphics().placements[0].row, row as i32);
            assert_eq!(t.prompt_marks().visible[0].row, row);
            assert_eq!(t.sized_text().spans[0].row, row);
        }
    }
}
