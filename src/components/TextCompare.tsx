import { useEffect, useMemo, useState } from "react";
import { compareTexts, openItem, type Difference, type Group, type Item, type Result, type Side, type Whole } from "../lib/api.ts";
import { chars, count, day, fullPath, size } from "../lib/format.ts";
import { comparisonItems, inScope, type Ticks } from "../lib/results.ts";
import { Dialog, PathText } from "./ui.tsx";

/** 章节太多时只写头尾 */
function chapterList(names: string[]): string {
  return names.length <= 6 ? names.join("、") : `${names.slice(0, 3).join("、")} …… ${names[names.length - 1]}（共 ${count(names.length)} 章）`;
}

/** 两份文档并排看：左边是默认要留的，右边是同组的另一份 */
export function TextCompare({ result, groups, start, ticks, readOnly = false, onToggle, onClose, onFail }: {
  result: Result;
  groups: Group[];
  /** 从哪一份开始看 */
  start: number;
  ticks: Ticks;
  readOnly?: boolean;
  onToggle: (group: Group, key: number) => void;
  onClose: () => void;
  onFail: (e: unknown) => void;
}) {
  const pairs = useMemo(
    () => groups.flatMap((group) => comparisonItems(group).filter((i) => !i.keep).map((item) => ({ group, kept: group.items[0], item }))),
    [groups],
  );
  const [key, setKey] = useState(start);
  const at = Math.max(0, pairs.findIndex((p) => p.item.key === key));
  const pair = pairs[at];
  const [loaded, setLoaded] = useState<{ key: number; found: Difference | string } | null>(null);
  const [left, right] = [pair?.kept.key, pair?.item.key];
  useEffect(() => {
    if (left === undefined || right === undefined) return;
    let alive = true;
    const show = (found: Difference | string) => alive && setLoaded({ key: right, found });
    compareTexts(left, right).then(show, (e) => show(String(e)));
    return () => {
      alive = false;
    };
  }, [left, right]);
  if (!pair) return null;
  const { group, kept, item } = pair;
  const found = loaded?.key === item.key ? loaded.found : null;
  const good = found !== null && typeof found !== "string" ? found : null;
  const move = (step: number) => setKey(pairs[at + step].item.key);

  const head = (which: Item, whole: Whole | undefined) => (
    <div className="doc-head">
      <span className="caption-top">
        <button
          className={inScope(group, which.key) && ticks.has(which.key) ? "badge cutting" : "badge keep"}
          aria-pressed={inScope(group, which.key) && ticks.has(which.key)}
          disabled={readOnly || !inScope(group, which.key)}
          onClick={() => onToggle(group, which.key)}
          title={readOnly || !inScope(group, which.key) ? "仅供对照，不参与处理" : ticks.has(which.key) ? "点一下改成留下" : "点一下改成要删"}
        >
          {readOnly || !inScope(group, which.key) ? "仅供对照" : ticks.has(which.key) ? "要删" : "留下"}
        </button>
        <span className="caption-name" title={fullPath(result.dirs[which.dir], which.name)}>
          {which.name}
        </span>
        <button className="link" onClick={() => void openItem(which.key).catch(onFail)}>
          打开
        </button>
      </span>
      <PathText path={result.dirs[which.dir]} />
      <span className="muted">
        {which.text && `${chars(which.text.chars)}，`}
        {size(which.size)}，修改日期 {day(which.mtime)}
      </span>
      {whole && (
        <span className={whole.only > 0 ? "own some" : "own"}>
          {whole.only > 0 ? `有 ${chars(whole.only)}是另一份没有的` : "提取的文字中未发现独有字词"}
          {whole.chapters.length > 0 && `：${chapterList(whole.chapters)}`}
        </span>
      )}
    </div>
  );

  return (
    <Dialog
      title="看差别"
      size="full"
      onClose={onClose}
      actions={
        <>
          <span className="muted grow">
            第 {count(at + 1)} / {count(pairs.length)} 对
          </span>
          <button disabled={at === 0} onClick={() => move(-1)}>
            上一对
          </button>
          <button disabled={at === pairs.length - 1} onClick={() => move(1)}>
            下一对
          </button>
          <button className="primary" autoFocus onClick={onClose}>
            好
          </button>
        </>
      }
    >
      <div className="doc-pair heads">
        {head(kept, good?.a)}
        {head(item, good?.b)}
      </div>
      {found === null && <p className="muted">正在读两份文档…</p>}
      {typeof found === "string" && <p className="callout">{found}</p>}
      {good && (
        <>
          <p className="muted">
            {good.places.length > 0
              ? `下面是 ${count(good.places.length + good.more_places)} 处不同，标了颜色的字是另一份没有的。`
              : good.a.only || good.b.only
                ? "有独有字词未能定位，请打开原件核对。"
                : "提取的文字未见差异。"}
            {good.moved > 0 && `另有 ${count(good.moved)} 处只是断句或先后顺序不同。`}
            长段落只显示差异附近的文字。一般标点、空格、换行、图片和排版没有比。请核对原件中的关键数字和符号。
          </p>
          {good.places.map((p, i) => (
            <section className="place" key={i}>
              <p className="muted">
                {p.chapter && <b>{p.chapter}</b>}
                {p.before && <span>接在“{p.before}”后面</span>}
              </p>
              <div className="doc-pair">
                <Words side={p.a} />
                <Words side={p.b} />
              </div>
            </section>
          ))}
          {good.more_places > 0 && <p className="muted">还有 {count(good.more_places)} 处没列出来，请打开原文看。</p>}
        </>
      )}
    </Dialog>
  );
}

function Words({ side }: { side: Side }) {
  if (side.pieces.length === 0) return <div className="words none">这里没有</div>;
  return (
    <div className="words">
      {side.pieces.map((p, i) => (p.only ? <mark key={i}>{p.text}</mark> : <span key={i}>{p.text}</span>))}
      {side.more > 0 && <span className="muted"> ……后面还有 {chars(side.more)}</span>}
    </div>
  );
}
