//! SQLite representation of engineering authority verification.

use control::ControlVerificationState as ControlControlVerificationState;
use ng_gateway_domain::domain::control;
use sea_orm::{sea_query::StringLen, DeriveActiveEnum, EnumIter};

/// The enum name also identifies this field in SeaORM's native decode error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter, DeriveActiveEnum)]
#[sea_orm(rs_type = "String", db_type = "String(StringLen::N(16))")]
pub(crate) enum ControlVerificationState {
    #[sea_orm(string_value = "unverified")]
    Unverified,
    #[sea_orm(string_value = "verified")]
    Verified,
}

impl From<ControlVerificationState> for ControlControlVerificationState {
    fn from(state: ControlVerificationState) -> Self {
        match state {
            ControlVerificationState::Unverified => Self::Unverified,
            ControlVerificationState::Verified => Self::Verified,
        }
    }
}
