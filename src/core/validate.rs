use crate::convert::{is_fix_float, is_fix_int};
use crate::core::dictionary::{DataDictionary, FixType};
use crate::errors::SessionRejectError;

use super::{FieldMap, Message, SessionResult, StringField};

// Post-parse sweep over every field in the message — header, body, trailer, and every group
// instance at any depth (FieldMap::iter recurses) — running two per-value checks on each:
// its value parses as the tag's declared type, and (if the tag is an enum) its value is in
// the allowed set. Emits IncorrectDataFormatForValue / ValueOutOfRange.
pub(super) fn validate_field_values(message: &Message, dd: &DataDictionary) -> SessionResult<()> {
    for field in message
        .header()
        .iter()
        .into_iter()
        .chain(message.body().iter())
        .chain(message.trailer().iter())
    {
        validate_tag_value_for_type(field.tag(), field.value(), dd)?;
        validate_tag_for_value_range(field.tag(), field.value(), dd)?;
    }
    Ok(())
}

// Is `tag` allowed to appear in a message of type `msg_type`? Ok if it's one of that message
// type's declared fields. Otherwise distinguishes "known tag, just not for this message type"
// (TagNotDefinedForMsgType, 373=2 — the field_type lookup succeeds) from "not a tag the
// dictionary knows at all" (InvalidTag, 373=0). The latter uses InvalidTag rather than the
// near-synonymous UndefinedTag (373=3) to match FIX 4.3 Vol 2 §14a, which prescribes reason 0
// ("Invalid tag number") for a tag not defined in the specification; see the UndefinedTag
// variant's note in fix_errors.rs.
pub(super) fn validate_tag_for_msgtype(
    tag: u32,
    msg_type: &str,
    dd: &DataDictionary,
) -> SessionResult<()> {
    if dd.is_msg_field(msg_type, tag) {
        return Ok(());
    } else if dd.get_field_type(tag).is_some() {
        // this field exist, since the field_type is defined. But may be not for this message type
        return Err(SessionRejectError::TagNotDefinedForMsgType { tag });
    }
    Err(SessionRejectError::InvalidTag { tag })
}

// Is the value of MsgType(35) a message type the dictionary defines? -> InvalidMessageType
// (373=11). Delegates to the dictionary's own membership predicate so the "what counts as a
// valid message type" knowledge lives in one place. Runs early in parse_body, before the
// body-field loop, so an unknown type isn't first mislabelled as TagNotDefinedForMsgType.
pub(super) fn validate_known_msg_type(msg_type: &str, dd: &DataDictionary) -> SessionResult<()> {
    if dd.is_valid_msg_type(msg_type) {
        Ok(())
    } else {
        Err(SessionRejectError::InvalidMessageType)
    }
}

// Rejects a non-group tag that already appears in this section -> TagAppearsMoreThanOnce
// (373=13). Must run *before* the field is inserted: FieldMap stores flat fields in an
// IndexMap, whose `insert` silently overwrites a duplicate, so a duplicate can only be caught
// at insert time — a post-parse sweep (unlike validate_field_values) would already see the
// collapsed single entry. Only called from the header/body top-level loops, not inside a group
// instance, where a repeating delimiter tag is expected and handled by parse_group.
pub(super) fn validate_tag_for_duplicacy(tag: u32, field_map: &FieldMap) -> SessionResult<()> {
    // A repeating-group count tag also lands in `fields` (set_group calls set_field), so this
    // one check covers both plain fields and a duplicated group count tag — no separate
    // `field_map.group` lookup needed.
    if field_map.has_field(tag) {
        return Err(SessionRejectError::TagAppearsMoreThanOnce { tag });
    }
    Ok(())
}

// A header field appearing after the body has started is an ordering violation -> the body has
// already consumed every header field in parse_header, so this is not a hand-off signal (that's
// the trailer case) but a genuine out-of-order field. -> TagSpecifiedOutOfOrder (373=14).
pub(super) fn validate_body_field(tag: u32, dd: &DataDictionary) -> SessionResult<()> {
    if dd.is_header_field(tag) {
        return Err(SessionRejectError::TagSpecifiedOutOfOrder { tag });
    }
    Ok(())
}

// The trailer is the last section, so any field here that isn't a declared trailer field is
// out of order (there's no next section to hand it off to). -> TagSpecifiedOutOfOrder (373=14).
pub(super) fn validate_trailer_field(tag: u32, dd: &DataDictionary) -> SessionResult<()> {
    if !dd.is_trailer_field(tag) {
        return Err(SessionRejectError::TagSpecifiedOutOfOrder { tag });
    }
    Ok(())
}

// Enum-membership check: if `tag` declares a set of allowed values in the dictionary, is
// `value` one of them? -> ValueOutOfRange on a miss. Tags with no declared value set are
// unconstrained (any value is Ok). A MultipleValueString value is one or more codes separated
// by single spaces (`18=2 9 C`): each part must be allowed, so an empty part (double, leading or
// trailing space) is a miss. QFJ `DataDictionary.isFieldValue` does the same, except Java's
// `split` drops trailing empty parts, so QFJ accepts a trailing space; we don't.
pub(super) fn validate_tag_for_value_range(
    tag: u32,
    value: &String,
    dd: &DataDictionary,
) -> SessionResult<()> {
    match dd.get_field_values(tag) {
        Some(value_set) => {
            if matches!(dd.get_field_type(tag), Some(FixType::MultipleValueString)) {
                if value.split(' ').all(|v| value_set.contains(v)) {
                    return Ok(());
                }
                return Err(SessionRejectError::ValueOutOfRange { tag });
            } else if value_set.contains(value) {
                return Ok(());
            }
            Err(SessionRejectError::ValueOutOfRange { tag })
        }
        None => Ok(()),
    }
}

// Type-format check: does `value` parse as the tag's declared FIX data type? Numeric families
// must parse as i64/f64, Char must be a single char, Boolean must be exactly "Y"/"N"; the
// string-shaped categories are accepted as-is (their sub-grammars aren't validated here).
// -> IncorrectDataFormatForValue on a bad parse.
pub(super) fn validate_tag_value_for_type(
    tag: u32,
    value: &String,
    dd: &DataDictionary,
) -> SessionResult<()> {
    match dd.get_field_type(tag) {
        Some(fix_type) => {
            // Grouped by which Rust primitive the FIX spec's "Data Types" section (Vol 1)
            // says each category is built from, not by FIX category name — several
            // categories share the same underlying parse rule.
            let parsed_correctly = match fix_type {
                // "int field (see definition of int above)" for all four of these.
                FixType::Int
                | FixType::Length
                | FixType::NumInGroup
                | FixType::Seqnum
                | FixType::Tagnum
                | FixType::DayOfMonth => is_fix_int(value.as_str()) && value.parse::<i64>().is_ok(),
                // "float field (see definition of float above)" for all five of these.
                // f64, not f32: spec requires accommodating up to 15 significant digits,
                // which f32 (~7 significant decimal digits) can't reliably hold.
                FixType::Float
                | FixType::Amt
                | FixType::Percentage
                | FixType::Price
                | FixType::PriceOffset
                | FixType::Qty => is_fix_float(value.as_str()),
                FixType::Char => value.chars().count() == 1,
                // Boolean is a char restricted to exactly 'Y'/'N' per the spec — not
                // Rust's bool parsing, which accepts "true"/"false", neither valid here.
                FixType::Boolean => value == "Y" || value == "N",
                // String-shaped categories (each has its own date/ISO-code sub-grammar,
                // e.g. UtcTimestamp's YYYYMMDD-HH:MM:SS[.sss]) — not validated here, out
                // of scope for this pass per TASKS.md's "numeric/Boolean, etc." wording.
                FixType::Data
                | FixType::Str
                | FixType::Country
                | FixType::Currency
                | FixType::Exchange
                | FixType::LocalMktDate
                | FixType::MonthYear
                | FixType::MultipleValueString
                | FixType::UtcDate
                | FixType::UtcTimeOnly
                | FixType::UtcTimestamp
                | FixType::Unknown => true,
            };
            if parsed_correctly {
                Ok(())
            } else {
                Err(SessionRejectError::IncorrectDataFormatForValue { tag })
            }
        }
        // Same as the earlier tag-membership check: by the time this runs, the tag's
        // membership has already been validated upstream, so get_field_type returning
        // None here shouldn't actually be reachable in practice.
        None => Err(SessionRejectError::UndefinedTag { tag }),
    }
}

// Are all of `msg_type`'s required tags present in `field_map`? -> RequiredTagMissing on the
// first gap. Called once per section against the relevant "message type" key: the real msg
// type for the body, HEADER_ID for the header, and the group's own type for each group
// instance (so it doubles as the per-instance required-field check inside parse_group).
pub(super) fn validate_required_tag_missing(
    msg_type: &str,
    field_map: &FieldMap,
    dd: &DataDictionary,
) -> SessionResult<()> {
    let required_fields = dd.get_msg_required_field(msg_type);
    match required_fields {
        Some(req_fields) => {
            let current_fields: Vec<u32> =
                field_map.iter().into_iter().map(|s: &StringField| s.tag()).collect();
            for f in req_fields.iter() {
                if !current_fields.contains(f) {
                    return Err(SessionRejectError::RequiredTagMissing { tag: *f });
                }
            }
            Ok(())
        }
        None => Ok(()),
    }
}
