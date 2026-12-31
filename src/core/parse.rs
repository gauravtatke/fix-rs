use crate::convert::FromFix;
use crate::core::dictionary::{DataDictionary, HEADER_ID};
use crate::errors::SessionRejectError;
use crate::session::{SessionId, SessionIdBuilder};
use crate::tags;
use std::collections::VecDeque;

use super::validate::*;
use super::{FieldMap, Message, SOH, SessionResult, StringField};

// Turns a raw wire string into a `Message` (behind `Message::from_str`). Two passes:
// 1. Tokenize: split on SOH, split each "tag=value" chunk, push every field into a VecDeque
//    in wire order (a plain Vec would do for this pass alone, but VecDeque is what the second
//    pass needs — see `from_vec`).
// 2. Structure: `from_vec` walks that queue and sorts fields into header/body/trailer (and
//    nested groups) according to the dictionary.
pub(super) fn parse_str(s: &str, dd: &DataDictionary) -> SessionResult<Message> {
    let mut vdeq: VecDeque<StringField> = VecDeque::with_capacity(16);
    let mut cursor: usize = 0;
    while cursor < s.len() {
        let next_equals_index = s[cursor..].find('=').ok_or_else(|| SessionRejectError::Other {
            msg: "Invalid message, could not parse".to_string(),
        })?;
        let tag_str = &s[cursor..cursor + next_equals_index];
        let tag: u32 = match tag_str.parse::<u32>() {
            Ok(t) => t,
            Err(_) => {
                return Err(SessionRejectError::Other {
                    msg: format!("Invalid tag: {}", tag_str),
                });
            }
        };
        cursor += next_equals_index + 1; // now points at value start
        let value_end_index = if dd.is_data_field(tag) {
            // DATA field: its value is a fixed byte count and may legally contain SOH. FIX
            // requires the length field to immediately precede the data field, so the length
            // is just the previous token — read it from the back of the deque instead of
            // computing/looking up its tag (89 vs tag-1). See
            // session_context/qfj-data-field-parsing.md for why QFJ computes the tag instead.
            let prev = vdeq.back().ok_or_else(|| SessionRejectError::Other {
                msg: format!("Data field {} has no preceding length field", tag),
            })?;
            let n = usize::from_fix(prev.value(), prev.tag())
                .map_err(|_| SessionRejectError::IncorrectDataFormatForValue { tag: prev.tag() })?;
            // A wrong/short/overrunning length could point past the buffer or off a SOH
            // boundary — reject rather than panic on the slice below.
            if cursor + n >= s.len() || s.as_bytes()[cursor + n] != SOH as u8 {
                return Err(SessionRejectError::Other {
                    msg: format!("Invalid data field length for tag {}", tag),
                });
            }
            n
        } else {
            // Non-data field: value runs to the next SOH. Every field, including the last, must
            // be SOH-terminated — without it there's no way to know where the next field starts
            // — so a missing terminator is an invalid message.
            s[cursor..].find(SOH).ok_or_else(|| SessionRejectError::Other {
                msg: format!("Field {} not terminated by SOH", tag),
            })?
        };
        let value_str = &s[cursor..cursor + value_end_index];
        if value_str.is_empty() {
            return Err(SessionRejectError::TagSpecifiedWithoutValue { tag });
        }
        vdeq.push_back(StringField::new(tag, value_str));
        cursor += value_end_index + 1; // skip next SOH
    }
    from_vec(vdeq, dd)
}

// Consumes the flat, wire-ordered queue of fields into a structured `Message`, in the
// only order a FIX message can actually appear on the wire: header, then body, then
// trailer. `v` is shared, mutable state across all three calls — each `parse_*` function
// pops fields off the *front* of the queue for as long as they belong to its section,
// then leaves whatever's left (starting with the first field it doesn't recognize) for
// the next call. That's why they take `&mut VecDeque` rather than returning a remainder.
fn from_vec(mut v: VecDeque<StringField>, dd: &DataDictionary) -> SessionResult<Message> {
    let mut message = Message::new();
    // Too few fields to possibly hold BeginString/BodyLength/MsgType as v[0]/v[1]/v[2] —
    // bail before any indexing below, which would otherwise panic on out-of-bounds access
    // for a short/malformed message instead of rejecting it cleanly.
    if v.len() < 3
        || (
            // validate the first 3 fields and the last one
            v[0].tag() != tags::BEGIN_STRING
                || v[1].tag() != tags::BODY_LENGTH
                || v[2].tag() != tags::MSG_TYPE
                || v[v.len() - 1].tag() != tags::CHECK_SUM
        )
    {
        return Err(SessionRejectError::Other {
            msg: "field 8|9|35 are not correct".to_string(),
        });
    }
    let body_len_field = &v[1];
    let expected_body_len =
        body_len_field.value().parse::<u32>().map_err(|_| SessionRejectError::InvalidBodyLength)?;
    // Body length excludes BeginString(8)/BodyLength(9)/CheckSum(10) — same rule as
    // Message::calc_body_len, just computed over the raw incoming fields instead of an
    // already-built Message's header/body/trailer.
    let actual_body_len: usize = v
        .iter()
        .filter(|sfield| sfield.tag() != 8 && sfield.tag() != 9 && sfield.tag() != 10)
        .map(|sfield| sfield.to_string().len())
        .sum();
    if actual_body_len as u32 != expected_body_len {
        return Err(SessionRejectError::InvalidBodyLength);
    }
    let expected_checksum =
        v[v.len() - 1].value().parse::<u32>().map_err(|_| SessionRejectError::InvalidChecksum)?;
    let actual_total_bytes_sum: u32 = v
        .iter()
        .filter(|sfield| sfield.tag() != 10)
        .flat_map(|sfield| sfield.to_string().into_bytes())
        .map(|b| b as u32)
        .sum();
    let actual_check_sum = actual_total_bytes_sum % 256;
    if actual_check_sum != expected_checksum {
        return Err(SessionRejectError::InvalidChecksum);
    }
    parse_header(&mut v, message.header_mut(), dd)?;
    validate_required_tag_missing(HEADER_ID, message.header(), dd)?;
    parse_body(&mut v, &mut message, dd)?;
    validate_required_tag_missing(&message.get_msg_type().unwrap(), message.body(), dd)?;
    parse_trailer(&mut v, message.trailer_mut(), dd)?;
    // One pass over every field in the fully-built message — header, body, trailer, and
    // every group instance at any nesting depth (FieldMap::iter() already recurses into
    // groups) — checking each field's value against its declared type/enum-values. Kept
    // as a single post-parse sweep rather than interleaved into parse_header/parse_body/
    // parse_group: this way there's exactly one DataDictionary in scope (the true
    // top-level one), so no need to thread a second dictionary reference through group
    // recursion just for these checks.
    validate_field_values(&message, dd)?;
    Ok(message)
}

// Parses one repeating group (e.g. `268=2` NoMDEntries followed by two MDEntry
// instances) starting right after its count field `fld` (268=2) has already been popped
// by the caller. `fld.tag()` is the group's count tag; `fld.value()` is the declared
// number of instances (`declared_count`) — NOT yet verified against how many instances
// actually show up, that's what this function checks.
//
// Every group has its own delimiter tag: the first field of each instance (e.g. tag 269,
// MDEntryType, for NoMDEntries) — seeing that tag again is how we know a new instance
// has started, since groups aren't wrapped in any explicit begin/end marker on the wire.
fn parse_group(
    v: &mut VecDeque<StringField>,
    msg_type: &str,
    fld: &StringField,
    fmap: &mut FieldMap,
    dd: &DataDictionary,
) -> SessionResult<()> {
    let rg = dd
        .get_msg_group(msg_type, fld.tag())
        .ok_or_else(|| SessionRejectError::TagNotDefinedForMsgType { tag: fld.tag() })?;
    // Groups can nest (a group whose instances themselves contain a group), so each group
    // gets its own little DataDictionary scoped to just its own fields/sub-groups.
    let rg_dd = rg.data_dictionary();
    // The dictionary-declared field order *within one instance* of this group — used both
    // to enforce "fields inside a group instance must appear in declared order" below, and
    // (passed to `set_group`, which sets it on every instance) to sort each instance back into
    // that order on output.
    let field_order = rg_dd.get_ordered_fields();
    let group_count_tag = fld.tag();
    let declared_count = match u32::from_fix(fld.value(), group_count_tag) {
        Ok(c) => c,
        Err(_) => {
            return Err(SessionRejectError::IncorrectDataFormatForValue {
                tag: group_count_tag,
            });
        }
    };
    let delimiter = rg.delimiter();
    // Pre-allocates `declared_count` empty FieldMap slots up front, each already carrying
    // `field_order`; the loop below fills them in by index as instances are recognized on the
    // wire.
    let group = fmap.set_group(fld.tag(), declared_count, &field_order);
    // `actual_count`: number of group instances started so far, bumped each time the
    // delimiter tag reappears. `0` means "no instance started yet" — a real, in-range
    // usize value, since this counts instances rather than indexing into `group[..]`
    // directly (indexing uses `actual_count - 1`, only reached after the `actual_count
    // == 0` guards below have already ruled out "no instance yet").
    let mut actual_count: usize = 0;
    // `previous_offset`: 1-based rank (declared `field_order` position + 1) of the last
    // field seen *within the current instance*; reset to `0` (nothing seen yet) each time
    // a new instance starts. The `+1` shift means a real rank can never collide with the
    // "nothing seen yet" value, so plain `usize` works here without needing `Option`.
    // Used to detect a field appearing out of its declared order inside one instance.
    let mut previous_offset: usize = 0;
    // Consume fields off the shared queue one at a time. This loop doesn't know in advance
    // how many fields belong to the group overall (only how many *instances* are
    // declared) — it keeps going until it pops a field that isn't part of this group at
    // all, at which point it must push that field back (see the final `else` below) so
    // whichever caller invoked us (parse_header/parse_body/an outer parse_group) can
    // process it instead.
    while let Some(next_field) = v.pop_front() {
        if next_field.tag() == delimiter {
            // Start of a new instance.
            actual_count += 1;
            if actual_count > declared_count as usize {
                // We've seen more instances than the count field declared.
                // incorrect NumInGroups
                return Err(SessionRejectError::IncorrectNumInGroupCountForRepeatingGroup {
                    tag: group_count_tag,
                });
            }
            // resetting previous offset
            previous_offset = 0;
            let group_instance = &mut group[actual_count - 1];
            if rg_dd.is_msg_group(msg_type, next_field.tag()) {
                // The delimiter field itself starts a nested group (rare, but structurally
                // possible) — recurse into it instead of just storing it as a plain field.
                parse_group(v, msg_type, &next_field, group_instance, rg_dd)?;
            } else {
                group_instance.insert_field(next_field);
            }
        } else if rg_dd.is_msg_group(msg_type, next_field.tag()) {
            // A nested group's count field, appearing partway through the current instance.
            if actual_count == 0 {
                // delimiter not found but other tag is encountered
                return Err(SessionRejectError::RequiredTagMissing { tag: delimiter });
            }
            let group_instance = &mut group[actual_count - 1];
            parse_group(v, msg_type, &next_field, group_instance, rg_dd)?;
        } else if rg_dd.is_msg_field(msg_type, next_field.tag()) {
            // An ordinary (non-delimiter, non-group) field belonging to the current instance.
            // Deliberately not calling validate_tag_for_msgtype here (or in the delimiter/
            // nested-group branches above): this `else if` condition already *is* that
            // check — `rg_dd.is_msg_field(...)` just evaluated to true to reach this
            // branch, so re-validating membership here would only ever hit the Ok(())
            // path; the tag_not_defined_for_msg/undefined_tag_err branches are provably
            // unreachable. Same reasoning covers the delimiter branch above: the
            // delimiter tag is always the group's own first declared field (that's how
            // `rg.delimiter()` is derived from the XML), so it's unconditionally a member
            // too. The one place a field genuinely hasn't been validated yet by anything
            // is the final `else` below — and that's exactly why it doesn't try to
            // validate it itself, just hands it back to the caller (parse_header/
            // parse_body/an outer parse_group) to check in its own context instead.
            if actual_count == 0 {
                // means first field not found i.e. delimiter
                return Err(SessionRejectError::RequiredTagMissing { tag: delimiter });
            }
            // verify the order of fields, 1-based rank
            let offset = field_order.iter().position(|f| *f == next_field.tag()).unwrap() + 1;
            if offset < previous_offset {
                // in groups, fields have an order. if a next_field (under-process) ranks is less than last offset
                // means the field is out of order. for e.g. if the order [W, Z] and we have already gotten
                // Z (previous_offset = 2), and then we get W whose offset/rank is 1 in order then its out of order
                return Err(SessionRejectError::RepeatingGroupsOutOfOrder {
                    tag: next_field.tag(),
                });
            }
            let group_instance = &mut group[actual_count - 1];
            group_instance.insert_field(next_field);
            previous_offset = offset;
        } else {
            // This field belongs to whatever comes after the group (the rest of the body, or
            // the trailer) — not part of this group at all. Put it back and stop; the caller
            // that invoked parse_group resumes consuming the queue from here.
            // its not a group field, push back and come out
            v.push_front(next_field);
            break;
        }
    }
    // Now that we've stopped (either the queue ran dry, or we hit a non-group field),
    // confirm the number of instances we actually built matches what was declared —
    // catches a declared count that's too *high* (too-low was already caught above).
    if actual_count != declared_count as usize {
        // means actual repeating groups are less then declared count
        return Err(SessionRejectError::IncorrectNumInGroupCountForRepeatingGroup {
            tag: group_count_tag,
        });
    }
    // at here, the group's parsing is complete, check if any required tag is missing for each instance
    for count in 0..declared_count as usize {
        let group_instance = &group[count];
        validate_required_tag_missing(msg_type, group_instance, rg_dd)?
    }
    Ok(())
}

// Consumes header fields from the front of the queue until it sees the first field that
// *isn't* a header field, at which point it pushes that field back (see `from_vec`'s
// comment on this hand-off pattern) and returns — leaving the rest of the queue for
// `parse_body`.
fn parse_header(
    v: &mut VecDeque<StringField>,
    header: &mut FieldMap,
    dd: &DataDictionary,
) -> SessionResult<()> {
    // Spec rule: BeginString(8), BodyLength(9), MsgType(35) must be the literal first three
    // fields of every message, in this order — already checked in from_vec (which also
    // needs it to safely index into the first-three/last fields for body-length/checksum
    // verification, so it runs before this function is even called).
    while let Some(fld) = v.pop_front() {
        if !dd.is_header_field(fld.tag()) {
            // start of body
            v.push_front(fld);
            return Ok(());
        } else if dd.is_msg_group(HEADER_ID, fld.tag()) {
            // The header's own repeating group (NoHops) — HEADER_ID is used here as the
            // "message type" so parse_group can look group info up in the header's own section
            // of the dictionary rather than a real message type's.
            validate_tag_for_duplicacy(fld.tag(), header)?;
            parse_group(v, HEADER_ID, &fld, header, dd)?;
        } else {
            validate_tag_for_duplicacy(fld.tag(), header)?;
            header.insert_field(fld);
        }
    }
    Ok(())
}

// Consumes body fields (and body-level repeating groups) until it sees the first
// trailer field, then pushes that field back and returns — same hand-off pattern as
// parse_header, this time at the body/trailer boundary.
fn parse_body(
    v: &mut VecDeque<StringField>,
    msg: &mut Message,
    dd: &DataDictionary,
) -> SessionResult<()> {
    // MsgType (35) was already parsed into the header by parse_header; read it back out to
    // know which message-type-specific dictionary rules apply to everything below.
    let msg_type = match msg.get_msg_type() {
        Ok(s) => s,
        Err(_) => return Err(SessionRejectError::RequiredTagMissing { tag: 35 }),
    };
    // first check for a valid msgtype
    validate_known_msg_type(&msg_type, dd)?;
    while let Some(fld) = v.pop_front() {
        validate_body_field(fld.tag(), dd)?;
        if dd.is_trailer_field(fld.tag()) {
            // Normal, expected end-of-body signal: hand the trailer field back to parse_trailer.
            v.push_front(fld);
            return Ok(());
        }
        if dd.is_msg_group(msg_type.as_str(), fld.tag()) {
            validate_tag_for_duplicacy(fld.tag(), msg.body())?;
            parse_group(v, &msg_type, &fld, msg.body_mut(), dd)?;
        } else {
            validate_tag_for_msgtype(fld.tag(), &msg_type, dd)?;
            validate_tag_for_duplicacy(fld.tag(), msg.body())?;
            msg.body_mut().insert_field(fld);
        }
    }
    Ok(())
}

// Consumes everything left in the queue as trailer fields. Unlike parse_header/
// parse_body, there's no "next section" to hand off to — the trailer is always last —
// so any field here that *isn't* a trailer field is simply invalid, not a hand-off
// signal.
fn parse_trailer(
    v: &mut VecDeque<StringField>,
    trailer: &mut FieldMap,
    dd: &DataDictionary,
) -> SessionResult<()> {
    while let Some(fld) = v.pop_front() {
        validate_trailer_field(fld.tag(), dd)?;
        validate_tag_for_duplicacy(fld.tag(), trailer)?;
        trailer.insert_field(fld);
    }
    Ok(())
}

// --- Raw wire-string helpers ----------------------------------------------------------------
// Read the raw string *before* any parse, with no dictionary and no validation: the transport
// uses them to route a message to its session (which picks the dictionary `parse_str` needs),
// to peek at MsgSeqNum, and to log. Lenient by design (`Option`, no reject reasons), unlike
// `parse_str` above.

// Pulls a single field's value straight out of the raw wire string, without doing a full
// parse — used by the `*_from_raw` helpers below to identify which session a raw
// message belongs to *before* we know which DataDictionary (and therefore which
// `Message::from_str`) to parse it with.
//
// Searching for a bare "9=" would false-match the "9" inside "49=..." or "109=...", so
// every tag except 8 is searched for as SOH + tag + "=" to guarantee we're matching a
// tag boundary, not a substring of some other tag/value. Tag 8 (BeginString) is exempt
// because it is always the literal first bytes of the message, with no leading SOH to
// require.
fn extract_field_value<'a>(tag: &str, s: &'a str) -> Option<&'a str> {
    let pat_prefix = match tag {
        "8" => "",
        _ => std::str::from_utf8(&[SOH as u8]).unwrap(),
    };
    let pat = format!("{}{}=", pat_prefix, tag);
    if let Some(indx) = s.find(pat.as_str()) {
        let field_start_pos = indx + pat_prefix.len();
        // ignore the first SOH prefix, if any, and start from tag
        let end_pos = s[field_start_pos..].find(SOH).unwrap();
        let start_pos = s[field_start_pos..].find('=').unwrap();
        return Some(&s[field_start_pos + start_pos + 1..field_start_pos + end_pos]);
    }
    None
}

pub(crate) fn reverse_session_id_from_raw(s: &str) -> SessionId {
    // sender values from message is put into target & vice-versa
    let begin_str = extract_field_value("8", s).unwrap();
    let sender_comp = extract_field_value("56", s).unwrap(); // incoming target
    let target_comp = extract_field_value("49", s).unwrap(); // incoming sender
    SessionIdBuilder::new(begin_str, sender_comp, target_comp)
        .sender_sub_id(extract_field_value("57", s))
        .sender_location_id(extract_field_value("143", s))
        .target_sub_id(extract_field_value("50", s))
        .target_location_id(extract_field_value("142", s))
        .build()
}

// Pulls MsgSeqNum(34) straight out of the raw wire string, without a full parse.
// A raw wire string made readable for logs: SOH (0x01) delimiters shown as `|`.
// Shared by the inbound (transport) and outbound (session) message logs so both
// directions print the same way.
pub(crate) fn wire_display(raw: &str) -> String {
    raw.replace('\x01', "|")
}

// Used to fill a Reject's RefSeqNum(45) when parsing failed (so no `Message`
// exists) — returns `None` if the tag is absent (e.g. a message too malformed to
// contain it). Uses extract_field_value, like reverse_session_id_from_raw.
pub(crate) fn seq_num_from_raw(s: &str) -> Option<&str> {
    extract_field_value("34", s)
}
