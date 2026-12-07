//! Hermetic V7a acceptance cases against the public alias and `/nick` core API.

use proptest::prelude::*;
use two_bot_core::voice_alias::{
    fold_name, parse_nick_command, resolve_game, validate_nick, AliasEntry, AliasError, AliasField,
    AliasTable, NickError, NickUpdate, MAX_ALIASES_PER_GUILD, MAX_NICK_CHARS,
};

fn table(pairs: &[(&str, &str)]) -> AliasTable {
    AliasTable::from_entries(pairs.iter().copied()).expect("valid fixture table")
}

fn entry(key: &str, target: &str) -> AliasEntry {
    AliasEntry {
        key: key.to_owned(),
        target: target.to_owned(),
    }
}

/// The invariant the chain rule exists for: every target resolves to itself.
fn assert_single_hop(table: &AliasTable) {
    for entry in table.entries() {
        assert_eq!(
            resolve_game(&entry.target, table),
            entry.target,
            "{table:?}"
        );
    }
}

#[test]
fn control_characters_and_line_breaks_are_refused_in_both_halves() {
    let mut aliases = AliasTable::new();
    for bad in [
        "Apex\nLegends",
        "Apex\r\nLegends",
        "Apex\u{0}",
        "Apex\u{7f}",
        "Apex\u{85}Legends",
        "Apex\u{2028}Legends",
        "Apex\u{2029}Legends",
        "Apex\u{202e}Legends",
        "Apex\u{2067}Legends",
        "Apex\tLegends",
    ] {
        assert_eq!(
            aliases.add(bad, "Game"),
            Err(AliasError::ControlCharacter(AliasField::Key)),
            "{bad:?}"
        );
        assert_eq!(
            aliases.add("Game", bad),
            Err(AliasError::ControlCharacter(AliasField::Target)),
            "{bad:?}"
        );
    }
    // Emoji joiners and variation selectors are ordinary text.
    aliases
        .add("Family", "👨\u{200d}👩\u{200d}👧 night")
        .unwrap();
    aliases.add("Heart", "❤\u{fe0f} club").unwrap();
}

#[test]
fn keys_are_unique_regardless_of_case() {
    let mut aliases = table(&[("Apex Legends", "Apex")]);
    for duplicate in ["apex legends", "APEX LEGENDS", "  aPeX lEgEnDs "] {
        assert_eq!(
            aliases.add(duplicate, "Other"),
            Err(AliasError::DuplicateKey {
                existing: "Apex Legends".to_owned()
            })
        );
    }
    // Canonically equivalent spellings collide too.
    let mut accented = table(&[("Pok\u{e9}mon", "Pokemon")]);
    assert_eq!(
        accented.add("POKE\u{301}MON", "Other"),
        Err(AliasError::DuplicateKey {
            existing: "Pok\u{e9}mon".to_owned()
        })
    );
    assert_eq!(
        AliasTable::from_entries([("Doom", "A"), ("DOOM", "B")]),
        Err(AliasError::DuplicateKey {
            existing: "Doom".to_owned()
        })
    );
}

#[test]
fn remove_matches_any_case_and_returns_the_entry() {
    let mut aliases = table(&[("PUBG", "Battlegrounds"), ("r5apex", "Apex")]);
    assert_eq!(aliases.remove("  R5APEX "), Ok(entry("r5apex", "Apex")));
    assert_eq!(aliases.entries(), &[entry("PUBG", "Battlegrounds")]);
    assert_eq!(
        aliases.remove("r5apex"),
        Err(AliasError::UnknownKey {
            key: "r5apex".to_owned()
        })
    );
}

#[test]
fn chain_rule_refuses_a_target_that_is_another_aliased_key() {
    let mut aliases = table(&[("PUBG", "Battlegrounds")]);
    assert_eq!(
        aliases.add("PlayerUnknown", "pubg"),
        Err(AliasError::TargetIsKey {
            key: "PUBG".to_owned()
        })
    );
    // Editing into a chain is refused the same way.
    aliases.add("Fortnite", "Battle Royale").unwrap();
    assert_eq!(
        aliases.edit("Fortnite", "PUBG"),
        Err(AliasError::TargetIsKey {
            key: "PUBG".to_owned()
        })
    );
    assert_eq!(aliases.entries()[1], entry("Fortnite", "Battle Royale"));
    assert_single_hop(&aliases);
}

#[test]
fn chain_rule_allows_case_corrections_and_shared_canonical_names() {
    // A key may alias to itself in another case.
    let mut aliases = table(&[("APEX LEGENDS", "Apex Legends")]);
    // Other spellings may point at the exact same canonical name...
    aliases.add("r5apex", "Apex Legends").unwrap();
    // ...and a new key may name an existing target with the same alias.
    let mut shared = table(&[("r5apex", "Apex Legends")]);
    shared.add("apex legends", "Apex Legends").unwrap();
    // A different spelling of the canonical name would add a second hop.
    assert_eq!(
        aliases.add("Apex Beta", "apex legends"),
        Err(AliasError::TargetIsKey {
            key: "APEX LEGENDS".to_owned()
        })
    );
    // Retargeting the case correction while others share its name is refused.
    assert_eq!(
        aliases.edit("APEX LEGENDS", "Apex"),
        Err(AliasError::KeyIsTarget {
            key: "r5apex".to_owned()
        })
    );
    // An exact no-op alias is harmless.
    aliases.add("Doom", "Doom").unwrap();
    for t in [&aliases, &shared] {
        assert_single_hop(t);
    }
    assert_eq!(resolve_game("R5APEX", &aliases), "Apex Legends");
    assert_eq!(resolve_game("apex legends", &aliases), "Apex Legends");
}

#[test]
fn resolve_game_matches_keys_exactly_ignoring_case() {
    let aliases = table(&[
        ("PLAYERUNKNOWN'S BATTLEGROUNDS", "PUBG"),
        ("Pok\u{e9}mon Violet", "Pokémon"),
        ("Apex Legends", "Apex"),
    ]);
    assert_eq!(
        resolve_game("playerunknown's battlegrounds", &aliases),
        "PUBG"
    );
    assert_eq!(resolve_game("Apex Legends", &aliases), "Apex");
    assert_eq!(resolve_game("APEX LEGENDS", &aliases), "Apex");
    // Surrounding whitespace is trimmed before matching.
    assert_eq!(resolve_game("  Apex Legends\t", &aliases), "Apex");
    // Canonically equivalent (NFC) spellings match.
    assert_eq!(resolve_game("POKE\u{301}MON VIOLET", &aliases), "Pokémon");
    // Not a substring, prefix or fuzzy match.
    for raw in ["Apex", "Apex Legends Beta", "Apex  Legends", "Legends"] {
        assert_eq!(resolve_game(raw, &aliases), raw);
    }
    // Compatibility forms are not folded (no NFKC): full-width stays distinct.
    let fullwidth = "Ａｐｅｘ Ｌｅｇｅｎｄｓ";
    assert_eq!(resolve_game(fullwidth, &aliases), fullwidth);
}

#[test]
fn table_refusals_leave_the_table_unchanged() {
    let original = table(&[("PUBG", "Battlegrounds"), ("APEX", "Apex")]);
    let mut aliases = original.clone();
    let _ = aliases.add("pubg", "x");
    let _ = aliases.add("Fortnite", "pubg");
    let _ = aliases.add("battlegrounds", "x");
    let _ = aliases.edit("missing", "x");
    let _ = aliases.edit("APEX", "PUBG");
    let _ = aliases.remove("missing");
    assert_eq!(aliases, original);
}

#[test]
fn validate_nick_trims_and_bounds_length() {
    assert_eq!(validate_nick("  Rick  ").unwrap().as_str(), "Rick");
    assert_eq!(validate_nick("x").unwrap().into_inner(), "x");
    let max = "ß".repeat(MAX_NICK_CHARS);
    assert_eq!(validate_nick(&format!(" {max} ")).unwrap().as_str(), max);
    assert_eq!(
        validate_nick(&"a".repeat(MAX_NICK_CHARS + 1)),
        Err(NickError::TooLong {
            chars: MAX_NICK_CHARS + 1,
            max: MAX_NICK_CHARS
        })
    );
    for blank in ["", "   ", "\u{3000}", "\t"] {
        assert_eq!(validate_nick(blank), Err(NickError::Empty), "{blank:?}");
    }
    // Interior text is not normalised.
    assert_eq!(validate_nick("A  B").unwrap().as_ref(), "A  B");
}

#[test]
fn validate_nick_refuses_control_characters_and_line_breaks() {
    for bad in [
        "a\nb",
        "a\rb",
        "a\tb",
        "a\u{0}b",
        "a\u{1b}[31mb",
        "a\u{7f}",
        "a\u{85}b",
        "a\u{9b}b",
        "a\u{2028}b",
        "a\u{2029}b",
        "a\u{202e}b",
        "a\u{2066}b",
    ] {
        assert_eq!(
            validate_nick(bad),
            Err(NickError::ControlCharacter),
            "{bad:?}"
        );
    }
    // Trailing newlines are just trimmed whitespace.
    assert_eq!(validate_nick("Rick\n").unwrap().as_str(), "Rick");
    assert!(validate_nick("👩\u{200d}🚀 pilot").is_ok());
}

#[test]
fn validate_nick_refuses_mass_mentions_and_mention_syntax() {
    for bad in [
        "@everyone",
        "@here",
        "hi @everyone",
        "@EVERYONE",
        "@Here!",
        "<@123>",
        "<@!123>",
        "<@&456>",
        "x<@1>y",
        "<@<@99>",
        // Mass mentions are refused anywhere in the name, even mid-word.
        "mail@here.example",
    ] {
        assert_eq!(validate_nick(bad), Err(NickError::Mention), "{bad:?}");
    }
    for ok in [
        "@rick",
        "every@one",
        "<@>",
        "<@abc>",
        "<@ 12>",
        "<@12",
        "<#123>",
        "here@",
    ] {
        assert!(validate_nick(ok).is_ok(), "{ok:?}");
    }
}

#[test]
fn nick_errors_never_echo_input() {
    let secret = "SECRETVALUE";
    for raw in [
        format!("{secret}{}", "a".repeat(MAX_NICK_CHARS)),
        format!("{secret}\n{secret}"),
        format!("{secret} @everyone"),
    ] {
        let message = validate_nick(&raw).unwrap_err().to_string();
        assert!(!message.contains(secret), "{message}");
    }
}

#[test]
fn nick_command_supports_reset() {
    for reset in ["reset", " RESET ", "Reset"] {
        assert_eq!(
            parse_nick_command(reset),
            Ok(NickUpdate::Reset),
            "{reset:?}"
        );
    }
    assert_eq!(
        parse_nick_command(" Captain "),
        Ok(NickUpdate::Set(validate_nick("Captain").unwrap()))
    );
    assert!(matches!(
        parse_nick_command("resetting"),
        Ok(NickUpdate::Set(_))
    ));
    assert_eq!(parse_nick_command(""), Err(NickError::Empty));
    assert_eq!(parse_nick_command("@here"), Err(NickError::Mention));
}

#[derive(Debug, Clone)]
enum Op {
    Add(usize, usize),
    Edit(usize, usize),
    Remove(usize),
}

/// A small pool with case, NFC, whitespace and full-width collisions so random
/// sequences exercise every chain and duplicate path.
const POOL: &[&str] = &[
    "Apex",
    "apex",
    "APEX",
    " Apex ",
    "Doom",
    "doom",
    "Zelda",
    "r5apex",
    "Ｄoom",
    "Pok\u{e9}mon",
    "POKE\u{301}MON",
    "Battlegrounds",
    "pubg",
];

fn op() -> impl Strategy<Value = Op> {
    let index = 0..POOL.len();
    prop_oneof![
        (index.clone(), index.clone()).prop_map(|(k, t)| Op::Add(k, t)),
        (index.clone(), index.clone()).prop_map(|(k, t)| Op::Edit(k, t)),
        index.prop_map(Op::Remove),
    ]
}

fn assert_table_invariants(aliases: &AliasTable) {
    assert!(aliases.len() <= MAX_ALIASES_PER_GUILD);
    let keys: Vec<String> = aliases
        .entries()
        .iter()
        .map(|e| fold_name(&e.key))
        .collect();
    let mut unique = keys.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(
        unique.len(),
        keys.len(),
        "duplicate folded keys: {aliases:?}"
    );
    assert_single_hop(aliases);
    // No chain of any length: resolving twice equals resolving once.
    for raw in POOL
        .iter()
        .copied()
        .chain(aliases.entries().iter().map(|e| e.key.as_str()))
    {
        let once = resolve_game(raw, aliases);
        assert_eq!(resolve_game(once, aliases), once, "{raw:?} in {aliases:?}");
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// No sequence of add, edit and remove creates an alias chain or cycle, and
    /// a refused operation leaves the table unchanged.
    #[test]
    fn property_no_operation_sequence_creates_a_cycle(ops in prop::collection::vec(op(), 0..40)) {
        let mut aliases = AliasTable::new();
        for op in ops {
            let before = aliases.clone();
            let refused = match op {
                Op::Add(k, t) => aliases.add(POOL[k], POOL[t]).is_err(),
                Op::Edit(k, t) => aliases.edit(POOL[k], POOL[t]).is_err(),
                Op::Remove(k) => aliases.remove(POOL[k]).is_err(),
            };
            if refused {
                prop_assert_eq!(&aliases, &before);
            }
            assert_table_invariants(&aliases);
        }
    }

    /// Resolving any canonical name in any reachable table returns it exactly.
    #[test]
    fn property_resolving_a_canonical_name_returns_it(
        pairs in prop::collection::vec(("[a-cA-C ]{1,4}", "[a-cA-C ]{1,4}"), 0..16),
    ) {
        let mut aliases = AliasTable::new();
        for (key, target) in &pairs {
            let _ = aliases.add(key, target);
        }
        for entry in aliases.entries() {
            prop_assert_eq!(resolve_game(&entry.target, &aliases), entry.target.as_str());
        }
        for (_, target) in &pairs {
            let resolved = resolve_game(target, &aliases);
            prop_assert_eq!(resolve_game(resolved, &aliases), resolved);
        }
    }

}
