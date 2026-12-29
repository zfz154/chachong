//! 查重工具的后端。

pub mod ai;
pub mod cache;
pub mod clips;
mod commands;
pub mod control;
pub mod difference;
pub mod export;
pub mod eye;
pub mod fit;
pub mod look;
pub mod model;
pub mod picture;
pub mod places;
pub mod remove;
pub mod scan;
pub mod setups;
pub mod similar;
pub mod songs;
pub mod sound;
pub mod store;
pub mod texts;
pub mod video;
pub mod view;
pub mod winfs;
pub mod words;

use std::io::Write;
use std::path::PathBuf;

use tauri::Manager;

/// 正式版没有控制台，内部错误写进文件，方便以后查
fn log_panics(dir: PathBuf) {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("错误记录.log")) {
            let _ = writeln!(file, "{} {info}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
        }
        default(info);
    }));
}

pub fn run() {
    let built = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _, _| {
            // 已经开着就把它提到前面，不再开第二个
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            let dir = store::data_dir(app.path().app_data_dir()?);
            let store = store::Store::new(dir.clone())?;
            log_panics(dir);
            app.manage(commands::App::new(store)?);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_settings,
            commands::save_settings,
            commands::check_folder,
            commands::check_folders,
            commands::clear_cache,
            commands::start_scan,
            commands::job_status,
            commands::pause_job,
            commands::stop_job,
            commands::dismiss_finished,
            commands::get_result,
            commands::save_ticks,
            commands::export_result,
            commands::load_picture,
            commands::load_frame,
            commands::compare_texts,
            commands::open_item,
            commands::reveal_item,
            commands::plan_remove,
            commands::start_remove,
            commands::open_log,
        ])
        .run(tauri::generate_context!());
    if let Err(e) = built {
        eprintln!("启动失败：{e}");
    }
}
