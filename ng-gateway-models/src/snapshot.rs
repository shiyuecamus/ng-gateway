//! Compact state-slot metadata shared by dense snapshot pages and northward delivery.

use crate::{
    generation::{ConfigEpoch, SessionEpoch},
    key::SnapshotScope,
    sample::{time::SourceTimeStatus, Freshness, QualityValidity, SampleOrigin, SampleUpdateKind},
};
use serde::{Deserialize, Serialize};

/// Independent semantic and observation revision counters for a single point slot.
///
/// Semantic revisions advance when value, quality, freshness, source time, or
/// provenance changes. Observation revisions advance on every admitted source
/// observation so `ReportType::Always` and `ReportType::Change` stay distinct.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RevisionPair {
    /// Monotonic counter advancing on semantic state changes.
    pub semantic: u64,
    /// Monotonic counter advancing on every admitted source observation.
    pub observation: u64,
}

impl RevisionPair {
    /// Advance semantic revision with checked arithmetic.
    pub const fn checked_next_semantic(self) -> Option<u64> {
        self.semantic.checked_add(1)
    }

    /// Advance observation revision with checked arithmetic.
    pub const fn checked_next_observation(self) -> Option<u64> {
        self.observation.checked_add(1)
    }
}

/// Compact provenance. Nonzero host generations use their zero niche for absence.
/// A protocol publisher can legitimately start its independent counter at zero.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct OriginEpochs {
    /// Installed host configuration.
    pub config_epoch: Option<ConfigEpoch>,
    /// Physical transport session.
    pub session_epoch: Option<SessionEpoch>,
    /// Publisher counter, including a legitimate zero.
    pub source_epoch: Option<u64>,
}

impl From<&SampleOrigin> for OriginEpochs {
    fn from(origin: &SampleOrigin) -> Self {
        Self {
            config_epoch: origin.config_epoch,
            session_epoch: origin.session_epoch,
            source_epoch: origin.source_epoch,
        }
    }
}

/// Bit-packed 16-bit representation of lossless per-slot quality, freshness, clock status, and scope.
///
/// Bit layout:
/// - `0..2`: `QualityValidity` (`0=Unknown, 1=Good, 2=Questionable, 3=Invalid`)
/// - `2..4`: `Freshness` (`0=Unknown, 1=Current, 2=Recovering, 3=Stale`)
/// - `4..7`: `SourceTimeStatus` (`0=NotObserved, 1=NotProvided, 2=NotBound, 3=Partial, 4=Uninterpreted, 5=Invalid, 6=Provided`)
/// - `7..9`: `Option<bool>` source test flag (`0=None, 1=Some(false), 2=Some(true)`)
/// - `9..11`: `SampleUpdateKind` (`0=Observation, 1=Freshness, 2=SourceGap`)
/// - `11..13`: `SnapshotScope` (`0=Telemetry, 1=ClientAttribute, 2=SharedAttribute, 3=ServerAttribute`)
/// - `13..14`: `has_value_type` (`0=false, 1=true`, distinguishes `None` vs `Some(logical_data_type)` when `value` is `None`)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct SlotStateFlags(u16);

impl SlotStateFlags {
    /// Pack normalized validity, freshness, clock status, test bit, update kind, scope, and value-type presence.
    pub const fn pack(
        validity: QualityValidity,
        freshness: Freshness,
        time_status: SourceTimeStatus,
        source_test: Option<bool>,
        update_kind: SampleUpdateKind,
        scope: SnapshotScope,
        has_value_type: bool,
    ) -> Self {
        let v = match validity {
            QualityValidity::Unknown => 0u16,
            QualityValidity::Good => 1,
            QualityValidity::Questionable => 2,
            QualityValidity::Invalid => 3,
        };
        let f = match freshness {
            Freshness::Unknown => 0u16,
            Freshness::Current => 1,
            Freshness::Recovering => 2,
            Freshness::Stale => 3,
        };
        let t = match time_status {
            SourceTimeStatus::NotObserved => 0u16,
            SourceTimeStatus::NotProvided => 1,
            SourceTimeStatus::NotBound => 2,
            SourceTimeStatus::Partial => 3,
            SourceTimeStatus::Uninterpreted => 4,
            SourceTimeStatus::Invalid => 5,
            SourceTimeStatus::Provided => 6,
        };
        let s = match source_test {
            None => 0u16,
            Some(false) => 1,
            Some(true) => 2,
        };
        let u = match update_kind {
            SampleUpdateKind::Observation => 0u16,
            SampleUpdateKind::Freshness => 1,
            SampleUpdateKind::SourceGap => 2,
        };
        let sc = scope as u16;
        let vt = has_value_type as u16;
        Self(v | (f << 2) | (t << 4) | (s << 7) | (u << 9) | (sc << 11) | (vt << 13))
    }

    /// Unpack normalized source validity without merging `Unknown` and `Good`.
    pub const fn validity(self) -> QualityValidity {
        match self.0 & 0b11 {
            1 => QualityValidity::Good,
            2 => QualityValidity::Questionable,
            3 => QualityValidity::Invalid,
            _ => QualityValidity::Unknown,
        }
    }

    /// Unpack gateway-owned freshness state.
    pub const fn freshness(self) -> Freshness {
        match (self.0 >> 2) & 0b11 {
            1 => Freshness::Current,
            2 => Freshness::Recovering,
            3 => Freshness::Stale,
            _ => Freshness::Unknown,
        }
    }

    /// Unpack source timestamp status.
    pub const fn time_status(self) -> SourceTimeStatus {
        match (self.0 >> 4) & 0b111 {
            1 => SourceTimeStatus::NotProvided,
            2 => SourceTimeStatus::NotBound,
            3 => SourceTimeStatus::Partial,
            4 => SourceTimeStatus::Uninterpreted,
            5 => SourceTimeStatus::Invalid,
            6 => SourceTimeStatus::Provided,
            _ => SourceTimeStatus::NotObserved,
        }
    }

    /// Unpack source test/simulation flag (`None` remains unknown).
    pub const fn source_test(self) -> Option<bool> {
        match (self.0 >> 7) & 0b11 {
            1 => Some(false),
            2 => Some(true),
            _ => None,
        }
    }

    /// Unpack sample update kind.
    pub const fn update_kind(self) -> SampleUpdateKind {
        match (self.0 >> 9) & 0b11 {
            1 => SampleUpdateKind::Freshness,
            2 => SampleUpdateKind::SourceGap,
            _ => SampleUpdateKind::Observation,
        }
    }

    /// Unpack established snapshot scope.
    pub const fn scope(self) -> SnapshotScope {
        match (self.0 >> 11) & 0b11 {
            1 => SnapshotScope::ClientAttribute,
            2 => SnapshotScope::SharedAttribute,
            3 => SnapshotScope::ServerAttribute,
            _ => SnapshotScope::Telemetry,
        }
    }

    /// Return whether `PointSample::value_type` was explicitly present.
    pub const fn has_value_type(self) -> bool {
        ((self.0 >> 13) & 0b1) == 1
    }

    /// Only an actual observation may replace a source gap. A freshness-only
    /// transition cannot vouch for a value or erase its loss marker.
    pub const fn with_freshness(self, freshness: Freshness) -> Self {
        if matches!(self.update_kind(), SampleUpdateKind::SourceGap) {
            return self;
        }
        Self::pack(
            self.validity(),
            freshness,
            self.time_status(),
            self.source_test(),
            SampleUpdateKind::Freshness,
            self.scope(),
            self.has_value_type(),
        )
    }

    /// Mark explicitly lost monitoring data without modifying source quality.
    pub const fn with_gap(self) -> Self {
        Self::pack(
            self.validity(),
            Freshness::Stale,
            self.time_status(),
            self.source_test(),
            SampleUpdateKind::SourceGap,
            self.scope(),
            self.has_value_type(),
        )
    }

    /// Mere freshness publication is not a state change. Loss is independently visible.
    pub const fn semantic_bits(self) -> u16 {
        self.0 & !(1u16 << 9)
    }
}

#[cfg(test)]
mod tests {
    use super::{OriginEpochs, RevisionPair, SlotStateFlags};
    use crate::{
        generation::{ConfigEpoch, SessionEpoch},
        key::SnapshotScope,
        sample::{time::SourceTimeStatus, Freshness, QualityValidity, SampleUpdateKind},
    };

    #[test]
    fn slot_flags_preserve_all_variants_losslessly() {
        let validities = [
            QualityValidity::Unknown,
            QualityValidity::Good,
            QualityValidity::Questionable,
            QualityValidity::Invalid,
        ];
        let freshnesses = [
            Freshness::Unknown,
            Freshness::Current,
            Freshness::Recovering,
            Freshness::Stale,
        ];
        let statuses = [
            SourceTimeStatus::NotObserved,
            SourceTimeStatus::NotProvided,
            SourceTimeStatus::NotBound,
            SourceTimeStatus::Partial,
            SourceTimeStatus::Uninterpreted,
            SourceTimeStatus::Invalid,
            SourceTimeStatus::Provided,
        ];
        let tests = [None, Some(false), Some(true)];
        let kinds = [
            SampleUpdateKind::Observation,
            SampleUpdateKind::Freshness,
            SampleUpdateKind::SourceGap,
        ];

        for validity in validities {
            for freshness in freshnesses {
                for status in statuses {
                    for test in tests {
                        for kind in kinds {
                            for scope in SnapshotScope::ALL {
                                for has_vt in [false, true] {
                                    let packed = SlotStateFlags::pack(
                                        validity, freshness, status, test, kind, scope, has_vt,
                                    );
                                    assert_eq!(packed.validity(), validity);
                                    assert_eq!(packed.freshness(), freshness);
                                    assert_eq!(packed.time_status(), status);
                                    assert_eq!(packed.source_test(), test);
                                    assert_eq!(packed.update_kind(), kind);
                                    assert_eq!(packed.scope(), scope);
                                    assert_eq!(packed.has_value_type(), has_vt);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn semantic_bits_ignore_update_kind_only() {
        let obs = SlotStateFlags::pack(
            QualityValidity::Good,
            Freshness::Current,
            SourceTimeStatus::Provided,
            Some(false),
            SampleUpdateKind::Observation,
            SnapshotScope::SharedAttribute,
            true,
        );
        let fresh = SlotStateFlags::pack(
            QualityValidity::Good,
            Freshness::Current,
            SourceTimeStatus::Provided,
            Some(false),
            SampleUpdateKind::Freshness,
            SnapshotScope::SharedAttribute,
            true,
        );
        assert_ne!(obs, fresh);
        assert_eq!(obs.semantic_bits(), fresh.semantic_bits());
        assert_eq!(RevisionPair::default().checked_next_semantic(), Some(1));
        let epochs = OriginEpochs {
            config_epoch: ConfigEpoch::from_raw(2),
            session_epoch: None,
            source_epoch: Some(5),
        };
        assert_eq!(epochs.config_epoch.map(ConfigEpoch::get), Some(2));
        assert_eq!(epochs.session_epoch, None);
        assert_eq!(epochs.source_epoch, Some(5));
        let absent = OriginEpochs {
            config_epoch: Some(ConfigEpoch::initial()),
            session_epoch: Some(SessionEpoch::initial()),
            source_epoch: None,
        };
        let zero_source = OriginEpochs {
            source_epoch: Some(0),
            ..absent
        };
        let one_source = OriginEpochs {
            source_epoch: Some(1),
            ..absent
        };
        let max_source = OriginEpochs {
            config_epoch: ConfigEpoch::from_raw(0),
            session_epoch: SessionEpoch::from_raw(0),
            source_epoch: Some(u64::MAX),
        };
        assert_ne!(absent, zero_source);
        assert_eq!(absent.source_epoch, None);
        assert_eq!(zero_source.source_epoch, Some(0));
        assert_eq!(max_source.config_epoch, None);
        assert_eq!(max_source.session_epoch, None);
        assert_eq!(max_source.source_epoch, Some(u64::MAX));
        assert!(absent < zero_source);
        assert!(zero_source < one_source);
    }
}
