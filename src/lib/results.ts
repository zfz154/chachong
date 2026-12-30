// 筛选、排序和勾选的规则。都是不碰界面的纯计算，测试在 results.test.ts。
import type { Group, Item, Mode, Part, Plan, Result, SavedTicks, Tab } from "./api.ts";
import { duration, fullPath, pathCase } from "./format.ts";

// ---------- 类型 ----------

export type Kind = "image" | "video" | "audio" | "document" | "archive" | "program" | "other";

export const KIND_NAMES: Record<Kind, string> = {
  image: "图片",
  video: "视频",
  audio: "音乐",
  document: "文档",
  archive: "压缩包",
  program: "程序",
  other: "其他",
};

const EXTENSIONS: Record<Exclude<Kind, "other">, string> = {
  image: "jpg jpeg jfif png apng gif bmp webp heic heif avif tif tiff svg ico raw cr2 cr3 nef arw dng orf rw2 psd ai",
  video: "mp4 mkv avi mov wmv flv ts m2ts mts webm m4v mpg mpeg rmvb rm 3gp vob f4v",
  audio: "mp3 flac wav aac m4a ogg oga ape wma opus dsf dff aiff aif wv tta tak mka mid amr",
  document: "doc docx xls xlsx xlsm ppt pptx pdf txt md csv rtf odt ods odp epub mobi azw3 wps et dps",
  archive: "zip rar 7z tar gz tgz bz2 xz zst iso",
  program: "exe msi msix msixbundle appx appxbundle apk xapk dll sys jar bat cmd ps1 vbs com scr",
};

const KIND_OF = new Map<string, Kind>(
  (Object.entries(EXTENSIONS) as [Kind, string][]).flatMap(([kind, list]) =>
    list.split(" ").map((ext) => [ext, kind] as [string, Kind]),
  ),
);

export function extension(name: string): string {
  const dot = name.lastIndexOf(".");
  return dot > 0 ? name.slice(dot + 1).toLowerCase() : "";
}

export const kindOf = (name: string): Kind => KIND_OF.get(extension(name)) ?? "other";

/** 列表里能不能带小图：图片，或者视频里的一帧 */
export function pictureOf(name: string): "image" | "video" | null {
  const kind = kindOf(name);
  return kind === "image" || kind === "video" ? kind : null;
}

// ---------- 筛选和排序 ----------

export type Category = Tab | "skips";

export const TABS: Tab[] = ["files", "images", "videos", "clips", "ai", "songs", "setups", "docs"];

/** 这几个列表从不自动勾选，全由用户看过再定 */
export const neverTicked = (tab: Tab) => tab !== "files" && tab !== "images" && tab !== "videos";

export const groupsOf = (result: Result, tab: Tab): Group[] => (tab === "files" ? result.groups : result[tab]);
export type Sort = "saving" | "size" | "copies" | "name";

export interface Filter {
  category: Category;
  text: string;
  kind: Kind | "all";
  minSize: number;
  sort: Sort;
}

export const NO_FILTER: Filter = { category: "files", text: "", kind: "all", minSize: 0, sort: "saving" };

export function visibleGroups(result: Result, f: Filter): Group[] {
  // 单个空格分隔关键词。连续空格是文件名的一部分，整段按原样查找。
  const query = pathCase(f.text);
  const absolute = /^(?:[a-z]:\\|\\\\)/.test(query);
  const words = absolute || query.includes("  ") ? [query] : query.split(/\s+/).filter(Boolean);
  const dirs = words.length ? result.dirs.map(pathCase) : [];
  if (f.category === "skips") return [];
  const groups = groupsOf(result, f.category);
  // 粘贴完整路径时，末尾空格也是名字的一部分。仍支持用目录或半截路径搜索。
  const exactPath = (i: Item) => fullPath(dirs[i.dir], pathCase(i.name)) === query;
  const exact = absolute && (query.endsWith(" ") || groups.some((g) =>
    g.items.some(exactPath) || g.related?.some((r) => exactPath(r.item))));
  const kind = f.category === "files" ? f.kind : "all";
  const matches = (i: Item) => {
    if (i.size < f.minSize || (kind !== "all" && kindOf(i.name) !== kind)) return false;
    if (!words.length) return true;
    if (exact) return exactPath(i);
    const path = fullPath(dirs[i.dir], pathCase(i.name));
    return words.every((w) => path.includes(w));
  };
  const shown: Group[] = [];
  for (const g of groups) {
    if (!words.length && !f.minSize && kind === "all") {
      shown.push(g);
      continue;
    }
    const hits = g.items.filter(matches);
    const related = g.related?.filter((r) => matches(r.item));
    if (!hits.length && !related?.length) continue;
    if (hits.length === g.items.length && related?.length === g.related?.length) shown.push(g);
    else shown.push({ ...g, scope: new Set(hits.map((i) => i.key)), related });
  }
  const name = new Intl.Collator("zh-CN", { numeric: true });
  switch (f.sort) {
    case "saving":
      return shown; // 后端就是按这个顺序给的
    case "size":
      return shown.sort((a, b) => b.size - a.size);
    case "copies":
      return shown.sort((a, b) => b.items.length - a.items.length);
    case "name":
      return shown.sort((a, b) => name.compare(a.items[0].name, b.items[0].name));
  }
}

export const inScope = (group: Group, key: number) => !group.scope || group.scope.has(key);
export const targets = (group: Group) => group.scope ? group.items.filter((i) => group.scope!.has(i.key)) : group.items;
export const targetKeys = (group: Group) => targets(group).map((i) => i.key);

/** 筛选后保留一份可供比较的参照。参照行不参与勾选、批量操作和删除。 */
export function comparisonItems(group: Group): Item[] {
  if (!group.scope) return group.items;
  const selected = targets(group);
  if (!selected.length) return [];
  if (!group.scope.has(group.items[0].key)) selected.unshift(group.items[0]);
  else if (selected.length === 1 && group.items[1]) selected.push(group.items[1]);
  return selected;
}

/** 每页固定显示默认参照，点击的那份放在首页紧邻参照的位置。 */
export function previewPage(group: Group, start: number | undefined, page: number) {
  const items = comparisonItems(group);
  const rest = items.slice(1);
  const selected = rest.findIndex((i) => i.key === start);
  if (selected > 0) rest.unshift(...rest.splice(selected, 1));
  const perPage = 11;
  const pages = Math.max(1, Math.ceil(rest.length / perPage));
  const from = Math.min(page, pages - 1) * perPage;
  return { shown: [items[0], ...rest.slice(from, from + perPage)], pages, total: items.length };
}

// ---------- 勾选 ----------

export type Ticks = ReadonlySet<number>;
/** 几个列表各勾各的，互不影响 */
type Edits = Partial<Record<Tab, Ticks>>;
export type AllTicks = Record<Tab, Ticks> & { kept?: Edits; checked?: Edits };

export const NO_TICKS: AllTicks = { files: new Set(), images: new Set(), videos: new Set(), clips: new Set(), ai: new Set(), docs: new Set(), songs: new Set(), setups: new Set() };

function inferEdits(groups: Group[], ticks: Ticks, keep: Set<number>, check: Set<number>) {
  for (const group of groups) for (const item of group.items) {
    if (item.tick && !ticks.has(item.key)) keep.add(item.key);
    if (!item.tick && ticks.has(item.key)) check.add(item.key);
  }
}

/** 手工决定只影响对应的文件。换优先目录或档位后，其余文件始终采用最新建议。 */
function applyEdits(groups: Group[], keep: Ticks, check: Ticks, mode?: Mode): Ticks {
  const active = new Set<number>();
  for (const group of groups) {
    const allowed = (i: Item) => (mode !== "compare" || i.side === 1) && !keep.has(i.key);
    const chosen = group.items.filter((i) => allowed(i) && (check.has(i.key) || i.tick));
    // 删掉或隐藏原保留件后，冲突的勾选不能把新组删空。
    const all = chosen.length === group.items.length;
    for (const i of chosen) if (!all || i.tick) active.add(i.key);
  }
  return active;
}

/** 手动保留和手动勾选跟随本次扫描，跨模式、档位、重启仍能区分自动建议。 */
export function chooseTicks(before: Result | null, ticks: AllTicks, next: Result | null): AllTicks {
  if (!next) return NO_TICKS;
  const same = before?.finished === next.finished && before.mode === next.mode;
  const edits = same ? ticks : next.ticks;
  const kept: Edits = {};
  const checked: Edits = {};
  const chosen: AllTicks = { ...NO_TICKS, kept, checked };
  for (const tab of TABS) {
    const groups = groupsOf(next, tab);
    const keep = new Set(edits?.kept?.[tab]);
    const check = new Set(edits?.checked?.[tab]);
    if (edits && (!edits.checked || !edits.kept)) {
      // 旧记录缺映射时按实际勾选恢复，保留另一映射中暂时不显示的手工决定。
      const saved = next.ticks && (tab === "files" ? next.ticks.keys : next.ticks[tab]);
      const previous = same ? groupsOf(before!, tab) : groups;
      const active = same ? ticks[tab] : saved && restoreTicks(groups, saved);
      if (active) {
        for (const g of previous) for (const i of g.items) {
          if (active.has(i.key)) keep.delete(i.key);
          else check.delete(i.key);
        }
        inferEdits(previous, active, keep, check);
      }
    }
    if (keep.size) kept[tab] = keep;
    if (check.size) checked[tab] = check;
    chosen[tab] = applyEdits(groups, keep, check, next.mode);
  }
  return chosen;
}

/** “恢复默认”仅清除当前可见项的手工决定。 */
export function editTicks(all: AllTicks, tab: Tab, next: Ticks, keys: Iterable<number>, defaults = false): AllTicks {
  const keep = new Set(all.kept?.[tab]);
  const check = new Set(all.checked?.[tab]);
  for (const key of keys) {
    if (defaults || next.has(key)) keep.delete(key);
    else keep.add(key);
    if (defaults || !next.has(key)) check.delete(key);
    else check.add(key);
  }
  return { ...all, [tab]: next, kept: { ...all.kept, [tab]: keep }, checked: { ...all.checked, [tab]: check } };
}

const saveEdits = (edits?: Edits) =>
  Object.fromEntries(TABS.filter((tab) => edits?.[tab]?.size).map((tab) => [tab, [...edits![tab]!]]));

export const toSave = (finished: number, ticks: AllTicks): SavedTicks => ({
  finished,
  kept: saveEdits(ticks.kept),
  ...(ticks.checked && { checked: saveEdits(ticks.checked) }),
  keys: [...ticks.files],
  images: [...ticks.images],
  videos: [...ticks.videos],
  clips: [...ticks.clips],
  ai: [...ticks.ai],
  docs: [...ticks.docs],
  songs: [...ticks.songs],
  setups: [...ticks.setups],
});

/** 这一组现在有没有一份会留下 */
export function hasSurvivor(group: Group, ticks: Ticks): boolean {
  return group.items.some((i) => !ticks.has(i.key));
}

/** 勾上或去掉一份；会把整组都勾掉时返回 null */
export function toggle(group: Group, ticks: Ticks, key: number, mode?: Mode): Ticks | null {
  if (!inScope(group, key)) return ticks;
  if ((mode === "compare" || group.why === "side_a") && group.items.find((i) => i.key === key)?.side !== 1) return ticks;
  const next = new Set(ticks);
  if (!next.delete(key)) next.add(key);
  return hasSurvivor(group, next) ? next : null;
}

/** 只留这一份，同组其余的都勾上 */
export function keepOnly(group: Group, ticks: Ticks, key: number, mode?: Mode): Ticks {
  if (mode === "compare" || group.why === "side_a" || !inScope(group, key)) return ticks;
  const next = new Set(ticks);
  for (const item of targets(group)) next.add(item.key);
  next.delete(key);
  return next;
}

export function untick(groups: Group[], ticks: Ticks): Ticks {
  const next = new Set(ticks);
  for (const group of groups) for (const item of targets(group)) next.delete(item.key);
  return next;
}

export function applyDefaults(groups: Group[], ticks: Ticks): Ticks {
  const next = new Set(ticks);
  for (const group of groups) {
    for (const item of targets(group)) {
      if (item.tick) next.add(item.key);
      else next.delete(item.key);
    }
    // 筛选外如果已经手工勾选了默认保留项，恢复当前可见部分也不能把整组勾光。
    if (group.scope?.size && !hasSurvivor(group, next)) {
      const left = targets(group).find((i) => !ticks.has(i.key));
      if (left) next.delete(left.key);
    }
  }
  return next;
}

/** 恢复可见默认时，为防整组全删而实际留下的文件也必须随勾选一起保存。 */
export function resetVisible(all: AllTicks, tab: Tab, groups: Group[]): AllTicks {
  const next = applyDefaults(groups, all[tab]);
  const items = groups.flatMap(targets);
  const reset = editTicks(all, tab, next, items.map((i) => i.key), true);
  const preserved = items.filter((i) => i.tick && !next.has(i.key));
  return preserved.length ? editTicks(reset, tab, next, preserved.map((i) => i.key)) : reset;
}

/** 上次保存的勾选，去掉已经不在列表里的，也不允许哪一组被全部勾上 */
export function restoreTicks(groups: Group[], saved: number[]): Ticks {
  const wanted = new Set(saved);
  const next = new Set<number>();
  for (const group of groups) {
    const chosen = group.items.filter((i) => wanted.has(i.key));
    if (chosen.length === group.items.length) continue;
    for (const item of chosen) next.add(item.key);
  }
  return next;
}

/** 没有单独的手工记录时，按上次界面与默认值的差异推断。 */
export function mergeTicks(before: Group[], ticks: Ticks, after: Group[]): Ticks {
  const keep = new Set<number>();
  const check = new Set<number>();
  inferEdits(before, ticks, keep, check);
  return applyEdits(after, keep, check);
}

/**
 * 勾了要删的文档里，有几份的文字不能保证留下的那些里都有。
 * 每份只和默认要留的那份直接比过，那份也要删时就不敢说有。
 */
export function losingText(groups: Group[], ticks: Ticks, keepers?: Plan["keepers"]): number {
  let n = 0;
  for (const group of groups) {
    const kept = group.items.find((i) => i.keep);
    const left = group.items.filter((i) => !ticks.has(i.key));
    for (const item of group.items) {
      if (!ticks.has(item.key)) continue;
      const safe = item.keep
        ? left.some((i) => (!keepers || keepers[item.key] === i.key) && i.text?.lacks === 0)
        : kept && !ticks.has(kept.key) && (!keepers || keepers[item.key] === kept.key) && item.text?.only === 0;
      if (!safe) n += 1;
    }
  }
  return n;
}

/** 勾了要删的视频里，有几个的内容不能保证还在：长的那份也要删、有几秒长的里没有，或者它更清楚 */
export function losingClips(groups: Group[], ticks: Ticks): number {
  let n = 0;
  for (const group of groups) {
    const kept = !ticks.has(group.items[0].key);
    for (const item of group.items) {
      if (ticks.has(item.key) && !(kept && item.clip && item.clip.missing === 0 && !item.clip.sharper && !item.media_warning)) n += 1;
    }
  }
  return n;
}

/** AI 找到的一份和留下的那份有什么不同；`lost` 是删了会丢画面 */
export function aiNotes(ai: NonNullable<Item["ai"]>): { text: string; lost: boolean }[] {
  const notes: { text: string; lost: boolean }[] = [];
  if (ai.more !== null) notes.push({ text: `画面比保留的更全，保留的约占它 ${Math.round(ai.more)}%`, lost: true });
  if (ai.part !== null) notes.push({ text: `是保留那份里的一块，约占 ${Math.round(ai.part)}%`, lost: false });
  if (ai.mirrored) notes.push({ text: "翻转过", lost: false });
  if (ai.turned) notes.push({ text: "转了方向", lost: false });
  return notes.length > 0 ? notes : [{ text: "画面一样全，颜色或细节不同", lost: false }];
}

/** 勾了要删的里，有几个的画面不能保证还在：要留的那份也要删，或者它的画面更全 */
export function losingAi(groups: Group[], ticks: Ticks): number {
  let n = 0;
  for (const group of groups) {
    const kept = !ticks.has(group.items[0].key);
    for (const item of group.items) {
      if (ticks.has(item.key) && !(kept && item.ai && item.ai.more === null)) n += 1;
    }
  }
  return n;
}

const CODECS: Record<string, string> = { mp3: "MP3", flac: "FLAC", aac: "AAC", alac: "ALAC", vorbis: "OGG", opus: "Opus", ape: "APE", wavpack: "WavPack" };

/** 音质：“FLAC 无损”“MP3 320 kbps” */
export function soundOf(song: NonNullable<Item["song"]>): string {
  const { codec, kbps, lossless } = song;
  const name = CODECS[codec] ?? (codec.startsWith("pcm") ? "WAV" : codec.startsWith("dsd") ? "DSD" : codec.startsWith("wma") ? "WMA" : codec.toUpperCase());
  return lossless ? `${name} 无损` : `${name} ${Math.round(kbps)} kbps`;
}

type Note = { text: string; lost: boolean };

/** 一首歌和留下的那份有什么不同；`lost` 是删了可惜的 */
export function songNotes(song: NonNullable<Item["song"]>): Note[] {
  const length = (seconds: number) => seconds < 3 && !Number.isInteger(seconds) ? (Math.round(seconds * 100) / 100) + " 秒" : duration(seconds);
  const notes: Note[] = [];
  if (song.track_warning) notes.push({ text: song.track_warning, lost: true });
  if (song.other) notes.push({ text: "录音不同，可能是伴奏、现场或翻唱", lost: true });
  if (song.only > 0) notes.push({ text: `保留文件缺少约 ${length(song.only)} 的录音`, lost: true });
  if (song.better) notes.push({ text: "音质比保留的好", lost: true });
  if (song.lacks > 0) notes.push({ text: `比保留的少约 ${length(song.lacks)}`, lost: false });
  return notes.length > 0 ? notes : [{ text: "整首都在保留的那份里", lost: false }];
}

const AGES = { older: "比保留的旧", same: "版本相同，文件不同", newer: "比保留的新", unknown: "看不出新旧" } as const;

export function setupNotes(setup: NonNullable<Item["setup"]>): Note[] {
  const notes: Note[] = [{ text: AGES[setup.age], lost: setup.age === "newer" || setup.age === "unknown" }];
  if (setup.major) notes.push({ text: "主版本不同，可能要一起留着", lost: true });
  if (setup.machine_warning) notes.push({ text: setup.machine_warning, lost: true });
  if (setup.renamed) notes.push({ text: "文件名不一样", lost: false });
  return notes;
}

/** 勾了要删的里，有几个删了可惜：要留的那份也要删，或者它自己有保留的没有的东西 */
function losingNoted(groups: Group[], ticks: Ticks, notes: (item: Item) => Note[] | undefined, keepers?: Plan["keepers"]): number {
  let n = 0;
  for (const group of groups) {
    const kept = !ticks.has(group.items[0].key);
    for (const item of group.items) {
      if (!ticks.has(item.key)) continue;
      if (!kept || (keepers && keepers[item.key] !== group.items[0].key) || !notes(item)?.every((note) => !note.lost)) n += 1;
    }
  }
  return n;
}

/** 这次要删的里有几个可能丢内容 */
export function losing(tab: Tab, groups: Group[], ticks: Ticks, keepers?: Plan["keepers"], items?: PlannedItem[]): number {
  if (tab === "docs") return losingText(groups, ticks, keepers);
  if (tab === "clips" && items) {
    return items.filter((i) => !i.keeper?.keep || !i.clip || i.clip.missing > 0 || i.clip.sharper || i.media_warning).length;
  }
  if (tab === "clips") return losingClips(groups, ticks);
  if (tab === "ai" && items) return items.filter((i) => !i.ai || i.ai.more !== null).length;
  if (tab === "songs" && items) return items.filter((i) => !i.song || songNotes(i.song).some((n) => n.lost)).length;
  if (tab === "songs") return losingNoted(groups, ticks, (i) => i.song && songNotes(i.song), keepers);
  if (tab === "setups" && items) return items.filter((i) => !i.setup || setupNotes(i.setup).some((n) => n.lost)).length;
  if (tab === "setups") return losingNoted(groups, ticks, (i) => i.setup && setupNotes(i.setup), keepers);
  return tab === "ai" ? losingAi(groups, ticks) : 0;
}

/** 片段的第 `at` 秒是长视频的第几秒；长的里没有就是空的 */
export function momentInLong(parts: Part[], at: number): number | null {
  const part = parts.find((p) => at >= p.from - 1 && at < p.from + p.seconds + 1);
  return part ? Math.max(0, part.at + at - part.from) : null;
}

export interface Tally {
  files: number;
  bytes: number;
  keys: number[];
}

export function tally(groups: Group[], ticks: Ticks): Tally {
  const sum: Tally = { files: 0, bytes: 0, keys: [] };
  if (ticks.size === 0) return sum;
  for (const group of groups) {
    for (const item of targets(group)) {
      if (!ticks.has(item.key)) continue;
      sum.files += 1;
      sum.bytes += item.size;
      sum.keys.push(item.key);
    }
  }
  return sum;
}

export type PlannedItem = Item & { keeper?: Item };

/** 只展示后端批准的路径和实际保留对象。警告信息原本是相对默认保留文件的。 */
export function plannedItems(groups: Group[], keys: Ticks, keepers: Plan["keepers"], checks?: Pick<Plan, "setup_checks" | "clip_warnings" | "media_checks">, tab?: Tab): PlannedItem[] {
  const items: PlannedItem[] = [];
  for (const group of groups) {
    let byKey: Map<number, Item> | undefined;
    for (const item of group.items) {
      if (!keys.has(item.key) || !inScope(group, item.key)) continue;
      const keeperKey = keepers[item.key];
      if (keeperKey === undefined) {
        items.push(item);
        continue;
      }
      byKey ??= new Map(group.items.map((i) => [i.key, i]));
      const keeper = byKey.get(keeperKey);
      if (!keeper || keys.has(keeperKey)) throw new Error("保留文件和当前结果不一致，请重新确认");
      const media = checks?.media_checks?.[item.key];
      if (media) {
        const { score, ai, song, media_warning } = media;
        items.push({ ...item, keeper, score, ai: ai ?? undefined, song: song ?? undefined, media_warning: media_warning ?? song?.track_warning });
        continue;
      }
      if (tab === "images" || tab === "videos" || tab === "ai" || tab === "songs") {
        throw new Error("未能核对和实际保留文件的差异，请重新扫描");
      }
      const warningOf = (i: Item) => i.media_warning || i.song?.track_warning;
      let warning = item.keep ? warningOf(keeper) : warningOf(item);
      if (!item.keep && !keeper.keep && (warningOf(item) || warningOf(keeper))) {
        warning = "已改选保留文件，请重新核对两份内容及轨道差异";
      }
      if ((item.clip || keeper.clip) && checks?.clip_warnings) warning = checks.clip_warnings[item.key];
      // 安装包的列表标记只针对默认保留件。拿不到当前核对信息就按未知处理。
      const setup = item.setup && (checks?.setup_checks?.[item.key] ?? { ...item.setup, age: "unknown" as const, major: false, renamed: false, machine_warning: undefined });
      items.push({ ...item, keeper, setup, media_warning: warning });
    }
  }
  return items;
}

/** 换留后原自动建议可能已失效，实际比出差异的必须交给用户重新勾选。 */
export function changedDefaults(items: PlannedItem[], checked?: Ticks): PlannedItem[] {
  return items.filter((i) => i.tick && !checked?.has(i.key) && i.media_warning);
}

// ---------- 摊平成一行一行，给滚动列表用 ----------

export type Row =
  | { type: "head"; group: Group }
  | { type: "item"; group: Group; item: Item; last: boolean }
  | { type: "related"; item: Item; via: Item; score: number; last: boolean }
  | { type: "more"; group: Group; hidden: Item[] }
  | { type: "cut"; hidden: number };

/** 一组的份数太多时先收起来，不然要滚很久才能看到下一组 */
export const OPEN_ITEMS = 30;
/** 浏览器能画的高度有上限，再多就请用户先筛选 */
const MAX_ROWS = 600_000;
const MAX_HEIGHT = 32_000_000;
const HEIGHT: Record<Row["type"], number> = { head: 56, item: 36, more: 36, cut: 60, related: 84 };

export function heightOf(row: Row): number {
  if (row.type !== "item") return HEIGHT[row.type];
  return pictureOf(row.item.name) ? 84 : row.item.text || row.item.song || row.item.setup ? 54 : HEIGHT.item;
}

export function toRows(groups: Group[], opened: ReadonlySet<number>, maxRows = MAX_ROWS): Row[] {
  const rows: Row[] = [];
  let height = 0;
  for (let n = 0; n < groups.length; n += 1) {
    const original = groups[n];
    const items = comparisonItems(original);
    const related = original.related ?? [];
    const collapse = items.length > OPEN_ITEMS + 5 && !opened.has(original.items[0].key);
    const length = (collapse ? OPEN_ITEMS + 2 : items.length + 1) + related.length;
    const start = rows.length;
    if (start + length > maxRows) {
      rows.push({ type: "cut", hidden: groups.length - n });
      break;
    }
    // 只差几份就别收了
    const shown = collapse ? items.slice(0, OPEN_ITEMS) : items;
    const group = collapse ? { ...original, scope: new Set(shown.filter((i) => inScope(original, i.key)).map((i) => i.key)) } : original;
    rows.push({ type: "head", group });
    shown.forEach((item, i) =>
      rows.push({ type: "item", group, item, last: !collapse && !related.length && i === shown.length - 1 }),
    );
    if (collapse) rows.push({ type: "more", group, hidden: items.slice(OPEN_ITEMS) });
    if (related.length) {
      const byKey = new Map(group.items.map((i) => [i.key, i]));
      related.forEach(({ item, via, score }, i) => {
        const reference = byKey.get(via);
        if (reference) rows.push({ type: "related", item, via: reference, score, last: i === related.length - 1 });
      });
    }
    for (let i = start; i < rows.length; ++i) height += heightOf(rows[i]);
    if (height > MAX_HEIGHT) {
      rows.length = start;
      rows.push({ type: "cut", hidden: groups.length - n });
      break;
    }
  }
  return rows;
}

/** 统计、批量操作和预览使用同一份可显示的组，未显示的组不参与本次删除。 */
export function listedGroups(_groups: Group[], rows: Row[]): Group[] {
  const listed: Group[] = [];
  for (const row of rows) if (row.type === "head") listed.push(row.group);
  return listed;
}
