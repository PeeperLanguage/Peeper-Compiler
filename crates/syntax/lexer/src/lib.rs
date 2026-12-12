//! Turns source text into tokens.

use std::sync::Arc;

use diagnostics::Code;
use diagnostics::Diagnostic;
use diagnostics::printer::Highlight;
use literal::escape;
use literal::next_char_width;
use literal::numeric;
use literal::quote;
use source::SourceFile;
use source::Span;
use token::KEYWORDS;
use token::NAMES;
use token::OPERATORS;
use token::Token;
use token::TokenKind;
use unicode_general_category::GeneralCategory;
use unicode_general_category::get_general_category;

/// Each token of `file` with how a diagnostic's source line highlights
/// it (`printer::HighlightsOf`). Comments make no token, so the printer
/// takes the text between tokens for one.
pub fn highlights(file: &Arc<SourceFile>) -> Vec<(Span, Option<Highlight>)> {
    let tokens = scan(file).0;
    (tokens.into_iter())
        .filter(|t| t.kind != TokenKind::Eof)
        .map(|t| {
            let highlight = match t.kind {
                TokenKind::String | TokenKind::CString => Some(Highlight::Text),
                TokenKind::Number | TokenKind::Char | TokenKind::ByteChar => {
                    Some(Highlight::Number)
                }
                TokenKind::DocComment => Some(Highlight::Comment),
                kind if KEYWORDS.contains(&kind) || NAMES.contains(&kind) => {
                    Some(Highlight::Keyword)
                }
                _ => None,
            };
            (t.span, highlight)
        })
        .collect()
}

/// Whether `at` in `text` is inside a comment, given that `from..at` lies
/// between two tokens, which only spaces and comments fill: after a `//`
/// and up to its line's end, or after a `/*` and before its `*/` ends. A
/// `///` doc comment is a token, so it is never between two.
pub fn in_comment(text: &str, from: usize, at: usize) -> bool {
    let mut pos = from;
    // The first comment that starts before `at`, then what follows it.
    loop {
        let gap = &text[pos..at];
        let Some(found) = gap.find("//").into_iter().chain(gap.find("/*")).min() else {
            return false;
        };
        let start = pos + found;
        let line_comment = text[start..].starts_with("//");
        match comment_end(text, start) {
            Some(end) if end < at || (end == at && !line_comment) => pos = end,
            _ => return true,
        }
    }
}

/// Where the comment that starts at `start` of `text` ends: a `//` one at
/// its line's end, a `/*` one after its first `*/`; `None` when no `*/`
/// closes it.
fn comment_end(text: &str, start: usize) -> Option<usize> {
    if text[start..].starts_with("//") {
        return Some(line_end(text.as_bytes(), start));
    }
    let closing = text[start + 2..].find("*/")?;
    Some(start + 2 + closing + 2)
}

/// Where the line holding `from` of `bytes` ends: at its `\n` or `\r`.
fn line_end(bytes: &[u8], from: usize) -> usize {
    bytes[from..]
        .iter()
        .position(|&c| c == b'\n' || c == b'\r')
        .map_or(bytes.len(), |end| from + end)
}

/// Returns the tokens of `file`, ending with an end-of-file token, and the
/// lexical errors in it. An illegal character is reported and produces no
/// token. A malformed or unclosed literal is reported and still produces its
/// token, so parsing goes on without a second error.
pub fn scan(file: &Arc<SourceFile>) -> (Vec<Token>, Vec<Diagnostic>) {
    let mut scanner = Scanner {
        file,
        bytes: file.text.as_bytes(),
        pos: 0,
        tokens: Vec::new(),
        diagnostics: Vec::new(),
    };
    while scanner.pos < scanner.bytes.len() {
        scanner.next();
    }
    scanner.emit(TokenKind::Eof, scanner.pos);
    (scanner.tokens, scanner.diagnostics)
}

struct Scanner<'a> {
    file: &'a Arc<SourceFile>,
    /// `file.text` as bytes, held here because the scan reads every byte
    /// through it: reaching it through `file` and the `Arc` measured about
    /// 10M more instructions per compile. `str` slices come from `file.text`.
    bytes: &'a [u8],
    pos: usize,
    tokens: Vec<Token>,
    diagnostics: Vec<Diagnostic>,
}

impl Scanner<'_> {
    fn next(&mut self) {
        let start = self.pos;
        match self.bytes[start] {
            b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' => self.pos += 1,
            b'/' if matches!(self.at(1), b'/' | b'*') => {
                if let Some(end) = comment_end(&self.file.text, start) {
                    self.pos = end;
                    if self.bytes[start..].starts_with(b"///") {
                        self.emit(TokenKind::DocComment, start);
                    }
                } else {
                    self.report(
                        Span::new(start, start + 2),
                        diagnostics::UNTERMINATED_COMMENT,
                        "unterminated block comment",
                        "add `*/` to close it",
                    );
                    self.pos = self.bytes.len();
                }
            }
            b'"' => self.quoted(0, TokenKind::String),
            b'c' if self.at(1) == b'"' => self.quoted(1, TokenKind::CString),
            b'b' if self.at(1) == b'\'' => self.quoted(1, TokenKind::ByteChar),
            b'\'' => self.quoted(0, TokenKind::Char),
            c if c.is_ascii_digit() => self.number(),
            c if c == b'_' || c.is_ascii_alphabetic() => self.word(),
            c if c.is_ascii() => self.operator(),
            _ => {
                if is_letter(self.char_at(start)) {
                    self.word();
                }
            }
        }
        if self.pos == start {
            self.pos += next_char_width(&self.bytes[start..]);
            let message = format!("illegal character {}", quote(&self.bytes[start..self.pos]));
            self.report(
                Span::new(start, self.pos),
                diagnostics::UNEXPECTED_CHARACTER,
                message,
                "remove or replace this character",
            );
        }
    }

    /// The byte `offset` bytes after the current one, or 0 past the end.
    fn at(&self, offset: usize) -> u8 {
        self.bytes.get(self.pos + offset).copied().unwrap_or(0)
    }

    /// The character starting at byte `at`, which starts one.
    fn char_at(&self, at: usize) -> char {
        self.file.text[at..].chars().next().unwrap_or('\0')
    }

    fn emit(&mut self, kind: TokenKind, start: usize) {
        self.tokens.push(Token {
            kind,
            span: Span::new(start, self.pos),
        });
    }

    fn report(&mut self, span: Span, code: Code, message: impl Into<String>, label: &str) {
        self.diagnostics
            .push(Diagnostic::new(code, message).label(self.file, span, label));
    }

    /// Reads a name, a keyword, or a name with a fixed meaning (`self`,
    /// `true`). A name holding letters, digits or marks outside
    /// ASCII is reported once and still read as a name, so parsing goes on.
    fn word(&mut self) {
        let start = self.pos;
        let mut ascii = true;
        while let Some(&c) = self.bytes.get(self.pos) {
            if c.is_ascii() {
                if c != b'_' && !c.is_ascii_alphanumeric() {
                    break;
                }
                self.pos += 1;
                continue;
            }
            let c = self.char_at(self.pos);
            if !is_letter(c) && (self.pos == start || !is_digit(c) && !is_mark(c)) {
                break;
            }
            ascii = false;
            self.pos += c.len_utf8();
        }
        let text = &self.file.text[start..self.pos];
        if ascii {
            self.emit(word_kind(text).unwrap_or(TokenKind::Ident), start);
            return;
        }
        let message = format!("name `{text}` uses characters that are not allowed in names");
        self.report(
            Span::new(start, self.pos),
            diagnostics::UNEXPECTED_CHARACTER,
            message,
            "use only `A-Z`, `a-z`, `0-9` and `_`",
        );
        self.emit(TokenKind::Ident, start);
    }

    /// Reads a number literal: 0x, 0o and 0b numbers take letters and digits as
    /// digits (checked here against the base); a decimal number may have a
    /// fraction (`1.5`, or `1.` alone), an exponent and a type suffix such as
    /// i32 or f64, and letters or digits after those make it invalid (`1abc`,
    /// `06_x`). A single `_` may sit between digits. The suffix is the
    /// parser's to check.
    fn number(&mut self) {
        let start = self.pos;
        if self.bytes[start] == b'0'
            && let Some((_, base)) = numeric::prefixed_base(self.at(1))
            && self.at(2).is_ascii_alphanumeric()
        {
            self.pos += 2;
            self.digits(u8::is_ascii_alphanumeric);
            self.emit(TokenKind::Number, start);
            let literal = numeric::split(&self.file.text[start..self.pos]);
            if !literal.has_digits_in_base() {
                let prefixed = &self.file.text[start..start + 2 + literal.digits.len()]; // without the suffix
                let message = format!("invalid {base} literal {prefixed}");
                self.report(
                    Span::new(start, self.pos),
                    diagnostics::INVALID_NUMBER,
                    message,
                    "",
                );
            }
            return;
        }
        self.digits(u8::is_ascii_digit);
        // After `.` it names a tuple's part: `t.0.1` reads `0`, then `.1`.
        if self.tokens.last().is_some_and(|t| t.kind == TokenKind::Dot) {
            self.emit(TokenKind::Number, start);
            return;
        }
        // A second `.` makes a range or a spread (`1..2`, `3...`), and a name
        // a selector (`4.f64`); any other `.` starts the fraction.
        let after = self.at(1);
        let name = after == b'_' || after.is_ascii_alphabetic() || !after.is_ascii();
        if self.at(0) == b'.' && after != b'.' && !name {
            self.pos += 1;
            self.digits(u8::is_ascii_digit);
        }
        if numeric::is_exponent_mark(self.at(0)) {
            let sign = usize::from(matches!(self.at(1), b'+' | b'-'));
            if self.at(1 + sign).is_ascii_digit() {
                self.pos += 1 + sign;
                self.digits(u8::is_ascii_digit);
            }
        }
        if numeric::starts_suffix(self.at(0), 10) {
            self.pos += 1;
            while self.at(0).is_ascii_digit() || self.at(0) == b'_' {
                self.pos += 1;
            }
        }
        // One bad number, not a number then a name, as after 0x.
        let end = self.pos;
        while self.at(0).is_ascii_alphanumeric() || self.at(0) == b'_' {
            self.pos += 1;
        }
        self.emit(TokenKind::Number, start);
        if self.pos > end {
            let message = format!(
                "invalid number literal {}",
                &self.file.text[start..self.pos]
            );
            self.report(
                Span::new(start, self.pos),
                diagnostics::INVALID_NUMBER,
                message,
                "",
            );
        }
    }

    /// Reads one or more digits; `_` is taken only when a digit follows it.
    fn digits(&mut self, is_digit: fn(&u8) -> bool) {
        loop {
            if is_digit(&self.at(0)) {
                self.pos += 1;
            } else if self.at(0) == b'_' && is_digit(&self.at(1)) {
                self.pos += 2;
            } else {
                return;
            }
        }
    }

    /// Reads a string, character or byte literal whose quote follows `prefix`
    /// bytes, in one pass: it finds the closing quote, reports each bad escape
    /// at the escape, and checks that a character or byte literal holds exactly
    /// one. A literal may span lines; an escape needs a following character on
    /// the same line. When the closing quote is missing, the literal is
    /// reported and ends with its first line. The literal's token is kept even
    /// when it is invalid, so parsing goes on without a second error.
    fn quoted(&mut self, prefix: usize, kind: TokenKind) {
        let start = self.pos;
        let quote_char = self.bytes[start + prefix];
        let mut value = [0u8; 4]; // the first bytes of the literal's value
        let (mut length, mut bad_escape) = (0, false);
        let mut i = start + prefix + 1;
        loop {
            let unclosed = match self.bytes.get(i) {
                None => true,
                Some(b'\\') => matches!(self.bytes.get(i + 1), None | Some(b'\n')),
                Some(_) => false,
            };
            if unclosed {
                self.report_unterminated(start, quote_char, kind);
                return;
            }
            let c = self.bytes[i];
            if c == quote_char {
                self.pos = i + 1;
                if !bad_escape {
                    self.check_length(start, kind, &value[..length.min(4)], length);
                }
                self.emit(kind, start);
                return;
            }
            let (byte, width) = if c == b'\\' {
                let (byte, width) = escape(self.bytes, i, quote_char);
                match byte {
                    Ok(byte) => (Some(byte), width),
                    Err(message) => {
                        self.report(
                            Span::new(i, i + width),
                            diagnostics::UNEXPECTED_CHARACTER,
                            message,
                            "fix this escape sequence",
                        );
                        bad_escape = true;
                        (None, width)
                    }
                }
            } else {
                (Some(c), 1)
            };
            // C reads text up to its first zero byte, so one inside would cut it.
            if byte == Some(0) && kind == TokenKind::CString {
                self.report(
                    Span::new(i, i + width),
                    diagnostics::UNEXPECTED_CHARACTER,
                    "C text cannot hold a zero byte",
                    "C would stop reading here",
                );
            }
            let byte = byte.unwrap_or(0);
            if length < value.len() {
                value[length] = byte;
            }
            length += 1;
            i += width;
        }
    }

    /// Reports a character literal whose value is not exactly one valid UTF-8
    /// character, or a byte literal whose value is not exactly one byte. `value`
    /// holds the first bytes of the literal's value, which is `length` bytes long.
    fn check_length(&mut self, start: usize, kind: TokenKind, value: &[u8], length: usize) {
        let span = Span::new(start, self.pos);
        let is_one_char = || std::str::from_utf8(value).is_ok_and(|v| v.chars().count() == 1);
        if kind == TokenKind::Char && (length > 4 || !is_one_char()) {
            self.report(
                span,
                diagnostics::UNEXPECTED_CHARACTER,
                "character literal must contain exactly one character",
                "use exactly one valid UTF-8 character between single quotes",
            );
        } else if kind == TokenKind::ByteChar && length != 1 {
            self.report(
                span,
                diagnostics::UNEXPECTED_CHARACTER,
                "byte literal must contain exactly one byte",
                "use exactly one byte after the b'...' prefix",
            );
        }
    }

    /// Reports a literal without its closing quote and emits it up to the end of
    /// its first line.
    fn report_unterminated(&mut self, start: usize, quote_char: u8, kind: TokenKind) {
        self.pos = line_end(self.bytes, self.pos);
        let (what, label) = if quote_char == b'"' {
            ("string", "add a closing `\"`")
        } else {
            ("character", "add a closing `'`")
        };
        self.report(
            Span::new(start, self.pos),
            diagnostics::UNTERMINATED_STRING,
            format!("unterminated {what} literal"),
            label,
        );
        self.emit(kind, start);
    }

    /// Reads an operator, or reads nothing when none starts here.
    fn operator(&mut self) {
        let rest = &self.bytes[self.pos..];
        let (first, count) = OPERATORS_BY_FIRST[rest[0] as usize];
        let group = &OPERATORS[first as usize..(first + count) as usize];
        if let Some(&kind) = group
            .iter()
            .find(|kind| rest.starts_with(kind.text().as_bytes()))
        {
            let start = self.pos;
            self.pos += kind.text().len();
            self.emit(kind, start);
        }
    }
}

/// For each ASCII byte, where the kinds of `kinds` whose text starts with it
/// begin and how many there are. `kinds` lists each leading byte's kinds
/// together, which the build checks.
const fn by_first_byte(kinds: &[TokenKind]) -> [(u8, u8); 128] {
    let mut table = [(0u8, 0u8); 128];
    let mut i = 0;
    while i < kinds.len() {
        let first = kinds[i].text().as_bytes()[0] as usize;
        assert!(
            table[first].1 == 0,
            "each leading byte's kinds must be listed together"
        );
        let start = i;
        while i < kinds.len() && kinds[i].text().as_bytes()[0] as usize == first {
            i += 1;
        }
        table[first] = (start as u8, (i - start) as u8);
    }
    table
}

const OPERATORS_BY_FIRST: [(u8, u8); 128] = by_first_byte(OPERATORS);

/// The keywords and the names with a fixed meaning (`self`, `true`), merged
/// by their first byte, so one lookup finds either. Both lists are in the
/// order of their text.
const WORDS: [TokenKind; KEYWORDS.len() + NAMES.len()] = {
    let mut words = [TokenKind::Ident; KEYWORDS.len() + NAMES.len()];
    let (mut keyword, mut name) = (0, 0);
    while keyword + name < words.len() {
        let take_keyword = name == NAMES.len()
            || keyword < KEYWORDS.len()
                && KEYWORDS[keyword].text().as_bytes()[0] <= NAMES[name].text().as_bytes()[0];
        if take_keyword {
            words[keyword + name] = KEYWORDS[keyword];
            keyword += 1;
        } else {
            words[keyword + name] = NAMES[name];
            name += 1;
        }
    }
    words
};
const WORDS_BY_FIRST: [(u8, u8); 128] = by_first_byte(&WORDS);

/// The keyword or name kind of the ASCII name `text`, or None for any other
/// name.
fn word_kind(text: &str) -> Option<TokenKind> {
    let (first, count) = WORDS_BY_FIRST[text.as_bytes()[0] as usize];
    WORDS[first as usize..(first + count) as usize]
        .iter()
        .copied()
        .find(|kind| kind.text() == text)
}

fn is_letter(c: char) -> bool {
    matches!(
        get_general_category(c),
        GeneralCategory::UppercaseLetter
            | GeneralCategory::LowercaseLetter
            | GeneralCategory::TitlecaseLetter
            | GeneralCategory::ModifierLetter
            | GeneralCategory::OtherLetter
    )
}

fn is_digit(c: char) -> bool {
    get_general_category(c) == GeneralCategory::DecimalNumber
}

fn is_mark(c: char) -> bool {
    matches!(
        get_general_category(c),
        GeneralCategory::NonspacingMark
            | GeneralCategory::SpacingMark
            | GeneralCategory::EnclosingMark
    )
}

#[cfg(test)]
mod tests;
