//! The books behind the new index. It stores only book numbers, so titles, facet paths
//! and orders come from `seforim.db`; the user's own documents (`<index>/user`) are
//! described by the payload their index was committed with.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;

use crate::db::{Db, Era, FileVersion};

/// Facet roots that are filters of their own, beside the category tree.
const DIMENSIONS: &[&str] = &["author", "era", "base"];

/// The category the app files personal books under.
const USER_BOOKS: &str = "ספרים אישיים";

pub(super) struct Book {
    pub(super) title: String,
    /// `<category>/id:<n>` first, then the `/author`, `/era` and `/base` facets.
    facets: Vec<String>,
    generation: u32,
}

pub(super) struct Catalog {
    books: HashMap<u64, Book>,
    base_books: Vec<u64>,
    /// Titles of personal books, by their number in `user_books.db`.
    personal: HashMap<i64, String>,
}

impl Catalog {
    pub(super) fn load(db: &Db, index_dir: &Path, db_path: &Path) -> Result<Catalog> {
        let eras = db.eras()?;
        let inner = db.lock()?;
        let conn = &inner.conn;
        let categories = category_paths(conn)?;
        let mut authors: HashMap<i64, Vec<String>> = HashMap::new();
        let mut stmt = conn.prepare(
            "SELECT ba.bookId, a.name FROM book_author ba JOIN author a ON a.id = ba.authorId",
        )?;
        for row in stmt.query_map([], |r| Ok((r.get(0)?, r.get::<_, String>(1)?)))? {
            let (book, name) = row?;
            authors.entry(book).or_default().push(name);
        }
        let mut catalog = Catalog {
            books: HashMap::new(),
            base_books: Vec::new(),
            personal: personal_titles(index_dir, db_path),
        };
        let mut stmt = conn.prepare("SELECT id, title, categoryId, isBaseBook FROM book")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let (id, title): (i64, String) = (row.get(0)?, row.get(1)?);
            let category = categories.get(&row.get(2)?);
            let category = category.map(String::as_str).unwrap_or_default();
            let base: bool = row.get(3)?;
            let era = eras.get(&id).copied().unwrap_or(Era::Other);
            let tier = foundational_tier(category, &title);
            let mut facets = vec![format!("{category}/id:{id}")];
            for author in authors.get(&id).into_iter().flatten() {
                facets.push(format!("/author/{}", crate::server::facet_segment(author)));
            }
            if era != Era::Other {
                let name = crate::server::facet_segment(era.hebrew_name());
                facets.push(format!("/era/{name}"));
            }
            if base || tier.is_some() {
                facets.push("/base".to_string());
            }
            if base {
                catalog.base_books.push(id as u64);
            }
            let generation = tier.map_or(64 + u32::from(era.order()), |tier| tier - 1);
            catalog.books.insert(
                id as u64,
                Book {
                    title,
                    facets,
                    generation,
                },
            );
        }
        Ok(catalog)
    }

    pub(super) fn book(&self, id: u64) -> Option<&Book> {
        self.books.get(&id)
    }

    /// What to call a document of the user index.
    pub(super) fn user_title(&self, key: &str) -> String {
        if let Some(title) = key
            .strip_prefix("uid:")
            .and_then(|id| self.personal.get(&id.parse().ok()?))
        {
            return title.clone();
        }
        let name = key.rsplit(['/', '\\']).next().unwrap_or(key);
        match name.rsplit_once('.') {
            Some((stem, _)) if !stem.is_empty() && is_path(key) => stem.to_string(),
            _ => name.to_string(),
        }
    }

    pub(super) fn base_books(&self) -> &[u64] {
        &self.base_books
    }

    /// Each book's place in the generation order: the foundational works, then the other
    /// library books by era, then the user's.
    pub(super) fn generations(&self, user: &UserDocs) -> Vec<(u64, u32)> {
        let other = u32::from(Era::Other.order());
        let library = self.books.iter().map(|(id, book)| (*id, book.generation));
        let user = user.docs.values().map(|doc| {
            let source = if doc.key.starts_with("db:") { 2 } else { 1 };
            (doc.book_id, 64 + 32 * source + other)
        });
        library.chain(user).collect()
    }

    /// The books under `facets`: any of the paths within a dimension, all dimensions
    /// together. The path of a user document selects it alone. `None`: no filter.
    pub(super) fn filter(&self, facets: &[String], user: &UserDocs) -> Option<Vec<u64>> {
        if facets.is_empty() {
            return None;
        }
        let documents: HashSet<&String> = user.docs.values().flat_map(|d| &d.facets).collect();
        let mut groups: HashMap<&str, Vec<_>> = HashMap::new();
        for facet in facets {
            let path = segments(facet);
            let root = path.first().copied().unwrap_or_default();
            let group = if DIMENSIONS.contains(&root) { root } else { "" };
            // Compared whole: `a//b` and `a/b` have the same segments.
            let document = documents.get(facet).copied();
            groups.entry(group).or_default().push((document, path));
        }
        let passes = |book: &[String]| {
            groups.values().all(|paths| {
                book.iter().any(|facet| {
                    let parts = segments(facet);
                    paths.iter().any(|(document, path)| match document {
                        Some(document) => *document == facet,
                        None => parts.starts_with(path),
                    })
                })
            })
        };
        let library = self.books.iter().filter(|(_, book)| passes(&book.facets));
        let user = user.docs.values().filter(|doc| passes(&doc.facets));
        let mut out: Vec<u64> = library
            .map(|(id, _)| *id)
            .chain(user.map(|doc| doc.book_id))
            .collect();
        out.sort_unstable();
        Some(out)
    }

    /// The hits of each book (`counts`) added up per facet directly under `prefix`.
    pub(super) fn facet_counts(
        &self,
        counts: &[(u64, u64)],
        prefix: &str,
        user: &UserDocs,
    ) -> HashMap<String, u64> {
        let prefix = segments(prefix);
        let mut out = HashMap::new();
        for (book, hits) in counts {
            let facets = match (self.books.get(book), user.doc(*book)) {
                (Some(book), _) => &book.facets,
                (None, Some(doc)) => &doc.facets,
                (None, None) => continue,
            };
            let children: HashSet<String> = facets
                .iter()
                .map(|facet| segments(facet))
                .filter(|facet| facet.len() > prefix.len() && facet.starts_with(&prefix))
                .map(|facet| format!("/{}", facet[..=prefix.len()].join("/")))
                .collect();
            for child in children {
                *out.entry(child).or_default() += hits;
            }
        }
        out
    }

    /// A book's key as search results name it (`id:<n>`, or the user document's own).
    pub(super) fn key(&self, book: u64, user: &UserDocs) -> String {
        user.doc(book)
            .map_or_else(|| format!("id:{book}"), |doc| doc.key.clone())
    }
}

fn segments(facet: &str) -> Vec<&str> {
    // `\` parts a Windows path; in any other name it is a character like the rest.
    let key = facet
        .strip_prefix('/')
        .and_then(|facet| facet.strip_prefix(USER_BOOKS)?.strip_prefix('/'));
    let windows = key
        .is_some_and(|key| key.starts_with(r"\\") || matches!(key.get(1..3), Some(r":\" | ":/")));
    facet
        .split(|c| c == '/' || (windows && c == '\\'))
        .filter(|s| !s.is_empty())
        .collect()
}

/// Every category's facet path (`/תנ״ך/תורה`).
fn category_paths(conn: &Connection) -> Result<HashMap<i64, String>> {
    let mut stmt = conn.prepare("SELECT id, title, parentId FROM category")?;
    let categories: HashMap<i64, (String, Option<i64>)> = stmt
        .query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?
        .collect::<rusqlite::Result<_>>()?;
    let path = |id: i64| {
        let mut titles = Vec::new();
        let mut at = Some(id);
        while let Some((title, parent)) = at.and_then(|id| categories.get(&id)) {
            titles.push(title.as_str());
            // A cycle in the table must not hang the open.
            at = parent.filter(|_| titles.len() < 64);
        }
        titles
            .iter()
            .rev()
            .fold(String::new(), |path, title| path + "/" + title)
    };
    Ok(categories.keys().map(|id| (*id, path(*id))).collect())
}

/// The app's classification of foundational works (its `FoundationalBookClassifier`),
/// 1 (Tanakh) to 10 (Shulchan Aruch).
fn foundational_tier(category: &str, title: &str) -> Option<u32> {
    const COMMENTARY: &[&str] = &[
        "ראשונים",
        "אחרונים",
        "מחברי זמננו",
        "מפרשים",
        "תרגומים",
        "דרשות ודרושים",
        "ספרות עזר",
        "מסכתות קטנות",
        "מערכות ועניינים",
        "מפרשים על המסכתות הקטנות",
    ];
    const ZOHAR: &[&str] = &[
        "ספר הזהר",
        "זוהר חדש",
        "תקוני הזהר",
        "אדרא רבא",
        "אדרא זוטא",
        "ספרא דצניעותא",
    ];
    let category = category.replace('״', "\"").replace('׳', "'");
    let parts: Vec<&str> = category
        .split('/')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    if parts.iter().any(|p| COMMENTARY.contains(p)) {
        return None;
    }
    let commentary_title = || {
        title.contains(" על ")
            || ["פירוש ", "הערות ", "ביאור "]
                .iter()
                .any(|p| title.starts_with(p))
    };
    match parts.as_slice() {
        ["תנ\"ך", "תורה" | "נביאים" | "כתובים"] => Some(1),
        ["משנה", order] if order.starts_with("סדר ") => Some(2),
        ["תלמוד בבלי", order] if order.starts_with("סדר ") => Some(3),
        ["תלמוד ירושלמי", order] if order.starts_with("סדר ") => Some(4),
        ["מדרש", "הלכה"] if !commentary_title() => Some(5),
        ["מדרש", "אגדה"] if !commentary_title() => Some(6),
        ["קבלה", "זהר"] if ZOHAR.contains(&title) => Some(7),
        ["הלכה", "משנה תורה", book] if book.starts_with("ספר ") || *book == "הקדמה" => {
            Some(8)
        }
        ["הלכה", "טור"] => Some(9),
        ["הלכה", "שולחן ערוך"] => Some(10),
        _ => None,
    }
}

/// Titles from the app's `user_books.db`, read once and closed; without it a personal
/// book goes by its key.
fn personal_titles(index_dir: &Path, db_path: &Path) -> HashMap<i64, String> {
    let near = [
        index_dir.parent(),
        db_path.parent(),
        db_path.parent().and_then(Path::parent),
    ];
    let path = near
        .into_iter()
        .flatten()
        .flat_map(|dir| {
            [
                dir.join("databases/user_books.db"),
                dir.join("user_books.db"),
            ]
        })
        .find(|path| path.is_file());
    path.and_then(|path| {
        read_titles(&path)
            .map_err(|e| eprintln!("otzaria-mcp: cannot read {}: {e:#}", path.display()))
            .ok()
    })
    .unwrap_or_default()
}

fn read_titles(path: &Path) -> Result<HashMap<i64, String>> {
    let read = |path: &Path, flags: OpenFlags| -> rusqlite::Result<HashMap<i64, String>> {
        let conn = Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let mut stmt = conn.prepare("SELECT id, title FROM book")?;
        let titles = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        titles.collect()
    };
    // The file's version, when no log holds changes to it.
    let settled = || {
        let log = |suffix| std::fs::metadata(crate::idle::sidecar(path, suffix));
        let pending = |suffix| log(suffix).is_ok_and(|log| log.len() > 0);
        let whole = !pending("-wal") && !pending("-journal");
        whole.then(|| FileVersion::read(path).ok()).flatten()
    };
    // An ordinary read of a WAL database leaves `-shm` and `-wal` beside it; an immutable
    // one does not, and holds when nothing was written meanwhile.
    if let (Some(before), Some(name)) = (settled(), path.to_str()) {
        let name = name
            .replace('%', "%25")
            .replace('?', "%3f")
            .replace('#', "%23");
        let uri = format!("file:{name}?immutable=1");
        let titles = read(Path::new(&uri), OpenFlags::SQLITE_OPEN_URI);
        if settled() == Some(before) {
            return Ok(titles?);
        }
    }
    Ok(read(path, OpenFlags::empty())?)
}

// ── the user index ───────────────────────────────────────────────────────────

/// Where the user index's numbers start: book `BASE + no`, line
/// `BASE + (no << LINE_BITS) + line`.
const BASE: u64 = 1 << 62;
const LINE_BITS: u32 = 22;

pub(super) fn is_user(id: u64) -> bool {
    id >= BASE
}

pub(super) struct UserDoc {
    /// The app's key of the document, as search results give it: its path, or
    /// `uid:<n>` / `db:<slug>:<n>` / `ext:<…>`.
    pub(super) key: String,
    book_id: u64,
    facets: Vec<String>,
    /// Its text is kept in the user index.
    pub(super) stored: bool,
    lines: u64,
    /// (first line, locator): the page of a PDF's lines.
    locators: Vec<(u64, u64)>,
}

impl UserDoc {
    pub(super) fn is_pdf(&self) -> bool {
        self.key.to_lowercase().ends_with(".pdf")
    }

    pub(super) fn lines(&self) -> u64 {
        self.lines
    }
}

/// The app's key of a stored one, as its `appUserKey` reads it: `%`, `\` and the `/`s the
/// index would drop are stored escaped.
fn app_key(stored: &str) -> String {
    let key = stored.strip_prefix('/').unwrap_or(stored);
    // `%25` last: a `%` it gives starts no other escape.
    key.replace("%2F", "/")
        .replace("%5C", "\\")
        .replace("%25", "%")
}

/// Whether a document's key is a path.
fn is_path(key: &str) -> bool {
    !["uid:", "db:", "ext:"].iter().any(|s| key.starts_with(s))
}

/// A line of a user document.
pub(super) struct UserLine<'a> {
    pub(super) doc: &'a UserDoc,
    pub(super) line: u64,
    /// The page (from 0) of a PDF's line.
    pub(super) locator: u64,
}

#[derive(Default)]
pub(super) struct UserDocs {
    docs: HashMap<u64, UserDoc>,
}

impl UserDocs {
    /// Read the registry the user index was committed with.
    pub(super) fn parse(payload: &str) -> Result<UserDocs> {
        #[derive(Deserialize)]
        struct Registry {
            docs: HashMap<String, Entry>,
        }
        #[derive(Deserialize)]
        struct Entry {
            no: u64,
            #[serde(default)]
            stored: bool,
            #[serde(default)]
            lines: u64,
            #[serde(default)]
            loc: Vec<(u64, u64)>,
        }
        let registry: Registry =
            serde_json::from_str(payload).context("the user index's documents registry")?;
        let docs = registry.docs.into_iter().map(|(stored, entry)| {
            let key = app_key(&stored);
            let doc = UserDoc {
                book_id: BASE + entry.no,
                facets: vec![format!("/{USER_BOOKS}/{key}")],
                key,
                stored: entry.stored,
                lines: entry.lines,
                locators: entry.loc,
            };
            (doc.book_id, doc)
        });
        Ok(UserDocs {
            docs: docs.collect(),
        })
    }

    pub(super) fn doc(&self, book_id: u64) -> Option<&UserDoc> {
        self.docs.get(&book_id)
    }

    pub(super) fn line(&self, line_id: u64) -> Option<UserLine<'_>> {
        let at = line_id.checked_sub(BASE)?;
        let doc = self.docs.get(&(BASE + (at >> LINE_BITS)))?;
        let line = at & ((1 << LINE_BITS) - 1);
        let run = doc.locators.partition_point(|(first, _)| *first <= line);
        Some(UserLine {
            doc,
            line,
            locator: run.checked_sub(1).map_or(0, |i| doc.locators[i].1),
        })
    }

    /// The ids of up to two lines before and two after `line_id` in its document.
    pub(super) fn neighbours(&self, line_id: u64) -> (Vec<u64>, Vec<u64>) {
        let Some(at) = self.line(line_id) else {
            return (Vec::new(), Vec::new());
        };
        let first = line_id - at.line;
        let ids = |lines: std::ops::Range<u64>| lines.map(|line| first + line).collect();
        (
            ids(at.line.saturating_sub(2)..at.line),
            ids(at.line + 1..(at.line + 3).min(at.doc.lines)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foundational_works_are_told_from_their_commentaries() {
        for (category, title, tier) in [
            ("/תנ״ך/תורה", "בראשית", Some(1)),
            ("/תנ״ך/ראשונים/תורה", "רש\"י", None),
            ("/תלמוד בבלי/סדר מועד", "שבת", Some(3)),
            ("/מדרש/אגדה", "בראשית רבה", Some(6)),
            ("/מדרש/אגדה", "מתנות כהונה על בראשית רבה", None),
            ("/הלכה/משנה תורה/ספר זמנים", "הלכות שבת", Some(8)),
            ("/הלכה/משנה תורה/מפרשים", "מגיד משנה", None),
            ("", "ספר", None),
        ] {
            assert_eq!(
                foundational_tier(category, title),
                tier,
                "{category} {title}"
            );
        }
    }

    #[test]
    fn stored_keys_are_read_as_the_app_reads_them() {
        for (stored, key) in [
            ("%2FUsers/x/real%25name.pdf", "/Users/x/real%name.pdf"),
            ("C:%5Cספרים%5Ca 100%2525.pdf", r"C:\ספרים\a 100%25.pdf"),
            ("C:/ספרים/a.pdf", "C:/ספרים/a.pdf"),
            ("%5C%5Cserver%5Cshare%5Cb.pdf", r"\\server\share\b.pdf"),
            ("a/%2Fb%2F", "a//b/"),
            ("%252F", "%2F"),
            ("uid:7", "uid:7"),
            ("db:slug:3", "db:slug:3"),
            ("ext:https:/%2Fsite/%2Fx", "ext:https://site//x"),
            ("כותרת|/מדף|txt|C:%5Ca.txt", r"כותרת|/מדף|txt|C:\a.txt"),
            // the app writes no other escape, and leaves what is not one
            ("/%2FUsers/a.pdf", "/Users/a.pdf"),
            ("%2f %5c %41 %2 %", "%2f %5c %41 %2 %"),
        ] {
            assert_eq!(app_key(stored), key);
        }
    }

    #[test]
    fn user_lines_are_found_by_their_number() {
        let docs = UserDocs::parse(
            r#"{"docs":{"/b/x.pdf":{"no":3,"stored":true,"stamp":"s","lines":4,"loc":[[0,0],[2,5]]}}}"#,
        )
        .unwrap();
        let id = |line: u64| BASE + (3 << LINE_BITS) + line;
        let at = docs.line(id(3)).unwrap();
        assert_eq!((at.line, at.locator, at.doc.is_pdf()), (3, 5, true));
        assert_eq!(docs.line(id(1)).unwrap().locator, 0);
        assert!(docs.line(BASE + (4 << LINE_BITS)).is_none());
        assert!(docs.line(17).is_none());
        assert_eq!(docs.neighbours(id(1)), (vec![id(0)], vec![id(2), id(3)]));
    }
}
