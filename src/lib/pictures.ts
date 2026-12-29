// 图片预览的读取：同时只读几张，滚过去看不见的就不读了
import { invoke } from "@tauri-apps/api/core";

export interface Picture {
  image: ImageData;
  /** 原图的宽和高 */
  width: number;
  height: number;
}

const AT_ONCE = 4;
/** 小图留在内存里的张数，每张约 70 KB */
const KEEP = 500;

let running = 0;
const waiting: (() => void)[] = [];
const kept = new Map<string, Picture | string>();

async function read(key: number, edge: number, part: number | null, frame: number): Promise<Picture> {
  const data = await (part === null
    ? invoke<ArrayBuffer>("load_picture", { key, edge, frame })
    : invoke<ArrayBuffer>("load_frame", { key, part, edge }));
  const [w, h, width, height] = new Uint32Array(data, 0, 4);
  return { image: new ImageData(new Uint8ClampedArray(data, 16), w, h), width, height };
}

/**
 * 读一张图；`part` 不为空时，读视频在这个位置（0 到 1）的画面。结果是图片，或者一句读不出来的原因。
 * `scan` 是哪次扫描：重新扫描后编号会重复使用，不能拿到上次的图。
 * 返回一个函数，不再需要时调用。
 */
export function request(scan: number, key: number, edge: number, part: number | null, done: (result: Picture | string) => void, frame = 0): () => void {
  const id = `${scan}/${key}/${edge}/${part}/${frame}`;
  const ready = kept.get(id);
  if (ready !== undefined) {
    done(ready);
    return () => {};
  }
  let wanted = true;
  const start = async () => {
    running += 1;
    const result = await read(key, edge, part, frame).catch((e: unknown) => String(e));
    running -= 1;
    if (edge <= 200) {
      kept.set(id, result);
      if (kept.size > KEEP) kept.delete(kept.keys().next().value!);
    }
    if (wanted) done(result);
    // 后来的先读：用户刚滚到的地方最着急
    if (running < AT_ONCE) waiting.pop()?.();
  };
  const run = () => void start();
  if (running < AT_ONCE) run();
  else waiting.push(run);
  return () => {
    wanted = false;
    const at = waiting.indexOf(run);
    if (at >= 0) waiting.splice(at, 1);
  };
}
