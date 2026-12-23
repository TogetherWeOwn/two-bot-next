//! Pack rows of several history tables into one block of bytes, and get the same text back.
//!
//! Each cell is Postgres's own text form. Moments, IDs, hashes and signatures inside a cell become values, and the
//! text between them becomes the row's shape. Rows are coded in time order. Most values repeat one the block just
//! held, so each place in a shape learns where its value usually comes from (`Source`) and spends a tiny part of a
//! bit saying so. What is left goes through an adaptive binary range coder. A primer of made-up rows runs through
//! the model first, so a small block doesn't pay to learn the shapes again.

use std::collections::{BTreeMap, HashMap, VecDeque};

/// One row: which table it came from, and Postgres's text form of every column.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Row {
    pub table: usize,
    pub cells: Vec<Option<String>>,
}

/// What the packer must know about a table. Column order is the order of `Row::cells`.
#[derive(Clone, Debug)]
pub struct Layout {
    pub columns: Vec<String>,
    /// The column that says when the row happened.
    pub time: usize,
}

// ---------------------------------------------------------------- range coder

#[derive(Clone, Copy)]
struct Prob(u16, u16);
impl Prob {
    const EVEN: Self = Self(1 << 15, 1 << 15);
    /// Chance of a 0, out of 65,536. Two speeds: one learns fast, one settles.
    fn zero(self) -> u32 {
        ((u32::from(self.0) + u32::from(self.1)) >> 1).clamp(24, 65_536 - 24)
    }
    fn learn(&mut self, bit: bool) {
        if bit {
            self.0 -= self.0 >> 4;
            self.1 -= self.1 >> 7;
        } else {
            self.0 += (u16::MAX - self.0) >> 4;
            self.1 += (u16::MAX - self.1) >> 7;
        }
    }
}

/// Encoder and decoder run the same model code. A decoder ignores the value it is given and returns the real one.
trait Coder {
    fn bit(&mut self, prob: &mut Prob, bit: bool) -> bool;
    fn raw(&mut self, bits: u32, value: u64) -> u64;
    /// What the next bits are about. Only the meter listens.
    fn about(&mut self, _: usize, _: usize) {}
}

/// Learns and counts the bits each column would cost. The last column of a table is its row shapes.
#[derive(Default)]
struct Meter {
    at: (usize, usize),
    bits: BTreeMap<(usize, usize), f64>,
}
impl Coder for Meter {
    fn bit(&mut self, prob: &mut Prob, bit: bool) -> bool {
        let zero = f64::from(prob.zero()) / 65_536.0;
        *self.bits.entry(self.at).or_default() -= if bit { 1.0 - zero } else { zero }.log2();
        prob.learn(bit);
        bit
    }
    fn raw(&mut self, bits: u32, value: u64) -> u64 {
        *self.bits.entry(self.at).or_default() += f64::from(bits);
        value
    }
    fn about(&mut self, table: usize, column: usize) {
        self.at = (table, column);
    }
}

/// Learns without writing. Used to run the primer.
struct Rehearse;
impl Coder for Rehearse {
    fn bit(&mut self, prob: &mut Prob, bit: bool) -> bool {
        prob.learn(bit);
        bit
    }
    fn raw(&mut self, _: u32, value: u64) -> u64 {
        value
    }
}

struct Encoder {
    low: u64,
    range: u32,
    cache: u8,
    held: usize,
    out: Vec<u8>,
}
impl Encoder {
    fn new() -> Self {
        Self {
            low: 0,
            range: u32::MAX,
            cache: 0,
            held: 0,
            out: Vec::new(),
        }
    }
    fn shift(&mut self) {
        if self.low < 0xFF00_0000 || self.low > u64::from(u32::MAX) {
            let carry = (self.low >> 32) as u8;
            self.out.push(self.cache.wrapping_add(carry));
            for _ in 0..self.held {
                self.out.push(0xFFu8.wrapping_add(carry));
            }
            self.held = 0;
            self.cache = (self.low >> 24) as u8;
        } else {
            self.held += 1;
        }
        self.low = (self.low & 0x00FF_FFFF) << 8;
    }
    fn finish(mut self) -> Vec<u8> {
        for _ in 0..5 {
            self.shift();
        }
        self.out.remove(0);
        while self.out.last() == Some(&0) {
            self.out.pop();
        }
        self.out
    }
}
impl Coder for Encoder {
    fn bit(&mut self, prob: &mut Prob, bit: bool) -> bool {
        let bound = (self.range >> 16) * prob.zero();
        if bit {
            self.low += u64::from(bound);
            self.range -= bound;
        } else {
            self.range = bound;
        }
        prob.learn(bit);
        while self.range < 1 << 24 {
            self.range <<= 8;
            self.shift();
        }
        bit
    }
    fn raw(&mut self, bits: u32, value: u64) -> u64 {
        for i in (0..bits).rev() {
            self.range >>= 1;
            if value >> i & 1 == 1 {
                self.low += u64::from(self.range);
            }
            while self.range < 1 << 24 {
                self.range <<= 8;
                self.shift();
            }
        }
        value
    }
}

struct Decoder<'a> {
    code: u32,
    range: u32,
    rest: std::slice::Iter<'a, u8>,
}
impl<'a> Decoder<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        let mut decoder = Self {
            code: 0,
            range: u32::MAX,
            rest: bytes.iter(),
        };
        for _ in 0..4 {
            decoder.pull();
        }
        decoder
    }
    fn pull(&mut self) {
        self.code = self.code << 8 | u32::from(self.rest.next().copied().unwrap_or(0));
    }
}
impl Coder for Decoder<'_> {
    fn bit(&mut self, prob: &mut Prob, _: bool) -> bool {
        let bound = (self.range >> 16) * prob.zero();
        let bit = self.code >= bound;
        if bit {
            self.code -= bound;
            self.range -= bound;
        } else {
            self.range = bound;
        }
        prob.learn(bit);
        while self.range < 1 << 24 {
            self.range <<= 8;
            self.pull();
        }
        bit
    }
    fn raw(&mut self, bits: u32, _: u64) -> u64 {
        let mut value = 0;
        for _ in 0..bits {
            self.range >>= 1;
            let bit = self.code >= self.range;
            if bit {
                self.code -= self.range;
            }
            value = value << 1 | u64::from(bit);
            while self.range < 1 << 24 {
                self.range <<= 8;
                self.pull();
            }
        }
        value
    }
}

/// A symbol of a fixed number of bits, each bit predicted from the ones before it.
#[derive(Clone)]
struct Tree(Vec<Prob>, u32);
impl Tree {
    fn new(bits: u32) -> Self {
        Self(vec![Prob::EVEN; 1 << bits], bits)
    }
    fn code(&mut self, coder: &mut impl Coder, value: usize) -> usize {
        let mut node = 1;
        for i in (0..self.1).rev() {
            node = node << 1 | usize::from(coder.bit(&mut self.0[node], value >> i & 1 == 1));
        }
        node - (1 << self.1)
    }
}

/// A signed number: how many bits it needs, its sign, its first three bits, then the rest as they are.
#[derive(Clone)]
struct Number {
    length: Tree,
    sign: Prob,
    top: Vec<Tree>,
}
impl Number {
    fn new() -> Self {
        Self {
            length: Tree::new(7),
            sign: Prob::EVEN,
            top: (0..65).map(|_| Tree::new(3)).collect(),
        }
    }
    fn code(&mut self, coder: &mut impl Coder, value: i64) -> i64 {
        let size = value.unsigned_abs();
        let length = self.length.code(coder, 64 - size.leading_zeros() as usize);
        if length == 0 {
            return 0;
        }
        let negative = coder.bit(&mut self.sign, value < 0);
        let below = length as u32 - 1;
        let guided = below.min(3);
        let tail = below - guided;
        let mut found = 1u64;
        for i in (0..guided).rev() {
            let node = found as usize;
            let bit = size >> (tail + i) & 1 == 1;
            found = found << 1 | u64::from(coder.bit(&mut self.top[length].0[node], bit));
        }
        found = found << tail | coder.raw(tail, size & ((1 << tail) - 1));
        if negative {
            (found as i64).wrapping_neg()
        } else {
            found as i64
        }
    }
}

// ---------------------------------------------------------------- text to values

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    /// `2026-12-11 00:39:30.81+00`, in microseconds.
    Stamp = 1,
    /// `2026-12-11T00:39:30.810Z`, in microseconds.
    Iso = 2,
    Int = 3,
    /// 64 lowercase hex digits, kept in a side list.
    Hash = 4,
    /// 16 characters of a URL-safe base64 signature, kept in the same side list.
    Word = 5,
}
const NULL: char = '\u{6}';
const NEXT_CELL: char = '\u{7}';

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let of_era = year - era * 400;
    let of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468
}
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let of_era = shifted - era * 146_097;
    let year = (of_era - of_era / 1_460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year + year / 4 - year / 100);
    let part = (5 * of_year + 2) / 153;
    let month = if part < 10 { part + 3 } else { part - 9 };
    (
        year + era * 400 + i64::from(month <= 2),
        month,
        of_year - (153 * part + 2) / 5 + 1,
    )
}
fn show_moment(kind: Kind, micros: i64) -> String {
    let (days, rest) = (
        micros.div_euclid(86_400_000_000),
        micros.rem_euclid(86_400_000_000),
    );
    let (year, month, day) = civil_from_days(days);
    let (seconds, part) = (rest / 1_000_000, rest % 1_000_000);
    let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if kind == Kind::Iso {
        return format!(
            "{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}.{:03}Z",
            part / 1000
        );
    }
    let fraction = if part == 0 {
        String::new()
    } else {
        format!(".{part:06}").trim_end_matches('0').to_owned()
    };
    format!("{year:04}-{month:02}-{day:02} {h:02}:{m:02}:{s:02}{fraction}+00")
}
/// Read a moment at the start of `text`. It counts only when showing it again gives the same characters.
fn read_moment(text: &str) -> Option<(Kind, i64, usize)> {
    let bytes = text.as_bytes();
    if bytes.len() < 22
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let number = |from: usize, to: usize| text.get(from..to)?.parse::<i64>().ok();
    let kind = match bytes[10] {
        b'T' => Kind::Iso,
        b' ' => Kind::Stamp,
        _ => return None,
    };
    let digits = if bytes[19] == b'.' {
        bytes[20..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count()
    } else {
        0
    };
    let part = if digits == 0 {
        0
    } else {
        number(20, 20 + digits)? * 10i64.checked_pow(6u32.checked_sub(digits as u32)?)?
    };
    let days = days_from_civil(number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let seconds = number(11, 13)? * 3600 + number(14, 16)? * 60 + number(17, 19)?;
    let micros = (days * 86_400 + seconds) * 1_000_000 + part;
    let shown = show_moment(kind, micros);
    text.starts_with(&shown)
        .then_some((kind, micros, shown.len()))
}

/// Hashes and signatures of a block, in the order they first appear.
#[derive(Default)]
struct Blobs {
    list: Vec<[u8; 32]>,
    index: HashMap<[u8; 32], u64>,
}
impl Blobs {
    fn put(&mut self, blob: [u8; 32]) -> u64 {
        *self.index.entry(blob).or_insert_with(|| {
            self.list.push(blob);
            self.list.len() as u64 - 1
        })
    }
}
const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

struct Parsed {
    table: usize,
    shape: String,
    slots: Vec<(Kind, usize)>,
    values: Vec<u64>,
}

fn parse(row: &Row, blobs: &mut Blobs) -> Result<Parsed, &'static str> {
    let mut parsed = Parsed {
        table: row.table,
        shape: String::new(),
        slots: vec![],
        values: vec![],
    };
    for (column, cell) in row.cells.iter().enumerate() {
        if column > 0 {
            parsed.shape.push(NEXT_CELL);
        }
        let Some(cell) = cell else {
            parsed.shape.push(NULL);
            continue;
        };
        if cell.bytes().any(|byte| (1..=7).contains(&byte)) {
            return Err("a cell holds a control character the format uses");
        }
        let bytes = cell.as_bytes();
        let mut at = 0;
        while at < cell.len() {
            let fresh =
                at == 0 || !(bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'_');
            let word = |b: &&u8| b.is_ascii_alphanumeric() || **b == b'_' || **b == b'-';
            let found = if !cell.is_char_boundary(at) {
                None
            } else if let Some((kind, micros, length)) =
                fresh.then(|| read_moment(&cell[at..])).flatten()
            {
                Some((kind, micros as u64, length))
            } else if fresh
                && bytes.len() >= at + 64
                && bytes[at..at + 64]
                    .iter()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
                && bytes
                    .get(at + 64)
                    .is_none_or(|b| !b.is_ascii_alphanumeric())
            {
                let mut blob = [0; 32];
                for (i, byte) in blob.iter_mut().enumerate() {
                    *byte = u8::from_str_radix(&cell[at + 2 * i..at + 2 * i + 2], 16)
                        .map_err(|_| "hex")?;
                }
                Some((Kind::Hash, blobs.put(blob), 64))
            } else if fresh
                && bytes[at..].iter().take_while(word).count() == 16
                && bytes[at..at + 16].iter().any(u8::is_ascii_lowercase)
                && bytes[at..at + 16].iter().any(u8::is_ascii_uppercase)
            {
                let mut blob = [0; 32];
                blob[..16].copy_from_slice(&bytes[at..at + 16]);
                Some((Kind::Word, blobs.put(blob), 16))
            } else {
                let digits = bytes[at..]
                    .iter()
                    .take_while(|b| b.is_ascii_digit())
                    .count();
                let whole = digits > 0 && (digits == 1 || bytes[at] != b'0');
                let after_digit = at > 0 && bytes[at - 1].is_ascii_digit();
                let value = (whole && !after_digit)
                    .then(|| cell[at..at + digits].parse::<u64>().ok())
                    .flatten();
                value.map(|value| (Kind::Int, value, digits))
            };
            match found {
                Some((kind, value, length)) => {
                    parsed.shape.push(char::from(kind as u8));
                    parsed.slots.push((kind, column));
                    parsed.values.push(value);
                    at += length;
                }
                None => {
                    let end = (at + 1..=cell.len())
                        .find(|&i| cell.is_char_boundary(i))
                        .unwrap_or(cell.len());
                    if cell.is_char_boundary(at) {
                        parsed.shape.push_str(&cell[at..end]);
                    }
                    at = end;
                }
            }
        }
    }
    Ok(parsed)
}

fn show(shape: &Shape, values: &[u64], blobs: &[[u8; 32]]) -> Row {
    let mut values = values.iter();
    let mut cells = Vec::new();
    for part in shape.text.split(NEXT_CELL) {
        if part.starts_with(NULL) {
            cells.push(None);
            continue;
        }
        let mut cell = String::new();
        for letter in part.chars() {
            let kind = match letter as u32 {
                1 => Kind::Stamp,
                2 => Kind::Iso,
                3 => Kind::Int,
                4 => Kind::Hash,
                5 => Kind::Word,
                _ => {
                    cell.push(letter);
                    continue;
                }
            };
            let value = *values.next().expect("a value for every slot");
            match kind {
                Kind::Int => cell.push_str(&value.to_string()),
                Kind::Hash => blobs[value as usize]
                    .iter()
                    .for_each(|byte| cell.push_str(&format!("{byte:02x}"))),
                Kind::Word => {
                    cell.push_str(std::str::from_utf8(&blobs[value as usize][..16]).expect("ascii"))
                }
                _ => cell.push_str(&show_moment(kind, value as i64)),
            }
        }
        cells.push(Some(cell));
    }
    Row {
        table: shape.table,
        cells,
    }
}

// ---------------------------------------------------------------- the model

/// What a value means, which decides how to code one that repeats nothing recent.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Sort {
    Moment,
    /// IDs with few different values in a block. The block lists each once, in front.
    Person,
    Place,
    /// Any other number. A large one is an ID, and a later use points back to the first.
    Thing,
    /// IDs made at the moment of the event.
    Message,
    /// The dispatch number after a session hash.
    Sequence,
    /// Row IDs that count up.
    Counter,
    Small,
    Blob,
}

/// A column, and which value inside its text.
type Spot = (usize, usize, usize);

/// Where a value can come from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Source {
    /// Another value of this row.
    Here(usize),
    /// The millisecond inside an ID of this row.
    Made(usize),
    /// Whole seconds between two moments of this row.
    Between(usize, usize),
    /// The latest value at a spot, in any row.
    Latest(Spot),
    /// One more than the latest value at a spot.
    Next(Spot),
    /// The latest value at a spot in a row about the same member.
    Theirs(Spot),
}

#[derive(Clone)]
struct Slot {
    kind: Kind,
    sort: Sort,
    spot: Spot,
    sources: Vec<(Source, [Prob; 2], u32)>,
    missed: usize,
    number: Number,
    coarse: Prob,
}

#[derive(Clone)]
struct Shape {
    table: usize,
    text: String,
    slots: Vec<Slot>,
}

const DISCORD_EPOCH_US: i64 = 1_420_070_400_000_000;
fn made(id: u64) -> i64 {
    (id >> 22) as i64 * 1000 + DISCORD_EPOCH_US
}
const RECENT: usize = 64;
const SHAPES: u32 = 8;
const LISTED: usize = 3;
const THINGS: usize = 2;

#[derive(Clone)]
struct Model {
    layouts: Vec<Layout>,
    shapes: Vec<Shape>,
    known: HashMap<(usize, String), usize>,
    next_shape: HashMap<usize, Tree>,
    last_shape: usize,
    latest: HashMap<Spot, u64>,
    theirs: HashMap<(u64, Spot), u64>,
    kinds: HashMap<Spot, Kind>,
    clock: i64,
    sequence: u64,
    /// The people and places a block lists in front, then the other IDs its rows have shown so far. `used` counts
    /// how many of each the rows have needed.
    listed: [Vec<u64>; LISTED],
    used: [usize; LISTED],
    index: [HashMap<u64, usize>; LISTED],
    fresh: [Prob; LISTED],
    which: [Tree; LISTED],
    recent: VecDeque<u64>,
    is_recent: Prob,
    recent_at: Tree,
    blobs: Vec<[u8; 32]>,
    blobs_used: usize,
    new_blob: Prob,
    letters: Tree,
}

fn same_kind(a: Kind, b: Kind) -> bool {
    let moment = |kind| matches!(kind, Kind::Stamp | Kind::Iso);
    a == b || moment(a) && moment(b)
}

impl Model {
    fn new(layouts: Vec<Layout>) -> Self {
        Self {
            layouts,
            shapes: vec![],
            known: HashMap::new(),
            next_shape: HashMap::new(),
            last_shape: 0,
            latest: HashMap::new(),
            theirs: HashMap::new(),
            kinds: HashMap::new(),
            clock: 0,
            sequence: 0,
            listed: Default::default(),
            used: [0; LISTED],
            index: Default::default(),
            fresh: [Prob::EVEN; LISTED],
            which: std::array::from_fn(|_| Tree::new(16)),
            recent: VecDeque::new(),
            is_recent: Prob::EVEN,
            recent_at: Tree::new(6),
            blobs: vec![],
            blobs_used: 0,
            new_blob: Prob::EVEN,
            letters: Tree::new(8),
        }
    }

    /// Forget the values but keep what was learned about shapes and sources.
    fn start_block(&mut self) {
        (self.last_shape, self.clock, self.sequence, self.blobs_used) = (0, 0, 0, 0);
        self.latest.clear();
        self.theirs.clear();
        self.recent.clear();
        self.blobs.clear();
        self.used = [0; LISTED];
        self.listed = Default::default();
        self.index = Default::default();
    }

    fn sort(&self, table: usize, kind: Kind, column: usize, after_hash: bool) -> Sort {
        match (kind, self.layouts[table].columns[column].as_str()) {
            (Kind::Stamp | Kind::Iso, _) => Sort::Moment,
            (Kind::Hash | Kind::Word, _) => Sort::Blob,
            _ if after_hash => Sort::Sequence,
            (_, "id" | "row_identity") => Sort::Counter,
            (_, "user_id" | "member_id" | "actor_id" | "target_id" | "inviter_id") => Sort::Person,
            (
                _,
                "channel_id"
                | "source_channel_id"
                | "destination_channel_id"
                | "source"
                | "thread_id"
                | "parent_id",
            ) => Sort::Place,
            (_, "message_id" | "source_event_id" | "audit_log_entry_id") => Sort::Message,
            (_, "xp" | "delivery_attempts" | "delivery_generation" | "classifier_version") => {
                Sort::Small
            }
            _ => Sort::Thing,
        }
    }

    fn add_shape(&mut self, table: usize, text: String, kinds: &[(Kind, usize)]) -> usize {
        let mut in_cell = HashMap::new();
        let mut before = None;
        let slots = kinds.iter().map(|&(kind, column)| {
            let nth = in_cell.entry(column).and_modify(|n| *n += 1).or_insert(0);
            let sort = self.sort(table, kind, column, before == Some((Kind::Hash, column)));
            before = Some((kind, column));
            Slot {
                kind,
                sort,
                spot: (table, column, *nth),
                sources: vec![],
                missed: 0,
                number: Number::new(),
                coarse: Prob::EVEN,
            }
        });
        let slots = slots.collect();
        self.known.insert((table, text.clone()), self.shapes.len());
        self.shapes.push(Shape { table, text, slots });
        self.shapes.len() - 1
    }

    /// Which list an ID belongs to. Small numbers in ID columns are coded as numbers.
    fn list(sort: Sort, value: u64) -> Option<usize> {
        if value < 1 << 32 {
            return None;
        }
        match sort {
            Sort::Person => Some(0),
            Sort::Place => Some(1),
            Sort::Thing => Some(THINGS),
            _ => None,
        }
    }

    fn guess(&self, source: Source, values: &[u64], member: Option<u64>) -> Option<u64> {
        match source {
            Source::Here(i) => values.get(i).copied(),
            Source::Made(i) => values.get(i).map(|&id| made(id) as u64),
            Source::Between(a, b) => {
                Some((*values.get(a)? as i64 - *values.get(b)? as i64).div_euclid(1_000_000) as u64)
            }
            Source::Latest(spot) => self.latest.get(&spot).copied(),
            Source::Next(spot) => self.latest.get(&spot).map(|value| value.wrapping_add(1)),
            Source::Theirs(spot) => self.theirs.get(&(member?, spot)).copied(),
        }
    }

    /// Every place this value could have come from, the most telling first.
    fn explain(
        &self,
        shape: usize,
        at: usize,
        value: u64,
        values: &[u64],
        member: Option<u64>,
    ) -> Option<Source> {
        let slots = &self.shapes[shape].slots;
        let slot = &slots[at];
        let known = |source: Source| slot.sources.iter().any(|(old, ..)| *old == source);
        let fits =
            |source: Source| !known(source) && self.guess(source, values, member) == Some(value);
        if slot.sort == Sort::Small || slot.sort == Sort::Thing && value < 1 << 32 {
            let moments: Vec<_> = (0..at).filter(|&i| slots[i].sort == Sort::Moment).collect();
            return moments
                .iter()
                .flat_map(|&a| moments.iter().map(move |&b| Source::Between(a, b)))
                .find(|&source| value > 0 && fits(source));
        }
        if slot.sort == Sort::Counter {
            let counters = self
                .latest
                .keys()
                .filter(|spot| self.shapes_sort(**spot) == Sort::Counter);
            let mut counters: Vec<_> = counters.copied().collect();
            counters.sort_unstable();
            return std::iter::once(Source::Next(slot.spot))
                .chain(counters.into_iter().map(Source::Latest))
                .find(|&s| fits(s));
        }
        let here = (0..at)
            .filter(|&i| same_kind(slots[i].kind, slot.kind))
            .map(Source::Here);
        let made = (0..at)
            .filter(|&i| {
                slot.sort == Sort::Moment && slots[i].kind == Kind::Int && values[i] >= 1 << 40
            })
            .map(Source::Made);
        let alike = |spot: &&Spot| {
            self.kinds
                .get(*spot)
                .is_some_and(|&kind| same_kind(kind, slot.kind))
        };
        let mut spots: Vec<Spot> = self.latest.keys().filter(alike).copied().collect();
        spots.sort_unstable();
        here.chain(made)
            .chain(std::iter::once(Source::Latest(slot.spot)))
            .chain(spots.iter().map(|&spot| Source::Theirs(spot)))
            .chain(spots.iter().map(|&spot| Source::Latest(spot)))
            .find(|&source| fits(source))
    }
    fn shapes_sort(&self, spot: Spot) -> Sort {
        match self.layouts[spot.0].columns[spot.1].as_str() {
            "id" | "row_identity" => Sort::Counter,
            _ => Sort::Small,
        }
    }

    /// Code one row. `row` is `None` when decoding.
    fn row(
        &mut self,
        coder: &mut impl Coder,
        row: Option<&Parsed>,
    ) -> Result<(usize, Vec<u64>), &'static str> {
        let known = row.map(|row| {
            self.known
                .get(&(row.table, row.shape.clone()))
                .map_or(0, |at| at + 1)
        });
        let previous = self.last_shape;
        coder.about(row.map_or(0, |row| row.table), usize::MAX);
        let tree = self
            .next_shape
            .entry(previous)
            .or_insert_with(|| Tree::new(SHAPES));
        let code = tree.code(coder, known.unwrap_or(0));
        let shape = if code > 0 {
            code - 1
        } else {
            self.new_shape(coder, row)?
        };
        self.last_shape = shape + 1;
        if shape + 2 >= 1 << SHAPES {
            return Err("too many shapes in one block");
        }

        let mut values: Vec<u64> = Vec::new();
        let mut member = None;
        for at in 0..self.shapes[shape].slots.len() {
            let real = row.map(|row| row.values[at]);
            let value = self.value(coder, shape, at, real, &values, member)?;
            let slot = &self.shapes[shape].slots[at];
            if slot.sort == Sort::Person && member.is_none() {
                member = Some(value);
            }
            values.push(value);
        }
        for (slot, &value) in self.shapes[shape].slots.iter().zip(&values) {
            self.latest.insert(slot.spot, value);
            self.kinds.insert(slot.spot, slot.kind);
            if let Some(member) = member {
                self.theirs.insert((member, slot.spot), value);
            }
        }
        let time = self.layouts[self.shapes[shape].table].time;
        if let Some(at) = self.shapes[shape]
            .slots
            .iter()
            .position(|slot| slot.spot.1 == time)
        {
            self.clock = values[at] as i64;
        }
        Ok((shape, values))
    }

    fn new_shape(
        &mut self,
        coder: &mut impl Coder,
        row: Option<&Parsed>,
    ) -> Result<usize, &'static str> {
        let table = coder.raw(4, row.map_or(0, |row| row.table as u64)) as usize;
        let mut given = row.map(|row| row.shape.bytes().chain([0]).collect::<Vec<_>>().into_iter());
        let mut text = Vec::new();
        loop {
            let byte = given.as_mut().and_then(Iterator::next).unwrap_or(0);
            match self.letters.code(coder, usize::from(byte)) as u8 {
                0 => break,
                byte => text.push(byte),
            }
        }
        let text = String::from_utf8(text).map_err(|_| "damaged block")?;
        let mut kinds = Vec::new();
        for (column, cell) in text.split(NEXT_CELL).enumerate() {
            kinds.extend(cell.chars().filter_map(|letter| {
                [Kind::Stamp, Kind::Iso, Kind::Int, Kind::Hash, Kind::Word]
                    .into_iter()
                    .find(|&kind| kind as u32 == letter as u32)
                    .map(|kind| (kind, column))
            }));
        }
        if table >= self.layouts.len() {
            return Err("damaged block");
        }
        Ok(self.add_shape(table, text, &kinds))
    }

    fn value(
        &mut self,
        coder: &mut impl Coder,
        shape: usize,
        at: usize,
        real: Option<u64>,
        values: &[u64],
        member: Option<u64>,
    ) -> Result<u64, &'static str> {
        let guesses: Vec<_> = self.shapes[shape].slots[at]
            .sources
            .iter()
            .map(|(source, ..)| self.guess(*source, values, member))
            .collect();
        let slot = &mut self.shapes[shape].slots[at];
        coder.about(slot.spot.0, slot.spot.1);
        let context = slot.missed;
        for (i, guess) in guesses.iter().enumerate() {
            let Some(guess) = *guess else { continue };
            if guesses[..i].contains(&Some(guess)) {
                continue;
            }
            if coder.bit(&mut slot.sources[i].1[context], real != Some(guess)) {
                continue;
            }
            slot.sources[i].2 += 1;
            slot.missed = 0;
            if i > 0 && slot.sources[i].2 > slot.sources[i - 1].2 {
                slot.sources.swap(i, i - 1);
            }
            return Ok(guess);
        }
        slot.missed = 1;
        let value = self.plain(coder, shape, at, real.unwrap_or(0), values)?;
        if let Some(source) = self.explain(shape, at, value, values, member) {
            let sources = &mut self.shapes[shape].slots[at].sources;
            if sources.len() == 6 {
                sources.pop();
            }
            sources.push((source, [Prob::EVEN; 2], 1));
        }
        Ok(value)
    }

    /// A value that repeats nothing recent.
    fn plain(
        &mut self,
        coder: &mut impl Coder,
        shape: usize,
        at: usize,
        real: u64,
        values: &[u64],
    ) -> Result<u64, &'static str> {
        let first_moment = self.shapes[shape].slots[..at]
            .iter()
            .position(|slot| slot.sort == Sort::Moment);
        let slot = &mut self.shapes[shape].slots[at];
        Ok(match slot.sort {
            Sort::Moment => {
                let base = first_moment.map_or(self.clock, |i| values[i] as i64);
                let gap = (real as i64).wrapping_sub(base);
                let fine = coder.bit(&mut slot.coarse, gap % 1000 != 0);
                let unit = if fine { 1 } else { 1000 };
                base.wrapping_add(slot.number.code(coder, gap / unit).wrapping_mul(unit)) as u64
            }
            Sort::Message => {
                let back = self.recent.iter().position(|&id| id == real);
                if !self.recent.is_empty() && coder.bit(&mut self.is_recent, back.is_some()) {
                    let back = self.recent_at.code(coder, back.unwrap_or(0));
                    *self.recent.get(back).ok_or("damaged block")?
                } else {
                    let clock = (self.clock - DISCORD_EPOCH_US) / 1000;
                    let gap = slot.number.code(coder, (real >> 22) as i64 - clock);
                    let id = ((clock + gap) as u64) << 22 | coder.raw(22, real & 0x3F_FFFF);
                    self.recent.push_front(id);
                    self.recent.truncate(RECENT);
                    id
                }
            }
            Sort::Sequence => {
                let gap = slot
                    .number
                    .code(coder, real.wrapping_sub(self.sequence) as i64);
                self.sequence = self.sequence.wrapping_add(gap as u64);
                self.sequence
            }
            Sort::Counter => {
                let last = self.latest.get(&slot.spot).copied().unwrap_or(0);
                last.wrapping_add(slot.number.code(coder, real.wrapping_sub(last) as i64) as u64)
            }
            Sort::Blob => {
                let next = self.blobs_used as u64;
                if coder.bit(&mut self.new_blob, real == next) {
                    self.blobs_used += 1;
                    next
                } else {
                    coder.raw(20, real)
                }
            }
            sort => {
                let list = Self::list(sort, real);
                if !coder.bit(&mut slot.coarse, list.is_some()) {
                    return Ok(slot.number.code(coder, real as i64) as u64);
                }
                let list = match sort {
                    Sort::Person => 0,
                    Sort::Place => 1,
                    _ => THINGS,
                };
                let spot = self.index[list]
                    .get(&real)
                    .copied()
                    .unwrap_or(self.used[list]);
                let spot = if coder.bit(&mut self.fresh[list], spot == self.used[list]) {
                    if list == THINGS {
                        let value = coder.raw(64, real);
                        self.index[list].insert(value, self.used[list]);
                        self.listed[list].push(value);
                    }
                    self.used[list] += 1;
                    self.used[list] - 1
                } else {
                    self.which[list].code(coder, spot)
                };
                *self.listed[list].get(spot).ok_or("damaged block")?
            }
        })
    }
}

// ---------------------------------------------------------------- blocks

fn put_count(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}
fn take_count(bytes: &mut &[u8]) -> Result<u64, &'static str> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = bytes.split_first().ok_or("short block")?;
        *bytes = rest;
        value |= u64::from(byte & 0x7F) << shift;
        if byte < 0x80 {
            return Ok(value);
        }
    }
    Err("damaged block")
}
fn take<'a>(bytes: &mut &'a [u8], count: usize) -> Result<&'a [u8], &'static str> {
    let (head, rest) = bytes.split_at_checked(count).ok_or("short block")?;
    *bytes = rest;
    Ok(head)
}

/// The IDs a pass over the rows would list, in the order the coder first needs them.
fn list_ids(model: &mut Model, rows: &[Parsed]) -> Result<[Vec<u64>; LISTED], &'static str> {
    let mut listed: [Vec<u64>; LISTED] = Default::default();
    for row in rows {
        let mut before = None;
        for (&(kind, column), &value) in row.slots.iter().zip(&row.values) {
            let sort = model.sort(
                row.table,
                kind,
                column,
                before == Some((Kind::Hash, column)),
            );
            before = Some((kind, column));
            if let Some(list) = Model::list(sort, value).filter(|&list| list != THINGS) {
                if let std::collections::hash_map::Entry::Vacant(entry) =
                    model.index[list].entry(value)
                {
                    entry.insert(listed[list].len());
                    listed[list].push(value);
                }
            }
        }
    }
    if listed.iter().any(|ids| ids.len() > 1 << 16) {
        return Err("too many IDs in one block");
    }
    Ok(listed)
}

fn code_all(
    model: &mut Model,
    coder: &mut impl Coder,
    rows: &[Parsed],
) -> Result<(), &'static str> {
    for row in rows {
        model.row(coder, Some(row))?;
    }
    Ok(())
}

pub struct Codec(Model);

impl Codec {
    /// Learn from the primer once. Every block starts from what it taught.
    pub fn new(layouts: Vec<Layout>, primer: &[Row]) -> Result<Self, &'static str> {
        let mut model = Model::new(layouts);
        let mut blobs = Blobs::default();
        let rows = primer
            .iter()
            .map(|row| parse(row, &mut blobs))
            .collect::<Result<Vec<_>, _>>()?;
        model.listed = list_ids(&mut model, &rows)?;
        code_all(&mut model, &mut Rehearse, &rows)?;
        model.start_block();
        Ok(Self(model))
    }

    /// Rows must be in time order. The caller proves the block by unpacking it before it deletes anything.
    pub fn pack(&self, rows: &[Row]) -> Result<Vec<u8>, &'static str> {
        let mut model = self.0.clone();
        let mut blobs = Blobs::default();
        let parsed = rows
            .iter()
            .map(|row| parse(row, &mut blobs))
            .collect::<Result<Vec<_>, _>>()?;
        let listed = list_ids(&mut model, &parsed)?;
        let mut out = Vec::new();
        put_count(&mut out, rows.len() as u64);
        for ids in &listed[..THINGS] {
            put_count(&mut out, ids.len() as u64);
            ids.iter().for_each(|id| out.extend(id.to_be_bytes()));
        }
        put_count(&mut out, blobs.list.len() as u64);
        for blob in &blobs.list {
            // A signature is 16 characters of 6 bits. A hash uses all 32 bytes.
            let word = blob[16..] == [0; 16] && blob[..16].iter().all(|b| BASE64.contains(b));
            out.push(u8::from(word));
            if word {
                let packed = blob[..16].iter().fold(0u128, |bits, b| {
                    bits << 6 | BASE64.iter().position(|c| c == b).unwrap_or(0) as u128
                });
                out.extend(&packed.to_be_bytes()[4..]);
            } else {
                out.extend(blob);
            }
        }
        model.listed = listed;
        model.blobs = blobs.list;
        let mut coder = Encoder::new();
        code_all(&mut model, &mut coder, &parsed)?;
        out.extend(coder.finish());
        Ok(out)
    }

    /// Bits each (table, column) of these rows would cost, without the lists in front.
    pub fn meter(&self, rows: &[Row]) -> Result<BTreeMap<(usize, usize), f64>, &'static str> {
        let mut model = self.0.clone();
        let mut blobs = Blobs::default();
        let parsed = rows
            .iter()
            .map(|row| parse(row, &mut blobs))
            .collect::<Result<Vec<_>, _>>()?;
        model.listed = list_ids(&mut model, &parsed)?;
        let mut meter = Meter::default();
        code_all(&mut model, &mut meter, &parsed)?;
        Ok(meter.bits)
    }

    /// Everyone a block mentions, read from its front without unpacking the rows.
    pub fn people(mut bytes: &[u8]) -> Result<Vec<u64>, &'static str> {
        take_count(&mut bytes)?;
        let count = take_count(&mut bytes)? as usize;
        let ids = take(&mut bytes, count * 8)?;
        Ok(ids
            .chunks_exact(8)
            .map(|id| u64::from_be_bytes(id.try_into().expect("8 bytes")))
            .collect())
    }

    pub fn unpack(&self, mut bytes: &[u8]) -> Result<Vec<Row>, &'static str> {
        let mut model = self.0.clone();
        let count = take_count(&mut bytes)? as usize;
        for list in 0..THINGS {
            let ids = take_count(&mut bytes)? as usize;
            let ids = take(&mut bytes, ids * 8)?.chunks_exact(8);
            model.listed[list] = ids
                .map(|id| u64::from_be_bytes(id.try_into().expect("8 bytes")))
                .collect();
        }
        for _ in 0..take_count(&mut bytes)? {
            let mut blob = [0; 32];
            if take(&mut bytes, 1)? == [1] {
                let mut bits = [0; 16];
                bits[4..].copy_from_slice(take(&mut bytes, 12)?);
                let bits = u128::from_be_bytes(bits);
                for (i, letter) in blob[..16].iter_mut().enumerate() {
                    *letter = BASE64[(bits >> (90 - 6 * i)) as usize & 63];
                }
            } else {
                blob.copy_from_slice(take(&mut bytes, 32)?);
            }
            model.blobs.push(blob);
        }
        let mut coder = Decoder::new(bytes);
        let mut rows = Vec::with_capacity(count.min(1 << 20));
        for _ in 0..count {
            let (shape, values) = model.row(&mut coder, None)?;
            rows.push(show(&model.shapes[shape], &values, &model.blobs));
        }
        Ok(rows)
    }
}
