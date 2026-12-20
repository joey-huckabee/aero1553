//! Shared SQL type names and Parquet schema mappings.
//!
//! Built-ins are Rust data. Enable the non-default `custom-profile` feature to
//! load validated custom TOML. Applications own naming and SQL generation.
//!
//! ```
//! use tablekit::DataType;
//! use tablekit_profile::Profile;
//!
//! let profile = Profile::lookup("cloudera-impala-hive-v1").ok_or("unknown profile")?;
//! assert_eq!(profile.mapping(DataType::U64)?.sql_type(), "DECIMAL(20,0)");
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

//! Both built-ins are available with default features.
//!
//! ```
//! use tablekit::DataType;
//! use tablekit_profile::Profile;
//! for (id, reading_type) in [
//!     ("cloudera-impala-hive-v1", "SMALLINT"),
//!     ("iceberg-lakehouse-v1", "INTEGER"),
//! ] {
//!     let profile = Profile::lookup(id).ok_or("unknown target profile")?;
//!     let reading = profile.mapping(DataType::U8)?;
//!     let equipment = profile.mapping(DataType::Text)?;
//!     assert_eq!(reading.sql_type(), reading_type);
//!     let _schema = [("reading", reading.parquet()), ("equipment", equipment.parquet())];
//!     let _rules = profile.identifier_rules();
//!     let _dialect = profile.dialect().id();
//!     let _ids = profile.field_id_policy();
//! }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

#![forbid(unsafe_code)]

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::num::NonZeroUsize;
use std::sync::OnceLock;

use tablekit::DataType;

#[cfg(feature = "custom-profile")]
mod custom;

/// Application-neutral TOML example for the default profile.
pub const BUILTIN_TOML: &str = include_str!("../profiles/cloudera-impala-hive-v1.toml");
/// Bundled unsigned 64-bit SQL type.
pub const BUILTIN_UINT64_TYPE: &str = DECIMAL.sql;
/// Bundled identifier limit in UTF-8 bytes.
pub const BUILTIN_MAX_IDENTIFIER: usize = 128;
/// Largest field ID available to an Iceberg data column.
pub const ICEBERG_MAX_FIELD_ID: i32 = 2_147_483_447;

/// A profile, mapping or identifier error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileError(pub String);

impl fmt::Display for ProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for ProfileError {}

/// SQL dialect targeted by a profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SqlDialect {
    /// Impala and Hive compatibility settings.
    ImpalaHive,
    /// Trino SQL over Iceberg.
    TrinoIceberg,
}

impl SqlDialect {
    /// Stable dialect identifier.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::ImpalaHive => "impala-hive",
            Self::TrinoIceberg => "trino-iceberg",
        }
    }
}

/// Rules for application-generated ASCII identifiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdentifierRules {
    dialect: SqlDialect,
    profile_limit: Option<usize>,
}

impl IdentifierRules {
    /// Effective limit on the unquoted identifier's UTF-8 byte length.
    #[must_use]
    pub fn max_bytes(self, deployment_limit: Option<NonZeroUsize>) -> Option<usize> {
        match (self.profile_limit, deployment_limit.map(NonZeroUsize::get)) {
            (Some(profile), Some(deployment)) => Some(profile.min(deployment)),
            (limit, None) | (None, limit) => limit,
        }
    }

    /// Case-insensitive comparison key for generated identifiers.
    #[must_use]
    pub fn collision_key(self, name: &str) -> String {
        name.to_ascii_lowercase()
    }

    /// Validates a generated identifier and returns its canonical spelling.
    ///
    /// The caller handles SQL keywords and quoting.
    ///
    /// # Errors
    /// The name is outside the generated ASCII subset or exceeds the effective limit.
    pub fn normalize_generated(
        self,
        name: &str,
        deployment_limit: Option<NonZeroUsize>,
    ) -> Result<String, ProfileError> {
        let mut bytes = name.bytes();
        let valid_start = bytes.next().is_some_and(|c| match self.dialect {
            SqlDialect::ImpalaHive => c.is_ascii_alphabetic() || c == b'_',
            SqlDialect::TrinoIceberg => c.is_ascii_alphabetic(),
        });
        if !valid_start
            || !bytes.all(|c| c.is_ascii_alphanumeric() || c == b'_')
            || self
                .max_bytes(deployment_limit)
                .is_some_and(|n| name.len() > n)
        {
            return Err(ProfileError(format!(
                "invalid generated identifier {name:?}"
            )));
        }
        Ok(match self.dialect {
            SqlDialect::ImpalaHive => name.into(),
            SqlDialect::TrinoIceberg => self.collision_key(name),
        })
    }
}

/// Parquet field ID policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FieldIdPolicy {
    /// Omit IDs.
    Omit,
    /// Default to sequential IDs starting at one, or accept a complete override.
    Sequential {
        /// Largest allowed ID.
        max: i32,
    },
}

/// Parquet physical representation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ParquetPhysicalType {
    /// BOOLEAN.
    Boolean,
    /// INT32.
    Int32,
    /// INT64.
    Int64,
    /// FLOAT.
    Float,
    /// DOUBLE.
    Double,
    /// `BYTE_ARRAY`.
    ByteArray,
    /// `FIXED_LEN_BYTE_ARRAY`.
    FixedLenByteArray,
}

impl ParquetPhysicalType {
    const fn label(self) -> &'static str {
        match self {
            Self::Boolean => "BOOLEAN",
            Self::Int32 => "INT32",
            Self::Int64 => "INT64",
            Self::Float => "FLOAT",
            Self::Double => "DOUBLE",
            Self::ByteArray => "BYTE_ARRAY",
            Self::FixedLenByteArray => "FIXED_LEN_BYTE_ARRAY",
        }
    }
}

/// Logical annotation for the physical Parquet type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ParquetLogicalType {
    /// No annotation.
    None,
    /// Signed integer with a logical width in bits.
    SignedInteger(i8),
    /// Decimal annotation.
    Decimal,
    /// UTF-8 string.
    String,
    /// UTC microsecond timestamp.
    TimestampMicrosUtc,
}

impl ParquetLogicalType {
    fn label(self) -> String {
        match self {
            Self::None => "NONE".into(),
            Self::SignedInteger(bits) => format!("INTEGER({bits},signed)"),
            Self::Decimal => "DECIMAL".into(),
            Self::String => "STRING".into(),
            Self::TimestampMicrosUtc => "TIMESTAMP(MICROS,true)".into(),
        }
    }
}

/// Validated Parquet storage and annotation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParquetType {
    physical: ParquetPhysicalType,
    logical: ParquetLogicalType,
    length: Option<i32>,
    precision: Option<i32>,
    scale: Option<i32>,
}

impl ParquetType {
    /// Physical representation.
    #[must_use]
    pub const fn physical(self) -> ParquetPhysicalType {
        self.physical
    }
    /// Logical annotation.
    #[must_use]
    pub const fn logical(self) -> ParquetLogicalType {
        self.logical
    }
    /// Fixed-length binary width, in bytes.
    #[must_use]
    pub const fn fixed_length(self) -> Option<i32> {
        self.length
    }
    /// Decimal precision.
    #[must_use]
    pub const fn precision(self) -> Option<i32> {
        self.precision
    }
    /// Decimal scale.
    #[must_use]
    pub const fn scale(self) -> Option<i32> {
        self.scale
    }
}

/// The SQL type and Parquet representation for one tablekit type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProfileMapping {
    sql: &'static str,
    parquet: ParquetType,
}

impl ProfileMapping {
    /// SQL type name in the profile dialect.
    #[must_use]
    pub const fn sql_type(self) -> &'static str {
        self.sql
    }
    /// Parquet representation.
    #[must_use]
    pub const fn parquet(self) -> ParquetType {
        self.parquet
    }
}

use ParquetLogicalType as L;
use ParquetPhysicalType as P;

const fn mapping(sql: &'static str, physical: P, logical: L) -> ProfileMapping {
    ProfileMapping {
        sql,
        parquet: ParquetType {
            physical,
            logical,
            length: None,
            precision: None,
            scale: None,
        },
    }
}

const BOOLEAN: ProfileMapping = mapping("BOOLEAN", P::Boolean, L::None);
const TINYINT: ProfileMapping = mapping("TINYINT", P::Int32, L::SignedInteger(8));
const SMALLINT: ProfileMapping = mapping("SMALLINT", P::Int32, L::SignedInteger(16));
const INT: ProfileMapping = mapping("INT", P::Int32, L::SignedInteger(32));
const BIGINT: ProfileMapping = mapping("BIGINT", P::Int64, L::SignedInteger(64));
const FLOAT: ProfileMapping = mapping("FLOAT", P::Float, L::None);
const DOUBLE: ProfileMapping = mapping("DOUBLE", P::Double, L::None);
const STRING: ProfileMapping = mapping("STRING", P::ByteArray, L::String);
const TIMESTAMP: ProfileMapping = mapping("TIMESTAMP", P::Int64, L::TimestampMicrosUtc);
const DECIMAL: ProfileMapping = ProfileMapping {
    sql: "DECIMAL(20,0)",
    parquet: ParquetType {
        physical: P::FixedLenByteArray,
        logical: L::Decimal,
        length: Some(9),
        precision: Some(20),
        scale: Some(0),
    },
};

static IMPALA: Profile = Profile {
    id: Cow::Borrowed("cloudera-impala-hive-v1"),
    dialect: SqlDialect::ImpalaHive,
    identifiers: IdentifierRules {
        dialect: SqlDialect::ImpalaHive,
        profile_limit: Some(BUILTIN_MAX_IDENTIFIER),
    },
    field_ids: FieldIdPolicy::Omit,
    mappings: Cow::Borrowed(&[
        (DataType::Bool, BOOLEAN),
        (DataType::I8, TINYINT),
        (DataType::I16, SMALLINT),
        (DataType::I32, INT),
        (DataType::I64, BIGINT),
        (DataType::U8, SMALLINT),
        (DataType::U16, INT),
        (DataType::U32, BIGINT),
        (DataType::U64, DECIMAL),
        (DataType::F32, FLOAT),
        (DataType::F64, DOUBLE),
        (DataType::Text, STRING),
        (DataType::TimestampMicrosUtc, TIMESTAMP),
    ]),
};

const ICEBERG_INT: ProfileMapping = mapping("INTEGER", P::Int32, L::None);
const ICEBERG_LONG: ProfileMapping = mapping("BIGINT", P::Int64, L::None);

static ICEBERG: Profile = Profile {
    id: Cow::Borrowed("iceberg-lakehouse-v1"),
    dialect: SqlDialect::TrinoIceberg,
    identifiers: IdentifierRules {
        dialect: SqlDialect::TrinoIceberg,
        profile_limit: None,
    },
    field_ids: FieldIdPolicy::Sequential {
        max: ICEBERG_MAX_FIELD_ID,
    },
    mappings: Cow::Borrowed(&[
        (DataType::Bool, BOOLEAN),
        (DataType::I8, ICEBERG_INT),
        (DataType::I16, ICEBERG_INT),
        (DataType::U8, ICEBERG_INT),
        (DataType::U16, ICEBERG_INT),
        (DataType::I32, ICEBERG_INT),
        (DataType::I64, ICEBERG_LONG),
        (DataType::U32, ICEBERG_LONG),
        (DataType::U64, DECIMAL),
        (DataType::F32, mapping("REAL", P::Float, L::None)),
        (DataType::F64, DOUBLE),
        (DataType::Text, mapping("VARCHAR", P::ByteArray, L::String)),
        (
            DataType::TimestampMicrosUtc,
            mapping(
                "TIMESTAMP(6) WITH TIME ZONE",
                P::Int64,
                L::TimestampMicrosUtc,
            ),
        ),
    ]),
};

/// Application-independent storage and SQL dialect policy.
#[derive(Clone, Debug)]
pub struct Profile {
    id: Cow<'static, str>,
    dialect: SqlDialect,
    identifiers: IdentifierRules,
    field_ids: FieldIdPolicy,
    mappings: Cow<'static, [(DataType, ProfileMapping)]>,
}

impl Profile {
    /// The default Impala profile.
    #[must_use]
    pub const fn builtin() -> &'static Self {
        &IMPALA
    }

    /// Finds a built-in by its exact, case-sensitive profile ID.
    #[must_use]
    pub fn lookup(id: &str) -> Option<&'static Self> {
        [&IMPALA, &ICEBERG]
            .into_iter()
            .find(|profile| profile.id() == id)
    }

    /// Profile identity.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }
    /// Dialect selected by this profile.
    #[must_use]
    pub const fn dialect(&self) -> SqlDialect {
        self.dialect
    }
    /// Identifier rules for this profile.
    #[must_use]
    pub const fn identifier_rules(&self) -> IdentifierRules {
        self.identifiers
    }
    /// Parquet field ID policy.
    #[must_use]
    pub const fn field_id_policy(&self) -> FieldIdPolicy {
        self.field_ids
    }

    /// Resolves a lossless mapping by source type.
    ///
    /// # Errors
    /// The type is absent from a custom profile.
    pub fn mapping(&self, source: DataType) -> Result<&ProfileMapping, ProfileError> {
        self.mappings
            .iter()
            .find_map(|(ty, mapping)| (*ty == source).then_some(mapping))
            .ok_or_else(|| unknown_type(type_key(source)))
    }
}

#[cold]
fn unknown_type(key: &str) -> ProfileError {
    ProfileError(format!("unknown source type {key:?}"))
}

/// Compatibility view of one source type's mapping.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "custom-profile",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct TypeMapping {
    /// SQL type spelling.
    pub sql: String,
    /// Parquet primitive type spelling.
    pub physical: String,
    /// Parquet logical annotation.
    pub logical: String,
    /// Fixed binary width.
    pub length: Option<i32>,
    /// Decimal precision.
    pub precision: Option<i32>,
    /// Decimal scale.
    pub scale: Option<i32>,
}

impl From<ProfileMapping> for TypeMapping {
    fn from(value: ProfileMapping) -> Self {
        let p = value.parquet();
        Self {
            sql: value.sql.into(),
            physical: p.physical.label().into(),
            logical: p.logical.label(),
            length: p.length,
            precision: p.precision,
            scale: p.scale,
        }
    }
}

/// Compatibility wrapper for the default profile and validated custom profiles.
#[derive(Clone, Debug)]
pub struct TargetProfile {
    profile: Profile,
    mappings: BTreeMap<String, TypeMapping>,
}

impl TargetProfile {
    /// Compatibility accessor for the bundled Impala profile.
    ///
    /// # Errors
    /// The return type retains the previous fallible signature. The built-in is Rust data.
    pub fn builtin() -> Result<&'static Self, ProfileError> {
        static DEFAULT: OnceLock<TargetProfile> = OnceLock::new();
        Ok(DEFAULT.get_or_init(|| Self {
            profile: Profile::builtin().clone(),
            mappings: IMPALA
                .mappings
                .iter()
                .map(|&(ty, m)| (type_key(ty).into(), m.into()))
                .collect(),
        }))
    }

    /// Borrows the generic profile used for writes and SQL type lookup.
    #[must_use]
    pub const fn profile(&self) -> &Profile {
        &self.profile
    }

    /// Profile identity.
    #[must_use]
    pub fn id(&self) -> &str {
        self.profile.id()
    }

    /// Resolves a compatibility mapping.
    ///
    /// # Errors
    /// The requested mapping is absent.
    pub fn mapping(&self, source: DataType) -> Result<&TypeMapping, ProfileError> {
        self.named_mapping(type_key(source))
    }

    /// Resolves a mapping by its canonical source key.
    ///
    /// # Errors
    /// The key is unknown.
    pub fn named_mapping(&self, key: &str) -> Result<&TypeMapping, ProfileError> {
        self.mappings.get(key).ok_or_else(|| unknown_type(key))
    }
}

/// Canonical profile key for a tablekit source type.
#[must_use]
pub const fn type_key(data_type: DataType) -> &'static str {
    match data_type {
        DataType::Bool => "bool",
        DataType::I8 => "int8",
        DataType::I16 => "int16",
        DataType::I32 => "int32",
        DataType::I64 => "int64",
        DataType::U8 => "uint8",
        DataType::U16 => "uint16",
        DataType::U32 => "uint32",
        DataType::U64 => "uint64",
        DataType::F32 => "float32",
        DataType::F64 => "float64",
        DataType::Text => "text",
        DataType::TimestampMicrosUtc => "timestamp_micros_utc",
    }
}

/// Substitutes named placeholders once. Inserted text is never interpreted as a template.
///
/// # Errors
/// A brace is unmatched or a placeholder has no supplied value.
pub fn render(template: &str, values: &[(&str, &str)]) -> Result<String, ProfileError> {
    let mut out = String::with_capacity(template.len());
    render_into(template, values, &mut out)?;
    Ok(out)
}

/// Appends substitutions to a reusable string. Inserted values are never reparsed.
///
/// ```
/// let mut out = String::from("prefix: ");
/// tablekit_profile::render_into("{name}", &[("name", "value")], &mut out)?;
/// assert_eq!(out, "prefix: value");
/// # Ok::<(), tablekit_profile::ProfileError>(())
/// ```
///
/// # Errors
/// Same template errors as [`render`]. On error an appended prefix may remain in `out`;
/// discard failed output or clear a scratch buffer before reusing it.
pub fn render_into(
    template: &str,
    values: &[(&str, &str)],
    out: &mut String,
) -> Result<(), ProfileError> {
    // HOT PATH: append to caller-owned capacity rather than allocate per value/comment.
    let mut rest = template;
    while let Some(start) = rest.find(['{', '}']) {
        out.push_str(&rest[..start]);
        if rest.as_bytes()[start] == b'}' {
            return Err(ProfileError("unmatched closing brace in template".into()));
        }
        let after = &rest[start + 1..];
        let end = after
            .find('}')
            .ok_or_else(|| ProfileError("unclosed template placeholder".into()))?;
        let key = &after[..end];
        let value = values
            .iter()
            .find(|(name, _)| *name == key)
            .ok_or_else(|| ProfileError(format!("unknown template placeholder {{{key}}}")))?;
        out.push_str(value.1);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(())
}

#[cfg(test)]
mod reusable_render_tests {
    use super::*;
    fn legacy_render(template: &str, values: &[(&str, &str)]) -> Result<String, ProfileError> {
        let mut out = String::with_capacity(template.len());
        let mut rest = template;
        while let Some(start) = rest.find(['{', '}']) {
            out.push_str(&rest[..start]);
            if rest.as_bytes()[start] == b'}' {
                return Err(ProfileError("unmatched closing brace in template".into()));
            }
            let after = &rest[start + 1..];
            let end = after
                .find('}')
                .ok_or_else(|| ProfileError("unclosed template placeholder".into()))?;
            let key = &after[..end];
            let value = values
                .iter()
                .find(|(name, _)| *name == key)
                .ok_or_else(|| ProfileError(format!("unknown template placeholder {{{key}}}")))?;
            out.push_str(value.1);
            rest = &after[end + 1..];
        }
        out.push_str(rest);
        Ok(out)
    }
    // Frozen 0.6.0 parser above is independent of render_into.
    #[test]
    fn reusable_renderer_matches_frozen_values_errors_and_reuse() {
        let cases = [
            "",
            "plain é😀",
            "{x}",
            "{x}{x}",
            "{}",
            "{é}",
            "{x{y}",
            "{bad}{x}",
            "pre{x}{bad}",
            "}",
            "{",
            "{x",
            "{x}}",
            "{{x}",
            "\r\n'{x}\\{y}",
        ];
        let values = [
            ("x", "é'\\\r\n{not_reparsed}"),
            ("x", "ignored duplicate"),
            ("y", ""),
            ("", "empty key"),
            ("é", "Unicode key"),
            ("x{y", "brace in key"),
        ];
        let mut scratch = String::new();
        for template in cases {
            let expected = legacy_render(template, &values);
            let actual = render(template, &values);
            assert_eq!(
                actual.as_ref().map_err(ToString::to_string),
                expected.as_ref().map_err(ToString::to_string)
            );
            scratch.clear();
            let result = render_into(template, &values, &mut scratch);
            match expected {
                Ok(text) => {
                    assert!(result.is_ok());
                    assert_eq!(scratch, text);
                }
                Err(error) => assert_eq!(result.unwrap_err().to_string(), error.to_string()),
            }
        }
        scratch.clear();
        scratch.push_str("existing:");
        render_into("{x}", &values, &mut scratch).unwrap();
        assert_eq!(scratch, format!("existing:{}", values[0].1));
        scratch.clear();
        scratch.push_str("existing:");
        assert!(render_into("pre{x}{bad}", &values, &mut scratch).is_err());
        assert_eq!(scratch, format!("existing:pre{}", values[0].1));
    }
    #[test]
    fn large_then_short_and_empty_values_do_not_leave_stale_text() {
        let mut out = String::new();
        for value in ["é😀'\\\r\n{x}".repeat(8192), "tiny".into(), String::new()] {
            for template in ["{x}", "literal", "{x}{x}", ""] {
                out.clear();
                render_into(template, &[("x", &value)], &mut out).unwrap();
                assert_eq!(out, legacy_render(template, &[("x", &value)]).unwrap());
            }
        }
    }
}
