use crate::{Driver, Version};
use std::{
    io,
    path::PathBuf,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS},
    System::Registry::*,
};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
struct Key(HKEY);
impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: only owns successful RegOpenKeyExW handles.
        unsafe {
            RegCloseKey(self.0);
        }
    }
}
impl Key {
    fn open(parent: HKEY, path: &str, view: u32) -> io::Result<Option<Self>> {
        let mut key = null_mut();
        // SAFETY: the path is terminated and the output lives through this call.
        match unsafe { RegOpenKeyExW(parent, wide(path).as_ptr(), 0, KEY_READ | view, &mut key) } {
            ERROR_SUCCESS => Ok(Some(Self(key))),
            ERROR_FILE_NOT_FOUND => Ok(None),
            code => Err(io::Error::from_raw_os_error(code as i32)),
        }
    }
    fn subkey(&self, index: u32) -> io::Result<Option<String>> {
        let mut buf = [0u16; 256];
        let mut len = buf.len() as u32;
        // SAFETY: len is the capacity in UTF-16 code units.
        match unsafe {
            RegEnumKeyExW(
                self.0,
                index,
                buf.as_mut_ptr(),
                &mut len,
                null(),
                null_mut(),
                null_mut(),
                null_mut(),
            )
        } {
            ERROR_SUCCESS => Ok(Some(String::from_utf16_lossy(&buf[..len as usize]))),
            ERROR_NO_MORE_ITEMS => Ok(None),
            code => Err(io::Error::from_raw_os_error(code as i32)),
        }
    }
    fn string(&self, name: &str) -> Option<String> {
        let mut buf = vec![0u16; 32768];
        let mut size = (buf.len() * 2) as u32;
        // SAFETY: size is in bytes. RegGetValue expands REG_EXPAND_SZ.
        let code = unsafe {
            RegGetValueW(
                self.0,
                null(),
                wide(name).as_ptr(),
                RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ,
                null_mut(),
                buf.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if code != ERROR_SUCCESS {
            return None;
        }
        let n = buf.iter().position(|&v| v == 0)?;
        String::from_utf16(&buf[..n]).ok().filter(|s| !s.is_empty())
    }
    fn count(&self, protocol: &str) -> Option<u32> {
        let mut count = 0u32;
        let mut size = 4;
        // SAFETY: the output holds one registry DWORD.
        let status = unsafe {
            RegGetValueW(
                self.0,
                null(),
                wide(protocol).as_ptr(),
                RRF_RT_REG_DWORD,
                null_mut(),
                (&raw mut count).cast(),
                &mut size,
            )
        };
        (status == ERROR_SUCCESS).then_some(count)
    }
}
pub fn installed() -> io::Result<Vec<Driver>> {
    let mut drivers = vec![];
    for (view, bits) in [(KEY_WOW64_32KEY, 32), (KEY_WOW64_64KEY, 64)] {
        if bits == 64
            && cfg!(target_pointer_width = "32")
            && std::env::var_os("PROCESSOR_ARCHITEW6432").is_none()
        {
            continue;
        }
        for version in [Version::V0404, Version::V0500] {
            let path = format!(r"SOFTWARE\PassThruSupport.{version}");
            let Some(root) = Key::open(HKEY_LOCAL_MACHINE, &path, view)? else {
                continue;
            };
            let mut index = 0;
            while let Some(key) = root.subkey(index)? {
                index += 1;
                let Some(k) = Key::open(root.0, &key, view)? else {
                    continue;
                };
                let can_channels = k.count("CAN");
                // Only 04.04 defines a per-protocol channel count in the registry.
                if version == Version::V0404 && can_channels.unwrap_or(0) == 0 {
                    continue;
                }
                let Some(path) = k.string("FunctionLibrary") else {
                    continue;
                };
                let library = PathBuf::from(path.trim_matches('"'));
                if !library.is_absolute() {
                    continue;
                }
                drivers.push(Driver {
                    version,
                    bits,
                    library,
                    can_channels,
                    can_ps: k.count("CAN_PS").unwrap_or(0) > 0,
                    name: k.string("Name").unwrap_or_else(|| key.clone()),
                    vendor: k.string("Vendor").unwrap_or_default(),
                    key,
                });
            }
        }
    }
    drivers.sort_by_key(Driver::prefix);
    Ok(drivers)
}
