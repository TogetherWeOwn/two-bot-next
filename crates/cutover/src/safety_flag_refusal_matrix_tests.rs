use super::Args;

const SAFETY_FLAGS: [&str; 3] = ["apply", "allow-lower", "allow-live-guild"];

fn parse(argv: &[&str]) -> Result<Args, String> {
    Args::try_parse(&argv.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>())
}

#[test]
fn bare_opt_ins_remain_flags_alongside_ordinary_arguments() {
    for argv in [
        vec![
            "inventory",
            "--apply",
            "--guild-id",
            "fixture-guild",
            "--allow-lower",
            "--input=fixture.json",
            "--allow-live-guild",
        ],
        vec![
            "inventory",
            "--allow-live-guild",
            "--input",
            "fixture.json",
            "--guild-id=fixture-guild",
            "--allow-lower",
            "--apply",
        ],
    ] {
        let args = parse(&argv).unwrap();
        assert_eq!(args.positionals, ["inventory"]);
        for flag in SAFETY_FLAGS {
            assert!(args.flags.contains(flag));
            assert!(!args.values.contains_key(flag));
            assert!(args.has(flag));
            assert_eq!(args.get(flag), Some(""));
        }
        assert_eq!(args.get("guild-id"), Some("fixture-guild"));
        assert_eq!(args.get("input"), Some("fixture.json"));
    }
    let defaults = parse(&[]).unwrap();
    for flag in SAFETY_FLAGS {
        assert!(!defaults.has(flag));
        assert_eq!(defaults.get(flag), None);
    }
}
