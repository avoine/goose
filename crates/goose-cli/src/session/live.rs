//! Live view of another client's activity on a shared ACP session.

use std::collections::HashMap;
use std::io::Write;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;

use goose::acp::{AcpLiveNotification, AcpSessionActivity};
use rustyline::ExternalPrinter;

use super::{output, CompletionCache};

enum LiveMessage {
    Update(AcpLiveNotification),
    Flush(Sender<()>),
}

pub(super) struct LiveUpdates {
    sender: Option<Sender<LiveMessage>>,
    thread: Option<JoinHandle<()>>,
}

impl LiveUpdates {
    pub(super) fn start(
        external_printer: Option<Box<dyn ExternalPrinter + Send>>,
        completion_cache: Arc<std::sync::RwLock<CompletionCache>>,
    ) -> Self {
        let (sender, receiver) = mpsc::channel();
        let listener_sender = sender.clone();
        goose::acp::set_live_update_listener(Some(Arc::new(move |notification| {
            let _ = listener_sender.send(LiveMessage::Update(notification));
        })));
        goose::acp::set_commands_listener(Some(Arc::new(move |commands| {
            if let Ok(mut cache) = completion_cache.write() {
                cache.agent_commands = commands;
            }
        })));
        let printer = LivePrinter {
            external: external_printer,
        };
        let thread = std::thread::Builder::new()
            .name("goose-live-updates".to_string())
            .spawn(move || render_updates(receiver, printer))
            .ok();
        Self {
            sender: Some(sender),
            thread,
        }
    }

    pub(super) fn flush(&self) {
        let Some(sender) = &self.sender else {
            return;
        };
        let (done_tx, done_rx) = mpsc::channel();
        if sender.send(LiveMessage::Flush(done_tx)).is_ok() {
            let _ = done_rx.recv();
        }
    }
}

impl Drop for LiveUpdates {
    fn drop(&mut self) {
        goose::acp::set_live_update_listener(None);
        goose::acp::set_commands_listener(None);
        self.sender.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct LivePrinter {
    external: Option<Box<dyn ExternalPrinter + Send>>,
}

impl LivePrinter {
    fn print(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let text = if text.ends_with('\n') {
            text.to_owned()
        } else {
            format!("{text}\n")
        };
        if let Some(printer) = self.external.as_mut() {
            let _ = printer.print(text);
        } else {
            let mut stdout = std::io::stdout();
            let _ = stdout.write_all(text.as_bytes());
            let _ = stdout.flush();
        }
    }
}

fn strip_remote_prompt_prefix(text: &str) -> &str {
    text.strip_prefix("Terminal : ").unwrap_or(text)
}

fn render_updates(receiver: Receiver<LiveMessage>, mut printer: LivePrinter) {
    let mut tools: HashMap<String, String> = HashMap::new();
    let mut separate_next_prompt = false;

    while let Ok(message) = receiver.recv() {
        let notification = match message {
            LiveMessage::Update(notification) => notification,
            LiveMessage::Flush(done) => {
                let _ = done.send(());
                continue;
            }
        };
        let prompt_in_flight = notification.prompt_in_flight;
        match notification.activity {
            AcpSessionActivity::UserMessage(text) => {
                if separate_next_prompt {
                    printer.print("\n");
                }
                let text = output::sanitize_terminal_line(strip_remote_prompt_prefix(&text));
                printer.print(&format!("> {text}\n\n"));
                separate_next_prompt = false;
            }
            AcpSessionActivity::AgentMessage(text) => {
                if prompt_in_flight {
                    continue;
                }
                let rendered = output::render_markdown_to_string(&text, output::get_theme());
                printer.print(&rendered);
                separate_next_prompt = true;
            }
            AcpSessionActivity::AgentThought(_) => {}
            AcpSessionActivity::ToolCall { id, title, input } => {
                if prompt_in_flight {
                    continue;
                }
                tools.insert(id, title.clone());
                printer.print(&output::render_live_tool_call(&title, input.as_ref()));
                separate_next_prompt = true;
            }
            AcpSessionActivity::ToolCallFinished {
                id,
                title,
                is_error,
                output: result,
            } => {
                if prompt_in_flight {
                    continue;
                }
                let title = title.or_else(|| tools.remove(&id));
                let rendered =
                    output::render_live_tool_result(title.as_deref(), result.as_deref(), is_error);
                if !rendered.is_empty() {
                    printer.print(&rendered);
                    separate_next_prompt = true;
                }
            }
        }
    }
}
