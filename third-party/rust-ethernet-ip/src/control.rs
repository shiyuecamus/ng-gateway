//! Owned read-only preparation followed by one explicitly authorized control send.
use crate::{
    error::EtherNetIpError,
    request::{ControlCompletion, RequestOptions, ServiceStatus},
    scalar::ScalarAddress,
    EipClient, PlcValue,
};
use std::{error::Error, fmt};

/// Native evidence of whether this command entered its physical writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureStage {
    /// No control frame reached its writer; preparation reads may have occurred.
    BeforeWriter,
    /// The control frame entered its writer; its effects are uncertain.
    WriterEntered,
}

/// A failed operation retains the native boundary proof and any quiescent owner.
pub struct ControlFailure {
    /// Matching write-service reply observed before a later guard failed.
    /// It does not establish the pinned target or field actuation after that failure.
    pub observed_write_reply: Option<ServiceStatus>,
    /// Exact failure, including native service status where available.
    pub error: EtherNetIpError,
    /// Boundary reached by this command, independent of preparation traffic.
    pub stage: FailureStage,
    /// Present only when the native transport is known to be quiescent.
    pub client: Option<EipClient>,
}
impl fmt::Debug for ControlFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ControlFailure")
            .field("error", &self.error)
            .field("stage", &self.stage)
            .field("quiescent", &self.client.is_some())
            .finish()
    }
}
impl fmt::Display for ControlFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(formatter)
    }
}
impl Error for ControlFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.error)
    }
}

/// One complete native control request, prepared without sending a control frame.
pub struct PreparedWrite {
    client: EipClient,
    packet: Vec<u8>,
    revision: Option<crate::logix::ControllerRevision>,
}
impl PreparedWrite {
    /// Read native width/descriptor as needed under the original request budget.
    /// No control writer can be entered by this constructor.
    pub async fn new(
        mut client: EipClient,
        address: &ScalarAddress,
        value: PlcValue,
        options: RequestOptions,
    ) -> std::result::Result<Self, ControlFailure> {
        let mut quiescent = false;
        let mut revision = None;
        let prepared = async {
            client.admit_owned_request(&options)?;
            quiescent = true;
            let profile = options.scalar_profile;
            address.validate_write(&value)?;
            if address.read_request_bytes() > crate::scalar::MAX_UNCONNECTED_REQUEST_BYTES {
                return Err(EtherNetIpError::Protocol(
                    "Control path exceeds native request capacity".into(),
                ));
            }
            if let PlcValue::String(text) = &value {
                profile.encoded_len(text)?;
            }
            client.request_options = Some(options);
            if address.bit_index().is_some()
                && client.controller_profile()? != crate::controller::ControllerProfile::Logix5000
            {
                return Err(EtherNetIpError::ControllerContract {
                    reason: "controller contract does not admit native Read Modify Write",
                });
            }
            quiescent = false;
            revision = client.controller_guard().await?;
            quiescent = true;
            let observed = if address.needs_profile(&value) {
                quiescent = false;
                let received = client.metadata_exchange(address.read_request()).await;
                if received.is_ok()
                    || matches!(&received, Err(EtherNetIpError::ServiceRejected { .. }))
                {
                    quiescent = true;
                }
                let response = received?;
                Some(
                    crate::scalar::data(client.extract_cip_from_response(&response)?, 0xCC)?
                        .to_vec(),
                )
            } else {
                None
            };
            let template = if matches!(&value, PlcValue::String(_))
                && observed
                    .as_deref()
                    .is_some_and(|data| data.starts_with(&[0xA0, 2]))
            {
                if client.controller_profile()? != crate::controller::ControllerProfile::Logix5000 {
                    return Err(EtherNetIpError::ControllerContract {
                        reason: "controller contract does not admit Logix structure control",
                    });
                }
                quiescent = false;
                let (template, generation) = client.qualify_string(address).await?;
                quiescent = true;
                revision = Some(generation);
                Some(template)
            } else {
                None
            };
            let packet = address.write_request(&value, observed.as_deref(), profile, template)?;
            {
                let guard_request = client.controller_profile()?.guard_request()?;
                let guard = client.encode_owned_cip(&guard_request)?;
                let guard_bytes = crate::cpf::UNCONNECTED_HEADER_BYTES
                    .checked_add(guard.len())
                    .ok_or_else(|| {
                        EtherNetIpError::Protocol("Controller guard request body overflow".into())
                    })?;
                let options = client.request_options.as_ref().ok_or_else(|| {
                    EtherNetIpError::Protocol(
                        "Prepared control lost its metadata capability".into(),
                    )
                })?;
                let bytes = options
                    .max_response_bytes
                    .checked_add(guard_bytes)
                    .and_then(|bytes| bytes.checked_mul(2))
                    .ok_or_else(|| {
                        EtherNetIpError::Protocol("Controller guard byte capacity overflow".into())
                    })?;
                options.admit_metadata_work(2, bytes)?;
            }

            if packet.len() > crate::scalar::MAX_UNCONNECTED_REQUEST_BYTES {
                return Err(EtherNetIpError::Protocol(
                    "Control exceeds native request capacity".into(),
                ));
            }
            Ok(packet)
        }
        .await;
        match prepared {
            Ok(packet) => Ok(Self {
                client,
                packet,
                revision,
            }),
            Err(error) => {
                client.request_options = None;
                Err(ControlFailure {
                    observed_write_reply: None,
                    error,
                    stage: FailureStage::BeforeWriter,
                    client: quiescent.then_some(client),
                })
            }
        }
    }

    /// Send one prepared control after the host has committed its dispatch grant.
    pub async fn send(mut self) -> std::result::Result<ControlCompletion, ControlFailure> {
        let expected = self.packet[0] | 0x80;
        let mut quiescent = true;
        let mut observed_write_reply = None;
        let result = async {
            quiescent = false;
            let actual = self.client.controller_guard().await?;
            quiescent = true;
            if let Some(expected) = self.revision {
                self.client.require_revision(
                    expected,
                    actual.ok_or(EtherNetIpError::ControllerContract {
                        reason: "controller lost its qualified generation model",
                    })?,
                )?;
            }
            let options = self.client.request_options.as_mut().ok_or_else(|| {
                EtherNetIpError::Protocol("Prepared control lost original capability".into())
            })?;
            options.arm_control();
            let status = match self.client.send_cip_request(&self.packet).await {
                Ok(response) => {
                    let data = self.client.extract_cip_from_response(&response)?;
                    let (status, payload) = crate::scalar::status(data, expected)?;
                    if !payload.is_empty() {
                        return Err(EtherNetIpError::Protocol(
                            "Unexpected scalar write response payload".into(),
                        ));
                    }
                    status
                }
                Err(EtherNetIpError::ServiceRejected {
                    service,
                    general_status,
                    additional_status,
                }) if service == expected => ServiceStatus {
                    service,
                    general_status,
                    additional_status,
                },
                Err(error) => return Err(error),
            };
            observed_write_reply = Some(status);
            let actual = self.client.controller_guard().await?;
            if let Some(expected) = self.revision {
                self.client.require_revision(
                    expected,
                    actual.ok_or(EtherNetIpError::ControllerContract {
                        reason: "controller lost its qualified generation model",
                    })?,
                )?;
            }
            if let Some(options) = &self.client.request_options {
                options.check()?;
            }
            observed_write_reply.take().ok_or_else(|| {
                EtherNetIpError::Protocol("Validated write reply ownership is missing".into())
            })
        }
        .await;
        let started = self
            .client
            .request_options
            .as_ref()
            .is_some_and(RequestOptions::control_started);
        self.client.request_options = None;
        match result {
            Ok(status) => Ok(ControlCompletion {
                client: self.client,
                status,
            }),
            Err(error) => Err(ControlFailure {
                observed_write_reply,
                error,
                stage: if started {
                    FailureStage::WriterEntered
                } else {
                    FailureStage::BeforeWriter
                },
                client: (!started && quiescent).then_some(self.client),
            }),
        }
    }
}

impl From<PreparedWrite> for EipClient {
    fn from(mut prepared: PreparedWrite) -> Self {
        prepared.client.request_options = None;
        prepared.client
    }
}
