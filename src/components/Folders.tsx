// 顶上一条：选查重还是对比、选文件夹、开始扫描
import { open } from "@tauri-apps/plugin-dialog";
import type { Settings } from "../lib/api.ts";
import { samePath } from "../lib/format.ts";
import { Icon, PathText } from "./ui.tsx";

export async function pickFolders(title: string, multiple: boolean): Promise<string[]> {
  const picked = await open({ directory: true, multiple, title });
  return picked === null ? [] : Array.isArray(picked) ? picked : [picked];
}

interface Props {
  settings: Settings;
  busy: boolean;
  /** 已经有这种模式的结果，按钮就叫“重新扫描” */
  again: boolean;
  dropping: boolean;
  onMode: (mode: Settings["mode"]) => void;
  onAdd: (paths: string[]) => void;
  onRemove: (path: string) => void;
  onStar: (path: string) => void;
  onSide: (side: 0 | 1, path: string) => void;
  onSwap: () => void;
  onStart: () => void;
}

export function Folders(p: Props) {
  const { settings, busy } = p;
  const find = settings.mode === "find";
  const ready = find ? settings.roots.length > 0 : settings.compare.every(Boolean);
  const verb = find ? "扫描" : "对比";
  return (
    <header className={p.dropping ? "folders dropping" : "folders"}>
      <div className="modes" role="tablist">
        <button role="tab" aria-selected={find} disabled={busy} onClick={() => p.onMode("find")}>
          查重复
        </button>
        <button role="tab" aria-selected={!find} disabled={busy} onClick={() => p.onMode("compare")}>
          对比两个文件夹
        </button>
      </div>

      {find ? (
        <div className="chips">
          {settings.roots.map((root) => {
            const starred = settings.priority.some((x) => samePath(x, root));
            return (
              <span className={starred ? "chip starred" : "chip"} key={root}>
                <button
                  className="icon"
                  disabled={busy}
                  onClick={() => p.onStar(root)}
                  aria-pressed={starred}
                  aria-label={`优先保留 ${root}`}
                  title={starred ? "已设为优先保留：两边都有时，留这里的。点一下取消" : "优先保留：两边都有时，留这里的"}
                >
                  <Icon name="star" fill={starred} />
                </button>
                <PathText path={root} />
                <button className="icon" disabled={busy} onClick={() => p.onRemove(root)} aria-label={`不查 ${root}`} title="从列表里去掉（不会动文件）">
                  <Icon name="close" size={14} />
                </button>
              </span>
            );
          })}
          <button className="add" disabled={busy} onClick={async () => p.onAdd(await pickFolders("选择要查的文件夹", true))}>
            <Icon name="plus" size={15} />
            添加文件夹
          </button>
        </div>
      ) : (
        <div className="sides">
          <Side side={0} path={settings.compare[0]} busy={busy} onSide={p.onSide} />
          <button className="icon swap" disabled={busy} onClick={p.onSwap} title="两边对调" aria-label="两边对调">
            <Icon name="swap" size={18} />
          </button>
          <Side side={1} path={settings.compare[1]} busy={busy} onSide={p.onSide} />
        </div>
      )}

      <button className="primary start" disabled={busy || !ready} onClick={p.onStart}>
        {p.again ? `重新${verb}` : `开始${verb}`}
      </button>
    </header>
  );
}

function Side({ side, path, busy, onSide }: { side: 0 | 1; path: string; busy: boolean; onSide: Props["onSide"] }) {
  const name = side === 0 ? "A" : "B";
  const role = side === 0 ? "留这边的" : "清理这边的";
  return (
    <button
      className={`side side-${name.toLowerCase()}`}
      data-side={side}
      disabled={busy}
      onClick={async () => {
        const [picked] = await pickFolders(`选择文件夹 ${name}（${role}）`, false);
        if (picked) onSide(side, picked);
      }}
    >
      <span className="side-name">
        <b>{name}</b> {role}
      </span>
      {path ? <PathText path={path} /> : <span className="muted">点这里选，或者拖进来</span>}
    </button>
  );
}
