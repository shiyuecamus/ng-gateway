//! Exercise all supported SCL and NSD dialects with pairs differing by one constraint.
use ng_gateway_xsd::{
    dialect::Dialect,
    engine::{Assessment, Schema},
    wire::MAX_INPUT_BYTES,
};
use std::error::Error;

fn check(profile: &str, valid: &str, invalid: &str, reason: &str) -> Result<(), Box<dyn Error>> {
    let schema = Schema::try_from(profile.parse::<Dialect>()?)?;
    assert_eq!(
        schema.assess(valid.as_bytes(), MAX_INPUT_BYTES),
        Assessment::Valid
    );
    assert_eq!(
        schema.assess(invalid.as_bytes(), MAX_INPUT_BYTES),
        Assessment::Rejected(reason.to_owned())
    );
    Ok(())
}

#[test]
fn scl_2003() -> Result<(), Box<dyn Error>> {
    check(
        "2003",
        "<SCL xmlns='http://www.iec.ch/61850/2003/SCL'><Header id='edition-one'/></SCL>",
        "<SCL xmlns='http://www.iec.ch/61850/2003/SCL'><Header/></SCL>",
        "cvc-complex-type.4 Header/1/1 @id",
    )
}

#[test]
fn scl_2007b() -> Result<(), Box<dyn Error>> {
    check(
        "2007B",
        "<SCL xmlns='http://www.iec.ch/61850/2003/SCL' version='2007' revision='B'><Header id='edition-two'/></SCL>",
        "<SCL xmlns='http://www.iec.ch/61850/2003/SCL' version='2007' revision='B'><Header/></SCL>",
        "cvc-complex-type.4 Header/1/1 @id",
    )
}

#[test]
fn scl_2007b4() -> Result<(), Box<dyn Error>> {
    check(
        "2007B4",
        "<SCL xmlns='http://www.iec.ch/61850/2003/SCL' version='2007' revision='B' release='4'><Header id='issue-four'/></SCL>",
        "<SCL xmlns='http://www.iec.ch/61850/2003/SCL' version='2007' revision='B' release='4'><Header/></SCL>",
        "cvc-complex-type.4 Header/1/1 @id",
    )
}

#[test]
fn scl_2007c5() -> Result<(), Box<dyn Error>> {
    check(
        "2007C5",
        "<SCL xmlns='http://www.iec.ch/61850/2003/SCL' version='2007' revision='C' release='5'><Header id='issue-five' uuid='9839f03b-c34f-4c97-82b3-b5f2345fdd39'/></SCL>",
        "<SCL xmlns='http://www.iec.ch/61850/2003/SCL' version='2007' revision='C' release='5'><Header uuid='9839f03b-c34f-4c97-82b3-b5f2345fdd39'/></SCL>",
        "cvc-complex-type.4 Header/1/1 @id",
    )
}

#[test]
fn nsd_2016() -> Result<(), Box<dyn Error>> {
    check(
        "2016",
        "<NS xmlns='http://www.iec.ch/61850/2016/NSD' id='original' version=' 2002 '/>",
        "<NS xmlns='http://www.iec.ch/61850/2016/NSD' id='original' version=' 2001 '/>",
        "cvc-minInclusive-valid @version/1",
    )
}

#[test]
fn nsd_2017b5() -> Result<(), Box<dyn Error>> {
    check(
        "2017B5",
        "<NS xmlns='http://www.iec.ch/61850/2016/NSD' nsdVersion='2017' nsdRevision='B' nsdRelease='5' id='fixed' version=' 2099 ' namespaceType=' basic '/>",
        "<NS xmlns='http://www.iec.ch/61850/2016/NSD' nsdVersion='2017' nsdRevision='B' nsdRelease='5' id='fixed' version=' 2100 ' namespaceType=' basic '/>",
        "cvc-maxInclusive-valid @version/1",
    )
}

#[test]
fn nsd_2017b6() -> Result<(), Box<dyn Error>> {
    check(
        "2017B6",
        "<NS xmlns='http://www.iec.ch/61850/2016/NSD' nsdVersion='2017' nsdRevision='B' nsdRelease='6' id='draft' version=' 2007 ' publicationStage=' draftIS '/>",
        "<NS xmlns='http://www.iec.ch/61850/2016/NSD' nsdVersion='2017' nsdRevision='B' nsdRelease='6' id='draft' version=' 65536 ' publicationStage=' draftIS '/>",
        "cvc-datatype-valid @version/1",
    )
}
