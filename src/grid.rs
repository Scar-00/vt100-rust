use crate::term::BufWrite as _;
use alloc::{string::String, vec::Vec};

#[derive(Clone, Debug)]
pub struct Grid {
    size: Size,
    pos: Pos,
    saved_pos: Pos,
    /// The screen rows. A ring buffer, so that scrolling the whole screen
    /// only has to move rows between the ends of it and the scrollback.
    rows: alloc::collections::VecDeque<crate::row::Row>,
    scroll_top: u16,
    scroll_bottom: u16,
    origin_mode: bool,
    saved_origin_mode: bool,
    scrollback: Option<ScrollbackState>,
}

#[derive(Clone, Debug)]
struct ScrollbackState {
    rows: alloc::collections::VecDeque<crate::row::Row>,
    capacity: usize,
    offset: usize,
    /// The number of rows of scrollback there *would* be if the scrollback
    /// capacity were unlimited.
    unbounded_len: usize,
}

#[derive(Clone, Copy, Debug)]
pub enum Scrollback {
    Disabled,
    Enabled { capacity: usize },
}

impl Grid {
    pub fn new(size: Size, scrollback: Scrollback) -> Self {
        let scrollback = match scrollback {
            Scrollback::Disabled => None,
            Scrollback::Enabled { capacity } => Some(ScrollbackState {
                rows: alloc::collections::VecDeque::new(),
                capacity,
                offset: 0,
                unbounded_len: 0,
            }),
        };
        Self {
            size,
            pos: Pos::default(),
            saved_pos: Pos::default(),
            rows: alloc::collections::VecDeque::new(),
            scroll_top: 0,
            scroll_bottom: size.rows() - 1,
            origin_mode: false,
            saved_origin_mode: false,
            scrollback,
        }
    }

    pub fn allocate_rows(&mut self) {
        if self.rows.is_empty() {
            self.rows.resize_with(usize::from(self.size.rows()), || {
                crate::row::Row::new(self.size.cols())
            });
        }
    }

    pub fn clear(&mut self) {
        self.pos = Pos::default();
        self.saved_pos = Pos::default();
        for row in self.drawing_rows_mut() {
            row.reset();
        }
        self.scroll_top = 0;
        self.scroll_bottom = self.size.rows() - 1;
        self.origin_mode = false;
        self.saved_origin_mode = false;
    }

    pub fn size(&self) -> Size {
        self.size
    }

    pub fn set_size<F>(&mut self, size: Size, on_row: F)
    where
        F: FnMut(&crate::row::Row),
    {
        if size == self.size {
            return;
        }

        // Only the primary screen (the grid with scrollback) reflows. The
        // alternate screen belongs to full-screen programs, which redraw
        // themselves after a resize anyway.
        if size.cols() != self.size.cols()
            && self.scrollback.is_some()
            && !self.rows.is_empty()
        {
            self.reflow(size, on_row);
            return;
        }

        // xterm always resets the scroll region and scrollback offset when the
        // screen is resized.
        self.scroll_top = 0;
        self.scroll_bottom = self.size.rows() - 1;
        if let Some(scrollback) = &mut self.scrollback {
            scrollback.offset = 0;
        }

        let new_row = || crate::row::Row::new(size.cols());
        let diff = self.size.rows().abs_diff(size.rows());
        // `rows` might be empty if this is the alternate screen and the rows
        // haven't been allocated (Self::allocate_rows) yet.
        let is_empty = self.rows.is_empty();
        let pos_diff = if is_empty {
            0
        } else if size.rows() < self.size.rows() {
            let num_excess_bottom = self.size.rows() - self.pos.row - 1;
            let num_pushed = diff.saturating_sub(num_excess_bottom);
            self.scroll_up(num_pushed, on_row);
            self.rows.truncate(size.rows().into());
            num_pushed
        } else if let Some(scrollback) = &mut self.scrollback {
            let num_pulled = u16::try_from(scrollback.unbounded_len)
                .unwrap_or(u16::MAX)
                .min(diff);
            // Number of rows actually pulled from scrollback.
            let num_pulled_scrollback =
                scrollback.rows.len().min(num_pulled.into());
            // Number of blank rows inserted at the top, because our scrollback
            // buffer isn't as large as the theoretical amount of scrollback
            // an unbounded terminal would have.
            let num_pulled_blank =
                usize::from(num_pulled) - num_pulled_scrollback;
            let pulled: Vec<crate::row::Row> =
                core::iter::repeat_with(new_row)
                    .take(num_pulled_blank)
                    .chain(
                        scrollback
                            .rows
                            .drain(
                                scrollback.rows.len() - num_pulled_scrollback..,
                            )
                            .map(|mut row| {
                                // `resize` below treats trimmed rows
                                // differently (it clears `wrapped`)
                                row.trim_if_pending();
                                row
                            }),
                    )
                    .collect();
            for row in pulled.into_iter().rev() {
                self.rows.push_front(row);
            }
            self.rows.resize_with(size.rows().into(), new_row);
            scrollback.unbounded_len -= usize::from(num_pulled);
            num_pulled
        } else {
            self.rows.resize_with(size.rows().into(), new_row);
            0
        };

        if let Some(row) = self.rows.back_mut() {
            // The last row is maintained to always be a valid row
            row.wrap(false);
        }
        for row in &mut self.rows {
            row.resize(size.cols(), crate::Cell::new());
        }

        // Maintain the cursor position relative to the bottom-left corner of
        // the screen.
        if size.rows() < self.size.rows() {
            self.pos.row = self.pos.row.saturating_sub(pos_diff);
            self.saved_pos.row = self
                .saved_pos
                .row
                .saturating_sub(pos_diff)
                .min(size.rows() - 1);
        } else {
            self.pos.row += pos_diff;
            self.saved_pos.row += pos_diff;
        }

        self.pos.col = self.pos.col.min(size.cols() - 1);
        self.saved_pos.col = self.saved_pos.col.min(size.cols() - 1);
        self.scroll_bottom = size.rows() - 1;
        self.size = size;

        if !is_empty {
            debug_assert_eq!(self.rows.len(), usize::from(self.size.rows()));
        }
        debug_assert!(self.pos.row < self.size.rows());
        debug_assert!(self.pos.col < self.size.cols());
        debug_assert!(self.saved_pos.row < self.size.rows());
        debug_assert!(self.saved_pos.col < self.size.cols());
    }

    /// Resizes the grid to a new width by rewrapping soft-wrapped lines, in
    /// both the scrollback and the screen.
    ///
    /// Rows joined by the `wrapped` flag form one logical line. Each line is
    /// laid out again at the new width; wide characters that would straddle
    /// the right edge move to the next row. The cursor and saved cursor keep
    /// their place in the text. The screen is then positioned so the cursor
    /// keeps its distance from the bottom, as a height-only resize does, and
    /// everything above the screen becomes scrollback.
    fn reflow<F>(&mut self, size: Size, mut on_row: F)
    where
        F: FnMut(&crate::row::Row),
    {
        let Some(mut scrollback) = self.scrollback.take() else {
            return;
        };
        let old = self.size;
        let old_cols = usize::from(old.cols());
        let new_height = usize::from(size.rows());

        // Rows an unbounded scrollback would hold but ours dropped. A
        // height-only resize pulls these back as blank rows when the screen
        // grows, so a screenful of them takes part in the reflow too.
        let lost = scrollback.unbounded_len - scrollback.rows.len();
        let virtual_rows = lost.min(new_height);
        let lost = lost - virtual_rows;
        let below_cursor = usize::from(old.rows() - 1 - self.pos.row);
        let scrollback_len = virtual_rows + scrollback.rows.len();
        let cursor = (
            scrollback_len + usize::from(self.pos.row),
            usize::from(self.pos.col),
        );
        let saved = (
            scrollback_len + usize::from(self.saved_pos.row),
            usize::from(self.saved_pos.col),
        );

        let old_rows: Vec<crate::row::Row> =
            core::iter::repeat_with(|| crate::row::Row::new(old.cols()))
                .take(virtual_rows)
                .chain(scrollback.rows.drain(..))
                .chain(self.rows.drain(..))
                .collect();
        let num_old_rows = old_rows.len();

        let mut layout = Reflow::new(size.cols());
        let mut old_rows = old_rows.into_iter().enumerate().peekable();
        while let Some((i, row)) = old_rows.next() {
            let wrapped = row.wrapped() && i + 1 < num_old_rows;
            let mut cells = row.into_cells();
            if wrapped {
                // Scrollback rows are trimmed when stored; pad a wrapped one
                // back out so it contributes its full width.
                cells.resize(old_cols, crate::Cell::new());
                // A wide character that didn't fit in the last column left
                // that column blank and moved to the next row. The blank is
                // padding, not text.
                let next_starts_wide = old_rows
                    .peek()
                    .and_then(|(_, next)| next.get(0))
                    .is_some_and(crate::Cell::is_wide);
                if next_starts_wide
                    && cells.last().is_some_and(crate::cell::Cell::is_default)
                {
                    cells.pop();
                }
            } else {
                cells.truncate(old_cols);
                let content = cells
                    .iter()
                    .rposition(|c| !c.is_default())
                    .map_or(0, |last| last + 1);
                cells.truncate(content);
            }
            let marks = [cursor, saved].map(|(row, col)| (row == i).then_some(col));
            layout.push(cells, marks, !wrapped);
        }

        let Reflow {
            rows: mut new_rows,
            marks: [new_cursor, new_saved],
            ..
        } = layout;
        // Every old row, the cursor's included, lands in some line.
        let (cursor_row, cursor_col) = new_cursor.unwrap_or_default();
        let (saved_row, saved_col) = new_saved.unwrap_or_default();

        // Keep the cursor's distance from the bottom of the screen, losing
        // blank rows below it first when the screen gets shorter.
        let below = if size.rows() < old.rows() {
            below_cursor.saturating_sub(usize::from(old.rows() - size.rows()))
        } else {
            below_cursor
        }
        .min(new_height - 1);
        let mut bottom = cursor_row + below;
        // Text below the cursor stays on screen if the cursor can stay too.
        if let Some(last) = new_rows.iter().rposition(|r| !r.is_blank()) {
            bottom = bottom.max(last).min(cursor_row + new_height - 1);
        }
        let top = (bottom + 1).saturating_sub(new_height);
        let end = top + new_height;
        new_rows.truncate(end);
        new_rows.resize_with(end, || crate::row::Row::new(size.cols()));
        let mut screen = new_rows.split_off(top);
        // Reflow leaves rows only as long as their text; screen rows are
        // always the full width.
        for row in &mut screen {
            row.grow(size.cols(), crate::Cell::new());
        }
        // Blank rows each stay one row, so the virtual ones are still first.
        // Those not on screen go back to being virtual.
        new_rows.drain(..virtual_rows.min(top));

        let overflow = new_rows.len().saturating_sub(scrollback.capacity);
        for row in new_rows.drain(..overflow) {
            on_row(&row);
        }
        scrollback.rows.extend(new_rows.into_iter().map(|mut row| {
            row.trim();
            row
        }));
        scrollback.unbounded_len = lost + top;
        scrollback.offset = 0;
        self.scrollback = Some(scrollback);
        self.rows = screen.into();
        if let Some(row) = self.rows.back_mut() {
            // The last row is maintained to always be a valid row
            row.wrap(false);
        }

        let to_u16 = |n: usize| u16::try_from(n).unwrap_or(u16::MAX);
        // `cursor_col` can equal the width: a wrap is pending, exactly as it
        // was before the resize.
        self.pos = Pos {
            row: to_u16(cursor_row - top),
            col: to_u16(cursor_col),
        };
        self.saved_pos = Pos {
            row: to_u16(saved_row.saturating_sub(top).min(new_height - 1)),
            col: to_u16(saved_col).min(size.cols() - 1),
        };
        self.scroll_top = 0;
        self.scroll_bottom = size.rows() - 1;
        self.size = size;

        debug_assert_eq!(self.rows.len(), new_height);
        debug_assert!(self.pos.row < self.size.rows());
        debug_assert!(self.pos.col <= self.size.cols());
    }

    pub fn pos(&self) -> Pos {
        self.pos
    }

    pub fn set_pos(&mut self, mut pos: Pos) {
        if self.origin_mode {
            pos.row = pos.row.saturating_add(self.scroll_top);
        }
        self.pos = pos;
        self.row_clamp_top(self.origin_mode);
        self.row_clamp_bottom(self.origin_mode);
        self.col_clamp();
    }

    pub fn save_cursor(&mut self) {
        self.saved_pos = self.pos;
        self.saved_origin_mode = self.origin_mode;
    }

    pub fn restore_cursor(&mut self) {
        self.pos = self.saved_pos;
        self.origin_mode = self.saved_origin_mode;
    }

    pub fn visible_rows(&self) -> impl Iterator<Item = &crate::row::Row> {
        self.scrollback
            .as_ref()
            .map(|s| s.rows.iter().skip(s.rows.len() - s.offset))
            .into_iter()
            .flatten()
            .chain(&self.rows)
            .take(self.rows.len())
    }

    pub fn drawing_rows_mut(
        &mut self,
    ) -> impl Iterator<Item = &mut crate::row::Row> {
        self.rows.iter_mut()
    }

    pub fn visible_row(&self, row: u16) -> Option<&crate::row::Row> {
        // Indexed directly rather than through `visible_rows`, whose
        // flattened chain walks every row above this one: renderers call
        // this once per cell.
        let row = usize::from(row);
        if row >= self.rows.len() {
            return None;
        }
        match &self.scrollback {
            Some(scrollback) if row < scrollback.offset => scrollback
                .rows
                .get(scrollback.rows.len() - scrollback.offset + row),
            Some(scrollback) => self.rows.get(row - scrollback.offset),
            None => self.rows.get(row),
        }
    }

    pub fn drawing_row(&self, row: u16) -> Option<&crate::row::Row> {
        self.rows.get(usize::from(row))
    }

    pub fn drawing_row_mut(
        &mut self,
        row: u16,
    ) -> Option<&mut crate::row::Row> {
        self.rows.get_mut(usize::from(row))
    }

    pub fn current_row_mut(&mut self) -> &mut crate::row::Row {
        self.drawing_row_mut(self.pos.row)
            // we assume self.pos.row is always valid
            .unwrap()
    }

    pub fn visible_cell(&self, pos: Pos) -> Option<&crate::Cell> {
        self.visible_row(pos.row).and_then(|r| r.get(pos.col))
    }

    pub fn drawing_cell(&self, pos: Pos) -> Option<&crate::Cell> {
        self.drawing_row(pos.row).and_then(|r| r.get(pos.col))
    }

    pub fn drawing_cell_mut(&mut self, pos: Pos) -> Option<&mut crate::Cell> {
        self.drawing_row_mut(pos.row)
            .and_then(|r| r.get_mut(pos.col))
    }

    /// Fast path for drawing a narrow (width 1) character at the cursor when
    /// the cursor is inside the row (so no wrapping is needed) and no wide
    /// character cleanup is needed. Returns `false` without changing anything
    /// if the general path has to be taken.
    #[inline]
    pub fn put_narrow(&mut self, c: char, attrs: crate::attrs::Attrs) -> bool {
        if self.pos.col >= self.size.cols() {
            return false;
        }
        let Some(row) = self.rows.get_mut(usize::from(self.pos.row)) else {
            return false;
        };
        if row.put_narrow(usize::from(self.pos.col), c, attrs) {
            self.pos.col += 1;
            true
        } else {
            false
        }
    }

    /// Like [`Self::put_narrow`], for a wide (width 2) character that fits
    /// in the rest of the row.
    #[inline]
    pub fn put_wide(&mut self, c: char, attrs: crate::attrs::Attrs) -> bool {
        if self.pos.col + 2 > self.size.cols() {
            return false;
        }
        let Some(row) = self.rows.get_mut(usize::from(self.pos.row)) else {
            return false;
        };
        if row.put_wide(usize::from(self.pos.col), c, attrs) {
            self.pos.col += 2;
            true
        } else {
            false
        }
    }

    /// Draws the start of `text` at the cursor, stopping at the end of the
    /// row or at the first character that [`Self::put_narrow`] or
    /// [`Self::put_wide`] would refuse (see [`crate::row::Row::put_str`]).
    /// Returns how many bytes were drawn and the last character drawn.
    #[inline]
    pub fn put_str(
        &mut self,
        text: &str,
        attrs: crate::attrs::Attrs,
    ) -> (usize, Option<char>) {
        let cols = usize::from(self.size.cols());
        let Some(row) = self.rows.get_mut(usize::from(self.pos.row)) else {
            return (0, None);
        };
        let (n, col, last) =
            row.put_str(usize::from(self.pos.col), cols, text, attrs);
        // col only moves forward up to cols, so it fits
        #[allow(clippy::cast_possible_truncation)]
        {
            self.pos.col = col as u16;
        }
        (n, last)
    }

    pub fn scrollback_capacity(&self) -> usize {
        self.scrollback.as_ref().map_or(0, |s| s.capacity)
    }

    pub fn scrollback_len(&self) -> usize {
        self.scrollback.as_ref().map_or(0, |s| s.rows.len())
    }

    pub fn scrollback(&self) -> usize {
        self.scrollback.as_ref().map_or(0, |s| s.offset)
    }

    /// Ensures every visible row of scrollback is at least the width of the
    /// screen.
    fn grow_visible_scrollback(scrollback: &mut ScrollbackState, size: Size) {
        let scrollback_len = scrollback.rows.len();
        scrollback
            .rows
            .iter_mut()
            .skip(scrollback_len - scrollback.offset)
            .take(size.rows().into())
            .for_each(|row| {
                row.grow(size.cols(), crate::cell::Cell::new());
            });
    }

    pub fn set_scrollback(&mut self, rows: usize) {
        let Some(scrollback) = &mut self.scrollback else {
            return;
        };
        scrollback.offset = rows.min(scrollback.rows.len());
        Self::grow_visible_scrollback(scrollback, self.size);
    }

    pub fn write_contents(&self, contents: &mut String) {
        let mut wrapping = false;
        for row in self.visible_rows() {
            row.write_contents(contents, 0, self.size.cols(), wrapping);
            if !row.wrapped() {
                contents.push('\n');
            }
            wrapping = row.wrapped();
        }

        while contents.ends_with('\n') {
            contents.truncate(contents.len() - 1);
        }
    }

    pub fn write_contents_formatted(
        &self,
        contents: &mut String,
    ) -> crate::attrs::Attrs {
        crate::term::ClearAttrs.write_buf(contents);
        crate::term::ClearScreen.write_buf(contents);

        let mut prev_attrs = crate::attrs::Attrs::default();
        let mut prev_pos = Pos::default();
        let mut wrapping = false;

        for (i, row) in self.visible_rows().enumerate() {
            // we limit the number of cols to a u16 (see Size), so
            // visible_rows() can never return more rows than will fit
            let i = i.try_into().unwrap();
            let (new_pos, new_attrs) = row.write_contents_formatted(
                contents,
                0,
                self.size.cols(),
                i,
                wrapping,
                Some(prev_pos),
                Some(prev_attrs),
            );
            prev_pos = new_pos;
            prev_attrs = new_attrs;
            wrapping = row.wrapped();
        }

        self.write_cursor_position_formatted(
            contents,
            Some(prev_pos),
            Some(prev_attrs),
        );

        prev_attrs
    }

    pub fn write_contents_formatted_basic(
        &self,
        writer: &mut impl alloc::fmt::Write,
        range: crate::capture::BasicFormattedCaptureRange<'_>,
    ) -> alloc::fmt::Result {
        fn write<'a>(
            rows: impl Iterator<Item = &'a crate::row::Row>,
            writer: &mut impl alloc::fmt::Write,
            state: &mut crate::capture::BasicFormattedCaptureState,
        ) -> alloc::fmt::Result {
            rows.map(crate::capture::RowContents)
                .try_for_each(|row| row.write_formatted_basic(writer, state))
        }
        match range {
            crate::capture::BasicFormattedCaptureRange::Full(state) => {
                if let Some(scrollback) = &self.scrollback {
                    write(scrollback.rows.iter(), writer, state)?;
                }
                write(self.rows.iter(), writer, state)
            }
            crate::capture::BasicFormattedCaptureRange::Visible => write(
                self.visible_rows(),
                writer,
                &mut crate::capture::BasicFormattedCaptureState::new(),
            ),
        }
    }

    pub fn write_contents_diff(
        &self,
        contents: &mut String,
        prev: &Self,
        mut prev_attrs: crate::attrs::Attrs,
    ) -> crate::attrs::Attrs {
        let mut prev_pos = prev.pos;
        let mut wrapping = false;
        let mut prev_wrapping = false;
        for (i, (row, prev_row)) in
            self.visible_rows().zip(prev.visible_rows()).enumerate()
        {
            // we limit the number of cols to a u16 (see Size), so
            // visible_rows() can never return more rows than will fit
            let i = i.try_into().unwrap();
            let (new_pos, new_attrs) = row.write_contents_diff(
                contents,
                prev_row,
                0,
                self.size.cols(),
                i,
                wrapping,
                prev_wrapping,
                prev_pos,
                prev_attrs,
            );
            prev_pos = new_pos;
            prev_attrs = new_attrs;
            wrapping = row.wrapped();
            prev_wrapping = prev_row.wrapped();
        }

        self.write_cursor_position_formatted(
            contents,
            Some(prev_pos),
            Some(prev_attrs),
        );

        prev_attrs
    }

    pub fn write_cursor_position_formatted(
        &self,
        contents: &mut String,
        prev_pos: Option<Pos>,
        prev_attrs: Option<crate::attrs::Attrs>,
    ) {
        let prev_attrs = prev_attrs.unwrap_or_default();
        // writing a character to the last column of a row doesn't wrap the
        // cursor immediately - it waits until the next character is actually
        // drawn. it is only possible for the cursor to have this kind of
        // position after drawing a character though, so if we end in this
        // position, we need to redraw the character at the end of the row.
        if prev_pos != Some(self.pos) && self.pos.col >= self.size.cols() {
            let mut pos = Pos {
                row: self.pos.row,
                col: self.size.cols() - 1,
            };
            if self
                .drawing_cell(pos)
                // we assume self.pos.row is always valid, and self.size.cols
                // - 1 is always a valid column
                .unwrap()
                .is_wide_continuation()
            {
                pos.col = self.size.cols() - 2;
            }
            let cell =
                // we assume self.pos.row is always valid, and self.size.cols
                // - 2 must be a valid column because self.size.cols - 1 is
                // always valid and we just checked that the cell at
                // self.size.cols - 1 is a wide continuation character, which
                // means that the first half of the wide character must be
                // before it
                self.drawing_cell(pos).unwrap();
            if cell.has_contents() {
                if let Some(prev_pos) = prev_pos {
                    crate::term::MoveFromTo::new(prev_pos, pos)
                        .write_buf(contents);
                } else {
                    crate::term::MoveTo::new(pos).write_buf(contents);
                }
                cell.attrs().write_escape_code_diff(contents, &prev_attrs);
                contents.push_str(cell.contents());
                prev_attrs.write_escape_code_diff(contents, cell.attrs());
            } else {
                // if the cell doesn't have contents, we can't have gotten
                // here by drawing a character in the last column. this means
                // that as far as i'm aware, we have to have reached here from
                // a newline when we were already after the end of an earlier
                // row. in the case where we are already after the end of an
                // earlier row, we can just write a few newlines, otherwise we
                // also need to do the same as above to get ourselves to after
                // the end of a row.
                let mut found = false;
                for i in (0..self.pos.row).rev() {
                    pos.row = i;
                    pos.col = self.size.cols() - 1;
                    if self
                        .drawing_cell(pos)
                        // i is always less than self.pos.row, which we assume
                        // to be always valid, so it must also be valid.
                        // self.size.cols - 1 is always a valid col.
                        .unwrap()
                        .is_wide_continuation()
                    {
                        pos.col = self.size.cols() - 2;
                    }
                    let cell = self
                        .drawing_cell(pos)
                        // i is always less than self.pos.row, which we assume
                        // to be always valid, so it must also be valid.
                        // self.size.cols - 2 is valid because self.size.cols
                        // - 1 is always valid, and col gets set to
                        // self.size.cols - 2 when the cell at self.size.cols
                        // - 1 is a wide continuation character, meaning that
                        // the first half of the wide character must be before
                        // it
                        .unwrap();
                    if cell.has_contents() {
                        if let Some(prev_pos) = prev_pos {
                            if prev_pos.row != i
                                || prev_pos.col < self.size.cols()
                            {
                                crate::term::MoveFromTo::new(prev_pos, pos)
                                    .write_buf(contents);
                                cell.attrs().write_escape_code_diff(
                                    contents,
                                    &prev_attrs,
                                );
                                contents.push_str(cell.contents());
                                prev_attrs.write_escape_code_diff(
                                    contents,
                                    cell.attrs(),
                                );
                            }
                        } else {
                            crate::term::MoveTo::new(pos).write_buf(contents);
                            cell.attrs().write_escape_code_diff(
                                contents,
                                &prev_attrs,
                            );
                            contents.push_str(cell.contents());
                            prev_attrs.write_escape_code_diff(
                                contents,
                                cell.attrs(),
                            );
                        }
                        contents.push_str(
                            &"\n".repeat(usize::from(self.pos.row - i)),
                        );
                        found = true;
                        break;
                    }
                }

                // this can happen if you get the cursor off the end of a row,
                // and then do something to clear the end of the current row
                // without moving the cursor (IL, DL, ED, EL, etc). we know
                // there can't be something in the last column because we
                // would have caught that above, so it should be safe to
                // overwrite it.
                if !found {
                    pos = Pos {
                        row: self.pos.row,
                        col: self.size.cols() - 1,
                    };
                    if let Some(prev_pos) = prev_pos {
                        crate::term::MoveFromTo::new(prev_pos, pos)
                            .write_buf(contents);
                    } else {
                        crate::term::MoveTo::new(pos).write_buf(contents);
                    }
                    contents.push(' ');
                    // we know that the cell has no contents, but it still may
                    // have drawing attributes (background color, etc)
                    let end_cell = self
                        .drawing_cell(pos)
                        // we assume self.pos.row is always valid, and
                        // self.size.cols - 1 is always a valid column
                        .unwrap();
                    end_cell
                        .attrs()
                        .write_escape_code_diff(contents, &prev_attrs);
                    crate::term::SaveCursor.write_buf(contents);
                    crate::term::Backspace.write_buf(contents);
                    crate::term::EraseChar::new(1).write_buf(contents);
                    crate::term::RestoreCursor.write_buf(contents);
                    prev_attrs
                        .write_escape_code_diff(contents, end_cell.attrs());
                }
            }
        } else if let Some(prev_pos) = prev_pos {
            crate::term::MoveFromTo::new(prev_pos, self.pos)
                .write_buf(contents);
        } else {
            crate::term::MoveTo::new(self.pos).write_buf(contents);
        }
    }

    pub fn erase_all(&mut self, attrs: crate::attrs::Attrs) {
        for row in self.drawing_rows_mut() {
            row.clear(attrs);
        }
    }

    pub fn erase_all_forward(&mut self, attrs: crate::attrs::Attrs) {
        let pos = self.pos;
        for row in self.drawing_rows_mut().skip(usize::from(pos.row) + 1) {
            row.clear(attrs);
        }

        self.erase_row_forward(attrs);
    }

    pub fn erase_all_backward(&mut self, attrs: crate::attrs::Attrs) {
        let pos = self.pos;
        for row in self.drawing_rows_mut().take(usize::from(pos.row)) {
            row.clear(attrs);
        }

        self.erase_row_backward(attrs);
    }

    pub fn erase_all_scrollback<F>(&mut self, mut on_row: F)
    where
        F: FnMut(&crate::row::Row),
    {
        if let Some(scrollback) = &mut self.scrollback {
            for row in scrollback.rows.drain(..) {
                on_row(&row);
            }
            scrollback.unbounded_len = 0;
            scrollback.offset = 0;
        }
    }

    pub fn erase_row(&mut self, attrs: crate::attrs::Attrs) {
        self.current_row_mut().clear(attrs);
    }

    pub fn erase_row_forward(&mut self, attrs: crate::attrs::Attrs) {
        let size = self.size;
        let pos = self.pos;
        let row = self.current_row_mut();
        for col in pos.col..size.cols() {
            row.erase(col, attrs);
        }
    }

    pub fn erase_row_backward(&mut self, attrs: crate::attrs::Attrs) {
        let size = self.size;
        let pos = self.pos;
        let row = self.current_row_mut();
        for col in 0..=pos.col.min(size.cols() - 1) {
            row.erase(col, attrs);
        }
    }

    pub fn insert_cells(&mut self, count: u16) {
        let pos = self.pos;
        let row = self.current_row_mut();
        row.insert(pos.col, count);
    }

    pub fn delete_cells(&mut self, count: u16) {
        let size = self.size;
        let pos = self.pos;
        let row = self.current_row_mut();
        row.remove(pos.col..pos.col.saturating_add(count).min(size.cols()));
    }

    pub fn erase_cells(&mut self, count: u16, attrs: crate::attrs::Attrs) {
        let size = self.size;
        let pos = self.pos;
        let row = self.current_row_mut();
        for col in pos.col..((pos.col.saturating_add(count)).min(size.cols()))
        {
            row.erase(col, attrs);
        }
    }

    pub fn insert_lines(&mut self, count: u16) {
        if count == 0 {
            return;
        }
        if !(self.scroll_top..=self.scroll_bottom).contains(&self.pos.row) {
            return;
        }
        let between = &mut self.rows.make_contiguous()
            [usize::from(self.pos.row)..=usize::from(self.scroll_bottom)];
        let num_between = between.len();
        let num_removed = usize::from(count).min(num_between);
        between.rotate_right(num_removed);
        for row in &mut between[..num_removed] {
            row.reset();
        }
        // self.scroll_bottom is maintained to always be a valid row
        self.rows[usize::from(self.scroll_bottom)].wrap(false);
    }

    pub fn delete_lines(&mut self, count: u16) {
        if !(self.scroll_top..=self.scroll_bottom).contains(&self.pos.row) {
            return;
        }
        let between = &mut self.rows.make_contiguous()
            [usize::from(self.pos.row)..=usize::from(self.scroll_bottom)];
        let num_between = between.len();
        let num_removed = usize::from(count).min(num_between);
        for row in &mut between[..num_removed] {
            row.reset();
        }
        between.rotate_left(num_removed);
    }

    pub fn scroll_up<F>(&mut self, count: u16, mut on_row: F)
    where
        F: FnMut(&crate::row::Row),
    {
        if self.scroll_top == 0
            && usize::from(self.scroll_bottom) + 1 == self.rows.len()
        {
            self.scroll_up_screen(count, on_row);
            return;
        }

        // This can be true even when `self.scrollback` is `None`; it controls
        // whether we call the `on_row` callback.
        let scrollback_enabled = self.scroll_top == 0;
        let between = &mut self.rows.make_contiguous()
            [usize::from(self.scroll_top)..=usize::from(self.scroll_bottom)];
        let num_between = between.len();
        let count = usize::from(count).min(num_between);

        // Number of to-be-removed rows.
        let num_removed = count.min(num_between);

        if let Some(scrollback) =
            self.scrollback.as_mut().filter(|_| scrollback_enabled)
        {
            scrollback.unbounded_len =
                scrollback.unbounded_len.saturating_add(num_removed);

            // Number of rows that will be pushed to the scrollback.
            let num_pushed = count.min(scrollback.capacity);

            // Scrollback length is capped at `scrollback.capacity`. These rows
            // will be lost, so just remove them now to avoid allocating.
            let scrollback_overflow = (scrollback.rows.len() + num_pushed)
                .saturating_sub(scrollback.capacity);

            // Number of rows that will simply be reset rather than pushed to
            // the scrollback.
            let num_reset = num_removed - num_pushed;
            let cols = self.size.cols();

            if num_reset == 0 {
                // Common case: evict one old row per pushed row and reuse its
                // allocation. The evicted rows are the same ones, reported to
                // `on_row` in the same order, as with draining them up front.
                let mut to_evict = scrollback_overflow;
                for row in &mut between[..num_removed] {
                    let recycle = if to_evict > 0 {
                        to_evict -= 1;
                        scrollback.rows.pop_front().inspect(|old| on_row(old))
                    } else {
                        None
                    };
                    scrollback.rows.push_back(row.take_trimmed(cols, recycle));
                }
            } else {
                for row in scrollback.rows.drain(0..scrollback_overflow) {
                    on_row(&row);
                }

                for row in &mut between[..num_reset] {
                    on_row(row);
                    row.reset();
                }

                scrollback.rows.extend(
                    between[num_reset..num_removed]
                        .iter_mut()
                        .map(|row| row.take_trimmed(cols, None)),
                );
            }

            if scrollback.offset > 0 {
                scrollback.offset = scrollback
                    .offset
                    .saturating_add(count)
                    .min(scrollback.rows.len());
            }
            Self::grow_visible_scrollback(scrollback, self.size);
        } else {
            for row in &mut between[..num_removed] {
                if scrollback_enabled {
                    on_row(row);
                }
                row.reset();
            }
        }

        // Finally, rotate the rows so the "removed" ones (which have now been
        // reset to empty) are at the bottom.
        between.rotate_left(num_removed);
    }

    /// [`Self::scroll_up`] when the scroll region is the whole screen: rows
    /// move from the front of the screen ring buffer to the back of the
    /// scrollback, and the rows evicted from the scrollback are cleared and
    /// reused as the new rows at the bottom of the screen. Nothing is copied
    /// or allocated once the scrollback is full.
    ///
    /// Behaves exactly like the general path, except that rows are stored in
    /// the scrollback at full width instead of trimmed (which nothing can
    /// observe: trailing blank cells are never written out, and rows taken
    /// back out of the scrollback are trimmed where it matters).
    fn scroll_up_screen<F>(&mut self, count: u16, mut on_row: F)
    where
        F: FnMut(&crate::row::Row),
    {
        let num_removed = usize::from(count).min(self.rows.len());
        let cols = self.size.cols();
        let Some(scrollback) = self.scrollback.as_mut() else {
            for _ in 0..num_removed {
                let mut row = self.rows.pop_front().unwrap();
                on_row(&row);
                row.reset();
                self.rows.push_back(row);
            }
            return;
        };

        scrollback.unbounded_len =
            scrollback.unbounded_len.saturating_add(num_removed);
        // Number of rows that will be pushed to the scrollback.
        let num_pushed = num_removed.min(scrollback.capacity);
        // Number of rows that fall off the front of the scrollback.
        let scrollback_overflow = (scrollback.rows.len() + num_pushed)
            .saturating_sub(scrollback.capacity);
        // Number of rows that will simply be reset rather than pushed to the
        // scrollback.
        let num_reset = num_removed - num_pushed;

        if num_reset == 0 {
            // The evicted rows are the same ones, reported to `on_row` in the
            // same order, as with draining them up front.
            let mut to_evict = scrollback_overflow;
            for _ in 0..num_removed {
                let row = self.rows.pop_front().unwrap();
                let new_row = if to_evict > 0 {
                    to_evict -= 1;
                    let mut old = scrollback.rows.pop_front().unwrap();
                    on_row(&old);
                    old.recycle(cols);
                    old
                } else {
                    crate::row::Row::new(cols)
                };
                scrollback.rows.push_back(row.into_scrollback());
                self.rows.push_back(new_row);
            }
        } else {
            for row in scrollback.rows.drain(0..scrollback_overflow) {
                on_row(&row);
            }
            for _ in 0..num_reset {
                let mut row = self.rows.pop_front().unwrap();
                on_row(&row);
                row.reset();
                self.rows.push_back(row);
            }
            for _ in num_reset..num_removed {
                let row = self.rows.pop_front().unwrap();
                scrollback.rows.push_back(row.into_scrollback());
                self.rows.push_back(crate::row::Row::new(cols));
            }
        }

        if scrollback.offset > 0 {
            scrollback.offset = scrollback
                .offset
                .saturating_add(num_removed)
                .min(scrollback.rows.len());
        }
        Self::grow_visible_scrollback(scrollback, self.size);
    }

    pub fn scroll_down(&mut self, count: u16) {
        if count == 0 {
            return;
        }
        let between = &mut self.rows.make_contiguous()
            [usize::from(self.scroll_top)..=usize::from(self.scroll_bottom)];
        let num_between = between.len();
        let num_removed = usize::from(count).min(num_between);
        between.rotate_right(num_removed);
        for row in &mut between[..num_removed] {
            row.reset();
        }
        // self.scroll_bottom is maintained to always be a valid row
        self.rows[usize::from(self.scroll_bottom)].wrap(false);
    }

    pub fn set_scroll_region(&mut self, top: u16, bottom: u16) {
        let bottom = bottom.min(self.size().rows() - 1);
        if top < bottom {
            self.scroll_top = top;
            self.scroll_bottom = bottom;
        } else {
            self.scroll_top = 0;
            self.scroll_bottom = self.size().rows() - 1;
        }
        self.pos.row = self.scroll_top;
        self.pos.col = 0;
    }

    fn in_scroll_region(&self) -> bool {
        self.pos.row >= self.scroll_top && self.pos.row <= self.scroll_bottom
    }

    pub fn set_origin_mode(&mut self, mode: bool) {
        self.origin_mode = mode;
        self.set_pos(Pos { row: 0, col: 0 });
    }

    pub fn row_inc_clamp(&mut self, count: u16) {
        let in_scroll_region = self.in_scroll_region();
        self.pos.row = self.pos.row.saturating_add(count);
        self.row_clamp_bottom(in_scroll_region);
    }

    pub fn row_inc_scroll<F>(&mut self, count: u16, on_row: F) -> u16
    where
        F: FnMut(&crate::row::Row),
    {
        let in_scroll_region = self.in_scroll_region();
        self.pos.row = self.pos.row.saturating_add(count);
        let lines = self.row_clamp_bottom(in_scroll_region);
        if in_scroll_region {
            self.scroll_up(lines, on_row);
            lines
        } else {
            0
        }
    }

    pub fn row_dec_clamp(&mut self, count: u16) {
        let in_scroll_region = self.in_scroll_region();
        self.pos.row = self.pos.row.saturating_sub(count);
        self.row_clamp_top(in_scroll_region);
    }

    pub fn row_dec_scroll(&mut self, count: u16) {
        let in_scroll_region = self.in_scroll_region();
        // need to account for clamping by both row_clamp_top and by
        // saturating_sub
        let extra_lines = count.saturating_sub(self.pos.row);
        self.pos.row = self.pos.row.saturating_sub(count);
        let lines = self.row_clamp_top(in_scroll_region);
        self.scroll_down(lines + extra_lines);
    }

    pub fn row_set(&mut self, i: u16) {
        self.pos.row = i;
        self.row_clamp();
    }

    pub fn col_inc(&mut self, count: u16) {
        self.pos.col = self.pos.col.saturating_add(count);
    }

    pub fn col_inc_clamp(&mut self, count: u16) {
        self.pos.col = self.pos.col.saturating_add(count);
        self.col_clamp();
    }

    pub fn col_dec(&mut self, count: u16) {
        self.pos.col = self.pos.col.saturating_sub(count);
    }

    pub fn col_tab(&mut self) {
        self.pos.col -= self.pos.col % 8;
        self.pos.col = self.pos.col.saturating_add(8);
        self.col_clamp();
    }

    pub fn col_set(&mut self, i: u16) {
        self.pos.col = i;
        self.col_clamp();
    }

    pub fn col_wrap<F>(&mut self, width: u16, wrap: bool, on_row: F)
    where
        F: FnMut(&crate::row::Row),
    {
        if self.pos.col <= self.size.cols() - width {
            // we haven't reached the end of the row yet
            return;
        }

        let mut prev_pos = self.pos;
        self.pos.col = 0;
        let scrolled = self.row_inc_scroll(1, on_row);
        if prev_pos.row == 0 && scrolled > 0 {
            // we're trying to scroll but we're already at the top of the
            // grid - this can happen when the grid height is set to 1. in
            // this case, we want to do the scrolling (via row_inc_scroll)
            // but don't want to set the wrap state (since it never makes
            // sense on a 1-height grid).
            return;
        }

        prev_pos.row -= scrolled;
        let new_pos = self.pos;
        self.drawing_row_mut(prev_pos.row)
            // we assume self.pos.row is always valid, and so prev_pos.row
            // must be valid because it is always less than or equal to
            // self.pos.row
            .unwrap()
            .wrap(wrap && prev_pos.row + 1 == new_pos.row);
    }

    fn row_clamp_top(&mut self, limit_to_scroll_region: bool) -> u16 {
        if limit_to_scroll_region && self.pos.row < self.scroll_top {
            let rows = self.scroll_top - self.pos.row;
            self.pos.row = self.scroll_top;
            rows
        } else {
            0
        }
    }

    fn row_clamp_bottom(&mut self, limit_to_scroll_region: bool) -> u16 {
        let bottom = if limit_to_scroll_region {
            self.scroll_bottom
        } else {
            self.size.rows() - 1
        };
        if self.pos.row > bottom {
            let rows = self.pos.row - bottom;
            self.pos.row = bottom;
            rows
        } else {
            0
        }
    }

    fn row_clamp(&mut self) {
        if self.pos.row > self.size.rows() - 1 {
            self.pos.row = self.size.rows() - 1;
        }
    }

    fn col_clamp(&mut self) {
        if self.pos.col > self.size.cols() - 1 {
            self.pos.col = self.size.cols() - 1;
        }
    }
}

/// Lays logical lines out into rows of a new width, for [`Grid::reflow`].
///
/// Old rows are fed in one at a time and copied straight into new rows, so
/// a long line is never gathered into one buffer.
struct Reflow {
    cols: usize,
    rows: Vec<crate::row::Row>,
    /// The new row being filled.
    row: Vec<crate::Cell>,
    /// Where the cursor and saved cursor landed: (row, col) in `rows`.
    marks: [Option<(usize, usize)>; 2],
}

impl Reflow {
    fn new(cols: u16) -> Self {
        Self {
            cols: usize::from(cols),
            rows: Vec::new(),
            row: Vec::new(),
            marks: [None, None],
        }
    }

    /// Ends the new row being filled.
    fn push_row(&mut self, wrapped: bool) {
        let mut cells = core::mem::take(&mut self.row);
        // A wrapped row has to end in text: that's what makes a terminal
        // wrap, so it's the only kind of wrapped row that can be reproduced
        // (`contents_formatted`) or produced by writing text. Wrapping at a
        // gap in the line turns its last blank into a space, which looks the
        // same and copies the same.
        if wrapped {
            if let Some(last) = cells.last_mut() {
                if !last.has_contents() && !last.is_wide_continuation() {
                    let attrs = *last.attrs();
                    last.set(' ', attrs);
                }
            }
        }
        // Not padded to the full width: rows that end up in the scrollback
        // are stored trimmed, so only the screen rows get padded, at the end.
        self.rows.push(crate::row::Row::from_cells(cells, wrapped));
    }

    /// Records a cursor at `col` in the new row being filled.
    fn mark(&mut self, which: usize, col: usize) {
        self.marks[which] = Some((self.rows.len(), col));
    }

    /// Appends the cells of one old row to the current line; `last` ends
    /// the line. `marks` are the cursors' columns in this old row, which may
    /// lie past its (trimmed) end.
    fn push(
        &mut self,
        mut cells: Vec<crate::Cell>,
        marks: [Option<usize>; 2],
        last: bool,
    ) {
        let len = cells.len();
        if self.cols < 2 {
            self.push_one_column(&cells, marks);
        } else {
            // Blank broken halves of wide characters, keeping their colors,
            // so every wide cell left is followed by its continuation.
            let mut i = 0;
            while i < len {
                let cell = &cells[i];
                if cell.is_wide()
                    && cells
                        .get(i + 1)
                        .is_some_and(crate::Cell::is_wide_continuation)
                {
                    i += 2;
                    continue;
                }
                if cell.is_wide() || cell.is_wide_continuation() {
                    let attrs = *cell.attrs();
                    cells[i].clear(attrs);
                }
                i += 1;
            }

            if last && self.row.is_empty() && len <= self.cols {
                // The usual case, a line ending in a row that fits: use the
                // old row's buffer as is.
                for (which, mark) in marks.into_iter().enumerate() {
                    if let Some(col) = mark.filter(|&col| col < len) {
                        self.mark(which, col);
                    }
                }
                self.row = cells;
            } else {
                self.copy(&cells, marks);
            }
        }

        // A cursor past the end of the text keeps its distance from it, up
        // to the last column. Right after a full row, the wrap is pending.
        for (which, mark) in marks.into_iter().enumerate() {
            let Some(col) = mark.filter(|&col| col >= len) else {
                continue;
            };
            let extra = if last { col - len } else { 0 };
            let col = self.row.len() + extra;
            let col = if col == self.cols && extra == 0 {
                col
            } else {
                col.min(self.cols - 1)
            };
            self.mark(which, col);
        }
        if last {
            self.push_row(false);
        }
    }

    /// Copies cells into new rows, wrapping as they fill. A row that would
    /// end on the first half of a wide character ends one column early.
    fn copy(&mut self, cells: &[crate::Cell], marks: [Option<usize>; 2]) {
        let len = cells.len();
        let mut start = 0;
        while start < len {
            if self.row.len() == self.cols {
                self.push_row(true);
            }
            if self.row.capacity() == 0 {
                self.row.reserve_exact(self.cols);
            }
            let space = self.cols - self.row.len();
            let mut end = start + space.min(len - start);
            if end < len && cells[end - 1].is_wide() {
                end -= 1;
                if end == start {
                    // Only one column left, and a wide character next.
                    self.push_row(true);
                    continue;
                }
            }
            for (which, mark) in marks.into_iter().enumerate() {
                if let Some(col) = mark.filter(|col| (start..end).contains(col))
                {
                    self.mark(which, self.row.len() + col - start);
                }
            }
            self.row.extend_from_slice(&cells[start..end]);
            start = end;
        }
    }

    /// [`Self::copy`] for a one-column grid, where wide characters can't
    /// fit at all and are dropped.
    fn push_one_column(
        &mut self,
        cells: &[crate::Cell],
        marks: [Option<usize>; 2],
    ) {
        let len = cells.len();
        let mut i = 0;
        while i < len {
            let cell = &cells[i];
            let paired = cell.is_wide()
                && cells
                    .get(i + 1)
                    .is_some_and(crate::Cell::is_wide_continuation);
            let width = if paired { 2 } else { 1 };
            if !paired && !self.row.is_empty() {
                self.push_row(true);
            }
            for (which, mark) in marks.into_iter().enumerate() {
                if mark.is_some_and(|col| (i..i + width).contains(&col)) {
                    self.mark(which, self.row.len());
                }
            }
            if !paired {
                let mut cell = cell.clone();
                if cell.is_wide() || cell.is_wide_continuation() {
                    // A broken half of a wide character: keep its colors,
                    // drop the glyph.
                    let attrs = *cell.attrs();
                    cell.clear(attrs);
                }
                self.row.push(cell);
            }
            i += width;
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct Size {
    pub rows: core::num::NonZeroU16,
    pub cols: core::num::NonZeroU16,
}

impl Size {
    pub fn rows(self) -> u16 {
        self.rows.get()
    }

    pub fn cols(self) -> u16 {
        self.cols.get()
    }
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct Pos {
    pub row: u16,
    pub col: u16,
}

#[cfg(test)]
mod tests {
    use alloc::string::String;
    use core::num::NonZeroU16;

    fn parser(rows: u16, cols: u16, scrollback: usize) -> crate::Parser {
        crate::Parser::new(
            NonZeroU16::new(rows).unwrap(),
            NonZeroU16::new(cols).unwrap(),
            scrollback,
        )
    }

    fn resize<CB: crate::Callbacks>(
        parser: &mut crate::Parser<CB>,
        rows: u16,
        cols: u16,
    ) {
        parser.set_size(
            NonZeroU16::new(rows).unwrap(),
            NonZeroU16::new(cols).unwrap(),
        );
    }

    /// Every row of the screen, scrollback first, as text.
    fn all_rows(parser: &mut crate::Parser) -> alloc::vec::Vec<String> {
        let (rows, cols) = parser.screen().size();
        let len = parser.screen().scrollback_len();
        let mut out = alloc::vec::Vec::new();
        for offset in (1..=len).rev() {
            parser.screen_mut().set_scrollback(offset);
            out.push(parser.screen().rows(0, cols.get()).next().unwrap());
        }
        parser.screen_mut().set_scrollback(0);
        out.extend(parser.screen().rows(0, cols.get()).take(usize::from(rows.get())));
        out
    }

    #[test]
    fn narrowing_rewraps_a_long_line() {
        let mut p = parser(4, 10, 10);
        p.process(b"abcdefghij0123\r\n$ ");
        resize(&mut p, 4, 5);
        // The cursor keeps its one blank row below it, so the first row of
        // the long line goes to scrollback.
        assert_eq!(
            all_rows(&mut p),
            ["abcde", "fghij", "0123", "$ ", ""].map(String::from)
        );
        assert!(p.screen().row_wrapped(0));
        assert!(!p.screen().row_wrapped(1));
        assert_eq!(p.screen().cursor_position(), (2, 2));
        // Scrolled into view, the first row still continues onto the next.
        p.screen_mut().set_scrollback(1);
        assert!(p.screen().row_wrapped(0));
        assert!(p.screen().row_wrapped(1));
        p.screen_mut().set_scrollback(0);
    }

    #[test]
    fn widening_joins_wrapped_rows() {
        let mut p = parser(4, 5, 10);
        p.process(b"abcdefghij0123\r\n$ ");
        resize(&mut p, 4, 20);
        assert_eq!(
            all_rows(&mut p),
            ["abcdefghij0123", "$ ", "", ""].map(String::from)
        );
        assert!(!p.screen().row_wrapped(0));
        assert_eq!(p.screen().cursor_position(), (1, 2));
        // Typing continues the prompt line.
        p.process(b"ls");
        assert_eq!(p.screen().contents(), "abcdefghij0123\n$ ls");
    }

    #[test]
    fn cursor_at_bottom_stays_at_bottom_and_history_fills_in() {
        let mut p = parser(3, 4, 10);
        p.process(b"aaaaaaaa\r\nbbbbbbbb\r\n$ ");
        // 5 rows of content: aaaa aaaa bbbb bbbb "$ ", screen shows last 3.
        assert_eq!(p.screen().cursor_position(), (2, 2));
        resize(&mut p, 3, 8);
        assert_eq!(p.screen().contents(), "aaaaaaaa\nbbbbbbbb\n$ ");
        assert_eq!(p.screen().cursor_position(), (2, 2));
        assert_eq!(p.screen().scrollback_len(), 0);
    }

    #[test]
    fn prompt_at_top_after_clear_stays_at_top() {
        let mut p = parser(4, 10, 10);
        p.process(b"one\r\ntwo\r\nthree\r\nfour\r\nfive\x1b[H\x1b[2J$ ");
        resize(&mut p, 4, 6);
        assert_eq!(p.screen().cursor_position(), (0, 2));
        assert_eq!(p.screen().contents(), "$ ");
    }

    #[test]
    fn wide_characters_are_not_split() {
        let mut p = parser(3, 4, 10);
        // 中 fills the row exactly, so 文 soft-wraps onto the next one.
        p.process("ab中文".as_bytes());
        assert!(p.screen().row_wrapped(0));
        resize(&mut p, 3, 3);
        assert_eq!(all_rows(&mut p), ["ab", "中", "文", ""].map(String::from));
        // The cursor follows the text: it sits after the last character.
        assert_eq!(p.screen().cursor_position(), (1, 2));
        // And back again; the padding before 中 doesn't become a space.
        resize(&mut p, 3, 6);
        assert_eq!(p.screen().contents(), "ab中文");
        assert_eq!(p.screen().cursor_position(), (0, 6));
    }

    #[test]
    fn pending_wrap_is_kept() {
        let mut p = parser(3, 4, 10);
        p.process(b"abcdefgh");
        assert_eq!(p.screen().cursor_position(), (1, 4));
        resize(&mut p, 3, 8);
        assert_eq!(p.screen().cursor_position(), (0, 8));
        p.process(b"X");
        assert_eq!(p.screen().contents(), "abcdefghX");
        assert!(p.screen().row_wrapped(0));
    }

    #[test]
    fn hard_newlines_are_not_joined() {
        let mut p = parser(3, 4, 10);
        p.process(b"abcd\r\nefgh");
        resize(&mut p, 3, 10);
        assert_eq!(p.screen().contents(), "abcd\nefgh");
    }

    #[test]
    fn overflow_beyond_capacity_is_reported() {
        struct Count(usize);
        impl crate::Callbacks for Count {
            fn on_scroll(
                &mut self,
                _: crate::capture::RowContents<'_>,
                _: bool,
            ) {
                self.0 += 1;
            }
        }
        let mut p = crate::Parser::new_with_callbacks(
            NonZeroU16::new(2).unwrap(),
            NonZeroU16::new(8).unwrap(),
            2,
            Count(0),
        );
        p.process(b"abcdefgh\r\n");
        resize(&mut p, 2, 2);
        // "abcdefgh" becomes 4 rows plus the cursor row: 3 rows above the
        // screen, but only 2 fit in scrollback.
        assert_eq!(p.screen().scrollback_len(), 2);
        assert_eq!(p.callbacks().0, 1);
    }

    #[test]
    fn alternate_screen_does_not_reflow() {
        let mut p = parser(2, 4, 10);
        p.process(b"\x1b[?1049habcdefgh");
        resize(&mut p, 2, 8);
        assert_eq!(p.screen().contents(), "abcd\nefgh");
        p.process(b"\x1b[?1049l");
        assert_eq!(p.screen().contents(), "");
    }

    #[test]
    fn rows_only_resize_is_unchanged() {
        let mut p = parser(4, 4, 10);
        p.process(b"abcdefgh");
        resize(&mut p, 6, 4);
        assert_eq!(p.screen().contents(), "abcdefgh");
        assert!(p.screen().row_wrapped(0));
    }
}
