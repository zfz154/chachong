import { useEffect, useLayoutEffect, useRef, useState, type ReactNode } from "react";

// ---------- 图标 ----------

const PATHS = {
  plus: "M12 5v14M5 12h14",
  close: "M6 6l12 12M18 6L6 18",
  star: "M12 3.5l2.6 5.4 5.9.8-4.3 4.1 1 5.9-5.2-2.8-5.2 2.8 1-5.9L3.500 9.700l5.900-.8z",
  swap: "M7 7h12M15 3l4 4-4 4M17 17H5M9 13l-4 4 4 4",
  search: "M11 4a7 7 0 1 0 0 14 7 7 0 0 0 0-14zM16 16l4.500 4.500",
  files: "M8 3h7l4 4v10H8zM5 7v14h10",
  image: "M4 5h16v14H4zM4 16l5-5 4 4 3-3 4 4M15.500 9.500v.1",
  video: "M3 6h12v12H3zM15 10.500l6-3v9l-6-3",
  clip: "M4 6h16v12H4zM9 6v12M15 6v12M9 12h6",
  ai: "M4 8V4h4M16 4h4v4M20 16v4h-4M8 20H4v-4M12 7l1.4 3.600L17 12l-3.600 1.400L12 17l-1.400-3.600L7 12l3.600-1.400z",
  song: "M9 18V5l11-2v13M9 18a3 3 0 1 1-6 0 3 3 0 0 1 6 0zM20 16a3 3 0 1 1-6 0 3 3 0 0 1 6 0z",
  setup: "M12 3v11M7.500 10l4.500 4.500 4.500-4.500M4 16v5h16v-5",
  doc: "M6 3h9l4 4v14H6zM15 3v4h4M9 12h7M9 15.500h7",
  alert: "M12 4l9 16H3zM12 10v4.500M12 17.200v.3",
  settings: "M4 7h10M18 7h2M4 17h2M10 17h10M16 5v4M8 15v4",
  log: "M6 3h9l4 4v14H6zM9.500 11h6M9.500 15h6",
  up: "M12 19V5M6 11l6-6 6 6",
  check: "M5 12.500l4.500 4.500L19 7.500",
} as const;

export function Icon({ name, size = 16, fill }: { name: keyof typeof PATHS; size?: number; fill?: boolean }) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill={fill ? "currentColor" : "none"}
      stroke="currentColor"
      strokeWidth={1.8}
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <path d={PATHS[name]} />
    </svg>
  );
}

// ---------- 路径 ----------

/** 位置不够时省略中间，最后一级文件夹始终看得见 */
export function PathText({ path }: { path: string }) {
  const cut = path.replace(/\\+$/, "").lastIndexOf("\\");
  return (
    <span className="path" title={path}>
      {cut > 0 && <span className="path-head">{path.slice(0, cut + 1)}</span>}
      <span className="path-tail">{cut > 0 ? path.slice(cut + 1) : path}</span>
    </span>
  );
}

// ---------- 对话框 ----------

export function Dialog({
  title,
  onClose,
  children,
  actions,
  size,
}: {
  title: string;
  /** 不给就不能用 Esc 关掉 */
  onClose?: () => void;
  children: ReactNode;
  actions?: ReactNode;
  size?: "wide" | "full";
}) {
  const ref = useRef<HTMLDialogElement>(null);
  useEffect(() => {
    const dialog = ref.current!;
    if (!dialog.open) dialog.showModal();
    return () => dialog.close();
  }, []);
  return (
    <dialog
      ref={ref}
      className={size}
      aria-label={title}
      onCancel={(e) => {
        e.preventDefault();
        onClose?.();
      }}
      onKeyDown={(e) => {
        // 连按两次 Esc 浏览器会强行关掉，所以按键本身也要拦住
        if (e.key === "Escape") {
          e.preventDefault();
          onClose?.();
        }
      }}
    >
      <h2>{title}</h2>
      <div className="dialog-body">{children}</div>
      {actions && <div className="dialog-actions">{actions}</div>}
    </dialog>
  );
}

// ---------- 右键菜单 ----------

export interface MenuEntry {
  label: string;
  run: () => void;
}

export function Menu({ x, y, entries, onClose }: { x: number; y: number; entries: MenuEntry[]; onClose: () => void }) {
  const ref = useRef<HTMLDivElement>(null);
  const [place, setPlace] = useState({ left: x, top: y });
  useLayoutEffect(() => {
    const box = ref.current!.getBoundingClientRect();
    setPlace({
      left: Math.max(4, Math.min(x, innerWidth - box.width - 8)),
      top: Math.max(4, Math.min(y, innerHeight - box.height - 8)),
    });
    ref.current!.querySelector("button")?.focus();
  }, [x, y]);
  useEffect(() => {
    const away = (e: Event) => {
      if (!ref.current?.contains(e.target as Node)) onClose();
    };
    const key = (e: KeyboardEvent) => {
      const buttons = [...(ref.current?.querySelectorAll("button") ?? [])];
      const at = buttons.indexOf(document.activeElement as HTMLButtonElement);
      if (e.key === "Escape") onClose();
      else if (e.key === "ArrowDown") buttons[(at + 1) % buttons.length]?.focus();
      else if (e.key === "ArrowUp") buttons[(at - 1 + buttons.length) % buttons.length]?.focus();
      else return;
      e.preventDefault();
    };
    addEventListener("pointerdown", away, true);
    addEventListener("wheel", away, true);
    addEventListener("blur", onClose);
    addEventListener("keydown", key);
    return () => {
      removeEventListener("pointerdown", away, true);
      removeEventListener("wheel", away, true);
      removeEventListener("blur", onClose);
      removeEventListener("keydown", key);
    };
  }, [onClose]);
  return (
    <div className="menu" ref={ref} style={place} role="menu">
      {entries.map((entry) => (
        <button
          key={entry.label}
          role="menuitem"
          onClick={() => {
            onClose();
            entry.run();
          }}
        >
          {entry.label}
        </button>
      ))}
    </div>
  );
}

// ---------- 提示条 ----------

export interface Note {
  text: string;
  bad?: boolean;
}

export function Toast({ note, onClose }: { note: Note; onClose: () => void }) {
  const ref = useRef<HTMLDivElement>(null);
  // 放到最上层，有对话框开着时也看得清
  useEffect(() => {
    const box = ref.current!;
    box.showPopover();
    return () => box.hidePopover();
  }, [note]);
  useEffect(() => {
    // 出错的提示多留一会儿，字多的也多留一会儿
    const timer = setTimeout(onClose, (note.bad ? 7000 : 3500) + note.text.length * 60);
    return () => clearTimeout(timer);
  }, [note, onClose]);
  return (
    <div ref={ref} popover="manual" className={note.bad ? "toast bad" : "toast"} role="status">
      <span>{note.text}</span>
      <button className="icon" onClick={onClose} aria-label="关掉提示">
        <Icon name="close" size={14} />
      </button>
    </div>
  );
}
