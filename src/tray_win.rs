//! Windows 原生系统托盘实现（不依赖 tray-icon/tao）。
//! 自己创建消息窗口 + Shell_NotifyIconW 注册图标 + 气泡 + 右键菜单。
//! 注册结果会写日志，失败立即可见，不再像 tray-icon 那样静默吞掉。

use crate::gateway;
use base64::Engine;
use std::ffi::OsStr;
use std::io::Cursor;
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{CreateBitmap, HBITMAP};
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconGetRect, Shell_NotifyIconW, NOTIFYICONDATAW, NOTIFYICONIDENTIFIER, NIF_GUID,
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyMenu, DispatchMessageW, GetCursorPos, GetMessageW, PostQuitMessage,
    RegisterClassW, SetForegroundWindow, TrackPopupMenu, TranslateMessage, HICON, HMENU,
    ICONINFO, MSG, MF_SEPARATOR, MF_STRING, TPM_LEFTALIGN, TPM_RIGHTBUTTON, WM_COMMAND,
    WM_DESTROY, WNDCLASSW,
};

const WM_TRAYICON: u32 = 0x0400 + 100;
const ID_OPEN: usize = 1001;
const ID_QUIT: usize = 1002;
const TRAY_GUID: u128 = 0x2c9e5a71_d830_4f16_b7c2_8e05a3d94f62;
const CLASS_NAME: &str = "WhaleModelHubTrayClass";

static QUIT_REQUESTED: AtomicBool = AtomicBool::new(false);

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

/// 把 logo PNG 的 RGBA 数据转成 Windows HICON。
/// DIB 位图要求：BGRA 顺序、自下而上、4 字节对齐；AND mask 全 0 表示不透明。
fn make_icon() -> Result<HICON, String> {
    let raw = base64::engine::general_purpose::STANDARD
        .decode(crate::logo_data::LOGO_PNG_BASE64)
        .map_err(|e| format!("logo 解码失败: {}", e))?;
    let mut decoder = png::Decoder::new(Cursor::new(raw));
    let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; reader.output_buffer_size().ok_or("logo 尺寸异常")?];
    let info = reader.next_frame(&mut buf).map_err(|e| e.to_string())?;
    if info.bit_depth != png::BitDepth::Eight || info.color_type != png::ColorType::Rgba {
        return Err(format!("logo 格式异常: {:?}/{:?}", info.color_type, info.bit_depth));
    }
    let rgba = &buf[..info.buffer_size()];
    let (w, h) = (info.width as i32, info.height as i32);

    // XOR 位图：BGRA、自下而上。
    let mut xor = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        let sy = h - 1 - y; // DIB 从底行开始
        for x in 0..w {
            let s = (sy as usize * w as usize + x as usize) * 4;
            let d = (y as usize * w as usize + x as usize) * 4;
            xor[d] = rgba[s + 2];     // B
            xor[d + 1] = rgba[s + 1]; // G
            xor[d + 2] = rgba[s];     // R
            xor[d + 3] = rgba[s + 3]; // A
        }
    }
    // AND mask：每像素 1 bit，行按 4 字节对齐，全 0（不透明）。
    let mask_row = (((w + 31) / 32) * 4) as usize;
    let mut and_mask = vec![0u8; mask_row * h as usize];

    unsafe {
        let hbm_color: HBITMAP = CreateBitmap(w, h, 1, 32, xor.as_ptr() as *const _);
        let hbm_mask: HBITMAP = CreateBitmap(w, h, 1, 1, and_mask.as_ptr() as *const _);
        if hbm_color.is_null() || hbm_mask.is_null() {
            return Err("CreateBitmap 失败".into());
        }
        let ii = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let hicon = CreateIconIndirect(&ii);
        // 位图已被图标接管，不要在这里 DeleteObject。
        if hicon.is_null() { Err("CreateIconIndirect 失败".into()) } else { Ok(hicon) }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TRAYICON => {
            let low = (lparam & 0xffff) as u32;
            match low {
                // 左键单击/双击：打开管理页；右键：弹菜单。
                0x0200 | 0x0203 => open_page_from_hwnd(),
                0x0205 => show_menu(hwnd),
                _ => {}
            }
            0
        }
        WM_COMMAND => {
            match wparam as usize {
                ID_OPEN => open_page_from_hwnd(),
                ID_QUIT => {
                    QUIT_REQUESTED.store(true, Ordering::SeqCst);
                    PostQuitMessage(0);
                }
                _ => {}
            }
            0
        }
        WM_DESTROY => {
            remove_icon();
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

// 上次打开管理页的时间戳（毫秒）。用于去抖：一次点击可能收到多次
// WM_LBUTTONDOWN/DBLCLK 消息，必须节流，否则会一次开十几个标签页。
static LAST_OPEN_MS: AtomicU64 = AtomicU64::new(0);
const OPEN_DEBOUNCE_MS: u64 = 1500;

fn open_page_from_hwnd() {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let last = LAST_OPEN_MS.load(Ordering::SeqCst);
    // 1.5 秒内的重复触发直接忽略。
    if now.saturating_sub(last) < OPEN_DEBOUNCE_MS {
        return;
    }
    LAST_OPEN_MS.store(now, Ordering::SeqCst);

    let admin = crate::config::load_settings().server.admin_port;
    let url = format!("http://127.0.0.1:{}/", admin);
    if let Err(e) = gateway::open_browser(&url) {
        crate::logging::warn("tray-win", &format!("打开管理页失败: {}", e));
    }
}

fn show_menu(hwnd: HWND) {
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() { return; }
        AppendMenuW(menu, MF_STRING, ID_OPEN, wide("打开管理页").as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
        AppendMenuW(menu, MF_STRING, ID_QUIT, wide("退出 Whale 服务").as_ptr());
        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        TrackPopupMenu(menu, TPM_LEFTALIGN | TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, ptr::null());
        DestroyMenu(menu);
    }
}

static mut TRAY_HWND: HWND = ptr::null_mut();

fn remove_icon() {
    unsafe {
        if TRAY_HWND.is_null() { return; }
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = TRAY_HWND;
        nid.uFlags = NIF_GUID;
        nid.guidItem = windows_sys::core::GUID::from_u128(TRAY_GUID);
        Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

/// 弹启动气泡。hwnd 必须是注册图标的同一个窗口。
fn balloon(hwnd: HWND, title: &str, text: &str) -> bool {
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uFlags = NIF_GUID | NIF_INFO;
    nid.guidItem = windows_sys::core::GUID::from_u128(TRAY_GUID);
    let t = wide(title);
    let x = wide(text);
    let tl = t.len().saturating_sub(1).min(64);
    let xl = x.len().saturating_sub(1).min(256);
    nid.szInfoTitle[..tl].copy_from_slice(&t[..tl]);
    nid.szInfo[..xl].copy_from_slice(&x[..xl]);
    nid.dwInfoFlags = NIIF_INFO;
    nid.Anonymous.uTimeout = 15000;
    unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) != 0 }
}

/// 进入 Windows 托盘消息循环（阻塞直到用户退出）。
pub fn run(_console_url: String, _api_url: String) -> Result<(), String> {
    unsafe {
        let hinstance: HINSTANCE = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(ptr::null());
        let cls = wide(CLASS_NAME);
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: ptr::null_mut(),
            hCursor: ptr::null_mut(),
            hbrBackground: ptr::null_mut(),
            lpszMenuName: ptr::null(),
            lpszClassName: cls.as_ptr(),
        };
        let atom = RegisterClassW(&wc);
        if atom == 0 {
            return Err(format!("RegisterClassW 失败: {}", windows_sys::Win32::Foundation::GetLastError()));
        }
        let hwnd = CreateWindowExW(0, cls.as_ptr(), wide("WhaleTray").as_ptr(), 0,
            0, 0, 0, 0, ptr::null_mut(), ptr::null_mut(), hinstance, ptr::null());
        if hwnd.is_null() {
            return Err("创建托盘消息窗口失败".into());
        }
        TRAY_HWND = hwnd;

        let hicon = make_icon()?;
        crate::logging::info("tray-win", &format!("HICON 创建成功? {}", !hicon.is_null()));
        let tip = wide("Whale Model Hub（点击打开管理页）");
        let tl = tip.len().saturating_sub(1).min(128);

        // 先清理可能残留的同 GUID 图标（反复重启留下的僵尸）。
        let mut del: NOTIFYICONDATAW = std::mem::zeroed();
        del.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        del.hWnd = hwnd;
        del.uFlags = NIF_GUID;
        del.guidItem = windows_sys::core::GUID::from_u128(TRAY_GUID);
        let _ = Shell_NotifyIconW(NIM_DELETE, &del);

        // 构造注册数据。
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        nid.uCallbackMessage = WM_TRAYICON;
        nid.hIcon = hicon;
        nid.szTip[..tl].copy_from_slice(&tip[..tl]);

        // 优先用固定 GUID（图标身份稳定）；失败则回退到不带 GUID 的 uID 方式。
        nid.uFlags |= NIF_GUID;
        nid.guidItem = windows_sys::core::GUID::from_u128(TRAY_GUID);
        let mut added = Shell_NotifyIconW(NIM_ADD, &nid);
        crate::logging::info("tray-win", &format!("NIM_ADD(GUID) hwnd={} result={} err={}", hwnd as isize, added, windows_sys::Win32::Foundation::GetLastError()));
        if added == 0 {
            // 回退：不用 GUID，仅用 uID=1。
            nid.uFlags &= !NIF_GUID;
            nid.uID = 1;
            added = Shell_NotifyIconW(NIM_ADD, &nid);
            crate::logging::info("tray-win", &format!("NIM_ADD(uID回退) result={} err={}", added, windows_sys::Win32::Foundation::GetLastError()));
        }
        if added == 0 {
            return Err(format!("托盘图标注册失败(NIM_ADD)，Windows 错误码 {}", windows_sys::Win32::Foundation::GetLastError()));
        }
        crate::logging::info("tray-win", "托盘图标注册成功");

        // 用系统 API 验证图标确实在通知区域，结果写日志。
        let mut ident: NOTIFYICONIDENTIFIER = std::mem::zeroed();
        ident.cbSize = std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32;
        ident.guidItem = windows_sys::core::GUID::from_u128(TRAY_GUID);
        let mut rect = windows_sys::Win32::Foundation::RECT { left: 0, top: 0, right: 0, bottom: 0 };
        let hr = Shell_NotifyIconGetRect(&ident, &mut rect);
        crate::logging::info("tray-win", &format!("图标位置验证 hr={} rect=({},{},{},{})", hr, rect.left, rect.top, rect.right, rect.bottom));

        // 延迟弹气泡（用 isize 传递 hwnd，避免裸指针跨线程 Send 限制）。
        let balloon_hwnd = hwnd as isize;
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(1500));
            let admin = crate::config::load_settings().server.admin_port;
            let text = format!("已启动，点托盘鲸鱼图标打开管理页\n127.0.0.1:{}", admin);
            let ok = balloon(balloon_hwnd as HWND, "Whale Model Hub 已启动", &text);
            crate::logging::info("tray-win", &format!("启动气泡通知 result={}", ok));
        });

        // 消息循环。
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        remove_icon();
    }
    Ok(())
}
