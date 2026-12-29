import { useRef } from "react";
import { pauseJob, stopJob, type Phase, type Progress, type Settings, type Status } from "../lib/api.ts";
import { count, duration, roughly, size } from "../lib/format.ts";

const STEPS: { phase: Phase; name: string; now: string }[] = [
  { phase: "listing", name: "清点文件", now: "正在清点文件" },
  { phase: "sampling", name: "初步比对", now: "正在初步比对" },
  { phase: "hashing", name: "完整比对", now: "正在从头到尾比对内容" },
  { phase: "images", name: "比较图片", now: "正在看图片的画面" },
  { phase: "videos", name: "比较视频", now: "正在看视频的画面" },
  { phase: "sounds", name: "找视频片段", now: "正在听视频的声音" },
  { phase: "songs", name: "听音乐", now: "正在听音乐" },
  { phase: "setups", name: "认安装包", now: "正在认安装包的版本" },
  { phase: "documents", name: "比较文档", now: "正在读文档里的文字" },
  { phase: "grouping", name: "整理结果", now: "正在整理结果" },
];

/** 这几步可以在设置里关掉 */
const OPTIONAL = { images: "images", videos: "videos", sounds: "clips", documents: "docs", songs: "songs", setups: "setups" } as const;
const UNITS = { images: "个图片", videos: "个视频", sounds: "个视频", documents: "个文档", songs: "个音乐", setups: "个安装包" } as const;
const optional = (phase: Phase): phase is keyof typeof OPTIONAL => phase in OPTIONAL;

/** 按这一阶段的平均速度估算还要多久；刚开始时估不准，先不说 */
export function useRemaining(progress: Progress | null): string | null {
  const start = useRef({ phase: "", seconds: 0 });
  if (!progress) return null;
  if (start.current.phase !== progress.phase) {
    start.current = { phase: progress.phase, seconds: progress.seconds };
  }
  const spent = progress.seconds - start.current.seconds;
  // 看画面时按个数算，别的按字节算
  const [done, total] = progress.total_bytes > 0 ? [progress.done_bytes, progress.total_bytes] : [progress.done, progress.total];
  if (spent < 4 || done === 0 || total === 0) return null;
  const left = ((total - done) * spent) / done;
  return left > 1 ? roughly(left) : null;
}

export function fraction(p: Progress): number | null {
  if (p.total_bytes > 0) return Math.min(1, p.done_bytes / p.total_bytes);
  if (p.total > 0) return Math.min(1, p.done / p.total);
  return null;
}

export function Bar({ value }: { value: number | null }) {
  return (
    <div
      className={value === null ? "bar unknown" : "bar"}
      role="progressbar"
      aria-valuenow={value === null ? undefined : Math.round(value * 100)}
    >
      <div style={{ width: `${(value ?? 0.3) * 100}%` }} />
    </div>
  );
}

export function ScanPanel({ status, settings }: { status: Status; settings: Settings }) {
  const progress = status.progress;
  const remaining = useRemaining(progress);
  // “细比”和“AI 看”跟在看图片、看视频后面各有一次，算在刚看完的那一步里
  const looking = useRef<Phase>("images");
  if (!progress) return null;
  if (optional(progress.phase)) looking.current = progress.phase;
  const phase = progress.phase === "matching" || progress.phase === "ai" ? looking.current : progress.phase;
  const steps = STEPS.filter(
    (s) => !optional(s.phase) || (settings.mode === "find" && settings[OPTIONAL[s.phase]] && (s.phase !== "sounds" || settings.videos)),
  );
  const at = steps.findIndex((s) => s.phase === phase);
  const value = fraction(progress);
  return (
    <section className="scan" aria-live="off">
      <h1>
        {status.stopping ? "正在停下…" : status.paused ? "已暂停" : `${progress.phase === "matching" ? "正在细比相似的" : progress.phase === "ai" ? `AI 正在看${looking.current === "images" ? "图片" : "视频"}` : (steps[at]?.now ?? "正在准备")}…`}
        {value !== null && <span className="percent">{Math.floor(value * 100)}%</span>}
      </h1>
      <Bar value={value} />
      <ol className="steps">
        {steps.map((step, i) => (
          <li key={step.phase} className={i < at ? "done" : i === at ? "now" : undefined}>
            {step.name}
          </li>
        ))}
      </ol>
      <dl>
        <dt>找到文件</dt>
        <dd>
          {count(progress.files_found)} 个，共 {size(progress.bytes_found)}
        </dd>
        {progress.phase === "hashing" && (
          <>
            <dt>已比对</dt>
            <dd>
              {size(progress.done_bytes)} / {size(progress.total_bytes)}（{count(progress.done)} / {count(progress.total)} 个）
            </dd>
          </>
        )}
        {progress.phase === "ai" && progress.total > 0 && (
          <>
            <dt>AI 已看</dt>
            <dd>
              {count(progress.done)} / {count(progress.total)} {looking.current === "images" ? "个图片" : "个视频"}
            </dd>
          </>
        )}
        {optional(progress.phase) && progress.total > 0 && (
          <>
            <dt>已看</dt>
            <dd>
              {count(progress.done)} / {count(progress.total)} {UNITS[progress.phase]}
            </dd>
          </>
        )}
        <dt>用时</dt>
        <dd>
          {duration(progress.seconds)}
          {remaining && !status.paused && `，还要${remaining}`}
        </dd>
        <dt>当前</dt>
        <dd className="current" title={progress.current}>
          {progress.current || "—"}
        </dd>
      </dl>
      <div className="scan-actions">
        <button disabled={status.stopping} onClick={() => pauseJob(!status.paused)}>
          {status.paused ? "继续" : "暂停"}
        </button>
        <button disabled={status.stopping} onClick={() => stopJob()}>
          停止
        </button>
      </div>
      <p className="muted">扫描只读取文件，不会改动。中途停下也没关系，读完的文件下次不用重读。</p>
    </section>
  );
}
