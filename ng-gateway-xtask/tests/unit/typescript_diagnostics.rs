//! Neither an unrelated failure nor a zero exit with compiler errors satisfies a wire fixture.
use super::{clean, negative};
use anyhow::Result as AnyhowResult;

#[test]
fn all_four_type_errors_must_identify_the_right_file_line_and_symbol() -> AnyhowResult<()> {
    let expected="negative.ts(5,12): error TS2353: 'committed'\nnegative.ts(8,3): error TS2322: number\nnegative.ts(11,4): error TS2561: 'expectedRevision'\nnegative.ts(14,3): error TS2353: 'reason'\n";
    negative(expected, "")?;
    for raw in [
        expected.replace("negative.ts", "other.ts"),
        expected.replace("(8,3)", "(7,3)"),
        expected.replace("TS2561", "TS2353"),
        expected.replace("'committed'", "'another'"),
        format!("{expected}shadow.ts(1,1): error TS2345: number\n"),
        expected.replace("(8,3)", "(8,0)"),
    ] {
        assert!(negative(&raw, "").is_err(), "{raw}");
    }
    assert!(negative(expected, "other.ts(1,3): error TS2561: leaked\n").is_err());
    assert!(clean(expected, "").is_err());
    assert!(clean("", "TypeError: failed").is_err());
    clean("", "")?;
    Ok(())
}
