// 运行：npm test
import assert from "node:assert/strict";
import { test } from "node:test";
import type { Group, Item, Result } from "./api.ts";
import { date, duration, isInside, samePath, size } from "./format.ts";
import * as r from "./results.ts";

const item = (key: number, tick: boolean, name = `${key}.jpg`, dir = 0): Item => ({
  key, dir, name, mtime: 1.7e12, flags: 0, side: 0, tick, keep: !tick, size: 100,
});
const group = (items: Item[], extra: Partial<Group> = {}): Group => ({
  size: 100, saving: 100 * (items.length - 1), why: "oldest", ...extra,
  items: items.map((i) => ({ ...i, size: extra.size ?? i.size })),
});
const result = (groups: Group[], dirs = ["D:\\照片", "E:\\备份"]) => ({ groups, dirs }) as unknown as Result;

test("恢复筛选内默认时保住最后一份，切换模式和重启不反转", () => {
  const g = group([item(1, false, "alpha.dat"), item(2, true, "bravo.dat")]);
  const src = snapshot({ groups: [g] });
  const base = r.chooseTicks(null, r.NO_TICKS, src);
  const edited = r.editTicks(base, "files", r.keepOnly(g, base.files, 2), [1, 2]);
  const shown = r.visibleGroups(src, { ...r.NO_FILTER, text: "bravo.dat" });
  const reset = r.resetVisible(edited, "files", shown);
  assert.deepEqual([...reset.files], [1]);
  assert.deepEqual([...(reset.kept?.files ?? [])], [2]);
  const saved = r.toSave(src.finished, reset);
  const restored = r.chooseTicks(null, r.NO_TICKS, { ...src, ticks: saved });
  assert.deepEqual([...restored.files], [1]);
  assert.deepEqual([...r.resetVisible(restored, "files", [g]).files], [2]);
});

test("缺少任一手工映射时按已存勾选恢复，不反转再写回", () => {
  const src = snapshot({ groups: [group([item(0, false), item(1, true)])] });
  const base = { ...r.toSave(src.finished, r.NO_TICKS), keys: [0] };
  for (const edits of [
    { kept: undefined, checked: undefined },
    { kept: { files: [1] }, checked: undefined },
    { kept: undefined, checked: { files: [0] } },
  ]) {
    const restored = r.chooseTicks(null, r.NO_TICKS, { ...src, ticks: { ...base, ...edits } });
    const saved = r.toSave(src.finished, restored);
    assert.deepEqual(saved.keys, [0]);
    assert.deepEqual(saved.checked, { files: [0] });
    assert.deepEqual(saved.kept, { files: [1] });
  }
  const fresh = r.chooseTicks(null, r.NO_TICKS, { ...src, ticks: { ...base, checked: {}, kept: {} } });
  assert.deepEqual([...fresh.files], [1], "明确的空映射采用当前建议");
});

test("换留后按实际两份核对，只撤销新出现差异的自动选择", () => {
  const g = group([item(1, false), item(2, true), item(3, true)]);
  const keys = new Set([1, 2]), keepers = { 1: 3, 2: 3 };
  const checked = { score: 99, media_warning: null, ai: null, song: null };
  const checks = { setup_checks: {}, clip_warnings: {}, media_checks: { 1: checked, 2: { ...checked, media_warning: "请核对局部标记" } } };
  for (const tab of ["images", "videos"] as const) {
    const items = r.plannedItems([g], keys, keepers, checks, tab);
    assert.deepEqual(r.changedDefaults(items, new Set([1])).map((i) => i.key), [2]);
    assert.equal(items[1].media_warning, "请核对局部标记");
    assert.deepEqual(r.changedDefaults(items, keys), []);
    assert.throws(() => r.plannedItems([g], keys, keepers, { ...checks, media_checks: {} }, tab), /实际保留文件/);
  }
});

test("AI 和音乐确认按配对方向显示覆盖、缺失、音质、音轨", () => {
  const full = { mirrored: false, turned: false, part: null, more: null };
  const song = { seconds: 52, kbps: 900, codec: "flac", lossless: true, only: 0, lacks: 0, better: false, other: false };
  const g = group([item(1, false), { ...item(2, false), keep: false, ai: full, song }, { ...item(3, false), keep: false }]);
  const keys = new Set([2]), keepers = { 2: 3 };
  const checks = (ai: Item["ai"] | null, music: Item["song"] | null) => ({
    setup_checks: {}, clip_warnings: {}, media_checks: { 2: { score: 99, media_warning: null, ai, song: music } },
  });
  for (const more of [49, null]) {
    const items = r.plannedItems([g], keys, keepers, checks({ ...full, more }, null), "ai");
    assert.equal(r.losing("ai", [g], keys, keepers, items), more ? 1 : 0);
    if (more) assert.match(r.aiNotes(items[0].ai!)[0].text, /49%/);
  }
  for (const extra of [{ only: 26 }, { better: true }, { track_warning: "音轨不同" }, { other: true }, { lacks: 26 }]) {
    const items = r.plannedItems([g], keys, keepers, checks(null, { ...song, ...extra }), "songs");
    assert.equal(r.losing("songs", [g], keys, keepers, items), extra.lacks ? 0 : 1);
    if (extra.only) assert.match(r.songNotes(items[0].song!)[0].text, /26/);
  }
  assert.equal(g.items[1].ai?.more, null);
  assert.equal(g.items[1].song?.only, 0);
});

test("界面路径匹配不折叠可以共存于 NTFS 的 Unicode 名称", () => {
  for (const [a, b] of [["K", "K"], ["Å", "Å"], ["İ", "i\u0307"]]) {
    assert.ok(!samePath("D:\\" + a, "D:\\" + b));
    assert.ok(!isInside("d:\\" + a + "\\子", "D:\\" + b));
    const g = group([item(1, false, "main.dat", 0), item(2, true, "copy.dat", 1)]);
    const onlyA = r.visibleGroups(result([g], ["D:\\" + a, "D:\\" + b]), { ...r.NO_FILTER, text: "D:\\" + a });
    assert.deepEqual(onlyA.flatMap(r.targetKeys), [1]);
  }
});

test("连续空格按路径原样搜索，隐藏的勾选不进入方案", () => {
  const g = group([1, 2, 3].map((n) => item(n, n !== 1, "合同" + " ".repeat(n) + "单价.txt")));
  for (const text of ["合同   单价.txt", "   ", "合同   单价.TXT"]) {
    const visible = r.visibleGroups(result([g]), { ...r.NO_FILTER, text });
    assert.deepEqual(visible.flatMap(r.targetKeys), [3]);
    assert.deepEqual(r.tally(visible, new Set([2, 3])).keys, [3]);
  }
});

test("完整路径能区分有无尾空格和尾空格数量", () => {
  const g = group([0, 1, 2].map((n) => item(n, true, "copy" + " ".repeat(n))));
  for (const n of [0, 1, 2]) {
    const text = "D:\\项目 资料\\copy" + " ".repeat(n);
    const visible = r.visibleGroups(result([g], ["D:\\项目 资料"]), { ...r.NO_FILTER, text });
    assert.deepEqual(r.tally(visible, new Set([0, 1, 2])).keys, [n]);
  }
});

test("一组里总有一份勾不上", () => {
  const g = group([item(2, false), item(4, true), item(6, true)]);
  const ticks = r.applyDefaults([g], new Set());
  assert.deepEqual([...ticks], [4, 6]);
  assert.equal(r.toggle(g, ticks, 2), null);
  const swapped = r.toggle(g, r.toggle(g, ticks, 4)!, 2)!;
  assert.deepEqual([...swapped].sort(), [2, 6]);
});

test("只留这份", () => {
  const g = group([item(2, false), item(4, true), item(6, true)]);
  assert.deepEqual([...r.keepOnly(g, new Set([4, 6, 99]), 6)].sort((a, b) => a - b), [2, 4, 99]);
});

test("恢复保存的勾选时，整组全勾的作废，消失的去掉", () => {
  const groups = [group([item(2, false), item(4, true)]), group([item(6, false), item(8, true)])];
  assert.deepEqual([...r.restoreTicks(groups, [2, 4, 8, 1000])], [8]);
});

test("列表变化后，亲手改过的文件不动，其余用新的默认", () => {
  const edited = group([item(2, false), item(4, true)]);
  const plain = group([item(6, false), item(8, true)]);
  const ticks = new Set([2, 8]); // 第一组改成了删 2 留 4
  const after = [group([item(2, false), item(4, true)]), group([item(6, true), item(8, false)])];
  assert.deepEqual([...r.mergeTicks([edited, plain], ticks, after)].sort(), [2, 6]);
});

test("留的那份在外面被删了，剩下的不会全勾着", () => {
  const before = [group([item(2, false), item(4, true), item(6, true)])];
  const after = [group([item(4, false), item(6, true)])];
  assert.deepEqual([...r.mergeTicks(before, new Set([4, 6]), after)], [6]);
  const edited = [group([item(2, false), item(4, true), item(6, true), item(8, true)])];
  const left = [group([item(4, false), item(6, true)])];
  assert.deepEqual([...r.mergeTicks(edited, new Set([4, 6]), left)], [6]);
});

test("筛选：搜索、类型、大小、分类", () => {
  const groups = [
    group([item(2, false, "海边.jpg", 0), item(4, true, "海边.jpg", 1)], { size: 5e6 }),
    group([item(6, false, "合同.docx", 1), item(8, true, "合同 (1).docx", 1)], { size: 5e4 }),
    group([item(11, false, "电影.mkv", 0), item(13, true, "电影.mkv", 1)], { size: 9e9 }),
  ];
  const see = (f: Partial<r.Filter>) =>
    r.visibleGroups(result(groups), { ...r.NO_FILTER, ...f }).map((g) => g.items[0].key);
  assert.deepEqual(see({}), [2, 6, 11]);
  assert.deepEqual(see({ text: "备份 海边" }), [2]);
  assert.deepEqual(see({ text: "HETONG" }), []);
  assert.deepEqual(see({ kind: "document" }), [6]);
  assert.deepEqual(see({ minSize: 1024 * 1024 }), [2, 11]);
  assert.deepEqual(see({ sort: "name" }), [11, 2, 6]);
  assert.deepEqual(see({ sort: "size" }), [11, 2, 6]);
});

test("只统计看得见的", () => {
  const groups = [group([item(2, false), item(4, true)]), group([item(7, false), item(9, true)], { size: 50 })];
  const ticks = new Set([4, 9]);
  assert.deepEqual(r.tally(groups, ticks), { files: 2, bytes: 150, keys: [4, 9] });
  assert.deepEqual(r.tally(groups.slice(0, 1), ticks).keys, [4]);
});

test("份数很多的组先收起来", () => {
  const many = group(Array.from({ length: 100 }, (_, i) => item(i * 2, i > 0)));
  const few = group([item(500, false), item(502, true)]);
  const rows = r.toRows([many, few], new Set());
  assert.deepEqual(rows.slice(-4).map((x) => x.type), ["more", "head", "item", "item"]);
  assert.equal(rows.length, 1 + r.OPEN_ITEMS + 1 + 3);
  assert.equal(r.toRows([many, few], new Set([0])).length, 1 + 100 + 3);
  const last = rows.at(-1)!;
  assert.ok(last.type === "item" && last.last);
});

test("三个列表各勾各的：没存过的用默认，改过的不被别的列表影响", () => {
  const files = [group([item(1, false), item(2, true)])];
  const images = [group([item(1, false), item(3, true), item(2, true)])];
  const next = { finished: 5, groups: files, images, videos: [], clips: [], ai: [], docs: [], songs: [], setups: [], ticks: null } as unknown as Result;
  const first = r.chooseTicks(null, r.NO_TICKS, next);
  assert.deepEqual([[...first.files], [...first.images], [...first.videos]], [[2], [3, 2], []]);
  // 旧版只存过相同文件的勾选
  const old = { ...next, ticks: { finished: 5, keys: [1], images: null, videos: null, clips: null, ai: null, docs: null, songs: null, setups: null } };
  const back = r.chooseTicks(null, r.NO_TICKS, old);
  assert.deepEqual([[...back.files], [...back.images]], [[1], [3, 2]]);
  const edited = r.editTicks(first, "images", new Set([2]), [3]);
  const again = r.chooseTicks(next, edited, next);
  assert.deepEqual([[...again.files], [...again.images]], [[2], [2]]);
  assert.deepEqual(r.toSave(5, again), { finished: 5, kept: { images: [3] }, checked: {}, keys: [2], images: [2], videos: [], clips: [], ai: [], docs: [], songs: [], setups: [] });
  const see = (category: r.Category) => r.visibleGroups({ ...next, dirs: ["D:"] }, { ...r.NO_FILTER, category }).length;
  assert.deepEqual([see("files"), see("images"), see("videos"), see("skips")], [1, 1, 0, 0]);
});

const snapshot = (extra: Partial<Result>): Result => ({
  id: 1, finished: 5, mode: "find", groups: [], dirs: [], images: [], videos: [], clips: [], ai: [], docs: [], songs: [], setups: [], ticks: null, ...extra,
} as Result);

test("对比模式只允许操作 B 侧，不能恢复旧的 A 侧勾选", () => {
  const g = group([item(1, false), { ...item(2, true), side: 1 }, { ...item(3, true), side: 1 }], { why: "side_a" });
  const checked = new Set([2]);
  assert.deepEqual([...r.toggle(g, checked, 1, "compare")!], [2]);
  assert.deepEqual([...r.keepOnly(g, checked, 2, "compare")], [2]);
  assert.deepEqual([...r.toggle(g, checked, 3, "compare")!], [2, 3]);
  const result = snapshot({ mode: "compare", groups: [g], ticks: { ...r.toSave(5, r.NO_TICKS), keys: [1, 3] } });
  assert.deepEqual([...r.chooseTicks(null, r.NO_TICKS, result).files], [3]);
});

test("手动留下的图片经过严格档、重启和删除后不再自动勾选", () => {
  const g = group([item(1, false), item(2, true), item(3, true)]);
  const normal = snapshot({ images: [g], groups: [g] });
  const strict = snapshot({ id: 2, groups: [g] });
  const start = r.chooseTicks(null, r.NO_TICKS, normal);
  const keep = r.editTicks(start, "images", r.toggle(g, start.images, 3)!, [3]);
  const hidden = r.chooseTicks(normal, keep, strict);
  assert.deepEqual([...hidden.images], []);
  const saved = r.toSave(5, hidden);
  assert.deepEqual(saved.kept, { images: [3] });
  const back = r.chooseTicks(null, r.NO_TICKS, { ...strict, ticks: saved });
  const restored = r.chooseTicks(strict, back, normal);
  assert.deepEqual([...restored.images], [2]);
  assert.deepEqual([...restored.files], [2, 3], "不同列表互不干扰");
  const after = snapshot({ images: [group([item(1, false), item(3, true)])] });
  assert.deepEqual([...r.chooseTicks(normal, restored, after).images], []);
  const defaults = r.editTicks(restored, "images", r.applyDefaults([g], restored.images), [1, 2, 3], true);
  assert.deepEqual([...defaults.images], [2, 3]);
  assert.deepEqual(r.toSave(5, defaults).kept, {});
  const fresh = snapshot({ ...normal, finished: 6 });
  assert.deepEqual([...r.chooseTicks(normal, restored, fresh).images], [2, 3], "新扫描编号不能沿用");
});

test("全部不勾后切换相似度不会再次勾选，也可以手动重新勾选", () => {
  const g = group([item(10, false), item(19, true)]);
  const loose = snapshot({ videos: [g] });
  const strict = snapshot({});
  const edited = r.editTicks(r.NO_TICKS, "videos", new Set(), [10, 19]);
  const off = r.chooseTicks(loose, edited, strict);
  const back = r.chooseTicks(strict, off, loose);
  assert.deepEqual([...back.videos], []);
  const manual = r.editTicks(back, "videos", r.toggle(g, back.videos, 19)!, [19]);
  const reloaded = r.chooseTicks(null, r.NO_TICKS, { ...loose, ticks: r.toSave(5, manual) });
  assert.deepEqual([...reloaded.videos], [19]);
});

test("切到没有类型菜单的列表后不使用相同文件的类型筛选", () => {
  const docs = [group([item(1, false, "a.txt"), item(2, false, "b.txt")])];
  const videos = [group([item(3, false, "a.mp4"), item(4, true, "b.mp4")])];
  const res = snapshot({ docs, videos });
  assert.deepEqual(r.visibleGroups(res, { ...r.NO_FILTER, category: "docs", kind: "image" }), docs);
  assert.deepEqual(r.visibleGroups(res, { ...r.NO_FILTER, category: "videos", kind: "image" }), videos);
});

test("显示上限只按完整组截断，未显示组的勾选不能参与删除", () => {
  const groups = [group([item(1, false), item(2, true)]), group([item(3, false), item(4, true)])];
  const rows = r.toRows(groups, new Set(), 5);
  assert.deepEqual(rows.at(-1), { type: "cut", hidden: 1 });
  assert.deepEqual(r.tally(r.listedGroups(groups, rows), new Set([2, 4])).keys, [2]);
  assert.deepEqual(r.listedGroups(groups, r.toRows(groups, new Set(), 6)), groups);
});

test("删除确认只用实际获准文件，反选保留文件仍能看到媒体提示", () => {
  const media = { width: 400, height: 300, seconds: 10, fps: 24, kbps: 150, codec: "h264", frames: 0, audio: ["und"], subtitles: [] };
  const groups = [group([{ ...item(4, false), media }, { ...item(5, true), media, media_warning: "音轨内容不同" }, item(6, false)])];
  const listed = r.plannedItems(groups, new Set([4]), { 4: 5 });
  assert.deepEqual(listed.map((i) => i.key), [4]);
  assert.equal(listed[0].keeper?.key, 5);
  assert.throws(() => r.plannedItems(groups, new Set([4]), { 4: 77 }), /保留文件/);
  assert.equal(listed[0].media_warning, "音轨内容不同");
  assert.equal(groups[0].items[0].media_warning, undefined);
});

test("删文档前，说得清有几份的文字会丢", () => {
  const doc = (key: number, keep: boolean, only: number, lacks: number) => ({ ...item(key, false), keep, text: { chars: 1000, only, lacks } });
  const g = group([doc(1, true, 0, 0), doc(2, false, 0, 300), doc(3, false, 40, 0), doc(4, false, 0, 0)]);
  const losing = (...keys: number[]) => r.losingText([g], new Set(keys));
  assert.equal(losing(2, 4), 0, "内容都在留下的那份里");
  assert.equal(losing(2, 3), 1, "3 有 40 个字别处没有");
  assert.equal(losing(1), 0, "4 和 1 的文字一样，留着 4 就行");
  assert.equal(losing(1, 3, 4), 3, "只剩短的那份，不敢说有");
  assert.equal(losing(1, 2), 1, "2 没和 4 直接比过");
  assert.equal(r.losing("docs", [g], new Set([1]), { 1: 2 }), 1, "只能用方案中实际留下的 2 判断，不能借 4 作证");
});

test("AI 找到的：说得清差在哪、哪些删了会丢画面", () => {
  const ai = (key: number, facts: Partial<NonNullable<Item["ai"]>>) => ({ ...item(key, false), keep: false, ai: { mirrored: false, turned: false, part: null, more: null, ...facts } });
  const cut = ai(2, { part: 43.2, mirrored: true });
  const whole = ai(3, { more: 49.8 });
  assert.deepEqual(r.aiNotes(cut.ai).map((n) => n.text), ["是保留那份里的一块，约占 43%", "翻转过"]);
  assert.deepEqual(r.aiNotes(whole.ai), [{ text: "画面比保留的更全，保留的约占它 50%", lost: true }]);
  assert.equal(r.aiNotes(ai(4, {}).ai)[0].text, "画面一样全，颜色或细节不同");
  const g = group([{ ...item(1, false), keep: true }, cut, whole]);
  const losing = (...keys: number[]) => r.losing("ai", [g], new Set(keys));
  assert.deepEqual([losing(2), losing(2, 3), losing(1), losing(1, 2)], [0, 1, 1, 2]);
  assert.equal(r.losing("images", [g], new Set([1, 2])), 0);
});

test("音乐和安装包：说得清差在哪、哪些删了可惜", () => {
  const song = (key: number, facts: Partial<NonNullable<Item["song"]>>) => ({ ...item(key, false), keep: false, song: { seconds: 200, kbps: 128, codec: "mp3", lossless: false, only: 0, lacks: 0, better: false, other: false, ...facts } });
  assert.equal(r.soundOf(song(1, {}).song), "MP3 128 kbps");
  assert.equal(r.soundOf(song(1, { codec: "pcm_s16le", lossless: true }).song), "WAV 无损");
  assert.deepEqual(r.songNotes(song(1, {}).song), [{ text: "整首都在保留的那份里", lost: false }]);
  const songs = group([{ ...item(1, false), keep: true }, song(2, { lacks: 130 }), song(3, { better: true }), song(4, { other: true })]);
  const count = (tab: "songs" | "setups", g: Group, ...keys: number[]) => r.losing(tab, [g], new Set(keys));
  assert.deepEqual([count("songs", songs, 2), count("songs", songs, 2, 3, 4), count("songs", songs, 1)], [0, 2, 1]);
  const setup = (key: number, age: "older" | "same" | "newer" | "unknown", major = false) => ({ ...item(key, false), keep: false, setup: { name: "甲", version: "1", age, major, renamed: false } });
  const setups = group([{ ...item(1, false), keep: true }, setup(2, "older"), setup(3, "newer"), setup(4, "older", true), setup(5, "unknown")]);
  assert.deepEqual([count("setups", setups, 2), count("setups", setups, 2, 3, 4, 5), count("setups", setups, 1, 2)], [0, 3, 2]);
  assert.ok(r.neverTicked("songs") && r.neverTicked("setups") && !r.neverTicked("images"));
});

test("安装包确认按实际保留件判断，缺少核对结果时不能声称留了新版", () => {
  const setup = { name: "甲", version: "1.2", age: "older" as const, major: false, renamed: false };
  const groups = [group([item(3, false), { ...item(2, false), keep: false, setup }, { ...item(1, false), keep: false }])];
  const keys = new Set([2]);
  for (const [keeper, age, risk] of [[3, "older", 0], [1, "newer", 1], [1, undefined, 1]] as const) {
    const keepers = { 2: keeper };
    const items = r.plannedItems(groups, keys, keepers, { setup_checks: age ? { 2: { ...setup, age } } : {}, clip_warnings: {} });
    assert.equal(items[0].keeper?.key, keeper);
    assert.equal(items[0].setup?.age, age ?? "unknown");
    assert.equal(r.losing("setups", groups, keys, keepers, items), risk);
  }
  assert.equal(groups[0].items[1].setup?.age, "older");
  const machine_warning = "启动程序架构不同（x64，保留件 ARM64），请核对安装目标";
  const keepers = { 2: 3 };
  const checked = r.plannedItems(groups, keys, keepers, { setup_checks: { 2: { ...setup, machine_warning } } });
  assert.equal(r.losing("setups", groups, keys, keepers, checked), 1);
  assert.ok(r.setupNotes(checked[0].setup!).some((note) => note.lost && note.text === machine_warning));
});

test("视频片段时间覆盖完整也要显示实际保留件的轨道警告", () => {
  const clip = { parts: [], missing: 0, sharper: false };
  const groups = [group([item(1, false), { ...item(2, false), keep: false, clip }])];
  const keys = new Set([2]), keepers = { 2: 1 };
  const items = r.plannedItems(groups, keys, keepers, { setup_checks: {}, clip_warnings: { 2: "额外音轨和字幕" } });
  assert.equal(items[0].media_warning, "额外音轨和字幕");
  assert.equal(r.losing("clips", groups, keys, keepers, items), 1);
});

test("删视频片段前，说得清哪些内容会丢", () => {
  const clip = (key: number, missing: number, sharper: boolean) => ({ ...item(key, false), keep: false, clip: { parts: [], missing, sharper } });
  const g = group([{ ...item(1, false), keep: true }, clip(2, 0, false), clip(3, 6, false), clip(4, 0, true)]);
  const losing = (...keys: number[]) => r.losingClips([g], new Set(keys));
  assert.equal(losing(2), 0);
  assert.equal(losing(2, 3, 4), 2, "3 有几秒长的里没有，4 更清楚");
  assert.equal(losing(1), 1, "长的删了，片段里只有一小段");
  assert.equal(losing(1, 2), 2);
  // 片头不同、中间剪掉过一段
  const parts = [{ from: 10, at: 0, seconds: 50 }, { from: 60, at: 90, seconds: 30 }];
  assert.equal(r.momentInLong(parts, 5), null);
  assert.equal(r.momentInLong(parts, 30), 20);
  assert.equal(r.momentInLong(parts, 80), 110);
});

test("大小、日期、时长和路径", () => {
  assert.equal(size(0), "0 B");
  assert.equal(size(1023), "1023 B");
  assert.equal(size(1536), "1.50 KB");
  assert.equal(size(1023 * 1024 ** 2), "1.00 GB");
  assert.equal(date(-11644473600000), "日期不详");
  assert.equal(duration(3725), "1 小时 2 分");
  assert.ok(samePath("D:\\照片\\", "d:\\照片") && isInside("D:\\照片\\a", "d:\\照片"));
  assert.ok(!isInside("D:\\照片2", "D:\\照片") && isInside("D:\\a", "D:\\"));
});

test("搜索第 40 份时它必须可见，折叠和筛除项不参与批量操作或确认", () => {
  const many = group(Array.from({ length: 40 }, (_, i) => item(i + 1, i > 0, `pic-${i + 1}.jpg`)));
  const ticks = r.applyDefaults([many], new Set());
  const rows = r.toRows([many], new Set());
  const shown = r.listedGroups([many], rows);
  assert.equal(r.tally(shown, ticks).keys.length, 29);
  assert.equal(r.tally(r.listedGroups([many], r.toRows([many], new Set([1]))), ticks).keys.length, 39);
  assert.deepEqual([...r.untick(shown, ticks)], [31, 32, 33, 34, 35, 36, 37, 38, 39, 40]);
  const hit = r.visibleGroups(result([many]), { ...r.NO_FILTER, text: "pic-40.jpg" });
  const hits = r.toRows(hit, new Set()).flatMap((row) => row.type === "item" ? [row.item.key] : []);
  assert.deepEqual(hits, [1, 40]);
  assert.deepEqual(r.tally(hit, ticks).keys, [40]);
  assert.deepEqual(r.plannedItems(hit, ticks, {}).map((i) => i.key), [40]);
  assert.deepEqual([...r.applyDefaults(hit, new Set())], [40]);
  assert.deepEqual([...r.keepOnly(hit[0], new Set(), 40)], []);
  assert.deepEqual([...r.toggle(hit[0], new Set(), 1)!], [], "对照文件不能勾选");
  const defaultOnly = r.visibleGroups(result([many]), { ...r.NO_FILTER, text: "pic-1.jpg" });
  assert.deepEqual(r.tally(defaultOnly, ticks).keys, []);
});

test("同组不同扩展名、大小、搜索词必须在同一个文件上符合", () => {
  const g = group([item(1, false, "backup.bak"), { ...item(2, true, "original.docx"), size: 50 }]);
  const get = (f: Partial<r.Filter>) => r.visibleGroups(result([g]), { ...r.NO_FILTER, ...f });
  assert.deepEqual(r.tally(get({ kind: "document" }), new Set([2])).keys, [2]);
  assert.deepEqual(r.tally(get({ kind: "other" }), new Set([2])).keys, []);
  assert.deepEqual(get({ kind: "document", text: "backup" }), []);
  assert.deepEqual(get({ minSize: 75, text: "original" }), []);
  assert.deepEqual(r.tally(get({ minSize: 75 }), new Set([2])).keys, []);
  assert.deepEqual(r.plannedItems(get({ kind: "document" }), new Set([2]), { 2: 1 })[0].keeper?.name, "backup.bak");
});

test("额外直接匹配可查，单独命中 C 时不会处理 A、B 或 C", () => {
  const g = group([item(1, false, "A.jpg"), item(2, true, "B.jpg")],
    { related: [{ item: item(3, false, "C.jpg"), via: 2, score: 88.79 }] });
  const shown = r.visibleGroups(result([g]), { ...r.NO_FILTER, text: "C.jpg" });
  const rows = r.toRows(shown, new Set());
  const hits = rows.flatMap((row) => row.type === "related" ? [[row.via.name, row.item.name]] : []);
  assert.deepEqual(hits, [["B.jpg", "C.jpg"]]);
  assert.deepEqual(r.tally(r.listedGroups(shown, rows), new Set([1, 2, 3])).keys, []);
  assert.deepEqual([...r.keepOnly(g, new Set(), 1)], [2]);
  assert.deepEqual([...r.applyDefaults(shown, new Set())], []);
});

test("点第 15 张时首先看到它和参照，组内分批能看全 15 张", () => {
  const g = group(Array.from({ length: 15 }, (_, i) => item(i + 1, i > 0)));
  const first = r.previewPage(g, 15, 0);
  const next = r.previewPage(g, 15, 1);
  assert.deepEqual(first.shown.slice(0, 2).map((i) => i.key), [1, 15]);
  assert.equal(first.pages, 2);
  assert.equal(next.shown[0].key, 1);
  assert.equal(new Set([...first.shown, ...next.shown].map((i) => i.key)).size, 15);
});

test("多轨音乐的提示不能称内容完整，APNG 与 MKA 按媒体类型筛选", () => {
  const song = { seconds: 26, kbps: 371, codec: "flac", lossless: true, only: 0, lacks: 0, better: false, other: false, tracks: 2, track_warning: "仅比较第一条音轨" };
  assert.deepEqual(r.songNotes(song), [{ text: "仅比较第一条音轨", lost: true }]);
  const g = group([item(2, false), { ...item(4, false), keep: false, song }]);
  assert.equal(r.losing("songs", [g], new Set([4])), 1);
  assert.equal(r.plannedItems([g], new Set([4]), { 4: 2 })[0].media_warning, song.track_warning);
  assert.equal(r.pictureOf("animation.apng"), "image");
  assert.equal(r.kindOf("multiple.MKA"), "audio");
});

test("切换模式后自动选择按新优先级重算，旧勾选不覆盖透明度警告", () => {
  const g = group([item(1, false), item(2, true), item(3, true)]);
  const initial = snapshot({ groups: [g], images: [g] });
  const saved = r.toSave(5, r.chooseTicks(null, r.NO_TICKS, initial));
  const fresh = snapshot({
    groups: [group([item(3, false), item(1, true), item(2, true)])],
    images: [group([item(3, false), { ...item(2, false), media_warning: "透明度不同" }, item(1, false)])],
    ticks: saved,
  });
  const back = r.chooseTicks(null, r.NO_TICKS, fresh);
  assert.deepEqual([...back.files], [1, 2]);
  assert.deepEqual([...back.images], []);
});

test("手工取消一份只保护该文件，另一份新指定的保留件仍要更新", () => {
  const g = group([item(1, false), item(2, true), item(3, true)]);
  const initial = snapshot({ groups: [g] });
  const current = r.chooseTicks(null, r.NO_TICKS, initial);
  const changed = r.editTicks(current, "files", r.toggle(g, current.files, 2)!, [2]);
  const next = snapshot({ groups: [group([item(3, false), item(1, true), item(2, true)])] });
  assert.deepEqual([...r.chooseTicks(initial, changed, next).files], [1]);
  assert.deepEqual([...r.mergeTicks([g], changed.files, next.groups)], [1]);
  const saved = r.toSave(5, changed);
  assert.deepEqual([...r.chooseTicks(null, r.NO_TICKS, { ...next, ticks: saved }).files], [1]);
});

test("显式勾选可跨档位和重启保存，恢复默认只清当前可见项", () => {
  const g = group([item(1, false), item(2, false), item(3, false)]);
  const result = snapshot({ docs: [g] });
  const manual = r.editTicks(r.NO_TICKS, "docs", new Set([2, 3]), [2, 3]);
  const hidden = r.chooseTicks(result, manual, snapshot({}));
  const saved = r.toSave(5, hidden);
  assert.deepEqual(saved.checked, { docs: [2, 3] });
  const restored = r.chooseTicks(null, r.NO_TICKS, { ...result, ticks: saved });
  assert.deepEqual([...restored.docs], [2, 3]);
  const shown = [{ ...g, scope: new Set([2]) }];
  const reset = r.editTicks(restored, "docs", r.applyDefaults(shown, restored.docs), [2], true);
  assert.deepEqual([...r.chooseTicks(result, reset, result).docs], [3]);
  assert.deepEqual(r.toSave(5, reset).checked, { docs: [3] });
});
