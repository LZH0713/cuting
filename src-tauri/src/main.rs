// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    if std::env::args_os().nth(1).is_some_and(|a| a == "--ocr-helper") {
        std::process::exit(cuting_lib::run_ocr_helper_main());
    }
    cuting_lib::run()
}
