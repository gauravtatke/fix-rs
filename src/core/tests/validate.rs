//! Validation (`validate.rs`): required fields, tag / MsgType membership, enum and multi-value
//! ranges, number syntax, duplicates, ordering.

use super::*;

#[test]
fn msg_test_required_field_missing_at_group_level() {
    // MassQuote (35=i): NoQuoteSets(296) group's own required fields are
    // QuoteSetID(302) and TotQuoteEntries(304), on top of its nested NoQuoteEntries(295)
    // group. TotQuoteEntries is omitted here, so the check on this NoQuoteSets instance
    // (rg_dd's own required set, not the top-level message's) should catch it.
    let mass_quote = "8=FIX.4.3|9=101|35=i|34=1|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|117=QID1|296=1|302=QSID1|295=1|299=QEID1|10=173|";
    let msg = Message::from_str(&soh_replaced_str(mass_quote), &DD);
    assert!(msg.is_err());
    assert_matches!(msg.unwrap_err(), SessionRejectError::RequiredTagMissing { .. });
}

#[test]
fn msg_test_required_field_missing_at_subgroup_level() {
    // Same message type; NoQuoteSets' own required fields (QuoteSetID, TotQuoteEntries)
    // are all present, but the nested NoQuoteEntries(295) instance is missing its field
    // QuoteEntryID(299). Checked the whole FIX43.xml dictionary: every group nested two
    // or more levels deep has either no required fields at all, or exactly one, and that
    // one is always the group's own delimiter (NoQuoteEntries here is no exception —
    // QuoteEntryID is both its only required field and its delimiter). So omitting it
    // doesn't surface as "instance present but missing a required field" — the instance
    // never gets recognized as started at all, which is IncorrectNumInGroupCountForRepeatingGroup
    // (0 instances found vs. 1 declared), not RequiredTagMissing. This still exercises
    // the recursive parse_group call reaching NoQuoteEntries correctly and propagating a
    // real error back up through NoQuoteSets — just not this specific reason.
    let mass_quote = "8=FIX.4.3|9=97|35=i|34=1|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|117=QID1|296=1|302=QSID1|304=1|295=1|10=091|";
    let msg = Message::from_str(&soh_replaced_str(mass_quote), &DD);
    assert!(msg.is_err());
    assert_matches!(
        msg.unwrap_err(),
        SessionRejectError::IncorrectNumInGroupCountForRepeatingGroup { .. }
    );
}

#[test]
fn msg_test_required_field_missing_no_group() {
    // TestRequest (35=1) has no groups at all — its only field, TestReqID(112), is
    // required and omitted here. This exercises the plain from_vec-level body check
    // (validate_required_tag_missing called directly on msg.body(), not via parse_group),
    // for a message type that never goes anywhere near a repeating group.
    let test_request =
        "8=FIX.4.3|9=60|35=1|34=1|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|10=217|";
    let msg = Message::from_str(&soh_replaced_str(test_request), &DD);
    assert!(msg.is_err());
    assert_matches!(msg.unwrap_err(), SessionRejectError::RequiredTagMissing { .. });
}

#[test]
fn msg_test_invalid_tag() {
    // TestRequest(35=1) with an extra tag (99999) that isn't defined anywhere in the
    // FIX43.xml dictionary at all — validate_tag_for_msgtype's fallback branch. Per FIX 4.3
    // Vol 2 §14a a tag not defined in the specification is reason 0 (InvalidTag), not the
    // near-synonymous UndefinedTag (373=3), which the spec's behaviour table never emits.
    let test_request = "8=FIX.4.3|9=86|35=1|34=1|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|112=TESTID1|99999=garbage|10=213|";
    let msg = Message::from_str(&soh_replaced_str(test_request), &DD);
    assert!(msg.is_err());
    assert_matches!(msg.unwrap_err(), SessionRejectError::InvalidTag { .. });
}

#[test]
fn msg_test_tag_not_defined_for_msgtype() {
    // TestRequest(35=1) with Price(44) added — a real FIX tag (used by plenty of
    // other message types, e.g. NewOrderSingle) but not one of TestRequest's own
    // declared fields, so it should be rejected as "known tag, wrong message type"
    // rather than "undefined tag".
    let test_request = "8=FIX.4.3|9=81|35=1|34=1|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|112=TESTID1|44=15.75|10=082|";
    let msg = Message::from_str(&soh_replaced_str(test_request), &DD);
    assert!(msg.is_err());
    assert_matches!(msg.unwrap_err(), SessionRejectError::TagNotDefinedForMsgType { .. });
}

#[test]
fn msg_test_value_out_of_enum_range() {
    // Logon(35=A) with EncryptMethod(98) set to 9 — a well-formed int, but not one
    // of the dictionary's declared enum values for this tag (0-6 per FIX43.xml).
    let logon = "8=FIX.4.3|9=72|35=A|34=0|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|98=9|108=30|10=013|";
    let msg = Message::from_str(&soh_replaced_str(logon), &DD);
    assert!(msg.is_err());
    assert_matches!(msg.unwrap_err(), SessionRejectError::ValueOutOfRange { .. });
}

// --- MultipleValueString value range (validate_tag_for_value_range) ---
// ExecInst (18) is MULTIPLEVALUESTRING with codes 0-9 / A-Y; SecurityType (167) is a plain
// STRING enum. Unit-level against the shared DD; the two msg_test_* cases below prove the
// full parse pipeline reaches the check.

// Positive: one code is the degenerate multi-value case.
#[test]
fn multi_value_single_code_is_in_range() {
    assert!(validate_tag_for_value_range(18, &"2".to_string(), &DD).is_ok());
}

// Positive: several space-separated codes, each allowed. Before the fix this was rejected
// because the whole string `2 9 C` isn't in the set.
#[test]
fn multi_value_several_codes_are_in_range() {
    assert!(validate_tag_for_value_range(18, &"2 9 C".to_string(), &DD).is_ok());
}

// Positive: a repeated code is still only allowed codes (QFJ accepts it too).
#[test]
fn multi_value_repeated_code_is_in_range() {
    assert!(validate_tag_for_value_range(18, &"2 2".to_string(), &DD).is_ok());
}

// Negative: one bad code among good ones rejects the field, wherever it sits.
#[test]
fn multi_value_one_unknown_code_is_out_of_range() {
    for v in ["Z 2 9", "2 Z 9", "2 9 Z"] {
        assert_matches!(
            validate_tag_for_value_range(18, &v.to_string(), &DD),
            Err(SessionRejectError::ValueOutOfRange { tag: 18 }),
            "value {v:?}"
        );
    }
}

// Negative: codes are case-sensitive (`c` isn't `C`).
#[test]
fn multi_value_wrong_case_code_is_out_of_range() {
    assert_matches!(
        validate_tag_for_value_range(18, &"2 c".to_string(), &DD),
        Err(SessionRejectError::ValueOutOfRange { tag: 18 })
    );
}

// Negative: the delimiter is exactly one space. Double, leading and trailing spaces make an
// empty part, and a tab isn't a delimiter (`2\t9` is one unknown code). QFJ accepts the
// trailing-space case only as a side effect of Java's `split`; we reject it.
#[test]
fn multi_value_malformed_spacing_is_out_of_range() {
    for v in ["2  9", " 2 9", "2 9 ", "2\t9", " "] {
        assert_matches!(
            validate_tag_for_value_range(18, &v.to_string(), &DD),
            Err(SessionRejectError::ValueOutOfRange { tag: 18 }),
            "value {v:?}"
        );
    }
}

// Special class: a plain STRING enum is never split, even when each space-separated part is
// itself a valid code (`CS` and `CORP` are both SecurityType codes). Guards against the split
// applying to every string-valued enum.
#[test]
fn single_value_string_enum_with_space_is_out_of_range() {
    assert!(validate_tag_for_value_range(167, &"CS".to_string(), &DD).is_ok());
    assert_matches!(
        validate_tag_for_value_range(167, &"CS CORP".to_string(), &DD),
        Err(SessionRejectError::ValueOutOfRange { tag: 167 })
    );
}

// End to end: a NewOrderSingle with ExecInst `2 9 C` parses. The fixture carries correct 9/10
// and every NewOrderSingle required field, so nothing rejects it before value validation.
#[test]
fn msg_test_multi_value_exec_inst_is_accepted() {
    let nos = "8=FIX.4.3|9=131|35=D|34=2|49=BANZAI|52=20261108-09:00:00.000|56=FIXIMULATOR|11=ORD1|21=1|18=2 9 C|55=IBM|54=1|60=20261108-09:00:00.000|38=100|40=1|10=077|";
    let msg = Message::from_str(&soh_replaced_str(nos), &DD).expect("valid multi-value ExecInst");
    assert_eq!(msg.get_body_field::<String>(18).unwrap(), "2 9 C");
}

// End to end: the same message with one unknown code (`Z`) is session-rejected on tag 18.
#[test]
fn msg_test_multi_value_exec_inst_with_unknown_code_is_rejected() {
    let nos = "8=FIX.4.3|9=131|35=D|34=2|49=BANZAI|52=20261108-09:00:00.000|56=FIXIMULATOR|11=ORD1|21=1|18=2 Z C|55=IBM|54=1|60=20261108-09:00:00.000|38=100|40=1|10=110|";
    let msg = Message::from_str(&soh_replaced_str(nos), &DD);
    assert_matches!(msg.unwrap_err(), SessionRejectError::ValueOutOfRange { tag: 18 });
}

#[test]
fn msg_test_incorrect_data_format() {
    // Logon(35=A) with MsgSeqNum(34) — a header field of type SEQNUM — set to a
    // non-numeric string instead of an integer.
    let logon = "8=FIX.4.3|9=74|35=A|34=abc|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|98=0|108=30|10=252|";
    let msg = Message::from_str(&soh_replaced_str(logon), &DD);
    assert!(msg.is_err());
    assert_matches!(msg.unwrap_err(), SessionRejectError::IncorrectDataFormatForValue { .. });
}

// --- Number syntax at the parse boundary (validate_tag_value_for_type) ---------------------
// INT-family and FLOAT-family fields are checked with convert's `is_fix_int` / `is_fix_float`
// (the same rule the typed getters use), not Rust's looser `parse`. Classes: a `+` sign (Rust
// accepts it, FIX doesn't), in body and header; an int too large even for i64 (syntax OK,
// parse fails); float exponent and NaN spellings. Must-not-fire: leading zeros on an int,
// a leading `.` on a float. Every fixture has a correct 9/10 and all required fields, so it
// reaches the type check and nothing earlier.

#[test]
fn msg_test_int_with_plus_sign_is_rejected() {
    // HeartBtInt(108, INT) = +30.
    let logon = "8=FIX.4.3|9=73|35=A|34=1|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|98=0|108=+30|10=049|";
    let msg = Message::from_str(&soh_replaced_str(logon), &DD);
    assert_matches!(msg.unwrap_err(), SessionRejectError::IncorrectDataFormatForValue { tag: 108 });
}

#[test]
fn msg_test_header_seqnum_with_plus_sign_is_rejected() {
    // MsgSeqNum(34, SEQNUM) = +1: the header goes through the same check.
    let logon = "8=FIX.4.3|9=73|35=A|34=+1|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|98=0|108=30|10=049|";
    let msg = Message::from_str(&soh_replaced_str(logon), &DD);
    assert_matches!(msg.unwrap_err(), SessionRejectError::IncorrectDataFormatForValue { tag: 34 });
}

#[test]
fn msg_test_int_beyond_i64_is_rejected() {
    // Valid int syntax, 20 digits: fails the i64 range check that follows `is_fix_int`.
    let logon = "8=FIX.4.3|9=90|35=A|34=1|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|98=0|108=99999999999999999999|10=022|";
    let msg = Message::from_str(&soh_replaced_str(logon), &DD);
    assert_matches!(msg.unwrap_err(), SessionRejectError::IncorrectDataFormatForValue { tag: 108 });
}

#[test]
fn msg_test_int_with_leading_zeros_is_accepted() {
    // Spec: "int values may contain leading zeros (e.g. 00023 = 23)".
    let logon = "8=FIX.4.3|9=75|35=A|34=1|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|98=0|108=00030|10=152|";
    let msg = Message::from_str(&soh_replaced_str(logon), &DD).expect("leading zeros are valid");
    assert_eq!(msg.get_body_field::<u32>(108).unwrap(), 30);
}

#[test]
fn msg_test_float_in_rust_only_spellings_is_rejected() {
    // OrderQty(38, QTY: a float family) as an exponent, with a `+`, and as NaN; each is
    // accepted by Rust's `f64::from_str`.
    for nos in [
        "8=FIX.4.3|9=122|35=D|34=2|49=BANZAI|52=20261108-09:00:00.000|56=FIXIMULATOR|11=ORD1|21=1|55=IBM|54=1|60=20261108-09:00:00.000|38=1e5|40=1|10=242|",
        "8=FIX.4.3|9=123|35=D|34=2|49=BANZAI|52=20261108-09:00:00.000|56=FIXIMULATOR|11=ORD1|21=1|55=IBM|54=1|60=20261108-09:00:00.000|38=+100|40=1|10=228|",
        "8=FIX.4.3|9=122|35=D|34=2|49=BANZAI|52=20261108-09:00:00.000|56=FIXIMULATOR|11=ORD1|21=1|55=IBM|54=1|60=20261108-09:00:00.000|38=NaN|40=1|10=036|",
    ] {
        let msg = Message::from_str(&soh_replaced_str(nos), &DD);
        assert_matches!(
            msg.unwrap_err(),
            SessionRejectError::IncorrectDataFormatForValue { tag: 38 },
            "{nos}"
        );
    }
}

#[test]
fn msg_test_float_with_leading_period_is_accepted() {
    // `.5`: "digits with optional decimal point" — valid, and readable as a Decimal.
    let nos = "8=FIX.4.3|9=121|35=D|34=2|49=BANZAI|52=20261108-09:00:00.000|56=FIXIMULATOR|11=ORD1|21=1|55=IBM|54=1|60=20261108-09:00:00.000|38=.5|40=1|10=137|";
    let msg = Message::from_str(&soh_replaced_str(nos), &DD).expect(".5 is a valid FIX float");
    assert_eq!(msg.get_body_field::<Decimal>(38).unwrap(), Decimal::new(5, 1));
}

// The two counts the parser reads *before* validation (to frame the message) use the same
// int rule: a NumInGroup count and a DATA field's length.

#[test]
fn msg_test_group_count_with_plus_sign_is_rejected() {
    // NoPartyIDs(453) = +1, otherwise a well-formed one-instance group.
    let nos = "8=FIX.4.3|9=148|35=D|34=2|49=BANZAI|52=20261108-09:00:00.000|56=FIXIMULATOR|11=ORD1|453=+1|448=P1|447=D|452=1|21=1|55=IBM|54=1|60=20261108-09:00:00.000|38=100|40=1|10=128|";
    let msg = Message::from_str(&soh_replaced_str(nos), &DD);
    assert_matches!(msg.unwrap_err(), SessionRejectError::IncorrectDataFormatForValue { tag: 453 });
}

#[test]
fn msg_test_data_length_with_plus_sign_is_rejected() {
    // RawDataLength(95) = +4 before RawData(96) = abcd (4 bytes, so only the `+` is wrong).
    let logon = "8=FIX.4.3|9=86|35=A|34=1|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|98=0|108=30|95=+4|96=abcd|10=076|";
    let msg = Message::from_str(&soh_replaced_str(logon), &DD);
    assert_matches!(msg.unwrap_err(), SessionRejectError::IncorrectDataFormatForValue { tag: 95 });
}

#[test]
fn msg_test_invalid_msg_type() {
    // MsgType(35) whose value ("ZZ") is not a message type FIX43.xml defines. Built via
    // the message builder so BodyLength(9) and CheckSum(10) are correct and all required
    // header fields are present — so the *only* thing wrong is the message type itself,
    // and the reject is InvalidMessageType (373=11) rather than a body-length/checksum,
    // required-field, or (crucially) TagNotDefinedForMsgType error.
    let mut msg = Message::new();
    msg.set_header_field(8, "FIX.4.3");
    msg.set_header_field(35, "ZZ");
    msg.set_header_field(34, "1");
    msg.set_header_field(49, "BANZAI");
    msg.set_header_field(52, "20221006-08:43:36.522");
    msg.set_header_field(56, "FIXIMULATOR");
    msg.set_body_len();
    msg.set_checksum();
    let parsed = Message::from_str(&msg.to_string(), &DD);
    assert!(parsed.is_err());
    assert_matches!(parsed.unwrap_err(), SessionRejectError::InvalidMessageType);
}

// Duplicate-tag matrix (TagAppearsMoreThanOnce, 373=13). The rule is "a non-group tag may
// appear only once in a section"; a repeating group's delimiter/member tags legitimately
// recur once per instance and must NOT trip the check.

#[test]
fn msg_test_duplicate_non_group_tag_rejected() {
    // (a) Logon(35=A) with SenderCompID(49) present twice in the header — the second
    // occurrence is a duplicate. BodyLength/CheckSum are correct for the duplicated wire so
    // parsing gets past from_vec's structural checks and reaches parse_header's per-field check.
    let logon = "8=FIX.4.3|9=82|35=A|34=0|49=BANZAI|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|98=0|108=30|10=101|";
    let msg = Message::from_str(&soh_replaced_str(logon), &DD);
    assert!(msg.is_err());
    assert_matches!(msg.unwrap_err(), SessionRejectError::TagAppearsMoreThanOnce { tag: 49 });
}

#[test]
fn msg_test_repeating_group_member_tags_are_not_duplicates() {
    // (b) + (c) MarketDataSnapshotFullRefresh(35=W) with NoMDEntries(268=2): the count tag
    // 268 appears once (c), and the delimiter MDEntryType(269), MDEntryPx(270) and
    // MDEntrySize(271) each recur once per instance (b). None of these is a duplicate — the
    // repeated fields live in separate group instances, not the same section — so it parses.
    let w = "8=FIX.4.3|9=134|35=W|34=2|49=GEMINI|52=20180425-17:51:40.787|56=TRADEBOTMD002|55=BTCUSD|262=2|268=2|269=0|270=8490.07|271=10|269=1|270=8519.57|271=20|10=012|";
    let msg = Message::from_str(&soh_replaced_str(w), &DD);
    assert!(msg.is_ok(), "repeated group member tags must not be treated as duplicates");
    assert_eq!(msg.unwrap().body().get_group(268).unwrap().size(), 2);
}

#[test]
fn msg_test_duplicate_group_count_tag_rejected() {
    // (d) Same W, but NoMDEntries(268) count tag appears twice — two separate group blocks.
    // The count tag is a non-group tag (set_group also records it in `fields`), so the
    // second 268 is a duplicate. Rejected as the second 268 is popped, before its own
    // instances are parsed.
    let w = "8=FIX.4.3|9=140|35=W|34=2|49=GEMINI|52=20180425-17:51:40.787|56=TRADEBOTMD002|55=BTCUSD|262=2|268=1|269=0|270=8490.07|271=10|268=1|269=1|270=8519.57|271=20|10=023|";
    let msg = Message::from_str(&soh_replaced_str(w), &DD);
    assert!(msg.is_err());
    assert_matches!(msg.unwrap_err(), SessionRejectError::TagAppearsMoreThanOnce { tag: 268 });
}

#[test]
fn msg_test_header_field_in_body_out_of_order() {
    // Audit gap: TagSpecifiedOutOfOrder (373=14) from validate_body_field. PossDupFlag(43) is
    // an (optional) header field placed in the body after 108 — since parse_header already
    // consumed every header field, a header field reappearing in the body is out of order.
    let logon = "8=FIX.4.3|9=77|35=A|34=1|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|98=0|108=30|43=Y|10=008|";
    let msg = Message::from_str(&soh_replaced_str(logon), &DD);
    assert!(msg.is_err());
    assert_matches!(msg.unwrap_err(), SessionRejectError::TagSpecifiedOutOfOrder { tag: 43 });
}

#[test]
fn msg_test_non_trailer_field_in_trailer_out_of_order() {
    // Audit gap: TagSpecifiedOutOfOrder (373=14) from validate_trailer_field. After the
    // trailer starts (93/89), a non-trailer field (Symbol 55) appears — the trailer is the
    // last section, so anything that isn't a trailer field there is out of order.
    let logon = "8=FIX.4.3|9=91|35=A|34=1|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|98=0|108=30|93=3|89=abc|55=IBM|10=056|";
    let msg = Message::from_str(&soh_replaced_str(logon), &DD);
    assert!(msg.is_err());
    assert_matches!(msg.unwrap_err(), SessionRejectError::TagSpecifiedOutOfOrder { tag: 55 });
}

#[test]
fn msg_test_repeating_group_fields_out_of_order() {
    // Audit gap: RepeatingGroupsOutOfOrder (373=15). Within a NoMDEntries instance the
    // declared order is 269, 270, 271; here 271 precedes 270, so 270 arrives with a lower
    // rank than the field before it.
    let w = "8=FIX.4.3|9=109|35=W|34=2|49=GEMINI|52=20180425-17:51:40.787|56=TRADEBOTMD002|55=BTCUSD|262=2|268=1|269=0|271=10|270=8490.07|10=123|";
    let msg = Message::from_str(&soh_replaced_str(w), &DD);
    assert!(msg.is_err());
    assert_matches!(msg.unwrap_err(), SessionRejectError::RepeatingGroupsOutOfOrder { tag: 270 });
}
