use base64::{engine::general_purpose::STANDARD, Engine};
use std::{
    ffi::OsString,
    os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    path::PathBuf,
    process::{Child, Command, Stdio},
    ptr::null,
    sync::{Arc, Mutex},
};
use windows_sys::Win32::{
    Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{
        SystemInformation::GetSystemDirectoryW,
        Threading::{CreateEventW, SetEvent, WaitForSingleObject, CREATE_NO_WINDOW},
    },
};

const HELPER: &str = include_str!("share.ps1");
type Launcher = Arc<Mutex<Child>>;

// Keep a cancelled launch in this slot until Windows resolves its outstanding UAC prompt.
static STARTING: Mutex<Option<Launcher>> = Mutex::new(None);

pub(super) struct Lease {
    stop: OwnedHandle,
    ready: OwnedHandle,
    launcher: Launcher,
}

impl Lease {
    pub(super) fn start(instance: &str, bus: &str) -> Result<Option<Self>, String> {
        let mut starting = STARTING.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(launcher) = starting.as_ref() {
            if launcher
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .try_wait()
                .map_err(|error| format!("Could not check USB sharing approval: {error}"))?
                .is_none()
            {
                return Ok(None);
            }
        }

        let name = format!("Local\\Chataigne2KeyboardCapture-{}", uuid::Uuid::new_v4());
        let stop = event(&format!("{name}-stop"))?;
        let ready = event(&format!("{name}-ready"))?;
        let command = launcher_command(instance, bus, &name, std::process::id());
        let child = Command::new(powershell()?)
            .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &command])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("Could not request administrator approval for USB capture: {error}"))?;
        let launcher = Arc::new(Mutex::new(child));
        *starting = Some(launcher.clone());
        Ok(Some(Self { stop, ready, launcher }))
    }

    pub(super) fn ready(&self) -> Result<bool, String> {
        let status = self
            .launcher
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .try_wait()
            .map_err(|error| format!("Could not check USB sharing approval: {error}"))?;
        if let Some(status) = status {
            self.release_start_slot();
            return Err(helper_failure(status.code()).into());
        }
        match unsafe { WaitForSingleObject(self.ready.as_raw_handle(), 0) } {
            WAIT_OBJECT_0 => {
                self.release_start_slot();
                Ok(true)
            }
            WAIT_TIMEOUT => Ok(false),
            _ => Err("Could not check whether Windows shared the USB keyboard.".into()),
        }
    }

    fn release_start_slot(&self) {
        let mut starting = STARTING.lock().unwrap_or_else(|error| error.into_inner());
        if starting
            .as_ref()
            .is_some_and(|launcher| Arc::ptr_eq(launcher, &self.launcher))
        {
            *starting = None;
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // The helper also watches the parent process, so a crash releases the share.
        unsafe {
            SetEvent(self.stop.as_raw_handle());
        }
    }
}

fn event(name: &str) -> Result<OwnedHandle, String> {
    let name: Vec<_> = name.encode_utf16().chain(Some(0)).collect();
    let handle = unsafe { CreateEventW(null(), 1, 0, name.as_ptr()) };
    if handle.is_null() {
        return Err(format!(
            "Could not create the USB capture session: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn powershell() -> Result<PathBuf, String> {
    let mut system = [0; 260];
    let size = unsafe { GetSystemDirectoryW(system.as_mut_ptr(), system.len() as u32) } as usize;
    if size == 0 || size >= system.len() {
        return Err("Could not locate Windows PowerShell for USB sharing.".into());
    }
    Ok(PathBuf::from(OsString::from_wide(&system[..size])).join("WindowsPowerShell/v1.0/powershell.exe"))
}

fn launcher_command(instance: &str, bus: &str, name: &str, parent_pid: u32) -> String {
    let settings = capture_settings(instance, bus, name, parent_pid);
    let script = format!(
        "{settings}\n$usbipd = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) 'usbipd-win\\usbipd.exe'\n{HELPER}"
    );
    let elevated = encode_command(&script);
    let launcher = format!(
        concat!(
            "try {{\n",
            "$child = Start-Process -FilePath (Join-Path $PSHOME 'powershell.exe') -Verb RunAs -WindowStyle Hidden ",
            "-ArgumentList '-NoProfile -NonInteractive -EncodedCommand {}' -Wait -PassThru -ErrorAction Stop\n",
            "exit $child.ExitCode\n",
            "}} catch {{ exit 10 }}",
        ),
        elevated,
    );
    encode_command(&launcher)
}

fn capture_settings(instance: &str, bus: &str, name: &str, parent_pid: u32) -> String {
    // Send USB identifiers as data. The elevated PowerShell code is built into Chataigne.
    let settings = serde_json::json!({ "instance": instance, "bus": bus, "name": name, "pid": parent_pid });
    let settings = STANDARD.encode(settings.to_string());
    format!("$capture = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{settings}')) | ConvertFrom-Json")
}

fn encode_command(script: &str) -> String {
    STANDARD.encode(script.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>())
}

fn helper_failure(code: Option<i32>) -> &'static str {
    match code {
        Some(10) => "Administrator approval for USB capture was declined or could not be opened. Toggle Capture Keyboard to retry.",
        Some(11) => "The selected USB keyboard changed before it could be shared. Toggle Capture Keyboard to retry.",
        Some(12) => "USB capture requires usbipd-win to be restricted to the local machine. Its inbound firewall rule allows network access.",
        Some(13) => "usbipd-win could not share the selected keyboard. Toggle Capture Keyboard to retry.",
        _ => "The temporary USB keyboard share ended. Toggle Capture Keyboard to retry.",
    }
}

#[cfg(test)]
mod tests;
