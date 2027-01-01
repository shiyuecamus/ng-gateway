//! The host owns first failure even if a plugin ignores a callback return.
use super::{
    ByteBudget, Disposition, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_RESOURCE_RETIRED,
    NG_STATUS_SAMPLE_CAPACITY,
};
use std::error::Error;

#[test]
fn no_offer_duplicate_or_masked_failure_releases_the_original_receipt() -> Result<(), Box<dyn Error>>
{
    let budget = ByteBudget::try_new(4096)?;
    let baseline = budget.used_bytes();
    let offer = || budget.reserve(128).ok_or(NG_STATUS_SAMPLE_CAPACITY);
    assert_eq!(
        Disposition::<()>(None).finish(NG_STATUS_OK),
        Err(NG_STATUS_INVALID_BUFFER)
    );
    let mut single = Disposition(None);
    assert_eq!(single.receive(offer), NG_STATUS_OK);
    let retained = single.finish(NG_STATUS_OK).map_err(|_| "valid offer")?;
    assert_eq!(budget.used_bytes(), baseline + 128);
    drop(retained);
    for first in [
        NG_STATUS_OK,
        NG_STATUS_INVALID_BUFFER,
        NG_STATUS_SAMPLE_CAPACITY,
    ] {
        let mut duplicate = Disposition(None);
        assert_eq!(
            duplicate.receive(|| if first == NG_STATUS_OK {
                offer()
            } else {
                Err(first)
            }),
            first
        );
        let failure = if first == NG_STATUS_OK {
            NG_STATUS_RESOURCE_RETIRED
        } else {
            first
        };
        assert_eq!(duplicate.receive(|| panic!("duplicate decoded")), failure);
        assert!(matches!(duplicate.finish(NG_STATUS_OK),Err(status) if status==failure));
        assert_eq!(budget.used_bytes(), baseline);
    }
    let mut rejected = Disposition(None);
    assert_eq!(rejected.receive(offer), NG_STATUS_OK);
    assert!(matches!(
        rejected.finish(NG_STATUS_INVALID_BUFFER),
        Err(NG_STATUS_INVALID_BUFFER)
    ));
    assert_eq!(budget.used_bytes(), baseline);
    Ok(())
}
