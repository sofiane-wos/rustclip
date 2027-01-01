use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use eframe::egui::{Context, ViewportCommand};
use parking_lot::Mutex;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIIF_INFO, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIcon, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DestroyWindow, GetCursorPos, GetMessageW, GetWindowLongPtrW, LoadIconW,
    PostMessageW, PostQuitMessage, RegisterClassW, SetForegroundWindow, SetWindowLongPtrW,
    TrackPopupMenu, TranslateMessage, DispatchMessageW, GWLP_USERDATA, HICON, HWND_MESSAGE,
    IDI_APPLICATION, MF_SEPARATOR, MF_STRING, MSG, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    WM_APP, WM_CLOSE, WM_DESTROY, WM_HOTKEY, WM_LBUTTONDBLCLK, WM_RBUTTONUP, WNDCLASSW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey};

use crate::config::HotkeyConfig;
use crate::engine::EngineCommand;

pub const TRAY_WINDOW_CLASS: PCWSTR = w!("RustClipTrayMsgWindow");

const HOTKEY_ID_SAVE_CLIP: i32 = 1;
const HOTKEY_ID_TOGGLE_RECORD: i32 = 2;
const HOTKEY_ID_TOGGLE_REPLAY: i32 = 3;

const WM_TRAY_CALLBACK: u32 = WM_APP + 10;
const WM_UPDATE_HOTKEYS: u32 = WM_APP + 11;
const WM_SHOW_TOAST: u32 = WM_APP + 12;
const WM_UPDATE_TOOLTIP: u32 = WM_APP + 13;
pub const WM_BRING_TO_FRONT: u32 = WM_APP + 14;

const MENU_ID_OPEN: usize = 1001;
const MENU_ID_SAVE_CLIP: usize = 1002;
const MENU_ID_TOGGLE_REPLAY: usize = 1003;
const MENU_ID_TOGGLE_RECORD: usize = 1004;
const MENU_ID_QUIT: usize = 1005;

const TRAY_ICON_ID: u32 = 1;

#[derive(Clone, Debug)]
pub enum TrayEvent {
    ShowWindow,
}

struct SharedState {
    event_tx: Sender<TrayEvent>,
    engine_cmd_tx: Mutex<Option<Sender<EngineCommand>>>,
    force_quit: Arc<AtomicBool>,
    egui_ctx: Context,
    hotkeys: Mutex<HotkeyConfig>,
    pending_toasts: Mutex<VecDeque<(String, String)>>,
    pending_tooltip: Mutex<Option<String>>,
}

struct WindowData {
    shared: Arc<SharedState>,
    icon: HICON,
    owns_icon: bool,
}

/// Thread-safe handle to communicate with the hidden Win32 tray & global hotkey thread.
#[derive(Clone)]
pub struct TrayHandle {
    hwnd_raw: Arc<Mutex<isize>>,
    shared: Arc<SharedState>,
    join_handle: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl TrayHandle {
    pub fn spawn(
        initial_hotkeys: HotkeyConfig,
        event_tx: Sender<TrayEvent>,
        force_quit: Arc<AtomicBool>,
        egui_ctx: Context,
    ) -> Self {
        let shared = Arc::new(SharedState {
            event_tx,
            engine_cmd_tx: Mutex::new(None),
            force_quit,
            egui_ctx,
            hotkeys: Mutex::new(initial_hotkeys),
            pending_toasts: Mutex::new(VecDeque::new()),
            pending_tooltip: Mutex::new(None),
        });
        let hwnd_raw = Arc::new(Mutex::new(0isize));
        let (ready_tx, ready_rx) = mpsc::channel::<isize>();

        let shared_thread = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("rustclip-tray".into())
            .spawn(move || {
                run_win32_loop(shared_thread, ready_tx);
            })
            .expect("Failed to spawn tray/hotkey thread");

        if let Ok(hwnd_val) = ready_rx.recv() {
            *hwnd_raw.lock() = hwnd_val;
        }

        Self {
            hwnd_raw,
            shared,
            join_handle: Arc::new(Mutex::new(Some(handle))),
        }
    }

    /// Attaches the engine command channel so global hotkeys & tray menu items
    /// dispatch directly even when the window is hidden in the system tray.
    pub fn attach_engine(&self, tx: Sender<EngineCommand>) {
        *self.shared.engine_cmd_tx.lock() = Some(tx);
    }

    pub fn update_hotkeys(&self, hotkeys: HotkeyConfig) {
        *self.shared.hotkeys.lock() = hotkeys;
        let hwnd_val = *self.hwnd_raw.lock();
        if hwnd_val != 0 {
            unsafe {
                let _ = PostMessageW(HWND(hwnd_val as *mut _), WM_UPDATE_HOTKEYS, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn show_toast(&self, title: &str, body: &str) {
        self.shared
            .pending_toasts
            .lock()
            .push_back((title.to_string(), body.to_string()));
        let hwnd_val = *self.hwnd_raw.lock();
        if hwnd_val != 0 {
            unsafe {
                let _ = PostMessageW(HWND(hwnd_val as *mut _), WM_SHOW_TOAST, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn update_tooltip(&self, tip: &str) {
        *self.shared.pending_tooltip.lock() = Some(tip.to_string());
        let hwnd_val = *self.hwnd_raw.lock();
        if hwnd_val != 0 {
            unsafe {
                let _ = PostMessageW(
                    HWND(hwnd_val as *mut _),
                    WM_UPDATE_TOOLTIP,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }

    pub fn shutdown(&self) {
        let hwnd_val = *self.hwnd_raw.lock();
        if hwnd_val != 0 {
            *self.hwnd_raw.lock() = 0;
            unsafe {
                let _ = PostMessageW(HWND(hwnd_val as *mut _), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(h) = self.join_handle.lock().take() {
            let _ = h.join();
        }
    }
}

fn run_win32_loop(shared: Arc<SharedState>, ready_tx: Sender<isize>) {
    let class_name = TRAY_WINDOW_CLASS;
    let hinstance = match unsafe { GetModuleHandleW(None) } {
        Ok(h) => HINSTANCE(h.0),
        Err(e) => {
            log::error!("GetModuleHandleW failed: {}", e);
            let _ = ready_tx.send(0);
            return;
        }
    };

    let wc = WNDCLASSW {
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinstance,
        lpszClassName: class_name,
        ..Default::default()
    };
    unsafe {
        let _ = RegisterClassW(&wc);
    }

    let hwnd = match unsafe {
        CreateWindowExW(
            Default::default(),
            class_name,
            w!("RustClip Tray"),
            Default::default(),
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            None,
            hinstance,
            None,
        )
    } {
        Ok(h) => h,
        Err(e) => {
            log::error!("CreateWindowExW (tray) failed: {}", e);
            let _ = ready_tx.send(0);
            return;
        }
    };

    let (icon, owns_icon) = create_app_icon(hinstance);
    let data = Box::new(WindowData {
        shared: Arc::clone(&shared),
        icon,
        owns_icon,
    });
    let data_ptr = Box::into_raw(data);
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, data_ptr as isize);
    }

    // Add system tray icon.
    add_tray_icon(hwnd, icon, "RustClip — Ready");

    // Register initial global hotkeys.
    let initial_hotkeys = shared.hotkeys.lock().clone();
    register_all_hotkeys(hwnd, &initial_hotkeys);

    let _ = ready_tx.send(hwnd.0 as isize);

    // Classic Win32 GetMessageW loop uses 0% CPU when idle.
    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Cleanup Box<WindowData>.
    unsafe {
        let raw = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowData;
        if !raw.is_null() {
            let wd = Box::from_raw(raw);
            if wd.owns_icon {
                let _ = DestroyIcon(wd.icon);
            }
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let data_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowData;

    match msg {
        WM_HOTKEY if !data_ptr.is_null() => {
            let wd = &*data_ptr;
            let cmd = match wparam.0 as i32 {
                HOTKEY_ID_SAVE_CLIP => Some(EngineCommand::SaveClip { duration_secs: None }),
                HOTKEY_ID_TOGGLE_RECORD => Some(EngineCommand::ToggleRecording),
                HOTKEY_ID_TOGGLE_REPLAY => Some(EngineCommand::ToggleReplay),
                _ => None,
            };
            if let Some(cmd) = cmd {
                dispatch_engine_cmd(&wd.shared, cmd);
            }
            LRESULT(0)
        }
        WM_TRAY_CALLBACK if !data_ptr.is_null() => {
            let wd = &*data_ptr;
            let mouse_msg = (lparam.0 & 0xFFFF) as u32;
            match mouse_msg {
                WM_LBUTTONDBLCLK => {
                    bring_window_to_front(&wd.shared);
                }
                WM_RBUTTONUP => {
                    show_context_menu(hwnd, &wd.shared);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_BRING_TO_FRONT if !data_ptr.is_null() => {
            let wd = &*data_ptr;
            bring_window_to_front(&wd.shared);
            show_balloon_toast(hwnd, "RustClip", "RustClip is already running.");
            LRESULT(0)
        }
        WM_UPDATE_HOTKEYS if !data_ptr.is_null() => {
            let wd = &*data_ptr;
            let hk = wd.shared.hotkeys.lock().clone();
            register_all_hotkeys(hwnd, &hk);
            LRESULT(0)
        }
        WM_SHOW_TOAST if !data_ptr.is_null() => {
            let wd = &*data_ptr;
            while let Some((title, body)) = wd.shared.pending_toasts.lock().pop_front() {
                show_balloon_toast(hwnd, &title, &body);
            }
            LRESULT(0)
        }
        WM_UPDATE_TOOLTIP if !data_ptr.is_null() => {
            let wd = &*data_ptr;
            if let Some(tip) = wd.shared.pending_tooltip.lock().take() {
                update_tray_tooltip(hwnd, &tip);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            unregister_all_hotkeys(hwnd);
            remove_tray_icon(hwnd);
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn register_all_hotkeys(hwnd: HWND, hotkeys: &HotkeyConfig) {
    unregister_all_hotkeys(hwnd);

    let items = [
        (HOTKEY_ID_SAVE_CLIP, &hotkeys.save_clip, "Save Clip"),
        (HOTKEY_ID_TOGGLE_RECORD, &hotkeys.toggle_record, "Toggle Record"),
        (HOTKEY_ID_TOGGLE_REPLAY, &hotkeys.toggle_replay, "Toggle Replay"),
    ];

    for (id, binding, name) in items {
        if let Err(err) = unsafe {
            RegisterHotKey(hwnd, id, binding.win32_modifiers(), binding.vk)
        } {
            log::warn!(
                "Failed to register hotkey {} ({}): {}",
                name,
                binding.display_name(),
                err
            );
        } else {
            log::info!("Registered hotkey {}: {}", name, binding.display_name());
        }
    }
}

fn unregister_all_hotkeys(hwnd: HWND) {
    unsafe {
        let _ = UnregisterHotKey(hwnd, HOTKEY_ID_SAVE_CLIP);
        let _ = UnregisterHotKey(hwnd, HOTKEY_ID_TOGGLE_RECORD);
        let _ = UnregisterHotKey(hwnd, HOTKEY_ID_TOGGLE_REPLAY);
    }
}

fn show_context_menu(hwnd: HWND, shared: &SharedState) {
    let hk = shared.hotkeys.lock().clone();
    let clip_label = format!("Save Clip ({})", hk.save_clip.display_name());
    let replay_label = format!("Toggle Instant Replay ({})", hk.toggle_replay.display_name());
    let rec_label = format!("Start / Stop Recording ({})", hk.toggle_record.display_name());

    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        let _ = AppendMenuW(menu, MF_STRING, MENU_ID_OPEN, w!("Open RustClip"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, MENU_ID_SAVE_CLIP, to_pcwstr(&clip_label).as_pcwstr());
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            MENU_ID_TOGGLE_REPLAY,
            to_pcwstr(&replay_label).as_pcwstr(),
        );
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            MENU_ID_TOGGLE_RECORD,
            to_pcwstr(&rec_label).as_pcwstr(),
        );
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, MENU_ID_QUIT, w!("Quit"));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
            pt.x,
            pt.y,
            0,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);

        match cmd.0 as usize {
            MENU_ID_OPEN => bring_window_to_front(shared),
            MENU_ID_SAVE_CLIP => {
                dispatch_engine_cmd(shared, EngineCommand::SaveClip { duration_secs: None });
            }
            MENU_ID_TOGGLE_REPLAY => dispatch_engine_cmd(shared, EngineCommand::ToggleReplay),
            MENU_ID_TOGGLE_RECORD => dispatch_engine_cmd(shared, EngineCommand::ToggleRecording),
            MENU_ID_QUIT => {
                shared.force_quit.store(true, Ordering::SeqCst);
                shared.egui_ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                shared.egui_ctx.send_viewport_cmd(ViewportCommand::Close);
                shared.egui_ctx.request_repaint();
            }
            _ => {}
        }
    }
}

fn dispatch_engine_cmd(shared: &SharedState, cmd: EngineCommand) {
    if let Some(tx) = shared.engine_cmd_tx.lock().as_ref() {
        let _ = tx.send(cmd);
    }
    shared.egui_ctx.request_repaint();
}

fn bring_window_to_front(shared: &SharedState) {
    let _ = shared.event_tx.send(TrayEvent::ShowWindow);
    shared.egui_ctx.send_viewport_cmd(ViewportCommand::Visible(true));
    shared.egui_ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
    shared.egui_ctx.send_viewport_cmd(ViewportCommand::Focus);
    shared.egui_ctx.request_repaint();
}

fn add_tray_icon(hwnd: HWND, icon: HICON, tip: &str) {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAY_CALLBACK,
        hIcon: icon,
        ..Default::default()
    };
    write_wide_buf(&mut nid.szTip, tip);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
    }
}

fn update_tray_tooltip(hwnd: HWND, tip: &str) {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        uFlags: NIF_TIP,
        ..Default::default()
    };
    write_wide_buf(&mut nid.szTip, tip);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

fn show_balloon_toast(hwnd: HWND, title: &str, body: &str) {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        uFlags: NIF_INFO,
        dwInfoFlags: NIIF_INFO,
        ..Default::default()
    };
    write_wide_buf(&mut nid.szInfoTitle, title);
    write_wide_buf(&mut nid.szInfo, body);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

fn remove_tray_icon(hwnd: HWND) {
    let nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        ..Default::default()
    };
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

fn write_wide_buf(dst: &mut [u16], src: &str) {
    if dst.is_empty() {
        return;
    }
    dst.fill(0);
    let max_chars = dst.len() - 1;
    for (i, ch) in src.encode_utf16().take(max_chars).enumerate() {
        dst[i] = ch;
    }
}

struct WideStr(Vec<u16>);
impl WideStr {
    fn as_pcwstr(&self) -> PCWSTR {
        PCWSTR(self.0.as_ptr())
    }
}

fn to_pcwstr(s: &str) -> WideStr {
    WideStr(s.encode_utf16().chain(std::iter::once(0)).collect())
}

/// Procedurally builds a crisp 16x16 circular red-accent tray icon in memory
/// so the compiled executable needs zero external `.ico` files.
fn create_app_icon(hinstance: HINSTANCE) -> (HICON, bool) {
    const W: i32 = 16;
    const H: i32 = 16;
    let mut xor_bits = vec![0u8; (W * H * 4) as usize];
    let mut and_bits = vec![0u8; ((W * H) / 8) as usize];

    for y in 0..H {
        for x in 0..W {
            let dx = x as f32 - 7.5;
            let dy = y as f32 - 7.5;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = ((y * W + x) * 4) as usize;
            let bit_idx = (y * W + x) as usize;

            if dist <= 7.2 {
                // Dark slate outer badge with vibrant crimson recording dot inside.
                let (r, g, b) = if dist <= 3.6 {
                    (239u8, 68u8, 68u8)
                } else if dist <= 5.2 {
                    (30u8, 34u8, 44u8)
                } else {
                    (66u8, 153u8, 225u8)
                };
                // BGRA order
                xor_bits[idx] = b;
                xor_bits[idx + 1] = g;
                xor_bits[idx + 2] = r;
                xor_bits[idx + 3] = 255;
            } else {
                // Transparent pixel (AND mask bit = 1)
                and_bits[bit_idx / 8] |= 1 << (7 - (bit_idx % 8));
            }
        }
    }

    if let Ok(icon) = unsafe {
        CreateIcon(
            hinstance,
            W,
            H,
            1,
            32,
            and_bits.as_ptr(),
            xor_bits.as_ptr(),
        )
    } {
        return (icon, true);
    }

    let fallback = unsafe { LoadIconW(None, IDI_APPLICATION) }.unwrap_or_default();
    (fallback, false)
}
