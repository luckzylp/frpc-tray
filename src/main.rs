// Hide the console window on Windows release builds only. On Unix there is no
// such subsystem attribute, so the whole cfg_attr must be gated too.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod autostart;
mod config;
#[cfg(windows)]
mod dialog;
mod frpc;
mod frpconf;
mod logger;
#[cfg(windows)]
mod panel;
mod platform;
mod stun;
mod tray;

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tao::event::Event;
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tray_icon::menu::MenuEvent;
use tray_icon::{MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use config::Settings;
use frpc::{FRP_VERSION, check_update, ensure_frpc, start_frpc, stop_frpc};
use platform::BINARY_NAME;
use tray::{
    AppState, ID_AUTOSTART, ID_CHECK_UPDATE, ID_CONFIG_PREFIX, ID_QUIT, ID_REDOWNLOAD, ID_START,
    ID_STOP, ID_STUN_ADD_NODE, ID_STUN_ADD_SOURCE, ID_STUN_EDIT_NODES, ID_STUN_EDIT_SOURCES,
    ID_STUN_OPEN_DIR, ID_STUN_PREFIX, ID_STUN_REFRESH, ID_STUN_RESTORE, SharedState,
};

/// What the user is being asked to type.
#[derive(Clone, Copy, Debug)]
enum PromptKind {
    /// A single `host:port` STUN node.
    Node,
    /// A source line: URL, local list file or address.
    Source,
}

fn main() {
    // Preview mode just shows the panel next to the tray icon at startup, which
    // makes it possible to iterate on the drawing without clicking through it.
    let preview = preview_mode();

    if !preview {
        let instance = match single_instance::SingleInstance::new(&single_instance_name()) {
            Ok(i) => i,
            Err(_) => return,
        };
        if !instance.is_single() {
            return;
        }
    }

    let mut settings = Settings::load();

    let current_ver = settings
        .frpc_version
        .clone()
        .unwrap_or_else(|| FRP_VERSION.to_string());
    if settings.frpc_version.is_none() {
        settings.frpc_version = Some(FRP_VERSION.to_string());
        settings.save();
    }

    logger::log(&format!("frpc-tray 启动，frp 版本 {}", current_ver));

    let configs = config::list_configs();
    let initial_current = settings
        .last_config
        .clone()
        .or_else(|| config::default_config(&configs));

    let state = Arc::new(Mutex::new(AppState::new(settings, None)));
    {
        let mut s = state.lock().unwrap();
        s.current_config = initial_current;
    }

    let (dl_tx, dl_rx) = std::sync::mpsc::channel::<Result<PathBuf, String>>();
    ensure_frpc_async(&dl_tx, &current_ver);

    silent_check_update_async(&state, &current_ver);

    // STUN: show the cached result immediately and only re-probe when the cache
    // is stale, so a usual start does not fire a few hundred UDP packets.
    let (stun_tx, stun_rx) = std::sync::mpsc::channel::<stun::StunEvent>();
    let (prompt_tx, prompt_rx) =
        std::sync::mpsc::channel::<(PromptKind, Result<Option<String>, String>)>();
    stun::ensure_sources_file();
    stun::ensure_servers_file();
    let should_probe_stun = match state.lock() {
        Ok(mut s) => s.stun.restore_from_cache(),
        Err(_) => false,
    };
    if should_probe_stun {
        begin_stun_refresh(&state, &stun_tx);
    }

    #[allow(unused_mut)]
    let mut event_loop = EventLoopBuilder::<String>::with_user_event().build();
    // Panel clicks arrive as user events, so the loop reacts immediately instead
    // of waiting for the next poll tick.
    let proxy = event_loop.create_proxy();
    // A tray-only app should not occupy a Dock icon / menu bar on macOS.
    #[cfg(target_os = "macos")]
    {
        use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
        event_loop.set_activation_policy(ActivationPolicy::Accessory);
    }

    let icon = {
        let s = state.lock().unwrap();
        tray::icon_for_state(&s)
    };

    let mut builder = TrayIconBuilder::new()
        .with_tooltip("frpc-tray")
        .with_icon(icon);
    if native_menu() {
        let s = state.lock().unwrap();
        builder = builder.with_menu(Box::new(tray::build_menu(&s)));
    }
    let tray = builder.build().expect("failed to create tray icon");

    let ui = Ui {
        tray,
        native_menu: native_menu(),
        icon_kind: Cell::new(icon_kind(&state.lock().unwrap())),
        #[cfg(windows)]
        reopen_pending: Cell::new(false),
        #[cfg(windows)]
        panel: panel::Panel::new(proxy),
    };

    #[cfg(windows)]
    if preview {
        let anchor = ui.tray.rect();
        if let Ok(s) = state.lock() {
            ui.panel.open(&s, anchor);
        }
    }

    let state_clone = state.clone();

    event_loop.run(move |event, _target, control_flow| {
        *control_flow = ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(200));

        #[cfg(windows)]
        if let Event::UserEvent(id) = &event {
            on_panel_command(id, &ui, &state_clone, control_flow, &stun_tx, &prompt_tx);
        }
        #[cfg(not(windows))]
        let _ = &event;

        while let Ok(tray_event) = TrayIconEvent::receiver().try_recv() {
            #[cfg(windows)]
            if !ui.native_menu
                && matches!(
                    tray_event,
                    TrayIconEvent::Click {
                        button_state: MouseButtonState::Up,
                        ..
                    }
                )
            {
                let anchor = ui.tray.rect();
                if let Ok(s) = state_clone.lock() {
                    ui.panel.toggle(&s, anchor);
                }
            }
            #[cfg(not(windows))]
            let _ = tray_event;
        }

        if let Some(status) = reap_exited_frpc(&state_clone) {
            logger::log(&format!("frpc 已退出 ({})，详见 frpc.log", status));
            if let Ok(mut s) = state_clone.lock() {
                s.set_notice(format!("frpc 已退出 ({})", status));
            }
            ui.refresh(&state_clone);
        }

        if let Ok(result) = dl_rx.try_recv() {
            match result {
                Ok(path) => {
                    logger::log(&format!("{} 就绪: {}", BINARY_NAME, path.display()));
                    if let Ok(mut s) = state_clone.lock() {
                        s.frpc_path = Some(path);
                    }
                    ui.refresh(&state_clone);
                }
                Err(e) => {
                    logger::log(&format!("获取 {} 失败: {}", BINARY_NAME, e));
                    if let Ok(mut s) = state_clone.lock() {
                        s.set_notice(format!("获取 {} 失败: {}", BINARY_NAME, e));
                    }
                    ui.refresh(&state_clone);
                }
            }
        }

        // Drain everything that piled up and refresh the UI once: a probe
        // reports progress for every server, so refreshing per event made the
        // panel repaint hundreds of times during a single run.
        let mut stun_changed = false;
        while let Ok(event) = stun_rx.try_recv() {
            let mut changed = true;
            match event {
                stun::StunEvent::Done { results, notes } => {
                    if let Ok(mut s) = state_clone.lock() {
                        s.stun.apply(results, notes);
                    }
                }
                stun::StunEvent::Single(result) => {
                    if let Ok(mut s) = state_clone.lock() {
                        s.stun.upsert(result);
                    }
                }
                stun::StunEvent::Progress { done, total } => {
                    if let Ok(mut s) = state_clone.lock() {
                        s.stun.progress = Some((done, total));
                    }
                }
                stun::StunEvent::Started => changed = false,
            }
            stun_changed |= changed;
        }
        if stun_changed {
            ui.refresh(&state_clone);
        }

        while let Ok((kind, result)) = prompt_rx.try_recv() {
            match result {
                Ok(Some(value)) => {
                    handle_prompt_value(&state_clone, kind, &value, &stun_tx);
                    ui.refresh(&state_clone);
                }
                Ok(None) => logger::log("已取消输入"),
                Err(e) => logger::log(&format!("{}；可直接编辑 {}", e, stun::stun_dir().display())),
            }
            #[cfg(windows)]
            ui.reopen_after_prompt(&state_clone);
        }

        let mut reopen_menu = false;
        while let Ok(menu_event) = MenuEvent::receiver().try_recv() {
            let id = menu_event.id.0.clone();
            if handle_menu_event(&id, &state_clone, &ui, control_flow, &stun_tx, &prompt_tx) {
                reopen_menu = true;
            }
        }

        // A native popup menu closes on every click, so the rebuilt menu is
        // popped up again for the quick choices inside a submenu. Done outside
        // the receive loop so consecutive clicks iterate in the event loop
        // rather than recurse into nested popups.
        if reopen_menu && ui.native_menu {
            ui.tray.show_menu();
        }

        // Safety net for a panel that never got the foreground: close it as soon
        // as a click lands outside of it.
        #[cfg(windows)]
        ui.panel.sync();
    });
}

/// `true` when the native popup menu should be used instead of the panel.
/// Only the panel container honours live updates, so the native menu stays as a
/// fallback via `FRPC_TRAY_NATIVE_MENU=1`.
fn native_menu() -> bool {
    #[cfg(windows)]
    {
        std::env::var_os("FRPC_TRAY_NATIVE_MENU").is_some()
    }
    #[cfg(not(windows))]
    {
        true
    }
}

fn preview_mode() -> bool {
    #[cfg(windows)]
    {
        std::env::var_os("FRPC_TRAY_PANEL_PREVIEW").is_some()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// The tray icon plus whatever container currently draws the menu.
struct Ui {
    tray: TrayIcon,
    native_menu: bool,
    /// Kind of the icon currently shown, so a refresh only touches the tray
    /// icon when the running state really changed (probe progress fires many
    /// refreshes per second).
    icon_kind: Cell<u8>,
    /// The panel was hidden for an input dialog and should come back once the
    /// answer is in, so the user does not have to click the tray icon again.
    #[cfg(windows)]
    reopen_pending: Cell<bool>,
    #[cfg(windows)]
    panel: panel::Panel,
}

impl Ui {
    /// Bring the panel back after the input dialog it was hidden for.
    #[cfg(windows)]
    fn reopen_after_prompt(&self, state: &SharedState) {
        if !self.reopen_pending.replace(false) {
            return;
        }
        if let Ok(s) = state.lock() {
            self.panel.open(&s, self.tray.rect());
        }
    }

    /// Refresh the tray icon and the menu/panel content.
    fn refresh(&self, state: &SharedState) {
        let (kind, menu) = {
            let s = state.lock().unwrap();
            let menu = if self.native_menu {
                Some(tray::build_menu(&s))
            } else {
                None
            };
            (icon_kind(&s), menu)
        };
        if let Some(menu) = menu {
            self.tray.set_menu(Some(Box::new(menu)));
        }
        if kind != self.icon_kind.get() {
            if let Ok(s) = state.lock() {
                let _ = self.tray.set_icon(Some(tray::icon_for_state(&s)));
            }
            self.icon_kind.set(kind);
        }
        #[cfg(windows)]
        if !self.native_menu
            && let Ok(s) = state.lock()
        {
            self.panel.update(&s);
        }
    }
}

/// 0 = 未下载, 1 = 空闲, 2 = 运行中; mirrors `tray::icon_for_state`.
fn icon_kind(state: &AppState) -> u8 {
    if state.is_running() {
        2
    } else if state.frpc_path.is_some() {
        1
    } else {
        0
    }
}

/// Handle a click inside the panel: close it first when the command needs a
/// window of its own (input dialog, editor, file explorer), then dispatch it
/// through the same handler the native menu uses.
#[cfg(windows)]
fn on_panel_command(
    id: &str,
    ui: &Ui,
    state: &SharedState,
    control_flow: &mut ControlFlow,
    stun_tx: &Sender<stun::StunEvent>,
    prompt_tx: &Sender<(PromptKind, Result<Option<String>, String>)>,
) {
    if id == panel::ID_TOOLS {
        ui.panel.toggle_tools();
    } else {
        if closes_panel(id) {
            ui.panel.hide();
            if id == ID_STUN_ADD_NODE || id == ID_STUN_ADD_SOURCE {
                ui.reopen_pending.set(true);
            }
        }
        handle_menu_event(id, state, ui, control_flow, stun_tx, prompt_tx);
    }
    ui.refresh(state);
}

/// Commands that open another window or app; the panel must be out of the way.
#[cfg(windows)]
fn closes_panel(id: &str) -> bool {
    matches!(
        id,
        ID_STUN_ADD_NODE
            | ID_STUN_ADD_SOURCE
            | ID_STUN_EDIT_NODES
            | ID_STUN_EDIT_SOURCES
            | ID_STUN_OPEN_DIR
            | ID_QUIT
    )
}

/// `single-instance` uses a named mutex on Windows, an abstract socket on
/// Linux, but a **file path** on macOS (it flock()s that file). Using the same
/// bare name everywhere would create a stray file in the working directory on
/// macOS and break when the CWD is read-only.
fn single_instance_name() -> String {
    #[cfg(target_os = "macos")]
    {
        return config::base_dir()
            .join("frpc-tray.lock")
            .to_string_lossy()
            .into_owned();
    }
    #[cfg(not(target_os = "macos"))]
    {
        "frpc-tray-single-instance".to_string()
    }
}

/// Dispatch one menu click. Returns `true` when the menu should be popped up
/// again right after the action: the click only changed local state and the
/// user very likely wants the (already rebuilt) menu to try the next option.
fn handle_menu_event(
    id: &str,
    state: &SharedState,
    ui: &Ui,
    control_flow: &mut ControlFlow,
    stun_tx: &Sender<stun::StunEvent>,
    prompt_tx: &Sender<(PromptKind, Result<Option<String>, String>)>,
) -> bool {
    if id == ID_START {
        start_command(state);
        ui.refresh(state);
        false
    } else if id == ID_STOP {
        stop_command(state);
        ui.refresh(state);
        false
    } else if id == ID_AUTOSTART {
        let now = autostart::is_autostart();
        autostart::set_autostart(!now);
        logger::log(&format!("自动启动已{}", if !now { "开启" } else { "关闭" }));
        ui.refresh(state);
        false
    } else if id == ID_CHECK_UPDATE {
        check_update_command(state);
        false
    } else if id == ID_REDOWNLOAD {
        redownload_command(state);
        false
    } else if id == ID_STUN_REFRESH {
        begin_stun_refresh(state, stun_tx);
        ui.refresh(state);
        true
    } else if id == ID_STUN_RESTORE {
        restore_stun_default(state);
        ui.refresh(state);
        true
    } else if id == ID_STUN_ADD_NODE {
        ask_for_stun_entry(PromptKind::Node, prompt_tx);
        false
    } else if id == ID_STUN_ADD_SOURCE {
        ask_for_stun_entry(PromptKind::Source, prompt_tx);
        false
    } else if id == ID_STUN_EDIT_NODES {
        open_stun_file(&stun::custom_servers_path());
        false
    } else if id == ID_STUN_EDIT_SOURCES {
        open_stun_file(&stun::sources_path());
        false
    } else if id == ID_STUN_OPEN_DIR {
        open_stun_file(&stun::stun_dir());
        false
    } else if id == ID_QUIT {
        quit_command(state, control_flow);
        false
    } else if let Some(name) = id.strip_prefix(ID_CONFIG_PREFIX) {
        switch_config(state, name.to_string());
        ui.refresh(state);
        true
    } else if let Some(addr) = id.strip_prefix(ID_STUN_PREFIX) {
        apply_stun_server(state, addr);
        ui.refresh(state);
        true
    } else {
        false
    }
}

fn reap_exited_frpc(state: &SharedState) -> Option<std::process::ExitStatus> {
    let mut s = state.lock().ok()?;
    let status = match s.child.as_mut() {
        Some(child) => match child.try_wait() {
            Ok(Some(status)) => Some(status),
            Ok(None) => None,
            Err(e) => {
                logger::log(&format!("读取 frpc 进程状态失败: {}", e));
                None
            }
        },
        None => None,
    };
    let status = status?;
    s.child = None;
    Some(status)
}

fn start_command(state: &SharedState) {
    let mut s = state.lock().unwrap();
    if s.is_running() {
        logger::log("frpc 已在运行中");
        return;
    }
    let notice = |s: &mut AppState, message: String| {
        logger::log(&message);
        s.set_notice(message);
    };
    let exe = match &s.frpc_path {
        Some(p) => p.clone(),
        None => {
            notice(&mut s, format!("{} 不可用，请先重新下载", BINARY_NAME));
            return;
        }
    };
    let Some(config_name) = s.resolved_config() else {
        notice(&mut s, "没有可用的配置文件".to_string());
        return;
    };
    let config_path = config::configs_dir().join(&config_name);
    if !config_path.exists() {
        notice(&mut s, format!("配置文件不存在: {}", config_path.display()));
        return;
    }
    // Older builds could leave two active `natHoleStunServer` lines behind,
    // which makes frpc refuse to start. Collapse them before handing the file
    // over, so a stale duplicate never blocks the client again.
    match frpconf::repair_stun_duplicates(&config_path) {
        Ok(0) => {}
        Ok(n) => logger::log(&format!(
            "{} 中有 {} 处重复的 STUN 项，已注释多余行",
            config_name, n
        )),
        Err(e) => logger::log(&format!("检查 STUN 配置失败: {}", e)),
    }
    match start_frpc(&exe, &config_path) {
        Ok(child) => {
            s.child = Some(child);
            notice(&mut s, format!("frpc 已启动（{}）", config_name));
        }
        Err(e) => {
            notice(&mut s, e);
        }
    }
}

fn stop_command(state: &SharedState) {
    let mut s = state.lock().unwrap();
    if let Some(mut child) = s.child.take() {
        stop_frpc(&mut child);
        logger::log("frpc 已停止");
        s.set_notice("frpc 已停止");
    } else {
        logger::log("frpc 未在运行");
    }
}

fn restart_if_running(state: &SharedState) {
    if state.lock().map(|s| s.is_running()).unwrap_or(false) {
        logger::log("配置已变更，重启 frpc...");
        stop_command(state);
        start_command(state);
    }
}

fn switch_config(state: &SharedState, name: String) {
    {
        let mut s = state.lock().unwrap();
        s.current_config = Some(name.clone());
        s.settings.last_config = Some(name.clone());
        s.settings.save();
    }

    logger::log(&format!("切换配置: {}", name));
    restart_if_running(state);
}

/// Probe every configured source on a worker thread; the result arrives through
/// the channel polled by the event loop.
fn begin_stun_refresh(state: &SharedState, stun_tx: &std::sync::mpsc::Sender<stun::StunEvent>) {
    {
        let Ok(mut s) = state.lock() else {
            return;
        };
        if s.stun.probing {
            return;
        }
        s.stun.probing = true;
        s.stun.progress = None;
        s.stun.notes.clear();
    }
    logger::log("STUN: 正在获取服务器列表并测速...");
    stun::refresh(stun_tx.clone());
}

/// Write the picked server into the active config file and apply it.
fn apply_stun_server(state: &SharedState, addr: &str) {
    let config_name = match state.lock() {
        Ok(s) => s.resolved_config(),
        Err(_) => return,
    };
    let Some(name) = config_name else {
        logger::log("没有可用的配置文件，无法写入 STUN 设置");
        if let Ok(mut s) = state.lock() {
            s.set_notice("没有可用的配置文件");
        }
        return;
    };
    let path = config::configs_dir().join(&name);
    if frpconf::read_stun_server(&path).as_deref() == Some(addr) {
        logger::log(&format!("{} 已在使用 {}", name, addr));
        if let Ok(mut s) = state.lock() {
            s.set_notice(format!("{} 已在使用 {}", name, addr));
        }
        return;
    }
    match frpconf::set_stun_server(&path, addr) {
        Ok(replaced) => {
            let message = format!(
                "STUN 服务器{}：{} → {}",
                if replaced { "已更新" } else { "已写入" },
                name,
                addr
            );
            logger::log(&message);
            if let Ok(mut s) = state.lock() {
                s.set_notice(message);
            }
        }
        Err(e) => {
            logger::log(&format!("写入 STUN 设置失败: {}", e));
            if let Ok(mut s) = state.lock() {
                s.set_notice(format!("写入 STUN 设置失败: {}", e));
            }
            return;
        }
    }
    restart_if_running(state);
}

/// Comment the entry out so frp uses its built-in default again.
fn restore_stun_default(state: &SharedState) {
    let config_name = match state.lock() {
        Ok(s) => s.resolved_config(),
        Err(_) => return,
    };
    let Some(name) = config_name else {
        logger::log("没有可用的配置文件");
        if let Ok(mut s) = state.lock() {
            s.set_notice("没有可用的配置文件");
        }
        return;
    };
    let path = config::configs_dir().join(&name);
    match frpconf::clear_stun_server(&path) {
        Ok(true) => {
            let message = format!("已注释 {} 中的 STUN 项，frp 将使用默认服务器", name);
            logger::log(&message);
            if let Ok(mut s) = state.lock() {
                s.set_notice(message);
            }
            restart_if_running(state);
        }
        Ok(false) => {
            logger::log(&format!("{} 中没有生效的 STUN 项", name));
            if let Ok(mut s) = state.lock() {
                s.set_notice(format!("{} 中没有生效的 STUN 项", name));
            }
        }
        Err(e) => {
            logger::log(&format!("恢复默认 STUN 失败: {}", e));
            if let Ok(mut s) = state.lock() {
                s.set_notice(format!("恢复默认 STUN 失败: {}", e));
            }
        }
    }
}

fn open_stun_file(path: &std::path::Path) {
    match platform::open_path(path) {
        Ok(()) => logger::log(&format!("已打开 {}", path.display())),
        Err(e) => logger::log(&format!("打开 {} 失败: {}", path.display(), e)),
    }
}

/// Show the native text prompt on a worker thread; the answer comes back
/// through the channel so the tray event loop is never blocked.
fn ask_for_stun_entry(
    kind: PromptKind,
    prompt_tx: &std::sync::mpsc::Sender<(PromptKind, Result<Option<String>, String>)>,
) {
    let tx = prompt_tx.clone();
    thread::spawn(move || {
        let (title, message, default) = match kind {
            PromptKind::Node => (
                "添加自定义 STUN 节点",
                "输入 STUN 服务器地址，格式 host:port（只填域名则默认 3478 端口）",
                "stun.example.com:3478",
            ),
            PromptKind::Source => (
                "添加自定义 STUN 源",
                "输入远程列表 URL、本地列表文件路径，或一个 host:port",
                "https://",
            ),
        };
        let result = platform::prompt_text(title, message, default);
        let _ = tx.send((kind, result));
    });
}

fn handle_prompt_value(
    state: &SharedState,
    kind: PromptKind,
    value: &str,
    stun_tx: &std::sync::mpsc::Sender<stun::StunEvent>,
) {
    match kind {
        PromptKind::Node => match stun::add_custom_server(value) {
            Ok(Some(addr)) => {
                logger::log(&format!("已添加自定义 STUN 节点: {}", addr));
                stun::probe_custom_async(addr, stun_tx.clone());
            }
            Ok(None) => logger::log(&format!("节点已存在: {}", value.trim())),
            Err(e) => logger::log(&format!("添加节点失败: {}", e)),
        },
        PromptKind::Source => match stun::add_custom_source(value) {
            Ok(true) => {
                logger::log(&format!("已添加 STUN 源: {}", value.trim()));
                begin_stun_refresh(state, stun_tx);
            }
            Ok(false) => logger::log(&format!("源已存在: {}", value.trim())),
            Err(e) => logger::log(&format!("添加源失败: {}", e)),
        },
    }
}

fn check_update_command(state: &SharedState) {
    logger::log("正在检查更新...");
    let state = state.clone();
    thread::spawn(move || {
        let current_ver = {
            let s = state.lock().unwrap();
            s.settings
                .frpc_version
                .clone()
                .unwrap_or_else(|| FRP_VERSION.to_string())
        };

        match check_update(&current_ver) {
            Ok(Some(new_ver)) => {
                logger::log(&format!("发现新版本 v{}，开始更新...", new_ver));
                if let Err(e) = do_update(&new_ver, &state) {
                    logger::log(&format!("更新失败: {}", e));
                }
            }
            Ok(None) => {
                logger::log(&format!("已是最新版本 (v{})", current_ver));
            }
            Err(e) => {
                logger::log(&format!("检查更新失败: {}", e));
            }
        }
    });
}

fn do_update(new_ver: &str, state: &SharedState) -> Result<(), String> {
    let was_running = state.lock().unwrap().is_running();

    if was_running {
        logger::log("更新前停止 frpc...");
        let mut s = state.lock().unwrap();
        if let Some(mut child) = s.child.take() {
            stop_frpc(&mut child);
        }
        drop(s);
    }

    let exe_path = frpc::frpc_exe_path();
    let new_path = config::frpc_dir().join(format!("{}.new", BINARY_NAME));
    let bak_path = config::frpc_dir().join(format!("{}.bak", BINARY_NAME));
    let archive_path = config::frpc_dir().join(format!("frp_update.{}", platform::ARCHIVE_EXT));

    let url = platform::download_url(new_ver)?;
    logger::log(&format!("下载 v{}", new_ver));
    frpc::download_internal(&url, &archive_path)?;

    frpc::extract_frpc(&archive_path, &new_path, new_ver)?;
    let _ = std::fs::remove_file(&archive_path);

    if !new_path.exists() {
        return Err(format!("解压后未找到 {}", BINARY_NAME));
    }

    let _ = std::fs::remove_file(&bak_path);
    if exe_path.exists() {
        let _ = std::fs::rename(&exe_path, &bak_path);
    }
    if std::fs::rename(&new_path, &exe_path).is_err() {
        if bak_path.exists() {
            let _ = std::fs::rename(&bak_path, &exe_path);
        }
        return Err(format!("替换 {} 失败", BINARY_NAME));
    }
    let _ = std::fs::remove_file(&bak_path);

    {
        let mut s = state.lock().unwrap();
        s.settings.frpc_version = Some(new_ver.to_string());
        s.settings.save();
        s.frpc_path = Some(exe_path.clone());
    }

    logger::log(&format!("已更新到 v{}", new_ver));

    if was_running {
        logger::log("更新后重启 frpc...");
        start_command(state);
    }

    Ok(())
}

fn redownload_command(state: &SharedState) {
    logger::log("开始重新下载 frpc...");
    let exe_path = frpc::frpc_exe_path();
    let _ = std::fs::remove_file(&exe_path);
    let state = state.clone();
    let ver = {
        let s = state.lock().unwrap();
        s.settings
            .frpc_version
            .clone()
            .unwrap_or_else(|| FRP_VERSION.to_string())
    };
    thread::spawn(move || match ensure_frpc(&ver) {
        Ok(p) => {
            logger::log(&format!("frpc 下载完成: {}", p.display()));
            if let Ok(mut s) = state.lock() {
                s.frpc_path = Some(p);
            }
        }
        Err(e) => {
            logger::log(&format!("下载失败: {}", e));
        }
    });
}

fn quit_command(state: &SharedState, _control_flow: &mut ControlFlow) {
    let mut s = state.lock().unwrap();
    if let Some(mut child) = s.child.take() {
        stop_frpc(&mut child);
    }
    s.settings.save();
    drop(s);
    logger::log("frpc-tray 退出");
    std::process::exit(0);
}

fn ensure_frpc_async(tx: &std::sync::mpsc::Sender<Result<PathBuf, String>>, version: &str) {
    let tx = tx.clone();
    let version = version.to_string();
    thread::spawn(move || match ensure_frpc(&version) {
        Ok(p) => {
            logger::log(&format!("{} 就绪: {}", BINARY_NAME, p.display()));
            let _ = tx.send(Ok(p));
        }
        Err(e) => {
            logger::log(&format!("获取 {} 失败: {}", BINARY_NAME, e));
            let _ = tx.send(Err(e));
        }
    });
}

fn silent_check_update_async(_state: &SharedState, current_ver: &str) {
    let current_ver = current_ver.to_string();
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(3));
        match check_update(&current_ver) {
            Ok(Some(new_ver)) => {
                logger::log(&format!(
                    "发现新版本 v{}，可在菜单中点击「检查更新」进行升级",
                    new_ver
                ));
            }
            Ok(None) => {
                // silent, no log
            }
            Err(e) => {
                logger::log(&format!("静默检查更新失败: {}", e));
            }
        }
    });
}
