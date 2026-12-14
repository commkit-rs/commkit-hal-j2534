#[cfg(windows)]
fn main() -> std::io::Result<()> {
    let scan = commkit_hal_j2534::discover()?;
    for e in scan.errors {
        eprintln!("{e}");
    }
    for d in scan.devices {
        println!("{}  {d}", d.id());
    }
    Ok(())
}
#[cfg(not(windows))]
fn main() {
    eprintln!("J2534 requires Windows.")
}
