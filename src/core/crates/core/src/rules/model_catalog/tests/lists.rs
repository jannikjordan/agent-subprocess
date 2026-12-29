//! Lists of both CLIs' shapes, with invented versions, and their exact entries.
use super::super::*;

fn codex_row(id: &str, model: &str, default: bool, hidden: bool) -> Value {
    json!({"id":id,"model":model,"displayName":format!("cli {id}"),"hidden":hidden,"isDefault":default,
        "supportedReasoningEfforts":[{"reasoningEffort":"low"}]})
}

fn codex(rows: &[(&str, bool, bool)]) -> Vec<Model> {
    let data: Vec<Value> = rows
        .iter()
        .map(|&(id, default, hidden)| codex_row(id, id, default, hidden))
        .collect();
    let mut catalog = CodexCatalog::default();
    catalog
        .page(&json!({"data":data,"nextCursor":null}))
        .unwrap();
    catalog.inventory()
}

fn claude(rows: &[(&str, Option<&str>, &str)]) -> Vec<Model> {
    let models: Vec<Value> = rows
        .iter()
        .map(|&(value, resolved, name)| {
            let mut row =
                json!({"value":value,"displayName":name,"supportedEffortLevels":["low"]});
            if let Some(resolved) = resolved {
                row["resolvedModel"] = json!(resolved);
            }
            row
        })
        .collect();
    claude_models(&json!({ "models": models })).unwrap()
}

/// `(id, display name, family, is_latest, is_default)` of each entry.
type Line = (&'static str, &'static str, Option<&'static str>, bool, bool);

fn assert_names(provider: Provider, models: &[Model], expected: &[Line]) {
    let listed = listing(provider, models, true);
    let efforts = json!(["low"]);
    let expected: Vec<Value> = expected
        .iter()
        .map(|&(id, name, family, latest, default)| {
            json!({"id":id,"display_name":name,"effort_levels":efforts,"context_window":null,
                "family":family,"is_latest":latest,"is_default":default})
        })
        .collect();
    assert_eq!(listed, json!(expected));
    for entry in listed.as_array().unwrap() {
        for member in ["id", "display_name", "family"] {
            let text = entry[member].as_str().unwrap_or_default().to_lowercase();
            assert!(!text.contains("default"), "{entry}");
        }
    }
}

fn selectors(id: &str, model: &str, name: &str, aliases: &[&str]) -> Value {
    json!({"id":id,"model":model,"display_name":name,"effort_levels":["low"],
        "context_window":null,"aliases":aliases})
}

#[test]
fn both_shapes_of_a_codex_list() {
    let models = codex(&[
        ("gpt-9.10-sol", false, false),
        ("gpt-9.2-sol", true, false),
        ("gpt-9-luna", false, false),
        ("gpt-9-luna-mini", false, false),
    ]);
    assert_names(
        Provider::Codex,
        &models,
        &[
            ("gpt-9.10-sol", "GPT-9.10 Sol", Some("sol"), true, false),
            ("gpt-9.2-sol", "GPT-9.2 Sol", Some("sol"), false, true),
            ("gpt-9-luna", "GPT-9 Luna", Some("luna"), true, false),
            // Two words: an unknown shape keeps the CLI's name.
            ("gpt-9-luna-mini", "cli gpt-9-luna-mini", None, false, false),
        ],
    );
    let old = listing(Provider::Codex, &models, false);
    assert_eq!(
        old[0],
        selectors("gpt-9.10-sol", "gpt-9.10-sol", "cli gpt-9.10-sol", &["sol"])
    );
    assert_eq!(
        old[1],
        selectors("gpt-9.2-sol", "gpt-9.2-sol", "cli gpt-9.2-sol", &[])
    );
}

#[test]
fn codex_launches_with_the_launch_name() {
    let mut catalog = CodexCatalog::default();
    let row = codex_row("picker-9", "gpt-9-sol", false, false);
    catalog
        .page(&json!({"data":[row],"nextCursor":null}))
        .unwrap();
    let models = catalog.inventory();
    assert_names(
        Provider::Codex,
        &models,
        &[("gpt-9-sol", "GPT-9 Sol", Some("sol"), false, false)],
    );
    assert_eq!(listing(Provider::Codex, &models, false)[0]["id"], "picker-9");
}

#[test]
fn codex_hidden_default_repeated_id_and_unclear_order() {
    let models = codex(&[
        ("gpt-9-sol", false, false),
        ("gpt-10-sol", true, true),
        ("gpt-9-luna", false, false),
        ("gpt-9-luna", true, false),
    ]);
    // The hidden default is not listed and marks nothing; a tie names no latest.
    assert_names(
        Provider::Codex,
        &models,
        &[
            ("gpt-9-sol", "GPT-9 Sol", Some("sol"), true, false),
            ("gpt-9-luna", "GPT-9 Luna", Some("luna"), false, true),
        ],
    );
    let inverted = codex(&[("gpt-9-sol", false, false), ("gpt-10-sol", false, false)]);
    assert_names(
        Provider::Codex,
        &inverted,
        &[
            ("gpt-9-sol", "GPT-9 Sol", Some("sol"), false, false),
            ("gpt-10-sol", "GPT-10 Sol", Some("sol"), false, false),
        ],
    );
    assert_names(Provider::Codex, &codex(&[]), &[]);
}

#[test]
fn both_shapes_of_a_claude_list() {
    let models = claude(&[
        ("default", Some("claude-opus-9-6"), "Default (recommended)"),
        ("opus", Some("claude-opus-9-6"), "Opus"),
        ("opus[1m]", Some("claude-opus-9-6[1m]"), "Opus (1M context)"),
        ("sonnet", Some("claude-sonnet-9-12"), "Sonnet"),
    ]);
    assert_names(
        Provider::Claude,
        &models,
        &[
            (
                "claude-opus-9-6",
                "Claude Opus 9.6",
                Some("opus"),
                true,
                true,
            ),
            (
                "claude-opus-9-6[1m]",
                "Claude Opus 9.6 (1M)",
                Some("opus"),
                false,
                false,
            ),
            (
                "claude-sonnet-9-12",
                "Claude Sonnet 9.12",
                Some("sonnet"),
                true,
                false,
            ),
        ],
    );
    let old = listing(Provider::Claude, &models, false);
    assert_eq!(
        old[0],
        selectors(
            "claude-opus-9-6",
            "default",
            "Default (recommended)",
            &["default"]
        )
    );
    assert_eq!(
        old[1],
        selectors("claude-opus-9-6", "opus", "Opus", &["opus"])
    );
    assert_eq!(old.as_array().unwrap().len(), 4);
}

#[test]
fn claude_default_that_no_other_row_lists() {
    // Parts in any order, a date left out.
    let known = claude(&[(
        "default",
        Some("claude-3-7-sonnet-20990219"),
        "Default (recommended)",
    )]);
    assert_names(
        Provider::Claude,
        &known,
        &[(
            "claude-3-7-sonnet-20990219",
            "Claude Sonnet 3.7",
            Some("sonnet"),
            false,
            true,
        )],
    );
    let unknown = claude(&[
        (
            "default",
            Some("claude-next-preview-9"),
            "Default (recommended)",
        ),
        ("claude-next-preview", None, "Preview"),
    ]);
    assert_names(
        Provider::Claude,
        &unknown,
        &[
            (
                "claude-next-preview-9",
                "claude-next-preview-9",
                None,
                false,
                true,
            ),
            ("claude-next-preview", "Preview", None, false, false),
        ],
    );
}

#[test]
fn claude_rows_without_a_resolved_id() {
    let models = claude(&[
        ("default", None, "Default (recommended)"),
        ("opus", None, "Opus"),
        ("opus[1m]", None, "Opus (1M context)"),
        ("claude-opus-9", None, "Picked"),
        ("opus", None, "Opus"),
    ]);
    assert_names(
        Provider::Claude,
        &models,
        &[
            ("opus", "Opus", Some("opus"), true, false),
            ("opus[1m]", "Opus (1M context)", None, false, false),
            (
                "claude-opus-9",
                "Claude Opus 9",
                Some("opus"),
                false,
                false,
            ),
        ],
    );
    assert_names(Provider::Claude, &claude(&[]), &[]);
}

#[test]
fn a_variant_is_never_latest_even_under_the_short_name() {
    let models = claude(&[("sonnet", Some("claude-sonnet-9[1m]"), "Sonnet")]);
    assert_names(
        Provider::Claude,
        &models,
        &[(
            "claude-sonnet-9[1m]",
            "Claude Sonnet 9 (1M)",
            Some("sonnet"),
            false,
            false,
        )],
    );
}
