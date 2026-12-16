# Vox-d

Vox-d is a local-first voice processing project written in Rust, with Fedora Linux as its initial target.

## Prerequisites

Install Rust and Cargo with support for Rust edition 2024 (Rust 1.85 or newer). On Fedora, run `sudo dnf install rust cargo`.

## Build, run, and test

```sh
cargo build
cargo run
cargo test
```

`voxd` and `voxd --help` print the same short usage line. `voxd --version` prints the package name and version. Unexpected arguments produce an error on stderr and a nonzero exit status. This stage provides CLI setup only.
