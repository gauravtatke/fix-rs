//! Common, version-neutral FIX value <-> Rust conversion helpers — the "internal format
//! layer" (task 3.2). Shared across every FIX version and message type.
//!
//! These exist because Rust's own `Display`/`FromStr` do NOT match FIX's on-wire format:
//! a FIX boolean is `Y`/`N` (not `true`/`false`), a UTC timestamp is
//! `YYYYMMDD-HH:MM:SS.sss`, dates are `YYYYMMDD`, and Rust's number parsing accepts `+5`,
//! `1e5`, `NaN` and `inf`, none of which FIX allows. Keeping every FIX type's format in one
//! place means a format fix lands once.
//!
//! The format is exposed as two traits, [`IntoFix`] (write) and [`FromFix`] (read), which
//! `FieldMap::set_field` / `get_field` are bounded on. They are separate because borrowed
//! types can only go one way: a `&str` can be written (copied into the message) but not read
//! (a `&str` can't outlive the message it would borrow from). So `IntoFix` covers `&str` and
//! `&String`; `FromFix` covers owned types only.
//!
//! # FIX 4.3 type -> Rust type map (what the generator emits per field type)
//!
//! | FIX type(s)                                   | Rust type        | conversion              |
//! |-----------------------------------------------|------------------|-------------------------|
//! | `PRICE` `AMT` `QTY` `PRICEOFFSET`             | `Decimal`        | `*_fix_decimal` (D8)    |
//! | `FLOAT` `PERCENTAGE`                          | `f64`            | `Display`; parse checked by `is_fix_float` |
//! | `INT`                                         | `i32`            | `Display`; parse checked by `is_fix_int` |
//! | `LENGTH` `NUMINGROUP` `SEQNUM` `TAGNUM` `DAYOFMONTH` | `u32`     | `Display`; parse checked by `is_fix_int` |
//! | `CHAR`                                        | `char`           | plain                   |
//! | `BOOLEAN`                                     | `bool`           | `*_fix_bool`            |
//! | `STRING` `DATA` `COUNTRY` `CURRENCY` `EXCHANGE` `MONTHYEAR` `MULTIPLEVALUESTRING` | `String` | plain (also `&str` / `&String` on write) |
//! | `UTCTIMESTAMP`                                | `DateTime<Utc>`  | `*_fix_utc_timestamp`   |
//! | `UTCDATE` `LOCALMKTDATE`                      | `NaiveDate`      | `*_fix_date`            |
//! | `UTCTIMEONLY`                                 | `NaiveTime`      | `*_fix_time_only`       |
//!
//! "plain" = Rust's own `FromStr`/`Display` already match FIX (`char`, strings). Numbers write
//! via `Display`, which matches FIX for finite values (no exponent, no `+`), but parse only
//! after a FIX-syntax check (FIX 4.3 Vol. 1 data types, matching QuickFIX/J's converters).
//! `MONTHYEAR`/`MULTIPLEVALUESTRING` stay `String` for now (structured `NaiveDate`/`Vec<String>`
//! deferred: rare, extra surface).

use crate::errors::FieldError;
use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use rust_decimal::Decimal;
use std::str::FromStr;

/// A Rust value that can be written as a FIX field: its on-wire text, which is not always its
/// `Display` (`true` is `Y`, a `DateTime<Utc>` is `YYYYMMDD-HH:MM:SS.sss`). Implemented only for
/// types with a FIX format, so `set_field(tag, some_duration)` is a compile error rather than
/// garbage on the wire.
///
/// Takes `self` by value so an owned `String` moves into the message without a copy.
///
/// Writing is infallible and unchecked: the value is the application's responsibility. A
/// non-finite `f64`/`f32` is written as `NaN`/`inf`, which is not valid FIX.
pub trait IntoFix {
    /// The value's FIX on-wire text.
    fn into_fix(self) -> String;
}

/// A Rust value that can be read from a FIX field's on-wire text. The read-side counterpart of
/// [`IntoFix`], for owned types only (see the module docs for why it is a separate trait).
pub trait FromFix: Sized {
    /// Parse `raw`, the field's text as received. `tag` is used only for the error: text that
    /// isn't valid FIX for this type is `FieldError::InvalidFormat { tag }`.
    fn from_fix(raw: &str, tag: u32) -> Result<Self, FieldError>;
}

// --- Trait impls: strings, char, and the types with a dedicated helper below ---
impl IntoFix for &str {
    fn into_fix(self) -> String {
        self.to_owned()
    }
}

impl IntoFix for String {
    fn into_fix(self) -> String {
        self
    }
}
impl FromFix for String {
    fn from_fix(raw: &str, tag: u32) -> Result<Self, FieldError> {
        Ok(raw.to_owned())
    }
}

impl IntoFix for &String {
    fn into_fix(self) -> String {
        self.to_owned()
    }
}

impl IntoFix for char {
    fn into_fix(self) -> String {
        self.to_string()
    }
}
impl FromFix for char {
    fn from_fix(raw: &str, tag: u32) -> Result<Self, FieldError> {
        raw.parse::<char>().map_err(|_| FieldError::InvalidFormat { tag })
    }
}

impl IntoFix for bool {
    fn into_fix(self) -> String {
        format_fix_bool(self).to_string()
    }
}

impl FromFix for bool {
    fn from_fix(raw: &str, tag: u32) -> Result<Self, FieldError> {
        parse_fix_bool(raw, tag)
    }
}

impl IntoFix for Decimal {
    fn into_fix(self) -> String {
        format_fix_decimal(self)
    }
}

impl FromFix for Decimal {
    fn from_fix(raw: &str, tag: u32) -> Result<Self, FieldError> {
        parse_fix_decimal(raw, tag)
    }
}
impl IntoFix for NaiveDate {
    fn into_fix(self) -> String {
        format_fix_date(self)
    }
}

impl FromFix for NaiveDate {
    fn from_fix(raw: &str, tag: u32) -> Result<Self, FieldError> {
        parse_fix_date(raw, tag)
    }
}
impl IntoFix for NaiveTime {
    fn into_fix(self) -> String {
        format_fix_time_only(self)
    }
}

impl FromFix for NaiveTime {
    fn from_fix(raw: &str, tag: u32) -> Result<Self, FieldError> {
        parse_fix_time_only(raw, tag)
    }
}
impl IntoFix for DateTime<Utc> {
    fn into_fix(self) -> String {
        format_fix_utc_timestamp(self)
    }
}

impl FromFix for DateTime<Utc> {
    fn from_fix(raw: &str, tag: u32) -> Result<Self, FieldError> {
        parse_fix_utc_timestamp(raw, tag)
    }
}

// --- Numbers (FIX types INT / FLOAT and the integer and float subtypes) ---
// Rust's `str::parse` is looser than FIX: it accepts a leading `+` for both, and exponents,
// `NaN`, `inf` and `infinity` for floats. FIX 4.3 (Vol. 1, data types) allows only an
// optional `-`, digits and (float only) one `.`; QuickFIX/J's Int/DoubleConverter enforce the
// same. So each number is syntax-checked first, then parsed (which still catches overflow).

/// FIX `int` syntax: an optional `-`, then one or more ASCII digits. Leading zeros are allowed
/// (`00023` = 23).
pub fn is_fix_int(raw: &str) -> bool {
    let stripped = raw.strip_prefix('-').unwrap_or(raw);
    let not_empty = !stripped.is_empty();
    let all_digits = stripped.bytes().all(|b| b.is_ascii_digit());
    not_empty && all_digits
}

/// FIX `float` syntax: an optional `-`, then digits with at most one `.`, at least one digit.
/// `.5` and `5.` are valid; `+1.5`, `1e5`, `NaN`, `.` and `1.2.3` are not.
pub fn is_fix_float(raw: &str) -> bool {
    let stripped = raw.strip_prefix('-').unwrap_or(raw);
    let all_digits_and_period = stripped.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    let atleast_one_digit = stripped.bytes().any(|b| b.is_ascii_digit());
    let at_most_one_period = stripped.bytes().filter(|&b| b == b'.').count() <= 1;
    all_digits_and_period && at_most_one_period && atleast_one_digit
}

/// Implements [`IntoFix`] (via `Display`) and [`FromFix`] (via `str::parse`, after the syntax
/// check `$check`) for each listed number type. Called once per check, so integers and floats
/// can differ in what text they accept.
macro_rules! impl_fix_plain {
    ($check: path;$($t:ty),* $(,)?) => {
$(       impl IntoFix for $t {
            fn into_fix(self) -> String {
                self.to_string()
            }
        }
        impl FromFix for $t {
            fn from_fix(raw: &str, tag: u32) -> Result<Self, FieldError> {
                if !$check(raw) {
                    return Err(FieldError::InvalidFormat {tag});
                }
                raw.parse::<$t>().map_err(|_| FieldError::InvalidFormat { tag })
            }
        } )*
    };
}
impl_fix_plain!(is_fix_int; u8, u16, u32, u64, usize, i8, i16, i32, i64); // integers
impl_fix_plain!(is_fix_float; f64, f32); // floats

// --- Boolean (FIX type BOOLEAN: `Y` / `N`) ---

/// Render a Rust `bool` as its FIX on-wire form.
pub(crate) fn format_fix_bool(v: bool) -> &'static str {
    if v { "Y" } else { "N" }
}

/// Parse a FIX boolean (`Y`/`N`); anything else is malformed for `tag`.
pub(crate) fn parse_fix_bool(raw: &str, tag: u32) -> Result<bool, FieldError> {
    match raw {
        "Y" => Ok(true),
        "N" => Ok(false),
        _ => Err(FieldError::InvalidFormat { tag }),
    }
}

// --- Decimal money/quantity (FIX types PRICE / AMT / QTY / PRICEOFFSET) ---
// D8: exact decimal, no binary-float rounding into orders/fills. `Decimal`'s own `Display` is
// already FIX-correct (plain decimal digits, no exponent, no grouping), and `FromStr` parses the
// wire form — so these helpers are thin wrappers that add FIX-shaped error handling and give the
// format layer one authoritative home.

/// Render a `Decimal` in FIX on-wire form (plain decimal string, no exponent).
pub(crate) fn format_fix_decimal(v: Decimal) -> String {
    v.to_string()
}

/// Parse a FIX decimal (PRICE/AMT/QTY/PRICEOFFSET); a malformed value is an error for `tag`.
/// These are FIX floats, so the text must pass [`is_fix_float`] (no `+`, exponent, `NaN`/`inf`):
/// a decimal field accepts exactly the text an `f64` field does.
pub(crate) fn parse_fix_decimal(raw: &str, tag: u32) -> Result<Decimal, FieldError> {
    if !is_fix_float(raw) {
        return Err(FieldError::InvalidFormat { tag });
    }
    Decimal::from_str(raw).map_err(|_| FieldError::InvalidFormat { tag })
}

// --- UTC timestamp (FIX type UTCTIMESTAMP: `YYYYMMDD-HH:MM:SS[.sss]`) ---
// FIX allows the fractional-seconds part to be absent or of varying precision; parsing accepts
// any (or none), formatting always emits milliseconds (a valid, canonical form).

const FIX_UTC_TIMESTAMP_FMT: &str = "%Y%m%d-%H:%M:%S%.3f";

/// Render a UTC datetime in FIX `UTCTimestamp` form (millisecond precision).
pub(crate) fn format_fix_utc_timestamp(dt: DateTime<Utc>) -> String {
    dt.format(FIX_UTC_TIMESTAMP_FMT).to_string()
}

/// Parse a FIX `UTCTimestamp`, tolerating absent/variable fractional seconds; malformed -> error.
pub(crate) fn parse_fix_utc_timestamp(raw: &str, tag: u32) -> Result<DateTime<Utc>, FieldError> {
    // `%.f` consumes an optional fractional part (any number of digits, or none).
    NaiveDateTime::parse_from_str(raw, "%Y%m%d-%H:%M:%S%.f")
        .map(|ndt| Utc.from_utc_datetime(&ndt))
        .map_err(|_| FieldError::InvalidFormat { tag })
}

// --- Date only (FIX types UTCDATE / LOCALMKTDATE: `YYYYMMDD`) ---

const FIX_DATE_FMT: &str = "%Y%m%d";

/// Render a `NaiveDate` in FIX `YYYYMMDD` form.
pub(crate) fn format_fix_date(d: NaiveDate) -> String {
    d.format(FIX_DATE_FMT).to_string()
}

/// Parse a FIX date (`YYYYMMDD`); a malformed or impossible date is an error for `tag`. `chrono`
/// rejects out-of-range months/days and non-leap Feb 29, so those come back as `InvalidFormat`.
pub(crate) fn parse_fix_date(raw: &str, tag: u32) -> Result<NaiveDate, FieldError> {
    NaiveDate::parse_from_str(raw, FIX_DATE_FMT).map_err(|_| FieldError::InvalidFormat { tag })
}

// --- Time only (FIX type UTCTIMEONLY: `HH:MM:SS[.sss]`) ---
// Same fractional tolerance as UTCTimestamp: parse accepts absent/variable, format emits millis.

/// Render a `NaiveTime` in FIX `UTCTimeOnly` form (millisecond precision).
pub(crate) fn format_fix_time_only(t: NaiveTime) -> String {
    t.format("%H:%M:%S%.3f").to_string()
}

/// Parse a FIX `UTCTimeOnly`, tolerating absent/variable fractional seconds; malformed -> error.
pub(crate) fn parse_fix_time_only(raw: &str, tag: u32) -> Result<NaiveTime, FieldError> {
    NaiveTime::parse_from_str(raw, "%H:%M:%S%.f").map_err(|_| FieldError::InvalidFormat { tag })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    // --- bool -------------------------------------------------------------------------------

    #[test]
    fn bool_uses_fix_y_n() {
        assert_eq!(format_fix_bool(true), "Y");
        assert_eq!(format_fix_bool(false), "N");
        assert!(parse_fix_bool("Y", 141).unwrap());
        assert!(!parse_fix_bool("N", 141).unwrap());
        assert!(matches!(parse_fix_bool("true", 141), Err(FieldError::InvalidFormat { tag: 141 })));
    }

    // --- Decimal ----------------------------------------------------------------------------
    // Classes: typical price, integer-valued, negative (PriceOffset), high-precision (the f64
    // would round), zero, trailing-zero scale; rejects: non-numeric, empty, exponent, malformed.

    #[test]
    fn decimal_roundtrips_typical_price() {
        let d = parse_fix_decimal("93.25", 44).unwrap();
        assert_eq!(d, dec!(93.25));
        assert_eq!(format_fix_decimal(d), "93.25");
    }

    #[test]
    fn decimal_roundtrips_integer_negative_and_zero() {
        assert_eq!(format_fix_decimal(parse_fix_decimal("100", 44).unwrap()), "100");
        assert_eq!(format_fix_decimal(parse_fix_decimal("-0.5", 44).unwrap()), "-0.5");
        assert_eq!(format_fix_decimal(parse_fix_decimal("0", 44).unwrap()), "0");
    }

    #[test]
    fn decimal_is_exact_where_f64_would_round() {
        // 18 significant digits: f32 (the old bug) and even f64 can't hold this exactly.
        let raw = "123456789.123456789";
        let d = parse_fix_decimal(raw, 44).unwrap();
        assert_eq!(format_fix_decimal(d), raw);
    }

    #[test]
    fn decimal_preserves_trailing_zero_scale() {
        // A peer that sends "93.250" round-trips byte-identically (Decimal keeps the scale).
        assert_eq!(format_fix_decimal(parse_fix_decimal("93.250", 44).unwrap()), "93.250");
    }

    #[test]
    fn decimal_rejects_malformed() {
        // `+1.5`, `NaN`, `inf`, `.`: rejected by `is_fix_float`, the same rule as an f64 field.
        for bad in [
            "abc", "", "9.9.9", " 93.25", "1e5", "1E5", "+1.5", "NaN", "inf", ".",
        ] {
            assert!(
                matches!(parse_fix_decimal(bad, 44), Err(FieldError::InvalidFormat { tag: 44 })),
                "expected {bad:?} to be rejected"
            );
        }
    }

    // --- UTC timestamp ----------------------------------------------------------------------

    #[test]
    fn utc_timestamp_roundtrips_millis() {
        let raw = "20260926-14:30:00.000";
        let dt = parse_fix_utc_timestamp(raw, 52).unwrap();
        assert_eq!(format_fix_utc_timestamp(dt), raw);
    }

    #[test]
    fn utc_timestamp_parses_absent_and_variable_fraction() {
        // No fractional part, and microsecond precision, both accepted (FIX allows either).
        let no_frac = parse_fix_utc_timestamp("20260926-14:30:00", 52).unwrap();
        assert_eq!(format_fix_utc_timestamp(no_frac), "20260926-14:30:00.000");
        let micros = parse_fix_utc_timestamp("20260926-14:30:00.522123", 52).unwrap();
        assert_eq!(format_fix_utc_timestamp(micros), "20260926-14:30:00.522");
    }

    #[test]
    fn utc_timestamp_rejects_malformed() {
        assert!(matches!(
            parse_fix_utc_timestamp("nope", 52),
            Err(FieldError::InvalidFormat { tag: 52 })
        ));
    }

    // --- date -------------------------------------------------------------------------------
    // Classes: valid, leap-day valid; rejects: non-leap Feb 29, month/day out of range, wrong
    // separator/length, empty.

    #[test]
    fn date_roundtrips_and_accepts_leap_day() {
        let d = parse_fix_date("20260927", 75).unwrap();
        assert_eq!(format_fix_date(d), "20260927");
        assert_eq!(format_fix_date(parse_fix_date("20240229", 75).unwrap()), "20240229");
    }

    #[test]
    fn date_rejects_impossible_and_malformed() {
        for bad in [
            "20250229",
            "20261301",
            "20260931",
            "2026-09-27",
            "202609",
            "nope",
            "",
        ] {
            assert!(
                matches!(parse_fix_date(bad, 75), Err(FieldError::InvalidFormat { tag: 75 })),
                "expected {bad:?} to be rejected"
            );
        }
    }

    // --- time only --------------------------------------------------------------------------

    #[test]
    fn time_only_roundtrips_and_tolerates_fraction() {
        let t = parse_fix_time_only("14:30:00.000", 273).unwrap();
        assert_eq!(format_fix_time_only(t), "14:30:00.000");
        // absent fractional accepted, canonicalized to .000 on format
        let no_frac = parse_fix_time_only("14:30:00", 273).unwrap();
        assert_eq!(format_fix_time_only(no_frac), "14:30:00.000");
    }

    #[test]
    fn time_only_rejects_impossible_and_malformed() {
        for bad in ["25:00:00", "14:60:00", "14-30-00", "nope", ""] {
            assert!(
                matches!(
                    parse_fix_time_only(bad, 273),
                    Err(FieldError::InvalidFormat { tag: 273 })
                ),
                "expected {bad:?} to be rejected"
            );
        }
    }

    // --- number syntax (is_fix_int / is_fix_float) --------------------------------------------
    // FIX 4.3 Vol. 1 data types: int = optional `-` + digits; float = optional `-` + digits with
    // at most one `.`. Classes, accept: plain, negative, leading zeros, (float) leading/trailing
    // `.`. Reject: empty / sign-only (no digit), leading `+` (Rust's parse accepts it), exponent,
    // NaN/inf spellings (f64's parse accepts them), a second sign or `.`, whitespace, separators.

    #[test]
    fn is_fix_int_accepts_digits_with_optional_minus() {
        for ok in ["0", "5", "-5", "00023", "-0", "4294967296"] {
            assert!(is_fix_int(ok), "expected {ok:?} to be a FIX int");
        }
    }

    #[test]
    fn is_fix_int_rejects_everything_else() {
        for bad in [
            "", "-", "+5", "+", "--5", "5-", "5-3", "1.5", "1e5", " 5", "5 ", "1,000", "abc", "٣",
        ] {
            assert!(!is_fix_int(bad), "expected {bad:?} not to be a FIX int");
        }
    }

    #[test]
    fn is_fix_float_accepts_digits_with_optional_minus_and_one_period() {
        for ok in [
            "5", "-5", "1.5", "-1.5", ".5", "5.", "-.5", "00023.23", "23.0000",
        ] {
            assert!(is_fix_float(ok), "expected {ok:?} to be a FIX float");
        }
    }

    #[test]
    fn is_fix_float_rejects_everything_else() {
        for bad in [
            "", "-", ".", "-.", "+1.5", "+", "1e5", "1E5", "1.5e3", "NaN", "nan", "inf", "-inf",
            "infinity", "1.2.3", "--1", "1-", " 1.5", "1.5 ", "1,5",
        ] {
            assert!(!is_fix_float(bad), "expected {bad:?} not to be a FIX float");
        }
    }

    // --- FromFix / IntoFix: numbers -----------------------------------------------------------
    // The macro wires the syntax check and the parse per type; one representative per class:
    // valid, invalid syntax (caught by the check), valid syntax but out of range for the type
    // (caught by the parse, incl. a minus on an unsigned type). Each error carries the tag.

    #[test]
    fn integers_parse_fix_ints_at_their_range_limits() {
        assert_eq!(u32::from_fix("00034", 34).unwrap(), 34);
        assert_eq!(u32::from_fix("4294967295", 34).unwrap(), u32::MAX);
        assert_eq!(i32::from_fix("-2147483648", 108).unwrap(), i32::MIN);
        assert_eq!(u8::from_fix("255", 1).unwrap(), 255);
        assert_eq!(usize::from_fix("0", 95).unwrap(), 0);
    }

    #[test]
    fn integers_reject_bad_syntax_and_out_of_range_with_the_tag() {
        assert_eq!(u32::from_fix("+5", 34), Err(FieldError::InvalidFormat { tag: 34 }));
        assert_eq!(i32::from_fix("1e3", 108), Err(FieldError::InvalidFormat { tag: 108 }));
        assert_eq!(i64::from_fix("", 7), Err(FieldError::InvalidFormat { tag: 7 }));
        // valid FIX int syntax, but not representable in the Rust type:
        assert_eq!(u32::from_fix("4294967296", 34), Err(FieldError::InvalidFormat { tag: 34 }));
        assert_eq!(i32::from_fix("-2147483649", 108), Err(FieldError::InvalidFormat { tag: 108 }));
        assert_eq!(u8::from_fix("256", 1), Err(FieldError::InvalidFormat { tag: 1 }));
        assert_eq!(u32::from_fix("-1", 34), Err(FieldError::InvalidFormat { tag: 34 }));
        // `-0` is FIX-int syntax, but Rust's unsigned parse rejects any `-`; pinned so a change
        // here is deliberate (a negative SEQNUM/LENGTH is meaningless anyway).
        assert_eq!(u32::from_fix("-0", 34), Err(FieldError::InvalidFormat { tag: 34 }));
    }

    #[test]
    fn floats_parse_fix_floats_and_reject_rust_only_spellings() {
        assert_eq!(f64::from_fix("-1.5", 44).unwrap(), -1.5);
        assert_eq!(f64::from_fix(".5", 44).unwrap(), 0.5);
        assert_eq!(f64::from_fix("5.", 44).unwrap(), 5.0);
        assert_eq!(f32::from_fix("2.25", 44).unwrap(), 2.25);
        // each of these is accepted by Rust's `f64::from_str`:
        for bad in ["+1.5", "1e5", "NaN", "inf", "infinity"] {
            assert_eq!(
                f64::from_fix(bad, 44),
                Err(FieldError::InvalidFormat { tag: 44 }),
                "{bad:?}"
            );
            assert_eq!(
                f32::from_fix(bad, 44),
                Err(FieldError::InvalidFormat { tag: 44 }),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn numbers_write_via_display() {
        assert_eq!(34u32.into_fix(), "34");
        assert_eq!((-5i32).into_fix(), "-5");
        assert_eq!(7usize.into_fix(), "7");
        assert_eq!(1.5f64.into_fix(), "1.5");
        assert_eq!(5.0f64.into_fix(), "5"); // whole float: no trailing `.0`, still a FIX float
    }

    #[test]
    fn finite_floats_never_write_an_exponent() {
        // Why `Display` is safe for floats: Rust never uses scientific notation in `Display`,
        // even at the extremes, so whatever we write, we (and a strict peer) can read back.
        for v in [
            1e21,
            1e-7,
            f64::MAX,
            f64::MIN,
            f64::MIN_POSITIVE,
            0.1 + 0.2,
            -0.0,
        ] {
            let wire = v.into_fix();
            assert!(is_fix_float(&wire), "{v:e} wrote {wire:?}");
            assert_eq!(f64::from_fix(&wire, 44).unwrap(), v, "{v:e} did not round-trip");
        }
    }

    #[test]
    fn non_finite_floats_are_written_unchecked() {
        // Documented contract (IntoFix): the value is the application's responsibility, so a
        // NaN goes out as-is and the peer rejects it. Pinned so a change is a conscious one.
        assert_eq!(f64::NAN.into_fix(), "NaN");
        assert_eq!(f64::INFINITY.into_fix(), "inf");
    }

    // --- FromFix / IntoFix: strings and char ------------------------------------------------

    #[test]
    fn strings_pass_through_unchecked() {
        let owned = String::from("BANZAI");
        assert_eq!("BANZAI".into_fix(), "BANZAI");
        assert_eq!((&owned).into_fix(), "BANZAI");
        assert_eq!(owned.into_fix(), "BANZAI");
        // String fields have no syntax: number-looking or empty text is read as-is.
        assert_eq!(String::from_fix("+5", 58).unwrap(), "+5");
        assert_eq!(String::from_fix("", 58).unwrap(), "");
    }

    #[test]
    fn char_is_exactly_one_character() {
        assert_eq!('1'.into_fix(), "1");
        assert_eq!(char::from_fix("1", 54).unwrap(), '1');
        assert_eq!(char::from_fix("", 54), Err(FieldError::InvalidFormat { tag: 54 }));
        assert_eq!(char::from_fix("12", 54), Err(FieldError::InvalidFormat { tag: 54 }));
    }

    // --- FromFix / IntoFix: the helper-backed types -----------------------------------------
    // The helpers are tested above; these check each trait impl is wired to its helper (FIX
    // spelling out, FIX spelling in, the Rust `Display`/`FromStr` spelling rejected).

    #[test]
    fn bool_traits_use_y_n() {
        assert_eq!(true.into_fix(), "Y");
        assert_eq!(false.into_fix(), "N");
        assert!(bool::from_fix("Y", 43).unwrap());
        assert!(!bool::from_fix("N", 43).unwrap());
        assert_eq!(bool::from_fix("true", 43), Err(FieldError::InvalidFormat { tag: 43 }));
    }

    #[test]
    fn decimal_traits_round_trip() {
        assert_eq!(dec!(93.25).into_fix(), "93.25");
        assert_eq!(Decimal::from_fix("93.25", 44).unwrap(), dec!(93.25));
        // The float-syntax edges an f64 field accepts must be accepted here too.
        assert_eq!(Decimal::from_fix(".5", 44).unwrap(), dec!(0.5));
        assert_eq!(Decimal::from_fix("5.", 44).unwrap(), dec!(5));
        assert_eq!(Decimal::from_fix("-.5", 44).unwrap(), dec!(-0.5));
        assert_eq!(Decimal::from_fix("+93.25", 44), Err(FieldError::InvalidFormat { tag: 44 }));
    }

    #[test]
    fn datetime_traits_use_fix_timestamp_format() {
        let dt = Utc.with_ymd_and_hms(2026, 12, 29, 10, 0, 0).unwrap();
        assert_eq!(dt.into_fix(), "20261229-10:00:00.000");
        assert_eq!(DateTime::<Utc>::from_fix("20261229-10:00:00.000", 52).unwrap(), dt);
        assert_eq!(
            DateTime::<Utc>::from_fix("2026-12-29T10:00:00Z", 52),
            Err(FieldError::InvalidFormat { tag: 52 })
        );
    }

    #[test]
    fn date_and_time_traits_use_fix_formats() {
        let d = NaiveDate::from_ymd_opt(2026, 12, 29).unwrap();
        assert_eq!(d.into_fix(), "20261229");
        assert_eq!(NaiveDate::from_fix("20261229", 75).unwrap(), d);
        assert_eq!(
            NaiveDate::from_fix("2026-12-29", 75),
            Err(FieldError::InvalidFormat { tag: 75 })
        );

        let t = NaiveTime::from_hms_opt(14, 30, 0).unwrap();
        assert_eq!(t.into_fix(), "14:30:00.000");
        assert_eq!(NaiveTime::from_fix("14:30:00", 273).unwrap(), t);
        assert_eq!(
            NaiveTime::from_fix("14-30-00", 273),
            Err(FieldError::InvalidFormat { tag: 273 })
        );
    }
}
