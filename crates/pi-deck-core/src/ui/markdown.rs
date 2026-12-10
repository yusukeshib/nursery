//! Markdown source preprocessing for the `markdown` primitive.

/// The fence a line opens or closes: its character and length.
fn fence(line: &str) -> Option<(char, usize)> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let rest = &line[indent..];
    let c = rest.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let n = rest.chars().take_while(|x| *x == c).count();
    (n >= 3).then_some((c, n))
}

/// Turns single newlines into hard line breaks (two trailing spaces), so
/// text written with line breaks keeps them. Fenced code blocks, lines
/// indented as code (four spaces or a tab), blank lines and lines that already
/// end in a hard break are left alone.
pub fn hard_breaks(src: &str) -> String {
    let lines: Vec<&str> = src.split('\n').collect();
    let mut out = String::with_capacity(src.len() + lines.len() * 2);
    let mut open: Option<(char, usize)> = None;
    for (i, raw) in lines.iter().enumerate() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let cr = line.len() != raw.len();
        let mut add = false;
        match (open, fence(line)) {
            (Some((c, n)), Some((c2, n2)))
                if c == c2 && n2 >= n && line.trim().chars().all(|x| x == c) =>
            {
                open = None;
            }
            (Some(_), _) => {}
            (None, Some(f)) => open = Some(f),
            (None, None) => {
                let next = lines.get(i + 1).map(|l| l.trim_end_matches('\r'));
                let code = line.starts_with("    ") || line.starts_with('\t');
                add = !code
                    && !line.trim().is_empty()
                    && !line.ends_with("  ")
                    && !line.ends_with('\\')
                    && next.is_some_and(|n| !n.trim().is_empty() && fence(n).is_none());
            }
        }
        out.push_str(line);
        if add {
            out.push_str("  ");
        }
        if cr {
            out.push('\r');
        }
        if i + 1 < lines.len() {
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_newlines_become_hard_breaks() {
        assert_eq!(hard_breaks("a\nb\n\nc"), "a  \nb\n\nc");
        assert_eq!(hard_breaks("a  \nb\\\nc"), "a  \nb\\\nc");
        assert_eq!(hard_breaks("- x\n- y\n"), "- x  \n- y\n");
        assert_eq!(hard_breaks("a\r\nb"), "a  \r\nb");
        assert_eq!(hard_breaks(""), "");
    }

    #[test]
    fn code_is_left_alone() {
        let src = "text\n```rust\nlet a = 1;\nlet b = 2;\n```\nafter\nmore";
        assert_eq!(
            hard_breaks(src),
            "text\n```rust\nlet a = 1;\nlet b = 2;\n```\nafter  \nmore"
        );
        // A longer fence is closed only by a fence at least as long.
        let src = "````\na\n```\nb\n````\nc\nd";
        assert_eq!(hard_breaks(src), "````\na\n```\nb\n````\nc  \nd");
        assert_eq!(
            hard_breaks("p\n\n    code\n    more"),
            "p\n\n    code\n    more"
        );
    }
}
