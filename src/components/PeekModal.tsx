import { CloseIcon } from "./icons";
import { fmtSize } from "../lib/format";
import { useI18n } from "../lib/i18n";

export interface PeekData {
  name: string;
  size: number;
  shown: number;
  truncated: boolean;
  binary: boolean;
  text: string;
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
        <div className="peek-body">
          {data.binary ? (
            <div className="empty">{t("二进制文件，无法以文本预览")}</div>
          ) : (
            <pre className="peek-text">{data.text || t("（空文件）")}</pre>
          )}
        </div>
        {data.truncated && !data.binary && (
          <footer className="peek-foot mono">
            {t("已截断：仅显示前 {size}", { size: fmtSize(data.shown) })}
          </footer>
        )}
      </div>
    </div>
  );
}
