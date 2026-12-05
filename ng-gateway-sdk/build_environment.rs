//! Canonical global environment declaration shared by SDK fingerprinting and xtask admission.

use serde_json::Value;
use std::{
    collections::{btree_set::IntoIter, BTreeSet},
    error::Error as StdError,
    fmt::{Display, Formatter, Result as FmtResult},
};

/// Invalid declarations cannot become Cargo watch directives or diagnostic variable names.
#[derive(Debug)]
pub struct InvalidEnvironmentNames;

impl Display for InvalidEnvironmentNames {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter.write_str(
            "Build environment inputs must be an explicit array of distinct global variable names",
        )
    }
}

impl StdError for InvalidEnvironmentNames {}

/// Sorted exact global names, with no Cargo-derived aliases or unvalidated log content.
pub struct EnvironmentNames<'a>(BTreeSet<&'a str>);

impl<'a> TryFrom<&'a Value> for EnvironmentNames<'a> {
    type Error = InvalidEnvironmentNames;

    fn try_from(declaration: &'a Value) -> Result<Self, Self::Error> {
        let values = declaration.as_array().ok_or(InvalidEnvironmentNames)?;
        let mut names = BTreeSet::new();
        for value in values {
            let name = value.as_str().ok_or(InvalidEnvironmentNames)?;
            let mut bytes = name.bytes();
            if !bytes
                .next()
                .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
                || !bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                || name.len() > 128
                || matches!(
                    name,
                    "TARGET" | "HOST" | "PROFILE" | "OPT_LEVEL" | "DEBUG" | "OUT_DIR"
                )
                || name.starts_with("CARGO_")
                || name.starts_with("DEP_")
                || !names.insert(name)
            {
                return Err(InvalidEnvironmentNames);
            }
        }
        Ok(Self(names))
    }
}

impl<'a> IntoIterator for EnvironmentNames<'a> {
    type Item = &'a str;
    type IntoIter = IntoIter<&'a str>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}
