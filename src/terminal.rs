// Screen state of a session, kept by alacritty_terminal. The server feeds it
// the PTY output so a client that attaches later gets the screen, its
// history and the modes the program turned on (`render`); the client keeps
// one as a mirror of its own terminal, to put back what rsh draws over it
// (`render_span`, `render_cell`, `cursor_sequence`) and to hand the terminal
// back clean (`reset_sequence`).
//
// alacritty does the parsing and the grid. This file adds what alacritty
// keeps private or ignores but rsh must reproduce: the scroll region, the
// character set in use, modifyOtherKeys, the cursor style, a few private
// modes, the window title, and screen's/tmux's `ESC k … ST` title string,
// which alacritty would print as text.

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, Grid, Row};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell as GridCell, Flags};
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi::{
    self, CharsetIndex, ClearMode, Color as AnsiColor, CursorShape, CursorStyle, Handler, Hyperlink, KeyboardModes,
    KeyboardModesApplyBehavior, LineClearMode, Mode, ModifyOtherKeys, NamedColor, NamedPrivateMode, PrivateMode, Processor, Rgb,
    ScpCharPath, ScpUpdateMode, StandardCharset, TabulationClearMode,
};
use alacritty_terminal::vte::{Params, Parser, Perform};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

/// Lines of history a session keeps: as many as an attaching client gets
/// (`server::ATTACH_HISTORY`); more would only cost memory.
const SCROLLBACK_LIMIT: usize = 1000;
/// History kept as alacritty's cells once output goes quiet (`trim`): 24
/// bytes a cell, so 1000 lines of 160 columns took 3.8 MB a session; older
/// lines are kept as the bytes that draw them (`render_row`), about a tenth
/// of that.
const RECENT_HISTORY: usize = 100;
/// An escape sequence or string longer than this is cut off and the rest of
/// it skipped, so program output cannot grow the parsers' buffers.
const MAX_SEQUENCE: usize = 256 * 1024;
/// Kitty keyboard stack entries kept per screen.
const KITTY_DEPTH: u16 = 16;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Color {
    #[default]
    Default,
    /// One of the 16 colors set with SGR 30–37, 40–47, 90–97 or 100–107.
    Named(u8),
    /// A 256-color palette entry set with `38;5;n`.
    Indexed(u8),
    Rgb(u8, u8, u8),
}

impl Color {
    /// The color in one word, distinct for distinct colors.
    fn key(self) -> u32 {
        match self {
            Color::Default => 0,
            Color::Named(n) => 1 << 24 | u32::from(n),
            Color::Indexed(n) => 2 << 24 | u32::from(n),
            Color::Rgb(r, g, b) => 3 << 24 | u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b),
        }
    }
}

pub const BOLD: u16 = 1;
pub const DIM: u16 = 1 << 1;
pub const ITALIC: u16 = 1 << 2;
pub const REVERSE: u16 = 1 << 4;
pub const HIDDEN: u16 = 1 << 5;
pub const STRIKE: u16 = 1 << 6;
const UNDERLINE_SHIFT: u16 = 8;
const UNDERLINE_MASK: u16 = 0b111 << UNDERLINE_SHIFT;

/// A cell's colors and attributes, in the form rsh writes them back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Attr {
    pub fg: Color,
    pub bg: Color,
    pub underline_color: Color,
    pub flags: u16,
}

const STYLE_FLAGS: Flags = Flags::from_bits_truncate(
    Flags::BOLD.bits()
        | Flags::DIM.bits()
        | Flags::ITALIC.bits()
        | Flags::INVERSE.bits()
        | Flags::HIDDEN.bits()
        | Flags::STRIKEOUT.bits()
        | Flags::ALL_UNDERLINES.bits(),
);

impl Attr {
    /// 0 none, 1 single, 2 double, 3 curly, 4 dotted, 5 dashed.
    #[inline]
    pub fn underline(&self) -> u8 {
        ((self.flags & UNDERLINE_MASK) >> UNDERLINE_SHIFT) as u8
    }

    #[inline]
    fn of(cell: &GridCell) -> Self {
        let raw = cell.flags & STYLE_FLAGS;
        let flags = if raw.is_empty() {
            0
        } else {
            let mut f = 0;
            if raw.contains(Flags::BOLD) { f |= BOLD; }
            if raw.contains(Flags::DIM) { f |= DIM; }
            if raw.contains(Flags::ITALIC) { f |= ITALIC; }
            if raw.contains(Flags::INVERSE) { f |= REVERSE; }
            if raw.contains(Flags::HIDDEN) { f |= HIDDEN; }
            if raw.contains(Flags::STRIKEOUT) { f |= STRIKE; }
            let underline = if raw.intersects(Flags::ALL_UNDERLINES) {
                if raw.contains(Flags::UNDERLINE) {
                    1
                } else if raw.contains(Flags::DOUBLE_UNDERLINE) {
                    2
                } else if raw.contains(Flags::UNDERCURL) {
                    3
                } else if raw.contains(Flags::DOTTED_UNDERLINE) {
                    4
                } else if raw.contains(Flags::DASHED_UNDERLINE) {
                    5
                } else {
                    0
                }
            } else {
                0
            };
            f | (underline << UNDERLINE_SHIFT)
        };
        Attr {
            fg: color(cell.fg),
            bg: color(cell.bg),
            underline_color: if cell.extra.is_none() {
                Color::Default
            } else {
                cell.underline_color().map_or(Color::Default, color)
            },
            flags,
        }
    }
}

fn color(color: AnsiColor) -> Color {
    match color {
        AnsiColor::Named(named) if (named as usize) < 16 => Color::Named(named as u8),
        AnsiColor::Named(_) => Color::Default,
        AnsiColor::Indexed(index) => Color::Indexed(index),
        AnsiColor::Spec(Rgb { r, g, b }) => Color::Rgb(r, g, b),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub attr: Attr,
    /// Combining marks and the hyperlink, hashed: 0 when there are none.
    pub extra: u64,
    pub link: bool,
}

const SPACER: char = '\0';

/// Screen updates set the column again after at most this many non-ASCII
/// cells in a row (`span`).
const WIDE_RUN: usize = 8;

/// The length of a CSI's parameters and final byte at the start of `bytes`
/// when it has only digits and separators: None for anything else, or one
/// not all there.
fn simple_csi(bytes: &[u8]) -> Option<usize> {
    for (i, &b) in bytes.iter().enumerate().take(MAX_SIMPLE_CSI) {
        match b {
            b'0'..=b'9' | b';' | b':' => {}
            0x40..=0x7e => return Some(i + 1),
            _ => return None,
        }
    }
    None
}

const MAX_SIMPLE_CSI: usize = 64;

/// Multiply-rotate hashing (as rustc's FxHasher): fast, not collision
/// resistant, for comparing rows that are checked afterwards.
struct RowHasher(u64);

/// Contiguous rows that moved together, including identical blank/repeated
/// rows between changed rows. Rank candidates by changed rows saved so a
/// stationary blank area cannot displace a real scrolling block.
/// Rows `a..b` take previous rows `a+k..b+k` (positive k moves up).
/// Hashes only select a candidate; callers still compare/repaint its cells.
#[cfg(test)]
pub(crate) fn scroll_change(current: &[u64], previous: &[u64]) -> Option<(isize, usize, usize)> {
    scroll_change_with_blank(current, previous, None)
}

pub(crate) fn scroll_change_with_blank(
    current: &[u64],
    previous: &[u64],
    blank: Option<u64>,
) -> Option<(isize, usize, usize)> {
    if current.len() != previous.len() { return None; }
    let rows = current.len();
    let mut best = None;
    let mut best_changed = 0;
    for k in (1..rows as isize).flat_map(|k| [k, -k]) {
        let mut start = None;
        let mut changed = 0;
        for i in 0..=rows {
            let j = i as isize + k;
            let same = i < rows && j >= 0 && (j as usize) < rows && current[i] == previous[j as usize];
            if same {
                start.get_or_insert(i);
                changed += usize::from(current[i] != previous[i] && Some(current[i]) != blank);
            } else if let Some(a) = start.take() {
                if changed >= 2 && changed > best_changed {
                    best = Some((k, a, i));
                    best_changed = changed;
                }
                changed = 0;
            }
        }
    }
    best
}

impl std::hash::Hasher for RowHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u64(u64::from(b));
        }
    }

    fn write_u8(&mut self, n: u8) {
        self.write_u64(u64::from(n));
    }

    fn write_u16(&mut self, n: u16) {
        self.write_u64(u64::from(n));
    }

    fn write_u32(&mut self, n: u32) {
        self.write_u64(u64::from(n));
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }

    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }
}

#[derive(Clone)]
pub(crate) struct RowSnapshot {
    pub line: Arc<Row<GridCell>>,
    pub cols: usize,
    pub hash: u64,
}

impl RowSnapshot {
    pub fn of(line: Row<GridCell>, cols: usize) -> Self {
        let hash = hash_row(&line, cols);
        Self { line: Arc::new(line), cols, hash }
    }

    pub fn blank(cols: usize) -> Self {
        Self::of(Row::new(cols), cols)
    }
}

impl PartialEq for RowSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.cols == other.cols
            && self.hash == other.hash
            && (Arc::ptr_eq(&self.line, &other.line)
                || same_row_cells(&self.line, &other.line, self.cols))
    }
}

impl Eq for RowSnapshot {}

impl std::fmt::Debug for RowSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RowSnapshot")
            .field("cols", &self.cols)
            .field("hash", &self.hash)
            .field("text", &row_text(&self.line, self.cols))
            .finish()
    }
}

pub(crate) struct RowDiffPlan {
    pub bytes: String,
    pub pen: Attr,
    pub touched: Vec<std::ops::Range<usize>>,
    pub full_row: bool,
}

#[inline]
fn cell_char(cell: &GridCell) -> char {
    let spacer_mask = Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER;
    if !(cell.flags & spacer_mask).is_empty() {
        if cell.flags.contains(Flags::WIDE_CHAR_SPACER) { SPACER } else { ' ' }
    } else if cell.c == '\t' {
        // alacritty keeps a tab's `\t` in the blank cells it skipped.
        ' '
    } else {
        cell.c
    }
}

#[inline]
pub(crate) fn same_cell(a: &GridCell, b: &GridCell) -> bool {
    if a.extra.is_none() && b.extra.is_none() {
        if a.c == b.c && a.fg == b.fg && a.bg == b.bg && a.flags == b.flags {
            return true;
        }
        return cell_char(a) == cell_char(b)
            && color(a.fg) == color(b.fg)
            && color(a.bg) == color(b.bg)
            && (a.flags & STYLE_FLAGS) == (b.flags & STYLE_FLAGS);
    }
    cell_char(a) == cell_char(b)
        && Attr::of(a) == Attr::of(b)
        && a.zerowidth() == b.zerowidth()
        && match (a.hyperlink(), b.hyperlink()) {
            (None, None) => true,
            (Some(a), Some(b)) => a.id() == b.id() && a.uri() == b.uri(),
            _ => false,
        }
}

pub(crate) fn same_row_cells(a: &Row<GridCell>, b: &Row<GridCell>, cols: usize) -> bool {
    (0..cols).all(|col| same_cell(&a[Column(col)], &b[Column(col)]))
}

pub(crate) fn hash_row(row: &Row<GridCell>, cols: usize) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = RowHasher(0);
    for col in 0..cols {
        let cell = &row[Column(col)];
        let ch = cell_char(cell);
        let attr = Attr::of(cell);
        h.write_u64(u64::from(ch) | u64::from(attr.flags) << 32);
        h.write_u64(u64::from(attr.fg.key()) | u64::from(attr.bg.key()) << 32);
        if cell.extra.is_some() {
            if attr.underline_color != Color::Default {
                h.write_u32(attr.underline_color.key());
            }
            if let Some(marks) = cell.zerowidth() {
                marks.hash(&mut h);
            }
            if let Some(link) = cell.hyperlink() {
                link.id().hash(&mut h);
                link.uri().hash(&mut h);
            }
        }
    }
    h.finish()
}

impl Cell {
    /// The right half of a wide character.
    pub fn is_spacer(&self) -> bool {
        self.ch == SPACER
    }

    fn of(cell: &GridCell) -> Self {
        let ch = cell_char(cell);
        let link = cell.hyperlink();
        let marks = cell.zerowidth().unwrap_or_default();
        let extra = if link.is_none() && marks.is_empty() {
            0
        } else {
            use std::hash::{Hash, Hasher};
            let mut hash = std::collections::hash_map::DefaultHasher::new();
            marks.hash(&mut hash);
            if let Some(link) = &link {
                (link.id(), link.uri()).hash(&mut hash);
            }
            hash.finish() | 1
        };
        Cell { ch, attr: Attr::of(cell), extra, link: link.is_some() }
    }
}

/// Mirrors retain the title. A terminal host also captures query replies;
/// the server answers them while a history view replaces the live screen.
#[derive(Clone, Default)]
struct Events {
    title: Arc<Mutex<String>>,
    captured: Arc<Mutex<Option<Vec<Event>>>>,
}

impl EventListener for Events {
    fn send_event(&self, event: Event) {
        if let Some(events) = &mut *self.captured.lock().unwrap() {
            events.push(event.clone());
        }
        let title = match event {
            Event::Title(title) => title,
            Event::ResetTitle => String::new(),
            _ => return,
        };
        if let Ok(mut slot) = self.title.lock() {
            *slot = title;
        }
    }
}

/// State alacritty keeps private or does not keep.
#[derive(Clone, Debug)]
struct Extra {
    /// Scroll region, `top..bottom`.
    region: (usize, usize),
    /// G1 shifted in (SO).
    shifted: bool,
    modify_other_keys: Option<u8>,
    /// DECSCUSR number, 0 for the default.
    cursor_style: u8,
    /// alacritty starts with alternate scroll on; a program turning it on
    /// is what counts.
    alternate_scroll: bool,
    /// Private modes alacritty does not know but rsh restores.
    modes: Vec<u16>,
    /// The primary screen's history was cleared (`CSI 3 J`, a reset): what
    /// `Terminal::kept` holds goes too.
    history_cleared: bool,
    /// The program used the kitty keyboard protocol. Each screen has its own
    /// stack and only the active one is readable, so both are emptied when
    /// the terminal is handed back.
    kitty_used: bool,
    /// The alternate screen as `?47l`/`?1047l`-free exits left it: xterm
    /// keeps it for the next `?47h`/`?1047h`, alacritty would clear it.
    kept_alt: Option<Grid<GridCell>>,
    /// Kitty keyboard stack depth of the primary and alternate screens.
    kitty_depth: [u16; 2],
}

impl Extra {
    fn new(rows: usize) -> Self {
        Extra {
            region: (0, rows),
            shifted: false,
            modify_other_keys: None,
            cursor_style: 0,
            alternate_scroll: false,
            modes: Vec::new(),
            history_cleared: false,
            kitty_used: false,
            kept_alt: None,
            kitty_depth: [0; 2],
        }
    }
}

/// Reverse video, highlight mouse tracking, urxvt and SGR-pixel mouse.
const KEPT_MODES: [u16; 4] = [5, 1001, 1015, 1016];

/// Bytes kept from the parsers: a screen/tmux title string `ESC k … ST`,
/// and the rest of a sequence longer than `MAX_SEQUENCE`. Both end at BEL
/// or ST, and CAN or SUB cancels them as any string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Skip {
    Off,
    /// An ESC at ground, held to see whether `k` follows.
    Esc,
    In,
    InEsc,
}

/// What one byte did in the probe parser.
#[derive(Default)]
struct Probe {
    /// A character, sequence or string was finished.
    ended: bool,
    /// A C0 control was executed; inside a CSI or ESC sequence that does
    /// not end it.
    executed: bool,
    /// DECSTR (`CSI ! p`), which alacritty does not do.
    soft_reset: bool,
    /// Synchronized output (`CSI ? 2026 h`/`l`) begun or ended.
    sync: Option<bool>,
}

impl Perform for Probe {
    fn print(&mut self, _: char) {
        self.ended = true;
    }

    fn execute(&mut self, _: u8) {
        self.executed = true;
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], _: bool, action: char) {
        self.ended = true;
        self.soft_reset = intermediates == b"!" && action == 'p';
        if intermediates == b"?" && matches!(action, 'h' | 'l') && params.iter().any(|param| param == [2026]) {
            self.sync = Some(action == 'h');
        }
    }

    fn esc_dispatch(&mut self, _: &[u8], _: bool, _: u8) {
        self.ended = true;
    }

    fn osc_dispatch(&mut self, _: &[&[u8]], _: bool) {
        // Ended by BEL here; one ended by ESC is finished by the `\` after.
        self.ended = true;
    }

    fn unhook(&mut self) {
        self.ended = true;
    }
}

pub struct Terminal {
    /// In a cell because rendering an alternate screen briefly swaps to the
    /// primary one, which alacritty offers no other way to read.
    term: RefCell<Term<Events>>,
    parser: Processor,
    events: Events,
    extra: Extra,
    probe: Parser,
    ground: bool,
    /// An ESC started a sequence that has not ended.
    in_sequence: bool,
    /// The program is inside synchronized output (it began a frame and has
    /// not ended it).
    synchronized: bool,
    probe_soft_reset: bool,
    /// Bytes since the last ground point.
    run: usize,
    skip: Skip,
    /// The size asked for; the grid has at least 2 columns, as alacritty
    /// panics or hangs on wide characters in 1.
    size: (u16, u16),
    /// History older than alacritty's, oldest first, each line as the
    /// bytes that draw it (`trim`); with alacritty's, `history` lines at
    /// most count. Not reflowed on a resize: drawn at the width it had.
    kept: VecDeque<Box<str>>,
    history: usize,
    /// `feed_to_ground`'s buffer, kept: a large allocation each feed cost
    /// more than the parsing in musl's allocator.
    pass: Vec<u8>,
}

impl Default for Terminal {
    fn default() -> Self {
        Self::new()
    }
}

/// Compact value key describing the physical display input modes emitted by
/// `Terminal::display_modes`, allowing callers to skip formatting when unchanged.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct DisplayModesKey {
    app_cursor: bool,
    focus: bool,
    paste: bool,
    app_keypad: bool,
    kitty: u8,
    modify_other_keys: Option<u8>,
    cursor_style: u8,
    tracking: u16,
    pixel_mouse: bool,
}

impl Terminal {
    pub fn new() -> Self {
        Self::with_size(80, 24)
    }

    pub fn with_size(cols: u16, rows: u16) -> Self {
        Self::with_history(cols, rows, SCROLLBACK_LIMIT)
    }

    /// `history` lines of scrollback; a client's mirror needs none.
    pub fn with_history(cols: u16, rows: u16, history: usize) -> Self {
        let size = (cols.max(1), rows.max(1));
        let (cols, rows) = (usize::from(size.0.max(2)), usize::from(size.1));
        let events = Events::default();
        let config = Config {
            scrolling_history: history,
            kitty_keyboard: true,
            ..Config::default()
        };
        let term = Term::new(config, &TermSize::new(cols, rows), events.clone());
        Terminal {
            term: RefCell::new(term),
            parser: Processor::new(),
            events,
            extra: Extra::new(rows),
            probe: Parser::new(),
            pass: Vec::new(),
            ground: true,
            in_sequence: false,
            synchronized: false,
            probe_soft_reset: false,
            run: 0,
            skip: Skip::Off,
            size,
            kept: VecDeque::new(),
            history,
        }
    }

    pub fn size(&self) -> (u16, u16) {
        self.size
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        let (cols, rows) = (cols.max(1), rows.max(1));
        if (cols, rows) == self.size {
            return;
        }
        self.size = (cols, rows);
        self.term.get_mut().resize(TermSize::new(usize::from(cols.max(2)), usize::from(rows)));
        self.extra.region = (0, usize::from(rows));
        self.extra.kept_alt = None;
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        self.feed_to_ground(bytes);
    }

    /// Feeds `bytes` and returns how many of them end at a point where no
    /// escape sequence or UTF-8 character is half done.
    pub fn feed_to_ground(&mut self, bytes: &[u8]) -> usize {
        self.feed_observed(bytes, |_, _| {})
    }

    /// Side effects see the same bounded, cancelled sequences as the grid
    /// parser, so an unfinished OSC cannot grow a separate parser forever.
    pub(crate) fn feed_with_effects(&mut self, bytes: &[u8], parser: &mut Parser, effects: &mut Effects) -> usize {
        self.feed_observed(bytes, |chunk, cancel| {
            if cancel { *parser = Parser::new(); } else { parser.advance(effects, chunk); }
        })
    }

    fn feed_observed(&mut self, bytes: &[u8], mut observe: impl FnMut(&[u8], bool)) -> usize {
        let mut pass = std::mem::take(&mut self.pass);
        pass.reserve(bytes.len());
        let mut cut = 0;
        let mut index = 0;
        while index < bytes.len() {
            let byte = bytes[index];
            match self.skip {
                Skip::Off if byte == 0x1b && self.ground => {
                    self.skip = Skip::Esc;
                    self.ground = false;
                    index += 1;
                    continue;
                }
                // Printable ASCII and common ground C0 controls (\r, \n, \t, BS)
                // leave the probe at ground: batch contiguous runs into one slice copy.
                Skip::Off if self.ground && ((0x20..0x7f).contains(&byte) || matches!(byte, b'\r' | b'\n' | b'\t' | 0x08)) => {
                    let start = index;
                    index += 1;
                    while index < bytes.len() {
                        let b = bytes[index];
                        if (0x20..0x7f).contains(&b) || matches!(b, b'\r' | b'\n' | b'\t' | 0x08) {
                            index += 1;
                        } else {
                            break;
                        }
                    }
                    pass.extend_from_slice(&bytes[start..index]);
                    self.run = 0;
                    cut = index;
                    continue;
                }
                // So is a whole printable UTF-8 character.
                Skip::Off if self.ground && byte >= 0xc2 => {
                    if let Some(len) = printable_char(&bytes[index..]) {
                        let end = index + len;
                        pass.extend_from_slice(&bytes[index..end]);
                        self.run = 0;
                        cut = end;
                        index = end;
                        continue;
                    }
                    self.step(byte, &mut pass);
                }
                Skip::Off => self.step(byte, &mut pass),
                Skip::Esc if byte == b'k' => {
                    self.skip = Skip::In;
                    index += 1;
                    continue;
                }
                // ESC ESC: the second restarts the sequence and the first
                // does nothing, so only the second is held.
                Skip::Esc if byte == 0x1b => {
                    index += 1;
                    continue;
                }
                // A whole CSI of digits and separators (colours, cursor
                // moves: most of a full-screen program's sequences) ends at
                // ground with nothing the probe looks for (no `!`, `?`, C0):
                // passed on without stepping the probe a byte at a time.
                Skip::Esc if byte == b'[' => {
                    if let Some(len) = simple_csi(&bytes[index + 1..]) {
                        let end = index + 1 + len;
                        pass.push(0x1b);
                        pass.extend_from_slice(&bytes[index..end]);
                        self.skip = Skip::Off;
                        self.ground = true;
                        self.in_sequence = false;
                        self.run = 0;
                        cut = end;
                        index = end;
                        continue;
                    }
                    self.skip = Skip::Off;
                    self.step(0x1b, &mut pass);
                    self.step(byte, &mut pass);
                }
                Skip::Esc => {
                    self.skip = Skip::Off;
                    self.step(0x1b, &mut pass);
                    self.step(byte, &mut pass);
                }
                Skip::In | Skip::InEsc if matches!(byte, 0x07 | 0x18 | 0x1a) || (self.skip == Skip::InEsc && byte == b'\\') => {
                    self.skip = Skip::Off;
                    self.ground = true;
                }
                Skip::In | Skip::InEsc => {
                    self.skip = if byte == 0x1b { Skip::InEsc } else { Skip::In };
                    index += 1;
                    continue;
                }
            }
            if self.ground {
                self.run = 0;
                cut = index + 1;
            } else {
                self.run += 1;
                if self.run > MAX_SEQUENCE {
                    // VTE dispatches an OSC even on CAN. Drop the unfinished
                    // parser state first, so truncation cannot execute it.
                    observe(&pass, false);
                    self.flush(&mut pass);
                    observe(&[], true);
                    self.parser = Processor::new();
                    self.step(0x18, &mut pass);
                    self.skip = Skip::In;
                    self.ground = false;
                    self.run = 0;
                }
            }
            if self.probe_soft_reset {
                self.probe_soft_reset = false;
                observe(&pass, false);
                self.flush(&mut pass);
                let mut handler = Tracked {
                    term: self.term.get_mut(),
                    extra: &mut self.extra,
                };
                handler.soft_reset();
            }
            index += 1;
        }
        observe(&pass, false);
        self.flush(&mut pass);
        self.pass = pass;
        if std::mem::take(&mut self.extra.history_cleared) {
            self.kept.clear();
        }
        cut
    }

    fn flush(&mut self, pass: &mut Vec<u8>) {
        let mut handler = Tracked {
            term: self.term.get_mut(),
            extra: &mut self.extra,
        };
        self.parser.advance(&mut handler, pass);
        // Synchronized output is the user's terminal's to hold; this copy
        // applies everything at once.
        if self.parser.sync_timeout().sync_timeout().is_some() {
            self.parser.stop_sync(&mut handler);
        }
        pass.clear();
    }

    fn step(&mut self, byte: u8, pass: &mut Vec<u8>) {
        let mut probe = Probe::default();
        self.probe.advance(&mut probe, &[byte]);
        pass.push(byte);
        let cancel = matches!(byte, 0x18 | 0x1a);
        if byte == 0x1b {
            self.in_sequence = true;
            self.ground = false;
        } else if probe.ended || (probe.executed && (cancel || !self.in_sequence)) {
            self.in_sequence = false;
            self.ground = true;
            self.probe_soft_reset |= probe.soft_reset;
            if let Some(sync) = probe.sync {
                self.synchronized = sync;
            }
        } else {
            self.ground = false;
        }
    }

    /// The program began synchronized output and has not ended it.
    pub fn synchronized(&self) -> bool {
        self.synchronized
    }

    /// No escape sequence or UTF-8 character is in progress.
    pub fn at_ground(&self) -> bool {
        self.ground
    }

    pub fn title(&self) -> String {
        self.events.title.lock().map(|title| title.clone()).unwrap_or_default()
    }

    /// A local terminal host answers queries itself instead of asking the
    /// physical terminal, whose cursor can temporarily point at an overlay.
    pub(crate) fn capture_events(&mut self) {
        *self.events.captured.lock().unwrap() = Some(Vec::new());
    }

    pub(crate) fn stop_capture(&mut self) {
        *self.events.captured.lock().unwrap() = None;
    }

    pub(crate) fn take_events(&self) -> Vec<Event> {
        self.events.captured.lock().unwrap().as_mut().map(std::mem::take).unwrap_or_default()
    }

    /// Restore only compacted history rows into the existing grid. The live
    /// parser, saved cursor, tab stops and mode stacks must stay untouched.
    pub(crate) fn restore_history(&mut self) {
        if self.kept.is_empty() || self.alt_screen() { return; }
        let over = self.kept_over();
        let count = self.kept.len() - over;
        let mut row = Self::with_history(self.size.0, 1, 0);
        row.feed(b"\x1b[?7l");
        let term = self.term.get_mut();
        let grid = term.grid_mut();
        let total = grid.history_size() + count;
        grid.update_history(total);
        grid.initialize_all();
        grid.update_history(self.history);
        for (index, line) in self.kept.iter().skip(over).enumerate() {
            row.feed(b"\x1b[H\x1b[0m\x1b[2K");
            row.feed(line.as_bytes());
            grid[Line(index as i32 - total as i32)] = row.term.borrow().grid()[Line(0)].clone();
        }
        self.kept.clear();
    }

    pub(crate) fn scroll_display(&mut self, lines: i32) {
        if lines > 0 { self.restore_history(); }
        self.term.get_mut().scroll_display(alacritty_terminal::grid::Scroll::Delta(lines));
    }

    pub(crate) fn display_offset(&self) -> usize {
        self.term.borrow().grid().display_offset()
    }

    pub(crate) fn mouse_mode(&self) -> bool {
        self.mode().intersects(TermMode::MOUSE_MODE)
    }

    pub(crate) fn sgr_mouse(&self) -> bool {
        self.mode().contains(TermMode::SGR_MOUSE)
    }

    pub(crate) fn pixel_mouse(&self) -> bool {
        self.extra.modes.contains(&1016)
    }

    pub(crate) fn application_cursor(&self) -> bool {
        self.mode().contains(TermMode::APP_CURSOR)
    }

    pub(crate) fn mouse_report(&self, button: u16, x: u16, y: u16, released: bool) -> Vec<u8> {
        if self.sgr_mouse() || self.pixel_mouse() {
            return format!("\x1b[<{button};{x};{y}{}", if released { 'm' } else { 'M' }).into_bytes();
        }
        let button = if released { 3 | button & 28 } else { button };
        if self.extra.modes.contains(&1015) {
            return format!("\x1b[{};{x};{y}M", button + 32).into_bytes();
        }
        if self.mode().contains(TermMode::UTF8_MOUSE) {
            let mut out = String::from("\x1b[M");
            for value in [button, x, y] {
                let Some(c) = char::from_u32(u32::from(value) + 32) else { return Vec::new(); };
                out.push(c);
            }
            return out.into_bytes();
        }
        if x < 224 && y < 224 && button < 224 {
            vec![0x1b, b'[', b'M', button as u8 + 32, x as u8 + 32, y as u8 + 32]
        } else { Vec::new() }
    }

    /// Visible rows of the local viewport, with their colors and links.
    /// Grid display_offset anchors a scrolled view as new output arrives.
    pub(crate) fn display_rows(&self) -> Vec<Vec<u8>> {
        let term = self.term.borrow();
        let grid = term.grid();
        let offset = grid.display_offset() as i32;
        (0..grid.screen_lines()).map(|row| {
            let mut bytes = String::new();
            render_row(&mut bytes, &grid[Line(row as i32 - offset)], term.columns());
            bytes.into_bytes()
        }).collect()
    }

    pub(crate) fn snapshot_rows_from(&self, previous: &[RowSnapshot]) -> Vec<RowSnapshot> {
        let term = self.term.borrow();
        let grid = term.grid();
        let cols = term.columns();
        let offset = grid.display_offset() as i32;
        (0..grid.screen_lines())
            .map(|row| {
                let line = &grid[Line(row as i32 - offset)];
                let hash = hash_row(line, cols);
                if let Some(prev) = previous.get(row) {
                    if prev.cols == cols && prev.hash == hash && same_row_cells(line, &prev.line, cols) {
                        return prev.clone();
                    }
                }
                RowSnapshot { line: Arc::new(line.clone()), cols, hash }
            })
            .collect()
    }

    /// Diagnostic background only: leave the application grid unchanged.
    pub(crate) fn render_inspected_row(&self, row: usize, background: (u8, u8, u8)) -> Vec<u8> {
        let term = self.term.borrow();
        let grid = term.grid();
        let mut line = grid[Line(row as i32 - grid.display_offset() as i32)].clone();
        let bg = AnsiColor::Spec(Rgb {
            r: background.0,
            g: background.1,
            b: background.2,
        });
        for col in 0..term.columns() {
            line[Column(col)].bg = bg;
            line[Column(col)].flags.remove(Flags::INVERSE);
        }
        let mut out = String::new();
        render_row(&mut out, &line, term.columns());
        out.into_bytes()
    }

    pub(crate) fn render_inspected_partial_row(
        &self,
        row: usize,
        base_bg: (u8, u8, u8),
        patch_bg: (u8, u8, u8),
        touched: &[std::ops::Range<usize>],
    ) -> Vec<u8> {
        let term = self.term.borrow();
        let grid = term.grid();
        let mut line = grid[Line(row as i32 - grid.display_offset() as i32)].clone();
        let base = AnsiColor::Spec(Rgb {
            r: base_bg.0,
            g: base_bg.1,
            b: base_bg.2,
        });
        let patch = AnsiColor::Spec(Rgb {
            r: patch_bg.0,
            g: patch_bg.1,
            b: patch_bg.2,
        });
        for col in 0..term.columns() {
            let changed = touched.iter().any(|range| range.contains(&col));
            line[Column(col)].bg = if changed { patch } else { base };
            line[Column(col)].flags.remove(Flags::INVERSE);
        }
        let mut out = String::new();
        render_row(&mut out, &line, term.columns());
        out.into_bytes()
    }

    /// Copy-mode screen without transferring any history to the client.
    pub(crate) fn render_view(&self) -> Vec<u8> {
        let mut out = String::from("\x18\x1b[?2026h\x1b[0m\x1b(B\x0f\x1b[r\x1b[?6l\x1b[?7l\x1b[4l\x1b[?1049l\x1b[H\x1b[2J");
        for (row, bytes) in self.display_rows().iter().enumerate() {
            let _ = write!(out, "\x1b[{};1H", row + 1);
            out.push_str(&String::from_utf8_lossy(bytes));
        }
        self.render_modes(&mut out);
        out.push_str("\x1b[r\x1b[?6l\x1b[?7l\x1b[4l\x1b[?25l\x1b]2;\x07\x1b[?2026l");
        out.into_bytes()
    }

    pub(crate) fn display_modes_key(&self, pixel_mouse: bool) -> DisplayModesKey {
        let mode = self.mode();
        let tracking = if mode.contains(TermMode::MOUSE_MOTION) {
            1003
        } else if mode.contains(TermMode::MOUSE_DRAG) {
            1002
        } else {
            1000
        };
        DisplayModesKey {
            app_cursor: mode.contains(TermMode::APP_CURSOR),
            focus: mode.contains(TermMode::FOCUS_IN_OUT),
            paste: mode.contains(TermMode::BRACKETED_PASTE),
            app_keypad: mode.contains(TermMode::APP_KEYPAD),
            kitty: self.kitty_flags(),
            modify_other_keys: self.extra.modify_other_keys,
            cursor_style: self.extra.cursor_style,
            tracking,
            pixel_mouse,
        }
    }

    /// Input modes for a physical terminal owned by the client. Drawing is
    /// absolute and never inherits the program's origin/insert/wrap modes.
    pub(crate) fn display_modes(&self, pixel_mouse: bool) -> Vec<u8> {
        let mut out = String::new();
        let mode = self.mode();
        for (flag, number) in [
            (TermMode::APP_CURSOR, 1),
            (TermMode::FOCUS_IN_OUT, 1004),
            (TermMode::BRACKETED_PASTE, 2004),
        ] {
            let _ = write!(out, "\x1b[?{number}{}", if mode.contains(flag) { 'h' } else { 'l' });
        }
        out.push_str(if mode.contains(TermMode::APP_KEYPAD) { "\x1b=" } else { "\x1b>" });
        let _ = write!(out, "\x1b[={}u\x1b[>4;{}m\x1b[{} q", self.kitty_flags(), self.extra.modify_other_keys.unwrap_or(0), self.extra.cursor_style);
        // SGR coordinates match the full application screen. Tracking lets
        // the client catch wheel events even when the shell uses no mouse.
        out.push_str("\x1b[?1000l\x1b[?1002l\x1b[?1003l");
        let tracking = if mode.contains(TermMode::MOUSE_MOTION) { 1003 } else if mode.contains(TermMode::MOUSE_DRAG) { 1002 } else { 1000 };
        let _ = write!(out, "\x1b[?{tracking}h");
        // Ghostty resets to X10 when ANY encoding is disabled. Reset the
        // alternatives first, then enable the chosen encoding last.
        out.push_str("\x1b[?1005l\x1b[?1006l\x1b[?1015l\x1b[?1016l\x1b[?1007l");
        let _ = write!(out, "\x1b[?{}h", if pixel_mouse { 1016 } else { 1006 });
        out.into_bytes()
    }

    fn mode(&self) -> TermMode {
        *self.term.borrow().mode()
    }

    pub fn alt_screen(&self) -> bool {
        self.mode().contains(TermMode::ALT_SCREEN)
    }

    pub fn cursor_visible(&self) -> bool {
        self.mode().contains(TermMode::SHOW_CURSOR)
    }

    pub fn origin_mode(&self) -> bool {
        self.mode().contains(TermMode::ORIGIN)
    }

    pub fn insert_mode(&self) -> bool {
        self.mode().contains(TermMode::INSERT)
    }

    /// Kitty keyboard flags in effect.
    pub fn kitty_flags(&self) -> u8 {
        let shift = TermMode::DISAMBIGUATE_ESC_CODES.bits().trailing_zeros();
        ((self.mode() & TermMode::KITTY_KEYBOARD_PROTOCOL).bits() >> shift) as u8
    }

    pub(crate) fn extended_keyboard(&self) -> bool {
        self.kitty_flags() != 0 || self.extra.modify_other_keys.is_some()
    }

    pub fn scroll_region(&self) -> (usize, usize) {
        self.extra.region
    }

    pub fn cursor(&self) -> (usize, usize) {
        let point = self.term.borrow().grid().cursor.point;
        (point.line.0.max(0) as usize, point.column.0)
    }

    /// Whether the next character goes on a new line: the cursor is past
    /// the last column with autowrap on. (With it off the emulator still
    /// marks the cursor so, but the next character only overwrites that
    /// column, and no client screen could be made to carry the mark: every
    /// screens-only update then failed `same_screen` and went as a repaint,
    /// twice the bytes and a flash.)
    pub fn pending_wrap(&self) -> bool {
        let term = self.term.borrow();
        term.grid().cursor.input_needs_wrap && term.mode().contains(TermMode::LINE_WRAP)
    }

    pub fn pen(&self) -> Attr {
        Attr::of(&self.term.borrow().grid().cursor.template)
    }

    /// While output is quiet (the server calls it): moves history past
    /// `RECENT_HISTORY` out of alacritty's cells into `kept`, and gives back
    /// the rows alacritty allocated ahead (it grows history a thousand rows
    /// at a time). alacritty keeps its whole history limit meanwhile, so no
    /// way of scrolling loses a line. False when it cannot (the alternate
    /// screen is in use: the history is the primary's).
    pub fn trim(&mut self) -> bool {
        self.pass = Vec::new();
        let term = self.term.get_mut();
        if term.mode().contains(TermMode::ALT_SCREEN) || term.grid().display_offset() > 0 {
            return false;
        }
        let history = term.grid().history_size();
        if history > RECENT_HISTORY {
            let cols = term.columns();
            for back in (RECENT_HISTORY + 1..=history).rev() {
                let mut line = String::new();
                render_row(&mut line, &term.grid()[Line(-(back as i32))], cols);
                self.kept.push_back(line.into_boxed_str());
            }
            term.grid_mut().update_history(RECENT_HISTORY);
        }
        term.grid_mut().truncate();
        term.grid_mut().update_history(self.history);
        let recent = term.grid().history_size();
        while self.kept.len() + recent > self.history {
            self.kept.pop_front();
        }
        true
    }

    /// Lines of `kept` past the history limit (alacritty's grew since).
    fn kept_over(&self) -> usize {
        (self.kept.len() + self.term.borrow().grid().history_size()).saturating_sub(self.history)
    }

    pub fn scrollback_len(&self) -> usize {
        self.kept.len() - self.kept_over() + self.term.borrow().grid().history_size()
    }

    /// Text of a history line, oldest first.
    pub fn scrollback_line(&self, index: usize) -> String {
        let kept = self.kept.len() - self.kept_over();
        if index < kept {
            return drawn_text(&self.kept[self.kept_over() + index]);
        }
        let index = index - kept;
        let term = self.term.borrow();
        let history = term.grid().history_size();
        if index >= history {
            return String::new();
        }
        row_text(&term.grid()[Line(index as i32 - history as i32)], term.columns())
    }

    pub fn screen_line(&self, row: usize) -> String {
        let term = self.term.borrow();
        if row >= term.screen_lines() {
            return String::new();
        }
        row_text(&term.grid()[Line(row as i32)], term.columns())
    }

    pub fn cell(&self, row: usize, col: usize) -> Option<Cell> {
        let term = self.term.borrow();
        (row < term.screen_lines() && col < term.columns()).then(|| Cell::of(&term.grid()[Line(row as i32)][Column(col)]))
    }

    /// True when the row holds nothing but spaces at or right of `col`.
    pub fn blank_from(&self, row: usize, col: usize) -> bool {
        let term = self.term.borrow();
        row < term.screen_lines() && (col..term.columns()).all(|c| matches!(term.grid()[Line(row as i32)][Column(c)].c, ' ' | '\t'))
    }

    /// The whole state as bytes for a fresh terminal of the same size: up
    /// to `scrollback` lines of history, the primary screen, the alternate
    /// screen if in use, the scroll region, the modes and the cursor.
    pub fn render(&self, scrollback: usize) -> Vec<u8> {
        let mut out = String::new();
        out.push_str("\x18\x1b[?2026h\x1b[0m\x1b(B\x0f\x1b[r\x1b[?6l\x1b[?7h\x1b[4l\x1b[?1049l\x1b[H\x1b[2J");
        let flags = KeyboardModes::from_bits_truncate(self.kitty_flags());
        let rows = {
            let mut term = self.term.borrow_mut();
            // The primary screen is only readable while it is active: swap
            // to it and back, then put the alternate screen back as it was
            // (entering it again clears it).
            let alt = if term.mode().contains(TermMode::ALT_SCREEN) {
                // Swapping re-applies the stack's top, which `CSI = … u`
                // may have changed; the flags are put back too.
                let grid = term.grid().clone();
                term.swap_alt();
                Some((grid, flags))
            } else {
                None
            };
            let (cols, rows) = (term.columns(), term.screen_lines());
            let history = scrollback.min(term.grid().history_size());
            let usable = (self.kept.len() + term.grid().history_size()).min(self.history) - term.grid().history_size().min(self.history);
            let kept = scrollback.saturating_sub(history).min(usable);
            for line in self.kept.range(self.kept.len() - kept..) {
                out.push_str(line);
                out.push_str("\r\n");
            }
            if history + kept > 0 {
                for back in (1..=history).rev() {
                    render_row(&mut out, &term.grid()[Line(-(back as i32))], cols);
                    out.push_str("\r\n");
                }
                for _ in 1..rows {
                    out.push('\n');
                }
            }
            render_screen(&mut out, term.grid());
            if let Some((grid, flags)) = alt {
                let saved = term.grid().cursor.point;
                let _ = write!(out, "\x1b[{};{}H\x1b[?1049h\x1b[H\x1b[2J", saved.line.0 + 1, saved.column.0 + 1);
                term.swap_alt();
                *term.grid_mut() = grid;
                term.set_keyboard_mode(flags, KeyboardModesApplyBehavior::Replace);
                render_screen(&mut out, term.grid());
            }
            rows
        };
        let (top, bottom) = self.extra.region;
        if top != 0 || bottom != rows {
            let _ = write!(out, "\x1b[{};{}r", top + 1, bottom);
        }
        self.render_modes(&mut out);
        out.push_str(&String::from_utf8_lossy(&self.cursor_sequence()));
        out.push_str("\x1b[?2026l");
        out.into_bytes()
    }

    fn render_modes(&self, out: &mut String) {
        out.push_str(&self.modes_text());
        let title: String = self.title().chars().take(1024).collect();
        if !title.is_empty() {
            let _ = write!(out, "\x1b]2;{title}\x07");
        }
    }

    /// The modes as `render` sets them, without the title.
    fn modes_text(&self) -> String {
        let mut out = String::new();
        let mode = self.mode();
        for (flag, number) in [
            (TermMode::APP_CURSOR, 1),
            (TermMode::MOUSE_REPORT_CLICK, 1000),
            (TermMode::MOUSE_DRAG, 1002),
            (TermMode::MOUSE_MOTION, 1003),
            (TermMode::FOCUS_IN_OUT, 1004),
            (TermMode::UTF8_MOUSE, 1005),
            (TermMode::SGR_MOUSE, 1006),
            (TermMode::BRACKETED_PASTE, 2004),
        ] {
            if mode.contains(flag) {
                let _ = write!(out, "\x1b[?{number}h");
            }
        }
        for number in &self.extra.modes {
            let _ = write!(out, "\x1b[?{number}h");
        }
        if self.extra.alternate_scroll {
            out.push_str("\x1b[?1007h");
        }
        if !mode.contains(TermMode::LINE_WRAP) {
            out.push_str("\x1b[?7l");
        }
        if mode.contains(TermMode::INSERT) {
            out.push_str("\x1b[4h");
        }
        if mode.contains(TermMode::LINE_FEED_NEW_LINE) {
            out.push_str("\x1b[20h");
        }
        if mode.contains(TermMode::APP_KEYPAD) {
            out.push_str("\x1b=");
        }
        if mode.contains(TermMode::ORIGIN) {
            out.push_str("\x1b[?6h");
        }
        if !mode.contains(TermMode::SHOW_CURSOR) {
            out.push_str("\x1b[?25l");
        }
        if self.extra.cursor_style != 0 {
            let _ = write!(out, "\x1b[{} q", self.extra.cursor_style);
        }
        if self.kitty_flags() != 0 {
            let _ = write!(out, "\x1b[>{}u", self.kitty_flags());
        }
        if let Some(level) = self.extra.modify_other_keys {
            let _ = write!(out, "\x1b[>4;{level}m");
        }
        out
    }

    /// What sets the modes of `prev` to these, other than origin and insert
    /// mode; None for a change only a repaint makes (the kitty keyboard
    /// stack, modifyOtherKeys).
    fn mode_changes(&self, prev: &Terminal) -> Option<String> {
        if self.kitty_flags() != prev.kitty_flags() || self.extra.modify_other_keys != prev.extra.modify_other_keys {
            return None;
        }
        let (now, was) = (self.mode(), prev.mode());
        let mut out = String::new();
        let mut private = |on: bool, before: bool, number: u16| {
            if on != before {
                let _ = write!(out, "\x1b[?{number}{}", if on { 'h' } else { 'l' });
            }
        };
        // Emit disables before enables for mouse tracking/encoding modes so
        // switching e.g. 1002 -> 1000 never turns off mouse reporting after
        // enabling the new mode.
        let tracked = [
            (TermMode::APP_CURSOR, 1),
            (TermMode::LINE_WRAP, 7),
            (TermMode::SHOW_CURSOR, 25),
            (TermMode::MOUSE_REPORT_CLICK, 1000),
            (TermMode::MOUSE_DRAG, 1002),
            (TermMode::MOUSE_MOTION, 1003),
            (TermMode::FOCUS_IN_OUT, 1004),
            (TermMode::UTF8_MOUSE, 1005),
            (TermMode::SGR_MOUSE, 1006),
            (TermMode::BRACKETED_PASTE, 2004),
        ];
        for (flag, number) in tracked {
            if !now.contains(flag) && was.contains(flag) {
                private(false, true, number);
            }
        }
        for number in &prev.extra.modes {
            if !self.extra.modes.contains(number) {
                private(false, true, *number);
            }
        }
        for (flag, number) in tracked {
            if now.contains(flag) && !was.contains(flag) {
                private(true, false, number);
            }
        }
        for number in &self.extra.modes {
            if !prev.extra.modes.contains(number) {
                private(true, false, *number);
            }
        }
        private(self.extra.alternate_scroll, prev.extra.alternate_scroll, 1007);
        if now.contains(TermMode::LINE_FEED_NEW_LINE) != was.contains(TermMode::LINE_FEED_NEW_LINE) {
            out.push_str(if now.contains(TermMode::LINE_FEED_NEW_LINE) { "\x1b[20h" } else { "\x1b[20l" });
        }
        if now.contains(TermMode::APP_KEYPAD) != was.contains(TermMode::APP_KEYPAD) {
            out.push_str(if now.contains(TermMode::APP_KEYPAD) { "\x1b=" } else { "\x1b>" });
        }
        if self.extra.cursor_style != prev.extra.cursor_style {
            let _ = write!(out, "\x1b[{} q", self.extra.cursor_style);
        }
        Some(out)
    }

    /// Whether `other` shows the same screen: cells, cursor, region, modes.
    pub fn same_screen(&self, other: &Terminal) -> bool {
        self.size() == other.size()
            && self.alt_screen() == other.alt_screen()
            && self.cursor() == other.cursor()
            && self.pending_wrap() == other.pending_wrap()
            && self.scroll_region() == other.scroll_region()
            && self.modes_text() == other.modes_text()
            && self.title().chars().take(1024).eq(other.title().chars().take(1024))
            && self.same_rows(other)
    }

    /// The state a managed viewer needs. Hidden cursor/pen/region changes
    /// stay on the server; the next visible update restores their latest
    /// values before any later text is drawn.
    pub(crate) fn same_view(&self, other: &Terminal) -> bool {
        self.size() == other.size()
            && self.alt_screen() == other.alt_screen()
            && (!self.cursor_visible() || self.cursor() == other.cursor())
            && self.modes_text() == other.modes_text()
            && self.title().chars().take(1024).eq(other.title().chars().take(1024))
            && self.same_rows(other)
    }

    /// Whether `other` matches what `self` currently displays, including when
    /// `self` is scrolled back into history (`display_offset() > 0`).
    pub(crate) fn same_display_view(&self, other: &Terminal) -> bool {
        let offset = self.display_offset();
        if offset == 0 {
            return self.same_view(other);
        }
        if self.size() != other.size() || other.alt_screen() || other.cursor_visible() || !other.title().is_empty() {
            return false;
        }
        if other.mode().intersects(TermMode::LINE_WRAP | TermMode::ORIGIN | TermMode::INSERT | TermMode::SHOW_CURSOR) {
            return false;
        }
        let (now, was) = (self.term.borrow(), other.term.borrow());
        let cols = usize::from(self.size.0.max(2));
        let off = offset as i32;
        let rows_match = (0..now.screen_lines()).all(|row| {
            same_row_cells(&now.grid()[Line(row as i32 - off)], &was.grid()[Line(row as i32)], cols)
        });
        drop((now, was));
        rows_match && self.view_modes_match(other)
    }

    fn view_modes_match(&self, other: &Terminal) -> bool {
        let (a, b) = (self.mode(), other.mode());
        let mask = TermMode::APP_CURSOR
            | TermMode::APP_KEYPAD
            | TermMode::MOUSE_REPORT_CLICK
            | TermMode::MOUSE_DRAG
            | TermMode::MOUSE_MOTION
            | TermMode::FOCUS_IN_OUT
            | TermMode::UTF8_MOUSE
            | TermMode::SGR_MOUSE
            | TermMode::BRACKETED_PASTE
            | TermMode::LINE_FEED_NEW_LINE;
        (a & mask) == (b & mask)
            && self.extra.modes == other.extra.modes
            && self.extra.alternate_scroll == other.extra.alternate_scroll
            && self.kitty_flags() == other.kitty_flags()
            && self.extra.modify_other_keys == other.extra.modify_other_keys
            && self.extra.cursor_style == other.extra.cursor_style
    }

    /// Like `diff_from`, but diffs the currently visible viewport directly when
    /// `display_offset() > 0` without allocating a temporary projected Terminal.
    pub(crate) fn diff_view_from(&self, prev: &Terminal) -> Option<Vec<u8>> {
        let offset = self.display_offset();
        if offset == 0 {
            return self.diff_from(prev);
        }
        if self.size() != prev.size() || prev.alt_screen() {
            return None;
        }
        let modes = self.mode_changes(prev)?;
        let (now_term, was_term) = (self.term.borrow(), prev.term.borrow());
        let (cols, rows) = (now_term.columns(), now_term.screen_lines());
        let off = offset as i32;
        let hc: Vec<u64> = (0..rows).map(|r| hash_row(&now_term.grid()[Line(r as i32 - off)], cols)).collect();
        let ho: Vec<u64> = (0..rows).map(|r| hash_row(&was_term.grid()[Line(r as i32)], cols)).collect();
        let diff_body = |old_rows: &[(&Row<GridCell>, u64)], mut pen: Attr| -> String {
            let mut body = String::new();
            for (row, &(old_line, old_hash)) in old_rows.iter().enumerate() {
                let cur_line = &now_term.grid()[Line(row as i32 - off)];
                if hc[row] == old_hash && same_row_cells(cur_line, old_line, cols) {
                    continue;
                }
                if let Some(plan) = plan_row_diff(row, cur_line, Some(old_line), cols, pen) {
                    body.push_str(&plan.bytes);
                    pen = plan.pen;
                }
            }
            body
        };
        let blank = Row::new(cols);
        let blank_hash = hash_row(&blank, cols);
        let plain_refs: Vec<(&Row<GridCell>, u64)> = (0..rows)
            .map(|r| (&was_term.grid()[Line(r as i32)], ho[r]))
            .collect();
        let mut best_body = diff_body(&plain_refs, Attr::default());
        if let Some((k, a, b)) = scroll_change_with_blank(&hc, &ho, Some(blank_hash)) {
            let (top, bottom) = if k > 0 { (a, b - 1 + k as usize) } else { ((a as isize + k) as usize, b - 1) };
            let n = k.unsigned_abs();
            let mut candidate = String::new();
            let _ = write!(
                candidate,
                "\x1b[{};{}r\x1b[{};1H\x1b[{}{}\x1b[r",
                top + 1,
                bottom + 1,
                top + 1,
                n,
                if k > 0 { 'S' } else { 'T' }
            );
            let mut moved_refs = plain_refs;
            let region = moved_refs[top..=bottom].to_vec();
            for (i, slot) in moved_refs[top..=bottom].iter_mut().enumerate() {
                let from = i as isize + k;
                *slot = if from >= 0 && (from as usize) < region.len() {
                    region[from as usize]
                } else {
                    (&blank, blank_hash)
                };
            }
            candidate.push_str(&diff_body(&moved_refs, Attr::default()));
            if candidate.len() < best_body.len() {
                best_body = candidate;
            }
        }
        drop((now_term, was_term));
        let mut out = String::from("\x18\x1b[?2026h\x1b[0m\x1b(B\x0f\x1b[?6l\x1b[4l\x1b[?7l");
        out.push_str(&best_body);
        out.push_str(&modes);
        if !prev.title().is_empty() {
            out.push_str("\x1b]2;\x07");
        }
        out.push_str("\x1b[r\x1b[?6l\x1b[?7l\x1b[4l\x1b[?25l\x1b[?2026l");
        Some(out.into_bytes())
    }

    fn same_rows(&self, other: &Terminal) -> bool {
        let (now, was) = (self.term.borrow(), other.term.borrow());
        let cols = usize::from(self.size.0.max(2));
        (0..now.screen_lines()).all(|row| {
            same_row_cells(&now.grid()[Line(row as i32)], &was.grid()[Line(row as i32)], cols)
        })
    }

    /// Bytes that turn `prev` (the screen a terminal shows) into this one:
    /// a block of rows scrolled where that saves wire bytes, changed cell
    /// runs or whole-row/EL updates per modified row, then region, title and
    /// cursor. None when only a repaint will do (a size, alternate screen or
    /// mode-stack change).
    pub fn diff_from(&self, prev: &Terminal) -> Option<Vec<u8>> {
        if self.size() != prev.size() || self.alt_screen() != prev.alt_screen() {
            return None;
        }
        let modes = self.mode_changes(prev)?;
        let (now_term, was_term) = (self.term.borrow(), prev.term.borrow());
        let (cols, rows) = (now_term.columns(), now_term.screen_lines());
        // Row hashes filter unchanged rows up front and feed scroll detection
        // without allocating per-cell vectors across the whole screen.
        let hc: Vec<u64> = (0..rows).map(|r| hash_row(&now_term.grid()[Line(r as i32)], cols)).collect();
        let ho: Vec<u64> = (0..rows).map(|r| hash_row(&was_term.grid()[Line(r as i32)], cols)).collect();
        let diff_body = |old_rows: &[(&Row<GridCell>, u64)], mut pen: Attr| -> String {
            let mut body = String::new();
            for (row, &(old_line, old_hash)) in old_rows.iter().enumerate() {
                let cur_line = &now_term.grid()[Line(row as i32)];
                if hc[row] == old_hash && same_row_cells(cur_line, old_line, cols) {
                    continue;
                }
                if let Some(plan) = plan_row_diff(row, cur_line, Some(old_line), cols, pen) {
                    body.push_str(&plan.bytes);
                    pen = plan.pen;
                }
            }
            body
        };
        let blank = Row::new(cols);
        let blank_hash = hash_row(&blank, cols);
        let plain_refs: Vec<(&Row<GridCell>, u64)> = (0..rows)
            .map(|r| (&was_term.grid()[Line(r as i32)], ho[r]))
            .collect();
        let mut best_body = diff_body(&plain_refs, Attr::default());
        let mut scroll_used = false;
        if let Some((k, a, b)) = scroll_change_with_blank(&hc, &ho, Some(blank_hash)) {
            // Rows a..b take old rows a+k..b+k: scroll the region only when
            // the control sequence + remaining cell diffs beat in-place diffs.
            let (top, bottom) = if k > 0 { (a, b - 1 + k as usize) } else { ((a as isize + k) as usize, b - 1) };
            let n = k.unsigned_abs();
            let mut candidate = String::new();
            let _ = write!(
                candidate,
                "\x1b[{};{}r\x1b[{};1H\x1b[{}{}\x1b[r",
                top + 1,
                bottom + 1,
                top + 1,
                n,
                if k > 0 { 'S' } else { 'T' }
            );
            let mut moved_refs = plain_refs;
            let region = moved_refs[top..=bottom].to_vec();
            for (offset, slot) in moved_refs[top..=bottom].iter_mut().enumerate() {
                let from = offset as isize + k;
                *slot = if from >= 0 && (from as usize) < region.len() {
                    region[from as usize]
                } else {
                    (&blank, blank_hash)
                };
            }
            candidate.push_str(&diff_body(&moved_refs, Attr::default()));
            if candidate.len() < best_body.len() {
                best_body = candidate;
                scroll_used = true;
            }
        }
        let newly_blank = (0..rows)
            .filter(|&r| {
                hc[r] == blank_hash
                    && ho[r] != blank_hash
                    && row_content_end(&now_term.grid()[Line(r as i32)], cols) == 0
            })
            .count();
        let total_blank = hc.iter().filter(|&&h| h == blank_hash).count();
        if best_body.len() > 6 && newly_blank >= 2 && total_blank * 2 >= rows {
            let blank_refs = vec![(&blank, blank_hash); rows];
            let mut cleared = String::from("\x1b[H\x1b[J");
            cleared.push_str(&diff_body(&blank_refs, Attr::default()));
            if cleared.len() < best_body.len() {
                best_body = cleared;
                scroll_used = false;
            }
        }
        drop((now_term, was_term));
        // Autowrap off too while drawing: a terminal that draws a run of
        // non-ASCII cells wider than here (`WIDE_RUN`) must not wrap or
        // scroll with it at the right edge.
        let mut out = String::from("\x18\x1b[?2026h\x1b[0m\x1b(B\x0f\x1b[?6l\x1b[4l\x1b[?7l");
        out.push_str(&best_body);
        let (top, bottom) = self.extra.region;
        if top != 0 || bottom != rows {
            let _ = write!(out, "\x1b[{};{}r", top + 1, bottom);
        } else if !scroll_used && (prev.extra.region != (0, rows) || !prev.at_ground()) {
            out.push_str("\x1b[r");
        }
        // Origin, insert mode and autowrap were turned off to draw; the
        // rest only where they changed (`CSI > u` pushes a kitty stack
        // entry: never sent again for the same flags).
        let mode = self.mode();
        if mode.contains(TermMode::LINE_WRAP) {
            out.push_str("\x1b[?7h");
        }
        if mode.contains(TermMode::ORIGIN) {
            out.push_str("\x1b[?6h");
        }
        if mode.contains(TermMode::INSERT) {
            out.push_str("\x1b[4h");
        }
        out.push_str(&modes);
        let title: String = self.title().chars().take(1024).collect();
        if !title.chars().eq(prev.title().chars().take(1024)) {
            let _ = write!(out, "\x1b]2;{title}\x07");
        }
        out.push_str(&String::from_utf8_lossy(&self.cursor_sequence()));
        out.push_str("\x1b[?2026l");
        Some(out.into_bytes())
    }

    /// Repaints columns `from..to` of one row as the program left them,
    /// without moving anything else; the caller restores the cursor.
    pub fn render_span(&self, row: usize, from: usize, to: usize) -> Vec<u8> {
        self.span(row, from, to, false, false, 1)
    }

    /// The same span drawn faint, to show the screen is not live.
    pub fn render_span_dimmed(&self, row: usize, from: usize, to: usize) -> Vec<u8> {
        self.span(row, from, to, true, false, 1)
    }

    /// `delta`: a change of pen sets only what changed when nothing needs
    /// turning off (a screen update's run of colours costs a colour each).
    /// `wide_run`: the column is set again after at most this many
    /// non-ASCII cells in a row, and where such a run ends.
    fn span(&self, row: usize, from: usize, to: usize, dim: bool, delta: bool, wide_run: usize) -> Vec<u8> {
        let term = self.term.borrow();
        let cols = term.columns();
        if row >= term.screen_lines() {
            return Vec::new();
        }
        let line = &term.grid()[Line(row as i32)];
        let to = to.min(cols);
        let mut from = from.min(to);
        if from > 0 && from < cols && line[Column(from)].flags.contains(Flags::WIDE_CHAR_SPACER) {
            from -= 1;
        }
        let mut out = String::from("\x1b(B\x0f");
        let _ = write!(out, "\x1b[{};{}H", row + 1, from + 1);
        let mut attr = None;
        let mut link: Option<alacritty_terminal::term::cell::Hyperlink> = None;
        let mut col = from;
        let mut run = 0;
        while col < to {
            let cell = &line[Column(col)];
            let mut ours = Attr::of(cell);
            if dim {
                ours.flags = (ours.flags | DIM) & !BOLD;
            }
            if attr != Some(ours) {
                match attr {
                    Some(old) if delta => write_sgr_from(&mut out, &old, &ours),
                    _ => {
                        let sgr = format_sgr_full(&ours);
                        if sgr.is_empty() {
                            out.push_str("\x1b[0m");
                        } else {
                            out.push_str(sgr.as_str());
                        }
                    }
                }
                attr = Some(ours);
            }
            if cell.extra.is_some() || link.is_some() {
                let cell_link = cell.hyperlink();
                let same_link = match (&cell_link, &link) {
                    (None, None) => true,
                    (Some(a), Some(b)) => a.id() == b.id() && a.uri() == b.uri(),
                    _ => false,
                };
                if !same_link {
                    match &cell_link {
                        Some(hl) => {
                            let _ = write!(out, "\x1b]8;id={};{}\x1b\\", hl.id(), hl.uri());
                        }
                        None => out.push_str("\x1b]8;;\x1b\\"),
                    }
                    link = cell_link;
                }
            }
            push_cell(&mut out, cell);
            col += if cell.flags.contains(Flags::WIDE_CHAR) { 2 } else { 1 };
            // The column set again where a run of non-ASCII cells ends, or
            // every `wide_run` of them (a terminal that draws them at
            // another width puts what follows right, and strays at most
            // that many columns): after each, a bar of blocks was twice
            // its bytes in column moves.
            if cell.c.is_ascii() && cell.zerowidth().is_none_or(<[char]>::is_empty) {
                run = 0;
            } else {
                run += 1;
                // Near the span's end after each: what follows it is not
                // redrawn, so a run drawn wider would leave its overlap.
                if col < cols
                    && (run >= wide_run || col + wide_run > to || (col < to && line[Column(col)].c.is_ascii()))
                {
                    let _ = write!(out, "\x1b[{}G", col + 1);
                    run = 0;
                }
            }
        }
        if link.is_some() {
            out.push_str("\x1b]8;;\x1b\\");
        }
        out.push_str("\x1b[0m");
        out.into_bytes()
    }

    /// Repaints one cell as the program left it; the pen is the caller's to
    /// set afterwards.
    pub fn render_cell(&self, row: usize, col: usize) -> Vec<u8> {
        let col = col.min(usize::from(self.size().0) - 1);
        self.render_span(row, col, col + 1)
    }

    /// Puts the pen, character sets and cursor back where the program left
    /// them, without DECSC/DECRC, which would clobber the program's own save.
    pub fn cursor_sequence(&self) -> Vec<u8> {
        let term = self.term.borrow();
        let grid = term.grid();
        let cursor = &grid.cursor;
        let mut row = cursor.point.line.0.max(0) as usize;
        if term.mode().contains(TermMode::ORIGIN) {
            row = row.saturating_sub(self.extra.region.0);
        }
        let mut out = String::from("\x1b(B\x0f");
        if cursor.input_needs_wrap && term.mode().contains(TermMode::LINE_WRAP) {
            // The cursor sits past the last column; the only way to get a
            // terminal there is to print that column's character again.
            let line = &grid[cursor.point.line];
            let mut col = term.columns() - 1;
            if col > 0 && line[Column(col)].flags.contains(Flags::WIDE_CHAR_SPACER) {
                col -= 1;
            }
            let cell = &line[Column(col)];
            let _ = write!(out, "\x1b[{};{}H\x1b[0m{}", row + 1, col + 1, sgr_string(&Attr::of(cell)));
            push_cell(&mut out, cell);
        } else {
            let _ = write!(out, "\x1b[{};{}H", row + 1, cursor.point.column.0 + 1);
        }
        out.push_str("\x1b[0m");
        out.push_str(&sgr_string(&Attr::of(&cursor.template)));
        let graphics = |index| cursor.charsets[index] == StandardCharset::SpecialCharacterAndLineDrawing;
        out.push_str(if graphics(CharsetIndex::G0) { "\x1b(0" } else { "\x1b(B" });
        out.push_str(if graphics(CharsetIndex::G1) { "\x1b)0" } else { "\x1b)B" });
        out.push(if self.extra.shifted { '\x0e' } else { '\x0f' });
        out.into_bytes()
    }

    /// Bytes that turn off every mode the program enabled, used when the
    /// client hands its tty back to the local shell.
    pub fn reset_sequence(&self) -> Vec<u8> {
        let mode = self.mode();
        let mut out = String::from("\x1b[?2026l\x1b[0m\x1b[r");
        // Pops more entries than any program pushes: the stack empties.
        let kitty = if self.extra.kitty_used { "\x1b[<99u" } else { "" };
        out.push_str(kitty);
        if mode.contains(TermMode::ALT_SCREEN) {
            out.push_str("\x1b[?1049l");
            out.push_str(kitty);
        }
        out.push_str("\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1015l\x1b[?1016l");
        out.push_str("\x1b[?1004l\x1b[?2004l\x1b[?1l\x1b>\x1b[?25h\x1b(B\x0f");
        if self.extra.alternate_scroll {
            out.push_str("\x1b[?1007l");
        }
        if self.extra.modify_other_keys.is_some() {
            out.push_str("\x1b[>4m");
        }
        if self.extra.cursor_style != 0 {
            out.push_str("\x1b[0 q");
        }
        for number in &self.extra.modes {
            if !matches!(number, 1015 | 1016) {
                let _ = write!(out, "\x1b[?{number}l");
            }
        }
        if !mode.contains(TermMode::LINE_WRAP) {
            out.push_str("\x1b[?7h");
        }
        out.into_bytes()
    }
}

fn push_cell(out: &mut String, cell: &GridCell) {
    let ch = cell_char(cell);
    out.push(if ch == SPACER { ' ' } else { ch });
    for mark in cell.zerowidth().unwrap_or_default() {
        out.push(*mark);
    }
}

/// The text a line kept as drawing bytes (`render_row`) shows: its escape
/// sequences left out, a move to a column (past a wide character's spacer)
/// as spaces.
fn drawn_text(line: &str) -> String {
    let mut out = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('[') => {
                let mut params = String::new();
                for c in chars.by_ref() {
                    if ('\x40'..='\x7e').contains(&c) {
                        if c == 'G' {
                            let col: usize = params.parse().unwrap_or(1);
                            while out.chars().count() + 1 < col {
                                out.push(' ');
                            }
                        }
                        break;
                    }
                    params.push(c);
                }
            }
            // A string (a link's OSC 8): to its terminator.
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\x07' || (c == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out.trim_end_matches(' ').to_string()
}

fn row_text(row: &Row<GridCell>, cols: usize) -> String {
    let mut out = String::new();
    for col in 0..cols {
        let cell = &row[Column(col)];
        if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
            continue;
        }
        push_cell(&mut out, cell);
    }
    out.trim_end_matches(' ').to_string()
}

fn render_screen(out: &mut String, grid: &Grid<GridCell>) {
    for row in 0..grid.screen_lines() {
        let _ = write!(out, "\x1b[{};1H", row + 1);
        render_row(out, &grid[Line(row as i32)], grid.columns());
    }
}

fn is_default_blank(cell: &GridCell) -> bool {
    matches!(cell.c, ' ' | '\t')
        && cell.fg == AnsiColor::Named(NamedColor::Foreground)
        && cell.bg == AnsiColor::Named(NamedColor::Background)
        && (cell.flags - Flags::WRAPLINE).is_empty()
        && cell.zerowidth().is_none()
        && cell.hyperlink().is_none()
        && cell.underline_color().is_none()
}

/// One row, from column 1 where the cursor is: cells, links, the line's end.
fn render_row(out: &mut String, row: &Row<GridCell>, cols: usize) {
    let mut end = cols;
    while end > 0 && is_default_blank(&row[Column(end - 1)]) {
        end -= 1;
    }
    let mut attr = Attr::default();
    let mut link: Option<alacritty_terminal::term::cell::Hyperlink> = None;
    out.push_str("\x1b[0m");
    let mut drift = false;
    for col in 0..end {
        let cell = &row[Column(col)];
        if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
            continue;
        }
        if drift {
            let _ = write!(out, "\x1b[{}G", col + 1);
            drift = false;
        }
        let cell_link = cell.hyperlink();
        let link_changed = match (&cell_link, &link) {
            (None, None) => false,
            (Some(a), Some(b)) => a.id() != b.id() || a.uri() != b.uri(),
            _ => true,
        };
        if link_changed {
            match &cell_link {
                Some(l) => {
                    let _ = write!(out, "\x1b]8;id={};{}\x1b\\", l.id(), l.uri());
                }
                None => out.push_str("\x1b]8;;\x1b\\"),
            }
            link = cell_link;
        }
        let ours = Attr::of(cell);
        if ours != attr {
            let sgr = format_sgr_full(&ours);
            if sgr.is_empty() {
                out.push_str("\x1b[0m");
            } else {
                out.push_str(sgr.as_str());
            }
            attr = ours;
        }
        push_cell(out, cell);
        if !cell.c.is_ascii() || cell.zerowidth().is_some_and(|z| !z.is_empty()) {
            drift = true;
        }
    }
    if link.is_some() {
        out.push_str("\x1b]8;;\x1b\\");
    }
    out.push_str("\x1b[0m");
    if end < cols {
        if drift {
            let _ = write!(out, "\x1b[{}G", end + 1);
        }
        out.push_str("\x1b[K");
    }
}

/// Minimum byte advantage required to split two nearby changed runs with a
/// cursor jump instead of bridging across the unchanged cells between them.
const MERGE_MARGIN: usize = 2;

#[inline]
fn push_usize(out: &mut String, mut n: usize) {
    let mut digits = [0u8; 20];
    let mut idx = digits.len();
    loop {
        idx -= 1;
        digits[idx] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    for &b in &digits[idx..] {
        out.push(b as char);
    }
}

#[inline]
fn push_cup(out: &mut String, row_1: usize, col_1: usize) {
    out.push_str("\x1b[");
    push_usize(out, row_1);
    out.push(';');
    push_usize(out, col_1);
    out.push('H');
}

#[inline]
fn push_cha(out: &mut String, col_1: usize) {
    out.push_str("\x1b[");
    push_usize(out, col_1);
    out.push('G');
}

fn row_content_end(line: &Row<GridCell>, cols: usize) -> usize {
    let mut end = cols;
    while end > 0 && is_default_blank(&line[Column(end - 1)]) {
        end -= 1;
    }
    end
}

fn atomic_runs(cur: &Row<GridCell>, old: &Row<GridCell>, cols: usize, limit: usize) -> Vec<(usize, usize)> {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut col = 0;
    while col < limit {
        if same_cell(&cur[Column(col)], &old[Column(col)]) {
            col += 1;
            continue;
        }
        let mut start = col;
        if start > 0 && cur[Column(start)].flags.contains(Flags::WIDE_CHAR_SPACER) {
            start -= 1;
        }
        col += 1;
        while col < limit && !same_cell(&cur[Column(col)], &old[Column(col)]) {
            col += 1;
        }
        let mut end = col;
        if end < cols && cur[Column(end)].flags.contains(Flags::WIDE_CHAR_SPACER) {
            end += 1;
            col = end;
        }
        if let Some(prev) = runs.last_mut() {
            if start <= prev.1 {
                prev.1 = prev.1.max(end);
                continue;
            }
        }
        runs.push((start, end));
    }
    runs
}

/// Emits `from..to` of `line` with cursor already at `(row, from)` and no
/// active OSC 8 hyperlink. Returns `true` when the cursor ends unambiguously
/// at `to` without ambiguous-width drift.
fn emit_cells(
    out: &mut String,
    line: &Row<GridCell>,
    cols: usize,
    from: usize,
    to: usize,
    pen: &mut Attr,
    guard_right: bool,
) -> bool {
    let mut link: Option<alacritty_terminal::term::cell::Hyperlink> = None;
    let mut col = from;
    let mut run = 0usize;
    let mut exact = true;
    while col < to {
        let cell = &line[Column(col)];
        if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
            col += 1;
            continue;
        }
        if cell.extra.is_some() || link.is_some() {
            let cell_link = cell.hyperlink();
            let same_link = match (&cell_link, &link) {
                (None, None) => true,
                (Some(a), Some(b)) => a.id() == b.id() && a.uri() == b.uri(),
                _ => false,
            };
            if !same_link {
                match &cell_link {
                    Some(hl) => {
                        out.push_str("\x1b]8;id=");
                        out.push_str(hl.id());
                        out.push(';');
                        out.push_str(hl.uri());
                        out.push_str("\x1b\\");
                    }
                    None => out.push_str("\x1b]8;;\x1b\\"),
                }
                link = cell_link;
            }
        }
        let ours = Attr::of(cell);
        if ours != *pen {
            write_sgr_from(out, pen, &ours);
            *pen = ours;
        }
        push_cell(out, cell);
        col += if cell.flags.contains(Flags::WIDE_CHAR) { 2 } else { 1 };
        if cell.c.is_ascii() && cell.zerowidth().is_none_or(<[char]>::is_empty) {
            run = 0;
            exact = true;
        } else {
            run += 1;
            exact = false;
            let near_right = guard_right && col < cols && col + WIDE_RUN > to;
            let next_ascii = col < to && line[Column(col)].c.is_ascii();
            if col < to && (run >= WIDE_RUN || near_right || next_ascii) {
                push_cha(out, col + 1);
                run = 0;
                exact = true;
            }
        }
    }
    if link.is_some() {
        out.push_str("\x1b]8;;\x1b\\");
    }
    exact
}

fn advance_pen(line: &Row<GridCell>, from: usize, to: usize, pen: &mut Attr) {
    let mut col = from;
    while col < to {
        let cell = &line[Column(col)];
        if !cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
            *pen = Attr::of(cell);
            col += if cell.flags.contains(Flags::WIDE_CHAR) { 2 } else { 1 };
        } else {
            col += 1;
        }
    }
}

fn merge_runs(
    line: &Row<GridCell>,
    cols: usize,
    atomic: &[(usize, usize)],
    erase_from: Option<usize>,
    pen: Attr,
) -> Vec<(usize, usize)> {
    if atomic.len() <= 1 {
        return atomic.to_vec();
    }
    let first = atomic[0];
    let mut merged = Vec::with_capacity(atomic.len());
    merged.push(first);
    let mut scanned_to = first.0;
    let mut pen_at_scanned = pen;
    let mut buf = String::with_capacity(128);
    for (idx, &(a2, b2)) in atomic.iter().enumerate().skip(1) {
        let (a1, b1) = *merged.last().unwrap();
        let tail_start = a1.max(b1.saturating_sub(WIDE_RUN));
        if scanned_to < tail_start {
            advance_pen(line, scanned_to, tail_start, &mut pen_at_scanned);
            scanned_to = tail_start;
        }
        let is_last = idx + 1 == atomic.len();
        let head_end = b2.min(a2 + WIDE_RUN + 1);
        let guard_2 = head_end < cols && !(is_last && head_end == b2 && erase_from == Some(b2));

        buf.clear();
        let mut pen_sep = pen_at_scanned;
        emit_cells(&mut buf, line, cols, tail_start, b1, &mut pen_sep, b1 < cols);
        let pen_after_1 = pen_sep;
        push_cha(&mut buf, a2 + 1);
        emit_cells(&mut buf, line, cols, a2, head_end, &mut pen_sep, guard_2);
        let separate_bytes = buf.len();

        buf.clear();
        let mut pen_bridge = pen_at_scanned;
        emit_cells(&mut buf, line, cols, tail_start, head_end, &mut pen_bridge, guard_2);
        let bridged_bytes = buf.len();

        if bridged_bytes <= separate_bytes + MERGE_MARGIN {
            *merged.last_mut().unwrap() = (a1, b2);
        } else {
            pen_at_scanned = pen_after_1;
            scanned_to = a2;
            merged.push((a2, b2));
        }
    }
    merged
}

fn emit_runs(
    row_idx: usize,
    line: &Row<GridCell>,
    cols: usize,
    runs: &[(usize, usize)],
    erase_from: Option<usize>,
    mut pen: Attr,
) -> (String, Attr) {
    let mut out = String::with_capacity(cols + 32);
    let mut cursor_col: Option<(usize, bool)> = None;
    for (index, &(from, to)) in runs.iter().enumerate() {
        if index == 0 {
            push_cup(&mut out, row_idx + 1, from + 1);
        } else {
            push_cha(&mut out, from + 1);
        }
        let cleared_after = index + 1 == runs.len() && erase_from == Some(to);
        let guard_right = to < cols && !cleared_after;
        let exact = emit_cells(&mut out, line, cols, from, to, &mut pen, guard_right);
        cursor_col = Some((to, exact));
    }
    if let Some(erase_col) = erase_from {
        match cursor_col {
            None => push_cup(&mut out, row_idx + 1, erase_col + 1),
            Some((col, exact)) if col != erase_col || !exact => push_cha(&mut out, erase_col + 1),
            Some(_) => {}
        }
        if pen.bg != Color::Default || (pen.flags & REVERSE) != 0 {
            out.push_str("\x1b[0m");
            pen = Attr::default();
        }
        out.push_str("\x1b[K");
    }
    (out, pen)
}

fn is_full_row_plan(runs: &[(usize, usize)], erase_from: Option<usize>, content_end: usize) -> bool {
    match (runs, erase_from) {
        ([], Some(0)) => true,
        (&[(0, end)], erase) => erase.is_some() || end >= content_end,
        _ => false,
    }
}

/// Chooses the byte-minimal encoding for row `row_idx` among sparse cell runs,
/// merged spans, trailing line erase (`EL`), and single-span row rewrite.
pub(crate) fn plan_row_diff(
    row_idx: usize,
    cur: &Row<GridCell>,
    old: Option<&Row<GridCell>>,
    cols: usize,
    pen: Attr,
) -> Option<RowDiffPlan> {
    let content_end = row_content_end(cur, cols);
    let Some(old) = old else {
        let runs: &[(usize, usize)] = if content_end > 0 { &[(0, content_end)] } else { &[] };
        let erase = (content_end < cols).then_some(content_end);
        let (bytes, next_pen) = emit_runs(row_idx, cur, cols, runs, erase, pen);
        return Some(RowDiffPlan {
            bytes,
            pen: next_pen,
            touched: std::iter::once(0..cols).collect(),
            full_row: true,
        });
    };

    let mut first_diff = None;
    let mut last_diff = 0;
    for col in 0..cols {
        if !same_cell(&cur[Column(col)], &old[Column(col)]) {
            first_diff.get_or_insert(col);
            last_diff = col + 1;
        }
    }
    let first_diff = first_diff?;
    let first_start = if first_diff > 0 && cur[Column(first_diff)].flags.contains(Flags::WIDE_CHAR_SPACER) {
        first_diff - 1
    } else {
        first_diff
    };
    let last_end = if last_diff < cols && cur[Column(last_diff)].flags.contains(Flags::WIDE_CHAR_SPACER) {
        last_diff + 1
    } else {
        last_diff
    };

    let atomic_1 = atomic_runs(cur, old, cols, last_end);
    let runs_1 = merge_runs(cur, cols, &atomic_1, None, pen);
    let (bytes_1, pen_1) = emit_runs(row_idx, cur, cols, &runs_1, None, pen);
    let mut chosen_multi = runs_1.len() > 1;
    let mut best = RowDiffPlan {
        bytes: bytes_1,
        pen: pen_1,
        touched: runs_1.iter().map(|&(a, b)| a..b).collect(),
        full_row: is_full_row_plan(&runs_1, None, content_end),
    };

    if last_end > content_end {
        let atomic_2 = atomic_runs(cur, old, cols, content_end);
        let erase_col = if atomic_2.is_empty() { first_start } else { content_end };
        let runs_2 = merge_runs(cur, cols, &atomic_2, Some(erase_col), pen);
        let (bytes_2, pen_2) = emit_runs(row_idx, cur, cols, &runs_2, Some(erase_col), pen);
        if bytes_2.len() <= best.bytes.len() {
            let mut touched: Vec<_> = runs_2.iter().map(|&(a, b)| a..b).collect();
            if erase_col < last_end {
                touched.push(erase_col..last_end);
            }
            chosen_multi = runs_2.len() > 1;
            best = RowDiffPlan {
                bytes: bytes_2,
                pen: pen_2,
                touched,
                full_row: is_full_row_plan(&runs_2, Some(erase_col), content_end),
            };
        }
    }

    // Upper-bound guard against multi-run fragmentation: only needed when
    // the best plan so far splits into multiple runs.
    if chosen_multi {
        let (sweep_runs, sweep_erase): (&[(usize, usize)], Option<usize>) = if last_end <= content_end {
            (&[(first_start, last_end)], None)
        } else if first_start < content_end {
            (&[(first_start, content_end)], Some(content_end))
        } else {
            (&[], Some(first_start))
        };
        let (bytes_3, pen_3) = emit_runs(row_idx, cur, cols, sweep_runs, sweep_erase, pen);
        if bytes_3.len() < best.bytes.len() {
            let mut touched: Vec<_> = sweep_runs.iter().map(|&(a, b)| a..b).collect();
            if let Some(erase_col) = sweep_erase.filter(|&col| col < last_end) {
                touched.push(erase_col..last_end);
            }
            best = RowDiffPlan {
                bytes: bytes_3,
                pen: pen_3,
                touched,
                full_row: is_full_row_plan(sweep_runs, sweep_erase, content_end),
            };
        }
    }

    Some(best)
}

pub(crate) fn restore_row_tail(
    out: &mut String,
    snapshot: &RowSnapshot,
    row_idx: usize,
    mut from: usize,
    pen: &mut Attr,
) {
    let cols = snapshot.cols;
    if from >= cols {
        return;
    }
    if from > 0 && snapshot.line[Column(from)].flags.contains(Flags::WIDE_CHAR_SPACER) {
        from -= 1;
    }
    let content_end = row_content_end(&snapshot.line, cols);
    let (runs, erase_from): (&[(usize, usize)], Option<usize>) = if from >= content_end {
        (&[], Some(from))
    } else if content_end < cols {
        (&[(from, content_end)], Some(content_end))
    } else {
        (&[(from, cols)], None)
    };
    let (bytes, next_pen) = emit_runs(row_idx, &snapshot.line, cols, runs, erase_from, *pen);
    out.push_str(&bytes);
    *pen = next_pen;
}

struct SgrBuf {
    buf: [u8; 96],
    len: usize,
}

impl SgrBuf {
    #[inline]
    fn new() -> Self {
        Self { buf: [0; 96], len: 0 }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    fn push_byte(&mut self, b: u8) {
        self.buf[self.len] = b;
        self.len += 1;
    }

    #[inline]
    fn push_bytes(&mut self, bytes: &[u8]) {
        self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
    }

    #[inline]
    fn push_u16(&mut self, mut n: u16) {
        let mut digits = [0u8; 5];
        let mut idx = 5;
        loop {
            idx -= 1;
            digits[idx] = b'0' + (n % 10) as u8;
            n /= 10;
            if n == 0 {
                break;
            }
        }
        self.push_bytes(&digits[idx..]);
    }

    #[inline]
    fn param(&mut self, first: &mut bool, n: u16) {
        if !*first {
            self.push_byte(b';');
        }
        *first = false;
        self.push_u16(n);
    }

    #[inline]
    fn color(&mut self, first: &mut bool, base: u16, color: Color) {
        match color {
            Color::Default => {}
            Color::Named(n) if base != 58 && n < 8 => {
                self.param(first, base - 8 + u16::from(n));
            }
            Color::Named(n) if base != 58 => {
                self.param(first, base + 52 + u16::from(n) - 8);
            }
            Color::Named(n) | Color::Indexed(n) => {
                self.param(first, base);
                self.push_bytes(b";5;");
                self.push_u16(u16::from(n));
            }
            Color::Rgb(r, g, b) => {
                self.param(first, base);
                self.push_bytes(b";2;");
                self.push_u16(u16::from(r));
                self.push_byte(b';');
                self.push_u16(u16::from(g));
                self.push_byte(b';');
                self.push_u16(u16::from(b));
            }
        }
    }

    #[inline]
    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.buf[..self.len]).expect("ascii sgr")
    }
}

fn format_sgr_full(attr: &Attr) -> SgrBuf {
    let mut s = SgrBuf::new();
    if *attr == Attr::default() {
        return s;
    }
    s.push_bytes(b"\x1b[0");
    let mut first = false;
    for (bit, code) in [(BOLD, 1), (DIM, 2), (ITALIC, 3), (REVERSE, 7), (HIDDEN, 8), (STRIKE, 9)] {
        if attr.flags & bit != 0 {
            s.param(&mut first, code);
        }
    }
    match attr.underline() {
        0 => {}
        1 => s.push_bytes(b";4"),
        style => {
            s.push_bytes(b";4:");
            s.push_u16(u16::from(style));
        }
    }
    s.color(&mut first, 38, attr.fg);
    s.color(&mut first, 48, attr.bg);
    s.color(&mut first, 58, attr.underline_color);
    s.push_byte(b'm');
    s
}

#[inline]
fn write_sgr_from(out: &mut String, old: &Attr, new: &Attr) {
    if old == new {
        return;
    }
    if *new == Attr::default() {
        out.push_str("\x1b[0m");
        return;
    }
    let full = format_sgr_full(new);
    let mut delta = SgrBuf::new();
    delta.push_bytes(b"\x1b[");
    let mut first = true;
    let old_bd = old.flags & (BOLD | DIM);
    let new_bd = new.flags & (BOLD | DIM);
    if old_bd & !new_bd != 0 {
        delta.param(&mut first, 22);
        if new_bd & BOLD != 0 {
            delta.param(&mut first, 1);
        }
        if new_bd & DIM != 0 {
            delta.param(&mut first, 2);
        }
    } else {
        if new_bd & BOLD != 0 && old_bd & BOLD == 0 {
            delta.param(&mut first, 1);
        }
        if new_bd & DIM != 0 && old_bd & DIM == 0 {
            delta.param(&mut first, 2);
        }
    }
    for (bit, on, off) in [
        (ITALIC, 3, 23),
        (REVERSE, 7, 27),
        (HIDDEN, 8, 28),
        (STRIKE, 9, 29),
    ] {
        if old.flags & bit != 0 && new.flags & bit == 0 {
            delta.param(&mut first, off);
        } else if new.flags & bit != 0 && old.flags & bit == 0 {
            delta.param(&mut first, on);
        }
    }
    match new.underline() {
        style if style == old.underline() => {}
        0 => delta.param(&mut first, 24),
        1 => delta.param(&mut first, 4),
        style => {
            if !first {
                delta.push_byte(b';');
            }
            first = false;
            delta.push_bytes(b"4:");
            delta.push_u16(u16::from(style));
        }
    }
    for (base, was, now) in [(38, old.fg, new.fg), (48, old.bg, new.bg), (58, old.underline_color, new.underline_color)] {
        if was != now {
            if now == Color::Default {
                delta.param(&mut first, base + 1);
            } else {
                delta.color(&mut first, base, now);
            }
        }
    }
    delta.push_byte(b'm');
    out.push_str(if delta.len <= full.len { delta.as_str() } else { full.as_str() });
}

pub fn sgr_string(attr: &Attr) -> String {
    format_sgr_full(attr).as_str().to_string()
}

/// The SGR that takes the pen from `old` to `new`: incremental flag/color
/// transitions when shorter, or a full reset-and-apply otherwise.
pub fn sgr_from(old: &Attr, new: &Attr) -> String {
    let mut out = String::new();
    write_sgr_from(&mut out, old, new);
    out
}

/// alacritty's handler, watched for the state it keeps private.
struct Tracked<'a> {
    term: &'a mut Term<Events>,
    extra: &'a mut Extra,
}

impl Tracked<'_> {
    /// DECSTR, as xterm: insert, origin, application keys and keypad off,
    /// wrap and cursor on, full scroll region, default pen and character
    /// sets, no saved cursor; the cursor stays where it is.
    fn soft_reset(&mut self) {
        let point = self.term.grid().cursor.point;
        self.term.unset_mode(Mode::Named(ansi::NamedMode::Insert));
        self.unset_private_mode(PrivateMode::Named(NamedPrivateMode::Origin));
        self.term.unset_private_mode(PrivateMode::Named(NamedPrivateMode::CursorKeys));
        self.term.unset_keypad_application_mode();
        self.term.set_private_mode(PrivateMode::Named(NamedPrivateMode::LineWrap));
        self.term.set_private_mode(PrivateMode::Named(NamedPrivateMode::ShowCursor));
        self.set_scrolling_region(1, None);
        self.term.terminal_attribute(ansi::Attr::Reset);
        for index in [CharsetIndex::G0, CharsetIndex::G1, CharsetIndex::G2, CharsetIndex::G3] {
            self.term.configure_charset(index, StandardCharset::Ascii);
        }
        self.set_active_charset(CharsetIndex::G0);
        self.term.grid_mut().saved_cursor = Default::default();
        self.term.grid_mut().cursor.point = point;
    }

    /// CUU/CUD and CPL/CNL. alacritty adds the scroll region's top twice in
    /// origin mode and ignores the margins otherwise; as xterm, a cursor
    /// inside the region stops at its margins.
    fn vertical(&mut self, delta: i32, column: Option<usize>) {
        let (top, bottom) = (self.extra.region.0 as i32, self.extra.region.1 as i32);
        let rows = self.term.screen_lines() as i32;
        let line = self.term.grid().cursor.point.line.0;
        let inside = (top..bottom).contains(&line);
        let (low, high) = if inside { (top, bottom - 1) } else { (0, rows - 1) };
        let target = (line + delta).clamp(low, high.max(low));
        let column = column.unwrap_or(self.term.grid().cursor.point.column.0);
        if self.term.mode().contains(TermMode::ORIGIN) {
            self.term.goto(target - top, column);
        } else {
            self.term.goto(target, column);
        }
    }

    fn private_mode(&mut self, mode: &PrivateMode, on: bool) {
        match mode {
            PrivateMode::Named(NamedPrivateMode::AlternateScroll) => self.extra.alternate_scroll = on,
            // The older alternate screen modes, which alacritty does not
            // know: as xterm, both screens share the cursor, the alternate
            // screen keeps its text between visits, and `?1047l` clears it.
            PrivateMode::Unknown(number @ (47 | 1047)) => {
                if on == self.term.mode().contains(TermMode::ALT_SCREEN) {
                    return;
                }
                let point = self.term.grid().cursor.point;
                if on {
                    self.term.swap_alt();
                    if let Some(mut kept) = self.extra.kept_alt.take() {
                        kept.cursor = self.term.grid().cursor.clone();
                        *self.term.grid_mut() = kept;
                    }
                } else {
                    self.extra.kept_alt = (*number == 47).then(|| self.term.grid().clone());
                    self.term.swap_alt();
                }
                self.term.grid_mut().cursor.point = point;
            }
            PrivateMode::Named(NamedPrivateMode::SwapScreenAndSetRestoreCursor) => self.extra.kept_alt = None,
            // Save and restore the cursor, as DECSC/DECRC.
            PrivateMode::Unknown(1048) if on => self.term.save_cursor_position(),
            PrivateMode::Unknown(1048) => self.term.restore_cursor_position(),
            PrivateMode::Unknown(number) if KEPT_MODES.contains(number) => {
                self.extra.modes.retain(|m| m != number);
                if on {
                    self.extra.modes.push(*number);
                }
            }
            _ => {}
        }
    }
}

macro_rules! forward {
    ($( fn $name:ident(&mut self $(, $arg:ident: $ty:ty)*); )*) => {
        $( fn $name(&mut self $(, $arg: $ty)*) { self.term.$name($($arg),*) } )*
    };
}

impl Handler for Tracked<'_> {
    forward! {
        fn input(&mut self, c: char);
        fn goto(&mut self, line: i32, col: usize);
        fn goto_line(&mut self, line: i32);
        fn goto_col(&mut self, col: usize);
        fn insert_blank(&mut self, count: usize);
        fn identify_terminal(&mut self, intermediate: Option<char>);
        fn device_status(&mut self, arg: usize);
        fn move_forward(&mut self, col: usize);
        fn move_backward(&mut self, col: usize);
        fn put_tab(&mut self, count: u16);
        fn backspace(&mut self);
        fn carriage_return(&mut self);
        fn linefeed(&mut self);
        fn bell(&mut self);
        fn substitute(&mut self);
        fn newline(&mut self);
        fn set_horizontal_tabstop(&mut self);
        fn scroll_up(&mut self, count: usize);
        fn scroll_down(&mut self, count: usize);
        fn insert_blank_lines(&mut self, count: usize);
        fn delete_lines(&mut self, count: usize);
        fn erase_chars(&mut self, count: usize);
        fn delete_chars(&mut self, count: usize);
        fn move_backward_tabs(&mut self, count: u16);
        fn move_forward_tabs(&mut self, count: u16);
        fn save_cursor_position(&mut self);
        fn restore_cursor_position(&mut self);
        fn clear_line(&mut self, mode: LineClearMode);
        fn clear_tabs(&mut self, mode: TabulationClearMode);
        fn set_tabs(&mut self, interval: u16);
        fn reverse_index(&mut self);
        fn terminal_attribute(&mut self, attr: ansi::Attr);
        fn set_mode(&mut self, mode: Mode);
        fn unset_mode(&mut self, mode: Mode);
        fn report_mode(&mut self, mode: Mode);
        fn report_private_mode(&mut self, mode: PrivateMode);
        fn set_keypad_application_mode(&mut self);
        fn unset_keypad_application_mode(&mut self);
        fn configure_charset(&mut self, index: CharsetIndex, charset: StandardCharset);
        fn set_color(&mut self, index: usize, color: Rgb);
        fn dynamic_color_sequence(&mut self, prefix: String, index: usize, terminator: &str);
        fn reset_color(&mut self, index: usize);
        fn clipboard_store(&mut self, clipboard: u8, data: &[u8]);
        fn clipboard_load(&mut self, clipboard: u8, terminator: &str);
        fn decaln(&mut self);
        fn push_title(&mut self);
        fn pop_title(&mut self);
        fn text_area_size_pixels(&mut self);
        fn text_area_size_chars(&mut self);
        fn set_hyperlink(&mut self, link: Option<Hyperlink>);
        fn report_keyboard_mode(&mut self);
        fn report_modify_other_keys(&mut self);
        fn set_scp(&mut self, char_path: ScpCharPath, update_mode: ScpUpdateMode);
        fn set_title(&mut self, title: Option<String>);
        fn set_cursor_shape(&mut self, shape: CursorShape);
    }

    fn move_up(&mut self, count: usize) {
        self.vertical(-(count.min(u16::MAX as usize) as i32), None);
    }

    fn move_down(&mut self, count: usize) {
        self.vertical(count.min(u16::MAX as usize) as i32, None);
    }

    fn move_up_and_cr(&mut self, count: usize) {
        self.vertical(-(count.min(u16::MAX as usize) as i32), Some(0));
    }

    fn move_down_and_cr(&mut self, count: usize) {
        self.vertical(count.min(u16::MAX as usize) as i32, Some(0));
    }

    /// Kept to `KITTY_DEPTH` per screen: alacritty's own limit is 4096 and
    /// trimming at it panics (it removes from the title stack).
    fn push_keyboard_mode(&mut self, mode: KeyboardModes) {
        self.extra.kitty_used = true;
        let depth = &mut self.extra.kitty_depth[usize::from(self.term.mode().contains(TermMode::ALT_SCREEN))];
        if *depth < KITTY_DEPTH {
            *depth += 1;
            self.term.push_keyboard_mode(mode);
        }
    }

    fn pop_keyboard_modes(&mut self, to_pop: u16) {
        let depth = &mut self.extra.kitty_depth[usize::from(self.term.mode().contains(TermMode::ALT_SCREEN))];
        *depth = depth.saturating_sub(to_pop);
        self.term.pop_keyboard_modes(to_pop);
    }

    fn set_keyboard_mode(&mut self, mode: KeyboardModes, behavior: KeyboardModesApplyBehavior) {
        self.extra.kitty_used = true;
        self.term.set_keyboard_mode(mode, behavior);
    }

    fn set_cursor_style(&mut self, style: Option<CursorStyle>) {
        self.extra.cursor_style = style.map_or(0, |style| {
            let base = match style.shape {
                CursorShape::Underline => 3,
                CursorShape::Beam => 5,
                _ => 1,
            };
            if style.blinking {
                base
            } else {
                base + 1
            }
        });
        self.term.set_cursor_style(style);
    }

    fn set_private_mode(&mut self, mode: PrivateMode) {
        self.private_mode(&mode, true);
        // DECCOLM would clear the screen and the region; xterm ignores it by
        // default, and so did the user's terminal.
        if mode != PrivateMode::Named(NamedPrivateMode::ColumnMode) {
            self.term.set_private_mode(mode);
        }
    }

    fn unset_private_mode(&mut self, mode: PrivateMode) {
        self.private_mode(&mode, false);
        if mode != PrivateMode::Named(NamedPrivateMode::ColumnMode) {
            self.term.unset_private_mode(mode);
        }
    }

    fn set_scrolling_region(&mut self, top: usize, bottom: Option<usize>) {
        let rows = self.term.screen_lines();
        let end = bottom.unwrap_or(rows);
        if top < end {
            self.extra.region = ((top.max(1) - 1).min(rows), end.min(rows));
        }
        self.term.set_scrolling_region(top, bottom);
    }

    fn set_active_charset(&mut self, index: CharsetIndex) {
        self.extra.shifted = index == CharsetIndex::G1;
        self.term.set_active_charset(index);
    }

    fn set_modify_other_keys(&mut self, mode: ModifyOtherKeys) {
        self.extra.modify_other_keys = match mode {
            ModifyOtherKeys::Reset => None,
            ModifyOtherKeys::EnableExceptWellDefined => Some(1),
            ModifyOtherKeys::EnableAll => Some(2),
        };
        self.term.set_modify_other_keys(mode);
    }

    fn reset_state(&mut self) {
        *self.extra = Extra::new(self.term.screen_lines());
        self.extra.history_cleared = true;
        self.term.reset_state();
    }

    fn clear_screen(&mut self, mode: ClearMode) {
        if matches!(mode, ClearMode::Saved) && !self.term.mode().contains(TermMode::ALT_SCREEN) {
            self.extra.history_cleared = true;
        }
        self.term.clear_screen(mode);
    }
}

/// Length of the UTF-8 character `bytes` starts with, when it is complete
/// and printable (not a C1 control, which a parser executes).
fn printable_char(bytes: &[u8]) -> Option<usize> {
    let len = match bytes.first()? {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return None,
    };
    let ch = std::str::from_utf8(bytes.get(..len)?).ok()?.chars().next()?;
    (ch >= '\u{a0}').then_some(len)
}

#[cfg(test)]
mod tests {
    #[test]
    fn scrolling_spans_identical_rows_but_does_not_move_static_blank_areas() {
        assert_eq!(scroll_change(&[0, 3, 0, 4, 0, 5], &[0, 2, 0, 3, 0, 4]), Some((2, 0, 4)));
        assert_eq!(scroll_change(&[0; 20], &[0; 20]), None);
        let mut old = vec![0; 30]; let mut next = old.clone();
        old[22..26].copy_from_slice(&[1, 2, 3, 4]);
        next[21..25].copy_from_slice(&[1, 2, 3, 4]);
        let (offset, start, end) = scroll_change(&next, &old).unwrap();
        assert_eq!(offset, 1);
        assert!(start <= 21 && end >= 25, "a large stationary blank region must not win over real movement");
    }

    #[test]
    fn restoring_compacted_rows_preserves_saved_cursor_tabs_and_partial_sequences() {
        let mut compacted = Terminal::with_size(80, 12);
        let mut untouched = Terminal::with_size(80, 12);
        for term in [&mut compacted, &mut untouched] {
            for n in 0..400 { term.feed(format!("line {n}\r\n").as_bytes()); }
            term.feed(b"\x1b[3g\x1b[2;20H\x1bH\x1b7\x1b[7;2H\x1b]2;partial");
        }
        compacted.trim();
        compacted.scroll_display(300);
        compacted.scroll_display(i32::MIN);
        for term in [&mut compacted, &mut untouched] {
            term.feed(b"-title\x07\x1b8X\r\tY");
        }
        assert!(compacted.same_screen(&untouched));
        assert_eq!(compacted.title(), "partial-title");
        assert_eq!(compacted.cursor(), untouched.cursor());
        assert_eq!(compacted.scrollback_len(), untouched.scrollback_len());
    }

    /// A CSI of digits and separators skips the probe (`simple_csi`) only
    /// when it is all there: fed at once and a byte at a time (where it
    /// never is), output leaves the same screen, ground, synchronized
    /// output and soft reset.
    #[test]
    fn simple_csis_end_where_the_probe_would_end_them() {
        let text = "a\x1b[1;31mred\x1b[0m\x1b[2;5H\x1b[?2026h\x1b[3;1Hsync\x1b[1;2\x07X\x1b[38:5:200mb\x1b[4mu\x1b[!p\x1b[5;1Hafter\x1b[?2026l\x1b[6;1H\x1b[10";
        let mut whole = Terminal::with_size(20, 8);
        let mut bytes = Terminal::with_size(20, 8);
        let cut = whole.feed_to_ground(text.as_bytes());
        let mut last = 0;
        for (i, b) in text.bytes().enumerate() {
            if bytes.feed_to_ground(&[b]) == 1 {
                last = i + 1;
            }
        }
        assert_eq!(cut, last, "the same last ground point");
        assert_eq!(whole.at_ground(), bytes.at_ground());
        assert!(!whole.at_ground(), "the unfinished CSI at the end holds it");
        assert_eq!(whole.synchronized(), bytes.synchronized());
        assert_eq!(whole.render(0), bytes.render(0));
        assert!(whole.same_screen(&bytes));
    }

    /// Random output of the pieces the probe cares about, fed at once
    /// (simple CSIs skip the probe) and a byte at a time (they never can):
    /// the same screen, ground and synchronized output.
    #[test]
    fn simple_csis_skip_the_probe_without_changing_anything_on_random_output() {
        const PIECES: &[&str] = &[
            "\x1b[", "\x1b", "1", "38", ";", ":", "5", "m", "H", "J", "K", "?", "2026", "h", "l", "!", "p", " q", "\x07", "\x18", "\r\n", "x", "한", "█",
            "\x1b]2;t\x07", "\x1bk", "\x1b\\", "\x1b(0", "\x1b[?1049h", "\x1b[?1049l", "\x1b[3;7r", "\x1b[2;4H",
        ];
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for case in 0..2000 {
            let text: String = (0..40 + next() % 80).map(|_| PIECES[(next() % PIECES.len() as u64) as usize]).collect();
            let mut whole = Terminal::with_size(12, 6);
            let mut bytes = Terminal::with_size(12, 6);
            let cut = whole.feed_to_ground(text.as_bytes());
            let mut last = 0;
            for (i, b) in text.bytes().enumerate() {
                if bytes.feed_to_ground(&[b]) == 1 {
                    last = i + 1;
                }
            }
            assert_eq!(cut, last, "case {case}: {text:?}");
            assert_eq!(whole.at_ground(), bytes.at_ground(), "case {case}: {text:?}");
            assert_eq!(whole.synchronized(), bytes.synchronized(), "case {case}: {text:?}");
            assert_eq!(whole.render(0), bytes.render(0), "case {case}: {text:?}");
        }
    }

    /// A screen update drawn by a terminal that takes every non-ASCII cell
    /// as two columns (an ambiguous-width setting): it never strays more
    /// than `WIDE_RUN` columns from where this terminal has each cell, and
    /// never wraps; autowrap is back on at the end.
    #[test]
    fn a_wider_terminal_strays_little_from_a_screen_update() {
        let mut shadow = Terminal::with_history(30, 4, 0);
        let mut term = Terminal::with_history(30, 4, 0);
        let bar = |n: usize| "█".repeat(n);
        // Row 4: the change ends in a run, with unchanged text after it.
        shadow.feed(format!("\x1b[1;1Hcpu {}\x1b[2;1H{}|end\x1b[3;1H{}\x1b[4;21Hkeep", bar(3), bar(4), bar(5)).as_bytes());
        term.feed(format!("\x1b[1;1Hcpu {}\x1b[2;1H{}|end\x1b[3;1H{}\x1b[4;1H{}keep", bar(26), bar(20), bar(30), bar(20)).as_bytes());
        let update = String::from_utf8(term.diff_from(&shadow).expect("a diff")).expect("utf-8");
        // The wider terminal: a cursor column, no wrap while autowrap is
        // off; how far each cell lands from this terminal's column for it.
        let (mut col, mut ours, mut wrap, mut stray) = (0usize, 0usize, true, 0usize);
        // Per row, the furthest column drawn here and there: past what this
        // terminal drew are cells the update does not redraw.
        let (mut row, mut ends) = (0usize, [(0usize, 0usize); 4]);
        let mut chars = update.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                let mut seq = String::new();
                while let Some(&n) = chars.peek() {
                    seq.push(n);
                    chars.next();
                    if seq.len() > 1 && n.is_ascii_alphabetic() || seq == "(B" {
                        break;
                    }
                }
                let num = |s: &str| s.trim_start_matches('[').trim_end_matches(|c: char| c.is_ascii_alphabetic()).split(';').next_back().and_then(|n| n.parse::<usize>().ok());
                match seq.chars().last() {
                    Some('H') => {
                        col = num(&seq).map_or(0, |n| n - 1);
                        ours = col;
                        row = seq.trim_start_matches('[').split(';').next().and_then(|n| n.parse::<usize>().ok()).map_or(0, |n| n - 1);
                    }
                    Some('G') => {
                        col = num(&seq).map_or(0, |n| n - 1);
                        ours = col;
                    }
                    Some('l') if seq == "[?7l" => wrap = false,
                    Some('h') if seq == "[?7h" => wrap = true,
                    _ => {}
                }
                continue;
            }
            if c.is_control() {
                continue;
            }
            assert!(!wrap || col < 30, "drew at column {col} with autowrap on");
            stray = stray.max(col.saturating_sub(ours));
            col = (col + if c.is_ascii() { 1 } else { 2 }).min(30);
            ours += 1;
            if let Some(end) = ends.get_mut(row) {
                *end = (end.0.max(ours), end.1.max(col));
            }
        }
        assert!(stray > 0, "the test draws wide");
        assert!(stray <= 8, "strayed {stray} columns");
        for (row, (ours, theirs)) in ends.iter().enumerate() {
            assert!(*theirs <= ours + 1, "row {row}: drew to column {theirs}, the update to {ours}");
        }
        assert!(wrap, "autowrap restored");
        shadow.feed(update.as_bytes());
        assert!(term.same_screen(&shadow));
    }

    /// What a screen update costs the server, a frame at a time, on output
    /// captured from a 100x30 terminal (`RSH_SCREEN_BENCH=<file>`; frames
    /// start at `ESC [1;1H ESC [7m FRAME`, as benchmark/lab/scene.py draws):
    /// the diff, the shadow fed it, and the check (`RSH_SCREEN_BENCH_REPEAT`
    /// times over). `cargo test --release screen_update_cost -- --ignored
    /// --nocapture`.
    #[test]
    #[ignore]
    fn screen_update_cost() {
        let Ok(path) = std::env::var("RSH_SCREEN_BENCH") else {
            return;
        };
        let raw = std::fs::read(path).expect("capture");
        let mark = b"\x1b[1;1H\x1b[7mFRAME";
        let mut starts: Vec<usize> = raw.windows(mark.len()).enumerate().filter(|(_, w)| *w == mark).map(|(i, _)| i).collect();
        starts.push(raw.len());
        if starts.len() < 2 {
            return;
        }
        let mut term = Terminal::with_size(100, 30);
        let mut shadow = Terminal::with_history(100, 30, 0);
        use std::time::{Duration, Instant};
        let (mut diff, mut feed, mut check, mut bytes) = (Duration::ZERO, Duration::ZERO, Duration::ZERO, 0);
        let repeat: usize = std::env::var("RSH_SCREEN_BENCH_REPEAT").ok().and_then(|n| n.parse().ok()).unwrap_or(1);
        let frames = (starts.len() - 1) * repeat;
        for w in starts.windows(2).cycle().take(frames) {
            term.feed(&raw[w[0]..w[1]]);
            let t = Instant::now();
            // A repaint only (the alternate screen): not what this times.
            let Some(update) = term.diff_from(&shadow) else {
                continue;
            };
            diff += t.elapsed();
            let t = Instant::now();
            shadow.feed(&update);
            feed += t.elapsed();
            let t = Instant::now();
            assert!(term.same_screen(&shadow));
            check += t.elapsed();
            bytes += update.len();
        }
        let us = |d: Duration| d.as_secs_f64() * 1e6 / frames as f64;
        println!("{frames} frames: diff {:.0} us, shadow {:.0} us, check {:.0} us a frame; {} bytes a frame", us(diff), us(feed), us(check), bytes / frames);
    }

    #[test]
    fn quiet_history_is_kept_compact_and_none_of_it_is_lost() {
        let mut t = Terminal::with_history(40, 10, 1000);
        let text: String = (1..=3000).map(|n| format!("\x1b[3{}m{n}\r\n", n % 8)).collect();
        t.feed(text.as_bytes());
        assert!(t.trim());
        assert_eq!(t.kept.len(), 1000 - RECENT_HISTORY);
        assert_eq!(t.scrollback_len(), 1000);
        for (index, n) in (1992..2992).enumerate() {
            assert_eq!(t.scrollback_line(index), n.to_string());
        }
        // A client's repaint carries it all.
        let mut copy = Terminal::with_history(40, 10, 1000);
        copy.feed(&t.render(1000));
        assert_eq!(copy.scrollback_len(), 1000);
        assert_eq!(copy.scrollback_line(0), "1992");
        assert_eq!(copy.scrollback_line(999), "2991");
        // Scrolled without a line feed (index, scroll up, a wrapped long
        // line): alacritty keeps its whole history until the next trim, and
        // the oldest kept lines past the limit no longer count.
        t.feed("\x1bD".repeat(300).as_bytes());
        assert_eq!(t.scrollback_len(), 1000);
        assert_eq!(t.scrollback_line(0), "2292");
        assert_eq!(t.scrollback_line(699), "2991");
        assert_eq!(t.scrollback_line(700), "2992");
        t.feed(&[b'x'; 4000]);
        assert!(t.trim());
        assert_eq!(t.scrollback_len(), 1000);
        // (99 rows of it scrolled, past the cursor's own.)
        assert_eq!(t.scrollback_line(599), "2990");
        assert_eq!(t.scrollback_line(600), "2991");
        assert_eq!(t.scrollback_line(601), "2992");
        // A history cleared and refilled in one feed: the kept lines go.
        t.feed(format!("\x1b[3J{}", "\x1bD".repeat(150)).as_bytes());
        assert_eq!(t.scrollback_len(), 150);
        // Not while the alternate screen is in use.
        t.feed(b"\x1b[?1049h");
        assert!(!t.trim());
    }

    use super::*;

    /// A fresh terminal fed `t.render(..)` shows the same.
    fn copy_of(t: &Terminal, history: usize) -> Terminal {
        let (cols, rows) = t.size();
        let mut copy = Terminal::with_size(cols, rows);
        copy.feed(&t.render(history));
        for row in 0..usize::from(rows) {
            assert_eq!(copy.screen_line(row), t.screen_line(row), "row {row}");
            for col in 0..usize::from(cols) {
                assert_eq!(copy.cell(row, col), t.cell(row, col), "cell {row},{col}");
            }
        }
        assert_eq!(copy.cursor(), t.cursor());
        assert_eq!(copy.pen(), t.pen());
        assert_eq!(copy.mode(), t.mode(), "modes");
        assert_eq!(copy.scroll_region(), t.scroll_region());
        assert_eq!(copy.title(), t.title());
        copy
    }

    #[test]
    fn render_round_trips_screen_colors_and_modes() {
        let mut t = Terminal::with_size(20, 6);
        t.feed("plain \x1b[1;31mred\x1b[0m \x1b[4:3;38;5;200;48;2;1;2;3mfancy\x1b[0m\r\n한글 e\u{301} 🚀\r\n".as_bytes());
        t.feed(b"\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\\r\n\x1b]2;the title\x07");
        t.feed(b"\x1b[?1h\x1b=\x1b[?1000;1002;1006;2004;1004h\x1b[?1016h\x1b[2;5r\x1b[3;4H\x1b[7mpen");
        let copy = copy_of(&t, 0);
        assert_eq!(copy.cell(0, 6).unwrap().attr.fg, Color::Named(1));
        assert_eq!(copy.cell(0, 10).unwrap().attr.underline(), 3);
        assert_eq!(copy.cell(0, 10).unwrap().attr.bg, Color::Rgb(1, 2, 3));
        assert_eq!(copy.screen_line(1), "한글 e\u{301} 🚀");
        assert_eq!(copy.title(), "the title");
        let rendered = String::from_utf8_lossy(&t.render(0)).into_owned();
        assert!(rendered.contains("\x1b[?1016h"));
        assert!(rendered.contains("\x1b]8;id="));
    }

    #[test]
    fn alternate_screen_keeps_the_primary_underneath() {
        let mut t = Terminal::with_size(10, 4);
        t.feed(b"shell$ ls\r\nfile\r\nshell$ ");
        t.feed(b"\x1b[?1049h\x1b[Hvim here\x1b[2;3H");
        assert!(t.alt_screen());
        let mut copy = copy_of(&t, 0);
        assert_eq!(t.screen_line(0), "vim here", "rendering does not disturb the alternate screen");
        assert_eq!(t.cursor(), (1, 2));
        copy.feed(b"\x1b[?1049l");
        t.feed(b"\x1b[?1049l");
        assert_eq!(copy.screen_line(0), "shell$ ls");
        assert_eq!(copy.screen_line(2), "shell$");
        assert_eq!(copy.cursor(), t.cursor());
    }

    #[test]
    fn older_alternate_screen_keeps_its_text_and_the_cursor() {
        let mut t = Terminal::with_size(10, 3);
        t.feed(b"\x1b[?47hKeep\x1b[?47l");
        assert_eq!(t.cursor(), (0, 4), "the cursor is shared");
        t.feed(b"\x1b[?1047hZ");
        assert_eq!(t.screen_line(0), "KeepZ", "47 left the text for the next visit");
        t.feed(b"\x1b[?1047l\x1b[?47h");
        assert_eq!(t.screen_line(0), "", "1047l clears it");
        let reset = String::from_utf8(t.reset_sequence()).unwrap();
        assert!(reset.contains("\x1b[?1049l"));
        let mut m = Terminal::new();
        m.feed(b"\x1b[?1001h\x1b[?5h");
        let reset = String::from_utf8(m.reset_sequence()).unwrap();
        assert!(reset.contains("\x1b[?1001l") && reset.contains("\x1b[?5l"), "{reset:?}");
    }

    #[test]
    fn click_mode_alone_is_restored() {
        let mut t = Terminal::new();
        t.feed(b"\x1b[?1000;1006h");
        let copy = copy_of(&t, 0);
        assert!(copy.mode().contains(TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE));
        assert!(String::from_utf8(t.reset_sequence()).unwrap().contains("\x1b[?1000l"));
    }

    #[test]
    fn older_alternate_screen_modes() {
        for mode in ["47", "1047"] {
            let mut t = Terminal::with_size(10, 3);
            t.feed(format!("main\x1b[?{mode}hALT").as_bytes());
            assert!(t.alt_screen(), "{mode}");
            assert!(t.screen_line(0).ends_with("ALT"));
            t.feed(format!("\x1b[?{mode}l").as_bytes());
            assert!(!t.alt_screen());
            assert_eq!(t.screen_line(0), "main");
        }
    }

    #[test]
    fn history_round_trips() {
        let mut t = Terminal::with_size(12, 3);
        t.feed("one\r\n\x1b[31m빨강\x1b[0m two\r\nthree\r\nfour\r\nfive".as_bytes());
        assert_eq!(t.scrollback_len(), 2);
        assert_eq!(t.scrollback_line(0), "one");
        let copy = copy_of(&t, 10);
        assert_eq!(copy.scrollback_line(copy.scrollback_len() - 1), "빨강 two");
        assert_eq!(copy.scrollback_line(copy.scrollback_len() - 2), "one");
    }

    #[test]
    fn ground_points() {
        let mut t = Terminal::new();
        assert_eq!(t.feed_to_ground(b"$ \x1b[3"), 2);
        assert!(!t.at_ground());
        assert_eq!(t.feed_to_ground(b"1mRED\xed\x95"), 5);
        assert_eq!(t.feed_to_ground(b"\x9c"), 1);
        assert_eq!(t.screen_line(0), "$ RED한");
        assert_eq!(t.feed_to_ground(b"\x1b]2;x\x1b"), 0);
        assert_eq!(t.feed_to_ground(b"\\ok"), 3);
        assert_eq!(t.title(), "x");
        // Whole characters take the fast path; a C1 control in UTF-8 does not.
        let mut t = Terminal::new();
        assert_eq!(t.feed_to_ground("가 😀 é".as_bytes()), "가 😀 é".len());
        assert_eq!(t.feed_to_ground("\u{9b}x".as_bytes()), 3);
        assert_eq!(t.screen_line(0), "가 😀 éx");
    }

    #[test]
    fn screen_title_string_is_not_text() {
        let mut t = Terminal::with_size(20, 2);
        assert_eq!(t.feed_to_ground(b"\x1bk~x\x1b\\zsh\x1bkvim"), 9);
        t.feed(b"\x07!\x1b[31mr");
        assert_eq!(t.screen_line(0), "zsh!r");
        assert_eq!(t.cursor(), (0, 5));
        assert_eq!(t.cell(0, 4).unwrap().attr.fg, Color::Named(1), "an ESC not followed by k still works");
    }

    #[test]
    fn spans_repaint_in_place() {
        let mut t = Terminal::with_size(12, 2);
        t.feed("ab\x1b[31m한글\x1b[0mxyz".as_bytes());
        let mut local = Terminal::with_size(12, 2);
        local.feed("ab\x1b[31m한글\x1b[0mxyz".as_bytes());
        local.feed(b"\x1b[1;2HZZZZZZZZ");
        local.feed(&t.render_span(0, 3, 10));
        local.feed(&t.render_span(0, 1, 3));
        assert_eq!(local.screen_line(0), t.screen_line(0));
        assert_eq!(local.cell(0, 2).unwrap().attr.fg, Color::Named(1));
        local.feed(b"\x1b[1;1HQ");
        local.feed(&t.render_cell(0, 0));
        assert_eq!(local.screen_line(0), t.screen_line(0));
    }

    #[test]
    fn span_restores_osc8_hyperlink_and_mode_changes_disables_mouse_first() {
        let mut t = Terminal::with_size(20, 2);
        t.feed(b"\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\ text");
        let span = t.render_span(0, 0, 10);
        let text = String::from_utf8_lossy(&span);
        assert!(text.contains("https://example.com"), "render_span must preserve OSC 8 link");
        let mut a = Terminal::with_size(20, 2);
        a.feed(b"\x1b[?1002h");
        let mut b = Terminal::with_size(20, 2);
        b.feed(b"\x1b[?1000h");
        let changes = b.mode_changes(&a).unwrap();
        let disable_pos = changes.find("?1002l").unwrap();
        let enable_pos = changes.find("?1000h").unwrap();
        assert!(disable_pos < enable_pos, "disable must precede enable: {changes:?}");
    }

    #[test]
    fn diff_view_from_scrolls_history_without_temporary_terminal() {
        let mut t = Terminal::with_history(40, 5, 100);
        for i in 0..30 {
            t.feed(format!("line-{i:02}\r\n").as_bytes());
        }
        let mut shadow = Terminal::with_history(40, 5, 0);
        shadow.feed(&t.render_view());
        t.scroll_display(3);
        let diff1 = t.diff_view_from(&shadow).expect("history view diff");
        shadow.feed(&diff1);
        assert!(t.same_display_view(&shadow));
        t.scroll_display(2);
        let diff2 = t.diff_view_from(&shadow).expect("incremental history diff");
        shadow.feed(&diff2);
        assert!(t.same_display_view(&shadow));
        assert_eq!(shadow.screen_line(0), "line-21");
    }

    #[test]
    fn cursor_sequence_restores_pen_charset_and_pending_wrap() {
        let mut t = Terminal::with_size(5, 3);
        t.feed(b"\x1b)0\x0e\x1b[1;32mabcde");
        assert!(t.pending_wrap());
        let mut local = Terminal::with_size(5, 3);
        local.feed(b"\x1b)0\x0eabcde\x0f\x1b[0m\x1b[3;1H");
        local.feed(&t.cursor_sequence());
        assert!(local.pending_wrap());
        assert_eq!(local.pen(), t.pen());
        local.feed(b"q");
        t.feed(b"q");
        assert_eq!(local.screen_line(1), t.screen_line(1), "same character set after the wrap");
        assert_eq!(t.screen_line(1), "─");
    }

    #[test]
    fn keyboard_modes_and_reset_sequence() {
        let mut t = Terminal::new();
        t.feed(b"\x1b[>1u\x1b[?1h\x1b=\x1b[>4;2m\x1b[?25l\x1b[5 q\x1b[?1049h\x1b[>5u\x1b[?1003;1006;2004;1007h");
        assert_eq!(t.kitty_flags(), 5, "the alternate screen has its own stack");
        let copy = copy_of(&t, 0);
        assert!(!copy.cursor_visible());
        let rendered = String::from_utf8_lossy(&t.render(0)).into_owned();
        for part in ["\x1b[>5u", "\x1b[>4;2m", "\x1b[5 q", "\x1b[?1007h"] {
            assert!(rendered.contains(part), "{part:?} in render");
        }
        let reset = String::from_utf8(t.reset_sequence()).unwrap();
        assert!(reset.contains("\x1b[<99u\x1b[?1049l\x1b[<99u"), "both screens' stacks are emptied");
        for part in ["\x1b[?1003l", "\x1b[?1006l", "\x1b[?2004l", "\x1b[>4m", "\x1b[?25h", "\x1b[?1l", "\x1b[0 q", "\x1b[?1007l"] {
            assert!(reset.contains(part), "{part:?} in {reset:?}");
        }
        let mut local = Terminal::new();
        local.feed(&t.render(0));
        local.feed(b"\x1b[?1049l\x1b[>1u\x1b[?1049h");
        local.feed(&t.reset_sequence());
        assert!(!local.alt_screen());
        assert_eq!(local.kitty_flags(), 0, "the primary screen's stack too");
        assert!(!local.mode().contains(TermMode::MOUSE_MOTION));
        let plain = Terminal::new();
        let reset = String::from_utf8(plain.reset_sequence()).unwrap();
        assert!(!reset.contains("1049l") && !reset.contains('<') && !reset.contains("1007"));
        assert!(!String::from_utf8_lossy(&plain.render(0)).contains("1007h"), "alacritty's alternate scroll default is not passed on");
    }

    #[test]
    fn resize_keeps_cursor_line_and_resets_region() {
        let mut t = Terminal::with_size(20, 6);
        t.feed(b"1\r\n2\r\n3\r\n4\r\n5\r\nprompt$ \x1b[2;4r\x1b[6;9H");
        t.resize(10, 3);
        assert_eq!(t.size(), (10, 3));
        assert_eq!(t.screen_line(2), "prompt$");
        assert_eq!(t.cursor().0, 2);
        assert_eq!(t.scroll_region(), (0, 3));
        assert_eq!(t.screen_line(0), "4", "the lines above go to history");
        assert_eq!(t.scrollback_line(t.scrollback_len() - 1), "3");
    }

    #[test]
    fn tabs_repaint_as_spaces() {
        let mut t = Terminal::with_size(30, 2);
        t.feed(b"a\tb\tc");
        assert_eq!(t.screen_line(0), "a       b       c");
        let mut local = Terminal::with_size(30, 2);
        local.feed(b"a\tb\tc\x1b[1;1HZZZZZZZZZZZZZZZZZZZZ");
        local.feed(&t.render_span(0, 0, 20));
        assert_eq!(local.screen_line(0), t.screen_line(0));
        copy_of(&t, 0);
        assert!(t.blank_from(0, 17));
    }

    #[test]
    fn hostile_output_is_bounded() {
        let mut t = Terminal::with_size(20, 3);
        t.feed(&b"\x1b[>1u".repeat(5000));
        assert_eq!(t.extra.kitty_depth[0], KITTY_DEPTH);
        let mut huge = b"\x1b]2;".to_vec();
        huge.extend(std::iter::repeat_n(b'x', MAX_SEQUENCE + 10));
        huge.extend_from_slice(b"\x07after");
        let cut = t.feed_to_ground(&huge);
        assert_eq!(cut, huge.len());
        assert!(t.title().len() <= MAX_SEQUENCE);
        assert_eq!(t.screen_line(0), "after", "the rest of the long string is skipped");
        // One column: alacritty would panic or hang on wide characters.
        let mut narrow = Terminal::with_size(1, 2);
        narrow.feed("\r\n한 hello 한글".as_bytes());
        narrow.resize(1, 3);
        narrow.resize(5, 3);
        assert_eq!(narrow.size(), (5, 3));
    }

    #[test]
    fn sequences_and_strings_end_where_they_should() {
        let mut t = Terminal::with_size(20, 3);
        assert_eq!(t.feed_to_ground(b"ab\x1b[3\r"), 2, "a C0 control inside a CSI does not end it");
        assert_eq!(t.feed_to_ground(b"1mX"), 3);
        assert_eq!(t.cell(0, 0).unwrap().ch, 'X');
        let mut k = Terminal::with_size(20, 2);
        k.feed(b"\x1bkabc\x18visible");
        assert_eq!(k.screen_line(0), "visible", "CAN cancels a title string");
        let mut kk = Terminal::with_size(20, 2);
        kk.feed(b"x\x1b\x1bkhidden\x1b\\y");
        assert_eq!(kk.screen_line(0), "xy");
    }

    #[test]
    fn soft_reset_column_mode_origin_moves_and_1048() {
        let mut t = Terminal::with_size(10, 6);
        t.feed(b"\x1b[4h\x1b[?25l\x1b[?6h\x1b[2;4r\x1b[1;31m\x1b[3;3H\x1b[!p");
        assert!(!t.insert_mode() && t.cursor_visible() && !t.origin_mode());
        assert_eq!(t.scroll_region(), (0, 6));
        assert_eq!(t.pen(), Attr::default());
        t.feed(b"\x1b[2;4rkeep\x1b[?3h");
        assert_eq!(t.scroll_region(), (1, 4), "DECCOLM is ignored");
        assert!(t.screen_line(0).contains("keep"));
        let mut o = Terminal::with_size(10, 6);
        o.feed(b"\x1b[2;4r\x1b[?6h\x1b[2;1H\x1b[5A");
        assert_eq!(o.cursor().0, 1, "CUU stops at the top margin");
        o.feed(b"\x1b[9B");
        assert_eq!(o.cursor().0, 3, "CUD stops at the bottom margin");
        let mut s = Terminal::with_size(10, 6);
        s.feed(b"\x1b[2;3H\x1b[?1048h\x1b[5;5H\x1b[?1048l");
        assert_eq!(s.cursor(), (1, 2));
    }

    #[test]
    fn render_keeps_kitty_flags_set_in_the_alternate_screen() {
        let mut t = Terminal::new();
        t.feed(b"\x1b[>1u\x1b[?1049h\x1b[>1u\x1b[=15;1u");
        assert_eq!(t.kitty_flags(), 15);
        let rendered = String::from_utf8_lossy(&t.render(0)).into_owned();
        assert_eq!(t.kitty_flags(), 15);
        assert!(rendered.contains("\x1b[>15u"));
    }

    #[test]
    fn synchronized_output_applies_at_once() {
        let mut t = Terminal::with_size(10, 2);
        t.feed(b"\x1b[?2026hinside");
        assert!(t.synchronized());
        assert_eq!(t.screen_line(0), "inside");
        t.feed(b"\x1b[?2026l");
        assert!(!t.synchronized());
        assert_eq!(t.screen_line(0), "inside");
    }

    #[test]
    fn a_diff_reproduces_rows_drawn_to_the_edge_with_autowrap_off() {
        // Rows written to the last column with autowrap off: the client's
        // screen must come out the same, or each update is a repaint.
        let frame = |n: usize| {
            let mut out = String::from("\x1b[?7l");
            for row in 1..=10 {
                let ch = (b'a' + ((n + row) % 26) as u8) as char;
                out.push_str(&format!("\x1b[{row};1H{}", ch.to_string().repeat(40)));
            }
            out
        };
        let mut now = Terminal::with_history(40, 10, 0);
        now.feed(frame(0).as_bytes());
        let mut client = Terminal::with_history(40, 10, 0);
        client.feed(&now.render(0));
        assert!(client.same_screen(&now), "after a repaint");
        now.feed(frame(1).as_bytes());
        let diff = now.diff_from(&client).expect("a diff");
        client.feed(&diff);
        assert!(client.same_screen(&now), "after a diff");
    }

    #[test]
    fn diff_turns_the_old_screen_into_the_new() {
        // Each case: bytes for the screen a client has, then more output.
        let frame = |n: usize| {
            let mut out = format!("\x1b[H\x1b[1;31mFRAME {n}\x1b[0m");
            for row in 1..9 {
                let ch = (b'a' + ((n + row) % 26) as u8) as char;
                out.push_str(&format!("\r\n{}", ch.to_string().repeat(30)));
            }
            out
        };
        let cases: Vec<(String, String)> = vec![
            (frame(1), frame(2)),
            (frame(5), frame(3)),
            ("$ ls\r\none two\r\n$ ".into(), "x\r\n\x1b]2;title\x07한글 wide\r\n\x1b[7mrev\x1b[0m $ ".into()),
            ("a\r\nb\r\nc".into(), "\x1b[2;5r\x1b[5H\n\n\x1b[3;1Hmid".into()),
            ((1..30).map(|n| format!("line {n}\r\n")).collect(), (30..34).map(|n| format!("line {n}\r\n")).collect()),
        ];
        for (before, after) in cases {
            let make = || {
                let mut t = Terminal::with_history(40, 10, 0);
                t.feed(before.as_bytes());
                t
            };
            let (mut client, mut now) = (make(), make());
            now.feed(after.as_bytes());
            let diff = now.diff_from(&client).expect("a diff");
            client.feed(&diff);
            assert!(client.same_screen(&now), "{before:?} then {after:?}:\n{}\nvs\n{}", (0..10).map(|r| client.screen_line(r)).collect::<Vec<_>>().join("|"), (0..10).map(|r| now.screen_line(r)).collect::<Vec<_>>().join("|"));
        }
        // A scrolled block costs a scroll and the new rows, not a repaint.
        let (mut a, mut b) = (Terminal::with_history(40, 10, 0), Terminal::with_history(40, 10, 0));
        a.feed(frame(1).as_bytes());
        b.feed(frame(2).as_bytes());
        let diff = b.diff_from(&a).unwrap();
        assert!(diff.len() < 300, "{} bytes", diff.len());
        // A switch to the alternate screen is not bridged.
        b.feed(b"\x1b[?1049h");
        assert!(b.diff_from(&a).is_none());
    }

    #[test]
    fn cell_diff_jumps_across_unchanged_spans_and_erases_shrunken_tails() {
        let mut prev = Terminal::with_history(160, 6, 0);
        let middle = "─".repeat(140);
        prev.feed(format!("\x1b[1;1H[|] {middle} 12:00:00\r\n").as_bytes());
        prev.feed(format!("\x1b[2;1Hprefix {}\x1b[3;1H", "x".repeat(120)).as_bytes());

        let mut next = Terminal::with_history(160, 6, 0);
        next.feed(&prev.render(0));
        // Row 0: only spinner at col 1 and clock seconds at col 152 change.
        // Row 1: 120 trailing 'x' characters shrink to blank.
        next.feed(b"\x1b[1;2H/\x1b[1;152H1\x1b[2;8H\x1b[K");

        let diff = next.diff_from(&prev).expect("incremental diff");
        let text = String::from_utf8_lossy(&diff);
        assert!(!text.contains(&middle), "unchanged middle span must not be resent: {text:?}");
        assert!(text.contains("\x1b[152G"), "distant cell edit uses CHA jump: {text:?}");
        assert!(text.contains("\x1b[K"), "shrunken line tail uses EL instead of 120 spaces: {text:?}");
        assert!(diff.len() < 90, "expected compact cell diff, got {} bytes: {text:?}", diff.len());

        prev.feed(&diff);
        assert!(next.same_screen(&prev));
    }

    #[test]
    fn cell_diff_bridges_tiny_gaps_bounds_fragmented_rows_and_carries_hyperlinks() {
        let mut prev = Terminal::with_history(80, 4, 0);
        prev.feed(b"\x1b[1;1Haa__bb\x1b[2;1H");
        for col in 0..80 {
            prev.feed(if col % 2 == 0 { b"a" } else { b"b" });
        }
        prev.feed(b"\x1b[3;1Hbefore \x1b]8;id=k;https://old.example\x1b\\old-link\x1b]8;;\x1b\\ keep");

        let mut next = Terminal::with_history(80, 4, 0);
        next.feed(&prev.render(0));
        // Row 0: 2-char unchanged gap "__" is cheaper to bridge than CSI G.
        next.feed(b"\x1b[1;1HXX\x1b[1;5HYY");
        // Row 1: checkerboard edits on every even column must stay bounded by sweep.
        for col in (0..80).step_by(2) {
            next.feed(format!("\x1b[2;{}HZ", col + 1).as_bytes());
        }
        // Row 2: inline OSC 8 hyperlink edit stays a delta rather than returning None.
        next.feed(b"\x1b[3;8H\x1b]8;id=k2;https://new.example\x1b\\new-link\x1b]8;;\x1b\\");

        let diff = next.diff_from(&prev).expect("hyperlink edits must not force full repaint");
        let text = String::from_utf8_lossy(&diff);
        assert!(text.contains("XX__YY"), "2-byte ASCII gap should bridge into one span: {text:?}");
        assert!(text.contains("\x1b]8;id=k2;https://new.example\x1b\\new-link\x1b]8;;\x1b\\"));
        assert!(diff.len() < 260, "checkerboard row must fall back to contiguous sweep, got {} bytes", diff.len());

        prev.feed(&diff);
        assert!(next.same_screen(&prev));
    }

    #[test]
    fn screen_clear_beats_per_row_erases_without_pushing_primary_history() {
        let mut prev = Terminal::with_size(80, 24);
        let mut client = Terminal::with_size(80, 24);
        for n in 0..30 {
            let line = format!("row {n:02}: {}\r\n", "payload ".repeat(6));
            prev.feed(line.as_bytes());
            client.feed(line.as_bytes());
        }
        let history_before = client.scrollback_len();
        let mut next = Terminal::with_size(80, 24);
        next.feed(&prev.render(1000));
        next.feed(b"\x1b[H\x1b[J$ ");

        let diff = next.diff_from(&client).expect("clear diff");
        assert!(diff.len() < 80, "expected compact clear diff, got {} bytes", diff.len());
        client.feed(&diff);
        assert!(next.same_screen(&client));
        assert_eq!(client.scrollback_len(), history_before, "ED 0 from home must not push primary rows into scrollback");
    }

    #[test]
    fn random_cell_and_attribute_edits_round_trip_through_diff_from() {
        let mut seed = 0x517c_c1b7_2722_0a95u64;
        let mut rng = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let glyphs = ["a", "Z", " ", "한", "글", "🚀", "█", "─"];
        let sgrs = [
            "\x1b[0m",
            "\x1b[1;31m",
            "\x1b[2;3;38;5;208m",
            "\x1b[4:3;58;5;45;48;2;10;20;30m",
            "\x1b[7;9;32m",
            "\x1b]8;id=r;https://rsh.invalid\x1b\\",
            "\x1b]8;;\x1b\\",
        ];
        let mut server = Terminal::with_history(40, 8, 0);
        let mut shadow = Terminal::with_history(40, 8, 0);
        for step in 0..250 {
            if step % 40 == 39 {
                server.feed(b"\x1b[0m\x1b]8;;\x1b\\\x1b[H\x1b[J");
            } else if step % 15 == 14 {
                server.feed(b"\x1b[0m\x1b]8;;\x1b\\\x1b[8;1H\r\n");
            }
            let edits = 1 + (rng() % 12) as usize;
            for _ in 0..edits {
                let r = (rng() % 8) as usize + 1;
                let c = (rng() % 40) as usize + 1;
                let sgr = sgrs[(rng() as usize) % sgrs.len()];
                let g = glyphs[(rng() as usize) % glyphs.len()];
                server.feed(format!("\x1b[{r};{c}H{sgr}{g}").as_bytes());
                if rng() % 5 == 0 {
                    server.feed(b"\x1b[0m\x1b]8;;\x1b\\\x1b[K");
                }
            }
            server.feed(b"\x1b]8;;\x1b\\");
            let diff = server.diff_from(&shadow).expect("same size/screen diff");
            shadow.feed(&diff);
            assert!(server.same_screen(&shadow), "mismatch at step {step}");
        }
    }
}

/// The virtual terminal's primary device attributes answer (to DA1 and
/// DECID). `Effects` passes both to the real terminal as DA1, in order with
/// the queries before them; the client hands this back in place of its
/// answer, so programs still see the virtual terminal's capabilities.
pub(crate) const LOCAL_DA1: &str = "\x1b[?6c";

#[derive(Default)]
pub(crate) struct Effects {
    pub bytes: Vec<u8>,
    /// Managed server views carry titles in their screen diff and forward
    /// physical size queries for the client to answer with real cell sizes.
    pub suppress_titles: bool,
    pub relay_size_queries: bool,
    pub icon_title: Option<Vec<u8>>,
}

impl Perform for Effects {
    fn execute(&mut self, byte: u8) {
        if byte == 7 {
            self.bytes.push(byte);
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], _: bool, byte: u8) {
        // DECID asks what DA1 asks; it goes on the same way (see `csi_dispatch`).
        if byte == b'Z' && intermediates.is_empty() {
            self.bytes.extend_from_slice(b"\x1b[c");
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], bell: bool) {
        if params.first() == Some(&b"8".as_slice())
            || self.suppress_titles && params.first() == Some(&b"2".as_slice())
        {
            return;
        }
        let icon = self.suppress_titles && matches!(params.first().copied(), Some(b"0" | b"1"));
        if icon {
            let title = params[1..].join(&b';');
            if self.icon_title.as_ref() == Some(&title) { return; }
            self.icon_title = Some(title);
        }
        self.bytes.extend_from_slice(b"\x1b]");
        for (index, param) in params.iter().enumerate() {
            if index > 0 {
                self.bytes.push(b';');
            }
            // OSC 0 updates both titles. The screen diff carries the window
            // title; preserve its separate icon effect as OSC 1 only on change.
            self.bytes.extend_from_slice(if icon && index == 0 { b"1" } else { param });
        }
        self.bytes
            .extend_from_slice(if bell { b"\x07" } else { b"\x1b\\" });
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], _: bool, action: char) {
        // Primary device attributes go to the real terminal, behind the
        // queries passed on before them: programs end a batch of queries
        // with DA1 and take an earlier DA1 answer to mean the rest have
        // none. The virtual terminal's own answer (`LOCAL_DA1`) is dropped.
        // Which forms are DA1 follows the virtual terminal (first value 0).
        if action == 'c' && intermediates.is_empty() && params.iter().next().is_none_or(|p| p.first() == Some(&0)) {
            self.bytes.extend_from_slice(b"\x1b[c");
            return;
        }
        // Preserve window operations other than size queries, answered above.
        if action != 't'
            || !intermediates.is_empty()
            || !self.relay_size_queries && params
                .iter()
                .next()
                .is_some_and(|p| matches!(p, [14] | [18]))
        {
            return;
        }
        let mut sequence = String::from("\x1b[");
        for (index, param) in params.iter().enumerate() {
            if index > 0 {
                sequence.push(';');
            }
            for (sub, value) in param.iter().enumerate() {
                if sub > 0 {
                    sequence.push(':');
                }
                let _ = write!(sequence, "{value}");
            }
        }
        sequence.push(action);
        self.bytes.extend_from_slice(sequence.as_bytes());
    }
}
