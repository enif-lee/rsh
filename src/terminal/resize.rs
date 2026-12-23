use super::*;
use crate::terminal_ext::{GraphicProtocol, ImagePlacement};

/// Alacritty pushes only enough rows into history to keep the cursor visible.
/// On growth it pulls back at most the available hot history.
fn row_shift(term: &Term<Events>, rows: usize) -> i32 {
    let grid = term.grid();
    if rows < term.screen_lines() {
        -(grid.cursor.point.line.0 + 1 - rows as i32).max(0)
    } else {
        (rows - term.screen_lines()).min(grid.history_size()) as i32
    }
}

fn resize_anchors(
    marks: &mut PromptMarks,
    sized: &mut SizedTextSpans,
    placements: &mut Vec<ImagePlacement>,
    shift: i32,
    size: (u16, u16),
    history: usize,
) {
    let (cols, rows) = (usize::from(size.0), usize::from(size.1));
    if shift < 0 {
        marks.on_scroll_up(0, rows + (-shift) as usize, (-shift) as usize, history > 0);
        sized.on_scroll_up(0, rows + (-shift) as usize, (-shift) as usize);
    } else if shift > 0 {
        marks.pull_history(shift as usize);
        sized.on_scroll_down(0, rows, shift as usize);
    }
    marks.on_resize(rows, cols);
    sized.on_resize(rows, cols);
    placements.retain_mut(|p| {
        p.row += shift;
        let back = if p.protocol == GraphicProtocol::Kitty { history as i32 } else { 0 };
        p.row >= -back && p.row < rows as i32 && p.col < cols
    });
}

impl Terminal {
    pub fn resize(&mut self, cols: u16, rows: u16) {
        let (cols, rows) = (cols.max(1), rows.max(1));
        if (cols, rows) == self.size {
            return;
        }
        let alt = self.alt_screen();
        let flags = KeyboardModes::from_bits_truncate(self.kitty_flags());
        let extra = &mut self.extra;
        let term = self.term.get_mut();
        let shift = row_shift(term, usize::from(rows));
        if let (Some(marks), Some(sized)) = (&mut extra.saved_primary_marks, &mut extra.saved_primary_sized) {
            let placements = &mut extra.saved_primary_placements;
            if !placements.is_empty() || !marks.visible.is_empty() || !marks.history.is_empty() || !sized.is_empty() {
                // As in render(), the primary grid is only accessible while active.
                // swap_alt clears the alternate grid on re-entry. Let it clear a
                // scratch row instead of copying and resetting the entire screen.
                let scratch = alacritty_terminal::grid::Grid::new(1, 2, 0);
                let grid = std::mem::replace(term.grid_mut(), scratch);
                let selection = term.selection.take();
                term.swap_alt();
                let primary_shift = row_shift(term, usize::from(rows));
                term.swap_alt();
                *term.grid_mut() = grid;
                term.selection = selection;
                term.set_keyboard_mode(flags, KeyboardModesApplyBehavior::Replace);
                resize_anchors(marks, sized, placements, primary_shift, (cols, rows), self.history);
            }
        }
        if !extra.graphics.placements.is_empty() {
            extra.graphics.moved = true;
        }
        resize_anchors(
            &mut extra.prompt_marks, &mut extra.sized_text, &mut extra.graphics.placements,
            shift, (cols, rows), if alt { 0 } else { self.history },
        );
        self.size = (cols, rows);
        term.resize(TermSize::new(usize::from(cols.max(2)), usize::from(rows)));
        self.hash_cache.get_mut().invalidate();
        self.view_window.get_mut().invalidate();
        if self.kept.get_mut().is_empty() {
            self.kept.get_mut().cols = cols;
        }
        extra.region = (0, usize::from(rows));
        extra.kept_alt = None;
    }
}
