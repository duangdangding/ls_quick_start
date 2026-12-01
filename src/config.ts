import { invoke } from "@tauri-apps/api/core";

/** 背景图选区：归一化坐标（0-1），相对于旋转后的源图 */
export interface BgRegion { x: number; y: number; w: number; h: number }

/** 面板背景图设置（与后端 BackgroundConfig 对应） */
export interface BackgroundConfig {
  enabled: boolean; // 是否启用面板背景图
  mode: string; // "stretch" 拉伸铺满 | "tile" 原尺寸平铺
  opacity: number; // 背景图不透明度 0.05 - 1.0
  scaleW: number; // 图片宽度占面板百分比 5 - 300
  scaleH: number; // 图片高度占面板百分比 5 - 300
  applySettings: boolean; // 背景同时应用到设置窗口
  rotation: number; // 旋转角度（0/90/180/270，已烘焙进缓存图）
  region: BgRegion | null; // 归一化选区（已烘焙进缓存图），null = 整图
  hasImage: boolean; // 是否已选择图片
}

export interface AppConfig {
  hotkey: string;
  autostart: boolean;
  silentStart: boolean;
  alwaysOnTop: boolean;
  rememberSize: boolean;
  panelLowerCenter: boolean; // 主面板每次呼出时定位到当前屏幕中下区域
  panelTransparent: boolean; // 主面板透明，无背景图时显示系统桌面模糊
  windowWidth: number;
  windowHeight: number;
  theme: string; // "dark" | "light"
  fontFamily: string;
  fontSize: number;
  highlightColor: string; // #rrggbb；空 = 跟随主题强调色
  windowEffect: string; // "default" | "acrylic" | "vibrancy" | "mica" | "apple"
  appleBlur: number; // Apple 玻璃模糊度：8 - 64 px
  appleOpacity: number; // Apple 玻璃浓度：10 - 100%
  viewMode: string; // 主面板显示方式："card" 卡片 | "list" 列表
  encryptUnlockMode: string; // 加密解锁策略："always" 每次打开面板都需密码 | "session" 仅重启应用才需密码
  hotkeyUnfocusedBehavior: string; // 面板已显示但未聚焦时按快捷键："front" 置前显示 | "hide" 隐藏面板
  runTargetEnabled: boolean; // 搜索框「直接运行」（仿 Win+R）：默认开启；关闭后仅搜索启动项
  clearSearchOnReopen: boolean; // 重新打开面板时清空搜索框：默认开启，回到全部条目重新开始
  proxyMode: string; // 网络代理模式："system" 跟随系统 | "custom" 自定义代理
  proxyUrl: string; // 自定义代理地址（proxyMode 为 "custom" 时生效），如 http://127.0.0.1:7897
  configDir: string | null;
  dbDir: string | null;
  background: BackgroundConfig;
}

export const isMac = navigator.platform.toUpperCase().includes("MAC");
/** 默认全局快捷键：与后端 DEFAULT_HOTKEY 保持一致（macOS 上 Cmd+` 与系统「切换窗口」冲突，改用 Alt+Space） */
export const DEFAULT_HOTKEY = isMac ? "Alt+Space" : "Win+`";

/** 背景设置的默认值（与后端 BackgroundConfig::default 一致） */
export function defaultBackground(): BackgroundConfig {
  return {
    enabled: false,
    mode: "stretch",
    opacity: 0.6,
    scaleW: 100,
    scaleH: 100,
    applySettings: false,
    rotation: 0,
    region: null,
    hasImage: false,
  };
}

export async function loadConfig(): Promise<AppConfig> {
  // 页面加载可能早于 Rust 端 .manage() 完成，短间隔重试等后端就绪
  let lastErr: unknown;
  for (let i = 0; i < 20; i++) {
    try {
      return await invoke<AppConfig>("get_config");
    } catch (e) {
      lastErr = e;
      await new Promise((r) => setTimeout(r, 250));
    }
  }
  throw lastErr;
}

export async function saveConfig(config: AppConfig): Promise<void> {
  await invoke("save_config", { config });
}

/** 把配置里的快捷键格式化成展示文本（mac 用符号） */
export function formatHotkey(hotkey: string): string {
  if (!isMac) return hotkey;
  return hotkey
    .replace(/Ctrl\+/gi, "\u2303")
    .replace(/Shift\+/gi, "\u21E7")
    .replace(/Alt\+/gi, "\u2325")
    .replace(/Win\+|Super\+|Meta\+|Cmd\+/gi, "\u2318");
}

/** 主面板实际材质：透明开关且无背景图时使用系统桌面模糊，否则保持用户所选材质。 */
export function panelWindowEffect(cfg: AppConfig): string {
  const hasBackground = !!cfg.background?.enabled && !!cfg.background?.hasImage;
  return cfg.panelTransparent && !hasBackground ? "vibrancy" : cfg.windowEffect;
}

/** 应用外观（主题、高亮色、字号、字体）到文档根 */
export function applyAppearance(cfg: AppConfig): void {
  const root = document.documentElement;
  root.dataset.theme = cfg.theme === "light" ? "light" : "dark";
  root.style.setProperty("--app-font-size", `${cfg.fontSize || 14}px`);
  root.style.fontFamily = cfg.fontFamily || "system-ui";
  // 只改变主面板底色；设置窗口即使读取同一配置也不跟随透明。
  if (document.querySelector("#app")) {
    const hasBackground = !!cfg.background?.enabled && !!cfg.background?.hasImage;
    root.dataset.panelTransparent = cfg.panelTransparent && !hasBackground ? "on" : "off";
  } else {
    delete root.dataset.panelTransparent;
  }
  // 搜索命中高亮颜色：仅接受 #rrggbb；空/非法 = 跟随主题强调色
  const hl = (cfg.highlightColor || "").trim();
  if (/^#[0-9a-fA-F]{6}$/.test(hl)) {
    root.style.setProperty("--hl-color", hl);
  } else {
    root.style.setProperty("--hl-color", "var(--blue)");
  }
}

let appleBackdropEl: HTMLDivElement | null = null;
let appleMaterialEl: HTMLDivElement | null = null;
let appleGlassActive = false;
let appleGlassGeneration = 0;
let appleGlassTimer: ReturnType<typeof setTimeout> | null = null;
let appleGlassLastFrame = "";
let appleGlassBlur = 32;
let appleGlassOpacity = 60;

const APPLE_STYLE_PROPS = [
  "--bg-glass", "--surface-glass", "--surface-hi-glass",
  "--apple-card-start", "--apple-card-end", "--apple-card-hover-start", "--apple-card-hover-end",
  "--apple-header-start", "--apple-header-end",
];

function appleParam(value: number, min: number, max: number, fallback: number) {
  const number = Number(value);
  return Number.isFinite(number) ? Math.round(Math.max(min, Math.min(max, number))) : fallback;
}

function ensureAppleGlassLayers() {
  if (!appleBackdropEl) {
    appleBackdropEl = document.createElement("div");
    appleBackdropEl.className = "apple-glass-backdrop";
    appleBackdropEl.setAttribute("aria-hidden", "true");
  }
  if (!appleMaterialEl) {
    appleMaterialEl = document.createElement("div");
    appleMaterialEl.className = "apple-glass-material";
    appleMaterialEl.setAttribute("aria-hidden", "true");
  }
  if (!appleBackdropEl.isConnected) document.body.prepend(appleBackdropEl);
  if (!appleMaterialEl.isConnected) appleBackdropEl.after(appleMaterialEl);
}

function applyAppleGlassStrength(percent: number) {
  appleGlassOpacity = appleParam(percent, 10, 100, 60);
  const strength = appleGlassOpacity / 100;
  const root = document.documentElement;
  const light = root.dataset.theme === "light";
  const alpha = (value: number) => value.toFixed(3);
  // 60% 对应校准后的默认观感；只改变材质，不重新捕获背景。
  root.style.setProperty("--bg-glass", light
    ? `rgba(238, 244, 251, ${alpha(strength * 0.30)})`
    : `rgba(13, 18, 27, ${alpha(strength * 0.30)})`);
  root.style.setProperty("--surface-glass", light
    ? `rgba(255, 255, 255, ${alpha(strength * 0.40)})`
    : `rgba(33, 40, 53, ${alpha(strength * 0.30)})`);
  root.style.setProperty("--surface-hi-glass", light
    ? `rgba(255, 255, 255, ${alpha(strength * 0.63)})`
    : `rgba(57, 66, 82, ${alpha(strength * 0.50)})`);
  root.style.setProperty("--apple-card-start", alpha(strength * 0.15));
  root.style.setProperty("--apple-card-end", alpha(strength * 0.0417));
  root.style.setProperty("--apple-card-hover-start", alpha(strength * 0.2667));
  root.style.setProperty("--apple-card-hover-end", alpha(strength * 0.10));
  root.style.setProperty("--apple-header-start", alpha(strength * 0.10));
  root.style.setProperty("--apple-header-end", alpha(strength * 0.025));
  if (appleMaterialEl) appleMaterialEl.style.opacity = String(Math.min(1, strength / 0.60));
}

function stopAppleGlass() {
  appleGlassActive = false;
  appleGlassGeneration += 1;
  if (appleGlassTimer !== null) clearTimeout(appleGlassTimer);
  appleGlassTimer = null;
  appleGlassLastFrame = "";
  appleBackdropEl?.remove();
  appleMaterialEl?.remove();
  delete document.documentElement.dataset.appleReady;
  for (const property of APPLE_STYLE_PROPS) document.documentElement.style.removeProperty(property);
}

async function refreshAppleGlass(generation: number) {
  if (!appleGlassActive || generation !== appleGlassGeneration) return;
  if (!document.hidden) {
    try {
      const b64 = await invoke<string | null>("capture_apple_glass", { blur: appleGlassBlur });
      if (!appleGlassActive || generation !== appleGlassGeneration) return;
      // 捕获失败时保留上一帧；首帧失败则显示 Rust 端配置的系统亚克力兜底。
      if (b64 && b64 !== appleGlassLastFrame) {
        ensureAppleGlassLayers();
        appleGlassLastFrame = b64;
        appleBackdropEl!.style.backgroundImage = `url("data:image/png;base64,${b64}")`;
        document.documentElement.dataset.appleReady = "true";
      }
    } catch { /* 窗口关闭或捕获暂不可用时静默保留下一次重试 */ }
  }
  if (appleGlassActive && generation === appleGlassGeneration) {
    // 串行刷新，避免慢帧堆积；原生窗口隐藏时仅低频检测可见状态。
    appleGlassTimer = setTimeout(() => void refreshAppleGlass(generation), document.hidden ? 700 : 200);
  }
}

/**
 * 窗口材质效果（亚克力/云母/毛玻璃/Apple 玻璃）：把效果名写到 <html data-effect>。
 * Apple 玻璃额外启动原生壁纸捕获，双尺度模糊、折射和色散在 Rust 后台线程烘焙。
 */
export function applyWindowEffect(effect: string, blur = 32, opacity = 60) {
  const next = effect || "default";
  const nextBlur = appleParam(blur, 8, 64, 32);
  const blurChanged = nextBlur !== appleGlassBlur;
  appleGlassBlur = nextBlur;
  document.documentElement.dataset.effect = next;
  if (next === "apple" && !isMac) {
    ensureAppleGlassLayers();
    applyAppleGlassStrength(opacity);
    if (!appleGlassActive) {
      appleGlassActive = true;
      const generation = ++appleGlassGeneration;
      void refreshAppleGlass(generation);
    } else if (blurChanged) {
      // 作废旧参数的在飞帧，但保留上一张图直到新帧就绪，避免拖动滑杆时闪烁。
      if (appleGlassTimer !== null) clearTimeout(appleGlassTimer);
      const generation = ++appleGlassGeneration;
      void refreshAppleGlass(generation);
    }
  } else {
    stopAppleGlass();
  }
}

/**
 * 把背景图按设置应用到一个背景层元素上（主面板与设置页预览共用）。
 * b64 为烘焙后的 PNG base64；mode 决定拉伸（不重复）还是平铺（重复）。
 */
export function styleBgLayer(el: HTMLElement, bg: BackgroundConfig, b64: string) {
  el.style.backgroundImage = `url("data:image/png;base64,${b64}")`;
  el.style.opacity = String(Math.max(0.05, Math.min(1, bg.opacity)));
  const w = Math.max(5, Math.min(300, bg.scaleW || 100));
  const h = Math.max(5, Math.min(300, bg.scaleH || 100));
  el.style.backgroundSize = `${w}% ${h}%`;
  el.style.backgroundPosition = "center";
  el.style.backgroundRepeat = bg.mode === "tile" ? "repeat" : "no-repeat";
}

let bgLayerEl: HTMLElement | null = null;

/**
 * 应用面板背景：按需创建 .bg-layer 固定层，读取后端烘焙缓存并设置样式。
 * include=false 表示当前窗口不应用背景（如设置页未勾选“应用到设置窗口”）。
 */
export async function applyWindowBackground(
  bg: BackgroundConfig | undefined,
  include: boolean,
  b64Override?: string
) {
  const on = !!bg && bg.enabled && bg.hasImage && include;
  document.documentElement.dataset.bg = on ? "on" : "off";
  if (!bgLayerEl) {
    bgLayerEl = document.createElement("div");
    bgLayerEl.className = "bg-layer";
    document.body.prepend(bgLayerEl);
  }
  if (!on) {
    bgLayerEl.style.backgroundImage = "none";
    return;
  }
  const b64 = b64Override ?? (await invoke<string | null>("get_background_cache"));
  if (!b64) {
    document.documentElement.dataset.bg = "off";
    bgLayerEl.style.backgroundImage = "none";
    return;
  }
  styleBgLayer(bgLayerEl, bg!, b64);
}
