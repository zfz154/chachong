//! 旁边没有 `ai` 文件夹时：别的照常找，只是说明 AI 用不了。
mod common;

use chachong_lib::control::{Control, Progress};
use chachong_lib::model::Mode;
use chachong_lib::scan::{scan, Request};
use common::*;

#[test]
fn everything_else_still_works_without_the_model() {
    let lab = Lab::new("ai-missing");
    lab.write("大.jpg", &jpg(1, 800, 600));
    lab.write("小.jpg", &jpg(1, 400, 300));
    let request = Request { mode: Mode::Find, roots: vec![lab.root.clone()], exclude: vec![], images: true, videos: true, clips: true, ai: true, docs: true, songs: true, setups: true };
    let snap = scan(&request, &memory(), &Control::default(), &Progress::default()).unwrap();
    assert_eq!((snap.stats.no_ai, snap.stats.ai, view(&snap).images.len()), (true, None, 1));
}
