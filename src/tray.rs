//! Windows / macOS 系统托盘：图标常驻，左键打开管理页，右键可退出服务。
//! Linux 服务器版不编译此模块，保持纯后台服务。

use crate::gateway;
use base64::Engine;
use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

#[cfg(target_os = "macos")]
use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};

const TRAY_SIZE: u32 = 64;
const ID_OPEN: &str = "whale.open";
const ID_QUIT: &str = "whale.quit";
// 固定图标身份：Windows 以「路径 + 每进程计数器」辨认托盘图标，
// 每次双击新进程都会生成一个新身份，导致旧图标被当成僵尸、新图标被折叠隐藏。
// 用固定 GUID 后所有实例共用同一身份，新进程稳定替换旧图标。
// （每次改动前先删除旧僵尸图标，见 remove_stale_icons）
const TRAY_GUID: u128 = 0x2c9e5a71_d830_4f16_b7c2_8e05a3d94f62;

enum UserEvent {
    TrayIcon(TrayIconEvent),
    Menu(MenuEvent),
}

fn tray_icon() -> Result<Icon, String> {
    let raw = base64::engine::general_purpose::STANDARD
        .decode(crate::logo_data::LOGO_PNG_BASE64)
        .map_err(|e| format!("logo 解码失败: {}", e))?;
    let mut decoder = png::Decoder::new(Cursor::new(raw));
    let mut reader = decoder.read_info().map_err(|e| format!("logo PNG 读取失败: {}", e))?;
    let mut buf = vec![0u8; reader.output_buffer_size().ok_or("logo PNG 尺寸异常")?];
    let info = reader.next_frame(&mut buf).map_err(|e| format!("logo PNG 解码失败: {}", e))?;
    if info.bit_depth != png::BitDepth::Eight || info.color_type != png::ColorType::Rgba {
        return Err(format!("logo PNG 格式异常: {:?}/{:?}", info.color_type, info.bit_depth));
    }
    let rgba = &buf[..info.buffer_size()];
    // 最近邻缩放到托盘常用尺寸，避免高分屏图标过大或某些系统不接受 512px。
    let mut out = vec![0u8; (TRAY_SIZE * TRAY_SIZE * 4) as usize];
    for y in 0..TRAY_SIZE {
        let sy = (y * info.height / TRAY_SIZE) as usize;
        for x in 0..TRAY_SIZE {
            let sx = (x * info.width / TRAY_SIZE) as usize;
            let src = (sy * info.width as usize + sx) * 4;
            let dst = ((y * TRAY_SIZE + x) * 4) as usize;
            out[dst..dst + 4].copy_from_slice(&rgba[src..src + 4]);
        }
    }
    Icon::from_rgba(out, TRAY_SIZE, TRAY_SIZE).map_err(|e| format!("托盘图标创建失败: {}", e))
}

fn build_menu() -> Result<Menu, String> {
    let menu = Menu::new();
    let open = MenuItem::with_id(ID_OPEN, "打开管理页", true, None);
    let quit = MenuItem::with_id(ID_QUIT, "退出 Whale 服务", true, None);
    menu.append(&open).map_err(|e| e.to_string())?;
    menu.append(&PredefinedMenuItem::separator()).map_err(|e| e.to_string())?;
    menu.append(&quit).map_err(|e| e.to_string())?;
    Ok(menu)
}

fn open_page(url: &str) {
    if let Err(e) = gateway::open_browser(url) {
        crate::logging::warn("tray", &format!("打开浏览器失败: {}", e));
    }
}

/// 弹出 Windows 气泡通知，明确告诉用户服务已启动、图标在托盘、如何打开管理页。
/// 解决"双击一闪、不知道有没有启动"的可见性问题。
#[cfg(target_os = "windows")]
fn show_startup_balloon(title: &str, text: &str) {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_GUID, NIF_INFO, NIM_MODIFY, NIIF_INFO, NOTIFYICONDATAW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::FindWindowW;
    let wide = |s: &str, n: usize| -> Vec<u16> {
        let mut v: Vec<u16> = OsStr::new(s).encode_wide().take(n.saturating_sub(1)).collect();
        v.push(0);
        v
    };
    // tray-icon 内部创建的消息窗口类名固定为 "tray_icon_app"；
    // 通过它定位 hwnd，确保气泡挂在与托盘图标同一窗口上。
    let cls = wide("tray_icon_app", 64);
    let hwnd = unsafe { FindWindowW(cls.as_ptr(), std::ptr::null()) };
    if hwnd.is_null() {
        crate::logging::warn("tray", "气泡通知跳过：未找到托盘窗口");
        return;
    }
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uFlags = NIF_GUID | NIF_INFO;
    nid.guidItem = windows_sys::core::GUID::from_u128(TRAY_GUID);
    nid.szInfoTitle = {
        let mut a = [0u16; 64];
        let w = wide(title, 64);
        a[..w.len()].copy_from_slice(&w);
        a
    };
    nid.szInfo = {
        let mut a = [0u16; 256];
        let w = wide(text, 256);
        a[..w.len()].copy_from_slice(&w);
        a
    };
    nid.dwInfoFlags = NIIF_INFO;
    nid.Anonymous.uTimeout = 15000;
    let ok = unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
    crate::logging::info("tray", &format!("启动气泡通知 result={}", ok));
}

/// 进入托盘事件循环；正常退出时结束进程。
pub fn run(console_url: String, api_url: String) -> Result<(), String> {
    // macOS 的 set_activation_policy / set_dock_visibility 需要 &mut，
    // 其它平台用不到 mut，这里用 allow 消除告警而不是分叉构造。
    #[allow(unused_mut)]
    let mut event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    #[cfg(target_os = "macos")]
    {
        event_loop.set_activation_policy(ActivationPolicy::Accessory);
        event_loop.set_dock_visibility(false);
    }

    let tray_proxy: EventLoopProxy<UserEvent> = event_loop.create_proxy();
    TrayIconEvent::set_event_handler(Some(move |event| {
        let _ = tray_proxy.send_event(UserEvent::TrayIcon(event));
    }));
    let menu_proxy: EventLoopProxy<UserEvent> = event_loop.create_proxy();
    MenuEvent::set_event_handler(Some(Arc::new(move |event| {
        let _ = menu_proxy.send_event(UserEvent::Menu(event));
    })));

    let menu = build_menu()?;
    let tooltip = "Whale Model Hub（点击打开管理页）";
    let mut builder = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip(tooltip)
        .with_icon(tray_icon()?);
    #[cfg(target_os = "windows")]
    {
        builder = builder.with_guid(TRAY_GUID);
    }
    let tray: TrayIcon = builder
        .build()
        .map_err(|e| format!("托盘图标注册失败: {}", e))?;
    crate::logging::info("tray", "系统托盘图标已创建（固定GUID）");

    // 延迟发气泡：给 explorer 一点时间完成图标注册，否则气泡可能找不到目标图标。
    #[cfg(target_os = "windows")]
    {
        let url = console_url.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1800));
            let text = format!("已启动。点托盘鲸鱼图标打开管理页\n{}", url);
            show_startup_balloon("Whale Model Hub 已启动", &text);
        });
    }
    #[cfg(not(target_os = "windows"))]
    let _ = &api_url;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        // 持有 tray，防止图标被 Drop。
        let _ = &tray;
        match event {
            tao::event::Event::UserEvent(UserEvent::TrayIcon(TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            })) => open_page(&console_url),
            tao::event::Event::UserEvent(UserEvent::TrayIcon(TrayIconEvent::Click {
                button: MouseButton::Right,
                button_state: MouseButtonState::Up,
                ..
            })) => {
                // tray-icon 的菜单由库自身弹出，这里无需额外处理。
            }
            tao::event::Event::UserEvent(UserEvent::TrayIcon(TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            })) => open_page(&console_url),
            tao::event::Event::UserEvent(UserEvent::Menu(e)) => {
                if e.id.as_ref() == ID_OPEN {
                    open_page(&console_url);
                } else if e.id.as_ref() == ID_QUIT {
                    crate::logging::info("tray", "用户从托盘退出服务");
                    std::process::exit(0);
                }
            }
            _ => {}
        }
    })
}
