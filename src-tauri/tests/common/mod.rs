//! 测试用的临时文件夹。放在用户主目录下，因为 AppData 和项目文件夹里的文件本来就不会自动勾选。
#![allow(dead_code)]

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime};

use chachong_lib::cache::Cache;
use chachong_lib::control::{Control, Progress};
use chachong_lib::model::{Mode, Snapshot};
use chachong_lib::scan::{scan, Failure, Request};
use chachong_lib::view::{build, Prefs, View};
use chachong_lib::winfs::{join, verbatim, ComThread};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER, STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET};

pub struct Lab {
    pub root: String,
}

impl Lab {
    pub fn new(name: &str) -> Lab {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let home = std::env::var("USERPROFILE").unwrap();
        let unique = format!("查重测试-临时-{}-{}-{name}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let root = join(&home, &unique);
        fs::create_dir_all(verbatim(&root)).unwrap();
        Lab { root }
    }

    pub fn path(&self, rel: &str) -> String {
        join(&self.root, &rel.replace('/', "\\"))
    }

    pub fn write(&self, rel: &str, data: &[u8]) -> String {
        let path = self.path(rel);
        let parent = &path[..path.rfind('\\').unwrap()];
        fs::create_dir_all(verbatim(parent)).unwrap();
        fs::File::create(verbatim(&path)).unwrap().write_all(data).unwrap();
        path
    }

    /// 把修改时间设成多少天以前
    pub fn age(&self, rel: &str, days: u64) {
        let file = fs::OpenOptions::new().write(true).open(verbatim(&self.path(rel))).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(days * 86_400)).unwrap();
    }

    pub fn exists(&self, rel: &str) -> bool {
        fs::symlink_metadata(verbatim(&self.path(rel))).is_ok()
    }

    pub fn junction(&self, link: &str, target: &str) {
        let done = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J", &self.path(link), &self.path(target)])
            .output()
            .unwrap();
        assert!(done.status.success(), "建联接失败");
    }

    pub fn try_scan(&self, mode: Mode, roots: &[&str], cache: &Cache) -> Result<Snapshot, Failure> {
        let request =
            Request { mode, roots: roots.iter().map(|r| self.path(r)).collect(), exclude: vec![], images: true, videos: true, clips: true, ai: false, docs: true, songs: true, setups: true };
        scan(&request, cache, &Control::default(), &Progress::default())
    }

    pub fn scan(&self, roots: &[&str]) -> Snapshot {
        self.try_scan(Mode::Find, roots, &memory()).unwrap()
    }

    pub fn compare(&self, a: &str, b: &str) -> Snapshot {
        self.try_scan(Mode::Compare, &[a, b], &memory()).unwrap()
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        fn clear_readonly(path: &PathBuf) {
            let Ok(meta) = fs::symlink_metadata(path) else { return };
            let mut p = meta.permissions();
            if p.readonly() {
                #[allow(clippy::permissions_set_readonly_false)]
                p.set_readonly(false);
                let _ = fs::set_permissions(path, p);
            }
            if meta.is_dir() && !meta.file_type().is_symlink() {
                for entry in fs::read_dir(path).into_iter().flatten().flatten() {
                    clear_readonly(&entry.path());
                }
            }
        }
        let root = verbatim(&self.root);
        clear_readonly(&root);
        let _ = fs::remove_dir_all(&root);
    }
}

/// 测试也必须能写入记录，和实际程序一样在删除之前持久化。
pub fn test_log_path(snapshot: &Snapshot) -> PathBuf {
    verbatim(&join(&snapshot.roots[0], "临时删除记录.csv"))
}

pub fn memory() -> Cache {
    Cache::open(std::path::Path::new(":memory:")).unwrap()
}

/// 每次都不一样的内容（同一个种子内容相同）
pub fn bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&seed.to_le_bytes());
    let mut out = vec![0; len];
    hasher.finalize_xof().fill(&mut out);
    out
}

pub fn view(snap: &Snapshot) -> View {
    build(snap, &Prefs::default())
}

/// 每组写成“相对路径”的列表，方便比较；勾选的前面带 x
pub fn describe(lab: &Lab, view: &View) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = view
        .groups
        .iter()
        .map(|g| {
            let mut list: Vec<String> = g
                .items
                .iter()
                .map(|i| {
                    let full = join(&view.dirs[i.dir as usize], &i.name);
                    let rel = full.strip_prefix(&lab.root).unwrap_or(&full).trim_start_matches('\\').replace('\\', "/");
                    format!("{}{rel}", if i.tick { "x " } else { "" })
                })
                .collect();
            list.sort();
            list
        })
        .collect();
    out.sort();
    out
}

/// 用 Windows 自带的编码器造图片；`pixels` 每像素三个字节：蓝、绿、红
pub fn encode_picture(container: &windows::core::GUID, w: u32, h: u32, pixels: &[u8]) -> windows::core::Result<Vec<u8>> {
    let _com = ComThread::enter();
    unsafe {
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = CreateStreamOnHGlobal(Default::default(), true)?;
        let encoder = factory.CreateEncoder(container, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut frame = None;
        encoder.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
        let frame = frame.unwrap();
        frame.Initialize(None)?;
        frame.SetSize(w, h)?;
        let bitmap = factory.CreateBitmapFromMemory(w, h, &GUID_WICPixelFormat24bppBGR, w * 3, pixels)?;
        frame.WriteSource(&bitmap, std::ptr::null())?;
        frame.Commit()?;
        encoder.Commit()?;
        let mut info = STATSTG::default();
        stream.Stat(&mut info, STATFLAG_NONAME)?;
        stream.Seek(0, STREAM_SEEK_SET, None)?;
        let mut out = vec![0u8; info.cbSize as usize];
        let mut read = 0;
        stream.Read(out.as_mut_ptr().cast(), out.len() as u32, Some(&mut read)).ok()?;
        Ok(out)
    }
}

/// 造一幅画面：同一个 `seed` 不管多大都是同一个场景，`time` 让里面的东西慢慢移动
pub fn scene(seed: u64, w: u32, h: u32, time: f32) -> Vec<u8> {
    let r: Vec<f32> = bytes(seed, 128).iter().map(|b| *b as f32 / 255.0).collect();
    let mut out = Vec::with_capacity((w * h * 3) as usize);
    for y in 0..h {
        for x in 0..w {
            let (u, v) = ((x as f32 + 0.5) / w as f32, (y as f32 + 0.5) / h as f32);
            let mut c = [r[0] * 160.0 + 60.0 * v, r[1] * 160.0 + 60.0 * u, r[2] * 160.0 + 40.0 * (1.0 - v)];
            for blob in r[8..].chunks_exact(8) {
                let (cx, cy) = (blob[0] + (blob[6] - 0.5) * time, blob[1] + (blob[7] - 0.5) * time);
                let (dx, dy) = ((u - cx) / (0.05 + blob[2] * 0.2), (v - cy) / (0.05 + blob[3] * 0.2));
                if dx * dx + dy * dy < 1.0 {
                    c = [blob[4] * 255.0, blob[5] * 255.0, blob[2] * 255.0];
                }
            }
            out.extend(c.map(|v| v.clamp(0.0, 255.0) as u8));
        }
    }
    out
}

pub fn jpg(seed: u64, w: u32, h: u32) -> Vec<u8> {
    encode_picture(&GUID_ContainerFormatJpeg, w, h, &scene(seed, w, h, 0.0)).unwrap()
}
