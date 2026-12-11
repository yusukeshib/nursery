//! Terminal text from extensions (status and widget texts): its escape
//! sequences are not shown. OSC 8 hyperlinks
//! (`ESC ] 8 ; params ; URL ST text ESC ] 8 ; ; ST`, ST being `ESC \` or
//! BEL) keep their text and URL; SGR colors and every other escape
//! sequence are dropped.

/// A run of text, linked to `url` when it is inside an OSC 8 hyperlink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub text: String,
    pub url: Option<String>,
}

const ESC: char = '\u{1b}';
const BEL: char = '\u{7}';

/// The visible runs of `s`: adjacent text with the same link is one run.
pub fn runs(s: &str) -> Vec<Run> {
    let mut out: Vec<Run> = Vec::new();
    let mut url: Option<String> = None;
    let mut chars = s.chars().peekable();
    let push = |c: char, url: &Option<String>, out: &mut Vec<Run>| match out.last_mut() {
        Some(r) if r.url == *url => r.text.push(c),
        _ => out.push(Run {
            text: c.to_string(),
            url: url.clone(),
        }),
    };
    while let Some(c) = chars.next() {
        if c != ESC {
            // Other C0 controls but tab and newline are not shown.
            if !c.is_control() || c == '\n' || c == '\t' {
                push(c, &url, &mut out);
            }
            continue;
        }
        match chars.next() {
            // CSI: parameters and intermediates, then a final byte.
            Some('[') => {
                for c in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c) {
                        break;
                    }
                }
            }
            // OSC: up to BEL or ESC \.
            Some(']') => {
                let mut body = String::new();
                while let Some(c) = chars.next() {
                    if c == BEL {
                        break;
                    }
                    if c == ESC {
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                    body.push(c);
                }
                if let Some(rest) = body.strip_prefix("8;") {
                    // `params;URL`; an empty URL ends the link.
                    let target = rest.split_once(';').map_or("", |(_, u)| u);
                    url = (!target.is_empty()).then(|| target.to_owned());
                }
            }
            // Other two-character sequences (and a lone ESC at the end).
            _ => {}
        }
    }
    out
}

/// The visible text of `s` (without escape sequences).
pub fn strip(s: &str) -> String {
    if !s.contains(ESC) && !s.chars().any(|c| c.is_control() && c != '\n' && c != '\t') {
        return s.to_owned();
    }
    runs(s).into_iter().map(|r| r.text).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(text: &str, url: Option<&str>) -> Run {
        Run {
            text: text.into(),
            url: url.map(Into::into),
        }
    }

    #[test]
    fn hyperlinks_keep_text_and_url() {
        let s = "Agents: \x1b]8;;babysit://open?host=local&session=ab12\x1b\\one\x1b]8;;\x1b\\, \
                 \x1b]8;id=x;https://example.com/a\x07two\x1b]8;;\x07 done";
        assert_eq!(
            runs(s),
            vec![
                run("Agents: ", None),
                run("one", Some("babysit://open?host=local&session=ab12")),
                run(", ", None),
                run("two", Some("https://example.com/a")),
                run(" done", None),
            ]
        );
        assert_eq!(strip(s), "Agents: one, two done");
    }

    #[test]
    fn colors_and_other_escapes_are_dropped() {
        let s = "\x1b[1;38;5;208mwarn\x1b[0m \x1b]0;title\x07ok\x1b7\r";
        assert_eq!(runs(s), vec![run("warn ok", None)]);
        assert_eq!(strip("plain"), "plain");
        // A link with SGR inside stays one run.
        let s = "\x1b]8;;u\x1b\\\x1b[4ma\x1b[24mb\x1b]8;;\x1b\\";
        assert_eq!(runs(s), vec![run("ab", Some("u"))]);
    }
}
