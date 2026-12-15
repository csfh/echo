//! Shared rich literal decoding and byte-accurate identifier occurrences.
use echo_ast::Ident;
use echo_source::{BytePos, Span};
/// One piece of a rich interpolated string.
#[derive(Debug, Clone)]
pub enum StrPart {
    Lit(Vec<u8>),
    /// Local / const name evaluated as value then stringified.
    Name(String),
}

/// Parse rich string into literal / `{name}` parts (escapes applied in lit parts).
pub fn decode_rich_parts(raw: &str) -> Result<Vec<StrPart>, String> {
    decode(raw, |_, _| {})
}

/// The same decoder feeds MIR, name resolution and editor navigation.
pub fn interpolation_names(raw: &str, span: Span) -> Vec<Ident> {
    let token = raw.strip_prefix(['b', 'p']).unwrap_or(raw);
    let mut names = Vec::new();
    let _ = decode(token, |name, offset| {
        if !name.starts_with('.') {
            let start = span.start.0 + (raw.len() - token.len() + offset) as u32;
            names.push(Ident {
                name: name.to_owned(),
                span: Span::new(
                    span.source,
                    BytePos(start),
                    BytePos(start + name.len() as u32),
                ),
            });
        }
    });
    names
}

fn decode(raw: &str, mut occurrence: impl FnMut(&str, usize)) -> Result<Vec<StrPart>, String> {
    let b = raw.as_bytes();
    if b.len() < 2 || b[0] != b'"' || b[b.len() - 1] != b'"' {
        return Err(format!("invalid rich string token `{raw}`"));
    }
    let inner = &b[1..b.len() - 1];
    let mut parts = Vec::new();
    let mut lit = Vec::new();
    let mut i = 0;
    while i < inner.len() {
        if inner[i] == b'\\' {
            i += 1;
            if i >= inner.len() {
                return Err("rich string ends with lone backslash".into());
            }
            match echo_syntax::decode_escape(&inner[i..]) {
                Ok((byte, n)) => {
                    lit.push(byte);
                    i += n;
                }
                Err(e) => return Err(e.to_string()),
            }
            continue;
        }
        if inner[i] == b'{' {
            // Flush lit, parse name until `}`.
            if !lit.is_empty() {
                parts.push(StrPart::Lit(std::mem::take(&mut lit)));
            }
            i += 1;
            let start = i;
            while i < inner.len() && inner[i] != b'}' {
                i += 1;
            }
            if i >= inner.len() {
                return Err("unclosed `{` in rich string".into());
            }
            let name = std::str::from_utf8(&inner[start..i])
                .map_err(|_| "invalid UTF-8 in interpolation name".to_string())?
                .to_string();
            // `{name}` local/const, or `{.field}` receiver field (method body).
            let ok = if let Some(field) = name.strip_prefix('.') {
                !field.is_empty()
                    && field
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                    && field.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            } else {
                !name.is_empty()
                    && name
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                    && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            };
            if !ok {
                return Err(format!("invalid interpolation name `{{{name}}}`"));
            }
            occurrence(&name, start + 1);
            parts.push(StrPart::Name(name));
            i += 1; // skip `}`
            continue;
        }
        lit.push(inner[i]);
        i += 1;
    }
    if !lit.is_empty() {
        parts.push(StrPart::Lit(lit));
    }
    Ok(parts)
}
