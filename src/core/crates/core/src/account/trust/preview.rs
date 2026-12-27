//! What a preview token is computed from.

use super::*;

impl Transaction<'_> {
    /// The token that binds a dry run to everything the change depends on.
    pub(super) fn preview_token(
        &self,
        paths: &Paths,
        scope: &Screen,
        expected: &FileSnapshot,
        before: &Snapshot,
        edit: &Edit,
        revoked_outside_scope: Option<&Value>,
    ) -> Result<String> {
        let mut digest = json!([
            1,
            self.provider.name(),
            before.inputs.installation,
            self.request.action,
            paths.workspace,
            paths.profile_input,
            paths.store,
            paths.selection_revision(),
            scope.namespace_revision(),
            expected.id,
            expected.links,
            sha256::hex(expected.bytes.clone()),
            before.revision,
            before.inputs.managed,
            before.outside_scope,
            before.state,
            edit.semantic,
            edit.state,
            edit.future_linked_checkouts
        ]);
        digest.as_array_mut().expect("preview digest array").extend(
            edit.alternate_semantic
                .iter()
                .chain(revoked_outside_scope)
                .cloned(),
        );
        #[cfg(unix)]
        digest
            .as_array_mut()
            .expect("preview digest array")
            .push(json!(expected.metadata));
        Ok(format!(
            "v1:{}",
            sha256::hex(serde_json::to_vec(&digest).map_err(|_| VERIFY)?)
        ))
    }
}

/// Whether `token` has the form `preview_token` issues.
pub(super) fn well_formed(token: &str) -> bool {
    token.strip_prefix("v1:").is_some_and(|hash| {
        hash.len() == 64
            && hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}
