//! Admission for complete IEC data originals used in the conformance tests.
use ng_proto_iec61850::nsd::{Document, Error, Limits, Role};

/// B4–B6 part 7-4 exceeds the general-purpose work budget. Keep that refusal as
/// an assertion before using the same explicit profile as the host asset test.
/// No other limits change and no arbitrary parse failure triggers a retry.
pub(super) fn data(part: &str, bytes: &[u8]) -> Result<Document, Error> {
    let limits = Limits::default();
    let ordinary = Document::parse(bytes, Role::Data, limits, &mut || Ok(()));
    if part != "7-4" {
        return ordinary;
    }
    assert!(
        matches!(
            ordinary,
            Err(Error::Capacity {
                resource: "semantic work",
                limit,
            }) if limit == limits.max_work
        ),
        "Expected the full 7-4 original to hit the default work budget"
    );
    Document::parse(
        bytes,
        Role::Data,
        Limits {
            max_work: 2 * 1024 * 1024,
            ..limits
        },
        &mut || Ok(()),
    )
}
