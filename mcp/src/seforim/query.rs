//! A [`SearchRequest`] as the new engine's [`SearchOptions`], by the app's own rules
//! (`otzaria_query.dart` in SeforimSearchEngine): how the query splits into words, what
//! each option means per word, and the limits the engine leaves to its host.

use std::sync::LazyLock;

use anyhow::{ensure, Result};
use regex::Regex;
use search_engine::api::search_engine::{SearchScope, WordMatchMode};
use seforim_engine::{
    ExcludeOptions, PhraseOptions, ProximitySpec, SearchOptions, TypoModeSpec, WordForm,
    WordMatchSpec, WordOptions, WordSpec,
};

use super::lexicons::{fold_presentation_forms, Lexicons};
use crate::search::{fuzzy_distance, parse_scope, parse_word_match, Mode, SearchRequest};

/// Words of context on each side of a snippet (the app's value).
pub(super) const CONTEXT_WORDS: usize = 8;

/// The longest phrase also sought over the end of a line: the engine's pass for that
/// takes time by the square of the number of words, and memory by the number.
pub(super) const CROSS_LINE_WORDS: usize = 30;

/// The most words of one search: each takes the engine about 3 MB, and up to 20 MB in a
/// fuzzy one.
pub(super) const MAX_WORDS: usize = 200;
pub(super) const MAX_FUZZY_WORDS: usize = 50;

/// The words between neighbours of a quoted phrase in a fuzzy search with `lexical.db`.
const LEXICAL_PHRASE_GAP: u32 = 1;

/// The query's words, each with the quoted phrase it is part of.
pub(super) fn split_words(query: &str) -> Vec<(String, Option<u32>)> {
    // A numeric entity is its character; a named one separates words.
    static ENTITY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)&(?:#(?:x([0-9a-f]+)|([0-9]+));?|(?:nbsp|ensp|emsp|thinsp);?|[a-z][a-z0-9]*;)",
        )
        .expect("a valid pattern")
    });
    static IN_WORD: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"^[\p{L}\p{M}0-9"']$"#).expect("a valid pattern"));

    let decoded = ENTITY.replace_all(query, |m: &regex::Captures<'_>| {
        let code = match (m.get(1), m.get(2)) {
            (None, None) => return " ".to_string(),
            (Some(hex), _) => u32::from_str_radix(hex.as_str(), 16).ok(),
            (_, Some(dec)) => dec.as_str().parse().ok(),
        };
        code.and_then(char::from_u32)
            .map_or_else(|| m[0].to_string(), String::from)
    });
    let folded = fold_presentation_forms(&decoded);
    let mut buf = [0u8; 4];
    let chars: Vec<char> = seforim_engine::reduce_paired_readings(&folded)
        .chars()
        .filter_map(|c| match c {
            '״' | '“' | '”' | '„' => Some('"'),
            '׳' | '‘' | '’' => Some('\''),
            // Neither a letter nor a separator: the word goes on without it.
            '*' | '[' | ']' | '^' | '$' | '\\' | '+' | '.' | '~' | '`' => None,
            '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}' => None,
            c if IN_WORD.is_match(c.encode_utf8(&mut buf)) => Some(c),
            _ => Some(' '),
        })
        .collect();

    let phrases = quoted_spans(&chars);
    let mut words = Vec::new();
    let mut at = 0;
    while at < chars.len() {
        if chars[at] == ' ' {
            at += 1;
            continue;
        }
        let start = at;
        while at < chars.len() && chars[at] != ' ' {
            at += 1;
        }
        let word: String = chars[start..at].iter().collect();
        let word = word.replace("''", "\"");
        let word = word.trim_matches('"').trim_start_matches('\'');
        if word.is_empty() {
            continue;
        }
        let phrase = phrases
            .iter()
            .position(|&(from, to)| start < to && at > from);
        words.push((word.to_string(), phrase.map(|p| p as u32)));
    }
    words
}

/// The quoted phrases' ranges: a `"` opens or closes one unless it stands between two
/// Hebrew letters (an acronym's gershayim).
fn quoted_spans(chars: &[char]) -> Vec<(usize, usize)> {
    let letter = |c: Option<char>| c.is_some_and(|c| ('\u{05D0}'..='\u{05EA}').contains(&c));
    let mut spans = Vec::new();
    let mut open = None;
    let mut previous = None;
    for (i, &c) in chars.iter().enumerate() {
        if c == '"' && !(letter(previous) && letter(chars.get(i + 1).copied())) {
            match open.take() {
                None => open = Some(i + 1),
                Some(start) => {
                    if chars[start..i].iter().any(|c| *c != ' ') {
                        spans.push((start, i));
                    }
                }
            }
        }
        if !matches!(c, '\u{0591}'..='\u{05BD}' | '\u{05BF}'..='\u{05C7}') {
            previous = Some(c);
        }
    }
    spans
}

/// `req` as an engine search, without its book filter and order. `None`: no word to
/// search.
pub(super) fn search_options(
    req: &SearchRequest,
    lexicons: &Lexicons,
) -> Result<Option<SearchOptions>> {
    let mode = req.effective_mode();
    let advanced = mode == Mode::Advanced;
    let scope = parse_scope(&req.scope)?;
    let word_match = match parse_word_match(&req.word_match)? {
        (None, _) => WordMatchSpec::All,
        (Some(WordMatchMode::All), _) => WordMatchSpec::All,
        (Some(WordMatchMode::AnyWord), _) => WordMatchSpec::AnyWord,
        (Some(WordMatchMode::MostWords), _) => WordMatchSpec::MostWords,
        (Some(WordMatchMode::AtLeast), n) => WordMatchSpec::AtLeast {
            count: n.unwrap_or(1) as usize,
        },
    };
    let partial = advanced && !matches!(word_match, WordMatchSpec::All);

    let mut words = split_words(&req.query);
    if partial {
        // Each distinct word counts once.
        let mut kept: Vec<(String, Option<u32>)> = Vec::new();
        for word in words {
            if word.1.is_some() || !kept.contains(&word) {
                kept.push(word);
            }
        }
        words = kept;
    }
    if words.is_empty() {
        return Ok(None);
    }

    let lexical = lexicons.lexical.as_ref().filter(|_| mode == Mode::Fuzzy);
    // The whole query one quoted phrase: every word with its approximate forms, in order.
    let lexical_phrase = lexical.is_some()
        && words.len() > 1
        && words[0].1.is_some()
        && words.iter().all(|w| w.1 == words[0].1);
    // Without the dictionary a fuzzy search has no phrases.
    let no_phrases = lexical_phrase || (mode == Mode::Fuzzy && lexical.is_none());

    let options = if advanced {
        req.options.clone()
    } else {
        crate::search::WordOptions::default()
    };
    // Any letters around a word: thousands of forms, which make the engine's pass over a
    // line's end take up to half a minute, for about one hit in a hundred.
    let any_letters = options.partial_word || options.prefixes || options.suffixes;
    let several = words.len() > 1;
    let mut terms: Vec<WordSpec> = words
        .iter()
        .map(|(text, phrase)| {
            let mut word = WordSpec {
                text: text.clone(),
                options: word_flags(&options),
            };
            word.options.phrase = phrase.filter(|_| !no_phrases);
            if mode == Mode::Fuzzy {
                word.options.fuzzy_distance = Some(fuzzy_distance(req));
            }
            limit_expansion(&mut word, &options, several);
            if options.aramaic_translation {
                // A phrase would put each of its words in this word's place.
                let one_word = |form: &String| split_words(form).len() == 1;
                for translation in lexicons.translate(text).into_iter().filter(one_word) {
                    let mut form = WordSpec::new(translation);
                    limit_expansion(&mut form, &options, several);
                    word.options.alternatives.push(WordForm::from(form));
                }
            }
            word
        })
        .collect();

    if let Some(lexical) = lexical {
        lexical.expand(&mut terms, |word| {
            lexical_phrase || word.options.phrase.is_some()
        });
    }

    let distance = if advanced {
        req.distance.unwrap_or(0)
    } else {
        0
    };
    let in_order = |count: usize, gap: u32| {
        (count > 1).then(|| ProximitySpec::Ordered {
            gaps: vec![gap; count - 1],
        })
    };
    let vocalized = req.match_nikud || req.match_taamim;
    // Words in their order, `distance` apart; otherwise anywhere in the line or section.
    let ordered = !(partial || mode == Mode::Fuzzy || (advanced && !is_word_distance(&scope)));
    let proximity = if lexical_phrase {
        in_order(words.len(), LEXICAL_PHRASE_GAP)
    } else if ordered {
        in_order(words.len(), distance)
    } else {
        None
    };

    let mut exclude = None;
    if advanced {
        let negatives = split_words(req.negative_query.as_deref().unwrap_or_default());
        if !negatives.is_empty() {
            exclude = Some(ExcludeOptions {
                proximity: in_order(negatives.len(), distance),
                ..ExcludeOptions::default()
            });
        }
        terms.extend(negatives.into_iter().map(|(text, _)| {
            let mut word = WordSpec::new(text);
            word.options.exclude = Some(true);
            word
        }));
    }

    let most = if mode == Mode::Fuzzy {
        MAX_FUZZY_WORDS
    } else {
        MAX_WORDS
    };
    ensure!(
        terms.len() <= most,
        "the query has {} words, and one search takes up to {most}: search for a short \
         distinctive part of the text",
        terms.len()
    );

    let texts: Vec<&str> = words.iter().map(|w| w.0.as_str()).collect();
    let phrase_alternatives = if options.acronyms && !vocalized {
        lexicons
            .acronym_phrases(&texts)
            .into_iter()
            .map(|phrase| PhraseOptions {
                // A lone acronym is stored without its quotes in the dictionary.
                ignore_quotes: phrase.len() == 1,
                terms: phrase.into_iter().map(WordSpec::new).collect(),
            })
            .collect()
    } else {
        Vec::new()
    };

    Ok(Some(SearchOptions {
        terms,
        match_nikud: req.match_nikud,
        match_teamim: req.match_taamim,
        typo_mode: TypoModeSpec::SampledList,
        window_per_form: true,
        word_match: advanced.then_some(word_match),
        context_words: CONTEXT_WORDS,
        proximity,
        exclude,
        phrase_alternatives,
        // Only a phrase continues to the next line.
        cross_line: ordered && !vocalized && !any_letters && words.len() <= CROSS_LINE_WORDS,
        same_section: advanced && matches!(scope, SearchScope::SameSection),
        lexical_fuzzy: lexical.is_some(),
        ..SearchOptions::default()
    }))
}

fn is_word_distance(scope: &SearchScope) -> bool {
    matches!(scope, SearchScope::WordDistance)
}

fn word_flags(on: &crate::search::WordOptions) -> WordOptions {
    let flag = |on: bool| on.then_some(true);
    WordOptions {
        advanced_prefixes: flag(on.prefixes),
        advanced_suffixes: flag(on.suffixes),
        grammar_prefixes: flag(on.grammatical_prefixes),
        grammar_suffixes: flag(on.grammatical_suffixes),
        ktiv_male_haser: flag(on.full_deficient_spelling),
        part_of_word: flag(on.partial_word),
        spelling_errors: flag(on.typos),
        aramaic_prefixes: flag(on.aramaic_prefixes),
        aramaic_suffixes: flag(on.aramaic_suffixes),
        ignore_quotes: flag(on.ignore_quotes),
        ..WordOptions::default()
    }
}

/// The expansion limits the app sets per word: letters around a root by its length, and
/// fewer spelling variants where several options multiply.
fn limit_expansion(word: &mut WordSpec, on: &crate::search::WordOptions, several_words: bool) {
    let root = word
        .text
        .chars()
        .filter(|c| !matches!(c, '\u{0591}'..='\u{05C7}' | '\u{0300}'..='\u{036F}'))
        .count();
    let limits = &mut word.options;
    // Both sides together have the engine's part-of-word window.
    if !on.partial_word && on.prefixes && !on.suffixes {
        limits.prefix_max_letters = Some(match root {
            0 => 0,
            1 => 5,
            2 => 4,
            _ => 3,
        });
    }
    if !on.partial_word && on.suffixes && !on.prefixes {
        limits.suffix_max_letters = Some(match root {
            0 => 0,
            1 => 7,
            2 => 6,
            _ => 5,
        });
    }
    let affixes = on.grammatical_prefixes || on.grammatical_suffixes || on.aramaic_prefixes;
    if on.full_deficient_spelling && affixes {
        limits.ktiv_max_variants = Some(16);
    }
    if on.typos && several_words {
        limits.typo_list_max = Some(64);
    }
}
