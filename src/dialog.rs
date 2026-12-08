//! Native single line text prompt (Windows only).
//!
//! `platform::prompt_text` used to shell out to PowerShell and build a WinForms
//! form. Starting the host costs one to two seconds before anything is on
//! screen, which is very visible when the panel hides itself for the dialog.
//! This draws a small classic Win32 dialog (label + edit + two buttons) on the
//! calling thread instead, so it appears the moment the click is handled.
//!
//! The caller is a worker thread; the dialog creates its own window and pumps
//! its own messages, so it never blocks the tray event loop.

use std::cell::RefCell;
use std::mem::{size_of, zeroed};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, COLOR_WINDOW, COLOR_WINDOWTEXT, CreateFontW,
    DEFAULT_CHARSET, DEFAULT_PITCH, DeleteObject, FF_DONTCARE, FW_NORMAL, GetMonitorInfoW,
    GetStockObject, GetSysColor, HBRUSH, HDC, HFONT, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromPoint, OUT_DEFAULT_PRECIS, SetBkColor, SetTextColor, WHITE_BRUSH,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{SetFocus, VK_ESCAPE, VK_RETURN};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, BS_DEFPUSHBUTTON, BS_PUSHBUTTON, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT,
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, ES_AUTOHSCROLL, GetCursorPos,
    GetForegroundWindow, GetMessageW, GetWindowTextW, GetWindowThreadProcessId, HWND_TOPMOST,
    IDC_ARROW, IDCANCEL, IDOK, IsDialogMessageW, LoadCursorW, MSG, PostQuitMessage, RegisterClassW,
    SW_SHOW, SendMessageW, SetForegroundWindow, SetWindowPos, ShowWindow, TranslateMessage,
    WM_CLOSE, WM_COMMAND, WM_CTLCOLORBTN, WM_CTLCOLOREDIT, WM_CTLCOLORSTATIC, WM_DESTROY,
    WM_KEYDOWN, WM_SETFONT, WNDCLASSW, WS_CAPTION, WS_CHILD, WS_EX_CLIENTEDGE, WS_EX_DLGMODALFRAME,
    WS_EX_TOPMOST, WS_POPUP, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};

const CLASS: &str = "frpc_tray_prompt";

/// `EM_SETSEL`, spelled out because the constant lives behind another feature.
const EM_SETSEL: u32 = 0x00B1;

/// How much of the edit contents is read back; a `host:port` never needs more.
const TEXT_CAPACITY: usize = 1024;

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

struct State {
    edit: HWND,
    accepted: bool,
    text: String,
}

/// Ask for one line of text. `Ok(None)` means the user cancelled.
pub fn prompt(title: &str, message: &str, default: &str) -> Result<Option<String>, String> {
    STATE.with(|cell| *cell.borrow_mut() = None);

    // SAFETY: every call below is a documented Win32 call on a window this
    // function created, on the thread that created it.
    unsafe {
        let instance = GetModuleHandleW(std::ptr::null());
        let class = wide(CLASS);
        let class_wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: std::ptr::null_mut(),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            // System dialog background; the controls paint themselves.
            hbrBackground: (COLOR_WINDOW + 1) as isize as HBRUSH,
            lpszMenuName: std::ptr::null(),
            lpszClassName: class.as_ptr(),
        };
        RegisterClassW(&class_wc);

        let style = WS_POPUP | WS_CAPTION | WS_SYSMENU;
        let ex_style = WS_EX_TOPMOST | WS_EX_DLGMODALFRAME;
        let title_w = wide(title);
        let hwnd = CreateWindowExW(
            ex_style,
            class.as_ptr(),
            title_w.as_ptr(),
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return Err("创建输入对话框失败".to_string());
        }

        let scale = GetDpiForWindow(hwnd).max(96) as f64 / 96.0;
        let px = |value: f64| ((value * scale).round() as i32).max(1);
        let (width, height) = (px(460.0), px(150.0));
        let pad = px(16.0);
        let label_h = px(40.0);
        let edit_h = px(28.0);
        let button_w = px(88.0);
        let button_h = px(30.0);
        let font = create_font(px(14.0));

        let label = child(
            hwnd,
            "STATIC",
            message,
            WS_CHILD | WS_VISIBLE,
            0,
            0,
            RECT {
                left: pad,
                top: pad,
                right: width - pad,
                bottom: pad + label_h,
            },
        );
        let edit = child(
            hwnd,
            "EDIT",
            default,
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_AUTOHSCROLL as u32,
            WS_EX_CLIENTEDGE,
            0,
            RECT {
                left: pad,
                top: pad + label_h + px(8.0),
                right: width - pad,
                bottom: pad + label_h + px(8.0) + edit_h,
            },
        );
        let ok = child(
            hwnd,
            "BUTTON",
            "确定",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_DEFPUSHBUTTON as u32,
            0,
            IDOK,
            RECT {
                left: width - pad - button_w,
                top: height - pad - button_h,
                right: width - pad,
                bottom: height - pad,
            },
        );
        let cancel = child(
            hwnd,
            "BUTTON",
            "取消",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON as u32,
            0,
            IDCANCEL,
            RECT {
                left: width - pad - button_w * 2 - px(8.0),
                top: height - pad - button_h,
                right: width - pad - button_w - px(8.0),
                bottom: height - pad,
            },
        );
        for control in [label, edit, ok, cancel] {
            SendMessageW(control, WM_SETFONT, font as WPARAM, 1);
        }
        STATE.with(|cell| {
            *cell.borrow_mut() = Some(State {
                edit,
                accepted: false,
                text: String::new(),
            })
        });

        let mut frame = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        AdjustWindowRectEx(&mut frame, style, 0, ex_style);
        let outer_w = frame.right - frame.left;
        let outer_h = frame.bottom - frame.top;
        let (x, y) = center_on_cursor(outer_w, outer_h);
        SetWindowPos(hwnd, HWND_TOPMOST, x, y, outer_w, outer_h, 0);
        ShowWindow(hwnd, SW_SHOW);
        force_foreground(hwnd);
        SetFocus(edit);
        SendMessageW(edit, EM_SETSEL, 0, -1isize as LPARAM);

        loop {
            let mut message: MSG = zeroed();
            let ret = GetMessageW(&mut message, std::ptr::null_mut(), 0, 0);
            if ret <= 0 {
                break;
            }
            // Enter and Esc are handled here rather than left to
            // `IsDialogMessage`, which only knows them for real dialogs.
            if message.message == WM_KEYDOWN {
                match message.wParam as u16 {
                    VK_RETURN => {
                        finish(hwnd, true);
                        continue;
                    }
                    VK_ESCAPE => {
                        finish(hwnd, false);
                        continue;
                    }
                    _ => {}
                }
            }
            if IsDialogMessageW(hwnd, &message) == 0 {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }

        if !font.is_null() {
            DeleteObject(font as _);
        }

        let state = STATE.with(|cell| cell.borrow_mut().take());
        match state {
            Some(state) if state.accepted => {
                let text = state.text.trim().to_string();
                Ok(if text.is_empty() { None } else { Some(text) })
            }
            _ => Ok(None),
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_COMMAND => {
                let id = (wparam as u32 & 0xffff) as i32;
                if id == IDOK || id == IDCANCEL {
                    finish(hwnd, id == IDOK);
                    0
                } else {
                    DefWindowProcW(hwnd, msg, wparam, lparam)
                }
            }
            // Controls inherit the system face colour by default, which leaves
            // a grey block behind the message text. Paint every control on the
            // window background instead.
            WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORBTN => {
                let hdc = wparam as HDC;
                SetBkColor(hdc, GetSysColor(COLOR_WINDOW));
                SetTextColor(hdc, GetSysColor(COLOR_WINDOWTEXT));
                GetStockObject(WHITE_BRUSH) as LRESULT
            }
            WM_CLOSE => {
                finish(hwnd, false);
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

/// Store the outcome, then close the window (which ends the message loop).
fn finish(hwnd: HWND, accepted: bool) {
    STATE.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut()
            && let Some(state) = guard.as_mut()
        {
            state.accepted = accepted;
            if accepted {
                state.text = read_text(state.edit);
            }
        }
    });
    unsafe { DestroyWindow(hwnd) };
}

fn read_text(edit: HWND) -> String {
    let mut buffer = vec![0u16; TEXT_CAPACITY];
    let len = unsafe { GetWindowTextW(edit, buffer.as_mut_ptr(), TEXT_CAPACITY as i32) };
    let len = len.max(0) as usize;
    String::from_utf16_lossy(&buffer[..len.min(TEXT_CAPACITY)])
}

/// Create one child control at the given client rectangle.
unsafe fn child(
    parent: HWND,
    class: &str,
    text: &str,
    style: u32,
    ex_style: u32,
    id: i32,
    rect: RECT,
) -> HWND {
    unsafe {
        let class = wide(class);
        let text = wide(text);
        CreateWindowExW(
            ex_style,
            class.as_ptr(),
            text.as_ptr(),
            style,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            parent,
            // The control id travels in the `HMENU` argument; `WM_COMMAND`
            // reports it in the low word of `wParam`.
            id as isize as _,
            GetModuleHandleW(std::ptr::null()),
            std::ptr::null(),
        )
    }
}

unsafe fn create_font(height: i32) -> HFONT {
    unsafe {
        let face = wide("Microsoft YaHei UI");
        CreateFontW(
            -height,
            0,
            0,
            0,
            FW_NORMAL as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            (DEFAULT_PITCH | FF_DONTCARE) as u32,
            face.as_ptr(),
        )
    }
}

/// Center the dialog on the monitor that holds the mouse pointer.
unsafe fn center_on_cursor(width: i32, height: i32) -> (i32, i32) {
    unsafe {
        let mut cursor = POINT { x: 0, y: 0 };
        GetCursorPos(&mut cursor);
        let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
        let mut info: MONITORINFO = zeroed();
        info.cbSize = size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return (cursor.x - width / 2, cursor.y - height / 2);
        }
        let work: RECT = info.rcWork;
        (
            work.left + ((work.right - work.left) - width) / 2,
            work.top + ((work.bottom - work.top) - height) / 2,
        )
    }
}

/// The prompt runs on a worker thread, so the dialog has to be brought to the
/// foreground by hand; attaching to the current foreground thread is the
/// documented workaround for the foreground lock.
unsafe fn force_foreground(hwnd: HWND) {
    unsafe {
        let foreground = GetForegroundWindow();
        let foreground_thread = if foreground.is_null() {
            0
        } else {
            GetWindowThreadProcessId(foreground, std::ptr::null_mut())
        };
        let this_thread = GetCurrentThreadId();
        let attached = foreground_thread != 0
            && foreground_thread != this_thread
            && AttachThreadInput(this_thread, foreground_thread, 1) != 0;
        SetForegroundWindow(hwnd);
        if attached {
            AttachThreadInput(this_thread, foreground_thread, 0);
        }
    }
}

unsafe fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}
