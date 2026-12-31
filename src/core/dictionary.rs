use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::iter::Iterator;
use std::{fmt, fs, path::Path, str::FromStr};

use crate::errors::*;
use getset::{CopyGetters, Getters};
use indexmap::IndexSet;
use roxmltree::{Document, Node};

pub(super) type NodeMap<'a, 'i> = HashMap<String, Node<'a, 'i>>;
pub(super) type DictResult<T> = Result<T, XmlError>;

pub(crate) const HEADER_ID: &str = "header";
pub(crate) const TRAILER_ID: &str = "trailer";

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum FixType {
    Char,
    Boolean,
    Data,
    Float,
    Amt,
    Percentage,
    Price,
    PriceOffset,
    Qty,
    Int,
    Length,
    NumInGroup,
    Seqnum,
    Tagnum,
    Str,
    Country,
    Currency,
    Exchange,
    LocalMktDate,
    MonthYear,
    MultipleValueString,
    UtcDate,
    UtcTimeOnly,
    UtcTimestamp,
    DayOfMonth,
    Unknown,
}

impl FromStr for FixType {
    type Err = Infallible;
    fn from_str(s: &str) -> Result<Self, Infallible> {
        let value = match s {
            "CHAR" => FixType::Char,
            "BOOLEAN" => FixType::Boolean,
            "DATA" => FixType::Data,
            "FLOAT" => FixType::Float,
            "AMT" => FixType::Amt,
            "PERCENTAGE" => FixType::Percentage,
            "PRICE" => FixType::Price,
            "PRICEOFFSET" => FixType::PriceOffset,
            "QTY" => FixType::Qty,
            "INT" => FixType::Int,
            "LENGTH" => FixType::Length,
            "NUMINGROUP" => FixType::NumInGroup,
            "SEQNUM" => FixType::Seqnum,
            "TAGNUM" => FixType::Tagnum,
            "STRING" => FixType::Str,
            "COUNTRY" => FixType::Country,
            "CURRENCY" => FixType::Currency,
            "EXCHANGE" => FixType::Exchange,
            "LOCALMKTDATE" => FixType::LocalMktDate,
            "MONTHYEAR" => FixType::MonthYear,
            "MULTIPLEVALUESTRING" => FixType::MultipleValueString,
            "UTCDATE" => FixType::UtcDate,
            "UTCTIMEONLY" => FixType::UtcTimeOnly,
            "UTCTIMESTAMP" => FixType::UtcTimestamp,
            "DAYOFMONTH" => FixType::DayOfMonth,
            _ => FixType::Unknown,
        };
        Ok(value)
    }
}

impl fmt::Display for FixType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ftype = match self {
            FixType::Char => "CHAR",
            FixType::Boolean => "BOOLEAN",
            FixType::Data => "DATA",
            FixType::Float => "FLOAT",
            FixType::Amt => "AMT",
            FixType::Percentage => "PERCENTAGE",
            FixType::Price => "PRICE",
            FixType::PriceOffset => "PRICEOFFSET",
            FixType::Qty => "QTY",
            FixType::Int => "INT",
            FixType::Length => "LENGTH",
            FixType::NumInGroup => "NUMINGROUP",
            FixType::Seqnum => "SEQNUM",
            FixType::Tagnum => "TAGNUM",
            FixType::Str => "STRING",
            FixType::Country => "COUNTRY",
            FixType::Currency => "CURRENCY",
            FixType::Exchange => "EXCHANGE",
            FixType::LocalMktDate => "LOCALMKTDATE",
            FixType::MonthYear => "MONTHYEAR",
            FixType::MultipleValueString => "MULTIPLEVALUESTRING",
            FixType::UtcDate => "UTCDATE",
            FixType::UtcTimeOnly => "UTCTIMEONLY",
            FixType::UtcTimestamp => "UTCTIMESTAMP",
            FixType::DayOfMonth => "DAYOFMONTH",
            FixType::Unknown => "UNKNOWN",
        };
        write!(f, "{}", ftype)
    }
}

#[derive(Debug, Default, Clone)]
pub struct DataDictionary {
    begin_string: String, // FIX version this dictionary describes, e.g. "FIX.4.3"
    pub(super) fields_by_tag: HashMap<u32, String>, // tag -> field name, e.g. 35 -> "MsgType"
    pub(super) fields_by_name: HashMap<String, u32>, // field name -> tag, e.g. "MsgType" -> 35 (reverse of fields_by_tag)
    field_values: HashMap<u32, HashSet<String>>, // tag -> allowed enum values, e.g. 54 -> {"1","2"}; 35 -> all valid MsgType codes
    pub(super) field_type: HashMap<u32, FixType>, // tag -> FIX data type, e.g. 44 -> Price
    // mapping of msg_type -> group field. i.e "D" -> <78, 386>
    // {"D" -> {78 -> NoAllocsGroupInfo, 386 -> NoTradingSessionGroupInfo}}
    groups: HashMap<String, HashMap<u32, GroupInfo>>, // can have "header" -> {..}
    fields_order: IndexSet<u32>, // fields of message. mostly useful in group's dd for field order
    pub(super) types: HashMap<String, String>, // "NewOrderSingle" -> "D"
    pub(super) category: HashMap<String, String>, // "D" -> "app"
    pub(super) msg_fields: HashMap<String, HashSet<u32>>, // "D" -> <44, 54, ...>, "header" -> <..>
    pub(super) msg_required_fields: HashMap<String, HashSet<u32>>, // msg_type -> required tags, e.g. "D" -> <11, 21, 54, ...> (subset of msg_fields)
}

impl DataDictionary {
    pub fn from_xml<P: AsRef<Path>>(xml_file: P) -> Self {
        let file_data = fs::read_to_string(xml_file).expect("xml file open/read error");
        DataDictionary::from_str(&file_data).unwrap()
    }

    pub fn get_field_type(&self, tag: u32) -> Option<&FixType> {
        self.field_type.get(&tag)
    }

    pub fn get_field_values(&self, tag: u32) -> Option<&HashSet<String>> {
        self.field_values.get(&tag)
    }

    pub fn get_msg_required_field(&self, msg_type: &str) -> Option<&HashSet<u32>> {
        self.msg_required_fields.get(msg_type)
    }

    pub fn get_msg_fields(&self, msg_type: &str) -> Option<&HashSet<u32>> {
        self.msg_fields.get(msg_type)
    }

    pub fn is_msg_group(&self, msg_type: &str, tag: u32) -> bool {
        self.groups.get(msg_type).and_then(|val_map| val_map.get(&tag)).is_some()
    }

    pub fn get_msg_group(&self, msg_type: &str, tag: u32) -> Option<&GroupInfo> {
        self.groups.get(msg_type).and_then(|gi| gi.get(&tag))
    }

    pub fn get_ordered_fields(&self) -> Vec<u32> {
        self.fields_order.iter().copied().collect::<Vec<u32>>()
    }

    pub fn is_msg_field(&self, msg_type: &str, tag: u32) -> bool {
        self.msg_fields.get(msg_type).and_then(|val| val.get(&tag)).is_some()
    }

    /// Whether `msg_type` is a message type the spec defines — i.e. whether it is one of the
    /// enumerated `<value>`s declared for MsgType (tag 35) in the dictionary XML.
    ///
    /// This is really the same "is this value in the allowed set for this tag" test that
    /// `validate_tag_for_value_range` applies to every enum field; tag 35 just gets its own
    /// dedicated predicate because an out-of-set MsgType is rejected with its own reason
    /// (`InvalidMessageType`, 373=11), not the generic `ValueOutOfRange` (373=5), and because
    /// the check has to run in `parse_body` *before* the body-field loop — otherwise an unknown
    /// message type is mislabelled as `TagNotDefinedForMsgType` on its first body field, and the
    /// generic range sweep (which runs last) is never reached.
    pub fn is_valid_msg_type(&self, msg_type: &str) -> bool {
        self.field_values.get(&35).and_then(|val| val.get(msg_type)).is_some()
    }

    pub fn is_msg_req_field(&self, msg_type: &str, tag: u32) -> bool {
        self.msg_required_fields.get(msg_type).and_then(|val| val.get(&tag)).is_some()
    }

    // if field_type is present then it is valid
    pub fn is_valid_field(&self, tag: u32) -> bool {
        self.get_field_type(tag).is_some()
    }

    pub fn is_data_field(&self, tag: u32) -> bool {
        self.get_field_type(tag) == Some(&FixType::Data)
    }

    pub fn get_data_len_field(&self, tag: u32) -> Option<u32> {
        if self.is_data_field(tag) {
            // return tag number containing length
            if tag == 89 {
                // anomaly, tag 89 length is contained in tag 93
                return Some(93);
            }
            // otherwise length tag always precedes the data field
            return Some(tag - 1);
        }
        None
    }

    pub fn is_trailer_field(&self, tag: u32) -> bool {
        self.is_msg_field(TRAILER_ID, tag)
    }

    pub fn is_header_field(&self, tag: u32) -> bool {
        self.is_msg_field(HEADER_ID, tag)
    }

    /***************************************************************************************/
    /*********************** ALL PRIVATE METHODS BELOW *************************************/
    /***************************************************************************************/
    fn set_field_name_number_type(&mut self, name: &str, number: u32, ty: &str) -> DictResult<()> {
        if self.fields_by_name.contains_key(name) || self.fields_by_tag.contains_key(&number) {
            // return error
            return Err(XmlError::DuplicateField(format!("{}={}", name, number)));
        }
        self.fields_by_name.insert(name.to_string(), number);
        self.fields_by_tag.insert(number, name.to_string());
        self.field_type.entry(number).or_insert_with(|| FixType::from_str(ty).unwrap());
        Ok(())
    }

    fn set_field_values(&mut self, fnumber: u32, values: HashSet<String>) {
        self.field_values.entry(fnumber).or_insert(values);
    }

    fn add_fields(&mut self, field: u32) {
        // this adds field to fields indexSet which in turn helps provides field order
        // field order only important for groups, not messages
        self.fields_order.insert(field);
    }

    fn set_msg_name_type_cat(
        &mut self,
        msg_name: &str,
        msg_type: &str,
        cat: &str,
    ) -> DictResult<()> {
        if self.category.contains_key(msg_type) || self.types.contains_key(msg_name) {
            return Err(XmlError::DuplicateMessage(msg_name.to_string()));
        }
        self.types.insert(msg_name.to_string(), msg_type.to_string());
        self.category.insert(msg_type.to_string(), cat.to_string());
        Ok(())
    }

    fn set_field_for(&mut self, msg_type: &str, fnum: u32, required: bool) -> DictResult<()> {
        let msg_fields = self.msg_fields.entry(msg_type.to_string()).or_default();
        if msg_fields.contains(&fnum) {
            return Err(XmlError::DuplicateField(format!(
                "field {} in message {}",
                fnum, msg_type
            )));
        }
        msg_fields.insert(fnum);
        if required {
            self.msg_required_fields.entry(msg_type.to_owned()).or_default().insert(fnum);
        }
        Ok(())
    }

    fn set_group_info(&mut self, msg_type: &str, grp_num: u32, info: GroupInfo) {
        // msg_type is value of 35 tag i.e. "D" or "AE" etc
        // for headers, its literal `header`
        self.groups.entry(msg_type.to_string()).or_default().insert(grp_num, info);
    }

    pub(super) fn get_field_num(&self, fname: &str) -> Option<u32> {
        self.fields_by_name.get(fname).copied()
    }

    pub(super) fn add_fields_and_values(&mut self, fields: Node) -> DictResult<()> {
        for field_node in
            fields.children().filter(|node| node.is_element() && node.has_tag_name("field"))
        {
            let name = get_name_attr(&field_node)?;
            let number = get_number_attr(&field_node)?;
            let typ = get_attribute("type", &field_node)?;
            self.set_field_name_number_type(name, number, typ)?;
            let values = get_field_values(&field_node)?;
            if !values.is_empty() {
                self.set_field_values(number, values);
            }
        }
        Ok(())
    }

    #[inline]
    fn add_fields_to(
        &mut self,
        msg_type: &str,
        field_name: &str,
        is_required: bool,
        doc: &Document,
    ) -> DictResult<u32> {
        let field_number = lookup_field_num_with_name(field_name, doc)?;
        self.set_field_for(msg_type, field_number, is_required)?;
        self.add_fields(field_number);
        Ok(field_number)
    }

    fn add_xml_group(
        &mut self,
        msg_type: &str,
        group_node: &Node,
        is_required: bool,
        components: &NodeMap,
        doc: &Document,
    ) -> DictResult<()> {
        // process the group node and add fields, components, subgroup
        // for the message name and message type
        let mut group_dd = DataDictionary::default();
        let mut delimiter = 0u32;
        for grp_child in group_node.children().filter(|&n| n.is_element()) {
            let child_name = grp_child.tag_name().name();
            let first_field: u32 = match child_name {
                "field" => {
                    let fname = get_name_attr(&grp_child)?;
                    let required = get_required_attr(&grp_child)?;
                    // add this field to group_dd for the msg_name
                    // this field is required if group is required and field is required
                    let required = required && is_required;
                    group_dd.add_fields_to(msg_type, fname, required, doc)?
                }
                "component" => {
                    // this component fields are also added in group_dd for msg_name
                    let comp_name = get_name_attr(&grp_child)?;
                    let comp_required = get_required_attr(&grp_child)?;
                    // required attrib for processing componend does not depend on outer node
                    let comp_node = components
                        .get(comp_name)
                        .unwrap_or_else(|| panic!("msg: {}, comp: {}", msg_type, comp_name));
                    group_dd.add_xml_component(
                        msg_type,
                        comp_node,
                        comp_required,
                        components,
                        doc,
                    )?
                }
                "group" => {
                    // this is subgroup inside group
                    let sub_group_name = get_name_attr(&grp_child)?;
                    let sub_group_req = get_required_attr(&grp_child)?;
                    // this subgroup tag is req if parent is required otherwise not
                    let is_grp_req = sub_group_req && is_required;
                    // this subgroup fields should be added to group's dd but under msg_type
                    let field =
                        group_dd.add_fields_to(msg_type, sub_group_name, is_grp_req, doc)?;
                    // process group node separately to create GroupInfo
                    // and add it to group dd. Mapping should be with msg_type
                    // "required" for subgroup is processed independently of parent
                    group_dd.add_xml_group(msg_type, &grp_child, sub_group_req, components, doc)?;
                    field
                }
                _ => return Err(XmlError::UnknownXmlTag(child_name.to_string())),
            };
            if delimiter == 0 {
                delimiter = first_field;
            }
        }
        let group_info = GroupInfo {
            delimiter,
            data_dictionary: group_dd,
        };
        let group_name = get_name_attr(group_node)?;
        let group_tag = lookup_field_num_with_name(group_name, doc)?;
        self.set_group_info(msg_type, group_tag, group_info);
        Ok(())
    }

    fn add_xml_component(
        &mut self,
        msg_type: &str,
        comp_node: &Node,
        is_required: bool,
        components: &NodeMap,
        doc: &Document,
    ) -> DictResult<u32> {
        // first_field is the first field encountered in processing the node
        // it only useful for groups where this serves as the delimiter.
        let mut first_field = 0u32;
        for child in comp_node.children().filter(|n| n.is_element()) {
            let child_name = child.tag_name().name();
            let num = match child_name {
                "field" => {
                    let fname = get_name_attr(&child)?;
                    // if component is required and component's field is required
                    // then field is required for message
                    let required = get_required_attr(&child)? && is_required;
                    self.add_fields_to(msg_type, fname, required, doc)?
                }
                "component" => {
                    // most likely components do not contain components but
                    // adding this for completeness.
                    let is_comp_required = get_required_attr(&child)?;
                    let comp_name = get_name_attr(&child)?;
                    let comp_node = components
                        .get(comp_name)
                        .unwrap_or_else(|| panic!("msgtype {}, component {}", msg_type, comp_name));
                    // "required" attribute of each comp inside comp is treated independently
                    // it does no depend on outer component.
                    self.add_xml_component(msg_type, comp_node, is_comp_required, components, doc)?
                }
                "group" => {
                    // this group field is added to message fields
                    let group_name = get_name_attr(&child)?;
                    // "required" for group tag inside component is required if component is
                    // required otherwise group tag is added as not required.
                    let group_required = get_required_attr(&child)?;
                    let is_grp_req = group_required && is_required;
                    let field = self.add_fields_to(msg_type, group_name, is_grp_req, doc)?;
                    // process group node separately to create GroupInfo
                    // and add it to dd for the message. NOTE: while processing group, only group's
                    // "required" attrib is considered. it does not depend on outer node's required
                    self.add_xml_group(msg_type, &child, group_required, components, doc)?;
                    field
                }
                _ => return Err(XmlError::UnknownXmlTag(child_name.to_string())),
            };
            if first_field == 0 {
                first_field = num;
            }
        }
        Ok(first_field)
    }

    pub(super) fn add_all_xml_messages(
        &mut self,
        msgs_node: &Node,
        components: &NodeMap,
        doc: &Document,
    ) -> DictResult<()> {
        for m_node in msgs_node
            .children()
            .filter(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case("message"))
        {
            let message_name = get_name_attr(&m_node)?;
            let message_category = get_attribute("msgcat", &m_node)?;
            let message_type = get_attribute("msgtype", &m_node)?;
            self.set_msg_name_type_cat(message_name, message_type, message_category)?;
            self.add_xml_message(message_type, &m_node, components, doc)?;
        }
        Ok(())
    }

    fn add_xml_message(
        &mut self,
        msg_type: &str,
        node: &Node,
        components: &NodeMap,
        doc: &Document,
    ) -> DictResult<()> {
        // adding empty hashset for msg type so that any msg which does not have fields have
        // entres. for e.g. 35=n does not have any fields. All data is contained in header
        self.msg_fields.insert(msg_type.to_string(), HashSet::new());
        self.msg_required_fields.insert(msg_type.to_string(), HashSet::new());
        for child in node.children().filter(|n| n.is_element()) {
            let child_tag_name = child.tag_name().name();
            match child_tag_name {
                "field" => {
                    let fname = get_name_attr(&child)?;
                    let required = get_required_attr(&child)?;
                    self.add_fields_to(msg_type, fname, required, doc)?;
                }
                "component" => {
                    let comp_required = get_required_attr(&child)?;
                    let comp_name = get_name_attr(&child)?;
                    let comp_node = components
                        .get(comp_name)
                        .unwrap_or_else(|| panic!("msgtype {}, component {}", msg_type, comp_name));
                    self.add_xml_component(msg_type, comp_node, comp_required, components, doc)?;
                }
                "group" => {
                    // this group field is added to message fields
                    let group_name = get_name_attr(&child)?;
                    let group_required = get_required_attr(&child)?;
                    self.add_fields_to(msg_type, group_name, group_required, doc)?;
                    // process group node separately to create GroupInfo
                    // and add it to dd for the message type
                    self.add_xml_group(msg_type, &child, group_required, components, doc)?;
                }
                _ => return Err(XmlError::UnknownXmlTag(child_tag_name.to_string())),
            };
        }
        Ok(())
    }
}

impl FromStr for DataDictionary {
    type Err = XmlError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut dd = DataDictionary::default();
        let doc = Document::parse(s)?;
        let begin_string = get_begin_str_from_doc(doc.root_element())?;
        dd.begin_string = begin_string;

        let fields = lookup_node("fields", &doc)?;
        dd.add_fields_and_values(fields)?;

        let component_node = lookup_node("components", &doc)?;
        let component_map: NodeMap = get_component_nodes_by_name(component_node)?;

        let header_node = lookup_node(HEADER_ID, &doc)?;
        dd.add_xml_message(HEADER_ID, &header_node, &component_map, &doc)?;

        let trailer_node = lookup_node(TRAILER_ID, &doc)?;
        dd.add_xml_message(TRAILER_ID, &trailer_node, &component_map, &doc)?;

        let messages = lookup_node("messages", &doc)?;
        dd.add_all_xml_messages(&messages, &component_map, &doc)?;

        Ok(dd)
    }
}

#[derive(Debug, Default, Clone, Getters, CopyGetters)]
pub struct GroupInfo {
    #[getset(get_copy = "pub")]
    delimiter: u32,
    #[getset(get = "pub")]
    data_dictionary: DataDictionary,
}

/************************************************************************* */
/************* ALL XML PARSING RELATED CODE ********************************/
/************************************************************************* */
pub(super) fn get_attribute<'a>(attr: &str, node: &Node<'a, '_>) -> DictResult<&'a str> {
    let requested = match node.attribute(attr) {
        Some(atr) => {
            if atr.is_empty() {
                return Err(XmlError::AttributeNotFound(format!(
                    "empty {} in {}",
                    attr,
                    node.tag_name().name()
                )));
            } else {
                atr
            }
        }
        None => {
            return Err(XmlError::AttributeNotFound(format!(
                "{} in {}",
                attr,
                node.tag_name().name()
            )));
        }
    };
    Ok(requested)
}

pub(super) fn get_name_attr<'a>(node: &Node<'a, '_>) -> DictResult<&'a str> {
    get_attribute("name", node)
}

pub(super) fn get_required_attr(node: &Node) -> DictResult<bool> {
    let att = get_attribute("required", node)?;
    Ok(att.eq_ignore_ascii_case("Y"))
}

fn get_number_attr(node: &Node) -> DictResult<u32> {
    let number = get_attribute("number", node)?;
    match number.parse::<u32>() {
        Ok(n) => Ok(n),
        Err(e) => Err(XmlError::FieldNotParsed {
            source: e,
            field: number.to_string(),
        }),
    }
}

pub(super) fn get_begin_str_from_doc(root_node: Node) -> DictResult<String> {
    let dict_type = get_attribute("type", &root_node).unwrap_or("FIX");
    let major_version = get_attribute("major", &root_node)?;
    let minor_verion = get_attribute("minor", &root_node)?;
    Ok(format!("{}.{}.{}", dict_type, major_version, minor_verion))
}

pub(super) fn lookup_node<'a, 'input>(
    name: &str,
    document: &'a Document<'input>,
) -> DictResult<Node<'a, 'input>> {
    // find the node in the document with given name
    // NOTE: this searches in children, not in descendents
    document
        .root_element()
        .children()
        .find(|node| node.tag_name().name().eq_ignore_ascii_case(name))
        .ok_or_else(|| XmlError::XmlNodeNotFound(name.to_string()))
}

pub(super) fn get_component_nodes_by_name<'a, 'i>(
    components: Node<'a, 'i>,
) -> DictResult<NodeMap<'a, 'i>> {
    let mut cmap: HashMap<String, Node> = HashMap::new();
    for node in components.children().filter(|cnode| cnode.is_element()) {
        let cname = get_name_attr(&node)?;
        cmap.insert(cname.to_string(), node);
    }
    Ok(cmap)
}

fn lookup_field_num_with_name(field_name: &str, doc: &Document) -> DictResult<u32> {
    let fields = lookup_node("fields", doc)?;
    for node in fields.children().filter(|n| n.has_attribute("number") && n.has_attribute("name")) {
        let name = get_name_attr(&node)?;
        if name == field_name {
            let number = get_number_attr(&node)?;
            return Ok(number);
        }
    }
    Err(XmlError::XmlNodeNotFound(field_name.to_string()))
}

pub(super) fn get_field_values(node: &Node) -> DictResult<HashSet<String>> {
    let mut field_values = HashSet::new();
    for val_node in node.children().filter(|n| n.is_element() && n.has_tag_name("value")) {
        let value = get_attribute("enum", &val_node)?;
        if field_values.contains(value) {
            // duplicate value for this field
            return Err(XmlError::DuplicateField(format!(
                "value {} for field {}",
                value,
                get_name_attr(node)?
            )));
        }
        field_values.insert(value.to_string());
    }
    Ok(field_values)
}
