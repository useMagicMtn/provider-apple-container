# Contributing

Use a current stable Rust toolchain. Cargo downloads [magicmtn-sdk](https://crates.io/crates/magicmtn-sdk) and [magicmtn-provider-framework](https://crates.io/crates/magicmtn-provider-framework) from crates.io at the versions in `Cargo.lock`.

Run the checks from the provider checkout.

```sh
cargo fmt --check
cargo test --locked
cargo check --locked --lib --no-default-features
```

To verify a runtime change on an Apple silicon Mac, start Apple Container and run the sandbox lifecycle in the [README](README.md#run-a-sandbox). Check that termination removes the workload.

Build the native provider package with Python 3.11 or later and `./package.sh`. The archive contains the executable, its protocol version and checksum manifest, and the Apache 2.0 license.

Use a MagicMtn SDK host with credential-free protocol v5 support for structured failures, CLI exit status, and recovery guidance. Legacy v1 dispatch retains the original error envelope.
