//! Read the retained quota alarm catalogue through the installed persistence owner.

use crate::{
    domain::{
        resource_alarm::{
            AppAlarmClock, ArchivedAppAlarmPage, QuotaAlarm, QuotaAlarmAction, QuotaAlarmEvent,
            QuotaAlarmHealth, QuotaAlarmRule, QuotaAlarmRuleEdit, QuotaAlarmScope,
        },
        resource_quota::QuotaAmount,
    },
    error::{NGResult, StorageResult},
    ports::runtime_quotas::QuotaPublicationGrant,
};
use async_trait::async_trait;
use uuid::Uuid;

/// The durable alarm catalogue and audit read model.
#[async_trait]
pub trait QuotaAlarmReader: Send + Sync {
    /// Read the active-first retained alarms for exactly this scope.
    async fn latest(&self, scope: QuotaAlarmScope) -> NGResult<Vec<QuotaAlarm>>;

    /// Read durable application freshness against its live runtime witness.
    async fn app_health(
        &self,
        app_id: i32,
        clock: Option<AppAlarmClock>,
        live: Option<(Uuid, QuotaAmount)>,
    ) -> NGResult<QuotaAlarmHealth>;

    /// Check whether the application still exists before offering alarm actions.
    async fn app_installed(&self, app_id: i32) -> StorageResult<bool>;

    /// Return one fixed-size keyset page of archived application scopes.
    async fn archived_apps(&self, before_app_id: Option<i32>) -> NGResult<ArchivedAppAlarmPage>;

    /// Read the bounded rule set for exactly this scope.
    async fn rules(&self, scope: QuotaAlarmScope) -> NGResult<Vec<QuotaAlarmRule>>;

    /// Read retained events for the requested alarm in this scope.
    async fn events(&self, scope: QuotaAlarmScope, id: Uuid) -> NGResult<Vec<QuotaAlarmEvent>>;

    /// Read recent audited policy edits for the requested rule in this scope.
    async fn rule_events(&self, scope: QuotaAlarmScope, id: i32) -> NGResult<Vec<QuotaAlarmEvent>>;
}

/// Mutate alarm history on the installed pool under the original authorization fence.
#[async_trait]
pub trait QuotaAlarmWriter: Send + Sync {
    /// Acknowledge or silence one current alarm in its original scope.
    async fn administer(
        &self,
        scope: QuotaAlarmScope,
        id: Uuid,
        action: QuotaAlarmAction,
        actor_id: i32,
        grant: &QuotaPublicationGrant,
    ) -> NGResult<QuotaAlarm>;

    /// Replace one rule under its exact revision and durably record the policy change.
    async fn edit_rule(
        &self,
        scope: QuotaAlarmScope,
        edit: QuotaAlarmRuleEdit,
        actor_id: i32,
        grant: &QuotaPublicationGrant,
    ) -> NGResult<QuotaAlarmRule>;
}
