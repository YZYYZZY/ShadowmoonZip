import { StrictMode } from "react";
import { createRoot } from "react-dom/client";

import "misans/lib/Normal/MiSans-Regular.min.css";
import "misans/lib/Normal/MiSans-Medium.min.css";

import "../../../packages/tokens/tokens.css";
import "./zip.css";
import { initPrefs } from "../../../packages/i18n/prefs";
import App from "./App";

import { CovenantGate } from "../../../packages/covenant/Covenant";
import "../../../packages/covenant/covenant.css";

// 在首帧前应用主题与语言，并从外壳拉取 Shadowmoon 家族共享的偏好
initPrefs();

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <App />
    <CovenantGate />
  </StrictMode>
);
