use super::{reference_tests::Peer, Connection, ConnectionConfig, Variable};
use crate::types::CpuType;
use ng_proto_s7::{
    address::Address,
    planner::{ReadPlan, ReadStatus},
    scalar::{Area, ReturnCode, ScalarType},
};
use std::{
    error::Error as StdError,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

type TestResult = Result<(), Box<dyn StdError + Send + Sync>>;

/// Run each address set against a fresh, independently implemented station.
/// Join the protocol owner before requesting the station's final memory.
async fn with_station(run: impl AsyncFnOnce(&Connection) -> TestResult) -> TestResult {
    let mut station = Peer::start()?;
    let pair = CpuType::S71500.tsaps(0, 1)?;
    let config = Arc::new(ConnectionConfig {
        tsap_src: pair.0.into(),
        tsap_dst: pair.1.into(),
        preferred_pdu_size: Some(960),
        maximum_items_per_request: 1,
        connect_timeout: Duration::from_secs(10),
        ..ConnectionConfig::default()
    });
    let stream = timeout(config.connect_timeout, station.connect()).await??;
    stream.set_nodelay(true)?;
    let (session, owner) = Connection::with_stream(config, stream);
    let transport = owner.spawn();
    let result = match timeout(Duration::from_secs(5), session.wait_for_active()).await {
        Ok(true) => run(&session).await,
        _ => Err("independent station did not negotiate setup".into()),
    };
    session.shutdown().await;
    timeout(Duration::from_secs(3), transport).await??;
    let output = station.stop()?;
    assert!(output.contains("NATIVE_TERMINAL server_stopped=true"));
    result
}

#[tokio::test]
#[ignore = "requires NG_S7_REFERENCE_PEER for the isolated Snap7 station"]
async fn test_address_read() -> TestResult {
    with_station(async |session| {
        let inputs = [
            "DB2.X2.5",
            "DB1.X320.2",
            "DB1.X321.2",
            "DB1.X321.3",
            "DB1.X321.4",
            "DB1.X321.5",
            "DB1.X320.0",
            "DB1.X320.1",
            "DB2.X2.4",
            "DB2.X2.0",
            "DB2.X2.1",
            "DB2.X6.4",
            "DB2.X6.5",
            "DB2.X3.3",
            "DB2.X0.4",
            "DB2.X0.3",
            "DB2.X0.0",
            "DB2.X0.1",
            "DB2.X0.2",
            "DB2.X1.4",
            "DB2.X1.5",
            "DB2.X1.1",
            "DB2.X1.0",
            "DB2.X0.5",
            "DB2.X0.6",
            "DB2.X0.7",
            "DB2.X1.6",
            "DB2.X1.7",
            "DB1.R72",
            "DB1.R64",
            "DB1.R112",
            "DB1.R68",
            "DB1.R108",
            "DB1.R100",
            "DB1.R104",
            "DB1.R116",
            "DB1.R120",
            "DB1.R48",
            "DB1.R56",
            "DB1.R52",
            "DB1.R60",
            "DB1.R176",
            "DB1.R172",
            "DB1.R16",
            "DB1.R12",
            "DB1.R0",
            "DB1.R4",
            "DB1.R8",
            "DB1.R156",
            "DB1.R136",
            "DB1.R140",
            "DB1.R144",
            "DB1.R148",
            "DB1.R152",
            "DB1.R124",
            "DB1.R128",
            "DB1.R132",
            "DB1.R232",
            "DB1.R228",
            "DB1.R36",
            "DB1.R32",
            "DB1.R20",
            "DB1.R24",
            "DB1.R28",
            "DB1.R212",
            "DB1.R192",
            "DB1.R196",
            "DB1.R200",
            "DB1.R204",
            "DB1.R208",
            "DB1.R180",
            "DB1.R184",
            "DB1.R188",
            "DB1.R304",
            "DB1.R308",
            "DB1.R312",
            "DB1.R292",
            "DB1.R296",
            "DB1.R300",
        ];
        let addresses = inputs
            .iter()
            .map(|s| s.parse::<Address>())
            .collect::<Result<Vec<_>, _>>()?;
        let results = session
            .read_addresses_typed(
                &addresses.iter().collect::<Vec<_>>(),
                Instant::now() + Duration::from_secs(3),
                CancellationToken::new(),
            )
            .await?;
        assert_eq!(results.iter().len(), inputs.len());
        for (input, result) in inputs.iter().zip(results.iter()) {
            if input.starts_with("DB2.") {
                assert!(
                    matches!(
                        result.item.status,
                        ReadStatus::Peer(
                            ReturnCode::ObjectNotAvailable
                                | ReturnCode::ObjectDoesNotExist
                                | ReturnCode::AddressOutOfRange
                        )
                    ),
                    "{input}: {:?}",
                    result.item.status
                );
                assert!(result.item.value.is_none());
            } else {
                assert!(
                    result.item.value.is_some(),
                    "{input}: {:?}",
                    result.item.status
                );
            }
        }
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires NG_S7_REFERENCE_PEER for the isolated Snap7 station"]
async fn it_read_coalesce_adjacent() -> TestResult {
    with_station(async |session| {
        let db = 1;
        let base = 1;
        let item_size = 16;
        let item_count: usize = 50;

        let mut specs: Vec<Variable> = Vec::with_capacity(item_count);
        let mut cursor = base;
        for _ in 0..item_count {
            specs.push(Variable {
                transport_size: ScalarType::Byte,
                count: item_size,
                db_number: db,
                area: Area::DB,
                byte_address: cursor,
                bit_index: 0,
            });
            cursor = cursor.saturating_add(item_size as u32);
        }

        // Compute expected plan and batch count under negotiated PDU
        let plan = ReadPlan::new(&ConnectionConfig::default().planner(960), &specs)
            .expect("valid device read plan");
        assert!(!plan.batches.is_empty());

        let merged = session
            .read_var(
                &specs,
                Instant::now() + Duration::from_secs(3),
                CancellationToken::new(),
            )
            .await?;
        assert_eq!(merged.iter().len(), item_count);
        for item in merged.iter() {
            assert!(matches!(item.status, ReadStatus::Peer(ReturnCode::Success)));
            assert_eq!(item.data.len(), item_size as usize);
        }
        assert_eq!(merged.iter().next().ok_or("coalesced read")?.data[0], 0x34);
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires NG_S7_REFERENCE_PEER for the isolated Snap7 station"]
async fn it_read_split_large_single_item() -> TestResult {
    with_station(async |session| {
        let db = 1;
        let base = 0;

        // Choose a count that guarantees split under negotiated PDU length
        let default_large = 960_usize.saturating_mul(2).min(u16::MAX as usize) as u16;
        let count = default_large;

        let spec = Variable {
            transport_size: ScalarType::Byte,
            count,
            db_number: db,
            area: Area::DB,
            byte_address: base,
            bit_index: 0,
        };

        // Verify planner requires split
        let plan = ReadPlan::new(&ConnectionConfig::default().planner(960), &[spec])
            .expect("valid split device plan");
        if plan.batches.len() < 2 {
            panic!("error: plan.batches.len() < 2");
        }

        let merged = session
            .read_var(
                &[spec],
                Instant::now() + Duration::from_secs(3),
                CancellationToken::new(),
            )
            .await?;
        assert_eq!(merged.iter().len(), 1);
        let data = &merged.iter().next().ok_or("large read")?.data;
        assert_eq!(data.len(), usize::from(count));
        assert_eq!(&data[..2], &[0x12, 0x34]);
        Ok(())
    })
    .await
}
