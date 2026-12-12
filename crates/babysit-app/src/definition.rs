//! Loading the UI definition: built-in default or `~/.config/babysit-app/ui.json`
//! (or `--ui FILE`), keeping the last good definition when a reload fails,
//! and writing the load status next to the file (`ui.status.json`).

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use babysit_app_core::ui::{self, Definition, Issue};
use serde_json::{Value, json};

/// `~/.config/babysit-app`; on iOS, where the app's sandbox has no
/// `.config`, its `Library/Application Support/babysit-app`.
pub fn config_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    if cfg!(target_os = "ios") {
        home.join("Library/Application Support/babysit-app")
    } else {
        home.join(".config").join("babysit-app")
    }
}

pub fn default_definition_path() -> PathBuf {
    config_dir().join("ui.json")
}

/// Where the load status of the definition file `path` is written: next
/// to it, named after it (`ui.json`: `ui.status.json`), so two app
/// windows on different files do not overwrite each other's status.
pub fn status_path_for(path: &Path) -> PathBuf {
    let mut name = path.file_stem().unwrap_or_default().to_os_string();
    name.push(".status.json");
    path.with_file_name(name)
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

    /// Where this definition's load status is written.
    pub fn status_path(&self) -> PathBuf {
        status_path_for(&self.path)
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
        let path = self.status_path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let text = serde_json::to_string_pretty(&self.status_json()).unwrap_or_default();
        if let Err(e) = std::fs::write(&path, text + "\n") {
            eprintln!("babysit-app: cannot write {}: {e}", path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::status_path_for;

    #[test]
    fn the_status_file_is_named_after_the_definition() {
        assert_eq!(
            status_path_for(Path::new("/home/u/.config/babysit-app/ui.json")),
            PathBuf::from("/home/u/.config/babysit-app/ui.status.json")
        );
        assert_eq!(
            status_path_for(Path::new("/tmp/other.json")),
            PathBuf::from("/tmp/other.status.json")
        );
        assert_eq!(
            status_path_for(Path::new("layouts/compact")),
            PathBuf::from("layouts/compact.status.json")
        );
    }
}
