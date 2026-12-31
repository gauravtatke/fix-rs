//! `core` tests, one file per area. Shared fixtures for the message tests (the FIX43 dictionary,
//! `|`-to-SOH fixtures, wire-checking helpers) are here; `dictionary.rs` has its own.

use super::validate::*;
use super::*;
use crate::core::dictionary::*;
use crate::errors::{FieldError, SessionRejectError};
use assert_matches::*;
use lazy_static::*;
use rust_decimal::Decimal;

mod dictionary;
mod field_map;
mod groups;
mod parse;
mod serialize;
mod validate;

const MSG_STR: &str = "8=FIX.4.3|9=72|35=A|34=0|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|98=0|108=30|10=004|";
lazy_static! {
    static ref DD: DataDictionary = DataDictionary::from_xml("resources/FIX43.xml");
}

fn soh_replaced_str(s: &str) -> String {
    let mut buff = [0u8; 1];
    s.replace('|', SOH.encode_utf8(&mut buff))
}

// Wire-checking helpers, shared by the serialize and group-building tests: split a serialized
// message into fields, and an independent BodyLength / CheckSum oracle (see serialize.rs).

fn split_fields(wire: &str) -> Vec<(u32, &str)> {
    wire.split(SOH)
        .filter(|s| !s.is_empty())
        .map(|f| {
            let (t, v) = f.split_once('=').expect("each field is tag=value");
            (t.parse::<u32>().expect("numeric tag"), v)
        })
        .collect()
}

fn tags_in_order(wire: &str) -> Vec<u32> {
    split_fields(wire).into_iter().map(|(t, _)| t).collect()
}

fn field_value(wire: &str, tag: u32) -> Option<String> {
    split_fields(wire).into_iter().find(|(t, _)| *t == tag).map(|(_, v)| v.to_string())
}

// FIX BodyLength: bytes between BodyLength's terminating SOH (exclusive) and CheckSum's
// leading SOH (inclusive). Computed positionally from the wire, independent of calc_body_len.
fn oracle_body_length(wire: &str) -> usize {
    let soh = SOH.to_string();
    let nine = wire.find(&format!("{soh}9=")).expect("BodyLength present");
    let nine_soh = wire[nine + 1..].find(SOH).expect("BodyLength terminated") + nine + 1;
    let first = nine_soh + 1;
    let ten = wire.rfind(&format!("{soh}10=")).expect("CheckSum present") + 1;
    ten - first
}

// FIX CheckSum: sum of all bytes up to and including the SOH before CheckSum, mod 256.
fn oracle_checksum(wire: &str) -> u32 {
    let soh = SOH.to_string();
    let ten = wire.rfind(&format!("{soh}10=")).expect("CheckSum present") + 1;
    wire.as_bytes()[..ten].iter().map(|&b| b as u32).sum::<u32>() % 256
}

// Assert the embedded BodyLength(9)/CheckSum(10) agree with the independent recomputation,
// and that CheckSum is exactly three zero-padded digits.
fn assert_wire_self_consistent(wire: &str) {
    let embedded_len: usize = field_value(wire, 9).expect("9 present").parse().expect("9 numeric");
    assert_eq!(embedded_len, oracle_body_length(wire), "BodyLength(9) mismatch: {wire:?}");
    let embedded_cksum = field_value(wire, 10).expect("10 present");
    assert_eq!(
        embedded_cksum,
        format!("{:03}", oracle_checksum(wire)),
        "CheckSum(10) mismatch: {wire:?}"
    );
}
