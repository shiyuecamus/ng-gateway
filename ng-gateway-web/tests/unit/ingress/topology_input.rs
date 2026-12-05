//! Typed topology inputs determine their conflict keys before reaching storage.

use crate::ingress::decode::{from_slice, Failure};
use ng_gateway_contracts::management::{device::DeviceCreateRequest, point::PointCreateRequest};
use ng_gateway_runtime::admission::ByteBudget;
use std::io::Result as StdResult;

#[test]
fn rejects_missing_conflict_keys() -> StdResult<()> {
    let budget = ByteBudget::try_new(64 * 1024)?;
    let initial = budget.used_bytes();
    let device = br#"{"channel_id":1,"device_name":"fixture","device_type":"fixture"}"#;
    let invalid_device = br#"{"channel_id":1,"device_type":"fixture"}"#;
    assert!(from_slice::<DeviceCreateRequest>(&budget, device).is_ok());
    assert!(matches!(
        from_slice::<DeviceCreateRequest>(&budget, invalid_device),
        Err(Failure::Malformed)
    ));

    let point = br#"{"device_id":1,"name":"test","key":"p1","type":1,"data_type":4,"access_mode":0,
                    "transform_negate":false,"driver_config":{}}"#;
    let invalid_point = br#"{"device_id":1,"name":"test","type":1,"data_type":4,"access_mode":0,
                            "transform_negate":false,"driver_config":{}}"#;
    assert!(from_slice::<PointCreateRequest>(&budget, point).is_ok());
    assert!(matches!(
        from_slice::<PointCreateRequest>(&budget, invalid_point),
        Err(Failure::Malformed)
    ));
    let obsolete = br#"{"device_id":1,"name":"test","key":"p1","type":1,"data_type":4,
                      "access_mode":0,"transform_negate":false,"driver_config":{},"minValue":13}"#;
    assert!(matches!(
        from_slice::<PointCreateRequest>(&budget, obsolete),
        Err(Failure::Malformed)
    ));
    assert_eq!(budget.used_bytes(), initial);
    Ok(())
}
