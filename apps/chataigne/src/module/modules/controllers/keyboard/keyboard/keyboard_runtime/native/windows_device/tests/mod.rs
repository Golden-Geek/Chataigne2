use super::*;

#[test]
fn keyboard_device_labels_prefer_the_manufacturer_and_product() {
    assert_eq!(product_name(Some("Logitech"), "USB Keyboard"), "Logitech USB Keyboard");
    assert_eq!(product_name(Some("Logitech"), "LOGITECH K120"), "LOGITECH K120");
    assert_eq!(product_name(None, "Built-in Keyboard"), "Built-in Keyboard");
}

#[test]
fn keyboard_capture_tolerates_media_and_system_collections_but_rejects_mice() {
    let classify = |ids: &str| collection_kind(&ids.encode_utf16().collect::<Vec<_>>());
    assert_eq!(
        classify("HID_DEVICE_SYSTEM_KEYBOARD\0HID_DEVICE_UP:0001_U:0006\0HID_DEVICE\0\0"),
        Some(CollectionKind::Keyboard)
    );
    assert_eq!(
        classify("HID_DEVICE_UP:000c_U:0001\0HID_DEVICE\0\0"),
        Some(CollectionKind::Auxiliary)
    );
    assert_eq!(
        classify("HID_DEVICE_UP:0001_U:0080\0HID_DEVICE\0\0"),
        Some(CollectionKind::Auxiliary)
    );
    assert_eq!(classify("HID_DEVICE_UP:0001_U:0002\0HID_DEVICE\0\0"), None);
    assert_eq!(classify("USBSTOR\\DISK\0\0"), None);
}
