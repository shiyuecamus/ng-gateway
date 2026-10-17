//! Owned discovery, response admission and ordered scalar-read completion.

use super::{shape::ReadShape, types::ReadTarget, ReadBatch};
use crate::{
    error::{EtherNetIpError, Result},
    logix::ControllerRevision,
    request::{ReadCompletion, RequestOptions, ScalarRead, ScalarReadError, ServiceStatus},
    scalar::{self, invalid, ScalarType},
    EipClient,
};
use std::time::SystemTime;

/// Unpublished results and layouts remain owned until every revision guard passes.
struct Admission {
    /// Complete successful reply bounds, absent for an explicitly refused leaf.
    shapes: Vec<Option<ReadShape>>,
    /// Exactly one final result slot for every original physical input.
    values: Vec<Option<ScalarRead>>,
    /// Controller generation shared by all actual structured observations.
    revision: Option<ControllerRevision>,
    /// Discovery/model work requires a guard before subsequent data messages.
    discovered: bool,
}

impl Admission {
    /// Admit one complete shape before any corresponding data message. Local
    /// capacity refusal occupies its original result slot without consuming I/O.
    fn admit_shape(
        &mut self,
        index: usize,
        shape: ReadShape,
        options: &RequestOptions,
    ) -> Result<()> {
        options.check()?;
        let outer = crate::cpf::UNCONNECTED_HEADER_BYTES
            + if options.mode == crate::request::MessagingMode::UnconnectedSend {
                4
            } else {
                0
            };
        let minimum_body_bytes = outer
            .checked_add(shape.minimum_reply_bytes(options.scalar_profile)?)
            .ok_or_else(|| invalid("scalar minimum body size overflow"))?;
        if minimum_body_bytes > options.max_response_bytes {
            self.shapes[index] = None;
            self.values[index] = Some(ScalarRead {
                value: Err(ScalarReadError::ResponseCapacity {
                    minimum_body_bytes,
                    limit: options.max_response_bytes,
                }),
                source_type: match shape {
                    ReadShape::Fixed(_) => None,
                    ReadShape::Learned(kind) => Some(kind),
                    ReadShape::Logix(_) => Some(ScalarType::AbbreviatedStructure),
                },
                received_at: SystemTime::now(),
            });
        } else {
            self.shapes[index] = Some(shape);
        }
        Ok(())
    }
}

/// A probe is never an application value or a successful collection observation.
enum Probe {
    /// Only the self-describing native datatype was observed.
    Kind(ScalarType),
    /// A complete correlated refusal is aligned to this original leaf.
    Refused(ScalarRead),
}

impl EipClient {
    /// Read one declared logical work scope using bounded physical messages.
    /// All results retain original positions and actual response reception times.
    pub async fn read_scalar_batch(
        mut self,
        batch: &ReadBatch<'_>,
        options: RequestOptions,
    ) -> Result<ReadCompletion> {
        self.admit_owned_request(&options)?;
        self.request_options = Some(options);
        let mut admission = self.admit_read_shapes(batch).await?;
        if admission.discovered {
            if let Some(expected) = admission.revision {
                let actual = self.controller_revision().await?;
                self.require_revision(expected, actual)?;
            }
        }
        let options = self
            .request_options
            .as_ref()
            .ok_or_else(|| invalid("read lost original capability"))?;
        options.check()?;
        let packets = batch.plan(&admission.shapes, options, self.controller_profile()?)?;
        for packet in packets {
            self.request_options
                .as_ref()
                .ok_or_else(|| invalid("read lost original capability"))?
                .check()?;
            let response = match self.send_cip_request(&packet.packet).await {
                Ok(response) => response,
                Err(EtherNetIpError::ServiceRejected {
                    service: 0xCC,
                    general_status,
                    additional_status,
                }) if packet.single => {
                    admission.values[packet.indices[0]] = Some(refused(
                        ServiceStatus {
                            service: 0xCC,
                            general_status,
                            additional_status,
                        },
                        SystemTime::now(),
                    ));
                    continue;
                }
                Err(error) => return Err(error),
            };
            let received_at = SystemTime::now();
            let data = self.extract_cip_from_response(&response)?;
            let replies = if packet.single {
                vec![data]
            } else {
                scalar::msp::replies(data, packet.indices.len())?
            };
            for (index, reply) in packet.indices.into_iter().zip(replies) {
                let target = batch.targets[index];
                let shape = admission.shapes[index]
                    .ok_or_else(|| invalid("wire read has no admitted shape"))?;
                let (status, payload) = scalar::status(reply, 0xCC)?;
                if status.general_status != 0 {
                    admission.values[index] = Some(refused(status, received_at));
                    continue;
                }
                let kind = source_type(payload)?;
                let value = if !target.types.accepts(kind) {
                    Err(ScalarReadError::TypeMismatch {
                        expected_mask: target.types.bits(),
                        actual: kind,
                    })
                } else {
                    if !shape.accepts(kind) {
                        return Err(invalid(
                            "native storage representation changed within its association",
                        ));
                    }
                    let options = self
                        .request_options
                        .as_ref()
                        .ok_or_else(|| invalid("read lost original capability"))?;
                    options.check()?;
                    match scalar::decode(payload, options.scalar_profile, shape.template()) {
                        Ok(value) => Ok(value),
                        Err(EtherNetIpError::StringTooLong {
                            max_length,
                            actual_length,
                        }) => Err(ScalarReadError::StringCapacity {
                            max_length,
                            actual_length,
                        }),
                        Err(EtherNetIpError::InvalidString { reason }) => {
                            Err(ScalarReadError::TextEncoding { reason })
                        }
                        Err(error) => return Err(error),
                    }
                };
                self.request_options
                    .as_ref()
                    .ok_or_else(|| invalid("read lost original capability"))?
                    .check()?;
                admission.values[index] = Some(ScalarRead {
                    value,
                    source_type: Some(kind),
                    received_at,
                });
            }
        }
        if let Some(expected) = admission.revision {
            let actual = self.controller_revision().await?;
            self.require_revision(expected, actual)?;
        }
        self.request_options
            .as_ref()
            .ok_or_else(|| invalid("read lost original capability"))?
            .check()?;
        let values = admission
            .values
            .into_iter()
            .map(|value| value.ok_or_else(|| invalid("native read result coverage is incomplete")))
            .collect::<Result<Vec<_>>>()?;
        self.request_options = None;
        Ok(ReadCompletion {
            client: self,
            values,
        })
    }

    /// Establish variable native layouts before any multi-service data request.
    async fn admit_read_shapes(&mut self, batch: &ReadBatch<'_>) -> Result<Admission> {
        let count = batch.targets.len();
        let mut admission = Admission {
            shapes: vec![None; count],
            values: std::iter::repeat_with(|| None).take(count).collect(),
            revision: None,
            discovered: false,
        };
        let options = self
            .request_options
            .as_ref()
            .ok_or_else(|| invalid("shape admission lost original capability"))?;
        // Fixed and cached layouts can be refused before an unnecessary model
        // guard. No successful value is inferred from these cached facts.
        for (index, target) in batch.targets.iter().enumerate() {
            let known = if !target.types.has_text() {
                Some(ReadShape::Fixed(target.types))
            } else if let Some(template) = self.logix.string(target.address.read_path()) {
                Some(ReadShape::Logix(template))
            } else {
                self.logix
                    .wire_type(target.address.read_path())
                    .map(ReadShape::Learned)
            };
            if let Some(shape) = known {
                admission.admit_shape(index, shape, options)?;
            }
        }
        if batch
            .targets
            .iter()
            .enumerate()
            .any(|(index, target)| admission.values[index].is_none() && target.types.has_text())
        {
            if let Some(expected) = self.logix.revision {
                let actual = self.controller_revision().await?;
                self.require_revision(expected, actual)?;
                admission.revision = Some(expected);
            }
        }
        for (index, &target) in batch.targets.iter().enumerate() {
            if admission.values[index].is_some() {
                continue;
            }
            let options = self
                .request_options
                .as_ref()
                .ok_or_else(|| invalid("discovery lost original capability"))?;
            options.check()?;
            let limits = options.metadata_limits;
            if !target.types.has_text() {
                continue;
            }
            let shape = if let Some(shape) = admission.shapes[index] {
                shape
            } else if admission.revision.is_some() {
                admission.discovered = true;
                self.resolve_read_layout(target.address).await?
            } else {
                admission.discovered = true;
                match self.probe_read_kind(target).await? {
                    Probe::Refused(result) => {
                        admission.values[index] = Some(result);
                        continue;
                    }
                    Probe::Kind(ScalarType::AbbreviatedStructure) => {
                        if self.controller_profile()?
                            != crate::controller::ControllerProfile::Logix5000
                        {
                            admission.values[index] = Some(ScalarRead {
                                value: Err(ScalarReadError::UnsupportedProfile {
                                    profile: crate::controller::ControllerProfile::CountedScalar,
                                    operation: "Logix structure metadata",
                                }),
                                source_type: Some(ScalarType::AbbreviatedStructure),
                                received_at: SystemTime::now(),
                            });
                            continue;
                        }
                        admission.revision = Some(self.begin_metadata_revision().await?);
                        self.resolve_read_layout(target.address).await?
                    }
                    Probe::Kind(kind) => {
                        self.logix
                            .insert_wire_type(target.address.read_path(), kind, limits)?;
                        ReadShape::Learned(kind)
                    }
                }
            };
            let actual = match shape {
                ReadShape::Learned(kind) => kind,
                ReadShape::Logix(_) => ScalarType::AbbreviatedStructure,
                ReadShape::Fixed(_) => {
                    return Err(invalid("discovery returned an unresolved fixed shape"))
                }
            };
            if !target.types.accepts(actual) {
                admission.shapes[index] = None;
                admission.values[index] = Some(ScalarRead {
                    value: Err(ScalarReadError::TypeMismatch {
                        expected_mask: target.types.bits(),
                        actual,
                    }),
                    source_type: Some(actual),
                    received_at: SystemTime::now(),
                });
                continue;
            }
            admission.admit_shape(
                index,
                shape,
                self.request_options
                    .as_ref()
                    .ok_or_else(|| invalid("shape admission lost original capability"))?,
            )?;
        }
        // Only structured observations consume the qualified generation. A
        // refused layout is not an application observation needing publication.
        if !admission
            .shapes
            .iter()
            .any(|shape| matches!(shape, Some(ReadShape::Logix(_))))
        {
            admission.revision = None;
        }
        Ok(admission)
    }

    /// A bounded single-tag probe cannot accidentally solicit a large MSP reply.
    async fn probe_read_kind(&mut self, target: ReadTarget<'_>) -> Result<Probe> {
        let response = self.metadata_exchange(target.address.read_request()).await;
        let response = match response {
            Ok(response) => response,
            Err(EtherNetIpError::ServiceRejected {
                service: 0xCC,
                general_status,
                additional_status,
            }) => {
                return Ok(Probe::Refused(refused(
                    ServiceStatus {
                        service: 0xCC,
                        general_status,
                        additional_status,
                    },
                    SystemTime::now(),
                )));
            }
            Err(error) => return Err(error),
        };
        let (status, payload) = scalar::status(self.extract_cip_from_response(&response)?, 0xCC)?;
        if !matches!(status.general_status, 0 | 6) {
            return Ok(Probe::Refused(refused(status, SystemTime::now())));
        }
        let kind = source_type(payload)?;
        if kind == ScalarType::AbbreviatedStructure && payload.len() < 4 {
            return Err(invalid("probe has an incomplete structure descriptor"));
        }
        if !target.types.accepts(kind) {
            return Ok(Probe::Refused(ScalarRead {
                value: Err(ScalarReadError::TypeMismatch {
                    expected_mask: target.types.bits(),
                    actual: kind,
                }),
                source_type: Some(kind),
                received_at: SystemTime::now(),
            }));
        }
        Ok(Probe::Kind(kind))
    }
}

/// Keep complete service refusals distinct from a missing or malformed transport.
fn refused(status: ServiceStatus, received_at: SystemTime) -> ScalarRead {
    ScalarRead {
        value: Err(ScalarReadError::Service(status)),
        source_type: None,
        received_at,
    }
}

/// Read the type identity before any application-value allocation occurs.
fn source_type(payload: &[u8]) -> Result<ScalarType> {
    let head = payload
        .get(..2)
        .ok_or_else(|| invalid("missing scalar type identity"))?;
    ScalarType::try_from(u16::from_le_bytes([head[0], head[1]]))
}
