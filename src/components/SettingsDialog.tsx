import { clearCache, type Settings } from "../lib/api.ts";
import { pickFolders } from "./Folders.tsx";
import { Dialog, Icon, PathText } from "./ui.tsx";

interface Props {
  settings: Settings;
  onChange: (next: Settings) => void;
  /** 检查选中的文件夹能不能用，能用才加进去 */
  onAdd: (list: "priority" | "exclude", paths: string[]) => void;
  onNote: (text: string, bad?: boolean) => void;
  onClose: () => void;
}

export function SettingsDialog({ settings, onChange, onAdd, onNote, onClose }: Props) {
  const drop = (list: "priority" | "exclude", path: string) =>
    onChange({ ...settings, [list]: settings[list].filter((p) => p !== path) });
  const raise = (at: number) => {
    const priority = [...settings.priority];
    [priority[at - 1], priority[at]] = [priority[at], priority[at - 1]];
    onChange({ ...settings, priority });
  };
  return (
    <Dialog title="设置" onClose={onClose} size="wide" actions={<button className="primary" onClick={onClose}>好</button>}>
      <h3>扫描时找什么</h3>
      <div className="wants">
        <label>
          <input type="checkbox" checked disabled readOnly />
          相同文件 <span className="muted">始终查找</span>
        </label>
        <label>
          <input type="checkbox" checked={settings.images} onChange={(e) => onChange({ ...settings, images: e.target.checked })} />
          相似图片 <span className="muted">改过尺寸、压缩过、连拍的</span>
        </label>
        <label>
          <input type="checkbox" checked={settings.videos} onChange={(e) => onChange({ ...settings, videos: e.target.checked })} />
          相似视频 <span className="muted">第一次比较慢，看过的会记住</span>
        </label>
        <label>
          <input
            type="checkbox"
            checked={settings.videos && settings.clips}
            disabled={!settings.videos}
            onChange={(e) => onChange({ ...settings, clips: e.target.checked })}
          />
          视频片段 <span className="muted">从长视频里剪出来的、片头不同的。要读完每个视频的声音，第一次更慢</span>
        </label>
        <label>
          <input
            type="checkbox"
            checked={settings.ai && (settings.images || settings.videos)}
            disabled={!settings.images && !settings.videos}
            onChange={(e) => onChange({ ...settings, ai: e.target.checked })}
          />
          AI 看图 <span className="muted">找裁过、翻转、大幅调色的图片和视频。只在本机算，不上传。第一次更慢</span>
        </label>
        <label>
          <input type="checkbox" checked={settings.docs} onChange={(e) => onChange({ ...settings, docs: e.target.checked })} />
          相似文档 <span className="muted">文本（txt、md）、Word（docx）、PDF，比里面的文字</span>
        </label>
        <label>
          <input type="checkbox" checked={settings.songs} onChange={(e) => onChange({ ...settings, songs: e.target.checked })} />
          同一首歌 <span className="muted">换过格式、压缩过、只有一段试听的。要把每首听一遍，第一次比较慢</span>
        </label>
        <label>
          <input type="checkbox" checked={settings.setups} onChange={(e) => onChange({ ...settings, setups: e.target.checked })} />
          新旧安装包 <span className="muted">同一个软件的不同版本（exe、msi、apk 等）。只看版本信息，不运行</span>
        </label>
      </div>
      <p className="muted">从下次扫描开始生效。对比两个文件夹时，只找相同的。</p>

      <h3>优先保留的文件夹</h3>
      <p className="muted">
        一组里有一份在这些文件夹里，就留那一份，排在前面的更优先。都不在时，相同文件留修改日期最早的，相似的图片和视频留画质最好的，AI 找到的留尺寸最大的，视频片段留最长的那个，同一首歌留完整而且音质最好的，安装包留版本最新的，相似的文档留内容最全的。
      </p>
      <ul className="paths">
        {settings.priority.map((path, i) => (
          <li key={path}>
            <span className="order">{i + 1}</span>
            <PathText path={path} />
            <button className="icon" disabled={i === 0} onClick={() => raise(i)} title="往前排" aria-label={`把 ${path} 往前排`}>
              <Icon name="up" />
            </button>
            <button className="icon" onClick={() => drop("priority", path)} title="去掉" aria-label={`去掉 ${path}`}>
              <Icon name="close" size={14} />
            </button>
          </li>
        ))}
      </ul>
      <button className="add" onClick={async () => onAdd("priority", await pickFolders("选择优先保留的文件夹", true))}>
        <Icon name="plus" size={15} />
        添加
      </button>

      <h3>不扫描的文件夹</h3>
      <p className="muted">Windows 系统文件夹和回收站本来就不扫描，不用加。改动从下次扫描开始生效。</p>
      <ul className="paths">
        {settings.exclude.map((path) => (
          <li key={path}>
            <PathText path={path} />
            <button className="icon" onClick={() => drop("exclude", path)} title="去掉" aria-label={`去掉 ${path}`}>
              <Icon name="close" size={14} />
            </button>
          </li>
        ))}
      </ul>
      <button className="add" onClick={async () => onAdd("exclude", await pickFolders("选择不扫描的文件夹", true))}>
        <Icon name="plus" size={15} />
        添加
      </button>

      <h3>扫描记忆</h3>
      <p className="muted">下次扫描会复核已有缓存。清除后需要重新计算比对结果。</p>
      <button
        onClick={() =>
          clearCache().then(
            () => onNote("扫描记忆已清空"),
            (e) => onNote(String(e), true),
          )
        }
      >
        清空扫描记忆
      </button>
    </Dialog>
  );
}
