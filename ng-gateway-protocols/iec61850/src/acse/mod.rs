//! ITU-T X.227 (04/1995) normal-mode association-control subset.
//!
//! Source: <https://www.itu.int/rec/T-REC-X.227-199504-I/en>, §§7–9.
//! Kernel version 1 is implemented over session version 2. Authentication,
//! application-context negotiation and X.500 form-1 names are explicitly outside
//! this subset; it therefore makes no complete X.227 conformance claim. IEC
//! 61850-8-1 application contexts, authentication policy and profiles are not inferred.

pub mod codec;
pub mod machine;
