//! Presence semantics require exact original scope, usage column and predicate evidence.

use ng_proto_iec61850::nsd::{
    presence::{
        Assessment, Evidence, Fact, Group, Instances, Observation, Outcome, Requirement, Rule,
        RuleSet, Usage, Violation,
    },
    set::{Limits as SetLimits, NamespaceSet},
    Document, Error, Kind, Limits, Role,
};
use std::{env, error::Error as StdError, fs, path::PathBuf};

/// A synthetic original uses actual NSD syntax and an explicit semantic rule owner identity.
fn parse(id: &str, body: &str) -> Result<Document, Error> {
    parse_revision(id, body, 'B')
}

fn parse_revision(id: &str, body: &str, revision: char) -> Result<Document, Error> {
    let xml = format!(
        r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="{id}" version="2007" revision="B" release="6"><Copyright><Notice>Synthetic presence source</Notice><License uri="https://example.invalid/license" kind="Private"/></Copyright><BasicTypes><BasicType name="BOOLEAN"/></BasicTypes><FunctionalConstraints><FunctionalConstraint abbreviation="ST"/></FunctionalConstraints><PresenceConditions><PresenceCondition name="M"/><PresenceCondition name="O"/><PresenceCondition name="F"/><PresenceCondition name="na"/><PresenceCondition name="Mmulti"/><PresenceCondition name="Omulti"/><PresenceCondition name="MmultiRange" argument="min, max"/><PresenceCondition name="OmultiRange" argument="min, max"/><PresenceCondition name="MF" argument="sibling"/><PresenceCondition name="MO" argument="sibling"/><PresenceCondition name="OM" argument="sibling"/><PresenceCondition name="FM" argument="sibling"/><PresenceCondition name="MOcond" argument="condID"/><PresenceCondition name="MFcond" argument="condID"/><PresenceCondition name="OFcond" argument="condID"/><PresenceCondition name="AtLeastOne" argument="n"/><PresenceCondition name="AtMostOne"/><PresenceCondition name="AllOrNonePerGroup" argument="n"/><PresenceCondition name="AllOnlyOneGroup" argument="n"/><PresenceCondition name="MOln0"/><PresenceCondition name="MmultiF" argument="sibling"/><PresenceCondition name="MOlnNs"/><PresenceCondition name="MOsbo"/><PresenceCondition name="MOenhanced"/><PresenceCondition name="MFsubst"/><PresenceCondition name="MOdataNs"/><PresenceCondition name="MONamPlt"/><PresenceCondition name="MFsbo"/></PresenceConditions><CDCs><CDC name="SPS"><DataAttribute name="stVal" type="BOOLEAN" fc="ST"/></CDC></CDCs><LNClasses><LNClass name="GGIO">{body}</LNClass></LNClasses></NS>"#
    );
    Document::parse(
        xml.replace(
            "revision=\"B\" release=\"6\"",
            &format!("revision=\"{revision}\" release=\"6\""),
        )
        .as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )
}

/// The member is borrowed from its actual admitted class, never caller-constructed text.
fn member<'original>(
    doc: &'original Document,
    name: &str,
) -> Result<ng_proto_iec61850::nsd::Definition<'original>, Box<dyn StdError>> {
    doc.definition(Kind::LnClass, "GGIO", None)
        .ok_or("missing class")?
        .children()
        .find(|field| field.attribute("name") == Some(name))
        .ok_or_else(|| "missing member".into())
}

/// Unconditional rules and normal/statistical columns preserve distinct semantics.
#[test]
fn exact_presence_scope_and_independent_usage_do_not_default_unknown_to_optional(
) -> Result<(), Box<dyn StdError>> {
    let doc = parse(
        "IEC 61850-7-2",
        r#"<DataObject name="Single" type="SPS"/><DataObject name="Normal" type="SPS" presCond="O" dsPresCond="na"/><DataObject name="Multi" type="SPS" presCond="Mmulti" dsPresCond="Omulti"/><DataObject name="Context" type="SPS" presCond="MOln0"/>"#,
    )?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    for (name, usage, expected) in [
        (
            "Single",
            Usage::Normal,
            Outcome::Single(Requirement::Mandatory),
        ),
        (
            "Normal",
            Usage::Normal,
            Outcome::Single(Requirement::Optional),
        ),
        ("Normal", Usage::DerivedStatistics, Outcome::NotApplicable),
        (
            "Multi",
            Usage::Normal,
            Outcome::Numbered {
                mandatory: true,
                minimum: 1,
                maximum: None,
            },
        ),
        (
            "Multi",
            Usage::DerivedStatistics,
            Outcome::Numbered {
                mandatory: false,
                minimum: 1,
                maximum: None,
            },
        ),
        ("Context", Usage::Normal, Outcome::Unknown),
    ] {
        let condition = set.presence(
            member(&doc, name)?,
            usage,
            RuleSet::Tr9010Edition1,
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert_eq!(condition.evaluate(Evidence::Unknown)?, expected);
        assert_eq!(condition.member.component(), doc.identity().component());
    }
    let private = parse("Private", r#"<DataObject name="Single" type="SPS"/>"#)?;
    let private_set = NamespaceSet::resolve([&private], [], SetLimits::default(), &mut || Ok(()))?;
    let condition = private_set.presence(
        member(&private, "Single")?,
        Usage::Normal,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert_eq!(condition.rule, Rule::Context { name: "M" });
    assert_eq!(condition.evaluate(Evidence::Unknown)?, Outcome::Unknown);
    assert!(matches!(
        set.presence(
            member(&private, "Single")?,
            Usage::Normal,
            RuleSet::Tr9010Edition1,
            SetLimits::default(),
            &mut || Ok(())
        ),
        Err(Error::Reference { .. })
    ));
    Ok(())
}

/// Predicate identity and unknown evidence are part of evaluation, not operator-selected booleans.
#[test]
fn sibling_and_text_predicates_require_their_exact_original_identity(
) -> Result<(), Box<dyn StdError>> {
    let doc = parse(
        "IEC 61850-7-2",
        r#"<DataObject name="Sibling" type="SPS" presCond="O"/><DataObject name="Dependent" type="SPS" presCond="MF" presCondArgs="Sibling"/><DataObject name="Text" type="SPS" presCond="MOcond" presCondArgs="2"/>"#,
    )?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let condition = set.presence(
        member(&doc, "Dependent")?,
        Usage::Normal,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert_eq!(condition.evaluate(Evidence::Unknown)?, Outcome::Unknown);
    assert_eq!(
        condition.evaluate(Evidence::Sibling {
            name: "Sibling",
            fact: Fact::True
        })?,
        Outcome::Single(Requirement::Mandatory)
    );
    assert_eq!(
        condition.evaluate(Evidence::Sibling {
            name: "Sibling",
            fact: Fact::False
        })?,
        Outcome::Single(Requirement::Forbidden)
    );
    assert!(matches!(
        condition.evaluate(Evidence::Sibling {
            name: "Other",
            fact: Fact::True
        }),
        Err(Error::Reference { .. })
    ));
    let condition = set.presence(
        member(&doc, "Text")?,
        Usage::Normal,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert_eq!(condition.arguments, Some("2"));
    assert_eq!(
        condition.evaluate(Evidence::Text {
            condition: 2,
            documentation: None,
            fact: Fact::False
        })?,
        Outcome::Single(Requirement::Optional)
    );
    assert!(matches!(
        condition.evaluate(Evidence::Text {
            condition: 3,
            documentation: None,
            fact: Fact::True
        }),
        Err(Error::Reference { .. })
    ));
    Ok(())
}

/// Numbering bounds/groups preserve complete obligations and invalid argument shapes fail closed.
#[test]
fn range_group_arguments_and_complete_query_authority_are_bounded() -> Result<(), Box<dyn StdError>>
{
    let doc = parse(
        "IEC 61850-7-2",
        r#"<DataObject name="Range" type="SPS" presCond="MmultiRange" presCondArgs=" 2, 19 "/><DataObject name="Group" type="SPS" presCond="AtLeastOne" presCondArgs="4"/>"#,
    )?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let mut calls = 0;
    let condition = set.presence(
        member(&doc, "Range")?,
        Usage::Normal,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || {
            calls += 1;
            Ok(())
        },
    )?;
    assert_eq!(
        condition.evaluate(Evidence::Unknown)?,
        Outcome::Numbered {
            mandatory: true,
            minimum: 2,
            maximum: Some(19)
        }
    );
    assert_eq!(
        set.presence(
            member(&doc, "Group")?,
            Usage::Normal,
            RuleSet::Tr9010Edition1,
            SetLimits::default(),
            &mut || Ok(())
        )?
        .evaluate(Evidence::Unknown)?,
        Outcome::Group {
            condition: Group::AtLeastOne,
            number: Some(4)
        }
    );
    let mut now = 0;
    assert!(matches!(
        set.presence(
            member(&doc, "Range")?,
            Usage::Normal,
            RuleSet::Tr9010Edition1,
            SetLimits::default(),
            &mut || {
                now += 1;
                if now == calls {
                    Err(Error::Cancelled)
                } else {
                    Ok(())
                }
            }
        ),
        Err(Error::Cancelled)
    ));
    for args in ["0,19", "19,2", "2,19,20", "+2,19", "&#xA0;2,19"] {
        let bad = parse(
            "IEC 61850-7-2",
            &format!(
                r#"<DataObject name="Range" type="SPS" presCond="MmultiRange" presCondArgs="{args}"/>"#
            ),
        )?;
        let set = NamespaceSet::resolve([&bad], [], SetLimits::default(), &mut || Ok(()))?;
        assert!(matches!(
            set.presence(
                member(&bad, "Range")?,
                Usage::Normal,
                RuleSet::Tr9010Edition1,
                SetLimits::default(),
                &mut || Ok(())
            ),
            Err(Error::Reference { .. })
        ));
    }
    Ok(())
}

/// Actual originals keep GGIO ordinary and derived-statistical condition facts independently pinned.
#[test]
#[ignore = "requires independently downloaded immutable IEC original models"]
fn original_b6_presence_columns_keep_exact_condition_owner_and_unknown_context(
) -> Result<(), Box<dyn StdError>> {
    let root = PathBuf::from(env::var("NG_IEC61850_NSD_COMPONENT_DIR")?);
    let mut docs = Vec::new();
    for part in ["7-2", "7-3"] {
        let bytes = fs::read(root.join(format!(
            "IEC_61850-{part}.NSD.2007B6.Light/IEC_61850-{part}_2007B6.nsd"
        )))?;
        docs.push(Document::parse(
            &bytes,
            Role::Data,
            Limits::default(),
            &mut || Ok(()),
        )?);
    }
    let set = NamespaceSet::resolve(&docs, [], SetLimits::default(), &mut || Ok(()))?;
    let cdc = docs[1]
        .definition(Kind::Cdc, "LPL", None)
        .ok_or("missing LPL")?;
    let field = cdc
        .children()
        .find(|field| field.attribute("name") == Some("lnNs"))
        .ok_or("missing lnNs")?;
    let condition = set.presence(
        field,
        Usage::Normal,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert_eq!(
        condition.definition.component(),
        docs[0].identity().component()
    );
    assert!(matches!(condition.rule, Rule::Named { name: "MOlnNs", .. }));
    assert_eq!(condition.evaluate(Evidence::Unknown)?, Outcome::Unknown);
    assert!(matches!(
        set.presence(
            field,
            Usage::DerivedStatistics,
            RuleSet::Tr9010Edition1,
            SetLimits::default(),
            &mut || Ok(())
        ),
        Err(Error::Reference { .. })
    ));
    Ok(())
}

/// The amended sample does not borrow older forbidden branches or interpret unsupported names.
#[test]
#[ignore = "requires independently downloaded immutable IEC original models"]
fn actual_b6_cdc_conditions_use_the_amended_optional_branch() -> Result<(), Box<dyn StdError>> {
    let root = PathBuf::from(env::var("NG_IEC61850_NSD_COMPONENT_DIR")?);
    let docs = ["7-2", "7-3"].map(|part| {
        let bytes = fs::read(root.join(format!(
            "IEC_61850-{part}.NSD.2007B6.Light/IEC_61850-{part}_2007B6.nsd"
        )))?;
        Ok::<_, Box<dyn StdError>>(Document::parse(
            &bytes,
            Role::Data,
            Limits::default(),
            &mut || Ok(()),
        )?)
    });
    let [acsi, cdc] = docs;
    let docs = [acsi?, cdc?];
    let set = NamespaceSet::resolve(&docs, [], SetLimits::default(), &mut || Ok(()))?;
    let original = docs[1].definition(Kind::Cdc, "DPC", None).ok_or("DPC")?;
    for (field, name) in [
        ("stSeld", "MOsbo"),
        ("sboTimeout", "MOsbo"),
        ("operTimeout", "MOenhanced"),
    ] {
        let field = original
            .children()
            .find(|value| value.attribute("name") == Some(field))
            .ok_or("control field")?;
        let condition = set.presence(
            field,
            Usage::Normal,
            RuleSet::Iec71Amendment2020,
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert_eq!(
            condition.definition.component(),
            docs[0].identity().component()
        );
        assert_eq!(condition.member.component(), docs[1].identity().component());
        assert_eq!(
            condition.evaluate(Evidence::Named {
                name,
                fact: Fact::False
            })?,
            Outcome::Single(Requirement::Optional)
        );
        assert_eq!(
            condition.evaluate(Evidence::Named {
                name,
                fact: Fact::True
            })?,
            Outcome::Single(Requirement::Mandatory)
        );
        assert_eq!(condition.evaluate(Evidence::Unknown)?, Outcome::Unknown);
    }
    for (class, dependent, sibling) in [
        ("APC", "dbRef", "db"),
        ("BAC", "dbRef", "db"),
        ("MV", "rangeC", "range"),
        ("CMV", "rangeC", "range"),
    ] {
        let original = docs[1].definition(Kind::Cdc, class, None).ok_or(class)?;
        let scope = set.presence_scope(
            original,
            Usage::Normal,
            RuleSet::Iec71Amendment2020,
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        let condition = scope
            .conditions()
            .iter()
            .find(|value| value.member.attribute("name") == Some(dependent))
            .ok_or(dependent)?;
        assert_eq!(
            condition.definition.component(),
            docs[0].identity().component()
        );
        assert_eq!(condition.member.component(), docs[1].identity().component());
        assert_eq!(condition.arguments, Some(sibling));
        assert_eq!(
            condition.evaluate(Evidence::Sibling {
                name: sibling,
                fact: Fact::False
            })?,
            Outcome::Single(Requirement::Optional)
        );
        assert_eq!(
            condition.evaluate(Evidence::Sibling {
                name: sibling,
                fact: Fact::True
            })?,
            Outcome::Single(Requirement::Mandatory)
        );
        assert_eq!(condition.evaluate(Evidence::Unknown)?, Outcome::Unknown);
        for sibling_instances in [
            Instances::Single(1),
            Instances::Single(0),
            Instances::Unknown,
        ] {
            let observations: Vec<_> = scope
                .conditions()
                .iter()
                .map(|condition| Observation {
                    member: condition.member,
                    instances: match condition.member.attribute("name") {
                        Some(name) if name == sibling => sibling_instances,
                        Some(name) if name == dependent => Instances::Single(0),
                        _ => Instances::Unknown,
                    },
                    evidence: Evidence::Unknown,
                })
                .collect();
            let assessment = scope.validate(&observations, SetLimits::default(), &mut || Ok(()))?;
            if matches!(sibling_instances, Instances::Single(1)) {
                assert!(matches!(
                    assessment,
                    Assessment::Violated { member, violation: Violation::Missing }
                        if member.attribute("name") == Some(dependent)
                ));
            } else {
                assert!(matches!(assessment, Assessment::Indeterminate));
            }
        }
    }
    Ok(())
}

/// The amended sample does not borrow older forbidden branches or interpret unsupported names.
#[test]
fn amended_condition_subset_preserves_optional_false_and_original_applicability(
) -> Result<(), Box<dyn StdError>> {
    let body = r#"<DataObject name="Selected" type="SPS" presCond="MOsbo"/><DataObject name="Enhanced" type="SPS" presCond="MOenhanced"/><DataObject name="Substituted" type="SPS" presCond="MFsubst"/><DataObject name="Namespace" type="SPS" presCond="MOdataNs"/><DataObject name="Unsupported" type="SPS" presCond="MONamPlt"/><DataObject name="OldName" type="SPS" presCond="MFsbo"/>"#;
    let doc = parse("IEC 61850-7-2", body)?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    assert!(matches!(
        set.presence(
            member(&doc, "Selected")?,
            Usage::Normal,
            RuleSet::Tr9010Edition1,
            SetLimits::default(),
            &mut || Ok(())
        )?
        .rule,
        Rule::Context { name: "MOsbo" }
    ));
    for (field, name, absent) in [
        ("Selected", "MOsbo", Requirement::Optional),
        ("Enhanced", "MOenhanced", Requirement::Optional),
        ("Substituted", "MFsubst", Requirement::Forbidden),
        ("Namespace", "MOdataNs", Requirement::Optional),
    ] {
        let condition = set.presence(
            member(&doc, field)?,
            Usage::Normal,
            RuleSet::Iec71Amendment2020,
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        for (fact, outcome) in [
            (Fact::True, Outcome::Single(Requirement::Mandatory)),
            (Fact::False, Outcome::Single(absent)),
            (Fact::Unknown, Outcome::Unknown),
        ] {
            assert_eq!(condition.evaluate(Evidence::Named { name, fact })?, outcome);
        }
        assert!(matches!(
            condition.evaluate(Evidence::Named {
                name: "other",
                fact: Fact::True
            }),
            Err(Error::Reference { .. })
        ));
    }
    for field in ["Unsupported", "OldName"] {
        let condition = set.presence(
            member(&doc, field)?,
            Usage::Normal,
            RuleSet::Iec71Amendment2020,
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert!(matches!(condition.rule, Rule::Context { .. }));
        assert_eq!(condition.evaluate(Evidence::Unknown)?, Outcome::Unknown);
    }
    let private = parse("Vendor", body)?;
    let private_set = NamespaceSet::resolve([&private], [], SetLimits::default(), &mut || Ok(()))?;
    assert!(matches!(
        private_set
            .presence(
                member(&private, "Selected")?,
                Usage::Normal,
                RuleSet::Iec71Amendment2020,
                SetLimits::default(),
                &mut || Ok(())
            )?
            .rule,
        Rule::Context { name: "MOsbo" }
    ));
    let unamended = parse_revision("IEC 61850-7-2", body, 'A')?;
    let unamended_set =
        NamespaceSet::resolve([&unamended], [], SetLimits::default(), &mut || Ok(()))?;
    assert!(matches!(
        unamended_set
            .presence(
                member(&unamended, "Selected")?,
                Usage::Normal,
                RuleSet::Iec71Amendment2020,
                SetLimits::default(),
                &mut || Ok(())
            )?
            .rule,
        Rule::Context { name: "MOsbo" }
    ));
    Ok(())
}

/// Similar names in another original do not confer amended sibling semantics.
#[test]
fn amended_mo_requires_the_amended_standard_condition_owner() -> Result<(), Box<dyn StdError>> {
    let body = r#"<DataObject name="Sibling" type="SPS" presCond="O"/><DataObject name="Dependent" type="SPS" presCond="MO" presCondArgs="Sibling"/>"#;
    for (id, revision) in [("Vendor", 'B'), ("IEC 61850-7-2", 'A')] {
        let doc = parse_revision(id, body, revision)?;
        let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
        let condition = set.presence(
            member(&doc, "Dependent")?,
            Usage::Normal,
            RuleSet::Iec71Amendment2020,
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert!(matches!(condition.rule, Rule::Context { name: "MO" }));
        assert_eq!(condition.evaluate(Evidence::Unknown)?, Outcome::Unknown);
    }
    Ok(())
}

/// A complete scope derives sibling facts from observations and rejects identity/subset substitution.
#[test]
fn complete_scope_derives_sibling_facts_and_checks_numbered_instances(
) -> Result<(), Box<dyn StdError>> {
    let doc = parse(
        "IEC 61850-7-2",
        r#"<DataObject name="Sibling" type="SPS" presCond="O"/><DataObject name="Dependent" type="SPS" presCond="MmultiF" presCondArgs="Sibling"/>"#,
    )?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let class = doc
        .definition(Kind::LnClass, "GGIO", None)
        .ok_or("missing GGIO")?;
    let scope = set.presence_scope(
        class,
        Usage::Normal,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    for (instances, expected) in [
        ([Instances::Single(1), Instances::Numbered(&[1, 7])], None),
        ([Instances::Single(0), Instances::Numbered(&[])], None),
        (
            [Instances::Single(1), Instances::Numbered(&[])],
            Some(Violation::Missing),
        ),
        (
            [Instances::Single(0), Instances::Numbered(&[1])],
            Some(Violation::Forbidden),
        ),
        (
            [Instances::Single(1), Instances::Numbered(&[0])],
            Some(Violation::Numbering),
        ),
        (
            [Instances::Single(1), Instances::Numbered(&[1, 1])],
            Some(Violation::Numbering),
        ),
        (
            [Instances::Single(1), Instances::Numbered(&[7, 1])],
            Some(Violation::Numbering),
        ),
        (
            [Instances::Single(1), Instances::Single(1)],
            Some(Violation::Numbering),
        ),
        (
            [Instances::Single(2), Instances::Numbered(&[1])],
            Some(Violation::Cardinality),
        ),
    ] {
        let observations: Vec<_> = scope
            .conditions()
            .iter()
            .zip(instances)
            .map(|(condition, instances)| Observation {
                member: condition.member,
                instances,
                evidence: Evidence::Unknown,
            })
            .collect();
        match (
            scope.validate(&observations, SetLimits::default(), &mut || Ok(()))?,
            expected,
        ) {
            (Assessment::Satisfied, None) => {}
            (Assessment::Violated { violation, .. }, Some(expected)) => {
                assert_eq!(violation, expected)
            }
            _ => return Err("unexpected complete scope assessment".into()),
        }
    }
    let mut observations: Vec<_> = scope
        .conditions()
        .iter()
        .map(|condition| Observation {
            member: condition.member,
            instances: Instances::Unknown,
            evidence: Evidence::Unknown,
        })
        .collect();
    assert!(matches!(
        scope.validate(&observations, SetLimits::default(), &mut || Ok(()))?,
        Assessment::Indeterminate
    ));
    assert!(matches!(
        scope.validate(&observations[..1], SetLimits::default(), &mut || Ok(())),
        Err(Error::Reference { .. })
    ));
    observations[1].evidence = Evidence::Sibling {
        name: "Sibling",
        fact: Fact::True,
    };
    assert!(matches!(
        scope.validate(&observations, SetLimits::default(), &mut || Ok(())),
        Err(Error::Reference { .. })
    ));
    observations[1].evidence = Evidence::Unknown;
    observations.swap(0, 1);
    assert!(matches!(
        scope.validate(&observations, SetLimits::default(), &mut || Ok(())),
        Err(Error::Reference { .. })
    ));
    Ok(())
}

/// Numbered ranges constrain actual numbers rather than the number of elements.
#[test]
fn instance_range_and_non_applicable_presence_keep_distinct_requirements(
) -> Result<(), Box<dyn StdError>> {
    let doc = parse(
        "IEC 61850-7-2",
        r#"<DataObject name="Range" type="SPS" presCond="MmultiRange" presCondArgs="2,19"/><DataObject name="Stat" type="SPS" presCond="O" dsPresCond="na"/>"#,
    )?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let class = doc
        .definition(Kind::LnClass, "GGIO", None)
        .ok_or("missing GGIO")?;
    let scope = set.presence_scope(
        class,
        Usage::Normal,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    for numbers in [&[1][..], &[20], &[2, 20]] {
        let observations = [
            Observation {
                member: scope.conditions()[0].member,
                instances: Instances::Numbered(numbers),
                evidence: Evidence::Unknown,
            },
            Observation {
                member: scope.conditions()[1].member,
                instances: Instances::Single(0),
                evidence: Evidence::Unknown,
            },
        ];
        assert!(matches!(
            scope.validate(&observations, SetLimits::default(), &mut || Ok(()))?,
            Assessment::Violated {
                violation: Violation::Numbering,
                ..
            }
        ));
    }
    let observations = [
        Observation {
            member: scope.conditions()[0].member,
            instances: Instances::Numbered(&[2, 19]),
            evidence: Evidence::Unknown,
        },
        Observation {
            member: scope.conditions()[1].member,
            instances: Instances::Single(0),
            evidence: Evidence::Unknown,
        },
    ];
    assert!(matches!(
        scope.validate(&observations, SetLimits::default(), &mut || Ok(()))?,
        Assessment::Satisfied
    ));
    let scope = set.presence_scope(
        class,
        Usage::DerivedStatistics,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    let observations = [
        Observation {
            member: scope.conditions()[0].member,
            instances: Instances::Single(1),
            evidence: Evidence::Unknown,
        },
        Observation {
            member: scope.conditions()[1].member,
            instances: Instances::Single(1),
            evidence: Evidence::Unknown,
        },
    ];
    assert!(matches!(
        scope.validate(&observations, SetLimits::default(), &mut || Ok(()))?,
        Assessment::Violated {
            violation: Violation::Forbidden,
            ..
        }
    ));
    Ok(())
}

/// All marked siblings/groups are retained, including absent/unknown entries and competing groups.
#[test]
fn complete_group_membership_cannot_pass_from_a_partial_observation(
) -> Result<(), Box<dyn StdError>> {
    for (rule, values, satisfied) in [
        ("AtLeastOne", [1, 0, 0, 1], true),
        ("AtLeastOne", [1, 0, 0, 0], false),
        ("AtMostOne", [1, 0, 0, 0], true),
        ("AtMostOne", [1, 0, 0, 1], false),
        ("AllOrNonePerGroup", [1, 1, 0, 0], true),
        ("AllOrNonePerGroup", [0, 0, 0, 0], true),
        ("AllOrNonePerGroup", [1, 0, 0, 0], false),
        ("AllOnlyOneGroup", [1, 1, 0, 0], true),
        ("AllOnlyOneGroup", [0, 0, 1, 1], true),
        ("AllOnlyOneGroup", [0, 0, 0, 0], false),
        ("AllOnlyOneGroup", [1, 1, 1, 1], false),
        ("AllOnlyOneGroup", [1, 0, 0, 0], false),
    ] {
        let body: String = (0..4)
            .map(|index| {
                let args = if rule == "AtMostOne" {
                    String::new()
                } else {
                    format!(r#" presCondArgs="{}""#, index / 2 + 1)
                };
                format!(r#"<DataObject name="Field{index}" type="SPS" presCond="{rule}"{args}/>"#)
            })
            .collect();
        let doc = parse("IEC 61850-7-2", &body)?;
        let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
        let scope = set.presence_scope(
            doc.definition(Kind::LnClass, "GGIO", None)
                .ok_or("missing class")?,
            Usage::Normal,
            RuleSet::Tr9010Edition1,
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        let observations: Vec<_> = scope
            .conditions()
            .iter()
            .zip(values)
            .map(|(condition, value)| Observation {
                member: condition.member,
                instances: Instances::Single(value),
                evidence: Evidence::Unknown,
            })
            .collect();
        match scope.validate(&observations, SetLimits::default(), &mut || Ok(()))? {
            Assessment::Satisfied => assert!(satisfied, "{rule}"),
            Assessment::Violated {
                violation: Violation::Group,
                ..
            } => assert!(!satisfied, "{rule}"),
            _ => return Err("unexpected group assessment".into()),
        }
        let observations: Vec<_> = scope
            .conditions()
            .iter()
            .map(|condition| Observation {
                member: condition.member,
                instances: Instances::Unknown,
                evidence: Evidence::Unknown,
            })
            .collect();
        assert!(matches!(
            scope.validate(&observations, SetLimits::default(), &mut || Ok(()))?,
            Assessment::Indeterminate
        ));
        assert!(matches!(
            scope.validate(&observations[..3], SetLimits::default(), &mut || Ok(())),
            Err(Error::Reference { .. })
        ));
    }
    Ok(())
}

/// Known named rules retain exact predicate keys; unverified newer rules stay unknown.
#[test]
fn verified_named_predicates_do_not_invent_newer_condition_semantics(
) -> Result<(), Box<dyn StdError>> {
    let doc = parse(
        "IEC 61850-7-2",
        r#"<DataObject name="Context" type="SPS" presCond="MOln0"/><DataObject name="Newer" type="SPS" presCond="MOsbo"/>"#,
    )?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let condition = set.presence(
        member(&doc, "Context")?,
        Usage::Normal,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    for (fact, expected) in [
        (Fact::True, Outcome::Single(Requirement::Mandatory)),
        (Fact::False, Outcome::Single(Requirement::Optional)),
        (Fact::Unknown, Outcome::Unknown),
    ] {
        assert_eq!(
            condition.evaluate(Evidence::Named {
                name: "MOln0",
                fact
            })?,
            expected
        );
    }
    assert!(matches!(
        condition.evaluate(Evidence::Named {
            name: "MFln0",
            fact: Fact::True
        }),
        Err(Error::Reference { .. })
    ));
    let condition = set.presence(
        member(&doc, "Newer")?,
        Usage::Normal,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert_eq!(condition.rule, Rule::Context { name: "MOsbo" });
    assert_eq!(condition.evaluate(Evidence::Unknown)?, Outcome::Unknown);
    Ok(())
}

/// Both outcomes of each verified conditional rule preserve their published requirements.
#[test]
fn every_verified_conditional_pair_and_argument_documentation_remain_exact(
) -> Result<(), Box<dyn StdError>> {
    for (rule, present, absent) in [
        ("MF", Requirement::Mandatory, Requirement::Forbidden),
        ("MO", Requirement::Mandatory, Requirement::Optional),
        ("OM", Requirement::Optional, Requirement::Mandatory),
        ("FM", Requirement::Forbidden, Requirement::Mandatory),
        ("MOcond", Requirement::Mandatory, Requirement::Optional),
        ("MFcond", Requirement::Mandatory, Requirement::Forbidden),
        ("OFcond", Requirement::Optional, Requirement::Forbidden),
    ] {
        let text = rule.ends_with("cond");
        let args = if text { "2" } else { "Sibling" };
        let doc = parse(
            "IEC 61850-7-2",
            &format!(
                r#"<DataObject name="Sibling" type="SPS" presCond="O"/><DataObject name="Dependent" type="SPS" presCond="{rule}" presCondArgs="{args}" presCondArgsID="normal.text" dsPresCond="MOcond" dsPresCondArgs="7" dsPresCondArgsID="statistical.text"/>"#
            ),
        )?;
        let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
        let field = member(&doc, "Dependent")?;
        let condition = set.presence(
            field,
            Usage::Normal,
            RuleSet::Tr9010Edition1,
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert_eq!(condition.argument_documentation, Some("normal.text"));
        for (fact, expected) in [(Fact::True, present), (Fact::False, absent)] {
            let evidence = if text {
                Evidence::Text {
                    condition: 2,
                    documentation: Some("normal.text"),
                    fact,
                }
            } else {
                Evidence::Sibling {
                    name: "Sibling",
                    fact,
                }
            };
            assert_eq!(condition.evaluate(evidence)?, Outcome::Single(expected));
        }
        let statistical = set.presence(
            field,
            Usage::DerivedStatistics,
            RuleSet::Tr9010Edition1,
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert_eq!(statistical.argument_documentation, Some("statistical.text"));
        assert_eq!(
            statistical.evaluate(Evidence::Text {
                condition: 7,
                documentation: Some("statistical.text"),
                fact: Fact::False
            })?,
            Outcome::Single(Requirement::Optional)
        );
        assert!(matches!(
            statistical.evaluate(Evidence::Text {
                condition: 2,
                documentation: Some("statistical.text"),
                fact: Fact::True
            }),
            Err(Error::Reference { .. })
        ));
        if text {
            for documentation in [None, Some("statistical.text")] {
                assert!(matches!(
                    condition.evaluate(Evidence::Text {
                        condition: 2,
                        documentation,
                        fact: Fact::True
                    }),
                    Err(Error::Reference { .. })
                ));
            }
        }
        assert!(matches!(
            statistical.evaluate(Evidence::Text {
                condition: 7,
                documentation: Some("normal.text"),
                fact: Fact::True
            }),
            Err(Error::Reference { .. })
        ));
    }
    Ok(())
}

/// Queries, retained scope and actual instance numbering share bounded work/bytes and final cancellation.
#[test]
fn presence_scope_and_validation_preserve_complete_authority() -> Result<(), Box<dyn StdError>> {
    let doc = parse(
        "IEC 61850-7-2",
        r#"<DataObject name="Multi" type="SPS" presCond="Mmulti"/>"#,
    )?;
    let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
    let class = doc
        .definition(Kind::LnClass, "GGIO", None)
        .ok_or("missing class")?;
    for limits in [
        SetLimits {
            max_work: 1,
            ..SetLimits::default()
        },
        SetLimits {
            max_bytes: set.reserved_bytes(),
            ..SetLimits::default()
        },
    ] {
        assert!(matches!(
            set.presence_scope(
                class,
                Usage::Normal,
                RuleSet::Tr9010Edition1,
                limits,
                &mut || Ok(())
            ),
            Err(Error::Capacity { .. })
        ));
    }
    let mut calls = 0;
    let scope = set.presence_scope(
        class,
        Usage::Normal,
        RuleSet::Tr9010Edition1,
        SetLimits::default(),
        &mut || {
            calls += 1;
            Ok(())
        },
    )?;
    let mut now = 0;
    assert!(matches!(
        set.presence_scope(
            class,
            Usage::Normal,
            RuleSet::Tr9010Edition1,
            SetLimits::default(),
            &mut || {
                now += 1;
                if now == calls {
                    Err(Error::Cancelled)
                } else {
                    Ok(())
                }
            }
        ),
        Err(Error::Cancelled)
    ));
    let observations = [Observation {
        member: scope.conditions()[0].member,
        instances: Instances::Numbered(&[1, 2, 7]),
        evidence: Evidence::Unknown,
    }];
    let mut calls = 0;
    assert!(matches!(
        scope.validate(&observations, SetLimits::default(), &mut || {
            calls += 1;
            Ok(())
        })?,
        Assessment::Satisfied
    ));
    let mut now = 0;
    assert!(matches!(
        scope.validate(&observations, SetLimits::default(), &mut || {
            now += 1;
            if now == calls {
                Err(Error::Cancelled)
            } else {
                Ok(())
            }
        }),
        Err(Error::Cancelled)
    ));
    for limits in [
        SetLimits {
            max_work: 2,
            ..SetLimits::default()
        },
        SetLimits {
            max_bytes: set.reserved_bytes(),
            ..SetLimits::default()
        },
        SetLimits {
            max_depth: 0,
            ..SetLimits::default()
        },
    ] {
        assert!(matches!(
            scope.validate(&observations, limits, &mut || Ok(())),
            Err(Error::Capacity { .. } | Error::Invalid { .. })
        ));
    }
    Ok(())
}

/// Empty ancestors retain depth, mandatory inherited members and competing original declarations.
#[test]
fn inherited_presence_scope_cannot_drop_mandatory_base_or_select_an_override(
) -> Result<(), Box<dyn StdError>> {
    for (local, conflict) in [("Local", false), ("Inherited", true)] {
        let xml = format!(
            r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="IEC 61850-7-2" version="2007" revision="B" release="6"><Copyright><Notice>Synthetic inherited presence</Notice><License uri="https://example.invalid/license" kind="Private"/></Copyright><BasicTypes><BasicType name="BOOLEAN"/></BasicTypes><FunctionalConstraints><FunctionalConstraint abbreviation="ST"/></FunctionalConstraints><PresenceConditions><PresenceCondition name="M"/><PresenceCondition name="O"/></PresenceConditions><CDCs><CDC name="SPS"><DataAttribute name="stVal" type="BOOLEAN" fc="ST"/></CDC></CDCs><LNClasses><AbstractLNClass name="Base"><DataObject name="Inherited" type="SPS"/></AbstractLNClass><AbstractLNClass name="Empty" base="Base"/><LNClass name="GGIO" base="Empty"><DataObject name="{local}" type="SPS" presCond="O"/></LNClass></LNClasses></NS>"#
        );
        let doc = Document::parse(
            xml.as_bytes(),
            Role::Data,
            Limits::default(),
            &mut || Ok(()),
        )?;
        let set = NamespaceSet::resolve([&doc], [], SetLimits::default(), &mut || Ok(()))?;
        let class = doc.definition(Kind::LnClass, "GGIO", None).ok_or("class")?;
        if conflict {
            assert!(matches!(
                set.presence_scope(
                    class,
                    Usage::Normal,
                    RuleSet::Tr9010Edition1,
                    SetLimits::default(),
                    &mut || Ok(())
                ),
                Err(Error::Duplicate { .. })
            ));
        } else {
            let scope = set.presence_scope(
                class,
                Usage::Normal,
                RuleSet::Tr9010Edition1,
                SetLimits::default(),
                &mut || Ok(()),
            )?;
            assert_eq!(scope.conditions().len(), 2);
            assert_eq!(
                scope.conditions()[1].member.attribute("name"),
                Some("Inherited")
            );
            let observations: Vec<_> = scope
                .conditions()
                .iter()
                .map(|condition| Observation {
                    member: condition.member,
                    instances: Instances::Single(0),
                    evidence: Evidence::Unknown,
                })
                .collect();
            assert!(matches!(
                scope.validate(&observations, SetLimits::default(), &mut || Ok(()))?,
                Assessment::Violated {
                    violation: Violation::Missing,
                    ..
                }
            ));
            let limits = SetLimits {
                max_depth: 2,
                ..SetLimits::default()
            };
            assert!(matches!(
                set.presence_scope(
                    class,
                    Usage::Normal,
                    RuleSet::Tr9010Edition1,
                    limits,
                    &mut || Ok(())
                ),
                Err(Error::Capacity { .. })
            ));
            assert!(matches!(
                scope.validate(&observations, limits, &mut || Ok(())),
                Err(Error::Capacity { .. })
            ));
        }
    }
    Ok(())
}
