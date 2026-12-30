//! 读视频的信息和某一刻的画面。交给 ffmpeg 做：程序旁边的 ffmpeg.exe 优先，没有就用电脑上装的。
//! 只读本地文件，不联网，也不写任何文件。

use std::ffi::OsString;
use std::io::{ErrorKind, Read};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::control::Control;
use crate::model::{Media, Song};
use crate::picture::Picture;
use crate::winfs::verbatim;

const NO_WINDOW: u32 = 0x0800_0000;
const BELOW_NORMAL: u32 = 0x4000;
/// 网络断开之类的情况，读一帧等这么久就放弃
const PATIENCE: Duration = Duration::from_secs(60);

#[derive(Debug, PartialEq, Eq)]
pub enum VideoFail {
    Cancelled,
    /// 电脑上没有 ffmpeg
    NoTool,
    Unreadable,
}

pub fn tool() -> Option<&'static PathBuf> {
    static TOOL: OnceLock<Option<PathBuf>> = OnceLock::new();
    TOOL.get_or_init(|| {
        let beside = std::env::current_exe().ok().and_then(|exe| Some(exe.parent()?.to_path_buf()));
        let installed = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect::<Vec<_>>()).unwrap_or_default();
        beside
            .into_iter()
            .chain(installed)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join("ffmpeg.exe"))
            .find(|exe| exe.is_file())
    })
    .as_ref()
}

struct Output {
    out: Vec<u8>,
    err: Vec<u8>,
    success: bool,
}

/// 对一个文件跑一次 ffmpeg
fn run(path: &str, before: &[&str], after: &[&str], ctl: &Control) -> Result<Output, VideoFail> {
    let mut args: Vec<OsString> = ["-threads", "2"].iter().chain(before).chain(&["-i"]).map(OsString::from).collect();
    args.push(verbatim(path).into());
    args.extend(after.iter().map(OsString::from));
    run_args(&args, ctl)
}

/// 点了停止或者等太久就结束它
fn run_args(args: &[OsString], ctl: &Control) -> Result<Output, VideoFail> {
    let tool = tool().ok_or(VideoFail::NoTool)?;
    let mut child = Command::new(tool)
        .args(["-hide_banner", "-nostdin", "-protocol_whitelist", "file"])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(NO_WINDOW | BELOW_NORMAL)
        .spawn()
        .map_err(|e| if e.kind() == ErrorKind::NotFound { VideoFail::NoTool } else { VideoFail::Unreadable })?;
    let reader = |mut pipe: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut data = Vec::new();
            let _ = pipe.read_to_end(&mut data);
            data
        })
    };
    let out = reader(Box::new(child.stdout.take().unwrap()));
    let err = reader(Box::new(child.stderr.take().unwrap()));
    let started = Instant::now();
    let mut success = false;
    let stopped = loop {
        match child.try_wait() {
            Ok(Some(status)) => { success = status.success(); break None; }
            Ok(None) if ctl.is_cancelled() => break Some(VideoFail::Cancelled),
            Ok(None) if started.elapsed() > PATIENCE => break Some(VideoFail::Unreadable),
            Ok(None) => std::thread::sleep(Duration::from_millis(if started.elapsed().as_millis() < 100 { 4 } else { 15 })),
            Err(_) => break Some(VideoFail::Unreadable),
        }
    };
    if stopped.is_some() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let output = Output { out: out.join().unwrap_or_default(), err: err.join().unwrap_or_default(), success };
    match stopped {
        Some(fail) => Err(fail),
        None => Ok(output),
    }
}

/// 指定音轨按双声道读取，保留差分摘要。左右反相时直接取左声道，避免把录音误作静音。
pub fn sound(path: &str, track: u32, ctl: &Control, feed: &mut dyn FnMut(&[u8])) -> Result<Option<crate::model::Hash>, VideoFail> {
    // 声音比画面晚开始的，前面补上静音，时刻才对得上画面
    let args = ["-map", &format!("0:a:{track}?"), "-af", "aresample=async=1:first_pts=0", "-ac", "2", "-ar", &crate::sound::RATE.to_string(), "-f", "s16le", "-"];
    let mut pending = Vec::new();
    let mut side = blake3::Hasher::new();
    let mut spatial = false;
    let mut mix = |samples: &[u8]| {
        let mut mid = [0u8; 512];
        let mut left = [0u8; 512];
        let mut diff = [0u8; 1024];
        let (mut m, mut d) = (0i64, 0i64);
        for (n, pair) in samples.chunks_exact(4).enumerate() {
            let a = i16::from_le_bytes([pair[0], pair[1]]) as i32;
            let b = i16::from_le_bytes([pair[2], pair[3]]) as i32;
            m += i64::from(a + b).pow(2);
            d += i64::from(a - b).pow(2);
            mid[2*n..2*n+2].copy_from_slice(&(((a + b) / 2) as i16).to_le_bytes());
            left[2*n..2*n+2].copy_from_slice(&pair[..2]);
            diff[4*n..4*n+4].copy_from_slice(&(a - b).to_le_bytes());
        }
        spatial |= d != 0;
        side.update(&diff[..samples.len()]);
        let mono = if m * 100 < d { &left } else { &mid };
        feed(&mono[..samples.len() / 2]);
    };
    let (heard, _, complaint) = stream(path, &["-vn", "-sn"], &args, ctl, &mut |bytes| {
        pending.extend_from_slice(bytes);
        let full = pending.len() / 1024 * 1024;
        for chunk in pending[..full].chunks_exact(1024) { mix(chunk); }
        pending.drain(..full);
    })?;
    if !heard && !complaint.contains("does not contain any stream") {
        return Err(VideoFail::Unreadable);
    }
    if pending.len() % 4 != 0 { return Err(VideoFail::Unreadable); }
    if !pending.is_empty() { mix(&pending); }
    Ok(spatial.then(|| *side.finalize().as_bytes()))
}

/// 边读边处理。返回是否有输出、是否正常退出、错误消息。
fn stream(path: &str, before: &[&str], args: &[&str], ctl: &Control, feed: &mut dyn FnMut(&[u8])) -> Result<(bool, bool, String), VideoFail> {
    let tool = tool().ok_or(VideoFail::NoTool)?;
    let mut cmd = Command::new(tool);
    cmd
        .args(["-hide_banner", "-nostdin", "-v", "error", "-protocol_whitelist", "file", "-threads", "1", "-dn"])
        .args(before)
        .arg("-i")
        .arg(verbatim(path))
        .args(args);
    pipe(&mut cmd, ctl, feed)
}

fn pipe(cmd: &mut Command, ctl: &Control, feed: &mut dyn FnMut(&[u8])) -> Result<(bool, bool, String), VideoFail> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(NO_WINDOW | BELOW_NORMAL)
        .spawn()
        .map_err(|e| if e.kind() == ErrorKind::NotFound { VideoFail::NoTool } else { VideoFail::Unreadable })?;
    let mut out = child.stdout.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    // 最近一次读到东西的时间；读完了就是空的
    let last = Mutex::new(Some(Instant::now()));
    let touch = |now| *last.lock().unwrap_or_else(|e| e.into_inner()) = now;
    std::thread::scope(|scope| {
        let complaint = scope.spawn(move || {
            let mut text = Vec::new();
            let _ = err.read_to_end(&mut text);
            String::from_utf8_lossy(&text).into_owned()
        });
        // 读的那边可能一直卡着（比如网络断了），所以另有一个线程看着。长视频要读很久，只看有没有动静
        let guard = scope.spawn(|| {
            let mut fail = None;
            loop {
                // 单独取出来，不能拿着锁去睡觉，不然读的那边要一直等
                let time = *last.lock().unwrap_or_else(|e| e.into_inner());
                let Some(time) = time else { break };
                if ctl.is_cancelled() {
                    fail = Some(VideoFail::Cancelled);
                } else if time.elapsed() > PATIENCE && !ctl.is_paused() {
                    fail = Some(VideoFail::Unreadable);
                }
                if fail.is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            if fail.is_some() {
                let _ = child.kill();
            }
            let success = child.wait().is_ok_and(|status| status.success());
            (fail, success)
        });
        let mut buffer = vec![0u8; 64 * 1024];
        let mut heard = false;
        while let Ok(n @ 1..) = out.read(&mut buffer) {
            feed(&buffer[..n]);
            heard = true;
            // 暂停时停在这里，ffmpeg 也会跟着停
            let _ = ctl.checkpoint();
            touch(Some(Instant::now()));
        }
        touch(None);
        let (fail, success) = guard.join().unwrap_or((Some(VideoFail::Unreadable), false));
        let complaint = complaint.join().unwrap_or_default();
        match fail {
            Some(fail) => Err(fail),
            None => Ok((heard, success, complaint)),
        }
    })
}

/// 解码顺序可能与显示顺序不同。用最大的 PTS 加该包的持续时间，不能用最后一个 DTS。
#[derive(Default)]
struct TrackEnd {
    unit: f64,
    seconds: f64,
}

impl TrackEnd {
    fn packet(&mut self, line: &str, fallback: f64) -> Option<()> {
        if line.starts_with("#tb ") {
            let (num, den) = line.split_once(':')?.1.trim().split_once('/')?;
            self.unit = num.parse::<f64>().ok()? / den.parse::<f64>().ok()?;
        } else if !line.starts_with('#') {
            let mut fields = line.split(',');
            let pts = fields.nth(2)?.trim().parse::<i64>().ok()?;
            let duration = fields.next()?.trim().parse::<i64>().ok()?;
            let span = if duration > 0 { duration as f64 * self.unit } else { fallback };
            self.seconds = self.seconds.max(pts as f64 * self.unit + span);
        }
        Some(())
    }

    fn end(&self) -> Option<f32> {
        (self.seconds.is_finite() && self.seconds > 0.0).then_some(self.seconds as f32)
    }
}

/// 核对所有内嵌音轨、字幕轨。一次流式读包，同时取首条画面和首条声音的实际结束时刻。
fn check_tracks(path: &str, media: &mut Media, size: u64, ctl: &Control) -> Result<(), VideoFail> {
    let count = media.audio.len() + media.subtitles.len();
    if count == 0 && media.video_tracks == 1 {
        return Ok(());
    }
    let args = ["-map", "0:a?", "-map", "0:s?", "-map", "0:V:0", "-c", "copy", "-f", "framehash", "-hash", "sha256", "-"];
    let mut tracks = vec![(blake3::Hasher::new(), false); count];
    let (mut picture, mut audio) = (TrackEnd::default(), TrackEnd::default());
    let span = if media.fps > 0.0 { 1.0 / media.fps as f64 } else { 0.0 };
    let mut partial = Vec::new();
    let mut valid = true;
    let result = stream(path, &["-copyts", "-start_at_zero", "-xerror"], &args, ctl, &mut |data| {
        partial.extend_from_slice(data);
        let mut done = 0;
        for line in partial.split_inclusive(|c| *c == b'\n') {
            if !line.ends_with(b"\n") {
                break;
            }
            done += line.len();
            // 例如 #tb 0: 1/1000、#extradata 1, ...、0, dts, pts, duration, size, hash
            let header = line.starts_with(b"#");
            let text = String::from_utf8_lossy(line);
            let index = if header { text.split_once(' ').filter(|(tag, _)| !tag.ends_with(':')).map_or("", |p| p.1) } else { &text };
            if let Ok(n) = index.split([',', ':']).next().unwrap_or("").trim().parse::<usize>() {
                if n == count {
                    picture.packet(&text, span);
                } else if let Some((hash, data_seen)) = tracks.get_mut(n) {
                    if n == 0 && !media.audio.is_empty() { audio.packet(&text, 0.0); }
                    hash.update(line);
                    *data_seen |= !header;
                } else {
                    valid = false;
                }
            } else if !header {
                valid = false;
            }
        }
        partial.drain(..done);
    });
    match result {
        Err(VideoFail::Cancelled) => return Err(VideoFail::Cancelled),
        Ok((true, true, err)) if valid && err.is_empty() && partial.is_empty() => {
            if let Some(end) = picture.end() {
                media.seconds = end;
                media.kbps = size as f32 * 8.0 / end / 1000.0;
                media.audio_seconds = audio.end();
                if tracks.iter().all(|(_, seen)| *seen) {
                    media.track_hashes = tracks.into_iter().map(|(h, _)| h.finalize().to_hex().to_string()).collect();
                }
                if media.audio_seconds.is_some_and(|s| s - end > 0.001) {
                    // 直接解码尾段各声道，不能把左右声道相抵当成静音。
                    let mut signal = false;
                    let tail = stream(path, &["-vn", "-sn", "-ss", &format!("{end:.6}")],
                        &["-map", "0:a:0", "-f", "s16le", "-"], ctl, &mut |data| signal |= data.iter().any(|&b| b != 0));
                    match tail {
                        Err(VideoFail::Cancelled) => return Err(VideoFail::Cancelled),
                        Ok((true, true, err)) if err.is_empty() => media.tail_signal = Some(signal),
                        _ => {}
                    }
                }
            }
        }
        // 画面还可以比，但未核对完整的音轨和字幕禁止自动勾选。
        _ => {}
    }
    Ok(())
}

/// 时长、画面大小、编码
pub fn probe(path: &str, size: u64, ctl: &Control) -> Result<Media, VideoFail> {
    let output = run(path, &[], &[], ctl)?;
    let mut media = parse(&String::from_utf8_lossy(&output.err), size).ok_or(VideoFail::Unreadable)?;
    check_tracks(path, &mut media, size, ctl)?;
    Ok(media)
}

/// 音乐的编码和码率。封面图不算在码率里
pub fn probe_song(path: &str, size: u64, ctl: &Control) -> Result<Song, VideoFail> {
    probe_song_track(path, size, 0, ctl)
}

pub(crate) fn probe_song_track(path: &str, size: u64, track: u32, ctl: &Control) -> Result<Song, VideoFail> {
    let output = run(path, &[], &[], ctl)?;
    parse_song(&String::from_utf8_lossy(&output.err), size, track).ok_or(VideoFail::Unreadable)
}

fn parse_song(text: &str, size: u64, track: u32) -> Option<Song> {
    let lines = || text.lines().map(str::trim);
    let seconds = lines()
        .find_map(|l| l.strip_prefix("Duration: "))
        .and_then(|l| l.split(',').next()?.split(':').try_fold(0.0, |t, p| Some(t * 60.0 + p.trim().parse::<f32>().ok()?)))
        .unwrap_or(0.0);
    let streams: Vec<_> = lines().filter(|l| l.starts_with("Stream #")).filter_map(|l| l.split_once(": Audio: ").map(|(_, info)| info)).collect();
    let stream = streams.get(track as usize)?;
    let tracks = streams.len() as u32;
    let default_track = streams.iter().position(|s| s.contains("(default)")).map(|n| n as u32);
    let codec = stream.split([' ', ',']).next()?.to_string();
    let written = stream.split(',').find_map(|p| p.trim().split_once(" kb/s")?.0.parse::<f32>().ok());
    let kbps = written.unwrap_or(if seconds > 0.0 { size as f32 * 8.0 / seconds / 1000.0 } else { 0.0 });
    let lossless = codec.starts_with("pcm_") || codec.starts_with("dsd_") || ["flac", "alac", "ape", "wavpack", "tta", "tak", "wmalossless", "mlp", "truehd"].contains(&codec.as_str());
    let layout = stream.split_once(" Hz, ").and_then(|(_, rest)| rest.split(',').next());
    let multichannel = !matches!(layout, Some("mono" | "stereo" | "1 channels" | "2 channels"));
    Some(Song { seconds, kbps, codec, lossless, tracks, track, default_track, side_signal: None, multichannel, channel_hash: None })
}

/// 不下混或重采样。整轨校验含声道布局、采样率和各声道，可发现立体声下混时丢弃的低频声道。
pub(crate) fn channel_hash(path: &str, track: u32, ctl: &Control) -> Result<Option<crate::model::Hash>, VideoFail> {
    let mut data = Vec::new();
    let args = ["-map", &format!("0:a:{track}"), "-c:a", "pcm_f64le", "-f", "streamhash", "-hash", "sha256", "-"];
    let (_, ok, err) = stream(path, &["-vn", "-sn", "-xerror"], &args, ctl, &mut |bytes| data.extend_from_slice(bytes))?;
    let complete = String::from_utf8_lossy(&data).lines().any(|l| l.starts_with("0,")
        && l.rsplit_once(',').is_some_and(|(_, digest)| digest.trim().len() == 64));
    Ok((ok && err.is_empty() && complete).then(|| *blake3::hash(&data).as_bytes()))
}

fn parse(text: &str, size: u64) -> Option<Media> {
    fn tag(hash: &mut blake3::Hasher, track: u32, name: &str, value: &str) {
        hash.update(&track.to_le_bytes()).update(name.as_bytes()).update(&[0]);
        hash.update(&value.len().to_le_bytes()).update(value.as_bytes());
    }
    let mut seconds = None;
    let mut media: Option<Media> = None;
    let (mut audio, mut subtitles) = (Vec::new(), Vec::new());
    let mut video_tracks = 0;
    let mut attachments = false;
    let mut chapters = false;
    let mut inside = false;
    let mut notes = blake3::Hasher::new();
    let mut continuation = false;
    let mut metadata_indent = None;
    let mut playback = blake3::Hasher::new();
    let mut track = 0u32;
    for raw in text.lines() {
        let line = raw.trim();
        let indent = raw.len() - raw.trim_start().len();
        if line == "Metadata:" {
            metadata_indent = Some(indent);
            continuation = false;
            continue;
        }
        if metadata_indent.is_some_and(|depth| indent <= depth) { metadata_indent = None; }
        // FFmpeg 对多行批注的续行只输出冒号与正文。
        if continuation && line.starts_with(':') {
            tag(&mut notes, track, "", &line[1..]);
            continue;
        }
        continuation = false;
        if let Some(rest) = line.strip_prefix("Duration: ") {
            let mut total = 0.0;
            for part in rest.split(',').next()?.split(':') {
                total = total * 60.0 + part.trim().parse::<f64>().ok()?;
            }
            seconds.get_or_insert(total);
        } else if line.starts_with("Chapter #") {
            chapters = true;
        } else if line.starts_with("Stream #") {
            track += 1;
            // 只取播放属性，不比较编码器的档次、声道布局等括号内容。
            for flag in ["(default)", "(forced)", "(comment)", "(original)", "(dub)", "(lyrics)", "(karaoke)",
                "(hearing impaired)", "(visual impaired)", "(clean effects)", "(captions)", "(descriptions)", "(dependent)"] {
                // 单画面轨默认标志随封装格式而变，多画面轨本来就要人工确认。
                if flag == "(default)" && line.contains(": Video: ") { continue; }
                if line.contains(flag) { playback.update(&track.to_le_bytes()).update(flag.as_bytes()); }
            }
            let language = |id: &str| {
                id.rsplit_once('(').and_then(|(_, tag)| tag.strip_suffix(')')).unwrap_or("und").to_ascii_lowercase()
            };
            if let Some((id, _)) = line.split_once(": Audio: ") {
                audio.push(language(id));
            } else if let Some((id, _)) = line.split_once(": Subtitle: ") {
                subtitles.push(language(id));
            }
            // 音乐文件里的封面也算“视频流”，不要它
            let is_video = line.contains(": Video: ") && !line.contains("(attached pic)");
            attachments |= line.contains(": Attachment: ") || line.contains(": Data: ") || line.contains("(attached pic)");
            video_tracks += u32::from(is_video);
            inside = media.is_none() && is_video;
            if inside {
                let (id, stream) = line.split_once(": Video: ")?;
                let lang = language(id);
                if lang != "und" { tag(&mut notes, track, "language", &lang); }
                media = Some(parse_stream(stream)?);
            }
        } else if inside && line.split_once(':').is_some_and(|(k,v)| k.trim().eq_ignore_ascii_case("alpha_mode") && v.trim() == "1") {
            media.as_mut()?.video_alpha = true;
        } else if inside && line.starts_with("displaymatrix:") && line.contains("rotation of ") {
            let angle: f64 = line.split("rotation of ").nth(1)?.split_whitespace().next()?.parse().ok()?;
            if (angle.abs() - 90.0).abs() < 1.0 || (angle.abs() - 270.0).abs() < 1.0 {
                let m = media.as_mut()?;
                std::mem::swap(&mut m.width, &mut m.height);
            }
        } else if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_ascii_lowercase();
            match name.as_str() {
                "stereo_mode" | "stereo 3d" if inside => tag(&mut playback, track, &name, value.trim()),
                // 这些字段由封装器生成，实际时长和音画轨另行核对。
                "encoder" | "duration" | "major_brand" | "minor_version" | "compatible_brands"
                | "vendor_id" if metadata_indent.is_some() => {}
                "handler_name" if matches!(value.trim(), "VideoHandler" | "SoundHandler" | "SubtitleHandler" | "DataHandler") => {}
                _ if metadata_indent.is_some() || matches!(name.as_str(),
                    "title" | "description" | "comment" | "artist" | "author" | "copyright" | "creation_time" | "date") => {
                    tag(&mut notes, track, &name, value.trim());
                    continuation = true;
                }
                _ => {}
            }
        }
    }
    let seconds = seconds.filter(|s| *s > 0.0)?;
    let mut media = media?;
    media.audio = audio;
    media.subtitles = subtitles;
    media.video_tracks = video_tracks;
    media.attachments = attachments;
    media.chapters = chapters;
    if playback.count() > 0 { media.playback = Some(*playback.finalize().as_bytes()); }
    if notes.count() > 0 { media.annotation = Some(*notes.finalize().as_bytes()); }
    media.seconds = seconds as f32;
    media.kbps = (size as f64 * 8.0 / seconds / 1000.0) as f32;
    Some(media)
}

fn parse_stream(text: &str) -> Option<Media> {
    let codec = text.split([' ', ',']).next()?.to_string();
    // ffmpeg 把矩阵、原色、传递曲线写在像素格式后的括号里。普通 YUV 用有限范围，
    // RGB 用全范围和单位矩阵，互转时这些标志会自然改变，不代表指定了另一种显示色彩。
    let color_profile = text.match_indices('(').find_map(|(at, _)| {
        let format = text[..at].rsplit(',').next()?.trim();
        let rgb = ["gbr", "rgb", "bgr", "argb", "abgr"].iter().any(|p| format.starts_with(p));
        if !rgb && !["yuv", "nv", "p01", "gray", "uyvy", "yuyv"].iter().any(|p| format.starts_with(p)) { return None; }
        let colors = text[at+1..].split_once(')')?.0;
        let tags: Vec<_> = colors.split(',').map(str::trim).filter(|v| match *v {
            "tv" => rgb,
            "pc" => !rgb,
            "progressive" | "unknown" | "gbr/unknown/unknown" | "unknown/unknown/unknown" => false,
            _ => !v.is_empty(),
        }).collect();
        (!tags.is_empty()).then(|| *blake3::hash(tags.join(",").as_bytes()).as_bytes())
    });
    let words: Vec<&str> = text.split([' ', ',', '[', ']']).filter(|w| !w.is_empty()).collect();
    let (mut width, height) = words.iter().find_map(|w| {
        let (w, h) = w.split_once('x')?;
        let (w, h): (u32, u32) = (w.parse().ok()?, h.parse().ok()?);
        (w >= 8 && h >= 8).then_some((w, h))
    })?;
    // 有的视频像素不是正方形，按放出来的样子算宽度
    if let Some(at) = words.iter().position(|w| *w == "SAR") {
        if let Some((a, b)) = words.get(at + 1).and_then(|r| r.split_once(':')) {
            if let (Ok(a), Ok(b)) = (a.parse::<f64>(), b.parse::<f64>()) {
                if a > 0.0 && b > 0.0 {
                    width = (width as f64 * a / b).round() as u32;
                }
            }
        }
    }
    let fps = words.iter().position(|w| *w == "fps").and_then(|i| words[i.checked_sub(1)?].parse().ok()).unwrap_or(0.0);
    let video_alpha = words.iter().any(|s| ["yuva", "rgba", "argb", "bgra", "abgr", "gbrap", "ya8", "ya16", "ayuv", "vuya"]
        .iter().any(|prefix| s.starts_with(prefix)));
    Some(Media { width, height, codec, fps, video_alpha, color_profile, ..Default::default() })
}

/// 只给已通过抽样的候选补验。短片逐帧缩略，超出上限留给用户核对。
const FRAME_BYTES: usize = 24 * 16 * 3;
#[derive(Default)]
pub(crate) struct Overview {
    pixels: Vec<u8>,
    // 缩略前顺序记录每帧的微秒时间戳、持续时间和解码画面校验值。
    frames: Vec<(i64, Option<i64>, u32)>,
}

pub(crate) fn overview(path: &str, ctl: &Control) -> Result<Overview, VideoFail> {
    // 先统一颜色采样再缩放，避免 YUV420 与 YUV444 在缩略图上产生伪色差。
    let decoded = run(path, &["-v", "info", "-nostats", "-xerror"],
        &["-map", "0:V:0", "-frames:v", "1801", "-vf", "showinfo,format=gbrp,scale=24:16:flags=area,format=rgb24",
            "-fps_mode", "passthrough", "-threads", "1", "-f", "rawvideo", "-"], ctl)?;
    if !decoded.success || decoded.out.is_empty()
        || decoded.out.len() % FRAME_BYTES != 0 || decoded.out.len() > FRAME_BYTES * 1800 {
        return Err(VideoFail::Unreadable);
    }
    let mut frames = Vec::new();
    for line in String::from_utf8_lossy(&decoded.err).lines() {
        if !line.starts_with("[Parsed_showinfo_") || !line.contains(" pts_time:") { continue; }
        let tag = |name: &str| line.split_once(name)?.1.split_whitespace().next();
        let time = |name| tag(name)?.parse::<f64>().ok().filter(|t| t.is_finite()).map(|t| (t * 1e6).round() as i64);
        let stamp = time(" pts_time:").ok_or(VideoFail::Unreadable)?;
        let checksum = tag(" checksum:").and_then(|v| u32::from_str_radix(v, 16).ok()).ok_or(VideoFail::Unreadable)?;
        frames.push((stamp, time(" duration_time:"), checksum));
    }
    if frames.len() != decoded.out.len() / FRAME_BYTES { return Err(VideoFail::Unreadable); }
    Ok(Overview { pixels: decoded.out, frames })
}

/// 在声音定位附近检查完整、逐帧一致的片段。画面时标确定最终位置，
/// 避免声音记号舍入后的时差让按时间抽帧跳到下一帧。
pub(crate) fn exact_clip(short: &Overview, long: &Overview, offset: f32, seconds: f32) -> Option<crate::model::Part> {
    let first = short.frames.first()?;
    let last = short.frames.last()?;
    let span = (last.0 + last.1.unwrap_or_else(|| last.0 - short.frames[short.frames.len().saturating_sub(2)].0) - first.0) as f32 / 1e6;
    if short.frames.len() < 4 || span < seconds - 0.25 { return None; }
    let mut distinct = short.frames.iter().map(|f| f.2).take(64).collect::<Vec<_>>();
    distinct.sort_unstable();
    distinct.dedup();
    if distinct.len() < 4 { return None; }
    let target = first.0 + (offset * 1e6).round() as i64;
    let nearby = long.frames.partition_point(|f| f.0 < target - 80_000);
    for (start, candidate) in long.frames.iter().enumerate().skip(nearby).take_while(|(_, f)| f.0 <= target + 80_000) {
        if candidate.2 != first.2 { continue; }
        let Some(window) = long.frames.get(start..start + short.frames.len()) else { continue };
        if !short.frames.iter().zip(window).all(|(a, b)| {
            (a.0 - first.0).abs_diff(b.0 - candidate.0) <= 2_000 && a.2 == b.2
        }) {
            continue;
        }
        let end = start * FRAME_BYTES + short.pixels.len();
        if long.pixels.get(start * FRAME_BYTES..end) == Some(short.pixels.as_slice()) {
            return Some(crate::model::Part {
                from: first.0 as f32 / 1e6,
                at: candidate.0 as f32 / 1e6,
                seconds: span.min(seconds),
            });
        }
    }
    None
}

/// 从已定位的片段中扣掉明显不同的帧。按时间戳对齐，给声音定位及重编码保留少量误差。
pub(crate) fn clip_frames(short: &Overview, long: &Overview, parts: &[crate::model::Part]) -> Vec<crate::model::Part> {
    use crate::model::Part;
    let mut matched = Vec::new();
    for p in parts {
        let end = p.from + p.seconds;
        let mut start = p.from;
        let section = |from: f32, to: f32| Part { from, at: p.at + (from - p.from), seconds: to - from };
        for (i, &(time, duration, _)) in short.frames.iter().enumerate() {
            let from = time as f32 / 1e6;
            if from >= end { break; }
            let next = short.frames.get(i + 1).map_or(time + duration.unwrap_or(0), |f| f.0);
            let to = (next as f32 / 1e6).min(end);
            if to <= start { continue; }
            let at = time + ((p.at - p.from) * 1e6).round() as i64;
            let nearby = long.frames.partition_point(|f| f.0 < at - 100_000);
            fn image(o: &Overview, n: usize) -> &[u8] { &o.pixels[n * FRAME_BYTES..(n + 1) * FRAME_BYTES] }
            let same = long.frames.iter().enumerate().skip(nearby).take_while(|(_, f)| f.0 <= at + 100_000)
                .any(|(j, _)| image(short, i).iter().zip(image(long, j)).map(|(x, y)| x.abs_diff(*y) as usize).sum::<usize>() <= FRAME_BYTES * 25);
            if !same {
                if from > start { matched.push(section(start, from)); }
                start = to;
            }
        }
        if end > start { matched.push(section(start, end)); }
    }
    matched
}

/// 与八个初筛采样点共用同一时间区间位图。除了均差也关注局部明显变化。
pub(crate) fn different_intervals(a: &Overview, b: &Overview, same_size: bool) -> u8 {
    if a.frames.is_empty() || a.frames.len() != b.frames.len() { return u8::MAX; }
    let mut mask = 0;
    for (i, (x, y)) in a.pixels.chunks_exact(FRAME_BYTES).zip(b.pixels.chunks_exact(FRAME_BYTES)).enumerate() {
        let mut error = 0;
        let mut changed = 0;
        for (x, y) in x.iter().zip(y) {
            let d = x.abs_diff(*y) as usize;
            error += d;
            changed += usize::from(d > 45);
        }
        let (t, duration, sum) = a.frames[i];
        let (other_t, other_duration, other_sum) = b.frames[i];
        if error > FRAME_BYTES * 10 || changed >= 6 || t.abs_diff(other_t) > 1000
            || duration.zip(other_duration).is_some_and(|(left,right)| left.abs_diff(right)>1000)
            || (same_size && sum != other_sum) {
            mask |= 1 << (i * crate::look::MOMENTS / a.frames.len());
        }
    }
    mask
}

/// 两边的帧数、时刻已对齐。逐帧在较小一份的原尺寸核对局部，内存只保留当前一对。
pub(crate) fn resized_intervals(paths: [&str; 2], (w, h): (u32, u32), overview: &Overview, ctl: &Control) -> Result<u8, VideoFail> {
    if w == 0 || h == 0 || w.max(h) > 4096 { return Err(VideoFail::Unreadable); }
    let mut cmd = Command::new(tool().ok_or(VideoFail::NoTool)?);
    cmd.args(["-hide_banner", "-nostdin", "-v", "error", "-xerror", "-filter_complex_threads", "1"]);
    for path in paths {
        cmd.args(["-protocol_whitelist", "file", "-threads", "1", "-an", "-sn", "-dn", "-i"]).arg(verbatim(path));
    }
    // 叠放后每个平面都是两幅画面上下相接。亮度保持全范围，等亮度的标记还要看两路色度。
    let scale = format!("scale={w}:{h}:flags=area:out_range=full,format=yuv444p,setsar=1,settb=1/25,setpts=N");
    let graph = format!("[0:V:0]{scale}[a];[1:V:0]{scale}[b];[a][b]vstack=shortest=1[out]");
    cmd.args(["-filter_complex", &graph, "-map", "[out]", "-fps_mode", "passthrough", "-enc_time_base", "1/25",
        "-frames:v", "1801", "-threads", "1", "-f", "rawvideo", "-"]);
    let size = w as usize * h as usize;
    let mut pending = Vec::with_capacity(6 * size + 65536);
    let mut n = 0;
    let mut mask = 0u8;
    let count = overview.frames.len();
    let (_, ok, err) = pipe(&mut cmd, ctl, &mut |data| {
        pending.extend_from_slice(data);
        let full = pending.len() / (6 * size) * (6 * size);
        for frame in pending[..full].chunks_exact(6 * size) {
            if n < count {
                let bit = 1 << (n * crate::look::MOMENTS / count);
                // 运动边缘的重编码噪点比静态图片多，要求同一 16×16 小块内至少 20 个明显变化点。
                if mask & bit == 0 && frame.chunks_exact(2 * size).enumerate().any(|(channel, pair)|
                    crate::similar::resized_change(&pair[..size], &pair[size..], w as usize, h as usize, 20, channel != 0)) {
                    mask |= bit;
                }
            }
            n += 1;
        }
        pending.drain(..full);
    })?;
    if !ok || !err.is_empty() || n != count || !pending.is_empty() { return Err(VideoFail::Unreadable); }
    Ok(mask)
}

/// 第 `at` 秒的画面，拉伸成 w × h，每像素三个字节
pub fn frame(path: &str, at: f64, w: u32, h: u32, ctl: &Control) -> Result<Vec<u8>, VideoFail> {
    let wanted = w as usize * h as usize * 3;
    // 记录的时长有时比画面长一点，读不到就往前退
    for at in [at, (at - 1.0).max(0.0), at * 0.9] {
        let filter = format!("scale={w}:{h}:flags=area,format=rgb24");
        let output = run(
            path,
            &["-v", "error", "-ss", &format!("{at:.3}")],
            &["-map", "0:V:0", "-frames:v", "1", "-vf", &filter, "-f", "rawvideo", "-"],
            ctl,
        )?;
        if output.out.len() == wanted {
            return Ok(output.out);
        }
    }
    Err(VideoFail::Unreadable)
}

/// 几个视频各自某一刻的画面，都拉伸成 `side` 见方。一次全取出来，比一幅一幅取快好几倍
pub fn frames(moments: &[(&str, f64)], side: u32, ctl: &Control) -> Result<Vec<Vec<u8>>, VideoFail> {
    let mut args: Vec<OsString> = ["-v", "error"].map(OsString::from).to_vec();
    let mut graph = String::new();
    for (i, (path, at)) in moments.iter().enumerate() {
        args.extend(["-threads", "1", "-an", "-sn", "-ss", &format!("{at:.3}"), "-i"].map(OsString::from));
        args.push(verbatim(path).into());
        graph += &format!("[{i}:V:0]trim=end_frame=1,scale={side}:{side}:flags=area,format=rgb24,setsar=1,settb=1/25,setpts=0[f{i}];");
    }
    (0..moments.len()).for_each(|i| graph += &format!("[f{i}]"));
    graph += &format!("concat=n={}[o]", moments.len());
    args.extend(["-filter_complex", &graph, "-map", "[o]", "-fps_mode", "passthrough", "-f", "rawvideo", "-"].map(OsString::from));
    let output = run_args(&args, ctl)?;
    let one = (side * side * 3) as usize;
    if output.out.len() == one * moments.len() {
        return Ok(output.out.chunks_exact(one).map(<[u8]>::to_vec).collect());
    }
    // 有一幅取不到就分不清少的是哪幅，改成一幅一幅取
    moments.iter().map(|(path, at)| frame(path, *at, side, side, ctl)).collect()
}

/// 给界面看的画面，长边不超过 `edge`
pub fn preview(path: &str, media: &Media, at: f64, edge: u32, ctl: &Control) -> Result<Picture, VideoFail> {
    let scale = (edge as f64 / media.width.max(media.height) as f64).min(1.0);
    let small = |n: u32| ((n as f64 * scale).round() as u32).max(1);
    let (width, height) = (small(media.width), small(media.height));
    let rgb = frame(path, at, width, height, ctl)?;
    let pixels = rgb.chunks_exact(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect();
    Ok(Picture { width, height, full: (media.width, media.height), pixels })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_clip_uses_frame_times_near_the_audio_offset() {
        let overview = |first: u32, n: u32| Overview {
            pixels: (first..first + n).flat_map(|v| std::iter::repeat_n(v as u8, FRAME_BYTES)).collect(),
            frames: (0..n).map(|i| (i64::from(i) * 200_000, Some(200_000), i + first)).collect(),
        };
        let a = overview(10, 80);
        let b = overview(0, 200);
        let hit = exact_clip(&a, &b, 2.016, 16.0).unwrap();
        assert_eq!((hit.from, hit.at, hit.seconds), (0.0, 2.0, 16.0));
        assert!(exact_clip(&a, &b, 3.0, 16.0).is_none());
        let mut altered = overview(10, 80);
        altered.pixels[100] ^= 1;
        assert!(exact_clip(&altered, &b, 2.016, 16.0).is_none());
    }

    #[test]
    fn verify_stereo_layout_eye_order_and_recording_notes() {
        let info = |lang: &str, details: &str| parse(&format!("Duration: 00:00:02.00,\nStream #0:0({lang}): Video: ffv1, 640x480, 5 fps\n{details}"), 1).unwrap();
        let note = |s: &str| info("eng", s).annotation;
        assert_ne!(note(""), info("fra", "").annotation);
        for key in ["comment", "ARTIST", "author", "copyright", "creation_time", "title"] {
            assert_ne!(note(&format!("{key} : A")), note(&format!("{key} : B")));
        }
        assert_ne!(note("comment: a\n: b"), note("comment: a\n: c"));
        assert_ne!(note("title: A"), note("comment: A"));
        assert_eq!(note("encoder: FFmpeg"), note(""));
        let layout = |s| info("und", s).playback;
        assert_ne!(layout("stereo_mode: left_right"), layout("stereo_mode: top_bottom"));
        assert_ne!(layout("Stereo 3D: side by side"), layout("Stereo 3D: side by side (inverted)"));
    }

    #[test]
    fn song_info_is_understood() {
        let song = |s: &str| parse_song(s, 4_000_000, 0).unwrap();
        let s = song("Duration: 00:03:20.00, start: 0.0, bitrate: 330 kb/s\n  Stream #0:0: Audio: mp3 (mp3float), 44100 Hz, stereo, fltp, 320 kb/s\n  Stream #0:1: Video: png, rgb24, 600x600 (attached pic)");
        assert_eq!(s, Song { seconds: 200.0, kbps: 320.0, codec: "mp3".into(), lossless: false, tracks: 1, ..Default::default() });
        let s = song("Duration: 00:03:20.00, bitrate: 160 kb/s\n  Stream #0:0: Audio: flac, 44100 Hz, stereo, s16");
        assert!(s.lossless && s.kbps == 160.0);
        assert!(song("Stream #0:0[0x1](und): Audio: pcm_s16le ([1][0][0][0] / 0x0001), 44100 Hz, mono, s16, 705 kb/s").lossless);
        assert!(parse_song("Stream #0:0: Video: h264", 1, 0).is_none());
    }

    #[test]
    fn normal_pixel_conversion_preserves_the_display_settings_but_hdr_and_track_flags_do_not() {
        let color = |format| parse_stream(&format!("hevc, {format}, 480x270, 10 fps")).unwrap().color_profile;
        assert_eq!(color("yuv420p(progressive)"), color("gbrp(pc, gbr/unknown/unknown, progressive)"));
        assert_ne!(color("yuv420p(tv, unknown/bt709/unknown)"), color("yuv420p(tv, unknown/bt2020/unknown)"));
        assert_ne!(color("yuv420p(tv, unknown/unknown/bt709)"), color("yuv420p(tv, unknown/unknown/smpte2084)"));
        let flags = |a, b| parse(&format!("Duration: 00:00:10.00,\nStream #0:0: Video: hevc, 480x270, 10 fps\nStream #0:1: Audio: flac {a}\nStream #0:2: Audio: flac {b}"), 1).unwrap().playback;
        assert_ne!(flags("(default)", ""), flags("", "(default)"));
        assert_ne!(flags("(default)", ""), flags("(comment)", ""));
    }

    #[test]
    fn stream_info_is_understood() {
        let text = r"Input #0, mov,mp4,m4a,3gp,3g2,mj2, from 'a.mp4':
  Metadata:
    title           : 100x200 Stream #9 : Video: 假的
  Duration: 01:02:03.50, start: 0.000000, bitrate: 15512 kb/s
  Stream #0:0[0x1](und): Audio: aac (LC) (mp4a / 0x6134706D), 48000 Hz, stereo
  Stream #0:1[0x2](und): Video: hevc (Main) (hvc1 / 0x31637668), yuv420p(tv, bt709), 1920x1080 [SAR 1:1 DAR 16:9], 15510 kb/s, 29.97 fps, 30 tbr
    Side data:
      displaymatrix: rotation of -90.00 degrees
  Stream #0:2: Video: mjpeg (Baseline), yuvj420p(pc), 500x500, 90k tbr (attached pic)";
        let m = parse(text, 3_723_500 * 125).unwrap();
        assert_eq!((m.width, m.height, m.codec.as_str(), m.fps, m.seconds), (1080, 1920, "hevc", 29.97, 3723.5));
        assert_eq!(m.kbps, 1000.0);
        assert_eq!(m.video_tracks, 1);
        let dvd = parse("Duration: 00:00:10.00,\nStream #0:0: Video: mpeg2video (Main), yuv420p, 720x576 [SAR 64:45 DAR 16:9], 25 fps", 1).unwrap();
        assert_eq!((dvd.width, dvd.height), (1024, 576));
        assert!(parse("Duration: N/A, bitrate: N/A\nStream #0:0: Video: h264, yuv420p, 640x480, 25 fps", 1).is_none());
        assert!(parse("Duration: 00:03:00.00\nStream #0:0: Audio: mp3\nStream #0:1: Video: png, rgb24, 600x600 (attached pic)", 1).is_none());
    }
}
