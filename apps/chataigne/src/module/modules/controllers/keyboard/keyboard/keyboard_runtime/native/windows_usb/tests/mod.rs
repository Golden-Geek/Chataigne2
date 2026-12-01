use super::*;

struct TestRaw(Option<KeyboardRuntimeEvent>);

impl Provider for TestRaw {
    fn poll(&mut self) -> Result<Vec<KeyboardRuntimeEvent>, String> {
        Ok(self.0.take().into_iter().collect())
    }
}

#[test]
fn keyboard_setup_error_survives_windows_removal_and_reenumeration() {
    let mut input = Input::new(TestRaw(None));
    input.selection = "selected".into();
    input.capture = true;
    let error = "USB keyboard setup failed. Toggle Capture Keyboard to retry.".to_owned();
    input.reject_capture(error.clone());

    for devices in [
        Vec::new(),
        vec![DiscoveredKeyboardDevice {
            index: 0,
            variant_id: "selected".into(),
            label: "Logitech USB Keyboard".into(),
            details: String::new(),
        }],
    ] {
        input.raw.0 = Some(KeyboardRuntimeEvent::DevicesChanged(devices));
        input.poll_configured("selected", true, &|| false).unwrap();
        assert_eq!(input.status, Some(CaptureStatus::Unavailable(error.clone())));
    }
    input.poll_configured("selected", false, &|| false).unwrap();
    assert_eq!(input.status, Some(CaptureStatus::Off));
}

#[test]
fn keyboard_recovery_requires_physical_departure_then_presence() {
    let mut recovery = Recovery {
        instance: "test".into(),
        error: String::new(),
        was_absent: false,
    };
    assert!(!recovery.observe_presence(true));
    assert!(!recovery.observe_presence(true));
    assert!(!recovery.observe_presence(false));
    assert!(recovery.observe_presence(true));
}
