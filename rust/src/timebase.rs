//! Typed time for the Parquet `TIME_STAMP` column (L2-WRT-030).
//!
//! The CSV writes a record's time as text, in the rendering `--output-time-format` picks. A
//! Parquet file stores it as a number instead, and what that number can honestly be depends on
//! what the recording and the operator know. A recording's first record settles which of five
//! kinds a file holds ([`TimeStampKind`]):
//!
//! | First record | Given | Kind | Value |
//! |---|---|---|---|
//! | IRIG, calendar-locked | a year | `timestamp-utc` | the instant, in microseconds since 1970-01-01T00:00:00Z |
//! | IRIG, calendar-locked | no year | `irig-us-of-year` | microseconds since 00:00:00 on day 1 |
//! | IRIG, freerun | an anchor | `timestamp-anchored` | the anchor, plus the record's distance from the first on the card's clock |
//! | IRIG, freerun | no anchor | `freerun-us` | microseconds since 00:00:00 on day 1 of the card's clock |
//! | Standard | an anchor and a tick rate | `timestamp-anchored` | as above, the ticks converted at the rate |
//! | Standard | no anchor | `standard-ticks` | the raw 32-bit counter |
//!
//! Nothing here rounds a microsecond away: IRIG fields are whole microseconds and every value is
//! an exact integer count of them. The one conversion that can round is a Standard counter's
//! ticks to microseconds, which only an anchored Standard file does, at the operator's rate.
//!
//! The first record is the recording's, before any filter: an anchor names the moment the
//! recording started, so it has to be applied to the record that started it.

use crate::config::parse_utc_offset;
use crate::models::{
    CalendarError, IrigTimestamp, StandardTimestamp, Timestamp, YEAR_MAX, YEAR_MIN,
    day_of_year_to_month_day, is_leap_year,
};
use crate::text::quote;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

/// Microseconds in a day.
const MICROS_PER_DAY: i64 = 86_400_000_000;

/// A 32-bit counter's period, in ticks.
const COUNTER_PERIOD: i64 = 1 << 32;

/// Days from 1970-01-01 to `year`-`month`-`day` in the proleptic Gregorian calendar, negative
/// before 1970.
///
/// Howard Hinnant's `days_from_civil`: exact for every date this decoder can name
/// (years 1 to 9999), with no table and no loop.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let year_of_era = y - era * 400;
    let month_from_march = (month + 9) % 12;
    let day_of_year = (153 * month_from_march + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The real time of a recording's first record, given by the operator as
/// `YYYY-MM-DDTHH:MM:SS[.ffffff]` followed by `Z` or `+HH:MM` / `-HH:MM`
/// (`--time-anchor`, `output.time_anchor`, L2-WRT-030).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeAnchor {
    text: String,
    utc_micros: i64,
}

impl TimeAnchor {
    /// Parse and validate an anchor. The grammar is ISO 8601's extended form, strictly: a
    /// four-digit year in `1..=9999`, a date that exists in that year, `T`, a time below
    /// `24:00:00` (no leap second), one to six fraction digits if any, and a zone. A zone is
    /// required, because a time without one is not an instant.
    ///
    /// # Errors
    ///
    /// A message saying what was wrong with `text`, which starts by quoting it; the caller
    /// prefixes where the value came from (`invalid --time-anchor: `).
    pub fn parse(text: &str) -> Result<Self, String> {
        let invalid = |why: &str| {
            format!(
                "{}: {why}. Expected YYYY-MM-DDTHH:MM:SS[.ffffff] followed by Z or \
                 +HH:MM / -HH:MM, e.g. 2026-07-11T15:00:00Z",
                quote(text)
            )
        };
        let b = text.as_bytes();
        let digits = |range: std::ops::Range<usize>| -> Option<i64> {
            let part = b.get(range)?;
            if part.is_empty() || !part.iter().all(u8::is_ascii_digit) {
                return None;
            }
            std::str::from_utf8(part).ok()?.parse().ok()
        };
        let at = |i: usize, c: u8| b.get(i) == Some(&c);
        if !(at(4, b'-') && at(7, b'-') && at(10, b'T') && at(13, b':') && at(16, b':')) {
            return Err(invalid("not in the form YYYY-MM-DDTHH:MM:SS"));
        }
        let (Some(year), Some(month), Some(day), Some(hour), Some(minute), Some(second)) = (
            digits(0..4),
            digits(5..7),
            digits(8..10),
            digits(11..13),
            digits(14..16),
            digits(17..19),
        ) else {
            return Err(invalid("a date or time field is not all digits"));
        };
        let year_u16 = u16::try_from(year)
            .ok()
            .filter(|y| (YEAR_MIN..=YEAR_MAX).contains(y))
            .ok_or_else(|| invalid("the year must be in [1, 9999]"))?;
        if !(1..=12).contains(&month) {
            return Err(invalid("the month must be in [01, 12]"));
        }
        let month_lengths = [
            31,
            if is_leap_year(year_u16) { 29 } else { 28 },
            31,
            30,
            31,
            30,
            31,
            31,
            30,
            31,
            30,
            31,
        ];
        let month_index = usize::try_from(month - 1).unwrap_or(0);
        if day < 1 || day > month_lengths[month_index] {
            return Err(invalid("that day does not exist in that month"));
        }
        if hour > 23 || minute > 59 || second > 59 {
            return Err(invalid("the time must be below 24:00:00"));
        }

        // An optional fraction of one to six digits, then the zone.
        let mut rest = 19;
        let mut micros = 0;
        if at(rest, b'.') {
            let start = rest + 1;
            let end = start + b[start..].iter().take_while(|c| c.is_ascii_digit()).count();
            let width = end - start;
            if width == 0 {
                return Err(invalid("a '.' must be followed by digits"));
            }
            if width > 6 {
                return Err(invalid(
                    "at most six fraction digits: the decoder's resolution is one microsecond",
                ));
            }
            let fraction = digits(start..end).unwrap_or(0);
            micros = fraction * 10_i64.pow(u32::try_from(6 - width).unwrap_or(0));
            rest = end;
        }
        let zone = text.get(rest..).unwrap_or("");
        if zone.is_empty() {
            return Err(invalid("a zone is required: Z, or +HH:MM / -HH:MM"));
        }
        let offset_minutes = parse_utc_offset(zone)
            .map_err(|_| invalid("the zone must be Z, or +HH:MM / -HH:MM within 23:59"))?;

        let local =
            (days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second)
                * 1_000_000
                + micros;
        Ok(Self {
            text: text.to_string(),
            utc_micros: local - i64::from(offset_minutes) * 60_000_000,
        })
    }

    /// The anchor as the operator wrote it.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// The instant, in microseconds since 1970-01-01T00:00:00Z.
    #[must_use]
    pub fn utc_micros(&self) -> i64 {
        self.utc_micros
    }
}

/// Which of the five representations a Parquet file's `TIME_STAMP` holds (L2-WRT-030). The
/// name is the value of the file's `aero1553.time_stamp` metadata key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeStampKind {
    /// A calendar-locked IRIG recording with a year: the real instant.
    TimestampUtc,
    /// A freerun IRIG or Standard recording with an anchor: the anchor plus the card's clock.
    TimestampAnchored,
    /// A calendar-locked IRIG recording without a year: microseconds since day 1.
    IrigUsOfYear,
    /// A freerun IRIG recording without an anchor: microseconds since day 1 of the card's clock.
    FreerunUs,
    /// A Standard recording without an anchor: the raw counter.
    StandardTicks,
}

impl TimeStampKind {
    /// The name the file's `aero1553.time_stamp` metadata records.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TimestampUtc => "timestamp-utc",
            Self::TimestampAnchored => "timestamp-anchored",
            Self::IrigUsOfYear => "irig-us-of-year",
            Self::FreerunUs => "freerun-us",
            Self::StandardTicks => "standard-ticks",
        }
    }

    /// Whether the value is an instant (a Parquet `TIMESTAMP`) rather than a plain count.
    #[must_use]
    pub fn is_timestamp(self) -> bool {
        matches!(self, Self::TimestampUtc | Self::TimestampAnchored)
    }
}

/// What the operator told the decoder about time (L2-WRT-030).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TimeSettings {
    /// The recording's calendar year (`--year`).
    pub year: Option<u16>,
    /// The zone an IRIG clock's fields are in, minutes east of UTC (`--utc-offset`); `0` is UTC.
    pub utc_offset_minutes: i16,
    /// The real time of the recording's first record (`--time-anchor`).
    pub anchor: Option<TimeAnchor>,
    /// A Standard counter's rate (`--standard-tick-rate-hz`).
    pub standard_tick_rate_hz: Option<f64>,
}

/// Why a recording's time cannot be typed the way the settings ask.
#[derive(Debug, Clone, PartialEq)]
pub enum TimeBaseError {
    /// `--time-anchor` was given for a calendar-locked IRIG recording, whose own clock is real.
    AnchorOnLockedClock,
    /// `--time-anchor` was given for a Standard recording without a tick rate.
    AnchorWithoutTickRate,
    /// A record's time does not fit the file's kind (see the detail).
    Calendar(CalendarError),
    /// An anchored value left the range a timestamp can hold.
    OutOfRange,
}

impl TimeBaseError {
    /// What went wrong, for an operator: `file_offset` is the record's.
    #[must_use]
    pub fn describe(&self, file_offset: u64) -> String {
        match self {
            Self::AnchorOnLockedClock => "--time-anchor / output.time_anchor was given, but \
                 this recording is calendar-locked IRIG: its own clock is real time. Remove \
                 the anchor, and give --year for a timestamp"
                .to_string(),
            Self::AnchorWithoutTickRate => "--time-anchor / output.time_anchor was given for a \
                 Standard recording, whose counter has no unit without a rate. Give \
                 --standard-tick-rate-hz as well"
                .to_string(),
            Self::Calendar(e) => crate::writer::describe_calendar_error(*e, file_offset),
            Self::OutOfRange => format!(
                "the record at offset 0x{file_offset:X} is too far from the time anchor \
                 to be a timestamp"
            ),
        }
    }
}

/// The typed `TIME_STAMP` of one output: its kind, and the state turning each record's
/// timestamp into a value (L2-WRT-030). Resolved once, from the recording's first record.
#[derive(Debug, Clone)]
pub struct TimeBase {
    kind: TimeStampKind,
    /// `timestamp-utc`: microseconds from the epoch to 00:00:00 local on January 1st of the
    /// year, shifted to UTC.
    year_start: i64,
    year: u16,
    /// `timestamp-anchored`: the anchor, and the first record's own clock reading.
    anchor: i64,
    first_irig: i64,
    first_ticks: i64,
    tick_rate_hz: f64,
    /// Standard: the previous raw reading and the wraps counted so far.
    previous_ticks: Option<i64>,
    wraps: i64,
    /// Freerun records met in a recording that began calendar-locked.
    freerun_in_locked: u64,
}

impl TimeBase {
    /// The kind `first` -- the recording's first record -- and `settings` call for.
    ///
    /// # Errors
    ///
    /// [`TimeBaseError::AnchorOnLockedClock`] or [`TimeBaseError::AnchorWithoutTickRate`].
    pub fn resolve(first: &Timestamp, settings: &TimeSettings) -> Result<Self, TimeBaseError> {
        let mut base = Self {
            kind: TimeStampKind::StandardTicks,
            year_start: 0,
            year: 0,
            anchor: 0,
            first_irig: 0,
            first_ticks: 0,
            tick_rate_hz: 0.0,
            previous_ticks: None,
            wraps: 0,
            freerun_in_locked: 0,
        };
        match first {
            Timestamp::Irig(t) if !t.freerun => {
                if settings.anchor.is_some() {
                    return Err(TimeBaseError::AnchorOnLockedClock);
                }
                if let Some(year) = settings.year {
                    base.kind = TimeStampKind::TimestampUtc;
                    base.year = year;
                    base.year_start = days_from_civil(i64::from(year), 1, 1) * MICROS_PER_DAY
                        - i64::from(settings.utc_offset_minutes) * 60_000_000;
                } else {
                    base.kind = TimeStampKind::IrigUsOfYear;
                }
            }
            Timestamp::Irig(t) => {
                if let Some(anchor) = &settings.anchor {
                    base.kind = TimeStampKind::TimestampAnchored;
                    base.anchor = anchor.utc_micros();
                    base.first_irig = since_day_one(t);
                } else {
                    base.kind = TimeStampKind::FreerunUs;
                }
            }
            Timestamp::Standard(t) => {
                if let Some(anchor) = &settings.anchor {
                    let rate = settings
                        .standard_tick_rate_hz
                        .filter(|hz| hz.is_finite() && *hz > 0.0)
                        .ok_or(TimeBaseError::AnchorWithoutTickRate)?;
                    base.kind = TimeStampKind::TimestampAnchored;
                    base.anchor = anchor.utc_micros();
                    base.first_ticks = i64::from(t.raw_value);
                    base.previous_ticks = Some(base.first_ticks);
                    base.tick_rate_hz = rate;
                } else {
                    base.kind = TimeStampKind::StandardTicks;
                }
            }
        }
        Ok(base)
    }

    /// The kind this output holds.
    #[must_use]
    pub fn kind(&self) -> TimeStampKind {
        self.kind
    }

    /// Freerun records met so far in a recording that began calendar-locked.
    #[must_use]
    pub fn freerun_in_locked(&self) -> u64 {
        self.freerun_in_locked
    }

    /// Standard counter wraps counted so far.
    #[must_use]
    pub fn wraps(&self) -> i64 {
        self.wraps
    }

    /// The value `TIME_STAMP` holds for a record with timestamp `ts`. Records are given in
    /// recording order, which a Standard counter's wrap count depends on.
    ///
    /// # Errors
    ///
    /// [`TimeBaseError::Calendar`] when a calendar-locked record's day does not exist in the
    /// year (L2-WRT-026 clause 3) or a record's format differs from the first's, and
    /// [`TimeBaseError::OutOfRange`] when an anchored value overflows.
    pub fn value(&mut self, ts: &Timestamp) -> Result<i64, TimeBaseError> {
        self.value_with(ts, None)
    }

    /// [`Self::value`], with a Standard counter's wraps before this record given by the
    /// caller -- counted over the whole recording -- instead of counted here.
    fn value_with(&mut self, ts: &Timestamp, wraps: Option<i64>) -> Result<i64, TimeBaseError> {
        match (self.kind, ts) {
            (TimeStampKind::TimestampUtc, Timestamp::Irig(t)) => {
                if t.freerun {
                    // Its fields come from the card's oscillator, which carried on from the
                    // locked time; they are counted, reported once, and used as they are.
                    self.freerun_in_locked += 1;
                } else if day_of_year_to_month_day(self.year, t.day).is_none() {
                    return Err(TimeBaseError::Calendar(CalendarError::NoSuchDay {
                        day: t.day,
                        year: self.year,
                    }));
                }
                Ok(self.year_start + since_day_one(t))
            }
            (TimeStampKind::IrigUsOfYear | TimeStampKind::FreerunUs, Timestamp::Irig(t)) => {
                if t.freerun && self.kind == TimeStampKind::IrigUsOfYear {
                    self.freerun_in_locked += 1;
                }
                Ok(since_day_one(t))
            }
            (TimeStampKind::TimestampAnchored, Timestamp::Irig(t)) => self
                .anchor
                .checked_add(since_day_one(t) - self.first_irig)
                .ok_or(TimeBaseError::OutOfRange),
            (TimeStampKind::StandardTicks, Timestamp::Standard(t)) => Ok(i64::from(t.raw_value)),
            (TimeStampKind::TimestampAnchored, Timestamp::Standard(t)) => {
                let unwrapped = match wraps {
                    Some(w) => i64::from(t.raw_value) + w * COUNTER_PERIOD,
                    None => self.unwrapped(*t),
                };
                let ticks = unwrapped - self.first_ticks;
                // Exact for any tick count below 2^53, far beyond a recording's length; the
                // quotient is rounded half away from zero, as L2-DEC-017 rounds DELTA.
                #[allow(clippy::cast_precision_loss, reason = "exact below 2^53 ticks")]
                let micros = (ticks as f64 * 1_000_000.0 / self.tick_rate_hz).round();
                if !micros.is_finite() || micros.abs() >= 9.0e18 {
                    return Err(TimeBaseError::OutOfRange);
                }
                #[allow(clippy::cast_possible_truncation, reason = "bounded just above")]
                let micros = micros as i64;
                self.anchor
                    .checked_add(micros)
                    .ok_or(TimeBaseError::OutOfRange)
            }
            _ => Err(TimeBaseError::Calendar(CalendarError::NotCalendarLocked)),
        }
    }

    /// A Standard reading with every earlier wrap added: a reading below the previous one is
    /// taken as one wrap of the 32-bit counter.
    fn unwrapped(&mut self, t: StandardTimestamp) -> i64 {
        let raw = i64::from(t.raw_value);
        if let Some(previous) = self.previous_ticks
            && raw < previous
        {
            self.wraps += 1;
        }
        self.previous_ticks = Some(raw);
        raw + self.wraps * COUNTER_PERIOD
    }
}

/// An IRIG reading in microseconds since 00:00:00 on day 1; day 0, which only a freerun
/// clock can read, is negative.
fn since_day_one(t: &IrigTimestamp) -> i64 {
    (i64::from(t.day) - 1) * MICROS_PER_DAY
        + (i64::from(t.hour) * 3_600 + i64::from(t.minute) * 60 + i64::from(t.second)) * 1_000_000
        + i64::from(t.microsecond % 1_000_000)
}

/// The date of the day `days` after 1970-01-01 (negative before it), proleptic Gregorian:
/// Howard Hinnant's `civil_from_days`, the inverse of [`days_from_civil`].
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_from_march + 2) / 5 + 1;
    let month = if month_from_march < 10 {
        month_from_march + 3
    } else {
        month_from_march - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// An instant as the CSV's `iso` or `dom` text, shown at `offset_minutes` from UTC: `iso` is
/// `YYYY-MM-DDTHH:MM:SS.uuuuuu` and the zone, `dom` is `DD:HH:MM:SS.uuuuuu` (L2-WRT-025).
/// `None` when the local date falls outside the years 1 to 9999, which `iso` cannot write.
#[must_use]
pub(crate) fn instant_text(micros: i64, offset_minutes: i16, iso: bool) -> Option<String> {
    let local = micros.checked_add(i64::from(offset_minutes) * 60_000_000)?;
    let days = local.div_euclid(MICROS_PER_DAY);
    let of_day = local.rem_euclid(MICROS_PER_DAY);
    let (year, month, day) = civil_from_days(days);
    if !(i64::from(YEAR_MIN)..=i64::from(YEAR_MAX)).contains(&year) {
        return None;
    }
    let seconds = of_day / 1_000_000;
    let (h, m, s, u) = (
        seconds / 3_600,
        seconds / 60 % 60,
        seconds % 60,
        of_day % 1_000_000,
    );
    Some(if iso {
        format!(
            "{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}.{u:06}{}",
            crate::models::format_utc_offset(offset_minutes)
        )
    } else {
        format!("{day:02}:{h:02}:{m:02}:{s:02}.{u:06}")
    })
}

/// The recording's own time, noted as its records are read, before any filter (L2-WRT-030):
/// its first record, and where a Standard counter wrapped. A filter cannot then move an
/// anchor, change the kind, or hide a wrap: the records it drops still count.
///
/// Three stages share it, all on the decoding thread: [`Self::note`] sees every record the
/// reader yields; [`Self::pass`] every record the filters let through, before the
/// canonical-order stage; and the [`Clock`] every record written. The wrap counts flow
/// between them in two queues, each trimmed as the next stage moves past, so each holds only
/// what lies between two stages (the reorder stage's buffer at most), never the recording.
#[derive(Debug, Default)]
pub(crate) struct RecordingTime {
    /// The recording's first timestamp, and that record's offset.
    start: Cell<Option<(Timestamp, u64)>>,
    /// The previous Standard reading, and the wraps counted over every record read.
    previous_ticks: Cell<Option<u32>>,
    wraps: Cell<i64>,
    /// `(offset, wraps from it on)` at each wrap read and not yet passed.
    read: RefCell<VecDeque<(u64, i64)>>,
    /// The wraps before the next record to pass.
    passing: Cell<i64>,
    /// `(offset, wraps)` at each record passed whose wraps differ from the record passed
    /// before it, not yet written; `written` holds the wraps before its first entry.
    passed: RefCell<VecDeque<(u64, i64)>>,
    last_passed: Cell<i64>,
    written: Cell<i64>,
}

impl RecordingTime {
    /// A record the reader yielded, before any filter.
    pub(crate) fn note(&self, m: &crate::models::MieMessage) {
        if self.start.get().is_none() {
            self.start.set(Some((m.timestamp, m.file_offset)));
        }
        if let Timestamp::Standard(t) = m.timestamp {
            if self.previous_ticks.get().is_some_and(|p| t.raw_value < p) {
                self.wraps.set(self.wraps.get() + 1);
                self.read
                    .borrow_mut()
                    .push_back((m.file_offset, self.wraps.get()));
            }
            self.previous_ticks.set(Some(t.raw_value));
        }
    }

    /// A record the filters let through, in recording order.
    pub(crate) fn pass(&self, m: &crate::models::MieMessage) {
        let mut read = self.read.borrow_mut();
        while let Some(&(at, wraps)) = read.front()
            && at <= m.file_offset
        {
            self.passing.set(wraps);
            read.pop_front();
        }
        let wraps = self.passing.get();
        if wraps != self.last_passed.get() {
            self.last_passed.set(wraps);
            self.passed.borrow_mut().push_back((m.file_offset, wraps));
        }
    }

    /// The recording's first timestamp, once read.
    pub(crate) fn start(&self) -> Option<Timestamp> {
        self.start.get().map(|(t, _)| t)
    }

    /// The wraps before the written record at `offset`. Records are written in recording
    /// order but for the canonical-order stage's permutation of a run of equal timestamps,
    /// which a wrap can fall inside only if one counter value recurs across it; one such
    /// wrap is still answered exactly, as the entry before the record is kept until a
    /// record passes the entry after it.
    fn wraps_at(&self, offset: u64) -> i64 {
        let mut passed = self.passed.borrow_mut();
        while passed.len() >= 2 && passed[1].0 <= offset {
            if let Some((_, wraps)) = passed.pop_front() {
                self.written.set(wraps);
            }
        }
        match passed.front() {
            Some(&(at, wraps)) if at <= offset => wraps,
            _ => self.written.get(),
        }
    }
}

/// A [`TimeBase`] resolved from the recording's first record when the caller noted it
/// ([`RecordingTime`], L2-WRT-030), or else from the first record a writer sees. Lives on
/// the decoding thread: a Standard counter's wraps are counted in record order.
pub(crate) struct Clock<'a> {
    settings: &'a TimeSettings,
    /// The recording's own time, noted by the caller before its filters; `None`, or nothing
    /// noted yet, means the records written are the recording.
    recording: Option<&'a RecordingTime>,
    base: Option<TimeBase>,
}

impl<'a> Clock<'a> {
    pub(crate) fn new(settings: &'a TimeSettings, recording: Option<&'a RecordingTime>) -> Self {
        Self {
            settings,
            recording,
            base: None,
        }
    }

    /// The value of a record with timestamp `ts` at `file_offset`, resolving the kind at
    /// the first.
    ///
    /// # Errors
    ///
    /// As [`TimeBase::resolve`] and [`TimeBase::value`].
    pub(crate) fn value(&mut self, ts: &Timestamp, file_offset: u64) -> Result<i64, TimeBaseError> {
        let base = match self.base.take() {
            Some(base) => base,
            None => {
                let first = self.recording.and_then(RecordingTime::start).unwrap_or(*ts);
                TimeBase::resolve(&first, self.settings)?
            }
        };
        let wraps = self
            .recording
            .filter(|r| r.start().is_some())
            .map(|r| r.wraps_at(file_offset));
        self.base.insert(base).value_with(ts, wraps)
    }

    /// Resolve the kind from the recording's first record if no record written has: so a
    /// run whose filters drop every record still refuses the settings an unfiltered run
    /// refuses, and still knows its kind (L2-WRT-030). Returns the start's offset, for a
    /// message, when it resolved here.
    ///
    /// # Errors
    ///
    /// As [`TimeBase::resolve`], with the offset of the recording's first record.
    pub(crate) fn settle(&mut self) -> Result<Option<u64>, (TimeBaseError, u64)> {
        if self.base.is_some() {
            return Ok(None);
        }
        let Some((first, offset)) = self.recording.and_then(|r| r.start.get()) else {
            return Ok(None);
        };
        self.base = Some(TimeBase::resolve(&first, self.settings).map_err(|e| (e, offset))?);
        Ok(Some(offset))
    }

    /// The settings the clock resolves with (the Parquet footer states them).
    #[cfg(feature = "parquet")]
    pub(crate) fn settings(&self) -> &'a TimeSettings {
        self.settings
    }

    /// The kind, once resolved.
    pub(crate) fn kind(&self) -> Option<TimeStampKind> {
        self.base.as_ref().map(TimeBase::kind)
    }

    /// One WARN for each thing the values hold that the kind does not promise: freerun
    /// records in a recording that began calendar-locked, and Standard counter wraps -- the
    /// recording's, when the caller noted it, filtered records included.
    pub(crate) fn report(&self) {
        let Some(base) = &self.base else { return };
        let freerun = base.freerun_in_locked();
        if freerun > 0 {
            crate::log_warn!(
                "{freerun} record(s) carry a freerun IRIG timestamp in a recording that began \
                 calendar-locked: their TIME_STAMP is the card's free-running clock, which \
                 carried on from the locked time and may have drifted from it"
            );
        }
        let wraps = match self.recording.filter(|r| r.start().is_some()) {
            Some(r) if base.kind() == TimeStampKind::TimestampAnchored => r.wraps.get(),
            Some(_) => 0,
            None => base.wraps(),
        };
        if wraps > 0 {
            crate::log_warn!(
                "the Standard counter went backwards {wraps} time(s); each was taken as one \
                 wrap of the 32-bit counter, adding 2^32 ticks to TIME_STAMP"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn irig(
        day: u16,
        hour: u8,
        minute: u8,
        second: u8,
        microsecond: u32,
        freerun: bool,
    ) -> Timestamp {
        Timestamp::Irig(IrigTimestamp {
            day,
            hour,
            minute,
            second,
            microsecond,
            freerun,
        })
    }

    fn standard(raw_value: u32) -> Timestamp {
        Timestamp::Standard(StandardTimestamp {
            raw_value,
            upper_word: u16::try_from(raw_value >> 16).unwrap(),
            lower_word: u16::try_from(raw_value & 0xFFFF).unwrap(),
        })
    }

    /// The civil-day count agrees with known dates on both sides of the epoch and across
    /// leap rules.
    /// Requirements: L2-WRT-030
    #[test]
    fn days_from_civil_matches_known_dates() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        assert_eq!(days_from_civil(2024, 12, 31), 20_088);
        assert_eq!(days_from_civil(1969, 12, 31), -1);
        assert_eq!(days_from_civil(1, 1, 1), -719_162);
        assert_eq!(days_from_civil(9999, 12, 31), 2_932_896);
    }

    /// An anchor is the instant it names, in its own zone, to the microsecond.
    /// Requirements: L2-WRT-030
    #[test]
    fn anchors_parse_to_the_instant_they_name() {
        let utc = TimeAnchor::parse("2026-07-11T15:00:00Z").unwrap();
        assert_eq!(
            utc.utc_micros(),
            (days_from_civil(2026, 7, 11) * 86_400 + 54_000) * 1_000_000
        );
        for same in [
            "2026-07-11T15:00:00.000000Z",
            "2026-07-11T15:00:00+00:00",
            "2026-07-11T10:30:00-04:30",
            "2026-07-12T00:00:00+09:00",
            "2026-07-11T15:00:00z",
        ] {
            assert_eq!(
                TimeAnchor::parse(same).unwrap().utc_micros(),
                utc.utc_micros(),
                "{same}"
            );
        }
        let fine = TimeAnchor::parse("2026-07-11T15:00:00.5Z").unwrap();
        assert_eq!(fine.utc_micros() - utc.utc_micros(), 500_000);
        let finest = TimeAnchor::parse("2026-07-11T15:00:00.000001Z").unwrap();
        assert_eq!(finest.utc_micros() - utc.utc_micros(), 1);
        assert_eq!(finest.as_str(), "2026-07-11T15:00:00.000001Z");
        assert!(TimeAnchor::parse("2024-02-29T00:00:00Z").is_ok());
        assert!(TimeAnchor::parse("0001-01-01T00:00:00Z").is_ok());
        assert!(TimeAnchor::parse("9999-12-31T23:59:59.999999Z").is_ok());
    }

    /// Anything else is refused with a message that quotes it.
    /// Requirements: L2-WRT-030
    #[test]
    fn anchors_refuse_what_is_not_an_instant() {
        for bad in [
            "",
            "2026-07-11",
            "2026-07-11T15:00:00",
            "2026-07-11 15:00:00Z",
            "2026-07-11T15:00Z",
            "2026-7-11T15:00:00Z",
            "2026-13-01T00:00:00Z",
            "2026-02-29T00:00:00Z",
            "2026-04-31T00:00:00Z",
            "0000-01-01T00:00:00Z",
            "2026-07-11T24:00:00Z",
            "2026-07-11T23:60:00Z",
            "2026-07-11T23:59:60Z",
            "2026-07-11T15:00:00.Z",
            "2026-07-11T15:00:00.1234567Z",
            "2026-07-11T15:00:00+24:00",
            "2026-07-11T15:00:00+0500",
            "2026-07-11T15:00:00 Z",
            "+2026-07-11T15:00:00Z",
            "2026-07-11T15:00:00Zjunk",
        ] {
            let err = TimeAnchor::parse(bad).unwrap_err();
            assert!(err.contains("Expected YYYY-MM-DD"), "{bad}: {err}");
        }
    }

    /// The first record picks the kind; the anchor is refused where the clock is real, and
    /// for a Standard counter whose rate is unknown.
    /// Requirements: L2-WRT-030
    #[test]
    fn the_first_record_picks_the_kind() {
        let anchor = Some(TimeAnchor::parse("2026-07-11T15:00:00Z").unwrap());
        let year = TimeSettings {
            year: Some(2026),
            ..TimeSettings::default()
        };
        let anchored = TimeSettings {
            anchor: anchor.clone(),
            ..TimeSettings::default()
        };
        let locked = irig(192, 15, 0, 0, 0, false);
        let freerun = irig(3, 1, 0, 0, 0, true);
        let kind = |ts: &Timestamp, s: &TimeSettings| TimeBase::resolve(ts, s).map(|b| b.kind());
        assert_eq!(kind(&locked, &year), Ok(TimeStampKind::TimestampUtc));
        assert_eq!(
            kind(&locked, &TimeSettings::default()),
            Ok(TimeStampKind::IrigUsOfYear)
        );
        assert_eq!(
            kind(&locked, &anchored),
            Err(TimeBaseError::AnchorOnLockedClock)
        );
        assert_eq!(
            kind(&freerun, &anchored),
            Ok(TimeStampKind::TimestampAnchored)
        );
        assert_eq!(kind(&freerun, &year), Ok(TimeStampKind::FreerunUs));
        assert_eq!(kind(&standard(5), &year), Ok(TimeStampKind::StandardTicks));
        assert_eq!(
            kind(&standard(5), &anchored),
            Err(TimeBaseError::AnchorWithoutTickRate)
        );
        let with_rate = TimeSettings {
            standard_tick_rate_hz: Some(1e6),
            ..anchored
        };
        assert_eq!(
            kind(&standard(5), &with_rate),
            Ok(TimeStampKind::TimestampAnchored)
        );
    }

    /// `timestamp-utc` is the instant: the year's January 1st, the day and time, less the
    /// zone the clock was in; a day the year does not have is refused.
    /// Requirements: L2-WRT-030, L2-WRT-026
    #[test]
    fn timestamp_utc_is_the_instant() {
        let settings = |offset| TimeSettings {
            year: Some(2026),
            utc_offset_minutes: offset,
            ..TimeSettings::default()
        };
        let ts = irig(192, 15, 54, 50, 456_225, false);
        let mut base = TimeBase::resolve(&ts, &settings(0)).unwrap();
        let expected = TimeAnchor::parse("2026-07-11T15:54:50.456225Z")
            .unwrap()
            .utc_micros();
        assert_eq!(base.value(&ts), Ok(expected));
        let mut east = TimeBase::resolve(&ts, &settings(120)).unwrap();
        assert_eq!(east.value(&ts), Ok(expected - 7_200_000_000));
        assert_eq!(
            base.value(&irig(366, 0, 0, 0, 0, false)),
            Err(TimeBaseError::Calendar(CalendarError::NoSuchDay {
                day: 366,
                year: 2026
            }))
        );
        // A freerun record in a locked recording keeps its clock's reading, and is counted.
        assert_eq!(
            base.value(&irig(192, 15, 54, 51, 456_225, true)),
            Ok(expected + 1_000_000)
        );
        assert_eq!(base.freerun_in_locked(), 1);
    }

    /// The wraps a written record gets are those read before it in the recording, filtered
    /// records included; a written record before a wrap keeps the count before it even when
    /// the reorder stage hands it over after a record past the wrap.
    /// Requirements: L2-WRT-030
    #[test]
    fn recording_time_counts_wraps_before_the_filters() {
        let at = |offset: u64, raw: u32| {
            let mut m = crate::writer::tests::sample_msg();
            m.file_offset = offset;
            m.timestamp = standard(raw);
            m
        };
        let recording = RecordingTime::default();
        // Read: 100 (kept), 4294967290, 5 (wrap 1), 200 (kept), 7 (wrap 2), 9 (kept).
        let read = [
            at(0, 100),
            at(10, 4_294_967_290),
            at(20, 5),
            at(30, 200),
            at(40, 7),
            at(50, 9),
        ];
        for m in &read {
            recording.note(m);
        }
        for i in [0, 3, 5] {
            recording.pass(&read[i]);
        }
        assert_eq!(recording.start(), Some(standard(100)));
        assert_eq!(recording.wraps.get(), 2);
        assert_eq!(recording.wraps_at(0), 0);
        // Handed over out of order across one wrap: each keeps its own count.
        assert_eq!(recording.wraps_at(30), 1);
        assert_eq!(recording.wraps_at(0), 0);
        assert_eq!(recording.wraps_at(50), 2);
        assert_eq!(recording.passed.borrow().len(), 1, "trimmed as it goes");

        let settings = TimeSettings {
            anchor: Some(TimeAnchor::parse("2026-07-11T15:00:00Z").unwrap()),
            standard_tick_rate_hz: Some(1_000_000.0),
            ..TimeSettings::default()
        };
        let anchor = settings.anchor.as_ref().unwrap().utc_micros();
        let recording = RecordingTime::default();
        for m in &read {
            recording.note(m);
        }
        let mut clock = Clock::new(&settings, Some(&recording));
        recording.pass(&read[3]);
        assert_eq!(
            clock.value(&read[3].timestamp, 30).unwrap(),
            anchor + 100 + COUNTER_PERIOD
        );
        // Nothing written: the kind still settles, from the recording's first record.
        let mut idle = Clock::new(&settings, Some(&recording));
        assert_eq!(idle.settle(), Ok(Some(0)));
        assert_eq!(idle.kind(), Some(TimeStampKind::TimestampAnchored));
        let mut unrecorded = Clock::new(&settings, None);
        assert_eq!(unrecorded.settle(), Ok(None));
        assert_eq!(unrecorded.kind(), None);
    }

    /// The counting kinds are exact integers from day 1, or the raw counter.
    /// Requirements: L2-WRT-030
    #[test]
    fn counting_kinds_count_exactly() {
        let ts = irig(2, 0, 0, 1, 7, false);
        let mut base = TimeBase::resolve(&ts, &TimeSettings::default()).unwrap();
        assert_eq!(base.value(&ts), Ok(86_400_000_000 + 1_000_007));
        assert_eq!(base.value(&irig(1, 0, 0, 0, 0, false)), Ok(0));
        let free = irig(0, 23, 0, 0, 0, true);
        let mut base = TimeBase::resolve(&free, &TimeSettings::default()).unwrap();
        assert_eq!(base.value(&free), Ok(-3_600_000_000));
        let mut base = TimeBase::resolve(&standard(7), &TimeSettings::default()).unwrap();
        assert_eq!(base.value(&standard(u32::MAX)), Ok(i64::from(u32::MAX)));
        assert_eq!(base.wraps(), 0, "the raw kind does not unwrap");
    }

    /// An anchored file places the first record at the anchor and each other at its distance
    /// on the card's clock; a Standard counter's wrap is counted.
    /// Requirements: L2-WRT-030
    #[test]
    fn anchored_values_are_the_anchor_plus_the_clock() {
        let anchor = TimeAnchor::parse("2026-07-11T15:00:00Z").unwrap();
        let at = anchor.utc_micros();
        let first = irig(5, 23, 59, 59, 999_999, true);
        let settings = TimeSettings {
            anchor: Some(anchor),
            ..TimeSettings::default()
        };
        let mut base = TimeBase::resolve(&first, &settings).unwrap();
        assert_eq!(base.value(&first), Ok(at));
        assert_eq!(base.value(&irig(6, 0, 0, 0, 0, true)), Ok(at + 1));
        // The clock gaining lock jumps, and the value jumps with it.
        assert!(base.value(&irig(192, 15, 0, 0, 0, false)).unwrap() > at + 86_400_000_000);

        let standard_settings = TimeSettings {
            standard_tick_rate_hz: Some(10_000_000.0),
            ..settings
        };
        let mut base = TimeBase::resolve(&standard(u32::MAX - 9), &standard_settings).unwrap();
        assert_eq!(base.value(&standard(u32::MAX - 9)), Ok(at));
        assert_eq!(base.value(&standard(u32::MAX)), Ok(at + 1));
        assert_eq!(
            base.value(&standard(10)),
            Ok(at + 2),
            "past the wrap: 20 ticks at 10 MHz"
        );
        assert_eq!(base.wraps(), 1);
    }

    #[test]
    fn civil_from_days_inverts_days_from_civil() {
        // Every day from 0001-01-01 to 9999-12-31, both sides of 1970.
        let (first, last) = (days_from_civil(1, 1, 1), days_from_civil(9999, 12, 31));
        for days in first..=last {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days, "day {days}");
            assert!((1..=12).contains(&m) && (1..=31).contains(&d), "day {days}");
        }
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
    }

    #[test]
    fn instant_text_shows_the_instant_at_the_offset() {
        let at = |y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64, u: i64| {
            (days_from_civil(y, mo, d) * 86_400 + h * 3_600 + mi * 60 + s) * 1_000_000 + u
        };
        let t = at(2026, 7, 11, 15, 0, 0, 250_000);
        assert_eq!(
            instant_text(t, 0, true).unwrap(),
            "2026-07-11T15:00:00.250000Z"
        );
        assert_eq!(instant_text(t, 0, false).unwrap(), "11:15:00:00.250000");
        assert_eq!(
            instant_text(t, -540, true).unwrap(),
            "2026-07-11T06:00:00.250000-09:00"
        );
        // The offset moves the local date, and the day of month with it.
        assert_eq!(instant_text(t, 600, false).unwrap(), "12:01:00:00.250000");
        // Before 1970, a negative count: the microseconds still count forwards.
        assert_eq!(
            instant_text(-1, 0, true).unwrap(),
            "1969-12-31T23:59:59.999999Z"
        );
        // The years 1 and 9999 are the edges, judged in local time.
        let first = at(1, 1, 1, 0, 0, 0, 0);
        assert_eq!(
            instant_text(first, 0, true).unwrap(),
            "0001-01-01T00:00:00.000000Z"
        );
        assert_eq!(instant_text(first - 1, 0, true), None);
        assert_eq!(instant_text(first, -1, false), None);
        let last = at(9999, 12, 31, 23, 59, 59, 999_999);
        assert!(instant_text(last, 0, true).is_some());
        assert_eq!(instant_text(last, 1, true), None);
        assert_eq!(instant_text(i64::MAX, 1, true), None);
    }
}
