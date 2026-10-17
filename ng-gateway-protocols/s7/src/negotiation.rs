//! Qualify original connection and application offers without peer-default guessing.

use crate::{
    error::Error,
    pdu::{Kind, Pdu},
    transport::{Packet, Tpdu, MAX_TPDU_BYTES},
    tsap::Tsap,
};
use bytes::{BufMut, Bytes, BytesMut};

/// The exact original class-0 connection offer, retained until its CC is qualified.
#[derive(Debug, Clone, Copy)]
pub struct ConnectionOffer {
    /// This request's nonzero local connection reference.
    pub reference: u16,
    /// Calling endpoint.
    pub source: Tsap,
    /// Called endpoint.
    pub destination: Tsap,
    /// Offered standard TPDU size exponent.
    pub size_exponent: u8,
}

impl ConnectionOffer {
    /// Encode the complete CR only after all offered fields are qualified.
    pub fn encode(self) -> Result<Bytes, Error> {
        if self.reference == 0 || !(7..=16).contains(&self.size_exponent) {
            return Err(Error::Value("COTP offer"));
        }
        let mut output = BytesMut::with_capacity(22);
        output.extend_from_slice(&[3, 0, 0, 22, 17, 0xe0, 0, 0]);
        output.put_u16(self.reference);
        output.extend_from_slice(&[0, 0xc1, 2]);
        output.put_u16(u16::from(self.source));
        output.extend_from_slice(&[0xc2, 2]);
        output.put_u16(u16::from(self.destination));
        output.extend_from_slice(&[0xc0, 1, self.size_exponent]);
        Ok(output.freeze())
    }

    /// CC must belong to this exact CR. Optional TSAPs retain optional presence;
    /// the effective local limit is never enlarged by an omitted size parameter.
    pub fn accept(self, packet: &[u8]) -> Result<usize, Error> {
        if self.reference == 0 || !(7..=16).contains(&self.size_exponent) {
            return Err(Error::Value("COTP offer"));
        }
        let packet = Packet::decode(packet, MAX_TPDU_BYTES)?;
        let Tpdu::Confirm(connection) = packet.tpdu else {
            return Err(Error::Value("expected COTP CC"));
        };
        if connection.destination_reference != self.reference
            || connection.source_reference == 0
            || connection.class_options != 0
            || !connection.user_data.is_empty()
        {
            return Err(Error::Value("COTP connection qualification"));
        }
        if connection
            .parameters
            .source()
            .is_some_and(|source| source != <[u8; 2]>::from(self.source))
            || connection
                .parameters
                .destination()
                .is_some_and(|destination| destination != <[u8; 2]>::from(self.destination))
        {
            return Err(Error::Value("CC endpoint mismatch"));
        }
        if connection
            .parameters
            .size_exponent()
            .is_some_and(|size| size > self.size_exponent)
        {
            return Err(Error::Value("CC enlarged TPDU offer"));
        }
        Ok(connection
            .parameters
            .maximum_tpdu()
            .min((1usize << self.size_exponent).min(MAX_TPDU_BYTES)))
    }
}

/// Actual application limits offered and accepted in both directions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Setup {
    /// Calling station's maximum outstanding jobs, used for the client's send window.
    pub amq_caller: u16,
    /// Called station's maximum outstanding jobs in the reverse direction.
    pub amq_callee: u16,
    /// Complete application PDU size, excluding TPKT/COTP.
    pub pdu_len: u16,
}

impl Setup {
    /// This implementation profile supports complete application PDUs of at least 240 octets.
    pub fn validate(self) -> Result<(), Error> {
        if self.amq_caller == 0 || self.amq_callee == 0 || self.pdu_len < 240 {
            return Err(Error::Value("SetupCommunication limits"));
        }
        Ok(())
    }

    /// Encode the exact original SetupCommunication offer.
    pub fn request(self, reference: u16) -> Result<Bytes, Error> {
        self.validate()?;
        let mut output = BytesMut::with_capacity(18);
        output.extend_from_slice(&[0x32, 1, 0, 0]);
        output.put_u16(reference);
        output.extend_from_slice(&[0, 8, 0, 0, 0xf0, 0]);
        output.put_u16(self.amq_caller);
        output.put_u16(self.amq_callee);
        output.put_u16(self.pdu_len);
        Ok(output.freeze())
    }

    /// Accept only this exact successful setup reply and limits within the original offer.
    pub fn accept(self, reference: u16, raw: &[u8]) -> Result<Self, Error> {
        self.validate()?;
        let pdu = Pdu::try_from(raw)?;
        if pdu.kind() != Kind::AckData || pdu.reference() != reference || pdu.redundancy() != 0 {
            return Err(Error::Value("SetupCommunication response association"));
        }
        if let Some(code) = pdu.status().filter(|code| *code != 0) {
            return Err(Error::Rejected { code });
        }
        let parameters = pdu.parameters();
        if parameters.len() != 8 || parameters[..2] != [0xf0, 0] || !pdu.data().is_empty() {
            return Err(Error::Value("SetupCommunication response layout"));
        }
        let accepted = Self {
            amq_caller: u16::from_be_bytes([parameters[2], parameters[3]]),
            amq_callee: u16::from_be_bytes([parameters[4], parameters[5]]),
            pdu_len: u16::from_be_bytes([parameters[6], parameters[7]]),
        };
        accepted.validate()?;
        if accepted.amq_caller > self.amq_caller
            || accepted.amq_callee > self.amq_callee
            || accepted.pdu_len > self.pdu_len
        {
            return Err(Error::Value("SetupCommunication enlarged offer"));
        }
        Ok(accepted)
    }
}
