// 结果列表。可能有几十万行，只画看得见的那些。
import { useVirtualizer } from "@tanstack/react-virtual";
import { memo, useCallback, useEffect, useMemo, useRef, useState, type MouseEvent, type ReactNode } from "react";
import { FLAG, type Group, type Item, type Result, type Why } from "../lib/api.ts";
import { chars, clock, count, date, day, duration, fullPath, size } from "../lib/format.ts";
import { aiNotes, comparisonItems, extension, heightOf, inScope, kindOf, pictureOf, setupNotes, songNotes, soundOf, targets, type Row, type Ticks } from "../lib/results.ts";
import { ClipCompare, placeOf } from "./ClipCompare.tsx";
import { Compare, Thumb } from "./Pictures.tsx";
import { TextCompare } from "./TextCompare.tsx";
import { Menu, PathText, type MenuEntry } from "./ui.tsx";

const REASONS: Record<Why, string> = {
  priority: "在优先文件夹里",
  best_quality: "画质最好",
  largest: "尺寸最大",
  most_text: "内容最全",
  newest: "日期最新",
  longest: "时长最长",
  best_sound: "完整且音质最好",
  newest_version: "版本最新",
  oldest: "日期最早",
  plain_name: "名字不像副本",
  created_first: "最先放进来的",
  shortest_path: "位置最浅",
  side_a: "",
  nothing: "",
};

const BADGES: { flag: number; text: string; hint: string }[] = [
  { flag: FLAG.attributes, text: "只读、隐藏或系统", hint: "只读、隐藏或系统文件，不自动勾选" },
  { flag: FLAG.dirAttributes, text: "隐藏或系统目录", hint: "所在目录、上级目录或联接入口有隐藏或系统属性，不自动勾选" },
  { flag: FLAG.stream, text: "附加数据", hint: "含 NTFS 附加数据流、扩展属性或无法确认。删除前须核对附加数据" },
  { flag: FLAG.format, text: "格式不同", hint: "同一内容使用了不同的文件名或格式，请核对能正常打开的版本" },
  { flag: FLAG.maybeSame, text: "可能是同一个文件", hint: "两份在不同的网络盘上，名字也一样，可能只是同一个文件的两条路径，不能删" },
  { flag: FLAG.program, text: "程序文件", hint: "属于某个软件，删掉可能让它打不开，所以没有自动勾选" },
  { flag: FLAG.project, text: "项目文件", hint: "属于某个开发项目，删掉可能让它坏掉，所以没有自动勾选" },
  { flag: FLAG.appData, text: "软件数据", hint: "软件自己存的数据，删掉可能影响它，所以没有自动勾选" },
  { flag: FLAG.hardLink, text: "硬链接", hint: "这份数据在别处还有一个名字，删掉这个名字不会腾出空间" },
  { flag: FLAG.noRecycle, text: "无回收站", hint: "所在的盘没有回收站，只能永久删除" },
];

export interface ListActions {
  toggle: (group: Group, key: number) => void;
  keepOnly: (group: Group, key: number) => void;
  keepAll: (group: Group) => void;
  open: (item: Item) => void;
  reveal: (item: Item) => void;
  prefer: (path: string) => void;
  copy: (path: string) => void;
  fail: (e: unknown) => void;
}

interface Props {
  result: Result;
  groups: Group[];
  rows: Row[];
  onExpand: (key: number) => void;
  ticks: Ticks;
  /** 换了筛选条件就回到最上面 */
  filterKey: string;
  actions: ListActions;
}

export function GroupList({ result, groups, rows, onExpand, ticks, filterKey, actions }: Props) {
  const box = useRef<HTMLDivElement>(null);
  const [menu, setMenu] = useState<{ x: number; y: number; entries: MenuEntry[] } | null>(null);
  const [viewing, setViewing] = useState<{ group: Group; key: number } | null>(null);
  const [related, setRelated] = useState<Group | null>(null);
  const browsing = viewing !== null;
  const pictures = useMemo(() => !browsing ? [] : groups.filter((g) =>
    !g.items.some((i) => i.clip) && comparisonItems(g).some((i) => pictureOf(i.name)),
  ), [groups, browsing]);
  const at = viewing ? pictures.indexOf(viewing.group) : -1;
  const [watching, setWatching] = useState<number | null>(null);
  const view = useCallback(
    (group: Group, item: Item) => {
      if (group.items.some((i) => i.clip)) setWatching(item.key);
      else setViewing({ group, key: item.key });
    },
    [],
  );
  const [reading, setReading] = useState<number | null>(null);
  const list = useVirtualizer({
    count: rows.length,
    getScrollElement: () => box.current,
    estimateSize: (i) => heightOf(rows[i]),
    // 行有变化时换一个函数，让它重新量每一行的高度
    getItemKey: useCallback((i: number) => i, [rows]),
    overscan: 12,
  });
  useEffect(() => {
    if (box.current) box.current.scrollTop = 0;
  }, [filterKey, result.finished]);

  const closeMenu = useCallback(() => setMenu(null), []);
  const showMenu = useCallback(
    (e: MouseEvent, group: Group, item: Item) => {
      e.preventDefault();
      const dir = result.dirs[item.dir];
      const path = fullPath(dir, item.name);
      const entries: MenuEntry[] = [
        { label: "打开", run: () => actions.open(item) },
        { label: "打开所在位置", run: () => actions.reveal(item) },
        { label: "复制完整路径", run: () => actions.copy(path) },
      ];
      if (result.mode === "find") {
        if (!group.scope) entries.push({ label: "只留这份，其余都勾上", run: () => actions.keepOnly(group, item.key) });
        entries.push({
          label: "以后优先保留这个文件夹里的",
          run: () => actions.prefer(dir),
        });
      }
      setMenu({ x: e.clientX, y: e.clientY, entries });
    },
    [result, actions],
  );

  return (
    <div className="list" ref={box} tabIndex={-1}>
      <div style={{ height: list.getTotalSize(), position: "relative" }}>
        {list.getVirtualItems().map((v) => {
          const row = rows[v.index];
          return (
            <div key={v.key} className="slot" style={{ height: v.size, transform: `translateY(${v.start}px)` }}>
              {row.type === "head" && <Head group={row.group} ticks={ticks} compare={result.mode === "compare"} onKeepAll={actions.keepAll} />}
              {row.type === "item" && (
                <ItemRow
                  group={row.group}
                  item={row.item}
                  dir={result.dirs[row.item.dir]}
                  last={row.last}
                  ticked={inScope(row.group, row.item.key) && ticks.has(row.item.key)}
                  compare={result.mode === "compare"}
                  scan={result.finished}
                  picture={pictureOf(row.item.name) !== null}
                  onView={view}
                  onRead={setReading}
                  actions={actions}
                  onMenu={showMenu}
                />
              )}
              {row.type === "related" && (
                <Related row={row} result={result} actions={actions} onPreview={setRelated} />
              )}
              {row.type === "more" && (
                <div className="row extra last">
                  <button className="link" onClick={() => onExpand(row.group.items[0].key)}>
                    还有 {count(row.hidden.length)} 份没展开
                  </button>
                  <Hidden items={row.hidden} ticks={ticks} />
                </div>
              )}
              {row.type === "cut" && (
                <div className="cut muted">还有 {count(row.hidden)} 组没显示，不会参与这次删除。请用搜索或筛选缩小范围。</div>
              )}
            </div>
          );
        })}
      </div>
      {viewing !== null && at >= 0 && (
        <Compare
          result={result}
          groups={pictures}
          at={at}
          start={viewing.key}
          ticks={ticks}
          onMove={(index) => setViewing({ group: pictures[index], key: pictures[index].items[0].key })}
          onToggle={actions.toggle}
          onClose={() => setViewing(null)}
          onFail={actions.fail}
        />
      )}
      {related && (
        related.items[1].clip ? (
          <ClipCompare result={result} groups={[related]} start={related.items[1].key} ticks={new Set()} readOnly
            onToggle={() => {}} onClose={() => setRelated(null)} onFail={actions.fail} />
        ) : related.items[0].text || related.items[1].text ? (
          <TextCompare result={result} groups={[related]} start={related.items[1].key} ticks={new Set()} readOnly
            onToggle={() => {}} onClose={() => setRelated(null)} onFail={actions.fail} />
        ) : (
          <Compare result={result} groups={[related]} at={0} ticks={new Set()} readOnly
            onMove={() => {}} onToggle={() => {}} onClose={() => setRelated(null)} onFail={actions.fail} />
        )
      )}
      {watching !== null && (
        <ClipCompare
          result={result}
          groups={groups}
          start={watching}
          ticks={ticks}
          onToggle={actions.toggle}
          onClose={() => setWatching(null)}
          onFail={actions.fail}
        />
      )}
      {reading !== null && (
        <TextCompare
          result={result}
          groups={groups}
          start={reading}
          ticks={ticks}
          onToggle={actions.toggle}
          onClose={() => setReading(null)}
          onFail={actions.fail}
        />
      )}
      {menu && <Menu {...menu} onClose={closeMenu} />}
    </div>
  );
}

function Related({ row, result, actions, onPreview }: {
  row: Extract<Row, { type: "related" }>; result: Result; actions: ListActions; onPreview: (g: Group) => void;
}) {
  const { via, item, score } = row;
  const picture = pictureOf(item.name);
  const preview = () => onPreview({
    items: [{ ...via, keep: true, score: undefined, clip: undefined, ai: undefined, media_warning: undefined }, { ...item, keep: false, score }],
    why: "nothing", saving: 0, size: Math.max(via.size, item.size),
  });
  return (
    <div className={`row item${row.last ? " last" : ""}`}>
      <span className="badge plain">只读</span>
      {picture && <Thumb scan={result.finished} item={item} onOpen={preview} />}
      <span className="item-name with-facts">
        <span className="name" title={item.name}>{item.name}</span>
        <span className="facts" title={fullPath(result.dirs[via.dir], via.name)}>与 {via.name} 直接匹配{score > 0 && ` · ${Math.floor(score)}%`}</span>
        <span className="facts">不参与本组删除</span>
      </span>
      <PathText path={result.dirs[item.dir]} />
      {(picture || via.text || item.text) && <button onClick={preview}>{picture ? "并排查看" : "看差别"}</button>}
      <button onClick={() => actions.reveal(item)}>位置</button>
    </div>
  );
}

function Hidden({ items, ticks }: { items: Item[]; ticks: Ticks }) {
  const n = items.filter((i) => ticks.has(i.key)).length;
  return n > 0 ? <span className="muted">其中 {count(n)} 份已勾选，展开后才会处理</span> : null;
}

function Head({ group, ticks, compare, onKeepAll }: { group: Group; ticks: Ticks; compare: boolean; onKeepAll: (g: Group) => void }) {
  const active = targets(group);
  if (active.length === 0 && group.related?.length) {
    return <div className="head"><span className="head-name">额外直接匹配</span><span className="muted">{count(group.related.length)} 份 · 仅供查看</span></div>;
  }
  const name = (active[0] ?? group.items[0]).name;
  const any = active.some((i) => ticks.has(i.key));
  const similar = group.items.some((i) => i.score !== undefined);
  return (
    <div className="head">
      <span className={`kind ${kindOf(name)}`}>{extension(name).slice(0, 4).toUpperCase() || "文件"}</span>
      <span className="head-name" title={name}>
        {name}
      </span>
      <span className="muted nowrap">
        {group.scope && `当前 ${count(group.scope.size)} / `}{count(group.items.length)} 份 · {group.items[0].text ? "文字有相同的" : group.items[0].song ? "同一首歌" : group.items[0].setup ? "同一个软件" : group.items.some((i) => i.clip) ? "长视频和它的片段" : group.items.some((i) => i.ai) ? "AI 认为像" : similar ? "看着像" : `每份 ${size(group.size)}`}
      </span>
      <span className="grow" />
      {any && (
        <button className="link on-hover" onClick={() => onKeepAll(group)}>
          {group.scope ? "当前列出的都留" : "这组都留"}
        </button>
      )}
      {!compare && !group.scope && group.saving > 0 && <span className="saving nowrap">理论可省 {size(group.saving)}</span>}
    </div>
  );
}

const ItemRow = memo(function ItemRow({
  group,
  item,
  dir,
  last,
  ticked,
  compare,
  scan,
  picture,
  onView,
  onRead,
  actions,
  onMenu,
}: {
  group: Group;
  item: Item;
  dir: string;
  last: boolean;
  ticked: boolean;
  compare: boolean;
  scan: number;
  picture: boolean;
  onView: (group: Group, item: Item) => void;
  onRead: (key: number) => void;
  actions: ListActions;
  onMenu: (e: MouseEvent, group: Group, item: Item) => void;
}) {
  const badges: ReactNode[] = [];
  const reference = !inScope(group, item.key);
  const similar = group.items.some((i) => i.score !== undefined);
  if (reference) {
    badges.push(<span className="badge plain" key="reference">仅供对照</span>);
  } else if (item.keep && !ticked && !compare) {
    const reason = group.why === "best_sound" && item.song?.track_warning ? "录音需核对" : REASONS[group.why];
    badges.push(
      <span className="badge keep" key="keep">
        保留{reason && ` · ${reason}`}
      </span>,
    );
  }
  if ((item.flags & FLAG.runs) && !(item.flags & FLAG.program)) {
    badges.push(<span className="badge warn" key="runs" title="可执行文件，不自动勾选">可执行文件</span>);
  }
  for (const badge of BADGES) {
    if (item.flags & badge.flag) {
      badges.push(
        <span className={badge.flag === FLAG.noRecycle ? "badge plain" : "badge warn"} key={badge.flag} title={badge.hint}>
          {badge.text}
        </span>,
      );
    }
  }
  const act = (run: () => void) => (e: MouseEvent) => {
    // 按钮在勾选行里面，点它不能顺带改勾选
    e.preventDefault();
    e.stopPropagation();
    run();
  };
  return (
    <label
      className={`row item${ticked ? " ticked" : ""}${last ? " last" : ""}`}
      onContextMenu={(e) => onMenu(e, group, item)}
      onDoubleClick={act(() => actions.open(item))}
    >
      <input
        type="checkbox"
        checked={ticked}
        disabled={reference || (compare && item.side === 0)}
        title={reference ? "筛选范围外，仅供对照" : compare && item.side === 0 ? "A 侧只保留，不会删除" : undefined}
        onChange={() => actions.toggle(group, item.key)}
        aria-label={`${ticked ? "已勾选，要删除" : "保留"} ${fullPath(dir, item.name)}`}
      />
      {compare && <span className={item.side === 0 ? "ab a" : "ab b"}>{item.side === 0 ? "A" : "B"}</span>}
      {picture && <Thumb scan={scan} item={item} onOpen={() => onView(group, item)} />}
      {item.text ? (
        <span className="item-name with-facts" title={item.name}>
          <span className="name">{item.name}</span>
          <TextFacts item={item} />
        </span>
      ) : item.song || item.setup ? (
        <span className="item-name with-facts" title={item.name}>
          <span className="name">{item.name}</span>
          <span className="facts" title={item.song?.track_warning ?? undefined}>
            {item.setup && <span className="version">{item.setup.version ? `版本 ${item.setup.version}` : "没写版本"}</span>}
            {!item.keep && <Notes list={item.song ? songNotes(item.song) : setupNotes(item.setup!)} />}
            {(item.song ? [item.song.tracks ? `${item.song.tracks} 条音轨` : "", soundOf(item.song), clock(item.song.seconds), size(item.size)] : [size(item.size), item.setup!.name]).filter(Boolean).join(" · ")}
          </span>
        </span>
      ) : similar && item.media ? (
        <span className="item-name with-facts" title={item.name}>
          <span className="name">{item.name}</span>
          {item.media_warning && <span className="facts" title={item.media_warning}><b className="some">{item.media_warning}</b></span>}
          <span className="facts">
            {item.clip ? <ClipFacts clip={item.clip} /> : item.ai ? <AiFacts ai={item.ai} /> : !item.media_warning && item.score !== undefined && <b>像 {Math.floor(item.score)}%</b>}
            {item.media.width} × {item.media.height} · {size(item.size)}
            {item.media.seconds > 0 && ` · ${clock(item.media.seconds)}`}
          </span>
        </span>
      ) : (
        <span className="item-name" title={item.name}>
          {item.name}
        </span>
      )}
      {/* 放在位置前面：后面的按钮只在鼠标移上来时出现，会把它挤走 */}
      {item.text && !item.keep && (
        <button className="link nowrap read" onClick={act(() => onRead(item.key))}>
          看差别
        </button>
      )}
      {item.text && item.keep && <span className="read" />}
      <PathText path={dir} />
      <span className="badges">{badges}</span>
      <span className="when" title={`修改日期 ${date(item.mtime)}`}>
        {day(item.mtime)}
      </span>
      <span className="row-actions">
        <button onClick={act(() => actions.open(item))}>打开</button>
        <button onClick={act(() => actions.reveal(item))}>位置</button>
        {!compare && !group.scope && <button onClick={act(() => actions.keepOnly(group, item.key))}>只留这份</button>}
      </span>
    </label>
  );
});

/** 和要留的那份比，文字上差在哪 */
function TextFacts({ item }: { item: Item }) {
  const { chars: all, only, lacks } = item.text!;
  if (item.keep) return <span className="facts">{chars(all)} · {size(item.size)}</span>;
  return (
    <span className="facts" title="和默认保留的那份比。只比文字，图片和排版没有比">
      {only > 0 ? (
        <b className="some">有 {chars(only)}保留的那份没有</b>
      ) : (
        <b className="none">{lacks > 0 ? "未找到独有文字" : "提取的文字未见差异"}</b>
      )}
      {chars(all)} · {size(item.size)}
    </span>
  );
}

/** AI 找到的，画面差在哪，删了会不会丢东西 */
function AiFacts({ ai }: { ai: NonNullable<Item["ai"]> }) {
  return <Notes list={aiNotes(ai)} />;
}

function Notes({ list }: { list: { text: string; lost: boolean }[] }) {
  return list.map((n) => (
    <b key={n.text} className={n.lost ? "some" : "none"}>
      {n.text}
    </b>
  ));
}

/** 片段在长视频的什么位置，删了会不会丢东西 */
function ClipFacts({ clip }: { clip: NonNullable<Item["clip"]> }) {
  const { parts, missing, sharper } = clip;
  return (
    <>
      <b className={missing > 0 ? "some" : "none"} title={placeOf(parts)}>
        {missing > 0 ? `约 ${missing < 1 ? `${missing.toFixed(3)} 秒` : duration(missing)}未匹配` : "抽样画面覆盖整段"}
      </b>
      {sharper && <b className="some">比保留的更清楚</b>}
      <span title={placeOf(parts)}>{parts.length === 1 ? `在 ${placeOf(parts)} · ` : `分成 ${parts.length} 截 · `}</span>
    </>
  );
}
