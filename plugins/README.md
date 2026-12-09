# Source plugins

WebAssembly components that add identifier prefixes to RezaletLink (for example
`radiosearch:jazz`). The guide is at https://rezaletlink.com/docs/plugins/; the interface is
`crates/rl-plugins/wit/plugin.wit` (`rezaletlink:plugin@1.1.0`). Since 1.1 a plugin may also
export `resolver` (its url tracks get their audio when they start playing, and again when it
expires) and `lyrics` (lyrics for any track, before LRCLIB); build against the world `plugin`,
`plugin-resolver`, `plugin-lyrics` or `plugin-full`. Plugins built for 1.0 load unchanged.

Only the build with plugin support loads them (the `rezaletlink-plugins-*` release files, or):

```bash
cargo build --profile dist -p rezaletlink --features plugins
```

Build a plugin (Rust, target `wasm32-wasip2`) and put the `.wasm` in `plugins_dir`:

```bash
rustup target add wasm32-wasip2
cd plugins/radiosearch
cargo build --release --target wasm32-wasip2
```

```toml
# rezaletlink.toml
http = true                       # plugin tracks with an audio url are played by the HTTP source
plugins_dir = "plugins"
plugin.radiosearch.limit = "10"   # settings for one plugin: plugin.<name>.<key>
```

Plugins run sandboxed: no files, sockets or environment; HTTP only through RezaletLink (public
addresses, 20 requests per call, 4 MB per answer); 64 MB of memory and 10 s per call, everything
included. Tracks of a plugin that resolves at play time report the plugin's name as `sourceName`
and still need `http = true` for audio urls.

- `radiosearch`: internet radio stations from radio-browser.info (interface 1.0).
- `iarchive`: audio from the Internet Archive, `iasearch:<text>` and `ia:<item>` (interface 1.1,
  world `plugin-resolver`): tracks carry the item's page and `resolve` finds the file when one
  starts, so a search costs one request instead of one per result. Setting
  `plugin.iarchive.limit` (items per search, 1-25, default 10). Network test:
  `RL_IARCHIVE=…/iarchive.wasm cargo test -p rl-plugins --test example_plugins -- --ignored`.
- `testplugin`: the plugin host's test plugin (`crates/rl-plugins/tests`, world `plugin-full`);
  every answer kind, `resolve` and `find` cases, and loops, sleeps, memory, sockets, private
  addresses and panics. After changing it, rebuild it and copy the `.wasm` to
  `crates/rl-plugins/tests/testplugin.wasm` (CI tests a fresh build). `interface-1.0.wasm` next
  to it is a frozen 1.0 build, kept to test that 1.0 plugins still load.
