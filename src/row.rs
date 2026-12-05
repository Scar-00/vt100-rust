use crate::term::BufWrite as _;
use alloc::{string::String, vec::Vec};

#[derive(Clone, Debug)]
pub struct Row {
    cells: Vec<crate::Cell>,
    wrapped: bool,
    /// Upper bound on the extent of non-blank cells: every cell at an index
    /// `>= dirty` is blank (`Cell::is_default`). Lets `reset` and trimming
    /// touch only the part of the row that has been written to.
    dirty: usize,
    /// Set on screen rows that were moved into the scrollback at full width
    /// where the scrollback used to store a trimmed copy; cleared when the
    /// row is grown back to full width (as the trimmed copy would have been).
    /// Lets the few places where that difference is observable trim first.
    pending_trim: bool,
}

impl Row {
    pub fn new(cols: u16) -> Self {
        Self {
            cells: vec![crate::Cell::new(); usize::from(cols)],
            wrapped: false,
            dirty: 0,
            pending_trim: false,
        }
    }

    fn cols(&self) -> u16 {
        self.cells
            .len()
            .try_into()
            // we limit the number of cols to a u16 (see Size)
            .unwrap()
    }

    pub fn clear(&mut self, attrs: crate::attrs::Attrs) {
        for cell in &mut self.cells {
            cell.clear(attrs);
        }
        self.dirty = if attrs == crate::attrs::Attrs::new() {
            0
        } else {
            self.cells.len()
        };
        self.wrapped = false;
    }

    pub fn reset(&mut self) {
        // everything from `dirty` on is blank already
        self.debug_check_dirty();
        clear_cells(&mut self.cells[..self.dirty]);
        self.dirty = 0;
        self.wrapped = false;
    }

    fn cells(&self) -> impl Iterator<Item = &crate::Cell> {
        self.cells.iter()
    }

    pub fn as_slice(&self) -> &[crate::Cell] {
        &self.cells
    }

    pub fn get(&self, col: u16) -> Option<&crate::Cell> {
        self.cells.get(usize::from(col))
    }

    pub fn get_mut(&mut self, col: u16) -> Option<&mut crate::Cell> {
        let col = usize::from(col);
        if col < self.cells.len() {
            self.dirty = self.dirty.max(col + 1);
        }
        self.cells.get_mut(col)
    }

    /// Fast path for drawing a narrow character at `col` when no wide
    /// character state is involved. Returns `false` (without changing
    /// anything) if the general path is needed.
    #[inline]
    pub fn put_narrow(
        &mut self,
        col: usize,
        c: char,
        attrs: crate::attrs::Attrs,
    ) -> bool {
        let Some(cell) = self.cells.get(col) else {
            return false;
        };
        if cell.is_wide() || (col > 0 && self.cells[col - 1].is_wide()) {
            return false;
        }
        self.cells[col].set_narrow(c, attrs);
        self.dirty = self.dirty.max(col + 1);
        true
    }

    /// Fast path for drawing a wide (width 2) character at `col`, when the
    /// character fits in the row and no existing wide character state is
    /// involved. Returns `false` (without changing anything) otherwise.
    #[inline]
    pub fn put_wide(
        &mut self,
        col: usize,
        c: char,
        attrs: crate::attrs::Attrs,
    ) -> bool {
        if col + 1 >= self.cells.len() {
            return false;
        }
        if self.cells[col].is_wide()
            || self.cells[col + 1].is_wide()
            || (col > 0 && self.cells[col - 1].is_wide())
        {
            return false;
        }
        self.cells[col].set_wide_char(c, attrs);
        self.cells[col + 1].set_continuation();
        self.dirty = self.dirty.max(col + 2);
        true
    }

    /// Draws the start of `text` starting at `col`, exactly like calling
    /// [`Self::put_narrow`] or [`Self::put_wide`] (depending on the width)
    /// for each character in turn with the cursor moving along, as long as
    /// they fit in the first `cols` columns. Stops at the first character
    /// that isn't narrow or wide, that those would refuse, or that is
    /// U+FFFD (which isn't drawn as text). Returns how many bytes were drawn,
    /// the column after them and the last character drawn.
    #[inline]
    pub fn put_str(
        &mut self,
        col: usize,
        cols: usize,
        text: &str,
        attrs: crate::attrs::Attrs,
    ) -> (usize, usize, Option<char>) {
        let start = col;
        let bytes = text.as_bytes();
        let cells = &mut self.cells[..];
        let limit = cols.min(cells.len());
        let mut col = col;
        let mut i = 0;
        let mut last = None;
        while i < bytes.len() {
            if col >= limit || (col > 0 && cells[col - 1].is_wide()) {
                break;
            }
            let b = bytes[i];
            if b.is_ascii() {
                // tight loop over a run of printable ASCII, as far as it
                // fits in the row: after the first one, the previous cell is
                // always one just written (narrow), so only a wide target
                // cell can stop it
                let mut n = 0;
                for (cell, &b) in cells[col..limit].iter_mut().zip(&bytes[i..]) {
                    if !(0x20..0x7f).contains(&b) || cell.is_wide() {
                        break;
                    }
                    cell.set_ascii(b, attrs);
                    n += 1;
                }
                if n > 0 {
                    last = Some(char::from(bytes[i + n - 1]));
                    col += n;
                    i += n;
                }
                if n == 0 || bytes.get(i).is_some_and(u8::is_ascii) {
                    // a wide cell, a control character or DEL, or the end of
                    // the row
                    break;
                }
                continue;
            }
            // SAFETY-free decoding: `i` is always on a char boundary
            let Some(c) = text[i..].chars().next() else {
                break;
            };
            if c == '\u{fffd}' {
                break;
            }
            let wide = match crate::screen::char_width(c) {
                Some(1) => false,
                Some(2) => true,
                _ => break,
            };
            let end = col + 1 + usize::from(wide);
            if end > limit || cells[col].is_wide() {
                break;
            }
            if wide {
                if cells[col + 1].is_wide() {
                    break;
                }
                cells[col].set_wide_char(c, attrs);
                cells[col + 1].set_continuation();
            } else {
                cells[col].set_narrow(c, attrs);
            }
            last = Some(c);
            col = end;
            i += c.len_utf8();
        }
        if col > start {
            self.dirty = self.dirty.max(col);
        }
        (i, col, last)
    }

    /// Inserts empty cells without changing the size of the row.
    ///
    /// Cells at the end are dropped.
    pub fn insert(&mut self, i: u16, count: u16) {
        let count = usize::from(count).min(self.cells.len() - usize::from(i));
        if count == 0 {
            // Always "truncate", even when `count` is 0. However, because we
            // didn't actually insert any cells, we don't need to follow the
            // whole truncation procedure in `Self::set_truncated`; we can just
            // clear the `wrapped` flag.
            self.wrapped = false;
            return;
        }

        let is_wide_continuation = self.get_mut(i).is_some_and(|cell| {
            let is_wc = cell.is_wide_continuation();
            if is_wc {
                cell.set_wide_continuation(false);
            }
            is_wc
        });

        // cells shift right by `count` (and fall off the end)
        self.dirty = (self.dirty + count).min(self.cells.len());
        let slice = &mut self.cells[usize::from(i)..];
        slice.rotate_right(count);
        clear_cells(&mut slice[..count]);
        if is_wide_continuation {
            self.get_mut(i).unwrap().set_wide_continuation(true);
        }
        self.set_truncated();
    }

    /// Removes cells without changing the size of the row.
    ///
    /// Empty cells are added to the end.
    pub fn remove(&mut self, range: core::ops::Range<u16>) {
        self.wrapped = false;
        if range.start >= range.end {
            return;
        }

        self.clear_wide(range.start);
        let last = range.end - 1;
        if last != range.start {
            self.clear_wide(last);
        }

        let count = usize::from(range.end - range.start);
        let slice = &mut self.cells[usize::from(range.start)..];
        clear_cells(&mut slice[..count]);
        slice.rotate_left(count);
    }

    pub fn erase(&mut self, i: u16, attrs: crate::attrs::Attrs) {
        let wide = self.cells[usize::from(i)].is_wide();
        self.clear_wide(i);
        self.cells[usize::from(i)].clear(attrs);
        self.dirty = self.dirty.max(usize::from(i) + 1);
        // `wide` is captured pre-erase on purpose: a 2-wide char occupies the
        // logical last column at cols() - 2. saturating_sub guards the
        // degenerate case of an orphaned wide cell in a one-column row, where
        // cols() - 2 would underflow.
        if i == self.cols().saturating_sub(if wide { 2 } else { 1 }) {
            self.wrapped = false;
        }
    }

    pub fn truncate(&mut self, len: u16) {
        self.cells.truncate(usize::from(len));
        self.dirty = self.dirty.min(self.cells.len());
        self.set_truncated();
    }

    fn set_truncated(&mut self) {
        self.wrapped = false;
        if let Some(last_cell) = self.cells.last_mut() {
            if last_cell.is_wide() {
                last_cell.clear(*last_cell.attrs());
            }
        }
    }

    fn grow_unchecked(&mut self, len: u16, cell: crate::Cell) {
        debug_assert!(self.cells.len() < usize::from(len));
        if !cell.is_default() {
            self.dirty = usize::from(len);
        }
        self.cells.resize(len.into(), cell);
        self.wrapped = false;
    }

    /// Like [`Self::resize`], but never decreases the size of the row.
    ///
    /// Keeps the `wrapped` flag: this pads a trimmed scrollback row back out
    /// to the grid width, and the text still continues on the next row.
    pub fn grow(&mut self, len: u16, cell: crate::Cell) {
        self.pending_trim = false;
        if self.cells.len() < usize::from(len) {
            let wrapped = self.wrapped;
            self.grow_unchecked(len, cell);
            self.wrapped = wrapped;
        }
    }

    pub fn resize(&mut self, len: u16, cell: crate::Cell) {
        match usize::from(len).cmp(&self.cells.len()) {
            core::cmp::Ordering::Equal => {}
            core::cmp::Ordering::Less => {
                self.truncate(len);
            }
            core::cmp::Ordering::Greater => {
                self.grow_unchecked(len, cell);
            }
        }
    }

    /// Trims trailing blank cells from the row.
    pub fn trim(&mut self) {
        let used = self.used_len();
        self.cells.truncate(used);
        self.dirty = used;
        self.pending_trim = false;
        self.cells.shrink_to_fit();
    }

    #[inline]
    fn debug_check_dirty(&self) {
        debug_assert!(self.dirty <= self.cells.len());
        debug_assert!(
            self.cells[self.dirty..].iter().all(crate::Cell::is_default)
        );
    }

    /// Length of the row without its trailing blank cells.
    fn used_len(&self) -> usize {
        self.debug_check_dirty();
        let dirty = &self.cells[..self.dirty];
        dirty.len() - dirty.iter().rev().take_while(|c| c.is_default()).count()
    }

    /// Marks a screen row that is moved into the scrollback as is, where it
    /// used to be trimmed (see `pending_trim`).
    pub fn into_scrollback(mut self) -> Self {
        self.pending_trim = true;
        self
    }

    /// Trims the row if it would have been stored trimmed in the scrollback
    /// (see `pending_trim`).
    pub fn trim_if_pending(&mut self) {
        if self.pending_trim {
            self.trim();
        }
    }

    /// Turns a row evicted from the scrollback into a blank screen row of
    /// width `cols`, like `Row::new(cols)` but reusing the allocation.
    pub fn recycle(&mut self, cols: u16) {
        self.reset();
        self.pending_trim = false;
        let cols = usize::from(cols);
        if self.cells.len() != cols {
            // all cells are blank after the reset
            self.cells.resize(cols, crate::Cell::new());
        }
    }

    /// Equivalent to `trim()`-ing the row, moving it into the scrollback and
    /// replacing it with `Row::new(cols)`, but without allocating a full-width
    /// row: only the used prefix is copied out, and only that prefix needs to
    /// be reset (the rest is already blank). If `recycle` is given (a row
    /// that was just evicted from the scrollback), its allocation is reused
    /// for the copy when it is large enough and not wastefully large.
    pub fn take_trimmed(&mut self, cols: u16, recycle: Option<Self>) -> Self {
        let used = self.used_len();
        // Capacities are rounded up so that a recycled row can usually hold
        // the next line even if that one is slightly longer.
        const ROUND: usize = 16;
        let mut cells = match recycle {
            Some(row)
                if row.cells.capacity() >= used
                    && row.cells.capacity() <= used * 2 + ROUND =>
            {
                let mut cells = row.cells;
                cells.clear();
                cells
            }
            _ => Vec::with_capacity(used.next_multiple_of(ROUND)),
        };
        cells.extend_from_slice(&self.cells[..used]);
        let trimmed = Self {
            cells,
            wrapped: self.wrapped,
            dirty: used,
            pending_trim: false,
        };
        if self.cells.len() == usize::from(cols) {
            clear_cells(&mut self.cells[..used]);
            self.dirty = 0;
            self.wrapped = false;
        } else {
            *self = Self::new(cols);
        }
        trimmed
    }

    /// Builds a row from cells laid out by reflow. `cells` may be shorter
    /// than the grid, like a trimmed scrollback row; screen rows have to be
    /// grown to the full width.
    pub fn from_cells(cells: Vec<crate::Cell>, wrapped: bool) -> Self {
        let dirty = cells.len();
        Self {
            cells,
            wrapped,
            dirty,
            pending_trim: false,
        }
    }

    /// Takes the cells out of the row, for reflow.
    pub fn into_cells(self) -> Vec<crate::Cell> {
        self.cells
    }

    /// Returns whether the row has nothing to show and does not continue onto
    /// the next row.
    pub fn is_blank(&self) -> bool {
        !self.wrapped
            && self.cells.iter().all(crate::cell::Cell::is_default)
    }

    pub fn wrap(&mut self, wrap: bool) {
        self.wrapped = wrap;
    }

    pub fn wrapped(&self) -> bool {
        self.wrapped
    }

    pub fn clear_wide(&mut self, col: u16) {
        let col_idx = usize::from(col);
        let cell = &self.cells[col_idx];
        let other = if cell.is_wide() {
            let next = col_idx + 1;
            if next >= self.cells.len() {
                // Wide char at the last column with no continuation
                // (e.g. a shrinking resize that split the pair).
                // Clear the cell in place instead of indexing past
                // the end.
                let attrs = *self.cells[col_idx].attrs();
                self.cells[col_idx].clear(attrs);
                return;
            }
            &mut self.cells[next]
        } else if cell.is_wide_continuation() {
            &mut self.cells[usize::from(col - 1)]
        } else {
            return;
        };
        other.clear(*other.attrs());
    }

    pub fn write_contents(
        &self,
        contents: &mut String,
        start: u16,
        width: u16,
        wrapping: bool,
    ) {
        let mut prev_was_wide = false;

        let mut prev_col = start;
        for (col, cell) in self
            .cells()
            .enumerate()
            .skip(usize::from(start))
            .take(usize::from(width))
        {
            if prev_was_wide {
                prev_was_wide = false;
                continue;
            }
            prev_was_wide = cell.is_wide();

            // we limit the number of cols to a u16 (see Size)
            let col: u16 = col.try_into().unwrap();
            if cell.has_contents() {
                for _ in 0..(col - prev_col) {
                    contents.push(' ');
                }
                prev_col += col - prev_col;

                contents.push_str(cell.contents());
                prev_col += if cell.is_wide() { 2 } else { 1 };
            }
        }
        if prev_col == start && wrapping {
            contents.push('\n');
        }
    }

    pub fn write_contents_formatted(
        &self,
        contents: &mut String,
        start: u16,
        width: u16,
        row: u16,
        wrapping: bool,
        prev_pos: Option<crate::grid::Pos>,
        prev_attrs: Option<crate::attrs::Attrs>,
    ) -> (crate::grid::Pos, crate::attrs::Attrs) {
        let mut prev_was_wide = false;

        let mut prev_pos = prev_pos.unwrap_or_else(|| {
            if wrapping {
                crate::grid::Pos {
                    row: row - 1,
                    col: self.cols(),
                }
            } else {
                crate::grid::Pos { row, col: start }
            }
        });
        let mut prev_attrs = prev_attrs.unwrap_or_default();

        let first_cell = &self.cells[usize::from(start)];
        if wrapping && first_cell.is_default() {
            let default_attrs = crate::cell::Cell::DEFAULT.attrs();
            if prev_attrs != *default_attrs {
                default_attrs.write_escape_code_diff(contents, &prev_attrs);
                prev_attrs = *default_attrs;
            }
            contents.push(' ');
            crate::term::Backspace.write_buf(contents);
            crate::term::EraseChar::new(1).write_buf(contents);
            prev_pos = crate::grid::Pos { row, col: 0 };
        }

        let mut erase: Option<(u16, &crate::attrs::Attrs)> = None;
        for (col, cell) in self
            .cells()
            .enumerate()
            .skip(usize::from(start))
            .take(usize::from(width))
        {
            if prev_was_wide {
                prev_was_wide = false;
                continue;
            }
            prev_was_wide = cell.is_wide();

            // we limit the number of cols to a u16 (see Size)
            let col: u16 = col.try_into().unwrap();
            let pos = crate::grid::Pos { row, col };

            if let Some((prev_col, attrs)) = erase {
                if cell.has_contents() || cell.attrs() != attrs {
                    let new_pos = crate::grid::Pos { row, col: prev_col };
                    if wrapping
                        && prev_pos.row + 1 == new_pos.row
                        && prev_pos.col >= self.cols()
                    {
                        if new_pos.col > 0 {
                            contents.push_str(
                                &" ".repeat(usize::from(new_pos.col)),
                            );
                        } else {
                            contents.push(' ');
                            crate::term::Backspace.write_buf(contents);
                        }
                    } else {
                        crate::term::MoveFromTo::new(prev_pos, new_pos)
                            .write_buf(contents);
                    }
                    prev_pos = new_pos;
                    if &prev_attrs != attrs {
                        attrs.write_escape_code_diff(contents, &prev_attrs);
                        prev_attrs = *attrs;
                    }
                    crate::term::EraseChar::new(pos.col - prev_col)
                        .write_buf(contents);
                    erase = None;
                }
            }

            if !cell.is_default() {
                let attrs = cell.attrs();
                if cell.has_contents() {
                    if pos != prev_pos {
                        if !wrapping
                            || prev_pos.row + 1 != pos.row
                            || prev_pos.col
                                < self.cols() - u16::from(cell.is_wide())
                            || pos.col != 0
                        {
                            crate::term::MoveFromTo::new(prev_pos, pos)
                                .write_buf(contents);
                        }
                        prev_pos = pos;
                    }

                    if &prev_attrs != attrs {
                        attrs.write_escape_code_diff(contents, &prev_attrs);
                        prev_attrs = *attrs;
                    }

                    prev_pos.col += if cell.is_wide() { 2 } else { 1 };
                    let cell_contents = cell.contents();
                    contents.push_str(cell_contents);
                } else if erase.is_none() {
                    erase = Some((pos.col, attrs));
                }
            }
        }
        if let Some((prev_col, attrs)) = erase {
            let new_pos = crate::grid::Pos { row, col: prev_col };
            if wrapping
                && prev_pos.row + 1 == new_pos.row
                && prev_pos.col >= self.cols()
            {
                if new_pos.col > 0 {
                    contents.push_str(&" ".repeat(usize::from(new_pos.col)));
                } else {
                    contents.push(' ');
                    crate::term::Backspace.write_buf(contents);
                }
            } else {
                crate::term::MoveFromTo::new(prev_pos, new_pos)
                    .write_buf(contents);
            }
            prev_pos = new_pos;
            if &prev_attrs != attrs {
                attrs.write_escape_code_diff(contents, &prev_attrs);
                prev_attrs = *attrs;
            }
            crate::term::ClearRowForward.write_buf(contents);
        }

        (prev_pos, prev_attrs)
    }

    pub fn write_contents_formatted_basic(
        &self,
        writer: &mut impl alloc::fmt::Write,
        current_attrs: &mut crate::attrs::Attrs,
    ) -> alloc::fmt::Result {
        let mut prev_was_wide = false;
        let mut num_empty = 0;

        for cell in self.cells() {
            if core::mem::take(&mut prev_was_wide) {
                continue;
            }
            prev_was_wide = cell.is_wide();

            if cell.is_default() {
                num_empty += 1;
                continue;
            }

            for _ in 0..core::mem::take(&mut num_empty) {
                writer.write_char(' ')?;
            }

            let new_attrs = *cell.attrs();
            new_attrs.write_escape_code_diff_fmt(writer, current_attrs)?;
            *current_attrs = new_attrs;
            if cell.has_contents() {
                writer.write_str(cell.contents())?;
            } else {
                writer.write_char(' ')?;
            }
        }
        Ok(())
    }

    // while it's true that most of the logic in this is identical to
    // write_contents_formatted, i can't figure out how to break out the
    // common parts without making things noticeably slower.
    pub fn write_contents_diff(
        &self,
        contents: &mut String,
        prev: &Self,
        start: u16,
        width: u16,
        row: u16,
        wrapping: bool,
        prev_wrapping: bool,
        mut prev_pos: crate::grid::Pos,
        mut prev_attrs: crate::attrs::Attrs,
    ) -> (crate::grid::Pos, crate::attrs::Attrs) {
        let mut prev_was_wide = false;

        let first_cell = &self.cells[usize::from(start)];
        let prev_first_cell = &prev.cells[usize::from(start)];
        if wrapping
            && !prev_wrapping
            && first_cell == prev_first_cell
            && prev_pos.row + 1 == row
            && prev_pos.col
                >= self.cols() - u16::from(prev_first_cell.is_wide())
        {
            let first_cell_attrs = first_cell.attrs();
            if &prev_attrs != first_cell_attrs {
                first_cell_attrs
                    .write_escape_code_diff(contents, &prev_attrs);
                prev_attrs = *first_cell_attrs;
            }
            let mut cell_contents = prev_first_cell.contents();
            let need_erase = if cell_contents.is_empty() {
                cell_contents = " ";
                true
            } else {
                false
            };
            contents.push_str(cell_contents);
            crate::term::Backspace.write_buf(contents);
            if prev_first_cell.is_wide() {
                crate::term::Backspace.write_buf(contents);
            }
            if need_erase {
                crate::term::EraseChar::new(1).write_buf(contents);
            }
            prev_pos = crate::grid::Pos { row, col: 0 };
        }

        let mut erase: Option<(u16, &crate::attrs::Attrs)> = None;
        for (col, (cell, prev_cell)) in self
            .cells()
            .zip(prev.cells())
            .enumerate()
            .skip(usize::from(start))
            .take(usize::from(width))
        {
            if prev_was_wide {
                prev_was_wide = false;
                continue;
            }
            prev_was_wide = cell.is_wide();

            // we limit the number of cols to a u16 (see Size)
            let col: u16 = col.try_into().unwrap();
            let pos = crate::grid::Pos { row, col };

            if let Some((prev_col, attrs)) = erase {
                if cell.has_contents() || cell.attrs() != attrs {
                    let new_pos = crate::grid::Pos { row, col: prev_col };
                    if wrapping
                        && prev_pos.row + 1 == new_pos.row
                        && prev_pos.col >= self.cols()
                    {
                        if new_pos.col > 0 {
                            contents.push_str(
                                &" ".repeat(usize::from(new_pos.col)),
                            );
                        } else {
                            contents.push(' ');
                            crate::term::Backspace.write_buf(contents);
                        }
                    } else {
                        crate::term::MoveFromTo::new(prev_pos, new_pos)
                            .write_buf(contents);
                    }
                    prev_pos = new_pos;
                    if &prev_attrs != attrs {
                        attrs.write_escape_code_diff(contents, &prev_attrs);
                        prev_attrs = *attrs;
                    }
                    crate::term::EraseChar::new(pos.col - prev_col)
                        .write_buf(contents);
                    erase = None;
                }
            }

            if cell != prev_cell {
                let attrs = cell.attrs();
                if cell.has_contents() {
                    if pos != prev_pos {
                        if !wrapping
                            || prev_pos.row + 1 != pos.row
                            || prev_pos.col
                                < self.cols() - u16::from(cell.is_wide())
                            || pos.col != 0
                        {
                            crate::term::MoveFromTo::new(prev_pos, pos)
                                .write_buf(contents);
                        }
                        prev_pos = pos;
                    }

                    if &prev_attrs != attrs {
                        attrs.write_escape_code_diff(contents, &prev_attrs);
                        prev_attrs = *attrs;
                    }

                    prev_pos.col += if cell.is_wide() { 2 } else { 1 };
                    contents.push_str(cell.contents());
                } else if erase.is_none() {
                    erase = Some((pos.col, attrs));
                }
            }
        }
        if let Some((prev_col, attrs)) = erase {
            let new_pos = crate::grid::Pos { row, col: prev_col };
            if wrapping
                && prev_pos.row + 1 == new_pos.row
                && prev_pos.col >= self.cols()
            {
                if new_pos.col > 0 {
                    contents.push_str(&" ".repeat(usize::from(new_pos.col)));
                } else {
                    contents.push(' ');
                    crate::term::Backspace.write_buf(contents);
                }
            } else {
                crate::term::MoveFromTo::new(prev_pos, new_pos)
                    .write_buf(contents);
            }
            prev_pos = new_pos;
            if &prev_attrs != attrs {
                attrs.write_escape_code_diff(contents, &prev_attrs);
                prev_attrs = *attrs;
            }
            crate::term::ClearRowForward.write_buf(contents);
        }

        // if this row is going from wrapped to not wrapped, we need to erase
        // and redraw the last character to break wrapping. if this row is
        // wrapped, we need to redraw the last character without erasing it to
        // position the cursor after the end of the line correctly so that
        // drawing the next line can just start writing and be wrapped.
        if (!self.wrapped && prev.wrapped) || (!prev.wrapped && self.wrapped)
        {
            let end_pos = if self.cells[usize::from(self.cols() - 1)]
                .is_wide_continuation()
            {
                crate::grid::Pos {
                    row,
                    col: self.cols() - 2,
                }
            } else {
                crate::grid::Pos {
                    row,
                    col: self.cols() - 1,
                }
            };
            crate::term::MoveFromTo::new(prev_pos, end_pos)
                .write_buf(contents);
            prev_pos = end_pos;
            if !self.wrapped {
                crate::term::EraseChar::new(1).write_buf(contents);
            }
            let end_cell = &self.cells[usize::from(end_pos.col)];
            if end_cell.has_contents() {
                let attrs = end_cell.attrs();
                if &prev_attrs != attrs {
                    attrs.write_escape_code_diff(contents, &prev_attrs);
                    prev_attrs = *attrs;
                }
                contents.push_str(end_cell.contents());
                prev_pos.col += if end_cell.is_wide() { 2 } else { 1 };
            }
        }

        (prev_pos, prev_attrs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // An orphaned wide cell (wide flag set, no continuation) in a
    // one-column row must not make Row::erase underflow when it derives the
    // logical last column as cols() - 2. Covers the Copilot review note on
    // the clear_wide OOB fix: clear_wide itself was hardened, but its caller
    // erase computed cols() - 2 == 1 - 2 from the captured `wide` value.
    #[test]
    fn erase_wide_cell_in_one_column_row_does_not_underflow() {
        let attrs = crate::attrs::Attrs::default();
        let mut row = Row::new(1);
        // A 2-wide char in the only column: a wide cell with no room for a
        // continuation cell.
        row.get_mut(0).unwrap().set('中', attrs);
        assert!(row.get(0).unwrap().is_wide());

        row.erase(0, attrs);

        let cell = row.get(0).unwrap();
        assert!(!cell.is_wide(), "erased cell must no longer be wide");
        assert!(!cell.has_contents(), "erased cell must be empty");
    }
}

/// Resets cells to blank. Assigning a constant (rather than `fill`, which
/// clones cell by cell since `Cell` isn't `Copy`) compiles to plain wide
/// stores.
#[inline]
fn clear_cells(cells: &mut [crate::Cell]) {
    for cell in cells {
        *cell = crate::Cell::DEFAULT;
    }
}
