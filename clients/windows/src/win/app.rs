//! The Win32 shell of `freefall-app` (decisions in `crate::app`): the window
//! with the ask field, the notification-area icon, the confirmation pill, the
//! companion, push to talk (WASAPI) and keys in Credential Manager. One worker
//! thread owns the brain session; the window thread only draws and asks.

use std::cell::RefCell;
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use freefall_client_core::protocol::Mode;
use freefall_client_core::safety::ConfirmPolicy;
use freefall_client_core::session::{Client, ClientConfig};
use freefall_client_core::transport::WsTransport;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, COLOR_BTNFACE, CreateBitmap, CreateDIBSection, CreatePen,
    CreateSolidBrush, DEFAULT_GUI_FONT, DIB_RGB_COLORS, DeleteObject, Ellipse, EndPaint, FillRect, GetStockObject,
    HBRUSH, InvalidateRect, LineTo, MoveToEx, NULL_BRUSH, PAINTSTRUCT, PS_SOLID, Rectangle, SelectObject, SetBkMode,
    SetTextColor, TRANSPARENT, TextOutW,
};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX, eCapture, eConsole,
};
use windows::Win32::Media::Speech::{ISpVoice, SPF_ASYNC, SPF_IS_NOT_XML, SPF_PURGEBEFORESPEAK, SpVoice};
use windows::Win32::Security::Credentials::{
    CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredFree, CredReadW, CredWriteW,
};
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Controls::{EM_REPLACESEL, EM_SETSEL};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, RegisterHotKey, VK_CONTROL, VK_SPACE,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, w};

use crate::app::{self, Settings, TargetChoice, ToUi, ToWorker};
use crate::win;
use freefall_client_core::privacy::{self, CaptureScope, TargetBinding};

const WM_WAKE: u32 = WM_APP + 1;
const WM_TRAY: u32 = WM_APP + 2;
const ID_ASK: i32 = 101;
const ID_SEND: i32 = 1; // IDOK: Enter in the ask field sends (IsDialogMessage)
const ID_STOP: i32 = 102;
const ID_MODE: i32 = 103;
const ID_STATUS: i32 = 104;
const ID_HISTORY: i32 = 105;
const ID_MODEL: i32 = 106;
const ID_KEY: i32 = 107;
const ID_DRIVE: i32 = 108;
const ID_SAVE: i32 = 109;
const ID_PRIVATE: i32 = 110;
const ID_SPEAK: i32 = 111;
const ID_NOW: i32 = 201;
const ID_CANCEL: i32 = 202;
const ID_QUIT: usize = 301;
const ID_OPEN: usize = 302;
const TIMER_TALK: usize = 1;
const TIMER_COUNTDOWN: usize = 2;
const HOTKEY_TALK: i32 = 1;
const KEY: COLORREF = COLORREF(0x00FF00FF); // magenta: transparent in the companion

/// The window thread's state (Win32 window procedures are free functions).
struct Ui {
    main: HWND,
    overlay: HWND,
    /// Guide ink, a click-through window over the whole virtual screen.
    ink: HWND,
    inks: Vec<app::Ink>,
    confirm: HWND,
    worker: Sender<ToWorker>,
    from_worker: Receiver<ToUi>,
    settings: Settings,
    talking: Option<Arc<AtomicBool>>,
    /// The last window in front that was not Freefall's.
    front: Option<isize>,
    /// Text to speak, or None to stop speaking.
    voice: Sender<Option<String>>,
    post: Arc<dyn Fn(ToUi) + Send + Sync>,
    pending: Option<(Sender<bool>, Instant, String)>,
    point: Option<([f64; 2], String)>,
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

/// The window state, unless a handler up the stack has it: setting a
/// control's text or a message box re-enters the window procedure, and those
/// nested notifications are skipped (worker messages wait in the channel).
fn with_ui<R>(f: impl FnOnce(&mut Ui) -> R) -> Option<R> {
    UI.with(|u| u.try_borrow_mut().ok().and_then(|mut ui| ui.as_mut().map(f)))
}

fn settings_path() -> Option<PathBuf> {
    Some(
        PathBuf::from(std::env::var_os("APPDATA")?)
            .join("Freefall")
            .join("app.txt"),
    )
}

fn load_settings() -> Settings {
    settings_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|t| Settings::parse(&t))
        .unwrap_or_default()
}

fn save_settings(s: &Settings) {
    if let Some(p) = settings_path() {
        let _ = p.parent().map(std::fs::create_dir_all);
        let _ = std::fs::write(p, s.format());
    }
}

// ------------------------------------------------------------ Credential Manager

fn credential_target(env: &str) -> HSTRING {
    HSTRING::from(format!("{}{env}", app::CREDENTIAL_PREFIX))
}

/// A saved key, read only to hand it to the brain this app starts.
pub fn read_key(env: &str) -> Option<String> {
    let target = credential_target(env);
    let mut cred: *mut CREDENTIALW = std::ptr::null_mut();
    // SAFETY: valid target string; the credential is freed with CredFree.
    unsafe {
        CredReadW(&target, CRED_TYPE_GENERIC, None, &mut cred).ok()?;
        let c = &*cred;
        // A credential written elsewhere may have no blob: no key.
        let key = (!c.CredentialBlob.is_null() && c.CredentialBlobSize > 0)
            .then(|| std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize))
            .and_then(|bytes| String::from_utf8(bytes.to_vec()).ok());
        CredFree(cred as *const _);
        key
    }
}

fn write_key(env: &str, key: &str) -> Result<(), String> {
    let target = credential_target(env);
    let mut blob = key.as_bytes().to_vec();
    let cred = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: windows::core::PWSTR(target.as_ptr() as *mut u16),
        CredentialBlobSize: blob.len() as u32,
        CredentialBlob: blob.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        ..Default::default()
    };
    // SAFETY: every pointer in `cred` outlives the call.
    unsafe { CredWriteW(&cred, 0) }.map_err(|e| format!("Credential Manager: {e}"))
}

// ------------------------------------------------------------------- the brain

fn brain_up(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

/// A brain this app started, in a job that ends its whole process tree when
/// dropped or when the app exits for any reason (a venv's python.exe is a
/// launcher that starts the real interpreter as a child).
struct Brain {
    child: Child,
    job: HANDLE,
}

impl Brain {
    fn exited(&mut self) -> bool {
        self.child.try_wait().map(|s| s.is_some()).unwrap_or(true)
    }
}

impl Drop for Brain {
    fn drop(&mut self) {
        // SAFETY: our own job handle, closed once: KILL_ON_JOB_CLOSE ends the tree.
        unsafe {
            let _ = CloseHandle(self.job);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn kill_on_close_job() -> Result<HANDLE, String> {
    // SAFETY: a new unnamed job; the limit struct is sized for the call.
    unsafe {
        let job = CreateJobObjectW(None, None).map_err(|e| format!("brain job: {e}"))?;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if let Err(e) = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &limits as *const _ as *const std::ffi::c_void,
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) {
            let _ = CloseHandle(job);
            return Err(format!("brain job: {e}"));
        }
        Ok(job)
    }
}

/// Use a running brain as is (its own keys); otherwise start one with the
/// saved model and only that model's key, as its environment.
fn ensure_brain(settings: &Settings, port: u16, ui: &dyn Fn(ToUi)) -> Result<Option<Brain>, String> {
    if brain_up(port) {
        return Ok(None);
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let (python, args) = app::brain_launch(&exe, &settings.model, port, &|k| std::env::var(k).ok(), &|p| p.exists())
        .ok_or("No brain found. Install Freefall with the MSI, or set FREEFALL_PYTHON to a Python with the brain.")?;
    ui(ToUi::Status("Starting the brain".into()));
    let mut cmd = Command::new(python);
    cmd.args(args);
    for env in app::brain_key_envs(&settings.model) {
        if let Some(key) = read_key(env) {
            cmd.env(env, key);
        }
    }
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let job = kill_on_close_job()?;
    let child = match cmd.creation_flags(CREATE_NO_WINDOW).spawn() {
        Ok(c) => c,
        Err(e) => {
            // SAFETY: our own job, unused.
            unsafe {
                let _ = CloseHandle(job);
            }
            return Err(format!("brain: {e}"));
        }
    };
    let mut brain = Brain { child, job };
    use std::os::windows::io::AsRawHandle;
    // SAFETY: the child's process handle, alive while `brain.child` is. The
    // launcher's own children start after this and join the job too.
    unsafe { AssignProcessToJobObject(job, HANDLE(brain.child.as_raw_handle())) }
        .map_err(|e| format!("brain job: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if brain_up(port) {
            return Ok(Some(brain));
        }
        if let Ok(Some(status)) = brain.child.try_wait() {
            return Err(format!("The brain stopped at start ({status}). Run freefall doctor."));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err("The brain did not start within 30 s.".into())
}

// ------------------------------------------------------------------ the worker

/// The app a session works in (see `app::choose_target`), bound by pid and
/// start time like `--private`.
fn resolve_target(s: &Settings, front: Option<isize>) -> Result<Option<(TargetBinding, String)>, String> {
    match app::choose_target(s, front) {
        TargetChoice::None => Ok(None),
        TargetChoice::Named(name) => Ok(Some((win::find_target(&name)?, name))),
        TargetChoice::Front(h) => {
            let (pid, _) = win::probe::owner_of(win::probe::hwnd(h));
            let start_time = win::probe::start_time(pid).ok_or("The app you were using has closed.")?;
            let name = win::probe::image_path(pid)
                .map(|p| app::app_name(&p))
                .unwrap_or_default();
            Ok(Some((TargetBinding { pid, start_time }, name)))
        }
        TargetChoice::Missing => Err("Background works in the app you are using: click that app, then ask \
             again with Ctrl+Space, or set an app for Private mode."
            .into()),
    }
}

/// Owns the session: connects on the first ask, runs tasks, sends frames
/// while a task runs, and forwards what the window shows.
fn worker(rx: Receiver<ToWorker>, ui: impl Fn(ToUi) + Clone + 'static, mut settings: Settings) {
    if let Err(e) = win::init() {
        return ui(ToUi::Line(e));
    }
    let monitor = match win::monitor::Monitor::start() {
        Ok(m) => std::rc::Rc::new(m),
        Err(e) => {
            return ui(ToUi::Line(format!(
                "Esc twice is not available ({e}), so nothing runs."
            )));
        }
    };
    let mut brain: Option<Brain> = None;
    let mut client: Option<Client<WsTransport>> = None;
    let mut active = false;
    // A push to talk that could not connect: its other chunks do not retry.
    let mut talk_failed = false;
    // The window in front when the person last asked, and the app the session works in.
    let mut front: Option<isize> = None;
    let mut bound: Option<TargetBinding> = None;
    let mut last_frame = Instant::now();
    let connect = |settings: &Settings,
                   brain: &mut Option<Brain>,
                   target: Option<&(TargetBinding, String)>|
     -> Result<Client<WsTransport>, String> {
        let port = app::brain_port(&|k| std::env::var(k).ok())?;
        if brain.as_mut().is_none_or(Brain::exited) {
            *brain = ensure_brain(settings, port, &ui)?;
        }
        let mut cfg = ClientConfig::new(crate::CLIENT_NAME);
        cfg.mode = settings.mode;
        cfg.drive_consent = settings.drive_allowed && settings.mode == Mode::Drive;
        cfg.confirm = ConfirmPolicy::Ask;
        let t = WsTransport::connect(&app::brain_url(port), Duration::from_secs(5))?;
        let backends = win::backends(target.map(|(b, _)| *b), settings.mode == Mode::Background)?;
        if let Some((binding, name)) = target {
            let displays = backends.capture.displays();
            let display = match displays.as_slice() {
                [only] => only.id,
                _ => privacy::private_display(*binding, &displays, &backends.capture.windows()).unwrap_or(1),
            };
            cfg.scope = CaptureScope::Private {
                display,
                binding: *binding,
                name: name.clone(),
            };
        }
        let mut c = Client::new(cfg, t, backends);
        let m = monitor.clone();
        c.set_user_monitor(Box::new(move || m.drain()));
        let ask = ui.clone();
        c.set_confirm_asker(Box::new(move |r| {
            let (tx, answer) = mpsc::channel();
            let seconds = app::confirm_wait(r.countdown_s, app::COUNTDOWN_S);
            ask(ToUi::Confirm {
                summary: r.summary.clone(),
                seconds,
                reply: tx,
            });
            answer
                .recv_timeout(Duration::from_secs_f64(seconds + 2.0))
                .unwrap_or(false)
        }));
        let show = ui.clone();
        c.set_command_observer(Box::new(move |cmd, at, mapping| {
            match mapping.and_then(|m| app::ink(&cmd.line, &m)) {
                Some(ink) => show(ToUi::Ink(ink)),
                None => show(ToUi::Point(at, cmd.line.clone())),
            }
        }));
        let created = c.start(Duration::from_secs(5))?;
        ui(ToUi::Status(match target {
            Some((_, name)) => format!("Connected to {}; sharing and reading only {name}", created.brain),
            None => format!("Connected to {}; sharing the full screen", created.brain),
        }));
        Ok(c)
    };
    loop {
        let msg = match client {
            Some(_) => rx.try_recv().ok(),
            None => match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => break,
            },
        };
        // (Re)connect when there is no session or it works in another app.
        let start =
            |client: &mut Option<Client<WsTransport>>, brain: &mut Option<Brain>, bound: &mut Option<TargetBinding>| {
                let target = match resolve_target(&settings, front) {
                    Ok(t) => t,
                    Err(e) => {
                        *client = None;
                        return ui(ToUi::Line(e));
                    }
                };
                if client.is_some() && *bound != target.as_ref().map(|(b, _)| *b) {
                    *client = None;
                }
                if client.is_none() {
                    match connect(&settings, brain, target.as_ref()) {
                        Ok(c) => {
                            *client = Some(c);
                            *bound = target.map(|(b, _)| b);
                        }
                        Err(e) => ui(ToUi::Line(e)),
                    }
                }
            };
        match msg {
            Some(ToWorker::Quit) => break,
            Some(ToWorker::Target(h)) => front = h,
            Some(ToWorker::Task(text)) => {
                start(&mut client, &mut brain, &mut bound);
                if let Some(c) = client.as_mut() {
                    match c.capture_once().and_then(|_| c.send_text(&text)) {
                        Ok(()) => (active, last_frame) = (true, Instant::now()),
                        Err(e) => {
                            ui(ToUi::Line(e));
                            client = None;
                        }
                    }
                }
            }
            Some(ToWorker::Audio(pcm)) => {
                if client.is_none() && !talk_failed {
                    start(&mut client, &mut brain, &mut bound);
                    talk_failed = client.is_none();
                }
                if let Some(c) = client.as_mut()
                    && let Err(e) = c.send_audio(&pcm)
                {
                    ui(ToUi::Line(e));
                }
            }
            Some(ToWorker::AudioEnd(pointer)) => {
                talk_failed = false;
                if let Some(c) = client.as_mut() {
                    match c.capture_once().and_then(|_| c.end_audio(pointer)) {
                        Ok(()) => (active, last_frame) = (true, Instant::now()),
                        Err(e) => ui(ToUi::Line(e)),
                    }
                }
            }
            Some(ToWorker::Stop) => {
                // A new session: what was queued never runs, held keys are let go.
                if let Some(mut c) = client.take() {
                    c.release_input();
                }
                active = false;
                ui(ToUi::Idle);
                ui(ToUi::Status("Stopped".into()));
            }
            Some(ToWorker::Mode(m)) => {
                settings.mode = m;
                client = None;
            }
            Some(ToWorker::Reconfigure(s)) => {
                let restart = s.model != settings.model;
                settings = s;
                client = None;
                if restart {
                    brain = None; // its job ends the old brain
                }
            }
            None => {}
        }
        let Some(c) = client.as_mut() else { continue };
        let step = c.poll_user().and_then(|_| c.pump(Duration::from_millis(50)));
        if c.stopped() {
            ui(ToUi::Line("Stopped: Esc pressed twice".into()));
            ui(ToUi::Idle);
            client = None;
            active = false;
            continue;
        }
        match step {
            Ok(Some(event)) => {
                if app::task_ended(&event) {
                    active = false; // frames only while a task runs
                    ui(ToUi::Idle);
                }
                if let Some(u) = app::describe(&event) {
                    ui(u);
                }
            }
            Ok(None) => {}
            Err(e) => {
                ui(ToUi::Line(e));
                ui(ToUi::Idle);
                client = None;
                active = false;
                continue;
            }
        }
        if active && last_frame.elapsed() >= Duration::from_secs(1) {
            if let Some(c) = client.as_mut()
                && let Err(e) = c.capture_once()
            {
                ui(ToUi::Line(e));
            }
            last_frame = Instant::now();
        }
    }
    drop(brain);
}

// ------------------------------------------------------------ spoken replies

/// Speak replies with the Windows voice (SAPI): on this computer, no network.
/// Each reply is queued after the last; `None` stops at once.
fn speaker(rx: Receiver<Option<String>>) {
    // SAFETY: a COM object used on this thread only.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let Ok(voice) = CoCreateInstance::<_, ISpVoice>(&SpVoice, None, CLSCTX_ALL) else {
            return;
        };
        for msg in rx {
            let _ = match msg {
                Some(text) => voice.Speak(&HSTRING::from(text), (SPF_ASYNC.0 | SPF_IS_NOT_XML.0) as u32, None),
                None => voice.Speak(PCWSTR::null(), (SPF_ASYNC.0 | SPF_PURGEBEFORESPEAK.0) as u32, None),
            };
        }
    }
}

// --------------------------------------------------------------- push to talk

/// Record the default microphone as PCM16 24 kHz mono (Windows converts)
/// until `stop`, handing each chunk to `sink`.
fn record(stop: Arc<AtomicBool>, sink: Sender<ToWorker>) -> Result<(), String> {
    let e = |what: &'static str| move |err: windows::core::Error| format!("microphone: {what}: {err}");
    // SAFETY: COM calls on this thread's apartment; buffers are read only
    // between GetBuffer and ReleaseBuffer.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let devices: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(e("devices"))?;
        let device = devices
            .GetDefaultAudioEndpoint(eCapture, eConsole)
            .map_err(e("no microphone"))?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None).map_err(e("activate"))?;
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: 1,
            nSamplesPerSec: 24_000,
            nAvgBytesPerSec: 48_000,
            nBlockAlign: 2,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                1_000_000, // 100 ms, in 100 ns units
                0,
                &format,
                None,
            )
            .map_err(e("format"))?;
        let capture: IAudioCaptureClient = client.GetService().map_err(e("capture"))?;
        client.Start().map_err(e("start"))?;
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(20));
            while capture.GetNextPacketSize().map_err(e("read"))? > 0 {
                let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                    .map_err(e("read"))?;
                let bytes = frames as usize * 2;
                let chunk = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    vec![0u8; bytes]
                } else {
                    std::slice::from_raw_parts(data, bytes).to_vec()
                };
                capture.ReleaseBuffer(frames).map_err(e("read"))?;
                if !chunk.is_empty() {
                    let _ = sink.send(ToWorker::Audio(chunk));
                }
            }
        }
        let _ = client.Stop();
    }
    Ok(())
}

/// Remember the app in front, unless it is one of Freefall's own windows or
/// the shell (a tray click puts the taskbar in front).
fn note_front(ui: &mut Ui) {
    // SAFETY: a plain query.
    note_window(ui, unsafe { GetForegroundWindow() });
}

fn note_window(ui: &mut Ui, h: HWND) {
    let own = [ui.main, ui.confirm, ui.overlay];
    let mut buf = [0u16; 256];
    // SAFETY: plain window queries; a stale handle gives an empty class.
    let n = unsafe { GetClassNameW(h, &mut buf) }.max(0) as usize;
    let class = String::from_utf16_lossy(&buf[..n]);
    if !h.0.is_null()
        && !own.contains(&h)
        && unsafe { GetAncestor(h, GA_ROOTOWNER) } != ui.main
        && !app::shell_surface(&class)
    {
        ui.front = Some(h.0 as isize);
    }
}

/// Follows the app in front as the person switches, so the app they were
/// in is known when they click the tray icon or press the talk keys.
extern "system" fn on_foreground(_: HWINEVENTHOOK, _: u32, h: HWND, _: i32, _: i32, _: u32, _: u32) {
    with_ui(|ui| note_window(ui, h));
}

fn talk_start(ui: &mut Ui) {
    if ui.talking.is_some() {
        return;
    }
    note_front(ui);
    let _ = ui.voice.send(None); // the talk keys stop a spoken reply, as on macOS
    let _ = ui.worker.send(ToWorker::Target(ui.front));
    let stop = Arc::new(AtomicBool::new(false));
    let (flag, sink) = (stop.clone(), ui.worker.clone());
    let report = ui.post.clone();
    std::thread::spawn(move || {
        if let Err(e) = record(flag, sink) {
            report(ToUi::Line(format!("{e}. Check Settings > Privacy > Microphone.")));
        }
    });
    ui.talking = Some(stop);
    set_text(
        ui.main,
        ID_STATUS,
        "Listening: let go of the talk keys when you are done",
    );
    // SAFETY: a timer on our own window.
    unsafe { SetTimer(Some(ui.main), TIMER_TALK, 30, None) };
}

fn talk_poll(ui: &mut Ui) {
    // SAFETY: plain key state reads.
    let held = unsafe { GetAsyncKeyState(VK_SPACE.0 as i32) < 0 && GetAsyncKeyState(VK_CONTROL.0 as i32) < 0 };
    if held {
        return;
    }
    // SAFETY: our own timer and a plain cursor read.
    unsafe {
        let _ = KillTimer(Some(ui.main), TIMER_TALK);
    }
    if let Some(stop) = ui.talking.take() {
        stop.store(true, Ordering::Relaxed);
        let mut p = POINT::default();
        // SAFETY: valid out pointer.
        let pointer = unsafe { GetCursorPos(&mut p) }.ok().map(|_| [p.x as f64, p.y as f64]);
        // Let the recorder hand over its last chunk first.
        let worker = ui.worker.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            let _ = worker.send(ToWorker::AudioEnd(pointer));
        });
        set_text(ui.main, ID_STATUS, "Transcribing");
    }
}

// ------------------------------------------------------------------- windows

fn wide(s: &str) -> HSTRING {
    HSTRING::from(s)
}

fn control(parent: HWND, class: PCWSTR, text: &str, style: u32, ex: WINDOW_EX_STYLE, r: [i32; 4], id: i32) -> HWND {
    // SAFETY: a child window of our own top-level window.
    let h = unsafe {
        CreateWindowExW(
            ex,
            class,
            &wide(text),
            WINDOW_STYLE(style) | WS_CHILD | WS_VISIBLE,
            r[0],
            r[1],
            r[2],
            r[3],
            Some(parent),
            Some(HMENU(id as usize as *mut _)),
            None,
            None,
        )
    }
    .unwrap_or_default();
    // SAFETY: the stock GUI font, never deleted.
    unsafe {
        let font = GetStockObject(DEFAULT_GUI_FONT);
        SendMessageW(h, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
    }
    h
}

fn item(parent: HWND, id: i32) -> HWND {
    // SAFETY: a child of our own window, or null.
    unsafe { GetDlgItem(Some(parent), id) }.unwrap_or_default()
}

fn set_text(parent: HWND, id: i32, text: &str) {
    // SAFETY: a child of our own window.
    unsafe {
        let _ = SetWindowTextW(item(parent, id), &wide(text));
    }
}

fn get_text(parent: HWND, id: i32) -> String {
    let h = item(parent, id);
    // SAFETY: the buffer holds len + 1 u16s.
    unsafe {
        let len = GetWindowTextLengthW(h).max(0) as usize;
        let mut buf = vec![0u16; len + 1];
        let n = GetWindowTextW(h, &mut buf).max(0) as usize;
        String::from_utf16_lossy(&buf[..n])
    }
}

fn append_history(main: HWND, line: &str) {
    let h = item(main, ID_HISTORY);
    // SAFETY: an edit control of ours; EM_SETSEL to the end then EM_REPLACESEL.
    unsafe {
        let len = GetWindowTextLengthW(h);
        SendMessageW(h, EM_SETSEL, Some(WPARAM(len as usize)), Some(LPARAM(len as isize)));
        let text = wide(&format!("{line}\r\n"));
        SendMessageW(h, EM_REPLACESEL, Some(WPARAM(0)), Some(LPARAM(text.as_ptr() as isize)));
    }
}

fn build_main(h: HWND, s: &Settings, talk_keys: &str) {
    let es = (ES_AUTOHSCROLL | ES_LEFT) as u32;
    control(
        h,
        w!("STATIC"),
        &format!("Ask Freefall, or hold {talk_keys} to talk. Esc twice stops everything."),
        0,
        Default::default(),
        [12, 10, 456, 18],
        0,
    );
    control(
        h,
        w!("EDIT"),
        "",
        es | WS_TABSTOP.0 | WS_BORDER.0,
        Default::default(),
        [12, 32, 300, 24],
        ID_ASK,
    );
    control(
        h,
        w!("BUTTON"),
        "Send",
        BS_DEFPUSHBUTTON as u32 | WS_TABSTOP.0,
        Default::default(),
        [318, 32, 70, 24],
        ID_SEND,
    );
    control(
        h,
        w!("BUTTON"),
        "Stop",
        BS_PUSHBUTTON as u32 | WS_TABSTOP.0,
        Default::default(),
        [394, 32, 70, 24],
        ID_STOP,
    );
    let combo = control(
        h,
        w!("COMBOBOX"),
        "",
        (CBS_DROPDOWNLIST as u32) | WS_TABSTOP.0 | WS_VSCROLL.0,
        Default::default(),
        [12, 64, 452, 200],
        ID_MODE,
    );
    fill_modes(combo, s);
    control(
        h,
        w!("STATIC"),
        &format!("Idle. Screen goes to {} only while a task runs.", s.provider()),
        0,
        Default::default(),
        [12, 94, 452, 18],
        ID_STATUS,
    );
    control(
        h,
        w!("EDIT"),
        "",
        (ES_MULTILINE | ES_READONLY | ES_AUTOVSCROLL) as u32 | WS_VSCROLL.0 | WS_BORDER.0 | WS_TABSTOP.0,
        Default::default(),
        [12, 116, 452, 150],
        ID_HISTORY,
    );
    control(
        h,
        w!("STATIC"),
        "Model (vendor:model, or fake:demo with no key)",
        0,
        Default::default(),
        [12, 276, 452, 18],
        0,
    );
    control(
        h,
        w!("EDIT"),
        &s.model,
        es | WS_TABSTOP.0 | WS_BORDER.0,
        Default::default(),
        [12, 296, 452, 24],
        ID_MODEL,
    );
    control(
        h,
        w!("STATIC"),
        "Key (saved in Windows Credential Manager, given only to the brain)",
        0,
        Default::default(),
        [12, 326, 452, 18],
        0,
    );
    control(
        h,
        w!("EDIT"),
        "",
        es | ES_PASSWORD as u32 | WS_TABSTOP.0 | WS_BORDER.0,
        Default::default(),
        [12, 346, 452, 24],
        ID_KEY,
    );
    control(
        h,
        w!("STATIC"),
        "Private mode: share and read only this app (e.g. notepad); empty = full screen",
        0,
        Default::default(),
        [12, 376, 452, 18],
        0,
    );
    control(
        h,
        w!("EDIT"),
        &s.private,
        es | WS_TABSTOP.0 | WS_BORDER.0,
        Default::default(),
        [12, 396, 452, 24],
        ID_PRIVATE,
    );
    control(
        h,
        w!("BUTTON"),
        "Allow Drive mode (real mouse and keyboard)",
        BS_AUTOCHECKBOX as u32 | WS_TABSTOP.0,
        Default::default(),
        [12, 428, 330, 22],
        ID_DRIVE,
    );
    control(
        h,
        w!("BUTTON"),
        "Speak replies (Windows voice, on this computer)",
        BS_AUTOCHECKBOX as u32 | WS_TABSTOP.0,
        Default::default(),
        [12, 452, 330, 22],
        ID_SPEAK,
    );
    if s.speak {
        // SAFETY: a check box of ours.
        unsafe { SendMessageW(item(h, ID_SPEAK), BM_SETCHECK, Some(WPARAM(1)), None) };
    }
    if s.drive_allowed {
        // SAFETY: a check box of ours.
        unsafe { SendMessageW(item(h, ID_DRIVE), BM_SETCHECK, Some(WPARAM(1)), None) };
    }
    control(
        h,
        w!("BUTTON"),
        "Save",
        BS_PUSHBUTTON as u32 | WS_TABSTOP.0,
        Default::default(),
        [394, 426, 70, 24],
        ID_SAVE,
    );
}

/// The modes the settings allow, with the current one selected.
fn fill_modes(combo: HWND, s: &Settings) {
    // SAFETY: a combo box of ours; the strings are copied.
    unsafe {
        SendMessageW(combo, CB_RESETCONTENT, None, None);
        for (i, m) in app::modes(s.drive_allowed).into_iter().enumerate() {
            SendMessageW(
                combo,
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(wide(app::mode_name(m)).as_ptr() as isize)),
            );
            if m == s.mode {
                SendMessageW(combo, CB_SETCURSEL, Some(WPARAM(i)), None);
            }
        }
    }
}

fn save_from_window(ui: &mut Ui) {
    let model = get_text(ui.main, ID_MODEL).trim().to_string();
    let key = get_text(ui.main, ID_KEY).trim().to_string();
    // SAFETY: a check box of ours.
    let mut drive = unsafe { SendMessageW(item(ui.main, ID_DRIVE), BM_GETCHECK, None, None) }.0 == 1;
    if drive && !ui.settings.drive_allowed {
        drive = message_box(
            ui.main,
            "Drive mode uses your real mouse and keyboard, like a person. Touching the mouse or keyboard takes over, and Esc twice stops everything. Allow it?",
            MB_YESNO | MB_ICONWARNING,
        ) == IDYES;
        if !drive {
            // SAFETY: a check box of ours.
            unsafe { SendMessageW(item(ui.main, ID_DRIVE), BM_SETCHECK, Some(WPARAM(0)), None) };
        }
    }
    // A key that cannot be saved is said; the other settings are still saved.
    if !key.is_empty() {
        match app::key_env(&model) {
            None => append_history(ui.main, "This model needs no key; the key was not saved."),
            Some(env) => match write_key(env, &key) {
                Ok(()) => {
                    set_text(ui.main, ID_KEY, "");
                    append_history(ui.main, &format!("Key saved as {env} in Credential Manager."));
                }
                Err(e) => append_history(ui.main, &e),
            },
        }
    }
    let mut s = ui.settings.clone();
    s.model = if model.is_empty() {
        app::DEMO_MODEL.into()
    } else {
        model
    };
    s.drive_allowed = drive;
    s.private = get_text(ui.main, ID_PRIVATE).trim().to_string();
    // SAFETY: a check box of ours.
    s.speak = unsafe { SendMessageW(item(ui.main, ID_SPEAK), BM_GETCHECK, None, None) }.0 == 1;
    if !s.speak {
        let _ = ui.voice.send(None);
    }
    if !drive && s.mode == Mode::Drive {
        s.mode = Mode::Background;
    }
    save_settings(&s);
    fill_modes(item(ui.main, ID_MODE), &s);
    ui.settings = s.clone();
    let _ = ui.worker.send(ToWorker::Reconfigure(s));
    append_history(ui.main, "Saved. The next ask uses these settings.");
}

fn message_box(owner: HWND, text: &str, style: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    // SAFETY: plain strings, our own window as owner.
    unsafe { MessageBoxW(Some(owner), &wide(text), w!("Freefall"), style | MB_SETFOREGROUND) }
}

fn on_command(ui: &mut Ui, id: i32, code: u32) {
    match id {
        ID_SEND => {
            let text = get_text(ui.main, ID_ASK).trim().to_string();
            if text.is_empty() {
                return;
            }
            if ui.settings.needs_disclosure() {
                let provider = ui.settings.provider();
                if message_box(ui.main, &app::disclosure(&provider), MB_OKCANCEL | MB_ICONINFORMATION) != IDOK {
                    return;
                }
                ui.settings.disclosed_to = Some(provider);
                save_settings(&ui.settings);
            }
            set_text(ui.main, ID_ASK, "");
            append_history(ui.main, &format!("> {text}"));
            draw_ink(ui, app::Ink::Clear);
            let _ = ui.worker.send(ToWorker::Target(ui.front));
            let _ = ui.worker.send(ToWorker::Task(text));
        }
        ID_STOP => {
            draw_ink(ui, app::Ink::Clear);
            let _ = ui.voice.send(None);
            let _ = ui.worker.send(ToWorker::Stop);
        }
        ID_MODE if code == CBN_SELCHANGE => {
            // SAFETY: a combo box of ours.
            let i = unsafe { SendMessageW(item(ui.main, ID_MODE), CB_GETCURSEL, None, None) }.0;
            if let Some(m) = app::modes(ui.settings.drive_allowed).get(i as usize).copied() {
                ui.settings.mode = m;
                save_settings(&ui.settings);
                let _ = ui.worker.send(ToWorker::Mode(m));
            }
        }
        ID_SAVE => save_from_window(ui),
        ID_NOW | ID_CANCEL => answer_confirm(ui, id == ID_NOW),
        _ => {}
    }
}

fn answer_confirm(ui: &mut Ui, approved: bool) {
    if let Some((reply, _, _)) = ui.pending.take() {
        let _ = reply.send(approved);
    }
    // SAFETY: our own windows.
    unsafe {
        let _ = KillTimer(Some(ui.main), TIMER_COUNTDOWN);
        let _ = ShowWindow(ui.confirm, SW_HIDE);
    }
}

fn countdown_tick(ui: &mut Ui) {
    let Some((_, until, summary)) = &ui.pending else { return };
    let left = until.saturating_duration_since(Instant::now()).as_secs_f64();
    if left <= 0.0 {
        return answer_confirm(ui, false); // as on macOS: no choice, not done
    }
    set_text(ui.confirm, ID_STATUS, &app::countdown_text(summary, left));
}

fn show_confirm(ui: &mut Ui, summary: String, seconds: f64, reply: Sender<bool>) {
    if let Some((old, _, _)) = ui.pending.take() {
        let _ = old.send(false);
    }
    ui.pending = Some((reply, Instant::now() + Duration::from_secs_f64(seconds), summary));
    countdown_tick(ui);
    // SAFETY: our own windows and timer.
    unsafe {
        let _ = ShowWindow(ui.confirm, SW_SHOWNOACTIVATE);
        let _ = SetWindowPos(
            ui.confirm,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        SetTimer(Some(ui.main), TIMER_COUNTDOWN, 200, None);
    }
}

fn show_point(ui: &mut Ui, at: Option<[f64; 2]>, line: String) {
    ui.point = at.map(|p| (p, line));
    // SAFETY: our own layered window.
    unsafe {
        match &ui.point {
            Some((p, _)) => {
                let _ = SetWindowPos(
                    ui.overlay,
                    Some(HWND_TOPMOST),
                    p[0] as i32 - 14,
                    p[1] as i32 - 14,
                    360,
                    32,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                let _ = InvalidateRect(Some(ui.overlay), None, true);
            }
            None => {
                let _ = ShowWindow(ui.overlay, SW_HIDE);
            }
        }
    }
}

fn drain_worker(ui: &mut Ui) {
    while let Ok(m) = ui.from_worker.try_recv() {
        match m {
            ToUi::Status(s) => set_text(ui.main, ID_STATUS, &s),
            ToUi::Line(l) if !l.is_empty() => append_history(ui.main, &l),
            ToUi::Say(text) => {
                append_history(ui.main, &text);
                if ui.settings.speak {
                    let _ = ui.voice.send(Some(text));
                }
            }
            ToUi::Line(_) => {}
            ToUi::Point(at, line) => show_point(ui, at, line),
            ToUi::Confirm {
                summary,
                seconds,
                reply,
            } => show_confirm(ui, summary, seconds, reply),
            ToUi::Idle => show_point(ui, None, String::new()),
            ToUi::Ink(ink) => draw_ink(ui, ink),
        }
    }
}

fn toggle_main(main: HWND) {
    // SAFETY: our own window; shown above the notification area.
    unsafe {
        if IsWindowVisible(main).as_bool() {
            let _ = ShowWindow(main, SW_HIDE);
            return;
        }
        let mut area = RECT::default();
        let _ = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut area as *mut _ as *mut _),
            Default::default(),
        );
        let mut r = RECT::default();
        let _ = GetWindowRect(main, &mut r);
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        let _ = SetWindowPos(
            main,
            Some(HWND_TOPMOST),
            area.right - w - 12,
            area.bottom - h - 12,
            0,
            0,
            SWP_NOSIZE,
        );
        let _ = ShowWindow(main, SW_SHOW);
        let _ = SetForegroundWindow(main);
        let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(Some(item(main, ID_ASK)));
    }
}

fn tray_menu(main: HWND) {
    // SAFETY: a popup menu of ours, destroyed after use.
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, ID_OPEN, w!("Open Freefall"));
        let _ = AppendMenuW(menu, MF_STRING, ID_QUIT, w!("Quit"));
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        let _ = SetForegroundWindow(main);
        let chosen = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY, p.x, p.y, Some(0), main, None).0 as usize;
        let _ = DestroyMenu(menu);
        match chosen {
            ID_OPEN => toggle_main(main),
            ID_QUIT => {
                let _ = DestroyWindow(main);
            }
            _ => {}
        }
    }
}

extern "system" fn main_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_WAKE => {
            with_ui(drain_worker);
            LRESULT(0)
        }
        WM_TRAY => {
            match lp.0 as u32 {
                WM_LBUTTONUP => {
                    with_ui(note_front);
                    toggle_main(h)
                }
                WM_RBUTTONUP => tray_menu(h),
                _ => {}
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let (id, code) = ((wp.0 & 0xFFFF) as i32, (wp.0 >> 16) as u32);
            with_ui(|ui| {
                on_command(ui, id, code);
                drain_worker(ui); // what arrived while a message box was up
            });
            LRESULT(0)
        }
        WM_HOTKEY if wp.0 as i32 == HOTKEY_TALK => {
            with_ui(talk_start);
            LRESULT(0)
        }
        WM_TIMER => {
            match wp.0 {
                TIMER_TALK => with_ui(talk_poll),
                TIMER_COUNTDOWN => with_ui(countdown_tick),
                _ => None,
            };
            LRESULT(0)
        }
        WM_CLOSE => {
            // Closing the window hides it; Quit is in the icon's menu.
            // SAFETY: our own window.
            unsafe {
                let _ = ShowWindow(h, SW_HIDE);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            with_ui(|ui| {
                let _ = ui.worker.send(ToWorker::Quit);
                answer_confirm(ui, false);
            });
            // SAFETY: removes our icon, ends the loop.
            unsafe {
                let nid = NOTIFYICONDATAW {
                    cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                    hWnd: h,
                    uID: 1,
                    ..Default::default()
                };
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        // SAFETY: default handling for everything else.
        _ => unsafe { DefWindowProcW(h, msg, wp, lp) },
    }
}

extern "system" fn confirm_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = (wp.0 & 0xFFFF) as i32;
            with_ui(|ui| answer_confirm(ui, id == ID_NOW));
            LRESULT(0)
        }
        WM_CLOSE => {
            with_ui(|ui| answer_confirm(ui, false));
            LRESULT(0)
        }
        // SAFETY: default handling.
        _ => unsafe { DefWindowProcW(h, msg, wp, lp) },
    }
}

extern "system" fn overlay_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg != WM_PAINT {
        // SAFETY: default handling.
        return unsafe { DefWindowProcW(h, msg, wp, lp) };
    }
    let label = with_ui(|ui| ui.point.as_ref().map(|(_, l)| l.clone()))
        .flatten()
        .unwrap_or_default();
    // SAFETY: painting our own window between BeginPaint and EndPaint; GDI
    // objects created here are deleted here.
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let dc = BeginPaint(h, &mut ps);
        let key = CreateSolidBrush(KEY);
        FillRect(dc, &ps.rcPaint, key);
        let dot = CreateSolidBrush(COLORREF(0x00F5_8A3B)); // BGR: a Freefall blue
        let old = SelectObject(dc, dot.into());
        let _ = Ellipse(dc, 4, 4, 24, 24);
        SelectObject(dc, old);
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, COLORREF(0x0000_0000));
        let font = GetStockObject(DEFAULT_GUI_FONT);
        SelectObject(dc, font);
        let text: Vec<u16> = label.chars().take(48).collect::<String>().encode_utf16().collect();
        let _ = TextOutW(dc, 30, 8, &text);
        let _ = DeleteObject(key.into());
        let _ = DeleteObject(dot.into());
        let _ = EndPaint(h, &ps);
    }
    LRESULT(0)
}

/// `app::icon_pixels` as an icon (32-bit with alpha).
fn freefall_icon(size: i32) -> HICON {
    let px = app::icon_pixels(size as u32);
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size,
            biHeight: -size, // top row first
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: a DIB of size*size 32-bit pixels filled from `px`; both bitmaps
    // are copied into the icon and deleted here.
    unsafe {
        let mut bits = std::ptr::null_mut();
        let Ok(color) = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
            return LoadIconW(None, IDI_APPLICATION).unwrap_or_default();
        };
        std::ptr::copy_nonoverlapping(px.as_ptr(), bits as *mut u32, px.len());
        let mask = CreateBitmap(size, size, 1, 1, None);
        let icon = CreateIconIndirect(&ICONINFO {
            fIcon: true.into(),
            hbmMask: mask,
            hbmColor: color,
            ..Default::default()
        });
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        icon.unwrap_or_else(|_| LoadIconW(None, IDI_APPLICATION).unwrap_or_default())
    }
}

/// `[x, y, w, h]` of all monitors together, physical pixels.
fn virtual_screen() -> [i32; 4] {
    // SAFETY: plain metrics.
    unsafe {
        [
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        ]
    }
}

/// Add Guide ink (shown until `clear`, the next ask or Stop).
fn draw_ink(ui: &mut Ui, ink: app::Ink) {
    match ink {
        app::Ink::Clear => ui.inks.clear(),
        other => ui.inks.push(other),
    }
    let [x, y, w, h] = virtual_screen();
    // SAFETY: our own layered window.
    unsafe {
        if ui.inks.is_empty() {
            let _ = ShowWindow(ui.ink, SW_HIDE);
        } else {
            let _ = SetWindowPos(ui.ink, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
            let _ = InvalidateRect(Some(ui.ink), None, true);
        }
    }
}

extern "system" fn ink_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg != WM_PAINT {
        // SAFETY: default handling.
        return unsafe { DefWindowProcW(h, msg, wp, lp) };
    }
    let inks = with_ui(|ui| ui.inks.clone()).unwrap_or_default();
    let [ox, oy, _, _] = virtual_screen();
    let p = |q: [f64; 2]| (q[0] as i32 - ox, q[1] as i32 - oy);
    // SAFETY: painting our own window between BeginPaint and EndPaint; the
    // pen is created and deleted here, the null brush is a stock object.
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let dc = BeginPaint(h, &mut ps);
        let key = CreateSolidBrush(KEY);
        FillRect(dc, &ps.rcPaint, key);
        let pen = CreatePen(PS_SOLID, 4, COLORREF(0x00F5_8A3B));
        let old_pen = SelectObject(dc, pen.into());
        let old_brush = SelectObject(dc, GetStockObject(NULL_BRUSH));
        for ink in &inks {
            match *ink {
                app::Ink::Circle { center, radius } => {
                    let ((x, y), r) = (p(center), radius as i32);
                    let _ = Ellipse(dc, x - r, y - r, x + r, y + r);
                }
                app::Ink::Arrow { from, to } => {
                    let ((x1, y1), (x2, y2)) = (p(from), p(to));
                    let _ = MoveToEx(dc, x1, y1, None);
                    let _ = LineTo(dc, x2, y2);
                    // The head: two 14 px strokes at 30 degrees from the shaft.
                    let back = ((y1 - y2) as f64).atan2((x1 - x2) as f64);
                    for turn in [-0.52, 0.52] {
                        let a = back + turn;
                        let _ = MoveToEx(dc, x2, y2, None);
                        let _ = LineTo(dc, x2 + (14.0 * a.cos()) as i32, y2 + (14.0 * a.sin()) as i32);
                    }
                }
                app::Ink::Highlight { rect } => {
                    let (x, y) = p([rect[0], rect[1]]);
                    let _ = Rectangle(dc, x, y, x + rect[2] as i32, y + rect[3] as i32);
                }
                app::Ink::Clear => {}
            }
        }
        SelectObject(dc, old_brush);
        SelectObject(dc, old_pen);
        let _ = DeleteObject(pen.into());
        let _ = DeleteObject(key.into());
        let _ = EndPaint(h, &ps);
    }
    LRESULT(0)
}

fn register(name: PCWSTR, proc_: WNDPROC, background: HBRUSH) -> Result<(), String> {
    // SAFETY: a class for this module's windows.
    unsafe {
        let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let class = WNDCLASSW {
            lpfnWndProc: proc_,
            hInstance: instance.into(),
            lpszClassName: name,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: background,
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            return Err("window class".into());
        }
    }
    Ok(())
}

fn window(
    ex: WINDOW_EX_STYLE,
    class: PCWSTR,
    title: &str,
    style: WINDOW_STYLE,
    r: [i32; 4],
    owner: Option<HWND>,
) -> Result<HWND, String> {
    // SAFETY: a top-level window of a class registered above.
    let h = unsafe {
        CreateWindowExW(
            ex,
            class,
            &wide(title),
            style,
            r[0],
            r[1],
            r[2],
            r[3],
            owner,
            None,
            None,
            None,
        )
    }
    .map_err(|e| e.to_string())?;
    // Freefall's own windows never reach the model's frames.
    // SAFETY: our own window.
    unsafe {
        let _ = SetWindowDisplayAffinity(h, WDA_EXCLUDEFROMCAPTURE);
    }
    Ok(h)
}

/// The app: returns the process exit code.
pub fn run() -> i32 {
    match run_inner() {
        Ok(()) => 0,
        Err(e) => {
            // SAFETY: an owner-less message box.
            unsafe { MessageBoxW(None, &wide(&e), w!("Freefall"), MB_ICONERROR) };
            1
        }
    }
}

fn run_inner() -> Result<(), String> {
    win::init()?;
    let settings = load_settings();
    // SAFETY: stock system brush.
    let face = HBRUSH((COLOR_BTNFACE.0 + 1) as usize as *mut _);
    register(w!("FreefallMain"), Some(main_proc), face)?;
    register(w!("FreefallConfirm"), Some(confirm_proc), face)?;
    register(w!("FreefallCompanion"), Some(overlay_proc), HBRUSH::default())?;
    register(w!("FreefallInk"), Some(ink_proc), HBRUSH::default())?;
    let main = window(
        WINDOW_EX_STYLE::default(),
        w!("FreefallMain"),
        "Freefall",
        WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
        [CW_USEDEFAULT, 0, 492, 522],
        None,
    )?;
    let confirm = window(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
        w!("FreefallConfirm"),
        "Freefall asks first",
        WS_POPUP | WS_CAPTION | WS_BORDER,
        [40, 40, 420, 110],
        Some(main),
    )?;
    control(
        confirm,
        w!("STATIC"),
        "",
        0,
        Default::default(),
        [12, 10, 392, 36],
        ID_STATUS,
    );
    control(
        confirm,
        w!("BUTTON"),
        "Cancel",
        BS_PUSHBUTTON as u32 | WS_TABSTOP.0,
        Default::default(),
        [228, 52, 84, 26],
        ID_CANCEL,
    );
    control(
        confirm,
        w!("BUTTON"),
        "Now",
        BS_PUSHBUTTON as u32 | WS_TABSTOP.0,
        Default::default(),
        [318, 52, 84, 26],
        ID_NOW,
    );
    let overlay = window(
        WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        w!("FreefallCompanion"),
        "",
        WS_POPUP,
        [0, 0, 360, 32],
        None,
    )?;
    // SAFETY: our own layered window; magenta pixels are transparent.
    unsafe { SetLayeredWindowAttributes(overlay, KEY, 0, LWA_COLORKEY) }.map_err(|e| e.to_string())?;
    let ink = window(
        WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        w!("FreefallInk"),
        "",
        WS_POPUP,
        virtual_screen(),
        None,
    )?;
    // SAFETY: as the companion.
    unsafe { SetLayeredWindowAttributes(ink, KEY, 0, LWA_COLORKEY) }.map_err(|e| e.to_string())?;

    // Ctrl+Space, or Ctrl+Shift+Space when another program has it (as on a
    // Mac with more than one keyboard layout).
    // SAFETY: a hot key for our own window.
    let talk_keys = unsafe {
        if RegisterHotKey(Some(main), HOTKEY_TALK, MOD_CONTROL | MOD_NOREPEAT, VK_SPACE.0 as u32).is_ok() {
            "Ctrl+Space"
        } else if RegisterHotKey(
            Some(main),
            HOTKEY_TALK,
            MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT,
            VK_SPACE.0 as u32,
        )
        .is_ok()
        {
            "Ctrl+Shift+Space"
        } else {
            "the talk keys (unavailable: another program has them)"
        }
    };
    build_main(main, &settings, talk_keys);
    // SAFETY: our own window; the icons live as long as the process.
    unsafe {
        SendMessageW(
            main,
            WM_SETICON,
            Some(WPARAM(ICON_BIG as usize)),
            Some(LPARAM(freefall_icon(32).0 as isize)),
        );
        SendMessageW(
            main,
            WM_SETICON,
            Some(WPARAM(ICON_SMALL as usize)),
            Some(LPARAM(freefall_icon(16).0 as isize)),
        );
    }

    let (to_worker, worker_rx) = mpsc::channel();
    let (to_ui, ui_rx) = mpsc::channel::<ToUi>();
    let main_raw = main.0 as isize;
    let post = move |m: ToUi| {
        if to_ui.send(m).is_ok() {
            // SAFETY: posting to our own window (any thread may post).
            unsafe {
                let _ = PostMessageW(Some(HWND(main_raw as *mut _)), WM_WAKE, WPARAM(0), LPARAM(0));
            }
        }
    };
    let worker_settings = settings.clone();
    let poster: Arc<dyn Fn(ToUi) + Send + Sync> = Arc::new(post.clone());
    let (voice_tx, voice_rx) = mpsc::channel();
    std::thread::spawn(move || speaker(voice_rx));
    let worker_thread = std::thread::spawn(move || worker(worker_rx, post, worker_settings));
    UI.with(|u| {
        *u.borrow_mut() = Some(Ui {
            main,
            overlay,
            ink,
            inks: Vec::new(),
            confirm,
            worker: to_worker,
            from_worker: ui_rx,
            settings,
            talking: None,
            front: None,
            voice: voice_tx,
            post: poster,
            pending: None,
            point: None,
        })
    });
    // SAFETY: an out-of-context hook, called on this thread by its message loop.
    let foreground = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(on_foreground),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    // SAFETY: our icon on our window; the message loop owns the thread.
    unsafe {
        let mut nid = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: main,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_TRAY,
            hIcon: freefall_icon(GetSystemMetrics(SM_CXSMICON)),
            ..Default::default()
        };
        let tip: Vec<u16> = "Freefall".encode_utf16().collect();
        nid.szTip[..tip.len()].copy_from_slice(&tip);
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
        toggle_main(main);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if IsDialogMessageW(main, &msg).as_bool() || IsDialogMessageW(confirm, &msg).as_bool() {
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    // SAFETY: the hook set above (a null one is refused harmlessly).
    let _ = unsafe { UnhookWinEvent(foreground) };
    // Quit was sent on WM_DESTROY: wait for the worker to stop the brain it started.
    let _ = worker_thread.join();
    Ok(())
}
