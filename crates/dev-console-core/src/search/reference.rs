//! What the index has to agree with: every entry scored on its own and the whole library sorted.
//! It is the ranking the finder shipped with, kept as it was so the two can be compared.

use super::*;

/// Pre-lowercased search keys for one entry. A ranking pass builds one of these per entry
/// once, so neither term matching nor the sort comparator re-lowercases name, type,
/// description and tags (the comparator alone was O(n log n) allocations per search).
struct SearchKey<'a> {
    entry: &'a EntryMeta,
    name: String,
    entry_type: String,
    description: String,
    tags: Vec<String>,
}

impl<'a> SearchKey<'a> {
    fn new(entry: &'a EntryMeta) -> SearchKey<'a> {
        SearchKey {
            entry,
            name: entry.name.to_lowercase(),
            entry_type: entry.entry_type.to_lowercase(),
            description: entry.description.to_lowercase(),
            tags: entry.tags.iter().map(|t| t.to_lowercase()).collect(),
        }
    }
}

/// Best tier a single term matches at, or None when it does not match at all.
fn match_term(entry: &SearchKey<'_>, term: &Term) -> Option<Tier> {
    let name = entry.name.as_str();
    let entry_type = entry.entry_type.as_str();
    let description = entry.description.as_str();
    let tags: &[String] = &entry.tags;

    match term.field {
        Some(Field::Type) => {
            if entry_type == term.text {
                Some(Tier::Exact)
            } else if entry_type.starts_with(&term.text) || token_prefix(entry_type, &term.text) {
                Some(Tier::Prefix)
            } else if entry_type.contains(&term.text) {
                Some(Tier::Field)
            } else {
                None
            }
        }
        Some(Field::Tag) => {
            if tags.iter().any(|t| t == &term.text) {
                Some(Tier::Exact)
            } else if tags.iter().any(|t| t.starts_with(&term.text)) {
                Some(Tier::Prefix)
            } else if tags.iter().any(|t| t.contains(&term.text)) {
                Some(Tier::Field)
            } else {
                None
            }
        }
        None => {
            if name == term.text {
                return Some(Tier::Exact);
            }
            if name.starts_with(&term.text) {
                return Some(Tier::Prefix);
            }
            if token_prefix(name, &term.text) {
                return Some(Tier::TokenPrefix);
            }
            if name.contains(&term.text) {
                return Some(Tier::Contains);
            }
            if entry_type.contains(&term.text)
                || description.contains(&term.text)
                || tags.iter().any(|t| t.contains(&term.text))
            {
                return Some(Tier::Field);
            }
            if term.text.chars().count() >= 2 && fuzzy(name, &term.text) {
                return Some(Tier::Fuzzy);
            }
            None
        }
    }
}

/// Deterministic ranking: the worst tier any term matches at decides the bucket, usage and
/// pinning only break ties inside a bucket, and the id keeps the order stable.
fn score(entry: &SearchKey<'_>, terms: &[Term]) -> Option<(u8, bool, i64)> {
    if terms.is_empty() {
        return Some((0, entry.entry.pinned, entry.entry.usage_count));
    }
    let mut worst = Tier::Exact as u8;
    for term in terms {
        let tier = match_term(entry, term)?;
        worst = worst.max(tier as u8);
    }
    Some((worst, entry.entry.pinned, entry.entry.usage_count))
}

/// True when `entry` is a command of the project the finder was opened from. Two ways in, matching the
/// two ways a command comes to be about a project:
///
/// * its stored working directory resolves (with `~` expanded exactly as execution expands it) to
///   the project root or something below it;
/// * it carries a `project:<name>` tag naming the same folder, compared case-insensitively -
///   which also covers a command saved with an absolute path through a symlink, or none at all.
///
/// Nothing is ever in context without a context, which is what keeps `rank` behaving exactly as it
/// did before this existed.
fn in_context(entry: &EntryMeta, context: Option<&FinderContext>) -> bool {
    let Some(context) = context else {
        return false;
    };
    // A project's *commands* move up. A secret tagged for a project is still just a secret.
    if entry.kind != crate::models::Kind::Command {
        return false;
    }
    let tag = format!("project:{}", context.name).to_lowercase();
    if entry.tags.iter().any(|tagged| tagged.to_lowercase() == tag) {
        return true;
    }
    if entry.working_directory.trim().is_empty() {
        return false;
    }
    crate::execution::expand_working_directory(&entry.working_directory)
        .ok()
        .flatten()
        .is_some_and(|directory| directory.starts_with(&context.root))
}

/// As [`rank`], but putting the entries of `context` - the project the terminal the palette was
/// opened from is in - ahead of the rest.
///
/// Context only ever reorders *inside* a decision, never replaces one:
///
/// * empty query: pinned, then in context, then most recently used, then most used, then name;
/// * with a query: the worst tier any term matches at still decides first, so an exact match in
///   another project still beats a fuzzy one in this one; within a tier, in-context entries come
///   before usage.
pub fn rank_in_context(
    entries: &[EntryMeta],
    query: &str,
    limit: usize,
    context: Option<&FinderContext>,
) -> Vec<SearchResult> {
    let terms = parse_query(query);
    let trimmed = query.trim();
    let keys: Vec<SearchKey<'_>> = entries.iter().map(SearchKey::new).collect();
    let mut scored: Vec<(u8, bool, i64, bool, &SearchKey<'_>)> = keys
        .iter()
        .filter_map(|entry| {
            let (tier, pinned, usage) = score(entry, &terms)?;
            Some((tier, pinned, usage, in_context(entry.entry, context), entry))
        })
        .collect();

    if terms.is_empty() {
        // Empty query: pinned first, then the project the terminal was just in, then most recently
        // used, then most used, then name. Timestamps are UTC RFC 3339, so they order correctly as
        // strings; None (never used) sorts after every Some.
        scored.sort_by(|a, b| {
            (!a.1)
                .cmp(&!b.1)
                .then_with(|| (!a.3).cmp(&!b.3))
                .then_with(|| b.4.entry.last_used_at.cmp(&a.4.entry.last_used_at))
                .then(b.2.cmp(&a.2))
                .then_with(|| a.4.name.cmp(&b.4.name))
                .then_with(|| a.4.entry.id.cmp(&b.4.entry.id))
        });
    } else {
        scored.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| (!a.3).cmp(&!b.3))
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| (!a.1).cmp(&!b.1))
                .then_with(|| a.4.name.cmp(&b.4.name))
                .then_with(|| a.4.entry.id.cmp(&b.4.entry.id))
        });
    }

    scored
        .into_iter()
        .take(limit.min(DEFAULT_LIMIT))
        .map(|(_tier, _pinned, usage, in_context, key)| SearchResult {
            completion: if terms.is_empty() {
                None
            } else {
                completion_for(trimmed, &key.entry.name)
            },
            id: key.entry.id.clone(),
            kind: key.entry.kind,
            name: key.entry.name.clone(),
            entry_type: key.entry.entry_type.clone(),
            tags: key.entry.tags.clone(),
            description: key.entry.description.clone(),
            pinned: key.entry.pinned,
            usage_count: usage,
            last_used_at: key.entry.last_used_at.clone(),
            in_context,
        })
        .collect()
}
