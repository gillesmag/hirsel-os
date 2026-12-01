// hirsel_shell: Thin Rust Flatland Presenter + Native Chromium 160 Launcher +
// Compositor-Owned Trusted Chrome Painter + Real Tier-2 Linux 6.1.102 MicroVM (`vm-dev`) +
// Pure-Hirsel Figments `js@1` Sandbox (`hirsel-js`) + Real `egress-gw` + Fxfs `/data` Persistence.
//
// Policy & layout geometry live strictly inside the zero-ambient pure-Hirsel
// unified core Places host `/pkg/bin/hirsel-places` (places_client.rs), and
// static assets are served by pure-Hirsel `/pkg/bin/hirsel-assets` (`std.http` + `std.assets`).

mod acp_bridge;
mod activity;
mod apps;
mod assets_client;
mod eval_client;
mod flatland_ui;
mod hw;
mod instances;
mod js_client;
mod painter;
mod places_client;
mod repl;
mod script;
mod session;
mod shell;
mod sshd;
mod ui_fonts;
mod vm_client;
mod vt100;
mod web_content;
mod wm_input;

pub(crate) use session::ShellMsg;

#[fuchsia::main(logging = true)]
async fn main() -> anyhow::Result<()> {
    Box::pin(session::run_main()).await
}
