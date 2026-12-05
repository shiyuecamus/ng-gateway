//! Stable protocol control phase names and grant bits.

use serde::{
    de::value::{Error, StrDeserializer},
    Deserialize, Serialize,
};
use std::{
    fmt::{Display, Formatter, Result as FmtResult},
    str::FromStr,
};

/// Every control phase requires a durable grant before any of its declared side effects.
/// An Action grant covers one fully validated batch; it never authorizes automatic replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ControlSendPhase {
    ParameterWrite,
    Action,
    Select,
    SelectWithValue,
    Operate,
    Cancel,
}

impl Display for ControlSendPhase {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter.write_str(match self {
            Self::ParameterWrite => "parameterWrite",
            Self::Action => "action",
            Self::Select => "select",
            Self::SelectWithValue => "selectWithValue",
            Self::Operate => "operate",
            Self::Cancel => "cancel",
        })
    }
}

impl FromStr for ControlSendPhase {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::deserialize(StrDeserializer::<Self::Err>::new(value))
    }
}

impl ControlSendPhase {
    /// Immutable historical bit: an already granted phase is never granted again.
    pub fn bit(self) -> u8 {
        match self {
            Self::ParameterWrite => 1,
            Self::Action => 2,
            Self::Select => 4,
            Self::SelectWithValue => 8,
            Self::Operate => 16,
            Self::Cancel => 32,
        }
    }
}
