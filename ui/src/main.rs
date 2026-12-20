#![cfg_attr(target_family = "wasm", no_main)]

#[cfg(not(target_family = "wasm"))]
fn main() -> anyhow::Result<()> {
    env_logger::init();
    let connection = qarax_ui::Connection::from_cli_config()?;
    qarax_ui::run(gpui_platform::application(), connection);
    Ok(())
}

#[cfg(target_family = "wasm")]
#[wasm_bindgen::prelude::wasm_bindgen(start)]
pub fn start() {
    gpui_platform::web_init();
    qarax_ui::run(
        gpui_platform::single_threaded_web(),
        qarax_ui::Connection::from_page(),
    );
}
