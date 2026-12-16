//! Private configured launch policy. No wire field can select this adapter yet.
//! Startup evidence below is a strict synthetic contract pending native qualification.
//! It must not be activated against an installed CLI without resolving that contract.

use super::*;
use crate::user_cli::screen::Screen;

const UNRESOLVED: &str = "Claude user configuration could not establish the administrator-managed model before launch. Use a worker that can resolve the applicable managed policy; no CLI was launched.";
const CONFLICT: &str = "Claude user configuration selects an administrator-managed model that conflicts with model. Omit model or request the same verified managed model; no CLI was launched.";

/// The discovery owner must resolve the effective native managed source first.
/// Paths are its fragments in native merge order, never competing policy tiers.
/// None means that MDM, registry or remote policy could not be resolved safely.
#[derive(Clone, Default)]
pub(crate) struct Sources(pub Option<Vec<PathBuf>>);

#[derive(Clone)]
pub(crate) struct Policy {
    pub model: Option<String>,
    effort: Option<String>,
    pub screen: Arc<Screen>,
    environment: Vec<(OsString, OsString)>,
}

impl Policy {
    /// Resolve only managed documents, retaining the same witnesses as ordinary screening.
    pub(crate) fn resolve(
        screen: &mut Screen,
        sources: &Sources,
        selection: &ModelSelection,
        environment: &crate::platform::Environment,
    ) -> std::result::Result<(Option<String>, Option<String>), Failure> {
        let unresolved = || Failure::new("unsupported_setting", UNRESOLVED);
        let paths = sources.0.as_ref().ok_or_else(unresolved)?;
        let mut policy = serde_json::Map::new();
        // Only fragments of the resolved source belong here. Ordinary values never do.
        for path in paths {
            if let Some(bytes) = screen.read(path)? {
                let object =
                    crate::user_cli::screen::claude::parse(&bytes).map_err(|_| unresolved())?;
                policy.extend(object);
            }
        }
        let env = policy.get("env").and_then(Value::as_object);
        if policy.get("env").is_some_and(|v| !v.is_object())
            || env.is_some_and(|env| env.contains_key("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST"))
            || policy.contains_key("modelOverrides")
            || policy.contains_key("modelSettings")
        {
            return Err(unresolved());
        }
        let text = |value: Option<&Value>| -> std::result::Result<Option<String>, Failure> {
            value
                .map(|v| {
                    v.as_str()
                        .filter(|s| super::super::is_token(s))
                        .map(str::to_owned)
                        .ok_or_else(unresolved)
                })
                .transpose()
        };
        let model = text(env.and_then(|e| e.get("ANTHROPIC_MODEL")))?
            .or(text(policy.get("model"))?)
            .or(text(env.and_then(|e| e.get("ANTHROPIC_DEFAULT_MODEL")))?);
        // Alias maps and model lists need native resolution; never guess their equivalence.
        if env.is_some_and(|e| {
            e.keys()
                .any(|k| k.starts_with("ANTHROPIC_DEFAULT_") && k != "ANTHROPIC_DEFAULT_MODEL")
        }) || policy.contains_key("availableModels")
            || policy.contains_key("fallbackModel")
        {
            return Err(unresolved());
        }
        if model.as_ref().is_some_and(|model| {
            selection
                .model
                .as_ref()
                .is_some_and(|caller| caller != model)
        }) {
            return Err(Failure::new("unsupported_setting", CONFLICT));
        }
        let effort = text(policy.get("effortLevel"))?;
        if effort
            .as_ref()
            .is_some_and(|e| selection.effort.as_ref().is_some_and(|caller| caller != e))
            || (selection.effort.is_some() && policy.contains_key("maxEffortLevel"))
        {
            return Err(unresolved());
        }
        screen.recheck(environment)?;
        Ok((model, effort))
    }

    pub(crate) fn new(
        model: Option<String>,
        effort: Option<String>,
        screen: Arc<Screen>,
        environment: &crate::platform::Environment,
    ) -> Self {
        Self {
            model,
            effort,
            screen,
            environment: environment.clone().into_iter().collect(),
        }
    }

    pub(crate) async fn check(&self) -> Result<()> {
        self.screen
            .check_async(self.environment.clone().into_iter().collect())
            .await?;
        Ok(())
    }

    pub(crate) fn selection(&self, caller: &ModelSelection) -> ModelSelection {
        ModelSelection {
            model: if self.model.is_some() {
                None
            } else {
                caller.model.clone()
            },
            effort: if self.effort.is_some() {
                None
            } else {
                caller.effort.clone()
            },
        }
    }

    /// Check same-child account and effective settings before writing any user input.
    pub(crate) fn initialize(&self, body: &Value, selection: &ModelSelection) -> Result<()> {
        check_mode("ask", &body["current_permission_mode"])?;
        let account = &body["account"];
        crate::auth::configured_claude_identity(account)?;
        self.model(&body["model"], selection)?;
        if let Some(effort) = self.effort.as_ref().or(selection.effort.as_ref())
            && body["effort"].as_str() != Some(effort)
        {
            return Err(selection_mismatch().into());
        }
        Ok(())
    }

    pub(crate) fn model(&self, value: &Value, selection: &ModelSelection) -> Result<()> {
        let actual = value
            .as_str()
            .filter(|v| super::super::is_token(v))
            .ok_or_else(selection_mismatch)?;
        if self
            .model
            .as_ref()
            .or(selection.model.as_ref())
            .is_some_and(|m| m != actual)
        {
            return Err(selection_mismatch().into());
        }
        Ok(())
    }
}
