//! Runtime path discovery for Otzaria's data, mirroring `lib/core/app_paths.dart`
//! but with an explicit precedence and NO Hive reading (Hive is a fragile,
//! unnecessary dependency). Precedence, highest first:
//!   1. explicit flags:  --db / --index / --lexical-db / --dictionaries-dir
//!   2. env vars:        OTZARIA_DB / OTZARIA_INDEX / OTZARIA_LEXICAL_DB / OTZARIA_DICTIONARIES_DIR
//!   3. --data-dir / OTZARIA_DATA_DIR  (two supported layouts, see below)
//!   4. Windows app-recorded database directory, then per-OS defaults (see below).
//!
//! Per-OS data roots, per-user install first, then system-wide install:
//! - Windows: `%APPDATA%\otzaria`, then `%ProgramData%\otzaria`
//! - macOS: `~/Library/Application Support/otzaria`, then `/Library/Application Support/otzaria`
//! - Linux: `$XDG_DATA_HOME/otzaria` (`~/.local/share/otzaria`), then `/var/lib/otzaria`
//!
//! Inside a root the library is `books/seforim.db` and the index `index/` (db and index
//! are resolved INDEPENDENTLY — the app keeps the index next to the library folder, or
//! under the data root for older installs).
//!
//! `--data-dir <root>` supports two layouts, auto-detected by what exists:
//!   * download root:      `<root>/otzaria/seforim.db` + `<root>/index`
//!   * library dir itself: `<root>/seforim.db` + `<root>/index` (adjacent)
//!
//! `lexical.db` sits next to `seforim.db` (as in the app). The advanced-search
//! dictionaries (`dictionary.json`, `search_acronyms.json` / `Acronyms.json`) are
//! read from the folder named by 1 or 2; with an index of the previous engine also from
//! `<data root>/dictionaries`, where the app wrote them up to 0.9.98.3; else from the
//! copies built in.

use anyhow::{bail, Result};
use std::path::{Path, PathBuf};

/// Overrides collected from CLI flags and env vars, before resolution.
#[derive(Debug, Default, Clone)]
pub struct PathArgs {
    pub db: Option<PathBuf>,
    pub index: Option<PathBuf>,
    pub lexical_db: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub dictionaries_dir: Option<PathBuf>,
    /// `--snapshot`: open the DB with `immutable=1` (closed snapshot, ignores WAL).
    /// Off by default so live WAL writes by the app are read consistently.
    pub snapshot: bool,
}

/// Resolved, existence-checked paths the server runs against.
#[derive(Debug, Clone)]
pub struct Paths {
    pub db: PathBuf,
    pub index: Option<PathBuf>,
    pub lexical_db: Option<PathBuf>,
    /// Folder holding `dictionary.json` / `search_acronyms.json` (advanced-search lexicons).
    pub dictionaries_dir: Option<PathBuf>,
    /// The user named that folder: it was not found beside the library.
    pub dictionaries_named: bool,
    pub snapshot: bool,
}

impl PathArgs {
    /// Fold env vars in, without overriding values already set from flags.
    pub fn with_env(mut self) -> Self {
        fn env_path(key: &str) -> Option<PathBuf> {
            std::env::var_os(key).map(PathBuf::from)
        }
        self.db = self.db.or_else(|| env_path("OTZARIA_DB"));
        self.index = self.index.or_else(|| env_path("OTZARIA_INDEX"));
        self.lexical_db = self.lexical_db.or_else(|| env_path("OTZARIA_LEXICAL_DB"));
        self.data_dir = self.data_dir.or_else(|| env_path("OTZARIA_DATA_DIR"));
        self.dictionaries_dir = self
            .dictionaries_dir
            .or_else(|| env_path("OTZARIA_DICTIONARIES_DIR"));
        self
    }

    pub fn resolve(self) -> Result<Paths> {
        self.resolve_with_roots(&os_data_roots())
    }

    fn resolve_with_roots(self, roots: &[PathBuf]) -> Result<Paths> {
        let dd = self.data_dir.as_deref();

        // --- seforim.db (required) ---
        let db = if let Some(p) = self.db {
            if !p.is_file() {
                bail!(
                    "seforim.db not found at --db/OTZARIA_DB path: {}",
                    p.display()
                );
            }
            p
        } else {
            let mut candidates: Vec<PathBuf> = Vec::new();
            if let Some(d) = dd {
                candidates.push(d.join("otzaria").join("seforim.db")); // download-root layout
                candidates.push(d.join("seforim.db")); // library-dir layout
            }
            first_file(&candidates)
                .or_else(|| roots.iter().find_map(|r| recorded_database(r)))
                .or_else(|| {
                    for r in roots {
                        candidates.push(r.join("books").join("seforim.db"));
                        candidates.push(r.join("books").join("אוצריא").join("seforim.db"));
                        candidates.push(r.join("seforim.db"));
                    }
                    first_file(&candidates)
                })
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "could not locate seforim.db. Pass --db <path> or --data-dir <otzaria root>. \
                         Tried: {}",
                        display_list(&candidates)
                    )
                })?
        };

        // --- Tantivy index dir (optional) ---
        // An explicit --index that isn't a real index is a hard error; an
        // auto-detected miss is simply "no index" (index-backed tools disabled).
        let index = if let Some(p) = self.index {
            if !is_index_dir(&p) {
                bail!(
                    "--index/OTZARIA_INDEX is not a Tantivy index (no meta.json or \
                     library/meta.json): {}",
                    p.display()
                );
            }
            Some(p)
        } else {
            let mut candidates: Vec<PathBuf> = Vec::new();
            if let Some(d) = dd {
                candidates.push(d.join("index"));
                candidates.push(d.join("otzaria").join("index"));
            }
            if let Some(parent) = db.parent() {
                candidates.push(parent.join("index"));
                if let Some(gp) = parent.parent() {
                    candidates.push(gp.join("index"));
                }
            }
            for r in roots {
                candidates.push(r.join("index"));
            }
            first_index_dir(&candidates)
        };

        // --- lexical.db (optional, only affects fuzzy morphology) ---
        let lexical_db = self.lexical_db.or_else(|| {
            let mut candidates: Vec<PathBuf> = Vec::new();
            if let Some(d) = dd {
                candidates.push(d.join("otzaria").join("lexical.db"));
                candidates.push(d.join("lexical.db"));
            }
            if let Some(parent) = db.parent() {
                candidates.push(parent.join("lexical.db"));
            }
            first_file(&candidates)
        });

        // --- advanced-search dictionaries (optional) ---
        let dictionaries_named = self.dictionaries_dir.is_some();
        let dictionaries_dir = self.dictionaries_dir.or_else(|| {
            let mut candidates: Vec<PathBuf> = Vec::new();
            if let Some(d) = dd {
                candidates.push(d.join("dictionaries"));
            }
            if let Some(parent) = db.parent() {
                candidates.push(parent.join("dictionaries"));
                if let Some(gp) = parent.parent() {
                    candidates.push(gp.join("dictionaries"));
                }
            }
            for r in roots {
                candidates.push(r.join("dictionaries"));
            }
            candidates.into_iter().find(|p| {
                ["dictionary.json", "search_acronyms.json", "Acronyms.json"]
                    .iter()
                    .any(|name| p.join(name).is_file())
            })
        });

        Ok(Paths {
            db,
            index,
            lexical_db,
            dictionaries_dir,
            dictionaries_named,
            snapshot: self.snapshot,
        })
    }
}

/// Otzaria on Windows writes the effective DB directory, including any library
/// subfolder, as UTF-8 with a BOM for its installer.
fn recorded_database(root: &Path) -> Option<PathBuf> {
    let record = std::fs::read_to_string(root.join("library_database_path.txt")).ok()?;
    let dir = Path::new(
        record
            .trim_start_matches('\u{feff}')
            .trim_end_matches(['\r', '\n']),
    );
    if !dir.is_absolute() {
        return None;
    }
    let db = dir.join("seforim.db");
    db.is_file().then_some(db)
}

fn first_file(candidates: &[PathBuf]) -> Option<PathBuf> {
    candidates.iter().find(|p| p.is_file()).cloned()
}

/// The app's index folder: `library/` in it holds the index of its current engine, or the
/// folder is itself an index of the previous one.
fn is_index_dir(dir: &Path) -> bool {
    crate::seforim::is_index(dir) || dir.join("meta.json").is_file()
}

fn first_index_dir(candidates: &[PathBuf]) -> Option<PathBuf> {
    candidates.iter().find(|p| is_index_dir(p)).cloned()
}

fn display_list(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Per-OS Otzaria data roots: the per-user root first, then the system-wide one.
fn os_data_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    #[cfg(target_os = "macos")]
    {
        if let Some(h) = std::env::var_os("HOME") {
            roots.push(
                PathBuf::from(h)
                    .join("Library")
                    .join("Application Support")
                    .join("otzaria"),
            );
        }
        roots.push(PathBuf::from("/Library/Application Support/otzaria"));
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(a) = std::env::var_os("APPDATA") {
            roots.push(PathBuf::from(a).join("otzaria"));
        }
        let pd = std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
        roots.push(pd.join("otzaria"));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(d) = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share"))
            })
        {
            roots.push(d.join("otzaria"));
        }
        roots.push(PathBuf::from("/var/lib/otzaria"));
    }
    roots
}

#[cfg(test)]
mod tests {
    use super::PathArgs;

    #[test]
    fn data_dir_download_layout_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("otzaria")).unwrap();
        std::fs::write(root.join("otzaria").join("seforim.db"), b"").unwrap();
        std::fs::write(root.join("otzaria").join("lexical.db"), b"").unwrap();
        std::fs::create_dir_all(root.join("index")).unwrap();
        std::fs::write(root.join("index").join("meta.json"), b"{}").unwrap();
        std::fs::create_dir_all(root.join("dictionaries")).unwrap();
        std::fs::write(
            root.join("dictionaries").join("search_acronyms.json"),
            b"{}",
        )
        .unwrap();

        let paths = PathArgs {
            data_dir: Some(root.to_path_buf()),
            ..PathArgs::default()
        }
        .resolve()
        .unwrap();
        assert_eq!(paths.db, root.join("otzaria").join("seforim.db"));
        assert_eq!(paths.index.as_deref(), Some(root.join("index").as_path()));
        assert_eq!(
            paths.lexical_db.as_deref(),
            Some(root.join("otzaria").join("lexical.db").as_path())
        );
        assert_eq!(
            paths.dictionaries_dir.as_deref(),
            Some(root.join("dictionaries").as_path())
        );
    }

    #[test]
    fn recorded_library_wins_over_old_default_and_keeps_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        let old_db = profile.join("books").join("seforim.db");
        std::fs::create_dir_all(old_db.parent().unwrap()).unwrap();
        std::fs::write(&old_db, b"").unwrap();
        let moved_root = dir.path().join("ספרייה חדשה");
        let moved_library = moved_root.join("books");
        let moved_db = moved_library.join("seforim.db");
        let index = moved_root.join("index");
        std::fs::create_dir_all(&moved_library).unwrap();
        std::fs::write(&moved_db, b"").unwrap();
        std::fs::create_dir_all(&index).unwrap();
        std::fs::write(index.join("meta.json"), b"{}").unwrap();
        let old_index = profile.join("index");
        std::fs::create_dir_all(&old_index).unwrap();
        std::fs::write(old_index.join("meta.json"), b"{}").unwrap();
        let lexical_db = moved_library.join("lexical.db");
        std::fs::write(&lexical_db, b"").unwrap();
        let record = profile.join("library_database_path.txt");
        let roots = [profile.clone()];
        std::fs::write(&record, format!("\u{feff}{}\r\n", moved_library.display())).unwrap();

        let paths = PathArgs::default().resolve_with_roots(&roots).unwrap();
        assert_eq!(paths.db, moved_db);
        assert_eq!(paths.index, Some(index));
        assert_eq!(paths.lexical_db, Some(lexical_db));

        let explicit = PathArgs {
            db: Some(old_db.clone()),
            ..PathArgs::default()
        };
        assert_eq!(explicit.resolve_with_roots(&roots).unwrap().db, old_db);

        let download = dir.path().join("download");
        std::fs::create_dir_all(&download).unwrap();
        let download_db = download.join("seforim.db");
        std::fs::write(&download_db, b"").unwrap();
        let explicit = PathArgs {
            data_dir: Some(download),
            ..PathArgs::default()
        };
        assert_eq!(explicit.resolve_with_roots(&roots).unwrap().db, download_db);

        for invalid in [
            b"books".to_vec(),
            dir.path()
                .join("missing")
                .display()
                .to_string()
                .into_bytes(),
            vec![0xff],
        ] {
            std::fs::write(&record, invalid).unwrap();
            assert_eq!(
                PathArgs::default().resolve_with_roots(&roots).unwrap().db,
                old_db
            );
        }
    }

    #[test]
    fn explicit_index_must_be_a_tantivy_index() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("seforim.db");
        std::fs::write(&db, b"").unwrap();
        let err = PathArgs {
            db: Some(db),
            index: Some(dir.path().join("nope")),
            ..PathArgs::default()
        }
        .resolve();
        assert!(err.is_err());
    }
}
