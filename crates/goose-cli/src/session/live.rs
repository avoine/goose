//! Live view of another client's activity on a shared ACP session.

use std::collections::HashMap;
use std::io::Write;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use goose::acp::{AcpLiveNotification, AcpSessionActivity};
use rustyline::ExternalPrinter;

use super::output;

/// Agents stream replies a few tokens at a time. Text is held until the
/// activity changes or the stream pauses, so markdown spanning chunks (code
/// fences, lists, tables) is rendered as one block.
const TEXT_IDLE_FLUSH: Duration = Duration::from_millis(400);

enum LiveMessage {
    Update(AcpLiveNotification),
    BeginReplay { show: bool },
    EndReplay(Sender<bool>),
}

pub(super) struct LiveUpdates {
    sender: Option<Sender<LiveMessage>>,
    thread: Option<JoinHandle<()>>,
}

impl LiveUpdates {
    pub(super) fn start(external_printer: Option<Box<dyn ExternalPrinter + Send>>) -> Self {
        let (sender, receiver) = mpsc::channel();
        let listener_sender = sender.clone();
        goose::acp::set_live_update_listener(Some(Arc::new(move |notification| {
            let _ = listener_sender.send(LiveMessage::Update(notification));
        })));
        let printer = LivePrinter {
            external: external_printer,
        };
        let thread = std::thread::Builder::new()
            .name("goose-live-updates".to_string())
            .spawn(move || {
                LiveRenderer::new(printer).run(receiver);
            })
            .ok();
        Self {
            sender: Some(sender),
            thread,
        }
    }

    /// Starts collecting a `session/load` history replay, printing it only
    /// when `show` is set.
    pub(super) fn begin_replay(&self, show: bool) {
        if let Some(sender) = &self.sender {
            let _ = sender.send(LiveMessage::BeginReplay { show });
        }
    }

    /// Ends the replay started by [`Self::begin_replay`], returning whether the
    /// agent replayed any conversation.
    pub(super) fn end_replay(&self) -> bool {
        let Some(sender) = &self.sender else {
            return false;
        };
        let (done_tx, done_rx) = mpsc::channel();
        if sender.send(LiveMessage::EndReplay(done_tx)).is_err() {
            return false;
        }
        done_rx.recv().unwrap_or(false)
    }
}

impl Drop for LiveUpdates {
    fn drop(&mut self) {
        goose::acp::set_live_update_listener(None);
        self.sender.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

trait LiveOutput {
    fn print(&mut self, text: &str);
}

struct LivePrinter {
    external: Option<Box<dyn ExternalPrinter + Send>>,
}

impl LiveOutput for LivePrinter {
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingKind {
    User,
    Agent,
    Thinking,
}

struct LiveRenderer<P> {
    printer: P,
    tools: HashMap<String, String>,
    pending: Option<(PendingKind, String)>,
    separate_next_prompt: bool,
    muted: bool,
    replayed: bool,
}

impl<P: LiveOutput> LiveRenderer<P> {
    fn new(printer: P) -> Self {
        Self {
            printer,
            tools: HashMap::new(),
            pending: None,
            separate_next_prompt: false,
            muted: false,
            replayed: false,
        }
    }

    fn run(mut self, receiver: Receiver<LiveMessage>) -> P {
        loop {
            let message = if self.pending.is_some() {
                match receiver.recv_timeout(TEXT_IDLE_FLUSH) {
                    Ok(message) => message,
                    Err(RecvTimeoutError::Timeout) => {
                        self.flush_text();
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match receiver.recv() {
                    Ok(message) => message,
                    Err(_) => break,
                }
            };
            match message {
                LiveMessage::Update(notification) => self.handle(notification),
                LiveMessage::BeginReplay { show } => {
                    self.flush_text();
                    self.muted = !show;
                    self.replayed = false;
                }
                LiveMessage::EndReplay(done) => {
                    self.flush_text();
                    self.muted = false;
                    let _ = done.send(std::mem::take(&mut self.replayed));
                }
            }
        }
        self.flush_text();
        self.printer
    }

    fn handle(&mut self, notification: AcpLiveNotification) {
        self.replayed = true;
        let prompt_in_flight = notification.prompt_in_flight;
        match notification.activity {
            AcpSessionActivity::UserMessage(text) => self.push_text(PendingKind::User, &text),
            AcpSessionActivity::AgentMessage(text) => {
                if !prompt_in_flight {
                    self.push_text(PendingKind::Agent, &text);
                }
            }
            AcpSessionActivity::AgentThought(text) => {
                if !prompt_in_flight {
                    self.push_text(PendingKind::Thinking, &text);
                }
            }
            AcpSessionActivity::ToolCall { id, title, input } => {
                if prompt_in_flight {
                    return;
                }
                self.flush_text();
                self.tools.insert(id, title.clone());
                self.print(&output::render_live_tool_call(&title, input.as_ref()));
                self.separate_next_prompt = true;
            }
            AcpSessionActivity::ToolCallFinished {
                id,
                title,
                is_error,
                output: result,
            } => {
                if prompt_in_flight {
                    return;
                }
                self.flush_text();
                let title = title.or_else(|| self.tools.remove(&id));
                let rendered =
                    output::render_live_tool_result(title.as_deref(), result.as_deref(), is_error);
                if !rendered.is_empty() {
                    self.print(&rendered);
                    self.separate_next_prompt = true;
                }
            }
        }
    }

    fn push_text(&mut self, kind: PendingKind, text: &str) {
        match &mut self.pending {
            Some((pending_kind, buffer)) if *pending_kind == kind => buffer.push_str(text),
            _ => {
                self.flush_text();
                self.pending = Some((kind, text.to_string()));
            }
        }
    }

    fn flush_text(&mut self) {
        let Some((kind, text)) = self.pending.take() else {
            return;
        };
        match kind {
            PendingKind::User => {
                if self.separate_next_prompt {
                    self.print("\n");
                }
                let text = output::sanitize_terminal_line(&text);
                let quoted = text
                    .trim_end()
                    .lines()
                    .map(|line| format!("> {line}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                self.print(&format!("{quoted}\n\n"));
                self.separate_next_prompt = false;
            }
            PendingKind::Agent => {
                let text = output::sanitize_terminal_line(&text);
                let rendered = output::render_markdown_to_string(&text, output::get_theme());
                self.print(&rendered);
                self.separate_next_prompt = true;
            }
            PendingKind::Thinking => {
                if let Some(rendered) = output::render_live_thinking(&text) {
                    self.print(&rendered);
                    self.separate_next_prompt = true;
                }
            }
        }
    }

    fn print(&mut self, text: &str) {
        if !self.muted {
            self.printer.print(text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Captured(Vec<String>);

    impl LiveOutput for Captured {
        fn print(&mut self, text: &str) {
            self.0.push(text.to_string());
        }
    }

    fn update(activity: AcpSessionActivity) -> LiveMessage {
        LiveMessage::Update(AcpLiveNotification {
            activity,
            prompt_in_flight: false,
        })
    }

    fn render(messages: Vec<LiveMessage>) -> Vec<String> {
        let (sender, receiver) = mpsc::channel();
        for message in messages {
            sender.send(message).unwrap();
        }
        drop(sender);
        let mut renderer = LiveRenderer::new(Captured::default());
        let mut printed = Vec::new();
        while let Ok(message) = receiver.recv() {
            match message {
                LiveMessage::Update(notification) => renderer.handle(notification),
                _ => unreachable!(),
            }
            printed.append(&mut renderer.printer.0);
        }
        renderer.flush_text();
        printed.append(&mut renderer.printer.0);
        printed
    }

    #[test]
    fn agent_chunks_are_rendered_as_one_block() {
        let printed = render(vec![
            update(AcpSessionActivity::UserMessage("hi".to_string())),
            update(AcpSessionActivity::AgentMessage("Hello".to_string())),
            update(AcpSessionActivity::AgentMessage(" world".to_string())),
            update(AcpSessionActivity::AgentMessage("!".to_string())),
        ]);

        assert_eq!(printed.len(), 2, "{printed:?}");
        assert_eq!(printed[0], "> hi\n\n");
        assert!(printed[1].contains("Hello world!"), "{:?}", printed[1]);
    }

    #[test]
    fn tool_call_flushes_pending_text_first() {
        let printed = render(vec![
            update(AcpSessionActivity::AgentMessage("Let me".to_string())),
            update(AcpSessionActivity::AgentMessage(" check".to_string())),
            update(AcpSessionActivity::ToolCall {
                id: "1".to_string(),
                title: "shell".to_string(),
                input: None,
            }),
        ]);

        assert_eq!(printed.len(), 2, "{printed:?}");
        assert!(printed[0].contains("Let me check"));
        assert!(printed[1].contains("shell"));
    }

    #[test]
    fn muted_replay_is_counted_but_not_printed() {
        let (sender, receiver) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        sender
            .send(LiveMessage::BeginReplay { show: false })
            .unwrap();
        sender
            .send(update(AcpSessionActivity::AgentMessage(
                "old answer".to_string(),
            )))
            .unwrap();
        sender.send(LiveMessage::EndReplay(done_tx)).unwrap();
        drop(sender);

        let renderer = LiveRenderer::new(Captured::default());
        let handle = std::thread::spawn(move || renderer.run(receiver));

        assert!(done_rx.recv().unwrap());
        assert!(handle.join().unwrap().0.is_empty());
    }
}
