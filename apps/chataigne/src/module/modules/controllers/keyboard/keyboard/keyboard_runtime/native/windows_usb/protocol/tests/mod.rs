use super::*;
use std::net::TcpListener;

const BOOT_CONFIG: [u8; 25] = [
    9, 2, 25, 0, 1, 1, 0, 0x80, 50, // Configuration
    9, 4, 0, 0, 1, 3, 1, 1, 0, // Interface
    7, 5, 0x81, 3, 8, 0, 10, // Interrupt input endpoint
];

const KEYBOARD_WITH_MEDIA_CONFIG: [u8; 41] = [
    9, 2, 41, 0, 2, 1, 0, 0x80, 50, // Configuration
    9, 4, 0, 0, 1, 3, 1, 1, 0, // Boot keyboard interface
    7, 5, 0x81, 3, 8, 0, 10, // Keyboard interrupt endpoint
    9, 4, 1, 0, 1, 3, 0, 0, 0, // Media and system controls
    7, 5, 0x82, 3, 8, 0, 10, // Auxiliary interrupt endpoint
];

#[test]
fn keyboard_endpoint_ignores_auxiliary_hid_and_rejects_a_mouse_interface() {
    let endpoint = keyboard_endpoint(&BOOT_CONFIG).unwrap();
    assert_eq!(
        (endpoint.configuration, endpoint.interface, endpoint.address),
        (1, 0, 1)
    );

    let media = keyboard_endpoint(&KEYBOARD_WITH_MEDIA_CONFIG).unwrap();
    assert_eq!((media.configuration, media.interface, media.address), (1, 0, 1));
    let mut with_mouse = KEYBOARD_WITH_MEDIA_CONFIG;
    with_mouse[31..33].copy_from_slice(&[1, 2]);
    assert!(keyboard_endpoint(&with_mouse).is_none());
    assert!(keyboard_endpoint(&BOOT_CONFIG[..24]).is_none());
    let mut wrong_class = BOOT_CONFIG;
    wrong_class[16] = 2;
    assert!(keyboard_endpoint(&wrong_class).is_none());
}

#[test]
fn boot_reports_preserve_modifiers_and_reject_rollover() {
    let keys = boot_keys(&[0x42, 0, 4, 4, 88, 0, 0, 0]).unwrap();
    assert_eq!(
        keys,
        BTreeSet::from([
            KeyboardKey::LeftShift,
            KeyboardKey::RightAlt,
            KeyboardKey::A,
            KeyboardKey::NumpadEnter,
        ])
    );
    assert!(boot_keys(&[0, 0, 1, 0, 0, 0, 0, 0]).is_none());
    assert!(boot_keys(&[0; 7]).is_none());
}

#[test]
fn capture_reads_only_the_attached_keyboard_and_closes_the_socket_on_drop() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut import = [0; 40];
        socket.read_exact(&mut import).unwrap();
        assert_eq!(be32(&import, 0), 0x0111_8003);
        assert_eq!(&import[8..11], b"1-2");
        socket.write_all(&[1, 0x11, 0, 3, 0, 0, 0, 0]).unwrap();
        let mut description = [0; 312];
        description[256..259].copy_from_slice(b"1-2");
        description[288..292].copy_from_slice(&1u32.to_be_bytes());
        description[292..296].copy_from_slice(&2u32.to_be_bytes());
        description[300..304].copy_from_slice(&[0x12, 0x34, 0x56, 0x78]);
        socket.write_all(&description).unwrap();

        for (setup, payload) in [
            (Some((0x80, 6)), &KEYBOARD_WITH_MEDIA_CONFIG[..9]),
            (Some((0x80, 6)), &KEYBOARD_WITH_MEDIA_CONFIG[..]),
            (Some((0, 9)), &[][..]),
            (Some((0x21, 0x0b)), &[][..]),
            (None, &[0, 0, 4, 0, 0, 0, 0, 0][..]),
            (None, &[0; 8][..]),
        ] {
            let mut request = [0; HEADER_SIZE];
            socket.read_exact(&mut request).unwrap();
            assert_eq!(be32(&request, 0), 1);
            assert_eq!(be32(&request, 8), 0x0001_0002);
            if let Some((kind, command)) = setup {
                assert_eq!(&request[40..42], &[kind, command]);
            } else {
                assert_eq!(be32(&request, 16), 1);
            }
            let mut response = [0; HEADER_SIZE];
            response[..4].copy_from_slice(&3u32.to_be_bytes());
            response[4..8].copy_from_slice(&request[4..8]);
            response[24..28].copy_from_slice(&(payload.len() as u32).to_be_bytes());
            socket.write_all(&response[..20]).unwrap();
            socket.write_all(&response[20..]).unwrap();
            socket.write_all(payload).unwrap();
        }
        assert_eq!(socket.read(&mut [0]).unwrap(), 0);
    });

    let socket = TcpStream::connect(address).unwrap();
    let mut keyboard = Keyboard::attach_socket(socket, "1-2", r"USB\VID_1234&PID_5678\TEST", &|| false).unwrap();
    let mut events = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while events.len() < 2 && Instant::now() < deadline {
        events.extend(keyboard.poll().unwrap());
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        events,
        vec![
            KeyboardInputEvent::KeyChanged {
                key: KeyboardKey::A,
                pressed: true
            },
            KeyboardInputEvent::KeyChanged {
                key: KeyboardKey::A,
                pressed: false
            },
        ]
    );
    drop(keyboard);
    server.join().unwrap();
}
