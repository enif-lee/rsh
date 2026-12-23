//! Modern and non-standard terminal-over-SSH extensions:
//! - Phase 1: Stateful OSC side-state (`OSC 9;4` progress bar, `OSC 7`/`9;9` CWD,
//!   `OSC 4/10/11/12/104/110/111/112` dynamic palette/colors, `OSC 22` pointer
//!   shape, `OSC 1337` badges/user vars) with restore on reattach and cleanup on detach.
//! - Phase 2: Nested multiplexer DCS passthrough (`DCS tmux;`, GNU `screen`),
//!   extended payload limits (`OSC 52`, inline images), and modern mode helpers.
//! - Phase 3: Position-anchored shell integration (`OSC 133;A/B/C/D`, `OSC 633`).
//! - Phase 4: Inline graphics (`APC \x1b_G` Kitty Graphics incl. `U=1` placeholders,
//!   `DCS ... q` Sixel, `OSC 1337;File=` iTerm2) with bounded LRU storage,
//!   scroll tracking, and reattach re-emission.
//! - Phase 5: Position-anchored Kitty text sizing (`OSC 66`).

use crate::proto::{Reader, Writer};
use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;

/// Maximum size of a single inline image or large OSC 52 clipboard payload.
pub const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum size of an OSC 52 clipboard sequence (4 MiB, decoupled from 256 KiB control cap).
pub const MAX_OSC52_BYTES: usize = 4 * 1024 * 1024;
/// Total LRU budget for stored inline graphics per session.
pub const MAX_GRAPHICS_BYTES: usize = 32 * 1024 * 1024;
/// Maximum distinct images retained per session.
pub const MAX_IMAGES: usize = 256;
/// Maximum active direct placements retained per session.
pub const MAX_PLACEMENTS: usize = 512;
/// Maximum DCS query/passthrough payload forwarded through `Effects`.
pub const MAX_DCS_EFFECT: usize = 64 * 1024;
/// Maximum anchored prompt marks retained (live + scrollback).
pub const MAX_PROMPT_MARKS: usize = 4096;
/// Maximum lines of prompt mark history retained (matches max server scrollback).
pub const MAX_PROMPT_HISTORY: usize = crate::terminal::MAX_SCROLLBACK_LIMIT;
/// Maximum anchored OSC 66 text-sizing spans retained.
pub const MAX_SIZED_SPANS: usize = 256;

const MAX_CWD_LEN: usize = 4096;
const MAX_SHAPE_LEN: usize = 128;
const MAX_COLOR_SPEC_LEN: usize = 64;
const MAX_PALETTE_ENTRIES: usize = 256;
const MAX_BADGE_LEN: usize = 1024;
const MAX_USER_VARS: usize = 64;
const MAX_USER_VAR_KEY: usize = 128;
const MAX_USER_VAR_VAL: usize = 1024;
const MAX_MARK_BODY: usize = 512;
const MAX_SIZED_RAW: usize = 4096;
const DEFAULT_CELL_W: u16 = 8;
const DEFAULT_CELL_H: u16 = 16;

/// Strips ASCII control characters (`< 0x20`, `0x7f`) and truncates to `max_bytes`
/// on a UTF-8 boundary so re-emitted OSC strings can never inject escapes.
pub fn sanitize_osc_value(raw: &[u8], max_bytes: usize) -> String {
    let text = String::from_utf8_lossy(raw);
    let mut out = String::with_capacity(text.len().min(max_bytes));
    for ch in text.chars() {
        if ch.is_control() {
            continue;
        }
        if out.len() + ch.len_utf8() > max_bytes {
            break;
        }
        out.push(ch);
    }
    out
}

/// How an OSC sequence should be routed by `Effects` / `Terminal`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OscRoute {
    /// Absorbed into `SideState` (emitted via diff/restore, never duplicated in raw `Effects`).
    State,
    /// Query (e.g. `OSC 4;0;?`, `OSC 10;?`) that must reach the physical terminal.
    Query,
    /// Anchored to cursor coordinates (`OSC 133`, `OSC 633`, `OSC 66`, `OSC 1337;File=`).
    Anchored,
    /// One-shot non-stateful OSC (e.g. `OSC 9;<msg>`, `OSC 777`, `OSC 99`, `OSC 52`, unknown).
    PassThrough,
}

/// Session-scoped stateful OSC side state (Phase 1).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SideState {
    /// `OSC 9;4;<state>;<pct>`: state in 1..=4, pct in 0..=100; None when cleared (state 0).
    pub progress: Option<(u8, u8)>,
    /// `OSC 7` / `OSC 9;9` / `OSC 1337;CurrentDir`: last reported working directory URI/path.
    pub cwd: Option<String>,
    /// `OSC 22;<shape>`: active pointer shape.
    pub pointer_shape: Option<String>,
    /// `OSC 4;<index>;<spec>`: overridden palette entries (`0..=255`).
    pub palette: BTreeMap<u16, String>,
    /// `OSC 10` (fg), `OSC 11` (bg), `OSC 12` (cursor color).
    pub dynamic_colors: [Option<String>; 3],
    /// `OSC 1337;SetBadgeFormat=<b64>`.
    pub iterm_badge: Option<String>,
    /// `OSC 1337;SetUserVar=<key>=<val>`.
    pub iterm_user_vars: BTreeMap<String, String>,
}

impl SideState {
    pub fn is_empty(&self) -> bool {
        self.progress.is_none()
            && self.cwd.is_none()
            && self.pointer_shape.is_none()
            && self.palette.is_empty()
            && self.dynamic_colors.iter().all(Option::is_none)
            && self.iterm_badge.is_none()
            && self.iterm_user_vars.is_empty()
    }

    /// Parses and applies an OSC parameter slice, returning how the caller should route it.
    pub fn apply_osc(&mut self, params: &[&[u8]]) -> OscRoute {
        let Some(&first) = params.first() else {
            return OscRoute::PassThrough;
        };
        match first {
            b"133" | b"633" | b"66" => OscRoute::Anchored,
            b"7" => {
                let joined = params[1..].join(&b';');
                let val = sanitize_osc_value(&joined, MAX_CWD_LEN);
                self.cwd = (!val.is_empty()).then_some(val);
                OscRoute::State
            }
            b"9" => {
                match params.get(1).copied() {
                    Some(b"4") => {
                        let state = params
                            .get(2)
                            .and_then(|s| std::str::from_utf8(s).ok())
                            .and_then(|s| s.parse::<u8>().ok())
                            .unwrap_or(0);
                        if state == 0 {
                            self.progress = None;
                        } else if state <= 4 {
                            let pct = params
                                .get(3)
                                .and_then(|s| std::str::from_utf8(s).ok())
                                .and_then(|s| s.parse::<u8>().ok())
                                .unwrap_or(0)
                                .min(100);
                            self.progress = Some((state, pct));
                        }
                        OscRoute::State
                    }
                    Some(b"9") => {
                        let joined = if params.len() > 2 { params[2..].join(&b';') } else { Vec::new() };
                        let val = sanitize_osc_value(&joined, MAX_CWD_LEN);
                        self.cwd = (!val.is_empty()).then_some(val);
                        OscRoute::State
                    }
                    _ => OscRoute::PassThrough, // OSC 9;<notification>
                }
            }
            b"22" => {
                let raw = params.get(1).copied().unwrap_or(&[]);
                if raw == b"?" {
                    return OscRoute::Query;
                }
                let val = sanitize_osc_value(raw, MAX_SHAPE_LEN);
                self.pointer_shape = (!val.is_empty()).then_some(val);
                OscRoute::State
            }
            b"4" => {
                let mut i = 1;
                let mut any_query = false;
                let mut any_state = false;
                while i + 1 < params.len() {
                    let idx = std::str::from_utf8(params[i]).ok().and_then(|s| s.parse::<u16>().ok());
                    let spec = params[i + 1];
                    if spec == b"?" {
                        any_query = true;
                    } else if let Some(idx) = idx.filter(|&n| n < MAX_PALETTE_ENTRIES as u16) {
                        let val = sanitize_osc_value(spec, MAX_COLOR_SPEC_LEN);
                        if !val.is_empty() {
                            self.palette.insert(idx, val);
                            any_state = true;
                        }
                    }
                    i += 2;
                }
                if any_query {
                    OscRoute::Query
                } else if any_state {
                    OscRoute::State
                } else {
                    OscRoute::PassThrough
                }
            }
            b"104" => {
                if params.len() <= 1 || params[1].is_empty() {
                    self.palette.clear();
                } else {
                    for p in &params[1..] {
                        if let Some(idx) = std::str::from_utf8(p).ok().and_then(|s| s.parse::<u16>().ok()) {
                            self.palette.remove(&idx);
                        }
                    }
                }
                OscRoute::State
            }
            b"10" | b"11" | b"12" => {
                let base = match first {
                    b"10" => 0,
                    b"11" => 1,
                    _ => 2,
                };
                let mut any_query = false;
                let mut any_state = false;
                for (off, spec) in params[1..].iter().enumerate() {
                    let slot = base + off;
                    if slot >= 3 {
                        break;
                    }
                    if *spec == b"?" {
                        any_query = true;
                    } else {
                        let val = sanitize_osc_value(spec, MAX_COLOR_SPEC_LEN);
                        if !val.is_empty() {
                            self.dynamic_colors[slot] = Some(val);
                            any_state = true;
                        }
                    }
                }
                if any_query {
                    OscRoute::Query
                } else if any_state {
                    OscRoute::State
                } else {
                    OscRoute::PassThrough
                }
            }
            b"110" => {
                self.dynamic_colors[0] = None;
                OscRoute::State
            }
            b"111" => {
                self.dynamic_colors[1] = None;
                OscRoute::State
            }
            b"112" => {
                self.dynamic_colors[2] = None;
                OscRoute::State
            }
            b"1337" => {
                let Some(&sub) = params.get(1) else {
                    return OscRoute::PassThrough;
                };
                if sub.starts_with(b"File=") {
                    return OscRoute::Anchored;
                }
                let joined_sub = params[1..].join(&b';');
                if let Some(rest) = joined_sub.strip_prefix(b"CurrentDir=") {
                    let val = sanitize_osc_value(rest, MAX_CWD_LEN);
                    self.cwd = (!val.is_empty()).then_some(val);
                    return OscRoute::State;
                }
                if let Some(rest) = sub.strip_prefix(b"SetBadgeFormat=") {
                    let val = sanitize_osc_value(rest, MAX_BADGE_LEN);
                    self.iterm_badge = (!val.is_empty()).then_some(val);
                    return OscRoute::State;
                }
                if let Some(rest) = sub.strip_prefix(b"SetUserVar=") {
                    if let Some(eq) = rest.iter().position(|&b| b == b'=') {
                        let key = sanitize_osc_value(&rest[..eq], MAX_USER_VAR_KEY);
                        let val = sanitize_osc_value(&rest[eq + 1..], MAX_USER_VAR_VAL);
                        if !key.is_empty() {
                            if val.is_empty() {
                                self.iterm_user_vars.remove(&key);
                            } else if self.iterm_user_vars.contains_key(&key)
                                || self.iterm_user_vars.len() < MAX_USER_VARS
                            {
                                self.iterm_user_vars.insert(key, val);
                            }
                        }
                    }
                    return OscRoute::State;
                }
                OscRoute::PassThrough
            }
            _ => OscRoute::PassThrough,
        }
    }

    /// Emits all currently active side-state sequences (attach / reattach / full repaint).
    pub fn emit_restore(&self, out: &mut Vec<u8>) {
        if let Some((state, pct)) = self.progress {
            let _ = write!(
                ByteWriter(out),
                "\x1b]9;4;{state};{pct}\x07"
            );
        }
        if let Some(cwd) = &self.cwd {
            if cwd.starts_with("file://") {
                let _ = write!(ByteWriter(out), "\x1b]7;{cwd}\x1b\\");
            } else {
                let _ = write!(ByteWriter(out), "\x1b]9;9;{cwd}\x1b\\");
            }
        }
        if let Some(shape) = &self.pointer_shape {
            let _ = write!(ByteWriter(out), "\x1b]22;{shape}\x1b\\");
        }
        for (&idx, spec) in &self.palette {
            let _ = write!(ByteWriter(out), "\x1b]4;{idx};{spec}\x1b\\");
        }
        for (slot, code) in [10u8, 11, 12].into_iter().enumerate() {
            if let Some(spec) = &self.dynamic_colors[slot] {
                let _ = write!(ByteWriter(out), "\x1b]{code};{spec}\x1b\\");
            }
        }
        if let Some(badge) = &self.iterm_badge {
            let _ = write!(ByteWriter(out), "\x1b]1337;SetBadgeFormat={badge}\x07");
        }
        for (k, v) in &self.iterm_user_vars {
            let _ = write!(ByteWriter(out), "\x1b]1337;SetUserVar={k}={v}\x07");
        }
    }

    /// Emits only the differences from `prev` to `self` (incremental frames).
    pub fn emit_diff(&self, prev: &Self, out: &mut Vec<u8>) {
        if self.progress != prev.progress {
            match self.progress {
                Some((state, pct)) => {
                    let _ = write!(ByteWriter(out), "\x1b]9;4;{state};{pct}\x07");
                }
                None => out.extend_from_slice(b"\x1b]9;4;0\x07"),
            }
        }
        if self.cwd != prev.cwd {
            if let Some(cwd) = &self.cwd {
                if cwd.starts_with("file://") {
                    let _ = write!(ByteWriter(out), "\x1b]7;{cwd}\x1b\\");
                } else {
                    let _ = write!(ByteWriter(out), "\x1b]9;9;{cwd}\x1b\\");
                }
            }
        }
        if self.pointer_shape != prev.pointer_shape {
            match &self.pointer_shape {
                Some(shape) => {
                    let _ = write!(ByteWriter(out), "\x1b]22;{shape}\x1b\\");
                }
                None => out.extend_from_slice(b"\x1b]22;\x1b\\"),
            }
        }
        if self.palette != prev.palette {
            if self.palette.is_empty() {
                out.extend_from_slice(b"\x1b]104\x1b\\");
            } else {
                for &idx in prev.palette.keys() {
                    if !self.palette.contains_key(&idx) {
                        let _ = write!(ByteWriter(out), "\x1b]104;{idx}\x1b\\");
                    }
                }
                for (&idx, spec) in &self.palette {
                    if prev.palette.get(&idx) != Some(spec) {
                        let _ = write!(ByteWriter(out), "\x1b]4;{idx};{spec}\x1b\\");
                    }
                }
            }
        }
        for (slot, (set_code, reset_code)) in [(10u8, 110u8), (11, 111), (12, 112)].into_iter().enumerate() {
            if self.dynamic_colors[slot] != prev.dynamic_colors[slot] {
                match &self.dynamic_colors[slot] {
                    Some(spec) => {
                        let _ = write!(ByteWriter(out), "\x1b]{set_code};{spec}\x1b\\");
                    }
                    None => {
                        let _ = write!(ByteWriter(out), "\x1b]{reset_code}\x1b\\");
                    }
                }
            }
        }
        if self.iterm_badge != prev.iterm_badge {
            let badge = self.iterm_badge.as_deref().unwrap_or("");
            let _ = write!(ByteWriter(out), "\x1b]1337;SetBadgeFormat={badge}\x07");
        }
        if self.iterm_user_vars != prev.iterm_user_vars {
            for k in prev.iterm_user_vars.keys() {
                if !self.iterm_user_vars.contains_key(k) {
                    let _ = write!(ByteWriter(out), "\x1b]1337;SetUserVar={k}=\x07");
                }
            }
            for (k, v) in &self.iterm_user_vars {
                if prev.iterm_user_vars.get(k) != Some(v) {
                    let _ = write!(ByteWriter(out), "\x1b]1337;SetUserVar={k}={v}\x07");
                }
            }
        }
    }

    /// Emits cleanup sequences on detach / exit so no remote side-state leaks
    /// into the user's local terminal.
    pub fn emit_reset(&self, out: &mut Vec<u8>) {
        if self.progress.is_some() {
            out.extend_from_slice(b"\x1b]9;4;0\x07");
        }
        if self.pointer_shape.is_some() {
            out.extend_from_slice(b"\x1b]22;\x1b\\");
        }
        if !self.palette.is_empty() {
            out.extend_from_slice(b"\x1b]104\x1b\\");
        }
        for (slot, reset_code) in [110u8, 111, 112].into_iter().enumerate() {
            if self.dynamic_colors[slot].is_some() {
                let _ = write!(ByteWriter(out), "\x1b]{reset_code}\x1b\\");
            }
        }
        if self.iterm_badge.is_some() {
            out.extend_from_slice(b"\x1b]1337;SetBadgeFormat=\x07");
        }
        for k in self.iterm_user_vars.keys() {
            let _ = write!(ByteWriter(out), "\x1b]1337;SetUserVar={k}=\x07");
        }
    }

    pub fn save(&self, w: &mut Writer) {
        match self.progress {
            Some((s, p)) => {
                w.u8(1).u8(s).u8(p);
            }
            None => {
                w.u8(0);
            }
        }
        w.str(self.cwd.as_deref().unwrap_or(""));
        w.str(self.pointer_shape.as_deref().unwrap_or(""));
        w.u16(self.palette.len().min(MAX_PALETTE_ENTRIES) as u16);
        for (&idx, spec) in self.palette.iter().take(MAX_PALETTE_ENTRIES) {
            w.u16(idx).str(spec);
        }
        for c in &self.dynamic_colors {
            w.str(c.as_deref().unwrap_or(""));
        }
        w.str(self.iterm_badge.as_deref().unwrap_or(""));
        w.u16(self.iterm_user_vars.len().min(MAX_USER_VARS) as u16);
        for (k, v) in self.iterm_user_vars.iter().take(MAX_USER_VARS) {
            w.str(k).str(v);
        }
    }

    pub fn load(r: &mut Reader<'_>) -> Option<Self> {
        let progress = match r.u8()? {
            0 => None,
            1 => Some((r.u8()?.min(4), r.u8()?.min(100))),
            _ => return None,
        };
        let cwd = non_empty(&r.str()?, MAX_CWD_LEN);
        let pointer_shape = non_empty(&r.str()?, MAX_SHAPE_LEN);
        let pal_len = r.u16()? as usize;
        if pal_len > MAX_PALETTE_ENTRIES {
            return None;
        }
        let mut palette = BTreeMap::new();
        for _ in 0..pal_len {
            let idx = r.u16()?;
            let spec = sanitize_osc_value(r.str()?.as_bytes(), MAX_COLOR_SPEC_LEN);
            if idx < MAX_PALETTE_ENTRIES as u16 && !spec.is_empty() {
                palette.insert(idx, spec);
            }
        }
        let dynamic_colors = [
            non_empty(&r.str()?, MAX_COLOR_SPEC_LEN),
            non_empty(&r.str()?, MAX_COLOR_SPEC_LEN),
            non_empty(&r.str()?, MAX_COLOR_SPEC_LEN),
        ];
        let iterm_badge = non_empty(&r.str()?, MAX_BADGE_LEN);
        let uv_len = r.u16()? as usize;
        if uv_len > MAX_USER_VARS {
            return None;
        }
        let mut iterm_user_vars = BTreeMap::new();
        for _ in 0..uv_len {
            let k = sanitize_osc_value(r.str()?.as_bytes(), MAX_USER_VAR_KEY);
            let v = sanitize_osc_value(r.str()?.as_bytes(), MAX_USER_VAR_VAL);
            if !k.is_empty() && !v.is_empty() {
                iterm_user_vars.insert(k, v);
            }
        }
        Some(Self {
            progress,
            cwd,
            pointer_shape,
            palette,
            dynamic_colors,
            iterm_badge,
            iterm_user_vars,
        })
    }
}

fn non_empty(s: &str, max_bytes: usize) -> Option<String> {
    let clean = sanitize_osc_value(s.as_bytes(), max_bytes);
    (!clean.is_empty()).then_some(clean)
}

/// Position-anchored shell integration mark (`OSC 133` / `OSC 633`, Phase 3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptMark {
    pub seq_id: u64,
    pub row: usize,
    pub col: usize,
    /// `133` (FinalTerm/Ghostty/Kitty/iTerm2/WezTerm) or `633` (VS Code).
    pub osc_num: u16,
    /// Sanitized parameter body after `133;` or `633;` (e.g. `A`, `B`, `C`, `D;0`).
    pub body: String,
}

/// Anchored semantic prompt mark storage tracking both visible rows and scrollback.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptMarks {
    next_seq: u64,
    /// Marks on the live screen (`row` is 0-based screen row).
    pub visible: Vec<PromptMark>,
    /// Marks scrolled off the top of the primary screen; index 0 is oldest,
    /// stored with its monotonic history line number so `display_offset` resolves cleanly.
    history_lines: u64,
    pub history: VecDeque<(u64, PromptMark)>,
}

impl PromptMarks {
    pub fn record(&mut self, row: usize, col: usize, osc_num: u16, body_bytes: &[u8]) {
        let body = sanitize_osc_value(body_bytes, MAX_MARK_BODY);
        if body.is_empty() {
            return;
        }
        self.next_seq = self.next_seq.wrapping_add(1).max(1);
        self.visible.push(PromptMark {
            seq_id: self.next_seq,
            row,
            col,
            osc_num,
            body,
        });
        if self.visible.len() > MAX_PROMPT_MARKS {
            let excess = self.visible.len() - MAX_PROMPT_MARKS;
            self.visible.drain(..excess);
        }
    }

    pub fn latest_seq(&self) -> u64 {
        self.next_seq
    }

    pub fn on_scroll_up(&mut self, top: usize, bottom: usize, count: usize, save_history: bool) {
        if count == 0 || top >= bottom {
            return;
        }
        let mut kept = Vec::with_capacity(self.visible.len());
        for mut m in self.visible.drain(..) {
            if m.row >= top && m.row < bottom {
                if m.row < top + count {
                    if save_history && top == 0 {
                        let line_no = self.history_lines + (m.row - top) as u64;
                        self.history.push_back((line_no, m));
                    }
                } else {
                    m.row -= count;
                    kept.push(m);
                }
            } else {
                kept.push(m);
            }
        }
        self.visible = kept;
        if save_history && top == 0 {
            self.history_lines = self.history_lines.saturating_add(count as u64);
            let min_line = self.history_lines.saturating_sub(MAX_PROMPT_HISTORY as u64);
            while self.history.front().is_some_and(|(ln, _)| *ln < min_line) {
                self.history.pop_front();
            }
            while self.history.len() > MAX_PROMPT_MARKS {
                self.history.pop_front();
            }
        }
    }

    pub fn on_scroll_down(&mut self, top: usize, bottom: usize, count: usize) {
        if count == 0 || top >= bottom {
            return;
        }
        self.visible.retain_mut(|m| {
            if m.row >= top && m.row < bottom {
                if m.row + count >= bottom {
                    return false;
                }
                m.row += count;
            }
            true
        });
    }

    pub fn on_clear_screen(&mut self) {
        self.visible.clear();
    }

    pub fn on_clear_history(&mut self) {
        self.history.clear();
    }

    pub fn on_clear_row(&mut self, row: usize) {
        self.visible.retain(|m| m.row != row);
    }

    pub(crate) fn pull_history(&mut self, lines: usize) {
        for mark in &mut self.visible {
            mark.row += lines;
        }
        self.history_lines = self.history_lines.saturating_sub(lines as u64);
        while self.history.back().is_some_and(|(line, _)| *line >= self.history_lines) {
            let (line, mut mark) = self.history.pop_back().unwrap();
            mark.row = (line - self.history_lines) as usize;
            self.visible.push(mark);
        }
        self.visible.sort_by_key(|m| m.seq_id);
        self.visible.drain(..self.visible.len().saturating_sub(MAX_PROMPT_MARKS));
    }

    pub fn on_resize(&mut self, rows: usize, cols: usize) {
        self.visible.retain_mut(|m| {
            if m.row >= rows {
                return false;
            }
            if m.col >= cols {
                m.col = cols.saturating_sub(1);
            }
            true
        });
    }

    /// Returns marks visible in the current viewport (`display_offset` lines back into history).
    pub fn marks_for_view(&self, display_offset: usize, rows: usize) -> Vec<PromptMark> {
        let mut out = Vec::new();
        if display_offset == 0 {
            for m in &self.visible {
                if m.row < rows {
                    out.push(m.clone());
                }
            }
            return out;
        }
        let view_top_hist = self.history_lines.saturating_sub(display_offset as u64);
        for (line_no, m) in &self.history {
            if *line_no >= view_top_hist {
                let vrow = (*line_no - view_top_hist) as usize;
                if vrow < rows {
                    let mut shifted = m.clone();
                    shifted.row = vrow;
                    out.push(shifted);
                }
            }
        }
        for m in &self.visible {
            let vrow = m.row + display_offset;
            if vrow < rows {
                let mut shifted = m.clone();
                shifted.row = vrow;
                out.push(shifted);
            }
        }
        out
    }

    /// Emits anchored `OSC 133`/`633` sequences at their exact `(row, col)` positions.
    /// When `full` is false, emits only marks with `seq_id > *emitted_up_to`.
    pub fn emit_anchored(
        &self,
        display_offset: usize,
        rows: usize,
        emitted_up_to: &mut u64,
        full: bool,
        out: &mut Vec<u8>,
    ) {
        let marks = self.marks_for_view(display_offset, rows);
        let mut max_seq = *emitted_up_to;
        for m in marks {
            if full || m.seq_id > *emitted_up_to {
                let _ = write!(
                    ByteWriter(out),
                    "\x1b[{};{}H\x1b]{};{}\x07",
                    m.row + 1,
                    m.col + 1,
                    m.osc_num,
                    m.body
                );
                if m.seq_id > max_seq {
                    max_seq = m.seq_id;
                }
            }
        }
        *emitted_up_to = max_seq;
    }

    pub fn save(&self, w: &mut Writer) {
        w.u64(self.next_seq).u64(self.history_lines);
        w.u16(self.visible.len().min(MAX_PROMPT_MARKS) as u16);
        for m in self.visible.iter().take(MAX_PROMPT_MARKS) {
            w.u64(m.seq_id)
                .u16(m.row.min(u16::MAX as usize) as u16)
                .u16(m.col.min(u16::MAX as usize) as u16)
                .u16(m.osc_num)
                .str(&m.body);
        }
        w.u16(self.history.len().min(MAX_PROMPT_MARKS) as u16);
        for (ln, m) in self.history.iter().take(MAX_PROMPT_MARKS) {
            w.u64(*ln)
                .u64(m.seq_id)
                .u16(m.row.min(u16::MAX as usize) as u16)
                .u16(m.col.min(u16::MAX as usize) as u16)
                .u16(m.osc_num)
                .str(&m.body);
        }
    }

    /// Swaps active visible/history marks across primary <-> alternate screen
    /// transitions while keeping `next_seq` strictly monotonic so newly recorded
    /// alt-screen marks are never suppressed by prior watermarks.
    pub fn swap_screen(&mut self, saved: &mut PromptMarks, entering_alt: bool) {
        if entering_alt {
            saved.visible = std::mem::take(&mut self.visible);
            saved.history_lines = std::mem::take(&mut self.history_lines);
            saved.history = std::mem::take(&mut self.history);
        } else {
            self.visible = std::mem::take(&mut saved.visible);
            self.history_lines = std::mem::take(&mut saved.history_lines);
            self.history = std::mem::take(&mut saved.history);
        }
    }

    pub fn load(r: &mut Reader<'_>) -> Option<Self> {
        let next_seq = r.u64()?;
        let history_lines = r.u64()?;
        let vis_len = r.u16()? as usize;
        if vis_len > MAX_PROMPT_MARKS {
            return None;
        }
        let mut visible = Vec::with_capacity(vis_len);
        for _ in 0..vis_len {
            let seq_id = r.u64()?;
            let row = usize::from(r.u16()?);
            let col = usize::from(r.u16()?);
            let osc_num = r.u16()?;
            let body = sanitize_osc_value(r.str()?.as_bytes(), MAX_MARK_BODY);
            if matches!(osc_num, 133 | 633) && !body.is_empty() {
                visible.push(PromptMark { seq_id, row, col, osc_num, body });
            }
        }
        let hist_len = r.u16()? as usize;
        if hist_len > MAX_PROMPT_MARKS {
            return None;
        }
        let mut history = VecDeque::with_capacity(hist_len);
        for _ in 0..hist_len {
            let ln = r.u64()?;
            let seq_id = r.u64()?;
            let row = usize::from(r.u16()?);
            let col = usize::from(r.u16()?);
            let osc_num = r.u16()?;
            let body = sanitize_osc_value(r.str()?.as_bytes(), MAX_MARK_BODY);
            if matches!(osc_num, 133 | 633) && !body.is_empty() {
                history.push_back((ln, PromptMark { seq_id, row, col, osc_num, body }));
            }
        }
        Some(Self { next_seq, visible, history_lines, history })
    }
}

/// Inline graphic protocol kind (Phase 4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphicProtocol {
    Kitty = 1,
    Sixel = 2,
    ITerm2 = 3,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredImage {
    pub id: u32,
    pub protocol: GraphicProtocol,
    /// Full wire sequence needed to transmit/re-define this image on the terminal.
    pub raw_transmit: Vec<u8>,
    pub cols: u16,
    pub rows: u16,
    pub last_used: u64,
    /// True if transmitted with Kitty `U=1` (Unicode Placeholder mode).
    pub unicode_placeholder: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImagePlacement {
    pub seq_id: u64,
    pub protocol: GraphicProtocol,
    pub image_id: u32,
    pub placement_id: u32,
    /// Negative rows are anchors in primary screen history.
    pub row: i32,
    pub col: usize,
    pub cols: u16,
    pub rows: u16,
    pub z: i32,
    /// Sequence emitted at `(row, col)` to draw/place this image.
    pub raw_place: Vec<u8>,
}

impl ImagePlacement {
    // Replaying a placement must never scroll the already rendered cell grid.
    // Crop PNGs at the viewport edges in source pixels, keeping the cell scale.
    fn emit_kitty(&self, img: &StoredImage, row: i32, height: i32, out: &mut Vec<u8>) {
        let Some(body) = self.raw_place.strip_prefix(b"\x1b_G").and_then(|b| b.strip_suffix(b"\x1b\\")) else { return };
        let body = body.split(|&b| b == b';').next().unwrap_or_default();
        let Ok(ctrl) = std::str::from_utf8(body) else { return };
        let rows = i32::from(self.rows.max(1));
        let mut crop = None;
        if row < 0 || row + rows > height {
            let payload = img.raw_transmit.splitn(2, |&b| b == b';').nth(1).unwrap_or_default();
            if let Some((_, pixels)) = sniff_base64_image_size(payload) {
                let start = (-row).max(0);
                let end = rows.min(height - row);
                let param = |key| ctrl.split(',').find_map(|kv| kv.strip_prefix(key)?.parse::<u32>().ok());
                let origin = param("y=").unwrap_or(0).min(pixels - 1);
                let available = pixels - origin;
                let span = param("h=").filter(|&h| h > 0).unwrap_or(available).min(available);
                let y = origin + start as u32 * span / rows as u32;
                let h = (origin + end as u32 * span / rows as u32 - y).max(1);
                crop = Some(format!(",y={y},h={h},r={}", end - start));
            } else if row < 0 {
                return;
            }
        }
        out.extend_from_slice(b"\x1b_G");
        for part in ctrl.split(',') {
            if part.starts_with("C=") || (crop.is_some() && ["y=", "h=", "r="].iter().any(|k| part.starts_with(k))) {
                continue;
            }
            out.extend_from_slice(part.as_bytes());
            out.push(b',');
        }
        out.extend_from_slice(b"C=1");
        if let Some(crop) = crop {
            out.extend_from_slice(crop.as_bytes());
        }
        out.extend_from_slice(b"\x1b\\");
    }
}

/// Effect returned to `Terminal` after ingesting a graphic sequence.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GraphicEffect {
    /// Cursor movement `(down_rows, target_col_if_cr)` to apply on the virtual terminal.
    pub cursor_advance: Option<(usize, usize)>,
}

/// A Kitty virtual placement (`U=1`, Unicode Placeholder mode) persisted for
/// reattach and live-upgrade restore.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VirtualPlacement {
    pub image_id: u32,
    pub placement_id: u32,
    /// Canonical `a=p,...,U=1,q=2` APC sequence for silent restore.
    pub raw_place: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct KittyChunk {
    id: u32,
    placement_id: u32,
    action: u8,
    format: u32,
    cols: u16,
    rows: u16,
    px_w: u32,
    px_h: u32,
    z: i32,
    no_cursor_move: bool,
    unicode_placeholder: bool,
    quiet: u8,
    header_kv: String,
    place_kv: String,
    payload: Vec<u8>,
    overflowed: bool,
}

/// Bounded LRU store for Kitty Graphics, Sixel, and iTerm2 inline images (Phase 4).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GraphicsStore {
    pub(crate) moved: bool,
    next_id: u32,
    next_seq: u64,
    clock: u64,
    total_bytes: usize,
    kitty_used: bool,
    pub images: BTreeMap<u32, StoredImage>,
    pub placements: Vec<ImagePlacement>,
    pub virtual_placements: Vec<VirtualPlacement>,
    /// Bounded incremental image transmit/place queue (discarded on full repaints
    /// where `emit_restore` rebuilds all active images).
    pending_images: VecDeque<Vec<u8>>,
    pending_image_bytes: usize,
    /// Bounded one-shot graphics effects (`a=q` queries, `a=d` deletes, non-inline
    /// iTerm2 downloads, placement invalidation deletes) preserved even across
    /// full repaints.
    pending_effects: VecDeque<Vec<u8>>,
    pending_effect_bytes: usize,
    kitty_chunk: Option<KittyChunk>,
}

impl GraphicsStore {
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn pending_bytes(&self) -> usize {
        self.pending_image_bytes + self.pending_effect_bytes
    }

    pub fn kitty_used(&self) -> bool {
        self.kitty_used
    }

    pub fn has_pending(&self) -> bool {
        self.moved || !self.pending_images.is_empty() || !self.pending_effects.is_empty()
    }

    pub fn has_pending_effects(&self) -> bool {
        !self.pending_effects.is_empty()
    }

    fn push_pending_image(&mut self, bytes: Vec<u8>) {
        if bytes.len() > MAX_IMAGE_BYTES {
            return;
        }
        while self.pending_image_bytes.saturating_add(bytes.len()) > MAX_GRAPHICS_BYTES {
            let Some(old) = self.pending_images.pop_front() else {
                break;
            };
            self.pending_image_bytes = self.pending_image_bytes.saturating_sub(old.len());
        }
        self.pending_image_bytes = self.pending_image_bytes.saturating_add(bytes.len());
        self.pending_images.push_back(bytes);
    }

    fn push_pending_effect(&mut self, bytes: Vec<u8>) {
        if bytes.len() > MAX_IMAGE_BYTES {
            return;
        }
        while self.pending_effect_bytes.saturating_add(bytes.len()) > MAX_IMAGE_BYTES {
            let Some(old) = self.pending_effects.pop_front() else {
                break;
            };
            self.pending_effect_bytes = self.pending_effect_bytes.saturating_sub(old.len());
        }
        self.pending_effect_bytes = self.pending_effect_bytes.saturating_add(bytes.len());
        self.pending_effects.push_back(bytes);
    }

    pub fn drain_pending(&mut self, out: &mut Vec<u8>) {
        for chunk in self.pending_effects.drain(..) {
            out.extend_from_slice(&chunk);
        }
        self.pending_effect_bytes = 0;
        for chunk in self.pending_images.drain(..) {
            out.extend_from_slice(&chunk);
        }
        self.pending_image_bytes = 0;
    }

    /// Discards queued image transmits/placements (superseded by `emit_restore`)
    /// while preserving one-shot effects (`a=q` queries, `a=d` deletes, non-inline
    /// downloads).
    pub fn drain_pending_effects_only(&mut self, out: &mut Vec<u8>) {
        self.moved = false;
        self.pending_images.clear();
        self.pending_image_bytes = 0;
        for chunk in self.pending_effects.drain(..) {
            out.extend_from_slice(&chunk);
        }
        self.pending_effect_bytes = 0;
    }

    /// Clears all queued incremental bytes when no incremental consumer exists
    /// (e.g. client mirror or detached/streaming server).
    pub fn clear_pending(&mut self) {
        self.moved = false;
        self.pending_images.clear();
        self.pending_image_bytes = 0;
        self.pending_effects.clear();
        self.pending_effect_bytes = 0;
    }

    fn alloc_id(&mut self, explicit: u32) -> u32 {
        if explicit != 0 {
            return explicit;
        }
        loop {
            self.next_id = self.next_id.wrapping_add(1);
            if self.next_id == 0 {
                self.next_id = 1;
            }
            if !self.images.contains_key(&self.next_id) {
                return self.next_id;
            }
        }
    }

    fn bump_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.wrapping_add(1).max(1);
        self.next_seq
    }

    fn insert_image(&mut self, mut img: StoredImage) {
        if img.raw_transmit.len() > MAX_IMAGE_BYTES {
            return;
        }
        self.clock = self.clock.wrapping_add(1);
        img.last_used = self.clock;
        if let Some(old) = self.images.remove(&img.id) {
            self.total_bytes = self.total_bytes.saturating_sub(old.raw_transmit.len());
        }
        self.total_bytes = self.total_bytes.saturating_add(img.raw_transmit.len());
        self.images.insert(img.id, img);
        self.enforce_bounds();
    }

    fn enforce_bounds(&mut self) {
        while self.images.len() > MAX_IMAGES || self.total_bytes > MAX_GRAPHICS_BYTES {
            let Some((&victim_id, _)) = self.images.iter().min_by_key(|(_, img)| img.last_used) else {
                break;
            };
            if let Some(removed) = self.images.remove(&victim_id) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.raw_transmit.len());
                self.placements.retain(|p| p.image_id != victim_id);
                self.virtual_placements.retain(|v| v.image_id != victim_id);
            }
        }
        if self.placements.len() > MAX_PLACEMENTS {
            let excess = self.placements.len() - MAX_PLACEMENTS;
            self.placements.drain(..excess);
        }
        if self.virtual_placements.len() > MAX_PLACEMENTS {
            let excess = self.virtual_placements.len() - MAX_PLACEMENTS;
            self.virtual_placements.drain(..excess);
        }
    }

    fn push_virtual_placement(&mut self, vp: VirtualPlacement) {
        if vp.placement_id != 0 {
            self.virtual_placements
                .retain(|v| !(v.image_id == vp.image_id && v.placement_id == vp.placement_id));
        }
        self.virtual_placements.push(vp);
        if self.virtual_placements.len() > MAX_PLACEMENTS {
            let excess = self.virtual_placements.len() - MAX_PLACEMENTS;
            self.virtual_placements.drain(..excess);
        }
    }

    fn push_placement(&mut self, placement: ImagePlacement) {
        if placement.placement_id != 0 {
            self.placements.retain(|p| {
                !(p.protocol == placement.protocol
                    && p.image_id == placement.image_id
                    && p.placement_id == placement.placement_id)
            });
        }
        self.placements.push(placement);
        if self.placements.len() > MAX_PLACEMENTS {
            let excess = self.placements.len() - MAX_PLACEMENTS;
            self.placements.drain(..excess);
        }
    }

    /// Handles a Kitty Graphics APC (`body` is everything after `\x1b_G`, before `\x1b\\`).
    pub fn handle_kitty_apc(
        &mut self,
        body: &[u8],
        cursor: (usize, usize),
        screen: (usize, usize),
        cell_px: (u16, u16),
    ) -> GraphicEffect {
        let (ctrl_bytes, payload_bytes) = match body.iter().position(|&b| b == b';') {
            Some(sep) => (&body[..sep], &body[sep + 1..]),
            None => (body, &[][..]),
        };
        let ctrl_str = std::str::from_utf8(ctrl_bytes).unwrap_or("");
        let mut kv = BTreeMap::new();
        for pair in ctrl_str.split(',').filter(|s| !s.is_empty()) {
            if let Some((k, v)) = pair.split_once('=') {
                kv.insert(k, v);
            }
        }
        let action = kv.get("a").and_then(|v| v.as_bytes().first().copied());
        let more = kv.get("m").copied() == Some("1");

        // Query: forward verbatim to physical terminal so it replies via APC.
        if action == Some(b'q') {
            let mut full = Vec::with_capacity(body.len() + 5);
            full.extend_from_slice(b"\x1b_G");
            full.extend_from_slice(body);
            full.extend_from_slice(b"\x1b\\");
            self.push_pending_effect(full);
            return GraphicEffect::default();
        }

        // Delete command.
        if action == Some(b'd') {
            let del = kv.get("d").and_then(|v| v.as_bytes().first().copied()).unwrap_or(b'a');
            let id = kv.get("i").and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
            let pid = kv.get("p").and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
            let x = kv.get("x").and_then(|v| v.parse::<usize>().ok()).unwrap_or(1);
            let y = kv.get("y").and_then(|v| v.parse::<usize>().ok()).unwrap_or(1);
            let z = kv.get("z").and_then(|v| v.parse::<i32>().ok()).unwrap_or(0);
            self.apply_kitty_delete(del, id, pid, cursor, x, y, z);
            let mut full = Vec::with_capacity(body.len() + 5);
            full.extend_from_slice(b"\x1b_G");
            full.extend_from_slice(body);
            full.extend_from_slice(b"\x1b\\");
            self.push_pending_effect(full);
            return GraphicEffect::default();
        }

        // Continuation of a chunked transfer (`m=1` followed by `m=1`/`m=0`).
        if let Some(mut chunk) = self.kitty_chunk.take() {
            if !chunk.overflowed {
                if chunk.payload.len().saturating_add(payload_bytes.len()) <= MAX_IMAGE_BYTES {
                    chunk.payload.extend_from_slice(payload_bytes);
                } else {
                    chunk.payload.clear();
                    chunk.overflowed = true;
                }
            }
            if more {
                self.kitty_chunk = Some(chunk);
                return GraphicEffect::default();
            }
            if chunk.overflowed {
                return GraphicEffect::default();
            }
            return self.finish_kitty_transfer(chunk, cursor, screen, cell_px);
        }

        let act = action.unwrap_or(b't');
        let id = kv.get("i").and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
        let placement_id = kv.get("p").and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
        let cols = kv.get("c").and_then(|v| v.parse::<u16>().ok()).unwrap_or(0);
        let rows = kv.get("r").and_then(|v| v.parse::<u16>().ok()).unwrap_or(0);
        let px_w = kv.get("s").and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
        let px_h = kv.get("v").and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
        let z = kv.get("z").and_then(|v| v.parse::<i32>().ok()).unwrap_or(0);
        let format = kv.get("f").and_then(|v| v.parse::<u32>().ok()).unwrap_or(32);
        let no_cursor_move = kv.get("C").copied() == Some("1");
        let unicode_placeholder = kv.get("U").copied() == Some("1");
        let quiet = kv.get("q").and_then(|v| v.parse::<u8>().ok()).unwrap_or(0);

        // Placement-only (`a=p`) referencing a previously transmitted image.
        if act == b'p' {
            self.kitty_used = true;
            if let Some(img) = self.images.get_mut(&id) {
                self.clock = self.clock.wrapping_add(1);
                img.last_used = self.clock;
                if unicode_placeholder {
                    img.unicode_placeholder = true;
                }
            }
            let (p_cols, p_rows) = self.resolve_kitty_cells(id, (cols, rows), (px_w, px_h), cell_px, &[]);
            let mut cmd = Vec::with_capacity(body.len() + 24);
            if !unicode_placeholder {
                let _ = write!(ByteWriter(&mut cmd), "\x1b[{};{}H", cursor.0 + 1, cursor.1 + 1);
            }
            cmd.extend_from_slice(b"\x1b_G");
            cmd.extend_from_slice(body);
            cmd.extend_from_slice(b"\x1b\\");
            self.push_pending_image(cmd);
            // Stored restore placement always forces `q=2` so reattach/repaint never injects
            // unsolicited `OK` replies into the remote PTY.
            let restore_place = force_kitty_quiet(body);
            if unicode_placeholder {
                self.push_virtual_placement(VirtualPlacement {
                    image_id: id,
                    placement_id,
                    raw_place: restore_place,
                });
            } else {
                let seq_id = self.bump_seq();
                self.push_placement(ImagePlacement {
                    seq_id,
                    protocol: GraphicProtocol::Kitty,
                    image_id: id,
                    placement_id,
                    row: cursor.0 as i32,
                    col: cursor.1,
                    cols: p_cols,
                    rows: p_rows,
                    z,
                    raw_place: restore_place,
                });
                if !no_cursor_move && p_rows > 0 {
                    let down = (p_rows as usize).saturating_sub(1);
                    let next_col = (cursor.1 + p_cols as usize).min(screen.0.saturating_sub(1));
                    return GraphicEffect { cursor_advance: Some((down, next_col)) };
                }
            }
            return GraphicEffect::default();
        }

        if payload_bytes.len() > MAX_IMAGE_BYTES {
            if more {
                self.kitty_chunk = Some(KittyChunk {
                    id,
                    placement_id,
                    action: act,
                    format,
                    cols,
                    rows,
                    px_w,
                    px_h,
                    z,
                    no_cursor_move,
                    unicode_placeholder,
                    quiet,
                    header_kv: String::new(),
                    place_kv: String::new(),
                    payload: Vec::new(),
                    overflowed: true,
                });
            }
            return GraphicEffect::default();
        }

        let (header_kv, place_kv) = split_kitty_keys(ctrl_str);
        let chunk = KittyChunk {
            id,
            placement_id,
            action: act,
            format,
            cols,
            rows,
            px_w,
            px_h,
            z,
            no_cursor_move,
            unicode_placeholder,
            quiet,
            header_kv,
            place_kv,
            payload: payload_bytes.to_vec(),
            overflowed: false,
        };
        if more {
            self.kitty_chunk = Some(chunk);
            return GraphicEffect::default();
        }
        self.finish_kitty_transfer(chunk, cursor, screen, cell_px)
    }

    fn finish_kitty_transfer(
        &mut self,
        chunk: KittyChunk,
        cursor: (usize, usize),
        screen: (usize, usize),
        cell_px: (u16, u16),
    ) -> GraphicEffect {
        self.kitty_used = true;
        let id = self.alloc_id(chunk.id);
        let (cols, rows) = self.resolve_kitty_cells(
            0,
            (chunk.cols, chunk.rows),
            (chunk.px_w, chunk.px_h),
            cell_px,
            if chunk.format == 100 { &chunk.payload } else { &[] },
        );

        // Stored canonical transmit always uses `q=2` so reattach/repaint restore never
        // generates unsolicited `OK` replies.
        let restore_transmit = encode_kitty_transmit(id, &chunk.header_kv, &chunk.payload, 2);
        // For live emission: when `a=T` is split into `a=t` + `a=p`, silence `a=t` (`q=2`)
        // so at most one reply is generated; if the caller omitted `i=` (`chunk.id == 0`),
        // Kitty guarantees no reply at all so silence both steps (`q=2`).
        let live_transmit_quiet = if chunk.action == b'T' || chunk.id == 0 { 2 } else { chunk.quiet };
        let live_transmit = if live_transmit_quiet == 2 {
            restore_transmit.clone()
        } else {
            encode_kitty_transmit(id, &chunk.header_kv, &chunk.payload, live_transmit_quiet)
        };

        self.insert_image(StoredImage {
            id,
            protocol: GraphicProtocol::Kitty,
            raw_transmit: restore_transmit,
            cols,
            rows,
            last_used: 0,
            unicode_placeholder: chunk.unicode_placeholder,
        });

        self.push_pending_image(live_transmit);

        // If `a=T` (transmit + display), also emit placement.
        if chunk.action == b'T' {
            let mut base_ctrl = format!("a=p,i={id}");
            if chunk.placement_id != 0 {
                let _ = write!(base_ctrl, ",p={}", chunk.placement_id);
            }
            if chunk.cols != 0 {
                let _ = write!(base_ctrl, ",c={}", chunk.cols);
            }
            if chunk.rows != 0 {
                let _ = write!(base_ctrl, ",r={}", chunk.rows);
            }
            if chunk.z != 0 {
                let _ = write!(base_ctrl, ",z={}", chunk.z);
            }
            if chunk.no_cursor_move {
                base_ctrl.push_str(",C=1");
            }
            if chunk.unicode_placeholder {
                base_ctrl.push_str(",U=1");
            }
            if !chunk.place_kv.is_empty() {
                base_ctrl.push(',');
                base_ctrl.push_str(&chunk.place_kv);
            }
            let live_place_quiet = if chunk.id == 0 { 2 } else { chunk.quiet };
            let live_place = if live_place_quiet != 0 {
                format!("\x1b_G{base_ctrl},q={live_place_quiet}\x1b\\").into_bytes()
            } else {
                format!("\x1b_G{base_ctrl}\x1b\\").into_bytes()
            };
            let restore_place = format!("\x1b_G{base_ctrl},q=2\x1b\\").into_bytes();

            let mut anchored = Vec::with_capacity(live_place.len() + 16);
            if !chunk.unicode_placeholder {
                let _ = write!(ByteWriter(&mut anchored), "\x1b[{};{}H", cursor.0 + 1, cursor.1 + 1);
            }
            anchored.extend_from_slice(&live_place);
            self.push_pending_image(anchored);

            if chunk.unicode_placeholder {
                self.push_virtual_placement(VirtualPlacement {
                    image_id: id,
                    placement_id: chunk.placement_id,
                    raw_place: restore_place,
                });
            } else {
                let seq_id = self.bump_seq();
                self.push_placement(ImagePlacement {
                    seq_id,
                    protocol: GraphicProtocol::Kitty,
                    image_id: id,
                    placement_id: chunk.placement_id,
                    row: cursor.0 as i32,
                    col: cursor.1,
                    cols,
                    rows,
                    z: chunk.z,
                    raw_place: restore_place,
                });
                if !chunk.no_cursor_move && rows > 0 {
                    let down = (rows as usize).saturating_sub(1);
                    let next_col = (cursor.1 + cols as usize).min(screen.0.saturating_sub(1));
                    return GraphicEffect { cursor_advance: Some((down, next_col)) };
                }
            }
        }
        GraphicEffect::default()
    }

    fn resolve_kitty_cells(
        &self,
        existing_id: u32,
        cells: (u16, u16),
        px: (u32, u32),
        cell_px: (u16, u16),
        png_b64: &[u8],
    ) -> (u16, u16) {
        let (cols, rows) = cells;
        let (px_w, px_h) = px;
        if cols > 0 && rows > 0 {
            return (cols, rows);
        }
        if existing_id != 0 {
            if let Some(img) = self.images.get(&existing_id) {
                return (
                    if cols > 0 { cols } else { img.cols },
                    if rows > 0 { rows } else { img.rows },
                );
            }
        }
        let (mut w, mut h) = (px_w, px_h);
        if (w == 0 || h == 0) && !png_b64.is_empty() {
            if let Some((iw, ih)) = sniff_base64_image_size(png_b64) {
                w = iw;
                h = ih;
            }
        }
        let cw = u32::from(cell_px.0.max(1).max(if cell_px.0 == 0 { DEFAULT_CELL_W } else { 1 }));
        let ch = u32::from(cell_px.1.max(1).max(if cell_px.1 == 0 { DEFAULT_CELL_H } else { 1 }));
        let cw = if cell_px.0 == 0 { u32::from(DEFAULT_CELL_W) } else { cw };
        let ch = if cell_px.1 == 0 { u32::from(DEFAULT_CELL_H) } else { ch };
        let out_c = if cols > 0 { cols } else { w.div_ceil(cw).clamp(1, u16::MAX as u32) as u16 };
        let out_r = if rows > 0 { rows } else { h.div_ceil(ch).clamp(1, u16::MAX as u32) as u16 };
        (out_c, out_r)
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_kitty_delete(
        &mut self,
        del: u8,
        id: u32,
        pid: u32,
        cursor: (usize, usize),
        x: usize,
        y: usize,
        z: i32,
    ) {
        let free_data = del.is_ascii_uppercase();
        let mut freed_candidates: Vec<u32> = Vec::new();
        match del.to_ascii_lowercase() {
            b'a' => {
                self.placements.retain(|p| p.protocol != GraphicProtocol::Kitty);
                self.virtual_placements.clear();
                if free_data {
                    let removed: Vec<u32> = self
                        .images
                        .iter()
                        .filter(|(_, i)| i.protocol == GraphicProtocol::Kitty)
                        .map(|(&k, _)| k)
                        .collect();
                    for k in removed {
                        if let Some(img) = self.images.remove(&k) {
                            self.total_bytes = self.total_bytes.saturating_sub(img.raw_transmit.len());
                        }
                    }
                }
            }
            b'i' => {
                self.placements.retain(|p| {
                    !(p.protocol == GraphicProtocol::Kitty
                        && p.image_id == id
                        && (pid == 0 || p.placement_id == pid))
                });
                self.virtual_placements.retain(|v| !(v.image_id == id && (pid == 0 || v.placement_id == pid)));
                if free_data {
                    freed_candidates.push(id);
                }
            }
            b'c' => {
                self.placements.retain(|p| {
                    let hit = p.protocol == GraphicProtocol::Kitty
                        && (cursor.0 as i32) >= p.row
                        && (cursor.0 as i32) < p.row + i32::from(p.rows.max(1))
                        && cursor.1 >= p.col
                        && cursor.1 < p.col + usize::from(p.cols.max(1));
                    if hit && free_data {
                        freed_candidates.push(p.image_id);
                    }
                    !hit
                });
            }
            b'x' => {
                let col = x.saturating_sub(1);
                self.placements.retain(|p| {
                    let hit = p.protocol == GraphicProtocol::Kitty
                        && col >= p.col
                        && col < p.col + usize::from(p.cols.max(1));
                    if hit && free_data {
                        freed_candidates.push(p.image_id);
                    }
                    !hit
                });
            }
            b'y' => {
                let row = y.saturating_sub(1);
                self.placements.retain(|p| {
                    let hit = p.protocol == GraphicProtocol::Kitty
                        && (row as i32) >= p.row
                        && (row as i32) < p.row + i32::from(p.rows.max(1));
                    if hit && free_data {
                        freed_candidates.push(p.image_id);
                    }
                    !hit
                });
            }
            b'z' => {
                self.placements.retain(|p| {
                    let hit = p.protocol == GraphicProtocol::Kitty && p.z == z;
                    if hit && free_data {
                        freed_candidates.push(p.image_id);
                    }
                    !hit
                });
            }
            _ => {}
        }
        for cid in freed_candidates {
            if !self.placements.iter().any(|p| p.image_id == cid)
                && !self.virtual_placements.iter().any(|v| v.image_id == cid)
            {
                if let Some(img) = self.images.remove(&cid) {
                    self.total_bytes = self.total_bytes.saturating_sub(img.raw_transmit.len());
                }
            }
        }
    }

    /// Handles a Sixel DCS sequence (`full_dcs` is `\x1bP...q...\x1b\\`).
    pub fn handle_sixel_dcs(
        &mut self,
        full_dcs: &[u8],
        cursor: (usize, usize),
        screen: (usize, usize),
        cell_px: (u16, u16),
    ) -> GraphicEffect {
        if full_dcs.len() > MAX_IMAGE_BYTES {
            return GraphicEffect::default();
        }
        let (pw, ph) = parse_sixel_dimensions(full_dcs);
        let cw = if cell_px.0 == 0 { u32::from(DEFAULT_CELL_W) } else { u32::from(cell_px.0) };
        let ch = if cell_px.1 == 0 { u32::from(DEFAULT_CELL_H) } else { u32::from(cell_px.1) };
        let cols = pw.div_ceil(cw).clamp(1, screen.0.max(1) as u32) as u16;
        let rows = ph.div_ceil(ch).clamp(1, screen.1.max(1) as u32) as u16;

        let id = self.alloc_id(0);
        self.insert_image(StoredImage {
            id,
            protocol: GraphicProtocol::Sixel,
            raw_transmit: full_dcs.to_vec(),
            cols,
            rows,
            last_used: 0,
            unicode_placeholder: false,
        });
        let seq_id = self.bump_seq();
        self.push_placement(ImagePlacement {
            seq_id,
            protocol: GraphicProtocol::Sixel,
            image_id: id,
            placement_id: 0,
            row: cursor.0 as i32,
            col: cursor.1,
            cols,
            rows,
            z: 0,
            raw_place: Vec::new(), // Sixel draws via StoredImage.raw_transmit at (row, col)
        });
        let mut anchored = Vec::with_capacity(full_dcs.len() + 16);
        let _ = write!(ByteWriter(&mut anchored), "\x1b[{};{}H", cursor.0 + 1, cursor.1 + 1);
        anchored.extend_from_slice(full_dcs);
        self.push_pending_image(anchored);
        let down = rows as usize;
        GraphicEffect { cursor_advance: Some((down, 0)) }
    }

    /// Handles an iTerm2 inline image (`OSC 1337;File=...`). `body` starts at `File=`.
    pub fn handle_iterm2_osc(
        &mut self,
        body: &[u8],
        cursor: (usize, usize),
        screen: (usize, usize),
        cell_px: (u16, u16),
    ) -> GraphicEffect {
        if body.len() > MAX_IMAGE_BYTES {
            return GraphicEffect::default();
        }
        let Some(after_file) = body.strip_prefix(b"File=") else {
            return GraphicEffect::default();
        };
        let Some(colon) = after_file.iter().position(|&b| b == b':') else {
            return GraphicEffect::default();
        };
        let args = std::str::from_utf8(&after_file[..colon]).unwrap_or("");
        let b64 = &after_file[colon + 1..];
        let mut inline = false;
        let mut width_spec = None;
        let mut height_spec = None;
        for part in args.split(';') {
            if let Some((k, v)) = part.split_once('=') {
                match k {
                    "inline" => inline = v == "1",
                    "width" => width_spec = Some(v),
                    "height" => height_spec = Some(v),
                    _ => {}
                }
            }
        }
        if !inline {
            // Non-inline file download: forward once as a preserved one-shot effect.
            let mut full = Vec::with_capacity(body.len() + 12);
            full.extend_from_slice(b"\x1b]1337;");
            full.extend_from_slice(body);
            full.push(0x07);
            self.push_pending_effect(full);
            return GraphicEffect::default();
        }
        let cw = if cell_px.0 == 0 { u32::from(DEFAULT_CELL_W) } else { u32::from(cell_px.0) };
        let ch = if cell_px.1 == 0 { u32::from(DEFAULT_CELL_H) } else { u32::from(cell_px.1) };
        let (sniff_w, sniff_h) = sniff_base64_image_size(b64).unwrap_or((cw * 4, ch * 2));
        let cols = parse_iterm_dim(width_spec, screen.0 as u32, cw)
            .unwrap_or_else(|| sniff_w.div_ceil(cw))
            .clamp(1, screen.0.max(1) as u32) as u16;
        let rows = parse_iterm_dim(height_spec, screen.1 as u32, ch)
            .unwrap_or_else(|| sniff_h.div_ceil(ch))
            .clamp(1, screen.1.max(1) as u32) as u16;

        let mut full = Vec::with_capacity(body.len() + 12);
        full.extend_from_slice(b"\x1b]1337;");
        full.extend_from_slice(body);
        full.push(0x07);

        let id = self.alloc_id(0);
        self.insert_image(StoredImage {
            id,
            protocol: GraphicProtocol::ITerm2,
            raw_transmit: full.clone(),
            cols,
            rows,
            last_used: 0,
            unicode_placeholder: false,
        });
        let seq_id = self.bump_seq();
        self.push_placement(ImagePlacement {
            seq_id,
            protocol: GraphicProtocol::ITerm2,
            image_id: id,
            placement_id: 0,
            row: cursor.0 as i32,
            col: cursor.1,
            cols,
            rows,
            z: 0,
            raw_place: Vec::new(),
        });
        let mut anchored = Vec::with_capacity(full.len() + 16);
        let _ = write!(ByteWriter(&mut anchored), "\x1b[{};{}H", cursor.0 + 1, cursor.1 + 1);
        anchored.extend_from_slice(&full);
        self.push_pending_image(anchored);
        let down = (rows as usize).saturating_sub(1);
        let next_col = (cursor.1 + cols as usize).min(screen.0.saturating_sub(1));
        GraphicEffect { cursor_advance: Some((down, next_col)) }
    }

    pub fn on_scroll_up(&mut self, top: usize, bottom: usize, count: usize, history: bool) {
        if count == 0 || top >= bottom {
            return;
        }
        let n = count.min(bottom - top) as i32;
        self.placements.retain_mut(|p| {
            let keep = history && top == 0 && p.protocol == GraphicProtocol::Kitty;
            if p.row < bottom as i32 && (keep || p.row >= top as i32) {
                self.moved |= p.protocol == GraphicProtocol::Kitty && p.row + i32::from(p.rows) > 0;
                p.row -= n;
                return p.row >= if keep { -(crate::terminal::MAX_SCROLLBACK_LIMIT as i32) } else { top as i32 };
            }
            true
        });
    }

    pub fn on_scroll_down(&mut self, top: usize, bottom: usize, count: usize) {
        if count == 0 || top >= bottom {
            return;
        }
        self.placements.retain_mut(|p| {
            if p.row >= top as i32 && p.row < bottom as i32 {
                self.moved |= p.protocol == GraphicProtocol::Kitty;
                p.row += count.min(bottom - top) as i32;
                return p.row < bottom as i32;
            }
            true
        });
    }

    pub fn on_clear_screen(&mut self) {
        self.placements.retain(|p| p.row < 0);
        // Prune orphaned Sixel/iTerm2 images (they have no separate ID reuse like Kitty).
        let stale: Vec<u32> = self
            .images
            .iter()
            .filter(|(_, img)| img.protocol != GraphicProtocol::Kitty)
            .map(|(&id, _)| id)
            .collect();
        for id in stale {
            if let Some(img) = self.images.remove(&id) {
                self.total_bytes = self.total_bytes.saturating_sub(img.raw_transmit.len());
            }
        }
        if self.kitty_used {
            self.push_pending_effect(b"\x1b_Ga=d,d=a,q=2\x1b\\".to_vec());
        }
    }

    pub fn on_clear_row(&mut self, row: usize) {
        let mut deleted_kitty: Vec<(u32, u32)> = Vec::new();
        self.placements.retain(|p| {
            let hit = (row as i32) >= p.row && (row as i32) < p.row + i32::from(p.rows.max(1));
            if hit && p.protocol == GraphicProtocol::Kitty {
                deleted_kitty.push((p.image_id, p.placement_id));
            }
            !hit
        });
        for (id, pid) in deleted_kitty {
            self.queue_kitty_delete_placement(id, pid);
        }
    }

    pub fn placements_empty(&self) -> bool {
        self.placements.is_empty()
    }

    /// Invalidates direct placements whose cell rectangle is overwritten by
    /// newly printed text. Kitty background placements (`z < 0`) are preserved
    /// so text renders on top of background images as specified by Kitty.
    pub fn on_cell_write(&mut self, row: usize, col: usize) {
        let mut deleted_kitty: Vec<(u32, u32)> = Vec::new();
        self.placements.retain(|p| {
            if p.protocol == GraphicProtocol::Kitty && p.z < 0 {
                return true;
            }
            let in_row = (row as i32) >= p.row && (row as i32) < p.row + i32::from(p.rows.max(1));
            let in_col = col >= p.col && col < p.col + usize::from(p.cols.max(1));
            let hit = in_row && in_col;
            if hit && p.protocol == GraphicProtocol::Kitty {
                deleted_kitty.push((p.image_id, p.placement_id));
            }
            !hit
        });
        for (id, pid) in deleted_kitty {
            self.queue_kitty_delete_placement(id, pid);
        }
    }

    fn queue_kitty_delete_placement(&mut self, id: u32, pid: u32) {
        let cmd = if pid != 0 {
            format!("\x1b_Ga=d,d=i,i={id},p={pid},q=2\x1b\\").into_bytes()
        } else {
            format!("\x1b_Ga=d,d=i,i={id},q=2\x1b\\").into_bytes()
        };
        self.push_pending_effect(cmd);
    }

    /// Saves or restores active placements across primary <-> alternate screen switches.
    pub fn swap_placements(&mut self, saved: &mut Vec<ImagePlacement>, entering_alt: bool) {
        if self.kitty_used {
            self.push_pending_effect(b"\x1b_Ga=d,d=a,q=2\x1b\\".to_vec());
        }
        if entering_alt {
            *saved = std::mem::take(&mut self.placements);
        } else {
            self.placements = std::mem::take(saved);
        }
    }

    pub fn on_resize(&mut self, rows: usize, cols: usize) {
        self.placements.retain(|p| p.row < rows as i32 && p.col < cols);
    }

    /// Re-emits all active stored images and placements on attach / reattach / full repaint.
    pub fn emit_restore(&self, offset: usize, rows: usize, previous: Option<usize>, out: &mut Vec<u8>) {
        let visible = |p: &ImagePlacement, offset: usize| {
            let row = p.row + offset as i32;
            row < rows as i32 && row + i32::from(p.rows.max(1)) > 0
        };
        // 1. Transmit Kitty images that are referenced by active placements or virtual placements.
        for img in self.images.values() {
            if img.protocol == GraphicProtocol::Kitty
                && (img.unicode_placeholder
                    || self.placements.iter().any(|p| p.image_id == img.id && visible(p, offset))
                    || self.virtual_placements.iter().any(|v| v.image_id == img.id))
            {
                // A placement-only delete keeps the pixel data. Reuse it on
                // adjacent scroll steps, but send it again on viewport entry.
                if previous.is_some_and(|old| self.placements.iter().any(|p| p.image_id == img.id && visible(p, old))) {
                    continue;
                }
                out.extend_from_slice(&img.raw_transmit);
            }
        }
        // 2. Restore Kitty Unicode Placeholder (`U=1`) virtual placements.
        for vp in &self.virtual_placements {
            if self.images.contains_key(&vp.image_id) {
                out.extend_from_slice(&vp.raw_place);
            }
        }
        // 3. Emit all active direct placements at their current (row, col).
        for p in self.placements.iter().filter(|p| visible(p, offset)) {
            let row = p.row + offset as i32;
            let _ = write!(ByteWriter(out), "\x1b[{};{}H", row.max(0) + 1, p.col + 1);
            match p.protocol {
                GraphicProtocol::Kitty => {
                    let Some(img) = self.images.get(&p.image_id) else { continue };
                    p.emit_kitty(img, row, rows as i32, out);
                }
                GraphicProtocol::Sixel | GraphicProtocol::ITerm2 => {
                    if let Some(img) = self.images.get(&p.image_id) {
                        out.extend_from_slice(&img.raw_transmit);
                    }
                }
            }
        }
    }

    /// Emits graphics cleanup on detach / exit so Kitty images do not remain stuck.
    pub fn emit_reset(&self, out: &mut Vec<u8>) {
        if self.kitty_used {
            out.extend_from_slice(b"\x1b_Ga=d,d=A,q=2\x1b\\");
        }
    }

    pub fn save_placements(placements: &[ImagePlacement], w: &mut Writer) {
        // Handoff v6 stores only live (unsigned) screen coordinates.
        let live = placements.iter().filter(|p| p.row >= 0).take(MAX_PLACEMENTS);
        w.u16(live.clone().count() as u16);
        for p in live {
            w.u64(p.seq_id)
                .u8(p.protocol as u8)
                .u32(p.image_id)
                .u32(p.placement_id)
                .u16(p.row.min(i32::from(u16::MAX)) as u16)
                .u16(p.col.min(u16::MAX as usize) as u16)
                .u16(p.cols)
                .u16(p.rows)
                .i32(p.z)
                .bytes(&p.raw_place);
        }
    }

    pub fn load_placements(r: &mut Reader<'_>) -> Option<Vec<ImagePlacement>> {
        let len = r.u16()? as usize;
        if len > MAX_PLACEMENTS {
            return None;
        }
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            let seq_id = r.u64()?;
            let protocol = match r.u8()? {
                1 => GraphicProtocol::Kitty,
                2 => GraphicProtocol::Sixel,
                3 => GraphicProtocol::ITerm2,
                _ => return None,
            };
            let image_id = r.u32()?;
            let placement_id = r.u32()?;
            let row = i32::from(r.u16()?);
            let col = usize::from(r.u16()?);
            let cols = r.u16()?;
            let rows = r.u16()?;
            let z = r.i32()?;
            let raw_place = r.bytes()?;
            if raw_place.len() > 256 * 1024 {
                return None;
            }
            out.push(ImagePlacement {
                seq_id,
                protocol,
                image_id,
                placement_id,
                row,
                col,
                cols,
                rows,
                z,
                raw_place: raw_place.to_vec(),
            });
        }
        Some(out)
    }

    pub fn save(&self, w: &mut Writer, extra_placements: &[ImagePlacement]) {
        w.u32(self.next_id)
            .u64(self.next_seq)
            .u8(u8::from(self.kitty_used));
        // Only serialize images referenced by active/saved placements or virtual placements.
        let active_imgs: Vec<&StoredImage> = self
            .images
            .values()
            .filter(|img| {
                img.unicode_placeholder
                    || self.placements.iter().any(|p| p.image_id == img.id)
                    || extra_placements.iter().any(|p| p.image_id == img.id)
                    || self.virtual_placements.iter().any(|v| v.image_id == img.id)
            })
            .take(MAX_IMAGES)
            .collect();
        w.u16(active_imgs.len() as u16);
        for img in active_imgs {
            w.u32(img.id)
                .u8(img.protocol as u8)
                .u16(img.cols)
                .u16(img.rows)
                .u8(u8::from(img.unicode_placeholder))
                .bytes(&img.raw_transmit);
        }
        Self::save_placements(&self.placements, w);
        w.u16(self.virtual_placements.len().min(MAX_PLACEMENTS) as u16);
        for vp in self.virtual_placements.iter().take(MAX_PLACEMENTS) {
            w.u32(vp.image_id).u32(vp.placement_id).bytes(&vp.raw_place);
        }
    }

    pub fn load(r: &mut Reader<'_>) -> Option<Self> {
        let next_id = r.u32()?;
        let next_seq = r.u64()?;
        let kitty_used = r.u8()? != 0;
        let img_len = r.u16()? as usize;
        if img_len > MAX_IMAGES {
            return None;
        }
        let mut store = Self {
            next_id,
            next_seq,
            kitty_used,
            ..Self::default()
        };
        for _ in 0..img_len {
            let id = r.u32()?;
            let protocol = match r.u8()? {
                1 => GraphicProtocol::Kitty,
                2 => GraphicProtocol::Sixel,
                3 => GraphicProtocol::ITerm2,
                _ => return None,
            };
            let cols = r.u16()?;
            let rows = r.u16()?;
            let unicode_placeholder = r.u8()? != 0;
            let raw_transmit = r.bytes()?;
            if raw_transmit.len() > MAX_IMAGE_BYTES {
                return None;
            }
            store.insert_image(StoredImage {
                id,
                protocol,
                raw_transmit: raw_transmit.to_vec(),
                cols,
                rows,
                last_used: 0,
                unicode_placeholder,
            });
        }
        let placements = Self::load_placements(r)?;
        for p in placements {
            if store.images.contains_key(&p.image_id) {
                store.placements.push(p);
            }
        }
        let virt_len = r.u16()? as usize;
        if virt_len > MAX_PLACEMENTS {
            return None;
        }
        for _ in 0..virt_len {
            let image_id = r.u32()?;
            let placement_id = r.u32()?;
            let raw_place = r.bytes()?;
            if raw_place.len() > 256 * 1024 {
                return None;
            }
            if store.images.contains_key(&image_id) {
                store.virtual_placements.push(VirtualPlacement {
                    image_id,
                    placement_id,
                    raw_place: raw_place.to_vec(),
                });
            }
        }
        Some(store)
    }
}

/// Position-anchored Kitty text sizing span (`OSC 66;<meta>;<text>`, Phase 5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SizedTextSpan {
    pub seq_id: u64,
    pub row: usize,
    pub col: usize,
    pub scale: u8,
    pub cols: usize,
    pub rows: usize,
    pub raw_osc: Vec<u8>,
}

/// Anchored `OSC 66` text sizing store.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SizedTextSpans {
    next_seq: u64,
    pub spans: Vec<SizedTextSpan>,
}

impl SizedTextSpans {
    /// Parses `OSC 66;<meta>;<text>`, anchors it at `(row, col)`, and returns the
    /// number of horizontal cells to advance the cursor.
    pub fn record(&mut self, row: usize, col: usize, meta_bytes: &[u8], text_bytes: &[u8]) -> usize {
        let meta = sanitize_osc_value(meta_bytes, 256);
        let text = sanitize_osc_value(text_bytes, MAX_SIZED_RAW);
        if text.is_empty() {
            return 0;
        }
        let mut scale: u8 = 1;
        let mut explicit_w: Option<usize> = None;
        for part in meta.split(':').filter(|s| !s.is_empty()) {
            if let Some((k, v)) = part.split_once('=') {
                match k {
                    "s" => {
                        if let Ok(s) = v.parse::<u8>() {
                            scale = s.clamp(1, 7);
                        }
                    }
                    "w" => {
                        if let Ok(w) = v.parse::<usize>() {
                            explicit_w = Some(w.clamp(1, 256));
                        }
                    }
                    _ => {}
                }
            }
        }
        let base_width: usize = text
            .chars()
            .map(|c| crate::width::char_width(c).max(1))
            .sum::<usize>()
            .max(1);
        let cols = explicit_w.unwrap_or(base_width) * usize::from(scale);
        let rows = usize::from(scale);
        let raw_osc = format!("\x1b]66;{meta};{text}\x1b\\").into_bytes();
        if raw_osc.len() > MAX_SIZED_RAW + 512 {
            return 0;
        }
        self.next_seq = self.next_seq.wrapping_add(1).max(1);
        // Replace any span starting at the same cell.
        self.spans.retain(|s| !(s.row == row && s.col == col));
        self.spans.push(SizedTextSpan {
            seq_id: self.next_seq,
            row,
            col,
            scale,
            cols,
            rows,
            raw_osc,
        });
        if self.spans.len() > MAX_SIZED_SPANS {
            let excess = self.spans.len() - MAX_SIZED_SPANS;
            self.spans.drain(..excess);
        }
        cols
    }

    pub fn on_scroll_up(&mut self, top: usize, bottom: usize, count: usize) {
        if count == 0 || top >= bottom {
            return;
        }
        self.spans.retain_mut(|s| {
            if s.row >= top && s.row < bottom {
                if s.row < top + count {
                    return false;
                }
                s.row -= count;
            }
            true
        });
    }

    pub fn on_scroll_down(&mut self, top: usize, bottom: usize, count: usize) {
        if count == 0 || top >= bottom {
            return;
        }
        self.spans.retain_mut(|s| {
            if s.row >= top && s.row < bottom {
                if s.row + count >= bottom {
                    return false;
                }
                s.row += count;
            }
            true
        });
    }

    pub fn on_clear_screen(&mut self) {
        self.spans.clear();
    }

    pub fn on_clear_row(&mut self, row: usize) {
        self.spans.retain(|s| !(row >= s.row && row < s.row + s.rows));
    }

    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    pub fn on_cell_write(&mut self, row: usize, col: usize) {
        self.spans.retain(|s| {
            let in_row = row >= s.row && row < s.row + s.rows;
            let in_col = col >= s.col && col < s.col + s.cols;
            !(in_row && in_col)
        });
    }

    pub fn on_resize(&mut self, rows: usize, cols: usize) {
        self.spans.retain(|s| s.row < rows && s.col < cols);
    }

    pub fn emit_anchored(&self, emitted_up_to: &mut u64, full: bool, out: &mut Vec<u8>) {
        let mut max_seq = *emitted_up_to;
        for s in &self.spans {
            if full || s.seq_id > *emitted_up_to {
                let _ = write!(ByteWriter(out), "\x1b[{};{}H", s.row + 1, s.col + 1);
                out.extend_from_slice(&s.raw_osc);
                if s.seq_id > max_seq {
                    max_seq = s.seq_id;
                }
            }
        }
        *emitted_up_to = max_seq;
    }

    pub fn save(&self, w: &mut Writer) {
        w.u64(self.next_seq);
        w.u16(self.spans.len().min(MAX_SIZED_SPANS) as u16);
        for s in self.spans.iter().take(MAX_SIZED_SPANS) {
            w.u64(s.seq_id)
                .u16(s.row.min(u16::MAX as usize) as u16)
                .u16(s.col.min(u16::MAX as usize) as u16)
                .u8(s.scale)
                .u16(s.cols.min(u16::MAX as usize) as u16)
                .u16(s.rows.min(u16::MAX as usize) as u16)
                .bytes(&s.raw_osc);
        }
    }

    /// Swaps active spans across primary <-> alternate screen switches while
    /// preserving monotonic `next_seq`.
    pub fn swap_screen(&mut self, saved: &mut SizedTextSpans, entering_alt: bool) {
        if entering_alt {
            saved.spans = std::mem::take(&mut self.spans);
        } else {
            self.spans = std::mem::take(&mut saved.spans);
        }
    }

    pub fn load(r: &mut Reader<'_>) -> Option<Self> {
        let next_seq = r.u64()?;
        let len = r.u16()? as usize;
        if len > MAX_SIZED_SPANS {
            return None;
        }
        let mut spans = Vec::with_capacity(len);
        for _ in 0..len {
            let seq_id = r.u64()?;
            let row = usize::from(r.u16()?);
            let col = usize::from(r.u16()?);
            let scale = r.u8()?.clamp(1, 7);
            let cols = usize::from(r.u16()?);
            let rows = usize::from(r.u16()?);
            let raw_osc = r.bytes()?;
            if raw_osc.len() > MAX_SIZED_RAW + 512 {
                return None;
            }
            spans.push(SizedTextSpan { seq_id, row, col, scale, cols, rows, raw_osc: raw_osc.to_vec() });
        }
        Some(Self { next_seq, spans })
    }
}

/// Unwraps nested multiplexer DCS passthrough:
/// - `DCS tmux;\x1b\x1b... ST` (tmux `allow-passthrough`)
/// - `DCS \x1b\x1b... ST` (GNU `screen` passthrough)
///
/// Returns the unescaped inner sequence if recognized.
pub fn unwrap_mux_dcs(body: &[u8]) -> Option<Vec<u8>> {
    let inner = if let Some(rest) = body.strip_prefix(b"tmux;") {
        rest
    } else if body.starts_with(b"\x1b\x1b") {
        body
    } else {
        return None;
    };
    if inner.is_empty() || inner.len() > MAX_IMAGE_BYTES {
        return None;
    }
    let mut out = Vec::with_capacity(inner.len());
    let mut i = 0;
    while i < inner.len() {
        if inner[i] == 0x1b && inner.get(i + 1) == Some(&0x1b) {
            out.push(0x1b);
            i += 2;
        } else {
            out.push(inner[i]);
            i += 1;
        }
    }
    Some(out)
}

/// Returns true if a DCS body is a Sixel graphics payload (`[params] q <sixel-data>`).
pub fn is_sixel_dcs(body: &[u8]) -> bool {
    for &b in body {
        if b.is_ascii_digit() || b == b';' {
            continue;
        }
        return b == b'q';
    }
    false
}

/// Returns true if an OSC body (after `ESC ]`) is a desktop notification that
/// should be blocked when `notifications == false`.
/// Trims leading zeros on numeric OSC codes and preserves `OSC 9;4;...`
/// (progress bar) and `OSC 9;9;...` (CWD).
pub fn is_notification_osc(body: &[u8]) -> bool {
    let (cmd, rest) = match body.iter().position(|&b| b == b';') {
        Some(p) => (&body[..p], Some(&body[p + 1..])),
        None => (body, None),
    };
    if cmd.is_empty() || !cmd.iter().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let trimmed = cmd.iter().position(|&b| b != b'0').map_or(&b"0"[..], |p| &cmd[p..]);
    match trimmed {
        b"9" => {
            let Some(rest) = rest else { return false };
            !(rest.starts_with(b"4;") || rest == b"4" || rest.starts_with(b"9;") || rest == b"9")
        }
        b"99" => true,
        b"777" => rest.is_some_and(|r| r.starts_with(b"notify;")),
        b"1337" => rest.is_some_and(|r| r.starts_with(b"RequestAttention=")),
        _ => false,
    }
}

/// Returns true if an unterminated OSC prefix flushed at `HOLD_LIMIT` could be
/// a desktop notification (when `notifications == false`), while explicitly
/// allowing `OSC 9;4` (progress bar), `OSC 9;9` (CWD), and non-notification
/// `OSC 1337` subcommands (`File=`, `CurrentDir=`, `SetBadgeFormat=`, `SetUserVar=`).
pub fn is_notification_osc_prefix_dangerous(body: &[u8]) -> bool {
    let (cmd, rest) = match body.iter().position(|&b| b == b';') {
        Some(p) => (&body[..p], Some(&body[p + 1..])),
        None => (body, None),
    };
    if cmd.is_empty() || !cmd.iter().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let trimmed = cmd.iter().position(|&b| b != b'0').map_or(&b"0"[..], |p| &cmd[p..]);
    let Some(rest) = rest else {
        return matches!(trimmed, b"0" | b"9" | b"99" | b"7" | b"77" | b"777" | b"1" | b"13" | b"133" | b"1337");
    };
    match trimmed {
        b"9" => {
            if rest.is_empty() {
                return true;
            }
            !(rest.starts_with(b"4;") || rest == b"4" || rest.starts_with(b"9;") || rest == b"9")
        }
        b"99" => true,
        b"777" => rest.starts_with(b"notify;") || b"notify;".starts_with(rest),
        b"1337" => rest.starts_with(b"RequestAttention=") || b"RequestAttention=".starts_with(rest),
        _ => false,
    }
}

/// Parses `DECRPM` reply (`CSI ? <mode> ; <status> $ y`) returning `(mode, status)`.
pub fn parse_decrpm(raw: &[u8]) -> Option<(u16, u8)> {
    let body = raw.strip_prefix(b"\x1b[?")?.strip_suffix(b"$y")?;
    let s = std::str::from_utf8(body).ok()?;
    let (m, st) = s.split_once(';')?;
    Some((m.parse().ok()?, st.parse().ok()?))
}

/// Splits Kitty control key-value pairs into `(transmit_kv, place_kv)`.
/// Cropping/offset keys (`x`, `y`, `w`, `h`, `X`, `Y`) belong on `a=p` (placement),
/// while format/size/compression keys (`f`, `s`, `v`, `o`, `t`) belong on `a=t`.
fn split_kitty_keys(ctrl: &str) -> (String, String) {
    let mut tx_parts = Vec::new();
    let mut place_parts = Vec::new();
    for pair in ctrl.split(',').filter(|s| !s.is_empty()) {
        if let Some((k, _)) = pair.split_once('=') {
            match k {
                "a" | "m" | "i" | "q" | "C" | "p" | "c" | "r" | "z" | "U" => continue,
                "x" | "y" | "w" | "h" | "X" | "Y" => place_parts.push(pair),
                _ => tx_parts.push(pair),
            }
        }
    }
    (tx_parts.join(","), place_parts.join(","))
}

/// Rewrites a Kitty APC control body so `q=2` is forced for silent restore.
fn force_kitty_quiet(body: &[u8]) -> Vec<u8> {
    let (ctrl, rest) = match body.iter().position(|&b| b == b';') {
        Some(sep) => (&body[..sep], Some(&body[sep..])),
        None => (body, None),
    };
    let ctrl_str = std::str::from_utf8(ctrl).unwrap_or("");
    let mut parts: Vec<&str> = ctrl_str
        .split(',')
        .filter(|p| !p.is_empty() && !p.starts_with("q="))
        .collect();
    parts.push("q=2");
    let mut out = Vec::with_capacity(body.len() + 10);
    out.extend_from_slice(b"\x1b_G");
    out.extend_from_slice(parts.join(",").as_bytes());
    if let Some(rest) = rest {
        out.extend_from_slice(rest);
    }
    out.extend_from_slice(b"\x1b\\");
    out
}

fn encode_kitty_transmit(id: u32, extra_kv: &str, payload: &[u8], quiet: u8) -> Vec<u8> {
    const CHUNK: usize = 4096;
    let mut out = Vec::with_capacity(payload.len() + 64);
    let mut first_hdr = format!("a=t,i={id}");
    if quiet != 0 {
        let _ = write!(first_hdr, ",q={quiet}");
    }
    if !extra_kv.is_empty() {
        first_hdr.push(',');
        first_hdr.push_str(extra_kv);
    }
    if payload.len() <= CHUNK {
        let _ = write!(ByteWriter(&mut out), "\x1b_G{first_hdr};");
        out.extend_from_slice(payload);
        out.extend_from_slice(b"\x1b\\");
        return out;
    }
    let mut offset = 0;
    let mut first = true;
    while offset < payload.len() {
        let end = (offset + CHUNK).min(payload.len());
        let more = u8::from(end < payload.len());
        if first {
            let _ = write!(ByteWriter(&mut out), "\x1b_G{first_hdr},m={more};");
            first = false;
        } else {
            let _ = write!(ByteWriter(&mut out), "\x1b_Gm={more};");
        }
        out.extend_from_slice(&payload[offset..end]);
        out.extend_from_slice(b"\x1b\\");
        offset = end;
    }
    out
}

/// Parses Sixel pixel `(width, height)` from raster attributes `"Pan;Pad;Ph;Pv`
/// or by counting sixel columns & bands (`-` = next 6-px band, `$` = CR).
pub fn parse_sixel_dimensions(dcs: &[u8]) -> (u32, u32) {
    let Some(q) = dcs.iter().position(|&b| b == b'q') else {
        return (DEFAULT_CELL_W as u32, DEFAULT_CELL_H as u32);
    };
    let data = &dcs[q + 1..];
    // Strip trailing ST (`ESC \`).
    let data = data.strip_suffix(b"\x1b\\").unwrap_or(data);
    // Look for raster attribute `"Pan;Pad;Ph;Pv`.
    if let Some(pos) = data.iter().position(|&b| b == b'"') {
        let mut nums = [0u32; 4];
        let mut idx = 0;
        let mut cur = 0u32;
        let mut has = false;
        for &b in &data[pos + 1..] {
            if b.is_ascii_digit() {
                cur = cur.saturating_mul(10).saturating_add(u32::from(b - b'0'));
                has = true;
            } else if b == b';' {
                if idx < 4 {
                    nums[idx] = cur;
                    idx += 1;
                }
                cur = 0;
                has = false;
            } else {
                if has && idx < 4 {
                    nums[idx] = cur;
                    idx += 1;
                }
                break;
            }
        }
        if has && idx < 4 {
            nums[idx] = cur;
        }
        if nums[2] > 0 && nums[3] > 0 {
            return (nums[2].min(16384), nums[3].min(16384));
        }
    }
    // Fallback: count bands and maximum horizontal run.
    let mut bands = 1u32;
    let mut cur_x = 0u32;
    let mut max_x = 0u32;
    let mut i = 0;
    while i < data.len() {
        match data[i] {
            b'-' => {
                max_x = max_x.max(cur_x);
                cur_x = 0;
                bands = bands.saturating_add(1);
                i += 1;
            }
            b'$' => {
                max_x = max_x.max(cur_x);
                cur_x = 0;
                i += 1;
            }
            b'!' => {
                // Repeat introducer `! <count> <char>`
                i += 1;
                let mut rep = 0u32;
                while i < data.len() && data[i].is_ascii_digit() {
                    rep = rep.saturating_mul(10).saturating_add(u32::from(data[i] - b'0'));
                    i += 1;
                }
                if i < data.len() && (0x3f..=0x7e).contains(&data[i]) {
                    cur_x = cur_x.saturating_add(rep.max(1));
                    i += 1;
                }
            }
            b'#' => {
                // Color introducer `#Pc[;Pu;Px;Py;Pz]`
                i += 1;
                while i < data.len() && (data[i].is_ascii_digit() || data[i] == b';') {
                    i += 1;
                }
            }
            0x3f..=0x7e => {
                cur_x = cur_x.saturating_add(1);
                i += 1;
            }
            _ => i += 1,
        }
    }
    max_x = max_x.max(cur_x);
    (max_x.clamp(1, 16384), (bands * 6).clamp(6, 16384))
}

fn parse_iterm_dim(spec: Option<&str>, total_cells: u32, cell_px: u32) -> Option<u32> {
    let spec = spec?.trim();
    if spec.is_empty() || spec == "auto" {
        return None;
    }
    if let Some(px) = spec.strip_suffix("px") {
        let n: u32 = px.parse().ok()?;
        return Some(n.div_ceil(cell_px.max(1)).max(1));
    }
    if let Some(pct) = spec.strip_suffix('%') {
        let n: u32 = pct.parse().ok()?;
        return Some((total_cells.saturating_mul(n) / 100).max(1));
    }
    spec.parse::<u32>().ok().map(|n| n.max(1))
}

/// Decodes up to `max_out` bytes of base64 (ignoring whitespace) to sniff PNG/GIF/JPEG headers.
fn decode_b64_prefix(b64: &[u8], max_out: usize) -> Vec<u8> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' | b'-' => Some(62),
            b'/' | b'_' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity(max_out.min(b64.len() * 3 / 4 + 4));
    let mut quad = [0u8; 4];
    let mut qlen = 0usize;
    for &b in b64 {
        if out.len() >= max_out {
            break;
        }
        if b == b'=' {
            break;
        }
        let Some(v) = val(b) else {
            continue;
        };
        quad[qlen] = v;
        qlen += 1;
        if qlen == 4 {
            out.push((quad[0] << 2) | (quad[1] >> 4));
            if out.len() < max_out {
                out.push((quad[1] << 4) | (quad[2] >> 2));
            }
            if out.len() < max_out {
                out.push((quad[2] << 6) | quad[3]);
            }
            qlen = 0;
        }
    }
    if qlen >= 2 && out.len() < max_out {
        out.push((quad[0] << 2) | (quad[1] >> 4));
    }
    if qlen >= 3 && out.len() < max_out {
        out.push((quad[1] << 4) | (quad[2] >> 2));
    }
    out
}

/// Sniffs `(width_px, height_px)` from base64-encoded PNG, GIF, or JPEG headers.
pub fn sniff_base64_image_size(b64: &[u8]) -> Option<(u32, u32)> {
    let raw = decode_b64_prefix(b64, 4096);
    // PNG: 8-byte signature + IHDR chunk (width at 16..20, height at 20..24)
    if raw.len() >= 24 && &raw[..8] == b"\x89PNG\r\n\x1a\n" {
        let w = u32::from_be_bytes([raw[16], raw[17], raw[18], raw[19]]);
        let h = u32::from_be_bytes([raw[20], raw[21], raw[22], raw[23]]);
        if w > 0 && h > 0 {
            return Some((w.min(16384), h.min(16384)));
        }
    }
    // GIF: "GIF87a" / "GIF89a", width at 6..8, height at 8..10 (little-endian)
    if raw.len() >= 10 && (&raw[..6] == b"GIF87a" || &raw[..6] == b"GIF89a") {
        let w = u32::from(u16::from_le_bytes([raw[6], raw[7]]));
        let h = u32::from(u16::from_le_bytes([raw[8], raw[9]]));
        if w > 0 && h > 0 {
            return Some((w.min(16384), h.min(16384)));
        }
    }
    // JPEG: SOI (FF D8) followed by SOF0/SOF2 markers (FF C0 / FF C2)
    if raw.len() >= 4 && raw[0] == 0xff && raw[1] == 0xd8 {
        let mut i = 2;
        while i + 9 < raw.len() {
            if raw[i] != 0xff {
                i += 1;
                continue;
            }
            let marker = raw[i + 1];
            if matches!(marker, 0xc0..=0xc2) {
                let h = u32::from(u16::from_be_bytes([raw[i + 5], raw[i + 6]]));
                let w = u32::from(u16::from_be_bytes([raw[i + 7], raw[i + 8]]));
                if w > 0 && h > 0 {
                    return Some((w.min(16384), h.min(16384)));
                }
                break;
            }
            if marker == 0xd9 || marker == 0xda {
                break;
            }
            let seg_len = usize::from(u16::from_be_bytes([raw[i + 2], raw[i + 3]]));
            if seg_len < 2 {
                break;
            }
            i += 2 + seg_len;
        }
    }
    None
}

struct ByteWriter<'a>(&'a mut Vec<u8>);

impl std::fmt::Write for ByteWriter<'_> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.0.extend_from_slice(s.as_bytes());
        Ok(())
    }
}
