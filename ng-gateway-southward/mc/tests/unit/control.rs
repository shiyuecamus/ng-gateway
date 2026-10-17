//! Behavioral control qualification and physical memory exclusion regressions.

use super::*;
use crate::types::McFrame;
use std::{error::Error, str::FromStr};

fn profile(frame: McFrame) -> DriverResult<McChannelConfig> {
    let (series, frame) = match frame {
        McFrame::OneE => ("a", "1e"),
        McFrame::ThreeE => ("qL", "3e"),
        McFrame::FourE => ("iQR", "4e"),
    };
    serde_json::from_value(serde_json::json!({"host":"127.0.0.1", "series":series, "frame":frame}))
        .map_err(|error| invalid(&error.to_string()))
}

#[test]
fn encoded_word_width_overlaps_adjacent_alias_and_bit_memory_is_separate(
) -> Result<(), Box<dyn Error>> {
    let config = profile(McFrame::ThreeE)?;
    let first = Address::from_str("D100")?;
    let alias = Address::from_str("D101")?;
    let bit = Address::from_str("M100")?;
    let first = footprint(
        &config,
        &prepare(
            &config,
            Some(&first),
            DataType::UInt32,
            None,
            &NGValue::UInt32(1),
        )?,
    )?;
    let alias = footprint(
        &config,
        &prepare(
            &config,
            Some(&alias),
            DataType::UInt16,
            None,
            &NGValue::UInt16(1),
        )?,
    )?;
    assert!(first.overlaps(&alias));
    assert!(!first.overlaps(&footprint(
        &config,
        &prepare(
            &config,
            Some(&bit),
            DataType::Boolean,
            None,
            &NGValue::Boolean(true)
        )?
    )?));
    Ok(())
}

#[test]
fn unsupported_word_bit_write_and_oversized_string_are_not_authorized() -> Result<(), Box<dyn Error>>
{
    let config = profile(McFrame::ThreeE)?;
    let bit = Address::from_str("D100.1")?;
    assert!(prepare(
        &config,
        Some(&bit),
        DataType::Boolean,
        None,
        &NGValue::Boolean(true)
    )
    .is_err());
    let word = Address::from_str("D100")?;
    assert!(prepare(
        &config,
        Some(&word),
        DataType::String,
        Some(4),
        &NGValue::String("abcde".into())
    )
    .is_err());
    let valid = prepare(
        &config,
        Some(&word),
        DataType::String,
        Some(4),
        &NGValue::String("abc".into()),
    )?;
    assert_eq!(valid.value.as_ref(), b"abc\0");
    Ok(())
}

#[test]
fn native_proof_of_an_unsent_tail_preserves_partial_service_acceptance() -> DriverResult<()> {
    let outcome = outcome(WriteReport {
        frames: vec![
            WriteFrameResult::Acknowledged,
            WriteFrameResult::NotAttempted,
        ],
    })?;
    let ControlOutcome::PartialServiceAcceptance { evidence } = outcome else {
        return Err(invalid("incorrect partial acceptance"));
    };
    assert_eq!(evidence["acceptedRequests"], 1);
    assert_eq!(evidence["notAttemptedRequests"], 1);
    assert_eq!(evidence["indeterminateRequests"], 0);
    Ok(())
}

#[test]
fn subword_integer_writes_are_lossless_whole_words() -> Result<(), Box<dyn Error>> {
    let config = profile(McFrame::ThreeE)?;
    let address = Address::from_str("D100")?;
    for (data_type, value, expected) in [
        (DataType::Int8, NGValue::Int8(-2), [0xfe, 0xff]),
        (DataType::UInt8, NGValue::UInt8(254), [0xfe, 0]),
    ] {
        let spec = prepare(&config, Some(&address), data_type, None, &value)?;
        assert_eq!(spec.value.as_ref(), expected);
        assert_eq!(
            McCodec::decode(address, data_type, None, &spec.value)?,
            value
        );
    }
    for value in [
        NGValue::Float64(14.5),
        NGValue::Float64(f64::NAN),
        NGValue::UInt32(65536),
    ] {
        assert!(prepare(&config, Some(&address), DataType::UInt16, None, &value).is_err());
    }
    Ok(())
}

#[test]
fn legacy_l_and_s_aliases_share_the_original_m_memory_exclusion() -> Result<(), Box<dyn Error>> {
    let config = profile(McFrame::OneE)?;
    let mut footprints = Vec::new();
    for text in ["M100", "L100", "S100"] {
        footprints.push(footprint(
            &config,
            &prepare(
                &config,
                Some(&Address::from_str(text)?),
                DataType::Boolean,
                None,
                &NGValue::Boolean(true),
            )?,
        )?);
    }
    assert!(footprints[0].overlaps(&footprints[1]));
    assert!(footprints[0].overlaps(&footprints[2]));
    let modern = profile(McFrame::ThreeE)?;
    let l = footprint(
        &modern,
        &prepare(
            &modern,
            Some(&Address::from_str("L100")?),
            DataType::Boolean,
            None,
            &NGValue::Boolean(true),
        )?,
    )?;
    assert!(!l.overlaps(&footprints[0]));
    Ok(())
}

#[test]
fn complete_native_span_is_qualified_at_the_address_width_boundary() -> Result<(), Box<dyn Error>> {
    let classic = profile(McFrame::ThreeE)?;
    let wide = profile(McFrame::FourE)?;
    let address = Address::from_str("D16777215")?;
    assert!(prepare(
        &classic,
        Some(&address),
        DataType::UInt32,
        None,
        &NGValue::UInt32(1)
    )
    .is_err());
    assert!(prepare(
        &wide,
        Some(&address),
        DataType::UInt32,
        None,
        &NGValue::UInt32(1)
    )
    .is_ok());
    let address = Address::from_str("D4294967295")?;
    assert!(prepare(
        &wide,
        Some(&address),
        DataType::UInt32,
        None,
        &NGValue::UInt32(1)
    )
    .is_err());
    Ok(())
}
