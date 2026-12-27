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
//! read from the folder named by 1 or 2, else from the copies built in.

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
    /// Folder the user named for `dictionary.json` / `search_acronyms.json`
    /// (advanced-search lexicons).
    pub dictionaries_dir: Option<PathBuf>,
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
            candidates.extend(
                roots
                    .iter()
                    .filter_map(|r| recorded_library(r))
                    .filter(|db| db.is_file()),
            );
            for r in roots {
                let books = r.join("books");
                for library in [&books, &books.join("אוצריא"), r] {
                    candidates.push(library.join("seforim.db"));
                }
            }
            match first_file(&candidates) {
                Some(p) => p,
                None => bail!(
                    "could not locate seforim.db. Pass --db <path> or --data-dir <otzaria root>. \
                     Tried: {}",
                    display_list(&candidates)
                ),
            }
        };

        // --- search index dir (optional) ---
        // An explicit --index that isn't a real index is a hard error; an
        // auto-detected miss is simply "no index" (index-backed tools disabled).
        let index = if let Some(p) = self.index {
            if !is_index_dir(&p) {
                bail!(
                    "--index/OTZARIA_INDEX is not an Otzaria search index (no \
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
            let in_roots: Vec<(Option<bool>, PathBuf)> = roots
                .iter()
                .map(|r| (owns_library(r, &db), r.join("index")))
                .collect();
            let of = |owned| in_roots.iter().filter(move |(o, _)| *o == owned);
            for db in [db.clone(), real_path(&db)] {
                let beside = db.ancestors().skip(1).take(2).map(|d| d.join("index"));
                candidates.extend(beside.filter(|p| {
                    of(Some(false)).all(|(_, other)| real_path(other) != real_path(p))
                }));
            }
            // The app keeps the index beside the library folder or in its own data root. One
            // that an older app left counts only when neither holds a current one.
            let own = of(Some(true)).map(|(_, p)| p);
            let this_library: Vec<&PathBuf> = candidates.iter().chain(own).collect();
            let current = this_library.iter().find(|p| crate::seforim::is_index(p));
            let older = this_library.iter().find(|p| is_index_dir(p));
            let unknown = of(None).map(|(_, p)| p).find(|p| is_index_dir(p));
            current.or(older).copied().or(unknown).cloned()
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

        Ok(Paths {
            db,
            index,
            lexical_db,
            dictionaries_dir: self.dictionaries_dir,
            snapshot: self.snapshot,
        })
    }
}

/// Otzaria on Windows writes the effective DB directory, including any library
/// subfolder, as UTF-8 with a BOM for its installer.
fn recorded_library(root: &Path) -> Option<PathBuf> {
    let record = std::fs::read_to_string(root.join("library_database_path.txt")).ok()?;
    let dir = Path::new(
        record
            .trim_start_matches('\u{feff}')
            .trim_end_matches(['\r', '\n']),
    );
    dir.is_absolute().then(|| dir.join("seforim.db"))
}

/// Whether the app whose data is in `root` uses the library `db`; `None` when it recorded
/// no library and this one is not in its root.
fn owns_library(root: &Path, db: &Path) -> Option<bool> {
    match recorded_library(root) {
        Some(recorded) => Some(real_path(&recorded) == real_path(db)),
        None => real_path(db).starts_with(real_path(root)).then_some(true),
    }
}

fn real_path(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

fn first_file(candidates: &[PathBuf]) -> Option<PathBuf> {
    candidates.iter().find(|p| p.is_file()).cloned()
}

/// The app's index folder, also one an older app left: opening that says what to update.
fn is_index_dir(dir: &Path) -> bool {
    crate::seforim::is_index(dir) || crate::seforim::is_older_index(dir)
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

    fn make_index(dir: &std::path::Path) {
        std::fs::create_dir_all(dir.join("library")).unwrap();
        std::fs::write(dir.join("library").join("meta.json"), b"{}").unwrap();
    }

    #[test]
    fn data_dir_download_layout_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("otzaria")).unwrap();
        std::fs::write(root.join("otzaria").join("seforim.db"), b"").unwrap();
        std::fs::write(root.join("otzaria").join("lexical.db"), b"").unwrap();
        make_index(&root.join("index"));
        // Lists an older app left are not read.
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
        assert_eq!(paths.dictionaries_dir, None);
    }

    #[test]
    fn an_older_index_is_not_replaced_by_one_of_another_install() {
        let dir = tempfile::tempdir().unwrap();
        let make_older = |index: std::path::PathBuf| {
            std::fs::create_dir_all(&index).unwrap();
            std::fs::write(index.join("meta.json"), b"{}").unwrap();
            index
        };
        let make_library = |library: std::path::PathBuf| {
            std::fs::create_dir_all(&library).unwrap();
            std::fs::write(library.join("seforim.db"), b"").unwrap();
            library
        };
        let shared = dir.path().join("shared");
        make_library(shared.join("books"));
        make_index(&shared.join("index"));
        let roots = [shared.clone()];

        let named = dir.path().join("named");
        let library = make_library(named.join("otzaria"));
        let older = make_older(named.join("index"));
        let by_data_dir = PathArgs {
            data_dir: Some(named),
            ..PathArgs::default()
        };
        let by_db = PathArgs {
            db: Some(library.join("seforim.db")),
            ..PathArgs::default()
        };
        for args in [by_data_dir, by_db] {
            let paths = args.resolve_with_roots(&roots).unwrap();
            assert_eq!(paths.db, library.join("seforim.db"));
            assert_eq!(paths.index.as_ref(), Some(&older));
        }

        let profile = dir.path().join("profile");
        let nested = make_library(profile.join("books").join("אוצריא"));
        let older = make_older(profile.join("index"));
        let roots = [profile, shared];
        let paths = PathArgs::default().resolve_with_roots(&roots).unwrap();
        assert_eq!(paths.db, nested.join("seforim.db"));
        assert_eq!(paths.index, Some(older));
    }

    #[test]
    fn the_index_beside_the_library_folder_wins_over_an_older_one_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("books");
        std::fs::create_dir_all(library.join("index")).unwrap();
        std::fs::write(library.join("index").join("meta.json"), b"{}").unwrap();
        std::fs::write(library.join("seforim.db"), b"").unwrap();
        let index_of = || {
            let args = PathArgs {
                db: Some(library.join("seforim.db")),
                ..PathArgs::default()
            };
            args.resolve_with_roots(&[]).unwrap().index
        };
        assert_eq!(index_of(), Some(library.join("index")));

        make_index(&dir.path().join("index"));
        assert_eq!(index_of(), Some(dir.path().join("index")));
    }

    #[test]
    fn a_moved_library_uses_the_current_index_of_its_data_root() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        make_index(&profile.join("index"));
        let library = dir.path().join("moved").join("books");
        std::fs::create_dir_all(&library).unwrap();
        std::fs::write(library.join("seforim.db"), b"").unwrap();
        let left = dir.path().join("moved").join("index");
        std::fs::create_dir_all(&left).unwrap();
        std::fs::write(left.join("meta.json"), b"{}").unwrap();
        std::fs::write(
            profile.join("library_database_path.txt"),
            library.display().to_string(),
        )
        .unwrap();

        let roots = [profile.clone()];
        let paths = PathArgs::default().resolve_with_roots(&roots).unwrap();
        assert_eq!(paths.db, library.join("seforim.db"));
        assert_eq!(paths.index, Some(profile.join("index")));
    }

    #[test]
    fn an_index_belongs_to_the_library_that_its_app_uses() {
        let dir = tempfile::tempdir().unwrap();
        let make_library = |library: std::path::PathBuf| {
            std::fs::create_dir_all(&library).unwrap();
            let db = library.join("seforim.db");
            std::fs::write(&db, b"").unwrap();
            db
        };
        let profile = dir.path().join("profile");
        make_index(&profile.join("index"));
        let used = make_library(dir.path().join("used").join("books"));
        let other = make_library(dir.path().join("other").join("books"));
        let left = make_library(profile.join("books"));
        let older = dir.path().join("used").join("index");
        std::fs::create_dir_all(&older).unwrap();
        std::fs::write(older.join("meta.json"), b"{}").unwrap();
        let roots = [profile.clone()];
        let index_of = |db: &std::path::PathBuf| {
            let args = PathArgs {
                db: Some(db.clone()),
                ..PathArgs::default()
            };
            args.resolve_with_roots(&roots).unwrap().index
        };

        // An app that recorded no library may keep there the index of any of them.
        let in_root = Some(profile.join("index"));
        assert_eq!(index_of(&other), in_root);
        assert_eq!(index_of(&left), in_root);
        assert_eq!(index_of(&used), Some(older));

        let record = used.parent().unwrap().display().to_string();
        std::fs::write(profile.join("library_database_path.txt"), record).unwrap();
        assert_eq!(index_of(&used), in_root);
        assert_eq!(index_of(&other), None);
        assert_eq!(index_of(&left), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_library_uses_the_index_beside_its_files() {
        let dir = tempfile::tempdir().unwrap();
        let storage = dir.path().canonicalize().unwrap().join("storage");
        make_index(&storage.join("index"));
        std::fs::create_dir_all(storage.join("books")).unwrap();
        std::fs::write(storage.join("books").join("seforim.db"), b"").unwrap();
        let alias = dir.path().join("alias");
        std::fs::create_dir_all(&alias).unwrap();
        let link = alias.join("seforim.db");
        std::os::unix::fs::symlink(storage.join("books").join("seforim.db"), &link).unwrap();

        let args = PathArgs {
            db: Some(link.clone()),
            ..PathArgs::default()
        };
        let paths = args.resolve_with_roots(&[]).unwrap();
        assert_eq!(paths.db, link);
        assert_eq!(paths.index, Some(storage.join("index")));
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
        make_index(&index);
        make_index(&profile.join("index"));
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
    fn explicit_index_must_be_a_search_index() {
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
