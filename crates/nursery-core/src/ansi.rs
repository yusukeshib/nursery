//! Terminal text from extensions (status and widget texts): its escape
//! sequences are not shown. OSC 8 hyperlinks
//! (`ESC ] 8 ; params ; URL ST text ESC ] 8 ; ; ST`, ST being `ESC \` or
//! BEL) keep their text, and their URL when nursery opens such links
//! ([`crate::link::is_openable`]: web and `babysit://` links); SGR colors
//! and every other escape sequence are dropped: CSI, OSC and the DCS, SOS,
//! PM and APC strings (also with their 8-bit C1 introducers), nF escapes
//! such as `ESC ( B`, and two-character ones.

use crate::link;

/// A run of text, linked to `url` when it is inside an OSC 8 hyperlink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub text: String,
    pub url: Option<String>,
}

const ESC: char = '\u{1b}';
const BEL: char = '\u{7}';
/// The 8-bit C1 forms of `ESC [` (CSI), `ESC ]` (OSC) and `ESC \` (ST).
const C1_CSI: char = '\u{9b}';
const C1_OSC: char = '\u{9d}';
const C1_ST: char = '\u{9c}';
/// The 8-bit C1 forms of DCS, SOS, PM and APC, which start a string.
const C1_STRINGS: [char; 4] = ['\u{90}', '\u{98}', '\u{9e}', '\u{9f}'];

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
        // What follows ESC, or what an 8-bit introducer stands for.
        let intro = match c {
            ESC => match chars.next() {
                Some(c) => c,
                None => break,
            },
            C1_CSI => '[',
            C1_OSC => ']',
            c if C1_STRINGS.contains(&c) => 'P',
            c => {
                // Other controls but tab and newline are not shown.
                if !c.is_control() || c == '\n' || c == '\t' {
                    push(c, &url, &mut out);
                }
                continue;
            }
        };
        match intro {
            // CSI: parameters and intermediates, then a final byte.
            '[' => {
                for c in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c) {
                        break;
                    }
                }
            }
            ']' => {
                let body = string_body(&mut chars);
                if let Some(rest) = body.strip_prefix("8;") {
                    // `params;URL`; an empty URL ends the link. A link
                    // nursery would not open keeps its text, unlinked.
                    let target = rest.split_once(';').map_or("", |(_, u)| u);
                    url = link::is_openable(target).then(|| target.to_owned());
                }
            }
            // DCS, SOS, PM and APC: a string, not shown.
            'P' | 'X' | '^' | '_' => {
                string_body(&mut chars);
            }
            // nF: intermediates (0x20 to 0x2F), then one final byte, e.g.
            // `ESC ( B` (which `tput sgr0` writes).
            c if is_intermediate(c) => {
                for c in chars.by_ref() {
                    if !is_intermediate(c) {
                        break;
                    }
                }
            }
            // Other two-character sequences.
            _ => {}
        }
    }
    out
}

fn is_intermediate(c: char) -> bool {
    ('\u{20}'..='\u{2f}').contains(&c)
}

/// The body of an OSC, DCS, SOS, PM or APC string, read up to its
/// terminator: BEL, `ESC \` or the 8-bit ST.
fn string_body(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
    let mut body = String::new();
    while let Some(c) = chars.next() {
        if c == BEL || c == C1_ST {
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
    body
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
    fn links_nursery_would_not_open_keep_only_their_text() {
        for target in [
            "file:///Applications/Calculator.app",
            "javascript:alert(1)",
            "not a url",
        ] {
            let s = format!("a\x1b]8;;{target}\x1b\\b\x1b]8;;\x1b\\c");
            assert_eq!(runs(&s), vec![run("abc", None)], "{target}");
        }
    }

    #[test]
    fn whole_escape_sequences_are_dropped() {
        // nF (`tput sgr0`), a DCS string, and 8-bit CSI and OSC.
        assert_eq!(strip("\x1b(B\x1b[mok"), "ok");
        assert_eq!(strip("\x1bPq#0\x1b\\ok"), "ok");
        assert_eq!(strip("\x1b_app\x07ok"), "ok");
        assert_eq!(strip("\u{9b}31mok"), "ok");
        assert_eq!(strip("\u{9d}0;title\u{9c}ok"), "ok");
        assert_eq!(strip("\u{90}data\u{9c}ok"), "ok");
    }

    #[test]
    fn colors_and_other_escapes_are_dropped() {
        let s = "\x1b[1;38;5;208mwarn\x1b[0m \x1b]0;title\x07ok\x1b7\r";
        assert_eq!(runs(s), vec![run("warn ok", None)]);
        assert_eq!(strip("plain"), "plain");
        // A link with SGR inside stays one run.
        let s = "\x1b]8;;https://u.example\x1b\\\x1b[4ma\x1b[24mb\x1b]8;;\x1b\\";
        assert_eq!(runs(s), vec![run("ab", Some("https://u.example"))]);
    }
}
