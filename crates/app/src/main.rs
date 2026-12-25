// DeskWords 0.1.0
// 数据流：SQLite（crates/store）→ 卡片显示 → 热键作答 → SM-2（crates/core）→ 落库
// 设置：卡片右上角“设置”打开可交互窗口，选择词书与每日新词数。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![allow(non_snake_case)]

use std::collections::{HashSet, VecDeque};
use std::io::Write;
use std::mem::zeroed;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use deskwords_core::Grade;
use deskwords_store::{
    extract_legacy_progress, is_legacy_database, migrate_legacy_database, verify_progress_file,
    CardDetails, ContentStore, SettingsUpdate, Stats, Store, WordCard,
};
use windows::core::HSTRING;
use windows::Win32::Media::Speech::{ISpVoice, SpVoice};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
};
use windows_sys::Win32::Foundation::{
    GetLastError, ERROR_ALREADY_EXISTS, FILETIME, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT,
    SIZE, WPARAM,
};
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePen,
    CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, Ellipse, EndPaint, FillRect, FrameRect,
    GetDC, GetMonitorInfoW, GetStockObject, GetTextExtentPoint32W, IntersectClipRect,
    InvalidateRect, MonitorFromPoint, MonitorFromWindow, Polygon, Polyline, ReleaseDC, RestoreDC,
    RoundRect, SaveDC, SelectObject, SetBkMode, SetBrushOrgEx, SetMapMode, SetStretchBltMode,
    SetTextColor, SetViewportExtEx, SetViewportOrgEx, SetWindowExtEx, StretchBlt,
    ANTIALIASED_QUALITY, DEFAULT_CHARSET, DT_BOTTOM, DT_CALCRECT, DT_CENTER, DT_END_ELLIPSIS,
    DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_TOP, DT_VCENTER, DT_WORDBREAK, FF_DONTCARE,
    HALFTONE, HDC, HFONT, HGDIOBJ, MM_ANISOTROPIC, MM_TEXT, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    NULL_BRUSH, NULL_PEN, PAINTSTRUCT, PS_SOLID, SRCCOPY, TRANSPARENT,
};
use windows_sys::Win32::Media::Multimedia::mciSendStringW;
use windows_sys::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
};
use windows_sys::Win32::Storage::FileSystem::FileTimeToLocalFileTime;
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, GetClipboardData, GetClipboardSequenceNumber, IsClipboardFormatAvailable,
    OpenClipboard,
};
use windows_sys::Win32::System::Diagnostics::Debug::{
    SetUnhandledExceptionFilter, EXCEPTION_POINTERS,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::HiDpi::{
    GetDpiForSystem, GetDpiForWindow, SetProcessDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    keybd_event, GetAsyncKeyState, RegisterHotKey, ReleaseCapture, SetCapture, TrackMouseEvent,
    UnregisterHotKey, KEYEVENTF_KEYUP, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, TME_LEAVE,
    TRACKMOUSEEVENT,
};
use windows_sys::Win32::UI::Shell::{
    SHQueryUserNotificationState, QUNS_BUSY, QUNS_RUNNING_D3D_FULL_SCREEN,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const HK_UNKNOWN: i32 = 5;
const HK_KNOW: i32 = 1;
const HK_FUZZY: i32 = 2;
const HK_QUIT: i32 = 3;
const HK_CAPTURE: i32 = 4;

/// 可用快捷键方案：(存储值, 展示标签, 设置页按钮宽)。
/// `Ctrl+Alt+Shift`（旧值 1）已下线，历史值统一回落到 0。
const HOTKEY_SCHEMES: [(i64, &str, i32); 2] = [(0, "Ctrl+Alt", 88), (2, "F6–F10", 76)];

/// 规范化热键方案：仅保留 2 = F6–F10，其余（含已下线的 1）一律按 0 = Ctrl+Alt。
fn normalize_hotkey_scheme(value: i64) -> i64 {
    if value == 2 {
        2
    } else {
        0
    }
}

/// 方案 → (修饰键, 5 个虚拟键码)，顺序对应 [不认识, 认识, 模糊, 取词, 退出]。
fn hotkey_binding(scheme: i64) -> (u32, [u32; 5]) {
    match normalize_hotkey_scheme(scheme) {
        2 => (MOD_NOREPEAT, [0x75, 0x76, 0x77, 0x78, 0x79]), // F6 F7 F8 F9 F10
        _ => (
            MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
            ['U' as u32, 'K' as u32, 'F' as u32, 'C' as u32, 'Q' as u32],
        ),
    }
}

const CF_UNICODETEXT: u32 = 13;
const VK_CONTROL_BYTE: u8 = 0x11;
const VK_MENU_BYTE: u8 = 0x12;
const VK_C_BYTE: u8 = 0x43;

/// windows-sys 0.59 未导出该消息常量，按 WinUser.h 定义。
const WM_MOUSELEAVE_MSG: u32 = 0x02A3;

const SAMPLE_WORDS: &[(&str, &str, &str)] = &[
    ("abandon", "/əˈbændən/", "v. 放弃；抛弃"),
    ("ability", "/əˈbɪləti/", "n. 能力；才能"),
    ("absorb", "/əbˈzɔːb/", "v. 吸收；吸引"),
    ("academic", "/ˌækəˈdemɪk/", "adj. 学术的 n. 学者"),
    ("accept", "/əkˈsept/", "v. 接受；承认"),
    ("access", "/ˈækses/", "n. 通道；访问 v. 访问"),
    ("achieve", "/əˈtʃiːv/", "v. 实现；达到"),
    ("acquire", "/əˈkwaɪə/", "v. 获得；学到"),
    ("adapt", "/əˈdæpt/", "v. 适应；改编"),
    ("adjust", "/əˈdʒʌst/", "v. 调整；适应"),
];

#[derive(Clone, Copy)]
struct CardLayout {
    height: i32,
    collapsed_height: i32,
    collapsed_visible: usize,
    expanded_visible: usize,
    rule1: i32,
    def_label: i32,
    def_y: i32,
    def_h: i32,
    rule2: i32,
    roots_label: i32,
    roots_y: i32,
    roots_h: i32,
    rule3: i32,
    ex_label: i32,
    ex1_y: i32,
    ex1_h: i32,
    ex1_zh_y: i32,
    ex1_zh_h: i32,
    rule4: i32,
    footer_y: i32,
}

impl CardLayout {
    fn fallback() -> Self {
        Self {
            height: 780,
            collapsed_height: CARD_COLLAPSED_BASE_H + 3 * CARD_ROW_H,
            collapsed_visible: 3,
            expanded_visible: 3,
            rule1: 300,
            def_label: 310,
            def_y: 334,
            def_h: 104,
            rule2: 454,
            roots_label: 462,
            roots_y: 486,
            roots_h: 26,
            rule3: 528,
            ex_label: 536,
            ex1_y: 560,
            ex1_h: 26,
            ex1_zh_y: 590,
            ex1_zh_h: 26,
            rule4: 632,
            footer_y: 696,
        }
    }
}

struct Ui {
    store: Option<Store>,
    card: Option<WordCard>,
    details: Option<CardDetails>,
    layout: Option<CardLayout>,
    due: i64,
    daily_done: i64,
    daily_limit: i64,
    streak: i64,
    last_answer: Option<(String, i64)>,
    /// 当日会话队列（word id），与跨天 SM-2 解耦。
    queue: VecDeque<String>,
    /// 已按「模糊」巩固过的词，单日最多一次。
    reinforced: Vec<String>,
    queue_day: i64,
}

static UI: Mutex<Ui> = Mutex::new(Ui {
    store: None,
    card: None,
    details: None,
    layout: None,
    due: 0,
    daily_done: 0,
    daily_limit: 20,
    streak: 0,
    last_answer: None,
    queue: VecDeque::new(),
    reinforced: Vec::new(),
    queue_day: 0,
});

struct SettingsView {
    books: Vec<(String, String, i64)>,
    enabled: Vec<String>,
    limit: i64,
    scheme: i64,
    accent: i64,
    opacity: i64,
    error: String,
}

static SETTINGS_VIEW: Mutex<Option<SettingsView>> = Mutex::new(None);
static SETTINGS_DRAG: Mutex<Option<(i32, i32, i32, i32)>> = Mutex::new(None);
static CARD_HWND: AtomicIsize = AtomicIsize::new(0);
static SETTINGS_HWND: AtomicIsize = AtomicIsize::new(0);
static LOOKUP_HWND: AtomicIsize = AtomicIsize::new(0);
static STATS_HWND: AtomicIsize = AtomicIsize::new(0);
static STATS_DATA: Mutex<Option<Stats>> = Mutex::new(None);
static STATS_DRAG: Mutex<Option<(i32, i32, i32, i32)>> = Mutex::new(None);
static RESTORE_HWND: AtomicIsize = AtomicIsize::new(0);
static LOOKUP: Mutex<Option<WordCard>> = Mutex::new(None);
static EXPANDED: AtomicIsize = AtomicIsize::new(0);
static TRACKING: AtomicIsize = AtomicIsize::new(0);
static HOTKEY_SCHEME: AtomicIsize = AtomicIsize::new(0);

/// 固定卡片宽度 600 逻辑 px：内容宽 520，正文轴 x=88 后可用 472；
/// 实测 Georgia Bold 48px 下 internationalization 宽约 500px，可单行完整显示。
const CARD_WIDTH: i32 = 600;
const CARD_COLLAPSED_LINES_MAX: usize = 5;
/// 释义行距（2026-12-25 批注：由 32 调至 36，行间更透气）。
const CARD_ROW_H: i32 = 36;
const CARD_TOP_PAD: i32 = 36;
const CARD_PAD: i32 = 40;
const CARD_WORD_LINE_H: i32 = 76;
/// 词头到释义首行的固定偏移：76 + 8 + 32 + 16 = 132（双态一致，避免展开时词头/释义上跳）。
const CARD_TRANS_OFFSET: i32 = CARD_WORD_LINE_H + 8 + 32 + 16;
/// 释义区起点 y = 36 + 132 = 168。
const CARD_TRANS_Y: i32 = CARD_TOP_PAD + CARD_TRANS_OFFSET;
/// 收起态动态高度基线：36 + 76 + 8 + 32 + 16 + 36 = 204，再加 36 × 释义行数
const CARD_COLLAPSED_BASE_H: i32 = CARD_TRANS_Y + CARD_ROW_H;
/// 展开态底部工具行高（进度/连续天数 + 统计/设置入口）与到作答按钮的间距。
const FOOTER_META_H: i32 = 36;
const FOOTER_META_GAP: i32 = 12;
const CARD_WORD_SIZE_MAX: i32 = 70;
const CARD_WORD_SIZE_MIN: i32 = 46;
const CARD_INLINE_SPEAKER: i32 = 32;
const OPACITY_MIN: i64 = 70;
const TIMER_ANIM: usize = 2;
const TIMER_ANSWER: usize = 5;
const TIMER_SPEAK_PRESS: usize = 7;
const TIMER_HOVER_EDGE: usize = 8;
const SPEAK_PRESS_MS: i64 = 140;
/// 展开/收起弹簧：临界阻尼（ζ=1.0，窗口高度不越过目标），固有频率 ω=16 rad/s。
const SPRING_OMEGA: f32 = 16.0;
const SPRING_ZETA: f32 = 1.0;
const ANSWER_MS: usize = 160;
const HOVER_EDGE_MS: usize = 180;
static MSG_COUNT: AtomicUsize = AtomicUsize::new(0);
static SPEAKING: AtomicBool = AtomicBool::new(false);
static EXPAND_ANIM: AtomicIsize = AtomicIsize::new(0);
static ANIM_TARGET: AtomicIsize = AtomicIsize::new(0);
static ANIM_LAST_MS: AtomicUsize = AtomicUsize::new(0);
static EXPAND_VELOCITY_BITS: AtomicU32 = AtomicU32::new(0);
static ANSWER_OFFSET: AtomicIsize = AtomicIsize::new(0);
static ANSWER_START: AtomicUsize = AtomicUsize::new(0);
static ANSWER_FROM_H: AtomicIsize = AtomicIsize::new(0);
static ANSWER_TO_H: AtomicIsize = AtomicIsize::new(0);
static ANSWER_HEIGHT_ANIM: AtomicBool = AtomicBool::new(false);
static SPEAK_PRESS_START: AtomicUsize = AtomicUsize::new(0);
static OPACITY_PERCENT: AtomicIsize = AtomicIsize::new(100);
static FONT_WORD_SIZES: [i32; 13] = [70, 68, 66, 64, 62, 60, 58, 56, 54, 52, 50, 48, 46];
static FONT_WORD_SLOTS: [AtomicIsize; 13] = [const { AtomicIsize::new(0) }; 13];
static FONT_LABEL: AtomicIsize = AtomicIsize::new(0);
static FONT_BTN: AtomicIsize = AtomicIsize::new(0);
static FONT_SERIF: AtomicIsize = AtomicIsize::new(0);
static FONT_TRANS: AtomicIsize = AtomicIsize::new(0);
static FONT_CARD_PHON: AtomicIsize = AtomicIsize::new(0);
static FONT_CARD_SMALL: AtomicIsize = AtomicIsize::new(0);
static FONT_CARD_BTN: AtomicIsize = AtomicIsize::new(0);
static FONT_CARD_ZH: AtomicIsize = AtomicIsize::new(0);
static FONT_POS: AtomicIsize = AtomicIsize::new(0);
static CARD_WIDTH_LOGICAL: AtomicIsize = AtomicIsize::new(CARD_WIDTH as isize);
// 对话框使用独立字体槽，避免与卡片不同字号/字体串用同一句柄
static FONT_DLG_TITLE: AtomicIsize = AtomicIsize::new(0);
static FONT_DLG_LABEL: AtomicIsize = AtomicIsize::new(0);
static FONT_DLG_BODY: AtomicIsize = AtomicIsize::new(0);
static FONT_DLG_SMALL: AtomicIsize = AtomicIsize::new(0);
static FONT_DLG_VALUE: AtomicIsize = AtomicIsize::new(0);
static FONT_DLG_STAT: AtomicIsize = AtomicIsize::new(0);
static FONT_DLG_WORD: AtomicIsize = AtomicIsize::new(0);
static FONT_DLG_PHON: AtomicIsize = AtomicIsize::new(0);
static FONT_DLG_TRANS: AtomicIsize = AtomicIsize::new(0);
static DRAGGING: AtomicBool = AtomicBool::new(false);
static DRAG_MOVED: AtomicBool = AtomicBool::new(false);
static DRAG_CURSOR_X: AtomicIsize = AtomicIsize::new(0);
static DRAG_CURSOR_Y: AtomicIsize = AtomicIsize::new(0);
static DRAG_WINDOW_X: AtomicIsize = AtomicIsize::new(0);
static DRAG_WINDOW_Y: AtomicIsize = AtomicIsize::new(0);
static EXPAND_DOWN: AtomicBool = AtomicBool::new(false);
static UI_SCALE: AtomicUsize = AtomicUsize::new(1000);
static EXPANDED_TARGET: AtomicIsize = AtomicIsize::new(768);
static FOOTER_Y: AtomicIsize = AtomicIsize::new(625);
static COLLAPSED_TARGET: AtomicIsize = AtomicIsize::new(CARD_COLLAPSED_BASE_H as isize);
static HOVER_ARMED: AtomicBool = AtomicBool::new(false);
static HOVER_EDGE_ANIM: AtomicIsize = AtomicIsize::new(0);
static HOVER_EDGE_TARGET: AtomicIsize = AtomicIsize::new(0);
static HOVER_EDGE_START: AtomicUsize = AtomicUsize::new(0);
static ACCENT: AtomicIsize = AtomicIsize::new(0);
static AUDIO_PREFETCHING: Mutex<Vec<String>> = Mutex::new(Vec::new());
static LAST_ANSWER_MS: AtomicUsize = AtomicUsize::new(0);

// 颜色为 BGR 0x00BBGGRR（Win32 COLORREF）
const C_BG: u32 = 0x003A2D1E; // #1E2D3A
const C_PAPER: u32 = 0x00E1ECF2; // #F2ECE1 主文字 11.97:1
const C_MUTED: u32 = 0x00BECCD4; // #D4CCBE 次级文字 8.84:1
const C_LABEL: u32 = 0x009EAEB8; // #B8AE9E 弱化文字 6.43:1
const C_PHON: u32 = 0x00ACB8C2; // #C2B8AC 音标 7.20:1
const C_COPPER: u32 = 0x0082B4E8; // #E8B482 主按钮/状态强调 7.56:1
const C_POS: u32 = 0x00528BC9; // #C98B52 词性标签 4.89:1
const C_BORDER: u32 = 0x0078624A; // #4A6278 控件描边 2.22:1
const C_LINE: u32 = 0x006C5842; // #42586C 分隔线 1.91:1
const C_DIMLINE: u32 = 0x0078624A; // #4A6278 未填充刻度
const C_BTN_INK: u32 = 0x003A2D1E; // #1E2D3A 主按钮文字 7.56:1
const C_SURFACE: u32 = 0x00463524; // #243546 次按钮底
const C_RED: u32 = 0x004A4BE2;
const DWMWA_CORNER_PREFERENCE_VALUE: u32 = 33;
const DWMWCP_ROUND_VALUE: i32 = 2;

fn debug_log(msg: &str) {
    if std::env::var("DESKWORDS_DEBUG").is_ok() {
        log(msg);
    }
}

const LOG_MAX_BYTES: u64 = 256 * 1024;

fn log(msg: &str) {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let path = dir.join("app.log");
            // 简单的单备份轮转：超过上限就把当前日志滚到 app.log.1（DW-016）。
            if let Ok(meta) = std::fs::metadata(&path) {
                if meta.len() > LOG_MAX_BYTES {
                    let old = dir.join("app.log.1");
                    let _ = std::fs::remove_file(&old);
                    let _ = std::fs::rename(&path, &old);
                }
            }
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
            {
                let _ = writeln!(f, "{msg}");
            }
        }
    }
}

/// v3 §6.5：全屏游戏/视频时进入安静模式，跳过预取与非必要工作。
unsafe fn is_fullscreen_busy() -> bool {
    let mut state: i32 = 0;
    if SHQueryUserNotificationState(&mut state) == 0 {
        state == QUNS_RUNNING_D3D_FULL_SCREEN || state == QUNS_BUSY
    } else {
        false
    }
}

fn accent_setting() -> i64 {
    let ui = UI.lock().unwrap();
    ui.store
        .as_ref()
        .and_then(|store| store.setting("accent").ok().flatten())
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(0)
        .clamp(0, 1)
}

fn normalized_word(word: &str) -> String {
    word.chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .flat_map(|ch| ch.to_lowercase())
        .collect()
}

/// 口音缓存基名：`data/audio/{us|uk}/{normalized_word}`，扩展名由实际音频格式决定。
fn audio_cache_base(word: &str, accent: i64) -> Option<std::path::PathBuf> {
    let name = normalized_word(word);
    if name.is_empty() {
        return None;
    }
    Some(
        data_dir()?
            .join("audio")
            .join(if accent == 1 { "uk" } else { "us" })
            .join(name),
    )
}

/// 查找已存在的缓存文件（`.mp3` / `.wav` 都算命中），避免因格式变化重复下载。
fn existing_audio_cache(word: &str, accent: i64) -> Option<std::path::PathBuf> {
    let base = audio_cache_base(word, accent)?;
    ["mp3", "wav"]
        .into_iter()
        .map(|ext| base.with_extension(ext))
        .find(|path| path.is_file())
}

/// 按真实字节判定音频格式与扩展名。
///
/// 有道 `dictvoice` 的 `type=1`（英音）与 `type=2`（美音）都会返回 `audio/mpeg`，
/// 个别词条的 `type=1` 仍返回 WAV；不能按口音假设格式（2026-12-25 实测修正）。
fn audio_extension(data: &[u8]) -> Option<&'static str> {
    if data.len() <= 1024 || data.len() > AUDIO_MAX_BYTES {
        return None;
    }
    if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WAVE" {
        return Some("wav");
    }
    if data.starts_with(b"ID3")
        || (data.len() >= 2 && data[0] == 0xFF && matches!(data[1], 0xFB | 0xF3 | 0xF2 | 0xFA))
    {
        return Some("mp3");
    }
    None
}

/// 读取 HTTP 数值型响应头（状态码、Content-Length 等）。
unsafe fn http_query_number(request: *mut core::ffi::c_void, query: u32) -> Option<u32> {
    let mut value: u32 = 0;
    let mut len = std::mem::size_of::<u32>() as u32;
    let ok = WinHttpQueryHeaders(
        request,
        query | WINHTTP_QUERY_FLAG_NUMBER,
        null(),
        &mut value as *mut u32 as *mut core::ffi::c_void,
        &mut len,
        null_mut(),
    );
    if ok == 0 {
        None
    } else {
        Some(value)
    }
}

/// WinHTTP 拉取有道词典真人发音，3 秒级超时，零外部依赖。
///
/// 只接受 HTTP 200、有长度上限、传输完整（读到流的正常结束且与 Content-Length 一致）的响应（DW-007）。
unsafe fn https_get(host: &str, object: &str) -> Option<Vec<u8>> {
    let session = WinHttpOpen(
        wide("DeskWords").as_ptr(),
        WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
        null(),
        null(),
        0,
    );
    if session.is_null() {
        return None;
    }
    WinHttpSetTimeouts(session, 2500, 2500, 3000, 3000);
    let connect = WinHttpConnect(session, wide(host).as_ptr(), 443, 0);
    if connect.is_null() {
        WinHttpCloseHandle(session);
        return None;
    }
    let request = WinHttpOpenRequest(
        connect,
        wide("GET").as_ptr(),
        wide(object).as_ptr(),
        null(),
        null(),
        null(),
        WINHTTP_FLAG_SECURE,
    );
    if request.is_null() {
        WinHttpCloseHandle(connect);
        WinHttpCloseHandle(session);
        return None;
    }
    let mut body: Option<Vec<u8>> = None;
    if WinHttpSendRequest(request, null(), 0, null(), 0, 0, 0) != 0
        && WinHttpReceiveResponse(request, null_mut()) != 0
    {
        let status_ok = http_query_number(request, WINHTTP_QUERY_STATUS_CODE) == Some(200);
        let content_length = http_query_number(request, WINHTTP_QUERY_CONTENT_LENGTH);
        let length_ok = content_length.is_none_or(|len| (len as usize) <= AUDIO_MAX_BYTES);
        if status_ok && length_ok {
            let mut out: Vec<u8> = Vec::new();
            let mut failed = false;
            loop {
                let mut avail = 0u32;
                if WinHttpQueryDataAvailable(request, &mut avail) == 0 {
                    // 查询可用字节失败是传输错误，不能当成正常结束（DW-007）。
                    failed = true;
                    break;
                }
                if avail == 0 {
                    break;
                }
                let take = avail.min(65536);
                let mut buf = vec![0u8; take as usize];
                let mut read = 0u32;
                if WinHttpReadData(
                    request,
                    buf.as_mut_ptr() as *mut core::ffi::c_void,
                    take,
                    &mut read,
                ) == 0
                    || read == 0
                {
                    failed = true;
                    break;
                }
                out.extend_from_slice(&buf[..read as usize]);
                if out.len() > AUDIO_MAX_BYTES {
                    failed = true;
                    break;
                }
            }
            let complete = !failed
                && !out.is_empty()
                && content_length.is_none_or(|len| out.len() as u32 == len);
            if complete {
                body = Some(out);
            }
        }
    }
    WinHttpCloseHandle(request);
    WinHttpCloseHandle(connect);
    WinHttpCloseHandle(session);
    body
}

const AUDIO_MAX_BYTES: usize = 2 * 1024 * 1024;

fn download_audio(word: &str, accent: i64) -> Option<(Vec<u8>, &'static str)> {
    let name = normalized_word(word);
    if name.is_empty() {
        return None;
    }
    let kind = if accent == 1 { 1 } else { 2 };
    let object = format!("/dictvoice?audio={name}&type={kind}");
    let data = unsafe { https_get("dict.youdao.com", &object) }?;
    let extension = audio_extension(&data)?;
    Some((data, extension))
}

static AUDIO_TMP_SEQ: AtomicUsize = AtomicUsize::new(0);

/// 每次落盘使用唯一的临时文件名，避免预取线程与播放线程写同一份 `.part`（DW-014）。
fn audio_tmp_path(path: &std::path::Path) -> std::path::PathBuf {
    let seq = AUDIO_TMP_SEQ.fetch_add(1, Ordering::SeqCst);
    let stem = path
        .file_stem()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_default();
    let ext = path
        .extension()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_default();
    path.with_file_name(format!("{stem}.{}.{seq}.{ext}.part", std::process::id()))
}

/// 先写唯一临时文件再原子改名，失败时清理临时文件。
fn store_audio_cache(path: &std::path::Path, data: &[u8]) -> bool {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = audio_tmp_path(path);
    if std::fs::write(&tmp, data).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    true
}

/// 缓存文件是否仍像合法音频，且扩展名与实际格式一致
/// （用于区分“文件损坏/格式错配”与“一时播放失败”）。
fn cache_file_valid(path: &std::path::Path) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let Some(extension) = audio_extension(&bytes) else {
        return false;
    };
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|actual| actual.eq_ignore_ascii_case(extension))
}

/// 用 Win32 MCI 播放缓存音频，零外部解码库。
unsafe fn play_mci(path: &std::path::Path) -> bool {
    let path_text = path.to_string_lossy().replace('\\', "\\\\");
    let open_cmd = wide(&format!("open \"{path_text}\" alias word_audio"));
    let play_cmd = wide("play word_audio wait");
    let close_cmd = wide("close word_audio");
    let ok = mciSendStringW(open_cmd.as_ptr(), null_mut(), 0, null_mut()) == 0
        && mciSendStringW(play_cmd.as_ptr(), null_mut(), 0, null_mut()) == 0;
    mciSendStringW(close_cmd.as_ptr(), null_mut(), 0, null_mut());
    ok
}

/// 切到新词时静默预取当前词音频，按词去重。
fn prefetch_audio(word: &str, accent: i64) {
    if unsafe { is_fullscreen_busy() } {
        return;
    }
    let Some(base) = audio_cache_base(word, accent) else {
        return;
    };
    if existing_audio_cache(word, accent).is_some() {
        return;
    }
    let key = base.to_string_lossy().to_string();
    {
        let mut set = AUDIO_PREFETCHING.lock().unwrap();
        if set.contains(&key) {
            return;
        }
        set.push(key.clone());
    }
    let word = word.to_string();
    std::thread::spawn(move || {
        if let Some((data, extension)) = download_audio(&word, accent) {
            let path = base.with_extension(extension);
            let _ = store_audio_cache(&path, &data);
        }
        let mut set = AUDIO_PREFETCHING.lock().unwrap();
        if let Some(pos) = set.iter().position(|item| item == &key) {
            set.remove(pos);
        }
    });
}

/// 离线 SAPI 兜底朗读。
fn speak_sapi(word: &str) {
    if SPEAKING.swap(true, Ordering::SeqCst) {
        return;
    }
    let word = word.to_string();
    std::thread::spawn(move || {
        unsafe {
            let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            if init.is_err() {
                log(&format!("[tts] CoInitializeEx failed: {init:?}"));
            } else {
                let voice: windows::core::Result<ISpVoice> =
                    CoCreateInstance(&SpVoice, None, CLSCTX_ALL);
                match voice {
                    Ok(voice) => {
                        let text = HSTRING::from(word);
                        if let Err(err) = voice.Speak(&text, 0, None) {
                            log(&format!("[tts] Speak failed: {err}"));
                        }
                    }
                    Err(err) => log(&format!("[tts] CoCreateInstance failed: {err}")),
                }
                CoUninitialize();
            }
        }
        SPEAKING.store(false, Ordering::SeqCst);
    });
}

/// v3 §5：本地缓存 → 联网真人发音（下载并缓存）→ SAPI 兜底。
///
/// 放在独立线程里同步执行，既不会阻塞 UI，也保证 `ISpVoice` 活到朗读结束。
fn speak(word: &str) {
    if unsafe { is_fullscreen_busy() } {
        return;
    }
    let word = word.to_string();
    std::thread::spawn(move || {
        let accent = accent_setting();
        let mut played = false;
        if let Some(base) = audio_cache_base(&word, accent) {
            let mut cached = existing_audio_cache(&word, accent);
            if cached.is_none() {
                if let Some((data, extension)) = download_audio(&word, accent) {
                    let path = base.with_extension(extension);
                    let _ = store_audio_cache(&path, &data);
                }
                cached = existing_audio_cache(&word, accent);
            }
            if let Some(path) = cached {
                played = unsafe { play_mci(&path) };
                if !played && !cache_file_valid(&path) {
                    // 确认缓存损坏或格式错配才删除，下次播放会重新下载（决策 4：不设容量上限）。
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        if !played {
            speak_sapi(&word);
        }
    });
}

const CLIPBOARD_MAX_UNITS: usize = 4096;

/// 在给定 UTF-16 缓冲区里截取到第一个 NUL 为止的文本（DW-006 纯逻辑部分）。
fn clipboard_text_from_units(units: &[u16]) -> String {
    let len = units.iter().position(|&ch| ch == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..len])
}

unsafe fn read_clipboard_text() -> Option<String> {
    if OpenClipboard(null_mut()) == 0 {
        return None;
    }
    let mut text = None;
    if IsClipboardFormatAvailable(CF_UNICODETEXT) != 0 {
        let handle = GetClipboardData(CF_UNICODETEXT);
        if !handle.is_null() {
            // 以实际分配长度为上限，避免不规范剪贴板数据造成越界读取（DW-006）。
            let bytes = GlobalSize(handle);
            if bytes >= 2 {
                let max_units = (bytes / 2).min(CLIPBOARD_MAX_UNITS);
                let pointer = GlobalLock(handle) as *const u16;
                if !pointer.is_null() {
                    let units = std::slice::from_raw_parts(pointer, max_units);
                    text = Some(clipboard_text_from_units(units));
                    GlobalUnlock(handle);
                }
            }
        }
    }
    CloseClipboard();
    text
}

/// 等待用户松开 Ctrl / Alt，否则合成的 Ctrl+C 会被当成热键组合。
unsafe fn wait_modifiers_released() {
    for _ in 0..50 {
        let control_down = (GetAsyncKeyState(VK_CONTROL_BYTE as i32) as u16 & 0x8000) != 0;
        let alt_down = (GetAsyncKeyState(VK_MENU_BYTE as i32) as u16 & 0x8000) != 0;
        if !control_down && !alt_down {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// 模拟 Ctrl+C 取得当前选中文本。
///
/// 会覆盖用户现有剪贴板内容且不恢复（ADR-004 决策 1：剪贴板不恢复）。
unsafe fn capture_selection() -> Option<String> {
    wait_modifiers_released();

    let before = GetClipboardSequenceNumber();
    keybd_event(VK_CONTROL_BYTE, 0, 0, 0);
    keybd_event(VK_C_BYTE, 0, 0, 0);
    keybd_event(VK_C_BYTE, 0, KEYEVENTF_KEYUP, 0);
    keybd_event(VK_CONTROL_BYTE, 0, KEYEVENTF_KEYUP, 0);

    // 等剪贴板真的变化（最多 600 ms），避免读到上一次的内容。
    for _ in 0..30 {
        if GetClipboardSequenceNumber() != before {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    if GetClipboardSequenceNumber() == before {
        log("[capture] clipboard did not change");
        return None;
    }
    read_clipboard_text()
}

fn normalize_selection(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.contains(char::is_whitespace) {
        return None;
    }
    let cleaned: String = trimmed
        .trim_matches(|c: char| !c.is_alphabetic() && c != '\'' && c != '-')
        .to_string();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned.to_lowercase())
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 动画专用单调时钟（毫秒）：基于 `Instant`（Windows 上为 QPC），不受系统时间同步或手动改时影响；
/// 不改变 SQLite/日志使用 `now_ms()`/`now_secs()` 的业务时间语义（DW-022）。
fn anim_now_ms() -> i64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_millis() as i64
}

fn today_days() -> i64 {
    now_secs() / 86_400
}

fn wide(text: &str) -> Vec<u16> {
    let mut v: Vec<u16> = text.encode_utf16().collect();
    v.push(0);
    v
}

/// 从 exe 内嵌资源加载应用图标（build.rs 写入的资源 ID 为 1）；资源缺失时返回空句柄。
/// `1 as *const u16` 是 Win32 `MAKEINTRESOURCEW(1)` 的资源 ID 编码，clippy 会误判为悬挂指针。
#[allow(clippy::manual_dangling_ptr)]
unsafe fn load_app_icon(instance: HINSTANCE) -> HICON {
    LoadIconW(instance, 1 as *const u16)
}

fn open_store() -> Option<Store> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?.join("data");
    std::fs::create_dir_all(&dir).ok()?;
    let progress = dir.join("deskwords.db");
    let content = dir.join("content.db");
    let legacy_backup = dir.join("deskwords.legacy.db");
    if let Err(err) = ensure_database_layout(&dir, &progress, &content, &legacy_backup) {
        log(&format!("[db] layout failed: {err}"));
        return None;
    }
    let mut store = match Store::open(&progress, &content) {
        Ok(store) => store,
        Err(err) => {
            // 包括来自更新版本的数据库被拒绝打开（DW-020），保留日志便于定位。
            log(&format!("[db] open failed: {err}"));
            return None;
        }
    };
    if store.word_count().unwrap_or(0) == 0 {
        log("[db] content database is empty");
        return None;
    }
    if let Err(err) = store.ensure_enabled_books() {
        log(&format!("[db] ensure_enabled_books failed: {err}"));
    }
    Some(store)
}

fn content_identity_on_disk(content: &std::path::Path) -> Option<(String, String)> {
    ContentStore::open_read_only(content).ok()?.identity().ok()
}

fn current_content_identity(dir: &std::path::Path) -> Option<(String, String)> {
    if let Some(identity) = UI
        .lock()
        .unwrap()
        .store
        .as_ref()
        .and_then(|store| store.content_identity().ok())
    {
        return Some(identity);
    }
    content_identity_on_disk(&dir.join("content.db"))
}

fn publish_part(part: &std::path::Path, target: &std::path::Path) -> Result<(), String> {
    if target.exists() {
        std::fs::remove_file(target)
            .map_err(|err| format!("remove {}: {err}", target.display()))?;
    }
    std::fs::rename(part, target)
        .map_err(|err| format!("rename {} -> {}: {err}", part.display(), target.display()))
}

/// 保证 `content.db` + `deskwords.db` 双库就绪：
/// - 旧版单库（内容与进度同文件）一次性拆分，原库先复制为 `deskwords.legacy.db`；
/// - 缺少内容库且无进度时，用内置样例词引导开发环境（正式包始终携带 content.db）；
/// - 其它“内容库或进度库单独缺失”的情况拒绝启动并保留日志，避免静默丢数据。
fn ensure_database_layout(
    dir: &std::path::Path,
    progress: &std::path::Path,
    content: &std::path::Path,
    legacy_backup: &std::path::Path,
) -> Result<(), String> {
    if content.is_file() && progress.is_file() {
        return Ok(());
    }
    let legacy_progress = progress.is_file() && is_legacy_database(progress);
    let legacy_source = if legacy_progress {
        Some(progress.to_path_buf())
    } else if !progress.is_file() && legacy_backup.is_file() && is_legacy_database(legacy_backup) {
        Some(legacy_backup.to_path_buf())
    } else {
        None
    };
    let pid = std::process::id();
    if let Some(legacy) = legacy_source {
        log(&format!(
            "[db] splitting legacy database {}",
            legacy.display()
        ));
        let progress_part = dir.join(format!("deskwords.progress-{pid}.part"));
        let _ = std::fs::remove_file(&progress_part);
        if content.is_file() {
            let identity = content_identity_on_disk(content)
                .ok_or_else(|| "content.db is not readable".to_string())?;
            extract_legacy_progress(&legacy, &identity, &progress_part)
                .map_err(|err| format!("extract legacy progress: {err}"))?;
        } else {
            let content_part = dir.join(format!("content-{pid}.part"));
            let _ = std::fs::remove_file(&content_part);
            migrate_legacy_database(&legacy, &content_part, &progress_part)
                .map_err(|err| format!("split legacy database: {err}"))?;
            publish_part(&content_part, content)?;
        }
        if legacy_progress {
            std::fs::copy(progress, legacy_backup)
                .map_err(|err| format!("keep legacy backup {}: {err}", legacy_backup.display()))?;
            std::fs::remove_file(progress)
                .map_err(|err| format!("remove legacy progress: {err}"))?;
        }
        publish_part(&progress_part, progress)?;
        log("[db] legacy database split complete");
        return Ok(());
    }
    if !content.is_file() {
        if progress.is_file() {
            return Err(format!(
                "{} 存在但 {} 缺失；请从备份恢复或重新解压完整包",
                progress.display(),
                content.display()
            ));
        }
        // 开发环境引导：正式便携包始终携带 content.db。
        let mut bootstrap = ContentStore::create(content)
            .map_err(|err| format!("create bootstrap content db: {err}"))?;
        bootstrap
            .seed(SAMPLE_WORDS)
            .map_err(|err| format!("seed bootstrap content db: {err}"))?;
        bootstrap
            .refresh_meta()
            .map_err(|err| format!("finalize bootstrap content db: {err}"))?;
        log("[db] bootstrapped content.db from sample words");
    }
    Ok(())
}

fn data_dir() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.join("data"))
}

/// 把一个候选数据库文件校验通过后才发布为正式备份（DW-009）。
fn backup_file_valid(path: &std::path::Path) -> bool {
    path.is_file() && matches!(verify_progress_file(path), Ok(true))
}

/// 用候选库文件替换正式数据库（DW-001 回滚路径）：
/// 复制到唯一临时文件 → 校验 → 同目录原子改名 → 复验目标。
///
/// 用复制而不是移动候选文件，保证 pre-restore 快照不会被一次回滚消耗掉。
fn replace_database_from(
    database: &std::path::Path,
    candidate: &std::path::Path,
    staging: &std::path::Path,
) -> bool {
    if std::fs::copy(candidate, staging).is_err() {
        let _ = std::fs::remove_file(staging);
        return false;
    }
    if !backup_file_valid(staging) {
        let _ = std::fs::remove_file(staging);
        return false;
    }
    if std::fs::rename(staging, database).is_err() {
        let _ = std::fs::remove_file(staging);
        return false;
    }
    backup_file_valid(database)
}

/// 把当前数据库复制到 data\backups。保留最近 7 份自动备份，手动导出不受影响。
///
/// 先复制到 `.part` 临时文件并校验，成功后才原子改名为 `.db`（DW-009）。
fn backup_now(tag: &str) -> Option<std::path::PathBuf> {
    let dir = data_dir()?;
    let database = dir.join("deskwords.db");
    if !database.is_file() {
        return None;
    }
    let backups = dir.join("backups");
    std::fs::create_dir_all(&backups).ok()?;
    let destination = backups.join(format!("deskwords-{tag}.db"));
    let part = backups.join(format!("deskwords-{tag}.db.part"));
    if std::fs::copy(&database, &part).is_err() {
        let _ = std::fs::remove_file(&part);
        return None;
    }
    if !backup_file_valid(&part) {
        let _ = std::fs::remove_file(&part);
        return None;
    }
    if std::fs::rename(&part, &destination).is_err() {
        let _ = std::fs::remove_file(&part);
        return None;
    }
    prune_backups(&backups);
    Some(destination)
}

/// 备份上限：自动 7、手动 10、恢复前 3，总计 20；超出按修改时间删最旧。
const KEEP_DAY_BACKUPS: usize = 7;
const KEEP_MANUAL_BACKUPS: usize = 10;
const KEEP_PRE_RESTORE_BACKUPS: usize = 3;
const MAX_BACKUPS: usize = 20;

fn backup_kind(name: &str) -> &'static str {
    if name.starts_with("deskwords-day-") {
        "自动"
    } else if name.starts_with("deskwords-manual-") {
        "手动"
    } else if name.starts_with("deskwords-pre-restore-") {
        "恢复前"
    } else {
        "备份"
    }
}

fn backup_keep_limit(name: &str) -> usize {
    match backup_kind(name) {
        "自动" => KEEP_DAY_BACKUPS,
        "手动" => KEEP_MANUAL_BACKUPS,
        "恢复前" => KEEP_PRE_RESTORE_BACKUPS,
        _ => MAX_BACKUPS,
    }
}

fn backup_mtime(entry: &std::fs::DirEntry) -> u64 {
    entry
        .metadata()
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn prune_backups(dir: &std::path::Path) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    // (修改时间, 文件名, 路径)，按时间新→旧排序。
    let mut files: Vec<(u64, String, std::path::PathBuf)> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("db") {
                return None;
            }
            let name = path.file_name()?.to_string_lossy().to_string();
            Some((backup_mtime(&entry), name, path))
        })
        .collect();
    files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    let mut per_kind: std::collections::HashMap<&'static str, usize> =
        std::collections::HashMap::new();
    let mut doomed: Vec<std::path::PathBuf> = Vec::new();
    let mut survivors: Vec<(u64, String, std::path::PathBuf)> = Vec::new();
    for (stamp, name, path) in files {
        let kind = backup_kind(&name);
        let seen = per_kind.entry(kind).or_insert(0);
        *seen += 1;
        if *seen > backup_keep_limit(&name) {
            doomed.push(path);
        } else {
            survivors.push((stamp, name, path));
        }
    }
    // 总数仍超限时，从幸存者里最旧的一份开始删（survivors 已按新→旧排序）。
    let excess = survivors.len().saturating_sub(MAX_BACKUPS);
    for (_, _, path) in survivors.into_iter().rev().take(excess) {
        doomed.push(path);
    }

    for path in doomed {
        let _ = std::fs::remove_file(path);
    }
}

fn roots_text(details: &CardDetails) -> String {
    let mut roots = String::new();
    for (index, root) in details.roots.iter().take(2).enumerate() {
        if index > 0 {
            roots.push('\n');
        }
        roots.push_str(&format!("{} = {}", root.key, root.meaning));
        if !root.origin.is_empty() {
            roots.push_str(&format!("（{}）", root.origin));
        }
    }
    if roots.trim().is_empty() {
        roots.push_str("（无）");
    }
    roots
}

/// 展开态允许的最大逻辑高度：卡片所在显示器工作区高度 − 24 px 安全边距（DW-010）。
fn expanded_height_limit(work_height_px: i32, scale: i32) -> i32 {
    (lpx_at(scale, work_height_px.max(1)) - 24).max(1)
}

/// 把作答区收进窗口可视高度：保证 `footer_y + 48 + 底部留白 <= height`（DW-010 复审）。
fn fit_footer_into_height(height: i32, footer_y: i32) -> i32 {
    footer_y.min(height - 48 - CARD_TOP_PAD).max(0)
}

/// 绘制期作答区顶部：平时等于布局的 `footer_y`；展开动画期间贴当前窗口底边并随高度下移（动画复审）。
fn footer_top_for_window(layout_footer_y: i32, window_logical_h: i32, footer_dy: i32) -> i32 {
    layout_footer_y.min((window_logical_h - 48 - CARD_TOP_PAD).max(0)) + footer_dy
}

unsafe fn card_work_area() -> RECT {
    let hwnd = CARD_HWND.load(Ordering::SeqCst);
    if hwnd != 0 {
        window_work_area(hwnd as HWND)
    } else {
        primary_work_area()
    }
}

unsafe fn compute_layout(card: Option<&WordCard>, details: &CardDetails) -> CardLayout {
    let dc = CreateCompatibleDC(null_mut());
    let spelling = card
        .as_ref()
        .map(|card| card.spelling.as_str())
        .unwrap_or("没有待学单词");
    let (card_w, _) = card_word_metrics(dc, spelling);
    CARD_WIDTH_LOGICAL.store(card_w as isize, Ordering::SeqCst);
    let pad = CARD_PAD;
    let width = card_w - 2 * pad;

    let serif = cached_font(&FONT_SERIF, -17, 400, "Georgia");
    let zh = cached_font(&FONT_CARD_ZH, -16, 500, "Microsoft YaHei UI");
    // 正文统一左边界 x = pad + 48（与词性列双轴对齐）
    let body_width = width - 48;

    let definition_owned = clean_text(&details.definition);
    let definition = if definition_owned.trim().is_empty() {
        "（无）"
    } else {
        definition_owned.as_str()
    };
    let mut def_h = 0;
    for (pos, gloss) in parse_translation_lines(definition).iter().take(5) {
        def_h += definition_line_height(dc, serif, pos, gloss, width);
    }
    let def_h = def_h.clamp(28, 168);

    let roots = roots_text(details);
    let roots_h = measure_text_height(dc, zh, &roots, body_width).clamp(26, 44);

    let (ex1_h, ex1_zh_h) = match details.examples.first() {
        Some(first) => (
            measure_text_height(dc, serif, &first.english, body_width).clamp(26, 44),
            measure_text_height(dc, zh, &first.chinese, body_width).clamp(24, 44),
        ),
        None => (26, 0),
    };

    // 收起态最多 5 行核心释义，超出不提示；高度随实际行数线性增长
    let translation = card
        .map(|card| clean_text(&card.translation))
        .unwrap_or_default();
    let total_lines = parse_translation_lines(&translation).len();
    let collapsed_visible = total_lines.min(CARD_COLLAPSED_LINES_MAX);
    let collapsed_height = CARD_COLLAPSED_BASE_H + CARD_ROW_H * collapsed_visible as i32;

    // 展开态按实际行数排布，但总高度不得超过卡片所在显示器工作区可用高度（留 24px 安全边距）
    let work = card_work_area();
    let max_expanded_h = expanded_height_limit(work.bottom - work.top, scale_permille());
    let mut expanded_visible = total_lines.max(1);
    let (
        mut height,
        mut rule1,
        mut def_label,
        mut def_y,
        mut rule2,
        mut roots_label,
        mut roots_y,
        mut rule3,
        mut ex_label,
        mut ex1_y,
        mut ex1_zh_y,
        mut rule4,
        mut footer_y,
    );
    loop {
        rule1 = CARD_TRANS_Y + CARD_ROW_H * expanded_visible as i32 + 24;
        def_label = rule1 + 10;
        def_y = def_label + 24;
        rule2 = def_y + def_h + 16;
        roots_label = rule2 + 8;
        roots_y = roots_label + 24;
        rule3 = roots_y + roots_h + 16;
        ex_label = rule3 + 8;
        ex1_y = ex_label + 24;
        ex1_zh_y = ex1_y + ex1_h + 4;
        rule4 = ex1_zh_y + ex1_zh_h.max(26) + 16;
        // 详情末尾 → 16 → 底部工具行（36）→ 12 → 作答按钮（48）→ 底部留白 36。
        footer_y = rule4 + 16 + FOOTER_META_H + FOOTER_META_GAP;
        height = footer_y + 48 + CARD_TOP_PAD;
        if height <= max_expanded_h || expanded_visible <= 1 {
            break;
        }
        expanded_visible -= 1;
    }
    // 最小布局仍高于工作区时也不允许越界：高度钳制在可用高度内，
    // 同时把作答区上移收进可视范围（DW-010 复审）。
    if height > max_expanded_h {
        height = max_expanded_h;
        footer_y = fit_footer_into_height(height, footer_y);
    }

    DeleteDC(dc);
    CardLayout {
        height,
        collapsed_height,
        collapsed_visible,
        expanded_visible,
        rule1,
        def_label,
        def_y,
        def_h,
        rule2,
        roots_label,
        roots_y,
        roots_h,
        rule3,
        ex_label,
        ex1_y,
        ex1_h,
        ex1_zh_y,
        ex1_zh_h,
        rule4,
        footer_y,
    }
}

/// 数据库恢复后整体换了一份数据，当日会话必须全部失效重建（DW-004）。
fn invalidate_session_queue(ui: &mut Ui) {
    ui.queue.clear();
    ui.reinforced.clear();
    ui.last_answer = None;
    ui.queue_day = i64::MIN;
}

/// 设置变更（词书 / 每日额度）后的当日队列对账（DW-004 复审）。
///
/// 与数据库恢复不同：设置变化只影响“哪些新词允许进入今日队列”，
/// 已作答、当日回炉（不认识 / 模糊）的卡片必须保留原有排位与单日巩固记录，
/// 否则会在重建后提前重新出现或重复触发巩固。因此按新设置重新查询当日集合，
/// 以原队列顺序过滤后，再把新允许的词补到队尾。
fn reconcile_session_queue(ui: &mut Ui) {
    let today = today_days();
    let fresh: VecDeque<String> = ui
        .store
        .as_ref()
        .and_then(|store| store.session_words(today).ok())
        .map(VecDeque::from)
        .unwrap_or_default();
    if ui.queue_day != today {
        // 跨天：按新设置整体重建
        ui.reinforced.clear();
        ui.last_answer = None;
        ui.queue = fresh;
        ui.queue_day = today;
        return;
    }
    let allowed: HashSet<String> = fresh.iter().cloned().collect();
    let mut rebuilt: VecDeque<String> = ui
        .queue
        .iter()
        .filter(|spelling| allowed.contains(*spelling))
        .cloned()
        .collect();
    let mut seen: HashSet<String> = rebuilt.iter().cloned().collect();
    for spelling in fresh {
        if seen.insert(spelling.clone()) {
            rebuilt.push_back(spelling);
        }
    }
    ui.reinforced.retain(|spelling| rebuilt.contains(spelling));
    ui.queue = rebuilt;
}

fn refresh(ui: &mut Ui) {
    let today = today_days();
    if ui.queue_day != today {
        ui.queue_day = today;
        ui.reinforced.clear();
        ui.queue = ui
            .store
            .as_ref()
            .and_then(|store| store.session_words(today).ok())
            .map(VecDeque::from)
            .unwrap_or_default();
    }
    let store = ui.store.as_ref();
    ui.due = store
        .map(|store| store.due_count(today).unwrap_or(0))
        .unwrap_or(0);
    ui.daily_limit = store
        .and_then(|store| store.daily_new_limit().ok())
        .unwrap_or(20);
    ui.daily_done = store
        .and_then(|store| store.new_words_today(today).ok())
        .unwrap_or(0);
    ui.streak = store
        .and_then(|store| store.stats(today).ok())
        .map(|stats| stats.streak)
        .unwrap_or(0);
    ui.card = ui
        .queue
        .front()
        .and_then(|spelling| store.and_then(|store| store.find_word(spelling).ok().flatten()));
    ui.details = match (ui.card.as_ref(), ui.store.as_ref()) {
        (Some(card), Some(store)) => store.card_details(card.id).ok(),
        _ => None,
    };
    let details = ui.details.clone().unwrap_or_default();
    let layout = unsafe { compute_layout(ui.card.as_ref(), &details) };
    EXPANDED_TARGET.store(layout.height as isize, Ordering::SeqCst);
    COLLAPSED_TARGET.store(layout.collapsed_height as isize, Ordering::SeqCst);
    FOOTER_Y.store(layout.footer_y as isize, Ordering::SeqCst);
    ui.layout = Some(layout);
}

unsafe fn animations_enabled() -> bool {
    let mut enabled: i32 = 1;
    SystemParametersInfoW(
        SPI_GETCLIENTAREAANIMATION,
        0,
        &mut enabled as *mut i32 as *mut core::ffi::c_void,
        0,
    );
    enabled != 0
}

fn scale_permille() -> i32 {
    UI_SCALE.load(Ordering::SeqCst) as i32
}

fn expanded_target() -> i32 {
    EXPANDED_TARGET.load(Ordering::SeqCst) as i32
}

fn collapsed_target() -> i32 {
    COLLAPSED_TARGET.load(Ordering::SeqCst) as i32
}

fn spx(value: i32) -> i32 {
    (value * scale_permille() + 500) / 1000
}

/// 自绘对话框按自身窗口的 DPI 换算；卡片仍用全局 `UI_SCALE`。
unsafe fn window_scale(hwnd: HWND) -> i32 {
    let dpi = GetDpiForWindow(hwnd);
    if dpi >= 96 {
        (dpi as i32 * 1000 / 96).clamp(1000, 3000)
    } else {
        1000
    }
}

fn spx_at(scale: i32, logical: i32) -> i32 {
    (logical * scale + 500) / 1000
}

fn lpx_at(scale: i32, physical: i32) -> i32 {
    physical * 1000 / scale
}

/// 鼠标消息的物理坐标 → 对话框逻辑坐标。
unsafe fn dialog_point(hwnd: HWND, lparam: LPARAM) -> (i32, i32) {
    let scale = window_scale(hwnd);
    (
        lpx_at(scale, (lparam & 0xFFFF) as i16 as i32),
        lpx_at(scale, ((lparam >> 16) & 0xFFFF) as i16 as i32),
    )
}

/// 卡片鼠标物理坐标 → 逻辑坐标（v3 §7.1：统一使用窗口所在显示器的 DPI）。
unsafe fn card_point(hwnd: HWND, lparam: LPARAM) -> (i32, i32) {
    let scale = window_scale(hwnd);
    (
        lpx_at(scale, (lparam & 0xFFFF) as i16 as i32),
        lpx_at(scale, ((lparam >> 16) & 0xFFFF) as i16 as i32),
    )
}

/// 对话框尺寸与位置：以主卡片为锚居中；能完全放进卡片时严格限制在卡片内，
/// 否则限制在卡片所在屏幕的工作区内，避免越界或跑到另一块屏幕。
unsafe fn dialog_position_for_card(
    hwnd: HWND,
    logical_width: i32,
    logical_height: i32,
) -> (i32, i32, i32, i32) {
    let card = CARD_HWND.load(Ordering::SeqCst) as HWND;
    let scale = if !card.is_null() {
        window_scale(card)
    } else if !hwnd.is_null() {
        window_scale(hwnd)
    } else {
        scale_permille()
    };
    let width = spx_at(scale, logical_width);
    let height = spx_at(scale, logical_height);
    let mut card_rect: RECT = zeroed();
    let work = if !card.is_null() && GetWindowRect(card, &mut card_rect) != 0 {
        window_work_area(card)
    } else {
        window_work_area(hwnd)
    };
    let (cx, cy, area) = if !card.is_null() && card_rect.right > card_rect.left {
        (
            card_rect.left + (card_rect.right - card_rect.left - width) / 2,
            card_rect.top + (card_rect.bottom - card_rect.top - height) / 2,
            if width <= card_rect.right - card_rect.left
                && height <= card_rect.bottom - card_rect.top
            {
                card_rect
            } else {
                work
            },
        )
    } else {
        (
            work.left + (work.right - work.left - width) / 2,
            work.top + (work.bottom - work.top - height) / 2,
            work,
        )
    };
    let x = cx.clamp(area.left, (area.right - width).max(area.left));
    let y = cy.clamp(area.top, (area.bottom - height).max(area.top));
    (x, y, width, height)
}

/// 按对话框自己的 DPI 设定尺寸，并锚定到主卡片范围。
unsafe fn apply_dialog_metrics(hwnd: HWND, logical_width: i32, logical_height: i32) {
    let (x, y, width, height) = dialog_position_for_card(hwnd, logical_width, logical_height);
    SetWindowPos(
        hwnd,
        null_mut(),
        x,
        y,
        width,
        height,
        SWP_NOZORDER | SWP_NOACTIVATE,
    );
    InvalidateRect(hwnd, null(), 1);
}

/// 标题拖动：跟随光标，但不允许把窗口拖出所在屏幕的工作区。
unsafe fn move_dialog(hwnd: HWND, cx: i32, cy: i32, wx: i32, wy: i32) {
    let mut point: POINT = zeroed();
    if GetCursorPos(&mut point) == 0 {
        return;
    }
    let mut rect: RECT = zeroed();
    if GetWindowRect(hwnd, &mut rect) == 0 {
        return;
    }
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    let work = window_work_area(hwnd);
    let x = (wx + point.x - cx).clamp(work.left, (work.right - width).max(work.left));
    let y = (wy + point.y - cy).clamp(work.top, (work.bottom - height).max(work.top));
    SetWindowPos(
        hwnd,
        null_mut(),
        x,
        y,
        0,
        0,
        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
    );
}

fn ease_out_cubic(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u * u
}

fn smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// 临界阻尼弹簧（ζ=1）解析解单步：任意帧间隔下稳定，不会出现大步长反向抖动（DW-021）。
///
/// 令 `y = x - target`、`b = v + ω·y`、`e = e^{-ω·dt}`，则
/// `x' = target + (y + b·dt)·e`、`v' = (v - ω·b·dt)·e`；越过目标时吸附归零。
fn spring_step(x: f32, v: f32, target: f32, dt: f32) -> (f32, f32) {
    debug_assert!(
        (SPRING_ZETA - 1.0).abs() < f32::EPSILON,
        "analytic step assumes critical damping (zeta = 1)"
    );
    let dt = dt.clamp(0.001, 0.25);
    let omega = SPRING_OMEGA;
    let y = x - target;
    let b = v + omega * y;
    let e = (-omega * dt).exp();
    let mut next_x = target + (y + b * dt) * e;
    let mut next_v = (v - omega * b * dt) * e;
    if (target - x).abs() > 1e-6 && (next_x - target) * (x - target) < 0.0 {
        next_x = target;
        next_v = 0.0;
    }
    (next_x.clamp(0.0, 1.0), next_v)
}

/// 仅当从完整收起态开始新一轮展开时，才按当前屏幕空间重新选择展开方向；
/// 连续动画（含中途反向）沿用原锚点，避免运动支点突然切换（DW-023）。
fn should_reselect_anchor(progress_milli: isize, velocity: f32, expanding: bool) -> bool {
    expanding && progress_milli == 0 && velocity.abs() < 0.02
}

/// 分阶段显现进度：`t` 在 `[start, end]` 之间从 0 平滑到 1。
fn reveal_progress(t: f32, start: f32, end: f32) -> f32 {
    if end <= start {
        return if t >= end { 1.0 } else { 0.0 };
    }
    smoothstep(((t - start) / (end - start)).clamp(0.0, 1.0))
}

/// 显现阶段的轻微位移：起始落后 `distance` 逻辑 px，到 `end` 归零。
fn reveal_offset(t: f32, start: f32, end: f32, distance: i32) -> i32 {
    ((1.0 - reveal_progress(t, start, end)) * distance as f32).round() as i32
}

/// 释义行的显现透明度：原收起态行常显；新增行按行错峰渐显；
/// 极小工作区下展开态行数少于收起态时，多余行随进度渐隐（动画复审）。
fn translation_row_alpha(
    t: f32,
    index: usize,
    collapsed_visible: usize,
    expanded_visible: usize,
) -> f32 {
    let t = t.clamp(0.0, 1.0);
    match (index < collapsed_visible, index < expanded_visible) {
        (true, true) => 1.0,
        (false, true) => {
            let start = (0.20 + (index - collapsed_visible) as f32 * 0.04).min(0.55);
            reveal_progress(t, start, start + 0.25)
        }
        (true, false) => {
            let start = 0.30 + (index - expanded_visible) as f32 * 0.03;
            1.0 - reveal_progress(t, start, start + 0.25)
        }
        (false, false) => 0.0,
    }
}

/// 省略号显现进度：末行是新增行时跟随该行渐显；末行是收起态已有行时独立短淡入（0.55–0.80）；
/// 不再使用 `t > 0.5` 硬切（DW-024）。
fn ellipsis_alpha(
    t: f32,
    index: usize,
    collapsed_visible: usize,
    expanded_visible: usize,
    line_count: usize,
) -> f32 {
    if index + 1 != expanded_visible || line_count <= expanded_visible {
        return 0.0;
    }
    if index >= collapsed_visible {
        translation_row_alpha(t, index, collapsed_visible, expanded_visible)
    } else {
        reveal_progress(t, 0.55, 0.80)
    }
}

/// 展开动画的窗口矩形（物理像素）。///
/// 视觉锚点规则（统一上下展开）：词头跟随**卡片顶边**，其相对顶边的偏移只由进度 `t` 决定
/// （36 → 84 逻辑 px），不随展开方向变化；窗口矩形按 `expand_down` 固定顶边（向下生长）
/// 或固定底边（向上生长）。向上展开时词头随顶边上移是卡片整体位移，而非额外的内部跳变。
fn expand_frame_geometry(
    base: RECT,
    width: i32,
    collapsed_h: i32,
    expanded_h: i32,
    t: f32,
    expand_down: bool,
) -> RECT {
    let t = t.clamp(0.0, 1.0);
    let height = collapsed_h + ((expanded_h - collapsed_h) as f32 * t).round() as i32;
    let top = if expand_down {
        base.top
    } else {
        base.bottom - height
    };
    RECT {
        left: base.left,
        top,
        right: base.left + width,
        bottom: top + height,
    }
}

unsafe fn start_hover_edge(hwnd: HWND, target: isize) {
    if HOVER_EDGE_TARGET.load(Ordering::SeqCst) == target {
        return;
    }
    HOVER_EDGE_TARGET.store(target, Ordering::SeqCst);
    HOVER_EDGE_START.store(anim_now_ms() as usize, Ordering::SeqCst);
    SetTimer(hwnd, TIMER_HOVER_EDGE, 16, None);
}

unsafe fn tick_hover_edge(hwnd: HWND) {
    let from = HOVER_EDGE_ANIM.load(Ordering::SeqCst);
    let to = HOVER_EDGE_TARGET.load(Ordering::SeqCst);
    let elapsed = (anim_now_ms() - HOVER_EDGE_START.load(Ordering::SeqCst) as i64).max(0) as f32;
    let t = (elapsed / HOVER_EDGE_MS as f32).clamp(0.0, 1.0);
    let eased = ease_out_cubic(t);
    let value = (from as f32 + (to - from) as f32 * eased).round() as isize;
    HOVER_EDGE_ANIM.store(value, Ordering::SeqCst);
    InvalidateRect(hwnd, null(), 1);
    if t >= 1.0 {
        KillTimer(hwnd, TIMER_HOVER_EDGE);
    }
}

fn anim_expanded() -> f32 {
    EXPAND_ANIM.load(Ordering::SeqCst) as f32 / 1000.0
}

fn expand_velocity() -> f32 {
    f32::from_bits(EXPAND_VELOCITY_BITS.load(Ordering::SeqCst))
}

fn set_expand_velocity(value: f32) {
    EXPAND_VELOCITY_BITS.store(value.to_bits(), Ordering::SeqCst);
}

unsafe fn window_work_area(hwnd: HWND) -> RECT {
    let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
    let mut info: MONITORINFO = zeroed();
    info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    if GetMonitorInfoW(monitor, &mut info) == 0 {
        return primary_work_area();
    }
    info.rcWork
}

unsafe fn should_expand_down(hwnd: HWND) -> bool {
    let mut rect: RECT = zeroed();
    if GetWindowRect(hwnd, &mut rect) == 0 {
        return false;
    }
    let work = window_work_area(hwnd);
    let delta = spx(expanded_target()) - spx(collapsed_target());
    let above = rect.top - work.top;
    let below = work.bottom - rect.bottom;
    if above >= delta {
        false
    } else if below >= delta {
        true
    } else {
        below > above
    }
}

unsafe fn set_expanded(hwnd: HWND, expanded: bool) {
    let target = if expanded { 1000 } else { 0 };
    EXPANDED.store(if expanded { 1 } else { 0 }, Ordering::SeqCst);
    if should_reselect_anchor(
        EXPAND_ANIM.load(Ordering::SeqCst),
        expand_velocity(),
        expanded,
    ) {
        EXPAND_DOWN.store(should_expand_down(hwnd), Ordering::SeqCst);
    }
    if !animations_enabled() {
        KillTimer(hwnd, TIMER_ANIM);
        EXPAND_ANIM.store(target, Ordering::SeqCst);
        ANIM_TARGET.store(target, Ordering::SeqCst);
        set_expand_velocity(0.0);
        ANIM_LAST_MS.store(anim_now_ms() as usize, Ordering::SeqCst);
        let height = if expanded {
            spx(expanded_target())
        } else {
            spx(collapsed_target())
        };
        let mut rect: RECT = zeroed();
        if GetWindowRect(hwnd, &mut rect) != 0 {
            let work = window_work_area(hwnd);
            let width = spx(card_width());
            let desired_top = if EXPAND_DOWN.load(Ordering::SeqCst) {
                rect.top
            } else {
                rect.bottom - height
            };
            let max_top = (work.bottom - height).max(work.top);
            let top = desired_top.clamp(work.top, max_top);
            let max_left = (work.right - width).max(work.left);
            let left = rect.left.clamp(work.left, max_left);
            SetWindowPos(
                hwnd,
                null_mut(),
                left,
                top,
                width,
                height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        InvalidateRect(hwnd, null(), 1);
        return;
    }
    // 弹簧模型：中途反向只改目标，保留当前进度与速度，避免“先停顿再反向”（动画复审）。
    let current_target = ANIM_TARGET.load(Ordering::SeqCst) as f32 / 1000.0;
    if (current_target - (target as f32 / 1000.0)).abs() < 0.0005 {
        return;
    }
    ANIM_TARGET.store(target, Ordering::SeqCst);
    ANIM_LAST_MS.store(anim_now_ms() as usize, Ordering::SeqCst);
    SetTimer(hwnd, TIMER_ANIM, 16, None);
}

unsafe fn start_word_slide(hwnd: HWND) {
    if !animations_enabled() {
        ANSWER_OFFSET.store(0, Ordering::SeqCst);
        return;
    }
    ANSWER_OFFSET.store(80, Ordering::SeqCst);
    ANSWER_START.store(anim_now_ms() as usize, Ordering::SeqCst);
    SetTimer(hwnd, TIMER_ANSWER, 16, None);
}

unsafe fn tick_word_slide(hwnd: HWND) {
    let elapsed = (anim_now_ms() - ANSWER_START.load(Ordering::SeqCst) as i64).max(0) as f32;
    let t = (elapsed / ANSWER_MS as f32).clamp(0.0, 1.0);
    let eased = ease_out_cubic(t);
    let offset = (80.0 * (1.0 - eased)).round() as isize;
    ANSWER_OFFSET.store(offset, Ordering::SeqCst);
    if ANSWER_HEIGHT_ANIM.load(Ordering::SeqCst) {
        // 高度与词头同步缓动，避免换词瞬间窗口猛缩一截。
        let from = ANSWER_FROM_H.load(Ordering::SeqCst) as f32;
        let to = ANSWER_TO_H.load(Ordering::SeqCst) as f32;
        let height = (from + (to - from) * eased).round() as i32;
        set_card_height(hwnd, height);
    }
    InvalidateRect(hwnd, null(), 1);
    if t >= 1.0 {
        if ANSWER_HEIGHT_ANIM.load(Ordering::SeqCst) {
            set_card_height(hwnd, ANSWER_TO_H.load(Ordering::SeqCst) as i32);
            ANSWER_HEIGHT_ANIM.store(false, Ordering::SeqCst);
        }
        KillTimer(hwnd, TIMER_ANSWER);
    }
}

unsafe fn sync_collapsed_height(hwnd: HWND) {
    if EXPANDED.load(Ordering::SeqCst) != 0 || EXPAND_ANIM.load(Ordering::SeqCst) > 5 {
        return;
    }
    set_card_height(hwnd, collapsed_target());
}

/// 把卡片高度设为给定的逻辑高度：收起态贴底、展开态按 `EXPAND_DOWN` 锚定，均钳制在工作区内。
unsafe fn set_card_height(hwnd: HWND, logical_height: i32) {
    let height = spx(logical_height);
    let mut rect: RECT = zeroed();
    if GetWindowRect(hwnd, &mut rect) == 0 {
        return;
    }
    let work = window_work_area(hwnd);
    let width = spx(card_width());
    let anchor_top = EXPANDED.load(Ordering::SeqCst) != 0 && EXPAND_DOWN.load(Ordering::SeqCst);
    let desired_top = if anchor_top {
        rect.top
    } else {
        rect.bottom - height
    };
    let max_top = (work.bottom - height).max(work.top);
    let top = desired_top.clamp(work.top, max_top);
    let max_left = (work.right - width).max(work.left);
    let left = rect.left.clamp(work.left, max_left);
    SetWindowPos(
        hwnd,
        null_mut(),
        left,
        top,
        width,
        height,
        SWP_NOZORDER | SWP_NOACTIVATE,
    );
}

/// 换词后按实测词长同步卡片宽度，保持左边缘与工作区约束。
unsafe fn sync_card_width(hwnd: HWND) {
    let width = spx(card_width());
    let mut rect: RECT = zeroed();
    if GetWindowRect(hwnd, &mut rect) == 0 {
        return;
    }
    let height = rect.bottom - rect.top;
    if rect.right - rect.left == width {
        return;
    }
    let work = window_work_area(hwnd);
    let max_left = (work.right - width).max(work.left);
    let left = rect.left.clamp(work.left, max_left);
    SetWindowPos(
        hwnd,
        null_mut(),
        left,
        rect.top,
        width,
        height,
        SWP_NOZORDER | SWP_NOACTIVATE,
    );
}

unsafe fn sync_card_height(hwnd: HWND) {
    if EXPANDED.load(Ordering::SeqCst) != 0 {
        sync_expanded_height(hwnd);
    } else {
        sync_collapsed_height(hwnd);
    }
}

unsafe fn sync_expanded_height(hwnd: HWND) {
    if EXPANDED.load(Ordering::SeqCst) == 0 || EXPAND_ANIM.load(Ordering::SeqCst) < 995 {
        return;
    }
    set_card_height(hwnd, expanded_target());
}

unsafe fn tick_expand(hwnd: HWND) {
    let now = anim_now_ms();
    let last = ANIM_LAST_MS.swap(now as usize, Ordering::SeqCst) as i64;
    let dt = ((now - last).clamp(1, 50)) as f32 / 1000.0;
    let target = ANIM_TARGET.load(Ordering::SeqCst) as f32 / 1000.0;
    let (mut next_x, mut next_v) = spring_step(anim_expanded(), expand_velocity(), target, dt);
    let done = (next_x - target).abs() < 0.001 && next_v.abs() < 0.02;
    if done {
        next_x = target;
        next_v = 0.0;
    }
    set_expand_velocity(next_v);
    EXPAND_ANIM.store((next_x * 1000.0).round() as isize, Ordering::SeqCst);

    let collapsed = spx(collapsed_target());
    let expanded = spx(expanded_target());
    let mut base: RECT = zeroed();
    if GetWindowRect(hwnd, &mut base) != 0 {
        let width = spx(card_width());
        let frame = expand_frame_geometry(
            base,
            width,
            collapsed,
            expanded,
            next_x,
            EXPAND_DOWN.load(Ordering::SeqCst),
        );
        let height = frame.bottom - frame.top;
        let work = window_work_area(hwnd);
        let max_top = (work.bottom - height).max(work.top);
        let top = frame.top.clamp(work.top, max_top);
        let max_left = (work.right - width).max(work.left);
        let left = frame.left.clamp(work.left, max_left);
        if base.left != left
            || base.top != top
            || base.right != left + width
            || base.bottom != top + height
        {
            SetWindowPos(
                hwnd,
                null_mut(),
                left,
                top,
                width,
                height,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOREDRAW,
            );
        }
    }
    // 只标记重绘，由消息循环自然合并 WM_PAINT；不再逐帧 UpdateWindow / DwmFlush（动画复审）。
    InvalidateRect(hwnd, null(), 1);
    if done {
        KillTimer(hwnd, TIMER_ANIM);
    }
}

unsafe extern "system" fn crash_filter(info: *const EXCEPTION_POINTERS) -> i32 {
    if !info.is_null() {
        let record = (*info).ExceptionRecord;
        if !record.is_null() {
            log(&format!(
                "[crash] code=0x{:08X} addr={:p}",
                (*record).ExceptionCode,
                (*record).ExceptionAddress
            ));
        }
    }
    1
}

fn clean_text(value: &str) -> String {
    value.replace("\\n", "\n").replace('\r', "")
}

fn blend(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let channel = |shift: u32| {
        let ca = ((a >> shift) & 0xFF) as f32;
        let cb = ((b >> shift) & 0xFF) as f32;
        (((ca + (cb - ca) * t).round() as u32) & 0xFF) << shift
    };
    channel(0) | channel(8) | channel(16)
}

unsafe fn cached_font(slot: &AtomicIsize, height: i32, weight: i32, face: &str) -> HFONT {
    let existing = slot.load(Ordering::Relaxed);
    if existing != 0 {
        return existing as HFONT;
    }
    let face_w = wide(face);
    let font = CreateFontW(
        height,
        0,
        0,
        0,
        weight,
        0,
        0,
        0,
        DEFAULT_CHARSET as u32,
        0,
        0,
        ANTIALIASED_QUALITY as u32,
        FF_DONTCARE as u32,
        face_w.as_ptr(),
    );
    if font.is_null() {
        // 创建失败不写入缓存，下次调用可重试；不缓存 NULL 避免把空句柄当成有效字体（DW-005）。
        return font;
    }
    slot.store(font as isize, Ordering::Relaxed);
    font
}

unsafe fn draw_text(hdc: HDC, font: HFONT, color: u32, value: &str, mut rect: RECT, flags: u32) {
    let old = SelectObject(hdc, font as HGDIOBJ);
    SetTextColor(hdc, color);
    let text = wide(value);
    DrawTextW(hdc, text.as_ptr(), text.len() as i32 - 1, &mut rect, flags);
    SelectObject(hdc, old);
}

unsafe fn fill_rect(hdc: HDC, rect: RECT, color: u32) {
    let brush = CreateSolidBrush(color);
    FillRect(hdc, &rect, brush);
    DeleteObject(brush as HGDIOBJ);
}

unsafe fn frame_rect(hdc: HDC, rect: RECT, color: u32) {
    let brush = CreateSolidBrush(color);
    FrameRect(hdc, &rect, brush);
    DeleteObject(brush as HGDIOBJ);
}

unsafe fn draw_rule(hdc: HDC, left: i32, right: i32, y: i32, color: u32) {
    fill_rect(
        hdc,
        RECT {
            left,
            top: y,
            right,
            bottom: y + 1,
        },
        color,
    );
}

/// 把 ECDICT 释义拆成（词性，释义正文）行，用于统一的 40px 词性列网格。
fn parse_translation_lines(text: &str) -> Vec<(String, String)> {
    let mut lines = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let mut dot = None;
        for (index, ch) in line.char_indices().take(6) {
            if ch == '.'
                && index > 0
                && index <= 4
                && line.as_bytes()[..index]
                    .iter()
                    .all(|byte| byte.is_ascii_lowercase())
                && line[index + 1..].starts_with(char::is_whitespace)
            {
                dot = Some(index);
                break;
            }
        }
        if let Some(index) = dot {
            lines.push((
                format!("{}.", &line[..index]),
                line[index + 1..].trim().to_string(),
            ));
        } else {
            lines.push((String::new(), line.to_string()));
        }
    }
    lines
}

/// 精简模式备用：跳过 `[计]` / `[医]` / `[法]` 等低频领域释义。
/// 当前收起态与展开态行数一致，统一展示 3 行（领域行降级弱化），故保留供后续开关使用。
#[allow(dead_code)]
fn filter_concise_lines(lines: &[(String, String)]) -> Vec<(String, String)> {
    let filtered: Vec<_> = lines
        .iter()
        .filter(|(pos, gloss)| !(pos.is_empty() && gloss.trim_start().starts_with('[')))
        .cloned()
        .collect();
    if filtered.is_empty() {
        lines.to_vec()
    } else {
        filtered
    }
}

/// 音标展示前补齐 `/.../` 包裹。
fn shown_phonetic_text(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        String::new()
    } else if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}/")
    }
}

/// 音标旁内联发音按钮矩形（收起态与展开态共用），与音标行垂直居中对齐。
fn inline_speaker_rect(phon_right: i32, phon_y: i32) -> RECT {
    let left = phon_right + 10;
    let top = phon_y;
    RECT {
        left,
        top,
        right: left + CARD_INLINE_SPEAKER,
        bottom: top + CARD_INLINE_SPEAKER,
    }
}

/// 按实测音标宽度计算内联发音按钮，绘制与命中共用同一函数。
unsafe fn inline_speaker_rect_for(hdc: HDC, shown_phonetic: &str, phon_y: i32) -> RECT {
    let phon = cached_font(&FONT_CARD_PHON, -22, 500, "Segoe UI");
    let old = SelectObject(hdc, phon as HGDIOBJ);
    let mut size: SIZE = zeroed();
    if !shown_phonetic.is_empty() {
        let text = wide(shown_phonetic);
        GetTextExtentPoint32W(hdc, text.as_ptr(), text.len() as i32, &mut size);
    }
    SelectObject(hdc, old);
    inline_speaker_rect(CARD_PAD + size.cx, phon_y)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FooterIcon {
    Stats,
    Settings,
}

/// 展开态底部工具行右侧 [统计, 设置] 图标热区（36×36，间距 12），绘制与命中共用。
fn footer_icon_rects(content_right: i32, top: i32) -> [RECT; 2] {
    let settings = RECT {
        left: content_right - 36,
        top,
        right: content_right,
        bottom: top + 36,
    };
    let stats = RECT {
        left: settings.left - 48,
        top,
        right: settings.left - 12,
        bottom: top + 36,
    };
    [stats, settings]
}

/// 底部工具行顶部：作答按钮顶边向上让出工具行高度与 12px 间距。
fn footer_meta_top(footer_top: i32) -> i32 {
    footer_top - FOOTER_META_H - FOOTER_META_GAP
}

/// v3 §6.2：展开态纯作答三态底栏 [不认识, 模糊, 认识]，等宽且右边缘严格对齐。
fn footer_button_rects(pad: i32, content_right: i32, footer_top: i32) -> [RECT; 3] {
    let gap = 12;
    let avail = content_right - pad - gap * 2;
    let w1 = avail / 3;
    let w2 = avail / 3;
    let b1 = RECT {
        left: pad,
        top: footer_top,
        right: pad + w1,
        bottom: footer_top + 48,
    };
    let b2 = RECT {
        left: b1.right + gap,
        top: footer_top,
        right: b1.right + gap + w2,
        bottom: footer_top + 48,
    };
    let b3 = RECT {
        left: b2.right + gap,
        top: footer_top,
        right: content_right,
        bottom: footer_top + 48,
    };
    [b1, b2, b3]
}

unsafe fn round_fill(hdc: HDC, rect: RECT, radius: i32, color: u32) {
    let brush = CreateSolidBrush(color);
    let old_brush = SelectObject(hdc, brush as HGDIOBJ);
    let old_pen = SelectObject(hdc, GetStockObject(NULL_PEN));
    RoundRect(
        hdc,
        rect.left,
        rect.top,
        rect.right,
        rect.bottom,
        radius * 2,
        radius * 2,
    );
    SelectObject(hdc, old_pen);
    SelectObject(hdc, old_brush);
    DeleteObject(brush as HGDIOBJ);
}

/// 4× 超采样绘制喇叭图标并用 HALFTONE 缩回，消除 GDI 折线与圆弧的毛边。
///
/// 图标绘于 24×24 逻辑画布并居中于 `button`，底色与所在区域一致以保证边缘无缝。
unsafe fn draw_speaker_in(hdc: HDC, button: RECT, color: u32, bg: u32) {
    const SS: i32 = 4;
    const CANVAS: i32 = 24;
    let bw = button.right - button.left;
    let bh = button.bottom - button.top;
    // Segoe UI 音标以 DT_VCENTER 按行盒居中，其墨迹中心比行盒中心低约 2 逻辑 px；
    // 图标几何中心按画布居中，故下移 2 逻辑 px 使两者视觉中轴严格对齐。
    let dst = RECT {
        left: button.left + (bw - CANVAS) / 2,
        top: button.top + (bh - CANVAS) / 2 + 2,
        right: button.left + (bw - CANVAS) / 2 + CANVAS,
        bottom: button.top + (bh - CANVAS) / 2 + CANVAS + 2,
    };

    let src_dc = CreateCompatibleDC(hdc);
    let src_bmp = CreateCompatibleBitmap(hdc, CANVAS * SS, CANVAS * SS);
    let old_bmp = SelectObject(src_dc, src_bmp as HGDIOBJ);
    fill_rect(
        src_dc,
        RECT {
            left: 0,
            top: 0,
            right: CANVAS * SS,
            bottom: CANVAS * SS,
        },
        bg,
    );

    let scale = |v: f64| (v * SS as f64).round() as i32;
    let body: [(f64, f64); 8] = [
        (3.5, 9.2),
        (6.4, 9.2),
        (10.8, 4.8),
        (12.4, 4.8),
        (12.4, 19.2),
        (10.8, 19.2),
        (6.4, 14.8),
        (3.5, 14.8),
    ];
    let points: Vec<POINT> = body
        .iter()
        .map(|(x, y)| POINT {
            x: scale(*x),
            y: scale(*y),
        })
        .collect();
    let brush = CreateSolidBrush(color);
    let old_brush = SelectObject(src_dc, brush as HGDIOBJ);
    let old_pen = SelectObject(src_dc, GetStockObject(NULL_PEN));
    Polygon(src_dc, points.as_ptr(), points.len() as i32);
    SelectObject(src_dc, old_pen);
    SelectObject(src_dc, old_brush);
    DeleteObject(brush as HGDIOBJ);

    let pen = CreatePen(PS_SOLID, scale(1.5), color);
    let old_pen = SelectObject(src_dc, pen as HGDIOBJ);
    let old_null_brush = SelectObject(src_dc, GetStockObject(NULL_BRUSH));
    let origin_x = 13.5;
    let origin_y = 12.0;
    for radius in [4.0_f64, 7.2] {
        let mut arc: Vec<POINT> = Vec::with_capacity(25);
        for step in 0..=24 {
            let deg = -42.0 + 84.0 * step as f64 / 24.0;
            let rad = deg.to_radians();
            arc.push(POINT {
                x: scale(origin_x + radius * rad.cos()),
                y: scale(origin_y + radius * rad.sin()),
            });
        }
        Polyline(src_dc, arc.as_ptr(), arc.len() as i32);
    }
    SelectObject(src_dc, old_null_brush);
    SelectObject(src_dc, old_pen);
    DeleteObject(pen as HGDIOBJ);

    let old_mode = SetStretchBltMode(hdc, HALFTONE);
    SetBrushOrgEx(hdc, 0, 0, null_mut());
    StretchBlt(
        hdc,
        dst.left,
        dst.top,
        dst.right - dst.left,
        dst.bottom - dst.top,
        src_dc,
        0,
        0,
        CANVAS * SS,
        CANVAS * SS,
        SRCCOPY,
    );
    SetStretchBltMode(hdc, old_mode);
    SelectObject(src_dc, old_bmp);
    DeleteObject(src_bmp as HGDIOBJ);
    DeleteDC(src_dc);
}

/// 底部工具行 4× 超采样图标：统计（柱状图）/ 设置（滑杆），与喇叭图标同一抗锯齿口径。
unsafe fn draw_footer_icon(hdc: HDC, rect: RECT, kind: FooterIcon, color: u32, bg: u32) {
    const SS: i32 = 4;
    const CANVAS: i32 = 24;
    let bw = rect.right - rect.left;
    let bh = rect.bottom - rect.top;
    let dst = RECT {
        left: rect.left + (bw - CANVAS) / 2,
        top: rect.top + (bh - CANVAS) / 2,
        right: rect.left + (bw - CANVAS) / 2 + CANVAS,
        bottom: rect.top + (bh - CANVAS) / 2 + CANVAS,
    };

    let src_dc = CreateCompatibleDC(hdc);
    let src_bmp = CreateCompatibleBitmap(hdc, CANVAS * SS, CANVAS * SS);
    let old_bmp = SelectObject(src_dc, src_bmp as HGDIOBJ);
    fill_rect(
        src_dc,
        RECT {
            left: 0,
            top: 0,
            right: CANVAS * SS,
            bottom: CANVAS * SS,
        },
        bg,
    );
    let scale = |v: f64| (v * SS as f64).round() as i32;

    let brush = CreateSolidBrush(color);
    let old_brush = SelectObject(src_dc, brush as HGDIOBJ);
    let old_pen = SelectObject(src_dc, GetStockObject(NULL_PEN));
    match kind {
        FooterIcon::Stats => {
            for (x, y) in [(4.0, 13.0), (10.0, 8.0), (16.0, 4.0)] {
                fill_rect(
                    src_dc,
                    RECT {
                        left: scale(x),
                        top: scale(y),
                        right: scale(x + 3.6),
                        bottom: scale(19.5),
                    },
                    color,
                );
            }
            fill_rect(
                src_dc,
                RECT {
                    left: scale(2.5),
                    top: scale(19.5),
                    right: scale(21.5),
                    bottom: scale(20.5),
                },
                color,
            );
        }
        FooterIcon::Settings => {
            for (y, knob_x) in [(5.0, 8.0), (12.0, 17.0), (19.0, 11.0)] {
                fill_rect(
                    src_dc,
                    RECT {
                        left: scale(3.0),
                        top: scale(y - 0.7),
                        right: scale(21.0),
                        bottom: scale(y + 0.7),
                    },
                    color,
                );
                let r = 2.4;
                Ellipse(
                    src_dc,
                    scale(knob_x - r),
                    scale(y - r),
                    scale(knob_x + r),
                    scale(y + r),
                );
            }
        }
    }
    SelectObject(src_dc, old_pen);
    SelectObject(src_dc, old_brush);
    DeleteObject(brush as HGDIOBJ);

    let old_mode = SetStretchBltMode(hdc, HALFTONE);
    SetBrushOrgEx(hdc, 0, 0, null_mut());
    StretchBlt(
        hdc,
        dst.left,
        dst.top,
        dst.right - dst.left,
        dst.bottom - dst.top,
        src_dc,
        0,
        0,
        CANVAS * SS,
        CANVAS * SS,
        SRCCOPY,
    );
    SetStretchBltMode(hdc, old_mode);
    SelectObject(src_dc, old_bmp);
    DeleteObject(src_bmp as HGDIOBJ);
    DeleteDC(src_dc);
}

unsafe fn draw_button(hdc: HDC, rect: RECT, label: &str, fill: Option<u32>, color: u32, fade: f32) {
    if fade <= 0.01 {
        return;
    }
    match fill {
        Some(value) => round_fill(hdc, rect, 8, blend(C_BG, value, fade)),
        None => {
            round_fill(hdc, rect, 8, blend(C_BG, C_BORDER, fade));
            round_fill(
                hdc,
                RECT {
                    left: rect.left + 1,
                    top: rect.top + 1,
                    right: rect.right - 1,
                    bottom: rect.bottom - 1,
                },
                7,
                blend(C_BG, C_SURFACE, fade),
            );
        }
    }
    let font = cached_font(&FONT_BTN, -17, 600, "Microsoft YaHei UI");
    draw_text(
        hdc,
        font,
        blend(C_BG, color, fade),
        label,
        rect,
        DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
}

unsafe fn draw_card_button(
    hdc: HDC,
    rect: RECT,
    label: &str,
    fill: Option<u32>,
    color: u32,
    fade: f32,
    border: Option<u32>,
) {
    if fade <= 0.01 {
        return;
    }
    let stroke = border.unwrap_or(C_BORDER);
    match fill {
        Some(value) => round_fill(hdc, rect, 8, blend(C_BG, value, fade)),
        None => {
            round_fill(hdc, rect, 8, blend(C_BG, stroke, fade));
            round_fill(
                hdc,
                RECT {
                    left: rect.left + 1,
                    top: rect.top + 1,
                    right: rect.right - 1,
                    bottom: rect.bottom - 1,
                },
                7,
                blend(C_BG, C_SURFACE, fade),
            );
        }
    }
    let font = cached_font(&FONT_CARD_BTN, -17, 600, "Microsoft YaHei UI");
    draw_text(
        hdc,
        font,
        blend(C_BG, color, fade),
        label,
        rect,
        DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
}

/// 触发发音并启动 140ms 点按反馈（轻微内缩 + 暖橙微光）。
unsafe fn trigger_speak_press(hwnd: HWND) {
    SPEAK_PRESS_START.store(anim_now_ms() as usize, Ordering::SeqCst);
    SetTimer(hwnd, TIMER_SPEAK_PRESS, 16, None);
    let word = {
        let ui = UI.lock().unwrap();
        ui.card.as_ref().map(|card| card.spelling.clone())
    };
    if let Some(word) = word {
        speak(&word);
    }
}

/// 只设置单个窗口的分层透明度，不改变主卡片的全局 `OPACITY_PERCENT`。
/// 对话框专用：保证打开/保存对话框不会影响主卡片的边框绘制状态。
unsafe fn set_window_opacity(hwnd: HWND, percent: i64) {
    let clamped = percent.clamp(OPACITY_MIN, 100);
    let alpha = (clamped * 255 / 100) as u8;
    SetLayeredWindowAttributes(hwnd, 0, alpha, LWA_ALPHA);
}

/// 主卡片透明度：同时写入全局 `OPACITY_PERCENT`（供绘制边缘提亮判断）与分层窗口属性。
unsafe fn apply_opacity(hwnd: HWND, percent: i64) {
    let clamped = percent.clamp(OPACITY_MIN, 100);
    OPACITY_PERCENT.store(clamped as isize, Ordering::SeqCst);
    set_window_opacity(hwnd, clamped);
}

/// 把透明度同步到当前打开的所有对话框。
/// 四个对话框始终不透明；保存透明度设置时仅调整主卡片。
unsafe fn apply_opacity_to_dialogs(_percent: i64) {
    for hwnd in [
        SETTINGS_HWND.load(Ordering::SeqCst),
        STATS_HWND.load(Ordering::SeqCst),
        RESTORE_HWND.load(Ordering::SeqCst),
        LOOKUP_HWND.load(Ordering::SeqCst),
    ] {
        if hwnd != 0 {
            set_window_opacity(hwnd as HWND, 100);
        }
    }
}

/// 持久化透明度：缺省或非法值回退为不透明，并钳制到 [OPACITY_MIN, 100]。
fn opacity_from_setting(value: Option<&str>) -> i64 {
    value
        .and_then(|text| text.parse::<i64>().ok())
        .unwrap_or(100)
        .clamp(OPACITY_MIN, 100)
}

/// 设置窗口关闭时（保存或取消）把主卡片透明度恢复为数据库中的已保存值：
/// 预览只作用于主卡片，取消预览不能留下未保存的透明度（设置等四个对话框恒为 100%）。
unsafe fn restore_card_opacity_from_store() {
    let saved = {
        let ui = UI.lock().unwrap();
        let raw = ui
            .store
            .as_ref()
            .and_then(|store| store.setting("opacity").ok().flatten());
        opacity_from_setting(raw.as_deref())
    };
    let card = CARD_HWND.load(Ordering::SeqCst);
    if card != 0 {
        apply_opacity(card as HWND, saved);
        InvalidateRect(card as HWND, null(), 1);
    }
}

unsafe fn save_position(hwnd: HWND) {
    let mut rect: RECT = zeroed();
    if GetWindowRect(hwnd, &mut rect) == 0 {
        return;
    }
    let bottom = if EXPANDED.load(Ordering::SeqCst) != 0 && EXPAND_DOWN.load(Ordering::SeqCst) {
        rect.top + spx(collapsed_target())
    } else {
        rect.bottom
    };
    let ui = UI.lock().unwrap();
    if let Some(store) = ui.store.as_ref() {
        let _ = store.set_setting("pos_x", &rect.left.to_string());
        let _ = store.set_setting("pos_bottom", &bottom.to_string());
    }
}

unsafe fn start_drag(hwnd: HWND) {
    HOVER_ARMED.store(false, Ordering::SeqCst);
    let mut point: POINT = zeroed();
    if GetCursorPos(&mut point) == 0 {
        return;
    }
    let mut rect: RECT = zeroed();
    if GetWindowRect(hwnd, &mut rect) == 0 {
        return;
    }
    DRAG_CURSOR_X.store(point.x as isize, Ordering::SeqCst);
    DRAG_CURSOR_Y.store(point.y as isize, Ordering::SeqCst);
    DRAG_WINDOW_X.store(rect.left as isize, Ordering::SeqCst);
    DRAG_WINDOW_Y.store(rect.top as isize, Ordering::SeqCst);
    DRAG_MOVED.store(false, Ordering::SeqCst);
    DRAGGING.store(true, Ordering::SeqCst);
    SetCapture(hwnd);
}

unsafe fn word_font_for_size(size: i32) -> HFONT {
    let index = ((CARD_WORD_SIZE_MAX - size) / 2).clamp(0, 12) as usize;
    cached_font(
        &FONT_WORD_SLOTS[index],
        -FONT_WORD_SIZES[index],
        700,
        "Georgia",
    )
}

unsafe fn measure_word(hdc: HDC, text: &str, size: i32) -> i32 {
    let font = word_font_for_size(size);
    let old = SelectObject(hdc, font as HGDIOBJ);
    let text_w = wide(text);
    let mut extent: SIZE = zeroed();
    GetTextExtentPoint32W(hdc, text_w.as_ptr(), text_w.len() as i32, &mut extent);
    SelectObject(hdc, old);
    extent.cx
}

/// 固定卡宽下的字号档位判定（保留供测试参考；实际绘制逐级实测选最大可容纳字号）。
#[allow(dead_code)]
fn word_tier(w70: i32, fits_48: bool) -> (i32, i32) {
    let size = if w70 <= 400 {
        70
    } else if w70 <= 540 {
        60
    } else if fits_48 {
        48
    } else {
        CARD_WORD_SIZE_MIN
    };
    (CARD_WIDTH, size)
}

/// 固定卡宽下按实测词长选择最大可单行容纳的字号（70→46 逐级降级）。
unsafe fn card_word_metrics(hdc: HDC, text: &str) -> (i32, HFONT) {
    let max_text_w = CARD_WIDTH - 2 * CARD_PAD;
    for &size in FONT_WORD_SIZES.iter() {
        if measure_word(hdc, text, size) <= max_text_w {
            return (CARD_WIDTH, word_font_for_size(size));
        }
    }
    (CARD_WIDTH, word_font_for_size(CARD_WORD_SIZE_MIN))
}

fn card_width() -> i32 {
    CARD_WIDTH_LOGICAL.load(Ordering::SeqCst) as i32
}

/// 清空前先释放旧句柄；只把槽位置 0 会让 GDI 字体对象随 DPI 切换累积泄漏（DW-005）。
unsafe fn release_font_slot(slot: &AtomicIsize) {
    let old = slot.swap(0, Ordering::SeqCst);
    if old != 0 {
        DeleteObject(old as HGDIOBJ);
    }
}

unsafe fn reset_font_caches() {
    for slot in [
        &FONT_LABEL,
        &FONT_BTN,
        &FONT_SERIF,
        &FONT_TRANS,
        &FONT_CARD_PHON,
        &FONT_CARD_SMALL,
        &FONT_CARD_BTN,
        &FONT_CARD_ZH,
        &FONT_POS,
        &FONT_DLG_TITLE,
        &FONT_DLG_LABEL,
        &FONT_DLG_BODY,
        &FONT_DLG_SMALL,
        &FONT_DLG_VALUE,
        &FONT_DLG_STAT,
        &FONT_DLG_WORD,
        &FONT_DLG_PHON,
        &FONT_DLG_TRANS,
    ] {
        release_font_slot(slot);
    }
    for slot in &FONT_WORD_SLOTS {
        release_font_slot(slot);
    }
}

unsafe fn work_area_for_point(x: i32, y: i32) -> RECT {
    let point = POINT { x, y };
    let monitor = MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST);
    let mut info: MONITORINFO = zeroed();
    info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    if GetMonitorInfoW(monitor, &mut info) == 0 {
        return primary_work_area();
    }
    info.rcWork
}

unsafe fn primary_work_area() -> RECT {
    let mut rect: RECT = zeroed();
    if SystemParametersInfoW(
        SPI_GETWORKAREA,
        0,
        &mut rect as *mut RECT as *mut core::ffi::c_void,
        0,
    ) == 0
    {
        rect = RECT {
            left: 0,
            top: 0,
            right: GetSystemMetrics(SM_CXSCREEN),
            bottom: GetSystemMetrics(SM_CYSCREEN),
        };
    }
    rect
}

/// 对话框应出现的屏幕工作区：跟随鼠标所在的显示器，取不到时退回主屏。
unsafe fn dialog_work_area() -> RECT {
    let mut point: POINT = zeroed();
    if GetCursorPos(&mut point) != 0 {
        return work_area_for_point(point.x, point.y);
    }
    primary_work_area()
}

unsafe fn measure_text_height(hdc: HDC, font: HFONT, value: &str, width: i32) -> i32 {
    let old = SelectObject(hdc, font as HGDIOBJ);
    let text = wide(value);
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: width.max(1),
        bottom: 0,
    };
    DrawTextW(
        hdc,
        text.as_ptr(),
        text.len() as i32 - 1,
        &mut rect,
        DT_CALCRECT | DT_WORDBREAK | DT_NOPREFIX,
    );
    SelectObject(hdc, old);
    rect.bottom
}

/// 单行文本宽度（用于把省略号紧跟在释义文本之后单独绘制）。
unsafe fn measure_text_width(hdc: HDC, font: HFONT, value: &str) -> i32 {
    let old = SelectObject(hdc, font as HGDIOBJ);
    let text = wide(value);
    let mut size: SIZE = zeroed();
    let ok = GetTextExtentPoint32W(hdc, text.as_ptr(), text.len() as i32 - 1, &mut size);
    SelectObject(hdc, old);
    if ok == 0 {
        0
    } else {
        size.cx
    }
}

/// 英文释义行的高度：有词性时正文列宽减 48，Paint 与布局计算共用。
unsafe fn definition_line_height(hdc: HDC, font: HFONT, pos: &str, gloss: &str, width: i32) -> i32 {
    let text_width = if pos.is_empty() { width } else { width - 48 };
    measure_text_height(hdc, font, gloss, text_width).clamp(28, 84)
}

unsafe fn draw_text_clipped(
    hdc: HDC,
    font: HFONT,
    color: u32,
    value: &str,
    rect: RECT,
    flags: u32,
) {
    let width = (rect.right - rect.left).max(1);
    let height = rect.bottom - rect.top;
    if value.is_empty() || height <= 0 {
        return;
    }
    let anim = EXPAND_ANIM.load(Ordering::SeqCst);
    if anim > 0 && anim < 999 {
        draw_text(hdc, font, color, value, rect, flags);
        return;
    }
    if measure_text_height(hdc, font, value, width) <= height {
        draw_text(hdc, font, color, value, rect, flags);
        return;
    }
    let mut bounds: Vec<usize> = value.char_indices().map(|(index, _)| index).collect();
    bounds.push(value.len());
    let mut low = 0usize;
    let mut high = bounds.len() - 1;
    while low < high {
        let mid = (low + high).div_ceil(2);
        let candidate = format!("{}…", value[..bounds[mid]].trim_end());
        if measure_text_height(hdc, font, &candidate, width) <= height {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    if low == 0 {
        return;
    }
    let mut prefix = &value[..bounds[low]];
    // 只在末 8 个字符内找标点回退；更早的标点不值得为它丢掉小半行。
    let tail_start = prefix
        .char_indices()
        .rev()
        .take(8)
        .last()
        .map(|(index, _)| index)
        .unwrap_or(0);
    if let Some((index, _)) = prefix.char_indices().rev().find(|(index, ch)| {
        *index >= tail_start
            && matches!(
                *ch,
                ' ' | '\t' | '，' | '。' | '；' | '、' | ',' | '.' | ';' | '!' | '?' | '！' | '？'
            )
    }) {
        if index > 0 {
            prefix = &prefix[..index];
        }
    }
    let candidate = format!("{}…", prefix.trim_end());
    draw_text(hdc, font, color, &candidate, rect, flags);
}

unsafe fn paint(hwnd: HWND) {
    let mut ps: PAINTSTRUCT = zeroed();
    let window_dc: HDC = BeginPaint(hwnd, &mut ps);
    let mut rc: RECT = zeroed();
    GetClientRect(hwnd, &mut rc);

    let phys_w = rc.right.max(1);
    let phys_h = rc.bottom.max(1);
    let scale = scale_permille();
    let rc = RECT {
        left: 0,
        top: 0,
        right: (phys_w * 1000 / scale).max(1),
        bottom: (phys_h * 1000 / scale).max(1),
    };

    let mem_dc = CreateCompatibleDC(window_dc);
    let bitmap = CreateCompatibleBitmap(window_dc, phys_w, phys_h);
    let old_bitmap = SelectObject(mem_dc, bitmap as HGDIOBJ);
    SetMapMode(mem_dc, MM_ANISOTROPIC);
    SetWindowExtEx(mem_dc, 1000, 1000, null_mut());
    SetViewportExtEx(mem_dc, scale, scale, null_mut());
    let hdc: HDC = mem_dc;

    // 低透明度下描边与分隔线轻微提亮，避免浅色壁纸透出后边界发虚
    let edge_boost = if OPACITY_PERCENT.load(Ordering::SeqCst) < 85 {
        0.12
    } else {
        0.0
    };
    let edge_border = blend(C_BORDER, C_PAPER, edge_boost);
    let edge_line = blend(C_LINE, C_PAPER, edge_boost);
    let t = anim_expanded();
    let hover = HOVER_EDGE_ANIM.load(Ordering::SeqCst) as f32 / 1000.0;
    // v3 收起态静息边框为 C_LINE，鼠标移入平滑提亮至 blend(C_BORDER, C_COPPER, 0.35)
    let rest_border = blend(edge_line, blend(C_BORDER, C_COPPER, 0.35), hover);
    let card_border = blend(rest_border, edge_border, t);

    fill_rect(hdc, rc, C_BG);
    frame_rect(hdc, rc, card_border);
    SetBkMode(hdc, TRANSPARENT as i32);

    let w = card_width();
    let pad = CARD_PAD;
    let content_right = w - pad;
    let answer_fade = 1.0 - (ANSWER_OFFSET.load(Ordering::SeqCst) as f32 / 80.0) * 0.55;
    // 分层显现：详情/词根稍后（轻微上移 8px）→ 底部工具行与作答按钮最后（上移 6px）（动画复审）。
    let detail_p = reveal_progress(t, 0.25, 0.72) * answer_fade;
    let footer_p = reveal_progress(t, 0.55, 0.95) * answer_fade;
    let detail_dy = reveal_offset(t, 0.25, 0.72, 8);
    let footer_dy = reveal_offset(t, 0.55, 0.95, 6);
    let press_start = SPEAK_PRESS_START.load(Ordering::SeqCst) as i64;
    let press = if press_start > 0 {
        (1.0 - (anim_now_ms() - press_start) as f32 / SPEAK_PRESS_MS as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let (card, details, layout, done, limit, streak) = {
        let ui = UI.lock().unwrap();
        (
            ui.card.clone(),
            ui.details.clone().unwrap_or_default(),
            ui.layout.unwrap_or_else(CardLayout::fallback),
            ui.daily_done,
            ui.daily_limit.max(1),
            ui.streak,
        )
    };
    // 底部工具行与作答区贴当前窗口底边并随展开高度下移，避免动画早期落到窗口外再突然出现。
    let footer_top = footer_top_for_window(layout.footer_y, rc.bottom, footer_dy);
    let meta_top = footer_meta_top(footer_top);

    let phon = cached_font(&FONT_CARD_PHON, -22, 500, "Segoe UI");
    let small = cached_font(&FONT_CARD_SMALL, -15, 500, "Microsoft YaHei UI");
    let label = cached_font(&FONT_LABEL, -14, 500, "Microsoft YaHei UI");
    let serif = cached_font(&FONT_SERIF, -17, 400, "Georgia");
    let zh = cached_font(&FONT_CARD_ZH, -16, 500, "Microsoft YaHei UI");
    let trans = cached_font(&FONT_TRANS, -21, 500, "Microsoft YaHei UI");
    let pos_font = cached_font(&FONT_POS, -18, 500, "Consolas");

    let has_phonetic = card
        .as_ref()
        .map(|card| !card.phonetic.trim().is_empty())
        .unwrap_or(false);
    let slide = ANSWER_OFFSET.load(Ordering::SeqCst) as i32 / 10;
    // 词头与释义起点在双态保持同一 y：展开只向下追加内容，消除切换时的整块上跳（2026-12-25 修订）。
    let word_y = CARD_TOP_PAD + slide;
    let phon_y = word_y + 84;
    let trans_y = word_y + CARD_TRANS_OFFSET;

    let (spelling, phonetic, translation) = match &card {
        Some(card) => (
            card.spelling.clone(),
            card.phonetic.clone(),
            clean_text(&card.translation),
        ),
        None => ("没有待学单词".to_string(), String::new(), String::new()),
    };

    let (_, word_font) = card_word_metrics(hdc, &spelling);
    draw_text(
        hdc,
        word_font,
        C_PAPER,
        &spelling,
        RECT {
            left: pad,
            top: word_y,
            right: content_right,
            bottom: word_y + CARD_WORD_LINE_H,
        },
        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
    );

    let shown_phonetic = shown_phonetic_text(&phonetic);
    if has_phonetic {
        draw_text(
            hdc,
            phon,
            C_PHON,
            &shown_phonetic,
            RECT {
                left: pad,
                top: phon_y,
                right: content_right,
                bottom: phon_y + 32,
            },
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
    }

    // 音标旁唯一内联发音按钮，双态共用几何与 140ms 按压反馈
    let inset = (2.0 * press).round() as i32;
    let speaker = inline_speaker_rect_for(hdc, &shown_phonetic, phon_y);
    let button = RECT {
        left: speaker.left + inset,
        top: speaker.top + inset,
        right: speaker.right - inset,
        bottom: speaker.bottom - inset,
    };
    // 无外框：仅按压时显示极淡暖橙底，图标本身作为唯一视觉标识
    let bg = blend(C_BG, C_COPPER, press * 0.18);
    let icon = blend(C_PAPER, C_COPPER, press);
    if press > 0.01 {
        round_fill(hdc, button, 6, bg);
    }
    draw_speaker_in(hdc, button, icon, bg);

    let lines = parse_translation_lines(&translation);
    // 收起态最多 5 行且不提示展开；展开态按实际行数完全显示（受屏幕高度约束时补省略号）。
    // 行数变化不做 50% 阈值硬切：原行常显，新增行按行错峰渐显，展开态更少时多余行渐隐（动画复审）。
    let row_count = layout.collapsed_visible.max(layout.expanded_visible);
    for (index, (pos, gloss)) in lines.iter().take(row_count).enumerate() {
        let alpha =
            translation_row_alpha(t, index, layout.collapsed_visible, layout.expanded_visible);
        if alpha <= 0.02 {
            continue;
        }
        let y = trans_y + index as i32 * CARD_ROW_H;
        let domain_gloss = pos.is_empty() && gloss.trim_start().starts_with('[');
        if !pos.is_empty() {
            draw_text(
                hdc,
                pos_font,
                blend(C_BG, C_POS, alpha),
                pos,
                RECT {
                    left: pad,
                    top: y,
                    right: pad + 40,
                    bottom: y + 32,
                },
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );
        }
        // 领域释义（[计]/[医]/[法]）仅用弱化色区分，字号与常规释义保持一致
        let base_color = if domain_gloss { C_LABEL } else { C_PAPER };
        let row_font = trans;
        draw_text_clipped(
            hdc,
            row_font,
            blend(C_BG, base_color, alpha),
            gloss.as_str(),
            RECT {
                left: pad + 48,
                top: y,
                right: content_right,
                bottom: y + 32,
            },
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
        // 省略号单独绘制并跟随末行显现/短淡入，避免 50% 处突然出现或消失（DW-024）。
        let ellipsis = ellipsis_alpha(
            t,
            index,
            layout.collapsed_visible,
            layout.expanded_visible,
            lines.len(),
        );
        if ellipsis > 0.02 {
            let text_width = measure_text_width(hdc, row_font, gloss.as_str());
            let x = (pad + 48 + text_width + 2).min(content_right - 14);
            draw_text(
                hdc,
                row_font,
                blend(C_BG, base_color, ellipsis),
                "…",
                RECT {
                    left: x,
                    top: y,
                    right: x + 14,
                    bottom: y + 32,
                },
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );
        }
    }

    if detail_p > 0.02 {
        // 窗口高度受工作区限制时，内容区裁剪到底部工具行上方，避免正文与工具行/按钮重叠（DW-010 复审）。
        let saved_dc = SaveDC(hdc);
        IntersectClipRect(hdc, 0, 0, rc.right, meta_top.saturating_sub(4).max(0));
        if detail_dy > 0 {
            // 详情整体从下方 8px 内滑入；RestoreDC 会一并恢复视口原点。
            SetViewportOrgEx(hdc, 0, spx(detail_dy), null_mut());
        }
        let line = blend(C_BG, edge_line, detail_p);
        let paper = blend(C_BG, C_PAPER, detail_p);
        let muted = blend(C_BG, C_MUTED, detail_p);
        let label_color = blend(C_BG, C_LABEL, detail_p);

        draw_rule(hdc, pad, content_right, layout.rule1, line);
        draw_text(
            hdc,
            label,
            label_color,
            "释义",
            RECT {
                left: pad,
                top: layout.def_label,
                right: content_right,
                bottom: layout.def_label + 18,
            },
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
        let definition = clean_text(&details.definition);
        let empty_definition = definition.trim().is_empty();
        let definition = if empty_definition {
            "（无）".to_string()
        } else {
            definition
        };
        let def_font = if empty_definition { zh } else { serif };
        let pos_color = blend(C_BG, C_POS, detail_p);
        let mut def_y = layout.def_y;
        for (pos, gloss) in parse_translation_lines(&definition).iter().take(5) {
            let line_h = definition_line_height(hdc, def_font, pos, gloss, content_right - pad);
            if def_y + line_h > layout.def_y + layout.def_h + 4 {
                break;
            }
            if !pos.is_empty() {
                // 词性标签与正文首行顶部对齐，避免多行折行时标签浮动到中间行
                draw_text(
                    hdc,
                    pos_font,
                    pos_color,
                    pos,
                    RECT {
                        left: pad,
                        top: def_y,
                        right: pad + 40,
                        bottom: def_y + 28,
                    },
                    DT_LEFT | DT_SINGLELINE | DT_TOP | DT_NOPREFIX,
                );
            }
            draw_text_clipped(
                hdc,
                def_font,
                paper,
                gloss,
                RECT {
                    left: if pos.is_empty() { pad } else { pad + 48 },
                    top: def_y,
                    right: content_right,
                    bottom: def_y + line_h,
                },
                DT_LEFT | DT_TOP | DT_WORDBREAK | DT_NOPREFIX | DT_END_ELLIPSIS,
            );
            def_y += line_h;
        }

        draw_rule(hdc, pad, content_right, layout.rule2, line);
        draw_text(
            hdc,
            label,
            label_color,
            "词根",
            RECT {
                left: pad,
                top: layout.roots_label,
                right: content_right,
                bottom: layout.roots_label + 18,
            },
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
        let mut roots = String::new();
        for (index, root) in details.roots.iter().take(2).enumerate() {
            if index > 0 {
                roots.push('\n');
            }
            roots.push_str(&format!("{} = {}", root.key, root.meaning));
            if !root.origin.is_empty() {
                roots.push_str(&format!("（{}）", root.origin));
            }
        }
        if roots.trim().is_empty() {
            roots.push_str("（无）");
        }
        draw_text_clipped(
            hdc,
            zh,
            paper,
            &roots,
            RECT {
                left: pad + 48,
                top: layout.roots_y,
                right: content_right,
                bottom: layout.roots_y + layout.roots_h,
            },
            DT_LEFT | DT_TOP | DT_WORDBREAK | DT_NOPREFIX | DT_END_ELLIPSIS,
        );

        draw_rule(hdc, pad, content_right, layout.rule3, line);
        draw_text(
            hdc,
            label,
            label_color,
            "例句",
            RECT {
                left: pad,
                top: layout.ex_label,
                right: content_right,
                bottom: layout.ex_label + 18,
            },
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );

        if details.examples.is_empty() {
            draw_text(
                hdc,
                zh,
                paper,
                "（无）",
                RECT {
                    left: pad + 48,
                    top: layout.ex1_y,
                    right: content_right,
                    bottom: layout.ex1_y + 26,
                },
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );
        } else {
            let first = &details.examples[0];
            draw_text_clipped(
                hdc,
                serif,
                paper,
                &first.english,
                RECT {
                    left: pad + 48,
                    top: layout.ex1_y,
                    right: content_right,
                    bottom: layout.ex1_y + layout.ex1_h,
                },
                DT_LEFT | DT_TOP | DT_WORDBREAK | DT_NOPREFIX | DT_END_ELLIPSIS,
            );
            draw_text_clipped(
                hdc,
                zh,
                muted,
                &first.chinese,
                RECT {
                    left: pad + 48,
                    top: layout.ex1_zh_y,
                    right: content_right,
                    bottom: layout.ex1_zh_y + layout.ex1_zh_h,
                },
                DT_LEFT | DT_TOP | DT_WORDBREAK | DT_NOPREFIX | DT_END_ELLIPSIS,
            );
        }

        draw_rule(hdc, pad, content_right, layout.rule4, line);
        if saved_dc != 0 {
            RestoreDC(hdc, saved_dc);
        } else {
            SetViewportOrgEx(hdc, 0, 0, null_mut());
        }
    }

    if footer_p > 0.02 {
        // 底部工具行：进度/连续天数在左，统计/设置入口在右；与作答按钮同层渐显并随底边移动。
        let meta_color = blend(C_BG, C_MUTED, footer_p);
        draw_text(
            hdc,
            small,
            meta_color,
            &format!("进度 {done} / {limit}"),
            RECT {
                left: pad,
                top: meta_top + 2,
                right: pad + 110,
                bottom: meta_top + 34,
            },
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
        if streak > 0 {
            fill_rect(
                hdc,
                RECT {
                    left: pad + 116,
                    top: meta_top + 14,
                    right: pad + 124,
                    bottom: meta_top + 22,
                },
                blend(C_BG, C_COPPER, footer_p),
            );
            draw_text(
                hdc,
                small,
                meta_color,
                &format!("连续 {streak} 天"),
                RECT {
                    left: pad + 132,
                    top: meta_top + 2,
                    right: pad + 240,
                    bottom: meta_top + 34,
                },
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );
        }
        let [stats_rect, settings_rect] = footer_icon_rects(content_right, meta_top);
        draw_footer_icon(hdc, stats_rect, FooterIcon::Stats, meta_color, C_BG);
        draw_footer_icon(hdc, settings_rect, FooterIcon::Settings, meta_color, C_BG);
        // v3 纯作答三态：不认识 / 模糊 / 认识，左→右掌握度递增；最后出现并上移 6px 收敛。
        let [b1, b2, b3] = footer_button_rects(pad, content_right, footer_top);
        draw_card_button(
            hdc,
            b1,
            "不认识",
            None,
            blend(C_PAPER, C_RED, 0.15),
            footer_p,
            Some(blend(edge_border, C_RED, 0.18)),
        );
        draw_card_button(hdc, b2, "模糊", None, C_PAPER, footer_p, None);
        draw_card_button(hdc, b3, "认识", Some(C_COPPER), C_BTN_INK, footer_p, None);
    }

    SetMapMode(mem_dc, MM_TEXT);
    BitBlt(window_dc, 0, 0, phys_w, phys_h, mem_dc, 0, 0, SRCCOPY);
    SelectObject(mem_dc, old_bitmap);
    DeleteObject(bitmap as HGDIOBJ);
    DeleteDC(mem_dc);
    EndPaint(hwnd, &ps);
}

fn card_height_target() -> i32 {
    if EXPANDED.load(Ordering::SeqCst) != 0 {
        expanded_target()
    } else {
        collapsed_target()
    }
}

unsafe fn answer(hwnd: HWND, grade: Grade) {
    let now = now_ms();
    let last = LAST_ANSWER_MS.load(Ordering::SeqCst) as i64;
    if now - last < 350 {
        return;
    }
    let height_before = card_height_target();
    {
        let mut ui = UI.lock().unwrap();
        if let Some(card) = ui.card.clone() {
            let duplicate = matches!(&ui.last_answer, Some((spelling, ts)) if spelling == &card.spelling && now - ts < 1000);
            if !duplicate {
                let today = today_days();
                let saved = match ui.store.as_mut() {
                    Some(store) => match store.answer(&card.spelling, grade, today, now_secs()) {
                        Ok(()) => true,
                        Err(err) => {
                            log(&format!("[db] answer failed: {err}"));
                            false
                        }
                    },
                    None => {
                        log("[db] answer skipped: store unavailable");
                        false
                    }
                };
                if !saved {
                    // 落库失败：保留当前卡片与队列，不推进、不记录 last_answer，用户可重试（DW-002）。
                    return;
                }
                // 当日会话队列重排：与跨天 SM-2 解耦
                ui.queue.pop_front();
                match grade {
                    Grade::Unknown => {
                        // 插回 4 个词之后，即第 3～5 个词再次出现
                        let at = ui.queue.len().min(4);
                        ui.queue.insert(at, card.spelling.clone());
                    }
                    Grade::Fuzzy => {
                        // 单日最多巩固 1 次，间隔 8 个词（不足则到队尾）
                        if !ui.reinforced.contains(&card.spelling) {
                            ui.reinforced.push(card.spelling.clone());
                            let at = ui.queue.len().min(8);
                            ui.queue.insert(at, card.spelling.clone());
                        }
                    }
                    Grade::Know => {}
                }
                ui.last_answer = Some((card.spelling.clone(), now));
                LAST_ANSWER_MS.store(now as usize, Ordering::SeqCst);
                refresh(&mut ui);
            }
        }
    }
    let height_after = card_height_target();
    let anim = EXPAND_ANIM.load(Ordering::SeqCst);
    let height_settled = anim <= 0 || anim >= 1000;
    if animations_enabled() && height_settled && height_before != height_after {
        ANSWER_FROM_H.store(height_before as isize, Ordering::SeqCst);
        ANSWER_TO_H.store(height_after as isize, Ordering::SeqCst);
        ANSWER_HEIGHT_ANIM.store(true, Ordering::SeqCst);
    } else {
        ANSWER_HEIGHT_ANIM.store(false, Ordering::SeqCst);
        sync_card_height(hwnd);
    }
    sync_card_width(hwnd);
    start_word_slide(hwnd);
    let accent = accent_setting();
    {
        let ui = UI.lock().unwrap();
        if let Some(card) = ui.card.as_ref() {
            prefetch_audio(&card.spelling, accent);
        }
    }
    InvalidateRect(hwnd, null(), 1);
}

fn settings_limit_y(rows: i32) -> i32 {
    88 + rows * 34 + 14
}

fn settings_height(rows: i32) -> i32 {
    settings_limit_y(rows) + 44 * 4 + 30 + 31 + 36
}

fn settings_error(message: &str) {
    if let Some(view) = SETTINGS_VIEW.lock().unwrap().as_mut() {
        view.error = message.to_string();
    }
}

unsafe fn draw_settings(hwnd: HWND) {
    let mut ps: PAINTSTRUCT = zeroed();
    let window_dc = BeginPaint(hwnd, &mut ps);
    let mut client: RECT = zeroed();
    GetClientRect(hwnd, &mut client);
    let phys_w = client.right.max(1);
    let phys_h = client.bottom.max(1);
    let scale = window_scale(hwnd);
    let rc = RECT {
        left: 0,
        top: 0,
        right: (phys_w * 1000 / scale).max(1),
        bottom: (phys_h * 1000 / scale).max(1),
    };
    let mem_dc = CreateCompatibleDC(window_dc);
    let bitmap = CreateCompatibleBitmap(window_dc, phys_w, phys_h);
    let old_bitmap = SelectObject(mem_dc, bitmap as HGDIOBJ);
    SetMapMode(mem_dc, MM_ANISOTROPIC);
    SetWindowExtEx(mem_dc, 1000, 1000, null_mut());
    SetViewportExtEx(mem_dc, scale, scale, null_mut());
    let hdc = mem_dc;
    SetBkMode(hdc, TRANSPARENT as i32);

    fill_rect(hdc, rc, C_BG);
    frame_rect(hdc, rc, C_BORDER);

    let title_font = cached_font(&FONT_DLG_TITLE, -20, 500, "Microsoft YaHei UI");
    let label_font = cached_font(&FONT_DLG_LABEL, -15, 500, "Microsoft YaHei UI");
    let body_font = cached_font(&FONT_DLG_BODY, -16, 500, "Microsoft YaHei UI");
    let small_font = cached_font(&FONT_DLG_SMALL, -14, 400, "Microsoft YaHei UI");
    let value_font = cached_font(&FONT_DLG_VALUE, -20, 700, "Georgia");

    draw_text(
        hdc,
        title_font,
        C_PAPER,
        "设置",
        RECT {
            left: 24,
            top: 14,
            right: 200,
            bottom: 46,
        },
        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
    draw_text(
        hdc,
        title_font,
        C_MUTED,
        "×",
        RECT {
            left: rc.right - 52,
            top: 10,
            right: rc.right - 20,
            bottom: 42,
        },
        DT_RIGHT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );

    let guard = SETTINGS_VIEW.lock().unwrap();
    let Some(view) = guard.as_ref() else {
        SetMapMode(mem_dc, MM_TEXT);
        BitBlt(window_dc, 0, 0, phys_w, phys_h, mem_dc, 0, 0, SRCCOPY);
        SelectObject(mem_dc, old_bitmap);
        DeleteObject(bitmap as HGDIOBJ);
        DeleteDC(mem_dc);
        EndPaint(hwnd, &ps);
        return;
    };
    let rows = view.books.len() as i32;

    draw_text(
        hdc,
        label_font,
        C_LABEL,
        "选择要背的词书",
        RECT {
            left: 24,
            top: 58,
            right: 260,
            bottom: 80,
        },
        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );

    for (index, (id, name, count)) in view.books.iter().enumerate() {
        let y = 88 + index as i32 * 34;
        let checked = view.enabled.iter().any(|item| item == id);
        let box_rect = RECT {
            left: 24,
            top: y + 8,
            right: 42,
            bottom: y + 26,
        };
        fill_rect(hdc, box_rect, if checked { C_COPPER } else { C_SURFACE });
        frame_rect(hdc, box_rect, if checked { C_COPPER } else { C_LINE });
        if checked {
            draw_text(
                hdc,
                small_font,
                C_BTN_INK,
                "✓",
                box_rect,
                DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );
        }
        draw_text(
            hdc,
            body_font,
            if checked { C_PAPER } else { C_MUTED },
            &format!("{}  ({})", name, count),
            RECT {
                left: 52,
                top: y,
                right: rc.right - 24,
                bottom: y + 34,
            },
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
    }

    let limit_y = settings_limit_y(rows);
    draw_text(
        hdc,
        body_font,
        C_PAPER,
        "每日新词数",
        RECT {
            left: 24,
            top: limit_y,
            right: 200,
            bottom: limit_y + 30,
        },
        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
    draw_button(
        hdc,
        RECT {
            left: 320,
            top: limit_y,
            right: 352,
            bottom: limit_y + 30,
        },
        "−",
        None,
        C_PAPER,
        1.0,
    );
    draw_text(
        hdc,
        value_font,
        C_PAPER,
        &view.limit.to_string(),
        RECT {
            left: 354,
            top: limit_y,
            right: 398,
            bottom: limit_y + 30,
        },
        DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
    draw_button(
        hdc,
        RECT {
            left: 400,
            top: limit_y,
            right: 432,
            bottom: limit_y + 30,
        },
        "+",
        None,
        C_PAPER,
        1.0,
    );

    let scheme_y = limit_y + 44;
    draw_text(
        hdc,
        body_font,
        C_PAPER,
        "快捷键组合",
        RECT {
            left: 24,
            top: scheme_y,
            right: 200,
            bottom: scheme_y + 30,
        },
        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
    let mut sx = 140;
    for (value, label, width) in HOTKEY_SCHEMES {
        let rect = RECT {
            left: sx,
            top: scheme_y,
            right: sx + width,
            bottom: scheme_y + 30,
        };
        let selected = normalize_hotkey_scheme(view.scheme) == value;
        draw_button(
            hdc,
            rect,
            label,
            if selected { Some(C_COPPER) } else { None },
            if selected { C_BTN_INK } else { C_PAPER },
            1.0,
        );
        sx += width + 8;
    }

    let accent_y = scheme_y + 44;
    draw_text(
        hdc,
        body_font,
        C_PAPER,
        "发音口音",
        RECT {
            left: 24,
            top: accent_y,
            right: 200,
            bottom: accent_y + 30,
        },
        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
    for (index, label) in ["美音", "英音"].iter().enumerate() {
        let rect = RECT {
            left: 140 + index as i32 * 92,
            top: accent_y,
            right: 140 + index as i32 * 92 + 84,
            bottom: accent_y + 30,
        };
        let selected = view.accent == index as i64;
        draw_button(
            hdc,
            rect,
            label,
            if selected { Some(C_COPPER) } else { None },
            if selected { C_BTN_INK } else { C_PAPER },
            1.0,
        );
    }

    let opacity_y = accent_y + 44;
    draw_text(
        hdc,
        body_font,
        C_PAPER,
        "界面透明度",
        RECT {
            left: 24,
            top: opacity_y,
            right: 200,
            bottom: opacity_y + 30,
        },
        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
    for index in 0..4 {
        let value = 100 - index as i64 * 10;
        let rect = RECT {
            left: 140 + index * 60,
            top: opacity_y,
            right: 140 + index * 60 + 54,
            bottom: opacity_y + 30,
        };
        let selected = view.opacity == value;
        draw_button(
            hdc,
            rect,
            &format!("{value}%"),
            if selected { Some(C_COPPER) } else { None },
            if selected { C_BTN_INK } else { C_PAPER },
            1.0,
        );
    }

    let error_y = opacity_y + 44;
    if !view.error.is_empty() {
        let color = if view.error.starts_with("已导出") {
            C_COPPER
        } else {
            C_RED
        };
        draw_text(
            hdc,
            small_font,
            color,
            &view.error,
            RECT {
                left: 24,
                top: error_y,
                right: rc.right - 24,
                bottom: error_y + 22,
            },
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
    }

    let buttons_y = error_y + 30;
    draw_button(
        hdc,
        RECT {
            left: 24,
            top: buttons_y,
            right: 124,
            bottom: buttons_y + 31,
        },
        "导出备份",
        None,
        C_PAPER,
        1.0,
    );
    draw_button(
        hdc,
        RECT {
            left: 132,
            top: buttons_y,
            right: 242,
            bottom: buttons_y + 31,
        },
        "从备份恢复",
        None,
        C_PAPER,
        1.0,
    );
    draw_button(
        hdc,
        RECT {
            left: rc.right - 196,
            top: buttons_y,
            right: rc.right - 108,
            bottom: buttons_y + 31,
        },
        "取消",
        None,
        C_PAPER,
        1.0,
    );
    draw_button(
        hdc,
        RECT {
            left: rc.right - 100,
            top: buttons_y,
            right: rc.right - 20,
            bottom: buttons_y + 31,
        },
        "保存",
        Some(C_COPPER),
        C_BTN_INK,
        1.0,
    );
    draw_text(
        hdc,
        small_font,
        C_MUTED,
        "词库：ECDICT（MIT）　例句：Tatoeba（CC BY 2.0 FR）",
        RECT {
            left: 24,
            top: buttons_y + 38,
            right: rc.right - 24,
            bottom: buttons_y + 58,
        },
        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
    );

    drop(guard);
    SetMapMode(mem_dc, MM_TEXT);
    BitBlt(window_dc, 0, 0, phys_w, phys_h, mem_dc, 0, 0, SRCCOPY);
    SelectObject(mem_dc, old_bitmap);
    DeleteObject(bitmap as HGDIOBJ);
    DeleteDC(mem_dc);
    EndPaint(hwnd, &ps);
}

unsafe fn settings_click(hwnd: HWND, x: i32, y: i32) {
    let mut client: RECT = zeroed();
    GetClientRect(hwnd, &mut client);
    let width = lpx_at(window_scale(hwnd), client.right);
    if y <= 44 && x >= width - 56 {
        DestroyWindow(hwnd);
        return;
    }
    if y <= 56 {
        let mut point: POINT = zeroed();
        if GetCursorPos(&mut point) != 0 {
            let mut rect: RECT = zeroed();
            if GetWindowRect(hwnd, &mut rect) != 0 {
                *SETTINGS_DRAG.lock().unwrap() = Some((point.x, point.y, rect.left, rect.top));
                SetCapture(hwnd);
            }
        }
        return;
    }

    let rows = SETTINGS_VIEW
        .lock()
        .unwrap()
        .as_ref()
        .map(|view| view.books.len() as i32)
        .unwrap_or(0);
    let limit_y = settings_limit_y(rows);
    let scheme_y = limit_y + 44;
    let accent_y = scheme_y + 44;
    let opacity_y = accent_y + 44;
    let error_y = opacity_y + 44;
    let buttons_y = error_y + 30;

    if y >= 88 && y < 88 + rows * 34 && x >= 24 && x < width - 24 {
        let index = ((y - 88) / 34) as usize;
        if let Some(view) = SETTINGS_VIEW.lock().unwrap().as_mut() {
            if let Some((id, _, _)) = view.books.get(index) {
                if let Some(position) = view.enabled.iter().position(|item| item == id) {
                    view.enabled.remove(position);
                } else {
                    view.enabled.push(id.clone());
                }
            }
        }
        InvalidateRect(hwnd, null(), 1);
        return;
    }

    if y >= limit_y && y < limit_y + 30 {
        if let Some(view) = SETTINGS_VIEW.lock().unwrap().as_mut() {
            if (320..352).contains(&x) {
                view.limit = (view.limit - 5).clamp(5, 100);
            } else if (400..432).contains(&x) {
                view.limit = (view.limit + 5).clamp(5, 100);
            }
        }
        InvalidateRect(hwnd, null(), 1);
        return;
    }

    if y >= scheme_y && y < scheme_y + 30 {
        let mut sx = 140;
        for (value, _, width) in HOTKEY_SCHEMES {
            if (sx..sx + width).contains(&x) {
                if let Some(view) = SETTINGS_VIEW.lock().unwrap().as_mut() {
                    view.scheme = value;
                }
                InvalidateRect(hwnd, null(), 1);
                return;
            }
            sx += width + 8;
        }
    }

    if y >= accent_y && y < accent_y + 30 {
        for index in 0..2 {
            let left = 140 + index * 92;
            if (left..left + 84).contains(&x) {
                if let Some(view) = SETTINGS_VIEW.lock().unwrap().as_mut() {
                    view.accent = index as i64;
                }
                InvalidateRect(hwnd, null(), 1);
                return;
            }
        }
    }

    if y >= opacity_y && y < opacity_y + 30 {
        for index in 0..4 {
            let left = 140 + index * 60;
            if (left..left + 54).contains(&x) {
                let mut chosen = None;
                if let Some(view) = SETTINGS_VIEW.lock().unwrap().as_mut() {
                    view.opacity = 100 - index as i64 * 10;
                    chosen = Some(view.opacity);
                }
                if let Some(opacity) = chosen {
                    // 预览只作用于主卡片；设置窗口与其他对话框按规范恒为不透明（100%）。
                    let card = CARD_HWND.load(Ordering::SeqCst);
                    if card != 0 {
                        apply_opacity(card as HWND, opacity);
                    }
                    set_window_opacity(hwnd, 100);
                }
                InvalidateRect(hwnd, null(), 1);
                return;
            }
        }
    }

    if y >= buttons_y && y < buttons_y + 31 {
        if (24..124).contains(&x) {
            let tag = format!("manual-{}", now_secs());
            let message = match backup_now(&tag) {
                Some(path) => format!("已导出：{}", path.display()),
                None => "导出失败：无法生成有效备份".to_string(),
            };
            settings_error(&message);
            InvalidateRect(hwnd, null(), 1);
            return;
        }
        if (132..242).contains(&x) {
            open_restore();
            return;
        }
        if (width - 196..width - 108).contains(&x) {
            DestroyWindow(hwnd);
        } else if (width - 100..width - 20).contains(&x) {
            settings_save(hwnd);
        }
    }
}

unsafe fn settings_save(hwnd: HWND) {
    let (ids, limit, scheme, accent, opacity) = {
        let guard = SETTINGS_VIEW.lock().unwrap();
        let Some(view) = guard.as_ref() else {
            return;
        };
        (
            view.enabled.clone(),
            view.limit,
            view.scheme,
            view.accent,
            view.opacity,
        )
    };
    let scheme = normalize_hotkey_scheme(scheme);
    if ids.is_empty() {
        settings_error("至少选择一本词书");
        InvalidateRect(hwnd, null(), 1);
        return;
    }

    let previous = {
        let ui = UI.lock().unwrap();
        ui.store
            .as_ref()
            .and_then(|store| store.setting("hotkey_scheme").ok().flatten())
            .and_then(|value| value.parse::<i64>().ok())
            .map(normalize_hotkey_scheme)
            .unwrap_or(0)
    };
    let card = CARD_HWND.load(Ordering::SeqCst);
    if card != 0 && !apply_hotkeys(card as HWND, scheme) {
        apply_hotkeys(card as HWND, previous);
        settings_error("该快捷键组合被系统占用，已保留原设置");
        InvalidateRect(hwnd, null(), 1);
        return;
    }

    let update = SettingsUpdate {
        enabled_books: ids,
        daily_new_limit: limit,
        hotkey_scheme: scheme,
        opacity,
        accent,
    };
    let saved = {
        let mut ui = UI.lock().unwrap();
        let outcome = ui
            .store
            .as_mut()
            .map(|store| store.save_settings(&update).map_err(|err| err.to_string()));
        match outcome {
            Some(Ok(())) => {
                // 词书/每日额度可能已变：按新设置对账当日队列，保留已有卡片排位与巩固记录（DW-004）。
                reconcile_session_queue(&mut ui);
                refresh(&mut ui);
                true
            }
            Some(Err(message)) => {
                log(&format!("[settings] save failed: {message}"));
                false
            }
            None => {
                log("[settings] save failed: store unavailable");
                false
            }
        }
    };
    if !saved {
        // 事务已回滚：恢复运行期热键方案，保留设置窗口并显示非模态错误（DW-003）。
        if card != 0 {
            apply_hotkeys(card as HWND, previous);
        }
        settings_error("保存设置失败，已保留原设置");
        InvalidateRect(hwnd, null(), 1);
        return;
    }
    ACCENT.store(accent as isize, Ordering::SeqCst);

    apply_opacity_to_dialogs(opacity);
    if card != 0 {
        apply_opacity(card as HWND, opacity);
        InvalidateRect(card as HWND, null(), 1);
    }
    log("[settings] saved");
    DestroyWindow(hwnd);
}

unsafe extern "system" fn settings_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            draw_settings(hwnd);
            0
        }
        WM_ERASEBKGND => 1,
        WM_DPICHANGED => {
            let (width, height) = settings_dialog_size();
            apply_dialog_metrics(hwnd, width, height);
            0
        }
        WM_LBUTTONDOWN => {
            let (x, y) = dialog_point(hwnd, lparam);
            settings_click(hwnd, x, y);
            0
        }
        WM_MOUSEMOVE => {
            if let Some((cx, cy, wx, wy)) = *SETTINGS_DRAG.lock().unwrap() {
                move_dialog(hwnd, cx, cy, wx, wy);
            }
            0
        }
        WM_LBUTTONUP => {
            if SETTINGS_DRAG.lock().unwrap().is_some() {
                *SETTINGS_DRAG.lock().unwrap() = None;
                ReleaseCapture();
            }
            0
        }
        WM_CAPTURECHANGED => {
            *SETTINGS_DRAG.lock().unwrap() = None;
            0
        }
        WM_KEYDOWN => {
            match wparam {
                0x1B => {
                    DestroyWindow(hwnd);
                }
                0x0D => settings_save(hwnd),
                _ => {}
            }
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            SETTINGS_HWND.store(0, Ordering::SeqCst);
            // 关闭窗口时（保存或取消）按数据库已保存值恢复主卡片透明度，丢弃未保存预览。
            restore_card_opacity_from_store();
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[allow(clippy::too_many_arguments)]
const WM_APP_CAPTURE_DONE: u32 = WM_APP + 1;

enum CaptureOutcome {
    Found(WordCard),
    NotInDictionary,
    NoWord,
}

static CAPTURING: AtomicBool = AtomicBool::new(false);
static CAPTURE_RESULT: Mutex<Option<CaptureOutcome>> = Mutex::new(None);

/// 取词热键入口：剪贴板等待与查词放到后台线程，结果通过自定义消息回主线程（DW-008）。
unsafe fn do_capture() {
    if CAPTURING.swap(true, Ordering::SeqCst) {
        return;
    }
    let card = CARD_HWND.load(Ordering::SeqCst);
    if card == 0 {
        CAPTURING.store(false, Ordering::SeqCst);
        return;
    }
    std::thread::spawn(move || {
        let outcome = (|| {
            let text = unsafe { capture_selection() }?;
            let word = normalize_selection(&text)?;
            let found = {
                let ui = UI.lock().unwrap();
                ui.store
                    .as_ref()
                    .and_then(|store| store.find_word(&word).ok().flatten())
            };
            Some(match found {
                Some(card) => CaptureOutcome::Found(card),
                None => CaptureOutcome::NotInDictionary,
            })
        })();
        let outcome = outcome.unwrap_or(CaptureOutcome::NoWord);
        *CAPTURE_RESULT.lock().unwrap() = Some(outcome);
        // 投递失败（卡片已销毁）时复位，避免取词入口被永久锁死。
        if PostMessageW(card as HWND, WM_APP_CAPTURE_DONE, 0, 0) == 0 {
            CAPTURING.store(false, Ordering::SeqCst);
        }
    });
}

/// 主线程处理取词结果（不记录用户选中的文本，DW-016）。
unsafe fn finish_capture() {
    CAPTURING.store(false, Ordering::SeqCst);
    let outcome = CAPTURE_RESULT.lock().unwrap().take();
    match outcome {
        Some(CaptureOutcome::Found(card)) => {
            *LOOKUP.lock().unwrap() = Some(card);
            open_lookup();
        }
        Some(CaptureOutcome::NotInDictionary) => log("[capture] not in dictionary"),
        Some(CaptureOutcome::NoWord) => log("[capture] no selection"),
        None => {}
    }
}

unsafe fn add_lookup(hwnd: HWND) {
    let card = LOOKUP.lock().unwrap().clone();
    if let Some(card) = card {
        log("[capture] add to custom book");
        let mut ui = UI.lock().unwrap();
        if let Some(store) = ui.store.as_mut() {
            if let Err(err) = store.add_to_custom_book(&card.spelling, today_days()) {
                log(&format!("[capture] add to custom book failed: {err}"));
            }
        }
        refresh(&mut ui);
    }
    let card_hwnd = CARD_HWND.load(Ordering::SeqCst);
    if card_hwnd != 0 {
        InvalidateRect(card_hwnd as HWND, null(), 1);
    }
    DestroyWindow(hwnd);
}

static LOOKUP_DRAG: Mutex<Option<(i32, i32, i32, i32)>> = Mutex::new(None);

unsafe fn draw_lookup(hwnd: HWND) {
    let mut ps: PAINTSTRUCT = zeroed();
    let window_dc = BeginPaint(hwnd, &mut ps);
    let mut client: RECT = zeroed();
    GetClientRect(hwnd, &mut client);
    let phys_w = client.right.max(1);
    let phys_h = client.bottom.max(1);
    let scale = window_scale(hwnd);
    let rc = RECT {
        left: 0,
        top: 0,
        right: (phys_w * 1000 / scale).max(1),
        bottom: (phys_h * 1000 / scale).max(1),
    };
    let mem_dc = CreateCompatibleDC(window_dc);
    let bitmap = CreateCompatibleBitmap(window_dc, phys_w, phys_h);
    let old_bitmap = SelectObject(mem_dc, bitmap as HGDIOBJ);
    SetMapMode(mem_dc, MM_ANISOTROPIC);
    SetWindowExtEx(mem_dc, 1000, 1000, null_mut());
    SetViewportExtEx(mem_dc, scale, scale, null_mut());
    let hdc = mem_dc;
    SetBkMode(hdc, TRANSPARENT as i32);

    fill_rect(hdc, rc, C_BG);
    frame_rect(hdc, rc, C_BORDER);

    let title_font = cached_font(&FONT_DLG_TITLE, -20, 500, "Microsoft YaHei UI");
    let word_font = cached_font(&FONT_DLG_WORD, -34, 700, "Georgia");
    let phon_font = cached_font(&FONT_DLG_PHON, -20, 500, "Segoe UI");
    let body_font = cached_font(&FONT_DLG_TRANS, -18, 500, "Microsoft YaHei UI");

    draw_text(
        hdc,
        title_font,
        C_PAPER,
        "取词",
        RECT {
            left: 24,
            top: 14,
            right: 160,
            bottom: 46,
        },
        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
    draw_text(
        hdc,
        title_font,
        C_MUTED,
        "×",
        RECT {
            left: rc.right - 52,
            top: 10,
            right: rc.right - 20,
            bottom: 42,
        },
        DT_RIGHT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );

    let card = LOOKUP.lock().unwrap().clone();
    if let Some(card) = card {
        draw_text(
            hdc,
            word_font,
            C_PAPER,
            &card.spelling,
            RECT {
                left: 24,
                top: 56,
                right: rc.right - 24,
                bottom: 104,
            },
            DT_LEFT | DT_SINGLELINE | DT_BOTTOM | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
        if !card.phonetic.trim().is_empty() {
            let shown_phonetic = if card.phonetic.starts_with('/') {
                card.phonetic.clone()
            } else {
                format!("/{}/", card.phonetic)
            };
            draw_text(
                hdc,
                phon_font,
                C_MUTED,
                &shown_phonetic,
                RECT {
                    left: 24,
                    top: 108,
                    right: rc.right - 24,
                    bottom: 132,
                },
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
            );
        }
        draw_text_clipped(
            hdc,
            body_font,
            C_PAPER,
            &clean_text(&card.translation),
            RECT {
                left: 24,
                top: 138,
                right: rc.right - 24,
                bottom: 206,
            },
            DT_LEFT | DT_TOP | DT_WORDBREAK | DT_NOPREFIX | DT_END_ELLIPSIS,
        );
    }

    draw_button(
        hdc,
        RECT {
            left: 24,
            top: rc.bottom - 52,
            right: 160,
            bottom: rc.bottom - 21,
        },
        "加入生词本",
        Some(C_COPPER),
        C_BTN_INK,
        1.0,
    );
    draw_button(
        hdc,
        RECT {
            left: 172,
            top: rc.bottom - 52,
            right: 252,
            bottom: rc.bottom - 21,
        },
        "关闭",
        None,
        C_PAPER,
        1.0,
    );

    SetMapMode(mem_dc, MM_TEXT);
    BitBlt(window_dc, 0, 0, phys_w, phys_h, mem_dc, 0, 0, SRCCOPY);
    SelectObject(mem_dc, old_bitmap);
    DeleteObject(bitmap as HGDIOBJ);
    DeleteDC(mem_dc);
    EndPaint(hwnd, &ps);
}

unsafe fn lookup_click(hwnd: HWND, x: i32, y: i32) {
    let mut client: RECT = zeroed();
    GetClientRect(hwnd, &mut client);
    let width = lpx_at(window_scale(hwnd), client.right);
    let height = lpx_at(window_scale(hwnd), client.bottom);
    if y <= 44 && x >= width - 56 {
        DestroyWindow(hwnd);
        return;
    }
    if y <= 60 {
        let mut point: POINT = zeroed();
        if GetCursorPos(&mut point) != 0 {
            let mut rect: RECT = zeroed();
            if GetWindowRect(hwnd, &mut rect) != 0 {
                *LOOKUP_DRAG.lock().unwrap() = Some((point.x, point.y, rect.left, rect.top));
                SetCapture(hwnd);
            }
        }
        return;
    }
    if y >= height - 52 && y < height - 21 {
        if (24..160).contains(&x) {
            add_lookup(hwnd);
            return;
        }
        if (172..252).contains(&x) {
            DestroyWindow(hwnd);
        }
    }
}

unsafe extern "system" fn lookup_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            draw_lookup(hwnd);
            0
        }
        WM_ERASEBKGND => 1,
        WM_DPICHANGED => {
            apply_dialog_metrics(hwnd, 380, 300);
            0
        }
        WM_LBUTTONDOWN => {
            let x = lpx_at(window_scale(hwnd), (lparam & 0xFFFF) as i16 as i32);
            let y = lpx_at(window_scale(hwnd), ((lparam >> 16) & 0xFFFF) as i16 as i32);
            lookup_click(hwnd, x, y);
            0
        }
        WM_MOUSEMOVE => {
            if let Some((cx, cy, wx, wy)) = *LOOKUP_DRAG.lock().unwrap() {
                move_dialog(hwnd, cx, cy, wx, wy);
            }
            0
        }
        WM_LBUTTONUP => {
            if LOOKUP_DRAG.lock().unwrap().is_some() {
                *LOOKUP_DRAG.lock().unwrap() = None;
                ReleaseCapture();
            }
            0
        }
        WM_CAPTURECHANGED => {
            *LOOKUP_DRAG.lock().unwrap() = None;
            0
        }
        WM_KEYDOWN => {
            match wparam {
                0x1B => {
                    DestroyWindow(hwnd);
                }
                0x0D => add_lookup(hwnd),
                _ => {}
            }
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            LOOKUP_HWND.store(0, Ordering::SeqCst);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn open_lookup() {
    // 旧窗口还开着时再次取词：关掉重开，保证窗口显示的词和随后“加入生词本”加入的词一致。
    let existing = LOOKUP_HWND.load(Ordering::SeqCst);
    if existing != 0 {
        DestroyWindow(existing as HWND);
    }
    if LOOKUP.lock().unwrap().is_none() {
        return;
    }

    let instance = GetModuleHandleW(null());
    let class = wide("DeskWordsLookupClass");
    let mut wc: WNDCLASSW = zeroed();
    wc.lpfnWndProc = Some(lookup_proc);
    wc.hInstance = instance;
    wc.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
    let icon = load_app_icon(instance);
    wc.hIcon = icon;
    wc.lpszClassName = class.as_ptr();
    let _ = RegisterClassW(&wc);

    let (x, y, width, height) = dialog_position_for_card(null_mut(), 380, 300);
    let title = wide("取词");
    let dlg = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
        class.as_ptr(),
        title.as_ptr(),
        WS_POPUP | WS_VISIBLE,
        x,
        y,
        width,
        height,
        null_mut(),
        null_mut(),
        instance,
        null(),
    );
    if dlg.is_null() {
        log("[capture] lookup window failed");
        return;
    }
    set_round(dlg);
    LOOKUP_HWND.store(dlg as isize, Ordering::SeqCst);
    // 四个对话框统一不透明，避免主卡片透明度影响阅读
    set_window_opacity(dlg, 100);
    apply_dialog_metrics(dlg, 380, 300);
    ShowWindow(dlg, SW_SHOW);
    SetForegroundWindow(dlg);
}

unsafe fn set_round(hwnd: HWND) {
    let corner = DWMWCP_ROUND_VALUE;
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_CORNER_PREFERENCE_VALUE,
        &corner as *const i32 as *const core::ffi::c_void,
        std::mem::size_of::<i32>() as u32,
    );
}

/// 设置与统计对话框宽度略小于主卡片（540 vs 600 逻辑 px）。
const DIALOG_WIDE: i32 = 540;

fn stats_dialog_size() -> (i32, i32) {
    let rows = STATS_DATA
        .lock()
        .unwrap()
        .as_ref()
        .map(|stats| stats.curve.len().max(1) as i32)
        .unwrap_or(1);
    (DIALOG_WIDE, 336 + rows * 40)
}

fn settings_dialog_size() -> (i32, i32) {
    let rows = SETTINGS_VIEW
        .lock()
        .unwrap()
        .as_ref()
        .map(|view| view.books.len() as i32)
        .unwrap_or(0);
    (DIALOG_WIDE, settings_height(rows))
}

fn restore_dialog_size() -> (i32, i32) {
    (
        460,
        RESTORE_LIST_Y + restore_rows_shown() * RESTORE_ROW_H + 14 + 31 + 24,
    )
}

unsafe fn draw_stats(hwnd: HWND) {
    let mut ps: PAINTSTRUCT = zeroed();
    let window_dc = BeginPaint(hwnd, &mut ps);
    let mut client: RECT = zeroed();
    GetClientRect(hwnd, &mut client);
    let phys_w = client.right.max(1);
    let phys_h = client.bottom.max(1);
    let scale = window_scale(hwnd);
    let rc = RECT {
        left: 0,
        top: 0,
        right: (phys_w * 1000 / scale).max(1),
        bottom: (phys_h * 1000 / scale).max(1),
    };
    let mem_dc = CreateCompatibleDC(window_dc);
    let bitmap = CreateCompatibleBitmap(window_dc, phys_w, phys_h);
    let old_bitmap = SelectObject(mem_dc, bitmap as HGDIOBJ);
    SetMapMode(mem_dc, MM_ANISOTROPIC);
    SetWindowExtEx(mem_dc, 1000, 1000, null_mut());
    SetViewportExtEx(mem_dc, scale, scale, null_mut());
    let hdc = mem_dc;
    SetBkMode(hdc, TRANSPARENT as i32);

    fill_rect(hdc, rc, C_BG);
    frame_rect(hdc, rc, C_BORDER);

    let title_font = cached_font(&FONT_DLG_TITLE, -20, 500, "Microsoft YaHei UI");
    let value_font = cached_font(&FONT_DLG_STAT, -28, 700, "Georgia");
    let label_font = cached_font(&FONT_DLG_LABEL, -15, 500, "Microsoft YaHei UI");
    let small_font = cached_font(&FONT_DLG_SMALL, -14, 400, "Microsoft YaHei UI");

    draw_text(
        hdc,
        title_font,
        C_PAPER,
        "学习统计",
        RECT {
            left: 24,
            top: 16,
            right: 240,
            bottom: 48,
        },
        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
    draw_text(
        hdc,
        title_font,
        C_MUTED,
        "×",
        RECT {
            left: rc.right - 52,
            top: 12,
            right: rc.right - 20,
            bottom: 44,
        },
        DT_RIGHT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );

    let stats = STATS_DATA.lock().unwrap().clone();
    if let Some(stats) = stats {
        let metrics = [
            ("今日作答", format!("{}", stats.today_done)),
            ("待复习", format!("{}", stats.due)),
            ("连续天数", format!("{} 天", stats.streak)),
            ("正确率", format!("{:.1}%", stats.accuracy * 100.0)),
        ];
        let col_w = (rc.right - 48 - 16) / 2;
        for (index, (label, value)) in metrics.iter().enumerate() {
            let x = 24 + (index as i32 % 2) * (col_w + 16);
            let y = 64 + (index as i32 / 2) * 88;
            let card = RECT {
                left: x,
                top: y,
                right: x + col_w,
                bottom: y + 76,
            };
            fill_rect(hdc, card, C_SURFACE);
            frame_rect(hdc, card, C_LINE);
            draw_text(
                hdc,
                label_font,
                C_LABEL,
                label,
                RECT {
                    left: x + 14,
                    top: y + 10,
                    right: x + col_w - 14,
                    bottom: y + 30,
                },
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );
            draw_text(
                hdc,
                value_font,
                C_PAPER,
                value,
                RECT {
                    left: x + 14,
                    top: y + 32,
                    right: x + col_w - 14,
                    bottom: y + 70,
                },
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );
        }

        draw_rule(hdc, 24, rc.right - 24, 236, C_LINE);
        draw_text(
            hdc,
            label_font,
            C_LABEL,
            "遗忘曲线",
            RECT {
                left: 24,
                top: 246,
                right: 160,
                bottom: 268,
            },
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );

        if stats.curve.is_empty() {
            draw_text(
                hdc,
                label_font,
                C_MUTED,
                "数据积累中…",
                RECT {
                    left: 24,
                    top: 276,
                    right: 260,
                    bottom: 298,
                },
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );
        } else {
            for (index, (bucket, rate, samples)) in stats.curve.iter().enumerate() {
                let y = 276 + index as i32 * 40;
                draw_text(
                    hdc,
                    label_font,
                    C_MUTED,
                    bucket,
                    RECT {
                        left: 24,
                        top: y,
                        right: 112,
                        bottom: y + 22,
                    },
                    DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
                );
                let track = RECT {
                    left: 118,
                    top: y + 7,
                    right: rc.right - 160,
                    bottom: y + 15,
                };
                fill_rect(hdc, track, C_DIMLINE);
                let width = ((track.right - track.left) as f64 * rate.clamp(0.0, 1.0)) as i32;
                if width > 0 {
                    fill_rect(
                        hdc,
                        RECT {
                            left: track.left,
                            top: track.top,
                            right: track.left + width,
                            bottom: track.bottom,
                        },
                        C_COPPER,
                    );
                }
                draw_text(
                    hdc,
                    small_font,
                    C_MUTED,
                    &format!("{:.0}%  ({} 次)", rate * 100.0, samples),
                    RECT {
                        left: rc.right - 152,
                        top: y,
                        right: rc.right - 20,
                        bottom: y + 22,
                    },
                    DT_RIGHT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
                );
            }
        }

        draw_text(
            hdc,
            small_font,
            C_MUTED,
            &format!("共 {} 次作答", stats.total_events),
            RECT {
                left: 24,
                top: rc.bottom - 40,
                right: rc.right - 24,
                bottom: rc.bottom - 18,
            },
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
    }

    SetMapMode(mem_dc, MM_TEXT);
    BitBlt(window_dc, 0, 0, phys_w, phys_h, mem_dc, 0, 0, SRCCOPY);
    SelectObject(mem_dc, old_bitmap);
    DeleteObject(bitmap as HGDIOBJ);
    DeleteDC(mem_dc);
    EndPaint(hwnd, &ps);
}

unsafe extern "system" fn stats_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            draw_stats(hwnd);
            0
        }
        WM_ERASEBKGND => 1,
        WM_DPICHANGED => {
            let (width, height) = stats_dialog_size();
            apply_dialog_metrics(hwnd, width, height);
            0
        }
        WM_LBUTTONDOWN => {
            let mut client: RECT = zeroed();
            GetClientRect(hwnd, &mut client);
            let width = lpx_at(window_scale(hwnd), client.right);
            let (x, y) = dialog_point(hwnd, lparam);
            if y <= 48 && x >= width - 56 {
                DestroyWindow(hwnd);
            } else if y <= 60 {
                let mut point: POINT = zeroed();
                if GetCursorPos(&mut point) != 0 {
                    let mut rect: RECT = zeroed();
                    if GetWindowRect(hwnd, &mut rect) != 0 {
                        *STATS_DRAG.lock().unwrap() = Some((point.x, point.y, rect.left, rect.top));
                        SetCapture(hwnd);
                    }
                }
            }
            0
        }
        WM_MOUSEMOVE => {
            if let Some((cx, cy, wx, wy)) = *STATS_DRAG.lock().unwrap() {
                move_dialog(hwnd, cx, cy, wx, wy);
            }
            0
        }
        WM_LBUTTONUP => {
            if STATS_DRAG.lock().unwrap().is_some() {
                *STATS_DRAG.lock().unwrap() = None;
                ReleaseCapture();
            }
            0
        }
        WM_CAPTURECHANGED => {
            *STATS_DRAG.lock().unwrap() = None;
            0
        }
        WM_KEYDOWN => {
            match wparam {
                0x1B | 0x0D | 0x20 => {
                    DestroyWindow(hwnd);
                }
                _ => {}
            }
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            STATS_HWND.store(0, Ordering::SeqCst);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn open_stats() {
    if STATS_HWND.load(Ordering::SeqCst) != 0 {
        return;
    }
    let stats = {
        let ui = UI.lock().unwrap();
        ui.store
            .as_ref()
            .and_then(|store| store.stats(today_days()).ok())
    };
    let Some(stats) = stats else {
        log("[stats] unavailable");
        return;
    };
    let rows = stats.curve.len().max(1) as i32;
    *STATS_DATA.lock().unwrap() = Some(stats);

    let instance = GetModuleHandleW(null());
    let class = wide("DeskWordsStatsClass");
    let mut wc: WNDCLASSW = zeroed();
    wc.lpfnWndProc = Some(stats_proc);
    wc.hInstance = instance;
    wc.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
    let icon = load_app_icon(instance);
    wc.hIcon = icon;
    wc.lpszClassName = class.as_ptr();
    let _ = RegisterClassW(&wc);

    let (x, y, width, height) = dialog_position_for_card(null_mut(), DIALOG_WIDE, 336 + rows * 40);
    let title = wide("DeskWords 统计");
    let dlg = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
        class.as_ptr(),
        title.as_ptr(),
        WS_POPUP | WS_VISIBLE,
        x,
        y,
        width,
        height,
        null_mut(),
        null_mut(),
        instance,
        null(),
    );
    if dlg.is_null() {
        log("[stats] create window failed");
        return;
    }
    set_round(dlg);
    STATS_HWND.store(dlg as isize, Ordering::SeqCst);
    // 四个对话框统一不透明，避免主卡片透明度影响阅读
    set_window_opacity(dlg, 100);
    let (width, height) = stats_dialog_size();
    apply_dialog_metrics(dlg, width, height);
    ShowWindow(dlg, SW_SHOW);
    SetForegroundWindow(dlg);
}

struct BackupEntry {
    name: String,
    label: String,
    stamp: u64,
}

/// 公历日期（Howard Hinnant 的 civil_from_days）：1970-01-01 起的天数 → 年月日。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month as u32, day as u32)
}

fn backup_time_text(meta: Option<&std::fs::Metadata>) -> String {
    use std::os::windows::fs::MetadataExt;
    let Some(meta) = meta else {
        return "时间未知".to_string();
    };
    let ticks = meta.last_write_time();
    let file_time = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut local: FILETIME = unsafe { zeroed() };
    if unsafe { FileTimeToLocalFileTime(&file_time, &mut local) } == 0 {
        return "时间未知".to_string();
    }
    let ticks = u64::from(local.dwLowDateTime) | (u64::from(local.dwHighDateTime) << 32);
    let seconds = (ticks / 10_000_000) as i64 - 11_644_473_600;
    let (year, month, day) = civil_from_days(seconds.div_euclid(86_400));
    let day_seconds = seconds.rem_euclid(86_400);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        year,
        month,
        day,
        day_seconds / 3_600,
        (day_seconds % 3_600) / 60
    )
}

fn backup_files() -> Vec<BackupEntry> {
    let Some(dir) = data_dir() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(dir.join("backups")) else {
        return Vec::new();
    };
    let mut items: Vec<BackupEntry> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("db") {
                return None;
            }
            let name = path.file_name()?.to_string_lossy().to_string();
            let meta = entry.metadata().ok();
            let modified = meta.as_ref().and_then(|meta| meta.modified().ok());
            let stamp = modified
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_secs())
                .unwrap_or(0);
            let size_kb = meta
                .as_ref()
                .map(|meta| meta.len().div_ceil(1024))
                .unwrap_or(0);
            let label = format!(
                "{}  {}  {} KB",
                backup_time_text(meta.as_ref()),
                backup_kind(&name),
                size_kb
            );
            Some(BackupEntry { name, label, stamp })
        })
        .collect();
    items.sort_by(|a, b| b.stamp.cmp(&a.stamp).then_with(|| b.name.cmp(&a.name)));
    items
}

/// 恢复失败原因：非模态显示在恢复窗口里，窗口保持打开（决策 5）。
static RESTORE_ERROR: Mutex<Option<String>> = Mutex::new(None);
static RESTORE_BUSY: AtomicBool = AtomicBool::new(false);

fn clear_restore_error() {
    *RESTORE_ERROR.lock().unwrap() = None;
}

fn set_restore_error(message: &str) {
    *RESTORE_ERROR.lock().unwrap() = Some(message.to_string());
}

unsafe fn refresh_card_window() {
    let card = CARD_HWND.load(Ordering::SeqCst);
    if card != 0 {
        InvalidateRect(card as HWND, null(), 1);
    }
}

/// 阶段式恢复（DW-001，决策 5）：
/// 校验源备份 → 生成并校验恢复前快照 → 复制到临时文件并校验 → 关闭连接
/// → 原子替换 → 重开并校验；任一步失败都不覆盖当前库，重开失败则回滚快照。
unsafe fn restore_backup(file_name: &str) -> bool {
    let Some(dir) = data_dir() else {
        set_restore_error("无法定位数据目录，现有数据未改动");
        return false;
    };
    let source = dir.join("backups").join(file_name);
    if !source.is_file() {
        log("[restore] backup file missing");
        set_restore_error("备份文件不存在，现有数据未改动");
        return false;
    }
    // 阶段 1：验证备份。旧版整库备份（内容+进度）在恢复时按当前内容库转换。
    let legacy_source =
        !matches!(verify_progress_file(&source), Ok(true)) && is_legacy_database(&source);
    if !legacy_source && !backup_file_valid(&source) {
        log("[restore] backup validation failed");
        set_restore_error("备份文件已损坏或与当前版本不兼容，现有数据未改动");
        return false;
    }
    // 阶段 2–3：恢复前快照必须成功且通过校验，否则禁止继续。
    let Some(snapshot) = backup_now(&format!("pre-restore-{}", now_secs())) else {
        log("[restore] pre-restore backup failed");
        set_restore_error("恢复前备份当前数据失败，已中止恢复");
        return false;
    };
    if !backup_file_valid(&snapshot) {
        log("[restore] pre-restore backup validation failed");
        let _ = std::fs::remove_file(&snapshot);
        set_restore_error("恢复前备份校验失败，已中止恢复");
        return false;
    }
    let database = dir.join("deskwords.db");
    let staging = dir.join(format!("deskwords.db.restore-{}", std::process::id()));
    // 阶段 4–5：复制/转换到临时进度库并再次校验，失败不触碰正式库。
    let staged = if legacy_source {
        let Some(identity) = current_content_identity(&dir) else {
            log("[restore] current content identity unavailable");
            set_restore_error("无法读取当前内容库，现有数据未改动");
            return false;
        };
        extract_legacy_progress(&source, &identity, &staging).is_ok()
    } else {
        std::fs::copy(&source, &staging).is_ok()
    };
    if !staged || !backup_file_valid(&staging) {
        log("[restore] staged progress validation failed");
        let _ = std::fs::remove_file(&staging);
        set_restore_error("备份文件校验失败，现有数据未改动");
        return false;
    }
    // 阶段 6：关闭数据库连接，释放文件句柄。
    {
        let mut ui = UI.lock().unwrap();
        ui.store = None;
    }
    // 阶段 7：同目录原子替换（rename 覆盖目标）。失败时原库未被改动。
    if let Err(err) = std::fs::rename(&staging, &database) {
        log(&format!("[restore] replace failed: {err}"));
        let _ = std::fs::remove_file(&staging);
        let mut ui = UI.lock().unwrap();
        ui.store = open_store();
        refresh(&mut ui);
        drop(ui);
        refresh_card_window();
        set_restore_error("替换数据库失败，现有数据未改动");
        return false;
    }
    // 阶段 8–9：重新打开并校验；失败则回滚到恢复前快照。
    let mut ui = UI.lock().unwrap();
    ui.store = open_store();
    let reopened = match ui.store.as_ref() {
        Some(store) => store.integrity_check().unwrap_or(false),
        None => false,
    };
    if !reopened {
        log("[restore] reopened database invalid, rolling back");
        ui.store = None; // 先释放新连接，才能替换文件
        let rollback_staging = dir.join(format!("deskwords.db.rollback-{}", std::process::id()));
        // 用快照副本回滚并复验；只有文件替换、重新打开与完整性检查全部成功，
        // 才允许提示“已回滚到恢复前数据”。原始 pre-restore 快照保留不动（DW-001 复审）。
        let files_ok = replace_database_from(&database, &snapshot, &rollback_staging);
        ui.store = open_store();
        let rollback_ok = files_ok
            && ui
                .store
                .as_ref()
                .is_some_and(|store| store.integrity_check().unwrap_or(false));
        refresh(&mut ui);
        drop(ui);
        refresh_card_window();
        if rollback_ok {
            set_restore_error("恢复后的数据库无法打开，已回滚到恢复前数据");
        } else {
            set_restore_error("恢复失败且回滚未成功，请从 backups 目录手动恢复 pre-restore 备份");
        }
        return false;
    }
    // 阶段 10：成功。数据库整体换了一份，当日队列必须按新库重建（DW-004）。
    invalidate_session_queue(&mut ui);
    refresh(&mut ui);
    drop(ui);
    refresh_card_window();
    clear_restore_error();
    log(&format!(
        "[restore] restored {file_name} (legacy={legacy_source})"
    ));
    true
}

static RESTORE_FILES: Mutex<Vec<BackupEntry>> = Mutex::new(Vec::new());
static RESTORE_SELECTED: AtomicIsize = AtomicIsize::new(0);
static RESTORE_SCROLL: AtomicIsize = AtomicIsize::new(0);
static RESTORE_VISIBLE: AtomicIsize = AtomicIsize::new(0);
static RESTORE_DRAG: Mutex<Option<(i32, i32, i32, i32)>> = Mutex::new(None);

const RESTORE_ROW_H: i32 = 32;
const RESTORE_LIST_Y: i32 = 90;
const RESTORE_CHROME_H: i32 = RESTORE_LIST_Y + 14 + 31 + 24;

fn restore_row_count() -> i32 {
    RESTORE_FILES.lock().unwrap().len() as i32
}

fn restore_visible_rows() -> i32 {
    RESTORE_VISIBLE.load(Ordering::SeqCst).max(1) as i32
}

fn restore_rows_shown() -> i32 {
    restore_row_count().min(restore_visible_rows()).max(1)
}

unsafe fn restore_scroll_to(hwnd: HWND, target: i32) {
    let count = restore_row_count();
    let visible = restore_visible_rows();
    let max_scroll = (count - visible).max(0);
    let scroll = target.clamp(0, max_scroll);
    RESTORE_SCROLL.store(scroll as isize, Ordering::SeqCst);
    // 选中行滚出可视区时把选中带回可见范围，避免“恢复”作用于看不见的行。
    let selected = RESTORE_SELECTED.load(Ordering::SeqCst) as i32;
    if count > 0 && !(scroll..scroll + visible).contains(&selected) {
        let selected = scroll.clamp(0, count - 1);
        RESTORE_SELECTED.store(selected as isize, Ordering::SeqCst);
    }
    InvalidateRect(hwnd, null(), 1);
}

unsafe fn restore_scroll_by(hwnd: HWND, delta: i32) {
    let current = RESTORE_SCROLL.load(Ordering::SeqCst) as i32;
    restore_scroll_to(hwnd, current + delta);
}

unsafe fn restore_select(hwnd: HWND, index: i32) {
    let count = restore_row_count();
    if count == 0 {
        return;
    }
    let index = index.clamp(0, count - 1);
    RESTORE_SELECTED.store(index as isize, Ordering::SeqCst);
    let scroll = RESTORE_SCROLL.load(Ordering::SeqCst) as i32;
    let visible = restore_visible_rows();
    if index < scroll {
        restore_scroll_to(hwnd, index);
    } else if index >= scroll + visible {
        restore_scroll_to(hwnd, index - visible + 1);
    } else {
        InvalidateRect(hwnd, null(), 1);
    }
}

unsafe fn restore_selected_backup(hwnd: HWND) {
    if RESTORE_BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    let index = RESTORE_SELECTED.load(Ordering::SeqCst).max(0) as usize;
    let name = RESTORE_FILES
        .lock()
        .unwrap()
        .get(index)
        .map(|entry| entry.name.clone());
    let Some(name) = name else {
        RESTORE_BUSY.store(false, Ordering::SeqCst);
        return;
    };
    let restored = restore_backup(&name);
    RESTORE_BUSY.store(false, Ordering::SeqCst);
    if restored {
        DestroyWindow(hwnd);
        // 数据整体换了一份，设置窗口里的词书/额度已过期，直接关掉。
        let settings = SETTINGS_HWND.load(Ordering::SeqCst);
        if settings != 0 {
            DestroyWindow(settings as HWND);
        }
    } else {
        // 决策 5：恢复失败必须保留窗口并提示，不能关窗后静默失败。
        InvalidateRect(hwnd, null(), 1);
    }
}

unsafe fn draw_restore(hwnd: HWND) {
    let mut ps: PAINTSTRUCT = zeroed();
    let window_dc = BeginPaint(hwnd, &mut ps);
    let mut client: RECT = zeroed();
    GetClientRect(hwnd, &mut client);
    let phys_w = client.right.max(1);
    let phys_h = client.bottom.max(1);
    let scale = window_scale(hwnd);
    let rc = RECT {
        left: 0,
        top: 0,
        right: (phys_w * 1000 / scale).max(1),
        bottom: (phys_h * 1000 / scale).max(1),
    };
    let mem_dc = CreateCompatibleDC(window_dc);
    let bitmap = CreateCompatibleBitmap(window_dc, phys_w, phys_h);
    let old_bitmap = SelectObject(mem_dc, bitmap as HGDIOBJ);
    SetMapMode(mem_dc, MM_ANISOTROPIC);
    SetWindowExtEx(mem_dc, 1000, 1000, null_mut());
    SetViewportExtEx(mem_dc, scale, scale, null_mut());
    let hdc = mem_dc;
    SetBkMode(hdc, TRANSPARENT as i32);

    fill_rect(hdc, rc, C_BG);
    frame_rect(hdc, rc, C_BORDER);

    let title_font = cached_font(&FONT_DLG_TITLE, -20, 500, "Microsoft YaHei UI");
    let body_font = cached_font(&FONT_DLG_BODY, -16, 500, "Microsoft YaHei UI");
    let small_font = cached_font(&FONT_DLG_SMALL, -14, 400, "Microsoft YaHei UI");

    draw_text(
        hdc,
        title_font,
        C_PAPER,
        "从备份恢复",
        RECT {
            left: 24,
            top: 14,
            right: 240,
            bottom: 46,
        },
        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
    draw_text(
        hdc,
        title_font,
        C_MUTED,
        "×",
        RECT {
            left: rc.right - 52,
            top: 10,
            right: rc.right - 20,
            bottom: 42,
        },
        DT_RIGHT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
    match RESTORE_ERROR.lock().unwrap().as_deref() {
        Some(message) => draw_text(
            hdc,
            small_font,
            C_RED,
            message,
            RECT {
                left: 24,
                top: 54,
                right: rc.right - 24,
                bottom: 76,
            },
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
        ),
        None => draw_text(
            hdc,
            small_font,
            C_MUTED,
            "恢复前会自动保存当前数据",
            RECT {
                left: 24,
                top: 54,
                right: rc.right - 24,
                bottom: 76,
            },
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        ),
    }

    let files = RESTORE_FILES.lock().unwrap();
    let count = files.len() as i32;
    let selected = RESTORE_SELECTED.load(Ordering::SeqCst).max(0) as usize;
    let visible = restore_visible_rows();
    let max_scroll = (count - visible).max(0);
    let scroll = (RESTORE_SCROLL.load(Ordering::SeqCst) as i32).clamp(0, max_scroll);
    if files.is_empty() {
        draw_text(
            hdc,
            body_font,
            C_MUTED,
            "没有可用备份，先在设置里导出一次",
            RECT {
                left: 24,
                top: 96,
                right: rc.right - 24,
                bottom: 126,
            },
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
    } else {
        for index in scroll..(scroll + visible).min(count) {
            let y = RESTORE_LIST_Y + (index - scroll) * RESTORE_ROW_H;
            let row = RECT {
                left: 24,
                top: y,
                right: rc.right - 24,
                bottom: y + 30,
            };
            if index as usize == selected {
                fill_rect(hdc, row, C_SURFACE);
                frame_rect(hdc, row, C_COPPER);
            } else {
                frame_rect(hdc, row, C_LINE);
            }
            draw_text(
                hdc,
                body_font,
                if index as usize == selected {
                    C_PAPER
                } else {
                    C_MUTED
                },
                &files[index as usize].label,
                RECT {
                    left: 36,
                    top: y,
                    right: rc.right - 36,
                    bottom: y + 30,
                },
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS,
            );
        }
        if count > visible {
            // 滚动条：位置与长度反映当前滚动进度，避免用户以为列表只有这些。
            let track = RECT {
                left: rc.right - 14,
                top: RESTORE_LIST_Y,
                right: rc.right - 10,
                bottom: RESTORE_LIST_Y + visible * RESTORE_ROW_H - 2,
            };
            frame_rect(hdc, track, C_LINE);
            let track_h = (track.bottom - track.top).max(1);
            let thumb_h = (track_h * visible / count).clamp(16, track_h);
            let travel = (track_h - thumb_h).max(0);
            let offset = travel * scroll / max_scroll.max(1);
            let thumb = RECT {
                left: track.left,
                top: track.top + offset,
                right: track.right,
                bottom: track.top + offset + thumb_h,
            };
            fill_rect(hdc, thumb, C_COPPER);
        }
    }
    let rows = count.min(visible).max(1);
    drop(files);

    let buttons_y = RESTORE_LIST_Y + rows * RESTORE_ROW_H + 14;
    draw_button(
        hdc,
        RECT {
            left: rc.right - 196,
            top: buttons_y,
            right: rc.right - 108,
            bottom: buttons_y + 31,
        },
        "取消",
        None,
        C_PAPER,
        1.0,
    );
    draw_button(
        hdc,
        RECT {
            left: rc.right - 100,
            top: buttons_y,
            right: rc.right - 20,
            bottom: buttons_y + 31,
        },
        "恢复",
        if count > 0 { Some(C_COPPER) } else { None },
        if count > 0 { C_BTN_INK } else { C_MUTED },
        1.0,
    );

    SetMapMode(mem_dc, MM_TEXT);
    BitBlt(window_dc, 0, 0, phys_w, phys_h, mem_dc, 0, 0, SRCCOPY);
    SelectObject(mem_dc, old_bitmap);
    DeleteObject(bitmap as HGDIOBJ);
    DeleteDC(mem_dc);
    EndPaint(hwnd, &ps);
}

unsafe fn restore_click(hwnd: HWND, x: i32, y: i32) {
    let mut client: RECT = zeroed();
    GetClientRect(hwnd, &mut client);
    let width = lpx_at(window_scale(hwnd), client.right);
    if y <= 44 && x >= width - 56 {
        DestroyWindow(hwnd);
        return;
    }
    if y <= 60 {
        let mut point: POINT = zeroed();
        if GetCursorPos(&mut point) != 0 {
            let mut rect: RECT = zeroed();
            if GetWindowRect(hwnd, &mut rect) != 0 {
                *RESTORE_DRAG.lock().unwrap() = Some((point.x, point.y, rect.left, rect.top));
                SetCapture(hwnd);
            }
        }
        return;
    }

    let count = restore_row_count();
    let rows = restore_rows_shown();
    let scroll = RESTORE_SCROLL.load(Ordering::SeqCst) as i32;
    if count > 0
        && y >= RESTORE_LIST_Y
        && y < RESTORE_LIST_Y + rows * RESTORE_ROW_H
        && x >= 24
        && x < width - 24
    {
        let index = scroll + (y - RESTORE_LIST_Y) / RESTORE_ROW_H;
        if index < count {
            restore_select(hwnd, index);
        }
        return;
    }

    let buttons_y = RESTORE_LIST_Y + rows * RESTORE_ROW_H + 14;
    if y >= buttons_y && y < buttons_y + 31 {
        if (width - 196..width - 108).contains(&x) {
            DestroyWindow(hwnd);
        } else if (width - 100..width - 20).contains(&x) {
            restore_selected_backup(hwnd);
        }
    }
}

unsafe extern "system" fn restore_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            draw_restore(hwnd);
            0
        }
        WM_ERASEBKGND => 1,
        WM_DPICHANGED => {
            let (width, height) = restore_dialog_size();
            apply_dialog_metrics(hwnd, width, height);
            0
        }
        WM_LBUTTONDOWN => {
            let x = lpx_at(window_scale(hwnd), (lparam & 0xFFFF) as i16 as i32);
            let y = lpx_at(window_scale(hwnd), ((lparam >> 16) & 0xFFFF) as i16 as i32);
            restore_click(hwnd, x, y);
            0
        }
        WM_MOUSEMOVE => {
            if let Some((cx, cy, wx, wy)) = *RESTORE_DRAG.lock().unwrap() {
                move_dialog(hwnd, cx, cy, wx, wy);
            }
            0
        }
        WM_LBUTTONUP => {
            if RESTORE_DRAG.lock().unwrap().is_some() {
                *RESTORE_DRAG.lock().unwrap() = None;
                ReleaseCapture();
            }
            0
        }
        WM_CAPTURECHANGED => {
            *RESTORE_DRAG.lock().unwrap() = None;
            0
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam >> 16) & 0xFFFF) as i16 as i32;
            // 一格滚轮（120）滚 3 行；触摸板的零碎增量按方向滚 1 行。
            let rows = if delta.abs() >= 120 {
                delta / 120 * 3
            } else {
                delta.signum()
            };
            restore_scroll_by(hwnd, -rows);
            0
        }
        WM_KEYDOWN => {
            let count = restore_row_count();
            let selected = RESTORE_SELECTED.load(Ordering::SeqCst) as i32;
            let page = restore_visible_rows();
            match wparam {
                0x1B => {
                    DestroyWindow(hwnd);
                }
                0x0D => restore_selected_backup(hwnd),
                0x26 => restore_select(hwnd, selected - 1),
                0x28 => restore_select(hwnd, selected + 1),
                0x21 => restore_select(hwnd, selected - page),
                0x22 => restore_select(hwnd, selected + page),
                0x24 => restore_select(hwnd, 0),
                0x23 => restore_select(hwnd, count - 1),
                _ => {}
            }
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            RESTORE_HWND.store(0, Ordering::SeqCst);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn open_restore() {
    if RESTORE_HWND.load(Ordering::SeqCst) != 0 {
        return;
    }
    let entries = backup_files();
    clear_restore_error();
    let count = entries.len() as i32;
    if count == 0 {
        log("[restore] no backups found");
    }
    RESTORE_SELECTED.store(0, Ordering::SeqCst);
    RESTORE_SCROLL.store(0, Ordering::SeqCst);
    *RESTORE_FILES.lock().unwrap() = entries;

    // 按所在屏的工作区限制可见行数，列表超出时滚动，按钮始终留在窗口内。
    let work = dialog_work_area();
    let work_h = (work.bottom - work.top) * 1000 / scale_permille();
    let visible = ((work_h - RESTORE_CHROME_H - 16) / RESTORE_ROW_H).clamp(3, 40);
    RESTORE_VISIBLE.store(visible as isize, Ordering::SeqCst);

    let instance = GetModuleHandleW(null());
    let class = wide("DeskWordsRestoreClass");
    let mut wc: WNDCLASSW = zeroed();
    wc.lpfnWndProc = Some(restore_proc);
    wc.hInstance = instance;
    wc.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
    let icon = load_app_icon(instance);
    wc.hIcon = icon;
    wc.lpszClassName = class.as_ptr();
    let _ = RegisterClassW(&wc);

    let rows = count.clamp(1, visible);
    let (x, y, width, height) = dialog_position_for_card(
        null_mut(),
        460,
        RESTORE_LIST_Y + rows * RESTORE_ROW_H + 14 + 31 + 24,
    );
    let title = wide("从备份恢复");
    let dlg = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
        class.as_ptr(),
        title.as_ptr(),
        WS_POPUP | WS_VISIBLE,
        x,
        y,
        width,
        height,
        null_mut(),
        null_mut(),
        instance,
        null(),
    );
    if dlg.is_null() {
        log("[restore] create window failed");
        return;
    }
    set_round(dlg);
    RESTORE_HWND.store(dlg as isize, Ordering::SeqCst);
    // 四个对话框统一不透明，避免主卡片透明度影响阅读
    set_window_opacity(dlg, 100);
    let (width, height) = restore_dialog_size();
    apply_dialog_metrics(dlg, width, height);
    ShowWindow(dlg, SW_SHOW);
    SetForegroundWindow(dlg);
}

unsafe fn open_settings() {
    if SETTINGS_HWND.load(Ordering::SeqCst) != 0 {
        return;
    }
    let (books, enabled, limit, scheme, accent, opacity) = {
        let ui = UI.lock().unwrap();
        match ui.store.as_ref() {
            Some(store) => (
                store.books().unwrap_or_default(),
                store.enabled_book_ids().unwrap_or_default(),
                store.daily_new_limit().unwrap_or(20),
                store
                    .setting("hotkey_scheme")
                    .ok()
                    .flatten()
                    .and_then(|value| value.parse::<i64>().ok())
                    .map(normalize_hotkey_scheme)
                    .unwrap_or(0),
                store
                    .setting("accent")
                    .ok()
                    .flatten()
                    .and_then(|value| value.parse::<i64>().ok())
                    .unwrap_or(0)
                    .clamp(0, 1),
                store
                    .setting("opacity")
                    .ok()
                    .flatten()
                    .and_then(|value| value.parse::<i64>().ok())
                    .unwrap_or(100)
                    .clamp(OPACITY_MIN, 100),
            ),
            None => (Vec::new(), Vec::new(), 20, 0, 0, 100),
        }
    };
    *SETTINGS_VIEW.lock().unwrap() = Some(SettingsView {
        books,
        enabled,
        limit,
        scheme,
        accent,
        opacity,
        error: String::new(),
    });

    let instance = GetModuleHandleW(null());
    let class = wide("DeskWordsSettingsClass");
    let mut wc: WNDCLASSW = zeroed();
    wc.lpfnWndProc = Some(settings_proc);
    wc.hInstance = instance;
    wc.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
    let icon = load_app_icon(instance);
    wc.hIcon = icon;
    wc.lpszClassName = class.as_ptr();
    let _ = RegisterClassW(&wc);

    let rows = SETTINGS_VIEW
        .lock()
        .unwrap()
        .as_ref()
        .map(|view| view.books.len() as i32)
        .unwrap_or(0);
    let (x, y, width, height) =
        dialog_position_for_card(null_mut(), DIALOG_WIDE, settings_height(rows));
    let title = wide("DeskWords 设置");
    let dlg = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
        class.as_ptr(),
        title.as_ptr(),
        WS_POPUP | WS_VISIBLE,
        x,
        y,
        width,
        height,
        null_mut(),
        null_mut(),
        instance,
        null(),
    );
    if dlg.is_null() {
        log("[settings] create window failed");
        return;
    }
    set_round(dlg);
    SETTINGS_HWND.store(dlg as isize, Ordering::SeqCst);
    // 四个对话框统一不透明，避免主卡片透明度影响阅读
    set_window_opacity(dlg, 100);
    let (width, height) = settings_dialog_size();
    apply_dialog_metrics(dlg, width, height);
    ShowWindow(dlg, SW_SHOW);
    SetForegroundWindow(dlg);
}

unsafe fn handle_hotkey(hwnd: HWND, id: i32) {
    match id {
        HK_UNKNOWN => answer(hwnd, Grade::Unknown),
        HK_KNOW => answer(hwnd, Grade::Know),
        HK_FUZZY => answer(hwnd, Grade::Fuzzy),
        HK_CAPTURE => do_capture(),
        HK_QUIT => {
            log("[hotkey] quit");
            DestroyWindow(hwnd);
        }
        _ => {}
    }
}

unsafe fn register_hotkey(hwnd: HWND, id: i32, vk: u32, label: &str, mods: u32) -> bool {
    if RegisterHotKey(hwnd, id, mods, vk) == 0 {
        log(&format!(
            "[init] hotkey {label} failed, code {} (1409 = taken)",
            GetLastError()
        ));
        false
    } else {
        debug_log(&format!("[hotkey] {label} registered"));
        true
    }
}

/// 0 = Ctrl+Alt，2 = F6–F10；旧方案 `Ctrl+Alt+Shift`（值 1）已下线，历史值按 0 处理。
///
/// 避开输入法惯用的 Ctrl+Shift / Alt+Shift，以及被系统占用的 Win 组合。
unsafe fn apply_hotkeys(hwnd: HWND, scheme: i64) -> bool {
    let scheme = normalize_hotkey_scheme(scheme);
    log(&format!("[hotkey] applying scheme {scheme}"));
    for id in [HK_UNKNOWN, HK_KNOW, HK_FUZZY, HK_CAPTURE, HK_QUIT] {
        UnregisterHotKey(hwnd, id);
    }

    let (mods, keys) = hotkey_binding(scheme);

    let labels = ["不认识", "认识", "模糊", "取词", "退出"];
    let ids = [HK_UNKNOWN, HK_KNOW, HK_FUZZY, HK_CAPTURE, HK_QUIT];
    let mut all_ok = true;
    for index in 0..5 {
        all_ok &= register_hotkey(hwnd, ids[index], keys[index], labels[index], mods);
    }

    if all_ok {
        HOTKEY_SCHEME.store(scheme as isize, Ordering::SeqCst);
    } else {
        log("[hotkey] some hotkeys unavailable, scheme not applied");
    }
    all_ok
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let n = MSG_COUNT.fetch_add(1, Ordering::SeqCst);
    if n < 300 {
        debug_log(&format!("[msg {n}] 0x{msg:04X}"));
    }
    match msg {
        WM_PAINT => {
            paint(hwnd);
            0
        }
        WM_ERASEBKGND => 1,
        WM_MOUSEMOVE => {
            if DRAGGING.load(Ordering::SeqCst) {
                let mut point: POINT = zeroed();
                if GetCursorPos(&mut point) != 0 {
                    let dx = point.x as isize - DRAG_CURSOR_X.load(Ordering::SeqCst);
                    let dy = point.y as isize - DRAG_CURSOR_Y.load(Ordering::SeqCst);
                    if dx.abs() > 2 || dy.abs() > 2 {
                        DRAG_MOVED.store(true, Ordering::SeqCst);
                    }
                    let mut rect: RECT = zeroed();
                    if GetWindowRect(hwnd, &mut rect) == 0 {
                        return 0;
                    }
                    let work = window_work_area(hwnd);
                    let width = rect.right - rect.left;
                    let height = rect.bottom - rect.top;
                    let max_left = (work.right - width).max(work.left);
                    let max_top = (work.bottom - height).max(work.top);
                    let left = ((DRAG_WINDOW_X.load(Ordering::SeqCst) + dx) as i32)
                        .clamp(work.left, max_left);
                    let top = ((DRAG_WINDOW_Y.load(Ordering::SeqCst) + dy) as i32)
                        .clamp(work.top, max_top);
                    SetWindowPos(
                        hwnd,
                        null_mut(),
                        left,
                        top,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            } else {
                let entered = TRACKING.swap(1, Ordering::SeqCst) == 0;
                if entered {
                    let mut track: TRACKMOUSEEVENT = zeroed();
                    track.cbSize = std::mem::size_of::<TRACKMOUSEEVENT>() as u32;
                    track.dwFlags = TME_LEAVE;
                    track.hwndTrack = hwnd;
                    TrackMouseEvent(&mut track);
                }
                // v3：仅平滑提亮可点击边框，不再用悬停定时器自动展开
                start_hover_edge(hwnd, 1000);
            }
            0
        }
        WM_MOUSELEAVE_MSG => {
            TRACKING.store(0, Ordering::SeqCst);
            HOVER_ARMED.store(false, Ordering::SeqCst);
            start_hover_edge(hwnd, 0);
            0
        }
        WM_TIMER => {
            match wparam {
                TIMER_ANIM => {
                    tick_expand(hwnd);
                }
                TIMER_HOVER_EDGE => {
                    tick_hover_edge(hwnd);
                }
                TIMER_ANSWER => {
                    tick_word_slide(hwnd);
                }
                TIMER_SPEAK_PRESS => {
                    let elapsed = anim_now_ms() - SPEAK_PRESS_START.load(Ordering::SeqCst) as i64;
                    if elapsed >= SPEAK_PRESS_MS {
                        SPEAK_PRESS_START.store(0, Ordering::SeqCst);
                        KillTimer(hwnd, TIMER_SPEAK_PRESS);
                    }
                    InvalidateRect(hwnd, null(), 1);
                }
                _ => {}
            }
            0
        }
        WM_HOTKEY => {
            debug_log(&format!("[hotkey] received id {}", wparam as i32));
            handle_hotkey(hwnd, wparam as i32);
            0
        }
        WM_APP_CAPTURE_DONE => {
            finish_capture();
            0
        }
        WM_LBUTTONDOWN => {
            let (x, y) = card_point(hwnd, lparam);
            let scale = window_scale(hwnd);
            let mut rc: RECT = zeroed();
            GetClientRect(hwnd, &mut rc);
            rc.right = lpx_at(scale, rc.right);
            rc.bottom = lpx_at(scale, rc.bottom);
            let anim = EXPAND_ANIM.load(Ordering::SeqCst);
            if (EXPANDED.load(Ordering::SeqCst) == 0 && anim > 5)
                || (EXPANDED.load(Ordering::SeqCst) != 0 && anim < 995)
            {
                // 动画中点击直接反转到目标态，避免 360ms 输入死区
                set_expanded(hwnd, EXPANDED.load(Ordering::SeqCst) == 0);
                return 0;
            }
            let expanded =
                EXPANDED.load(Ordering::SeqCst) != 0 && EXPAND_ANIM.load(Ordering::SeqCst) >= 995;
            // 与 paint 同源：定格态的作答按钮顶边（小工作区钳制后仍对齐）
            let footer_top =
                footer_top_for_window(FOOTER_Y.load(Ordering::SeqCst) as i32, rc.bottom, 0);
            let pad = CARD_PAD;
            let content_right = rc.right - pad;
            let mut handled = false;
            let dc = GetDC(hwnd);
            // 词头双态同 y（不再随展开下移 48px），音标行 y 固定为 36 + 84。
            let phon_y = CARD_TOP_PAD + 84;
            let shown_phonetic = {
                let ui = UI.lock().unwrap();
                shown_phonetic_text(
                    ui.card
                        .as_ref()
                        .map(|card| card.phonetic.as_str())
                        .unwrap_or(""),
                )
            };
            let speaker = inline_speaker_rect_for(dc, &shown_phonetic, phon_y);
            ReleaseDC(hwnd, dc);
            let over_speaker =
                x >= speaker.left && x < speaker.right && y >= speaker.top && y < speaker.bottom;
            if over_speaker {
                trigger_speak_press(hwnd);
                handled = true;
            } else if expanded {
                let meta_top = footer_meta_top(footer_top);
                let [stats_rect, settings_rect] = footer_icon_rects(content_right, meta_top);
                let in_rect = |r: RECT| x >= r.left && x < r.right && y >= r.top && y < r.bottom;
                if in_rect(stats_rect) {
                    open_stats();
                    handled = true;
                } else if in_rect(settings_rect) {
                    open_settings();
                    handled = true;
                } else if (footer_top..=footer_top + 48).contains(&y) {
                    let [b1, b2, b3] = footer_button_rects(pad, content_right, footer_top);
                    if x >= b1.left && x < b1.right {
                        answer(hwnd, Grade::Unknown);
                        handled = true;
                    } else if x >= b2.left && x < b2.right {
                        answer(hwnd, Grade::Fuzzy);
                        handled = true;
                    } else if x >= b3.left && x < b3.right {
                        answer(hwnd, Grade::Know);
                        handled = true;
                    }
                }
            }
            if !handled {
                start_drag(hwnd);
            }
            0
        }
        WM_KEYDOWN => {
            if wparam == 0x1B {
                // VK_ESCAPE：显式收起
                set_expanded(hwnd, false);
                return 0;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        // 卡片为 GDI 自绘，不提供文本选中与复制能力
        WM_COPY | WM_CUT => 0,
        WM_LBUTTONUP => {
            // 先清除 DRAGGING 再 ReleaseCapture：后者会同步派发 WM_CAPTURECHANGED，
            // 若顺序相反会把本次点击吞掉，导致单击切换失效。
            if DRAGGING.swap(false, Ordering::SeqCst) {
                ReleaseCapture();
                if DRAG_MOVED.load(Ordering::SeqCst) {
                    save_position(hwnd);
                } else {
                    // 界面范围内原地单击切换收起 / 展开
                    set_expanded(hwnd, EXPANDED.load(Ordering::SeqCst) == 0);
                }
            }
            0
        }
        WM_CAPTURECHANGED => {
            DRAGGING.store(false, Ordering::SeqCst);
            0
        }
        WM_DPICHANGED => {
            let dpi = (wparam & 0xFFFF) as u32;
            if dpi >= 96 {
                UI_SCALE.store(
                    ((dpi as usize) * 1000 / 96).clamp(1000, 3000),
                    Ordering::SeqCst,
                );
                reset_font_caches();
            }
            // DPI 变了，按新缩放与所在显示器工作区重算布局（DW-010）。
            {
                let mut ui = UI.lock().unwrap();
                refresh(&mut ui);
            }
            let target_w = spx(card_width());
            let target_h = if EXPANDED.load(Ordering::SeqCst) != 0 {
                spx(expanded_target())
            } else {
                spx(collapsed_target())
            };
            let suggested = lparam as *const RECT;
            let mut rect: RECT = zeroed();
            if !suggested.is_null() {
                rect = *suggested;
            } else if GetWindowRect(hwnd, &mut rect) == 0 {
                return 0;
            }
            let work = window_work_area(hwnd);
            let x = rect
                .left
                .clamp(work.left, (work.right - target_w).max(work.left));
            let top = rect
                .top
                .clamp(work.top, (work.bottom - target_h).max(work.top));
            SetWindowPos(
                hwnd,
                null_mut(),
                x,
                top,
                target_w,
                target_h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            InvalidateRect(hwnd, null(), 1);
            0
        }
        // 任务栏/分辨率变化但 DPI 不变时，同样重算布局并把窗口收回到工作区内（DW-010）。
        WM_SETTINGCHANGE | WM_DISPLAYCHANGE => {
            {
                let mut ui = UI.lock().unwrap();
                refresh(&mut ui);
            }
            let target_w = spx(card_width());
            let target_h = if EXPANDED.load(Ordering::SeqCst) != 0 {
                spx(expanded_target())
            } else {
                spx(collapsed_target())
            };
            let mut rect: RECT = zeroed();
            if GetWindowRect(hwnd, &mut rect) != 0 {
                let work = window_work_area(hwnd);
                let x = rect
                    .left
                    .clamp(work.left, (work.right - target_w).max(work.left));
                let top = rect
                    .top
                    .clamp(work.top, (work.bottom - target_h).max(work.top));
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    x,
                    top,
                    target_w,
                    target_h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            InvalidateRect(hwnd, null(), 1);
            0
        }
        WM_SYSCOMMAND => {
            if (wparam & 0xFFF0) == SC_MINIMIZE as usize {
                0
            } else {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn main() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let dpi = GetDpiForSystem().max(96) as usize;
        UI_SCALE.store((dpi * 1000 / 96).clamp(1000, 3000), Ordering::SeqCst);

        log("[start] app boot");
        // 单实例：命名互斥锁随进程存活，重复启动直接退出，避免桌面出现多张卡片
        let mutex_name = wide("DeskWordsSingleInstance");
        let mutex = CreateMutexW(null(), 1, mutex_name.as_ptr());
        if mutex.is_null() || GetLastError() == ERROR_ALREADY_EXISTS {
            log("[init] another instance is already running");
            return;
        }
        SetUnhandledExceptionFilter(Some(crash_filter));
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);

        {
            let mut ui = UI.lock().unwrap();
            ui.store = open_store();
            refresh(&mut ui);
        }
        let accent = accent_setting();
        ACCENT.store(accent as isize, Ordering::SeqCst);
        {
            let ui = UI.lock().unwrap();
            if let Some(card) = ui.card.as_ref() {
                prefetch_audio(&card.spelling, accent);
            }
        }
        if let Some(path) = backup_now(&format!("day-{}", today_days())) {
            log(&format!("[backup] {}", path.display()));
        }

        let hinstance = GetModuleHandleW(null());
        if hinstance.is_null() {
            log("[exit] GetModuleHandleW failed");
            return;
        }

        let class_name = wide("DeskWordsCardClass");
        let mut wc: WNDCLASSW = zeroed();
        wc.style = CS_HREDRAW | CS_VREDRAW;
        wc.lpfnWndProc = Some(wndproc);
        wc.hInstance = hinstance;
        wc.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        let icon = load_app_icon(hinstance);
        wc.hIcon = icon;
        wc.lpszClassName = class_name.as_ptr();
        if RegisterClassW(&wc) == 0 {
            log(&format!("[exit] RegisterClassW failed: {}", GetLastError()));
            return;
        }

        let work = primary_work_area();
        let w = spx(card_width());
        let h = spx(collapsed_target());
        let (pos_x, pos_bottom, opacity) = {
            let ui = UI.lock().unwrap();
            let store = ui.store.as_ref();
            let read = |key: &str, default: i64| {
                store
                    .and_then(|store| store.setting(key).ok().flatten())
                    .and_then(|value| value.parse::<i64>().ok())
                    .unwrap_or(default)
            };
            let default_x = work.right - w - spx(24);
            let default_bottom = work.bottom - spx(80);
            let raw_x = read("pos_x", default_x as i64);
            let raw_bottom = read("pos_bottom", default_bottom as i64);
            let area = work_area_for_point(raw_x as i32, (raw_bottom - h as i64) as i32);
            let x = raw_x.clamp(area.left as i64, (area.right - w).max(area.left) as i64);
            let bottom = raw_bottom.clamp((area.top + h) as i64, area.bottom as i64);
            (
                x as i32,
                bottom as i32,
                read("opacity", 100).clamp(OPACITY_MIN, 100),
            )
        };

        let title = wide("DeskWords");
        let ex_style = WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED;
        let hwnd = CreateWindowExW(
            ex_style,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            pos_x,
            pos_bottom - h,
            w,
            h,
            null_mut(),
            null_mut(),
            hinstance,
            null(),
        );
        if hwnd.is_null() {
            log(&format!(
                "[exit] CreateWindowExW failed: {}",
                GetLastError()
            ));
            return;
        }
        CARD_HWND.store(hwnd as isize, Ordering::SeqCst);

        // 进程系统 DPI 可能与卡片所在显示器不同（如主屏 100%、副屏 150%）。
        // 创建窗口后按窗口实际 DPI 校正 UI_SCALE 与物理尺寸，避免绘制坐标溢出客户区。
        let win_scale = ((GetDpiForWindow(hwnd).max(96) as usize) * 1000 / 96).clamp(1000, 3000);
        if win_scale as i32 != scale_permille() {
            UI_SCALE.store(win_scale, Ordering::SeqCst);
            reset_font_caches();
            let mut ui = UI.lock().unwrap();
            refresh(&mut ui);
        }
        // 无条件校正一次物理尺寸：窗口创建时的建议位置/尺寸可能来自旧 DPI 或旧保存位置。
        let phys_w = spx(card_width());
        let phys_h = spx(collapsed_target());
        let work = window_work_area(hwnd);
        let x = pos_x.clamp(work.left, (work.right - phys_w).max(work.left));
        let min_bottom = (work.top + phys_h).min(work.bottom);
        let bottom = pos_bottom.clamp(min_bottom, work.bottom);
        SetWindowPos(
            hwnd,
            null_mut(),
            x,
            bottom - phys_h,
            phys_w,
            phys_h,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );

        let corner = DWMWCP_ROUND_VALUE;
        let corner_result = DwmSetWindowAttribute(
            hwnd,
            DWMWA_CORNER_PREFERENCE_VALUE,
            &corner as *const i32 as *const core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        );
        if corner_result < 0 {
            log(&format!("[ui] DWM corner failed: 0x{corner_result:08X}"));
        }
        apply_opacity(hwnd, opacity);

        let scheme = {
            let ui = UI.lock().unwrap();
            ui.store
                .as_ref()
                .and_then(|store| store.setting("hotkey_scheme").ok().flatten())
                .and_then(|value| value.parse::<i64>().ok())
                .map(normalize_hotkey_scheme)
                .unwrap_or(0)
        };
        if !apply_hotkeys(hwnd, scheme) {
            log("[hotkey] stored scheme unavailable, falling back to Ctrl+Alt");
            apply_hotkeys(hwnd, 0);
        }

        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetWindowPos(
            hwnd,
            HWND_BOTTOM,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        log("[init] window shown");

        let mut msg: MSG = zeroed();
        loop {
            let ret = GetMessageW(&mut msg, null_mut(), 0, 0);
            if ret == 0 {
                break;
            }
            if ret == -1 {
                log(&format!("[exit] GetMessageW error {}", GetLastError()));
                break;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        log("[exit] loop end");
    }
}

#[cfg(test)]
mod tests {
    use super::{
        anim_now_ms, audio_extension, clipboard_text_from_units, ellipsis_alpha,
        expand_frame_geometry, expanded_height_limit, filter_concise_lines, fit_footer_into_height,
        footer_button_rects, footer_icon_rects, footer_meta_top, footer_top_for_window,
        hotkey_binding, inline_speaker_rect, invalidate_session_queue, normalize_hotkey_scheme,
        now_secs, opacity_from_setting, parse_translation_lines, reconcile_session_queue,
        replace_database_from, reveal_offset, reveal_progress, should_reselect_anchor,
        shown_phonetic_text, spring_step, today_days, translation_row_alpha, word_tier, Ui,
        CARD_COLLAPSED_BASE_H, CARD_COLLAPSED_LINES_MAX, CARD_ROW_H, CARD_TOP_PAD,
        CARD_TRANS_OFFSET, CARD_TRANS_Y, CARD_WIDTH, CLIPBOARD_MAX_UNITS, FOOTER_META_GAP,
        FOOTER_META_H, HOTKEY_SCHEMES, RECT,
    };
    use std::collections::VecDeque;

    #[test]
    fn hotkey_schemes_keep_ctrl_alt_and_f6_only() {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MOD_ALT, MOD_CONTROL, MOD_NOREPEAT};
        // 仅保留两套方案：已下线的 Ctrl+Alt+Shift（旧值 1）回落为默认 Ctrl+Alt
        assert_eq!(HOTKEY_SCHEMES.len(), 2);
        assert_eq!(HOTKEY_SCHEMES[0], (0, "Ctrl+Alt", 88));
        assert_eq!(HOTKEY_SCHEMES[1], (2, "F6–F10", 76));
        assert_eq!(normalize_hotkey_scheme(0), 0);
        assert_eq!(normalize_hotkey_scheme(1), 0);
        assert_eq!(normalize_hotkey_scheme(2), 2);
        assert_eq!(normalize_hotkey_scheme(7), 0);

        let ctrl_alt = MOD_CONTROL | MOD_ALT | MOD_NOREPEAT;
        assert_eq!(
            hotkey_binding(0),
            (
                ctrl_alt,
                ['U' as u32, 'K' as u32, 'F' as u32, 'C' as u32, 'Q' as u32]
            )
        );
        assert_eq!(hotkey_binding(1), hotkey_binding(0));
        assert_eq!(
            hotkey_binding(2),
            (MOD_NOREPEAT, [0x75, 0x76, 0x77, 0x78, 0x79])
        );
    }

    #[test]
    fn parses_pos_prefixes_into_columns() {
        let lines = parse_translation_lines("n. 一致，调和，协定\nvt. 给予，使一致\nvi. 相符合");
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], ("n.".to_string(), "一致，调和，协定".to_string()));
        assert_eq!(lines[1], ("vt.".to_string(), "给予，使一致".to_string()));
        assert_eq!(lines[2], ("vi.".to_string(), "相符合".to_string()));
    }

    #[test]
    fn keeps_lines_without_pos_in_gloss_column() {
        let lines = parse_translation_lines("放弃；抛弃\nadj. 学术的 n. 学者");
        assert_eq!(lines[0], (String::new(), "放弃；抛弃".to_string()));
        assert_eq!(lines[1], ("adj.".to_string(), "学术的 n. 学者".to_string()));
    }

    #[test]
    fn word_tier_covers_short_medium_long_and_extreme_words() {
        // 固定卡宽 600 后，档位判定只用于字号降级，宽度恒为 CARD_WIDTH
        for w70 in [210, 400, 401, 473, 540, 541, 728, 900] {
            assert_eq!(word_tier(w70, true).0, CARD_WIDTH);
        }
        assert_eq!(word_tier(210, true).1, 70); // accord
        assert_eq!(word_tier(400, true).1, 70); // 边界
        assert_eq!(word_tier(473, true).1, 60); // compatibility
        assert_eq!(word_tier(728, true).1, 48); // internationalization
        assert_eq!(word_tier(900, false).1, 46); // 超长词兜底
    }

    #[test]
    fn filters_low_frequency_domain_glosses() {
        let lines = parse_translation_lines("n. 酸，酸类物质\n[计] 自动文档互参\n[医] 酸血症");
        let concise = filter_concise_lines(&lines);
        assert_eq!(concise.len(), 1);
        assert_eq!(concise[0].1, "酸，酸类物质");
        assert_eq!(
            filter_concise_lines(&[("[计]".into(), "仅此行".into())]).len(),
            1
        );
    }

    #[test]
    fn inline_speaker_and_footer_rects_share_grid() {
        let speaker = inline_speaker_rect(160, 120);
        assert_eq!(
            (speaker.left, speaker.top, speaker.right, speaker.bottom),
            (170, 120, 202, 152)
        );
        let [b1, b2, b3] = footer_button_rects(40, 440, 900);
        assert_eq!(b1.left, 40);
        assert_eq!(b1.right - b1.left, 125);
        assert_eq!(b2.left - b1.right, 12);
        assert_eq!(b2.right - b2.left, 125);
        assert_eq!(b3.left - b2.right, 12);
        assert_eq!(b3.right, 440);
        assert_eq!(b3.bottom - b3.top, 48);
    }

    #[test]
    fn footer_icon_rects_are_aligned_within_content() {
        let [stats, settings] = footer_icon_rects(440, 852);
        assert_eq!(
            (stats.left, stats.top, stats.right, stats.bottom),
            (356, 852, 392, 888)
        );
        assert_eq!(
            (settings.left, settings.top, settings.right, settings.bottom),
            (404, 852, 440, 888)
        );
        assert_eq!(settings.left - stats.right, 12);
        assert_eq!(settings.right, 440);
    }

    #[test]
    fn footer_meta_row_sits_above_answers_and_word_does_not_shift() {
        // 词头/音标/释义双态同 y：展开只向下追加详情与底部工具行，不产生整块上跳
        assert_eq!(CARD_TRANS_OFFSET, 132);
        assert_eq!(CARD_TRANS_Y, 168);
        assert_eq!(CARD_COLLAPSED_BASE_H, 204);
        assert_eq!(CARD_TOP_PAD, 36);
        // 底部工具行（36 高）位于作答按钮上方 12px，按钮仍贴卡片底部留白 36
        assert_eq!(FOOTER_META_H, 36);
        assert_eq!(FOOTER_META_GAP, 12);
        let button_top = 900;
        let meta_top = footer_meta_top(button_top);
        assert_eq!(meta_top, 852);
        let [stats, settings] = footer_icon_rects(440, meta_top);
        assert_eq!(stats.bottom - stats.top, FOOTER_META_H);
        assert_eq!(button_top - settings.bottom, FOOTER_META_GAP);
        assert_eq!(button_top + 48 + CARD_TOP_PAD, 984);
    }

    #[test]
    fn collapsed_height_scales_with_lines_and_caps_at_five() {
        assert_eq!(CARD_WIDTH, 600);
        assert_eq!(CARD_COLLAPSED_LINES_MAX, 5);
        assert_eq!(CARD_ROW_H, 36);
        let height =
            |n: usize| CARD_COLLAPSED_BASE_H + CARD_ROW_H * n.min(CARD_COLLAPSED_LINES_MAX) as i32;
        assert_eq!(height(0), 204);
        assert_eq!(height(3), 312);
        assert_eq!(height(5), 384);
        assert_eq!(height(8), 384);
    }

    #[test]
    fn phonetic_wrapping_and_audio_format_detection() {
        assert_eq!(shown_phonetic_text("'æsid"), "/'æsid/");
        assert_eq!(shown_phonetic_text("/'æsid/"), "/'æsid/");
        assert_eq!(shown_phonetic_text("  "), "");

        // 格式按真实字节识别，与口音无关：type=1 英音也可能返回 MP3（2026-12-25 实测）。
        let mut mp3 = vec![0u8; 2048];
        mp3[..3].copy_from_slice(b"ID3");
        assert_eq!(audio_extension(&mp3), Some("mp3"));
        let mut mp3_frame = vec![0u8; 2048];
        mp3_frame[0] = 0xFF;
        mp3_frame[1] = 0xFB;
        assert_eq!(audio_extension(&mp3_frame), Some("mp3"));
        let mut wav = vec![0u8; 2048];
        wav[..4].copy_from_slice(b"RIFF");
        wav[8..12].copy_from_slice(b"WAVE");
        assert_eq!(audio_extension(&wav), Some("wav"));
        assert_eq!(audio_extension(b"<html>404</html>"), None);
        assert_eq!(audio_extension(&vec![0xFFu8; 512]), None);
    }

    #[test]
    fn clipboard_text_stops_at_nul_and_respects_buffer_bounds() {
        // DW-006：缓冲区多大就读多大，遇到 NUL 截断，绝不越界
        let units = [0x61u16, 0x62, 0x0, 0x63];
        assert_eq!(clipboard_text_from_units(&units), "ab");
        // 无终止符：按给定长度解码，不继续向后找
        let unterminated = [0x78u16; CLIPBOARD_MAX_UNITS];
        assert_eq!(
            clipboard_text_from_units(&unterminated).chars().count(),
            CLIPBOARD_MAX_UNITS
        );
        assert_eq!(clipboard_text_from_units(&[]), "");
        assert_eq!(clipboard_text_from_units(&[0u16]), "");
    }

    #[test]
    fn expanded_height_limit_uses_actual_work_area_without_floor() {
        // DW-010：小工作区不得被 560 逻辑 px 的下限顶穿
        assert_eq!(expanded_height_limit(1080, 1500), 696);
        assert_eq!(expanded_height_limit(720, 1500), 456);
        assert!(expanded_height_limit(720, 1500) < 560);
        assert_eq!(expanded_height_limit(0, 1000), 1);
    }

    #[test]
    fn session_queue_invalidation_clears_session_state() {
        // DW-004 / 决策 3：设置变化与恢复后必须按当前数据库重建当日队列
        let mut ui = Ui {
            store: None,
            card: None,
            details: None,
            layout: None,
            due: 0,
            daily_done: 0,
            daily_limit: 20,
            streak: 0,
            last_answer: Some(("alpha".to_string(), 12345)),
            queue: VecDeque::from(vec!["a".to_string(), "b".to_string()]),
            reinforced: vec!["b".to_string()],
            queue_day: 20_000,
        };
        let old_day = ui.queue_day;
        invalidate_session_queue(&mut ui);
        assert!(ui.queue.is_empty());
        assert!(ui.reinforced.is_empty());
        assert!(ui.last_answer.is_none());
        assert_ne!(ui.queue_day, old_day);
    }

    fn empty_ui_with(store: deskwords_store::Store, queue: Vec<String>, queue_day: i64) -> Ui {
        Ui {
            store: Some(store),
            card: None,
            details: None,
            layout: None,
            due: 0,
            daily_done: 0,
            daily_limit: 20,
            streak: 0,
            last_answer: None,
            queue: VecDeque::from(queue),
            reinforced: Vec::new(),
            queue_day,
        }
    }

    #[test]
    fn footer_stays_inside_clamped_window_height() {
        // DW-010 复审：小工作区下作答区必须仍在窗口内
        assert_eq!(fit_footer_into_height(456, 544), 456 - 48 - CARD_TOP_PAD);
        assert!(fit_footer_into_height(456, 544) + 48 <= 456);
        // 空间充足时不动原排位
        assert_eq!(fit_footer_into_height(768, 620), 620);
        // 极端高度不产生负坐标
        assert_eq!(fit_footer_into_height(60, 544), 0);
    }

    #[test]
    fn footer_tracks_window_bottom_during_expand() {
        // 动画复审：展开途中作答区贴当前窗口底边，不落到窗口外；定格后回到布局位置
        assert_eq!(footer_top_for_window(620, 704, 0), 620);
        let mid = footer_top_for_window(620, 500, 4);
        assert_eq!(mid, 420);
        assert!(mid + 48 <= 500, "footer stays inside the animating window");
        assert_eq!(footer_top_for_window(620, 704, 0) + 48 + CARD_TOP_PAD, 704);
    }

    #[test]
    fn reconcile_keeps_fuzzy_repeat_position_and_reinforcement() {
        // DW-004 复审：设置变更不得让当日回炉卡提前，也不得重置单日巩固次数
        use deskwords_core::Grade;
        let mut store = deskwords_store::Store::open_in_memory().unwrap();
        store
            .seed(&[
                ("a", "", ""),
                ("b", "", ""),
                ("c", "", ""),
                ("d", "", ""),
                ("e", "", ""),
                ("f", "", ""),
                ("g", "", ""),
            ])
            .unwrap();
        let today = today_days();
        let spellings: Vec<String> = ["a", "b", "c", "d", "e", "f", "g"]
            .iter()
            .map(|value| (*value).to_string())
            .collect();
        // 第 1 张卡按“模糊”作答：due_day 回到今天，并已进入当日会话队列尾部
        store.answer("a", Grade::Fuzzy, today, now_secs()).unwrap();
        let mut queue: VecDeque<String> = spellings.iter().skip(1).cloned().collect();
        queue.push_back(spellings[0].clone());
        let mut ui = empty_ui_with(store, queue.into_iter().collect(), today);
        ui.reinforced = vec![spellings[0].clone()];

        // 设置变更：每日新词额度 20 → 5
        ui.store.as_mut().unwrap().set_daily_new_limit(5).unwrap();
        reconcile_session_queue(&mut ui);

        // 已作答卡保持队尾重复位次，没有跳到队首
        assert_eq!(ui.queue.front(), Some(&spellings[1]));
        assert_eq!(ui.queue.back(), Some(&spellings[0]));
        // 单日巩固记录保留，不会再次触发“模糊”巩固
        assert_eq!(ui.reinforced, vec![spellings[0].clone()]);
        // 新额度生效：今日已开始 1 个新词，剩余 4 个新词 + 1 张回炉卡
        assert_eq!(ui.queue.len(), 5);
        assert_eq!(
            ui.queue.iter().cloned().collect::<Vec<_>>(),
            vec!["b", "c", "d", "e", "a"]
        );
    }

    #[test]
    fn reconcile_drops_new_words_disabled_by_books_or_limit() {
        // DW-004 复审：尚未开始的新词按新设置剔除，已有排位不被打乱
        let mut store = deskwords_store::Store::open_in_memory().unwrap();
        let entries: Vec<deskwords_store::ImportEntry> = ["cet4", "cet6"]
            .iter()
            .map(|book| deskwords_store::ImportEntry {
                spelling: format!("word-{book}"),
                phonetic: String::new(),
                translation: "释义".to_string(),
                definition: String::new(),
                books: vec![(book.to_string(), (*book).to_string())],
            })
            .collect();
        store.import_entries(&entries).unwrap();
        let today = today_days();
        let all_spellings: Vec<String> = store.session_words(today).unwrap();
        assert_eq!(all_spellings.len(), 2);

        let mut ui = empty_ui_with(store, all_spellings, today);
        // 只保留 cet6：队列里 cet4 的新词应被剔除，cet6 保留
        ui.store
            .as_mut()
            .unwrap()
            .set_enabled_books(&["cet6".to_string()])
            .unwrap();
        reconcile_session_queue(&mut ui);
        assert_eq!(
            ui.queue.iter().cloned().collect::<Vec<_>>(),
            vec!["word-cet6"]
        );
    }

    #[test]
    fn database_replacement_rejects_corrupt_candidate_and_keeps_target() {
        // DW-001 复审：回滚/替换必须校验候选文件，损坏时不碰原库
        fn temp(tag: &str) -> std::path::PathBuf {
            std::env::temp_dir().join(format!("deskwords-app-{tag}-{}.db", std::process::id()))
        }
        let content = temp("content");
        let target = temp("target");
        let good = temp("good");
        let corrupt = temp("corrupt");
        let staging = temp("staging");
        for path in [&content, &target, &good, &corrupt, &staging] {
            let _ = std::fs::remove_file(path);
        }
        {
            let mut content_store = deskwords_store::ContentStore::create(&content).unwrap();
            content_store.seed(&[("alpha", "", "")]).unwrap();
            content_store.refresh_meta().unwrap();
        }
        {
            let store = deskwords_store::Store::open(&target, &content).unwrap();
            store.set_setting("marker", "target").unwrap();
        }
        {
            let store = deskwords_store::Store::open(&good, &content).unwrap();
            store.set_setting("marker", "good").unwrap();
        }
        std::fs::write(&corrupt, b"not a database").unwrap();

        assert!(!replace_database_from(&target, &corrupt, &staging));
        {
            let store = deskwords_store::Store::open(&target, &content).unwrap();
            assert_eq!(store.setting("marker").unwrap().as_deref(), Some("target"));
        }

        assert!(replace_database_from(&target, &good, &staging));
        {
            let store = deskwords_store::Store::open(&target, &content).unwrap();
            assert_eq!(store.setting("marker").unwrap().as_deref(), Some("good"));
        }
        // 候选文件是复制而不是移动：回滚来源快照仍需存在
        assert!(good.is_file());

        for path in [&content, &target, &good, &corrupt, &staging] {
            let _ = std::fs::remove_file(path);
        }
    }

    #[test]
    fn spring_step_is_critically_damped_without_overshoot() {
        // P1：临界阻尼弹簧从 0→1 单调收敛、不越过目标；收起同理
        let mut x = 0.0f32;
        let mut v = 0.0f32;
        for _ in 0..200 {
            let (next_x, next_v) = spring_step(x, v, 1.0, 0.016);
            assert!(next_x >= x, "expand must be monotonic");
            assert!(next_x <= 1.0, "must not overshoot target: {next_x}");
            x = next_x;
            v = next_v;
        }
        assert!((x - 1.0).abs() < 0.01, "settles near target: {x}");

        let mut x = 1.0f32;
        let mut v = 0.0f32;
        for _ in 0..200 {
            let (next_x, next_v) = spring_step(x, v, 0.0, 0.016);
            assert!(next_x <= x, "collapse must be monotonic");
            assert!(next_x >= 0.0, "must not undershoot target: {next_x}");
            x = next_x;
            v = next_v;
        }
        assert!(x < 0.01, "settles near collapsed: {x}");
    }

    #[test]
    fn spring_reversal_keeps_momentum_and_retargets() {
        // P1：中途反向只改目标，速度不被清零 → 惯性延续片刻后自然反向
        let (x_next, v_next) = spring_step(0.6, 3.0, 0.0, 0.001);
        assert!(x_next > 0.6, "momentum carries briefly at reversal");
        assert!(v_next > 0.0, "velocity must not be zeroed abruptly");

        let mut x = 0.5f32;
        let mut v = 4.0f32;
        let mut reversed = false;
        for _ in 0..60 {
            let (next_x, next_v) = spring_step(x, v, 0.0, 0.016);
            if next_x < 0.5 {
                reversed = true;
            }
            x = next_x;
            v = next_v;
        }
        assert!(reversed, "eventually moves toward the new target");
        assert!(x < 0.1, "reaches collapsed state: {x}");
    }

    #[test]
    fn translation_rows_fade_in_without_midpoint_jump() {
        // P0：不再在 t=0.5 处整块切换释义行数
        for index in 0..8 {
            let before = translation_row_alpha(0.499, index, 5, 8);
            let after = translation_row_alpha(0.501, index, 5, 8);
            assert!(
                (after - before).abs() < 0.05,
                "row {index} jumps at midpoint: {before} -> {after}"
            );
        }
        assert!((0..5).all(|i| translation_row_alpha(0.0, i, 5, 8) == 1.0));
        assert!((5..8).all(|i| translation_row_alpha(0.0, i, 5, 8) == 0.0));
        assert!((0..8).all(|i| (translation_row_alpha(1.0, i, 5, 8) - 1.0).abs() < 1e-6));

        // 极小工作区：展开态显示行数少于收起态时，多余行渐隐而不是硬切
        assert_eq!(translation_row_alpha(0.0, 3, 5, 2), 1.0);
        assert_eq!(translation_row_alpha(1.0, 3, 5, 2), 0.0);
        assert_eq!(translation_row_alpha(1.0, 1, 5, 2), 1.0);
    }

    #[test]
    fn staged_reveal_orders_details_then_bottom_group() {
        // 顶部内容双态原地不动，不再有顶栏提前层：详情先显现 → 底部工具行与作答按钮最后显现
        assert_eq!(reveal_progress(0.2, 0.25, 0.72), 0.0);
        assert_eq!(reveal_progress(0.4, 0.55, 0.95), 0.0);
        assert!(reveal_progress(0.5, 0.25, 0.72) > reveal_progress(0.5, 0.55, 0.95));
        assert_eq!(reveal_progress(1.0, 0.55, 0.95), 1.0);
        assert_eq!(reveal_offset(1.0, 0.25, 0.72, 8), 0);
        assert_eq!(reveal_offset(0.0, 0.25, 0.72, 8), 8);
        assert_eq!(reveal_offset(0.0, 0.55, 0.95, 6), 6);
    }

    #[test]
    fn expand_frame_geometry_anchors_top_or_bottom_consistently() {
        // P1：向下展开固定顶边、向上展开固定底边；高度按进度连续且端点与静态布局一致
        let base = RECT {
            left: 100,
            top: 400,
            right: 700,
            bottom: 700,
        };
        let down = expand_frame_geometry(base, 600, 300, 700, 0.5, true);
        assert_eq!(down.top, base.top);
        assert_eq!(down.bottom - down.top, 500);
        assert_eq!(down.left, 100);
        let up = expand_frame_geometry(base, 600, 300, 700, 0.5, false);
        assert_eq!(up.bottom, base.bottom);
        assert_eq!(up.bottom - up.top, 500);
        assert_eq!(
            expand_frame_geometry(base, 600, 300, 700, 0.0, true).bottom - base.top,
            300
        );
        assert_eq!(
            expand_frame_geometry(base, 600, 300, 700, 1.0, false).top,
            0
        );
    }

    // ---- 动画时序稳定性（DW-021 / DW-022 / DW-023 / DW-024） ----

    #[test]
    fn spring_step_stays_stable_for_large_and_irregular_frame_gaps() {
        // DW-021：8/16/33/50ms 及不规则间隔下均单调收敛、无反向抖动
        for dt in [0.008f32, 0.016, 0.033, 0.05] {
            let mut x = 0.0f32;
            let mut v = 0.0f32;
            let mut prev = 0.0f32;
            for _ in 0..400 {
                let (next_x, next_v) = spring_step(x, v, 1.0, dt);
                assert!(
                    next_x + 1e-4 >= prev,
                    "dt={dt}: progress regressed {prev} -> {next_x}"
                );
                assert!(next_x <= 1.0, "dt={dt}: overshoot {next_x}");
                prev = next_x;
                x = next_x;
                v = next_v;
            }
            assert!((x - 1.0).abs() < 0.01, "dt={dt}: did not settle, x={x}");
        }

        let schedule = [0.008f32, 0.016, 0.05, 0.012, 0.033, 0.05, 0.008];
        let mut x = 0.0f32;
        let mut v = 0.0f32;
        let mut prev = 0.0f32;
        for (step, dt) in schedule.iter().cycle().take(140).enumerate() {
            let (next_x, next_v) = spring_step(x, v, 1.0, *dt);
            assert!(
                next_x + 1e-4 >= prev,
                "irregular dt at step {step}: {prev} -> {next_x}"
            );
            assert!(next_x <= 1.0);
            prev = next_x;
            x = next_x;
            v = next_v;
        }
        assert!(
            (x - 1.0).abs() < 0.02,
            "irregular schedule did not settle: {x}"
        );
    }

    #[test]
    fn spring_reversal_is_stable_across_irregular_frames() {
        // DW-021：多次中途反向 + 不规则帧间隔下不越界、不出现速度突变
        let mut x = 0.0f32;
        let mut v = 0.0f32;
        let mut target = 1.0f32;
        let schedule = [0.05f32, 0.012, 0.033, 0.008, 0.016];
        for (step, dt) in schedule.iter().cycle().take(90).enumerate() {
            if step % 14 == 7 {
                target = 1.0 - target;
            }
            let (next_x, next_v) = spring_step(x, v, target, *dt);
            assert!(
                (0.0..=1.0).contains(&next_x),
                "out of range at step {step}: {next_x}"
            );
            assert!(next_v.is_finite(), "non-finite velocity at step {step}");
            assert!(
                next_v.abs() < 24.0,
                "velocity spike at step {step}: {next_v}"
            );
            assert!(
                (next_v - v).abs() < 16.0,
                "velocity jump at step {step}: {v} -> {next_v}"
            );
            x = next_x;
            v = next_v;
        }
    }

    #[test]
    fn expand_anchor_kept_through_reversal_and_reselected_only_from_collapsed() {
        // DW-023：连续动画（含中途反向）不重新选择锚点；完整收起后的新一轮展开才重选
        let dt = 0.016;
        let mut x = 0.0f32;
        let mut v = 0.0f32;
        // 完整收起 → 允许选择锚点
        assert!(should_reselect_anchor(0, 0.0, true));
        assert!(!should_reselect_anchor(0, 0.0, false));
        // 向下展开到中段
        for _ in 0..40 {
            let (nx, nv) = spring_step(x, v, 1.0, dt);
            x = nx;
            v = nv;
        }
        assert!(x > 0.5 && x < 1.0);
        let progress_milli = (x * 1000.0).round() as isize;
        assert!(!should_reselect_anchor(progress_milli, v, true));
        // 中途收起
        for _ in 0..12 {
            let (nx, nv) = spring_step(x, v, 0.0, dt);
            x = nx;
            v = nv;
        }
        assert!(x > 0.1 && x < 0.9, "mid reversal progress: {x}");
        let progress_milli = (x * 1000.0).round() as isize;
        assert!(
            !should_reselect_anchor(progress_milli, v, true),
            "reversal must not switch anchor mid-cycle"
        );
        // 收完并停稳后，下一次展开才重新选择
        for _ in 0..400 {
            let (nx, nv) = spring_step(x, v, 0.0, dt);
            x = nx;
            v = nv;
        }
        let progress_milli = (x * 1000.0).round() as isize;
        assert!(
            progress_milli == 0 && v.abs() < 0.02,
            "settled: x={x} v={v}"
        );
        assert!(should_reselect_anchor(progress_milli, v, true));
    }

    #[test]
    fn ellipsis_fades_with_last_row_without_midpoint_switch() {
        // DW-024：省略号不再 50% 硬切，跟随末行显现（末行新增）或短淡入（末行为收起行）
        assert_eq!(ellipsis_alpha(0.0, 5, 5, 6, 8), 0.0);
        assert!((ellipsis_alpha(1.0, 5, 5, 6, 8) - 1.0).abs() < 1e-6);
        assert!(
            (ellipsis_alpha(0.501, 5, 5, 6, 8) - ellipsis_alpha(0.499, 5, 5, 6, 8)).abs() < 0.05
        );
        assert_eq!(ellipsis_alpha(0.0, 4, 5, 5, 6), 0.0);
        assert!((ellipsis_alpha(1.0, 4, 5, 5, 6) - 1.0).abs() < 1e-6);
        assert!(
            (ellipsis_alpha(0.501, 4, 5, 5, 6) - ellipsis_alpha(0.499, 4, 5, 5, 6)).abs() < 0.05
        );
        // 没有溢出、或不是最后一行时不显示
        assert_eq!(ellipsis_alpha(1.0, 4, 5, 5, 5), 0.0);
        assert_eq!(ellipsis_alpha(1.0, 3, 5, 5, 6), 0.0);
    }

    #[test]
    fn anim_clock_is_monotonic() {
        // DW-022：动画时钟与墙上时钟解耦，读取不回退
        let first = anim_now_ms();
        let second = anim_now_ms();
        assert!(first >= 0);
        assert!(second >= first);
    }

    #[test]
    fn opacity_setting_defaults_and_clamps() {
        // 透明度预览取消/关闭时按持久化值恢复主卡片：非法或缺失回退 100，下限 70
        assert_eq!(opacity_from_setting(None), 100);
        assert_eq!(opacity_from_setting(Some("not-a-number")), 100);
        assert_eq!(opacity_from_setting(Some("70")), 70);
        assert_eq!(opacity_from_setting(Some("85")), 85);
        assert_eq!(opacity_from_setting(Some("40")), 70);
        assert_eq!(opacity_from_setting(Some("120")), 100);
    }
}
