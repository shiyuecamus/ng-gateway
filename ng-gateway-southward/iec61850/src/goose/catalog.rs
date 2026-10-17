//! One native source compiler over host-owned, digest-verified immutable engineering graphs.
//! Catalog evidence remains independent of namespace/profile/clock and activation authority.

use crate::config::config_error;
use ng_engineering_iec61850::{Applicability, ApplicabilityInput};
use ng_gateway_sdk::{
    engineering::{
        AssetDigest, Compilation, CompilationOutput, CompilationValue, CompileContext, Compiled,
        DeclarationSource, Graph, Originals, Provenance, ReadContext,
    },
    error::{DriverError, DriverResult},
};
use ng_proto_iec61850::{
    engineering::{
        subscription::{Limits, Plan, Selection},
        DataSet, DataSetMember, GooseAddress, GooseControl, Model,
    },
    error::ProtocolError,
    goose::{
        binding::Declaration,
        wire::{EthernetHeader, Header, Vlan},
    },
    mms::model::{Limits as TypeLimits, Shape},
};
use serde::{Deserialize, Serialize};
use std::{mem::size_of, sync::Arc, time::Instant};
use tokio_util::sync::CancellationToken;

/// Exact asset and server selection; management ordinals do not become runtime channel IDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AssetSelection {
    /// Complete original-byte identity, not a caller-supplied serialized model.
    pub digest: AssetDigest,
    /// Exact original server ordinal, with no first-server fallback.
    pub server: usize,
}

/// Immutable declaration/observation and network coordinates for one complete source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Reference {
    /// Verified SCL declaration original.
    pub declaration: AssetSelection,
    /// Real host-captured MMS original and provenance.
    pub observation: AssetSelection,
    /// Actual effective domain, never an IED/LD concatenation guess.
    pub domain: String,
    /// Exact LLN0 GSEControl name.
    pub control: String,
    /// Exact selected access point including its actual ServerAt owner.
    pub access_point: String,
    /// Exact subnetwork containing this control's GSE address.
    pub subnetwork: String,
}

/// Explicit physical/raw domain inputs; supplying them never certifies an IEC profile.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct WireSelection {
    /// Independently established actual publisher MAC, absent from SCL destination parameters.
    pub publisher: [u8; 6],
    /// Exact accepted native tag domain, including untagged versus tagged VID0.
    pub vlan: Vlan,
    /// Explicit original reserved words under the caller's qualified ordinary profile.
    pub reserved_one: u16,
    /// Ordinary mapping supports no extension or security word here.
    pub reserved_two: u16,
    /// Independent context-tag-7 selection, never inferred from q.test or Reserved1.
    pub pdu_flag: bool,
}

/// A native wire declaration retains the original complete host catalogue admission.
pub struct Wire {
    declaration: Declaration,
    _catalog: Arc<CompilationOutput>,
    _qualification: Option<Arc<CompilationOutput>>,
}

/// Exact physical/raw selection stays inseparable from its host catalogue through receiving.
pub struct SourceOwner {
    /// Actual host admission remains inseparable from its complete source/type graphs.
    catalogue: Arc<CompilationOutput>,
    /// Immutable physical/raw selection, checked again at the receiver boundary.
    selection: WireSelection,
    /// Qualified source original/type/presence evidence remains retained through receiving.
    _qualification: Option<Arc<CompilationOutput>>,
}

impl SourceOwner {
    /// The caller cannot replace a selected publisher, flag domain or tag after compilation.
    pub(super) fn verify(&self, declaration: &Declaration) -> DriverResult<()> {
        if WireSelection::from(declaration) != self.selection {
            return Err(config_error(
                "GOOSE receiver changed its compiled physical/raw source selection",
            ));
        }
        let catalogue = self
            .catalogue
            .value::<Catalog>()
            .ok_or_else(|| config_error("GOOSE receiver has foreign compiled originals"))?;
        catalogue.verify_declaration(declaration)
    }
}

impl From<&Declaration> for WireSelection {
    fn from(value: &Declaration) -> Self {
        Self {
            publisher: value.ethernet.source,
            vlan: value.ethernet.vlan,
            reserved_one: value.header.reserved_one,
            reserved_two: value.header.reserved_two,
            pdu_flag: value.pdu_flag,
        }
    }
}

/// Borrowed native binding facts expose no detachable type/name Arcs.
pub struct WireView<'a> {
    /// Exact independently selected publisher/destination/tag identity.
    pub ethernet: EthernetHeader,
    /// Complete APPID and raw reserved words.
    pub header: Header,
    /// Canonical selected GSEControl wire reference.
    pub control_block_reference: &'a str,
    /// Canonical selected data-set wire reference.
    pub data_set_reference: &'a str,
    /// Exact original GoID presence/text.
    pub goose_id: Option<&'a str>,
    /// Original declared nonzero data-set configuration revision.
    pub configuration_revision: u32,
    /// Explicit raw context-tag-7 domain, independent of header and member test fields.
    pub pdu_flag: bool,
    /// Complete immutable ordered wire types.
    pub members: &'a [Shape],
}

impl Wire {
    /// Move the native binding and its actual catalogue admission into the receiving model.
    /// Source construction still validates points, policy and native/global budgets; this
    /// handoff never establishes the independent runtime qualification/publication gates.
    pub fn into_receiver(
        self,
        policy: ng_proto_iec61850::goose::source::Policy,
        points: Vec<super::receiver::PointBinding>,
        limits: super::receiver::Limits,
    ) -> super::receiver::Model {
        let selection = WireSelection::from(&self.declaration);
        super::receiver::Model {
            declaration: self.declaration,
            policy,
            points,
            limits,
            originals: Some(SourceOwner {
                catalogue: self._catalog,
                selection,
                _qualification: self._qualification,
            }),
        }
    }
    /// Build a native binding only while retaining the exact host-admitted complete catalogue.
    pub fn compile(
        catalog: Arc<CompilationOutput>,
        selection: WireSelection,
    ) -> DriverResult<Self> {
        let value = catalog
            .value::<Catalog>()
            .ok_or_else(|| config_error("wire source has a foreign catalogue type"))?;
        let declaration = value.wire_declaration(selection)?;
        Ok(Self {
            declaration,
            _catalog: catalog,
            _qualification: None,
        })
    }

    /// The caller cannot detach the original type/name admission by moving the declaration out.
    pub fn view(&self) -> WireView<'_> {
        WireView {
            ethernet: self.declaration.ethernet,
            header: self.declaration.header,
            control_block_reference: &self.declaration.control_block_reference,
            data_set_reference: &self.declaration.data_set_reference,
            goose_id: self.declaration.goose_id.as_deref(),
            configuration_revision: self.declaration.configuration_revision,
            pdu_flag: self.declaration.pdu_flag,
            members: &self.declaration.members,
        }
    }
    /// Attach the actual admitted qualification result before the receiving handoff.
    pub(super) fn retain_qualification(mut self, owner: Arc<CompilationOutput>) -> Self {
        self._qualification = Some(owner);
        self
    }
}

/// Source work, graph ownership and every complete retained type are separately bounded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Bounds {
    /// Maximum original bytes for each immutable asset.
    pub max_original_bytes: usize,
    /// Maximum host graph reservation retained by each referenced source.
    pub max_graph_bytes: usize,
    /// Maximum compact selected type bytes, including every unprojected sibling.
    pub max_type_bytes: usize,
    /// Complete catalog construction, including simultaneous Vec/Arc root storage.
    pub max_catalog_bytes: usize,
    /// Maximum complete declared/observed relationship work.
    pub max_work: usize,
    /// Maximum source member recursion with each root at depth zero.
    pub max_depth: usize,
}

/// Original metadata is borrowed from admitted graphs, never copied into another type tree.
pub struct View<'a> {
    /// Exact immutable source selections, independent of runtime permissions.
    pub reference: &'a Reference,
    /// Complete compact type descriptions; no raw Arc can detach their host byte owner.
    pub types: &'a [Shape],
    /// Per-slot abstract evidence remains distinct from activation authority.
    pub relationships: &'a [ng_proto_iec61850::engineering::subscription::Relationship],
    /// Actual captured association provenance, without an inferred mapping edition.
    pub observation: &'a Provenance,
    /// Complete capture-time documentary values remain admitted independently of runtime grants.
    pub declarations: &'a DeclarationSource,
    /// Exact selected declaration owner, including its original revision/security facts.
    pub control: &'a GooseControl,
    /// Complete original AP/subnetwork address parameters and decimal timing.
    pub address: &'a GooseAddress,
    /// Explicit communication facts compiled through the shared complete-source work envelope.
    pub network: ng_proto_iec61850::engineering::network::GooseNetwork,
    /// Complete original declared data set.
    pub data_set: &'a DataSet,
    /// Native variable/access trees in their original ordered and repeated positions.
    pub members: &'a [DataSetMember],
}

/// A complete source catalogue has no physical leases, ingress or runtime grants.
pub struct Catalog {
    /// Exact immutable source references and selections.
    reference: Reference,
    /// Complete ordered abstract member shapes, never expanded array elements.
    types: Arc<[Shape]>,
    /// Complete abstract evidence remains distinct from runtime activation authority.
    relationships: Vec<ng_proto_iec61850::engineering::subscription::Relationship>,
    /// Observational provenance is retained without granting it an IEC edition.
    observation: Provenance,
    declarations: DeclarationSource,
    /// Exact shared source compilation work for a joined preparation budget.
    work_used: usize,
    network: ng_proto_iec61850::engineering::network::GooseNetwork,
    control_block_reference: Arc<str>,
    data_set_reference: Arc<str>,
    goose_id: Arc<str>,
    /// Both actual graph owners retain their original host byte admission.
    _declaration: Arc<Compiled<Model>>,
    _observation: Arc<Compiled<Model>>,
}

impl Catalog {
    /// Qualification stages continue the complete source work bound rather than replenishing it.
    pub(super) fn work_used(&self) -> usize {
        self.work_used
    }
    /// Borrow both complete retained source graphs for qualification, without detachable owners.
    pub(super) fn models(&self) -> (&Model, &Model) {
        (self._declaration.model(), self._observation.model())
    }
    /// Reject substituted type/name/revision facts before the receiver accepts a retained owner.
    fn verify_declaration(&self, declaration: &Declaration) -> DriverResult<()> {
        let expected = self.wire_declaration(WireSelection {
            publisher: declaration.ethernet.source,
            vlan: declaration.ethernet.vlan,
            reserved_one: declaration.header.reserved_one,
            reserved_two: declaration.header.reserved_two,
            pdu_flag: declaration.pdu_flag,
        })?;
        if !Arc::ptr_eq(&self.types, &declaration.members)
            || declaration.ethernet != expected.ethernet
            || declaration.header != expected.header
            || declaration.control_block_reference != expected.control_block_reference
            || declaration.data_set_reference != expected.data_set_reference
            || declaration.goose_id != expected.goose_id
            || declaration.configuration_revision != expected.configuration_revision
        {
            return Err(config_error(
                "GOOSE receiving declaration differs from its retained host catalogue",
            ));
        }
        Ok(())
    }
    /// Construct the complete native wire declaration without copying its host-owned type tree.
    /// The source-group owner must still establish profile, namespace, simulation, clock,
    /// security and atomic publication before this value can create a receiving runtime.
    fn wire_declaration(&self, selection: WireSelection) -> DriverResult<Declaration> {
        let view = self.view()?;
        if let DeclarationSource::Published { contract, .. } = view.declarations {
            if !contract
                .model()
                .domains
                .iter()
                .any(|domain| domain == &view.reference.domain)
            {
                return Err(config_error(
                    "GOOSE wire source is outside its exact captured documentary scope",
                ));
            }
        }
        if self.control_block_reference.len() > 512
            || self.data_set_reference.len() > 512
            || self.goose_id.is_empty()
            || self.goose_id.len() > 512
        {
            return Err(config_error(
                "GOOSE wire identity exceeds its exact binding limits",
            ));
        }
        if view.relationships.iter().any(|value| {
            value.unknown != 0
                || value.status != ng_proto_iec61850::engineering::comparison::Status::Agreement
        }) {
            return Err(config_error(
                "GOOSE wire compilation requires every complete type relationship",
            ));
        }
        let destination = view
            .network
            .destination
            .ok_or_else(|| config_error("GOOSE destination MAC is not explicitly declared"))?;
        let app_id = view
            .network
            .app_id
            .ok_or_else(|| config_error("GOOSE APPID is not explicitly declared"))?;
        if !matches!(app_id,0x0000..=0x3fff|0x8000..=0xbfff)
            || selection.publisher == [0; 6]
            || selection.publisher[0] & 1 != 0
        {
            return Err(config_error("GOOSE wire source or APPID type is invalid"));
        }
        if !matches!(selection.reserved_one, 0 | 0x8000) || selection.reserved_two != 0 {
            return Err(config_error("GOOSE unsupported ordinary header extension"));
        }
        if let Vlan::Tagged {
            identifier,
            priority,
            drop_eligible,
        } = selection.vlan
        {
            if identifier > 4094
                || priority > 7
                || drop_eligible
                || view
                    .network
                    .vlan_id
                    .is_some_and(|value| value != identifier)
                || view
                    .network
                    .vlan_priority
                    .is_some_and(|value| value != priority)
            {
                return Err(config_error(
                    "GOOSE selected VLAN contradicts its explicit declaration",
                ));
            }
        }
        Ok(Declaration {
            ethernet: EthernetHeader {
                destination,
                source: selection.publisher,
                vlan: selection.vlan,
            },
            header: Header {
                app_id,
                reserved_one: selection.reserved_one,
                reserved_two: selection.reserved_two,
            },
            control_block_reference: Arc::clone(&self.control_block_reference),
            data_set_reference: Arc::clone(&self.data_set_reference),
            goose_id: Some(Arc::clone(&self.goose_id)),
            configuration_revision: view
                .control
                .conf_rev
                .ok_or_else(|| config_error("GOOSE catalogue lost ConfRev"))?,
            pdu_flag: selection.pdu_flag,
            members: Arc::clone(&self.types),
        })
    }
    /// Compile from verified host originals without parsing caller-supplied member types.
    pub async fn compile(
        reference: Reference,
        originals: &dyn Originals,
        bounds: Bounds,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> DriverResult<Arc<CompilationOutput>> {
        if reference.declaration.digest == reference.observation.digest
            || bounds.max_original_bytes == 0
            || bounds.max_graph_bytes == 0
            || bounds.max_type_bytes == 0
            || bounds.max_catalog_bytes == 0
            || bounds.max_work == 0
            || bounds.max_depth > 64
        {
            return Err(config_error(
                "GOOSE source/compiler bounds or distinct originals are invalid",
            ));
        }
        for value in [
            &reference.domain,
            &reference.control,
            &reference.access_point,
            &reference.subnetwork,
        ] {
            if value.is_empty()
                || value.len() > 255
                || !value.is_ascii()
                || value.bytes().any(|byte| byte.is_ascii_control())
            {
                return Err(config_error(
                    "GOOSE requires exact bounded source selections",
                ));
            }
        }
        let context = ReadContext {
            deadline,
            cancel: cancel.clone(),
            max_bytes: bounds.max_original_bytes,
            max_model_bytes: bounds.max_graph_bytes,
        };
        let declaration = originals
            .model(reference.declaration.digest, context.clone())
            .await?;
        let observation = originals
            .model(reference.observation.digest, context)
            .await?;
        if declaration.digest != reference.declaration.digest
            || observation.digest != reference.observation.digest
            || !matches!(declaration.provenance, Provenance::Scl { .. })
            || !matches!(observation.provenance, Provenance::Mms { .. })
        {
            return Err(config_error(
                "GOOSE source compiler rejected substituted digest or source role",
            ));
        }
        let provenance = observation.provenance.clone();
        declaration.declarations.validate(&declaration.provenance)?;
        observation.declarations.validate(&observation.provenance)?;
        let declarations = observation.declarations;
        let declaration = graph(declaration.graph, bounds.max_graph_bytes)?;
        let observation = graph(observation.graph, bounds.max_graph_bytes)?;
        // The genuine host engineering owner reserves count/bytes before CPU work,
        // retains the job through actual join and attaches its result reservation.
        originals
            .compile(
                Box::new(Job {
                    reference,
                    declaration,
                    observation,
                    provenance,
                    declarations,
                    bounds,
                }),
                deadline,
                cancel,
            )
            .await
    }

    /// Inspect exact original native definitions without copying names or access trees.
    pub fn view(&self) -> DriverResult<View<'_>> {
        let declared = self
            ._declaration
            .model()
            .servers()
            .get(self.reference.declaration.server)
            .and_then(|server| server.device(&self.reference.domain))
            .and_then(|device| device.node("LLN0"))
            .ok_or_else(|| config_error("catalog lost its immutable declaration owner"))?;
        let control = declared
            .goose
            .iter()
            .find(|control| control.name.as_ref() == self.reference.control)
            .ok_or_else(|| config_error("catalog lost its immutable control owner"))?;
        let address = control
            .addresses
            .iter()
            .find(|address| {
                address.access_point.as_ref() == self.reference.access_point
                    && address.subnetwork.as_ref() == self.reference.subnetwork
            })
            .ok_or_else(|| config_error("catalog lost its immutable network owner"))?;
        let data_set = control
            .data_set
            .and_then(|index| declared.data_sets.get(index))
            .ok_or_else(|| config_error("catalog lost its immutable data set owner"))?;
        let observed = self
            ._observation
            .model()
            .servers()
            .get(self.reference.observation.server)
            .and_then(|server| server.device(&self.reference.domain))
            .and_then(|device| device.node("LLN0"))
            .and_then(|node| node.data_sets.iter().find(|set| set.name == data_set.name))
            .ok_or_else(|| config_error("catalog lost its immutable observation owner"))?;
        Ok(View {
            reference: &self.reference,
            types: &self.types,
            relationships: &self.relationships,
            observation: &self.observation,
            declarations: &self.declarations,
            control,
            address,
            network: self.network,
            data_set,
            members: &observed.members,
        })
    }
}

/// This job has no async runtime; all original graphs carry their actual host admission.
struct Job {
    reference: Reference,
    declaration: Arc<Compiled<Model>>,
    observation: Arc<Compiled<Model>>,
    provenance: Provenance,
    declarations: DeclarationSource,
    bounds: Bounds,
}

impl Compilation for Job {
    fn max_bytes(&self) -> usize {
        self.bounds.max_catalog_bytes
    }
    fn max_work(&self) -> usize {
        self.bounds.max_work
    }
    fn execute(self: Box<Self>, context: CompileContext) -> DriverResult<CompilationValue> {
        context.check()?;
        let Self {
            reference,
            declaration,
            observation,
            provenance,
            declarations,
            bounds,
        } = *self;
        let fixed = [
            size_of::<Catalog>(),
            size_of::<Job>(),
            size_of::<Wire>(),
            size_of::<SourceOwner>(),
            reference.domain.capacity(),
            reference.control.capacity(),
            reference.access_point.capacity(),
            reference.subnetwork.capacity(),
            size_of::<[usize; 8]>(),
        ]
        .into_iter()
        .try_fold(0usize, |sum, bytes| sum.checked_add(bytes))
        .ok_or_else(|| DriverError::ResourceExhausted {
            resource: "source catalog fixed storage".into(),
        })?;
        // Plan construction and Vec-to-Arc transfer can coexist. Reserve both
        // before creating any selected type; nested trees are moved, never cloned.
        let mut type_bytes = context
            .max_bytes
            .checked_sub(fixed)
            .map(|bytes| bytes / 2)
            .filter(|bytes| *bytes > 0)
            .ok_or_else(|| DriverError::ResourceExhausted {
                resource: "source catalog construction bytes".into(),
            })?
            .min(bounds.max_type_bytes);
        let declared = declaration
            .model()
            .servers()
            .get(reference.declaration.server)
            .ok_or_else(|| config_error("declared server ordinal is out of range"))?;
        let observed = observation
            .model()
            .servers()
            .get(reference.observation.server)
            .ok_or_else(|| config_error("observed server ordinal is out of range"))?;
        let mut applicability_work = 0;
        let mapping = match &declarations {
            DeclarationSource::Published { contract, .. }
                if contract
                    .model()
                    .domains
                    .iter()
                    .any(|domain| domain == &reference.domain) =>
            {
                let applicability = Applicability::try_from(ApplicabilityInput {
                    contract: contract.model(),
                    maximum_bytes: type_bytes,
                    maximum_work: context.max_work,
                    checkpoint: &mut || context.check(),
                })?;
                type_bytes = type_bytes
                    .checked_sub(applicability.reserved_bytes())
                    .filter(|bytes| *bytes > 0)
                    .ok_or_else(|| DriverError::ResourceExhausted {
                        resource: "source catalog applicability bytes".into(),
                    })?;
                applicability_work = applicability.work_used();
                applicability.mapping(&reference.domain)?
            }
            DeclarationSource::Published { .. }
            | DeclarationSource::Unrecorded
            | DeclarationSource::NotApplicable => None,
        };
        let mut checkpoint = || {
            context.check().map_err(|_| {
                ProtocolError::InvalidConfiguration("source preparation authority expired")
            })
        };
        let mut type_charge = 0;
        let plan = Plan::compile(
            declared,
            observed,
            Selection {
                domain: &reference.domain,
                control: &reference.control,
                access_point: &reference.access_point,
                subnetwork: &reference.subnetwork,
            },
            mapping,
            Limits {
                max_work: context
                    .max_work
                    .checked_sub(applicability_work)
                    .filter(|work| *work > 0)
                    .ok_or_else(|| DriverError::ResourceExhausted {
                        resource: "source catalog applicability work".into(),
                    })?,
                types: TypeLimits {
                    max_depth: bounds.max_depth,
                    max_array_elements: u32::MAX,
                    max_bytes: type_bytes,
                },
            },
            &mut type_charge,
            &mut checkpoint,
        )
        .map_err(|error| {
            context.check().err().unwrap_or_else(|| match error {
                ProtocolError::LimitExceeded { .. } | ProtocolError::AllocationFailed => {
                    DriverError::ResourceExhausted {
                        resource: error.to_string(),
                    }
                }
                _ => config_error(error.to_string()),
            })
        })?;
        context.check()?;
        let transfer = plan
            .members
            .len()
            .checked_mul(size_of::<Shape>())
            .and_then(|bytes| bytes.checked_add(2 * size_of::<usize>()))
            .and_then(|bytes| {
                (plan.relationships.capacity() - plan.relationships.len())
                    .checked_mul(size_of::<
                        ng_proto_iec61850::engineering::subscription::Relationship,
                    >())
                    .and_then(|spare| bytes.checked_add(spare))
            })
            .ok_or_else(|| DriverError::ResourceExhausted {
                resource: "source catalog transfer storage".into(),
            })?;
        let retained_bytes = fixed
            .checked_add(type_charge)
            .and_then(|bytes| bytes.checked_add(transfer))
            .filter(|bytes| *bytes <= context.max_bytes)
            .ok_or_else(|| DriverError::ResourceExhausted {
                resource: "source catalog retained bytes".into(),
            })?;
        let identity_bytes = plan
            .domain
            .len()
            .saturating_mul(2)
            .saturating_add(plan.control.name.len())
            .saturating_add(plan.declaration.name.len())
            .saturating_add(plan.control.go_id.len())
            .saturating_add(256);
        let retained_bytes = retained_bytes
            .checked_add(identity_bytes)
            .filter(|bytes| *bytes <= context.max_bytes)
            .ok_or_else(|| DriverError::ResourceExhausted {
                resource: "source catalog wire identity storage".into(),
            })?;
        let control_block_reference: Arc<str> =
            format!("{}/LLN0$GO${}", plan.domain, plan.control.name).into();
        let data_set_reference: Arc<str> =
            format!("{}/LLN0${}", plan.domain, plan.declaration.name).into();
        let goose_id = Arc::from(plan.control.go_id.as_ref());
        let types = Arc::from(plan.members);
        let relationships = plan.relationships;
        let work_used = plan
            .work_used
            .checked_add(applicability_work)
            .filter(|work| *work <= context.max_work)
            .ok_or_else(|| DriverError::ResourceExhausted {
                resource: "source catalog complete work".into(),
            })?;
        context.check()?;
        Ok(CompilationValue {
            value: Box::new(Catalog {
                reference,
                types,
                relationships,
                observation: provenance,
                declarations,
                work_used,
                network: plan.network,
                control_block_reference,
                data_set_reference,
                goose_id,
                _declaration: declaration,
                _observation: observation,
            }),
            retained_bytes,
        })
    }
}

/// Never copy or erase a graph's host admission to obtain a protocol view.
fn graph(graph: Arc<dyn Graph>, maximum: usize) -> DriverResult<Arc<Compiled<Model>>> {
    let graph = graph
        .downcast_arc::<Compiled<Model>>()
        .map_err(|_| config_error("host source graph type is not canonical IEC engineering"))?;
    if graph.reserved_bytes == 0 || graph.reserved_bytes > maximum {
        return Err(config_error(
            "host source graph exceeds caller retention admission",
        ));
    }
    Ok(graph)
}
