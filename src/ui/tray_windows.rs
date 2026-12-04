use crate::app::AppCommand;
use crate::lang;
use crate::ui::tray_menu::*;
use crossbeam_channel::Sender;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const WM_APP: u32 = 0x8000;
const WM_TRAYICON: u32 = WM_APP + 1;
/// Второй экземпляр просит показать «уже запущен»
pub const WM_ALREADY_RUNNING: u32 = WM_APP + 2;
const WM_RBUTTONUP: u32 = 0x0205;
const WM_COMMAND: u32 = 0x0111;
const WM_TIMER: u32 = 0x0113;
const WM_DESTROY: u32 = 0x0002;
const WM_NULL: u32 = 0x0000;

const NIM_MODIFY: u32 = 0x00000001;
const TIMER_ID: usize = 1;

static TRAY_AUTOSTOP: AtomicBool = AtomicBool::new(false);
static TRAY_WAKE: AtomicBool = AtomicBool::new(false);

/// Иконку нужно пересоздать (проводник перезапущен, NIM_ADD ещё не принят).
static TRAY_RECREATE_PENDING: AtomicBool = AtomicBool::new(false);

unsafe extern "system" {
    fn RegisterClassW(wc: *const WNDCLASSW) -> u16;
    fn CreateWindowExW(
        dwExStyle: u32, lpClassName: *const u16, lpWindowName: *const u16,
        dwStyle: u32, x: i32, y: i32, nWidth: i32, nHeight: i32,
        hWndParent: *mut std::ffi::c_void, hMenu: *mut std::ffi::c_void,
        hInstance: *mut std::ffi::c_void, lpParam: *mut std::ffi::c_void,
    ) -> *mut std::ffi::c_void;
    fn DefWindowProcW(hWnd: *mut std::ffi::c_void, msg: u32, wParam: usize, lParam: isize) -> isize;
    fn GetMessageW(lpMsg: *mut MSG, hWnd: *mut std::ffi::c_void, wMsgFilterMin: u32, wMsgFilterMax: u32) -> i16;
    fn TranslateMessage(lpMsg: *const MSG) -> i32;
    fn DispatchMessageW(lpMsg: *const MSG) -> isize;
    fn PostQuitMessage(nExitCode: i32);
    fn GetCursorPos(lpPoint: *mut POINT) -> i32;
    fn SetForegroundWindow(hWnd: isize) -> i32;
    fn PostMessageW(hWnd: *mut std::ffi::c_void, msg: u32, wParam: usize, lParam: isize) -> i32;
    fn CreatePopupMenu() -> *mut std::ffi::c_void;
    fn AppendMenuW(hMenu: *mut std::ffi::c_void, uFlags: u32, uIdNewItem: usize, lpNewItem: *const u16) -> i32;
    fn TrackPopupMenu(
        hMenu: *mut std::ffi::c_void, uFlags: u32, x: i32, y: i32,
        nReserved: i32, hWnd: *mut std::ffi::c_void, prcRect: *mut std::ffi::c_void,
    ) -> i32;
    fn DestroyMenu(hMenu: *mut std::ffi::c_void) -> i32;
    fn Shell_NotifyIconW(dwMessage: u32, lpData: *const NOTIFYICONDATAW) -> i32;
    fn RegisterWindowMessageW(lpString: *const u16) -> u32;
    fn GetModuleHandleW(lpModuleName: *const u16) -> *mut std::ffi::c_void;
    fn CreateIcon(
        hInstance: *mut std::ffi::c_void, nWidth: i32, nHeight: i32,
        cPlanes: u8, cBitsPerPixel: u8, lpbANDbits: *const u8, lpbXORbits: *const u8,
    ) -> *mut std::ffi::c_void;
    fn SetTimer(
        hWnd: *mut std::ffi::c_void, nIDEvent: usize, uElapse: u32,
        lpTimerFunc: Option<unsafe extern "system" fn(*mut std::ffi::c_void, u32, usize, u32)>,
    ) -> usize;
    fn KillTimer(hWnd: *mut std::ffi::c_void, nIDEvent: usize) -> i32;
}

#[allow(non_snake_case)]
#[repr(C)]
struct WNDCLASSW {
    style: u32,
    lpfnWndProc: Option<unsafe extern "system" fn(*mut std::ffi::c_void, u32, usize, isize) -> isize>,
    cbClsExtra: i32,
    cbWndExtra: i32,
    hInstance: *mut std::ffi::c_void,
    hIcon: *mut std::ffi::c_void,
    hCursor: *mut std::ffi::c_void,
    hbrBackground: *mut std::ffi::c_void,
    lpszMenuName: *const u16,
    lpszClassName: *const u16,
}

#[allow(non_snake_case)]
#[repr(C)]
struct MSG {
    hwnd: *mut std::ffi::c_void,
    message: u32,
    wParam: usize,
    lParam: isize,
    time: u32,
    pt: POINT,
}

#[allow(non_snake_case)]
#[repr(C)]
struct POINT {
    x: i32,
    y: i32,
}

#[allow(non_snake_case)]
#[repr(C)]
struct NOTIFYICONDATAW {
    cbSize: u32,
    hWnd: *mut std::ffi::c_void,
    uID: u32,
    uFlags: u32,
    uCallbackMessage: u32,
    hIcon: *mut std::ffi::c_void,
    szTip: [u16; 128],
    dwState: u32,
    dwStateMask: u32,
    szInfo: [u16; 256],
    #[allow(dead_code)]
    uVersion: u32,
    #[allow(dead_code)]
    szInfoTitle: [u16; 64],
    #[allow(dead_code)]
    dwInfoFlags: u32,
    guidItem: [u8; 16],
    #[allow(dead_code)]
    hBalloonIcon: *mut std::ffi::c_void,
}

const NIF_MESSAGE: u32 = 0x00000001;
const NIF_ICON: u32 = 0x00000002;
const NIF_TIP: u32 = 0x00000004;
const NIF_INFO: u32 = 0x00000010;
const NIIF_INFO: u32 = 0x00000001;
const NIM_ADD: u32 = 0x00000000;
const NIM_DELETE: u32 = 0x00000002;
const MF_STRING: u32 = 0x00000000;
const MF_SEPARATOR: u32 = 0x00000800;
const MF_GRAYED: u32 = 0x00000001;
const MF_CHECKED: u32 = 0x00000008;
const MF_UNCHECKED: u32 = 0x00000000;
const TPM_RIGHTBUTTON: u32 = 0x00000002;
const TPM_BOTTOMALIGN: u32 = 0x00000020;

static TRAY_TX: Mutex<Option<Sender<AppCommand>>> = Mutex::new(None);
static TRAY_RECORDING: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);
static TRAY_READY: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
static TRAY_HWND: AtomicUsize = AtomicUsize::new(0);
static TRAY_HICON_IDLE: AtomicUsize = AtomicUsize::new(0);
static TRAY_HICON_REC: AtomicUsize = AtomicUsize::new(0);
static TRAY_HICON_LOADING: AtomicUsize = AtomicUsize::new(0);
static TRAY_HICON_BLANK: AtomicUsize = AtomicUsize::new(0);
static TRAY_IS_RECORDING: AtomicBool = AtomicBool::new(false);
static TRAY_BLINK_TOGGLE: AtomicBool = AtomicBool::new(false);
static TRAY_HAS_READY: AtomicBool = AtomicBool::new(false);
pub static TRAY_RECOVERING: AtomicBool = AtomicBool::new(false);

pub fn set_recovering(v: bool) { TRAY_RECOVERING.store(v, Ordering::SeqCst); }

/// Всплывающее уведомление у иконки трея (в Win10/11 — тост в центре уведомлений).
pub fn notify(title: &str, text: &str) {
    let hwnd = TRAY_HWND.load(Ordering::SeqCst) as *mut std::ffi::c_void;
    if hwnd.is_null() {
        log::info!("Уведомление [{title}]: {text}");
        return;
    }
    unsafe {
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = 1;
        nid.uFlags = NIF_INFO;
        nid.dwInfoFlags = NIIF_INFO;
        for (i, c) in title.encode_utf16().take(63).enumerate() {
            nid.szInfoTitle[i] = c;
        }
        for (i, c) in text.encode_utf16().take(255).enumerate() {
            nid.szInfo[i] = c;
        }
        Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

pub struct TrayManager;

pub fn tray_cmd_tx() -> std::sync::MutexGuard<'static, Option<Sender<AppCommand>>> {
    TRAY_TX.lock().unwrap()
}

pub fn request_exit() {
    let hwnd = TRAY_HWND.load(Ordering::SeqCst) as *mut std::ffi::c_void;
    if !hwnd.is_null() {
        unsafe {
            let _ = PostMessageW(hwnd, WM_DESTROY, 0, 0);
        }
    }
}

impl TrayManager {
    pub fn new(cmd_tx: Sender<AppCommand>, recording: Arc<AtomicBool>, ready: Arc<AtomicBool>) -> Self {
        *TRAY_TX.lock().unwrap() = Some(cmd_tx);
        *TRAY_RECORDING.lock().unwrap() = Some(recording);
        *TRAY_READY.lock().unwrap() = Some(ready);
        Self
    }

    pub fn run(&self) {
        unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let class_name: Vec<u16> = "VoxMiMTray\0".encode_utf16().collect();

            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: instance,
                hIcon: std::ptr::null_mut(),
                hCursor: std::ptr::null_mut(),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class_name.as_ptr(),
            };

            RegisterClassW(&wc);

            let hwnd = CreateWindowExW(
                0, class_name.as_ptr(), class_name.as_ptr(),
                0, 0, 0, 0, 0,
                std::ptr::null_mut(), std::ptr::null_mut(),
                instance, std::ptr::null_mut(),
            );

            let hicon_idle = icon_from_bytes(include_bytes!("../../assets/blue-voice.png"));
            let hicon_rec = icon_from_bytes(include_bytes!("../../assets/microphone-stage-light.png"));
            let hicon_loading = icon_from_bytes(include_bytes!("../../assets/hourglass-fill.png"));
            let hicon_blank = make_blank_icon();

            TRAY_HWND.store(hwnd as usize, Ordering::SeqCst);
            TRAY_HICON_IDLE.store(hicon_idle as usize, Ordering::SeqCst);
            TRAY_HICON_REC.store(hicon_rec as usize, Ordering::SeqCst);
            TRAY_HICON_LOADING.store(hicon_loading as usize, Ordering::SeqCst);
            TRAY_HICON_BLANK.store(hicon_blank as usize, Ordering::SeqCst);

            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd;
            nid.uID = 1;
            nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            nid.uCallbackMessage = WM_TRAYICON;
            nid.hIcon = hicon_loading;

            let tip: Vec<u16> = "VoxMiM\0".encode_utf16().collect();
            for (i, &c) in tip.iter().enumerate() {
                if i < 127 { nid.szTip[i] = c; }
            }

            if Shell_NotifyIconW(NIM_ADD, &nid) == 0 {
                TRAY_RECREATE_PENDING.store(true, Ordering::SeqCst);
                log::warn!("Трей-иконка: NIM_ADD не сработал при старте, повторяю...");
            }
            log::info!("Трей-иконка запущена");

            // Настоящее сообщение «панель задач создана» — только через RegisterWindowMessage
            let taskbar_name: Vec<u16> = "TaskbarCreated\0".encode_utf16().collect();
            let taskbar_msg = RegisterWindowMessageW(taskbar_name.as_ptr());
            TASKBAR_CREATED.store(taskbar_msg, Ordering::SeqCst);
            SetTimer(hwnd, TIMER_ID, 300, None);

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            Shell_NotifyIconW(NIM_DELETE, &nid);
        }
    }
}

/// Собрать NOTIFYICONDATAW для добавления/обновления иконки трея.
fn build_nid(hicon: *mut std::ffi::c_void) -> NOTIFYICONDATAW {
    unsafe {
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = TRAY_HWND.load(Ordering::SeqCst) as *mut std::ffi::c_void;
        nid.uID = 1;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAYICON;
        nid.hIcon = hicon;
        let tip: Vec<u16> = "VoxMiM\0".encode_utf16().collect();
        for (i, &c) in tip.iter().enumerate() {
            if i < 127 { nid.szTip[i] = c; }
        }
        nid
    }
}

/// Пересоздать иконку (NIM_ADD). Возвращает true, только если трей принял иконку.
unsafe fn recreate_tray_icon() -> bool {
    let ready = TRAY_READY.lock().unwrap()
        .as_ref()
        .map(|r| r.load(Ordering::SeqCst))
        .unwrap_or(false);
    let recovering = TRAY_RECOVERING.load(Ordering::SeqCst);
    let recording = TRAY_RECORDING.lock().unwrap()
        .as_ref()
        .map(|r| r.load(Ordering::SeqCst))
        .unwrap_or(false);
    let hicon = if !ready || recovering {
        TRAY_HICON_LOADING.load(Ordering::SeqCst)
    } else if recording {
        TRAY_HICON_REC.load(Ordering::SeqCst)
    } else {
        TRAY_HICON_IDLE.load(Ordering::SeqCst)
    } as *mut std::ffi::c_void;
    unsafe {
        let nid = build_nid(hicon);
        Shell_NotifyIconW(NIM_ADD, &nid) != 0
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: *mut std::ffi::c_void, msg: u32, wparam: usize, lparam: isize,
) -> isize {
    // Проводник перезапущен — пересоздаём иконку (проверяем принятие).
    // Сообщение регистрируется в run(); сравнение с константой 0x0006 (WM_ACTIVATE) было ошибкой.
    let taskbar_msg = TASKBAR_CREATED.load(Ordering::SeqCst);
    if taskbar_msg != 0 && msg == taskbar_msg {
        unsafe {
            if recreate_tray_icon() {
                TRAY_RECREATE_PENDING.store(false, Ordering::SeqCst);
                log::info!("Трей-иконка восстановлена (TaskbarCreated)");
            } else {
                TRAY_RECREATE_PENDING.store(true, Ordering::SeqCst);
                log::warn!("Трей-иконка: проводник ещё не готов, повторяю через таймер...");
            }
        }
        return 0;
    }

    match msg {
        WM_ALREADY_RUNNING => {
            // Второй экземпляр приложения: подсказываем, что VoxMiM уже работает
            let title = crate::lang::t("notify.already_running.title");
            crate::ui::tray::notify(&title, &crate::lang::t("notify.already_running.text"));
            return 0;
        }
        WM_TRAYICON => {
            let event = (lparam & 0xFFFF) as u32;
            if event == WM_RBUTTONUP {
                unsafe { show_menu(hwnd); }
            }
            return 0;
        }
        WM_TIMER => {
            if wparam == TIMER_ID {
                unsafe {
                    // Проводник перезапущен, иконка ещё не принята — повторяем NIM_ADD
                    if TRAY_RECREATE_PENDING.load(Ordering::SeqCst) {
                        if recreate_tray_icon() {
                            TRAY_RECREATE_PENDING.store(false, Ordering::SeqCst);
                            log::info!("Трей-иконка восстановлена (повторная попытка)");
                        }
                    }

                    let ready = TRAY_READY.lock().unwrap()
                        .as_ref()
                        .map(|r| r.load(Ordering::SeqCst))
                        .unwrap_or(false);

                    let recovering = TRAY_RECOVERING.load(Ordering::SeqCst);

                    let hicon = if !ready || recovering {
                        TRAY_HAS_READY.store(false, Ordering::SeqCst);
                        let prev = TRAY_BLINK_TOGGLE.fetch_xor(true, Ordering::SeqCst);
                        if prev {
                            TRAY_HICON_LOADING.load(Ordering::SeqCst)
                        } else {
                            TRAY_HICON_BLANK.load(Ordering::SeqCst)
                        }
                    } else {
                        let first_ready = !TRAY_HAS_READY.swap(true, Ordering::SeqCst);
                        let rec = TRAY_RECORDING.lock().unwrap()
                            .as_ref()
                            .map(|r| r.load(Ordering::SeqCst))
                            .unwrap_or(false);
                        let prev = TRAY_IS_RECORDING.load(Ordering::SeqCst);
                        if rec == prev && !first_ready {
                            return 0;
                        }
                        TRAY_IS_RECORDING.store(rec, Ordering::SeqCst);
                        if rec {
                            TRAY_HICON_REC.load(Ordering::SeqCst)
                        } else {
                            TRAY_HICON_IDLE.load(Ordering::SeqCst)
                        }
                    } as *mut std::ffi::c_void;

                    let mut mnid: NOTIFYICONDATAW = std::mem::zeroed();
                    mnid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
                    mnid.hWnd = TRAY_HWND.load(Ordering::SeqCst) as *mut std::ffi::c_void;
                    mnid.uID = 1;
                    mnid.uFlags = NIF_ICON;
                    mnid.hIcon = hicon;
                    Shell_NotifyIconW(NIM_MODIFY, &mnid);
                }
            }
            return 0;
        }
        WM_COMMAND => {
            let id = (wparam & 0xFFFF) as u32;
            if let Some(ref tx) = *TRAY_TX.lock().unwrap() {
                match id {
                    CMD_SETTINGS => { let _ = tx.send(AppCommand::OpenSettings); }
                    CMD_COPY_LAST => { let _ = tx.send(AppCommand::CopyLastText); }
                    CMD_CONSOLE => {
                        let raw = crate::CONSOLE_HWND.load(std::sync::atomic::Ordering::SeqCst);
                        if raw != 0 {
                            unsafe {
                                unsafe extern "system" {
                                    fn IsWindowVisible(hWnd: *mut std::ffi::c_void) -> i32;
                                    fn ShowWindow(hWnd: *mut std::ffi::c_void, nCmdShow: i32) -> i32;
                                }
                                let hwnd = raw as *mut std::ffi::c_void;
                                if IsWindowVisible(hwnd) != 0 {
                                    ShowWindow(hwnd, 0); // SW_HIDE
                                } else {
                                    ShowWindow(hwnd, 5); // SW_SHOW
                                }
                            }
                        }
                    }
                    CMD_AUTOSTOP => {
                        let _was = TRAY_AUTOSTOP.fetch_xor(true, Ordering::SeqCst);
                        let _ = tx.send(AppCommand::ToggleVad);
                    }
                    CMD_WAKE => {
                        let _was = TRAY_WAKE.fetch_xor(true, Ordering::SeqCst);
                        let _ = tx.send(AppCommand::ToggleWake);
                    }
                    CMD_MATH => {
                        let _ = tx.send(AppCommand::ToggleMathMode);
                    }
                    CMD_ADD_WORD => {
                        let hwnd_parent = TRAY_HWND.load(Ordering::SeqCst) as *mut std::ffi::c_void;
                        let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
                        crate::ui::dialog::show_add_word_dialog(hwnd_parent, instance);
                    }
                    CMD_EDIT_DICT => { let _ = tx.send(AppCommand::EditUserDict); }
                    CMD_ADD_HALL => {
                        let hwnd_parent = TRAY_HWND.load(Ordering::SeqCst) as *mut std::ffi::c_void;
                        let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
                        crate::ui::dialog::show_add_hall_dialog(hwnd_parent, instance);
                    }
                    CMD_EDIT_HALL => { let _ = tx.send(AppCommand::EditHallDict); }
                    CMD_TRANSCRIBE_FILE => { self::on_transcribe_file(tx.clone()); }
                    CMD_SUBTITLE_FILE => { self::on_subtitle_file(tx.clone()); }
                    CMD_CLEAR_CLIPBOARD => { self::on_clear_clipboard(); }
                    CMD_QUIT => { let _ = tx.send(AppCommand::Quit); }
                    _ => {}
                }
            }
            return 0;
        }
        WM_DESTROY => {
            unsafe {
                KillTimer(hwnd, TIMER_ID);
                PostQuitMessage(0);
            }
            return 0;
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn on_transcribe_file(tx: Sender<AppCommand>) {
    let path = crate::ui::dialog::pick_audio_file();
    if let Some(p) = path {
        let _ = tx.send(AppCommand::TranscribeFile(p));
    }
}

fn on_subtitle_file(tx: Sender<AppCommand>) {
    let path = crate::ui::dialog::pick_audio_file();
    if let Some(p) = path {
        let _ = tx.send(AppCommand::SubtitleFile(p));
    }
}

/// Пункт трея: очистить буфер обмена (убрать скриншот/файлы).
fn on_clear_clipboard() {
    let title = crate::lang::t("notify.clipboard.title");
    match crate::input::inserter::TextInserter::clear_clipboard() {
        Ok(()) => {
            log::info!("Буфер обмена очищен из трея");
            crate::ui::tray::notify(&title, &crate::lang::t("notify.clipboard.cleared"));
        }
        Err(e) => {
            log::error!("Очистка буфера обмена: {e}");
            crate::ui::tray::notify(&title, &format!("{}: {e}", crate::lang::t("notify.clipboard.error")));
        }
    }
}

unsafe fn show_menu(hwnd: *mut std::ffi::c_void) {
    let menu = unsafe { CreatePopupMenu() };
    if menu.is_null() { return; }

    let console_visible = unsafe {
        unsafe extern "system" {
            fn IsWindowVisible(hWnd: *mut std::ffi::c_void) -> i32;
        }
        let raw = crate::CONSOLE_HWND.load(std::sync::atomic::Ordering::SeqCst);
        raw != 0 && IsWindowVisible(raw as *mut std::ffi::c_void) != 0
    };

    let state = TrayMenuState {
        vad_on: TRAY_AUTOSTOP.load(Ordering::SeqCst),
        wake_on: TRAY_WAKE.load(Ordering::SeqCst),
        console_visible,
    };

    let version = format!("{} ({})", env!("CARGO_PKG_VERSION"), env!("VOXMIM_BUILD"));
    for item in menu_items(&state) {
        unsafe { append_menu_item(menu, &item, &version); }
    }

    let mut pt: POINT = unsafe { std::mem::zeroed() };
    unsafe { GetCursorPos(&mut pt); }
    unsafe { SetForegroundWindow(hwnd as isize); }

    unsafe {
        TrackPopupMenu(menu, TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, 0, hwnd, std::ptr::null_mut());
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
    }
}

unsafe fn append_menu_item(
    menu: *mut std::ffi::c_void,
    item: &crate::ui::tray_menu::TrayMenuItem,
    version: &str,
) {
    unsafe {
        match item.kind {
            MenuKind::Separator => {
                AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            }
            MenuKind::Version => {
                let label = lang::t(item.label_key).replace("{version}", version);
                let w: Vec<u16> = format!("{label}\0").encode_utf16().collect();
                AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, w.as_ptr());
            }
            MenuKind::Item => {
                let w = lang::t_utf16(item.label_key);
                AppendMenuW(menu, MF_STRING, item.id as usize, w.as_ptr());
            }
            MenuKind::Checked(on) => {
                let flags = MF_STRING | if on { MF_CHECKED } else { MF_UNCHECKED };
                let w = lang::t_utf16(item.label_key);
                AppendMenuW(menu, flags, item.id as usize, w.as_ptr());
            }
        }
    }
}

pub fn set_vad_state(on: bool) {
    TRAY_AUTOSTOP.store(on, Ordering::SeqCst);
}

pub fn set_wake_state(on: bool) {
    TRAY_WAKE.store(on, Ordering::SeqCst);
}

pub(crate) fn icon_from_bytes(data: &[u8]) -> *mut std::ffi::c_void {
    if let Ok(img) = image::load_from_memory(data) {
        let rgba = img.to_rgba8();
        let (w, h) = rgba.dimensions();
        let pixels = rgba.into_raw();
        let hicon = create_hicon(&pixels, w, h);
        if !hicon.is_null() {
            return hicon;
        }
    }
    std::ptr::null_mut()
}

fn create_hicon(rgba: &[u8], width: u32, height: u32) -> *mut std::ffi::c_void {
    unsafe {
        let stride = ((width * 32 + 31) / 32) * 4;
        let and_h = ((height + 31) / 32) as usize;
        let and_size = and_h * 4 * (width as usize / 32 + 1);
        let xor_size = (stride * height) as usize;

        let mut xor_bits = vec![0u8; xor_size];
        let mut and_bits = vec![0u8; and_size];

        for y in 0..height {
            for x in 0..width {
                let si = ((y * width + x) * 4) as usize;
                let di = (y * stride + x * 4) as usize;
                let a = rgba[si + 3];
                xor_bits[di] = rgba[si + 2];
                xor_bits[di + 1] = rgba[si + 1];
                xor_bits[di + 2] = rgba[si];
                xor_bits[di + 3] = a;
                if a < 128 {
                    let bi = (y * ((width + 31) / 32) * 4 + x / 32) as usize;
                    if bi < and_bits.len() {
                        and_bits[bi] |= 0x80u8.wrapping_shr(x % 32);
                    }
                }
            }
        }

        let icon = CreateIcon(
            std::ptr::null_mut(),
            width as i32,
            height as i32,
            1, 32,
            and_bits.as_ptr(),
            xor_bits.as_ptr(),
        );
        if icon.is_null() {
            log::warn!("CreateIcon failed");
        }
        icon
    }
}

fn make_blank_icon() -> *mut std::ffi::c_void {
    let rgba = vec![0u8; 4];
    create_hicon(&rgba, 1, 1)
}
