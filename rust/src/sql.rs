//! The `sql` subcommand (L2-CLI-026): the `CREATE TABLE` statement for the Parquet files
//! `decode --format parquet` writes, in the dialect of the profile they were written for.
//!
//! The column types come from the tablekit profile, looked up for the same fields the Parquet
//! writer types ([`crate::writer::parquet_fields`]), so the table cannot drift from the files
//! (L3-RS-023): aero1553 keeps no type table of its own. What aero1553 adds is the statement
//! around the types -- names, quoting, comments, storage clause -- and that is all it adds.

use std::fmt::Write as _;

use crate::timebase::TimeStampKind;
use crate::writer::{ParquetProfile, parquet_fields, table_profile};

/// Which `TIME_STAMP` the table holds (`sql --time-stamp`). One table cannot hold both: a
/// timestamp file's column is a timestamp, a count file's a 64-bit integer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TimeStampColumn {
    /// `timestamp`: files of kind `timestamp-utc` or `timestamp-anchored`.
    Timestamp,
    /// `count`: files of kind `irig-us-of-year`, `freerun-us` or `standard-ticks`.
    Count,
}

impl TimeStampColumn {
    /// Every choice, in the order the diagnostics list them.
    pub(crate) const ALL: [Self; 2] = [Self::Timestamp, Self::Count];

    /// The name `--time-stamp` takes.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Timestamp => "timestamp",
            Self::Count => "count",
        }
    }

    /// The choice named `name`, exactly as [`Self::as_str`] spells it.
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.as_str() == name)
    }

    /// The file kinds (`aero1553.time_stamp`) a table of this choice holds.
    fn kinds(self) -> &'static [TimeStampKind] {
        match self {
            Self::Timestamp => &[
                TimeStampKind::TimestampUtc,
                TimeStampKind::TimestampAnchored,
            ],
            Self::Count => &[
                TimeStampKind::IrigUsOfYear,
                TimeStampKind::FreerunUs,
                TimeStampKind::StandardTicks,
            ],
        }
    }
}

/// What `sql` was asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SqlRequest {
    pub(crate) profile: ParquetProfile,
    pub(crate) time_stamp: TimeStampColumn,
    pub(crate) table: String,
    pub(crate) schema: String,
    /// Iceberg only: the Trino catalog.
    pub(crate) catalog: String,
    /// The table's storage location, verbatim; none leaves it to the engine.
    pub(crate) location: Option<String>,
}

/// `--table`'s default.
pub(crate) const DEFAULT_TABLE: &str = "records";
/// `--schema`'s default.
pub(crate) const DEFAULT_SCHEMA: &str = "mil1553";
/// `--catalog`'s default (Iceberg only).
pub(crate) const DEFAULT_CATALOG: &str = "iceberg";

/// The comment on each of the 46 columns, in [`parquet_fields`]' order; the data words'
/// are generated. ASCII, with no quote character, so they need no escaping in any dialect.
fn column_comment(name: &str, time_stamp: TimeStampColumn) -> String {
    if let Some(n) = name.strip_prefix("WD") {
        let n = n.trim_start_matches('0');
        return format!("data word {n}; null past the word count of the message");
    }
    match name {
        "TIME_STAMP" => match time_stamp {
            TimeStampColumn::Timestamp => "record time, UTC".into(),
            TimeStampColumn::Count => {
                "record time as the count of the recording clock; its unit is named by the \
                 aero1553.time_stamp footer key of the file"
                    .into()
            }
        },
        "RT" => "remote terminal address, 0-31; null for a spurious record".into(),
        "MSG" => "subaddress and direction, e.g. 11R; null for a spurious record".into(),
        "STAT" => "status word; null when the message has none".into(),
        "CMD" => "command word; null for a spurious record".into(),
        "MUX" => "recorder label, from the input file name or --mux-value".into(),
        "BUS" => "bus, A or B".into(),
        "DELTA" => "seconds since the previous message with the same RT and MSG".into(),
        "ERROR" => "ERROR or SPURIOUS; null for a clean record".into(),
        "ERROR_CODE" => "DDC or decoder-assigned error code; null for a clean record".into(),
        // TERM_NAME, IM_GAP, RCV_GAP, XMT_GAP.
        _ => "vendor column, always null".into(),
    }
}

/// Whether `s` can sit inside a quoted SQL literal of either dialect without escaping:
/// printable ASCII with no quote or backslash.
fn plain_literal(s: &str) -> bool {
    s.bytes()
        .all(|b| (0x20..0x7F).contains(&b) && b != b'\'' && b != b'\\')
}

/// The `CREATE TABLE` statement for `req`, ending in a newline.
///
/// # Errors
///
/// A usage message when a name is not an identifier the dialect accepts unquoted (letters,
/// digits and `_`, starting with a letter -- or `_` for Impala), or the location holds a
/// character other than printable ASCII, a quote or a backslash.
pub(crate) fn create_table(req: &SqlRequest) -> Result<String, String> {
    let profile = table_profile(req.profile);
    let rules = profile.identifier_rules();
    let ident = |flag: &str, name: &str| {
        rules.normalize_generated(name, None).map_err(|_| {
            format!(
                "invalid {flag}: {}; a name is letters, digits and _, starting with a letter",
                crate::text::quote(name)
            )
        })
    };
    let table = ident("--table", &req.table)?;
    let schema = ident("--schema", &req.schema)?;
    if let Some(location) = &req.location
        && !plain_literal(location)
    {
        return Err(format!(
            "invalid --location: {}; it must be printable ASCII without ' or \\",
            crate::text::quote(location)
        ));
    }
    let timestamp = req.time_stamp == TimeStampColumn::Timestamp;
    let kinds = req
        .time_stamp
        .kinds()
        .iter()
        .map(|k| k.as_str())
        .collect::<Vec<_>>()
        .join(", ");

    let mut out = String::new();
    let flag = req.profile.as_str();
    let _ = writeln!(
        out,
        "-- The table for Parquet files written by aero1553 decode --format parquet\n\
         -- --parquet-profile {flag} (tablekit profile {id}) whose TIME_STAMP is {what}:\n\
         -- the files whose aero1553.time_stamp footer key is one of {kinds}.",
        id = profile.id(),
        what = if timestamp { "a timestamp" } else { "a count" },
    );

    let iceberg = req.profile == ParquetProfile::Iceberg;
    let quote = |name: &str| {
        if iceberg {
            format!("\"{name}\"")
        } else {
            format!("`{name}`")
        }
    };
    let qualified = if iceberg {
        let catalog = ident("--catalog", &req.catalog)?;
        format!("{}.{}.{}", quote(&catalog), quote(&schema), quote(&table))
    } else {
        format!("{}.{}", quote(&schema), quote(&table))
    };
    let _ = writeln!(
        out,
        "CREATE {}TABLE IF NOT EXISTS {qualified} (",
        if iceberg { "" } else { "EXTERNAL " }
    );
    let fields = parquet_fields(timestamp);
    let last = fields.len() - 1;
    for (i, field) in fields.iter().enumerate() {
        let sql_type = profile
            .mapping(field.data_type)
            .map_err(|e| format!("the {} profile cannot type {}: {e}", flag, field.name))?
            .sql_type();
        let name = rules
            .normalize_generated(&field.name, None)
            .map_err(|e| e.to_string())?;
        let _ = writeln!(
            out,
            "  {} {sql_type} COMMENT '{}'{}",
            quote(&name),
            column_comment(&field.name, req.time_stamp),
            if i == last { "" } else { "," }
        );
    }
    out.push_str(")\nCOMMENT 'MIL-STD-1553 records decoded by aero1553'\n");
    if iceberg {
        out.push_str("WITH (format = 'PARQUET'");
        if let Some(location) = &req.location {
            let _ = write!(out, ", location = '{location}'");
        }
        out.push_str(");\n");
        let _ = writeln!(
            out,
            "-- Iceberg reads only the files registered with the table. Register each directory\n\
             -- of files written with --parquet-profile iceberg:\n\
             -- ALTER TABLE {qualified} EXECUTE add_files(location => '<directory>', format => 'PARQUET');"
        );
    } else {
        out.push_str("STORED AS PARQUET\n");
        if let Some(location) = &req.location {
            let _ = writeln!(out, "LOCATION '{location}'");
        }
        let _ = writeln!(
            out,
            "TBLPROPERTIES ('aero1553.parquet_profile'='{}', 'aero1553.time_stamp'='{}');",
            profile.id(),
            req.time_stamp.as_str()
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(profile: ParquetProfile, time_stamp: TimeStampColumn) -> SqlRequest {
        SqlRequest {
            profile,
            time_stamp,
            table: DEFAULT_TABLE.into(),
            schema: DEFAULT_SCHEMA.into(),
            catalog: DEFAULT_CATALOG.into(),
            location: None,
        }
    }

    /// Every built-in profile is found by its ID, so `table_profile`'s fallback never stands
    /// in for one.
    /// Requirements: L3-RS-023
    #[test]
    fn every_profile_is_built_in() {
        for p in ParquetProfile::ALL {
            let found =
                tablekit_parquet::Profile::lookup(p.id()).map(tablekit_parquet::Profile::id);
            assert_eq!(found, Some(p.id()));
            assert_eq!(table_profile(p).id(), p.id());
        }
    }

    /// Each column's type is the profile's mapping of the writer's field: the statement
    /// holds no type of its own.
    /// Requirements: L3-RS-023, L2-CLI-026
    #[test]
    fn column_types_are_the_profiles() {
        for p in ParquetProfile::ALL {
            for t in TimeStampColumn::ALL {
                let sql = create_table(&request(p, t)).unwrap();
                let profile = table_profile(p);
                let fields = parquet_fields(t == TimeStampColumn::Timestamp);
                let lines: Vec<&str> = sql.lines().filter(|l| l.starts_with("  ")).collect();
                assert_eq!(lines.len(), fields.len());
                for (line, field) in lines.iter().zip(&fields) {
                    let ty = profile.mapping(field.data_type).unwrap().sql_type();
                    assert!(line.contains(&format!(" {ty} COMMENT ")), "{line}");
                    // The comment is one literal: no quote inside it.
                    let comment = line.split(" COMMENT ").nth(1).unwrap();
                    assert_eq!(comment.matches('\'').count(), 2, "{line}");
                    assert!(
                        column_comment(&field.name, t)
                            .chars()
                            .all(|c| c != '\'' && c != '\\')
                    );
                }
                assert!(sql.is_ascii());
            }
        }
    }

    /// Names that are not plain identifiers, and a location that would need escaping, are
    /// refused rather than quoted into something the engine reads differently.
    /// Requirements: L2-CLI-026
    #[test]
    fn refuses_what_it_would_have_to_escape() {
        let base = request(ParquetProfile::Iceberg, TimeStampColumn::Timestamp);
        for (table, schema, catalog) in [
            ("bad-name", "s", "c"),
            ("t", "1st", "c"),
            ("t", "s", "my catalog"),
            ("", "s", "c"),
        ] {
            let req = SqlRequest {
                table: table.into(),
                schema: schema.into(),
                catalog: catalog.into(),
                ..base.clone()
            };
            assert!(create_table(&req).is_err(), "{table} {schema} {catalog}");
        }
        // An accented letter, built here: a shipped literal stays ASCII (L2-CLI-014).
        let accented = format!("s3://a/{}", char::from(0xE9_u8));
        for location in ["s3://a/it's", "C:\\data", &accented, "s3://a\n"] {
            let req = SqlRequest {
                location: Some(location.into()),
                ..base.clone()
            };
            let err = create_table(&req).unwrap_err();
            assert!(err.contains("--location"), "{err}");
        }
    }
}
