//! Reconcile a durable quota intent with the actual source and startup owner.

use ng_gateway_common::settings::resource_quotas::{
    QuotaFileWriter, SOURCE_OBSERVATION_RESERVATION_BYTES,
};
use ng_gateway_domain::{
    domain::resource_quota::{GlobalQuotaPatch, QuotaChangePhase, QuotaPolicyWitness},
    error::{NGError, NGResult},
    lifecycle::StartupContext,
    ports::quota_journal::{QuotaChanges, QuotaIntent, QuotaIntentFamily, QuotaSelection},
    settings::Settings,
};
use ng_gateway_runtime::admission::ByteBudget;
use tokio::task;

/// At startup, only confirm the already loaded policy. No new file edit or live publication
/// may substitute for the original intent and actual boot owner.
pub(crate) async fn reconcile<P: QuotaIntentFamily>(
    changes: &QuotaChanges,
    settings: &Settings,
    budget: &ByteBudget,
    context: &StartupContext,
    confirm: impl FnOnce(&P::Values) -> NGResult<Option<QuotaPolicyWitness>>,
) -> NGResult<()> {
    context.check()?;
    let Some(mut change) = changes.read::<P>(QuotaSelection::Unresolved).await? else {
        return Ok(());
    };
    context.check()?;
    let credit = budget
        .reserve(SOURCE_OBSERVATION_RESERVATION_BYTES)
        .ok_or(NGError::DataAdmission)?;
    let settings = settings.clone();
    let intent = change.intent.clone();
    let result = task::spawn_blocking(move || {
        // Startup runs at most one journal reconciliation at a time and joins it
        // before activation proceeds. File and parse backing retire with this credit.
        let _credit = credit;
        compare_source(&settings, &intent)
    })
    .await
    .map_err(NGError::JoinError)??;
    context.check()?;
    match result {
        BootSource::Changed => {
            // A different source, or an intent that never replaced it, cannot
            // run under a new incarnation's authority.
            change
                .advance(QuotaChangePhase::SourceConflict, None)
                .await?;
        }
        BootSource::Confirmed(_writer) => {
            let Some(readback) = confirm(&change.intent.desired)? else {
                // A matching after-image still needs a real running witness.
                return Err(NGError::ServiceUnavailable);
            };
            context.check()?;
            if change.receipt().phase != QuotaChangePhase::DesiredCommitted {
                change
                    .advance(QuotaChangePhase::DesiredCommitted, None)
                    .await?;
            }
            context.check()?;
            change
                .advance(QuotaChangePhase::Applied, Some(readback))
                .await?;
        }
    }
    Ok(())
}

enum BootSource {
    Changed,
    Confirmed(QuotaFileWriter),
}

fn compare_source<P: GlobalQuotaPatch>(
    settings: &Settings,
    intent: &QuotaIntent<P>,
) -> NGResult<BootSource> {
    let writer = QuotaFileWriter::open(settings)?;
    if writer.source_id() != intent.source_id
        || writer.source_hash()?.as_deref() != Some(intent.source_after.as_str())
        || writer.confirm_persisted::<P>(&intent.source_after)? != intent.desired
    {
        return Ok(BootSource::Changed);
    }
    Ok(BootSource::Confirmed(writer))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::northward::bus::NorthwardEventsBus;
    use ng_gateway_common::metrics::{channel::bounded, NGMetricsHub};
    use ng_gateway_domain::{
        domain::resource_quota::{
            northward_events::NorthwardEventsQuotaPatch, QuotaAmount, QuotaEdit,
        },
        lifecycle::installation::DatabaseOpen,
        settings::Sqlite,
    };
    use ng_gateway_repository::installation::SqliteRepository;
    use std::{
        error::Error,
        fs,
        time::{Duration, Instant},
    };
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    #[tokio::test]
    async fn boot_reads_exact_committed_event_policy_or_closes_uncommitted_intent(
    ) -> Result<(), Box<dyn Error>> {
        for replaced in [false, true] {
            let temporary = tempfile::tempdir()?;
            let path = temporary.path().join("gateway.toml");
            let old = "[general.northward]\nevents_max_pending = 64\nevents_max_in_flight = 4\n";
            fs::write(&path, old)?;
            let db_path = temporary.path().join("boot.sqlite");
            let database = Sqlite {
                path: db_path.to_str().ok_or("invalid fixture path")?.into(),
                max_read_connections: 1,
                ..Sqlite::default()
            };
            let original_database = ByteBudget::try_new(16 * 1024 * 1024)?;
            let repository = SqliteRepository::open(
                &database,
                original_database.clone().into(),
                DatabaseOpen::InitializeEmpty([0x51; 32].into()),
            )
            .await?;
            let changes = repository.quota_changes();
            let original_settings = Settings::new(path.to_string_lossy().into_owned())?;
            let metrics = NGMetricsHub::new()?;
            let (sender, original_receiver) = bounded(&metrics, "old-event-boot-owner", 2)?;
            let original = NorthwardEventsBus::new(sender, &original_settings.general.northward)?;
            let initial = original.quota_snapshot();
            let writer = QuotaFileWriter::open(&original_settings)?;
            let source = writer.source_hash()?;
            let patch = NorthwardEventsQuotaPatch {
                events_max_pending: Some(QuotaAmount(16)),
                ..Default::default()
            };
            let prepared = writer.prepare(source.as_deref(), patch)?;
            let intent = QuotaIntent {
                source_id: prepared.source_id(),
                source_after: prepared.after_hash().into(),
                edit: QuotaEdit {
                    expected_source_hash: source,
                    expected_owner_id: initial.owner_id,
                    expected_policy_revision: initial.policy_revision,
                    patch,
                },
                previous: prepared.current(),
                desired: prepared.desired(),
            };
            let id = changes
                .prepare(1, Uuid::new_v4(), intent)
                .await?
                .receipt()
                .operation_id;
            if replaced {
                drop(prepared.persist(|| Ok(()))?);
            } else {
                drop(prepared);
            }
            drop(original);
            drop(original_receiver);
            repository.close().await?;
            let repository = SqliteRepository::open(
                &database,
                original_database.into(),
                DatabaseOpen::Run([0x52; 32].into()),
            )
            .await?;
            let changes = repository.quota_changes();
            let settings = Settings::new(path.to_string_lossy().into_owned())?;
            let (sender, _receiver) = bounded(&metrics, "new-event-boot-owner", 2)?;
            let bus = NorthwardEventsBus::new(sender, &settings.general.northward)?;
            let owner = bus.quota_snapshot();
            let budget = ByteBudget::try_new(2 * SOURCE_OBSERVATION_RESERVATION_BYTES)?;
            let initial_credit = budget.used_bytes();
            let context = StartupContext {
                deadline: Instant::now() + Duration::from_secs(5),
                cancellation: CancellationToken::new().into(),
            };
            reconcile::<NorthwardEventsQuotaPatch>(
                &changes,
                &settings,
                &budget,
                &context,
                |policy| {
                    let live = bus.quota_snapshot();
                    Ok(
                        (live.accepting && live.has_policy(policy)).then_some(QuotaPolicyWitness {
                            owner_id: live.owner_id,
                            policy_revision: live.policy_revision,
                        }),
                    )
                },
            )
            .await?;
            assert_eq!(budget.used_bytes(), initial_credit);
            let readback = changes
                .read::<NorthwardEventsQuotaPatch>(QuotaSelection::Operation(id))
                .await?
                .ok_or("Missing original journal entry")?;
            if replaced {
                assert_eq!(owner.pending.limit, QuotaAmount(16));
                assert_eq!(readback.receipt().phase, QuotaChangePhase::Applied);
                let witness = readback
                    .receipt()
                    .applied
                    .ok_or("Missing boot owner witness")?;
                assert_eq!(witness.owner_id, owner.owner_id);
                assert_ne!(witness.owner_id, initial.owner_id);
                assert_eq!(witness.policy_revision, owner.policy_revision);
                assert_eq!(fs::read_to_string(&path)?, old.replace("= 64", "= 16"));
            } else {
                assert_eq!(owner.pending.limit, QuotaAmount(64));
                assert_eq!(readback.receipt().phase, QuotaChangePhase::SourceConflict);
                assert!(readback.receipt().applied.is_none());
                assert_eq!(fs::read_to_string(&path)?, old);
            }
            repository.close().await?;
        }
        Ok(())
    }
}
