//! USB devices that run slower than they could.

use super::disk::{control, open};
use super::pnp;
use windows::Win32::Devices::DeviceAndDriverInstallation::*;
use windows::Win32::Devices::Usb::*;
use windows::Win32::Foundation::GENERIC_WRITE;
use windows::Win32::Storage::FileSystem::{FILE_FLAGS_AND_ATTRIBUTES, OPEN_EXISTING};
use windows::core::PCWSTR;

pub struct Port {
    pub name: String,
    /// Runs at 5 Gbit/s or more.
    pub fast: bool,
    /// Could run at 5 Gbit/s or more.
    pub able: bool,
}

/// Paths of all hubs, the ones inside the mainboard included.
fn hubs() -> Vec<String> {
    let mut list = vec![];
    unsafe {
        let Ok(set) = SetupDiGetClassDevsW(Some(&GUID_DEVINTERFACE_USB_HUB), PCWSTR::null(), None, DIGCF_PRESENT | DIGCF_DEVICEINTERFACE) else {
            return list;
        };
        for i in 0.. {
            let mut face = SP_DEVICE_INTERFACE_DATA { cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32, ..Default::default() };
            if SetupDiEnumDeviceInterfaces(set, None, &GUID_DEVINTERFACE_USB_HUB, i, &mut face).is_err() {
                break;
            }
            // A size field, then the path. u64 elements keep it aligned.
            let mut buf = [0u64; 256];
            let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
            (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            if SetupDiGetDeviceInterfaceDetailW(set, &face, Some(detail), size_of_val(&buf) as u32, None, None).is_ok() {
                list.extend(PCWSTR((&raw const (*detail).DevicePath) as *const u16).to_string());
            }
        }
        let _ = SetupDiDestroyDeviceInfoList(set);
    }
    list
}

/// Everything plugged into a hub, hubs themselves left out.
pub fn ports(devices: &[pnp::Device]) -> Vec<Port> {
    let mut list = vec![];
    for path in hubs() {
        let Ok(hub) = open(&path, GENERIC_WRITE.0, OPEN_EXISTING, FILE_FLAGS_AND_ATTRIBUTES(0)) else { continue };
        let mut node = [0u8; size_of::<USB_NODE_INFORMATION>()];
        // The request reads and writes the same structure. Its node type comes
        // first, then the hub descriptor with the port count in its third byte.
        if control(&hub, IOCTL_USB_GET_NODE_INFORMATION, Some(&[0u8; size_of::<USB_NODE_INFORMATION>()]), &mut node).is_err() {
            continue;
        }
        for port in 1..=node[6] as u32 {
            // Room for the open pipes that follow the fixed part.
            const SIZE: usize = size_of::<USB_NODE_CONNECTION_INFORMATION_EX>() + 30 * size_of::<USB_PIPE_INFO>();
            let mut ask = [0u8; SIZE];
            ask[..4].copy_from_slice(&port.to_le_bytes());
            let mut answer = [0u8; SIZE];
            if control(&hub, IOCTL_USB_GET_NODE_CONNECTION_INFORMATION_EX, Some(&ask), &mut answer).is_err() {
                continue;
            }
            let info = unsafe { std::ptr::read_unaligned(answer.as_ptr() as *const USB_NODE_CONNECTION_INFORMATION_EX) };
            let state = info.ConnectionStatus;
            if state != DeviceConnected || info.DeviceIsHub {
                continue;
            }
            let size = size_of::<USB_NODE_CONNECTION_INFORMATION_EX_V2>();
            let mut ask = [0u8; size_of::<USB_NODE_CONNECTION_INFORMATION_EX_V2>()];
            ask[..4].copy_from_slice(&port.to_le_bytes());
            ask[4..8].copy_from_slice(&(size as u32).to_le_bytes());
            // Bit 2 says that this program knows USB 3.
            ask[8..12].copy_from_slice(&4u32.to_le_bytes());
            let mut answer = [0u8; size_of::<USB_NODE_CONNECTION_INFORMATION_EX_V2>()];
            if control(&hub, IOCTL_USB_GET_NODE_CONNECTION_INFORMATION_EX_V2, Some(&ask), &mut answer).is_err() {
                continue;
            }
            let (vendor, product) = (info.DeviceDescriptor.idVendor, info.DeviceDescriptor.idProduct);
            let id = format!("USB\\VID_{vendor:04X}&PID_{product:04X}\\");
            list.push(Port {
                name: devices.iter().find(|d| d.id.to_ascii_uppercase().starts_with(&id)).map_or_else(|| format!("USB device {vendor:04X}:{product:04X}"), |d| d.name.clone()),
                fast: answer[12] & 1 != 0,
                able: answer[12] & 2 != 0,
            });
        }
    }
    list
}
