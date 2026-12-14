use crate::{
    CanDevice, CanLink, Version,
    api::{Api, Connection, Session, StartResult},
};
use commkit_hal_desktop::{DeviceDescriptor, InterfaceDescriptor, InterfaceKind};
use commkit_link_can::CanError;
use std::sync::{Arc, Mutex, Weak};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CanChannel {
    Standard,
    Pins3And11,
}
impl CanChannel {
    pub fn key(self) -> &'static str {
        match self {
            Self::Standard => "",
            Self::Pins3And11 => "3/11",
        }
    }
    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "" => Some(Self::Standard),
            "3/11" => Some(Self::Pins3And11),
            _ => None,
        }
    }
}

impl CanDevice {
    pub fn descriptor(&self) -> DeviceDescriptor {
        let mut interfaces = vec![InterfaceDescriptor {
            key: String::new(),
            name: "CAN 6/14".into(),
            kind: InterfaceKind::Can { fd_capable: false },
            listen_only: false,
            optional: false,
        }];
        // The 05.00 scan doesn't describe pin switching. Do not connect the
        // extension unless selected explicitly and supported by the driver.
        if self.driver.version == Version::V0500 || self.driver.can_ps {
            interfaces.push(InterfaceDescriptor {
                key: CanChannel::Pins3And11.key().into(),
                name: "CAN 3/11 · J2534-2".into(),
                kind: InterfaceKind::Can { fd_capable: false },
                listen_only: false,
                optional: true,
            });
        }
        DeviceDescriptor {
            id: self.id(),
            name: self.to_string(),
            interfaces,
        }
    }
}

/// A shared physical device. The first open channel acquires the DLL handle.
/// A cloned Device shares that handle even across channel reconfiguration.
#[derive(Clone)]
pub struct Device {
    pub(crate) info: CanDevice,
    extended: bool,
    connection: Arc<Mutex<Weak<Connection>>>,
}
impl Device {
    /// Select J2534-2 mode before opening any 05.00 channels on an extended device.
    pub fn new(info: &CanDevice, extended: bool) -> Self {
        Self {
            info: info.clone(),
            extended,
            connection: Arc::default(),
        }
    }
    pub fn can_link(&self, channel: CanChannel) -> CanLink {
        CanLink::from_device(self.clone(), channel)
    }
    pub(crate) fn connect(&self, channel: CanChannel, rate: u32) -> StartResult<Session> {
        if channel == CanChannel::Pins3And11 {
            match self.info.driver.version {
                Version::V0404 if !self.info.driver.can_ps => {
                    return Err((
                        CanError::Unsupported,
                        "Provider does not advertise CAN_PS".into(),
                    ));
                }
                Version::V0500 if !self.extended => {
                    return Err((
                        CanError::Unsupported,
                        "Disconnect all interfaces on this device before switching to J2534-2"
                            .into(),
                    ));
                }
                _ => {}
            }
        }
        let mut slot = self.connection.lock().unwrap();
        let connection = if let Some(c) = slot.upgrade() {
            if c.offline() {
                return Err((
                    CanError::NotOpen,
                    "Waiting for disconnected device to be released".into(),
                ));
            }
            c
        } else {
            let api =
                Api::load(&self.info.driver).map_err(|e| (CanError::NotOpen, e.to_string()))?;
            let c = Arc::new(api.open_device(&self.info, self.extended)?);
            *slot = Arc::downgrade(&c);
            c
        };
        connection.connect(channel, rate)
    }
}
