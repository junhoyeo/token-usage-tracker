import type { ClientType } from "./types";

// 2D Canvas
export const BOX_WIDTH = 10;
export const BOX_MARGIN = 2;
export const TEXT_HEIGHT = 15;
export const CANVAS_MARGIN = 20;
export const HEADER_HEIGHT = 60;
export const BOX_BORDER_RADIUS = 2;
export const WEEKS_IN_YEAR = 53;
export const DAYS_IN_WEEK = 7;
export const FONT_SIZE = 10;
export const FONT_FAMILY = "'SF Mono', ui-monospace, Menlo, Monaco, 'Cascadia Mono', 'Segoe UI Mono', monospace";

// 3D Isometric (obelisk.js)
export const CUBE_SIZE = 16;
export const MAX_CUBE_HEIGHT = 100;
export const MIN_CUBE_HEIGHT = 3;
export const ISO_ORIGIN = { x: 130, y: 90 };
export const CUBE_GAP = 2;
export const ISO_CANVAS_WIDTH = 1000;
export const ISO_CANVAS_HEIGHT = 600;

// Labels
export const DAY_LABELS_SHORT = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
export const MONTH_LABELS_SHORT = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

// Source configuration
export const SOURCE_DISPLAY_NAMES: Record<ClientType, string> = {
  aside: "Aside",
  opencode: "OpenCode",
  claude: "Claude Code",
  codex: "Codex CLI",
  mcode: "MiniMax Code",
  copilot: "Copilot",
  gemini: "Gemini CLI",
  cursor: "Cursor",
  amp: "Amp",
  codebuff: "Codebuff",
  freebuff: "Freebuff",
  droid: "Droid",
  openclaw: "OpenClaw",
  hermes: "Hermes Agent",
  pi: "Pi",
  kimi: "Kimi",
  qwen: "Qwen",
  roocode: "Roo Code",
  kilocode: "Kilo",
  kilo: "Kilo",
  mux: "Mux",
  kiro: "Kiro",
  crush: "Crush",
  goose: "Goose",
  antigravity: "Antigravity",
  "antigravity-cli": "Antigravity CLI",
  "antigravity-extension": "Antigravity IDE Extension",
  zed: "Zed Agent",
  trae: "Trae",
  warp: "Warp",
  cline: "Cline",
  synthetic: "Synthetic",
  gjc: "Gajae Code",
  "9router": "9Router",
  grok: "Grok Build",
  jcode: "Jcode",
  commandcode: "Command Code",
  micode: "MiMo Code",
  junie: "Junie",
  zcode: "ZCode",
  opencodereview: "OpenCodeReview",
  codebuddy: "CodeBuddy",
  workbuddy: "WorkBuddy",
  "devin-cli": "Devin CLI",
  "devin-desktop": "Devin Desktop",
  "devin-cloud": "Devin Cloud",
  "factory-cloud": "Factory Cloud",
  senpi: "Senpi (OmO Native)",
  augment: "Augment Code",
  kimchi: "Kimchi",
  reasonix: "Reasonix",
  "prime-agent": "Prime Agent",
  cherrystudio: "Cherry Studio",
  dsh: "DeepSeek Harness",
  fx: "Fx",
  omp: "Oh My Pi",
  lmstudio: "LM Studio",
  unsloth: "Unsloth",
  hindsight: "Hindsight",
  "micode-desktop": "Xiaomi MiMo AI",
  muse: "Muse Code",
  vibe: "Mistral Vibe",
  proma: "Proma",
  bb: "BB",
  qoder: "Qoder",
  capy: "Capy",
  raven: "Raven",
  empryo: "Empryo",
  sable: "Sable",
  codeaf: "Code AF",
};

// Client logos from GitHub CDN (public repo)
const GITHUB_CDN_BASE = "https://raw.githubusercontent.com/junhoyeo/tokscale/main/.github/assets";
export const SOURCE_LOGOS: Record<ClientType, string> = {
  aside: `${GITHUB_CDN_BASE}/client-aside.png`,
  opencode: `${GITHUB_CDN_BASE}/client-opencode.png`,
  claude: `${GITHUB_CDN_BASE}/client-claude.jpg`,
  codex: `${GITHUB_CDN_BASE}/client-openai.jpg`,
  mcode: "https://github.com/MiniMax-AI.png",
  copilot: `${GITHUB_CDN_BASE}/client-copilot.jpg`,
  gemini: `${GITHUB_CDN_BASE}/client-gemini.png`,
  cursor: `${GITHUB_CDN_BASE}/client-cursor.jpg`,
  amp: `${GITHUB_CDN_BASE}/client-amp.png`,
  codebuff: `${GITHUB_CDN_BASE}/client-codebuff.png`,
  freebuff: `${GITHUB_CDN_BASE}/client-freebuff.png`,
  droid: `${GITHUB_CDN_BASE}/client-droid.png`,
  openclaw: `${GITHUB_CDN_BASE}/client-openclaw.jpg`,
  hermes: `${GITHUB_CDN_BASE}/client-hermes.png`,
  pi: `${GITHUB_CDN_BASE}/client-pi.png`,
  kimi: `${GITHUB_CDN_BASE}/client-kimi.png`,
  qwen: `${GITHUB_CDN_BASE}/client-qwen.png`,
  roocode: `${GITHUB_CDN_BASE}/client-roocode.png`,
  kilocode: `${GITHUB_CDN_BASE}/client-kilocode.png`,
  kilo: `${GITHUB_CDN_BASE}/client-kilocode.png`,
  mux: `${GITHUB_CDN_BASE}/client-mux.png`,
  kiro: "https://github.com/kirodotdev.png",
  crush: `${GITHUB_CDN_BASE}/client-crush.png`,
  goose: `${GITHUB_CDN_BASE}/client-goose.png`,
  antigravity: `${GITHUB_CDN_BASE}/client-antigravity.png`,
  "antigravity-cli": `${GITHUB_CDN_BASE}/client-antigravity.png`,
  "antigravity-extension": `${GITHUB_CDN_BASE}/client-antigravity.png`,
  zed: `${GITHUB_CDN_BASE}/client-zed.webp`,
  trae: `${GITHUB_CDN_BASE}/client-trae.png`,
  warp: "https://github.com/warpdotdev.png",
  cline: "https://github.com/cline.png",
  synthetic: `${GITHUB_CDN_BASE}/client-synthetic.png`,
  gjc: "https://github.com/user-attachments/assets/7246e920-f3f8-4b6e-847e-030ae04e86c2",
  // 9Router data flows through the gjc-format bridge; reuse the gjc mark
  // until 9Router ships a dedicated asset.
  "9router": "https://github.com/user-attachments/assets/7246e920-f3f8-4b6e-847e-030ae04e86c2",
  grok: "https://github.com/xai-org.png",
  jcode: `${GITHUB_CDN_BASE}/client-jcode.png`,
  commandcode:
    "https://raw.githubusercontent.com/CommandCodeAI/command-code/main/.github/commandcode/logo/command-code-logo-black-bg.png",
  micode: "https://github.com/XiaomiMiMo.png",
  junie: "https://github.com/JetBrains.png",
  zcode: "https://github.com/zai-org.png",
  opencodereview: "https://github.com/alibaba.png",
  codebuddy:
    "https://pc3.gtimg.com/softmgr/logo/48/43068_48_1764842447.png",
  workbuddy:
    "https://static.workbuddy.cn/web/agents/008054d6beaaf4a83e2d049e982e1244560726dc/assets/share-logo.png",
  "devin-cli": `${GITHUB_CDN_BASE}/client-devin.jpg`,
  "devin-desktop": `${GITHUB_CDN_BASE}/client-devin.jpg`,
  "devin-cloud": `${GITHUB_CDN_BASE}/client-devin.jpg`,
  "factory-cloud": `${GITHUB_CDN_BASE}/client-droid.png`,
  senpi: `${GITHUB_CDN_BASE}/client-senpi.png`,
  augment: "https://github.com/augmentcode.png",
  kimchi: "https://github.com/getkimchi.png",
  reasonix: `${GITHUB_CDN_BASE}/client-synthetic.png`,
  "prime-agent": "https://github.com/PrimeIntellect-ai.png",
  cherrystudio: `${GITHUB_CDN_BASE}/client-cherrystudio.png`,
  dsh: "https://github.com/deepseek-ai.png",
  fx: `${GITHUB_CDN_BASE}/client-fx.png`,
  omp: "https://github.com/can1357.png",
  lmstudio: "https://github.com/lmstudio-ai.png",
  unsloth: "https://github.com/unslothai.png",
  hindsight: `${GITHUB_CDN_BASE}/client-hindsight.png`,
  // Distinct desktop product icon (from Xiaomi MiMo AI.app Resources/icon.icns).
  "micode-desktop": `${GITHUB_CDN_BASE}/client-micode-desktop.png`,
  muse: "https://github.com/meta-models.png",
  vibe: "https://github.com/mistralai.png",
  proma: "https://raw.githubusercontent.com/proma-ai/Proma/86d9dfb511db4c1e3ffded3b6c3e312996f50cbf/apps/electron/resources/icon.png",
  bb: "https://github.com/get-bb.png",
  qoder: "https://github.com/alibaba.png",
  capy: `${GITHUB_CDN_BASE}/client-capy.png`,
  raven: "/assets/v2/agents/raven.png",
  empryo: `${GITHUB_CDN_BASE}/client-empryo.png`,
  sable: `${GITHUB_CDN_BASE}/client-sable.png`,
  codeaf: `${GITHUB_CDN_BASE}/client-codeaf.png`,
};

export const SOURCE_COLORS: Record<ClientType, string> = {
  aside: "#64748B",
  opencode: "#00A8E8",
  claude: "#f97316",
  codex: "#10B981",
  mcode: "#F04438",
  copilot: "#24292F",
  gemini: "#8b5cf6",
  cursor: "#22c55e",
  amp: "#EC4899",
  codebuff: "#7C3AED",
  freebuff: "#38BDF8",
  droid: "#1F1D1C",
  openclaw: "#EF4444",
  hermes: "#FFD700",
  pi: "#6366F1",
  kimi: "#8B5CF6",
  qwen: "#1A73E8",
  roocode: "#10B981",
  kilocode: "#F59E0B",
  kilo: "#F59E0B",
  mux: "#171717",
  kiro: "#00A67D",
  crush: "#DC2626",
  goose: "#64B4DC",
  antigravity: "#6366F1",
  "antigravity-cli": "#6366F1",
  "antigravity-extension": "#6366F1",
  zed: "#084CCF",
  trae: "#00BFA5",
  warp: "#01A4A4",
  cline: "#5B8DEF",
  synthetic: "#4ADE80",
  gjc: "#FF6B6B",
  "9router": "#0EA5E9",
  grok: "#171717",
  jcode: "#F59E0B",
  commandcode: "#A855F7",
  micode: "#FF6900",
  junie: "#7B61FF",
  zcode: "#3B5BDB",
  opencodereview: "#FF6A00",
  codebuddy: "#00A4FF",
  workbuddy: "#2563EB",
  "devin-cli": "#334155",
  "devin-desktop": "#334155",
  "devin-cloud": "#334155",
  "factory-cloud": "#1F1D1C",
  senpi: "#2F6F63",
  augment: "#9333EA",
  kimchi: "#14B8A6",
  reasonix: "#6366F1",
  "prime-agent": "#6C63FF",
  cherrystudio: "#FA7298",
  dsh: "#4D6BFE",
  fx: "#0070F3",
  omp: "#E11D48",
  lmstudio: "#6C5CE7",
  unsloth: "#58CC02",
  hindsight: "#0891B2",
  "micode-desktop": "#FF6900",
  muse: "#0064E0",
  vibe: "#FA520F",
  proma: "#6366F1",
  bb: "#4F46E5",
  qoder: "#FF4D00",
  capy: "#B07C4F",
  raven: "#6366F1",
  // Empryo's brand pigment: a green that stays legible on both paper themes.
  empryo: "#1ACB1A",
  // Sable: a dark amber that stays legible on both paper themes.
  sable: "#B45309",
  // Code AF: a burnt orange that stays legible on both paper themes.
  codeaf: "#C2410C",
};

// Derived values
export const CELL_SIZE = BOX_WIDTH + BOX_MARGIN;

export const calculateCanvasWidth = (weeks: number = WEEKS_IN_YEAR): number =>
  CANVAS_MARGIN * 2 + TEXT_HEIGHT + weeks * CELL_SIZE;

export const calculateCanvasHeight = (): number =>
  HEADER_HEIGHT + DAYS_IN_WEEK * CELL_SIZE + CANVAS_MARGIN;

// Interaction timing
export const TOOLTIP_DELAY = 100;
export const THEME_TRANSITION_DURATION = 200;
export const INTERACTION_DEBOUNCE = 16;
