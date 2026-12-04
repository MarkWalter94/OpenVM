//! Notification area icon (backlog item 17), Windows only.
//!
//! A hidden window on its own thread owns the icon (`Shell_NotifyIconW`):
//! the tooltip and the menu list the running VMs ([`monitor::Snapshot`]);
//! a click on a VM line, a double click on the icon or a click on a
//! notification sends an [`Event`] to the UI thread, which brings the main
//! window back and opens the live console (or the AI Workspace page).
//! Notifications are shell balloons, shown by Windows 10 and 11 as toasts.
//! On other hosts [`Tray::start`] returns `None`.

use std::sync::mpsc;

use crate::monitor::{Notice, Snapshot, Target};

/// What the user chose from the icon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event(pub Target);

/// Handle of the icon; dropping it removes the icon.
pub struct Tray {
    #[cfg(windows)]
    inner: native::Handle,
    events: mpsc::Receiver<Event>,
}

impl std::fmt::Debug for Tray {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tray").finish_non_exhaustive()
    }
}

impl Tray {
    /// Adds the icon. `wake` is called after each event (repaint of the UI).
    pub fn start(wake: impl Fn() + Send + 'static) -> Option<Self> {
        let (tx, events) = mpsc::channel();
        #[cfg(windows)]
        {
            match native::Handle::start(tx, Box::new(wake)) {
                Ok(inner) => {
                    crate::diag::log("notification area icon added");
                    Some(Self { inner, events })
                }
                Err(step) => {
                    crate::diag::log(&format!("notification area icon unavailable: {step}"));
                    None
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (tx, wake);
            let _ = &events;
            None
        }
    }

    /// New content for the tooltip and the menu.
    pub fn set(&self, snapshot: &Snapshot) {
        #[cfg(windows)]
        self.inner.set(snapshot.clone());
        #[cfg(not(windows))]
        let _ = snapshot;
    }

    /// Shows a notification.
    pub fn notify(&self, notice: &Notice) {
        #[cfg(windows)]
        self.inner.notify(notice.clone());
        #[cfg(not(windows))]
        let _ = notice;
    }

    /// Next event chosen by the user, if any.
    pub fn try_event(&self) -> Option<Event> {
        self.events.try_recv().ok()
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod native {
    use std::{
        cell::RefCell,
        sync::{Arc, Mutex, mpsc},
        thread::JoinHandle,
    };

    use windows::{
        Win32::{
            Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
            System::LibraryLoader::GetModuleHandleW,
            UI::{
                Shell::{
                    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_INFO, NIM_ADD,
                    NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_BALLOONUSERCLICK, NIN_SELECT,
                    NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
                },
                WindowsAndMessaging::{
                    AppendMenuW, CW_USEDEFAULT, CreateIcon, CreatePopupMenu, CreateWindowExW,
                    DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW,
                    GetCursorPos, GetMessageW, GetSystemMetrics, HICON, MF_GRAYED, MF_SEPARATOR,
                    MF_STRING, MSG, PostMessageW, PostQuitMessage, RegisterClassW,
                    RegisterWindowMessageW, SM_CXSMICON, SetForegroundWindow, TPM_NONOTIFY,
                    TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage,
                    WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY,
                    WM_LBUTTONDBLCLK, WM_NULL, WNDCLASSW, WS_OVERLAPPED,
                },
            },
        },
        core::{PCWSTR, w},
    };

    use super::Event;
    use crate::monitor::{Notice, Snapshot, Target};

    const ICON_ID: u32 = 1;
    /// Keyboard selection of the icon (`NIN_SELECT | NINF_KEY`), not in the
    /// bindings.
    const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
    /// Shell callback for the icon.
    const WM_TRAY: u32 = WM_APP + 1;
    /// The UI changed `Shared`.
    const WM_UPDATE: u32 = WM_APP + 2;
    const MENU_OPEN: usize = 1;
    const MENU_AGENTS: usize = 2;
    const MENU_VM: usize = 100;

    #[derive(Default)]
    struct Shared {
        snapshot: Snapshot,
        snapshot_dirty: bool,
        notices: Vec<Notice>,
    }

    pub(super) struct Handle {
        shared: Arc<Mutex<Shared>>,
        /// The hidden window, as an integer (`HWND` is not `Send`).
        hwnd: isize,
        thread: Option<JoinHandle<()>>,
    }

    struct State {
        shared: Arc<Mutex<Shared>>,
        events: mpsc::Sender<Event>,
        wake: Box<dyn Fn() + Send>,
        icon: HICON,
        taskbar_created: u32,
        /// Menu content when the menu was opened.
        snapshot: Snapshot,
        /// Target of the last notification shown.
        balloon: Option<Target>,
    }

    thread_local! {
        static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    }

    fn lock(m: &Mutex<Shared>) -> std::sync::MutexGuard<'_, Shared> {
        m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    impl Handle {
        pub(super) fn start(
            events: mpsc::Sender<Event>,
            wake: Box<dyn Fn() + Send>,
        ) -> Result<Self, String> {
            let shared = Arc::new(Mutex::new(Shared::default()));
            let (ready_tx, ready_rx) = mpsc::channel();
            let s = shared.clone();
            let thread = std::thread::Builder::new()
                .name("lightvm-tray".into())
                .spawn(move || run(s, events, wake, ready_tx))
                .map_err(|e| format!("thread: {e}"))?;
            match ready_rx.recv() {
                Ok(Ok(hwnd)) => Ok(Self {
                    shared,
                    hwnd,
                    thread: Some(thread),
                }),
                Ok(Err(step)) => {
                    let _ = thread.join();
                    Err(step)
                }
                Err(_) => {
                    let _ = thread.join();
                    Err("tray thread ended".into())
                }
            }
        }

        fn post(&self, msg: u32) {
            // SAFETY: posting to a window of this process; a stale handle
            // only makes the call fail.
            let _ =
                unsafe { PostMessageW(Some(HWND(self.hwnd as *mut _)), msg, WPARAM(0), LPARAM(0)) };
        }

        pub(super) fn set(&self, snapshot: Snapshot) {
            {
                let mut s = lock(&self.shared);
                if s.snapshot == snapshot {
                    return;
                }
                s.snapshot = snapshot;
                s.snapshot_dirty = true;
            }
            self.post(WM_UPDATE);
        }

        pub(super) fn notify(&self, notice: Notice) {
            lock(&self.shared).notices.push(notice);
            self.post(WM_UPDATE);
        }
    }

    impl Drop for Handle {
        fn drop(&mut self) {
            self.post(WM_CLOSE);
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    fn wide<const N: usize>(s: &str) -> [u16; N] {
        let mut out = [0u16; N];
        for (o, c) in out.iter_mut().zip(s.encode_utf16().take(N - 1)) {
            *o = c;
        }
        out
    }

    fn wide_z(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    fn data(hwnd: HWND) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: u32::try_from(size_of::<NOTIFYICONDATAW>()).unwrap_or(0),
            hWnd: hwnd,
            uID: ICON_ID,
            ..Default::default()
        }
    }

    /// A small monitor glyph drawn in code (32-bit BGRA with alpha).
    fn make_icon() -> Option<HICON> {
        // SAFETY: plain metric query.
        let size = unsafe { GetSystemMetrics(SM_CXSMICON) }.clamp(16, 64);
        let n = usize::try_from(size).ok()?;
        let mut bgra = vec![0u8; n * n * 4];
        let edge = (n / 16).max(1);
        for y in 0..n {
            for x in 0..n {
                let screen_bottom = n * 11 / 16;
                let border = [52u8, 74, 99, 255]; // dark slate (B, G, R, A)
                let face = [214u8, 150, 46, 255]; // blue
                let px = if y < screen_bottom {
                    let inner = x >= edge && x < n - edge && y >= edge && y < screen_bottom - edge;
                    Some(if inner { face } else { border })
                } else if (y < n * 13 / 16 && x >= n * 7 / 16 && x < n * 9 / 16)
                    || (y >= n * 13 / 16 && y < n * 14 / 16 && x >= n / 4 && x < n * 3 / 4)
                {
                    Some(border)
                } else {
                    None
                };
                if let Some(p) = px {
                    bgra[(y * n + x) * 4..][..4].copy_from_slice(&p);
                }
            }
        }
        let mask = vec![0u8; n * n / 8];
        // SAFETY: buffers sized for an n×n icon (1-bit AND mask, 32-bit
        // colour plane); the icon is destroyed when the thread ends.
        unsafe {
            CreateIcon(
                GetModuleHandleW(None).ok().map(Into::into),
                size,
                size,
                1,
                32,
                mask.as_ptr(),
                bgra.as_ptr(),
            )
        }
        .ok()
    }

    fn run(
        shared: Arc<Mutex<Shared>>,
        events: mpsc::Sender<Event>,
        wake: Box<dyn Fn() + Send>,
        ready: mpsc::Sender<Result<isize, String>>,
    ) {
        // SAFETY: window class and window created and used on this thread
        // only; the wndproc reaches the thread-local state of this thread.
        unsafe {
            let module = match GetModuleHandleW(None) {
                Ok(m) => m,
                Err(e) => {
                    let _ = ready.send(Err(format!("module handle: {e}")));
                    return;
                }
            };
            let class = w!("LightVmTrayWindow");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: module.into(),
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassW(&wc);
            let hwnd = match CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                w!("LightVM tray"),
                WS_OVERLAPPED,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                None,
                None,
                Some(module.into()),
                None,
            ) {
                Ok(h) => h,
                Err(e) => {
                    let _ = ready.send(Err(format!("hidden window: {e}")));
                    return;
                }
            };
            let Some(icon) = make_icon() else {
                let _ = DestroyWindow(hwnd);
                let _ = ready.send(Err("icon image".into()));
                return;
            };
            let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
            STATE.with(|s| {
                *s.borrow_mut() = Some(State {
                    shared,
                    events,
                    wake,
                    icon,
                    taskbar_created,
                    snapshot: Snapshot::default(),
                    balloon: None,
                });
            });
            if !add_icon(hwnd) {
                let _ = DestroyWindow(hwnd);
                let _ = DestroyIcon(icon);
                let _ = ready.send(Err("Shell_NotifyIconW(NIM_ADD) failed".into()));
                return;
            }
            let _ = ready.send(Ok(hwnd.0 as isize));
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let _ = DestroyIcon(icon);
        }
    }

    /// Adds the icon (again after an Explorer restart).
    unsafe fn add_icon(hwnd: HWND) -> bool {
        let (icon, tip) = STATE.with(|s| {
            let s = s.borrow();
            let s = s.as_ref().expect("tray state");
            (s.icon, lock(&s.shared).snapshot.tooltip())
        });
        let mut d = data(hwnd);
        d.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        d.uCallbackMessage = WM_TRAY;
        d.hIcon = icon;
        d.szTip = wide(&tip);
        // SAFETY: valid NOTIFYICONDATAW for this window.
        unsafe {
            if !Shell_NotifyIconW(NIM_ADD, &d).as_bool() {
                return false;
            }
            d.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            let _ = Shell_NotifyIconW(NIM_SETVERSION, &d);
        }
        true
    }

    fn send(target: Target) {
        STATE.with(|s| {
            if let Some(s) = s.borrow().as_ref() {
                let _ = s.events.send(Event(target));
                (s.wake)();
            }
        });
    }

    fn default_target() -> Target {
        STATE.with(|s| {
            s.borrow().as_ref().map_or(Target::Dashboard, |s| {
                lock(&s.shared)
                    .snapshot
                    .default_target()
                    .map_or(Target::Dashboard, Target::Console)
            })
        })
    }

    /// Applies what the UI changed: tooltip, then one notification (the
    /// shell shows one at a time; the last pending one wins).
    unsafe fn update(hwnd: HWND) {
        let (tip, notice) = STATE.with(|s| {
            let s = s.borrow();
            let Some(s) = s.as_ref() else {
                return (None, None);
            };
            let mut sh = lock(&s.shared);
            let tip = std::mem::take(&mut sh.snapshot_dirty).then(|| sh.snapshot.tooltip());
            let notice = sh.notices.pop();
            sh.notices.clear();
            (tip, notice)
        });
        if let Some(tip) = tip {
            let mut d = data(hwnd);
            d.uFlags = NIF_TIP | NIF_SHOWTIP;
            d.szTip = wide(&tip);
            // SAFETY: valid NOTIFYICONDATAW for this window.
            let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &d) };
        }
        if let Some(n) = notice {
            let mut d = data(hwnd);
            d.uFlags = NIF_INFO;
            d.szInfoTitle = wide(&n.title);
            d.szInfo = wide(&n.body);
            d.dwInfoFlags = NIIF_INFO;
            STATE.with(|s| {
                if let Some(s) = s.borrow_mut().as_mut() {
                    s.balloon = Some(n.target);
                }
            });
            // SAFETY: valid NOTIFYICONDATAW for this window.
            let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &d) };
        }
    }

    unsafe fn show_menu(hwnd: HWND) {
        let snapshot = STATE.with(|s| {
            let mut s = s.borrow_mut();
            let Some(s) = s.as_mut() else {
                return Snapshot::default();
            };
            s.snapshot = lock(&s.shared).snapshot.clone();
            s.snapshot.clone()
        });
        // SAFETY: menu created, shown and destroyed on this thread; strings
        // live until AppendMenuW returns.
        unsafe {
            let Ok(menu) = CreatePopupMenu() else {
                return;
            };
            if snapshot.entries.is_empty() {
                let t = wide_z("No VM running");
                let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(t.as_ptr()));
            }
            for (i, e) in snapshot.entries.iter().enumerate() {
                let t = wide_z(&format!("Watch {}", e.label()).replace('&', "&&"));
                let _ = AppendMenuW(menu, MF_STRING, MENU_VM + i, PCWSTR(t.as_ptr()));
            }
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            if snapshot.pending_requests > 0 {
                let t = wide_z(&format!(
                    "Agent requests: {}\u{2026}",
                    snapshot.pending_requests
                ));
                let _ = AppendMenuW(menu, MF_STRING, MENU_AGENTS, PCWSTR(t.as_ptr()));
            }
            let t = wide_z("Open LightVM");
            let _ = AppendMenuW(menu, MF_STRING, MENU_OPEN, PCWSTR(t.as_ptr()));
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            // Required for the menu to close when the user clicks elsewhere.
            let _ = SetForegroundWindow(hwnd);
            let cmd = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                pt.x,
                pt.y,
                Some(0),
                hwnd,
                None,
            );
            let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);
            let cmd = usize::try_from(cmd.0).unwrap_or(0);
            match cmd {
                0 => {}
                MENU_OPEN => send(Target::Dashboard),
                MENU_AGENTS => send(Target::Agents),
                n if n >= MENU_VM => {
                    if let Some(e) = snapshot.entries.get(n - MENU_VM) {
                        send(Target::Console(e.vm_id));
                    }
                }
                _ => {}
            }
        }
    }

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        let taskbar_created = STATE.with(|s| s.borrow().as_ref().map(|s| s.taskbar_created));
        match msg {
            WM_TRAY => {
                // NOTIFYICON_VERSION_4: the event is the low word of lParam.
                let event = (lp.0 as u32) & 0xffff;
                match event {
                    WM_LBUTTONDBLCLK => send(default_target()),
                    e if e == NIN_SELECT || e == NIN_KEYSELECT || e == WM_CONTEXTMENU => {
                        // SAFETY: on the tray thread.
                        unsafe { show_menu(hwnd) }
                    }
                    e if e == NIN_BALLOONUSERCLICK => {
                        let target =
                            STATE.with(|s| s.borrow_mut().as_mut().and_then(|s| s.balloon.take()));
                        send(target.unwrap_or_else(default_target));
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_UPDATE => {
                // SAFETY: on the tray thread.
                unsafe { update(hwnd) };
                LRESULT(0)
            }
            WM_CLOSE => {
                // SAFETY: our own window.
                let _ = unsafe { DestroyWindow(hwnd) };
                LRESULT(0)
            }
            WM_DESTROY => {
                let d = data(hwnd);
                // SAFETY: removes our icon; ends this thread's message loop.
                unsafe {
                    let _ = Shell_NotifyIconW(NIM_DELETE, &d);
                    PostQuitMessage(0);
                }
                LRESULT(0)
            }
            m if Some(m) == taskbar_created => {
                // SAFETY: on the tray thread.
                unsafe { add_icon(hwnd) };
                LRESULT(0)
            }
            // SAFETY: default handling of our own window.
            _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
        }
    }
}
