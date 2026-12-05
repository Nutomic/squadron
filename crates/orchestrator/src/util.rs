//! Shared untrusted-output helpers (extracted from the deleted sprite
//! harness): sanitizing, bounded tails, path containment, and JSON candidate
//! extraction. Everything here treats its input as untrusted DATA.

/// Sanitized excerpt of untrusted output: control characters become spaces
/// (nothing hostile can smuggle control bytes into logs or error strings) and
/// the result is capped at `max` chars.
pub fn sanitize_excerpt(s: &str, max: usize) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                ' '
            }
        })
        .take(max)
        .collect()
}

/// Tail of at most `max` chars, cut on a char boundary (untrusted output must
/// never panic).
pub fn tail_chars(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].to_string()
}

/// Keep relative, contained paths only: strip a leading '/' and reject any
/// `..` component (model-declared paths are untrusted data and must never
/// escape the lane workdir).
pub fn safe_rel_path(path: &str) -> Option<String> {
    let trimmed = path.trim().trim_start_matches('/');
    let mut parts = Vec::new();
    for seg in trimmed.split('/') {
        match seg {
            "" | "." => {}
            ".." => return None,
            s => parts.push(s),
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// All balanced top-level JSON objects in `text`, in order of appearance.
/// Bounded so hostile output cannot make this quadratic.
pub fn json_candidates(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < text.len() && out.len() < 32 {
        let rest = &text[i..];
        if rest.starts_with('{') {
            if let Some(cand) = balanced_object(rest) {
                out.push(cand.clone());
                i += cand.len();
                continue;
            }
        }
        let skip = rest.chars().next().map(|c| c.len_utf8()).unwrap_or(1);
        i += skip;
    }
    out
}

fn balanced_object(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut in_str = false;
    let mut esc = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' => depth += 1,
            b'}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    return Some(s[..i + 1].to_owned());
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)] // test code: panics on failure are the assertion mechanism

    use super::*;

    #[test]
    fn sanitize_excerpt_strips_control_chars_and_caps() {
        assert_eq!(sanitize_excerpt("a\u{7}b\nc", 10), "a b c");
        assert_eq!(sanitize_excerpt("abcdef", 3), "abc");
        assert_eq!(sanitize_excerpt("", 10), "");
        // non-ASCII is replaced with spaces (ASCII-safe output guaranteed)
        // and the cap counts chars, not bytes
        assert_eq!(sanitize_excerpt("héllo", 4), "h ll");
    }

    #[test]
    fn tail_chars_cuts_on_char_boundary() {
        // Multi-byte characters must never be split mid-sequence.
        let s: String = "héllo\u{1F600}".repeat(2000);
        let tail = tail_chars(&s, 4096);
        assert!(tail.len() <= 4096);
        assert!(std::str::from_utf8(tail.as_bytes()).is_ok());
        assert_eq!(tail, s[s.len() - tail.len()..]);
    }

    #[test]
    fn tail_chars_short_strings_unchanged() {
        assert_eq!(tail_chars("short", 4096), "short");
    }

    #[test]
    fn safe_rel_path_rejects_escape_and_absolutes() {
        assert_eq!(safe_rel_path("src/main.ts").as_deref(), Some("src/main.ts"));
        assert_eq!(
            safe_rel_path("/src/main.ts").as_deref(),
            Some("src/main.ts")
        );
        assert_eq!(safe_rel_path("./src/x").as_deref(), Some("src/x"));
        assert_eq!(safe_rel_path("../etc/passwd"), None);
        assert_eq!(safe_rel_path("a/../../b"), None);
        assert_eq!(safe_rel_path(""), None);
        assert_eq!(safe_rel_path("/"), None);
    }

    #[test]
    fn json_candidates_finds_balanced_objects_in_order() {
        let text = "noise {\"a\":1} mid {\"b\":{\"c\":2}} tail";
        let cands = json_candidates(text);
        assert_eq!(cands.len(), 2);
        assert_eq!(cands[0], "{\"a\":1}");
        assert_eq!(cands[1], "{\"b\":{\"c\":2}}");
        // strings containing braces do not confuse the scanner
        let cands = json_candidates("{\"s\":\"}{\"}");
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0], "{\"s\":\"}{\"}");
        assert!(json_candidates("no json here").is_empty());
        assert!(json_candidates("{unbalanced").is_empty());
    }

    #[test]
    fn json_candidates_is_bounded() {
        let text = "{}".repeat(100);
        assert_eq!(json_candidates(&text).len(), 32);
    }
}
