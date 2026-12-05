//! Independent ordered/selected data-set evidence and malformed AlternateAccess boundaries.

use codec::{InformationReport, Limits};
use ng_proto_iec61850::{
    asn1::{DecodeBudget, Limits as BudgetLimits},
    ber::EncodeLimits,
    error::ProtocolError,
    mms::{
        alternate::{AlternateAccess, Entry, Selection},
        codec::{self, ObjectName, Pdu, Request, Response, VariableAccess, VariableDefinition},
        control,
        data::{AccessResult, Data, FloatingPoint, Limits as DataLimits},
    },
};
use std::{borrow::Cow, error::Error, result::Result as GenericResult, str as std_str};

type Result<T> = GenericResult<T, Box<dyn Error>>;
const CAPTURE: &str = include_str!("fixtures/mms_peer_alternate_vectors.txt");

fn fixture(key: &str) -> Result<Vec<u8>> {
    let text = CAPTURE
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{key}=")))
        .ok_or("peer capture missing")?;
    text.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| Ok(u8::from_str_radix(std_str::from_utf8(pair)?, 16)?))
        .collect()
}

#[test]
fn independent_three_editions_preserve_duplicate_positions_and_array_zero() -> Result<()> {
    for edition in ["ed1", "ed2", "ed21"] {
        let bytes = fixture(&format!("{edition}_directory"))?;
        let Pdu::Response {
            service: Response::GetNamedVariableListAttributes { variables, .. },
            ..
        } = codec::decode(
            &bytes,
            Limits::default(),
            &mut DecodeBudget::new(BudgetLimits::default())?,
        )?
        else {
            return Err("directory response expected".into());
        };
        assert_eq!(variables.len(), 6);
        assert_eq!(variables[1], variables[2]);
        assert!(variables[1].alternate_access.is_none());
        for (slot, index) in [(3, 0), (4, 1)] {
            let access = variables[slot]
                .alternate_access
                .as_ref()
                .ok_or("missing alternate access")?;
            let [entry] = access.entries.as_slice() else {
                return Err("single array selection expected".into());
            };
            assert_eq!(entry.selection, Selection::Index(index));
            assert!(entry.component_name.is_none());
            let [child] = entry
                .nested
                .as_ref()
                .ok_or("nested component missing")?
                .entries
                .as_slice()
            else {
                return Err("single component expected".into());
            };
            assert_eq!(child.selection, Selection::Component(Cow::Borrowed("f")));
            assert!(child.nested.is_none());
        }
        let bytes = fixture(&format!("{edition}_read"))?;
        let Pdu::Response {
            service: Response::Read { results, .. },
            ..
        } = codec::decode(
            &bytes,
            Limits::default(),
            &mut DecodeBudget::new(BudgetLimits::default())?,
        )?
        else {
            return Err("dataset Read expected".into());
        };
        assert_eq!(results.len(), 6);
        assert_eq!(results[1], results[2]);
        assert!(
            matches!(results[3], AccessResult::Success(Data::Float(FloatingPoint::Binary32(bits))) if bits == 1.25f32.to_bits())
        );
        assert!(
            matches!(results[4], AccessResult::Success(Data::Float(FloatingPoint::Binary32(bits))) if bits == 2.5f32.to_bits())
        );
    }
    Ok(())
}

#[test]
fn alternate_tags_aggregates_ranges_and_limits_remain_distinct() -> Result<()> {
    let access = AlternateAccess {
        entries: vec![
            Entry {
                component_name: Some(Cow::Borrowed("output")),
                selection: Selection::IndexRange {
                    low_index: 0,
                    count: 2,
                },
                nested: Some(AlternateAccess {
                    entries: vec![Entry {
                        component_name: None,
                        selection: Selection::Component(Cow::Borrowed("f")),
                        nested: None,
                    }],
                }),
            },
            Entry {
                component_name: None,
                selection: Selection::AllElements,
                nested: None,
            },
        ],
    };
    let request = Request::Read {
        specification_with_result: true,
        access: VariableAccess::Explicit(vec![VariableDefinition {
            name: ObjectName::Domain {
                domain: Cow::Borrowed("PlantDomain"),
                item: Cow::Borrowed("GGIO1$MX$Vector$mag"),
            },
            alternate_access: Some(access),
        }]),
    };
    let bytes = codec::encode_request(
        7,
        &request,
        Limits::default(),
        EncodeLimits::default(),
        &mut DecodeBudget::new(BudgetLimits::default())?,
    )?;
    assert_eq!(
        codec::decode(
            &bytes,
            Limits::default(),
            &mut DecodeBudget::new(BudgetLimits::default())?
        )?,
        Pdu::Request {
            invoke_id: 7,
            service: request
        }
    );
    assert!(matches!(
        codec::decode(
            &bytes,
            Limits {
                max_alternate_selections: 1,
                ..Limits::default()
            },
            &mut DecodeBudget::new(BudgetLimits::default())?
        ),
        Err(ProtocolError::LimitExceeded {
            resource: "MMS alternate selections",
            ..
        })
    ));
    let limits = Limits {
        data: DataLimits {
            max_depth: 1,
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(matches!(
        codec::decode(
            &bytes,
            limits,
            &mut DecodeBudget::new(BudgetLimits::default())?
        ),
        Err(ProtocolError::LimitExceeded {
            resource: "MMS alternate access depth",
            ..
        })
    ));
    for length in 0..bytes.len() {
        assert!(codec::decode(
            &bytes[..length],
            Limits::default(),
            &mut DecodeBudget::new(BudgetLimits::default())?
        )
        .is_err());
    }
    let mut malformed = bytes.to_vec();
    let tail = malformed
        .windows(3)
        .position(|window| window == [0x81, 1, b'f'])
        .ok_or("terminal component bytes missing")?;
    malformed[tail] = 0x80;
    assert!(codec::decode(
        &malformed,
        Limits::default(),
        &mut DecodeBudget::new(BudgetLimits::default())?
    )
    .is_err());
    Ok(())
}

#[test]
fn selected_variables_cannot_masquerade_as_control_diagnostics() -> Result<()> {
    let information = InformationReport {
        access: VariableAccess::Explicit(vec![VariableDefinition {
            name: ObjectName::Vmd(Cow::Borrowed("LastApplError")),
            alternate_access: Some(AlternateAccess {
                entries: vec![Entry {
                    component_name: None,
                    selection: Selection::Index(0),
                    nested: None,
                }],
            }),
        }]),
        results: vec![AccessResult::Success(Data::Boolean(false))],
    };
    let error = control::classify(information)
        .err()
        .ok_or("selected control diagnostic accepted")?;
    assert!(error
        .to_string()
        .contains("cannot select alternate variable access"));
    Ok(())
}
