//! 把一个文件夹里的图片两两比较，打印有多像，用来定分数线：look_cli 文件夹
use chachong_lib::{picture, similar};
use rayon::prelude::*;

fn main() {
    let folder = std::env::args().nth(1).expect("文件夹");
    let mut paths: Vec<_> = std::fs::read_dir(folder).unwrap().map(|e| e.unwrap().path()).collect();
    paths.sort();
    let list: Vec<_> = paths
        .par_iter()
        .filter_map(|p| {
            let (pixels, full, frames) = picture::square(&std::fs::read(p).ok()?, similar::SIDE as u32)?;
            let detail = similar::Detail::new(&pixels);
            let subject = similar::Subject { marks: vec![detail.mark()], aspect: full.0 as f32 / full.1 as f32, seconds: 0.0, frames };
            Some((p.file_name()?.to_string_lossy().into_owned(), detail, subject))
        })
        .collect();
    let subjects: Vec<_> = list.iter().map(|l| similar::Subject { marks: l.2.marks.clone(), ..l.2 }).collect();
    let near = similar::candidates(&subjects, &Default::default()).unwrap();
    let lines: Vec<String> = (0..list.len())
        .into_par_iter()
        .flat_map_iter(|i| {
            let (list, near) = (&list, &near);
            (i + 1..list.len()).map(move |j| {
                let picked = near.binary_search(&(i as u32, j as u32)).is_ok();
                format!("{}\t{}\t{}\t{:.1}", list[i].0, list[j].0, picked as u8, similar::compare(&list[i].1, &list[j].1))
            })
        })
        .collect();
    println!("{}", lines.join("\n"));
}
