//! Durable desired/applied revision fence for one channel.

use super::configuration_state::ConfigurationState;
use crate::persistence::channel::Entity as ChannelEntity;
use ng_gateway_domain::domain::configuration::{
    ConfigurationState as DomainState, ConfigurationView,
};
use ng_gateway_models::identity::ConfigurationRevision;
use sea_orm::entity::prelude::{
    ActiveModelBehavior, DateTimeUtc, DbErr, DeriveEntityModel, DerivePrimaryKey, DeriveRelation,
    EntityTrait, EnumIter, PrimaryKeyTrait, Related, RelationDef, RelationTrait,
};

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "channel_configuration")]
pub struct Model {
    /// One-to-one identity and cascading reference to `channel.id`.
    #[sea_orm(primary_key, auto_increment = false)]
    pub channel_id: i32,
    /// Positive, monotonic revision of persisted desired configuration.
    pub desired_revision: i64,
    /// Last successfully applied enabled or disabled revision.
    pub applied_revision: Option<i64>,
    /// Activation status of the current desired revision.
    pub state: ConfigurationState,
    /// Failure evidence for Failed, absent for every other state.
    pub last_error: Option<String>,
    /// Time this state was persisted.
    pub updated_at: DateTimeUtc,
}

impl Model {
    /// Convert the checked persisted revision into the runtime generation domain.
    pub fn desired_revision_value(&self) -> Result<u64, DbErr> {
        positive_revision(self.desired_revision)
    }

    /// Convert historical applied evidence without inventing an absent revision.
    pub fn applied_revision_value(&self) -> Result<Option<u64>, DbErr> {
        self.applied_revision.map(positive_revision).transpose()
    }

    /// Reject impossible manually constructed rows before exposing runtime/API state.
    pub fn validate(&self) -> Result<(), DbErr> {
        DomainState::from(self.state)
            .validate_stored(
                self.desired_revision,
                self.applied_revision,
                self.last_error.as_deref(),
            )
            .map_err(|error| DbErr::Type(error.to_string()))
    }
}

fn positive_revision(value: i64) -> Result<u64, DbErr> {
    ConfigurationRevision::try_from(value)
        .map(u64::from)
        .map_err(|error| DbErr::Type(error.to_string()))
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    /// The channel owns this row's lifetime.
    #[sea_orm(
        belongs_to = "super::channel::Entity",
        from = "Column::ChannelId",
        to = "super::channel::Column::Id",
        on_delete = "Cascade"
    )]
    Channel,
}

impl Related<ChannelEntity> for Entity {
    fn to() -> RelationDef {
        Relation::Channel.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}

impl TryFrom<&Model> for ConfigurationView {
    type Error = DbErr;

    fn try_from(model: &Model) -> Result<Self, Self::Error> {
        model.validate()?;
        Ok(Self {
            channel_id: model.channel_id,
            desired_revision: model.desired_revision_value()?.to_string(),
            applied_revision: model
                .applied_revision_value()?
                .map(|value| value.to_string()),
            state: model.state.into(),
            last_error: model.last_error.clone(),
            updated_at: model.updated_at,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use std::error::Error as StdError;

    #[test]
    fn revisions_remain_exact_beyond_javascript_integer_precision() -> Result<(), Box<dyn StdError>>
    {
        let model = Model {
            channel_id: 1,
            desired_revision: i64::MAX,
            applied_revision: Some(i64::MAX),
            state: ConfigurationState::Active,
            last_error: None,
            updated_at: Utc::now(),
        };
        let json = serde_json::to_value(ConfigurationView::try_from(&model)?)?;
        assert_eq!(json["desiredRevision"], i64::MAX.to_string());
        assert_eq!(json["appliedRevision"], i64::MAX.to_string());
        assert_eq!(json["state"], "active");
        Ok(())
    }
}
