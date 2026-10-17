//! Caller-owned S7 wire, negotiation and transaction facts without SDK or transport I/O.

#![forbid(unsafe_code)]

pub mod error;
pub mod pdu;
pub mod reassembly;
pub mod transport;
pub mod tsap;

pub mod address;
pub mod negotiation;
pub mod planner;
pub mod scalar;
pub mod transaction;
pub mod value;
pub mod variable;
