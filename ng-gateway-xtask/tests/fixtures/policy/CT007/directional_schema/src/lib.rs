use serde::{
    de::{self, Visitor},
    ser::Serializer,
    Deserialize, Deserializer, Serialize,
};
use std::{fmt, str::FromStr};

#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(transparent))]
pub struct DecimalRevision(#[cfg_attr(test, schemars(schema_with = "tests::revision_schema"))] u64);

impl FromStr for DecimalRevision {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let bytes = value.as_bytes();
        if bytes.is_empty()
            || (bytes.len() > 1 && bytes[0] == b'0')
            || !bytes.iter().all(u8::is_ascii_digit)
        {
            return Err("invalid unsigned decimal string");
        }
        value
            .parse::<u64>()
            .map(Self)
            .map_err(|_| "revision exceeds u64")
    }
}

impl Serialize for DecimalRevision {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for DecimalRevision {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct DecimalString;

        impl Visitor<'_> for DecimalString {
            type Value = DecimalRevision;

            fn expecting(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
                output.write_str("an unsigned 64-bit decimal string")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                value.parse().map_err(E::custom)
            }
        }

        deserializer.deserialize_str(DecimalString)
    }
}

#[derive(Deserialize, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Envelope<T> {
    pub data: T,
}

#[derive(Deserialize, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub expected_revision: DecimalRevision,
    #[serde(skip_serializing)]
    pub reason: String,
    #[serde(skip_deserializing)]
    pub committed: bool,
}

#[cfg(test)]
mod tests {
    use super::{Change, DecimalRevision, Envelope};
    use schemars::{generate::SchemaSettings, json_schema, JsonSchema, Schema, SchemaGenerator};
    use serde_json::Value;
    use std::{env, error::Error, fs, path::Path};

    pub(super) fn revision_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": "^(0|[1-9][0-9]{0,19})$",
            "format": "gateway-uint64-decimal",
        })
    }

    fn encode<T: JsonSchema>(settings: SchemaSettings) -> Result<Vec<u8>, serde_json::Error> {
        let root = settings.into_generator().into_root_schema_for::<T>();
        serde_json::to_vec_pretty(&root)
    }

    #[test]
    fn emits_directional_wire_and_runs_real_serde() -> Result<(), Box<dyn Error>> {
        let output =
            env::var_os("NG_FOUNDATION_CT007_SCHEMA_OUTPUT").ok_or("Missing schema output path")?;
        let output = Path::new(&output);
        fs::create_dir(output)?;
        let on_wire = include_bytes!("../request.json");
        let decoded: Envelope<Change> = serde_json::from_slice(on_wire)?;
        assert_eq!(decoded.data.expected_revision, DecimalRevision(u64::MAX));
        assert!(
            serde_json::from_slice::<Envelope<Change>>(include_bytes!("../forged.json")).is_err()
        );
        for invalid in [
            r#"{"data":{"expected_revision":18446744073709551615,"reason":"maintenance"}}"#,
            r#"{"data":{"expected_revision":"18446744073709551616","reason":"maintenance"}}"#,
            r#"{"data":{"expected_revision":"01","reason":"maintenance"}}"#,
        ] {
            assert!(
                serde_json::from_str::<Envelope<Change>>(invalid).is_err(),
                "{invalid}"
            );
        }
        let escaped: Envelope<Change> = serde_json::from_str(
            r#"{"data":{"expected_revision":"\u0031","reason":"maintenance"}}"#,
        )?;
        assert_eq!(escaped.data.expected_revision, DecimalRevision(1));
        let actual = serde_json::to_vec(&Envelope {
            data: Change {
                expected_revision: decoded.data.expected_revision,
                reason: decoded.data.reason,
                committed: true,
            },
        })?;
        fs::write(output.join("response.json"), &actual)?;
        assert_eq!(
            serde_json::from_slice::<Value>(&actual)?,
            serde_json::json!({"data":{"expected_revision":"18446744073709551615","committed":true}})
        );
        for (file, settings) in [
            (
                "input.schema.json",
                SchemaSettings::draft2020_12().for_deserialize(),
            ),
            (
                "output.schema.json",
                SchemaSettings::draft2020_12().for_serialize(),
            ),
        ] {
            fs::write(output.join(file), encode::<Envelope<Change>>(settings)?)?;
        }
        Ok(())
    }
}
