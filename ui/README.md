# qarax UI

qarax's UI, on the desktop and in the browser, built on
[GPUI](https://www.gpui.rs): the fleet as a rack, VMs with their actions and
live I/O, and the sandboxes agents use, with their template pools and idle
timeouts. Ctrl-K (⌘K on macOS) finds any VM, host or template pool by name,
and Tab there shows what can be done with a VM.

It is its own Cargo workspace, built for the host rather than the musl
target of the rest of the repository, so build it from this directory:

    cargo run

On Linux it needs the development files of fontconfig and xkbcommon, with its
X11 part (Debian and Ubuntu: `libfontconfig-dev libxkbcommon-dev
libxkbcommon-x11-dev`), and a Vulkan driver.

It connects as the CLI does: `QARAX_SERVER` and `QARAX_TOKEN`, or else
`~/.config/qarax/config.toml`, or else `http://localhost:8000`.

## In the browser

`make ui-web`, from the repository's root, builds the same app to WebAssembly
in `target/ui`, which qarax-server serves at `/ui` (`UI_DIR=target/ui`). There
it talks to the server the page came from, and asks for an API token, which
the browser keeps (in local storage, as `qarax.token`). [web/](web/) holds the
page and what builds it.

## Checking a change

To see every page, in light and dark, without a server:

    cargo run --example snapshot -- <directory>

It renders them offscreen to PNGs from a fixture home lab, through the
app's own store and API client. CI does too, on Mesa's software Vulkan
(`mesa-vulkan-drivers`), and keeps them as the `ui-snapshots` artifact of
its UI job.

`cargo xtask verify --tier ui` runs what CI does: formatting, clippy, the
tests and the snapshots.
