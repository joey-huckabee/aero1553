use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

use super::{
    BUILTIN_MAX_IDENTIFIER, Cow, DataType, IMPALA, INT, IdentifierRules, Profile, ProfileError,
    SMALLINT, SqlDialect, TargetProfile, TypeMapping, type_key, unknown_type,
};

#[derive(Deserialize)]
struct Version {
    schema_version: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProfile {
    id: String,
    dialect: String,
    max_identifier_bytes: Option<usize>,
    mappings: BTreeMap<String, TypeMapping>,
    // The version is checked separately so obsolete profiles get a migration diagnostic.
    #[serde(rename = "schema_version")]
    _schema_version: u32,
}

impl TargetProfile {
    /// Parses a generic v2 Impala-compatible TOML profile.
    ///
    /// Available with the non-default `custom-profile` feature.
    ///
    /// # Errors
    /// The input is malformed, uses an old schema, or selects an unsupported mapping.
    pub fn parse(text: &str) -> Result<Self, ProfileError> {
        let version: Version = toml::from_str(text).map_err(|error| toml_error(&error))?;
        if version.schema_version != 2 {
            return Err(ProfileError(
                "expected profile schema_version = 2; move application SQL settings to the caller and use the bundled v2 example".into()
            ));
        }
        let raw: RawProfile = toml::from_str(text).map_err(|error| toml_error(&error))?;
        if raw.id.trim().is_empty() || raw.dialect != SqlDialect::ImpalaHive.id() {
            return Err(ProfileError(
                "expected a nonempty id and dialect impala-hive".into(),
            ));
        }
        if raw
            .max_identifier_bytes
            .is_some_and(|n| !(1..=BUILTIN_MAX_IDENTIFIER).contains(&n))
        {
            return Err(ProfileError(
                "Impala max_identifier_bytes must be in 1..=128".into(),
            ));
        }

        let mut mappings = Vec::with_capacity(raw.mappings.len());
        for &(source, default) in IMPALA.mappings.iter() {
            let key = type_key(source);
            let value = match raw.mappings.get(key) {
                Some(value) => value,
                None if source == DataType::TimestampMicrosUtc => continue,
                None => return Err(unknown_type(key)),
            };
            let expected = match (source, value.sql.as_str()) {
                (DataType::I8, "SMALLINT") => SMALLINT,
                (DataType::I8 | DataType::I16 | DataType::U8, "INT") => INT,
                _ => default,
            };
            if *value != TypeMapping::from(expected) {
                return Err(ProfileError(format!(
                    "mappings.{key}: unsupported SQL or Parquet type, annotation or parameters"
                )));
            }
            mappings.push((source, expected));
        }
        if raw.mappings.len() != mappings.len() {
            return Err(ProfileError("unknown source type in mappings".into()));
        }
        Ok(Self {
            profile: Profile {
                id: Cow::Owned(raw.id),
                identifiers: IdentifierRules {
                    profile_limit: raw
                        .max_identifier_bytes
                        .or(IMPALA.identifiers.profile_limit),
                    ..IMPALA.identifiers
                },
                mappings: Cow::Owned(mappings),
                ..IMPALA.clone()
            },
            mappings: raw.mappings,
        })
    }

    /// Reads and parses a generic v2 Impala-compatible TOML profile.
    ///
    /// Available with the non-default `custom-profile` feature.
    ///
    /// # Errors
    /// The file cannot be read or its contents fail validation.
    pub fn load(path: &Path) -> Result<Self, ProfileError> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| ProfileError(format!("{}: {e}", path.display())))?;
        Self::parse(&text).map_err(|e| ProfileError(format!("{}: {e}", path.display())))
    }
}

#[cold]
fn toml_error(error: &toml::de::Error) -> ProfileError {
    ProfileError(error.to_string())
}
