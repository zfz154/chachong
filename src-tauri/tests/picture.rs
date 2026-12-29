//! 图片预览：HEIC 能读、颜色和方向对、不碰文件。HEIC 用 Windows 自带的编码器现造。
mod common;

use chachong_lib::picture;
use common::*;
use windows::Win32::Graphics::Imaging::{GUID_ContainerFormatGif, GUID_ContainerFormatHeif, GUID_ContainerFormatJpeg, GUID_ContainerFormatPng};

/// 640×320：左半边红，右半边上绿下蓝
fn encode(container: &windows::core::GUID) -> windows::core::Result<Vec<u8>> {
    let (w, h) = (640u32, 320u32);
    let mut pixels = Vec::new();
    for y in 0..h {
        for x in 0..w {
            pixels.extend(if x < w / 2 { [20u8, 20, 230] } else if y < h / 2 { [20, 200, 20] } else { [230, 20, 20] });
        }
    }
    encode_picture(container, w, h, &pixels)
}

#[test]
fn jpeg_density_and_extra_view_are_not_disposable_pixel_copies() {
    for multi in [true, false] {
        let lab = Lab::new("photo-details");
        let mut bytes = jpg(4, 480, 360);
        assert_eq!(&bytes[6..11], b"JFIF\0");
        for n in [0, 1] {
            if multi {
                // 模拟 JPEG APP2 的 MPF 头。解码器能显示主图，没核对的视图仍需提示。
                let mut data = vec![0xff, 0xd8, 0xff, 0xe2, 0, 7, b'M', b'P', b'F', 0, n];
                data.extend_from_slice(&bytes[2..]);
                lab.write(&format!("view{n}.jpg"), &data);
            } else {
                let dpi = if n == 0 { 96u16 } else { 300 };
                bytes[13] = 1;
                bytes[14..16].copy_from_slice(&dpi.to_be_bytes());
                bytes[16..18].copy_from_slice(&dpi.to_be_bytes());
                lab.write(&format!("print{n}.jpg"), &bytes);
            }
        }
        let v = view(&lab.scan(&["."]));
        assert_eq!(v.images.len(), 1);
        let items = &v.images[0].items;
        assert!(items.iter().all(|i| !i.tick));
        assert!(items[1].media_warning.as_deref().unwrap().contains(if multi { "多视图" } else { "DPI" }));
    }
}

#[test]
fn png_exif_orientation_applies_to_the_preview_and_the_scan() {
    use image::{codecs::png::PngEncoder, ExtendedColorType, ImageEncoder};
    let lab = Lab::new("png-direction");
    let img = image::RgbImage::from_raw(480, 360, scene(15, 480, 360, 0.0)).unwrap();
    img.save(lab.path("a.png")).unwrap();
    let mut bytes = Vec::new();
    let mut enc = PngEncoder::new(&mut bytes);
    // 小端 TIFF，方向标签 274，值 3。
    enc.set_exif_metadata(b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x03\0\0\0\0\0\0\0".to_vec()).unwrap();
    enc.write_image(&image::imageops::rotate180(&img), 480, 360, ExtendedColorType::Rgb8).unwrap();
    lab.write("b.png", &bytes);
    let show = |file| picture::load(&lab.path(file), 480).unwrap().pixels;
    assert_eq!(show("a.png"), show("b.png"));
    let v = view(&lab.scan(&["."]));
    assert_eq!(v.images.len(), 1);
    assert!(v.images[0].items.iter().all(|i| !i.tick));
}

#[test]
fn png_animation_uses_later_frames_too() {
    use std::process::Command;
    let lab = Lab::new("apng");
    for (color, ext) in [("red", "png"), ("blue", "apng")] {
        let target = lab.path(&format!("{color}.{ext}"));
        assert!(Command::new(chachong_lib::video::tool().unwrap())
            .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i", "testsrc=size=128x128:rate=2:duration=1",
                "-vf", &format!("drawbox=color={color}:t=fill:enable='gte(n,1)'"), "-f", "apng", &target])
            .status().unwrap().success());
    }
    let page = |file: &str, index| picture::load_frame(&lab.path(file), 128, index).unwrap().pixels;
    assert_eq!(page("blue.apng", 0), page("red.png", 0));
    assert_ne!(page("blue.apng", 1), page("red.png", 1));
    assert!(picture::load_frame(&lab.path("red.png"), 128, 2).is_err());
    let s = lab.scan(&["."]);
    assert_eq!(s.stats.images, Some(2));
    assert!(s.skips.is_empty() && view(&s).images.is_empty());
}

#[test]
fn single_apng_keeps_the_unscaled_alpha_channel() {
    let lab = Lab::new("one-frame");
    let base = image::RgbImage::from_raw(128, 128, scene(7, 128, 128, 0.0)).unwrap();
    for alpha in [0, 128, 255] {
        let mut data = image::DynamicImage::ImageRgb8(base.clone()).into_rgba8();
        data.put_pixel(3, 5, image::Rgba([255, 255, 255, alpha]));
        let mut bytes = Vec::new();
        image::ImageEncoder::write_image(image::codecs::png::PngEncoder::new(&mut bytes),
            &data, 128, 128, image::ExtendedColorType::Rgba8).unwrap();
        // IHDR 后加入一帧 128×128、停留 1 秒的动画控制块，含各自的 CRC。
        let actl = b"\0\0\0\x08acTL\0\0\0\x01\0\0\0\0\xb4\x2d\xe9\xa0";
        let fctl = b"\0\0\0\x1afcTL\0\0\0\0\0\0\0\x80\0\0\0\x80\0\0\0\0\0\0\0\0\0\x01\0\x01\0\0\xec\xa5\xac\x6a";
        bytes.splice(33..33, actl.iter().chain(fctl).copied());
        lab.write(&format!("{alpha}.apng"), &bytes);
    }
    let snap = lab.scan(&["."]);
    assert!(snap.skips.is_empty());
    let v = view(&snap);
    assert_eq!(v.images.len(), 1, "{:?}", snap.pairs);
    let items = &v.images[0].items;
    assert_eq!(items.len(), 3);
    assert!(items.iter().all(|i| !i.tick && (i.keep || i.media_warning.as_deref().unwrap().contains("透明度"))));
}

#[test]
fn gif_notes_after_the_picture_are_not_ignored() {
    let lab = Lab::new("gif-notes");
    let gif = encode(&GUID_ContainerFormatGif).unwrap();
    assert_eq!(gif.last(), Some(&0x3b));
    for n in [0, 1] {
        let mut data = gif.clone();
        data.splice(data.len()-1..data.len()-1, [0x21, 0xfe, 1, b'A' + n, 0]);
        lab.write(&format!("{n}.gif"), &data);
    }
    let v = view(&lab.scan(&["."]));
    let item = &v.images[0].items[1];
    assert!(!item.tick && item.media_warning.as_deref().unwrap().contains("元数据"));
}

#[test]
fn transparent_foreground_is_not_a_disposable_white_copy() {
    let lab = Lab::new("transparency");
    let mut data = image::RgbaImage::from_fn(128, 128, |x, y| if x >= 64 {
        image::Rgba([255, 255, 255, 0])
    } else {
        let color = ((x * 29 + y * 71) % 256) as u8;
        image::Rgba([color, 60, color, 255])
    });
    data.save(lab.path("透明.png")).unwrap();
    for p in data.pixels_mut() {
        p[3] = 255;
    }
    data.save(lab.path("不透明.png")).unwrap();
    let s = lab.scan(&["."]);
    let v = view(&s);
    assert!(s.pixel_groups.is_empty() && s.skips.is_empty());
    assert_eq!(v.images.len(), 1);
    assert!(v.images[0].items.iter().all(|i| !i.tick));
    assert!(v.images[0].items[1].media_warning.as_deref().unwrap().contains("透明度"));
}

#[test]
fn heic_and_common_formats_show_the_right_colors() {
    let lab = Lab::new("picture");
    for (name, container) in
        [("a.heic", GUID_ContainerFormatHeif), ("a.jpg", GUID_ContainerFormatJpeg), ("a.png", GUID_ContainerFormatPng), ("a.gif", GUID_ContainerFormatGif)]
    {
        let data = match encode(&container) {
            Ok(data) => data,
            Err(e) => {
                println!("跳过 {name}：这台电脑造不出来（{e}）");
                assert_eq!(name, "a.heic");
                continue;
            }
        };
        println!("{name}：{} 字节", data.len());
        let long = vec!["很长的文件夹名字".repeat(6); 6].join("/");
        let path = lab.write(&format!("{long}/{name}"), &data);
        let p = picture::load(&path, 160).unwrap();
        assert_eq!((p.width, p.height, p.full), (160, 80, (640, 320)), "{name}");
        let at = |x: usize, y: usize| &p.pixels[(y * 160 + x) * 4..][..4];
        for (x, y, channel) in [(30, 40, 0), (120, 20, 1), (120, 60, 2)] {
            let c = at(x, y);
            assert!(c[channel] > 150 && (0..3).filter(|&i| i != channel).all(|i| c[i] < 90) && c[3] == 255, "{name} {x},{y} {c:?}");
        }
        // 看完就松手，不影响之后删除
        std::fs::remove_file(chachong_lib::winfs::verbatim(&path)).unwrap();
    }
}

#[test]
fn unreadable_pictures_explain_why() {
    let lab = Lab::new("badpicture");
    let fake = lab.write("假的.jpg", &bytes(1, 5000));
    assert!(picture::load(&fake, 160).is_err());
    assert_eq!(picture::load(&lab.path("没有.jpg"), 160).err().unwrap(), "文件已经不在了");
    let empty = lab.write("空.png", b"");
    assert!(picture::load(&empty, 160).is_err());
}

/// 第一帧相同，第二帧用纯色区分。GIF、TIFF 都通过系统编码器生成。
fn two_pages(container: &windows::core::GUID, color: [u8; 3]) -> Vec<u8> {
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER, STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET};
    let _com = chachong_lib::winfs::ComThread::enter();
    unsafe {
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).unwrap();
        let stream = CreateStreamOnHGlobal(Default::default(), true).unwrap();
        let encoder = factory.CreateEncoder(container, std::ptr::null()).unwrap();
        encoder.Initialize(&stream, WICBitmapEncoderNoCache).unwrap();
        for pixels in [scene(82, 128, 128, 0.0), color.repeat(128 * 128)] {
            let mut frame = None;
            encoder.CreateNewFrame(&mut frame, std::ptr::null_mut()).unwrap();
            let frame = frame.unwrap();
            frame.Initialize(None).unwrap();
            frame.SetSize(128, 128).unwrap();
            let bitmap = factory.CreateBitmapFromMemory(128, 128, &GUID_WICPixelFormat24bppBGR, 128 * 3, &pixels).unwrap();
            frame.WriteSource(&bitmap, std::ptr::null()).unwrap();
            frame.Commit().unwrap();
        }
        encoder.Commit().unwrap();
        let mut info = STATSTG::default();
        stream.Stat(&mut info, STATFLAG_NONAME).unwrap();
        stream.Seek(0, STREAM_SEEK_SET, None).unwrap();
        let mut out = vec![0u8; info.cbSize as usize];
        let mut read = 0;
        stream.Read(out.as_mut_ptr().cast(), out.len() as u32, Some(&mut read)).ok().unwrap();
        assert_eq!(read as usize, out.len());
        out
    }
}

#[test]
fn later_gif_frames_and_tiff_pages_are_compared_and_previewed() {
    use windows::Win32::Graphics::Imaging::GUID_ContainerFormatTiff;
    for (ext, container) in [("gif", GUID_ContainerFormatGif), ("tiff", GUID_ContainerFormatTiff)] {
        let lab = Lab::new(ext);
        let mut first = two_pages(&container, [20, 20, 230]);
        let a = lab.write(&format!("a.{ext}"), &first);
        let b = lab.write(&format!("b.{ext}"), &two_pages(&container, [230, 20, 20]));
        let page = |path: &str, i| picture::load_frame(path, 128, i).unwrap().pixels;
        assert_eq!(page(&a, 0), page(&b, 0));
        assert_ne!(page(&a, 1), page(&b, 1));
        assert!(picture::load_frame(&a, 128, 2).is_err());
        first.push(0);
        lab.write(&format!("c.{ext}"), &first);
        let snap = lab.scan(&["."]);
        assert!(snap.skips.is_empty(), "{:?}", snap.skips);
        let images = view(&snap).images;
        assert_eq!(images.len(), 1);
        let items = &images[0].items;
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|i| !i.name.starts_with('b') && !i.tick && i.media.as_ref().unwrap().frames == 2));
        assert!(items[1].media_warning.is_some());
    }
}
