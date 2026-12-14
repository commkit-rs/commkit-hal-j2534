//! The two DLL revisions share export names but not their ABI. Windows
//! unsigned long is 32 bits, including in 64-bit vendor extensions.
use crate::{CanChannel, CanDevice, Driver, Version};
use commkit_link_can::{CanError, CanFrame, CanId};
use libloading::os::windows::{
    LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, Library,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    collections::HashMap,
    ffi::{CString, c_void},
    io,
    ptr::null_mut,
    sync::{Arc, LazyLock, Mutex, Weak},
};

const CAN: u32 = 5;
const CAN_PS: u32 = 0x8004;
const J1962_PINS: u32 = 0x8001;
const BOTH: u32 = 0x800;
const EXTENDED: u32 = 0x100;
const PASS_FILTER: u32 = 1;
const SET_CONFIG: u32 = 2;
const LOOPBACK: u32 = 3;
const CLEAR_TX: u32 = 7;
const CLEAR_RX: u32 = 8;
const TX_MSG_TYPE: u32 = 1;
const TX_SUCCESS: u32 = 8;
const TX_FAILED: u32 = 0x200;
const ERROR_INDICATION: u32 = 0x20;
const BUFFER_OVERFLOW: u32 = 0x40;
const TIMEOUT: i32 = 9;
const BUFFER_EMPTY: i32 = 0x10;
const BUFFER_FULL: i32 = 0x11;

type Result<T> = std::result::Result<T, CanError>;
type Open = unsafe extern "system" fn(*const u8, *mut u32) -> i32;
type End = unsafe extern "system" fn(u32) -> i32;
type Ioctl = unsafe extern "system" fn(u32, u32, *mut c_void, *mut c_void) -> i32;
type Read<T> = unsafe extern "system" fn(u32, *mut T, *mut u32, u32) -> i32;

#[repr(C, packed)]
struct Msg4 {
    protocol: u32,
    rx: u32,
    tx: u32,
    time: u32,
    len: u32,
    extra: u32,
    data: [u8; 4128],
}
impl Msg4 {
    fn new(protocol: u32, tx: u32, data: &[u8]) -> Self {
        let mut m = Self {
            protocol,
            rx: 0,
            tx,
            time: 0,
            len: data.len() as u32,
            extra: 0,
            data: [0; 4128],
        };
        m.data[..data.len()].copy_from_slice(data);
        m
    }
}

#[repr(C, packed)]
struct ConfigList {
    count: u32,
    entries: *mut [u32; 2],
}

#[repr(C, packed)]
struct Msg5 {
    protocol: u32,
    handle: u32,
    rx: u32,
    tx: u32,
    time: u32,
    len: u32,
    extra: u32,
    buffer: *mut u8,
    capacity: u32,
}
impl Msg5 {
    fn new(tx: u32, handle: u32, buffer: &mut [u8]) -> Self {
        let len = buffer.len() as u32;
        Self {
            protocol: CAN,
            handle,
            rx: 0,
            tx,
            time: 0,
            len,
            extra: 0,
            buffer: buffer.as_mut_ptr(),
            capacity: len,
        }
    }
}
#[repr(C, packed)]
struct Resources {
    connector: u32,
    count: u32,
    pins: *mut u32,
}

#[repr(C, packed)]
struct DeviceInfo {
    name: [u8; 80],
    available: u32,
    firmware: u32,
    media: u32,
    speed: u32,
    quality: u32,
    strength: u32,
}
enum Calls {
    V4 {
        connect: unsafe extern "system" fn(u32, u32, u32, u32, *mut u32) -> i32,
        filter:
            unsafe extern "system" fn(u32, u32, *mut Msg4, *mut Msg4, *mut Msg4, *mut u32) -> i32,
        read: Read<Msg4>,
        write: Read<Msg4>,
    },
    V5 {
        scan: unsafe extern "system" fn(*mut u32) -> i32,
        next: unsafe extern "system" fn(*mut DeviceInfo) -> i32,
        connect: unsafe extern "system" fn(u32, u32, u32, u32, Resources, *mut u32) -> i32,
        filter: unsafe extern "system" fn(u32, u32, *mut Msg5, *mut Msg5, *mut u32) -> i32,
        read: Read<Msg5>,
        queue: unsafe extern "system" fn(u32, *mut Msg5, *mut u32) -> i32,
    },
}

pub(crate) struct Api {
    gate: Arc<Mutex<()>>,
    open: Open,
    close: End,
    disconnect: End,
    ioctl: Ioctl,
    calls: Calls,
    _dll: Library,
}

// J2534 providers need not be thread-safe. Share a lock across all loads
// of a DLL, even if two registry entries point to it under different names.
fn provider_gate(open: Open) -> Arc<Mutex<()>> {
    static GATES: LazyLock<Mutex<HashMap<usize, Weak<Mutex<()>>>>> =
        LazyLock::new(Default::default);
    let mut gates = GATES.lock().unwrap();
    gates.retain(|_, gate| gate.strong_count() != 0);
    let entry = gates.entry(open as usize).or_default();
    let gate = entry.upgrade().unwrap_or_default();
    *entry = Arc::downgrade(&gate);
    gate
}

pub(crate) type StartResult<T> = std::result::Result<T, (CanError, String)>;

fn setup(operation: &str, code: i32) -> StartResult<()> {
    check(code).map_err(|e| (e, format!("PassThru{operation} returned {code:#x} ({e:?})")))
}

fn check(code: i32) -> Result<()> {
    match code {
        0 => Ok(()),
        1 | 3 | 5 | 6 | 0xf | 0x13 | 0x1d | 0x1e => Err(CanError::Unsupported),
        2 | 8 | 0xe | 0x14 | 0x1a | 0x1b | 0x22 => Err(CanError::NotOpen),
        0xa | 0x15 | 0x17 => Err(CanError::InvalidFormat),
        BUFFER_FULL => Err(CanError::TxBusy),
        0x12 => Err(CanError::Overrun),
        0x19 => Err(CanError::UnsupportedBitTiming),
        _ => Err(CanError::TransmitFailed),
    }
}

impl Api {
    pub fn load(d: &Driver) -> io::Result<Self> {
        if d.bits != usize::BITS || !d.library.is_absolute() {
            return Err(io::Error::other(
                "Expected a native, absolute J2534 DLL path",
            ));
        }
        // SAFETY: the provider path and ABI originate from the machine's
        // versioned J2534 registration. Keep the DLL alive with its exports.
        let dll = unsafe {
            Library::load_with_flags(
                &d.library,
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
            )
        }
        .map_err(io::Error::other)?;
        macro_rules! export {
            ($name:literal) => {{
                // SAFETY: the typed destination matches this version's WINAPI prototype.
                *unsafe { dll.get(concat!("PassThru", $name, "\0").as_bytes()) }
                    .map_err(io::Error::other)?
            }};
        }
        let calls = match d.version {
            Version::V0404 => Calls::V4 {
                connect: export!("Connect"),
                filter: export!("StartMsgFilter"),
                read: export!("ReadMsgs"),
                write: export!("WriteMsgs"),
            },
            Version::V0500 => Calls::V5 {
                scan: export!("ScanForDevices"),
                next: export!("GetNextDevice"),
                connect: export!("Connect"),
                filter: export!("StartMsgFilter"),
                read: export!("ReadMsgs"),
                queue: export!("QueueMsgs"),
            },
        };
        let open: Open = export!("Open");
        Ok(Self {
            gate: provider_gate(open),
            open,
            close: export!("Close"),
            disconnect: export!("Disconnect"),
            ioctl: export!("Ioctl"),
            calls,
            _dll: dll,
        })
    }

    pub fn scan(&self, driver: &Driver) -> io::Result<Vec<CanDevice>> {
        let _guard = self.gate.lock().unwrap();
        let Calls::V5 { scan, next, .. } = self.calls else {
            return Err(io::Error::other("Scan requires J2534 05.00"));
        };
        let mut count = 0;
        // SAFETY: scan and next write to caller-owned output buffers.
        let code = unsafe { scan(&mut count) };
        if code != 0 || count > 65535 {
            return Err(io::Error::other(format!(
                "PassThruScanForDevices returned {code:#x}, count {count}"
            )));
        }
        let mut devices = vec![];
        for _ in 0..count {
            // SAFETY: DeviceInfo consists only of integer fields and a byte array.
            let mut info: DeviceInfo = unsafe { std::mem::zeroed() };
            let code = unsafe { next(&mut info) };
            if code != 0 {
                return Err(io::Error::other(format!(
                    "PassThruGetNextDevice returned {code:#x}"
                )));
            }
            let end = info
                .name
                .iter()
                .position(|&v| v == 0)
                .filter(|&n| n != 0)
                .ok_or_else(|| io::Error::other("Invalid J2534 device name"))?;
            let name = std::str::from_utf8(&info.name[..end]).map_err(io::Error::other)?;
            devices.push(CanDevice {
                driver: driver.clone(),
                device_name: Some(name.to_owned()),
                available: match info.available {
                    1 => Some(true),
                    2 => Some(false),
                    _ => None,
                },
            });
        }
        Ok(devices)
    }

    pub fn open_device(self, device: &CanDevice, extended: bool) -> StartResult<Connection> {
        let prefix = if extended { "J2534-2:" } else { "J2534-1:" };
        let name = device
            .device_name
            .as_ref()
            .map(|n| CString::new(format!("{prefix}{n}")))
            .transpose()
            .map_err(|_| (CanError::InvalidFormat, "Invalid device name".to_owned()))?;
        let guard = self.gate.lock().unwrap();
        let mut id = 0;
        // SAFETY: the name stays live through Open. 04.04 uses a null default.
        setup("Open", unsafe {
            (self.open)(
                name.as_ref()
                    .map_or(std::ptr::null(), |n| n.as_ptr().cast()),
                &mut id,
            )
        })?;
        drop(guard);
        Ok(Connection {
            api: self,
            id,
            offline: AtomicBool::new(false),
        })
    }
}

pub(crate) struct Connection {
    api: Api,
    id: u32,
    offline: AtomicBool,
}
impl Drop for Connection {
    fn drop(&mut self) {
        let _guard = self.api.gate.lock().unwrap();
        // SAFETY: the last channel has released this handle.
        unsafe {
            (self.api.close)(self.id);
        }
    }
}
impl Connection {
    pub fn offline(&self) -> bool {
        self.offline.load(Ordering::Acquire)
    }
    fn status(&self, code: i32) -> Result<()> {
        // Disconnected device or invalid device handle affects every sibling.
        if matches!(code, 8 | 0x1a | 0x1b) {
            self.offline.store(true, Ordering::Release);
        }
        check(code)
    }
    pub fn connect(self: &Arc<Self>, port: CanChannel, rate: u32) -> StartResult<Session> {
        let protocol =
            if matches!(self.api.calls, Calls::V4 { .. }) && port == CanChannel::Pins3And11 {
                CAN_PS
            } else {
                CAN
            };
        let mut session = Session {
            connection: self.clone(),
            channel: None,
            protocol,
        };
        let guard = self.api.gate.lock().unwrap();
        let id = self.id;
        let mut channel = 0;
        let mut pins = if port == CanChannel::Standard {
            [6u32, 14]
        } else {
            [3, 11]
        };
        // SAFETY: the selected function pointer fixes the ABI. 05.00 passes
        // RESOURCE_STRUCT by value, with both J1962 pins valid through Connect.
        let code = unsafe {
            match self.api.calls {
                Calls::V4 { connect, .. } => connect(id, protocol, BOTH, rate, &mut channel),
                Calls::V5 { connect, .. } => connect(
                    id,
                    CAN,
                    BOTH,
                    rate,
                    Resources {
                        connector: 1,
                        count: 2,
                        pins: pins.as_mut_ptr(),
                    },
                    &mut channel,
                ),
            }
        };
        setup("Connect", code)?;
        session.channel = Some(channel);
        session.configure(channel)?;
        drop(guard);
        Ok(session)
    }
}

pub(crate) enum Event {
    Frame(CanFrame),
    Echo(CanFrame),
    Done(u32, bool),
    Ignore,
}

pub(crate) struct Session {
    connection: Arc<Connection>,
    protocol: u32,
    channel: Option<u32>,
}

impl Session {
    fn set_config(&self, channel: u32, param: u32, value: u32, operation: &str) -> StartResult<()> {
        let mut item = [param, value];
        let mut list = ConfigList {
            count: 1,
            entries: &mut item,
        };
        // SAFETY: both list and item are live through the DLL call.
        setup(operation, unsafe {
            (self.connection.api.ioctl)(channel, SET_CONFIG, (&raw mut list).cast(), null_mut())
        })
    }
    fn configure(&self, channel: u32) -> StartResult<()> {
        if matches!(self.connection.api.calls, Calls::V4 { .. }) {
            if self.protocol == CAN_PS {
                self.set_config(channel, J1962_PINS, 0x030b, "Ioctl(J1962_PINS)")?;
            }
            self.set_config(channel, LOOPBACK, 1, "Ioctl(LOOPBACK)")?;
        }
        // J2534 starts with all receive traffic blocked. Admit both ID widths
        // and apply commkit's replaceable subscriptions in software.
        for flags in [0, EXTENDED] {
            let mut id = 0;
            let code = match self.connection.api.calls {
                Calls::V4 { filter, .. } => {
                    let mut mask = Msg4::new(self.protocol, flags, &[0; 4]);
                    let mut pattern = Msg4::new(self.protocol, flags, &[0; 4]);
                    // SAFETY: the flow-control argument is null for a PASS_FILTER.
                    unsafe {
                        filter(
                            channel,
                            PASS_FILTER,
                            &mut mask,
                            &mut pattern,
                            null_mut(),
                            &mut id,
                        )
                    }
                }
                Calls::V5 { filter, .. } => {
                    let mut m = [0; 4];
                    let mut p = [0; 4];
                    // SAFETY: both data buffers outlive the call. 05.00 omits flow control.
                    unsafe {
                        filter(
                            channel,
                            PASS_FILTER,
                            &mut Msg5::new(flags, 0, &mut m),
                            &mut Msg5::new(flags, 0, &mut p),
                            &mut id,
                        )
                    }
                }
            };
            setup("StartMsgFilter", code)?;
        }
        Ok(())
    }
    pub fn send(&self, frame: &CanFrame, handle: u32) -> Result<()> {
        let _guard = self.connection.api.gate.lock().unwrap();
        if self.connection.offline() {
            return Err(CanError::NotOpen);
        }
        let channel = self.channel.ok_or(CanError::NotOpen)?;
        let flags = if frame.id.is_extended() { EXTENDED } else { 0 };
        let mut bytes = [0; 12];
        bytes[..4].copy_from_slice(&frame.id.raw().to_be_bytes());
        let bytes = &mut bytes[..4 + frame.data().len()];
        bytes[4..].copy_from_slice(frame.data());
        let mut count = 1;
        // SAFETY: submit one caller-owned message. The DLL copies its data before returning.
        let code = unsafe {
            match self.connection.api.calls {
                Calls::V4 { write, .. } => write(
                    channel,
                    &mut Msg4::new(self.protocol, flags, bytes),
                    &mut count,
                    0,
                ),
                Calls::V5 { queue, .. } => {
                    queue(channel, &mut Msg5::new(flags, handle, bytes), &mut count)
                }
            }
        };
        if code == BUFFER_FULL && count != 0 {
            return Err(CanError::TransmitFailed);
        }
        self.connection.status(code)?;
        if count != 1 {
            return Err(CanError::TransmitFailed);
        }
        Ok(())
    }
    pub fn read(&self) -> Result<Option<Event>> {
        let _guard = self.connection.api.gate.lock().unwrap();
        if self.connection.offline() {
            return Err(CanError::NotOpen);
        }
        let channel = self.channel.ok_or(CanError::NotOpen)?;
        let mut count = 1;
        let mut bytes = [0; 12];
        let (code, protocol, status, handle, len) = match self.connection.api.calls {
            Calls::V4 { read, .. } => {
                let mut m = Msg4::new(self.protocol, 0, &[]);
                // SAFETY: m contains the full inline receive array.
                let code = unsafe { read(channel, &mut m, &mut count, 0) };
                bytes.copy_from_slice(&m.data[..12]);
                (code, m.protocol, m.rx, 0, m.len)
            }
            Calls::V5 { read, .. } => {
                let mut m = Msg5::new(0, 0, &mut bytes);
                m.len = 0;
                // SAFETY: bytes holds a full Classic CAN message including the ID.
                let code = unsafe { read(channel, &mut m, &mut count, 0) };
                (code, m.protocol, m.rx, m.handle, m.len)
            }
        };
        if matches!(code, TIMEOUT | BUFFER_EMPTY) {
            return Ok(None);
        }
        self.connection.status(code)?;
        if count == 0 {
            return Ok(None);
        }
        if count != 1 || protocol != self.protocol {
            return Err(CanError::InvalidFormat);
        }
        if matches!(self.connection.api.calls, Calls::V5 { .. }) {
            if status & BUFFER_OVERFLOW != 0 {
                return Err(CanError::Overrun);
            }
            if status & ERROR_INDICATION != 0 {
                return Err(if len == 4 && bytes[..4] == 1u32.to_be_bytes() {
                    CanError::BusOff
                } else {
                    CanError::TransmitFailed
                });
            }
            if status & (TX_SUCCESS | TX_FAILED) != 0 {
                return Ok(Some(Event::Done(handle, status & TX_FAILED == 0)));
            }
        }
        if status & 0xe != 0 {
            return Ok(Some(Event::Ignore));
        }
        if !(4..=12).contains(&len) {
            return Err(CanError::InvalidFormat);
        }
        let raw = u32::from_be_bytes(bytes[..4].try_into().unwrap());
        let id = if status & EXTENDED != 0 {
            CanId::Extended(raw)
        } else {
            CanId::Standard(raw.try_into().map_err(|_| CanError::InvalidId)?)
        };
        let frame = CanFrame::new(id, false, false, false, &bytes[4..len as usize])?;
        Ok(Some(if status & TX_MSG_TYPE == 0 {
            Event::Frame(frame)
        } else {
            Event::Echo(frame)
        }))
    }
    pub fn cancel(&self) -> Result<()> {
        let _guard = self.connection.api.gate.lock().unwrap();
        if self.connection.offline() {
            return Err(CanError::NotOpen);
        }
        let channel = self.channel.ok_or(CanError::NotOpen)?;
        // SAFETY: queue clearing takes no input or output buffer.
        check(unsafe { (self.connection.api.ioctl)(channel, CLEAR_TX, null_mut(), null_mut()) })?;
        if matches!(self.connection.api.calls, Calls::V4 { .. }) {
            // 04.04 has no message handles. Discard a late loopback before reuse.
            check(unsafe {
                (self.connection.api.ioctl)(channel, CLEAR_RX, null_mut(), null_mut())
            })?;
        }
        Ok(())
    }
    pub fn close(&mut self) -> Result<()> {
        let _guard = self.connection.api.gate.lock().unwrap();
        // SAFETY: disconnect only this channel. Sibling channels keep the device alive.
        if let Some(channel) = self.channel.take() {
            return self
                .connection
                .status(unsafe { (self.connection.api.disconnect)(channel) });
        }
        Ok(())
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.close();
    }
}
