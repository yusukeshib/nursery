//! Loading the UI definition: built-in default or `~/.config/pi-deck/ui.json`,
//! keeping the last good definition when a reload fails, and writing the
//! load status to `~/.config/pi-deck/ui.status.json`.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use pi_deck_core::ui::{self, Definition, Issue};
use serde_json::{Value, json};

pub fn config_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join(".config").join("pi-deck")
}

pub fn default_definition_path() -> PathBuf {
    config_dir().join("ui.json")
}

pub fn status_path() -> PathBuf {
    config_dir().join("ui.status.json")
}

pub fn builtin() -> Definition {
    ui::check(ui::DEFAULT_DEFINITION)
        .definition
        .expect("the built-in definition is valid")
}

/// Tracks the definition file and the last good definition.
pub struct DefinitionStore {
    pub path: PathBuf,
    pub definition: Definition,
    /// Errors of the most recent load (empty when it succeeded).
    pub errors: Vec<Issue>,
    pub warnings: Vec<Issue>,
    /// `file` or `builtin`.
    pub source: &'static str,
    stamp: Option<(SystemTime, u64)>,
    write_status: bool,
}

fn stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.len()))
}

impl DefinitionStore {
    /// Loads `path` (or the built-in default when it does not exist).
    pub fn load(path: PathBuf, write_status: bool) -> Self {
        let mut s = Self {
            path,
            definition: builtin(),
            errors: Vec::new(),
            warnings: Vec::new(),
            source: "builtin",
            stamp: None,
            write_status,
        };
        s.reload();
        s
    }

    /// Reloads when the file changed. Returns true when anything changed.
    pub fn poll(&mut self) -> bool {
        if stamp(&self.path) == self.stamp {
            return false;
        }
        self.reload();
        true
    }

    pub fn reload(&mut self) {
        self.stamp = stamp(&self.path);
        match std::fs::read_to_string(&self.path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.definition = builtin();
                self.source = "builtin";
                self.errors.clear();
                self.warnings.clear();
            }
            Err(e) => {
                self.errors = vec![Issue {
                    severity: ui::Severity::Error,
                    pointer: String::new(),
                    message: format!("cannot read {}: {e}", self.path.display()),
                    expected: None,
                }];
            }
            Ok(text) => {
                let checked = ui::check(&text);
                self.warnings = checked
                    .issues
                    .iter()
                    .filter(|i| i.severity == ui::Severity::Warning)
                    .cloned()
                    .collect();
                self.errors = checked.errors().cloned().collect();
                if let Some(d) = checked.definition {
                    self.definition = d;
                    self.source = "file";
                }
            }
        }
        if self.write_status {
            self.write_status_file();
        }
    }

    pub fn status_json(&self) -> Value {
        json!({
            "status": if self.errors.is_empty() { "ok" } else { "error" },
            "path": self.path.display().to_string(),
            "in_use": self.source,
            "errors": self.errors,
            "warnings": self.warnings,
            "updated_at_unix_ms": SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
        })
    }

    fn write_status_file(&self) {
        let path = status_path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let text = serde_json::to_string_pretty(&self.status_json()).unwrap_or_default();
        if let Err(e) = std::fs::write(&path, text + "\n") {
            eprintln!("pi-deck: cannot write {}: {e}", path.display());
        }
    }
}
