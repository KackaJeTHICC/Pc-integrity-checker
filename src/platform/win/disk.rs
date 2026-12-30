//! Drives, volumes and health data.

// The bus type constants come from Windows headers and keep their names.
#![allow(non_upper_case_globals)]

use super::super::smart::{Health, parse_ata, parse_nvme};
use super::super::{Drive, Volume};
use super::query;
use std::io;
use std::path::Path;
use windows::Win32::Foundation::{CloseHandle, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::IO::{DeviceIoControl, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Ioctl::*;
use windows::Win32::System::Threading::CreateEventW;
use windows::core::HSTRING;

pub(super) struct Handle(HANDLE);
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}
impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

pub(super) fn open(path: &str, access: u32, create: FILE_CREATION_DISPOSITION, flags: FILE_FLAGS_AND_ATTRIBUTES) -> io::Result<Handle> {
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    let h = unsafe { CreateFileW(&HSTRING::from(path), access, share, None, create, flags, None) }?;
    Ok(Handle(h))
}

pub(super) fn control<I>(h: &Handle, code: u32, input: Option<&I>, output: &mut [u8]) -> windows::core::Result<usize> {
    let mut got = 0;
    unsafe {
        DeviceIoControl(
            h.0,
            code,
            input.map(|i| i as *const I as *const _),
            input.map_or(0, |_| size_of::<I>() as u32),
            Some(output.as_mut_ptr() as *mut _),
            output.len() as u32,
            Some(&mut got),
            None,
        )?;
    }
    Ok(got as usize)
}

/// A file or drive opened around the system cache, usable from many threads at
/// once.
pub struct DirectFile(Handle);

impl DirectFile {
    /// Opens a drive for reading only.
    pub fn open_drive(path: &str) -> io::Result<Self> {
        open(path, GENERIC_READ.0, OPEN_EXISTING, FILE_FLAG_NO_BUFFERING | FILE_FLAG_OVERLAPPED).map(DirectFile)
    }

    /// Creates a new file. Fails if it already exists.
    pub fn create_new(path: &Path) -> io::Result<Self> {
        let flags = FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH | FILE_FLAG_OVERLAPPED;
        open(&path.to_string_lossy(), GENERIC_READ.0 | GENERIC_WRITE.0, CREATE_NEW, flags).map(DirectFile)
    }

    fn transfer(&self, offset: u64, start: impl FnOnce(*mut OVERLAPPED) -> windows::core::Result<()>) -> io::Result<usize> {
        unsafe {
            let event = Handle(CreateEventW(None, true, false, None)?);
            let mut o = OVERLAPPED { hEvent: event.0, ..Default::default() };
            o.Anonymous.Anonymous.Offset = offset as u32;
            o.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
            if let Err(e) = start(&mut o)
                && e.code() != ERROR_IO_PENDING.to_hresult()
            {
                return Err(e.into());
            }
            // Always wait: the buffer must outlive the request.
            let mut got = 0;
            GetOverlappedResult(self.0.0, &o, &mut got, true)?;
            Ok(got as usize)
        }
    }

    pub fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        self.transfer(offset, |o| unsafe { ReadFile(self.0.0, Some(buf), None, Some(o)) })
    }

    pub fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        let n = self.transfer(offset, |o| unsafe { WriteFile(self.0.0, Some(buf), None, Some(o)) })?;
        if n == buf.len() { Ok(()) } else { Err(io::Error::other(format!("only {n} of {} bytes written", buf.len()))) }
    }

    pub fn flush(&self) -> io::Result<()> {
        Ok(unsafe { FlushFileBuffers(self.0.0) }?)
    }
}

fn number(path: &str) -> u32 {
    path.trim_start_matches(|c: char| !c.is_ascii_digit()).parse().unwrap_or(0)
}

fn property(h: &Handle, id: STORAGE_PROPERTY_ID, out: &mut [u8]) -> Option<usize> {
    let q = STORAGE_PROPERTY_QUERY { PropertyId: id, QueryType: PropertyStandardQuery, ..Default::default() };
    control(h, IOCTL_STORAGE_QUERY_PROPERTY, Some(&q), out).ok()
}

fn read_struct<T: Copy>(buf: &[u8]) -> Option<T> {
    (buf.len() >= size_of::<T>()).then(|| unsafe { std::ptr::read_unaligned(buf.as_ptr() as *const T) })
}

pub fn drives() -> Vec<Drive> {
    // Windows leaves gaps in the numbers after drives are removed.
    (0..64).filter_map(|n| describe(&format!(r"\\.\PhysicalDrive{n}"))).collect()
}

fn describe(path: &str) -> Option<Drive> {
    // Zero access is enough to ask questions and never wakes a drive's data.
    let h = open(path, 0, OPEN_EXISTING, FILE_FLAGS_AND_ATTRIBUTES(0)).ok()?;
    let mut buf = [0u8; 1024];
    let n = control::<()>(&h, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, None, &mut buf).ok()?;
    // The structure ends in optional data, so accept its fixed part alone.
    let size = i64::from_le_bytes(buf[24..32].try_into().ok()?) as u64;
    let sector = u32::from_le_bytes(buf[20..24].try_into().ok()?);
    if n < 32 || size == 0 {
        return None;
    }
    let mut buf = [0u8; 4096];
    property(&h, StorageDeviceProperty, &mut buf)?;
    let d: STORAGE_DEVICE_DESCRIPTOR = read_struct(&buf)?;
    let text = |at: u32| {
        let s = buf.get(at as usize..).filter(|_| at > 0).unwrap_or(&[]);
        String::from_utf8_lossy(&s[..s.iter().position(|b| *b == 0).unwrap_or(0)]).trim().to_string()
    };
    let (vendor, product) = (text(d.VendorIdOffset), text(d.ProductIdOffset));
    let mut penalty = [0u8; 16];
    let rotational = property(&h, StorageDeviceSeekPenaltyProperty, &mut penalty).is_some_and(|n| n >= 9 && penalty[8] != 0);
    let bus = match d.BusType {
        BusTypeNvme => "NVMe",
        BusTypeSata => "SATA",
        BusTypeAta | BusTypeAtapi => "ATA",
        BusTypeUsb => "USB",
        BusTypeSas => "SAS",
        BusTypeScsi => "SCSI",
        BusTypeRAID => "RAID",
        BusTypeSd | BusTypeMmc => "Card",
        BusTypeVirtual | BusTypeFileBackedVirtual => "Virtual",
        _ => "Other",
    };
    Some(Drive {
        path: path.into(),
        model: format!("{vendor} {product}").trim().to_string(),
        serial: text(d.SerialNumberOffset),
        firmware: text(d.ProductRevisionOffset),
        bus: bus.into(),
        size,
        sector: sector.max(512),
        rotational,
        removable: d.RemovableMedia,
    })
}

/// Free bytes where this folder is.
pub fn free(dir: &std::path::Path) -> Option<u64> {
    let mut free = 0u64;
    unsafe { GetDiskFreeSpaceExW(&HSTRING::from(dir), Some(&mut free), None, None).ok()? };
    Some(free)
}

pub fn volumes() -> Vec<Volume> {
    const DRIVE_FIXED: u32 = 3;
    let mask = unsafe { GetLogicalDrives() };
    let mut list = vec![];
    for n in (0..26).filter(|n| mask >> n & 1 == 1) {
        let root = format!("{}:\\", (b'A' + n as u8) as char);
        let wide = HSTRING::from(&root);
        unsafe {
            if GetDriveTypeW(&wide) != DRIVE_FIXED {
                continue;
            }
            let (mut free, mut total, mut flags) = (0u64, 0u64, 0u32);
            const READ_ONLY: u32 = 0x80000;
            if GetVolumeInformationW(&wide, None, None, None, Some(&mut flags), None).is_err()
                || flags & READ_ONLY != 0
                || GetDiskFreeSpaceExW(&wide, Some(&mut free), Some(&mut total), None).is_err()
            {
                continue;
            }
            list.push(Volume { label: root[..2].into(), root: root.into(), total, free });
        }
    }
    list
}

pub fn smart(drive: &Drive) -> Option<Health> {
    let h = match drive.bus.as_str() {
        "NVMe" => nvme(drive),
        "SATA" | "ATA" | "RAID" => ata(drive),
        _ => None,
    };
    h.or_else(|| counters(drive))
}

fn nvme(drive: &Drive) -> Option<Health> {
    let h = open(&drive.path, 0, OPEN_EXISTING, FILE_FLAGS_AND_ATTRIBUTES(0)).ok()?;
    // STORAGE_PROPERTY_QUERY whose additional data is the protocol request.
    #[repr(C)]
    struct Query {
        id: STORAGE_PROPERTY_ID,
        kind: STORAGE_QUERY_TYPE,
        data: STORAGE_PROTOCOL_SPECIFIC_DATA,
    }
    const LOG: usize = 512;
    const HEAD: usize = size_of::<STORAGE_PROTOCOL_SPECIFIC_DATA>();
    [StorageDeviceProtocolSpecificProperty, StorageAdapterProtocolSpecificProperty].into_iter().find_map(|id| {
        let q = Query {
            id,
            kind: PropertyStandardQuery,
            data: STORAGE_PROTOCOL_SPECIFIC_DATA {
                ProtocolType: ProtocolTypeNvme,
                DataType: NVMeDataTypeLogPage.0 as u32,
                ProtocolDataRequestValue: 0x02, // SMART / Health Information
                ProtocolDataOffset: HEAD as u32,
                ProtocolDataLength: LOG as u32,
                ..Default::default()
            },
        };
        let mut out = [0u8; 8 + HEAD + LOG];
        control(&h, IOCTL_STORAGE_QUERY_PROPERTY, Some(&q), &mut out).ok()?;
        parse_nvme(&out[8 + HEAD..])
    })
}

fn ata(drive: &Drive) -> Option<Health> {
    // Windows hands out ATA health data only on a read-write handle. Nothing is
    // ever written through it.
    let h = open(&drive.path, GENERIC_READ.0 | GENERIC_WRITE.0, OPEN_EXISTING, FILE_FLAGS_AND_ATTRIBUTES(0)).ok()?;
    let page = |feature: u8| {
        let request = SENDCMDINPARAMS {
            cBufferSize: 512,
            irDriveRegs: IDEREGS {
                bFeaturesReg: feature,
                bSectorCountReg: 1,
                bSectorNumberReg: 1,
                bCylLowReg: 0x4F,
                bCylHighReg: 0xC2,
                bDriveHeadReg: 0xA0,
                bCommandReg: 0xB0,
                ..Default::default()
            },
            bDriveNumber: number(&drive.path) as u8,
            ..Default::default()
        };
        const HEAD: usize = std::mem::offset_of!(SENDCMDOUTPARAMS, bBuffer);
        let mut out = [0u8; HEAD + 512];
        control(&h, SMART_RCV_DRIVE_DATA, Some(&request), &mut out).ok()?;
        Some(out[HEAD..].to_vec())
    };
    parse_ata(&page(0xD0)?, &page(0xD1).unwrap_or_default())
}

/// What Windows itself collected, for drives that answer neither way.
fn counters(drive: &Drive) -> Option<Health> {
    let rows = query::wmi(r"ROOT\Microsoft\Windows\Storage", "SELECT * FROM MSFT_StorageReliabilityCounter").ok()?;
    let id = number(&drive.path).to_string();
    let row = rows.iter().find(|r| r.text("DeviceId") == id)?;
    let h = Health {
        source: "Windows storage counters".into(),
        temperature: row.number("Temperature").filter(|t| *t > 0).map(|t| t as i64),
        worn_percent: row.number("Wear"),
        power_on_hours: row.number("PowerOnHours"),
        uncorrectable: row.number("ReadErrorsUncorrected"),
        ..Default::default()
    };
    let empty = Health { source: h.source.clone(), ..Default::default() };
    (h != empty).then_some(h)
}

/// True when the volume is marked for repair.
pub fn is_dirty(volume: &str) -> io::Result<bool> {
    let h = open(&format!(r"\\.\{volume}"), GENERIC_READ.0, OPEN_EXISTING, FILE_FLAGS_AND_ATTRIBUTES(0))?;
    let mut out = [0u8; 4];
    control::<()>(&h, FSCTL_IS_VOLUME_DIRTY, None, &mut out)?;
    Ok(out[0] & 1 == 1)
}
