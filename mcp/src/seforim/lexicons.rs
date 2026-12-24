//! The app's word lists, which the new engine leaves to its host: Aramaic translations
//! and acronyms ([`crate::dictionaries`]), and the word forms of `lexical.db` that a fuzzy
//! search adds. Same rules and caps as the previous engine's.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use seforim_engine::{WordForm, WordSpec};
use serde_json::Value;

use super::query::split_words;
use crate::dictionaries::Dictionary;

/// Expansions kept per word, for translations and for acronyms.
const MAX_EXPANSIONS: usize = 16;

pub(super) struct Lexicons {
    pub(super) lexical: Option<Lexical>,
    pub(super) translation_list: Dictionary,
    pub(super) acronym_list: Dictionary,
    // Filled by the first search that uses them.
    translations: OnceLock<Translations>,
    acronyms: OnceLock<Acronyms>,
}

impl Lexicons {
    pub(super) fn open(lexical_db: Option<&Path>, dictionaries: Option<&Path>) -> Lexicons {
        Lexicons {
            lexical: lexical_db.and_then(|path| {
                Lexical::open(path)
                    .map_err(|e| eprintln!("otzaria-mcp: cannot use lexical.db: {e:#}"))
                    .ok()
            }),
            translation_list: Dictionary::translations(dictionaries),
            acronym_list: Dictionary::acronyms(dictionaries),
            translations: OnceLock::new(),
            acronyms: OnceLock::new(),
        }
    }

    /// The word's translations, Aramaic to Hebrew and then Hebrew to Aramaic.
    pub(super) fn translate(&self, word: &str) -> Vec<String> {
        let load = || Translations::new(object(&self.translation_list));
        let t = self.translations.get_or_init(load);
        let key = normalize(word.trim());
        let mut out: Vec<String> = Vec::new();
        for list in [t.forward.get(&key), t.reverse.get(&key)] {
            for word in list.into_iter().flatten() {
                if *word != key && !out.contains(word) && out.len() < MAX_EXPANSIONS {
                    out.push(word.clone());
                }
            }
        }
        out
    }

    /// Phrases searched beside the whole query: a lone acronym's expansions, or the
    /// acronyms of a query that is a known expansion.
    pub(super) fn acronym_phrases(&self, query: &[&str]) -> Vec<Vec<String>> {
        let load = || Acronyms::new(object(&self.acronym_list));
        let a = self.acronyms.get_or_init(load);
        let words: Vec<String> = query.iter().map(|w| normalize(w)).collect();
        match words.as_slice() {
            [] => Vec::new(),
            [word] => a
                .forward
                .get(&strip_quotes(word))
                .cloned()
                .unwrap_or_default(),
            _ => a
                .reverse
                .get(&words.join(" "))
                .into_iter()
                .flatten()
                .map(|acronym| vec![acronym.clone()])
                .collect(),
        }
    }
}

// ── dictionary.json: {dictionary: [{headword: gloss}, …]} ────────────────────

struct Translations {
    forward: HashMap<String, Vec<String>>,
    reverse: HashMap<String, Vec<String>>,
}

impl Translations {
    fn new(json: BTreeMap<String, Value>) -> Translations {
        fn push(map: &mut HashMap<String, Vec<String>>, key: &str, value: &str) {
            if key == value {
                return;
            }
            let list = map.entry(key.to_string()).or_default();
            if list.len() < MAX_EXPANSIONS && !list.iter().any(|w| w == value) {
                list.push(value.to_string());
            }
        }
        let mut t = Translations {
            forward: HashMap::new(),
            reverse: HashMap::new(),
        };
        for entries in json.values().filter_map(Value::as_array) {
            for entry in entries.iter().filter_map(Value::as_object) {
                for (head, gloss) in sorted(entry) {
                    let Some(gloss) = gloss.as_str() else {
                        continue;
                    };
                    let head = normalize(head.trim());
                    if head.is_empty() {
                        continue;
                    }
                    for word in gloss_words(gloss) {
                        push(&mut t.forward, &head, &word);
                        push(&mut t.reverse, &word, &head);
                    }
                }
            }
        }
        t
    }
}

/// The one-word meanings of a gloss, without its `{…}` and `(…)` remarks.
fn gloss_words(gloss: &str) -> Vec<String> {
    let mut kept = String::with_capacity(gloss.len());
    let (mut curly, mut round) = (0u32, 0u32);
    for c in gloss.chars() {
        match c {
            '{' => curly += 1,
            '}' => curly = curly.saturating_sub(1),
            '(' => round += 1,
            ')' => round = round.saturating_sub(1),
            c if curly == 0 && round == 0 => kept.push(c),
            _ => {}
        }
    }
    let mut out: Vec<String> = Vec::new();
    for piece in kept
        .split("***")
        .flat_map(|m| m.split([',', ';', '.', ':']))
    {
        if piece.split_whitespace().count() != 1 {
            continue;
        }
        let word = normalize(piece.trim());
        if !word.is_empty() && !out.contains(&word) {
            out.push(word);
        }
    }
    out
}

// ── acronyms: {acronym: [expansion, …]} ──────────────────────────────────────

struct Acronyms {
    /// Acronym (without quotes) → its expansions, each a list of words.
    forward: HashMap<String, Vec<Vec<String>>>,
    /// Expansion → its acronyms.
    reverse: HashMap<String, Vec<String>>,
}

impl Acronyms {
    fn new(json: BTreeMap<String, Value>) -> Acronyms {
        let mut a = Acronyms {
            forward: HashMap::new(),
            reverse: HashMap::new(),
        };
        for (acronym, expansions) in &json {
            let key = strip_quotes(&normalize(acronym));
            let (false, Some(expansions)) = (key.is_empty(), expansions.as_array()) else {
                continue;
            };
            for expansion in expansions.iter().filter_map(Value::as_str) {
                let words: Vec<String> = split_words(&normalize(expansion))
                    .into_iter()
                    .map(|w| w.0)
                    .collect();
                if words.len() < 2 {
                    continue;
                }
                let joined = words.join(" ");
                let list = a.forward.entry(key.clone()).or_default();
                if list.len() < MAX_EXPANSIONS && !list.contains(&words) {
                    list.push(words);
                }
                if joined != key {
                    let list = a.reverse.entry(joined).or_default();
                    if list.len() < MAX_EXPANSIONS && !list.contains(&key) {
                        list.push(key.clone());
                    }
                }
            }
        }
        a
    }
}

fn object(dictionary: &Dictionary) -> BTreeMap<String, Value> {
    serde_json::from_slice(&dictionary.json()).unwrap_or_default()
}

/// A JSON object's members by key: the caps above depend on the order, not on the file's.
fn sorted(object: &serde_json::Map<String, Value>) -> BTreeMap<&str, &Value> {
    object.iter().map(|(k, v)| (k.as_str(), v)).collect()
}

fn strip_quotes(s: &str) -> String {
    s.replace(['"', '\''], "")
}

// ── lexical.db ───────────────────────────────────────────────────────────────

const MAX_FORMS: usize = 32;
const PRIMARY_FAMILY_CAP: usize = 24;
const SECONDARY_FAMILY_CAP: usize = 8;
const VARIANT_ROUTE_CAP: usize = 4;
const MIN_FORM_LETTERS: usize = 2;
const MIN_VARIANT_SURFACE_LETTERS: usize = 3;
/// Lemmas reached through one of their forms rank after those matched by name.
const SURFACE_ROUTE_RANK: usize = 10;
/// Index terms one word of a quoted fuzzy phrase may stand for.
const MAX_PHRASE_TERMS: usize = 256;

const BASE_BY_VALUE: &str = "SELECT id, value FROM base WHERE value = ?1";
const BASE_BY_SURFACE: &str =
    "SELECT b.id, b.value FROM surface s JOIN base b ON b.id = s.base_id WHERE s.value = ?1";
const VARIANT_SURFACES: &str = "SELECT s.base_id, s.id, s.value FROM variant v \
     JOIN surface_variant sv ON sv.variant_id = v.id JOIN surface s ON s.id = sv.surface_id \
     WHERE v.value = ?1";
const BASE_VALUE: &str = "SELECT value FROM base WHERE id = ?1";
const SURFACES: &str = "SELECT value FROM surface WHERE base_id = ?1 ORDER BY id";
const VARIANTS: &str = "SELECT v.value FROM surface s \
     JOIN surface_variant sv ON sv.surface_id = s.id JOIN variant v ON v.id = sv.variant_id \
     WHERE s.base_id = ?1 ORDER BY s.id, sv.variant_id";

/// Wrong (word, lemma) pairs of the dictionary: their forms are searched, not marked.
const BLACKLIST: &[(&str, &str)] = &[
    ("לחתוך", "כנ"),
    ("לבקש", "רצה"),
    ("מתפלל", "בעה"),
    ("לשבת", "נתנ"),
    ("לעבוד", "עשה"),
    ("להעמיד", "קומ"),
    ("כנ", "כנ"),
    ("בנ", "בנ"),
    ("לשים", "שמ"),
    ("לדון", "יד"),
    ("אמ", "אמ"),
    ("להרגיע", "יושב"),
    ("לחייך", "חוה"),
    ("שנ", "שנ"),
    ("עצ", "עצ"),
    ("דנ", "דנ"),
    ("להיכנס", "עלה"),
    ("לשקול", "לקח"),
    ("לבנות", "בנ"),
    ("לשחרר", "שרה"),
    ("להתיר", "שרה"),
];

/// `lexical.db`, opened for the length of each fuzzy search: the file is the app's.
pub(super) struct Lexical {
    path: PathBuf,
}

struct Family {
    base: String,
    terms: Vec<String>,
}

impl Lexical {
    fn open(path: &Path) -> Result<Lexical> {
        let lexical = Lexical {
            path: path.to_path_buf(),
        };
        let conn = lexical.connect()?;
        for sql in [
            BASE_BY_VALUE,
            BASE_BY_SURFACE,
            VARIANT_SURFACES,
            BASE_VALUE,
            SURFACES,
            VARIANTS,
        ] {
            conn.prepare(sql)
                .with_context(|| format!("{} is not a lexical.db", path.display()))?;
        }
        Ok(lexical)
    }

    fn connect(&self) -> Result<Connection> {
        Connection::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("opening {}", self.path.display()))
    }

    /// Add to each word its dictionary forms; `in_phrase` words also get the term budget
    /// of a phrase. An unreadable dictionary adds nothing, as in the app.
    pub(super) fn expand(&self, words: &mut [WordSpec], in_phrase: impl Fn(&WordSpec) -> bool) {
        let conn = self
            .connect()
            .map_err(|e| eprintln!("otzaria-mcp: {e:#}"))
            .ok();
        for word in words {
            let token = normalize(word.text.trim());
            let unquoted = strip_quotes(&token);
            let families = conn
                .as_ref()
                .and_then(|c| select_families(c, &token).ok())
                .unwrap_or_default();
            let (mut marked, mut unmarked) = (Vec::new(), Vec::new());
            let mut taken = HashSet::from([token.clone(), unquoted.clone()]);
            for family in families {
                let list = if is_blacklisted(&token, &family.base) {
                    &mut unmarked
                } else {
                    &mut marked
                };
                for form in family.terms {
                    if form != token && form != unquoted {
                        taken.insert(form.clone());
                        list.push(WordForm::from(form));
                    }
                }
            }
            if in_phrase(word) {
                word.options.max_expanded_terms =
                    Some(MAX_PHRASE_TERMS.saturating_sub(taken.len()).max(1));
            }
            word.options.lexical_forms = marked;
            word.options.unmarked_lexical_forms = unmarked;
        }
    }
}

/// The forms taken so far for one word, over all its lemmas.
#[derive(Default)]
struct Picked(HashSet<String>);

impl Picked {
    fn room(&self) -> usize {
        MAX_FORMS.saturating_sub(self.0.len())
    }

    /// Take `form` into `terms` while under `cap`; true once `terms` is full.
    fn offer(&mut self, terms: &mut Vec<String>, form: &str, cap: usize) -> bool {
        if terms.len() < cap && letters(form) >= MIN_FORM_LETTERS {
            if let Some(term) = index_term(form) {
                if self.0.insert(term.clone()) {
                    terms.push(term);
                }
            }
        }
        terms.len() >= cap
    }

    fn offer_all(
        &mut self,
        conn: &Connection,
        sql: &str,
        base: i64,
        terms: &mut Vec<String>,
        cap: usize,
    ) -> rusqlite::Result<bool> {
        let mut stmt = conn.prepare_cached(sql)?;
        let mut rows = stmt.query([base])?;
        while let Some(row) = rows.next()? {
            if self.offer(terms, &row.get::<_, String>(0)?, cap) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn select_families(conn: &Connection, token: &str) -> rusqlite::Result<Vec<Family>> {
    let keys = lookup_keys(token);
    let snapshot = conn.unchecked_transaction()?;
    let lemmas = match_lemmas(conn, &keys)?;
    let mut picked = Picked::default();
    let mut families = Vec::new();
    for (rank, id, base) in &lemmas {
        let cap = if *rank < SURFACE_ROUTE_RANK {
            PRIMARY_FAMILY_CAP
        } else {
            SECONDARY_FAMILY_CAP
        }
        .min(picked.room());
        if cap == 0 {
            break;
        }
        let mut terms = Vec::new();
        if !picked.offer(&mut terms, base, cap)
            && !picked.offer_all(conn, SURFACES, *id, &mut terms, cap)?
        {
            picked.offer_all(conn, VARIANTS, *id, &mut terms, cap)?;
        }
        if !terms.is_empty() {
            families.push(Family {
                base: base.clone(),
                terms,
            });
        }
    }
    if picked.room() > 0 {
        let reached: HashSet<i64> = lemmas.iter().map(|l| l.1).collect();
        variant_route(conn, token, &keys, &reached, &mut picked, &mut families)?;
    }
    drop(snapshot);
    Ok(families)
}

/// (rank, base id, base value): each lemma once, at its best rank.
fn match_lemmas(conn: &Connection, keys: &[String]) -> rusqlite::Result<Vec<(usize, i64, String)>> {
    let mut lemmas: Vec<(usize, i64, String)> = Vec::new();
    for (route, sql) in [(0, BASE_BY_VALUE), (SURFACE_ROUTE_RANK, BASE_BY_SURFACE)] {
        let mut stmt = conn.prepare_cached(sql)?;
        for (position, key) in keys.iter().enumerate() {
            for row in stmt.query_map([key], |r| Ok((r.get(0)?, r.get(1)?)))? {
                let (id, value) = row?;
                lemmas.push((route + position, id, value));
            }
        }
    }
    lemmas.sort_by_key(|l| (l.1, l.0));
    lemmas.dedup_by_key(|l| l.1);
    lemmas.sort_by_key(|l| (l.0, l.1));
    Ok(lemmas)
}

/// Lemmas reached only through a spelling variant, and only by a form sharing the word's
/// stem.
fn variant_route(
    conn: &Connection,
    token: &str,
    keys: &[String],
    reached: &HashSet<i64>,
    picked: &mut Picked,
    families: &mut Vec<Family>,
) -> rusqlite::Result<()> {
    let word: Vec<char> = normalize_hebrew(token).chars().collect();
    let mut matched: Vec<(i64, i64, String)> = Vec::new();
    let mut stmt = conn.prepare_cached(VARIANT_SURFACES)?;
    for key in keys {
        for row in stmt.query_map([key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))? {
            let (base, id, surface): (i64, i64, String) = row?;
            if !reached.contains(&base)
                && letters(&surface) >= MIN_VARIANT_SURFACE_LETTERS
                && shares_stem(&word, &surface)
            {
                matched.push((base, id, surface));
            }
        }
    }
    matched.sort_by_key(|m| (m.0, m.1));
    matched.dedup_by_key(|m| m.1);
    for group in matched.chunk_by(|a, b| a.0 == b.0) {
        let cap = VARIANT_ROUTE_CAP.min(picked.room());
        if cap == 0 {
            break;
        }
        let mut terms = Vec::new();
        for (_, _, surface) in group {
            if picked.offer(&mut terms, surface, cap) {
                break;
            }
        }
        if !terms.is_empty() {
            let base = conn.query_row(BASE_VALUE, [group[0].0], |r| r.get(0))?;
            families.push(Family { base, terms });
        }
    }
    Ok(())
}

fn is_blacklisted(token: &str, base: &str) -> bool {
    let (token, base) = (normalize_hebrew(token), normalize_hebrew(base));
    BLACKLIST
        .iter()
        .any(|(t, b)| normalize_hebrew(t) == token && normalize_hebrew(b) == base)
}

/// Up to five spellings a word is looked up by, the most literal first.
fn lookup_keys(token: &str) -> Vec<String> {
    let written = canonical_key(token);
    let finalized = finalize_words(&written);
    let other_quotes = if finalized.contains('"') {
        Some(finalized.replace('"', "״"))
    } else if finalized.contains('״') {
        Some(finalized.replace('״', "\""))
    } else {
        None
    };
    let unquoted = finalize_words(&finalized.replace(['"', '\'', '״', '׳'], ""));
    let mut keys: Vec<String> = Vec::new();
    let all = [Some(written), Some(finalized), other_quotes, Some(unquoted)];
    for key in all.into_iter().flatten().chain([normalize_hebrew(token)]) {
        if !key.is_empty() && !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys
}

/// Points `lexical.db` was built without (te'amim, vowels, the shin and sin dots).
fn is_point(c: char) -> bool {
    matches!(c, '\u{0591}'..='\u{05AF}' | '\u{05B0}'..='\u{05BD}' | '\u{05C1}' | '\u{05C2}' | '\u{05C7}')
}

fn collapse_spaces(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn canonical_key(s: &str) -> String {
    let kept: String = s
        .chars()
        .filter(|c| !is_point(*c))
        .map(|c| if c == '\u{05BE}' { ' ' } else { c })
        .collect();
    collapse_spaces(&kept)
}

/// [`canonical_key`] without quotes and with ordinary letters for final ones.
fn normalize_hebrew(s: &str) -> String {
    let kept: String = canonical_key(s)
        .chars()
        .filter(|c| !matches!(c, '"' | '\'' | '״' | '׳'))
        .map(|c| match c {
            'ך' => 'כ',
            'ם' => 'מ',
            'ן' => 'נ',
            'ף' => 'פ',
            'ץ' => 'צ',
            c => c,
        })
        .collect();
    collapse_spaces(&kept)
}

fn finalize_words(s: &str) -> String {
    s.split(' ')
        .map(finalize_word)
        .collect::<Vec<_>>()
        .join(" ")
}

fn finalize_word(word: &str) -> String {
    let mut chars: Vec<char> = word.chars().collect();
    if let Some(last) = chars.last_mut() {
        *last = match *last {
            'כ' => 'ך',
            'מ' => 'ם',
            'נ' => 'ן',
            'פ' => 'ף',
            'צ' => 'ץ',
            c => c,
        };
    }
    chars.into_iter().collect()
}

fn letters(s: &str) -> usize {
    s.chars().filter(|c| ('א'..='ת').contains(c)).count()
}

/// A dictionary form as the index spells it, `None` for several words.
fn index_term(form: &str) -> Option<String> {
    let form = normalize(form);
    let mut words = form.split_whitespace();
    let (Some(word), None) = (words.next(), words.next()) else {
        return None;
    };
    Some(finalize_word(word))
}

/// Whether `surface` holds the word, or starts like it once prefixes are taken off.
fn shares_stem(word: &[char], surface: &str) -> bool {
    let surface: Vec<char> = normalize_hebrew(surface).chars().collect();
    if word.is_empty() || surface.is_empty() {
        return false;
    }
    stems(word).any(|w| {
        let head = &w[..w.len().min(2)];
        surface.windows(w.len()).any(|run| run == w) || stems(&surface).any(|s| s.starts_with(head))
    })
}

/// The word with up to three prefix letters taken off, three letters left at least.
fn stems(word: &[char]) -> impl Iterator<Item = &[char]> {
    let deepest = word
        .iter()
        .take(3.min(word.len().saturating_sub(3)))
        .take_while(|c| matches!(c, 'ו' | 'ב' | 'כ' | 'ל' | 'מ' | 'ש' | 'ה' | 'ד'))
        .count();
    (0..=deepest).map(|n| &word[n..])
}

// ── spelling ─────────────────────────────────────────────────────────────────

/// A word as the index spells it: no marks, lower case, ASCII quotes.
pub(super) fn normalize(text: &str) -> String {
    fold_presentation_forms(text)
        .chars()
        .filter(|c| {
            !matches!(c, '\u{0591}'..='\u{05BD}' | '\u{05BF}' | '\u{05C1}'..='\u{05C2}'
                | '\u{05C4}'..='\u{05C5}' | '\u{05C7}' | '\u{0300}'..='\u{036F}')
        })
        .map(|c| match c {
            '״' => '"',
            '׳' => '\'',
            c => c,
        })
        .collect::<String>()
        .to_lowercase()
}

/// Hebrew presentation forms (U+FB1D–U+FB4F) as their letters and marks.
pub(super) fn fold_presentation_forms(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let folded = match c {
            '\u{FB1D}' => "\u{05D9}\u{05B4}",
            '\u{FB1E}' => "",
            '\u{FB1F}' => "\u{05F2}\u{05B7}",
            '\u{FB20}' => "\u{05E2}",
            '\u{FB21}' => "\u{05D0}",
            '\u{FB22}' => "\u{05D3}",
            '\u{FB23}' => "\u{05D4}",
            '\u{FB24}' => "\u{05DB}",
            '\u{FB25}' => "\u{05DC}",
            '\u{FB26}' => "\u{05DD}",
            '\u{FB27}' => "\u{05E8}",
            '\u{FB28}' => "\u{05EA}",
            '\u{FB2A}' => "\u{05E9}\u{05C1}",
            '\u{FB2B}' => "\u{05E9}\u{05C2}",
            '\u{FB2C}' => "\u{05E9}\u{05BC}\u{05C1}",
            '\u{FB2D}' => "\u{05E9}\u{05BC}\u{05C2}",
            '\u{FB2E}' => "\u{05D0}\u{05B7}",
            '\u{FB2F}' => "\u{05D0}\u{05B8}",
            '\u{FB30}' => "\u{05D0}\u{05BC}",
            '\u{FB31}' => "\u{05D1}\u{05BC}",
            '\u{FB32}' => "\u{05D2}\u{05BC}",
            '\u{FB33}' => "\u{05D3}\u{05BC}",
            '\u{FB34}' => "\u{05D4}\u{05BC}",
            '\u{FB35}' => "\u{05D5}\u{05BC}",
            '\u{FB36}' => "\u{05D6}\u{05BC}",
            '\u{FB38}' => "\u{05D8}\u{05BC}",
            '\u{FB39}' => "\u{05D9}\u{05BC}",
            '\u{FB3A}' => "\u{05DA}\u{05BC}",
            '\u{FB3B}' => "\u{05DB}\u{05BC}",
            '\u{FB3C}' => "\u{05DC}\u{05BC}",
            '\u{FB3E}' => "\u{05DE}\u{05BC}",
            '\u{FB40}' => "\u{05E0}\u{05BC}",
            '\u{FB41}' => "\u{05E1}\u{05BC}",
            '\u{FB43}' => "\u{05E3}\u{05BC}",
            '\u{FB44}' => "\u{05E4}\u{05BC}",
            '\u{FB46}' => "\u{05E6}\u{05BC}",
            '\u{FB47}' => "\u{05E7}\u{05BC}",
            '\u{FB48}' => "\u{05E8}\u{05BC}",
            '\u{FB49}' => "\u{05E9}\u{05BC}",
            '\u{FB4A}' => "\u{05EA}\u{05BC}",
            '\u{FB4B}' => "\u{05D5}\u{05B9}",
            '\u{FB4C}' => "\u{05D1}\u{05BF}",
            '\u{FB4D}' => "\u{05DB}\u{05BF}",
            '\u{FB4E}' => "\u{05E4}\u{05BF}",
            '\u{FB4F}' => "\u{05D0}\u{05DC}",
            c => {
                out.push(c);
                continue;
            }
        };
        out.push_str(folded);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_is_loaded_by_the_first_search_that_uses_it() {
        let lexicons = Lexicons::open(None, None);
        assert!(lexicons.translations.get().is_none() && lexicons.acronyms.get().is_none());
        assert_eq!(lexicons.translate("רזא"), ["סוד"]);
        assert!(lexicons.translations.get().is_some() && lexicons.acronyms.get().is_none());
        let phrases = lexicons.acronym_phrases(&["ק\"ש"]);
        assert!(phrases.contains(&vec!["קריאת".to_string(), "שמע".to_string()]));
    }
}
