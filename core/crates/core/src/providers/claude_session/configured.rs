//! Private file-managed model guard. Public configured runs remain disabled.

use super::*;
use crate::user_cli::screen::Screen;

const UNRESOLVED: &str = "Claude user configuration could not establish the administrator-managed model before launch. Use a worker that can resolve the applicable managed policy; no CLI was launched.";
const CONFLICT: &str = "Claude user configuration selects an administrator-managed model that conflicts with model. Omit model or request the same verified managed model; no CLI was launched.";

/// The private fixture may substitute the system directory, never a wire field.
#[derive(Clone, Default)]
pub(crate) struct Sources(pub Option<PathBuf>);

impl Sources {
    /// Resolve file policy without trusting a caller-supplied Windows environment variable.
    fn root(&self) -> Option<PathBuf> {
        if let Some(root) = &self.0 {
            return Some(root.clone());
        }
        #[cfg(windows)]
        {
            crate::platform::known_folder(&windows_sys::Win32::UI::Shell::FOLDERID_ProgramFiles)
                .map(|p| p.join("ClaudeCode"))
        }
        #[cfg(target_os = "macos")]
        {
            Some("/Library/Application Support/ClaudeCode".into())
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            Some("/etc/claude-code".into())
        }
    }
}

#[derive(Clone)]
pub(crate) struct Policy {
    pub model: Option<String>,
    pub screen: Arc<Screen>,
    environment: Vec<(OsString, OsString)>,
}

impl Policy {
    /// Read only the model selection, with bounded duplicate-aware parsing and witnesses.
    pub(crate) fn resolve(
        screen: &mut Screen,
        sources: &Sources,
        selection: &ModelSelection,
        environment: &crate::platform::Environment,
    ) -> std::result::Result<Option<String>, Failure> {
        let unresolved = || Failure::new("unsupported_setting", UNRESOLVED);
        let source_failure = |failure: Failure| {
            if failure.code == "timeout" {
                failure
            } else {
                unresolved()
            }
        };
        let root = sources.root().ok_or_else(unresolved)?;
        let mut paths = vec![root.join("managed-settings.json")];
        paths.extend(
            screen
                .json_directory(&root.join("managed-settings.d"))
                .map_err(source_failure)?,
        );
        let mut model = None;
        for path in paths {
            if let Some(bytes) = screen.read(&path).map_err(source_failure)? {
                let object =
                    crate::user_cli::screen::claude::parse(&bytes).map_err(source_failure)?;
                if let Some(value) = object.get("model") {
                    model = Some(
                        value
                            .as_str()
                            .filter(|s| super::super::is_token(s))
                            .ok_or_else(unresolved)?
                            .to_owned(),
                    );
                }
            }
        }
        if model.as_ref().is_some_and(|model| {
            selection
                .model
                .as_ref()
                .is_some_and(|caller| caller != model)
        }) {
            return Err(Failure::new("unsupported_setting", CONFLICT));
        }
        screen.recheck(environment)?;
        Ok(model)
    }

    pub(crate) fn new(
        model: Option<String>,
        screen: Arc<Screen>,
        environment: &crate::platform::Environment,
    ) -> Self {
        Self {
            model,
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
            effort: caller.effort.clone(),
        }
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
