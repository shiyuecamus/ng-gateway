//! Readback and typed startup edits for the exact original workbook limits.

use super::{
    GlobalQuotaKey, GlobalQuotaPatch, GlobalQuotaResource, QuotaAmount, QuotaEffectMode, QuotaUnit,
};
use crate::domain::resource_quota::web_template_transport::WebTemplateQuotaPolicy;
use crate::settings::Settings;
use chrono::{DateTime, Utc};
use ng_gateway_error::{NGError, NGResult};
use ng_gateway_sdk::ui_schema::workbook::TemplateReadLimits;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Each code is both a configured workbook limit and its installed numeric reading.
macro_rules! workbook_policy {
    (@amount $value:expr; usize) => { $value.into() };
    (@amount $value:expr; u64) => { QuotaAmount($value) };
    (@amount $value:expr; u32) => { QuotaAmount(u64::from($value)) };
    ($( $(#[$doc:meta])* $key:ident / $field:ident : $number:ident, $unit:ident, $maximum:expr; )+) => {
        /// Exact configurable leaves of Web's original workbook decoder policy.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
        #[serde(rename_all = "snake_case")]
        pub enum WebTemplateWorkbookQuotaKey {
            $( $(#[$doc])* $key, )+
        }

        impl WebTemplateWorkbookQuotaKey {
            /// Read one scalar directly from the policy installed in the original service.
            pub fn installed(self, limits: &TemplateReadLimits) -> QuotaAmount {
                match self { $(Self::$key => workbook_policy!(@amount limits.$field; $number),)+ }
            }
        }

        impl GlobalQuotaKey for WebTemplateWorkbookQuotaKey {
            type Values = WebTemplateQuotaPolicy;
            const ALL: &'static [Self] = &[$(Self::$key,)+];

            fn as_str(self) -> &'static str {
                match self { $(Self::$key => stringify!($field),)+ }
            }

            fn unit(self) -> QuotaUnit {
                match self { $(Self::$key => QuotaUnit::$unit,)+ }
            }

            fn effect(self) -> QuotaEffectMode {
                QuotaEffectMode::RestartProcess
            }

            fn bounds(self) -> (QuotaAmount, QuotaAmount) {
                let maximum = match self { $(Self::$key => $maximum,)+ };
                (QuotaAmount(1), QuotaAmount(maximum))
            }

            fn configured(self, policy: &Self::Values) -> QuotaAmount {
                self.installed(&policy.template.limits)
            }
        }

        /// Typed edit of only the decoder's existing startup configuration table.
        #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(deny_unknown_fields)]
        pub struct WebTemplateWorkbookQuotaPatch {
            $( $(#[$doc])* pub $field: Option<QuotaAmount>, )+
        }

        impl GlobalQuotaPatch for WebTemplateWorkbookQuotaPatch {
            type Values = WebTemplateQuotaPolicy;
            type Key = WebTemplateWorkbookQuotaKey;
            const TABLE_PATH: &'static [&'static str] = &["web", "template_import", "limits"];
            const RESOURCE: GlobalQuotaResource = GlobalQuotaResource::WebTemplateWorkbook;
            const REQUIRES_PROCESS_RESTART: bool = true;
            // Omitting the whole decoder table uses Web defaults. Within a present
            // table, unspecified fields instead receive SDK defaults.
            const PRESERVE_ABSENT_TABLE_PROFILE: bool = true;

            fn values(settings: &Settings) -> Self::Values {
                settings.into()
            }

            fn defaults() -> Self::Values {
                WebTemplateQuotaPolicy::default()
            }

            fn validate(policy: &Self::Values) -> NGResult<()> {
                policy.validate()
            }

            fn entries(self) -> impl Iterator<Item = (Self::Key, QuotaAmount)> {
                [$(self.$field,)+].into_iter()
                    .zip(Self::Key::ALL.iter().copied())
                    .filter_map(|(value, key)| value.map(|value| (key, value)))
            }

            fn desired(self, mut policy: Self::Values) -> NGResult<Self::Values> {
                for (key, amount) in self.entries() {
                    match key {
                        $(WebTemplateWorkbookQuotaKey::$key => {
                            policy.template.limits.$field = cast::<$number>(amount)?;
                        })+
                    }
                }
                policy.validate()?;
                Ok(policy)
            }
        }
    }
}

fn cast<T: TryFrom<u64>>(amount: QuotaAmount) -> NGResult<T> {
    T::try_from(amount.0).map_err(|_| {
        NGError::ConfigurationError("Workbook limit exceeds the original field range".into())
    })
}

const I64_MAX: u64 = i64::MAX as u64;
const USIZE_MAX: u64 = if (usize::MAX as u64) <= I64_MAX {
    usize::MAX as u64
} else {
    I64_MAX
};

workbook_policy! {
    /// Complete encoded workbook length.
    MaxFileBytes / max_file_bytes: usize, Bytes, USIZE_MAX;
    /// Unique central-directory entries.
    MaxEntries / max_entries: usize, Count, USIZE_MAX;
    /// Combined expanded bytes across all archive entries.
    MaxExpandedBytes / max_expanded_bytes: u64, Bytes, I64_MAX;
    /// Expanded bytes for a single original archive entry.
    MaxEntryBytes / max_entry_bytes: u64, Bytes, I64_MAX;
    /// Ceiling on the rounded-up expanded to compressed ratio.
    MaxCompressionRatio / max_compression_ratio: u64, Ratio, I64_MAX;
    /// Original workbook sheet metadata records.
    MaxSheets / max_sheets: usize, Count, USIZE_MAX;
    /// Maximum absolute worksheet row coordinate.
    MaxRows / max_rows: u32, Count, 1_048_576;
    /// Maximum absolute worksheet column coordinate.
    MaxColumns / max_columns: u32, Count, 16_384;
    /// Visited and dense-cell bounds.
    MaxCells / max_cells: usize, Count, USIZE_MAX;
    /// Maximum decoded representation of one cell.
    MaxCellBytes / max_cell_bytes: usize, Bytes, USIZE_MAX;
    /// Original decoded cell data allowance for the worksheet range.
    MaxCellDataBytes / max_cell_data_bytes: usize, Bytes, USIZE_MAX;
    /// Original decoded row mapping data allowance.
    MaxMappedBytes / max_mapped_bytes: usize, Bytes, USIZE_MAX;
    /// Original conservative validation work allowance.
    MaxValidationWork / max_validation_work: usize, Count, USIZE_MAX;
    /// Retained diagnostics count before truncation.
    MaxErrors / max_errors: usize, Count, USIZE_MAX;
    /// Maximum retained field diagnostic backing.
    MaxErrorBytes / max_error_bytes: usize, Bytes, USIZE_MAX;
    /// Original shared string records.
    MaxSharedStrings / max_shared_strings: usize, Count, USIZE_MAX;
    /// Expanded shared string XML bytes.
    MaxSharedStringBytes / max_shared_string_bytes: u64, Bytes, I64_MAX;
    /// Original style and format records.
    MaxStyles / max_styles: usize, Count, USIZE_MAX;
    /// Expanded style XML bytes.
    MaxStyleBytes / max_style_bytes: u64, Bytes, I64_MAX;
    /// Original XML element count across parts.
    MaxXmlNodes / max_xml_nodes: usize, Count, USIZE_MAX;
    /// Original XML nesting depth.
    MaxXmlDepth / max_xml_depth: usize, Depth, USIZE_MAX;
    /// Maximum original checked XML token bytes.
    MaxXmlTokenBytes / max_xml_token_bytes: usize, Bytes, USIZE_MAX;
}

/// Number of fixed original workbook capability fields.
pub const WEB_TEMPLATE_WORKBOOK_FIELDS: usize = WebTemplateWorkbookQuotaKey::ALL.len();

/// An exact installed decoder limit, with a stable typed field key.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledWorkbookLimit {
    /// Original policy field.
    pub key: WebTemplateWorkbookQuotaKey,
    /// Value installed in the decoder.
    pub limit: QuotaAmount,
}

/// Observations of the original workbook decoder reached through the Web template owner.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebTemplateWorkbookQuotaSnapshot {
    /// Actual shared producer identity.
    pub owner_id: Uuid,
    /// One immutable policy revision for the original service.
    pub policy_revision: QuotaAmount,
    /// UTC time of this sample.
    pub sampled_at: DateTime<Utc>,
    /// Whether the original Web owner still admits jobs.
    pub accepting: bool,
    /// All original numeric limits read from the Web service.
    pub limits: [InstalledWorkbookLimit; WEB_TEMPLATE_WORKBOOK_FIELDS],
    /// Complete file bytes of the largest admitted upload.
    pub peak_uploaded_bytes: QuotaAmount,
    /// Largest absolute data-row position among successfully parsed workbooks.
    pub peak_parsed_data_row: Option<QuotaAmount>,
    /// Number of completed successful workbook parse operations.
    pub parsed_workbooks: QuotaAmount,
    /// Original transport encoded-input cap refusals.
    pub refused_upload_bytes: QuotaAmount,
    /// Completed decoder operations refused by the original workbook resource envelope.
    pub refused_workbook_resources: QuotaAmount,
}

impl WebTemplateWorkbookQuotaSnapshot {
    /// Read an installed bound by its stable position in the complete original catalog.
    pub fn installed(&self, key: WebTemplateWorkbookQuotaKey) -> QuotaAmount {
        self.limits[key as usize].limit
    }

    /// Reconcile the whole installed decoder table before acknowledging the original change.
    pub fn has_policy(&self, policy: &WebTemplateQuotaPolicy) -> bool {
        self.limits
            .iter()
            .all(|field| field.limit == field.key.configured(policy))
    }
}
