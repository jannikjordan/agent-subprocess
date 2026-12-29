//! The title of a thread and its rename.

use super::*;

pub(super) struct Rename {
    pub(super) id: RequestId,
    pub(super) title: String,
    pub(super) deadline: Instant,
}

impl<'a> Connection<'a> {
    pub(super) fn title_source(&self) -> &'static str {
        if self.title_set {
            "set"
        } else if self.title.is_null() {
            "unknown"
        } else {
            "provider"
        }
    }

    pub(super) fn name_params(&self, title: &str) -> Value {
        json!({"threadId":self.thread,"name":title})
    }

    pub(super) fn rename(&mut self, title: String) -> Result<()> {
        let id = self.request("thread/name/set", self.name_params(&title))?;
        self.rename = Some(Rename {
            id,
            title,
            deadline: Instant::now() + CONTROL_TIMEOUT,
        });
        Ok(())
    }

    /// The setter of the pending rename succeeded.
    pub(super) async fn rename_confirmed(&mut self, result: &Value) -> Result<()> {
        name_ack(result)?;
        let rename = self.rename.take().expect("matching rename");
        let title = self.update_title(json!(rename.title.trim()), true);
        self.events.send(ProviderEvent::TitleResult(Ok(title))).await?;
        Ok(())
    }

    pub(super) async fn rename_refused(&mut self, error: &RemoteError) -> Result<()> {
        self.rename = None;
        self.events.send(ProviderEvent::TitleResult(Err(remote_failure(error, None)))).await?;
        Ok(())
    }

    pub(super) fn update_title(&mut self, title: Value, set: bool) -> Value {
        self.title = title;
        self.title_set = set;
        json!({"title":self.title,"title_source":self.title_source()})
    }
}
