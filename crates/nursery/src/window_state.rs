//! The main window's position, size and state (`~/.config/nursery/window.json`):
//! its bounds, the widths of `resizable` containers and the text size.
//!
//! The app owns this file; the engine owns `state.json`. Keeping them apart
//! means the two never overwrite each other's writes.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use gpui_kit::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Windowed,
    Maximized,
    Fullscreen,
}

/// The file. Bounds are in logical pixels; for `maximized` and `fullscreen`
/// they are the bounds to restore to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Saved {
    mode: Mode,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    /// Widths of `resizable` containers by node id (missing in files written
    /// before containers were resizable).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    widths: BTreeMap<String, f32>,
    /// The body text size in points (⌘+ / ⌘-), when not the default
    /// (missing in files written before the text size could change).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text_size: Option<f32>,
}

/// What the window starts with.
#[derive(Debug, Default)]
pub struct Loaded {
    /// The saved bounds, when they are valid and still overlap a connected
    /// display.
    pub bounds: Option<WindowBounds>,
    /// Saved widths of `resizable` containers by node id (the view clamps
    /// them to each node's limits).
    pub widths: HashMap<String, f32>,
    /// The saved text size (the view clamps it to the sizes there are).
    pub text_size: Option<f32>,
}

pub fn path() -> PathBuf {
    crate::definition::config_dir().join("window.json")
}

fn read(path: &Path) -> Option<Saved> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

/// The saved state; defaults when the file is missing or unreadable.
pub fn load(path: &Path, cx: &App) -> Loaded {
    let Some(saved) = read(path) else {
        return Loaded::default();
    };
    Loaded {
        bounds: bounds(&saved).filter(|b| {
            cx.displays()
                .iter()
                .any(|d| d.bounds().intersects(&b.get_bounds()))
        }),
        widths: widths(&saved),
        text_size: text_size(&saved),
    }
}

fn text_size(saved: &Saved) -> Option<f32> {
    saved.text_size.filter(|s| s.is_finite() && *s > 0.)
}

fn bounds(saved: &Saved) -> Option<WindowBounds> {
    if !(saved.width >= 1. && saved.height >= 1.) {
        return None;
    }
    let bounds = Bounds::new(
        point(px(saved.x), px(saved.y)),
        size(px(saved.width), px(saved.height)),
    );
    Some(match saved.mode {
        Mode::Windowed => WindowBounds::Windowed(bounds),
        Mode::Maximized => WindowBounds::Maximized(bounds),
        Mode::Fullscreen => WindowBounds::Fullscreen(bounds),
    })
}

fn widths(saved: &Saved) -> HashMap<String, f32> {
    saved
        .widths
        .iter()
        .filter(|(_, w)| w.is_finite() && **w > 0.)
        .map(|(k, w)| (k.clone(), *w))
        .collect()
}

/// Saves `bounds`, `widths` and `text_size` (`None`: the default). Errors
/// are logged: losing the window position is not worth interrupting the
/// user for.
pub fn save(
    path: &Path,
    bounds: WindowBounds,
    widths: &HashMap<String, f32>,
    text_size: Option<f32>,
) {
    let (mode, b) = match bounds {
        WindowBounds::Windowed(b) => (Mode::Windowed, b),
        WindowBounds::Maximized(b) => (Mode::Maximized, b),
        WindowBounds::Fullscreen(b) => (Mode::Fullscreen, b),
    };
    let saved = Saved {
        mode,
        x: f32::from(b.origin.x),
        y: f32::from(b.origin.y),
        width: f32::from(b.size.width),
        height: f32::from(b.size.height),
        widths: widths.iter().map(|(k, w)| (k.clone(), *w)).collect(),
        text_size,
    };
    let json = serde_json::to_string_pretty(&saved).expect("serializable") + "\n";
    let result = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(path, json));
    if let Err(e) = result {
        eprintln!("nursery: cannot save {}: {e}", path.display());
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI's `test` attribute would replace the standard one.
    use std::collections::HashMap;
    use std::path::PathBuf;

    use gpui_kit::{Bounds, WindowBounds, point, px, size};

    use super::{Saved, bounds, read, save, text_size};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nursery-window-state-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("window.json")
    }

    #[test]
    fn round_trip_with_widths() {
        let path = scratch("widths");
        let b = Bounds::new(point(px(10.), px(20.)), size(px(1200.), px(800.)));
        let widths = HashMap::from([("sidebar".to_owned(), 320.)]);
        save(&path, WindowBounds::Maximized(b), &widths, Some(16.));
        let saved = read(&path).expect("readable");
        assert_eq!(bounds(&saved), Some(WindowBounds::Maximized(b)));
        assert_eq!(super::widths(&saved), widths);
        assert_eq!(text_size(&saved), Some(16.));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn round_trip_without_widths() {
        let path = scratch("none");
        let b = Bounds::new(point(px(0.), px(0.)), size(px(900.), px(600.)));
        save(&path, WindowBounds::Windowed(b), &HashMap::new(), None);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("widths"), "{text}");
        assert!(!text.contains("text_size"), "{text}");
        let saved = read(&path).expect("readable");
        assert_eq!(bounds(&saved), Some(WindowBounds::Windowed(b)));
        assert!(super::widths(&saved).is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// Files written before containers were resizable still load.
    #[test]
    fn old_file_without_widths_loads() {
        let saved: Saved = serde_json::from_str(
            r#"{"mode": "windowed", "x": 5.0, "y": 6.0, "width": 1000.0, "height": 700.0}"#,
        )
        .unwrap();
        assert_eq!(
            bounds(&saved),
            Some(WindowBounds::Windowed(Bounds::new(
                point(px(5.), px(6.)),
                size(px(1000.), px(700.))
            )))
        );
        assert!(super::widths(&saved).is_empty());
        assert_eq!(text_size(&saved), None);
    }

    #[test]
    fn invalid_text_size_is_dropped() {
        let saved: Saved = serde_json::from_str(
            r#"{"mode": "windowed", "x": 0, "y": 0, "width": 1000, "height": 700,
                "text_size": -3}"#,
        )
        .unwrap();
        assert_eq!(text_size(&saved), None);
    }

    #[test]
    fn invalid_widths_are_dropped() {
        let saved: Saved = serde_json::from_str(
            r#"{"mode": "windowed", "x": 0, "y": 0, "width": 1000, "height": 700,
                "widths": {"sidebar": 300, "bad": -4, "zero": 0}}"#,
        )
        .unwrap();
        assert_eq!(
            super::widths(&saved),
            HashMap::from([("sidebar".to_owned(), 300.)])
        );
    }
}
