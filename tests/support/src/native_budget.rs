//! Original resource authority for process-resident native integration fixtures.
use ng_gateway_runtime::admission::ByteBudget;
use std::sync::OnceLock;
/// Return one actual original owner across all image registrations in this process.
pub fn original() -> ByteBudget {
    static ORIGINAL: OnceLock<ByteBudget> = OnceLock::new();
    ORIGINAL
        .get_or_init(|| {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(64 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        })
        .clone()
}
