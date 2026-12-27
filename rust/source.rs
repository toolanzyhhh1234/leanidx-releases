//! Offset-preserving comment removal for the heuristic source parser.
pub fn strip_comments(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut chars = source.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                out.push(c);
                while let Some(ch) = chars.next() {
                    out.push(ch);
                    if ch == '"' {
                        break;
                    }
                    if ch == '\\' {
                        out.extend(chars.next());
                    }
                }
            }
            '-' if chars.next_if_eq(&'-').is_some() => {
                out.push_str("  ");
                for ch in chars.by_ref() {
                    if ch == '\n' {
                        out.push(ch);
                        break;
                    }
                    out.push(' ');
                }
            }
            '/' if chars.next_if_eq(&'-').is_some() => {
                // /-- is retained verbatim, including any nested comments.
                let doc = chars.peek() == Some(&'-');
                out.push_str(if doc { "/-" } else { "  " });
                let mut depth = 1;
                while let Some(ch) = chars.next() {
                    match ch {
                        '/' if chars.next_if_eq(&'-').is_some() => {
                            depth += 1;
                            out.push_str(if doc { "/-" } else { "  " });
                        }
                        '-' if chars.next_if_eq(&'/').is_some() => {
                            depth -= 1;
                            out.push_str(if doc { "-/" } else { "  " });
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => out.push(if doc || ch == '\n' { ch } else { ' ' }),
                    }
                }
            }
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comments_preserve_scalar_offsets_and_lines() {
        let src = "α /-🦀/- β -/\n-/ -- ℕ\n/-- doc /- nested -/ -/";
        let clean = strip_comments(src);
        assert_eq!(src.chars().count(), clean.chars().count());
        assert_eq!(clean, "α           \n       \n/-- doc /- nested -/ -/");
        assert_eq!(strip_comments("/-! ℕ"), "     ");
    }
}
