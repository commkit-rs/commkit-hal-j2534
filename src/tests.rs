use super::*;
use commkit::{ConfigurableLink, DataLink};
use commkit_link_can::{
    CanBusConfig, CanBusState, CanDataLink, CanError, CanFilter, CanFilterBackend, CanFrame, CanId,
    TrackedCan,
};
use std::process::Command;

const CONFIG: CanBusConfig = CanBusConfig {
    baud_rate: 500000,
    fd_enabled: false,
    fd_baud_rate: None,
    listen_only: false,
};

fn fixture(version: Version) -> Driver {
    let arch = std::env::consts::ARCH;
    let abi = if cfg!(target_env = "msvc") {
        "msvc"
    } else {
        "gnu"
    };
    let arch = if arch == "x86" { "i686" } else { arch };
    let dir = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .join(format!("mock-{version}"));
    std::fs::create_dir_all(&dir).unwrap();
    let library = dir.join("provider.dll");
    let mut cmd = Command::new("rustc");
    cmd.args([
        "--edition=2021",
        "--crate-type=cdylib",
        "--target",
        &format!("{arch}-pc-windows-{abi}"),
    ]);
    if version == Version::V0500 {
        cmd.args(["--cfg", "v5"]);
    }
    assert!(
        cmd.arg("tests/fixtures/provider.rs")
            .arg("-o")
            .arg(&library)
            .status()
            .unwrap()
            .success()
    );
    Driver {
        library,
        key: "Test:%".into(),
        name: "Mock".into(),
        vendor: "Test".into(),
        bits: usize::BITS,
        version,
        can_ps: true,
        can_channels: None,
    }
}

fn exercise(version: Version) {
    let driver = fixture(version);
    // Keep the provider loaded across reopens to check resource cleanup.
    let _provider = api::Api::load(&driver).unwrap();
    let devices = driver.devices().unwrap();
    assert_eq!(devices.len(), 1);
    let d = &devices[0];
    if version == Version::V0500 {
        assert_eq!(d.id(), "j2534:05.00:Test%3A%25:Bench:1");
        assert_eq!(d.available, Some(true));
    } else {
        assert_eq!(d.id(), "j2534:04.04:Test%3A%25");
        assert_eq!(d.available, None);
    }
    let saved = d.id();
    let mut incompatible = driver.clone();
    incompatible.bits = 96 - usize::BITS;
    assert!(CanDevice::resolve(&saved, vec![incompatible.clone()]).is_err());
    let restored = CanDevice::resolve(&saved, vec![incompatible, driver.clone()]).unwrap();
    assert_eq!(restored.id(), saved);
    assert!(CanDevice::resolve("j2534:05.00:C:/mock.dll:Test", vec![driver.clone()]).is_err());
    let mut link = CanLink::new(&restored);
    assert_eq!(link.recv(), Err(CanError::NotOpen));
    let bad_rate = CanBusConfig {
        baud_rate: 123,
        ..CONFIG
    };
    assert_eq!(link.open(&bad_rate), Err(CanError::UnsupportedBitTiming));
    assert!(link.load_error().unwrap().contains("PassThruConnect"));
    link.open(&CONFIG).unwrap();
    assert!(link.load_error().is_none());
    assert_eq!(
        link.apply_config(&bad_rate),
        Err(CanError::UnsupportedBitTiming)
    );
    assert_eq!(link.state(), CanBusState::ErrorActive);
    assert_eq!(link.recv(), Ok(None));

    let std = CanId::Standard(0x7e0);
    let frame = |id, data: &[u8]| CanFrame::new(id, false, false, false, data).unwrap();
    let sample = frame(std, &[0x12, 0x34]);
    for f in [
        sample,
        frame(CanId::Extended(0x7e0), &[]),
        frame(CanId::Extended(0x18da10f9), &[0; 8]),
    ] {
        link.send_tracked(&f).unwrap();
        assert_eq!(link.send(&f), Err(CanError::TxBusy));
        assert_eq!(link.poll_tx(), Ok(false));
        assert_eq!(link.recv(), Ok(Some(f)));
        assert_eq!(link.poll_tx(), Ok(true));
        assert_eq!(link.recv(), Ok(None));
    }
    link.send_tracked(&sample).unwrap();
    link.abort_tracked();
    link.begin();
    link.add(CanFilter::all_extended()).unwrap();
    link.commit().unwrap();
    link.begin();
    link.add(CanFilter::all_standard()).unwrap();
    link.abort();
    link.send_tracked(&sample).unwrap();
    assert_eq!(link.recv(), Ok(None));
    assert_eq!(link.poll_tx(), Ok(true));
    assert_eq!(
        link.send(&CanFrame::new(std, true, false, false, &[]).unwrap()),
        Err(CanError::FdNotSupported)
    );
    assert_eq!(
        link.send(&CanFrame::new(std, false, false, true, &[]).unwrap()),
        Err(CanError::Unsupported)
    );
    if version == Version::V0500 {
        for (byte, err) in [(0xfe, CanError::TransmitFailed), (0xff, CanError::BusOff)] {
            link.send_tracked(&frame(std, &[byte])).unwrap();
            assert_eq!(link.poll_tx(), Ok(false));
            assert_eq!(link.poll_tx(), Err(err));
        }
        assert_eq!(link.state(), CanBusState::BusOff);
    }
    link.close().unwrap();
    link.open(&CONFIG).unwrap();
    drop(link);
    CanLink::new(d).open(&CONFIG).unwrap();

    let device = Device::new(d, true);
    let mut primary = device.can_link(CanChannel::Standard);
    let mut secondary = device.can_link(CanChannel::Pins3And11);
    primary.open(&CONFIG).unwrap();
    assert_eq!(
        secondary.open(&bad_rate),
        Err(CanError::UnsupportedBitTiming)
    );
    secondary.open(&CONFIG).unwrap();
    primary.send_tracked(&sample).unwrap();
    let other = frame(std, &[0x56]);
    secondary.send_tracked(&other).unwrap();
    assert_eq!(primary.recv(), Ok(Some(sample)));
    assert_eq!(secondary.recv(), Ok(Some(other)));
    primary.close().unwrap();
    assert_eq!(secondary.poll_tx(), Ok(false));
    assert_eq!(secondary.poll_tx(), Ok(true));
    primary.open(&CONFIG).unwrap();
    // A lost physical handle invalidates both channels, unlike a bus error.
    assert_eq!(primary.send(&frame(std, &[0xfd])), Err(CanError::NotOpen));
    assert_eq!(secondary.recv(), Err(CanError::NotOpen));
    primary.open(&CONFIG).unwrap();
    secondary.open(&CONFIG).unwrap();
    drop(secondary);
    assert_eq!(primary.recv(), Ok(None));
    drop(primary);
    CanLink::new(d).open(&CONFIG).unwrap();
}
#[test]
fn dll_0404() {
    exercise(Version::V0404)
}
#[test]
fn dll_0500() {
    exercise(Version::V0500)
}

#[test]
fn reject_unsupported_config_before_loading_driver() {
    let mut driver = Driver {
        library: PathBuf::from("untrusted.dll"),
        key: "Mock".into(),
        name: "Mock".into(),
        vendor: "".into(),
        bits: usize::BITS,
        version: Version::V0404,
        can_ps: true,
        can_channels: Some(1),
    };
    let d = driver.devices().unwrap().remove(0);
    let mut link = CanLink::new(&d);
    assert_eq!(
        link.open(&CanBusConfig {
            listen_only: true,
            ..CONFIG
        }),
        Err(CanError::Unsupported)
    );
    assert_eq!(
        link.open(&CanBusConfig {
            fd_enabled: true,
            ..CONFIG
        }),
        Err(CanError::FdNotSupported)
    );
    assert_eq!(link.open(&CONFIG), Err(CanError::NotOpen));
    assert!(link.load_error().is_some());
    driver.bits = 96 - usize::BITS;
    assert!(driver.devices().is_err());
}
