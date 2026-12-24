//! MCP server surface (rmcp): read-only tools over the current library snapshot.
//! Every handler acquires admission before creating a blocking task. The worker
//! captures the current snapshot only when it starts, and responses are stamped
//! with `schema_version` + `data_version` (the snapshot fingerprint).

use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use crate::admission::{Admitted, Error as AdmissionError};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerInfo};
use rmcp::service::RequestContext;
use rmcp::{tool, tool_handler, tool_router, ErrorData, RoleServer, ServerHandler};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::db::{Db, Era, ProtectedBookError};
use crate::refs::{RefCandidate, ResolveOptions};
use crate::reload::{Library, Snapshot};
use crate::search::{self, Mode, SearchRequest, WordOptions};

#[derive(Clone)]
pub struct OtzariaServer {
    lib: Arc<Library>,
}

struct ResponseSnapshot {
    snapshot: Arc<Snapshot>,
    schema_version: Option<i64>,
}

// ── tool parameter schemas ───────────────────────────────────────────────────

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SearchBooksParams {
    /// Hebrew (or partial) book title, acronym/alias, or short-description text.
    pub query: String,
    /// Optional: only books in this category (and its sub-categories).
    #[serde(default)]
    pub category_id: Option<i64>,
    /// Max results to return (default 20, capped at 100).
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct LookupTitleParams {
    /// A book name, acronym or alias, e.g. "רמב\"ם", "שו\"ע או\"ח", "ספר בראשית", "מסכת ברכות".
    pub name: String,
    /// Max books (default 10, capped at 50).
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GetTextParams {
    /// Book id (from search_books / resolve_ref / full_text_search). Give either book_id
    /// (+ line_index) or url.
    #[serde(default)]
    pub book_id: Option<i64>,
    /// 0-based line index to start from (a line address, NOT a page offset). Default 0.
    #[serde(default)]
    pub line_index: Option<i64>,
    /// An otzaria:// link instead of book_id + line_index, as full_text_search returns it
    /// (otzaria://open/book/<id>?index=<line>).
    #[serde(default)]
    pub url: Option<String>,
    /// Lines to include before the starting line (default 0, max 40).
    #[serde(default)]
    pub before: Option<u32>,
    /// Remove nikud, as the app's reader does with "הסר ניקוד" (default false). Use it
    /// for vocalized texts (Tanakh, siddur, Mishnah, vocalized editions) when the wording
    /// is wanted rather than the vowels.
    #[serde(default)]
    pub remove_nikud: Option<bool>,
    /// Remove te'amim (default: as remove_nikud). With both, maqaf and paseq become
    /// spaces, as in the reader.
    #[serde(default)]
    pub remove_teamim: Option<bool>,
    /// Number of lines to return (default 50, capped at 200).
    #[serde(default)]
    pub limit: Option<u32>,
    /// Strip HTML tags from each line's content (default true).
    #[serde(default)]
    pub strip_html: Option<bool>,
    /// Optional text version/edition (a `version_title` or `he_version_title` from
    /// get_book_info.version_details with has_text=true). Omit for the default text.
    #[serde(default)]
    pub version: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BookIdParams {
    /// Book id.
    pub book_id: i64,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WordOptionsParams {
    /// Allow Hebrew prefixes (ו/ה/ב/כ/ל/מ/ש…) before every word.
    #[serde(default)]
    pub prefixes: bool,
    /// Allow suffixes (possessive/plural endings) after every word.
    #[serde(default)]
    pub suffixes: bool,
    /// Richer grammatical prefixes (incl. Aramaic דא/כש…).
    #[serde(default)]
    pub grammatical_prefixes: bool,
    /// Grammatical suffixes.
    #[serde(default)]
    pub grammatical_suffixes: bool,
    /// Match full and deficient spelling (כתיב מלא/חסר).
    #[serde(default)]
    pub full_deficient_spelling: bool,
    /// Match the words as part of a longer word.
    #[serde(default)]
    pub partial_word: bool,
    /// Tolerate spelling mistakes (similar letters).
    #[serde(default)]
    pub typos: bool,
    /// Aramaic prefixes (ד/כד/אד/מד…).
    #[serde(default)]
    pub aramaic_prefixes: bool,
    /// Aramaic final-letter equivalences (ה↔א, ם↔ן).
    #[serde(default)]
    pub aramaic_suffixes: bool,
    /// Ignore geresh/gershayim typed in the words.
    #[serde(default)]
    pub ignore_quotes: bool,
    /// Expand acronyms both ways (the list used: acronyms_source in library_info).
    #[serde(default)]
    pub acronyms: bool,
    /// Expand words with their Aramaic↔Hebrew translations (the list used: translation_source in library_info).
    #[serde(default)]
    pub aramaic_translation: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema, Default)]
pub struct SearchFilterParams {
    /// Category paths, e.g. "תנ\"ך/תורה". Categories and book_ids form one OR scope;
    /// era, author and base_only dimensions each intersect that scope (AND).
    #[serde(default)]
    pub categories: Option<Vec<String>>,
    /// Restrict to categories by id (from browse_categories).
    #[serde(default)]
    pub category_ids: Option<Vec<i64>>,
    /// Book ids. With no category filters, search only these books; with categories,
    /// include these books OR the selected categories (the app's scope-tree semantics).
    #[serde(default)]
    pub book_ids: Option<Vec<i64>>,
    /// Restrict by era: "תורה שבכתב", "חז\"ל", "גאונים", "ראשונים", "אחרונים",
    /// "מחברי זמננו" (or torah/chazal/geonim/rishonim/acharonim/modern).
    #[serde(default)]
    pub eras: Option<Vec<String>>,
    /// Restrict by author name (as in get_book_info.authors).
    #[serde(default)]
    pub authors: Option<Vec<String>>,
    /// Only foundational (base) books.
    #[serde(default)]
    pub base_only: Option<bool>,
    /// Raw engine facet paths (advanced; e.g. "/תנ״ך/תורה", "/era/ראשונים", "/base").
    #[serde(default)]
    pub facets: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FullTextSearchParams {
    /// Hebrew search query. Nikud/te'amim are handled by the engine; quote a phrase to
    /// keep its words adjacent. A few distinctive words find a passage better than all of
    /// it: with the app's newer index a query has at most 200 words (50 in fuzzy mode), and
    /// a phrase of more than 30, or one with prefixes/suffixes/partial_word, is found only
    /// within one line.
    pub query: String,
    /// Search mode: "advanced" (default; morphological options available), "exact",
    /// or "fuzzy" (edit distance per word, with lexical.db morphology when available).
    #[serde(default)]
    pub mode: Option<String>,
    /// Max results to return (default 20, capped at 100).
    #[serde(default)]
    pub limit: Option<u32>,
    /// Pagination offset (default 0, at most 10000). With grouping, offset/limit count
    /// groups.
    #[serde(default)]
    pub offset: Option<u32>,
    /// Result order: "catalogue" (default, library order), "relevance" or "generation"
    /// (chronological by era). Both follow the order the app stored with the index; books
    /// it does not list come after the listed ones.
    #[serde(default)]
    pub order: Option<String>,
    /// advanced/exact: max words allowed between adjacent query words (default 0, as in
    /// the app). fuzzy: max edits per word, 0–2 (default 2).
    #[serde(default)]
    pub distance: Option<u32>,
    /// Advanced-mode word options, applied to every word of the query.
    #[serde(default)]
    pub options: Option<WordOptionsParams>,
    /// advanced: exclude lines matching this query (the app's "negative" search).
    #[serde(default)]
    pub exclude_query: Option<String>,
    /// advanced: "word_distance" (default, in order within `distance`), "same_paragraph"
    /// (all words in the same line, any order) or "same_section" (under the same heading).
    #[serde(default)]
    pub scope: Option<String>,
    /// advanced: how many query words must match — "all" (default), "any", "most",
    /// or "at_least:N".
    #[serde(default)]
    pub word_match: Option<String>,
    /// Require the nikud typed in the query.
    #[serde(default)]
    pub match_nikud: Option<bool>,
    /// Require the te'amim typed in the query.
    #[serde(default)]
    pub match_taamim: Option<bool>,
    /// "none" (default), "same_section" (one result per heading) or "identical_text"
    /// (merge identical lines across books; an error with the app's newer index, which no
    /// longer has the data for it).
    #[serde(default)]
    pub grouping: Option<String>,
    /// Legacy single facet path (same as one entry of filters.facets).
    #[serde(default)]
    pub facet: Option<String>,
    /// Scope filters (categories, books, eras, authors, base books).
    #[serde(default)]
    pub filters: Option<SearchFilterParams>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SearchStatsParams {
    /// Hebrew search query (same syntax as full_text_search).
    pub query: String,
    /// "category" (default: hit counts per sub-category of `category` / top level),
    /// "era", "author", or "book" (hit counts per book).
    #[serde(default)]
    pub by: Option<String>,
    /// For by=category: the category title path to break down (default: top level).
    #[serde(default)]
    pub category: Option<String>,
    /// Search mode: "advanced" (default), "exact" or "fuzzy".
    #[serde(default)]
    pub mode: Option<String>,
    /// Same as full_text_search.distance.
    #[serde(default)]
    pub distance: Option<u32>,
    /// Same as full_text_search.options.
    #[serde(default)]
    pub options: Option<WordOptionsParams>,
    /// Same as full_text_search.filters.
    #[serde(default)]
    pub filters: Option<SearchFilterParams>,
    /// Max rows (default 30, capped at 200).
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GetLinksParams {
    /// Book id to find cross-references for.
    pub book_id: i64,
    /// Optional 0-based line index (omit for the whole book).
    #[serde(default)]
    pub line_index: Option<i64>,
    /// Optional inclusive end line index for a range (default = line_index).
    #[serde(default)]
    pub end_line_index: Option<i64>,
    /// Optional connection-type filter, e.g. ["COMMENTARY","TARGUM"], ["LINKER"],
    /// ["QUOTATION","REFERENCE"], or ["SOURCE"] (incoming text-dependent links).
    #[serde(default)]
    pub connection_types: Option<Vec<String>>,
    /// Legacy single connection type (same as one entry of connection_types).
    #[serde(default)]
    pub connection_type: Option<String>,
    /// Optional: only links to these books.
    #[serde(default)]
    pub linked_book_ids: Option<Vec<i64>>,
    /// "outgoing" (default; the book is the stored source — e.g. its commentaries),
    /// "incoming" (the book is the stored target — e.g. what it comments on), or "both".
    #[serde(default)]
    pub direction: Option<String>,
    /// Max links to return (default 30, capped at 200).
    #[serde(default)]
    pub limit: Option<u32>,
    /// Paging offset (default 0).
    #[serde(default)]
    pub offset: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ResolveRefParams {
    /// A human reference string, e.g. "בראשית א א", "בראשית פרק א פסוק א", "שו\"ע או\"ח א",
    /// "ברכות ב:", "ברכות ב ע\"א", "משנה ברכות א א", "בראשית נח" (parasha), or a book plus
    /// the opening words of a comment ("רש\"י על בראשית בראשית ברא").
    pub reference: String,
    /// Max candidate locations to return (default 10, capped at 50).
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(flatten)]
    options: ResolveRefOptions,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ResolveRefOptions {
    /// Exclude candidates that only name a book or a part without an internal address.
    #[serde(default)]
    exclude_book_level: bool,
    /// Allow a full-library heRef substring scan for misses. Defaults to true for
    /// resolve_ref and false for resolve_refs.
    #[serde(default)]
    heref_fallback: Option<bool>,
    /// Include the candidate line's text as a snippet. Defaults to true.
    #[serde(default)]
    snippets: Option<bool>,
}

impl ResolveRefOptions {
    fn resolve_options(&self, default_fallback: bool) -> ResolveOptions {
        ResolveOptions {
            heref_fallback: self.heref_fallback.unwrap_or(default_fallback),
            exclude_book_level: self.exclude_book_level,
            snippets: self.snippets.unwrap_or(true),
        }
    }
}

const MAX_BATCH_REFERENCES: usize = 2_000;
const MAX_BATCH_CANDIDATES: usize = 20_000;
const MAX_REFERENCE_BYTES: usize = 1_024;
// Answer generation, distinct from the package version and library data version.
const RESOLVER_VERSION: &str = "0.4";

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ResolveRefsParams {
    /// One to 2,000 Hebrew references. Duplicates are resolved once. Each reference
    /// can be at most 1,024 UTF-8 bytes.
    pub references: Vec<String>,
    /// Max candidates per reference (default 10, capped at 50). At most 20,000
    /// candidates may be requested across the batch.
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(flatten)]
    options: ResolveRefOptions,
}

#[derive(Serialize)]
#[serde(untagged)]
enum ReferenceOutcome {
    Matches {
        count: usize,
        candidates: Vec<RefCandidate>,
        ms: u64,
    },
    Error {
        error: String,
    },
}

#[derive(Serialize)]
struct ReferenceResult<'a> {
    reference: &'a str,
    #[serde(flatten)]
    outcome: &'a ReferenceOutcome,
}

#[derive(Serialize)]
struct ReferenceBatch<'a> {
    count: usize,
    results: Vec<ReferenceResult<'a>>,
    schema_version: Option<i64>,
    data_version: String,
    resolver: &'static str,
    timing_ms: BatchTiming,
}

#[derive(Serialize)]
struct BatchTiming {
    total: u64,
}

struct BatchGeneration {
    schema_version: Option<i64>,
    published: String,
    observed: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GetCommentariesParams {
    /// Base-text book id.
    pub book_id: i64,
    /// 0-based start line index (default 0).
    #[serde(default)]
    pub line_index: Option<i64>,
    /// Optional inclusive end line index for a range (default = line_index).
    #[serde(default)]
    pub end_line_index: Option<i64>,
    /// Optional: restrict to specific commentator book ids.
    #[serde(default)]
    pub commentator_book_ids: Option<Vec<i64>>,
    /// Max commentary items to return (default 40, capped at 200).
    #[serde(default)]
    pub limit: Option<u32>,
    /// When a comment spans several lines, include up to this many (default 3, max 20).
    #[serde(default)]
    pub max_lines_per_item: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListCommentatorsParams {
    /// Base-text book id.
    pub book_id: i64,
    /// Optional 0-based line index (omit for the whole book).
    #[serde(default)]
    pub line_index: Option<i64>,
    /// Optional inclusive end line index (default = line_index).
    #[serde(default)]
    pub end_line_index: Option<i64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct LineParams {
    /// Book id.
    pub book_id: i64,
    /// 0-based line index.
    pub line_index: i64,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GetBookTocParams {
    /// Book id.
    pub book_id: i64,
    /// Optional alternate-structure key from `alt_structures`, e.g. `Parasha`.
    /// When set, `alt_entries` contains its navigable tree.
    #[serde(default)]
    pub alt_structure_key: Option<String>,
    /// Optional: only the children of this TOC entry id (lazy browsing of big TOCs).
    #[serde(default)]
    pub parent_id: Option<i64>,
    /// Max TOC entries (default 200, capped at 1000).
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BrowseCategoriesParams {
    /// Category id to open; omit (and omit path) for the top-level categories.
    #[serde(default)]
    pub category_id: Option<i64>,
    /// Alternatively, a category title path, e.g. "תנ\"ך/תורה".
    #[serde(default)]
    pub path: Option<String>,
    /// Max books to list directly under the category (default 50, capped at 200).
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct NoParams {}

// ── helpers for search params ────────────────────────────────────────────────

fn word_options(p: Option<WordOptionsParams>) -> WordOptions {
    let Some(p) = p else {
        return WordOptions::default();
    };
    WordOptions {
        prefixes: p.prefixes,
        suffixes: p.suffixes,
        grammatical_prefixes: p.grammatical_prefixes,
        grammatical_suffixes: p.grammatical_suffixes,
        full_deficient_spelling: p.full_deficient_spelling,
        partial_word: p.partial_word,
        typos: p.typos,
        aramaic_prefixes: p.aramaic_prefixes,
        aramaic_suffixes: p.aramaic_suffixes,
        ignore_quotes: p.ignore_quotes,
        acronyms: p.acronyms,
        aramaic_translation: p.aramaic_translation,
    }
}

/// A dimension facet value: '/' would read as hierarchy (the app's sanitisation).
pub(crate) fn facet_segment(s: &str) -> String {
    s.replace('/', "\u{05BE}").trim().to_string()
}

/// Turn the user-facing filters into engine facet paths.
fn build_facets(
    db: &Db,
    f: Option<SearchFilterParams>,
    legacy: Option<String>,
) -> anyhow::Result<Vec<String>> {
    let f = f.unwrap_or_default();
    let mut facets: Vec<String> = f.facets.unwrap_or_default();
    facets.extend(legacy);
    for c in f.categories.unwrap_or_default() {
        match db.category_by_path(&c)? {
            Some(id) => facets.extend(db.category_facet(id)?),
            None => anyhow::bail!("no category at path {c:?} (see browse_categories)"),
        }
    }
    for id in f.category_ids.unwrap_or_default() {
        match db.category_facet(id)? {
            Some(p) => facets.push(p),
            None => anyhow::bail!("no category with category_id={id}"),
        }
    }
    for id in f.book_ids.unwrap_or_default() {
        let info = db
            .get_book_info(id)?
            .ok_or_else(|| anyhow::anyhow!("no book found with book_id={id}"))?;
        let cat = db.category_facet(info.category_id)?.unwrap_or_default();
        facets.push(format!("{cat}/id:{id}"));
    }
    for e in f.eras.unwrap_or_default() {
        let era = Era::parse(&e).ok_or_else(|| anyhow::anyhow!("unknown era {e:?}"))?;
        facets.push(format!("/era/{}", facet_segment(era.hebrew_name())));
    }
    for a in f.authors.unwrap_or_default() {
        facets.push(format!("/author/{}", facet_segment(&a)));
    }
    if f.base_only.unwrap_or(false) {
        facets.push("/base".to_string());
    }
    Ok(facets
        .into_iter()
        .map(|p| {
            if p.starts_with('/') {
                p
            } else {
                format!("/{p}")
            }
        })
        .collect())
}

fn invalid(e: impl std::fmt::Display) -> ErrorData {
    ErrorData::invalid_params(e.to_string(), None)
}

/// `get_text`'s read window: the `before` lines ahead of the starting line come on
/// top of `limit`, at most 200 lines in all. Returns (start, limit).
fn text_window(line_index: i64, before: i64, limit: i64) -> (i64, i64) {
    let start = (line_index.max(0) - before).max(0);
    (start, (limit + (line_index.max(0) - start)).min(200))
}

// ── tools ─────────────────────────────────────────────────────────────────────

#[tool_router]
impl OtzariaServer {
    pub fn new(lib: Arc<Library>) -> Self {
        Self { lib }
    }

    #[tool(
        name = "library_info",
        description = "Status of the Otzaria library this server reads: seforim.db content version \
                       (db_version) and table-layout version, book/line counts, connection types, which \
                       optional tables exist, and the full-text index (schema, engine version, documents, \
                       dictionaries) — or why search is unavailable.",
        annotations(read_only_hint = true)
    )]
    pub async fn library_info(
        &self,
        Parameters(_p): Parameters<NoParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let admitted = self
            .lib
            .read_admission()
            .acquire(context.ct)
            .await
            .map_err(admission_error)?;
        let (snap, (stats, index, db_schema_version)) = run_blocking(admitted, self.lib.clone(), move |snap, db| {
            let stats = db.library_stats()?;
            let index = match &snap.search {
                Some(s) => json!({ "available": true, "info": s.info, "line_source": s.line_source_state() }),
                None => json!({ "available": false, "reason": snap.search_error }),
            };
            Ok((stats, index, db.db_schema_version()))
        }).await?;
        Self::respond(
            &snap,
            json!({
                "db_version": snap.schema_version,
                "db_schema_version": db_schema_version,
                "resolver": RESOLVER_VERSION,
                "stats": stats,
                "capabilities": snap.snapshot.db.caps,
                "index": index,
                "admission": {
                    "read": self.lib.read_admission().metrics(),
                    "search": self.lib.search_admission().metrics(),
                },
            }),
        )
    }

    #[tool(
        name = "search_books",
        description = "Search the Otzaria library for books by Hebrew title, acronym/alias or short \
                       description (best matches first: exact title, exact alias, title prefix, …). Returns \
                       book id, title, heRef, category, author(s), era, line count and a short description. \
                       Optionally restrict to a category. Use book_id with get_text / get_book_info.",
        annotations(read_only_hint = true)
    )]
    pub async fn search_books(
        &self,
        Parameters(p): Parameters<SearchBooksParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let query = required_text(p.query, "query")?;
        let admitted = self
            .lib
            .read_admission()
            .acquire(context.ct)
            .await
            .map_err(admission_error)?;
        let limit = p.limit.unwrap_or(20).clamp(1, 100) as i64;
        let cat = p.category_id;
        let (snap, books) = run_blocking(admitted, self.lib.clone(), move |_snap, db| {
            db.search_books(&query, cat, limit)
        })
        .await?;
        Self::respond(&snap, json!({ "count": books.len(), "books": books }))
    }

    #[tool(
        name = "lookup_title",
        description = "Resolve a book name, acronym or alias to books — e.g. \"רמב\\\"ם\", \"שו\\\"ע או\\\"ח\", \
                       \"ספר בראשית\", \"מסכת ברכות\" — using the same normalized name index as resolve_ref \
                       (titles, heRefs and all book_acronym terms; nikud/gershayim ignored). Exact matches \
                       first, then names starting with it; base texts before commentaries.",
        annotations(read_only_hint = true)
    )]
    pub async fn lookup_title(
        &self,
        Parameters(p): Parameters<LookupTitleParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let name = required_text(p.name, "name")?;
        let admitted = self
            .lib
            .read_admission()
            .acquire(context.ct)
            .await
            .map_err(admission_error)?;
        let limit = p.limit.unwrap_or(10).clamp(1, 50) as i64;
        let (snap, books) = run_blocking(admitted, self.lib.clone(), move |_snap, db| {
            db.lookup_title(&name, limit)
        })
        .await?;
        Self::respond(&snap, json!({ "count": books.len(), "books": books }))
    }

    #[tool(
        name = "get_text",
        description = "Retrieve lines of a book by book_id starting at a 0-based line_index, or by an \
                       otzaria:// link (`url`) as full_text_search returns it, with `before` lines ahead of it \
                       (decodes the library's compressed text and restores schema-7 footnote bodies). Returns \
                       each line's heRef and content, total_lines, and next_line_index for paging. line_index \
                       is a line address (the value full_text_search / resolve_ref / get_book_toc return), not \
                       a page number. Pass `version` to read another edition listed in \
                       get_book_info.versions. remove_nikud (and remove_teamim, which follows it by \
                       default) returns the text as the app's reader shows it with \"הסר ניקוד\": use \
                       it for vocalized texts. The text of a publisher-protected book is not \
                       available: the call fails with reason \"book_protected\".",
        annotations(read_only_hint = true)
    )]
    pub async fn get_text(
        &self,
        Parameters(p): Parameters<GetTextParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        if p.url.is_some() && (p.book_id.is_some() || p.line_index.is_some()) {
            return Err(invalid(
                "give either url or book_id (+ line_index), not both",
            ));
        }
        let (book_id, line_index) = match p.url.as_deref() {
            Some(url) => match search::BookKey::parse_link(url) {
                Some((search::BookKey::Official(id), line)) => (id, line),
                Some(_) => {
                    return Err(invalid(format!(
                        "{url} is a personal book or an attached database's, which are not in \
                         seforim.db"
                    )))
                }
                None => {
                    return Err(invalid(format!(
                    "not an otzaria:// book link: {url:?} (otzaria://open/book/<id>?index=<line>)"
                )))
                }
            },
            None => (
                p.book_id
                    .ok_or_else(|| invalid("give book_id (+ line_index) or url"))?,
                p.line_index.unwrap_or(0),
            ),
        };
        let admitted = self
            .lib
            .read_admission()
            .acquire(context.ct)
            .await
            .map_err(admission_error)?;
        let before = i64::from(p.before.unwrap_or(0).min(40));
        let limit = p.limit.unwrap_or(50).clamp(1, 200) as i64;
        let strip_html = p.strip_html.unwrap_or(true);
        let nikud = p.remove_nikud.unwrap_or(false);
        let teamim = p.remove_teamim.unwrap_or(nikud);
        let version = p.version.filter(|v| !v.trim().is_empty());
        let (snap, result) = run_blocking(admitted, self.lib.clone(), move |_snap, db| {
            let (line_index, limit) = text_window(line_index, before, limit);
            db.get_text(book_id, line_index, limit, strip_html, version.as_deref())
        })
        .await?;
        match result {
            Some(mut r) => {
                if nikud || teamim {
                    for line in &mut r.lines {
                        line.content = crate::text::remove_marks(&line.content, nikud, teamim);
                    }
                }
                Self::respond(&snap, to_json(r)?)
            }
            None => Err(invalid(format!("no book found with book_id={book_id}"))),
        }
    }

    #[tool(
        name = "get_book_info",
        description = "Book details for a book_id: title, heRef, category path, short and long \
                       description, source, author(s), generation and era, publication dates and places, \
                       topics, dependence type and collective title, base texts it depends on, default \
                       commentators/targumim, connection flags, nikud/te'amim flags, acronyms/aliases, \
                       alternate structures, version titles (versions), edition metadata (version_details), and \
                       protection when the publisher restricted the book's text.",
        annotations(read_only_hint = true)
    )]
    pub async fn get_book_info(
        &self,
        Parameters(p): Parameters<BookIdParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let admitted = self
            .lib
            .read_admission()
            .acquire(context.ct)
            .await
            .map_err(admission_error)?;
        let book_id = p.book_id;
        let (snap, info) = run_blocking(admitted, self.lib.clone(), move |_snap, db| {
            db.get_book_info(book_id)
        })
        .await?;
        match info {
            Some(i) => Self::respond(&snap, book_info_payload(i)?),
            None => Err(invalid(format!("no book found with book_id={book_id}"))),
        }
    }

    #[tool(
        name = "full_text_search",
        description = "Full-text search across the Otzaria library with its real Tantivy engine (the \
                       app's engine and options: Hebrew morphology, nikud/te'amim, phrases across line \
                       breaks). Modes: 'advanced' (default; word options: prefixes, suffixes, spelling, \
                       typos, partial word, Aramaic, acronyms, translation; scope; word_match; exclude_query), \
                       'exact', 'fuzzy'. Filters by category, book, era, author, base books. Paging with \
                       offset/limit; optional grouping. Every hit carries its `source` (official, user, \
                       attached, external, pdf); text hits also their line_index, a `book_uid` (id:<n>, \
                       uid:<n>, db:<slug>:<n>) and an otzaria:// `link` that opens them in the app. book_id \
                       is given for official hits only: it is the seforim.db id that get_text / get_links / \
                       get_commentaries take.",
        annotations(read_only_hint = true)
    )]
    pub async fn full_text_search(
        &self,
        Parameters(p): Parameters<FullTextSearchParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let query = required_text(p.query, "query")?;
        let mode = Mode::parse(p.mode.as_deref().unwrap_or("advanced")).map_err(invalid)?;
        let offset = search_offset(p.offset)?;
        let admitted = self
            .lib
            .search_admission()
            .acquire(context.ct)
            .await
            .map_err(admission_error)?;
        let mut req = SearchRequest::new(query, mode);
        req.limit = p.limit.unwrap_or(20).clamp(1, 100);
        req.offset = offset;
        req.order = p.order.unwrap_or_else(|| "catalogue".to_string());
        req.distance = p.distance;
        req.options = word_options(p.options);
        req.negative_query = p.exclude_query;
        req.scope = p.scope.unwrap_or_else(|| "word_distance".to_string());
        req.word_match = p.word_match.unwrap_or_else(|| "all".to_string());
        req.match_nikud = p.match_nikud.unwrap_or(false);
        req.match_taamim = p.match_taamim.unwrap_or(false);
        req.grouping = p.grouping.unwrap_or_else(|| "none".to_string());
        let filters = p.filters;
        let legacy = p.facet;
        let (snap, resp) = run_blocking(admitted, self.lib.clone(), move |snap, db| {
            let search = Self::search_of(snap)?;
            req.facets = build_facets(db, filters, legacy)?;
            let facets = req.facets.clone();
            let mut resp = search.search(&req)?;
            db.withhold_protected_hits(&mut resp.hits)?;
            Ok((resp, facets))
        })
        .await?;
        let (resp, facets) = resp;
        let mut v = to_json(resp)?;
        if !facets.is_empty() {
            v["facets"] = json!(facets);
        }
        Self::respond(&snap, v)
    }

    #[tool(
        name = "search_facet_counts",
        description = "Where does a query occur? Hit counts of a full-text query broken down by category \
                       (sub-categories of `category`, or top level), by era, by author, or by book — like \
                       the app's search-scope counts. Accepts the same mode/options/filters as \
                       full_text_search. Use it to choose filters before paging through hits.",
        annotations(read_only_hint = true)
    )]
    pub async fn search_facet_counts(
        &self,
        Parameters(p): Parameters<SearchStatsParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let query = required_text(p.query, "query")?;
        let mode = Mode::parse(p.mode.as_deref().unwrap_or("advanced")).map_err(invalid)?;
        let admitted = self
            .lib
            .search_admission()
            .acquire(context.ct)
            .await
            .map_err(admission_error)?;
        let by = p.by.unwrap_or_else(|| "category".to_string());
        let limit = p.limit.unwrap_or(30).clamp(1, 200) as usize;
        let mut req = SearchRequest::new(query, mode);
        req.distance = p.distance;
        req.options = word_options(p.options);
        let filters = p.filters;
        let category = p.category;
        let (snap, value) = run_blocking(admitted, self.lib.clone(), move |snap, db| {
            let search = Self::search_of(snap)?;
            req.facets = build_facets(db, filters, None)?;
            match by.as_str() {
                "book" => {
                    let counts = search.count_by_book(&req)?;
                    let mut rows: Vec<(String, u32)> = counts.into_iter().collect();
                    rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
                    let total_books = rows.len();
                    rows.truncate(limit);
                    let ids: Vec<i64> = rows
                        .iter()
                        .filter_map(|(fp, _)| search::parse_official_book_id(fp))
                        .collect();
                    let titles = db.book_titles(&ids)?;
                    let books: Vec<serde_json::Value> = rows
                        .into_iter()
                        .map(|(fp, n)| {
                            let id = search::parse_official_book_id(&fp);
                            json!({
                                "book_id": id,
                                "title": id.and_then(|i| titles.get(&i).cloned()),
                                "file_path": fp,
                                "hits": n,
                            })
                        })
                        .collect();
                    Ok(json!({ "by": "book", "books_with_hits": total_books, "rows": books }))
                }
                "category" | "era" | "author" => {
                    let prefix = match by.as_str() {
                        "era" => "/era".to_string(),
                        "author" => "/author".to_string(),
                        _ => match category.as_deref().map(str::trim).filter(|c| !c.trim_matches('/').is_empty()) {
                            None => "/".to_string(),
                            Some(c) => match db.category_by_path(c)? {
                                Some(id) => db.category_facet(id)?.unwrap_or_else(|| "/".into()),
                                None => anyhow::bail!("no category at path {c:?}"),
                            },
                        },
                    };
                    let mut counts = search.facet_counts(&req, &prefix)?;
                    // The dimension roots live beside the category tree under "/".
                    counts.retain(|c| !matches!(c.path.as_str(), "/base" | "/era" | "/author"));
                    counts.sort_by(|a, b| b.count.cmp(&a.count).then(a.path.cmp(&b.path)));
                    let total = counts.len();
                    let rows: Vec<serde_json::Value> = counts
                        .into_iter()
                        .take(limit)
                        .map(|c| {
                            let name = c.path.rsplit('/').next().unwrap_or_default().to_string();
                            json!({ "facet": c.path, "name": name, "hits": c.count })
                        })
                        .collect();
                    Ok(json!({ "by": by, "prefix": prefix, "facets_with_hits": total, "rows": rows }))
                }
                other => anyhow::bail!("unknown by '{other}' (expected: category | era | author | book)"),
            }
        })
        .await?;
        Self::respond(&snap, value)
    }

    #[tool(
        name = "get_links",
        description = "Cross-references (links) for a book, a line or a line range, following the app's \
                       link model: outgoing = the book is the stored source (e.g. its commentaries), incoming \
                       = the book is the target (a commentary's base text appears as display_type SOURCE). \
                       Covers all connection types in the library (COMMENTARY, SUPER_COMMENTARY, TARGUM, \
                       MIDRASH, PARSHANUT, DIBUR_HAMATCHIL, ELUCIDATION, FOOTNOTES, REFERENCE, QUOTATION, \
                       MESORAT_HASHAS, EIN_MISHPAT, MISHNAH_IN_TALMUD, RELATED, LINKER, LAW, …), range links \
                       (link_range / link_coverage), suppressed sides, and word-level anchors. Each link gives \
                       the linked book_id + line_index (+ range end) + heRef + snippet.",
        annotations(read_only_hint = true)
    )]
    pub async fn get_links(
        &self,
        Parameters(p): Parameters<GetLinksParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let admitted = self
            .lib
            .read_admission()
            .acquire(context.ct)
            .await
            .map_err(admission_error)?;
        let book_id = p.book_id;
        let window = p.line_index.map(|s| {
            let s = s.max(0);
            (s, p.end_line_index.unwrap_or(s).max(s))
        });
        let mut types: Vec<String> = p.connection_types.unwrap_or_default();
        types.extend(p.connection_type);
        let types: Vec<String> = types.into_iter().map(|t| t.trim().to_uppercase()).collect();
        let linked = p.linked_book_ids;
        let direction = p.direction.unwrap_or_else(|| "outgoing".to_string());
        let limit = p.limit.unwrap_or(30).clamp(1, 200) as i64;
        let offset = p.offset.unwrap_or(0) as i64;
        let (snap, links) = run_blocking(admitted, self.lib.clone(), move |_snap, db| {
            let types = (!types.is_empty()).then_some(types);
            let links = db.get_links(
                book_id,
                window,
                types.as_deref(),
                linked.as_deref(),
                &direction,
                limit,
                offset,
            )?;
            link_payload(db, links)
        })
        .await?;
        Self::respond(&snap, json!({ "count": links.len(), "links": links }))
    }

    #[tool(
        name = "resolve_ref",
        description = "Find-ref: resolve a Hebrew reference to canonical (book_id, line_index), with the \
                       app's logic — book names, acronyms and aliases; the canonical reference key looked up \
                       in the library's line_ref index (\"בראשית א, א\", \"פרק א פסוק א\", \"ברכות ב.\", \"ב ע\\\"א\", \
                       \"טור שט ג\" with named parts omitted); chapter/daf-level prefixes; TOC and parasha \
                       headings (the app's tree search: a multi-part book like ב\"ח or טור yields one \
                       candidate per part, each with its toc_path, unless a part is named — \"ב\"ח יו\"ד קא\", \
                       \"טור יו\"ד קא\"); and a commentary's dibbur hamatchil. Citation forms are also understood \
                       (\"ירושלמי שביעית פ\\\"ב ה\\\"א\", \"מג\\\"א או\\\"ח סי' שח ס\\\"ק ב\"), and a trailing \
                       ד\\\"ה <words> returns that dibbur's line inside the location (match_kind \"dibur_in_ref\"). \
                       Feed a candidate into get_text / get_links.",
        annotations(read_only_hint = true)
    )]
    pub async fn resolve_ref(
        &self,
        Parameters(p): Parameters<ResolveRefParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let reference = required_text(p.reference, "reference")?;
        let admitted = self
            .lib
            .read_admission()
            .acquire(context.ct)
            .await
            .map_err(admission_error)?;
        let limit = p.limit.unwrap_or(10).clamp(1, 50) as i64;
        let options = p.options.resolve_options(true);
        let (snap, candidates) = run_blocking(admitted, self.lib.clone(), move |_snap, db| {
            db.resolve_ref_with_options(&reference, limit, options)
        })
        .await?;
        Self::respond(
            &snap,
            json!({
                "count": candidates.len(),
                "candidates": candidates,
                "resolver": RESOLVER_VERSION,
            }),
        )
    }

    #[tool(
        name = "resolve_refs",
        description = "Resolve a list of Hebrew references in order, using the same resolver as resolve_ref. \
                       Repeated references are resolved once. Results contain candidates or a per-reference \
                       error. Full-library heRef fallback is off by default for batches.",
        annotations(read_only_hint = true)
    )]
    pub async fn resolve_refs(
        &self,
        Parameters(p): Parameters<ResolveRefsParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let limit = p.limit.unwrap_or(10).clamp(1, 50);
        if !(1..=MAX_BATCH_REFERENCES).contains(&p.references.len()) {
            return Err(invalid(format!(
                "provide between 1 and {MAX_BATCH_REFERENCES} references"
            )));
        }
        if p.references.len() * limit as usize > MAX_BATCH_CANDIDATES {
            return Err(invalid(format!(
                "references times limit must be at most {MAX_BATCH_CANDIDATES}; lower limit or split the batch"
            )));
        }
        if p.references.iter().any(|r| r.len() > MAX_REFERENCE_BYTES) {
            return Err(invalid(format!(
                "each reference must be at most {MAX_REFERENCE_BYTES} UTF-8 bytes"
            )));
        }

        let options = p.options.resolve_options(false);
        let start = Instant::now();
        let references: Vec<&str> = p.references.iter().map(|r| r.trim()).collect();
        let mut answers = HashMap::new();
        let mut generation: Option<BatchGeneration> = None;
        for &reference in &references {
            let Entry::Vacant(entry) = answers.entry(reference) else {
                continue;
            };
            if reference.is_empty() {
                entry.insert(ReferenceOutcome::Error {
                    error: "reference must not be empty".to_string(),
                });
                continue;
            }

            // Acquire once per distinct reference. Other reads can run between
            // lookups, and a cancelled batch starts no further blocking work.
            let admitted = self
                .lib
                .read_admission()
                .acquire(context.ct.clone())
                .await
                .map_err(admission_error)?;
            let query = reference.to_string();
            let expected = generation
                .as_ref()
                .map(|version| (version.published.clone(), version.observed.clone()));
            let library = self.lib.clone();
            let (outcome, first_generation) = admitted
                .run(move || {
                    let snapshot = library.current();
                    let observed = library.observed_fingerprint();
                    if expected.as_ref().is_some_and(|(published, version)| {
                        *published != snapshot.fingerprint || *version != observed
                    }) {
                        return None;
                    }
                    let first_generation = expected.is_none().then(|| BatchGeneration {
                        schema_version: snapshot.db.schema_version(),
                        published: snapshot.fingerprint.clone(),
                        observed: observed.clone(),
                    });
                    let start = Instant::now();
                    let outcome = match snapshot.db.resolve_ref_with_options(
                        &query,
                        i64::from(limit),
                        options,
                    ) {
                        Ok(candidates) => ReferenceOutcome::Matches {
                            count: candidates.len(),
                            candidates,
                            ms: start.elapsed().as_millis() as u64,
                        },
                        Err(error) => ReferenceOutcome::Error {
                            error: format!("{error:#}"),
                        },
                    };
                    (library.observed_fingerprint() == observed)
                        .then_some((outcome, first_generation))
                })
                .await
                .map_err(admission_error)?
                .ok_or_else(|| {
                    ErrorData::internal_error(
                        "library changed while resolving references; retry the batch",
                        Some(json!({ "reason": "library_changed" })),
                    )
                })?;
            if let Some(first_generation) = first_generation {
                generation = Some(first_generation);
            }
            entry.insert(outcome);
        }
        if context.ct.is_cancelled() {
            return Err(admission_error(AdmissionError::Cancelled));
        }
        let (schema_version, data_version) = generation
            .map(|version| (version.schema_version, version.observed))
            .unwrap_or_else(|| {
                let snapshot = self.lib.current();
                (snapshot.schema_version, snapshot.fingerprint.clone())
            });
        let results = references
            .into_iter()
            .map(|reference| ReferenceResult {
                reference,
                outcome: &answers[reference],
            })
            .collect::<Vec<_>>();
        let response = ReferenceBatch {
            count: results.len(),
            results,
            schema_version,
            data_version,
            resolver: RESOLVER_VERSION,
            timing_ms: BatchTiming {
                total: start.elapsed().as_millis() as u64,
            },
        };
        let text = serde_json::to_string(&response)
            .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
    }

    #[tool(
        name = "get_commentaries",
        description = "Commentaries, targumim, midrash and other text-dependent works on a book's line \
                       (or line range): the commentary text itself (multi-line comments joined), with its \
                       commentator book_id + line_index + heRef + era and the word anchor in the base line, \
                       plus the book's ordered default commentators and targumim. Optionally restrict to \
                       specific commentator book ids (see list_commentators).",
        annotations(read_only_hint = true)
    )]
    pub async fn get_commentaries(
        &self,
        Parameters(p): Parameters<GetCommentariesParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let admitted = self
            .lib
            .read_admission()
            .acquire(context.ct)
            .await
            .map_err(admission_error)?;
        let start = p.line_index.unwrap_or(0).max(0);
        let end = p.end_line_index.unwrap_or(start).max(start);
        let limit = p.limit.unwrap_or(40).clamp(1, 200) as i64;
        let max_lines = p.max_lines_per_item.unwrap_or(3).clamp(1, 20) as i64;
        let ids = p.commentator_book_ids;
        let book_id = p.book_id;
        let (snap, res) = run_blocking(admitted, self.lib.clone(), move |_snap, db| {
            db.get_commentaries(book_id, start, end, ids.as_deref(), limit, max_lines)
        })
        .await?;
        Self::respond(&snap, to_json(res)?)
    }

    #[tool(
        name = "list_commentators",
        description = "Which commentators (text-dependent works) are linked to a book — or to a line / \
                       line range — with link counts per connection type, grouped and ordered by era \
                       (תורה שבכתב, חז\"ל, גאונים, ראשונים, אחרונים, מחברי זמננו, others) like the app's \
                       commentators panel; default commentators/targumim first within each era.",
        annotations(read_only_hint = true)
    )]
    pub async fn list_commentators(
        &self,
        Parameters(p): Parameters<ListCommentatorsParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let admitted = self
            .lib
            .read_admission()
            .acquire(context.ct)
            .await
            .map_err(admission_error)?;
        let window = p.line_index.map(|s| {
            let s = s.max(0);
            (s, p.end_line_index.unwrap_or(s).max(s))
        });
        let book_id = p.book_id;
        let (snap, res) = run_blocking(admitted, self.lib.clone(), move |_snap, db| {
            db.list_commentators(book_id, window)
        })
        .await?;
        Self::respond(&snap, to_json(res)?)
    }

    #[tool(
        name = "get_line_anchors",
        description = "Word-level link anchors inside one line (link_anchor): for each anchor, its \
                       visible-character range, the anchored words (or the text around a point marker such \
                       as a commentary letter), its label, and the linked book/line/heRef. Returns the line's \
                       stored visible text too, excluding bodies separated into line_note, so offsets can be checked.",
        annotations(read_only_hint = true)
    )]
    pub async fn get_line_anchors(
        &self,
        Parameters(p): Parameters<LineParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let admitted = self
            .lib
            .read_admission()
            .acquire(context.ct)
            .await
            .map_err(admission_error)?;
        let (book_id, line_index) = (p.book_id, p.line_index);
        let (snap, res) = run_blocking(admitted, self.lib.clone(), move |_snap, db| {
            db.get_line_anchors(book_id, line_index)
        })
        .await?;
        match res {
            Some(r) => Self::respond(&snap, to_json(r)?),
            None => Err(invalid(format!(
                "no line {line_index} in book_id={book_id}"
            ))),
        }
    }

    #[tool(
        name = "get_book_toc",
        description = "Table of contents for a book: a flattened, pre-ordered list of entries with id, \
                       parent_id, level, text, has_children, and a line_index pointer for get_text. Pass \
                       parent_id to list one entry's children. Also lists the book's alternate structures \
                       (parasha, daf, …); pass alt_structure_key to return that structure's entries.",
        annotations(read_only_hint = true)
    )]
    pub async fn get_book_toc(
        &self,
        Parameters(p): Parameters<GetBookTocParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let admitted = self
            .lib
            .read_admission()
            .acquire(context.ct)
            .await
            .map_err(admission_error)?;
        let limit = p.limit.unwrap_or(200).clamp(1, 1000) as i64;
        let book_id = p.book_id;
        let alt_structure_key = p.alt_structure_key;
        let parent_id = p.parent_id;
        let (snap, toc) = run_blocking(admitted, self.lib.clone(), move |_snap, db| {
            db.get_book_toc(book_id, limit, alt_structure_key.as_deref(), parent_id)
        })
        .await?;
        Self::respond(&snap, to_json(toc)?)
    }

    #[tool(
        name = "browse_categories",
        description = "Navigate the Otzaria category tree. With no category, returns the top-level \
                       categories. With a category_id or a title path (\"תנ\\\"ך/תורה\"), returns its description \
                       and path, its child categories (with recursive book counts) and the books directly \
                       under it (leads_shelf books, listed first, come before the child \
                       categories in the app). Use has_children to drill down and book_id with get_text / get_book_info.",
        annotations(read_only_hint = true)
    )]
    pub async fn browse_categories(
        &self,
        Parameters(p): Parameters<BrowseCategoriesParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let admitted = self
            .lib
            .read_admission()
            .acquire(context.ct)
            .await
            .map_err(admission_error)?;
        let limit = p.limit.unwrap_or(50).clamp(1, 200) as i64;
        let category_id = p.category_id;
        let path = p.path;
        let (snap, view) = run_blocking(admitted, self.lib.clone(), move |_snap, db| {
            db.browse_categories(category_id, path.as_deref(), limit)
        })
        .await?;
        Self::respond(&snap, to_json(view)?)
    }

    fn search_of(snap: &Snapshot) -> anyhow::Result<Arc<search::Search>> {
        snap.search.clone().ok_or_else(|| {
            anyhow::anyhow!(
                "full-text search is unavailable: {}",
                snap.search_error.as_deref().unwrap_or("no Tantivy index")
            )
        })
    }

    /// Stamp a tool payload with snapshot identity (schema_version, data_version)
    /// and return it as compact JSON text content.
    fn respond(
        snap: &ResponseSnapshot,
        mut payload: serde_json::Value,
    ) -> Result<CallToolResult, ErrorData> {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("schema_version".into(), json!(snap.schema_version));
            obj.insert("data_version".into(), json!(snap.snapshot.fingerprint));
        }
        let text = serde_json::to_string(&payload)
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
    }
}

// ── server handler / capabilities ─────────────────────────────────────────────

#[tool_handler]
impl ServerHandler for OtzariaServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("otzaria-mcp", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "Offline, read-only access to the Otzaria Jewish-texts library (SQLite seforim.db + the \
                 app's Tantivy index). Find a book with lookup_title / search_books / browse_categories or a \
                 location with resolve_ref (find-ref); read with get_text (line_index is 0-based) and \
                 navigate with get_book_toc; explore connections with list_commentators, get_commentaries, \
                 get_links and get_line_anchors; search the whole library with full_text_search (and \
                 search_facet_counts to see where a phrase occurs); get_book_info has authors, era, \
                 publication data and descriptions; library_info reports versions and status. Every \
                 response includes schema_version (library db_version) and data_version (snapshot \
                 fingerprint). The text of publisher-protected books is withheld everywhere: get_text and \
                 get_line_anchors refuse them, other results leave the text empty with \
                 text_restricted=true.",
            )
    }
}

// ── helpers ──────────────────────────────────────────────────────────────────

fn to_json<T: serde::Serialize>(v: T) -> Result<serde_json::Value, ErrorData> {
    serde_json::to_value(v).map_err(|e| ErrorData::internal_error(e.to_string(), None))
}

fn book_info_payload(info: crate::db::BookInfo) -> Result<serde_json::Value, ErrorData> {
    let titles: Vec<_> = info
        .versions
        .iter()
        .map(|v| {
            v.he_version_title
                .as_deref()
                .unwrap_or(&v.version_title)
                .to_string()
        })
        .collect();
    let mut value = to_json(info)?;
    value["version_details"] = value["versions"].take();
    value["versions"] = json!(titles);
    Ok(value)
}

fn link_payload(
    db: &Db,
    links: Vec<crate::links::LinkRow>,
) -> anyhow::Result<Vec<serde_json::Value>> {
    let ids: Vec<_> = links.iter().map(|l| l.link_id).collect();
    let legacy = db.legacy_link_fields(&ids)?;
    links
        .into_iter()
        .map(|link| {
            let fields = legacy
                .get(&link.link_id)
                .and_then(serde_json::Value::as_object);
            let mut value = serde_json::to_value(link)?;
            if let Some(fields) = fields {
                value
                    .as_object_mut()
                    .expect("LinkRow serializes as an object")
                    .extend(fields.clone());
            }
            Ok(value)
        })
        .collect()
}

/// Capture a fresh snapshot inside the admitted worker, then map errors to MCP.
/// Neither the async admission queue nor Tokio's blocking-pool queue retains a
/// retired DB/index snapshot. The response uses the same snapshot as the work.
async fn run_blocking<T, F>(
    admitted: Admitted,
    library: Arc<Library>,
    f: F,
) -> Result<(ResponseSnapshot, T), ErrorData>
where
    F: FnOnce(&Snapshot, &Db) -> anyhow::Result<T> + Send + 'static,
    T: Send + 'static,
{
    admitted
        .run(move || {
            let snapshot = library.current();
            let result = f(&snapshot, &snapshot.db)?;
            let schema_version = snapshot.db.schema_version();
            Ok((
                ResponseSnapshot {
                    snapshot,
                    schema_version,
                },
                result,
            ))
        })
        .await
        .map_err(admission_error)?
        .map_err(tool_error)
}

/// A protected book is a refusal the client can recognise, not a server failure.
fn tool_error(e: anyhow::Error) -> ErrorData {
    match e.downcast_ref::<ProtectedBookError>() {
        Some(p) => ErrorData::invalid_request(
            p.to_string(),
            Some(json!({
                "reason": "book_protected",
                "book_id": p.book_id,
                "protection_level": p.level,
            })),
        ),
        None => ErrorData::internal_error(format!("{e:#}"), None),
    }
}

fn admission_error(e: AdmissionError) -> ErrorData {
    // Stable machine-readable reasons let clients back off without parsing prose.
    let reason = match &e {
        AdmissionError::Full => "queue_full",
        AdmissionError::Expired => "queue_expired",
        AdmissionError::Cancelled => "cancelled",
        AdmissionError::Closed => "shutting_down",
        AdmissionError::Join(_) => "worker_failed",
    };
    ErrorData::internal_error(e.to_string(), Some(json!({ "reason": reason })))
}

fn required_text(value: String, field: &str) -> Result<String, ErrorData> {
    let value = value.trim().to_string();
    if value.is_empty() {
        return Err(ErrorData::invalid_params(
            format!("{field} must not be empty"),
            None,
        ));
    }
    Ok(value)
}

/// Deepest hit a full_text_search page may start at. The engine keeps offset + limit hits
/// per index segment before it skips the offset, so an unbounded offset (say 4e9) makes
/// it allocate hundreds of GB and aborts the server.
const MAX_SEARCH_OFFSET: u32 = 10_000;

fn search_offset(offset: Option<u32>) -> Result<u32, ErrorData> {
    let offset = offset.unwrap_or(0);
    if offset > MAX_SEARCH_OFFSET {
        return Err(invalid(format!(
            "offset must be at most {MAX_SEARCH_OFFSET}; narrow the query with filters \
             (search_facet_counts shows where the hits are)"
        )));
    }
    Ok(offset)
}

#[cfg(test)]
mod tests {
    use super::{facet_segment, required_text, search_offset, text_window, MAX_SEARCH_OFFSET};

    #[test]
    fn get_text_window_keeps_before_on_top_of_limit_without_overflow() {
        assert_eq!(text_window(10, 40, 50), (0, 60));
        assert_eq!(text_window(100, 40, 50), (60, 90));
        assert_eq!(text_window(100, 40, 200), (60, 200));
        assert_eq!(text_window(-5, 3, 10), (0, 10));
        // otzaria://open/book/1?index=9223372036854775807 reaches here unchanged
        assert_eq!(text_window(i64::MAX, 0, 50), (i64::MAX, 50));
        assert_eq!(text_window(i64::MAX, 40, 200), (i64::MAX - 40, 200));
    }

    #[test]
    fn legacy_book_versions_keep_titles_and_expose_details_separately() {
        let db = crate::fixture_tests::fixture_db();
        let value = super::book_info_payload(db.get_book_info(1).unwrap().unwrap()).unwrap();
        assert_eq!(value["versions"], serde_json::json!(["פשוט"]));
        assert_eq!(value["version_details"][0]["version_title"], "Plain");
        assert_eq!(value["version_details"][0]["has_text"], true);
    }

    #[test]
    fn legacy_link_endpoints_keep_stored_orientation_on_covered_and_inverse_lines() {
        let db = crate::fixture_tests::fixture_db();
        for (book, window, direction) in [(1, (2, 2), "outgoing"), (2, (1, 1), "incoming")] {
            let links = db
                .get_links(book, Some(window), None, None, direction, 10, 0)
                .unwrap();
            let value = super::link_payload(&db, links).unwrap();
            assert_eq!(value[0]["source_book_id"], 1);
            assert_eq!(value[0]["target_book_id"], 2);
            assert_eq!(value[0]["source_line_index"], 0);
            assert_eq!(value[0]["target_line_index"], 0);
            assert_eq!(value[0]["source_snippet"], "בראשית ברא");
            assert_eq!(value[0]["target_snippet"], "פירוש ראשון");
        }
    }

    #[tokio::test]
    async fn response_metadata_never_locks_sqlite_on_the_runtime() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            mpsc, Arc,
        };
        use std::time::Duration;

        let connection = rusqlite::Connection::open_in_memory().unwrap();
        let snapshot = crate::reload::Snapshot {
            db: Arc::new(crate::db::Db::from_connection(connection).unwrap()),
            schema_version: Some(42),
            db_schema_version: Some(6),
            search: None,
            fingerprint: "test-generation".into(),
            search_error: None,
        };
        let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let timed_out = Arc::new(AtomicBool::new(false));
        let holder = {
            let db = snapshot.db.clone();
            let timed_out = timed_out.clone();
            std::thread::spawn(move || {
                let _held = db.lock();
                locked_tx.send(()).unwrap();
                // A regression that reads metadata through Db::meta_int blocks
                // this current-thread Tokio runtime until the failsafe releases.
                if release_rx.recv_timeout(Duration::from_secs(2)).is_err() {
                    timed_out.store(true, Ordering::SeqCst);
                }
            })
        };
        locked_rx.await.unwrap();
        let snapshot = super::ResponseSnapshot {
            snapshot: Arc::new(snapshot),
            schema_version: Some(42),
        };
        let response = super::OtzariaServer::respond(&snapshot, serde_json::json!({"ok": true}));
        let _ = release_tx.send(());
        holder.join().unwrap();
        assert!(
            !timed_out.load(Ordering::SeqCst),
            "response formatting waited on SQLite"
        );
        let value = serde_json::to_value(response.unwrap()).unwrap();
        let payload: serde_json::Value =
            serde_json::from_str(value["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(payload["schema_version"], 42);
        assert_eq!(payload["data_version"], "test-generation");
    }

    #[test]
    fn search_offset_is_bounded() {
        assert_eq!(search_offset(None).unwrap(), 0);
        assert_eq!(
            search_offset(Some(MAX_SEARCH_OFFSET)).unwrap(),
            MAX_SEARCH_OFFSET
        );
        assert!(search_offset(Some(MAX_SEARCH_OFFSET + 1)).is_err());
        assert!(search_offset(Some(u32::MAX)).is_err());
    }

    #[test]
    fn rejects_blank_required_text() {
        assert!(required_text("  \n".to_string(), "query").is_err());
        assert_eq!(
            required_text(" בראשית ".to_string(), "query").unwrap(),
            "בראשית"
        );
    }

    #[test]
    fn dimension_facet_segments_are_sanitised() {
        assert_eq!(facet_segment("a/b"), "a\u{05BE}b");
    }
}

#[cfg(test)]
mod readme_tests {
    #[test]
    fn readme_tool_table_lists_every_tool() {
        let tools: Vec<String> = super::OtzariaServer::tool_router()
            .list_all()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        let readme = include_str!("../../README.md");
        let heading = format!("## כלים ({})", tools.len());
        assert!(readme.contains(&heading), "README must say {heading:?}");
        for name in &tools {
            assert!(
                readme.contains(&format!("| `{name}` |")),
                "README tool table lacks {name}"
            );
        }
    }
}
