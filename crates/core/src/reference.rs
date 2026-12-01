//! Member-facing reference IDs (`ref`) for interactions and gateway events.
//!
//! A reference is the triggering Discord snowflake (interaction id, or the
//! message/event id for gateway flows without an interaction) written as a
//! fixed-width, 13-character Crockford base-32 string. The mapping is 1:1 and
//! reversible, so a member quoting "Ref: 1A2B3C4D5E6F7" lets an operator
//! recover the exact snowflake and query logs by either `ref` or
//! `interaction_id`. No randomness or secret is involved: a reference only
//! restates an id Discord already shows the member's client.
//!
//! A reference is a correlation key, not a credential or proof of identity:
//! anyone who knows an id can encode it, and a typo can name another real
//! event. Support workflows confirm the event's member and guild from trusted
//! context before disclosing data or acting on it.

use std::fmt;

/// Crockford base-32 alphabet (no I, L, O, U); same alphabet as request ids.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Characters in every reference: ceil(64 / 5).
pub const REFERENCE_LEN: usize = 13;

/// Longest input `parse` scans, in bytes: room for a `Ref:` prefix, grouping
/// separators and surrounding spaces, so hostile input is refused in O(1).
pub const PARSE_INPUT_MAX: usize = 64;

/// A snowflake rendered for humans. `Display` is the canonical form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Reference(u64);

impl Reference {
    #[must_use]
    pub const fn from_snowflake(id: u64) -> Self {
        Self(id)
    }

    /// The snowflake this reference names.
    #[must_use]
    pub const fn snowflake(self) -> u64 {
        self.0
    }

    /// Canonical 13-character uppercase form, without allocating.
    #[must_use]
    pub fn encode(self) -> [u8; REFERENCE_LEN] {
        let mut out = [b'0'; REFERENCE_LEN];
        let mut value = self.0;
        for slot in out.iter_mut().rev() {
            *slot = ALPHABET[(value & 31) as usize];
            value >>= 5;
        }
        out
    }

    /// Parse what a member typed: case-insensitive, Crockford's `I`/`L` → 1
    /// and `O` → 0 confusions accepted, hyphens and spaces ignored. A
    /// decimal snowflake (what Discord's "Copy ID" yields) is accepted too.
    /// Anything else, including an overflowing value or input longer than
    /// [`PARSE_INPUT_MAX`] bytes, is `None`.
    #[must_use]
    pub fn parse(input: &str) -> Option<Self> {
        if input.len() > PARSE_INPUT_MAX {
            return None;
        }
        let trimmed = input.trim();
        // A leading `Ref:` in any case (`get` keeps a multibyte start safe).
        let trimmed = match trimmed.get(..4) {
            Some(prefix) if prefix.eq_ignore_ascii_case("ref:") => trimmed[4..].trim(),
            _ => trimmed,
        };
        // A decimal snowflake: 15-20 digits, so it never collides with a
        // 13-symbol reference.
        if (15..=20).contains(&trimmed.len()) && trimmed.bytes().all(|b| b.is_ascii_digit()) {
            return trimmed.parse().ok().map(Self);
        }
        let mut digits = 0usize;
        let mut value: u64 = 0;
        for byte in trimmed.bytes() {
            let symbol = match byte.to_ascii_uppercase() {
                b'-' | b' ' => continue,
                b'I' | b'L' => 1,
                b'O' => 0,
                upper => ALPHABET.iter().position(|&c| c == upper)? as u64,
            };
            digits += 1;
            if digits > REFERENCE_LEN {
                return None;
            }
            // The leading symbol of a 13-digit reference holds 4 bits.
            value = value.checked_mul(32)?.checked_add(symbol)?;
        }
        (digits == REFERENCE_LEN).then_some(Self(value))
    }
}

impl fmt::Display for Reference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let encoded = self.encode();
        // ALPHABET is ASCII, so the buffer is always valid UTF-8.
        f.write_str(std::str::from_utf8(&encoded).map_err(|_| fmt::Error)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_fixed_width_uppercase() {
        assert_eq!(Reference::from_snowflake(0).to_string(), "0000000000000");
        assert_eq!(Reference::from_snowflake(31).to_string(), "000000000000Z");
        assert_eq!(Reference::from_snowflake(32).to_string(), "0000000000010");
        assert_eq!(
            Reference::from_snowflake(u64::MAX).to_string(),
            "FZZZZZZZZZZZZ"
        );
        // A real-shaped interaction snowflake.
        let id = 1_445_123_456_789_012_345;
        let text = Reference::from_snowflake(id).to_string();
        assert_eq!(text.len(), REFERENCE_LEN);
        assert!(text.bytes().all(|b| ALPHABET.contains(&b)));
    }

    #[test]
    fn round_trips_every_bit_pattern_exactly() {
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        for value in [0, 1, 31, 32, 1 << 63, u64::MAX, 1_445_123_456_789_012_345]
            .into_iter()
            .chain((0..2000).map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x
            }))
        {
            let reference = Reference::from_snowflake(value);
            assert_eq!(Reference::parse(&reference.to_string()), Some(reference));
            assert_eq!(reference.snowflake(), value);
        }
    }

    #[test]
    fn parse_tolerates_member_transcription() {
        let reference = Reference::from_snowflake(1_445_123_456_789_012_345);
        let text = reference.to_string();
        let lower = text.to_ascii_lowercase();
        assert_eq!(Reference::parse(&lower), Some(reference));
        let grouped = format!("{}-{}-{}", &text[..4], &text[4..8], &text[8..]);
        assert_eq!(Reference::parse(&grouped), Some(reference));
        for prefix in ["Ref: ", "ref:", "REF: ", "rEf:  "] {
            assert_eq!(
                Reference::parse(&format!("{prefix}{text}")),
                Some(reference)
            );
        }
        assert_eq!(
            Reference::parse("Réf: 0"),
            None,
            "multibyte input is rejected, not sliced"
        );
        assert_eq!(
            Reference::parse("Refé: 0"),
            None,
            "byte 4 inside a scalar never panics"
        );
        assert_eq!(
            Reference::parse("0000000000O1L"),
            Reference::parse("0000000000011")
        );
        assert_eq!(
            Reference::parse("1445123456789012345"),
            Some(reference),
            "decimal snowflakes are accepted"
        );
    }

    #[test]
    fn decimal_dispatch_and_overflow_boundaries_are_pinned() {
        // Thirteen digits are always a reference, never a decimal id.
        assert_eq!(
            Reference::parse("1000000000000"),
            Some(Reference::from_snowflake(1 << 60))
        );
        assert_eq!(
            Reference::parse("18446744073709551615"),
            Some(Reference::from_snowflake(u64::MAX))
        );
        assert_eq!(Reference::parse("18446744073709551616"), None);
        // Decimal length guard, independent of overflow (leading zeros).
        for (digits, accepted) in [(14, false), (15, true), (20, true), (21, false)] {
            let input = format!("{:0>digits$}", 7);
            assert_eq!(
                Reference::parse(&input).is_some(),
                accepted,
                "{digits} digits"
            );
        }
    }

    #[test]
    fn oversized_input_is_refused_without_scanning() {
        let reference = Reference::from_snowflake(42).to_string();
        let padded = format!("{reference}{}", " ".repeat(PARSE_INPUT_MAX));
        assert_eq!(Reference::parse(&padded), None);
        let hyphens = format!("{}{reference}", "-".repeat(PARSE_INPUT_MAX));
        assert_eq!(Reference::parse(&hyphens), None);
        // Exactly at the bound still parses; one byte more is refused.
        let at_bound = format!(
            "{reference}{}",
            " ".repeat(PARSE_INPUT_MAX - reference.len())
        );
        assert_eq!(at_bound.len(), PARSE_INPUT_MAX);
        assert_eq!(
            Reference::parse(&at_bound),
            Some(Reference::from_snowflake(42))
        );
        assert_eq!(Reference::parse(&format!("{at_bound} ")), None);
        let grouped = format!(
            "  Ref: {}-{}-{}  ",
            &reference[..4],
            &reference[4..8],
            &reference[8..]
        );
        assert!(grouped.len() <= PARSE_INPUT_MAX);
        assert_eq!(
            Reference::parse(&grouped),
            Some(Reference::from_snowflake(42))
        );
    }

    #[test]
    fn parse_rejects_malformed_input() {
        for bad in [
            "",
            "Ref:",
            "U000000000000",
            "ZZZZZZZZZZZZZ",
            "00000000000000",
            "12ab",
            "!!",
        ] {
            assert_eq!(Reference::parse(bad), None, "{bad:?}");
        }
    }
}
