//! Registration and teardown must use exactly the same set of label tuples.
use super::NGMetricsHub;
use std::{
    error::Error,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};
use tracing::{subscriber, Event, Level, Subscriber};
use tracing_subscriber::{
    layer::{Context, SubscriberExt},
    Layer,
};

struct Warnings(Arc<AtomicUsize>);

impl<S: Subscriber> Layer<S> for Warnings {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        if *event.metadata().level() == Level::WARN && event.metadata().target().contains("metrics")
        {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[test]
fn unused_controls_and_repeated_retirement_never_remove_absent_series() -> Result<(), Box<dyn Error>>
{
    let hub = NGMetricsHub::new()?;
    let warnings = Arc::new(AtomicUsize::new(0));
    let registry = tracing_subscriber::registry().with(Warnings(Arc::clone(&warnings)));
    let _local = subscriber::set_default(registry);
    let count = || {
        hub.registry()
            .gather()
            .iter()
            .map(|family| family.get_metric().len())
            .sum::<usize>()
    };
    let initial = count();
    let other = hub.register_southward_channel_metrics(20, Arc::from("unrelated"))?;
    let steady = count();
    assert_eq!(steady, initial + 20);
    let mut samples = Vec::new();
    for controlled in [false, true] {
        let old = hub.register_southward_channel_metrics(10, Arc::from("station"))?;
        let current = hub.register_southward_channel_metrics(10, Arc::from("station"))?;
        assert!(Arc::ptr_eq(&old, &current));
        assert_eq!(count(), steady + 20);
        if controlled {
            hub.register_control_channel_metrics(10, Arc::from("station"))?;
            assert_eq!(count(), steady + 20 + 13);
        }
        hub.unregister_control_channel_metrics(10, "station");
        samples.push(warnings.load(Ordering::Relaxed));
        assert_eq!(count(), steady + 20);
        hub.unregister_southward_channel_metrics(10, "station");
        samples.push(warnings.load(Ordering::Relaxed));
        assert_eq!(count(), steady);
        hub.unregister_southward_channel_metrics(10, "station");
        hub.unregister_control_channel_metrics(10, "station");
        let replacement = hub.register_southward_channel_metrics(10, Arc::from("station"))?;
        assert!(!Arc::ptr_eq(&replacement, &old));
        assert_eq!(count(), steady + 20);
        hub.unregister_southward_channel_metrics(10, "station");
        let app = hub.register_northward_app_metrics(17, 18)?;
        assert_eq!(count(), steady + 15);
        hub.unregister_northward_app_metrics(17, 18);
        hub.unregister_northward_app_metrics(17, 18);
        assert_eq!(count(), steady);
        assert!(Arc::ptr_eq(
            &hub.register_southward_channel_metrics(20, Arc::from("unrelated"))?,
            &other
        ));
        drop(app);
        samples.push(warnings.load(Ordering::Relaxed));
    }
    hub.unregister_southward_channel_metrics(20, "unrelated");
    assert_eq!(count(), initial);
    assert_eq!(samples, [0; 6]);
    assert_eq!(warnings.load(Ordering::Relaxed), 0);
    Ok(())
}
