//! The sign-in facts the core writes agree with the entry that carries them, so
//! no SDK has to check one against the other.

use super::*;
use crate::rules::status::facts::Facts;
use crate::system::process::stop_channel;

/// An entry as detection leaves it: a missing CLI names no file, an outdated one
/// names itself and its version.
fn detected(provider: Provider, code: Option<&'static str>) -> ProviderInfo {
    let below = match provider {
        Provider::Codex => "codex-cli 0.177.0",
        Provider::Claude => "2.1.350 (Claude Code)",
    };
    let found = code != Some("cli_missing");
    ProviderInfo {
        provider,
        executable: found.then(|| "/synthetic/cli".to_owned()),
        version: (code == Some("cli_too_old")).then(|| below.to_owned()),
        compatible: code.is_none(),
        features: Vec::new(),
        interactive: false,
        feature_checks: None,
        gui_sign_in_reason: Some(match provider {
            Provider::Codex => "unsupported_provider",
            Provider::Claude => "desktop_unavailable",
        }),
        auth_status: "unknown",
        auth_source: None,
        plan: None,
        limits: Vec::new(),
        usage_status: "not_requested",
        models: None,
        model_catalog_error: None,
        model_names: false,
        model_aliases: false,
        error: code.map(|code| Failure::new(code, "Synthetic.")),
    }
}

#[test]
fn every_entry_the_core_finishes_is_readable() {
    let codes = [
        None,
        Some("cli_missing"),
        Some("cli_too_old"),
        Some("unsupported_setting"),
        Some("provider_error"),
        Some("auth_flow_failed"),
        Some("auth_check_failed"),
    ];
    // What a cleanup that does not end in time reports.
    let cleanup = Failure::timeout();
    for provider in Provider::ALL {
        for code in codes {
            for failed in [None, Some(cleanup.clone())] {
                let (_handle, stop) = stop_channel();
                let installer = [json!({"reason": null}), json!({"reason": null})];
                let entries = finish_inventory(
                    vec![detected(provider, code)],
                    &stop,
                    failed.clone(),
                    Some(installer),
                );
                let entry = &entries[0];
                assert!(
                    Facts::read(entry, &json!([]), Some(&json!("auth"))).is_some(),
                    "{entry}"
                );
            }
        }
    }
}
