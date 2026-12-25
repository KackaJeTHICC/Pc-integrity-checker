//! Installed devices, their drivers and their PCIe links.

use super::super::{PcieLink, parse};
use chrono::{DateTime, Utc};
use windows::Win32::Devices::DeviceAndDriverInstallation::*;
use windows::Win32::Devices::Properties::*;
use windows::Win32::Foundation::DEVPROPKEY;
use windows::core::{GUID, PCWSTR};

#[derive(Clone, Debug, Default)]
pub struct Device {
    pub name: String,
    pub class: String,
    pub id: String,
    pub parent: String,
    pub problem: u32,
    pub driver_version: String,
    pub driver_provider: String,
    pub driver_date: Option<DateTime<Utc>>,
    pub inf: String,
    pub link: Option<PcieLink>,
}

/// Property `pid` of a PCI device, from pciprop.h.
const fn pci(pid: u32) -> DEVPROPKEY {
    DEVPROPKEY { fmtid: GUID::from_u128(0x3ab22e31_8264_4b4e_9af5_a8d2d8e33e62), pid }
}

struct Set(HDEVINFO);
impl Drop for Set {
    fn drop(&mut self) {
        let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

impl Set {
    fn raw(&self, d: &SP_DEVINFO_DATA, key: DEVPROPKEY) -> Option<Vec<u8>> {
        let mut buf = [0u8; 2048];
        let mut kind = DEVPROPTYPE::default();
        let mut len = 0;
        unsafe { SetupDiGetDevicePropertyW(self.0, d, &key, &mut kind, Some(&mut buf), Some(&mut len), 0) }.ok()?;
        Some(buf[..len as usize].to_vec())
    }

    fn text(&self, d: &SP_DEVINFO_DATA, key: DEVPROPKEY) -> String {
        let wide: Vec<u16> = self
            .raw(d, key)
            .unwrap_or_default()
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|c| *c != 0)
            .collect();
        String::from_utf16_lossy(&wide)
    }

    fn number(&self, d: &SP_DEVINFO_DATA, key: DEVPROPKEY) -> Option<u32> {
        Some(u32::from_le_bytes(self.raw(d, key)?.get(..4)?.try_into().ok()?))
    }
}

/// All devices present now. `bus` limits the list, for example to "PCI".
fn list(bus: Option<&str>) -> Vec<Device> {
    let wide: Option<Vec<u16>> = bus.map(|b| b.encode_utf16().chain([0]).collect());
    let name = wide.as_ref().map_or(PCWSTR::null(), |w| PCWSTR(w.as_ptr()));
    let Ok(set) = (unsafe { SetupDiGetClassDevsW(None, name, None, DIGCF_PRESENT | DIGCF_ALLCLASSES) }) else {
        return vec![];
    };
    let set = Set(set);
    let mut found = vec![];
    for i in 0.. {
        let mut d = SP_DEVINFO_DATA { cbSize: size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
        if unsafe { SetupDiEnumDeviceInfo(set.0, i, &mut d) }.is_err() {
            break;
        }
        let mut id = [0u16; 512];
        let mut len = 0;
        let _ = unsafe { SetupDiGetDeviceInstanceIdW(set.0, &d, Some(&mut id), Some(&mut len)) };
        let id = String::from_utf16_lossy(&id[..(len as usize).saturating_sub(1).min(511)]);
        let name = [DEVPKEY_NAME, DEVPKEY_Device_DeviceDesc].into_iter().map(|k| set.text(&d, k)).find(|n| !n.is_empty()).unwrap_or_else(|| "Unknown device".into());
        let date = set.raw(&d, DEVPKEY_Device_DriverDate).and_then(|b| {
            let ticks = u64::from_le_bytes(b.get(..8)?.try_into().ok()?);
            // 100 ns steps since 1601 to seconds since 1970.
            DateTime::from_timestamp((ticks / 10_000_000) as i64 - 11_644_473_600, 0)
        });
        found.push(Device {
            link: link(&set, &d, &name, &id),
            class: set.text(&d, DEVPKEY_Device_Class),
            parent: set.text(&d, DEVPKEY_Device_Parent),
            problem: set.number(&d, DEVPKEY_Device_ProblemCode).unwrap_or(0),
            driver_version: set.text(&d, DEVPKEY_Device_DriverVersion),
            driver_provider: set.text(&d, DEVPKEY_Device_DriverProvider),
            inf: set.text(&d, DEVPKEY_Device_DriverInfPath),
            driver_date: date,
            name,
            id,
        });
    }
    found
}

fn link(set: &Set, d: &SP_DEVINFO_DATA, name: &str, id: &str) -> Option<PcieLink> {
    let hex = |key: &str| {
        let at = id.find(key)? + key.len();
        u32::from_str_radix(id.get(at..at + 4)?, 16).ok()
    };
    if !id.starts_with("PCI\\") {
        return None;
    }
    let n = |pid| set.number(d, pci(pid)).filter(|v| *v > 0);
    Some(PcieLink {
        name: name.into(),
        vendor: hex("VEN_")?,
        device: hex("DEV_")?,
        speed: n(9)?,
        width: n(10)?,
        max_speed: n(11)?,
        max_width: n(12)?,
    })
}

pub fn devices() -> Vec<Device> {
    list(None)
}

pub fn pcie_links() -> Vec<PcieLink> {
    let mut all = list(Some("PCI"));
    let bridge = |d: &Device| d.id.starts_with("PCI\\") && d.class == "System" && d.link.is_some();
    let pairs: Vec<_> = parse::slot_links(&all, |d| &d.id, |d| &d.parent, bridge).into_iter().filter(|(i, _)| all[*i].class == "Display").collect();
    for (card, switch) in pairs {
        if let (Some(slot), Some(mut link)) = (all[switch].link.clone(), all[card].link.clone()) {
            (link.speed, link.width) = (slot.speed, slot.width);
            (link.max_speed, link.max_width) = (slot.max_speed, slot.max_width);
            all[card].link = Some(link);
        }
    }
    all.into_iter().filter_map(|d| d.link).collect()
}
