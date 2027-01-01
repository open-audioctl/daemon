//! Completed discovery passes exposed by the optional recommendations interface.

pub(crate) mod catalog;

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Reason {
    DriverMissing,
    Ready,
    ActiveJob,
    OtherOwner,
    UserOverride,
    InvalidManifest,
    BinaryUnavailable,
    AccessDenied,
    Incompatible,
    LaunchFailed,
    ProbeRejected,
    DriverCrashed,
}

impl Reason {
    fn state(self) -> &'static str {
        match self {
            Self::DriverMissing => "missing",
            Self::Ready => "bound",
            Self::ActiveJob => "busy",
            Self::OtherOwner | Self::UserOverride => "conflict",
            Self::InvalidManifest
            | Self::BinaryUnavailable
            | Self::AccessDenied
            | Self::Incompatible
            | Self::LaunchFailed
            | Self::ProbeRejected
            | Self::DriverCrashed => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Entry {
    pub driver_id: &'static str,
    pub model_id: &'static str,
    pub transport: &'static str,
    pub role: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_key: Option<usize>,
    state: &'static str,
    pub reason: Reason,
}

impl Entry {
    pub fn new(matched: catalog::Match, reason: Reason) -> Self {
        Self {
            driver_id: matched.driver_id,
            model_id: matched.model_id,
            transport: matched.transport,
            role: matched.role,
            device_key: None,
            state: reason.state(),
            reason,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Snapshot {
    schema_version: u8,
    pub ready: bool,
    pub revision: u64,
    pub recommendations: Vec<Entry>,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            schema_version: 1,
            ready: false,
            revision: 0,
            recommendations: Vec::new(),
        }
    }
}

impl Snapshot {
    /// A completed empty scan differs from the initial pending state.
    pub fn update(&mut self, recommendations: Vec<Entry>) -> bool {
        if self.ready && self.recommendations == recommendations {
            return false;
        }
        self.recommendations = recommendations;
        self.revision += 1;
        self.ready = true;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_empty_scan_and_reason_changes_advance_revision_once() {
        let mut snapshot = Snapshot::default();
        assert!(!snapshot.ready);
        assert!(snapshot.update(vec![]));
        assert!(!snapshot.update(vec![]));
        assert!(snapshot.ready);
        let matched = catalog::Match {
            driver_id: "audio",
            model_id: "audio/test",
            role: "headset",
            transport: "bluetooth",
        };
        for reason in [Reason::LaunchFailed, Reason::DriverCrashed, Reason::Ready] {
            assert!(snapshot.update(vec![Entry::new(matched, reason)]));
            assert!(!snapshot.update(vec![Entry::new(matched, reason)]));
        }
        assert_eq!(snapshot.revision, 4);
        let wire = serde_json::to_value(snapshot).expect("serialize snapshot");
        assert_eq!(wire["recommendations"][0]["state"], "bound");
        assert_eq!(wire["recommendations"][0]["reason"], "ready");
    }
}
