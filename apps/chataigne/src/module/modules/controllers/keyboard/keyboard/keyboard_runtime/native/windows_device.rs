use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use windows_sys::Win32::{
    Devices::{
        DeviceAndDriverInstallation::{
            CM_Get_Child, CM_Get_DevNode_PropertyW, CM_Get_Device_IDW, CM_Get_Parent, CM_Get_Sibling,
            CM_Locate_DevNodeW, CM_LOCATE_DEVNODE_NORMAL, CR_NO_SUCH_DEVNODE, CR_SUCCESS, MAX_DEVICE_ID_LEN,
        },
        HumanInterfaceDevice::{HidD_GetManufacturerString, HidD_GetProductString},
        Properties::{
            DEVPKEY_Device_BusReportedDeviceDesc, DEVPKEY_Device_FriendlyName, DEVPKEY_Device_HardwareIds,
            DEVPROP_TYPE_STRING, DEVPROP_TYPE_STRING_LIST,
        },
    },
    Foundation::{DEVPROPKEY, HANDLE, INVALID_HANDLE_VALUE},
    Storage::FileSystem::{CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING},
};

pub(super) fn keyboard_name(path: &str) -> Option<String> {
    if let Some(handle) = open_hid_metadata(path) {
        let product = hid_string(&handle, HidD_GetProductString);
        let manufacturer = hid_string(&handle, HidD_GetManufacturerString);
        if let Some(product) = product {
            return Some(product_name(manufacturer.as_deref(), &product));
        }
    }
    let node = locate_raw_device(path)?;
    property_string(node, &DEVPKEY_Device_FriendlyName)
        .or_else(|| property_string(node, &DEVPKEY_Device_BusReportedDeviceDesc))
        .or_else(|| property_string(usb_parent(node)?.0, &DEVPKEY_Device_BusReportedDeviceDesc))
}

pub(super) fn capture_instance(path: &str) -> Result<String, String> {
    let (parent, instance) = locate_raw_device(path)
        .and_then(usb_parent)
        .ok_or("Windows capture requires a dedicated USB keyboard.")?;
    // USB/IP attaches the entire physical device. Validate every Windows HID collection
    // before sharing or detaching it, including non-boot interfaces on composite devices.
    if !keyboard_only_subtree(parent).unwrap_or(false) {
        return Err("The selected USB device must expose only keyboard, media, or system controls.".into());
    }
    Ok(instance)
}

fn keyboard_only_subtree(root: u32) -> Option<bool> {
    let mut pending = vec![root];
    let mut keyboard = false;
    let mut visited = 0;
    while let Some(node) = pending.pop() {
        visited += 1;
        if visited > 64 {
            return Some(false);
        }
        let mut child = 0;
        match unsafe { CM_Get_Child(&mut child, node, 0) } {
            CR_SUCCESS => loop {
                if pending.len() == 64 {
                    return Some(false);
                }
                pending.push(child);
                let mut sibling = 0;
                match unsafe { CM_Get_Sibling(&mut sibling, child, 0) } {
                    CR_SUCCESS => child = sibling,
                    CR_NO_SUCH_DEVNODE => break,
                    _ => return None,
                }
            },
            CR_NO_SUCH_DEVNODE => {
                let ids = property(node, &DEVPKEY_Device_HardwareIds, DEVPROP_TYPE_STRING_LIST)?;
                match collection_kind(&ids)? {
                    CollectionKind::Keyboard => keyboard = true,
                    CollectionKind::Auxiliary => {}
                }
            }
            _ => return None,
        }
    }
    Some(keyboard)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CollectionKind {
    Keyboard,
    Auxiliary,
}

fn collection_kind(ids: &[u16]) -> Option<CollectionKind> {
    // Windows exposes the report descriptor's top-level usage as a HID hardware ID.
    let mut kind = None;
    for id in ids.split(|&unit| unit == 0).filter(|id| !id.is_empty()) {
        let id = String::from_utf16(id).ok()?.to_ascii_uppercase();
        if let Some(usage) = id.strip_prefix("HID_DEVICE_UP:") {
            let current = match usage {
                "0001_U:0006" | "0001_U:0007" => CollectionKind::Keyboard,
                "0001_U:0080" | "000C_U:0001" => CollectionKind::Auxiliary,
                _ => return None,
            };
            if kind.is_some_and(|kind| kind != current) {
                return None;
            }
            kind = Some(current);
        }
    }
    kind
}

fn locate_raw_device(path: &str) -> Option<u32> {
    let iface = path.strip_prefix(r"\\?\").or_else(|| path.strip_prefix(r"\??\"))?;
    let (instance, _) = iface.split_once("#{")?;
    let instance: Vec<_> = instance.replace('#', "\\").encode_utf16().chain(Some(0)).collect();
    let mut node = 0;
    (unsafe { CM_Locate_DevNodeW(&mut node, instance.as_ptr(), CM_LOCATE_DEVNODE_NORMAL) } == CR_SUCCESS)
        .then_some(node)
}

fn usb_parent(mut node: u32) -> Option<(u32, String)> {
    for _ in 0..8 {
        let mut id = [0; MAX_DEVICE_ID_LEN as usize];
        if unsafe { CM_Get_Device_IDW(node, id.as_mut_ptr(), MAX_DEVICE_ID_LEN, 0) } != CR_SUCCESS {
            return None;
        }
        let length = id.iter().position(|&unit| unit == 0)?;
        let id = String::from_utf16(&id[..length]).ok()?.to_ascii_uppercase();
        if id.starts_with("USB\\VID_")
            && id
                .rsplit_once('\\')
                .is_some_and(|(hardware, _)| !hardware.contains("&MI_"))
        {
            return Some((node, id));
        }
        let mut parent = 0;
        if unsafe { CM_Get_Parent(&mut parent, node, 0) } != CR_SUCCESS {
            return None;
        }
        node = parent;
    }
    None
}

fn property(node: u32, key: &DEVPROPKEY, expected_type: u32) -> Option<Vec<u16>> {
    let mut buffer = vec![0u16; 2048];
    let mut bytes = (buffer.len() * size_of::<u16>()) as u32;
    let mut kind = 0;
    let status = unsafe { CM_Get_DevNode_PropertyW(node, key, &mut kind, buffer.as_mut_ptr().cast(), &mut bytes, 0) };
    if status != CR_SUCCESS
        || kind != expected_type
        || !bytes.is_multiple_of(2)
        || bytes as usize > buffer.len() * size_of::<u16>()
    {
        return None;
    }
    buffer.truncate(bytes as usize / size_of::<u16>());
    Some(buffer)
}

fn property_string(node: u32, key: &DEVPROPKEY) -> Option<String> {
    let value = property(node, key, DEVPROP_TYPE_STRING)?;
    utf16_name(&value)
}

fn open_hid_metadata(path: &str) -> Option<OwnedHandle> {
    // Zero requested access allows querying identifying strings on system keyboards.
    if !path
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(r"\\?\HID#"))
    {
        return None;
    }
    let path: Vec<_> = path.encode_utf16().chain(Some(0)).collect();
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            0,
            null_mut(),
        )
    };
    (handle != INVALID_HANDLE_VALUE).then(|| unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn hid_string(
    handle: &OwnedHandle,
    read: unsafe extern "system" fn(HANDLE, *mut core::ffi::c_void, u32) -> bool,
) -> Option<String> {
    let mut name = [0u16; 126];
    if !unsafe {
        read(
            handle.as_raw_handle(),
            name.as_mut_ptr().cast(),
            size_of_val(&name) as u32,
        )
    } {
        return None;
    }
    utf16_name(&name)
}

fn utf16_name(value: &[u16]) -> Option<String> {
    let end = value.iter().position(|&unit| unit == 0).unwrap_or(value.len());
    let value = String::from_utf16(&value[..end]).ok()?;
    let value = value.trim();
    // Leave room for a manufacturer prefix while respecting the native catalog bound.
    (!value.is_empty() && value.len() <= 400 && !value.chars().any(char::is_control)).then(|| value.to_owned())
}

fn product_name(manufacturer: Option<&str>, product: &str) -> String {
    match manufacturer {
        Some(brand) if !product.to_ascii_lowercase().starts_with(&brand.to_ascii_lowercase()) => {
            format!("{brand} {product}")
        }
        _ => product.to_owned(),
    }
}

#[cfg(test)]
mod tests;
