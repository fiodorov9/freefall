//! The Windows app (`freefall-app`): a notification-area icon, a window to ask
//! in, confirmations, the companion and push to talk, around one brain
//! session. This module is the pure part (what the window shows, how the
//! brain is started, which key the brain needs), tested on any OS; the Win32
//! shell is `win/app.rs`.

use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

use freefall_client_core::lines::{self, Line};
use freefall_client_core::plan::Mapping;
use freefall_client_core::protocol::{BrainEvent, Mode};

/// The brain's loopback port when `FREEFALL_BRAIN_PORT` is not set.
pub const BRAIN_PORT: u16 = 8765;
/// The model when none is saved: the scripted demo, no key and no network.
pub const DEMO_MODEL: &str = "fake:demo";
/// Confirmation countdown, seconds: as the macOS app (Settings > Safety, 1-10, default 3).
pub const COUNTDOWN_S: f64 = 3.0;
/// Where saved keys live in Windows Credential Manager: `Freefall:<ENV NAME>`.
pub const CREDENTIAL_PREFIX: &str = "Freefall:";

/// Worker thread -> window.
#[derive(Debug)]
pub enum ToUi {
    /// The one-line state under the ask field.
    Status(String),
    /// A line for the history (a result, an error).
    Line(String),
    /// A reply from the brain: listed, and spoken when Speak replies is on.
    Say(String),
    /// Where the next command acts (global physical pixels), and what it is.
    Point(Option<[f64; 2]>, String),
    /// Ask the person; send the answer on `reply` (false when the countdown ends).
    Confirm {
        summary: String,
        seconds: f64,
        reply: Sender<bool>,
    },
    /// The task ended: hide the companion.
    Idle,
    /// Guide mode ink to draw (global physical pixels), or `Ink::Clear`.
    Ink(Ink),
}

/// Window -> worker thread.
#[derive(Debug)]
pub enum ToWorker {
    Task(String),
    Stop,
    Mode(Mode),
    /// PCM16, 24 kHz, mono, while the talk keys are held.
    Audio(Vec<u8>),
    /// The talk keys were let go, with the pointer then.
    AudioEnd(Option<[f64; 2]>),
    /// Saved settings changed: a new session (and brain) on the next ask.
    Reconfigure(Settings),
    /// The window that was in front when the person asked (not Freefall's):
    /// the app Background mode works in when no Private app is set.
    Target(Option<isize>),
    Quit,
}

/// What the app remembers between runs (never a key: keys are in Credential
/// Manager). One `name=value` per line in `%APPDATA%\Freefall\app.txt`.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub model: String,
    pub mode: Mode,
    pub drive_allowed: bool,
    /// Speak replies with the Windows voice, on this computer (off by default, as on macOS).
    pub speak: bool,
    /// Private mode: share and read only this app (an executable name, as
    /// `--private`); empty shares the full screen.
    pub private: String,
    /// The person accepted what is sent and to whom (asked once, before any frame).
    pub disclosed_to: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            model: DEMO_MODEL.into(),
            mode: Mode::Background,
            drive_allowed: false,
            speak: false,
            private: String::new(),
            disclosed_to: None,
        }
    }
}

impl Settings {
    pub fn parse(text: &str) -> Settings {
        let mut s = Settings::default();
        for (k, v) in text.lines().filter_map(|l| l.split_once('=')) {
            let v = v.trim();
            match k.trim() {
                "model" if !v.is_empty() => s.model = v.into(),
                "mode" => s.mode = Mode::parse(v).unwrap_or(s.mode),
                "drive_allowed" => s.drive_allowed = v == "true",
                "private" => s.private = v.into(),
                "speak" => s.speak = v == "true",
                "disclosed_to" if !v.is_empty() => s.disclosed_to = Some(v.into()),
                _ => {}
            }
        }
        if s.mode == Mode::Drive && !s.drive_allowed {
            s.mode = Mode::Background;
        }
        s
    }

    pub fn format(&self) -> String {
        format!(
            "model={}\nmode={}\ndrive_allowed={}\nspeak={}\nprivate={}\ndisclosed_to={}\n",
            self.model,
            self.mode.as_str(),
            self.drive_allowed,
            self.speak,
            self.private,
            self.disclosed_to.as_deref().unwrap_or_default()
        )
    }

    /// Who gets the screen, voice and app text for this model.
    pub fn provider(&self) -> String {
        provider_name(&self.model)
    }

    /// The one-time disclosure must be accepted (again when the provider changes).
    pub fn needs_disclosure(&self) -> bool {
        self.disclosed_to.as_deref() != Some(self.provider().as_str())
    }
}

/// The app a session works in: the Private app when one is set; otherwise,
/// in Background mode, the app that was in front when the person asked (as
/// the macOS app acts in the app you are using); otherwise none.
#[derive(Debug, Clone, PartialEq)]
pub enum TargetChoice {
    None,
    Named(String),
    Front(isize),
    /// Background with nothing to work in.
    Missing,
}

pub fn choose_target(s: &Settings, front: Option<isize>) -> TargetChoice {
    let private = s.private.trim();
    if !private.is_empty() {
        return TargetChoice::Named(private.into());
    }
    match (s.mode, front) {
        (Mode::Background, Some(h)) => TargetChoice::Front(h),
        (Mode::Background, None) => TargetChoice::Missing,
        _ => TargetChoice::None,
    }
}

/// An app's name from its image path: `C:\x\Notepad.exe` is `Notepad`.
pub fn app_name(image_path: &str) -> String {
    let file = image_path.rsplit(['\\', '/']).next().unwrap_or(image_path);
    file.strip_suffix(".exe")
        .or_else(|| file.strip_suffix(".EXE"))
        .unwrap_or(file)
        .to_string()
}

/// The app icon, drawn in code (no resource compiler): a Freefall-blue disc
/// with a white dot, edges smoothed. `size`x`size` BGRA pixels, top row first.
pub fn icon_pixels(size: u32) -> Vec<u32> {
    let c = size as f64 / 2.0;
    let cover = |d: f64, r: f64| (r - d + 0.5).clamp(0.0, 1.0);
    let mut px = Vec::with_capacity((size * size) as usize);
    for y in 0..size {
        for x in 0..size {
            let d = ((x as f64 + 0.5 - c).powi(2) + (y as f64 + 0.5 - c).powi(2)).sqrt();
            let disc = cover(d, c - 1.0);
            let dot = cover(d, c * 0.32);
            let (r, g, b) = (
                0x3B as f64 + (255.0 - 0x3B as f64) * dot,
                0x8A as f64 + (255.0 - 0x8A as f64) * dot,
                0xF5 as f64 + (255.0 - 0xF5 as f64) * dot,
            );
            let a = (disc * 255.0).round() as u32;
            px.push(a << 24 | (r.round() as u32) << 16 | (g.round() as u32) << 8 | b.round() as u32);
        }
    }
    px
}

/// One v1 ink line on screen, in global physical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Ink {
    Circle { center: [f64; 2], radius: f64 },
    Arrow { from: [f64; 2], to: [f64; 2] },
    Highlight { rect: [f64; 4] },
    Clear,
}

/// A Guide line (`circle X Y R`, `arrow X1 Y1 X2 Y2`, `highlight X Y W H`,
/// `clear`, in frame pixels) placed on screen with its frame's mapping. Only
/// lines the core accepts as ink (lines::parse) are drawn.
pub fn ink(line: &str, m: &Mapping) -> Option<Ink> {
    if !matches!(lines::parse(line), Ok(Line::Ink { .. })) {
        return None;
    }
    let mut words = line.split_whitespace();
    let verb = words.next()?;
    let n: Vec<i64> = words.map(|w| w.parse().ok()).collect::<Option<_>>()?;
    let at = |x: i64, y: i64| m.to_global(x, y).ok().map(|(x, y)| [x, y]);
    let scale = m.region[2] / m.frame[0].max(1) as f64;
    match (verb, n.as_slice()) {
        ("circle", [x, y, r]) => Some(Ink::Circle {
            center: at(*x, *y)?,
            radius: *r as f64 * scale,
        }),
        ("arrow", [x, y, u, v]) => Some(Ink::Arrow {
            from: at(*x, *y)?,
            to: at(*u, *v)?,
        }),
        ("highlight", [x, y, w, h]) => {
            let [l, t] = at(*x, *y)?;
            Some(Ink::Highlight {
                rect: [
                    l,
                    t,
                    *w as f64 * scale,
                    *h as f64 * m.region[3] / m.frame[1].max(1) as f64,
                ],
            })
        }
        ("clear", []) => Some(Ink::Clear),
        _ => None,
    }
}

pub fn provider_name(model: &str) -> String {
    match model.split(':').next().unwrap_or_default() {
        "openai" | "openai-realtime" => "OpenAI".into(),
        "anthropic" => "Anthropic".into(),
        "gemini" | "gemini-live" | "gemini-computer-use" => "Google".into(),
        "openrouter" => "OpenRouter".into(),
        "deepseek" => "DeepSeek".into(),
        "fake" => "no one (the offline demo)".into(),
        "ollama" | "lmstudio" | "vllm" => "a model on this computer".into(),
        other => other.into(),
    }
}

/// The disclosure, as the macOS app words it.
pub fn disclosure(provider: &str) -> String {
    format!(
        "Freefall sends your screen, your voice and the text of the app you are using to {provider}, \
         while it is running. Press Esc twice to stop everything."
    )
}

/// What the window shows for a brain event, if anything.
pub fn describe(event: &BrainEvent) -> Option<ToUi> {
    match event {
        BrainEvent::Label(l) => Some(ToUi::Status(l.label.clone())),
        BrainEvent::Say(s) => Some(ToUi::Say(s.text.clone())),
        BrainEvent::Error(e) => Some(ToUi::Line(format!("Error: {}", e.message))),
        BrainEvent::TaskUpdated(t) => match t.state.as_str() {
            "done" => Some(ToUi::Line(format!("Done: {}", t.title))),
            "stopped" => Some(ToUi::Line(format!("Stopped: {}", t.title))),
            _ => None,
        },
        _ => None,
    }
}

/// The task is over: done or stopped, or the brain went back to listening
/// (as the core treats "Paused" and "Listening"). Frames stop here.
pub fn task_ended(event: &BrainEvent) -> bool {
    match event {
        BrainEvent::TaskUpdated(t) => matches!(t.state.as_str(), "done" | "stopped"),
        BrainEvent::Label(l) => matches!(l.label.as_str(), "Paused" | "Listening"),
        _ => false,
    }
}

/// How long a confirmation waits, as the macOS app: the brain's countdown,
/// at most the person's limit; an unusable value takes the limit, then 10 s.
pub fn confirm_wait(requested: f64, limit: f64) -> f64 {
    let cap = if limit.is_finite() && limit > 0.0 { limit } else { 10.0 };
    let asked = if requested.is_finite() && requested > 0.0 {
        requested
    } else {
        cap
    };
    asked.min(cap)
}

/// The countdown pill's text.
pub fn countdown_text(summary: &str, left: f64) -> String {
    let left = left.ceil().max(0.0) as u64;
    format!("{summary} in {left} s. Choose Now to do it; otherwise Freefall does not.")
}

/// The loopback port to find or start the brain on: `FREEFALL_BRAIN_PORT`, for
/// a PC where another program already listens on 8765.
pub fn brain_port(env: &dyn Fn(&str) -> Option<String>) -> Result<u16, String> {
    match env("FREEFALL_BRAIN_PORT").filter(|p| !p.trim().is_empty()) {
        None => Ok(BRAIN_PORT),
        Some(p) => match p.trim().parse() {
            Ok(port) if port != 0 => Ok(port),
            _ => Err(format!(
                "FREEFALL_BRAIN_PORT is {p:?}; it needs a port from 1 to 65535."
            )),
        },
    }
}

pub fn brain_url(port: u16) -> String {
    format!("ws://127.0.0.1:{port}/v1/session")
}

/// The brain to start when nothing answers on the brain port: the installed
/// one next to this app (`bin\..\brain\python`, as `freefall-brain.cmd`), else
/// the Python in `FREEFALL_PYTHON` (a source checkout). Isolated (-I) for the
/// installed copy, so nothing on the machine can load code into it.
pub fn brain_launch(
    exe: &Path,
    model: &str,
    port: u16,
    env: &dyn Fn(&str) -> Option<String>,
    exists: &dyn Fn(&Path) -> bool,
) -> Option<(PathBuf, Vec<String>)> {
    let serve = |mut args: Vec<String>| {
        args.extend(["-m", "freefall.cli", "serve", "--provider", model, "--port"].map(String::from));
        args.push(port.to_string());
        args
    };
    let installed = exe.parent()?.parent()?.join("brain").join("python").join("python.exe");
    if exists(&installed) {
        return Some((installed, serve(vec!["-I".into(), "-B".into()])));
    }
    let python = PathBuf::from(env("FREEFALL_PYTHON").filter(|p| !p.trim().is_empty())?);
    exists(&python).then(|| (python, serve(vec!["-B".into()])))
}

/// The environment variable a model's key goes in, as the brain reads it
/// (`config.py`'s DEFAULT_KEY_ENVS); None for models that need no key.
pub fn key_env(model: &str) -> Option<&'static str> {
    match model.split(':').next().unwrap_or_default() {
        "openai" | "openai-realtime" => Some("OPENAI_API_KEY"),
        "anthropic" => Some("ANTHROPIC_API_KEY"),
        "gemini" | "gemini-live" | "gemini-computer-use" => Some("GEMINI_API_KEY"),
        "openrouter" => Some("OPENROUTER_API_KEY"),
        "deepseek" => Some("DEEPSEEK_API_KEY"),
        _ => None,
    }
}

/// The saved keys handed to the brain this app starts: the model's, and an
/// OpenAI key for push-to-talk speech, as the Mac app does
/// (BrainLaunch.brainKeyAccounts).
pub fn brain_key_envs(model: &str) -> Vec<&'static str> {
    let mut envs: Vec<&'static str> = key_env(model).into_iter().collect();
    if !envs.contains(&"OPENAI_API_KEY") {
        envs.push("OPENAI_API_KEY");
    }
    envs
}

/// Taskbars, the notification area, the desktop and Start/Search: never the
/// app a task is about (a tray click puts the taskbar in front).
pub fn shell_surface(class: &str) -> bool {
    matches!(
        class,
        "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "NotifyIconOverflowWindow"
            | "TopLevelWindowForOverflowXamlIsland"
            | "Progman"
            | "WorkerW"
            | "Windows.UI.Core.CoreWindow"
    )
}

/// The modes the window offers; Drive only after the person allowed it.
pub fn modes(drive_allowed: bool) -> Vec<Mode> {
    let mut m = vec![Mode::Background, Mode::DryRun, Mode::Guide];
    if drive_allowed {
        m.push(Mode::Drive);
    }
    m
}

pub fn mode_name(m: Mode) -> &'static str {
    match m {
        Mode::DryRun => "Dry-run: plans, clicks nothing",
        Mode::Background => "Background: works in the app, pointer stays",
        Mode::Guide => "Guide: explains and points, never acts",
        Mode::Drive => "Drive: real mouse and keyboard",
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn the_brain_gets_the_models_key_and_an_openai_key_for_speech() {
        assert_eq!(
            brain_key_envs("gemini:gemini-3.5-flash"),
            ["GEMINI_API_KEY", "OPENAI_API_KEY"]
        );
        assert_eq!(brain_key_envs("openai:gpt-6"), ["OPENAI_API_KEY"]);
        assert_eq!(brain_key_envs("fake:demo"), ["OPENAI_API_KEY"]);
    }

    #[test]
    fn the_taskbar_and_desktop_are_never_the_front_app() {
        for class in [
            "Shell_TrayWnd",
            "Shell_SecondaryTrayWnd",
            "Progman",
            "WorkerW",
            "Windows.UI.Core.CoreWindow",
        ] {
            assert!(shell_surface(class), "{class}");
        }
        for class in [
            "Notepad",
            "ApplicationFrameWindow",
            "Chrome_WidgetWin_1",
            "CabinetWClass",
        ] {
            assert!(!shell_surface(class), "{class}");
        }
    }

    use super::*;
    use freefall_client_core::protocol::{ErrorEvent, LabelUpdated, Say, TaskUpdated};

    #[test]
    fn the_window_shows_labels_replies_errors_and_task_ends() {
        let label = BrainEvent::Label(LabelUpdated {
            label: "Thinking".into(),
            detail: None,
        });
        assert!(matches!(describe(&label), Some(ToUi::Status(s)) if s == "Thinking"));
        let say = BrainEvent::Say(Say { text: "Hi".into() });
        assert!(matches!(describe(&say), Some(ToUi::Say(s)) if s == "Hi"));
        let err = BrainEvent::Error(ErrorEvent {
            code: "audio".into(),
            message: "No speech heard".into(),
            speech_fallback: None,
        });
        assert!(matches!(describe(&err), Some(ToUi::Line(s)) if s == "Error: No speech heard"));
        let task = |state: &str| {
            BrainEvent::TaskUpdated(TaskUpdated {
                task_id: serde_json::json!(1),
                state: state.into(),
                title: "Search".into(),
            })
        };
        assert!(matches!(describe(&task("done")), Some(ToUi::Line(s)) if s == "Done: Search"));
        assert!(describe(&task("running")).is_none());
        assert!(task_ended(&task("done")) && task_ended(&task("stopped")));
        assert!(!task_ended(&task("running")));
        assert!(task_ended(&BrainEvent::Label(LabelUpdated {
            label: "Listening".into(),
            detail: None
        })));
        assert!(!task_ended(&label), "Thinking is still working");
    }

    #[test]
    fn a_confirmation_waits_like_the_mac_app_and_says_what_happens_at_zero() {
        assert_eq!(confirm_wait(30.0, 3.0), 3.0);
        assert_eq!(confirm_wait(2.0, 3.0), 2.0);
        assert_eq!(confirm_wait(f64::NAN, 3.0), 3.0);
        assert_eq!(confirm_wait(0.0, 0.0), 10.0);
        let t = countdown_text("Press Search", 2.2);
        assert!(t.starts_with("Press Search in 3 s"), "{t}");
        assert!(t.contains("otherwise Freefall does not"), "{t}");
    }

    #[test]
    fn the_installed_brain_wins_then_the_source_checkout() {
        let exe = Path::new(r"C:\Program Files\Freefall\bin\freefall-app.exe");
        let installed = Path::new(r"C:\Program Files\Freefall\brain\python\python.exe");
        let none = |_: &str| None;
        let (py, args) = brain_launch(exe, "fake:demo", 8765, &none, &|p| p == installed).unwrap();
        assert_eq!(py, installed);
        assert_eq!(
            args,
            [
                "-I",
                "-B",
                "-m",
                "freefall.cli",
                "serve",
                "--provider",
                "fake:demo",
                "--port",
                "8765"
            ],
            "isolated, as freefall-brain.cmd"
        );
        let dev = |k: &str| (k == "FREEFALL_PYTHON").then(|| r"C:\src\freefall\.venv\Scripts\python.exe".to_string());
        let (py, args) = brain_launch(exe, "openai:x", 8799, &dev, &|p| !p.starts_with(r"C:\Program Files")).unwrap();
        assert_eq!(py, Path::new(r"C:\src\freefall\.venv\Scripts\python.exe"));
        assert_eq!(args[0], "-B");
        assert_eq!(
            args[args.len() - 2..],
            ["--port", "8799"],
            "the port the app connects to"
        );
        assert!(
            brain_launch(exe, "x", 8765, &none, &|_| false).is_none(),
            "nothing found: say so, start nothing"
        );
        assert!(
            brain_launch(exe, "x", 8765, &dev, &|_| false).is_none(),
            "a missing python is not run"
        );
    }

    #[test]
    fn the_brain_port_moves_when_another_program_has_8765() {
        let set = |v: &str| brain_port(&|k| (k == "FREEFALL_BRAIN_PORT").then(|| v.to_string()));
        assert_eq!(brain_port(&|_| None), Ok(8765));
        assert_eq!(set(" "), Ok(8765), "blank is unset");
        assert_eq!(set(" 8799 "), Ok(8799));
        assert_eq!(brain_url(8799), "ws://127.0.0.1:8799/v1/session");
        for bad in ["0", "65536", "-1", "brain"] {
            assert!(
                set(bad).is_err(),
                "{bad} must not fall back to a port another program may hold"
            );
        }
    }

    #[test]
    fn keys_go_in_the_variable_the_brain_reads() {
        assert_eq!(
            key_env("openrouter:google/gemini-3.1-flash-lite"),
            Some("OPENROUTER_API_KEY")
        );
        assert_eq!(key_env("anthropic:claude-haiku-5-5"), Some("ANTHROPIC_API_KEY"));
        assert_eq!(key_env("fake:demo"), None);
        assert_eq!(key_env("ollama:llama4"), None, "local models need no key");
    }

    #[test]
    fn settings_round_trip_and_never_start_in_drive_unless_allowed() {
        let s = Settings {
            model: "openrouter:google/gemini-3.1-flash-lite".into(),
            mode: Mode::Guide,
            drive_allowed: true,
            speak: true,
            private: "notepad".into(),
            disclosed_to: Some("OpenRouter".into()),
        };
        assert_eq!(Settings::parse(&s.format()), s);
        assert_eq!(Settings::parse(""), Settings::default());
        let sneaky = Settings::parse("mode=drive\ndrive_allowed=false\n");
        assert_eq!(sneaky.mode, Mode::Background, "Drive needs its own consent");
        assert!(!s.needs_disclosure());
        let other = Settings {
            model: "openai:gpt-6".into(),
            ..s
        };
        assert!(other.needs_disclosure(), "a new provider is asked again");
        assert!(disclosure("OpenAI").contains("your screen, your voice"));
    }

    #[test]
    fn background_works_in_the_private_app_or_the_app_in_front() {
        let mut s = Settings::default();
        assert_eq!(choose_target(&s, Some(7)), TargetChoice::Front(7));
        assert_eq!(choose_target(&s, None), TargetChoice::Missing);
        s.private = " notepad ".into();
        assert_eq!(
            choose_target(&s, Some(7)),
            TargetChoice::Named("notepad".into()),
            "Private wins"
        );
        s.private.clear();
        s.mode = Mode::DryRun;
        assert_eq!(
            choose_target(&s, Some(7)),
            TargetChoice::None,
            "full screen outside Background"
        );
        assert_eq!(app_name(r"C:\Windows\System32\notepad.exe"), "notepad");
        assert_eq!(app_name("Calc.EXE"), "Calc");
    }

    #[test]
    fn the_icon_is_a_round_opaque_disc_on_a_clear_square() {
        let px = icon_pixels(32);
        assert_eq!(px.len(), 32 * 32);
        let alpha = |x: usize, y: usize| px[y * 32 + x] >> 24;
        assert_eq!(alpha(0, 0), 0, "corners are clear");
        assert_eq!(alpha(16, 16), 255);
        assert_eq!(px[16 * 32 + 16] & 0x00FF_FFFF, 0x00FF_FFFF, "a white dot in the middle");
        assert_eq!(px[16 * 32 + 4] & 0x00FF_FFFF, 0x003B_8AF5, "Freefall blue around it");
    }

    #[test]
    fn guide_ink_lands_where_the_frame_pixels_are_on_screen() {
        // A 960x540 frame of a 1920x1080 display whose origin is (100, 0).
        let m = Mapping {
            region: [100.0, 0.0, 1920.0, 1080.0],
            frame: [960, 540],
        };
        assert_eq!(
            ink("circle 10 20 5", &m),
            Some(Ink::Circle {
                center: [121.0, 41.0],
                radius: 10.0
            })
        );
        assert_eq!(
            ink("arrow 0 0 10 0", &m),
            Some(Ink::Arrow {
                from: [101.0, 1.0],
                to: [121.0, 1.0]
            })
        );
        assert_eq!(
            ink("highlight 10 20 30 40", &m),
            Some(Ink::Highlight {
                rect: [121.0, 41.0, 60.0, 80.0]
            })
        );
        assert_eq!(ink("clear", &m), Some(Ink::Clear));
        for not_ink in [
            "click 10 20",
            "circle 10 20 0",
            "circle 5000 20 5",
            "box 1 2 3 4",
            "say \"circle 1 2 3\"",
        ] {
            assert_eq!(ink(not_ink, &m), None, "{not_ink}");
        }
    }

    #[test]
    fn drive_is_offered_only_when_allowed() {
        assert!(!modes(false).contains(&Mode::Drive));
        assert_eq!(modes(true).last(), Some(&Mode::Drive));
        assert_eq!(modes(false)[0], Mode::Background, "the app default, as on macOS");
    }
}
