//! Full-text search in the index the app writes with SeforimSearchEngine:
//! `<index>/library` (one line of `seforim.db` per document) and beside it
//! `<index>/user` (personal books, attached databases and PDFs).
//!
//! The index keeps words, positions and book numbers only. Everything else is this
//! module's part, as it is the app's: the query's words and options ([`query`],
//! [`lexicons`]), the books ([`catalog`]) and the lines' text ([`lines`]).
//!
//! The index belongs to the app: it is opened read-only (no lock file created, no merge,
//! no repair) for searches only and closed once idle, since rebuilding it in another
//! layout needs every other program's handle closed.

mod catalog;
mod lexicons;
mod lines;
mod query;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, TryLockError, Weak};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Context, Result};
use regex::Regex;
use search_engine::api::search_engine::{
    FacetCount, MergedSibling, ResultGrouping, SearchPageResult, SearchResult, TextStatus,
};
use seforim_engine::{
    Error, LineIndex, OpenFlags, PlacedHit, ResultsOrder, Snippet, SnippetSession, LINE_PART_BREAK,
    SNIPPET_FLAG_LEADING_ELLIPSIS, SNIPPET_FLAG_TRAILING_ELLIPSIS,
};

use crate::db::Db;
use crate::search::{parse_grouping, parse_order, IndexInfo, SearchRequest};
use catalog::{is_user, Catalog, UserDocs};
use lexicons::Lexicons;

const ENGINE_VERSION: &str = "seforim-engine 0.3.1";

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
            match &open.user {
                Some(Ok(user)) => documents += user.num_lines()?,
                Some(Err(e)) => status = format!("compatible; personal books not searched: {e}"),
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
            let mut found = open.library.search_options(&options).map_err(failed)?;
            ensure!(!found.declined(), declined(found.notices()));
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
        let count = open.library.count_options(&options, None).map_err(failed)?;
        ensure!(!count.declined, declined(&count.notices));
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
            Section(i64),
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
                (None, Some(section)) => Key::Section(*section),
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
        let shown: Vec<u64> = cards
            .iter()
            .flat_map(|card| [Some(card.hit.line_id), card.hit.next_line_id])
            .flatten()
            .collect();
        let siblings: Vec<u64> = cards
            .iter()
            .flat_map(|card| &card.siblings)
            .map(|hit| hit.line_id)
            .collect();
        let library =
            |ids: &[u64]| -> Vec<u64> { ids.iter().copied().filter(|id| !is_user(*id)).collect() };
        let lines = lines::read(&self.db, &library(&shown), true)?;
        let sibling_lines = lines::read(&self.db, &library(&siblings), false)?;
        let user_texts = open.user_texts(&shown)?;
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
            let place = self.place(open, &card.hit, &lines);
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
                    .map(|hit| self.place(open, hit, &sibling_lines))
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
    ) -> MergedSibling {
        let mut place = MergedSibling {
            title: String::new(),
            reference: String::new(),
            id: hit.line_id,
            segment: 0,
            is_pdf: false,
            file_path: String::new(),
        };
        if let Some(at) = open.docs.line(hit.line_id) {
            place.title = self.catalog.user_title(&at.doc.key);
            place.is_pdf = at.doc.is_pdf();
            place.segment = if place.is_pdf { at.locator } else { at.line };
            place.file_path = at.doc.key.clone();
        } else if !is_user(hit.line_id) {
            // The database is the authority on the line's book, when it has the line.
            let line = lines.get(&hit.line_id);
            let book = line.map_or(hit.book_id, |line| line.book_id as u64);
            if let Some(book) = self.catalog.book(book) {
                place.title = book.title.clone();
            }
            if let Some(line) = line {
                place.reference = line.reference.clone();
                place.segment = line.index as u64;
            }
            place.file_path = self.catalog.key(book, &open.docs);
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

fn failed(e: Error) -> anyhow::Error {
    anyhow!("search in the library index failed: {e}")
}

fn declined(notices: &[String]) -> String {
    format!(
        "the library index cannot answer this search ({})",
        notices.join("; ")
    )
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

    fn close(self) {
        drop(self.user);
        self.library.close_wait();
    }
}

fn open_read_only(dir: &Path) -> Result<LineIndex> {
    // `no_merge` also leaves out the background read of the whole dictionary at open.
    let flags = OpenFlags {
        read_only: true,
        no_merge: true,
    };
    match LineIndex::open_ex(dir, flags) {
        Ok(index) => Ok(index),
        Err(Error::Busy(_)) => bail!(
            "the app is replacing the search index at {}; retry in a moment",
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
