//! Lexer for preprocessed GLSL ES 1.00 / 3.00 source code.

/// Token kind produced by [`tokenize`].
#[derive(Clone, Debug, PartialEq)]
pub enum Token {
    Ident(String),
    Int(i64, bool),
    Float(f64),
    // Punctuation & delimiters
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Comma,
    Dot,
    Semi,
    Colon,
    Question,
    // Assignment & compound assignment
    Assign,
    AddAssign,
    SubAssign,
    MulAssign,
    DivAssign,
    RemAssign,
    ShlAssign,
    ShrAssign,
    BitAndAssign,
    BitXorAssign,
    BitOrAssign,
    // Operators
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    PlusPlus,
    MinusMinus,
    Bang,
    Tilde,
    AndAnd,
    OrOr,
    XorXor,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Eof,
}

/// Tokenizes preprocessed GLSL ES source into a flat token stream terminated by [`Token::Eof`].
pub fn tokenize(src: &str) -> Result<Vec<Token>, String> {
    let b = src.as_bytes();
    let mut out = Vec::with_capacity(src.len() / 4);
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b[i].is_ascii_alphabetic() || b[i] == b'_' {
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            out.push(Token::Ident(src[start..i].to_owned()));
            continue;
        }
        if b[i].is_ascii_digit() || (b[i] == b'.' && i + 1 < b.len() && b[i + 1].is_ascii_digit()) {
            let (tok, next) = lex_number(src, i)?;
            out.push(tok);
            i = next;
            continue;
        }
        let (tok, len) = lex_punct(src, i)?;
        out.push(tok);
        i += len;
    }
    out.push(Token::Eof);
    Ok(out)
}

fn lex_number(src: &str, start: usize) -> Result<(Token, usize), String> {
    let b = src.as_bytes();
    let mut i = start;
    if i + 1 < b.len() && b[i] == b'0' && (b[i + 1] == b'x' || b[i + 1] == b'X') {
        i += 2;
        let hex_start = i;
        while i < b.len() && b[i].is_ascii_hexdigit() {
            i += 1;
        }
        let unsigned = i < b.len() && (b[i] == b'u' || b[i] == b'U');
        if unsigned {
            i += 1;
        }
        let val = i64::from_str_radix(
            &src[hex_start..hex_start + (i - hex_start - usize::from(unsigned))],
            16,
        )
        .map_err(|_| format!("Invalid hex literal near '{}'", &src[start..i]))?;
        return Ok((Token::Int(val, unsigned), i));
    }
    let mut is_float = false;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i < b.len() && b[i] == b'.' {
        is_float = true;
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        is_float = true;
        i += 1;
        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
            i += 1;
        }
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
    }
    if is_float {
        let num_end = i;
        if i < b.len() && (b[i] == b'f' || b[i] == b'F') {
            i += 1;
        }
        let val = src[start..num_end]
            .parse::<f64>()
            .map_err(|_| format!("Invalid float literal '{}'", &src[start..num_end]))?;
        return Ok((Token::Float(val), i));
    }
    let num_end = i;
    let unsigned = i < b.len() && (b[i] == b'u' || b[i] == b'U');
    if unsigned {
        i += 1;
    }
    let raw = &src[start..num_end];
    let val = if raw.len() > 1 && raw.starts_with('0') {
        i64::from_str_radix(&raw[1..], 8).unwrap_or(0)
    } else {
        raw.parse::<i64>()
            .map_err(|_| format!("Invalid int literal '{raw}'"))?
    };
    Ok((Token::Int(val, unsigned), i))
}

fn lex_punct(src: &str, i: usize) -> Result<(Token, usize), String> {
    let rem = &src[i..];
    if rem.len() >= 3 {
        match &rem[..3] {
            "<<=" => return Ok((Token::ShlAssign, 3)),
            ">>=" => return Ok((Token::ShrAssign, 3)),
            _ => {}
        }
    }
    if rem.len() >= 2
        && let Some(tok) = match &rem[..2] {
            "+=" => Some(Token::AddAssign),
            "-=" => Some(Token::SubAssign),
            "*=" => Some(Token::MulAssign),
            "/=" => Some(Token::DivAssign),
            "%=" => Some(Token::RemAssign),
            "&=" => Some(Token::BitAndAssign),
            "^=" => Some(Token::BitXorAssign),
            "|=" => Some(Token::BitOrAssign),
            "++" => Some(Token::PlusPlus),
            "--" => Some(Token::MinusMinus),
            "&&" => Some(Token::AndAnd),
            "||" => Some(Token::OrOr),
            "^^" => Some(Token::XorXor),
            "<<" => Some(Token::Shl),
            ">>" => Some(Token::Shr),
            "==" => Some(Token::Eq),
            "!=" => Some(Token::Ne),
            "<=" => Some(Token::Le),
            ">=" => Some(Token::Ge),
            _ => None,
        }
    {
        return Ok((tok, 2));
    }
    let ch = rem.as_bytes()[0];
    let tok = match ch {
        b'(' => Token::LParen,
        b')' => Token::RParen,
        b'{' => Token::LBrace,
        b'}' => Token::RBrace,
        b'[' => Token::LBracket,
        b']' => Token::RBracket,
        b',' => Token::Comma,
        b'.' => Token::Dot,
        b';' => Token::Semi,
        b':' => Token::Colon,
        b'?' => Token::Question,
        b'=' => Token::Assign,
        b'+' => Token::Plus,
        b'-' => Token::Minus,
        b'*' => Token::Star,
        b'/' => Token::Slash,
        b'%' => Token::Percent,
        b'!' => Token::Bang,
        b'~' => Token::Tilde,
        b'&' => Token::BitAnd,
        b'|' => Token::BitOr,
        b'^' => Token::BitXor,
        b'<' => Token::Lt,
        b'>' => Token::Gt,
        other => return Err(format!("Unexpected character '{}' in GLSL", other as char)),
    };
    Ok((tok, 1))
}
