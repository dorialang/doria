use crate::diagnostics::{Diagnostic, DiagnosticResult};
use crate::source::{SourceFile, Span};
use crate::string_literal::{decode_escape, interpolation_close};

#[derive(Debug, Clone, PartialEq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StringQuoteKind {
    Single,
    Double,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TokenKind {
    Class,
    Enum,
    Case,
    Interface,
    Trait,
    Implements,
    Namespace,
    Use,
    Uses,
    Insteadof,
    Include,
    Extends,
    Function,
    Fn,
    Const,
    Internal,
    Open,
    Override,
    Parameter,
    Static,
    SelfType,
    Parent,
    Let,
    With,
    Take,
    Borrow,
    Once,
    Consuming,
    Writable,
    Readonly,
    Shared,
    Unsafe,
    Extern,
    Declare,
    Return,
    Echo,
    New,
    Foreach,
    As,
    If,
    Else,
    Match,
    Default,
    When,
    Given,
    Try,
    Catch,
    Finally,
    While,
    Do,
    For,
    Break,
    Continue,
    Throw,
    Throws,
    True,
    False,
    Null,
    Is,
    Object,
    Resource,
    Void,
    IntType,
    Int8Type,
    Int16Type,
    Int32Type,
    Int64Type,
    UInt8Type,
    UInt16Type,
    UInt32Type,
    UInt64Type,
    FloatType,
    Float32Type,
    Float64Type,
    StringType,
    BoolType,
    Reserved(String),
    Identifier(String),
    Variable(String),
    IntLiteral(String),
    FloatLiteral(String),
    StringLiteral {
        value: String,
        raw: String,
        quote: StringQuoteKind,
    },
    Equals,
    Plus,
    Minus,
    Star,
    Slash,
    Backslash,
    Percent,
    Dot,
    DotDot,
    DotDotLess,
    PlusPlus,
    MinusMinus,
    PlusEquals,
    MinusEquals,
    StarEquals,
    SlashEquals,
    PercentEquals,
    ShiftLeftEquals,
    ShiftRightEquals,
    AmpersandEquals,
    PipeEquals,
    CaretEquals,
    EqualEqual,
    EqualEqualEqual,
    BangEqual,
    BangEqualEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    ShiftLeft,
    ShiftRight,
    Ampersand,
    Pipe,
    Caret,
    Tilde,
    AndAnd,
    OrOr,
    Bang,
    Not,
    And,
    Or,
    Xor,
    Question,
    QuestionQuestion,
    QuestionArrow,
    FatArrow,
    LeftParen,
    RightParen,
    LeftBrace,
    RightBrace,
    LeftBracket,
    RightBracket,
    AttributeOpen,
    Semicolon,
    Colon,
    Comma,
    Arrow,
    DoubleColon,
    Eof,
}

/// Declares the keyword table once: [`KEYWORDS`] lists every keyword spelling
/// and [`keyword_kind`] maps a spelling to its token. Lexing and every
/// compiler-adjacent tool read this table; nothing restates it.
macro_rules! keyword_table {
    ($($text:literal => TokenKind::$kind:ident,)*) => {
        /// Every Doria keyword, in table order.
        pub const KEYWORDS: &[&str] = &[$($text),*];

        /// The keyword token for `text`, or `None` for any other word.
        pub fn keyword_kind(text: &str) -> Option<TokenKind> {
            match text {
                $($text => Some(TokenKind::$kind),)*
                _ => None,
            }
        }
    };
}

keyword_table! {
    "class" => TokenKind::Class,
    "enum" => TokenKind::Enum,
    "case" => TokenKind::Case,
    "interface" => TokenKind::Interface,
    "trait" => TokenKind::Trait,
    "implements" => TokenKind::Implements,
    "namespace" => TokenKind::Namespace,
    "use" => TokenKind::Use,
    "include" => TokenKind::Include,
    "extends" => TokenKind::Extends,
    "function" => TokenKind::Function,
    "fn" => TokenKind::Fn,
    "const" => TokenKind::Const,
    "internal" => TokenKind::Internal,
    "open" => TokenKind::Open,
    "override" => TokenKind::Override,
    "parameter" => TokenKind::Parameter,
    "static" => TokenKind::Static,
    "self" => TokenKind::SelfType,
    "parent" => TokenKind::Parent,
    "let" => TokenKind::Let,
    "with" => TokenKind::With,
    "take" => TokenKind::Take,
    "borrow" => TokenKind::Borrow,
    "once" => TokenKind::Once,
    "consuming" => TokenKind::Consuming,
    "shared" => TokenKind::Shared,
    "unsafe" => TokenKind::Unsafe,
    "extern" => TokenKind::Extern,
    "declare" => TokenKind::Declare,
    "writable" => TokenKind::Writable,
    "readonly" => TokenKind::Readonly,
    "return" => TokenKind::Return,
    "echo" => TokenKind::Echo,
    "new" => TokenKind::New,
    "foreach" => TokenKind::Foreach,
    "as" => TokenKind::As,
    "uses" => TokenKind::Uses,
    "insteadof" => TokenKind::Insteadof,
    "if" => TokenKind::If,
    "else" => TokenKind::Else,
    "match" => TokenKind::Match,
    "default" => TokenKind::Default,
    "when" => TokenKind::When,
    "given" => TokenKind::Given,
    "try" => TokenKind::Try,
    "catch" => TokenKind::Catch,
    "finally" => TokenKind::Finally,
    "while" => TokenKind::While,
    "do" => TokenKind::Do,
    "for" => TokenKind::For,
    "break" => TokenKind::Break,
    "continue" => TokenKind::Continue,
    "throw" => TokenKind::Throw,
    "throws" => TokenKind::Throws,
    "true" => TokenKind::True,
    "false" => TokenKind::False,
    "null" => TokenKind::Null,
    "is" => TokenKind::Is,
    "object" => TokenKind::Object,
    "resource" => TokenKind::Resource,
    "void" => TokenKind::Void,
    "int" => TokenKind::IntType,
    "int8" => TokenKind::Int8Type,
    "int16" => TokenKind::Int16Type,
    "int32" => TokenKind::Int32Type,
    "int64" => TokenKind::Int64Type,
    "uint8" => TokenKind::UInt8Type,
    "uint16" => TokenKind::UInt16Type,
    "uint32" => TokenKind::UInt32Type,
    "uint64" => TokenKind::UInt64Type,
    "float" => TokenKind::FloatType,
    "float32" => TokenKind::Float32Type,
    "float64" => TokenKind::Float64Type,
    "string" => TokenKind::StringType,
    "bool" => TokenKind::BoolType,
    "not" => TokenKind::Not,
    "and" => TokenKind::And,
    "or" => TokenKind::Or,
    "xor" => TokenKind::Xor,
}

/// Words reserved for future syntax. They lex as [`TokenKind::Reserved`] and
/// are not keywords anyone can write yet.
pub const RESERVED_WORDS: &[&str] = &["async", "await", "spawn", "scope"];

pub struct Lexer<'source> {
    source: &'source SourceFile,
    bytes: &'source [u8],
    index: usize,
    diagnostics: Vec<Diagnostic>,
    comments: Vec<std::ops::Range<usize>>,
}

impl<'source> Lexer<'source> {
    pub fn new(source: &'source SourceFile) -> Self {
        Self {
            source,
            bytes: source.text.as_bytes(),
            index: 0,
            diagnostics: Vec::new(),
            comments: Vec::new(),
        }
    }

    fn span(&self, start: usize, end: usize) -> Span {
        Span::in_source(self.source.id, start, end)
    }

    pub fn lex(self) -> DiagnosticResult<Vec<Token>> {
        self.lex_with_comments().0
    }

    /// Lexes the text and also returns the byte range of every comment, in
    /// order. An unclosed block comment's range ends at the end of the text.
    pub fn lex_with_comments(
        mut self,
    ) -> (DiagnosticResult<Vec<Token>>, Vec<std::ops::Range<usize>>) {
        let tokens = self.lex_tokens();
        (tokens, std::mem::take(&mut self.comments))
    }

    fn lex_tokens(&mut self) -> DiagnosticResult<Vec<Token>> {
        let mut tokens = Vec::new();

        while !self.is_at_end() {
            self.skip_whitespace_and_comments();
            if self.is_at_end() {
                break;
            }

            let start = self.index;
            let token = match self.advance() {
                b'$' => self.lex_variable(start),
                b'#' if self.match_byte(b'[') => self.token(TokenKind::AttributeOpen, start),
                b'a'..=b'z' | b'A'..=b'Z' | b'_' => self.lex_identifier(start),
                b'0'..=b'9' => self.lex_number(start),
                b'"' | b'\'' => self.lex_string(start),
                b'=' => {
                    if self.match_byte(b'=') {
                        if self.match_byte(b'=') {
                            self.error(
                                "Doria uses typed `==`; `===` is not supported",
                                start,
                                self.index,
                            );
                            continue;
                        } else {
                            self.token(TokenKind::EqualEqual, start)
                        }
                    } else if self.match_byte(b'>') {
                        self.token(TokenKind::FatArrow, start)
                    } else {
                        self.token(TokenKind::Equals, start)
                    }
                }
                b'+' => {
                    if self.match_byte(b'+') {
                        self.token(TokenKind::PlusPlus, start)
                    } else if self.match_byte(b'=') {
                        self.token(TokenKind::PlusEquals, start)
                    } else {
                        self.token(TokenKind::Plus, start)
                    }
                }
                b'-' => {
                    if self.match_byte(b'-') {
                        self.token(TokenKind::MinusMinus, start)
                    } else if self.match_byte(b'>') {
                        self.token(TokenKind::Arrow, start)
                    } else if self.match_byte(b'=') {
                        self.token(TokenKind::MinusEquals, start)
                    } else {
                        self.token(TokenKind::Minus, start)
                    }
                }
                b'*' => {
                    if self.match_byte(b'*') {
                        self.match_byte(b'=');
                        self.unsupported_syntax(
                            "Doria does not support `**` or `**=`",
                            "write a square as `$value * $value`, or multiply in a loop",
                            start,
                            self.index,
                        );
                        continue;
                    } else if self.match_byte(b'=') {
                        self.token(TokenKind::StarEquals, start)
                    } else {
                        self.token(TokenKind::Star, start)
                    }
                }
                b'/' => {
                    if self.match_byte(b'=') {
                        self.token(TokenKind::SlashEquals, start)
                    } else {
                        self.token(TokenKind::Slash, start)
                    }
                }
                b'\\' => self.token(TokenKind::Backslash, start),
                b'%' => {
                    if self.match_byte(b'=') {
                        self.token(TokenKind::PercentEquals, start)
                    } else {
                        self.token(TokenKind::Percent, start)
                    }
                }
                b'.' => {
                    if self.match_byte(b'.') {
                        if self.match_byte(b'<') {
                            self.token(TokenKind::DotDotLess, start)
                        } else {
                            self.token(TokenKind::DotDot, start)
                        }
                    } else {
                        self.token(TokenKind::Dot, start)
                    }
                }
                b'!' => {
                    if self.match_byte(b'=') {
                        if self.match_byte(b'=') {
                            self.error(
                                "Doria uses typed `!=`; `!==` is not supported",
                                start,
                                self.index,
                            );
                            continue;
                        } else {
                            self.token(TokenKind::BangEqual, start)
                        }
                    } else {
                        self.token(TokenKind::Bang, start)
                    }
                }
                b'<' => {
                    if self.peek() == Some(b'=') && self.peek_next() == Some(b'>') {
                        self.advance();
                        self.advance();
                        self.unsupported_syntax(
                            "Doria does not support the `<=>` operator",
                            "compare with `<`, `==` and `>`, or call `compare` on a `Comparable` value",
                            start,
                            self.index,
                        );
                        continue;
                    } else if self.match_byte(b'<') {
                        if self.match_byte(b'=') {
                            self.token(TokenKind::ShiftLeftEquals, start)
                        } else {
                            self.token(TokenKind::ShiftLeft, start)
                        }
                    } else if self.match_byte(b'=') {
                        self.token(TokenKind::LessEqual, start)
                    } else {
                        self.token(TokenKind::Less, start)
                    }
                }
                b'>' => {
                    if self.match_byte(b'>') {
                        if self.match_byte(b'=') {
                            self.token(TokenKind::ShiftRightEquals, start)
                        } else {
                            self.token(TokenKind::ShiftRight, start)
                        }
                    } else if self.match_byte(b'=') {
                        self.token(TokenKind::GreaterEqual, start)
                    } else {
                        self.token(TokenKind::Greater, start)
                    }
                }
                b'&' => {
                    if self.match_byte(b'&') {
                        self.token(TokenKind::AndAnd, start)
                    } else if self.match_byte(b'=') {
                        self.token(TokenKind::AmpersandEquals, start)
                    } else {
                        self.token(TokenKind::Ampersand, start)
                    }
                }
                b'|' => {
                    if self.match_byte(b'|') {
                        self.token(TokenKind::OrOr, start)
                    } else if self.match_byte(b'=') {
                        self.token(TokenKind::PipeEquals, start)
                    } else {
                        self.token(TokenKind::Pipe, start)
                    }
                }
                b'^' => {
                    if self.match_byte(b'=') {
                        self.token(TokenKind::CaretEquals, start)
                    } else {
                        self.token(TokenKind::Caret, start)
                    }
                }
                b'~' => self.token(TokenKind::Tilde, start),
                b'?' => {
                    if self.match_byte(b'?') {
                        self.token(TokenKind::QuestionQuestion, start)
                    } else if self.match_byte(b'-') {
                        if self.match_byte(b'>') {
                            self.token(TokenKind::QuestionArrow, start)
                        } else {
                            self.error("expected `>` after `?-`", start, self.index);
                            continue;
                        }
                    } else {
                        self.token(TokenKind::Question, start)
                    }
                }
                b'(' => self.token(TokenKind::LeftParen, start),
                b')' => self.token(TokenKind::RightParen, start),
                b'{' => self.token(TokenKind::LeftBrace, start),
                b'}' => self.token(TokenKind::RightBrace, start),
                b'[' => self.token(TokenKind::LeftBracket, start),
                b']' => self.token(TokenKind::RightBracket, start),
                b';' => self.token(TokenKind::Semicolon, start),
                b':' => {
                    if self.match_byte(b':') {
                        self.token(TokenKind::DoubleColon, start)
                    } else {
                        self.token(TokenKind::Colon, start)
                    }
                }
                b',' => self.token(TokenKind::Comma, start),
                b'@' => {
                    self.unsupported_syntax(
                        "Doria does not support `@` error suppression",
                        "handle the declared failure or nullable result explicitly",
                        start,
                        self.index,
                    );
                    continue;
                }
                b'`' => {
                    // One command is one error, up to the backtick that ends it.
                    let mut escaped = false;
                    let end = self.bytes[self.index..].iter().position(|byte| {
                        let ends = *byte == b'`' && !escaped;
                        escaped = *byte == b'\\' && !escaped;
                        ends
                    });
                    self.index += end.map_or(0, |end| end + 1);
                    self.unsupported_syntax(
                        "Doria does not support backtick process execution",
                        "start the program with `Command::executable(...)` from `Doria\\Std\\Process`",
                        start,
                        self.index,
                    );
                    continue;
                }
                _ => {
                    // A character outside ASCII takes several bytes.
                    let character = self.source.text[start..].chars().next().unwrap_or_default();
                    self.index = start + character.len_utf8();
                    self.unexpected_character(
                        format!("unexpected character `{character}`"),
                        start,
                        self.index,
                    );
                    continue;
                }
            };

            tokens.push(token);
        }

        tokens.push(Token {
            kind: TokenKind::Eof,
            span: self.span(self.index, self.index),
        });

        if self.diagnostics.is_empty() {
            Ok(tokens)
        } else {
            Err(std::mem::take(&mut self.diagnostics))
        }
    }

    fn lex_variable(&mut self, start: usize) -> Token {
        while matches!(
            self.peek(),
            Some(b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_')
        ) {
            self.advance();
        }

        let name = &self.source.text[start + 1..self.index];
        if name.is_empty() {
            self.error("expected variable name after `$`", start, self.index);
        }

        Token {
            kind: TokenKind::Variable(name.to_string()),
            span: self.span(start, self.index),
        }
    }

    fn lex_identifier(&mut self, start: usize) -> Token {
        while matches!(
            self.peek(),
            Some(b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_')
        ) {
            self.advance();
        }

        let text = &self.source.text[start..self.index];
        let kind = keyword_kind(text).unwrap_or_else(|| {
            if RESERVED_WORDS.contains(&text) {
                TokenKind::Reserved(text.to_string())
            } else {
                TokenKind::Identifier(text.to_string())
            }
        });

        Token {
            kind,
            span: self.span(start, self.index),
        }
    }

    fn lex_number(&mut self, start: usize) -> Token {
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.advance();
        }

        let mut is_float = false;
        if self.peek() == Some(b'.') && matches!(self.peek_next(), Some(b'0'..=b'9')) {
            is_float = true;
            self.advance();
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.advance();
            }
        }

        // An exponent is `e` or `E`, an optional sign, then digits. It always
        // makes a float literal, so every value Doria prints reads back.
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            let mantissa_end = self.index;
            self.advance();
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.advance();
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                self.exponent_without_digits(start, mantissa_end);
                return Token {
                    kind: TokenKind::FloatLiteral(
                        self.source.text[start..mantissa_end].to_string(),
                    ),
                    span: self.span(start, self.index),
                };
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.advance();
            }
        }

        let value = self.source.text[start..self.index].to_string();
        Token {
            kind: if is_float {
                TokenKind::FloatLiteral(value)
            } else {
                TokenKind::IntLiteral(value)
            },
            span: self.span(start, self.index),
        }
    }

    fn lex_string(&mut self, start: usize) -> Token {
        let quote = self.bytes[start];
        let quote_kind = if quote == 34 {
            StringQuoteKind::Double
        } else {
            StringQuoteKind::Single
        };
        let content_start = self.index;
        let mut value = String::new();

        while let Some(byte) = self.peek() {
            if byte == quote {
                self.advance();
                return Token {
                    kind: TokenKind::StringLiteral {
                        value,
                        raw: self.source.text[content_start..self.index - 1].to_string(),
                        quote: quote_kind,
                    },
                    span: self.span(start, self.index),
                };
            }

            if byte == b'\\' {
                self.advance();
                let Some(character) = self.source.text[self.index..].chars().next() else {
                    value.push('\\');
                    continue;
                };
                self.index += character.len_utf8();
                let decoded = if matches!(quote_kind, StringQuoteKind::Single)
                    && matches!(character, '{' | '}')
                {
                    None
                } else {
                    decode_escape(character)
                };
                if let Some(decoded) = decoded {
                    value.push(decoded);
                } else {
                    value.push('\\');
                    value.push(character);
                }
            } else if matches!(quote_kind, StringQuoteKind::Double) && byte == b'{' {
                let open = self.index;
                let Some(close) = interpolation_close(&self.source.text, open) else {
                    self.error("unterminated string interpolation", open, self.bytes.len());
                    self.index = self.bytes.len();
                    break;
                };
                value.push_str(&self.source.text[open..=close]);
                self.index = close + 1;
            } else {
                let character = self.source.text[self.index..]
                    .chars()
                    .next()
                    .expect("peek observed a UTF-8 character");
                value.push(character);
                self.index += character.len_utf8();
            }
        }

        self.error("unterminated string literal", start, self.index);
        Token {
            kind: TokenKind::StringLiteral {
                value,
                raw: self.source.text[content_start..self.index].to_string(),
                quote: quote_kind,
            },
            span: self.span(start, self.index),
        }
    }

    fn skip_whitespace_and_comments(&mut self) {
        loop {
            while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
                self.advance();
            }

            let start = self.index;
            if self.peek() == Some(b'/') && self.peek_next() == Some(b'/') {
                while !matches!(self.peek(), None | Some(b'\n')) {
                    self.advance();
                }
                self.comments.push(start..self.index);
                continue;
            }

            if self.peek() == Some(b'#') && self.peek_next() != Some(b'[') {
                while !matches!(self.peek(), None | Some(b'\n')) {
                    self.advance();
                }
                self.comments.push(start..self.index);
                continue;
            }

            if self.peek() == Some(b'/') && self.peek_next() == Some(b'*') {
                self.advance();
                self.advance();
                while !(self.peek() == Some(b'*') && self.peek_next() == Some(b'/')) {
                    if self.is_at_end() {
                        // An unclosed comment runs to the end of the text.
                        self.comments.push(start..self.index);
                        return;
                    }
                    self.advance();
                }
                self.advance();
                self.advance();
                self.comments.push(start..self.index);
                continue;
            }

            break;
        }
    }

    fn token(&self, kind: TokenKind, start: usize) -> Token {
        Token {
            kind,
            span: self.span(start, self.index),
        }
    }

    fn error(&mut self, message: impl Into<String>, start: usize, end: usize) {
        self.diagnostics
            .push(Diagnostic::new("L0001", message, self.span(start, end)));
    }

    fn unexpected_character(&mut self, message: impl Into<String>, start: usize, end: usize) {
        self.diagnostics.push(
            Diagnostic::new("L0001", message, self.span(start, end))
                .with_title("Unexpected Character")
                .with_primary_label("This Character Is Not Valid Doria Syntax")
                .with_explanation("This character does not begin any token in Doria source code.")
                .with_help("Remove the character or replace it with valid Doria syntax."),
        );
    }

    /// Reports a float literal whose `e` or `E`, and optional sign, is not
    /// followed by a digit. `mantissa_end` is where the `e` begins.
    fn exponent_without_digits(&mut self, start: usize, mantissa_end: usize) {
        let literal = &self.source.text[start..self.index];
        let mantissa = &self.source.text[start..mantissa_end];
        self.diagnostics.push(
            Diagnostic::new(
                "L0001",
                format!("the exponent of `{literal}` has no digits"),
                self.span(start, self.index),
            )
            .with_title("Exponent Has No Digits")
            .with_primary_label("This Exponent Needs A Digit")
            .with_explanation(
                "A float literal's exponent is `e` or `E`, an optional `+` or `-`, and one \
                 or more digits, as in `1e20` or `1.5e-3`.",
            )
            .with_help(format!(
                "Add digits after `{literal}`, as in `{literal}5`, or write `{mantissa}` \
                 without an exponent."
            )),
        );
    }

    fn unsupported_syntax(
        &mut self,
        message: impl Into<String>,
        help: impl Into<String>,
        start: usize,
        end: usize,
    ) {
        self.diagnostics
            .push(Diagnostic::new("L0002", message, self.span(start, end)).with_help(help));
    }

    fn advance(&mut self) -> u8 {
        let byte = self.bytes[self.index];
        self.index += 1;
        byte
    }

    fn match_byte(&mut self, expected: u8) -> bool {
        if self.peek() == Some(expected) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.index).copied()
    }

    fn peek_next(&self) -> Option<u8> {
        self.bytes.get(self.index + 1).copied()
    }

    fn is_at_end(&self) -> bool {
        self.index >= self.bytes.len()
    }
}
