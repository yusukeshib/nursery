//! The main window's position, size and state (`~/.config/nursery/window.json`).
//!
//! The app owns this file; the engine owns `state.json`. Keeping them apart
//! means the two never overwrite each other's writes.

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

/// Saved bounds in logical pixels; for `maximized` and `fullscreen` they
/// are the bounds to restore to.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Saved {
    mode: Mode,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

pub fn path() -> PathBuf {
    crate::definition::config_dir().join("window.json")
}

/// The saved window bounds, when they exist, are valid and still overlap a
/// connected display.
pub fn load(path: &Path, cx: &App) -> Option<WindowBounds> {
    let saved: Saved = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    if !(saved.width >= 1. && saved.height >= 1.) {
        return None;
    }
    let bounds = Bounds::new(
        point(px(saved.x), px(saved.y)),
        size(px(saved.width), px(saved.height)),
    );
    if !cx.displays().iter().any(|d| d.bounds().intersects(&bounds)) {
        return None;
    }
    Some(match saved.mode {
        Mode::Windowed => WindowBounds::Windowed(bounds),
        Mode::Maximized => WindowBounds::Maximized(bounds),
        Mode::Fullscreen => WindowBounds::Fullscreen(bounds),
    })
}

/// Saves `bounds`. Errors are logged: losing the window position is not
/// worth interrupting the user for.
pub fn save(path: &Path, bounds: WindowBounds) {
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
