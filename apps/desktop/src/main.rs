//! Glyphium desktop: one window with tabs and splits, each pane a shell on a PTY.
//!
//! Parsing and presenting are separate: output is fed to the terminal as it arrives, in bounded
//! batches, and the screen is drawn at most once per display refresh and only if something
//! changed. Panes in hidden tabs keep parsing but draw nothing.

mod assist;
mod assist_engine;
mod assist_model;
mod chrome;
mod config;
mod layout;
#[cfg(target_os = "macos")]
mod menu;
mod nextcmd;
mod queue;
mod script;
mod settings;
mod shell_integration;
mod themes;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use glyphium_session_host::{Dimensions, Profile, Session, SessionEvent};
use glyphium_terminal_core::input::{KeyAction, KeyInput, MouseAction, MouseButton, MouseInput, key_from_code, mods};
use glyphium_terminal_core::search::FindState;
use glyphium_terminal_core::{CursorStyle, Frame, Rgb, Terminal, attrs};
use glyphium_terminal_render::{FontConfig, PaneRect, PaneView, Renderer};
use layout::{Direction, Node, PaneId, Rect};
use queue::CommandQueue;
use script::Step;
use themes::Themes;
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Ime, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey, PhysicalKey};
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;
use winit::window::{Window, WindowId};

/// Output parsed per pane before giving other events a turn.
const DRAIN_BUDGET: usize = 2 * 1024 * 1024;
const BLINK: Duration = Duration::from_millis(530);
const DOUBLE_CLICK: Duration = Duration::from_millis(400);
/// How long a short notice, such as the theme name, stays in the top bar.
const NOTICE: Duration = Duration::from_millis(1500);
/// Search time per drawn frame, so a huge scrollback never holds up typing.
const FIND_BUDGET: Duration = Duration::from_millis(8);
/// Mixed into the background of matches other than the current one.
const MATCH: Rgb = Rgb { r: 245, g: 184, b: 46 };

struct Pane {
    term: Terminal,
    frame: Frame,
    view: PaneView,
    session: Session,
    events: Receiver<SessionEvent>,
    rect: Rect,
    cols: u16,
    rows: u16,
    exited: bool,
    /// Wheel movement not yet worth a whole row.
    scroll_accum: f32,
    /// Commands to type once the shell is back at its prompt.
    queue: CommandQueue,
    /// Finds the shell's "command not found" reports in the output.
    line: nextcmd::Line,
    osc: assist::OscScanner,
}

/// What a key or click does in the Settings panel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SettingsInput {
    Up,
    Down,
    Left,
    Right,
    Select(usize),
    /// Select a row and step it: the ◀ and ▶ buttons.
    Step(usize, i32),
    Done,
    Cancel,
}

/// What a key press does in the queue prompt.
#[derive(Debug, Clone, PartialEq)]
pub enum PromptInput {
    Text(String),
    Paste(String),
    Backspace,
    Enter,
    Escape,
    ClearQueue,
}

/// The find bar, for the pane it was opened in.
struct Find {
    pane: PaneId,
    text: String,
    state: FindState,
}

/// What a key press does in the find bar.
#[derive(Debug, Clone, PartialEq)]
pub enum FindInput {
    Text(String),
    Backspace,
    Older,
    Newer,
    Close,
}

/// The "Queue next:" line in the top bar, for the pane it was opened in. With `ask` set it is
/// the assistant instead: `text` is the request, then the command to confirm.
struct Prompt {
    pane: PaneId,
    text: String,
    ask: Option<Ask>,
}

impl Prompt {
    fn queue(pane: PaneId) -> Self {
        Self { pane, text: String::new(), ask: None }
    }
}

/// The assistant's step. `id` matches answers to the question they belong to.
struct Ask {
    step: AskStep,
    id: u64,
}

#[derive(Debug, Clone, PartialEq)]
enum AskStep {
    Typing,
    Thinking,
    /// `text` is a command to run; the note says where it came from or what it does.
    Confirm(String),
    /// The model is needed but not downloaded; the request waits here.
    Offer(String),
    Downloading(f32, String),
    Message(String),
}

struct Tab {
    root: Node,
    focused: PaneId,
}


struct Gpu {
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    device: wgpu::Device,
    renderer: Renderer,
    lost: Arc<AtomicBool>,
}

struct Drag {
    pane: PaneId,
    start: (u16, u16),
    moved: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Action {
    NewTab,
    ClosePane,
    NextTab,
    PrevTab,
    SelectTab(usize),
    SplitRight,
    SplitDown,
    Focus(Direction),
    Copy,
    Paste,
    Find,
    FindOlder,
    FindNewer,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    PageUp,
    PageDown,
    QueueCommand,
    ClearQueue,
    NextTheme,
    Settings,
    OpenConfig,
    OpenThemes,
    ReloadConfig,
    Ask,
    Cheatsheet,
    Quit,
}

/// Wakes the event loop: shell output or GPU loss, or a menu item chosen.
#[derive(Debug)]
pub enum UserEvent {
    Wake,
    Menu(String),
    Assist(assist_model::Event),
    Ghost(PaneId, u64, String),
}

/// Menu item ids (`action:ID`) and what they do. Scripts send the same ids.
const MENU_ACTIONS: &[(&str, Action)] = &[
    ("settings", Action::Settings),
    ("open-config", Action::OpenConfig),
    ("open-themes", Action::OpenThemes),
    ("reload-config", Action::ReloadConfig),
    ("quit", Action::Quit),
    ("new-tab", Action::NewTab),
    ("split-right", Action::SplitRight),
    ("split-down", Action::SplitDown),
    ("queue", Action::QueueCommand),
    ("ask", Action::Ask),
    ("cheatsheet", Action::Cheatsheet),
    ("clear-queue", Action::ClearQueue),
    ("close", Action::ClosePane),
    ("copy", Action::Copy),
    ("paste", Action::Paste),
    ("find", Action::Find),
    ("find-older", Action::FindOlder),
    ("find-newer", Action::FindNewer),
    ("next-theme", Action::NextTheme),
    ("zoom-in", Action::ZoomIn),
    ("zoom-out", Action::ZoomOut),
    ("zoom-reset", Action::ZoomReset),
    ("prev-tab", Action::PrevTab),
    ("next-tab", Action::NextTab),
];

/// A menu shortcut and the same key reaching the window within this time are one press.
const SAME_PRESS: Duration = Duration::from_millis(150);

struct App {
    proxy: EventLoopProxy<UserEvent>,
    wake_pending: Arc<AtomicBool>,
    window: Option<Arc<Window>>,
    gpu: Option<Gpu>,
    instance: Option<wgpu::Instance>,
    panes: HashMap<PaneId, Pane>,
    tabs: Vec<Tab>,
    active: usize,
    next_id: u64,
    /// Window chrome drawn over the panes: title bar, tabs, queue popover, toasts.
    overlay: Option<PaneView>,
    /// Click targets of the chrome as last drawn.
    chrome: chrome::Chrome,
    hover: Option<chrome::Hit>,
    /// The last press on empty title bar, for double-click to zoom.
    last_bar_click: Option<Instant>,
    /// Padding around each pane's text, in pixels.
    pad_px: u32,
    /// The surface can show the desktop through it.
    translucent: bool,
    banner: Option<String>,
    pending_paste: Option<String>,
    /// Panes waiting for a yes before they close.
    pending_close: Option<Vec<PaneId>>,
    find: Option<Find>,
    prompt: Option<Prompt>,
    notice: Option<(String, Instant)>,
    /// Height of the title bar the panes were laid out below, in pixels.
    bar_px: u32,
    /// The session program is a shell whose prompt the queue can detect.
    queue_supported: bool,
    next_queue_poll: Instant,
    config: config::Config,
    config_path: Option<PathBuf>,
    /// Newest modification time of the config file and theme folder at the last load.
    config_stamp: Option<SystemTime>,
    themes: Themes,
    /// The chosen theme: `auto`, `default`, a name or a path.
    theme: String,
    /// The window's appearance, for `auto`; `None` until the window reports it.
    dark_appearance: Option<bool>,
    /// Window background opacity from the theme or config.
    opacity: f32,
    #[cfg(target_os = "macos")]
    menu: Option<menu::AppMenu>,
    settings: Option<settings::Settings>,
    /// The last action from the menu and from a key, so one press never runs twice.
    last_menu: Option<(Action, Instant)>,
    last_key: Option<(Action, Instant)>,
    mods: ModifiersState,
    focused_window: bool,
    /// Window focus changes so far; each one redraws, which idle checks allow for.
    focus_changes: u64,
    blink_on: bool,
    next_blink: Instant,
    layout_dirty: bool,
    force_redraw: bool,
    font_px: f32,
    mouse_px: (f32, f32),
    pressed: u32,
    drag: Option<Drag>,
    /// When and where the last click was, and how many quick clicks led up to it.
    last_click: Option<(Instant, PaneId, (u16, u16), u8)>,
    preedit: String,
    clipboard: Option<arboard::Clipboard>,
    profile: Profile,
    title: String,
    script: Vec<Step>,
    script_at: Instant,
    report: Option<script::Report>,
    exit_code: i32,
    nextcmd: Option<std::sync::mpsc::Sender<nextcmd::Job>>,
    assistant: assist_model::Assistant,
    /// Numbers questions to the model, so a late answer to a closed popover is dropped.
    ask_seq: u64,
    system: assist::System,
    /// Where the shell hook files were written, if they could be.
    shell_dir: Option<PathBuf>,
    cheatsheet: bool,
}

fn pixel_rect(r: Rect) -> PaneRect {
    PaneRect { x: r.x, y: r.y, width: r.w, height: r.h }
}

impl App {
    fn new(proxy: EventLoopProxy<UserEvent>, profile: Profile, config_path: Option<PathBuf>, script: Vec<Step>) -> Self {
        let queue_supported = profile.command.as_deref().is_none_or(queue::is_shell);
        let (themes, mut warnings) = Themes::load(themes_dir(config_path.as_deref()).as_deref());
        let (config, w) = config::load(config_path.as_deref(), &|n| themes.exists(n));
        warnings.extend(w);
        for w in &warnings {
            eprintln!("glyphium: {w}");
        }
        let config_stamp = config_stamp(config_path.as_deref());
        let mut assistant = {
            let proxy = std::sync::Mutex::new(proxy.clone());
            assist_model::Assistant::new(move |e| {
                let _ = proxy.lock().map(|p| p.send_event(UserEvent::Assist(e)));
            })
        };
        assistant.set_engine(config.assist_engine, &config.assist_engine_model);
        let shell_dir = config::dir().and_then(|d| shell_integration::install(&d.join("shell")));
        let nextcmd = assist_model::models_dir().filter(|_| config.nextcmd).and_then(|dir| {
            let proxy = proxy.clone();
            nextcmd::start(dir.join("nextcmd.gguf"), move |id, seq, text| {
                let _ = proxy.send_event(UserEvent::Ghost(id, seq, text));
            })
        });
        Self {
            nextcmd,
            assistant,
            ask_seq: 0,
            system: assist::System::detect(),
            shell_dir,
            cheatsheet: false,
            proxy,
            wake_pending: Arc::new(AtomicBool::new(false)),
            window: None,
            gpu: None,
            instance: None,
            panes: HashMap::new(),
            tabs: vec![],
            active: 0,
            next_id: 1,
            overlay: None,
            chrome: chrome::Chrome { shapes: vec![], hits: vec![] },
            hover: None,
            last_bar_click: None,
            pad_px: 0,
            translucent: false,
            banner: None,
            pending_paste: None,
            pending_close: None,
            find: None,
            prompt: None,
            bar_px: 0,
            queue_supported,
            next_queue_poll: Instant::now(),
            theme: config.theme.clone(),
            notice: warnings.first().map(|w| (w.clone(), Instant::now() + NOTICE * 3)),
            config,
            config_path,
            config_stamp,
            themes,
            dark_appearance: None,
            opacity: 1.0,
            #[cfg(target_os = "macos")]
            menu: None,
            settings: None,
            last_menu: None,
            last_key: None,
            mods: ModifiersState::empty(),
            focused_window: true,
            focus_changes: 0,
            blink_on: true,
            next_blink: Instant::now() + BLINK,
            layout_dirty: true,
            force_redraw: true,
            font_px: 0.0,
            mouse_px: (0.0, 0.0),
            pressed: 0,
            drag: None,
            last_click: None,
            preedit: String::new(),
            clipboard: arboard::Clipboard::new().ok(),
            profile,
            title: String::new(),
            script,
            script_at: Instant::now(),
            report: None,
            exit_code: 0,
        }
    }

    fn window(&self) -> &Arc<Window> {
        self.window.as_ref().expect("window exists after resumed")
    }

    fn request_redraw(&self) {
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    fn create_gpu(&mut self) {
        let window = self.window().clone();
        let instance = self.instance.get_or_insert_with(|| wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()));
        let surface = instance.create_surface(window.clone()).expect("create surface");
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            compatible_surface: Some(&surface),
            ..Default::default()
        }))
        .expect("no GPU adapter that can draw to this window");
        let (device, queue) = pollster::block_on(adapter.request_device(&Default::default())).expect("GPU device");
        let lost = Arc::new(AtomicBool::new(false));
        {
            let lost = lost.clone();
            let proxy = self.proxy.clone();
            device.set_device_lost_callback(move |_, _| {
                lost.store(true, Ordering::SeqCst);
                let _ = proxy.send_event(UserEvent::Wake);
            });
        }
        let size = window.inner_size();
        let mut config = surface.get_default_config(&adapter, size.width.max(1), size.height.max(1)).expect("surface config");
        // Non-sRGB, so colour values reach the screen as the terminal gave them, as on the web.
        let caps = surface.get_capabilities(&adapter);
        config.format = caps.formats.iter().copied().find(|f| !f.is_srgb()).unwrap_or(config.format.remove_srgb_suffix());
        // The shader writes premultiplied colour; either non-opaque mode lets the desktop show
        // through (Metal lists PostMultiplied and treats the layer as premultiplied).
        let see_through = [wgpu::CompositeAlphaMode::PreMultiplied, wgpu::CompositeAlphaMode::PostMultiplied].into_iter().find(|m| caps.alpha_modes.contains(m));
        self.translucent = cfg!(target_os = "macos") && see_through.is_some();
        if self.translucent {
            config.alpha_mode = see_through.unwrap();
        }
        surface.configure(&device, &config);
        if self.font_px == 0.0 {
            self.font_px = (self.config.font_pt * window.scale_factor() as f32).round();
        }
        let fonts = FontConfig { size_px: self.font_px, system_fonts: true, ..Default::default() };
        let mut renderer = Renderer::new(device.clone(), queue, config.format, &fonts);
        set_font_family(&mut renderer, &self.config, self.font_px);
        self.gpu = Some(Gpu { surface, config, device, renderer, lost });
    }

    /// New device after a loss: views rebuild from frames, the shells never notice.
    fn recover_gpu(&mut self) {
        eprintln!("glyphium: GPU device lost, recreating");
        self.gpu = None;
        self.create_gpu();
        let renderer = &self.gpu.as_ref().unwrap().renderer;
        for pane in self.panes.values_mut() {
            pane.view = renderer.new_view();
            pane.view.set_inset(self.pad_px as f32, self.pad_px as f32);
        }
        self.overlay = Some(renderer.new_overlay());
        self.force_redraw = true;
        self.layout_dirty = true;
        self.request_redraw();
    }

    fn open_pane(&mut self) -> PaneId {
        let id = self.next_id;
        self.next_id += 1;
        let (proxy, pending) = (self.proxy.clone(), self.wake_pending.clone());
        let wake = move || {
            if !pending.swap(true, Ordering::SeqCst) {
                let _ = proxy.send_event(UserEvent::Wake);
            }
        };
        // The real size comes from the next layout pass, before any shell output is drawn.
        let dims = Dimensions { cols: 80, rows: 24, pixel_width: 0, pixel_height: 0 };
        let mut profile = self.session_profile();
        // A new tab or split starts where the current pane is.
        if let Some(dir) = self.focused_pane().and_then(|p| p.session.cwd()).filter(|d| d.is_dir()) {
            profile.cwd = Some(dir);
        }
        let gpu = self.gpu.as_ref().unwrap();
        let (session, events) = Session::open(&profile, dims, id, wake).expect("start shell");
        let mut term = Terminal::new(dims.cols, dims.rows, self.config.scrollback);
        term.set_theme(self.themes.resolve(&self.config, &self.theme, self.dark_appearance).0.as_ref());
        if let Some(seq) = self.config.cursor_sequence() {
            term.write(seq.as_bytes());
        }
        let pane = Pane {
            term,
            frame: Frame::default(),
            view: gpu.renderer.new_view(),
            session,
            events,
            rect: Rect { x: 0, y: 0, w: 0, h: 0 },
            cols: dims.cols,
            rows: dims.rows,
            exited: false,
            scroll_accum: 0.0,
            queue: CommandQueue::default(),
            line: nextcmd::Line::default(),
            osc: assist::OscScanner::default(),
        };
        self.panes.insert(id, pane);
        self.layout_dirty = true;
        id
    }

    /// What a new pane runs: the command line's program, else the Settings shell, else the
    /// login shell; with the environment that loads the assistant's hook into zsh or fish.
    fn session_profile(&self) -> Profile {
        let mut p = self.profile.clone();
        if p.command.is_none()
            && let Some(sh) = self.config.shell.as_deref().and_then(shell_integration::resolve)
        {
            p.command = Some(sh);
            p.args = vec!["-l".into()];
        }
        if self.config.assist_hook
            && let Some(dir) = &self.shell_dir
        {
            let program = p.command.clone().unwrap_or_else(glyphium_session_host::default_shell);
            if self.config.nextcmd && self.nextcmd.is_some() && shell_integration::shell_name(&program) == "zsh" {
                p.env.insert("GLYPHIUM_NEXTCMD".into(), "1".into());
            }
            shell_integration::apply(&mut p, &program, dir, &|k| std::env::var(k).ok());
        }
        p
    }

    fn new_tab(&mut self) {
        let id = self.open_pane();
        self.tabs.push(Tab { root: Node::Leaf(id), focused: id });
        self.active = self.tabs.len() - 1;
        self.tab_changed();
    }

    fn tab_changed(&mut self) {
        for id in self.tabs[self.active].root.panes() {
            if let Some(p) = self.panes.get_mut(&id) {
                p.view.invalidate();
            }
        }
        self.layout_dirty = true;
        self.force_redraw = true;
        self.request_redraw();
    }

    fn split(&mut self, side_by_side: bool) {
        let new = self.open_pane();
        let tab = &mut self.tabs[self.active];
        tab.root.split(tab.focused, new, side_by_side);
        tab.focused = new;
        self.force_redraw = true;
        self.request_redraw();
    }

    fn close_pane(&mut self, id: PaneId) {
        self.panes.remove(&id);
        if self.prompt.as_ref().is_some_and(|p| p.pane == id) {
            self.prompt = None;
        }
        let Some(index) = self.tabs.iter().position(|t| t.root.panes().contains(&id)) else { return };
        let tab = &mut self.tabs[index];
        match tab.root.clone().remove(id) {
            Some(root) => {
                tab.root = root;
                if tab.focused == id {
                    tab.focused = tab.root.panes()[0];
                }
            }
            None => {
                self.tabs.remove(index);
                if self.active >= index && self.active > 0 {
                    self.active -= 1;
                }
            }
        }
        if !self.tabs.is_empty() {
            self.tab_changed();
        }
    }

    /// Closes panes, asking first if a program is running or commands are queued in them.
    fn ask_close(&mut self, ids: Vec<PaneId>) {
        self.clear_banner();
        let mut busy = vec![];
        for p in ids.iter().filter_map(|id| self.panes.get(id)) {
            // A program started with -e owns the terminal itself, so it never looks idle or busy.
            if p.session.shell_idle() == Some(false) || !self.queue_supported {
                busy.push(format!("{} is still running", p.session.foreground_name().unwrap_or_else(|| "A program".into())));
            } else if p.queue.len() > 0 {
                busy.push(format!("{} queued", if p.queue.len() == 1 { "A command is".into() } else { format!("{} commands are", p.queue.len()) }));
            }
        }
        let what = match busy.as_slice() {
            [] => return self.close_panes(ids),
            [one] => one.clone(),
            many => format!("{} panes are busy", many.len()),
        };
        self.pending_close = Some(ids);
        self.banner = Some(format!("{what}. Close anyway? Enter closes, any other key cancels."));
        self.request_redraw();
    }

    /// With no tabs left, the event loop ends the app.
    fn close_panes(&mut self, ids: Vec<PaneId>) {
        for id in ids {
            self.close_pane(id);
        }
        self.hover = None;
    }

    /// The answer to the close question.
    fn answer_close(&mut self, yes: bool) {
        let ids = self.pending_close.take();
        self.clear_banner();
        if yes {
            self.close_panes(ids.unwrap_or_default());
        }
    }

    /// True while the find bar is open. Closes it first if its pane lost the focus or is gone.
    fn finding(&mut self) -> bool {
        if self.find.as_ref().is_some_and(|f| self.tabs.get(self.active).is_none_or(|t| t.focused != f.pane)) {
            self.close_find();
        }
        self.find.is_some()
    }

    fn close_find(&mut self) {
        if let Some(pane) = self.find.take().and_then(|f| self.panes.get_mut(&f.pane)) {
            pane.term.find_end();
        }
        self.request_redraw();
    }

    fn find_input(&mut self, input: FindInput) {
        let Some(f) = &mut self.find else { return };
        let Some(pane) = self.panes.get_mut(&f.pane) else { return };
        match input {
            FindInput::Text(text) => f.text.extend(text.chars().filter(|c| !c.is_control())),
            FindInput::Backspace => {
                f.text.pop();
            }
            FindInput::Older | FindInput::Newer => {
                pane.term.find_step(input == FindInput::Older);
                return self.request_redraw();
            }
            FindInput::Close => return self.close_find(),
        }
        pane.term.find(&f.text);
        self.request_redraw();
    }

    fn find_key(&mut self, event: &winit::event::KeyEvent) {
        let shift = self.mods.shift_key();
        self.find_input(match &event.logical_key {
            Key::Named(NamedKey::Escape) => FindInput::Close,
            Key::Named(NamedKey::Enter) if shift => FindInput::Newer,
            Key::Named(NamedKey::Enter | NamedKey::ArrowUp) => FindInput::Older,
            Key::Named(NamedKey::ArrowDown) => FindInput::Newer,
            Key::Named(NamedKey::Backspace) => FindInput::Backspace,
            _ if self.mods.control_key() || self.mods.super_key() => return,
            _ => match event.text_with_all_modifiers() {
                Some(t) => FindInput::Text(t.to_string()),
                None => return,
            },
        });
    }

    /// Searches a little further, and asks for another frame if there is more to do.
    fn search_on(&mut self) {
        if !self.finding() {
            return;
        }
        let Some(f) = &mut self.find else { return };
        let Some(pane) = self.panes.get_mut(&f.pane) else { return };
        let end = Instant::now() + FIND_BUDGET;
        f.state = pane.term.find_refresh(|| Instant::now() < end);
        if !f.state.done {
            self.request_redraw();
        }
    }

    fn find_status(f: &Find) -> String {
        match f.state {
            _ if f.text.is_empty() => String::new(),
            FindState { index: Some(i), total, done } => format!("{} of {total}{}", i + 1, if done { "" } else { "…" }),
            FindState { done: false, .. } => "Searching…".into(),
            _ => "No matches".into(),
        }
    }

    fn focused_pane(&mut self) -> Option<&mut Pane> {
        let id = self.tabs.get(self.active)?.focused;
        self.panes.get_mut(&id)
    }

    /// The window area left for panes, below the title bar.
    fn content_area(&self) -> Rect {
        let size = self.window().inner_size();
        let bar = self.bar_height();
        Rect { x: 0, y: bar, w: size.width, h: size.height.saturating_sub(bar) }
    }

    fn bar_height(&self) -> u32 {
        chrome::height(self.tabs.len(), self.window().scale_factor() as f32)
    }

    /// Window background opacity in force: 1 when the surface can't be see-through.
    fn effective_opacity(&self) -> f32 {
        if self.translucent { self.opacity } else { 1.0 }
    }

    /// Applies the current window and split sizes to terminals and PTYs. Runs once per redraw,
    /// so a storm of resize events becomes one resize with the final size.
    fn apply_layout(&mut self) {
        self.layout_dirty = false;
        self.bar_px = self.bar_height();
        self.pad_px = (self.config.padding * self.window().scale_factor() as f32).round() as u32;
        let pad = self.pad_px;
        let area = self.content_area();
        let m = self.gpu.as_ref().unwrap().renderer.metrics();
        for tab in &self.tabs {
            for (id, rect) in tab.root.rects(area) {
                let Some(pane) = self.panes.get_mut(&id) else { continue };
                pane.rect = rect;
                pane.view.set_inset(pad as f32, pad as f32);
                let cols = (rect.w.saturating_sub(2 * pad) / m.width).clamp(1, u16::MAX as u32) as u16;
                let rows = (rect.h.saturating_sub(2 * pad) / m.height).clamp(1, u16::MAX as u32) as u16;
                if (cols, rows) != (pane.cols, pane.rows) {
                    pane.cols = cols;
                    pane.rows = rows;
                    pane.term.resize(cols, rows, m.width, m.height);
                    let dims = Dimensions { cols, rows, pixel_width: (cols as u32 * m.width).min(65535) as u16, pixel_height: (rows as u32 * m.height).min(65535) as u16 };
                    let _ = pane.session.resize(dims);
                }
            }
        }
        self.force_redraw = true;
    }

    /// Feeds waiting output to the terminals; true if a visible pane changed.
    fn drain_output(&mut self) -> bool {
        let visible = self.tabs.get(self.active).map(|t| t.root.panes()).unwrap_or_default();
        let mut changed = false;
        let mut more = false;
        let mut ended = vec![];
        let mut hooks = vec![];
        for (&id, pane) in self.panes.iter_mut() {
            let mut budget = DRAIN_BUDGET;
            loop {
                match pane.events.try_recv() {
                    Ok(SessionEvent::Output { generation, bytes }) if generation == id => {
                        budget = budget.saturating_sub(bytes.len());
                        pane.queue.saw_output(Instant::now());
                        hooks.extend(pane.osc.feed(&bytes).into_iter().map(|line| (id, line)));
                        pane.term.write(&bytes);
                        pane.session.write(pane.term.take_replies());
                        changed |= visible.contains(&id);
                        if budget == 0 {
                            more = true;
                            break;
                        }
                    }
                    Ok(SessionEvent::Exit { .. }) | Err(TryRecvError::Disconnected) => {
                        pane.exited = true;
                        ended.push(id);
                        break;
                    }
                    Ok(_) => {} // Stale generation: it cannot belong to this pane's session.
                    Err(TryRecvError::Empty) => break,
                }
            }
        }
        for id in ended {
            self.close_pane(id);
        }
        for (id, line) in hooks {
            if let Some(data) = line.strip_prefix('\0') {
                if self.config.nextcmd && self.nextcmd.is_some() && let Some(pane) = self.panes.get_mut(&id) && pane.session.shell_idle() == Some(true) {
                    pane.line.prompt(data);
                    pane.line.request(id, &self.nextcmd);
                }
            } else {
                self.hook_reported(id, line);
            }
            changed = true;
        }
        changed |= self.poll_queues();
        if more {
            self.wake_pending.store(true, Ordering::SeqCst);
            let _ = self.proxy.send_event(UserEvent::Wake);
        }
        changed
    }

    /// Lays out the window chrome for the current state; keeps its click targets.
    fn build_chrome(&mut self) -> Vec<glyphium_terminal_render::Shape> {
        let window = self.window().clone();
        let scale = window.scale_factor() as f32;
        let width = window.inner_size().width as f32;
        let tab = &self.tabs[self.active];
        let focused = self.panes.get(&tab.focused);
        let (bg, fg) = focused.map_or((Rgb { r: 28, g: 28, b: 31 }, Rgb { r: 230, g: 230, b: 235 }), |p| (p.frame.background, p.frame.foreground));
        let accent = focused.and_then(|p| p.frame.cursor.color).unwrap_or(Rgb { r: 10, g: 132, b: 255 });
        let title = focused.map(|p| p.term.title()).filter(|t| !t.is_empty()).unwrap_or_else(|| "Glyphium".into());
        let title = match focused {
            Some(p) => format!("{title} — {}×{}", p.cols, p.rows),
            None => title,
        };
        let tabs = self
            .tabs
            .iter()
            .map(|t| chrome::TabInfo {
                title: self.panes.get(&t.focused).map(|p| p.term.title()).unwrap_or_default(),
                queued: t.root.panes().iter().filter_map(|id| self.panes.get(id)).map(|p| p.queue.len()).sum(),
            })
            .collect();
        let prompt = self.prompt.as_ref().map(|p| chrome::PromptInfo {
            text: p.text.clone(),
            waiting: self.panes.get(&p.pane).map(|pane| pane.queue.items().map(str::to_string).collect()).unwrap_or_default(),
            unsupported: !self.queue_supported,
            ask: p.ask.as_ref().map(|a| self.ask_info(&a.step, &p.text)),
        });
        let area = self.content_area();
        let dividers = tab
            .root
            .rects(area)
            .into_iter()
            .flat_map(|(_, r)| {
                let right = (r.x + r.w < area.x + area.w).then(|| chrome::Area { x: (r.x + r.w) as f32, y: r.y as f32, w: layout::GAP as f32, h: r.h as f32 });
                let below = (r.y + r.h < area.y + area.h).then(|| chrome::Area { x: r.x as f32, y: (r.y + r.h) as f32, w: r.w as f32, h: layout::GAP as f32 });
                right.into_iter().chain(below)
            })
            .collect();
        let settings = self.settings.as_ref().map(|st| chrome::SettingsInfo {
            rows: settings::ROWS.iter().map(|r| (r.label().to_string(), st.value(*r, &|n| themes::display(&self.themes, n)))).collect(),
            selected: st.row,
            path: self.config_path.as_ref().map_or_else(|| "(no config file)".into(), |p| {
                let home = std::env::var("HOME").unwrap_or_default();
                let p = p.display().to_string();
                match p.strip_prefix(&home) {
                    Some(rest) if !home.is_empty() => format!("~{rest}"),
                    _ => p,
                }
            }),
        });
        let window_height = window.inner_size().height as f32;
        let input = chrome::Input {
            width,
            window_height,
            settings,
            scale,
            traffic_lights: cfg!(target_os = "macos") && window.fullscreen().is_none(),
            title,
            tabs,
            active: self.active,
            queued: focused.map_or(0, |p| p.queue.len()),
            hover: self.hover,
            prompt,
            toast: self.notice.as_ref().map(|(t, _)| t.clone()),
            find: self.find.as_ref().map(|f| chrome::FindInfo { text: f.text.clone(), status: Self::find_status(f) }),
            warning: self.banner.clone(),
            background: bg,
            foreground: fg,
            accent,
            opacity: self.effective_opacity(),
            dividers,
            cheatsheet: self.cheatsheet.then(|| assist::cheatsheet().into_iter().map(|(t, rows)| (t.to_string(), rows.into_iter().map(|(k, w)| (k, w.to_string())).collect())).collect()),
        };
        let renderer = &mut self.gpu.as_mut().unwrap().renderer;
        let mut c = chrome::layout(&input, &mut |t, size, bold| renderer.text_width(t, size, bold, true));
        let shapes = std::mem::take(&mut c.shapes);
        self.chrome = c;
        shapes
    }

    fn chrome_hit(&self, x: f32, y: f32) -> Option<chrome::Hit> {
        self.chrome.hit(x, y)
    }

    /// A press on the chrome. True if it was there and has been handled.
    fn chrome_click(&mut self, hit: chrome::Hit) {
        use chrome::Hit;
        if !matches!(hit, Hit::Popover | Hit::Queue | Hit::Scrim) {
            self.prompt = None;
        }
        match hit {
            Hit::Tab(i) => {
                self.active = i;
                self.tab_changed();
            }
            Hit::CloseTab(i) => {
                let ids = self.tabs[i].root.panes();
                self.ask_close(ids);
            }
            Hit::NewTab => self.new_tab(),
            Hit::Queue => {
                if self.prompt.is_some() {
                    self.prompt = None;
                } else if let Some(id) = self.tabs.get(self.active).map(|t| t.focused) {
                    self.clear_banner();
                    self.preedit.clear();
                    self.prompt = Some(Prompt::queue(id));
                }
            }
            Hit::Popover | Hit::Scrim => {}
            Hit::SettingRow(i) => self.settings_input(SettingsInput::Select(i)),
            Hit::SettingPrev(i) => self.settings_input(SettingsInput::Step(i, -1)),
            Hit::SettingNext(i) => self.settings_input(SettingsInput::Step(i, 1)),
            Hit::SettingsDone => self.settings_input(SettingsInput::Done),
            Hit::SettingsCancel => self.settings_input(SettingsInput::Cancel),
            Hit::CloseCheatsheet => self.cheatsheet = false,
            Hit::Empty => {
                let now = Instant::now();
                if self.last_bar_click.is_some_and(|t| now - t < DOUBLE_CLICK) {
                    self.last_bar_click = None;
                    let w = self.window();
                    w.set_maximized(!w.is_maximized());
                } else {
                    self.last_bar_click = Some(now);
                    let _ = self.window().drag_window();
                }
            }
        }
        self.force_redraw = true;
        self.request_redraw();
    }

    /// Types the next queued command in every pane whose shell is ready for it, hidden tabs
    /// included. True if what the bar shows may have changed.
    fn poll_queues(&mut self) -> bool {
        let now = Instant::now();
        let mut changed = false;
        for pane in self.panes.values_mut() {
            if !pane.queue.active() {
                continue;
            }
            if let Some(bytes) = pane.queue.poll(pane.session.shell_idle(), now) {
                pane.term.scroll_to_bottom();
                pane.session.write(bytes);
                changed = true;
            }
        }
        if changed {
            self.request_redraw();
        }
        changed
    }

    /// Adds a command to a pane's queue; it runs at once if the shell is at its prompt.
    fn queue_command(&mut self, id: PaneId, text: &str) {
        let command: String = text.chars().filter(|c| !c.is_control()).collect();
        let command = command.trim();
        if command.is_empty() {
            return;
        }
        if !self.queue_supported {
            self.show_notice("The queue needs a shell: this pane runs another program.".into());
            return;
        }
        let Some(pane) = self.panes.get_mut(&id) else { return };
        pane.line.invalidate();
        pane.queue.push(command.to_string());
        self.poll_queues();
        self.next_queue_poll = Instant::now() + queue::POLL;
        self.request_redraw();
    }

    fn show_notice(&mut self, text: String) {
        self.notice = Some((text, Instant::now() + NOTICE));
        self.request_redraw();
    }

    /// Chooses a theme (`auto`, `default`, a name or a path) for every pane, and new ones.
    fn set_theme(&mut self, name: String) {
        self.theme = name;
        #[cfg(target_os = "macos")]
        if let Some(m) = &self.menu {
            m.check_theme(&self.theme);
        }
        self.apply_theme();
        let mut text = format!("Theme: {}", themes::display(&self.themes, &self.theme));
        if self.theme == "auto" {
            let now = Themes::effective_name(&self.config, "auto", self.dark_appearance);
            text.push_str(&format!(" · {}", themes::display(&self.themes, &now)));
        }
        self.show_notice(text);
    }

    /// Sets the resolved theme's colours in every pane.
    fn apply_theme(&mut self) {
        let (theme, opacity) = self.themes.resolve(&self.config, &self.theme, self.dark_appearance);
        for pane in self.panes.values_mut() {
            pane.term.set_theme(theme.as_ref());
        }
        self.opacity = opacity;
        self.force_redraw = true;
        self.request_redraw();
    }

    /// Re-reads the config file and theme files if either changed since the last load (or
    /// always, with `force`), and applies what changed without restarting.
    fn reload_config(&mut self, force: bool) {
        let stamp = config_stamp(self.config_path.as_deref());
        if !force && stamp == self.config_stamp {
            return;
        }
        self.config_stamp = stamp;
        let (themes, mut warnings) = Themes::load(themes_dir(self.config_path.as_deref()).as_deref());
        let (new, w) = config::load(self.config_path.as_deref(), &|n| themes.exists(n));
        warnings.extend(w);
        for w in &warnings {
            eprintln!("glyphium: {w}");
        }
        self.themes = themes;
        if new.theme != self.config.theme {
            self.theme = new.theme.clone();
        }
        #[cfg(target_os = "macos")]
        if let Some(m) = &mut self.menu {
            m.set_themes(&self.themes.list(), &self.theme);
        }
        self.apply_config(new);
        match warnings.first() {
            Some(w) => self.notice = Some((w.clone(), Instant::now() + NOTICE * 3)),
            None => self.show_notice("Settings reloaded".into()),
        }
    }

    /// Makes `new` the config in force, changing only what differs: fonts, cursor, window
    /// blur, padding, Option key, colours.
    fn apply_config(&mut self, new: config::Config) {
        self.assistant.set_engine(new.assist_engine, &new.assist_engine_model);
        let old = std::mem::replace(&mut self.config, new);
        if (old.font_pt, &old.font_family, old.line_height) != (self.config.font_pt, &self.config.font_family, self.config.line_height) {
            let scale = self.window().scale_factor() as f32;
            self.font_px = (self.config.font_pt * scale).round();
            let gpu = self.gpu.as_mut().unwrap();
            set_font_family(&mut gpu.renderer, &self.config, self.font_px);
            self.layout_dirty = true;
        }
        if old.cursor_sequence() != self.config.cursor_sequence() {
            let seq = self.config.cursor_sequence().unwrap_or_else(|| "\x1b[0 q".into());
            for pane in self.panes.values_mut() {
                pane.term.write(seq.as_bytes());
            }
        }
        if old.blur != self.config.blur {
            self.window().set_blur(self.config.blur);
        }
        if old.padding != self.config.padding {
            self.layout_dirty = true;
        }
        #[cfg(target_os = "macos")]
        if old.option_as_meta != self.config.option_as_meta {
            use winit::platform::macos::WindowExtMacOS;
            self.window().set_option_as_alt(option_as_alt(&self.config));
        }
        self.apply_theme();
        self.layout_dirty = true;
        self.request_redraw();
    }

    fn open_settings(&mut self) {
        self.prompt = None;
        self.clear_banner();
        let renderer = &self.gpu.as_ref().unwrap().renderer;
        let mut fonts = renderer.monospace_families();
        if cfg!(target_os = "macos") && Path::new(SF_MONO_DIR).exists() && !fonts.iter().any(|f| f == "SF Mono") {
            fonts.push("SF Mono".into());
            fonts.sort_by_key(|f| f.to_lowercase());
        }
        // Where opacity steps from when the config has none: the theme's suggestion.
        let base = self.themes.resolve(&config::Config { opacity: None, ..self.config.clone() }, &self.theme, self.dark_appearance).1;
        let shells = ["zsh", "bash", "fish", "nu"].into_iter().filter(|s| shell_integration::resolve(s).is_some()).map(String::from);
        self.settings = Some(settings::Settings::new(&self.config, &self.theme, &self.themes.names(), fonts, base).with_shells(shells));
        self.request_redraw();
    }

    /// A change in the Settings panel; previews at once.
    fn settings_input(&mut self, input: SettingsInput) {
        let Some(st) = &mut self.settings else { return };
        match input {
            SettingsInput::Up => st.move_row(-1),
            SettingsInput::Down => st.move_row(1),
            SettingsInput::Left => st.step(-1),
            SettingsInput::Right => st.step(1),
            SettingsInput::Select(i) => st.row = i.min(settings::ROWS.len() - 1),
            SettingsInput::Step(i, dir) => {
                st.row = i.min(settings::ROWS.len() - 1);
                st.step(dir);
            }
            SettingsInput::Done => return self.close_settings(true),
            SettingsInput::Cancel => return self.close_settings(false),
        }
        let (draft, theme) = (st.draft.clone(), st.theme.clone());
        // The opacity row shows the new theme's suggestion when none is set.
        st.base_opacity = self.themes.resolve(&config::Config { opacity: None, ..draft.clone() }, &theme, self.dark_appearance).1;
        if theme != self.theme {
            self.theme = theme;
            #[cfg(target_os = "macos")]
            if let Some(m) = &self.menu {
                m.check_theme(&self.theme);
            }
        }
        self.apply_config(draft);
    }

    /// Done saves the changed keys to the config file; Cancel puts everything back.
    fn close_settings(&mut self, save: bool) {
        let Some(st) = self.settings.take() else { return };
        if !save {
            self.theme = st.original_theme.clone();
            #[cfg(target_os = "macos")]
            if let Some(m) = &self.menu {
                m.check_theme(&self.theme);
            }
            self.apply_config(st.original);
            return;
        }
        let changes = st.changes();
        if changes.is_empty() {
            self.request_redraw();
            return;
        }
        let Some(path) = self.config_path.clone() else {
            self.show_notice("No config file to save to; changes last until you quit".into());
            return;
        };
        for (key, value) in &changes {
            if let Err(e) = config::write_key(&path, key, value) {
                self.show_notice(format!("Could not save {}: {e}", path.display()));
                return;
            }
        }
        // The file now matches what is in force: no reload needed on the next focus.
        self.config_stamp = config_stamp(Some(&path));
        self.config.theme = self.theme.clone();
        let n = changes.len();
        self.show_notice(format!("Saved {n} setting{}", if n == 1 { "" } else { "s" }));
    }

    fn settings_key(&mut self, event: &winit::event::KeyEvent) {
        let input = match &event.logical_key {
            Key::Named(NamedKey::ArrowUp) => SettingsInput::Up,
            Key::Named(NamedKey::ArrowDown) | Key::Named(NamedKey::Tab) => SettingsInput::Down,
            Key::Named(NamedKey::ArrowLeft) => SettingsInput::Left,
            Key::Named(NamedKey::ArrowRight) | Key::Named(NamedKey::Space) => SettingsInput::Right,
            Key::Named(NamedKey::Enter) => SettingsInput::Done,
            Key::Named(NamedKey::Escape) => SettingsInput::Cancel,
            _ => return,
        };
        self.settings_input(input);
    }

    /// A key while the queue prompt is open. Everything goes to the prompt, never the shell.
    fn prompt_key(&mut self, event: &winit::event::KeyEvent, code: &str) {
        let input = match self.shortcut(code, self.mods) {
            Some(Action::Paste) => self.clipboard.as_mut().and_then(|c| c.get_text().ok()).map(PromptInput::Paste),
            Some(Action::ClearQueue) => Some(PromptInput::ClearQueue),
            Some(_) => None,
            None => match &event.logical_key {
                Key::Named(NamedKey::Escape) => Some(PromptInput::Escape),
                Key::Named(NamedKey::Enter) => Some(PromptInput::Enter),
                Key::Named(NamedKey::Backspace) => Some(PromptInput::Backspace),
                _ if self.mods.control_key() || self.mods.super_key() => None,
                _ => event.text_with_all_modifiers().map(|t| PromptInput::Text(t.to_string())),
            },
        };
        if let Some(input) = input {
            self.prompt_input(input);
        }
    }

    fn prompt_input(&mut self, input: PromptInput) {
        let Some(p) = &mut self.prompt else { return };
        if p.ask.is_some() {
            return self.ask_input(input);
        }
        match input {
            PromptInput::Text(text) => p.text.extend(text.chars().filter(|c| !c.is_control())),
            // One line: a pasted newline must not become a second command or an early Enter.
            PromptInput::Paste(text) => p.text.extend(text.chars().map(|c| if matches!(c, '\n' | '\r' | '\t') { ' ' } else { c }).filter(|c| !c.is_control())),
            PromptInput::Escape => self.prompt = None,
            PromptInput::Enter => {
                let p = self.prompt.take().unwrap();
                self.queue_command(p.pane, &p.text);
            }
            PromptInput::Backspace => {
                if p.text.pop().is_none() {
                    // Backspace on an empty line takes back the last queued command.
                    if let Some(pane) = self.panes.get_mut(&p.pane) {
                        pane.queue.pop_last();
                    }
                }
            }
            PromptInput::ClearQueue => {
                if let Some(pane) = self.panes.get_mut(&p.pane) {
                    pane.queue.clear();
                }
            }
        }
        self.request_redraw();
    }

    fn model(&self) -> &'static assist::ModelInfo {
        assist::model(&self.config.assist_model)
    }

    /// The assistant shows `answer` for pane `pane`: a command to confirm, or a message.
    fn show_answer(&mut self, pane: PaneId, answer: assist::Answer) {
        let (text, step) = match answer {
            assist::Answer::Command { cmd, note } => (cmd, AskStep::Confirm(note)),
            assist::Answer::No(why) => (self.prompt.as_ref().map(|p| p.text.clone()).unwrap_or_default(), AskStep::Message(why)),
        };
        self.prompt = Some(Prompt { pane, text, ask: Some(Ask { step, id: 0 }) });
        self.request_redraw();
    }

    /// Answers the request in the popover: a recipe or typo fix at once, else the model, after
    /// offering the download the first time.
    fn suggest(&mut self) {
        let Some(p) = &self.prompt else { return };
        let (pane, text) = (p.pane, p.text.trim().to_string());
        if text.is_empty() {
            return;
        }
        if let Some(a) = assist::quick_answer(&text, self.system, &shell_integration::on_path) {
            return self.show_answer(pane, a);
        }
        let model = self.model();
        let step = if self.assistant.ready(model) {
            self.ask_seq += 1;
            let shell = self.session_profile().command.unwrap_or_else(glyphium_session_host::default_shell);
            let shell = shell_integration::shell_name(&shell).to_string();
            self.assistant.ask(self.ask_seq, model, assist::messages(&text, self.system, &shell));
            AskStep::Thinking
        } else if self.assistant.downloading() {
            AskStep::Downloading(0.0, text.clone())
        } else {
            AskStep::Offer(text.clone())
        };
        let id = self.ask_seq;
        if let Some(p) = &mut self.prompt {
            p.ask = Some(Ask { step, id });
        }
        self.request_redraw();
    }

    /// A key in the assistant popover.
    fn ask_input(&mut self, input: PromptInput) {
        let Some(p) = &mut self.prompt else { return };
        let Some(ask) = &mut p.ask else { return };
        let editable = !matches!(ask.step, AskStep::Thinking | AskStep::Downloading(..));
        let edit = |p: &mut Prompt| {
            // Editing a request starts over; editing a command keeps it a command to confirm.
            if let Some(a) = &mut p.ask
                && !matches!(a.step, AskStep::Confirm(_))
            {
                a.step = AskStep::Typing;
            }
        };
        match input {
            PromptInput::Text(text) if editable => {
                p.text.extend(text.chars().filter(|c| !c.is_control()));
                edit(p);
            }
            PromptInput::Paste(text) if editable => {
                p.text.extend(text.chars().map(|c| if matches!(c, '\n' | '\r' | '\t') { ' ' } else { c }).filter(|c| !c.is_control()));
                edit(p);
            }
            PromptInput::Backspace if editable => {
                p.text.pop();
                edit(p);
            }
            PromptInput::Escape => self.prompt = None,
            PromptInput::Enter => match ask.step.clone() {
                AskStep::Typing | AskStep::Message(_) => self.suggest(),
                AskStep::Confirm(_) => {
                    let p = self.prompt.take().unwrap();
                    self.queue_command(p.pane, &p.text);
                }
                AskStep::Offer(request) => {
                    ask.step = AskStep::Downloading(0.0, request);
                    let model = self.model();
                    self.assistant.download(model);
                }
                AskStep::Thinking | AskStep::Downloading(..) => {}
            },
            _ => {}
        }
        self.request_redraw();
    }

    /// The shell reported a command it couldn't find in pane `pane`.
    fn hook_reported(&mut self, pane: PaneId, line: String) {
        let focused = self.tabs.get(self.active).map(|t| t.focused) == Some(pane);
        if !self.config.assist_hook || !focused || self.prompt.is_some() || self.settings.is_some() || self.cheatsheet {
            return;
        }
        if let Some(a) = assist::quick_answer(&line, self.system, &shell_integration::on_path) {
            return self.show_answer(pane, a);
        }
        if self.assistant.ready(self.model()) {
            self.prompt = Some(Prompt { pane, text: line, ask: Some(Ask { step: AskStep::Typing, id: 0 }) });
            self.suggest();
        } else {
            let key = if cfg!(target_os = "macos") { "⌘K" } else { "Ctrl+Shift+K" };
            self.show_notice(format!("{} not found · {key} asks the assistant", line.split_whitespace().next().unwrap_or("Command")));
        }
    }

    /// News from the model thread or the download.
    fn assist_event(&mut self, event: assist_model::Event) {
        use assist_model::Event;
        match event {
            Event::Answer { id, reply } => {
                let Some(p) = &self.prompt else { return };
                if p.ask.as_ref().is_none_or(|a| a.id != id || a.step != AskStep::Thinking) {
                    return;
                }
                let pane = p.pane;
                match reply.map(|r| assist::parse_reply(&r)) {
                    Ok(Some(a)) => self.show_answer(pane, a),
                    Ok(None) => self.set_ask_step(AskStep::Message("No suggestion for that. Try saying it another way.".into())),
                    Err(e) => self.set_ask_step(AskStep::Message(format!("The model couldn't run: {e}"))),
                }
            }
            Event::Progress(f) => {
                if let Some(Ask { step: AskStep::Downloading(p, _), .. }) = self.prompt.as_mut().and_then(|p| p.ask.as_mut()) {
                    *p = f;
                    self.request_redraw();
                }
            }
            Event::Downloaded => {
                self.assistant.download_finished();
                let waiting = match self.prompt.as_ref().and_then(|p| p.ask.as_ref()).map(|a| &a.step) {
                    Some(AskStep::Downloading(_, request)) => Some(request.clone()),
                    _ => None,
                };
                match waiting {
                    Some(request) => {
                        if let Some(p) = &mut self.prompt {
                            p.text = request;
                        }
                        self.suggest();
                    }
                    None => self.show_notice("The assistant's model is ready".into()),
                }
            }
            Event::DownloadFailed(e) => {
                self.assistant.download_finished();
                if matches!(self.prompt.as_ref().and_then(|p| p.ask.as_ref()).map(|a| &a.step), Some(AskStep::Downloading(..))) {
                    self.set_ask_step(AskStep::Message(format!("The model didn't download: {e}")));
                } else {
                    self.show_notice(format!("The model didn't download: {e}"));
                }
            }
        }
    }

    fn set_ask_step(&mut self, step: AskStep) {
        if let Some(a) = self.prompt.as_mut().and_then(|p| p.ask.as_mut()) {
            a.step = step;
        }
        self.request_redraw();
    }

    /// Extras menu: shows the install command for one tool, to confirm.
    fn offer_extra(&mut self, name: &str) {
        let Some(e) = assist::EXTRAS.iter().find(|e| e.name == name) else { return };
        let Some(pane) = self.tabs.get(self.active).map(|t| t.focused) else { return };
        self.settings = None;
        self.cheatsheet = false;
        match e.command(self.system) {
            Some(cmd) => {
                let mut note = e.note();
                if self.system == assist::System::Mac && cmd.starts_with("brew ") && !shell_integration::on_path("brew") && shell_integration::resolve("brew").is_none() {
                    note.push_str(" Needs Homebrew: ask the assistant to install brew first.");
                }
                self.show_answer(pane, assist::Answer::Command { cmd, note });
            }
            None => self.show_notice(format!("{} isn't packaged for {}", e.name, self.system.manager())),
        }
    }

    /// What the popover shows for an assistant step.
    fn ask_info(&self, step: &AskStep, text: &str) -> chrome::AskInfo {
        let model = self.model();
        let key = if cfg!(target_os = "macos") { "⌘K" } else { "Ctrl+Shift+K" };
        let mut info = chrome::AskInfo {
            heading: "Ask for a command".into(),
            side: "plain English, or a command to fix".into(),
            placeholder: "install python · find big files · gti stauts".into(),
            notes: vec![],
            warnings: vec![],
            progress: None,
            hints: format!("↩ Suggest    esc Close    {key} opens this"),
        };
        match step {
            AskStep::Typing => {}
            AskStep::Thinking => {
                info.heading = "Thinking…".into();
                info.side = model.label.into();
                info.hints = "esc Cancel".into();
            }
            AskStep::Confirm(note) => {
                info.heading = "Run this command?".into();
                info.side = "you can edit it".into();
                if !note.is_empty() {
                    info.notes.push(note.clone());
                }
                if !self.queue_supported {
                    info.notes.push("This pane runs a program, not a shell, so the command can't run here.".into());
                }
                info.warnings = assist::dangers(text).into_iter().map(String::from).collect();
                info.hints = "↩ Run    esc Cancel".into();
            }
            AskStep::Offer(_) => {
                info.heading = "The assistant needs its model".into();
                info.side = String::new();
                let home = std::env::var("HOME").unwrap_or_default();
                let place = assist_model::models_dir().map_or_else(
                    || "your settings folder".to_string(),
                    |d| {
                        let d = d.display().to_string();
                        match d.strip_prefix(&home) {
                            Some(rest) if !home.is_empty() => format!("~{rest}"),
                            _ => d,
                        }
                    },
                );
                info.notes.push(format!(
                    "{}, {} MB from Hugging Face ({}, Apache-2.0). It downloads once into {place} and runs on this computer: nothing you type is sent anywhere.",
                    model.label,
                    model.size / 1_000_000,
                    model.repo
                ));
                info.hints = format!("↩ Download {} MB    esc Cancel", model.size / 1_000_000);
            }
            AskStep::Downloading(f, _) => {
                info.heading = format!("Downloading the model… {}%", (f * 100.0).round());
                info.side = model.label.into();
                info.progress = Some(*f);
                info.hints = "esc hides this; the download carries on".into();
            }
            AskStep::Message(m) => info.notes.push(m.clone()),
        }
        info
    }

    fn sync_title(&mut self) {
        let title = self.focused_pane().map(|p| p.term.title()).unwrap_or_default();
        let title = if title.is_empty() { "Glyphium".to_string() } else { title };
        if title != self.title {
            self.window().set_title(&title);
            self.title = title;
        }
    }

    /// Updates cursor look and preedit text on top of the terminal's own frame.
    fn decorate(frame: &mut Frame, focused: bool, blink_on: bool, preedit: &str, ghost: &str) -> Option<usize> {
        if !focused {
            frame.cursor.style = CursorStyle::BlockHollow;
        } else if frame.cursor.blinking && !blink_on {
            frame.cursor.visible = false;
        }
        let suggesting = preedit.is_empty();
        let preedit = if suggesting { ghost } else { preedit };
        if !focused || preedit.is_empty() {
            return None;
        }
        // Composition text sits over the cells at the cursor until it is committed.
        let (x, y) = frame.cursor.pos?;
        let fg = frame.foreground;
        let row = frame.rows.get_mut(y as usize)?;
        let mut col = x as usize;
        if suggesting && (col + preedit.len() > row.cells.len() || row.cells[col..].iter().any(|c| !c.text.trim().is_empty())) {
            return None;
        }
        for ch in preedit.chars() {
            let wide = ch as u32 >= 0x1100;
            if col >= row.cells.len() {
                break;
            }
            row.cells[col].text = ch.to_string();
            row.cells[col].width = if wide { 2 } else { 1 };
            row.cells[col].fg = fg;
            row.cells[col].attrs = if suggesting { attrs::FAINT } else { attrs::UNDERLINE };
            if wide && col + 1 < row.cells.len() {
                row.cells[col + 1].text.clear();
                row.cells[col + 1].width = 0;
            }
            col += if wide { 2 } else { 1 };
        }
        row.dirty = true;
        Some(y as usize)
    }

    fn sync_panes(&mut self) -> Vec<PaneId> {
        let tab = &self.tabs[self.active];
        let (visible, focused) = (tab.root.panes(), tab.focused);
        let gpu = self.gpu.as_mut().unwrap();
        for id in &visible {
            let Some(pane) = self.panes.get_mut(id) else { continue };
            pane.term.update_frame(&mut pane.frame);
            let is_focused = *id == focused && self.focused_window;
            let prefix_visible = || pane.frame.cursor.pos.is_some_and(|(x, y)| {
                let x = x as usize;
                let prefix = &pane.line.prefix;
                let row = &pane.frame.rows[y as usize].cells;
                x >= prefix.len() && x <= row.len() && row[x-prefix.len()..x].iter().zip(prefix.bytes()).all(|(cell, b)| {
                    cell.text.as_bytes() == [b] || (b == b' ' && cell.text.is_empty())
                })
            });
            let ghost = if self.config.nextcmd && self.prompt.is_none() && self.settings.is_none() && !self.cheatsheet && !pane.line.ghost.is_empty() && prefix_visible() && pane.session.shell_idle() == Some(true) {
                pane.line.ghost.as_str()
            } else { "" };
            let preedit_row = Self::decorate(&mut pane.frame, is_focused, self.blink_on, &self.preedit, ghost);
            pane.line.shown = self.preedit.is_empty() && preedit_row.is_some();
            let spans = pane.term.find_spans(pane.frame.cols as usize, pane.frame.rows.len());
            for s in &spans {
                let row = &mut pane.frame.rows[s.row];
                let (bg, t) = (pane.frame.background, 0.4);
                let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t) as u8;
                for cell in &mut row.cells[s.from..=s.to] {
                    cell.bg = Some(Rgb { r: mix(bg.r, MATCH.r), g: mix(bg.g, MATCH.g), b: mix(bg.b, MATCH.b) });
                }
                row.dirty = true;
                pane.term.mark_row_dirty(s.row);
            }
            let changed = gpu.renderer.update(&mut pane.view, &pane.frame);
            self.force_redraw |= changed;
            if let Some(y) = preedit_row {
                // Those cells are not the terminal's: rebuild the row from real state next time.
                pane.term.mark_row_dirty(y);
            }
        }
        visible
    }

    fn redraw(&mut self) {
        if self.tabs.is_empty() || self.gpu.is_none() {
            return;
        }
        // The device-lost callback only runs when the device is polled, so ask before drawing.
        let _ = self.gpu.as_ref().unwrap().device.poll(wgpu::PollType::Poll);
        if self.gpu.as_ref().unwrap().lost.load(Ordering::SeqCst) {
            self.recover_gpu();
        }
        if self.bar_height() != self.bar_px {
            self.layout_dirty = true;
        }
        if self.layout_dirty {
            self.apply_layout();
        }
        self.sync_title();
        self.search_on();
        let opacity = self.effective_opacity();
        let gpu = self.gpu.as_mut().unwrap();
        gpu.renderer.set_background_alpha(opacity);
        // Panes and the chrome cover every pixel with the background at `opacity`; clearing
        // to it as well would stack the two and make the window more opaque than asked.
        gpu.renderer.set_clear_alpha(if self.translucent { 0.0 } else { 1.0 });
        let visible = self.sync_panes();
        let shapes = self.build_chrome();
        let gpu = self.gpu.as_mut().unwrap();
        let overlay = self.overlay.get_or_insert_with(|| gpu.renderer.new_overlay());
        self.force_redraw |= gpu.renderer.update_overlay(overlay, &shapes);
        if !std::mem::take(&mut self.force_redraw) {
            return; // Nothing changed: no draw, no present.
        }
        let size = self.window().inner_size();
        let clear = self.clear_color();
        let panes = draw_list(&self.panes, self.overlay.as_ref(), &visible, (size.width, size.height));
        let gpu = self.gpu.as_mut().unwrap();
        let texture = match gpu.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t) | wgpu::CurrentSurfaceTexture::Suboptimal(t) => t,
            wgpu::CurrentSurfaceTexture::Occluded | wgpu::CurrentSurfaceTexture::Timeout => {
                self.force_redraw = true;
                return;
            }
            _ => {
                gpu.surface.configure(&gpu.device, &gpu.config);
                self.force_redraw = true;
                self.window.as_ref().unwrap().request_redraw();
                return;
            }
        };
        let target = texture.texture.create_view(&Default::default());
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        gpu.renderer.draw(&mut encoder, &target, (size.width, size.height), clear, &panes);
        gpu.renderer.queue().submit([encoder.finish()]);
        self.window.as_ref().unwrap().pre_present_notify();
        gpu.renderer.queue().present(texture);
    }

    /// The colour behind everything: the focused pane's background, so the title bar and
    /// the gaps match the terminal.
    fn clear_color(&self) -> Rgb {
        self.tabs.get(self.active).and_then(|t| self.panes.get(&t.focused)).map_or(Rgb { r: 28, g: 28, b: 31 }, |p| p.frame.background)
    }

    fn screenshot(&mut self, path: &Path) {
        self.force_redraw = true;
        self.redraw();
        let size = self.window().inner_size();
        let visible = self.tabs[self.active].root.panes();
        let clear = self.clear_color();
        let panes = draw_list(&self.panes, self.overlay.as_ref(), &visible, (size.width, size.height));
        let rgba = pollster::block_on(self.gpu.as_mut().unwrap().renderer.render_panes_to_rgba(clear, (size.width, size.height), &panes));
        let file = std::io::BufWriter::new(std::fs::File::create(path).expect("create screenshot"));
        let mut enc = png::Encoder::new(file, size.width, size.height);
        enc.set_color(png::ColorType::Rgba);
        enc.write_header().unwrap().write_image_data(&rgba).unwrap();
    }

    fn shortcut(&self, code: &str, m: ModifiersState) -> Option<Action> {
        // Cmd on macOS; Ctrl+Shift elsewhere, since bare Ctrl belongs to the shell.
        let primary = if cfg!(target_os = "macos") { m.super_key() } else { m.control_key() && m.shift_key() };
        if m.shift_key() && !m.control_key() && !m.super_key() {
            return match code {
                "PageUp" => Some(Action::PageUp),
                "PageDown" => Some(Action::PageDown),
                _ => None,
            };
        }
        if !primary {
            return None;
        }
        if m.alt_key() {
            if code == "KeyT" {
                return Some(Action::NextTheme);
            }
            return Some(Action::Focus(match code {
                "ArrowLeft" => Direction::Left,
                "ArrowRight" => Direction::Right,
                "ArrowUp" => Direction::Up,
                "ArrowDown" => Direction::Down,
                _ => return None,
            }));
        }
        let mac_shift = cfg!(target_os = "macos") && m.shift_key();
        Some(match code {
            "KeyT" if mac_shift => Action::NextTheme,
            "Enter" | "NumpadEnter" if m.shift_key() => Action::QueueCommand,
            "Backspace" if m.shift_key() => Action::ClearQueue,
            "KeyT" => Action::NewTab,
            "KeyW" => Action::ClosePane,
            "KeyD" if mac_shift => Action::SplitDown,
            "KeyD" => Action::SplitRight,
            "KeyE" => Action::SplitDown,
            "BracketRight" => Action::NextTab,
            "BracketLeft" => Action::PrevTab,
            "KeyF" => Action::Find,
            "KeyG" if mac_shift => Action::FindNewer,
            "KeyG" => Action::FindOlder,
            "KeyC" => Action::Copy,
            "KeyV" => Action::Paste,
            "Equal" => Action::ZoomIn,
            "Minus" => Action::ZoomOut,
            "Digit0" => Action::ZoomReset,
            "KeyQ" => Action::Quit,
            "Comma" => Action::Settings,
            "KeyK" => Action::Ask,
            "Slash" => Action::Cheatsheet,
            d if d.starts_with("Digit") => Action::SelectTab(d[5..].parse::<usize>().ok()?.checked_sub(1)?),
            _ => return None,
        })
    }

    /// A menu item by id: `action:ID` (see [`MENU_ACTIONS`]) or `theme:NAME`.
    fn menu_command(&mut self, id: &str) {
        if let Some(name) = id.strip_prefix("theme:") {
            self.set_theme(name.to_string());
        } else if let Some(name) = id.strip_prefix("extra:") {
            self.offer_extra(name);
        } else if let Some(&(_, action)) = id.strip_prefix("action:").and_then(|a| MENU_ACTIONS.iter().find(|(n, _)| *n == a)) {
            self.dispatch(action, true);
        } else {
            eprintln!("glyphium: unknown menu item {id:?}");
        }
    }

    /// Runs an action from the menu or a key. If the other path ran the same action a moment
    /// ago, this is the same press arriving twice and is dropped. With the queue prompt open,
    /// only actions that make sense there reach it.
    fn dispatch(&mut self, action: Action, from_menu: bool) {
        let now = Instant::now();
        let other = if from_menu { self.last_key } else { self.last_menu };
        if other.is_some_and(|(a, t)| a == action && now.duration_since(t) < SAME_PRESS) {
            return;
        }
        *(if from_menu { &mut self.last_menu } else { &mut self.last_key }) = Some((action, now));
        if self.cheatsheet {
            self.cheatsheet = false;
            self.request_redraw();
            if action == Action::Cheatsheet {
                return;
            }
        }
        if self.settings.is_some() {
            match action {
                Action::Settings => self.close_settings(true),
                Action::Quit => self.run_action(action),
                _ => {}
            }
            return;
        }
        if self.prompt.is_some() {
            match action {
                Action::Paste => {
                    if let Some(text) = self.clipboard.as_mut().and_then(|c| c.get_text().ok()) {
                        self.prompt_input(PromptInput::Paste(text));
                    }
                }
                Action::ClearQueue => self.prompt_input(PromptInput::ClearQueue),
                Action::Quit => self.run_action(action),
                _ => {}
            }
            return;
        }
        if self.finding() {
            match action {
                Action::Paste => {
                    if let Some(text) = self.clipboard.as_mut().and_then(|c| c.get_text().ok()) {
                        self.find_input(FindInput::Text(text));
                    }
                    return;
                }
                Action::QueueCommand | Action::Ask | Action::Settings | Action::Cheatsheet => self.close_find(),
                _ => {}
            }
        }
        if action != Action::Paste {
            self.clear_banner();
        }
        self.run_action(action);
    }

    /// Creates the config file from the template if needed, then opens it in the text editor.
    fn open_config(&mut self) {
        let Some(path) = self.config_path.clone() else { return };
        if !path.exists() {
            let made = path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| std::fs::write(&path, config::TEMPLATE));
            if let Err(e) = made {
                self.show_notice(format!("Could not create {}: {e}", path.display()));
                return;
            }
        }
        open_path(&path, true);
        self.show_notice("Editing settings: save, then come back to this window".into());
    }

    fn run_action(&mut self, action: Action) {
        match action {
            Action::NewTab => self.new_tab(),
            Action::ClosePane => {
                if let Some(id) = self.tabs.get(self.active).map(|t| t.focused) {
                    self.ask_close(vec![id]);
                }
            }
            Action::NextTab | Action::PrevTab => {
                let n = self.tabs.len();
                self.active = if action == Action::NextTab { (self.active + 1) % n } else { (self.active + n - 1) % n };
                self.tab_changed();
            }
            Action::SelectTab(i) if i < self.tabs.len() => {
                self.active = i;
                self.tab_changed();
            }
            Action::SelectTab(_) => {}
            Action::SplitRight => self.split(true),
            Action::SplitDown => self.split(false),
            Action::Focus(dir) => {
                let area = self.content_area();
                let tab = &mut self.tabs[self.active];
                if let Some(next) = layout::neighbour(&tab.root.rects(area), tab.focused, dir) {
                    tab.focused = next;
                    self.force_redraw = true;
                    self.request_redraw();
                }
            }
            Action::Copy => self.run_copy(),
            Action::Paste => {
                let text = self.clipboard.as_mut().and_then(|c| c.get_text().ok());
                if let Some(text) = text {
                    self.paste(text);
                }
            }
            Action::Find | Action::FindOlder | Action::FindNewer if !self.finding() => {
                if let Some(pane) = self.tabs.get(self.active).map(|t| t.focused) {
                    self.preedit.clear();
                    self.find = Some(Find { pane, text: String::new(), state: FindState::default() });
                    self.request_redraw();
                }
            }
            Action::Find => {}
            Action::FindOlder => self.find_input(FindInput::Older),
            Action::FindNewer => self.find_input(FindInput::Newer),
            Action::ZoomIn => self.set_font(self.font_px + 2.0),
            Action::ZoomOut => self.set_font((self.font_px - 2.0).max(6.0)),
            Action::ZoomReset => self.set_font((self.config.font_pt * self.window().scale_factor() as f32).round()),
            Action::PageUp | Action::PageDown => {
                if let Some(p) = self.focused_pane() {
                    let page = p.rows as isize - 1;
                    p.term.scroll_viewport(if action == Action::PageUp { -page } else { page });
                }
                self.request_redraw();
            }
            Action::QueueCommand => {
                if let Some(id) = self.tabs.get(self.active).map(|t| t.focused) {
                    self.clear_banner();
                    self.preedit.clear();
                    self.prompt = Some(Prompt::queue(id));
                    self.request_redraw();
                }
            }
            Action::ClearQueue => {
                if let Some(p) = self.focused_pane() {
                    p.queue.clear();
                }
                self.request_redraw();
            }
            Action::NextTheme => {
                let next = config::next_theme(&self.theme, &self.themes.names());
                self.set_theme(next);
            }
            Action::Settings => self.open_settings(),
            Action::OpenConfig => self.open_config(),
            Action::OpenThemes => {
                if let Some(dir) = themes_dir(self.config_path.as_deref()) {
                    let _ = std::fs::create_dir_all(&dir);
                    open_path(&dir, false);
                }
            }
            Action::ReloadConfig => self.reload_config(true),
            Action::Ask => {
                if let Some(id) = self.tabs.get(self.active).map(|t| t.focused) {
                    self.clear_banner();
                    self.preedit.clear();
                    self.prompt = Some(Prompt { pane: id, text: String::new(), ask: Some(Ask { step: AskStep::Typing, id: 0 }) });
                    self.request_redraw();
                }
            }
            Action::Cheatsheet => {
                self.prompt = None;
                self.cheatsheet = true;
                self.request_redraw();
            }
            Action::Quit => self.ask_close(self.panes.keys().copied().collect()),
        }
    }

    fn run_copy(&mut self) {
        let text = self.focused_pane().and_then(|p| p.term.selection_text());
        if let (Some(text), Some(cb)) = (text, &mut self.clipboard) {
            let _ = cb.set_text(text);
        }
    }

    fn set_font(&mut self, px: f32) {
        self.font_px = px;
        self.gpu.as_mut().unwrap().renderer.set_font_size(px);
        self.layout_dirty = true;
        self.force_redraw = true;
        self.request_redraw();
    }

    /// Multi-line text into a program without bracketed paste can run commands, so that case
    /// asks first: a second paste confirms, any other key cancels.
    fn paste(&mut self, text: String) {
        let confirm = self.config.confirm_paste;
        let Some(pane) = self.focused_pane() else { return };
        if confirm && pane.term.paste_needs_confirmation(&text) {
            let confirmed = self.banner.is_some() && self.pending_paste.as_deref() == Some(text.as_str());
            if !confirmed {
                let lines = text.lines().count();
                self.pending_paste = Some(text);
                self.banner = Some(format!("Paste {lines} line(s) that may run as commands? Paste again to confirm, any other key cancels."));
                self.layout_dirty = true;
                self.request_redraw();
                return;
            }
            self.clear_banner();
        }
        let Some(pane) = self.focused_pane() else { return };
        pane.term.scroll_to_bottom();
        pane.line.invalidate();
        let bytes = pane.term.encode_paste(&text);
        pane.session.write(bytes);
        self.request_redraw();
    }

    fn clear_banner(&mut self) {
        if self.banner.take().is_some() {
            self.pending_paste = None;
            self.pending_close = None;
            self.layout_dirty = true;
            self.request_redraw();
        }
    }

    fn key_mods(m: ModifiersState) -> u16 {
        let mut out = 0;
        for (on, bit) in [(m.shift_key(), mods::SHIFT), (m.control_key(), mods::CTRL), (m.alt_key(), mods::ALT), (m.super_key(), mods::SUPER)] {
            if on {
                out |= bit;
            }
        }
        out
    }

    /// A key on its way to the program in the focused pane.
    fn send_key(&mut self, input: &KeyInput) {
        let Some(id) = self.tabs.get(self.active).map(|tab| tab.focused) else { return };
        let Some(pane) = self.panes.get_mut(&id) else { return };
        let mut bytes = pane.term.encode_key(input);
        if !bytes.is_empty() && self.nextcmd.is_some() {
            if self.config.nextcmd && self.preedit.is_empty() && pane.session.shell_idle() == Some(true) {
                pane.line.edit(&mut bytes);
                pane.line.request(id, &self.nextcmd);
                if bytes.is_empty() { self.request_redraw(); return; }
            } else {
                pane.line.invalidate();
            }
        }
        if !bytes.is_empty() {
            pane.term.clear_selection();
            pane.term.scroll_to_bottom();
            pane.session.write(bytes);
            self.blink_on = true;
            self.next_blink = Instant::now() + BLINK;
            self.request_redraw();
        }
    }

    /// The address at a cell: a program's own link first, else one written as plain text.
    fn link_at(&self, id: PaneId, cell: (u16, u16)) -> Option<String> {
        let term = &self.panes.get(&id)?.term;
        term.hyperlink_at(cell).or_else(|| term.url_at(cell))
    }

    /// Types a dropped file's path, quoted for the shell.
    fn drop_file(&mut self, path: &Path) {
        let text = shell_integration::quote(&path.to_string_lossy()) + " ";
        if self.prompt.is_some() {
            self.prompt_input(PromptInput::Paste(text));
        } else if self.settings.is_none() {
            self.paste(text);
        }
    }

    fn pane_at(&self, x: f32, y: f32) -> Option<(PaneId, (u16, u16))> {
        let m = self.gpu.as_ref()?.renderer.metrics();
        let pad = self.pad_px as f32;
        for id in self.tabs.get(self.active)?.root.panes() {
            let p = self.panes.get(&id)?;
            let r = p.rect;
            if x >= r.x as f32 && y >= r.y as f32 && x < (r.x + r.w) as f32 && y < (r.y + r.h) as f32 {
                // The padding belongs to the nearest cell.
                let col = ((x - r.x as f32 - pad).max(0.0) as u32 / m.width).min(p.cols as u32 - 1) as u16;
                let row = ((y - r.y as f32 - pad).max(0.0) as u32 / m.height).min(p.rows as u32 - 1) as u16;
                return Some((id, (col, row)));
            }
        }
        None
    }

    /// Sends a mouse event to the program if it wants one. Shift always keeps the mouse for
    /// selection, the usual escape hatch from full-screen programs.
    fn report_mouse(&mut self, id: PaneId, action: MouseAction, button: Option<MouseButton>) -> bool {
        let m = self.gpu.as_ref().unwrap().renderer.metrics();
        let any = self.pressed != 0;
        let (px, modifiers) = (self.mouse_px, Self::key_mods(self.mods));
        let shift = self.mods.shift_key();
        let pad = self.pad_px;
        let Some(pane) = self.panes.get_mut(&id) else { return false };
        if shift || !pane.term.mouse_tracking() {
            return false;
        }
        let (ox, oy) = ((pane.rect.x + pad) as f32, (pane.rect.y + pad) as f32);
        let input = MouseInput { action, button, mods: modifiers, x: (px.0 - ox).max(0.0), y: (px.1 - oy).max(0.0), any_button_pressed: any };
        let bytes = pane.term.encode_mouse(&input, (pane.cols as u32 * m.width, pane.rows as u32 * m.height), (m.width, m.height));
        pane.session.write(bytes);
        true
    }

    fn mouse_button(&mut self, state: ElementState, button: MouseButton) {
        let (x, y) = self.mouse_px;
        if state == ElementState::Pressed && button == 1 {
            if let Some(hit) = self.chrome_hit(x, y) {
                self.chrome_click(hit);
                return;
            }
            // A click anywhere else closes the queue popover, as a popover does.
            if self.prompt.take().is_some() {
                self.request_redraw();
            }
        }
        let hit = self.pane_at(x, y);
        match state {
            ElementState::Pressed => {
                self.pressed |= 1 << button;
                let Some((id, cell)) = hit else { return };
                self.tabs[self.active].focused = id;
                self.force_redraw = true;
                self.request_redraw();
                if self.report_mouse(id, MouseAction::Press, Some(button)) || button != 1 {
                    return;
                }
                if (self.mods.super_key() || (self.mods.control_key() && !cfg!(target_os = "macos")))
                    && let Some(uri) = self.link_at(id, cell)
                {
                    open_link(&uri);
                    return;
                }
                let now = Instant::now();
                let clicks = match self.last_click {
                    Some((t, p, c, n)) if now - t < DOUBLE_CLICK && p == id && c == cell => n % 3 + 1,
                    _ => 1,
                };
                self.last_click = Some((now, id, cell, clicks));
                let pane = self.panes.get_mut(&id).unwrap();
                pane.term.clear_selection();
                match clicks {
                    2 => pane.term.select_word(cell),
                    3 => pane.term.select_line(cell),
                    _ => self.drag = Some(Drag { pane: id, start: cell, moved: false }),
                }
            }
            ElementState::Released => {
                self.pressed &= !(1 << button);
                if self.drag.take().is_some_and(|d| d.moved) && self.config.copy_on_select {
                    self.run_copy();
                }
                if let Some((id, _)) = hit {
                    self.report_mouse(id, MouseAction::Release, Some(button));
                }
            }
        }
    }

    fn mouse_moved(&mut self, pos: PhysicalPosition<f64>) {
        self.mouse_px = (pos.x as f32, pos.y as f32);
        let hover = self.chrome_hit(pos.x as f32, pos.y as f32).filter(|h| !matches!(h, chrome::Hit::Empty | chrome::Hit::Popover | chrome::Hit::Scrim | chrome::Hit::SettingRow(_)));
        if hover != self.hover {
            self.hover = hover;
            self.request_redraw();
        }
        if let Some(drag) = &mut self.drag {
            let pane_id = drag.pane;
            let start = drag.start;
            if let Some((id, cell)) = self.pane_at(pos.x as f32, pos.y as f32).filter(|(id, _)| *id == pane_id)
                && (cell != start || self.drag.as_ref().unwrap().moved)
            {
                self.drag.as_mut().unwrap().moved = true;
                self.panes.get_mut(&id).unwrap().term.select(start, cell);
                self.request_redraw();
            }
            return;
        }
        if let Some((id, _)) = self.pane_at(pos.x as f32, pos.y as f32) {
            let button = (1..=3).find(|b| self.pressed & (1 << b) != 0);
            self.report_mouse(id, MouseAction::Motion, button);
        }
    }

    fn wheel(&mut self, delta: MouseScrollDelta) {
        let (x, y) = self.mouse_px;
        let Some((id, _)) = self.pane_at(x, y) else { return };
        let m = self.gpu.as_ref().unwrap().renderer.metrics();
        let rows = match delta {
            MouseScrollDelta::LineDelta(_, l) => l,
            MouseScrollDelta::PixelDelta(p) => p.y as f32 / m.height as f32,
        };
        let pane = self.panes.get_mut(&id).unwrap();
        pane.scroll_accum += rows;
        let whole = pane.scroll_accum.trunc();
        pane.scroll_accum -= whole;
        if whole == 0.0 {
            return;
        }
        if pane.term.mouse_tracking() && !self.mods.shift_key() {
            let button = if whole > 0.0 { 4 } else { 5 };
            for _ in 0..whole.abs() as u32 {
                self.report_mouse(id, MouseAction::Press, Some(button));
            }
        } else if pane.term.wheel_sends_arrows() && !self.mods.shift_key() {
            let key = key_from_code(if whole > 0.0 { "ArrowUp" } else { "ArrowDown" }).unwrap_or(0);
            for _ in 0..whole.abs() as u32 {
                let bytes = pane.term.encode_key(&KeyInput { action: KeyAction::Press, key, mods: 0, consumed_mods: 0, text: None, unshifted: 0 });
                pane.session.write(bytes);
            }
        } else {
            pane.term.scroll_viewport(-(whole as isize));
            self.request_redraw();
        }
    }

    fn set_ime_area(&self) {
        let (Some(window), Some(gpu)) = (&self.window, &self.gpu) else { return };
        let Some(pane) = self.tabs.get(self.active).and_then(|t| self.panes.get(&t.focused)) else { return };
        let Some((x, y)) = pane.frame.cursor.pos else { return };
        let m = gpu.renderer.metrics();
        let pad = self.pad_px;
        window.set_ime_cursor_area(PhysicalPosition::new(pane.rect.x + pad + x as u32 * m.width, pane.rect.y + pad + y as u32 * m.height), PhysicalSize::new(m.width, m.height));
    }

    /// Middle of a cell in the focused pane, for scripted mouse input.
    fn cell_px(&self, (col, row): (u16, u16)) -> PhysicalPosition<f64> {
        let m = self.gpu.as_ref().unwrap().renderer.metrics();
        let r = self.tabs.get(self.active).and_then(|t| self.panes.get(&t.focused)).map_or(Rect { x: 0, y: 0, w: 0, h: 0 }, |p| p.rect);
        let pad = self.pad_px;
        PhysicalPosition::new((r.x + pad + col as u32 * m.width + m.width / 2) as f64, (r.y + pad + row as u32 * m.height + m.height / 2) as f64)
    }

    fn expect(&mut self, what: &str, ok: bool, detail: &str) {
        self.report.get_or_insert_with(Default::default).check(what, ok, detail);
        if !ok {
            self.exit_code = 1;
        }
    }

    fn check_screen(&mut self, text: &str, wanted: bool) {
        let screen = self.focused_pane().map(|p| {
            p.term.update_frame(&mut p.frame);
            script::screen_text(&p.frame)
        });
        let screen = screen.unwrap_or_default();
        let ok = screen.contains(text) == wanted;
        let what = if wanted { "contains" } else { "lacks" };
        self.report.get_or_insert_with(Default::default).check(&format!("screen {what} {text:?}"), ok, &screen);
        if !ok {
            self.exit_code = 1;
        }
    }

    fn run_script(&mut self, event_loop: &ActiveEventLoop) {
        while !self.script.is_empty() && Instant::now() >= self.script_at {
            let step = self.script.remove(0);
            match step {
                Step::Wait(ms) => self.script_at = Instant::now() + Duration::from_millis(ms),
                Step::Type(text) => {
                    for ch in text.chars() {
                        let s = ch.to_string();
                        self.send_key(&KeyInput { action: KeyAction::Press, key: 0, mods: 0, consumed_mods: 0, text: Some(&s), unshifted: 0 });
                    }
                }
                Step::Key(code) => {
                    let key = key_from_code(&code).unwrap_or_else(|| panic!("unknown key {code}"));
                    self.send_key(&KeyInput { action: KeyAction::Press, key, mods: 0, consumed_mods: 0, text: None, unshifted: 0 });
                }
                Step::Paste(text) => self.paste(text),
                Step::NewTab => self.run_action(Action::NewTab),
                Step::SplitRight => self.run_action(Action::SplitRight),
                Step::SplitDown => self.run_action(Action::SplitDown),
                Step::NextTab => self.run_action(Action::NextTab),
                Step::ClosePane => self.run_action(Action::ClosePane),
                Step::Zoom(px) => self.set_font(self.font_px + px),
                Step::Resize(w, h) => {
                    let _ = self.window().request_inner_size(PhysicalSize::new(w, h));
                }
                Step::LoseDevice => {
                    self.gpu.as_ref().unwrap().device.destroy();
                    self.force_redraw = true;
                    self.request_redraw();
                }
                Step::Screenshot(path) => self.screenshot(Path::new(&path)),
                Step::Drag(from, to) => {
                    self.mouse_moved(self.cell_px(from));
                    self.mouse_button(ElementState::Pressed, 1);
                    self.mouse_moved(self.cell_px(to));
                    self.mouse_button(ElementState::Released, 1);
                }
                Step::Clicks(cell, n) => {
                    self.mouse_moved(self.cell_px(cell));
                    self.last_click = None;
                    for _ in 0..n {
                        self.mouse_button(ElementState::Pressed, 1);
                        self.mouse_button(ElementState::Released, 1);
                    }
                }
                Step::Wheel(lines) => {
                    self.mouse_moved(self.cell_px((1, 1)));
                    self.wheel(MouseScrollDelta::LineDelta(0.0, lines));
                }
                Step::ExpectSelection(text) => {
                    let got = self.focused_pane().and_then(|p| p.term.selection_text()).unwrap_or_default();
                    self.report.get_or_insert_with(Default::default).check(&format!("selection is {text:?}"), got == text, &format!("got {got:?}"));
                    if got != text {
                        self.exit_code = 1;
                    }
                }
                Step::ExpectLink(cell, want) => {
                    let got = self.tabs.get(self.active).and_then(|t| self.link_at(t.focused, cell));
                    self.expect(&format!("link at {cell:?} is {want:?}"), got == want, &format!("got {got:?}"));
                }
                Step::Drop(path) => self.drop_file(Path::new(&path)),
                Step::Find(input) => self.find_input(input),
                Step::ExpectFind(want) => {
                    // The search advances with each frame.
                    self.redraw();
                    let got = self.find.as_ref().map_or("closed".into(), Self::find_status);
                    self.expect(&format!("find bar shows {want:?}"), got == want, &format!("got {got:?}"));
                }
                Step::CloseWindow => self.ask_close(self.panes.keys().copied().collect()),
                Step::Answer(yes) => self.answer_close(yes),
                Step::ExpectWarning(want) => {
                    let got = self.banner.clone().unwrap_or_default();
                    let ok = if want.is_empty() { got.is_empty() } else { got.contains(&want) };
                    self.expect(&format!("warning {want:?}"), ok, &format!("got {got:?}"));
                }
                Step::ExpectBlink => {
                    let (before, _, ms) = self.report.as_ref().and_then(|r| r.idle_baseline).expect("report-idle first");
                    let draws = self.gpu.as_ref().unwrap().renderer.stats.draws - before;
                    let blinks = ms / BLINK.as_millis() as u64;
                    // Only a focused window blinks, and the user may have moved focus away.
                    let ok = !self.focused_window || (draws + 1 >= blinks && draws <= blinks + 2);
                    self.report.get_or_insert_with(Default::default).check(&format!("blink: {draws} draws in {ms} ms, about {blinks} wanted (window focused: {})", self.focused_window), ok, "");
                    if !ok {
                        self.exit_code = 1;
                    }
                }
                Step::ExpectScreen(text) => self.check_screen(&text, true),
                Step::ExpectNotScreen(text) => self.check_screen(&text, false),
                Step::ExpectPanes(n) => {
                    let got = self.tabs.get(self.active).map_or(0, |t| t.root.panes().len());
                    self.report.get_or_insert_with(Default::default).check(&format!("{n} panes in the active tab"), got == n, &format!("got {got}"));
                    if got != n {
                        self.exit_code = 1;
                    }
                }
                Step::ExpectTabs(n) => {
                    let got = self.tabs.len();
                    self.report.get_or_insert_with(Default::default).check(&format!("{n} tabs"), got == n, &format!("got {got}"));
                    if got != n {
                        self.exit_code = 1;
                    }
                }
                Step::ReportIdleFrames(ms) => {
                    // Draw count across a quiet interval, with the cursor not blinking.
                    let before = self.gpu.as_ref().unwrap().renderer.stats.draws;
                    let report = self.report.get_or_insert_with(Default::default);
                    report.idle_baseline = Some((before, Instant::now(), ms));
                    report.focus_baseline = self.focus_changes;
                    self.script_at = Instant::now() + Duration::from_millis(ms);
                }
                Step::ExpectIdle(limit) => {
                    let (before, _, ms) = self.report.as_ref().and_then(|r| r.idle_baseline).expect("report-idle first");
                    let draws = self.gpu.as_ref().unwrap().renderer.stats.draws - before;
                    // Without a limit, one draw per blink at most; a steady cursor should be zero.
                    // Another window taking focus redraws for real (the cursor turns hollow), so
                    // each focus change adds one allowed draw.
                    let focus = self.focus_changes - self.report.as_ref().map_or(0, |r| r.focus_baseline);
                    let allowed = limit.unwrap_or(ms / BLINK.as_millis() as u64 + 2) + focus;
                    let ok = draws <= allowed;
                    self.report.get_or_insert_with(Default::default).check(&format!("idle: {draws} draws in {ms} ms, {focus} focus changes, at most {allowed} allowed"), ok, "");
                    if !ok {
                        self.exit_code = 1;
                    }
                }
                Step::OpenQueue => self.run_action(Action::QueueCommand),
                Step::OpenAsk => self.run_action(Action::Ask),
                Step::ExpectAsk(want) => {
                    let got = self.prompt.as_ref().and_then(|p| p.ask.as_ref()).map_or("closed".to_string(), |a| match &a.step {
                        AskStep::Typing => "typing".into(),
                        AskStep::Thinking => "thinking".into(),
                        AskStep::Confirm(_) => "confirm".into(),
                        AskStep::Offer(_) => "offer".into(),
                        AskStep::Downloading(..) => "downloading".into(),
                        AskStep::Message(_) => "message".into(),
                    });
                    self.report.get_or_insert_with(Default::default).check(&format!("assistant step {want}"), got == want, &format!("got {got}"));
                    if got != want {
                        self.exit_code = 1;
                    }
                }
                Step::ExpectPromptText(want) => {
                    let got = self.prompt.as_ref().map(|p| p.text.clone()).unwrap_or_default();
                    self.report.get_or_insert_with(Default::default).check(&format!("popover text {want:?}"), got == want, &format!("got {got:?}"));
                    if got != want {
                        self.exit_code = 1;
                    }
                }
                Step::ExpectCheatsheet(open) => {
                    self.report.get_or_insert_with(Default::default).check(&format!("cheatsheet {}", if open { "open" } else { "closed" }), self.cheatsheet == open, "");
                    if self.cheatsheet != open {
                        self.exit_code = 1;
                    }
                }
                Step::Prompt(input) => self.prompt_input(input),
                Step::Queue(text) => {
                    if let Some(id) = self.tabs.get(self.active).map(|t| t.focused) {
                        self.queue_command(id, &text);
                    }
                }
                Step::ExpectQueued(n) => {
                    let got = self.focused_pane().map_or(0, |p| p.queue.len());
                    self.report.get_or_insert_with(Default::default).check(&format!("{n} commands queued"), got == n, &format!("got {got}"));
                    if got != n {
                        self.exit_code = 1;
                    }
                }
                Step::Theme(name) => {
                    assert!(matches!(name.as_str(), "auto" | "default") || self.themes.exists(&name), "unknown theme {name:?}");
                    self.set_theme(name);
                }
                Step::ReloadConfig => self.reload_config(false),
                Step::WriteConfig(key, value) => {
                    let path = self.config_path.clone().expect("write-config needs --config");
                    config::write_key(&path, &key, &value).expect("write config");
                    // File times can be coarse: make sure the change is seen as one.
                    self.config_stamp = None;
                }
                Step::WriteTheme(name, text) => {
                    let dir = themes_dir(self.config_path.as_deref()).expect("write-theme needs --config");
                    std::fs::create_dir_all(&dir).expect("themes folder");
                    std::fs::write(dir.join(name), text).expect("write theme");
                    self.config_stamp = None;
                }
                Step::ExpectConfig(key, value) => {
                    let text = self.config_path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
                    let line = text.lines().find(|l| l.split_once('=').is_some_and(|(k, _)| k.trim() == key)).unwrap_or("").to_string();
                    let ok = line.split_once('=').is_some_and(|(_, v)| v.split(" #").next().unwrap_or("").trim().trim_matches('"') == value);
                    self.report.get_or_insert_with(Default::default).check(&format!("config has {key} = {value}"), ok, &format!("line {line:?}"));
                    if !ok {
                        self.exit_code = 1;
                    }
                }
                Step::Appearance(dark) => {
                    self.dark_appearance = Some(dark);
                    self.apply_theme();
                }
                Step::ExpectTheme(name) => {
                    let got = Themes::effective_name(&self.config, &self.theme, self.dark_appearance);
                    self.report.get_or_insert_with(Default::default).check(&format!("theme is {name:?}"), got == name, &format!("got {got:?}"));
                    if got != name {
                        self.exit_code = 1;
                    }
                }
                Step::Menu(id) => self.menu_command(&id),
                Step::ClickChrome(target) => {
                    use chrome::Hit;
                    let hit = match target.split_once(' ') {
                        Some(("tab", n)) => Hit::Tab(n.parse::<usize>().expect("tab N") - 1),
                        Some(("close", n)) => {
                            // The close button shows on hover.
                            let i = n.parse::<usize>().expect("close N") - 1;
                            self.hover = Some(Hit::Tab(i));
                            Hit::CloseTab(i)
                        }
                        Some(("settings-next", n)) => Hit::SettingNext(n.parse::<usize>().expect("settings-next ROW") - 1),
                        Some(("settings-prev", n)) => Hit::SettingPrev(n.parse::<usize>().expect("settings-prev ROW") - 1),
                        _ => match target.as_str() {
                            "settings-done" => Hit::SettingsDone,
                            "settings-cancel" => Hit::SettingsCancel,
                            "new-tab" => Hit::NewTab,
                            "queue" => Hit::Queue,
                            "terminal" => Hit::Popover, // placeholder, handled below
                            _ => panic!("click-chrome tab N|close N|new-tab|queue|terminal"),
                        },
                    };
                    self.force_redraw = true;
                    self.redraw();
                    let at = if target == "terminal" {
                        let p = self.cell_px((2, 2));
                        (p.x as f32, p.y as f32)
                    } else {
                        self.chrome.area(hit).unwrap_or_else(|| panic!("no {hit:?} on screen")).center()
                    };
                    self.mouse_moved(PhysicalPosition::new(at.0 as f64, at.1 as f64));
                    self.mouse_button(ElementState::Pressed, 1);
                    self.mouse_button(ElementState::Released, 1);
                }
                Step::OpenSettings => self.run_action(Action::Settings),
                Step::SettingsKey(input) => self.settings_input(input),
                Step::ExpectPrompt(open) => {
                    let got = self.prompt.is_some();
                    self.report.get_or_insert_with(Default::default).check(&format!("queue popover {}", if open { "open" } else { "closed" }), got == open, "");
                    if got != open {
                        self.exit_code = 1;
                    }
                }
                Step::Quit => {
                    if let Some(r) = &self.report {
                        r.print();
                    }
                    self.panes.clear();
                    self.tabs.clear();
                    event_loop.exit();
                }
            }
        }
    }
}

/// The visible panes, then the chrome over them. Takes fields rather than `App`, so the
/// renderer can stay mutably borrowed while drawing from this list.
fn draw_list<'a>(panes: &'a HashMap<PaneId, Pane>, overlay: Option<&'a PaneView>, visible: &[PaneId], (width, height): (u32, u32)) -> Vec<(&'a PaneView, PaneRect)> {
    let mut list = vec![];
    for id in visible {
        if let Some(p) = panes.get(id) {
            list.push((&p.view, pixel_rect(p.rect)));
        }
    }
    if let Some(o) = overlay {
        list.push((o, PaneRect { x: 0, y: 0, width, height }));
    }
    list
}

/// The `themes/` folder next to the config file.
fn themes_dir(config_path: Option<&Path>) -> Option<PathBuf> {
    config_path.and_then(Path::parent).map(|d| d.join("themes"))
}

fn config_stamp(config_path: Option<&Path>) -> Option<SystemTime> {
    let dir = themes_dir(config_path);
    let paths: Vec<&Path> = config_path.into_iter().chain(dir.as_deref()).collect();
    themes::newest_mtime(&paths)
}

#[cfg(target_os = "macos")]
fn option_as_alt(config: &config::Config) -> winit::platform::macos::OptionAsAlt {
    if config.option_as_meta { winit::platform::macos::OptionAsAlt::Both } else { winit::platform::macos::OptionAsAlt::None }
}

/// Where macOS keeps SF Mono: inside Terminal.app, not installed for other apps. Read from
/// there at run time when asked for by name; never bundled.
const SF_MONO_DIR: &str = "/System/Applications/Utilities/Terminal.app/Contents/Resources/Fonts";

/// Applies the config's font family and line height, loading SF Mono from the system if
/// that is the family asked for and it isn't installed.
fn set_font_family(renderer: &mut Renderer, config: &config::Config, size_px: f32) {
    let family = config.font_family.as_deref();
    if renderer.set_font(family, config.line_height, size_px) {
        return;
    }
    if family.is_some_and(|f| f.eq_ignore_ascii_case("SF Mono")) {
        for face in ["Regular", "Bold", "RegularItalic", "BoldItalic"] {
            if let Ok(data) = std::fs::read(format!("{SF_MONO_DIR}/SF-Mono-{face}.otf")) {
                renderer.add_font(data);
            }
        }
        if renderer.set_font(family, config.line_height, size_px) {
            return;
        }
    }
    eprintln!("glyphium: font family {:?} not found; using {}", family.unwrap_or(""), renderer.font_family());
}

/// Opens a file in the text editor (`text`) or a folder in the file manager.
fn open_path(path: &Path, text: bool) {
    let mut cmd = if cfg!(target_os = "macos") {
        let mut c = std::process::Command::new("open");
        if text {
            c.arg("-t");
        }
        c
    } else if cfg!(windows) {
        std::process::Command::new("explorer")
    } else {
        std::process::Command::new("xdg-open")
    };
    let _ = cmd.arg(path).spawn();
}

fn open_link(uri: &str) {
    // Terminal output chose this string, so only ever hand on ordinary web and mail links.
    let scheme = uri.split(':').next().unwrap_or("").to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https" | "mailto") {
        eprintln!("glyphium: not opening link with scheme {scheme:?}");
        return;
    }
    let program = if cfg!(target_os = "macos") { "open" } else if cfg!(windows) { "explorer" } else { "xdg-open" };
    let _ = std::process::Command::new(program).arg(uri).spawn();
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        // A first guess from the font size; the grid fits whatever size the window gets.
        let c = &self.config;
        let bar = chrome::height(1, 1.0) as f64;
        let size = LogicalSize::new(c.window_columns as f64 * c.font_pt as f64 * 0.6 + 2.0 * c.padding as f64, c.window_rows as f64 * c.font_pt as f64 * c.line_height as f64 + 2.0 * c.padding as f64 + bar);
        #[allow(unused_mut)]
        let mut attrs = Window::default_attributes().with_title("Glyphium").with_inner_size(size);
        // The title bar is drawn by the app, in the terminal's colours, behind the traffic
        // lights; the window is see-through where the background is translucent.
        #[cfg(target_os = "macos")]
        {
            use winit::platform::macos::WindowAttributesExtMacOS;
            attrs = attrs
                .with_option_as_alt(option_as_alt(&self.config))
                .with_titlebar_transparent(true)
                .with_fullsize_content_view(true)
                .with_title_hidden(true)
                .with_transparent(true)
                .with_blur(self.config.blur);
        }
        let window = Arc::new(event_loop.create_window(attrs).expect("create window"));
        window.set_ime_allowed(true);
        self.dark_appearance = window.theme().map(|t| t == winit::window::Theme::Dark);
        self.window = Some(window);
        self.create_gpu();
        self.apply_theme();
        // Installed after launch, so it replaces nothing winit sets up later.
        #[cfg(target_os = "macos")]
        {
            self.menu = Some(menu::AppMenu::new(&self.themes.list(), &self.theme));
        }
        self.new_tab();
        self.script_at = Instant::now();
        self.request_redraw();
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        let event = match event {
            UserEvent::Menu(id) => return self.menu_command(&id),
            UserEvent::Assist(e) => return self.assist_event(e),
            UserEvent::Ghost(id, seq, text) => {
                if let Some(pane) = self.panes.get_mut(&id) && pane.line.generation == seq {
                    pane.line.ghost = text;
                    self.request_redraw();
                }
                return;
            }
            other => other,
        };
        let _ = event;
        self.wake_pending.store(false, Ordering::SeqCst);
        if self.gpu.as_ref().is_some_and(|g| g.lost.load(Ordering::SeqCst)) {
            self.request_redraw();
        }
        if self.drain_output() {
            self.request_redraw();
        }
        if self.tabs.is_empty() {
            event_loop.exit();
        }
    }

    fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => self.ask_close(self.panes.keys().copied().collect()),
            WindowEvent::DroppedFile(path) => self.drop_file(&path),
            WindowEvent::RedrawRequested => {
                self.redraw();
                self.set_ime_area();
            }
            WindowEvent::Resized(size) => {
                if let Some(gpu) = &mut self.gpu {
                    gpu.config.width = size.width.max(1);
                    gpu.config.height = size.height.max(1);
                    gpu.surface.configure(&gpu.device, &gpu.config);
                }
                self.layout_dirty = true;
                self.force_redraw = true;
                self.request_redraw();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.set_font((self.config.font_pt * scale_factor as f32).round());
            }
            WindowEvent::ThemeChanged(theme) => {
                self.dark_appearance = Some(theme == winit::window::Theme::Dark);
                if self.theme == "auto" {
                    self.apply_theme();
                }
            }
            WindowEvent::Focused(focused) => {
                if focused {
                    // Edits made in another app show up when the user comes back.
                    self.reload_config(false);
                }
                self.focused_window = focused;
                self.focus_changes += 1;
                if let Some(pane) = self.focused_pane() {
                    let bytes = pane.term.encode_focus(focused);
                    pane.session.write(bytes);
                }
                self.force_redraw = true;
                self.request_redraw();
            }
            WindowEvent::ModifiersChanged(m) => self.mods = m.state(),
            WindowEvent::KeyboardInput { event, .. } => {
                let code = match event.physical_key {
                    PhysicalKey::Code(c) => format!("{c:?}"),
                    PhysicalKey::Unidentified(_) => String::new(),
                };
                // Holding a modifier on the way to a shortcut must not answer or cancel anything.
                let modifier = matches!(event.logical_key, Key::Named(NamedKey::Shift | NamedKey::Control | NamedKey::Alt | NamedKey::Super | NamedKey::Meta));
                if self.pending_close.is_some() && event.state == ElementState::Pressed && !modifier && self.shortcut(&code, self.mods).is_none() {
                    // A held key repeats; only a fresh Enter is an answer.
                    if !event.repeat {
                        self.answer_close(event.logical_key == Key::Named(NamedKey::Enter));
                    }
                    return;
                }
                if self.cheatsheet {
                    if event.state == ElementState::Pressed && !modifier {
                        match self.shortcut(&code, self.mods) {
                            Some(a) => self.dispatch(a, false),
                            None => {
                                self.cheatsheet = false;
                                self.request_redraw();
                            }
                        }
                    }
                    return;
                }
                if self.settings.is_some() {
                    if event.state == ElementState::Pressed {
                        match self.shortcut(&code, self.mods) {
                            Some(a @ (Action::Quit | Action::Settings)) => self.dispatch(a, false),
                            Some(_) => {}
                            None => self.settings_key(&event),
                        }
                    }
                    return;
                }
                if self.prompt.is_some() {
                    if event.state == ElementState::Pressed {
                        if self.shortcut(&code, self.mods) == Some(Action::Quit) {
                            self.run_action(Action::Quit);
                            return;
                        }
                        self.prompt_key(&event, &code);
                    }
                    return;
                }
                if event.state == ElementState::Pressed {
                    if self.banner.is_some() && !modifier && self.shortcut(&code, self.mods) != Some(Action::Paste) {
                        self.clear_banner();
                    }
                    if let Some(action) = self.shortcut(&code, self.mods) {
                        self.dispatch(action, false);
                        return;
                    }
                }
                if self.finding() {
                    if event.state == ElementState::Pressed {
                        self.find_key(&event);
                    }
                    return;
                }
                let text = event.text_with_all_modifiers().filter(|t| !t.chars().all(char::is_control));
                let m = Self::key_mods(self.mods);
                // Modifiers that went into producing the text, so the encoder won't report them too.
                let consumed = if text.is_some() { m & (mods::SHIFT | if cfg!(target_os = "macos") { mods::ALT } else { 0 }) } else { 0 };
                let unshifted = match event.key_without_modifiers() {
                    Key::Character(s) => s.chars().next().map_or(0, |c| c as u32),
                    _ => 0,
                };
                let input = KeyInput {
                    action: match (event.state, event.repeat) {
                        (ElementState::Released, _) => KeyAction::Release,
                        (ElementState::Pressed, true) => KeyAction::Repeat,
                        (ElementState::Pressed, false) => KeyAction::Press,
                    },
                    key: key_from_code(&code).unwrap_or(0),
                    mods: m,
                    consumed_mods: consumed,
                    text,
                    unshifted,
                };
                self.send_key(&input);
            }
            WindowEvent::Ime(ime) => match ime {
                Ime::Commit(text) => {
                    self.preedit.clear();
                    if let Some(p) = &mut self.prompt {
                        p.text.extend(text.chars().filter(|c| !c.is_control()));
                    } else if self.finding() {
                        self.find_input(FindInput::Text(text));
                    } else if let Some(pane) = self.focused_pane() {
                        pane.term.scroll_to_bottom();
                        pane.line.invalidate();
                        pane.session.write(text.into_bytes());
                    }
                    self.request_redraw();
                }
                Ime::Preedit(text, _) => {
                    // Composition draws at the pane's cursor; the queue prompt and find bar take commits only.
                    self.preedit = if self.prompt.is_some() || self.find.is_some() { String::new() } else { text };
                    self.request_redraw();
                }
                Ime::Enabled | Ime::Disabled => {}
            },
            WindowEvent::CursorMoved { position, .. } => self.mouse_moved(position),
            WindowEvent::MouseInput { state, button, .. } => {
                let b = match button {
                    winit::event::MouseButton::Left => 1,
                    winit::event::MouseButton::Right => 2,
                    winit::event::MouseButton::Middle => 3,
                    _ => return,
                };
                self.mouse_button(state, b);
            }
            WindowEvent::MouseWheel { delta, .. } => self.wheel(delta),
            _ => {}
        }
    }

    /// Sleeps until the next blink or script step. Blinking is explicit damage: a focused pane
    /// whose cursor does not blink wakes for nothing.
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if !self.script.is_empty() {
            self.run_script(event_loop);
        }
        if self.tabs.is_empty() {
            event_loop.exit();
            return;
        }
        let blinking = self.focused_window && self.tabs.get(self.active).and_then(|t| self.panes.get(&t.focused)).is_some_and(|p| p.frame.cursor.blinking && p.frame.cursor.visible | !self.blink_on);
        let now = Instant::now();
        if blinking && now >= self.next_blink {
            self.blink_on = !self.blink_on;
            self.next_blink = now + BLINK;
            self.request_redraw();
        }
        if self.notice.as_ref().is_some_and(|(_, until)| now >= *until) {
            self.notice = None;
            self.request_redraw();
        }
        // Only a pane with something queued or running from the queue is ever polled, so a
        // terminal with an empty queue still sleeps until real input or output.
        let queue_wake = self.panes.values().any(|p| p.queue.active()).then(|| {
            let enter_due = self.panes.values().filter_map(|p| p.queue.enter_due()).any(|t| now >= t);
            if now >= self.next_queue_poll || enter_due {
                self.poll_queues();
                self.next_queue_poll = now + queue::POLL;
            }
            // A typed command's Enter may be due sooner than the next poll.
            self.panes.values().filter_map(|p| p.queue.enter_due()).fold(self.next_queue_poll, Instant::min)
        });
        let wakes = [(!self.script.is_empty()).then_some(self.script_at), blinking.then_some(self.next_blink), queue_wake, self.notice.as_ref().map(|(_, t)| *t)];
        event_loop.set_control_flow(match wakes.into_iter().flatten().min() {
            Some(t) => ControlFlow::WaitUntil(t),
            None => ControlFlow::Wait,
        });
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut profile = Profile::default();
    let mut script_steps = vec![];
    let mut config_flag = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-e" => {
                profile.command = args.get(i + 1).cloned();
                profile.args = args.get(i + 2..).map(<[String]>::to_vec).unwrap_or_default();
                break;
            }
            "--script" => {
                i += 1;
                let path = args.get(i).expect("--script FILE");
                script_steps = script::parse(&std::fs::read_to_string(path).expect("read script"));
            }
            "--config" => {
                i += 1;
                config_flag = Some(args.get(i).expect("--config FILE").into());
            }
            "--version" => {
                println!("glyphium {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            other => {
                eprintln!("usage: glyphium [--config FILE] [--script FILE] [-e COMMAND [ARGS...]]\nunknown argument: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    if profile.cwd.is_none() {
        profile.cwd = std::env::var_os("HOME").map(Into::into);
    }
    let mut builder = EventLoop::<UserEvent>::with_user_event();
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::EventLoopBuilderExtMacOS;
        builder.with_default_menu(false);
    }
    let event_loop = builder.build().expect("event loop");
    let proxy = event_loop.create_proxy();
    #[cfg(target_os = "macos")]
    {
        let proxy = proxy.clone();
        muda::MenuEvent::set_event_handler(Some(move |e: muda::MenuEvent| {
            let _ = proxy.send_event(UserEvent::Menu(e.id.0.clone()));
        }));
    }
    let mut app = App::new(proxy, profile, config::path(config_flag), script_steps);
    event_loop.run_app(&mut app).expect("event loop");
    // process::exit skips destructors, so stop an engine server the assistant started.
    app.assistant.shutdown();
    std::process::exit(app.exit_code);
}
