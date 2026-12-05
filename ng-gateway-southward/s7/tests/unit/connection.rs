use super::*;
use crate::types::CpuType;
use ng_proto_s7::{
    planner::{ReadPlan, ReadStatus},
    scalar::{Area, ReturnCode, ScalarType},
};
use std::net::SocketAddr;
use tokio::{net::TcpStream, time::timeout};
use tracing::Level;

async fn connect_it_session() -> Option<Arc<Connection>> {
    let _ = tracing_subscriber::fmt()
        .with_max_level(Level::DEBUG) // 设置测试中希望看到的最高日志级别
        .with_target(false) // 可选：关闭目标模块路径显示，使输出更简洁
        .without_time() // 可选：关闭时间戳，测试输出更清晰
        .try_init();

    let socket_addr = format!("{}:{}", "54.241.198.186", 17260)
        .parse::<SocketAddr>()
        .unwrap();
    let pair = CpuType::S71500.tsaps(0, 1).unwrap();
    let config = Arc::new(ConnectionConfig {
        tsap_src: pair.0.into(),
        tsap_dst: pair.1.into(),
        connect_timeout: Duration::from_secs(10),
        ..Default::default()
    });
    let stream = timeout(config.connect_timeout, TcpStream::connect(socket_addr))
        .await
        .expect("the test device did not accept a connection in time")
        .expect("the test device refused the connection");
    if let Err(error) = stream.set_nodelay(true) {
        tracing::warn!(%error, "S7 TCP_NODELAY configuration failed");
    }
    let (session, ev) = Connection::with_stream(config, stream);
    let _io = ev.spawn();
    if !session.wait_for_active().await {
        panic!("error: !session.wait_for_connection().await");
    }
    Some(session)
}

#[tokio::test]
#[ignore]
async fn test_address_read() {
    let session = match connect_it_session().await {
        Some(s) => s,
        None => return,
    };
    let start = Instant::now();
    match session
        .read_addresses_typed(
            &[
                &"DB2.X2.5".parse::<Address>().unwrap(),
                &"DB1.X320.2".parse::<Address>().unwrap(),
                &"DB1.X321.2".parse::<Address>().unwrap(),
                &"DB1.X321.3".parse::<Address>().unwrap(),
                &"DB1.X321.4".parse::<Address>().unwrap(),
                &"DB1.X321.5".parse::<Address>().unwrap(),
                &"DB1.X320.0".parse::<Address>().unwrap(),
                &"DB1.X320.1".parse::<Address>().unwrap(),
                &"DB2.X2.4".parse::<Address>().unwrap(),
                &"DB2.X2.0".parse::<Address>().unwrap(),
                &"DB2.X2.1".parse::<Address>().unwrap(),
                &"DB2.X6.4".parse::<Address>().unwrap(),
                &"DB2.X6.5".parse::<Address>().unwrap(),
                &"DB2.X3.3".parse::<Address>().unwrap(),
                &"DB2.X0.4".parse::<Address>().unwrap(),
                &"DB2.X0.3".parse::<Address>().unwrap(),
                &"DB2.X0.0".parse::<Address>().unwrap(),
                &"DB2.X0.1".parse::<Address>().unwrap(),
                &"DB2.X0.2".parse::<Address>().unwrap(),
                &"DB2.X1.4".parse::<Address>().unwrap(),
                &"DB2.X1.5".parse::<Address>().unwrap(),
                &"DB2.X1.1".parse::<Address>().unwrap(),
                &"DB2.X1.0".parse::<Address>().unwrap(),
                &"DB2.X0.5".parse::<Address>().unwrap(),
                &"DB2.X0.6".parse::<Address>().unwrap(),
                &"DB2.X0.7".parse::<Address>().unwrap(),
                &"DB2.X1.6".parse::<Address>().unwrap(),
                &"DB2.X1.7".parse::<Address>().unwrap(),
                // Additional real-type points in DB1
                &"DB1.R72".parse::<Address>().unwrap(),
                &"DB1.R64".parse::<Address>().unwrap(),
                &"DB1.R112".parse::<Address>().unwrap(),
                &"DB1.R68".parse::<Address>().unwrap(),
                &"DB1.R108".parse::<Address>().unwrap(),
                &"DB1.R100".parse::<Address>().unwrap(),
                &"DB1.R104".parse::<Address>().unwrap(),
                &"DB1.R116".parse::<Address>().unwrap(),
                &"DB1.R120".parse::<Address>().unwrap(),
                &"DB1.R48".parse::<Address>().unwrap(),
                &"DB1.R56".parse::<Address>().unwrap(),
                &"DB1.R52".parse::<Address>().unwrap(),
                &"DB1.R60".parse::<Address>().unwrap(),
                &"DB1.R176".parse::<Address>().unwrap(),
                &"DB1.R172".parse::<Address>().unwrap(),
                &"DB1.R16".parse::<Address>().unwrap(),
                &"DB1.R12".parse::<Address>().unwrap(),
                &"DB1.R0".parse::<Address>().unwrap(),
                &"DB1.R4".parse::<Address>().unwrap(),
                &"DB1.R8".parse::<Address>().unwrap(),
                &"DB1.R156".parse::<Address>().unwrap(),
                &"DB1.R136".parse::<Address>().unwrap(),
                &"DB1.R140".parse::<Address>().unwrap(),
                &"DB1.R144".parse::<Address>().unwrap(),
                &"DB1.R148".parse::<Address>().unwrap(),
                &"DB1.R152".parse::<Address>().unwrap(),
                &"DB1.R124".parse::<Address>().unwrap(),
                &"DB1.R128".parse::<Address>().unwrap(),
                &"DB1.R132".parse::<Address>().unwrap(),
                &"DB1.R232".parse::<Address>().unwrap(),
                &"DB1.R228".parse::<Address>().unwrap(),
                &"DB1.R36".parse::<Address>().unwrap(),
                &"DB1.R32".parse::<Address>().unwrap(),
                &"DB1.R20".parse::<Address>().unwrap(),
                &"DB1.R24".parse::<Address>().unwrap(),
                &"DB1.R28".parse::<Address>().unwrap(),
                &"DB1.R212".parse::<Address>().unwrap(),
                &"DB1.R192".parse::<Address>().unwrap(),
                &"DB1.R196".parse::<Address>().unwrap(),
                &"DB1.R200".parse::<Address>().unwrap(),
                &"DB1.R204".parse::<Address>().unwrap(),
                &"DB1.R208".parse::<Address>().unwrap(),
                &"DB1.R180".parse::<Address>().unwrap(),
                &"DB1.R184".parse::<Address>().unwrap(),
                &"DB1.R188".parse::<Address>().unwrap(),
                &"DB1.R304".parse::<Address>().unwrap(),
                &"DB1.R308".parse::<Address>().unwrap(),
                &"DB1.R312".parse::<Address>().unwrap(),
                &"DB1.R292".parse::<Address>().unwrap(),
                &"DB1.R296".parse::<Address>().unwrap(),
                &"DB1.R300".parse::<Address>().unwrap(),
            ],
            Instant::now() + Duration::from_secs(3),
            CancellationToken::new(),
        )
        .await
    {
        Ok(m) => {
            tracing::info!("time: {:?}", start.elapsed());
            for ele in m.iter() {
                tracing::info!("ele: {:?}", ele);
            }
        }
        Err(e) => {
            panic!("error: {:?}", e);
        }
    }
}

/// Integration test: adjacent items coalescing with real PLC.
///
/// Env controls (optional unless host provided):
/// - NG_S7_IT_DB (default 1)
/// - NG_S7_IT_BASE (default 0)
/// - NG_S7_IT_ITEM_SIZE (default 16)
/// - NG_S7_IT_ITEM_COUNT (default 3)
#[tokio::test]
#[ignore]
async fn it_read_coalesce_adjacent() {
    let session = match connect_it_session().await {
        Some(s) => s,
        None => return,
    };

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

    let merged = match session
        .read_var(
            &specs,
            Instant::now() + Duration::from_secs(3),
            CancellationToken::new(),
        )
        .await
    {
        Ok(m) => m,
        Err(e) => {
            // Cannot proceed on error (permissions/DB size). Skip.
            panic!("error: {:?}", e);
        }
    };

    if merged.iter().len() != item_count {
        panic!("error: merged result count differs from item_count");
    }
    for it in merged.iter() {
        if !matches!(it.status, ReadStatus::Peer(ReturnCode::Success)) {
            panic!("error: it.rc != ReturnCode::Success");
        }
    }
    for it in merged.iter() {
        if it.data.len() != item_size as usize {
            panic!("error: it.data.len() != item_size");
        }
    }
}

/// Integration test: large single item read forces split across multiple batches.
///
/// Env controls (optional unless host provided):
/// - NG_S7_IT_DB (default 1)
/// - NG_S7_IT_BASE (default 0)
/// - NG_S7_IT_LARGE_COUNT (default computed from negotiated PDU)
#[tokio::test]
#[ignore]
async fn it_read_split_large_single_item() {
    let session = match connect_it_session().await {
        Some(s) => s,
        None => return,
    };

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

    let merged = match session
        .read_var(
            &[spec],
            Instant::now() + Duration::from_secs(3),
            CancellationToken::new(),
        )
        .await
    {
        Ok(m) => m,
        Err(error) => panic!("S7 test read_var failed: {error}"),
    };
    let got = merged
        .iter()
        .next()
        .expect("large read produced an item")
        .data
        .len();
    // We cannot assert exact length due to PLC DB size uncertainty; ensure non-zero result.
    if got == 0 {
        panic!("error: got == 0");
    }
}
