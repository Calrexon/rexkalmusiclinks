# Release archives without GitHub Actions

While the GitHub repository is offline, the archives are built on C-Server (Ubuntu x64) and served
from rezaletlink.com (`/download/`, files in `httpdocs/downloads/v<version>/`).

On C-Server (Rust, `cargo-zigbuild`, `cargo-about` and zig in `~/zig`), in the unpacked source
(`git archive --prefix=rl-src/ HEAD`):

```sh
export PATH=$HOME/zig:$HOME/.cargo/bin:$PATH
for t in x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu; do
  cargo zigbuild --profile dist -p rezaletlink --features packet-gain --target $t.2.35        # glibc 2.35, as the CI's Ubuntu 22.04
  CARGO_TARGET_DIR=target-plugins cargo zigbuild --profile dist -p rezaletlink --features plugins,packet-gain --target $t.2.35
done
(cd plugins/radiosearch && cargo build --release --locked --target wasm32-wasip2)
(cd plugins/iarchive && cargo build --release --locked --target wasm32-wasip2)
cargo about generate -c about.toml -m crates/rezaletlink/Cargo.toml --features packet-gain about.hbs -o THIRD_PARTY_LICENSES
cargo about generate -c about.toml -m crates/rezaletlink/Cargo.toml --features plugins,packet-gain about.hbs -o THIRD_PARTY_LICENSES.plugins
```

Every build has `packet-gain` (packet volume, off unless `RL_PACKET_VOLUME=1`); it was checked
on both Linux targets, aarch64 under qemu (08.12.2026).

The two Windows builds (`cargo build --profile dist -p rezaletlink --features packet-gain[,plugins]`) are
copied next to them as `win-rezaletlink.exe` and `win-plugins-rezaletlink.exe`, then
`python3 tools/release/package.py v<version>` writes `pkg/` (six archives and `SHA256SUMS.txt`).
Add the source archive (`git archive --prefix=rezaletlink-v<version>-source/`) and its checksum,
copy `pkg/` to `httpdocs/downloads/v<version>/`, and update `website/src/lib/release.ts`
(version, sizes, SHA-256).
