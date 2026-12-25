//! Full-text search in the index the app writes with SeforimSearchEngine:
//! `<index>/library` (one line of `seforim.db` per document) and beside it
//! `<index>/user` (personal books, attached databases and PDFs).
//!
//! The index keeps words, positions and book numbers only. Everything else is this
//! module's part, as it is the app's: the query's words and options ([`query`],
//! [`lexicons`]), the books ([`catalog`]) and the lines' text ([`lines`]).
//!
//! The index belongs to the app: it is opened read-only (no merge, no repair), for
//! searches only, and closed once idle, since rebuilding it in another layout needs every
//! other program's handle closed.

mod catalog;
mod lexicons;
mod lines;
mod query;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, TryLockError, Weak};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Context, Result};
use regex::Regex;
use search_engine::api::search_engine::{
    FacetCount, MergedSibling, ResultGrouping, SearchPageResult, SearchResult, TextStatus,
};
use seforim_engine::{
    CancelToken, Error, LineIndex, OpenFlags, PlacedHit, ResultsOrder, Snippet, SnippetSession,
    LINE_FLAG_NO_CROSS, LINE_PART_BREAK, SNIPPET_FLAG_LEADING_ELLIPSIS,
    SNIPPET_FLAG_TRAILING_ELLIPSIS,
};

use crate::db::Db;
use crate::search::{parse_grouping, parse_order, IndexInfo, SearchRequest, UNKNOWN_SEGMENT};
use catalog::{is_user, Catalog, UserDocs};
use lexicons::Lexicons;

const ENGINE_VERSION: &str = "seforim-engine 0.3.1";

/// The longest search: an MCP client commonly waits a minute, and until a search ends no
/// other one runs and the app cannot replace the index.
const SEARCH_TIME: Duration = Duration::from_secs(45);

/// How long an unused index stays open.
const IDLE: Duration = Duration::from_secs(3);

/// Siblings listed on a grouped hit.
const MERGED_SIBLINGS: usize = 10;

/// Characters shown of a line whose match is no longer found in it.
const STALE_LINE_CHARS: usize = 400;

/// The user index's field that holds a line's text.
const USER_TEXT: &str = "doc_text";

/// Whether `index_dir` holds an index of the new engine.
pub(crate) fn is_index(index_dir: &Path) -> bool {
    library_dir(index_dir).join("meta.json").is_file()
}

/// Files whose change means a new version of the index.
pub(crate) fn version_files(index_dir: &Path) -> [PathBuf; 2] {
    [library_dir(index_dir), user_dir(index_dir)].map(|dir| dir.join("meta.json"))
}

fn library_dir(index_dir: &Path) -> PathBuf {
    index_dir.join("library")
}

fn user_dir(index_dir: &Path) -> PathBuf {
    index_dir.join("user")
}

pub(crate) struct Index {
    slot: Arc<Slot>,
    db: Db,
    catalog: Catalog,
    lexicons: Lexicons,
}

/// One result: the hit shown, and the others under the same heading.
struct Card {
    hit: PlacedHit,
    merged_count: usize,
    siblings: Vec<PlacedHit>,
}

impl Index {
    pub(crate) fn open(
        index_dir: &Path,
        lexical_db: Option<&Path>,
        db_path: &Path,
        dictionaries_dir: Option<&Path>,
    ) -> Result<(Index, IndexInfo)> {
        let db = Db::open_file(db_path, false)
            .with_context(|| format!("opening {}", db_path.display()))?;
        let index = Index {
            catalog: Catalog::load(&db, index_dir, db_path)?,
            db,
            lexicons: Lexicons::open(lexical_db, dictionaries_dir),
            slot: Slot::new(index_dir, db_path),
        };
        let mut status = "compatible".to_string();
        let mut documents = 0;
        index.with_handles(|open| {
            documents = open.library.num_lines()?;
            let payload = open.library.committed_payload().map_err(failed)?;
            if !index.is_of_this_database(&payload.unwrap_or_default(), db_path)? {
                status.push_str(
                    "; the app has not matched it to this seforim.db yet: some results may be \
                     stale or unavailable",
                );
            }
            match &open.user {
                Some(Ok(user)) => documents += user.num_lines()?,
                Some(Err(e)) => status.push_str(&format!("; personal books not searched: {e}")),
                None => {}
            }
            Ok(())
        })?;
        let info = IndexInfo {
            path: index_dir.to_string_lossy().into_owned(),
            status,
            found_schema_version: None, // the index does not record its format
            engine_schema_version: seforim_engine::INDEX_FORMAT,
            engine_version: ENGINE_VERSION.to_string(),
            documents,
            lexical_dictionary: index.lexicons.lexical.is_some(),
            translation_dictionary: true,
            acronyms_dictionary: true,
            translation_source: index.lexicons.translation_list.source(),
            acronyms_source: index.lexicons.acronym_list.source(),
            line_source: db_path.to_string_lossy().into_owned(),
        };
        Ok((index, info))
    }

    /// Whether the app last updated the index from `seforim.db` as it is now: it records the
    /// file's size and modification time (`5090148352|2026-12-23T18:54:57.089899Z`).
    fn is_of_this_database(&self, payload: &str, db_path: &Path) -> Result<bool> {
        #[derive(serde::Deserialize)]
        struct Payload {
            db: String,
        }
        let Ok(recorded) = serde_json::from_str::<Payload>(payload) else {
            return Ok(true); // not recorded
        };
        let file = db_path.metadata()?;
        let since = file.modified()?.duration_since(std::time::UNIX_EPOCH)?;
        // To the second: not every platform gives the app more.
        let time: String = self.db.lock()?.conn.query_row(
            "SELECT strftime('%Y-%m-%dT%H:%M:%S', ?1, 'unixepoch')",
            [since.as_secs() as i64],
            |row| row.get(0),
        )?;
        Ok(recorded.db.starts_with(&format!("{}|{time}", file.len())))
    }

    /// Whether the database the lines are read from is open now.
    pub(crate) fn line_source_open(&self) -> bool {
        self.db.is_open()
    }

    fn with_handles<T>(&self, run: impl FnOnce(&Handles) -> Result<T>) -> Result<T> {
        crate::search::ensure_not_updating(&self.slot.db_path)?;
        let mut state = self.slot.lock();
        if state.open.is_none() {
            state.open = Some(Handles::open(&self.slot.index_dir)?);
        }
        let result = run(state.open.as_ref().expect("just opened"));
        state.last_used = Instant::now();
        result
    }

    /// The engine's options for `req`; `None` when it has no word to search.
    fn options(
        &self,
        req: &SearchRequest,
        docs: &UserDocs,
    ) -> Result<Option<seforim_engine::SearchOptions>> {
        let options = query::search_options(req, &self.lexicons)?;
        Ok(options.map(|mut options| {
            options.books = self.catalog.filter(&req.facets, docs);
            options
        }))
    }

    pub(crate) fn search(&self, req: &SearchRequest) -> Result<SearchPageResult> {
        use search_engine::api::search_engine::ResultsOrder as Order;
        let order = parse_order(&req.order)?;
        let grouping = parse_grouping(&req.grouping)?;
        ensure!(
            !matches!(grouping, Some(ResultGrouping::IdenticalText)),
            "grouping 'identical_text' is not available with this library's search index: \
             the app no longer stores what it needs (use 'same_section' or 'none')"
        );
        self.with_handles(|open| {
            let Some(mut options) = self.options(req, &open.docs)? else {
                return Ok(SearchPageResult {
                    total_count: 0,
                    results: Vec::new(),
                    truncated: false,
                    group_count: grouping.map(|_| 0),
                });
            };
            match order {
                Order::Catalogue => options.order = ResultsOrder::Catalog,
                Order::Relevance => {
                    options.order = ResultsOrder::Relevance;
                    options.base_books = self.catalog.base_books().to_vec();
                }
                Order::Generation => {
                    options.order = ResultsOrder::Generation;
                    options.book_generations = self.catalog.generations(&open.docs);
                }
            }
            let mut found = within(SEARCH_TIME, |cancel| {
                open.library
                    .search_options_cancellable(&options, Some(cancel))
            })?;
            let truncated = found.truncated();
            let total = found.hits.len();
            let hits = std::mem::take(&mut found.hits);
            let page = (req.offset as usize, req.limit as usize);
            let (cards, groups) = match grouping {
                None => {
                    let hits = hits.into_iter().skip(page.0).take(page.1);
                    (hits.map(Card::single).collect(), None)
                }
                Some(_) => {
                    let (cards, groups) = self.group(hits, &open.docs, page)?;
                    (cards, Some(groups))
                }
            };
            Ok(SearchPageResult {
                total_count: count(total),
                results: self.results(open, &mut found.session, cards)?,
                truncated,
                group_count: groups.map(count),
            })
        })
    }

    /// Hits per facet directly under `prefix`.
    pub(crate) fn facet_counts(
        &self,
        req: &SearchRequest,
        prefix: &str,
    ) -> Result<Vec<FacetCount>> {
        self.with_handles(|open| {
            let books = self.count(req, open)?;
            let counts = self.catalog.facet_counts(&books, prefix, &open.docs);
            Ok(counts
                .into_iter()
                .map(|(path, count)| FacetCount { path, count })
                .collect())
        })
    }

    /// Hits per book key.
    pub(crate) fn count_by_book(&self, req: &SearchRequest) -> Result<HashMap<String, u32>> {
        self.with_handles(|open| {
            let books = self.count(req, open)?.into_iter();
            Ok(books
                .map(|(book, hits)| (self.catalog.key(book, &open.docs), count(hits as usize)))
                .collect())
        })
    }

    fn count(&self, req: &SearchRequest, open: &Handles) -> Result<Vec<(u64, u64)>> {
        let Some(options) = self.options(req, &open.docs)? else {
            return Ok(Vec::new());
        };
        let count = within(SEARCH_TIME, |cancel| {
            open.library.count_options(&options, Some(cancel))
        })?;
        Ok(count.books)
    }

    /// The page `(offset, limit)` of `hits` grouped by heading (a PDF: by page), and the
    /// number of groups. A group stands where its first hit does.
    fn group(
        &self,
        hits: Vec<PlacedHit>,
        docs: &UserDocs,
        (offset, limit): (usize, usize),
    ) -> Result<(Vec<Card>, usize)> {
        #[derive(PartialEq, Eq, Hash)]
        enum Key {
            Section(u64, i64),
            Page(u64, u64),
            Alone(u64),
        }
        let library = hits.iter().map(|h| h.line_id).filter(|id| !is_user(*id));
        let sections = lines::sections(&self.db, library)?;
        let mut order: HashMap<Key, usize> = HashMap::new();
        let mut cards: Vec<Card> = Vec::new();
        for hit in hits {
            let key = match (docs.line(hit.line_id), sections.get(&hit.line_id)) {
                (Some(at), _) => Key::Page(hit.book_id, at.locator),
                (None, Some(section)) => Key::Section(hit.book_id, *section),
                (None, None) => Key::Alone(hit.line_id),
            };
            let next = order.len();
            let group = *order.entry(key).or_insert(next);
            if group < offset || group >= offset.saturating_add(limit) {
                continue;
            }
            match cards.get_mut(group - offset) {
                None => cards.push(Card::single(hit)),
                Some(card) => {
                    card.merged_count += 1;
                    if card.siblings.len() < MERGED_SIBLINGS {
                        card.siblings.push(hit);
                    }
                }
            }
        }
        Ok((cards, order.len()))
    }

    fn results(
        &self,
        open: &Handles,
        session: &mut SnippetSession,
        cards: Vec<Card>,
    ) -> Result<Vec<SearchResult>> {
        // The lines of `hits` by where they are kept: the library's with their books, and
        // the user's.
        let split = |lines: Vec<(u64, u64)>| -> (Vec<(u64, u64)>, Vec<u64>) {
            let (user, library): (Vec<_>, Vec<_>) =
                lines.into_iter().partition(|(id, _)| is_user(*id));
            (library, user.into_iter().map(|(id, _)| id).collect())
        };
        let hits = || cards.iter().map(|card| &card.hit);
        let shown = hits().map(|hit| (hit.line_id, hit.book_id));
        let next = hits().filter_map(|hit| Some((hit.next_line_id?, hit.book_id)));
        let siblings = cards.iter().flat_map(|card| &card.siblings);
        let (shown, user) = split(shown.chain(next).collect());
        let (siblings, user_siblings) =
            split(siblings.map(|hit| (hit.line_id, hit.book_id)).collect());
        let lines = lines::read(&self.db, &shown, true)?;
        let sibling_lines = lines::read(&self.db, &siblings, false)?;
        let user_texts = open.user_texts(&user)?;
        let headings = open.user_headings([user, user_siblings].concat())?;
        let text = |id: u64| -> Option<&str> {
            let line = lines.get(&id).and_then(|line| line.text.as_deref());
            line.or_else(|| user_texts.get(&id).map(String::as_str))
        };

        // Each hit's text with that of the line its match may continue to.
        let texts: Vec<Option<(&str, Option<&str>)>> = cards
            .iter()
            .map(|card| {
                Some((
                    text(card.hit.line_id)?,
                    card.hit.next_line_id.and_then(text),
                ))
            })
            .collect();
        let known: Vec<(&str, Option<&str>)> = texts.iter().copied().flatten().collect();
        let mut snippets = session
            .try_locate_pairs(&known)
            .map_err(failed)?
            .into_iter();

        let mut results = Vec::with_capacity(cards.len());
        for (card, texts) in cards.iter().zip(texts) {
            let id = card.hit.line_id;
            let (mut text, mut continues) = (String::new(), false);
            let text_status = if let Some((line, next)) = texts {
                match snippets.next().flatten() {
                    Some(snippet) => {
                        let short = card.hit.next_line_id.is_none()
                            && snippet.is_short(query::CONTEXT_WORDS);
                        let around = if short {
                            self.context(open, id)?
                        } else {
                            Default::default()
                        };
                        text = highlighted(line, next, &snippet, &around);
                        continues = snippet.break_at.is_some();
                        TextStatus::Ok
                    }
                    None => {
                        text = plain(line).chars().take(STALE_LINE_CHARS).collect();
                        TextStatus::Stale
                    }
                }
            } else if lines.get(&id).is_some_and(|line| line.restricted) {
                TextStatus::Ok
            } else {
                TextStatus::Unavailable
            };
            let place = self.place(open, &card.hit, &lines, &headings);
            let merged = card.siblings.iter();
            results.push(SearchResult {
                title: place.title,
                reference: place.reference,
                text,
                id,
                segment: place.segment,
                is_pdf: place.is_pdf,
                file_path: place.file_path,
                merged_count: count(card.merged_count),
                merged: merged
                    .map(|hit| self.place(open, hit, &sibling_lines, &headings))
                    .collect(),
                text_status,
                continues_to_next_line: continues,
            });
        }
        Ok(results)
    }

    /// Where a hit is, as search results name it.
    fn place(
        &self,
        open: &Handles,
        hit: &PlacedHit,
        lines: &HashMap<u64, lines::Line>,
        user_headings: &HashMap<u64, String>,
    ) -> MergedSibling {
        let mut place = MergedSibling {
            title: String::new(),
            reference: String::new(),
            id: hit.line_id,
            segment: UNKNOWN_SEGMENT,
            is_pdf: false,
            file_path: String::new(),
        };
        if let Some(at) = open.docs.line(hit.line_id) {
            place.title = self.catalog.user_title(&at.doc.key);
            place.is_pdf = at.doc.is_pdf();
            place.file_path = at.doc.key.clone();
            if place.is_pdf {
                place.segment = at.locator;
                place.reference = format!("{}, עמוד {}", place.title, at.locator + 1);
            } else {
                place.segment = at.line;
                let headings = user_headings.get(&hit.line_id);
                place.reference = headings.unwrap_or(&place.title).clone();
            }
        } else if !is_user(hit.line_id) {
            if let Some(book) = self.catalog.book(hit.book_id) {
                place.title = book.title.clone();
            }
            place.file_path = self.catalog.key(hit.book_id, &open.docs);
            if let Some(line) = lines.get(&hit.line_id) {
                place.segment = line.index as u64;
                let headings = line.reference.as_ref();
                place.reference = headings.unwrap_or(&place.title).clone();
            }
        }
        place
    }

    /// The lines around a short one.
    fn context(&self, open: &Handles, id: u64) -> Result<(String, String)> {
        if !is_user(id) {
            return lines::context(&self.db, id);
        }
        let (before, after) = open.docs.neighbours(id);
        let texts = open.user_texts(&[before.as_slice(), &after].concat())?;
        let join = |ids: &[u64]| {
            let texts = ids.iter().filter_map(|id| texts.get(id));
            let texts: Vec<&str> = texts
                .map(String::as_str)
                .filter(|t| !t.is_empty())
                .collect();
            texts.join(" ")
        };
        Ok((join(&before), join(&after)))
    }
}

impl Card {
    fn single(hit: PlacedHit) -> Card {
        Card {
            hit,
            merged_count: 1,
            siblings: Vec::new(),
        }
    }
}

fn count(n: usize) -> u32 {
    n.try_into().unwrap_or(u32::MAX)
}

/// Runs `search`, and has the engine stop it when it takes longer than `limit`.
fn within<T>(
    limit: Duration,
    search: impl FnOnce(CancelToken) -> std::result::Result<T, Error>,
) -> Result<T> {
    let cancel = CancelToken::new();
    let timer = cancel.clone();
    let (finished, wait) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        if wait.recv_timeout(limit) == Err(RecvTimeoutError::Timeout) {
            timer.cancel();
        }
    });
    let found = search(cancel);
    drop(finished);
    found.map_err(|e| match e {
        Error::Cancelled => anyhow!(
            "the search was stopped after {} seconds: search for fewer words, longer ones, \
             or without options that match many forms, such as partial_word",
            limit.as_secs()
        ),
        e => failed(e),
    })
}

fn failed(e: Error) -> anyhow::Error {
    anyhow!("search in the library index failed: {e}")
}

// ── snippets ─────────────────────────────────────────────────────────────────

/// `html` with its line breaks and part breaks as spaces.
fn plain(html: &str) -> String {
    static BREAK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)<br\s*/?>|[\n\x1F]").expect("a valid pattern"));
    debug_assert_eq!(LINE_PART_BREAK, '\u{1F}');
    BREAK.replace_all(html, " ").into_owned()
}

/// The snippet with the previous engine's markup: `<font color=red>` around matched
/// words, `<br>` where the match continues to the next line.
fn highlighted(
    line: &str,
    next: Option<&str>,
    snippet: &Snippet,
    (before, after): &(String, String),
) -> String {
    let mut units: Vec<u16> = line.encode_utf16().collect();
    if snippet.break_at.is_some() {
        units.push(u16::from(b'\n'));
        units.extend(next.unwrap_or_default().encode_utf16());
    }
    let end = snippet.end.min(units.len());
    let slice = |from: usize, to: usize| {
        let text = |from: usize, to: usize| {
            let (from, to) = (from.min(end), to.min(end));
            plain(&String::from_utf16_lossy(&units[from..to.max(from)]))
        };
        match snippet.break_at {
            Some(at) if from <= at && at < to => text(from, at) + "<br>" + &text(at + 1, to),
            _ => text(from, to),
        }
    };

    let mut out = String::new();
    if !before.is_empty() {
        out.push_str(&plain(before));
        out.push(' ');
    }
    if snippet.flags & SNIPPET_FLAG_LEADING_ELLIPSIS != 0 {
        out.push_str("... ");
    }
    // A window may open inside a tag: start after it.
    let mut at = snippet.start.min(end);
    let first = units[at..end]
        .iter()
        .position(|u| *u == u16::from(b'<') || *u == u16::from(b'>'));
    if let Some(i) = first.filter(|i| units[at + i] == u16::from(b'>')) {
        at += i + 1;
    }
    // Where a tag opens in a range that ends before it closes.
    let half_tag = |from: usize, to: usize| {
        let tag = |unit: &u16| *unit == u16::from(b'<') || *unit == u16::from(b'>');
        let last = units[from..to].iter().rposition(tag);
        last.filter(|i| units[from + i] == u16::from(b'<'))
            .map(|i| from + i)
    };
    let mut marks: Vec<(usize, usize)> = snippet
        .marks
        .as_chunks::<{ seforim_engine::MARK_STRIDE }>()
        .0
        .iter()
        .map(|[start, len, _]| (*start as usize, (start + len) as usize))
        .collect();
    marks.sort_unstable();
    for (from, to) in marks {
        if from < at || to > end {
            continue;
        }
        // The mark of a line's last word may reach into the tag after it.
        let to = half_tag(from, to).unwrap_or(to);
        out.push_str(&slice(at, from));
        out.push_str("<font color=red>");
        out.push_str(&slice(from, to));
        out.push_str("</font>");
        at = to;
    }
    out.push_str(&slice(at, half_tag(at, end).unwrap_or(end)));
    if snippet.flags & SNIPPET_FLAG_TRAILING_ELLIPSIS != 0 {
        out.push_str(" ...");
    }
    if !after.is_empty() {
        out.push(' ');
        out.push_str(&plain(after));
    }
    out
}

// ── the open index ───────────────────────────────────────────────────────────

struct Handles {
    library: LineIndex,
    /// The user index, or why it cannot be searched. `None`: there is none.
    user: Option<Result<Arc<LineIndex>, String>>,
    docs: UserDocs,
}

impl Handles {
    fn open(index_dir: &Path) -> Result<Handles> {
        ensure!(
            is_index(index_dir),
            "there is no search index at {} now; retry when the app has built it",
            index_dir.display()
        );
        let library = open_read_only(&library_dir(index_dir))?;
        ensure!(
            library.committed_payload().map_err(failed)?.is_some(),
            "the app is still building the search index at {}; retry when it finishes",
            index_dir.display()
        );
        let mut handles = Handles {
            library,
            user: None,
            docs: UserDocs::default(),
        };
        let user = user_dir(index_dir);
        if user.join("meta.json").is_file() {
            handles.user = Some(match handles.attach(&user) {
                Ok((user, docs)) => {
                    handles.docs = docs;
                    Ok(user)
                }
                Err(e) => {
                    eprintln!("otzaria-mcp: personal books are not searched: {e:#}");
                    Err(format!("{e:#}"))
                }
            });
        }
        Ok(handles)
    }

    fn attach(&self, dir: &Path) -> Result<(Arc<LineIndex>, UserDocs)> {
        let user = Arc::new(open_read_only(dir)?);
        let docs = match user.committed_payload().map_err(failed)? {
            Some(payload) => UserDocs::parse(&payload)?,
            None => UserDocs::default(),
        };
        self.library
            .attach_peers(vec![user.clone()])
            .map_err(failed)?;
        Ok((user, docs))
    }

    /// The kept text of user lines, by id.
    fn user_texts(&self, ids: &[u64]) -> Result<HashMap<u64, String>> {
        let stored = |id: &u64| self.docs.line(*id).is_some_and(|at| at.doc.stored);
        let ids: HashSet<u64> = ids.iter().copied().filter(stored).collect();
        let ids: Vec<u64> = ids.into_iter().collect();
        let (Some(Ok(user)), false) = (&self.user, ids.is_empty()) else {
            return Ok(HashMap::new());
        };
        let texts = user.stored_text(USER_TEXT, &ids).map_err(failed)?;
        let texts = ids.into_iter().zip(texts);
        Ok(texts.filter_map(|(id, text)| Some((id, text?))).collect())
    }

    /// The path of headings each line of a text book is under, outermost first, by the
    /// previous engine's rule. Lines under no heading are absent.
    fn user_headings(&self, mut ids: Vec<u64>) -> Result<HashMap<u64, String>> {
        let mut paths = HashMap::new();
        let Some(Ok(user)) = &self.user else {
            return Ok(paths);
        };
        ids.sort_unstable();
        ids.dedup();
        let mut at = 0;
        while let Some(first) = ids.get(at).copied() {
            let Some(line) = self.docs.line(first).filter(|line| !line.doc.is_pdf()) else {
                at += 1;
                continue;
            };
            let start = first - line.line;
            let end = start + line.doc.lines();
            let of_book = ids[at..].partition_point(|id| *id < end).max(1);
            let hits = &ids[at..at + of_book];
            at += of_book;
            let above: Vec<u64> = (start..=hits[hits.len() - 1]).collect();
            let flags = user.column_values("line_flags", &above).map_err(failed)?;
            let marked = |flags: &Vec<u64>| flags.iter().any(|f| f & LINE_FLAG_NO_CROSS != 0);
            let headings = above.iter().zip(&flags).filter(|(_, flags)| marked(flags));
            let headings: Vec<u64> = headings.map(|(id, _)| *id).collect();
            let texts = self.user_texts(&headings)?;
            let mut trail: Vec<&str> = Vec::new();
            let mut headings = headings.iter().peekable();
            for hit in hits {
                while let Some(heading) = headings.next_if(|id| *id <= hit) {
                    if let Some(text) = texts.get(heading) {
                        // A heading takes the place of the last one with the same tag.
                        let same = |above: &&str| above.get(..4) == text.get(..4);
                        trail.truncate(trail.iter().position(same).unwrap_or(trail.len()));
                        trail.push(text);
                    }
                }
                let path: Vec<String> = trail.iter().map(|text| heading_text(text)).collect();
                if !path.is_empty() {
                    paths.insert(*hit, path.join(", "));
                }
            }
        }
        Ok(paths)
    }

    fn close(self) {
        drop(self.user);
        self.library.close_wait();
    }
}

fn heading_text(html: &str) -> String {
    let text = crate::text::strip_html_tags(html);
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn open_read_only(dir: &Path) -> Result<LineIndex> {
    // `no_merge` also leaves out the background read of the whole dictionary at open.
    let flags = OpenFlags {
        read_only: true,
        no_merge: true,
        warm: false,
    };
    match LineIndex::open_ex(dir, flags) {
        Ok(index) => Ok(index),
        Err(Error::Busy(_)) => bail!(
            "the app is replacing the search index at {}; retry in a moment",
            dir.display()
        ),
        // Readers take turns on this file, which the app leaves in every index.
        Err(e) if !dir.join(".tantivy-meta.lock").exists() => bail!(
            "the search index at {} cannot be opened: {e}. Its .tantivy-meta.lock is missing \
             and cannot be created: make the folder writable, or copy the index with that file",
            dir.display()
        ),
        Err(e) => bail!(
            "the search index at {} cannot be read by {ENGINE_VERSION} (index format {}): {e}. \
             Update otzaria-mcp to the version that matches the app",
            dir.display(),
            seforim_engine::INDEX_FORMAT,
        ),
    }
}

struct Slot {
    index_dir: PathBuf,
    db_path: PathBuf,
    state: Mutex<State>,
}

struct State {
    open: Option<Handles>,
    last_used: Instant,
}

static SLOTS: Mutex<Vec<Weak<Slot>>> = Mutex::new(Vec::new());

impl Slot {
    /// A closed slot, followed by the idle reaper.
    fn new(index_dir: &Path, db_path: &Path) -> Arc<Slot> {
        let slot = Arc::new(Slot {
            index_dir: index_dir.to_path_buf(),
            db_path: db_path.to_path_buf(),
            state: Mutex::new(State {
                open: None,
                last_used: Instant::now(),
            }),
        });
        let mut slots = SLOTS.lock().unwrap_or_else(PoisonError::into_inner);
        slots.push(Arc::downgrade(&slot));
        drop(slots);
        crate::idle::start();
        slot
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Close the index when unused for `idle`, or at once during a library update; never
    /// while a search runs.
    fn release(&self, idle: Duration) -> bool {
        let mut state = match self.state.try_lock() {
            Ok(state) => state,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        if state.last_used.elapsed() < idle && !crate::idle::update_marker(&self.db_path).exists() {
            return false;
        }
        let Some(open) = state.open.take() else {
            return false;
        };
        open.close();
        true
    }
}

/// Close every index that has been idle.
pub(crate) fn release_idle() {
    let slots: Vec<Arc<Slot>> = {
        let mut all = SLOTS.lock().unwrap_or_else(PoisonError::into_inner);
        all.retain(|slot| slot.strong_count() > 0);
        all.iter().filter_map(Weak::upgrade).collect()
    };
    for slot in slots {
        slot.release(IDLE);
    }
}
