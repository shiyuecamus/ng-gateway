//! Actual namespace values bind explicitly pinned originals while preserving independent evidence.

use ng_proto_iec61850::{
    engineering::{
        namespace::{
            observation::{Evidence, ReadEvidence, SelectionEvidence, State, TypeEvidence},
            Limits as DeclarationLimits, Selection,
        },
        observation::{Fcd, Input, Limits as ObservationLimits},
        FunctionalConstraint, Model, PathComponent,
    },
    mms::{
        codec::{TypeComponent, TypeSpecification},
        data::{AccessError, AccessResult, Data},
    },
    nsd::{
        namespace::effective::{Context, Origin as EffectiveOrigin, State as Effective},
        namespace::observed::{Comparison, ComparisonUnknown, Conflict, Reference, Unknown},
        namespace::{Level, Rules},
        set::{Limits as SetLimits, NamespaceSet},
        Document, Error, Limits, Role,
    },
    scl::{Document as SclDocument, Limits as SclLimits},
};
use std::error::Error as StdError;

fn original() -> Result<Document, Error> {
    Document::parse(br#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="Core" version="2007" revision="B" release="6" namespaceType="private"><Copyright><Notice>Synthetic observation binding</Notice><License uri="https://example.invalid/license" kind="Private"/></Copyright></NS>"#, Role::Data, Limits::default(), &mut || Ok(()))
}

/// Closed native directories can establish omitted EX fields without inventing a successful Read.
#[test]
fn complete_directory_absence_inherits_only_with_explicit_rules_and_concrete_scope(
) -> Result<(), Box<dyn StdError>> {
    use ng_proto_iec61850::engineering::{
        directory::{Page, Stream},
        observation::Variables,
        work::Work,
    };
    let original = original()?;
    let set = NamespaceSet::resolve([&original], [], SetLimits::default(), &mut || Ok(()))?;
    let declared = declaration("Core:2007B")?;
    let plate = TypeSpecification::Structure {
        packed: false,
        components: vec![TypeComponent {
            name: Some("ldNs".into()),
            specification: TypeSpecification::VisibleString(-255),
        }],
    };
    let vendor = TypeSpecification::Structure {
        packed: false,
        components: vec![TypeComponent {
            name: Some("vendor".into()),
            specification: TypeSpecification::VisibleString(-255),
        }],
    };
    let status = TypeSpecification::Structure {
        packed: false,
        components: vec![TypeComponent {
            name: Some("stVal".into()),
            specification: TypeSpecification::Boolean,
        }],
    };
    let read = AccessResult::Success(Data::Structure(vec![Data::VisibleString(
        "Core:2007B".into(),
    )]));
    let fcds = [
        Fcd {
            domain: "IEDLD",
            logical_node: "LLN0",
            object: "NamPlt",
            functional_constraint: FunctionalConstraint::Ex,
            specification: &plate,
            read: Some(&read),
        },
        Fcd {
            domain: "IEDLD",
            logical_node: "GGIO1",
            object: "NamPlt",
            functional_constraint: FunctionalConstraint::Dc,
            specification: &vendor,
            read: None,
        },
        Fcd {
            domain: "IEDLD",
            logical_node: "GGIO1",
            object: "Ind",
            functional_constraint: FunctionalConstraint::St,
            specification: &status,
            read: None,
        },
    ];
    let mut checkpoint = || Ok(());
    let mut work = Work::new(100_000, &mut checkpoint)?;
    let mut stream = Stream::new(32, 16384)?;
    stream.accept(
        Page {
            requested_after: None,
            names: &["GGIO1$DC$NamPlt", "GGIO1$ST$Ind", "LLN0$EX$NamPlt"],
            more_follows: false,
            continue_after: None,
        },
        &mut work,
    )?;
    let directory = [Variables {
        domain: "IEDLD",
        stream: &stream,
    }];
    let path = [PathComponent {
        name: "Ind".into(),
        indices: Vec::new(),
    }];
    let selection = || Selection {
        domain: "IEDLD",
        logical_node: "GGIO1",
        object: &path,
    };
    let declarations = declared.servers()[0].namespace_declarations(
        selection(),
        DeclarationLimits::default(),
        &mut || Ok(()),
    )?;
    for (closed, rules, known) in [
        (false, Some(Rules::Iec71Edition2), false),
        (true, None, false),
        (true, Some(Rules::Iec71Edition2), true),
    ] {
        let actual = Model::from_observations(
            Input {
                variable_directories: if closed { &directory } else { &[] },
                domains: &["IEDLD"],
                named_types: &[],
                data_sets: &[],
                reports: &[],
                fcds: &fcds,
            },
            ObservationLimits::default(),
        )?;
        let observations = actual.servers()[0].namespace_observations(
            selection(),
            DeclarationLimits::default(),
            &mut || Ok(()),
        )?;
        assert_eq!(observations.data.read_evidence, ReadEvidence::Unobserved);
        assert!(observations.data.value.is_none());
        let binding = set.bind_observed_namespaces(
            &declarations,
            &observations,
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        let effective = set.effective_observed_namespaces(
            &binding,
            &observations,
            Context {
                rules,
                declaration: &declarations,
            },
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert_eq!(matches!(effective.data, Effective::Known(_)), known);
        if closed {
            assert!(matches!(
                binding.data.reference,
                Reference::Unknown(Unknown::FunctionalConstraintAbsent)
            ));
        }
    }
    Ok(())
}

fn declaration(value: &str) -> Result<Model, Box<dyn StdError>> {
    let xml = format!(
        r#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="binding"/><IED name="IED"><AccessPoint name="AP"><Server><LDevice inst="LD"><LN0 lnClass="LLN0" inst="" lnType="Zero"/><LN lnClass="GGIO" inst="1" lnType="Gio"/></LDevice></Server></AccessPoint></IED><DataTypeTemplates><LNodeType id="Zero" lnClass="LLN0"><DO name="NamPlt" type="Plate"/></LNodeType><LNodeType id="Gio" lnClass="GGIO"><DO name="NamPlt" type="Plate"/><DO name="Ind" type="Sps"/></LNodeType><DOType id="Plate" cdc="LPL"><DA name="ldNs" fc="EX" bType="VisString255"><Val>Core:2007B</Val></DA></DOType><DOType id="Sps" cdc="SPS"><DA name="stVal" fc="ST" bType="BOOLEAN"/><DA name="dataNs" fc="EX" bType="VisString255"><Val>{value}</Val></DA></DOType></DataTypeTemplates></SCL>"#
    );
    Ok(SclDocument::parse(xml.as_bytes(), SclLimits::default())?.compile()?)
}

fn observed(value: &str) -> Result<Model, Box<dyn StdError>> {
    let specification = TypeSpecification::Structure {
        packed: false,
        components: vec![TypeComponent {
            name: Some("dataNs".into()),
            specification: TypeSpecification::VisibleString(-255),
        }],
    };
    let read = AccessResult::Success(Data::Structure(vec![Data::VisibleString(
        value.to_owned().into(),
    )]));
    Ok(Model::from_observations(
        Input {
            variable_directories: &[],
            domains: &["IEDLD"],
            named_types: &[],
            data_sets: &[],
            reports: &[],
            fcds: &[Fcd {
                domain: "IEDLD",
                logical_node: "GGIO1",
                object: "Ind",
                functional_constraint: FunctionalConstraint::Ex,
                specification: &specification,
                read: Some(&read),
            }],
        },
        ObservationLimits::default(),
    )?)
}

#[test]
fn actual_scalar_binds_exact_original_and_compares_only_original_lexical_values(
) -> Result<(), Box<dyn StdError>> {
    let original = original()?;
    let set = NamespaceSet::resolve([&original], [], SetLimits::default(), &mut || Ok(()))?;
    let declared = declaration("Core:2007B")?;
    let actual = observed("Core:2007B")?;
    let path = [PathComponent {
        name: "Ind".into(),
        indices: Vec::new(),
    }];
    let selection = || Selection {
        domain: "IEDLD",
        logical_node: "GGIO1",
        object: &path,
    };
    let declarations = declared.servers()[0].namespace_declarations(
        selection(),
        DeclarationLimits::default(),
        &mut || Ok(()),
    )?;
    let observations = actual.servers()[0].namespace_observations(
        selection(),
        DeclarationLimits::default(),
        &mut || Ok(()),
    )?;
    let result = set.bind_observed_namespaces(
        &declarations,
        &observations,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    let Reference::Matched(component) = result.data.reference else {
        return Err("actual original missing".into());
    };
    assert!(std::ptr::eq(
        component,
        original.identity().component().ok_or("component")?
    ));
    assert_eq!(component.release, 6);
    assert_eq!(result.data.comparison, Comparison::Agreement);
    assert!(matches!(
        result.ld.reference,
        Reference::Unknown(Unknown::TypeUnobserved)
    ));
    assert!(matches!(
        result.cdc.reference,
        Reference::Unknown(Unknown::AttributeAbsent)
    ));
    assert_eq!(
        result.cdc.comparison,
        Comparison::Unknown(ComparisonUnknown::ActualValueUnproven)
    );
    Ok(())
}

#[test]
fn missing_revision_pin_syntax_and_purpose_do_not_erase_lexical_conflicts(
) -> Result<(), Box<dyn StdError>> {
    let original = original()?;
    let set = NamespaceSet::resolve([&original], [], SetLimits::default(), &mut || Ok(()))?;
    let declared = declaration("Core:2007B")?;
    let path = [PathComponent {
        name: "Ind".into(),
        indices: Vec::new(),
    }];
    let declarations = declared.servers()[0].namespace_declarations(
        Selection {
            domain: "IEDLD",
            logical_node: "GGIO1",
            object: &path,
        },
        DeclarationLimits::default(),
        &mut || Ok(()),
    )?;
    for (value, outcome) in [
        ("Core:2007", 0),
        ("Other:2007B", 1),
        ("Core:2007b", 2),
        ("(Tr) Core:2007B", 3),
    ] {
        let actual = observed(value)?;
        let observations = actual.servers()[0].namespace_observations(
            Selection {
                domain: "IEDLD",
                logical_node: "GGIO1",
                object: &path,
            },
            DeclarationLimits::default(),
            &mut || Ok(()),
        )?;
        let result = set.bind_observed_namespaces(
            &declarations,
            &observations,
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert!(match outcome {
            0 => matches!(
                result.data.reference,
                Reference::Unknown(Unknown::UnspecifiedRevision)
            ),
            1 => matches!(
                result.data.reference,
                Reference::Unknown(Unknown::MissingOriginal)
            ),
            2 => matches!(
                result.data.reference,
                Reference::Conflict(Conflict::NamespaceSyntax)
            ),
            _ => matches!(
                result.data.reference,
                Reference::Conflict(Conflict::OriginalPurpose)
            ),
        });
        assert_eq!(result.data.comparison, Comparison::Conflict);
    }
    Ok(())
}

#[test]
fn independent_read_and_selection_unknowns_never_reuse_a_present_value(
) -> Result<(), Box<dyn StdError>> {
    let original = original()?;
    let set = NamespaceSet::resolve([&original], [], SetLimits::default(), &mut || Ok(()))?;
    let declared = declaration("Core:2007B")?;
    let actual = observed("Core:2007B")?;
    let path = [PathComponent {
        name: "Ind".into(),
        indices: Vec::new(),
    }];
    let selection = || Selection {
        domain: "IEDLD",
        logical_node: "GGIO1",
        object: &path,
    };
    let declarations = declared.servers()[0].namespace_declarations(
        selection(),
        DeclarationLimits::default(),
        &mut || Ok(()),
    )?;
    let initial = actual.servers()[0].namespace_observations(
        selection(),
        DeclarationLimits::default(),
        &mut || Ok(()),
    )?;
    for (read, selection, expected) in [
        (
            ReadEvidence::Failure(AccessError::Other(42)),
            SelectionEvidence::Concrete,
            Unknown::ReadFailure,
        ),
        (
            ReadEvidence::Unobserved,
            SelectionEvidence::Concrete,
            Unknown::ReadUnobserved,
        ),
        (
            ReadEvidence::Success,
            SelectionEvidence::Required,
            Unknown::SelectionRequired,
        ),
    ] {
        let observation = Evidence {
            ld: initial.ld,
            ln: initial.ln,
            data: State {
                read_evidence: read,
                selection,
                ..initial.data
            },
            cdc: initial.cdc,
            work_used: 0,
        };
        let result = set.bind_observed_namespaces(
            &declarations,
            &observation,
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert!(matches!(result.data.reference, Reference::Unknown(reason) if reason==expected));
        assert_eq!(
            result.data.comparison,
            Comparison::Unknown(ComparisonUnknown::ActualValueUnproven)
        );
        assert!(observation.data.value.is_some());
        assert!(matches!(
            observation.data.type_evidence,
            TypeEvidence::Present { .. }
        ));
    }
    Ok(())
}

#[test]
fn complete_binding_budget_and_final_cancellation_are_cumulative() -> Result<(), Box<dyn StdError>>
{
    let original = original()?;
    let set = NamespaceSet::resolve([&original], [], SetLimits::default(), &mut || Ok(()))?;
    let declared = declaration("Core:2007B")?;
    let actual = observed("Core:2007B")?;
    let path = [PathComponent {
        name: "Ind".into(),
        indices: Vec::new(),
    }];
    let selection = || Selection {
        domain: "IEDLD",
        logical_node: "GGIO1",
        object: &path,
    };
    let declarations = declared.servers()[0].namespace_declarations(
        selection(),
        DeclarationLimits::default(),
        &mut || Ok(()),
    )?;
    let one = actual.servers()[0]
        .namespace_observations(selection(), DeclarationLimits::default(), &mut || Ok(()))?
        .data;
    let all = Evidence {
        ld: one,
        ln: one,
        data: one,
        cdc: one,
        work_used: 0,
    };
    let mut calls = 0;
    let result =
        set.bind_observed_namespaces(&declarations, &all, SetLimits::default(), &mut || {
            calls += 1;
            Ok(())
        })?;
    assert!(matches!(
        set.bind_observed_namespaces(
            &declarations,
            &all,
            SetLimits {
                max_work: result.work_used - 1,
                ..SetLimits::default()
            },
            &mut || Ok(())
        ),
        Err(Error::Capacity { .. })
    ));
    assert!(matches!(
        set.bind_observed_namespaces(
            &declarations,
            &all,
            SetLimits {
                max_bytes: set.reserved_bytes() + result.reserved_bytes - 1,
                ..SetLimits::default()
            },
            &mut || Ok(())
        ),
        Err(Error::Capacity { .. })
    ));
    let mut interrupted = 0;
    assert!(matches!(
        set.bind_observed_namespaces(&declarations, &all, SetLimits::default(), &mut || {
            interrupted += 1;
            if interrupted == calls {
                Err(Error::Cancelled)
            } else {
                Ok(())
            }
        }),
        Err(Error::Cancelled)
    ));
    assert_eq!(interrupted, calls);
    Ok(())
}

#[test]
fn invalid_selection_and_native_representation_keep_the_original_independent_facts(
) -> Result<(), Box<dyn StdError>> {
    let original = original()?;
    let set = NamespaceSet::resolve([&original], [], SetLimits::default(), &mut || Ok(()))?;
    let declared = declaration("Core:2007B")?;
    let actual = observed("Core:2007B")?;
    let path = [PathComponent {
        name: "Ind".into(),
        indices: Vec::new(),
    }];
    let selection = || Selection {
        domain: "IEDLD",
        logical_node: "GGIO1",
        object: &path,
    };
    let declarations = declared.servers()[0].namespace_declarations(
        selection(),
        DeclarationLimits::default(),
        &mut || Ok(()),
    )?;
    let initial = actual.servers()[0].namespace_observations(
        selection(),
        DeclarationLimits::default(),
        &mut || Ok(()),
    )?;
    let wrong_value = Data::Boolean(true);
    let cases = [
        (
            State {
                selection: SelectionEvidence::Invalid,
                ..initial.data
            },
            Conflict::SelectionInvalid,
        ),
        (
            State {
                value: Some(&wrong_value),
                ..initial.data
            },
            Conflict::ValueRepresentation,
        ),
    ];
    for (state, expected) in cases {
        let evidence = Evidence {
            ld: initial.ld,
            ln: initial.ln,
            data: state,
            cdc: initial.cdc,
            work_used: 0,
        };
        let result = set.bind_observed_namespaces(
            &declarations,
            &evidence,
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert!(matches!(result.data.reference, Reference::Conflict(reason) if reason==expected));
        assert_eq!(evidence.data.read_evidence, ReadEvidence::Success);
        assert!(matches!(
            evidence.data.type_evidence,
            TypeEvidence::Present { .. }
        ));
    }
    for (specification, value, expected) in [
        (
            TypeSpecification::Boolean,
            Data::Boolean(true),
            Conflict::PrimitiveRepresentation,
        ),
        (
            TypeSpecification::Array {
                packed: false,
                elements: 1,
                element: Box::new(TypeSpecification::VisibleString(-255)),
            },
            Data::Array(vec![Data::VisibleString("Core:2007B".into())]),
            Conflict::AttributeArray,
        ),
    ] {
        let specification = TypeSpecification::Structure {
            packed: false,
            components: vec![TypeComponent {
                name: Some("dataNs".into()),
                specification,
            }],
        };
        let read = AccessResult::Success(Data::Structure(vec![value]));
        let model = Model::from_observations(
            Input {
                variable_directories: &[],
                domains: &["IEDLD"],
                named_types: &[],
                data_sets: &[],
                reports: &[],
                fcds: &[Fcd {
                    domain: "IEDLD",
                    logical_node: "GGIO1",
                    object: "Ind",
                    functional_constraint: FunctionalConstraint::Ex,
                    specification: &specification,
                    read: Some(&read),
                }],
            },
            ObservationLimits::default(),
        )?;
        let evidence = model.servers()[0].namespace_observations(
            selection(),
            DeclarationLimits::default(),
            &mut || Ok(()),
        )?;
        let result = set.bind_observed_namespaces(
            &declarations,
            &evidence,
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert!(matches!(result.data.reference, Reference::Conflict(reason) if reason==expected));
        assert_eq!(evidence.data.read_evidence, ReadEvidence::Success);
        assert!(evidence.data.value.is_some());
    }
    Ok(())
}

#[test]
fn empty_pin_selection_keeps_actual_values_and_lexical_agreement_without_original_authority(
) -> Result<(), Box<dyn StdError>> {
    let set = NamespaceSet::resolve([], [], SetLimits::default(), &mut || Ok(()))?;
    let declared = declaration("Core:2007B")?;
    let actual = observed("Core:2007B")?;
    let path = [PathComponent {
        name: "Ind".into(),
        indices: Vec::new(),
    }];
    let selection = || Selection {
        domain: "IEDLD",
        logical_node: "GGIO1",
        object: &path,
    };
    let declarations = declared.servers()[0].namespace_declarations(
        selection(),
        DeclarationLimits::default(),
        &mut || Ok(()),
    )?;
    let evidence = actual.servers()[0].namespace_observations(
        selection(),
        DeclarationLimits::default(),
        &mut || Ok(()),
    )?;
    let result =
        set.bind_observed_namespaces(&declarations, &evidence, SetLimits::default(), &mut || {
            Ok(())
        })?;
    assert!(matches!(
        result.data.reference,
        Reference::Unknown(Unknown::MissingOriginal)
    ));
    assert_eq!(result.data.comparison, Comparison::Agreement);
    assert!(
        matches!(evidence.data.value, Some(Data::VisibleString(value)) if value.as_ref()=="Core:2007B")
    );
    Ok(())
}

#[test]
fn applicable_rules_inherit_only_complete_absent_actual_fields_and_preserve_the_source_owner(
) -> Result<(), Box<dyn StdError>> {
    use ng_proto_iec61850::nsd::namespace::{
        effective::{State as Effective, Unknown as EffectiveUnknown},
        Level, Rules,
    };
    let original = original()?;
    let set = NamespaceSet::resolve([&original], [], SetLimits::default(), &mut || Ok(()))?;
    let declared = declaration("Core:2007B")?;
    let actual = observed("Core:2007B")?;
    let path = [PathComponent {
        name: "Ind".into(),
        indices: Vec::new(),
    }];
    let selection = || Selection {
        domain: "IEDLD",
        logical_node: "GGIO1",
        object: &path,
    };
    let declarations = declared.servers()[0].namespace_declarations(
        selection(),
        DeclarationLimits::default(),
        &mut || Ok(()),
    )?;
    let initial = actual.servers()[0].namespace_observations(
        selection(),
        DeclarationLimits::default(),
        &mut || Ok(()),
    )?;
    let observation = Evidence {
        ld: initial.data,
        ln: initial.cdc,
        data: initial.cdc,
        cdc: initial.cdc,
        work_used: 0,
    };
    let binding = set.bind_observed_namespaces(
        &declarations,
        &observation,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    let unknown = set.effective_observed_namespaces(
        &binding,
        &observation,
        ng_proto_iec61850::nsd::namespace::effective::Context {
            rules: None,
            declaration: &declarations,
        },
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(matches!(
        unknown.ln,
        Effective::Unknown(EffectiveUnknown::ProfileUnestablished)
    ));
    let result = set.effective_observed_namespaces(
        &binding,
        &observation,
        ng_proto_iec61850::nsd::namespace::effective::Context {
            rules: Some(Rules::Iec71Edition2),
            declaration: &declarations,
        },
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    for field in [result.ln, result.data] {
        let Effective::Known(value) = field else {
            return Err("qualified hierarchy missing".into());
        };
        assert!(matches!(
            value.origin,
            ng_proto_iec61850::nsd::namespace::effective::Origin::Hierarchy(Level::LogicalDevice)
        ));
        assert!(std::ptr::eq(
            value.component,
            original.identity().component().ok_or("component")?
        ));
    }
    assert!(matches!(
        result.cdc,
        Effective::Unknown(EffectiveUnknown::CdcDefinitionUnestablished)
    ));
    assert!(observation.ln.value.is_none());
    for read in [
        ReadEvidence::Unobserved,
        ReadEvidence::Failure(AccessError::Other(9)),
    ] {
        let changed = Evidence {
            ld: observation.ld,
            ln: State {
                read_evidence: read,
                ..observation.ln
            },
            data: observation.data,
            cdc: observation.cdc,
            work_used: 0,
        };
        let binding = set.bind_observed_namespaces(
            &declarations,
            &changed,
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        let result = set.effective_observed_namespaces(
            &binding,
            &changed,
            ng_proto_iec61850::nsd::namespace::effective::Context {
                rules: Some(Rules::Iec71Edition2),
                declaration: &declarations,
            },
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert!(!matches!(result.ln, Effective::Known(_)));
    }
    Ok(())
}

#[test]
fn effective_rule_budget_and_final_cancellation_never_return_partial_hierarchy(
) -> Result<(), Box<dyn StdError>> {
    use ng_proto_iec61850::nsd::namespace::Rules;
    let original = original()?;
    let set = NamespaceSet::resolve([&original], [], SetLimits::default(), &mut || Ok(()))?;
    let declared = declaration("Core:2007B")?;
    let actual = observed("Core:2007B")?;
    let path = [PathComponent {
        name: "Ind".into(),
        indices: Vec::new(),
    }];
    let selection = || Selection {
        domain: "IEDLD",
        logical_node: "GGIO1",
        object: &path,
    };
    let declarations = declared.servers()[0].namespace_declarations(
        selection(),
        DeclarationLimits::default(),
        &mut || Ok(()),
    )?;
    let observation = actual.servers()[0].namespace_observations(
        selection(),
        DeclarationLimits::default(),
        &mut || Ok(()),
    )?;
    let binding = set.bind_observed_namespaces(
        &declarations,
        &observation,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    let mut calls = 0;
    let result = set.effective_observed_namespaces(
        &binding,
        &observation,
        ng_proto_iec61850::nsd::namespace::effective::Context {
            rules: Some(Rules::Iec71Edition2),
            declaration: &declarations,
        },
        SetLimits::default(),
        &mut || {
            calls += 1;
            Ok(())
        },
    )?;
    assert!(matches!(
        set.effective_observed_namespaces(
            &binding,
            &observation,
            ng_proto_iec61850::nsd::namespace::effective::Context {
                rules: Some(Rules::Iec71Edition2),
                declaration: &declarations,
            },
            SetLimits {
                max_work: result.work_used - 1,
                ..SetLimits::default()
            },
            &mut || Ok(())
        ),
        Err(Error::Capacity { .. })
    ));
    assert!(matches!(
        set.effective_observed_namespaces(
            &binding,
            &observation,
            ng_proto_iec61850::nsd::namespace::effective::Context {
                rules: Some(Rules::Iec71Edition2),
                declaration: &declarations,
            },
            SetLimits {
                max_bytes: set.reserved_bytes() + result.reserved_bytes - 1,
                ..SetLimits::default()
            },
            &mut || Ok(())
        ),
        Err(Error::Capacity { .. })
    ));
    let mut interrupted = 0;
    assert!(matches!(
        set.effective_observed_namespaces(
            &binding,
            &observation,
            ng_proto_iec61850::nsd::namespace::effective::Context {
                rules: Some(Rules::Iec71Edition2),
                declaration: &declarations,
            },
            SetLimits::default(),
            &mut || {
                interrupted += 1;
                if interrupted == calls {
                    Err(Error::Cancelled)
                } else {
                    Ok(())
                }
            }
        ),
        Err(Error::Cancelled)
    ));
    assert_eq!(interrupted, calls);
    Ok(())
}

/// Complete selected nested instances use LN/LD DATA context, never the parent SDO override.
#[test]
fn nested_defaults_keep_the_imported_cdc_owner_and_actual_context_provenance(
) -> Result<(), Box<dyn StdError>> {
    let root = |id: &str, body: &str| {
        format!(
            r#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="{id}" version="2007" revision="B" release="6"><Copyright><Notice>Synthetic nested default evidence</Notice><License uri="https://example.invalid/license" kind="Private"/></Copyright>{body}</NS>"#
        )
    };
    let base = Document::parse(root("Base", r#"<BasicTypes><BasicType name="BOOLEAN"/></BasicTypes><FunctionalConstraints><FunctionalConstraint abbreviation="ST"/></FunctionalConstraints><PresenceConditions><PresenceCondition name="M"/></PresenceConditions><CDCs><CDC name="SPS"><DataAttribute name="stVal" type="BOOLEAN" fc="ST"/></CDC></CDCs>"#).as_bytes(), Role::Data, Limits::default(), &mut || Ok(()))?;
    let domain = Document::parse(root("Domain", r#"<DependsOn id="Base" version="2007" revision="B"/><LNClasses><LNClass name="GGIO"><DataObject name="Ind" type="SPS"/></LNClass></LNClasses>"#).as_bytes(), Role::Data, Limits::default(), &mut || Ok(()))?;
    let parent = Document::parse(
        root("Parent", "").as_bytes(),
        Role::Data,
        Limits::default(),
        &mut || Ok(()),
    )?;
    let set = NamespaceSet::resolve(
        [&base, &domain, &parent],
        [],
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    let xml = r#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="nested-default"/><IED name="IED"><AccessPoint name="AP"><Server><LDevice inst="LD"><LN0 lnClass="LLN0" inst="" lnType="Zero"/><LN lnClass="GGIO" inst="1" lnType="Gio"/></LDevice></Server></AccessPoint></IED><DataTypeTemplates><LNodeType id="Zero" lnClass="LLN0"><DO name="NamPlt" type="Plate"/></LNodeType><LNodeType id="Gio" lnClass="GGIO"><DO name="NamPlt" type="Plate"/><DO name="Ind" type="Outer"/></LNodeType><DOType id="Plate" cdc="LPL"><DA name="ldNs" fc="EX" bType="VisString255"><Val>Domain:2007B</Val></DA></DOType><DOType id="Outer" cdc="SPS"><SDO name="sub" type="Inner"/><DA name="dataNs" fc="EX" bType="VisString255"><Val>Parent:2007B</Val></DA></DOType><DOType id="Inner" cdc="SPS"><DA name="stVal" fc="ST" bType="BOOLEAN"/><DA name="description" fc="EX" bType="VisString255"/></DOType></DataTypeTemplates></SCL>"#;
    let declared = SclDocument::parse(xml.as_bytes(), SclLimits::default())?.compile()?;
    let structure =
        |fields: Vec<(&'static str, TypeSpecification<'static>)>| TypeSpecification::Structure {
            packed: false,
            components: fields
                .into_iter()
                .map(|(name, specification)| TypeComponent {
                    name: Some(name.into()),
                    specification,
                })
                .collect(),
        };
    let plate_type = structure(vec![("ldNs", TypeSpecification::VisibleString(-255))]);
    let plate_read = AccessResult::Success(Data::Structure(vec![Data::VisibleString(
        "Domain:2007B".into(),
    )]));
    let object_type = structure(vec![
        (
            "sub",
            structure(vec![(
                "description",
                TypeSpecification::VisibleString(-255),
            )]),
        ),
        ("dataNs", TypeSpecification::VisibleString(-255)),
    ]);
    let object_read = AccessResult::Success(Data::Structure(vec![
        Data::Structure(vec![Data::VisibleString("complete selected scope".into())]),
        Data::VisibleString("Parent:2007B".into()),
    ]));
    let actual = Model::from_observations(
        Input {
            variable_directories: &[],
            domains: &["IEDLD"],
            named_types: &[],
            data_sets: &[],
            reports: &[],
            fcds: &[
                Fcd {
                    domain: "IEDLD",
                    logical_node: "LLN0",
                    object: "NamPlt",
                    functional_constraint: FunctionalConstraint::Ex,
                    specification: &plate_type,
                    read: Some(&plate_read),
                },
                Fcd {
                    domain: "IEDLD",
                    logical_node: "GGIO1",
                    object: "NamPlt",
                    functional_constraint: FunctionalConstraint::Ex,
                    specification: &plate_type,
                    read: Some(&plate_read),
                },
                Fcd {
                    domain: "IEDLD",
                    logical_node: "GGIO1",
                    object: "Ind",
                    functional_constraint: FunctionalConstraint::Ex,
                    specification: &object_type,
                    read: Some(&object_read),
                },
            ],
        },
        ObservationLimits::default(),
    )?;
    let path = [
        PathComponent {
            name: "Ind".into(),
            indices: Vec::new(),
        },
        PathComponent {
            name: "sub".into(),
            indices: Vec::new(),
        },
    ];
    let select = || Selection {
        domain: "IEDLD",
        logical_node: "GGIO1",
        object: &path,
    };
    let declarations = declared.servers()[0].namespace_declarations(
        select(),
        DeclarationLimits::default(),
        &mut || Ok(()),
    )?;
    let observation = actual.servers()[0].namespace_observations(
        select(),
        DeclarationLimits::default(),
        &mut || Ok(()),
    )?;
    assert_eq!(declarations.object_depth, 2);
    assert!(matches!(
        observation.data.type_evidence,
        TypeEvidence::AttributeAbsent
    ));
    assert_eq!(observation.data.selection, SelectionEvidence::Concrete);
    assert_eq!(observation.data.read_evidence, ReadEvidence::Success);
    let binding = set.bind_observed_namespaces(
        &declarations,
        &observation,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    let result = set.effective_observed_namespaces(
        &binding,
        &observation,
        Context {
            rules: Some(Rules::Iec71Edition2),
            declaration: &declarations,
        },
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    let Effective::Known(data) = result.data else {
        return Err("nested DATA default".into());
    };
    assert!(std::ptr::eq(
        data.component,
        domain.identity().component().ok_or("domain")?
    ));
    assert!(matches!(
        data.origin,
        EffectiveOrigin::Hierarchy(Level::LogicalDevice)
    ));
    let Effective::Known(cdc) = result.cdc else {
        return Err("exact CDC definition default".into());
    };
    assert!(std::ptr::eq(
        cdc.component,
        base.identity().component().ok_or("base")?
    ));
    let EffectiveOrigin::Definition {
        namespace,
        observed_level,
    } = cdc.origin
    else {
        return Err("definition provenance".into());
    };
    assert!(std::ptr::eq(namespace, data.component));
    assert!(matches!(observed_level, Level::LogicalDevice));
    assert!(observation.cdc.value.is_none());
    assert!(matches!(
        binding.cdc.reference,
        Reference::Unknown(Unknown::AttributeAbsent)
    ));
    let expected = set.bind_declaration_namespaces(
        &declarations,
        Rules::Iec71Edition2,
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(
        matches!(expected.cdc, ng_proto_iec61850::nsd::namespace::State::Definition(definition) if definition.component()==base.identity().component())
    );

    let unknown_rules = set.effective_observed_namespaces(
        &binding,
        &observation,
        Context {
            rules: None,
            declaration: &declarations,
        },
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(matches!(
        unknown_rules.data,
        Effective::Unknown(
            ng_proto_iec61850::nsd::namespace::effective::Unknown::ProfileUnestablished
        )
    ));
    assert!(!matches!(unknown_rules.cdc, Effective::Known(_)));
    let foreign = SclDocument::parse(
        xml.replace(
            "id=\"Inner\" cdc=\"SPS\"",
            "id=\"Inner\" cdc=\"MissingCDC\"",
        )
        .as_bytes(),
        SclLimits::default(),
    )?
    .compile()?;
    let foreign_declaration = foreign.servers()[0].namespace_declarations(
        select(),
        DeclarationLimits::default(),
        &mut || Ok(()),
    )?;
    let unknown_definition = set.effective_observed_namespaces(
        &binding,
        &observation,
        Context {
            rules: Some(Rules::Iec71Edition2),
            declaration: &foreign_declaration,
        },
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(matches!(
        unknown_definition.cdc,
        Effective::Unknown(
            ng_proto_iec61850::nsd::namespace::effective::Unknown::CdcDefinitionUnestablished
        )
    ));
    for limits in [
        SetLimits {
            max_work: result.work_used - 1,
            ..SetLimits::default()
        },
        SetLimits {
            max_bytes: set.reserved_bytes() + result.reserved_bytes - 1,
            ..SetLimits::default()
        },
    ] {
        assert!(matches!(
            set.effective_observed_namespaces(
                &binding,
                &observation,
                Context {
                    rules: Some(Rules::Iec71Edition2),
                    declaration: &declarations
                },
                limits,
                &mut || Ok(())
            ),
            Err(Error::Capacity { .. })
        ));
    }

    let explicit = Evidence {
        cdc: observation.ld,
        ..observation
    };
    let explicit_binding =
        set.bind_observed_namespaces(&declarations, &explicit, SetLimits::default(), &mut || {
            Ok(())
        })?;
    let explicit_result = set.effective_observed_namespaces(
        &explicit_binding,
        &explicit,
        Context {
            rules: Some(Rules::Iec71Edition2),
            declaration: &declarations,
        },
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(
        matches!(explicit_result.cdc, Effective::Known(value) if matches!(value.origin, EffectiveOrigin::Observed(Level::Cdc)) && std::ptr::eq(value.component, domain.identity().component().ok_or("domain")?))
    );

    for changed in [
        State {
            read_evidence: ReadEvidence::Unobserved,
            ..observation.cdc
        },
        State {
            read_evidence: ReadEvidence::Failure(AccessError::Other(9)),
            ..observation.cdc
        },
        State {
            selection: SelectionEvidence::Required,
            ..observation.cdc
        },
        State {
            type_evidence: TypeEvidence::Unobserved,
            ..observation.cdc
        },
    ] {
        let evidence = Evidence {
            cdc: changed,
            ..observation
        };
        let bound = set.bind_observed_namespaces(
            &declarations,
            &evidence,
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        let result = set.effective_observed_namespaces(
            &bound,
            &evidence,
            Context {
                rules: Some(Rules::Iec71Edition2),
                declaration: &declarations,
            },
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert!(!matches!(result.cdc, Effective::Known(_)));
    }
    let mut calls = 0;
    set.effective_observed_namespaces(
        &binding,
        &observation,
        Context {
            rules: Some(Rules::Iec71Edition2),
            declaration: &declarations,
        },
        SetLimits::default(),
        &mut || {
            calls += 1;
            Ok(())
        },
    )?;
    let mut interrupted = 0;
    assert!(matches!(
        set.effective_observed_namespaces(
            &binding,
            &observation,
            Context {
                rules: Some(Rules::Iec71Edition2),
                declaration: &declarations
            },
            SetLimits::default(),
            &mut || {
                interrupted += 1;
                if interrupted == calls {
                    Err(Error::Cancelled)
                } else {
                    Ok(())
                }
            }
        ),
        Err(Error::Cancelled)
    ));
    Ok(())
}
