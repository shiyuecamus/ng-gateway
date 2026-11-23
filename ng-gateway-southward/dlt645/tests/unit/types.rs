//! Public channel JSON must use the exact field paths advertised by metadata.

use super::{DataBits, Dl645ChannelConfig, Dl645Connection, Dl645Parity, StopBits};
use serde_json::json;
use std::error::Error;

#[test]
fn serial_metadata_json_reaches_the_runtime_model_and_round_trips_for_both_editions(
) -> Result<(), Box<dyn Error>> {
    for version in [1997, 2007] {
        let connection = json!({
            "kind": "serial", "port": "/dev/owned-fixture", "baudRate": 9600,
            "dataBits": 8, "stopBits": 2, "parity": 0
        });
        let config: Dl645ChannelConfig = serde_json::from_value(json!({
            "version": version, "connection": connection.clone()
        }))?;
        match &config.connection {
            Dl645Connection::Serial {
                port,
                baud_rate,
                data_bits,
                stop_bits,
                parity,
            } => {
                assert_eq!(port, "/dev/owned-fixture");
                assert_eq!(*baud_rate, 9600);
                assert_eq!(*data_bits, DataBits::Eight);
                assert_eq!(*stop_bits, StopBits::Two);
                assert_eq!(*parity, Dl645Parity::None);
            }
            Dl645Connection::Tcp { .. } => {
                return Err("serial metadata selected a TCP runtime model".into())
            }
        }
        assert_eq!(serde_json::to_value(&config.connection)?, connection);
        let encoded = serde_json::to_value(&config)?;
        let restored: Dl645ChannelConfig = serde_json::from_value(encoded)?;
        assert_eq!(serde_json::to_value(restored.connection)?, connection);
    }
    Ok(())
}

#[test]
fn serial_legacy_field_spellings_do_not_supply_canonical_required_fields(
) -> Result<(), Box<dyn Error>> {
    for version in [1997, 2007] {
        let error = serde_json::from_value::<Dl645ChannelConfig>(json!({
            "version": version,
            "connection": { "kind": "serial", "port": "/dev/owned-fixture",
                "baud_rate": 9600, "data_bits": 8, "stop_bits": 2, "parity": 0 }
        }))
        .err()
        .ok_or("legacy field spellings unexpectedly populated the serial model")?;
        assert!(error.is_data());
        assert!(error.to_string().contains("baudRate"));
    }
    let tcp = json!({"kind": "tcp", "host": "127.0.0.1", "port": 645});
    let connection: Dl645Connection = serde_json::from_value(tcp.clone())?;
    assert_eq!(serde_json::to_value(connection)?, tcp);
    Ok(())
}
