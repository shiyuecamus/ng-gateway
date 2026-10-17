//! Reference values preserve normative context, NULL, source origin and positional structure.
use ng_proto_iec61850::engineering::mapping::{
    Component, Error, Input, Origin, Reference, Rules, Syntax, Target,
};
use std::error::Error as StdError;

#[test]
fn same_wire_strings_preserve_distinct_acsi_and_mms_reference_meanings(
) -> Result<(), Box<dyn StdError>> {
    for (syntax, origin, value, expected) in [
        (
            Syntax::Acsi,
            Origin::Declaration,
            "@1LD",
            Target::IedRelative {
                instance: "1LD",
                logical_node: None,
                path: "",
            },
        ),
        (
            Syntax::Acsi,
            Origin::Observation,
            "/ABC.xyz",
            Target::AcsiServer { path: "ABC.xyz" },
        ),
        (
            Syntax::Acsi,
            Origin::Observation,
            "@/DataSet5",
            Target::AcsiAssociation { path: "DataSet5" },
        ),
        (
            Syntax::Acsi,
            Origin::Observation,
            "Plant",
            Target::Acsi {
                domain: "Plant",
                logical_node: None,
                path: "",
            },
        ),
        (
            Syntax::Acsi,
            Origin::Observation,
            "Plant/LLN0",
            Target::Acsi {
                domain: "Plant",
                logical_node: Some("LLN0"),
                path: "",
            },
        ),
        (
            Syntax::Acsi,
            Origin::Observation,
            "Plant/GGIO1.Ind.sub(0).stVal",
            Target::Acsi {
                domain: "Plant",
                logical_node: Some("GGIO1"),
                path: "Ind.sub(0).stVal",
            },
        ),
        (
            Syntax::Acsi,
            Origin::Declaration,
            "@LD0/LLN0",
            Target::IedRelative {
                instance: "LD0",
                logical_node: Some("LLN0"),
                path: "",
            },
        ),
        (
            Syntax::Acsi,
            Origin::Declaration,
            "@LD0",
            Target::IedRelative {
                instance: "LD0",
                logical_node: None,
                path: "",
            },
        ),
        (
            Syntax::Mms,
            Origin::Observation,
            "1_Domain/_Events$1",
            Target::MmsDomain {
                domain: "1_Domain",
                item: "_Events$1",
            },
        ),
        (
            Syntax::Acsi,
            Origin::Observation,
            "Plant/GGIO123456789012.Ind",
            Target::Acsi {
                domain: "Plant",
                logical_node: Some("GGIO123456789012"),
                path: "Ind",
            },
        ),
        (
            Syntax::Mms,
            Origin::Observation,
            "Plant/LLN0$RP$events",
            Target::MmsDomain {
                domain: "Plant",
                item: "LLN0$RP$events",
            },
        ),
        (
            Syntax::Mms,
            Origin::Observation,
            "@Events",
            Target::MmsAssociation { item: "Events" },
        ),
        (
            Syntax::Mms,
            Origin::Observation,
            "/DeviceStatus",
            Target::MmsVmd {
                item: "DeviceStatus",
            },
        ),
    ] {
        let parsed = Reference::try_from(Input {
            rules: Rules::Iec81Edition2,
            syntax,
            origin,
            value,
        })?;
        assert_eq!(parsed.original(), value);
        assert_eq!(parsed.target(), expected);
    }
    for syntax in [Syntax::Acsi, Syntax::Mms] {
        assert_eq!(
            Reference::try_from(Input {
                rules: Rules::Iec81Edition2,
                syntax,
                origin: Origin::Observation,
                value: ""
            })?
            .target(),
            Target::Null
        );
    }
    let component = Component::try_from("mag(0)(4294967295)")?;
    assert_eq!(component.name(), "mag");
    assert_eq!(component.indices().collect::<Vec<_>>(), [0, u32::MAX]);
    let parsed = Reference::try_from(Input {
        rules: Rules::Iec81Edition2,
        syntax: Syntax::Acsi,
        origin: Origin::Observation,
        value: "Plant/GGIO1.Vector.mag(0)(1).f",
    })?;
    let components = parsed.components().collect::<Vec<_>>();
    assert_eq!(
        components.iter().map(Component::name).collect::<Vec<_>>(),
        ["Vector", "mag", "f"]
    );
    assert_eq!(components[1].indices().collect::<Vec<_>>(), [0, 1]);
    for value in [
        "a()",
        "a(-1)",
        "a(+1)",
        "a(4294967296)",
        "a((1))",
        "a(1)x",
        "a(1",
        "a1)",
    ] {
        assert!(
            Component::try_from(value).is_err(),
            "invalid selector accepted: {value}"
        );
    }
    Ok(())
}
#[test]
fn wrong_context_empty_names_and_reference_bounds_never_become_aliases(
) -> Result<(), Box<dyn StdError>> {
    for (syntax, origin, value) in [
        (Syntax::Acsi, Origin::Observation, "@LD0"),
        (Syntax::Acsi, Origin::Observation, "Plant/LLN0$RP$events"),
        (Syntax::Mms, Origin::Observation, "Plant/LLN0.Events"),
        (Syntax::Acsi, Origin::Observation, "Plant/"),
        (Syntax::Acsi, Origin::Observation, "Plant/LLN0."),
        (Syntax::Acsi, Origin::Observation, "Plant/LLN0..Ind"),
        (Syntax::Acsi, Origin::Observation, "1Plant/LLN0"),
        (
            Syntax::Acsi,
            Origin::Observation,
            "Plant/GGIO1234567890123.Ind",
        ),
        (
            Syntax::Acsi,
            Origin::Observation,
            "Plant/ThisLogicalNodeNameIsTooLong",
        ),
        (Syntax::Mms, Origin::Observation, "@"),
        (Syntax::Mms, Origin::Observation, "Plant//LLN0"),
        (Syntax::Mms, Origin::Observation, "Plant/LLN0@RP"),
        (Syntax::Acsi, Origin::Observation, "Plant /LLN0"),
        (Syntax::Acsi, Origin::Observation, "Plant/逻辑节点"),
    ] {
        assert!(
            Reference::try_from(Input {
                rules: Rules::Iec81Edition2,
                syntax,
                origin,
                value
            })
            .is_err(),
            "invalid context/reference accepted: {value}"
        );
    }
    let domain = "A".repeat(64);
    let item = "B".repeat(64);
    let valid = format!("{domain}/{item}");
    assert!(Reference::try_from(Input {
        rules: Rules::Iec81Edition2,
        syntax: Syntax::Mms,
        origin: Origin::Observation,
        value: &valid
    })
    .is_ok());
    let over = format!("{valid}X");
    assert_eq!(
        Reference::try_from(Input {
            rules: Rules::Iec81Edition2,
            syntax: Syntax::Mms,
            origin: Origin::Observation,
            value: &over
        }),
        Err(Error::Length)
    );
    Ok(())
}
