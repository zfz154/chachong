// 结果区：左边分类，上面筛选，中间列表，下面处理
import { useEffect, useRef } from "react";
import type { Action, Group, Level, Result, Settings, Tab } from "../lib/api.ts";
import { count, date, duration, size } from "../lib/format.ts";
import { KIND_NAMES, NO_FILTER, groupsOf, neverTicked, type Category, type Filter, type Kind, type Row, type Sort, type Tally, type Ticks } from "../lib/results.ts";
import { GroupList, type ListActions } from "./GroupList.tsx";
import { Icon } from "./ui.tsx";

const MB = 1024 * 1024;
const SIZES: [number, string][] = [
  [0, "不限大小"],
  [MB, "1 MB 以上"],
  [10 * MB, "10 MB 以上"],
  [100 * MB, "100 MB 以上"],
  [1024 * MB, "1 GB 以上"],
];
const SORTS: [Sort, string][] = [
  ["saving", "省得最多的在前"],
  ["size", "单个最大的在前"],
  ["copies", "份数最多的在前"],
  ["name", "按名称"],
];

const LEVELS: [Level, string, string][] = [
  ["strict", "相似度：严格", "基本只有改过尺寸、压缩过、换过格式的"],
  ["normal", "相似度：普通", "加了水印、调过亮度、连拍的也算"],
  ["loose", "相似度：宽松", "找得更多，也更容易把不相干的放在一起"],
];
const TEXT_HINTS: Record<Level, string> = {
  strict: "短的那份几乎全在长的那份里",
  normal: "短的那份有六成以上的文字，长的那份里也有",
  loose: "有三成以上文字相同就列出来",
};
const CLIP_HINTS: Record<Level, string> = {
  strict: "片段几乎整段都在长视频里",
  normal: "片段有八成以上在长视频里",
  loose: "片段有一半以上在长视频里",
};
const AI_HINTS: Record<Level, string> = {
  strict: "位置和细节都对得上",
  normal: "位置对得上，可以有水印、调过色",
  loose: "找得更多，重复花纹、渐变色的图可能认错",
};
const SONG_HINTS: Record<Level, string> = {
  strict: "短的那份几乎整首都在长的里",
  normal: "短的那份有八成以上在长的里，而且是同一段录音",
  loose: "曲子一样就列，伴奏、现场、翻唱也算",
};
const SETUP_HINTS: Record<Level, string> = {
  strict: "只列主版本号相同的，比如 3.1 和 3.2",
  normal: "同一个软件的都列，主版本不同的会注明",
  loose: "和“普通”一样",
};
const HINTS: Partial<Record<Tab, Record<Level, string>>> = { docs: TEXT_HINTS, clips: CLIP_HINTS, ai: AI_HINTS, songs: SONG_HINTS, setups: SETUP_HINTS };
const WHAT = { images: "图片", videos: "视频", clips: "视频片段", ai: "图片和视频", docs: "文档", songs: "音乐", setups: "安装包" } as const;
const LIKE = { images: "看着像的", videos: "看着像的", clips: "从长视频里剪出来的", ai: "AI 认为像的", docs: "文字有很多相同的", songs: "同一首歌的不同版本", setups: "同一个软件的新旧安装包" } as const;

const SENSE = { images: "画面", videos: "画面", clips: "声音", ai: "画面", docs: "文字", songs: "声音", setups: "版本" } as const;

/** 接在 LIKE 后面，凑成一句话 */
const ending = (tab: Exclude<Tab, "files">) => (tab === "clips" ? "片段" : tab === "songs" || tab === "setups" ? "" : WHAT[tab]);

export function Sidebar({ result, category, onCategory, onSettings, onLog, locked }: {
  result: Result | null;
  category: Category;
  onCategory: (c: Category) => void;
  onSettings: () => void;
  onLog: () => void;
  locked: boolean;
}) {
  const entries: { id: Category; name: string; icon: "files" | "image" | "video" | "clip" | "ai" | "song" | "setup" | "doc" | "alert"; n: number | null }[] = [
    { id: "files", name: "相同文件", icon: "files", n: result?.groups.length ?? 0 },
    ...(result?.mode === "find"
      ? ([
          { id: "images", name: "相似图片", icon: "image", n: result.stats.images === null ? null : result.images.length },
          { id: "videos", name: "相似视频", icon: "video", n: result.stats.videos === null ? null : result.videos.length },
          { id: "clips", name: "视频片段", icon: "clip", n: result.stats.clips === null ? null : result.clips.length },
          { id: "ai", name: "AI 认为像", icon: "ai", n: result.stats.ai === null ? null : result.ai.length },
          { id: "songs", name: "同一首歌", icon: "song", n: result.stats.songs === null ? null : result.songs.length },
          { id: "setups", name: "新旧安装包", icon: "setup", n: result.stats.setups === null ? null : result.setups.length },
          { id: "docs", name: "相似文档", icon: "doc", n: result.stats.docs === null ? null : result.docs.length },
        ] as const)
      : []),
    { id: "skips", name: "没能检查", icon: "alert", n: result?.stats.skipped ?? 0 },
  ];
  return (
    <nav className="sidebar">
      {result &&
        !locked &&
        entries.map((e) => (
          <button key={e.id} aria-current={category === e.id ? "page" : undefined} onClick={() => onCategory(e.id)}>
            <Icon name={e.icon} />
            <span className="grow">{e.name}</span>
            <span className="n">{e.n === null ? "没比" : count(e.n)}</span>
          </button>
        ))}
      <span className="grow" />
      <button disabled={locked} onClick={onSettings}>
        <Icon name="settings" />
        <span className="grow">设置</span>
      </button>
      <button onClick={onLog}>
        <Icon name="log" />
        <span className="grow">删除记录</span>
      </button>
    </nav>
  );
}

function Summary({ result, tab }: { result: Result; tab: Tab }) {
  const s = result.stats;
  const groups = groupsOf(result, tab);
  const saving = groups.reduce((sum, g) => sum + g.saving, 0);
  const when = `${date(result.finished)} 完成，用时 ${duration(s.seconds)}${s.reused > 0 ? `，${count(s.reused)} 个文件复核后沿用了缓存` : ""}`;
  const [a, b] = s.sides;
  const partial = a.unchecked + b.unchecked + a.unknown_dirs + b.unknown_dirs > 0;
  const related = groups.reduce((n, g) => n + (g.related?.length ?? 0), 0);
  return (
    <div className="summary">
      {tab !== "files" ? (
        <>
          <p>
            扫描时{tab === "clips" || tab === "songs" ? "听" : tab === "ai" ? "用 AI 看" : "比"}了 <b>{count(s[tab] ?? 0)}</b> 个{tab === "clips" ? "视频" : WHAT[tab]}的{SENSE[tab]}，现在
            {groups.length > 0 ? (
              <>
                有 <b>{count(groups.length)}</b> 组{tab === "docs" ? "有很多相同的文字" : tab === "clips" ? "是长视频和它的片段" : tab === "songs" ? "是同一首歌" : tab === "setups" ? "是同一个软件" : "看着像"}，理论可省 <b>{size(saving)}</b>
              </>
            ) : (
              `没有${LIKE[tab]}${tab === "clips" ? "片段" : ""}`
            )}
          </p>
          {groups.length > 0 && tab === "docs" && (
            <p className="callout">只比文字，图片、排版和批注没有比。这里都不自动勾选，点“看差别”看过再决定。</p>
          )}
          {tab === "ai" && (
            <p className="callout">
              找的是裁过、翻转、转了方向、大幅调色的。AI 先挑，再核对一张是不是真的在另一张里，但仍可能看错。这里都不自动勾选，点小图并排看过再决定。
            </p>
          )}
          {tab === "songs" && (
            <p className="callout">
              先听第一条音轨，无法识别时补听默认音轨。请核对其他音轨及多声道内容。约 1% 的匀速变化可尝试识别，其他变速可能漏查。不到 20 秒的不比较。这里都不自动勾选。
            </p>
          )}
          {tab === "setups" && (
            <p className="callout">
              看文件里写的软件名和版本号，没写的看文件名。32 位和 64 位、不同系统的不算同一种。运行库、Python 这类软件常常要几个版本一起装，所以都不自动勾选。
            </p>
          )}
          {tab === "clips" && (
            <p className="callout">
              用首轨和默认音轨定位，再抽样核对画面。两段均不超过 60 秒且各不超过 1,800 帧时补查逐帧缩略图。短暂变化仍可能漏查。没有声音的、换过配音的、不到 8 秒的找不到{s.silent > 0 && `（这次有 ${count(s.silent)} 个没能识别出有效声音）`}。这里都不自动勾选。
            </p>
          )}
          {groups.length > 0 && tab === "images" && <p className="callout">相似度不能证明文字或金额一致。请放大核对截图、签章和标记，多帧或多页图片可以逐页查看。</p>}
          {groups.length > 0 && tab === "videos" && <p className="callout">相似度依据抽样画面。请核对未比较的时段、视频轨、音轨、字幕和附件。</p>}
          {groups.length > 0 && (tab === "images" || tab === "videos" || tab === "ai" || tab === "songs") && (
            <p className="muted">列表按默认保留文件显示差异。确认时会按实际保留文件重新核对。</p>
          )}
        </>
      ) : result.mode === "find" ? (
        <p>
          {s.removed > 0 ? "清单现剩" : "扫描时查了"} <b>{count(s.files)}</b> 个文件（{size(s.bytes)}），现在
          {groups.length > 0 ? (
            <>
              有 <b>{count(groups.length)}</b> 组重复，理论可省 <b>{size(saving)}</b>
            </>
          ) : (
            s.removed > 0 ? "清单中已没有重复组" : "没有查到重复的文件"
          )}
        </p>
      ) : (
        <>
          <p>
            B 侧{s.removed > 0 ? "现剩" : "发现"} <b>{count(b.files)}</b> 个文件，与 A 侧主内容相同的 <b>{count(b.matched)}</b> 个，未匹配 {count(Math.max(0, b.files - b.matched - b.unchecked))} 个，未核验 {count(b.unchecked)} 个。A 侧{s.removed > 0 ? "现剩" : "发现"} {count(a.files)} 个，全部保留。
          </p>
          {b.matched > 0 && groups.length === 0 && (
            <p className="callout">两侧的硬链接指向同一份数据，计入匹配数量。没有独立副本可清理。</p>
          )}
          {(a.streams > 0 || b.streams > 0) && (
            <p className="callout">
              匹配文件中，A 侧 {count(a.streams)} 个、B 侧 {count(b.streams)} 个含附加数据流、扩展属性或无法确认。主内容相同不代表附加数据已备份。
            </p>
          )}
          {partial && (
            <p className="callout">
              {a.unchecked > 0 && `A 侧有 ${count(a.unchecked)} 个文件未核验。`}
              {(a.unknown_dirs > 0 || b.unknown_dirs > 0) && `另有文件夹无法读取，A 侧 ${count(a.unknown_dirs)} 个、B 侧 ${count(b.unknown_dirs)} 个。`}
              空文件、无法读取的文件及受影响的匹配计入未核验，请勿据此判断备份完整。
            </p>
          )}
        </>
      )}
      {tab === "files" && <p className="muted">{when}{s.removed > 0 && `，已从清单移除 ${count(s.removed)} 份。剩余数量按本次处理结果更新，磁盘后续变化请重扫。`}</p>}
      {(tab === "docs" || tab === "files") && s.excluded_docs > 0 && (
        <p className="callout">另有 {count(s.excluded_docs)} 份文档位于受保护的项目或软件目录，未参加正文比对。</p>
      )}
      {tab !== "files" && s.limited && <p className="callout">部分相似候选未逐一核对，可缩小范围重扫。</p>}
      {related > 0 && <p className="muted">另有 {count(related)} 个直接匹配，只供查看，不参与本组删除。</p>}
    </div>
  );
}

export function ResultsPane(p: {
  result: Result;
  settings: Settings;
  filter: Filter;
  onFilter: (f: Filter) => void;
  groups: Group[];
  rows: Row[];
  onExpand: (key: number) => void;
  ticks: Ticks;
  onDefaults: () => void;
  onNone: () => void;
  onSettings: (next: Settings) => void;
  actions: ListActions;
}) {
  const { result, filter, onFilter, groups } = p;
  const b = result.stats.sides[1];
  const search = useRef<HTMLInputElement>(null);
  useEffect(() => {
    const find = (e: KeyboardEvent) => {
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "f") {
        e.preventDefault();
        search.current?.select();
      }
    };
    addEventListener("keydown", find);
    return () => removeEventListener("keydown", find);
  }, []);

  const tab = filter.category;
  if (tab === "skips") return <Skips result={result} />;
  if (tab !== "files" && result.stats[tab] === null) return <NotLooked {...p} tab={tab} />;
  const all = groupsOf(result, tab);
  const set = (part: Partial<Filter>) => onFilter({ ...filter, ...part });
  const { text, kind, minSize, sort } = filter;
  return (
    <>
      <Summary result={result} tab={tab} />
      {(all.length > 0 || tab !== "files") && (
        <div className="toolbar">
          <label className="search">
            <Icon name="search" />
            <input
              ref={search}
              value={text}
              placeholder="搜文件名或文件夹"
              title="单个空格分隔关键词，连续空格按原文查找"
              aria-label="搜索"
              spellCheck={false}
              onChange={(e) => set({ text: e.target.value })}
              onKeyDown={(e) => e.key === "Escape" && set({ text: "" })}
            />
          </label>
          {tab === "files" ? (
            <select value={kind} aria-label="类型" onChange={(e) => set({ kind: e.target.value as Kind | "all" })}>
              <option value="all">全部类型</option>
              {(Object.entries(KIND_NAMES) as [Kind, string][]).map(([id, name]) => (
                <option key={id} value={id}>
                  {name}
                </option>
              ))}
            </select>
          ) : (
            <select
              value={p.settings.level}
              aria-label="多像才算"
              title={HINTS[tab] ? HINTS[tab][p.settings.level] : LEVELS.find((l) => l[0] === p.settings.level)?.[2]}
              onChange={(e) => p.onSettings({ ...p.settings, level: e.target.value as Level })}
            >
              {LEVELS.map(([id, name]) => (
                <option key={id} value={id}>
                  {name}
                </option>
              ))}
            </select>
          )}
          <select value={minSize} aria-label="大小" onChange={(e) => set({ minSize: Number(e.target.value) })}>
            {SIZES.map(([value, name]) => (
              <option key={value} value={value}>
                {name}
              </option>
            ))}
          </select>
          <select value={sort} aria-label="排序" onChange={(e) => set({ sort: e.target.value as Sort })}>
            {SORTS.map(([id, name]) => (
              <option key={id} value={id}>
                {name}
              </option>
            ))}
          </select>
          <span className="grow" />
          {!neverTicked(tab) && (
            <button className="link" onClick={p.onDefaults} title={result.mode === "compare" ? "保留 A 侧，只勾选 B 侧可清理的文件" : `按“优先文件夹 → ${tab === "files" ? "日期最早" : "画质最好"}”的规则重新勾选下面列出的`}>
              恢复默认勾选
            </button>
          )}
          <button className="link" onClick={p.onNone} title="把下面列出的全部去掉勾选">
            全部不勾
          </button>
        </div>
      )}
      {p.rows.length > 0 ? (
        <GroupList
          result={result}
          groups={groups}
          rows={p.rows}
          onExpand={p.onExpand}
          ticks={p.ticks}
          filterKey={JSON.stringify(filter)}
          actions={p.actions}
        />
      ) : (
        <div className="empty">
          {all.length === 0 ? (
            <>
              <Icon name="check" size={40} />
              <h1>{tab !== "files" ? `没有查到${LIKE[tab]}${ending(tab)}` : result.stats.removed > 0 ? "清单中已没有重复组" : result.mode === "find" ? "没有查到重复的文件" : b.matched > 0 ? "没有可清理的独立副本" : "未查到两边相同的文件"}</h1>
              {result.stats.skipped > 0 && <p className="muted">有 {count(result.stats.skipped)} 个没能检查，在左边“没能检查”里。</p>}
            </>
          ) : (
            <>
              <h1>没有符合筛选条件的</h1>
              <button onClick={() => onFilter({ ...NO_FILTER, category: tab, sort })}>清除筛选</button>
            </>
          )}
        </div>
      )}
    </>
  );
}

/** 上次扫描没比图片、视频或文档：说清楚为什么，以及怎么打开 */
function NotLooked({ result, settings, tab, onSettings }: { result: Result; settings: Settings; tab: Exclude<Tab, "files">; onSettings: (next: Settings) => void }) {
  const what = WHAT[tab];
  if ((tab === "videos" || tab === "clips" || tab === "songs") && result.stats.no_video_tool) {
    return (
      <div className="empty">
        <h1>没找到读视频和音乐用的 ffmpeg.exe</h1>
        <p className="muted">把 ffmpeg.exe 放到本程序旁边，重新打开程序，再扫描一次。</p>
      </div>
    );
  }
  if (tab === "ai" && result.stats.no_ai) {
    return (
      <div className="empty">
        <h1>AI 没能启动</h1>
        <p className="muted">请确认本程序旁边有 ai 文件夹，里面有 dinov2-small.onnx 和 onnxruntime.dll，然后重新打开程序，再扫描一次。</p>
      </div>
    );
  }
  const on = settings[tab] && (tab !== "clips" || settings.videos) && (tab !== "ai" || settings.images || settings.videos);
  return (
    <div className="empty">
      <h1>{tab === "ai" ? "上次扫描没有用 AI 看图" : tab === "clips" ? "上次扫描没有找视频片段" : tab === "songs" || tab === "setups" ? `上次扫描没有找${LIKE[tab]}` : `上次扫描没有比${what}的${SENSE[tab]}`}</h1>
      {on ? (
        <p className="muted">
          {tab === "ai" ? "点右上角的“重新扫描”，就会用 AI 找裁过、翻转、调过色的。第一次每个都要看一遍，看过的会记住。" : `点右上角的“重新扫描”，就会找${LIKE[tab]}${ending(tab)}。已有缓存会重新核对。`}
        </p>
      ) : (
        <button onClick={() => onSettings({ ...settings, ...(tab === "clips" && { videos: true }), ...(tab === "ai" && !settings.images && !settings.videos && { images: true }), [tab]: true })}>
          下次扫描{tab === "ai" ? "用 AI 看图" : tab === "songs" || tab === "setups" ? `找${LIKE[tab]}` : `找${tab === "clips" ? "" : "相似"}${what}`}
        </button>
      )}
    </div>
  );
}

function Skips({ result }: { result: Result }) {
  const s = result.stats;
  const shown = result.skips.length;
  return (
    <div className="skips">
      <h1>{s.skipped > 0 ? `${count(s.skipped)} 个没能检查` : "没有检查失败的记录"}</h1>
      <p className="muted">
        {s.skipped > 0 && "这里列出未完成的检查。画面、文字或声音读不出来时，文件本身仍可能通过字节比对，并在“相同文件”里被勾选。删除前请核对确认清单。"}
        {s.links > 0 && `另外有 ${count(s.links)} 个指向别处的链接没有进去看，免得同一份文件数两遍。`}
        {s.excluded > 0 && `按规则跳过了 ${count(s.excluded)} 个文件夹（系统文件夹、回收站，以及设置里排除的）。`}
      </p>
      {shown > 0 && (
        <table>
          <thead>
            <tr>
              <th>原因</th>
              <th>位置</th>
            </tr>
          </thead>
          <tbody>
            {result.skips.map((skip, i) => (
              <tr key={i}>
                <td className="nowrap">{skip.reason}</td>
                <td>{skip.path}</td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
      {s.skipped > shown && <p className="muted">这里只列前 {count(shown)} 个。{s.skipped > 20000 ? "表格最多列出前 20,000 条，可分目录重扫。" : "可导出清单查看其余记录。"}</p>}
    </div>
  );
}

export function BottomBar({ tally, hidden, onExport, onRemove }: {
  tally: Tally;
  /** 勾了但被筛选挡住的有几个 */
  hidden: number;
  onExport: () => void;
  onRemove?: (action: Action) => void;
}) {
  if (!onRemove) {
    return (
      <footer className="bottom">
        <span className="tally muted">清单包含没能检查的文件和目录。</span>
        <button onClick={onExport}>导出清单</button>
      </footer>
    );
  }
  const none = tally.keys.length === 0;
  return (
    <footer className="bottom">
      <div className="tally">
        {none ? (
          <span className="muted">还没有勾选要删的</span>
        ) : (
          <span>
            已勾选 <b>{count(tally.files)} 个文件</b>，共 <b>{size(tally.bytes)}</b>
          </span>
        )}
        {hidden > 0 && <span className="muted">另有 {count(hidden)} 个已勾选但未显示或仅供对照，本次不处理</span>}
      </div>
      <button onClick={onExport}>导出清单</button>
      <button className="primary" disabled={none} onClick={() => onRemove("recycle")}>
        移到回收站
      </button>
      <button className="danger quiet" disabled={none} onClick={() => onRemove("delete")}>
        永久删除
      </button>
    </footer>
  );
}
