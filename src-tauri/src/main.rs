#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod backend;
mod model;
mod rpc;
mod security;
mod transaction;
mod wallet;

fn main() {
    tauri::Builder::default()
        .manage(backend::DesktopState::default())
        .plugin(tauri_plugin_clipboard_manager::init())
        .invoke_handler(tauri::generate_handler![
            backend::rpc,
            backend::wallet_name_for_account,
            backend::normalize_account_key,
            backend::load_connection_settings,
            backend::connect_rpc,
            backend::set_auto_connect,
            backend::derive_receive,
            backend::prepare_payment,
            backend::verify_payment,
            backend::cancel_payment,
            backend::broadcast_payment,
            backend::open_external,
        ])
        .run(tauri::generate_context!())
        .expect("failed to run Friotaíoch AirGap Wallet");
}
