# qarax UI

A desktop app for qarax, built on [GPUI](https://www.gpui.rs): the fleet as a
rack, VMs with their actions and live I/O, and the sandboxes agents use, with
their template pools and idle timeouts.

It is its own Cargo workspace, built for the host rather than the musl
target of the rest of the repository, so build it from this directory:

    cargo run

It connects as the CLI does: `QARAX_SERVER` and `QARAX_TOKEN`, or else
`~/.config/qarax/config.toml`, or else `http://localhost:8000`.

To see every page, in light and dark, without a server:

    cargo run --example snapshot -- <directory>

It renders them offscreen to PNGs from a fixture home lab, through the
app's own store and API client.
