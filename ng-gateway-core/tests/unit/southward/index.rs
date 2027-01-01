//! The installed action index must preserve publication order and reject ambiguous commands.
use super::{ActionLookup, ChannelGate, DeviceActions, RuntimeIndex};
use ng_gateway_domain::error::NGError;
use ng_gateway_models::{control::method::ActionTarget, identity::DeviceId};
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::southward::{RuntimeAction, RuntimeParameter};
use std::{
    error::Error,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

#[derive(Debug)]
struct Action(i32, &'static str);

impl RuntimeAction for Action {
    fn target(&self) -> &ActionTarget {
        &ActionTarget::Parameters
    }
    fn id(&self) -> i32 {
        self.0
    }
    fn name(&self) -> &str {
        self.1
    }
    fn device_id(&self) -> i32 {
        4
    }
    fn command(&self) -> &str {
        self.1
    }
    fn input_parameters(&self) -> &[Arc<dyn RuntimeParameter>] {
        &[]
    }
}

#[test]
fn command_collision_is_local_to_its_key_and_index_credit_retires() -> Result<(), Box<dyn Error>> {
    let index = RuntimeIndex::default();
    let budget = ByteBudget::try_new(ByteBudget::control_bytes()? + 1024)?;
    let original = budget.used_bytes();
    let device = DeviceId::try_from(4)?;
    let entries: Vec<Arc<dyn RuntimeAction>> = vec![
        Arc::new(Action(7, "start")),
        Arc::new(Action(11, "stop")),
        Arc::new(Action(5, "reset")),
        Arc::new(Action(3, "start")),
    ];
    let known = Arc::clone(&entries[1]);
    index
        .device_actions
        .insert(4, DeviceActions::new(entries, &budget)?);
    assert!(budget.used_bytes() > original);
    let published = index.get_device_actions(4);
    assert_eq!(
        published.iter().map(|a| a.id()).collect::<Vec<_>>(),
        [7, 11, 5, 3]
    );
    let found = index.control_action(device, ActionLookup::Command("stop"))?;
    assert!(Arc::ptr_eq(&found, &known));
    assert_eq!(
        index
            .control_action(device, ActionLookup::Id(7.try_into()?))?
            .id(),
        7
    );
    for key in ["start", "absent"] {
        assert!(matches!(
            index.control_action(device, ActionLookup::Command(key)),
            Err(NGError::ControlTargetRejected(_))
        ));
    }
    let next = vec![Arc::new(Action(19, "start")) as Arc<dyn RuntimeAction>];
    index
        .device_actions
        .insert(4, DeviceActions::new(next, &budget)?);
    assert!(index
        .control_action(device, ActionLookup::Command("stop"))
        .is_err());
    assert_eq!(
        index
            .control_action(device, ActionLookup::Command("start"))?
            .id(),
        19
    );
    assert_eq!(published[0].id(), 7);
    index.clear();
    assert_eq!(budget.used_bytes(), original);
    assert!(index
        .control_action(device, ActionLookup::Id(19.try_into()?))
        .is_err());
    Ok(())
}

#[tokio::test]
async fn channel_gate_survives_a_queued_owner_and_retires_at_the_last_release(
) -> Result<(), Box<dyn Error>> {
    let index = RuntimeIndex::default();
    let key = 371;
    let gate = index.channel_gate(key);
    let original = Arc::downgrade(&gate);
    let reader = Arc::clone(&gate).read_owned().await;
    let mut writer = Box::pin(gate.write_owned());
    assert!(futures::poll!(&mut writer).is_pending());
    let other = index.channel_gate(key);
    assert!(original.ptr_eq(&Arc::downgrade(&other)));
    assert!(
        other.try_read().is_err(),
        "a second gate bypassed the queued writer"
    );
    drop(other);
    drop(reader);
    let active = writer.await;
    let contender = index.channel_gate(key);
    assert!(original.ptr_eq(&Arc::downgrade(&contender)));
    assert!(contender.try_write().is_err());
    let mut cancelled = Box::pin(contender.read_owned());
    assert!(futures::poll!(&mut cancelled).is_pending());
    drop(cancelled);
    drop(active);
    assert_eq!(
        original.strong_count(),
        0,
        "the last idle channel gate was retained"
    );
    assert!(index.channel_gates.is_empty());
    let next = index.channel_gate(key);
    assert!(!original.ptr_eq(&Arc::downgrade(&next)));
    assert!(next.try_write().is_ok());
    Ok(())
}

#[test]
fn distinct_historical_channel_numbers_cannot_accumulate_permits() {
    let index = RuntimeIndex::default();
    let mut counts = Vec::new();
    for block in 0..10 {
        let mut retained = 0;
        for id in 1..=1000 {
            let gate = index.channel_gate(block * 1000 + id);
            let observed = Arc::downgrade(&gate);
            let permit = gate.try_write_owned().expect("unused fresh gate");
            drop(permit);
            retained += usize::from(observed.strong_count() != 0);
        }
        counts.push((index.channel_gates.len(), retained));
    }
    assert_eq!(counts, [(0, 0); 10]);
}

/// Stop the retiring owner's cleanup at the map shard after the last Arc
/// was released, then install the next identity before unlocking the shard.
#[test]
fn an_old_gate_finalizer_cannot_remove_a_successor() -> Result<(), Box<dyn Error>> {
    let index = RuntimeIndex::default();
    let gate = index.channel_gate(91);
    let mut slot = index.channel_gates.get_mut(&91).ok_or("missing gate")?;
    let release = thread::spawn(move || drop(gate));
    let deadline = Instant::now() + Duration::from_secs(3);
    while slot.strong_count() != 0 && Instant::now() < deadline {
        thread::yield_now();
    }
    if slot.strong_count() != 0 {
        drop(slot);
        release.join().map_err(|_| "release panicked")?;
        return Err("the last owner never reached retirement".into());
    }
    let replacement = ChannelGate::create(91, &index.channel_gates);
    *slot = Arc::downgrade(&replacement);
    drop(slot);
    release.join().map_err(|_| "release panicked")?;
    assert!(Arc::ptr_eq(&replacement, &index.channel_gate(91)));
    drop(replacement);
    assert!(index.channel_gates.is_empty());
    Ok(())
}
