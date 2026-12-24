//! Local terminal host for ordinary sessions. The remote grid and its
//! history never contain the header; the physical terminal stays in its
//! alternate screen while the header overlays the first body row.
use super::{next_unit, Unit, PARTIAL_WAIT};
use crate::proto::{ScrollRequest, ScrollStatus};
use crate::terminal::{
    find_scroll_moves, find_split_scroll_moves, is_local_da2_reply, plan_row_diff_into_bytes,
    plan_row_diff_with, restore_row_tail, same_row_cells, Attr, DiffScratch, Effects, RowDiffPlan,
    RowSnapshot, Terminal, LOCAL_DA1,
};
use crate::terminal_ext::{parse_decrpm, SideState};
use alacritty_terminal::event::{Event, WindowSize};
use alacritty_terminal::grid::Row;
use alacritty_terminal::index::Column;
use alacritty_terminal::term::cell::Cell as GridCell;
use alacritty_terminal::vte::Parser;
#[cfg(test)]
use std::fmt::Write as _;
use std::time::Instant;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowUpdate {
    Unchanged,
    Moved,
    Partial,
    Redrawn,
}

impl RowUpdate {
    pub(crate) const fn background(self) -> (u8, u8, u8) {
        match self {
            Self::Unchanged => (26, 26, 28),
            Self::Moved => (24, 34, 27),
            Self::Partial => (36, 32, 23),
            Self::Redrawn => (38, 25, 27),
        }
    }
}

struct ShiftBlock {
    control: Vec<u8>,
    top: usize,
    bottom: usize,
    moved: std::ops::Range<usize>,
    exposed: std::ops::Range<usize>,
    plans: Vec<Option<RowDiffPlan>>,
}

struct CachedBlock {
    top: usize,
    bottom: usize,
    plans: Vec<Option<RowDiffPlan>>,
}

struct ShiftResult {
    accepted: Vec<ShiftBlock>,
    /// In-place plans computed while evaluating rejected scroll candidates so
    /// `draw_into` reuses them without running `plan_row_diff_into_bytes` again.
    rejected: Vec<CachedBlock>,
}

pub(super) struct Viewport {
    terminal: Terminal,
    pub request: ScrollRequest,
    offset: usize,
    shown: ScrollStatus,
    scrolling: bool,
    parser: Parser,
    effects: Effects,
    rows: Vec<RowSnapshot>,
    inspecting: bool,
    inspect_painted: Vec<Option<RowUpdate>>,
    pub badge: String,
    pub armed: bool,
    pub alert_active: bool,
    pub dirty: bool,
    pub interactive: bool,
    pub scroll_until: Option<Instant>,
    pub partial_expired: bool,
    drawn_badge: Option<(usize, String, bool)>,
    started: bool,
    partial: Vec<u8>,
    partial_since: Option<Instant>,
    pasting: bool,
    pub replies: Vec<u8>,
    cell_size: (u16, u16),
    cell_size_requested: bool,
    pixel_mouse: bool,
    last_modes: Option<crate::terminal::DisplayModesKey>,
    diff_scratch: DiffScratch,
    /// True for ordinary managed sessions (`FEATURE_SCROLL`), false for `--tmux` passthrough Viewport.
    server_scroll: bool,
    /// True when the physical terminal answered `DECRQM(?69)` with supported (1 or 2).
    declrmm_supported: bool,
    declrmm_requested: bool,
    last_side_state: SideState,
    emitted_marks: u64,
    emitted_sized: u64,
    inband_2048_active: bool,
}

impl Viewport {
    pub fn new(size: (u16, u16)) -> Self {
        Self::new_with_scroll(size, true)
    }

    /// Viewport without server-managed history scrolling (`--tmux` sessions):
    /// preserves tmux copy-mode/wheel/keys while enabling frame diff and `inspect`.
    pub fn new_passthrough(size: (u16, u16)) -> Self {
        Self::new_with_scroll(size, false)
    }

    fn new_with_scroll(size: (u16, u16), server_scroll: bool) -> Self {
        let mut terminal = Terminal::with_history(size.0, size.1, 0);
        terminal.capture_events();
        Self {
            terminal,
            request: ScrollRequest::default(),
            offset: 0,
            shown: ScrollStatus::default(),
            scrolling: false,
            parser: Parser::new(),
            effects: Effects::default(),
            rows: Vec::new(),
            inspecting: false,
            inspect_painted: Vec::new(),
            badge: String::new(),
            armed: false,
            alert_active: false,
            dirty: true,
            interactive: false,
            scroll_until: None,
            partial_expired: false,
            drawn_badge: None,
            started: false,
            partial: Vec::new(),
            partial_since: None,
            pasting: false,
            replies: Vec::new(),
            cell_size: (0, 0),
            cell_size_requested: false,
            pixel_mouse: false,
            last_modes: None,
            diff_scratch: DiffScratch::default(),
            server_scroll,
            declrmm_supported: false,
            declrmm_requested: false,
            last_side_state: SideState::default(),
            emitted_marks: 0,
            emitted_sized: 0,
            inband_2048_active: false,
        }
    }


    pub fn server_scroll(&self) -> bool {
        self.server_scroll
    }

    fn push_inband_resize(&mut self) {
        let (cols, rows) = self.terminal.size();
        let px_w = u32::from(cols) * u32::from(self.cell_size.0);
        let px_h = u32::from(rows) * u32::from(self.cell_size.1);
        self.replies.extend_from_slice(
            format!("\x1b[48;{rows};{cols};{px_h};{px_w}t").as_bytes(),
        );
    }

    pub fn set_inspecting(&mut self, enabled: bool) {
        if self.inspecting == enabled {
            return;
        }
        self.inspecting = enabled;
        // Diagnostic backgrounds never enter the model or its row cache.
        // Disabling them restores every original cell, including app colors.
        if !enabled {
            self.invalidate();
        } else {
            self.dirty = true;
        }
        self.interactive = true;
    }

    pub fn inspecting(&self) -> bool {
        self.inspecting
    }

    pub fn resize(&mut self, size: (u16, u16)) {
        self.terminal.resize(size.0, size.1);
        self.invalidate();
        if self.terminal.mode_enabled(2048) {
            self.push_inband_resize();
        }
        self.refresh_cell_size();
    }

    pub fn invalidate(&mut self) {
        self.rows.clear();
        self.inspect_painted.clear();
        self.drawn_badge = None;
        self.last_modes = None;
        self.dirty = true;
    }

    pub fn refresh_cell_size(&mut self) {
        if !self.cell_size_requested {
            self.cell_size = (0, 0);
            self.cell_size_requested = true;
            self.effects.bytes.extend_from_slice(b"\x1b[16t");
            self.dirty = true;
        }
    }

    pub fn input_deadline(&self) -> Option<Instant> {
        if !self.pasting && matches!(mouse_input(&self.partial), Some(MouseInput::Incomplete)) {
            return None;
        }
        self.partial_since.map(|since| since + PARTIAL_WAIT)
    }

    pub fn input(&mut self, bytes: &[u8], window: bool, now: Instant) -> Vec<u8> {
        self.partial_expired = false;
        let mut input = std::mem::take(&mut self.partial);
        let mut since = self.partial_since.take();
        input.extend_from_slice(bytes);
        let mut out = Vec::new();
        let mut rest = input.as_slice();
        while !rest.is_empty() {
            let mouse_unit = if self.pasting {
                None
            } else {
                mouse_input(rest)
            };
            let (len, unit) = match mouse_unit {
                Some(MouseInput::Incomplete) => {
                    if rest.len() <= 64 {
                        self.partial.extend_from_slice(rest);
                        self.partial_since = Some(since.unwrap_or(now));
                    }
                    break;
                }
                Some(MouseInput::Invalid(at)) => {
                    // Discard only the malformed mouse prefix, preserving
                    // the key (including Enter/Esc) that interrupted it.
                    rest = &rest[at..];
                    since = None;
                    continue;
                }
                Some(MouseInput::Ready(len)) => (len, Unit::Report),
                None => next_unit(rest, !window),
            };
            if unit == Unit::Partial {
                if since.is_some_and(|at| now.duration_since(at) >= PARTIAL_WAIT) {
                    if !window && rest == b"\x1b" && self.scrolling {
                        self.live();
                    } else {
                        out.extend_from_slice(rest);
                        self.partial_expired = true;
                    }
                } else {
                    self.partial.extend_from_slice(rest);
                    self.partial_since = Some(since.unwrap_or(now));
                }
                break;
            }
            let raw = &rest[..len];
            rest = &rest[len..];
            // A later partial unit must not inherit the completed prefix's
            // deadline, even when both arrive in the same read.
            since = None;
            if self.cell_size_requested {
                if let Some(size) = cell_size_report(raw) {
                    let changed = self.cell_size != (0, 0) && self.cell_size != size;
                    self.cell_size = size;
                    self.terminal.set_cell_px(size);
                    self.cell_size_requested = false;
                    self.dirty = true;
                    if changed && self.terminal.mode_enabled(2048) {
                        self.push_inband_resize();
                    }
                    continue;
                }
            }
            if self.declrmm_requested {
                if let Some((69, status)) = parse_decrpm(raw) {
                    self.declrmm_supported = matches!(status, 1 | 2);
                    self.declrmm_requested = false;
                    continue;
                }
            }
            // The real terminal's DA1 answer stands in for the virtual
            // terminal's, whose capabilities programs talk to. Preserve Sixel
            // (`;4`) when the host terminal advertises it, since `rsh` tracks
            // Sixel graphics in `GraphicsStore`.
            if !self.pasting && unit == Unit::Report && raw.starts_with(b"\x1b[?") && raw.ends_with(b"c") {
                out.extend_from_slice(filter_da1_reply(raw));
                continue;
            }
            if raw == b"\x1b[200~" {
                self.pasting = true;
            }
            if self.pasting {
                self.live();
                out.extend_from_slice(raw);
                if raw == b"\x1b[201~" {
                    self.pasting = false;
                }
                continue;
            }
            if let Some((button, x, y, released)) = mouse(raw) {
                let pixel_mouse = self.pixel_mouse && raw.starts_with(b"\x1b[<");
                if !window && button & 64 != 0 && !released {
                    self.scroll_until = Some(now + std::time::Duration::from_millis(100));
                }
                let lines = if released { None } else { wheel_lines(button) };
                if self.server_scroll && !window && self.scrolling {
                    if let Some(lines) = lines {
                        self.scroll(lines);
                    }
                } else if self.terminal.mouse_mode() {
                    if !self.terminal.pixel_mouse() || pixel_mouse {
                        out.extend(self.terminal.mouse_report(button, x, y, released));
                    }
                } else if let Some(lines) = lines.filter(|_| !window) {
                    if self.server_scroll && !self.terminal.alt_screen() {
                        if lines > 0 || self.scrolling {
                            self.scroll(lines);
                        }
                    } else if self.terminal.alt_screen() {
                        // Full-screen programs without mouse reporting retain
                        // the usual alternate-screen wheel-as-arrow behavior.
                        let arrow = if lines > 0 { b'A' } else { b'B' };
                        let prefix = if self.terminal.application_cursor() {
                            b'O'
                        } else {
                            b'['
                        };
                        for _ in 0..3 {
                            out.extend_from_slice(&[0x1b, prefix, arrow]);
                        }
                    }
                }
                continue;
            }
            if matches!(mouse_unit, Some(MouseInput::Ready(_))) {
                continue;
            }
            let page = i32::from(self.terminal.size().1.saturating_sub(1).max(1));
            let scrolled = self.scrolling;
            let alt = self.terminal.alt_screen();
            if self.server_scroll && !window && !alt && (raw == b"\x1b[5;2~" || scrolled && raw == b"\x1b[5~") {
                self.scroll(page);
            } else if self.server_scroll && !window && !alt && (raw == b"\x1b[6;2~" || scrolled && raw == b"\x1b[6~") {
                if scrolled {
                    self.scroll(-page);
                }
            } else if self.server_scroll && !window && !alt && raw == b"\x1b[1;2A" {
                self.scroll(1);
            } else if self.server_scroll && !window && !alt && raw == b"\x1b[1;2B" {
                if scrolled {
                    self.scroll(-1);
                }
            } else if self.server_scroll
                && !window
                && !alt
                && (raw == b"\x1b[1;2H" || scrolled && matches!(raw, b"\x1b[H" | b"\x1b[1~" | b"\x1bOH"))
            {
                self.scroll(i32::MAX / 2);
            } else if self.server_scroll
                && !window
                && ((!alt && (raw == b"\x1b[1;2F" || scrolled && matches!(raw, b"\x1b[F" | b"\x1b[4~" | b"\x1bOF")))
                    || (scrolled && raw == b"\x1b"))
            {
                self.live();
            } else {
                if !matches!(unit, Unit::Report) {
                    self.live();
                }
                if let Some(pressed) = legacy_backspace(raw)
                    .filter(|_| !window && !self.terminal.extended_keyboard())
                {
                    if pressed {
                        out.push(0x7f);
                    }
                    continue;
                }
                out.extend_from_slice(raw);
            }
        }
        out
    }

    fn scroll(&mut self, lines: i32) {
        if lines < 0 && !self.scrolling {
            return;
        }
        self.request.serial += 1;
        self.request.position = self.request.position.saturating_add(i64::from(lines));
        self.scrolling |= lines > 0;
    }

    pub fn live(&mut self) {
        if self.scrolling {
            self.request.serial += 1;
            self.request.reset = self.request.serial;
            self.request.position = 0;
            self.scrolling = false;
        }
    }

    pub fn status(&mut self, status: ScrollStatus) {
        if status.serial == self.request.serial && status != self.shown {
            self.shown = status;
            self.offset = status.offset as usize;
            self.scrolling = self.offset > 0;
            self.dirty = true;
            self.interactive = true;
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        let alternate = self.terminal.alt_screen();
        self.terminal.feed_with_effects(bytes, &mut self.parser, &mut self.effects);
        if alternate != self.terminal.alt_screen() {
            self.invalidate();
        }
        let (cols, rows) = self.terminal.size();
        for event in self.terminal.take_events() {
            match event {
                Event::PtyWrite(reply) if reply != LOCAL_DA1 && !is_local_da2_reply(&reply) => {
                    self.replies.extend_from_slice(reply.as_bytes());
                }
                Event::TextAreaSizeRequest(format) => self.replies.extend_from_slice(
                    format(WindowSize {
                        num_lines: rows,
                        num_cols: cols,
                        cell_width: self.cell_size.0,
                        cell_height: self.cell_size.1,
                    })
                    .as_bytes(),
                ),
                _ => {}
            }
        }
        let now_2048 = self.terminal.mode_enabled(2048);
        if now_2048 && !self.inband_2048_active {
            self.push_inband_resize();
        }
        self.inband_2048_active = now_2048;
        self.dirty |= !bytes.is_empty();
    }

    #[cfg(test)]
    pub fn draw(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        self.draw_into(&mut out);
        out
    }

    fn compute_badge(&self, cols: usize) -> Option<(usize, String, bool)> {
        let offset = self.offset;
        let mut badge = if offset > 0 {
            format!(" [scroll +{offset}]{}", self.badge)
        } else {
            self.badge.clone()
        };
        if self.inspecting {
            if badge.is_empty() {
                badge = " [inspect] ".into();
            } else {
                badge.insert_str(0, " [inspect]");
            }
        }
        let available = cols.saturating_sub(20);
        if unicode_width::UnicodeWidthStr::width(badge.as_str()) > available {
            if offset > 0 {
                badge = format!(" [scroll +{offset}] ");
            } else {
                badge.clone_from(&self.badge);
            }
        }
        let width = unicode_width::UnicodeWidthStr::width(badge.as_str());
        let mut from = cols.saturating_sub(width);
        let (cursor_row, cursor_col) = self.terminal.cursor();
        let in_the_way = offset == 0
            && self.terminal.cursor_visible()
            && cursor_row == 0
            && cursor_col + 2 >= from;
        if width > 0 && cols >= width + 20 && !in_the_way && !self.alert_active {
            if from > 0
                && self
                    .terminal
                    .cell(0, from)
                    .is_some_and(|cell| cell.is_spacer())
            {
                from -= 1;
                badge.insert(0, ' ');
            }
            Some((from, badge, self.armed))
        } else {
            None
        }
    }

    pub fn draw_into(&mut self, out: &mut Vec<u8>) {
        if !self.started {
            out.extend_from_slice(b"\x1b[?1049h\x1b[2J");
            // Cell dimensions answer pixel size queries from remote apps, and
            // DECRQM(?69) probes DECLRMM for split-pane hardware scrolling.
            // Both reports are consumed locally.
            out.extend_from_slice(b"\x1b[16t\x1b[?69$p");
            self.cell_size_requested = true;
            self.declrmm_requested = true;
            self.started = true;
        }
        out.append(&mut self.effects.bytes);
        // Body coordinates fill the physical screen.
        out.extend_from_slice(b"\x1b[?25l\x1b[r\x1b[?6l\x1b[4l\x1b[?7l\x1b(B\x0f\x1b[0m");
        let rows = self.terminal.snapshot_rows_from(&self.rows);
        let cols = usize::from(self.terminal.size().0);
        let grid_cols = rows
            .first()
            .map_or_else(|| usize::from(self.terminal.size().0.max(2)), |r| r.cols);
        let next_badge = self.compute_badge(cols);
        let prev_row0 = self.rows.first().cloned();
        let prev_row0_unchanged = prev_row0
            .as_ref()
            .is_some_and(|old| rows.first().is_some_and(|cur| old == cur));
        let prev_rows_len = self.rows.len();
        let blank = self.diff_scratch.blank_snapshot(grid_cols);
        let (newly_blank, total_blank) = if !self.inspecting && prev_rows_len == rows.len() {
            let mut newly = 0usize;
            let mut total = 0usize;
            for (cur, old) in rows.iter().zip(&self.rows) {
                if cur.hash == blank.hash && same_row_cells(&cur.line, &blank.line, grid_cols) {
                    total += 1;
                    if old.hash != blank.hash {
                        newly += 1;
                    }
                }
            }
            (newly, total)
        } else {
            (0, 0)
        };

        let mut updates = self
            .inspecting
            .then(|| vec![RowUpdate::Unchanged; rows.len()]);
        if self.inspecting {
            self.inspect_painted.resize(rows.len(), None);
            // In inspect mode, row 0's badge is always restored before any
            // scrolling so the shifted row gets its inspect tint repainted.
            if self.drawn_badge.is_some() {
                if let Some(painted) = self.inspect_painted.first_mut() {
                    *painted = None;
                }
            }
        }

        let mut shifts = self.shift_rows(&rows, &blank);
        let row0_scrolled = shifts.accepted.iter().any(|b| b.top == 0);
        let mut body = Vec::new();
        for plan in &shifts.accepted {
            body.extend_from_slice(&plan.control);
        }
        let mut pen = Attr::default();
        let mut cached_pen = Attr::default();
        let mut active_block: Option<(bool, usize)> = None;
        let inspecting = self.inspecting;
        for (row, snap) in rows.iter().enumerate() {
            let old = self.rows.get(row);
            let accepted_idx = shifts
                .accepted
                .iter()
                .position(|b| row >= b.top && row <= b.bottom);
            let exposed = accepted_idx.is_some_and(|i| shifts.accepted[i].exposed.contains(&row));
            let same = old.is_some_and(|prev| prev == snap);
            if same {
                if let Some(updates) = &mut updates {
                    updates[row] = if exposed {
                        RowUpdate::Redrawn
                    } else if accepted_idx.is_some_and(|i| shifts.accepted[i].moved.contains(&row)) {
                        RowUpdate::Moved
                    } else {
                        RowUpdate::Unchanged
                    };
                }
                continue;
            }
            let rejected_idx = if accepted_idx.is_none() {
                shifts
                    .rejected
                    .iter()
                    .position(|b| row >= b.top && row <= b.bottom)
            } else {
                None
            };
            let cur_block = accepted_idx
                .map(|i| (true, i))
                .or_else(|| rejected_idx.map(|i| (false, i)));
            // Cached plans inside an accepted/rejected block were encoded from
            // `Attr::default()` at block entry; reset pen on first modified
            // row of a block so cached bytes can be reused verbatim.
            if !inspecting && cur_block.is_some() && cur_block != active_block {
                if pen != Attr::default() {
                    body.extend_from_slice(b"\x1b[0m");
                    pen = Attr::default();
                }
                cached_pen = Attr::default();
            }
            active_block = cur_block;
            let cached = if !inspecting && pen == cached_pen {
                if let Some(i) = accepted_idx {
                    let block = &mut shifts.accepted[i];
                    block.plans[row - block.top].take()
                } else if let Some(i) = rejected_idx {
                    let block = &mut shifts.rejected[i];
                    block.plans[row - block.top].take()
                } else {
                    None
                }
            } else {
                None
            };
            if !inspecting {
                if let Some(plan) = cached {
                    if accepted_idx.is_some() || rejected_idx.is_some() {
                        cached_pen = plan.pen;
                    }
                    body.extend_from_slice(plan.bytes.as_bytes());
                    pen = plan.pen;
                } else if let Some(next_pen) = plan_row_diff_into_bytes(
                    row,
                    &snap.line,
                    old.map(|prev| &*prev.line),
                    snap.cols,
                    pen,
                    &mut self.diff_scratch,
                    &mut body,
                ) {
                    if accepted_idx.is_some() || rejected_idx.is_some() {
                        cached_pen = next_pen;
                    }
                    pen = next_pen;
                }
                continue;
            }
            let Some(plan) = plan_row_diff_with(
                row,
                &snap.line,
                old.map(|prev| &*prev.line),
                snap.cols,
                pen,
                true,
                &mut self.diff_scratch,
            ) else {
                continue;
            };
            let moved_row = accepted_idx.is_some() && !exposed;
            let kind = if exposed || plan.full_row {
                RowUpdate::Redrawn
            } else {
                RowUpdate::Partial
            };
            if let Some(updates) = &mut updates {
                updates[row] = kind;
            }
            body.extend_from_slice(format!("\x1b[{};1H", row + 1).as_bytes());
            if kind == RowUpdate::Redrawn {
                body.extend(
                    self.terminal
                        .render_inspected_row(row, RowUpdate::Redrawn.background()),
                );
            } else {
                let base = if moved_row {
                    RowUpdate::Moved.background()
                } else {
                    RowUpdate::Unchanged.background()
                };
                body.extend(self.terminal.render_inspected_partial_row(
                    row,
                    base,
                    RowUpdate::Partial.background(),
                    &plan.touched,
                ));
            }
            pen = Attr::default();
            self.inspect_painted[row] = Some(kind);
        }
        if pen != Attr::default() {
            body.extend_from_slice(b"\x1b[0m");
            pen = Attr::default();
        }

        // Screen-clear (`ED`) candidate: when half or more rows are blank and
        // at least two newly became blank, clearing once and drawing only the
        // non-blank rows beats per-row erases. Account for any badge redraw
        // that `ED` forces when the badge could otherwise have been kept.
        let mut ed_used = false;
        if !inspecting && body.len() > 6 && newly_blank >= 2 && total_blank * 2 >= rows.len() {
            let mut cleared = Vec::from(&b"\x1b[H\x1b[J"[..]);
            let mut clear_pen = Attr::default();
            for (row, snap) in rows.iter().enumerate() {
                if snap.hash == blank.hash && same_row_cells(&snap.line, &blank.line, grid_cols) {
                    continue;
                }
                if let Some(next_pen) = plan_row_diff_into_bytes(
                    row,
                    &snap.line,
                    Some(&blank.line),
                    snap.cols,
                    clear_pen,
                    &mut self.diff_scratch,
                    &mut cleared,
                ) {
                    clear_pen = next_pen;
                }
            }
            if clear_pen != Attr::default() {
                cleared.extend_from_slice(b"\x1b[0m");
            }
            let badge_kept_without_ed = !row0_scrolled
                && prev_row0_unchanged
                && self.drawn_badge.is_some()
                && self.drawn_badge == next_badge;
            let extra_badge_bytes = if badge_kept_without_ed {
                next_badge.as_ref().map_or(0, |(_, b, _)| 22 + b.len())
            } else {
                0
            };
            if cleared.len() + extra_badge_bytes < body.len() {
                body = cleared;
                ed_used = true;
            }
        }

        let keep_badge = !inspecting
            && !ed_used
            && !row0_scrolled
            && prev_row0_unchanged
            && self.drawn_badge.is_some()
            && self.drawn_badge == next_badge;

        if !keep_badge {
            // Restore the old overlay before any row movement so it never
            // scrolls into the body (unnecessary when ED clears the screen).
            if let Some((badge_col, _, _)) = self.drawn_badge.take() {
                if !ed_used {
                    if let Some(row0) = &prev_row0 {
                        let mut restored = String::new();
                        let mut restore_pen = Attr::default();
                        restore_row_tail(&mut restored, row0, 0, badge_col, &mut restore_pen);
                        out.extend_from_slice(restored.as_bytes());
                        if restore_pen != Attr::default() {
                            out.extend_from_slice(b"\x1b[0m");
                        }
                    }
                }
            }
        }
        out.extend_from_slice(&body);
        self.rows = rows;
        if let Some(updates) = updates {
            for (row, update) in updates.into_iter().enumerate() {
                if self.inspect_painted[row] != Some(update) {
                    out.extend_from_slice(format!("\x1b[{};1H", row + 1).as_bytes());
                    out.extend(self.terminal.render_inspected_row(row, update.background()));
                    pen = Attr::default();
                    self.inspect_painted[row] = Some(update);
                }
            }
        }
        let _ = pen;
        if !keep_badge {
            if let Some((from, badge, armed)) = next_badge {
                out.extend_from_slice(
                    format!(
                        "\x1b[1;{}H\x1b[1;37;48;5;{}m{badge}\x1b[0m",
                        from + 1,
                        if armed { 130 } else { 18 }
                    )
                    .as_bytes(),
                );
                self.drawn_badge = Some((from, badge, armed));
            }
        }
        self.pixel_mouse = self.terminal.pixel_mouse() && self.cell_size.1 > 0;
        let mode_key = self.terminal.display_modes_key(self.pixel_mouse, self.server_scroll);
        if self.last_modes != Some(mode_key) {
            out.extend_from_slice(&self.terminal.display_modes(self.pixel_mouse, self.server_scroll));
            self.last_modes = Some(mode_key);
        }
        // Emit stateful OSC diffs, position-anchored prompt marks (OSC 133/633),
        // Kitty text sizing (OSC 66), and inline graphics AFTER body diff and
        // BEFORE restoring the live cursor. On initial frame or after `ED`,
        // emit full restores once without duplicating queued image transmits.
        let full_restore = ed_used || prev_rows_len == 0;
        let mut ext = Vec::new();
        self.terminal.emit_incremental_extensions(
            &self.last_side_state,
            &mut self.emitted_marks,
            &mut self.emitted_sized,
            full_restore,
            full_restore,
            full_restore,
            None,
            &mut ext,
        );
        if !ext.is_empty() {
            out.extend_from_slice(&ext);
        }
        self.last_side_state = self.terminal.side_state().clone();
        if self.offset == 0 {
            // Local IMEs use the physical caret even when the application
            // hides it and draws its own cursor.
            let (row, col) = self.terminal.cursor();
            out.extend_from_slice(format!("\x1b[{};{}H", row + 1, col + 1).as_bytes());
            if self.terminal.cursor_visible() {
                out.extend_from_slice(b"\x1b[?25h");
            }
        }
        self.dirty = false;
        self.interactive = false;
    }

    /// Infer movement from frame contents, including multiple non-overlapping
    /// scrolling panels and partial-match scrolling (scrollbars / gutters).
    /// No wheel event or history/display_offset hint is required.
    fn shift_rows(&mut self, next: &[RowSnapshot], blank: &RowSnapshot) -> ShiftResult {
        let mut result = ShiftResult {
            accepted: Vec::new(),
            rejected: Vec::new(),
        };
        if next.len() != self.rows.len()
            || next
                .iter()
                .zip(&self.rows)
                .filter(|(a, b)| a != b)
                .take(2)
                .count()
                < 2
        {
            return result;
        }
        let cols = next.first().map_or(0, |r| r.cols);
        let rows = next.len();
        let mut cur_stack = [0u64; 128];
        let mut prev_stack = [0u64; 128];
        let (cur_vec, prev_vec);
        let (current, previous): (&[u64], &[u64]) = if rows <= cur_stack.len() {
            for (i, r) in next.iter().enumerate() {
                cur_stack[i] = r.hash;
            }
            for (i, r) in self.rows.iter().enumerate() {
                prev_stack[i] = r.hash;
            }
            (&cur_stack[..rows], &prev_stack[..rows])
        } else {
            cur_vec = next.iter().map(|r| r.hash).collect::<Vec<_>>();
            prev_vec = self.rows.iter().map(|r| r.hash).collect::<Vec<_>>();
            (&cur_vec, &prev_vec)
        };
        let moves = find_scroll_moves(
            current,
            previous,
            &blank.line,
            blank.hash,
            cols,
            |r| &next[r].line,
            |r| &self.rows[r].line,
        );
        let cache_plans = !self.inspecting;
        for m in moves {
            let (top, bottom, k) = (m.top, m.bottom, m.k);
            let n = k.unsigned_abs();
            let physical = |row: usize| row + 1;
            let control = format!(
                "\x1b[0m\x1b[{};{}r\x1b[{}{}\x1b[r",
                physical(top),
                physical(bottom),
                n,
                if k > 0 { 'S' } else { 'T' }
            );
            let mut after = control.len();
            let mut pen_after = Attr::default();
            let mut after_plans = if cache_plans {
                Vec::with_capacity(bottom + 1 - top)
            } else {
                Vec::new()
            };
            for (row, cur) in next.iter().enumerate().take(bottom + 1).skip(top) {
                let from = row as isize + k;
                let prev = if from >= top as isize && from <= bottom as isize {
                    &self.rows[from as usize]
                } else {
                    blank
                };
                if cur.hash == prev.hash && same_row_cells(&cur.line, &prev.line, cur.cols) {
                    if cache_plans {
                        after_plans.push(None);
                    }
                    continue;
                }
                if let Some(plan) = plan_row_diff_with(
                    row,
                    &cur.line,
                    Some(&prev.line),
                    cur.cols,
                    pen_after,
                    false,
                    &mut self.diff_scratch,
                ) {
                    after += plan.bytes.len();
                    pen_after = plan.pen;
                    if cache_plans {
                        after_plans.push(Some(plan));
                    }
                } else if cache_plans {
                    after_plans.push(None);
                }
            }
            // Cell-level byte costs with early bailout: once in-place bytes
            // exceed `after`, scrolling wins without diffing the remaining rows.
            let mut before = 0usize;
            let mut pen_before = Attr::default();
            let mut before_plans = if cache_plans {
                Vec::with_capacity(bottom + 1 - top)
            } else {
                Vec::new()
            };
            let mut scroll_wins = false;
            for (row, cur) in next.iter().enumerate().take(bottom + 1).skip(top) {
                let old = &self.rows[row];
                if cur.hash == old.hash && same_row_cells(&cur.line, &old.line, cur.cols) {
                    if cache_plans {
                        before_plans.push(None);
                    }
                    continue;
                }
                if let Some(plan) = plan_row_diff_with(
                    row,
                    &cur.line,
                    Some(&old.line),
                    cur.cols,
                    pen_before,
                    false,
                    &mut self.diff_scratch,
                ) {
                    before += plan.bytes.len();
                    pen_before = plan.pen;
                    if cache_plans {
                        before_plans.push(Some(plan));
                    }
                    if before > after {
                        scroll_wins = true;
                        break;
                    }
                } else if cache_plans {
                    before_plans.push(None);
                }
            }
            if !scroll_wins && after >= before {
                if cache_plans {
                    result.rejected.push(CachedBlock {
                        top,
                        bottom,
                        plans: before_plans,
                    });
                }
                continue;
            }
            let region = &mut self.rows[top..=bottom];
            let exposed = if k > 0 {
                region.rotate_left(n);
                let exp_start = region.len() - n;
                for row in &mut region[exp_start..] {
                    *row = blank.clone();
                }
                (bottom + 1 - n)..(bottom + 1)
            } else {
                region.rotate_right(n);
                for row in &mut region[..n] {
                    *row = blank.clone();
                }
                top..(top + n)
            };
            if self.inspecting {
                let painted = &mut self.inspect_painted[top..=bottom];
                if k > 0 {
                    painted.rotate_left(n);
                    let exp_start = painted.len() - n;
                    painted[exp_start..].fill(None);
                } else {
                    painted.rotate_right(n);
                    painted[..n].fill(None);
                }
            }
            result.accepted.push(ShiftBlock {
                control: control.into_bytes(),
                top,
                bottom,
                moved: m.a..m.b,
                exposed,
                plans: after_plans,
            });
        }
        // When the physical terminal supports DECLRMM (`CSI ? 69 h` + `DECSLRM`)
        // and full-width scrolling did not win (e.g. left/right split panes in
        // tmux or vim), try horizontal-margin-restricted vertical scrolling.
        if self.declrmm_supported && result.accepted.is_empty() {
            let split_moves = find_split_scroll_moves(
                current,
                previous,
                &blank.line,
                blank.hash,
                cols,
                |r| &next[r].line,
                |r| &self.rows[r].line,
            );
            for sm in split_moves {
                let m = sm.scroll;
                let (top, bottom, k) = (m.top, m.bottom, m.k);
                let (left, right) = (sm.left, sm.right);
                let n = k.unsigned_abs();
                let control = format!(
                    "\x1b[0m\x1b[?69h\x1b[{};{}r\x1b[{};{}s\x1b[{};{}H\x1b[{}{}\x1b[r\x1b[?69l",
                    top + 1,
                    bottom + 1,
                    left + 1,
                    right,
                    top + 1,
                    left + 1,
                    n,
                    if k > 0 { 'S' } else { 'T' }
                );
                // Simulate shifting only `left..right` on `self.rows[top..=bottom]`.
                let mut simulated: Vec<RowSnapshot> = Vec::with_capacity(bottom + 1 - top);
                for row in top..=bottom {
                    let from = row as isize + k;
                    let src_row: &Row<GridCell> = if from >= top as isize && from <= bottom as isize {
                        &self.rows[from as usize].line
                    } else {
                        &blank.line
                    };
                    let mut merged = (*self.rows[row].line).clone();
                    for c in left..right.min(cols) {
                        merged[Column(c)] = src_row[Column(c)].clone();
                    }
                    simulated.push(RowSnapshot::of(merged, cols));
                }
                let mut after = control.len();
                let mut pen_after = Attr::default();
                let mut after_plans = if cache_plans {
                    Vec::with_capacity(bottom + 1 - top)
                } else {
                    Vec::new()
                };
                for (idx, row) in (top..=bottom).enumerate() {
                    let cur = &next[row];
                    let prev = &simulated[idx];
                    if cur.hash == prev.hash && same_row_cells(&cur.line, &prev.line, cur.cols) {
                        if cache_plans {
                            after_plans.push(None);
                        }
                        continue;
                    }
                    if let Some(plan) = plan_row_diff_with(
                        row,
                        &cur.line,
                        Some(&prev.line),
                        cur.cols,
                        pen_after,
                        false,
                        &mut self.diff_scratch,
                    ) {
                        after += plan.bytes.len();
                        pen_after = plan.pen;
                        if cache_plans {
                            after_plans.push(Some(plan));
                        }
                    } else if cache_plans {
                        after_plans.push(None);
                    }
                }
                let mut before = 0usize;
                let mut pen_before = Attr::default();
                let mut scroll_wins = false;
                for (row, cur) in next.iter().enumerate().take(bottom + 1).skip(top) {
                    let old = &self.rows[row];
                    if cur.hash == old.hash && same_row_cells(&cur.line, &old.line, cur.cols) {
                        continue;
                    }
                    if let Some(plan) = plan_row_diff_with(
                        row,
                        &cur.line,
                        Some(&old.line),
                        cur.cols,
                        pen_before,
                        false,
                        &mut self.diff_scratch,
                    ) {
                        before += plan.bytes.len();
                        pen_before = plan.pen;
                        if before > after {
                            scroll_wins = true;
                            break;
                        }
                    }
                }
                if !scroll_wins && after >= before {
                    continue;
                }
                for (idx, row) in (top..=bottom).enumerate() {
                    self.rows[row] = simulated[idx].clone();
                }
                let exposed = if k > 0 {
                    (bottom + 1 - n)..(bottom + 1)
                } else {
                    top..(top + n)
                };
                if self.inspecting {
                    let painted = &mut self.inspect_painted[top..=bottom];
                    painted.fill(None);
                }
                result.rejected.retain(|b| b.bottom < top || b.top > bottom);
                result.accepted.push(ShiftBlock {
                    control: control.into_bytes(),
                    top,
                    bottom,
                    moved: m.a..m.b,
                    exposed,
                    plans: after_plans,
                });
            }
        }
        result
    }

    pub fn finish(&mut self) -> Vec<u8> {
        if !self.started {
            return Vec::new();
        }
        self.started = false;
        self.last_modes = None;
        let mut out = b"\x1b[?2026l\x1b[?69l\x1b[<99u\x1b[>4;0m\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1015l\x1b[?1016l\x1b[?1004l\x1b[?2004l\x1b[?2027l\x1b[?2031l\x1b[?2048l\x1b[?1l\x1b>\x1b[0 q\x1b[?7h\x1b[?25h\x1b[?1049l".to_vec();
        self.terminal.side_state().emit_reset(&mut out);
        self.terminal.graphics().emit_reset(&mut out);
        out
    }
}

/// History lines a wheel button scrolls: 3 back for up (64), 3 forward
/// for down (65), whatever modifiers are held. A trackpad also sends left
/// and right (66, 67) as it drifts sideways; those do not scroll.
fn wheel_lines(button: u16) -> Option<i32> {
    match button & !(4 | 8 | 16) {
        64 => Some(3),
        65 => Some(-3),
        _ => None,
    }
}

fn mouse(raw: &[u8]) -> Option<(u16, u16, u16, bool)> {
    if let Some(body) = raw.strip_prefix(b"\x1b[M") {
        let [button, x, y] = body else {
            return None;
        };
        let button = u16::from(button.checked_sub(32)?);
        return Some((
            button,
            u16::from(x.checked_sub(32)?),
            u16::from(y.checked_sub(32)?),
            button & 3 == 3 && button & 64 == 0,
        ));
    }
    let (body, sgr) = match raw.strip_prefix(b"\x1b[<") {
        Some(body) => (body, true),
        None => (raw.strip_prefix(b"\x1b[")?, false),
    };
    let (&last, body) = body.split_last()?;
    if !matches!(last, b'M' | b'm') {
        return None;
    }
    let text = std::str::from_utf8(body).ok()?;
    let mut fields = text.split(';');
    let button: u16 = fields.next()?.parse().ok()?;
    let button = if sgr { button } else { button.checked_sub(32)? };
    // A coordinate past the top or left edge counts as the first cell.
    let mut coordinate = || -> Option<u16> {
        let value: i64 = fields.next()?.parse().ok()?;
        match u16::try_from(value) {
            Ok(value) => Some(value),
            Err(_) if value < 0 && sgr => Some(1),
            Err(_) => None,
        }
    };
    let (x, y) = (coordinate()?, coordinate()?);
    let result = (
        button,
        x,
        y,
        last == b'm' || !sgr && button & 3 == 3 && button & 64 == 0,
    );
    fields.next().is_none().then_some(result)
}

#[derive(Clone, Copy)]
enum MouseInput {
    Ready(usize),
    Incomplete,
    Invalid(usize),
}

/// Whether an unmodified CSI u Backspace is a press/repeat or a release.
/// Leave modified Backspace bindings and other extended keys alone.
fn legacy_backspace(raw: &[u8]) -> Option<bool> {
    let params = raw.strip_prefix(b"\x1b[127")?.strip_suffix(b"u")?;
    if params.is_empty() {
        return Some(true);
    }
    let modifiers = std::str::from_utf8(params.strip_prefix(b";")?).ok()?;
    let (modifiers, event) = modifiers.split_once(':').unwrap_or((modifiers, "1"));
    if !matches!(modifiers.parse::<u32>(), Ok(1 | 65 | 129 | 193)) {
        return None;
    }
    match event {
        "1" | "2" => Some(true),
        "3" => Some(false),
        _ => None,
    }
}

/// Recognize reports before the generic key parser so malformed or delayed
/// mouse bytes cannot be reinterpreted as shell input.
fn mouse_input(raw: &[u8]) -> Option<MouseInput> {
    if raw.starts_with(b"\x1b[M") {
        for at in 3..6 {
            match raw.get(at) {
                None => return Some(MouseInput::Incomplete),
                Some(byte) if *byte < 32 => return Some(MouseInput::Invalid(at)),
                _ => {}
            }
        }
        return Some(MouseInput::Ready(6));
    }
    let sgr = raw.starts_with(b"\x1b[<");
    let start = if sgr {
        3
    } else {
        let body = raw.strip_prefix(b"\x1b[")?;
        let end = body.iter().position(|byte| *byte == b';')?;
        let button = std::str::from_utf8(&body[..end])
            .ok()?
            .parse::<u16>()
            .ok()?;
        if !(32..=255).contains(&button) {
            return None;
        }
        2
    };
    let mut field = 0;
    let mut digits = 0;
    let mut signed = false;
    for (at, &byte) in raw.iter().enumerate().skip(start) {
        match byte {
            b'0'..=b'9' => digits += 1,
            // Some terminals report a negative coordinate once a drag passes
            // the top or left edge of the window.
            b'-' if sgr && field > 0 && digits == 0 && !signed => signed = true,
            b';' if field < 2 && digits > 0 => {
                field += 1;
                digits = 0;
                signed = false;
            }
            // Empty parameter in non-SGR CSI (e.g. kitty `\x1b[97;;97u`) is not a mouse report.
            b';' if !sgr && digits == 0 => return None,
            b'M' | b'm' if field == 2 && digits > 0 && (sgr || byte == b'M') => {
                return Some(MouseInput::Ready(at + 1))
            }
            // Numeric CSI prefixes overlap kitty/function keys and reports;
            // once identified, let the ordinary parser preserve those units.
            b'u' if !sgr && digits > 0 => return None,
            b'~' | b'R' if !sgr && field == 1 && digits > 0 => return None,
            b':' if !sgr && digits > 0 => return None,
            _ => return Some(MouseInput::Invalid(at)),
        }
    }
    Some(MouseInput::Incomplete)
}

fn filter_da1_reply(raw: &[u8]) -> &'static [u8] {
    let params = &raw[3..raw.len() - 1];
    let has_sixel = params.split(|&b| b == b';').skip(1).any(|p| p == b"4");
    if has_sixel {
        b"\x1b[?62;4c"
    } else {
        LOCAL_DA1.as_bytes()
    }
}

fn cell_size_report(raw: &[u8]) -> Option<(u16, u16)> {
    let body = raw.strip_prefix(b"\x1b[6;")?.strip_suffix(b"t")?;
    let text = std::str::from_utf8(body).ok()?;
    let (height, width) = text.split_once(';')?;
    let size = (width.parse().ok()?, height.parse().ok()?);
    (size.0 > 0 && size.1 > 0).then_some(size)
}

/// Non-grid effects still belong to the real terminal: clipboard, palette,
/// shell integration, title and bell. Cursor/status replies come from the
/// virtual terminal so they cannot expose the physical header offset. DA1
/// is asked of the real terminal, behind the queries before it, and its
/// answer is replaced with the virtual terminal's (`LOCAL_DA1`).
#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::vte::{Params, Perform};

    fn tui_frame(first: usize, rows: u16) -> Vec<u8> {
        let mut out = String::from("\x1b[?2026h\x1b[H\x1b[2J");
        for row in 0..rows {
            let _ = write!(out, "\x1b[{};1H\x1b[0m", row + 1);
            match row {
                0 => out.push_str("Coding assistant — transcript"),
                1 => out.push_str("──────────────────────────────"),
                row if row == rows - 2 => out.push_str("> pending input stays fixed"),
                row if row == rows - 1 => out.push_str("status: ready"),
                row => {
                    let id = first + usize::from(row - 2);
                    let _ = write!(
                        out,
                        "\x1b[38;5;{}mline {id:04}: 한글 e\u{301} ",
                        30 + id % 12
                    );
                    let _ = write!(
                        out,
                        "\x1b]8;id=line-{id};https://example.invalid/{id}\x1b\\link\x1b]8;;\x1b\\"
                    );
                }
            }
            out.push_str("\x1b[0m\x1b[K");
        }
        let _ = write!(out, "\x1b[{};3H\x1b[?2026l", rows - 1);
        out.into_bytes()
    }

    #[test]
    fn scrolling_past_repeated_blank_rows_reuses_the_whole_block_in_both_directions() {
        use crate::terminal::Color;
        let mut view = Viewport::new((100, 20));
        let mut reference = Viewport::new((100, 20));
        view.set_inspecting(true);
        reference.set_inspecting(true);
        let mut tty = Terminal::with_size(100, 20);
        let mut full = Terminal::with_size(100, 20);
        let moved_bg = {
            let (r, g, b) = RowUpdate::Moved.background();
            Color::Rgb(r, g, b)
        };
        let redrawn_bg = {
            let (r, g, b) = RowUpdate::Redrawn.background();
            Color::Rgb(r, g, b)
        };
        for (step, first) in [100, 102, 100].into_iter().enumerate() {
            let mut frame = String::from("\x1b[1;1Hfixed title\x1b[K");
            for row in 1..18 {
                let id = first + row - 1;
                let _ = write!(frame, "\x1b[{};1H\x1b[2K", row + 1);
                if id % 2 != 0 {
                    let _ = write!(frame, "message {id}: paragraph 한글");
                }
            }
            frame.push_str("\x1b[19;1Hfixed prompt\x1b[K\x1b[20;1Hfixed footer\x1b[K\x1b[19;3H");
            view.feed(frame.as_bytes());
            reference.feed(frame.as_bytes());
            let output = view.draw();
            tty.feed(&output);
            reference.invalidate();
            full.feed(&reference.draw());
            if step > 0 {
                let moved = if step == 1 { 1..16 } else { 3..18 };
                assert!(String::from_utf8_lossy(&output).contains(if step == 1 {
                    "\x1b[2S"
                } else {
                    "\x1b[2T"
                }));
                for row in moved {
                    assert_eq!(
                        tty.cell(row, 0).unwrap().attr.bg,
                        moved_bg,
                        "frame {step}, row {row} must reuse even a repeated blank row"
                    );
                }
                for row in if step == 1 { 16..18 } else { 1..3 } {
                    assert_eq!(tty.cell(row, 0).unwrap().attr.bg, redrawn_bg);
                }
            }
            for row in 0..20 {
                for col in 0..100 {
                    assert_eq!(
                        tty.cell(row, col).unwrap().ch,
                        full.cell(row, col).unwrap().ch
                    );
                }
            }
        }
    }

    #[test]
    fn inspect_marks_reused_redrawn_and_unchanged_rows_without_changing_the_model() {
        use crate::terminal::Color;
        let rgb = |u: RowUpdate| {
            let (r, g, b) = u.background();
            Color::Rgb(r, g, b)
        };
        let mut view = Viewport::new((100, 12));
        let mut reference = Viewport::new((100, 12));
        view.badge = " session:host ".into();
        reference.badge.clone_from(&view.badge);
        view.set_inspecting(true);
        let mut tty = Terminal::with_size(100, 12);
        let mut normal = Terminal::with_size(100, 12);
        for (step, first) in [100, 101, 100].into_iter().enumerate() {
            let frame = tui_frame(first, 12);
            view.feed(&frame);
            reference.feed(&frame);
            tty.feed(&view.draw());
            normal.feed(&reference.draw());
            assert_eq!(
                view.rows, reference.rows,
                "diagnostic colors must not enter diff cache"
            );
            let colors = if step == 0 {
                [RowUpdate::Redrawn; 4]
            } else if step == 1 {
                [
                    RowUpdate::Unchanged,
                    RowUpdate::Moved,
                    RowUpdate::Redrawn,
                    RowUpdate::Unchanged,
                ]
            } else {
                [
                    RowUpdate::Unchanged,
                    RowUpdate::Redrawn,
                    RowUpdate::Moved,
                    RowUpdate::Unchanged,
                ]
            };
            for (row, update) in [0, 2, 9, 10].into_iter().zip(colors) {
                assert_eq!(tty.cell(row, 0).unwrap().attr.bg, rgb(update));
            }
            for row in 0..12 {
                for col in 0..70 {
                    assert_eq!(
                        tty.cell(row, col).unwrap().ch,
                        normal.cell(row, col).unwrap().ch
                    );
                    assert_eq!(
                        tty.cell(row, col).unwrap().attr.fg,
                        normal.cell(row, col).unwrap().attr.fg
                    );
                }
            }
        }
        tty.feed(&view.draw());
        assert_eq!(
            tty.cell(2, 0).unwrap().attr.bg,
            rgb(RowUpdate::Unchanged),
            "an idle frame reuses its rows in place"
        );
        let idle = view.draw();
        assert!(
            !String::from_utf8_lossy(&idle).contains("line "),
            "stable diagnostic colors must not repaint unchanged body rows"
        );
        view.resize((80, 10));
        reference.resize((80, 10));
        tty.resize(80, 10);
        normal.resize(80, 10);
        view.feed(b"\x1b[3;1H\x1b[7;44mreverse text\x1b[0m");
        reference.feed(b"\x1b[3;1H\x1b[7;44mreverse text\x1b[0m");
        tty.feed(&view.draw());
        normal.feed(&reference.draw());
        assert_eq!(
            tty.cell(2, 0).unwrap().attr.bg,
            rgb(RowUpdate::Redrawn),
            "inverse video must not hide inspect backgrounds"
        );
        view.set_inspecting(false);
        tty.feed(&view.draw());
        assert!(
            tty.same_screen(&normal),
            "turning inspect off restores original colors, inverse video, cursor and header"
        );
    }

    #[test]
    fn overlay_restores_wide_colored_cells_before_both_scroll_directions_and_hiding() {
        let mut view = Viewport::new((80, 8));
        let mut reference = Viewport::new((80, 8));
        view.badge = " header:host ".into();
        reference.badge.clone_from(&view.badge);
        let mut tty = Terminal::with_size(80, 8);
        let mut full_tty = Terminal::with_size(80, 8);
        let mut underlying = Terminal::with_history(80, 8, 0);
        for first in [100, 99, 100, 101, 100] {
            let mut frame = String::from("\x1b[?2026h");
            for row in 0..8 {
                let id = first + row;
                let _ = write!(
                    frame,
                    "\x1b[{};1H\x1b[0m{id:04}{}\x1b[38;5;31m한글\x1b[0m\x1b[K",
                    row + 1,
                    "x".repeat(62)
                );
            }
            frame.push_str("\x1b[8;1H\x1b[?2026l");
            view.feed(frame.as_bytes());
            reference.feed(frame.as_bytes());
            underlying.feed(frame.as_bytes());
            reference.invalidate();
            tty.feed(&view.draw());
            full_tty.feed(&reference.draw());
            assert!(tty.same_screen(&full_tty));
            assert!(tty.screen_line(0).contains("header:host"));
            assert!((1..8).all(|row| !tty.screen_line(row).contains("header:host")));
        }
        // Hide an overlay without body output; restore every covered cell,
        // including a wide glyph crossed by the label's left boundary.
        view.badge.clear();
        tty.feed(&view.draw());
        for row in 0..8 {
            for col in 0..80 {
                assert_eq!(tty.cell(row, col), underlying.cell(row, col));
            }
        }
        view.badge = " header:host ".into();
        tty.feed(&view.draw());
        view.feed(b"\x1b[1;75H");
        underlying.feed(b"\x1b[1;75H");
        tty.feed(&view.draw());
        assert!(
            !tty.screen_line(0).contains("header:host"),
            "typing near the overlay reveals its underlay"
        );
        for col in 0..80 {
            assert_eq!(tty.cell(0, col), underlying.cell(0, col));
        }
        assert_eq!(tty.cursor(), (0, 74));
    }

    #[test]
    fn tui_frame_diff_detects_up_and_down_without_scroll_input() {
        let mut view = Viewport::new((100, 12));
        let mut reference = Viewport::new((100, 12));
        let mut tty = Terminal::with_size(100, 12);
        let mut full_tty = Terminal::with_size(100, 12);
        view.badge = " session:host ".into();
        reference.badge.clone_from(&view.badge);
        for target in [&mut view, &mut reference] {
            target.feed(b"\x1b[?1049h\x1b[?1000h\x1b[?1006h");
        }
        let mut previous = None;
        for first in [100, 101, 100] {
            let frame = tui_frame(first, 12);
            view.feed(&frame);
            reference.feed(&frame);
            reference.invalidate();
            let delta = view.draw();
            let full = reference.draw();
            tty.feed(&delta);
            full_tty.feed(&full);
            assert!(tty.same_screen(&full_tty));
            assert_eq!(
                view.terminal.display_offset(),
                0,
                "movement is inferred from frames, not history position"
            );
            assert!(tty.screen_line(0).ends_with("session:host"));
            assert_eq!(tty.screen_line(10), "> pending input stays fixed");
            if let Some(old) = previous {
                let output = String::from_utf8_lossy(&delta);
                assert!(
                    output.contains("\x1b[3;10r"),
                    "only the moving transcript belongs to the scroll region"
                );
                assert!(output.contains(if first > old { "\x1b[1S" } else { "\x1b[1T" }));
                assert!(!output.contains("pending input stays fixed"));
                assert!(tty.screen_line(0).starts_with("Coding assistant"));
                assert!(
                    delta.len() * 2 < full.len(),
                    "delta {} versus full {}",
                    delta.len(),
                    full.len()
                );
            }
            previous = Some(first);
        }
    }

    #[test]
    fn frame_diff_matches_full_render_across_redraws_resizes_and_repeated_rows() {
        let mut view = Viewport::new((100, 16));
        let mut reference = Viewport::new((100, 16));
        let mut tty = Terminal::with_size(100, 16);
        let mut full_tty = Terminal::with_size(100, 16);
        view.feed(b"\x1b[?1049h");
        reference.feed(b"\x1b[?1049h");
        let mut size = (100, 16);
        for step in 0..240 {
            if step == 100 || step == 180 {
                size = if step == 100 { (80, 10) } else { (100, 16) };
                view.resize(size);
                reference.resize(size);
                tty.resize(size.0, size.1);
                full_tty.resize(size.0, size.1);
            }
            let frame = tui_frame(100 + step * 7 % 31, size.1);
            view.feed(&frame);
            reference.feed(&frame);
            if step % 3 == 0 {
                // Repeated lines and a changed row within a moving block
                // must not turn a candidate row match into a stale screen.
                let edit = b"\x1b[5;1H\x1b[2Ksame repeated row\x1b[6;1H\x1b[2Ksame repeated row";
                view.feed(edit);
                reference.feed(edit);
            }
            reference.invalidate();
            tty.feed(&view.draw());
            full_tty.feed(&reference.draw());
            assert!(tty.same_screen(&full_tty), "frame {step}");
        }
        view.invalidate();
        let output = view.draw();
        assert!(!String::from_utf8_lossy(&output).contains("\x1b[1S"));
        tty.feed(&output);
        assert!(tty.same_screen(&full_tty));
    }

    #[test]
    fn row_movement_is_skipped_when_control_bytes_cost_more() {
        let mut view = Viewport::new((80, 3));
        view.feed(b"\x1b[1;1Hx\x1b[2;1Ha\x1b[3;1Hb");
        view.draw();
        let previous = view.rows.clone();
        let mut after = Terminal::with_history(80, 3, 0);
        after.feed(b"\x1b[1;1Ha\x1b[2;1Hb\x1b[3;1Hc");
        let next = after.snapshot_rows_from(&[]);
        let blank = RowSnapshot::blank(80);
        assert!(view.shift_rows(&next, &blank).accepted.is_empty());
        assert_eq!(view.rows, previous);
    }

    fn populated() -> Viewport {
        let mut view = Viewport::new((80, 5));
        view.badge = " shell:host ".into();
        for n in 0..30 {
            view.feed(format!("line {n:02}\r\n").as_bytes());
        }
        view
    }

    #[test]
    fn scrolling_requests_server_frames_without_retaining_history() {
        let mut view = populated();
        let mut server = Terminal::with_size(80, 5);
        for n in 0..30 {
            server.feed(format!("line {n:02}\r\n").as_bytes());
        }
        let mut tty = Terminal::with_size(80, 5);
        tty.feed(&view.draw());
        assert_eq!(view.terminal.scrollback_len(), 0);
        assert!(tty.screen_line(0).starts_with("line 26"));
        let now = Instant::now();
        assert!(view.input(b"\x1b[<64;3;4M", false, now).is_empty());
        assert_eq!(view.request.position, 3);
        tty.feed(&view.draw());
        assert!(
            tty.screen_line(0).starts_with("line 26"),
            "only the server can select history"
        );
        server.scroll_display(3);
        view.feed(&server.render_view());
        view.status(ScrollStatus {
            serial: view.request.serial,
            offset: 3,
        });
        tty.feed(&view.draw());
        assert!(tty.screen_line(0).contains("[scroll +3]"));
        assert!(tty.screen_line(0).starts_with("line 23"));
        let body: Vec<_> = (1..5).map(|row| tty.screen_line(row)).collect();
        server.feed(b"new output\r\n");
        view.feed(&server.render_view());
        view.status(ScrollStatus {
            serial: view.request.serial,
            offset: server.display_offset() as u32,
        });
        tty.feed(&view.draw());
        assert_eq!(
            body,
            (1..5).map(|row| tty.screen_line(row)).collect::<Vec<_>>()
        );
        assert_eq!(view.input(b"x", false, now), b"x");
        assert_eq!(view.request.reset, view.request.serial);
        assert_eq!(view.request.position, 0);
        assert_eq!(view.terminal.scrollback_len(), 0);
        assert_eq!(tty.scrollback_len(), 0);
    }

    #[test]
    fn fragmented_wheel_pages_escape_and_paste_are_local_only_where_expected() {
        let mut view = populated();
        let now = Instant::now();
        assert!(view.input(b"\x1b[<64;", false, now).is_empty());
        assert!(view.input(b"3;4M", false, now).is_empty());
        assert_eq!(view.request.position, 3);
        assert!(view.input(b"\x1b[5;2~", false, now).is_empty());
        assert_eq!(view.request.position, 7);
        assert!(view.input(b"\x1b[6~", false, now).is_empty());
        assert_eq!(view.request.position, 3);
        assert!(view.input(b"\x1b", false, now).is_empty());
        assert!(view.input(b"", false, now + PARTIAL_WAIT).is_empty());
        assert_eq!(view.request.position, 0);
        let paste = b"\x1b[200~literal\x1b[5;2~\x1b[<64;3;4M\x1b[201~";
        assert_eq!(view.input(paste, false, now), paste);
        assert_eq!(view.request.position, 0);
        assert_eq!(
            view.input(b"\x1b[5;2~", true, now),
            b"\x1b[5;2~",
            "modal navigation goes to the modal"
        );
        assert!(
            view.input(b"\x1b[<64;3;4M\x1b[<0;3;4M", true, now)
                .is_empty(),
            "local mouse capture must not inject mouse reports into a shell behind a modal"
        );
        assert!(view.input(b"\x1b[<64;", false, now).is_empty());
        assert!(view
            .input(b"3;4M\x1b", false, now + PARTIAL_WAIT)
            .is_empty());
        assert_eq!(
            view.input(
                b"[A",
                false,
                now + PARTIAL_WAIT + std::time::Duration::from_millis(5)
            ),
            b"\x1b[A"
        );
    }

    #[test]
    fn legacy_and_delayed_mouse_reports_never_become_shell_input() {
        let mut view = populated();
        let now = Instant::now();
        let up = [0x1b, b'[', b'M', 96, 42, 37];
        assert!(
            view.input(&up, false, now).is_empty(),
            "X10 wheel must request server scrolling"
        );
        assert_eq!(view.request.position, 3);
        assert!(
            view.input(b"\x1b[97;10;5M", false, now).is_empty(),
            "urxvt wheel must request server scrolling"
        );
        assert_eq!(view.request.position, 0);
        assert!(view.input(b"\x1b[<64;", false, now).is_empty());
        assert!(
            view.input(b"", false, now + PARTIAL_WAIT).is_empty(),
            "a delayed mouse tail must not type its prefix into the shell"
        );
        assert!(view
            .input(b"10;5M", false, now + PARTIAL_WAIT * 4)
            .is_empty());
        assert_eq!(view.request.position, 3);
        assert!(view.input(&up[..4], false, now).is_empty());
        assert!(view.input(b"", false, now + PARTIAL_WAIT).is_empty());
        assert!(view
            .input(&up[4..], false, now + PARTIAL_WAIT * 4)
            .is_empty());
        assert_eq!(view.request.position, 6);
        assert_eq!(view.input(b"echo ok\r", false, now), b"echo ok\r");
    }

    #[test]
    fn physical_mouse_encoding_survives_ghostty_style_resets() {
        // Ghostty 1.4.0 stream_terminal.zig resets the active encoding to
        // X10 on *any* of 1005/1006/1015/1016 being disabled.
        #[derive(Default)]
        struct Encoding(u16);
        impl Perform for Encoding {
            fn csi_dispatch(
                &mut self,
                params: &Params,
                intermediates: &[u8],
                _: bool,
                action: char,
            ) {
                if intermediates != b"?" {
                    return;
                }
                for param in params.iter() {
                    if let [mode @ (1005 | 1006 | 1015 | 1016)] = param {
                        match action {
                            'h' => self.0 = *mode,
                            'l' => self.0 = 0,
                            _ => {}
                        }
                    }
                }
            }
        }
        let terminal = Terminal::with_size(80, 5);
        for (pixel, expected) in [(false, 1006), (true, 1016)] {
            let mut encoding = Encoding::default();
            Parser::new().advance(&mut encoding, &terminal.display_modes(pixel, true));
            assert_eq!(encoding.0, expected);
        }
    }

    #[test]
    fn horizontal_wheel_does_not_scroll_vertically() {
        let now = Instant::now();
        let mut view = Viewport::new((80, 5));
        assert!(view.input(b"\x1b[<64;10;3M", false, now).is_empty());
        assert_eq!(view.request.position, 3);
        // Left and right (a trackpad drifting sideways), also with Shift.
        for event in [&b"\x1b[<66;10;3M"[..], b"\x1b[<67;10;3M", b"\x1b[<71;10;3M"] {
            assert!(view.input(event, false, now).is_empty());
            assert_eq!(view.request.position, 3, "{event:?}");
        }
        assert!(view.input(b"\x1b[<69;10;3M", false, now).is_empty());
        assert_eq!(view.request.position, 0, "Shift+down still scrolls");
        let mut full = Viewport::new((80, 5));
        full.feed(b"\x1b[?1049h");
        assert!(full.input(b"\x1b[<67;10;3M", false, now).is_empty(), "no arrows in full-screen programs");
        assert_eq!(full.input(b"\x1b[<65;10;3M", false, now), b"\x1b[B\x1b[B\x1b[B");
    }

    #[test]
    fn interrupted_mouse_reports_preserve_the_following_key() {
        let now = Instant::now();
        for prefix in [b"\x1b[<64;".as_slice(), b"\x1b[96;10;".as_slice()] {
            for key in [
                b"echo ok\r".as_slice(),
                b"cat\r",
                b"tree\r",
                b"npm\r",
                b"uname\r",
                b"yes\r",
                b"Rscript\r",
                b"~",
                b"\r",
                b"\x1b[A",
            ] {
                let mut view = Viewport::new((80, 5));
                assert!(view.input(prefix, false, now).is_empty());
                assert!(view.input_deadline().is_none());
                assert_eq!(view.input(key, false, now + PARTIAL_WAIT * 40), key);
            }
        }
        let mut view = Viewport::new((80, 5));
        assert!(view.input(b"\x1b[97;", false, now).is_empty());
        assert_eq!(
            view.input(b"1:2u", false, now + PARTIAL_WAIT * 4),
            b"\x1b[97;1:2u"
        );
        assert!(view.input(b"\x1b[96;", false, now).is_empty());
        assert_eq!(
            view.input(b"10R", false, now + PARTIAL_WAIT * 4),
            b"\x1b[96;10R"
        );
        assert!(view.input(b"\x1b[96;10;", false, now).is_empty());
        assert!(view.input(b"", false, now + PARTIAL_WAIT * 4).is_empty());
        assert!(view.input(b"5M", false, now + PARTIAL_WAIT * 5).is_empty());
    }

    #[test]
    fn mouse_and_cursor_reports_use_remote_body_coordinates() {
        let mut view = Viewport::new((80, 5));
        view.feed(b"\x1b[?1002h\x1b[?1006h\x1b[3;4H\x1b[6n\x1b[18t");
        assert!(view.replies.windows(6).any(|bytes| bytes == b"\x1b[3;4R"));
        assert!(view
            .replies
            .windows(9)
            .any(|bytes| bytes == b"\x1b[8;5;80t"));
        let now = Instant::now();
        assert_eq!(view.input(b"\x1b[<64;10;3M", false, now), b"\x1b[<64;10;3M");
        assert_eq!(view.input(b"\x1b[<0;10;3m", false, now), b"\x1b[<0;10;3m");
        assert_eq!(view.input(b"\x1b[<0;10;1M", false, now), b"\x1b[<0;10;1M");
        let mut tty = Terminal::with_size(80, 5);
        tty.feed(&view.draw());
        assert_eq!(tty.cursor(), (2, 3));
        assert!(String::from_utf8_lossy(&tty.render(0)).contains("?1002h"));
        view.feed(b"\x1b[?1049h\x1b[H\x1b[?1006l\x1b[?1000l\x1b[?1002lFULL SCREEN");
        tty.feed(&view.draw());
        assert!(tty.screen_line(0).contains("FULL SCREEN"));
        assert_eq!(
            view.input(b"\x1b[<64;10;3M", false, now),
            b"\x1b[A\x1b[A\x1b[A"
        );
        view.feed(b"\x1b[?1h");
        assert_eq!(
            view.input(b"\x1b[<64;10;3M", false, now),
            b"\x1bOA\x1bOA\x1bOA"
        );
        view.feed(b"\x1b[?1049l");
        tty.feed(&view.draw());
        assert_eq!(tty.cursor(), (2, 3));
    }

    #[test]
    fn resize_and_remote_reset_cannot_put_the_header_into_history() {
        let mut view = populated();
        let mut tty = Terminal::with_size(80, 5);
        tty.feed(&view.draw());
        tty.resize(40, 2);
        view.resize((40, 2));
        tty.feed(&view.draw());
        assert!(tty.screen_line(0).ends_with("shell:host"));
        view.feed(b"\x1bc\x1b[2Jreset\r\n");
        tty.feed(&view.draw());
        assert!(tty.alt_screen());
        assert!(tty.screen_line(0).ends_with("shell:host"));
        assert!(tty.screen_line(0).contains("reset"));
        tty.resize(40, 1);
        view.resize((40, 1));
        tty.feed(&view.draw());
        assert!(tty.screen_line(0).contains("shell:host"));
        tty.feed(&view.finish());
        assert!(!tty.alt_screen());
        assert_eq!(tty.scrollback_len(), 0);
    }

    #[test]
    fn clipboard_title_colors_and_bell_still_reach_the_terminal() {
        let mut view = Viewport::new((80, 5));
        let controls = b"\x1b]52;c;aGVsbG8=\x07\x1b]10;?\x1b\\\x1b]2;remote title\x07\x07";
        // The remote stream may split anywhere, including inside an OSC.
        for byte in controls {
            view.feed(&[*byte]);
        }
        let output = view.draw();
        let output = String::from_utf8_lossy(&output);
        assert!(output.contains("\x1b]52;c;aGVsbG8=\x07"));
        assert!(output.contains("\x1b]10;?\x1b\\"));
        assert!(output.contains("\x1b]2;remote title\x07\x07"));
    }

    #[test]
    fn device_attributes_follow_queries_to_the_terminal() {
        // A program ends its queries with DA1; answered here, it would
        // overtake the terminal's OSC 11 answer, which then arrives as typing.
        let mut view = Viewport::new((80, 5));
        view.draw();
        view.feed(b"\x1b]11;?\x07\x1b[c\x1b[0c\x1b[5n");
        view.feed(b"\x1bZ\x1b[0;1c\x1b[>c");
        // DA1, DECID, and DA2 are forwarded to the real terminal; DSR (`CSI 5 n`) is answered locally.
        let replies = String::from_utf8_lossy(&view.replies).into_owned();
        assert_eq!(replies, "\x1b[0n", "{replies:?}");
        let output = view.draw();
        let output_str = String::from_utf8_lossy(&output);
        assert!(output_str.contains("\x1b]11;?\x07\x1b[c\x1b[c"));
        assert!(output_str.contains("\x1b[>c"), "DA2 must be forwarded to the real terminal");
        assert_eq!(output_str.matches("\x1b[c").count(), 4, "DA1, CSI 0 c, DECID, CSI 0;1 c");
        // The real terminal's DA1 preserves Sixel (`;4`) when present and falls back to LOCAL_DA1 otherwise.
        let now = Instant::now();
        assert_eq!(view.input(b"\x1b]11;rgb:0/0/0\x07\x1b[?62;4;22c", false, now), b"\x1b]11;rgb:0/0/0\x07\x1b[?62;4c");
        assert_eq!(view.input(b"\x1b[?62;22c", false, now), b"\x1b[?6c");
    }

    #[test]
    fn negative_mouse_coordinates_never_reach_the_shell_as_keys() {
        // Some terminals report these when a drag passes the top or left
        // edge of the window.
        let now = Instant::now();
        for report in [&b"\x1b[<32;10;-2M"[..], b"\x1b[<32;-3;5M", b"\x1b[<0;-1;-1m"] {
            let mut view = Viewport::new((80, 5));
            view.draw();
            let out = view.input(report, false, now);
            assert!(out.is_empty(), "no mouse mode: {report:?} leaked {:?}", String::from_utf8_lossy(&out));
            let mut view = Viewport::new((80, 5));
            view.feed(b"\x1b[?1002h\x1b[?1006h");
            view.draw();
            let out = view.input(report, false, now);
            assert!(!out.contains(&b'-'), "mouse mode: {report:?} sent {:?}", String::from_utf8_lossy(&out));
            assert!(out.is_empty() || out.starts_with(b"\x1b[<"), "{report:?} sent {:?}", String::from_utf8_lossy(&out));
        }
        // The edge cell goes to a program that asked for the mouse, also
        // when the report is cut right after the sign.
        let mut view = Viewport::new((80, 5));
        view.feed(b"\x1b[?1002h\x1b[?1006h");
        view.draw();
        assert_eq!(view.input(b"\x1b[<32;10;-2M", false, now), b"\x1b[<32;10;1M");
        assert!(view.input(b"\x1b[<32;-", false, now).is_empty());
        assert_eq!(view.input(b"3;5M", false, now), b"\x1b[<32;1;5M");
        // A sign anywhere else is still not a mouse report.
        for bad in [&b"\x1b[<-32;1;1M"[..], b"\x1b[<32;--1;1M", b"\x1b[<32;1-;1M"] {
            assert!(!view.input(bad, false, now).starts_with(b"\x1b[<"), "{bad:?}");
        }
    }

    #[test]
    fn pixel_mouse_keeps_full_screen_coordinates_after_a_font_resize() {
        let mut view = Viewport::new((80, 5));
        view.feed(b"\x1b[?1000h\x1b[?1016h");
        let now = Instant::now();
        view.draw();
        assert!(view.input(b"\x1b[6;20;10t", false, now).is_empty());
        view.draw();
        assert_eq!(
            view.input(b"\x1b[<0;100;61M", false, now),
            b"\x1b[<0;100;61M"
        );
        view.resize((70, 4));
        assert!(String::from_utf8_lossy(&view.draw()).contains("\x1b[16t"));
        assert!(view.input(b"\x1b[<0;100;61M", false, now).is_empty());
        assert!(view.input(b"\x1b[6;30;10t", false, now).is_empty());
        view.draw();
        assert_eq!(
            view.input(b"\x1b[<0;100;61M", false, now),
            b"\x1b[<0;100;61M"
        );
        assert_eq!(
            view.input(b"\x1b[<0;100;29M", false, now),
            b"\x1b[<0;100;29M"
        );
        view.feed(b"\x1b[14t");
        assert!(String::from_utf8_lossy(&view.replies).contains("\x1b[4;120;700t"));
        assert!(String::from_utf8_lossy(&view.finish()).contains("\x1b[?1016l"));
    }

    #[test]
    fn viewport_patches_changed_cells_only_and_inspects_partial_rows_in_amber() {
        use crate::terminal::Color;
        let rgb = |u: RowUpdate| {
            let (r, g, b) = u.background();
            Color::Rgb(r, g, b)
        };
        let mut view = Viewport::new((120, 6));
        let mut reference = Viewport::new((120, 6));
        let mut tty = Terminal::with_size(120, 6);
        let mut full_tty = Terminal::with_size(120, 6);

        let middle = "═".repeat(90);
        let initial = format!("\x1b[2;1H[0] {middle} 00:00\x1b[3;1Hfull row before");
        view.feed(initial.as_bytes());
        reference.feed(initial.as_bytes());
        tty.feed(&view.draw());
        full_tty.feed(&reference.draw());

        // Sparse update on row 1 (col 1 and col 100): must not reprint the 90-col bar.
        view.feed(b"\x1b[2;2H1\x1b[2;100H9");
        reference.feed(b"\x1b[2;2H1\x1b[2;100H9");
        let delta = view.draw();
        assert!(!String::from_utf8_lossy(&delta).contains(&middle));
        assert!(delta.len() < 70, "expected sparse local draw, got {} bytes", delta.len());
        tty.feed(&delta);
        reference.invalidate();
        full_tty.feed(&reference.draw());
        assert!(tty.same_screen(&full_tty));

        // Enable inspect: sparse cell edit paints edited cells faint amber and
        // leaves untouched cells on the same row faint neutral gray.
        view.set_inspecting(true);
        tty.feed(&view.draw());
        assert_eq!(tty.cell(1, 10).unwrap().attr.bg, rgb(RowUpdate::Unchanged));

        view.feed(b"\x1b[2;2H2");
        reference.feed(b"\x1b[2;2H2");
        tty.feed(&view.draw());
        reference.invalidate();
        full_tty.feed(&reference.draw());
        assert_eq!(tty.cell(1, 1).unwrap().attr.bg, rgb(RowUpdate::Partial));
        assert_eq!(tty.cell(1, 10).unwrap().attr.bg, rgb(RowUpdate::Unchanged));

        // Partial edit on row 0 while inspect badge is active must preserve
        // per-cell partial highlighting instead of repainting all of row 0 amber.
        view.feed(b"\x1b[1;1Hheader: 0000000000000000");
        reference.feed(b"\x1b[1;1Hheader: 0000000000000000");
        tty.feed(&view.draw());
        view.feed(b"\x1b[1;9H1");
        reference.feed(b"\x1b[1;9H1");
        tty.feed(&view.draw());
        reference.invalidate();
        full_tty.feed(&reference.draw());
        assert_eq!(tty.cell(0, 8).unwrap().attr.bg, rgb(RowUpdate::Partial));
        assert_eq!(tty.cell(0, 0).unwrap().attr.bg, rgb(RowUpdate::Unchanged));

        // Turning inspect off restores exact application colors and screen state.
        view.set_inspecting(false);
        tty.feed(&view.draw());
        assert!(tty.same_screen(&full_tty));
    }

    #[test]
    fn clearing_to_a_single_prompt_erases_in_place_without_scrolling_blank_rows() {
        let mut view = Viewport::new((100, 30));
        let mut tty = Terminal::with_size(100, 30);
        view.badge = " test1:server ".into();
        view.feed(b"dev@server:~$ echo READY\r\nREADY\r\n$ ");
        tty.feed(&view.draw());
        view.feed(b"\x1b[H\x1b[2J$ ");
        let cleared = view.draw();
        let text = String::from_utf8_lossy(&cleared);
        assert!(
            !text.contains("\x1b[2S"),
            "single moving prompt plus blank rows must not scroll: {text:?}"
        );
        tty.feed(&cleared);
        assert_eq!(tty.screen_line(1), "");
        assert_eq!(tty.screen_line(2), "");
    }

    #[test]
    fn step4_mouse_kitty_empty_param_and_alt_screen_shift_pageup() {
        assert!(
            mouse_input(b"\x1b[97;;97u").is_none(),
            "kitty CSI with empty modifier must not be parsed as mouse"
        );
        let mut view = Viewport::new((40, 10));
        view.feed(b"\x1b[?1049h");
        let pass = view.input(b"\x1b[5;2~", false, Instant::now());
        assert_eq!(pass, b"\x1b[5;2~", "Shift+PageUp passes through in alt screen");
        assert_eq!(view.request.serial, 0);
        // Alert active hides the badge while keeping viewport contents.
        view.feed(b"\x1b[?1049lhello");
        view.badge = " host ".into();
        view.alert_active = true;
        let drawn = view.draw();
        let mut tty = Terminal::with_size(40, 10);
        tty.feed(&drawn);
        assert!(!tty.screen_line(0).contains("host"));
    }

    #[test]
    fn viewport_skips_badge_restore_and_redraw_when_row0_and_badge_unchanged() {
        let mut view = Viewport::new((80, 10));
        let mut tty = Terminal::with_size(80, 10);
        view.badge = " prod:web ".into();
        view.feed(b"\x1b[1;1Hheader row text\x1b[5;1Hstatus: idle");
        tty.feed(&view.draw());
        assert!(tty.screen_line(0).contains("prod:web"));

        // Update only row 4 while row 0 and badge are untouched.
        view.feed(b"\x1b[5;1Hstatus: busy");
        let delta = view.draw();
        let delta_text = String::from_utf8_lossy(&delta);
        assert!(
            !delta_text.contains("prod:web"),
            "unchanged badge should not be re-emitted on unrelated row updates: {delta_text:?}"
        );
        tty.feed(&delta);
        assert!(tty.screen_line(0).contains("prod:web"));
        assert_eq!(tty.screen_line(4), "status: busy");

        // Changing armed state re-emits the badge in the armed color.
        view.armed = true;
        let armed_delta = view.draw();
        assert!(String::from_utf8_lossy(&armed_delta).contains("48;5;130m prod:web "));
        tty.feed(&armed_delta);
        assert!(tty.screen_line(0).contains("prod:web"));

        // Changing row 0 restores and redraws the badge without corrupting row 0.
        view.armed = false;
        view.feed(b"\x1b[1;1Hupdated header ");
        let row0_delta = view.draw();
        tty.feed(&row0_delta);
        assert!(tty.screen_line(0).starts_with("updated header"));
        assert!(tty.screen_line(0).contains("prod:web"));
    }

    #[test]
    fn viewport_uses_ed_screen_clear_when_cheaper_than_per_row_erases() {
        let mut view = Viewport::new((80, 24));
        let mut tty = Terminal::with_size(80, 24);
        let mut fill = String::new();
        for r in 1..=24 {
            let _ = write!(fill, "\x1b[{r};1Hrow {r:02}: filled terminal content line");
        }
        view.feed(fill.as_bytes());
        tty.feed(&view.draw());

        view.feed(b"\x1b[H\x1b[2J$ ");
        let cleared = view.draw();
        let text = String::from_utf8_lossy(&cleared);
        assert!(
            text.contains("\x1b[H\x1b[J"),
            "expected ED clear when clearing full viewport to prompt, got: {text:?}"
        );
        assert!(cleared.len() < 90, "expected compact ED clear, got {} bytes", cleared.len());
        tty.feed(&cleared);
        assert_eq!(tty.screen_line(0), "$");
        for r in 1..24 {
            assert_eq!(tty.screen_line(r), "", "row {r} should be blank");
        }
    }

    #[test]
    fn viewport_multi_region_and_scrollbar_partial_scroll_round_trips() {
        // Multi-region split screen scrolling in opposite directions in one frame.
        let mut view = Viewport::new((60, 24));
        let mut reference = Viewport::new((60, 24));
        let mut tty = Terminal::with_size(60, 24);
        let mut full_tty = Terminal::with_size(60, 24);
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
        let build_split = |top_off: usize, bot_off: usize| {
            let mut s = String::from("\x1b[H\x1b[2J\x1b[1;1HTOP HEADER");
            for r in 1..=9 {
                let _ = write!(s, "\x1b[{};1H{}", r + 1, payload("top", r + top_off));
            }
            s.push_str("\x1b[11;1H=== SPLIT ===");
            for r in 11..=21 {
                let _ = write!(s, "\x1b[{};1H{}", r + 1, payload("bot", r + bot_off));
            }
            s.push_str("\x1b[23;1HFOOTER");
            s
        };
        let f1 = build_split(0, 2);
        view.feed(f1.as_bytes());
        reference.feed(f1.as_bytes());
        tty.feed(&view.draw());
        full_tty.feed(&reference.draw());

        let f2 = build_split(2, 1);
        view.feed(f2.as_bytes());
        reference.feed(f2.as_bytes());
        let delta = view.draw();
        let text = String::from_utf8_lossy(&delta);
        assert!(
            text.contains("\x1b[2;10r") && text.contains("\x1b[2S"),
            "expected top panel scroll-up in Viewport: {text:?}"
        );
        assert!(
            text.contains("\x1b[12;22r") && text.contains("\x1b[1T"),
            "expected bottom panel scroll-down in Viewport: {text:?}"
        );
        tty.feed(&delta);
        reference.invalidate();
        full_tty.feed(&reference.draw());
        assert!(tty.same_screen(&full_tty));

        // Scrollbar partial-match scroll in Viewport (bar at right edge col 59).
        let mut sb_view = Viewport::new((60, 12));
        let mut sb_ref = Viewport::new((60, 12));
        let mut sb_tty = Terminal::with_size(60, 12);
        let mut sb_full = Terminal::with_size(60, 12);
        let build_sb = |off: usize, thumb: usize| {
            let mut s = String::from("\x1b[H\x1b[2J\x1b[1;1HHEADER");
            for r in 1..11 {
                let bar = if (thumb..thumb + 3).contains(&r) { '█' } else { '│' };
                let body = payload("sb", r + off);
                let _ = write!(s, "\x1b[{};1H{:<59}{bar}", r + 1, body);
            }
            s.push_str("\x1b[12;1HFOOTER");
            s
        };
        let s1 = build_sb(0, 2);
        sb_view.feed(s1.as_bytes());
        sb_ref.feed(s1.as_bytes());
        sb_tty.feed(&sb_view.draw());
        sb_full.feed(&sb_ref.draw());

        let s2 = build_sb(2, 4);
        sb_view.feed(s2.as_bytes());
        sb_ref.feed(s2.as_bytes());
        let sb_delta = sb_view.draw();
        assert!(
            String::from_utf8_lossy(&sb_delta).contains("\x1b[2S"),
            "expected scrollbar partial scroll in Viewport"
        );
        sb_tty.feed(&sb_delta);
        sb_ref.invalidate();
        sb_full.feed(&sb_ref.draw());
        assert!(sb_tty.same_screen(&sb_full));
    }

    #[test]
    fn viewport_rejected_scroll_reuses_before_plans_with_active_pen() {
        let mut view = Viewport::new((40, 8));
        let mut reference = Viewport::new((40, 8));
        let mut tty = Terminal::with_size(40, 8);
        let mut full_tty = Terminal::with_size(40, 8);

        let before = "\x1b[1;1H\x1b[32mcolored row 0\x1b[0m\
                      \x1b[2;1Hrow-1\x1b[3;1Hrow-2\x1b[4;1Hrow-3\x1b[5;1Hrow-4";
        view.feed(before.as_bytes());
        reference.feed(before.as_bytes());
        tty.feed(&view.draw());
        full_tty.feed(&reference.draw());

        // Row 0 changes while staying green (non-default pen at row 1 entry),
        // and rows 1..=4 shift by 1 with short text so scroll control costs more
        // than in-place patching (scroll candidate is rejected and cached).
        let after = "\x1b[1;1H\x1b[32mcolored row X\x1b[0m\
                     \x1b[2;1Hrow-2\x1b[3;1Hrow-3\x1b[4;1Hrow-4\x1b[5;1Hrow-5";
        view.feed(after.as_bytes());
        reference.feed(after.as_bytes());
        let delta = view.draw();
        tty.feed(&delta);
        reference.invalidate();
        full_tty.feed(&reference.draw());
        assert!(tty.same_screen(&full_tty));
    }

    #[test]
    fn extended_backspace_interoperates_with_legacy_sessions() {
        let mut view = Viewport::new((80, 5));
        let now = Instant::now();
        assert_eq!(view.input(b"\x7f\x08", false, now), b"\x7f\x08");
        assert_eq!(view.input(b"\x1b[127u\x1b[127;65:2u\x1b[127;1:3u", false, now), b"\x7f\x7f");
        assert!(view.input(b"\x1b[127;", false, now).is_empty());
        assert_eq!(view.input(b"1u", false, now), b"\x7f");
        let modified = b"\x1b[127;2u\x1b[127;5u";
        assert_eq!(view.input(modified, false, now), modified);
        let paste = b"\x1b[200~\x1b[127u\x1b[201~";
        assert_eq!(view.input(paste, false, now), paste);
        assert_eq!(view.input(b"\x1b[127u", true, now), b"\x1b[127u");
        view.feed(b"\x1b[>4;2m");
        assert_eq!(view.input(b"\x1b[127u", false, now), b"\x1b[127u");
        view.feed(b"\x1b[>4;0m\x1b[>1u");
        assert_eq!(view.input(b"\x1b[127u", false, now), b"\x1b[127u");
        view.feed(b"\x1b[<u");
        assert_eq!(view.input(b"\x1b[127u", false, now), b"\x7f");
    }

    #[test]
    fn narrow_history_view_keeps_its_scroll_indicator() {
        let mut view = Viewport::new((36, 5));
        view.badge = " a-long-session-name:remote.example ".into();
        view.feed(b"history\x1b[?25l");
        view.status(ScrollStatus { serial: 0, offset: 10 });
        let mut tty = Terminal::with_size(36, 5);
        tty.feed(&view.draw());
        assert_eq!(tty.screen_line(0).split_whitespace().collect::<Vec<_>>(), ["history", "[scroll", "+10]"]);

        view.status(ScrollStatus { serial: 0, offset: 0 });
        tty.feed(&view.draw());
        assert_eq!(tty.screen_line(0), "history");
    }

    /// Bug #13 (a495e0a): Exhaustive proof over all `u16` button codes (`0..=65535`)
    /// that only vertical wheel buttons (64, 65 with optional Shift/Meta/Ctrl bits)
    /// scroll vertically, and horizontal wheel (66, 67) never scrolls.
    #[test]
    fn prop_13_wheel_lines_exhaustive_u16() {
        for button in 0u16..=u16::MAX {
            let base = button & !(4 | 8 | 16);
            let expected = match base {
                64 => Some(3),
                65 => Some(-3),
                _ => None,
            };
            assert_eq!(wheel_lines(button), expected, "button={button} base={base}");
        }
    }

    /// Bug #36 (4e626b3): Exhaustive property for `legacy_backspace` over all
    /// modifier bitmasks (1..=255) and event types (none, press=1, repeat=2, release=3).
    #[test]
    fn prop_36_legacy_backspace_exhaustive() {
        assert_eq!(legacy_backspace(b"\x1b[127u"), Some(true));
        for m in 1u16..=255 {
            let lock_only = ((m - 1) & !(64 | 128)) == 0;
            let press = format!("\x1b[127;{m}u");
            let expected_press = lock_only.then_some(true);
            assert_eq!(legacy_backspace(press.as_bytes()), expected_press, "m={m}");
            for ev in 1u8..=3 {
                let seq = format!("\x1b[127;{m}:{ev}u");
                let expected = if !lock_only {
                    None
                } else if ev == 3 {
                    Some(false)
                } else {
                    Some(true)
                };
                assert_eq!(legacy_backspace(seq.as_bytes()), expected, "m={m} ev={ev}");
            }
        }
    }

    /// Bug #38 (4e626b3) & Bug #23 (3bbb1be): Narrow history keeps `[scroll +N]`
    /// and `alert_active` suppresses badge on row 0.
    #[test]
    fn prop_23_38_narrow_scroll_badge_and_alert_suppression() {
        for cols in [35u16, 40, 60, 100] {
            let mut view = Viewport::new((cols, 5));
            view.badge = " very-long-session-name:very-long-hostname.example.com ".into();
            view.feed(b"content\x1b[?25l");
            view.status(ScrollStatus { serial: 0, offset: 7 });
            let mut tty = Terminal::with_size(cols, 5);
            tty.feed(&view.draw());
            assert!(
                tty.screen_line(0).contains("[scroll +7]"),
                "cols={cols} lost scroll indicator: {:?}",
                tty.screen_line(0)
            );
            view.alert_active = true;
            view.dirty = true;
            tty.feed(&view.draw());
            assert!(
                !tty.screen_line(0).contains("[scroll +7]"),
                "alert_active failed to suppress badge at cols={cols}"
            );
        }
    }

    #[test]
    fn viewport_declrmm_probe_and_split_pane_scroll() {
        let mut view = Viewport::new((40, 10));
        let init = view.draw();
        let init_str = String::from_utf8_lossy(&init);
        assert!(init_str.contains("\x1b[16t"), "must probe cell pixel size");
        assert!(init_str.contains("\x1b[?69$p"), "must probe DECLRMM support via DECRQM");

        // Host confirms DECLRMM support (`status = 2`, reset/supported); reply consumed locally.
        let now = Instant::now();
        assert!(view.input(b"\x1b[?69;2$y", false, now).is_empty());
        assert!(view.declrmm_supported);

        // Draw a 50:50 split pane: left pane cols 0..19, vertical bar col 19, right pane cols 20..40.
        let left_line = |n: usize| -> String {
            let word = ["alpha", "bravo", "charl", "delta", "echo_", "foxtr", "golf_", "hotel", "india", "julie", "kilo_"][n % 11];
            format!("{n:02}-{word}-{:04x}-left", (n * 7919 + 13) & 0xffff)
        };
        let mut frame1 = String::from("\x1b[H\x1b[2J");
        for r in 0..10 {
            let _ = write!(frame1, "\x1b[{};1H{:<19}|R{r:02}-right-static---", r + 1, left_line(r));
        }
        view.feed(frame1.as_bytes());
        let _ = view.draw();

        // Scroll ONLY the left pane up by 1 line while right pane stays identical.
        let mut frame2 = String::new();
        for r in 0..9 {
            let _ = write!(frame2, "\x1b[{};1H{:<19}", r + 1, left_line(r + 1));
        }
        let _ = write!(frame2, "\x1b[10;1H{:<19}", left_line(10));
        view.feed(frame2.as_bytes());
        let delta = view.draw();
        let delta_str = String::from_utf8_lossy(&delta);
        assert!(delta_str.contains("\x1b[?69h"), "expected DECLRMM enable on split-pane scroll: {delta_str:?}");
        assert!(delta_str.contains("\x1b[1;13s"), "expected minimal DECSLRM left pane 1..13: {delta_str:?}");
        assert!(delta_str.contains("\x1b[1S"), "expected hardware scroll-up inside split pane: {delta_str:?}");
        assert!(delta_str.contains("\x1b[?69l"), "must disable DECLRMM after split scroll: {delta_str:?}");
        assert!(!delta_str.contains("01-bravo"), "scrolled rows 1..9 must be reused via DECLRMM, not redrawn");
        assert!(delta_str.contains("10-kilo_"), "newly revealed bottom row must be painted");

        // When host reports DECLRMM unsupported (`status = 0`), fall back cleanly without `?69h`.
        let mut view2 = Viewport::new((40, 10));
        let _ = view2.draw();
        assert!(view2.input(b"\x1b[?69;0$y", false, now).is_empty());
        assert!(!view2.declrmm_supported);
        view2.feed(frame1.as_bytes());
        let _ = view2.draw();
        view2.feed(frame2.as_bytes());
        let delta2 = view2.draw();
        assert!(!String::from_utf8_lossy(&delta2).contains("\x1b[?69h"));
    }

    #[test]
    fn viewport_mode_2048_in_band_resize_and_finish_cleanup() {
        let mut view = Viewport::new((80, 24));
        let _ = view.draw();
        let now = Instant::now();
        // Report cell size 8x16 px (CSI 6;16;8 t).
        assert!(view.input(b"\x1b[6;16;8t", false, now).is_empty());
        assert_eq!(view.cell_size, (8, 16));

        // Enable Mode 2048 (in-band resize) + Mode 2027 + Mode 2031 + progress bar + pointer + Kitty graphic.
        view.feed(b"\x1b[?2048h\x1b[?2027h\x1b[?2031h\x1b]9;4;1;60\x07\x1b]22;pointer\x07\x1b_Ga=T,f=100,i=1,c=2,r=1;iVBORw==\x1b\\");
        let drawn = view.draw();
        let drawn_str = String::from_utf8_lossy(&drawn);
        assert!(!drawn_str.contains("\x1b[?2048h"), "Viewport synthesizes CSI 48 t itself; must not duplicate via physical ?2048h");
        assert!(drawn_str.contains("\x1b[?2027h"));
        assert!(drawn_str.contains("\x1b[?2031h"));
        assert!(drawn_str.contains("\x1b]9;4;1;60\x07"));
        assert!(drawn_str.contains("\x1b]22;pointer\x1b\\"));
        // Graphics must NOT be emitted twice on the initial draw.
        assert_eq!(drawn_str.matches("\x1b_Ga=t,i=1").count(), 1, "double-emitted Kitty image on first frame: {drawn_str:?}");
        // Initial Mode 2048 notification emitted automatically upon enabling.
        let initial_reply = String::from_utf8_lossy(&view.replies).into_owned();
        assert!(initial_reply.contains("\x1b[48;24;80;384;640t"), "got {initial_reply:?}");
        view.replies.clear();

        // Resizing emits updated CSI 48 report with pixel dimensions.
        view.resize((100, 30));
        let resize_reply = String::from_utf8_lossy(&view.replies).into_owned();
        assert_eq!(resize_reply, "\x1b[48;30;100;480;800t");

        // Detach/finish cleans up every mode and stateful extension.
        let finish = view.finish();
        let finish_str = String::from_utf8_lossy(&finish);
        assert!(finish_str.contains("\x1b[?69l"));
        assert!(finish_str.contains("\x1b[?2027l"));
        assert!(finish_str.contains("\x1b[?2031l"));
        assert!(finish_str.contains("\x1b[?2048l"));
        assert!(finish_str.contains("\x1b]9;4;0\x07"));
        assert!(finish_str.contains("\x1b]22;\x1b\\"));
        assert!(finish_str.contains("\x1b_Ga=d,d=A,q=2\x1b\\"));
    }

    #[test]
    fn viewport_passthrough_mode_inspects_without_hijacking_scroll_or_wheel() {
        let mut view = Viewport::new_passthrough((80, 10));
        assert!(!view.server_scroll());
        view.set_inspecting(true);
        view.feed(b"tmux pane line\r\n");
        let out = view.draw();
        assert!(String::from_utf8_lossy(&out).contains("[inspect]"));
        let now = Instant::now();
        // Shift+PageUp and SGR wheel pass straight through to tmux instead of entering rsh scroll.
        assert_eq!(view.input(b"\x1b[5;2~", false, now), b"\x1b[5;2~");
        assert!(!view.interactive);
        assert_eq!(view.request.position, 0);
        // Enable mouse in remote tmux: wheel event forwards cleanly without local scroll.
        view.feed(b"\x1b[?1000h\x1b[?1006h");
        assert_eq!(view.input(b"\x1b[<64;10;5M", false, now), b"\x1b[<64;10;5M");
        assert!(!view.interactive);
    }

    #[test]
    fn viewport_forwards_dcs_xtgettcap_decrqss_xtversion_and_theme_query() {
        let mut view = Viewport::new((80, 10));
        let _ = view.draw();
        view.feed(b"\x1bP+q544e\x1b\\\x1bP$qm\x1b\\\x1b[>0q\x1b[?996n\x1b[=c");
        let drawn = view.draw();
        let s = String::from_utf8_lossy(&drawn);
        assert!(s.contains("\x1bP+q544e\x1b\\"), "XTGETTCAP missing: {s:?}");
        assert!(s.contains("\x1bP$qm\x1b\\"), "DECRQSS missing: {s:?}");
        assert!(s.contains("\x1b[>0q"), "XTVERSION missing: {s:?}");
        assert!(s.contains("\x1b[?996n"), "CSI ? 996 n theme query missing: {s:?}");
        assert!(s.contains("\x1b[=c"), "DA3 missing: {s:?}");
    }

    #[test]
    fn viewport_preserves_large_osc52_above_256kib_without_truncation() {
        let mut view = Viewport::new((80, 10));
        let _ = view.draw();
        let payload = "A".repeat(512 * 1024);
        let seq = format!("\x1b]52;c;{payload}\x07");
        view.feed(seq.as_bytes());
        let drawn = view.draw();
        assert!(
            String::from_utf8_lossy(&drawn).contains(&seq),
            "512 KiB OSC 52 must pass through Effects without truncation (drawn len = {})",
            drawn.len()
        );
    }

    #[test]
    fn reviewer_regression_passthrough_mouse_off_and_wide_declrmm_boundary() {
        // 1. Passthrough viewport (`--tmux --inspect`) must NOT force mouse tracking when tmux has mouse off.
        let mut pt = Viewport::new_passthrough((80, 10));
        pt.set_inspecting(true);
        pt.feed(b"plain tmux\r\n");
        let drawn = pt.draw();
        let s = String::from_utf8_lossy(&drawn);
        assert!(!s.contains("\x1b[?1000h"), "passthrough viewport must not enable mouse when remote mouse is off: {s:?}");

        // 2. Wide CJK glyph straddling split margin must reject DECLRMM split-scroll candidate.
        let mut view = Viewport::new((40, 10));
        let _ = view.draw();
        let now = Instant::now();
        assert!(view.input(b"\x1b[?69;2$y", false, now).is_empty());
        let mut f1 = String::from("\x1b[H\x1b[2J");
        for r in 0..10 {
            let _ = write!(f1, "\x1b[{};1H{:02}-abcdefghi한|RIGHT-{r:02}-static", r + 1, r);
        }
        view.feed(f1.as_bytes());
        let _ = view.draw();
        // Scroll cols 0..12 while `한` sits across cols 12..13 (boundary straddle if col_hi lands on 13).
        let mut f2 = String::new();
        for r in 0..9 {
            let _ = write!(f2, "\x1b[{};1H{:02}-abcdefghi", r + 1, r + 1);
        }
        let _ = write!(f2, "\x1b[10;1H10-abcdefghi");
        view.feed(f2.as_bytes());
        let delta = view.draw();
        assert!(
            !String::from_utf8_lossy(&delta).contains("\x1b[?69h"),
            "must not emit DECLRMM when wide glyph touches margin boundary"
        );
    }

    #[test]
    fn scroll_navigation_keys_support_line_step_home_and_end() {
        let mut view = Viewport::new((80, 24));
        let _ = view.draw();
        let now = Instant::now();

        // While live, Up/Down/Home/End pass through to the remote shell untouched.
        assert_eq!(view.input(b"\x1b[A", false, now), b"\x1b[A");
        assert_eq!(view.input(b"\x1b[B", false, now), b"\x1b[B");
        assert_eq!(view.input(b"\x1b[H", false, now), b"\x1b[H");
        assert_eq!(view.input(b"\x1b[F", false, now), b"\x1b[F");

        // Shift+Home enters scroll mode and jumps to top of history.
        assert!(view.input(b"\x1b[1;2H", false, now).is_empty());
        assert!(view.scrolling);
        let req_top = view.request;
        assert_eq!(req_top.position, i64::from(i32::MAX / 2));

        // While scrolled, Shift+Down steps -1 and Shift+Up steps +1.
        assert!(view.input(b"\x1b[1;2B", false, now).is_empty());
        assert_eq!(view.request.position, req_top.position - 1);
        assert!(view.input(b"\x1b[1;2A", false, now).is_empty());
        assert_eq!(view.request.position, req_top.position);

        // End returns to live cleanly.
        assert!(view.input(b"\x1b[F", false, now).is_empty());
        assert!(!view.scrolling);
        assert_eq!(view.request.position, 0);
        assert_eq!(view.request.reset, view.request.serial);

        // Shift+Up enters scroll mode by 1 line; plain Up returns to live and reaches the shell.
        assert!(view.input(b"\x1b[1;2A", false, now).is_empty());
        assert!(view.scrolling);
        assert_eq!(view.request.position, 1);
        assert_eq!(view.input(b"\x1b[A", false, now), b"\x1b[A");
        assert!(!view.scrolling);

        // Shift+PageUp -> Home -> Shift+End round-trip.
        assert!(view.input(b"\x1b[5;2~", false, now).is_empty());
        assert!(view.scrolling);
        let pos_after_page = view.request.position;
        assert_eq!(pos_after_page, 23);
        assert!(view.input(b"\x1b[H", false, now).is_empty());
        assert_eq!(view.request.position, pos_after_page + i64::from(i32::MAX / 2));
        assert!(view.input(b"\x1b[1;2F", false, now).is_empty());
        assert!(!view.scrolling);
    }

    #[test]
    fn live_view_leaves_the_hidden_caret_at_the_remote_input_position() {
        let mut view = Viewport::new((80, 5));
        let mut tty = Terminal::with_size(80, 5);
        view.badge = " session:host ".into();
        view.feed("\x1b[?25l\x1b[2;1H> 한글\x1b[5;1Hstatus\x1b[2;7H".as_bytes());
        tty.feed(&view.draw());
        assert_eq!(tty.screen_line(1), "> 한글");
        assert_eq!(tty.cursor(), (1, 6));
        assert!(!tty.cursor_visible());

        view.feed(b"\x1b[2;5H");
        tty.feed(&view.draw());
        assert_eq!(tty.cursor(), (1, 4));
        assert!(!tty.cursor_visible());
    }
}
