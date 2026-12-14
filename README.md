# commkit-hal-j2534

This crate connects Windows J2534 04.04 and 05.00 adapters to [commkit](https://github.com/commkit-rs/commkit). `CanLink` sends and receives Classic CAN frames with software filters and transmit confirmation for ISO-TP. Run `cargo run --example enumerate` to list devices. Use a Rust target that matches the vendor DLL’s bitness.
