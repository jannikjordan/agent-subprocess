//! The sign-in the CLI reports, and what Claude's state file says about it.

use super::*;

/// The sign-in that the running CLI reports.
#[derive(Clone)]
pub(super) struct Login {
    pub(super) email: String,
    pub(super) organization: String,
    pub(super) organization_id: String,
}

impl Login {
    pub(super) fn read(ready: &Value) -> Option<Self> {
        let account = &ready["account"];
        let text = |name: &str| {
            account[name].as_str().filter(|text| !text.is_empty()).map(str::to_owned)
        };
        text("subscriptionType")?;
        (account["apiProvider"] == "firstParty")
            .then_some(Self {
                email: text("email")?,
                organization: text("organization")?,
                organization_id: ready["stored_login_organization_uuid"]
                    .as_str().filter(|id| !id.is_empty())?.to_owned(),
            })
    }
}

/// The only fields read from Claude's state file.
#[derive(Default, Deserialize)]
pub(super) struct State {
    #[serde(default, rename = "oauthAccount")]
    account: Value,
    #[serde(default, rename = "cachedUsageUtilization")]
    usage: Value,
}

impl State {
    pub(super) fn load(path: &std::path::Path) -> Self {
        // Claude can be replacing the file. The caller reads it again.
        Self::read(path).unwrap_or_default()
    }

    fn read(path: &std::path::Path) -> Option<Self> {
        // A pipe or device would block the open.
        if !std::fs::metadata(path).ok()?.is_file() {
            return None;
        }
        let mut bytes = Vec::new();
        std::fs::File::open(path).ok()?.take(MAX_STATE_BYTES + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() as u64 > MAX_STATE_BYTES {
            return None;
        }
        serde_json::from_slice(&bytes).ok()
    }

    pub(super) fn names(&self, login: &Login) -> bool {
        let present = |name: &str| self.account[name].as_str().is_some_and(|id| !id.is_empty());
        present("accountUuid")
            && self.account["organizationUuid"] == login.organization_id
            && self.account["emailAddress"] == login.email
            && self.account["organizationName"] == login.organization
    }

    /// When Claude fetched exactly these windows for this account.
    pub(super) fn fetched(&self, reported: &[Window]) -> Option<Sample> {
        if self.usage["accountUuid"] != self.account["accountUuid"] {
            return None;
        }
        let recorded = claude_readings(&json!({
            "rate_limits_available": true, "rate_limits": self.usage["utilization"],
        })).ok()?;
        let fetched = self.usage["fetchedAtMs"].as_u64()?;
        // The record names no organization. A reading from before Claude last
        // stored the profile can belong to the organization of an earlier login.
        if fetched < self.account["profileFetchedAt"].as_u64()? {
            return None;
        }
        let fetched = Duration::from_millis(fetched);
        (recorded == reported).then_some(Sample::Recorded(UNIX_EPOCH.checked_add(fetched)?))
    }
}
