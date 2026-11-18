/* 桌面外壳的拖放监听：只在挂载的那个面板里生效，避免重复订阅 */
import { useEffect, useRef, useState } from "react";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { isShell } from "./format";

export function useDragDrop(onPaths: (paths: string[]) => void): boolean {
  const [over, setOver] = useState(false);
  const handler = useRef(onPaths);
  handler.current = onPaths;

  useEffect(() => {
    if (!isShell()) return;
    const pending = getCurrentWebview()
      .onDragDropEvent((event) => {
        const p = event.payload;
        if (p.type === "over") setOver(true);
        else if (p.type === "leave") setOver(false);
        else if (p.type === "drop") {
          setOver(false);
          if (p.paths.length > 0) handler.current(p.paths);
        }
      })
      .catch(() => undefined);
    return () => {
      void pending.then((fn) => fn?.()).catch(() => undefined);
    };
  }, []);

  return over;
}
