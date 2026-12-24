//! Read-only access to Otzaria's `seforim.db`.
//!
//! Supports the current library (schema 8: `book.leadsShelf`; footnote bodies in
//! `line_note`, publisher restrictions in `book_protection`, text split into
//! `line_content` and compressed with zstd dictionaries, `version_line`, `line_ref`,
//! `line_dh`, `link_anchor`, `link_coverage`, `link_suppressed_side`, publication data,
//! category descriptions, …) and degrades gracefully on older databases (schema ≤ 5,
//! plain `line.content`): every optional table/column is probed once at open time
//! ([`Caps`]). The DB is opened with `SQLITE_OPEN_READ_ONLY` (WAL-aware) by default, or
//! `immutable=1` only in explicit `--snapshot` mode, and `PRAGMA query_only=ON`.
//!
//! The connection is not kept for the life of the process: see [`crate::idle`]. A database
//! opened from a file is closed once it has been idle a moment (and right after each use
//! while the app needs it), and reopened by the next query once updates finish. The
//! watcher publishes a new snapshot when the file or schema is replaced.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use search_engine::inline_notes::{rehydrate_inline_notes, BookNote};
use serde::Serialize;

use crate::paths::Paths;
use crate::refs::{self, RefCandidate, RefIndex};
use crate::text::{self, LineCodec};

pub use crate::text::strip_html_tags;

/// A decoded line: (lineIndex, line.id, heRef, html).
pub type LineRow = (i64, i64, Option<String>, String);
type StoredLineRow = (i64, i64, Option<String>, Value);

/// The connection plus the codec for its compressed rows (one per connection).
pub struct Inner {
    pub conn: Connection,
    pub codec: LineCodec,
}

/// A metadata-only stamp. Unix must stat the path without opening a file
/// descriptor: a raw close could drop locks on another SQLite connection.
#[derive(PartialEq, Eq)]
pub(crate) struct FileVersion {
    created: Option<SystemTime>,
    modified: Option<SystemTime>,
    len: u64,
    #[cfg(unix)]
    identity: (u64, u64),
    #[cfg(windows)]
    identity: crate::windows_file::FileIdentity,
}

impl FileVersion {
    pub(crate) fn read(path: &Path) -> std::io::Result<Self> {
        #[cfg(not(windows))]
        let metadata = path.metadata()?;
        #[cfg(windows)]
        let (metadata, identity) = crate::windows_file::metadata(path)?;
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            created: metadata.created().ok(),
            modified: metadata.modified().ok(),
            len: metadata.len(),
            #[cfg(unix)]
            identity: (metadata.dev(), metadata.ino()),
            #[cfg(windows)]
            identity,
        })
    }

    fn same_file(&self, other: &Self) -> bool {
        #[cfg(any(unix, windows))]
        {
            self.identity == other.identity
        }
        #[cfg(not(any(unix, windows)))]
        {
            self == other
        }
    }
}

#[derive(PartialEq, Eq)]
struct DbVersion {
    main: FileVersion,
    wal: Option<FileVersion>,
}

/// The database file a [`Db`] reads, to open it again after an idle close.
struct FileSource {
    path: PathBuf,
    marker: PathBuf,
    wal: PathBuf,
    shm: PathBuf,
    immutable: bool,
    schema: i64,
}

impl FileSource {
    fn connect(&self) -> Result<Connection> {
        let conn = if self.immutable {
            Connection::open_with_flags(
                format!("file:{}?immutable=1", self.path.display()),
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
            )
        } else {
            Connection::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        }
        .with_context(|| format!("opening SQLite at {}", self.path.display()))?;
        conn.execute_batch("PRAGMA query_only=ON;")
            .context("setting query_only pragma")?;
        Ok(conn)
    }

    fn version(&self) -> Result<DbVersion> {
        self.ensure_not_updating()?;
        let main = FileVersion::read(&self.path)
            .with_context(|| format!("checking SQLite at {}", self.path.display()))?;
        let wal = (!self.immutable)
            .then(|| {
                FileVersion::read(&self.wal)
                    .ok()
                    .filter(|stamp| stamp.len > 0)
            })
            .flatten();
        Ok(DbVersion { main, wal })
    }

    fn ensure_not_updating(&self) -> Result<()> {
        anyhow::ensure!(
            !self.marker.exists(),
            "the application is updating {}; retry after it finishes",
            self.path.display()
        );
        Ok(())
    }

    fn release_now(&self) -> bool {
        self.marker.exists() || (!self.immutable && self.shm.exists())
    }

    fn verify_schema(&self, conn: &Connection) -> Result<()> {
        anyhow::ensure!(
            sqlite_schema(conn)? == self.schema,
            "SQLite schema changed at {}; reopen the library to use the new schema",
            self.path.display()
        );
        Ok(())
    }
}

fn sqlite_schema(conn: &Connection) -> rusqlite::Result<i64> {
    conn.pragma_query_value(None, "schema_version", |row| row.get(0))
}

/// A [`Db`]'s connection, which [`crate::idle`] closes while nobody uses it.
pub(crate) struct ConnSlot {
    state: Mutex<SlotState>,
    /// `None` for a connection given by the caller (tests): never closed.
    source: Option<FileSource>,
}

struct SlotState {
    inner: Option<Inner>,
    codec: Option<LineCodec>,
    version: Option<DbVersion>,
    last_used: Instant,
    ref_index: Option<Arc<RefIndex>>,
    eras: Option<Arc<HashMap<i64, Era>>>,
}

impl SlotState {
    fn close(&mut self) -> bool {
        let Some(Inner { conn, codec }) = self.inner.take() else {
            return false;
        };
        drop(conn);
        self.codec = Some(codec);
        true
    }

    fn open_for_query(&mut self, source: &FileSource) -> Result<()> {
        let version = match source.version() {
            Ok(version) => version,
            Err(error) => {
                self.close();
                return Err(error);
            }
        };
        let previous = self
            .version
            .as_ref()
            .expect("file-backed slot has a version");
        if !version.main.same_file(&previous.main) {
            self.close();
            anyhow::bail!(
                "SQLite file replaced at {}; reopen the library to use the new file",
                source.path.display()
            );
        }
        if self.inner.is_some() && *previous == version {
            return Ok(());
        }
        let opened = self.inner.is_none().then(|| source.connect()).transpose()?;
        let conn = self
            .inner
            .as_ref()
            .map(|inner| &inner.conn)
            .or(opened.as_ref())
            .expect("slot was open or just reopened");
        source.verify_schema(conn)?;
        let codec = if *previous == version {
            None
        } else {
            Some(LineCodec::load(conn).context("loading updated zstd dictionaries")?)
        };
        anyhow::ensure!(
            source.version()? == version,
            "SQLite changed while checking {}; retry after the update settles",
            source.path.display()
        );
        if let Some(codec) = codec {
            if let Some(inner) = self.inner.as_mut() {
                inner.codec = codec;
            } else {
                self.codec = Some(codec);
            }
            self.ref_index = None;
            self.eras = None;
        }
        if let Some(conn) = opened {
            self.inner = Some(Inner {
                conn,
                codec: self.codec.take().expect("closed slot retains its codec"),
            });
        }
        self.version = Some(version);
        Ok(())
    }
}

impl ConnSlot {
    pub(crate) fn release_if_idle(&self, idle: Duration) -> bool {
        let Some(source) = &self.source else {
            return false;
        };
        let Ok(mut state) = self.state.try_lock() else {
            return false; // in use (or poisoned: the next lock() recovers it)
        };
        state.inner.is_some()
            && (state.last_used.elapsed() >= idle || source.release_now())
            && state.close()
    }
}

/// The connection and codec of one query. The reaper leaves the slot alone while held.
pub(crate) struct DbGuard<'a> {
    state: MutexGuard<'a, SlotState>,
    source: Option<&'a FileSource>,
}

impl std::ops::Deref for DbGuard<'_> {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        self.state
            .inner
            .as_ref()
            .expect("guard holds an open connection")
    }
}

impl std::ops::DerefMut for DbGuard<'_> {
    fn deref_mut(&mut self) -> &mut Inner {
        self.state
            .inner
            .as_mut()
            .expect("guard holds an open connection")
    }
}

impl Drop for DbGuard<'_> {
    fn drop(&mut self) {
        self.state.last_used = Instant::now();
        if self.source.is_some_and(FileSource::release_now) {
            self.state.close();
        }
    }
}

/// What the opened database has. Probed once; every query adapts to it.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Caps {
    /// `line_content` table (schema 6): text is not in `line.content`.
    pub split_content: bool,
    /// Complete `line_note` layout, with current `hasMarker` or legacy `marker`.
    pub line_notes: bool,
    /// Current numeric `hasMarker` layout takes precedence when both exist.
    pub note_has_marker: bool,
    /// Rows are zstd frames (a `zstd_dict` table exists).
    pub compressed: bool,
    pub line_ref: bool,
    pub line_dh: bool,
    pub link_anchor: bool,
    pub link_range: bool,
    pub link_coverage: bool,
    pub link_suppressed_side: bool,
    pub link_base_provenance: bool,
    pub book_versions: bool,
    pub version_line: bool,
    pub pub_dates: bool,
    pub pub_places: bool,
    pub book_base_text: bool,
    pub default_targum: bool,
    pub book_has_links: bool,
    pub category_closure: bool,
    pub category_descriptions: bool,
    pub book_dependence: bool,
    pub book_generation: bool,
    pub alt_toc: bool,
    /// `book_protection`: publisher restrictions (the app's `BookProtection`).
    pub book_protection: bool,
    /// `book.leadsShelf` (schema 8): books listed before their shelf's subcategories.
    pub book_leads_shelf: bool,
}

/// A publisher-protected book (`book_protection.level` >= 1): exporting its text is not
/// allowed, so, like the app's plugin API (`textAvailable: false`), no tool returns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtectedBookError {
    pub book_id: i64,
    pub title: String,
    pub level: i64,
}

impl std::fmt::Display for ProtectedBookError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the publisher restricted access to the text of {:?} (book_id={}, protection level {}); \
             it can only be read in the Otzaria app",
            self.title, self.book_id, self.level
        )
    }
}

impl std::error::Error for ProtectedBookError {}

impl Caps {
    fn probe(conn: &Connection) -> Result<Caps> {
        let mut tables = HashSet::new();
        let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type = 'table'")?;
        for name in stmt.query_map([], |r| r.get::<_, String>(0))? {
            tables.insert(name?);
        }
        let columns = |table: &str| -> Result<HashSet<String>> {
            let mut set = HashSet::new();
            if !tables.contains(table) {
                return Ok(set);
            }
            let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
            for name in stmt.query_map([], |r| r.get::<_, String>(1))? {
                set.insert(name?);
            }
            Ok(set)
        };
        let t = |name: &str| tables.contains(name);
        let book_cols = columns("book")?;
        let link_cols = columns("link")?;
        let cat_cols = columns("category")?;
        let note_cols = columns("line_note")?;
        Ok(Caps {
            split_content: t("line_content"),
            line_notes: ["lineId", "noteIndex", "charPos", "body"]
                .iter()
                .all(|name| note_cols.contains(*name))
                && (note_cols.contains("hasMarker") || note_cols.contains("marker")),
            note_has_marker: note_cols.contains("hasMarker"),
            compressed: t("zstd_dict"),
            line_ref: t("line_ref"),
            line_dh: t("line_dh"),
            link_anchor: t("link_anchor"),
            link_range: t("link_range"),
            link_coverage: t("link_coverage"),
            link_suppressed_side: t("link_suppressed_side"),
            link_base_provenance: link_cols.contains("baseProvenance"),
            book_versions: t("book_version"),
            version_line: t("version_line"),
            pub_dates: t("book_pub_date") && t("pub_date"),
            pub_places: t("book_pub_place") && t("pub_place"),
            book_base_text: t("book_base_text"),
            default_targum: t("default_targum"),
            book_has_links: t("book_has_links"),
            category_closure: t("category_closure"),
            category_descriptions: cat_cols.contains("heDesc") && cat_cols.contains("heShortDesc"),
            book_dependence: book_cols.contains("dependenceType")
                && book_cols.contains("collectiveTitleHe"),
            book_generation: t("book_generation") && t("generation"),
            alt_toc: t("alt_toc_structure") && t("alt_toc_entry"),
            book_protection: t("book_protection"),
            book_leads_shelf: book_cols.contains("leadsShelf"),
        })
    }
}

/// Historical era of a book (the app's `CommentaryEra`): the book's earliest
/// generation in `book_generation`, mapped by name. Books with no generation are `Other`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Era {
    TorahShebichtav = 0,
    Chazal = 1,
    Geonim = 2,
    Rishonim = 3,
    Acharonim = 4,
    Modern = 5,
    Other = 6,
}

impl Era {
    pub const ALL: [Era; 7] = [
        Era::TorahShebichtav,
        Era::Chazal,
        Era::Geonim,
        Era::Rishonim,
        Era::Acharonim,
        Era::Modern,
        Era::Other,
    ];

    pub fn hebrew_name(self) -> &'static str {
        match self {
            Era::TorahShebichtav => "תורה שבכתב",
            Era::Chazal => "חז\"ל",
            Era::Geonim => "גאונים",
            Era::Rishonim => "ראשונים",
            Era::Acharonim => "אחרונים",
            Era::Modern => "מחברי זמננו",
            Era::Other => "שאר מפרשים",
        }
    }

    pub fn order(self) -> u8 {
        self as u8
    }

    /// Map a `generation.name` to an era, ignoring gershayim (like `GenerationCache`).
    pub fn from_generation_name(name: &str) -> Era {
        let strip = |s: &str| -> String {
            s.chars()
                .filter(|c| !matches!(c, '"' | '\'' | '\u{05F4}' | '\u{05F3}'))
                .collect::<String>()
                .trim()
                .to_string()
        };
        let n = strip(name);
        Era::ALL
            .into_iter()
            .find(|e| strip(e.hebrew_name()) == n)
            .unwrap_or(Era::Other)
    }

    /// Parse a user-facing era: the Hebrew name or an English key.
    pub fn parse(s: &str) -> Option<Era> {
        let lower = s.trim().to_lowercase();
        let by_key = match lower.as_str() {
            "torah" | "torah_shebichtav" | "tanakh" => Some(Era::TorahShebichtav),
            "chazal" => Some(Era::Chazal),
            "geonim" => Some(Era::Geonim),
            "rishonim" => Some(Era::Rishonim),
            "acharonim" => Some(Era::Acharonim),
            "modern" => Some(Era::Modern),
            "other" => Some(Era::Other),
            _ => None,
        };
        by_key.or_else(|| {
            let e = Era::from_generation_name(s);
            (e != Era::Other || s.contains("שאר")).then_some(e)
        })
    }
}

impl Serialize for Era {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.hebrew_name())
    }
}

pub struct Db {
    slot: Arc<ConnSlot>,
    pub caps: Caps,
}

impl Db {
    pub fn open(paths: &Paths) -> Result<Db> {
        Db::open_file(&paths.db, paths.snapshot)
            .with_context(|| format!("opening seforim.db at {}", paths.db.display()))
    }

    /// Open a database file read-only (`immutable=1` when asked). Its connection is
    /// closed while idle and reopened by the next query (see [`crate::idle`]).
    pub fn open_file(path: &Path, immutable: bool) -> Result<Db> {
        let mut source = FileSource {
            path: path.to_path_buf(),
            marker: crate::idle::update_marker(path),
            wal: crate::idle::sidecar(path, "-wal"),
            shm: crate::idle::sidecar(path, "-shm"),
            immutable,
            schema: 0,
        };
        let version = source.version()?;
        let conn = source.connect()?;
        source.schema = sqlite_schema(&conn)?;
        Db::build(conn, Some((source, version)))
    }

    /// Wrap an already-open connection without managing its lease or file generation.
    pub fn from_connection(conn: Connection) -> Result<Db> {
        conn.execute_batch("PRAGMA query_only=ON;")
            .context("setting query_only pragma")?;
        Db::build(conn, None)
    }

    fn build(conn: Connection, source: Option<(FileSource, DbVersion)>) -> Result<Db> {
        let caps = Caps::probe(&conn).context("probing seforim.db tables")?;
        let codec = LineCodec::load(&conn).context("loading zstd dictionaries")?;
        let (source, version) = match source {
            Some((source, version)) => {
                anyhow::ensure!(
                    source.version()? == version && sqlite_schema(&conn)? == source.schema,
                    "SQLite changed while opening {}; retry after the update settles",
                    source.path.display()
                );
                (Some(source), Some(version))
            }
            None => (None, None),
        };
        let slot = Arc::new(ConnSlot {
            state: Mutex::new(SlotState {
                inner: Some(Inner { conn, codec }),
                codec: None,
                version,
                last_used: Instant::now(),
                ref_index: None,
                eras: None,
            }),
            source,
        });
        if slot.source.is_some() {
            crate::idle::register(&slot);
        }
        Ok(Db { slot, caps })
    }

    /// Obtain the read connection or return the reason it is temporarily unavailable.
    pub(crate) fn lock(&self) -> Result<DbGuard<'_>> {
        let mut state = self.slot.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(source) = &self.slot.source {
            if let Err(error) = state.open_for_query(source) {
                state.close();
                return Err(error);
            }
        }
        Ok(DbGuard {
            state,
            source: self.slot.source.as_ref(),
        })
    }

    /// Whether the connection is open now (it is closed while idle).
    pub fn is_open(&self) -> bool {
        self.slot
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .inner
            .is_some()
    }

    // ── content SQL fragments ────────────────────────────────────────────────
    /// The content column for a `line l` row.
    pub(crate) fn content_col(&self) -> &'static str {
        if self.caps.split_content {
            "lc.content"
        } else {
            "l.content"
        }
    }

    /// The join that makes [`Self::content_col`] available.
    pub(crate) fn content_join(&self) -> &'static str {
        if self.caps.split_content {
            "LEFT JOIN line_content lc ON lc.id = l.id"
        } else {
            ""
        }
    }

    /// Load only notes belonging to the requested base rows, in bounded SQL batches.
    /// As in the engine, malformed note indices and NULL bodies are skipped.
    /// Invalid marker flags or compressed bodies are errors, never missing text.
    /// A missing charPos falls back to the associated marker or end of line.
    fn notes_by_line_id(
        &self,
        conn: &Connection,
        codec: &mut LineCodec,
        ids: &[i64],
    ) -> Result<HashMap<i64, Vec<BookNote>>> {
        let mut notes: HashMap<i64, Vec<BookNote>> = HashMap::new();
        if !self.caps.line_notes {
            return Ok(notes);
        }
        let mut ids = ids.to_vec();
        ids.sort_unstable();
        ids.dedup();
        for chunk in ids.chunks(400) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let marker_column = if self.caps.note_has_marker {
                "hasMarker"
            } else {
                "marker"
            };
            let mut stmt = conn.prepare(&format!(
                "SELECT lineId, noteIndex, charPos, {marker_column}, body FROM line_note \
                 WHERE lineId IN ({placeholders}) ORDER BY lineId, noteIndex"
            ))?;
            let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
            while let Some(row) = rows.next()? {
                let (ValueRef::Integer(id), ValueRef::Integer(note_index)) =
                    (row.get_ref(0)?, row.get_ref(1)?)
                else {
                    continue;
                };
                let body = row.get_ref(4)?;
                if matches!(body, ValueRef::Null) {
                    continue;
                }
                let has_marker = if self.caps.note_has_marker {
                    match row.get_ref(3)? {
                        ValueRef::Integer(0) => false,
                        ValueRef::Integer(1) => true,
                        other => anyhow::bail!(
                            "line {id} note {note_index} has hasMarker {other:?}, not 0 or 1"
                        ),
                    }
                } else {
                    matches!(row.get_ref(3)?, ValueRef::Text(_))
                };
                notes.entry(id).or_default().push(BookNote {
                    char_pos: match row.get_ref(2)? {
                        ValueRef::Integer(pos) => pos,
                        _ => -1,
                    },
                    has_marker,
                    body: codec.note_body(body).with_context(|| {
                        format!("line {id} note {note_index} cannot be decoded")
                    })?,
                });
            }
        }
        Ok(notes)
    }

    /// Decoded text of the given `line.id`s (batched), with base notes restored.
    /// Lines of protected books are left out.
    pub(crate) fn texts_by_line_id(
        &self,
        inner: &mut Inner,
        ids: &[i64],
    ) -> Result<HashMap<i64, String>> {
        let mut out = HashMap::new();
        let mut unique: Vec<i64> = ids.to_vec();
        unique.sort_unstable();
        unique.dedup();
        for chunk in unique.chunks(400) {
            let ph = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                "SELECT l.id, {} FROM line l {} WHERE l.id IN ({ph}) {}",
                self.content_col(),
                self.content_join(),
                self.unprotected_line()
            );
            // A WAL writer may replace content and notes in one transaction.
            // Read both from one snapshot, then release it before decoding.
            let snapshot = self
                .caps
                .line_notes
                .then(|| inner.conn.unchecked_transaction())
                .transpose()?;
            let rows: Vec<(i64, Value)> = {
                let mut stmt = inner.conn.prepare(&sql)?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                rows
            };
            let notes = self.notes_by_line_id(&inner.conn, &mut inner.codec, chunk)?;
            snapshot.map(|snapshot| snapshot.commit()).transpose()?;
            for (id, v) in rows {
                let html = inner.codec.text_lossy(&v);
                let restored = notes
                    .get(&id)
                    .and_then(|notes| rehydrate_inline_notes(&html, notes));
                out.insert(id, restored.unwrap_or(html));
            }
        }
        Ok(out)
    }

    /// Stored endpoints for the 0.1 JSON fields, fetched and decoded in batches.
    pub(crate) fn legacy_link_fields(
        &self,
        link_ids: &[i64],
    ) -> Result<HashMap<i64, serde_json::Value>> {
        struct Endpoint {
            book_id: i64,
            title: String,
            line_id: i64,
            line_index: i64,
            he_ref: Option<String>,
        }

        let mut inner = self.lock()?;
        let mut ids = link_ids.to_vec();
        ids.sort_unstable();
        ids.dedup();
        let mut endpoints = Vec::new();
        for chunk in ids.chunks(400) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let mut stmt = inner.conn.prepare(&format!(
                "SELECT l.id, sb.id, sb.title, sl.id, sl.lineIndex, sl.heRef,
                        tb.id, tb.title, tl.id, tl.lineIndex, tl.heRef
                   FROM link l JOIN book sb ON sb.id = l.sourceBookId
                   JOIN book tb ON tb.id = l.targetBookId
                   JOIN line sl ON sl.id = l.sourceLineId
                   JOIN line tl ON tl.id = l.targetLineId
                  WHERE l.id IN ({placeholders})"
            ))?;
            let endpoint = |r: &rusqlite::Row<'_>, start: usize| -> rusqlite::Result<Endpoint> {
                Ok(Endpoint {
                    book_id: r.get(start)?,
                    title: r.get(start + 1)?,
                    line_id: r.get(start + 2)?,
                    line_index: r.get(start + 3)?,
                    he_ref: r.get(start + 4)?,
                })
            };
            endpoints.extend(
                stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                    Ok((r.get::<_, i64>(0)?, endpoint(r, 1)?, endpoint(r, 6)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            );
        }
        let line_ids: Vec<_> = endpoints
            .iter()
            .flat_map(|(_, source, target)| [source.line_id, target.line_id])
            .collect();
        let texts = self.texts_by_line_id(&mut inner, &line_ids)?;
        let protected = self.protected_among(
            &inner,
            endpoints
                .iter()
                .flat_map(|(_, source, target)| [source.book_id, target.book_id]),
        )?;
        Ok(endpoints
            .into_iter()
            .map(|(id, source, target)| {
                let snippet = |line_id| {
                    texts
                        .get(&line_id)
                        .map(|t| text::snippet(t, 160))
                        .unwrap_or_default()
                };
                let mut fields = serde_json::json!({
                    "source_book_id": source.book_id,
                    "source_book_title": source.title,
                    "source_line_index": source.line_index,
                    "source_ref": source.he_ref,
                    "source_snippet": snippet(source.line_id),
                    "target_book_id": target.book_id,
                    "target_book_title": target.title,
                    "target_line_index": target.line_index,
                    "target_ref": target.he_ref,
                    "target_snippet": snippet(target.line_id),
                });
                for (side, book_id) in [
                    ("source_text_restricted", source.book_id),
                    ("target_text_restricted", target.book_id),
                ] {
                    if protected.contains(&book_id) {
                        fields[side] = true.into();
                    }
                }
                (id, fields)
            })
            .collect())
    }

    /// Decoded lines `[start, end]` of a book: (lineIndex, line.id, heRef, html).
    pub(crate) fn lines_in_range(
        &self,
        inner: &mut Inner,
        book_id: i64,
        start: i64,
        end: i64,
    ) -> Result<Vec<LineRow>> {
        let snapshot = self
            .caps
            .line_notes
            .then(|| inner.conn.unchecked_transaction())
            .transpose()?;
        let rows = self.stored_lines_in_range(inner, book_id, start, end)?;
        let ids: Vec<_> = rows.iter().map(|row| row.1).collect();
        let notes = self.notes_by_line_id(&inner.conn, &mut inner.codec, &ids)?;
        snapshot.map(|snapshot| snapshot.commit()).transpose()?;
        Ok(rows
            .into_iter()
            .map(|(li, id, he_ref, value)| {
                let html = inner.codec.text_lossy(&value);
                let restored = notes
                    .get(&id)
                    .and_then(|notes| rehydrate_inline_notes(&html, notes));
                (li, id, he_ref, restored.unwrap_or(html))
            })
            .collect())
    }

    /// Stored text without bodies: link_anchor offsets address these visible units.
    pub(crate) fn raw_lines_in_range(
        &self,
        inner: &mut Inner,
        book_id: i64,
        start: i64,
        end: i64,
    ) -> Result<Vec<LineRow>> {
        let rows = self.stored_lines_in_range(inner, book_id, start, end)?;
        Ok(rows
            .into_iter()
            .map(|(li, id, he_ref, value)| (li, id, he_ref, inner.codec.text_lossy(&value)))
            .collect())
    }

    /// Stored rows of the range; none for a protected book.
    fn stored_lines_in_range(
        &self,
        inner: &Inner,
        book_id: i64,
        start: i64,
        end: i64,
    ) -> Result<Vec<StoredLineRow>> {
        let sql = format!(
            "SELECT l.lineIndex, l.id, l.heRef, {} FROM line l {} \
              WHERE l.bookId = ?1 AND l.lineIndex BETWEEN ?2 AND ?3 {} ORDER BY l.lineIndex",
            self.content_col(),
            self.content_join(),
            self.unprotected_line()
        );
        let mut stmt = inner.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params![book_id, start, end], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Era of every book with a generation. The map is reused for this file version.
    pub fn eras(&self) -> Result<Arc<HashMap<i64, Era>>> {
        let mut inner = self.lock()?;
        if let Some(eras) = &inner.state.eras {
            return Ok(Arc::clone(eras));
        }
        let mut map: HashMap<i64, Era> = HashMap::new();
        if self.caps.book_generation {
            let mut stmt = inner.conn.prepare(
                "SELECT bg.bookId, g.name FROM book_generation bg JOIN generation g ON g.id = bg.generationId",
            )?;
            for row in stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
                let (book, name) = row?;
                let era = Era::from_generation_name(&name);
                map.entry(book)
                    .and_modify(|e| *e = (*e).min(era))
                    .or_insert(era);
            }
        }
        let map = Arc::new(map);
        inner.state.eras = Some(Arc::clone(&map));
        Ok(map)
    }

    pub fn era_of(&self, book_id: i64) -> Era {
        self.eras()
            .ok()
            .and_then(|eras| eras.get(&book_id).copied())
            .unwrap_or(Era::Other)
    }

    fn ref_index(inner: &mut DbGuard<'_>) -> Arc<RefIndex> {
        if let Some(index) = &inner.state.ref_index {
            return Arc::clone(index);
        }
        let index = Arc::new(RefIndex::build(&inner.conn));
        inner.state.ref_index = Some(Arc::clone(&index));
        index
    }

    // ── identity / stats ─────────────────────────────────────────────────────
    /// `schema_meta.db_version` (library content version; v32 today). Falls back to the
    /// legacy dev DB's `db_meta`.
    pub fn schema_version(&self) -> Option<i64> {
        self.meta_int("db_version")
    }

    /// `schema_meta.db_schema_version` (table layout version; 8 today).
    pub fn db_schema_version(&self) -> Option<i64> {
        self.meta_int("db_schema_version")
    }

    fn meta_int(&self, key: &str) -> Option<i64> {
        let inner = self.lock().ok()?;
        inner
            .conn
            .query_row("SELECT value FROM schema_meta WHERE key = ?1", [key], |r| {
                r.get::<_, String>(0)
            })
            .or_else(|_| {
                let legacy = if key == "db_version" {
                    "schema_version_int"
                } else {
                    key
                };
                inner
                    .conn
                    .query_row("SELECT value FROM db_meta WHERE key = ?1", [legacy], |r| {
                        r.get::<_, String>(0)
                    })
            })
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
    }

    pub fn library_stats(&self) -> Result<LibraryStats> {
        let inner = self.lock()?;
        let count = |sql: &str| -> i64 { inner.conn.query_row(sql, [], |r| r.get(0)).unwrap_or(0) };
        let mut connection_types = Vec::new();
        if let Ok(mut stmt) = inner
            .conn
            .prepare("SELECT name FROM connection_type ORDER BY id")
        {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                connection_types = rows.flatten().collect();
            }
        }
        Ok(LibraryStats {
            books: count("SELECT COUNT(*) FROM book"),
            categories: count("SELECT COUNT(*) FROM category"),
            // book.totalLines is denormalised; summing it avoids scanning 7M rows.
            lines: count("SELECT COALESCE(SUM(totalLines), 0) FROM book"),
            connection_types,
        })
    }

    // ── resolve_ref ──────────────────────────────────────────────────────────
    /// Resolve a human reference string to candidate (book_id, line_index) locations.
    pub fn resolve_ref(&self, query: &str, limit: i64) -> Result<Vec<RefCandidate>> {
        self.resolve_ref_with_options(query, limit, refs::ResolveOptions::default())
    }

    pub(crate) fn resolve_ref_with_options(
        &self,
        query: &str,
        limit: i64,
        options: refs::ResolveOptions,
    ) -> Result<Vec<RefCandidate>> {
        let mut inner = self.lock()?;
        let index = Self::ref_index(&mut inner);
        let mut cands =
            refs::resolve_with_options(&inner.conn, &self.caps, &index, query, limit, options)?;
        if !options.snippets {
            return Ok(cands);
        }
        // Fill snippets with the decoded text of each candidate line.
        for c in &mut cands {
            c.text_restricted = self.protection_level(&inner, c.book_id)?.is_some();
            if !c.text_restricted && c.snippet.is_empty() {
                let lines =
                    self.lines_in_range(&mut inner, c.book_id, c.line_index, c.line_index)?;
                if let Some((_, _, _, html)) = lines.first() {
                    c.snippet = text::snippet(html, 160);
                }
            }
        }
        Ok(cands)
    }

    // ── search_books ─────────────────────────────────────────────────────────
    /// Books by title / heRef / acronym / short description, best matches first.
    pub fn search_books(
        &self,
        query: &str,
        category_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<BookHit>> {
        let like = format!("%{}%", escape_like(query));
        let prefix = format!("{}%", escape_like(query));
        let category_filter = match (category_id, self.caps.category_closure) {
            (Some(_), true) => {
                " AND b.categoryId IN (SELECT descendantId FROM category_closure WHERE ancestorId = ?4)"
            }
            (Some(_), false) => " AND b.categoryId = ?4",
            (None, _) => " AND ?4 IS NULL",
        };
        let sql = format!(
            "SELECT b.id, b.title, b.heRef, c.id, c.title, b.totalLines, b.isBaseBook, b.heShortDesc,
                    (SELECT group_concat(a.name, ', ')
                       FROM book_author ba JOIN author a ON ba.authorId = a.id
                      WHERE ba.bookId = b.id) AS authors,
                    CASE WHEN b.title = ?1 OR b.heRef = ?1 THEN 0
                         WHEN EXISTS (SELECT 1 FROM book_acronym x WHERE x.bookId = b.id AND x.term = ?1) THEN 1
                         WHEN b.title LIKE ?3 ESCAPE '\\' THEN 2
                         WHEN b.title LIKE ?2 ESCAPE '\\' THEN 3
                         WHEN EXISTS (SELECT 1 FROM book_acronym x WHERE x.bookId = b.id AND x.term LIKE ?2 ESCAPE '\\') THEN 4
                         ELSE 5 END AS rank
               FROM book b
               JOIN category c ON b.categoryId = c.id
              WHERE (b.title LIKE ?2 ESCAPE '\\' OR b.heRef LIKE ?2 ESCAPE '\\'
                     OR b.heShortDesc LIKE ?2 ESCAPE '\\'
                     OR EXISTS (SELECT 1 FROM book_acronym x WHERE x.bookId = b.id AND x.term LIKE ?2 ESCAPE '\\'))
                    {category_filter}
              ORDER BY rank, b.isBaseBook DESC, b.orderIndex, b.title
              LIMIT ?5"
        );
        let inner = self.lock()?;
        let mut stmt = inner.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(
                rusqlite::params![query, like, prefix, category_id, limit],
                |r| {
                    let short: Option<String> = r.get(7)?;
                    Ok(BookHit {
                        book_id: r.get(0)?,
                        title: r.get(1)?,
                        he_ref: r.get(2)?,
                        category_id: r.get(3)?,
                        category: r.get(4)?,
                        total_lines: r.get(5)?,
                        is_base_book: r.get::<_, i64>(6)? != 0,
                        short_desc: short.map(|s| text::truncate_text(&s, 160)),
                        authors: r.get(8)?,
                        era: None,
                    })
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        drop(inner);
        let eras = self.eras()?;
        Ok(rows
            .into_iter()
            .map(|mut b| {
                b.era = Some(eras.get(&b.book_id).copied().unwrap_or(Era::Other));
                b
            })
            .collect())
    }

    // ── lookup_title (acronym / title / alias) ────────────────────────────────
    /// Resolve a book name, acronym or alias (e.g. `רמב"ם`, `שו"ע או"ח`, `ספר בראשית`)
    /// to books. Exact normalized matches first, then names starting with the term.
    pub fn lookup_title(&self, term: &str, limit: i64) -> Result<Vec<TitleMatch>> {
        let norm = refs::normalize_ref(term);
        if norm.is_empty() {
            return Ok(vec![]);
        }
        let index = Self::ref_index(&mut self.lock()?);
        let eras = self.eras()?;
        let mut out: Vec<TitleMatch> = Vec::new();
        let mut seen = HashSet::new();
        for (name, ids, exact) in index.names_matching(&norm, (limit * 4) as usize) {
            for id in ids {
                if seen.insert(id) {
                    out.push(TitleMatch {
                        book_id: id,
                        title: index.title(id),
                        matched_name: name.clone(),
                        match_kind: if exact { "exact" } else { "prefix" },
                        is_base_book: index.is_base(id),
                        era: eras.get(&id).copied().unwrap_or(Era::Other),
                    });
                }
            }
        }
        out.sort_by_key(|m| {
            (
                m.match_kind != "exact",
                !m.is_base_book,
                index.order(m.book_id),
                m.book_id,
            )
        });
        out.truncate(limit as usize);
        Ok(out)
    }

    // ── publisher protection ─────────────────────────────────────────────────
    /// SQL condition on a `line l` row: its book is not protected. Every shared text
    /// read applies it, so a caller that misses the check still returns no text.
    pub(crate) fn unprotected_line(&self) -> &'static str {
        if self.caps.book_protection {
            "AND NOT EXISTS (SELECT 1 FROM book_protection bp \
              WHERE bp.bookId = l.bookId AND bp.level > 0)"
        } else {
            ""
        }
    }

    /// Fail with [`ProtectedBookError`] when the book's text may not leave the library.
    pub(crate) fn ensure_text_available(&self, inner: &Inner, book_id: i64) -> Result<()> {
        let Some(level) = self.protection_level(inner, book_id)? else {
            return Ok(());
        };
        let title = inner
            .conn
            .query_row("SELECT title FROM book WHERE id = ?1", [book_id], |r| {
                r.get(0)
            })
            .optional()?
            .unwrap_or_default();
        Err(ProtectedBookError {
            book_id,
            title,
            level,
        }
        .into())
    }

    /// Which of these books are protected (their text is withheld).
    pub(crate) fn protected_among(
        &self,
        inner: &Inner,
        ids: impl IntoIterator<Item = i64>,
    ) -> Result<HashSet<i64>> {
        let ids: HashSet<i64> = ids.into_iter().collect();
        let mut protected = HashSet::new();
        for id in ids {
            if self.protection_level(inner, id)?.is_some() {
                protected.insert(id);
            }
        }
        Ok(protected)
    }

    /// Remove the text of protected books from search hits: the engine reads
    /// seforim.db on its own connection and does not know `book_protection`.
    pub fn withhold_protected_hits(&self, hits: &mut [crate::search::SearchHit]) -> Result<()> {
        let inner = self.lock()?;
        let protected = self.protected_among(&inner, hits.iter().filter_map(|h| h.book_id))?;
        for hit in hits {
            if hit.book_id.is_some_and(|id| protected.contains(&id)) {
                hit.snippet.clear();
                hit.text_restricted = true;
            }
        }
        Ok(())
    }

    /// The book's `book_protection.level`, `None` when it is not protected.
    fn protection_level(&self, inner: &Inner, book_id: i64) -> Result<Option<i64>> {
        if !self.caps.book_protection {
            return Ok(None);
        }
        Ok(inner
            .conn
            .prepare_cached("SELECT level FROM book_protection WHERE bookId = ?1 AND level > 0")?
            .query_row([book_id], |r| r.get(0))
            .optional()?)
    }

    // ── get_text ─────────────────────────────────────────────────────────────
    /// Lines of a book, or `None` for an unknown book. A protected book's text is
    /// refused with [`ProtectedBookError`].
    pub fn get_text(
        &self,
        book_id: i64,
        line_index: i64,
        limit: i64,
        strip_html: bool,
        version: Option<&str>,
    ) -> Result<Option<GetTextResult>> {
        let mut inner = self.lock()?;
        let book: Option<(String, i64)> = inner
            .conn
            .query_row(
                "SELECT title, totalLines FROM book WHERE id = ?1",
                [book_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((book_title, total_lines)) = book else {
            return Ok(None);
        };
        self.ensure_text_available(&inner, book_id)?;

        let (sql, version_info) = match version {
            None => (
                format!(
                    "SELECT l.id, l.lineIndex, l.heRef, {}, 1 FROM line l {} \
                      WHERE l.bookId = ?1 AND l.lineIndex >= ?2 ORDER BY l.lineIndex LIMIT ?3",
                    self.content_col(),
                    self.content_join()
                ),
                None,
            ),
            Some(v) => {
                if !(self.caps.book_versions && self.caps.version_line) {
                    anyhow::bail!(
                        "this seforim.db has no text versions (book_version/version_line)"
                    );
                }
                let found: Option<(i64, String, Option<String>)> = inner
                    .conn
                    .query_row(
                        "SELECT id, versionTitle, heVersionTitle FROM book_version \
                          WHERE bookId = ?1 AND (versionTitle = ?2 OR heVersionTitle = ?2) LIMIT 1",
                        rusqlite::params![book_id, v],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()?;
                let Some((vid, title, he_title)) = found else {
                    anyhow::bail!(
                        "book {book_id} has no version titled {v:?} (see get_book_info.versions)"
                    );
                };
                // As the app: structural lines (heRef NULL — headings) come from the base
                // text; a content line takes the edition's text, and a segment missing from
                // the edition is shown empty (never silently the merged text).
                let case = if self.caps.split_content {
                    "CASE WHEN l.heRef IS NULL THEN lc.content \
                          WHEN vl.lineId IS NULL THEN '' \
                          ELSE COALESCE(vl.content, lc.content, '') END"
                } else {
                    "CASE WHEN l.heRef IS NULL THEN l.content ELSE COALESCE(vl.content, '') END"
                };
                // Only a row actually selected from the base gets base notes.
                // Alternate edition text already contains its own inline notes.
                let from_base = if self.caps.split_content {
                    "l.heRef IS NULL OR (vl.lineId IS NOT NULL AND vl.content IS NULL)"
                } else {
                    "l.heRef IS NULL"
                };
                (
                    format!(
                        "SELECT l.id, l.lineIndex, l.heRef, {case}, ({from_base}) FROM line l {} \
                           LEFT JOIN version_line vl ON vl.versionId = {vid} AND vl.lineId = l.id \
                          WHERE l.bookId = ?1 AND l.lineIndex >= ?2 ORDER BY l.lineIndex LIMIT ?3",
                        self.content_join()
                    ),
                    Some(VersionRef {
                        version_title: title,
                        he_version_title: he_title,
                    }),
                )
            }
        };

        let Inner { conn, codec } = &mut *inner;
        let snapshot = self
            .caps
            .line_notes
            .then(|| conn.unchecked_transaction())
            .transpose()?;
        let raw: Vec<(i64, i64, Option<String>, Value, bool)> = {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt
                .query_map(rusqlite::params![book_id, line_index, limit], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        let base_ids: Vec<_> = raw.iter().filter(|row| row.4).map(|row| row.0).collect();
        let notes = self.notes_by_line_id(conn, codec, &base_ids)?;
        snapshot.map(|snapshot| snapshot.commit()).transpose()?;
        let lines: Vec<TextLine> = raw
            .into_iter()
            .map(|(id, li, he_ref, v, from_base)| {
                let html = codec.text_lossy(&v);
                let restored = from_base
                    .then(|| notes.get(&id))
                    .flatten()
                    .and_then(|notes| rehydrate_inline_notes(&html, notes));
                let html = restored.unwrap_or(html);
                TextLine {
                    line_index: li,
                    he_ref,
                    content: if strip_html {
                        strip_html_tags(&html)
                    } else {
                        html
                    },
                }
            })
            .collect();

        let next_line_index = match lines.last() {
            Some(last) if (lines.len() as i64) == limit && last.line_index + 1 < total_lines => {
                Some(last.line_index + 1)
            }
            _ => None,
        };

        Ok(Some(GetTextResult {
            book_id,
            book_title,
            total_lines,
            version: version_info,
            lines,
            next_line_index,
        }))
    }

    // ── get_book_info ────────────────────────────────────────────────────────
    pub fn get_book_info(&self, book_id: i64) -> Result<Option<BookInfo>> {
        let dep_cols = if self.caps.book_dependence {
            "b.dependenceType, b.collectiveTitleHe, b.collectiveTitleEn"
        } else {
            "NULL, NULL, NULL"
        };
        let has_links = if self.caps.book_has_links {
            "(SELECT hasSourceLinks FROM book_has_links WHERE bookId = b.id), \
             (SELECT hasTargetLinks FROM book_has_links WHERE bookId = b.id)"
        } else {
            "NULL, NULL"
        };
        let sql = format!(
            "SELECT b.id, b.title, b.heRef, c.id, c.title, b.heShortDesc, b.heDesc, s.name,
                    b.totalLines, b.isBaseBook,
                    b.hasCommentaryConnection, b.hasTargumConnection, b.hasReferenceConnection,
                    b.hasSourceConnection, b.hasOtherConnection,
                    b.hasAltStructures, b.hasTeamim, b.hasNekudot, b.orderIndex,
                    {dep_cols}, {has_links}
               FROM book b
               JOIN category c ON b.categoryId = c.id
               LEFT JOIN source s ON b.sourceId = s.id
              WHERE b.id = ?1"
        );
        let base = {
            let inner = self.lock()?;
            inner
                .conn
                .query_row(&sql, [book_id], |r| {
                    let flag =
                        |i: usize| -> rusqlite::Result<bool> { Ok(r.get::<_, i64>(i)? != 0) };
                    let opt_flag = |i: usize| -> rusqlite::Result<Option<bool>> {
                        Ok(r.get::<_, Option<i64>>(i)?.map(|v| v != 0))
                    };
                    Ok(BookInfo {
                        book_id: r.get(0)?,
                        title: r.get(1)?,
                        he_ref: r.get(2)?,
                        category_id: r.get(3)?,
                        category: r.get(4)?,
                        category_path: Vec::new(),
                        short_desc: r.get(5)?,
                        long_desc: r.get(6)?,
                        source: r.get(7)?,
                        total_lines: r.get(8)?,
                        is_base_book: flag(9)?,
                        connections: Connections {
                            commentary: flag(10)?,
                            targum: flag(11)?,
                            reference: flag(12)?,
                            source: flag(13)?,
                            other: flag(14)?,
                            has_outgoing_links: opt_flag(22)?,
                            has_incoming_links: opt_flag(23)?,
                        },
                        has_alt_structures: flag(15)?,
                        has_teamim: flag(16)?,
                        has_nekudot: flag(17)?,
                        order_index: r.get(18)?,
                        dependence_type: r.get(19)?,
                        collective_title: r.get(20)?,
                        collective_title_en: r.get(21)?,
                        authors: Vec::new(),
                        generations: Vec::new(),
                        era: Era::Other,
                        pub_dates: Vec::new(),
                        pub_places: Vec::new(),
                        topics: Vec::new(),
                        acronyms: Vec::new(),
                        base_texts: Vec::new(),
                        default_commentators: Vec::new(),
                        default_targumim: Vec::new(),
                        alt_structures: Vec::new(),
                        versions: Vec::new(),
                        protection: None,
                    })
                })
                .optional()?
        };
        let Some(mut info) = base else {
            return Ok(None);
        };
        info.era = self.era_of(book_id);
        info.category_path = self.category_path(info.category_id)?;

        let inner = self.lock()?;
        let strings = |sql: &str| -> Result<Vec<String>> {
            let mut stmt = inner.conn.prepare(sql)?;
            let v = stmt
                .query_map([book_id], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(v)
        };
        let books = |sql: &str| -> Result<Vec<NamedBook>> {
            let mut stmt = inner.conn.prepare(sql)?;
            let v = stmt
                .query_map([book_id], |r| {
                    Ok(NamedBook {
                        book_id: r.get(0)?,
                        title: r.get(1)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(v)
        };

        info.protection = self
            .protection_level(&inner, book_id)?
            .map(|level| Protection {
                level,
                text_available: false,
            });
        info.authors = strings(
            "SELECT a.name FROM book_author ba JOIN author a ON ba.authorId = a.id WHERE ba.bookId = ?1",
        )?;
        if self.caps.book_generation {
            info.generations = strings(
                "SELECT g.name FROM book_generation bg JOIN generation g ON bg.generationId = g.id WHERE bg.bookId = ?1",
            )?;
        }
        info.topics = strings(
            "SELECT t.name FROM book_topic bt JOIN topic t ON bt.topicId = t.id WHERE bt.bookId = ?1",
        )
        .unwrap_or_default();
        info.acronyms =
            strings("SELECT term FROM book_acronym WHERE bookId = ?1 ORDER BY term LIMIT 60")?;
        if self.caps.pub_dates {
            info.pub_dates = strings(
                "SELECT d.date FROM book_pub_date bd JOIN pub_date d ON d.id = bd.pubDateId WHERE bd.bookId = ?1 ORDER BY d.date",
            )?;
        }
        if self.caps.pub_places {
            info.pub_places = strings(
                "SELECT p.name FROM book_pub_place bp JOIN pub_place p ON p.id = bp.pubPlaceId WHERE bp.bookId = ?1",
            )?;
        }
        if self.caps.book_base_text {
            info.base_texts = books(
                "SELECT b.id, b.title FROM book_base_text bt JOIN book b ON b.id = bt.baseBookId WHERE bt.bookId = ?1 ORDER BY b.orderIndex",
            )?;
        }
        info.default_commentators = books(
            "SELECT b.id, b.title FROM default_commentator dc JOIN book b ON b.id = dc.commentatorBookId WHERE dc.bookId = ?1 ORDER BY dc.position",
        )?;
        if self.caps.default_targum {
            info.default_targumim = books(
                "SELECT b.id, b.title FROM default_targum dt JOIN book b ON b.id = dt.targumBookId WHERE dt.bookId = ?1 ORDER BY dt.position",
            )?;
        }
        if self.caps.alt_toc {
            let mut stmt = inner.conn.prepare(
                "SELECT key, COALESCE(heTitle, title, key) FROM alt_toc_structure WHERE bookId = ?1 ORDER BY id",
            )?;
            info.alt_structures = stmt
                .query_map([book_id], |r| {
                    Ok(AltStructure {
                        key: r.get(0)?,
                        title: r.get(1)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
        }
        if self.caps.book_versions {
            let mut stmt = inner.conn.prepare(
                "SELECT versionTitle, heVersionTitle, versionSource, license, priority, hasContent,
                        COALESCE(heVersionNotes, versionNotes)
                   FROM book_version WHERE bookId = ?1
                  ORDER BY hasContent DESC, priority DESC, versionTitle",
            )?;
            info.versions = stmt
                .query_map([book_id], |r| {
                    let notes: Option<String> = r.get(6)?;
                    Ok(BookVersion {
                        version_title: r.get(0)?,
                        he_version_title: r.get(1)?,
                        source: r.get(2)?,
                        license: r.get(3)?,
                        priority: r.get(4)?,
                        has_text: r.get::<_, i64>(5)? != 0,
                        notes: notes.map(|n| text::truncate_text(&strip_html_tags(&n), 300)),
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
        }
        Ok(Some(info))
    }

    /// Category titles from the root down to `category_id`.
    pub fn category_path(&self, category_id: i64) -> Result<Vec<NamedCategory>> {
        let inner = self.lock()?;
        let mut path = Vec::new();
        let mut current = Some(category_id);
        let mut guard = 0;
        while let Some(id) = current {
            guard += 1;
            if guard > 64 {
                break;
            }
            let row: Option<(String, Option<i64>)> = inner
                .conn
                .query_row(
                    "SELECT title, parentId FROM category WHERE id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((title, parent)) = row else { break };
            path.push(NamedCategory {
                category_id: id,
                title,
            });
            current = parent;
        }
        path.reverse();
        Ok(path)
    }

    /// The search-index facet path of a category: `/<root title>/…/<title>`.
    pub fn category_facet(&self, category_id: i64) -> Result<Option<String>> {
        let path = self.category_path(category_id)?;
        if path.is_empty() {
            return Ok(None);
        }
        Ok(Some(format!(
            "/{}",
            path.iter()
                .map(|c| c.title.as_str())
                .collect::<Vec<_>>()
                .join("/")
        )))
    }

    /// Titles of the given book ids.
    pub fn book_titles(&self, ids: &[i64]) -> Result<HashMap<i64, String>> {
        let inner = self.lock()?;
        let mut out = HashMap::new();
        for chunk in ids.chunks(400) {
            let ph = vec!["?"; chunk.len()].join(",");
            let mut stmt = inner
                .conn
                .prepare(&format!("SELECT id, title FROM book WHERE id IN ({ph})"))?;
            for row in stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })? {
                let (id, t) = row?;
                out.insert(id, t);
            }
        }
        Ok(out)
    }

    // ── get_book_toc ─────────────────────────────────────────────────────────
    /// Flattened (pre-order) table of contents with line_index pointers for get_text,
    /// plus the book's alternate structures. `parent_id` narrows to one node's children.
    pub fn get_book_toc(
        &self,
        book_id: i64,
        limit: i64,
        alt_structure_key: Option<&str>,
        parent_id: Option<i64>,
    ) -> Result<BookToc> {
        let inner = self.lock()?;
        let parent_filter = if parent_id.is_some() {
            "AND te.parentId = ?3"
        } else {
            "AND ?3 IS NULL"
        };
        let mut stmt = inner.conn.prepare(&format!(
            "SELECT te.id, te.parentId, te.level, tt.text, te.hasChildren, l.lineIndex \
               FROM tocEntry te \
               JOIN tocText tt ON te.textId = tt.id \
               LEFT JOIN line l ON te.lineId = l.id \
              WHERE te.bookId = ?1 {parent_filter} ORDER BY te.id LIMIT ?2"
        ))?;
        let entries = stmt
            .query_map(rusqlite::params![book_id, limit + 1, parent_id], toc_node)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let truncated = entries.len() as i64 > limit;
        let entries: Vec<TocNode> = entries.into_iter().take(limit as usize).collect();

        let mut alt_structures = Vec::new();
        let mut selected_alt_structure = None;
        let mut alt_entries = Vec::new();
        let mut alt_truncated = false;
        if self.caps.alt_toc {
            let mut stmt = inner.conn.prepare(
                "SELECT key, COALESCE(heTitle, title, key) FROM alt_toc_structure WHERE bookId = ?1 ORDER BY id",
            )?;
            alt_structures = stmt
                .query_map([book_id], |r| {
                    Ok(AltStructure {
                        key: r.get(0)?,
                        title: r.get(1)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            if let Some(key) = alt_structure_key {
                let selected = inner
                    .conn
                    .query_row(
                        "SELECT id, key, COALESCE(heTitle, title, key) \
                           FROM alt_toc_structure WHERE bookId = ?1 AND key = ?2",
                        rusqlite::params![book_id, key],
                        |r| {
                            Ok((
                                r.get::<_, i64>(0)?,
                                AltStructure {
                                    key: r.get(1)?,
                                    title: r.get(2)?,
                                },
                            ))
                        },
                    )
                    .optional()?;
                if let Some((structure_id, structure)) = selected {
                    let parent_filter = if parent_id.is_some() {
                        "AND ae.parentId = ?3"
                    } else {
                        "AND ?3 IS NULL"
                    };
                    let mut stmt = inner.conn.prepare(&format!(
                        "SELECT ae.id, ae.parentId, ae.level, tt.text, ae.hasChildren, l.lineIndex \
                           FROM alt_toc_entry ae \
                           JOIN tocText tt ON ae.textId = tt.id \
                           LEFT JOIN line l ON ae.lineId = l.id \
                          WHERE ae.structureId = ?1 {parent_filter} ORDER BY ae.id LIMIT ?2"
                    ))?;
                    let nodes = stmt
                        .query_map(
                            rusqlite::params![structure_id, limit + 1, parent_id],
                            toc_node,
                        )?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    alt_truncated = nodes.len() as i64 > limit;
                    alt_entries = nodes.into_iter().take(limit as usize).collect();
                    selected_alt_structure = Some(structure);
                } else {
                    anyhow::bail!(
                        "book {book_id} has no alternate structure {key:?} (see alt_structures)"
                    );
                }
            }
        }

        Ok(BookToc {
            entries,
            truncated,
            alt_structures,
            selected_alt_structure,
            alt_entries,
            alt_truncated,
        })
    }

    // ── browse_categories ────────────────────────────────────────────────────
    /// Navigate the category tree: child categories (with recursive book counts) and the
    /// books directly under a category. With no category, returns the root categories.
    pub fn browse_categories(
        &self,
        category_id: Option<i64>,
        path: Option<&str>,
        limit: i64,
    ) -> Result<CategoryView> {
        let category_id = match (category_id, path) {
            (Some(id), _) => Some(id),
            (None, Some(p)) if !p.trim().trim_matches('/').is_empty() => {
                Some(self.category_by_path(p)?.with_context(|| {
                    format!("no category at path {p:?} (titles separated by '/')")
                })?)
            }
            _ => None,
        };
        let current = match category_id {
            Some(id) => {
                let desc_cols = if self.caps.category_descriptions {
                    "heShortDesc, heDesc"
                } else {
                    "NULL, NULL"
                };
                let row = {
                    let inner = self.lock()?;
                    inner
                        .conn
                        .query_row(
                            &format!("SELECT id, title, {desc_cols} FROM category WHERE id = ?1"),
                            [id],
                            |r| {
                                Ok(CurrentCategory {
                                    category_id: r.get(0)?,
                                    title: r.get(1)?,
                                    short_desc: r.get(2)?,
                                    long_desc: r.get(3)?,
                                    path: Vec::new(),
                                })
                            },
                        )
                        .optional()?
                };
                let Some(mut c) = row else {
                    anyhow::bail!("no category with category_id={id}");
                };
                c.path = self.category_path(id)?;
                Some(c)
            }
            None => None,
        };

        let inner = self.lock()?;
        let book_count = if self.caps.category_closure {
            "(SELECT COUNT(*) FROM book b JOIN category_closure cc ON cc.descendantId = b.categoryId WHERE cc.ancestorId = c.id)"
        } else {
            "(SELECT COUNT(*) FROM book b WHERE b.categoryId = c.id)"
        };
        let short = if self.caps.category_descriptions {
            "c.heShortDesc"
        } else {
            "NULL"
        };
        let where_parent = if category_id.is_some() {
            "c.parentId = ?1"
        } else {
            "c.parentId IS NULL AND ?1 IS NULL"
        };
        let mut stmt = inner.conn.prepare(&format!(
            "SELECT c.id, c.title, EXISTS(SELECT 1 FROM category cc WHERE cc.parentId = c.id), {book_count}, {short} \
               FROM category c WHERE {where_parent} ORDER BY c.orderIndex, c.title"
        ))?;
        let subcategories = stmt
            .query_map([category_id], |r| {
                Ok(SubCategory {
                    category_id: r.get(0)?,
                    title: r.get(1)?,
                    has_children: r.get::<_, i64>(2)? != 0,
                    book_count: r.get(3)?,
                    short_desc: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let books = match category_id {
            Some(id) => {
                let leads = if self.caps.book_leads_shelf {
                    "leadsShelf"
                } else {
                    "0"
                };
                let mut stmt = inner.conn.prepare(&format!(
                    "SELECT id, title, heRef, isBaseBook, totalLines, {leads} AS leads FROM book \
                      WHERE categoryId = ?1 ORDER BY leads != 0 DESC, orderIndex, title LIMIT ?2"
                ))?;
                let v = stmt
                    .query_map(rusqlite::params![id, limit], |r| {
                        Ok(CategoryBook {
                            book_id: r.get(0)?,
                            title: r.get(1)?,
                            he_ref: r.get(2)?,
                            is_base_book: r.get::<_, i64>(3)? != 0,
                            total_lines: r.get(4)?,
                            leads_shelf: r.get::<_, i64>(5)? != 0,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                v
            }
            None => Vec::new(),
        };

        Ok(CategoryView {
            current,
            subcategories,
            books,
        })
    }

    /// Find a category by its title path (`תנ"ך/תורה`), ignoring gershayim style.
    pub fn category_by_path(&self, path: &str) -> Result<Option<i64>> {
        let norm = |s: &str| refs::normalize_ref(s);
        let parts: Vec<String> = path
            .split('/')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(norm)
            .collect();
        let inner = self.lock()?;
        let mut parent: Option<i64> = None;
        for part in parts {
            let mut stmt = inner.conn.prepare(
                "SELECT id, title FROM category WHERE (parentId = ?1 OR (?1 IS NULL AND parentId IS NULL))",
            )?;
            let children = stmt
                .query_map([parent], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            match children.into_iter().find(|(_, t)| norm(t) == part) {
                Some((id, _)) => parent = Some(id),
                None => return Ok(None),
            }
        }
        Ok(parent)
    }
}

fn toc_node(r: &rusqlite::Row) -> rusqlite::Result<TocNode> {
    Ok(TocNode {
        id: r.get(0)?,
        parent_id: r.get(1)?,
        level: r.get(2)?,
        text: r.get(3)?,
        has_children: r.get::<_, i64>(4)? != 0,
        line_index: r.get(5)?,
    })
}

// ── result types ─────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct LibraryStats {
    pub books: i64,
    pub categories: i64,
    pub lines: i64,
    pub connection_types: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct BookHit {
    pub book_id: i64,
    pub title: String,
    pub he_ref: Option<String>,
    pub category_id: i64,
    pub category: String,
    pub authors: Option<String>,
    pub era: Option<Era>,
    pub total_lines: i64,
    pub is_base_book: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_desc: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct TitleMatch {
    pub book_id: i64,
    pub title: String,
    /// The normalized name/alias that matched (title, heRef or a `book_acronym` term).
    pub matched_name: String,
    /// "exact" (the whole normalized term) or "prefix" (a name starting with it).
    pub match_kind: &'static str,
    pub is_base_book: bool,
    pub era: Era,
}

#[derive(Debug, Serialize)]
pub struct TextLine {
    pub line_index: i64,
    pub he_ref: Option<String>,
    pub content: String,
}

#[derive(Debug, Serialize)]
pub struct VersionRef {
    pub version_title: String,
    pub he_version_title: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct GetTextResult {
    pub book_id: i64,
    pub book_title: String,
    pub total_lines: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<VersionRef>,
    pub lines: Vec<TextLine>,
    pub next_line_index: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct Connections {
    pub commentary: bool,
    pub targum: bool,
    pub reference: bool,
    pub source: bool,
    pub other: bool,
    /// `book_has_links.hasSourceLinks` (the book is the stored source of links).
    pub has_outgoing_links: Option<bool>,
    /// `book_has_links.hasTargetLinks`.
    pub has_incoming_links: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct BookVersion {
    pub version_title: String,
    pub he_version_title: Option<String>,
    pub source: Option<String>,
    pub license: Option<String>,
    pub priority: Option<f64>,
    /// The edition's own text is stored (selectable with get_text `version`).
    pub has_text: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct BookInfo {
    pub book_id: i64,
    pub title: String,
    pub he_ref: Option<String>,
    pub category_id: i64,
    pub category: String,
    pub category_path: Vec<NamedCategory>,
    pub short_desc: Option<String>,
    pub long_desc: Option<String>,
    pub source: Option<String>,
    pub total_lines: i64,
    pub order_index: i64,
    pub is_base_book: bool,
    /// 'Commentary' | 'Targum' | 'Midrash' | 'Guides' (NULL for independent works).
    pub dependence_type: Option<String>,
    /// Collective title (e.g. `רש"י` for every "רש"י על …").
    pub collective_title: Option<String>,
    pub collective_title_en: Option<String>,
    pub connections: Connections,
    pub has_alt_structures: bool,
    pub has_teamim: bool,
    pub has_nekudot: bool,
    pub authors: Vec<String>,
    pub generations: Vec<String>,
    pub era: Era,
    pub pub_dates: Vec<String>,
    pub pub_places: Vec<String>,
    pub topics: Vec<String>,
    pub acronyms: Vec<String>,
    /// Books this one depends on / comments on (`book_base_text`).
    pub base_texts: Vec<NamedBook>,
    pub default_commentators: Vec<NamedBook>,
    pub default_targumim: Vec<NamedBook>,
    pub alt_structures: Vec<AltStructure>,
    pub versions: Vec<BookVersion>,
    /// Publisher restriction; only on a protected book, whose text no tool returns.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protection: Option<Protection>,
}

#[derive(Debug, Serialize)]
pub struct Protection {
    /// `book_protection.level`.
    pub level: i64,
    pub text_available: bool,
}

#[derive(Debug, Serialize, Clone)]
pub struct NamedBook {
    pub book_id: i64,
    pub title: String,
}

#[derive(Debug, Serialize)]
pub struct TocNode {
    pub id: i64,
    pub parent_id: Option<i64>,
    pub level: i64,
    pub text: String,
    pub has_children: bool,
    /// Pass as get_text's line_index (null for structural nodes without a line).
    pub line_index: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct AltStructure {
    pub key: String,
    pub title: String,
}

#[derive(Debug, Serialize)]
pub struct BookToc {
    pub entries: Vec<TocNode>,
    pub truncated: bool,
    pub alt_structures: Vec<AltStructure>,
    pub selected_alt_structure: Option<AltStructure>,
    pub alt_entries: Vec<TocNode>,
    pub alt_truncated: bool,
}

#[derive(Debug, Serialize)]
pub struct NamedCategory {
    pub category_id: i64,
    pub title: String,
}

#[derive(Debug, Serialize)]
pub struct CurrentCategory {
    pub category_id: i64,
    pub title: String,
    pub short_desc: Option<String>,
    pub long_desc: Option<String>,
    pub path: Vec<NamedCategory>,
}

#[derive(Debug, Serialize)]
pub struct SubCategory {
    pub category_id: i64,
    pub title: String,
    pub has_children: bool,
    /// Books in this category and all its descendants.
    pub book_count: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_desc: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CategoryBook {
    pub book_id: i64,
    pub title: String,
    pub he_ref: Option<String>,
    pub is_base_book: bool,
    pub total_lines: i64,
    /// The app lists this book before the subcategories (`book.leadsShelf`, schema 8);
    /// the other books come after them.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub leads_shelf: bool,
}

#[derive(Debug, Serialize)]
pub struct CategoryView {
    pub current: Option<CurrentCategory>,
    pub subcategories: Vec<SubCategory>,
    pub books: Vec<CategoryBook>,
}

/// Escape `%` and `_` (and the `\` escape char) for a SQL LIKE pattern.
pub(crate) fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}
