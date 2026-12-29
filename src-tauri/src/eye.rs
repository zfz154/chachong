//! AI 看图：把一幅画面变成一串数，内容像的画面，数也接近。裁过、翻转、换了颜色的也认得出。
//!
//! 模型在单独的进程里跑（就是本程序自己，带上 `--eye`），坏了不影响主程序，扫完内存马上还回来。
//! 更要紧的是：微软的运行组件默认会把使用统计发给微软。只有在它启动之前设好 `ORT_DISABLE_TELEMETRY=1`
//! 才完全不发，所以由外面设好再启动，进程里没看到这个开关就拒绝加载。

use std::io::{BufReader, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::OnceLock;

/// 模型看的画面都是这么大，每像素三个字节
pub const SIDE: usize = 224;
/// 一幅画面变成这么多个数
pub const SIZE: usize = 384;
const PIXELS: usize = SIDE * SIDE * 3;
/// 一次最多送这么多幅
pub const BATCH: usize = 8;
const SWITCH: &str = "ORT_DISABLE_TELEMETRY";
const FLAG: &str = "--eye";
const NO_WINDOW: u32 = 0x0800_0000;
const BELOW_NORMAL: u32 = 0x0000_4000;

pub type Sight = Vec<f32>;

/// 模型和运行组件放在程序旁边的 `ai` 文件夹里；缺一个就不能用
fn parts() -> Option<(PathBuf, PathBuf)> {
    let near = |dir: &Path| {
        let (model, library) = (dir.join("dinov2-small.onnx"), dir.join("onnxruntime.dll"));
        (model.is_file() && library.is_file()).then_some((model, library))
    };
    let given = std::env::var_os("CHACHONG_AI_DIR").and_then(|d| near(Path::new(&d)));
    given.or_else(|| near(&std::env::current_exe().ok()?.parent()?.join("ai")))
}

pub fn ready() -> bool {
    static READY: OnceLock<bool> = OnceLock::new();
    *READY.get_or_init(|| parts().is_some())
}

/// 在单独的进程里等着看图；用完放掉就会退出
pub struct Eye {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Eye {
    pub fn open(threads: usize) -> Option<Eye> {
        let (model, library) = parts()?;
        // 测试和命令行工具里，自己不是主程序，要另外指定
        let program = std::env::var_os("CHACHONG_EYE").map(PathBuf::from).or_else(|| std::env::current_exe().ok())?;
        let mut child = Command::new(program)
            .arg(FLAG)
            .args([&model, &library])
            .arg(threads.to_string())
            .env(SWITCH, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(NO_WINDOW | BELOW_NORMAL)
            .spawn()
            .ok()?;
        let input = child.stdin.take()?;
        let output = BufReader::new(child.stdout.take()?);
        let mut eye = Eye { child, input, output };
        let mut hello = [0u8; 4];
        eye.output.read_exact(&mut hello).ok()?;
        (&hello == b"eye1").then_some(eye)
    }

    /// 几幅 224 × 224 的画面各变成一串数，长度都是 1
    pub fn see(&mut self, pictures: &[&[u8]]) -> std::io::Result<Vec<Sight>> {
        let mut out = Vec::with_capacity(pictures.len());
        for some in pictures.chunks(BATCH) {
            self.input.write_all(&(some.len() as u32).to_le_bytes())?;
            for p in some {
                assert_eq!(p.len(), PIXELS);
                self.input.write_all(p)?;
            }
            self.input.flush()?;
            let mut bytes = vec![0u8; some.len() * SIZE * 4];
            self.output.read_exact(&mut bytes)?;
            let numbers: Vec<f32> = bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
            out.extend(numbers.chunks_exact(SIZE).map(<[f32]>::to_vec));
        }
        Ok(out)
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for Eye {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// 两幅画面有多像：1 是一样，0 是没关系
pub fn alike(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(a, b)| a * b).sum()
}

/// 启动参数是叫自己来看图的，就只干这个，返回真
pub fn serve_if_asked() -> bool {
    let args: Vec<_> = std::env::args_os().collect();
    if args.len() != 5 || args[1] != FLAG {
        return false;
    }
    // 没关掉统计就不加载
    if std::env::var(SWITCH).as_deref() == Ok("1") {
        let threads = args[4].to_str().and_then(|t| t.parse().ok()).unwrap_or(1);
        if let Err(e) = serve(Path::new(&args[2]), Path::new(&args[3]), threads) {
            eprintln!("{e}");
        }
    }
    true
}

fn serve(model: &Path, library: &Path, threads: usize) -> Result<(), Box<dyn std::error::Error>> {
    let home = ort::init_from(library)?.with_telemetry(false).build()?;
    let mut session = ort::session::Session::builder(&home)?.with_intra_threads(threads)?.with_inter_threads(1)?.commit_from_file(model)?;
    let (mut input, mut output) = (std::io::stdin().lock(), std::io::stdout().lock());
    output.write_all(b"eye1")?;
    output.flush()?;
    // 模型是按这组平均值和起伏训练的
    let (mean, spread) = ([0.485f32, 0.456, 0.406], [0.229f32, 0.224, 0.225]);
    let mut count = [0u8; 4];
    while input.read_exact(&mut count).is_ok() {
        let count = u32::from_le_bytes(count) as usize;
        if count == 0 || count > BATCH {
            break;
        }
        let mut bytes = vec![0u8; count * PIXELS];
        input.read_exact(&mut bytes)?;
        let mut numbers = vec![0f32; bytes.len()];
        for (picture, out) in bytes.chunks_exact(PIXELS).zip(numbers.chunks_exact_mut(PIXELS)) {
            for (i, p) in picture.chunks_exact(3).enumerate() {
                for c in 0..3 {
                    out[c * SIDE * SIDE + i] = (p[c] as f32 / 255.0 - mean[c]) / spread[c];
                }
            }
        }
        let shape = [count, 3, SIDE, SIDE];
        let seen = session.run(ort::inputs!["pixel_values" => ort::value::TensorRef::from_array_view((shape, numbers.as_slice()))?])?;
        let (shape, seen) = seen["last_hidden_state"].try_extract_tensor::<f32>()?;
        let each = shape[1] as usize * SIZE;
        for one in seen.chunks_exact(each) {
            // 第一串是整幅画面的概括
            let one = &one[..SIZE];
            let length = one.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-6);
            for v in one {
                output.write_all(&(v / length).to_le_bytes())?;
            }
        }
        output.flush()?;
    }
    Ok(())
}
