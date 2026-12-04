//! The persistent list of *installed* plugins (issue #36).
//!
//! Loading a plugin with `!plugin load` is per-session; **installing** one with
//! `!plugin install` records its name in a small manifest so every subsequent
//! `scope` session auto-loads it at start-up. The manifest is a TOML file,
//! `installed.toml`, kept in the same directory scope stages loaded plugins
//! into (`<config_dir>/scope/plugins/`), next to the copied `.lua` files and the
//! bundled standard library.
//!
//! ```toml
//! plugins = ["analytics", "modem"]
//!
//! [sources]
//! modem = "/home/me/tests/modem.lua"
//! ```
//!
//! This is program-managed state (not the user-owned `config.toml`), so a
//! missing manifest is simply "nothing installed" and never an error. A
//! malformed manifest *is* reported, but the caller decides whether that is
//! fatal (at start-up it is logged and skipped so a corrupt file can't brick the
//! app; an explicit `!plugin install` surfaces it).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const MANIFEST_FILE: &str = "installed.toml";

/// The set of installed plugin names, persisted to `installed.toml`.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Installed {
    /// Installed plugin names (without the `.lua` extension), in install order.
    #[serde(default)]
    plugins: Vec<String>,
    /// The file each plugin was installed from, so that loading it at
    /// start-up and reloading it pick up the user's edits.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    sources: BTreeMap<String, PathBuf>,
}

impl Installed {
    /// The manifest path inside the plugins directory `dir`.
    fn path(dir: &Path) -> PathBuf {
        dir.join(MANIFEST_FILE)
    }

    /// Read the manifest from `dir`. A missing file yields an empty list; an
    /// unreadable or malformed file is an error.
    pub fn load(dir: &Path) -> Result<Installed, String> {
        let path = Self::path(dir);
        let contents = match std::fs::read_to_string(&path) {
            Ok(contents) => contents,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Installed::default());
            }
            Err(err) => {
                return Err(format!(
                    "Cannot read plugin manifest at {:?}: {}",
                    path, err
                ));
            }
        };

        toml::from_str(&contents)
            .map_err(|err| format!("Cannot parse plugin manifest at {:?}: {}", path, err))
    }

    /// The installed plugin names, in install order.
    pub fn names(&self) -> &[String] {
        &self.plugins
    }

    /// Whether `name` is already installed.
    pub fn contains(&self, name: &str) -> bool {
        self.plugins.iter().any(|p| p == name)
    }

    /// Record `name` as installed from `source`. Returns `true` if it was
    /// newly added, or `false` if it was already present (no duplicate is
    /// created; the source is updated).
    pub fn add(&mut self, name: &str, source: &Path) -> bool {
        self.sources.insert(name.to_string(), source.to_path_buf());
        if self.contains(name) {
            return false;
        }
        self.plugins.push(name.to_string());
        true
    }

    /// The file `name` was installed from, when the manifest recorded it.
    pub fn source(&self, name: &str) -> Option<&Path> {
        self.sources.get(name).map(PathBuf::as_path)
    }

    /// Remove `name` from the installed set. Returns `true` if it was present
    /// (and thus removed), or `false` if it wasn't installed.
    pub fn remove(&mut self, name: &str) -> bool {
        self.sources.remove(name);
        let before = self.plugins.len();
        self.plugins.retain(|p| p != name);
        self.plugins.len() != before
    }

    /// Persist the manifest to `dir`, creating the directory if needed.
    pub fn save(&self, dir: &Path) -> Result<(), String> {
        std::fs::create_dir_all(dir)
            .map_err(|err| format!("Cannot create plugins directory {:?}: {}", dir, err))?;
        let path = Self::path(dir);
        let contents = toml::to_string(self)
            .map_err(|err| format!("Cannot serialize plugin manifest: {}", err))?;
        std::fs::write(&path, contents)
            .map_err(|err| format!("Cannot write plugin manifest at {:?}: {}", path, err))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "scope-installed-test-{}-{}",
                std::process::id(),
                tag
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn missing_manifest_is_empty() {
        let tmp = TempDir::new("missing");
        let installed = Installed::load(tmp.path()).unwrap();
        assert!(installed.names().is_empty());
    }

    fn src(name: &str) -> PathBuf {
        PathBuf::from(format!("/home/me/{name}.lua"))
    }

    #[test]
    fn add_dedupes_and_reports_novelty() {
        let mut installed = Installed::default();
        assert!(installed.add("analytics", &src("analytics")));
        assert!(!installed.add("analytics", &src("analytics")));
        assert!(installed.add("modem", &src("modem")));
        assert_eq!(installed.names(), ["analytics", "modem"]);
    }

    #[test]
    fn remove_reports_presence_and_deletes() {
        let mut installed = Installed::default();
        installed.add("analytics", &src("analytics"));
        installed.add("modem", &src("modem"));
        assert!(installed.remove("analytics"));
        assert!(!installed.remove("analytics")); // already gone
        assert!(!installed.remove("never_there"));
        assert_eq!(installed.names(), ["modem"]);
        assert_eq!(installed.source("analytics"), None);
    }

    #[test]
    fn save_then_load_round_trips() {
        let tmp = TempDir::new("roundtrip");
        let mut installed = Installed::default();
        installed.add("analytics", &src("analytics"));
        installed.add("modem", &src("modem"));
        installed.save(tmp.path()).unwrap();

        let reloaded = Installed::load(tmp.path()).unwrap();
        assert_eq!(reloaded.names(), ["analytics", "modem"]);
        assert!(reloaded.contains("analytics"));
        assert!(!reloaded.contains("nope"));
        assert_eq!(reloaded.source("modem"), Some(src("modem").as_path()));
    }

    #[test]
    fn reinstalling_from_another_file_updates_the_source() {
        let mut installed = Installed::default();
        installed.add("modem", &src("modem"));
        installed.add("modem", &src("suites/modem"));
        assert_eq!(
            installed.source("modem"),
            Some(src("suites/modem").as_path())
        );
    }

    #[test]
    fn a_manifest_without_sources_still_loads() {
        let tmp = TempDir::new("no-sources");
        std::fs::write(Installed::path(tmp.path()), "plugins = [\"analytics\"]\n").unwrap();

        let installed = Installed::load(tmp.path()).unwrap();
        assert_eq!(installed.names(), ["analytics"]);
        assert_eq!(installed.source("analytics"), None);
    }

    #[test]
    fn save_creates_missing_directory() {
        let tmp = TempDir::new("mkdir");
        let nested = tmp.path().join("a").join("b");
        let mut installed = Installed::default();
        installed.add("analytics", &src("analytics"));
        installed.save(&nested).unwrap();
        assert_eq!(Installed::load(&nested).unwrap().names(), ["analytics"]);
    }

    #[test]
    fn malformed_manifest_is_error() {
        let tmp = TempDir::new("malformed");
        std::fs::write(Installed::path(tmp.path()), "plugins = not_a_list\n").unwrap();
        let err = Installed::load(tmp.path()).unwrap_err();
        assert!(err.contains("Cannot parse plugin manifest"), "{err}");
    }
}
