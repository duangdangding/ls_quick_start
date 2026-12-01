use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use pinyin::ToPinyin;
use rand::RngCore;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::{atomic::{AtomicBool, Ordering}, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use tauri::{Emitter, Manager, State};
use tauri::menu::{CheckMenuItem, Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri_plugin_autostart::ManagerExt as AutostartManagerExt;
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut};

#[cfg(target_os = "windows")]
mod apple_glass;

const ENCRYPTED_GROUP: &str = "__encrypted__";
const DB_FILE: &str = "suqi.db";
const POINTER_FILE: &str = "suqi-data-dir.txt";

/// 主窗口前端就绪标记：前端首次拉取数据（list_data）时置位。
/// 开机自启时系统组件（WebView2 等）可能尚未就绪，页面加载失败会停在 WebView2 错误页且刷新无效，
/// 启动看门狗依据该标记判断页面是否真的加载成功。
static MAIN_FRONTEND_READY: AtomicBool = AtomicBool::new(false);
/// 面板显隐操作序号与前端应答：用于识别「原生窗口已显示，但 WebView2 前端仍无响应」。
static PANEL_OPERATION_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PANEL_FRONTEND_ACK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SETTINGS_OPERATION_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SETTINGS_FRONTEND_ACK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static GAME_OPERATION_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static GAME_FRONTEND_ACK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// WebView2 浏览器进程失败后按窗口去重重建，避免同一事件的重复通知并发销毁窗口。
static MAIN_WEBVIEW_RECOVERY_PENDING: AtomicBool = AtomicBool::new(false);
static SETTINGS_WEBVIEW_RECOVERY_PENDING: AtomicBool = AtomicBool::new(false);
static GAME_WEBVIEW_RECOVERY_PENDING: AtomicBool = AtomicBool::new(false);
/// 同一浏览器环境的所有窗口共享一个恢复队列，禁止多窗口并发创建 WebView2。
static WEBVIEW_PROCESS_RECOVERY_PENDING: AtomicBool = AtomicBool::new(false);

/// 主面板页面地址：与 tauri.conf.json 的 devUrl / 生产资源协议保持一致
fn main_page_url() -> &'static str {
    #[cfg(dev)]
    { "http://localhost:1420/" }
    #[cfg(not(dev))]
    { "http://tauri.localhost/" }
}

/// 默认全局快捷键：Windows 用 Win+`；macOS 的 Cmd+` 与系统「切换窗口」冲突，改用 Alt+Space
#[cfg(target_os = "windows")]
const DEFAULT_HOTKEY: &str = "Win+`";
#[cfg(target_os = "macos")]
const DEFAULT_HOTKEY: &str = "Alt+Space";
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const DEFAULT_HOTKEY: &str = "Ctrl+`";

// ---------- 数据结构 ----------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LauncherItem {
    id: String,
    name: String,
    /// 搜索关键字：用户自定义，留空时保存为 name
    #[serde(default)]
    keyword: String,
    /// 说明 / 备注：不参与搜索，仅在面板悬停提示中展示
    #[serde(default)]
    description: String,
    target: String,
    /// 来源快捷方式（.lnk）路径：存在时优先经它启动，由系统 Shell 还原 目标+参数+工作目录
    #[serde(default)]
    lnk_path: Option<String>,
    group_id: Option<String>,
    is_encrypted: bool,
    #[serde(default)]
    is_cmd: bool,
    icon_path: Option<String>,
    sort_order: i64,
    created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Group { id: String, name: String, sort_order: i64 }

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PasswordHash { salt: String, hash: String }

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Store { items: Vec<LauncherItem>, groups: Vec<Group>, password: Option<PasswordHash> }

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AppConfig {
    hotkey: String,
    autostart: bool,
    silent_start: bool,
    always_on_top: bool,
    remember_size: bool,
    /// 主面板是否固定在当前屏幕的中下区域；默认关闭，保留系统默认位置
    #[serde(default)]
    panel_lower_center: bool,
    /// 主面板底色透明；仅在未启用背景图时由前端应用
    #[serde(default)]
    panel_transparent: bool,
    window_width: i32,
    window_height: i32,
    theme: String,
    font_family: String,
    font_size: i32,
    highlight_color: String,
    window_effect: String,
    /// Apple 玻璃模糊度（物理像素，8 - 64）
    #[serde(default = "default_apple_blur")]
    apple_blur: i32,
    /// Apple 玻璃浓度（百分比，10 - 100）
    #[serde(default = "default_apple_opacity")]
    apple_opacity: i32,
    #[serde(default = "default_view_mode")]
    view_mode: String,
    #[serde(default = "default_encrypt_unlock_mode")]
    encrypt_unlock_mode: String,
    #[serde(default = "default_hotkey_unfocused_behavior")]
    hotkey_unfocused_behavior: String,
    /// 搜索框「直接运行」（仿 Win+R）开关：默认开启，搜索启动项的同时可当运行框用；关闭后仅搜索启动项
    #[serde(default = "default_run_target_enabled")]
    run_target_enabled: bool,
    /// 重新打开面板时是否清空搜索框：默认清空，回到全部条目重新开始
    #[serde(default = "default_clear_search_on_reopen")]
    clear_search_on_reopen: bool,
    /// 代理模式："system" 跟随系统（环境变量 / Windows 系统代理） | "custom" 自定义代理
    #[serde(default = "default_proxy_mode")]
    proxy_mode: String,
    /// 自定义代理地址（proxy_mode 为 "custom" 时生效），如 http://127.0.0.1:7897
    #[serde(default)]
    proxy_url: String,
    config_dir: Option<String>,
    db_dir: Option<String>,
    background: BackgroundConfig,
}

fn default_apple_blur() -> i32 { 32 }
fn default_apple_opacity() -> i32 { 60 }

/// 主面板显示方式默认值："card" 卡片 | "list" 列表
fn default_view_mode() -> String { "card".into() }

/// 加密分组解锁策略默认值："always" 每次打开面板都需输入密码 | "session" 仅重启应用才需输入密码
fn default_encrypt_unlock_mode() -> String { "session".into() }

/// 面板已显示但未聚焦时按全局快捷键的行为："front" 置前显示 | "hide" 隐藏面板
fn default_hotkey_unfocused_behavior() -> String { "front".into() }

/// 「直接运行」功能默认开启
fn default_run_target_enabled() -> bool { true }

/// 重新打开面板清空搜索框：默认开启
fn default_clear_search_on_reopen() -> bool { true }

/// 代理模式默认值："system" 跟随系统（环境变量 / Windows 系统代理）
fn default_proxy_mode() -> String { "system".into() }

/// 面板背景图设置：选区 / 旋转在设置页用 canvas 烘焙进缓存图（suqi-bg.png），
/// 运行时主面板只按 mode + opacity + scale 用 CSS 应用缓存图
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct BackgroundConfig {
    enabled: bool,        // 是否启用面板背景图
    mode: String,         // "stretch" 拉伸铺满 | "tile" 原尺寸平铺
    opacity: f64,         // 背景图不透明度 0.05 - 1.0
    scale_w: f64,         // 图片宽度占面板百分比 5 - 300
    scale_h: f64,         // 图片高度占面板百分比 5 - 300
    apply_settings: bool, // 背景同时应用到设置窗口
    rotation: i32,        // 旋转角度（0/90/180/270，烘焙进缓存图）
    region: Option<BgRegion>, // 归一化选区（基于旋转后的源图），None = 整图
    has_image: bool,      // 是否已选择图片
}

/// 背景图选区：归一化坐标（0-1），相对于旋转后的源图
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(default)]
struct BgRegion { x: f64, y: f64, w: f64, h: f64 }

impl Default for BackgroundConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: "stretch".into(),
            opacity: 0.6,
            scale_w: 100.0,
            scale_h: 100.0,
            apply_settings: false,
            rotation: 0,
            region: None,
            has_image: false,
        }
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            hotkey: DEFAULT_HOTKEY.into(),
            autostart: false,
            silent_start: false,
            always_on_top: false,
            remember_size: false,
            panel_lower_center: false,
            panel_transparent: false,
            window_width: 980,
            window_height: 680,
            theme: "dark".into(),
            font_family: "system-ui".into(),
            font_size: 14,
            highlight_color: String::new(), // 空 = 跟随主题强调色
            window_effect: "default".into(),
            apple_blur: default_apple_blur(),
            apple_opacity: default_apple_opacity(),
            view_mode: "card".into(),
            encrypt_unlock_mode: "session".into(),
            hotkey_unfocused_behavior: "front".into(),
            run_target_enabled: true,
            clear_search_on_reopen: true,
            proxy_mode: "system".into(),
            proxy_url: String::new(),
            config_dir: None,
            db_dir: None,
            background: BackgroundConfig::default(),
        }
    }
}

// ---------- 目录解析 ----------

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 默认数据目录：Windows 用 exe 同目录（便携）；macOS 的 .app 包内不可写，用 ~/Library/Application Support
#[cfg(windows)]
fn default_data_dir() -> PathBuf { exe_dir() }

#[cfg(not(windows))]
fn default_data_dir() -> PathBuf {
    dirs::data_dir().map(|dir| dir.join("com.suqi.launcher")).unwrap_or_else(exe_dir)
}

fn default_config_path() -> PathBuf { default_data_dir().join("config.json") }

fn pointer_path() -> PathBuf { default_data_dir().join(POINTER_FILE) }

fn effective_config_path() -> PathBuf {
    if let Ok(ptr) = fs::read_to_string(pointer_path()) {
        let dir = ptr.trim();
        if !dir.is_empty() { return PathBuf::from(dir).join("config.json"); }
    }
    default_config_path()
}

fn effective_db_dir() -> PathBuf {
    let cfg = load_config();
    cfg.db_dir.as_ref().map(PathBuf::from).unwrap_or_else(default_data_dir)
}

fn db_path() -> PathBuf { effective_db_dir().join(DB_FILE) }

fn load_config() -> AppConfig {
    let path = effective_config_path();
    fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

fn save_config_file(config: &AppConfig) -> Result<(), String> {
    let path = effective_config_path();
    if let Some(parent) = path.parent() { fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
    fs::write(&path, serde_json::to_vec_pretty(config).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
}

// ---------- 数据库 ----------

fn open_db() -> Result<Connection, String> {
    let path = db_path();
    if let Some(parent) = path.parent() { fs::create_dir_all(parent).map_err(|e| format!("创建数据库目录失败：{e}"))?; }
    let conn = Connection::open(&path).map_err(|e| format!("打开数据库失败：{e}"))?;
    init_db(&conn)?;
    Ok(conn)
}

fn init_db(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS items (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            keyword TEXT NOT NULL DEFAULT '',
            description TEXT NOT NULL DEFAULT '',
            target TEXT NOT NULL,
            lnk_path TEXT,
            group_id TEXT,
            is_encrypted INTEGER NOT NULL DEFAULT 0,
            is_cmd INTEGER NOT NULL DEFAULT 0,
            icon_path TEXT,
            sort_order INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS groups (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            sort_order INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS password (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            salt TEXT NOT NULL,
            hash TEXT NOT NULL
        );"
    ).map_err(|e| format!("初始化数据库失败：{e}"))?;
    // 兼容旧库：items 表缺少新增列时补上（keyword 旧数据默认回填 name）
    let columns = conn.prepare("PRAGMA table_info(items)").and_then(|mut stmt| {
        let names = stmt.query_map([], |row| row.get::<_, String>(1))?;
        let mut found: Vec<String> = Vec::new();
        for name in names { found.push(name?); }
        Ok(found)
    }).map_err(|e| format!("读取数据表结构失败：{e}"))?;
    let has_column = |column: &str| columns.iter().any(|name| name.eq_ignore_ascii_case(column));
    if !has_column("keyword") {
        conn.execute("ALTER TABLE items ADD COLUMN keyword TEXT NOT NULL DEFAULT ''", []).map_err(|e| format!("升级数据库失败：{e}"))?;
        conn.execute("UPDATE items SET keyword = name WHERE keyword = ''", []).map_err(|e| format!("升级数据库失败：{e}"))?;
    }
    if !has_column("description") {
        conn.execute("ALTER TABLE items ADD COLUMN description TEXT NOT NULL DEFAULT ''", []).map_err(|e| format!("升级数据库失败：{e}"))?;
    }
    if !has_column("lnk_path") {
        conn.execute("ALTER TABLE items ADD COLUMN lnk_path TEXT", []).map_err(|e| format!("升级数据库失败：{e}"))?;
    }
    Ok(())
}

fn load_store_from_db(conn: &Connection) -> Result<Store, String> {
    let mut store = Store::default();

    let mut stmt = conn.prepare("SELECT id, name, target, group_id, is_encrypted, is_cmd, icon_path, sort_order, created_at, keyword, description, lnk_path FROM items ORDER BY sort_order").map_err(|e| e.to_string())?;
    let rows = stmt.query_map([], |row| {
        Ok(LauncherItem {
            id: row.get(0)?,
            name: row.get(1)?,
            target: row.get(2)?,
            group_id: row.get(3)?,
            is_encrypted: row.get::<_, i64>(4)? != 0,
            is_cmd: row.get::<_, i64>(5)? != 0,
            icon_path: row.get(6)?,
            sort_order: row.get(7)?,
            created_at: row.get(8)?,
            keyword: row.get(9)?,
            description: row.get(10)?,
            lnk_path: row.get(11)?,
        })
    }).map_err(|e| e.to_string())?;
    for row in rows { store.items.push(row.map_err(|e| e.to_string())?); }

    let mut stmt = conn.prepare("SELECT id, name, sort_order FROM groups ORDER BY sort_order").map_err(|e| e.to_string())?;
    let rows = stmt.query_map([], |row| {
        Ok(Group { id: row.get(0)?, name: row.get(1)?, sort_order: row.get(2)? })
    }).map_err(|e| e.to_string())?;
    for row in rows { store.groups.push(row.map_err(|e| e.to_string())?); }

    let mut stmt = conn.prepare("SELECT salt, hash FROM password WHERE id = 1").map_err(|e| e.to_string())?;
    let rows = stmt.query_map([], |row| {
        Ok(PasswordHash { salt: row.get(0)?, hash: row.get(1)? })
    }).map_err(|e| e.to_string())?;
    for row in rows { store.password = Some(row.map_err(|e| e.to_string())?); }

    Ok(store)
}

fn save_store_to_db(conn: &Connection, store: &Store) -> Result<(), String> {
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    tx.execute("DELETE FROM items", []).map_err(|e| e.to_string())?;
    tx.execute("DELETE FROM groups", []).map_err(|e| e.to_string())?;
    tx.execute("DELETE FROM password", []).map_err(|e| e.to_string())?;
    for item in &store.items {
        tx.execute(
            "INSERT INTO items (id, name, target, group_id, is_encrypted, is_cmd, icon_path, sort_order, created_at, keyword, description, lnk_path) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
            params![item.id, item.name, item.target, item.group_id, item.is_encrypted as i64, item.is_cmd as i64, item.icon_path, item.sort_order, item.created_at, item.keyword, item.description, item.lnk_path],
        ).map_err(|e| e.to_string())?;
    }
    for group in &store.groups {
        tx.execute(
            "INSERT INTO groups (id, name, sort_order) VALUES (?1,?2,?3)",
            params![group.id, group.name, group.sort_order],
        ).map_err(|e| e.to_string())?;
    }
    if let Some(pw) = &store.password {
        tx.execute(
            "INSERT INTO password (id, salt, hash) VALUES (1, ?1, ?2)",
            params![pw.salt, pw.hash],
        ).map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(())
}

fn migrate_json_if_needed() {
    let json_path = default_data_dir().join("launchers.json");
    if !json_path.exists() { return; }
    let Ok(store) = serde_json::from_str::<Store>(&fs::read_to_string(&json_path).unwrap_or_default()) else { return };
    if let Ok(conn) = open_db() {
        let _ = save_store_to_db(&conn, &store);
    }
    let _ = fs::rename(&json_path, json_path.with_extension("json.bak"));
}

// ---------- 状态 ----------

// 会话级解锁状态：进程存活期间保持解锁，避免面板隐藏/重开后重复输入密码
struct AppData { store: Mutex<Store>, conn: Mutex<Connection>, unlocked: AtomicBool }

struct ConfigState {
    config: Mutex<AppConfig>,
    data_dir: PathBuf,
    // 托盘「钉住面板」菜单项句柄，用于同步勾选态
    tray_toggle: Mutex<Option<CheckMenuItem<tauri::Wry>>>,
}

// ---------- 辅助函数 ----------

fn now() -> i64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as i64 }
fn new_id() -> String { let mut bytes = [0u8; 12]; rand::thread_rng().fill_bytes(&mut bytes); hex::encode(bytes) }
fn valid_name(name: &str) -> bool {
    let name = name.trim();
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || ('\u{4e00}'..='\u{9fff}').contains(&c) || matches!(c, ' ' | '-' | '_' | '－' | '—' | '(' | ')' | '（' | '）' | '.' | '·'))
}
fn check_name(name: &str) -> Result<(), String> { if valid_name(name) { Ok(()) } else { Err("名称仅允许中文、英文、数字、空格及常见连字符".into()) } }
fn is_url(value: &str) -> bool { value.starts_with("http://") || value.starts_with("https://") }
fn normalize_url(value: &str) -> Result<String, String> {
    let value = value.trim();
    if !is_url(value) || value.contains(char::is_whitespace) { return Err("URL 仅支持以 http:// 或 https:// 开头的有效地址".into()); }
    let (scheme, rest) = value.split_once("://").unwrap();
    if rest.is_empty() { return Err("URL 地址不能为空".into()); }
    Ok(format!("{}://{}", scheme.to_ascii_lowercase(), rest.trim_end_matches('/')))
}
fn resolve_lnk(path: &Path) -> String {
    #[cfg(windows)] {
        let escaped = path.display().to_string().replace('\'', "''");
        let mut command = Command::new("powershell");
        command.args(["-NoProfile", "-Command", &format!("[Console]::OutputEncoding=[Text.Encoding]::UTF8; $s=(New-Object -ComObject WScript.Shell).CreateShortcut('{}'); $s.TargetPath", escaped)]);
        hide_console(&mut command);
        if let Ok(output) = command.output() {
            let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !value.is_empty() { return value; }
        }
    }
    path.display().to_string()
}
fn display_path(value: impl AsRef<str>) -> String {
    value.as_ref().strip_prefix(r"\\?\").unwrap_or(value.as_ref()).to_string()
}
/// 图标缓存路径。macOS 文件夹改用 NSWorkspace 后使用新缓存版本，避免继续显示旧的文档 / 空白 PNG。
fn icon_cache_path(dir: &Path, key: &str, _input: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    if _input.is_dir() && !is_app_bundle(_input) { return dir.join(format!("{key}.folder-v2.png")); }
    dir.join(format!("{key}.png"))
}
/// Windows 下以「无窗口」方式启动子进程，避免 powershell / cmd 等控制台程序闪现黑窗
#[cfg(windows)]
fn hide_console(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let _ = command.creation_flags(CREATE_NO_WINDOW);
}
#[cfg(not(windows))]
#[allow(dead_code)]
fn hide_console(_command: &mut Command) {}
#[cfg(windows)]
fn ps_quote(value: impl AsRef<str>) -> String { format!("'{}'", value.as_ref().replace('\'', "''")) }
fn resolve_shortcuts(paths: &[PathBuf]) -> Vec<String> {
    #[cfg(windows)] {
        if paths.is_empty() { return Vec::new(); }
        let values = paths.iter().map(|path| ps_quote(path.display().to_string())).collect::<Vec<_>>().join(",");
        // 强制 stdout 为 UTF-8：中文 Windows 默认按 GBK 输出，含中文的目标路径会乱码导致导入判为无效；
        // $null 的 TargetPath 不产出任何行，显式转成空串，保证每个输入对应一行、与 paths 按序对齐\r
        let script = format!("[Console]::OutputEncoding=[Text.Encoding]::UTF8; $w=New-Object -ComObject WScript.Shell; @({values}) | ForEach-Object {{ try {{ $t=$w.CreateShortcut($_).TargetPath; if ($null -eq $t) {{ '' }} else {{ $t }} }} catch {{ '' }} }}");
        let mut command = Command::new("powershell");
        command.args(["-NoProfile", "-Command", &script]);
        hide_console(&mut command);
        if let Ok(output) = command.output() {
            return String::from_utf8_lossy(&output.stdout).lines().map(|value| display_path(value.trim())).collect();
        }
    }
    paths.iter().map(|path| display_path(path.display().to_string())).collect()
}
/// Windows 图标提取：用 shell32 的 SHGetFileInfo 取系统图标，文件 / 文件夹 / 快捷方式均适用。
/// 注意：System.Drawing 的 ExtractAssociatedIcon 对「目录」会抛异常（对文件夹永远取不到图标），故改用 SHGetFileInfo。
/// 图标数量较多时直接拼进命令行会超出长度上限导致部分失败，这里把脚本写入临时文件后执行。
#[cfg(windows)]
fn extract_icons(pairs: &[(PathBuf, PathBuf)]) {
    if pairs.is_empty() { return; }
    const TYPE_DEF: &str = r#"Add-Type -AssemblyName System.Drawing
Add-Type -ReferencedAssemblies System.Drawing -TypeDefinition @'
using System;
using System.Drawing;
using System.Runtime.InteropServices;
public static class SuqiIcon {
  [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Auto)]
  public struct SHFILEINFO { public IntPtr hIcon; public int iIcon; public uint dwAttributes; [MarshalAs(UnmanagedType.ByValTStr, SizeConst=260)] public string szDisplayName; [MarshalAs(UnmanagedType.ByValTStr, SizeConst=80)] public string szTypeName; }
  [DllImport("shell32.dll", CharSet=CharSet.Auto)] public static extern IntPtr SHGetFileInfo(string pszPath, uint dwFileAttributes, ref SHFILEINFO psfi, uint cbFileInfo, uint uFlags);
  [DllImport("user32.dll")] public static extern bool DestroyIcon(IntPtr hIcon);
  public static bool Save(string path, string output) {
    SHFILEINFO info = new SHFILEINFO();
    IntPtr res = SHGetFileInfo(path, 0, ref info, (uint)Marshal.SizeOf(info), 0x100);
    if (res == IntPtr.Zero || info.hIcon == IntPtr.Zero) { return false; }
    try { using (Icon icon = Icon.FromHandle(info.hIcon)) using (Bitmap bmp = icon.ToBitmap()) { bmp.Save(output, System.Drawing.Imaging.ImageFormat.Png); } }
    catch { return false; }
    DestroyIcon(info.hIcon);
    return true;
  }
}
'@
"#;
    let values = pairs.iter().flat_map(|(input, output)| [ps_quote(input.display().to_string()), ps_quote(output.display().to_string())]).collect::<Vec<_>>().join(",");
    let script = format!("{TYPE_DEF}$p=@({values}); for($i=0;$i -lt $p.Count;$i+=2){{ [SuqiIcon]::Save($p[$i],$p[$i+1]) | Out-Null }}");
    let script_file = std::env::temp_dir().join(format!("suqi-icons-{}-{}.ps1", std::process::id(), now()));
    // PowerShell 5.1 默认按 ANSI 读取脚本文件，含中文路径时必须带 UTF-8 BOM 才不会乱码
    let mut bytes = vec![0xEFu8, 0xBB, 0xBF];
    bytes.extend_from_slice(script.as_bytes());
    if fs::write(&script_file, bytes).is_err() { return; }
    let mut command = Command::new("powershell");
    command.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"]).arg(&script_file);
    hide_console(&mut command);
    let _ = command.output();
    let _ = fs::remove_file(&script_file);
}
/// macOS 下判断是否为 `.app` 应用包（应用包是目录形态，以 .app 结尾）
#[cfg(target_os = "macos")]
fn is_app_bundle(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
}
/// macOS 下取 `.app` 应用包内的图标文件：优先 AppIcon.icns，否则取体积最大的 .icns
#[cfg(target_os = "macos")]
fn app_icon_icns(app: &Path) -> Option<PathBuf> {
    let mut preferred: Option<PathBuf> = None;
    let mut largest: Option<(u64, PathBuf)> = None;
    for entry in fs::read_dir(app.join("Contents").join("Resources")).ok()?.flatten() {
        let path = entry.path();
        if !path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("icns")) { continue; }
        if entry.file_name().to_string_lossy().eq_ignore_ascii_case("appicon.icns") { preferred = Some(path.clone()); }
        let size = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
        let better = match &largest { Some((best, _)) => size > *best, None => true };
        if better { largest = Some((size, path)); }
    }
    preferred.or_else(|| largest.map(|(_, path)| path))
}
/// macOS 下用 plutil（系统自带）读取 plist / .strings 文件里的字符串键值，失败返回 None
#[cfg(target_os = "macos")]
fn plutil_string(path: &Path, key: &str) -> Option<String> {
    if !path.exists() { return None; }
    let output = Command::new("plutil").args(["-extract", key, "raw", "-o", "-"]).arg(path).output().ok()?;
    if !output.status.success() { return None; }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!value.is_empty()).then_some(value)
}
/// macOS 系统语言（如 zh_CN）。GUI 应用进程里通常没有 LANG 环境变量，读系统默认设置；进程内只读一次
#[cfg(target_os = "macos")]
fn mac_locale() -> &'static str {
    static LOCALE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    LOCALE.get_or_init(|| {
        Command::new("defaults").args(["read", "-g", "AppleLocale"]).output().ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
            .unwrap_or_default()
    })
}
/// macOS 下取 `.app` 的本地化显示名称（如「微信」而非「WeChat」）：
/// 1. 按系统语言在对应 lproj 的 InfoPlist.strings 里找 CFBundleDisplayName / CFBundleName；
/// 2. 回退 Info.plist 的 CFBundleDisplayName / CFBundleName；
/// 3. 都没有则返回 None，由调用方用文件名兜底
#[cfg(target_os = "macos")]
fn app_display_name(app: &Path) -> Option<String> {
    let resources = app.join("Contents").join("Resources");
    // 不同 App 的 lproj 命名不一致（zh_CN / zh-Hans_CN / zh-Hans ...），按系统语言生成候选逐个尝试
    let locale = mac_locale();
    let mut lprojs: Vec<String> = Vec::new();
    if !locale.is_empty() {
        lprojs.push(locale.to_string());
        let (lang, region) = locale.split_once('_').unwrap_or((locale, ""));
        if lang == "zh" {
            let script = if matches!(region, "TW" | "HK" | "MO") { "zh-Hant" } else { "zh-Hans" };
            lprojs.push(format!("{script}_{region}"));
            lprojs.push(script.to_string());
        }
        lprojs.push(lang.to_string());
    }
    for key in ["CFBundleDisplayName", "CFBundleName"] {
        for lproj in &lprojs {
            if let Some(value) = plutil_string(&resources.join(format!("{lproj}.lproj")).join("InfoPlist.strings"), key) { return Some(value); }
        }
    }
    let info = app.join("Contents").join("Info.plist");
    for key in ["CFBundleDisplayName", "CFBundleName"] {
        if let Some(value) = plutil_string(&info, key) { return Some(value); }
    }
    None
}
/// macOS 下用 sips（系统自带）把 icns / 图片转成 128px PNG。比 qlmanage 快很多，也不会崩溃或挂起
#[cfg(target_os = "macos")]
fn icns_to_png(source: &Path, output: &Path) -> bool {
    if output.exists() { return true; }
    let mut command = Command::new("sips");
    command.args(["-s", "format", "png", "-Z", "128"]).arg(source).arg("--out").arg(output);
    run_with_timeout(&mut command, std::time::Duration::from_secs(10));
    output.exists()
}
/// macOS 下系统 CoreTypes.bundle 里的通用图标（应用 / 文件夹等）
#[cfg(target_os = "macos")]
fn system_icon_icns(name: &str) -> Option<PathBuf> {
    let path = PathBuf::from("/System/Library/CoreServices/CoreTypes.bundle/Contents/Resources").join(name);
    path.exists().then_some(path)
}
/// 把同一张通用 icns 转换后复制给一批目标路径（只转换一次，避免逐个调用外部命令）
#[cfg(target_os = "macos")]
fn copy_generic_icon(source: &Path, outputs: &[&PathBuf]) {
    let mut cached: Option<PathBuf> = None;
    let mut converted = false;
    for output in outputs {
        if output.exists() { continue; }
        if !converted {
            converted = true;
            let temp = output.with_extension("tmp.png");
            if icns_to_png(source, &temp) { cached = Some(temp); }
        }
        if let Some(temp) = &cached { let _ = fs::copy(temp, output); }
    }
    if let Some(temp) = cached { let _ = fs::remove_file(temp); }
}
/// macOS 文件夹直接取 NSWorkspace 的访达实际图标：兼容自定义图标，也避免部分系统上
/// sips 无法转换 GenericFolderIcon.icns、随后误落为文档图标的问题。批量脚本只调用一次 osascript。
#[cfg(target_os = "macos")]
fn workspace_folder_icons(pairs: &[(PathBuf, PathBuf)]) {
    if pairs.is_empty() { return; }
    let values: Vec<(String, String)> = pairs.iter().map(|(input, output)| {
        (input.display().to_string(), output.display().to_string())
    }).collect();
    let Ok(values) = serde_json::to_string(&values) else { return; };
    let script = format!(r#"ObjC.import('AppKit');
const pairs = {values};
for (const [input, output] of pairs) {{
  try {{
    const image = $.NSWorkspace.sharedWorkspace.iconForFile(input);
    if (!image) continue;
    image.size = $.NSMakeSize(128, 128);
    const tiff = image.TIFFRepresentation;
    if (!tiff) continue;
    const bitmap = $.NSBitmapImageRep.imageRepWithData(tiff);
    if (!bitmap) continue;
    const png = bitmap.representationUsingTypeProperties($.NSBitmapImageFileTypePNG, $());
    if (png) png.writeToFileAtomically(output, true);
  }} catch (_) {{}}
}}"#);
    let script_file = std::env::temp_dir().join(format!("suqi-folder-icons-{}-{}.js", std::process::id(), now()));
    if fs::write(&script_file, script).is_err() { return; }
    let mut command = Command::new("osascript");
    command.args(["-l", "JavaScript"]).arg(&script_file);
    run_with_timeout(&mut command, std::time::Duration::from_secs(30));
    let _ = fs::remove_file(&script_file);
}
/// macOS 图标提取：
/// 1. `.app` 应用包：直接读包内 `.icns`（优先 AppIcon.icns）用 sips 转 128px PNG，并发执行；
/// 2. 文件夹：通过 NSWorkspace 取访达实际图标，仍缺图标的应用包 / 文件夹再用系统通用图标兜底；
/// 3. 普通文件：图片类直接用 sips 转缩略图，其余用系统通用文档图标兜底。
///    全程不用 qlmanage —— 它对部分文件会直接崩溃，导致系统反复弹「“qlmanage”意外退出」
#[cfg(target_os = "macos")]
fn extract_icons(pairs: &[(PathBuf, PathBuf)]) {
    if pairs.is_empty() { return; }
    // 1) .app 应用包：并发调用 sips，避免应用数量多时串行等待
    let apps: Vec<&(PathBuf, PathBuf)> = pairs.iter().filter(|(input, _)| is_app_bundle(input)).collect();
    if !apps.is_empty() {
        let workers = std::thread::available_parallelism().map(|count| count.get().min(4)).unwrap_or(2);
        let chunk_size = apps.len().div_ceil(workers).max(1);
        std::thread::scope(|scope| {
            for chunk in apps.chunks(chunk_size) {
                scope.spawn(move || {
                    for (input, output) in chunk {
                        if output.exists() { continue; }
                        if let Some(icns) = app_icon_icns(input) { icns_to_png(&icns, output); }
                    }
                });
            }
        });
    }
    // 2) 文件夹优先取访达实际图标；应用包 / 文件夹的失败项再用系统通用图标兜底
    let app_outputs: Vec<&PathBuf> = pairs.iter().filter(|(input, output)| !output.exists() && is_app_bundle(input)).map(|(_, output)| output).collect();
    if !app_outputs.is_empty() {
        if let Some(source) = system_icon_icns("GenericApplicationIcon.icns") { copy_generic_icon(&source, &app_outputs); }
    }
    let folder_pairs: Vec<(PathBuf, PathBuf)> = pairs.iter()
        .filter(|(input, output)| !output.exists() && !is_app_bundle(input) && input.is_dir())
        .map(|(input, output)| (input.clone(), output.clone())).collect();
    workspace_folder_icons(&folder_pairs);
    let folder_outputs: Vec<&PathBuf> = pairs.iter().filter(|(input, output)| !output.exists() && !is_app_bundle(input) && input.is_dir()).map(|(_, output)| output).collect();
    if !folder_outputs.is_empty() {
        if let Some(source) = system_icon_icns("GenericFolderIcon.icns") { copy_generic_icon(&source, &folder_outputs); }
    }
    // 3) 普通文件：图片类直接用 sips 转缩略图，其余用系统通用文档图标兜底。
    //    早期版本回退 qlmanage，但它对部分文件会崩溃，系统反复弹「“qlmanage”意外退出」，故彻底移除
    let image_exts = ["png", "jpg", "jpeg", "gif", "bmp", "tif", "tiff", "webp", "heic", "ico", "icns"];
    let mut doc_outputs: Vec<&PathBuf> = Vec::new();
    for (input, output) in pairs.iter().filter(|(_, output)| !output.exists()) {
        let is_image = input.extension().is_some_and(|ext| image_exts.iter().any(|e| ext.eq_ignore_ascii_case(e)));
        if is_image && icns_to_png(input, output) { continue; }
        doc_outputs.push(output);
    }
    if !doc_outputs.is_empty() {
        if let Some(source) = system_icon_icns("GenericDocumentIcon.icns") { copy_generic_icon(&source, &doc_outputs); }
    }
}
/// 运行外部命令并在超时后强制结束，返回是否正常退出（避免 qlmanage 等工具挂起导致界面长时间无响应）
#[cfg(target_os = "macos")]
fn run_with_timeout(command: &mut Command, timeout: std::time::Duration) -> bool {
    let Ok(mut child) = command.spawn() else { return false; };
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) if start.elapsed() < timeout => std::thread::sleep(std::time::Duration::from_millis(100)),
            Ok(None) => { let _ = child.kill(); let _ = child.wait(); return false; }
            Err(_) => { let _ = child.kill(); return false; }
        }
    }
}
#[cfg(not(any(windows, target_os = "macos")))]
fn extract_icons(_pairs: &[(PathBuf, PathBuf)]) {}
fn normalize_target(value: &str, is_cmd: bool) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() { return Err("启动目标不能为空".into()); }
    if is_cmd { return Ok(value.to_string()); }
    if is_url(value) { return normalize_url(value); }
    // Windows 外壳命名空间目标（shell: 开头，如 shell:RecycleBinFolder）：由 explorer 负责解析，不能按本地路径校验
    #[cfg(windows)]
    if value.len() > 6 && value[..6].eq_ignore_ascii_case("shell:") { return Ok(value.to_string()); }
    let path = Path::new(value);
    if !path.is_absolute() { return Err("本地路径必须为绝对路径".into()); }
    let resolved = if path.extension().is_some_and(|x| x.eq_ignore_ascii_case("lnk")) { PathBuf::from(resolve_lnk(path)) } else { path.to_path_buf() };
    fs::canonicalize(&resolved).map_err(|_| "本地路径不存在或无法访问".to_string()).map(|p| display_path(p.display().to_string()))
}
/// 记录条目的快捷方式来源（仅 Windows 的 .lnk 有意义）：
/// 目标本身是 .lnk → 记录之；目标未变（仅改名等编辑）→ 沿用原值；其他情况 → 清空
#[cfg(windows)]
fn resolve_lnk_path(raw_target: &str, resolved: &str, is_cmd: bool, existing: Option<&LauncherItem>) -> Option<String> {
    if !is_cmd && !is_url(raw_target) && Path::new(raw_target).extension().is_some_and(|x| x.eq_ignore_ascii_case("lnk")) {
        return Some(fs::canonicalize(raw_target).map(|p| display_path(p.display().to_string())).unwrap_or_else(|_| raw_target.to_string()));
    }
    if existing.is_some_and(|old| old.target == resolved) { return existing.and_then(|old| old.lnk_path.clone()); }
    None
}
#[cfg(not(windows))]
#[allow(clippy::unnecessary_wraps)]
fn resolve_lnk_path(_raw_target: &str, _resolved: &str, _is_cmd: bool, _existing: Option<&LauncherItem>) -> Option<String> { None }

fn pinyin_text(name: &str) -> (String, String) {
    let parts: Vec<String> = name.to_pinyin().map(|x| x.map(|p| p.plain().to_string()).unwrap_or_default()).collect();
    let full = parts.join("");
    let initials = parts.iter().filter_map(|p| p.chars().next()).collect();
    (full, initials)
}
fn encrypted(item: &LauncherItem) -> bool { item.is_encrypted || item.group_id.as_deref() == Some(ENCRYPTED_GROUP) }

/// 条目所属分组的显示名称：加密分组 / 自定义分组名 / 未分组（用于导入结果中提示重复项位置）
fn item_group_label(store: &Store, item: &LauncherItem) -> String {
    if encrypted(item) { return "加密".into(); }
    item.group_id.as_ref()
        .and_then(|id| store.groups.iter().find(|group| &group.id == id))
        .map(|group| group.name.clone())
        .unwrap_or_else(|| "未分组".into())
}

fn persist(data: &AppData, store: &Store) -> Result<(), String> {
    let conn = data.conn.lock().unwrap();
    save_store_to_db(&conn, store)
}

// ---------- 启动项命令 ----------

#[tauri::command]
fn list_data(data: State<'_, AppData>, include_encrypted: bool) -> ListResult {
    MAIN_FRONTEND_READY.store(true, Ordering::SeqCst);
    let store = data.store.lock().unwrap();
    let unlocked = data.unlocked.load(Ordering::SeqCst);
    ListResult {
        items: store.items.iter().filter(|item| include_encrypted || unlocked || !encrypted(item)).cloned().collect(),
        groups: store.groups.clone(),
        password_set: store.password.is_some(),
        unlocked,
    }
}

#[tauri::command]
fn searchable_items(data: State<'_, AppData>, include_encrypted: bool) -> Vec<SearchText> {
    let unlocked = data.unlocked.load(Ordering::SeqCst);
    data.store.lock().unwrap().items.iter().filter(|item| include_encrypted || unlocked || !encrypted(item)).map(|item| {
        let (full_pinyin, initials) = pinyin_text(&item.name);
        let (keyword_full_pinyin, keyword_initials) = pinyin_text(&item.keyword);
        SearchText { id: item.id.clone(), name: item.name.clone(), full_pinyin, initials, keyword: item.keyword.clone(), keyword_full_pinyin, keyword_initials }
    }).collect()
}

#[tauri::command]
fn save_item(data: State<'_, AppData>, mut item: LauncherItem, is_cmd: bool) -> Result<LauncherItem, String> {
    check_name(&item.name)?;
    item.name = item.name.trim().to_string();
    // 关键字留空时回退为名称，保证每项都有可搜索关键字
    item.keyword = item.keyword.trim().to_string();
    if item.keyword.is_empty() { item.keyword = item.name.clone(); }
    item.description = item.description.trim().to_string();
    // 保存前取一次原条目，便于目标未变（仅改名等）时保留快捷方式来源
    let existing = data.store.lock().unwrap().items.iter().find(|x| x.id == item.id).cloned();
    let raw_target = item.target.trim().to_string();
    item.target = normalize_target(&raw_target, is_cmd)?;
    item.lnk_path = resolve_lnk_path(&raw_target, &item.target, is_cmd, existing.as_ref());
    item.is_encrypted = item.group_id.as_deref() == Some(ENCRYPTED_GROUP);
    item.is_cmd = is_cmd;
    let mut store = data.store.lock().unwrap();
    if item.group_id.as_deref() != Some(ENCRYPTED_GROUP) && item.group_id.as_ref().is_some_and(|id| !store.groups.iter().any(|g| &g.id == id)) { return Err("所选分组不存在".into()); }
    if store.items.iter().any(|x| x.id != item.id && x.target.eq_ignore_ascii_case(&item.target)) { return Err("该真实目标已存在，不能重复添加".into()); }
    if item.id.is_empty() {
        item.id = new_id(); item.created_at = now(); item.sort_order = store.items.iter().map(|x| x.sort_order).max().unwrap_or(-1) + 1; store.items.push(item.clone());
    } else if let Some(existing) = store.items.iter_mut().find(|x| x.id == item.id) {
        item.created_at = existing.created_at; item.sort_order = existing.sort_order; *existing = item.clone();
    } else { return Err("要编辑的启动项不存在".into()); }
    persist(&data, &store)?; Ok(item)
}

#[tauri::command]
fn delete_item(data: State<'_, AppData>, id: String) -> Result<(), String> {
    let mut store = data.store.lock().unwrap(); store.items.retain(|x| x.id != id); persist(&data, &store)
}

/// 批量删除启动项（面板多选后一次性删除）
#[tauri::command]
fn delete_items(data: State<'_, AppData>, ids: Vec<String>) -> Result<(), String> {
    let mut store = data.store.lock().unwrap();
    store.items.retain(|item| !ids.contains(&item.id));
    persist(&data, &store)
}

/// 批量移动启动项到指定分组（group_id 为 None 表示「未分组」）
#[tauri::command]
fn move_items(data: State<'_, AppData>, ids: Vec<String>, group_id: Option<String>) -> Result<(), String> {
    let mut store = data.store.lock().unwrap();
    if group_id.as_deref() != Some(ENCRYPTED_GROUP) && group_id.as_ref().is_some_and(|id| !store.groups.iter().any(|g| &g.id == id)) {
        return Err("所选分组不存在".into());
    }
    let encrypted = group_id.as_deref() == Some(ENCRYPTED_GROUP);
    for item in store.items.iter_mut() {
        if ids.contains(&item.id) {
            item.group_id = group_id.clone();
            item.is_encrypted = encrypted;
        }
    }
    persist(&data, &store)
}

#[tauri::command]
fn open_item(data: State<'_, AppData>, id: String, unlocked: bool) -> Result<(), String> {
    let item = data.store.lock().unwrap().items.iter().find(|x| x.id == id).cloned().ok_or("启动项不存在")?;
    if encrypted(&item) && !unlocked && !data.unlocked.load(Ordering::SeqCst) { return Err("请先解锁加密分组".into()); }
    #[cfg(windows)] {
        if item.is_cmd {
            // CMD 命令以无窗口方式运行，避免弹出控制台黑窗
            let mut command = Command::new("cmd");
            command.args(["/C", &item.target]);
            hide_console(&mut command);
            command.spawn().map_err(|e| format!("无法打开目标：{e}"))?;
        } else {
            // 快捷方式来源的条目优先启动原始 .lnk（Shell 会还原 目标+参数+工作目录）；lnk 缺失时回退解析后的目标
            let lnk = item.lnk_path.as_deref().filter(|path| Path::new(path).is_file());
            let launch = lnk.unwrap_or(&item.target);
            Command::new("explorer.exe").arg(launch).spawn().map_err(|e| format!("无法打开目标：{e}"))?;
        }
    }
    #[cfg(not(windows))] {
        if item.is_cmd {
            // 命令行可能长时间运行，保持异步拉起，不等退出码
            Command::new("sh").args(["-c", &item.target]).spawn().map_err(|e| format!("无法打开目标：{e}"))?;
        } else {
            // open 失败时（应用已损坏、被隔离、无权限等）以非零码退出并把原因写到 stderr。
            // 之前只 spawn 不等结果，启动失败完全无提示；这里等它结束（通常毫秒级）把原因反馈给用户
            let output = Command::new("open").arg(&item.target).output().map_err(|e| format!("无法打开目标：{e}"))?;
            if !output.status.success() {
                let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
                return Err(if detail.is_empty() { "无法打开目标".to_string() } else { format!("无法打开目标：{detail}") });
            }
        }
    }
    Ok(())
}

/// 在系统文件管理器中打开启动项所在文件夹：文件 → 定位并选中；文件夹 → 直接打开。
/// CMD 命令 / URL / shell: 虚拟目标没有本地文件夹，前端已隐藏该菜单项，这里兜底校验
#[tauri::command]
fn reveal_item(data: State<'_, AppData>, id: String, unlocked: bool) -> Result<(), String> {
    let item = data.store.lock().unwrap().items.iter().find(|x| x.id == id).cloned().ok_or("启动项不存在")?;
    if encrypted(&item) && !unlocked && !data.unlocked.load(Ordering::SeqCst) { return Err("请先解锁加密分组".into()); }
    if item.is_cmd || is_url(&item.target) { return Err("该启动项没有本地路径".into()); }
    #[cfg(windows)]
    if item.target.len() > 6 && item.target[..6].eq_ignore_ascii_case("shell:") { return Err("系统虚拟项目没有本地文件夹".into()); }
    reveal_path(item.target)
}

#[tauri::command]
fn create_group(data: State<'_, AppData>, name: String) -> Result<Group, String> {
    check_name(&name)?;
    let mut store = data.store.lock().unwrap();
    if store.groups.iter().any(|g| g.name == name.trim()) { return Err("已存在同名分组".into()); }
    let group = Group { id: new_id(), name: name.trim().into(), sort_order: store.groups.iter().map(|g| g.sort_order).max().unwrap_or(-1) + 1 };
    store.groups.push(group.clone()); persist(&data, &store)?; Ok(group)
}

#[tauri::command]
fn rename_group(data: State<'_, AppData>, id: String, name: String) -> Result<(), String> {
    check_name(&name)?;
    let mut store = data.store.lock().unwrap();
    if store.groups.iter().any(|g| g.id != id && g.name == name.trim()) { return Err("已存在同名分组".into()); }
    store.groups.iter_mut().find(|g| g.id == id).ok_or("分组不存在")?.name = name.trim().into(); persist(&data, &store)
}

#[tauri::command]
fn delete_group(data: State<'_, AppData>, id: String, delete_items: bool) -> Result<(), String> {
    let mut store = data.store.lock().unwrap();
    if !store.groups.iter().any(|g| g.id == id) { return Err("分组不存在".into()); }
    store.groups.retain(|g| g.id != id);
    // delete_items 为真时连同组内项目一起删除，否则仅清空项目上的分组归属
    if delete_items {
        store.items.retain(|item| item.group_id.as_deref() != Some(&id));
    } else {
        for item in &mut store.items { if item.group_id.as_deref() == Some(&id) { item.group_id = None; } }
    }
    persist(&data, &store)
}

#[tauri::command]
fn save_group_order(data: State<'_, AppData>, ids: Vec<String>) -> Result<(), String> {
    let mut store = data.store.lock().unwrap();
    for (index, id) in ids.iter().enumerate() { if let Some(group) = store.groups.iter_mut().find(|g| &g.id == id) { group.sort_order = index as i64; } }
    persist(&data, &store)
}

#[tauri::command]
fn save_item_order(data: State<'_, AppData>, ids: Vec<String>) -> Result<(), String> {
    let mut store = data.store.lock().unwrap();
    for (index, id) in ids.iter().enumerate() { if let Some(item) = store.items.iter_mut().find(|x| &x.id == id) { item.sort_order = index as i64; } }
    persist(&data, &store)
}

// ---------- 直接运行（仿 Win + R） ----------

/// 把搜索框内容当「运行」输入执行：UNC 路径、URL、shell: 目标、盘符路径、命令名（可带参数）均可
#[tauri::command]
fn run_target(raw: String) -> Result<(), String> {
    let input = raw.trim();
    if input.is_empty() { return Err("请输入要运行的内容".into()); }
    #[cfg(windows)]
    { run_target_windows(input) }
    #[cfg(not(windows))]
    { run_target_fallback(input) }
}

#[cfg(windows)]
fn explorer_open(target: &str) -> Result<(), String> {
    Command::new("explorer.exe").arg(target).spawn().map(|_| ()).map_err(|e| format!("无法打开：{e}"))
}

/// 展开 %VAR% 形式的环境变量（Win+R 同样支持，如 %appdata%）；未定义的变量原样保留
#[cfg(windows)]
fn expand_env_vars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let tail = &rest[start + 1..];
        match tail.find('%') {
            Some(end) if end > 0 => {
                let name = &tail[..end];
                match std::env::var(name) {
                    Ok(value) => out.push_str(&value),
                    Err(_) => { out.push('%'); out.push_str(&tail[..=end]); }
                }
                rest = &tail[end + 1..];
            }
            _ => { out.push('%'); out.push_str(tail); rest = ""; }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(windows)]
fn run_target_windows(input: &str) -> Result<(), String> {
    let expanded = expand_env_vars(input);
    let lower = expanded.to_lowercase();
    // UNC / URL / shell: 命名空间目标 → 交给资源管理器（等同 Win+R 的 ShellExecute 语义）
    if expanded.starts_with(r"\\") || expanded.starts_with("//") || lower.contains("://") || lower.starts_with("shell:") {
        return explorer_open(&expanded);
    }
    let words: Vec<&str> = expanded.split_whitespace().collect();
    // 前缀探测：允许不带引号的含空格路径——前 k 个词拼起来是存在的路径，其余视为参数
    for k in (1..=words.len()).rev() {
        let candidate = words[..k].join(" ");
        if Path::new(&candidate).is_absolute() && Path::new(&candidate).exists() {
            return launch_resolved(&candidate, &words[k..]);
        }
    }
    // 单个词按 Win+R 规则解析命令名（App Paths 注册表 → PATH + PATHEXT）
    let first = words[0];
    match resolve_command(first) {
        Some(resolved) => launch_resolved(&resolved, &words[1..]),
        None => Err(format!("找不到命令、路径或程序：{first}")),
    }
}

/// 启动已解析的目标：exe / 批处理直接拉起；其余类型（.msc、文档、文件夹等）交给 explorer 按文件关联打开
#[cfg(windows)]
fn launch_resolved(path: &str, args: &[&str]) -> Result<(), String> {
    let ext = Path::new(path).extension().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
    if matches!(ext.as_str(), "exe" | "com" | "bat" | "cmd") {
        // 不隐藏控制台：用户输入 cmd / ping 等命令时预期看到窗口
        Command::new(path).args(args).spawn().map(|_| ()).map_err(|e| format!("无法运行：{e}"))
    } else if args.is_empty() {
        explorer_open(path)
    } else {
        // 非可执行文件带参数：经 PowerShell Start-Process 走 ShellExecute，按文件关联启动并透传参数
        let arg_list = args.iter().map(ps_quote).collect::<Vec<_>>().join(",");
        let script = format!("try {{ Start-Process -FilePath {} -ArgumentList @({arg_list}) -ErrorAction Stop }} catch {{ [Console]::Error.WriteLine($_.Exception.Message); exit 1 }}", ps_quote(path));
        let mut command = Command::new("powershell");
        command.args(["-NoProfile", "-Command", &script]);
        hide_console(&mut command);
        let output = command.output().map_err(|e| format!("无法运行：{e}"))?;
        if output.status.success() { Ok(()) } else {
            let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
            Err(if detail.is_empty() { "无法打开目标".into() } else { format!("无法打开目标：{detail}") })
        }
    }
}

/// 按 Win+R 的规则解析命令名：1) 自身即存在的路径 2) App Paths 注册表 3) PATH + PATHEXT 搜索
#[cfg(windows)]
fn resolve_command(name: &str) -> Option<String> {
    if Path::new(name).exists() && (Path::new(name).is_absolute() || name.contains(['\\', '/'])) { return Some(name.to_string()); }
    let has_ext = Path::new(name).extension().is_some();
    // App Paths：chrome / winword 等注册的执行别名（HKLM 优先，HKCU 兜底）
    for root in [winreg::enums::HKEY_LOCAL_MACHINE, winreg::enums::HKEY_CURRENT_USER] {
        let base = winreg::RegKey::predef(root);
        let key_names = if has_ext { vec![name.to_string()] } else { vec![format!("{name}.exe"), name.to_string()] };
        for key_name in key_names {
            if let Ok(key) = base.open_subkey(format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{key_name}")) {
                if let Ok(value) = key.get_value::<String, _>("") {
                    if Path::new(&value).exists() { return Some(value); }
                }
            }
        }
    }
    // PATH 搜索：无扩展名时按 PATHEXT 依次补全（NTFS 不区分大小写，无需枚举大小写组合）
    let path_var = std::env::var_os("PATH")?;
    let pathext: Vec<String> = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
        .split(';').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect();
    for dir in std::env::split_paths(&path_var) {
        let candidates: Vec<PathBuf> = if has_ext { vec![dir.join(name)] } else { pathext.iter().map(|ext| dir.join(format!("{name}{ext}"))).collect() };
        for candidate in candidates {
            if candidate.is_file() { return Some(display_path(candidate.display().to_string())); }
        }
    }
    None
}

/// macOS 兜底：路径 / URL 交给 open，其余按命令直接执行（Command 会走 PATH 查找）
#[cfg(not(windows))]
fn run_target_fallback(input: &str) -> Result<(), String> {
    if input.starts_with('/') || input.starts_with('~') || input.to_lowercase().contains("://") {
        let output = Command::new("open").arg(input).output().map_err(|e| format!("无法打开：{e}"))?;
        if output.status.success() { return Ok(()); }
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if detail.is_empty() { "无法打开目标".into() } else { format!("无法打开目标：{detail}") });
    }
    let words: Vec<&str> = input.split_whitespace().collect();
    Command::new(words[0]).args(&words[1..]).spawn().map(|_| ()).map_err(|_| format!("找不到命令：{}", words[0]))
}

fn password_hash(password: &str, salt: &str) -> String {
    let mut hasher = Sha256::new(); hasher.update(salt.as_bytes()); hasher.update(password.as_bytes()); hex::encode(hasher.finalize())
}

#[tauri::command]
fn unlock_encrypted(data: State<'_, AppData>, password: String) -> Result<bool, String> {
    let store = data.store.lock().unwrap();
    let Some(saved) = &store.password else { return Err("请先设置密码".into()) };
    let ok = password_hash(&password, &saved.salt) == saved.hash;
    if ok { data.unlocked.store(true, Ordering::SeqCst); }
    Ok(ok)
}

/// 手动上锁：立即锁定加密分组，重新查看需再次输入密码
#[tauri::command]
fn lock_encrypted(data: State<'_, AppData>) {
    data.unlocked.store(false, Ordering::SeqCst);
}

#[tauri::command]
fn reset_password(data: State<'_, AppData>, current_password: Option<String>, new_password: String) -> Result<(), String> {
    if new_password.trim().len() < 4 { return Err("密码至少需要 4 个字符".into()); }
    let mut store = data.store.lock().unwrap();
    if let Some(saved) = &store.password {
        let current = current_password.ok_or("请输入当前密码")?;
        if password_hash(&current, &saved.salt) != saved.hash { return Err("当前密码不正确".into()); }
    }
    let mut bytes = [0u8; 16]; rand::thread_rng().fill_bytes(&mut bytes);
    let salt = hex::encode(bytes);
    store.password = Some(PasswordHash { hash: password_hash(&new_password, &salt), salt });
    data.unlocked.store(true, Ordering::SeqCst);
    persist(&data, &store)
}

/// 忘记密码：清空加密分组内全部条目并重置密码，让用户从零开始
#[tauri::command]
fn clear_encrypted(data: State<'_, AppData>) -> Result<(), String> {
    let mut store = data.store.lock().unwrap();
    store.items.retain(|item| !encrypted(item));
    store.password = None;
    data.unlocked.store(false, Ordering::SeqCst);
    persist(&data, &store)
}

// ---------- 桌面扫描 ----------

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct DesktopEntry {
    name: String,
    source_path: String,
    target: String,
    is_shortcut: bool,
    entry_type: String,
    scan_icon_path: Option<String>,
    /// 条目所在文件夹名称（用于扫描结果页展示）
    folder_name: Option<String>,
    /// 条目相对扫描根目录的路径分段（含条目自身名称），用于扫描结果树状展示
    #[serde(default)]
    rel_path: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ImportSkip { name: String, target: String, group_name: Option<String>, reason: Option<String> }

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ImportResult { added: usize, skipped_duplicates: usize, skipped_invalid: usize, duplicates: Vec<ImportSkip>, invalids: Vec<ImportSkip>, imported_shortcuts: Vec<String> }

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ItemIcon { id: String, icon_path: Option<String> }

/// 删除源快捷方式的结果：deleted 为成功数，failures 复用 ImportSkip 记录失败明细
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DeleteShortcutsResult { deleted: usize, failures: Vec<ImportSkip> }

/// 扫描一个目录下的文件 / 文件夹 / 快捷方式，生成可导入条目；recursive 为真时同时扫描子文件夹
fn scan_dir(dir: &Path, recursive: bool) -> Result<Vec<DesktopEntry>, String> {
    let mut entries = Vec::new();
    let icon_dir = default_data_dir().join("scan-icons");
    let _ = fs::create_dir_all(&icon_dir);
    let mut icon_pairs = Vec::new();
    // 待扫描目录栈：(目录, 是否为根目录)，根目录读取失败直接报错，子目录失败则跳过
    let mut pending = vec![(dir.to_path_buf(), true)];
    while let Some((current, is_root)) = pending.pop() {
        let reader = match fs::read_dir(&current) {
            Ok(reader) => reader,
            Err(e) if is_root => return Err(format!("读取目录失败：{e}")),
            Err(_) => continue,
        };
        for entry in reader {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();
            let file_name = entry.file_name().to_string_lossy().to_string();
            if file_name.eq_ignore_ascii_case("desktop.ini") || file_name == ".DS_Store" { continue; }
            let kind = entry.file_type().map_err(|e| e.to_string())?;
            // macOS 的 .app 是目录形态的应用包，按「快捷方式」处理且不再递归进入其内部
            let is_app_bundle = path.extension().is_some_and(|x| x.eq_ignore_ascii_case("app"));
            let shortcut = path.extension().is_some_and(|x| x.eq_ignore_ascii_case("lnk")) || is_app_bundle;
            if recursive && kind.is_dir() && !is_app_bundle { pending.push((path.clone(), false)); }
            let entry_type = if shortcut { "shortcut" } else if kind.is_dir() { "folder" } else if kind.is_file() { "file" } else { continue };
            let source_path = display_path(path.display().to_string());
            let folder_name = parent_folder_name(&source_path);
            let rel_path: Vec<String> = path.strip_prefix(dir)
                .map(|relative| relative.components().map(|part| part.as_os_str().to_string_lossy().to_string()).collect())
                .unwrap_or_default();
            let mut hasher = Sha256::new(); hasher.update(source_path.as_bytes());
            let icon_file = icon_cache_path(&icon_dir, &hex::encode(hasher.finalize()), &path);
            if !icon_file.exists() { icon_pairs.push((path.clone(), icon_file.clone())); }
            // macOS 应用包优先用本地化显示名（如「微信」而非「WeChat」），其余条目用文件名
            let fallback = || path.file_stem().or_else(|| path.file_name()).unwrap_or_default().to_string_lossy().into();
            #[cfg(target_os = "macos")]
            let name = if is_app_bundle { app_display_name(&path) } else { None }.unwrap_or_else(fallback);
            #[cfg(not(target_os = "macos"))]
            let name: String = fallback();
            entries.push(DesktopEntry {
                name,
                target: source_path.clone(),
                source_path,
                is_shortcut: shortcut,
                entry_type: entry_type.into(),
                scan_icon_path: None,
                folder_name,
                rel_path,
            });
        }
    }
    extract_icons(&icon_pairs);
    for entry in &mut entries {
        let mut hasher = Sha256::new(); hasher.update(entry.source_path.as_bytes());
        let icon_file = icon_cache_path(&icon_dir, &hex::encode(hasher.finalize()), Path::new(&entry.source_path));
        entry.scan_icon_path = icon_file.exists().then(|| display_path(icon_file.display().to_string()));
    }
    sort_scan_entries(&mut entries);
    Ok(entries)
}

/// 扫描结果排序：快捷方式在前，其次是系统图标（此电脑 / 回收站等），其余类型按名称排序
fn sort_scan_entries(entries: &mut [DesktopEntry]) {
    entries.sort_by(|a, b| {
        let rank = |e: &DesktopEntry| if e.is_shortcut { 0 } else if e.entry_type == "system" { 1 } else { 2 };
        rank(a).cmp(&rank(b)).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
}

// ---------- 桌面系统图标（此电脑 / 回收站等） ----------

/// 桌面「系统图标」是外壳虚拟对象而非文件，目录扫描读不到；按注册表配置单独补充进桌面扫描结果
#[cfg(windows)]
struct ShellIconSpec { clsid: &'static str, target: &'static str, fallback_name: &'static str, default_shown: bool, prefer_fallback_name: bool }

/// 「桌面图标设置」对话框中的五个系统图标：CLSID 即注册表 HideDesktopIcons 下的值名
#[cfg(windows)]
const SHELL_ICON_SPECS: &[ShellIconSpec] = &[
    ShellIconSpec { clsid: "{20D04FE0-3AEA-1069-A2D8-08002B30309D}", target: "shell:MyComputerFolder", fallback_name: "此电脑", default_shown: false, prefer_fallback_name: false },
    ShellIconSpec { clsid: "{645FF040-5081-101B-9F08-00AA002F954E}", target: "shell:RecycleBinFolder", fallback_name: "回收站", default_shown: true, prefer_fallback_name: false },
    // 命名空间显示名是「所有控制面板项」，与桌面图标标签「控制面板」不一致，这里以桌面标签为准
    ShellIconSpec { clsid: "{5399E694-6CE5-4D6C-8FCE-1D8870FDCBA0}", target: "shell:ControlPanelFolder", fallback_name: "控制面板", default_shown: false, prefer_fallback_name: true },
    ShellIconSpec { clsid: "{F02C1A0D-BE21-4350-88B0-7367FC96EF3C}", target: "shell:NetworkPlacesFolder", fallback_name: "网络", default_shown: false, prefer_fallback_name: false },
    ShellIconSpec { clsid: "{59031A47-3F72-44A7-89C5-5595FE6B30EE}", target: "shell:::{59031A47-3F72-44A7-89C5-5595FE6B30EE}", fallback_name: "用户的文件", default_shown: false, prefer_fallback_name: false },
];

/// 读注册表判断某系统图标当前是否显示在桌面：HideDesktopIcons 下值 0 显示、1 隐藏；
/// 两个面板配置都未写过该项时用默认值（全新系统默认只显示回收站）
#[cfg(windows)]
fn shell_icon_shown(clsid: &str, default_shown: bool) -> bool {
    let base = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
    for subkey in [
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\HideDesktopIcons\NewStartPanel",
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\HideDesktopIcons\ClassicStartMenu",
    ] {
        if let Ok(key) = base.open_subkey(subkey) {
            if let Ok(value) = key.get_value::<u32, _>(clsid) { return value == 0; }
        }
    }
    default_shown
}

/// 提取外壳虚拟对象（shell: 目标）的图标与系统显示名：SHGetFileInfo 不认这类字符串路径，
/// 需先 SHParseDisplayName 解析成 PIDL 再取图标（SHGFI_PIDL）。
/// 返回与 pairs 等长的显示名列表（取不到为空串），图标写入对应输出文件；脚本写临时文件执行，理由同 extract_icons
#[cfg(windows)]
fn extract_shell_icons(pairs: &[(String, PathBuf)]) -> Vec<String> {
    if pairs.is_empty() { return Vec::new(); }
    const TYPE_DEF: &str = r#"Add-Type -AssemblyName System.Drawing
Add-Type -ReferencedAssemblies System.Drawing -TypeDefinition @'
using System;
using System.Drawing;
using System.Runtime.InteropServices;
public static class SuqiShellIcon {
  [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Auto)]
  public struct SHFILEINFO { public IntPtr hIcon; public int iIcon; public uint dwAttributes; [MarshalAs(UnmanagedType.ByValTStr, SizeConst=260)] public string szDisplayName; [MarshalAs(UnmanagedType.ByValTStr, SizeConst=80)] public string szTypeName; }
  [DllImport("shell32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr SHGetFileInfo(IntPtr pszPath, uint dwFileAttributes, ref SHFILEINFO psfi, uint cbFileInfo, uint uFlags);
  [DllImport("shell32.dll", CharSet=CharSet.Unicode)] public static extern int SHParseDisplayName(string pszName, IntPtr pbc, out IntPtr ppidl, uint sfgaoIn, out uint psfgaoOut);
  [DllImport("ole32.dll")] public static extern void CoTaskMemFree(IntPtr pv);
  [DllImport("user32.dll")] public static extern bool DestroyIcon(IntPtr hIcon);
  public static void Save(string name, string output) {
    IntPtr pidl; uint attr;
    if (SHParseDisplayName(name, IntPtr.Zero, out pidl, 0, out attr) != 0) { WriteName(""); return; }
    SHFILEINFO info = new SHFILEINFO();
    IntPtr res = SHGetFileInfo(pidl, 0, ref info, (uint)Marshal.SizeOf(info), 0x308);
    CoTaskMemFree(pidl);
    if (res == IntPtr.Zero || info.hIcon == IntPtr.Zero) { WriteName(""); return; }
    try { using (Icon icon = Icon.FromHandle(info.hIcon)) using (Bitmap bmp = icon.ToBitmap()) { bmp.Save(output, System.Drawing.Imaging.ImageFormat.Png); } } catch {}
    DestroyIcon(info.hIcon);
    WriteName(info.szDisplayName ?? "");
  }
  // 直接往标准输出写 UTF-8 原始字节：绕开控制台编码，中文显示名不会乱码
  static void WriteName(string value) {
    byte[] bytes = System.Text.Encoding.UTF8.GetBytes(value + "\n");
    using (System.IO.Stream stdout = System.Console.OpenStandardOutput()) { stdout.Write(bytes, 0, bytes.Length); }
  }
}
'@
"#;
    let values = pairs.iter().flat_map(|(input, output)| [ps_quote(input), ps_quote(output.display().to_string())]).collect::<Vec<_>>().join(",");
    let script = format!("{TYPE_DEF}$p=@({values}); for($i=0;$i -lt $p.Count;$i+=2){{ [SuqiShellIcon]::Save($p[$i],$p[$i+1]) }}");
    let script_file = std::env::temp_dir().join(format!("suqi-shell-icons-{}-{}.ps1", std::process::id(), now()));
    // PowerShell 5.1 默认按 ANSI 读取脚本文件，必须带 UTF-8 BOM（同 extract_icons）
    let mut bytes = vec![0xEFu8, 0xBB, 0xBF];
    bytes.extend_from_slice(script.as_bytes());
    if fs::write(&script_file, bytes).is_err() { return vec![String::new(); pairs.len()]; }
    let mut command = Command::new("powershell");
    command.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"]).arg(&script_file);
    hide_console(&mut command);
    let output = command.output();
    let _ = fs::remove_file(&script_file);
    let mut names: Vec<String> = match output {
        Ok(output) => String::from_utf8_lossy(&output.stdout).lines().map(|line| line.trim().to_string()).collect(),
        Err(_) => Vec::new(),
    };
    names.resize(pairs.len(), String::new());
    names
}

/// 把当前显示在桌面的系统图标并入扫描结果：条目类型为 system，启动目标用 shell: 命名空间字符串，
/// 导入后经 normalize_target 的 shell: 分支原样保存，open_item 里由 explorer 解析打开
#[cfg(windows)]
fn append_desktop_shell_entries(entries: &mut Vec<DesktopEntry>) {
    let icon_dir = default_data_dir().join("scan-icons");
    let _ = fs::create_dir_all(&icon_dir);
    let specs: Vec<&ShellIconSpec> = SHELL_ICON_SPECS.iter().filter(|spec| shell_icon_shown(spec.clsid, spec.default_shown)).collect();
    if specs.is_empty() { return; }
    // 图标文件名规则与 scan_dir 一致（来源字符串的 sha256）；每次扫描都重新提取，回收站空/满等图标变化能跟进，同时拿到系统本地化显示名
    let pairs: Vec<(String, PathBuf)> = specs.iter().map(|spec| {
        let mut hasher = Sha256::new(); hasher.update(spec.target.as_bytes());
        (spec.target.to_string(), icon_dir.join(format!("{}.png", hex::encode(hasher.finalize()))))
    }).collect();
    let names = extract_shell_icons(&pairs);
    for ((spec, (_, icon_file)), display_name) in specs.iter().zip(pairs.iter()).zip(names) {
        let name = if display_name.is_empty() || spec.prefer_fallback_name { spec.fallback_name.to_string() } else { display_name };
        entries.push(DesktopEntry {
            name: name.clone(),
            source_path: spec.target.to_string(),
            target: spec.target.to_string(),
            is_shortcut: false,
            entry_type: "system".into(),
            scan_icon_path: icon_file.exists().then(|| display_path(icon_file.display().to_string())),
            folder_name: None,
            rel_path: vec![name],
        });
    }
}

/// 扫描桌面（默认入口）。声明为 async 以脱离主线程执行，避免耗时扫描阻塞界面（macOS 上曾表现为「点击扫描没反应」）
#[tauri::command]
async fn scan_desktop(recursive: Option<bool>) -> Result<Vec<DesktopEntry>, String> {
    let desktop = dirs::desktop_dir().or_else(|| dirs::home_dir().map(|p| p.join("Desktop"))).ok_or("无法定位桌面目录")?;
    let mut desktops = vec![desktop];
    // Windows 桌面会合并显示当前用户与公共桌面；安装程序常为所有用户把快捷方式放进公共桌面，不能只扫前者
    #[cfg(windows)]
    if let Some(public_desktop) = dirs::public_dir().map(|path| path.join("Desktop")) {
        if public_desktop.is_dir() { desktops.push(public_desktop); }
    }
    let recursive = recursive.unwrap_or(false);
    let mut entries = Vec::new();
    for desktop in desktops { entries.append(&mut scan_dir(&desktop, recursive)?); }
    // 两个桌面来源路径不同时都保留；同一目录被重复加入时按来源路径去重
    let mut seen = HashSet::new();
    entries.retain(|entry| seen.insert(entry.source_path.to_lowercase()));
    // Windows 下把显示在桌面的系统图标（此电脑 / 回收站等虚拟对象）一并并入，再统一排序
    #[cfg(windows)]
    append_desktop_shell_entries(&mut entries);
    sort_scan_entries(&mut entries);
    Ok(entries)
}

/// 扫描用户手动选择的文件夹（与桌面扫描同规则）
#[tauri::command]
async fn scan_folder(dir: String, recursive: Option<bool>) -> Result<Vec<DesktopEntry>, String> {
    let path = PathBuf::from(dir.trim());
    if !path.is_dir() { return Err("请选择一个有效的文件夹".into()); }
    scan_dir(&path, recursive.unwrap_or(false))
}

/// 系统「开始菜单 / 应用程序」目录（当前用户 + 所有用户），不存在的直接忽略
fn start_menu_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    #[cfg(windows)]
    {
        if let Some(appdata) = dirs::data_dir() {
            dirs.push(appdata.join("Microsoft").join("Windows").join("Start Menu").join("Programs"));
        }
        if let Ok(program_data) = std::env::var("ProgramData") {
            dirs.push(PathBuf::from(program_data).join("Microsoft").join("Windows").join("Start Menu").join("Programs"));
        }
    }
    #[cfg(target_os = "macos")]
    {
        dirs.push(PathBuf::from("/Applications"));
        // macOS Catalina 起系统自带应用（App Store、备忘录、短信等）迁到了 /System/Applications
        dirs.push(PathBuf::from("/System/Applications"));
        if let Some(home) = dirs::home_dir() { dirs.push(home.join("Applications")); }
    }
    dirs.retain(|dir| dir.is_dir());
    dirs
}

/// 扫描系统开始菜单 / macOS 应用程序目录（当前用户 + 所有用户）。async 理由同 scan_desktop
#[tauri::command]
async fn scan_start_menu(recursive: Option<bool>) -> Result<Vec<DesktopEntry>, String> {
    let dirs = start_menu_dirs();
    if dirs.is_empty() { return Err("未找到系统应用目录".into()); }
    let recursive = recursive.unwrap_or(false);
    let mut entries = Vec::new();
    for dir in dirs { entries.append(&mut scan_dir(&dir, recursive)?); }
    sort_scan_entries(&mut entries);
    // 同一快捷方式可能同时存在于用户与全局开始菜单，按来源路径去重
    let mut seen = HashSet::new();
    entries.retain(|entry| seen.insert(entry.source_path.to_lowercase()));
    Ok(entries)
}

/// 取路径所在文件夹的名称，用于导入时「按文件夹名称分组」
fn parent_folder_name(path: &str) -> Option<String> {
    Path::new(path).parent()?.file_name().map(|name| name.to_string_lossy().to_string())
}

/// 按名称查找分组，不存在则新建并返回其 id
fn group_id_by_name(store: &mut Store, name: &str) -> String {
    if let Some(group) = store.groups.iter().find(|group| group.name == name) { return group.id.clone(); }
    let group = Group { id: new_id(), name: name.to_string(), sort_order: store.groups.iter().map(|group| group.sort_order).max().unwrap_or(-1) + 1 };
    store.groups.push(group.clone());
    group.id
}

#[tauri::command]
fn import_scanned(data: State<'_, AppData>, entries: Vec<DesktopEntry>, group_id: Option<String>, group_by_folder: bool) -> Result<ImportResult, String> {
    let shortcut_paths: Vec<PathBuf> = entries.iter().filter(|e| e.is_shortcut).map(|e| PathBuf::from(&e.source_path)).collect();
    let shortcut_targets = resolve_shortcuts(&shortcut_paths);
    let mut shortcut_index = 0;
    // (名称, 解析后的真实目标, 所在文件夹, 原始快捷方式路径)
    let mut prepared: Vec<(String, String, Option<String>, Option<String>)> = Vec::new();
    // 失败明细：记录条目名、来源路径与失败原因，导入结束后统一列出
    let mut invalids: Vec<ImportSkip> = Vec::new();
    for entry in entries {
        if entry.name.trim().is_empty() {
            invalids.push(ImportSkip { name: "（未命名）".into(), target: entry.source_path.clone(), group_name: None, reason: Some("名称为空".into()) });
            continue;
        }
        let folder = parent_folder_name(&entry.source_path);
        // 快捷方式条目同时保留原始 .lnk 路径，启动时经它还原 目标+参数+工作目录
        let (candidate, lnk_path) = if entry.is_shortcut {
            let target = shortcut_targets.get(shortcut_index).cloned().unwrap_or_default();
            shortcut_index += 1; (target, Some(entry.source_path.clone()))
        } else { (entry.source_path.clone(), None) };
        match normalize_target(&candidate, false) {
            Ok(target) => prepared.push((entry.name, target, folder, lnk_path)),
            Err(error) if lnk_path.is_some() => {
                // 快捷方式目标解析失败（目标为空、已被删除等特殊链接）：退化为按 .lnk 自身导入，
                // 启动时仍经 lnk_path 由 Shell 处理，避免误报「无效」
                match fs::canonicalize(&entry.source_path) {
                    Ok(path) => prepared.push((entry.name, display_path(path.display().to_string()), folder, lnk_path)),
                    Err(_) => invalids.push(ImportSkip { name: entry.name, target: entry.source_path, group_name: None, reason: Some(error) }),
                }
            }
            Err(error) => invalids.push(ImportSkip { name: entry.name, target: entry.source_path, group_name: None, reason: Some(error) }),
        }
    }
    let mut store = data.store.lock().unwrap();
    let mut known: HashSet<String> = store.items.iter().map(|item| item.target.to_lowercase()).collect();
    let mut added = 0;
    // 重复明细：记录与哪个已有条目冲突及其所在分组（同批次先入组的条目也能取到分组名）
    let mut duplicates: Vec<ImportSkip> = Vec::new();
    // 成功导入的快捷方式原始路径（仅 .lnk；macOS 的「快捷方式」是 .app 应用包本体，绝不收集）：供导入完成后可选删除
    let mut imported_shortcuts: Vec<String> = Vec::new();
    let mut order = store.items.iter().map(|item| item.sort_order).max().unwrap_or(-1) + 1;
    for (name, target, folder, lnk_path) in prepared {
        if !known.insert(target.to_lowercase()) {
            // 旧条目缺少快捷方式来源时，本次扫描按真实目标匹配补齐，顺带修复历史数据
            if let Some(lnk_path) = lnk_path {
                if let Some(old) = store.items.iter_mut().find(|x| x.target.eq_ignore_ascii_case(&target)) {
                    if old.lnk_path.is_none() { old.lnk_path = Some(lnk_path); }
                }
            }
            let group_name = store.items.iter().find(|x| x.target.eq_ignore_ascii_case(&target)).map(|item| item_group_label(&store, item));
            duplicates.push(ImportSkip { name, target, group_name, reason: None });
            continue;
        }
        // 勾选「按文件夹名称分组」时优先使用条目所在文件夹名（不存在则新建），取不到时回退到当前分组
        let target_group = if group_by_folder {
            folder.filter(|name| !name.trim().is_empty()).map(|name| group_id_by_name(&mut store, &name)).or_else(|| group_id.clone())
        } else { group_id.clone() };
        if let Some(lnk) = &lnk_path {
            // 只收集真正的 .lnk 文件：macOS 的「快捷方式」是 .app 应用包本体，绝不能删
            if Path::new(lnk).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("lnk")) { imported_shortcuts.push(lnk.clone()); }
        }
        store.items.push(LauncherItem { id: new_id(), name: name.clone(), keyword: name, target, lnk_path, group_id: target_group, is_encrypted: false, is_cmd: false, icon_path: None, sort_order: order, created_at: now(), description: String::new() });
        order += 1; added += 1;
    }
    persist(&data, &store)?;
    Ok(ImportResult { added, skipped_duplicates: duplicates.len(), skipped_invalid: invalids.len(), duplicates, invalids, imported_shortcuts })
}

/// 导入成功后删除源快捷方式：仅限 .lnk 文件本身，绝不触碰其指向的目标文件；
/// 同时清掉对应条目的 lnk_path，之后启动直接打开已解析的真实目标（open_item 本就有 lnk 缺失回退）
#[tauri::command]
fn delete_shortcut_files(data: State<'_, AppData>, paths: Vec<String>) -> Result<DeleteShortcutsResult, String> {
    let mut deleted_paths: Vec<String> = Vec::new();
    let mut failures: Vec<ImportSkip> = Vec::new();
    for raw in paths {
        let path = PathBuf::from(&raw);
        let name = || path.file_stem().or_else(|| path.file_name()).unwrap_or_default().to_string_lossy().to_string();
        // 安全闸：不是 .lnk 快捷方式文件的一律拒绝删除，避免误删目标程序 / 文件
        if !path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("lnk")) || !path.is_file() {
            failures.push(ImportSkip { name: name(), target: raw.clone(), group_name: None, reason: Some("不是有效的快捷方式文件".into()) });
            continue;
        }
        match fs::remove_file(&path) {
            Ok(_) => deleted_paths.push(raw),
            Err(error) => failures.push(ImportSkip { name: name(), target: raw.clone(), group_name: None, reason: Some(error.to_string()) }),
        }
    }
    if !deleted_paths.is_empty() {
        let deleted: HashSet<String> = deleted_paths.iter().map(|p| p.to_lowercase()).collect();
        let mut store = data.store.lock().unwrap();
        for item in &mut store.items {
            if item.lnk_path.as_ref().is_some_and(|lnk| deleted.contains(&lnk.to_lowercase())) { item.lnk_path = None; }
        }
        persist(&data, &store)?;
    }
    Ok(DeleteShortcutsResult { deleted: deleted_paths.len(), failures })
}

// ---------- 拖拽添加 ----------

/// 拖拽到面板的文件 / 文件夹 / 快捷方式 / 网址文件，解析为「添加启动项」弹窗的草稿
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DropDraft { name: String, target: String, icon_path: Option<String>, lnk_path: Option<String> }

/// 解析 .url 网址文件（INI 格式，取 URL= 行）
fn read_url_shortcut(path: &Path) -> Option<String> {
    let content = fs::read_to_string(path).ok()?;
    content.lines().map(str::trim).find(|line| line.len() > 4 && line[..4].eq_ignore_ascii_case("url=")).map(|line| line[4..].trim().to_string()).filter(|url| is_url(url))
}

#[tauri::command]
fn prepare_dropped(paths: Vec<String>) -> Vec<DropDraft> {
    let icon_dir = default_data_dir().join("scan-icons");
    let _ = fs::create_dir_all(&icon_dir);
    let dropped: Vec<(String, PathBuf)> = paths.into_iter().filter_map(|raw| {
        let path = PathBuf::from(&raw);
        path.exists().then_some((raw, path))
    }).collect();
    // 与扫描导入一致，批量解析快捷方式，让添加弹窗直接显示真实目标
    let shortcut_paths: Vec<PathBuf> = dropped.iter().filter(|(_, path)| path.extension().is_some_and(|x| x.eq_ignore_ascii_case("lnk"))).map(|(_, path)| path.clone()).collect();
    let shortcut_targets = resolve_shortcuts(&shortcut_paths);
    let mut shortcut_index = 0;
    let mut drafts: Vec<(DropDraft, PathBuf)> = Vec::new();
    let mut icon_pairs = Vec::new();
    for (raw, path) in dropped {
        // macOS 的 .app 应用包是目录，名称取 stem；普通目录取完整目录名，避免目录名中的 . 被当作扩展名截断
        let is_app_bundle = cfg!(target_os = "macos") && path.extension().is_some_and(|x| x.eq_ignore_ascii_case("app"));
        let name = if path.is_dir() && !is_app_bundle { path.file_name() } else { path.file_stem() }
            .map(|x| x.to_string_lossy().to_string()).unwrap_or_else(|| raw.clone());
        let source_path = display_path(path.display().to_string());
        let is_lnk = path.extension().is_some_and(|x| x.eq_ignore_ascii_case("lnk"));
        // .url 与 .lnk 都在生成草稿时解析真实目标；同时保留原始 .lnk，保存后仍由 Shell 还原参数与工作目录
        let (target, lnk_path) = if path.extension().is_some_and(|x| x.eq_ignore_ascii_case("url")) {
            match read_url_shortcut(&path) { Some(url) => (url, None), None => continue }
        } else if is_lnk {
            let resolved = shortcut_targets.get(shortcut_index).cloned().unwrap_or_default();
            shortcut_index += 1;
            let target = normalize_target(&resolved, false).unwrap_or_else(|_| source_path.clone());
            (target, Some(source_path))
        } else {
            (source_path, None)
        };
        // 图标文件名规则与 scan_dir 一致（来源路径的 sha256），已缓存则复用
        let mut hasher = Sha256::new(); hasher.update(raw.as_bytes());
        let icon_file = icon_cache_path(&icon_dir, &hex::encode(hasher.finalize()), &path);
        if !icon_file.exists() { icon_pairs.push((path.clone(), icon_file.clone())); }
        drafts.push((DropDraft { name, target, icon_path: None, lnk_path }, icon_file));
    }
    extract_icons(&icon_pairs);
    drafts.into_iter().map(|(mut draft, icon_file)| {
        draft.icon_path = icon_file.exists().then(|| display_path(icon_file.display().to_string()));
        draft
    }).collect()
}

// ---------- 还原启动项到文件夹 ----------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExportRequest {
    /// 导出目标文件夹
    dir: String,
    /// 是否按分组创建子文件夹（「未分组」始终直接放在根目录）
    group_folders: bool,
    /// 勾选的启动项 id
    item_ids: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportResult {
    exported: usize,
    /// 文件 / 文件夹类型的启动项不导出，逐条列出
    skipped: Vec<ImportSkip>,
    failures: Vec<ImportSkip>,
    /// 导出目标文件夹（结果页「打开文件夹查看」用）
    dir: String,
}

/// 清洗为合法的文件 / 文件夹名：替换 Windows 保留字符与控制字符，去掉首尾空格与点
fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() { '_' } else { c })
        .collect();
    let cleaned = cleaned.trim_matches(|c: char| c == ' ' || c == '.').to_string();
    if cleaned.is_empty() { "未命名".into() } else { cleaned }
}

/// 同目录下重名时追加序号：name.ext、name (2).ext …（同时避开磁盘上已存在的同名文件）
fn unique_dest(used: &mut HashMap<PathBuf, HashSet<String>>, folder: &Path, name: &str, ext: &str) -> PathBuf {
    let occupied = used.entry(folder.to_path_buf()).or_default();
    let mut candidate = if ext.is_empty() { name.to_string() } else { format!("{name}.{ext}") };
    let mut counter = 2;
    while !occupied.insert(candidate.to_lowercase()) || folder.join(&candidate).exists() {
        candidate = if ext.is_empty() { format!("{name} ({counter})") } else { format!("{name} ({counter}).{ext}") };
        counter += 1;
    }
    folder.join(candidate)
}

/// 条目导出时所在的子文件夹名：未分组返回 None（放根目录）；加密分组固定为「加密」
fn export_subfolder(item: &LauncherItem, groups: &[Group], group_folders: bool) -> Option<String> {
    if !group_folders { return None; }
    let id = item.group_id.as_deref()?;
    if id == ENCRYPTED_GROUP { return Some("加密".into()); }
    groups.iter().find(|group| group.id == id).map(|group| sanitize_filename(&group.name))
}

fn export_skip(item: &LauncherItem, reason: &str) -> ImportSkip {
    ImportSkip { name: item.name.clone(), target: item.target.clone(), group_name: None, reason: Some(reason.into()) }
}

/// 写入一个导出文件（自动创建所属分组文件夹）
fn write_export_file(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = dest.parent() { fs::create_dir_all(parent).map_err(|e| format!("创建文件夹失败：{e}"))?; }
    fs::write(dest, bytes).map_err(|e| format!("写入文件失败：{e}"))
}

/// 复制现成文件（原始 .lnk / .url）到导出目录
fn copy_export_file(source: &Path, dest: &Path) -> Result<(), String> {
    if let Some(parent) = dest.parent() { fs::create_dir_all(parent).map_err(|e| format!("创建文件夹失败：{e}"))?; }
    fs::copy(source, dest).map_err(|e| format!("复制文件失败：{e}"))?;
    Ok(())
}

/// Windows 批量创建 .lnk 快捷方式：经 PowerShell WScript.Shell，返回值与 jobs 按序对齐。
/// 脚本写入临时文件执行：避免命令行长度上限与中文路径乱码（同 extract_icons 的做法）
#[cfg(windows)]
fn create_shortcuts(jobs: &[(PathBuf, String)]) -> Vec<bool> {
    if jobs.is_empty() { return Vec::new(); }
    let values = jobs.iter().flat_map(|(lnk, target)| [ps_quote(lnk.display().to_string()), ps_quote(target)]).collect::<Vec<_>>().join(",");
    let script = format!("[Console]::OutputEncoding=[Text.Encoding]::UTF8; $w=New-Object -ComObject WScript.Shell; $p=@({values}); for($i=0;$i -lt $p.Count;$i+=2){{ try {{ $s=$w.CreateShortcut($p[$i]); $s.TargetPath=$p[$i+1]; $s.Save(); '1' }} catch {{ '0' }} }}");
    let script_file = std::env::temp_dir().join(format!("suqi-links-{}-{}.ps1", std::process::id(), now()));
    // PowerShell 5.1 默认按 ANSI 读取脚本文件，含中文路径时必须带 UTF-8 BOM 才不会乱码
    let mut bytes = vec![0xEFu8, 0xBB, 0xBF];
    bytes.extend_from_slice(script.as_bytes());
    if fs::write(&script_file, bytes).is_err() { return jobs.iter().map(|_| false).collect(); }
    let mut command = Command::new("powershell");
    command.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"]).arg(&script_file);
    hide_console(&mut command);
    let output = command.output();
    let _ = fs::remove_file(&script_file);
    match output {
        Ok(output) => {
            let lines: Vec<String> = String::from_utf8_lossy(&output.stdout).lines().map(|line| line.trim().to_string()).collect();
            jobs.iter().enumerate().map(|(index, _)| lines.get(index).map(String::as_str) == Some("1")).collect()
        }
        Err(_) => jobs.iter().map(|_| false).collect(),
    }
}

/// macOS / Linux 下用符号链接代替 .lnk
#[cfg(all(not(windows), unix))]
fn create_link(target: &str, dest: &Path) -> Result<(), String> {
    if let Some(parent) = dest.parent() { fs::create_dir_all(parent).map_err(|e| format!("创建文件夹失败：{e}"))?; }
    std::os::unix::fs::symlink(target, dest).map_err(|e| format!("创建链接失败：{e}"))
}

/// XML 转义（macOS .webloc 用）
#[cfg(target_os = "macos")]
fn xml_escape(value: &str) -> String {
    value.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// 导出执行体。Windows 创建 .lnk 要调 PowerShell，整体放进 spawn_blocking 避免阻塞主线程
fn export_items_inner(dir: &Path, items: &[LauncherItem], groups: &[Group], group_folders: bool) -> Result<ExportResult, String> {
    let mut used: HashMap<PathBuf, HashSet<String>> = HashMap::new();
    let mut skipped: Vec<ImportSkip> = Vec::new();
    let mut failures: Vec<ImportSkip> = Vec::new();
    let mut exported = 0;
    // Windows 待创建的 .lnk：(快捷方式路径, 真实目标, 条目名)，最后批量交给 PowerShell
    #[cfg(windows)]
    let mut link_jobs: Vec<(PathBuf, String, String)> = Vec::new();

    for item in items {
        let folder = match export_subfolder(item, groups, group_folders) {
            Some(name) => dir.join(name),
            None => dir.to_path_buf(),
        };
        let name = sanitize_filename(&item.name);
        // 1) CMD 命令 → .bat（macOS / Linux → 可执行的 .command）
        if item.is_cmd {
            #[cfg(windows)]
            let (ext, content) = ("bat", format!("@echo off\r\nchcp 65001>nul\r\n{}\r\n", item.target));
            #[cfg(not(windows))]
            let (ext, content) = ("command", format!("#!/bin/sh\n{}\n", item.target));
            let dest = unique_dest(&mut used, &folder, &name, ext);
            match write_export_file(&dest, content.as_bytes()) {
                Ok(_) => {
                    #[cfg(all(not(windows), unix))]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        if let Ok(meta) = fs::metadata(&dest) { let mut perm = meta.permissions(); perm.set_mode(perm.mode() | 0o755); let _ = fs::set_permissions(&dest, perm); }
                    }
                    exported += 1;
                }
                Err(error) => failures.push(ImportSkip { reason: Some(error), ..export_skip(item, "") }),
            }
            continue;
        }
        // 2) 网址 → .url（Windows Internet Shortcut；macOS → .webloc）
        if is_url(&item.target) {
            #[cfg(target_os = "macos")]
            let (ext, content) = ("webloc", format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>URL</key><string>{}</string></dict></plist>\n", xml_escape(&item.target)));
            #[cfg(not(target_os = "macos"))]
            let (ext, content) = ("url", format!("[InternetShortcut]\r\nURL={}\r\n", item.target));
            let dest = unique_dest(&mut used, &folder, &name, ext);
            match write_export_file(&dest, content.as_bytes()) {
                Ok(_) => exported += 1,
                Err(error) => failures.push(ImportSkip { reason: Some(error), ..export_skip(item, "") }),
            }
            continue;
        }
        let path = Path::new(&item.target);
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_lowercase();
        // macOS 的 .app 是目录形态的应用包，按程序处理
        let is_app = cfg!(target_os = "macos") && ext == "app";
        // 3) 原始 .lnk 还在 → 直接复制（保留参数 / 工作目录）
        if let Some(lnk) = item.lnk_path.as_deref().filter(|p| Path::new(p).is_file()) {
            let dest = unique_dest(&mut used, &folder, &name, "lnk");
            match copy_export_file(Path::new(lnk), &dest) {
                Ok(_) => exported += 1,
                Err(error) => failures.push(ImportSkip { reason: Some(error), ..export_skip(item, "") }),
            }
            continue;
        }
        // 4) 文件夹不导出（macOS .app 应用包除外）
        if path.is_dir() && !is_app {
            skipped.push(export_skip(item, "文件夹不导出"));
            continue;
        }
        // 5) 目标本身是 .lnk / .url 文件 → 直接复制即可使用
        if matches!(ext.as_str(), "lnk" | "url") && path.is_file() {
            let dest = unique_dest(&mut used, &folder, &name, &ext);
            match copy_export_file(path, &dest) {
                Ok(_) => exported += 1,
                Err(error) => failures.push(ImportSkip { reason: Some(error), ..export_skip(item, "") }),
            }
            continue;
        }
        // 6) 可执行程序 → 创建 .lnk 快捷方式（macOS / Linux → 符号链接）
        let is_executable = matches!(ext.as_str(), "exe" | "com" | "bat" | "cmd" | "ps1" | "msi") || is_app;
        if is_executable && (path.is_file() || is_app) {
            #[cfg(windows)]
            {
                let dest = unique_dest(&mut used, &folder, &name, "lnk");
                link_jobs.push((dest, item.target.clone(), item.name.clone()));
            }
            #[cfg(all(not(windows), unix))]
            {
                let dest = unique_dest(&mut used, &folder, &name, "");
                match create_link(&item.target, &dest) {
                    Ok(_) => exported += 1,
                    Err(error) => failures.push(ImportSkip { reason: Some(error), ..export_skip(item, "") }),
                }
            }
            continue;
        }
        // 7) 其余普通文件不导出
        skipped.push(export_skip(item, "文件不导出"));
    }

    #[cfg(windows)]
    if !link_jobs.is_empty() {
        for (lnk, _, _) in &link_jobs {
            if let Some(parent) = lnk.parent() { let _ = fs::create_dir_all(parent); }
        }
        let jobs: Vec<(PathBuf, String)> = link_jobs.iter().map(|(lnk, target, _)| (lnk.clone(), target.clone())).collect();
        let results = create_shortcuts(&jobs);
        for ((_, target, name), ok) in link_jobs.iter().zip(results) {
            if ok { exported += 1; }
            else { failures.push(ImportSkip { name: name.clone(), target: target.clone(), group_name: None, reason: Some("创建快捷方式失败".into()) }); }
        }
    }

    Ok(ExportResult { exported, skipped, failures, dir: String::new() })
}

/// 把勾选的启动项还原到指定文件夹：
/// 程序 / 快捷方式 → .lnk（原始 .lnk 还在时直接复制，保留参数与工作目录）；CMD 命令 → .bat；网址 → .url；
/// 文件 / 文件夹不生成任何内容，逐条记入 skipped。声明为 async：导出在后台线程执行，不阻塞界面。
#[tauri::command]
async fn export_items(data: State<'_, AppData>, request: ExportRequest) -> Result<ExportResult, String> {
    let dir = PathBuf::from(request.dir.trim());
    if !dir.is_dir() { return Err("请选择一个有效的导出文件夹".into()); }
    let (selected, groups) = {
        let store = data.store.lock().unwrap();
        let wanted: HashSet<&str> = request.item_ids.iter().map(String::as_str).collect();
        let mut selected: Vec<LauncherItem> = store.items.iter().filter(|item| wanted.contains(item.id.as_str())).cloned().collect();
        if selected.is_empty() { return Err("请至少选择一个启动项".into()); }
        // 加密条目必须先解锁才允许导出（前端会引导解锁，这里兜底校验）
        if !data.unlocked.load(Ordering::SeqCst) && selected.iter().any(encrypted) { return Err("加密分组请先解锁后再导出".into()); }
        selected.sort_by_key(|item| item.sort_order);
        (selected, store.groups.clone())
    };
    let group_folders = request.group_folders;
    let display = display_path(dir.display().to_string());
    let mut result = tauri::async_runtime::spawn_blocking(move || export_items_inner(&dir, &selected, &groups, group_folders))
        .await
        .map_err(|e| e.to_string())??;
    result.dir = display;
    Ok(result)
}

/// 补齐缺失的条目图标。声明为 async + spawn_blocking：图标提取要调用外部命令
/// （Windows PowerShell / macOS sips、osascript），同步命令会在主线程执行导致界面卡死（导入后刷新图标时尤其明显）。
#[tauri::command]
async fn item_icons(data: State<'_, AppData>, state: State<'_, ConfigState>, ids: Vec<String>) -> Result<Vec<ItemIcon>, String> {
    // 前端只提交尚未有图标的条目，避免改名、分组调整等刷新重复扫描全部目标。
    let requested: HashSet<String> = ids.into_iter().collect();
    let items = data.store.lock().unwrap().items.iter().filter(|item| requested.contains(&item.id)).cloned().collect::<Vec<_>>();
    let cache_dir = state.data_dir.join("icons");
    let _ = fs::create_dir_all(&cache_dir);
    #[cfg(any(windows, target_os = "macos"))]
    {
        let pairs = items.iter().filter_map(|item| {
            let input = PathBuf::from(&item.target);
            let macos_folder = cfg!(target_os = "macos") && input.is_dir() && !input.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("app"));
            // macOS 文件夹即使用户旧数据已记录 icon_path，也切换到新版缓存，防止继续显示错误图标
            if (item.icon_path.is_some() && !macos_folder) || item.is_cmd || is_url(&item.target) { return None; }
            let output = icon_cache_path(&cache_dir, &item.id, &input);
            (!output.exists()).then_some((input, output))
        }).collect::<Vec<_>>();
        let _ = tauri::async_runtime::spawn_blocking(move || extract_icons(&pairs)).await;
    }
    let icons = items.into_iter().map(|item| {
        let input = PathBuf::from(&item.target);
        let cached = icon_cache_path(&cache_dir, &item.id, &input);
        let macos_folder = cfg!(target_os = "macos") && input.is_dir() && !input.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("app"));
        let icon_path = if macos_folder {
            cached.exists().then(|| display_path(cached.display().to_string()))
        } else {
            item.icon_path.or_else(|| cached.exists().then(|| display_path(cached.display().to_string())))
        };
        ItemIcon { id: item.id, icon_path }
    }).collect();
    Ok(icons)
}

// ---------- 设置页命令 ----------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ListResult { items: Vec<LauncherItem>, groups: Vec<Group>, password_set: bool, unlocked: bool }

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SearchText { id: String, name: String, full_pinyin: String, initials: String, keyword: String, keyword_full_pinyin: String, keyword_initials: String }

#[tauri::command]
fn get_config(state: State<'_, ConfigState>) -> AppConfig { state.config.lock().unwrap().clone() }

#[tauri::command]
fn save_config(state: State<'_, ConfigState>, app: tauri::AppHandle, config: AppConfig) -> Result<(), String> {
    *state.config.lock().unwrap() = config.clone();
    save_config_file(&config)?;
    apply_proxy_env(&config); // 代理设置变更即时生效（影响 updater 插件等读取进程环境变量的网络请求）
    register_hotkey(&app, &config.hotkey)?;
    apply_autostart(&app, config.autostart);
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.set_always_on_top(config.always_on_top);
        if config.panel_lower_center { position_main_panel(&win, true); }
    }
    sync_tray_pinned(&app, config.always_on_top);
    apply_configured_window_effects(&app, &config);
    let _ = app.emit("config-changed", config);
    Ok(())
}

#[tauri::command]
fn get_db_info(data: State<'_, AppData>, _state: State<'_, ConfigState>) -> serde_json::Value {
    let store = data.store.lock().unwrap();
    let path = db_path();
    let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    serde_json::json!({
        "path": display_path(path.display().to_string()),
        "size": size,
        "itemCount": store.items.len(),
        "groupCount": store.groups.len(),
        "passwordSet": store.password.is_some(),
    })
}

fn append_panel_diagnostic(dir: &Path, stage: &str, detail: &str) {
    let line = format!("{} [{stage}] {detail}\n", now());
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(dir.join("panel-diagnostic.log")) {
        let _ = file.write_all(line.as_bytes());
    }
}

fn panel_log(app: &tauri::AppHandle, stage: &str, detail: &str) {
    let dir = app.state::<ConfigState>().data_dir.clone();
    append_panel_diagnostic(&dir, stage, detail);
}

#[tauri::command]
fn panel_diagnostic(state: State<'_, ConfigState>, stage: String, detail: String) {
    append_panel_diagnostic(&state.data_dir, &stage, &detail);
}

#[tauri::command]
fn panel_shown_ready(app: tauri::AppHandle, sequence: u64) {
    PANEL_FRONTEND_ACK.fetch_max(sequence, Ordering::SeqCst);
    panel_log(&app, "frontend-ack", &format!("sequence={sequence}"));
}

fn aux_sequence_pair(label: &str) -> Option<(&'static std::sync::atomic::AtomicU64, &'static std::sync::atomic::AtomicU64)> {
    match label {
        "settings" => Some((&SETTINGS_OPERATION_SEQUENCE, &SETTINGS_FRONTEND_ACK)),
        "game" => Some((&GAME_OPERATION_SEQUENCE, &GAME_FRONTEND_ACK)),
        _ => None,
    }
}

fn webview_recovery_pending(label: &str) -> Option<&'static AtomicBool> {
    match label {
        "main" => Some(&MAIN_WEBVIEW_RECOVERY_PENDING),
        "settings" => Some(&SETTINGS_WEBVIEW_RECOVERY_PENDING),
        "game" => Some(&GAME_WEBVIEW_RECOVERY_PENDING),
        _ => None,
    }
}

#[tauri::command]
fn window_shown_ready(app: tauri::AppHandle, label: String, sequence: u64) {
    if let Some((_, ack)) = aux_sequence_pair(&label) {
        ack.store(sequence, Ordering::SeqCst);
        panel_log(&app, "aux-frontend-ack", &format!("label={label}, sequence={sequence}"));
    }
}

#[tauri::command]
fn show_panel(app: tauri::AppHandle) {
    show_main_panel(&app);
}

#[tauri::command]
fn hide_panel(app: tauri::AppHandle) {
    hide_panel_internal(&app);
}

#[tauri::command]
fn set_panel_pinned(state: State<'_, ConfigState>, app: tauri::AppHandle, pinned: bool) -> Result<(), String> {
    let mut cfg = state.config.lock().unwrap();
    cfg.always_on_top = pinned;
    let snapshot = cfg.clone();
    drop(cfg);
    save_config_file(&snapshot)?;
    if let Some(win) = app.get_webview_window("main") { let _ = win.set_always_on_top(pinned); }
    sync_tray_pinned(&app, pinned);
    let _ = app.emit("config-changed", snapshot);
    Ok(())
}

#[tauri::command]
fn get_panel_pinned(state: State<'_, ConfigState>) -> bool {
    state.config.lock().unwrap().always_on_top
}

#[tauri::command]
fn set_panel_lower_center(app: tauri::AppHandle, state: State<'_, ConfigState>, lower_center: bool) -> Result<(), String> {
    let snapshot = {
        let mut cfg = state.config.lock().unwrap();
        cfg.panel_lower_center = lower_center;
        cfg.clone()
    };
    save_config_file(&snapshot)?;
    if let Some(win) = app.get_webview_window("main") { position_main_panel(&win, lower_center); }
    let _ = app.emit("config-changed", snapshot);
    Ok(())
}

// 同步托盘菜单「钉住面板」勾选态
fn sync_tray_pinned(app: &tauri::AppHandle, pinned: bool) {
    let state = app.state::<ConfigState>();
    let guard = state.tray_toggle.lock().unwrap();
    if let Some(item) = guard.as_ref() {
        let _ = item.set_checked(pinned);
    }
}

#[tauri::command]
fn set_window_effect(app: tauri::AppHandle, state: State<'_, ConfigState>, effect: String) -> Result<(), String> {
    const VALID: [&str; 5] = ["default", "acrylic", "vibrancy", "mica", "apple"];
    if !VALID.contains(&effect.as_str()) { return Err(format!("未知的窗口效果: {effect}")); }
    let mut cfg = state.config.lock().unwrap();
    cfg.window_effect = effect;
    let cfg_clone = cfg.clone();
    save_config_file(&cfg_clone)?;
    apply_configured_window_effects(&app, &cfg_clone);
    let _ = app.emit("config-changed", cfg_clone);
    Ok(())
}

#[tauri::command]
fn set_apple_glass_options(app: tauri::AppHandle, state: State<'_, ConfigState>, blur: i32, opacity: i32) -> Result<(), String> {
    let mut cfg = state.config.lock().unwrap();
    cfg.apple_blur = blur.clamp(8, 64);
    cfg.apple_opacity = opacity.clamp(10, 100);
    let snapshot = cfg.clone();
    drop(cfg);
    save_config_file(&snapshot)?;
    // 仅同步前端参数；不重复调用原生材质，避免拖动滑杆时窗口闪烁。
    let _ = app.emit("config-changed", snapshot);
    Ok(())
}

/// Apple 玻璃：后台捕获当前窗口客户区对应的纯净壁纸并烘焙，前端只接收 PNG。
#[cfg(target_os = "windows")]
#[tauri::command]
async fn capture_apple_glass(window: tauri::WebviewWindow, blur: i32) -> Result<Option<String>, String> {
    let hwnd = window.hwnd().map_err(|e| e.to_string())?.0 as isize;
    let blur = blur.clamp(8, 64);
    tauri::async_runtime::spawn_blocking(move || apple_glass::capture_base64(hwnd, blur))
        .await
        .map_err(|e| format!("Apple 玻璃背景任务失败：{e}"))
}

#[cfg(not(target_os = "windows"))]
#[tauri::command]
async fn capture_apple_glass(_window: tauri::WebviewWindow, _blur: i32) -> Result<Option<String>, String> {
    Ok(None)
}

#[tauri::command]
fn get_config_dir(_state: State<'_, ConfigState>) -> String {
    // 返回「当前生效」的配置文件目录（可能来自指针文件指向的自定义目录），
    // 而非启动时的默认目录；否则重启 / 更新后会显示成默认路径，看起来像配置丢失
    let dir = effective_config_path().parent().map(PathBuf::from).unwrap_or_else(default_data_dir);
    display_path(dir.display().to_string())
}

#[tauri::command]
fn get_db_dir(_state: State<'_, ConfigState>) -> String {
    display_path(effective_db_dir().display().to_string())
}

#[tauri::command]
fn set_data_dirs(state: State<'_, ConfigState>, config_dir: Option<String>, db_dir: Option<String>, action: String) -> Result<(), String> {
    let mut cfg = state.config.lock().unwrap();
    let old_db_dir = effective_db_dir();

    if let Some(ref dir) = config_dir {
        if !dir.is_empty() {
            let new_path = PathBuf::from(dir).join("config.json");
            if let Some(parent) = new_path.parent() { fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败：{e}"))?; }
            if action == "move" {
                let old = effective_config_path();
                if old != new_path { let _ = fs::rename(&old, &new_path); }
            }
            if let Some(parent) = pointer_path().parent() { fs::create_dir_all(parent).map_err(|e| format!("创建数据目录失败：{e}"))?; }
            fs::write(pointer_path(), dir).map_err(|e| format!("写入指针文件失败：{e}"))?;
            cfg.config_dir = Some(dir.clone());
        }
    }

    if let Some(ref dir) = db_dir {
        if !dir.is_empty() {
            let new_db_dir = PathBuf::from(dir);
            fs::create_dir_all(&new_db_dir).map_err(|e| format!("创建数据库目录失败：{e}"))?;
            if action == "move" && old_db_dir != new_db_dir {
                let old_db = old_db_dir.join(DB_FILE);
                let new_db = new_db_dir.join(DB_FILE);
                if old_db.exists() { let _ = fs::rename(&old_db, &new_db); }
            }
            cfg.db_dir = Some(dir.clone());
        }
    }

    if action == "reset" {
        cfg.config_dir = None;
        cfg.db_dir = None;
        let _ = fs::remove_file(pointer_path());
    }

    save_config_file(&cfg)?;
    Ok(())
}

// ---------- 面板背景图 ----------
// 源图复制为配置目录下的 suqi-bg-src.<ext>；设置页烘焙（旋转+选区）后的成品
// 存为 suqi-bg.png，主面板直接按 base64 读取应用。换目录时随配置文件一起迁移。

const BG_SRC_STEM: &str = "suqi-bg-src";
const BG_CACHE_NAME: &str = "suqi-bg.png";
const BG_EXTS: &[&str] = &["png", "jpg", "jpeg", "webp", "bmp", "gif"];

/// 背景图存放目录：跟随当前生效的配置文件所在目录
fn bg_dir() -> PathBuf {
    effective_config_path()
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(default_data_dir)
}

/// 目录下已存在的背景源图（按支持的扩展名枚举）
fn bg_src_files(dir: &Path) -> Vec<PathBuf> {
    BG_EXTS
        .iter()
        .map(|e| dir.join(format!("{BG_SRC_STEM}.{e}")))
        .filter(|p| p.exists())
        .collect()
}

#[derive(Serialize)]
struct BgImageData { b64: String, mime: String }

/// 选择背景图：把源图复制进配置目录（换图后旧的烘焙缓存作废）
#[tauri::command]
fn import_background_source(path: String) -> Result<(), String> {
    let src = PathBuf::from(&path);
    if !src.exists() {
        return Err(format!("文件不存在: {path}"));
    }
    let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_lowercase())
        .unwrap_or_default();
    if !BG_EXTS.contains(&ext.as_str()) {
        return Err("仅支持 png / jpg / webp / bmp / gif 图片".into());
    }
    let size = fs::metadata(&src).map_err(|e| e.to_string())?.len();
    if size > 30 * 1024 * 1024 {
        return Err("图片过大（超过 30MB），请换一张".into());
    }
    let dir = bg_dir();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    for f in bg_src_files(&dir) {
        let _ = fs::remove_file(f);
    }
    let _ = fs::remove_file(dir.join(BG_CACHE_NAME));
    fs::copy(&src, dir.join(format!("{BG_SRC_STEM}.{ext}")))
        .map_err(|e| format!("复制图片失败: {e}"))?;
    Ok(())
}

/// 读取背景源图（设置页重新编辑选区/旋转时回显用）
#[tauri::command]
fn read_background_source() -> Option<BgImageData> {
    let f = bg_src_files(&bg_dir()).into_iter().next()?;
    let bytes = fs::read(&f).ok()?;
    let mime = match f
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_lowercase()
        .as_str()
    {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "gif" => "image/gif",
        _ => return None, // bg_src_files 只枚举已知扩展名，兜底防御
    };
    Some(BgImageData { b64: B64.encode(bytes), mime: mime.to_string() })
}

/// 保存设置页烘焙后的成品背景图（base64 PNG）
#[tauri::command]
fn save_background_cache(b64: String) -> Result<(), String> {
    let bytes = B64.decode(b64).map_err(|e| format!("图片数据解码失败: {e}"))?;
    if bytes.len() > 30 * 1024 * 1024 {
        return Err("处理后的图片过大".into());
    }
    let dir = bg_dir();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    fs::write(dir.join(BG_CACHE_NAME), bytes).map_err(|e| format!("写入背景图失败: {e}"))
}

/// 主面板读取烘焙后的背景图
#[tauri::command]
fn get_background_cache() -> Option<String> {
    fs::read(bg_dir().join(BG_CACHE_NAME)).ok().map(|b| B64.encode(b))
}

/// 保存背景图设置（即时落盘 + 广播，与 set_window_effect 同一模式）
#[tauri::command]
fn set_background_config(
    state: State<'_, ConfigState>,
    app: tauri::AppHandle,
    bg: BackgroundConfig,
) -> Result<(), String> {
    let snapshot = {
        let mut cfg = state.config.lock().unwrap();
        cfg.background = bg;
        cfg.clone()
    };
    save_config_file(&snapshot)?;
    apply_configured_window_effects(&app, &snapshot);
    let _ = app.emit("config-changed", snapshot);
    Ok(())
}

/// 清除背景图：删除源图与缓存，并重置背景设置为默认
#[tauri::command]
fn clear_background_image(state: State<'_, ConfigState>, app: tauri::AppHandle) -> Result<(), String> {
    let dir = bg_dir();
    for f in bg_src_files(&dir) {
        let _ = fs::remove_file(f);
    }
    let _ = fs::remove_file(dir.join(BG_CACHE_NAME));
    let snapshot = {
        let mut cfg = state.config.lock().unwrap();
        cfg.background = BackgroundConfig::default();
        cfg.clone()
    };
    save_config_file(&snapshot)?;
    apply_configured_window_effects(&app, &snapshot);
    let _ = app.emit("config-changed", snapshot);
    Ok(())
}

// ---------- 网址信息获取 ----------
// 添加 / 编辑网址启动项时，抓取网页标题、描述、图标回填表单。
// 抓取走与更新一致的代理（自定义优先，系统回退）；单字段失败不报错，整体失败才返回 Err。

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UrlMeta {
    title: Option<String>,
    description: Option<String>,
    icon_path: Option<String>,
}

/// 抓取网址的标题 / 描述 / 图标
#[tauri::command]
async fn fetch_url_meta(url: String) -> Result<UrlMeta, String> {
    let url = normalize_url(&url)?;
    tauri::async_runtime::spawn_blocking(move || fetch_url_meta_inner(&url))
        .await
        .map_err(|e| e.to_string())?
}

/// 网页抓取专用 UA（部分站点对非浏览器 UA 直接拒绝）
const WEB_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";

fn fetch_url_meta_inner(url: &str) -> Result<UrlMeta, String> {
    // 抓取是短请求，加整体超时避免慢站点卡住界面；更新下载通道不加（大文件慢速会被掐断）
    let agent = proxy_agent_builder()
        .timeout_connect(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(15))
        .build();
    let resp = agent
        .get(url)
        .set("User-Agent", WEB_UA)
        .set("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
        .call()
        .map_err(|e| format!("请求失败：{e}"))?;
    let content_type = resp.header("content-type").map(|v| v.to_string());
    let mut bytes = Vec::new();
    resp.into_reader()
        .take(2 * 1024 * 1024)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    let html = decode_web_html(&bytes, content_type.as_deref());
    // <title> 是浏览器标签页显示的站点名，最权威；og:title 是社交分享卡片标题，
    // 部分站点会放动态内容（如 Bing 首页的每日图片标题），只作回退
    let title = extract_title(&html)
        .or_else(|| extract_meta_content(&html, "property", "og:title"))
        .and_then(|t| sanitize_fetched_name(&t));
    let description = extract_meta_content(&html, "name", "description")
        .or_else(|| extract_meta_content(&html, "property", "og:description"))
        .map(|d| truncate_chars(&d, 200));
    let icon_path = extract_icon_href(&html)
        .and_then(|href| resolve_url(url, &href))
        .or_else(|| resolve_url(url, "/favicon.ico"))
        .and_then(|icon_url| download_web_icon(&icon_url, url));
    Ok(UrlMeta { title, description, icon_path })
}

/// 解码网页 HTML：优先按 HTTP content-type 声明的 charset，其次嗅探页面头部的
/// <meta charset> 声明，默认 UTF-8。GBK 编码站点（如 Discuz 论坛）按 UTF-8 解会
/// 全是乱码，必须按声明解码
fn decode_web_html(bytes: &[u8], content_type: Option<&str>) -> String {
    let label = content_type.and_then(charset_from_content_type).or_else(|| sniff_meta_charset(bytes));
    if let Some(encoding) = label.as_deref().and_then(|v| encoding_rs::Encoding::for_label(v.as_bytes())) {
        let (text, _, _) = encoding.decode(bytes);
        return text.into_owned();
    }
    String::from_utf8_lossy(bytes).into_owned()
}

/// 从 content-type（如 "text/html; charset=gbk"）提取 charset 标签
fn charset_from_content_type(value: &str) -> Option<String> {
    for part in value.split(';') {
        let part = part.trim();
        if part.len() > 8 && part[..8].eq_ignore_ascii_case("charset=") {
            let label = part[8..].trim().trim_matches(|c| c == '"' || c == '\'');
            if !label.is_empty() { return Some(label.to_string()); }
        }
    }
    None
}

/// 嗅探 HTML 头部的 charset 声明（<meta charset="gbk"> 或 content-type meta 里的
/// charset=...），只看前 4KB，与浏览器行为一致
fn sniff_meta_charset(bytes: &[u8]) -> Option<String> {
    let head = &bytes[..bytes.len().min(4096)];
    let start = find_ci(head, b"charset", 0)?;
    let mut i = start + 7;
    while i < head.len() && (head[i].is_ascii_whitespace() || head[i] == b'=') { i += 1; }
    if i >= head.len() { return None; }
    let (quote, value_start) = if head[i] == b'"' || head[i] == b'\'' { (head[i], i + 1) } else { (b' ', i) };
    let mut j = value_start;
    while j < head.len() && head[j] != quote && !head[j].is_ascii_whitespace() && head[j] != b'>' && head[j] != b';' { j += 1; }
    let label = std::str::from_utf8(&head[value_start..j]).ok()?.trim();
    if label.is_empty() { None } else { Some(label.to_string()) }
}

/// 字节级大小写不敏感查找（ASCII 折叠），返回匹配起点。标签定界符都是 ASCII，
/// 返回的偏移落在 ASCII 边界上，用于切片原字符串是安全的
fn find_ci(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() { return None; }
    let last = haystack.len() - needle.len();
    let mut i = from;
    while i <= last {
        if haystack[i..i + needle.len()].eq_ignore_ascii_case(needle) { return Some(i); }
        i += 1;
    }
    None
}

/// 提取 <title> 标签文本（实体已解码）
fn extract_title(html: &str) -> Option<String> {
    let bytes = html.as_bytes();
    let start = find_ci(bytes, b"<title", 0)?;
    let open_end = find_ci(bytes, b">", start)? + 1;
    let end = find_ci(bytes, b"</title", open_end)?;
    let raw = html.get(open_end..end)?.trim();
    if raw.is_empty() { None } else { Some(decode_entities(raw)) }
}

/// 解析 HTML 标签属性：键统一小写，值支持双引号 / 单引号 / 无引号，实体已解码
fn parse_attrs(tag: &str) -> Vec<(String, String)> {
    let bytes = tag.as_bytes();
    let mut attrs = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') { i += 1; }
        let key_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' && bytes[i] != b'/' { i += 1; }
        if i == key_start { break; }
        let key = tag[key_start..i].to_ascii_lowercase();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() { i += 1; }
        if i >= bytes.len() || bytes[i] != b'=' {
            attrs.push((key, String::new()));
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() { i += 1; }
        if i >= bytes.len() {
            attrs.push((key, String::new()));
            break;
        }
        let value = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            let value_start = i + 1;
            let mut j = value_start;
            while j < bytes.len() && bytes[j] != quote { j += 1; }
            let v = tag[value_start..j].to_string();
            i = (j + 1).min(bytes.len());
            v
        } else {
            let value_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() { i += 1; }
            tag[value_start..i].to_string()
        };
        attrs.push((key, decode_entities(&value)));
    }
    attrs
}

/// 在 <meta> 标签中找 property / name 等于指定值（大小写不敏感）的 content
fn extract_meta_content(html: &str, key: &str, name: &str) -> Option<String> {
    let bytes = html.as_bytes();
    let mut from = 0;
    while let Some(start) = find_ci(bytes, b"<meta", from) {
        let end = find_ci(bytes, b">", start)? + 1;
        let attrs = parse_attrs(html.get(start..end)?);
        let matched = attrs.iter().any(|(k, v)| k == key && v.eq_ignore_ascii_case(name));
        if matched {
            if let Some((_, content)) = attrs.iter().find(|(k, _)| k == "content") {
                let content = collapse_whitespace(content);
                if !content.is_empty() { return Some(content); }
            }
        }
        from = end;
    }
    None
}

/// 从 <link> 标签找网站图标：apple-touch-icon 优先，其次普通 icon；跳过 mask-icon（SVG 单色蒙版不适合做列表图标）
fn extract_icon_href(html: &str) -> Option<String> {
    let bytes = html.as_bytes();
    let mut from = 0;
    let mut fallback: Option<String> = None;
    while let Some(start) = find_ci(bytes, b"<link", from) {
        let end = find_ci(bytes, b">", start)? + 1;
        let attrs = parse_attrs(html.get(start..end)?);
        let rel = attrs.iter().find(|(k, _)| k == "rel").map(|(_, v)| v.to_ascii_lowercase()).unwrap_or_default();
        let href = attrs.iter().find(|(k, _)| k == "href").map(|(_, v)| v.clone());
        if let Some(href) = href.filter(|h| !h.is_empty()) {
            if rel.contains("apple-touch-icon") { return Some(href); }
            if rel.contains("icon") && !rel.contains("mask-icon") && fallback.is_none() { fallback = Some(href); }
        }
        from = end;
    }
    fallback
}

/// 把 href 解析为绝对 URL：绝对 URL 原样；// 开头补协议；/ 开头拼站点根；其余按页面所在目录解析
fn resolve_url(base: &str, href: &str) -> Option<String> {
    let href = href.trim();
    if href.is_empty() || href.starts_with("data:") || href.starts_with("javascript:") { return None; }
    if href.starts_with("http://") || href.starts_with("https://") { return Some(href.to_string()); }
    let (scheme, rest) = base.split_once("://")?;
    let host = rest.split('/').next().filter(|h| !h.is_empty())?;
    if let Some(path) = href.strip_prefix("//") { return Some(format!("{scheme}://{path}")); }
    if href.starts_with('/') { return Some(format!("{scheme}://{host}{href}")); }
    match rest.rfind('/') {
        Some(pos) => Some(format!("{scheme}://{}{href}", &rest[..=pos])),
        None => Some(format!("{scheme}://{host}/{href}")),
    }
}

/// 解码常见 HTML 实体：命名实体 + &#NNN; / &#xNN; 数字实体
fn decode_entities(value: &str) -> String {
    if !value.contains('&') { return value.to_string(); }
    let mut result = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(pos) = rest.find('&') {
        result.push_str(&rest[..pos]);
        let after = &rest[pos..];
        match after.find(';') {
            Some(end) if end <= 12 => {
                let entity = &after[1..end];
                let decoded = match entity {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    "nbsp" => Some(' '),
                    _ => decode_numeric_entity(entity),
                };
                match decoded {
                    Some(c) => { result.push(c); rest = &after[end + 1..]; }
                    None => { result.push('&'); rest = &after[1..]; }
                }
            }
            _ => { result.push('&'); rest = &after[1..]; }
        }
    }
    result.push_str(rest);
    result
}

fn decode_numeric_entity(entity: &str) -> Option<char> {
    let digits = entity.strip_prefix('#')?;
    let code = match digits.strip_prefix('x').or_else(|| digits.strip_prefix('X')) {
        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
        None => digits.parse::<u32>().ok()?,
    };
    char::from_u32(code)
}

/// 抓回的标题按名称白名单（同 valid_name）清洗：非法字符替换为空格、收敛空白、截 50 字，
/// 否则含 / ：等字符的标题会在保存时被 check_name 拒绝
fn sanitize_fetched_name(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || ('\u{4e00}'..='\u{9fff}').contains(&c) || matches!(c, ' ' | '-' | '_' | '－' | '—' | '(' | ')' | '（' | '）' | '.' | '·') { c } else { ' ' }
        })
        .collect();
    let collapsed = collapse_whitespace(&cleaned);
    let truncated = truncate_chars(&collapsed, 50);
    if truncated.is_empty() { None } else { Some(truncated) }
}

fn collapse_whitespace(value: &str) -> String { value.split_whitespace().collect::<Vec<_>>().join(" ") }

fn truncate_chars(value: &str, max: usize) -> String { value.chars().take(max).collect() }

/// 下载网站图标到 favicons 缓存目录（按页面 URL 哈希命名），ICO 转成 PNG 后返回路径
fn download_web_icon(icon_url: &str, page_url: &str) -> Option<String> {
    let agent = proxy_agent_builder()
        .timeout_connect(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(10))
        .build();
    let resp = agent.get(icon_url).set("User-Agent", WEB_UA).call().ok()?;
    let mut bytes = Vec::new();
    resp.into_reader().take(2 * 1024 * 1024).read_to_end(&mut bytes).ok()?;
    if bytes.is_empty() { return None; }
    let ext = detect_web_icon_kind(&bytes, icon_url)?;
    let dir = default_data_dir().join("favicons");
    fs::create_dir_all(&dir).ok()?;
    let hash = hex::encode(Sha256::digest(page_url.as_bytes()));
    let file = dir.join(format!("{hash}.{ext}"));
    fs::write(&file, &bytes).ok()?;
    if ext == "ico" {
        // ICO 直接给 <img> 渲染兼容性差，转成 PNG；转不了就不要图标
        let png = file.with_extension("png");
        if web_ico_to_png(&file, &png) {
            let _ = fs::remove_file(&file);
            return Some(display_path(png.display().to_string()));
        }
        let _ = fs::remove_file(&file);
        return None;
    }
    Some(display_path(file.display().to_string()))
}

/// 按魔数嗅探图标格式（不认再按 URL 扩展名），返回文件扩展名
fn detect_web_icon_kind(bytes: &[u8], url: &str) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") { return Some("png"); }
    if bytes.starts_with(b"\x00\x00\x01\x00") { return Some("ico"); }
    if bytes.starts_with(b"\xff\xd8\xff") { return Some("jpg"); }
    if bytes.starts_with(b"GIF8") { return Some("gif"); }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" { return Some("webp"); }
    // SVG 是文本：去掉 BOM / 空白后看根标签
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]);
    let head = head.trim_start_matches('\u{feff}').trim_start();
    if head.starts_with("<svg") || (head.starts_with("<?xml") && head.contains("<svg")) { return Some("svg"); }
    let ext = url.split(['?', '#']).next()?.rsplit('.').next()?;
    match ext.to_ascii_lowercase().as_str() {
        "png" => Some("png"),
        "ico" => Some("ico"),
        "jpg" | "jpeg" => Some("jpg"),
        "gif" => Some("gif"),
        "webp" => Some("webp"),
        "svg" => Some("svg"),
        _ => None,
    }
}

/// Windows：用 PowerShell System.Drawing 把 ICO 转成 PNG
#[cfg(windows)]
fn web_ico_to_png(source: &Path, output: &Path) -> bool {
    let script = format!(
        "Add-Type -AssemblyName System.Drawing; try {{ $icon = New-Object System.Drawing.Icon({}); $bmp = $icon.ToBitmap(); $bmp.Save({}, [System.Drawing.Imaging.ImageFormat]::Png); $bmp.Dispose(); $icon.Dispose() }} catch {{}}",
        ps_quote(source.display().to_string()),
        ps_quote(output.display().to_string())
    );
    let mut command = Command::new("powershell");
    command.args(["-NoProfile", "-Command", &script]);
    hide_console(&mut command);
    let _ = command.output();
    output.exists()
}

/// macOS：sips 可直接把 ICO 转成 PNG
#[cfg(target_os = "macos")]
fn web_ico_to_png(source: &Path, output: &Path) -> bool {
    icns_to_png(source, output)
}

#[cfg(not(any(windows, target_os = "macos")))]
fn web_ico_to_png(_source: &Path, _output: &Path) -> bool { false }

// ---------- 应用内更新 ----------
// NSIS 安装版：把安装包流式下载到系统「下载」目录，校验 SHA-256 后由用户确认运行安装程序
// （NSIS 会装回注册表记录的原目录）。
// 绿色便携版：单文件 exe，配置/数据库都在 exe 同目录，不能装到别处——下载便携版 exe 到
// 本目录 → 校验 SHA-256 → 退出后由辅助进程替换旧 exe 并重启。

/// 判断当前是安装版还是便携版：注册表存在 NSIS 卸载项即为安装版
#[tauri::command]
fn update_install_kind() -> String {
    #[cfg(target_family = "windows")]
    {
        use winreg::enums::*;
        use winreg::RegKey;
        // NSIS 卸载项以产品名 / 应用标识符命名，逐个探测
        for hive in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
            for key in ["速启", "suqi", "com.suqi.launcher"] {
                let path =
                    format!("Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{key}");
                if RegKey::predef(hive).open_subkey(&path).is_ok() {
                    return "installed".to_string();
                }
            }
        }
        "portable".to_string()
    }
    #[cfg(not(target_family = "windows"))]
    "installed".to_string()
}

/// 计算便携版 exe 的下载目标路径：默认 exe 同目录的 suqi_new.exe（等待替换）；
/// 指定目录时为该目录下的 suqi.exe（用户选择「下载到其他目录」）
#[tauri::command]
fn portable_update_begin(target_dir: Option<String>) -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe_dir = exe.parent().ok_or("无法确定程序目录")?.to_path_buf();
    let (dir, name) = match target_dir.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(d) => (PathBuf::from(d), "suqi.exe"),
        None => (exe_dir, "suqi_new.exe"),
    };
    fs::create_dir_all(&dir).map_err(|e| format!("无法写入目录 {}：{e}", dir.display()))?;
    let path = dir.join(name);
    if path.exists() {
        let _ = fs::remove_file(&path);
    }
    Ok(path.to_string_lossy().to_string())
}

/// 读取 Windows 系统代理设置（注册表），返回 http://host:port 形式的代理 URL；未开启或不可用时返回 None
#[cfg(windows)]
fn windows_system_proxy() -> Option<String> {
    use winreg::enums::*;
    use winreg::RegKey;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER).open_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings").ok()?;
    let enable: u32 = hkcu.get_value("ProxyEnable").unwrap_or(0);
    let server: String = hkcu.get_value("ProxyServer").unwrap_or_default();
    if enable == 0 || server.is_empty() { return None; }
    // ProxyServer 格式可能是 "http=host:port;https=host:port" 或 "host:port"
    let server = if server.contains('=') {
        let pick = |proto: &str| server.split(';').find_map(|entry| {
            let mut kv = entry.splitn(2, '=');
            match (kv.next().map(str::trim), kv.next()) {
                (Some(k), Some(v)) if k == proto => Some(v.trim().to_string()),
                _ => None,
            }
        });
        pick("https").or_else(|| pick("http"))
    } else {
        Some(server.trim().to_string())
    };
    server.filter(|s| !s.is_empty()).map(|s| format!("http://{s}"))
}

/// 归一化代理地址：允许只填 host:port（自动补 http:// 前缀）；空串返回 None
fn normalize_proxy_url(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() { return None; }
    Some(if raw.contains("://") { raw.to_string() } else { format!("http://{raw}") })
}

/// 进程环境变量里已配置的代理（用户手动设置，或启动时按系统代理注入的）
fn env_proxy() -> Option<String> {
    for key in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
        if let Ok(value) = std::env::var(key) {
            if let Some(url) = normalize_proxy_url(&value) { return Some(url); }
        }
    }
    None
}

/// 自定义代理（设置页「网络代理」选自定义且填了地址时生效）
fn custom_proxy(config: &AppConfig) -> Option<String> {
    if config.proxy_mode == "custom" { normalize_proxy_url(&config.proxy_url) } else { None }
}

/// 解析当前生效的代理：自定义代理优先，其次环境变量，最后 Windows 系统代理；都没有则 None（直连）
fn resolve_proxy(config: &AppConfig) -> Option<String> {
    custom_proxy(config).or_else(env_proxy).or_else(|| {
        #[cfg(windows)]
        { windows_system_proxy() }
        #[cfg(not(windows))]
        { None }
    })
}

/// 环境变量代理是否由本进程注入：切回「跟随系统」时要清掉之前注入的自定义代理，
/// 避免它继续被当作环境变量代理生效；用户在进程外手动配置的变量不动
static PROXY_ENV_INJECTED: AtomicBool = AtomicBool::new(false);

/// 把生效代理写入进程环境变量：updater 插件（reqwest）与 ureq 都会读取 HTTPS_PROXY / HTTP_PROXY，
/// 统一在启动和保存配置时注入——自定义代理优先；跟随系统时系统开了代理就走代理，没开就是直连
fn apply_proxy_env(config: &AppConfig) {
    if let Some(url) = custom_proxy(config) {
        std::env::set_var("HTTPS_PROXY", &url);
        std::env::set_var("HTTP_PROXY", &url);
        PROXY_ENV_INJECTED.store(true, Ordering::SeqCst);
        return;
    }
    if PROXY_ENV_INJECTED.swap(false, Ordering::SeqCst) {
        std::env::remove_var("HTTPS_PROXY");
        std::env::remove_var("HTTP_PROXY");
    }
    if env_proxy().is_none() {
        #[cfg(windows)]
        if let Some(url) = windows_system_proxy() {
            std::env::set_var("HTTPS_PROXY", &url);
            std::env::set_var("HTTP_PROXY", &url);
        }
    }
}

/// 构建 ureq AgentBuilder 并按当前配置设置代理（自定义优先，环境变量 / 系统代理回退）
fn proxy_agent_builder() -> ureq::AgentBuilder {
    let builder = ureq::AgentBuilder::new();
    match resolve_proxy(&load_config()).and_then(|url| ureq::Proxy::new(&url).ok()) {
        Some(proxy) => builder.proxy(proxy),
        None => builder,
    }
}

/// 构建 ureq Agent：自定义代理 / 环境变量 / 系统代理，都没有则直连
fn ureq_agent() -> ureq::Agent { proxy_agent_builder().build() }

/// 带代理回退的 GET：先用代理，连接类错误时自动降级直连
fn ureq_get_with_fallback(url: &str) -> Result<ureq::Response, Box<ureq::Error>> {
    let agent = ureq_agent();
    let resp = agent.get(url).call();
    match resp {
        Ok(r) => Ok(r),
        Err(ureq::Error::Transport(t)) => {
            // 代理连接失败/超时，回退直连
            eprintln!("代理连接失败，回退直连：{t}");
            ureq::AgentBuilder::new().build().get(url).call().map_err(Box::new)
        }
        Err(e) => Err(Box::new(e)),
    }
}

/// 流式下载更新包到指定路径，进度通过 portable-update-progress 事件回传
#[tauri::command]
async fn portable_update_download(
    app: tauri::AppHandle,
    url: String,
    path: String,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let resp = ureq_get_with_fallback(&url).map_err(|e| format!("下载失败：{e}"))?;
        let total: u64 = resp
            .header("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut reader = resp.into_reader();
        let mut file = fs::File::create(&path).map_err(|e| format!("无法创建文件 {path}：{e}"))?;
        let mut buf = [0u8; 65536];
        let mut sent: u64 = 0;
        loop {
            let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            sent += n as u64;
            let _ = app.emit(
                "portable-update-progress",
                serde_json::json!({ "sent": sent, "total": total }),
            );
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 拉取文本资源（用于读取 Release 的 sha256sums 校验文件）
#[tauri::command]
async fn http_get_text(url: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        ureq_get_with_fallback(&url)
            .map_err(|e| format!("请求失败：{e}"))?
            .into_string()
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// 校验下载文件的 SHA-256（与 Release 的 sha256sums 比对，防止下载损坏/被篡改）
#[tauri::command]
fn portable_update_verify(path: String, expected_sha256: String) -> Result<bool, String> {
    let data = fs::read(&path).map_err(|e| format!("读取文件失败：{e}"))?;
    let hash = hex::encode(Sha256::digest(&data));
    Ok(hash.eq_ignore_ascii_case(expected_sha256.trim()))
}

/// 退出本进程，由辅助进程等待退出后替换 exe 并重启新版。
/// 辅助进程 = 自身 exe 拷到 %TEMP% 的副本：GUI 子系统天然无控制台窗口。
#[tauri::command]
fn portable_update_apply(app: tauri::AppHandle, new_path: String) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let helper = std::env::temp_dir().join("suqi-updater.exe");
    fs::copy(&exe, &helper).map_err(|e| format!("创建更新辅助程序失败：{e}"))?;
    let mut cmd = Command::new(&helper);
    cmd.arg("--apply-update").arg(&new_path).arg(&exe);
    if let Some(dir) = exe.parent() {
        cmd.current_dir(dir);
    }
    hide_console(&mut cmd);
    cmd.spawn().map_err(|e| format!("启动更新辅助程序失败：{e}"))?;
    app.exit(0);
    Ok(())
}

/// 便携版更新辅助进程入口：等旧进程退出（exe 文件锁释放）后用新 exe 覆盖旧 exe，再启动新版。
/// 运行在 %TEMP% 的副本上，与替换的源/目标路径都不冲突。
#[cfg(windows)]
fn apply_update_helper(new_path: &str, old_path: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    loop {
        match fs::rename(new_path, old_path) {
            Ok(_) => break,
            // 旧进程尚未退出时目标 exe 被占用，rename 失败，稍候重试
            Err(_) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(400))
            }
            // 超时放弃：新 exe 保留在原位，用户可手动替换
            Err(_) => return,
        }
    }
    let mut cmd = Command::new(old_path);
    if let Some(dir) = Path::new(old_path).parent() {
        cmd.current_dir(dir);
    }
    hide_console(&mut cmd);
    let _ = cmd.spawn();
}

/// 安装包的下载目标路径：系统「下载」目录下的安装包文件
#[tauri::command]
fn installer_update_path(filename: String) -> Result<String, String> {
    let dir = dirs::download_dir().ok_or("找不到系统下载目录")?;
    let path = dir.join(filename);
    if path.exists() {
        let _ = fs::remove_file(&path);
    }
    Ok(path.to_string_lossy().to_string())
}

/// 运行下载好的 NSIS 安装包并退出本程序（安装程序装回原目录后会重启新版）
#[tauri::command]
fn installer_update_run(app: tauri::AppHandle, path: String) -> Result<(), String> {
    // 无窗口启动安装程序，避免安装过程闪现控制台黑窗
    let mut cmd = Command::new(&path);
    hide_console(&mut cmd);
    cmd.spawn().map_err(|e| format!("启动安装程序失败：{e}"))?;
    app.exit(0);
    Ok(())
}

/// 在系统文件管理器中定位文件（Windows 选中文件；macOS 访达中显示）；传入目录时直接打开该目录
#[tauri::command]
fn reveal_path(path: String) -> Result<(), String> {
    let p = PathBuf::from(&path);
    if !p.exists() {
        return Err("文件不存在（可能已被移动或删除）".to_string());
    }
    if p.is_dir() {
        // 目录：直接打开该目录
        #[cfg(target_family = "windows")]
        {
            Command::new("explorer").arg(&path).spawn().map_err(|e| e.to_string())?;
            return Ok(());
        }
        #[cfg(target_os = "macos")]
        {
            Command::new("open").arg(&path).spawn().map_err(|e| e.to_string())?;
            return Ok(());
        }
        #[allow(unreachable_code)]
        return Err("当前平台不支持".to_string());
    }
    // 文件：走 opener 插件（Windows 内部用 SHOpenFolderAndSelectItems 选中文件）。
    // 之前的 explorer /select,路径 写法对含空格的路径解析失败，会退回打开「文档」
    tauri_plugin_opener::reveal_item_in_dir(&p).map_err(|e| e.to_string())
}

// ---------- 窗口控制 ----------

#[cfg(target_os = "windows")]
fn recover_unresponsive_aux_window(app: &tauri::AppHandle, label: &str, sequence: u64) {
    let Some(pending) = webview_recovery_pending(label) else { return };
    if pending.swap(true, Ordering::SeqCst) {
        panel_log(app, "aux-webview-recreate-skipped", &format!("label={label}, sequence={sequence}, reason=already-pending"));
        return;
    }
    let Some(win) = app.get_webview_window(label) else {
        pending.store(false, Ordering::SeqCst);
        return;
    };
    let was_visible = win.is_visible().unwrap_or(false);
    let size = win.inner_size().unwrap_or_else(|_| if label == "game" {
        tauri::PhysicalSize::new(1060, 720)
    } else {
        tauri::PhysicalSize::new(720, 560)
    });
    let position = win.outer_position().ok();
    panel_log(app, "aux-webview-recreate-destroy", &format!("label={label}, sequence={sequence}, was_visible={was_visible}"));
    if let Err(error) = win.destroy() {
        panel_log(app, "aux-webview-recreate-destroy-failed", &format!("label={label}, error={error}"));
        pending.store(false, Ordering::SeqCst);
        app.restart();
    }

    let handle = app.clone();
    let label = label.to_string();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(100));
        let (effect, dark) = {
            let state = handle.state::<ConfigState>();
            let config = state.config.lock().unwrap();
            (config.window_effect.clone(), config.theme != "light")
        };
        let (url, title, min_width, min_height) = if label == "game" {
            ("game.html", "速启台球", 860.0, 600.0)
        } else {
            ("settings.html", "速启设置", 480.0, 400.0)
        };
        let builder = tauri::WebviewWindowBuilder::new(
            &handle, label.clone(), tauri::WebviewUrl::App(url.into()),
        )
        .title(title)
        .min_inner_size(min_width, min_height)
        .resizable(true)
        .visible(false);
        match builder.build() {
            Ok(win) => {
                let _ = win.set_size(size);
                if let Some(position) = position { let _ = win.set_position(position); }
                apply_window_effect(&win, &effect, dark);
                attach_aux_window_handlers(&win);
                let result = if was_visible {
                    let result = win.show();
                    let _ = win.set_focus();
                    result
                } else {
                    Ok(())
                };
                panel_log(&handle, "aux-webview-recreate-complete", &format!("label={label}, sequence={sequence}, visible={was_visible}, result={result:?}"));
                pending.store(false, Ordering::SeqCst);
            }
            Err(error) => {
                panel_log(&handle, "aux-webview-recreate-failed", &format!("label={label}, error={error}"));
                pending.store(false, Ordering::SeqCst);
                handle.restart();
            }
        }
    });
}

#[cfg(not(target_os = "windows"))]
fn recover_unresponsive_aux_window(app: &tauri::AppHandle, label: &str, sequence: u64) {
    if let Some(win) = app.get_webview_window(label) {
        panel_log(app, "aux-frontend-unresponsive-reload", &format!("label={label}, sequence={sequence}"));
        let url = if cfg!(dev) {
            format!("http://localhost:1420/{label}.html")
        } else {
            format!("http://tauri.localhost/{label}.html")
        };
        if let Ok(url) = url.parse() { let _ = win.navigate(url); }
    }
}

fn show_aux_window(app: &tauri::AppHandle, label: &str) -> Result<(), String> {
    let Some(win) = app.get_webview_window(label) else { return Ok(()) };
    if win.is_visible().unwrap_or(false) { let _ = win.set_focus(); return Ok(()); }
    let Some((operation, ack)) = aux_sequence_pair(label) else { return Ok(()) };
    let sequence = operation.fetch_add(1, Ordering::SeqCst) + 1;
    let event = format!("{label}-shown");
    let _ = app.emit(&event, serde_json::json!({ "sequence": sequence }));
    let _ = win.show();
    let _ = win.set_focus();
    panel_log(app, "aux-backend-show", &format!("label={label}, sequence={sequence}"));

    let handle = app.clone();
    let label = label.to_string();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        if operation.load(Ordering::SeqCst) != sequence || ack.load(Ordering::SeqCst) == sequence { return; }
        let Some(win) = handle.get_webview_window(&label) else { return };
        if !win.is_visible().unwrap_or(false) { return; }
        panel_log(&handle, "aux-frontend-unresponsive", &format!("label={label}, sequence={sequence}"));
        recover_unresponsive_aux_window(&handle, &label, sequence);
    });
    Ok(())
}

#[tauri::command]
fn open_settings_window(app: tauri::AppHandle) -> Result<(), String> { open_settings_window_internal(&app) }

fn open_settings_window_internal(app: &tauri::AppHandle) -> Result<(), String> {
    show_aux_window(app, "settings")
}

/// 打开台球娱乐窗口：首次点击时才创建，避免常驻的隐藏画布影响其他 WebView。
/// 后续打开复用原窗口并保留当局进度；仅前端卡死时才重建。
/// Windows 的同步命令中创建 WebView 会与主线程相互等待，必须放到异步运行时。
#[tauri::command(async)]
fn open_game_window(app: tauri::AppHandle) -> Result<(), String> {
    if app.get_webview_window("game").is_none() {
        let (effect, dark) = {
            let state = app.state::<ConfigState>();
            let config = state.config.lock().unwrap();
            (config.window_effect.clone(), config.theme != "light")
        };
        let win = tauri::WebviewWindowBuilder::new(
            &app, "game", tauri::WebviewUrl::App("game.html".into()),
        )
        .title("速启台球")
        .inner_size(1060.0, 720.0)
        .min_inner_size(860.0, 600.0)
        .resizable(true)
        .visible(false)
        .build()
        .map_err(|e| format!("创建台球窗口失败: {e}"))?;
        apply_window_effect(&win, &effect, dark);
        attach_aux_window_handlers(&win);
        // 首次页面尚未加载，不能发送需要前端应答的 game-shown，否则会被误判为卡死并立即重建。
        win.show().map_err(|e| format!("显示台球窗口失败: {e}"))?;
        let _ = win.set_focus();
        panel_log(&app, "aux-initial-show", "label=game");
        return Ok(());
    }
    show_aux_window(&app, "game")
}

/// 台球游戏用的启动列表图标：返回已存在的图标文件路径（自定义图标优先，否则取图标缓存），
/// 未解锁时不包含加密分组条目；只读已有文件，不触发图标提取
#[tauri::command]
fn launcher_icons(data: State<'_, AppData>, state: State<'_, ConfigState>) -> Vec<String> {
    let unlocked = data.unlocked.load(Ordering::SeqCst);
    let cache_dir = state.data_dir.join("icons");
    data.store.lock().unwrap().items.iter()
        .filter(|item| unlocked || !encrypted(item))
        .filter_map(|item| {
            item.icon_path.clone().filter(|p| Path::new(p).is_file()).or_else(|| {
                let cached = cache_dir.join(format!("{}.png", item.id));
                cached.is_file().then(|| display_path(cached.display().to_string()))
            })
        })
        .collect()
}

#[tauri::command]
fn set_always_on_top(state: State<'_, ConfigState>, app: tauri::AppHandle, enable: bool) -> Result<(), String> {
    set_panel_pinned(state, app, enable)
}

// ---------- 托盘 / 快捷键 / 自启 ----------

fn parse_hotkey(s: &str) -> Option<Shortcut> {
    let mut mods = Modifiers::empty();
    let mut code: Option<Code> = None;
    for part in s.split('+') {
        match part.trim().to_lowercase().as_str() {
            "ctrl" | "control" => mods |= Modifiers::CONTROL,
            "shift" => mods |= Modifiers::SHIFT,
            "alt" => mods |= Modifiers::ALT,
            "win" | "super" | "meta" | "cmd" => mods |= Modifiers::SUPER,
            other => code = code_from_name(other),
        }
    }
    code.map(|c| Shortcut::new(Some(mods), c))
}

fn code_from_name(name: &str) -> Option<Code> {
    let upper = name.to_uppercase();
    Some(match upper.as_str() {
        "`" | "~" | "BACKQUOTE" => Code::Backquote,
        "SPACE" => Code::Space,
        "ESCAPE" => Code::Escape,
        "ENTER" | "RETURN" => Code::Enter,
        "TAB" => Code::Tab,
        "UP" => Code::ArrowUp, "DOWN" => Code::ArrowDown, "LEFT" => Code::ArrowLeft, "RIGHT" => Code::ArrowRight,
        "A" => Code::KeyA, "B" => Code::KeyB, "C" => Code::KeyC, "D" => Code::KeyD,
        "E" => Code::KeyE, "F" => Code::KeyF, "G" => Code::KeyG, "H" => Code::KeyH,
        "I" => Code::KeyI, "J" => Code::KeyJ, "K" => Code::KeyK, "L" => Code::KeyL,
        "M" => Code::KeyM, "N" => Code::KeyN, "O" => Code::KeyO, "P" => Code::KeyP,
        "Q" => Code::KeyQ, "R" => Code::KeyR, "S" => Code::KeyS, "T" => Code::KeyT,
        "U" => Code::KeyU, "V" => Code::KeyV, "W" => Code::KeyW, "X" => Code::KeyX,
        "Y" => Code::KeyY, "Z" => Code::KeyZ,
        "0" => Code::Digit0, "1" => Code::Digit1, "2" => Code::Digit2, "3" => Code::Digit3,
        "4" => Code::Digit4, "5" => Code::Digit5, "6" => Code::Digit6, "7" => Code::Digit7,
        "8" => Code::Digit8, "9" => Code::Digit9,
        "F1" => Code::F1, "F2" => Code::F2, "F3" => Code::F3, "F4" => Code::F4,
        "F5" => Code::F5, "F6" => Code::F6, "F7" => Code::F7, "F8" => Code::F8,
        "F9" => Code::F9, "F10" => Code::F10, "F11" => Code::F11, "F12" => Code::F12,
        _ => return None,
    })
}

fn register_hotkey(app: &tauri::AppHandle, hotkey: &str) -> Result<(), String> {
    let gs = app.global_shortcut();
    let _ = gs.unregister_all();
    let sc = parse_hotkey(hotkey).ok_or_else(|| format!("无法识别的快捷键: {hotkey}"))?;
    gs.register(sc).map_err(|e| format!("注册快捷键失败: {e}"))
}

fn apply_autostart(app: &tauri::AppHandle, enable: bool) {
    let mgr = app.autolaunch();
    let enabled = mgr.is_enabled().unwrap_or(false);
    if enable && !enabled { let _ = mgr.enable(); } else if !enable && enabled { let _ = mgr.disable(); }
}

/// 面板隐藏时按配置上锁：encrypt_unlock_mode == "always" 时每次隐藏面板都要求重新输入密码
fn lock_encrypted_if_needed(app: &tauri::AppHandle) {
    let mode = app.state::<ConfigState>().config.lock().unwrap().encrypt_unlock_mode.clone();
    if mode == "always" {
        if let Some(data) = app.try_state::<AppData>() {
            data.unlocked.store(false, Ordering::SeqCst);
        }
    }
}

/// COM 回调返回后立即在工作线程串行重建所有关联窗口，避免回调内销毁 WebView2 造成重入，
/// 也避免主面板与辅助窗口同时创建 WebView2 时相互等待。
#[cfg(target_os = "windows")]
fn schedule_webview_process_recovery(app: &tauri::AppHandle, source_label: &str) {
    if WEBVIEW_PROCESS_RECOVERY_PENDING.swap(true, Ordering::SeqCst) {
        panel_log(app, "webview-process-recovery-coalesced", &format!("source={source_label}"));
        return;
    }
    let handle = app.clone();
    let source_label = source_label.to_string();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(200));
        panel_log(&handle, "webview-process-recovery-scheduled", &format!("source={source_label}"));
        if handle.get_webview_window("main").is_some() {
            let sequence = PANEL_OPERATION_SEQUENCE.fetch_add(1, Ordering::SeqCst) + 1;
            recover_unresponsive_panel(&handle, sequence);
            while MAIN_WEBVIEW_RECOVERY_PENDING.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        for label in ["settings", "game"] {
            if handle.get_webview_window(label).is_none() { continue; }
            let Some((operation, _)) = aux_sequence_pair(label) else { continue };
            let sequence = operation.fetch_add(1, Ordering::SeqCst) + 1;
            recover_unresponsive_aux_window(&handle, label, sequence);
            while webview_recovery_pending(label).is_some_and(|pending| pending.load(Ordering::SeqCst)) {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        WEBVIEW_PROCESS_RECOVERY_PENDING.store(false, Ordering::SeqCst);
        panel_log(&handle, "webview-process-recovery-queue-complete", &format!("source={source_label}"));
    });
}

/// 记录 WebView2 进程组的真实失败原因。浏览器进程退出会使同一环境的所有控制器失效，
/// 仅重载页面或切换 IsVisible 无法恢复，必须销毁并重建关联 WebView。
#[cfg(target_os = "windows")]
fn attach_webview2_process_diagnostics(win: &tauri::WebviewWindow) {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2ProcessFailedEventArgs2;
    use webview2_com::ProcessFailedEventHandler;
    use windows::core::Interface;

    let app = win.app_handle().clone();
    let label = win.label().to_string();
    let callback_app = app.clone();
    let callback_label = label.clone();
    let handler_app = app.clone();
    let result = win.with_webview(move |webview| {
        unsafe {
            match webview.controller().CoreWebView2() {
                Ok(core) => {
                    let handler = ProcessFailedEventHandler::create(Box::new(move |_sender, args| {
                        let mut browser_process_exited = false;
                        let detail = if let Some(args) = args {
                            let mut kind = Default::default();
                            let kind_result = args.ProcessFailedKind(&mut kind);
                            browser_process_exited = kind_result.is_ok() && kind.0 == 0;
                            let mut reason = None;
                            let mut exit_code = None;
                            if let Ok(args2) = args.cast::<ICoreWebView2ProcessFailedEventArgs2>() {
                                let mut value = Default::default();
                                if args2.Reason(&mut value).is_ok() { reason = Some(value); }
                                let mut value = 0;
                                if args2.ExitCode(&mut value).is_ok() { exit_code = Some(value); }
                            }
                            format!("kind={kind:?}, kind_result={kind_result:?}, reason={reason:?}, exit_code={exit_code:?}")
                        } else {
                            "missing event args".to_string()
                        };
                        panel_log(&callback_app, "webview-process-failed", &format!("label={callback_label}, {detail}"));
                        if browser_process_exited {
                            schedule_webview_process_recovery(&callback_app, &callback_label);
                        }
                        Ok(())
                    }));
                    let mut token = 0i64;
                    let register_result = core.add_ProcessFailed(&handler, &mut token);
                    panel_log(&handler_app, "webview-process-handler", &format!("label={label}, result={register_result:?}"));
                }
                Err(error) => {
                    panel_log(&handler_app, "webview-process-handler-failed", &format!("label={label}, error={error}"));
                }
            }
        }
    });
    if let Err(error) = result {
        panel_log(&app, "webview-process-handler-failed", &format!("label={}, error={error}", win.label()));
    }
}

#[cfg(not(target_os = "windows"))]
fn attach_webview2_process_diagnostics(_win: &tauri::WebviewWindow) {}

fn hide_panel_internal(app: &tauri::AppHandle) {
    PANEL_OPERATION_SEQUENCE.fetch_add(1, Ordering::SeqCst);
    lock_encrypted_if_needed(app);
    if let Some(win) = app.get_webview_window("main") {
        panel_log(app, "backend-hide-before", &format!("visible={:?}", win.is_visible()));
        let result = win.hide();
        panel_log(app, "backend-hide-after", &format!("result={result:?}"));
    }
}

/// 日志已证实卡死的 WebView2 对 navigate 也只是返回 Ok，页面并不会重新运行。
/// 仅在这种情况下销毁并重建主面板，保留尺寸、位置、置顶、外观和窗口事件。
#[cfg(target_os = "windows")]
fn recover_unresponsive_panel(app: &tauri::AppHandle, sequence: u64) {
    let pending = &MAIN_WEBVIEW_RECOVERY_PENDING;
    if pending.swap(true, Ordering::SeqCst) {
        panel_log(app, "webview-recreate-skipped", &format!("sequence={sequence}, reason=already-pending"));
        return;
    }
    let Some(win) = app.get_webview_window("main") else {
        pending.store(false, Ordering::SeqCst);
        return;
    };
    let was_visible = win.is_visible().unwrap_or(false);
    let size = win.inner_size().unwrap_or(tauri::PhysicalSize::new(980, 680));
    let position = win.outer_position().ok();
    panel_log(app, "webview-recreate-destroy", &format!("sequence={sequence}, was_visible={was_visible}"));
    if let Err(error) = win.destroy() {
        panel_log(app, "webview-recreate-destroy-failed", &format!("{error}"));
        pending.store(false, Ordering::SeqCst);
        app.restart();
    }

    let handle = app.clone();
    std::thread::spawn(move || {
        // 等旧窗口从窗口管理器中移除后再复用 main 标签。
        std::thread::sleep(std::time::Duration::from_millis(100));
        let (always_on_top, effect, dark) = {
            let state = handle.state::<ConfigState>();
            let config = state.config.lock().unwrap();
            (config.always_on_top, main_panel_effect(&config).to_string(), config.theme != "light")
        };
        let builder = tauri::WebviewWindowBuilder::new(
            &handle, "main", tauri::WebviewUrl::App("index.html".into()),
        )
        .title("速启")
        .min_inner_size(700.0, 500.0)
        .resizable(true)
        .transparent(true)
        .visible(false)
        .always_on_top(always_on_top);
        match builder.build() {
            Ok(win) => {
                let _ = win.set_size(size);
                if let Some(position) = position { let _ = win.set_position(position); }
                apply_window_effect(&win, &effect, dark);
                attach_main_window_handlers(&win);
                let result = if was_visible {
                    let result = win.show();
                    let _ = win.set_focus();
                    result
                } else {
                    Ok(())
                };
                panel_log(&handle, "webview-recreate-complete", &format!("sequence={sequence}, visible={was_visible}, result={result:?}"));
                pending.store(false, Ordering::SeqCst);
            }
            Err(error) => {
                panel_log(&handle, "webview-recreate-failed", &format!("{error}"));
                pending.store(false, Ordering::SeqCst);
                handle.restart();
            }
        }
    });
}

#[cfg(not(target_os = "windows"))]
fn recover_unresponsive_panel(app: &tauri::AppHandle, sequence: u64) {
    if let Some(win) = app.get_webview_window("main") {
        panel_log(app, "frontend-unresponsive-reload", &format!("sequence={sequence}"));
        if let Ok(url) = main_page_url().parse() { let _ = win.navigate(url); }
    }
}

/// 在销毁失活的 WebView2 前保存原生侧现场；此时不能再依赖已经无应答的前端补日志。
fn log_unresponsive_panel_state(app: &tauri::AppHandle, sequence: u64) {
    let Some(win) = app.get_webview_window("main") else { return };
    panel_log(app, "frontend-unresponsive-state", &format!(
        "sequence={sequence}, url={:?}, visible={:?}, minimized={:?}, focused={:?}, inner_size={:?}, position={:?}, last_ack={}",
        win.url(), win.is_visible(), win.is_minimized(), win.is_focused(), win.inner_size(), win.outer_position(),
        PANEL_FRONTEND_ACK.load(Ordering::SeqCst),
    ));
}

/// 将主面板放到当前显示器工作区的中下位置，并确保整个窗口不越过工作区边界。
/// lower_center=false 用于用户主动关闭选项时恢复普通居中；默认启动与呼出不改动原位置。
fn position_main_panel(win: &tauri::WebviewWindow, lower_center: bool) {
    if !lower_center {
        let _ = win.center();
        return;
    }
    let monitor = win.current_monitor().ok().flatten()
        .or_else(|| win.primary_monitor().ok().flatten());
    let Some(monitor) = monitor else { let _ = win.center(); return; };
    let Ok(window_size) = win.outer_size() else { return };
    let work_area = monitor.work_area();
    let work_x = i64::from(work_area.position.x);
    let work_y = i64::from(work_area.position.y);
    let work_w = i64::from(work_area.size.width);
    let work_h = i64::from(work_area.size.height);
    let window_w = i64::from(window_size.width);
    let window_h = i64::from(window_size.height);
    let x = (work_x + (work_w - window_w) / 2)
        .clamp(work_x, (work_x + work_w - window_w).max(work_x));
    // 面板中心位于工作区约 60% 高度处；小屏幕或超大窗口时贴齐可用边界。
    let desired_y = work_y + work_h * 3 / 5 - window_h / 2;
    let y = desired_y.clamp(work_y, (work_y + work_h - window_h).max(work_y));
    let _ = win.set_position(tauri::PhysicalPosition::new(x as i32, y as i32));
}

/// 正常显隐不重载。正常前端应答通常在 50ms 内；超过 300ms 未应答才认定 WebView2 卡住并重建。
fn show_main_panel(app: &tauri::AppHandle) {
    let Some(win) = app.get_webview_window("main") else { return };
    // Win+D / 显示桌面会最小化窗口，但 is_visible 仍为 true；必须先还原，再聚焦，不能只 show / focus
    if win.is_minimized().unwrap_or(false) {
        let result = win.unminimize();
        panel_log(app, "backend-unminimize", &format!("result={result:?}"));
    }
    let lower_center = app.try_state::<ConfigState>()
        .map(|state| state.config.lock().unwrap().panel_lower_center)
        .unwrap_or(false);
    if lower_center { position_main_panel(&win, true); }
    if !win.is_visible().unwrap_or(false) {
        let sequence = PANEL_OPERATION_SEQUENCE.fetch_add(1, Ordering::SeqCst) + 1;
        panel_log(app, "backend-show-before", &format!("sequence={sequence}"));
        let _ = app.emit("panel-shown", serde_json::json!({ "sequence": sequence }));
        let result = win.show();
        let _ = win.set_focus();
        panel_log(app, "backend-show-after", &format!("sequence={sequence}, result={result:?}, visible={:?}", win.is_visible()));

        let handle = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            if PANEL_OPERATION_SEQUENCE.load(Ordering::SeqCst) != sequence
                || PANEL_FRONTEND_ACK.load(Ordering::SeqCst) == sequence { return; }
            let Some(win) = handle.get_webview_window("main") else { return };
            if !win.is_visible().unwrap_or(false) { return; }
            panel_log(&handle, "frontend-unresponsive", &format!("sequence={sequence}, recreating webview"));
            log_unresponsive_panel_state(&handle, sequence);
            recover_unresponsive_panel(&handle, sequence);
        });
        return;
    }
    let _ = win.set_focus();
    let _ = app.emit("panel-shown", serde_json::json!({ "sequence": 0 }));
}

fn toggle_window(app: &tauri::AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let visible = win.is_visible().unwrap_or(false);
        let minimized = win.is_minimized().unwrap_or(false);
        if visible && !minimized {
            // 面板已显示但被其他窗口盖住（未聚焦）时，按配置决定置前还是隐藏
            let focused = win.is_focused().unwrap_or(true);
            let behavior = app.try_state::<ConfigState>()
                .map(|state| state.config.lock().unwrap().hotkey_unfocused_behavior.clone())
                .unwrap_or_else(|| "front".into());
            if !focused && behavior != "hide" {
                let _ = win.set_focus();
                let _ = app.emit("panel-shown", serde_json::json!({ "sequence": 0 }));
            } else {
                hide_panel_internal(app);
            }
        } else {
            // 隐藏或最小化都视为需要重新显示，避免 Win+D 后误走隐藏 / 单纯聚焦分支
            show_main_panel(app);
        }
    }
}

/// 托盘是明确的「显示/隐藏」切换：点击托盘会让面板失去焦点，
/// 不能复用热键的「未聚焦时置前」策略，否则可见面板第一次点击只会重新聚焦而不隐藏。
fn toggle_tray_window(app: &tauri::AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let visible = win.is_visible().unwrap_or(false);
        let minimized = win.is_minimized().unwrap_or(false);
        if visible && !minimized { hide_panel_internal(app); }
        else { show_main_panel(app); }
    }
}

/// 主面板透明开关只改变主窗口：开启后统一启用系统桌面模糊，关闭后恢复原材质。
/// 背景图启用时透明开关暂时让位，停用或清除背景图后恢复。
fn main_panel_effect(config: &AppConfig) -> &str {
    let has_background = config.background.enabled && config.background.has_image;
    if config.panel_transparent && !has_background { "vibrancy" }
    else { config.window_effect.as_str() }
}

fn apply_configured_window_effects(app: &tauri::AppHandle, config: &AppConfig) {
    let dark = config.theme != "light";
    let main_effect = main_panel_effect(config);
    for label in ["main", "settings", "game"] {
        let effect = if label == "main" { main_effect } else { config.window_effect.as_str() };
        if let Some(win) = app.get_webview_window(label) { apply_window_effect(&win, effect, dark); }
    }
}

fn apply_window_effect(win: &tauri::WebviewWindow, effect: &str, dark: bool) {
    #[cfg(target_os = "windows")]
    {
        let _ = window_vibrancy::clear_acrylic(win);
        let _ = window_vibrancy::clear_mica(win);
        let _ = window_vibrancy::clear_blur(win);
        match effect {
            "acrylic" => { let color = if dark { (28, 28, 44, 140) } else { (240, 241, 245, 140) }; let _ = window_vibrancy::apply_acrylic(win, Some(color)); }
            "mica" => { let _ = window_vibrancy::apply_mica(win, Some(dark)); }
            "vibrancy" => { let color = if dark { (22, 22, 34, 110) } else { (239, 241, 245, 110) }; let _ = window_vibrancy::apply_blur(win, Some(color)); }
            // Apple 玻璃优先显示原生捕获并烘焙的壁纸；捕获失败时保留这层系统亚克力兜底。
            "apple" => { let color = if dark { (18, 22, 30, 70) } else { (240, 245, 252, 70) }; let _ = window_vibrancy::apply_acrylic(win, Some(color)); }
            _ => {}
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = dark;
        let _ = window_vibrancy::clear_vibrancy(win);
        let material = match effect {
            "acrylic" => Some(window_vibrancy::NSVisualEffectMaterial::Sidebar),
            "mica" => Some(window_vibrancy::NSVisualEffectMaterial::UnderWindowBackground),
            "vibrancy" | "apple" => Some(window_vibrancy::NSVisualEffectMaterial::HudWindow),
            _ => None,
        };
        if let Some(m) = material { let _ = window_vibrancy::apply_vibrancy(win, m, None, Some(10.0)); }
    }
}

/// 主窗口首次创建与故障重建共用：关闭按钮改为隐藏，并注册 WebView2 进程失败诊断。
fn attach_main_window_handlers(win: &tauri::WebviewWindow) {
    attach_webview2_process_diagnostics(win);
    let w = win.clone();
    win.on_window_event(move |event| {
        if let tauri::WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            hide_panel_internal(w.app_handle());
        }
    });
}

/// 设置与台球窗口首次创建、故障重建共用：关闭改为隐藏，并使旧的无响应检测失效。
fn attach_aux_window_handlers(win: &tauri::WebviewWindow) {
    attach_webview2_process_diagnostics(win);
    let w = win.clone();
    win.on_window_event(move |event| {
        if let tauri::WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            if let Some((operation, _)) = aux_sequence_pair(w.label()) {
                operation.fetch_add(1, Ordering::SeqCst);
            }
            let _ = w.hide();
        }
    });
}

// ---------- 入口 ----------

/// 可见主面板的轻量心跳：窗口长期保持可见时，渲染器也可能失效，不能只在 hide/show 时检查。
/// 心跳事件只应答，不触发搜索重置或 DOM 重绘；隐藏 / 最小化时完全跳过。
fn monitor_main_panel_health(app: tauri::AppHandle) {
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_secs(10));
        let Some(win) = app.get_webview_window("main") else { continue };
        if !win.is_visible().unwrap_or(false) || win.is_minimized().unwrap_or(false) { continue; }
        let sequence = PANEL_OPERATION_SEQUENCE.fetch_add(1, Ordering::SeqCst) + 1;
        if app.emit("panel-health-check", serde_json::json!({ "sequence": sequence })).is_err() { continue; }
        let handle = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(5));
            if PANEL_OPERATION_SEQUENCE.load(Ordering::SeqCst) != sequence
                || PANEL_FRONTEND_ACK.load(Ordering::SeqCst) == sequence { return; }
            let Some(win) = handle.get_webview_window("main") else { return };
            if !win.is_visible().unwrap_or(false) || win.is_minimized().unwrap_or(false) { return; }
            panel_log(&handle, "frontend-health-check-failed", &format!("sequence={sequence}, recreating webview"));
            log_unresponsive_panel_state(&handle, sequence);
            recover_unresponsive_panel(&handle, sequence);
        });
    });
}

#[tauri::command]
fn panel_health_ready(sequence: u64) {
    PANEL_FRONTEND_ACK.fetch_max(sequence, Ordering::SeqCst);
}

pub fn run() {
    apply_proxy_env(&load_config());
    #[cfg(windows)]
    {
        let args: Vec<String> = std::env::args().collect();
        // 便携版更新辅助进程：--apply-update <新exe> <旧exe>，替换完即退，不进入 Tauri 初始化
        if args.len() >= 4 && args[1] == "--apply-update" {
            apply_update_helper(&args[2], &args[3]);
            return;
        }
        // 正常启动时清理上次更新遗留的临时辅助程序副本（可能仍被占用，失败无碍）
        let _ = std::fs::remove_file(std::env::temp_dir().join("suqi-updater.exe"));
    }

    migrate_json_if_needed();

    // 开机自启（自启项带 --autostart 参数）时，系统组件（WebView2、DWM 等）可能尚未就绪，
    // 过早创建窗口会让页面导航失败、停在 WebView2 错误页且刷新无效。先等待几秒再初始化。
    let boot_launch = std::env::args().any(|arg| arg == "--autostart");
    if boot_launch {
        std::thread::sleep(std::time::Duration::from_secs(5));
    }

    let conn = open_db().expect("无法打开数据库");
    let store = load_store_from_db(&conn).expect("无法加载数据");
    let config = load_config();
    let data_dir = default_data_dir();
    let config_state = ConfigState {
        config: Mutex::new(config.clone()),
        data_dir: data_dir.clone(),
        tray_toggle: Mutex::new(None),
    };

    let hotkey = config.hotkey.clone();
    let autostart = config.autostart;
    let always_on_top = config.always_on_top;
    let remember_size = config.remember_size;
    let window_width = config.window_width;
    let window_height = config.window_height;
    let silent_start = config.silent_start;
    let theme_dark = config.theme != "light";
    let window_effect_cfg = main_panel_effect(&config).to_string();

    tauri::Builder::default()
        // 单实例插件必须最先注册：重复启动时新进程直接退出，并在已运行的实例里提示。
        // Windows 登录时可能同时恢复上次应用并执行开机自启项，此时静默忽略自启副本，避免误报。
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if args.iter().any(|arg| arg == "--autostart") {
                return;
            }
            app.dialog()
                .message("速启已在运行，请从系统托盘或全局快捷键呼出面板。")
                .title("速启")
                .kind(MessageDialogKind::Info)
                .show(|_| {});
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_fs::init())
        // 自启参数带 --autostart 标记：开机自启时进程先等待几秒再创建窗口，避免系统组件未就绪导致页面加载失败
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, Some(vec!["--autostart"])))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_global_shortcut::Builder::new()
            .with_handler(|app, _shortcut, event| {
                if event.state() == tauri_plugin_global_shortcut::ShortcutState::Pressed { toggle_window(app); }
            })
            .build())
        .manage(AppData { store: Mutex::new(store), conn: Mutex::new(conn), unlocked: AtomicBool::new(false) })
        .manage(config_state)
        .invoke_handler(tauri::generate_handler![
            list_data, searchable_items, save_item, delete_item, delete_items, move_items, open_item, create_group, rename_group,
            delete_group, save_group_order, save_item_order, unlock_encrypted, lock_encrypted, reset_password, clear_encrypted, scan_desktop, scan_folder, scan_start_menu,
            import_scanned, delete_shortcut_files, export_items, item_icons, prepare_dropped, get_config, save_config, get_db_info, run_target,
            show_panel, hide_panel, panel_diagnostic, panel_shown_ready, panel_health_ready, window_shown_ready, set_panel_pinned, get_panel_pinned, set_panel_lower_center, set_window_effect,
            capture_apple_glass, set_apple_glass_options, get_config_dir, get_db_dir, set_data_dirs,
            import_background_source, read_background_source, save_background_cache,
            get_background_cache, set_background_config, clear_background_image,
            update_install_kind, portable_update_begin, portable_update_download, http_get_text,
            portable_update_verify, portable_update_apply, installer_update_path, installer_update_run, reveal_path, reveal_item,
            open_settings_window, set_always_on_top, open_game_window, launcher_icons, fetch_url_meta
        ])
        .setup(move |app| {
            let show = MenuItem::with_id(app, "show", "显示/隐藏面板", true, None::<&str>)?;
            let settings = MenuItem::with_id(app, "settings", "设置", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
            let toggle = CheckMenuItem::with_id(app, "toggle", "钉住面板", true, always_on_top, None::<&str>)?;
            {
                let state = app.state::<ConfigState>();
                *state.tray_toggle.lock().unwrap() = Some(toggle.clone());
            }
            let menu = Menu::with_items(app, &[&show, &settings, &toggle, &quit])?;
            TrayIconBuilder::with_id("main-tray")
                .icon(app.default_window_icon().unwrap().clone())
                .menu(&menu)
                .tooltip(format!("速启 ({hotkey})"))
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => {
                        // 托盘回调位于主事件线程；with_webview 需要等待主线程执行，
                        // 直接切换会相互等待。转到工作线程，与全局热键的调用环境一致。
                        let handle = app.clone();
                        std::thread::spawn(move || toggle_tray_window(&handle));
                    }
                    "settings" => { let _ = open_settings_window_internal(app); }
                    "quit" => app.exit(0),
                    "toggle" => {
                        let state = app.state::<ConfigState>();
                        let new_state = { let cfg = state.config.lock().unwrap(); !cfg.always_on_top };
                        let _ = set_panel_pinned(state, app.clone(), new_state);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                        let handle = tray.app_handle().clone();
                        std::thread::spawn(move || toggle_tray_window(&handle));
                    }
                })
                .build(app)?;
            // 快捷键注册失败（与系统或其他应用冲突）不应阻断启动，仅记录日志
            if let Err(error) = register_hotkey(app.handle(), &hotkey) {
                eprintln!("注册全局快捷键失败：{error}");
            }
            apply_autostart(app.handle(), autostart);
            if let Some(win) = app.get_webview_window("main") {
                let _ = win.set_always_on_top(always_on_top);
                if remember_size && window_width > 0 && window_height > 0 {
                    let _ = win.set_size(tauri::PhysicalSize::new(window_width, window_height));
                }
                if app.state::<ConfigState>().config.lock().unwrap().panel_lower_center {
                    position_main_panel(&win, true);
                }
                apply_window_effect(&win, &window_effect_cfg, theme_dark);
                // 窗口默认隐藏（visible: false），非静默启动时在这里统一显示，避免启动闪现。
                if !silent_start {
                    let _ = win.show();
                    let _ = win.set_focus();
                }
                attach_main_window_handlers(&win);
            }
            if let Some(win) = app.get_webview_window("settings") { attach_aux_window_handlers(&win); }
            // 台球窗口同设置窗口：关闭按钮改为隐藏，下次打开时保留当局进度
            if let Some(win) = app.get_webview_window("game") { attach_aux_window_handlers(&win); }
            monitor_main_panel_health(app.handle().clone());
            // 启动看门狗：页面若因开机时系统组件未就绪而加载失败（停在 WebView2 错误页，前端永远跑不起来，
            // 手动刷新也无效），检测到前端未就绪就重新导航；多次重载仍失败且为开机自启启动时，重启进程自救一次。
            {
                let handle = app.handle().clone();
                std::thread::spawn(move || {
                    let app_url = main_page_url();
                    let mut attempts = 0u8;
                    loop {
                        std::thread::sleep(std::time::Duration::from_secs(if attempts == 0 { 8 } else { 10 }));
                        if MAIN_FRONTEND_READY.load(Ordering::SeqCst) { break; }
                        attempts += 1;
                        if attempts > 3 {
                            if boot_launch { handle.restart(); }
                            break;
                        }
                        if let Some(win) = handle.get_webview_window("main") {
                            if let Ok(url) = app_url.parse() { let _ = win.navigate(url); }
                        }
                    }
                });
            }
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("启动速启失败");
}
