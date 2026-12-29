import { useEffect, useRef, useState } from "react";
import { openItem, type Group, type Item, type Result } from "../lib/api.ts";
import { clock, count, day, fullPath, size } from "../lib/format.ts";
import { request, type Picture } from "../lib/pictures.ts";
import { aiNotes, inScope, pictureOf, previewPage, type Ticks } from "../lib/results.ts";
import { Dialog, PathText } from "./ui.tsx";

/** 视频默认看这个位置：开头常常是黑的 */
const START = 0.3;

/** 换到视频的另一个时刻时，新画面出来之前先留着旧的，免得一闪一闪 */
function usePicture(scan: number, key: number, edge: number, part: number | null, frame = 0): { picture: Picture | string | null; waiting: boolean } {
  const id = `${scan}/${key}/${edge}/${frame}`;
  const [loaded, setLoaded] = useState<{ id: string; part: number | null; picture: Picture | string } | null>(null);
  useEffect(
    () => request(scan, key, edge, part, (picture) => setLoaded({ id, part, picture }), frame),
    [scan, key, edge, part, id, frame],
  );
  const mine = loaded?.id === id ? loaded : null;
  return { picture: mine?.picture ?? null, waiting: mine?.part !== part };
}

function Canvas({ picture }: { picture: Picture }) {
  const ref = useRef<HTMLCanvasElement>(null);
  const { image } = picture;
  useEffect(() => {
    ref.current!.getContext("2d")!.putImageData(image, 0, 0);
  }, [image]);
  return <canvas ref={ref} width={image.width} height={image.height} />;
}

/** 列表每一行前面的小图 */
export function Thumb({ scan, item, onOpen }: { scan: number; item: Item; onOpen: () => void }) {
  const video = pictureOf(item.name) === "video";
  const { picture } = usePicture(scan, item.key, 160, video ? START : null);
  const failed = typeof picture === "string";
  return (
    <button
      className="thumb"
      disabled={failed}
      title={failed ? picture : "点开并排放大看"}
      aria-label={`放大看 ${item.name}`}
      onClick={(e) => {
        // 小图在勾选行里面，点它不能顺带改勾选
        e.preventDefault();
        e.stopPropagation();
        onOpen();
      }}
      onDoubleClick={(e) => e.stopPropagation()}
    >
      {failed ? <span>无预览</span> : picture && <Canvas picture={picture} />}
      {video && item.media && !failed && <span className="length">{clock(item.media.seconds)}</span>}
      {!video && item.media && item.media.frames > 1 && <span className="length">{count(item.media.frames)} 帧/页</span>}
    </button>
  );
}

/** 一组的几份并排放大；视频可以拖到任意时刻，几份一起换 */
export function Compare({ result, groups, at, start, ticks, readOnly = false, onMove, onToggle, onClose, onFail }: {
  result: Result;
  groups: Group[];
  /** 正在看第几组 */
  at: number;
  start?: number;
  readOnly?: boolean;
  ticks: Ticks;
  onMove: (at: number) => void;
  onToggle: (group: Group, key: number) => void;
  onClose: () => void;
  onFail: (e: unknown) => void;
}) {
  const group = groups[at];
  const first = group.items[0];
  const [position, setPosition] = useState({ at, page: 0 });
  const batch = position.at === at ? position.page : 0;
  const { shown, pages, total } = previewPage(group, start, batch);
  const move = (index: number) => {
    setPosition({ at: index, page: 0 });
    onMove(index);
  };
  const similar = group.items.some((i) => i.score !== undefined);
  const ai = group.items.some((i) => i.ai);
  const video = shown.some((i) => pictureOf(i.name) === "video");
  const frames = Math.max(1, ...shown.map((i) => i.media?.frames || 1));
  const [frame, setFrame] = useState(0);
  const page = Math.min(frame, frames - 1);
  useEffect(() => setFrame(0), [at]);
  const [part, setPart] = useState(START);
  // 拖动时等手停一下再去读
  const [settled, setSettled] = useState(START);
  useEffect(() => {
    const timer = setTimeout(() => setSettled(part), 150);
    return () => clearTimeout(timer);
  }, [part]);
  useEffect(() => {
    const turn = (e: KeyboardEvent) => {
      if ((e.target as HTMLElement).tagName === "INPUT") return;
      if (e.key === "ArrowLeft" && at > 0) move(at - 1);
      if (e.key === "ArrowRight" && at < groups.length - 1) move(at + 1);
    };
    addEventListener("keydown", turn);
    return () => removeEventListener("keydown", turn);
  }, [at, groups.length, onMove]);

  return (
    <Dialog
      title={`${first.name}：${count(total)} 份`}
      size="full"
      onClose={onClose}
      actions={
        <>
          <span className="muted grow">
            第 {count(at + 1)} / {count(groups.length)} 组
          </span>
          <button disabled={at === 0} onClick={() => move(at - 1)}>
            上一组
          </button>
          <button disabled={at === groups.length - 1} onClick={() => move(at + 1)}>
            下一组
          </button>
          <button className="primary" autoFocus onClick={onClose}>
            好
          </button>
        </>
      }
    >
      <p className="muted">
        {ai
          ? "这是 AI 认为像的，也核对过位置，但仍可能看错，请自己看一眼。"
          : similar
          ? "这几份只是看着像，内容并不相同。百分数是和默认要留的那份比的。"
          : `扫描时比对了主内容，附加数据可能不同，每份 ${size(group.size)}。`}
        {readOnly ? "这是额外的直接匹配，仅供对照，不参与本组删除。" : result.mode === "compare" ? "A 侧保留，只有 B 侧可勾选。" : "点“要删”或“留下”可以改。"}
      </p>
      {pages > 1 && (
        <div className="moment">
          <button disabled={batch === 0} onClick={() => setPosition({ at, page: batch - 1 })}>上一批</button>
          <span>组内第 {batch + 1} / {pages} 批，每批都显示第一份作对照</span>
          <button disabled={batch + 1 === pages} onClick={() => setPosition({ at, page: batch + 1 })}>下一批</button>
        </div>
      )}
      {video && (
        <label className="moment">
          <span>看哪个时刻</span>
          <input
            type="range"
            min={0}
            max={0.99}
            step={0.01}
            value={part}
            onChange={(e) => setPart(Number(e.target.value))}
            aria-label="看视频的哪个时刻"
          />
          <span className="nowrap">{first.media ? `${clock(first.media.seconds * part)} / ${clock(first.media.seconds)}` : `${Math.round(part * 100)}%`}</span>
        </label>
      )}
      {!video && frames > 1 && (
        <div className="moment">
          <button disabled={page === 0} onClick={() => setFrame(page - 1)}>上一帧/页</button>
          <input type="range" aria-label="查看第几帧或页" min={0} max={frames - 1} value={page} onChange={(e) => setFrame(Number(e.target.value))} />
          <span className="nowrap">{page + 1} / {frames}</span>
          <button disabled={page === frames - 1} onClick={() => setFrame(page + 1)}>下一帧/页</button>
        </div>
      )}
      <div className={shown.length <= 2 ? "gallery two" : "gallery"}>
        {shown.map((item) => (
          <Large
            key={item.key}
            scan={result.finished}
            item={item}
            dir={result.dirs[item.dir]}
            part={video ? settled : null}
            frame={page < (item.media?.frames || 1) ? page : 0}
            absent={!video && page >= (item.media?.frames || 1) ? "这一份没有这帧或页" : undefined}
            ticked={inScope(group, item.key) && ticks.has(item.key)}
            locked={result.mode === "compare" && item.side === 0}
            reference={readOnly || !inScope(group, item.key)}
            onToggle={() => onToggle(group, item.key)}
            onOpen={() => void openItem(item.key).catch(onFail)}
          />
        ))}
      </div>
    </Dialog>
  );
}

export function Large({ scan, item, dir, part, frame = 0, absent, ticked, locked = false, reference = false, onToggle, onOpen }: {
  scan: number;
  item: Item;
  dir: string;
  part: number | null;
  frame?: number;
  /** 没有画面可看时写的话 */
  absent?: string;
  ticked: boolean;
  locked?: boolean;
  reference?: boolean;
  onToggle: () => void;
  onOpen: () => void;
}) {
  const { picture, waiting } = usePicture(scan, item.key, 1000, part, frame);
  const good = picture !== null && typeof picture !== "string";
  const facts = [
    good && `${picture.width} × ${picture.height}`,
    size(item.size),
    !absent && item.media?.cover && frame === 0 ? "独立静态封面" :
      !absent && item.media?.frame_ms?.[frame] !== undefined && `本帧停留 ${item.media.frame_ms[frame]} 毫秒`,
    item.media && item.media.seconds > 0 && clock(item.media.seconds),
    item.media?.loops != null && (item.media.loops === 0 ? "无限循环" : `播放 ${item.media.loops} 次`),
    item.media?.video_alpha && "含透明通道",
    item.media?.attachments && "含附件",
    `修改日期 ${day(item.mtime)}`,
  ];
  return (
    <figure>
      <div className={waiting && good ? "frame waiting" : "frame"}>
        {absent ? <span className="muted">{absent}</span> : good ? <Canvas picture={picture} /> : <span className="muted">{picture ?? "正在打开…"}</span>}
      </div>
      <figcaption>
        <span className="caption-top">
          <button
            className={ticked ? "badge cutting" : "badge keep"}
            aria-pressed={ticked}
            disabled={locked || reference}
            onClick={onToggle}
            title={reference ? "仅供对照，不参与本次处理" : locked ? "A 侧只保留，不会删除" : ticked ? "点一下改成留下" : "点一下改成要删"}
          >
            {reference ? "仅供对照" : locked ? "A 侧保留" : ticked ? "要删" : "留下"}
          </button>
          <span className="caption-name" title={fullPath(dir, item.name)}>
            {item.name}
          </span>
          {item.score !== undefined && !item.media_warning && !item.clip && !item.ai && <span className="nowrap">像 {Math.floor(item.score)}%</span>}
          <button className="link" onClick={onOpen}>
            {part === null ? "打开原图" : "播放"}
          </button>
        </span>
        {item.media_warning && <span className="facts"><b className="some">{item.media_warning}</b></span>}
        {item.media && item.media.seconds > 0 && (
          <span className="facts">
            视频轨 {item.media.video_tracks ?? 1} 条 · {tracks("音轨", item.media.audio)} · {tracks("字幕", item.media.subtitles)}
          </span>
        )}
        {item.ai && (
          <span className="facts">
            {aiNotes(item.ai).map((n) => (
              <b key={n.text} className={n.lost ? "some" : "none"}>
                {n.text}
              </b>
            ))}
          </span>
        )}
        <PathText path={dir} />
        <span className="muted">{facts.filter(Boolean).join("，")}</span>
      </figcaption>
    </figure>
  );
}

function tracks(label: string, languages: string[]): string {
  const names = languages.map((s) => s === "und" ? "未标语言" : s).join("、");
  return `${label} ${languages.length} 条${names ? `（${names}）` : ""}`;
}
