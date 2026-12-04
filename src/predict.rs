// Local echo prediction in the style of mosh: typed characters are drawn
// before the server echoes them when the round trip is slow.
//
// Guesses are grouped in epochs. Any key whose effect on the screen is not
// a plain character at the cursor (Enter, arrows, Ctrl keys, a paste) starts
// a new epoch, and a guess is only drawn once an earlier guess of its epoch
// was confirmed by the server's echo. So nothing typed after Enter shows
// until the program echoes it, which keeps password prompts dark. A guess
// that is not echoed in time is wrong, and so are guesses whose place the
// program's cursor has left; every guess is then dropped.

use crate::terminal::{sgr_string, Terminal};
use crate::width::char_width;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

/// Round trip above which guesses are drawn, and below which they stop.
const SHOW_RTT: Duration = Duration::from_millis(30);
const HIDE_RTT: Duration = Duration::from_millis(20);
/// Round trip above which drawn guesses are underlined.
const UNDERLINE_RTT: Duration = Duration::from_millis(80);
/// A guess unconfirmed this long is drawn (and underlined) whatever the RTT.
const GLITCH: Duration = Duration::from_millis(250);
/// Input longer than this at once is a paste, not typing.
const PASTE: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Never,
    Adaptive,
    Always,
}

impl Mode {
    pub fn from_env() -> Self {
        match std::env::var("RSH_PREDICTION").as_deref() {
            Ok("never") => Mode::Never,
            Ok("always") => Mode::Always,
            _ => Mode::Adaptive,
        }
    }
}

#[derive(Clone, Debug)]
struct Guess {
    row: usize,
    col: usize,
    ch: char,
    width: usize,
    epoch: u64,
    input_end: u64,
    at: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Esc {
    None,
    Start,
    Csi,
    Ss3,
}

pub struct Predictor {
    mode: Mode,
    guesses: Vec<Guess>,
    epoch: u64,
    confirmed: u64,
    blocked_until: Option<u64>,
    drawn: Vec<(usize, usize, usize)>,
    utf8: Vec<u8>,
    esc: Esc,
    csi: Vec<u8>,
    active: bool,
    /// A Backspace took back a guess: until the guesses run out, echoes of
    /// the deleted keys leave the cursor past them.
    popped: bool,
    dirty: bool,
    underlined: bool,
}

impl Predictor {
    pub fn new(mode: Mode) -> Self {
        Self {
            mode,
            guesses: Vec::new(),
            epoch: 1,
            confirmed: 0,
            blocked_until: None,
            drawn: Vec::new(),
            utf8: Vec::new(),
            esc: Esc::None,
            csi: Vec::new(),
            active: mode == Mode::Always,
            popped: false,
            dirty: false,
            underlined: false,
        }
    }

    pub fn reset(&mut self) {
        self.guesses.clear();
        self.drawn.clear();
        self.utf8.clear();
        self.esc = Esc::None;
        self.csi.clear();
        self.popped = false;
        self.dirty = false;
        self.underlined = false;
        self.epoch += 1;
    }

    pub fn drawn(&self) -> bool {
        !self.drawn.is_empty()
    }

    pub fn pending(&self) -> bool {
        !self.guesses.is_empty()
    }

    pub fn needs_redraw(&self, srtt: Option<Duration>, now: Instant) -> bool {
        if self.mode == Mode::Never {
            return !self.drawn.is_empty();
        }
        if self.dirty {
            return true;
        }
        let has_confirmed = self.guesses.first().is_some_and(|g| g.epoch <= self.confirmed);
        let glitch = has_confirmed && self.guesses.first().is_some_and(|g| now.duration_since(g.at) >= GLITCH);
        let show = self.active || glitch;
        let want_underline = glitch || srtt.is_some_and(|rtt| rtt > UNDERLINE_RTT);
        if show && has_confirmed {
            self.drawn.is_empty() || self.underlined != want_underline
        } else {
            !self.drawn.is_empty()
        }
    }

    pub fn next_deadline(&self, now: Instant) -> Option<Instant> {
        if self.mode == Mode::Never {
            return None;
        }
        let first = self.guesses.first()?;
        if first.epoch > self.confirmed {
            return None;
        }
        let at = first.at + GLITCH;
        (!self.underlined && now < at).then_some(at)
    }

    /// Records keystrokes; `start` is the input-stream offset of `keys[0]`.
    pub fn typed(&mut self, keys: &[u8], start: u64, mirror: &Terminal, now: Instant) {
        if self.mode == Mode::Never {
            return;
        }
        if keys.len() > PASTE {
            self.utf8.clear();
            self.esc = Esc::None;
            self.csi.clear();
            self.new_epoch(start + keys.len() as u64);
            return;
        }
        for (index, &byte) in keys.iter().enumerate() {
            let end = start + index as u64 + 1;
            match self.esc {
                Esc::Start => {
                    self.esc = match byte {
                        b'[' => {
                            self.csi.clear();
                            Esc::Csi
                        }
                        b'O' => {
                            self.new_epoch(end);
                            Esc::Ss3
                        }
                        _ => {
                            self.new_epoch(end);
                            Esc::None
                        }
                    };
                    continue;
                }
                Esc::Csi => {
                    if (0x40..=0x7e).contains(&byte) {
                        self.esc = Esc::None;
                        match decode_encoded_key(&self.csi, byte) {
                            EncodedKey::Char(ch) => self.character(ch, end, mirror, now),
                            EncodedKey::Backspace => {
                                if self.guesses.pop().is_some() {
                                    self.popped = true;
                                    self.dirty = true;
                                } else {
                                    self.new_epoch(end);
                                }
                            }
                            EncodedKey::Ignore => {}
                            EncodedKey::Control => self.new_epoch(end),
                        }
                        self.csi.clear();
                    } else if byte == 0x1b {
                        self.csi.clear();
                        self.esc = Esc::Start;
                        self.new_epoch(end);
                    } else if matches!(byte, 0x18 | 0x1a) || byte >= 0x80 {
                        self.csi.clear();
                        self.esc = Esc::None;
                        self.new_epoch(end);
                    } else if (0x20..=0x3f).contains(&byte) {
                        if self.csi.len() < 32 {
                            self.csi.push(byte);
                        }
                    } else {
                        // C0/DEL inside CSI does not terminate CSI, but invalidates prediction epoch.
                        self.new_epoch(end);
                    }
                    continue;
                }
                Esc::Ss3 => {
                    self.esc = Esc::None;
                    continue;
                }
                Esc::None => {}
            }
            if !self.utf8.is_empty() || byte >= 0x80 {
                self.utf8.push(byte);
                match std::str::from_utf8(&self.utf8) {
                    Ok(text) => {
                        let ch = text.chars().next().unwrap_or('\u{fffd}');
                        self.utf8.clear();
                        self.character(ch, end, mirror, now);
                    }
                    Err(err) if err.error_len().is_some() || self.utf8.len() >= 4 => {
                        self.utf8.clear();
                        self.new_epoch(end);
                    }
                    Err(_) => {}
                }
                continue;
            }
            match byte {
                0x20..=0x7e => self.character(byte as char, end, mirror, now),
                0x7f | 0x08 => {
                    if self.guesses.pop().is_some() {
                        self.popped = true;
                        self.dirty = true;
                    } else {
                        self.new_epoch(end);
                    }
                }
                0x1b => {
                    self.esc = Esc::Start;
                    self.csi.clear();
                }
                _ => self.new_epoch(end),
            }
        }
    }

    fn new_epoch(&mut self, end: u64) {
        self.epoch += 1;
        self.blocked_until = Some(end);
    }

    fn character(&mut self, ch: char, end: u64, mirror: &Terminal, now: Instant) {
        if self.blocked_until.is_some() {
            self.blocked_until = Some(end);
            return;
        }
        let width = char_width(ch);
        let (cols, _) = mirror.size();
        let (row, col) = match self.guesses.last() {
            Some(last) => (last.row, last.col + last.width),
            None => {
                if mirror.pending_wrap() || !mirror.cursor_visible() {
                    self.new_epoch(end);
                    return;
                }
                mirror.cursor()
            }
        };
        if width == 0 || !can_predict_at(mirror, row, col, width, usize::from(cols)) {
            self.new_epoch(end);
            return;
        }
        self.guesses.push(Guess {
            row,
            col,
            ch,
            width,
            epoch: self.epoch,
            input_end: end,
            at: now,
        });
        self.dirty = true;
    }

    /// Checks guesses against the screen after server output; `acked` is
    /// how much input the server has taken.
    pub fn reconcile(&mut self, mirror: &Terminal, acked: u64, srtt: Option<Duration>, now: Instant) {
        if self.mode == Mode::Never {
            return;
        }
        let prev_active = self.active;
        let prev_len = self.guesses.len();
        let prev_confirmed = self.confirmed;
        if let Some(srtt) = srtt {
            if self.mode == Mode::Adaptive {
                if srtt > SHOW_RTT {
                    self.active = true;
                } else if srtt <= HIDE_RTT {
                    self.active = false;
                }
            }
        }
        let patience = srtt.unwrap_or(Duration::ZERO) * 3 + GLITCH;
        let (cur_row, cur_col) = mirror.cursor();
        let mut wrong = false;
        let mut confirmed = self.confirmed;
        self.guesses.retain(|guess| {
            let echoed = mirror.cell(guess.row, guess.col).is_some_and(|cell| {
                if guess.ch == ' ' {
                    // A blank cell already holds `' '` before the server echoes;
                    // confirm a predicted space only after the remote cursor moves past it
                    // on the same row (`can_predict_at` ensures `col + width < cols`).
                    let passed = cur_row == guess.row && cur_col >= guess.col + guess.width;
                    cell.ch == ' ' && passed
                } else {
                    cell.ch == guess.ch
                }
            });
            if echoed {
                confirmed = confirmed.max(guess.epoch);
                return false;
            }
            if acked >= guess.input_end && now.duration_since(guess.at) > patience {
                wrong = true;
            }
            true
        });
        self.confirmed = confirmed;
        // The next unechoed key lands where the program's cursor is; with
        // the cursor elsewhere (the screen was cleared, the program moved
        // on) the guesses are stale and would park the cursor wrongly.
        if self.guesses.is_empty() {
            self.popped = false;
        } else if !self.popped && self.guesses.first().is_some_and(|guess| mirror.cursor() != (guess.row, guess.col)) {
            wrong = true;
        }
        if wrong {
            self.popped = false;
            self.guesses.clear();
            self.epoch += 1;
        }
        if self.blocked_until.is_some_and(|until| acked >= until) && self.guesses.is_empty() {
            self.blocked_until = None;
        }
        if self.active != prev_active || self.guesses.len() != prev_len || self.confirmed != prev_confirmed {
            self.dirty = true;
        }
    }

    /// Bytes that put back what the program drew under the guesses.
    pub fn undo(&mut self, mirror: &Terminal) -> Vec<u8> {
        if self.drawn.is_empty() {
            return Vec::new();
        }
        self.dirty = !self.guesses.is_empty();
        self.underlined = false;
        let mut out = Vec::new();
        if mirror.origin_mode() {
            out.extend_from_slice(b"\x1b[?6l");
        }
        if mirror.insert_mode() {
            out.extend_from_slice(b"\x1b[4l");
        }
        for (row, col, width) in self.drawn.drain(..) {
            out.extend_from_slice(&mirror.render_cell(row, col));
            if width > 1 {
                out.extend_from_slice(&mirror.render_cell(row, col + 1));
            }
        }
        if mirror.insert_mode() {
            out.extend_from_slice(b"\x1b[4h");
        }
        if mirror.origin_mode() {
            out.extend_from_slice(b"\x1b[?6h");
        }
        out.extend_from_slice(&mirror.cursor_sequence());
        out
    }

    /// Bytes that draw the guesses worth showing and park the cursor after
    /// them. Call after `undo`.
    pub fn draw(&mut self, mirror: &Terminal, srtt: Option<Duration>, now: Instant) -> Vec<u8> {
        self.dirty = false;
        let glitch = self
            .guesses
            .first()
            .is_some_and(|guess| now.duration_since(guess.at) >= GLITCH);
        if self.mode == Mode::Never || mirror.origin_mode() || !(self.active || glitch) {
            self.underlined = false;
            return Vec::new();
        }
        let mut pen = mirror.pen();
        let underline = glitch || srtt.is_some_and(|rtt| rtt > UNDERLINE_RTT);
        if underline {
            pen.flags = (pen.flags & !(0b111 << 8)) | (1 << 8);
        }
        let sgr = sgr_string(&pen);
        let sgr_prefix = if sgr.is_empty() { "\x1b[0m" } else { sgr.as_str() };
        let mut out = String::new();
        if mirror.insert_mode() {
            out.push_str("\x1b[4l");
        }
        let mut cursor = None;
        for guess in &self.guesses {
            if guess.epoch > self.confirmed {
                break;
            }
            let _ = write!(out, "\x1b[{};{}H\x1b(B\x0f{}{}", guess.row + 1, guess.col + 1, sgr_prefix, guess.ch);
            self.drawn.push((guess.row, guess.col, guess.width));
            cursor = Some((guess.row, guess.col + guess.width));
        }
        let Some((row, col)) = cursor else {
            self.underlined = false;
            return Vec::new();
        };
        self.underlined = underline;
        if mirror.insert_mode() {
            out.push_str("\x1b[4h");
        }
        let _ = write!(out, "\x1b[0m\x1b[{};{}H", row + 1, col + 1);
        out.into_bytes()
    }
}

enum EncodedKey {
    Char(char),
    Backspace,
    Ignore,
    Control,
}

/// Decodes Kitty keyboard protocol (`CSI code[:shifted] [; mod[:event]] u`) and
/// xterm `modifyOtherKeys` (`CSI 27 ; mod ; code ~`) into predictable edits.
fn decode_encoded_key(params: &[u8], final_byte: u8) -> EncodedKey {
    let Ok(text) = std::str::from_utf8(params) else {
        return EncodedKey::Control;
    };
    let mut fields = text.split(';');
    if final_byte == b'u' {
        let Some(key_field) = fields.next() else {
            return EncodedKey::Control;
        };
        let mut key_parts = key_field.split(':');
        let Some(base_code) = key_parts.next().and_then(|s| s.parse::<u32>().ok()) else {
            return EncodedKey::Control;
        };
        let shifted_code = key_parts.next().and_then(|s| s.parse::<u32>().ok());
        let (mods, event) = match fields.next() {
            None | Some("") => (0u32, 1u32),
            Some(m) => {
                let mut mp = m.split(':');
                let Some(bits) = mp.next().and_then(|s| s.parse::<u32>().ok()).and_then(|v| v.checked_sub(1)) else {
                    return EncodedKey::Control;
                };
                let ev = mp.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(1);
                (bits & !(64 | 128), ev)
            }
        };
        if event == 3 {
            // Key release event: does not change screen state.
            return EncodedKey::Ignore;
        }
        if mods == 0 && (base_code == 127 || base_code == 8) {
            return EncodedKey::Backspace;
        }
        if mods & !1 != 0 {
            return EncodedKey::Control;
        }
        let code = if mods == 1 {
            if let Some(shifted) = shifted_code {
                shifted
            } else if (b'a' as u32..=b'z' as u32).contains(&base_code) {
                base_code - 32
            } else {
                // Without a shifted codepoint, keyboard-layout-dependent symbols
                // (e.g. Shift+1) cannot be predicted reliably.
                return EncodedKey::Control;
            }
        } else {
            base_code
        };
        // Reject Kitty's Unicode Private Use Area functional/modifier codepoints.
        if (0xE000..=0xF8FF).contains(&code) {
            return EncodedKey::Control;
        }
        if let Some(ch) = char::from_u32(code).filter(|c| !c.is_control() && char_width(*c) > 0) {
            return EncodedKey::Char(ch);
        }
        return EncodedKey::Control;
    }
    if final_byte == b'~' {
        if fields.next() != Some("27") {
            return EncodedKey::Control;
        }
        let Some(mods) = fields.next().and_then(|s| s.parse::<u32>().ok()).and_then(|v| v.checked_sub(1)) else {
            return EncodedKey::Control;
        };
        let Some(code) = fields.next().and_then(|s| s.parse::<u32>().ok()) else {
            return EncodedKey::Control;
        };
        let mods = mods & !(64 | 128);
        if mods == 0 && (code == 127 || code == 8) {
            return EncodedKey::Backspace;
        }
        if mods & !1 == 0 {
            if let Some(ch) = char::from_u32(code).filter(|c| !c.is_control() && char_width(*c) > 0) {
                return EncodedKey::Char(ch);
            }
        }
    }
    EncodedKey::Control
}

fn is_tui_border(ch: char) -> bool {
    matches!(ch, '│' | '┃' | '║' | '▏' | '▎' | '▍' | '▌' | '▋' | '▊' | '▉' | '█' | ']' | ')')
}

/// Returns true if `(row, col..col+width)` has blank space to predict into,
/// either to the end of the line or up to a TUI right-hand border cell.
fn can_predict_at(mirror: &Terminal, row: usize, col: usize, width: usize, cols: usize) -> bool {
    if col + width >= cols {
        return false;
    }
    if mirror.blank_from(row, col) {
        return true;
    }
    // Allow predicting inside a bordered TUI input box while keeping at least
    // one blank cell before the right border so the border is never overwritten.
    for c in col..cols {
        let Some(cell) = mirror.cell(row, c) else {
            return false;
        };
        if cell.ch == ' ' {
            continue;
        }
        if is_tui_border(cell.ch) {
            return col + width < c;
        }
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_view(local: &mut Terminal, bytes: &[u8]) {
        local.feed(bytes);
    }

    #[test]
    fn guesses_show_after_first_echo_and_hide_after_enter() {
        let start = Instant::now();
        let rtt = Some(Duration::from_millis(100));
        let mut mirror = Terminal::with_size(40, 5);
        let mut local = Terminal::with_size(40, 5);
        let prompt = b"$ ";
        mirror.feed(prompt);
        local.feed(prompt);
        let mut p = Predictor::new(Mode::Adaptive);
        p.typed(b"l", 0, &mirror, start);
        p.reconcile(&mirror, 0, rtt, start);
        assert!(p.draw(&mirror, rtt, start).is_empty(), "first key of an epoch is not drawn");
        mirror.feed(b"l");
        local.feed(b"l");
        p.reconcile(&mirror, 1, rtt, start);
        p.typed(b"s -la", 1, &mirror, start);
        let drawn = p.draw(&mirror, rtt, start);
        feed_view(&mut local, &drawn);
        assert_eq!(local.screen_line(0), "$ ls -la");
        assert_eq!(local.cursor(), (0, 8));
        assert_ne!(local.cell(0, 3).unwrap().attr.underline(), 0);
        let undo = p.undo(&mirror);
        feed_view(&mut local, &undo);
        assert_eq!(local.screen_line(0), "$ l");
        mirror.feed(b"s -la");
        local.feed(b"s -la");
        p.reconcile(&mirror, 6, rtt, start);
        assert!(p.guesses.is_empty());

        p.typed(b"\rsecret", 6, &mirror, start);
        let later = start + Duration::from_secs(5);
        p.reconcile(&mirror, 13, rtt, later);
        let drawn = p.draw(&mirror, rtt, later);
        feed_view(&mut local, &drawn);
        assert!(!local.screen_line(0).contains("secret"));
        assert!(!local.screen_line(1).contains("secret"));
    }

    #[test]
    fn wrong_guesses_are_dropped_and_controls_skip() {
        let start = Instant::now();
        let rtt = Some(Duration::from_millis(100));
        let mut mirror = Terminal::with_size(40, 5);
        mirror.feed(b"$ a");
        let mut p = Predictor::new(Mode::Always);
        p.confirmed = p.epoch;
        p.typed(b"b", 0, &mirror, start);
        assert_eq!(p.guesses.len(), 1);
        p.reconcile(&mirror, 1, rtt, start + Duration::from_secs(2));
        assert!(p.guesses.is_empty(), "never echoed: dropped");
        let mut q = Predictor::new(Mode::Always);
        q.typed(b"\x1b[A", 0, &mirror, start);
        assert!(q.guesses.is_empty());
        assert!(q.blocked_until.is_some());
        q.reconcile(&mirror, 3, rtt, start);
        q.typed(b"x\x7f", 3, &mirror, start);
        assert!(q.guesses.is_empty());
        q.typed("한".as_bytes(), 5, &mirror, start);
        assert_eq!(q.guesses[0].width, 2);
        let mut hidden = Terminal::with_size(40, 5);
        hidden.feed(b"\x1b[?25l");
        let mut r = Predictor::new(Mode::Always);
        r.typed(b"z", 0, &hidden, start);
        assert!(r.guesses.is_empty());
        let mut busy = Terminal::with_size(40, 5);
        busy.feed(b"ab\x1b[1;1H");
        let mut s = Predictor::new(Mode::Always);
        s.typed(b"z", 0, &busy, start);
        assert!(s.guesses.is_empty(), "no guesses in front of existing text");
        // Guesses whose place the program has left (the screen was cleared)
        // are dropped at once, so they are not drawn on the new screen.
        let mut cleared = Terminal::with_size(40, 5);
        cleared.feed(b"$ ");
        let mut t = Predictor::new(Mode::Always);
        t.typed(b"ab", 0, &cleared, start);
        assert_eq!(t.guesses.len(), 2);
        cleared.feed(b"\x1b[H\x1b[2Jnew $ ");
        t.reconcile(&cleared, 0, rtt, start);
        assert!(t.guesses.is_empty());
        // `ab`, Backspace, `c` before any echo: the echo of the deleted `b`
        // leaves the cursor past `c`'s place, and `c` still stands.
        let mut line = Terminal::with_size(40, 5);
        line.feed(b"$ ");
        let mut u = Predictor::new(Mode::Always);
        u.typed(b"ab\x7fc", 0, &line, start);
        assert_eq!(u.guesses.len(), 2);
        line.feed(b"ab");
        u.reconcile(&line, 2, rtt, start);
        assert_eq!(u.guesses.len(), 1, "c is kept");
        line.feed(b"\x08\x1b[Kc");
        u.reconcile(&line, 4, rtt, start);
        assert!(u.guesses.is_empty(), "and confirmed");
        let mut never = Predictor::new(Mode::Never);
        never.typed(b"abc", 0, &mirror, start);
        assert!(never.guesses.is_empty());
    }

    #[test]
    fn wide_prediction_undo_restores_both_columns_and_reset_clears() {
        let start = Instant::now();
        let mut mirror = Terminal::with_size(20, 4);
        mirror.feed(b"$ ");
        let mut tty = Terminal::with_size(20, 4);
        tty.feed(&mirror.render(0));
        let mut p = Predictor::new(Mode::Always);
        p.confirmed = p.epoch;
        p.typed("한".as_bytes(), 0, &mirror, start);
        let drawn = p.draw(&mirror, Some(Duration::from_millis(100)), start + Duration::from_millis(50));
        tty.feed(&drawn);
        assert_eq!(tty.cell(0, 2).unwrap().ch, '한');
        let undone = p.undo(&mirror);
        tty.feed(&undone);
        assert_eq!(tty.cell(0, 2).unwrap().ch, ' ');
        assert_eq!(tty.cell(0, 3).unwrap().ch, ' ');
        // Reset drops pending guesses on resize.
        p.typed(b"abc", 1, &mirror, start);
        assert!(!p.guesses.is_empty());
        p.reset();
        assert!(p.guesses.is_empty());
    }

    #[test]
    fn predicts_kitty_modify_other_keys_and_bordered_tui_input() {
        let start = Instant::now();
        let mut mirror = Terminal::with_size(20, 4);
        // A bordered TUI input box with 10 blank cells before the right border.
        mirror.feed("│ >          │\x1b[1;5H".as_bytes());
        let mut p = Predictor::new(Mode::Always);
        p.confirmed = p.epoch;
        // Kitty CSI u: 'a', Shift+'b', key-release ignored, Backspace, modifyOtherKeys 'Z'.
        p.typed(b"\x1b[97u\x1b[98;2u\x1b[98;2:3u\x1b[127u\x1b[27;2;90~", 0, &mirror, start);
        let chars: String = p.guesses.iter().map(|g| g.ch).collect();
        assert_eq!(chars, "aZ", "kitty & modifyOtherKeys must predict inside TUI border");
        // Kitty PUA modifier/functional keys (e.g. Shift=57441) and unshifted Shift+digit must not predict glyphs.
        p.typed(b"\x1b[57441;2u\x1b[57358u\x1b[49;2u", 0, &mirror, start);
        let chars_after: String = p.guesses.iter().map(|g| g.ch).collect();
        assert_eq!(chars_after, "aZ", "PUA and layout-dependent Shift+digit must not append glyphs");
    }
}
