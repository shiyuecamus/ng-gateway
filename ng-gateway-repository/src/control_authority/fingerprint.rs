//! Fingerprint receiving on the original SQLite writer transaction.
//!
//! Native backend query error objects remain the existing SQLx/worker boundary.
//! This lemma covers selected field/JSON/validation/canonical text and public
//! owned graph backing; it does not infer arbitrary backend message size from S.

use super::JsonLimits;
use crate::{
    control_operation::{canonical_json, invalid, nonnegative, ControlError},
    native_text::{self, TextError},
    persistence::integer_enum::{OsArch, OsType},
};
use futures_util::StreamExt;
use ng_gateway_domain::{
    domain::driver::DriverArtifactIdentity,
    json_bound::{map_bound, prefix_graph_bound, value_bound_from_slice, ValueBound},
};
use ng_gateway_models::identity::{ChannelId, DeviceId, RouteConfigurationFingerprint};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::Shared,
};
use sea_orm::{
    sqlx::{self, sqlite::SqliteArguments, Arguments, Either, Executor, Sqlite},
    DatabaseTransaction, DbErr, FromQueryResult, QueryResult, RuntimeErr, TryGetError,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::Error as SqlxError;
use std::{
    alloc::Layout,
    any::type_name,
    fmt::{self, Display, Result as FmtResult, Write},
    io::{ErrorKind as StdErrorKind, Result as StdResult, Write as IoWrite},
    mem::size_of,
};

// LIMIT 1 expresses the original SQLx fetch_optional row cap while allowing the
// complete native result/completion stream to drain on this same connection.
const SIZE_SQL: &str = "SELECT length(CAST(COALESCE(c.driver_config,'null') AS BLOB))+length(CAST(COALESCE(d.driver_config,'null') AS BLOB))+length(CAST(COALESCE(a.checksum,'')||COALESCE(a.driver_type,'')||COALESCE(a.version,'')||COALESCE(a.boot_contract,'')||COALESCE(a.sdk_version,'') AS BLOB)) AS config_bytes FROM device d JOIN channel c ON c.id=d.channel_id LEFT JOIN driver a ON a.id=c.driver_id WHERE d.id=? AND c.id=? LIMIT 1";
const CONFIG_SQL: &str = "SELECT c.driver_id,c.driver_config AS channel_config,d.driver_config AS device_config FROM device d JOIN channel c ON c.id=d.channel_id WHERE d.id=? AND c.id=? LIMIT 1";
const ARTIFACT_SQL: &str = "SELECT checksum,driver_type,version,boot_contract,sdk_version,os_type,os_arch,size FROM driver WHERE id=? LIMIT 1";

/// SQLite projection preserving SeaORM's field order and nullable error precedence.
#[derive(FromQueryResult)]
struct DriverArtifactRow {
    checksum: String,
    driver_type: String,
    version: String,
    boot_contract: String,
    sdk_version: String,
    os_type: OsType,
    os_arch: OsArch,
    size: i64,
}

impl From<DriverArtifactRow> for DriverArtifactIdentity {
    fn from(row: DriverArtifactRow) -> Self {
        Self {
            checksum: row.checksum,
            driver_type: row.driver_type,
            version: row.version,
            boot_contract: row.boot_contract,
            sdk_version: row.sdk_version,
            os_type: row.os_type.into(),
            os_arch: row.os_arch.into(),
            size: row.size,
        }
    }
}

const COMPLETION: &str = "fingerprint query did not produce exactly one native completion";
const ENVELOPE_KEYS: [&str; 4] = ["driverId", "artifact", "channel", "device"];
const ARTIFACT_KEYS: [&str; 8] = [
    "checksum",
    "driverType",
    "version",
    "bootContract",
    "sdkVersion",
    "osType",
    "osArch",
    "size",
];

fn add(left: usize, right: usize) -> Result<usize, ControlError> {
    left.checked_add(right)
        .ok_or(ControlError::ReceivingCapacity)
}
fn product(left: usize, right: usize) -> Result<usize, ControlError> {
    left.checked_mul(right)
        .ok_or(ControlError::ReceivingCapacity)
}
/// Pinned String growth includes the old allocation and its replacement.
fn text_peak(length: usize, minimum: usize) -> Result<usize, ControlError> {
    add(length, product(length, 2)?.max(minimum))
}
fn reserve(original: &ByteBudget, bytes: usize) -> Result<ByteLease, ControlError> {
    original
        .reserve(bytes)
        .ok_or(ControlError::ReceivingCapacity)
}
fn grow(work: &mut ByteLease, bytes: usize) -> Result<(), ControlError> {
    if work.grow(bytes) {
        Ok(())
    } else {
        Err(ControlError::ReceivingCapacity)
    }
}
fn release(work: &mut ByteLease, bytes: usize) -> Result<(), ControlError> {
    let remaining = work
        .bytes()
        .checked_sub(bytes)
        .ok_or(ControlError::ReceivingCapacity)?;
    if work.shrink_to(remaining) {
        Ok(())
    } else {
        Err(ControlError::ReceivingCapacity)
    }
}
fn merge(receiving: &Shared<DataLease>, credit: &mut ByteLease) -> Result<(), ControlError> {
    receiving
        .merge(credit)
        .map_err(|_| ControlError::ReceivingCapacity)
}
fn bound_add(left: ValueBound, right: ValueBound) -> Result<ValueBound, ControlError> {
    Ok(ValueBound {
        retained: add(left.retained, right.retained)?,
        peak: add(left.peak, right.peak)?,
    })
}
fn map(entries: usize) -> Result<ValueBound, ControlError> {
    map_bound(entries).map_err(|_| ControlError::ReceivingCapacity)
}
fn keys<const N: usize>(names: [&str; N]) -> Result<ValueBound, ControlError> {
    let bytes = names
        .iter()
        .try_fold(0usize, |sum, name| add(sum, name.len()))?;
    bound_add(
        map(N)?,
        ValueBound {
            retained: bytes,
            peak: bytes,
        },
    )
}

/// Closed project diagnostics. Native SQLx backend-message allocations are not
/// certified by this bound and are passed through without formatting a copy.
fn diagnostic_peak() -> Result<usize, ControlError> {
    let static_errors = [
        "engineering device does not belong to the channel",
        "engineering route configuration exceeds control request budget",
        "engineering route disappeared during verification",
        "physical route has no registered driver artifact",
        "negative persisted control counter",
        "control JSON exceeds depth or node-work budget",
        COMPLETION,
    ]
    .into_iter()
    .map(str::len)
    .max()
    .ok_or(ControlError::ReceivingCapacity)?;
    let validation = [
        "checksum must be a lowercase SHA-256 digest",
        "driver type must be a canonical identifier",
        "version must be a nonempty bounded identifier",
        "boot contract, binary size and platform must be valid",
    ]
    .into_iter()
    .map(str::len)
    .max()
    .ok_or(ControlError::ReceivingCapacity)?;
    let validation = add("invalid driver artifact identity: ".len(), validation)?;
    // The original validate adapter has Display String and invalid(reason)'s
    // owned copy alive together; neither is formed before this reservation.
    let validation_peak = add(text_peak(validation, 8)?, validation)?;
    let enum_error = [
        "unexpected value for OsType enum: -32768",
        "unexpected value for OsArch enum: -32768",
    ]
    .into_iter()
    .map(str::len)
    .max()
    .ok_or(ControlError::ReceivingCapacity)?;
    let index = "\"channel_config\"".len();
    let null_error = add("A null value was encountered while decoding ".len(), index)?;
    let null_peak = add(text_peak(null_error, 8)?, text_peak(index, 8)?)?;
    let native_types = [
        type_name::<Option<String>>(),
        type_name::<Option<i32>>(),
        type_name::<Option<i64>>(),
    ];
    let rust_type = native_types
        .into_iter()
        .map(str::len)
        .max()
        .ok_or(ControlError::ReceivingCapacity)?;
    // SQLx's mismatch formatter has two SQLite type names; DATETIME is the
    // longest name in the pinned SqliteTypeInfo enum (not schema text).
    let mismatch = [
        "mismatched types; Rust type `".len(),
        rust_type,
        "` (as SQL type `".len(),
        "DATETIME".len(),
        "`) is not compatible with SQL type `".len(),
        "DATETIME".len(),
        "`".len(),
    ]
    .into_iter()
    .try_fold(0usize, add)?;
    let mut maximum = usize::MAX;
    let mut digits = 1usize;
    while maximum >= 10 {
        maximum /= 10;
        digits += 1;
    }
    let utf8 = add(
        add("invalid utf-8 sequence of  bytes from index ".len(), digits)?,
        digits,
    )?;
    let column_peak = add(text_peak(mismatch.max(utf8), 8)?, text_peak(index, 8)?)?;
    let encoded_io = "control encoded payload limit exceeded".len();
    let encoded_error = add("control encoded payload rejected: ".len(), encoded_io)?;
    let encoded_peak = add(encoded_io, text_peak(encoded_error, 8)?)?;
    Ok(static_errors
        .max(validation_peak)
        .max(text_peak(enum_error, 8)?)
        .max(null_peak)
        .max(column_peak)
        .max(encoded_peak))
}

/// Count existing Display output without making its later project String copy.
fn diagnostic_length(value: &impl Display) -> Result<usize, ControlError> {
    struct Count(usize);
    impl Write for Count {
        fn write_str(&mut self, value: &str) -> FmtResult {
            self.0 = self.0.checked_add(value.len()).ok_or(fmt::Error)?;
            Ok(())
        }
    }
    let mut count = Count(0);
    fmt::write(&mut count, format_args!("{value}")).map_err(|_| ControlError::ReceivingCapacity)?;
    Ok(count.0)
}

/// Keep only surviving project/closed-field text; native backend errors remain
/// outside this S lemma and Root admits any subsequent project formatting copy.
fn error_bytes(error: &ControlError) -> Result<usize, ControlError> {
    match error {
        ControlError::InvalidInput(text) | ControlError::Database(DbErr::Type(text)) => {
            Ok(text.capacity())
        }
        ControlError::Database(DbErr::Query(RuntimeErr::SqlxError(error))) => {
            if let SqlxError::ColumnDecode { index, source } = error.as_ref() {
                // Closed String/integer decoders use static UTF-8/range errors or
                // SQLx's fixed mismatch formatter; its live String capacity is
                // at most max(2*Display bytes,8), without claiming Box layout.
                return add(
                    index.capacity(),
                    product(diagnostic_length(source)?, 2)?.max(8),
                );
            }
            Ok(0)
        }
        // parse_value already transferred its independently admitted diagnostic.
        ControlError::Encoding(_) => Ok(0),
        _ => Ok(0),
    }
}

/// Native arguments own their original-domain receipt before the first bind.
async fn one(
    transaction: &DatabaseTransaction,
    sql: &'static str,
    values: &[i32],
    receiving: &Shared<DataLease>,
) -> Result<Option<QueryResult>, ControlError> {
    let original = receiving.budget();
    let owner = Shared::try_new(original, || {
        DataLease::from(ByteLease::new(original.clone()))
    })
    .map_err(|_| ControlError::ReceivingCapacity)?;
    let mut arguments = SqliteArguments::default();
    arguments
        .retain_data(&owner)
        .map_err(|_| ControlError::ReceivingCapacity)?;
    owner
        .grow(product(values.len(), size_of::<i32>())?)
        .map_err(|_| ControlError::ReceivingCapacity)?;
    arguments.reserve(values.len(), 0);
    for value in values {
        arguments
            .add(*value)
            .map_err(SqlxError::Encode)
            .map_err(database)?;
    }
    let (row, completions) = transaction
        .with_sqlite_connection(move |connection| {
            Box::pin(async move {
                let mut rows = connection.fetch_many(sqlx::query_with::<Sqlite, _>(sql, arguments));
                let mut selected = None;
                let mut first_error = None;
                let mut completions = 0usize;
                while let Some(result) = rows.next().await {
                    match result {
                        Ok(Either::Right(row)) if selected.is_none() && first_error.is_none() => {
                            selected = Some(QueryResult::from(row))
                        }
                        Ok(Either::Right(_)) => {}
                        Ok(Either::Left(_)) => completions = completions.saturating_add(1),
                        Err(error) if first_error.is_none() => first_error = Some(error),
                        Err(_) => {}
                    }
                }
                if let Some(error) = first_error {
                    return Err(database(error));
                }
                Ok((selected, completions))
            })
        })
        .await?;
    if completions != 1 {
        return Err(invalid(COMPLETION));
    }
    Ok(row)
}
fn database(error: SqlxError) -> DbErr {
    DbErr::Query(RuntimeErr::SqlxError(error.into()))
}
fn text_error(error: TextError) -> ControlError {
    match error {
        TextError::Database(error) => error.into(),
        // native_text::text only constructs DBError or the explicit capacity variant.
        TextError::Capacity => ControlError::ReceivingCapacity,
    }
}
fn required_text<'a>(row: &'a QueryResult, column: &str) -> Result<&'a str, ControlError> {
    native_text::text(row, column)
        .map_err(text_error)?
        .ok_or_else(|| DbErr::from(TryGetError::Null(format!("{column:?}"))).into())
}

/// Preserve original from_str<Value> grammar and first diagnostics. The existing
/// Value receiver's admitted 10*N+4096 working lemma covers measurement/parser
/// scratch and JSON diagnostics. A rejected measurement is never the verdict.
fn parse_value(
    text: &str,
    work: &mut ByteLease,
    receiving: &Shared<DataLease>,
) -> Result<Value, ControlError> {
    let bytes = text.as_bytes();
    let mut parser_credit = reserve(receiving.budget(), add(product(bytes.len(), 10)?, 4096)?)?;
    let bound = match value_bound_from_slice(bytes, 0) {
        Ok(bound) => bound,
        Err(error) => {
            drop(error);
            prefix_graph_bound(bytes).ok_or(ControlError::ReceivingCapacity)?
        }
    };
    grow(work, bound.peak)?;
    match serde_json::from_str(text) {
        Ok(value) => {
            release(work, bound.peak - bound.retained)?;
            Ok(value)
        }
        Err(error) => {
            // Native parser/partial Value have retired; its error remains live.
            // Keep the proved String growth bound, not an inaccessible private error capacity.
            let retained = text_peak(diagnostic_length(&error)?, 8)?;
            if !parser_credit.shrink_to(retained) {
                return Err(ControlError::ReceivingCapacity);
            }
            merge(receiving, &mut parser_credit)?;
            Err(error.into())
        }
    }
}

/// Measure clone/serialization graph backing without creating another Value.
/// Native Vec growth and map-node bounds are the same pinned existing lemmas.
fn cloned_graph(value: &Value) -> Result<ValueBound, ControlError> {
    match value {
        Value::String(text) => Ok(ValueBound {
            retained: text.len(),
            peak: text.len(),
        }),
        Value::Array(values) => {
            let capacity = if values.is_empty() {
                0
            } else {
                values
                    .len()
                    .max(4)
                    .checked_next_power_of_two()
                    .ok_or(ControlError::ReceivingCapacity)?
            };
            let bytes = Layout::array::<Value>(capacity)
                .map_err(|_| ControlError::ReceivingCapacity)?
                .size();
            let mut bound = ValueBound {
                retained: bytes,
                peak: product(bytes, 2)?,
            };
            for value in values {
                bound = bound_add(bound, cloned_graph(value)?)?;
            }
            Ok(bound)
        }
        Value::Object(values) => {
            let mut bound = map(values.len())?;
            for (key, value) in values {
                bound = bound_add(
                    bound,
                    ValueBound {
                        retained: key.len(),
                        peak: key.len(),
                    },
                )?;
                bound = bound_add(bound, cloned_graph(value)?)?;
            }
            Ok(bound)
        }
        _ => Ok(ValueBound::default()),
    }
}
/// Normalization retains its current key Vec while recursively processing children.
/// Summing all such Vec capacities conservatively covers every active stack path.
fn normalization_keys(value: &Value) -> Result<usize, ControlError> {
    match value {
        Value::Array(values) => values
            .iter()
            .try_fold(0, |sum, value| add(sum, normalization_keys(value)?)),
        Value::Object(values) => {
            let capacity = if values.is_empty() {
                0
            } else {
                values
                    .len()
                    .max(4)
                    .checked_next_power_of_two()
                    .ok_or(ControlError::ReceivingCapacity)?
            };
            let bytes = Layout::array::<&String>(capacity)
                .map_err(|_| ControlError::ReceivingCapacity)?
                .size();
            values
                .values()
                .try_fold(bytes, |sum, value| add(sum, normalization_keys(value)?))
        }
        _ => Ok(0),
    }
}
/// Count only backing, without applying canonical depth/node/byte policies early.
fn serialization_length(value: &Value) -> Result<usize, ControlError> {
    struct Count(usize);
    impl IoWrite for Count {
        fn write(&mut self, value: &[u8]) -> StdResult<usize> {
            self.0 = self
                .0
                .checked_add(value.len())
                .ok_or(StdErrorKind::OutOfMemory)?;
            Ok(value.len())
        }
        fn flush(&mut self) -> StdResult<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    serde_json::to_writer(&mut count, value).map_err(|_| ControlError::ReceivingCapacity)?;
    Ok(count.0)
}

/// Read and hash exactly one original transaction snapshot under its receiving domain.
/// The fixed digest stays inline. Only SQLite materializes its canonical hex form.
pub(super) async fn configuration_fingerprint(
    transaction: &DatabaseTransaction,
    channel_id: ChannelId,
    device_id: DeviceId,
    limits: &JsonLimits,
    receiving: &Shared<DataLease>,
) -> Result<RouteConfigurationFingerprint, ControlError> {
    let original = receiving.budget();
    let mut diagnostics = reserve(original, diagnostic_peak()?)?;
    // This owner is declared before the async inner scope: every temporary Value,
    // identity String, canonical clone, and serialized String dies before it.
    let mut work = ByteLease::new(original.clone());
    let result = async {
        let size = one(
            transaction,
            SIZE_SQL,
            &[device_id.into(), channel_id.into()],
            receiving,
        )
        .await?
        .ok_or_else(|| invalid("engineering device does not belong to the channel"))?;
        let size = nonnegative(size.try_get("", "config_bytes")?)?;
        if size > limits.max_bytes {
            return Err(invalid(
                "engineering route configuration exceeds control request budget",
            ));
        }
        let size = usize::try_from(size).map_err(|_| ControlError::ReceivingCapacity)?;
        let row = one(
            transaction,
            CONFIG_SQL,
            &[device_id.into(), channel_id.into()],
            receiving,
        )
        .await?
        .ok_or_else(|| invalid("engineering route disappeared during verification"))?;
        let channel = parse_value(required_text(&row, "channel_config")?, &mut work, receiving)?;
        let device = match native_text::text(&row, "device_config").map_err(text_error)? {
            Some(text) => parse_value(text, &mut work, receiving)?,
            None => Value::Null,
        };
        let driver_id = row.try_get::<i32>("", "driver_id")?;
        let registered = one(transaction, ARTIFACT_SQL, &[driver_id], receiving)
            .await?
            .ok_or_else(|| invalid("physical route has no registered driver artifact"))?;
        // The unchanged same-transaction size query includes all five identity
        // Strings. Native String decoding copies their exact UTF-8 byte length.
        grow(&mut work, size)?;
        let artifact =
            DriverArtifactIdentity::from(DriverArtifactRow::from_query_result(&registered, "")?);
        artifact
            .validate()
            .map_err(|error| invalid(&error.to_string()))?;
        let text_bytes = [
            &artifact.checksum,
            &artifact.driver_type,
            &artifact.version,
            &artifact.boot_contract,
            &artifact.sdk_version,
        ]
        .iter()
        .try_fold(0usize, |sum, text| add(sum, text.len()))?;
        let artifact_graph = bound_add(
            keys(ARTIFACT_KEYS)?,
            ValueBound {
                retained: text_bytes,
                peak: text_bytes,
            },
        )?;
        let aggregate = bound_add(
            bound_add(
                bound_add(keys(ENVELOPE_KEYS)?, artifact_graph)?,
                cloned_graph(&channel)?,
            )?,
            cloned_graph(&device)?,
        )?;
        grow(&mut work, aggregate.peak)?;
        // Keep the original json! serialization/cloning behavior and its field set.
        let value =
            json!({"driverId":driver_id,"artifact":artifact,"channel":channel,"device":device});
        release(&mut work, aggregate.peak - aggregate.retained)?;
        let normalized = cloned_graph(&value)?;
        let key_bytes = normalization_keys(&value)?;
        let length = serialization_length(&value)?;
        // serde_json::to_string starts its Vec at 128 bytes; old/replacement
        // growth is counted while both the original and normalized DOM stay live.
        grow(
            &mut work,
            add(add(normalized.peak, key_bytes)?, text_peak(length, 128)?)?,
        )?;
        // All original semantic checks remain inside this unchanged function:
        // validate_work -> encoded_size -> normalize -> to_string.
        let canonical =
            canonical_json(&value, limits.max_bytes, limits.max_depth, limits.max_nodes)?;
        Ok(RouteConfigurationFingerprint::from(<[u8; 32]>::from(
            Sha256::digest(canonical.as_bytes()),
        )))
    }
    .await;
    match result {
        Ok(value) => Ok(value),
        Err(error) => {
            // The inner temporary values have retired before their work lease.
            // JSON-native errors also retained their parser work in parse_value.
            let retained = error_bytes(&error)?;
            if !diagnostics.shrink_to(retained) {
                return Err(ControlError::ReceivingCapacity);
            }
            merge(receiving, &mut diagnostics)?;
            Err(error)
        }
    }
}
