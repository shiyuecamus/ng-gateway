//! Bounded wire primitives for the gateway's IEC 61850 protocol implementation.
//!
//! BER follows ITU-T X.690, and the transport module implements the RFC 1006
//! class-0 framing subset. Session, Presentation and ACSE modules implement
//! explicitly documented OSI subsets with caller-owned time and resource budgets.
//! This crate does not yet claim IEC 61850-8-1 profile conformance or a complete
//! production MMS association: application schemas and the network association owner must
//! validate their negotiated contexts, mandatory fields and capabilities.

#![forbid(unsafe_code)]

mod xml;

pub mod acse;
pub mod asn1;
pub mod ber;
pub mod engineering;
pub mod error;
pub mod goose;
pub mod mms;
pub mod nsd;
pub mod presentation;
pub mod scl;
pub mod session;
pub mod transport;
