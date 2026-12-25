//! Small network helpers.

use std::net::Ipv4Addr;
use windows::Win32::NetworkManagement::IpHelper::*;
use windows::Win32::Networking::WinHttp::*;
use windows::core::{HSTRING, PCWSTR, w};

/// Sends `count` pings, or gives up after five if none was answered. Returns the time of each answer in ms, `None` for lost.
pub fn ping(to: Ipv4Addr, count: usize, go_on: &dyn Fn() -> bool) -> anyhow::Result<Vec<Option<u32>>> {
    let mut list = vec![];
    unsafe {
        let h = IcmpCreateFile()?;
        let data = [0x55u8; 32];
        // Room for one reply with its data, plus what the API asks for.
        let mut reply = [0u64; 32];
        for _ in 0..count {
            if !go_on() || (list.len() == 5 && list.iter().all(Option::is_none)) {
                break;
            }
            let n = IcmpSendEcho(
                h,
                u32::from_ne_bytes(to.octets()),
                data.as_ptr() as *const _,
                data.len() as u16,
                None,
                reply.as_mut_ptr() as *mut _,
                size_of_val(&reply) as u32,
                1000,
            );
            let r = &*(reply.as_ptr() as *const ICMP_ECHO_REPLY);
            list.push((n > 0 && r.Status == 0).then_some(r.RoundTripTime));
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let _ = IcmpCloseHandle(h);
    }
    Ok(list)
}

pub struct Response {
    pub date: String,
    pub body: Vec<u8>,
}

/// HTTPS GET through the system proxy settings, at most 4 MB.
pub fn https_get(host: &str, path: &str) -> anyhow::Result<Response> {
    get(host, path, true)
}

/// The same without encryption, for the one question a wrong clock would break:
/// certificates look expired when the clock is off.
pub fn http_get(host: &str, path: &str) -> anyhow::Result<Response> {
    get(host, path, false)
}

fn get(host: &str, path: &str, secure: bool) -> anyhow::Result<Response> {
    struct Net(*mut core::ffi::c_void);
    impl Drop for Net {
        fn drop(&mut self) {
            if !self.0.is_null() {
                let _ = unsafe { WinHttpCloseHandle(self.0) };
            }
        }
    }
    let check = |h: *mut core::ffi::c_void| {
        if h.is_null() { Err(windows::core::Error::from_thread()) } else { Ok(Net(h)) }
    };
    unsafe {
        let session = check(WinHttpOpen(
            w!("PcIntegrityChecker"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ))?;
        WinHttpSetTimeouts(session.0, 10_000, 10_000, 15_000, 15_000)?;
        let connect = check(WinHttpConnect(session.0, &HSTRING::from(host), if secure { 443 } else { 80 }, 0))?;
        let request = check(WinHttpOpenRequest(
            connect.0,
            w!("GET"),
            &HSTRING::from(path),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            if secure { WINHTTP_FLAG_SECURE } else { WINHTTP_OPEN_REQUEST_FLAGS(0) },
        ))?;
        WinHttpSendRequest(request.0, None, None, 0, 0, 0)?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut())?;
        let header = |what: u32| {
            let mut buf = [0u16; 128];
            let mut len = size_of_val(&buf) as u32;
            WinHttpQueryHeaders(request.0, what, PCWSTR::null(), Some(buf.as_mut_ptr() as *mut _), &mut len, std::ptr::null_mut())
                .map(|_| String::from_utf16_lossy(&buf[..len as usize / 2]))
        };
        let status = header(WINHTTP_QUERY_STATUS_CODE)?;
        anyhow::ensure!(status == "200", "{host} answered with status {status}");
        let date = header(WINHTTP_QUERY_DATE).unwrap_or_default();
        let mut body = vec![];
        let mut buf = vec![0u8; 1 << 16];
        while body.len() < 4 << 20 {
            let mut got = 0;
            WinHttpReadData(request.0, buf.as_mut_ptr() as *mut _, buf.len() as u32, &mut got)?;
            if got == 0 {
                break;
            }
            body.extend_from_slice(&buf[..got as usize]);
        }
        Ok(Response { date, body })
    }
}
