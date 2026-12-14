//! Standalone pass-thru DLL, compiled twice by src/tests.rs.
//! Keep its wire layout independent of the HAL.
#![allow(non_snake_case)]
use std::{
    ffi::{c_char, CStr},
    ptr,
    sync::Mutex,
};

#[repr(C, packed)]
pub struct Message {
    protocol: u32,
    #[cfg(v5)]
    handle: u32,
    status: u32,
    flags: u32,
    timestamp: u32,
    length: u32,
    extra: u32,
    #[cfg(not(v5))]
    data: [u8; 4128],
    #[cfg(v5)]
    data: *mut u8,
    #[cfg(v5)]
    capacity: u32,
}

impl Message {
    fn buffer(&mut self) -> *mut u8 {
        #[cfg(v5)]
        {
            self.data
        }
        #[cfg(not(v5))]
        {
            self.data.as_mut_ptr()
        }
    }
}

#[repr(C, packed)]
pub struct Resources {
    connector: u32,
    count: u32,
    pins: *const u32,
}
#[repr(C, packed)]
pub struct Config {
    count: u32,
    params: *const u32,
}

#[derive(Default)]
struct State {
    opened: bool,
    connected: bool,
    filters: u32,
    loopback: bool,
    stage: u8,
    #[cfg(v5)]
    handle: u32,
    flags: u32,
    len: u32,
    data: [u8; 12],
}

static STATE: std::sync::LazyLock<Mutex<State>> = std::sync::LazyLock::new(Default::default);

#[cfg(v5)]
#[no_mangle]
pub unsafe extern "system" fn PassThruScanForDevices(count: *mut u32) -> i32 {
    *count = 1;
    0
}
#[cfg(v5)]
#[no_mangle]
pub unsafe extern "system" fn PassThruGetNextDevice(info: *mut u8) -> i32 {
    ptr::copy_nonoverlapping(b"Bench:1\0".as_ptr(), info, 8);
    info.add(80).cast::<u32>().write_unaligned(1);
    0
}

#[no_mangle]
pub unsafe extern "system" fn PassThruOpen(name: *const c_char, id: *mut u32) -> i32 {
    let mut s = STATE.lock().unwrap();
    if s.opened
        || if cfg!(v5) {
            name.is_null() || CStr::from_ptr(name).to_bytes() != b"J2534-1:Bench:1"
        } else {
            !name.is_null()
        }
    {
        return 7;
    }
    *id = 42;
    s.opened = true;
    0
}
#[no_mangle]
pub unsafe extern "system" fn PassThruConnect(
    device: u32,
    protocol: u32,
    flags: u32,
    rate: u32,
    #[cfg(v5)] r: Resources,
    channel: *mut u32,
) -> i32 {
    let mut s = STATE.lock().unwrap();
    if !s.opened || device != 42 || protocol != 5 || flags != 0x800 {
        return 7;
    }
    #[cfg(v5)]
    if r.connector != 1 || r.count != 2 || *r.pins != 6 || *r.pins.add(1) != 14 {
        return 7;
    }
    if rate != 500000 {
        return 0x19;
    }
    s.connected = true;
    *channel = 77;
    0
}

#[no_mangle]
pub unsafe extern "system" fn PassThruIoctl(
    ch: u32,
    op: u32,
    input: *const Config,
    output: *mut u8,
) -> i32 {
    let mut s = STATE.lock().unwrap();
    if ch != 77 || !s.connected || !output.is_null() {
        return 7;
    }
    match op {
        2 if !cfg!(v5)
            && !input.is_null()
            && (*input).count == 1
            && *(*input).params == 3
            && *(*input).params.add(1) == 1 =>
        {
            s.loopback = true
        }
        7 if input.is_null() => s.stage = if cfg!(v5) { 0 } else { 9 },
        8 if !cfg!(v5) && input.is_null() => s.stage = 0,
        _ => return 7,
    }
    0
}
#[no_mangle]
pub unsafe extern "system" fn PassThruStartMsgFilter(
    ch: u32,
    kind: u32,
    mask: *mut Message,
    pattern: *mut Message,
    #[cfg(not(v5))] flow: *mut Message,
    id: *mut u32,
) -> i32 {
    let mut s = STATE.lock().unwrap();
    #[cfg(not(v5))]
    if !flow.is_null() || !s.loopback {
        return 7;
    }
    if ch != 77 || !s.connected || kind != 1 {
        return 7;
    }
    for m in [&mut *mask, &mut *pattern] {
        if m.protocol != 5
            || m.flags != s.filters * 256
            || m.length != 4
            || m.buffer().cast::<u32>().read_unaligned() != 0
        {
            return 7;
        }
    }
    s.filters += 1;
    *id = s.filters;
    0
}

#[cfg_attr(v5, export_name = "PassThruQueueMsgs")]
#[cfg_attr(not(v5), export_name = "PassThruWriteMsgs")]
pub unsafe extern "system" fn submit(
    ch: u32,
    msg: *mut Message,
    count: *mut u32,
    #[cfg(not(v5))] timeout: u32,
) -> i32 {
    let mut s = STATE.lock().unwrap();
    let m = &mut *msg;
    if s.filters != 2
        || ch != 77
        || *count != 1
        || s.stage != 0
        || m.protocol != 5
        || !(4..=12).contains(&{ m.length })
    {
        return 7;
    }
    #[cfg(not(v5))]
    if timeout != 0 {
        return 7;
    }
    #[cfg(v5)]
    {
        if m.handle == 0 || m.capacity < m.length {
            return 7;
        }
        s.handle = m.handle;
    }
    s.len = m.length;
    s.flags = m.flags;
    ptr::copy_nonoverlapping(m.buffer(), s.data.as_mut_ptr(), m.length as usize);
    if s.data[..4] != [0, 0, 7, 0xe0] && s.data[..4] != [0x18, 0xda, 0x10, 0xf9] {
        return 7;
    }
    s.stage = 1;
    0
}

#[no_mangle]
pub unsafe extern "system" fn PassThruReadMsgs(
    ch: u32,
    msg: *mut Message,
    count: *mut u32,
    timeout: u32,
) -> i32 {
    let mut s = STATE.lock().unwrap();
    if ch != 77 || !s.connected || *count != 1 || timeout != 0 {
        return 7;
    }
    let m = &mut *msg;
    #[cfg(v5)]
    if m.capacity < 12 || m.data.is_null() {
        return 7;
    }
    m.protocol = 5;
    m.length = s.len;
    m.status = s.flags;
    let data = m.buffer();
    ptr::copy_nonoverlapping(s.data.as_ptr(), data, s.len as usize);
    match s.stage {
        0 | 3 => {
            *count = 0;
            if s.stage == 3 {
                s.stage = 4;
            }
            return 0x10;
        }
        1 => s.stage = 2, // ordinary RX identical to the request
        2 | 4 => {
            #[cfg(v5)]
            {
                m.length = 0;
                m.handle = if s.stage == 2 { s.handle + 1 } else { s.handle };
                m.status = 8;
                if s.len > 4 {
                    match s.data[4] {
                        0xfe => m.status = 0x200,
                        0xff if s.stage == 4 => {
                            m.status = 0x20;
                            m.length = 4;
                            ptr::copy_nonoverlapping([0, 0, 0, 1].as_ptr(), data, 4);
                        }
                        _ => (),
                    }
                }
            }
            #[cfg(not(v5))]
            {
                m.status |= 1;
                if s.stage == 2 {
                    *data.add(3) ^= 1;
                }
            }
            s.stage = if s.stage == 2 { 3 } else { 0 };
        }
        _ => return 7,
    }
    0
}
#[no_mangle]
pub extern "system" fn PassThruDisconnect(ch: u32) -> i32 {
    let mut s = STATE.lock().unwrap();
    if ch != 77 || !s.connected {
        return 7;
    }
    s.connected = false;
    0
}
#[no_mangle]
pub extern "system" fn PassThruClose(id: u32) -> i32 {
    let mut s = STATE.lock().unwrap();
    if id != 42 || !s.opened || s.connected {
        return 7;
    }
    *s = State::default();
    0
}
