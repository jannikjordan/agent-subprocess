//! One trust operation on an opened store: preview or commit, and read back.

use super::*;

pub(super) struct Transaction<'a> {
    pub(super) request: &'a Request,
    pub(super) provider: Provider,
    pub(super) deadline: Instant,
    pub(super) stop: &'a Stop,
}

/// The opened store of one operation and what is known about it.
struct Opened<'a> {
    paths: &'a mut Paths,
    scope: &'a Screen,
    expected: &'a mut FileSnapshot,
    progress: &'a mut Progress,
    lock: &'a mut Option<LockedFile>,
}

/// The edit an action would make to the state read before it.
struct Plan<'b> {
    edit: Edit,
    preview_note: Option<&'static str>,
    /// What lies outside the workspace's scope must still be this afterwards.
    outside_scope: &'b Value,
    token: String,
}

impl Transaction<'_> {
    pub(super) async fn run(
        &self,
        adapter: &mut impl Adapter,
        mut paths: Paths,
        progress: &mut Progress,
    ) -> Result<Value> {
        adapter.protect(&paths.workspace, &paths.store)?;
        if adapter.writer_detected() {
            return Err(BUSY);
        }
        stopped(self.stop, self.deadline)?;
        let mut lock = None;
        stopped(self.stop, self.deadline)?;
        let scope = paths.scope(self.provider, self.request.action, self.deadline)?;
        // A read can start a helper even if it fails or the token later proves stale.
        let mut expected = paths.read_store()?;
        paths.recheck(&scope, &expected, self.deadline)?;
        let mut opened = Opened {
            paths: &mut paths,
            scope: &scope,
            expected: &mut expected,
            progress: &mut *progress,
            lock: &mut lock,
        };
        let result = self.apply(adapter, &mut opened).await;
        let cleanup_end = Instant::now() + Duration::from_secs(5);
        progress.helper_stopped = adapter.cleanup(cleanup_end).await;
        let dispatch_blocked_by_lock = progress.mutation == "not_started"
            && matches!(&result, Err(error) if error.1 == LOCKED.1);
        if progress.helper_stopped {
            let scope_drift = scope.recheck_namespace(cleanup_end).is_err();
            if paths.recheck_store(&expected, cleanup_end).is_err()
                || (progress.mutation == "verified_changed"
                    && adapter.verify_replacement(&paths, &expected).is_err())
            {
                if dispatch_blocked_by_lock {
                    return result;
                }
                progress.mutation = "unknown";
                return Err(VERIFY);
            }
            if scope_drift {
                // A changed workspace does not undo proof that the original store stayed intact.
                if progress.mutation == "not_started" && result.is_err() {
                    return Err(DRIFT);
                }
                progress.mutation = "unknown";
                return Err(VERIFY);
            }
        } else if progress.mutation != "verified_changed" && !dispatch_blocked_by_lock {
            progress.mutation = "unknown";
        }
        if matches!(&result, Err(error) if error.1 == VERIFY.1) {
            return result;
        }
        stopped(self.stop, self.deadline)?;
        if !progress.helper_stopped {
            return result.and(Err(TEARDOWN));
        }
        result
    }

    async fn apply(&self, adapter: &mut impl Adapter, opened: &mut Opened<'_>) -> Result<Value> {
        let before = adapter
            .read(opened.paths, &opened.expected.bytes, self.deadline)
            .await?;
        if before.inputs.managed.is_null() {
            return Err(MANAGED);
        }
        if let Some(path) = &before.state.inherited_from {
            paths::canonical_directory(path)?;
        }
        let mut report = json!({
            "workspace": opened.paths.workspace, "profile": opened.paths.profile,
            "prior": before.state, "current": before.state,
            "disposition": "inspected",
        });
        if self.request.action != Action::Inspect {
            let plan = self.plan(adapter, opened, &before)?;
            if self.request.dry_run {
                describe_preview(&mut report, &before, &plan, opened.expected.links);
                opened.progress.mutation = "verified_unchanged";
                return Ok(report);
            }
            if self.request.preview_token.as_deref() != Some(&plan.token) {
                return Err(TOKEN);
            }
            if before.semantic == plan.edit.semantic && before.state == plan.edit.state {
                report["disposition"] = json!("no_change");
            } else {
                self.commit(adapter, opened, &before, &plan, &mut report)
                    .await?;
                return Ok(report);
            }
        } else {
            opened
                .paths
                .recheck(opened.scope, opened.expected, self.deadline)?;
            revalidate_inputs(adapter, opened.paths, &before.inputs)?;
        }
        stopped(self.stop, self.deadline)?;
        opened.progress.mutation = "verified_unchanged";
        Ok(report)
    }

    /// Work out the edit and the token that binds it, then recheck what was read.
    fn plan<'b>(
        &self,
        adapter: &impl Adapter,
        opened: &Opened<'_>,
        before: &'b Snapshot,
    ) -> Result<Plan<'b>> {
        let Opened {
            paths,
            scope,
            expected,
            ..
        } = opened;
        let action = self.request.action;
        let edit = adapter.edit(paths, before, &expected.bytes, action)?;
        let preview_note = if self.request.dry_run && before.semantic != edit.semantic {
            adapter.qualify_preview(paths)?
        } else {
            None
        };
        if let Some(path) = &edit.state.inherited_from {
            paths::canonical_directory(path)?;
        }
        let revoked_outside_scope = before
            .outside_scope_after_revoke
            .as_ref()
            .filter(|expected| action == Action::Revoke && **expected != before.outside_scope);
        let outside_scope = revoked_outside_scope.unwrap_or(&before.outside_scope);
        let token = self.preview_token(
            paths,
            scope,
            expected,
            before,
            &edit,
            revoked_outside_scope,
        )?;
        paths.recheck(scope, expected, self.deadline)?;
        revalidate_inputs(adapter, paths, &before.inputs)?;
        stopped(self.stop, self.deadline)?;
        Ok(Plan {
            edit,
            preview_note,
            outside_scope,
            token,
        })
    }

    /// Dispatch the edit, then prove by a fresh read what it did to the store.
    async fn commit<A: Adapter>(
        &self,
        adapter: &mut A,
        opened: &mut Opened<'_>,
        before: &Snapshot,
        plan: &Plan<'_>,
        report: &mut Value,
    ) -> Result<()> {
        let (committed, end) = self.dispatch(adapter, opened, before, &plan.edit).await?;
        if opened.progress.mutation == "not_started" {
            return committed.and(Err(VERIFY));
        }
        if matches!(&committed, Err(error) if error.1 == TEARDOWN.1) {
            return Err(VERIFY);
        }
        let after_file = opened.paths.read_store().map_err(|_| VERIFY)?;
        let after = adapter
            .read(opened.paths, &after_file.bytes, end)
            .await
            .map_err(|_| VERIFY)?;
        opened
            .paths
            .recheck(opened.scope, &after_file, end)
            .map_err(|_| VERIFY)?;
        if after_file.id.is_some()
            && (after.semantic == plan.edit.semantic
                || plan.edit.alternate_semantic.as_ref() == Some(&after.semantic))
            && after.state == plan.edit.state
            && after.inputs == before.inputs
            && &after.outside_scope == plan.outside_scope
            && adapter.preserves_bytes(&opened.expected.bytes, &after_file.bytes)
        {
            adapter.verify_replacement(opened.paths, &after_file)?;
            opened.progress.mutation = "verified_changed";
            report["disposition"] = json!("changed");
            report["current"] = json!(after.state);
            if opened.expected.links > 1 && after_file.id != opened.expected.id {
                report["splits_hard_links"] = json!(true);
            }
            *opened.expected = after_file;
        } else {
            if before.semantic == after.semantic
                && before.state == after.state
                && before.inputs == after.inputs
                && before.outside_scope == after.outside_scope
                && *opened.expected == after_file
            {
                opened.progress.mutation = "verified_unchanged";
                *opened.expected = after_file;
                return committed.and(Err(VERIFY));
            }
            return Err(VERIFY);
        }
        committed?;
        stopped(self.stop, self.deadline)
    }

    /// Lock the store and send the edit once. Returns the answer of the write
    /// and the end of the time for reading the result back.
    async fn dispatch<A: Adapter>(
        &self,
        adapter: &mut A,
        opened: &mut Opened<'_>,
        before: &Snapshot,
        edit: &Edit,
    ) -> Result<(Result<()>, Instant)> {
        opened.paths.prepare_directories()?;
        *opened.lock = Some(opened.paths.lock()?);
        opened
            .paths
            .recheck(opened.scope, opened.expected, self.deadline)?;
        // Commit has been authorized. Readback and cleanup run even on a failed
        // write response or when the caller cancels during dispatch.
        let end = Instant::now() + Duration::from_secs(5);
        let committed = adapter
            .commit(opened.paths, before, edit, end, &mut |adapter, final_check| {
                opened
                    .paths
                    .recheck(opened.scope, opened.expected, self.deadline)?;
                revalidate_inputs(adapter, opened.paths, &before.inputs)?;
                final_check()?;
                stopped(self.stop, self.deadline)?;
                if opened.progress.mutation != "not_started" {
                    return Err(VERIFY);
                }
                opened.progress.mutation = "unknown";
                Ok(())
            })
            .await;
        Ok((committed, end))
    }
}

fn describe_preview(report: &mut Value, before: &Snapshot, plan: &Plan<'_>, links: u64) {
    let edit = &plan.edit;
    report["disposition"] = json!("previewed");
    report["current"] = json!(edit.state);
    report["preview_token"] = json!(plan.token);
    report["future_linked_checkouts"] = json!(edit.future_linked_checkouts);
    if links > 1 && (before.semantic != edit.semantic || before.state != edit.state) {
        report["splits_hard_links"] = json!(true);
    }
    if let Some(note) = plan.preview_note {
        report["preview_note"] = json!(note);
    }
}

fn revalidate_inputs(adapter: &impl Adapter, paths: &Paths, expected: &Inputs) -> Result<()> {
    let current = adapter.inputs(paths)?;
    if current.managed != expected.managed {
        return Err(MANAGED);
    }
    if current.installation != expected.installation {
        return Err(DRIFT);
    }
    if adapter.writer_detected() {
        return Err(BUSY);
    }
    Ok(())
}
