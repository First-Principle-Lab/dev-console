//! The search behind every keystroke of the finder: entries prepared once, then only scanned.
//!
//! Preparing means lowercasing every searchable field into one buffer and putting the entries in the
//! order that breaks ties. A scan then never sorts the library: it fills one bucket per rank, in that
//! order, and stops looking for matches too weak to be shown.

use std::cmp::{Ordering, Reverse};
use std::ops::Range;
use std::path::PathBuf;

use memchr::memmem::Finder;

use super::{completion_for, fuzzy, parse_query, token_prefix, Field, Term, Tier, DEFAULT_LIMIT};
use crate::context::FinderContext;
use crate::models::{EntryMeta, Kind, SearchResult};

const TIERS: [Tier; 6] = [
    Tier::Exact,
    Tier::Prefix,
    Tier::TokenPrefix,
    Tier::Contains,
    Tier::Field,
    Tier::Fuzzy,
];
/// Every tier twice: entries of the current project come before the others.
const BUCKETS: usize = TIERS.len() * 2;

/// Entries ready to be searched. It holds what it was built from and nothing refreshes it, so
/// whoever keeps one has to know when the entries change: see `Repository::with_search_index`.
pub struct SearchIndex {
    /// Most used first, then pinned, then by name and id: what decides between equal matches.
    entries: Vec<EntryMeta>,
    /// One per entry, in the same order.
    rows: Vec<Row>,
    letters: Vec<Letters>,
    /// Every searchable field in lowercase. The rows hold ranges of it.
    text: String,
    context: Option<FinderContext>,
    /// Which entries belong to `context`.
    here: Vec<bool>,
    /// The order an empty query lists the entries in.
    recent: Vec<usize>,
}

struct Row {
    name: Range<usize>,
    entry_type: Range<usize>,
    /// Type, description and tags, one per line. A term never holds a line break, so it cannot
    /// match across two of them.
    rest: Range<usize>,
    tags: Vec<Range<usize>>,
    /// Where a command runs, with `~` expanded exactly as execution expands it.
    directory: Option<PathBuf>,
}

/// Which bytes a text contains, folded into 64 bits. A term with a letter that a text lacks cannot
/// match it, which rules most entries out without reading them.
struct Letters {
    name: u64,
    all: u64,
}

fn letters_of(text: &str) -> u64 {
    text.bytes().fold(0, |seen, byte| {
        let bit = match byte {
            b'a'..=b'z' => byte - b'a',
            b'0'..=b'9' => byte - b'0' + 26,
            _ => 36 + byte % 28,
        };
        seen | 1 << bit
    })
}

fn push_lower(text: &mut String, value: &str) -> Range<usize> {
    let start = text.len();
    if value.is_ascii() {
        text.push_str(value);
        text[start..].make_ascii_lowercase();
    } else {
        text.push_str(&value.to_lowercase());
    }
    start..text.len()
}

struct Needle<'a> {
    text: &'a str,
    field: Option<Field>,
    finder: Finder<'a>,
    letters: u64,
    /// A single letter is in too many names to say anything about them.
    fuzzy: bool,
}

impl<'a> Needle<'a> {
    fn new(term: &'a Term) -> Needle<'a> {
        Needle {
            text: &term.text,
            field: term.field,
            finder: Finder::new(&term.text),
            letters: letters_of(&term.text),
            fuzzy: term.text.chars().nth(1).is_some(),
        }
    }

    /// How well the term matches one field, or None when the field does not contain it.
    fn tier_in(&self, field: &str) -> Option<Tier> {
        let at = self.finder.find(field.as_bytes())?;
        Some(if at == 0 && field.len() == self.text.len() {
            Tier::Exact
        } else if at == 0 {
            Tier::Prefix
        } else if token_prefix(field, self.text) {
            Tier::TokenPrefix
        } else {
            Tier::Contains
        })
    }
}

struct Hit<'a> {
    tier: Tier,
    in_context: bool,
    name: &'a str,
    entry: &'a EntryMeta,
}

impl SearchIndex {
    pub fn new(entries: Vec<EntryMeta>) -> SearchIndex {
        let mut named: Vec<(String, EntryMeta)> = entries
            .into_iter()
            .map(|entry| (entry.name.to_lowercase(), entry))
            .collect();
        named.sort_by(|(a_name, a), (b_name, b)| by_use(a, a_name, b, b_name));

        let mut index = SearchIndex {
            entries: Vec::with_capacity(named.len()),
            rows: Vec::with_capacity(named.len()),
            letters: Vec::with_capacity(named.len()),
            text: String::new(),
            context: None,
            here: Vec::new(),
            recent: Vec::new(),
        };
        for (name, entry) in named {
            index.push(&name, entry);
        }
        index.arrange();
        index
    }

    fn push(&mut self, lower_name: &str, entry: EntryMeta) {
        let text = &mut self.text;
        let start = text.len();
        text.push_str(lower_name);
        let name = start..text.len();
        let entry_type = push_lower(text, &entry.entry_type);
        text.push('\n');
        push_lower(text, &entry.description);
        let mut tags = Vec::with_capacity(entry.tags.len());
        for tag in &entry.tags {
            text.push('\n');
            tags.push(push_lower(text, tag));
        }
        let rest = entry_type.start..text.len();
        let in_name = letters_of(&text[name.clone()]);
        self.letters.push(Letters {
            name: in_name,
            all: in_name | letters_of(&text[rest.clone()]),
        });
        let directory = if entry.kind != Kind::Command || entry.working_directory.trim().is_empty()
        {
            None
        } else {
            crate::execution::expand_working_directory(&entry.working_directory)
                .ok()
                .flatten()
        };
        self.rows.push(Row {
            name,
            entry_type,
            rest,
            tags,
            directory,
        });
        self.entries.push(entry);
    }

    /// Ranks by `context` from now on: the project of the terminal the finder was opened from.
    pub fn set_context(&mut self, context: Option<&FinderContext>) {
        if self.context.as_ref() != context {
            self.context = context.cloned();
            self.arrange();
        }
    }

    /// Works out what only changes with the context. An empty query lists the pinned entries first,
    /// then the current project, then the most recently used. Timestamps are UTC RFC 3339, so they
    /// order correctly as strings; None (never used) sorts after every Some.
    fn arrange(&mut self) {
        self.here = (0..self.rows.len()).map(|at| self.in_context(at)).collect();
        let mut recent: Vec<usize> = (0..self.rows.len()).collect();
        // Stable, so entries used at the same moment stay in the order of `entries`.
        recent.sort_by_key(|&at| {
            let entry = &self.entries[at];
            (
                !entry.pinned,
                !self.here[at],
                Reverse(entry.last_used_at.as_deref()),
            )
        });
        self.recent = recent;
    }

    /// True when an entry is a command of the current project. Two ways in, matching the two ways a
    /// command comes to be about a project:
    ///
    /// * its stored working directory is the project root or something below it;
    /// * it carries a `project:<name>` tag naming the same folder, compared case-insensitively -
    ///   which also covers a command saved with an absolute path through a symlink, or none at all.
    ///
    /// A project's *commands* move up. A secret tagged for a project is still just a secret.
    fn in_context(&self, at: usize) -> bool {
        let Some(context) = &self.context else {
            return false;
        };
        if self.entries[at].kind != Kind::Command {
            return false;
        }
        let row = &self.rows[at];
        let tag = format!("project:{}", context.name).to_lowercase();
        row.tags.iter().any(|held| self.text[held.clone()] == tag)
            || row
                .directory
                .as_ref()
                .is_some_and(|directory| directory.starts_with(&context.root))
    }

    /// Best tier a term matches entry `at` at, or None when it does not match, or only at a tier
    /// weaker than `weakest`.
    fn match_term(&self, at: usize, needle: &Needle<'_>, weakest: Tier) -> Option<Tier> {
        let letters = &self.letters[at];
        if needle.letters & !letters.all != 0 {
            return None;
        }
        let row = &self.rows[at];
        let tier = match needle.field {
            Some(Field::Type) => match needle.tier_in(&self.text[row.entry_type.clone()])? {
                Tier::Exact => Tier::Exact,
                Tier::Contains => Tier::Field,
                _ => Tier::Prefix,
            },
            Some(Field::Tag) => row
                .tags
                .iter()
                .filter_map(|tag| needle.tier_in(&self.text[tag.clone()]))
                .map(|tier| {
                    if tier > Tier::Prefix {
                        Tier::Field
                    } else {
                        tier
                    }
                })
                .min()?,
            None => {
                let maybe_named = needle.letters & !letters.name == 0;
                let name = &self.text[row.name.clone()];
                if let Some(tier) = maybe_named.then(|| needle.tier_in(name)).flatten() {
                    tier
                } else if weakest < Tier::Field {
                    return None;
                } else if needle
                    .finder
                    .find(&self.text.as_bytes()[row.rest.clone()])
                    .is_some()
                {
                    Tier::Field
                } else if weakest >= Tier::Fuzzy
                    && maybe_named
                    && needle.fuzzy
                    && fuzzy(name, needle.text)
                {
                    Tier::Fuzzy
                } else {
                    return None;
                }
            }
        };
        (tier <= weakest).then_some(tier)
    }

    fn hit(&self, at: usize, tier: Tier) -> Hit<'_> {
        Hit {
            tier,
            in_context: self.here[at],
            name: &self.text[self.rows[at].name.clone()],
            entry: &self.entries[at],
        }
    }

    /// The best `limit` matches in order. The worst tier any term matches at decides first.
    fn matches(&self, needles: &[Needle<'_>], limit: usize) -> Vec<Hit<'_>> {
        if needles.is_empty() {
            return self
                .recent
                .iter()
                .take(limit)
                .map(|&at| self.hit(at, Tier::Exact))
                .collect();
        }
        let mut buckets: [Vec<usize>; BUCKETS] = Default::default();
        // Only a bucket before this one can still change the answer.
        let mut full_at = BUCKETS;
        'entries: for at in 0..self.rows.len() {
            let elsewhere = usize::from(!self.here[at]);
            if full_at <= elsewhere {
                continue;
            }
            let weakest = TIERS[(full_at - 1 - elsewhere) / 2];
            let mut worst = Tier::Exact;
            for needle in needles {
                match self.match_term(at, needle, weakest) {
                    Some(tier) => worst = worst.max(tier),
                    None => continue 'entries,
                }
            }
            let bucket = &mut buckets[worst as usize * 2 + elsewhere];
            if bucket.len() < limit {
                bucket.push(at);
                let mut held = 0;
                full_at = buckets
                    .iter()
                    .position(|bucket| {
                        held += bucket.len();
                        held >= limit
                    })
                    .unwrap_or(BUCKETS);
            }
        }
        buckets
            .iter()
            .enumerate()
            .flat_map(|(rank, bucket)| bucket.iter().map(move |&at| (at, TIERS[rank / 2])))
            .take(limit)
            .map(|(at, tier)| self.hit(at, tier))
            .collect()
    }
}

/// Between equally good matches: most used, then pinned, then by name, and the id keeps the order
/// stable.
fn by_use(a: &EntryMeta, a_name: &str, b: &EntryMeta, b_name: &str) -> Ordering {
    b.usage_count
        .cmp(&a.usage_count)
        .then_with(|| b.pinned.cmp(&a.pinned))
        .then_with(|| a_name.cmp(b_name))
        .then_with(|| a.id.cmp(&b.id))
}

/// Searches several indexes as if they were one.
///
/// * empty query: pinned, then in context, then most recently used, then most used, then name;
/// * with a query: the worst tier any term matches at decides first, so an exact match in another
///   project still beats a fuzzy one in this one; within a tier, in-context entries come before
///   usage.
pub fn search(indexes: &[&SearchIndex], query: &str, limit: usize) -> Vec<SearchResult> {
    let limit = limit.min(DEFAULT_LIMIT);
    if limit == 0 {
        return Vec::new();
    }
    let terms = parse_query(query);
    let needles: Vec<Needle<'_>> = terms.iter().map(Needle::new).collect();
    let mut hits: Vec<Hit<'_>> = indexes
        .iter()
        .flat_map(|index| index.matches(&needles, limit))
        .collect();
    if indexes.len() > 1 {
        hits.sort_by(|a, b| {
            let first = if terms.is_empty() {
                (b.entry.pinned.cmp(&a.entry.pinned))
                    .then_with(|| b.in_context.cmp(&a.in_context))
                    .then_with(|| b.entry.last_used_at.cmp(&a.entry.last_used_at))
            } else {
                (a.tier.cmp(&b.tier)).then_with(|| b.in_context.cmp(&a.in_context))
            };
            first.then_with(|| by_use(a.entry, a.name, b.entry, b.name))
        });
    }
    let typed = query.trim();
    hits.into_iter()
        .take(limit)
        .map(|hit| SearchResult {
            completion: if terms.is_empty() {
                None
            } else {
                completion_for(typed, &hit.entry.name)
            },
            id: hit.entry.id.clone(),
            kind: hit.entry.kind,
            name: hit.entry.name.clone(),
            entry_type: hit.entry.entry_type.clone(),
            tags: hit.entry.tags.clone(),
            description: hit.entry.description.clone(),
            pinned: hit.entry.pinned,
            usage_count: hit.entry.usage_count,
            last_used_at: hit.entry.last_used_at.clone(),
            in_context: hit.in_context,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::reference;
    use super::*;

    /// A small deterministic generator, so a failure prints a seed that fails again.
    struct Dice(u64);

    impl Dice {
        fn roll(&mut self, sides: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (self.0 >> 33) as usize % sides
        }

        fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
            from[self.roll(from.len())]
        }

        fn words(&mut self, most: usize) -> String {
            let count = self.roll(most + 1);
            let separator = self.pick(&[" ", "-", "_", ":", "·", ""]);
            let words: Vec<&str> = (0..count).map(|_| self.pick(WORDS)).collect();
            words.join(separator)
        }
    }

    const WORDS: &[&str] = &[
        "docker",
        "Docker",
        "dock",
        "compose",
        "up",
        "git",
        "push",
        "PUSH",
        "a",
        "aa",
        "ab",
        "é",
        "Éclair",
        "naïve",
        "ΑΣ",
        "σας",
        "İstanbul",
        "ß",
        "日本",
        "日",
        "k8s",
        "v2.1",
        "x/y",
        "ﬁle",
        "\n",
        "line\nbreak",
        "tag:x",
        "🚀",
        "ő",
    ];
    const DIRECTORIES: &[&str] = &[
        "",
        " ",
        "~",
        "~/api",
        "/work/api",
        "/work/api/",
        "/work/api/src",
        "/work/apiary",
        "/work//api/./src",
        "/work",
    ];
    const TAGS: &[&str] = &[
        "work",
        "Work",
        "wor",
        "project:api",
        "PROJECT:API",
        "project:other",
        "é",
        "",
    ];

    fn entry(dice: &mut Dice, id: usize) -> EntryMeta {
        EntryMeta {
            id: format!("{id:03}"),
            kind: [Kind::Command, Kind::Command, Kind::Secret][dice.roll(3)],
            revision: 1,
            name: dice.words(3),
            entry_type: dice
                .pick(&["Shell", "shell script", "Docker", "API key", "É"])
                .into(),
            tags: (0..dice.roll(3)).map(|_| dice.pick(TAGS).into()).collect(),
            description: dice.words(4),
            pinned: dice.roll(4) == 0,
            updated_at: String::new(),
            usage_count: dice.roll(3) as i64,
            last_used_at: [
                None,
                Some("2026-11-01T09:00:00Z".to_string()),
                Some("2026-11-02T09:00:00Z".to_string()),
            ][dice.roll(3)]
            .clone(),
            working_directory: dice.pick(DIRECTORIES).into(),
            project: None,
        }
    }

    fn query(dice: &mut Dice) -> String {
        let terms: Vec<String> = (0..dice.roll(4))
            .map(|_| {
                let word = dice.words(2);
                let start = dice.roll(word.chars().count() + 1);
                let length = 1 + dice.roll(5);
                let part: String = word.chars().skip(start).take(length).collect();
                format!(
                    "{}{part}",
                    dice.pick(&["", "", "", "type:", "tag:", "TYPE:"])
                )
            })
            .collect();
        terms.join(dice.pick(&[" ", "  ", "\t"]))
    }

    #[test]
    fn agrees_with_scoring_and_sorting_every_entry() {
        let mut matched = 0;
        for seed in 0..4_000 {
            let mut dice = Dice(seed * 7_919 + 1);
            let count = [0, 1, 5, 30, 120][dice.roll(5)];
            let entries: Vec<EntryMeta> = (0..count).map(|id| entry(&mut dice, id)).collect();
            let context = (dice.roll(2) == 0).then(|| FinderContext {
                root: dice.pick(&["/work/api", "/", "/work"]).into(),
                name: dice.pick(&["api", "API", "é"]).into(),
            });
            // Commands and secrets are kept apart in the app, so the split has to be invisible.
            let (commands, secrets): (Vec<_>, Vec<_>) = entries
                .iter()
                .cloned()
                .partition(|entry| entry.kind == Kind::Command);
            let mut commands = SearchIndex::new(commands);
            commands.set_context(context.as_ref());
            let secrets = SearchIndex::new(secrets);
            for _ in 0..4 {
                let query = query(&mut dice);
                let limit = [0, 1, 3, 10, 50, 500][dice.roll(6)];
                let expected =
                    reference::rank_in_context(&entries, &query, limit, context.as_ref());
                matched += expected.len();
                assert_eq!(
                    super::super::rank_in_context(&entries, &query, limit, context.as_ref()),
                    expected,
                    "one index, seed {seed}, query {query:?}, limit {limit}"
                );
                assert_eq!(
                    search(&[&commands, &secrets], &query, limit),
                    expected,
                    "two indexes, seed {seed}, query {query:?}, limit {limit}"
                );
            }
        }
        assert!(
            matched > 50_000,
            "the queries must find something: {matched}"
        );
    }

    #[test]
    fn a_kept_index_follows_the_context() {
        let mut dice = Dice(11);
        let entries: Vec<EntryMeta> = (0..60).map(|id| entry(&mut dice, id)).collect();
        let context = |root: &str, name: &str| {
            Some(FinderContext {
                root: root.into(),
                name: name.into(),
            })
        };
        let mut index = SearchIndex::new(entries.clone());
        for context in [
            None,
            context("/work/api", "api"),
            context("/work", "work"),
            context("/work/api", "api"),
            None,
        ] {
            index.set_context(context.as_ref());
            for query in ["", "d", "docker"] {
                assert_eq!(
                    search(&[&index], query, 50),
                    reference::rank_in_context(&entries, query, 50, context.as_ref()),
                    "{context:?}, {query:?}"
                );
            }
        }
    }
}
