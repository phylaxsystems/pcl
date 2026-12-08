# Temporary ZIP compatibility patches

These sources carry forward the dependency fix from [PCL #133](https://github.com/phylaxsystems/pcl/pull/133). They keep parent-required crate versions while moving every ZIP dependency to a patched release. `Cargo.lock` resolves ZIP 9.8.2. `make zip-policy` rejects resolved versions and manifest requirements below 9.7.1, including `[patch]` entries and path replacements.

| Crate | Published source | Runtime changes |
| --- | --- | --- |
| soldeer-core 0.12.1 | [4717a196](https://github.com/mario-eth/soldeer/tree/4717a1961e277805055fc470eb873a99bca4ab66/crates/core) | Preserve single-entry and top-level metadata layouts when extracting URL dependencies. |
| candle-core 0.10.2 | [7c7a8c57](https://github.com/huggingface/candle/tree/7c7a8c570e6a16ea24cc30a7501c8ffbbdb51680/candle-core) | Adapt fallible archive-name APIs and ZIP writer options. |
| tch 0.22.0 | [90bcf3e9](https://github.com/LaurentMazare/tch-rs/tree/90bcf3e9aaab98db7b698fa949e8b4d271b40608) | Adapt archive-name APIs and writer options; propagate invalid-entry errors instead of panicking. |
| torch-sys 0.22.0 | [90bcf3e9](https://github.com/LaurentMazare/tch-rs/tree/90bcf3e9aaab98db7b698fa949e8b4d271b40608/torch-sys) | Adapt fallible archive-name APIs in libtorch extraction. |

Files are from the matching crates.io packages, with trailing whitespace normalized. Upstream example, benchmark and integration-test targets, Soldeer's extraction test module and development dependencies are omitted. Source and bundled license files are retained. Soldeer's repository-root MIT license and torch-sys's repository-root MIT/Apache licenses are included explicitly. Most of the large diff is unchanged upstream source and generated bindings.

`tch` and `torch-sys` preserve ZIP 0.6's default AES, bzip2, deflate, time and zstd features explicitly. Soldeer retains deflate support, and Candle retains its no-default-features setting. ZIP's additional legacy compression feature is not enabled.

Remove the Soldeer patch when Phoundry's pin preserves the extraction layouts covered here and requires a patched ZIP. Remove the Candle and Tch patches when Burn permits upstream releases on patched ZIP. Regenerate the lockfile with access to the real private dependency graph, verify `cargo metadata --locked`, and run `make ci`.

Extraction regression tests live in `crates/pcl/phoundry/tests/zip_security.rs` and exercise the patched Soldeer API through the workspace test suite.
