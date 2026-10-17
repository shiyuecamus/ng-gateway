//! Connection-oriented session primitives derived from ITU-T X.225 (11/1995).
//!
//! The verified service subset is kernel + duplex, protocol version 2, normal
//! transport, basic GT/DT concatenation, and no transport reuse. Segmentation,
//! connect overflow, tokens, negotiated release and extended concatenation are
//! not implemented. A peer capability is distinct from a required functional
//! unit: unknown extensions/reserved bits follow Annex A.4.3.1.1, while required
//! unsupported functionality is refused during negotiation.
//!
//! Sources: [official edition](https://www.itu.int/rec/T-REC-X.225-199511-I/en),
//! official French PDF (`T-REC-X.225-199511-I!!PDF-F`) and Spanish PDF (`PDF-S`).
//! French `item de connexion`, `délimitation`, and `déconnexion de transport`
//! correspond to Connect/Accept Item, Enclosure Item and Transport Disconnect.
//! The English download returned HTTP 500 during implementation; tables were
//! checked against the same-edition French original and Spanish text. This does
//! not incorporate the 1997 amendments or 2000 corrigendum, and does not claim
//! conformance to the IEC 61850-8-1 session profile or a complete MMS handshake.

pub mod codec;
pub mod machine;
