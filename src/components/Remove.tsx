// 删除的三步：确认 → 进行中 → 结果
import { useState } from "react";
import { FLAG, stopJob, type Action, type Finished, type Plan, type Problem, type Result, type Status, type Tab } from "../lib/api.ts";
import { count, duration, fullPath, size } from "../lib/format.ts";
import { aiNotes, setupNotes, songNotes, type PlannedItem } from "../lib/results.ts";
import { Bar, fraction, useRemaining } from "./ScanPanel.tsx";
import { Dialog } from "./ui.tsx";

export const ACTION_NAMES: Record<Action, string> = { recycle: "移到回收站", delete: "永久删除" };

const amount = (files: number) => `${count(files)} 个文件`;

function Problems({ list, total }: { list: Problem[]; total: number }) {
  return (
    <ul className="problems">
      {list.map((p, i) => (
        <li key={i}>
          <span className="reason">{p.reason}</span>
          <span className="where">{p.path}</span>
        </li>
      ))}
      {total > list.length && <li className="muted">还有 {count(total - list.length)} 个没列出来</li>}
    </ul>
  );
}

function PlannedPath({ path, keep = false, cancelled = false }: { path: string; keep?: boolean; cancelled?: boolean }) {
  const spaces = path.match(/ {2,}/g);
  return (
    <>
      <span className="where"><b className={keep ? "own" : undefined}>{keep ? "保留 " : cancelled ? "已取消勾选 " : "处理 "}</b>{path}</span>
      {/(?:^|[^ ]) (?=\\|$)/.test(path) && <span className="own some">文件名或目录名末尾有 1 个空格</span>}
      {spaces && <span className="own some">路径中有连续空格（{spaces.map((s) => s.length + " 个").join("、")}）</span>}
    </>
  );
}

function PlannedFiles({ items, dirs, lastCopies, cancelled = false }: { items: PlannedItem[]; dirs: string[]; lastCopies: number[]; cancelled?: boolean }) {
  const last = new Set(lastCopies);
  const [start, setStart] = useState(0);
  const perPage = 50;
  const end = Math.min(start + perPage, items.length);
  const warnings = items.filter((item) => item.media_warning).length;
  return (
    <>
      {last.size > 0 && (
        <p className="callout bad">下方标出的 {count(last.size)} 份文件，扫描范围内未核实到主内容及所需附加数据均一致的保留副本。请核对原件及备份。</p>
      )}
      {!cancelled && warnings > 0 && <p className="callout bad">有 {count(warnings)} 个文件存在媒体差异或未核对的内容，请查看清单中的提示。</p>}
      <ul className="problems" aria-label={cancelled ? "已取消自动勾选的文件" : "这次将处理的文件"} key={start}>
        {items.slice(start, end).map((item) => (
          <li key={item.key}>
            <PlannedPath path={fullPath(dirs[item.dir], item.name)} cancelled={cancelled} />
            {(item.flags & FLAG.attributes) !== 0 && <span className="own some">只读、隐藏或系统文件</span>}
            {(item.flags & FLAG.dirAttributes) !== 0 && <span className="own some">所在目录或上级目录有隐藏或系统属性</span>}
            {last.has(item.key) && <span className="own some">未核实到主内容和附加数据均一致的备份</span>}
            {item.keeper && <PlannedPath path={fullPath(dirs[item.keeper.dir], item.keeper.name)} keep />}
            {item.keeper && (item.keeper.flags & FLAG.attributes) !== 0 && <span className="own some">保留文件为只读、隐藏或系统文件</span>}
            {item.keeper && (item.keeper.flags & (FLAG.project | FLAG.program | FLAG.appData)) !== 0 && <span className="own some">保留文件在项目、程序或软件数据目录中</span>}
            {item.keeper && (item.keeper.flags & FLAG.dirAttributes) !== 0 && <span className="own some">保留文件位于隐藏或系统目录中</span>}
            {item.setup && setupNotes(item.setup).map((n) => <span key={n.text} className={n.lost ? "own some" : "muted"}>{n.text}</span>)}
            {item.ai && aiNotes(item.ai).map((n) => <span key={n.text} className={n.lost ? "own some" : "muted"}>{n.text}</span>)}
            {item.song && songNotes(item.song).filter((n) => n.text !== item.media_warning).map((n) => <span key={n.text} className={n.lost ? "own some" : "muted"}>{n.text}</span>)}
            {item.media_warning && <span className="own some">{item.media_warning}</span>}
          </li>
        ))}
      </ul>
      {items.length > perPage && (
        <div className="moment">
          <button disabled={start === 0} onClick={() => setStart(start - perPage)}>上一页</button>
          <span>第 {count(start + 1)}–{count(end)} 个，共 {count(items.length)} 个</span>
          <button disabled={end === items.length} onClick={() => setStart(end)}>下一页</button>
        </div>
      )}
    </>
  );
}

export function ReviewDefaults({ items, dirs, onClose }: { items: PlannedItem[]; dirs: string[]; onClose: () => void }) {
  return (
    <Dialog title={`已取消 ${count(items.length)} 个自动勾选`} size="wide" onClose={onClose}
      actions={<button autoFocus onClick={onClose}>返回清单</button>}>
      <p>更换保留文件后发现以下差异，本次没有删除文件。请核对后再决定是否手动勾选。</p>
      <PlannedFiles items={items} dirs={dirs} lastCopies={[]} cancelled />
    </Dialog>
  );
}

export function Confirm({ plan, action, tab, losing, hidden, result, items, onCancel, onGo }: {
  plan: Plan;
  result: Result;
  items: PlannedItem[];
  action: Action;
  tab: Tab;
  /** 要删的文档或视频片段里，有几份的内容不能保证留下的里面都有 */
  losing: number;
  /** 勾了但被筛选挡住、这次不动的有几个 */
  hidden: number;
  onCancel: () => void;
  onGo: () => void;
}) {
  const s = plan.summary;
  const nothing = s.files === 0;
  const forever = action === "delete";
  const title = nothing ? "没有能处理的" : forever ? `永久删除 ${amount(s.files)}？` : `把 ${amount(s.files)}移到回收站？`;
  return (
    <Dialog
      title={title}
      size="wide"
      onClose={onCancel}
      actions={
        nothing ? (
          <button autoFocus onClick={onCancel}>
            知道了
          </button>
        ) : (
          <>
            <button autoFocus onClick={onCancel}>
              取消
            </button>
            <button className={forever ? "danger" : "primary"} onClick={onGo}>
              {ACTION_NAMES[action]}
            </button>
          </>
        )
      }
    >
      {!nothing && (
        <>
          {forever && <p className="callout bad">永久删除后找不回来。</p>}
          <table className="places">
            <tbody>
              {s.places.map((p) => (
                <tr key={p.root}>
                  <td>
                    {p.root}
                    {p.remote && <span className="muted">（网络盘）</span>}
                  </td>
                  <td>{count(p.files)} 个文件</td>
                  <td>{size(p.bytes)}</td>
                </tr>
              ))}
              {s.places.length > 1 && (
                <tr className="sum">
                  <td>合计</td>
                  <td>{count(s.files)} 个文件</td>
                  <td>{size(s.bytes)}</td>
                </tr>
              )}
            </tbody>
          </table>
          {result.mode === "compare" && <p className="muted">只处理 B 侧列出的文件，A 侧全部保留。</p>}
          {!!s.guarded_only && <p className="callout bad">其中 {count(s.guarded_only)} 份仅核实到程序、项目、隐藏或其他受保护位置内的副本。请另行确认备份。</p>}
          <PlannedFiles items={items} dirs={result.dirs} lastCopies={plan.last_copies} />
          {tab === "files" ? (
            <p className="muted">动手前会把每一份和留下的那份从头到尾重新核对一遍，对不上的不删。大文件要等一会儿，中途可以停。</p>
          ) : (
            <>
              {tab === "docs" && losing > 0 && (
                <p className="callout bad">其中 {count(losing)} 个文档，不能保证它们的文字在留下的文档里都有，删了可能就没了。</p>
              )}
              {tab === "clips" && losing > 0 && (
                <p className="callout bad">其中 {count(losing)} 个视频可能有未保留的画面、音轨或字幕，或清晰度更高。请逐项核对。</p>
              )}
              {tab === "clips" && losing === 0 && (
                <p className="callout">片段与长视频的抽样画面相符。请另外核对字幕、配乐等细节。</p>
              )}
              {tab === "songs" && losing > 0 && (
                <p className="callout bad">其中 {count(losing)} 个可能有未保留的音轨或片段、音质更好或录音不同，删了可能就没了。</p>
              )}
              {tab === "setups" && losing > 0 && (
                <p className="callout bad">其中 {count(losing)} 个比留下的新、看不出新旧，或者主版本、启动程序架构不同，不一定能互相替代。</p>
              )}
              {(tab === "songs" || tab === "setups") && losing === 0 && (
                <p className="callout">
                  {tab === "songs" ? "扫描时未发现明显缺失的录音片段。歌手、专辑这些信息没有比" : "本次方案保留的版本更新或相同"}。
                </p>
              )}
              {tab === "ai" && losing > 0 && (
                <p className="callout bad">其中 {count(losing)} 个的画面比留下的那份更全，或者留下的那份没有和它直接比过，删了可能就没了。</p>
              )}
              {tab === "docs" ? (
                <p className="callout">
                  {losing === 0 && "在提取到的文字中，未发现待删文档独有的字词。"}图片、排版和批注没有比，请打开原件核对关键条款和金额。
                </p>
              ) : (tab === "images" || tab === "videos" || tab === "ai") && (
                <p className="callout">这些只是看着像，和留下的那份内容并不相同{forever ? "" : "。删错了可以从回收站还原"}。</p>
              )}
              <p className="muted">只处理和保留文件直接比中的文件。动手前会重新核对两份的内容，文件缺失或变化时会跳过。</p>
            </>
          )}
        </>
      )}
      {s.no_recycle > 0 && (
        <p className="callout">有 {count(s.no_recycle)} 个文件在没有回收站的盘上（比如网络盘），这次不动。要删它们，请用“永久删除”。</p>
      )}
      {hidden > 0 && <p className="callout">另有 {count(hidden)} 个已勾选但未显示或仅供对照，本次不处理。</p>}
      {plan.blocked_count > 0 && (
        <>
          <p className="callout">这 {count(plan.blocked_count)} 个不能删：</p>
          <Problems list={s.blocked} total={plan.blocked_count} />
        </>
      )}
    </Dialog>
  );
}

export function Removing({ status }: { status: Status }) {
  const progress = status.progress;
  const remaining = useRemaining(progress);
  return (
    <Dialog
      title={status.stopping ? "正在停下…" : "正在核对并删除…"}
      actions={
        <button disabled={status.stopping} onClick={() => stopJob()}>
          停止
        </button>
      }
    >
      {progress && (
        <>
          <Bar value={fraction(progress)} />
          <p>
            第 {count(Math.min(progress.done + 1, progress.total))} / {count(progress.total)} 个，用时 {duration(progress.seconds)}
            {remaining && `，还要${remaining}`}
          </p>
          <p className="current muted" title={progress.current}>
            {progress.current || " "}
          </p>
        </>
      )}
    </Dialog>
  );
}

export function Removed({ done, onClose, onLog }: { done: Extract<Finished, { kind: "removed" }>; onClose: () => void; onLog: () => void }) {
  const some = done.files > 0;
  return (
    <Dialog
      title={done.stopped ? "已经停下" : some ? "处理好了" : "没有删除"}
      onClose={onClose}
      size={done.problem_count > 0 ? "wide" : undefined}
      actions={
        <>
          {some && <button onClick={onLog}>打开删除记录</button>}
          <button className="primary" autoFocus onClick={onClose}>
            好
          </button>
        </>
      }
    >
      <p>
        {some
          ? `已${done.action === "recycle" ? "移到回收站" : "永久删除"} ${amount(done.files)}，共 ${size(done.bytes)}。`
          : "没有文件被删除。"}
        {done.stopped && "停下之后剩下的都没有动。"}
      </p>
      {some && done.action === "recycle" && <p className="muted">清空回收站后，空间才会真正腾出来。</p>}
      {done.no_recycle > 0 && <p className="callout">有 {count(done.no_recycle)} 个文件在没有回收站的盘上，这次没动。</p>}
      {done.problem_count > 0 && (
        <>
          <p className="callout">这 {count(done.problem_count)} 个没有删：</p>
          <Problems list={done.problems} total={done.problem_count} />
        </>
      )}
    </Dialog>
  );
}
