//! What a request with an API key may ask for. The start, the `check` frame and
//! `feature_status` ask here.

use crate::base::failure::Failure;
use crate::providers::Provider;

/// The `hello` feature and the name `feature_status` answers for.
pub(crate) const FEATURE: &str = "api_key_auth";

/// What a request asks for beside the key.
#[derive(Clone, Copy)]
pub(crate) struct Route<'a> {
    /// None where the request names no known provider, which refuses it.
    pub(crate) provider: Option<Provider>,
    pub(crate) chat: bool,
    pub(crate) permissions: &'a str,
    pub(crate) app_tools: bool,
    pub(crate) images: bool,
    pub(crate) usage_guard: bool,
    pub(crate) native_tools: bool,
}

/// The frame named a key that no provider issues, such as one with a line end.
pub(crate) fn unreadable() -> Failure {
    Failure::invalid_request("The API key must be one line of printable ASCII, at most 4096 bytes.")
}

/// Refuse what is not offered with a key, before anything is started.
pub(crate) fn check(route: Route<'_>) -> Result<(), Failure> {
    rule(route).map_or(Ok(()), |rule| {
        Err(Failure::unsupported(format!(
            "An API key (auth) is not available {rule}. Use a Claude prompt_only run or omit auth."
        )))
    })
}

fn rule(route: Route<'_>) -> Option<&'static str> {
    let rules = [
        (route.provider == Some(Provider::Codex), "with Codex"),
        (route.chat, "in an interactive chat"),
        (route.permissions == "user_cli", "with permissions=\"user_cli\""),
        (route.permissions == "workspace_read", "with permissions=\"workspace_read\""),
        (route.app_tools || route.permissions == "app_tools", "with app tools"),
        (route.images, "with images"),
        (route.usage_guard, "with the usage guard"),
        (route.native_tools, "with native tools"),
        (route.permissions != "prompt_only", "with this permission profile"),
    ];
    rules.into_iter().find_map(|(applies, rule)| applies.then_some(rule))
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPEN: Route<'static> = Route {
        provider: Some(Provider::Claude),
        chat: false,
        permissions: "prompt_only",
        app_tools: false,
        images: false,
        usage_guard: false,
        native_tools: false,
    };

    #[test]
    fn only_a_plain_claude_prompt_only_run_takes_a_key() {
        assert!(check(OPEN).is_ok());
        for (route, named) in [
            (Route { provider: Some(Provider::Codex), ..OPEN }, "Codex"),
            (Route { chat: true, ..OPEN }, "interactive chat"),
            (Route { permissions: "user_cli", ..OPEN }, "user_cli"),
            (Route { permissions: "workspace_read", ..OPEN }, "workspace_read"),
            (Route { permissions: "app_tools", ..OPEN }, "app tools"),
            (Route { app_tools: true, ..OPEN }, "app tools"),
            (Route { images: true, ..OPEN }, "images"),
            (Route { usage_guard: true, ..OPEN }, "usage guard"),
            (Route { native_tools: true, ..OPEN }, "native tools"),
            (Route { permissions: "other", ..OPEN }, "permission profile"),
        ] {
            let failure = check(route).unwrap_err();
            assert_eq!(failure.code, "unsupported_setting", "{named}");
            assert!(failure.message.contains(named), "{}", failure.message);
        }
    }
}
