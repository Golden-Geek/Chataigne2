use super::super::DmxFrame;
use super::*;
use golden_core::{
    edit::Edit,
    node::{NodeId, NodeMetaPatch},
    parameter::ParameterEventBehaviour,
    process_ctx::{ExecutionPhase, ProcessCtx},
    script::ScriptMethodCall,
};
use std::{
    net::{Ipv4Addr, UdpSocket},
    time::{Duration, Instant},
};

pub(in super::super) fn base(engine: &mut crate::app::AppEngine, id: NodeId) -> &mut DmxModule {
    match engine.nodes.get_mut(id).unwrap() {
        AppNode::DmxModule(node) => node,
        _ => unreachable!(),
    }
}
pub(in super::super) fn turn(engine: &mut crate::app::AppEngine) {
    engine.apply_edits().unwrap();
    engine.dispatch_inbox(ExecutionPhase::EngineTick).unwrap();
    engine.apply_edits().unwrap();
    engine.run_tick(Duration::from_millis(1)).unwrap();
    engine.apply_edits().unwrap();
}
pub(in super::super) fn set(engine: &mut crate::app::AppEngine, id: NodeId, value: ParamValue) {
    engine.edits.push(Edit::SetParam {
        node: id,
        value,
        behaviour: ParameterEventBehaviour::Append,
    });
    engine.apply_edits().unwrap();
}
pub(in super::super) fn fixture(destination: &UdpSocket) -> (crate::app::AppEngine, NodeId) {
    fixture_protocol(destination, super::super::DmxProtocol::ArtNet)
}
pub(in super::super) fn fixture_protocol(
    destination: &UdpSocket,
    protocol: super::super::DmxProtocol,
) -> (crate::app::AppEngine, NodeId) {
    let mut engine = crate::app::AppEngine::new(Folder::new("root").into());
    let mut node = DmxModule::create();
    node.node_data_mut().meta.enabled = false;
    engine.add_node(node.into(), None);
    for _ in 0..8 {
        turn(&mut engine);
    }
    let id = engine.nodes.get(engine.root).unwrap().node_data().first_child.unwrap();
    let node = base(&mut engine, id);
    let transport_id = node.transport_type.id();
    let (variant, destination_id) = match protocol {
        DmxProtocol::ArtNet => ("artnet", node.destination.id()),
        DmxProtocol::Sacn => ("sacn", node.sacn_destination.id()),
        DmxProtocol::Usb => unreachable!("fixture uses a UDP socket"),
    };
    set(&mut engine, transport_id, ParamValue::Enum(variant.into()));
    set(
        &mut engine,
        destination_id,
        ParamValue::Str(destination.local_addr().unwrap().to_string()),
    );
    engine.edits.push(Edit::PatchMeta {
        node: id,
        patch: NodeMetaPatch {
            enabled: Some(true),
            ..Default::default()
        },
    });
    engine.apply_edits().unwrap();
    wait_for_transport(&mut engine, id);
    for _ in 0..10 {
        turn(&mut engine);
        std::thread::sleep(Duration::from_millis(1));
    }
    (engine, id)
}

pub(in super::super) fn wait_for_transport(engine: &mut crate::app::AppEngine, id: NodeId) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        turn(engine);
        if base(engine, id)
            .transport
            .as_ref()
            .is_some_and(super::super::DmxTransportHandle::is_ready)
        {
            break;
        }
        assert!(Instant::now() < deadline, "DMX transport did not become ready");
        std::thread::sleep(Duration::from_millis(1));
    }
}
pub(in super::super) fn level(engine: &crate::app::AppEngine, module: NodeId, universe: u16, channel: usize) -> NodeId {
    let snapshot = engine.process_tree_snapshot();
    let group = super::super::universes::group_id(&snapshot, module, universe).expect("DMX universe group");
    snapshot.child_ids_slice(group)[channel - 1]
}

pub(in super::super) fn levels(engine: &crate::app::AppEngine, module: NodeId, universe: u16) -> Vec<u8> {
    let snapshot = engine.process_tree_snapshot();
    let group = super::super::universes::group_id(&snapshot, module, universe).expect("DMX universe group");
    super::super::universes::read_levels(&snapshot, group).unwrap()
}

pub(in super::super) fn set_levels(engine: &mut crate::app::AppEngine, module: NodeId, values: &[u8]) {
    for (index, &value) in values.iter().enumerate() {
        let channel = level(engine, module, 1, index + 1);
        set(engine, channel, ParamValue::Int(i32::from(value)));
    }
}
pub(in super::super) fn receiver() -> UdpSocket {
    let receiver = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    receiver.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    receiver
}
pub(in super::super) fn receive(receiver: &UdpSocket) -> Vec<u8> {
    let mut bytes = [0; 1024];
    let length = receiver.recv(&mut bytes).unwrap();
    let artnet_protocol::ArtCommand::Output(frame) =
        artnet_protocol::ArtCommand::from_buffer(&bytes[..length]).unwrap()
    else {
        panic!("expected ArtDMX")
    };
    frame.data.as_ref().to_vec()
}

#[test]
fn connected_idle_service_is_passive_and_script_output_reports_a_native_outcome() {
    let receiver = receiver();
    let (mut engine, id) = fixture(&receiver);
    for _ in 0..100 {
        turn(&mut engine);
        let stats = engine.tick_stats();
        assert_eq!(stats.callbacks_fired, 0);
        assert_eq!(stats.wake_callbacks_fired, 0);
        assert_eq!(stats.snapshot_rebuilds, 0);
    }
    engine.edits.push(Edit::CallNodeScriptMethod {
        node: id,
        call: ScriptMethodCall::prepare("setChannel", vec![ParamValue::Int(1), ParamValue::Int(42)]).unwrap(),
    });
    engine.apply_edits().unwrap();
    settle(&mut engine, id);
    assert_eq!(receive(&receiver)[0], 42);
    let deadline = Instant::now() + Duration::from_secs(3);
    while !base(&mut engine, id).pending_sends.is_empty() {
        turn(&mut engine);
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    base(&mut engine, id).stop_transport();
}

#[test]
fn same_value_internal_echo_does_not_swallow_the_next_authored_frame_change() {
    let receiver = receiver();
    let (mut engine, id) = fixture(&receiver);
    for _ in 0..2 {
        engine.edits.push(Edit::CallNodeScriptMethod {
            node: id,
            call: ScriptMethodCall::prepare("sendFrame", vec![ParamValue::Str("[7]".into())]).unwrap(),
        });
        engine.apply_edits().unwrap();
        settle(&mut engine, id);
        assert_eq!(receive(&receiver)[0], 7);
        turn(&mut engine);
    }
    let output = level(&engine, id, 1, 1);
    set(&mut engine, output, ParamValue::Int(9));
    settle(&mut engine, id);
    assert_eq!(receive(&receiver)[0], 9);
    base(&mut engine, id).stop_transport();
}

#[test]
fn refused_command_has_no_persisted_frame_side_effect_and_disable_retires_immediately() {
    let receiver = receiver();
    let (mut engine, id) = fixture(&receiver);
    engine.edits.push(Edit::PatchMeta {
        node: id,
        patch: NodeMetaPatch {
            enabled: Some(false),
            ..Default::default()
        },
    });
    engine.apply_edits().unwrap();
    assert!(base(&mut engine, id).transport.is_none());
    let time = engine.time;
    let node = base(&mut engine, id);
    let before = node.output_slots.clone();
    let mut ctx = ProcessCtx::new(ExecutionPhase::EngineTick, time);
    assert!(node.capture_script_output(&mut ctx, "blackout", &[]).unwrap().is_err());
    assert_eq!(node.output_slots, before);
    assert!(ctx.edits.pending.is_empty());
}

#[test]
fn endpoint_text_and_script_json_are_bounded_before_parsing_or_copying() {
    assert!(super::super::parse_slots_json(&" ".repeat(8193)).is_err());
    assert!(script_send_frame(&[ParamValue::Str("0".repeat(1024 * 1024))]).is_err());
    assert!(DmxFrame::with_metadata(1, 0, 100, vec![1; 513]).is_err());
    assert!(DmxFrame::with_metadata(1, 0, 100, vec![1; 512]).is_ok());
}

pub(in super::super) fn settle(engine: &mut crate::app::AppEngine, id: NodeId) {
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut quiet = 0;
    while quiet < 10 {
        turn(engine);
        let stats = engine.tick_stats();
        quiet = if stats.wake_callbacks_fired == 0
            && stats.snapshot_rebuilds == 0
            && !base(engine, id).has_pending_output()
            && base(engine, id).pending_sends.is_empty()
        {
            quiet + 1
        } else {
            0
        };
        assert!(Instant::now() < deadline, "DMX did not settle: {stats:?}");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(base(engine, id).pending_sends.is_empty());
}
