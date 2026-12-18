import { chunks, REPLY } from "../fixtures";
import { mountChat } from "./harness";

// AI 面板收着(只有全屏工作台 / 侧边面板都关着时才算看不见)
mountChat({
  delay: 5,
  panelHidden: true,
  events: () => [...chunks(REPLY).map((text) => ({ type: "delta" as const, text })), { type: "done" as const, full: "" }],
});
