//! Parsing (`parse.rs`): structure, round trips, BodyLength / CheckSum framing, DATA fields
//! with embedded SOH, group counts; and the raw wire-string helpers.

use super::*;

#[test]
fn msg_test_simple_no_group() {
    let msg = Message::from_str(&soh_replaced_str(MSG_STR), &DD);
    assert!(msg.is_ok());
    let msg = msg.unwrap();
    assert_eq!(msg.get_msg_type().unwrap(), "A");
    assert_eq!(msg.get_header_field::<String>(8).unwrap(), "FIX.4.3");
}

#[test]
fn msg_test_with_header_group() {
    // header having a group, verify that its parsed
    // header with NoHops repeating group
    let msg_with_header: &str = "8=FIX.4.3|9=124|35=A|34=0|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|627=1|628=hopcompid|629=20221006-08:43:36.522|630=0|98=0|108=30|10=244|";
    let msg = Message::from_str(&soh_replaced_str(msg_with_header), &DD);
    assert!(msg.is_ok());
    let msg = msg.unwrap();
    assert!(msg.header().get_group(627).is_some());
    let header_group = msg.header().get_group(627).unwrap();
    assert_eq!(header_group.delim(), 628);
    assert_eq!(header_group.size(), 1);
    assert_eq!(header_group[0].get_field::<String>(628).unwrap(), "hopcompid");
    assert_eq!(header_group[0].get_field::<String>(629).unwrap(), "20221006-08:43:36.522");
    assert_eq!(header_group[0].get_field::<u32>(630).unwrap(), 0);
}

#[test]
fn msg_test_with_body_group() {
    // message body having groups
    let msg_body_with_repeating_group = "8=FIX.4.4|9=134|35=W|34=2|49=GEMINI|52=20180425-17:51:40.787|56=TRADEBOTMD002|55=BTCUSD|262=2|268=2|269=0|270=8490.07|271=10|269=1|270=8519.57|271=20|10=013|";
    let msg = Message::from_str(&soh_replaced_str(msg_body_with_repeating_group), &DD);
    assert!(msg.is_ok());
    let msg = msg.unwrap();
    assert_eq!(msg.get_msg_type().unwrap(), "W");
    assert!(msg.body().get_group(268).is_some());
    let md_entries_grp = msg.body().get_group(268).unwrap();
    assert_eq!(md_entries_grp.delim(), 269);
    assert_eq!(md_entries_grp.size(), 2);
    assert_eq!(md_entries_grp[0].get_field::<u32>(269).unwrap(), 0);
    assert_eq!(md_entries_grp[0].get_field::<f32>(270).unwrap(), 8490.07);
    assert_eq!(md_entries_grp[0].get_field::<u32>(271).unwrap(), 10);

    assert_eq!(md_entries_grp[1].get_field::<u32>(269).unwrap(), 1);
    assert_eq!(md_entries_grp[1].get_field::<f32>(270).unwrap(), 8519.57);
    assert_eq!(md_entries_grp[1].get_field::<u32>(271).unwrap(), 20);
}

#[test]
fn msg_test_with_group_and_subgroups() {
    // body having repeating groups having subgroups
    let new_order_list = "8=FIX.4.4|9=231|35=E|34=2|49=GEMINI|52=20180425-17:51:40.787|56=TRADEBOTMD002|66=list_id|394=1|68=2|73=2|11=ClientOrderId1|67=1|78=2|79=AllocAct11|80=10|79=AllocAct12|80=20|55=AAPL|54=1|11=ClientOrderId2|67=2|78=1|79=AllocAct21|80=30|55=MSFT|54=1|10=132|";
    let msg = Message::from_str(&soh_replaced_str(new_order_list), &DD);
    assert!(msg.is_ok());
    let msg = msg.unwrap();
    assert_eq!(msg.get_msg_type().unwrap(), "E");
    assert!(msg.body().get_group(73).is_some());
    let no_orders_grp = msg.body().get_group(73).unwrap();
    assert_eq!(no_orders_grp.delim(), 11);
    assert_eq!(no_orders_grp.size(), 2);
    assert_eq!(no_orders_grp[0].get_field::<String>(11).unwrap(), "ClientOrderId1");
    assert_eq!(no_orders_grp[0].get_field::<u32>(67).unwrap(), 1);

    let no_alloc_subgrp = no_orders_grp[0].get_group(78);
    assert!(no_alloc_subgrp.is_some());
    let no_alloc_subgrp = no_alloc_subgrp.unwrap();
    assert_eq!(no_alloc_subgrp.size(), 2);
    assert_eq!(no_alloc_subgrp[0].get_field::<String>(79).unwrap(), "AllocAct11");
    assert_eq!(no_alloc_subgrp[0].get_field::<u32>(80).unwrap(), 10);

    assert_eq!(no_alloc_subgrp[1].get_field::<String>(79).unwrap(), "AllocAct12");
    assert_eq!(no_alloc_subgrp[1].get_field::<u32>(80).unwrap(), 20);

    assert_eq!(no_orders_grp[1].get_field::<String>(11).unwrap(), "ClientOrderId2");
    assert_eq!(no_orders_grp[1].get_field::<u32>(67).unwrap(), 2);

    let no_alloc_subgrp2 = no_orders_grp[1].get_group(78);
    assert!(no_alloc_subgrp2.is_some());
    let no_alloc_subgrp2 = no_alloc_subgrp2.unwrap();
    assert_eq!(no_alloc_subgrp2.size(), 1);
    assert_eq!(no_alloc_subgrp2[0].get_field::<String>(79).unwrap(), "AllocAct21");
    assert_eq!(no_alloc_subgrp2[0].get_field::<u32>(80).unwrap(), 30);
}

fn assert_round_trip(fixture: &str) {
    // wire format always ends with an SOH-terminated checksum field; a couple of the
    // fixtures above omit the trailing delimiter, so normalize before comparing.
    let mut expected = soh_replaced_str(fixture);
    if !expected.ends_with(SOH) {
        expected.push(SOH);
    }
    let msg = Message::from_str(&expected, &DD);
    assert!(msg.is_ok());
    assert_eq!(msg.unwrap().to_string(), expected);
}

#[test]
fn msg_test_round_trip_no_group() {
    assert_round_trip(MSG_STR);
}

#[test]
fn msg_test_round_trip_header_group() {
    assert_round_trip(
        "8=FIX.4.3|9=124|35=A|34=0|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|627=1|628=hopcompid|629=20221006-08:43:36.522|630=0|98=0|108=30|10=244|",
    );
}

#[test]
fn msg_test_round_trip_body_group() {
    assert_round_trip(
        "8=FIX.4.4|9=134|35=W|34=2|49=GEMINI|52=20180425-17:51:40.787|56=TRADEBOTMD002|55=BTCUSD|262=2|268=2|269=0|270=8490.07|271=10|269=1|270=8519.57|271=20|10=013|",
    );
}

#[test]
fn msg_test_round_trip_group_and_subgroups() {
    assert_round_trip(
        "8=FIX.4.4|9=231|35=E|34=2|49=GEMINI|52=20180425-17:51:40.787|56=TRADEBOTMD002|66=list_id|394=1|68=2|73=2|11=ClientOrderId1|67=1|78=2|79=AllocAct11|80=10|79=AllocAct12|80=20|55=AAPL|54=1|11=ClientOrderId2|67=2|78=1|79=AllocAct21|80=30|55=MSFT|54=1|10=132",
    );
}

#[test]
fn msg_test_trailer_with_more_fields() {
    // trailer having all of the trailer's declared fields (SignatureLength,
    // Signature, CheckSum), not just the mandatory CheckSum, and verifying they're
    // all parsed into the trailer correctly.
    let test_request = "8=FIX.4.3|9=97|35=1|34=1|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|112=TESTID1|93=15|89=abc123signature|10=000|";
    let msg = Message::from_str(&soh_replaced_str(test_request), &DD);
    assert!(msg.is_ok());
    let msg = msg.unwrap();
    assert_eq!(msg.get_trailer_field::<u32>(93).unwrap(), 15);
    assert_eq!(msg.get_trailer_field::<String>(89).unwrap(), "abc123signature");
    assert_eq!(msg.get_trailer_field::<String>(10).unwrap(), "000");
}

#[test]
fn msg_test_invalid_checksum() {
    // Same Logon fixture as MSG_STR, with the checksum's last digit flipped
    // (004 -> 005) — body length (9=72) is still correct, so this should be caught
    // specifically by the checksum comparison, not the body-length one.
    let logon = "8=FIX.4.3|9=72|35=A|34=0|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|98=0|108=30|10=005|";
    let msg = Message::from_str(&soh_replaced_str(logon), &DD);
    assert!(msg.is_err());
    assert_matches!(msg.unwrap_err(), SessionRejectError::InvalidChecksum);
}

#[test]
fn msg_test_invalid_body_length() {
    // Same Logon fixture, with the body length's last digit flipped (72 -> 73).
    // Body length is checked before checksum in from_vec, so this is caught first
    // even though the checksum field itself is left correct for the original body.
    let logon = "8=FIX.4.3|9=73|35=A|34=0|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|98=0|108=30|10=004|";
    let msg = Message::from_str(&soh_replaced_str(logon), &DD);
    assert!(msg.is_err());
    assert_matches!(msg.unwrap_err(), SessionRejectError::InvalidBodyLength);
}

#[test]
fn msg_test_tag_specified_without_value() {
    // Audit gap: TagSpecifiedWithoutValue (373=4). HeartBtInt(108) with an empty value. The
    // tokenizer in from_str catches this before from_vec, so BodyLength/CheckSum are irrelevant.
    let logon =
        "8=FIX.4.3|9=60|35=A|34=1|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|108=|10=000|";
    let msg = Message::from_str(&soh_replaced_str(logon), &DD);
    assert!(msg.is_err());
    assert_matches!(msg.unwrap_err(), SessionRejectError::TagSpecifiedWithoutValue { tag: 108 });
}

// --- SOH-in-data (task 1.6) -------------------------------------------------------------
// A DATA-typed field's value is read by byte count from its length field, so it may legally
// contain SOH. Fixtures are built via the message builder so BodyLength(9)/CheckSum(10) are
// computed over the real bytes (embedded SOH included) — hand-writing them would be error
// prone. Positive cases assert the exact round-tripped value; negative cases assert the
// parser *rejects rather than panics* (the exact reject reason is still open, so they check
// `is_err()` and note the expected reason in a comment — tighten to assert_matches once settled).

// Build a Logon(35=A) carrying an optional body data field `data_tag` (+ its length field
// `len_tag`), with all required Logon/header fields present. `len` is what the length field
// announces — pass the true byte length for a well-formed message, or a wrong value to force
// a rejection. `include_len = false` omits the length field entirely.
fn logon_with_data_field(
    len_tag: u32,
    data_tag: u32,
    data: &str,
    len: usize,
    include_len: bool,
) -> String {
    let mut msg = Message::new();
    msg.set_header_field(8, "FIX.4.3");
    msg.set_header_field(35, "A");
    msg.set_header_field(34, "1");
    msg.set_header_field(49, "BANZAI");
    msg.set_header_field(52, "20221006-08:43:36.522");
    msg.set_header_field(56, "FIXIMULATOR");
    msg.set_body_field(98, "0");
    msg.set_body_field(108, "30");
    if include_len {
        // length must precede the data field on the wire (insertion order is preserved)
        msg.set_body_field(len_tag, len);
    }
    msg.set_body_field(data_tag, data);
    msg.set_body_len();
    msg.set_checksum();
    msg.to_string()
}

#[test]
fn msg_test_soh_in_data_field() {
    // Core positive: RawData(96) whose value contains an SOH. RawDataLength(95) announces the
    // byte count, so the tokenizer must read exactly that many bytes rather than splitting on
    // the embedded SOH. The parsed value must equal the original, SOH and all.
    let raw = format!("user{}pass", SOH); // 9 bytes incl. the embedded SOH
    let wire = logon_with_data_field(95, 96, &raw, raw.len(), true);
    let msg = Message::from_str(&wire, &DD).expect("data field with embedded SOH should parse");
    assert_eq!(msg.get_body_field::<String>(96).unwrap(), raw);
}

#[test]
fn msg_test_soh_in_data_field_signature_special_case() {
    // Signature(89) is the one field whose length is NOT tag-1: it lives in SignatureLength(93).
    // Signature is a trailer field, so this also exercises the data path in the trailer.
    let sig = format!("sig{}bytes", SOH);
    let mut msg = Message::new();
    msg.set_header_field(8, "FIX.4.3");
    msg.set_header_field(35, "A");
    msg.set_header_field(34, "1");
    msg.set_header_field(49, "BANZAI");
    msg.set_header_field(52, "20221006-08:43:36.522");
    msg.set_header_field(56, "FIXIMULATOR");
    msg.set_body_field(98, "0");
    msg.set_body_field(108, "30");
    msg.set_trailer_field(93, sig.len()); // SignatureLength precedes Signature
    msg.set_trailer_field(89, &sig);
    msg.set_body_len();
    msg.set_checksum();
    let parsed = Message::from_str(&msg.to_string(), &DD)
        .expect("Signature(89) with embedded SOH should parse via SignatureLength(93)");
    assert_eq!(parsed.get_trailer_field::<String>(89).unwrap(), sig);
}

#[test]
fn msg_test_data_field_missing_length_rejected() {
    // Negative: RawData(96) present but RawDataLength(95) absent — the tokenizer can't know how
    // many bytes to read, so it must reject rather than guess/mis-read.
    // (Current impl -> SessionRejectError::Other.)
    let wire = logon_with_data_field(95, 96, "abc", 3, false);
    assert!(Message::from_str(&wire, &DD).is_err(), "data field without its length must reject");
}

#[test]
fn msg_test_data_field_length_too_short_rejected() {
    // Negative: declared length is shorter than the value, so the byte after the value isn't an
    // SOH. Must reject (the "end must land on SOH" guard), not silently mis-frame the rest.
    let wire = logon_with_data_field(95, 96, "abcdef", 3, true);
    assert!(Message::from_str(&wire, &DD).is_err(), "short data length must reject");
}

#[test]
fn msg_test_data_field_length_overruns_buffer_rejected() {
    // Negative: declared length runs past the end of the message. Must reject via the bounds
    // check, NOT panic on an out-of-range slice.
    let wire = logon_with_data_field(95, 96, "abc", 999, true);
    assert!(Message::from_str(&wire, &DD).is_err(), "overrunning data length must reject");
}

#[test]
fn msg_test_data_field_non_numeric_length_rejected() {
    // Negative: the length field's value isn't a number. Must reject.
    // (Current impl -> IncorrectDataFormatForValue { tag: 95 }.)
    let mut msg = Message::new();
    msg.set_header_field(8, "FIX.4.3");
    msg.set_header_field(35, "A");
    msg.set_header_field(34, "1");
    msg.set_header_field(49, "BANZAI");
    msg.set_header_field(52, "20221006-08:43:36.522");
    msg.set_header_field(56, "FIXIMULATOR");
    msg.set_body_field(98, "0");
    msg.set_body_field(108, "30");
    msg.set_body_field(95, "xyz"); // non-numeric RawDataLength
    msg.set_body_field(96, "abc");
    msg.set_body_len();
    msg.set_checksum();
    assert!(
        Message::from_str(&msg.to_string(), &DD).is_err(),
        "non-numeric data length must reject"
    );
}

#[test]
fn msg_test_missing_trailing_soh_rejected() {
    // Correctness check for the strict tokenizer: every field must be SOH-terminated, the last
    // one included — without it there's no way to delimit the next field. This is MSG_STR with
    // the trailing SOH removed (note: no `|` at the end), so the final field 10=004 has no
    // terminator and must be rejected rather than parsed.
    let no_trailing_soh = "8=FIX.4.3|9=72|35=A|34=0|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|98=0|108=30|10=004";
    let msg = Message::from_str(&soh_replaced_str(no_trailing_soh), &DD);
    assert!(msg.is_err(), "a message not ending in SOH must be rejected");
    assert_matches!(msg.unwrap_err(), SessionRejectError::Other { .. });
}

// Descoped per QFJ (which doesn't emit 373=17 either): a SOH inside a NON-data field just
// splits the field early and surfaces as some other parse error, not NonDataFieldIncludeSOHChar.
#[test]
#[ignore = "NonDataFieldIncludeSOHChar (373=17) not implemented; QFJ doesn't emit it either"]
fn msg_test_soh_in_non_data_field() {}

// Group-count cardinality on a simple one-level group (NoMDEntries in a 35=W message):
// declared-vs-actual, too MANY actual instances. The existing IncorrectNumInGroup tests only
// reach this via a nested group's "instance not recognized" path; this hits the direct
// one-level mismatch. 268 declares 1 but two instances (269/270/271) are present.
#[test]
fn msg_test_group_count_fewer_than_instances_rejected() {
    let too_many = "8=FIX.4.3|9=134|35=W|34=2|49=GEMINI|52=20180425-17:51:40.787|56=TRADEBOTMD002|55=BTCUSD|262=2|268=1|269=0|270=8490.07|271=10|269=1|270=8519.57|271=20|10=011|";
    let msg = Message::from_str(&soh_replaced_str(too_many), &DD);
    assert!(msg.is_err());
    assert_matches!(
        msg.unwrap_err(),
        SessionRejectError::IncorrectNumInGroupCountForRepeatingGroup { .. }
    );
}

// Same one-level group, the other direction: declared-vs-actual, too FEW actual instances.
// 268 declares 3 but only two instances are present.
#[test]
fn msg_test_group_count_greater_than_instances_rejected() {
    let too_few = "8=FIX.4.3|9=134|35=W|34=2|49=GEMINI|52=20180425-17:51:40.787|56=TRADEBOTMD002|55=BTCUSD|262=2|268=3|269=0|270=8490.07|271=10|269=1|270=8519.57|271=20|10=013|";
    let msg = Message::from_str(&soh_replaced_str(too_few), &DD);
    assert!(msg.is_err());
    assert_matches!(
        msg.unwrap_err(),
        SessionRejectError::IncorrectNumInGroupCountForRepeatingGroup { .. }
    );
}

// --- Raw wire-string helpers ---

#[test]
fn test_seq_num_from_raw_extracts_msgseqnum() {
    // Pulls MsgSeqNum(34) from a raw string without a full parse. The "9" in
    // "49=..." must not false-match tag 34's neighbourhood.
    let raw = soh_replaced_str(MSG_STR);
    assert_eq!(seq_num_from_raw(&raw), Some("0"));
}

#[test]
fn test_seq_num_from_raw_absent_returns_none() {
    // A (malformed) message with no tag 34 at all.
    let raw = soh_replaced_str("8=FIX.4.3|35=A|49=BANZAI|56=FIXIMULATOR|10=000|");
    assert_eq!(seq_num_from_raw(&raw), None);
}
