use super::{
    service::{base, fixture_protocol, level, levels, receiver, set, settle, turn, wait_for_transport},
    *,
};
use crate::app::module_modules_protocol_dmx::universes;
use golden_core::node::NodeId;

#[test]
fn switching_transport_projects_relevant_settings_and_preserves_each_network_destination() {
    let mut engine = crate::app::AppEngine::new(Folder::new("root").into());
    let mut module = DmxModule::create();
    module.node_data_mut().meta.enabled = false;
    engine.add_node(module.into(), None);
    for _ in 0..8 {
        turn(&mut engine);
    }
    let id = engine.nodes.get(engine.root).unwrap().node_data().first_child.unwrap();
    let node = base(&mut engine, id);
    let (select, artnet, sacn, priority, profile, port, device_serial, input) = (
        node.transport_type.id(),
        node.destination.id(),
        node.sacn_destination.id(),
        node.priority.id(),
        node.usb_profile.id(),
        node.usb_port.id(),
        node.usb_device_serial.id(),
        node.usb_receive.id(),
    );
    let snapshot = engine.process_tree_snapshot();
    let list = universes::list_id(&snapshot, id).unwrap();
    let parameters = snapshot.find_child_by_decl_id(id, "parameters").unwrap();
    assert!(snapshot.find_child_by_decl_id(parameters, "output_frame").is_none());
    let universe = snapshot.child_ids_slice(list)[0];
    let visible = |engine: &crate::app::AppEngine, id: NodeId| {
        engine
            .nodes
            .get(id)
            .unwrap()
            .node_data()
            .meta
            .presentation
            .show_in_inspector_content
    };
    let select_transport = |engine: &mut crate::app::AppEngine, protocol: &str| {
        set(engine, select, ParamValue::Enum(protocol.into()));
        for _ in 0..4 {
            turn(engine);
        }
    };
    assert!(visible(&engine, artnet));
    assert!(!visible(&engine, priority));
    set(&mut engine, artnet, ParamValue::Str("192.0.2.1".into()));
    set(&mut engine, universe, ParamValue::Int(42));
    select_transport(&mut engine, "sacn");
    assert!(!visible(&engine, artnet));
    assert!(visible(&engine, sacn));
    assert!(visible(&engine, priority));
    assert!(visible(&engine, list));
    let channel = level(&engine, id, 42, 512);
    set(&mut engine, channel, ParamValue::Int(250));
    set(&mut engine, sacn, ParamValue::Str("192.0.2.2".into()));
    select_transport(&mut engine, "usb");
    assert!(!visible(&engine, sacn));
    assert!(!visible(&engine, list));
    let snapshot = engine.process_tree_snapshot();
    let usb_group = universes::group_id(&snapshot, id, 1).unwrap();
    let network_group = universes::group_id(&snapshot, id, 42).unwrap();
    assert!(visible(&engine, usb_group));
    assert!(!visible(&engine, network_group));
    assert_eq!(snapshot.child_ids_slice(usb_group).len(), 512);
    let last = level(&engine, id, 1, 512);
    set(&mut engine, last, ParamValue::Int(300));
    assert_eq!(levels(&engine, id, 1)[511], 255);
    assert!(visible(&engine, profile));
    assert!(visible(&engine, port));
    assert!(!visible(&engine, device_serial));
    assert!(visible(&engine, input));
    set(&mut engine, input, ParamValue::Bool(true));
    turn(&mut engine);
    assert!(visible(&engine, usb_group));
    set(&mut engine, profile, ParamValue::Enum("open_dmx".into()));
    turn(&mut engine);
    assert!(!visible(&engine, input));
    set(&mut engine, profile, ParamValue::Enum("udmx".into()));
    turn(&mut engine);
    assert!(!visible(&engine, port));
    assert!(visible(&engine, device_serial));
    set(&mut engine, device_serial, ParamValue::Str("device-01".into()));
    select_transport(&mut engine, "artnet");
    assert!(visible(&engine, artnet));
    assert!(!visible(&engine, profile));
    assert!(visible(&engine, network_group));
    assert!(!visible(&engine, usb_group));
    let node = base(&mut engine, id);
    assert_eq!(node.destination.get_ref(), "192.0.2.1");
    assert_eq!(node.sacn_destination.get_ref(), "192.0.2.2");
    let json = golden_core::app::to_sparse_project_json_pretty(&engine).unwrap();
    let mut reopened = golden_core::app::from_sparse_project_json::<AppNode>(&json).unwrap();
    let id = reopened
        .nodes
        .get(reopened.root)
        .unwrap()
        .node_data()
        .first_child
        .unwrap();
    let node = base(&mut reopened, id);
    assert_eq!(node.transport_type.get_ref().as_str(), "artnet");
    assert_eq!(node.sacn_destination.get_ref(), "192.0.2.2");
    assert_eq!(node.usb_profile.get_ref().as_str(), "udmx");
    assert_eq!(node.usb_device_serial.get_ref(), "device-01");
    assert_eq!(
        universes::network_universes(&reopened.process_tree_snapshot(), id, 32_768).unwrap(),
        [42]
    );
    assert_eq!(levels(&reopened, id, 42)[511], 250);
    assert_eq!(levels(&reopened, id, 1)[511], 255);
}

#[test]
fn each_listed_network_universe_sends_its_own_channels() {
    for protocol in [DmxProtocol::ArtNet, DmxProtocol::Sacn] {
        let socket = receiver();
        let (mut engine, id) = fixture_protocol(&socket, protocol);
        add_universe(&mut engine, id);
        wait_for_transport(&mut engine, id);
        let first = level(&engine, id, 1, 1);
        let second = level(&engine, id, 2, 512);
        set(&mut engine, first, ParamValue::Int(17));
        set(&mut engine, second, ParamValue::Int(234));
        settle(&mut engine, id);

        let mut received = std::collections::BTreeMap::new();
        for _ in 0..8 {
            let (universe, levels) = receive_frame(&socket, protocol);
            received.insert(universe, levels);
            if received.len() == 2 {
                break;
            }
        }
        assert_eq!(received[&1][0], 17);
        assert_eq!(received[&1][511], 0);
        assert_eq!(received[&2][0], 0);
        assert_eq!(received[&2][511], 234);

        engine.edits.push(golden_core::edit::Edit::CallNodeScriptMethod {
            node: id,
            call: golden_core::script::ScriptMethodCall::prepare(
                "sendFrame",
                vec![ParamValue::Bytes(vec![78, 0]), ParamValue::Int(2)],
            )
            .unwrap(),
        });
        engine.apply_edits().unwrap();
        settle(&mut engine, id);
        assert!((0..8).any(|_| receive_frame(&socket, protocol) == (2, vec![78, 0])));
        assert_eq!(levels(&engine, id, 1)[0], 17);
        assert_eq!(levels(&engine, id, 2)[0], 78);
        assert_eq!(levels(&engine, id, 2)[511], 0);
    }
}

fn receive_frame(socket: &std::net::UdpSocket, protocol: DmxProtocol) -> (u16, Vec<u8>) {
    let mut bytes = [0; 1024];
    let len = socket.recv(&mut bytes).unwrap();
    if protocol == DmxProtocol::ArtNet {
        let artnet_protocol::ArtCommand::Output(frame) =
            artnet_protocol::ArtCommand::from_buffer(&bytes[..len]).unwrap()
        else {
            panic!("expected ArtDMX")
        };
        (u16::from(frame.port_address) + 1, frame.data.as_ref().to_vec())
    } else {
        let sacn::packet::Payload::Data(frame) = sacn::Packet::parse(&bytes[..len]).unwrap().payload else {
            panic!("expected sACN data")
        };
        (frame.universe, frame.values.to_vec())
    }
}

#[test]
fn network_input_updates_the_matching_channel_bank_without_echoing() {
    for protocol in [DmxProtocol::ArtNet, DmxProtocol::Sacn] {
        verify_network_input(protocol);
    }
}

fn verify_network_input(protocol: DmxProtocol) {
    use std::net::{Ipv4Addr, UdpSocket};
    let output = receiver();
    let (mut engine, id) = fixture_protocol(&output, protocol);
    add_universe(&mut engine, id);
    let input = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = input.local_addr().unwrap().port();
    drop(input);
    let node = base(&mut engine, id);
    let listen = if protocol == DmxProtocol::ArtNet {
        node.listen_port.id()
    } else {
        node.sacn_listen_port.id()
    };
    let receive = node.receive_enabled.id();
    set(&mut engine, listen, ParamValue::Int(i32::from(port)));
    set(&mut engine, receive, ParamValue::Bool(true));
    wait_for_transport(&mut engine, id);
    let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    for (universe, level) in [(1_u16, 11), (2, 22)] {
        let packet = input_packet(protocol, universe, level);
        sender.send_to(&packet, (Ipv4Addr::LOCALHOST, port)).unwrap();
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        turn(&mut engine);
        if levels(&engine, id, 1)[0] == 11 && levels(&engine, id, 2)[0] == 22 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "DMX channel inputs did not arrive"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    settle(&mut engine, id);
    output.set_nonblocking(true).unwrap();
    assert!(matches!(output.recv(&mut [0; 1024]), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock));
}

fn input_packet(protocol: DmxProtocol, universe: u16, level: u8) -> Vec<u8> {
    if protocol == DmxProtocol::ArtNet {
        return artnet_protocol::ArtCommand::Output(artnet_protocol::Output {
            port_address: (universe - 1).try_into().unwrap(),
            data: vec![level, 0].into(),
            ..Default::default()
        })
        .write_to_buffer()
        .unwrap();
    }
    let universe = sacn::Universe::new(universe).unwrap();
    let mut source = sacn::Source::new(sacn::SourceConfig::new(sacn::Cid::from_bytes([37; 16]), "test"));
    source.add_universe(sacn::UniverseConfig::new(universe)).unwrap();
    source.update_levels(universe, &[level, 0]);
    let mut output = source.poll(sacn::time::Instant::EPOCH);
    while let Some(packet) = output.next_transmission() {
        if matches!(packet.route, sacn::source::Route::Universe(_)) {
            return packet.data.to_vec();
        }
    }
    panic!("expected an sACN data packet");
}

fn add_universe(engine: &mut crate::app::AppEngine, id: NodeId) {
    let list = universes::list_id(&engine.process_tree_snapshot(), id).unwrap();
    engine.queue_catalog_create(list, "int", None, None).unwrap();
    for _ in 0..8 {
        turn(engine);
    }
    let snapshot = engine.process_tree_snapshot();
    let mut configured = universes::network_universes(&snapshot, id, 32_768).unwrap();
    configured.sort_unstable();
    assert_eq!(configured, [1, 2]);
    assert!(universes::group_id(&snapshot, id, 2).is_some());
}
