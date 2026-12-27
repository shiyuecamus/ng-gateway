//! Each ignored libtest is assigned an explicit independent server or an existing owner.
use super::build::Application;
use anyhow::{ensure, Error as AnyhowError, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub(super) const MMS_TEST: &str =
    "our_osi_mms_client_reads_writes_and_verifies_the_independent_tcp_peer";
pub(super) const CAPTURE_TEST: &str =
    "live_independent_peer_control_terminations_keep_their_exact_wire_identity";
pub(super) const CORE_GI:&str="southward::ingress::tests::iec61850_native_tests::native_iec_report_gi_changes_dispatch_and_disconnect_stale_are_host_owned";
pub(super) const CORE_OVERFLOW:&str="southward::ingress::tests::iec61850_native_tests::native_iec_buffer_overflow_stales_then_recovers_only_after_a_new_gi";

#[derive(Clone, Copy, Debug, Ord, PartialOrd, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Edition {
    Ed1,
    Ed2,
    Ed21,
}

impl Edition {
    pub(super) const ALL: [Self; 3] = [Self::Ed1, Self::Ed2, Self::Ed21];
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Ed1 => "ed1",
            Self::Ed2 => "ed2",
            Self::Ed21 => "ed21",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Deserialize, Serialize)]
#[serde(try_from = "u8", into = "u8")]
pub(super) enum Window {
    Single,
    Double,
}

impl Window {
    pub(super) const ALL: [Self; 2] = [Self::Single, Self::Double];
    pub(super) fn size(self) -> u8 {
        self.into()
    }
}

impl TryFrom<u8> for Window {
    type Error = AnyhowError;

    fn try_from(value: u8) -> AnyhowResult<Self> {
        Self::ALL
            .into_iter()
            .find(|w| w.size() == value)
            .ok_or_else(|| anyhow::anyhow!("Wrong negotiated window {value}"))
    }
}

impl From<Window> for u8 {
    fn from(value: Window) -> Self {
        match value {
            Window::Single => 1,
            Window::Double => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Association,
    Control,
    Many,
    RejectedCancel,
    RejectedSelection,
    Delayed,
    Report,
    NoGi,
    Stream,
    Segment,
    Buffered,
    Overflow,
    SegmentStream,
    BufferedStream,
    Parameter,
    ParameterReports,
    Hidden,
    Engineering,
    DataRef,
}

impl Mode {
    pub(super) fn application(self) -> Application {
        match self {
            Self::Control
            | Self::Many
            | Self::RejectedCancel
            | Self::RejectedSelection
            | Self::Delayed => Application::Control,
            Self::Engineering | Self::DataRef => Application::Engineering,
            _ => Application::Mms,
        }
    }

    pub(super) fn command(self, ed: Edition, port: u16) -> Vec<String> {
        let code = ed.label();
        let port = port.to_string();
        let ordinary = |stem: &str| {
            if ed == Edition::Ed2 {
                stem.to_string()
            } else {
                format!("{stem}-{code}")
            }
        };
        let control = |mode: &str| vec![mode.to_string(), code.to_string(), port.clone()];
        let action = match self {
            Self::Control => return control("server"),
            Self::Many => return control("server-operate-many"),
            Self::RejectedCancel => return control("server-operate-many-cancel-rejected"),
            Self::RejectedSelection => return control("server-select-rejected"),
            Self::Delayed => return control("server-delayed"),
            Self::Association => ordinary("server"),
            Self::Report => ordinary("server-report"),
            Self::NoGi => format!("server-urcb-no-gi-{code}"),
            Self::Stream => format!("server-stream-{code}"),
            Self::Segment => format!("server-segment-{code}"),
            Self::Buffered => format!("server-segment-buffered-{code}"),
            Self::SegmentStream => format!("server-segment-stream-{code}"),
            Self::BufferedStream => format!("server-segment-buffered-stream-{code}"),
            Self::Overflow => format!("server-segment-buffered-overflow-{code}"),
            Self::Parameter => ordinary("server-parameter"),
            Self::ParameterReports => ordinary("server-stream-parameter"),
            Self::Hidden => "server-hidden".to_owned(),
            Self::Engineering => return vec![code.to_owned(), port, "no-data-reference".into()],
            Self::DataRef => code.to_owned(),
        };
        vec![action, port]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Setup {
    One(&'static str, Mode),
    Activation,
    TimedReservation,
    MixedAssociation,
    MixedPreflight,
    MixedReports,
    Window,
    Query,
    Material,
    Tls,
}

pub(super) struct Endpoint {
    pub(super) edition: Edition,
    pub(super) mode: Mode,
    pub(super) key: String,
    pub(super) pid: Option<String>,
}

impl Endpoint {
    pub(super) fn new(edition: Edition, mode: Mode, suffix: &str) -> Self {
        let key = format!("NG_IEC61850_{suffix}");
        let pid = matches!(
            mode,
            Mode::SegmentStream | Mode::BufferedStream | Mode::Overflow
        )
        .then(|| format!("{}_PID", key.trim_end_matches("_ADDR")));
        Self {
            edition,
            mode,
            key,
            pid,
        }
    }
}

impl Setup {
    pub(super) fn per_edition(self) -> bool {
        matches!(
            self,
            Self::One(..) | Self::Activation | Self::TimedReservation
        )
    }
    pub(super) fn endpoints(
        self,
        edition: Option<Edition>,
        window: Option<Window>,
    ) -> AnyhowResult<Vec<Endpoint>> {
        ensure!(
            window.is_some() == (self == Self::Window),
            "Wrong calling-window selection"
        );
        let mixed = |prefix: &str, mode| {
            Edition::ALL
                .into_iter()
                .map(|ed| {
                    Endpoint::new(
                        ed,
                        mode,
                        &format!("{prefix}_{}_ADDR", ed.label().to_uppercase()),
                    )
                })
                .collect::<Vec<_>>()
        };
        Ok(match (self, edition) {
            (Self::One(key, mode), Some(ed)) => vec![Endpoint::new(ed, mode, key)],
            (Self::Window, Some(ed)) => {
                vec![Endpoint::new(ed, Mode::Many, "OPERATE_MANY_PEER_ADDR")]
            }
            (Self::TimedReservation, Some(ed @ (Edition::Ed2 | Edition::Ed21))) => {
                vec![Endpoint::new(ed, Mode::Buffered, "BUSY_BRCB_PEER_ADDR")]
            }
            (Self::Activation, Some(ed)) => vec![
                Endpoint::new(ed, Mode::Report, "ACTIVATION_BRCB_PEER_ADDR"),
                Endpoint::new(ed, Mode::Report, "ACTIVATION_URCB_PEER_ADDR"),
                Endpoint::new(ed, Mode::NoGi, "ACTIVATION_URCB_NO_GI_PEER_ADDR"),
            ],
            (Self::MixedAssociation, None) => mixed("PEER", Mode::Association),
            (Self::MixedPreflight, None) => mixed("PREFLIGHT_PEER", Mode::Report),
            (Self::MixedReports, None) => mixed("MIXED_REPORT_PEER", Mode::Stream),
            (Self::Query | Self::Tls | Self::Material, None) => Vec::new(),
            _ => anyhow::bail!("Inapplicable IEC edition or runtime role"),
        })
    }
}

pub(super) const DRIVERS:&[(&str,Setup)]=&[
    ("tests::reference_peer_product_control_catalog_verifies_each_online_model",Setup::One("CONTROL_PEER_ADDR",Mode::Control)),
    ("tests::reference_peer_product_co_owner_executes_four_models_with_durable_phases",Setup::One("CONTROL_PEER_ADDR",Mode::Control)),
    ("tests::reference_peer_product_operate_many_retains_result_until_cancel_releases_selection",Setup::One("OPERATE_MANY_PEER_ADDR",Mode::Many)),
    ("tests::reference_peer_late_cancel_response_releases_the_original_selection",Setup::One("OPERATE_MANY_PEER_ADDR",Mode::Many)),
    ("tests::reference_peer_cancel_response_beyond_evidence_grace_never_claims_release",Setup::One("OPERATE_MANY_PEER_ADDR",Mode::Many)),
    ("tests::reference_peer_negative_cancel_keeps_the_original_operate_unresolved",Setup::One("CANCEL_REJECT_PEER_ADDR",Mode::RejectedCancel)),
    ("tests::reference_peer_reversed_cancel_diagnostic_closes_without_releasing_selection",Setup::One("CANCEL_REORDER_POLL_ADDR",Mode::RejectedCancel)),
    ("tests::reference_peer_operate_many_negotiates_four_calling_slots",Setup::One("OPERATE_MANY_PEER_ADDR",Mode::Many)),
    ("tests::reference_peer_window_matrix_poll_never_sends_past_the_negotiated_window",Setup::Window),
    ("tests::reference_peer_distinct_controls_progress_while_another_cancel_response_is_late",Setup::One("OPERATE_MANY_PEER_ADDR",Mode::Many)),
    ("tests::reference_peer_distinct_late_cancels_retain_their_own_invoke_ids",Setup::One("OPERATE_MANY_PEER_ADDR",Mode::Many)),
    ("tests::reference_peer_report_mode_operate_many_releases_and_health_recovers",Setup::One("OPERATE_MANY_PEER_ADDR",Mode::Many)),
    ("tests::reference_peer_report_mode_keeps_cancel_correlation_after_the_caller_expires",Setup::One("OPERATE_MANY_PEER_ADDR",Mode::Many)),
    ("tests::reference_peer_report_mode_advances_distinct_control_during_late_cancel",Setup::One("OPERATE_MANY_PEER_ADDR",Mode::Many)),
    ("tests::reference_peer_window_matrix_rcb_health_respects_the_last_control_slot",Setup::Window),
    ("tests::reference_peer_report_mode_reserves_the_next_control_phase_during_select",Setup::One("OPERATE_MANY_PEER_ADDR",Mode::Many)),
    ("tests::reference_peer_report_mode_keeps_two_late_cancel_owners_distinct",Setup::One("OPERATE_MANY_PEER_ADDR",Mode::Many)),
    ("tests::reference_peer_report_mode_closes_after_cancel_evidence_window",Setup::One("OPERATE_MANY_PEER_ADDR",Mode::Many)),
    ("tests::reference_peer_report_mode_negative_cancel_keeps_occupancy",Setup::One("CANCEL_REJECT_PEER_ADDR",Mode::RejectedCancel)),
    ("tests::reference_peer_report_mode_reversed_cancel_diagnostic_keeps_occupancy",Setup::One("CANCEL_REORDER_REPORT_ADDR",Mode::RejectedCancel)),
    ("tests::reference_peer_selection_rejection_preserves_diagnosis_and_the_live_report_association",Setup::One("CONTROL_SELECT_REJECTED_PEER_ADDR",Mode::RejectedSelection)),
    ("tests::reference_peer_product_co_interleaves_with_its_live_rcb",Setup::One("CONTROL_PEER_ADDR",Mode::Control)),
    ("tests::reference_peer_product_co_health_continues_during_durable_acceptance",Setup::One("CONTROL_DELAYED_PEER_ADDR",Mode::Delayed)),
    ("tests::reference_peer_product_co_keeps_rcb_health_during_delayed_termination",Setup::One("CONTROL_DELAYED_PEER_ADDR",Mode::Delayed)),
    ("tests::reference_peer_product_co_retains_late_termination_after_caller_deadline",Setup::One("CONTROL_DELAYED_PEER_ADDR",Mode::Delayed)),
    ("tests::reference_peer_product_co_retains_negative_late_termination_after_caller_deadline",Setup::One("CONTROL_DELAYED_PEER_ADDR",Mode::Delayed)),
    ("tests::reference_peer_negotiated_window_holds_two_real_requests",Setup::One("PEER_ADDR",Mode::Association)),
    ("tests::reference_peer_cancelled_partial_send_cannot_reuse_its_association",Setup::One("PEER_ADDR",Mode::Association)),
    ("tests::reference_peer_reader_observes_close_while_writer_is_backpressured",Setup::One("PEER_ADDR",Mode::Association)),
    ("tests::reference_peer_two_poll_jobs_overlap_and_survive_reordered_responses",Setup::One("PEER_ADDR",Mode::Association)),
    ("tests::reference_peer_one_poll_keeps_all_chunks_under_a_single_host_attempt",Setup::One("PEER_ADDR",Mode::Association)),
    ("tests::reference_peer_cancelled_poll_does_not_complete_or_block_another_ticket",Setup::One("PEER_ADDR",Mode::Association)),
    ("tests::reference_peer_window_one_expires_queued_poll_without_transmitting_it",Setup::One("PEER_ADDR",Mode::Association)),
    ("tests::reference_peer_report_source_preflight_checks_actual_edition_capabilities",Setup::One("PREFLIGHT_PEER_ADDR",Mode::Report)),
    ("tests::reference_peer_live_rcb_activation_keeps_early_reports_bound",Setup::Activation),
    ("tests::reference_peer_report_stream_applies_changes_after_gi_and_stops_on_cancel",Setup::One("STREAM_PEER_ADDR",Mode::Stream)),
    ("tests::reference_peer_segmented_gi_admits_only_after_the_final_network_fragment",Setup::One("SEGMENT_PEER_ADDR",Mode::Segment)),
    ("tests::reference_peer_segmented_brcb_gi_preserves_entry_identity_across_fragments",Setup::One("SEGMENT_BRCB_PEER_ADDR",Mode::Buffered)),
    ("tests::reference_peer_positive_timed_reservation_does_not_let_a_second_client_take_the_brcb",Setup::TimedReservation),
    ("tests::reference_peer_missing_first_network_gi_segment_never_admits_current",Setup::One("SEGMENT_LOSS_PEER_ADDR",Mode::Segment)),
    ("tests::reference_peer_missing_middle_brcb_gi_segment_never_admits_current",Setup::One("BRCB_MIDDLE_LOSS_ADDR",Mode::Buffered)),
    ("tests::reference_peer_missing_final_brcb_gi_segment_expires_without_current",Setup::One("BRCB_FINAL_LOSS_ADDR",Mode::Buffered)),
    ("tests::reference_peer_real_brcb_buffer_overflow_ends_the_current_source",Setup::One("BRCB_OVERFLOW_PEER_ADDR",Mode::Overflow)),
    ("tests::reference_peer_segmented_change_waits_for_the_final_network_fragment",Setup::One("SEGMENT_STREAM_PEER_ADDR",Mode::SegmentStream)),
    ("tests::reference_peer_segmented_brcb_change_waits_for_the_final_network_fragment",Setup::One("SEGMENT_BRCB_STREAM_PEER_ADDR",Mode::BufferedStream)),
    ("tests::reference_peer_two_rcbs_keep_the_first_source_live_during_the_second_gi",Setup::One("TWO_RCB_PEER_ADDR",Mode::Stream)),
    ("tests::reference_peer_full_report_owner_stays_live_after_both_gi_baselines",Setup::One("OWNER_PEER_ADDR",Mode::Stream)),
    ("tests::reference_peer_rcb_health_reads_both_sources_while_reports_interleave",Setup::One("HEALTH_PEER_ADDR",Mode::Stream)),
    ("tests::reference_peer_silent_half_open_expires_the_rcb_health_read",Setup::One("HEALTH_LOSS_PEER_ADDR",Mode::Stream)),
    ("tests::reference_peer_report_supervisor_connects_only_after_all_host_gi_receipts",Setup::One("READY_PEER_ADDR",Mode::Stream)),
    ("tests::reference_peer_rejected_second_gi_never_publishes_connected",Setup::One("REJECT_PEER_ADDR",Mode::Stream)),
    ("tests::reference_peer_report_startup_deadline_joins_without_connected",Setup::One("TIMEOUT_PEER_ADDR",Mode::Stream)),
    ("tests::reference_peer_mixed_editions_report_preflight_is_isolated",Setup::MixedPreflight),
    ("tests::reference_peer_mixed_editions_have_independent_live_associations",Setup::MixedAssociation),
    ("tests::reference_peer_mixed_editions_have_independent_live_report_streams",Setup::MixedReports),
    ("tests::reference_peer_association_discovery_types_poll_aliases_and_join",Setup::One("PEER_ADDR",Mode::Association)),
    ("tests::reference_peer_combined_parameter_one_business_point_controls_only_the_declared_writer",Setup::One("PARAMETER_PEER_ADDR",Mode::Parameter)),
    ("tests::reference_peer_parameter_write_uses_durable_grant_and_same_poll_association",Setup::One("PARAMETER_PEER_ADDR",Mode::Parameter)),
    ("tests::reference_peer_parameter_write_keeps_report_owner_and_host_ingress_live",Setup::One("PARAMETER_REPORT_PEER_ADDR",Mode::ParameterReports)),
    ("tests::reference_peer_parameter_write_disconnect_after_send_is_unknown",Setup::One("PARAMETER_PEER_ADDR",Mode::Parameter)),
    ("tests::reference_peer_dropped_poll_closes_exact_tcp_owner_without_bypassing_host",Setup::One("PEER_ADDR",Mode::Association)),
    ("tests::reference_peer_per_variable_denial_preserves_other_observations",Setup::One("PEER_ADDR",Mode::Association)),
    ("tests::reference_peer_mismatched_declared_type_never_publishes_ready",Setup::One("PEER_ADDR",Mode::Association)),
    ("tests::reference_peer_output_budget_stays_owned_until_host_disposition",Setup::One("PEER_ADDR",Mode::Association)),
    ("tests::reference_peer_hidden_directory_does_not_override_exact_attribute_evidence",Setup::One("HIDDEN_PEER_ADDR",Mode::Hidden)),
    ("tests::reference_peer_output_budget_includes_device_envelope_strings",Setup::One("PEER_ADDR",Mode::Association)),
    ("tests::reference_peer_report_before_enable_response_keeps_write_correlated",Setup::One("REPORT_PEER_ADDR",Mode::Report)),
    ("tests::reference_peer_duplicate_and_array_members_activate_and_publish_a_precise_gi",Setup::One("ENGINEERING_PEER_ADDR",Mode::Engineering)),
    ("tests::reference_peer_incomplete_array_dataref_is_rejected_before_any_current_sample",Setup::One("ENGINEERING_PEER_ADDR",Mode::DataRef)),
    ("tests::reference_peer_report_pending_budget_precedes_projection_and_connected",Setup::One("READY_PEER_ADDR",Mode::Stream)),
    ("tests::reference_peer_report_global_staging_credit_lives_until_native_owner_stop",Setup::One("READY_PEER_ADDR",Mode::Stream)),
    ("tests::control_peer_tests::reference_peer_four_control_models_accept_our_real_mms_requests",Setup::One("CONTROL_PEER_ADDR",Mode::Control)),
    ("tests::query_tests::independent_peer_isolated_capture_closes_before_polling",Setup::Query),
    ("tests::query_tests::independent_peer_isolated_capture_never_activates_installed_reports",Setup::Query),
    ("tests::query_tests::independent_peer_late_response_cannot_reuse_the_failed_isolated_association",Setup::Query),
    ("tls::tests::retain_signed_fixture_through_native_material_verification",Setup::Material),
    ("tls::tests::independent_openssl_requires_client_identity_and_observes_both_tls_versions",Setup::Tls),
];

/// The binary inventory is checked before selection. No substring or global skip is a verdict.
pub(super) fn verify_drivers(actual: &BTreeSet<String>) -> AnyhowResult<()> {
    let declared = DRIVERS
        .iter()
        .map(|&(name, _)| name.to_owned())
        .collect::<BTreeSet<_>>();
    ensure!(
        declared.len() == DRIVERS.len() && declared == *actual,
        "Unregistered or missing IEC tests: {:?}",
        declared.symmetric_difference(actual).collect::<Vec<_>>()
    );
    Ok(())
}
