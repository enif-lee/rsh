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

use crate::proto::{Reader, Writer};
use crate::terminal_ext::{
    self, GraphicsStore, OscRoute, PromptMarks, SideState, SizedTextSpans, MAX_DCS_EFFECT, MAX_IMAGE_BYTES,
    MAX_OSC52_BYTES,
};
use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, Grid, Row};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell as GridCell, Flags};
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::term::{Config, Term, TermDamage, TermMode};
use alacritty_terminal::vte::ansi::{
    self, CharsetIndex, ClearMode, Color as AnsiColor, CursorShape, CursorStyle, Handler, Hyperlink, KeyboardModes,
    KeyboardModesApplyBehavior, LineClearMode, Mode, ModifyOtherKeys, NamedPrivateMode, PrivateMode, Processor, Rgb,
    ScpCharPath, ScpUpdateMode, StandardCharset, TabulationClearMode,
};
use alacritty_terminal::vte::{Params, Parser, Perform};
use std::cell::{Cell as StdCell, RefCell};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Default lines of scrollback history a session keeps.
pub const DEFAULT_SCROLLBACK_LIMIT: usize = 50_000;
/// Maximum configurable scrollback history limit (`history_limit`).
pub const MAX_SCROLLBACK_LIMIT: usize = 500_000;
/// Maximum lines kept inside alacritty's hot grid ring (~24 B/cell) at any time.
/// Older lines are continuously spilled to `kept` as compact ANSI strings.
pub(crate) const HOT_HISTORY_CAP: usize = 2048;
/// When alacritty's hot ring reaches this many lines, spill down to `SPILL_KEEP`.
/// Kept below alacritty's `MAX_CACHE_SIZE` (1000) so `shrink_lines` never triggers
/// `truncate()`/`rezero()` + row deallocation/reallocation during active bursts.
const SPILL_THRESHOLD: usize = 900;
/// Hot lines retained in alacritty after an incremental spill during active output.
const SPILL_KEEP: usize = 100;
/// Maximum byte chunk fed per `flush_slice_unit` when `history > HOT_HISTORY_CAP`:
/// `SPILL_THRESHOLD - 1 + FLUSH_CHUNK_MAX < HOT_HISTORY_CAP`, so even a stream of
/// bare `\n` bytes can never overflow alacritty's hot ring, while normal 1100-byte
/// network datagrams are never split.
const FLUSH_CHUNK_MAX: usize = 1140;
/// History kept as alacritty's cells once output goes quiet (`trim`): 24
/// bytes a cell, so older lines are kept as compact ANSI strings in `kept`.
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

/// Maximum non-overlapping scroll blocks detected per frame.
pub(crate) const MAX_SCROLL_MOVES: usize = 3;

/// A candidate scroll shift for rows `a..b` taking old rows `a+k..b+k`.
/// `top..=bottom` is the inclusive DECSTBM region required to execute it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ScrollMove {
    pub k: isize,
    pub a: usize,
    pub b: usize,
    pub top: usize,
    pub bottom: usize,
}

impl ScrollMove {
    #[inline]
    pub fn from_shift(k: isize, a: usize, b: usize) -> Self {
        let (top, bottom) = if k > 0 {
            (a, b - 1 + k as usize)
        } else {
            ((a as isize + k) as usize, b - 1)
        };
        Self { k, a, b, top, bottom }
    }
}

pub(crate) fn find_scroll_in_range(
    current: &[u64],
    previous: &[u64],
    blank: Option<u64>,
    lo: usize,
    hi: usize,
) -> Option<ScrollMove> {
    if current.len() != previous.len() || hi > current.len() || hi.saturating_sub(lo) < 3 {
        return None;
    }
    let span = (hi - lo) as isize;
    let mut best: Option<ScrollMove> = None;
    let mut best_changed = 0usize;
    for k in (1..span).flat_map(|k| [k, -k]) {
        let mut start = None;
        let mut changed = 0usize;
        for i in lo..=hi {
            let j = i as isize + k;
            let same = i < hi
                && j >= lo as isize
                && (j as usize) < hi
                && current[i] == previous[j as usize];
            if same {
                start.get_or_insert(i);
                changed += usize::from(current[i] != previous[i] && Some(current[i]) != blank);
            } else if let Some(a) = start.take() {
                if changed >= 2 && changed > best_changed {
                    best = Some(ScrollMove::from_shift(k, a, i));
                    best_changed = changed;
                }
                changed = 0;
            }
        }
    }
    best
}

fn sample_range_has_scroll(
    sc: &[u64],
    sp: &[u64],
    cur_hashes: &[u64],
    prev_hashes: &[u64],
    blank_hash: u64,
    lo: usize,
    hi: usize,
) -> bool {
    if hi > sc.len() || hi.saturating_sub(lo) < 3 {
        return false;
    }
    let span = (hi - lo) as isize;
    for k in (1..span).flat_map(|k| [k, -k]) {
        let mut changed = 0usize;
        for i in lo..hi {
            let j = i as isize + k;
            let same = j >= lo as isize && (j as usize) < hi && sc[i] == sp[j as usize];
            if same {
                changed +=
                    usize::from(cur_hashes[i] != prev_hashes[i] && cur_hashes[i] != blank_hash);
                if changed >= 2 {
                    return true;
                }
            } else {
                changed = 0;
            }
        }
    }
    false
}

#[cfg(test)]
pub(crate) fn scroll_change_with_blank(
    current: &[u64],
    previous: &[u64],
    blank: Option<u64>,
) -> Option<(isize, usize, usize)> {
    find_scroll_in_range(current, previous, blank, 0, current.len()).map(|m| (m.k, m.a, m.b))
}

struct PartialProfile {
    left: usize,
    right: usize,
    cache: Option<(Vec<u64>, Vec<u64>, u64)>,
}

/// Detects up to `MAX_SCROLL_MOVES` non-overlapping scroll blocks in `0..rows`.
/// First tries exact whole-row hashes; in any sub-range where exact matching
/// finds no scroll (e.g. a moving scrollbar on the right or relative line
/// numbers on the left), falls back to interior-column hashes so the caller
/// can scroll the region and patch only the changed edge columns.
pub(crate) fn find_scroll_moves<'a, FCur, FPrev>(
    cur_hashes: &[u64],
    prev_hashes: &[u64],
    blank_row: &Row<GridCell>,
    blank_hash: u64,
    cols: usize,
    mut cur_row: FCur,
    mut prev_row: FPrev,
) -> Vec<ScrollMove>
where
    FCur: FnMut(usize) -> &'a Row<GridCell>,
    FPrev: FnMut(usize) -> &'a Row<GridCell>,
{
    let rows = cur_hashes.len();
    if rows != prev_hashes.len() || rows < 3 {
        return Vec::new();
    }
    // Margin profiles (left_skip, right_skip) for partial-match fallback:
    // (0, 2) covers right-edge scrollbars/borders; (6, 2) covers left gutter
    // / relative line numbers plus a right border.
    let mut profiles = [
        PartialProfile {
            left: 0,
            right: 2,
            cache: None,
        },
        PartialProfile {
            left: 6,
            right: 2,
            cache: None,
        },
    ];

    let mut sample_cache: Option<(Vec<u64>, Vec<u64>)> = None;

    let mut moves = Vec::with_capacity(MAX_SCROLL_MOVES);
    let mut ranges = vec![(0usize, rows)];
    while moves.len() < MAX_SCROLL_MOVES {
        let mut chosen: Option<(usize, ScrollMove)> = None;
        for (idx, &(lo, hi)) in ranges.iter().enumerate() {
            if hi.saturating_sub(lo) < 3 {
                continue;
            }
            let mut diff_rows = 0usize;
            let mut non_blank_diff = 0usize;
            let mut diff_lo = hi;
            let mut diff_hi = lo;
            for r in lo..hi {
                if cur_hashes[r] != prev_hashes[r] {
                    diff_rows += 1;
                    if diff_lo == hi {
                        diff_lo = r;
                    }
                    diff_hi = r + 1;
                    if cur_hashes[r] != blank_hash {
                        non_blank_diff += 1;
                    }
                }
            }
            if diff_rows < 2 {
                continue;
            }
            let exact = find_scroll_in_range(cur_hashes, prev_hashes, Some(blank_hash), lo, hi);
            let mut best = exact;
            // Fallback to interior-column hashes only when >= 3 non-blank rows
            // changed and exact whole-row hashing either missed or only caught
            // a tiny <=3-row fragment (e.g. a moving scrollbar thumb splitting
            // a larger scrolled block).
            let exact_matched = exact.map_or(0, |m| m.b - m.a);
            if non_blank_diff >= 3
                && (exact.is_none() || (exact_matched <= 3 && exact_matched + 2 < diff_rows))
            {
                // Zero-false-negative 6-column pre-filter over the intersection
                // `6..(cols - 2)` shared by both partial profiles: any block
                // that matches across `left..(cols - right)` with `left <= 6`
                // and `right <= 2` must also match on these 6 columns.
                let sample_has_scroll = if cols >= 16 {
                    let (sc, sp) = sample_cache.get_or_insert_with(|| {
                        let inner_lo = 6usize;
                        let inner_hi = cols - 2;
                        let inner_w = inner_hi - inner_lo;
                        let sample_cols = [
                            inner_lo,
                            (inner_lo + 8).min(inner_hi - 1),
                            (inner_lo + 9).min(inner_hi - 1),
                            (inner_lo + 10).min(inner_hi - 1),
                            inner_lo + inner_w / 2,
                            inner_hi - 1,
                        ];
                        let sb = hash_row_cols(blank_row, &sample_cols);
                        let mut sc = vec![sb; rows];
                        let mut sp = vec![sb; rows];
                        for r in 0..rows {
                            if cur_hashes[r] == prev_hashes[r] {
                                if cur_hashes[r] != blank_hash {
                                    let h = hash_row_cols(cur_row(r), &sample_cols);
                                    sc[r] = h;
                                    sp[r] = h;
                                }
                            } else {
                                if cur_hashes[r] != blank_hash {
                                    sc[r] = hash_row_cols(cur_row(r), &sample_cols);
                                }
                                if prev_hashes[r] != blank_hash {
                                    sp[r] = hash_row_cols(prev_row(r), &sample_cols);
                                }
                            }
                        }
                        (sc, sp)
                    });
                    sample_range_has_scroll(sc, sp, cur_hashes, prev_hashes, blank_hash, lo, hi)
                } else {
                    true
                };
                if sample_has_scroll {
                    for profile in &mut profiles {
                        let min_cols = profile.left + profile.right + 8;
                        if cols < min_cols {
                            continue;
                        }
                        // If the excluded margin columns are identical across every
                        // row in both `cur` and `prev` within `diff_lo..diff_hi`,
                        // interior hashing cannot discover any match that exact
                        // hashing missed on those changed rows.
                        let right_start = cols - profile.right;
                        let ref_row = cur_row(diff_lo);
                        let margins_uniform = (diff_lo..diff_hi).all(|r| {
                            let cr = cur_row(r);
                            let pr = prev_row(r);
                            (0..profile.left).all(|c| {
                                same_cell(&cr[Column(c)], &ref_row[Column(c)])
                                    && same_cell(&pr[Column(c)], &ref_row[Column(c)])
                            }) && (right_start..cols).all(|c| {
                                same_cell(&cr[Column(c)], &ref_row[Column(c)])
                                    && same_cell(&pr[Column(c)], &ref_row[Column(c)])
                            })
                        });
                        if margins_uniform {
                            continue;
                        }
                        let (ic, ip, ib) = profile.cache.get_or_insert_with(|| {
                            let from = profile.left;
                            let to = cols - profile.right;
                            let ib = hash_row_range(blank_row, from, to);
                            let mut ic = vec![ib; rows];
                            let mut ip = vec![ib; rows];
                            for r in 0..rows {
                                if cur_hashes[r] == prev_hashes[r] {
                                    if cur_hashes[r] != blank_hash {
                                        let h = hash_row_range(cur_row(r), from, to);
                                        ic[r] = h;
                                        ip[r] = h;
                                    }
                                } else {
                                    if cur_hashes[r] != blank_hash {
                                        ic[r] = hash_row_range(cur_row(r), from, to);
                                    }
                                    if prev_hashes[r] != blank_hash {
                                        ip[r] = hash_row_range(prev_row(r), from, to);
                                    }
                                }
                            }
                            (ic, ip, ib)
                        });
                        if let Some(m) = find_scroll_in_range(ic, ip, Some(*ib), lo, hi) {
                            let m_len = m.b - m.a;
                            let best_len = best.map_or(0, |b| b.b - b.a);
                            let min_gain = if exact.is_some() { 2 } else { 1 };
                            if m_len >= best_len + min_gain {
                                best = Some(m);
                                // Stop hashing further margin profiles once this
                                // profile already explains almost all changed rows.
                                if m_len + 4 >= diff_rows {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            if let Some(m) = best {
                chosen = Some((idx, m));
                break;
            }
        }
        let Some((idx, m)) = chosen else {
            break;
        };
        let (lo, hi) = ranges.swap_remove(idx);
        if m.top.saturating_sub(lo) >= 3 {
            ranges.push((lo, m.top));
        }
        if hi.saturating_sub(m.bottom + 1) >= 3 {
            ranges.push((m.bottom + 1, hi));
        }
        moves.push(m);
    }
    moves.sort_by_key(|m| m.top);
    moves
}

/// A scroll block restricted to horizontal column range `left..right` (0-based),
/// emitted via `DECLRMM` (`CSI ? 69 h` + `DECSLRM`) by the client `Viewport`
/// when the physical terminal supports left/right margins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SplitScrollMove {
    pub scroll: ScrollMove,
    pub left: usize,
    pub right: usize,
}

/// Detects a vertical scroll inside a horizontal sub-region (`left..right`, e.g.
/// a left/right split pane in tmux or vim) for client `Viewport` `DECLRMM` output.
pub(crate) fn find_split_scroll_moves<'a, FCur, FPrev>(
    cur_hashes: &[u64],
    prev_hashes: &[u64],
    blank_row: &Row<GridCell>,
    blank_hash: u64,
    cols: usize,
    mut cur_row: FCur,
    mut prev_row: FPrev,
) -> Vec<SplitScrollMove>
where
    FCur: FnMut(usize) -> &'a Row<GridCell>,
    FPrev: FnMut(usize) -> &'a Row<GridCell>,
{
    let rows = cur_hashes.len();
    if rows != prev_hashes.len() || rows < 3 || cols < 16 {
        return Vec::new();
    }
    let mut diff_lo = rows;
    let mut diff_hi = 0usize;
    let mut diff_rows = 0usize;
    let mut col_lo = cols;
    let mut col_hi = 0usize;
    for r in 0..rows {
        if cur_hashes[r] != prev_hashes[r] {
            diff_rows += 1;
            if diff_lo == rows {
                diff_lo = r;
            }
            diff_hi = r + 1;
            let cr = cur_row(r);
            let pr = prev_row(r);
            for c in 0..cols {
                if !same_cell(&cr[Column(c)], &pr[Column(c)]) {
                    col_lo = col_lo.min(c);
                    col_hi = col_hi.max(c + 1);
                }
            }
        }
    }
    if diff_rows < 3 || col_hi <= col_lo {
        return Vec::new();
    }
    let width = col_hi - col_lo;
    // Must be a proper horizontal sub-region (split pane) wide enough to beat in-place.
    if width < (cols / 4).max(8) || (col_lo == 0 && col_hi == cols) || width + 4 >= cols {
        return Vec::new();
    }
    // Reject candidates where a wide glyph straddles `col_lo` or `col_hi` on any row
    // in the scrolling span: physical DECSLRM + SU/SD would split and blank the half
    // outside `left..right`, which `Viewport::shift_rows` does not track as dirty.
    for r in diff_lo..diff_hi {
        let cr = cur_row(r);
        let pr = prev_row(r);
        if col_lo > 0
            && (cr[Column(col_lo)].flags.contains(Flags::WIDE_CHAR_SPACER)
                || pr[Column(col_lo)].flags.contains(Flags::WIDE_CHAR_SPACER)
                || cr[Column(col_lo - 1)].flags.contains(Flags::WIDE_CHAR)
                || pr[Column(col_lo - 1)].flags.contains(Flags::WIDE_CHAR))
        {
            return Vec::new();
        }
        if col_hi < cols
            && (cr[Column(col_hi)].flags.contains(Flags::WIDE_CHAR_SPACER)
                || pr[Column(col_hi)].flags.contains(Flags::WIDE_CHAR_SPACER)
                || cr[Column(col_hi - 1)].flags.contains(Flags::WIDE_CHAR)
                || pr[Column(col_hi - 1)].flags.contains(Flags::WIDE_CHAR))
        {
            return Vec::new();
        }
    }
    let ib = hash_row_range(blank_row, col_lo, col_hi);
    let mut ic = vec![ib; rows];
    let mut ip = vec![ib; rows];
    for r in 0..rows {
        if cur_hashes[r] == prev_hashes[r] {
            if cur_hashes[r] != blank_hash {
                let h = hash_row_range(cur_row(r), col_lo, col_hi);
                ic[r] = h;
                ip[r] = h;
            }
        } else {
            if cur_hashes[r] != blank_hash {
                ic[r] = hash_row_range(cur_row(r), col_lo, col_hi);
            }
            if prev_hashes[r] != blank_hash {
                ip[r] = hash_row_range(prev_row(r), col_lo, col_hi);
            }
        }
    }
    find_scroll_in_range(&ic, &ip, Some(ib), diff_lo, diff_hi)
        .map(|scroll| vec![SplitScrollMove { scroll, left: col_lo, right: col_hi }])
        .unwrap_or_default()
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
    /// `(term_id, row_index, row_gen)` when created directly from a `Terminal`'s
    /// damage-tracked hash cache; lets `snapshot_rows_from` skip cell checks in O(1).
    pub origin: Option<(u64, usize, u64)>,
}

impl RowSnapshot {
    pub fn of(line: Row<GridCell>, cols: usize) -> Self {
        let hash = hash_row(&line, cols);
        Self { line: Arc::new(line), cols, hash, origin: None }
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

#[inline(always)]
fn hash_cell_into(h: &mut RowHasher, cell: &GridCell) {
    use std::hash::{Hash, Hasher};
    if is_default_blank(cell) {
        h.write_u64(u64::from(' ' as u32));
        return;
    }
    let ch = cell_char(cell);
    let attr = Attr::of(cell);
    h.write_u64(u64::from(ch) | u64::from(attr.flags) << 32);
    h.write_u64(u64::from(attr.fg.key()) | u64::from(attr.bg.key()) << 32);
    if cell.extra.is_some() {
        if attr.underline_color != Color::Default {
            h.write_u32(attr.underline_color.key());
        }
        if let Some(marks) = cell.zerowidth() {
            marks.hash(h);
        }
        if let Some(link) = cell.hyperlink() {
            link.id().hash(h);
            link.uri().hash(h);
        }
    }
}

pub(crate) fn hash_row_range(row: &Row<GridCell>, from: usize, to: usize) -> u64 {
    use std::hash::Hasher;
    let mut h = RowHasher(0);
    for col in from..to {
        hash_cell_into(&mut h, &row[Column(col)]);
    }
    h.finish()
}

fn hash_row_cols(row: &Row<GridCell>, cols: &[usize]) -> u64 {
    use std::hash::Hasher;
    let mut h = RowHasher(0);
    for &col in cols {
        hash_cell_into(&mut h, &row[Column(col)]);
    }
    h.finish()
}

pub(crate) fn hash_row(row: &Row<GridCell>, cols: usize) -> u64 {
    hash_row_range(row, 0, cols)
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
    /// Session-scoped stateful OSC side state (progress bar, CWD, palette, pointer, iTerm2).
    side_state: SideState,
    /// Position-anchored shell integration marks (`OSC 133` / `OSC 633`).
    prompt_marks: PromptMarks,
    /// Inline graphics store (Kitty Graphics, Sixel, iTerm2 inline images).
    graphics: GraphicsStore,
    /// Position-anchored Kitty text sizing spans (`OSC 66`).
    sized_text: SizedTextSpans,
    /// Primary-screen anchored extensions saved while on the alternate screen.
    saved_primary_marks: Option<PromptMarks>,
    saved_primary_sized: Option<SizedTextSpans>,
    saved_primary_placements: Vec<crate::terminal_ext::ImagePlacement>,
    /// Known cell pixel dimensions `(width, height)` for sizing graphics.
    cell_px: (u16, u16),
    /// Mirrors `Terminal::synchronized` so `Tracked::report_private_mode` can answer `?2026`.
    synchronized_active: bool,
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
            side_state: SideState::default(),
            prompt_marks: PromptMarks::default(),
            graphics: GraphicsStore::default(),
            sized_text: SizedTextSpans::default(),
            saved_primary_marks: None,
            saved_primary_sized: None,
            saved_primary_placements: Vec::new(),
            cell_px: (0, 0),
            synchronized_active: false,
        }
    }
}

/// Reverse video, highlight mouse, urxvt/SGR-pixel mouse, grapheme cluster width (2027),
/// dark/light color scheme updates (2031), and in-band window resize notifications (2048).
const KEPT_MODES: [u16; 7] = [5, 1001, 1015, 1016, 2027, 2031, 2048];

/// Bytes kept from the parsers: a screen/tmux title string `ESC k … ST`,
/// extended strings (OSC, APC, DCS), and the rest of a sequence longer than
/// its limit. All end at BEL/ST (or ST only for APC/DCS), and CAN/SUB cancels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Skip {
    Off,
    /// An ESC at ground, held to see whether `k`, `]`, `_`, `P`, or `[` follows.
    Esc,
    In,
    InEsc,
    /// Overflowed APC/DCS string: exits ONLY on ST (`ESC \`), CAN/SUB, or nested ESC.
    InSt,
    InStEsc,
    /// The tail of a CSI sequence longer than `MAX_SEQUENCE`; exits on a
    /// CSI final byte (`0x40..=0x7e`), CAN/SUB, or a nested ESC.
    InCsi,
    /// Buffering an OSC string (`ESC ] ... BEL/ST`).
    Osc,
    OscEsc,
    /// Buffering an APC string (`ESC _ ... ST`), e.g. Kitty Graphics.
    Apc,
    ApcEsc,
    /// Buffering a DCS string (`ESC P ... ST`), e.g. Sixel, XTGETTCAP, tmux passthrough.
    Dcs,
    DcsEsc,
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

static NEXT_TERM_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct RowHashCache {
    cols: usize,
    rows: usize,
    offset: usize,
    kept_gen: u64,
    alt_screen: bool,
    next_gen: u64,
    hashes: Vec<u64>,
    gens: Vec<u64>,
    dirty: Vec<usize>,
}

impl RowHashCache {
    fn invalidate(&mut self) {
        self.hashes.clear();
        self.gens.clear();
        self.dirty.clear();
    }
}

const HISTORY_CHUNK_LINES: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LineMeta {
    end: u32,
    wrapped: bool,
}

/// Contiguous byte arena storing up to `HISTORY_CHUNK_LINES` compacted rows,
/// avoiding per-line heap allocations and cold pointer chasing during bursts.
struct HistoryChunk {
    data: Vec<u8>,
    lines: Vec<LineMeta>,
    head: usize,
}

impl HistoryChunk {
    fn new() -> Self {
        Self {
            data: Vec::with_capacity(64 * 1024),
            lines: Vec::with_capacity(HISTORY_CHUNK_LINES),
            head: 0,
        }
    }

    #[inline]
    fn clear(&mut self) {
        self.data.clear();
        self.lines.clear();
        self.head = 0;
    }

    #[inline]
    fn len(&self) -> usize {
        self.lines.len() - self.head
    }

    #[inline]
    fn line(&self, idx: usize) -> (&[u8], bool) {
        let slot = self.head + idx;
        let start = if slot == 0 { 0 } else { self.lines[slot - 1].end as usize };
        let meta = self.lines[slot];
        (&self.data[start..meta.end as usize], meta.wrapped)
    }
}

/// Compacted scrollback older than alacritty's hot ring, all at width `cols`.
struct ScrollbackStore {
    chunks: VecDeque<HistoryChunk>,
    spare: Option<HistoryChunk>,
    total_lines: usize,
    cols: u16,
    gen: u64,
}

impl ScrollbackStore {
    fn new(cols: u16) -> Self {
        Self {
            chunks: VecDeque::new(),
            spare: None,
            total_lines: 0,
            cols,
            gen: 1,
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.total_lines
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.total_lines == 0
    }

    fn clear(&mut self, cols: u16) {
        self.spare = None;
        if self.total_lines > 0 || !self.chunks.is_empty() || self.cols != cols {
            self.chunks.clear();
            self.total_lines = 0;
            self.cols = cols;
            self.gen = self.gen.wrapping_add(1).max(1);
        }
    }

    #[inline]
    fn push_with(&mut self, wrapped: bool, write: impl FnOnce(&mut Vec<u8>)) {
        let need_new = self
            .chunks
            .back()
            .is_none_or(|c| c.lines.len() >= HISTORY_CHUNK_LINES || c.data.len() > 256 * 1024);
        if need_new {
            let mut chunk = self.spare.take().unwrap_or_else(HistoryChunk::new);
            chunk.clear();
            self.chunks.push_back(chunk);
        }
        let chunk = self.chunks.back_mut().expect("chunk just pushed");
        write(&mut chunk.data);
        let end = u32::try_from(chunk.data.len()).expect("history chunk exceeds 4 GiB");
        chunk.lines.push(LineMeta { end, wrapped });
        self.total_lines += 1;
    }

    fn drop_front(&mut self, mut count: usize) {
        while count > 0 {
            let Some(front) = self.chunks.front_mut() else {
                break;
            };
            let avail = front.len();
            if count >= avail {
                count -= avail;
                self.total_lines -= avail;
                if let Some(popped) = self.chunks.pop_front() {
                    if self.spare.is_none() && popped.data.capacity() <= 512 * 1024 {
                        self.spare = Some(popped);
                    }
                }
            } else {
                front.head += count;
                self.total_lines -= count;
                break;
            }
        }
    }

    fn get(&self, mut idx: usize) -> (&[u8], bool) {
        for chunk in &self.chunks {
            let len = chunk.len();
            if idx < len {
                return chunk.line(idx);
            }
            idx -= len;
        }
        (&[], false)
    }

    fn for_each_from(&self, mut skip: usize, mut f: impl FnMut(&[u8], bool)) {
        for chunk in &self.chunks {
            let len = chunk.len();
            if skip >= len {
                skip -= len;
                continue;
            }
            for i in skip..len {
                let (bytes, wrapped) = chunk.line(i);
                f(bytes, wrapped);
            }
            skip = 0;
        }
    }

    fn bump(&mut self) {
        self.gen = self.gen.wrapping_add(1).max(1);
    }
}

/// O(visible_rows) materialized window for scrolled rows that fall into `kept`.
#[derive(Default)]
struct ViewWindow {
    offset: usize,
    cols: usize,
    rows: usize,
    hot: usize,
    kept_gen: u64,
    first_hot_row: usize,
    kept_rows: Vec<Row<GridCell>>,
}

impl ViewWindow {
    fn valid(&self, offset: usize, cols: usize, rows: usize, hot: usize, kept_gen: u64) -> bool {
        self.offset == offset
            && self.cols == cols
            && self.rows == rows
            && self.hot == hot
            && self.kept_gen == kept_gen
            && self.kept_rows.len() == self.first_hot_row
    }

    fn invalidate(&mut self) {
        self.kept_gen = 0;
        self.first_hot_row = 0;
        self.kept_rows.clear();
    }
}

pub struct Terminal {
    id: u64,
    /// In a cell because rendering an alternate screen briefly swaps to the
    /// primary one, which alacritty offers no other way to read.
    term: RefCell<Term<Events>>,
    hash_cache: RefCell<RowHashCache>,
    parser: Processor,
    events: Events,
    extra: Extra,
    probe: Parser,
    ground: bool,
    /// An ESC started a sequence that has not ended.
    in_sequence: bool,
    /// Previous stepped byte was ESC (tracks whether current sequence is a CSI).
    after_esc: bool,
    /// Active unfinished sequence is a CSI (`ESC [`).
    seq_is_csi: bool,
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
    /// History older than alacritty's hot ring, oldest first, lazily reflowed
    /// to `self.size.0` on demand.
    kept: RefCell<ScrollbackStore>,
    /// Virtual scroll offset (`0` = live; `1..=scrollback_len()` = scrolled back).
    /// Always `0` while on the alternate screen.
    view_offset: StdCell<usize>,
    /// Materialized `kept` rows for the visible viewport when `view_offset > hot`.
    view_window: RefCell<ViewWindow>,
    /// Total scrollback limit (`kept + hot`).
    history: usize,
    /// `feed_to_ground`'s buffer, kept: a large allocation each feed cost
    /// more than the parsing in musl's allocator.
    pass: Vec<u8>,
    /// Buffer for in-progress OSC / APC / DCS strings intercepted in `feed_observed`.
    ext_buf: Vec<u8>,
    /// Recursion guard for unwrapping nested `DCS tmux;` / `screen` passthrough.
    ext_depth: u8,
    // Last explicit shell or application event, independent of screen scrolling.
    pub(crate) activity: &'static str,
    pub(crate) alerts: VecDeque<&'static str>,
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
    grapheme_2027: bool,
    color_scheme_2031: bool,
    inband_resize_2048: bool,
}

impl Terminal {
    pub fn new() -> Self {
        Self::with_size(80, 24)
    }

    pub fn with_size(cols: u16, rows: u16) -> Self {
        Self::with_history(cols, rows, DEFAULT_SCROLLBACK_LIMIT)
    }

    /// `history` lines of scrollback; a client's mirror needs none.
    pub fn with_history(cols: u16, rows: u16, history: usize) -> Self {
        let size = (cols.max(1), rows.max(1));
        let history = history.min(MAX_SCROLLBACK_LIMIT);
        let hot_cap = history.min(HOT_HISTORY_CAP);
        let (cols, rows) = (usize::from(size.0.max(2)), usize::from(size.1));
        let events = Events::default();
        let config = Config {
            scrolling_history: hot_cap,
            kitty_keyboard: true,
            ..Config::default()
        };
        let term = Term::new(config, &TermSize::new(cols, rows), events.clone());
        Terminal {
            id: NEXT_TERM_ID.fetch_add(1, Ordering::Relaxed),
            term: RefCell::new(term),
            hash_cache: RefCell::new(RowHashCache::default()),
            parser: Processor::new(),
            events,
            extra: Extra::new(rows),
            probe: Parser::new(),
            pass: Vec::new(),
            ext_buf: Vec::new(),
            ext_depth: 0,
            activity: "",
            alerts: VecDeque::new(),
            ground: true,
            in_sequence: false,
            after_esc: false,
            seq_is_csi: false,
            synchronized: false,
            probe_soft_reset: false,
            run: 0,
            skip: Skip::Off,
            size,
            kept: RefCell::new(ScrollbackStore::new(size.0)),
            view_offset: StdCell::new(0),
            view_window: RefCell::new(ViewWindow::default()),
            history,
        }
    }

    pub fn history_limit(&self) -> usize {
        self.history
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
        self.hash_cache.get_mut().invalidate();
        self.view_window.get_mut().invalidate();
        if self.kept.get_mut().is_empty() {
            self.kept.get_mut().cols = cols;
        }
        self.extra.region = (0, usize::from(rows));
        self.extra.kept_alt = None;
        self.extra.prompt_marks.on_resize(usize::from(rows), usize::from(cols));
        self.extra.graphics.on_resize(usize::from(rows), usize::from(cols));
        self.extra.sized_text.on_resize(usize::from(rows), usize::from(cols));
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        self.feed_to_ground(bytes);
    }

    /// Feeds `bytes` and returns how many of them end at a point where no
    /// escape sequence or UTF-8 character is half done.
    pub fn feed_to_ground(&mut self, bytes: &[u8]) -> usize {
        self.feed_observed(bytes, &mut |_, _| {})
    }

    /// Side effects see the same bounded, cancelled sequences as the grid
    /// parser, so an unfinished OSC cannot grow a separate parser forever.
    pub(crate) fn feed_with_effects(&mut self, bytes: &[u8], parser: &mut Parser, effects: &mut Effects) -> usize {
        self.feed_observed(bytes, &mut |chunk, cancel| {
            if cancel { *parser = Parser::new(); } else { parser.advance(effects, chunk); }
        })
    }

    fn feed_observed(&mut self, bytes: &[u8], observe: &mut dyn FnMut(&[u8], bool)) -> usize {
        let mut cut = 0;
        let mut index = 0;
        // Zero-copy fast path: when starting at ground with no skipped sequence,
        // scan the longest contiguous prefix of ground-preserving units (printable
        // ASCII, common C0, valid printable UTF-8, and simple digit-only CSIs)
        // and feed the slice directly without copying through `self.pass`.
        if self.skip == Skip::Off && self.ground {
            let mut end = 0;
            while end < bytes.len() {
                let b = bytes[end];
                if (0x20..0x7f).contains(&b) || matches!(b, b'\r' | b'\n' | b'\t' | 0x08) {
                    end += 1;
                } else if b == 0x1b && bytes.get(end + 1) == Some(&b'[') {
                    if let Some(len) = simple_csi(&bytes[end + 2..]) {
                        end += 2 + len;
                    } else {
                        break;
                    }
                } else if b >= 0xc2 {
                    if let Some(len) = printable_char(&bytes[end..]) {
                        end += len;
                    } else {
                        break;
                    }
                } else {
                    break;
                }
            }
            if end > 0 {
                let fast = &bytes[..end];
                observe(fast, false);
                self.flush_slice(fast);
                self.run = 0;
                cut = end;
                index = end;
                if index == bytes.len() {
                    if std::mem::take(&mut self.extra.history_cleared) {
                        self.kept.get_mut().clear(self.size.0);
                        self.view_offset.set(0);
                        self.view_window.get_mut().invalidate();
                        self.hash_cache.get_mut().invalidate();
                    }
                    return cut;
                }
            }
        }
        let mut pass = std::mem::take(&mut self.pass);
        pass.reserve(bytes.len() - index);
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
                // Intercept OSC (`ESC ]`), APC (`ESC _`), and DCS (`ESC P`) so
                // stateful OSCs, anchored marks/text-sizing, inline graphics,
                // large OSC 52, and DCS queries/passthrough are handled cleanly
                // with exact cursor coordinates and dedicated size bounds.
                Skip::Esc if byte == b']' => {
                    self.ext_buf.clear();
                    self.skip = Skip::Osc;
                    index += 1;
                    continue;
                }
                Skip::Esc if byte == b'_' => {
                    self.ext_buf.clear();
                    self.skip = Skip::Apc;
                    index += 1;
                    continue;
                }
                Skip::Esc if byte == b'P' => {
                    self.ext_buf.clear();
                    self.skip = Skip::Dcs;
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
                Skip::Osc | Skip::OscEsc => {
                    if matches!(byte, 0x18 | 0x1a) {
                        self.ext_buf.clear();
                        self.skip = Skip::Off;
                        self.ground = true;
                        self.in_sequence = false;
                        self.run = 0;
                        cut = index + 1;
                        index += 1;
                        continue;
                    }
                    let done = (self.skip == Skip::Osc && byte == 0x07)
                        || (self.skip == Skip::OscEsc && byte == b'\\');
                    if done {
                        let bell = byte == 0x07;
                        let body = std::mem::take(&mut self.ext_buf);
                        self.skip = Skip::Off;
                        self.ground = true;
                        self.in_sequence = false;
                        self.run = 0;
                        self.dispatch_ext_osc(&body, bell, &mut pass, observe);
                        self.ext_buf = body;
                        self.ext_buf.clear();
                        if self.ext_buf.capacity() > MAX_SEQUENCE {
                            self.ext_buf.shrink_to(0);
                        }
                        cut = index + 1;
                        index += 1;
                        continue;
                    }
                    if self.skip == Skip::OscEsc {
                        if byte == 0x1b {
                            // Second ESC aborts the unfinished OSC and starts a fresh ESC sequence.
                            self.ext_buf.clear();
                            self.skip = Skip::Esc;
                            self.ground = false;
                            self.run = 0;
                            index += 1;
                            continue;
                        }
                        // ESC followed by non-`\` aborts unfinished OSC and begins a new ESC sequence.
                        self.ext_buf.clear();
                        self.skip = Skip::Esc;
                        self.ground = false;
                        self.run = 0;
                        continue;
                    }
                    if byte == 0x1b {
                        self.skip = Skip::OscEsc;
                        index += 1;
                        continue;
                    }
                    let limit = if self.ext_buf.starts_with(b"1337;File=") {
                        MAX_IMAGE_BYTES
                    } else if self.ext_buf.starts_with(b"52;") {
                        MAX_OSC52_BYTES
                    } else {
                        MAX_SEQUENCE
                    };
                    if self.ext_buf.len() >= limit {
                        self.ext_buf.clear();
                        self.ext_buf.shrink_to(0);
                        self.skip = Skip::In;
                        self.ground = false;
                        self.run = 0;
                        index += 1;
                        continue;
                    }
                    self.ext_buf.push(byte);
                    index += 1;
                    continue;
                }
                Skip::Apc | Skip::ApcEsc => {
                    if matches!(byte, 0x18 | 0x1a) {
                        self.ext_buf.clear();
                        self.skip = Skip::Off;
                        self.ground = true;
                        self.in_sequence = false;
                        self.run = 0;
                        cut = index + 1;
                        index += 1;
                        continue;
                    }
                    if self.skip == Skip::ApcEsc && byte == b'\\' {
                        let body = std::mem::take(&mut self.ext_buf);
                        self.skip = Skip::Off;
                        self.ground = true;
                        self.in_sequence = false;
                        self.run = 0;
                        self.dispatch_ext_apc(&body, &mut pass, observe);
                        self.ext_buf = body;
                        self.ext_buf.clear();
                        if self.ext_buf.capacity() > MAX_SEQUENCE {
                            self.ext_buf.shrink_to(0);
                        }
                        cut = index + 1;
                        index += 1;
                        continue;
                    }
                    if self.skip == Skip::ApcEsc {
                        if byte == 0x1b {
                            self.ext_buf.clear();
                            self.skip = Skip::Esc;
                            self.ground = false;
                            self.run = 0;
                            index += 1;
                            continue;
                        }
                        self.ext_buf.clear();
                        self.skip = Skip::Esc;
                        self.ground = false;
                        self.run = 0;
                        continue;
                    }
                    if byte == 0x1b {
                        self.skip = Skip::ApcEsc;
                        index += 1;
                        continue;
                    }
                    if self.ext_buf.len() >= MAX_IMAGE_BYTES {
                        self.ext_buf.clear();
                        self.ext_buf.shrink_to(0);
                        self.skip = Skip::InSt;
                        self.ground = false;
                        self.run = 0;
                        index += 1;
                        continue;
                    }
                    self.ext_buf.push(byte);
                    index += 1;
                    continue;
                }
                Skip::Dcs | Skip::DcsEsc => {
                    if matches!(byte, 0x18 | 0x1a) {
                        self.ext_buf.clear();
                        self.skip = Skip::Off;
                        self.ground = true;
                        self.in_sequence = false;
                        self.run = 0;
                        cut = index + 1;
                        index += 1;
                        continue;
                    }
                    if self.skip == Skip::DcsEsc && byte == b'\\' {
                        let body = std::mem::take(&mut self.ext_buf);
                        self.skip = Skip::Off;
                        self.ground = true;
                        self.in_sequence = false;
                        self.run = 0;
                        self.dispatch_ext_dcs(&body, &mut pass, observe);
                        self.ext_buf = body;
                        self.ext_buf.clear();
                        if self.ext_buf.capacity() > MAX_SEQUENCE {
                            self.ext_buf.shrink_to(0);
                        }
                        cut = index + 1;
                        index += 1;
                        continue;
                    }
                    if self.skip == Skip::DcsEsc {
                        if byte == 0x1b {
                            // Inside tmux (`DCS tmux;...`) or GNU screen (`DCS \x1b\x1b...`)
                            // passthrough, every inner ESC is escaped as `\x1b\x1b`.
                            // Keep the escaped pair intact so `unwrap_mux_dcs` can unescape it
                            // (including inner ST `\x1b\x1b\\` before the outer ST `\x1b\\`).
                            if self.ext_buf.is_empty()
                                || self.ext_buf.starts_with(b"tmux;")
                                || self.ext_buf.starts_with(b"\x1b\x1b")
                            {
                                if self.ext_buf.len() + 2 > MAX_IMAGE_BYTES {
                                    self.ext_buf.clear();
                                    self.ext_buf.shrink_to(0);
                                    self.skip = Skip::InSt;
                                    self.ground = false;
                                    self.run = 0;
                                } else {
                                    self.ext_buf.push(0x1b);
                                    self.ext_buf.push(0x1b);
                                    self.skip = Skip::Dcs;
                                }
                            } else {
                                // Non-mux DCS followed by double ESC aborts and starts a fresh ESC.
                                self.ext_buf.clear();
                                self.skip = Skip::Esc;
                                self.ground = false;
                                self.run = 0;
                            }
                            index += 1;
                            continue;
                        }
                        self.ext_buf.clear();
                        self.skip = Skip::Esc;
                        self.ground = false;
                        self.run = 0;
                        continue;
                    }
                    if byte == 0x1b {
                        self.skip = Skip::DcsEsc;
                        index += 1;
                        continue;
                    }
                    if self.ext_buf.len() >= MAX_IMAGE_BYTES {
                        self.ext_buf.clear();
                        self.ext_buf.shrink_to(0);
                        self.skip = Skip::InSt;
                        self.ground = false;
                        self.run = 0;
                        index += 1;
                        continue;
                    }
                    self.ext_buf.push(byte);
                    index += 1;
                    continue;
                }
                Skip::In | Skip::InEsc if matches!(byte, 0x07 | 0x18 | 0x1a) || (self.skip == Skip::InEsc && byte == b'\\') => {
                    self.skip = Skip::Off;
                    self.ground = true;
                    self.in_sequence = false;
                }
                Skip::InEsc if byte != 0x1b => {
                    self.skip = Skip::Esc;
                    self.ground = false;
                    self.run = 0;
                    continue;
                }
                Skip::In | Skip::InEsc => {
                    self.skip = if byte == 0x1b { Skip::InEsc } else { Skip::In };
                    index += 1;
                    continue;
                }
                Skip::InSt | Skip::InStEsc if matches!(byte, 0x18 | 0x1a) || (self.skip == Skip::InStEsc && byte == b'\\') => {
                    self.skip = Skip::Off;
                    self.ground = true;
                    self.in_sequence = false;
                }
                Skip::InStEsc if byte != 0x1b => {
                    self.skip = Skip::Esc;
                    self.ground = false;
                    self.run = 0;
                    continue;
                }
                Skip::InSt | Skip::InStEsc => {
                    self.skip = if byte == 0x1b { Skip::InStEsc } else { Skip::InSt };
                    index += 1;
                    continue;
                }
                Skip::InCsi if byte == 0x1b => {
                    self.skip = Skip::Esc;
                    self.ground = false;
                    self.in_sequence = false;
                    self.run = 0;
                    index += 1;
                    continue;
                }
                Skip::InCsi if (0x40..=0x7e).contains(&byte) || matches!(byte, 0x18 | 0x1a) => {
                    self.skip = Skip::Off;
                    self.ground = true;
                    self.in_sequence = false;
                }
                Skip::InCsi => {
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
                    let is_csi = self.seq_is_csi;
                    observe(&pass, false);
                    self.flush(&mut pass);
                    observe(&[], true);
                    self.parser = Processor::new();
                    self.step(0x18, &mut pass);
                    self.skip = if is_csi { Skip::InCsi } else { Skip::In };
                    self.ground = false;
                    self.seq_is_csi = false;
                    self.after_esc = false;
                    self.run = 0;
                }
            }
            if self.probe_soft_reset {
                self.probe_soft_reset = false;
                observe(&pass, false);
                self.flush(&mut pass);
                let mut handler = Tracked::<true>::new(
                    self.term.get_mut(),
                    &mut self.extra,
                    &self.events,
                );
                handler.soft_reset();
            }
            index += 1;
        }
        observe(&pass, false);
        self.flush(&mut pass);
        self.pass = pass;
        if std::mem::take(&mut self.extra.history_cleared) {
            self.kept.get_mut().clear(self.size.0);
            self.view_offset.set(0);
            self.view_window.get_mut().invalidate();
            self.hash_cache.get_mut().invalidate();
        }
        cut
    }

    fn activity(&mut self, state: &'static str) {
        self.activity = state;
        if state != "running" {
            if self.alerts.len() == 32 { self.alerts.pop_front(); }
            self.alerts.push_back(state);
        }
    }

    fn dispatch_ext_osc(
        &mut self,
        body: &[u8],
        bell: bool,
        pass: &mut Vec<u8>,
        observe: &mut dyn FnMut(&[u8], bool),
    ) {
        if crate::terminal_ext::is_notification_osc(body) {
            let state = match body {
                b"9;rsh:waiting" => "waiting",
                b"9;rsh:completed" => "completed",
                b"9;rsh:failed" => "failed",
                b"9;rsh:running" => "running",
                _ => "attention",
            };
            self.activity(state);
        }
        // Large iTerm2 inline image (`OSC 1337;File=...`)
        if let Some(file_rest) = body.strip_prefix(b"1337;").filter(|r| r.starts_with(b"File=")) {
            observe(pass, false);
            self.flush(pass);
            let cursor = self.cursor();
            let screen = (usize::from(self.size.0), usize::from(self.size.1));
            let cell_px = self.extra.cell_px;
            let eff = self.extra.graphics.handle_iterm2_osc(file_rest, cursor, screen, cell_px);
            self.apply_graphic_cursor(eff.cursor_advance);
            return;
        }
        // Position-anchored shell integration (`OSC 133` / `OSC 633`)
        if let Some((osc_num, rest)) = body
            .strip_prefix(b"133;")
            .map(|r| (133u16, r))
            .or_else(|| body.strip_prefix(b"633;").map(|r| (633u16, r)))
        {
            observe(pass, false);
            self.flush(pass);
            let cursor = self.cursor();
            let mut fields = rest.split(|&b| b == b';');
            let state = match fields.next() {
                Some(b"C") => Some("running"),
                Some(b"D") => Some(match fields.next() {
                    Some(b"0" | b"") | None => "completed",
                    Some(_) => "failed",
                }),
                _ => None,
            };
            if let Some(state) = state {
                self.activity(state);
            }
            self.extra.prompt_marks.record(cursor.0, cursor.1, osc_num, rest);
            return;
        }
        // Position-anchored Kitty text sizing (`OSC 66;<meta>;<text>`)
        if let Some(rest) = body.strip_prefix(b"66;") {
            observe(pass, false);
            self.flush(pass);
            if let Some(sep) = rest.iter().position(|&b| b == b';') {
                let cursor = self.cursor();
                let advance = self.extra.sized_text.record(cursor.0, cursor.1, &rest[..sep], &rest[sep + 1..]);
                if advance > 0 {
                    let cols = usize::from(self.size.0);
                    let next_col = (cursor.1 + advance).min(cols.saturating_sub(1));
                    self.term.get_mut().goto(cursor.0 as i32, next_col);
                }
            }
            return;
        }
        // Large OSC 52 clipboard payload: forward verbatim to observer (bypassing alacritty's 256 KiB cap)
        if body.starts_with(b"52;") && body.len() > MAX_SEQUENCE {
            observe(pass, false);
            self.flush(pass);
            let mut full = Vec::with_capacity(body.len() + 4);
            full.extend_from_slice(b"\x1b]");
            full.extend_from_slice(body);
            full.extend_from_slice(if bell { b"\x07" } else { b"\x1b\\" });
            observe(&full, false);
            return;
        }
        // Standard & stateful OSCs (`<= MAX_SEQUENCE`)
        let params: Vec<&[u8]> = body.split(|&b| b == b';').collect();
        let route = self.extra.side_state.apply_osc(&params);
        let mut full = Vec::with_capacity(body.len() + 4);
        full.extend_from_slice(b"\x1b]");
        full.extend_from_slice(body);
        full.extend_from_slice(if bell { b"\x07" } else { b"\x1b\\" });
        match route {
            OscRoute::State => {
                // Keep alacritty's internal palette synced for OSC 4/10/11/12/104/110/111/112,
                // while SideState owns emission/restore/reset (never duplicated in Effects::bytes).
                if matches!(params.first().copied(), Some(b"4" | b"10" | b"11" | b"12" | b"104" | b"110" | b"111" | b"112")) {
                    observe(pass, false);
                    self.flush(pass);
                    self.flush_slice(&full);
                }
            }
            OscRoute::Query | OscRoute::PassThrough | OscRoute::Anchored => {
                pass.extend_from_slice(&full);
            }
        }
    }

    fn dispatch_ext_apc(
        &mut self,
        body: &[u8],
        pass: &mut Vec<u8>,
        observe: &mut dyn FnMut(&[u8], bool),
    ) {
        if let Some(kitty_body) = body.strip_prefix(b"G") {
            observe(pass, false);
            self.flush(pass);
            let cursor = self.cursor();
            let screen = (usize::from(self.size.0), usize::from(self.size.1));
            let cell_px = self.extra.cell_px;
            let eff = self.extra.graphics.handle_kitty_apc(kitty_body, cursor, screen, cell_px);
            self.apply_graphic_cursor(eff.cursor_advance);
        }
    }

    fn dispatch_ext_dcs(
        &mut self,
        body: &[u8],
        pass: &mut Vec<u8>,
        observe: &mut dyn FnMut(&[u8], bool),
    ) {
        // Nested multiplexer passthrough (`DCS tmux;...` or GNU `screen` `DCS \x1b\x1b...`)
        if self.ext_depth < 2 {
            if let Some(inner) = terminal_ext::unwrap_mux_dcs(body) {
                observe(pass, false);
                self.flush(pass);
                self.ext_depth += 1;
                self.feed_observed(&inner, observe);
                self.ext_depth -= 1;
                // An unterminated sequence inside a complete outer DCS must not
                // poison the outer parser's ground/skip invariants.
                if !self.ground || self.skip != Skip::Off {
                    self.skip = Skip::Off;
                    self.ground = true;
                    self.in_sequence = false;
                    self.seq_is_csi = false;
                    self.after_esc = false;
                    self.run = 0;
                    self.ext_buf.clear();
                    self.probe = Parser::new();
                    self.parser = Processor::new();
                    observe(&[], true);
                }
                return;
            }
        }
        // Sixel graphics (`DCS [params] q <sixel> ST`)
        if terminal_ext::is_sixel_dcs(body) {
            observe(pass, false);
            self.flush(pass);
            let mut full = Vec::with_capacity(body.len() + 4);
            full.extend_from_slice(b"\x1bP");
            full.extend_from_slice(body);
            full.extend_from_slice(b"\x1b\\");
            let cursor = self.cursor();
            let screen = (usize::from(self.size.0), usize::from(self.size.1));
            let cell_px = self.extra.cell_px;
            let eff = self.extra.graphics.handle_sixel_dcs(&full, cursor, screen, cell_px);
            self.apply_graphic_cursor(eff.cursor_advance);
            return;
        }
        // Capability queries (`XTGETTCAP` `+q...`, `DECRQSS` `$q...`): forward via Effects
        if body.len() <= MAX_DCS_EFFECT {
            let mut full = Vec::with_capacity(body.len() + 4);
            full.extend_from_slice(b"\x1bP");
            full.extend_from_slice(body);
            full.extend_from_slice(b"\x1b\\");
            observe(pass, false);
            self.flush(pass);
            observe(&full, false);
        }
    }

    fn apply_graphic_cursor(&mut self, advance: Option<(usize, usize)>) {
        let Some((down, col)) = advance else {
            return;
        };
        let rows = usize::from(self.size.1).max(1);
        let cols = usize::from(self.size.0).max(1);
        let cur = self.cursor();
        let target_row = cur.0 + down;
        if target_row >= rows {
            let scroll = (target_row + 1 - rows).min(rows);
            let mut handler = Tracked::<true>::new(self.term.get_mut(), &mut self.extra, &self.events);
            handler.scroll_up(scroll);
        }
        let next_row = target_row.min(rows - 1);
        let next_col = col.min(cols - 1);
        self.term.get_mut().goto(next_row as i32, next_col);
    }

    fn flush_slice(&mut self, bytes: &[u8]) {
        if self.history > HOT_HISTORY_CAP && bytes.len() > FLUSH_CHUNK_MAX {
            for chunk in bytes.chunks(FLUSH_CHUNK_MAX) {
                self.flush_slice_unit(chunk);
            }
        } else {
            self.flush_slice_unit(bytes);
        }
    }

    fn flush_slice_unit(&mut self, bytes: &[u8]) {
        let was_offset = self.view_offset.get();
        let was_alt = self.term.get_mut().mode().contains(TermMode::ALT_SCREEN);
        let before_hist = if was_offset > 0 && !was_alt {
            self.term.get_mut().grid().history_size()
        } else {
            0
        };
        let probe_anchor = was_offset > 0 && !was_alt && before_hist > 0;
        if probe_anchor {
            self.term.get_mut().scroll_display(alacritty_terminal::grid::Scroll::Delta(1));
        }
        let has_ext = !self.extra.graphics.placements_empty()
            || !self.extra.sized_text.is_empty()
            || !self.extra.prompt_marks.visible.is_empty()
            || !self.extra.prompt_marks.history.is_empty()
            || self.extra.saved_primary_marks.is_some()
            || !self.extra.saved_primary_placements.is_empty()
            || self.extra.saved_primary_sized.is_some();
        if has_ext {
            let mut handler = Tracked::<true>::new(self.term.get_mut(), &mut self.extra, &self.events);
            self.parser.advance(&mut handler, bytes);
            if self.parser.sync_timeout().sync_timeout().is_some() {
                self.parser.stop_sync(&mut handler);
            }
        } else {
            let mut handler = Tracked::<false>::new(self.term.get_mut(), &mut self.extra, &self.events);
            self.parser.advance(&mut handler, bytes);
            if self.parser.sync_timeout().sync_timeout().is_some() {
                self.parser.stop_sync(&mut handler);
            }
        }
        let probe_delta = if probe_anchor {
            let term = self.term.get_mut();
            let d = term.grid().display_offset().saturating_sub(1);
            term.scroll_display(alacritty_terminal::grid::Scroll::Bottom);
            d
        } else {
            0
        };
        if std::mem::take(&mut self.extra.history_cleared) {
            self.kept.get_mut().clear(self.size.0);
            self.view_offset.set(0);
            self.view_window.get_mut().invalidate();
            self.hash_cache.get_mut().invalidate();
            return;
        }
        let now_alt = self.term.get_mut().mode().contains(TermMode::ALT_SCREEN);
        if now_alt {
            if was_offset > 0 {
                self.view_offset.set(0);
                self.view_window.get_mut().invalidate();
            }
            return;
        }
        if was_offset > 0 {
            let after_hist = self.term.get_mut().grid().history_size();
            let delta = if probe_anchor {
                probe_delta
            } else {
                after_hist.saturating_sub(before_hist)
            };
            if delta > 0 {
                self.view_offset.set(was_offset.saturating_add(delta));
                self.hash_cache.get_mut().invalidate();
            }
        }
        if self.history > HOT_HISTORY_CAP && self.term.get_mut().grid().history_size() >= SPILL_THRESHOLD {
            self.spill_history_inner(SPILL_KEEP, false);
        }
        if self.view_offset.get() > 0 {
            let hot = self.term.get_mut().grid().history_size();
            let max_off = (self.kept.get_mut().len() + hot).min(self.history);
            if self.view_offset.get() > max_off {
                self.view_offset.set(max_off);
            }
        }
    }

    /// Moves lines older than `keep` out of alacritty's hot grid into `self.kept`.
    /// When `truncate` is true (idle `trim`), also frees unused alacritty ring blocks.
    fn spill_history_inner(&mut self, keep: usize, truncate: bool) {
        if self.term.get_mut().mode().contains(TermMode::ALT_SCREEN) {
            return;
        }
        let hot = self.term.get_mut().grid().history_size();
        if hot > keep {
            // Ensure existing `kept` lines match current width before appending new ones.
            let needs_reflow = {
                let kept = self.kept.get_mut();
                !kept.is_empty() && kept.cols != self.size.0
            };
            if needs_reflow {
                self.ensure_kept_reflowed_with_hot(hot);
            }
            let term = self.term.get_mut();
            let cols = term.columns();
            let kept = self.kept.get_mut();
            kept.cols = self.size.0;
            let max_kept = self.history.saturating_sub(keep);
            if max_kept > 0 {
                let grid = term.grid();
                for back in (keep + 1..=hot).rev() {
                    let row = &grid[Line(-(back as i32))];
                    let wrapped = row_is_wrapped(row, cols);
                    kept.push_with(wrapped, |buf| {
                        render_row_for_history(buf, row, cols, wrapped);
                    });
                }
                if kept.len() > max_kept {
                    let excess = kept.len() - max_kept;
                    kept.drop_front(excess);
                }
            }
            kept.bump();
            term.grid_mut().update_history(keep);
        }
        let term = self.term.get_mut();
        if truncate {
            term.grid_mut().truncate();
        }
        let hot_cap = self.history.min(HOT_HISTORY_CAP);
        term.grid_mut().update_history(hot_cap);
        let recent = term.grid().history_size();
        let kept = self.kept.get_mut();
        if truncate {
            kept.spare = None;
        }
        let excess = (kept.len() + recent).saturating_sub(self.history);
        if excess > 0 {
            kept.drop_front(excess);
            kept.bump();
        }
    }

    fn flush(&mut self, pass: &mut Vec<u8>) {
        self.flush_slice(pass);
        pass.clear();
    }

    fn step(&mut self, byte: u8, pass: &mut Vec<u8>) {
        let mut probe = Probe::default();
        self.probe.advance(&mut probe, &[byte]);
        pass.push(byte);
        let cancel = matches!(byte, 0x18 | 0x1a);
        let was_after_esc = self.after_esc;
        if byte == 0x1b {
            self.after_esc = true;
            self.in_sequence = true;
            self.seq_is_csi = false;
            self.ground = false;
        } else if probe.ended || (probe.executed && (cancel || !self.in_sequence)) {
            self.after_esc = false;
            self.in_sequence = false;
            self.seq_is_csi = false;
            self.ground = true;
            self.probe_soft_reset |= probe.soft_reset;
            if let Some(sync) = probe.sync {
                self.synchronized = sync;
                self.extra.synchronized_active = sync;
            }
        } else {
            // C0/DEL executed in Escape state do not leave Escape state in VT500/VTE.
            if byte >= 0x20 && byte != 0x7f {
                self.after_esc = false;
                if was_after_esc {
                    self.seq_is_csi = byte == b'[';
                }
            }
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
    pub fn capture_events(&mut self) {
        *self.events.captured.lock().unwrap() = Some(Vec::new());
    }

    pub(crate) fn stop_capture(&mut self) {
        *self.events.captured.lock().unwrap() = None;
    }

    pub fn take_events(&self) -> Vec<Event> {
        self.events.captured.lock().unwrap().as_mut().map(std::mem::take).unwrap_or_default()
    }

    fn ensure_kept_reflowed(&self) {
        let hot = self.term.borrow().grid().history_size();
        self.ensure_kept_reflowed_with_hot(hot);
    }

    fn ensure_kept_reflowed_with_hot(&self, hot: usize) {
        let target_cols = self.size.0;
        {
            let mut kept = self.kept.borrow_mut();
            if kept.cols == target_cols {
                return;
            }
            if kept.is_empty() {
                kept.cols = target_cols;
                return;
            }
        }
        let old_store = {
            let mut kept = self.kept.borrow_mut();
            std::mem::replace(&mut *kept, ScrollbackStore::new(target_cols))
        };
        let grid_cols = usize::from(target_cols.max(2));
        let mut reflow = Term::new(
            Config {
                scrolling_history: HOT_HISTORY_CAP,
                ..Config::default()
            },
            &TermSize::new(grid_cols, 1),
            Events::default(),
        );
        let mut parser: Processor = Processor::new();
        let mut new_store = ScrollbackStore::new(target_cols);
        let drain_reflow = |reflow: &mut Term<Events>, out: &mut ScrollbackStore| {
            let h = reflow.grid().history_size();
            if h == 0 {
                return;
            }
            let cols = reflow.columns();
            for back in (1..=h).rev() {
                let row = &reflow.grid()[Line(-(back as i32))];
                let wrapped = row_is_wrapped(row, cols);
                out.push_with(wrapped, |buf| {
                    render_row_for_history(buf, row, cols, wrapped);
                });
            }
            reflow.grid_mut().clear_history();
        };
        let mut last_wrapped = false;
        old_store.for_each_from(0, |ansi, wrapped| {
            parser.advance(&mut reflow, ansi);
            last_wrapped = wrapped;
            if !wrapped {
                parser.advance(&mut reflow, b"\r\n");
            }
            if reflow.grid().history_size() >= SPILL_THRESHOLD {
                drain_reflow(&mut reflow, &mut new_store);
            }
        });
        if last_wrapped {
            parser.advance(&mut reflow, b"\r\n");
        }
        drain_reflow(&mut reflow, &mut new_store);
        let max_kept = self.history.saturating_sub(hot);
        if new_store.len() > max_kept {
            let excess = new_store.len() - max_kept;
            new_store.drop_front(excess);
        }
        {
            let mut kept = self.kept.borrow_mut();
            let next_gen = old_store.gen.wrapping_add(1).max(1);
            *kept = new_store;
            kept.gen = next_gen;
        }
        self.view_window.borrow_mut().invalidate();
        self.hash_cache.borrow_mut().invalidate();
        let max_off = self.scrollback_len_raw(hot);
        if self.view_offset.get() > max_off {
            self.view_offset.set(max_off);
        }
    }

    fn scrollback_len_raw(&self, hot: usize) -> usize {
        let kept_len = self.kept.borrow().len();
        (kept_len + hot).min(self.history)
    }

    fn effective_view_offset(&self, term: &Term<Events>) -> usize {
        if term.mode().contains(TermMode::ALT_SCREEN) {
            return 0;
        }
        let off = self.view_offset.get();
        if off == 0 {
            return 0;
        }
        let max_off = self.scrollback_len_raw(term.grid().history_size());
        if off > max_off {
            self.view_offset.set(max_off);
            max_off
        } else {
            off
        }
    }

    /// Materializes ONLY the visible rows that fall into `self.kept` (at most
    /// `screen_lines` rows) into `self.view_window`. O(1) no-op when live or
    /// when all visible rows reside in alacritty's hot ring.
    fn ensure_view_window(&self, term: &Term<Events>) {
        if term.mode().contains(TermMode::ALT_SCREEN) {
            return;
        }
        let hot = term.grid().history_size();
        let mut offset = self.effective_view_offset(term);
        if offset <= hot {
            return;
        }
        let needs_reflow = {
            let kept = self.kept.borrow();
            !kept.is_empty() && kept.cols != self.size.0
        };
        if needs_reflow {
            self.ensure_kept_reflowed_with_hot(hot);
            offset = self.effective_view_offset(term);
            if offset <= hot {
                return;
            }
        }
        let cols = term.columns();
        let rows = term.screen_lines();
        let kept = self.kept.borrow();
        let mut win = self.view_window.borrow_mut();
        if win.valid(offset, cols, rows, hot, kept.gen) {
            return;
        }
        let first_hot_row = (offset - hot).min(rows);
        win.kept_rows.clear();
        win.kept_rows.reserve(first_hot_row);
        let mut scratch = Term::new(
            Config {
                scrolling_history: 0,
                ..Config::default()
            },
            &TermSize::new(cols, 1),
            Events::default(),
        );
        let mut parser: Processor = Processor::new();
        parser.advance(&mut scratch, b"\x1b[?7l");
        let kept_len = kept.len();
        for r in 0..first_hot_row {
            let back_into_kept = offset - hot - r;
            parser.advance(&mut scratch, b"\x1b[H\x1b[0m\x1b[2K");
            if back_into_kept <= kept_len {
                let kept_idx = kept_len - back_into_kept;
                let (ansi, _) = kept.get(kept_idx);
                parser.advance(&mut scratch, ansi);
            }
            win.kept_rows.push(scratch.grid()[Line(0)].clone());
        }
        win.offset = offset;
        win.cols = cols;
        win.rows = rows;
        win.hot = hot;
        win.kept_gen = kept.gen;
        win.first_hot_row = first_hot_row;
    }

    pub fn scroll_display(&mut self, lines: i32) {
        if self.alt_screen() {
            self.view_offset.set(0);
            return;
        }
        if lines > 0 {
            let hot = self.term.get_mut().grid().history_size();
            let target = self.view_offset.get().saturating_add(lines as usize);
            if target > hot {
                self.ensure_kept_reflowed();
            }
            let max_off = self.scrollback_len_raw(hot);
            self.view_offset.set(target.min(max_off));
        } else if lines < 0 {
            let down = lines.unsigned_abs() as usize;
            self.view_offset.set(self.view_offset.get().saturating_sub(down));
        }
    }

    pub(crate) fn display_offset(&self) -> usize {
        let term = self.term.borrow();
        self.effective_view_offset(&term)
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

    pub fn side_state(&self) -> &SideState {
        &self.extra.side_state
    }

    pub fn prompt_marks(&self) -> &PromptMarks {
        &self.extra.prompt_marks
    }

    pub fn graphics(&self) -> &GraphicsStore {
        &self.extra.graphics
    }

    pub fn graphics_mut(&mut self) -> &mut GraphicsStore {
        &mut self.extra.graphics
    }

    pub fn sized_text(&self) -> &SizedTextSpans {
        &self.extra.sized_text
    }

    pub fn set_cell_px(&mut self, cell_px: (u16, u16)) {
        self.extra.cell_px = cell_px;
    }

    pub fn mode_enabled(&self, mode: u16) -> bool {
        self.extra.modes.contains(&mode)
    }

    pub fn has_pending_extensions(&self, emitted_marks: u64, emitted_sized: u64) -> bool {
        self.extra.graphics.has_pending()
            || self.extra.prompt_marks.latest_seq() > emitted_marks
            || self.extra.sized_text.spans.iter().any(|s| s.seq_id > emitted_sized)
    }

    /// Emits extension deltas (side-state diff, anchored prompt marks, anchored
    /// OSC 66 spans, and inline graphics). When `restore_graphics` is true (e.g.
    /// initial frame or after `ED`), queued image transmits/placements are
    /// replaced by a single `emit_restore` while preserving one-shot effects
    /// (`a=q`, `a=d`, non-inline downloads).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn emit_incremental_extensions(
        &mut self,
        prev_side: &SideState,
        emitted_marks: &mut u64,
        emitted_sized: &mut u64,
        full_marks: bool,
        full_sized: bool,
        restore_graphics: bool,
        out: &mut Vec<u8>,
    ) {
        self.extra.side_state.emit_diff(prev_side, out);
        self.extra.prompt_marks.emit_anchored(
            self.display_offset(),
            usize::from(self.size.1),
            emitted_marks,
            full_marks,
            out,
        );
        self.extra.sized_text.emit_anchored(emitted_sized, full_sized, out);
        if restore_graphics {
            self.extra.graphics.drain_pending_effects_only(out);
            self.extra.graphics.emit_restore(out);
        } else {
            self.extra.graphics.drain_pending(out);
        }
    }

    /// Returns a sequence that temporarily resets Origin Mode and DECSTBM so
    /// absolute `CUP` moves in anchored extensions land on exact screen rows,
    /// paired with a suffix that restores them if active.
    pub(crate) fn anchored_origin_wrap(&self) -> (Vec<u8>, Vec<u8>) {
        let rows = usize::from(self.size.1);
        let (top, bottom) = self.extra.region;
        let has_region = top != 0 || bottom != rows;
        let has_origin = self.origin_mode();
        if !has_region && !has_origin {
            return (Vec::new(), Vec::new());
        }
        let prefix = b"\x1b[?6l\x1b[r".to_vec();
        let mut suffix = String::new();
        if has_region {
            let _ = write!(suffix, "\x1b[{};{}r", top + 1, bottom);
        }
        if has_origin {
            suffix.push_str("\x1b[?6h");
        }
        (prefix, suffix.into_bytes())
    }

    pub fn save_ext_state(&self, w: &mut Writer) {
        self.extra.side_state.save(w);
        self.extra.prompt_marks.save(w);
        self.extra.graphics.save(w, &self.extra.saved_primary_placements);
        self.extra.sized_text.save(w);
        w.u8(u8::from(self.extra.saved_primary_marks.is_some()));
        if let Some(marks) = &self.extra.saved_primary_marks {
            marks.save(w);
        }
        w.u8(u8::from(self.extra.saved_primary_sized.is_some()));
        if let Some(sized) = &self.extra.saved_primary_sized {
            sized.save(w);
        }
        GraphicsStore::save_placements(&self.extra.saved_primary_placements, w);
        let kept = self.kept.borrow();
        let hot = self.term.borrow().grid().history_size();
        let over = (kept.len() + hot).saturating_sub(self.history);
        let count = kept.len().saturating_sub(over);
        w.u32(self.history as u32);
        w.u16(kept.cols);
        w.u32(count as u32);
        kept.for_each_from(over, |ansi, wrapped| {
            w.u8(u8::from(wrapped));
            w.bytes(ansi);
        });
    }

    pub fn load_ext_state(&mut self, r: &mut Reader<'_>) -> Option<()> {
        self.extra.side_state = SideState::load(r)?;
        self.extra.prompt_marks = PromptMarks::load(r)?;
        self.extra.graphics = GraphicsStore::load(r)?;
        self.extra.sized_text = SizedTextSpans::load(r)?;
        self.extra.saved_primary_marks = match r.u8()? {
            0 => None,
            1 => Some(PromptMarks::load(r)?),
            _ => return None,
        };
        self.extra.saved_primary_sized = match r.u8()? {
            0 => None,
            1 => Some(SizedTextSpans::load(r)?),
            _ => return None,
        };
        self.extra.saved_primary_placements = GraphicsStore::load_placements(r)?;
        let history = r.u32()? as usize;
        if history > MAX_SCROLLBACK_LIMIT {
            return None;
        }
        let kept_cols = r.u16()?.max(1);
        let kept_len = r.u32()? as usize;
        if kept_len > MAX_SCROLLBACK_LIMIT {
            return None;
        }
        let mut store = ScrollbackStore::new(kept_cols);
        for _ in 0..kept_len {
            let wrapped = match r.u8()? {
                0 => false,
                1 => true,
                _ => return None,
            };
            let raw = r.bytes()?;
            if raw.len() > MAX_SEQUENCE {
                return None;
            }
            std::str::from_utf8(raw).ok()?;
            store.push_with(wrapped, |buf| buf.extend_from_slice(raw));
        }
        self.history = history;
        let hot_cap = history.min(HOT_HISTORY_CAP);
        {
            let flags = KeyboardModes::from_bits_truncate(self.kitty_flags());
            let term = self.term.get_mut();
            if term.mode().contains(TermMode::ALT_SCREEN) {
                let alt_grid = term.grid().clone();
                term.swap_alt();
                term.grid_mut().update_history(hot_cap);
                term.swap_alt();
                *term.grid_mut() = alt_grid;
                term.set_keyboard_mode(flags, KeyboardModesApplyBehavior::Replace);
            } else {
                term.grid_mut().update_history(hot_cap);
            }
        }
        {
            let kept = self.kept.get_mut();
            let next_gen = kept.gen.wrapping_add(1).max(1);
            *kept = store;
            kept.gen = next_gen;
        }
        if self.history > HOT_HISTORY_CAP
            && !self.term.get_mut().mode().contains(TermMode::ALT_SCREEN)
            && self.term.get_mut().grid().history_size() >= SPILL_THRESHOLD
        {
            self.spill_history_inner(SPILL_KEEP, false);
        }
        self.view_window.get_mut().invalidate();
        self.hash_cache.get_mut().invalidate();
        Some(())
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
    /// Virtual `view_offset` anchors a scrolled view across both alacritty's
    /// hot ring and compacted `kept` history.
    pub(crate) fn display_rows(&self) -> Vec<Vec<u8>> {
        let term = self.term.borrow();
        self.ensure_view_window(&term);
        let grid = term.grid();
        let hot = grid.history_size();
        let offset = self.effective_view_offset(&term);
        let off = offset as i32;
        let win = self.view_window.borrow();
        (0..grid.screen_lines()).map(|row| {
            let line = if offset > hot && row < win.first_hot_row {
                &win.kept_rows[row]
            } else {
                &grid[Line(row as i32 - off)]
            };
            let mut bytes = String::new();
            render_row(&mut bytes, line, term.columns());
            bytes.into_bytes()
        }).collect()
    }

    /// Synchronizes the per-row hash cache against alacritty's line damage,
    /// rehashing only damaged rows when geometry, scroll offset and screen
    /// mode are unchanged.
    fn sync_row_hashes(&self, term: &mut Term<Events>) {
        self.ensure_view_window(term);
        let cols = term.columns();
        let rows = term.screen_lines();
        let hot = term.grid().history_size();
        let offset = self.effective_view_offset(term);
        let kept_gen = if offset > hot { self.kept.borrow().gen } else { 0 };
        let alt_screen = term.mode().contains(TermMode::ALT_SCREEN);
        let mut cache = self.hash_cache.borrow_mut();
        let geometry_changed = cache.cols != cols
            || cache.rows != rows
            || cache.offset != offset
            || cache.kept_gen != kept_gen
            || cache.alt_screen != alt_screen
            || cache.hashes.len() != rows
            || cache.gens.len() != rows;
        let off = offset as i32;
        if geometry_changed {
            cache.next_gen = cache.next_gen.wrapping_add(1).max(1);
            let gen = cache.next_gen;
            cache.cols = cols;
            cache.rows = rows;
            cache.offset = offset;
            cache.kept_gen = kept_gen;
            cache.alt_screen = alt_screen;
            cache.hashes.resize(rows, 0);
            cache.gens.resize(rows, gen);
            {
                let grid = term.grid();
                let win = self.view_window.borrow();
                for r in 0..rows {
                    let row = if offset > hot && r < win.first_hot_row {
                        &win.kept_rows[r]
                    } else {
                        &grid[Line(r as i32 - off)]
                    };
                    cache.hashes[r] = hash_row(row, cols);
                    cache.gens[r] = gen;
                }
            }
            term.reset_damage();
            return;
        }
        let mut full = false;
        cache.dirty.clear();
        match term.damage() {
            TermDamage::Full => full = true,
            TermDamage::Partial(iter) => {
                for bounds in iter {
                    if bounds.line < rows {
                        cache.dirty.push(bounds.line);
                    }
                }
            }
        }
        if full {
            cache.next_gen = cache.next_gen.wrapping_add(1).max(1);
            let gen = cache.next_gen;
            let grid = term.grid();
            let win = self.view_window.borrow();
            for r in 0..rows {
                let row = if offset > hot && r < win.first_hot_row {
                    &win.kept_rows[r]
                } else {
                    &grid[Line(r as i32 - off)]
                };
                cache.hashes[r] = hash_row(row, cols);
                cache.gens[r] = gen;
            }
        } else if !cache.dirty.is_empty() {
            cache.next_gen = cache.next_gen.wrapping_add(1).max(1);
            let gen = cache.next_gen;
            let grid = term.grid();
            let win = self.view_window.borrow();
            for idx in 0..cache.dirty.len() {
                let r = cache.dirty[idx];
                let row = if offset > hot && r < win.first_hot_row {
                    &win.kept_rows[r]
                } else {
                    &grid[Line(r as i32 - off)]
                };
                cache.hashes[r] = hash_row(row, cols);
                cache.gens[r] = gen;
            }
        }
        term.reset_damage();
    }

    pub(crate) fn snapshot_rows_from(&self, previous: &[RowSnapshot]) -> Vec<RowSnapshot> {
        let mut term = self.term.borrow_mut();
        self.sync_row_hashes(&mut term);
        let cache = self.hash_cache.borrow();
        let grid = term.grid();
        let cols = term.columns();
        let hot = grid.history_size();
        let offset = self.effective_view_offset(&term);
        let off = offset as i32;
        let win = self.view_window.borrow();
        (0..grid.screen_lines())
            .map(|row| {
                let hash = cache.hashes[row];
                let origin = Some((self.id, row, cache.gens[row]));
                if let Some(prev) = previous.get(row) {
                    if prev.cols == cols && prev.origin == origin {
                        return prev.clone();
                    }
                    let line = if offset > hot && row < win.first_hot_row {
                        &win.kept_rows[row]
                    } else {
                        &grid[Line(row as i32 - off)]
                    };
                    if prev.cols == cols && prev.hash == hash && same_row_cells(line, &prev.line, cols) {
                        return RowSnapshot { line: Arc::clone(&prev.line), cols, hash, origin };
                    }
                    return RowSnapshot { line: Arc::new(line.clone()), cols, hash, origin };
                }
                let line = if offset > hot && row < win.first_hot_row {
                    &win.kept_rows[row]
                } else {
                    &grid[Line(row as i32 - off)]
                };
                RowSnapshot { line: Arc::new(line.clone()), cols, hash, origin }
            })
            .collect()
    }

    /// Snapshot of the live screen (`Line(0..rows)`, ignoring any history
    /// `display_offset()`). Reuses `hash_cache` and `origin` in O(1) when
    /// `display_offset() == 0`.
    fn snapshot_live_rows_from(&self, previous: &[RowSnapshot]) -> Vec<RowSnapshot> {
        if self.display_offset() == 0 {
            return self.snapshot_rows_from(previous);
        }
        let term = self.term.borrow();
        let grid = term.grid();
        let cols = term.columns();
        (0..grid.screen_lines())
            .map(|row| {
                let line = &grid[Line(row as i32)];
                let hash = hash_row(line, cols);
                if let Some(prev) = previous.get(row) {
                    if prev.cols == cols && prev.hash == hash && same_row_cells(line, &prev.line, cols) {
                        return RowSnapshot {
                            line: Arc::clone(&prev.line),
                            cols,
                            hash,
                            origin: None,
                        };
                    }
                }
                RowSnapshot {
                    line: Arc::new(line.clone()),
                    cols,
                    hash,
                    origin: None,
                }
            })
            .collect()
    }

    /// Diagnostic background only: leave the application grid unchanged.
    pub(crate) fn render_inspected_row(&self, row: usize, background: (u8, u8, u8)) -> Vec<u8> {
        self.render_inspected_partial_row(row, background, background, &[])
    }

    pub(crate) fn render_inspected_partial_row(
        &self,
        row: usize,
        base_bg: (u8, u8, u8),
        patch_bg: (u8, u8, u8),
        touched: &[std::ops::Range<usize>],
    ) -> Vec<u8> {
        let term = self.term.borrow();
        self.ensure_view_window(&term);
        let grid = term.grid();
        let hot = grid.history_size();
        let offset = self.effective_view_offset(&term);
        let win = self.view_window.borrow();
        let mut line = if offset > hot && row < win.first_hot_row {
            win.kept_rows[row].clone()
        } else {
            grid[Line(row as i32 - offset as i32)].clone()
        };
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
    pub fn render_view(&self) -> Vec<u8> {
        let mut out = String::from("\x18\x1b[?2026h\x1b]8;;\x1b\\\x1b[0m\x1b(B\x0f\x1b[r\x1b[?6l\x1b[?7l\x1b[4l\x1b[?1049l\x1b[H\x1b[2J");
        for (row, bytes) in self.display_rows().iter().enumerate() {
            let _ = write!(out, "\x1b[{};1H", row + 1);
            out.push_str(&String::from_utf8_lossy(bytes));
        }
        self.render_modes(&mut out);
        let mut ext_bytes = Vec::new();
        self.extra.side_state.emit_restore(&mut ext_bytes);
        let mut dummy_marks = 0u64;
        self.extra.prompt_marks.emit_anchored(
            self.display_offset(),
            usize::from(self.size.1),
            &mut dummy_marks,
            true,
            &mut ext_bytes,
        );
        out.push_str(&String::from_utf8_lossy(&ext_bytes));
        out.push_str("\x1b[r\x1b[?6l\x1b[?7l\x1b[4l\x1b[?25l\x1b]2;\x07\x1b[?2026l");
        out.into_bytes()
    }

    pub(crate) fn display_modes_key(&self, pixel_mouse: bool, server_scroll: bool) -> DisplayModesKey {
        let mode = self.mode();
        let tracking = if mode.contains(TermMode::MOUSE_MOTION) {
            1003
        } else if mode.contains(TermMode::MOUSE_DRAG) {
            1002
        } else if server_scroll || self.mouse_mode() {
            1000
        } else {
            0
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
            pixel_mouse: tracking != 0 && pixel_mouse,
            grapheme_2027: self.extra.modes.contains(&2027),
            color_scheme_2031: self.extra.modes.contains(&2031),
            inband_resize_2048: false,
        }
    }

    /// Input modes for a physical terminal owned by the client. Drawing is
    /// absolute and never inherits the program's origin/insert/wrap modes.
    /// Mode `2048` is intentionally handled by `Viewport` directly (using
    /// `CSI 16t` cell pixel dimensions) rather than enabled on the physical
    /// terminal, preventing duplicate `CSI 48 t` reports.
    pub(crate) fn display_modes(&self, pixel_mouse: bool, server_scroll: bool) -> Vec<u8> {
        let mut out = String::new();
        let mode = self.mode();
        for (flag, number) in [
            (TermMode::APP_CURSOR, 1),
            (TermMode::FOCUS_IN_OUT, 1004),
            (TermMode::BRACKETED_PASTE, 2004),
        ] {
            let _ = write!(out, "\x1b[?{number}{}", if mode.contains(flag) { 'h' } else { 'l' });
        }
        for number in [2027u16, 2031] {
            let _ = write!(
                out,
                "\x1b[?{number}{}",
                if self.extra.modes.contains(&number) { 'h' } else { 'l' }
            );
        }
        out.push_str(if mode.contains(TermMode::APP_KEYPAD) { "\x1b=" } else { "\x1b>" });
        let _ = write!(out, "\x1b[={}u\x1b[>4;{}m\x1b[{} q", self.kitty_flags(), self.extra.modify_other_keys.unwrap_or(0), self.extra.cursor_style);
        // SGR coordinates match the full application screen. Tracking lets
        // the client catch wheel events in server-scroll mode; in passthrough
        // (`--tmux --inspect`) mouse stays off unless tmux itself requested it.
        out.push_str("\x1b[?1000l\x1b[?1002l\x1b[?1003l");
        let tracking = if mode.contains(TermMode::MOUSE_MOTION) {
            1003
        } else if mode.contains(TermMode::MOUSE_DRAG) {
            1002
        } else if server_scroll || self.mouse_mode() {
            1000
        } else {
            0
        };
        // Ghostty resets to X10 when ANY encoding is disabled. Reset the
        // alternatives first, then enable the chosen encoding last.
        out.push_str("\x1b[?1005l\x1b[?1006l\x1b[?1015l\x1b[?1016l\x1b[?1007l");
        if tracking != 0 {
            let _ = write!(out, "\x1b[?{tracking}h\x1b[?{}h", if pixel_mouse { 1016 } else { 1006 });
        }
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
    /// the rows alacritty allocated ahead. False when it cannot (the alternate
    /// screen is in use or the user is scrolled back).
    pub fn trim(&mut self) -> bool {
        self.pass = Vec::new();
        self.hash_cache.get_mut().invalidate();
        if self.term.get_mut().mode().contains(TermMode::ALT_SCREEN) || self.view_offset.get() > 0 {
            return false;
        }
        self.spill_history_inner(RECENT_HISTORY, true);
        true
    }

    /// Lines of `kept` past the history limit (alacritty's grew since).
    fn kept_over(&self) -> usize {
        (self.kept.borrow().len() + self.term.borrow().grid().history_size()).saturating_sub(self.history)
    }

    pub fn scrollback_len(&self) -> usize {
        self.ensure_kept_reflowed();
        self.scrollback_len_raw(self.term.borrow().grid().history_size())
    }

    /// Text of a history line, oldest first.
    pub fn scrollback_line(&self, index: usize) -> String {
        self.ensure_kept_reflowed();
        let over = self.kept_over();
        let kept_len = self.kept.borrow().len() - over;
        if index < kept_len {
            let kept = self.kept.borrow();
            let (ansi, _) = kept.get(over + index);
            return drawn_text(&String::from_utf8_lossy(ansi));
        }
        let index = index - kept_len;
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
    /// screen if in use, anchored extensions, the scroll region, the modes
    /// and the cursor.
    pub fn render(&self, scrollback: usize) -> Vec<u8> {
        self.render_inner(scrollback, true, true)
    }

    /// Like [`render`], but omits extension restore payloads and compacted `kept`
    /// history for `RSHUP6` live handoff where `save_ext_state` serializes both
    /// directly without re-parsing tens of thousands of lines on import.
    pub(crate) fn render_for_handoff(&self) -> Vec<u8> {
        self.render_inner(HOT_HISTORY_CAP, false, false)
    }

    fn render_inner(&self, scrollback: usize, include_ext: bool, include_kept: bool) -> Vec<u8> {
        let mut out = String::new();
        out.push_str("\x18\x1b[?2026h\x1b]8;;\x1b\\\x1b[0m\x1b(B\x0f\x1b[r\x1b[?6l\x1b[?7h\x1b[4l\x1b[?1049l\x1b[H\x1b[2J");
        if !include_kept {
            // alacritty pushes one blank row into scrollback on `ED 2` (`\x1b[2J`);
            // clear it during internal handoff so `dst.hot` matches `src.hot` exactly
            // with no blank gap between `kept` and `hot`.
            out.push_str("\x1b[3J");
        }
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
            let hot = term.grid().history_size();
            let history = scrollback.min(hot);
            let kept_count = if include_kept && scrollback > history {
                self.ensure_kept_reflowed_with_hot(hot);
                let kept_store = self.kept.borrow();
                let usable = (kept_store.len() + hot).min(self.history) - hot.min(self.history);
                let take = scrollback.saturating_sub(history).min(usable);
                let skip = kept_store.len() - take;
                kept_store.for_each_from(skip, |ansi, _| {
                    out.push_str(&String::from_utf8_lossy(ansi));
                    out.push_str("\r\n");
                });
                take
            } else {
                0
            };
            if history + kept_count > 0 {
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
        let mut out_bytes = out.into_bytes();
        // Emit anchored extensions BEFORE restoring scroll region & Origin Mode (`?6h`)
        // so absolute `CUP` coordinates always land on exact screen rows.
        if include_ext {
            self.extra.side_state.emit_restore(&mut out_bytes);
            let mut dummy_marks = 0u64;
            self.extra
                .prompt_marks
                .emit_anchored(0, rows, &mut dummy_marks, true, &mut out_bytes);
            let mut dummy_sized = 0u64;
            self.extra
                .sized_text
                .emit_anchored(&mut dummy_sized, true, &mut out_bytes);
            self.extra.graphics.emit_restore(&mut out_bytes);
        }
        let mut tail = String::new();
        let (top, bottom) = self.extra.region;
        if top != 0 || bottom != rows {
            let _ = write!(tail, "\x1b[{};{}r", top + 1, bottom);
        }
        self.render_modes(&mut tail);
        out_bytes.extend_from_slice(tail.as_bytes());
        out_bytes.extend_from_slice(&self.cursor_sequence());
        out_bytes.extend_from_slice(b"\x1b[?2026l");
        out_bytes
    }

    fn render_modes(&self, out: &mut String) {
        out.push_str(&self.modes_text());
        let title: String = self.title().chars().take(1024).collect();
        let _ = write!(out, "\x1b]2;{title}\x07");
    }

    /// The modes as `render` sets them, without the title.
    fn modes_text(&self) -> String {
        let mut out = String::new();
        push_modes_text(
            &mut out,
            self.mode(),
            &self.extra.modes,
            self.extra.alternate_scroll,
            self.kitty_flags(),
            self.extra.modify_other_keys,
            self.extra.cursor_style,
            false,
        );
        out
    }

    fn mode_changes_from(
        &self,
        was: TermMode,
        prev_extra_modes: &[u16],
        prev_alt_scroll: bool,
        prev_kitty_flags: u8,
        prev_modify_other_keys: Option<u8>,
        prev_cursor_style: u8,
    ) -> Option<String> {
        if self.kitty_flags() != prev_kitty_flags || self.extra.modify_other_keys != prev_modify_other_keys {
            return None;
        }
        let now = self.mode();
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
        for number in prev_extra_modes {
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
            if !prev_extra_modes.contains(number) {
                private(true, false, *number);
            }
        }
        private(self.extra.alternate_scroll, prev_alt_scroll, 1007);
        if now.contains(TermMode::LINE_FEED_NEW_LINE) != was.contains(TermMode::LINE_FEED_NEW_LINE) {
            out.push_str(if now.contains(TermMode::LINE_FEED_NEW_LINE) { "\x1b[20h" } else { "\x1b[20l" });
        }
        if now.contains(TermMode::APP_KEYPAD) != was.contains(TermMode::APP_KEYPAD) {
            out.push_str(if now.contains(TermMode::APP_KEYPAD) { "\x1b=" } else { "\x1b>" });
        }
        if self.extra.cursor_style != prev_cursor_style {
            let _ = write!(out, "\x1b[{} q", self.extra.cursor_style);
        }
        Some(out)
    }

    /// What sets the modes of `prev` to these, other than origin and insert
    /// mode; None for a change only a repaint makes (the kitty keyboard
    /// stack, modifyOtherKeys).
    fn mode_changes(&self, prev: &Terminal) -> Option<String> {
        self.mode_changes_from(
            prev.mode(),
            &prev.extra.modes,
            prev.extra.alternate_scroll,
            prev.kitty_flags(),
            prev.extra.modify_other_keys,
            prev.extra.cursor_style,
        )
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

    /// The state a managed viewer needs. A hidden caret still anchors local
    /// IME composition. Pen and region changes can wait for a later update.
    #[cfg(any(debug_assertions, test))]
    pub(crate) fn same_view(&self, other: &Terminal) -> bool {
        self.size() == other.size()
            && self.alt_screen() == other.alt_screen()
            && self.cursor() == other.cursor()
            && self.modes_text() == other.modes_text()
            && self.title().chars().take(1024).eq(other.title().chars().take(1024))
            && self.same_rows(other)
    }

    /// Whether `other` matches what `self` currently displays, including when
    /// `self` is scrolled back into history (`display_offset() > 0`).
    #[cfg(any(debug_assertions, test))]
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
        self.ensure_view_window(&now);
        let offset = self.effective_view_offset(&now);
        let cols = usize::from(self.size.0.max(2));
        let hot = now.grid().history_size();
        let off = offset as i32;
        let win = self.view_window.borrow();
        let rows_match = (0..now.screen_lines()).all(|row| {
            let now_row = if offset > hot && row < win.first_hot_row {
                &win.kept_rows[row]
            } else {
                &now.grid()[Line(row as i32 - off)]
            };
            same_row_cells(now_row, &was.grid()[Line(row as i32)], cols)
        });
        drop((win, now, was));
        rows_match && self.view_modes_match(other)
    }

    #[cfg(any(debug_assertions, test))]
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
    #[cfg(test)]
    pub(crate) fn diff_view_from(&self, prev: &Terminal) -> Option<Vec<u8>> {
        let mut scratch = DiffScratch::default();
        self.diff_view_from_parts(prev, &mut scratch)
    }

    #[cfg(test)]
    fn diff_view_from_parts(&self, prev: &Terminal, scratch: &mut DiffScratch) -> Option<Vec<u8>> {
        let offset = self.display_offset();
        if offset == 0 {
            return self.diff_from_with(prev, scratch);
        }
        if self.size() != prev.size() || prev.alt_screen() {
            return None;
        }
        let modes = self.mode_changes(prev)?;
        let (cols, rows, best_body, _scroll_used) = if std::ptr::eq(self, prev) {
            let term = self.term.borrow();
            (term.columns(), term.screen_lines(), String::new(), false)
        } else {
            let mut now_term = self.term.borrow_mut();
            let mut was_term = prev.term.borrow_mut();
            self.sync_row_hashes(&mut now_term);
            let hc_cache = self.hash_cache.borrow();
            let (cols, rows) = (now_term.columns(), now_term.screen_lines());
            let hot = now_term.grid().history_size();
            let offset = self.effective_view_offset(&now_term);
            let off = offset as i32;
            let ho_owned: Option<Vec<u64>> = if prev.effective_view_offset(&was_term) == 0 {
                prev.sync_row_hashes(&mut was_term);
                None
            } else {
                Some((0..rows).map(|r| hash_row(&was_term.grid()[Line(r as i32)], cols)).collect())
            };
            let ho_cache = prev.hash_cache.borrow();
            let ho: &[u64] = ho_owned.as_deref().unwrap_or(&ho_cache.hashes);
            let win = self.view_window.borrow();
            let (body, scroll_used) = diff_body_rows(
                rows,
                cols,
                &hc_cache.hashes,
                ho,
                |r| {
                    if offset > hot && r < win.first_hot_row {
                        &win.kept_rows[r]
                    } else {
                        &now_term.grid()[Line(r as i32 - off)]
                    }
                },
                |r| &was_term.grid()[Line(r as i32)],
                scratch,
            );
            (cols, rows, body, scroll_used)
        };
        let _ = (cols, rows);
        let mut out = String::from("\x18\x1b[?2026h\x1b[0m\x1b(B\x0f\x1b[?6l\x1b[4l\x1b[?7l");
        if !prev.at_ground() {
            out.push_str("\x1b]8;;\x1b\\");
        }
        out.push_str(&best_body);
        out.push_str(&modes);
        if !prev.at_ground() || !prev.title().is_empty() {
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
    /// non-overlapping scrolled blocks (including partial-match scrollbars /
    /// gutters) where that saves wire bytes, changed cell runs or whole-row/EL
    /// /ICH/DCH/ECH updates per modified row, optional ED clear, then region,
    /// title and cursor. None when only a repaint will do (a size, alternate
    /// screen or mode-stack change).
    pub fn diff_from(&self, prev: &Terminal) -> Option<Vec<u8>> {
        let mut scratch = DiffScratch::default();
        self.diff_from_with(prev, &mut scratch)
    }

    fn diff_from_with(&self, prev: &Terminal, scratch: &mut DiffScratch) -> Option<Vec<u8>> {
        if self.size() != prev.size() || self.alt_screen() != prev.alt_screen() {
            return None;
        }
        let modes = self.mode_changes(prev)?;
        let (rows, best_body, scroll_used) = if std::ptr::eq(self, prev) {
            (self.term.borrow().screen_lines(), String::new(), false)
        } else {
            let mut now_term = self.term.borrow_mut();
            let mut was_term = prev.term.borrow_mut();
            let (cols, rows) = (now_term.columns(), now_term.screen_lines());
            let hc_owned: Option<Vec<u64>> = if self.effective_view_offset(&now_term) == 0 {
                self.sync_row_hashes(&mut now_term);
                None
            } else {
                Some((0..rows).map(|r| hash_row(&now_term.grid()[Line(r as i32)], cols)).collect())
            };
            let ho_owned: Option<Vec<u64>> = if prev.effective_view_offset(&was_term) == 0 {
                prev.sync_row_hashes(&mut was_term);
                None
            } else {
                Some((0..rows).map(|r| hash_row(&was_term.grid()[Line(r as i32)], cols)).collect())
            };
            let hc_cache = self.hash_cache.borrow();
            let ho_cache = prev.hash_cache.borrow();
            let hc: &[u64] = hc_owned.as_deref().unwrap_or(&hc_cache.hashes);
            let ho: &[u64] = ho_owned.as_deref().unwrap_or(&ho_cache.hashes);
            let (body, scroll_used) = diff_body_rows(
                rows,
                cols,
                hc,
                ho,
                |r| &now_term.grid()[Line(r as i32)],
                |r| &was_term.grid()[Line(r as i32)],
                scratch,
            );
            (rows, body, scroll_used)
        };
        let prev_region = prev.extra.region;
        let prev_ground = prev.at_ground();
        let prev_title = prev.title();
        Some(self.wrap_live_diff(
            &best_body,
            scroll_used,
            rows,
            &modes,
            PrevLiveMeta {
                region: prev_region,
                at_ground: prev_ground,
                title: &prev_title,
            },
        ))
    }

    /// Diffs the live screen (`display_offset() == 0`) against a lightweight
    /// `ScreenSnapshot` without maintaining or re-parsing a shadow `Terminal`.
    pub(crate) fn diff_from_snapshot(&self, prev: &ScreenSnapshot, scratch: &mut DiffScratch) -> Option<Vec<u8>> {
        if self.size() != prev.size || self.alt_screen() != prev.alt_screen {
            return None;
        }
        let modes = self.mode_changes_from(
            prev.mode,
            &prev.extra_modes,
            prev.alternate_scroll,
            prev.kitty_flags,
            prev.modify_other_keys,
            prev.cursor_style,
        )?;
        let (rows, best_body, scroll_used) = {
            let mut now_term = self.term.borrow_mut();
            let (cols, rows) = (now_term.columns(), now_term.screen_lines());
            if prev.rows.len() != rows || prev.cols != cols {
                return None;
            }
            let hc_owned: Option<Vec<u64>> = if self.effective_view_offset(&now_term) == 0 {
                self.sync_row_hashes(&mut now_term);
                None
            } else {
                Some((0..rows).map(|r| hash_row(&now_term.grid()[Line(r as i32)], cols)).collect())
            };
            let hc_cache = self.hash_cache.borrow();
            let hc: &[u64] = hc_owned.as_deref().unwrap_or(&hc_cache.hashes);
            let ho: Vec<u64> = prev.rows.iter().map(|r| r.hash).collect();
            let (body, scroll_used) = diff_body_rows(
                rows,
                cols,
                hc,
                &ho,
                |r| &now_term.grid()[Line(r as i32)],
                |r| &prev.rows[r].line,
                scratch,
            );
            (rows, body, scroll_used)
        };
        Some(self.wrap_live_diff(
            &best_body,
            scroll_used,
            rows,
            &modes,
            PrevLiveMeta {
                region: prev.region,
                at_ground: prev.at_ground,
                title: &prev.title,
            },
        ))
    }

    /// Diffs the currently displayed view (live or scrolled back into history)
    /// against a lightweight `ScreenSnapshot`.
    pub(crate) fn diff_view_from_snapshot(&self, prev: &ScreenSnapshot, scratch: &mut DiffScratch) -> Option<Vec<u8>> {
        let offset = self.display_offset();
        if offset == 0 {
            return self.diff_from_snapshot(prev, scratch);
        }
        if self.size() != prev.size || prev.alt_screen {
            return None;
        }
        let modes = self.mode_changes_from(
            prev.mode,
            &prev.extra_modes,
            prev.alternate_scroll,
            prev.kitty_flags,
            prev.modify_other_keys,
            prev.cursor_style,
        )?;
        let best_body = {
            let mut now_term = self.term.borrow_mut();
            self.sync_row_hashes(&mut now_term);
            let hc_cache = self.hash_cache.borrow();
            let (cols, rows) = (now_term.columns(), now_term.screen_lines());
            if prev.rows.len() != rows || prev.cols != cols {
                return None;
            }
            let hot = now_term.grid().history_size();
            let offset = self.effective_view_offset(&now_term);
            let off = offset as i32;
            let ho: Vec<u64> = prev.rows.iter().map(|r| r.hash).collect();
            let win = self.view_window.borrow();
            let (body, _scroll_used) = diff_body_rows(
                rows,
                cols,
                &hc_cache.hashes,
                &ho,
                |r| {
                    if offset > hot && r < win.first_hot_row {
                        &win.kept_rows[r]
                    } else {
                        &now_term.grid()[Line(r as i32 - off)]
                    }
                },
                |r| &prev.rows[r].line,
                scratch,
            );
            body
        };
        let mut out = String::from("\x18\x1b[?2026h\x1b[0m\x1b(B\x0f\x1b[?6l\x1b[4l\x1b[?7l");
        if !prev.at_ground {
            // VTE dispatches an unfinished OSC even on CAN (0x18), which may open
            // a partial OSC 8 hyperlink or mutate the title before diff bytes run.
            out.push_str("\x1b]8;;\x1b\\");
        }
        out.push_str(&best_body);
        out.push_str(&modes);
        if !prev.at_ground || !prev.title.is_empty() {
            out.push_str("\x1b]2;\x07");
        }
        out.push_str("\x1b[r\x1b[?6l\x1b[?7l\x1b[4l\x1b[?25l\x1b[?2026l");
        Some(out.into_bytes())
    }

    fn wrap_live_diff(
        &self,
        best_body: &str,
        scroll_used: bool,
        rows: usize,
        modes: &str,
        prev: PrevLiveMeta<'_>,
    ) -> Vec<u8> {
        // Autowrap off too while drawing: a terminal that draws a run of
        // non-ASCII cells wider than here (`WIDE_RUN`) must not wrap or
        // scroll with it at the right edge.
        let mut out = String::from("\x18\x1b[?2026h\x1b[0m\x1b(B\x0f\x1b[?6l\x1b[4l\x1b[?7l");
        if !prev.at_ground {
            // VTE dispatches an unfinished OSC even on CAN (0x18), which may open
            // a partial OSC 8 hyperlink or mutate the title before diff bytes run.
            out.push_str("\x1b]8;;\x1b\\");
        }
        out.push_str(best_body);
        let (top, bottom) = self.extra.region;
        if top != 0 || bottom != rows {
            let _ = write!(out, "\x1b[{};{}r", top + 1, bottom);
        } else if !scroll_used && (prev.region != (0, rows) || !prev.at_ground) {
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
        out.push_str(modes);
        let title: String = self.title().chars().take(1024).collect();
        if !prev.at_ground || !title.chars().eq(prev.title.chars().take(1024)) {
            let _ = write!(out, "\x1b]2;{title}\x07");
        }
        out.push_str(&String::from_utf8_lossy(&self.cursor_sequence()));
        out.push_str("\x1b[?2026l");
        out.into_bytes()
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
                sync_hyperlink(&mut out, &mut link, cell);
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
            let cols = usize::from(self.size().0).min(term.columns());
            push_pending_wrap_cell(&mut out, row, cols, &grid[cursor.point.line]);
        } else {
            let col = cursor.point.column.0.min(usize::from(self.size().0).saturating_sub(1));
            let _ = write!(out, "\x1b[{};{}H", row + 1, col + 1);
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
        let mut out = format_reset_sequence(
            self.mode(),
            &self.extra.modes,
            self.extra.alternate_scroll,
            self.extra.kitty_used,
            self.extra.modify_other_keys.is_some(),
            self.extra.cursor_style,
        );
        self.extra.side_state.emit_reset(&mut out);
        self.extra.graphics.emit_reset(&mut out);
        out
    }
}

/// Lightweight server-side shadow of what the client currently displays.
/// Replaces keeping and re-parsing a full shadow `Terminal` on every frame in
/// release builds while retaining an exact `Terminal` oracle under
/// `#[cfg(debug_assertions)]` to self-check every generated diff.
pub(crate) struct ScreenSnapshot {
    size: (u16, u16),
    cols: usize,
    rows: Vec<RowSnapshot>,
    alt_screen: bool,
    cursor: (usize, usize),
    cursor_visible: bool,
    pending_wrap: bool,
    region: (usize, usize),
    mode: TermMode,
    extra_modes: Vec<u16>,
    alternate_scroll: bool,
    kitty_flags: u8,
    kitty_used: bool,
    modify_other_keys: Option<u8>,
    cursor_style: u8,
    title: String,
    at_ground: bool,
    pub(crate) side_state: SideState,
    pub(crate) emitted_marks: u64,
    pub(crate) emitted_sized: u64,
    pub(crate) display_offset: usize,
    kitty_graphics_used: bool,
    #[cfg(debug_assertions)]
    oracle: Option<Terminal>,
}

impl ScreenSnapshot {
    /// Empty snapshot of a blank terminal of `(cols, rows)` (for tests).
    #[cfg(test)]
    pub(crate) fn empty(cols: u16, rows: u16) -> Self {
        let term = Terminal::with_history(cols, rows, 0);
        Self::from_live(&term)
    }

    /// Snapshot of `term`'s live screen (`display_offset() == 0`).
    pub(crate) fn from_live(term: &Terminal) -> Self {
        #[cfg(debug_assertions)]
        let oracle = {
            let mut o = Terminal::with_history(term.size().0, term.size().1, 0);
            o.feed(&term.render(0));
            Some(o)
        };
        Self::from_live_with_oracle(
            term,
            #[cfg(debug_assertions)]
            oracle,
        )
    }

    fn from_live_with_oracle(
        term: &Terminal,
        #[cfg(debug_assertions)] oracle: Option<Terminal>,
    ) -> Self {
        let rows = term.snapshot_live_rows_from(&[]);
        let cols = usize::from(term.size().0.max(2));
        let pending_wrap = term.term.borrow().grid().cursor.input_needs_wrap;
        Self {
            size: term.size(),
            cols,
            rows,
            alt_screen: term.alt_screen(),
            cursor: term.cursor(),
            cursor_visible: term.cursor_visible(),
            pending_wrap,
            region: term.scroll_region(),
            mode: term.mode(),
            extra_modes: term.extra.modes.clone(),
            alternate_scroll: term.extra.alternate_scroll,
            kitty_flags: term.kitty_flags(),
            kitty_used: term.extra.kitty_used,
            modify_other_keys: term.extra.modify_other_keys,
            cursor_style: term.extra.cursor_style,
            title: term.title().chars().take(1024).collect(),
            at_ground: term.at_ground(),
            side_state: term.extra.side_state.clone(),
            emitted_marks: term.extra.prompt_marks.latest_seq(),
            emitted_sized: term.extra.sized_text.spans.iter().map(|s| s.seq_id).max().unwrap_or(0),
            display_offset: 0,
            kitty_graphics_used: term.extra.graphics.kitty_used(),
            #[cfg(debug_assertions)]
            oracle,
        }
    }

    /// Snapshot matching what `term.render_view()` (when `display_offset() > 0`)
    /// or `term.render(0)` (when `display_offset() == 0`) shows on the client.
    pub(crate) fn from_display_view(term: &Terminal) -> Self {
        if term.display_offset() == 0 {
            return Self::from_live(term);
        }
        let rows = term.snapshot_rows_from(&[]);
        let cols = usize::from(term.size().0.max(2));
        let screen_rows = rows.len();
        let masked_mode = term.mode()
            & !(TermMode::LINE_WRAP | TermMode::ORIGIN | TermMode::INSERT | TermMode::SHOW_CURSOR | TermMode::ALT_SCREEN);
        #[cfg(debug_assertions)]
        let oracle = {
            let mut o = Terminal::with_history(term.size().0, term.size().1, 0);
            o.feed(&term.render_view());
            Some(o)
        };
        Self {
            size: term.size(),
            cols,
            rows,
            alt_screen: false,
            cursor: (0, 0),
            cursor_visible: false,
            pending_wrap: false,
            region: (0, screen_rows),
            mode: masked_mode,
            extra_modes: term.extra.modes.clone(),
            alternate_scroll: term.extra.alternate_scroll,
            kitty_flags: term.kitty_flags(),
            kitty_used: term.extra.kitty_used,
            modify_other_keys: term.extra.modify_other_keys,
            cursor_style: term.extra.cursor_style,
            title: String::new(),
            at_ground: true,
            side_state: term.extra.side_state.clone(),
            emitted_marks: term.extra.prompt_marks.latest_seq(),
            emitted_sized: term.extra.sized_text.spans.iter().map(|s| s.seq_id).max().unwrap_or(0),
            display_offset: term.display_offset(),
            kitty_graphics_used: term.extra.graphics.kitty_used(),
            #[cfg(debug_assertions)]
            oracle,
        }
    }

    /// Restores a snapshot from previously rendered state (live handoff only).
    pub(crate) fn from_rendered(cols: u16, rows: u16, bytes: &[u8]) -> Self {
        let mut tmp = Terminal::with_history(cols, rows, 0);
        tmp.feed(bytes);
        #[cfg(debug_assertions)]
        let mut snap = Self::from_live_with_oracle(&tmp, None);
        #[cfg(not(debug_assertions))]
        let snap = Self::from_live_with_oracle(&tmp);
        #[cfg(debug_assertions)]
        {
            snap.oracle = Some(tmp);
        }
        snap
    }

    /// Updates this snapshot in place from `term`'s live screen, reusing
    /// unchanged `RowSnapshot` arcs in O(1) without VTE parsing.
    pub(crate) fn update_live(&mut self, term: &Terminal) {
        self.rows = term.snapshot_live_rows_from(&self.rows);
        self.size = term.size();
        self.cols = usize::from(self.size.0.max(2));
        self.alt_screen = term.alt_screen();
        self.cursor = term.cursor();
        self.cursor_visible = term.cursor_visible();
        self.pending_wrap = term.term.borrow().grid().cursor.input_needs_wrap;
        self.region = term.scroll_region();
        self.mode = term.mode();
        self.extra_modes.clone_from(&term.extra.modes);
        self.alternate_scroll = term.extra.alternate_scroll;
        self.kitty_flags = term.kitty_flags();
        self.kitty_used = term.extra.kitty_used;
        self.modify_other_keys = term.extra.modify_other_keys;
        self.cursor_style = term.extra.cursor_style;
        self.title.clear();
        self.title.extend(term.title().chars().take(1024));
        self.at_ground = term.at_ground();
        self.side_state.clone_from(&term.extra.side_state);
        self.display_offset = 0;
        self.kitty_graphics_used = term.extra.graphics.kitty_used();
    }

    /// Updates this snapshot in place from `term`'s current display view
    /// (live or scrolled back into history) without VTE parsing.
    pub(crate) fn update_display_view(&mut self, term: &Terminal) {
        if term.display_offset() == 0 {
            self.update_live(term);
            return;
        }
        self.rows = term.snapshot_rows_from(&self.rows);
        self.size = term.size();
        self.cols = usize::from(self.size.0.max(2));
        self.alt_screen = false;
        self.cursor = (0, 0);
        self.cursor_visible = false;
        self.pending_wrap = false;
        self.region = (0, self.rows.len());
        self.mode = term.mode()
            & !(TermMode::LINE_WRAP | TermMode::ORIGIN | TermMode::INSERT | TermMode::SHOW_CURSOR | TermMode::ALT_SCREEN);
        self.extra_modes.clone_from(&term.extra.modes);
        self.alternate_scroll = term.extra.alternate_scroll;
        self.kitty_flags = term.kitty_flags();
        self.kitty_used = term.extra.kitty_used;
        self.modify_other_keys = term.extra.modify_other_keys;
        self.cursor_style = term.extra.cursor_style;
        self.title.clear();
        self.at_ground = true;
        self.side_state.clone_from(&term.extra.side_state);
        self.display_offset = term.display_offset();
        self.kitty_graphics_used = term.extra.graphics.kitty_used();
    }

    /// In debug/test builds, feeds `diff` into the shadow `Terminal` oracle
    /// and verifies the resulting screen matches `term` cell-for-cell. In
    /// release builds, succeeds immediately without re-parsing.
    pub(crate) fn verify_diff_live(&mut self, term: &Terminal, diff: &[u8]) -> bool {
        #[cfg(debug_assertions)]
        {
            if let Some(oracle) = self.oracle.as_mut() {
                oracle.feed(diff);
                return term.same_screen(oracle);
            }
        }
        let _ = (term, diff);
        true
    }

    /// Debug/test oracle check for `diff_view_from_snapshot`.
    pub(crate) fn verify_diff_view(&mut self, term: &Terminal, diff: &[u8]) -> bool {
        #[cfg(debug_assertions)]
        {
            if let Some(oracle) = self.oracle.as_mut() {
                oracle.feed(diff);
                return if term.display_offset() == 0 {
                    term.same_screen(oracle)
                } else {
                    term.same_display_view(oracle)
                };
            }
        }
        let _ = (term, diff);
        true
    }

    /// Whether `self` already matches what `term` currently displays (live or
    /// scrolled back into history), avoiding any diff work on unchanged frames.
    pub(crate) fn same_display_view_of(&self, term: &Terminal) -> bool {
        let offset = term.display_offset();
        if term.size() != self.size {
            return false;
        }
        let mode_mask = TermMode::APP_CURSOR
            | TermMode::APP_KEYPAD
            | TermMode::MOUSE_REPORT_CLICK
            | TermMode::MOUSE_DRAG
            | TermMode::MOUSE_MOTION
            | TermMode::FOCUS_IN_OUT
            | TermMode::UTF8_MOUSE
            | TermMode::SGR_MOUSE
            | TermMode::BRACKETED_PASTE
            | TermMode::LINE_FEED_NEW_LINE;
        let common_modes = (term.mode() & mode_mask) == (self.mode & mode_mask)
            && term.extra.modes == self.extra_modes
            && term.extra.alternate_scroll == self.alternate_scroll
            && term.kitty_flags() == self.kitty_flags
            && term.extra.modify_other_keys == self.modify_other_keys
            && term.extra.cursor_style == self.cursor_style
            && term.extra.side_state == self.side_state
            && offset == self.display_offset
            && !term.has_pending_extensions(self.emitted_marks, self.emitted_sized);
        if !common_modes {
            return false;
        }
        if offset == 0 {
            let live_mask = TermMode::LINE_WRAP | TermMode::ORIGIN | TermMode::INSERT | TermMode::SHOW_CURSOR;
            if term.alt_screen() != self.alt_screen
                || (term.mode() & live_mask) != (self.mode & live_mask)
                || term.cursor() != self.cursor
                || !term.title().chars().take(1024).eq(self.title.chars().take(1024))
            {
                return false;
            }
        } else {
            if self.alt_screen
                || self.cursor_visible
                || !self.title.is_empty()
                || self.mode.intersects(TermMode::LINE_WRAP | TermMode::ORIGIN | TermMode::INSERT | TermMode::SHOW_CURSOR)
            {
                return false;
            }
        }
        let mut t = term.term.borrow_mut();
        term.sync_row_hashes(&mut t);
        let offset = term.effective_view_offset(&t);
        if offset != self.display_offset {
            return false;
        }
        let cache = term.hash_cache.borrow();
        let grid = t.grid();
        let cols = t.columns();
        let rows = t.screen_lines();
        if self.rows.len() != rows || self.cols != cols {
            return false;
        }
        let hot = grid.history_size();
        let off = offset as i32;
        let win = term.view_window.borrow();
        for row in 0..rows {
            let prev = &self.rows[row];
            let origin = Some((term.id, row, cache.gens[row]));
            if prev.origin == origin {
                continue;
            }
            let now_row = if offset > hot && row < win.first_hot_row {
                &win.kept_rows[row]
            } else {
                &grid[Line(row as i32 - off)]
            };
            if prev.hash != cache.hashes[row]
                || !same_row_cells(now_row, &prev.line, cols)
            {
                return false;
            }
        }
        true
    }

    pub(crate) fn reset_sequence(&self) -> Vec<u8> {
        let mut out = format_reset_sequence(
            self.mode,
            &self.extra_modes,
            self.alternate_scroll,
            self.kitty_used,
            self.modify_other_keys.is_some(),
            self.cursor_style,
        );
        self.side_state.emit_reset(&mut out);
        if self.kitty_graphics_used {
            out.extend_from_slice(b"\x1b_Ga=d,d=A,q=2\x1b\\");
        }
        out
    }

    /// Serializes the snapshot as a full screen repaint (used during live
    /// server handoff export).
    pub(crate) fn render_0(&self) -> Vec<u8> {
        let mut out = String::from("\x18\x1b[?2026h\x1b]8;;\x1b\\\x1b[0m\x1b(B\x0f\x1b[r\x1b[?6l\x1b[?7h\x1b[4l\x1b[?1049l\x1b[H\x1b[2J");
        if self.alt_screen {
            out.push_str("\x1b[?1049h\x1b[H\x1b[2J");
        }
        out.push_str("\x1b[?7l");
        for (i, snap) in self.rows.iter().enumerate() {
            let _ = write!(out, "\x1b[{};1H", i + 1);
            render_row(&mut out, &snap.line, self.cols);
        }
        let (top, bottom) = self.region;
        if top != 0 || bottom != self.rows.len() {
            let _ = write!(out, "\x1b[{};{}r", top + 1, bottom);
        }
        push_modes_text(
            &mut out,
            self.mode,
            &self.extra_modes,
            self.alternate_scroll,
            self.kitty_flags,
            self.modify_other_keys,
            self.cursor_style,
            true,
        );
        if !self.title.is_empty() {
            let _ = write!(out, "\x1b]2;{}\x07", self.title);
        }
        let cursor_row = if self.mode.contains(TermMode::ORIGIN) {
            self.cursor.0.saturating_sub(top)
        } else {
            self.cursor.0
        };
        if self.pending_wrap && self.mode.contains(TermMode::LINE_WRAP) && self.cols > 0 {
            if let Some(snap) = self.rows.get(self.cursor.0) {
                push_pending_wrap_cell(&mut out, cursor_row, self.cols, &snap.line);
                out.push_str("\x1b[0m\x1b[?2026l");
                return out.into_bytes();
            }
        }
        let col = self.cursor.1.min(usize::from(self.size.0).saturating_sub(1));
        let _ = write!(out, "\x1b[{};{}H\x1b[?2026l", cursor_row + 1, col + 1);
        out.into_bytes()
    }

    #[cfg(test)]
    pub(crate) fn screen_line(&self, row: usize) -> String {
        self.rows
            .get(row)
            .map(|r| row_text(&r.line, self.cols))
            .unwrap_or_default()
    }
}

#[allow(clippy::too_many_arguments)]
fn push_modes_text(
    out: &mut String,
    mode: TermMode,
    extra_modes: &[u16],
    alternate_scroll: bool,
    kitty_flags: u8,
    modify_other_keys: Option<u8>,
    cursor_style: u8,
    emit_wrap_on: bool,
) {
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
    for number in extra_modes {
        let _ = write!(out, "\x1b[?{number}h");
    }
    if alternate_scroll {
        out.push_str("\x1b[?1007h");
    }
    if emit_wrap_on {
        if mode.contains(TermMode::LINE_WRAP) {
            out.push_str("\x1b[?7h");
        }
    } else if !mode.contains(TermMode::LINE_WRAP) {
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
    if cursor_style != 0 {
        let _ = write!(out, "\x1b[{cursor_style} q");
    }
    if kitty_flags != 0 {
        let _ = write!(out, "\x1b[>{kitty_flags}u");
    }
    if let Some(level) = modify_other_keys {
        let _ = write!(out, "\x1b[>4;{level}m");
    }
}

fn format_reset_sequence(
    mode: TermMode,
    extra_modes: &[u16],
    alternate_scroll: bool,
    kitty_used: bool,
    modify_other_keys: bool,
    cursor_style: u8,
) -> Vec<u8> {
    let mut out = String::from("\x1b[?2026l\x1b]8;;\x1b\\\x1b[0m\x1b[r");
    // Pops more entries than any program pushes: the stack empties.
    let kitty = if kitty_used { "\x1b[<99u" } else { "" };
    out.push_str(kitty);
    if mode.contains(TermMode::ALT_SCREEN) {
        out.push_str("\x1b[?1049l");
        out.push_str(kitty);
    }
    out.push_str("\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1015l\x1b[?1016l");
    out.push_str("\x1b[?1004l\x1b[?2004l\x1b[?1l\x1b>\x1b[?25h\x1b(B\x0f");
    if alternate_scroll {
        out.push_str("\x1b[?1007l");
    }
    if modify_other_keys {
        out.push_str("\x1b[>4m");
    }
    if cursor_style != 0 {
        out.push_str("\x1b[0 q");
    }
    for number in extra_modes {
        if !matches!(number, 1015 | 1016) {
            let _ = write!(out, "\x1b[?{number}l");
        }
    }
    if !mode.contains(TermMode::LINE_WRAP) {
        out.push_str("\x1b[?7h");
    }
    out.into_bytes()
}

fn push_pending_wrap_cell(out: &mut String, row: usize, cols: usize, line: &Row<GridCell>) {
    let mut col = cols.saturating_sub(1);
    if col > 0 && line[Column(col)].flags.contains(Flags::WIDE_CHAR_SPACER) {
        col -= 1;
    }
    let cell = &line[Column(col)];
    let _ = write!(out, "\x1b[{};{}H\x1b[0m{}", row + 1, col + 1, sgr_string(&Attr::of(cell)));
    let has_link = if let Some(l) = cell.hyperlink() {
        let _ = write!(out, "\x1b]8;id={};{}\x1b\\", l.id(), l.uri());
        true
    } else {
        false
    };
    push_cell(out, cell);
    if has_link {
        out.push_str("\x1b]8;;\x1b\\");
    }
}

/// Shared body diff engine used by `diff_from`, `diff_view_from`, and their
/// `ScreenSnapshot` counterparts:
/// 1. Finds up to `MAX_SCROLL_MOVES` non-overlapping scroll blocks (including
///    partial-match fallback for scrollbars and line-number gutters).
/// 2. Compares scroll vs in-place cost ONLY within each block's `top..=bottom`
///    range and reuses the winning (or rejected in-place) bytes directly so no
///    row outside a block is diffed twice.
/// 3. Evaluates an `ED` (`\x1b[H\x1b[J`) screen clear when half or more rows
///    are blank and at least two rows newly became blank.
struct PrevLiveMeta<'a> {
    region: (usize, usize),
    at_ground: bool,
    title: &'a str,
}

#[allow(clippy::too_many_arguments)]
fn diff_body_rows<'a, FCur, FPrev>(
    rows: usize,
    cols: usize,
    hc: &[u64],
    ho: &[u64],
    mut cur_row: FCur,
    mut prev_row: FPrev,
    scratch: &mut DiffScratch,
) -> (String, bool)
where
    FCur: FnMut(usize) -> &'a Row<GridCell>,
    FPrev: FnMut(usize) -> &'a Row<GridCell>,
{
    let blank_snap = scratch.blank_snapshot(cols);
    let blank = &*blank_snap.line;
    let blank_hash = blank_snap.hash;
    let moves = find_scroll_moves(hc, ho, blank, blank_hash, cols, &mut cur_row, &mut prev_row);

    struct BlockResult {
        top: usize,
        bottom: usize,
        bytes: String,
        end_pen: Attr,
        scrolled: bool,
    }
    let mut blocks: Vec<BlockResult> = Vec::with_capacity(moves.len());
    for m in moves {
        let n = m.k.unsigned_abs();
        let mut after_bytes = String::new();
        let _ = write!(
            after_bytes,
            "\x1b[{};{}r\x1b[{};1H\x1b[{}{}\x1b[r",
            m.top + 1,
            m.bottom + 1,
            m.top + 1,
            n,
            if m.k > 0 { 'S' } else { 'T' }
        );
        let mut after_pen = Attr::default();
        for (row, &cur_hash) in hc.iter().enumerate().take(m.bottom + 1).skip(m.top) {
            let from = row as isize + m.k;
            let (old, old_hash) = if from >= m.top as isize && from <= m.bottom as isize {
                let src = from as usize;
                (prev_row(src), ho[src])
            } else {
                (blank, blank_hash)
            };
            let cur = cur_row(row);
            if cur_hash == old_hash && same_row_cells(cur, old, cols) {
                continue;
            }
            if let Some(next_pen) = plan_row_diff_into(
                row,
                cur,
                Some(old),
                cols,
                after_pen,
                scratch,
                &mut after_bytes,
            ) {
                after_pen = next_pen;
            }
        }
        // Compute in-place cost with early bailout: once `before_bytes` exceeds
        // `after_bytes`, scrolling is guaranteed to win so the remaining rows
        // do not need to be diffed in place.
        let mut before_bytes = String::new();
        let mut before_pen = Attr::default();
        let mut scroll_wins = false;
        for row in m.top..=m.bottom {
            let cur = cur_row(row);
            let old = prev_row(row);
            if hc[row] == ho[row] && same_row_cells(cur, old, cols) {
                continue;
            }
            if let Some(next_pen) = plan_row_diff_into(
                row,
                cur,
                Some(old),
                cols,
                before_pen,
                scratch,
                &mut before_bytes,
            ) {
                before_pen = next_pen;
                if before_bytes.len() > after_bytes.len() {
                    scroll_wins = true;
                    break;
                }
            }
        }
        if scroll_wins || after_bytes.len() < before_bytes.len() {
            blocks.push(BlockResult {
                top: m.top,
                bottom: m.bottom,
                bytes: after_bytes,
                end_pen: after_pen,
                scrolled: true,
            });
        } else {
            blocks.push(BlockResult {
                top: m.top,
                bottom: m.bottom,
                bytes: before_bytes,
                end_pen: before_pen,
                scrolled: false,
            });
        }
    }

    let mut best_body = String::new();
    let mut pen = Attr::default();
    let mut scroll_used = false;
    let mut block_idx = 0usize;
    let mut row = 0usize;
    while row < rows {
        if let Some(b) = blocks.get(block_idx) {
            if row == b.top {
                if !b.bytes.is_empty() {
                    if pen != Attr::default() {
                        best_body.push_str("\x1b[0m");
                    }
                    best_body.push_str(&b.bytes);
                    pen = b.end_pen;
                }
                scroll_used |= b.scrolled;
                row = b.bottom + 1;
                block_idx += 1;
                continue;
            }
        }
        let cur = cur_row(row);
        let old = prev_row(row);
        if hc[row] != ho[row] || !same_row_cells(cur, old, cols) {
            if let Some(next_pen) = plan_row_diff_into(
                row,
                cur,
                Some(old),
                cols,
                pen,
                scratch,
                &mut best_body,
            ) {
                pen = next_pen;
            }
        }
        row += 1;
    }

    let newly_blank = (0..rows)
        .filter(|&r| hc[r] == blank_hash && ho[r] != blank_hash && row_content_end(cur_row(r), cols) == 0)
        .count();
    let total_blank = hc.iter().filter(|&&h| h == blank_hash).count();
    if best_body.len() > 6 && newly_blank >= 2 && total_blank * 2 >= rows {
        let mut cleared = String::from("\x1b[H\x1b[J");
        let mut clear_pen = Attr::default();
        for (r, &cur_hash) in hc.iter().enumerate().take(rows) {
            let cur = cur_row(r);
            if cur_hash == blank_hash && same_row_cells(cur, blank, cols) {
                continue;
            }
            if let Some(next_pen) = plan_row_diff_into(
                r,
                cur,
                Some(blank),
                cols,
                clear_pen,
                scratch,
                &mut cleared,
            ) {
                clear_pen = next_pen;
            }
        }
        if cleared.len() < best_body.len() {
            best_body = cleared;
            scroll_used = false;
        }
    }
    (best_body, scroll_used)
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
                            while unicode_width::UnicodeWidthStr::width(out.as_str()) + 1 < col {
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

#[inline(always)]
fn is_default_blank(cell: &GridCell) -> bool {
    cell_char(cell) == ' '
        && color(cell.fg) == Color::Default
        && color(cell.bg) == Color::Default
        && (cell.flags & STYLE_FLAGS).is_empty()
        && cell.zerowidth().is_none()
        && cell.hyperlink().is_none()
        && cell.underline_color().is_none_or(|c| color(c) == Color::Default)
}

fn sync_hyperlink(out: &mut String, active: &mut Option<alacritty_terminal::term::cell::Hyperlink>, cell: &GridCell) {
    let cell_link = cell.hyperlink();
    let same = match (&cell_link, &*active) {
        (None, None) => true,
        (Some(a), Some(b)) => a.id() == b.id() && a.uri() == b.uri(),
        _ => false,
    };
    if !same {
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
        *active = cell_link;
    }
}

#[inline]
fn row_is_wrapped(row: &Row<GridCell>, cols: usize) -> bool {
    cols > 0 && row[Column(cols - 1)].flags.contains(Flags::WRAPLINE)
}

/// Renders a grid row into compact, column-independent UTF-8/ANSI bytes for `kept`.
/// Omits absolute `\x1b[nG` jumps so the line can be losslessly reflowed to any
/// width on resize, and preserves trailing spaces on soft-wrapped rows.
fn render_row_for_history(out: &mut Vec<u8>, row: &Row<GridCell>, cols: usize, wrapped: bool) {
    use alacritty_terminal::vte::ansi::NamedColor;
    let cells: &[GridCell] = &row[..];
    let mut end = cols.min(cells.len());
    let def_fg = AnsiColor::Named(NamedColor::Foreground);
    let def_bg = AnsiColor::Named(NamedColor::Background);
    if wrapped {
        if end > 0 && cells[end - 1].flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
            end -= 1;
        }
    } else {
        while end > 0 {
            let cell = &cells[end - 1];
            let fast_blank = cell.c == ' '
                && cell.flags.is_empty()
                && cell.extra.is_none()
                && cell.fg == def_fg
                && cell.bg == def_bg;
            if fast_blank || is_default_blank(cell) {
                end -= 1;
            } else {
                break;
            }
        }
    }
    if end == 0 {
        return;
    }
    out.reserve(end);
    let mut attr = Attr::default();
    let mut raw_fg = def_fg;
    let mut raw_bg = def_bg;
    let mut raw_style = Flags::empty();
    let mut raw_valid = true;
    let mut link: Option<alacritty_terminal::term::cell::Hyperlink> = None;
    let mut col = 0;
    let mut utf8 = [0u8; 4];
    while col < end {
        let cell = &cells[col];
        let flags = cell.flags;
        col += 1;
        if flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
            continue;
        }
        // Fast path: no extra metadata (no hyperlink, no zerowidth, no underline color)
        // and unchanged raw fg/bg/style flags.
        if cell.extra.is_none() && link.is_none() {
            let style = flags & STYLE_FLAGS;
            if !raw_valid || cell.fg != raw_fg || cell.bg != raw_bg || style != raw_style {
                let ours = Attr::of(cell);
                if ours != attr {
                    let sgr = format_sgr_full(&ours);
                    if sgr.is_empty() {
                        out.extend_from_slice(b"\x1b[0m");
                    } else {
                        out.extend_from_slice(sgr.as_str().as_bytes());
                    }
                    attr = ours;
                }
                raw_fg = cell.fg;
                raw_bg = cell.bg;
                raw_style = style;
                raw_valid = true;
            }
            let ch = cell.c;
            if ch.is_ascii() {
                out.push(if ch == '\t' { b' ' } else { ch as u8 });
            } else {
                out.extend_from_slice(ch.encode_utf8(&mut utf8).as_bytes());
            }
            continue;
        }
        // Slow path: cell has hyperlink, combining marks, or underline color.
        raw_valid = false;
        let mut tmp = String::new();
        sync_hyperlink(&mut tmp, &mut link, cell);
        let ours = Attr::of(cell);
        if ours != attr {
            let sgr = format_sgr_full(&ours);
            if sgr.is_empty() {
                tmp.push_str("\x1b[0m");
            } else {
                tmp.push_str(sgr.as_str());
            }
            attr = ours;
        }
        push_cell(&mut tmp, cell);
        out.extend_from_slice(tmp.as_bytes());
    }
    if link.is_some() {
        out.extend_from_slice(b"\x1b]8;;\x1b\\");
    }
    if attr != Attr::default() {
        out.extend_from_slice(b"\x1b[0m");
    }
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
        if cell.extra.is_some() || link.is_some() {
            sync_hyperlink(out, &mut link, cell);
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
fn decimal_len(mut n: usize) -> usize {
    let mut len = 1;
    while n >= 10 {
        n /= 10;
        len += 1;
    }
    len
}

#[inline]
fn push_cha(out: &mut String, col_1: usize) {
    out.push_str("\x1b[");
    push_usize(out, col_1);
    out.push('G');
}

/// Reusable scratch buffers for row-level diff planning so hot diff loops
/// avoid per-row Vec/String heap allocations.
#[derive(Default)]
pub(crate) struct DiffScratch {
    atomic_1: Vec<(usize, usize)>,
    atomic_2: Vec<(usize, usize)>,
    runs_1: Vec<(usize, usize)>,
    runs_2: Vec<(usize, usize)>,
    shift_atomic: Vec<(usize, usize)>,
    shift_runs: Vec<(usize, usize)>,
    merge_buf: String,
    cand_1: String,
    cand_2: String,
    cand_3: String,
    cand_shift: String,
    blank_cache: Option<RowSnapshot>,
}

impl DiffScratch {
    /// Returns a cached blank `RowSnapshot` of width `cols` (`Arc` clone, zero
    /// per-frame row allocation or hashing).
    pub(crate) fn blank_snapshot(&mut self, cols: usize) -> RowSnapshot {
        if let Some(cached) = &self.blank_cache {
            if cached.cols == cols {
                return cached.clone();
            }
        }
        let fresh = RowSnapshot::blank(cols);
        self.blank_cache = Some(fresh.clone());
        fresh
    }
}

fn row_content_end(line: &Row<GridCell>, cols: usize) -> usize {
    let mut end = cols;
    while end > 0 && is_default_blank(&line[Column(end - 1)]) {
        end -= 1;
    }
    end
}

fn atomic_runs_into(
    cur: &Row<GridCell>,
    old: &Row<GridCell>,
    cols: usize,
    limit: usize,
    runs: &mut Vec<(usize, usize)>,
) {
    runs.clear();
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
        // Long interior runs of default blanks can be cleared with ECH
        // (`CSI n X`) instead of emitting n literal spaces.
        if is_default_blank(cell) {
            let mut blank_end = col + 1;
            while blank_end < to && is_default_blank(&line[Column(blank_end)]) {
                blank_end += 1;
            }
            let blank_len = blank_end - col;
            if blank_len >= 6 {
                let need_reset = pen.bg != Color::Default || (pen.flags & REVERSE) != 0;
                // If ECH preserves a non-default fg/attrs but the following cell
                // has Attr::default(), that cell will still pay 4 bytes for SGR 0.
                let trailing_reset = !need_reset
                    && *pen != Attr::default()
                    && blank_end < to
                    && Attr::of(&line[Column(blank_end)]) == Attr::default();
                let ech_cost =
                    usize::from(need_reset || trailing_reset) * 4 + 3 + decimal_len(blank_len);
                let move_cost = if blank_end < to {
                    3 + decimal_len(blank_end + 1)
                } else {
                    0
                };
                let plain_cost = usize::from(*pen != Attr::default()) * 4 + blank_len;
                if ech_cost + move_cost < plain_cost {
                    if link.is_some() {
                        out.push_str("\x1b]8;;\x1b\\");
                        link = None;
                    }
                    if need_reset {
                        out.push_str("\x1b[0m");
                        *pen = Attr::default();
                    }
                    out.push_str("\x1b[");
                    push_usize(out, blank_len);
                    out.push('X');
                    if blank_end < to {
                        push_cha(out, blank_end + 1);
                        exact = true;
                    } else {
                        // ECH does not advance the cursor.
                        exact = false;
                    }
                    run = 0;
                    col = blank_end;
                    continue;
                }
            }
        }
        if cell.extra.is_some() || link.is_some() {
            sync_hyperlink(out, &mut link, cell);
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

fn merge_runs_into(
    line: &Row<GridCell>,
    cols: usize,
    atomic: &[(usize, usize)],
    erase_from: Option<usize>,
    pen: Attr,
    buf: &mut String,
    merged: &mut Vec<(usize, usize)>,
) {
    merged.clear();
    if atomic.len() <= 1 {
        merged.extend_from_slice(atomic);
        return;
    }
    let first = atomic[0];
    merged.push(first);
    let mut scanned_to = first.0;
    let mut pen_at_scanned = pen;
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
        emit_cells(buf, line, cols, tail_start, b1, &mut pen_sep, b1 < cols);
        let pen_after_1 = pen_sep;
        push_cha(buf, a2 + 1);
        emit_cells(buf, line, cols, a2, head_end, &mut pen_sep, guard_2);
        let separate_bytes = buf.len();

        buf.clear();
        let mut pen_bridge = pen_at_scanned;
        emit_cells(buf, line, cols, tail_start, head_end, &mut pen_bridge, guard_2);
        let bridged_bytes = buf.len();

        if bridged_bytes <= separate_bytes + MERGE_MARGIN {
            *merged.last_mut().unwrap() = (a1, b2);
        } else {
            pen_at_scanned = pen_after_1;
            scanned_to = a2;
            merged.push((a2, b2));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_runs_into(
    out: &mut String,
    row_idx: usize,
    line: &Row<GridCell>,
    cols: usize,
    runs: &[(usize, usize)],
    erase_from: Option<usize>,
    mut pen: Attr,
    initial_cursor: Option<(usize, bool)>,
) -> Attr {
    let mut cursor_col = initial_cursor;
    for &(from, to) in runs {
        match cursor_col {
            None => push_cup(out, row_idx + 1, from + 1),
            Some((col, exact)) if col == from && exact => {}
            Some(_) => push_cha(out, from + 1),
        }
        let cleared_after = runs.last().is_some_and(|&(_, last_to)| last_to == to)
            && erase_from == Some(to);
        let guard_right = to < cols && !cleared_after;
        let exact = emit_cells(out, line, cols, from, to, &mut pen, guard_right);
        cursor_col = Some((to, exact));
    }
    if let Some(erase_col) = erase_from {
        match cursor_col {
            None => push_cup(out, row_idx + 1, erase_col + 1),
            Some((col, exact)) if col != erase_col || !exact => push_cha(out, erase_col + 1),
            Some(_) => {}
        }
        if pen.bg != Color::Default || (pen.flags & REVERSE) != 0 {
            out.push_str("\x1b[0m");
            pen = Attr::default();
        }
        out.push_str("\x1b[K");
    }
    pen
}

fn emit_runs(
    row_idx: usize,
    line: &Row<GridCell>,
    cols: usize,
    runs: &[(usize, usize)],
    erase_from: Option<usize>,
    pen: Attr,
) -> (String, Attr) {
    let mut out = String::with_capacity(cols + 32);
    let next_pen = emit_runs_into(&mut out, row_idx, line, cols, runs, erase_from, pen, None);
    (out, next_pen)
}

fn is_full_row_plan(runs: &[(usize, usize)], erase_from: Option<usize>, content_end: usize) -> bool {
    match (runs, erase_from) {
        ([], Some(0)) => true,
        (&[(0, end)], erase) => erase.is_some() || end >= content_end,
        _ => false,
    }
}

/// Tries an intra-row horizontal shift (`ICH` `CSI n @` for insertion or `DCH`
/// `CSI n P` for deletion) at `first_start` when a suffix of `old` shifted
/// intact across at least 6 non-blank cells and no wide characters sit in the
/// shifted tail. Writes into `scratch.cand_shift` and returns `Some(next_pen)`
/// when a candidate was built.
#[allow(clippy::too_many_arguments)]
fn try_horizontal_shift_plan(
    row_idx: usize,
    cur: &Row<GridCell>,
    old: &Row<GridCell>,
    cols: usize,
    first_start: usize,
    last_end: usize,
    content_end: usize,
    mut pen: Attr,
    scratch: &mut DiffScratch,
) -> Option<Attr> {
    if content_end <= first_start + 6
        || last_end.saturating_sub(first_start) < 12
        || first_start + 1 >= cols
    {
        return None;
    }
    let max_k = 8.min(cols - first_start - 1);
    // O(1) multi-probe 2-cell pre-filter: sample up to 4 positions across
    // `first_start..content_end` and require a changed, non-repeating adjacent
    // cell pair to reappear at offset `k` (1..=8). This rejects repeated runs
    // (progress bars, rules, spaces) while catching shifts even when the edited
    // prefix overwrites cells (`99 -> 100`) or repeats characters (`00 -> 100`).
    let mut ins_mask = 0u8;
    let mut del_mask = 0u8;
    let span = content_end - first_start;
    let mut probes = [
        first_start,
        first_start + span / 4,
        first_start + span / 2,
        first_start + (span * 3) / 4,
    ];
    let anchor_end = (first_start + 8).min(content_end);
    if let Some(a) = (first_start..anchor_end).find(|&c| {
        (!is_default_blank(&old[Column(c)]) || !is_default_blank(&cur[Column(c)]))
            && !same_cell(&cur[Column(c)], &old[Column(c)])
    }) {
        probes[0] = a;
    }
    for &p in &probes {
        if p + 1 >= cols || same_cell(&old[Column(p)], &cur[Column(p)]) {
            continue;
        }
        let o0 = &old[Column(p)];
        let o1 = &old[Column(p + 1)];
        if !same_cell(o0, o1) {
            for k in 1..=max_k {
                if p + 1 + k < cols
                    && same_cell(o0, &cur[Column(p + k)])
                    && same_cell(o1, &cur[Column(p + 1 + k)])
                {
                    ins_mask |= 1u8 << (k - 1);
                }
            }
        }
        let c0 = &cur[Column(p)];
        let c1 = &cur[Column(p + 1)];
        if !same_cell(c0, c1) {
            for k in 1..=max_k {
                if p + 1 + k < cols
                    && same_cell(c0, &old[Column(p + k)])
                    && same_cell(c1, &old[Column(p + 1 + k)])
                {
                    del_mask |= 1u8 << (k - 1);
                }
            }
        }
    }
    if ins_mask == 0 && del_mask == 0 {
        return None;
    }
    let wide_mask = Flags::WIDE_CHAR | Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER;
    for c in first_start..cols {
        if !(old[Column(c)].flags & wide_mask).is_empty()
            || !(cur[Column(c)].flags & wide_mask).is_empty()
            || old[Column(c)].hyperlink().is_some()
            || cur[Column(c)].hyperlink().is_some()
        {
            return None;
        }
    }
    let mut best_net = 0isize;
    let mut best_op: Option<(bool, usize)> = None;
    for k in 1..=max_k {
        let bit = 1u8 << (k - 1);
        if (ins_mask & bit) != 0 {
            let mut net = 0isize;
            for c in first_start..(cols - k) {
                let was_same = same_cell(&cur[Column(c + k)], &old[Column(c + k)]);
                let now_same = same_cell(&cur[Column(c + k)], &old[Column(c)]);
                if !was_same && now_same && !is_default_blank(&old[Column(c)]) {
                    net += 1;
                } else if was_same && !now_same {
                    net -= 1;
                }
            }
            if net > best_net {
                best_net = net;
                best_op = Some((true, k));
            }
        }
        if (del_mask & bit) != 0 {
            let mut net = 0isize;
            for c in first_start..(cols - k) {
                let was_same = same_cell(&cur[Column(c)], &old[Column(c)]);
                let now_same = same_cell(&cur[Column(c)], &old[Column(c + k)]);
                if !was_same && now_same && !is_default_blank(&old[Column(c + k)]) {
                    net += 1;
                } else if was_same && !now_same {
                    net -= 1;
                }
            }
            if net > best_net {
                best_net = net;
                best_op = Some((false, k));
            }
        }
    }
    let (is_insert, k) = best_op.filter(|_| best_net >= 6)?;

    // Build the exact post-ICH/DCH row state so residual edits (inserted chars
    // or a displaced right-hand border) are patched accurately.
    let mut shifted = old.clone();
    if is_insert {
        for c in (first_start + k..cols).rev() {
            shifted[Column(c)] = old[Column(c - k)].clone();
        }
        for c in first_start..(first_start + k) {
            shifted[Column(c)] = GridCell::default();
        }
    } else {
        for c in first_start..(cols - k) {
            shifted[Column(c)] = old[Column(c + k)].clone();
        }
        for c in (cols - k)..cols {
            shifted[Column(c)] = GridCell::default();
        }
    }

    let out = &mut scratch.cand_shift;
    out.clear();
    push_cup(out, row_idx + 1, first_start + 1);
    if pen.bg != Color::Default || (pen.flags & REVERSE) != 0 {
        out.push_str("\x1b[0m");
        pen = Attr::default();
    }
    out.push_str("\x1b[");
    if k > 1 {
        push_usize(out, k);
    }
    out.push(if is_insert { '@' } else { 'P' });

    let mut rem_last = 0usize;
    for c in first_start..cols {
        if !same_cell(&cur[Column(c)], &shifted[Column(c)]) {
            rem_last = c + 1;
        }
    }
    if rem_last == 0 {
        return Some(pen);
    }
    let (limit, erase_from) = if rem_last > content_end {
        let mut first_rem = content_end;
        for c in first_start..rem_last {
            if !same_cell(&cur[Column(c)], &shifted[Column(c)]) {
                first_rem = c;
                break;
            }
        }
        if first_rem >= content_end {
            (content_end, Some(first_rem))
        } else {
            (content_end, Some(content_end))
        }
    } else {
        (rem_last, None)
    };
    atomic_runs_into(cur, &shifted, cols, limit, &mut scratch.shift_atomic);
    merge_runs_into(
        cur,
        cols,
        &scratch.shift_atomic,
        erase_from,
        pen,
        &mut scratch.merge_buf,
        &mut scratch.shift_runs,
    );
    let next_pen = emit_runs_into(
        &mut scratch.cand_shift,
        row_idx,
        cur,
        cols,
        &scratch.shift_runs,
        erase_from,
        pen,
        Some((first_start, true)),
    );
    Some(next_pen)
}

#[derive(Clone, Copy)]
enum RowDiffWinner {
    FullFresh(usize),
    BlankEl(usize, usize),
    Plain,
    Erase(usize),
    Sweep {
        runs: [(usize, usize); 1],
        runs_len: usize,
        erase: Option<usize>,
    },
    Shift,
}

struct RowDiffCore {
    winner: RowDiffWinner,
    pen: Attr,
    first_start: usize,
    last_end: usize,
    content_end: usize,
}

impl RowDiffCore {
    fn bytes<'a>(&self, scratch: &'a DiffScratch) -> &'a str {
        match self.winner {
            RowDiffWinner::FullFresh(_) | RowDiffWinner::Plain => &scratch.cand_1,
            RowDiffWinner::BlankEl(_, _) | RowDiffWinner::Erase(_) => &scratch.cand_2,
            RowDiffWinner::Sweep { .. } => &scratch.cand_3,
            RowDiffWinner::Shift => &scratch.cand_shift,
        }
    }
}

/// Core row diff planner: evaluates candidates into `scratch` without
/// allocating the final output `String`.
fn plan_row_diff_core(
    row_idx: usize,
    cur: &Row<GridCell>,
    old: Option<&Row<GridCell>>,
    cols: usize,
    pen: Attr,
    scratch: &mut DiffScratch,
) -> Option<RowDiffCore> {
    let content_end = row_content_end(cur, cols);
    let Some(old) = old else {
        let runs: &[(usize, usize)] = if content_end > 0 { &[(0, content_end)] } else { &[] };
        let erase = (content_end < cols).then_some(content_end);
        scratch.cand_1.clear();
        let next_pen = emit_runs_into(&mut scratch.cand_1, row_idx, cur, cols, runs, erase, pen, None);
        return Some(RowDiffCore {
            winner: RowDiffWinner::FullFresh(cols),
            pen: next_pen,
            first_start: 0,
            last_end: cols,
            content_end,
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

    // Fast path for rows cleared to completely blank across >= 6 columns:
    // CUP + EL (`\x1b[K`) always beats printing spaces, ECH, or ICH/DCH.
    if content_end == 0 && last_end.saturating_sub(first_start) >= 6 {
        scratch.cand_2.clear();
        let pen_el = emit_runs_into(
            &mut scratch.cand_2,
            row_idx,
            cur,
            cols,
            &[],
            Some(first_start),
            pen,
            None,
        );
        return Some(RowDiffCore {
            winner: RowDiffWinner::BlankEl(first_start, last_end),
            pen: pen_el,
            first_start,
            last_end,
            content_end,
        });
    }

    atomic_runs_into(cur, old, cols, last_end, &mut scratch.atomic_1);
    merge_runs_into(
        cur,
        cols,
        &scratch.atomic_1,
        None,
        pen,
        &mut scratch.merge_buf,
        &mut scratch.runs_1,
    );
    scratch.cand_1.clear();
    let pen_1 = emit_runs_into(
        &mut scratch.cand_1,
        row_idx,
        cur,
        cols,
        &scratch.runs_1,
        None,
        pen,
        None,
    );

    let mut winner = RowDiffWinner::Plain;
    let mut best_len = scratch.cand_1.len();
    let mut best_pen = pen_1;
    let mut chosen_multi = scratch.runs_1.len() > 1;

    if last_end > content_end {
        atomic_runs_into(cur, old, cols, content_end, &mut scratch.atomic_2);
        let erase_col = if scratch.atomic_2.is_empty() { first_start } else { content_end };
        merge_runs_into(
            cur,
            cols,
            &scratch.atomic_2,
            Some(erase_col),
            pen,
            &mut scratch.merge_buf,
            &mut scratch.runs_2,
        );
        scratch.cand_2.clear();
        let pen_2 = emit_runs_into(
            &mut scratch.cand_2,
            row_idx,
            cur,
            cols,
            &scratch.runs_2,
            Some(erase_col),
            pen,
            None,
        );
        if scratch.cand_2.len() <= best_len {
            winner = RowDiffWinner::Erase(erase_col);
            best_len = scratch.cand_2.len();
            best_pen = pen_2;
            chosen_multi = scratch.runs_2.len() > 1;
        }
    }

    // Upper-bound guard against multi-run fragmentation: only needed when
    // the best plan so far splits into multiple runs.
    if chosen_multi {
        let mut sweep_runs_buf = [(0usize, 0usize); 1];
        let mut sweep_runs_len = 0usize;
        let sweep_erase = if last_end <= content_end {
            sweep_runs_buf[0] = (first_start, last_end);
            sweep_runs_len = 1;
            None
        } else if first_start < content_end {
            sweep_runs_buf[0] = (first_start, content_end);
            sweep_runs_len = 1;
            Some(content_end)
        } else {
            Some(first_start)
        };
        scratch.cand_3.clear();
        let pen_3 = emit_runs_into(
            &mut scratch.cand_3,
            row_idx,
            cur,
            cols,
            &sweep_runs_buf[..sweep_runs_len],
            sweep_erase,
            pen,
            None,
        );
        if scratch.cand_3.len() < best_len {
            winner = RowDiffWinner::Sweep {
                runs: sweep_runs_buf,
                runs_len: sweep_runs_len,
                erase: sweep_erase,
            };
            best_len = scratch.cand_3.len();
            best_pen = pen_3;
        }
    }

    if best_len > 16 {
        if let Some(pen_shift) = try_horizontal_shift_plan(
            row_idx,
            cur,
            old,
            cols,
            first_start,
            last_end,
            content_end,
            pen,
            scratch,
        ) {
            if scratch.cand_shift.len() < best_len {
                winner = RowDiffWinner::Shift;
                best_pen = pen_shift;
            }
        }
    }

    Some(RowDiffCore {
        winner,
        pen: best_pen,
        first_start,
        last_end,
        content_end,
    })
}

/// Appends the winning row diff directly into `out` with zero per-row `String`
/// allocation, returning the ending pen when the row changed.
fn plan_row_diff_into(
    row_idx: usize,
    cur: &Row<GridCell>,
    old: Option<&Row<GridCell>>,
    cols: usize,
    pen: Attr,
    scratch: &mut DiffScratch,
    out: &mut String,
) -> Option<Attr> {
    let core = plan_row_diff_core(row_idx, cur, old, cols, pen, scratch)?;
    out.push_str(core.bytes(scratch));
    Some(core.pen)
}

/// Byte-buffer counterpart to `plan_row_diff_into` for the client viewport.
pub(crate) fn plan_row_diff_into_bytes(
    row_idx: usize,
    cur: &Row<GridCell>,
    old: Option<&Row<GridCell>>,
    cols: usize,
    pen: Attr,
    scratch: &mut DiffScratch,
    out: &mut Vec<u8>,
) -> Option<Attr> {
    let core = plan_row_diff_core(row_idx, cur, old, cols, pen, scratch)?;
    out.extend_from_slice(core.bytes(scratch).as_bytes());
    Some(core.pen)
}

/// Chooses the byte-minimal encoding for row `row_idx` among sparse cell runs,
/// merged spans, trailing line erase (`EL`), intra-row `ICH`/`DCH` shifts, and
/// single-span row rewrite. Reuses `scratch` buffers and skips `touched`
/// range allocation when `need_touched` is false.
pub(crate) fn plan_row_diff_with(
    row_idx: usize,
    cur: &Row<GridCell>,
    old: Option<&Row<GridCell>>,
    cols: usize,
    pen: Attr,
    need_touched: bool,
    scratch: &mut DiffScratch,
) -> Option<RowDiffPlan> {
    let core = plan_row_diff_core(row_idx, cur, old, cols, pen, scratch)?;
    let bytes = core.bytes(scratch).to_owned();
    let (touched, full_row) = match core.winner {
        RowDiffWinner::FullFresh(n) => (
            if need_touched {
                std::iter::once(0..n).collect()
            } else {
                Vec::new()
            },
            true,
        ),
        RowDiffWinner::BlankEl(start, end) => (
            if need_touched {
                std::iter::once(start..end).collect()
            } else {
                Vec::new()
            },
            start == 0,
        ),
        RowDiffWinner::Plain => (
            if need_touched {
                scratch.runs_1.iter().map(|&(a, b)| a..b).collect()
            } else {
                Vec::new()
            },
            is_full_row_plan(&scratch.runs_1, None, core.content_end),
        ),
        RowDiffWinner::Erase(erase_col) => {
            let mut touched = if need_touched {
                scratch.runs_2.iter().map(|&(a, b)| a..b).collect()
            } else {
                Vec::new()
            };
            if need_touched && erase_col < core.last_end {
                touched.push(erase_col..core.last_end);
            }
            (
                touched,
                is_full_row_plan(&scratch.runs_2, Some(erase_col), core.content_end),
            )
        }
        RowDiffWinner::Sweep {
            runs,
            runs_len,
            erase,
        } => {
            let runs = &runs[..runs_len];
            let mut touched = if need_touched {
                runs.iter().map(|&(a, b)| a..b).collect()
            } else {
                Vec::new()
            };
            if need_touched {
                if let Some(erase_col) = erase.filter(|&col| col < core.last_end) {
                    touched.push(erase_col..core.last_end);
                }
            }
            (touched, is_full_row_plan(runs, erase, core.content_end))
        }
        RowDiffWinner::Shift => (
            if need_touched {
                std::iter::once(core.first_start..core.last_end).collect()
            } else {
                Vec::new()
            },
            core.first_start == 0 && core.last_end >= core.content_end,
        ),
    };

    Some(RowDiffPlan {
        bytes,
        pen: core.pen,
        touched,
        full_row,
    })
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
/// `HAS_EXT = false` specializes away all anchored-extension checks at compile
/// time when a session has no active prompt marks, inline graphics, or OSC 66 spans.
struct Tracked<'a, const HAS_EXT: bool> {
    term: &'a mut Term<Events>,
    extra: &'a mut Extra,
    events: &'a Events,
    has_overlay: bool,
    has_scroll_ext: bool,
}

impl<'a, const HAS_EXT: bool> Tracked<'a, HAS_EXT> {
    #[inline(always)]
    fn new(term: &'a mut Term<Events>, extra: &'a mut Extra, events: &'a Events) -> Self {
        let has_overlay = !extra.graphics.placements_empty() || !extra.sized_text.is_empty();
        let has_scroll_ext =
            has_overlay || !extra.prompt_marks.visible.is_empty() || !extra.prompt_marks.history.is_empty();
        Self { term, extra, events, has_overlay, has_scroll_ext }
    }

    #[inline(always)]
    fn refresh_ext_flags(&mut self) {
        self.has_overlay = !self.extra.graphics.placements_empty() || !self.extra.sized_text.is_empty();
        self.has_scroll_ext = self.has_overlay
            || !self.extra.prompt_marks.visible.is_empty()
            || !self.extra.prompt_marks.history.is_empty();
    }

    #[cold]
    #[inline(never)]
    fn on_cell_write_slow(&mut self) {
        let pt = self.term.grid().cursor.point;
        let row = pt.line.0.max(0) as usize;
        let col = pt.column.0;
        self.extra.graphics.on_cell_write(row, col);
        self.extra.sized_text.on_cell_write(row, col);
        self.refresh_ext_flags();
    }

    #[cold]
    #[inline(never)]
    fn on_wrap_scroll_slow(&mut self) {
        if self.term.mode().contains(TermMode::LINE_WRAP) && self.term.grid().cursor.input_needs_wrap {
            self.on_linefeed_slow();
        }
    }

    #[cold]
    #[inline(never)]
    fn on_linefeed_slow(&mut self) {
        let alt = self.term.mode().contains(TermMode::ALT_SCREEN);
        let row = self.term.grid().cursor.point.line.0.max(0) as usize;
        let (top, bottom) = self.extra.region;
        if row + 1 == bottom {
            self.extra.prompt_marks.on_scroll_up(top, bottom, 1, !alt);
            self.extra.graphics.on_scroll_up(top, bottom, 1);
            self.extra.sized_text.on_scroll_up(top, bottom, 1);
            self.refresh_ext_flags();
        }
    }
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
            PrivateMode::Named(NamedPrivateMode::SyncUpdate) | PrivateMode::Unknown(2026) => {
                self.extra.synchronized_active = on;
            }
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

    fn sync_alt_extensions(&mut self, was_alt: bool) {
        let now_alt = self.term.mode().contains(TermMode::ALT_SCREEN);
        if was_alt == now_alt {
            return;
        }
        let saved_marks = self.extra.saved_primary_marks.get_or_insert_with(PromptMarks::default);
        self.extra.prompt_marks.swap_screen(saved_marks, now_alt);
        let saved_sized = self.extra.saved_primary_sized.get_or_insert_with(SizedTextSpans::default);
        self.extra.sized_text.swap_screen(saved_sized, now_alt);
        if !now_alt {
            self.extra.saved_primary_marks = None;
            self.extra.saved_primary_sized = None;
        }
        self.extra.graphics.swap_placements(&mut self.extra.saved_primary_placements, now_alt);
        self.refresh_ext_flags();
    }
}

macro_rules! forward {
    ($( fn $name:ident(&mut self $(, $arg:ident: $ty:ty)*); )*) => {
        $( fn $name(&mut self $(, $arg: $ty)*) { self.term.$name($($arg),*) } )*
    };
}

impl<const HAS_EXT: bool> Handler for Tracked<'_, HAS_EXT> {
    forward! {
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
        fn bell(&mut self);
        fn substitute(&mut self);
        fn set_horizontal_tabstop(&mut self);
        fn erase_chars(&mut self, count: usize);
        fn delete_chars(&mut self, count: usize);
        fn move_backward_tabs(&mut self, count: u16);
        fn move_forward_tabs(&mut self, count: u16);
        fn save_cursor_position(&mut self);
        fn restore_cursor_position(&mut self);
        fn clear_tabs(&mut self, mode: TabulationClearMode);
        fn set_tabs(&mut self, interval: u16);
        fn terminal_attribute(&mut self, attr: ansi::Attr);
        fn set_mode(&mut self, mode: Mode);
        fn unset_mode(&mut self, mode: Mode);
        fn report_mode(&mut self, mode: Mode);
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

    #[inline(always)]
    fn input(&mut self, c: char) {
        if HAS_EXT {
            if self.has_scroll_ext {
                self.on_wrap_scroll_slow();
            }
            if self.has_overlay {
                self.on_cell_write_slow();
            }
        }
        self.term.input(c);
    }

    fn insert_blank_lines(&mut self, count: usize) {
        if HAS_EXT && self.has_scroll_ext {
            let row = self.term.grid().cursor.point.line.0.max(0) as usize;
            let (top, bottom) = self.extra.region;
            if row >= top && row < bottom {
                self.extra.prompt_marks.on_scroll_down(row, bottom, count);
                self.extra.graphics.on_scroll_down(row, bottom, count);
                self.extra.sized_text.on_scroll_down(row, bottom, count);
                self.refresh_ext_flags();
            }
        }
        self.term.insert_blank_lines(count);
    }

    fn delete_lines(&mut self, count: usize) {
        if HAS_EXT && self.has_scroll_ext {
            let row = self.term.grid().cursor.point.line.0.max(0) as usize;
            let (top, bottom) = self.extra.region;
            if row >= top && row < bottom {
                self.extra.prompt_marks.on_scroll_up(row, bottom, count, false);
                self.extra.graphics.on_scroll_up(row, bottom, count);
                self.extra.sized_text.on_scroll_up(row, bottom, count);
                self.refresh_ext_flags();
            }
        }
        self.term.delete_lines(count);
    }

    fn set_private_mode(&mut self, mode: PrivateMode) {
        let was_alt = self.term.mode().contains(TermMode::ALT_SCREEN);
        self.private_mode(&mode, true);
        // DECCOLM would clear the screen and the region; xterm ignores it by
        // default, and so did the user's terminal.
        if mode != PrivateMode::Named(NamedPrivateMode::ColumnMode) {
            self.term.set_private_mode(mode);
        }
        self.sync_alt_extensions(was_alt);
    }

    fn unset_private_mode(&mut self, mode: PrivateMode) {
        let was_alt = self.term.mode().contains(TermMode::ALT_SCREEN);
        self.private_mode(&mode, false);
        if mode != PrivateMode::Named(NamedPrivateMode::ColumnMode) {
            self.term.unset_private_mode(mode);
        }
        self.sync_alt_extensions(was_alt);
    }

    fn set_scrolling_region(&mut self, top: usize, bottom: Option<usize>) {
        let rows = self.term.screen_lines();
        let top = top.max(1);
        let end = bottom.unwrap_or(rows).min(rows);
        if top < end {
            self.extra.region = (top - 1, end);
            self.term.set_scrolling_region(top, Some(end));
        }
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
        let alt = self.term.mode().contains(TermMode::ALT_SCREEN);
        if (HAS_EXT && self.has_scroll_ext) || matches!(mode, ClearMode::Saved) {
            match mode {
                ClearMode::All => {
                    self.extra.prompt_marks.on_clear_screen();
                    self.extra.graphics.on_clear_screen();
                    self.extra.sized_text.on_clear_screen();
                    self.refresh_ext_flags();
                }
                ClearMode::Below => {
                    let row = self.term.grid().cursor.point.line.0.max(0) as usize;
                    let rows = self.term.screen_lines();
                    if row == 0 {
                        self.extra.prompt_marks.on_clear_screen();
                        self.extra.graphics.on_clear_screen();
                        self.extra.sized_text.on_clear_screen();
                    } else {
                        for r in row..rows {
                            self.extra.prompt_marks.on_clear_row(r);
                            self.extra.graphics.on_clear_row(r);
                            self.extra.sized_text.on_clear_row(r);
                        }
                    }
                    self.refresh_ext_flags();
                }
                ClearMode::Above => {
                    let row = self.term.grid().cursor.point.line.0.max(0) as usize;
                    for r in 0..=row {
                        self.extra.prompt_marks.on_clear_row(r);
                        self.extra.graphics.on_clear_row(r);
                        self.extra.sized_text.on_clear_row(r);
                    }
                    self.refresh_ext_flags();
                }
                ClearMode::Saved if !alt => {
                    self.extra.history_cleared = true;
                    self.extra.prompt_marks.on_clear_history();
                }
                _ => {}
            }
        }
        self.term.clear_screen(mode);
    }

    #[inline(always)]
    fn clear_line(&mut self, mode: LineClearMode) {
        if HAS_EXT && self.has_scroll_ext && matches!(mode, LineClearMode::All) {
            let row = self.term.grid().cursor.point.line.0.max(0) as usize;
            self.extra.prompt_marks.on_clear_row(row);
            self.extra.graphics.on_clear_row(row);
            self.extra.sized_text.on_clear_row(row);
            self.refresh_ext_flags();
        }
        self.term.clear_line(mode);
    }

    #[inline(always)]
    fn linefeed(&mut self) {
        if HAS_EXT && self.has_scroll_ext {
            self.on_linefeed_slow();
        }
        self.term.linefeed();
    }

    #[inline(always)]
    fn newline(&mut self) {
        if HAS_EXT && self.has_scroll_ext {
            self.on_linefeed_slow();
        }
        self.term.newline();
    }

    fn scroll_up(&mut self, count: usize) {
        if HAS_EXT && self.has_scroll_ext {
            let alt = self.term.mode().contains(TermMode::ALT_SCREEN);
            let (top, bottom) = self.extra.region;
            self.extra.prompt_marks.on_scroll_up(top, bottom, count, !alt);
            self.extra.graphics.on_scroll_up(top, bottom, count);
            self.extra.sized_text.on_scroll_up(top, bottom, count);
            self.refresh_ext_flags();
        }
        self.term.scroll_up(count);
    }

    fn scroll_down(&mut self, count: usize) {
        if HAS_EXT && self.has_scroll_ext {
            let (top, bottom) = self.extra.region;
            self.extra.prompt_marks.on_scroll_down(top, bottom, count);
            self.extra.graphics.on_scroll_down(top, bottom, count);
            self.extra.sized_text.on_scroll_down(top, bottom, count);
            self.refresh_ext_flags();
        }
        self.term.scroll_down(count);
    }

    fn reverse_index(&mut self) {
        if HAS_EXT && self.has_scroll_ext {
            let row = self.term.grid().cursor.point.line.0.max(0) as usize;
            let (top, bottom) = self.extra.region;
            if row == top {
                self.extra.prompt_marks.on_scroll_down(top, bottom, 1);
                self.extra.graphics.on_scroll_down(top, bottom, 1);
                self.extra.sized_text.on_scroll_down(top, bottom, 1);
                self.refresh_ext_flags();
            }
        }
        self.term.reverse_index();
    }

    /// Accurate `DECRQM` (`CSI ? <mode> $ p`) answers for modes managed by `rsh`
    /// that `alacritty_terminal` does not recognize natively (2026, 2027, 2031,
    /// 2048, 1007, 5, 1001, 1015, 1016).
    fn report_private_mode(&mut self, mode: PrivateMode) {
        let handled = match mode {
            PrivateMode::Named(NamedPrivateMode::SyncUpdate) | PrivateMode::Unknown(2026) => {
                Some((2026u16, if self.extra.synchronized_active { 1u8 } else { 2u8 }))
            }
            PrivateMode::Named(NamedPrivateMode::AlternateScroll) | PrivateMode::Unknown(1007) => {
                Some((1007u16, if self.extra.alternate_scroll { 1u8 } else { 2u8 }))
            }
            PrivateMode::Unknown(n @ (5 | 1001 | 1015 | 1016 | 2027 | 2031 | 2048)) => {
                Some((n, if self.extra.modes.contains(&n) { 1u8 } else { 2u8 }))
            }
            _ => None,
        };
        if let Some((num, status)) = handled {
            self.events.send_event(Event::PtyWrite(format!("\x1b[?{num};{status}$y")));
            return;
        }
        self.term.report_private_mode(mode);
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
        assert_eq!(t.kept.borrow().len(), 1000 - RECENT_HISTORY);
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

    #[test]
    fn partial_match_scroll_detects_changing_scrollbar_and_line_gutter() {
        // Distinct per-line payloads so in-place patching cannot beat scrolling.
        let sample_line = |id: usize| -> String {
            let words = [
                "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel",
                "india", "juliet", "kilo", "lima", "mike", "november", "oscar", "papa",
            ];
            let a = words[id % words.len()];
            let b = words[(id * 5 + 3) % words.len()];
            let c = words[(id * 7 + 11) % words.len()];
            format!("{id:03}:{a}-{b}/{c}_payload_{:04x}", id * 0x1357 + 0x42)
        };

        // Case A: right-edge scrollbar at col 59 moves while interior text scrolls up 2 rows.
        let mut prev = Terminal::with_size(60, 12);
        let mut cur = Terminal::with_size(60, 12);
        let draw_scrollbar = |term: &mut Terminal, offset: usize, thumb_start: usize| {
            let mut buf = String::from("\x1b[H\x1b[2J");
            let _ = write!(buf, "\x1b[1;1H=== HEADER BAR ===");
            for r in 1..11 {
                let bar = if (thumb_start..thumb_start + 3).contains(&r) { '█' } else { '│' };
                let body = sample_line(r + offset);
                let _ = write!(buf, "\x1b[{};1H{:<59}{bar}", r + 1, body);
            }
            let _ = write!(buf, "\x1b[12;1H=== FOOTER BAR ===");
            term.feed(buf.as_bytes());
        };
        draw_scrollbar(&mut prev, 0, 2);
        draw_scrollbar(&mut cur, 2, 4);

        let diff = cur.diff_from(&prev).expect("same size diff");
        let text = String::from_utf8_lossy(&diff);
        assert!(
            text.contains("\x1b[2;11r") && text.contains("\x1b[2S"),
            "expected partial-match scroll-up for scrollbar pane, got: {text:?}"
        );
        assert!(diff.len() < 320, "expected compact scrollbar scroll diff, got {} bytes", diff.len());
        prev.feed(&diff);
        assert!(cur.same_screen(&prev));

        // Case B: left relative line-number gutter (cols 0..6) changes while content scrolls down 1 row.
        let mut prev_g = Terminal::with_size(60, 12);
        let mut cur_g = Terminal::with_size(60, 12);
        let draw_gutter = |term: &mut Terminal, shift: usize| {
            let mut buf = String::from("\x1b[H\x1b[2J");
            for r in 0..12 {
                let rel = (r as isize - 5).unsigned_abs();
                let body = sample_line(r + shift + 20);
                let _ = write!(buf, "\x1b[{};1H{:>3} │ {body}", r + 1, rel + shift);
            }
            term.feed(buf.as_bytes());
        };
        draw_gutter(&mut prev_g, 1);
        draw_gutter(&mut cur_g, 0);

        let diff_g = cur_g.diff_from(&prev_g).expect("same size diff");
        let text_g = String::from_utf8_lossy(&diff_g);
        assert!(
            text_g.contains("\x1b[1T"),
            "expected partial-match scroll-down for line-number gutter, got: {text_g:?}"
        );
        prev_g.feed(&diff_g);
        assert!(cur_g.same_screen(&prev_g));

        // Case C: short rows occupying only cols 0..4 while col 59 changes on
        // EVERY row (so exact whole-row hashing finds nothing and all 4 sampled
        // interior columns are blank) must still pass the pre-filter and scroll
        // all 11 rows via partial profile (0, 2).
        let mut prev_s = Terminal::with_size(60, 12);
        let mut cur_s = Terminal::with_size(60, 12);
        let draw_short = |term: &mut Terminal, shift: usize, border: char| {
            let mut buf = String::from("\x1b[H\x1b[2J");
            for r in 0..12 {
                let _ = write!(
                    buf,
                    "\x1b[{};1H#{:03}\x1b[{};60H{border}",
                    r + 1,
                    r + shift,
                    r + 1
                );
            }
            term.feed(buf.as_bytes());
        };
        draw_short(&mut prev_s, 0, '│');
        draw_short(&mut cur_s, 1, '┃');
        let diff_s = cur_s.diff_from(&prev_s).expect("same size diff");
        let text_s = String::from_utf8_lossy(&diff_s);
        assert!(
            text_s.contains("\x1b[1S"),
            "expected partial-match scroll-up for short-prefix rows with all-changing right edge, got: {text_s:?}"
        );
        prev_s.feed(&diff_s);
        assert!(cur_s.same_screen(&prev_s));
    }

    #[test]
    fn multi_region_scroll_emits_independent_scroll_moves_in_one_frame() {
        let mut prev = Terminal::with_size(60, 24);
        let mut cur = Terminal::with_size(60, 24);
        let payload = |prefix: &str, id: usize| -> String {
            let tags = [
                "accept", "bind", "connect", "decode", "encode", "flush", "grant", "hash",
                "index", "join", "keep", "listen", "merge", "notify", "open", "probe",
            ];
            format!(
                "{prefix}[{id:03}] {} -> {} ({:#06x})",
                tags[id % tags.len()],
                tags[(id * 3 + 5) % tags.len()],
                id * 0x2468 + 0x11
            )
        };
        let render = |term: &mut Terminal, top_off: usize, bot_off: usize| {
            let mut buf = String::from("\x1b[H\x1b[2J");
            let _ = write!(buf, "\x1b[1;1H--- TOP PANE HEADER ---");
            for r in 1..=9 {
                let _ = write!(buf, "\x1b[{};1H{}", r + 1, payload("top", r + top_off));
            }
            let _ = write!(buf, "\x1b[11;1H=== MIDDLE DIVIDER ===");
            let _ = write!(buf, "\x1b[12;1H--- BOTTOM PANE HEADER ---");
            for r in 12..=21 {
                let _ = write!(buf, "\x1b[{};1H{}", r + 1, payload("bot", r + bot_off));
            }
            let _ = write!(buf, "\x1b[23;1H=== STATUS ===");
            let _ = write!(buf, "\x1b[24;1H> prompt");
            term.feed(buf.as_bytes());
        };
        render(&mut prev, 0, 2);
        render(&mut cur, 2, 1);

        let diff = cur.diff_from(&prev).expect("same size diff");
        let text = String::from_utf8_lossy(&diff);
        assert!(
            text.contains("\x1b[2;10r") && text.contains("\x1b[2S"),
            "expected top panel scroll-up, got: {text:?}"
        );
        assert!(
            text.contains("\x1b[13;22r") && text.contains("\x1b[1T"),
            "expected bottom panel scroll-down, got: {text:?}"
        );
        assert!(diff.len() < 320, "expected compact multi-region diff, got {} bytes", diff.len());
        prev.feed(&diff);
        assert!(cur.same_screen(&prev));
    }

    #[test]
    fn intra_row_ech_erases_long_interior_blank_run_safely() {
        let mut prev = Terminal::with_size(80, 4);
        let mut cur = Terminal::with_size(80, 4);
        // Row 0: OSC 8 link on LEFT ends before the 24-cell interior default-blank gap,
        // and the cell immediately before the gap changed so the active link must be
        // closed before emitting ECH.
        prev.feed(
            b"\x1b[1;1H\x1b]8;;https://example.com\x1b\\\x1b[32;44mLEFA\x1b[0m\x1b]8;;\x1b\\\x1b[31mXXXXXXXXXXXXXXXXXXXXXXXX\x1b[0mRIGHT",
        );
        cur.feed(
            b"\x1b[1;1H\x1b]8;;https://example.com\x1b\\\x1b[32;44mLEFT\x1b[0m\x1b]8;;\x1b\\                        RIGHT",
        );
        // Row 1: active colored background immediately precedes a 20-cell interior blank gap.
        prev.feed(b"\x1b[2;1H\x1b[41mAAAA\x1b[0mYYYYYYYYYYYYYYYYYYYYBBBB");
        cur.feed(b"\x1b[2;1H\x1b[41mAAAB\x1b[0m                    BBBB");

        let diff = cur.diff_from(&prev).expect("same size diff");
        let text = String::from_utf8_lossy(&diff);
        assert!(
            text.contains("\x1b[24X") && text.contains("\x1b[20X"),
            "expected ECH sequences for interior blank runs, got: {text:?}"
        );
        prev.feed(&diff);
        assert!(cur.same_screen(&prev));
    }

    #[test]
    fn intra_row_ich_and_dch_encode_insert_and_delete_shifts_safely() {
        // Case A: insertion near start of a long line -> ICH (`CSI n @`).
        let mut prev = Terminal::with_size(80, 4);
        let mut cur = Terminal::with_size(80, 4);
        let tail = "the_quick_brown_fox_jumps_over_the_lazy_dog_12345";
        prev.feed(format!("\x1b[1;1H$ {tail}").as_bytes());
        cur.feed(format!("\x1b[1;1H$ XY{tail}").as_bytes());
        let diff_ins = cur.diff_from(&prev).expect("same size diff");
        let text_ins = String::from_utf8_lossy(&diff_ins);
        assert!(
            text_ins.contains("\x1b[2@"),
            "expected ICH for intra-row insertion, got: {text_ins:?}"
        );
        assert!(diff_ins.len() < 90, "expected compact ICH diff, got {} bytes", diff_ins.len());
        prev.feed(&diff_ins);
        assert!(cur.same_screen(&prev));

        // Case B: deletion near start of a long line with a fixed right border -> DCH (`CSI n P`) + border patch.
        let mut prev_d = Terminal::with_size(70, 4);
        let mut cur_d = Terminal::with_size(70, 4);
        prev_d.feed(format!("\x1b[1;1H│ XY{tail}             │").as_bytes());
        cur_d.feed(format!("\x1b[1;1H│ {tail}               │").as_bytes());
        let diff_del = cur_d.diff_from(&prev_d).expect("same size diff");
        let text_del = String::from_utf8_lossy(&diff_del);
        assert!(
            text_del.contains("\x1b[2P"),
            "expected DCH for intra-row deletion, got: {text_del:?}"
        );
        prev_d.feed(&diff_del);
        assert!(cur_d.same_screen(&prev_d));

        // Case C: wide character in shifted tail must NOT emit ICH/DCH and must still round-trip.
        let mut prev_w = Terminal::with_size(80, 4);
        let mut cur_w = Terminal::with_size(80, 4);
        prev_w.feed(format!("\x1b[1;1H$ {tail}한글").as_bytes());
        cur_w.feed(format!("\x1b[1;1H$ XY{tail}한글").as_bytes());
        let diff_w = cur_w.diff_from(&prev_w).expect("same size diff");
        let text_w = String::from_utf8_lossy(&diff_w);
        assert!(
            !text_w.contains('@') && !text_w.contains('P'),
            "wide-char tail must skip ICH/DCH, got: {text_w:?}"
        );
        prev_w.feed(&diff_w);
        assert!(cur_w.same_screen(&prev_w));

        // Case D: OSC 8 hyperlink in shifted tail must NOT emit ICH/DCH and must still round-trip.
        let mut prev_h = Terminal::with_size(80, 4);
        let mut cur_h = Terminal::with_size(80, 4);
        prev_h.feed(format!("\x1b[1;1H$ {tail}\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\").as_bytes());
        cur_h.feed(format!("\x1b[1;1H$ XY{tail}\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\").as_bytes());
        let diff_h = cur_h.diff_from(&prev_h).expect("same size diff");
        let text_h = String::from_utf8_lossy(&diff_h);
        assert!(
            !text_h.contains('@') && !text_h.contains('P'),
            "OSC 8 hyperlink tail must skip ICH/DCH, got: {text_h:?}"
        );
        prev_h.feed(&diff_h);
        assert!(cur_h.same_screen(&prev_h));

        // Case E: repeated progress bar growth/shrink with changing frame prefix
        // must round-trip cleanly without false-triggering ICH/DCH.
        let mut prev_bar = Terminal::with_size(100, 4);
        let mut cur_bar = Terminal::with_size(100, 4);
        prev_bar.feed(format!("\x1b[1;1H000010 server-001  cpu  40%  {:<47}   OK   req    170", "█".repeat(18)).as_bytes());
        cur_bar.feed(format!("\x1b[1;1H000011 server-001  cpu  48%  {:<47}   OK   req    187", "█".repeat(22)).as_bytes());
        let diff_bar = cur_bar.diff_from(&prev_bar).expect("same size diff");
        let text_bar = String::from_utf8_lossy(&diff_bar);
        assert!(
            !text_bar.contains('@') && !text_bar.contains('P'),
            "progress bar resize must not emit ICH/DCH, got: {text_bar:?}"
        );
        prev_bar.feed(&diff_bar);
        assert!(cur_bar.same_screen(&prev_bar));

        // Case F: repeated leading characters ("00:01:23" -> "100:01:23" and back)
        // must still trigger ICH/DCH via the multi-probe pre-filter.
        let mut prev_rep = Terminal::with_size(80, 4);
        let mut cur_rep = Terminal::with_size(80, 4);
        prev_rep.feed(b"\x1b[1;1H00:01:23 the_quick_brown_fox_jumps_over_the_lazy_dog");
        cur_rep.feed(b"\x1b[1;1H100:01:23 the_quick_brown_fox_jumps_over_the_lazy_dog");
        let diff_rep_ins = cur_rep.diff_from(&prev_rep).expect("same size diff");
        let text_rep_ins = String::from_utf8_lossy(&diff_rep_ins);
        assert!(
            text_rep_ins.contains("\x1b[@") || text_rep_ins.contains("\x1b[1@"),
            "expected ICH for repeated-prefix insert, got: {text_rep_ins:?}"
        );
        let diff_rep_del = prev_rep.diff_from(&cur_rep).expect("same size diff");
        let text_rep_del = String::from_utf8_lossy(&diff_rep_del);
        assert!(
            text_rep_del.contains("\x1b[P") || text_rep_del.contains("\x1b[1P"),
            "expected DCH for repeated-prefix delete, got: {text_rep_del:?}"
        );
        prev_rep.feed(&diff_rep_ins);
        assert!(cur_rep.same_screen(&prev_rep));

        // Case G: overwritten prefix before a shifted tail ("99 items..." -> "100 items...")
        // must still trigger ICH via the multi-probe pre-filter.
        let mut prev_ow = Terminal::with_size(80, 4);
        let mut cur_ow = Terminal::with_size(80, 4);
        prev_ow.feed(b"\x1b[1;1H99 items remaining in the build queue for release");
        cur_ow.feed(b"\x1b[1;1H100 items remaining in the build queue for release");
        let diff_ow = cur_ow.diff_from(&prev_ow).expect("same size diff");
        let text_ow = String::from_utf8_lossy(&diff_ow);
        assert!(
            text_ow.contains("\x1b[@") || text_ow.contains("\x1b[1@"),
            "expected ICH for overwritten-prefix shift, got: {text_ow:?}"
        );
        prev_ow.feed(&diff_ow);
        assert!(cur_ow.same_screen(&prev_ow));
    }

    #[test]
    fn screen_snapshot_render_0_preserves_origin_cursor_and_pending_wrap() {
        // Case A: DECOM (ORIGIN) inside a non-zero scroll region must not double-offset cursor row.
        let mut origin_term = Terminal::with_size(40, 10);
        origin_term.feed(b"\x1b[3;8r\x1b[?6h\x1b[2;5Hhello");
        let snap = ScreenSnapshot::from_live(&origin_term);
        let mut restored = Terminal::with_size(40, 10);
        restored.feed(&snap.render_0());
        assert_eq!(restored.cursor(), origin_term.cursor());
        assert!(origin_term.same_screen(&restored));

        // Case B: pending_wrap at the right edge is preserved across render_0 handoff.
        let mut wrap_term = Terminal::with_size(10, 4);
        wrap_term.feed(b"0123456789");
        assert!(wrap_term.term.borrow().grid().cursor.input_needs_wrap);
        let wrap_snap = ScreenSnapshot::from_live(&wrap_term);
        let mut wrap_restored = Terminal::with_size(10, 4);
        wrap_restored.feed(&wrap_snap.render_0());
        assert!(wrap_restored.term.borrow().grid().cursor.input_needs_wrap);
        assert_eq!(wrap_restored.cursor(), wrap_term.cursor());
        assert!(wrap_term.same_screen(&wrap_restored));
    }

    #[test]
    fn row_hash_cache_matches_full_hash_across_edits_scrolls_alt_screen_and_resize() {
        let mut term = Terminal::with_history(40, 8, 50);
        let assert_cache_matches = |t: &Terminal, label: &str| {
            let mut inner = t.term.borrow_mut();
            t.sync_row_hashes(&mut inner);
            let cache = t.hash_cache.borrow();
            let off = t.effective_view_offset(&inner) as i32;
            let rows = inner.screen_lines();
            let cols = inner.columns();
            assert_eq!(cache.hashes.len(), rows, "{label}: len mismatch");
            for r in 0..rows {
                let expected = hash_row(&inner.grid()[Line(r as i32 - off)], cols);
                assert_eq!(cache.hashes[r], expected, "{label}: row {r} hash mismatch");
            }
        };

        for i in 0..16 {
            term.feed(format!("line {i:02} payload\r\n").as_bytes());
        }
        assert_cache_matches(&term, "after history fill");

        // Partial single-row edit
        term.feed(b"\x1b[3;5HPATCH");
        assert_cache_matches(&term, "after partial edit");

        // Scroll back into history
        term.scroll_display(4);
        assert_cache_matches(&term, "after scroll_display(4)");

        // Scroll back to live
        term.scroll_display(-4);
        assert_cache_matches(&term, "after scroll back to bottom");

        // Enter alt screen, draw, leave alt screen
        term.feed(b"\x1b[?1049h\x1b[2;2HALT CONTENT");
        assert_cache_matches(&term, "in alt screen");
        term.feed(b"\x1b[?1049l");
        assert_cache_matches(&term, "after leaving alt screen");

        // Resize + trim
        term.resize(50, 10);
        assert_cache_matches(&term, "after resize");
        term.trim();
        assert_cache_matches(&term, "after trim");
    }

    #[test]
    fn screen_snapshot_diff_matches_terminal_shadow_across_live_and_scrolled_views() {
        let mut server = Terminal::with_history(60, 10, 100);
        let mut tty = Terminal::with_size(60, 10);
        let mut scratch = DiffScratch::default();

        for i in 0..25 {
            server.feed(format!("entry {i:02}: steady line content\r\n").as_bytes());
        }
        let initial = server.render(0);
        tty.feed(&initial);
        let mut snap = ScreenSnapshot::from_live(&server);
        assert!(server.same_screen(&tty));

        // Live incremental update with scroll
        server.feed(b"entry 25: new line\r\nentry 26: another\r\n");
        let diff = server
            .diff_from_snapshot(&snap, &mut scratch)
            .expect("live snapshot diff");
        assert!(snap.verify_diff_live(&server, &diff));
        tty.feed(&diff);
        snap.update_live(&server);
        assert!(server.same_screen(&tty));

        // Scrolled-back view diff
        server.scroll_display(8);
        let diff_scroll = server
            .diff_view_from_snapshot(&snap, &mut scratch)
            .expect("scrolled snapshot diff");
        assert!(snap.verify_diff_view(&server, &diff_scroll));
        tty.feed(&diff_scroll);
        snap.update_display_view(&server);
        assert!(server.same_display_view(&tty));
        assert!(snap.same_display_view_of(&server));

        // Scroll back to bottom + clear to single prompt (exercises ED candidate)
        server.scroll_display(-8);
        server.feed(b"\x1b[H\x1b[2J$ ");
        let diff_clear = server
            .diff_from_snapshot(&snap, &mut scratch)
            .expect("clear snapshot diff");
        assert!(
            String::from_utf8_lossy(&diff_clear).contains("\x1b[H\x1b[J"),
            "expected ED clear in snapshot diff"
        );
        assert!(snap.verify_diff_live(&server, &diff_clear));
        tty.feed(&diff_clear);
        snap.update_live(&server);
        assert!(server.same_screen(&tty));

        // Also verify ED clear works inside scrolled `diff_view_from_snapshot`.
        let mut s2 = Terminal::with_history(60, 10, 50);
        for _ in 0..25 {
            s2.feed(b"\r\n");
        }
        for i in 0..10 {
            s2.feed(format!("\x1b[{};1Hbusy row {i:02} full of content", i + 1).as_bytes());
        }
        let mut tty2 = Terminal::with_size(60, 10);
        tty2.feed(&s2.render(0));
        let mut snap2 = ScreenSnapshot::from_live(&s2);
        s2.scroll_display(10);
        let diff_view_clear = s2
            .diff_view_from_snapshot(&snap2, &mut scratch)
            .expect("view clear diff");
        assert!(
            String::from_utf8_lossy(&diff_view_clear).contains("\x1b[H\x1b[J"),
            "expected ED clear in diff_view_from_snapshot"
        );
        assert!(snap2.verify_diff_view(&s2, &diff_view_clear));
        tty2.feed(&diff_view_clear);
        snap2.update_display_view(&s2);
        assert!(s2.same_display_view(&tty2));
    }

    #[test]
    fn deep_scrollback_50k_lines_bounded_hot_ring_and_o_rows_virtual_scroll() {
        let mut t = Terminal::with_size(80, 10);
        assert_eq!(t.history_limit(), DEFAULT_SCROLLBACK_LIMIT);
        let mut burst = String::with_capacity(55_000 * 32);
        for i in 1..=55_000 {
            let _ = write!(burst, "\x1b[3{}mL{i:05}\x1b[0m payload-{i}\r\n", (i % 7) + 1);
        }
        t.feed(burst.as_bytes());
        assert_eq!(t.scrollback_len(), DEFAULT_SCROLLBACK_LIMIT);
        // Alacritty's hot grid stays strictly bounded below HOT_HISTORY_CAP during the entire burst.
        assert!(
            t.term.borrow().grid().history_size() <= HOT_HISTORY_CAP,
            "hot grid must remain bounded: {}",
            t.term.borrow().grid().history_size()
        );
        // Oldest retained line is 55_000 - 9 (live screen rows above bottom) - 50_000 + 1 = 4992.
        let oldest = 55_000 - 9 - DEFAULT_SCROLLBACK_LIMIT + 1;
        assert!(t.scrollback_line(0).starts_with(&format!("L{oldest:05} payload-{oldest}")));
        let newest = 55_000 - 9;
        assert!(t.scrollback_line(DEFAULT_SCROLLBACK_LIMIT - 1).starts_with(&format!("L{newest:05} payload-{newest}")));

        // Trim compacts hot grid down to RECENT_HISTORY without losing any of the 50,000 lines.
        assert!(t.trim());
        assert_eq!(t.term.borrow().grid().history_size(), RECENT_HISTORY);
        assert_eq!(t.scrollback_len(), DEFAULT_SCROLLBACK_LIMIT);

        // Scroll to the very top (50,000 lines back), middle (25,000), and boundary straddling kept/hot.
        let mut scratch = DiffScratch::default();
        let mut client = Terminal::with_history(80, 10, 0);
        client.feed(&t.render(0));
        let mut snap = ScreenSnapshot::from_live(&t);

        for target in [DEFAULT_SCROLLBACK_LIMIT, 25_000, RECENT_HISTORY + 4, RECENT_HISTORY, 0] {
            let delta = target as i32 - t.display_offset() as i32;
            t.scroll_display(delta);
            assert_eq!(t.display_offset(), target);
            // Hot ring MUST NOT unpack kept lines when scrolling deep!
            assert_eq!(t.term.borrow().grid().history_size(), RECENT_HISTORY);
            let diff = t.diff_view_from_snapshot(&snap, &mut scratch).expect("deep scroll diff");
            assert!(snap.verify_diff_view(&t, &diff), "oracle mismatch at offset {target}");
            client.feed(&diff);
            snap.update_display_view(&t);
            assert!(t.same_display_view(&client));
            assert!(snap.same_display_view_of(&t));
            if target > 0 {
                let expected_top = newest - target + 1;
                assert!(
                    client.screen_line(0).starts_with(&format!("L{expected_top:05} payload-{expected_top}")),
                    "offset {target}: got {:?}",
                    client.screen_line(0)
                );
            }
        }
    }

    #[test]
    fn lazy_full_history_reflow_preserves_wrapped_lines_wide_chars_and_links() {
        let mut t = Terminal::with_history(40, 8, 5000);
        // Emit a soft-wrapped 60-char logical line, a wide CJK line, a hyperlinked line, and filler to spill into `kept`.
        t.feed(b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ\r\n");
        t.feed("한글텍스트reflow테스트가나다라마바사아자차카타파하\r\n".as_bytes());
        t.feed(b"\x1b]8;;https://example.com\x1b\\\x1b[32mlink-text-across-wrap-boundary-1234567890\x1b[0m\x1b]8;;\x1b\\\r\n");
        for i in 0..2000 {
            t.feed(format!("filler-{i:04}\r\n").as_bytes());
        }
        assert!(t.trim());
        assert_eq!(t.kept.borrow().cols, 40);

        // Resize to 80 cols: reflow MUST be lazy (kept_cols still 40 right after resize!).
        t.resize(80, 8);
        assert_eq!(t.kept.borrow().cols, 40, "resize must not eagerly reflow kept");

        // Accessing scrollback triggers lazy reflow to 80 cols, unwrapping the 60-char logical line back into 1 row!
        assert_eq!(t.scrollback_line(0), "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ");
        assert_eq!(t.kept.borrow().cols, 80);
        assert_eq!(t.scrollback_line(1), "한글텍스트reflow테스트가나다라마바사아자차카타파하");
        assert_eq!(t.scrollback_line(2), "link-text-across-wrap-boundary-1234567890");

        // Narrow to 20 cols and scroll to top: verify zero truncation and preserved hyperlink & color.
        t.resize(20, 8);
        t.scroll_display(i32::MAX / 2);
        let top_rows: Vec<String> = t.display_rows().iter().map(|r| drawn_text(&String::from_utf8_lossy(r))).collect();
        let joined = format!("{}{}{}{}", top_rows[0], top_rows[1], top_rows[2], top_rows[3]);
        assert_eq!(
            joined,
            "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ",
            "narrow reflow must not truncate wrapped logical line: {top_rows:?}"
        );
        // Widen back to 80 cols and verify full unwrap + OSC 8 hyperlink survived round-trip!
        t.resize(80, 8);
        t.scroll_display(i32::MAX / 2);
        let wide_rows = t.display_rows();
        assert_eq!(drawn_text(&String::from_utf8_lossy(&wide_rows[0])), "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ");
        assert_eq!(drawn_text(&String::from_utf8_lossy(&wide_rows[1])), "한글텍스트reflow테스트가나다라마바사아자차카타파하");
        let link_row_ansi = String::from_utf8_lossy(&wide_rows[2]);
        assert!(link_row_ansi.contains("https://example.com"), "OSC 8 hyperlink must survive reflow: {link_row_ansi:?}");
        assert_eq!(drawn_text(&link_row_ansi), "link-text-across-wrap-boundary-1234567890");
    }

    #[test]
    fn anchored_scroll_stays_pinned_across_spills_into_kept() {
        let mut t = Terminal::with_history(60, 8, 10_000);
        for i in 1..=2000 {
            t.feed(format!("anchor-{i:05}\r\n").as_bytes());
        }
        // Scroll 1500 lines back (deep inside `kept`).
        t.scroll_display(1500);
        let pinned_before = t.display_rows();
        let pinned_top = drawn_text(&String::from_utf8_lossy(&pinned_before[0]));

        // Stream 2500 more lines while scrolled (forces multiple spills from hot ring into `kept`).
        for i in 2001..=4500 {
            t.feed(format!("anchor-{i:05}\r\n").as_bytes());
        }
        assert_eq!(t.display_offset(), 1500 + 2500);
        let pinned_after = t.display_rows();
        let pinned_top_after = drawn_text(&String::from_utf8_lossy(&pinned_after[0]));
        assert_eq!(pinned_top_after, pinned_top, "scrolled view must stay pinned across spills");
    }

    #[test]
    fn rshup6_handoff_preserves_compacted_kept_history_and_wrapped_flags() {
        let mut src = Terminal::with_history(40, 8, 12_345);
        src.feed(b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ\r\n");
        for i in 1..=4000 {
            src.feed(format!("handoff-{i:04}\r\n").as_bytes());
        }
        assert!(src.trim());
        let expected_len = src.scrollback_len();
        assert!(expected_len > 3900);

        let rendered_hot = src.render_for_handoff();
        let mut w = Writer::new();
        src.save_ext_state(&mut w);
        let ext_blob = w.finish();

        let mut dst = Terminal::with_size(40, 8);
        dst.feed(&rendered_hot);
        let mut r = Reader::new(&ext_blob);
        dst.load_ext_state(&mut r).expect("load_ext_state");
        assert!(r.rest().is_empty());

        assert_eq!(dst.history_limit(), 12_345);
        assert_eq!(
            (dst.kept.borrow().len(), dst.term.borrow().grid().history_size()),
            (src.kept.borrow().len(), src.term.borrow().grid().history_size()),
            "kept/hot counts must match after handoff"
        );
        assert_eq!(dst.scrollback_len(), expected_len);
        assert_eq!(dst.scrollback_line(expected_len - 1), src.scrollback_line(expected_len - 1));
        // Widening dst proves `wrapped` flags survived handoff!
        dst.resize(80, 8);
        assert_eq!(dst.scrollback_line(0), "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ");
    }

    #[test]
    fn reviewer_regressions_reflow_clamp_small_ring_anchor_and_alt_handoff() {
        // 1. Widening a scrolled terminal before lazy reflow must never panic in diff/same_display_view.
        let mut t = Terminal::with_history(20, 8, 5000);
        for i in 0..800 {
            t.feed(format!("wide-wrapped-line-{i:04}-0123456789abcdef\r\n").as_bytes());
        }
        assert!(t.trim());
        t.scroll_display(1500);
        let pre_off = t.display_offset();
        assert!(pre_off > 1000);
        t.resize(80, 8);
        let mut client = Terminal::with_history(80, 8, 0);
        client.feed(&t.render(0));
        let snap = ScreenSnapshot::from_live(&client);
        let mut scratch = DiffScratch::default();
        let diff = t.diff_view_from_snapshot(&snap, &mut scratch).expect("diff after widen");
        client.feed(&diff);
        assert!(t.same_display_view(&client));
        assert!(t.display_offset() <= t.scrollback_len());

        // 2. Anchored scroll with history_limit <= HOT_HISTORY_CAP when hot ring is full.
        let mut small = Terminal::with_history(40, 6, 100);
        for i in 1..=200 {
            small.feed(format!("small-{i:04}\r\n").as_bytes());
        }
        assert_eq!(small.scrollback_len(), 100);
        small.scroll_display(40);
        let pinned = drawn_text(&String::from_utf8_lossy(&small.display_rows()[0]));
        small.feed(b"small-0201\r\nsmall-0202\r\nsmall-0203\r\n");
        assert_eq!(small.display_offset(), 43);
        assert_eq!(drawn_text(&String::from_utf8_lossy(&small.display_rows()[0])), pinned);

        // 3. RSHUP6 handoff when src has 1024..=2048 unspilled hot lines AND when on ALT_SCREEN.
        let mut mid = Terminal::with_history(40, 8, 1500);
        for i in 1..=1400 {
            mid.feed(format!("mid-{i:04}\r\n").as_bytes());
        }
        assert_eq!(mid.kept.borrow().len(), 0);
        let mid_expected = mid.scrollback_len();
        let mid_hot = mid.render_for_handoff();
        let mut w = Writer::new();
        mid.save_ext_state(&mut w);
        let mid_ext = w.finish();
        let mut mid_dst = Terminal::with_history(40, 8, HOT_HISTORY_CAP);
        mid_dst.feed(&mid_hot);
        let mut r = Reader::new(&mid_ext);
        mid_dst.load_ext_state(&mut r).expect("load mid");
        assert_eq!(mid_dst.scrollback_len(), mid_expected);
        assert_eq!(mid_dst.scrollback_line(0), mid.scrollback_line(0));

        // ALT_SCREEN handoff must update primary grid's history limit, not alt grid's.
        let mut alt = Terminal::with_history(40, 8, 5000);
        for i in 1..=200 {
            alt.feed(format!("prim-{i:04}\r\n").as_bytes());
        }
        alt.feed(b"\x1b[?1049hALT-SCREEN\r\n");
        let alt_hot = alt.render_for_handoff();
        let mut w2 = Writer::new();
        alt.save_ext_state(&mut w2);
        let alt_ext = w2.finish();
        let mut alt_dst = Terminal::with_history(40, 8, HOT_HISTORY_CAP);
        alt_dst.feed(&alt_hot);
        let mut r2 = Reader::new(&alt_ext);
        alt_dst.load_ext_state(&mut r2).expect("load alt");
        assert!(alt_dst.alt_screen());
        assert_eq!(alt_dst.term.borrow().grid().history_size(), 0);
        alt_dst.feed(b"\x1b[?1049l");
        assert_eq!(alt_dst.scrollback_len(), 193);

        // 4. Single long soft-wrapped logical line (> HOT_HISTORY_CAP rows at narrow width) survives reflow.
        let mut long = Terminal::with_history(80, 6, 5000);
        let payload = "A".repeat(4000) + "Z\r\n";
        long.feed(payload.as_bytes());
        for i in 0..300 {
            long.feed(format!("pad-{i}\r\n").as_bytes());
        }
        assert!(long.trim());
        long.resize(2, 6);
        // 4001 chars at width 2 = 2001 wrapped rows (plus 300 pad rows).
        assert!(long.scrollback_len() >= 2200, "long wrapped line must not lose rows: {}", long.scrollback_len());
        long.resize(80, 6);
        assert!(long.scrollback_line(50).starts_with('Z'), "trailing marker Z must survive >2048-row reflow");
    }

    /// Formal finite-domain proof of the row-hash / cell-equality contract:
    /// For ALL pairs `(a, b)` over representative chars, spacer/wrap/style flags,
    /// NamedColor variants (including >= 16 like DimForeground/BrightForeground),
    /// and extra fields (`underline_color`, `zerowidth`), `same_cell(a, b) => hash(a) == hash(b)`.
    #[test]
    fn proof_same_cell_implies_same_hash_exhaustive() {
        use alacritty_terminal::vte::ansi::NamedColor;
        use std::hash::Hasher;

        let chars = [' ', '\t', 'a', '한'];
        let flags_list = [
            Flags::empty(),
            Flags::WRAPLINE,
            Flags::LEADING_WIDE_CHAR_SPACER,
            Flags::WIDE_CHAR_SPACER,
            Flags::BOLD,
            Flags::INVERSE,
            Flags::LEADING_WIDE_CHAR_SPACER | Flags::WRAPLINE,
        ];
        let colors = [
            AnsiColor::Named(NamedColor::Foreground),
            AnsiColor::Named(NamedColor::Background),
            AnsiColor::Named(NamedColor::BrightForeground),
            AnsiColor::Named(NamedColor::DimForeground),
            AnsiColor::Named(NamedColor::Red),
            AnsiColor::Indexed(42),
            AnsiColor::Spec(Rgb { r: 1, g: 2, b: 3 }),
        ];

        let mut cells = Vec::new();
        for &c in &chars {
            for &flags in &flags_list {
                for &fg in &colors {
                    for &bg in &[colors[1], colors[3], colors[4]] {
                        let mut cell = GridCell { c, fg, bg, flags, extra: None };
                        cells.push(cell.clone());
                        // Also test `extra.is_some()` with default-mapped underline color
                        cell.set_underline_color(Some(AnsiColor::Named(NamedColor::Foreground)));
                        cells.push(cell);
                    }
                }
            }
        }

        let hash_one = |cell: &GridCell| -> u64 {
            let mut h = RowHasher(0);
            hash_cell_into(&mut h, cell);
            h.finish()
        };

        let hashes: Vec<u64> = cells.iter().map(hash_one).collect();
        for i in 0..cells.len() {
            for j in i..cells.len() {
                if same_cell(&cells[i], &cells[j]) {
                    assert_eq!(
                        hashes[i], hashes[j],
                        "HASH/EQ INVARIANT VIOLATED: same_cell == true but hashes differ:\n  a={:?}\n  b={:?}",
                        cells[i], cells[j]
                    );
                }
            }
        }
    }

    /// Formal upper-bound proof for `SgrBuf` fixed 96-byte capacity:
    /// worst-case SGR (all flags + underline style + 24-bit RGB fg, bg, underline color).
    #[test]
    fn proof_sgr_buf_worst_case_fits_capacity() {
        let worst = Attr {
            fg: Color::Rgb(255, 255, 255),
            bg: Color::Rgb(255, 255, 255),
            underline_color: Color::Rgb(255, 255, 255),
            flags: BOLD | DIM | ITALIC | REVERSE | HIDDEN | STRIKE | (5 << UNDERLINE_SHIFT),
        };
        let sgr = format_sgr_full(&worst);
        assert!(sgr.as_str().len() <= 96, "SgrBuf exceeded capacity: {}", sgr.as_str().len());
        assert!(sgr.as_str().len() <= 80, "unexpected worst-case SGR length: {}", sgr.as_str().len());
    }
}

/// The virtual terminal's primary device attributes answer (to DA1 and
/// DECID). `Effects` passes both to the real terminal as DA1, in order with
/// the queries before them; the client hands this back in place of its
/// answer, so programs still see the virtual terminal's capabilities.
pub(crate) const LOCAL_DA1: &str = "\x1b[?6c";

/// Returns true if `reply` is `alacritty_terminal`'s static secondary DA2 reply
/// (`\x1b[>0;...c`), which is suppressed when `Effects` forwards DA2 to the real terminal.
pub(crate) fn is_local_da2_reply(reply: &str) -> bool {
    reply.starts_with("\x1b[>0;") && reply.ends_with('c')
}

#[derive(Default)]
pub(crate) struct Effects {
    pub bytes: Vec<u8>,
    /// Managed server views carry titles in their screen diff and forward
    /// physical size queries for the client to answer with real cell sizes.
    pub suppress_titles: bool,
    pub relay_size_queries: bool,
    pub icon_title: Option<Vec<u8>>,
    dcs_buf: Vec<u8>,
    dcs_overflow: bool,
}

impl Effects {
    pub(crate) fn managed() -> Self {
        Self { suppress_titles: true, relay_size_queries: true, ..Self::default() }
    }
}

impl Perform for Effects {
    fn execute(&mut self, byte: u8) {
        if byte == 7 {
            self.bytes.push(byte);
        }
    }

    fn hook(&mut self, params: &Params, intermediates: &[u8], ignore: bool, action: char) {
        self.dcs_buf.clear();
        self.dcs_overflow = ignore;
        if ignore {
            return;
        }
        self.dcs_buf.extend_from_slice(b"\x1bP");
        for (idx, param) in params.iter().enumerate() {
            if idx > 0 {
                self.dcs_buf.push(b';');
            }
            for (sub, val) in param.iter().enumerate() {
                if sub > 0 {
                    self.dcs_buf.push(b':');
                }
                if *val != 0 || params.len() > 1 {
                    let _ = write!(self.dcs_buf_str(), "{val}");
                }
            }
        }
        self.dcs_buf.extend_from_slice(intermediates);
        let mut ch_buf = [0u8; 4];
        self.dcs_buf.extend_from_slice(action.encode_utf8(&mut ch_buf).as_bytes());
    }

    fn put(&mut self, byte: u8) {
        if self.dcs_overflow {
            return;
        }
        if self.dcs_buf.len() >= MAX_DCS_EFFECT {
            self.dcs_buf.clear();
            self.dcs_overflow = true;
            return;
        }
        self.dcs_buf.push(byte);
    }

    fn unhook(&mut self) {
        if !self.dcs_overflow && !self.dcs_buf.is_empty() {
            self.bytes.extend_from_slice(&self.dcs_buf);
            self.bytes.extend_from_slice(b"\x1b\\");
        }
        self.dcs_buf.clear();
        self.dcs_overflow = false;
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
        // Secondary/tertiary DA (`CSI > c` / `CSI = c`) and XTVERSION (`CSI > 0 q`)
        // forward to the real terminal so modern TUI apps see host capabilities.
        if action == 'c' && matches!(intermediates, b">" | b"=") && params.iter().next().is_none_or(|p| p.first() == Some(&0)) {
            self.bytes.extend_from_slice(b"\x1b[");
            self.bytes.extend_from_slice(intermediates);
            self.bytes.push(b'c');
            return;
        }
        if action == 'q' && intermediates == b">" && params.iter().next().is_none_or(|p| p.first() == Some(&0)) {
            self.bytes.extend_from_slice(b"\x1b[>0q");
            return;
        }
        // Color scheme query (`CSI ? 996 n`, paired with Mode 2031).
        if action == 'n' && intermediates == b"?" && params.iter().next().is_some_and(|p| p == [996]) {
            self.bytes.extend_from_slice(b"\x1b[?996n");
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

impl Effects {
    fn dcs_buf_str(&mut self) -> EffectsBufWriter<'_> {
        EffectsBufWriter(&mut self.dcs_buf)
    }
}

struct EffectsBufWriter<'a>(&'a mut Vec<u8>);

impl std::fmt::Write for EffectsBufWriter<'_> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.0.extend_from_slice(s.as_bytes());
        Ok(())
    }
}
