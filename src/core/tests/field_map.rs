//! Field access: typed set/get (`IntoFix` / `FromFix`) and presence (`has_*_field`).

use super::*;

// --- Typed field access (IntoFix / FromFix) ------------------------------------------------
// The setters store a value's FIX form and the getters parse it back, for the types the
// session uses (u32, bool) plus the error paths: absent -> TagNotFound, present but not
// valid FIX for T -> InvalidFormat, both carrying the tag.

#[test]
fn typed_setters_write_fix_wire_form() {
    let mut msg = Message::new();
    msg.set_header_field(34, 12u32);
    msg.set_header_field(43, true);
    msg.set_body_field(108, 30);
    msg.set_body_field(141, false);
    let fields: Vec<(u32, &str)> = vec![(34, "12"), (43, "Y"), (108, "30"), (141, "N")];
    for (tag, wire) in fields {
        let section = if tag == 34 || tag == 43 {
            msg.header()
        } else {
            msg.body()
        };
        assert_eq!(section.get_field::<String>(tag).unwrap(), wire, "tag {tag}");
    }
}

#[test]
fn typed_getters_read_fix_wire_form() {
    let mut msg = Message::new();
    msg.set_header_field(34, "12");
    msg.set_header_field(43, "Y"); // FromStr for bool rejected "Y"; FromFix reads it
    assert_eq!(msg.get_header_field::<u32>(34).unwrap(), 12);
    assert!(msg.get_header_field::<bool>(43).unwrap());
}

#[test]
fn typed_getters_report_absent_and_malformed_with_the_tag() {
    let mut msg = Message::new();
    msg.set_body_field(108, "+30");
    msg.set_body_field(141, "true");
    assert_eq!(msg.get_body_field::<u32>(108), Err(FieldError::InvalidFormat { tag: 108 }));
    assert_eq!(msg.get_body_field::<bool>(141), Err(FieldError::InvalidFormat { tag: 141 }));
    assert_eq!(msg.get_body_field::<u32>(999), Err(FieldError::TagNotFound { tag: 999 }));
}

// ---- has_*_field: presence only --------------------------------------------------------

#[test]
fn has_field_reports_presence_per_section() {
    // Present vs absent, and each section is checked only against itself: a tag set in the
    // header is not "in the body" (and vice versa).
    let mut msg = Message::new();
    msg.set_header_field(49, "SENDER");
    msg.set_body_field(108, "30");
    msg.set_trailer_field(10, "123");

    assert!(msg.has_header_field(49));
    assert!(msg.has_body_field(108));
    assert!(msg.has_trailer_field(10));

    assert!(!msg.has_body_field(49), "header tag must not be found in the body");
    assert!(!msg.has_header_field(108), "body tag must not be found in the header");
    assert!(!msg.has_body_field(10), "trailer tag must not be found in the body");
    assert!(!msg.has_body_field(98), "never-set tag is absent");
}

#[test]
fn has_field_is_presence_not_validity() {
    // The class where presence and `get_field::<T>().is_ok()` disagree: a value that is set
    // but doesn't parse as the caller's type is still *present*.
    let mut msg = Message::new();
    msg.set_body_field(108, "not-a-number");
    assert!(msg.has_body_field(108));
    assert!(msg.get_body_field::<u32>(108).is_err());
}

#[test]
fn has_field_sees_fields_from_a_parsed_message() {
    // Not just the builder path: fields inserted by the parser are visible too.
    let msg = Message::from_str(&soh_replaced_str(MSG_STR), &DD).unwrap();
    assert!(msg.has_header_field(49));
    assert!(msg.has_body_field(98));
    assert!(!msg.has_body_field(141));
}
