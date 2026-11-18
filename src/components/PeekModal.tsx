import { CloseIcon } from "./icons";
import { fmtSize } from "../lib/format";
import { useI18n } from "../lib/i18n";

export interface PeekData {
  name: string;
  size: number;
  shown: number;
  truncated: boolean;
  kind: "text" | "image" | "binary" | string;
  text: string;
  dataUrl: string;
}

export default function PeekModal({ data, onClose }: { data: PeekData; onClose: () => void }) {
  const { t } = useI18n();
  return (
    <div className="peek-back" onClick={onClose} role="presentation">
      <div className="peek" onClick={(e) => e.stopPropagation()}>
        <header className="peek-head">
          <span className="peek-name mono" title={data.name}>{data.name}</span>
          <span className="peek-size mono">{fmtSize(data.size)}</span>
          <button className="icon-btn" onClick={onClose} aria-label={t("关闭")} title={t("关闭")}>
            <CloseIcon />
          </button>
        </header>
        <div className={`peek-body${data.kind === "image" ? " pic" : ""}`}>
          {data.kind === "image" && data.dataUrl && (
            <img className="peek-img" src={data.dataUrl} alt={data.name} />
          )}
          {data.kind === "text" && <pre className="peek-text">{data.text || t("（空文件）")}</pre>}
          {data.kind === "binary" && <div className="empty">{t("二进制或过大的文件，无法预览")}</div>}
        </div>
        {data.truncated && data.kind === "text" && (
          <footer className="peek-foot mono">
            {t("已截断：仅显示前 {size}", { size: fmtSize(data.shown) })}
          </footer>
        )}
      </div>
    </div>
  );
}
