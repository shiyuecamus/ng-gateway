//! Strict context-free configuration decoding; filesystem ownership belongs to input snapshots.
use crate::{
    error::{CodeGenError, CodeGenErrorKind},
    CodeGenConfig,
};
use std::str::FromStr;
/// Hard configuration envelope enforced before YAML parsing and raw allocation.
pub(crate) const MAX_CONFIGURATION_BYTES: usize = 1024 * 1024;
impl FromStr for CodeGenConfig {
    type Err = CodeGenError;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.len() > MAX_CONFIGURATION_BYTES {
            return Err(CodeGenError::new(CodeGenErrorKind::InputLimit(
                "configuration bytes",
            )));
        }
        let options = serde_saphyr::options! {
            duplicate_keys: serde_saphyr::options::DuplicateKeyPolicy::Error,
            merge_keys: serde_saphyr::options::MergeKeyPolicy::Error,
            reject_unsupported_tags: true,
            strict_booleans: true,
            with_snippet: false,
            budget: serde_saphyr::budget! {
                max_reader_input_bytes: Some(MAX_CONFIGURATION_BYTES),
                max_documents: 1,
                max_depth: 32,
                flow_nesting_limit: 32,
                max_events: 65536,
                max_nodes: 32768,
                max_total_scalar_bytes: MAX_CONFIGURATION_BYTES,
                max_anchors: 0,
                max_aliases: 0,
                max_recorded_anchor_events: 0,
                max_recorded_anchor_bytes: 0,
                max_merge_keys: 0,
            },
            alias_limits: serde_saphyr::alias_limits! {
                max_total_replayed_events: 0,
                max_replay_stack_depth: 0,
                max_alias_expansions_per_anchor: 0,
            },
        };
        serde_saphyr::from_str_with_options(text, options).map_err(CodeGenError::from)
    }
}

#[cfg(test)]
mod tests {
    use crate::{error::CodeGenErrorKind, CodeGenConfig};

    #[test]
    fn strict_yaml_rejects_ambiguous_expanding_and_unbounded_inputs(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let valid = "targets: []\nsources: []\n";
        assert!(valid.parse::<CodeGenConfig>().is_ok());
        for input in [
            format!("{valid}targets: []\n"),
            format!("{valid}unknown: true\n"),
            format!("{valid}extra_header: &h '// safe'\npreferred_locale: *h\n"),
            format!("{valid}---\n{valid}"),
            format!("{valid}<<: {{preferred_locale: en}}\n"),
        ] {
            assert!(input.parse::<CodeGenConfig>().is_err(), "{input}");
        }
        let error = "a"
            .repeat(1024 * 1024 + 1)
            .parse::<CodeGenConfig>()
            .err()
            .ok_or("expected configuration byte limit")?;
        assert!(matches!(
            error.kind(),
            CodeGenErrorKind::InputLimit("configuration bytes")
        ));
        let prefix =
            "targets:\n  - type: ids\n    source: ids\n    output_file: ids.rs\n    unexpected:";
        let flow = format!(
            "{prefix} {}0{}\nsources: []\n",
            "[".repeat(40),
            "]".repeat(40)
        );
        let mut block = format!("{prefix}\n");
        for depth in 0..40 {
            block.push_str(&format!("{}-\n", " ".repeat(6 + depth * 2)));
        }
        block.push_str(&format!("{}0\nsources: []\n", " ".repeat(86)));
        for input in [flow, block] {
            let error = input
                .parse::<CodeGenConfig>()
                .err()
                .ok_or("expected original YAML depth guard")?;
            let bounded = match error.kind() {
                CodeGenErrorKind::Configuration(cause) => match cause.as_ref() {
                    serde_saphyr::Error::Budget {
                        breach: serde_saphyr::budget::BudgetBreach::Depth { .. },
                        ..
                    } => true,
                    serde_saphyr::Error::ExternalMessage { source, .. } => {
                        matches!(source.as_ref(),serde_saphyr::localizer::ExternalMessageSource::Parser(error) if matches!(error.kind(),serde_saphyr::granit_parser::ErrorKind::RecursionLimitExceeded))
                    }
                    _ => false,
                },
                _ => false,
            };
            assert!(bounded, "{error}");
        }
        assert!(
            "targets: [{type: ids, source: ids, output_file: ids.rs, unknown: true}]\nsources: []"
                .parse::<CodeGenConfig>()
                .is_err()
        );
        Ok(())
    }
}
