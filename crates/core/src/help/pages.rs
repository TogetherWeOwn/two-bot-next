//! Pure packing for ordered discovery content, before Discord rendering.

use crate::message_safety::{
    has_message_text, neutralize_mentions, text_len, EMBED_DESCRIPTION_LIMIT,
    EMBED_FIELD_NAME_LIMIT, EMBED_FIELD_VALUE_LIMIT, EMBED_TOTAL_LIMIT,
};
use std::collections::VecDeque;

const SOURCE_BYTES: usize = 128 * 1024;
const SOURCE_UNITS: usize = 32_768;
const FIELDS_PER_PAGE: usize = 6;
pub const MAX_HELP_PAGES: usize = 128;

#[derive(Clone, Copy)]
pub enum Block<'a> {
    /// Adjacent description blocks are separated by a newline.
    Description(&'a str),
    /// A complete description fragment. Its leading separator is page-local.
    DescriptionFragment(&'a str),
    /// An already-grouped fragment: heading, then value.
    Field(&'a str, &'a str),
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Page {
    pub description: String,
    pub fields: Vec<(String, String)>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct PlanError;

/// Pack all blocks or fail. Both reservations use the total; `inside` also uses the description.
/// Splittable content, including field fallbacks, must be plain text (cuts can break Markdown).
pub fn plan(blocks: &[Block<'_>], outside: usize, inside: usize) -> Result<Vec<Page>, PlanError> {
    let charge = |budget: usize, cost| budget.checked_sub(cost).ok_or(PlanError);
    let total = charge(charge(EMBED_TOTAL_LIMIT, outside)?, inside)?;
    let desc_limit = charge(EMBED_DESCRIPTION_LIMIT, inside)?.min(total);
    if blocks.is_empty() && total < EMBED_TOTAL_LIMIT {
        return Ok(vec![Page::default()]);
    }
    let (mut atoms, mut bytes, mut units) = (Vec::new(), SOURCE_BYTES, SOURCE_UNITS);
    let mut join = None;
    for &block in blocks {
        let parts = match block {
            Block::Field("", "") => return Err(PlanError),
            Block::Field(name, value) => [name, value],
            Block::Description(text) | Block::DescriptionFragment(text) => ["", text],
        };
        bytes = charge(bytes, parts[0].len() + parts[1].len())?;
        let [name, value] = parts.map(neutralize_mentions);
        let [n, v] = [&name, &value].map(|s| text_len(s));
        let cost = n + v;
        units = charge(units, cost)?;
        let fits = cost <= total && n <= EMBED_FIELD_NAME_LIMIT && v <= EMBED_FIELD_VALUE_LIMIT;
        if matches!(block, Block::DescriptionFragment(_)) {
            let separator = join.replace('\n').is_some();
            units = charge(units, usize::from(separator))?;
            atoms.push(Atom::Fragment(value, v, separator));
        } else if fits && !name.trim().is_empty() && !value.trim().is_empty() {
            atoms.push(Atom::Field(name, value, cost));
            join = None;
        } else {
            let name = (n != 0).then_some(name);
            let value = (v != 0 || matches!(block, Block::Description(_))).then_some(value);
            for part in [name, value].into_iter().flatten() {
                let separator = join.replace('\n'); // Remember even non-emitting parts.
                units = charge(units, usize::from(separator.is_some()))?;
                atoms.extend(separator.into_iter().chain(part.chars()).map(Atom::Text));
            }
        }
    }
    pack(atoms, total, desc_limit)
}

enum Atom {
    Text(char),
    Fragment(String, usize, bool),
    Field(String, String, usize),
}

fn pack(atoms: Vec<Atom>, total: usize, desc_limit: usize) -> Result<Vec<Page>, PlanError> {
    // Boundaries in reverse order: suffix total, description units, fields, score, next cut.
    let (mut suffix, mut ends) = (vec![(0, 0, 0, 0, 0)], VecDeque::<usize>::new());
    let (mut used, mut desc, mut fields, mut scanned, mut right_text) = (0, 0, 0, 0, false);
    let glyph = |ch: char| has_message_text(ch.encode_utf8(&mut [0; 4]));
    for atom in atoms.iter().rev() {
        let (d, f, visible, prefix) = match atom {
            Atom::Text(ch) => (ch.len_utf16(), 0, glyph(*ch), 0),
            Atom::Fragment(text, width, separator) => {
                (*width, 0, has_message_text(text), usize::from(*separator))
            }
            Atom::Field(n, v, width) => (0, *width, has_message_text(n) || has_message_text(v), 0),
        };
        let d = d + prefix;
        if f != 0 && right_text {
            // Discord renders descriptions first; the page must end before this run.
            ends.clear();
            scanned = suffix.len() - 1;
        }
        right_text = f == 0;
        (used, desc, fields) = (used + d + f, desc + d, fields + usize::from(f != 0));
        // Admit ends after visible content, evict over-budget ends, and keep the furthest tie.
        if visible {
            for end in (scanned..suffix.len()).filter(|&i| suffix[i].3 != usize::MAX) {
                let score = suffix[end].3;
                while ends.back().is_some_and(|&old| suffix[old].3 > score) {
                    ends.pop_back();
                }
                ends.push_back(end);
            }
            scanned = suffix.len();
        }
        // Extending left still only increases the cost: the previous leading separator now counts.
        while ends.front().is_some_and(|&end| {
            let (u, d, f, ..) = suffix[end];
            used - u - prefix > total
                || desc - d - prefix > desc_limit
                || fields - f > FIELDS_PER_PAGE
        }) {
            ends.pop_front();
        }
        let cut = ends.front().copied().unwrap_or(usize::MAX);
        let score = suffix.get(cut).map_or(usize::MAX, |end| end.3 + 1);
        suffix.push((used, desc, fields, score, cut));
    }
    let (mut start, mut atoms) = (atoms.len(), atoms.into_iter());
    let count = suffix[start].3;
    if !(1..=MAX_HELP_PAGES).contains(&count) {
        return Err(PlanError);
    }
    let pages = (0..count).map(|_| {
        let (end, mut page) = (suffix[start].4, Page::default());
        for (index, atom) in atoms.by_ref().take(start - end).enumerate() {
            match atom {
                Atom::Text(ch) => page.description.push(ch),
                Atom::Fragment(text, _, separator) => {
                    if index != 0 && separator {
                        page.description.push('\n');
                    }
                    page.description.push_str(&text);
                }
                Atom::Field(name, value, _) => page.fields.push((name, value)),
            }
        }
        start = end;
        page
    });
    Ok(pages.collect())
}
