use super::*;
use std::process::Output;

const FAKE_SERVICE: &str = r#"
$usbipd = 'Invoke-FakeUsbipd'
function Get-NetFirewallRule {
    [CmdletBinding()] param($DisplayName, $PolicyStore)
}
function Invoke-FakeUsbipd {
    $script:LASTEXITCODE = 0
    switch ($args[0]) {
        'state' {
            ConvertTo-Json -Compress @{ Devices = @(
                @{ InstanceId = $capture.instance; BusId = $capture.bus; IsForced = $false
                   ClientIPAddress = $null; PersistedGuid = $script:deviceGuid }
            ) }
        }
        'bind' {
            if ($args[1] -ne '--busid' -or $args[2] -ne '1-10' -or $script:deviceGuid) {
                throw 'unexpected bind request'
            }
            $script:deviceGuid = 'owned-share'
            'bound'
        }
        'unbind' {
            if ($args[1] -ne '--guid' -or $args[2] -ne 'owned-share') {
                throw 'unexpected unbind request'
            }
            'unbound'
        }
        default { throw 'unexpected command' }
    }
}
"#;

fn run_share(already_shared: bool, cancelled: bool) -> (bool, Output) {
    let name = format!("Local\\Chataigne2KeyboardTest-{}", uuid::Uuid::new_v4());
    let stop = event(&format!("{name}-stop")).unwrap();
    let ready = event(&format!("{name}-ready")).unwrap();
    if cancelled {
        unsafe { SetEvent(stop.as_raw_handle()) };
    }
    let settings = capture_settings(r"USB\VID_1234&PID_5678\TEST'&DEVICE", "1-10", &name, std::process::id());
    let guid = if already_shared { "'existing-share'" } else { "$null" };
    let script = format!("{settings}\n$script:deviceGuid = {guid}\n{FAKE_SERVICE}\n{HELPER}");
    let child = Command::new(powershell().unwrap())
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-EncodedCommand",
            &encode_command(&script),
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let was_ready = !cancelled && unsafe { WaitForSingleObject(ready.as_raw_handle(), 10_000) } == WAIT_OBJECT_0;
    unsafe { SetEvent(stop.as_raw_handle()) };
    let output = child.wait_with_output().unwrap();
    (was_ready, output)
}

#[test]
fn keyboard_helper_binds_and_releases_only_its_own_share() {
    let (ready, output) = run_share(false, false);
    assert!(
        ready && output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).lines().collect::<Vec<_>>(),
        ["bound", "unbound"]
    );

    let (ready, output) = run_share(true, false);
    assert!(
        ready && output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty());
}

#[test]
fn keyboard_helper_skips_a_cancelled_request_before_binding() {
    let (ready, output) = run_share(false, true);
    assert!(!ready);
    assert_eq!(output.status.code(), Some(11));
    assert!(output.stdout.is_empty());
}
