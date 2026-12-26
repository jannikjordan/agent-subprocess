//! Opt-in guard selection and admission. Only bound, current readings reach the result.

use crate::account::auth::{LimitKind, Window};
use crate::base::failure::Failure;
use crate::wire::protocol::RunFrame;
use crate::providers::Provider;
use serde::Deserialize;
use serde_json::Value;

pub(crate) const FEATURE: &str = "usage_headroom";
const REMEDY: &str =
    "Use a fresh restricted prompt_only run without other opt-ins, or omit max_used_percent.";

fn percent<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<f64>, D::Error> {
    let raw = Box::<serde_json::value::RawValue>::deserialize(input)?;
    let token = raw.get();
    let value = token.parse::<f64>().map_err(serde::de::Error::custom)?;
    let boundary_in_range = if value == 100.0 {
        crate::base::exact_json::Decimal::read(token).is_some_and(|decimal| decimal.at_most(100))
    } else if value == 0.0 && token.starts_with('-') {
        !token
            .split(['e', 'E'])
            .next()
            .unwrap_or(token)
            .bytes()
            .any(|byte| matches!(byte, b'1'..=b'9'))
    } else {
        true
    };
    if (0.0..=100.0).contains(&value) && boundary_in_range {
        Ok(Some(value))
    } else {
        Err(serde::de::Error::custom(
            "expected percentage from 0 to 100",
        ))
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Thresholds {
    #[serde(default, deserialize_with = "percent")]
    session: Option<f64>,
    #[serde(default, deserialize_with = "percent")]
    weekly: Option<f64>,
}

#[derive(Clone, Debug)]
pub(crate) struct Guard {
    thresholds: Thresholds,
    allow: bool,
}

impl Guard {
    pub(crate) fn parse(raw: Option<&Value>, policy: Option<&Value>) -> Result<Option<Self>, ()> {
        let allow = match policy {
            None => false,
            Some(value) => match value.as_str() {
                Some("refuse") => false,
                Some("allow") => true,
                _ => return Err(()),
            },
        };
        let Some(raw) = raw else { return Ok(None) };
        let thresholds: Option<Thresholds> =
            serde_json::from_str(raw.as_str().ok_or(())?).map_err(|_| ())?;
        Ok(thresholds
            .filter(|t| t.session.is_some() || t.weekly.is_some())
            .map(|thresholds| Self { thresholds, allow }))
    }

    pub(crate) fn eligible(request: &RunFrame) -> bool {
        Self::fresh_restricted(request) && !request.uses_native_tools()
    }

    /// A fresh ephemeral `prompt_only` run without other opt-ins, apart from
    /// native tools.
    pub(crate) fn fresh_restricted(request: &RunFrame) -> bool {
        request.permissions == "prompt_only"
            && !request.persistent
            && request.resume_session_id.is_none()
            && request.app_tools.is_none()
            && request.max_turns.is_none()
            && request.output_schema.is_none()
            && request.reports.is_none()
            && !request.answer_deltas
    }

    pub(crate) fn threshold(&self, kind: LimitKind) -> Option<f64> {
        match kind {
            LimitKind::Session => self.thresholds.session,
            LimitKind::Weekly => self.thresholds.weekly,
        }
    }

    /// Apply the threshold policy. A window that the provider reported without
    /// a usable reading refuses under both policies.
    fn admit(&self, readings: &[Window], reported: &[LimitKind]) -> Result<(), Failure> {
        let requested = || LimitKind::ALL.into_iter().filter_map(|kind| Some((kind, self.threshold(kind)?)));
        let reading = |kind| readings.iter().find(|reading| reading.kind == kind);
        if requested().any(|(kind, threshold)| {
            reading(kind).is_some_and(|reading| reading.used_percent > threshold)
        }) {
            return Err(Failure::new(
                FEATURE,
                "Subscription usage exceeds a requested threshold.",
            ));
        }
        if requested().any(|(kind, _)| {
            reading(kind).is_none() && (!self.allow || reported.contains(&kind))
        }) {
            return Err(Failure::new(
                "usage_unavailable",
                "Verified subscription usage is unavailable.",
            ));
        }
        Ok(())
    }
}

/// The live evidence for one provider on this system.
#[derive(Clone)]
pub(crate) struct Route {
    pub(crate) minimum: [u32; 3],
    windows: Vec<LimitKind>,
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static TEST_GUARD_ROUTE: Vec<LimitKind>;
    /// How many times a snapshot can be read before its readings expire.
    pub(crate) static TEST_READS_BEFORE_EXPIRY: usize;
}

impl Route {
    /// None when no window has a live receipt here.
    pub(crate) fn select(provider: Provider) -> Option<Self> {
        #[cfg(test)]
        if let Ok(windows) = TEST_GUARD_ROUTE.try_with(Clone::clone) {
            return (!windows.is_empty()).then_some(Self { minimum: [0, 1, 0], windows });
        }
        let platform = crate::system::platform::current()?;
        let floors: Vec<_> = LimitKind::ALL.into_iter().filter_map(|kind| {
            crate::rules::run_rules::admission_evidence(FEATURE, provider.name(), platform.name(), kind.name())
                .map(|minimum| (kind, minimum))
        }).collect();
        Some(Self {
            minimum: floors.iter().map(|&(_, minimum)| minimum).max()?,
            windows: floors.into_iter().map(|(kind, _)| kind).collect(),
        })
    }

    pub(crate) fn covers(&self, kind: LimitKind) -> bool {
        self.windows.contains(&kind)
    }
}

pub(crate) fn unsupported() -> Failure {
    Failure::new(
        "limit_unsupported",
        "The usage guard is unavailable for this run.",
    )
    .with_remedy(REMEDY)
}

use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::Instant;

const MAX_AGE: Duration = Duration::from_secs(5);
/// Claude reuses a reading for about a minute before it fetches a new one.
const MAX_RECORDED_AGE: Duration = Duration::from_secs(90);
const MAX_SKEW: Duration = Duration::from_secs(1);

#[derive(Clone, Copy)]
pub(crate) struct Clock {
    wall: SystemTime,
    instant: Instant,
}

impl Clock {
    pub(crate) fn now() -> Self {
        Self {
            wall: SystemTime::now(),
            instant: Instant::now(),
        }
    }

    fn consistent(self, current: Self, skew: Duration) -> Option<SystemTime> {
        let expected = self
            .wall
            .checked_add(current.instant.checked_duration_since(self.instant)?)?;
        let difference = expected
            .duration_since(current.wall)
            .unwrap_or_else(|error| error.duration());
        (difference <= skew).then_some(expected)
    }
}

/// A provider adapter may construct proof only after establishing native
/// binding and attribution. A correlated reply by itself carries no proof.
#[derive(Clone, Copy)]
pub(crate) enum Sample {
    /// The provider read its backend for this request.
    Requested,
    /// The provider recorded when it last read its backend.
    Recorded(SystemTime),
}

pub(crate) struct Snapshot {
    sent: Clock,
    readings: Vec<(Window, Instant)>,
    /// Every window the provider reported, usable or not.
    reported: Vec<LimitKind>,
    #[cfg(test)]
    reads: Option<std::sync::atomic::AtomicUsize>,
}

#[cfg(test)]
fn test_reads() -> Option<std::sync::atomic::AtomicUsize> {
    TEST_READS_BEFORE_EXPIRY.try_with(|&reads| reads.into()).ok()
}

impl Snapshot {
    #[cfg(test)]
    pub(crate) fn test_proven(readings: Vec<Window>, lifetime: Duration) -> Self {
        let sent = Clock::now();
        Self {
            sent,
            reported: readings.iter().map(|reading| reading.kind).collect(),
            reads: test_reads(),
            readings: readings
                .into_iter()
                .map(|reading| (reading, sent.instant + lifetime))
                .collect(),
        }
    }

    pub(crate) fn new(
        sent: Clock,
        received: Clock,
        proof: Option<Sample>,
        windows: Vec<Window>,
        route: &Route,
    ) -> Self {
        let mut snapshot = Self {
            sent,
            readings: Vec::new(),
            reported: windows.iter().map(|window| window.kind).collect(),
            #[cfg(test)]
            reads: test_reads(),
        };
        let (Some(proof), Some(expected)) = (proof, sent.consistent(received, MAX_SKEW)) else {
            return snapshot;
        };
        let (sample, max_age) = match proof {
            Sample::Requested => (sent.wall, MAX_AGE),
            Sample::Recorded(sample) => (sample, MAX_RECORDED_AGE),
        };
        // A provider timestamp in the future is never admitted.
        if sample > expected || sample > received.wall {
            return snapshot;
        }
        let Some(sample_expiry) = sample.checked_add(max_age - MAX_SKEW) else {
            return snapshot;
        };
        for window in windows.into_iter().filter(|window| route.covers(window.kind)) {
            let Some(reset) = window
                .resets_at
                .as_ref()
                .and_then(|reset| crate::base::time::from_iso_micros(&Value::String(reset.clone())))
                .and_then(|micros| u64::try_from(micros).ok())
                .and_then(|micros| UNIX_EPOCH.checked_add(Duration::from_micros(micros)))
                .and_then(|reset| reset.checked_sub(MAX_SKEW))
            else {
                continue;
            };
            let expiry = sample_expiry.min(reset);
            if let Ok(remaining) = expiry.duration_since(expected)
                && let Some(expiry) = received.instant.checked_add(remaining)
            {
                snapshot
                    .readings
                    .push((window, expiry.min(sent.instant + max_age)));
            }
        }
        snapshot
    }

    /// Keep the readings that still hold and apply the policy to them.
    pub(crate) fn admit(&self, guard: &Guard, readings: &mut Vec<Window>) -> Result<(), Failure> {
        *readings = self.readings(guard, Clock::now());
        guard.admit(readings, &self.reported)
    }

    pub(crate) fn readings(&self, guard: &Guard, now: Clock) -> Vec<Window> {
        if self.sent.consistent(now, MAX_SKEW).is_none() {
            return Vec::new();
        }
        #[cfg(test)]
        if let Some(reads) = &self.reads {
            use std::sync::atomic::Ordering::Relaxed;
            if reads.load(Relaxed) == 0 {
                return Vec::new();
            }
            reads.fetch_sub(1, Relaxed);
        }
        [LimitKind::Session, LimitKind::Weekly]
            .into_iter()
            .filter_map(|kind| {
                guard.threshold(kind)?;
                self.readings
                    .iter()
                    .find(|(reading, expires)| reading.kind == kind && *expires > now.instant)
                    .map(|(reading, _)| reading.clone())
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn guard(raw: &str, allow: bool) -> Guard {
        Guard::parse(
            Some(&Value::String(raw.to_owned())),
            Some(&json!(if allow { "allow" } else { "refuse" })),
        )
        .unwrap()
        .unwrap()
    }

    fn reading(percent: f64) -> Window {
        Window {
            kind: LimitKind::Session,
            used_percent: percent,
            resets_at: Some("2030-01-01T00:00:00Z".into()),
        }
    }

    #[test]
    fn threshold_is_strict_and_overage_precedes_missing() {
        let selected = guard(r#"{"session":80,"weekly":100}"#, false);
        assert_eq!(selected.admit(&[reading(85.)], &[]).unwrap_err().code, FEATURE);
        assert_eq!(
            selected.admit(&[reading(80.)], &[]).unwrap_err().code,
            "usage_unavailable"
        );
        assert!(
            guard(r#"{"session":80}"#, false)
                .admit(&[reading(80.)], &[])
                .is_ok()
        );
        assert!(
            guard(r#"{"session":100}"#, false)
                .admit(&[reading(100.)], &[])
                .is_ok()
        );
        assert!(
            guard(r#"{"session":0}"#, false)
                .admit(&[reading(0.)], &[])
                .is_ok()
        );
        assert!(
            guard(r#"{"session":80,"weekly":100}"#, true)
                .admit(&[], &[])
                .is_ok()
        );
    }

    #[test]
    fn expired_future_and_wall_clock_jumps_are_unavailable() {
        let base = Clock {
            wall: UNIX_EPOCH + Duration::from_secs(1_800_000_000),
            instant: Instant::now(),
        };
        let after = |wall, elapsed| Clock {
            wall: base.wall + Duration::from_secs(wall),
            instant: base.instant + Duration::from_secs(elapsed),
        };
        let requested = guard(r#"{"session":80}"#, false);
        let route = Route { minimum: [0, 1, 0], windows: LimitKind::ALL.to_vec() };
        let sample = Some(Sample::Requested);
        let fresh = Snapshot::new(base, after(1, 1), sample, vec![reading(85.)], &route);
        assert_eq!(fresh.readings(&requested, after(3, 3)).len(), 1);
        assert!(fresh.readings(&requested, after(4, 4)).is_empty());
        assert!(fresh.readings(&requested, after(3, 1)).is_empty());
        let pending = Snapshot::new(base, after(1, 1), None, vec![reading(85.)], &route);
        assert!(pending.readings(&requested, after(1, 1)).is_empty());

        let recorded = |wall| {
            Snapshot::new(base, after(1, 1), Some(Sample::Recorded(wall)), vec![reading(85.)], &route)
        };
        let seconds = Duration::from_secs;
        assert!(recorded(after(2, 2).wall).readings(&requested, after(1, 1)).is_empty());
        assert!(recorded(base.wall - seconds(88)).readings(&requested, after(1, 1)).is_empty());
        let old = recorded(base.wall - seconds(80));
        assert_eq!(old.readings(&requested, after(8, 8)).len(), 1);
        assert!(old.readings(&requested, after(9, 9)).is_empty());
        assert!(old.readings(&requested, after(8, 3)).is_empty());
    }

    #[test]
    fn allow_covers_only_a_window_the_provider_did_not_report() {
        let now = Clock::now();
        let reset = Window { resets_at: Some("2199-01-01T00:00:00Z".into()), ..reading(20.) };
        let admit = |windows: Vec<LimitKind>, proof, reported: Vec<Window>, allow| {
            let route = Route { minimum: [0, 1, 0], windows };
            Snapshot::new(now, now, proof, reported, &route)
                .admit(&guard(r#"{"session":80}"#, allow), &mut Vec::new())
                .map_err(|failure| failure.code)
        };
        let fresh = Some(Sample::Requested);
        let (session, weekly) = (vec![LimitKind::Session], vec![LimitKind::Weekly]);
        assert_eq!(admit(session.clone(), fresh, vec![reset.clone()], true), Ok(()));
        assert_eq!(admit(session.clone(), fresh, vec![], true), Ok(()));
        assert_eq!(admit(session.clone(), fresh, vec![], false), Err("usage_unavailable"));
        for allow in [false, true] {
            // Without proof of its age, and without live evidence for the window.
            assert_eq!(admit(session.clone(), None, vec![reset.clone()], allow), Err("usage_unavailable"));
            assert_eq!(admit(weekly.clone(), fresh, vec![reset.clone()], allow), Err("usage_unavailable"));
        }
    }
}
