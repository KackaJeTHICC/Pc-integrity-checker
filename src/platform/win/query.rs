//! Questions to Windows: WMI, the event log and the registry.

use super::super::parse::{self, Event};
use chrono::{DateTime, Local, Utc};
use std::collections::HashMap;
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::EventLog::*;
use windows::Win32::System::Registry::*;
use windows::core::HSTRING;
use wmi::{Variant, WMIConnection};

pub struct Row(HashMap<String, Variant>);

impl Row {
    pub fn text(&self, name: &str) -> String {
        match self.0.get(name) {
            Some(Variant::String(s)) => s.trim().to_string(),
            Some(Variant::Bool(b)) => b.to_string(),
            _ => self.number(name).map(|n| n.to_string()).unwrap_or_default(),
        }
    }

    pub fn number(&self, name: &str) -> Option<u64> {
        number(self.0.get(name)?)
    }

    pub fn flag(&self, name: &str) -> Option<bool> {
        match self.0.get(name)? {
            Variant::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn numbers(&self, name: &str) -> Vec<u64> {
        match self.0.get(name) {
            Some(Variant::Array(a)) => a.iter().filter_map(number).collect(),
            _ => vec![],
        }
    }
}

fn number(v: &Variant) -> Option<u64> {
    Some(match v {
        // 64-bit numbers arrive as text.
        Variant::String(s) => s.trim().parse().ok()?,
        Variant::I1(n) => u64::try_from(*n).ok()?,
        Variant::I2(n) => u64::try_from(*n).ok()?,
        Variant::I4(n) => u64::try_from(*n).ok()?,
        Variant::I8(n) => u64::try_from(*n).ok()?,
        Variant::UI1(n) => *n as u64,
        Variant::UI2(n) => *n as u64,
        Variant::UI4(n) => *n as u64,
        Variant::UI8(n) => *n,
        _ => return None,
    })
}

pub fn wmi(namespace: &str, query: &str) -> anyhow::Result<Vec<Row>> {
    let rows: Vec<HashMap<String, Variant>> = WMIConnection::with_namespace_path(namespace)?.raw_query(query)?;
    Ok(rows.into_iter().map(Row).collect())
}

pub fn cim(query: &str) -> anyhow::Result<Vec<Row>> {
    wmi(r"ROOT\CIMV2", query)
}

/// Events from the System log, newest first.
pub fn events(filter: &str, since: DateTime<Local>, most: usize) -> anyhow::Result<Vec<Event>> {
    log_events("System", filter, since, most)
}

pub fn log_events(log: &str, filter: &str, since: DateTime<Local>, most: usize) -> anyhow::Result<Vec<Event>> {
    let time = since.with_timezone(&Utc).format("%Y-%m-%dT%H:%M:%S%.3fZ");
    let query = format!("*[System[TimeCreated[@SystemTime>='{time}'] and ({filter})]]");
    let mut list = vec![];
    unsafe {
        let set = EvtQuery(
            None,
            &HSTRING::from(log),
            &HSTRING::from(query),
            EvtQueryChannelPath.0 | EvtQueryReverseDirection.0,
        )?;
        let mut batch = [0isize; 32];
        let mut buf = vec![0u16; 1 << 15];
        'read: loop {
            let mut got = 0;
            if EvtNext(set, &mut batch, 5000, 0, &mut got).is_err() || got == 0 {
                break;
            }
            for h in &batch[..got as usize] {
                let h = EVT_HANDLE(*h);
                let (mut used, mut count) = (0, 0);
                let size = buf.len() as u32 * 2;
                // An event larger than 64 KB is skipped. None of interest are.
                if EvtRender(None, h, EvtRenderEventXml.0, size, Some(buf.as_mut_ptr() as *mut _), &mut used, &mut count).is_ok() {
                    let text = String::from_utf16_lossy(&buf[..(used as usize / 2).saturating_sub(1)]);
                    list.extend(parse::event(&text));
                }
                let _ = EvtClose(h);
            }
            if list.len() >= most {
                break 'read;
            }
        }
        let _ = EvtClose(set);
    }
    Ok(list)
}

/// Every event `parse::meaning` may know.
pub fn hardware_events(since: DateTime<Local>) -> anyhow::Result<Vec<Event>> {
    let providers = [
        "Microsoft-Windows-WHEA-Logger",
        "disk",
        "storahci",
        "stornvme",
        "iaStorA",
        "iaStorAC",
        "iaStorAVD",
        "Ntfs",
        "Microsoft-Windows-Ntfs",
        "Display",
        "nvlddmkm",
        "Microsoft-Windows-Kernel-Processor-Power",
        "Microsoft-Windows-MemoryDiagnostics-Results",
    ];
    // One question each, so a flood from one source can't push out the others.
    let mut list = vec![];
    for p in providers {
        list.extend(events(&format!("Provider[@Name='{p}']"), since, 5000)?);
    }
    Ok(list)
}

fn registry_raw(path: &str, name: &str, kind: REG_ROUTINE_FLAGS, buf: &mut [u8]) -> Option<usize> {
    let mut len = buf.len() as u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &HSTRING::from(path),
            &HSTRING::from(name),
            kind,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut len),
        )
    };
    (r == ERROR_SUCCESS).then_some(len as usize)
}

pub fn registry_number(path: &str, name: &str) -> Option<u32> {
    let mut buf = [0u8; 4];
    registry_raw(path, name, RRF_RT_REG_DWORD, &mut buf)?;
    Some(u32::from_le_bytes(buf))
}

pub fn registry_bytes(path: &str, name: &str) -> Option<Vec<u8>> {
    let mut buf = [0u8; 1024];
    let len = registry_raw(path, name, RRF_RT_REG_BINARY, &mut buf)?;
    Some(buf[..len].to_vec())
}

pub fn registry_text(path: &str, name: &str) -> Option<String> {
    let mut buf = [0u8; 1024];
    let len = registry_raw(path, name, RRF_RT_REG_SZ, &mut buf)?;
    let wide: Vec<u16> = buf[..len].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|c| *c != 0).collect();
    Some(String::from_utf16_lossy(&wide))
}

pub fn registry_key_exists(path: &str) -> bool {
    let mut key = HKEY::default();
    unsafe {
        let found = RegOpenKeyExW(HKEY_LOCAL_MACHINE, &HSTRING::from(path), None, KEY_READ, &mut key) == ERROR_SUCCESS;
        if found {
            let _ = RegCloseKey(key);
        }
        found
    }
}
