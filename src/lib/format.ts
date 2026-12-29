/** 和资源管理器一样按 1024 进位 */
export function size(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let value = bytes / 1024;
  let unit = 0;
  while (value >= 1000 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return `${value.toFixed(value >= 100 ? 0 : value >= 10 ? 1 : 2)} ${units[unit]}`;
}

export const count = (n: number) => n.toLocaleString("zh-CN");

const two = (n: number) => String(n).padStart(2, "0");

export function date(millis: number): string {
  // 有些文件没有正常的日期，系统会给出 1601 或 1980 年以前的值
  if (millis <= 0) return "日期不详";
  const d = new Date(millis);
  return `${d.getFullYear()}-${two(d.getMonth() + 1)}-${two(d.getDate())} ${two(d.getHours())}:${two(d.getMinutes())}`;
}

export function day(millis: number): string {
  return date(millis).slice(0, 10);
}

export function duration(seconds: number): string {
  const s = Math.max(0, Math.round(seconds));
  if (s < 60) return `${s} 秒`;
  if (s < 3600) return `${Math.floor(s / 60)} 分 ${s % 60} 秒`;
  return `${Math.floor(s / 3600)} 小时 ${Math.floor((s % 3600) / 60)} 分`;
}

/** 字数：350 字、12.3 万字 */
export const chars = (n: number) => (n < 10_000 ? `${count(n)} 字` : `${(n / 10_000).toFixed(1)} 万字`);

/** 视频里的时刻：3:05、1:02:03 */
export function clock(seconds: number): string {
  const s = Math.max(0, Math.floor(seconds));
  const [h, m] = [Math.floor(s / 3600), Math.floor((s % 3600) / 60)];
  return h > 0 ? `${h}:${two(m)}:${two(s % 60)}` : `${m}:${two(s % 60)}`;
}

/** 剩余时间只给个大概，说得太细反而一直跳 */
export function roughly(seconds: number): string {
  if (seconds < 60) return "不到 1 分钟";
  if (seconds < 3600) return `约 ${Math.ceil(seconds / 60)} 分钟`;
  return `约 ${Math.floor(seconds / 3600)} 小时 ${Math.ceil((seconds % 3600) / 60)} 分钟`;
}

export function fullPath(dir: string, name: string): string {
  if (!dir) return name;
  return dir.endsWith("\\") ? dir + name : `${dir}\\${name}`;
}

// 仅对 ASCII 做忽略大小写的界面匹配。Unicode 小写转换会将 K 和 K 等不同目录折叠。
// 实际起点的身份与包含关系由后端检查。
export const pathCase = (path: string) => path.replace(/[A-Z]+/g, (letters) => letters.toLowerCase());
const tidy = (path: string) => pathCase(path.replace(/\\+$/, ""));

export const samePath = (a: string, b: string) => tidy(a) === tidy(b);

/** a 在 b 里面（不含相同） */
export const isInside = (a: string, b: string) => tidy(a).startsWith(tidy(b) + "\\");
