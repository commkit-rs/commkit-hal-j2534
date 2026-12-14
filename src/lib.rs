//! Windows SAE J2534 pass-thru adapters as raw Classic CAN links.
#![cfg(windows)]

mod api;
mod device;
mod link;
mod registry;
pub use device::{CanChannel, Device};
#[cfg(test)]
mod tests;

pub use link::CanLink;
use std::{
    fmt, io,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Version {
    V0404,
    V0500,
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::V0404 => "04.04",
            Self::V0500 => "05.00",
        })
    }
}

/// An installed provider. Registration does not guarantee an attached adapter.
#[derive(Debug, Clone)]
pub struct Driver {
    key: String,
    library: PathBuf,
    pub name: String,
    pub vendor: String,
    version: Version,
    bits: u32,
    pub can_channels: Option<u32>,
    pub can_ps: bool,
}

impl Driver {
    pub fn library(&self) -> &Path {
        &self.library
    }
    pub fn version(&self) -> Version {
        self.version
    }
    pub fn bits(&self) -> u32 {
        self.bits
    }
    fn prefix(&self) -> String {
        format!(
            "j2534:{}:{}",
            self.version,
            self.key.replace('%', "%25").replace(':', "%3A")
        )
    }
    /// 04.04 selects the vendor's default device. 05.00 enumerates individual devices.
    pub fn devices(&self) -> io::Result<Vec<CanDevice>> {
        if self.bits != usize::BITS {
            return Err(io::Error::other(format!(
                "{} requires a {}-bit process",
                self.name, self.bits
            )));
        }
        match self.version {
            Version::V0404 => Ok(vec![CanDevice {
                driver: self.clone(),
                device_name: None,
                available: None,
            }]),
            Version::V0500 => api::Api::load(self)?.scan(self),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CanDevice {
    driver: Driver,
    device_name: Option<String>,
    /// Snapshot from the 05.00 scan. None when the vendor cannot report availability.
    pub available: Option<bool>,
}

impl CanDevice {
    pub fn driver(&self) -> &Driver {
        &self.driver
    }
    pub fn name(&self) -> &str {
        self.device_name.as_deref().unwrap_or(&self.driver.name)
    }
    pub fn id(&self) -> String {
        let prefix = self.driver.prefix();
        match &self.device_name {
            Some(name) => format!("{prefix}:{name}"),
            None => prefix,
        }
    }
    /// Resolve a saved ID using registered providers only. A 05.00 device name
    /// is already known, so reconnecting doesn't scan unrelated devices.
    pub fn from_id(id: &str) -> io::Result<Self> {
        Self::resolve(id, installed()?)
    }

    fn resolve(id: &str, drivers: Vec<Driver>) -> io::Result<Self> {
        let mut incompatible = None;
        for driver in drivers {
            let prefix = driver.prefix();
            let device_name = match driver.version {
                Version::V0404 if prefix == id => None,
                Version::V0500 => {
                    let Some(name) = id.strip_prefix(&prefix).and_then(|v| v.strip_prefix(':'))
                    else {
                        continue;
                    };
                    if name.is_empty() || name.len() >= 80 || name.contains('\0') {
                        continue;
                    }
                    Some(name.to_owned())
                }
                _ => continue,
            };
            if driver.bits != usize::BITS {
                incompatible = Some(driver.bits);
                continue;
            }
            return Ok(Self {
                driver,
                device_name,
                available: None,
            });
        }
        if let Some(bits) = incompatible {
            return Err(io::Error::other(format!(
                "{id} requires a {bits}-bit application"
            )));
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("No matching {}-bit J2534 provider for {id}", usize::BITS),
        ))
    }
}
impl fmt::Display for CanDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "CAN   J2534 {}  {}  {}",
            self.driver.version,
            self.driver.vendor,
            self.name()
        )?;
        if self.available == Some(false) {
            f.write_str(" (in use)")?;
        }
        Ok(())
    }
}

/// Registry only. Both Windows registry views are included on 64-bit Windows.
pub fn installed() -> io::Result<Vec<Driver>> {
    registry::installed()
}

#[derive(Debug, Default)]
pub struct Discovery {
    pub devices: Vec<CanDevice>,
    pub errors: Vec<String>,
}
/// Scan registered, architecture-compatible drivers. A broken vendor DLL
/// does not suppress devices from other providers.
pub fn discover() -> io::Result<Discovery> {
    let drivers = installed()?;
    let mut result = Discovery::default();
    for d in &drivers {
        if d.bits != usize::BITS {
            if !drivers
                .iter()
                .any(|x| x.bits == usize::BITS && x.key == d.key && x.version == d.version)
            {
                result.errors.push(format!(
                    "{} {} needs a {}-bit application",
                    d.name, d.version, d.bits
                ));
            }
            continue;
        }
        match d.devices() {
            Ok(list) => result.devices.extend(list),
            Err(e) => result
                .errors
                .push(format!("{} ({}): {e}", d.name, d.version)),
        }
    }
    Ok(result)
}

pub fn enumerate() -> io::Result<Vec<CanDevice>> {
    let result = discover()?;
    if result.devices.is_empty() && !result.errors.is_empty() {
        return Err(io::Error::other(result.errors.join(", ")));
    }
    Ok(result.devices)
}
