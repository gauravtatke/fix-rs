use crate::convert::{FromFix, IntoFix};
use crate::errors::FieldError;
use getset::{CopyGetters, Getters};
use indexmap::IndexMap;
use std::collections::HashMap;
use std::fmt::Display;
use std::ops::{Index, IndexMut};

use super::SOH;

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

    pub(super) fn with_field_order(field_order: &[u32]) -> Self {
        Self {
            field_order: field_order.to_vec(),
            ..Default::default()
        }
    }

    // Insert a pre-built field. Private: only the parser (which already holds a
    // StringField) and the ergonomic `set_field` below use it — callers build fields
    // via `set_field(tag, value)`.
    pub(super) fn insert_field(&mut self, field: StringField) {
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
    #[getset(get_copy = "pub(super)")]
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
