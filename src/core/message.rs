use crate::convert::{FromFix, IntoFix, is_fix_float, is_fix_int};
use crate::core::dictionary::{DataDictionary, FixType, HEADER_ID};
use crate::errors::{FieldError, SessionRejectError};
use crate::session::{SessionId, SessionIdBuilder};
use crate::tags;
use getset::{CopyGetters, Getters, MutGetters};
use indexmap::IndexMap;
use std::collections::{HashMap, VecDeque};
use std::fmt::Display;
use std::ops::{Index, IndexMut};

type SessionResult<T> = Result<T, SessionRejectError>;

/*
derive a macro which will create impl fns for each of the items in this enum
 and then delete this comment
 */
#[derive(Debug)]
pub enum Type {
    Int(i64),
    Length(u32),
    TagNum(u32),
    DayOfMonth(u32),
    SeqNum(u64),
    NumInGroup(u32),
    Float(f64),
    Price(f64),
    PriceOffset(f64),
    Amt(f64),
    Percent(f64),
    Qty(f64),
    Char(char),
    Bool(bool),
    Str(String),
    Currency(String),
    Country(String),
    Exchange(String),
    LocalMktDate(String),
    MonthYear(String),
    MultiValueStr(String),
    UtcDate(String),
    UtcTimeOnly(String),
    UtcTimestamp(String),
}

pub const SOH: char = '\u{01}';
// pub const SOH: char = '|';

#[derive(Debug, Default, Clone, CopyGetters, Getters)]
pub struct StringField {
    #[getset(get_copy = "pub")]
    tag: u32,

    #[getset(get = "pub")]
    value: String,
}

impl StringField {
    // `impl IntoFix` so the value is stored in its FIX wire form (`true` -> `Y`, numbers,
    // timestamps; see `convert.rs`). A `&str` allocates once; an owned `String` moves in
    // with no copy.
    pub(crate) fn new(tag: u32, value: impl IntoFix) -> Self {
        Self {
            tag,
            value: value.into_fix(),
        }
    }
}

impl Display for StringField {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}={}{}", self.tag, self.value, SOH)
    }
}

#[derive(Debug, Default, Clone)]
pub struct FieldMap {
    // Flat (tag -> value) fields belonging directly to this section (header, trailer, or a
    // message body / one group instance). IndexMap keeps *insertion* order, which is what
    // makes `Message::to_string()` round-trip a parsed message byte-for-byte when no
    // explicit `field_order` below overrides it.
    fields: IndexMap<u32, StringField>,
    // Repeating groups nested under this FieldMap, keyed by the group's "NoXXX" count tag
    // (e.g. tag 268 for MDEntries). Each Group owns its own Vec<FieldMap>, one per instance.
    group: HashMap<u32, Group>,

    // Dictionary-declared field order for *this* section (set via `set_field_order`), used
    // to sort output when the spec cares about order (header's first 3 fields, and every
    // repeating group's field order). Empty for sections where wire order is unconstrained.
    field_order: Vec<u32>,
}

impl FieldMap {
    #[inline]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn with_field_order(field_order: &[u32]) -> Self {
        Self {
            field_order: field_order.to_vec(),
            ..Default::default()
        }
    }

    // Insert a pre-built field. Private: only the parser (which already holds a
    // StringField) and the ergonomic `set_field` below use it — callers build fields
    // via `set_field(tag, value)`.
    fn insert_field(&mut self, field: StringField) {
        self.fields.insert(field.tag(), field);
    }

    // Ergonomic setter for *building* a message/group: `set_field(tag, value)` with
    // no explicit StringField. `value: impl IntoFix` takes any type with a FIX format
    // (`&str`/`String`, numbers, `bool`, `Decimal`, dates/times) and stores its wire form, so
    // `set_field(34, seq)` and `set_field(43, true)` need no `to_string()`.
    pub fn set_field(&mut self, tag: u32, value: impl IntoFix) {
        self.insert_field(StringField::new(tag, value));
    }

    /// Whether `tag` is set in this map. A presence check only — no parse/allocation, unlike
    /// `get_field::<T>(tag).is_ok()` (which also reports a present-but-malformed value as absent).
    pub fn has_field(&self, tag: u32) -> bool {
        self.fields.contains_key(&tag)
    }

    pub fn get_field<T: FromFix>(&self, tag: u32) -> Result<T, FieldError> {
        if let Some(field) = self.fields.get(&tag) {
            return T::from_fix(field.value().as_str(), tag);
        }
        Err(FieldError::TagNotFound { tag })
    }

    /// Create repeating group `tag` with `value` empty instances, fill them by index, and set
    /// the count field to `value`. Each instance gets `order` (the group's dictionary field
    /// order, as for [`FieldMap::add_group_instance`]), so it serializes in that order whatever
    /// order its fields are set in; `order[0]` is the delimiter. Panics if `order` is empty.
    ///
    /// Additive, not idempotent: on an existing group it appends `value` more instances while
    /// the count field says `value`. Use it once per group, and don't mix it with
    /// `add_group_instance` on the same group.
    pub fn set_group(&mut self, tag: u32, value: u32, order: &[u32]) -> &mut Group {
        self.set_field(tag, value);
        let delim =
            *order.first().expect("set_group: order must not be empty (order[0] is the delimiter)");
        let group = self.group.entry(tag).or_insert_with(|| Group::new(delim, tag, value));
        for _ in 0..value {
            let mut instance = FieldMap::new();
            instance.set_field_order(order);
            group.add_group(instance);
        }
        group
    }

    pub fn get_group(&self, tag: u32) -> Option<&Group> {
        self.group.get(&tag)
    }

    pub fn get_group_mut(&mut self, tag: u32) -> Option<&mut Group> {
        self.group.get_mut(&tag)
    }

    /// Append a new empty instance to repeating group `count_tag`, keep the count field and
    /// `Group::value` in sync, and return the new instance to fill. Lets a caller build a group
    /// incrementally without managing the count itself — fixing the `set_group`/`add_group`
    /// desync footgun.
    ///
    /// `order` is the group's dictionary field order (fields, plus nested groups' count tags).
    /// It is set on the new instance, so the instance serializes in that order whatever order
    /// its fields are set in — the same order `parse_group` gives parsed instances. Pass a
    /// different order to override it (e.g. for a custom dictionary). `order[0]` is the group's
    /// delimiter, used if this call creates the group. Panics if `order` is empty.
    pub fn add_group_instance(&mut self, count_tag: u32, order: &[u32]) -> &mut FieldMap {
        {
            let delim = *order
                .first()
                .expect("add_group_instance: order must not be empty (order[0] is the delimiter)");
            let group =
                self.group.entry(count_tag).or_insert_with(|| Group::new(delim, count_tag, 0));
            let mut new_group_instance = FieldMap::new();
            new_group_instance.set_field_order(order);
            group.add_group(new_group_instance);
            group.value = group.fields.len() as u32;
        }
        let n = self.group.get(&count_tag).map(|g| g.value).unwrap_or(0);
        self.set_field(count_tag, n);
        self.group.get_mut(&count_tag).and_then(|g| g.fields.last_mut()).expect("just pushed")
    }

    /// Borrowed iteration over the instances of repeating group `count_tag` (empty if absent).
    pub fn group_instances(&self, count_tag: u32) -> impl Iterator<Item = &FieldMap> {
        self.group.get(&count_tag).into_iter().flat_map(|g| g.fields.iter())
    }

    pub fn set_field_order(&mut self, f_order: &[u32]) {
        self.field_order = f_order.to_vec();
    }

    pub fn iter(&self) -> FieldMapIter<'_> {
        let mut map_iter = FieldMapIter::default();
        map_iter.fieldmap_to_vec(self);
        map_iter
    }

    /// Position of `tag` in this map's declared `field_order`, or `usize::MAX` if the tag
    /// has no declared position (such fields sort last during serialization).
    fn field_rank(&self, tag: u32) -> usize {
        self.field_order.iter().position(|needle| *needle == tag).map_or(usize::MAX, |pos| pos)
    }
}

impl Display for FieldMap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = String::from_iter(self.iter().into_iter().map(|sfield| sfield.to_string()));
        write!(f, "{}", s)
    }
}

#[derive(Debug, Default)]
pub struct FieldMapIter<'a> {
    vec_str_field: Vec<&'a StringField>,
}

impl<'a> FieldMapIter<'a> {
    fn fieldmap_to_vec(&mut self, field_map: &'a FieldMap) {
        let mut temp_vec: Vec<&StringField> = field_map.fields.values().collect();
        if !field_map.field_order.is_empty() {
            temp_vec.sort_by_cached_key(|&field| field_map.field_rank(field.tag()))
        }
        for str_field in temp_vec {
            let tag = str_field.tag();
            self.vec_str_field.push(str_field);
            if let Some(grp) = field_map.get_group(tag) {
                for grp_field_map in grp.fields.iter() {
                    self.fieldmap_to_vec(grp_field_map);
                }
            }
        }
    }
}

impl<'a> IntoIterator for FieldMapIter<'a> {
    type Item = &'a StringField;
    type IntoIter = std::vec::IntoIter<Self::Item>;

    fn into_iter(self) -> Self::IntoIter {
        self.vec_str_field.into_iter()
    }
}

#[derive(Debug, Default, Clone, CopyGetters, Getters)]
pub struct Group {
    #[getset(get_copy)]
    delim: u32,

    #[getset(get_copy)]
    tag: u32,

    #[getset(get_copy)]
    value: u32,

    fields: Vec<FieldMap>,
}

impl Group {
    pub fn new(delimiter: u32, tag: u32, value: u32) -> Self {
        Self {
            delim: delimiter,
            tag,
            value,
            ..Default::default()
        }
    }

    pub fn add_group(&mut self, grp: FieldMap) {
        self.fields.push(grp);
    }

    pub fn size(&self) -> u32 {
        self.fields.len() as u32
    }

    /// The group's instances as a slice — lets a typed layer read them by index/iteration
    /// (e.g. `as_slice().get(i)` wrapped in a borrowed view facade; see `fix43::group_variants`).
    pub fn as_slice(&self) -> &[FieldMap] {
        &self.fields
    }

    pub fn as_mut_slice(&mut self) -> &mut [FieldMap] {
        &mut self.fields
    }
}

impl Index<usize> for Group {
    type Output = FieldMap;

    fn index(&self, idx: usize) -> &Self::Output {
        self.fields.index(idx)
    }
}

impl IndexMut<usize> for Group {
    fn index_mut(&mut self, idx: usize) -> &mut Self::Output {
        self.fields.index_mut(idx)
    }
}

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

    fn add_group(&mut self, tag: u32, grp: Group) {
        self.body.group.insert(tag, grp);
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

    // Entry point for turning a raw wire string into a `Message`. Two passes:
    // 1. Tokenize: split on SOH, split each "tag=value" chunk, push every field into a
    //    VecDeque in wire order (a plain Vec would do for this pass alone, but VecDeque is
    //    what the second pass needs — see `from_vec`).
    // 2. Structure: `from_vec` walks that queue and sorts fields into header/body/trailer
    //    (and nested groups) according to the dictionary.
    pub fn from_str(s: &str, dd: &DataDictionary) -> SessionResult<Self> {
        let mut vdeq: VecDeque<StringField> = VecDeque::with_capacity(16);
        let mut cursor: usize = 0;
        while cursor < s.len() {
            let next_equals_index =
                s[cursor..].find('=').ok_or_else(|| SessionRejectError::Other {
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
                let n = usize::from_fix(prev.value(), prev.tag()).map_err(|_| {
                    SessionRejectError::IncorrectDataFormatForValue { tag: prev.tag() }
                })?;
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

// Pulls a single field's value straight out of the raw wire string, without doing a full
// parse — used by get_session_id/get_reverse_session_id to identify which session a raw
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

pub(crate) fn session_id_from_raw(s: &str) -> SessionId {
    let begin_str = extract_field_value("8", s).unwrap();
    let sender_comp = extract_field_value("49", s).unwrap();
    let target_comp = extract_field_value("56", s).unwrap();
    SessionIdBuilder::new(begin_str, sender_comp, target_comp)
        .sender_sub_id(extract_field_value("50", s))
        .sender_location_id(extract_field_value("142", s))
        .target_sub_id(extract_field_value("57", s))
        .target_location_id(extract_field_value("143", s))
        .build()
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
// contain it). Mirrors session_id_from_raw's use of extract_field_value.
pub(crate) fn seq_num_from_raw(s: &str) -> Option<&str> {
    extract_field_value("34", s)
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
            parse_group(v, &msg_type, &fld, &mut msg.body, dd)?;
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

// Post-parse sweep over every field in the message — header, body, trailer, and every group
// instance at any depth (FieldMap::iter recurses) — running two per-value checks on each:
// its value parses as the tag's declared type, and (if the tag is an enum) its value is in
// the allowed set. Emits IncorrectDataFormatForValue / ValueOutOfRange.
fn validate_field_values(message: &Message, dd: &DataDictionary) -> SessionResult<()> {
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
fn validate_tag_for_msgtype(tag: u32, msg_type: &str, dd: &DataDictionary) -> SessionResult<()> {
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
fn validate_known_msg_type(msg_type: &str, dd: &DataDictionary) -> SessionResult<()> {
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
fn validate_tag_for_duplicacy(tag: u32, field_map: &FieldMap) -> SessionResult<()> {
    // A repeating-group count tag also lands in `fields` (set_group calls set_field), so this
    // one check covers both plain fields and a duplicated group count tag — no separate
    // `field_map.group` lookup needed.
    if field_map.fields.contains_key(&tag) {
        return Err(SessionRejectError::TagAppearsMoreThanOnce { tag });
    }
    Ok(())
}

// A header field appearing after the body has started is an ordering violation -> the body has
// already consumed every header field in parse_header, so this is not a hand-off signal (that's
// the trailer case) but a genuine out-of-order field. -> TagSpecifiedOutOfOrder (373=14).
fn validate_body_field(tag: u32, dd: &DataDictionary) -> SessionResult<()> {
    if dd.is_header_field(tag) {
        return Err(SessionRejectError::TagSpecifiedOutOfOrder { tag });
    }
    Ok(())
}

// The trailer is the last section, so any field here that isn't a declared trailer field is
// out of order (there's no next section to hand it off to). -> TagSpecifiedOutOfOrder (373=14).
fn validate_trailer_field(tag: u32, dd: &DataDictionary) -> SessionResult<()> {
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
fn validate_tag_for_value_range(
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
fn validate_tag_value_for_type(tag: u32, value: &String, dd: &DataDictionary) -> SessionResult<()> {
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
fn validate_required_tag_missing(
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

#[cfg(test)]
mod message_test {
    use super::*;
    #[cfg(test)]
    use crate::core::dictionary::*;
    use crate::errors::SessionRejectError;
    use assert_matches::*;
    use lazy_static::*;
    use rust_decimal::Decimal;

    const MSG_STR: &str = "8=FIX.4.3|9=72|35=A|34=0|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|98=0|108=30|10=004|";
    lazy_static! {
        static ref DD: DataDictionary = DataDictionary::from_xml("resources/FIX43.xml");
    }

    fn soh_replaced_str(s: &str) -> String {
        let mut buff = [0u8; 1];
        s.replace('|', SOH.encode_utf8(&mut buff))
    }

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
        let msg =
            Message::from_str(&soh_replaced_str(nos), &DD).expect("valid multi-value ExecInst");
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
        assert_matches!(
            msg.unwrap_err(),
            SessionRejectError::IncorrectDataFormatForValue { tag: 108 }
        );
    }

    #[test]
    fn msg_test_header_seqnum_with_plus_sign_is_rejected() {
        // MsgSeqNum(34, SEQNUM) = +1: the header goes through the same check.
        let logon = "8=FIX.4.3|9=73|35=A|34=+1|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|98=0|108=30|10=049|";
        let msg = Message::from_str(&soh_replaced_str(logon), &DD);
        assert_matches!(
            msg.unwrap_err(),
            SessionRejectError::IncorrectDataFormatForValue { tag: 34 }
        );
    }

    #[test]
    fn msg_test_int_beyond_i64_is_rejected() {
        // Valid int syntax, 20 digits: fails the i64 range check that follows `is_fix_int`.
        let logon = "8=FIX.4.3|9=90|35=A|34=1|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|98=0|108=99999999999999999999|10=022|";
        let msg = Message::from_str(&soh_replaced_str(logon), &DD);
        assert_matches!(
            msg.unwrap_err(),
            SessionRejectError::IncorrectDataFormatForValue { tag: 108 }
        );
    }

    #[test]
    fn msg_test_int_with_leading_zeros_is_accepted() {
        // Spec: "int values may contain leading zeros (e.g. 00023 = 23)".
        let logon = "8=FIX.4.3|9=75|35=A|34=1|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|98=0|108=00030|10=152|";
        let msg =
            Message::from_str(&soh_replaced_str(logon), &DD).expect("leading zeros are valid");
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
        assert_matches!(
            msg.unwrap_err(),
            SessionRejectError::IncorrectDataFormatForValue { tag: 453 }
        );
    }

    #[test]
    fn msg_test_data_length_with_plus_sign_is_rejected() {
        // RawDataLength(95) = +4 before RawData(96) = abcd (4 bytes, so only the `+` is wrong).
        let logon = "8=FIX.4.3|9=86|35=A|34=1|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|98=0|108=30|95=+4|96=abcd|10=076|";
        let msg = Message::from_str(&soh_replaced_str(logon), &DD);
        assert_matches!(
            msg.unwrap_err(),
            SessionRejectError::IncorrectDataFormatForValue { tag: 95 }
        );
    }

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
        assert_matches!(
            msg.unwrap_err(),
            SessionRejectError::RepeatingGroupsOutOfOrder { tag: 270 }
        );
    }

    #[test]
    fn msg_test_tag_specified_without_value() {
        // Audit gap: TagSpecifiedWithoutValue (373=4). HeartBtInt(108) with an empty value. The
        // tokenizer in from_str catches this before from_vec, so BodyLength/CheckSum are irrelevant.
        let logon = "8=FIX.4.3|9=60|35=A|34=1|49=BANZAI|52=20221006-08:43:36.522|56=FIXIMULATOR|108=|10=000|";
        let msg = Message::from_str(&soh_replaced_str(logon), &DD);
        assert!(msg.is_err());
        assert_matches!(
            msg.unwrap_err(),
            SessionRejectError::TagSpecifiedWithoutValue { tag: 108 }
        );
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
        assert!(
            Message::from_str(&wire, &DD).is_err(),
            "data field without its length must reject"
        );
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

    // ------------------------------------------------------------------------------------------
    // Serialization / write path (Display + set_body_len + set_checksum + field ordering).
    //
    // These build a message via the setter/group API (NOT by parsing) and assert the emitted
    // wire form — the round-trip tests above only ever re-serialize a *parsed* message, so the
    // build path's ordering, body-length and checksum computation were untested.
    //
    // BodyLength(9) and CheckSum(10) are cross-checked by an **independent positional oracle**
    // that recomputes them straight from the emitted bytes per the FIX definition, rather than
    // re-running the engine's own arithmetic:
    //   - BodyLength = byte count from the first byte after BodyLength's SOH up to and including
    //     the SOH immediately preceding CheckSum.
    //   - CheckSum = sum of every byte up to (and including) that SOH, mod 256, zero-padded to 3.
    // ------------------------------------------------------------------------------------------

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
        let embedded_len: usize =
            field_value(wire, 9).expect("9 present").parse().expect("9 numeric");
        assert_eq!(embedded_len, oracle_body_length(wire), "BodyLength(9) mismatch: {wire:?}");
        let embedded_cksum = field_value(wire, 10).expect("10 present");
        assert_eq!(
            embedded_cksum,
            format!("{:03}", oracle_checksum(wire)),
            "CheckSum(10) mismatch: {wire:?}"
        );
    }

    // (a) Scalar-only: header order + body length + checksum from a built message.
    #[test]
    fn serialize_scalar_only_orders_header_and_computes_len_checksum() {
        // Insert header fields in scrambled order. Only 8/9/35 are order-pinned (Message::new's
        // field_order); the remaining header fields keep INSERTION order, body fields likewise,
        // and CheckSum is last.
        let mut msg = Message::new();
        msg.set_header_field(49, "BANZAI");
        msg.set_header_field(56, "FIXIMULATOR");
        msg.set_header_field(34, "0");
        msg.set_header_field(52, "20221006-08:43:36.522");
        msg.set_header_field(35, "A"); // inserted late — must still lead (after 8,9)
        msg.set_header_field(8, "FIX.4.3"); // inserted late — must be first
        msg.set_body_field(98, "0");
        msg.set_body_field(108, "30");
        msg.set_body_len();
        msg.set_checksum();

        let wire = msg.to_string();
        // 8,9,35 pinned first; then 49,56,34,52 in insertion order; body 98,108; CheckSum last.
        assert_eq!(tags_in_order(&wire), vec![8, 9, 35, 49, 56, 34, 52, 98, 108, 10]);
        assert_wire_self_consistent(&wire);
    }

    // (b) Hypothetical message with an explicitly declared field order for some tags.
    #[test]
    fn serialize_respects_declared_field_order_unranked_last() {
        // Declare a body field order for 55/44/40; insert them scrambled and interleave unranked
        // tags (58/59). Ranked tags emit in the declared order; unranked sort after, keeping
        // their insertion order (field_rank -> usize::MAX, stable sort).
        let mut msg = Message::new();
        msg.set_header_field(8, "FIX.4.3");
        msg.set_header_field(35, "X");
        msg.set_body_field(40, "2"); // ranked #3
        msg.set_body_field(58, "note"); // unranked
        msg.set_body_field(55, "MSFT"); // ranked #1
        msg.set_body_field(59, "0"); // unranked
        msg.set_body_field(44, "10"); // ranked #2
        msg.body_mut().set_field_order(&[55, 44, 40]);
        msg.set_body_len();
        msg.set_checksum();

        let wire = msg.to_string();
        assert_eq!(tags_in_order(&wire), vec![8, 9, 35, 55, 44, 40, 58, 59, 10]);
        assert_wire_self_consistent(&wire);
    }

    // (c) One level of repeating group: count tag precedes the flattened instances.
    #[test]
    fn serialize_one_level_group_count_then_instances() {
        // MarketDataSnapshotFullRefresh-ish: NoMDEntries(268), delimiter MDEntryType(269).
        let mut msg = Message::new();
        msg.set_header_field(8, "FIX.4.3");
        msg.set_header_field(35, "W");
        msg.set_body_field(55, "MSFT");
        {
            let group = msg.body_mut().set_group(268, 2, &[269, 270, 271]);
            group[0].set_field(269, "0");
            group[0].set_field(270, "93.25");
            group[0].set_field(271, "100");
            group[1].set_field(269, "1");
            group[1].set_field(270, "93.30");
            group[1].set_field(271, "200");
        }
        msg.set_body_len();
        msg.set_checksum();

        let wire = msg.to_string();
        // Count 268 emitted, then each instance flattened delimiter-first, in order.
        assert_eq!(tags_in_order(&wire), vec![8, 9, 35, 55, 268, 269, 270, 271, 269, 270, 271, 10]);
        assert_eq!(field_value(&wire, 268).as_deref(), Some("2"));
        // Self-consistency proves body_len/checksum counted the group bytes too.
        assert_wire_self_consistent(&wire);
    }

    // (c-edge) A group with no instances added never appears on the wire.
    #[test]
    fn serialize_group_never_populated_emits_no_count() {
        let mut msg = Message::new();
        msg.set_header_field(8, "FIX.4.3");
        msg.set_header_field(35, "W");
        msg.set_body_field(55, "MSFT");
        msg.set_body_len();
        msg.set_checksum();

        let wire = msg.to_string();
        assert_eq!(tags_in_order(&wire), vec![8, 9, 35, 55, 10]);
        assert!(!tags_in_order(&wire).contains(&268));
        assert_wire_self_consistent(&wire);
    }

    // (c-edge) Pin current behavior: set_group(_, 0, _) still writes a bare "268=0" with no
    // instances. FIX normally omits a zero-count group — flagged for the set_group hardening
    // follow-up (design log D9). This test documents today's behavior so a future fix is a
    // deliberate change, not a silent one.
    #[test]
    fn serialize_group_count_zero_emits_bare_count_field() {
        let mut msg = Message::new();
        msg.set_header_field(8, "FIX.4.3");
        msg.set_header_field(35, "W");
        msg.body_mut().set_group(268, 0, &[269, 270, 271]);
        msg.set_body_len();
        msg.set_checksum();

        let wire = msg.to_string();
        assert_eq!(field_value(&wire, 268).as_deref(), Some("0"));
        assert_eq!(tags_in_order(&wire), vec![8, 9, 35, 268, 10]);
        assert_wire_self_consistent(&wire);
    }

    // (d) Nested repeating groups: NoQuoteSets(296)/QuoteSetID(302) containing NoQuoteEntries(295).
    #[test]
    fn serialize_nested_groups_orders_counts_and_instances() {
        // MassQuote (35=i). Outer instance carries scalars (302,304) then the nested group (295).
        let mut msg = Message::new();
        msg.set_header_field(8, "FIX.4.3");
        msg.set_header_field(35, "i");
        msg.set_body_field(117, "Q1");
        {
            let sets = msg.body_mut().set_group(296, 1, &[302, 304, 295]);
            let set0 = &mut sets[0];
            set0.set_field(302, "SET-A");
            set0.set_field(304, "2"); // TotQuoteEntries
            let entries = set0.set_group(295, 2, &[299, 132]);
            entries[0].set_field(299, "E0");
            entries[0].set_field(132, "1.2345");
            entries[1].set_field(299, "E1");
            entries[1].set_field(132, "1.2360");
        }
        msg.set_body_len();
        msg.set_checksum();

        let wire = msg.to_string();
        // outer count 296 -> set instance (302,304, nested count 295 -> its instances) -> CheckSum
        assert_eq!(
            tags_in_order(&wire),
            vec![8, 9, 35, 117, 296, 302, 304, 295, 299, 132, 299, 132, 10]
        );
        assert_eq!(field_value(&wire, 296).as_deref(), Some("1"));
        assert_eq!(field_value(&wire, 295).as_deref(), Some("2"));
        assert_wire_self_consistent(&wire);
    }

    // ---- Group building: instances carry the dictionary field order ------------------------
    // FIX 4.3 Vol 1 §4: fields inside a repeating group must be in the order of the message
    // definition, delimiter first. The builders (`set_group`, `add_group_instance`) take that
    // order and set it on every instance they create, so an instance serializes in it whatever
    // order its fields were set in. Every test below sets fields *scrambled* (delimiter last),
    // since a test that sets them in order would pass even with no ordering at all.

    // NoMDEntries(268) in MarketDataSnapshotFullRefresh(W), per resources/FIX43.xml:
    // MDEntryType(269, delimiter), MDEntryPx(270), Currency(15), MDEntrySize(271), ...
    const MD_ENTRY_ORDER: &[u32] = &[269, 270, 15, 271];

    // Stamp BodyLength/CheckSum and serialize a built W message.
    fn finish_w(mut msg: Message) -> String {
        msg.set_body_len();
        msg.set_checksum();
        msg.to_string()
    }

    fn new_w() -> Message {
        let mut msg = Message::new();
        msg.set_header_field(8, "FIX.4.3");
        msg.set_header_field(35, "W");
        msg
    }

    // add_group_instance, one instance: delimiter set last still goes first.
    #[test]
    fn add_group_instance_orders_scrambled_setters() {
        let mut msg = new_w();
        let e = msg.body_mut().add_group_instance(268, MD_ENTRY_ORDER);
        e.set_field(271, "100");
        e.set_field(270, "93.25");
        e.set_field(269, "0");

        let wire = finish_w(msg);
        assert_eq!(tags_in_order(&wire), vec![8, 9, 35, 268, 269, 270, 271, 10]);
        assert_eq!(field_value(&wire, 268).as_deref(), Some("1"));
        assert_wire_self_consistent(&wire);
    }

    // add_group_instance, many instances, each scrambled differently: every instance is
    // ordered on its own, and the count tracks the instances.
    #[test]
    fn add_group_instance_orders_each_instance() {
        let mut msg = new_w();
        {
            let e = msg.body_mut().add_group_instance(268, MD_ENTRY_ORDER);
            e.set_field(270, "93.25");
            e.set_field(269, "0");
        }
        {
            let e = msg.body_mut().add_group_instance(268, MD_ENTRY_ORDER);
            e.set_field(271, "200");
            e.set_field(15, "USD");
            e.set_field(269, "1");
        }

        let wire = finish_w(msg);
        assert_eq!(tags_in_order(&wire), vec![8, 9, 35, 268, 269, 270, 269, 15, 271, 10]);
        assert_eq!(field_value(&wire, 268).as_deref(), Some("2"));
        assert_wire_self_consistent(&wire);
    }

    // The Message wrapper delegates to the body's add_group_instance (same ordering).
    #[test]
    fn add_body_group_instance_orders_scrambled_setters() {
        let mut msg = new_w();
        let e = msg.add_body_group_instance(268, MD_ENTRY_ORDER);
        e.set_field(270, "93.25");
        e.set_field(269, "0");

        let wire = finish_w(msg);
        assert_eq!(tags_in_order(&wire), vec![8, 9, 35, 268, 269, 270, 10]);
    }

    // set_group(n): every pre-allocated instance carries the order (regression: instances
    // were once created without it, so setter order leaked onto the wire).
    #[test]
    fn set_group_orders_scrambled_setters_in_every_instance() {
        let mut msg = new_w();
        {
            let group = msg.body_mut().set_group(268, 2, MD_ENTRY_ORDER);
            group[0].set_field(271, "100");
            group[0].set_field(269, "0");
            group[1].set_field(15, "USD");
            group[1].set_field(270, "93.30");
            group[1].set_field(269, "1");
        }

        let wire = finish_w(msg);
        assert_eq!(tags_in_order(&wire), vec![8, 9, 35, 268, 269, 271, 269, 270, 15, 10]);
        assert_wire_self_consistent(&wire);
    }

    // order[0] is the group's delimiter, for both builders.
    #[test]
    fn builders_take_delimiter_from_order_first() {
        let mut fm = FieldMap::new();
        fm.set_group(268, 1, MD_ENTRY_ORDER);
        assert_eq!(fm.get_group(268).unwrap().delim(), 269);

        let mut fm = FieldMap::new();
        fm.add_group_instance(296, &[302, 304, 295]);
        assert_eq!(fm.get_group(296).unwrap().delim(), 302);
    }

    // A tag not in `order` (e.g. a counterparty's custom field) sorts after the ordered ones,
    // keeping its insertion order relative to other unlisted tags.
    #[test]
    fn group_instance_tag_not_in_order_goes_last() {
        let mut msg = new_w();
        let e = msg.body_mut().add_group_instance(268, MD_ENTRY_ORDER);
        e.set_field(9001, "custom-a");
        e.set_field(270, "93.25");
        e.set_field(9000, "custom-b");
        e.set_field(269, "0");

        let wire = finish_w(msg);
        assert_eq!(tags_in_order(&wire), vec![8, 9, 35, 268, 269, 270, 9001, 9000, 10]);
    }

    // The order is the caller's: a different one (e.g. from a custom dictionary) is honoured.
    // The delimiter still comes from order[0].
    #[test]
    fn group_instance_follows_caller_supplied_order() {
        let mut msg = new_w();
        let e = msg.body_mut().add_group_instance(268, &[269, 9000, 271, 270]);
        e.set_field(270, "93.25");
        e.set_field(271, "100");
        e.set_field(9000, "custom");
        e.set_field(269, "0");

        let wire = finish_w(msg);
        assert_eq!(tags_in_order(&wire), vec![8, 9, 35, 268, 269, 9000, 271, 270, 10]);
    }

    // Existing group (state axis): an instance added to a group made by set_group gets the
    // order it is given, the group keeps its delimiter, and the count includes it.
    #[test]
    fn add_group_instance_to_existing_group_orders_new_instance() {
        let mut msg = new_w();
        {
            let group = msg.body_mut().set_group(268, 1, MD_ENTRY_ORDER);
            group[0].set_field(270, "93.25");
            group[0].set_field(269, "0");
        }
        {
            let e = msg.body_mut().add_group_instance(268, MD_ENTRY_ORDER);
            e.set_field(271, "200");
            e.set_field(269, "1");
        }

        assert_eq!(msg.body().get_group(268).unwrap().delim(), 269);
        let wire = finish_w(msg);
        assert_eq!(tags_in_order(&wire), vec![8, 9, 35, 268, 269, 270, 269, 271, 10]);
        assert_eq!(field_value(&wire, 268).as_deref(), Some("2"));
        assert_wire_self_consistent(&wire);
    }

    // Nested groups: the inner group is created *before* the outer instance's scalars, so its
    // position on the wire comes only from its count tag's (295) place in the outer order.
    // Inner instances are ordered by their own order. MassQuote-shaped: NoQuoteSets(296) ->
    // QuoteSetID(302), TotQuoteEntries(304), NoQuoteEntries(295) -> QuoteEntryID(299), BidPx(132).
    #[test]
    fn nested_group_built_out_of_order_serializes_in_order() {
        let mut msg = Message::new();
        msg.set_header_field(8, "FIX.4.3");
        msg.set_header_field(35, "i");
        {
            let set = msg.body_mut().add_group_instance(296, &[302, 304, 295]);
            {
                let entry = set.add_group_instance(295, &[299, 132]);
                entry.set_field(132, "1.2345");
                entry.set_field(299, "E0");
            }
            {
                let entry = set.add_group_instance(295, &[299, 132]);
                entry.set_field(132, "1.2360");
                entry.set_field(299, "E1");
            }
            set.set_field(304, "2");
            set.set_field(302, "SET-A");
        }

        let wire = finish_w(msg);
        assert_eq!(
            tags_in_order(&wire),
            vec![8, 9, 35, 296, 302, 304, 295, 299, 132, 299, 132, 10]
        );
        assert_eq!(field_value(&wire, 295).as_deref(), Some("2"));
        assert_wire_self_consistent(&wire);
    }

    // Parsed path: parse_group gives each instance the dictionary order (via set_group), so a
    // field added to a parsed instance lands in its dictionary position, not at the end.
    // Currency(15) sits between MDEntryPx(270) and MDEntrySize(271) in NoMDEntries.
    // Fixture: the W from msg_test_repeating_group_member_tags_are_not_duplicates (parses).
    #[test]
    fn parsed_group_instance_keeps_order_when_field_added() {
        let w = "8=FIX.4.3|9=134|35=W|34=2|49=GEMINI|52=20180425-17:51:40.787|56=TRADEBOTMD002|55=BTCUSD|262=2|268=2|269=0|270=8490.07|271=10|269=1|270=8519.57|271=20|10=012|";
        let mut msg = Message::from_str(&soh_replaced_str(w), &DD).expect("fixture parses");
        msg.body_mut().get_group_mut(268).unwrap()[0].set_field(15, "USD");

        let wire = finish_w(msg);
        let tags = tags_in_order(&wire);
        let from_count = &tags[tags.iter().position(|&t| t == 268).unwrap()..];
        assert_eq!(from_count, [268, 269, 270, 15, 271, 269, 270, 271, 10]);
        assert_wire_self_consistent(&wire);
    }

    // Negative: an empty order has no delimiter. Both builders refuse it loudly.
    #[test]
    #[should_panic(expected = "add_group_instance: order must not be empty")]
    fn add_group_instance_empty_order_panics() {
        FieldMap::new().add_group_instance(268, &[]);
    }

    #[test]
    #[should_panic(expected = "set_group: order must not be empty")]
    fn set_group_empty_order_panics() {
        FieldMap::new().set_group(268, 1, &[]);
    }

    // (pin) set_group is additive, not idempotent: a second call on the same group appends
    // more instances while the count field says only the latest `n`. Documented on set_group;
    // pinned so making it idempotent later (design log D9 follow-up) is a deliberate change.
    #[test]
    fn set_group_twice_appends_and_desyncs_count() {
        let mut fm = FieldMap::new();
        fm.set_group(268, 2, MD_ENTRY_ORDER);
        fm.set_group(268, 1, MD_ENTRY_ORDER);
        assert_eq!(fm.get_group(268).unwrap().size(), 3);
        assert_eq!(fm.get_field::<u32>(268).unwrap(), 1);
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
}
