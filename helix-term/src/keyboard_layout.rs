use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::Duration;

use helix_view::editor::KeyboardLayoutConfig;

use crate::compositor::InputLayoutKind;

const SYNC_WAIT_TIMEOUT: Duration = Duration::from_millis(250);

trait LayoutBackend: Send + 'static {
    fn get_layout(&mut self) -> Option<String>;
    fn set_layout(&mut self, layout: &str);
}

struct CommandBackend {
    get_command: Vec<String>,
    set_command: Vec<String>,
}

impl CommandBackend {
    fn run_capture(argv: &[String]) -> Option<String> {
        let (program, args) = argv.split_first()?;
        let output = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8(output.stdout).ok()?;
        let first_line = text.lines().next()?.trim();
        if first_line.is_empty() {
            None
        } else {
            Some(first_line.to_owned())
        }
    }
}

impl LayoutBackend for CommandBackend {
    fn get_layout(&mut self) -> Option<String> {
        Self::run_capture(&self.get_command)
    }

    fn set_layout(&mut self, layout: &str) {
        let Some((program, args)) = self.set_command.split_first() else {
            return;
        };
        let status = Command::new(program)
            .args(args)
            .arg(layout)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if let Err(err) = status {
            log::debug!("keyboard_layout: failed to execute set command '{program}': {err}");
        }
    }
}

#[derive(Debug)]
struct LayoutState {
    normal: String,
    current_kind: InputLayoutKind,
    insert_layout: Option<String>,
    external_layout: Option<String>,
    forced_normal: bool,
    focused: bool,
}

impl LayoutState {
    fn new(normal: String, initial_kind: InputLayoutKind) -> Self {
        Self {
            normal,
            current_kind: initial_kind,
            insert_layout: None,
            external_layout: None,
            forced_normal: false,
            focused: true,
        }
    }

    fn on_startup<B: LayoutBackend>(&mut self, backend: &mut B) {
        self.focused = true;
        if matches!(
            self.current_kind,
            InputLayoutKind::NormalCommand | InputLayoutKind::CommandPrompt
        ) {
            if let Some(cur) = backend.get_layout() {
                self.external_layout = Some(cur.clone());
                self.insert_layout = Some(cur.clone());
                if cur != self.normal {
                    backend.set_layout(&self.normal);
                    self.forced_normal = true;
                }
            }
        }
    }

    fn on_context_change<B: LayoutBackend>(&mut self, next_kind: InputLayoutKind, backend: &mut B) {
        let prev_kind = self.current_kind;
        self.current_kind = next_kind;
        if !self.focused || prev_kind == next_kind {
            return;
        }

        match (prev_kind, next_kind) {
            (_, InputLayoutKind::TextInput) => {
                // Entering Insert mode or a text-search prompt (`/`, `?`, `s`, `Space-/`).
                // If the user manually switched to a non-normal layout while in Normal mode,
                // keep it and record it; otherwise restore the saved insert layout.
                match backend.get_layout() {
                    Some(cur) if cur != self.normal => {
                        self.insert_layout = Some(cur);
                    }
                    _ => {
                        if let Some(saved) = self.insert_layout.as_deref() {
                            if saved != self.normal {
                                backend.set_layout(saved);
                            }
                        }
                    }
                }
                self.forced_normal = false;
            }
            (InputLayoutKind::TextInput, _) => {
                // Leaving Insert mode or a text-search prompt: save active layout and force US.
                if let Some(cur) = backend.get_layout() {
                    self.insert_layout = Some(cur.clone());
                    self.external_layout = Some(cur.clone());
                    if cur != self.normal {
                        backend.set_layout(&self.normal);
                        self.forced_normal = true;
                    } else {
                        self.forced_normal = false;
                    }
                }
            }
            (_, InputLayoutKind::CommandPrompt) => {
                // Entering `:` or another command/file picker from Normal mode.
                // Force US even if the user manually switched layout in Normal mode,
                // without overwriting `insert_layout`.
                if let Some(cur) = backend.get_layout() {
                    if cur != self.normal {
                        self.external_layout = Some(cur);
                        backend.set_layout(&self.normal);
                        self.forced_normal = true;
                    }
                }
            }
            _ => {
                // NormalCommand <-> TextCharMotion (`f`/`t`/`r`) or CommandPrompt -> NormalCommand:
                // keep whatever OS layout is currently active.
            }
        }
    }

    fn on_focus_lost<B: LayoutBackend>(&mut self, backend: &mut B) {
        self.focused = false;
        if self.forced_normal {
            let still_normal = backend.get_layout().is_none_or(|cur| cur == self.normal);
            if still_normal {
                if let Some(ext) = self.external_layout.as_deref() {
                    if ext != self.normal {
                        backend.set_layout(ext);
                    }
                }
            }
            self.forced_normal = false;
        }
    }

    fn on_focus_gained<B: LayoutBackend>(
        &mut self,
        current_kind: InputLayoutKind,
        backend: &mut B,
    ) {
        self.focused = true;
        self.current_kind = current_kind;
        if matches!(
            current_kind,
            InputLayoutKind::NormalCommand | InputLayoutKind::CommandPrompt
        ) {
            if let Some(cur) = backend.get_layout() {
                self.external_layout = Some(cur.clone());
                if cur != self.normal {
                    backend.set_layout(&self.normal);
                    self.forced_normal = true;
                } else {
                    self.forced_normal = false;
                }
            }
        }
    }
}

enum WorkerMsg {
    ContextChange(InputLayoutKind),
    FocusLost,
    FocusGained(InputLayoutKind),
    RestoreSync(Sender<()>),
    Shutdown(Sender<()>),
}

pub struct KeyboardLayoutManager {
    config: KeyboardLayoutConfig,
    last_kind: InputLayoutKind,
    tx: Option<Sender<WorkerMsg>>,
}

impl KeyboardLayoutManager {
    pub fn new(config: &KeyboardLayoutConfig, initial_kind: InputLayoutKind) -> Self {
        let tx = Self::spawn_worker(config, initial_kind);
        Self {
            config: config.clone(),
            last_kind: initial_kind,
            tx,
        }
    }

    fn is_ssh_session() -> bool {
        std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some()
    }

    fn spawn_worker(
        config: &KeyboardLayoutConfig,
        initial_kind: InputLayoutKind,
    ) -> Option<Sender<WorkerMsg>> {
        if !config.enable {
            return None;
        }
        if config.disable_over_ssh && Self::is_ssh_session() {
            log::debug!("keyboard_layout: disabled inside SSH session");
            return None;
        }
        if config.get_command.is_empty() || config.set_command.is_empty() {
            log::warn!("keyboard_layout: enabled but get-command or set-command is empty");
            return None;
        }
        if config.normal.is_none() && config.normal_command.is_empty() {
            log::warn!("keyboard_layout: enabled but neither normal nor normal-command is set");
            return None;
        }

        let config = config.clone();
        let (tx, rx) = mpsc::channel();
        let builder = thread::Builder::new().name("helix-kbd-layout".into());
        match builder.spawn(move || {
            let resolved_normal = if !config.normal_command.is_empty() {
                CommandBackend::run_capture(&config.normal_command).or(config.normal.clone())
            } else {
                config.normal.clone()
            };
            let Some(normal) = resolved_normal else {
                log::debug!("keyboard_layout: failed to resolve normal layout identifier");
                return;
            };

            let mut backend = CommandBackend {
                get_command: config.get_command,
                set_command: config.set_command,
            };
            let mut state = LayoutState::new(normal, initial_kind);
            state.on_startup(&mut backend);

            for msg in rx {
                match msg {
                    WorkerMsg::ContextChange(kind) => state.on_context_change(kind, &mut backend),
                    WorkerMsg::FocusLost => state.on_focus_lost(&mut backend),
                    WorkerMsg::FocusGained(kind) => state.on_focus_gained(kind, &mut backend),
                    WorkerMsg::RestoreSync(done) => {
                        state.on_focus_lost(&mut backend);
                        let _ = done.send(());
                    }
                    WorkerMsg::Shutdown(done) => {
                        state.on_focus_lost(&mut backend);
                        let _ = done.send(());
                        break;
                    }
                }
            }
        }) {
            Ok(_) => Some(tx),
            Err(err) => {
                log::warn!("keyboard_layout: failed to spawn worker thread: {err}");
                None
            }
        }
    }

    pub fn reconfigure(&mut self, config: &KeyboardLayoutConfig, current_kind: InputLayoutKind) {
        if &self.config == config {
            return;
        }
        self.shutdown_sync();
        self.config = config.clone();
        self.last_kind = current_kind;
        self.tx = Self::spawn_worker(config, current_kind);
    }

    pub fn sync_context(&mut self, kind: InputLayoutKind) {
        if kind == self.last_kind {
            return;
        }
        self.last_kind = kind;
        if let Some(tx) = &self.tx {
            let _ = tx.send(WorkerMsg::ContextChange(kind));
        }
    }

    pub fn on_focus_lost(&mut self) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(WorkerMsg::FocusLost);
        }
    }

    pub fn on_focus_gained(&mut self, current_kind: InputLayoutKind) {
        self.last_kind = current_kind;
        if let Some(tx) = &self.tx {
            let _ = tx.send(WorkerMsg::FocusGained(current_kind));
        }
    }

    pub fn on_suspend(&mut self) {
        if let Some(tx) = &self.tx {
            let (done_tx, done_rx) = mpsc::channel();
            if tx.send(WorkerMsg::RestoreSync(done_tx)).is_ok() {
                let _ = done_rx.recv_timeout(SYNC_WAIT_TIMEOUT);
            }
        }
    }

    pub fn on_resume(&mut self, current_kind: InputLayoutKind) {
        self.on_focus_gained(current_kind);
    }

    pub fn shutdown_sync(&mut self) {
        if let Some(tx) = self.tx.take() {
            let (done_tx, done_rx) = mpsc::channel();
            if tx.send(WorkerMsg::Shutdown(done_tx)).is_ok() {
                let _ = done_rx.recv_timeout(SYNC_WAIT_TIMEOUT);
            }
        }
    }
}

impl Drop for KeyboardLayoutManager {
    fn drop(&mut self) {
        self.shutdown_sync();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockBackend {
        current: String,
        history: Vec<String>,
    }

    impl MockBackend {
        fn new(initial: &str) -> Self {
            Self {
                current: initial.to_owned(),
                history: Vec::new(),
            }
        }

        fn user_switch(&mut self, layout: &str) {
            self.current = layout.to_owned();
        }
    }

    impl LayoutBackend for MockBackend {
        fn get_layout(&mut self) -> Option<String> {
            Some(self.current.clone())
        }

        fn set_layout(&mut self, layout: &str) {
            self.current = layout.to_owned();
            self.history.push(layout.to_owned());
        }
    }

    #[test]
    fn insert_and_search_restore_saved_layout_while_command_stays_us() {
        let mut backend = MockBackend::new("us");
        let mut state = LayoutState::new("us".into(), InputLayoutKind::NormalCommand);
        state.on_startup(&mut backend);
        assert_eq!(backend.current, "us");

        // Enter Insert and switch to Russian.
        state.on_context_change(InputLayoutKind::TextInput, &mut backend);
        assert_eq!(backend.current, "us");
        backend.user_switch("ru");

        // Leave Insert -> Normal: saves "ru", switches to "us".
        state.on_context_change(InputLayoutKind::NormalCommand, &mut backend);
        assert_eq!(backend.current, "us");

        // Open `:` command prompt: stays "us".
        state.on_context_change(InputLayoutKind::CommandPrompt, &mut backend);
        assert_eq!(backend.current, "us");
        state.on_context_change(InputLayoutKind::NormalCommand, &mut backend);
        assert_eq!(backend.current, "us");

        // Open `/` search prompt: restores "ru"!
        state.on_context_change(InputLayoutKind::TextInput, &mut backend);
        assert_eq!(backend.current, "ru");

        // Close `/` search prompt: switches back to "us".
        state.on_context_change(InputLayoutKind::NormalCommand, &mut backend);
        assert_eq!(backend.current, "us");

        // Re-enter Insert: restores "ru".
        state.on_context_change(InputLayoutKind::TextInput, &mut backend);
        assert_eq!(backend.current, "ru");
    }

    #[test]
    fn focus_lost_restores_external_without_clobbering_insert_layout() {
        let mut backend = MockBackend::new("us");
        let mut state = LayoutState::new("us".into(), InputLayoutKind::NormalCommand);
        state.on_startup(&mut backend);

        // Type Russian in Insert, then Esc.
        state.on_context_change(InputLayoutKind::TextInput, &mut backend);
        backend.user_switch("ru");
        state.on_context_change(InputLayoutKind::NormalCommand, &mut backend);
        assert_eq!(backend.current, "us");

        // Alt-tab out -> restores "ru".
        state.on_focus_lost(&mut backend);
        assert_eq!(backend.current, "ru");

        // Switch to "us" in another app, then alt-tab back to Helix Normal mode.
        backend.user_switch("us");
        state.on_focus_gained(InputLayoutKind::NormalCommand, &mut backend);
        assert_eq!(backend.current, "us");

        // Pressing `i` still restores Helix's saved "ru" insert layout.
        state.on_context_change(InputLayoutKind::TextInput, &mut backend);
        assert_eq!(backend.current, "ru");
    }

    #[test]
    fn manual_switch_in_normal_mode_is_respected_for_char_motions_and_search_but_not_command() {
        let mut backend = MockBackend::new("us");
        let mut state = LayoutState::new("us".into(), InputLayoutKind::NormalCommand);
        state.on_startup(&mut backend);

        // User manually switches to "ru" in Normal mode.
        backend.user_switch("ru");

        // Character motion (`f`/`t`/`r`) keeps "ru".
        state.on_context_change(InputLayoutKind::TextCharMotion, &mut backend);
        assert_eq!(backend.current, "ru");
        state.on_context_change(InputLayoutKind::NormalCommand, &mut backend);
        assert_eq!(backend.current, "ru");

        // Opening `/` respects the manually switched "ru" instead of reverting to stale "us".
        state.on_context_change(InputLayoutKind::TextInput, &mut backend);
        assert_eq!(backend.current, "ru");
        state.on_context_change(InputLayoutKind::NormalCommand, &mut backend);
        assert_eq!(backend.current, "us");

        // User manually switches to "ru" again, then presses `:` -> forces "us".
        backend.user_switch("ru");
        state.on_context_change(InputLayoutKind::CommandPrompt, &mut backend);
        assert_eq!(backend.current, "us");
    }
}
