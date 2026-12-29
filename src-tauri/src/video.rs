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

/// 首轨按双声道读取，保留差分摘要。左右反相时直接取左声道，避免把录音误作静音。
pub fn sound(path: &str, ctl: &Control, feed: &mut dyn FnMut(&[u8])) -> Result<Option<crate::model::Hash>, VideoFail> {
    // 声音比画面晚开始的，前面补上静音，时刻才对得上画面
    let args = ["-map", "0:a:0?", "-af", "aresample=async=1:first_pts=0", "-ac", "2", "-ar", &crate::sound::RATE.to_string(), "-f", "s16le", "-"];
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
    let (heard, _, complaint) = stream(path, true, &args, ctl, &mut |bytes| {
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
fn stream(path: &str, audio_only: bool, args: &[&str], ctl: &Control, feed: &mut dyn FnMut(&[u8])) -> Result<(bool, bool, String), VideoFail> {
    let tool = tool().ok_or(VideoFail::NoTool)?;
    let mut cmd = Command::new(tool);
    cmd
        .args(["-hide_banner", "-nostdin", "-v", "error", "-protocol_whitelist", "file", "-threads", "1", "-vn", "-dn"])
        .args(if audio_only { &["-sn"][..] } else { &["-copyts", "-xerror"][..] })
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

/// 比对所有内嵌音轨、字幕轨的编码参数、数据包和时间戳。逐行汇总，不把长片的所有时间点留在内存里。
pub(crate) fn check_tracks(path: &str, media: &mut Media, ctl: &Control) -> Result<(), VideoFail> {
    let count = media.audio.len() + media.subtitles.len();
    if count == 0 {
        return Ok(());
    }
    let args = ["-map", "0:a?", "-map", "0:s?", "-c", "copy", "-f", "framehash", "-hash", "sha256", "-"];
    let mut tracks = vec![(blake3::Hasher::new(), false); count];
    let mut partial = Vec::new();
    let mut valid = true;
    let result = stream(path, false, &args, ctl, &mut |data| {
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
                if let Some((hash, data_seen)) = tracks.get_mut(n) {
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
        Ok((true, true, err)) if valid && err.is_empty() && partial.is_empty() && tracks.iter().all(|(_, seen)| *seen) => {
            media.track_hashes = tracks.into_iter().map(|(h, _)| h.finalize().to_hex().to_string()).collect();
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
    // 备用音轨和字幕能把容器时长拉长。只走首条非封面视频流，按其末包时刻取样。
    if media.audio.len() > 1 || !media.subtitles.is_empty() || media.video_tracks > 1 {
        match run(path, &["-v", "error", "-nostats"], &["-map", "0:V:0", "-c", "copy", "-f", "null", "-", "-progress", "pipe:1"], ctl) {
            Err(VideoFail::Cancelled) => return Err(VideoFail::Cancelled),
            Ok(out) if out.success => {
                let time = String::from_utf8_lossy(&out.out).lines().rev()
                    .find_map(|s| s.strip_prefix("out_time_us=")?.parse::<u64>().ok());
                if let Some(us) = time.filter(|&v| v > 0) {
                    // 有 B 帧的流最后的解码时刻可能比显示时刻稍早。
                    let end = us as f32 * 1e-6;
                    if media.seconds - end > (2.0 / media.fps.max(1.0)).max(0.2) {
                        media.seconds = end;
                        media.kbps = size as f32 * 8.0 / end / 1000.0;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(media)
}

/// 音乐的编码和码率。封面图不算在码率里
pub fn probe_song(path: &str, size: u64, ctl: &Control) -> Result<Song, VideoFail> {
    let output = run(path, &[], &[], ctl)?;
    parse_song(&String::from_utf8_lossy(&output.err), size).ok_or(VideoFail::Unreadable)
}

fn parse_song(text: &str, size: u64) -> Option<Song> {
    let lines = || text.lines().map(str::trim);
    let seconds = lines()
        .find_map(|l| l.strip_prefix("Duration: "))
        .and_then(|l| l.split(',').next()?.split(':').try_fold(0.0, |t, p| Some(t * 60.0 + p.trim().parse::<f32>().ok()?)))
        .unwrap_or(0.0);
    let mut streams = lines().filter(|l| l.starts_with("Stream #")).filter_map(|l| l.split_once(": Audio: ").map(|(_, info)| info));
    let stream = streams.next()?;
    let tracks = 1 + streams.count() as u32;
    let codec = stream.split([' ', ',']).next()?.to_string();
    let written = stream.split(',').find_map(|p| p.trim().split_once(" kb/s")?.0.parse::<f32>().ok());
    let kbps = written.unwrap_or(if seconds > 0.0 { size as f32 * 8.0 / seconds / 1000.0 } else { 0.0 });
    let lossless = codec.starts_with("pcm_") || codec.starts_with("dsd_") || ["flac", "alac", "ape", "wavpack", "tta", "tak", "wmalossless", "mlp", "truehd"].contains(&codec.as_str());
    Some(Song { seconds, kbps, codec, lossless, tracks, side_signal: None })
}

fn parse(text: &str, size: u64) -> Option<Media> {
    let mut seconds = None;
    let mut media: Option<Media> = None;
    let (mut audio, mut subtitles) = (Vec::new(), Vec::new());
    let mut video_tracks = 0;
    let mut attachments = false;
    let mut chapters = false;
    let mut inside = false;
    for line in text.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("Duration: ") {
            let mut total = 0.0;
            for part in rest.split(',').next()?.split(':') {
                total = total * 60.0 + part.trim().parse::<f64>().ok()?;
            }
            seconds.get_or_insert(total);
        } else if line.starts_with("Chapter #") {
            chapters = true;
        } else if line.starts_with("Stream #") {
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
                media = Some(parse_stream(line.split_once(": Video: ")?.1)?);
            }
        } else if inside && line.to_ascii_lowercase().contains("alpha_mode") && line.ends_with('1') {
            media.as_mut()?.video_alpha = true;
        } else if inside && line.contains("rotation of ") {
            let angle: f64 = line.split("rotation of ").nth(1)?.split_whitespace().next()?.parse().ok()?;
            if (angle.abs() - 90.0).abs() < 1.0 || (angle.abs() - 270.0).abs() < 1.0 {
                let m = media.as_mut()?;
                std::mem::swap(&mut m.width, &mut m.height);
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
    media.seconds = seconds as f32;
    media.kbps = (size as f64 * 8.0 / seconds / 1000.0) as f32;
    Some(media)
}

fn parse_stream(text: &str) -> Option<Media> {
    let codec = text.split([' ', ',']).next()?.to_string();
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
    Some(Media { width, height, codec, fps, video_alpha, ..Default::default() })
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
    let scale = format!("scale={w}:{h}:flags=area,format=gray,setsar=1,settb=1/25,setpts=N");
    let graph = format!("[0:V:0]{scale}[a];[1:V:0]{scale}[b];[a][b]vstack=shortest=1[out]");
    cmd.args(["-filter_complex", &graph, "-map", "[out]", "-fps_mode", "passthrough", "-enc_time_base", "1/25",
        "-frames:v", "1801", "-threads", "1", "-f", "rawvideo", "-"]);
    let size = w as usize * h as usize;
    let mut pending = Vec::with_capacity(2 * size + 65536);
    let mut n = 0;
    let mut mask = 0u8;
    let count = overview.frames.len();
    let (_, ok, err) = pipe(&mut cmd, ctl, &mut |data| {
        pending.extend_from_slice(data);
        let full = pending.len() / (2 * size) * (2 * size);
        for pair in pending[..full].chunks_exact(2 * size) {
            if n < count {
                let bit = 1 << (n * crate::look::MOMENTS / count);
                // 运动边缘的重编码噪点比静态图片多，要求同一 16×16 小块内至少 20 个明显变化点。
                if mask & bit == 0 && crate::similar::resized_change(&pair[..size], &pair[size..], w as usize, h as usize, 20) {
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
    fn song_info_is_understood() {
        let song = |s: &str| parse_song(s, 4_000_000).unwrap();
        let s = song("Duration: 00:03:20.00, start: 0.0, bitrate: 330 kb/s\n  Stream #0:0: Audio: mp3 (mp3float), 44100 Hz, stereo, fltp, 320 kb/s\n  Stream #0:1: Video: png, rgb24, 600x600 (attached pic)");
        assert_eq!(s, Song { seconds: 200.0, kbps: 320.0, codec: "mp3".into(), lossless: false, tracks: 1, side_signal: None });
        let s = song("Duration: 00:03:20.00, bitrate: 160 kb/s\n  Stream #0:0: Audio: flac, 44100 Hz, stereo, s16");
        assert!(s.lossless && s.kbps == 160.0);
        assert!(song("Stream #0:0[0x1](und): Audio: pcm_s16le ([1][0][0][0] / 0x0001), 44100 Hz, mono, s16, 705 kb/s").lossless);
        assert!(parse_song("Stream #0:0: Video: h264", 1).is_none());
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
