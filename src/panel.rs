//! Self drawn tray panel (Windows only).
//!
//! A native popup menu is dismissed by Windows as soon as one of its items is
//! clicked, and its content cannot be updated while it is on screen. Both hurt
//! the STUN flow: a probe takes seconds and the user wants to watch the list
//! change while it runs. This module draws the same menu into a small topmost
//! popup window instead, so it stays open after a click, repaints live, and
//! closes on Esc, on a click outside, or when it loses focus.
//!
//! Everything here runs on the tray event loop thread; the window is created
//! once and only shown/hidden afterwards. Painting is plain GDI so no extra
//! rendering stack (and no webview) is needed.

use std::cell::RefCell;
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::time::{Duration, Instant};

use tao::event_loop::EventLoopProxy;
use tray_icon::Rect;

use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush,
    DEFAULT_CHARSET, DEFAULT_PITCH, DT_END_ELLIPSIS, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE,
    DT_VCENTER, DeleteObject, DrawTextW, Ellipse, EndPaint, FF_DONTCARE, FW_MEDIUM, FW_NORMAL,
    FillRect, GetMonitorInfoW, GetStockObject, HDC, HFONT, InvalidateRect,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, NULL_PEN, OUT_DEFAULT_PRECIS,
    PAINTSTRUCT, RoundRect, SelectObject, SetBkMode, SetTextColor,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE, VK_LBUTTON};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, GetCursorPos, GetWindowRect,
    HWND_TOPMOST, IDC_ARROW, IsWindowVisible, LoadCursorW, PostMessageW, RegisterClassW, SW_HIDE,
    SW_SHOW, SWP_NOACTIVATE, SWP_NOZORDER, SetForegroundWindow, SetWindowPos, ShowWindow,
    WA_INACTIVE, WM_ACTIVATE, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_NCCREATE, WM_NULL, WM_PAINT, WNDCLASSW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_POPUP,
};

use crate::config::list_configs;
use crate::frpconf;
use crate::stun::ProbeResult;
use crate::tray::{
    self, AppState, ID_AUTOSTART, ID_CHECK_UPDATE, ID_CONFIG_PREFIX, ID_QUIT, ID_REDOWNLOAD,
    ID_START, ID_STOP, ID_STUN_ADD_NODE, ID_STUN_ADD_SOURCE, ID_STUN_EDIT_NODES,
    ID_STUN_EDIT_SOURCES, ID_STUN_OPEN_DIR, ID_STUN_PREFIX, ID_STUN_REFRESH, ID_STUN_RESTORE,
};

/// Collapsible section that hides the rarely used entries.
pub const ID_TOOLS: &str = "panel_tools";

/// How many probed servers fit in the panel before it starts scrolling.
const SERVER_LIMIT: usize = 10;

const PANEL_CLASS: &str = "frpc_tray_panel";

/// Ignore a focus loss right after showing: Windows sometimes reports one
/// before the new window has really taken over the foreground.
const FOCUS_GRACE: Duration = Duration::from_millis(150);

thread_local! {
    static PANEL: RefCell<Option<Inner>> = const { RefCell::new(None) };
}

/// Handle owned by the app; all drawing state lives in the thread local above.
pub struct Panel {
    proxy: EventLoopProxy<String>,
}

impl Panel {
    pub fn new(proxy: EventLoopProxy<String>) -> Self {
        Self { proxy }
    }

    pub fn is_open(&self) -> bool {
        with_inner(|inner| inner.is_open()).unwrap_or(false)
    }

    /// Show the panel next to `anchor` (the tray icon), or hide it when it is
    /// already on screen.
    pub fn toggle(&self, state: &AppState, anchor: Option<Rect>) {
        if self.is_open() {
            self.hide();
        } else {
            self.open(state, anchor);
        }
    }

    pub fn open(&self, state: &AppState, anchor: Option<Rect>) {
        if !ensure_window(&self.proxy) {
            return;
        }
        with_inner(|inner| inner.open(state, anchor));
    }

    pub fn hide(&self) {
        with_inner(|inner| inner.hide());
    }

    /// Rebuild the content while the panel is on screen. A closed panel is left
    /// alone; it is rebuilt from the current state when it opens again.
    pub fn update(&self, state: &AppState) {
        with_inner(|inner| {
            if !inner.is_open() {
                return;
            }
            let rows = build_rows(state, inner.tools);
            inner.set_rows(rows);
        });
    }

    pub fn toggle_tools(&self) {
        with_inner(|inner| {
            inner.tools = !inner.tools;
            inner.scroll = 0;
        });
    }

    /// Close the panel when the user clicks anywhere else. `WM_ACTIVATE`
    /// already covers the usual case; this catches the case where the popup
    /// never got the foreground in the first place.
    pub fn sync(&self) {
        with_inner(|inner| inner.sync());
    }
}

fn with_inner<R>(f: impl FnOnce(&mut Inner) -> R) -> Option<R> {
    PANEL.with(|cell| {
        let mut guard = cell.try_borrow_mut().ok()?;
        let inner = guard.as_mut()?;
        Some(f(inner))
    })
}

struct Inner {
    hwnd: HWND,
    proxy: EventLoopProxy<String>,
    dpi: u32,
    dark: bool,
    anchor: Option<Rect>,
    rows: Vec<Row>,
    heights: Vec<i32>,
    hover: Option<String>,
    scroll: i32,
    tools: bool,
    shown_at: Instant,
    content_h: i32,
    view_h: i32,
    font_title: HFONT,
    font_item: HFONT,
    font_small: HFONT,
    fonts_dpi: u32,
}

impl Inner {
    fn new(hwnd: HWND, proxy: EventLoopProxy<String>) -> Self {
        Self {
            hwnd,
            proxy,
            dpi: 96,
            dark: false,
            anchor: None,
            rows: Vec::new(),
            heights: Vec::new(),
            hover: None,
            scroll: 0,
            tools: false,
            shown_at: Instant::now(),
            content_h: 0,
            view_h: 0,
            font_title: std::ptr::null_mut(),
            font_item: std::ptr::null_mut(),
            font_small: std::ptr::null_mut(),
            fonts_dpi: 0,
        }
    }

    fn open(&mut self, state: &AppState, anchor: Option<Rect>) {
        self.anchor = anchor;
        self.dark = dark_mode();
        let dpi = unsafe { GetDpiForWindow(self.hwnd) };
        self.dpi = if dpi >= 96 { dpi } else { 96 };
        self.ensure_fonts();
        self.rows = build_rows(state, self.tools);
        self.scroll = 0;
        self.hover = None;
        self.relayout();
        // Set the timestamp before showing: the focus messages that arrive
        // while the window is being shown must not close it.
        self.shown_at = Instant::now();
        unsafe {
            ShowWindow(self.hwnd, SW_SHOW);
            SetForegroundWindow(self.hwnd);
            // The shell needs a posted message after the menu/popup dance for
            // the task switch to settle; same trick tray-icon uses.
            PostMessageW(self.hwnd, WM_NULL, 0, 0);
        }
        self.repaint();
    }

    fn hide(&mut self) {
        unsafe { ShowWindow(self.hwnd, SW_HIDE) };
        self.hover = None;
    }

    fn is_open(&self) -> bool {
        unsafe { IsWindowVisible(self.hwnd) != 0 }
    }

    fn repaint(&self) {
        unsafe { InvalidateRect(self.hwnd, std::ptr::null(), 0) };
    }

    fn metrics(&self) -> Metrics {
        Metrics::new(self.dpi)
    }

    fn ensure_fonts(&mut self) {
        if self.fonts_dpi == self.dpi {
            return;
        }
        unsafe {
            for font in [self.font_title, self.font_item, self.font_small] {
                if !font.is_null() {
                    DeleteObject(font as _);
                }
            }
            let m = self.metrics();
            self.font_title = create_font(m.font, FW_MEDIUM);
            self.font_item = create_font(m.font, FW_NORMAL);
            self.font_small = create_font(m.small, FW_NORMAL);
        }
        self.fonts_dpi = self.dpi;
    }

    /// Position and size the window for the current content, then repaint.
    fn relayout(&mut self) {
        let m = self.metrics();
        self.heights = self.rows.iter().map(|row| row.height(&m)).collect();
        self.content_h = m.pad_y * 2 + self.heights.iter().sum::<i32>();
        let work = work_area(self.anchor);
        let avail = (work.bottom - work.top) - m.pad_y * 4;
        self.view_h = self.content_h.min(avail.max(m.item_h * 6));
        let max_scroll = (self.content_h - self.view_h).max(0);
        self.scroll = self.scroll.clamp(0, max_scroll);
        let (x, y) = place(self.anchor, &work, m.width, self.view_h, m.pad_x);
        self.apply_geometry(x, y, m.width, self.view_h);
    }

    /// Move/resize only when something actually changed. Re-asserting the same
    /// geometry on every refresh made the window re-composite constantly, which
    /// is what made the panel look like it was shaking during a probe.
    fn apply_geometry(&mut self, x: i32, y: i32, width: i32, height: i32) {
        let current = self.geometry();
        if current == Some((x, y, width, height)) {
            return;
        }
        unsafe {
            SetWindowPos(
                self.hwnd,
                HWND_TOPMOST,
                x,
                y,
                width,
                height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    fn geometry(&self) -> Option<(i32, i32, i32, i32)> {
        let mut rect: RECT = unsafe { zeroed() };
        if unsafe { GetWindowRect(self.hwnd, &mut rect) } == 0 {
            return None;
        }
        Some((
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
        ))
    }

    /// Replace the rows, repainting only what changed.
    fn set_rows(&mut self, rows: Vec<Row>) {
        if rows == self.rows {
            return;
        }
        let same_len = rows.len() == self.rows.len();
        let changed: Vec<usize> = rows
            .iter()
            .zip(&self.rows)
            .enumerate()
            .filter(|(_, (new, old))| new != old)
            .map(|(index, _)| index)
            .collect();
        let before = self.geometry();
        self.rows = rows;
        self.relayout();
        if same_len && changed.len() <= 4 && before == self.geometry() {
            self.invalidate_rows(&changed);
        } else {
            self.repaint();
        }
    }

    /// Invalidate the client rectangle of the given rows only.
    fn invalidate_rows(&self, indexes: &[usize]) {
        let m = self.metrics();
        let mut top = m.pad_y - self.scroll;
        for (index, height) in self.heights.iter().enumerate() {
            if indexes.contains(&index) {
                let rect = RECT {
                    left: 0,
                    top,
                    right: m.width,
                    bottom: top + height,
                };
                unsafe { InvalidateRect(self.hwnd, &rect, 0) };
            }
            top += height;
        }
    }

    /// Client rectangle of the row carrying `id`, used for hover updates.
    fn row_rect(&self, id: &str) -> Option<RECT> {
        let m = self.metrics();
        let mut top = m.pad_y - self.scroll;
        for (row, height) in self.rows.iter().zip(&self.heights) {
            if let Row::Item(item) = row
                && item.id == id
            {
                return Some(RECT {
                    left: 0,
                    top,
                    right: m.width,
                    bottom: top + height,
                });
            }
            top += height;
        }
        None
    }

    fn sync(&mut self) {
        if !self.is_open() {
            return;
        }
        let mut cursor = POINT { x: 0, y: 0 };
        if unsafe { GetCursorPos(&mut cursor) } == 0 {
            return;
        }
        // A click on the tray icon is handled by its own event; letting this
        // close the panel too would make that click toggle it straight back.
        if self.anchor.is_some_and(|r| in_rect(r, cursor)) {
            return;
        }
        if self.contains(cursor) {
            return;
        }
        let pressed = unsafe { GetAsyncKeyState(VK_LBUTTON as i32) } < 0;
        if pressed {
            self.hide();
        }
    }

    fn contains(&self, point: POINT) -> bool {
        let mut rect: RECT = unsafe { zeroed() };
        unsafe { GetWindowRect(self.hwnd, &mut rect) };
        point.x >= rect.left && point.x < rect.right && point.y >= rect.top && point.y < rect.bottom
    }

    /// Id of the clickable row under the given client coordinates.
    fn item_at(&self, x: i32, y: i32) -> Option<String> {
        let m = self.metrics();
        let mut top = m.pad_y - self.scroll;
        for (row, height) in self.rows.iter().zip(&self.heights) {
            let rect = RECT {
                left: m.pad_x - m.row_inset,
                top: top + 1,
                right: m.width - m.pad_x + m.row_inset,
                bottom: top + height - 1,
            };
            let inside = x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom;
            if inside
                && let Row::Item(item) = row
                && item.enabled
            {
                return Some(item.id.clone());
            }
            top += height;
        }
        None
    }

    fn on_message(
        &mut self,
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Option<isize> {
        match msg {
            WM_NCCREATE => Some(1),
            WM_ERASEBKGND => Some(1),
            WM_PAINT => {
                unsafe {
                    let mut ps: PAINTSTRUCT = zeroed();
                    let hdc = BeginPaint(hwnd, &mut ps);
                    self.paint(hdc);
                    EndPaint(hwnd, &ps);
                }
                Some(0)
            }
            WM_MOUSEMOVE => {
                let x = loword(lparam);
                let y = hiword(lparam);
                let id = self.item_at(x, y);
                if id != self.hover {
                    let previous = self.hover.take().and_then(|old| self.row_rect(&old));
                    self.hover = id;
                    if let Some(rect) = previous {
                        unsafe { InvalidateRect(hwnd, &rect, 0) };
                    }
                    if let Some(rect) = self.hover.as_deref().and_then(|id| self.row_rect(id)) {
                        unsafe { InvalidateRect(hwnd, &rect, 0) };
                    }
                }
                Some(0)
            }
            WM_LBUTTONUP => {
                // Client coordinates, matching `item_at`. Clicking a gap or a
                // non clickable row just does nothing; clicks outside the
                // window never get here, they are handled by `sync` and
                // `WM_ACTIVATE`.
                let x = loword(lparam);
                let y = hiword(lparam);
                if let Some(id) = self.item_at(x, y) {
                    let _ = self.proxy.send_event(id);
                }
                Some(0)
            }
            WM_MOUSEWHEEL => {
                let delta = ((wparam >> 16) & 0xffff) as u16 as i16 as i32;
                let m = self.metrics();
                let step = m.item_h * 2;
                let max_scroll = (self.content_h - self.view_h).max(0);
                self.scroll = (self.scroll - delta / 120 * step).clamp(0, max_scroll);
                self.repaint();
                Some(0)
            }
            WM_KEYDOWN => {
                if wparam as u16 == VK_ESCAPE {
                    self.hide();
                }
                Some(0)
            }
            WM_ACTIVATE => {
                let inactive = (wparam as u32 & 0xffff) == WA_INACTIVE;
                // Preview mode is only there to look at the drawing, so it
                // stays open when another window takes the foreground.
                if inactive && !preview() && self.is_open() && self.shown_at.elapsed() > FOCUS_GRACE
                {
                    self.hide();
                }
                Some(0)
            }
            WM_DESTROY => {
                unsafe {
                    for font in [self.font_title, self.font_item, self.font_small] {
                        if !font.is_null() {
                            DeleteObject(font as _);
                        }
                    }
                }
                self.font_title = std::ptr::null_mut();
                self.font_item = std::ptr::null_mut();
                self.font_small = std::ptr::null_mut();
                self.fonts_dpi = 0;
                Some(0)
            }
            _ => None,
        }
    }

    fn paint(&self, hdc: HDC) {
        let m = self.metrics();
        let pal = palette(self.dark);
        let w = m.width;
        let h = self.view_h;
        unsafe {
            SetBkMode(hdc, 1);
            fill(
                hdc,
                RECT {
                    left: 0,
                    top: 0,
                    right: w,
                    bottom: h,
                },
                pal.bg,
            );
            fill(
                hdc,
                RECT {
                    left: 0,
                    top: 0,
                    right: w,
                    bottom: 1,
                },
                pal.border,
            );
            fill(
                hdc,
                RECT {
                    left: 0,
                    top: h - 1,
                    right: w,
                    bottom: h,
                },
                pal.border,
            );
            fill(
                hdc,
                RECT {
                    left: 0,
                    top: 0,
                    right: 1,
                    bottom: h,
                },
                pal.border,
            );
            fill(
                hdc,
                RECT {
                    left: w - 1,
                    top: 0,
                    right: w,
                    bottom: h,
                },
                pal.border,
            );

            let mut top = m.pad_y - self.scroll;
            for (row, height) in self.rows.iter().zip(&self.heights) {
                self.paint_row(hdc, row, top, *height, w);
                top += *height;
            }

            if self.content_h > self.view_h {
                self.paint_scrollbar(hdc, pal);
            }
        }
    }

    fn paint_row(&self, hdc: HDC, row: &Row, top: i32, height: i32, w: i32) {
        let m = self.metrics();
        let pal = palette(self.dark);
        let mid = top + height / 2;
        unsafe {
            match row {
                Row::Header { running, status } => {
                    let rect = RECT {
                        left: m.pad_x,
                        top,
                        right: w - m.pad_x,
                        bottom: top + height,
                    };
                    text(hdc, self.font_title, "frpc-tray", rect, pal.text, 0);
                    let dot = w - m.pad_x - m.dot_gap - m.status_w;
                    let color = if *running { pal.ok } else { pal.muted };
                    circle(hdc, dot, mid, m.dot_r, color);
                    let rect = RECT {
                        left: dot + m.dot_r * 3,
                        top,
                        right: w - m.pad_x,
                        bottom: top + height,
                    };
                    text(hdc, self.font_small, status, rect, pal.muted, DT_RIGHT);
                }
                Row::Notice(message) => {
                    let rect = RECT {
                        left: m.pad_x,
                        top,
                        right: w - m.pad_x,
                        bottom: top + height,
                    };
                    text(hdc, self.font_small, message, rect, pal.text, 0);
                }
                Row::Section(title) => {
                    let rect = RECT {
                        left: m.pad_x,
                        top,
                        right: w - m.pad_x,
                        bottom: top + height,
                    };
                    text(hdc, self.font_small, title, rect, pal.muted, 0);
                }
                Row::Info(line) => {
                    let rect = RECT {
                        left: m.pad_x,
                        top,
                        right: w - m.pad_x,
                        bottom: top + height,
                    };
                    text(hdc, self.font_small, line, rect, pal.muted, 0);
                }
                Row::Separator => {
                    let line = mid;
                    fill(
                        hdc,
                        RECT {
                            left: m.pad_x,
                            top: line,
                            right: w - m.pad_x,
                            bottom: line + 1,
                        },
                        pal.separator,
                    );
                }
                Row::Item(item) => {
                    let hovered = self.hover.as_deref() == Some(item.id.as_str()) && item.enabled;
                    let row_rect = RECT {
                        left: m.pad_x - m.row_inset,
                        top: top + 1,
                        right: w - m.pad_x + m.row_inset,
                        bottom: top + height - 1,
                    };
                    if hovered {
                        rounded(hdc, row_rect, m.radius, pal.hover);
                    }
                    let color = if !item.enabled {
                        pal.muted
                    } else if item.danger {
                        pal.danger
                    } else {
                        pal.text
                    };
                    let label_left = m.pad_x + if item.radio { m.gutter } else { 0 };
                    if item.radio && item.checked {
                        circle(hdc, m.pad_x + m.gutter / 2, mid, m.dot_r, pal.accent);
                    }
                    let label_right = if item.hint.is_empty() {
                        w - m.pad_x
                    } else {
                        w - m.pad_x - m.hint_w
                    };
                    text(
                        hdc,
                        self.font_item,
                        &item.label,
                        RECT {
                            left: label_left,
                            top,
                            right: label_right,
                            bottom: top + height,
                        },
                        color,
                        0,
                    );
                    if !item.hint.is_empty() {
                        text(
                            hdc,
                            self.font_small,
                            &item.hint,
                            RECT {
                                left: w - m.pad_x - m.hint_w,
                                top,
                                right: w - m.pad_x,
                                bottom: top + height,
                            },
                            pal.muted,
                            DT_RIGHT,
                        );
                    }
                }
            }
        }
    }

    fn paint_scrollbar(&self, hdc: HDC, pal: Palette) {
        let m = self.metrics();
        let track = self.view_h - m.pad_y * 2;
        let thumb = (track * self.view_h / self.content_h).max(m.item_h / 3);
        let max_scroll = (self.content_h - self.view_h).max(1);
        let offset = (self.scroll * (track - thumb) / max_scroll).max(0);
        let right = m.width - 4;
        unsafe {
            rounded(
                hdc,
                RECT {
                    left: right - 3,
                    top: m.pad_y + offset,
                    right,
                    bottom: m.pad_y + offset + thumb,
                },
                4,
                pal.scrollbar,
            );
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let handled = with_inner(|inner| {
        if inner.hwnd != hwnd {
            return None;
        }
        inner.on_message(hwnd, msg, wparam, lparam)
    })
    .flatten();
    match handled {
        Some(result) => result,
        None => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn ensure_window(proxy: &EventLoopProxy<String>) -> bool {
    PANEL.with(|cell| {
        let mut guard = cell.borrow_mut();
        if guard.is_some() {
            return true;
        }
        let hwnd = unsafe { create_window() };
        if hwnd.is_null() {
            return false;
        }
        *guard = Some(Inner::new(hwnd, proxy.clone()));
        true
    })
}

unsafe fn create_window() -> HWND {
    unsafe {
        let class_name = wide(PANEL_CLASS);
        let instance = GetModuleHandleW(std::ptr::null());
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: std::ptr::null_mut(),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };
        RegisterClassW(&wc);

        let title = wide("frpc-tray");
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            0,
            0,
            320,
            320,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return hwnd;
        }
        // Windows 11 rounds popup corners for us; older versions ignore this.
        let round = DWMWCP_ROUND;
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            &round as *const i32 as *const c_void,
            size_of::<i32>() as u32,
        );
        hwnd
    }
}

// ---------------------------------------------------------------------------
// content

#[derive(PartialEq)]
enum Row {
    Header { running: bool, status: String },
    Notice(String),
    Section(&'static str),
    Info(String),
    Item(Item),
    Separator,
}

#[derive(PartialEq)]
struct Item {
    id: String,
    label: String,
    hint: String,
    enabled: bool,
    radio: bool,
    checked: bool,
    danger: bool,
}

impl Item {
    fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            hint: String::new(),
            enabled: true,
            radio: false,
            checked: false,
            danger: false,
        }
    }

    fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = hint.into();
        self
    }

    fn radio(mut self, checked: bool) -> Self {
        self.radio = true;
        self.checked = checked;
        self
    }

    fn checked(mut self, checked: bool) -> Self {
        self.checked = checked;
        self
    }

    fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    fn danger(mut self) -> Self {
        self.danger = true;
        self
    }
}

fn build_rows(state: &AppState, tools: bool) -> Vec<Row> {
    let mut rows = Vec::new();
    rows.push(Row::Header {
        running: state.is_running(),
        status: if state.is_running() {
            "运行中"
        } else {
            "已停止"
        }
        .to_string(),
    });
    if let Some(notice) = &state.notice {
        rows.push(Row::Notice(notice.clone()));
    }

    let start = if state.is_running() {
        Item::new(ID_STOP, "停止 frpc")
    } else {
        Item::new(ID_START, "启动 frpc").enabled(state.frpc_path.is_some())
    };
    rows.push(Row::Item(start));

    let configs = list_configs();
    let current_config = state.resolved_config();
    rows.push(Row::Separator);
    rows.push(Row::Section("配置"));
    if configs.is_empty() {
        rows.push(Row::Info("(无配置文件)".to_string()));
    }
    for name in &configs {
        rows.push(Row::Item(
            Item::new(format!("{}{}", ID_CONFIG_PREFIX, name), name.clone())
                .radio(current_config.as_deref() == Some(name.as_str())),
        ));
    }

    let current_stun = current_config
        .as_ref()
        .map(|name| crate::config::configs_dir().join(name))
        .and_then(|path| frpconf::read_stun_server(&path));

    rows.push(Row::Separator);
    rows.push(Row::Section("STUN 服务器"));
    rows.push(Row::Info(tray::current_status_label(
        &current_stun,
        &state.stun.results,
    )));
    if state.stun.probing {
        rows.push(Row::Info(match state.stun.progress {
            Some((done, total)) => format!("正在测速 {}/{}…", done, total),
            None => "正在测速…".to_string(),
        }));
    } else if !state.stun.results.is_empty() {
        let usable = state.stun.results.iter().filter(|r| r.is_usable()).count();
        rows.push(Row::Info(format!(
            "候选 {} 个 · 可用 {} 个 · {}",
            state.stun.results.len(),
            usable,
            tray::ago_text(state.stun.updated_at)
        )));
    }
    if let Some(note) = state.stun.notes.first() {
        rows.push(Row::Info(tray::truncate(note, 58)));
    }

    let shown = tray::listed_servers(&state.stun.results, SERVER_LIMIT);
    for result in &shown {
        rows.push(Row::Item(
            Item::new(
                format!("{}{}", ID_STUN_PREFIX, result.addr),
                tray::server_head(result),
            )
            .hint(quality_hint(result))
            .radio(current_stun.as_deref() == Some(result.addr.as_str())),
        ));
    }
    // Keep the configured server visible even when it is not among the fastest.
    if let Some(addr) = current_stun.as_deref()
        && !shown.iter().any(|r| r.addr == addr)
    {
        let hint = state
            .stun
            .results
            .iter()
            .find(|r| r.addr == addr)
            .map(quality_hint)
            .unwrap_or_else(|| "未测速".to_string());
        rows.push(Row::Item(
            Item::new(format!("{}{}", ID_STUN_PREFIX, addr), format!("  {}", addr))
                .hint(hint)
                .radio(true),
        ));
    }
    if state.stun.results.is_empty() && !state.stun.probing {
        rows.push(Row::Info("(尚无测速结果)".to_string()));
    }

    let refresh = if state.stun.probing {
        Item::new(ID_STUN_REFRESH, "正在测速…").enabled(false)
    } else {
        Item::new(ID_STUN_REFRESH, "测速并刷新列表")
    };
    rows.push(Row::Item(refresh));
    rows.push(Row::Item(Item::new(ID_STUN_ADD_NODE, "添加自定义节点…")));
    rows.push(Row::Item(Item::new(ID_STUN_ADD_SOURCE, "添加自定义源…")));

    rows.push(Row::Separator);
    rows.push(Row::Item(
        Item::new(ID_AUTOSTART, "自动启动").checked(crate::autostart::is_autostart()),
    ));
    rows.push(Row::Item(Item::new(ID_TOOLS, "更多工具").hint(if tools {
        "收起"
    } else {
        "展开"
    })));
    if tools {
        rows.push(Row::Item(Item::new(ID_CHECK_UPDATE, "检查更新")));
        rows.push(Row::Item(Item::new(ID_REDOWNLOAD, "重新下载 frpc")));
        rows.push(Row::Item(Item::new(ID_STUN_EDIT_NODES, "编辑节点列表…")));
        rows.push(Row::Item(Item::new(ID_STUN_EDIT_SOURCES, "编辑自定义源…")));
        rows.push(Row::Item(Item::new(ID_STUN_OPEN_DIR, "打开 STUN 目录")));
        rows.push(Row::Item(
            Item::new(ID_STUN_RESTORE, "恢复默认（注释 STUN 项）").enabled(current_stun.is_some()),
        ));
    }

    rows.push(Row::Separator);
    rows.push(Row::Item(Item::new(ID_QUIT, "退出").danger()));
    rows
}

fn quality_hint(result: &ProbeResult) -> String {
    match result.latency_ms {
        Some(ms) => {
            let mut hint = format!("{}ms {}", ms, result.grade());
            if result.loss > 0 {
                hint.push_str(&format!(" 丢{}/{}", result.loss, result.attempts));
            }
            hint
        }
        None => "不可用".to_string(),
    }
}

impl Row {
    fn height(&self, m: &Metrics) -> i32 {
        match self {
            Row::Header { .. } => m.header_h,
            Row::Notice(_) | Row::Info(_) => m.info_h,
            Row::Section(_) => m.section_h,
            Row::Item(_) => m.item_h,
            Row::Separator => m.separator_h,
        }
    }
}

// ---------------------------------------------------------------------------
// layout

struct Metrics {
    width: i32,
    pad_x: i32,
    pad_y: i32,
    item_h: i32,
    section_h: i32,
    info_h: i32,
    separator_h: i32,
    header_h: i32,
    gutter: i32,
    hint_w: i32,
    row_inset: i32,
    radius: i32,
    dot_r: i32,
    dot_gap: i32,
    status_w: i32,
    font: i32,
    small: i32,
}

impl Metrics {
    fn new(dpi: u32) -> Self {
        let s = dpi.max(96) as f64 / 96.0;
        let px = |v: f64| ((v * s).round() as i32).max(1);
        Self {
            width: px(372.0),
            pad_x: px(10.0),
            pad_y: px(7.0),
            item_h: px(29.0),
            section_h: px(26.0),
            info_h: px(19.0),
            separator_h: px(8.0),
            header_h: px(26.0),
            gutter: px(18.0),
            hint_w: px(112.0),
            row_inset: px(4.0),
            radius: px(8.0),
            dot_r: px(4.0),
            dot_gap: px(12.0),
            status_w: px(56.0),
            font: px(14.0),
            small: px(12.0),
        }
    }
}

struct Palette {
    bg: COLORREF,
    border: COLORREF,
    text: COLORREF,
    muted: COLORREF,
    hover: COLORREF,
    accent: COLORREF,
    danger: COLORREF,
    separator: COLORREF,
    scrollbar: COLORREF,
    ok: COLORREF,
}

fn palette(dark: bool) -> Palette {
    if dark {
        Palette {
            bg: rgb(32, 32, 32),
            border: rgb(60, 60, 60),
            text: rgb(232, 232, 232),
            muted: rgb(157, 157, 157),
            hover: rgb(46, 46, 46),
            accent: rgb(76, 194, 255),
            danger: rgb(255, 154, 162),
            separator: rgb(51, 51, 51),
            scrollbar: rgb(80, 80, 80),
            ok: rgb(108, 203, 95),
        }
    } else {
        Palette {
            bg: rgb(249, 249, 249),
            border: rgb(223, 223, 223),
            text: rgb(27, 27, 27),
            muted: rgb(118, 118, 118),
            hover: rgb(238, 238, 238),
            accent: rgb(0, 95, 184),
            danger: rgb(196, 43, 28),
            separator: rgb(229, 229, 229),
            scrollbar: rgb(180, 180, 180),
            ok: rgb(15, 123, 15),
        }
    }
}

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    r as COLORREF | ((g as COLORREF) << 8) | ((b as COLORREF) << 16)
}

fn work_area(anchor: Option<Rect>) -> RECT {
    let point = match anchor {
        Some(rect) => POINT {
            x: rect.position.x as i32 + rect.size.width as i32 / 2,
            y: rect.position.y as i32 + rect.size.height as i32 / 2,
        },
        None => {
            let mut cursor = POINT { x: 0, y: 0 };
            unsafe { GetCursorPos(&mut cursor) };
            cursor
        }
    };
    let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
    let mut info: MONITORINFO = unsafe { zeroed() };
    info.cbSize = size_of::<MONITORINFO>() as u32;
    if unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
        return RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
    }
    info.rcWork
}

/// Anchor the panel to the tray icon: above it for a bottom taskbar, below it
/// otherwise, right edges aligned, always inside the work area.
fn place(anchor: Option<Rect>, work: &RECT, w: i32, h: i32, margin: i32) -> (i32, i32) {
    let (ax, ay, aw, ah) = match anchor {
        Some(rect) => (
            rect.position.x as i32,
            rect.position.y as i32,
            rect.size.width as i32,
            rect.size.height as i32,
        ),
        None => {
            let mut cursor = POINT { x: 0, y: 0 };
            unsafe { GetCursorPos(&mut cursor) };
            (cursor.x, cursor.y + margin * 2, 0, 0)
        }
    };
    let above = ay + ah / 2 > (work.top + work.bottom) / 2;
    let mut y = if above {
        ay - h - margin
    } else {
        ay + ah + margin
    };
    let mut x = ax + aw - w;

    let min_x = work.left + margin;
    let max_x = (work.right - w - margin).max(min_x);
    let min_y = work.top + margin;
    let max_y = (work.bottom - h - margin).max(min_y);
    x = x.max(min_x).min(max_x);
    y = y.max(min_y).min(max_y);
    (x, y)
}

fn in_rect(rect: Rect, point: POINT) -> bool {
    let x = rect.position.x as i32;
    let y = rect.position.y as i32;
    point.x >= x
        && point.y >= y
        && point.x < x + rect.size.width as i32
        && point.y < y + rect.size.height as i32
}

// ---------------------------------------------------------------------------
// GDI helpers

unsafe fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe fn create_font(height: i32, weight: u32) -> HFONT {
    unsafe {
        let face = wide("Microsoft YaHei UI");
        CreateFontW(
            -height,
            0,
            0,
            0,
            weight as i32,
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

unsafe fn fill(hdc: HDC, rect: RECT, color: COLORREF) {
    unsafe {
        let brush = CreateSolidBrush(color);
        FillRect(hdc, &rect, brush);
        DeleteObject(brush as _);
    }
}

unsafe fn circle(hdc: HDC, cx: i32, cy: i32, radius: i32, color: COLORREF) {
    unsafe {
        let brush = CreateSolidBrush(color);
        let old = SelectObject(hdc, brush as _);
        let pen = SelectObject(hdc, GetStockObject(NULL_PEN));
        Ellipse(
            hdc,
            cx - radius,
            cy - radius,
            cx + radius + 1,
            cy + radius + 1,
        );
        SelectObject(hdc, pen);
        SelectObject(hdc, old);
        DeleteObject(brush as _);
    }
}

unsafe fn rounded(hdc: HDC, rect: RECT, radius: i32, color: COLORREF) {
    unsafe {
        let brush = CreateSolidBrush(color);
        let old = SelectObject(hdc, brush as _);
        let pen = SelectObject(hdc, GetStockObject(NULL_PEN));
        RoundRect(
            hdc,
            rect.left,
            rect.top,
            rect.right,
            rect.bottom,
            radius * 2,
            radius * 2,
        );
        SelectObject(hdc, pen);
        SelectObject(hdc, old);
        DeleteObject(brush as _);
    }
}

unsafe fn text(hdc: HDC, font: HFONT, line: &str, rect: RECT, color: COLORREF, format: u32) {
    unsafe {
        if font.is_null() {
            return;
        }
        let old = SelectObject(hdc, font as _);
        SetTextColor(hdc, color);
        let mut buffer = wide(line);
        let mut rect = rect;
        DrawTextW(
            hdc,
            buffer.as_mut_ptr(),
            -1,
            &mut rect,
            DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS | format,
        );
        SelectObject(hdc, old);
    }
}

fn loword(value: LPARAM) -> i32 {
    (value as u32 & 0xffff) as i16 as i32
}

fn hiword(value: LPARAM) -> i32 {
    ((value as u32 >> 16) & 0xffff) as i16 as i32
}

/// `FRPC_TRAY_PANEL_PREVIEW=1` shows the panel at startup and keeps it open.
fn preview() -> bool {
    std::env::var_os("FRPC_TRAY_PANEL_PREVIEW").is_some()
}

fn dark_mode() -> bool {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;

    // `FRPC_TRAY_PANEL_DARK=1` forces the dark palette for eyeballing both.
    if std::env::var_os("FRPC_TRAY_PANEL_DARK").is_some() {
        return true;
    }

    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize")
        .and_then(|key| key.get_value::<u32, _>("AppsUseLightTheme"))
        .map(|light| light == 0)
        .unwrap_or(false)
}
