//! Management hierarchy proof joins exact SCL instances with closed MMS types and captured SP reads.
use ng_proto_iec61850::{
    engineering::{
        directory::{Page, Stream},
        observation::{Fcd, Input, Limits as ObservationLimits, Variables},
        work::Work,
        FunctionalConstraint, Model,
    },
    mms::{
        codec::{TypeComponent, TypeSpecification},
        data::{AccessResult, Data},
    },
    nsd::{
        namespace::Rules,
        presence::{Assessment, RuleSet, Violation},
        qualification::{DeviceInput, QualificationError},
        set::{Limits as SetLimits, NamespaceSet},
        Document, Error, Limits, Role,
    },
    scl::{Document as Scl, Limits as SclLimits},
};
use std::{borrow::Cow, error::Error as StdError};
type TestResult = Result<(), Box<dyn StdError>>;
const DOMAINS: [&str; 3] = ["RootDomain", "ChildDomain", "GrandDomain"];
const NAMESPACE: &str = "HierarchyFixture:2026A";

/// SCL ObjRef does not establish an MMS mapping edition, fixed length, syntax or target validity.
#[test]
fn object_reference_representation_requires_explicit_mapping_and_exact_variable_bound() -> TestResult
{
    let declared = declaration([None, Some("@LD0"), Some("ChildDomain")], true)?;
    let device = declared.servers()[0].device(DOMAINS[1]).ok_or("device")?;
    for (mapping, bound, expected) in [
        (
            None,
            -129,
            ng_proto_iec61850::engineering::comparison::Status::Unknown,
        ),
        (
            Some(ng_proto_iec61850::engineering::mapping::Rules::Iec81Edition2),
            -129,
            ng_proto_iec61850::engineering::comparison::Status::Agreement,
        ),
        (
            Some(ng_proto_iec61850::engineering::mapping::Rules::Iec81Edition2),
            129,
            ng_proto_iec61850::engineering::comparison::Status::Conflict,
        ),
        (
            Some(ng_proto_iec61850::engineering::mapping::Rules::Iec81Edition2),
            -65,
            ng_proto_iec61850::engineering::comparison::Status::Conflict,
        ),
        (
            Some(ng_proto_iec61850::engineering::mapping::Rules::Iec81Edition2),
            -255,
            ng_proto_iec61850::engineering::comparison::Status::Conflict,
        ),
    ] {
        let observed = observation(
            [None, Some("RootDomain/LLN0"), Some("ChildDomain")],
            bound < 0,
            true,
            bound,
        )?;
        let result = ng_proto_iec61850::engineering::type_qualification::Assessment::compile(
            device,
            &observed.servers()[0],
            mapping,
            ng_proto_iec61850::mms::model::Limits {
                max_depth: 64,
                max_bytes: 1024 * 1024,
                max_array_elements: u32::MAX,
            },
            100_000,
            &mut || Ok(()),
        )?;
        let scope = result
            .scopes
            .iter()
            .find(|scope| scope.object == "GrRef")
            .ok_or("GrRef type")?;
        assert_eq!(scope.relationship.status, expected);
        // Deliberately malformed LD/LN reference content must not be confused with type evidence.
        let docs = originals()?;
        let set = NamespaceSet::resolve(&docs, [], SetLimits::default(), &mut || Ok(()))?;
        let mut request = input(&declared, &observed, DOMAINS[1]);
        request.mapping = mapping;
        assert!(
            matches!(
                set.qualify_logical_device(request, SetLimits::default(), &mut || Ok(())),
                Err(QualificationError::Namespace(Error::Reference { .. }))
            ) || bound != -129
        );
    }
    Ok(())
}

fn originals() -> Result<[Document; 2], Error> {
    let base=br#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="IEC 61850-7-2" version="2007" revision="B"><PresenceConditions><PresenceCondition name="M"/><PresenceCondition name="O"/><PresenceCondition name="MOrootLD"/></PresenceConditions></NS>"#;
    let fixture=br#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="HierarchyFixture" version="2026" revision="A" namespaceType="private"><DependsOn id="IEC 61850-7-2" version="2007" revision="B"/><BasicTypes><BasicType name="VisString255"/><BasicType name="ObjRef"/></BasicTypes><FunctionalConstraints><FunctionalConstraint abbreviation="EX"/><FunctionalConstraint abbreviation="SP"/></FunctionalConstraints><CDCs><CDC name="LPL"><DataAttribute name="ldNs" fc="EX" type="VisString255"/><DataAttribute name="lnNs" fc="EX" type="VisString255"/><DataAttribute name="dataNs" fc="EX" type="VisString255"/><DataAttribute name="cdcNs" fc="EX" type="VisString255"/></CDC><CDC name="ORG"><DataAttribute name="setSrcRef" fc="SP" type="ObjRef"/></CDC></CDCs><LNClasses><LNClass name="LLN0"><DataObject name="NamPlt" type="LPL" presCond="MOrootLD"/><DataObject name="Health" type="LPL" presCond="MOrootLD"/><DataObject name="GrRef" type="ORG" presCond="O"/></LNClass></LNClasses></NS>"#;
    Ok([
        Document::parse(base, Role::Data, Limits::default(), &mut || Ok(()))?,
        Document::parse(fixture, Role::Data, Limits::default(), &mut || Ok(()))?,
    ])
}
fn declaration(parents: [Option<&str>; 3], health: bool) -> Result<Model, Box<dyn StdError>> {
    let mut devices = String::new();
    let mut templates = String::new();
    for (index, parent) in parents.into_iter().enumerate() {
        devices.push_str(&format!(r#"<LDevice inst="LD{index}" ldName="{}"><LN0 lnClass="LLN0" inst="" lnType="Zero{index}"/></LDevice>"#,DOMAINS[index]));
        templates.push_str(&format!(r#"<LNodeType id="Zero{index}" lnClass="LLN0"><DO name="NamPlt" type="Plate"/>{}{}</LNodeType>"#,
            if index==0 && health {"<DO name=\"Health\" type=\"Plate\"/>"} else {""},
            parent.map_or(String::new(), |_| format!(r#"<DO name="GrRef" type="Reference{index}"/>"#))));
        if let Some(parent) = parent {
            templates.push_str(&format!(r#"<DOType id="Reference{index}" cdc="ORG"><DA name="setSrcRef" fc="SP" bType="ObjRef"><Val>{parent}</Val></DA></DOType>"#));
        }
    }
    let plate = ["ldNs", "lnNs", "dataNs", "cdcNs"]
        .map(|name| {
            format!(r#"<DA name="{name}" fc="EX" bType="VisString255"><Val>{NAMESPACE}</Val></DA>"#)
        })
        .join("");
    let xml = format!(
        r#"<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4"><Header id="hierarchy"/><IED name="I"><AccessPoint name="AP"><Server><Authentication/>{devices}</Server></AccessPoint></IED><DataTypeTemplates>{templates}<DOType id="Plate" cdc="LPL">{plate}</DOType></DataTypeTemplates></SCL>"#
    );
    Ok(Scl::parse(xml.as_bytes(), SclLimits::default())?.compile()?)
}
fn observation(
    parents: [Option<&str>; 3],
    successful: bool,
    complete: bool,
    reference_bound: i32,
) -> Result<Model, Box<dyn StdError>> {
    let plate = TypeSpecification::Structure {
        packed: false,
        components: ["ldNs", "lnNs", "dataNs", "cdcNs"]
            .map(|name| TypeComponent {
                name: Some(Cow::Borrowed(name)),
                specification: TypeSpecification::VisibleString(-255),
            })
            .into_iter()
            .collect(),
    };
    let reference = TypeSpecification::Structure {
        packed: false,
        components: vec![TypeComponent {
            name: Some(Cow::Borrowed("setSrcRef")),
            specification: TypeSpecification::VisibleString(reference_bound),
        }],
    };
    let plate_read = AccessResult::Success(Data::Structure(
        (0..4)
            .map(|_| Data::VisibleString(Cow::Borrowed(NAMESPACE)))
            .collect(),
    ));
    let parent_reads = parents.map(|value| match value {
        Some(value) if successful => {
            AccessResult::Success(Data::Structure(vec![Data::VisibleString(Cow::Owned(
                value.into(),
            ))]))
        }
        _ => AccessResult::Failure(3.into()),
    });
    let mut streams = Vec::new();
    for parent in parents {
        let mut stream = Stream::new(32, 4096)?;
        let mut checkpoint = || Ok(());
        let mut work = Work::new(10000, &mut checkpoint)?;
        let mut names = vec!["LLN0$EX$NamPlt"];
        if parent.is_some() {
            names.push("LLN0$SP$GrRef");
        }
        stream.accept(
            Page {
                requested_after: None,
                names: &names,
                more_follows: false,
                continue_after: None,
            },
            &mut work,
        )?;
        stream.finish(&mut work)?;
        streams.push(stream);
    }
    let variables = DOMAINS
        .iter()
        .zip(&streams)
        .map(|(domain, stream)| Variables { domain, stream })
        .collect::<Vec<_>>();
    let mut fcds = Vec::new();
    for (index, domain) in DOMAINS.into_iter().enumerate() {
        fcds.push(Fcd {
            domain,
            logical_node: "LLN0",
            object: "NamPlt",
            functional_constraint: FunctionalConstraint::Ex,
            specification: &plate,
            read: Some(&plate_read),
        });
        if parents[index].is_some() {
            fcds.push(Fcd {
                domain,
                logical_node: "LLN0",
                object: "GrRef",
                functional_constraint: FunctionalConstraint::Sp,
                specification: &reference,
                read: Some(&parent_reads[index]),
            });
        }
    }
    Ok(Model::from_observations(
        Input {
            domains: &DOMAINS,
            variable_directories: if complete { &variables } else { &[] },
            named_types: &[],
            fcds: &fcds,
            data_sets: &[],
            reports: &[],
        },
        ObservationLimits::default(),
    )?)
}
fn input<'model>(
    declaration: &'model Model,
    observation: &'model Model,
    domain: &'static str,
) -> DeviceInput<'model, 'static> {
    DeviceInput {
        mapping: None,
        declaration: &declaration.servers()[0],
        observation: &observation.servers()[0],
        domain,
        rules: Rules::Iec71Edition2,
        actual_rules: Some(Rules::Iec71Edition2),
        presence_rules: RuleSet::Tr9010Edition1,
        substitution: &[],
    }
}
#[test]
fn exact_relative_declarations_and_absolute_capture_close_only_acyclic_complete_parent_chains(
) -> TestResult {
    let docs = originals()?;
    let set = NamespaceSet::resolve(&docs, [], SetLimits::default(), &mut || Ok(()))?;
    let declared = declaration([None, Some("@LD0"), Some("ChildDomain")], true)?;
    let observed = observation(
        [None, Some("RootDomain"), Some("ChildDomain")],
        true,
        true,
        -129,
    )?;
    for domain in DOMAINS {
        let result = set.qualify_logical_device(
            input(&declared, &observed, domain),
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert!(matches!(
            result.declaration().logical_nodes[0]
                .membership
                .as_ref()
                .ok_or("membership")?
                .presence,
            Assessment::Satisfied
        ));
    }
    let mut checkpoints = 0usize;
    set.qualify_logical_device(
        input(&declared, &observed, DOMAINS[2]),
        SetLimits::default(),
        &mut || {
            checkpoints += 1;
            Ok(())
        },
    )?;
    assert!(matches!(
        set.qualify_logical_device(
            input(&declared, &observed, DOMAINS[2]),
            SetLimits {
                max_depth: 2,
                ..SetLimits::default()
            },
            &mut || Ok(())
        ),
        Err(QualificationError::Namespace(Error::Capacity {
            resource: "logical-device hierarchy depth",
            ..
        }))
    ));
    for limits in [
        SetLimits {
            max_work: 1,
            ..SetLimits::default()
        },
        SetLimits {
            max_bytes: set.reserved_bytes() + 1,
            ..SetLimits::default()
        },
    ] {
        assert!(matches!(
            set.qualify_logical_device(
                input(&declared, &observed, DOMAINS[2]),
                limits,
                &mut || Ok(())
            ),
            Err(QualificationError::Namespace(Error::Capacity { .. }))
                | Err(QualificationError::Model(_))
        ));
    }
    let mut current = 0;
    assert!(matches!(
        set.qualify_logical_device(
            input(&declared, &observed, DOMAINS[2]),
            SetLimits::default(),
            &mut || {
                current += 1;
                if current == checkpoints {
                    Err(Error::Cancelled)
                } else {
                    Ok(())
                }
            }
        ),
        Err(QualificationError::Namespace(Error::Cancelled))
    ));
    let missing = declaration([None, Some("@LD0"), Some("ChildDomain")], false)?;
    let result = set.qualify_logical_device(
        input(&missing, &observed, DOMAINS[0]),
        SetLimits::default(),
        &mut || Ok(()),
    )?;
    assert!(matches!(
        result.declaration().logical_nodes[0]
            .membership
            .as_ref()
            .ok_or("membership")?
            .presence,
        Assessment::Violated {
            violation: Violation::Missing,
            ..
        }
    ));
    for (success, complete) in [(false, true), (true, false)] {
        let observed = observation(
            [None, Some("RootDomain"), Some("ChildDomain")],
            success,
            complete,
            -129,
        )?;
        let result = set.qualify_logical_device(
            input(&declared, &observed, DOMAINS[2]),
            SetLimits::default(),
            &mut || Ok(()),
        )?;
        assert!(matches!(
            result.declaration().logical_nodes[0]
                .membership
                .as_ref()
                .ok_or("membership")?
                .presence,
            Assessment::Indeterminate
        ));
    }
    for (parent, captured) in [
        ("@LD0", "RootDomain/LLN0"),
        ("@LD0", "@LD0"),
        ("@LD0", "GrandDomain"),
        ("MissingDomain", "MissingDomain"),
    ] {
        let declared = declaration([None, Some(parent), Some("ChildDomain")], true)?;
        let observed = observation(
            [None, Some(captured), Some("ChildDomain")],
            true,
            true,
            -129,
        )?;
        assert!(matches!(
            set.qualify_logical_device(
                input(&declared, &observed, DOMAINS[1]),
                SetLimits::default(),
                &mut || Ok(())
            ),
            Err(QualificationError::Namespace(Error::Reference { .. }))
        ));
    }
    let declared = declaration(
        [Some("GrandDomain"), Some("RootDomain"), Some("ChildDomain")],
        true,
    )?;
    let observed = observation(
        [Some("GrandDomain"), Some("RootDomain"), Some("ChildDomain")],
        true,
        true,
        -129,
    )?;
    assert!(matches!(
        set.qualify_logical_device(
            input(&declared, &observed, DOMAINS[1]),
            SetLimits::default(),
            &mut || Ok(())
        ),
        Err(QualificationError::Namespace(Error::Reference { .. }))
    ));
    Ok(())
}
