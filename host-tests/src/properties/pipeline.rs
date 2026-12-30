use crate::pipeline::{parse, MAX_STAGES};
use proptest::prelude::*;

#[test]
fn curl_and_quoted_words() {
    let parsed = parse("curl -fsSL https://opencode.ai/v2/install | bash").unwrap();
    assert_eq!(
        parsed[0][0],
        ["curl", "-fsSL", "https://opencode.ai/v2/install"]
    );
    assert_eq!(parsed[0][1], ["bash"]);
    let parsed = parse(r#"printf '%s\n' a"b c" '' 'd|e && f' g\|h|cat && echo "x|y""#).unwrap();
    assert_eq!(
        parsed[0][0],
        ["printf", "%s\\n", "ab c", "", "d|e && f", "g|h"]
    );
    assert_eq!(parsed[0][1], ["cat"]);
    assert_eq!(parsed[1][0], ["echo", "x|y"]);
}

#[test]
fn desktop_autorun_keeps_literal_target_arguments() {
    let recipe = include_str!("../../../rust-apps/pagh-desktop/desktop-autorun");
    for line in recipe.lines().filter(|s| s.starts_with("lxrun ")) {
        let commands = parse(line).unwrap();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].len(), 1);
        assert_eq!(commands[0][0], line.split_whitespace().collect::<Vec<_>>());
    }
}

#[test]
fn invalid_stages_are_rejected_before_any_command_runs() {
    for bad in [
        "|",
        "| cat",
        "echo x |",
        "a || b",
        "a | | b",
        "a|b && |c",
        "a | 'b",
        "a|b\\",
    ] {
        assert!(parse(bad).is_err(), "{bad:?}");
    }
    assert!(parse(&vec!["a"; MAX_STAGES].join("|")).is_ok());
    assert!(parse(&vec!["a"; MAX_STAGES + 1].join("|")).is_err());
}

proptest! {
    #[test]
    fn quoted_arguments_survive_pipeline_boundaries(words in prop::collection::vec("[^'\\n]{0,36}", 2..=MAX_STAGES)) {
        let cmd = words.iter().map(|s| format!("echo '{s}'")).collect::<Vec<_>>().join("|");
        let parsed = parse(&cmd).unwrap();
        prop_assert_eq!(parsed.len(), 1);
        prop_assert_eq!(parsed[0].len(), words.len());
        for (args, word) in parsed[0].iter().zip(words) {
            prop_assert_eq!(args, &["echo", word.as_str()]);
        }
    }
}
