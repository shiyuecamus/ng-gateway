//! Bounded MMS wire types and request ownership, without IO or implicit clocks.
//!
//! Public syntax references include Wireshark's MMS ASN.1 (SISCO-derived 1994
//! schema with documented later extensions) and independently exercised
//! libIEC61850 public APIs. They are not substitutes for the full ISO 9506 text.
//! No full ISO 9506 or IEC 61850 edition/profile conformance is asserted.
//!
//! References used to cross-check public wire facts (no protocol source copied):
//! - <https://github.com/wireshark/wireshark/blob/7caf6e0b965c594e497c451d25273393f1869318/epan/dissectors/asn1/mms/mms.asn>
//! - <https://support.mz-automation.de/doc/libiec61850/c/latest/group__mms__client__api__group.html>
//! - Fixed independent peer: libIEC61850 v1.6.1, commit
//!   `a13961110b8238d2d8ea577c1fb7592ba3017ad8`, built only in an external directory.
//!
//! This slice supports bounded directory/type queries, explicit and named Read,
//! Write, InformationReport syntax, control-report classification and the Ed2
//! report field layout and bounded AlternateAccess syntax. Profile adapters must verify
//! selection semantics; address access, companion-standard details, Initiate extensions and other service families remain
//! explicit unsupported results. Negotiation requires explicit peer PDU/nesting limits;
//! omitted-value rules and IEC edition-specific capability policy remain unverified.
//! GeneralizedTime, BCD and ASN.1 REAL Data encodings are outside the Data subset;
//! their type descriptions may still be observed during discovery.
//! libIEC61850's public Data decoder rejected tested 128-bit extrema; their
//! no-truncation vectors use independent pyasn1/LibreSSL verification instead.
//! A live software-peer test does not establish full ISO/IEC or real-IED conformance.

pub mod alternate;

pub mod data;

pub mod model;

pub mod initiate;

pub mod codec;

pub mod named;

pub mod owner;

pub mod report;

pub mod control;
