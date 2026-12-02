//! Typed topology inputs determine their conflict keys before reaching storage.

use crate::ingress::decode::{from_slice, Failure};
use ng_gateway_domain::domain::{device::NewDevice, point::NewPoint};
use ng_gateway_runtime::admission::ByteBudget;

#[test]
fn rejects_missing_conflict_keys() -> std::io::Result<()> {
    let budget = ByteBudget::try_new(64 * 1024)?;
    let initial = budget.used_bytes();
    let device = br#"{"channelId":1,"deviceName":"fixture","deviceType":"fixture"}"#;
    let invalid_device = br#"{"channelId":1,"deviceType":"fixture"}"#;
    assert!(from_slice::<NewDevice>(&budget, device).is_ok());
    assert!(matches!(
        from_slice::<NewDevice>(&budget, invalid_device),
        Err(Failure::Malformed)
    ));

    let point = br#"{"deviceId":1,"name":"test","key":"p1","type":1,"dataType":4,"accessMode":0,
                    "transformNegate":false,"driverConfig":{}}"#;
    let invalid_point = br#"{"deviceId":1,"name":"test","type":1,"dataType":4,"accessMode":0,
                            "transformNegate":false,"driverConfig":{}}"#;
    assert!(from_slice::<NewPoint>(&budget, point).is_ok());
    assert!(matches!(
        from_slice::<NewPoint>(&budget, invalid_point),
        Err(Failure::Malformed)
    ));
    assert_eq!(budget.used_bytes(), initial);
    Ok(())
}
