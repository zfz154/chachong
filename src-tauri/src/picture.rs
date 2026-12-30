//! 给界面看的图片预览。用 Windows 自带的图片解码，能打开哪些格式取决于电脑上装了什么。
//! 只读文件，不经过资源管理器的缩略图缓存，所以不会在文件夹里留下东西。

use std::io::Read;

use image::{codecs::png::PngDecoder, imageops, AnimationDecoder};
use windows::core::{w, GUID, HSTRING, PCWSTR};
use windows::Win32::Foundation::{E_INVALIDARG, GENERIC_READ};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::System::Variant::VT_UI2;
use windows::Win32::UI::Shell::SHCreateMemStream;

use crate::winfs::{open_for_scan, verbatim, ComThread, Reason};

/// 再大的图片不预览，免得占满内存
pub const LARGEST: u64 = 300 * 1024 * 1024;

pub struct Picture {
    pub width: u32,
    pub height: u32,
    /// 原图的宽和高（已经摆正）
    pub full: (u32, u32),
    /// 每个像素四个字节：红、绿、蓝、不透明度
    pub pixels: Vec<u8>,
}

impl Picture {
    fn oriented(mut self, turn: u16) -> Self {
        if turn >= 5 { std::mem::swap(&mut self.full.0, &mut self.full.1); }
        (self.pixels, self.width, self.height) = upright(self.pixels, self.width, self.height, turn);
        self
    }

    /// 前 16 个字节是四个数：宽、高、原宽、原高，后面是像素
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(16 + self.pixels.len());
        for n in [self.width, self.height, self.full.0, self.full.1] {
            out.extend(n.to_le_bytes());
        }
        out.extend(&self.pixels);
        out
    }
}

/// 读出图片，缩到长边不超过 `edge`，并按拍摄方向摆正
pub fn load(path: &str, edge: u32) -> Result<Picture, String> {
    load_frame(path, edge, 0)
}

pub fn load_frame(path: &str, edge: u32, frame: u32) -> Result<Picture, String> {
    let mut file = open_for_scan(path).map_err(|e| Reason::of(&e).text().to_string())?;
    let size = file.metadata().map_err(|e| Reason::of(&e).text().to_string())?.len();
    if size > LARGEST {
        return Err("图片太大，不预览".into());
    }
    let mut bytes = Vec::with_capacity(size as usize);
    file.read_to_end(&mut bytes).map_err(|e| Reason::of(&e).text().to_string())?;
    drop(file);
    let png = container_info(&bytes);
    if png.frames > 0 && !(png.cover && frame == 0) {
        let at = frame - u32::from(png.cover);
        return animation(std::io::Cursor::new(bytes)).and_then(|mut it| it.nth(at as usize)?.ok())
            .map(|f| animation_picture(f, Size::Edge(edge.clamp(16, 4096))).oriented(png.turn))
            .ok_or_else(|| "无法读取 PNG 动画的这一帧".to_string());
    }
    let _com = ComThread::enter();
    decode(&bytes, Size::Edge(edge.clamp(16, 4096)), frame).map(|(mut picture, _)| {
        if let Some(gamma) = png.gamma {
            let table: [u8; 256] = std::array::from_fn(|i| {
                let v = (i as f64 / 255.0).powf(100_000.0 / gamma as f64);
                let srgb = if v <= 0.0031308 { 12.92 * v } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 };
                (srgb * 255.0).round() as u8
            });
            for p in picture.pixels.chunks_exact_mut(4) {
                for c in &mut p[..3] { *c = table[*c as usize]; }
            }
        }
        picture.oriented(png.turn)
    }).map_err(|e| {
        if cfg!(debug_assertions) {
            eprintln!("{path}：{e}");
        }
        "Windows 打不开这张图片，没法预览".into()
    })
}

#[derive(Default)]
struct ContainerInfo {
    frames: u32,
    frame_ms: Vec<u32>,
    loops: Option<u32>,
    cover: bool,
    profile: Option<crate::model::Hash>,
    gamma: Option<u32>,
    annotation: Option<crate::model::Hash>,
    resolution: Option<crate::model::Hash>,
    unverified_frames: bool,
    floating: bool,
    // 只用于 WIC 不摆正的 PNG 和 WebP。
    turn: u16,
}

fn container_info(bytes: &[u8]) -> ContainerInfo {
    let mut info = ContainerInfo::default();
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        let mut rest = &bytes[12..];
        let mut annotation = blake3::Hasher::new();
        while rest.len() >= 8 {
            let n = u32::from_le_bytes(rest[4..8].try_into().unwrap()) as usize;
            let Some(data) = rest[8..].get(..n) else { break };
            match &rest[..4] {
                b"EXIF" | b"XMP " => {
                    annotation.update(&rest[..8 + n]);
                    if &rest[..4] == b"EXIF" { info.turn = exif_turn(data); }
                }
                b"ICCP" => info.profile = Some(*blake3::hash(data).as_bytes()),
                b"ANIM" if n >= 6 => info.loops = Some(u16::from_le_bytes([data[4], data[5]]) as u32),
                b"ANMF" if n >= 16 => info.frame_ms.push(u32::from_le_bytes([data[12], data[13], data[14], 0])),
                _ => {}
            }
            rest = rest.get(8 + n + (n & 1)..).unwrap_or_default();
        }
        if annotation.count() > 0 { info.annotation = Some(*annotation.finalize().as_bytes()); }
    } else if bytes.get(4..8) == Some(b"ftyp") {
        // AVIF 序列可同时声明 avif 和 avis。某些解码器只返回主图。
        let end = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
        if let Some(brands) = bytes.get(8..end) {
            info.unverified_frames = brands.chunks_exact(4).enumerate().any(|(i, tag)| i != 1 && tag == b"avis");
        }
        if let Some(meta) = boxes(bytes).find(|(kind, _)| *kind == b"meta").and_then(|(_, data)| data.get(4..)) {
            info.annotation = item_annotations(bytes, meta);
        }
    } else if bytes.starts_with(b"GIF8") {
        gif_info(bytes, &mut info);
    } else if bytes.starts_with(b"BM") && bytes.len() >= 46 && u32::from_le_bytes(bytes[14..18].try_into().unwrap()) >= 40 {
        // BITMAPINFOHEADER 及后续版本的 X/Y 每米像素数，两个 0 表示未指定。
        if bytes[38..46] != [0; 8] {
            info.resolution = Some(*blake3::hash(&bytes[38..46]).as_bytes());
        }
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        png_info(&bytes[8..], &mut info);
    } else {
        tiff_info(bytes, &mut info);
    }
    info
}

/// HEIF/AVIF 的盒子长度含头部，长格式的头部另有 8 字节。
fn boxes(mut bytes: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
    std::iter::from_fn(move || {
        let size = u32::from_be_bytes(bytes.get(..4)?.try_into().ok()?);
        let (header, end) = match size {
            0 => (8, bytes.len()),
            1 => (16, usize::try_from(u64::from_be_bytes(bytes.get(8..16)?.try_into().ok()?)).ok()?),
            n => (8, n as usize),
        };
        let part = (bytes.get(4..8)?, bytes.get(header..end)?);
        bytes = &bytes[end..];
        Some(part)
    })
}

/// 说明可能在 mdat 的任意位置。按 iinf 中的编号查 iloc，只比较说明的内容，不比较图片编码或偏移。
fn item_annotations(bytes: &[u8], meta: &[u8]) -> Option<crate::model::Hash> {
    fn number(input: &mut &[u8], len: usize) -> Option<usize> {
        let mut buf = [0; 8];
        buf.get_mut(8usize.checked_sub(len)?..)?.copy_from_slice(input.get(..len)?);
        *input = &input[len..];
        usize::try_from(u64::from_be_bytes(buf)).ok()
    }
    let field = |name: &[u8]| boxes(meta).find(|(kind, _)| *kind == name).map(|(_, data)| data);
    let entries = field(b"iinf")?;
    let mut ids = std::collections::HashSet::new();
    for (_, entry) in boxes(entries.get(if *entries.first()? == 0 { 6.. } else { 8.. })?) {
        let size = match entry.first() { Some(2) => 2, Some(3) => 4, _ => continue };
        if matches!(entry.get(6+size..10+size), Some(b"Exif" | b"mime")) {
            ids.insert(number(&mut entry.get(4..)?, size)?);
        }
    }
    if ids.is_empty() { return None; }
    let read = || {
        let mut loc = field(b"iloc")?;
        let version = number(&mut loc, 4)? >> 24;
        let a = number(&mut loc, 1)?;
        let b = number(&mut loc, 1)?;
        let id_size = if version < 2 { 2 } else { 4 };
        let mut hash = blake3::Hasher::new();
        let mut found = 0;
        for _ in 0..number(&mut loc, id_size)? {
            let id = number(&mut loc, id_size)?;
            let method = if version == 0 { 0 } else { number(&mut loc, 2)? & 15 };
            let reference = number(&mut loc, 2)?;
            let base = number(&mut loc, b >> 4)?;
            let count = number(&mut loc, 2)?;
            let note = ids.contains(&id);
            if note {
                if reference != 0 || count == 0 { return None; }
                found += 1;
            }
            for _ in 0..count {
                if version != 0 { number(&mut loc, b & 15)?; }
                let start = base.checked_add(number(&mut loc, a >> 4)?)?;
                let len = number(&mut loc, a & 15)?;
                if !note { continue; }
                let source = match method { 0 => bytes, 1 => field(b"idat")?, _ => return None };
                if len == 0 || hash.count() + len as u64 > bytes.len() as u64 { return None; }
                hash.update(&len.to_le_bytes()).update(source.get(start..)?.get(..len)?);
            }
        }
        (found == ids.len()).then(|| *hash.finalize().as_bytes())
    };
    // 声明了说明但无法定位时，文件内容不同就不能认为说明相同。
    Some(read().unwrap_or_else(|| *blake3::hash(bytes).as_bytes()))
}

/// IDAT 在第一个 fcTL 之前时是独立的封面，不包含在 acTL 的帧数中。
fn png_info(mut rest: &[u8], info: &mut ContainerInfo) {
    let mut profile = blake3::Hasher::new();
    let mut annotation = blake3::Hasher::new();
    let mut placement = blake3::Hasher::new();
    let mut managed = false;
    let mut standard_srgb = false;
    let mut custom = false;
    while rest.len() >= 12 {
        let len = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
        if len > rest.len() - 12 { break; }
        let data = &rest[8..8 + len];
        match &rest[4..8] {
            b"acTL" if len == 8 => {
                info.frames = u32::from_be_bytes(data[0..4].try_into().unwrap());
                info.loops = Some(u32::from_be_bytes(data[4..8].try_into().unwrap()));
            }
            b"fcTL" if len == 26 => {
                let num = u16::from_be_bytes([data[20], data[21]]) as u32;
                let den = u16::from_be_bytes([data[22], data[23]]) as u32;
                let den = if den == 0 { 100 } else { den };
                info.frame_ms.push((1000 * num + den / 2) / den);
            }
            b"IDAT" if info.frames > 0 && info.frame_ms.is_empty() => {
                info.cover = true;
                info.frame_ms.push(0);
            }
            b"gAMA" | b"iCCP" | b"sRGB" | b"cHRM" | b"cICP" | b"cLLi" | b"mDCv" => {
                profile.update(&rest[..len + 8]);
                standard_srgb |= &rest[4..8] == b"sRGB" && data == [0];
                custom |= matches!(&rest[4..8], b"iCCP" | b"cHRM" | b"cICP" | b"cLLi" | b"mDCv");
                if &rest[4..8] == b"gAMA" && len == 4 {
                    info.gamma = Some(u32::from_be_bytes(data.try_into().unwrap())).filter(|v| *v != 0);
                }
                managed |= matches!(&rest[4..8], b"iCCP" | b"sRGB");
            }
            b"pHYs" | b"oFFs" if len == 9 => { placement.update(&rest[4..len + 8]); }
            b"tEXt" | b"iTXt" | b"zTXt" | b"eXIf" | b"tIME" | b"bKGD" | b"tRNS" | b"sBIT" | b"sCAL" => {
                annotation.update(&rest[..len + 8]);
                if &rest[4..8] == b"eXIf" { info.turn = exif_turn(data); }
            }
            b"IEND" => {
                let tail = &rest[len + 12..];
                if tail.iter().any(|&b| b != 0) { annotation.update(b"PNG tail").update(tail); }
                break;
            }
            _ => {}
        }
        rest = &rest[len + 12..];
    }
    // WIC 转出的普通 sRGB 图常同时标有标准 gamma，与默认 sRGB 显示一致。
    let default_profile = standard_srgb && !custom && matches!(info.gamma, None | Some(45455));
    if profile.count() > 0 && !default_profile { info.profile = Some(*profile.finalize().as_bytes()); }
    if placement.count() > 0 { info.resolution = Some(*placement.finalize().as_bytes()); }
    if annotation.count() > 0 { info.annotation = Some(*annotation.finalize().as_bytes()); }
    if managed { info.gamma = None; }
}

/// 首个扫描段前查标记，结束标记之后再查独立附带的视频。
fn jpeg_info(bytes: &[u8], result: &mut ScanImage) {
    let Some(mut rest) = bytes.strip_prefix(b"\xff\xd8") else { return };
    let mut profile = blake3::Hasher::new();
    let mut annotation = blake3::Hasher::new();
    while rest.first() == Some(&0xff) {
        rest = &rest[1..];
        if rest.first() == Some(&0xff) { continue; }
        if rest.len() < 3 || rest[0] == 0xd9 { break; }
        let len = u16::from_be_bytes([rest[1], rest[2]]) as usize;
        if len < 2 || len >= rest.len() { break; }
        let data = &rest[3..len+1];
        match rest[0] {
            0xda => {
                // 跳过 SOS 头。熵编码中的 FF 要转义，不能用文件最后一个 FF D9 定位附带视频。
                let scan = &rest[len+1..];
                if let Some(end) = scan.windows(2).position(|w| w == b"\xff\xd9") {
                    let tail = &scan[end+2..];
                    if tail.iter().any(|&b| b != 0) { annotation.update(b"JPEG tail").update(tail); }
                    result.motion |= tail.windows(16).any(|w| w == b"MotionPhoto_Data")
                        || tail.windows(12).any(|w| &w[4..8] == b"ftyp" && u32::from_be_bytes(w[..4].try_into().unwrap()) >= 12);
                }
                break;
            }
            0xe0 if data.starts_with(b"JFIF\0") && data.len() >= 12 && data[8..12] != [0; 4] => {
                // 单位为 0 时两数表示像素比例。正方形是默认值。
                if data[7] != 0 || data[8..10] != data[10..12] {
                    result.resolution = Some(*blake3::hash(&data[7..12]).as_bytes());
                }
            }
            0xe2 if data.starts_with(b"MPF\0") => result.unverified_frames = true,
            0xe2 if data.starts_with(b"ICC_PROFILE\0") => { profile.update(data); }
            0xe1 | 0xed | 0xfe => {
                annotation.update(&rest[..=len]);
                result.motion |= [b"MicroVideo".as_slice(), b"MotionPhoto", b"video/mp4"]
                    .iter().any(|key| data.windows(key.len()).any(|w| w == *key));
            }
            _ => {}
        }
        rest = &rest[len+1..];
    }
    if profile.count() > 0 { result.color_profile = Some(*profile.finalize().as_bytes()); }
    if annotation.count() > 0 { result.annotation = Some(*annotation.finalize().as_bytes()); }
}

fn exif_turn(data: &[u8]) -> u16 {
    tiff_info(data.strip_prefix(b"Exif\0\0").unwrap_or(data), &mut ContainerInfo::default()).unwrap_or(1)
}

/// TIFF 首个 IFD 及其 EXIF、GPS 子表。短值就在表项里，长值按相对 TIFF 头的偏移取。
fn tiff_info<'a>(bytes: &'a [u8], info: &mut ContainerInfo) -> Option<u16> {
    let little = match bytes.get(..4)? { b"II*\0" => true, b"MM\0*" => false, _ => return None };
    let word = |p: &[u8]| if little { u16::from_le_bytes([p[0],p[1]]) } else { u16::from_be_bytes([p[0],p[1]]) };
    let size = |p: &[u8]| if little { u32::from_le_bytes([p[0],p[1],p[2],p[3]]) } else { u32::from_be_bytes([p[0],p[1],p[2],p[3]]) };
    let ifd = bytes.get(size(bytes.get(4..8)?) as usize..)?;
    let count = word(ifd.get(..2)?) as usize;
    let mut turn = None;
    let mut notes = blake3::Hasher::new();
    let mut density = blake3::Hasher::new();
    let mut budget = bytes.len();
    let mut value = |entry: &'a [u8]| -> Option<&'a [u8]> {
        let width = match word(&entry[2..]) {
            1 | 2 | 6 | 7 => 1, 3 | 8 => 2, 4 | 9 | 11 | 13 => 4, 5 | 10 | 12 => 8, _ => return None,
        };
        let len = (size(&entry[4..]) as usize).checked_mul(width)?;
        budget = budget.checked_sub(len)?;
        if len <= 4 { Some(&entry[8..8+len]) }
        else { bytes.get(size(&entry[8..]) as usize..)?.get(..len) }
    };
    let mut incomplete = false;
    for entry in ifd[2..].chunks_exact(12).take(count) {
        let tag = word(entry);
        let kind = word(&entry[2..]);
        let n = size(&entry[4..]) as usize;
        if tag == 274 && kind == 3 && n == 1 {
            turn = Some(word(&entry[8..])).filter(|v| (1..=8).contains(v));
            continue;
        }
        let target = match tag {
            // 标题、说明、设备、软件、作者、XMP、版权、IPTC、Photoshop、Windows 的标题和批注。
            269..=272 | 285 | 305 | 306 | 315 | 316 | 700 | 42016..=42037 | 33432 | 33723 | 34377 | 40091..=40095 => &mut notes,
            282 | 283 | 296 => &mut density,
            339 if kind == 3 => {
                info.floating |= value(entry).is_none_or(|v| v.chunks_exact(2).any(|s| word(s) == 3));
                continue;
            }
            34665 | 34853 => {
                // 子表保留实际的标签类型和取值，避免将偏移变化当作拍摄信息变化。
                let mut read = || {
                    if !matches!(kind, 4 | 13) || n != 1 { return None; }
                    let sub = bytes.get(size(&entry[8..]) as usize..)?;
                    let len = word(sub.get(..2)?) as usize * 12;
                    notes.update(&entry[..2]).update(&sub[..2]);
                    for field in sub.get(2..2+len)?.chunks_exact(12) {
                        notes.update(&field[..8]).update(value(field)?);
                    }
                    Some(())
                };
                incomplete |= read().is_none();
                continue;
            }
            34675 => {
                if let Some(profile) = value(entry) {
                    info.profile = Some(*blake3::hash(profile).as_bytes());
                } else { incomplete = true; }
                continue;
            }
            _ => continue,
        };
        if let Some(data) = value(entry) { target.update(&entry[..8]).update(data); }
        else { incomplete = true; }
    }
    if incomplete { notes.update(blake3::hash(bytes).as_bytes()); }
    if notes.count() > 0 { info.annotation = Some(*notes.finalize().as_bytes()); }
    if density.count() > 0 { info.resolution = Some(*density.finalize().as_bytes()); }
    turn
}

/// 跳过调色板和图像子块。批注和纯文本扩展可以在循环设置或最后一帧之后。
fn gif_info(bytes: &[u8], info: &mut ContainerInfo) -> Option<()> {
    // GIF 像素宽高比为 (n + 15) / 64，0 未指定，49 为正方形。
    if !matches!(bytes.get(12)?, 0 | 49) {
        info.resolution = Some(*blake3::hash(&bytes[12..13]).as_bytes());
    }
    let palette = |flag: u8| if flag & 0x80 == 0 { 0 } else { 6usize << (flag & 7) };
    let mut tail = bytes.get(13 + palette(*bytes.get(10)?)..)?;
    let mut notes = blake3::Hasher::new();
    while let Some(&marker) = tail.first() {
        let start = tail;
        let annotation = marker == 0x21 && matches!(tail.get(1), Some(0xfe | 0x01));
        match marker {
            0x21 => {
                if tail.get(1) == Some(&0xff) && matches!(tail.get(2..14)?, b"\x0bNETSCAPE2.0" | b"\x0bANIMEXTS1.0")
                    && tail.get(14..16)? == [3,1] {
                    info.loops = Some(u16::from_le_bytes(tail.get(16..18)?.try_into().ok()?) as u32);
                }
                tail = tail.get(2..)?;
            }
            0x2c => tail = tail.get(11 + palette(*tail.get(9)?)..)?,
            _ => break,
        }
        loop {
            let n = *tail.first()? as usize;
            tail = tail.get(n+1..)?;
            if n == 0 { break; }
        }
        if annotation { notes.update(&start[..start.len() - tail.len()]); }
    }
    if notes.count() > 0 { info.annotation = Some(*notes.finalize().as_bytes()); }
    Some(())
}

fn animation(reader: impl std::io::BufRead + std::io::Seek + 'static) -> Option<image::Frames<'static>> {
    Some(PngDecoder::new(reader).ok()?.apng().ok()?.into_frames())
}

#[cfg(test)]
mod metadata_tests {
    use super::*;

    #[test]
    fn subdirectory_values_matter_but_offsets_do_not() {
        let note = |tag: u16, at: u32, value: &[u8]| {
            let mut t = b"II*\0\x08\0\0\0\x01\0".to_vec();
            t.extend(tag.to_le_bytes());
            t.extend_from_slice(b"\x04\0\x01\0\0\0\x1a\0\0\0\0\0\0\0");
            t.extend_from_slice(b"\x01\0\x03\x90\x02\0\x05\0\0\0");
            t.extend(at.to_le_bytes());
            t.resize(at as usize, 0);
            t.extend_from_slice(value);
            container_info(&t).annotation
        };
        for tag in [34665, 34853] {
            assert_ne!(note(tag, 44, b"2001\0"), note(tag, 44, b"2026\0"));
            assert_eq!(note(tag, 44, b"2001\0"), note(tag, 48, b"2001\0"));
        }
    }

    #[test]
    fn verify_pixel_aspect_hdr_offset_and_time() {
        let mut gif = *b"GIF89a\x01\0\x01\0\0\0\x31";
        let square = container_info(&gif).resolution;
        gif[12] = 113;
        assert_ne!(square, container_info(&gif).resolution);
        for tag in [b"cLLi", b"oFFs", b"tIME"] {
            let png = |n: u8| container_info(&[&b"\x89PNG\r\n\x1a\n\0\0\0\x09"[..], tag, &[n,0,0,0,0,0,0,0,0,0,0,0,0]].concat());
            let (a,b) = (png(1), png(2));
            assert_ne!((a.profile, a.annotation, a.resolution), (b.profile, b.annotation, b.resolution));
        }
    }
}

fn animation_picture(frame: image::Frame, size: Size) -> Picture {
    let source = frame.into_buffer();
    let full = source.dimensions();
    let (width, height) = size.dimensions(full.0, full.1);
    let pixels = if (width, height) == full {
        source.into_raw()
    } else {
        imageops::resize(&source, width, height, imageops::FilterType::Triangle).into_raw()
    };
    Picture { full, width, height, pixels }
}

pub(crate) struct ScanImage {
    pub pixels: Vec<u8>,
    pub full: (u32, u32),
    pub frames: u32,
    pub pixel_hash: Option<crate::model::Hash>,
    pub float_pixels: Option<crate::model::Hash>,
    pub alpha: Option<crate::model::Hash>,
    pub frame_ms: Vec<u32>,
    pub loops: Option<u32>,
    pub cover: bool,
    pub color_profile: Option<crate::model::Hash>,
    pub flat_graphic: bool,
    pub annotation: Option<crate::model::Hash>,
    pub resolution: Option<crate::model::Hash>,
    pub unverified_frames: bool,
    pub motion: bool,
}

/// 在 WIC 转成无符号整数前核对原始浮点通道。负值和超过白点的值都可能携带信息。
#[allow(non_upper_case_globals)] // WIC 的像素格式常量使用 Windows SDK 的原名。
fn float_hash(frame: &IWICBitmapFrameDecode, w: u32, h: u32, floating: bool, source: &[u8]) -> Option<crate::model::Hash> {
    let format = unsafe { frame.GetPixelFormat() }.ok();
    let bytes = match format {
        Some(GUID_WICPixelFormat16bppGrayHalf) => 2,
        Some(GUID_WICPixelFormat32bppGrayFloat) => 4,
        Some(GUID_WICPixelFormat48bppRGBHalf) => 6,
        Some(GUID_WICPixelFormat64bppRGBHalf | GUID_WICPixelFormat64bppRGBAHalf | GUID_WICPixelFormat64bppPRGBAHalf) => 8,
        Some(GUID_WICPixelFormat96bppRGBFloat) => 12,
        Some(GUID_WICPixelFormat128bppRGBFloat | GUID_WICPixelFormat128bppRGBAFloat | GUID_WICPixelFormat128bppPRGBAFloat) => 16,
        _ if floating => return Some(*blake3::hash(source).as_bytes()),
        _ => return None,
    };
    let read = || {
        let stride = w.checked_mul(bytes)?;
        let rows = (1_048_576 / stride).max(1).min(h);
        let mut buffer = vec![0; stride as usize * rows as usize];
        let mut hash = blake3::Hasher::new();
        hash.update(&format?.to_u128().to_le_bytes());
        for y in (0..h).step_by(rows as usize) {
            let count = rows.min(h - y);
            let rect = WICRect { X: 0, Y: y as i32, Width: w as i32, Height: count as i32 };
            let chunk = &mut buffer[..stride as usize * count as usize];
            unsafe { frame.CopyPixels(&rect, stride, chunk) }.ok()?;
            hash.update(chunk);
        }
        Some(*hash.finalize().as_bytes())
    };
    // 若解码器无法提供原值，不能仅凭裁剪后的画面认定两份相同。
    Some(read().unwrap_or_else(|| *blake3::hash(source).as_bytes()))
}

/// 只有完整像素一致才允许共用候选。单独比较透明度，防止白底缩略图掩盖差异。
pub(crate) fn inspect(bytes: &[u8], side: u32) -> Option<ScanImage> {
    let _com = ComThread::enter();
    let png = container_info(bytes);
    if png.frames > 0 {
        let frames = png.frames.checked_add(u32::from(png.cover))?;
        if frames as usize != png.frame_ms.len() { return None; }
        let mut alpha = None;
        let p = if png.cover {
            decode(bytes, Size::Square(side), 0).ok()?.0
        } else {
            let first = animation(std::io::Cursor::new(bytes.to_vec()))?.next()?.ok()?;
            if frames == 1 {
                // 在缩放与垫白底前读完整画布，细小的半透明标记也要保留。
                let pixels = first.buffer().as_raw();
                if pixels.iter().skip(3).step_by(4).any(|&v| v != 255) {
                    let mut hash = blake3::Hasher::new();
                    let mut row = Vec::new();
                    for part in pixels.chunks(4096) {
                        row.clear();
                        row.extend(part.iter().skip(3).step_by(4).flat_map(|&v| [v, v]));
                        hash.update(&row);
                    }
                    alpha = Some(*hash.finalize().as_bytes());
                }
            }
            animation_picture(first, Size::Square(side))
        }.oriented(png.turn);
        return Some(ScanImage { pixels: white_back(&p), full: p.full, frames, pixel_hash: None, float_pixels: None, alpha,
            frame_ms: png.frame_ms, loops: png.loops, cover: png.cover, color_profile: png.profile, flat_graphic: false,
            annotation: png.annotation, resolution: png.resolution, unverified_frames: bytes.get(24) == Some(&16), motion: false });
    }
    unsafe {
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let stream = SHCreateMemStream(Some(bytes))?;
        let decoder = factory.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand).ok()?;
        let (p, frames) = render(&factory, &decoder, Size::Square(side), 0).ok()?;
        let p = p.oriented(png.turn);
        let frame_ms = if decoder.GetContainerFormat().ok()? == GUID_ContainerFormatGif && frames > 1 {
            (0..frames).map(|i| gif_delay(&decoder, i)).collect()
        } else { png.frame_ms };
        let unverified_frames = png.unverified_frames || (!frame_ms.is_empty() && frame_ms.len() != frames as usize);
        let mut result = ScanImage { pixels: white_back(&p), full: p.full, frames, pixel_hash: None, float_pixels: None, alpha: None,
            frame_ms, loops: png.loops, cover: false, color_profile: png.profile,
            unverified_frames, resolution: png.resolution,
            flat_graphic: false, annotation: png.annotation, motion: false };
        jpeg_info(bytes, &mut result);
        if frames == 1 {
            let frame = decoder.GetFrame(0).ok()?;
            let (mut w, mut h) = (0, 0);
            frame.GetSize(&mut w, &mut h).ok()?;
            if w == 0 || h == 0 { return None; }
            result.float_pixels = float_hash(&frame, w, h, png.floating, bytes);
            let rgba = factory.CreateFormatConverter().ok()?;
            rgba.Initialize(&frame, &GUID_WICPixelFormat64bppRGBA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom).ok()?;
            let mut pixels = blake3::Hasher::new();
            let mut alpha = blake3::Hasher::new();
            let mut transparent = false;
            let mut tones = [0u32; 256];
            if let Some(profile) = result.color_profile { pixels.update(&profile); }
            if let Some(raw) = result.float_pixels { pixels.update(b"float").update(&raw); }
            let turn = if png.turn > 1 { png.turn } else { orientation(&frame) };
            pixels.update(&w.to_le_bytes()).update(&h.to_le_bytes()).update(&turn.to_le_bytes());
            // 分条读原尺寸，避免同时展开整张大图。
            let stride = w.checked_mul(8)?;
            let rows = (1_048_576 / stride).max(1).min(h);
            let mut buffer = vec![0; stride as usize * rows as usize];
            for y in (0..h).step_by(rows as usize) {
                let count = rows.min(h - y);
                let rect = WICRect { X: 0, Y: y as i32, Width: w as i32, Height: count as i32 };
                let bytes = &mut buffer[..stride as usize * count as usize];
                rgba.CopyPixels(&rect, stride, bytes).ok()?;
                pixels.update(bytes);
                for i in 0..bytes.len() / 8 {
                    // 表格截图常有成片相同底色，金额或标记只占很小一块。
                    tones[bytes[8 * i + 3] as usize] += 1;
                    let a = u16::from_le_bytes([bytes[8 * i + 6], bytes[8 * i + 7]]);
                    transparent |= a != u16::MAX;
                    bytes[2 * i..2 * i + 2].copy_from_slice(&a.to_le_bytes());
                }
                alpha.update(&bytes[..bytes.len() / 4]);
            }
            result.pixel_hash = Some(*pixels.finalize().as_bytes());
            result.alpha = transparent.then(|| *alpha.finalize().as_bytes());
            result.flat_graphic = tones.into_iter().max()? as u64 * 100 > w as u64 * h as u64 * 40;
        }
        Some(result)
    }
}

/// 比较画面用：拉伸成 side × side，透明的地方垫白底。返回每像素三个字节、原宽高和帧数
pub fn square(bytes: &[u8], side: u32) -> Option<(Vec<u8>, (u32, u32), u32)> {
    let _com = ComThread::enter();
    let (picture, frames) = decode(bytes, Size::Square(side), 0).ok()?;
    let picture = picture.oriented(container_info(bytes).turn);
    Some((white_back(&picture), picture.full, frames))
}

fn white_back(picture: &Picture) -> Vec<u8> {
    let white = |c: u8, a: u8| ((c as u32 * a as u32 + 255 * (255 - a as u32) + 127) / 255) as u8;
    let pixels = picture.pixels.chunks_exact(4).flat_map(|p| [white(p[0], p[3]), white(p[1], p[3]), white(p[2], p[3])]);
    pixels.collect()
}

#[derive(Clone, Copy)]
enum Size {
    /// 长边不超过这么多
    Edge(u32),
    /// 不管比例，拉伸成正方形
    Square(u32),
}

impl Size {
    fn dimensions(self, w: u32, h: u32) -> (u32, u32) {
        match self {
            Size::Edge(edge) => {
                let scale = (edge as f64 / w.max(h) as f64).min(1.0);
                let small = |n: u32| ((n as f64 * scale).round() as u32).max(1);
                (small(w), small(h))
            }
            Size::Square(side) => (side, side),
        }
    }
}

/// 返回图片和它的帧数
fn decode(bytes: &[u8], size: Size, index: u32) -> windows::core::Result<(Picture, u32)> {
    unsafe {
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = SHCreateMemStream(Some(bytes)).ok_or_else(windows::core::Error::from_thread)?;
        let decoder = factory.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)?;
        render(&factory, &decoder, size, index)
    }
}

/// 多页文件逐页读，避免把整段动图或扫描件同时展开在内存里。
pub(crate) enum Pages {
    Wic { factory: IWICImagingFactory, decoder: IWICBitmapDecoder, turn: u16, _com: ComThread },
    Gif { factory: IWICImagingFactory, decoder: IWICBitmapDecoder, canvas: GifCanvas, _com: ComThread },
    Apng { frames: image::Frames<'static>, turn: u16, cover: Option<Picture> },
}

impl Pages {
    pub fn open(path: &str, expected: u32, cover: bool, side: u32) -> Option<Self> {
        use std::io::{BufRead, BufReader};
        let mut reader = BufReader::new(open_for_scan(path).ok()?);
        let _com = ComThread::enter();
        let start = reader.fill_buf().ok()?;
        let png = start.starts_with(b"\x89PNG\r\n\x1a\n");
        let mut turn = 1;
        if png || start.starts_with(b"RIFF") {
            let mut bytes = Vec::new();
            reader.take(LARGEST + 1).read_to_end(&mut bytes).ok()?;
            if bytes.len() as u64 > LARGEST { return None; }
            turn = container_info(&bytes).turn;
            if png {
                let cover = if cover { Some(decode(&bytes, Size::Square(side), 0).ok()?.0) } else { None };
                let frames = animation(std::io::Cursor::new(bytes))?;
                return Some(Self::Apng { frames, turn, cover });
            }
        }
        unsafe {
            let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
            let filename = HSTRING::from(verbatim(path).as_os_str());
            let decoder = factory.CreateDecoderFromFilename(&filename, None, GENERIC_READ, WICDecodeMetadataCacheOnDemand).ok()?;
            if decoder.GetFrameCount().ok()? != expected { return None; }
            if decoder.GetContainerFormat().ok()? == GUID_ContainerFormatGif {
                let canvas = GifCanvas::new(&factory, &decoder).ok()?;
                return Some(Self::Gif { factory, decoder, canvas, _com });
            }
            Some(Self::Wic { factory, decoder, turn, _com })
        }
    }

    pub fn square(&mut self, index: u32, side: u32) -> Option<(Vec<u8>, (u32, u32))> {
        let image = match self {
            Self::Wic { factory, decoder, turn, .. } => render(factory, decoder, Size::Square(side), index).ok()?.0.oriented(*turn),
            Self::Gif { factory, decoder, canvas, .. } => canvas.draw(factory, decoder, index, Some(Size::Square(side))).ok()??,
            Self::Apng { frames, turn, cover } => match cover.take() {
                Some(p) => p,
                None => animation_picture(frames.next()?.ok()?, Size::Square(side)),
            }.oriented(*turn),
        };
        Some((white_back(&image), image.full))
    }
}

fn gif_field(reader: &IWICMetadataQueryReader, field: PCWSTR) -> Option<u32> {
    let mut value = Default::default();
    unsafe { reader.GetMetadataByName(field, &mut value).ok()?; }
    u16::try_from(&value).ok().map(u32::from)
}

fn gif_delay(decoder: &IWICBitmapDecoder, index: u32) -> u32 {
    let reader = unsafe { decoder.GetFrame(index).and_then(|f| f.GetMetadataQueryReader()) };
    reader.ok().and_then(|r| gif_field(&r, w!("/grctlext/Delay"))).unwrap_or(0) * 10
}

/// GIF 的每帧可能只有变化的矩形。按逻辑画布叠加，显示后再执行处置指令。
pub(crate) struct GifCanvas {
    buffer: image::RgbaImage,
    background: image::Rgba<u8>,
}

impl GifCanvas {
    fn new(factory: &IWICImagingFactory, decoder: &IWICBitmapDecoder) -> windows::core::Result<Self> {
        unsafe {
            let meta = decoder.GetMetadataQueryReader()?;
            let w = gif_field(&meta, w!("/logscrdesc/Width")).ok_or(E_INVALIDARG)?;
            let h = gif_field(&meta, w!("/logscrdesc/Height")).ok_or(E_INVALIDARG)?;
            if w == 0 || h == 0 || u64::from(w) * u64::from(h) > 24_000_000 { return Err(E_INVALIDARG.into()); }
            let mut background = image::Rgba([0; 4]);
            if let Some(i) = gif_field(&meta, w!("/logscrdesc/BackgroundColorIndex")) {
                let palette = factory.CreatePalette()?;
                let (mut colors, mut count) = ([0u32; 256], 0);
                if decoder.CopyPalette(&palette).is_ok() && palette.GetColors(&mut colors, &mut count).is_ok() && i < count {
                    let [_, r, g, b] = colors[i as usize].to_be_bytes();
                    background = image::Rgba([r, g, b, 255]);
                }
            }
            let first = decoder.GetFrame(0)?.GetMetadataQueryReader()?;
            if gif_field(&first, w!("/grctlext/TransparencyFlag")).unwrap_or(0) != 0 {
                background = image::Rgba([0; 4]);
            }
            Ok(Self { buffer: image::RgbaImage::from_pixel(w, h, background), background })
        }
    }

    fn draw(&mut self, factory: &IWICImagingFactory, decoder: &IWICBitmapDecoder, index: u32, size: Option<Size>) -> windows::core::Result<Option<Picture>> {
        let frame = unsafe { decoder.GetFrame(index)? };
        let meta = unsafe { frame.GetMetadataQueryReader()? };
        let x = gif_field(&meta, w!("/imgdesc/Left")).ok_or(E_INVALIDARG)?;
        let y = gif_field(&meta, w!("/imgdesc/Top")).ok_or(E_INVALIDARG)?;
        let disposal = gif_field(&meta, w!("/grctlext/Disposal")).unwrap_or(0);
        let (mut w, mut h) = (0, 0);
        unsafe { frame.GetSize(&mut w, &mut h)?; }
        let full = self.buffer.dimensions();
        if x + w > full.0 || y + h > full.1 { return Err(E_INVALIDARG.into()); }
        let raw = render_page(factory, decoder, Size::Edge(w.max(h)), index)?.0;
        let restore = (disposal == 3).then(|| imageops::crop_imm(&self.buffer, x, y, w, h).to_image());
        let rect = image::RgbaImage::from_raw(w, h, raw.pixels).ok_or(E_INVALIDARG)?;
        imageops::overlay(&mut self.buffer, &rect, x.into(), y.into());
        let shown = size.map(|size| {
            let (width, height) = size.dimensions(full.0, full.1);
            let pixels = if full == (width, height) { self.buffer.as_raw().clone() }
                else { imageops::resize(&self.buffer, width, height, imageops::FilterType::Triangle).into_raw() };
            Picture { width, height, full, pixels }
        });
        if let Some(prev) = restore {
            imageops::replace(&mut self.buffer, &prev, x.into(), y.into());
        } else if disposal == 2 {
            for j in y..y+h {
                for i in x..x+w { self.buffer.put_pixel(i, j, self.background); }
            }
        }
        Ok(shown)
    }
}

fn render(factory: &IWICImagingFactory, decoder: &IWICBitmapDecoder, size: Size, index: u32) -> windows::core::Result<(Picture, u32)> {
    if unsafe { decoder.GetContainerFormat()? } == GUID_ContainerFormatGif {
        let count = unsafe { decoder.GetFrameCount()? };
        if index >= count { return Err(E_INVALIDARG.into()); }
        let mut canvas = GifCanvas::new(factory, decoder)?;
        for n in 0..index { canvas.draw(factory, decoder, n, None)?; }
        let picture = canvas.draw(factory, decoder, index, Some(size))?.ok_or(E_INVALIDARG)?;
        return Ok((picture, count));
    }
    render_page(factory, decoder, size, index)
}

fn render_page(factory: &IWICImagingFactory, decoder: &IWICBitmapDecoder, size: Size, index: u32) -> windows::core::Result<(Picture, u32)> {
    unsafe {
        let container: GUID = decoder.GetContainerFormat()?;
        // 手机的 HEIC 里会附带别的小图，那不算帧。部分解码器会把越界索引静默指向首页。
        let several = [GUID_ContainerFormatGif, GUID_ContainerFormatWebp, GUID_ContainerFormatTiff].contains(&container);
        let frames = if several { decoder.GetFrameCount()?.max(1) } else { 1 };
        if index >= frames {
            return Err(E_INVALIDARG.into());
        }
        let frame = decoder.GetFrame(index)?;
        let (mut w, mut h) = (0, 0);
        frame.GetSize(&mut w, &mut h)?;
        let jpeg = container == GUID_ContainerFormatJpeg;
        // HEIC 解码时已经摆正，再转一次反而歪了
        let turn = if jpeg || container == GUID_ContainerFormatTiff { orientation(&frame) } else { 1 };

        let (tw, th) = size.dimensions(w, h);
        let shrink = |source: &IWICBitmapSource| -> windows::core::Result<IWICBitmapSource> {
            let scaler = factory.CreateBitmapScaler()?;
            scaler.Initialize(source, tw, th, WICBitmapInterpolationModeFant)?;
            scaler.cast_source()
        };
        let recolor = |source: &IWICBitmapSource, format: &GUID| -> windows::core::Result<IWICBitmapSource> {
            let converter = factory.CreateFormatConverter()?;
            converter.Initialize(
                source,
                format,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )?;
            converter.cast_source()
        };
        let managed = || -> windows::core::Result<IWICBitmapSource> {
            let mut contexts = [Some(factory.CreateColorContext()?)];
            let mut count = 0;
            frame.GetColorContexts(&mut contexts, &mut count)?;
            let input = contexts[0].take().filter(|_| count == 1).ok_or(E_INVALIDARG)?;
            let output = factory.CreateColorContext()?;
            output.InitializeFromExifColorSpace(1)?;
            let transform = factory.CreateColorTransformer()?;
            transform.Initialize(&frame, &input, &output, &GUID_WICPixelFormat32bppRGBA)?;
            transform.cast_source()
        };
        let frame = if (container == GUID_ContainerFormatPng || jpeg || container == GUID_ContainerFormatTiff)
            && matches!(size, Size::Edge(_)) {
            managed().or_else(|_| frame.cast_source())?
        } else { frame.cast_source()? };
        // JPEG 先缩：解码器能直接按小尺寸解，快很多。别的格式先转成真彩色，带调色板或透明的图才缩得平滑
        let shrunk =
            if jpeg { shrink(&frame)? } else { shrink(&recolor(&frame, &GUID_WICPixelFormat32bppPBGRA)?)? };
        // 缩放可能改变颜色的排列，所以最后总要转一次
        let source = recolor(&shrunk, &GUID_WICPixelFormat32bppRGBA)?;
        let mut pixels = vec![0u8; tw as usize * th as usize * 4];
        source.CopyPixels(std::ptr::null(), tw * 4, &mut pixels)?;
        let (pixels, width, height) = upright(pixels, tw, th, turn);
        let full = if turn >= 5 { (h, w) } else { (w, h) };
        Ok((Picture { width, height, full, pixels }, frames))
    }
}

trait CastSource {
    fn cast_source(&self) -> windows::core::Result<IWICBitmapSource>;
}
impl<T: windows::core::Interface> CastSource for T {
    fn cast_source(&self) -> windows::core::Result<IWICBitmapSource> {
        self.cast()
    }
}

/// 相机记下的拍摄方向，1 到 8；没有就当 1（正的）
fn orientation(frame: &IWICBitmapFrameDecode) -> u16 {
    unsafe {
        let mut value = Default::default();
        let read = frame
            .GetMetadataQueryReader()
            .and_then(|reader| reader.GetMetadataByName(w!("System.Photo.Orientation"), &mut value));
        if read.is_err() || value.vt() != VT_UI2 {
            return 1;
        }
        u16::try_from(&value).ok().filter(|n| (1..=8).contains(n)).unwrap_or(1)
    }
}

/// 按拍摄方向转正
fn upright(pixels: Vec<u8>, w: u32, h: u32, turn: u16) -> (Vec<u8>, u32, u32) {
    if turn <= 1 {
        return (pixels, w, h);
    }
    let (nw, nh) = if turn >= 5 { (h, w) } else { (w, h) };
    let mut out = Vec::with_capacity(pixels.len());
    for y in 0..nh {
        for x in 0..nw {
            let (sx, sy) = match turn {
                2 => (w - 1 - x, y),
                3 => (w - 1 - x, h - 1 - y),
                4 => (x, h - 1 - y),
                5 => (y, x),
                6 => (y, h - 1 - x),
                7 => (w - 1 - y, h - 1 - x),
                _ => (w - 1 - y, x),
            };
            let at = (sy as usize * w as usize + sx as usize) * 4;
            out.extend(&pixels[at..at + 4]);
        }
    }
    (out, nw, nh)
}
