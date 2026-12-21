//! Opt-in guard selection and admission. Only bound, current readings reach the result.

use crate::auth::{LimitKind, Window};
use crate::failure::Failure;
use crate::protocol::RunFrame;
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
        crate::exact_json::Decimal::read(token).is_some_and(|decimal| decimal.at_most(100))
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
        request.permissions == "prompt_only"
            && !request.persistent
            && request.resume_session_id.is_none()
            && request.app_tools.is_none()
            && !request.native_web_search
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

    /// Apply threshold policy after discarding unavailable or unrequested windows.
    pub(crate) fn admit(&self, readings: &[Window]) -> Result<(), Failure> {
        let mut missing = false;
        for kind in [LimitKind::Session, LimitKind::Weekly] {
            if let Some(threshold) = self.threshold(kind) {
                match readings.iter().find(|reading| reading.kind == kind) {
                    Some(reading) if reading.used_percent > threshold => {
                        return Err(Failure::new(
                            FEATURE,
                            "Subscription usage exceeds a requested threshold.",
                        ));
                    }
                    Some(_) => (),
                    None => missing = true,
                }
            }
        }
        if missing && !self.allow {
            return Err(Failure::new(
                "usage_unavailable",
                "Verified subscription usage is unavailable.",
            ));
        }
        Ok(())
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
pub(crate) struct Sample {
    pub(crate) wall: Option<SystemTime>,
    pub(crate) skew: Duration,
}

pub(crate) struct Snapshot {
    sent: Clock,
    skew: Duration,
    readings: Vec<(Window, Instant)>,
}

impl Snapshot {
    #[cfg(test)]
    pub(crate) fn test_proven(readings: Vec<Window>, lifetime: Duration) -> Self {
        let sent = Clock::now();
        Self {
            sent,
            skew: MAX_SKEW,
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
    ) -> Self {
        let Some(proof) = proof.filter(|proof| proof.skew <= MAX_SKEW) else {
            return Self {
                sent,
                skew: MAX_SKEW,
                readings: Vec::new(),
            };
        };
        let mut snapshot = Self {
            sent,
            skew: proof.skew,
            readings: Vec::new(),
        };
        let Some(expected) = sent.consistent(received, proof.skew) else {
            return snapshot;
        };
        let sample = proof.wall.unwrap_or(sent.wall);
        let Some(earliest) = sent.wall.checked_sub(proof.skew) else {
            return snapshot;
        };
        // A provider timestamp in the future is never admitted.
        if sample < earliest || sample > expected || sample > received.wall {
            return snapshot;
        }
        let Some(sample_expiry) = sample
            .checked_add(MAX_AGE)
            .and_then(|expiry| expiry.checked_sub(proof.skew))
        else {
            return snapshot;
        };
        for window in windows {
            let Some(reset) = window
                .resets_at
                .as_ref()
                .and_then(|reset| crate::time::from_iso_micros(&Value::String(reset.clone())))
                .and_then(|micros| u64::try_from(micros).ok())
                .and_then(|micros| UNIX_EPOCH.checked_add(Duration::from_micros(micros)))
                .and_then(|reset| reset.checked_sub(proof.skew))
            else {
                continue;
            };
            let expiry = sample_expiry.min(reset);
            if let Ok(remaining) = expiry.duration_since(expected)
                && let Some(expiry) = received.instant.checked_add(remaining)
            {
                snapshot
                    .readings
                    .push((window, expiry.min(sent.instant + MAX_AGE)));
            }
        }
        snapshot
    }

    pub(crate) fn readings(&self, guard: &Guard, now: Clock) -> Vec<Window> {
        if self.sent.consistent(now, self.skew).is_none() {
            return Vec::new();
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
        assert_eq!(selected.admit(&[reading(85.)]).unwrap_err().code, FEATURE);
        assert_eq!(
            selected.admit(&[reading(80.)]).unwrap_err().code,
            "usage_unavailable"
        );
        assert!(
            guard(r#"{"session":80}"#, false)
                .admit(&[reading(80.)])
                .is_ok()
        );
        assert!(
            guard(r#"{"session":100}"#, false)
                .admit(&[reading(100.)])
                .is_ok()
        );
        assert!(
            guard(r#"{"session":0}"#, false)
                .admit(&[reading(0.)])
                .is_ok()
        );
        assert!(
            guard(r#"{"session":80,"weekly":100}"#, true)
                .admit(&[])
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
        let proof = |wall| {
            Some(Sample {
                wall: Some(wall),
                skew: Duration::from_secs(1),
            })
        };
        let requested = guard(r#"{"session":80}"#, false);
        let fresh = Snapshot::new(base, after(1, 1), proof(base.wall), vec![reading(85.)]);
        assert_eq!(fresh.readings(&requested, after(3, 3)).len(), 1);
        assert!(fresh.readings(&requested, after(4, 4)).is_empty());
        assert!(fresh.readings(&requested, after(3, 1)).is_empty());
        let future = Snapshot::new(
            base,
            after(1, 1),
            proof(after(2, 2).wall),
            vec![reading(85.)],
        );
        assert!(future.readings(&requested, after(1, 1)).is_empty());
        let stale = Snapshot::new(
            base,
            after(1, 1),
            proof(base.wall - Duration::from_secs(2)),
            vec![reading(85.)],
        );
        assert!(stale.readings(&requested, after(1, 1)).is_empty());
        let pending = Snapshot::new(base, after(1, 1), None, vec![reading(85.)]);
        assert!(pending.readings(&requested, after(1, 1)).is_empty());
    }
}
