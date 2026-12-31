//! `Message`: a FIX message as header + body + trailer, each a `FieldMap`. Section accessors,
//! body-group helpers, BodyLength / CheckSum, SendingTime, session-id extraction, and `Display`
//! (serialization). Parsing is `parse.rs` (behind `Message::from_str`).

use super::{FieldMap, Group, SessionResult};
use crate::convert::{FromFix, IntoFix};
use crate::core::dictionary::DataDictionary;
use crate::errors::FieldError;
use crate::session::{SessionId, SessionIdBuilder};
use getset::{Getters, MutGetters};
use std::fmt::Display;

pub const SOH: char = '\u{01}';
// pub const SOH: char = '|';

#[derive(Debug, Default, Clone, MutGetters, Getters)]
#[getset(get = "pub", get_mut = "pub")]
pub struct Message {
    header: FieldMap,
    body: FieldMap,
    trailer: FieldMap,
}

impl Message {
    pub fn new() -> Self {
        Self {
            header: FieldMap::with_field_order(&[8, 9, 35]),
            ..Default::default()
        }
    }

    // Section-named field setters. The section is in the method name so a call site
    // can never be ambiguous about where a field lives (header vs body), and they
    // build the StringField themselves — `set_body_field(45, x)` instead of
    // `set_body_field(StringField::new(45, x))`. `value: impl IntoFix`, as for
    // `FieldMap::set_field`.
    pub fn set_header_field(&mut self, tag: u32, value: impl IntoFix) {
        self.header.set_field(tag, value);
    }

    pub fn set_body_field(&mut self, tag: u32, value: impl IntoFix) {
        self.body.set_field(tag, value);
    }

    pub fn set_trailer_field(&mut self, tag: u32, value: impl IntoFix) {
        self.trailer.set_field(tag, value);
    }

    pub fn get_header_field<T: FromFix>(&self, tag: u32) -> Result<T, FieldError> {
        self.header.get_field(tag)
    }

    /// Presence of a header field (see [`FieldMap::has_field`]).
    pub fn has_header_field(&self, tag: u32) -> bool {
        self.header.has_field(tag)
    }

    /// Presence of a body field (see [`FieldMap::has_field`]).
    pub fn has_body_field(&self, tag: u32) -> bool {
        self.body.has_field(tag)
    }

    /// Presence of a trailer field (see [`FieldMap::has_field`]).
    pub fn has_trailer_field(&self, tag: u32) -> bool {
        self.trailer.has_field(tag)
    }

    pub fn get_body_field<T: FromFix>(&self, tag: u32) -> Result<T, FieldError> {
        self.body.get_field(tag)
    }

    pub fn get_trailer_field<T: FromFix>(&self, tag: u32) -> Result<T, FieldError> {
        self.trailer.get_field(tag)
    }

    /// Append a body repeating-group instance, ordered by `order` (see
    /// `FieldMap::add_group_instance`).
    pub fn add_body_group_instance(&mut self, count_tag: u32, order: &[u32]) -> &mut FieldMap {
        self.body.add_group_instance(count_tag, order)
    }

    /// Borrowed iteration over a body repeating group's instances.
    pub fn body_group_instances(&self, count_tag: u32) -> impl Iterator<Item = &FieldMap> {
        self.body.group_instances(count_tag)
    }

    /// The body repeating group `count_tag`, for slice/index access to its instances.
    pub fn body_group(&self, count_tag: u32) -> Option<&Group> {
        self.body.get_group(count_tag)
    }

    pub fn body_group_mut(&mut self, count_tag: u32) -> Option<&mut Group> {
        self.body.get_group_mut(count_tag)
    }

    fn calc_checksum(&self) -> u32 {
        let mut byte_sum = 0u32;
        for sfield in
            self.header.iter().into_iter().chain(self.body.iter()).chain(self.trailer.iter())
        {
            if sfield.tag() != 10 {
                for byt in sfield.to_string().as_bytes() {
                    byte_sum += *byt as u32;
                }
            }
        }
        byte_sum % 256
    }

    pub fn set_checksum(&mut self) {
        let checksum_str = format!("{:0>3}", self.calc_checksum());
        self.set_trailer_field(10, &checksum_str);
    }

    fn calc_body_len(&self) -> usize {
        self.header
            .iter()
            .into_iter()
            .chain(self.body.iter())
            .chain(self.trailer.iter())
            .filter_map(|sfield| {
                if sfield.tag() != 8 && sfield.tag() != 9 && sfield.tag() != 10 {
                    Some(sfield.to_string().len())
                } else {
                    None
                }
            })
            .sum()
    }

    pub fn set_body_len(&mut self) {
        let body_len = self.calc_body_len();
        self.set_header_field(9, body_len)
    }

    pub fn get_msg_type(&self) -> Result<String, FieldError> {
        self.header.get_field::<String>(35)
    }

    pub fn set_sending_time(&mut self) {
        let curr_time = chrono::Utc::now();
        let sending_time = curr_time.format("%Y%m%d-%T%.3f").to_string();
        self.set_header_field(52, &sending_time);
    }

    /// Parse a raw wire string (SOH-delimited) into a `Message`, checking framing (BodyLength,
    /// CheckSum) and validating it against `dd`. A failure is the session-level reject reason.
    /// The parser itself is `core::parse::parse_str`.
    pub fn from_str(s: &str, dd: &DataDictionary) -> SessionResult<Self> {
        super::parse::parse_str(s, dd)
    }

    pub fn get_session_id(&self) -> SessionId {
        let begin_str = self.header.get_field::<String>(8).unwrap();
        let sender_comp = self.header.get_field::<String>(49).unwrap();
        let target_comp = self.header.get_field::<String>(56).unwrap();
        SessionIdBuilder::new(&begin_str, &sender_comp, &target_comp)
            .sender_sub_id(self.header.get_field::<String>(50).ok().as_deref())
            .sender_location_id(self.header.get_field::<String>(142).ok().as_deref())
            .target_sub_id(self.header.get_field::<String>(57).ok().as_deref())
            .target_location_id(self.header.get_field::<String>(143).ok().as_deref())
            .build()
    }

    pub fn get_reverse_session_id(&self) -> SessionId {
        // sender values from message is put into target & vice-versa
        let begin_str = self.header.get_field::<String>(8).unwrap();
        let sender_comp = self.header.get_field::<String>(49).unwrap();
        let target_comp = self.header.get_field::<String>(56).unwrap();
        SessionIdBuilder::new(&begin_str, &target_comp, &sender_comp)
            .sender_sub_id(self.header.get_field::<String>(57).ok().as_deref())
            .sender_location_id(self.header.get_field::<String>(143).ok().as_deref())
            .target_sub_id(self.header.get_field::<String>(50).ok().as_deref())
            .target_location_id(self.header.get_field::<String>(142).ok().as_deref())
            .build()
    }
}

impl Display for Message {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}{}{}", self.header(), self.body, self.trailer())
    }
}
