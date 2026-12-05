use asn1::Limits as Asn1Limits;
use data::Limits as DataLimits;
use ng_proto_iec61850::{
    asn1::{
        self,
        retention::{Budget, Limits},
        BitStringValue, DecodeBudget, ObjectIdentifier,
    },
    error::ProtocolError,
    mms::data::{self, Data},
};
use std::{borrow::Cow, error::Error, mem::size_of};

type TestResult = Result<(), Box<dyn Error>>;

fn policy() -> Limits {
    Limits {
        max_depth: 16,
        max_nodes: 4096,
        max_bytes: 1024 * 1024,
    }
}

#[test]
fn retained_value_survives_capture_reuse_with_quality_time_and_oid_intact() -> TestResult {
    let retained = {
        let mut captured = vec![
            0xa2, 20, 0x83, 1, 0xff, 0x84, 3, 3, 0, 0x17, 0x91, 8, 0, 0, 0, 2, 0x12, 0x34, 0x56,
            0x9f, 0x8f, 1, 42,
        ];
        captured[1] = u8::try_from(captured.len() - 2)?;
        let mut decode = DecodeBudget::new(Asn1Limits::default())?;
        let value = data::decode(&captured, DataLimits::default(), &mut decode)?;
        let mut budget = Budget::new(policy())?;
        let retained = value.retain(&mut budget)?;
        assert!(
            budget.used_bytes() >= size_of::<Data<'static>>() + 4 * size_of::<Data<'static>>() + 3
        );
        captured.fill(0);
        retained
    };
    let Data::Structure(values) = &retained else {
        return Err("wrong retained container".into());
    };
    assert_eq!(values[0], Data::Boolean(true));
    let Data::BitString(quality) = &values[1] else {
        return Err("wrong retained quality".into());
    };
    assert_eq!(quality.as_bits()?.bytes(), [0, 0x17]);
    assert_eq!(
        values[2],
        Data::UtcTime([0, 0, 0, 2, 0x12, 0x34, 0x56, 0x9f])
    );
    let Data::ObjectIdentifier(oid) = &values[3] else {
        return Err("wrong retained OID".into());
    };
    assert_eq!(oid.contents(), [42]);
    Ok(())
}

#[test]
fn owned_scalar_storage_moves_but_reserved_capacity_is_never_hidden() -> TestResult {
    let mut bytes = Vec::with_capacity(2048);
    bytes.extend_from_slice(&[1, 2]);
    let address = bytes.as_ptr();
    let mut budget = Budget::new(policy())?;
    let retained = Data::OctetString(Cow::Owned(bytes)).retain(&mut budget)?;
    let Data::OctetString(Cow::Owned(bytes)) = retained else {
        return Err("owned buffer was not moved".into());
    };
    assert_eq!(bytes.as_ptr(), address);
    assert!(budget.used_bytes() >= 2048 + size_of::<Data<'static>>());
    let mut bytes = Vec::with_capacity(2048);
    bytes.push(1);
    let mut small = Budget::new(Limits {
        max_bytes: 1024,
        ..policy()
    })?;
    assert!(matches!(
        Data::OctetString(Cow::Owned(bytes)).retain(&mut small),
        Err(ProtocolError::LimitExceeded {
            resource: "ASN.1 retained value bytes",
            ..
        })
    ));
    Ok(())
}

#[test]
fn retained_depth_nodes_and_bytes_fail_before_result_publication() -> TestResult {
    let nested = Data::Array(vec![Data::Array(vec![Data::Boolean(true)])]);
    let mut budget = Budget::new(Limits {
        max_depth: 1,
        ..policy()
    })?;
    assert!(matches!(
        nested.retain(&mut budget),
        Err(ProtocolError::LimitExceeded {
            resource: "ASN.1 retained value depth",
            ..
        })
    ));
    let mut budget = Budget::new(Limits {
        max_nodes: 2,
        ..policy()
    })?;
    assert!(matches!(
        Data::Structure(vec![Data::Boolean(true), Data::Boolean(false)]).retain(&mut budget),
        Err(ProtocolError::LimitExceeded {
            resource: "ASN.1 retained value nodes",
            ..
        })
    ));
    let mut budget = Budget::new(Limits {
        max_bytes: size_of::<Data<'static>>(),
        ..policy()
    })?;
    assert!(matches!(
        Data::MmsString("电流".into()).retain(&mut budget),
        Err(ProtocolError::LimitExceeded {
            resource: "ASN.1 retained value bytes",
            ..
        })
    ));
    assert_eq!(budget.used_bytes(), size_of::<Data<'static>>());
    Ok(())
}

#[test]
fn copying_borrowed_primitive_kinds_preserves_choice_and_full_bit_length() -> TestResult {
    let source = vec![
        Data::BooleanArray(BitStringValue::new(Cow::Borrowed(&[0x80]), 7)?),
        Data::VisibleString("state".into()),
        Data::MmsString("电流".into()),
        Data::ObjectIdentifier(ObjectIdentifier::new(&[42, 1])?),
    ];
    let mut budget = Budget::new(policy())?;
    let retained = Data::Structure(source).retain(&mut budget)?;
    let Data::Structure(values) = retained else {
        return Err("wrong structure".into());
    };
    let Data::BooleanArray(bits) = &values[0] else {
        return Err("booleanArray collapsed".into());
    };
    assert_eq!(bits.as_bits()?.len(), 1);
    assert_eq!(values[1], Data::VisibleString("state".into()));
    assert_eq!(values[2], Data::MmsString("电流".into()));
    Ok(())
}
