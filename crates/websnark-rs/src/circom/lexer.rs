//! Tokenizer for snarkjs-generated template and function bodies.

/// A token with its start and end byte offsets, or a lexing error.
pub type Spanned<'a> = Result<(usize, Tok<'a>, usize), String>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tok<'a> {
    /// Identifiers and keywords.
    Ident(&'a str),
    Int(&'a str),
    /// String literal contents, without quotes.
    Str(&'a str),
    Punct(&'a str),
    OrOr,
}

impl std::fmt::Display for Tok<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Tok::Ident(s) | Tok::Int(s) | Tok::Punct(s) => write!(f, "{s}"),
            Tok::Str(s) => write!(f, "\"{s}\""),
            Tok::OrOr => write!(f, "||"),
        }
    }
}

/// Splits `src` into tokens, skipping whitespace and `//` comments.
pub fn lex(src: &str) -> impl Iterator<Item = Spanned<'_>> {
    let b = src.as_bytes();
    let mut i = 0;
    std::iter::from_fn(move || {
        loop {
            let start = i;
            let c = *b.get(i)?;
            let tok = match c {
                b' ' | b'\t' | b'\r' | b'\n' => {
                    i += 1;
                    continue;
                }
                b'/' if b.get(i + 1) == Some(&b'/') => {
                    while i < b.len() && b[i] != b'\n' && b[i] != b'\r' {
                        i += 1;
                    }
                    continue;
                }
                b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                    while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                        i += 1;
                    }
                    Tok::Ident(&src[start..i])
                }
                b'0'..=b'9' => {
                    while i < b.len() && b[i].is_ascii_digit() {
                        i += 1;
                    }
                    Tok::Int(&src[start..i])
                }
                b'"' => {
                    i += 1;
                    while i < b.len() && b[i] != b'"' {
                        i += 1;
                    }
                    if i == b.len() {
                        return Some(Err(format!("unterminated string at byte {start}")));
                    }
                    i += 1;
                    Tok::Str(&src[start + 1..i - 1])
                }
                b'|' if b.get(i + 1) == Some(&b'|') => {
                    i += 2;
                    Tok::OrOr
                }
                b'.' | b',' | b';' | b'?' | b':' | b'(' | b')' | b'[' | b']' | b'{' | b'}' => {
                    i += 1;
                    Tok::Punct(&src[start..i])
                }
                _ => {
                    let ch = src[start..].chars().next().unwrap_or('?');
                    i = b.len();
                    return Some(Err(format!("unexpected character {ch:?} at byte {start}")));
                }
            };
            return Some(Ok((start, tok, i)));
        }
    })
}
