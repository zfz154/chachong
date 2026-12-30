// 和后端打交道的全部入口。字段名与 src-tauri/src 里的结构一一对应。
import { invoke } from "@tauri-apps/api/core";

export type Mode = "find" | "compare";
export type Action = "recycle" | "delete";
export type Phase = "listing" | "sampling" | "hashing" | "grouping" | "removing" | "images" | "videos" | "matching" | "documents" | "sounds" | "ai" | "songs" | "setups";
/** 八个列表：内容相同的、看着像的图片、看着像的视频、从长视频里剪出来的片段、AI 认为像的、文字有很多相同的文档、同一首歌的不同版本、同一个软件的新旧安装包 */
export type Tab = "files" | "images" | "videos" | "clips" | "ai" | "docs" | "songs" | "setups";
export type Level = "strict" | "normal" | "loose";

export interface Settings {
  mode: Mode;
  roots: string[];
  /** 对比的两个文件夹：前一个保留，后一个清理 */
  compare: [string, string];
  priority: string[];
  exclude: string[];
  /** 扫描时要不要找相似的图片、视频、文档 */
  images: boolean;
  videos: boolean;
  /** 找片段要先看过视频，所以 videos 关着时不起作用 */
  clips: boolean;
  /** 用 AI 找裁过、翻转、调过色的；只看开着的图片、视频 */
  ai: boolean;
  docs: boolean;
  songs: boolean;
  setups: boolean;
  /** 多像才算相似 */
  level: Level;
}

export const FLAG = {
  program: 1,
  project: 2,
  appData: 4,
  hardLink: 8,
  noRecycle: 16,
  priority: 32,
  maybeSame: 64,
  runs: 128,
  stream: 256,
  format: 512,
  attributes: 1024,
  dirAttributes: 2048,
} as const;

export type Why =
  | "priority"
  | "best_quality"
  | "largest"
  | "most_text"
  | "newest"
  | "longest"
  | "best_sound"
  | "newest_version"
  | "oldest"
  | "plain_name"
  | "created_first"
  | "shortest_path"
  | "side_a"
  | "nothing";

/** 片段的一截：在片段里从哪开始、在长视频里从哪开始、多长，单位都是秒 */
export interface Part {
  from: number;
  at: number;
  seconds: number;
}

export interface Item {
  key: number;
  dir: number;
  name: string;
  mtime: number;
  flags: number;
  side: number;
  /** 默认要不要勾 */
  tick: boolean;
  /** 按规则应该留下的那一份 */
  keep: boolean;
  size: number;
  media?: {
    width: number; height: number; seconds: number; kbps: number; fps: number; codec: string;
    frames: number; audio: string[]; subtitles: string[]; video_tracks?: number;
    frame_ms?: number[]; cover?: boolean; loops?: number | null;
    video_alpha?: boolean; attachments?: boolean;
  };
  media_warning?: string | null;
  /** 和要留的那份有多像，0 到 100 */
  score?: number;
  /** 文档：字数、有多少字是要留的那份没有的、那份多出多少字 */
  text?: { chars: number; only: number; lacks: number };
  /** 视频片段：在长视频的什么位置、约有几秒长的里没有、画面是不是比长的清楚 */
  clip?: { parts: Part[]; missing: number; sharper: boolean };
  /** AI 找到的：翻转过、转了方向；是留下那份的一块（占百分之几）；或者反过来，留下的只是它的一块 */
  ai?: { mirrored: boolean; turned: boolean; part: number | null; more: number | null };
  /** 音乐：有几秒是要留的那份没有的、少几秒；音质比它好；曲子一样但录音不同 */
  song?: { seconds: number; kbps: number; codec: string; lossless: boolean; only: number; lacks: number; better: boolean; other: boolean; tracks?: number; track_warning?: string | null };
  /** 安装包：和要留的那份比是新是旧；主版本不同；文件名对不上 */
  setup?: { name: string; version: string; age: "older" | "same" | "newer" | "unknown"; major: boolean; renamed: boolean; machine_warning?: string };
}

export interface Group {
  size: number;
  items: Item[];
  saving: number;
  why: Why;
  /** 只展示、不归入本组处理的直接匹配 */
  related?: { item: Item; via: number; score: number }[];
  /** UI 临时集合。保留全部 items 核对保留对象，仅处理已显示且符合筛选的编号。 */
  scope?: ReadonlySet<number>;
}

export interface Stats {
  files: number;
  removed: number;
  folders: number;
  bytes: number;
  seconds: number;
  reused: number;
  read_bytes: number;
  links: number;
  excluded: number;
  sides: { files: number; matched: number; unchecked: number; unknown_dirs: number; streams: number }[];
  skipped: number;
  limited: boolean;
  /** 比过画面的个数；没比就是空的 */
  images: number | null;
  videos: number | null;
  /** 找片段时听过的视频，和其中没有声音的 */
  clips: number | null;
  silent: number;
  /** AI 看过的图片和视频；没看就是空的 */
  ai: number | null;
  no_ai: boolean;
  songs: number | null;
  setups: number | null;
  docs: number | null;
  excluded_docs: number;
  no_video_tool: boolean;
}

export interface Problem {
  path: string;
  reason: string;
}

export interface SavedTicks {
  finished: number;
  kept?: Partial<Record<Tab, number[]>>;
  checked?: Partial<Record<Tab, number[]>>;
  keys: number[];
  images: number[] | null;
  videos: number[] | null;
  clips: number[] | null;
  ai: number[] | null;
  docs: number[] | null;
  songs: number[] | null;
  setups: number[] | null;
}

export interface Result {
  id: number;
  mode: Mode;
  roots: string[];
  input_roots: string[];
  exclude: string[];
  finished: number;
  stats: Stats;
  skips: Problem[];
  dirs: string[];
  groups: Group[];
  images: Group[];
  videos: Group[];
  clips: Group[];
  ai: Group[];
  docs: Group[];
  songs: Group[];
  setups: Group[];
  ticks: SavedTicks | null;
}

export interface Progress {
  phase: Phase;
  step: Phase;
  steps: Phase[] | null;
  stage_seconds: number;
  preparing: boolean;
  files_found: number;
  bytes_found: number;
  done: number;
  total: number;
  done_bytes: number;
  total_bytes: number;
  current: string;
  seconds: number;
}

export type Finished =
  | { kind: "scanned"; seconds: number }
  | { kind: "scan_stopped" }
  | { kind: "scan_failed"; message: string }
  | {
      kind: "removed";
      action: Action;
      files: number;
      bytes: number;
      stopped: boolean;
      problems: Problem[];
      problem_count: number;
      no_recycle: number;
    }
  | { kind: "remove_failed"; message: string };

export interface Status {
  busy: "scan" | "remove" | null;
  paused: boolean;
  stopping: boolean;
  progress: Progress | null;
  finished: Finished | null;
  finished_id: number | null;
  result_id: number;
}

export interface Plan {
  token: number;
  /** 后端核准的实际删除项，已去掉无法处理的文件 */
  keys: number[];
  /** 相似项在本次方案中实际依赖的保留文件编号 */
  keepers: Record<number, number>;
  /** 按本次方案实际保留的文件重新核对 */
  setup_checks: Record<number, NonNullable<Item["setup"]>>;
  clip_warnings: Record<number, string>;
  media_checks: Record<number, {
    score: number;
    media_warning: string | null;
    ai: NonNullable<Item["ai"]> | null;
    song: NonNullable<Item["song"]> | null;
  }>;
  /** 未核实到主内容与所需附加数据均一致的备份 */
  last_copies: number[];
  blocked_count: number;
  summary: {
    files: number;
    bytes: number;
    places: { root: string; files: number; bytes: number; remote: boolean }[];
    no_recycle: number;
    guarded_only?: number;
    blocked: Problem[];
  };
}

export const getSettings = () => invoke<Settings>("get_settings");
export const saveSettings = (settings: Settings) => invoke<void>("save_settings", { settings });
export const checkFolder = (path: string) => invoke<string>("check_folder", { path });
export const checkFolders = (paths: string[]) => invoke<string[]>("check_folders", { paths });
export const clearCache = () => invoke<void>("clear_cache");
export const startScan = () => invoke<void>("start_scan");
export const jobStatus = () => invoke<Status>("job_status");
export const pauseJob = (paused: boolean) => invoke<void>("pause_job", { paused });
export const stopJob = () => invoke<void>("stop_job");
export const dismissFinished = (id: number) => invoke<void>("dismiss_finished", { id });
export const getResult = () => invoke<Result | null>("get_result");
export const saveTicks = (ticks: SavedTicks) => invoke<void>("save_ticks", { ticks });
export const exportResult = (path: string, ticks: SavedTicks) => invoke<void>("export_result", { path, ticks });
export interface Side {
  /** `only` 表示另一份没有的字 */
  pieces: { text: string; only: boolean }[];
  more: number;
}
export interface Whole {
  chars: number;
  only: number;
  chapters: string[];
}
export interface Difference {
  a: Whole;
  b: Whole;
  places: { chapter: string; before: string; a: Side; b: Side }[];
  more_places: number;
  /** 文字都有，只是断句或顺序不同的地方 */
  moved: number;
}
export const compareTexts = (a: number, b: number) => invoke<Difference>("compare_texts", { a, b });
export const openItem = (key: number) => invoke<void>("open_item", { key });
export const revealItem = (key: number) => invoke<void>("reveal_item", { key });
export const planRemove = (category: Tab, keys: number[], action: Action, resultId: number) =>
  invoke<Plan>("plan_remove", { category, keys, action, resultId });
export const startRemove = (token: number) => invoke<void>("start_remove", { token });
export const openLog = () => invoke<void>("open_log");
