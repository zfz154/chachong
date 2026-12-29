#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    if !chachong_lib::eye::serve_if_asked() {
        chachong_lib::run()
    }
}
