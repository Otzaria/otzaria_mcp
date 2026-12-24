//! Full-text search in the app's index, through the engine that wrote it: the previous
//! one (the `otzaria-search-core` Rust adapter), or [`crate::seforim`] when the index
//! folder has a `library/` index. Requests and results are the same for both.
//!
//! The previous engine's index contract (schemas 10–12, verified against the app's indexer):
//!   * `file_path` = `id:<bookId>` for official text books (`uid:` = user book, `ext:` /
//!     `attached:` = external or attached catalogues); for PDFs a file path and `is_pdf`.
//!   * `segment` = the 0-based position of the line among the book's rows ordered by
//!     `lineIndex`, which is the seforim.db `line.lineIndex` (dense 0..n-1 in the library).
//!   * Official books' line text is NOT stored in the index (`TextStorage::LibraryDb`): the
//!     engine reads each result line back from seforim.db through its process-wide *library
//!     line source*, refreshed with the DB path ([`refresh_line_source`]).
//!     A result whose row no longer matches the indexed text is `stale`.
//!   * Facets: the category path (`/תנ״ך/תורה/…`) plus dimension facets `/author/<name>`,
//!     `/era/<era>` and `/base` (OR inside a dimension, AND across dimensions).
//!   * Catalogue/generation order comes from the app's `otzaria_book_order.json` in the
//!     index directory; without it (or for books missing from it) hits sort by book number.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::Serialize;

use search_engine::api::search_engine::{
    check_index_compatibility, line_source_status, refresh_line_source, split_query_words,
    FacetCount, ResultGrouping, ResultsOrder, SearchEngine, SearchPageResult, SearchResult,
    SearchScope, TextStatus, WordMatchMode,
};
use search_engine::api::search_lexicons::{prepare_search_lexicons, SearchLexiconInput};

use crate::dictionaries::Dictionary;

pub struct Search {
    engine: Engine,
    pub info: IndexInfo,
}

enum Engine {
    // Preserve the adapter's serialization policy while sharing the engine's
    // caches and process-wide line source. Admission limits workers before this
    // mutex; removing it would require separate safety and contention analysis.
    Previous(Box<Previous>),
    Seforim(Box<crate::seforim::Index>),
}

struct Previous {
    engine: Mutex<SearchEngine>,
    translations: Dictionary,
    acronyms: Dictionary,
}

impl Previous {
    /// The engine, given the word lists that `options` uses on their first use.
    fn lock(&self, options: &WordOptions) -> MutexGuard<'_, SearchEngine> {
        let mut engine = self.engine.lock().unwrap_or_else(|p| p.into_inner());
        let input = |dictionary: &Dictionary| SearchLexiconInput {
            path: dictionary.source(),
            bytes: Some(dictionary.json()),
        };
        let translations = (options.aramaic_translation && !engine.has_translation_dictionary())
            .then(|| input(&self.translations));
        let acronyms =
            (options.acronyms && !engine.has_acronyms_dictionary()).then(|| input(&self.acronyms));
        if translations.is_some() || acronyms.is_some() {
            engine.install_search_lexicons(&prepare_search_lexicons(translations, acronyms));
        }
        engine
    }
}

/// What was opened, for `library_info`.
#[derive(Debug, Clone, Serialize)]
pub struct IndexInfo {
    pub path: String,
    pub status: String,
    pub found_schema_version: Option<u32>,
    pub engine_schema_version: u32,
    pub engine_version: String,
    pub documents: u64,
    pub lexical_dictionary: bool,
    pub translation_dictionary: bool,
    pub acronyms_dictionary: bool,
    /// Where the two are read from: the app's file, or `built-in`.
    pub translation_source: String,
    pub acronyms_source: String,
    /// The seforim.db the engine reads official books' line text from.
    pub line_source: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Exact,
    Advanced,
    Fuzzy,
}

impl Mode {
    pub fn parse(s: &str) -> Result<Mode> {
        match s {
            "exact" => Ok(Mode::Exact),
            "advanced" => Ok(Mode::Advanced),
            "fuzzy" => Ok(Mode::Fuzzy),
            other => bail!("unknown search mode '{other}' (expected: exact | advanced | fuzzy)"),
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            Mode::Exact => "exact",
            Mode::Advanced => "advanced",
            Mode::Fuzzy => "fuzzy",
        }
    }
}

pub(crate) fn parse_order(s: &str) -> Result<ResultsOrder> {
    match s {
        "catalogue" => Ok(ResultsOrder::Catalogue),
        "relevance" => Ok(ResultsOrder::Relevance),
        "generation" => Ok(ResultsOrder::Generation),
        other => bail!("unknown order '{other}' (expected: catalogue | relevance | generation)"),
    }
}

pub(crate) fn parse_scope(s: &str) -> Result<SearchScope> {
    match s {
        "word_distance" => Ok(SearchScope::WordDistance),
        "same_paragraph" => Ok(SearchScope::SameParagraph),
        "same_section" => Ok(SearchScope::SameSection),
        other => bail!(
            "unknown scope '{other}' (expected: word_distance | same_paragraph | same_section)"
        ),
    }
}

pub(crate) fn parse_grouping(s: &str) -> Result<Option<ResultGrouping>> {
    match s {
        "none" | "" => Ok(None),
        "same_section" => Ok(Some(ResultGrouping::SameSection)),
        "identical_text" => Ok(Some(ResultGrouping::IdenticalText)),
        other => {
            bail!("unknown grouping '{other}' (expected: none | same_section | identical_text)")
        }
    }
}

/// `all` | `any` | `most` | `at_least:N`.
pub(crate) fn parse_word_match(s: &str) -> Result<(Option<WordMatchMode>, Option<u32>)> {
    match s {
        "all" | "" => Ok((None, None)),
        "any" => Ok((Some(WordMatchMode::AnyWord), None)),
        "most" => Ok((Some(WordMatchMode::MostWords), None)),
        other => match other.strip_prefix("at_least:").map(str::parse::<u32>) {
            Some(Ok(n)) => Ok((Some(WordMatchMode::AtLeast), Some(n))),
            _ => bail!("unknown word_match '{other}' (expected: all | any | most | at_least:N)"),
        },
    }
}

/// Per-word morphology options of the advanced mode (the app's advanced-search
/// checkboxes). They are applied to every word of the query.
#[derive(Debug, Clone, Default)]
pub struct WordOptions {
    pub prefixes: bool,
    pub suffixes: bool,
    pub grammatical_prefixes: bool,
    pub grammatical_suffixes: bool,
    pub full_deficient_spelling: bool,
    pub partial_word: bool,
    pub typos: bool,
    pub aramaic_prefixes: bool,
    pub aramaic_suffixes: bool,
    pub ignore_quotes: bool,
    pub acronyms: bool,
    pub aramaic_translation: bool,
}

impl WordOptions {
    /// The engine's UI keys (`hebrew_query::OPT_*`, which must match the Dart layer).
    fn keys(&self) -> Vec<&'static str> {
        let mut k = Vec::new();
        let mut add = |on: bool, key: &'static str| {
            if on {
                k.push(key)
            }
        };
        add(self.prefixes, "קידומות");
        add(self.suffixes, "סיומות");
        add(self.grammatical_prefixes, "קידומות דקדוקיות");
        add(self.grammatical_suffixes, "סיומות דקדוקיות");
        add(self.full_deficient_spelling, "כתיב מלא/חסר");
        add(self.partial_word, "חלק ממילה");
        add(self.typos, "שגיאות כתיב");
        add(self.aramaic_prefixes, "קידומות ארמיות");
        add(self.aramaic_suffixes, "סיומות ארמיות");
        add(self.ignore_quotes, "התעלם מגרשיים");
        add(self.acronyms, "ראשי תיבות");
        add(self.aramaic_translation, "תרגום ארמי");
        k
    }

    pub fn any(&self) -> bool {
        !self.keys().is_empty()
    }
}

/// The engine keys per-word options `"{word}_{index}"`, with the words split from the
/// query normalised like the index (marks stripped, lowercased).
fn per_word_options(query: &str, opts: &WordOptions) -> HashMap<String, HashMap<String, bool>> {
    let keys = opts.keys();
    let mut out = HashMap::new();
    if keys.is_empty() {
        return out;
    }
    let normalized: String = query
        .chars()
        .filter(|c| !matches!(c, '\u{0591}'..='\u{05BD}' | '\u{05BF}' | '\u{05C1}'..='\u{05C2}' | '\u{05C4}'..='\u{05C5}' | '\u{05C7}'))
        .collect::<String>()
        .to_lowercase();
    for (i, word) in split_query_words(normalized).into_iter().enumerate() {
        let map: HashMap<String, bool> = keys.iter().map(|k| (k.to_string(), true)).collect();
        out.insert(format!("{word}_{i}"), map);
    }
    out
}

/// A full-text query (all modes).
#[derive(Debug, Clone)]
pub struct SearchRequest {
    pub query: String,
    pub mode: Mode,
    pub limit: u32,
    pub offset: u32,
    pub order: String,
    /// Engine facet paths (category paths and `/author/…`, `/era/…`, `/base`).
    pub facets: Vec<String>,
    /// Advanced/exact: max words between adjacent query words (app default 0).
    /// Fuzzy: max edit distance 0–2 (app default 2).
    pub distance: Option<u32>,
    pub options: WordOptions,
    pub negative_query: Option<String>,
    pub scope: String,
    pub word_match: String,
    pub match_nikud: bool,
    pub match_taamim: bool,
    pub grouping: String,
}

impl SearchRequest {
    pub fn new(query: impl Into<String>, mode: Mode) -> SearchRequest {
        SearchRequest {
            query: query.into(),
            mode,
            limit: 20,
            offset: 0,
            order: "catalogue".into(),
            facets: Vec::new(),
            distance: None,
            options: WordOptions::default(),
            negative_query: None,
            scope: "word_distance".into(),
            word_match: "all".into(),
            match_nikud: false,
            match_taamim: false,
            grouping: "none".into(),
        }
    }

    /// The advanced path is needed for anything only it supports.
    pub(crate) fn effective_mode(&self) -> Mode {
        if self.mode == Mode::Exact
            && (self.options.any()
                || self
                    .negative_query
                    .as_deref()
                    .is_some_and(|q| !q.trim().is_empty())
                || self.scope != "word_distance"
                || self.word_match != "all"
                || self.distance.is_some_and(|d| d > 0))
        {
            Mode::Advanced
        } else {
            self.mode
        }
    }
}

/// Everything the advanced engine calls take, parsed once.
struct Advanced {
    negative: String,
    distance: u32,
    options: HashMap<String, HashMap<String, bool>>,
    scope: SearchScope,
    word_match: (Option<WordMatchMode>, Option<u32>),
}

impl Advanced {
    fn from(req: &SearchRequest) -> Result<Advanced> {
        Ok(Advanced {
            negative: req.negative_query.clone().unwrap_or_default(),
            distance: req.distance.unwrap_or(0),
            options: per_word_options(&req.query, &req.options),
            scope: parse_scope(&req.scope)?,
            word_match: parse_word_match(&req.word_match)?,
        })
    }
}

pub(crate) fn fuzzy_distance(req: &SearchRequest) -> u8 {
    req.distance.unwrap_or(2).min(2) as u8
}

// ── releasing the engine's line source while idle ──────────────────────────────────────
//
// The engine reads result lines from seforim.db through a process-wide connection that it
// keeps open. A reader beside the app must not hold the database between searches (see
// `crate::idle`), so searches are counted here and, once none has run for a moment,
// `refresh_line_source` closes the connection through the engine's public API; the next
// search's first window reopens the file.

/// Held (shared) by every engine call that may read lines; the release takes it exclusively.
static LINE_ACTIVITY: RwLock<()> = RwLock::new(());
/// A search ran since the line source was last released.
static LINE_DIRTY: AtomicBool = AtomicBool::new(false);
/// The database the line source reads, and when a search last finished.
static LINE_STATE: Mutex<Option<(String, Instant)>> = Mutex::new(None);

struct LineUse<'a> {
    guard: Option<RwLockReadGuard<'static, ()>>,
    path: &'a Path,
}

/// Fail while the app applies an update to the database at `path`.
pub(crate) fn ensure_not_updating(path: &Path) -> Result<()> {
    if crate::idle::update_marker(path).exists() {
        bail!(
            "the application is updating {}; retry after it finishes",
            path.display()
        );
    }
    Ok(())
}

fn line_use(path: &Path) -> Result<LineUse<'_>> {
    let guard = LINE_ACTIVITY.read().unwrap_or_else(|p| p.into_inner());
    if let Err(updating) = ensure_not_updating(path) {
        drop(guard);
        release_idle_line_source(Duration::MAX, &crate::idle::release_now);
        return Err(updating);
    }
    Ok(LineUse {
        guard: Some(guard),
        path,
    })
}

impl Drop for LineUse<'_> {
    fn drop(&mut self) {
        if let Some(state) = LINE_STATE
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_mut()
        {
            state.1 = Instant::now();
        }
        LINE_DIRTY.store(true, Ordering::Release);
        drop(self.guard.take());
        if crate::idle::release_now(self.path) {
            release_idle_line_source(Duration::MAX, &crate::idle::release_now);
        }
    }
}

/// Close the engine's library connection when no search has used it for `idle`, or at once
/// when `force` says the app needs the database; never while a search runs. Returns how
/// many connections were closed (0 or 1).
pub fn release_idle_line_source(idle: Duration, force: &dyn Fn(&Path) -> bool) -> usize {
    if !LINE_DIRTY.load(Ordering::Acquire) {
        return 0;
    }
    let Ok(_exclusive) = LINE_ACTIVITY.try_write() else {
        return 0; // a search is running
    };
    let Some((db, last)) = LINE_STATE.lock().unwrap_or_else(|p| p.into_inner()).clone() else {
        return 0;
    };
    if last.elapsed() < idle && !force(Path::new(&db)) {
        return 0;
    }
    if !line_source_status().open {
        LINE_DIRTY.store(false, Ordering::Release);
        return 0;
    }
    match refresh_line_source(db) {
        Ok(()) => {
            LINE_DIRTY.store(false, Ordering::Release);
            1
        }
        Err(_) => 0,
    }
}

impl Search {
    /// Open the app's index read-only. Fails cleanly on an incompatible index instead of
    /// letting the engine panic. Points the engine's library line source at `db_path`, and
    /// loads the optional `lexical.db` (fuzzy morphology). The advanced mode's word lists
    /// ([`crate::dictionaries`]) are loaded by the first search that uses them.
    pub fn open(
        index_dir: &Path,
        lexical_db: Option<&Path>,
        db_path: &Path,
        dictionaries_dir: Option<&Path>,
    ) -> Result<Search> {
        if crate::seforim::is_index(index_dir) {
            let (index, info) =
                crate::seforim::Index::open(index_dir, lexical_db, db_path, dictionaries_dir)?;
            return Ok(Search {
                engine: Engine::Seforim(Box::new(index)),
                info,
            });
        }

        let index_str = index_dir
            .to_str()
            .context("index path is not valid UTF-8")?
            .to_string();

        let compat = check_index_compatibility(index_str.clone());
        if !compat.compatible {
            bail!(
                "Tantivy index at {} is not compatible with the bundled engine {} \
                 (status={}, index schema {:?}, engine schema {}, reason={:?}). The MCP's \
                 search_engine version must match the version that built the index.",
                index_dir.display(),
                compat.engine_version,
                compat.status,
                compat.found_schema_version,
                compat.required_schema_version,
                compat.reason
            );
        }

        let db_str = db_path
            .to_str()
            .context("seforim.db path is not valid UTF-8")?
            .to_string();
        {
            let _exclusive = LINE_ACTIVITY.write().unwrap_or_else(|p| p.into_inner());
            refresh_line_source(db_str.clone())
                .with_context(|| format!("refreshing the engine's line source at {db_str}"))?;
            *LINE_STATE.lock().unwrap_or_else(|p| p.into_inner()) =
                Some((db_str.clone(), Instant::now()));
            LINE_DIRTY.store(false, Ordering::Release);
        }
        crate::idle::start();

        let mut engine = SearchEngine::open_read_only(&index_str)?;
        let lexical = lexical_db
            .and_then(Path::to_str)
            .is_some_and(|p| engine.set_magic_dictionary_path(p.to_string()));
        let documents = engine.get_document_count();
        let previous = Previous {
            translations: Dictionary::translations(dictionaries_dir),
            acronyms: Dictionary::acronyms(dictionaries_dir),
            engine: Mutex::new(engine),
        };

        let info = IndexInfo {
            path: index_str,
            status: compat.status,
            found_schema_version: compat.found_schema_version,
            engine_schema_version: compat.required_schema_version,
            engine_version: compat.engine_version,
            documents,
            lexical_dictionary: lexical,
            translation_dictionary: true,
            acronyms_dictionary: true,
            translation_source: previous.translations.source(),
            acronyms_source: previous.acronyms.source(),
            line_source: db_str,
        };
        Ok(Search {
            engine: Engine::Previous(Box::new(previous)),
            info,
        })
    }

    pub fn doc_count(&self) -> u64 {
        self.info.documents
    }

    pub fn search(&self, req: &SearchRequest) -> Result<SearchResponse> {
        let page = match &self.engine {
            Engine::Previous(previous) => self.search_previous(previous, req)?,
            Engine::Seforim(index) => index.search(req)?,
        };
        let hits: Vec<SearchHit> = page
            .results
            .into_iter()
            .map(SearchHit::from_result)
            .collect();
        Ok(SearchResponse {
            total: page.total_count,
            group_count: page.group_count,
            truncated: page.truncated,
            mode: req.effective_mode().as_str(),
            returned: hits.len(),
            hits,
        })
    }

    fn search_previous(
        &self,
        previous: &Previous,
        req: &SearchRequest,
    ) -> Result<SearchPageResult> {
        let order = parse_order(&req.order)?;
        let grouping = parse_grouping(&req.grouping)?;
        let _lines = line_use(Path::new(&self.info.line_source))?;
        let engine = previous.lock(&req.options);
        match req.effective_mode() {
            Mode::Exact => engine.search_and_count_exact(
                req.query.clone(),
                req.facets.clone(),
                req.limit,
                req.offset,
                order,
                req.match_nikud,
                req.match_taamim,
                grouping,
                None, // cancel_request_id: one request at a time, none cancelled
                None, // bold_only
                None, // line_ranges
            ),
            Mode::Fuzzy => engine.search_and_count_fuzzy(
                req.query.clone(),
                req.facets.clone(),
                req.limit,
                req.offset,
                fuzzy_distance(req),
                order,
                req.match_nikud,
                req.match_taamim,
                grouping,
                None,
                None,
                None,
            ),
            Mode::Advanced => {
                let a = Advanced::from(req)?;
                engine.search_and_count_advanced(
                    req.query.clone(),
                    a.negative,
                    req.facets.clone(),
                    req.limit,
                    req.offset,
                    a.distance,
                    a.distance,
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    a.options,
                    HashMap::new(),
                    order,
                    req.match_nikud,
                    req.match_taamim,
                    a.scope,
                    SearchScope::WordDistance,
                    grouping,
                    a.word_match.0,
                    a.word_match.1,
                    None,
                    None,
                    None,
                    None,
                )
            }
        }
        .map_err(|e| anyhow::anyhow!("tantivy search failed: {e:#}"))
    }

    /// Hit counts per child facet under `facet_prefix` (`/` = top-level categories,
    /// `/era`, `/author`, or any category path).
    pub fn facet_counts(&self, req: &SearchRequest, facet_prefix: &str) -> Result<Vec<FacetCount>> {
        let previous = match &self.engine {
            Engine::Previous(previous) => previous,
            Engine::Seforim(index) => return index.facet_counts(req, facet_prefix),
        };
        let _lines = line_use(Path::new(&self.info.line_source))?;
        let engine = previous.lock(&req.options);
        let prefix = facet_prefix.to_string();
        match req.effective_mode() {
            Mode::Exact => engine.get_facet_counts_exact(
                req.query.clone(),
                req.facets.clone(),
                prefix,
                req.match_nikud,
                req.match_taamim,
                None,
                None,
            ),
            Mode::Fuzzy => engine.get_facet_counts_fuzzy(
                req.query.clone(),
                req.facets.clone(),
                prefix,
                fuzzy_distance(req),
                req.match_nikud,
                req.match_taamim,
                None,
                None,
            ),
            Mode::Advanced => {
                let a = Advanced::from(req)?;
                engine.get_facet_counts_advanced(
                    req.query.clone(),
                    a.negative,
                    req.facets.clone(),
                    prefix,
                    a.distance,
                    a.distance,
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    a.options,
                    HashMap::new(),
                    req.match_nikud,
                    req.match_taamim,
                    a.scope,
                    SearchScope::WordDistance,
                    a.word_match.0,
                    a.word_match.1,
                    None,
                    None,
                    None,
                )
            }
        }
        .map_err(|e| anyhow::anyhow!("tantivy facet count failed: {e:#}"))
    }

    /// Hit counts per indexed book (`file_path` → count).
    pub fn count_by_book(&self, req: &SearchRequest) -> Result<HashMap<String, u32>> {
        let previous = match &self.engine {
            Engine::Previous(previous) => previous,
            Engine::Seforim(index) => return index.count_by_book(req),
        };
        let _lines = line_use(Path::new(&self.info.line_source))?;
        let engine = previous.lock(&req.options);
        match req.effective_mode() {
            Mode::Exact => engine.count_by_book_exact(
                req.query.clone(),
                req.facets.clone(),
                req.match_nikud,
                req.match_taamim,
                None,
                None,
                None,
            ),
            Mode::Fuzzy => engine.count_by_book_fuzzy(
                req.query.clone(),
                req.facets.clone(),
                fuzzy_distance(req),
                req.match_nikud,
                req.match_taamim,
                None,
                None,
                None,
            ),
            Mode::Advanced => {
                let a = Advanced::from(req)?;
                engine.count_by_book_advanced(
                    req.query.clone(),
                    a.negative,
                    req.facets.clone(),
                    a.distance,
                    a.distance,
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    a.options,
                    HashMap::new(),
                    req.match_nikud,
                    req.match_taamim,
                    a.scope,
                    SearchScope::WordDistance,
                    a.word_match.0,
                    a.word_match.1,
                    None,
                    None,
                    None,
                    None,
                )
            }
        }
        .map_err(|e| anyhow::anyhow!("tantivy count failed: {e:#}"))
    }

    /// State of the connection result lines are read through (for `library_info`).
    pub fn line_source_state(&self) -> serde_json::Value {
        let s = match &self.engine {
            Engine::Previous(_) => line_source_status(),
            Engine::Seforim(index) => {
                return serde_json::json!({
                    "configured": true,
                    "open": index.line_source_open(),
                    "suspended": false,
                    "library_fallbacks": 0,
                })
            }
        };
        serde_json::json!({
            "configured": s.configured,
            "open": s.open,
            "suspended": s.suspend_depth > 0,
            "library_fallbacks": s.library_fallbacks,
        })
    }
}

#[derive(Debug, Serialize)]
pub struct SearchResponse {
    /// Total matching documents in the index (not just this page).
    pub total: u32,
    /// With `grouping`: the number of groups (paging counts groups).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_count: Option<u32>,
    /// A broad query overflowed its expansion budget: counts and hits are partial.
    pub truncated: bool,
    pub mode: &'static str,
    pub returned: usize,
    pub hits: Vec<SearchHit>,
}

#[derive(Debug, Serialize)]
pub struct SearchHit {
    /// Where this document lives: `official` (seforim.db), `user` (a personal book),
    /// `attached` (an attached book database), `external` or `pdf`.
    pub source: SearchHitSource,
    /// seforim.db book id, for official hits only: the id every other tool takes.
    pub book_id: Option<i64>,
    /// The hit's line index in its book (text hits of every source).
    pub line_index: Option<i64>,
    /// The book's key in its own source, for text hits of every source: `id:<n>`,
    /// `uid:<n>` (a personal book) or `db:<slug>:<n>` (an attached database). The number
    /// in a `uid:` / `db:` key is local to that source, not a seforim.db id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub book_uid: Option<String>,
    /// The attached database's slug.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub library: Option<String>,
    /// Deep link that opens the line in the Otzaria app (text books of the library,
    /// personal books and attached databases).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// For PDF hits: 1-based page number (segment + 1).
    pub page: Option<i64>,
    pub is_pdf: bool,
    pub title: String,
    pub reference: String,
    /// Matched text with «…» around the matched term(s), HTML stripped.
    pub snippet: String,
    /// The book is publisher-protected (`book_protection`): its text is withheld.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub text_restricted: bool,
    /// `ok`, `stale` (seforim.db changed since indexing; snippet = current line) or
    /// `unavailable` (the line could not be read back from seforim.db).
    pub text_status: &'static str,
    /// The phrase continues onto the next line (`line_index + 1`).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub continues_to_next_line: bool,
    /// With `grouping`: raw hits merged into this one.
    #[serde(skip_serializing_if = "is_one")]
    pub merged_count: u32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub merged: Vec<MergedHit>,
    pub file_path: String,
}

fn is_one(n: &u32) -> bool {
    *n <= 1
}

#[derive(Debug, Serialize)]
pub struct MergedHit {
    pub source: SearchHitSource,
    /// seforim.db book id, for official hits only.
    pub book_id: Option<i64>,
    pub line_index: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub book_uid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    pub title: String,
    pub reference: String,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SearchHitSource {
    Official,
    User,
    Attached,
    External,
    Pdf,
}

/// A text book's key in the index (`file_path`), as the app builds it
/// (`BookIdentity`): `id:<n>` the library, `uid:<n>` a personal book, `db:<slug>:<n>` a
/// book of an attached database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BookKey {
    Official(i64),
    User(i64),
    Attached { slug: String, id: i64 },
}

impl BookKey {
    pub fn parse(key: &str) -> Option<BookKey> {
        if let Some(id) = parse_official_book_id(key) {
            return Some(BookKey::Official(id));
        }
        if let Some(id) = key.strip_prefix("uid:") {
            return id.parse().ok().map(BookKey::User);
        }
        let (slug, id) = key.strip_prefix("db:")?.rsplit_once(':')?;
        (!slug.is_empty())
            .then(|| id.parse().ok())
            .flatten()
            .map(|id| BookKey::Attached {
                slug: slug.to_string(),
                id,
            })
    }

    pub fn id(&self) -> i64 {
        match self {
            BookKey::Official(id) | BookKey::User(id) | BookKey::Attached { id, .. } => *id,
        }
    }

    /// The key as the index stores it.
    pub fn key(&self) -> String {
        match self {
            BookKey::Official(id) => format!("id:{id}"),
            BookKey::User(id) => format!("uid:{id}"),
            BookKey::Attached { slug, id } => format!("db:{slug}:{id}"),
        }
    }

    /// The deep link that opens line `line_index` of the book in the Otzaria app.
    pub fn link(&self, line_index: i64) -> String {
        match self {
            BookKey::Official(id) => format!("otzaria://open/book/{id}?index={line_index}"),
            BookKey::User(id) => {
                format!("otzaria://open/book/{id}?source=user&index={line_index}")
            }
            BookKey::Attached { slug, id } => {
                format!("otzaria://open/book/{id}?source=db:{slug}&index={line_index}")
            }
        }
    }
}

impl BookKey {
    /// Read a link back: `otzaria://open/book/<id>?[source=user|db:<slug>&]index=<line>`
    /// -> the book's key and the line index (0 without `index`).
    pub fn parse_link(url: &str) -> Option<(BookKey, i64)> {
        let url = url.trim().split('#').next()?;
        let rest = url.strip_prefix("otzaria://open/book/")?;
        let (id, query) = rest.split_once('?').unwrap_or((rest, ""));
        let id: i64 = id.trim_end_matches('/').parse().ok()?;
        if id <= 0 {
            return None;
        }
        let (mut source, mut index) = (None, None);
        for pair in query.split('&') {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let k = percent_decode(k)?;
            let v = percent_decode(v)?;
            match k.as_str() {
                "source" if source.is_none() => source = Some(v),
                "index" if index.is_none() => index = Some(v),
                // Reject ambiguous selectors instead of reading the wrong source or line.
                "source" | "index" => return None,
                _ => {}
            }
        }
        let line = match index {
            Some(v) if !v.trim().is_empty() => v.trim().parse().ok()?,
            _ => 0,
        };
        let key = match source.as_deref().map(str::trim) {
            None => BookKey::Official(id),
            Some(s) if s.eq_ignore_ascii_case("official") => BookKey::Official(id),
            Some(s) if s.eq_ignore_ascii_case("user") => BookKey::User(id),
            Some(s) if s.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("db:")) => {
                let slug = s.get(3..).filter(|slug| !slug.is_empty())?;
                BookKey::Attached {
                    slug: slug.to_string(),
                    id,
                }
            }
            Some(_) => return None,
        };
        Some((key, line))
    }
}

fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(if b[i] == b'+' { b' ' } else { b[i] });
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The segment of a hit whose line is no longer where the index says.
pub(crate) const UNKNOWN_SEGMENT: u64 = u64::MAX;

/// Where a hit lives, from its index key.
#[derive(Default)]
struct Located {
    source: Option<SearchHitSource>,
    /// seforim.db id: official hits only.
    book_id: Option<i64>,
    line_index: Option<i64>,
    book_uid: Option<String>,
    page: Option<i64>,
    library: Option<String>,
    link: Option<String>,
}

fn classify(file_path: &str, is_pdf: bool, segment: u64) -> Located {
    if is_pdf {
        return Located {
            source: Some(SearchHitSource::Pdf),
            page: Some(segment as i64 + 1),
            ..Default::default()
        };
    }
    // A text book's line index is its segment (the app opens a hit at `index: segment`).
    let line = (segment != UNKNOWN_SEGMENT).then_some(segment as i64);
    let Some(key) = BookKey::parse(file_path) else {
        return Located {
            source: Some(SearchHitSource::External),
            ..Default::default()
        };
    };
    let (source, book_id, library) = match &key {
        BookKey::Official(id) => (SearchHitSource::Official, Some(*id), None),
        BookKey::User(_) => (SearchHitSource::User, None, None),
        BookKey::Attached { slug, .. } => (SearchHitSource::Attached, None, Some(slug.clone())),
    };
    Located {
        source: Some(source),
        book_id,
        line_index: line,
        book_uid: Some(key.key()),
        page: None,
        library,
        link: line.map(|line| key.link(line)),
    }
}

impl SearchHit {
    fn from_result(r: SearchResult) -> SearchHit {
        let at = classify(&r.file_path, r.is_pdf, r.segment);
        SearchHit {
            source: at.source.unwrap_or(SearchHitSource::External),
            book_id: at.book_id,
            line_index: at.line_index,
            book_uid: at.book_uid,
            library: at.library,
            link: at.link,
            page: at.page,
            is_pdf: r.is_pdf,
            title: r.title,
            reference: r.reference,
            snippet: clean_snippet(&r.text),
            text_restricted: false,
            text_status: match r.text_status {
                TextStatus::Ok => "ok",
                TextStatus::Stale => "stale",
                TextStatus::Unavailable => "unavailable",
            },
            continues_to_next_line: r.continues_to_next_line,
            merged_count: r.merged_count,
            merged: r
                .merged
                .into_iter()
                .map(|m| {
                    let at = classify(&m.file_path, m.is_pdf, m.segment);
                    MergedHit {
                        source: at.source.unwrap_or(SearchHitSource::External),
                        book_id: at.book_id,
                        line_index: at.line_index,
                        book_uid: at.book_uid,
                        link: at.link,
                        title: m.title,
                        reference: m.reference,
                    }
                })
                .collect(),
            file_path: r.file_path,
        }
    }
}

/// Parse an official seforim.db book id out of the index `file_path`.
pub fn parse_official_book_id(file_path: &str) -> Option<i64> {
    file_path.strip_prefix("id:")?.parse::<i64>().ok()
}

/// Convert the engine's `<font color=red>…</font>` highlight markup into `«…»`
/// markers, a cross-line `<br>` into ` / `, then strip any remaining HTML.
fn clean_snippet(text: &str) -> String {
    let marked = text
        .replace("<font color=red>", "«")
        .replace("</font>", "»")
        .replace("<br>", " / ");
    crate::text::strip_html_tags(&marked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use search_engine::api::search_engine::{SearchEngine, SearchResult, TextStatus};

    fn result(file_path: &str, is_pdf: bool, segment: u64) -> SearchResult {
        SearchResult {
            title: "ספר".to_string(),
            reference: String::new(),
            text: "<font color=red>א</font>ב".to_string(),
            id: 1,
            segment,
            is_pdf,
            file_path: file_path.to_string(),
            merged_count: 1,
            merged: Vec::new(),
            text_status: TextStatus::Ok,
            continues_to_next_line: false,
        }
    }

    #[test]
    fn parses_book_id_prefixes() {
        assert_eq!(parse_official_book_id("id:1"), Some(1));
        assert_eq!(parse_official_book_id("uid:57"), None);
        assert_eq!(parse_official_book_id("/abs/path/book.pdf"), None);
        assert_eq!(parse_official_book_id("ext:foo"), None);
    }

    #[test]
    fn mode_and_option_parsing() {
        assert_eq!(Mode::parse("exact").unwrap(), Mode::Exact);
        assert_eq!(Mode::parse("advanced").unwrap(), Mode::Advanced);
        assert_eq!(Mode::parse("fuzzy").unwrap(), Mode::Fuzzy);
        assert!(Mode::parse("nope").is_err());
        assert!(parse_order("generation").is_ok());
        assert!(parse_scope("same_section").is_ok());
        assert!(parse_grouping("identical_text").unwrap().is_some());
        assert!(matches!(
            parse_word_match("at_least:2").unwrap(),
            (Some(WordMatchMode::AtLeast), Some(2))
        ));
        assert!(parse_word_match("at_least:x").is_err());
    }

    #[test]
    fn exact_with_advanced_only_options_runs_advanced() {
        let mut req = SearchRequest::new("משה רבנו", Mode::Exact);
        assert_eq!(req.effective_mode(), Mode::Exact);
        req.options.prefixes = true;
        assert_eq!(req.effective_mode(), Mode::Advanced);
    }

    #[test]
    fn per_word_option_keys_follow_the_engine_format() {
        let opts = WordOptions {
            prefixes: true,
            ..WordOptions::default()
        };
        let map = per_word_options("משֶׁה רבנו", &opts);
        assert!(map.contains_key("משה_0"), "{map:?}");
        assert!(map.contains_key("רבנו_1"));
        assert_eq!(map["משה_0"].get("קידומות"), Some(&true));
    }

    #[test]
    fn links_read_back_into_keys() {
        for key in [
            BookKey::Official(5),
            BookKey::User(1),
            BookKey::Attached {
                slug: "otzarya-unofficial-books".into(),
                id: 142,
            },
            BookKey::Attached {
                slug: "ספרים".into(),
                id: 10,
            },
        ] {
            assert_eq!(BookKey::parse_link(&key.link(7)), Some((key, 7)));
        }
        assert_eq!(
            BookKey::parse_link("otzaria://open/book/9"),
            Some((BookKey::Official(9), 0))
        );
        assert_eq!(
            BookKey::parse_link("otzaria://open/book/9?source=db%3Ax&index=2"),
            Some((
                BookKey::Attached {
                    slug: "x".into(),
                    id: 9
                },
                2
            ))
        );
        assert_eq!(BookKey::parse_link("otzaria://open/book/x?index=2"), None);
        assert_eq!(
            BookKey::parse_link("otzaria://open/book/9?source=elsewhere"),
            None
        );
        assert_eq!(BookKey::parse_link("https://example.com"), None);
    }

    #[test]
    fn links_decode_parameter_names_and_reject_ambiguous_sources() {
        assert_eq!(
            BookKey::parse_link("otzaria://open/book/1?%73ource=user&%69ndex=7"),
            Some((BookKey::User(1), 7))
        );
        assert_eq!(
            BookKey::parse_link("otzaria://open/book/1?source=USER&index=7#selection"),
            Some((BookKey::User(1), 7))
        );
        for query in [
            "source=official&source=user",
            "source=official&%73ource=user",
            "source=",
            "index=1&index=2",
            "source=%FF",
            "source=%",
        ] {
            assert_eq!(
                BookKey::parse_link(&format!("otzaria://open/book/1?{query}")),
                None,
                "{query}"
            );
        }
        assert_eq!(BookKey::parse_link("otzaria://open/book/0"), None);
    }

    #[test]
    fn results_are_classified_by_source() {
        // a personal or attached book's local number is never offered as a seforim.db id
        let hit = SearchHit::from_result(result("uid:1", false, 7));
        assert_eq!(
            (&hit.source, hit.book_id, hit.line_index),
            (&SearchHitSource::User, None, Some(7))
        );
        assert_eq!(hit.book_uid.as_deref(), Some("uid:1"));
        assert_eq!(
            hit.link.as_deref(),
            Some("otzaria://open/book/1?source=user&index=7")
        );
        let hit = SearchHit::from_result(result("db:otzarya-unofficial-books:142", false, 3));
        assert_eq!(
            (&hit.source, hit.book_id, hit.library.as_deref()),
            (
                &SearchHitSource::Attached,
                None,
                Some("otzarya-unofficial-books")
            )
        );
        assert_eq!(
            hit.book_uid.as_deref(),
            Some("db:otzarya-unofficial-books:142")
        );
        assert_eq!(
            hit.link.as_deref(),
            Some("otzaria://open/book/142?source=db:otzarya-unofficial-books&index=3")
        );
        let hit = SearchHit::from_result(result("ext:foo", false, 3));
        assert_eq!(
            (&hit.source, hit.book_id),
            (&SearchHitSource::External, None)
        );
        let hit = SearchHit::from_result(result("id:5", false, 7));
        assert_eq!(
            (&hit.source, hit.book_id, hit.line_index),
            (&SearchHitSource::Official, Some(5), Some(7))
        );
        assert_eq!(hit.book_uid.as_deref(), Some("id:5"));
        assert_eq!(hit.link.as_deref(), Some("otzaria://open/book/5?index=7"));
        assert_eq!(hit.snippet, "«א»ב");
        let value = serde_json::to_value(&hit).unwrap();
        assert_eq!(value["is_pdf"], false);
        assert!(value.get("page").unwrap().is_null());
        let hit = SearchHit::from_result(result("/x.pdf", true, 0));
        assert!(hit.is_pdf);
        assert_eq!((hit.source, hit.page), (SearchHitSource::Pdf, Some(1)));
    }

    #[test]
    fn read_only_open_does_not_create_index_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        drop(SearchEngine::new(path));
        let metadata = dir.path().join("otzaria_index_meta.json");
        std::fs::remove_file(&metadata).unwrap();

        let db = dir.path().join("seforim.db");
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch("CREATE TABLE line (id INTEGER PRIMARY KEY, bookId INTEGER, lineIndex INTEGER, content TEXT);")
            .unwrap();
        let _search = super::Search::open(dir.path(), None, &db, None).unwrap();
        assert!(!metadata.exists());
    }
}
