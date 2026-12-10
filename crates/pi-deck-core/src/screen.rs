//! The rendered terminal screen of a session (`babysit screenshot --format
//! json`), as text lines for the Screen view of plain processes.
//!
//! babysit 0.20.0 prints `{format, cols, rows, cursor: {row, col, hidden},
//! alternate_screen, screen_seq, screen_hash, cells: [{row, col, char, ...}]}`.
//! Only cells with text are listed; a wide character's continuation cell has
//! an empty `char`. Colors and attributes are ignored here.

use anyhow::{Context as _, Result, anyhow};
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq)]
pub struct Screen {
    pub cols: usize,
    pub rows: usize,
    /// One string per screen row, trailing spaces removed.
    pub lines: Vec<String>,
    /// Bumps on every output chunk.
    pub seq: Option<u64>,
    /// Changes only when the on-screen text changes.
    pub hash: Option<String>,
    pub cursor: Option<(usize, usize)>,
    pub alternate: bool,
}

/// Largest grid accepted (a corrupt size must not allocate gigabytes).
const MAX_CELLS: usize = 1 << 20;

/// Parses `babysit screenshot --format json`.
pub fn parse_screenshot(json: &[u8]) -> Result<Screen> {
    let v: Value = serde_json::from_slice(json).context("screenshot JSON")?;
    let num = |k: &str| v.get(k).and_then(Value::as_u64).map(|n| n as usize);
    let cells = v
        .get("cells")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("screenshot without cells"))?;
    let mut cols = num("cols").unwrap_or(0);
    let mut rows = num("rows").unwrap_or(0);
    let placed: Vec<(usize, usize, &str)> = cells
        .iter()
        .filter_map(|c| {
            let row = c.get("row")?.as_u64()? as usize;
            let col = c.get("col")?.as_u64()? as usize;
            let ch = c.get("char")?.as_str()?;
            Some((row, col, ch))
        })
        .collect();
    for (row, col, _) in &placed {
        rows = rows.max(row + 1);
        cols = cols.max(col + 1);
    }
    if rows.saturating_mul(cols) > MAX_CELLS {
        return Err(anyhow!("screenshot too large: {cols}x{rows}"));
    }
    // `None` marks a wide character's continuation cell.
    let mut grid: Vec<Vec<Option<&str>>> = vec![vec![Some(" "); cols]; rows];
    for (row, col, ch) in placed {
        grid[row][col] = if ch.is_empty() { None } else { Some(ch) };
    }
    let lines = grid
        .iter()
        .map(|r| {
            r.iter()
                .flatten()
                .copied()
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect();
    let cursor = v.get("cursor").and_then(|c| {
        Some((
            c.get("row")?.as_u64()? as usize,
            c.get("col")?.as_u64()? as usize,
        ))
    });
    Ok(Screen {
        cols,
        rows,
        lines,
        seq: v.get("screen_seq").and_then(Value::as_u64),
        hash: v
            .get("screen_hash")
            .and_then(Value::as_str)
            .map(str::to_owned),
        cursor,
        alternate: v
            .get("alternate_screen")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

impl Screen {
    /// The screen text without trailing blank rows.
    pub fn text(&self) -> String {
        let end = self
            .lines
            .iter()
            .rposition(|l| !l.is_empty())
            .map_or(0, |i| i + 1);
        self.lines[..end].join("\n")
    }

    /// `$.screen` for bindings (without the view's own fields).
    pub fn to_value(&self) -> Value {
        json!({
            "text": self.text(),
            "cols": self.cols,
            "rows": self.rows,
            "seq": self.seq,
            "hash": self.hash,
            "alternate": self.alternate,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_lines_from_cells() {
        let s = parse_screenshot(
            br#"{"format":"json","cols":6,"rows":4,"alternate_screen":false,
            "cursor":{"row":2,"col":0,"hidden":false},"screen_seq":7,"screen_hash":"ab",
            "cells":[{"char":"h","col":0,"row":0},{"char":"i","col":1,"row":0},
                     {"char":"\u754c","col":2,"row":1,"fg":"red"},{"char":"","col":3,"row":1},
                     {"char":"x","col":4,"row":1}]}"#,
        )
        .unwrap();
        assert_eq!((s.cols, s.rows), (6, 4));
        assert_eq!(s.lines, ["hi", "  \u{754c}x", "", ""]);
        assert_eq!(s.text(), "hi\n  \u{754c}x");
        assert_eq!(s.seq, Some(7));
        assert_eq!(s.hash.as_deref(), Some("ab"));
        assert_eq!(s.cursor, Some((2, 0)));
        assert_eq!(s.to_value()["text"], "hi\n  \u{754c}x");
    }

    #[test]
    fn rejects_non_screens() {
        assert!(parse_screenshot(b"{}").is_err());
        assert!(parse_screenshot(b"nope").is_err());
        let huge = br#"{"cells":[{"char":"x","col":100000,"row":100000}]}"#;
        assert!(parse_screenshot(huge).is_err());
    }
}
