//! `DataDictionary` (`dictionary.rs`): loading FIX XML into the field / message / group
//! tables, built both from the real `resources/FIX43.xml` and from small hand-written XML
//! fragments for the component / group nesting cases.

use crate::core::dictionary::*;
use crate::errors::XmlError;
use assert_matches::*;
use lazy_static::lazy_static;
use roxmltree::Document;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::str::FromStr;

const XML_PATH: &str = "resources/FIX43.xml";
const FIX_START: &str = r#"<fix type="FIX" major="4" minor="3" servicepack="0">"#;
const FIX_END: &str = "</fix>";
const EMPTY_COMPS: &str = "<components></components>";
const FIELDS: &str = r#"
<fields>
    <field number="1" name="cfield1" type="STRING"/>
    <field number="2" name="cfield2" type="STRING"/>
    <field number="3" name="cfield3" type="STRING"/>
    <field number="4" name="cfield4" type="STRING"/>
    <field number="11" name="gfield11" type="CHAR"/>
    <field number="12" name="gfield12" type="STRING"/>
    <field number="21" name="gfield21" type="STRING"/>
    <field number="22" name="gfield22" type="STRING"/>
    <field number="31" name="gfield31" type="STRING"/>
    <field number="32" name="gfield32" type="NUMINGROUP"/>
    <field number="41" name="gfield41" type="NUMINGROUP"/>
    <field number="42" name="gfield42" type="STRING"/>
    <field number="91" name="group1" type="QTY"/>
    <field number="92" name="group2" type="NUMINGROUP"/>
    <field number="93" name="group3" type="STRING"/>
    <field number="94" name="group4" type="STRING"/>
    <field number="95" name="group5" type="STRING"/>
    <field number="96" name="group6" type="STRING"/>
    <field number="97" name="group7" type="STRING"/>
    <field number="101" name="mfield1" type="STRING"/>
    <field number="102" name="mfield2" type="NUMINGROUP"/>
</fields>
"#;

lazy_static! {
    static ref XML: String = fs::read_to_string(XML_PATH).expect("test file read error");
    static ref DOC: Document<'static> = Document::parse(&XML).expect("test document parse error");
    static ref COMPONENTS: NodeMap<'static, 'static> =
        get_component_nodes_by_name(lookup_node("components", &DOC).expect("test components"))
            .expect("test component map");
}

fn get_all_field_nums(doc: &Document) -> HashSet<u32> {
    // solely used in testing
    let field_node = lookup_node("fields", doc).unwrap();
    HashSet::from_iter(
        field_node
            .children()
            .filter(|node| node.is_element() && node.has_tag_name("field"))
            .map(|node| get_attribute("number", &node).unwrap().parse::<u32>().unwrap()),
    )
}

fn get_field_num_to_name(doc: &Document) -> HashMap<u32, String> {
    let fields = lookup_node("fields", doc).unwrap();
    let num_to_name: HashMap<u32, String> = fields
        .children()
        .filter(|node| node.is_element() && node.has_tag_name("field"))
        .map(|node| {
            (
                get_attribute("number", &node).unwrap().parse::<u32>().unwrap(),
                get_name_attr(&node).unwrap().to_string(),
            )
        })
        .collect();
    num_to_name
}

fn get_field_num_to_type(doc: &Document) -> HashMap<u32, String> {
    let fields = lookup_node("fields", doc).unwrap();
    let num_to_type: HashMap<u32, String> = fields
        .children()
        .filter(|node| node.is_element() && node.has_tag_name("field"))
        .map(|node| {
            (
                get_attribute("number", &node).unwrap().parse::<u32>().unwrap(),
                get_attribute("type", &node).unwrap().to_string(),
            )
        })
        .collect();
    num_to_type
}

fn get_all_field_values() -> HashMap<u32, HashSet<String>> {
    let mut field_value_map: HashMap<u32, HashSet<String>> = HashMap::new();
    let fields = lookup_node("fields", &DOC).unwrap();
    for fnode in fields.children().filter(|node| node.is_element() && node.has_tag_name("field")) {
        let number = get_attribute("number", &fnode).unwrap();
        let number = number.parse::<u32>().unwrap();
        let values = get_field_values(&fnode).unwrap();
        field_value_map.insert(number, values);
    }
    field_value_map
}

fn get_dd_with_fields_and_messages(
    fields: &str,
    msgs: &str,
    comps: &str,
) -> DictResult<DataDictionary> {
    // adds given fields and messages and forms the mini fix xml
    // uses this xml to create Document and parse the Document to create a datadictionary
    let mut dd = DataDictionary::default();
    let buff = format!("{}{}{}{}{}", FIX_START, msgs, comps, fields, FIX_END);
    let doc: Document = Document::parse(&buff)?;
    let field_node = lookup_node("fields", &doc)?;
    dd.add_fields_and_values(field_node)?;
    let comps_node = lookup_node("components", &doc)?;
    let comp_map = get_component_nodes_by_name(comps_node)?;
    let mesg_node = lookup_node("messages", &doc)?;
    dd.add_all_xml_messages(&mesg_node, &comp_map, &doc)?;
    Ok(dd)
}

fn get_messages_and_types(doc: &Document) -> HashMap<String, String> {
    // returns map of msg_name -> msg_type from Document
    let msgs_node = lookup_node("messages", doc).unwrap();
    let msgs: HashMap<String, String> = msgs_node
        .children()
        .filter(|node| node.is_element() && node.has_tag_name("message"))
        .map(|node| {
            (
                get_name_attr(&node).unwrap().to_string(),
                get_attribute("msgtype", &node).unwrap().to_string(),
            )
        })
        .collect();
    msgs
}

fn get_only_fields_for_msg_type(msg_type: &str, doc: &Document) -> HashMap<String, bool> {
    // for a given msg_type, returns String
    let msgs_node = lookup_node("messages", doc).unwrap();
    let msg_node = msgs_node
        .children()
        .find(|node| {
            node.is_element()
                && node.has_tag_name("message")
                && get_attribute("msgtype", node).unwrap().eq(msg_type)
        })
        .unwrap();

    msg_node
        .children()
        .filter(|node| node.is_element() && node.has_tag_name("field"))
        .map(|node| (get_name_attr(&node).unwrap().to_string(), get_required_attr(&node).unwrap()))
        .collect()
}

fn assert_msg(msg_type: &str, dd: &DataDictionary, flds: &[u32], req_flds: Option<&[u32]>) {
    // verifies the message fields and required fields
    let expect_flds: HashSet<u32> = HashSet::from_iter(flds.iter().copied());
    let msg_fields = dd.get_msg_fields(msg_type);
    let msg_req_flds = dd.get_msg_required_field(msg_type);
    assert!(msg_fields.is_some());
    assert_eq!(expect_flds, msg_fields.cloned().unwrap(), "fields msg_type: {}", msg_type);
    if let Some(required) = req_flds {
        let expect_req_flds: HashSet<u32> = HashSet::from_iter(required.iter().copied());
        assert!(msg_req_flds.is_some());
        assert_eq!(
            expect_req_flds,
            msg_req_flds.cloned().unwrap(),
            " req fields msg_type: {}",
            msg_type
        );
    } else {
        assert!(msg_req_flds.is_none());
    }
}

fn assert_group(
    msg_type: &str,
    group_tag: u32,
    parent_dd: &DataDictionary,
    flds: &[u32],
    req_flds: Option<&[u32]>,
    delim: u32,
    field_order: &[u32],
) {
    // verified the group fields, required fields, delimiter, field order
    assert!(
        parent_dd.is_msg_group(msg_type, group_tag),
        "msg_type {}, group: {}",
        msg_type,
        group_tag
    );
    let group_info = parent_dd.get_msg_group(msg_type, group_tag).unwrap();
    let group_dd = group_info.data_dictionary();
    assert_msg(msg_type, group_dd, flds, req_flds);
    assert_eq!(delim, group_info.delimiter(), "delimiter error");
    assert_eq!(field_order, group_dd.get_ordered_fields().as_slice(), "field order error");
}

/****************************** TESTS START ***********************/
#[test]
fn test_major_minor_type() {
    // `type` is optional and defaults to "FIX", as in QFJ (its dictionaries omit it):
    // missing or empty both give the default.
    let fstr_type_missing = r#"<fix major="4" minor="3" servicepack="0"/>"#;
    let fstr_type_empty = r#"<fix type="" major="4" minor="3" servicepack="0"/>"#;
    let doc = Document::parse(fstr_type_missing).unwrap();
    assert_eq!(get_begin_str_from_doc(doc.root_element()).unwrap(), "FIX.4.3");

    let doc = Document::parse(fstr_type_empty).unwrap();
    assert_eq!(get_begin_str_from_doc(doc.root_element()).unwrap(), "FIX.4.3");

    // A present `type` is used as-is, not overridden by the default (e.g. FIXT session dicts).
    let fstr_type_fixt = r#"<fix type="FIXT" major="1" minor="1" servicepack="0"/>"#;
    let doc = Document::parse(fstr_type_fixt).unwrap();
    assert_eq!(get_begin_str_from_doc(doc.root_element()).unwrap(), "FIXT.1.1");

    // major and minor stay required: no sensible default for a version number.

    let fstr_major_missing = r#"<fix type="FIX" minor="3" servicepack="0"/>"#;
    let fstr_major_empty = r#"<fix type="FIX" major="" minor="3" servicepack="0"/>"#;
    let doc = Document::parse(fstr_major_missing).unwrap();
    let result = get_begin_str_from_doc(doc.root_element());
    assert!(result.is_err());
    assert_matches!(result.unwrap_err(), XmlError::AttributeNotFound(_));

    let doc = Document::parse(fstr_major_empty).unwrap();
    let result = get_begin_str_from_doc(doc.root_element());
    assert!(result.is_err());
    assert_matches!(result.unwrap_err(), XmlError::AttributeNotFound(_));

    let fstr_minor_missing = r#"<fix type="FIX" major="4" servicepack="0"/>"#;
    let fstr_minor_empty = r#"<fix type="FIX" major="4" minor="" servicepack="0"/>"#;
    let doc = Document::parse(fstr_minor_missing).unwrap();
    let result = get_begin_str_from_doc(doc.root_element());
    assert!(result.is_err());
    assert_matches!(result.unwrap_err(), XmlError::AttributeNotFound(_));

    let doc = Document::parse(fstr_minor_empty).unwrap();
    let result = get_begin_str_from_doc(doc.root_element());
    assert!(result.is_err());
    assert_matches!(result.unwrap_err(), XmlError::AttributeNotFound(_));
}

#[test]
fn test_number_of_fields() {
    // this tests from actual xml file
    // test correct number of fields
    let mut dict = DataDictionary::default();
    let fields = lookup_node("fields", &DOC).unwrap();
    dict.add_fields_and_values(fields).unwrap();
    let expected_fields = get_all_field_nums(&DOC);
    assert_eq!(expected_fields.len(), dict.fields_by_tag.len(), "fields_by_tag is not same");
    assert_eq!(expected_fields.len(), dict.fields_by_name.len(), "fields_by_name is not same");
    assert_eq!(expected_fields.len(), dict.field_type.len(), "field_type len is not same");
}

#[test]
fn test_field_num_to_name() {
    // this tests from actual xml file
    let expected_num_to_name = get_field_num_to_name(&DOC);
    let mut dict = DataDictionary::default();
    let fields = lookup_node("fields", &DOC).unwrap();
    dict.add_fields_and_values(fields).unwrap();
    // verify size
    assert_eq!(expected_num_to_name.len(), dict.fields_by_tag.len());
    // verify entries
    for (expect_key, expect_value) in expected_num_to_name.iter() {
        let actual_val = dict.fields_by_tag.get(expect_key);
        assert!(actual_val.is_some(), "key does not exist");
        assert_eq!(expect_value.as_str(), actual_val.unwrap().as_str());

        // verify in string -> num mapping
        let actual_tag = dict.get_field_num(expect_value);
        assert!(actual_tag.is_some());
        assert_eq!(*expect_key, actual_tag.unwrap());
    }
}

#[test]
fn test_field_types() {
    // testing against actual xml file
    let expected_num_type = get_field_num_to_type(&DOC);
    let mut dict = DataDictionary::default();
    let fields = lookup_node("fields", &DOC).unwrap();
    dict.add_fields_and_values(fields).unwrap();
    assert_eq!(expected_num_type.len(), dict.field_type.len());
    for (expected_key, expected_val) in expected_num_type {
        let actual_type = dict.get_field_type(expected_key);
        assert!(actual_type.is_some(), "type does not exist");
        assert_eq!(expected_val, actual_type.unwrap().to_string());
    }
}

#[test]
fn test_field_values() {
    // testing against actual xml file
    let expected_vals = get_all_field_values();
    let mut dict = DataDictionary::default();
    let fields = lookup_node("fields", &DOC).unwrap();
    dict.add_fields_and_values(fields).unwrap();
    for (key, val) in expected_vals {
        if !val.is_empty() {
            let dict_val = dict.get_field_values(key);
            assert!(dict_val.is_some());
            assert_eq!(val, dict_val.unwrap().to_owned());
        }
    }
}

#[test]
fn test_duplicate_field() {
    let duplicate_tag: &str = r#"
        <fields>
            <field number="639" name="PriceImprovement" type="PRICEOFFSET"/>
            <field number="640" name="Price2" type="PRICE"/>
            <field number="639" name="BidForwardPoints2" type="PRICEOFFSET"/>
        </fields> 
    "#;
    let mini_xml = format!("{}{}{}", FIX_START, duplicate_tag, "</fix>");
    let document = Document::parse(&mini_xml).unwrap();
    let mut dict = DataDictionary::default();
    let fields = lookup_node("fields", &document).unwrap();
    let result = dict.add_fields_and_values(fields);
    assert!(result.is_err());
    assert_matches!(result, Err(XmlError::DuplicateField(_)));

    let duplicate_name: &str = r#"
        <fields>
            <field number="639" name="PriceImprovement" type="PRICEOFFSET"/>
            <field number="640" name="Price2" type="PRICE"/>
            <field number="641" name="Price2" type="PRICEOFFSET"/>
        </fields> 
    "#;
    let mini_xml = format!("{}{}{}", FIX_START, duplicate_name, "</fix>");
    let document = Document::parse(&mini_xml).unwrap();
    let mut dict = DataDictionary::default();
    let fields = lookup_node("fields", &document).unwrap();
    let result = dict.add_fields_and_values(fields);
    assert!(result.is_err());
    assert_matches!(result, Err(XmlError::DuplicateField(_)));
}

#[test]
fn test_duplicate_field_values() {
    let duplicate_values: &str = r#"
        <fields>
            <field number="658" name="QuoteRequestRejectReason" type="INT">
                <value enum="1" description="UNKNOWN_SYMBOL"/>
                <value enum="2" description="EXCHANGE"/>
                <value enum="1" description="QUOTE_REQUEST_EXCEEDS_LIMIT"/>
            </field>
            <field number="642" name="BidForwardPoints2" type="PRICEOFFSET"/>
        </fields> 
    "#;
    let mini_xml = format!("{}{}{}", FIX_START, duplicate_values, "</fix>");
    let document = Document::parse(&mini_xml).unwrap();
    let mut dict = DataDictionary::default();
    let fields = lookup_node("fields", &document).unwrap();
    let result = dict.add_fields_and_values(fields);
    assert!(result.is_err());
    assert_matches!(result, Err(XmlError::DuplicateField(_)));
}

#[test]
fn test_missing_field_number() {
    let missing_field_num = r#"
        <fields>
            <field number="658" name="QuoteRequestRejectReason" type="INT"/>
            <field name="BidForwardPoints2" type="PRICEOFFSET"/>
        </fields> 
    "#;
    let mini_xml = format!("{}{}{}", FIX_START, missing_field_num, "</fix>");
    let document = Document::parse(&mini_xml).unwrap();
    let mut dict = DataDictionary::default();
    let fields = lookup_node("fields", &document).unwrap();
    let result = dict.add_fields_and_values(fields);
    assert!(result.is_err());
    assert_matches!(result, Err(XmlError::AttributeNotFound(_)));

    let unparsable_field_num = r#"
        <fields>
            <field number="658non" name="QuoteRequestRejectReason" type="INT"/>
            <field number="660" name="BidForwardPoints2" type="PRICEOFFSET"/>
        </fields> 
    "#;
    let mini_xml = format!("{}{}{}", FIX_START, unparsable_field_num, "</fix>");
    let document = Document::parse(&mini_xml).unwrap();
    let mut dict = DataDictionary::default();
    let fields = lookup_node("fields", &document).unwrap();
    let result = dict.add_fields_and_values(fields);
    assert!(result.is_err());
    assert_matches!(result, Err(XmlError::FieldNotParsed { .. }));
}

fn test_missing_field_name() {}
fn test_missing_field_type() {}

#[test]
fn test_msg_with_non_existent_field() {
    // message definition can have a field name that does not exists in xml
    let message = r#"
        <messages>
            <message name="ExecutionReport" msgtype="8" msgcat="app">
                <field name="OrderID" required="Y"/>
                <field name="SecondaryOrderID" required="N"/>
            </message>
        </messages> 
    "#;

    let result = get_dd_with_fields_and_messages(FIELDS, message, EMPTY_COMPS);
    assert!(result.is_err());
    assert_matches!(result.unwrap_err(), XmlError::XmlNodeNotFound(_));
}

#[test]
fn test_msg_with_missing_name() {
    // message does not have a name attribute
    let msg_no_name = r#"
        <messages>
            <message msgtype="8" msgcat="app">
                <field name="mfield1" required="Y"/>
                <field name="mfield2" required="N"/>
            </message>
        </messages> 
    "#;

    let msg_empty_name = r#"
        <messages>
            <message name="" msgtype="8" msgcat="app">
                <field name="mfield1" required="Y"/>
                <field name="mfield2" required="N"/>
            </message>
        </messages> 
    "#;

    let result = get_dd_with_fields_and_messages(FIELDS, msg_no_name, EMPTY_COMPS);
    assert!(result.is_err(), "no error on msg name missing");
    assert_matches!(result.unwrap_err(), XmlError::AttributeNotFound(_));

    let result = get_dd_with_fields_and_messages(FIELDS, msg_empty_name, EMPTY_COMPS);
    assert!(result.is_err(), "no error on empty string in msgname");
    assert_matches!(result.unwrap_err(), XmlError::AttributeNotFound(_));
}

#[test]
fn test_msg_with_missing_type() {
    // message definition does not have type
    let msg_no_type = r#"
        <messages>
            <message name="ExecutionReport" msgcat="app">
                <field name="mfield1" required="Y"/>
                <field name="mfield2" required="N"/>
            </message>
        </messages> 
    "#;

    let msg_empty_type = r#"
        <messages>
            <message name="ExecutionReport" msgtype="" msgcat="app">
                <field name="mfield1" required="Y"/>
                <field name="mfield2" required="N"/>
            </message>
        </messages> 
    "#;

    let result = get_dd_with_fields_and_messages(FIELDS, msg_no_type, EMPTY_COMPS);
    assert!(result.is_err(), "no error on msg type missing");
    assert_matches!(result.unwrap_err(), XmlError::AttributeNotFound(_));

    let result = get_dd_with_fields_and_messages(FIELDS, msg_empty_type, EMPTY_COMPS);
    assert!(result.is_err(), "no error on empty string in msgtype");
    assert_matches!(result.unwrap_err(), XmlError::AttributeNotFound(_));
}

#[test]
fn test_all_message_type() {
    // tests all the message in fix xml are present in data dictionary
    // uses actual xml file without duplicates or missing data
    let dd = DataDictionary::from_str(&XML).unwrap();
    let expct_msgs = get_messages_and_types(&DOC);
    let expct_len = expct_msgs.len();
    assert_eq!(expct_len, dd.category.len());
    assert_eq!(expct_len, dd.types.len());
    // excluding header, trailer
    // assuming all messages have atleast one required field
    assert_eq!(expct_len, dd.msg_fields.len() - 2); // excluding header, trailer
    assert_eq!(expct_len, dd.msg_required_fields.len() - 2); // excluding header, trailer
    for (msg_name, msg_type) in expct_msgs {
        // all of these messages and types should be present in dd
        let actual_type = dd.types.get(&msg_name);
        assert!(actual_type.is_some());
        assert_eq!(&msg_type, actual_type.unwrap());

        assert!(dd.category.contains_key(&msg_type));
        assert!(dd.msg_fields.contains_key(&msg_type));
        assert!(dd.msg_required_fields.contains_key(&msg_type), "msgtype {}", msg_type);
    }
}

#[test]
fn test_msgs_with_fields() {
    // tests an actual xml file from resources dir
    // test that message's required & non required fields are correctly captured
    // msg having only fields, no groups or component is taken
    let dd = DataDictionary::from_str(&XML).unwrap();
    for (_, msg_type) in get_messages_and_types(&DOC) {
        for (name, required) in get_only_fields_for_msg_type(&msg_type, &DOC) {
            let number = dd.get_field_num(&name);
            assert!(number.is_some());
            let number = number.unwrap();
            assert!(
                dd.is_msg_field(&msg_type, number),
                "msg {}, name {}, number {}",
                msg_type,
                name,
                number
            );
            if required {
                assert!(
                    dd.is_msg_req_field(&msg_type, number),
                    "reqd: msg {}, name {}, number {}",
                    msg_type,
                    name,
                    number
                );
            }
        }
    }
}

#[test]
fn test_msg_with_component() {
    // message having one required component & one non-required
    let msg = r#"
    <messages>
        <message name="MsgWithCompHavingFields" msgtype="6" msgcat="app">
            <field name="mfield1" required="Y"/>
            <field name="mfield2" required="N"/>
            <component name="CompWithOnlyFields" required="Y"/>
            <component name="Comp2WithFields" required="N"/>
        </message>
    </messages>
    "#;
    let component = r#"
    <components>
        <component name="CompWithOnlyFields">
            <field name="cfield1" required="Y"/>
            <field name="cfield2" required="N"/>
        </component>
        <component name="Comp2WithFields">
            <field name="gfield11" required="Y"/>
            <field name="gfield12" required="N"/>
        </component>
    </components>
    "#;
    let result = get_dd_with_fields_and_messages(FIELDS, msg, component);
    assert!(result.is_ok());
    let dd = result.unwrap();
    // required comps req field is required, else all are non-required for msg
    assert_msg("6", &dd, &[101, 102, 1, 2, 11, 12], Some(&[101, 1]));
}

#[test]
fn test_msg_with_groups() {
    // 2 groups, one is required, one is not
    let msgs = r#"
    <messages>
    <message name="MessageWithReqAndNonReqGroups" msgtype="8" msgcat="app">
        <field name="mfield1" required="Y"/>
        <group name="group1" required="Y">
            <field name="gfield11" required="Y"/>
            <field name="gfield12" required="N"/>
        </group>
        <field name="mfield2" required="N"/>
        <group name="group2" required="N">
            <field name="gfield21" required="Y"/>
            <field name="gfield22" required="N"/>
        </group>
    </message>
    </messages>
    "#;

    let dd = get_dd_with_fields_and_messages(FIELDS, msgs, EMPTY_COMPS);
    assert!(dd.is_ok());
    let dd = dd.unwrap();
    assert_msg("8", &dd, &[101, 102, 91, 92], Some(&[101, 91]));
    // verify that groups dd and field order are correct for req group
    assert_group("8", 91, &dd, &[11, 12], Some(&[11]), 11, &[11, 12]);
    // group2 is not required so all the fields are not required
    assert_group("8", 92, &dd, &[21, 22], None, 21, &[21, 22]);
}

#[test]
fn test_req_comp_having_group() {
    // both components are required
    // one component has req group, one component has non-req group
    let msg = r#"
    <messages>
    <message name="MsgWithReqCompHavingReqGroups" msgtype="6" msgcat="app">
        <field name="mfield1" required="Y"/>
        <component name="CompWithFieldAndNonReqGroup" required="Y"/>
        <field name="mfield2" required="N"/>
        <component name="CompWithFieldsAndReqGroup" required="Y"/>
    </message>
    </messages>
    "#;
    let comps = r#"
    <components>
    <component name="CompWithFieldAndNonReqGroup">
        <field name="cfield1" required="Y"/>
        <field name="cfield2" required="N"/>
        <group name="group1" required="N">
            <field name="gfield11" required="Y"/>
            <field name="gfield12" required="N"/>
        </group>
    </component>
    <component name="CompWithFieldsAndReqGroup">
        <field name="cfield3" required="Y"/>
        <field name="cfield4" required="N"/>
        <group name="group2" required="Y">
            <field name="gfield21" required="Y"/>
            <field name="gfield22" required="N"/>
        </group>
    </component>
    </components>
    "#;
    let dd = get_dd_with_fields_and_messages(FIELDS, msg, comps).unwrap();
    assert_msg("6", &dd, &[101, 102, 1, 2, 3, 4, 91, 92], Some(&[101, 1, 3, 92]));
    // verify group 1, group1 is non-req in component, so its fields are non-req
    assert_group("6", 91, &dd, &[11, 12], None, 11, &[11, 12]);
    // verify group 2, group2 is req in component, so its fields are req
    assert_group("6", 92, &dd, &[21, 22], Some(&[21]), 21, &[21, 22]);
}

#[test]
fn test_non_req_comp_having_group() {
    // both components are not required
    let msg = r#"
    <messages>
    <message name="MsgWithNonReqCompHavingGroups" msgtype="6" msgcat="app">
        <field name="mfield1" required="Y"/>
        <component name="CompWithFieldAndNonReqGroup" required="N"/>
        <field name="mfield2" required="N"/>
        <component name="CompWithFieldsAndReqGroup" required="N"/>
    </message>
    </messages>
    "#;
    let comps = r#"
    <components>
    <component name="CompWithFieldAndNonReqGroup">
        <field name="cfield1" required="Y"/>
        <field name="cfield2" required="N"/>
        <group name="group1" required="N">
            <field name="gfield11" required="Y"/>
            <field name="gfield12" required="N"/>
        </group>
    </component>
    <component name="CompWithFieldsAndReqGroup">
        <field name="cfield3" required="Y"/>
        <field name="cfield4" required="N"/>
        <group name="group2" required="Y">
            <field name="gfield21" required="Y"/>
            <field name="gfield22" required="N"/>
        </group>
    </component>
    </components>
    "#;
    let dd = get_dd_with_fields_and_messages(FIELDS, msg, comps).unwrap();
    assert_msg("6", &dd, &[101, 102, 1, 2, 3, 4, 91, 92], Some(&[101]));
    // verify group 1
    // every field is not required in this case
    assert_group("6", 91, &dd, &[11, 12], None, 11, &[11, 12]);
    // verify group 2, group 2 is required
    assert_group("6", 92, &dd, &[21, 22], Some(&[21]), 21, &[21, 22]);
}

#[test]
fn test_req_comp_having_only_group() {
    // 2 components has no field, only group is defined
    // one comp's group is req and one comp's group is not required
    let messages = r#"
    <messages>
    <message name="MsgWithReqCompHavingOnlyGroup" msgtype="B" msgcat="app">
        <field name="mfield1" required="Y"/>
        <component name="CompWithOnlyReqGroup" required="Y"/>
        <component name="CompWithOnlyNonReqGroup" required="Y"/>
    </message>
    </messages>
    "#;
    let components = r#"
    <components> 
    <component name="CompWithOnlyNonReqGroup">
        <group name="group1" required="N">
            <field name="gfield11" required="N"/>
            <field name="gfield12" required="Y"/>
        </group>
    </component>
    <component name="CompWithOnlyReqGroup">
        <group name="group2" required="Y">
            <field name="gfield21" required="N"/>
            <field name="gfield22" required="Y"/>
        </group>
    </component>
    </components>
    "#;
    let dd = get_dd_with_fields_and_messages(FIELDS, messages, components).unwrap();
    assert_msg("B", &dd, &[101, 91, 92], Some(&[101, 92]));
    assert_group("B", 91, &dd, &[11, 12], None, 11, &[11, 12]);
    assert_group("B", 92, &dd, &[21, 22], Some(&[22]), 21, &[21, 22]);
}

#[test]
fn test_non_req_comp_having_only_group() {
    // 2 components has no field, only group is defined
    // one comp's group is req and one comp's group is not required
    let messages = r#"
    <messages>
    <message name="MsgWithCompHavingOnlyGroup" msgtype="B" msgcat="app">
        <field name="mfield1" required="Y"/>
        <component name="CompWithOnlyReqGroup" required="N"/>
        <component name="CompWithOnlyNonReqGroup" required="N"/>
    </message>
    </messages>
    "#;
    let components = r#"
    <components> 
    <component name="CompWithOnlyNonReqGroup">
        <group name="group1" required="N">
            <field name="gfield11" required="N"/>
            <field name="gfield12" required="Y"/>
        </group>
    </component>
    <component name="CompWithOnlyReqGroup">
        <group name="group2" required="Y">
            <field name="gfield21" required="N"/>
            <field name="gfield22" required="Y"/>
        </group>
    </component>
    </components>
    "#;
    let dd = get_dd_with_fields_and_messages(FIELDS, messages, components).unwrap();
    assert_msg("B", &dd, &[101, 91, 92], Some(&[101]));
    assert_group("B", 91, &dd, &[11, 12], None, 11, &[11, 12]);
    assert_group("B", 92, &dd, &[21, 22], Some(&[22]), 21, &[21, 22]);
}

#[test]
fn test_group_having_only_component() {
    // group has only a component and no field. this tests the first field delimiter case
    // and tests field order in such case
    let messages = r#"
    <messages>
    <message name="MsgWithReqGroupHavingReqComp" msgtype="B" msgcat="app">
        <field name="mfield1" required="Y"/>
        <group name="group5" required="Y">
            <component name="CompWithOnlyFields" required="Y"/>
        </group>
        <field name="mfield2" required="N"/>
    </message>
    </messages>
    "#;
    let components = r#"
    <components> 
    <component name="CompWithOnlyFields">
        <field name="cfield1" required="Y"/>
        <field name="cfield2" required="N"/>
    </component>
    </components>
    "#;
    let dd = get_dd_with_fields_and_messages(FIELDS, messages, components).unwrap();
    assert_group("B", 95, &dd, &[1, 2], Some(&[1]), 1, &[1, 2]);
}

#[test]
fn test_req_group_with_comps() {
    // group is required, 2 components inside group one comp is req, other is not
    let messages = r#"
    <messages>
    <message name="MsgWithReqGroupHavingReqComp" msgtype="B" msgcat="app">
        <field name="mfield1" required="Y"/>
        <group name="group5" required="Y">
            <field name="gfield21" required="Y"/>
            <component name="CompWithOnlyFields" required="Y"/>
            <component name="Comp2WithFields" required="N"/>
        </group>
        <field name="mfield2" required="N"/>
    </message>
    </messages>
    "#;

    let components = r#"
    <components>
    <component name="CompWithOnlyFields">
        <field name="cfield1" required="Y"/>
        <field name="cfield2" required="N"/>
    </component>
    <component name="Comp2WithFields">
        <field name="gfield11" required="Y"/>
        <field name="gfield12" required="N"/>
    </component>
    </components>
    "#;
    let dd = get_dd_with_fields_and_messages(FIELDS, messages, components).unwrap();
    assert_group("B", 95, &dd, &[21, 1, 2, 11, 12], Some(&[21, 1]), 21, &[21, 1, 2, 11, 12]);
}

#[test]
fn test_non_req_group_with_comps() {
    // group is not required. 2 components, one is req, other is not
    let messages = r#"
    <messages>
    <message name="MsgWithNonReqGroupHavingComp" msgtype="B" msgcat="app">
        <field name="mfield1" required="Y"/>
        <group name="group5" required="N">
            <field name="gfield21" required="Y"/>
            <component name="CompWithOnlyFields" required="Y"/>
            <component name="Comp2WithFields" required="N"/>
        </group>
        <field name="mfield2" required="N"/>
    </message>
    </messages>
    "#;

    let components = r#"
    <components>
    <component name="CompWithOnlyFields">
        <field name="cfield1" required="Y"/>
        <field name="cfield2" required="N"/>
    </component>
    <component name="Comp2WithFields">
        <field name="gfield11" required="Y"/>
        <field name="gfield12" required="N"/>
    </component>
    </components>
    "#;
    let dd = get_dd_with_fields_and_messages(FIELDS, messages, components).unwrap();
    // group's field's required is set based on whether group is req and field is req
    // but componenents fields are processed based on whether comp & its fields are req or not
    // hence only one comp's required field is added as req. Parent's group's req attrib has no
    // bearing on comp's field's req.
    assert_group("B", 95, &dd, &[21, 1, 2, 11, 12], Some(&[1]), 21, &[21, 1, 2, 11, 12]);
}

#[test]
fn test_msg_with_group_and_comps() {
    let messages = r#"
    <messages> 
    <message name="MessageWithGroupsAndComponents" msgtype="8" msgcat="app">
        <field name="mfield1" required="Y"/>
        <component name="CompWithFieldsAndReqGroup" required="Y"/>
        <component name="CompWithOnlyFields" required="N"/>
        <field name="mfield2" required="N"/>
        <group name="group4" required="N">
            <field name="gfield41" required="Y"/>
            <field name="gfield42" required="N"/>
        </group>
    </message>
    </messages>
    "#;

    let components = r#"
    <components>
    <component name="CompWithFieldsAndReqGroup">
        <field name="gfield11" required="Y"/>
        <field name="gfield12" required="N"/>
        <group name="group2" required="Y">
            <field name="gfield21" required="Y"/>
            <field name="gfield22" required="N"/>
        </group>
    </component>
    <component name="CompWithOnlyFields">
        <field name="cfield1" required="Y"/>
        <field name="cfield2" required="N"/>
    </component>
    </components> 
    "#;
    let dd = get_dd_with_fields_and_messages(FIELDS, messages, components).unwrap();
    assert_msg("8", &dd, &[101, 102, 11, 12, 1, 2, 92, 94], Some(&[101, 11, 92]));
    // verify group2
    assert_group("8", 92, &dd, &[21, 22], Some(&[21]), 21, &[21, 22]);
    assert_group("8", 94, &dd, &[41, 42], None, 41, &[41, 42]);
}

#[test]
fn test_req_group_having_subgroups() {
    // one subgroup is req, other is not
    let messages = r#"
    <messages>
    <message name="MsgWithReqGroupHavingSubGroups" msgtype="E" msgcat="app">
        <field name="mfield1" required="N"/>
        <group name="group6" required="Y">
            <field name="mfield2" required="Y"/>
            <group name="group7" required="Y">
                <field name="gfield41" required="Y"/>
            </group>
            <group name="group3" required="N">
                <field name="gfield31" required="Y"/>
                <field name="gfield32" required="N"/>
            </group>
        </group>
    </message>
    </messages>
    "#;
    let dd = get_dd_with_fields_and_messages(FIELDS, messages, EMPTY_COMPS).unwrap();
    // verify group6
    assert_group("E", 96, &dd, &[102, 97, 93], Some(&[102, 97]), 102, &[102, 97, 93]);
    let group6_info = dd.get_msg_group("E", 96).unwrap();
    let grp6_dd = group6_info.data_dictionary();
    // verify group7
    assert_group("E", 97, grp6_dd, &[41], Some(&[41]), 41, &[41]);
    // verify group3
    assert_group("E", 93, grp6_dd, &[31, 32], None, 31, &[31, 32]);
}

#[test]
fn test_non_req_group_having_subgroups() {
    // one subgroup is req, other is not
    let messages = r#"
    <messages>
    <message name="MsgWithReqGroupHavingSubGroups" msgtype="E" msgcat="app">
        <field name="mfield1" required="N"/>
        <group name="group6" required="N">
            <field name="mfield2" required="Y"/>
            <group name="group7" required="Y">
                <field name="gfield41" required="Y"/>
            </group>
            <group name="group3" required="N">
                <field name="gfield31" required="Y"/>
                <field name="gfield32" required="N"/>
            </group>
        </group>
    </message>
    </messages>
    "#;
    let dd = get_dd_with_fields_and_messages(FIELDS, messages, EMPTY_COMPS).unwrap();
    // verify group6
    assert_group("E", 96, &dd, &[102, 97, 93], None, 102, &[102, 97, 93]);
    let group6_info = dd.get_msg_group("E", 96).unwrap();
    let grp6_dd = group6_info.data_dictionary();
    // verify group7
    assert_group("E", 97, grp6_dd, &[41], Some(&[41]), 41, &[41]);
    // verify group3
    assert_group("E", 93, grp6_dd, &[31, 32], None, 31, &[31, 32]);
}

#[test]
fn test_group_with_subgroup_as_first_field() {
    // subgroup is the first field
    let messages = r#"
    <messages>
    <message name="MsgWithGroupHavingSubGroupAsFirstField" msgtype="E" msgcat="app">
        <field name="mfield1" required="N"/>
        <group name="group6" required="Y">
            <group name="group7" required="N">
                <field name="gfield41" required="Y"/>
            </group>
            <field name="gfield21" required="Y"/>
        </group>
    </message>
    </messages>
    "#;
    let dd = get_dd_with_fields_and_messages(FIELDS, messages, EMPTY_COMPS).unwrap();
    assert_group("E", 96, &dd, &[97, 21], Some(&[21]), 97, &[97, 21]);
}

#[test]
fn test_group_having_comp_and_subgroup() {
    // msg has group. group has component which has further subgroup. group has its own subgroup
    let messages = r#"
    <messages>
    <message name="MsgWithGroupHavingCompsAndSubGroups" msgtype="E" msgcat="app">
        <field name="mfield1" required="N"/>
        <group name="group6" required="Y">
            <field name="mfield2" required="Y"/>
            <component name="CompWithOnlyReqGroup" required="Y"/>
            <group name="group7" required="N">
                <field name="gfield41" required="Y"/>
                <component name="CompWithFieldAndNonReqGroup" required="N"/>
            </group>
            <group name="group3" required="Y">
                <field name="gfield31" required="Y"/>
                <field name="gfield32" required="N"/>
            </group>
        </group>
    </message>
    </messages>
    "#;
    let components = r#"
    <components>
    <component name="CompWithOnlyReqGroup">
        <group name="group2" required="Y">
            <field name="gfield21" required="N"/>
            <field name="gfield22" required="Y"/>
        </group>
    </component>
    <component name="CompWithFieldAndNonReqGroup">
        <field name="cfield1" required="Y"/>
        <field name="cfield2" required="N"/>
        <group name="group1" required="N">
            <field name="gfield11" required="Y"/>
            <field name="gfield12" required="N"/>
        </group>
    </component>
    </components> 
    "#;
    let dd = get_dd_with_fields_and_messages(FIELDS, messages, components).unwrap();
    // verify msg
    assert_msg("E", &dd, &[101, 96], Some(&[96]));
    let exp_req_fields: Option<&[u32]> = Some(&[102, 92, 93]);
    // verify group6
    assert_group("E", 96, &dd, &[102, 92, 97, 93], exp_req_fields, 102, &[102, 92, 97, 93]);
    let group6_info = dd.get_msg_group("E", 96).unwrap();
    let group6_dd = group6_info.data_dictionary();
    //verify group2 (group of the comp "CompWithOnlyReqGroup")
    assert_group("E", 92, group6_dd, &[21, 22], Some(&[22]), 21, &[21, 22]);
    // verify group7 (subgroup of group6)
    assert_group("E", 97, group6_dd, &[41, 1, 2, 91], None, 41, &[41, 1, 2, 91]);
    let group7_info = group6_dd.get_msg_group("E", 97).unwrap();
    let group7_dd = group7_info.data_dictionary();
    // verify group1 (group of CompWithFieldsAndNonReqGroup)
    assert_group("E", 91, group7_dd, &[11, 12], None, 11, &[11, 12]);
    // verify group3
    assert_group("E", 93, group6_dd, &[31, 32], Some(&[31]), 31, &[31, 32]);
}
