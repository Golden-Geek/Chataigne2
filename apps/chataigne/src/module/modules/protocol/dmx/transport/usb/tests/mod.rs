use super::*;
use crate::app::module_modules_protocol_dmx::{
    DmxProtocol,
    settings::{UsbConfig, UsbProfile},
    transport::OutputContinuity,
};
use std::net::{Ipv4Addr, SocketAddr};

#[test]
fn widget_profiles_encode_full_universes_with_null_start_code() {
    let payload = dmx_payload(&[0x7e, 0xe7, 255]);
    for (profile, label) in [
        (UsbProfile::Pro, 6),
        (UsbProfile::DmxKingFirst, 100),
        (UsbProfile::DmxKingSecond, 101),
    ] {
        let mut wire = Vec::new();
        write_widget(&mut wire, profile.output_label().unwrap(), &payload).unwrap();
        assert_eq!(&wire[..8], &[0x7e, label, 1, 2, 0, 0x7e, 0xe7, 255]);
        assert_eq!(wire.len(), 518);
        assert!(wire[8..517].iter().all(|slot| *slot == 0));
        assert_eq!(wire[517], 0xe7);
    }
    assert!(dmx_payload(&[]).iter().all(|slot| *slot == 0));
}

#[test]
fn widget_receiver_handles_partial_and_joined_packets_and_recovers_after_bad_lengths() {
    let mut receiver = WidgetReceiver::new();
    receiver
        .buffer
        .extend_from_slice(&[0x12, START, RECEIVED_DMX, 0xff, 0xff]);
    assert!(matches!(receiver.next(), Some(ReceivePoll::Invalid(_))));
    let mut wire = Vec::new();
    write_widget(&mut wire, RECEIVED_DMX, &[0, 0xcc, 1]).unwrap();
    write_widget(&mut wire, RECEIVED_DMX, &[1, 0, 2]).unwrap();
    write_widget(&mut wire, RECEIVED_DMX, &[0, 0, START, END]).unwrap();
    receiver.buffer.extend_from_slice(&wire[..5]);
    assert!(receiver.next().is_none());
    receiver.buffer.extend_from_slice(&wire[5..]);
    assert!(matches!(receiver.next(), Some(ReceivePoll::Ignored)));
    assert!(matches!(receiver.next(), Some(ReceivePoll::Invalid(_))));
    let Some(ReceivePoll::Frame(frame)) = receiver.next() else {
        panic!("expected reassembled DMX data");
    };
    assert_eq!(frame.universe, 1);
    assert_eq!(frame.slots, [START, END]);
    assert!(receiver.next().is_none());
}

#[test]
fn open_dmx_repeats_a_static_look_and_reconnects_with_the_last_confirmed_frame() {
    let config = DmxTransportConfig {
        protocol: DmxProtocol::Usb,
        source_id: [1; 16],
        bind_ip: Ipv4Addr::UNSPECIFIED.into(),
        listen_port: 0,
        receive_enabled: false,
        universe: 1,
        extra_universes: Vec::new(),
        destination: None,
        usb: Some(UsbConfig::Serial {
            port_name: "COM1".into(),
            profile: UsbProfile::OpenDmx,
        }),
    };
    let mut continuity = OutputContinuity::default();
    let first = continuity.claim(&config);
    let start = Instant::now();
    let mut captured = Vec::new();
    let mut emit = |slots: &[u8], address: Option<SocketAddr>| {
        assert!(address.is_none());
        captured.push(slots.to_vec());
        Ok(())
    };
    first
        .send(&DmxFrame::new(1, vec![28]).unwrap(), start, &mut emit)
        .unwrap();
    let refresh = first.deadline(start).unwrap();
    assert!(!first.poll(start, &mut emit).unwrap());
    assert!(first.poll(refresh, &mut emit).unwrap());
    let failed = first.deadline(refresh).unwrap();
    first
        .send(&DmxFrame::new(1, vec![99]).unwrap(), failed, &mut |_, _| {
            Err("unplugged".into())
        })
        .unwrap_err();
    let replacement = continuity.claim(&config);
    let resumed = failed + Duration::from_secs(1);
    assert!(replacement.poll(resumed, &mut emit).unwrap());
    assert_eq!(captured, [vec![28], vec![28], vec![28]]);
}
