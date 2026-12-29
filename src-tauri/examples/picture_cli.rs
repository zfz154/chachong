//! 把一张图片按界面预览的方式读出来，像素写到标准输出，用来核对方向和颜色：
//! picture_cli 图片 长边 > 输出
use std::io::Write;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match chachong_lib::picture::load(&args[1], args[2].parse().expect("长边")) {
        Ok(picture) => std::io::stdout().write_all(&picture.to_bytes()).unwrap(),
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(1);
        }
    }
}
