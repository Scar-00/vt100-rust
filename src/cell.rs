use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

// chosen to make the size of the cell struct 32 bytes
const CONTENT_BYTES: usize = 22;

const IS_WIDE: u8 = 0b1000_0000;
const IS_WIDE_CONTINUATION: u8 = 0b0100_0000;
const LEN_BITS: u8 = 0b0001_1111;

/// Represents a single terminal cell.
#[derive(Clone, Debug, Eq)]
pub struct Cell {
    contents: [u8; CONTENT_BYTES],
    len: u8,
    attrs: crate::attrs::Attrs,
}
const _: () = assert!(core::mem::size_of::<Cell>() == 32);

impl PartialEq<Self> for Cell {
    fn eq(&self, other: &Self) -> bool {
        if self.len != other.len {
            return false;
        }
        if self.attrs != other.attrs {
            return false;
        }
        let len = self.len();
        self.contents[..len] == other.contents[..len]
    }
}

impl Cell {
    pub(crate) const DEFAULT: Self = Self::new();

    pub(crate) const fn new() -> Self {
        Self {
            contents: [0; CONTENT_BYTES],
            len: 0,
            attrs: crate::attrs::Attrs::new(),
        }
    }

    /// Equivalent to `*self == Self::DEFAULT`, without the generic
    /// comparison (which calls `memcmp` for the contents slice).
    #[inline]
    pub(crate) fn is_default(&self) -> bool {
        self.len == 0 && self.attrs == crate::attrs::Attrs::new()
    }

    fn len(&self) -> usize {
        usize::from(self.len & LEN_BITS)
    }

    pub(crate) fn set(&mut self, c: char, a: crate::attrs::Attrs) {
        self.len = 0;
        self.append_char(0, c);
        // if we're setting a single character, we can just look at that one
        // character to determine the cell width
        self.set_wide(c.width().unwrap_or(1) > 1);
        self.attrs = a;
    }

    /// Same as `set(char::from(b), a)` for printable ASCII `b`.
    #[inline]
    pub(crate) fn set_ascii(&mut self, b: u8, a: crate::attrs::Attrs) {
        debug_assert!(b.is_ascii() && !b.is_ascii_control());
        // masking keeps `contents` valid UTF-8 (see `contents()`) even if a
        // caller broke the contract; it's a no-op for ASCII
        self.contents[0] = b & 0x7f;
        // this also clears the wide flags, like `set`
        self.len = 1;
        self.attrs = a;
    }

    /// Same as `set(c, a)` for a character whose width is known to be 1.
    #[inline]
    pub(crate) fn set_narrow(&mut self, c: char, a: crate::attrs::Attrs) {
        if c.is_ascii() {
            // a single byte; this also clears the wide flags, like `set`
            #[allow(clippy::cast_possible_truncation)]
            {
                self.contents[0] = c as u8;
            }
            self.len = 1;
        } else {
            self.len = 0;
            let n = c.encode_utf8(&mut self.contents).len();
            #[allow(clippy::cast_possible_truncation)]
            {
                self.len = n as u8;
            }
        }
        self.attrs = a;
    }

    /// Same as `set(c, a)` for a character whose width is known to be 2.
    #[inline]
    pub(crate) fn set_wide_char(&mut self, c: char, a: crate::attrs::Attrs) {
        let n = c.encode_utf8(&mut self.contents).len();
        #[allow(clippy::cast_possible_truncation)]
        {
            self.len = n as u8 | IS_WIDE;
        }
        self.attrs = a;
    }

    /// Turns the cell into the second half of a wide character, like
    /// `clear(Attrs::default())` followed by `set_wide_continuation(true)`.
    #[inline]
    pub(crate) fn set_continuation(&mut self) {
        self.len = IS_WIDE_CONTINUATION;
        self.attrs = crate::attrs::Attrs::new();
    }

    pub(crate) fn append(&mut self, c: char) {
        let len = self.len();
        if len >= CONTENT_BYTES - 4 {
            return;
        }
        if len == 0 {
            self.contents[0] = b' ';
            self.len += 1;
        }

        // we already checked that we have space for another codepoint
        self.append_char(self.len(), c);
    }

    pub(crate) fn set_contents(&mut self, s: &str, a: crate::attrs::Attrs) {
        let mut chars = s.chars();
        let Some(c) = chars.next() else {
            return;
        };
        self.set(c, a);
        for c in chars {
            self.append(c);
        }
    }

    // Writes bytes representing c at start
    // Requires caller to verify start <= CODEPOINTS_IN_CELL * 4
    fn append_char(&mut self, start: usize, c: char) {
        c.encode_utf8(&mut self.contents[start..]);
        self.len += u8::try_from(c.len_utf8()).unwrap();
        // if we're appending characters, we have to account for emoji
        // presentation being requested, which can turn a base character that
        // is otherwise considered to be narrow into a wide character
        if c == '\u{FE0F}' {
            self.set_wide(self.contents().width() > 1);
        }
    }

    pub(crate) fn clear(&mut self, attrs: crate::attrs::Attrs) {
        self.len = 0;
        self.attrs = attrs;
    }

    /// Returns the text contents of the cell.
    ///
    /// Can include multiple unicode characters if combining characters are
    /// used, but will contain at most one character with a non-zero character
    /// width.
    #[must_use]
    pub fn contents(&self) -> &str {
        let bytes = &self.contents[..self.len()];
        debug_assert!(core::str::from_utf8(bytes).is_ok());
        // SAFETY: `contents[..len()]` is always valid UTF-8. The fields are
        // private to this module, and every write path keeps them that way:
        // - `new`, `clear` and `set_continuation` make the cell empty
        //   (`len()` == 0);
        // - `set`, `set_narrow`, `set_wide_char` and `append_char` (used by
        //   `set`, `append` and so `set_contents`) only ever write the full
        //   `char::encode_utf8` encoding of a `char` right after the
        //   existing contents and add its length; `append` checks first that
        //   there is room for a full 4-byte encoding (and its space prefix
        //   for an empty cell is ASCII);
        // - `set_ascii` writes a single byte masked to ASCII;
        // - `set_wide` and `set_wide_continuation` only change flag bits
        //   outside of `LEN_BITS`.
        // Everything outside this module (rows, reflow, scrollback trimming
        // and recycling) only copies, moves, truncates or fills whole cells.
        unsafe { core::str::from_utf8_unchecked(bytes) }
    }

    /// Returns whether the cell contains any text data.
    #[must_use]
    pub fn has_contents(&self) -> bool {
        self.len() > 0
    }

    /// Returns whether the text data in the cell represents a wide character.
    #[must_use]
    pub fn is_wide(&self) -> bool {
        self.len & IS_WIDE != 0
    }

    /// Returns whether the cell contains the second half of a wide character
    /// (in other words, whether the previous cell in the row contains a wide
    /// character)
    #[must_use]
    pub fn is_wide_continuation(&self) -> bool {
        self.len & IS_WIDE_CONTINUATION != 0
    }

    fn set_wide(&mut self, wide: bool) {
        if wide {
            self.len |= IS_WIDE;
        } else {
            self.len &= !IS_WIDE;
        }
    }

    pub(crate) fn set_wide_continuation(&mut self, wide: bool) {
        if wide {
            self.len |= IS_WIDE_CONTINUATION;
        } else {
            self.len &= !IS_WIDE_CONTINUATION;
        }
    }

    pub(crate) fn attrs(&self) -> &crate::attrs::Attrs {
        &self.attrs
    }

    /// Returns the foreground color of the cell.
    #[must_use]
    pub fn fgcolor(&self) -> crate::Color {
        self.attrs.fgcolor
    }

    /// Returns the background color of the cell.
    #[must_use]
    pub fn bgcolor(&self) -> crate::Color {
        self.attrs.bgcolor
    }

    /// Returns whether the cell should be rendered with the bold text
    /// attribute.
    #[must_use]
    pub fn bold(&self) -> bool {
        self.attrs.bold()
    }

    /// Returns whether the cell should be rendered with the dim text
    /// attribute.
    #[must_use]
    pub fn dim(&self) -> bool {
        self.attrs.dim()
    }

    /// Returns whether the cell should be rendered with the italic text
    /// attribute.
    #[must_use]
    pub fn italic(&self) -> bool {
        self.attrs.italic()
    }

    /// Returns whether the cell should be rendered with the underlined text
    /// attribute.
    #[must_use]
    pub fn underline(&self) -> bool {
        self.attrs.underline()
    }

    /// Returns whether the cell should be rendered with the inverse text
    /// attribute.
    #[must_use]
    pub fn inverse(&self) -> bool {
        self.attrs.inverse()
    }
}
