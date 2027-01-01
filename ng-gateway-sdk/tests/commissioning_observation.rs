//! A passive window is loss-aware even when the final page never fits the wire.
use ng_gateway_models::commissioning::{Entry, EntryKind};
use ng_gateway_sdk::{
    admission::ByteBudget,
    cancellation::Authority,
    error::{DriverError, DriverResult},
    ffi::wire,
    installation::InstallationRoot,
    southward::commissioning::{
        observation::{Fact, Tap},
        Command, Context, Limits, ObservationScope,
    },
};
use serde_json::json;
use std::{
    cell::Cell,
    error::Error,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

fn context(bytes: usize) -> Result<Context, Box<dyn Error>> {
    let budget = ByteBudget::try_new(1024 * 1024)?;
    Ok(Context {
        generation: 1,
        revocations: None,
        deadline: Instant::now() + Duration::from_secs(3),
        cancel: Authority::new(budget.clone())?,
        installation: InstallationRoot::new(Path::new("/"), &budget)?,
        budget,
        response_bytes: bytes,
    })
}

fn scope() -> ObservationScope {
    ObservationScope {
        channel_id: 1,
        revision: 1,
        device: None,
        duration_ms: 30000,
        limits: Limits {
            items: 100,
            page: 10,
            bytes: 65536,
            work: 64,
        },
    }
}

fn entry(n: u32) -> Entry {
    Entry {
        native_id: n.to_string(),
        parent: String::new(),
        label: "x".repeat(402),
        purpose: EntryKind::Point,
        key: None,
        data_type: None,
        unit: None,
        readable: true,
        writable: false,
        configuration: json!({"ioa":n,"typeId":1}),
        sample: None,
        unavailable: None,
    }
}

#[tokio::test]
async fn unsendable_single_row_marks_the_final_window_incomplete() -> Result<(), Box<dyn Error>> {
    let tap = Arc::new(Tap::default());
    let window = tap.prepare(scope())?;
    let ctx = context(256)?;
    tap.offer(
        |_| panic!("unopened window inspected a production observation"),
        entry,
    );
    let _opening = window.execute(Command::Open, ctx.clone()).await?;
    tap.offer(|_| Ok(Some((600, 1))), entry);
    let next = window.execute(Command::Next, ctx.clone()).await?;
    assert!(next.entries.is_empty());
    assert_eq!(next.coverage.gaps, 1);
    let _encoded = wire::bounded_json(&ctx.budget, 256, &next)?;
    let result = window.execute(Command::Stop, ctx.clone()).await?;
    assert!(!result.coverage.complete);
    assert_eq!(result.coverage.gaps, 1);
    assert_eq!(result.coverage.last.as_deref(), Some("1"));
    let _terminal = wire::bounded_json(&ctx.budget, 256, &result)?;
    tap.offer(|_| panic!("window advanced after Stop"), entry);
    let _closed = window.execute(Command::Close, ctx).await?;
    Ok(())
}

#[tokio::test]
async fn a_full_page_leaves_the_next_record_and_its_credit_for_the_same_window(
) -> Result<(), Box<dyn Error>> {
    let tap = Arc::new(Tap::default());
    let window = tap.prepare(scope())?;
    let ctx = context(1024)?;
    let initial = ctx.budget.used_bytes();
    window.execute(Command::Open, ctx.clone()).await?;
    for n in 1..=2 {
        tap.offer(|_| Ok(Some((600, n))), entry);
    }
    let first = window.execute(Command::Stop, ctx.clone()).await?;
    assert!(!tap.enabled());
    assert!(first.more && !first.coverage.complete);
    assert_eq!(first.entries, [entry(1)]);
    assert!(ctx.budget.used_bytes() > initial);
    let second = window.execute(Command::Next, ctx.clone()).await?;
    assert_eq!(second.entries, [entry(2)]);
    assert!(!second.more && second.coverage.complete);
    assert_eq!(second.coverage.gaps, 0);
    window.execute(Command::Close, ctx.clone()).await?;
    assert_eq!(ctx.budget.used_bytes(), initial);
    Ok(())
}

/// Even when admission fails partway through a live frame, the receiver
/// retains the accepted prefix, reports explicit gaps, and drains every lease.
#[tokio::test]
async fn a_full_single_row_window_only_loses_matching_facts() -> Result<(), Box<dyn Error>> {
    let mut plan = scope();
    plan.limits.items = 1;
    plan.device = Some("unit-7".into());
    let ctx = context(4096)?;
    let tap = Arc::new(Tap::default());
    let baseline = ctx.budget.used_bytes();
    for (same_device, expected_gaps) in [(false, 0), (true, 1)] {
        let session = tap.prepare(plan.clone())?;
        session.execute(Command::Open, ctx.clone()).await?;
        tap.offer(|_| Ok(Some((600, 1))), entry);
        let first = ctx.budget.used_bytes();
        assert!(first > baseline);
        let source = if same_device { "unit-7" } else { "unit-8" };
        tap.offer(
            |scope| Ok((scope.device.as_deref() == Some(source)).then_some((600, 2))),
            |_| panic!("refused or filtered payload copied"),
        );
        assert_eq!(ctx.budget.used_bytes(), first);
        let page = session.execute(Command::Stop, ctx.clone()).await?;
        assert_eq!(page.coverage.gaps, expected_gaps);
        assert_eq!(page.coverage.complete, expected_gaps == 0);
        assert_eq!(page.entries, [entry(1)]);
        assert_eq!(page.coverage.last.as_deref(), Some("1"));
        session.execute(Command::Close, ctx.clone()).await?;
        assert_eq!(ctx.budget.used_bytes(), baseline);
    }
    Ok(())
}

#[tokio::test]
async fn scoped_batch_never_copies_filtered_or_refused_rows() -> Result<(), Box<dyn Error>> {
    let tap = Arc::new(Tap::default());
    let mut target = scope();
    target.device = Some("unit-7".into());
    target.limits.items = 3;
    target.limits.page = 2;
    let ctx = context(4096)?;
    let window = tap.prepare(target)?;
    let initial = ctx.budget.used_bytes();
    tap.offer_batch([1], |_, _| panic!("Unopened batch selected data"), entry);
    window.execute(Command::Open, ctx.clone()).await?;
    let copied = Cell::new(0);
    tap.offer_batch(
        [1, 2, 3, 4, 5, 6, 7],
        |scope, n| {
            if scope.device.as_deref() != Some("unit-7") {
                return Err(DriverError::ServiceUnavailable);
            }
            match n {
                2 => Ok(None),
                3 => Err(DriverError::DataAdmission),
                4 => Ok(Some((usize::MAX, n))),
                _ => Ok(Some((600, n))),
            }
        },
        |n| {
            copied.set(copied.get() + 1);
            entry(n)
        },
    );
    assert_eq!(copied.get(), 3);
    let first = window.execute(Command::Stop, ctx.clone()).await?;
    assert!(first.more && !first.coverage.complete);
    assert_eq!(first.entries, [entry(1), entry(5)]);
    let held = ctx.budget.used_bytes();
    let end = window.execute(Command::Next, ctx.clone()).await?;
    assert_eq!(end.entries, [entry(6)]);
    assert_eq!(end.coverage.gaps, 3);
    assert_eq!(end.coverage.last.as_deref(), Some("3"));
    assert!(!end.coverage.complete && !end.more);
    assert!(ctx.budget.used_bytes() < held);
    tap.offer_batch([8], |_, _| panic!("Detached batch touched the wire"), entry);
    window.execute(Command::Close, ctx.clone()).await?;
    assert_eq!(ctx.budget.used_bytes(), initial);
    Ok(())
}

#[tokio::test]
async fn batched_credit_is_exact_per_fact_across_pages_and_a_one_byte_refusal(
) -> Result<(), Box<dyn Error>> {
    let ctx = context(1024)?;
    let initial = ctx.budget.used_bytes();
    let tap = Arc::new(Tap::default());
    let reference = tap.prepare(scope())?;
    reference.execute(Command::Open, ctx.clone()).await?;
    tap.offer(|_| Ok(Some((600, 1))), entry);
    let cost = ctx.budget.used_bytes() - initial;
    reference.execute(Command::Close, ctx.clone()).await?;
    assert_eq!(ctx.budget.used_bytes(), initial);
    for short in [0usize, 1] {
        let mut target = scope();
        target.limits.bytes = u32::try_from(8 * cost - short)?;
        let reader = tap.prepare(target)?;
        reader.execute(Command::Open, ctx.clone()).await?;
        tap.offer_batch(1..=8, |_, n| Ok(Some((600, n))), entry);
        let expected = 8 - short;
        assert_eq!(ctx.budget.used_bytes() - initial, expected * cost);
        for i in 0..expected {
            let page = reader
                .execute(
                    if i == 0 { Command::Stop } else { Command::Next },
                    ctx.clone(),
                )
                .await?;
            assert_eq!(page.entries, [entry((i + 1) as u32)]);
            assert_eq!(page.coverage.gaps, short as u32);
            assert_eq!(page.more, i + 1 < expected);
            assert_eq!(page.coverage.complete, i + 1 == expected && short == 0);
            assert_eq!(ctx.budget.used_bytes() - initial, (expected - i) * cost);
        }
        reader.execute(Command::Close, ctx.clone()).await?;
        assert_eq!(ctx.budget.used_bytes(), initial);
    }
    Ok(())
}

#[tokio::test]
async fn quote_work_and_unused_slots_are_bounded_per_frame() -> Result<(), Box<dyn Error>> {
    let ctx = context(4096)?;
    let initial = ctx.budget.used_bytes();
    let tap = Arc::new(Tap::default());
    let mut selection = scope();
    selection.limits.work = 3;
    let reader = tap.prepare(selection)?;
    reader.execute(Command::Open, ctx.clone()).await?;
    let calls = Cell::new(0);
    tap.offer_batch(
        1..,
        |_, n| {
            calls.set(calls.get() + 1);
            Ok((n != 2).then_some((600, n)))
        },
        entry,
    );
    assert_eq!(calls.get(), 3);
    let page = reader.execute(Command::Stop, ctx.clone()).await?;
    assert_eq!(page.entries, [entry(1), entry(3)]);
    assert_eq!(page.coverage.gaps, 1);
    assert!(!page.coverage.complete);
    drop(reader);
    assert_eq!(ctx.budget.used_bytes(), initial);
    Ok(())
}

#[tokio::test]
async fn a_scoped_frame_checks_the_window_before_decoding_and_charges_only_admitted_facts(
) -> Result<(), Box<dyn Error>> {
    #[derive(Clone, Copy)]
    struct Signal(u32);
    impl Fact for Signal {
        fn entry(self) -> DriverResult<Entry> {
            Ok(entry(self.0))
        }
    }
    let mut scope = scope();
    scope.device = Some("100".into());
    scope.limits.items = 2;
    scope.limits.page = 2;
    let tap = Arc::new(Tap::<Signal>::default());
    let reader = tap.prepare(scope)?;
    let ctx = context(4096)?;
    let budget = ctx.budget.used_bytes();
    let prior = Instant::now() - Duration::from_secs(1);
    reader.execute(Command::Open, ctx.clone()).await?;
    tap.offer_frame::<[u32; 1]>(prior, |_| panic!("old frame reached a new window"), Signal);
    tap.offer_frame::<[u32; 1]>(
        Instant::now(),
        |s| {
            assert_eq!(s.device.as_deref(), Some("100"));
            Ok(None)
        },
        |_| panic!("foreign frame built a fact"),
    );
    tap.offer_frame::<[u32; 20]>(
        Instant::now(),
        |_| Err(DriverError::DataAdmission),
        |_| panic!("rejected frame built a fact"),
    );
    assert_eq!(ctx.budget.used_bytes(), budget);
    tap.offer_frame(
        Instant::now(),
        |_| Ok(Some([2, 3, 4])),
        |v| {
            assert!(v < 4, "queue overflow must not build a fact");
            Signal(v)
        },
    );
    assert!(ctx.budget.used_bytes() > budget);
    let sealed = reader.execute(Command::Stop, ctx.clone()).await?;
    assert_eq!(sealed.entries, [entry(2), entry(3)]);
    assert_eq!(sealed.coverage.gaps, 2);
    assert_eq!(sealed.coverage.last.as_deref(), Some("2"));
    assert!(!sealed.coverage.complete);
    reader.execute(Command::Close, ctx.clone()).await?;
    assert_eq!(ctx.budget.used_bytes(), budget);
    Ok(())
}

/// The timed interval covers only producer admission. The comparison still
/// drains every entry and checks byte ownership, order, and the final seal.
#[tokio::test]
async fn single_and_grouped_admission_conserve_the_same_thousand_facts(
) -> Result<(), Box<dyn Error>> {
    struct Sample(u32);
    impl Fact for Sample {
        fn entry(self) -> DriverResult<Entry> {
            Ok(entry(self.0))
        }
    }
    let mut plan = scope();
    plan.limits = Limits {
        page: 1000,
        items: 1000,
        bytes: 1024 * 1024,
        work: 1000,
    };
    let tap = Arc::new(Tap::default());
    let ctx = context(1024 * 1024)?;
    let initial = ctx.budget.used_bytes();
    let mut timings = [Vec::new(), Vec::new()];
    let mut retained = None;
    for pair in 0..25 {
        for mode in [pair % 2, 1 - pair % 2] {
            let reader = tap.prepare(plan.clone())?;
            reader.execute(Command::Open, ctx.clone()).await?;
            let start = Instant::now();
            if mode == 0 {
                for n in 0..1000 {
                    tap.offer(|_| Ok(Some((600, n))), Sample);
                }
            } else {
                for prefix in [0, 250, 500, 750] {
                    tap.offer_batch(prefix..prefix + 250, |_, n| Ok(Some((600, n))), Sample);
                }
            }
            let ns = start.elapsed().as_nanos();
            if pair >= 5 {
                timings[mode].push(ns);
            }
            let bytes = ctx.budget.used_bytes() - initial;
            assert_eq!(bytes, *retained.get_or_insert(bytes));
            let page = reader.execute(Command::Stop, ctx.clone()).await?;
            assert!(page.coverage.complete && !page.more);
            assert_eq!(page.coverage.last.as_deref(), Some("1000"));
            assert_eq!(page.coverage.gaps, 0);
            assert_eq!(page.entries.len(), 1000);
            for (n, record) in page.entries.iter().enumerate() {
                assert_eq!(record.native_id, n.to_string());
            }
            reader.execute(Command::Close, ctx.clone()).await?;
            assert_eq!(ctx.budget.used_bytes(), initial);
        }
    }
    eprintln!("Admission of 1000 facts, equal retained bytes {retained:?}, single and grouped nanoseconds {timings:?}");
    Ok(())
}
