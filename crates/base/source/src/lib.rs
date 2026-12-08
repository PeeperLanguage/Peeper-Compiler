//! Source files, byte spans of their text, where a span is (`Origin`), and
//! the stack guard of the walks that recurse as deep as that text nests.

use std::sync::Arc;

use ids::DefId;

/// Runs `walk` on a new stack segment when less than the red zone is left.
pub fn grow_stack<R>(walk: impl FnOnce() -> R) -> R {
    const RED_ZONE: usize = 128 * 1024;
    const SEGMENT: usize = 1024 * 1024;
    stacker::maybe_grow(RED_ZONE, SEGMENT, walk)
}

/// The most bytes a source file may hold: a span's offsets are 32 bits.
/// The loader refuses a longer file.
pub const MAX_FILE_BYTES: usize = u32::MAX as usize;

/// The byte range `start..end` of one file's text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Span {
    pub start: u32,
    pub end: u32,
}

impl Span {
    pub fn new(start: usize, end: usize) -> Span {
        // The loader refuses a longer file, so this only checks that; a
        // checked cast here and in `arena::Lists::add` cost 4% of a whole
        // check (measured).
        debug_assert!(
            end <= MAX_FILE_BYTES,
            "a source file is at most `MAX_FILE_BYTES`"
        );
        Span {
            start: start as u32,
            end: end as u32,
        }
    }

    /// An empty span at `at`.
    pub fn at(at: usize) -> Span {
        Span::new(at, at)
    }

    pub fn range(self) -> std::ops::Range<usize> {
        self.start as usize..self.end as usize
    }
}

/// One source file. It records where each line starts, so a byte offset becomes
/// a line and column only when a message needs them.
#[derive(Debug)]
pub struct SourceFile {
    pub path: String, // where the file was read from, shown in messages
    pub text: String,
    lines: Vec<u32>, // byte offset where each line starts
}

impl SourceFile {
    pub fn new(path: impl Into<String>, text: impl Into<String>) -> SourceFile {
        let text = text.into();
        let mut lines = Vec::with_capacity(text.bytes().filter(|&b| b == b'\n').count() + 1);
        lines.push(0);
        lines.extend(text.match_indices('\n').map(|(i, _)| Span::at(i + 1).start));
        SourceFile {
            path: path.into(),
            text,
            lines,
        }
    }

    /// The text of `span`.
    pub fn slice(&self, span: Span) -> &str {
        &self.text[span.range()]
    }

    /// The 1-based line that holds `offset`.
    pub fn line(&self, offset: usize) -> usize {
        self.lines
            .partition_point(|&start| start as usize <= offset)
    }

    /// The 1-based line and column of `offset`; columns count characters. Before
    /// an offset inside a character (a lexer span may end there), each byte of
    /// the cut character counts as one.
    pub fn position(&self, offset: usize) -> (usize, usize) {
        let line = self.line(offset);
        let start = self.lines[line - 1] as usize;
        let before = &self.text.as_bytes()[start..offset];
        // Most lines are ASCII, one byte per character.
        let columns: usize = if before.is_ascii() {
            before.len()
        } else {
            before
                .utf8_chunks()
                .map(|chunk| chunk.valid().chars().count() + chunk.invalid().len())
                .sum()
        };
        (line, columns + 1)
    }

    /// The 1-based line and column of `offset`; columns count UTF-16 units, as
    /// editors and JavaScript strings do. An offset inside a character (a lexer
    /// span may end there) is counted up to that character's start.
    pub fn utf16_position(&self, offset: usize) -> (usize, usize) {
        let line = self.line(offset);
        let start = self.lines[line - 1] as usize;
        let end = self.text.floor_char_boundary(offset);
        (line, self.text[start..end].encode_utf16().count() + 1)
    }

    /// The offset of the 1-based `line` and UTF-16 `column`, the inverse of
    /// `utf16_position`. A column past its line's end is at the end.
    pub fn utf16_offset(&self, line: usize, column: usize) -> usize {
        let line = self.line_span(line);
        let mut units = 1;
        for (index, character) in self.slice(line).char_indices() {
            if units >= column {
                return line.start as usize + index;
            }
            units += character.len_utf16();
        }
        line.end as usize
    }

    /// The span of the 1-based line `n` without its line end, or an empty span
    /// at the end of the text when the file has no such line.
    pub fn line_span(&self, n: usize) -> Span {
        if n < 1 || n > self.lines.len() {
            return Span::at(self.text.len());
        }
        let start = self.lines[n - 1] as usize;
        let mut end = match self.lines.get(n) {
            Some(&next) => next as usize - 1,
            None => self.text.len(),
        };
        if end > start && self.text.as_bytes()[end - 1] == b'\r' {
            end -= 1;
        }
        Span::new(start, end)
    }
}

/// Where a span is: in the text its owner gives.
#[derive(Clone, Debug)]
pub struct Origin {
    pub owner: Owner,
    pub span: Span,
}

/// Whose text a span counts in.
#[derive(Clone, Debug)]
pub enum Owner {
    /// A file, for what is found while it loads, before its module has an
    /// id, and for the checker's own findings.
    File(Arc<SourceFile>),
    /// A declaration, for what is found in a body after checking: the span
    /// is in its module's file.
    Declaration(DefId),
}

/// A file is its path, not its loaded text: one kept from an earlier compile
/// is the same file as this compile's.
impl PartialEq for Owner {
    fn eq(&self, other: &Owner) -> bool {
        match (self, other) {
            (Owner::File(a), Owner::File(b)) => a.path == b.path,
            (Owner::Declaration(a), Owner::Declaration(b)) => a == b,
            _ => false,
        }
    }
}

impl From<&Arc<SourceFile>> for Owner {
    fn from(file: &Arc<SourceFile>) -> Owner {
        Owner::File(file.clone())
    }
}

impl From<DefId> for Owner {
    fn from(definition: DefId) -> Owner {
        Owner::Declaration(definition)
    }
}

/// The program's files by module id, which find the file an origin is in.
pub struct SourceMap {
    files: Vec<Arc<SourceFile>>,
}

impl SourceMap {
    /// The map of `files`, the file of module `i` at place `i`.
    pub fn new(files: Vec<Arc<SourceFile>>) -> SourceMap {
        SourceMap { files }
    }

    /// The files, the file of module `i` at place `i`.
    pub fn files(&self) -> &[Arc<SourceFile>] {
        &self.files
    }

    /// The file `origin` is in, and its span there.
    pub fn locate<'m>(&'m self, origin: &'m Origin) -> (&'m Arc<SourceFile>, Span) {
        match &origin.owner {
            Owner::File(file) => (file, origin.span),
            Owner::Declaration(definition) => self.locate_in_declaration(*definition, origin.span),
        }
    }

    /// The file `span` of the text of `definition` is in, and its span there.
    pub fn locate_in_declaration(&self, definition: DefId, span: Span) -> (&Arc<SourceFile>, Span) {
        (&self.files[definition.module.index()], span)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Line 2 is "çd𝄞x": `ç` is 2 bytes and 1 unit, `𝄞` 4 bytes and 2 units.
    #[test]
    fn utf16_positions() {
        let file = SourceFile::new("t.peep", "a\nçd𝄞x\r\nlast");
        for (offset, line, column) in [
            (0, 1, 1),
            (2, 2, 1),
            (4, 2, 2),
            (5, 2, 3),
            (7, 2, 3), // inside `𝄞`: counted up to its start
            (9, 2, 5),
            (10, 2, 6),
            (12, 3, 1),
            (16, 3, 5),
        ] {
            assert_eq!(
                file.utf16_position(offset),
                (line, column),
                "offset {offset}"
            );
            if offset != 7 {
                let back = file.utf16_offset(line, column);
                assert_eq!(back, offset, "back from {line}:{column}");
            }
        }
        assert_eq!(file.utf16_offset(2, 99), 10, "past the line's end");
    }

    #[test]
    fn position() {
        let f = SourceFile::new("t.peep", "a\tb\nçd\r\nlast");
        for (offset, want) in [
            (0, (1, 1)),
            (2, (1, 3)),
            (4, (2, 1)),
            (6, (2, 2)),
            (9, (3, 1)),
            (13, (3, 5)),
        ] {
            assert_eq!(f.position(offset), want, "offset {offset}");
        }
        assert_eq!(f.position(5), (2, 2)); // inside "ç": its first byte counts
        assert_eq!(f.line_span(2), Span::new(4, 7)); // without "\r\n"
        assert_eq!(f.line_span(3), Span::new(9, 13));
        assert_eq!(f.line_span(4), Span::at(13));
    }

    #[test]
    fn empty_file() {
        let f = SourceFile::new("t.peep", "");
        assert_eq!(f.position(0), (1, 1));
        assert_eq!(f.line_span(1), Span::at(0));
    }
}
