import { getCurrentWebview } from "@tauri-apps/api/webview";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { save } from "@tauri-apps/plugin-dialog";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import * as api from "./lib/api.ts";
import { samePath } from "./lib/format.ts";
import * as r from "./lib/results.ts";
import { Folders } from "./components/Folders.tsx";
import type { ListActions } from "./components/GroupList.tsx";
import { ACTION_NAMES, Confirm, Removed, Removing, ReviewDefaults } from "./components/Remove.tsx";
import { BottomBar, ResultsPane, Sidebar } from "./components/Results.tsx";
import { ScanPanel } from "./components/ScanPanel.tsx";
import { SettingsDialog } from "./components/SettingsDialog.tsx";
import { Dialog, Icon, Toast, type Note } from "./components/ui.tsx";

const IDLE: api.Status = { busy: null, paused: false, stopping: false, progress: null, finished: null, finished_id: null, result_id: 0 };

type Open =
  | { kind: "settings" }
  | { kind: "review"; items: r.PlannedItem[]; result: api.Result }
  | { kind: "confirm"; action: api.Action; plan: api.Plan; tab: api.Tab; losing: number; hidden: number; result: api.Result; items: r.PlannedItem[] }
  | { kind: "removed"; done: Extract<api.Finished, { kind: "removed" }> }
  | { kind: "closing"; job: "scan" | "remove" };

type Startup = { job: "scan" | "remove"; ready: Promise<void>; stop: boolean };

const sameList = (a: string[], b: string[]) => a.length === b.length && a.every((x, i) => samePath(x, b[i]));

function sameScope(result: api.Result, settings: api.Settings) {
  const paths = settings.mode === "find" ? settings.roots : settings.compare;
  return result.mode === settings.mode && sameList(result.input_roots ?? result.roots, paths) && sameList(result.exclude ?? [], settings.exclude);
}

export default function App() {
  const [settings, setSettings] = useState<api.Settings | null>(null);
  const [result, setResult] = useState<api.Result | null>(null);
  const [allTicks, setTicks] = useState<r.AllTicks>(r.NO_TICKS);
  const [filter, setFilter] = useState<r.Filter>(r.NO_FILTER);
  const [opened, setOpened] = useState<ReadonlySet<number>>(new Set());
  const [status, setStatus] = useState<api.Status>(IDLE);
  const [loading, setLoading] = useState(true);
  const [readError, setReadError] = useState<string | null>(null);
  const [pending, setPending] = useState(false);
  const [saving, setSaving] = useState(false);
  const [adding, setAdding] = useState(false);
  const busy = loading || !settings || pending || saving || adding || status.busy !== null || status.finished !== null;
  const [watching, setWatching] = useState(0);
  const starting = useRef<Startup | null>(null);
  const [open, setOpen] = useState<Open | null>(null);
  const [note, setNote] = useState<Note | null>(null);
  const [dropping, setDropping] = useState(false);

  const say = useCallback((text: string, bad = false) => setNote({ text, bad }), []);
  const fail = useCallback((e: unknown) => setNote({ text: String(e), bad: true }), []);

  // 事件回调里要用到最新的值
  const now = useRef({ settings, result, ticks: allTicks, status, busy, adding });
  now.current = { settings, result, ticks: allTicks, status, busy, adding };

  // ---------- 勾选的保存 ----------

  const unsaved = useRef<number | null>(null);
  const writing = useRef(Promise.resolve());
  const retryWrite = useRef(false);
  const flush = useCallback(async () => {
    // 慢写期间可能又有操作，也可能新一轮定时保存已经入队。关窗口前等到最后一笔。
    for (;;) {
      if (unsaved.current !== null || retryWrite.current) {
        if (unsaved.current !== null) clearTimeout(unsaved.current);
        unsaved.current = null;
        retryWrite.current = false;
        const { result, ticks } = now.current;
        if (result) {
          const saved = r.toSave(result.finished, ticks);
          writing.current = writing.current.catch(() => {}).then(() => api.saveTicks(saved));
        }
      }
      const write = writing.current;
      try {
        await write;
      } catch (e) {
        if (writing.current !== write) continue;
        retryWrite.current = true;
        throw e;
      }
      if (unsaved.current === null && writing.current === write) return;
    }
  }, []);
  const change = useCallback(
    (next: r.AllTicks) => {
      now.current.ticks = next;
      setTicks(next);
      if (unsaved.current !== null) clearTimeout(unsaved.current);
      unsaved.current = window.setTimeout(() => void flush().catch(fail), 800);
    },
    [flush, fail],
  );

  // ---------- 取结果 ----------

  const loadingId = useRef(0);
  const load = useCallback(async () => {
    const id = ++loadingId.current;
    setLoading(true);
    setOpen((old) => old?.kind === "confirm" || old?.kind === "review" ? null : old);
    try {
      if (!now.current.settings) {
        const initial = await api.getSettings();
        if (id !== loadingId.current) return;
        now.current.settings = initial;
        setSettings(initial);
      }
      const next = await api.getResult();
      if (id !== loadingId.current) return;
      const before = now.current;
      const chosen = r.chooseTicks(before.result, before.ticks, next);
      if (next && (before.result?.mode !== next.mode || before.result.finished !== next.finished)) {
        setFilter(r.NO_FILTER);
        setOpened(new Set());
      }
      now.current.result = next;
      setResult(next);
      setReadError(null);
      change(chosen);
    } catch (e) {
      if (id !== loadingId.current) return;
      now.current.result = null;
      setResult(null);
      setReadError(String(e));
    } finally {
      if (id === loadingId.current) setLoading(false);
    }
  }, [change]);

  useEffect(() => {
    void load();
  }, [load]);

  // ---------- 任务进度 ----------

  useEffect(() => {
    let alive = true;
    let timer = 0;
    let retry = 200;
    let interruption: Note | null = null;
    const look = async () => {
      try {
        const next = await api.jobStatus();
        if (!alive) return;
        if (interruption) {
          const prior = interruption;
          setNote((n) => n === prior ? null : n);
          interruption = null;
          retry = 200;
        }
        setStatus(next);
        if (next.busy) timer = window.setTimeout(look, 200);
        else if (!next.finished && watching > 0 && next.result_id !== now.current.result?.id) await load();
      } catch (e) {
        if (!alive) return;
        if (!interruption) {
          interruption = { text: "暂时无法读取任务进度，正在重试。" + String(e), bad: true };
          setNote(interruption);
        }
        timer = window.setTimeout(look, retry);
        retry = Math.min(3000, retry * 2);
      }
    };
    void look();
    return () => {
      alive = false;
      clearTimeout(timer);
    };
  }, [watching, load, fail]);

  const finished = status.busy ? null : status.finished;
  useEffect(() => {
    if (!finished) return;
    if (status.finished_id !== null) void api.dismissFinished(status.finished_id).catch(fail);
    setStatus((s) => ({ ...s, finished: null, finished_id: null }));
    switch (finished.kind) {
      case "scanned":
        void load();
        break;
      case "scan_stopped":
        say("已停下。下次扫描时会重新核对缓存。");
        break;
      case "removed":
        void load();
        setOpen({ kind: "removed", done: finished });
        break;
      case "scan_failed":
      case "remove_failed":
        void load();
        fail(finished.message);
    }
  }, [finished, status.finished_id, load, say, fail]);

  // ---------- 设置和文件夹 ----------

  const settingsWrites = useRef(Promise.resolve());
  const queueFailure = useRef<string | null>(null);
  const queueFailed = useCallback((e: unknown) => {
    queueFailure.current = String(e);
    fail(e);
  }, [fail]);
  const update = useCallback(
    async (next: api.Settings) => {
      const before = now.current.settings;
      if (!now.current.busy) queueFailure.current = null;
      now.current.settings = next;
      setSettings(next);
      setSaving(true);
      let saved = true;
      const write: Promise<void> = settingsWrites.current.then(async () => {
        const switched = before?.mode !== next.mode;
        const scopeChanged = switched || !sameList(next.roots, before.roots) || !sameList(next.exclude, before.exclude)
          || (next.mode === "compare" && !sameList(next.compare, before.compare));
        const refresh = scopeChanged || before?.level !== next.level || JSON.stringify(before?.priority) !== JSON.stringify(next.priority);
        if (refresh) await flush();
        await api.saveSettings(next);
        if (refresh) await load();
      }).catch(async (e) => {
        saved = false;
        queueFailed(e);
        if (settingsWrites.current === write) {
          const current = await api.getSettings().catch(() => before);
          if (settingsWrites.current !== write) return;
          now.current.settings = current;
          setSettings(current);
        }
      });
      settingsWrites.current = write;
      await write;
      if (settingsWrites.current === write) setSaving(false);
      return saved && settingsWrites.current === write;
    },
    [load, flush, queueFailed],
  );

  // 校验和保存按拖入先后执行。等待慢目录时仍然接受下一批，但不能先按旧范围扫描。
  const folderTasks = useRef(Promise.resolve());
  const enqueueFolders = useCallback((task: () => Promise<void>) => {
    if (!now.current.busy) queueFailure.current = null;
    setAdding(true);
    const next = folderTasks.current.then(task).catch(queueFailed);
    folderTasks.current = next;
    void next.finally(() => {
      if (folderTasks.current === next) setAdding(false);
    });
  }, [queueFailed]);

  const addRoots = useCallback(
    async (paths: string[]) => {
      const added: string[] = [];
      for (const input of paths) {
        try {
          added.push(await api.checkFolder(input));
        } catch (e) {
          queueFailed(e);
        }
      }
      if (!added.length) return;
      const previous = now.current.settings!.roots;
      // 只有实际目录互相包含才合并，显式选择的联接可能指向树外。
      const roots = await api.checkFolders([...previous, ...added]);
      if (sameList(roots, previous)) {
        if (added.length === paths.length) say("这些文件夹已在扫描范围内");
        return;
      }
      await update({ ...now.current.settings!, roots });
    },
    [update, say, queueFailed],
  );

  const setSide = useCallback(
    async (side: 0 | 1, input: string) => {
      try {
        const path = await api.checkFolder(input);
        const compare = [...now.current.settings!.compare] as [string, string];
        compare[side] = path;
        await update({ ...now.current.settings!, compare });
      } catch (e) {
        queueFailed(e);
      }
    },
    [update, queueFailed],
  );

  const addTo = useCallback(
    async (list: "priority" | "exclude", paths: string[]) => {
      const added: string[] = [];
      for (const input of paths) {
        try {
          added.push(await api.checkFolder(input));
        } catch (e) {
          queueFailed(e);
        }
      }
      // 校验期间可能已经移除了旧的排除或优先项。
      const current = now.current.settings!;
      const next = [...current[list]];
      for (const path of added) if (!next.some((x) => samePath(x, path))) next.push(path);
      if (next.length !== current[list].length) await update({ ...current, [list]: next });
    },
    [update, queueFailed],
  );

  const star = (path: string) => {
    const priority = settings!.priority.filter((x) => !samePath(x, path));
    if (priority.length === settings!.priority.length) priority.push(path);
    void update({ ...settings!, priority });
  };

  // 从资源管理器拖文件夹进来
  useEffect(() => {
    const listening = getCurrentWebview().onDragDropEvent(({ payload }) => {
      const { settings, busy, adding } = now.current;
      const usable = settings !== null && (!busy || adding) && !document.querySelector("dialog[open]");
      setDropping(usable && (payload.type === "enter" || payload.type === "over"));
      if (!usable || payload.type !== "drop") return;
      if (settings.mode === "find") {
        enqueueFolders(() => addRoots(payload.paths));
        return;
      }
      if (payload.paths.length >= 2) {
        enqueueFolders(async () => {
          // 一批拖入必须一起生效。任一目录无效时，两侧均保留原值。
          try {
            const compare: [string, string] = await Promise.all([
              api.checkFolder(payload.paths[0]), api.checkFolder(payload.paths[1]),
            ]);
            await update({ ...now.current.settings!, compare });
          } catch (e) {
            queueFailed(`本次拖入未生效，两侧目录均未更改。请核对路径。${e}`);
          }
        });
        return;
      }
      // 拖到哪一格就放哪一格；拖在别处时，先填空着的
      const x = payload.position.x / devicePixelRatio;
      const y = payload.position.y / devicePixelRatio;
      const over = document.elementFromPoint(x, y)?.closest<HTMLElement>("[data-side]")?.dataset.side;
      enqueueFolders(() => {
        const side = over !== undefined ? (Number(over) as 0 | 1) : now.current.settings!.compare[0] === "" ? 0 : 1;
        return setSide(side, payload.paths[0]);
      });
    });
    return () => void listening.then((stop) => stop());
  }, [addRoots, setSide, enqueueFolders, update, queueFailed]);

  // ---------- 关窗口 ----------

  const finishWrites = useCallback(async () => {
    // 检查目录会入队新设置，保存设置又可能重载勾选。等待期间新增的操作也要等完。
    for (;;) {
      const folders = folderTasks.current;
      await folders;
      const settings = settingsWrites.current;
      await settings;
      await flush();
      if (folders !== folderTasks.current || settings !== settingsWrites.current) continue;
      if (queueFailure.current !== null) {
        const message = queueFailure.current;
        queueFailure.current = null;
        throw message;
      }
      return;
    }
  }, [flush]);

  useEffect(() => {
    const listening = getCurrentWindow().onCloseRequested(async (event) => {
      const preventDuringJob = () => {
        const job = starting.current?.job ?? now.current.status.busy;
        if (!job) return false;
        event.preventDefault();
        setOpen({ kind: "closing", job });
        return true;
      };
      if (preventDuringJob()) return;
      try {
        await finishWrites();
        preventDuringJob();
      } catch (e) {
        event.preventDefault();
        fail("目录检查、设置或勾选保存失败，窗口已保留。请核对后重新关闭。" + String(e));
      }
    });
    return () => void listening.then((stop) => stop());
  }, [finishWrites, fail]);

  const stopAndClose = async () => {
    try {
      const startup = starting.current;
      if (startup) {
        startup.stop = true;
        await api.stopJob();
        await startup.ready;
      }
      await api.stopJob();
      while ((await api.jobStatus()).busy) await new Promise((done) => setTimeout(done, 100));
      await finishWrites();
      await getCurrentWindow().destroy();
    } catch (e) {
      // 停止请求也可能在启动回执之前失败，重新同步仍在运行的任务。
      setWatching((n) => n + 1);
      setOpen(null);
      fail(e);
    }
  };

  // ---------- 列表 ----------

  // 目录和排除项都属于快照范围，重扫失败或取消也不能继续处理其他范围的旧清单。
  const shown = result && settings && sameScope(result, settings) ? result : null;
  const tab: api.Tab = filter.category === "skips" ? "files" : filter.category;
  const ticks = allTicks[tab];
  const filtered = useMemo(() => (shown ? r.visibleGroups(shown, filter) : []), [shown, filter]);
  const rows = useMemo(() => r.toRows(filtered, opened), [filtered, opened]);
  const groups = useMemo(() => r.listedGroups(filtered, rows), [filtered, rows]);
  const tally = useMemo(() => r.tally(groups, ticks), [groups, ticks]);
  const hidden = shown ? ticks.size - tally.keys.length : 0;
  // 只改正在看的这个列表的勾选
  const tick = useCallback((next: r.Ticks, keys: Iterable<number>) => {
    change(r.editTicks(now.current.ticks, tab, next, keys));
  }, [change, tab]);

  const actions = useMemo<ListActions>(
    () => ({
      toggle: (group, key) => {
        const next = r.toggle(group, now.current.ticks[tab], key, shown?.mode);
        if (next) tick(next, [key]);
        else say("这一组至少要留一份。想换一份留，先去掉那一份的勾，或者点它的“只留这份”");
      },
      keepOnly: (group, key) => tick(r.keepOnly(group, now.current.ticks[tab], key, shown?.mode), r.targetKeys(group)),
      keepAll: (group) => tick(r.untick([group], now.current.ticks[tab]), r.targetKeys(group)),
      open: (item) => void api.openItem(item.key).catch(fail),
      reveal: (item) => void api.revealItem(item.key).catch(fail),
      prefer: (path) => {
        const settings = now.current.settings!;
        const priority = [path, ...settings.priority.filter((x) => !samePath(x, path))];
        void update({ ...settings, priority }).then((saved) => {
          if (saved) say(`已优先保留 ${path}，手动勾选和取消的文件保持原选择`);
        });
      },
      fail,
      copy: (path) => void navigator.clipboard.writeText(path).then(() => say("已复制路径"), fail),
    }),
    [tick, tab, shown, update, say, fail],
  );

  // ---------- 动作 ----------

  const launch = async (job: "scan" | "remove", begin: () => Promise<void>) => {
    if (now.current.busy || starting.current) return;
    // 从保存开始到启动回执到达都必须拦截关闭，不能只看上一次轮询。
    const startup: Startup = { job, stop: false, ready: flush().then(() => startup.stop ? undefined : begin()) };
    starting.current = startup;
    setPending(true);
    try {
      await startup.ready;
      if (startup.stop) return;
      const running = { ...IDLE, busy: job };
      now.current.status = running;
      setStatus(running);
      setWatching((n) => n + 1);
    } catch (e) {
      setOpen((o) => o?.kind === "closing" ? null : o);
      fail(e);
    } finally {
      starting.current = null;
      setPending(false);
    }
  };
  const start = () => launch("scan", api.startScan);

  const ask = async (action: api.Action) => {
    if (!shown || now.current.busy || now.current.result !== shown || !sameScope(shown, now.current.settings!)) return;
    setPending(true);
    try {
      const plan = await api.planRemove(tab, tally.keys, action, shown.id);
      if (now.current.result !== shown || now.current.ticks !== allTicks) return;
      const keys = new Set(plan.keys);
      const items = r.plannedItems(groups, keys, plan.keepers, plan, tab);
      if (items.length !== plan.summary.files || items.some((i) => !ticks.has(i.key) || (tab !== "files" && !i.keeper))) {
        throw new Error("处理清单和当前勾选不一致，请重新确认");
      }
      if (tab === "images" || tab === "videos") {
        const review = r.changedDefaults(items, allTicks.checked?.[tab]);
        if (review.length) {
          const next = new Set(ticks);
          for (const item of review) next.delete(item.key);
          tick(next, review.map((i) => i.key));
          setOpen({ kind: "review", items: review, result: shown });
          return;
        }
      }
      setOpen({ kind: "confirm", action, plan, tab, losing: r.losing(tab, groups, keys, plan.keepers, items), hidden, result: shown, items });
    } catch (e) {
      fail(e);
    } finally {
      setPending(false);
    }
  };

  const go = async (plan: api.Plan) => {
    if (!shown || now.current.busy || now.current.result !== shown || !sameScope(shown, now.current.settings!)) return;
    setOpen(null);
    await launch("remove", () => api.startRemove(plan.token));
  };

  const exportTable = async () => {
    const d = new Date();
    const today = [d.getFullYear(), d.getMonth() + 1, d.getDate()].map((n) => String(n).padStart(2, "0")).join("-");
    const path = await save({
      title: "导出清单",
      defaultPath: `重复文件清单 ${today}.xlsx`,
      filters: [{ name: "Excel 表格", extensions: ["xlsx"] }],
    });
    if (!path) return;
    try {
      await api.exportResult(path, r.toSave(shown!.finished, allTicks));
      const total = shown!.groups.length + shown!.images.length + shown!.videos.length + shown!.clips.length + shown!.ai.length + shown!.docs.length + shown!.songs.length + shown!.setups.length;
      say(`已导出全部 ${total} 组到 ${path}`);
    } catch (e) {
      fail(e);
    }
  };

  const showLog = () => void api.openLog().catch((e) => say(String(e)));

  const readFailure = readError && (
    <div className="crash" role="alert">
      <h1>{settings ? "未能恢复上次的勾选" : "未能读取设置"}</h1>
      <p>{readError}</p>
      <p>已保留原文件。请解除文件占用，或检查文件是否损坏后重试。</p>
      {settings && <p>也可以切换模式，或直接重新扫描。扫描成功后，损坏的勾选文件会保留为 .bad 文件。</p>}
      <button className="primary" disabled={loading} onClick={() => void load()}>{loading ? "正在读取…" : "重新读取"}</button>
    </div>
  );
  if (!settings) return readFailure || (note ? <Toast note={note} onClose={() => setNote(null)} /> : null);

  const scanning = status.busy === "scan";
  const exportOnly = filter.category === "skips" || !shown || !r.groupsOf(shown, tab).length;
  return (
    <div className="app">
      <Folders
        settings={settings}
        busy={busy}
        again={shown !== null || readError !== null}
        dropping={dropping}
        onMode={(mode) => {
          setFilter(r.NO_FILTER);
          void update({ ...settings, mode });
        }}
        onAdd={(paths) => enqueueFolders(() => addRoots(paths))}
        onRemove={(path) => void update({ ...settings, roots: settings.roots.filter((x) => x !== path) })}
        onStar={star}
        onSide={(side, path) => enqueueFolders(() => setSide(side, path))}
        onSwap={() => void update({ ...settings, compare: [settings.compare[1], settings.compare[0]] })}
        onStart={() => void start()}
      />
      <div className="middle">
        <Sidebar
          result={shown}
          category={filter.category}
          onCategory={(category) => setFilter({ ...filter, category, kind: category === "files" ? filter.kind : "all" })}
          onSettings={() => setOpen({ kind: "settings" })}
          onLog={showLog}
          locked={busy}
        />
        <main inert={busy && !scanning}>
          {scanning ? (
            <ScanPanel status={status} settings={settings} />
          ) : loading || status.finished ? (
            <div className="empty">正在更新结果…</div>
          ) : readFailure || (shown ? (
            <ResultsPane
              result={shown}
              settings={settings}
              filter={filter}
              onFilter={setFilter}
              groups={groups}
              rows={rows}
              onExpand={(key) => setOpened(new Set(opened).add(key))}
              ticks={ticks}
              onDefaults={() => change(r.resetVisible(now.current.ticks, tab, groups))}
              onNone={() => tick(r.untick(groups, ticks), groups.flatMap(r.targetKeys))}
              onSettings={(next) => void update(next)}
              actions={actions}
            />
          ) : (
            <Welcome settings={settings} />
          ))}
        </main>
      </div>
      {shown && !busy && (!exportOnly || shown.stats.skipped > 0) && (
        <BottomBar tally={tally} hidden={exportOnly ? 0 : hidden} onExport={() => void exportTable()}
          onRemove={exportOnly ? undefined : (a) => void ask(a)} />
      )}

      {open?.kind === "settings" && (
        <SettingsDialog
          settings={settings}
          onChange={(next) => void update(next)}
          onAdd={(list, paths) => enqueueFolders(() => addTo(list, paths))}
          onNote={say}
          onClose={() => setOpen(null)}
        />
      )}
      {open?.kind === "confirm" && shown === open.result && !busy && (
        <Confirm {...open} onCancel={() => setOpen(null)} onGo={() => void go(open.plan)} />
      )}
      {open?.kind === "review" && shown === open.result && !busy && (
        <ReviewDefaults items={open.items} dirs={shown.dirs} onClose={() => setOpen(null)} />
      )}
      {status.busy === "remove" && open?.kind !== "closing" && <Removing status={status} />}
      {open?.kind === "removed" && <Removed done={open.done} onClose={() => setOpen(null)} onLog={showLog} />}
      {open?.kind === "closing" && (
        <Dialog
          title={open.job === "remove" ? "正在删除，要停下并关闭吗？" : "正在扫描，要停下并关闭吗？"}
          onClose={() => setOpen(null)}
          actions={
            <>
              <button autoFocus onClick={() => setOpen(null)}>
                接着做
              </button>
              <button className="primary" onClick={() => void stopAndClose()}>
                停下并关闭
              </button>
            </>
          }
        >
          <p>
            {open.job === "remove"
              ? `处理完手上这一个就停，剩下的不会动。已经${ACTION_NAMES.recycle}或删掉的有记录可查。`
              : "下次扫描时会重新核对缓存。"}
          </p>
        </Dialog>
      )}
      {note && <Toast note={note} onClose={() => setNote(null)} />}
    </div>
  );
}

function Welcome({ settings }: { settings: api.Settings }) {
  const find = settings.mode === "find";
  const ready = find ? settings.roots.length > 0 : settings.compare.every(Boolean);
  return (
    <div className="empty welcome">
      <Icon name={find ? "files" : "swap"} size={44} />
      <h1>{ready ? `点右上角的“开始${find ? "扫描" : "对比"}”` : find ? "把要查的文件夹拖进来" : "选好 A、B 两个文件夹"}</h1>
      <p className="muted">
        {find
          ? "可以一次放几个文件夹或整个盘，它们之间的重复也会找出来。"
          : "找出两边都有的文件，A 里的全部保留，只有 B 里的能勾选。只在一边有的不会列出来。"}
      </p>
      <ul>
        <li>按文件主内容逐字节查重，和文件名无关。附加数据另行提示。</li>
        {find && (settings.images || settings.videos || settings.docs || settings.songs || settings.setups) && (
          <li>
            还会找{[(settings.images || settings.videos || settings.docs) && "相似的"].filter(Boolean)}{[settings.images && "图片", settings.videos && (settings.clips ? "视频（包括剪出来的片段）" : "视频"), settings.docs && "文档", settings.songs && "同一首歌的不同版本", settings.setups && "软件的新旧安装包"].filter(Boolean).join("、")}{settings.ai && (settings.images || settings.videos) && "，并用 AI 找裁过、翻转、调过色的（只在本机算，不上传）"}，单独列出来。不想找可以在“设置”里关掉。
          </li>
        )}
        <li>扫描只读取，不会改动文件。删除要你勾选并确认，动手前再核对一遍。</li>
        <li>每组至少留一份。</li>
      </ul>
    </div>
  );
}
