use super::namespace::Address;
use super::projection::address_at;
use golden_core::parameter::ParamValue;
use rosc::{OscArray, OscType};

#[test]
fn nested_osc_arguments_keep_their_types_and_wire_shape() {
    let root = Address::parse(
        br#"{"FULL_PATH":"/","CONTENTS":{"mixed":{"FULL_PATH":"/mixed","TYPE":"i[ff]T","ACCESS":3,
          "VALUE":[42,[0.25,0.5],true],"RANGE":[{"MIN":0,"MAX":100},[{"MIN":0},{"MAX":1}]]}}}"#,
        true,
    )
    .unwrap();
    let method = root.children["mixed"].method.as_ref().unwrap();
    let values = [
        ParamValue::Int(42),
        ParamValue::Float(0.25),
        ParamValue::Float(0.5),
        ParamValue::Bool(true),
    ];
    let osc = vec![
        OscType::Int(42),
        OscType::Array(OscArray {
            content: vec![OscType::Float(0.25), OscType::Float(0.5)],
        }),
        OscType::Bool(true),
    ];
    assert_eq!(method.encode(&values), Some(osc.clone()));
    assert_eq!(method.decode(&osc), Some(values.to_vec()));
    assert!(method.args[0].range.is_some());
}

#[test]
fn inconsistent_remote_paths_cannot_create_aliases() {
    let invalid = br#"{"FULL_PATH":"/","CONTENTS":{"first":{"FULL_PATH":"/second","TYPE":"f"}}}"#;
    assert!(Address::parse(invalid, true).is_err());
}

#[test]
fn omitted_and_empty_paths_are_inferred_from_the_tree() {
    for root in ["", r#""FULL_PATH": "", "#, r#""FULL_PATH": null, "#] {
        let json =
            format!(r#"{{{root}"CONTENTS":{{"mixer":{{"CONTENTS":{{"gain":{{"TYPE":"f","VALUE":[0.5]}}}}}}}}}}"#);
        let tree = Address::parse(json.as_bytes(), true).unwrap();
        let gain = address_at(&tree, "/mixer/gain").unwrap();
        assert_eq!(gain.path, "/mixer/gain");
        assert_eq!(
            gain.method.as_ref().unwrap().args[0].initial,
            Some(ParamValue::Float(0.5))
        );
    }
    assert!(Address::parse(br#"{"NAME":"HOST_INFO response"}"#, true).is_err());
    assert!(Address::parse(br#"{"FULL_PATH":""}"#, true).unwrap().children.is_empty());
}

#[test]
fn server_name_wrapper_does_not_change_absolute_osc_addresses() {
    let json =
        br#"{"FULL_PATH":"/Device","CONTENTS":{"mixer":{"CONTENTS":{"gain":{"FULL_PATH":"/mixer/gain","TYPE":"f"}}}}}"#;
    let tree = Address::parse(json, true).unwrap();
    assert!(address_at(&tree, "/mixer/gain").unwrap().method.is_some());
    assert!(address_at(&tree, "/Device/mixer/gain").is_none());
}

#[test]
fn a_real_namespace_prefix_is_projected_into_the_tree() {
    let json = br#"{"FULL_PATH":"/rack/mixer/","CONTENTS":{"gain":{"FULL_PATH":"/rack/mixer/gain","TYPE":"f"},"mute":{"TYPE":"T"}}}"#;
    let tree = Address::parse(json, true).unwrap();
    for path in ["/rack/mixer/gain", "/rack/mixer/mute"] {
        assert_eq!(address_at(&tree, path).unwrap().path, path);
    }
    assert!(address_at(&tree, "/gain").is_none());
}
mod loopback;
