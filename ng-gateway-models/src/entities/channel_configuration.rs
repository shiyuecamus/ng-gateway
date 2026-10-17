//! Durable desired/applied revision fence for one channel.

use crate::domain::configuration::ConfigurationState;
use sea_orm::entity::prelude::*;

/// Maximum UTF-8 byte length of a persisted activation diagnostic.
pub const MAX_ACTIVATION_ERROR_BYTES: usize = 4096;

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
        let desired = self.desired_revision_value()?;
        let applied = self.applied_revision_value()?;
        if applied.is_some_and(|revision| revision > desired) {
            return Err(DbErr::Type(
                "applied configuration revision exceeds desired revision".into(),
            ));
        }
        if matches!(
            self.state,
            ConfigurationState::Active | ConfigurationState::Disabled
        ) && applied != Some(desired)
        {
            return Err(DbErr::Type(
                "active/disabled configuration must apply the desired revision".into(),
            ));
        }
        match (&self.state, &self.last_error) {
            (ConfigurationState::Failed, Some(error))
                if !error.trim().is_empty() && error.len() <= MAX_ACTIVATION_ERROR_BYTES =>
            {
                Ok(())
            }
            (ConfigurationState::Failed, _) => Err(DbErr::Type(
                "failed configuration requires a bounded nonempty diagnostic".into(),
            )),
            (_, None) => Ok(()),
            (_, Some(_)) => Err(DbErr::Type(
                "only failed configuration may carry a diagnostic".into(),
            )),
        }
    }
}

fn positive_revision(value: i64) -> Result<u64, DbErr> {
    u64::try_from(value)
        .ok()
        .filter(|revision| *revision > 0)
        .ok_or_else(|| {
            DbErr::Type("configuration revision must be a positive signed 64-bit integer".into())
        })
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

impl Related<super::channel::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Channel.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
