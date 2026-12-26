//! The desktop app: one window that hides in the tray.

use std::cell::{Cell, OnceCell, RefCell};
use std::io;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::time::Instant;

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::{CreateSolidBrush, DeleteObject, HBRUSH, HDC};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    SetFocus, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::draw::{self, Fonts, Layout, Painter, Theme};
use crate::engine::{Engine, PORT};
use crate::system::{self, wide};
use crate::view::{View, rate};

// Shared with the Python version, so only one of the two runs at a time and
// starting either shows the one that is running.
const MUTEX: &str = r"Local\dualnet.app";
const CLASS: &str = "dualnet.tray";
const WM_TRAY: u32 = WM_APP + 1;
const WM_SHOW: u32 = WM_APP + 2;

const SWITCH: usize = 101;
const AUTOSTART: usize = 102;
const STYLE: u32 = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;

// Icon numbers in the .exe, from build.rs.
const ICON_ON: u16 = 1;
const ICON_OFF: u16 = 2;

// Tray menu entries. 0 means the menu was closed.
const MENU_OPEN: i32 = 1;
const MENU_TOGGLE: i32 = 2;
const MENU_QUIT: i32 = 3;

thread_local! {
    static APP: OnceCell<App> = const { OnceCell::new() };
}

/// Everything is behind a Cell because Windows calls back into the window
/// procedure while an earlier call is still running, for example during a menu.
/// Borrows must therefore end before any call that sends messages.
struct App {
    window: HWND,
    switch: HWND,
    autostart: HWND,
    engine: RefCell<Engine>,
    view: RefCell<View>,
    fonts: RefCell<Fonts>,
    dpi: Cell<u32>,
    layout: Cell<Option<Layout>>,
    theme: Cell<&'static Theme>,
    background: Cell<HBRUSH>,
    ticked: Cell<Instant>,
    /// Icon number and text last given to the tray.
    tray: RefCell<(u16, String)>,
    /// Explorer broadcasts this when the taskbar is new and needs our icon again.
    taskbar_created: u32,
}

/// Runs until the user quits. `hidden` starts in the tray.
pub fn run(hidden: bool) -> io::Result<()> {
    if !claim_single_instance() {
        return Ok(());
    }
    let main_thread = std::thread::current().id();
    std::panic::set_hook(Box::new(move |info| {
        system::log(&format!("crash: {info}"));
        if std::thread::current().id() == main_thread {
            let _ = system::restore_proxy();
        }
    }));

    let app = App::create()?;
    APP.with(|cell| {
        let _ = cell.set(app);
        let app = cell.get().expect("just set");
        app.start();
        if !hidden {
            app.show();
        }
    });
    let mut message: MSG = unsafe { zeroed() };
    while unsafe { GetMessageW(&mut message, null_mut(), 0, 0) } > 0 {
        let dialog = unsafe { GetAncestor(message.hwnd, GA_ROOT) };
        unsafe {
            // Gives the two controls Tab and Space.
            if IsDialogMessageW(dialog, &message) == 0 {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }
    system::restore_proxy()
}

/// False when another copy runs. That copy is asked to show its window.
fn claim_single_instance() -> bool {
    unsafe {
        // Held until the process ends.
        CreateMutexW(null(), 0, wide(MUTEX).as_ptr());
        if GetLastError() != ERROR_ALREADY_EXISTS {
            return true;
        }
        let window = FindWindowW(wide(CLASS).as_ptr(), null());
        if !window.is_null() {
            let mut process = 0;
            GetWindowThreadProcessId(window, &mut process);
            AllowSetForegroundWindow(process);
            PostMessageW(window, WM_SHOW, 0, 0);
        }
    }
    false
}

unsafe extern "system" fn procedure(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let handled = APP.with(|app| {
        let app = app.get().filter(|app| app.window == window)?;
        app.handle(message, wparam, lparam)
    });
    handled.unwrap_or_else(|| unsafe { DefWindowProcW(window, message, wparam, lparam) })
}

fn low(value: usize) -> usize {
    value & 0xffff
}

fn resource(number: u16) -> *const u16 {
    number as usize as *const u16
}

fn load_icon(number: u16, size: i32) -> HICON {
    unsafe {
        LoadImageW(GetModuleHandleW(null()), resource(number), IMAGE_ICON, size, size, 0).cast()
    }
}

impl App {
    fn create() -> io::Result<Self> {
        let failed = |window: HWND| match window.is_null() {
            true => Err(io::Error::last_os_error()),
            false => Ok(window),
        };
        unsafe {
            // Loads the themed button class, which can be drawn by its owner.
            InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: ICC_STANDARD_CLASSES,
            });
            let instance = GetModuleHandleW(null());
            let class_name = wide(CLASS);
            let mut class: WNDCLASSEXW = zeroed();
            class.cbSize = size_of::<WNDCLASSEXW>() as u32;
            class.lpfnWndProc = Some(procedure);
            class.hInstance = instance;
            class.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
            class.lpszClassName = class_name.as_ptr();
            RegisterClassExW(&class);

            let window = failed(CreateWindowExW(
                0,
                class_name.as_ptr(),
                wide("dualnet").as_ptr(),
                STYLE,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                480,
                380,
                null_mut(),
                null_mut(),
                instance,
                null(),
            ))?;
            let control = |id: usize, label: &str| {
                failed(CreateWindowExW(
                    0,
                    wide("BUTTON").as_ptr(),
                    wide(label).as_ptr(),
                    WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_CHECKBOX as u32,
                    0,
                    0,
                    0,
                    0,
                    window,
                    id as HMENU,
                    instance,
                    null(),
                ))
            };
            let theme = Theme::current();
            let dpi = GetDpiForWindow(window);
            Ok(Self {
                window,
                switch: control(SWITCH, "dualnet")?,
                autostart: control(AUTOSTART, "Start with Windows")?,
                engine: RefCell::new(Engine::new(PORT, true)?),
                view: RefCell::default(),
                fonts: RefCell::new(Fonts::new(dpi)),
                dpi: Cell::new(dpi),
                layout: Cell::new(None),
                theme: Cell::new(theme),
                background: Cell::new(CreateSolidBrush(draw::colorref(theme.surface))),
                ticked: Cell::new(Instant::now()),
                tray: RefCell::default(),
                taskbar_created: RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
            })
        }
    }

    fn start(&self) {
        self.apply_theme();
        set_checked(self.autostart, system::autostart());
        if system::was_enabled() {
            self.set_enabled(true);
        } else if let Err(e) = system::restore_proxy() {
            system::log(&format!("proxy not restored: {e}")); // after a crash
        }
        self.tick();
        self.refresh();
        self.notify(NIM_ADD);
        unsafe { SetTimer(self.window, 1, 1000, None) };
    }

    // ── State ───────────────────────────────────────────────────────────────

    fn set_enabled(&self, on: bool) {
        let result = {
            let mut engine = self.engine.borrow_mut();
            if on { engine.start() } else { engine.stop() }
        };
        {
            let mut view = self.view.borrow_mut();
            view.on = self.engine.borrow().is_on();
            view.error = match result {
                Ok(()) => String::new(),
                Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
                    format!("Port {PORT} is in use")
                }
                Err(e) => {
                    system::log(&format!("switching failed: {e}"));
                    e.to_string()
                }
            };
        }
        system::remember_enabled(on);
        self.refresh();
    }

    fn toggle(&self) {
        let on = self.engine.borrow().is_on();
        self.set_enabled(!on);
    }

    fn tick(&self) {
        let now = Instant::now();
        let elapsed = now - self.ticked.replace(now);
        let links = self.engine.borrow().pool.links();
        self.view.borrow_mut().tick(&links, elapsed);
        self.arrange();
        self.update_tray();
        draw::redraw(self.window, None);
    }

    // ── Window ──────────────────────────────────────────────────────────────

    /// Shows the current state everywhere: window, controls, icons and tray.
    fn refresh(&self) {
        self.arrange();
        let on = self.view.borrow().on;
        set_checked(self.switch, on);
        let number = if on { ICON_ON } else { ICON_OFF };
        for (which, metric) in [(ICON_SMALL, SM_CXSMICON), (ICON_BIG, SM_CXICON)] {
            unsafe {
                let size = GetSystemMetricsForDpi(metric, self.dpi.get());
                let icon = load_icon(number, size);
                let old = SendMessageW(self.window, WM_SETICON, which as usize, icon as isize);
                DestroyIcon(old as HICON);
            }
        }
        self.update_tray();
        draw::redraw(self.window, None);
        draw::redraw(self.switch, None);
        draw::redraw(self.autostart, None);
    }

    /// Fits the window to its content, if that changed.
    fn arrange(&self) {
        let layout = Layout::new(&self.view.borrow(), self.dpi.get());
        if self.layout.replace(Some(layout)) == Some(layout) {
            return;
        }
        let mut outer = layout.window();
        let flags = SWP_NOZORDER | SWP_NOACTIVATE;
        unsafe {
            AdjustWindowRectExForDpi(&mut outer, STYLE, 0, 0, self.dpi.get());
            let (width, height) = (outer.right - outer.left, outer.bottom - outer.top);
            SetWindowPos(self.window, null_mut(), 0, 0, width, height, flags | SWP_NOMOVE);
            for (control, r) in
                [(self.switch, layout.switch()), (self.autostart, layout.autostart())]
            {
                let (width, height) = (r.right - r.left, r.bottom - r.top);
                SetWindowPos(control, null_mut(), r.left, r.top, width, height, flags);
            }
        }
    }

    fn painter<'a>(&self, hdc: HDC, fonts: &'a Fonts) -> Painter<'a> {
        let layout = Layout::new(&self.view.borrow(), self.dpi.get());
        Painter { hdc, theme: self.theme.get(), fonts, layout }
    }

    fn apply_theme(&self) {
        let theme = Theme::current();
        self.theme.set(theme);
        let dark = i32::from(theme.dark);
        unsafe {
            let brush = CreateSolidBrush(draw::colorref(theme.surface));
            DeleteObject(self.background.replace(brush));
            DwmSetWindowAttribute(
                self.window,
                DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
                (&raw const dark).cast(),
                size_of::<i32>() as u32,
            );
        }
    }

    fn show(&self) {
        unsafe {
            ShowWindow(self.window, SW_SHOWNORMAL);
            SetForegroundWindow(self.window);
        }
    }

    fn quit(&self) {
        if let Err(e) = self.engine.borrow_mut().stop() {
            system::log(&format!("proxy not restored: {e}"));
        }
        self.notify(NIM_DELETE);
        unsafe { DestroyWindow(self.window) };
    }

    /// Follows the pointer over the graph. None when it left the window.
    fn point_at(&self, position: Option<(i32, i32)>) {
        let area = Layout::new(&self.view.borrow(), self.dpi.get()).graph();
        let pointer = position
            .filter(|&(x, y)| {
                (area.left..area.right).contains(&x) && (area.top..area.bottom).contains(&y)
            })
            .map(|(x, _)| (x - area.left) as f32 / (area.right - area.left) as f32);
        if self.view.borrow().pointer != pointer {
            self.view.borrow_mut().pointer = pointer;
            draw::redraw(self.window, Some(&area));
        }
    }

    // ── Tray ────────────────────────────────────────────────────────────────

    fn update_tray(&self) {
        let now = {
            let view = self.view.borrow();
            let (icon, state) = if view.on { (ICON_ON, "on") } else { (ICON_OFF, "off") };
            let total = view.total();
            let (down, up) = (rate(total.down), rate(total.up));
            (icon, format!("dualnet {state}  ↓ {down}  ↑ {up}"))
        };
        if *self.tray.borrow() != now {
            *self.tray.borrow_mut() = now;
            self.notify(NIM_MODIFY);
        }
    }

    fn notify(&self, action: u32) {
        let (number, tip) = self.tray.borrow().clone();
        let icon = load_icon(number, unsafe { GetSystemMetrics(SM_CXSMICON) });
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.window,
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_TRAY,
            hIcon: icon,
            ..Default::default()
        };
        // Leaves the last unit as the terminator.
        let end = data.szTip.len() - 1;
        for (to, from) in data.szTip[..end].iter_mut().zip(tip.encode_utf16()) {
            *to = from;
        }
        unsafe {
            Shell_NotifyIconW(action, &data);
            DestroyIcon(icon); // the shell keeps its own copy
        }
    }

    fn menu(&self) {
        let toggle = if self.engine.borrow().is_on() { "Turn off" } else { "Turn on" };
        let choice = unsafe {
            let menu = CreatePopupMenu();
            AppendMenuW(menu, MF_STRING, MENU_OPEN as usize, wide("Open").as_ptr());
            AppendMenuW(menu, MF_STRING, MENU_TOGGLE as usize, wide(toggle).as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            AppendMenuW(menu, MF_STRING, MENU_QUIT as usize, wide("Quit").as_ptr());
            let mut at = POINT { x: 0, y: 0 };
            GetCursorPos(&mut at);
            SetForegroundWindow(self.window); // so a click elsewhere closes it
            let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON;
            let choice = TrackPopupMenu(menu, flags, at.x, at.y, 0, self.window, null());
            PostMessageW(self.window, WM_NULL, 0, 0);
            DestroyMenu(menu);
            choice
        };
        match choice {
            MENU_OPEN => self.show(),
            MENU_TOGGLE => self.toggle(),
            MENU_QUIT => self.quit(),
            _ => {}
        }
    }

    // ── Messages ────────────────────────────────────────────────────────────

    /// None hands the message to Windows.
    fn handle(&self, message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        match message {
            WM_TIMER => self.tick(),
            WM_ERASEBKGND => return Some(1), // WM_PAINT covers everything
            WM_PAINT => {
                let area = Layout::new(&self.view.borrow(), self.dpi.get()).window();
                draw::paint(self.window, &area, |hdc| {
                    let fonts = self.fonts.borrow();
                    self.painter(hdc, &fonts).window(&self.view.borrow());
                });
            }
            WM_COMMAND if lparam != 0 && wparam >> 16 == BN_CLICKED as usize => match low(wparam) {
                SWITCH => self.toggle(),
                AUTOSTART => {
                    if let Err(e) = system::set_autostart(!system::autostart()) {
                        system::log(&format!("startup entry not changed: {e}"));
                    }
                    set_checked(self.autostart, system::autostart());
                }
                _ => {}
            },
            WM_NOTIFY => return self.draw_control(lparam),
            WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => return Some(self.background.get() as LRESULT),
            WM_SETCURSOR if wparam as HWND == self.switch => unsafe {
                SetCursor(LoadCursorW(null_mut(), IDC_HAND));
                return Some(1);
            },
            WM_MOUSEMOVE => {
                let (x, y) = (lparam as i16, (lparam >> 16) as i16);
                self.point_at(Some((x.into(), y.into())));
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: self.window,
                    dwHoverTime: 0,
                };
                unsafe { TrackMouseEvent(&mut track) };
            }
            WM_MOUSELEAVE => self.point_at(None),
            WM_SETFOCUS => unsafe {
                SetFocus(self.switch);
            },
            WM_DPICHANGED => {
                let dpi = low(wparam) as u32;
                self.dpi.set(dpi);
                *self.fonts.borrow_mut() = Fonts::new(dpi);
                let place = unsafe { &*(lparam as *const RECT) };
                let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
                unsafe {
                    SetWindowPos(self.window, null_mut(), place.left, place.top, 0, 0, flags);
                }
                self.refresh();
            }
            WM_SETTINGCHANGE => {
                if Theme::current().dark != self.theme.get().dark {
                    self.apply_theme();
                    self.refresh();
                }
                return None;
            }
            WM_TRAY => match low(lparam as usize) as u32 {
                WM_LBUTTONUP => self.show(),
                WM_RBUTTONUP => self.menu(),
                _ => {}
            },
            WM_SHOW => self.show(),
            WM_CLOSE => unsafe {
                ShowWindow(self.window, SW_HIDE);
            },
            WM_ENDSESSION if wparam != 0 => {
                let _ = system::restore_proxy();
            }
            WM_DESTROY => unsafe { PostQuitMessage(0) },
            _ if message == self.taskbar_created => self.notify(NIM_ADD),
            _ => return None,
        }
        Some(0)
    }

    /// The switch and the checkbox are real buttons, so they work with the
    /// keyboard and screen readers. Only their looks are ours.
    fn draw_control(&self, lparam: LPARAM) -> Option<LRESULT> {
        let header = unsafe { &*(lparam as *const NMHDR) };
        if header.code != NM_CUSTOMDRAW {
            return None;
        }
        let control = unsafe { &*(lparam as *const NMCUSTOMDRAW) };
        // Skipping the default at any earlier stage would skip this one too.
        if control.dwDrawStage != CDDS_PREPAINT {
            return Some(CDRF_DODEFAULT as LRESULT);
        }
        let cues = CDIS_FOCUS | CDIS_SHOWKEYBOARDCUES;
        let focused = control.uItemState & cues == cues;
        let checked = unsafe { SendMessageW(header.hwndFrom, BM_GETCHECK, 0, 0) } != 0;
        draw::buffered(control.hdc, &control.rc, |hdc| {
            let fonts = self.fonts.borrow();
            let painter = self.painter(hdc, &fonts);
            if header.hwndFrom == self.switch {
                painter.switch(&control.rc, checked, focused);
            } else {
                painter.checkbox(&control.rc, "Start with Windows", checked, focused);
            }
        });
        Some(CDRF_SKIPDEFAULT as LRESULT)
    }
}

fn set_checked(control: HWND, checked: bool) {
    unsafe { SendMessageW(control, BM_SETCHECK, checked.into(), 0) };
}
