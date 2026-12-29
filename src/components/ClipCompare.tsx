import { useEffect, useMemo, useState } from "react";
import { openItem, type Group, type Item, type Part, type Result } from "../lib/api.ts";
import { clock, count, duration } from "../lib/format.ts";
import { comparisonItems, inScope, momentInLong, type Ticks } from "../lib/results.ts";
import { Large } from "./Pictures.tsx";
import { Dialog } from "./ui.tsx";

/** 片段在长视频里的位置：“12:30 到 14:05” */
export const placeOf = (parts: Part[]) => parts.map((p) => `${clock(p.at)} 到 ${clock(p.at + p.seconds)}`).join("、");

/** 长视频和片段并排看同一刻：拖动时两边一起走 */
export function ClipCompare({ result, groups, start, ticks, readOnly = false, onToggle, onClose, onFail }: {
  result: Result;
  groups: Group[];
  /** 从哪一段开始看 */
  start: number;
  ticks: Ticks;
  readOnly?: boolean;
  onToggle: (group: Group, key: number) => void;
  onClose: () => void;
  onFail: (e: unknown) => void;
}) {
  const pairs = useMemo(
    () => groups.flatMap((group) => comparisonItems(group).filter((i) => i.clip).map((item) => ({ group, long: group.items[0], item }))),
    [groups],
  );
  // 点的是长视频那一行，就从它的第一个片段看起
  const [key, setKey] = useState(start);
  const at = Math.max(0, pairs.findIndex((p) => p.item.key === key || p.long.key === key));
  const pair = pairs[at];
  const [part, setPart] = useState(0.3);
  const [settled, setSettled] = useState(0.3);
  useEffect(() => {
    const timer = setTimeout(() => setSettled(part), 150);
    return () => clearTimeout(timer);
  }, [part]);
  if (!pair) return null;
  const { group, long, item } = pair;
  const { parts, missing, sharper } = item.clip!;
  const length = item.media!.seconds;
  const there = momentInLong(parts, settled * length);
  const move = (step: number) => {
    setKey(pairs[at + step].item.key);
    setPart(0.3);
    setSettled(0.3);
  };
  const side = (which: Item, moment: number | null) => (
    <Large
      key={which.key}
      scan={result.finished}
      item={which}
      dir={result.dirs[which.dir]}
      part={moment === null ? 0 : moment / which.media!.seconds}
      absent={moment === null ? "长视频里没有这一刻" : undefined}
      ticked={inScope(group, which.key) && ticks.has(which.key)}
      reference={readOnly || !inScope(group, which.key)}
      onToggle={() => onToggle(group, which.key)}
      onOpen={() => void openItem(which.key).catch(onFail)}
    />
  );
  const now = momentInLong(parts, part * length);
  return (
    <Dialog
      title="长视频和片段"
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
      <p className="muted">
        右边这段在左边的 {placeOf(parts)}。
        {missing > 0 && <b className="some">其中约 {missing < 1 ? `${missing.toFixed(3)} 秒` : duration(missing)}未匹配。</b>}
        {sharper && <b className="some">右边的画面更清楚。</b>}
        位置可能差一两秒。{readOnly && "这是额外的直接匹配，仅供对照，不参与本组删除。"}
      </p>
      <label className="moment">
        <span>看片段的哪一刻</span>
        <input
          type="range"
          min={0}
          max={0.99}
          step={0.005}
          value={part}
          onChange={(e) => setPart(Number(e.target.value))}
          aria-label="看片段的哪一刻"
        />
        <span className="nowrap">
          {clock(part * length)} / {clock(length)}
          {now !== null && `，在长视频的 ${clock(now)}`}
        </span>
      </label>
      <div className="gallery two">
        {side(long, there)}
        {side(item, settled * length)}
      </div>
    </Dialog>
  );
}
