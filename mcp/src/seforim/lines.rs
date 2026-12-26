//! What the new index leaves to `seforim.db`: a hit's place, reference, section and text.
//! Every text read skips publisher-protected books.

use std::collections::HashMap;
use std::sync::LazyLock;

use anyhow::Result;
use regex::Regex;
use rusqlite::Connection;

use crate::db::Db;

/// SQL parameters per statement.
const BATCH: usize = 400;

pub(super) struct Line {
    book_id: i64,
    pub(super) index: i64,
    /// The headings above the line. `None`: it is under none.
    pub(super) reference: Option<String>,
    /// The line as the index read it. `None`: the text may not be shown, or is missing.
    pub(super) text: Option<String>,
    pub(super) restricted: bool,
}

/// The lines `wanted`, each given with its book in the index, and their text when
/// `with_text` is set. A line the database now has in another book is left out: it is
/// not the line that was indexed.
pub(super) fn read(db: &Db, wanted: &[(u64, u64)], with_text: bool) -> Result<HashMap<u64, Line>> {
    let mut lines = HashMap::with_capacity(wanted.len());
    if wanted.is_empty() {
        return Ok(lines);
    }
    let indexed: HashMap<i64, i64> = wanted.iter().map(|w| (w.0 as i64, w.1 as i64)).collect();
    let mut inner = db.lock()?;
    for chunk in wanted.chunks(BATCH) {
        let sql = format!(
            "SELECT id, bookId, lineIndex FROM line WHERE id IN ({})",
            vec!["?"; chunk.len()].join(",")
        );
        let mut stmt = inner.conn.prepare(&sql)?;
        let ids = chunk.iter().map(|w| w.0 as i64);
        let mut rows = stmt.query(rusqlite::params_from_iter(ids))?;
        while let Some(row) = rows.next()? {
            let (id, book_id): (i64, i64) = (row.get(0)?, row.get(1)?);
            if indexed.get(&id) != Some(&book_id) {
                continue;
            }
            let line = Line {
                book_id,
                index: row.get(2)?,
                reference: None,
                text: None,
                restricted: false,
            };
            lines.insert(id as u64, line);
        }
    }
    for (id, path) in heading_paths(&inner.conn, lines.keys().copied())? {
        if let Some(line) = lines.get_mut(&id) {
            line.reference = Some(path);
        }
    }
    if with_text {
        let protected = db.protected_among(&inner, lines.values().map(|l| l.book_id))?;
        for line in lines.values_mut() {
            line.restricted = protected.contains(&line.book_id);
        }
        let ids: Vec<i64> = lines.keys().map(|id| *id as i64).collect();
        for (id, html) in db.texts_by_line_id(&mut inner, &ids)? {
            if let Some(line) = lines.get_mut(&(id as u64)) {
                line.text = Some(note_layout(html));
            }
        }
    }
    Ok(lines)
}

/// The path of headings each line is under, outermost first: the reference the previous
/// index kept. Lines under no heading are absent.
fn heading_paths(
    conn: &Connection,
    ids: impl Iterator<Item = u64>,
) -> Result<HashMap<u64, String>> {
    let under = toc_entries(conn, ids)?;
    let mut entries: HashMap<i64, (Option<i64>, String)> = HashMap::new();
    let mut next: Vec<i64> = under.values().copied().collect();
    while !next.is_empty() {
        next.sort_unstable();
        next.dedup();
        let mut parents = Vec::new();
        for chunk in next.chunks(BATCH) {
            // CROSS JOIN: with statistics in the file the planner would scan `tocText`.
            let sql = format!(
                "SELECT e.id, e.parentId, t.text FROM tocEntry e CROSS JOIN tocText t \
                   ON t.id = e.textId WHERE e.id IN ({})",
                vec!["?"; chunk.len()].join(",")
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(chunk))?;
            while let Some(row) = rows.next()? {
                let parent: Option<i64> = row.get(1)?;
                parents.extend(parent);
                let text: String = row.get(2)?;
                entries.insert(row.get(0)?, (parent, super::heading_text(&text)));
            }
        }
        parents.retain(|id| !entries.contains_key(id));
        next = parents;
    }
    let path = |entry: i64| {
        let mut texts = Vec::new();
        let mut at = Some(entry);
        while let Some((parent, text)) = at.and_then(|id| entries.get(&id)) {
            texts.push(text.as_str());
            // A cycle in the table must not hang the search.
            at = parent.filter(|_| texts.len() < 64);
        }
        texts.reverse();
        texts.join(", ")
    };
    let paths = under.into_iter().map(|(id, entry)| (id, path(entry)));
    Ok(paths.filter(|(_, path)| !path.is_empty()).collect())
}

/// The lines around a hit whose own line is short: up to two before and two after it, as
/// (before, after).
pub(super) fn context(db: &Db, line_id: u64) -> Result<(String, String)> {
    let mut inner = db.lock()?;
    let sql = format!(
        "SELECT l.lineIndex - m.lineIndex, {} FROM line m JOIN line l ON l.bookId = m.bookId \
           AND l.lineIndex BETWEEN m.lineIndex - 2 AND m.lineIndex + 2 {} \
          WHERE m.id = ?1 AND l.id <> m.id {} ORDER BY l.lineIndex",
        db.content_col(),
        db.content_join(),
        db.unprotected_line(),
    );
    let rows: Vec<(i64, rusqlite::types::Value)> = {
        let mut stmt = inner.conn.prepare(&sql)?;
        let rows = stmt.query_map([line_id as i64], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let (mut before, mut after) = (Vec::new(), Vec::new());
    for (offset, content) in rows {
        let text = inner.codec.text_lossy(&content);
        if !text.is_empty() {
            if offset < 0 { &mut before } else { &mut after }.push(text);
        }
    }
    Ok((before.join(" "), after.join(" ")))
}

/// The table-of-contents entry each line is under; lines without one are absent.
pub(super) fn sections(db: &Db, ids: impl Iterator<Item = u64>) -> Result<HashMap<u64, i64>> {
    toc_entries(&db.lock()?.conn, ids)
}

fn toc_entries(conn: &Connection, ids: impl Iterator<Item = u64>) -> Result<HashMap<u64, i64>> {
    let has = |sql: &str| conn.prepare(sql).is_ok();
    let sql = if has("SELECT lineId, tocEntryId FROM line_toc") {
        "SELECT tocEntryId FROM line_toc WHERE lineId = ?1"
    } else if has("SELECT tocEntryId FROM line") {
        "SELECT tocEntryId FROM line WHERE id = ?1 AND tocEntryId IS NOT NULL"
    } else {
        return Ok(HashMap::new());
    };
    let snapshot = conn.unchecked_transaction()?;
    let mut stmt = conn.prepare(sql)?;
    let mut out = HashMap::new();
    for id in ids {
        let mut rows = stmt.query([id as i64])?;
        if let Some(row) = rows.next()? {
            out.insert(id, row.get(0)?);
        }
    }
    drop(stmt);
    drop(snapshot);
    Ok(out)
}

// ── footnotes ────────────────────────────────────────────────────────────────

/// The line with the contents of its footnote markers and bodies cut out, then one part
/// per run of adjacent ones: how the app's index builder lays a line out.
pub(super) fn note_layout(html: String) -> String {
    static MARKUP: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("<[^>]*>|&[^;]+;").expect("a valid pattern"));
    let ranges = note_ranges(&html);
    if ranges.is_empty() {
        return html;
    }
    let mut body = String::with_capacity(html.len());
    let mut parts: Vec<String> = Vec::new();
    let mut last = 0;
    for (start, end) in ranges {
        let between = &html[last..start];
        body.push_str(between);
        body.push(' ');
        let note = &html[start..end];
        let adjacent = !MARKUP
            .replace_all(between, " ")
            .contains(char::is_alphanumeric);
        match parts.last_mut() {
            Some(part) if adjacent => {
                part.push(' ');
                part.push_str(note);
            }
            _ => parts.push(note.to_string()),
        }
        last = end;
    }
    body.push_str(&html[last..]);
    seforim_engine::join_parts(&body, &parts)
}

const VOID_TAGS: &[&str] = &[
    "br", "hr", "img", "input", "meta", "link", "wbr", "area", "base", "embed", "param", "source",
    "track", "col",
];

/// The contents of footnote markers (`<sup class="footnote-marker">`) and of footnote
/// bodies (class `footnote` outside a `sup`), outermost only.
fn note_ranges(html: &str) -> Vec<(usize, usize)> {
    struct Open {
        name: String,
        start: usize,
        note: bool,
    }
    let mut out = Vec::new();
    if !html.to_ascii_lowercase().contains("footnote") {
        return out;
    }
    let mut stack: Vec<Open> = Vec::new();
    let mut at = 0;
    while let Some(lt) = html[at..].find('<').map(|i| at + i) {
        let Some(gt) = html[lt..].find('>').map(|i| lt + i) else {
            break;
        };
        at = gt + 1;
        let tag = &html[lt + 1..gt];
        let (tag, closing) = match tag.strip_prefix('/') {
            Some(tag) => (tag, true),
            None => (tag, false),
        };
        let name_len = tag
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(tag.len());
        if name_len == 0 {
            continue;
        }
        let name = tag[..name_len].to_ascii_lowercase();
        if closing {
            match stack.iter().rposition(|open| open.name == name) {
                None => stack.clear(),
                Some(i) => {
                    if stack[i].note && stack[i].start < lt {
                        out.push((stack[i].start, lt));
                    }
                    stack.truncate(i);
                }
            }
            continue;
        }
        if tag.trim_end().ends_with('/') || VOID_TAGS.contains(&name.as_str()) {
            continue;
        }
        let attrs = &tag[name_len..];
        let in_note = stack.iter().any(|open| open.note);
        let in_sup = stack.iter().any(|open| open.name == "sup");
        let note = !in_note
            && if name == "sup" {
                has_class(attrs, "footnote-marker")
            } else {
                !in_sup && has_class(attrs, "footnote")
            };
        if note || !stack.is_empty() || name == "sup" {
            stack.push(Open {
                name,
                start: gt + 1,
                note,
            });
        }
    }
    out
}

/// Whether the attributes of a tag give it the class `class`.
fn has_class(attrs: &str, class: &str) -> bool {
    let mut rest = attrs.trim_start();
    while !rest.is_empty() {
        let end = rest
            .find(|c: char| c.is_whitespace() || c == '=')
            .unwrap_or(rest.len());
        let name = &rest[..end];
        rest = rest[end..].trim_start();
        let Some(value) = rest.strip_prefix('=') else {
            if end == 0 {
                return false;
            }
            continue;
        };
        let value = value.trim_start();
        let (value, after) = match value.chars().next() {
            Some(quote @ ('"' | '\'')) => match value[1..].split_once(quote) {
                Some(split) => split,
                None => return false,
            },
            _ => value.split_at(value.find(char::is_whitespace).unwrap_or(value.len())),
        };
        if name.eq_ignore_ascii_case("class") {
            return value
                .split_ascii_whitespace()
                .any(|c| c.eq_ignore_ascii_case(class));
        }
        rest = after.trim_start();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_become_parts_after_the_body() {
        let line = "אמר<sup class=\"footnote-marker\">1</sup><i class=\"footnote\">הערה א</i> רבי \
                    <b>יוחנן</b><sup class='footnote-marker'>2</sup> סוף";
        assert_eq!(
            note_layout(line.to_string()),
            seforim_engine::join_parts(
                "אמר<sup class=\"footnote-marker\"> </sup><i class=\"footnote\"> </i> רבי \
                 <b>יוחנן</b><sup class='footnote-marker'> </sup> סוף",
                &["1 הערה א", "2"],
            )
        );
    }

    #[test]
    fn a_line_without_notes_is_unchanged() {
        for line in ["שלום <sup>1</sup>", "footnote", "<i class=\"note\">א</i>"] {
            assert_eq!(note_layout(line.to_string()), line);
        }
    }
}
