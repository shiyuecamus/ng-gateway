//! Normal-mode X.226 (07/1994) connection and kernel user-data codecs.
//!
//! Sources: <https://www.itu.int/rec/T-REC-X.226-199407-I/en>, §§6–8 and Annex A.
//! Context management, restoration, X.410 mode, default context and CPC alternate
//! encodings are outside this first subset. No IEC 61850-8-1 presentation-context
//! IDs, selectors or application profiles are guessed from observed traffic.
//!
//! X.226 Corrigendum 1 (07/2015) was separately checked: its changes affect
//! Annex A.27–A.29 synchronization, activity and resynchronization outside this
//! subset, not the connection and data schemas implemented here.
//! <https://www.itu.int/dms_pubrec/itu-t/rec/x/T-REC-X.226-201507-I!Cor1!PDF-E.pdf>

pub mod codec;

pub mod machine;
