// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
//! Headless server mode — runs the zynk event loop without a real terminal.
//!
//! The server:
//! - Does not enter raw mode or read stdin
//! - Creates and listens on both `zynk.sock` (existing JSON API) and
//!   `zynk-client.sock` (new binary protocol)
//! - Initializes AppState and all PTYs from session restore or fresh state
//! - Runs the main event loop (drain events, drain API requests, scheduled tasks)
//! - Renders to a virtual ratatui Buffer in memory
//! - Accepts client connections on the client socket
//! - Streams frames to connected clients after each render
//! - Routes client input events through the existing input pipeline
//! - Continues running after client disconnect
//! - Handles stale socket cleanup, explicit server stop, minimum terminal size,
//!   and pane spawn failure during restore

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyModifiers, MouseEventKind};
use interprocess::local_socket::traits::Listener as _;
use interprocess::local_socket::ListenerNonblockingMode;
use ratatui::layout::Rect;
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

use base64::Engine;
use bytes::Bytes;

use crate::api;
use crate::app;
use crate::config;
use crate::events::AppEvent;
use crate::ipc::{
    bind_local_listener, remove_socket_file_if_owned, socket_file_identity, LocalListener,
    SocketFileIdentity,
};
use crate::protocol::{
    self, AttachScrollDirection, AttachScrollSource, FrameData, ServerMessage, MAX_FRAME_SIZE,
    MAX_GRAPHICS_FRAME_SIZE,
};
use crate::server::client_accept::{
    accept_pending_client_connections, reject_pending_client_connections,
};
use crate::server::client_transport::{PasteRejectionOrigin, ServerEvent};
use crate::server::clients::{
    events_include_interaction, latest_app_client, render_targets, terminal_stream_client_ids,
    ClientConnection, ClientConnectionMode, DeferredRender,
};
use crate::server::keybindings::{app_keybindings, apply_keybindings};
use crate::server::notifications::{
    should_forward_toast_to_clients, toast_message_from_state_change, toast_notify_kind,
};
use crate::server::socket_paths::{
    client_socket_path, prepare_socket_path, restrict_socket_permissions,
};
use crate::server::terminal_attach::paste_payload_for_runtime;

mod pane_graphics;

#[cfg(test)]
use pane_graphics::frame_pane_graphics_for_client;
use pane_graphics::RetainedGraphicsOutcome;

#[cfg(test)]
use crate::protocol::RenderEncoding;
#[cfg(test)]
use crate::server::client_transport::ClientWriter;
#[cfg(test)]
use std::fs;

const LIVE_HANDOFF_RESPONSE_WRITE_TIMEOUT: Duration = Duration::from_secs(6);

fn wait_for_live_handoff_response_write(
    response_write_complete: Option<std::sync::mpsc::Receiver<()>>,
) {
    let Some(response_write_complete) = response_write_complete else {
        return;
    };

    match response_write_complete.recv_timeout(LIVE_HANDOFF_RESPONSE_WRITE_TIMEOUT) {
        Ok(()) => {}
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            warn!("timed out waiting for live handoff response write; old server exiting");
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            warn!("live handoff response writer disconnected; old server exiting");
        }
    }
}

const DIRECT_STRUCTURED_INPUT_UNSUPPORTED: &str =
    "direct terminal control accepts raw Input; structured InputEvents are unsupported";
const DIRECT_TARGET_REQUIRED: &str =
    "terminal target must be acquired before sending data-plane messages";

fn sound_notify_message(sound: crate::sound::Sound) -> &'static str {
    match sound {
        crate::sound::Sound::Done => "agent done",
        crate::sound::Sound::Request => "agent attention",
    }
}

fn notification_show_response_shown(response: &str) -> bool {
    let Ok(response) = serde_json::from_str::<api::schema::SuccessResponse>(response) else {
        return false;
    };
    matches!(
        response.result,
        api::schema::ResponseResult::NotificationShow { shown: true, .. }
    )
}

fn non_empty_body(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_owned())
}

// ---------------------------------------------------------------------------
// Loop event enum for the headless server event loop
// ---------------------------------------------------------------------------

/// Events that the headless server event loop can process.
enum LoopEvent {
    Timer,
    Internal(AppEvent),
    Api(Box<api::ApiRequestMessage>),
    ServerEvent(ServerEvent),
    RenderRequested,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum RenderImpact {
    #[default]
    None,
    Graphics,
    Full,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ScheduledRenderImpact {
    #[default]
    None,
    Animation,
    Full,
}

impl RenderImpact {
    fn merge(&mut self, other: Self) {
        *self = (*self).max(other);
    }
}

fn record_render_impact(source: &'static str, impact: RenderImpact) {
    let event = match (source, impact) {
        ("api_requests", RenderImpact::Graphics) => "graphics_render_cause.api_requests",
        ("api_requests", RenderImpact::Full) => "full_render_cause.api_requests",
        ("server_events", RenderImpact::Graphics) => "graphics_render_cause.server_events",
        ("server_events", RenderImpact::Full) => "full_render_cause.server_events",
        _ => return,
    };
    crate::render_prof::event(event);
}

fn rect_fits_frame(rect: Rect, frame: &FrameData) -> bool {
    rect.x.saturating_add(rect.width) <= frame.width
        && rect.y.saturating_add(rect.height) <= frame.height
}

fn apply_terminal_dirty_patch(
    frame: &mut FrameData,
    area: Rect,
    patch: crate::pane::TerminalDirtyPatch,
) -> bool {
    if !rect_fits_frame(area, frame) {
        return false;
    }
    let width = usize::from(frame.width);
    for (local_y, row_cells) in patch.rows {
        if local_y >= area.height || row_cells.len() != usize::from(area.width) {
            return false;
        }
        let frame_y = area.y + local_y;
        let start = usize::from(frame_y) * width + usize::from(area.x);
        let end = start + usize::from(area.width);
        if end > frame.cells.len() {
            return false;
        }
        frame.cells[start..end].clone_from_slice(&row_cells);
    }
    true
}

fn dirty_patch_intersects_hyperlinks(
    frame: &FrameData,
    area: Rect,
    patch: &crate::pane::TerminalDirtyPatch,
) -> bool {
    if frame.hyperlinks.is_empty() || !rect_fits_frame(area, frame) {
        return false;
    }
    let width = usize::from(frame.width);
    for (local_y, _) in &patch.rows {
        if *local_y >= area.height {
            return true;
        }
        let frame_y = area.y + *local_y;
        let start = usize::from(frame_y) * width + usize::from(area.x);
        let end = start + usize::from(area.width);
        if end > frame.cells.len() {
            return true;
        }
        if frame.cells[start..end]
            .iter()
            .any(|cell| cell.hyperlink.is_some())
        {
            return true;
        }
    }
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PtyRenderState {
    Clean,
    Hidden,
    Visible,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RetainedRenderInput {
    needs_full_render: bool,
    animation: bool,
    pty: PtyRenderState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RetainedRenderPlan {
    Full,
    Animation,
    Graphics,
    Pty,
    PtyAnimation,
    HiddenPty,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RetainedAnimationPreflightFailure {
    ClientState,
    NoLastFrame,
    FrameSizeMismatch,
    InvalidCell,
    NoAppTarget,
}

fn retained_render_plan(input: RetainedRenderInput) -> RetainedRenderPlan {
    if input.needs_full_render {
        RetainedRenderPlan::Full
    } else if input.animation {
        match input.pty {
            PtyRenderState::Visible => RetainedRenderPlan::PtyAnimation,
            PtyRenderState::Clean | PtyRenderState::Hidden => RetainedRenderPlan::Animation,
        }
    } else {
        match input.pty {
            PtyRenderState::Visible => RetainedRenderPlan::Pty,
            PtyRenderState::Hidden => RetainedRenderPlan::HiddenPty,
            PtyRenderState::Clean => RetainedRenderPlan::Full,
        }
    }
}

fn retained_render_plan_with_graphics(
    input: RetainedRenderInput,
    graphics: bool,
) -> RetainedRenderPlan {
    if graphics && input.animation {
        return RetainedRenderPlan::Full;
    }
    if graphics && !input.needs_full_render {
        if input.pty == PtyRenderState::Visible {
            RetainedRenderPlan::Full
        } else {
            RetainedRenderPlan::Graphics
        }
    } else {
        retained_render_plan(input)
    }
}

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Timeout for in-flight API requests during shutdown.
#[allow(dead_code)]
const SHUTDOWN_API_TIMEOUT: Duration = Duration::from_secs(5);

/// How often the idle headless loop wakes to poll the local listener for new
/// client connections.
///
/// The listener is non-blocking and not integrated into `tokio::select!`, so
/// a low-frequency wake is required to notice new thin-client attaches while
/// otherwise idle. Keep this much slower than the old resize-poll cadence to
/// avoid reintroducing the idle CPU spin.
const CLIENT_ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(250);

struct AltScreenReadSpec {
    terminal_id: crate::terminal::TerminalId,
    lines: usize,
    unwrap: bool,
    initial: crate::terminal::ScreenSnapshot,
    content_seq: u64,
}

enum AltScreenReadConflict {
    None,
    Frozen(crate::pane::TerminalReadSnapshot),
    DeferTerminal(crate::terminal::TerminalId),
    DeferHandoff(Vec<crate::terminal::TerminalId>),
}

#[derive(Clone, Copy)]
enum DeferredTerminalTarget<'a> {
    Agent(&'a str),
    Pane(&'a str),
}

impl<'a> DeferredTerminalTarget<'a> {
    fn raw(self) -> &'a str {
        match self {
            Self::Agent(target) | Self::Pane(target) => target,
        }
    }

    fn missing_error(self) -> api::schema::ErrorBody {
        match self {
            Self::Agent(target) => api::schema::ErrorBody {
                code: "agent_not_found".into(),
                message: format!("agent target {target} not found"),
            },
            Self::Pane(target) => api::schema::ErrorBody {
                code: "pane_not_found".into(),
                message: format!("pane {target} not found"),
            },
        }
    }

    fn changed_error(self) -> api::schema::ErrorBody {
        match self {
            Self::Agent(_) => api::schema::ErrorBody {
                code: "agent_target_changed".into(),
                message: "agent target no longer has the expected terminal_id".into(),
            },
            Self::Pane(target) => api::schema::ErrorBody {
                code: "pane_not_found".into(),
                message: format!("pane {target} not found"),
            },
        }
    }
}

type DeferredHandoffId = u64;

enum DeferredAltScreenItem {
    Request(Box<api::ApiRequestMessage>),
    HandoffBarrier(DeferredHandoffId),
}

struct DeferredLiveHandoff {
    message: api::ApiRequestMessage,
    waiting: HashSet<crate::terminal::TerminalId>,
    terminals: Vec<crate::terminal::TerminalId>,
}

#[derive(Default)]
struct DeferredAltScreenRequests {
    terminal_queues: HashMap<crate::terminal::TerminalId, VecDeque<DeferredAltScreenItem>>,
    handoffs: BTreeMap<DeferredHandoffId, DeferredLiveHandoff>,
    terminal_barrier_counts: HashMap<crate::terminal::TerminalId, usize>,
    next_handoff_id: DeferredHandoffId,
    #[cfg(test)]
    terminal_queue_examination_count: usize,
}

impl DeferredAltScreenRequests {
    fn defer_request(
        &mut self,
        terminal_id: crate::terminal::TerminalId,
        message: api::ApiRequestMessage,
    ) {
        self.terminal_queues
            .entry(terminal_id)
            .or_default()
            .push_back(DeferredAltScreenItem::Request(Box::new(message)));
    }

    fn defer_handoff(
        &mut self,
        terminals: Vec<crate::terminal::TerminalId>,
        message: api::ApiRequestMessage,
    ) {
        let mut seen = HashSet::new();
        let terminals: Vec<_> = terminals
            .into_iter()
            .filter(|terminal_id| seen.insert(terminal_id.clone()))
            .collect();
        debug_assert!(!terminals.is_empty());
        let handoff_id = self.next_handoff_id;
        self.next_handoff_id = self.next_handoff_id.wrapping_add(1);
        for terminal_id in &terminals {
            self.terminal_queues
                .entry(terminal_id.clone())
                .or_default()
                .push_back(DeferredAltScreenItem::HandoffBarrier(handoff_id));
            *self
                .terminal_barrier_counts
                .entry(terminal_id.clone())
                .or_default() += 1;
        }
        self.handoffs.insert(
            handoff_id,
            DeferredLiveHandoff {
                message,
                waiting: terminals.iter().cloned().collect(),
                terminals,
            },
        );
    }

    fn terminal_is_blocked_by_handoff(&self, terminal_id: &crate::terminal::TerminalId) -> bool {
        self.terminal_barrier_counts
            .get(terminal_id)
            .is_some_and(|count| *count > 0)
    }

    fn take_terminal_queue(
        &mut self,
        terminal_id: &crate::terminal::TerminalId,
    ) -> Option<VecDeque<DeferredAltScreenItem>> {
        let queue = self.terminal_queues.remove(terminal_id);
        #[cfg(test)]
        if queue.is_some() {
            self.terminal_queue_examination_count =
                self.terminal_queue_examination_count.saturating_add(1);
        }
        queue
    }

    fn restore_terminal_queue(
        &mut self,
        terminal_id: crate::terminal::TerminalId,
        mut queue: VecDeque<DeferredAltScreenItem>,
    ) {
        if queue.is_empty() {
            return;
        }
        if let Some(existing) = self.terminal_queues.get_mut(&terminal_id) {
            existing.append(&mut queue);
        } else {
            self.terminal_queues.insert(terminal_id, queue);
        }
    }

    fn mark_handoff_barrier_reached(
        &mut self,
        handoff_id: DeferredHandoffId,
        terminal_id: &crate::terminal::TerminalId,
    ) {
        if let Some(handoff) = self.handoffs.get_mut(&handoff_id) {
            handoff.waiting.remove(terminal_id);
        }
    }

    fn take_ready_handoff(&mut self) -> Option<DeferredLiveHandoff> {
        let (&handoff_id, handoff) = self.handoffs.first_key_value()?;
        if !handoff.waiting.is_empty() {
            return None;
        }
        let handoff = self.handoffs.remove(&handoff_id)?;
        for terminal_id in &handoff.terminals {
            let remove = if let Some(count) = self.terminal_barrier_counts.get_mut(terminal_id) {
                *count = count.saturating_sub(1);
                *count == 0
            } else {
                false
            };
            if remove {
                self.terminal_barrier_counts.remove(terminal_id);
            }
        }
        Some(handoff)
    }

    fn drain_messages(&mut self) -> Vec<api::ApiRequestMessage> {
        let terminal_queues = std::mem::take(&mut self.terminal_queues);
        let handoffs = std::mem::take(&mut self.handoffs);
        self.terminal_barrier_counts.clear();
        let mut messages = Vec::new();
        for queue in terminal_queues.into_values() {
            messages.extend(queue.into_iter().filter_map(|item| match item {
                DeferredAltScreenItem::Request(message) => Some(*message),
                DeferredAltScreenItem::HandoffBarrier(_) => None,
            }));
        }
        messages.extend(handoffs.into_values().map(|handoff| handoff.message));
        messages
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.terminal_queues.is_empty()
            && self.handoffs.is_empty()
            && self.terminal_barrier_counts.is_empty()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.terminal_queues
            .values()
            .map(|queue| {
                queue
                    .iter()
                    .filter(|item| matches!(item, DeferredAltScreenItem::Request(_)))
                    .count()
            })
            .sum::<usize>()
            .saturating_add(self.handoffs.len())
    }

    #[cfg(test)]
    fn nonempty_buckets_have_release_source(
        &self,
        pending: &[crate::server::alt_screen_read::PendingAltScreenRead],
        scheduled: &[crate::terminal::TerminalId],
    ) -> bool {
        self.terminal_queues.iter().all(|(terminal_id, queue)| {
            queue.is_empty()
                || pending.iter().any(|read| read.terminal_id == *terminal_id)
                || self.terminal_is_blocked_by_handoff(terminal_id)
                || scheduled.iter().any(|scheduled| scheduled == terminal_id)
        })
    }
}

// ---------------------------------------------------------------------------
// Headless server
// ---------------------------------------------------------------------------

/// The headless server — runs the zynk event loop without a real terminal.
pub struct HeadlessServer {
    app: app::App,
    api_tx: Option<api::ApiRequestSender>,
    api_server: Option<api::ServerHandle>,
    client_listener: LocalListener,
    client_socket_path: PathBuf,
    client_socket_identity: SocketFileIdentity,
    clients: HashMap<u64, ClientConnection>,
    next_client_id: u64,
    /// The client currently driving the shared pane runtime size, theme, and input keybindings.
    foreground_client_id: Option<u64>,
    /// Last outer title delivered, keyed by the client that received it.
    sent_window_title: Option<(u64, Option<String>)>,
    /// Explicit API override; while present it wins over `ui.window_title`.
    api_window_title: Option<String>,
    /// Server-owned keybindings, restored when foreground clients use server mode.
    server_keybindings: crate::config::LiveKeybindConfig,
    /// Full server config warning shown to clients that use server keybindings.
    server_config_diagnostic: Option<String>,
    /// Server config warning with keybinding diagnostics removed for local-keybinding clients.
    server_config_diagnostic_without_keybindings: Option<String>,
    /// Writable direct attach owner per terminal id string.
    terminal_attach_owners: HashMap<String, u64>,
    /// Deferred application-history reads currently driving alternate-screen viewports.
    pending_alt_screen_reads: Vec<crate::server::alt_screen_read::PendingAltScreenRead>,
    /// Requests waiting for an alternate-screen traversal of the same terminal to finish.
    deferred_alt_screen_reads: DeferredAltScreenRequests,
    /// Reused disconnect scratch for retained animation sends.
    retained_animation_broken_clients: Vec<u64>,
    #[cfg(test)]
    alt_screen_target_resolution_count: std::cell::Cell<usize>,
    #[cfg(test)]
    last_app_api_caller: std::cell::Cell<Option<api::ApiCaller>>,
    #[cfg(test)]
    test_live_handoff_results: VecDeque<Result<(), String>>,
    /// Monotonic activity counter used to pick the most recently active client.
    next_activity_stamp: u64,
    /// Configured virtual terminal size used when no clients are connected.
    headless_size: (u16, u16),
    /// Shared pane runtime size derived from the foreground client, or the
    /// configured headless size when no clients are connected.
    effective_size: (u16, u16),
    /// Flag set when shutdown is initiated.
    shutting_down: bool,
    /// Flag set while exporting live PTYs to a replacement server.
    handoff_in_progress: bool,
    /// Imported panes get one app-safe resize nudge after the first client attaches.
    pending_handoff_repaint_nudge: bool,
    /// Flag set by Ctrl+C or `server stop` signal.
    should_quit: Arc<AtomicBool>,
    /// Channel for receiving server events from client connection threads.
    server_event_rx: mpsc::Receiver<ServerEvent>,
    /// Sender for server events (cloned for each client thread).
    server_event_tx: mpsc::Sender<ServerEvent>,
}

fn apply_terminal_attach_scroll(
    runtime: &crate::terminal::TerminalRuntime,
    source: AttachScrollSource,
    direction: AttachScrollDirection,
    lines: u16,
    column: Option<u16>,
    row: Option<u16>,
    modifiers: u8,
) -> Result<(), String> {
    let wheel_kind = match direction {
        AttachScrollDirection::Up => MouseEventKind::ScrollUp,
        AttachScrollDirection::Down => MouseEventKind::ScrollDown,
    };
    if let AttachScrollSource::PageKey { input } = source {
        let host_scroll = runtime
            .plain_page_keys_use_host_scrollback()
            .unwrap_or(false);
        if host_scroll {
            match direction {
                AttachScrollDirection::Up => runtime.scroll_up(lines.max(1) as usize),
                AttachScrollDirection::Down => runtime.scroll_down(lines.max(1) as usize),
            }
            return Ok(());
        }
        return apply_terminal_attach_input(runtime, input);
    }

    match runtime.wheel_routing() {
        Some(crate::pane::WheelRouting::MouseReport) => {
            runtime.scroll_reset();
            let column = column.unwrap_or(0);
            let row = row.unwrap_or(0);
            let Some(bytes) = runtime.encode_mouse_wheel(
                wheel_kind,
                crate::input::mouse::Position::Cell { column, row },
                KeyModifiers::from_bits_truncate(modifiers),
            ) else {
                return Err(format!(
                    "failed to encode terminal attach mouse wheel event: {wheel_kind:?}"
                ));
            };
            runtime
                .try_send_bytes(Bytes::from(bytes))
                .map_err(|err| format!("terminal attach mouse wheel input failed: {err}"))?;
        }
        Some(crate::pane::WheelRouting::AlternateScroll) => {
            runtime.scroll_reset();
            let Some(bytes) = runtime.encode_alternate_scroll(wheel_kind) else {
                return Ok(());
            };
            runtime
                .try_send_bytes(Bytes::from(bytes))
                .map_err(|err| format!("terminal attach alternate scroll input failed: {err}"))?;
        }
        Some(crate::pane::WheelRouting::HostScroll) | None => match direction {
            AttachScrollDirection::Up => runtime.scroll_up(lines.max(1) as usize),
            AttachScrollDirection::Down => runtime.scroll_down(lines.max(1) as usize),
        },
    }
    Ok(())
}

fn apply_terminal_attach_input(
    runtime: &crate::terminal::TerminalRuntime,
    data: Vec<u8>,
) -> Result<(), String> {
    runtime.scroll_reset();
    runtime
        .try_send_bytes(Bytes::from(data))
        .map_err(|err| format!("terminal attach input failed: {err}"))
}

impl HeadlessServer {
    /// Creates and starts the headless server.
    ///
    /// This:
    /// 1. Prepares the client socket path (cleans up stale sockets)
    /// 2. Binds the client socket listener
    /// 3. Returns the server ready to run
    pub fn new(
        app: app::App,
        config_diagnostics: &[String],
        api_tx: Option<api::ApiRequestSender>,
        api_server: Option<api::ServerHandle>,
        should_quit: Arc<AtomicBool>,
    ) -> io::Result<Self> {
        let client_path = client_socket_path();
        prepare_socket_path(&client_path)?;

        let listener = bind_local_listener(&client_path)?;
        restrict_socket_permissions(&client_path)?;
        let client_socket_identity = socket_file_identity(&client_path)?;
        info!(path = %client_path.display(), "client protocol socket listening");

        // Non-blocking so we can poll it from the event loop.
        listener.set_nonblocking(ListenerNonblockingMode::Accept)?;

        // Channel for server events from client threads.
        let (server_event_tx, server_event_rx) = mpsc::channel(64);

        let server_keybindings = app_keybindings(&app);
        let headless_size = app.state.headless_size;
        let (server_config_diagnostic, server_config_diagnostic_without_keybindings) =
            server_config_diagnostic_summaries(config_diagnostics);

        Ok(Self {
            app,
            api_tx,
            api_server,
            client_listener: listener,
            client_socket_path: client_path,
            client_socket_identity,
            clients: HashMap::new(),
            next_client_id: 1,
            foreground_client_id: None,
            sent_window_title: None,
            api_window_title: None,
            server_keybindings,
            server_config_diagnostic,
            server_config_diagnostic_without_keybindings,
            terminal_attach_owners: HashMap::new(),
            pending_alt_screen_reads: Vec::new(),
            deferred_alt_screen_reads: DeferredAltScreenRequests::default(),
            retained_animation_broken_clients: Vec::new(),
            #[cfg(test)]
            alt_screen_target_resolution_count: std::cell::Cell::new(0),
            #[cfg(test)]
            last_app_api_caller: std::cell::Cell::new(None),
            #[cfg(test)]
            test_live_handoff_results: VecDeque::new(),
            next_activity_stamp: 1,
            headless_size,
            effective_size: headless_size,
            shutting_down: false,
            handoff_in_progress: false,
            pending_handoff_repaint_nudge: false,
            should_quit,
            server_event_rx,
            server_event_tx,
        })
    }

    /// Runs the headless server event loop until shutdown.
    ///
    /// This is the server's main loop — analogous to `App::run()` but without
    /// a real terminal. It:
    /// - Drains internal events (pane death, state changes)
    /// - Drains API requests (from the JSON socket)
    /// - Accepts new client connections
    /// - Reads client messages and routes input
    /// - Handles scheduled tasks (session save, metadata expiry, etc.)
    /// - Renders virtually and streams frames to clients
    pub async fn run(&mut self) -> io::Result<()> {
        crate::logging::startup("server");

        // Register SIGINT handler for graceful shutdown.
        let should_quit = self.should_quit.clone();
        let quit_notify = self.server_event_tx.clone();
        ctrlc_handler(should_quit, quit_notify);

        // No input_rx needed — server doesn't read stdin.
        // We use None for input_rx so the event loop doesn't try to read from stdin.
        self.app.input_rx = None;

        let mut needs_render = true;
        let mut needs_full_render = true;
        let mut needs_graphics_render = false;

        loop {
            crate::render_prof::event("loop.tick");
            crate::render_prof::flush_if_due();
            self.app.reap_finished_detached_processes();

            // If shutdown has been initiated, complete it and exit.
            if self.shutting_down {
                self.complete_shutdown().await?;
                break;
            }

            // Check if we should start shutting down.
            if self.begin_shutdown_if_requested() {
                continue;
            }

            // 1. Check coalesced PTY and generic runtime render requests.
            if self.app.render_dirty.is_pending() {
                needs_render = true;
                crate::render_prof::event("render.request.signal");
            }

            // 2. Drain a bounded internal-event batch. API handlers perform an
            // exhaustive forwarding-aware drain before reading pane/runtime state.
            if self.drain_internal_events_with_forwarding() {
                needs_render = true;
                needs_full_render = true;
                crate::render_prof::event("full_render_cause.internal_events");
            }
            if self.should_quit.load(Ordering::Acquire) {
                continue;
            }

            // 3. Drain API requests.
            if self.app.expire_due_metadata(Instant::now()) {
                needs_render = true;
                needs_full_render = true;
                crate::render_prof::event("full_render_cause.metadata_expiry");
            }
            if self.pane_graphics_runtime_active() {
                let impact = self.drain_api_requests_with_render_impact();
                record_render_impact("api_requests", impact);
                match impact {
                    RenderImpact::None => {}
                    RenderImpact::Graphics => {
                        needs_render = true;
                        needs_graphics_render = true;
                    }
                    RenderImpact::Full => {
                        needs_render = true;
                        needs_full_render = true;
                        needs_graphics_render = false;
                    }
                }
            } else if self.drain_api_requests_with_shutdown_check() {
                needs_render = true;
                needs_full_render = true;
                crate::render_prof::event("full_render_cause.api_requests");
            }
            if self.should_quit.load(Ordering::Acquire) {
                continue;
            }

            self.app.sync_focus_events();
            self.app.sync_session_save_schedule();

            // 4. Accept new client connections.
            self.accept_client_connections()?;

            // 5. Drain server events from client threads.
            if self.pane_graphics_runtime_active() {
                let impact = self.drain_server_events_with_render_impact();
                record_render_impact("server_events", impact);
                match impact {
                    RenderImpact::None => {}
                    RenderImpact::Graphics => {
                        needs_render = true;
                        needs_graphics_render = true;
                    }
                    RenderImpact::Full => {
                        needs_render = true;
                        needs_full_render = true;
                        needs_graphics_render = false;
                    }
                }
            } else if self.drain_server_events() {
                needs_render = true;
                needs_full_render = true;
                crate::render_prof::event("full_render_cause.server_events");
            }
            if self.should_quit.load(Ordering::Acquire) {
                continue;
            }

            // 6. Handle scheduled tasks.
            let now = Instant::now();
            match self.handle_scheduled_tasks_headless_with_impact(now, needs_render) {
                ScheduledRenderImpact::None => {}
                ScheduledRenderImpact::Animation => {
                    needs_render = true;
                    crate::render_prof::event("animation_render_cause.scheduled_tasks");
                }
                ScheduledRenderImpact::Full => {
                    needs_render = true;
                    needs_full_render = true;
                    crate::render_prof::event("full_render_cause.scheduled_tasks");
                }
            }

            // Handle deferred requests.
            if self.handle_deferred_requests_headless() {
                needs_render = true;
                needs_full_render = true;
            }

            if self.process_pending_alt_screen_reads(now) {
                needs_render = true;
                needs_full_render = true;
                needs_graphics_render = false;
            }

            if latest_app_client(&self.clients).is_some() && self.app.ensure_default_workspace() {
                needs_render = true;
                needs_full_render = true;
                crate::render_prof::event("full_render_cause.default_workspace");
            }

            if self.app.pane_graphics.retain_live_panes(&self.app.state) {
                needs_render = true;
                needs_graphics_render = true;
            }
            if self.expire_direct_graphics(now) {
                needs_render = true;
                needs_graphics_render = true;
            }
            self.drain_client_config_reload_request();
            self.sync_immediate_pty_sources();
            self.stream_host_mouse_capture_mode();
            self.stream_host_keyboard_enhancement_flags();

            // Hidden-only work has its own cadence; a visible source can join it
            // without waiting for another hidden-work classification interval.
            let render_cadence_due = self.app.can_render_now(now);
            if needs_render
                && (render_cadence_due
                    || (self.app.can_present_now(now)
                        && self.has_pending_presentation_work_with_graphics(
                            needs_full_render,
                            needs_graphics_render,
                        )))
            {
                crate::render_prof::event("render.attempt");
                let render_request = self.app.render_dirty.take();
                let pty_dirty = !render_request.pty_sources.is_empty();
                if pty_dirty {
                    crate::render_prof::event("render.attempt.pty_dirty");
                    crate::render_prof::counter(
                        "render.attempt.pty_sources",
                        render_request.pty_sources.len() as u64,
                    );
                }
                if render_request.generic {
                    needs_full_render = true;
                    crate::render_prof::event("full_render_cause.generic_dirty");
                }
                let (sidebar_title_changed, outer_title_synced) =
                    self.sync_terminal_title_sources(&render_request.terminal_title_sources);
                if sidebar_title_changed {
                    needs_full_render = true;
                    crate::render_prof::event("full_render_cause.terminal_title_sidebar");
                }
                if needs_full_render && !outer_title_synced {
                    self.sync_window_title();
                }
                if !needs_full_render
                    && !needs_graphics_render
                    && !pty_dirty
                    && !render_request.animation
                {
                    needs_render = false;
                    continue;
                }
                if needs_full_render {
                    crate::render_prof::event("retained_gate.needs_full_render");
                } else if !pty_dirty {
                    crate::render_prof::event("retained_gate.not_pty_dirty");
                }
                let pty = if !pty_dirty {
                    PtyRenderState::Clean
                } else if self.pty_sources_visible_to_any_render_target(&render_request.pty_sources)
                {
                    PtyRenderState::Visible
                } else {
                    PtyRenderState::Hidden
                };
                let render_plan = retained_render_plan_with_graphics(
                    RetainedRenderInput {
                        needs_full_render,
                        animation: render_request.animation,
                        pty,
                    },
                    needs_graphics_render,
                );
                let rendered_retained = match render_plan {
                    RetainedRenderPlan::Full => false,
                    RetainedRenderPlan::Animation => {
                        self.render_retained_animation_update_and_stream()
                    }
                    RetainedRenderPlan::Graphics => matches!(
                        self.render_retained_graphics_update_and_stream(),
                        RetainedGraphicsOutcome::Sent | RetainedGraphicsOutcome::Deferred
                    ),
                    RetainedRenderPlan::Pty => self.render_retained_pty_update_and_stream(),
                    RetainedRenderPlan::PtyAnimation => {
                        self.render_retained_pty_animation_update_and_stream()
                    }
                    RetainedRenderPlan::HiddenPty => {
                        crate::render_prof::event("render.skipped.hidden_sources");
                        true
                    }
                };
                if !rendered_retained {
                    crate::render_prof::event("full_render.invoke");
                    self.render_and_stream();
                }
                self.app
                    .record_render_attempt(now, render_plan != RetainedRenderPlan::HiddenPty);
                needs_render = false;
                needs_full_render = false;
                needs_graphics_render = false;
                continue;
            }

            // 8. Wait for next event.
            let next_deadline = self
                .app
                .next_headless_loop_deadline_with_git_refresh(
                    now,
                    needs_render,
                    self.git_refresh_scheduled(),
                )
                .map(|deadline| deadline.min(now + CLIENT_ACCEPT_POLL_INTERVAL))
                .or(Some(now + CLIENT_ACCEPT_POLL_INTERVAL));
            let next_deadline = self
                .pending_alt_screen_reads
                .iter()
                .map(|pending| pending.next_deadline())
                .fold(next_deadline, |deadline, pending| {
                    Some(deadline.map_or(pending, |current| current.min(pending)))
                });
            let event = {
                tokio::select! {
                    maybe_api = self.app.api_rx.recv() => match maybe_api {
                        Some(msg) => LoopEvent::Api(Box::new(msg)),
                        None => LoopEvent::Timer,
                    },
                    maybe_ev = self.app.event_rx.recv() => match maybe_ev {
                        Some(ev) => LoopEvent::Internal(ev),
                        None => LoopEvent::Timer,
                    },
                    maybe_server_ev = self.server_event_rx.recv() => match maybe_server_ev {
                        Some(ev) => LoopEvent::ServerEvent(ev),
                        None => LoopEvent::Timer,
                    },
                    _ = sleep_until_or_pending(next_deadline) => LoopEvent::Timer,
                    _ = self.app.render_notify.notified() => LoopEvent::RenderRequested,
                }
            };

            if self.should_quit.load(Ordering::Acquire) {
                self.settle_event_selected_at_stop_boundary(event);
                continue;
            }

            match event {
                LoopEvent::Timer => {}
                LoopEvent::Internal(ev) => {
                    if self.handle_internal_event_with_forwarding(ev) {
                        needs_render = true;
                        needs_full_render = true;
                    }
                }
                LoopEvent::Api(msg) => {
                    if self.pane_graphics_runtime_active() {
                        let impact = self.handle_api_request_with_render_impact(*msg);
                        record_render_impact("api_requests", impact);
                        match impact {
                            RenderImpact::None => {}
                            RenderImpact::Graphics => {
                                needs_render = true;
                                needs_graphics_render = true;
                            }
                            RenderImpact::Full => {
                                needs_render = true;
                                needs_full_render = true;
                                needs_graphics_render = false;
                            }
                        }
                    } else if self.handle_api_request_with_shutdown_check(*msg) {
                        needs_render = true;
                        needs_full_render = true;
                    }
                }
                LoopEvent::ServerEvent(ev) => {
                    if self.pane_graphics_runtime_active() {
                        let impact = self.handle_server_event_with_render_impact(ev);
                        record_render_impact("server_events", impact);
                        match impact {
                            RenderImpact::None => {}
                            RenderImpact::Graphics => {
                                needs_render = true;
                                needs_graphics_render = true;
                            }
                            RenderImpact::Full => {
                                needs_render = true;
                                needs_full_render = true;
                                needs_graphics_render = false;
                            }
                        }
                    } else if self.handle_server_event(ev) {
                        needs_render = true;
                        needs_full_render = true;
                    }
                }
                LoopEvent::RenderRequested => {
                    if self.app.render_dirty.is_pending() {
                        needs_render = true;
                    }
                }
            }
        }

        // Save session on exit.
        if !self.app.no_session {
            self.app.save_session_now();
        }

        info!("headless server exiting");
        Ok(())
    }

    fn handle_deferred_requests_headless(&mut self) -> bool {
        let mut needs_render = false;

        if self.app.state.request_complete_onboarding {
            self.app.state.request_complete_onboarding = false;
            self.app.open_settings_from_onboarding();
            needs_render = true;
            crate::render_prof::event("full_render_cause.deferred_onboarding");
        }

        if self.app.state.request_new_workspace {
            self.app.state.request_new_workspace = false;
            let response = self.headless_workspace_create("headless.workspace.create", None, None);
            if let Err(error) = response {
                error!(
                    code = %error.code,
                    message = %error.message,
                    "failed to create workspace"
                );
            }
            needs_render = true;
            crate::render_prof::event("full_render_cause.deferred_new_workspace");
        }

        if self.app.state.request_new_tab {
            self.app.state.request_new_tab = false;
            let label = self.app.state.requested_new_tab_name.take();
            let response = self.headless_tab_create("headless.tab.create", label);
            if let Err(error) = response {
                error!(
                    code = %error.code,
                    message = %error.message,
                    "failed to create tab"
                );
            }
            needs_render = true;
            crate::render_prof::event("full_render_cause.deferred_new_tab");
        }

        if let Some(ws_idx) = self.app.state.request_new_linked_worktree.take() {
            self.app.open_new_linked_worktree_dialog(ws_idx);
            needs_render = true;
            crate::render_prof::event("full_render_cause.deferred_worktree_dialog");
        }

        if let Some(ws_idx) = self.app.state.request_open_existing_worktree.take() {
            self.app.open_existing_worktree_dialog(ws_idx);
            needs_render = true;
            crate::render_prof::event("full_render_cause.deferred_worktree_dialog");
        }

        if let Some(cwd) = self.app.state.request_new_workspace_cwd.take() {
            let response = self.headless_workspace_create(
                "headless.workspace.create_cwd",
                Some(cwd.display().to_string()),
                None,
            );
            if let Err(error) = response {
                error!(
                    code = %error.code,
                    message = %error.message,
                    "failed to create workspace at requested cwd"
                );
                self.app.state.mode = app::Mode::Navigate;
            }
            needs_render = true;
            crate::render_prof::event("full_render_cause.deferred_workspace_cwd");
        }

        if let Some(ws_idx) = self.app.state.request_remove_linked_worktree.take() {
            self.app.open_remove_linked_worktree_confirmation(ws_idx);
            needs_render = true;
            crate::render_prof::event("full_render_cause.deferred_worktree_dialog");
        }

        if self.app.state.request_submit_worktree_create {
            self.app.state.request_submit_worktree_create = false;
            self.app.submit_worktree_create_via_api();
            needs_render = true;
            crate::render_prof::event("full_render_cause.deferred_worktree_submit");
        }

        if self.app.state.request_submit_worktree_open {
            self.app.state.request_submit_worktree_open = false;
            self.app.submit_worktree_open_via_api();
            needs_render = true;
            crate::render_prof::event("full_render_cause.deferred_worktree_submit");
        }

        if self.app.state.request_submit_worktree_remove {
            self.app.state.request_submit_worktree_remove = false;
            self.app.submit_worktree_remove_via_api();
            needs_render = true;
            crate::render_prof::event("full_render_cause.deferred_worktree_submit");
        }

        if self.app.state.request_reload_config {
            self.app.state.request_reload_config = false;
            self.reload_server_config(true);
            needs_render = true;
            crate::render_prof::event("full_render_cause.config_reload");
        }

        needs_render
    }

    fn headless_workspace_create(
        &mut self,
        id: &'static str,
        cwd: Option<String>,
        label: Option<String>,
    ) -> Result<(), api::schema::ErrorBody> {
        self.dispatch_headless_runtime_mutation(
            id,
            api::schema::Method::WorkspaceCreate(api::schema::WorkspaceCreateParams {
                cwd,
                focus: true,
                label,
            }),
        )
    }

    fn headless_tab_create(
        &mut self,
        id: &'static str,
        label: Option<String>,
    ) -> Result<(), api::schema::ErrorBody> {
        self.dispatch_headless_runtime_mutation(
            id,
            api::schema::Method::TabCreate(api::schema::TabCreateParams {
                workspace_id: None,
                cwd: None,
                focus: true,
                label,
            }),
        )
    }

    /// Run one server-initiated mutation through the same API dispatch the socket clients use,
    /// so a deferred UI request and a `workspace.create` request take one code path.
    ///
    /// `skip_default_workspace_for_request` is set: this call IS the workspace/tab creation, so the
    /// post-request `ensure_default_workspace()` fallback must not race it (and must not paper over
    /// a failed create by seeding a default workspace instead).
    fn dispatch_headless_runtime_mutation(
        &mut self,
        id: &'static str,
        method: api::schema::Method,
    ) -> Result<(), api::schema::ErrorBody> {
        let (respond_to, response_rx) = std::sync::mpsc::channel();
        self.handle_api_request_with_shutdown_check_inner(
            api::ApiRequestMessage {
                mach_admission: None,
                request: api::schema::Request {
                    id: id.to_string(),
                    method,
                },
                respond_to,
                caller: api::ApiCaller::default(),
                response_write_complete: None,
            },
            true,
        );
        match response_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(response) => serde_json::from_str::<api::schema::ErrorResponse>(&response)
                .map(|response| Err(response.error))
                .unwrap_or(Ok(())),
            Err(err) => Err(api::schema::ErrorBody {
                code: "internal_error".into(),
                message: format!("headless runtime mutation response failed: {err}"),
            }),
        }
    }

    fn allocate_activity_stamp(&mut self) -> u64 {
        let stamp = self.next_activity_stamp;
        self.next_activity_stamp = self.next_activity_stamp.saturating_add(1);
        stamp
    }

    fn resize_shared_runtime_to_effective_size(&mut self) {
        self.resize_shared_runtime_to_effective_size_with_pending_agent_resumes(true);
    }

    fn resize_shared_runtime_to_effective_size_before_input(&mut self) {
        self.resize_shared_runtime_to_effective_size_with_pending_agent_resumes(false);
    }

    fn resize_shared_runtime_to_effective_size_with_pending_agent_resumes(
        &mut self,
        start_pending_agent_resumes: bool,
    ) {
        if self.foreground_client_id.is_none() {
            return;
        }
        let Some(client_id) = self.foreground_client_id else {
            return;
        };
        let Some(client) = self.clients.get(&client_id) else {
            return;
        };
        let (cols, rows) = self.effective_size;
        let area = Rect::new(0, 0, cols, rows);
        if self.app.state.kitty_graphics_enabled && client.cell_size.is_known() {
            crate::ui::compute_view_with_cell_size(
                &mut self.app.state,
                &self.app.terminal_runtimes,
                area,
                client.cell_size,
            );
        } else {
            crate::ui::compute_view_with_runtime_registry(
                &mut self.app.state,
                &self.app.terminal_runtimes,
                area,
            );
        }

        // Shared runtime size changes affect pane wrapping and foreground-driven
        // rendering semantics. Force one fresh frame to every remaining client
        // even if the next rendered buffer compares equal to its cached frame.
        for client in self.clients.values_mut() {
            client.request_repaint();
        }
        if !start_pending_agent_resumes {
            self.app.pending_agent_resume_deadline = None;
            return;
        }
        let now = Instant::now();
        self.app.sync_pending_agent_resume_deadline(now);
        if self
            .app
            .start_pending_agent_resumes(self.app.pending_agent_resume_due(now))
        {
            for client in self.clients.values_mut() {
                client.request_repaint();
            }
        }
    }

    fn sync_headless_view_geometry(&mut self) {
        crate::ui::compute_view_without_resizing_panes(
            &mut self.app.state,
            &self.app.terminal_runtimes,
            Rect::new(0, 0, self.headless_size.0, self.headless_size.1),
        );
    }

    fn sync_foreground_client_state(&mut self) {
        self.app.direct_graphics_available = self.direct_graphics_available();
        self.app.pixel_mouse_available = self.foreground_client_id.is_some_and(|id| {
            self.clients
                .get(&id)
                .is_some_and(|client| client.pixel_mouse)
        });
        if !self.app.direct_graphics_available {
            self.retire_all_direct_graphics();
        }
        self.app.state.host_cell_size = crate::kitty_graphics::HostCellSize::default();
        let Some(client_id) = self.foreground_client_id else {
            self.effective_size = self.headless_size;
            self.app.state.outer_terminal_focus = None;
            self.sync_headless_view_geometry();
            let server_keybindings = self.server_keybindings.clone();
            apply_keybindings(&mut self.app, &server_keybindings);
            self.sync_visible_server_config_diagnostic(false);
            return;
        };
        let Some(client) = self.clients.get(&client_id) else {
            self.foreground_client_id = None;
            self.effective_size = self.headless_size;
            self.app.state.outer_terminal_focus = None;
            self.sync_headless_view_geometry();
            let server_keybindings = self.server_keybindings.clone();
            apply_keybindings(&mut self.app, &server_keybindings);
            self.sync_visible_server_config_diagnostic(false);
            return;
        };

        let terminal_size = client.terminal_size;
        if self.app.state.kitty_graphics_enabled {
            self.app.state.host_cell_size = client.cell_size;
        }
        let outer_terminal_focus = client.outer_terminal_focus;
        let host_terminal_theme = client.host_terminal_theme;
        let host_terminal_appearance = client.host_terminal_appearance;
        let host_terminal_appearance_explicit = client.host_terminal_appearance_explicit;
        let uses_local_keybindings = client.keybindings.is_some();
        let keybindings = client
            .keybindings
            .as_deref()
            .unwrap_or(&self.server_keybindings)
            .clone();

        self.effective_size = terminal_size;
        self.app.state.outer_terminal_focus = outer_terminal_focus;
        apply_keybindings(&mut self.app, &keybindings);
        self.sync_visible_server_config_diagnostic(uses_local_keybindings);
        if outer_terminal_focus == Some(true) {
            self.app.state.mark_active_tab_seen();
        }
        self.app.set_host_terminal_appearance_state(
            host_terminal_appearance,
            host_terminal_appearance_explicit,
        );
        self.app.set_host_terminal_theme(host_terminal_theme);
    }

    fn perform_live_handoff(
        &mut self,
        params: crate::api::schema::ServerLiveHandoffParams,
    ) -> io::Result<()> {
        #[cfg(test)]
        if let Some(result) = self.test_live_handoff_results.pop_front() {
            return result.map_err(io::Error::other);
        }
        info!("starting live handoff");
        let import_exe = params.import_exe.as_deref().map(std::path::PathBuf::from);
        let socket_path = crate::server::handoff::handoff_socket_path();
        let token = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let listener = match crate::server::handoff::bind_listener(&socket_path) {
            Ok(listener) => listener,
            Err(err) => {
                self.handoff_in_progress = false;
                return Err(err);
            }
        };

        let mut pane_by_terminal = HashMap::new();
        for ws in &self.app.state.workspaces {
            for tab in &ws.tabs {
                for (pane_id, pane) in &tab.panes {
                    pane_by_terminal.insert(pane.attached_terminal_id.clone(), pane_id.raw());
                }
            }
        }
        if pane_by_terminal.len() > crate::server::handoff::MAX_FDS_PER_HANDOFF {
            let _ = std::fs::remove_file(&socket_path);
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "live handoff supports at most {} panes in one update; close panes or restart zynk normally",
                    crate::server::handoff::MAX_FDS_PER_HANDOFF
                ),
            ));
        }

        // DB-worker quiescence is decided BEFORE any service is withdrawn and is bounded (Codex
        // Gate-2 rounds 9-11): the embedding poller starts no new batch; the receipt worker accepts
        // no new job and drains what is already queued; we wait for each to have nothing in flight
        // and nothing queued. Past the deadline the handoff is rejected with this server untouched
        // (workers resumed, ownership retained).
        let idle_deadline = handoff_worker_idle_deadline();
        info!(
            deadline_ms = idle_deadline.as_millis() as u64,
            "live handoff: pausing DB workers before withdrawing service"
        );
        if !self.pause_db_workers_for_handoff(idle_deadline) {
            self.resume_db_workers();
            return Err(io::Error::other(format!(
                "live handoff rejected: a DB worker is busy (a job ran past the {} ms quiescence \
                 deadline); retry when it is idle, or restart zynk normally",
                idle_deadline.as_millis()
            )));
        }
        self.handoff_in_progress = true;
        self.disconnect_all_clients_for_handoff();
        let _ = reject_pending_client_connections(&self.client_listener);

        let mut paused_terminal_ids = Vec::new();
        for terminal_id in pane_by_terminal.keys() {
            if let Some(runtime) = self.app.terminal_runtimes.get(terminal_id) {
                if let Err(err) = runtime.pause_handoff_reader(Duration::from_secs(2)) {
                    self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
                    return Err(err);
                }
                paused_terminal_ids.push(terminal_id.clone());
            }
        }

        let snapshot = crate::persist::capture(
            &self.app.state.workspaces,
            &self.app.state.terminals,
            &self.app.terminal_runtimes,
            self.app.state.active,
            self.app.state.selected,
            self.app.state.sidebar_width,
            self.app.state.sidebar_section_split,
            self.app.state.collapsed_space_keys.clone(),
        );

        let mut handoff_entries = Vec::new();
        for (terminal_id, runtime) in self.app.terminal_runtimes.iter() {
            let Some(pane_id) = pane_by_terminal.get(terminal_id).copied() else {
                continue;
            };
            let mut handoff_runtime = runtime.handoff_runtime_state(pane_id);
            if let Some(terminal) = self.app.state.terminals.get(terminal_id) {
                // Project already-observed exits without consuming the rollback
                // owner's events, matching the retirement snapshot's capture.
                let mut projected = terminal.clone();
                for (agent, observed_at) in runtime.pending_process_exits() {
                    projected.set_detected_state_with_screen_signals_at(
                        agent,
                        crate::detect::AgentState::Idle,
                        false,
                        false,
                        false,
                        true,
                        observed_at,
                    );
                }
                handoff_runtime.capture_hook_state(&projected);
            }
            let has_agent_session = self
                .app
                .state
                .terminals
                .get(terminal_id)
                .is_some_and(|terminal| terminal.persisted_agent_session.is_some());
            if !has_agent_session {
                handoff_runtime.initial_history_ansi = runtime.handoff_history_ansi();
            }
            handoff_entries.push((terminal_id.clone(), handoff_runtime));
        }

        let panes = handoff_entries
            .iter()
            .map(|(_, runtime)| runtime.clone())
            .collect();
        let mut manifest = crate::server::handoff::manifest_for(
            snapshot,
            panes,
            params.expected_protocol,
            params.expected_version,
            self.api_window_title.clone(),
        );
        let prepared = self
            .api_server
            .as_ref()
            .map(|server| {
                server
                    .authority
                    .lock()
                    .map_err(|_| io::Error::other("authority lock poisoned"))?
                    .prepare_handoff(import_exe.as_deref())
            })
            .transpose();
        manifest.pane_authority = match prepared {
            Ok(value) => value.flatten(),
            Err(error) => {
                self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
                return Err(error);
            }
        };
        let mut import_child = match crate::server::handoff::spawn_handoff_import(
            import_exe.as_deref(),
            &socket_path,
            &token,
        ) {
            Ok(child) => child,
            Err(err) => {
                self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
                return Err(err);
            }
        };
        let child_pid = import_child.id();
        info!(pid = child_pid, socket = %socket_path.display(), "spawned handoff import server");

        let mut fds = Vec::new();
        let duplicate_result = (|| {
            for (terminal_id, _) in &handoff_entries {
                let Some(runtime) = self.app.terminal_runtimes.get(terminal_id) else {
                    continue;
                };
                fds.push(runtime.duplicate_handoff_fd()?);
            }
            Ok::<(), io::Error>(())
        })();
        if let Err(err) = duplicate_result {
            for fd in fds {
                let _ = unsafe { libc::close(fd) };
            }
            crate::server::handoff::cleanup_failed_import_child(&mut import_child);
            self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
            return Err(err);
        }

        let mut stream = match crate::server::handoff::accept_and_validate_on(
            listener,
            &socket_path,
            &token,
            &manifest,
        ) {
            Ok(stream) => stream,
            Err(err) => {
                for fd in fds {
                    let _ = unsafe { libc::close(fd) };
                }
                crate::server::handoff::cleanup_failed_import_child(&mut import_child);
                self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
                return Err(err);
            }
        };

        let send_result = (|| {
            if let Some(server) = &self.api_server {
                server
                    .authority
                    .lock()
                    .map_err(|_| io::Error::other("authority lock poisoned"))?
                    .transfer_handoff(&stream, &import_child)?;
            }
            crate::server::handoff::send_fds_and_wait_restored(&mut stream, &fds)
        })();
        for fd in fds {
            let _ = unsafe { libc::close(fd) };
        }
        if let Err(err) = send_result {
            crate::server::handoff::cleanup_failed_import_child(&mut import_child);
            self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
            return Err(err);
        }

        if let Some(api_server) = &self.api_server {
            let _ = api_server.remove_socket_file_if_owned();
        } else {
            let _ = std::fs::remove_file(crate::api::socket_path());
        }
        let _ = remove_socket_file_if_owned(&self.client_socket_path, &self.client_socket_identity);
        if let Err(err) = crate::server::handoff::wait_ready(&mut stream) {
            crate::server::handoff::cleanup_failed_import_child(&mut import_child);
            match self.wait_then_restore_public_sockets_after_failed_handoff() {
                Ok(()) => {
                    self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
                }
                Err(restore_err) => {
                    self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
                    return Err(io::Error::other(format!(
                        "handoff replacement server did not become ready: {err}; old server could not restore public sockets: {restore_err}"
                    )));
                }
            }
            return Err(io::Error::other(format!(
                "handoff replacement server did not become ready: {err}"
            )));
        }
        // DB-worker handover (Codex Gate-2 round 8): the replacement activates its receipt/embedding
        // workers only after "committed", and this server sends "committed" only after its own workers
        // have stopped — their in-flight job finished, their queue drained — so no job is ever owned
        // by two workers (the replacement's startup recovery resets `running` jobs, and two pollers
        // would select the same pending batch). A commit failure restores them before rolling back.
        self.quiesce_db_workers_for_handoff();
        let committed = if std::env::var("ZYNK_TEST_HANDOFF_COMMIT_FAIL").as_deref() == Ok("1") {
            Err(io::Error::other("test handoff commit failure"))
        } else {
            crate::server::handoff::report_committed(&mut stream)
        };
        if let Err(err) = committed {
            crate::server::handoff::cleanup_failed_import_child(&mut import_child);
            self.restore_db_workers_after_failed_handoff();
            match self.wait_then_restore_public_sockets_after_failed_handoff() {
                Ok(()) => {
                    self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
                }
                Err(restore_err) => {
                    self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
                    return Err(io::Error::other(format!(
                        "handoff replacement server was ready, but commit failed: {err}; old server could not restore public sockets: {restore_err}"
                    )));
                }
            }
            return Err(err);
        }

        if let Some(server) = &self.api_server {
            server
                .authority
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .commit_handoff_source();
        }
        for (terminal_id, runtime) in self.app.terminal_runtimes.drain_for_handoff() {
            if !pane_by_terminal.contains_key(&terminal_id) {
                continue;
            }
            debug!(terminal = %terminal_id, "preserving pane runtime for handoff");
            runtime.preserve_for_handoff();
        }
        crate::server::handoff::wait_owned_ack(&mut stream);

        Ok(())
    }

    fn finish_live_handoff_shutdown(&mut self) {
        self.shutting_down = true;
        self.pending_alt_screen_reads.clear();
        self.reject_deferred_alt_screen_requests_for_shutdown();
        self.app.state.should_quit = true;
        self.app.no_session = true;
        info!("live handoff completed; old server exiting");
    }

    fn sync_visible_server_config_diagnostic(&mut self, uses_local_keybindings: bool) {
        let visible = if uses_local_keybindings {
            &self.server_config_diagnostic_without_keybindings
        } else {
            &self.server_config_diagnostic
        };
        if self.app.state.config_diagnostic == self.server_config_diagnostic
            || self.app.state.config_diagnostic == self.server_config_diagnostic_without_keybindings
        {
            self.app.state.config_diagnostic = visible.clone();
        }
    }

    fn restore_public_sockets_after_failed_handoff(&mut self) -> io::Result<()> {
        let api_tx = self
            .api_tx
            .clone()
            .ok_or_else(|| io::Error::other("cannot restore api socket without api sender"))?;
        let api_server = api::start_server_with_authority(
            api_tx,
            self.app.event_hub.clone(),
            self.should_quit.clone(),
            self.api_server
                .as_ref()
                .map(|server| server.authority.clone()),
        )?;

        let client_path = client_socket_path();
        prepare_socket_path(&client_path)?;
        let listener = bind_local_listener(&client_path)?;
        restrict_socket_permissions(&client_path)?;
        let client_socket_identity = socket_file_identity(&client_path)?;
        listener.set_nonblocking(ListenerNonblockingMode::Accept)?;

        self.api_server = Some(api_server);
        self.client_listener = listener;
        self.client_socket_path = client_path;
        self.client_socket_identity = client_socket_identity;
        Ok(())
    }

    fn wait_then_restore_public_sockets_after_failed_handoff(&mut self) -> io::Result<()> {
        let timeout = crate::server::handoff::COMMIT_TIMEOUT + Duration::from_secs(2);
        wait_for_old_public_sockets_to_close(timeout)?;
        self.restore_public_sockets_after_failed_handoff()
    }

    /// Bounded pause of both DB workers at the START of a live handoff (see
    /// `handoff_worker_idle_deadline`); `false` = one of them is still inside a unit of work past
    /// the deadline.
    fn pause_db_workers_for_handoff(&mut self, deadline: Duration) -> bool {
        let started = std::time::Instant::now();
        let embedding_idle = self
            .app
            .zynk_embedding_worker
            .as_ref()
            .is_none_or(|worker| worker.pause(deadline));
        let remaining = deadline.saturating_sub(started.elapsed());
        embedding_idle
            && self
                .app
                .zynk_receipt_worker
                .as_ref()
                .is_none_or(|worker| worker.pause(remaining))
    }

    /// Every pre-commit rollback: the paused workers own their jobs again.
    fn resume_db_workers(&mut self) {
        if let Some(worker) = self.app.zynk_embedding_worker.as_ref() {
            worker.resume();
        }
        if let Some(worker) = self.app.zynk_receipt_worker.as_ref() {
            worker.resume();
        }
    }

    /// Stop + join the App-owned DB workers before "committed". They are paused and idle by now
    /// (`pause_db_workers_for_handoff`), and public sockets are already down, so the joins are
    /// immediate: no coupling with the replacement's 30 s "committed" wait. (A receipt job still
    /// queued would DRAIN on drop — the handle releases the pause before joining — never be
    /// cancelled.)
    fn quiesce_db_workers_for_handoff(&mut self) {
        let _ = self.app.zynk_receipt_worker.take();
        let _ = self.app.zynk_embedding_worker.take();
        info!("zynk db workers quiesced for handoff");
    }

    /// Rollback restoration after a failed commit: this server keeps serving, so it needs its
    /// workers back (fresh threads; startup recovery finds nothing running).
    fn restore_db_workers_after_failed_handoff(&mut self) {
        install_db_workers(&mut self.app);
        info!("zynk db workers restored after failed handoff");
    }

    fn rollback_handoff_before_commit(
        &mut self,
        socket_path: &Path,
        paused_terminal_ids: &[crate::terminal::TerminalId],
    ) {
        if let Some(server) = &self.api_server {
            let result = server
                .authority
                .lock()
                .map_err(|_| io::Error::other("authority lock poisoned"))
                .and_then(|mut authority| authority.rollback_handoff());
            if let Err(error) = result {
                error!(%error, "authority rollback refused; ordinary terminal remains available");
            }
        }
        for terminal_id in paused_terminal_ids {
            if let Some(runtime) = self.app.terminal_runtimes.get(terminal_id) {
                runtime.set_handoff_reader_paused(false);
            }
        }
        self.resume_db_workers();
        self.handoff_in_progress = false;
        let _ = std::fs::remove_file(socket_path);
    }

    fn nudge_handoff_panes_on_first_client_attach(&mut self) {
        if !self.pending_handoff_repaint_nudge {
            return;
        }
        self.pending_handoff_repaint_nudge = false;
        self.app
            .terminal_runtimes
            .nudge_child_redraw_after_handoff();
    }

    fn reload_server_config(&mut self, notify_success: bool) -> crate::config::ConfigReloadReport {
        let server_keybindings = self.server_keybindings.clone();
        apply_keybindings(&mut self.app, &server_keybindings);
        let report = self.app.apply_config_from_disk(notify_success);
        self.app.take_config_reloaded_from_disk();
        self.server_keybindings = app_keybindings(&self.app);
        let (server_config_diagnostic, server_config_diagnostic_without_keybindings) =
            server_config_diagnostic_summaries(&report.diagnostics);
        self.server_config_diagnostic = server_config_diagnostic;
        self.server_config_diagnostic_without_keybindings =
            server_config_diagnostic_without_keybindings;
        self.sync_foreground_client_state();
        report
    }

    fn foreground_client_outer_focus(&self) -> Option<bool> {
        let client_id = self.foreground_client_id?;
        self.clients.get(&client_id)?.outer_terminal_focus
    }

    fn active_tab_suppresses_notifications(&self, is_active_tab: bool) -> bool {
        crate::app::actions::active_tab_suppresses_notifications(
            is_active_tab,
            self.foreground_client_outer_focus(),
        )
    }

    fn promote_client_to_foreground(&mut self, client_id: u64) -> bool {
        let stamp = self.allocate_activity_stamp();
        let Some(client) = self.clients.get_mut(&client_id) else {
            return false;
        };
        client.last_activity = stamp;

        let changed = self.foreground_client_id != Some(client_id);
        self.foreground_client_id = Some(client_id);
        self.sync_foreground_client_state();
        changed
    }

    fn promote_latest_remaining_client(&mut self) -> bool {
        let next_foreground = latest_app_client(&self.clients);
        let changed = next_foreground != self.foreground_client_id;
        self.foreground_client_id = next_foreground;
        self.sync_foreground_client_state();
        changed
    }

    fn app_client_count(&self) -> usize {
        self.clients
            .values()
            .filter(|client| client.is_full_app_client() && client.writer.is_some())
            .count()
    }

    fn direct_graphics_available(&self) -> bool {
        self.app_client_count() == 1
            && self.foreground_client_id.is_some_and(|id| {
                self.clients.get(&id).is_some_and(|client| {
                    client.is_full_app_client() && client.writer.is_some() && client.direct_graphics
                })
            })
    }

    fn enable_direct_graphics_for_client(&mut self, client_id: u64) -> bool {
        let Some(client) = self.clients.get_mut(&client_id) else {
            return false;
        };
        if !client.is_full_app_client() || client.writer.is_none() || client.direct_graphics {
            return false;
        }
        client.direct_graphics = true;
        client.pixel_mouse = true;
        self.sync_foreground_client_state();
        true
    }

    fn has_app_client(&self) -> bool {
        self.app_client_count() > 0
    }

    fn git_refresh_scheduled(&self) -> bool {
        self.has_app_client() || self.app.git_refresh_retry_pending
    }

    fn remove_client(&mut self, client_id: u64) -> bool {
        self.retire_direct_graphics_for_client(client_id);
        let was_foreground = self.foreground_client_id == Some(client_id);
        self.app.clear_input_source(client_id);
        self.send_client_graphics_cleanup(client_id);
        let removed = self.clients.remove(&client_id);
        if let Some(removed) = removed {
            crate::server::clipboard_image::remove_files(removed.staged_clipboard_files);
            if let ClientConnectionMode::TerminalAttach { terminal_id } = removed.mode {
                self.terminal_attach_owners.remove(&terminal_id);
                if let Some(terminal_id) = self.terminal_id_by_string(&terminal_id) {
                    self.app
                        .state
                        .direct_attach_resize_locks
                        .remove(&terminal_id);
                }
            }
        }
        if !self.has_app_client() {
            self.app.rendered_animation_demand = crate::app::state::WorkingAnimationDemand::NONE;
            self.app.sync_animation_timer(Instant::now());
        }
        if was_foreground {
            self.promote_latest_remaining_client()
        } else {
            false
        }
    }

    fn client_removal_needs_shared_resize(&self, client_id: u64) -> bool {
        if self.foreground_client_id == Some(client_id) {
            return true;
        }
        matches!(
            self.clients.get(&client_id).map(|client| &client.mode),
            Some(
                ClientConnectionMode::TerminalAttach { .. }
                    | ClientConnectionMode::TerminalObserve { .. }
            )
        ) && self.foreground_client_id.is_some()
    }

    fn remove_client_and_resize_if_needed(&mut self, client_id: u64) {
        let needs_shared_resize = self.client_removal_needs_shared_resize(client_id);
        let foreground_changed = self.remove_client(client_id);
        if needs_shared_resize || foreground_changed {
            self.resize_shared_runtime_to_effective_size();
        }
    }

    fn send_client_graphics_cleanup(&mut self, client_id: u64) {
        let (writer, bytes) = match self.clients.get_mut(&client_id) {
            Some(client) => {
                let bytes = client.graphics_cache.clear_bytes();
                (client.writer.as_ref().cloned(), bytes)
            }
            None => return,
        };
        if bytes.is_empty() {
            return;
        }
        let Some(writer) = writer else {
            return;
        };
        let Ok(serialized) = Self::frame_server_message(&ServerMessage::Graphics { bytes }) else {
            return;
        };
        let _ = writer.control.send(serialized);
    }

    fn send_all_clients_graphics_cleanup(&mut self) {
        let client_ids = self.clients.keys().copied().collect::<Vec<_>>();
        for client_id in client_ids {
            self.send_client_graphics_cleanup(client_id);
        }
    }

    fn update_client_host_theme_from_events(
        &mut self,
        client_id: u64,
        events: &[crate::raw_input::RawInputEvent],
    ) -> bool {
        let Some(client) = self.clients.get_mut(&client_id) else {
            return false;
        };

        if !client.update_host_theme_from_events(events) {
            return false;
        }

        if self.foreground_client_id == Some(client_id) {
            let mut changed = self.app.set_host_terminal_appearance_state(
                client.host_terminal_appearance,
                client.host_terminal_appearance_explicit,
            );
            changed |= self.app.set_host_terminal_theme(client.host_terminal_theme);
            if changed {
                self.resize_shared_runtime_to_effective_size_before_input();
            }
            changed
        } else {
            false
        }
    }

    fn update_client_outer_focus_from_events(
        &mut self,
        client_id: u64,
        events: &[crate::raw_input::RawInputEvent],
    ) {
        let Some(client) = self.clients.get_mut(&client_id) else {
            return;
        };
        let Some(next_focus) = client.update_outer_focus_from_events(events) else {
            return;
        };
        if self.foreground_client_id == Some(client_id) {
            self.app.state.outer_terminal_focus = Some(next_focus);
        }
    }

    /// Accepts pending client connections from the non-blocking listener.
    fn accept_client_connections(&mut self) -> io::Result<()> {
        if self.handoff_in_progress {
            return reject_pending_client_connections(&self.client_listener);
        }
        accept_pending_client_connections(
            &self.client_listener,
            &mut self.next_client_id,
            &self.should_quit,
            &self.server_event_tx,
        )
    }

    /// Drains server events from the dedicated channel.
    ///
    /// Returns true if any input was processed (requiring a re-render).
    fn drain_server_events(&mut self) -> bool {
        let mut changed = false;
        while !self.should_quit.load(Ordering::Acquire) {
            let Ok(ev) = self.server_event_rx.try_recv() else {
                break;
            };
            changed |= self.handle_server_event(ev);
        }
        changed
    }

    fn drain_server_events_with_render_impact(&mut self) -> RenderImpact {
        let mut impact = RenderImpact::None;
        while !self.should_quit.load(Ordering::Acquire) {
            let Ok(ev) = self.server_event_rx.try_recv() else {
                break;
            };
            impact.merge(self.handle_server_event_with_render_impact(ev));
        }
        impact
    }

    async fn reject_late_client_connections(&mut self) {
        self.server_event_rx.close();
        while let Some(event) = self.server_event_rx.recv().await {
            self.settle_server_event_at_stop_boundary(event);
        }
    }

    fn settle_event_selected_at_stop_boundary(&mut self, event: LoopEvent) {
        match event {
            LoopEvent::Internal(event) => {
                self.handle_internal_event_with_forwarding(event);
            }
            LoopEvent::ServerEvent(event) => self.settle_server_event_at_stop_boundary(event),
            _ => {}
        }
    }

    fn settle_server_event_at_stop_boundary(&mut self, event: ServerEvent) {
        if let ServerEvent::ClientConnected { writer, .. } = event {
            if let Ok(message) = Self::frame_server_message(&ServerMessage::ServerShutdown {
                reason: Some("server is shutting down".to_owned()),
            }) {
                let _ = writer.control.send(message);
            }
        }
    }

    fn terminal_id_by_string(&self, terminal_id: &str) -> Option<crate::terminal::TerminalId> {
        self.app
            .state
            .terminals
            .keys()
            .find(|id| id.to_string() == terminal_id)
            .cloned()
    }

    fn runtime_for_terminal_id_string(
        &self,
        terminal_id: &str,
    ) -> Option<&crate::terminal::TerminalRuntime> {
        let terminal_id = self.terminal_id_by_string(terminal_id)?;
        self.app.terminal_runtimes.get(&terminal_id)
    }

    fn resolve_terminal_target_id_string(&self, target: &str) -> Option<String> {
        if self.terminal_id_by_string(target).is_some() {
            return Some(target.to_owned());
        }
        self.app
            .resolve_terminal_target(target)
            .ok()
            .map(|resolved| resolved.terminal_id)
    }

    fn write_client_clipboard_image(
        &mut self,
        client_id: u64,
        extension: &str,
        data: &[u8],
    ) -> std::io::Result<String> {
        let staged = crate::server::clipboard_image::stage(client_id, extension, data)?;
        if let Some(client) = self.clients.get_mut(&client_id) {
            client.staged_clipboard_files.push(staged.path);
        }
        info!(client_id, bytes = data.len(), path = %staged.paste_text, "staged client clipboard image");
        Ok(staged.paste_text)
    }

    fn paste_client_clipboard_image_path(&mut self, client_id: u64, path: String) -> bool {
        if let Some(ClientConnection {
            mode: ClientConnectionMode::TerminalAttach { terminal_id },
            ..
        }) = self.clients.get(&client_id)
        {
            if let Some(runtime) = self.runtime_for_terminal_id_string(terminal_id) {
                let payload = paste_payload_for_runtime(runtime, &path);
                if let Err(err) = runtime.try_send_bytes(Bytes::from(payload)) {
                    warn!(client_id, terminal_id = %terminal_id, err = %err, "terminal attach clipboard image paste failed");
                }
            }
            return true;
        }

        let foreground_changed = self.promote_client_to_foreground(client_id);
        if foreground_changed {
            self.resize_shared_runtime_to_effective_size_before_input();
        }
        if let Some(client) = self.clients.get_mut(&client_id) {
            client.request_semantic_redraw_after_input();
        }
        self.app.route_client_events(
            vec![crate::raw_input::RawInputEvent::Paste(path)],
            self.foreground_client_id == Some(client_id),
        );
        true
    }

    fn resolve_terminal_session_target(
        &mut self,
        client_id: u64,
        target: &str,
        action: &str,
    ) -> Option<String> {
        if !self.client_is_pending_terminal_mode(client_id) {
            self.send_to_client(
                client_id,
                ServerMessage::ServerShutdown {
                    reason: Some(format!(
                        "terminal session {action} failed: connection is not pending terminal session"
                    )),
                },
            );
            self.remove_client_and_resize_if_needed(client_id);
            return None;
        }

        let Some(terminal_id) = self.resolve_terminal_target_id_string(target) else {
            self.send_to_client(
                client_id,
                ServerMessage::ServerShutdown {
                    reason: Some(format!(
                        "terminal session {action} failed: terminal target {target} not found"
                    )),
                },
            );
            self.remove_client_and_resize_if_needed(client_id);
            return None;
        };

        Some(terminal_id)
    }

    fn observe_terminal_client(&mut self, client_id: u64, target: String) -> bool {
        let Some(terminal_id) = self.resolve_terminal_session_target(client_id, &target, "observe")
        else {
            return false;
        };

        let stamp = self.allocate_activity_stamp();
        let Some(client) = self.clients.get_mut(&client_id) else {
            return false;
        };
        let (cols, rows) = client.terminal_size;
        client.mode = ClientConnectionMode::TerminalObserve {
            terminal_id: terminal_id.clone(),
        };
        client.render_state.reset_baseline();
        client.last_activity = stamp;
        let was_foreground = self.foreground_client_id == Some(client_id);
        if was_foreground {
            self.promote_latest_remaining_client();
        }

        info!(client_id, cols, rows, terminal_id = %terminal_id, "terminal observe client connected");
        true
    }

    fn control_terminal_client(&mut self, client_id: u64, target: String, takeover: bool) -> bool {
        let Some(terminal_id) = self.resolve_terminal_session_target(client_id, &target, "control")
        else {
            return false;
        };

        self.attach_terminal_client(client_id, terminal_id, takeover)
    }

    fn handle_terminal_attach_scroll(
        &mut self,
        client_id: u64,
        source: AttachScrollSource,
        direction: AttachScrollDirection,
        lines: u16,
        column: Option<u16>,
        row: Option<u16>,
        modifiers: u8,
    ) -> bool {
        let Some(ClientConnection {
            mode: ClientConnectionMode::TerminalAttach { terminal_id },
            ..
        }) = self.clients.get(&client_id)
        else {
            return false;
        };
        let Some(runtime) = self.runtime_for_terminal_id_string(terminal_id) else {
            return false;
        };

        if let Err(err) =
            apply_terminal_attach_scroll(runtime, source, direction, lines, column, row, modifiers)
        {
            warn!(client_id, terminal_id = %terminal_id, err = %err, "terminal attach scroll failed");
        }
        true
    }

    fn pane_effective_completion_state(
        &self,
        pane_id: crate::layout::PaneId,
    ) -> (crate::detect::AgentState, bool) {
        self.app
            .state
            .workspaces
            .iter()
            .find_map(|ws| {
                ws.tabs.iter().find_map(|tab| {
                    let pane = tab.panes.get(&pane_id)?;
                    self.app
                        .state
                        .terminals
                        .get(&pane.attached_terminal_id)
                        .map(|terminal| {
                            (terminal.state, terminal.current_completion_seq().is_some())
                        })
                })
            })
            .unwrap_or((crate::detect::AgentState::Unknown, false))
    }

    fn pane_effective_agent_label(&self, pane_id: crate::layout::PaneId) -> Option<String> {
        self.app.state.workspaces.iter().find_map(|ws| {
            ws.tabs.iter().find_map(|tab| {
                let pane = tab.panes.get(&pane_id)?;
                self.app
                    .state
                    .terminals
                    .get(&pane.attached_terminal_id)
                    .and_then(|terminal| terminal.effective_agent_label())
                    .map(str::to_string)
            })
        })
    }

    fn forward_pane_state_update_notifications_to_clients(
        &mut self,
        update: &crate::app::actions::PaneStateUpdate,
    ) {
        if self.app.state.toast_config.delay_seconds != 0 {
            return;
        }

        let is_active_tab = self
            .app
            .state
            .pane_is_in_active_tab(update.ws_idx, update.pane_id);
        let suppress_active_tab_notifications =
            self.active_tab_suppresses_notifications(is_active_tab);

        if self.app.state.sound.allows(update.known_agent) {
            if let Some(sound) =
                crate::app::actions::notification_sound_for_state_change_with_agent_labels(
                    suppress_active_tab_notifications,
                    update.previous_state,
                    update.state,
                    update.previous_agent_label.as_deref(),
                    update.agent_label.as_deref(),
                    update.completed_work,
                )
            {
                self.send_notify_to_foreground_client(
                    protocol::NotifyKind::Sound,
                    sound_notify_message(sound),
                    None,
                );
            }
        }

        if !should_forward_toast_to_clients(self.app.state.toast_config.delivery) {
            return;
        }
        let Some(kind) = crate::app::actions::notification_toast_for_pane_state_update(
            suppress_active_tab_notifications,
            update,
        ) else {
            return;
        };
        let Some(ws) = self.app.state.workspaces.get(update.ws_idx) else {
            return;
        };
        let Some(agent_label) = update.agent_label.as_deref() else {
            return;
        };
        let event_text = match kind {
            crate::app::state::ToastKind::NeedsAttention => "needs attention",
            crate::app::state::ToastKind::Finished => "finished",
            crate::app::state::ToastKind::UpdateInstalled => "updated",
        };
        let workspace_label =
            ws.display_name_from(&self.app.state.terminals, &self.app.terminal_runtimes);
        let context = crate::app::actions::notification_context(
            ws,
            &workspace_label,
            update.ws_idx,
            update.pane_id,
        );
        self.send_notify_to_foreground_client(
            toast_notify_kind(self.app.state.toast_config.delivery)
                .expect("toast forwarding requires a client notification kind"),
            format!("{agent_label} {event_text}"),
            non_empty_body(&context),
        );
    }

    fn forward_agent_notification_delivery(
        &mut self,
        delivery: &crate::app::state::AgentNotificationDelivery,
    ) {
        if let Some(sound) = delivery.sound {
            self.send_notify_to_foreground_client(
                protocol::NotifyKind::Sound,
                sound_notify_message(sound),
                None,
            );
        }

        if should_forward_toast_to_clients(self.app.state.toast_config.delivery) {
            if let Some(toast) = &delivery.client_notification {
                self.send_notify_to_foreground_client(
                    toast_notify_kind(self.app.state.toast_config.delivery)
                        .expect("toast forwarding requires a client notification kind"),
                    &toast.title,
                    non_empty_body(&toast.context),
                );
            }
        }
    }

    fn send_notify_to_foreground_client(
        &mut self,
        kind: protocol::NotifyKind,
        message: impl Into<String>,
        body: Option<String>,
    ) -> bool {
        self.send_to_foreground_client(ServerMessage::Notify {
            kind,
            message: message.into(),
            body,
        })
    }

    fn send_flat_toast_to_foreground_client(
        &mut self,
        kind: protocol::NotifyKind,
        message: impl AsRef<str>,
    ) -> bool {
        let (title, body) = crate::terminal_notify::split_message(message.as_ref());
        self.send_notify_to_foreground_client(kind, title, body.map(str::to_string))
    }

    fn handle_notification_show_api(
        &mut self,
        id: String,
        params: api::schema::NotificationShowParams,
    ) -> String {
        use api::schema::{NotificationShowReason, ResponseResult};

        let Some(title) = sanitize_notification_text(&params.title, 80) else {
            return serde_json::to_string(&api::schema::ErrorResponse {
                id,
                error: api::schema::ErrorBody {
                    code: "invalid_params".into(),
                    message: "notification title is empty".into(),
                },
            })
            .unwrap_or_else(|_| "{}".to_string());
        };

        match self.app.state.toast_config.delivery {
            config::ToastDelivery::Off => {
                return serde_json::to_string(&api::schema::SuccessResponse {
                    id,
                    result: ResponseResult::NotificationShow {
                        shown: false,
                        reason: NotificationShowReason::Disabled,
                    },
                })
                .unwrap_or_else(|_| "{}".to_string());
            }
            config::ToastDelivery::Zynk => {
                let sound = params.sound;
                let response = self.app.handle_api_request_after_internal_events_drained(
                    api::schema::Request {
                        id,
                        method: api::schema::Method::NotificationShow(params),
                    },
                );
                if notification_show_response_shown(&response) {
                    self.forward_api_notification_sound(sound);
                }
                return response;
            }
            config::ToastDelivery::Terminal | config::ToastDelivery::System => {}
        }

        let body = params
            .body
            .as_deref()
            .and_then(|body| sanitize_notification_text(body, 240));
        if self.app.api_notification_rate_limited(Instant::now()) {
            return serde_json::to_string(&api::schema::SuccessResponse {
                id,
                result: ResponseResult::NotificationShow {
                    shown: false,
                    reason: NotificationShowReason::RateLimited,
                },
            })
            .unwrap_or_else(|_| "{}".to_string());
        }
        let kind = toast_notify_kind(self.app.state.toast_config.delivery)
            .expect("terminal/system delivery has notify kind");
        let shown = self.send_notify_to_foreground_client(kind, title, body);
        if shown {
            self.app.mark_api_notification_shown(Instant::now());
            self.forward_api_notification_sound(params.sound);
        }
        let reason = if shown {
            NotificationShowReason::Shown
        } else {
            NotificationShowReason::NoForegroundClient
        };

        serde_json::to_string(&api::schema::SuccessResponse {
            id,
            result: ResponseResult::NotificationShow { shown, reason },
        })
        .unwrap_or_else(|_| "{}".to_string())
    }

    fn handle_client_window_title_api(&mut self, id: String, title: Option<String>) -> String {
        use api::schema::{ClientWindowTitleReason, ResponseResult};

        let title = match title {
            Some(title) => match crate::config::sanitize_window_title_text(&title) {
                Some(title) => Some(title),
                None => {
                    return serde_json::to_string(&api::schema::ErrorResponse {
                        id,
                        error: api::schema::ErrorBody {
                            code: "invalid_params".into(),
                            message: "window title is empty".into(),
                        },
                    })
                    .unwrap_or_else(|_| "{}".to_string());
                }
            },
            None => None,
        };
        let set_title = title.is_some();
        self.api_window_title = title.clone();
        let title = title.or_else(|| self.configured_window_title());
        let changed = self.send_window_title(title);
        let reason = match (changed, set_title) {
            (true, true) => ClientWindowTitleReason::Set,
            (true, false) => ClientWindowTitleReason::Cleared,
            (false, _) => ClientWindowTitleReason::NoForegroundClient,
        };
        serde_json::to_string(&api::schema::SuccessResponse {
            id,
            result: ResponseResult::ClientWindowTitle { changed, reason },
        })
        .unwrap_or_else(|_| "{}".to_string())
    }

    fn sync_terminal_title_sources(
        &mut self,
        sources: &HashSet<crate::layout::PaneId>,
    ) -> (bool, bool) {
        let focused_source = self
            .app
            .state
            .active
            .and_then(|ws_idx| self.app.state.workspaces.get(ws_idx))
            .and_then(|workspace| workspace.focused_pane_id())
            .is_some_and(|pane_id| sources.contains(&pane_id));
        let changes = self.app.sync_terminal_title_sources(sources);
        let outer_title_synced = focused_source && self.app.window_title_uses_terminal_title();
        if outer_title_synced {
            self.sync_window_title();
        }
        (
            self.app.terminal_title_sidebar_changed(&changes),
            outer_title_synced,
        )
    }

    fn configured_window_title(&self) -> Option<String> {
        self.app
            .window_title()
            .and_then(|title| crate::config::sanitize_window_title_text(&title))
    }

    fn sync_window_title(&mut self) {
        let title = match &self.api_window_title {
            Some(title) => Some(title.clone()),
            None if self.app.window_title_configured() => self.configured_window_title(),
            None => return,
        };
        if let (Some(client_id), Some((sent_client_id, sent_title))) =
            (self.foreground_client_id, self.sent_window_title.as_ref())
        {
            if *sent_client_id == client_id && *sent_title == title {
                return;
            }
        }
        self.send_window_title(title);
    }

    fn send_window_title(&mut self, title: Option<String>) -> bool {
        let Some(client_id) = self.foreground_client_id else {
            self.sent_window_title = None;
            return false;
        };
        if self
            .clients
            .get(&client_id)
            .is_none_or(|client| client.writer.is_none())
        {
            self.sent_window_title = None;
            return false;
        }
        let sent = self.send_to_client(
            client_id,
            ServerMessage::WindowTitle {
                title: title.clone(),
            },
        );
        self.sent_window_title = sent.then_some((client_id, title));
        sent
    }

    fn forward_api_notification_sound(&mut self, sound: api::schema::NotificationShowSound) {
        let Some(sound) = sound.to_sound() else {
            return;
        };
        self.send_notify_to_foreground_client(
            protocol::NotifyKind::Sound,
            sound_notify_message(sound),
            None,
        );
    }

    /// Handles a single internal event with forwarding logic for clipboard,
    /// sound, and toast notifications to connected clients.
    ///
    /// ALL internal events MUST be routed through this method to ensure
    /// clipboard/notify forwarding is never bypassed. Do not call
    /// `self.app.handle_internal_event()` directly for any internal event
    /// in the headless server — use this method instead.
    ///
    /// Returns true if the event changed visual state (requiring a re-render).
    fn handle_internal_event_with_forwarding(&mut self, ev: AppEvent) -> bool {
        match &ev {
            AppEvent::TerminalBell { pane_id, count } => {
                if !self.send_to_foreground_client(ServerMessage::TerminalBell { count: *count }) {
                    debug!(
                        pane = pane_id.raw(),
                        count, "dropped terminal bell without a foreground client"
                    );
                }
                false
            }
            AppEvent::ClipboardWrite { content } => {
                // Clipboard writes are client-local side effects. Forward them only to
                // the foreground client instead of broadcasting to every attached client.
                let data = base64::engine::general_purpose::STANDARD.encode(content.as_slice());
                if self.send_to_foreground_client(ServerMessage::Clipboard { data }) {
                    self.app.show_clipboard_feedback();
                }
                true
            }
            AppEvent::StateChanged { pane_id, agent, .. } => {
                // Capture toast before handling.
                let toast_before = self.app.state.toast.clone();
                let pane_id_val = *pane_id;
                let agent_val = *agent;

                // Find the previous effective state of this pane before the event
                // is processed. Notifications must follow effective state changes,
                // not raw fallback reports that may be masked by hook authority.
                let prev_state = self.pane_effective_completion_state(pane_id_val).0;
                let prev_agent_label = self.pane_effective_agent_label(pane_id_val);

                // Handle the state change (updates pane state, sets toast on AppState).
                // Headless mode disables local sound playback separately from the
                // sound policy so reloads can keep server-side notification policy live.
                self.sync_foreground_client_state();
                self.app.handle_internal_event(ev);

                // Forward sound notification to clients when server-side sound policy allows it.
                let is_active_tab = self
                    .app
                    .state
                    .active
                    .and_then(|ws_idx| self.app.state.workspaces.get(ws_idx))
                    .is_some_and(|ws| {
                        ws.find_tab_index_for_pane(pane_id_val)
                            .is_some_and(|tab_idx| ws.active_tab_index() == tab_idx)
                    });

                let suppress_active_tab_notifications =
                    self.active_tab_suppresses_notifications(is_active_tab);

                let (next_state, completed_work) =
                    self.pane_effective_completion_state(pane_id_val);
                let next_agent_label = self.pane_effective_agent_label(pane_id_val);

                if self.app.state.toast_config.delay_seconds == 0
                    && self.app.state.sound.allows(agent_val)
                {
                    if let Some(sound) =
                        crate::app::actions::notification_sound_for_state_change_with_agent_labels(
                            suppress_active_tab_notifications,
                            prev_state,
                            next_state,
                            prev_agent_label.as_deref(),
                            next_agent_label.as_deref(),
                            completed_work,
                        )
                    {
                        self.send_notify_to_foreground_client(
                            protocol::NotifyKind::Sound,
                            sound_notify_message(sound),
                            None,
                        );
                    }
                }

                let toast_msg = if self.app.state.toast_config.delay_seconds == 0
                    && should_forward_toast_to_clients(self.app.state.toast_config.delivery)
                {
                    if self.app.state.toast.is_some() && self.app.state.toast != toast_before {
                        self.app
                            .state
                            .toast
                            .as_ref()
                            .map(|toast| format!("{}: {}", toast.title, toast.context))
                    } else {
                        toast_message_from_state_change(
                            &self.app.state,
                            &self.app.terminal_runtimes,
                            pane_id_val,
                            suppress_active_tab_notifications,
                            prev_state,
                            next_state,
                            prev_agent_label.as_deref(),
                        )
                    }
                } else {
                    None
                };

                if let Some(msg) = toast_msg {
                    self.send_flat_toast_to_foreground_client(
                        toast_notify_kind(self.app.state.toast_config.delivery)
                            .expect("toast forwarding requires a client notification kind"),
                        msg,
                    );
                }

                true
            }
            AppEvent::HookStateReported {
                pane_id,
                agent_label,
                ..
            } => {
                // Hook reports can be stale or no-op after sequence rejection.
                // Forward only effective state changes observed after handling.
                let toast_before = self.app.state.toast.clone();
                let pane_id_val = *pane_id;
                let agent_val = crate::detect::parse_agent_label(agent_label);

                // Capture the previous effective state for this pane. Hook reports
                // are already folded into pane.state; raw hook transitions must not
                // produce a second notification path.
                let prev_state = self.pane_effective_completion_state(pane_id_val).0;
                let prev_agent_label = self.pane_effective_agent_label(pane_id_val);

                self.sync_foreground_client_state();
                self.app.handle_internal_event(ev);

                // Forward sound notification based on the effective transition when
                // server-side sound policy allows it.
                let is_active_tab = self
                    .app
                    .state
                    .active
                    .and_then(|ws_idx| self.app.state.workspaces.get(ws_idx))
                    .is_some_and(|ws| {
                        ws.find_tab_index_for_pane(pane_id_val)
                            .is_some_and(|tab_idx| ws.active_tab_index() == tab_idx)
                    });

                let suppress_active_tab_notifications =
                    self.active_tab_suppresses_notifications(is_active_tab);

                let (next_state, completed_work) =
                    self.pane_effective_completion_state(pane_id_val);
                let next_agent_label = self.pane_effective_agent_label(pane_id_val);

                if self.app.state.toast_config.delay_seconds == 0
                    && self.app.state.sound.allows(agent_val)
                {
                    if let Some(sound) =
                        crate::app::actions::notification_sound_for_state_change_with_agent_labels(
                            suppress_active_tab_notifications,
                            prev_state,
                            next_state,
                            prev_agent_label.as_deref(),
                            next_agent_label.as_deref(),
                            completed_work,
                        )
                    {
                        self.send_notify_to_foreground_client(
                            protocol::NotifyKind::Sound,
                            sound_notify_message(sound),
                            None,
                        );
                    }
                }

                let toast_msg = if self.app.state.toast_config.delay_seconds == 0
                    && should_forward_toast_to_clients(self.app.state.toast_config.delivery)
                {
                    if self.app.state.toast.is_some() && self.app.state.toast != toast_before {
                        self.app
                            .state
                            .toast
                            .as_ref()
                            .map(|toast| format!("{}: {}", toast.title, toast.context))
                    } else {
                        toast_message_from_state_change(
                            &self.app.state,
                            &self.app.terminal_runtimes,
                            pane_id_val,
                            suppress_active_tab_notifications,
                            prev_state,
                            next_state,
                            prev_agent_label.as_deref(),
                        )
                    }
                } else {
                    None
                };

                if let Some(msg) = toast_msg {
                    self.send_flat_toast_to_foreground_client(
                        toast_notify_kind(self.app.state.toast_config.delivery)
                            .expect("toast forwarding requires a client notification kind"),
                        msg,
                    );
                }

                true
            }
            AppEvent::UpdateReady {
                version,
                install_command,
            } => {
                let toast_before = self.app.state.toast.clone();
                let version = version.clone();
                let install_command = install_command.clone();

                self.app.handle_internal_event(ev);

                let toast_msg =
                    if should_forward_toast_to_clients(self.app.state.toast_config.delivery) {
                        if self.app.state.toast.is_some() && self.app.state.toast != toast_before {
                            self.app
                                .state
                                .toast
                                .as_ref()
                                .map(|toast| format!("{}: {}", toast.title, toast.context))
                        } else {
                            Some(format!(
                                "v{version} available: {}",
                                crate::update::update_install_instruction(&install_command)
                            ))
                        }
                    } else {
                        None
                    };

                if let Some(msg) = toast_msg {
                    self.send_flat_toast_to_foreground_client(
                        toast_notify_kind(self.app.state.toast_config.delivery)
                            .expect("toast forwarding requires a client notification kind"),
                        msg,
                    );
                }

                true
            }
            AppEvent::PaneDied { pane_id, .. } => {
                let checkpointed = self.app.checkpoint_internal_pane_exit(&ev);
                let pane_id_val = *pane_id;
                let terminal_id = self.app.state.workspaces.iter().find_map(|ws| {
                    ws.tabs.iter().find_map(|tab| {
                        tab.panes
                            .get(pane_id)
                            .map(|pane| pane.attached_terminal_id.to_string())
                    })
                });
                if let Some(update) = self
                    .app
                    .state
                    .publish_pane_process_exit_if_agent(pane_id_val)
                {
                    self.app.emit_pane_state_update(&update);
                    self.forward_pane_state_update_notifications_to_clients(&update);
                }
                if checkpointed {
                    // Exit bookkeeping is not a user mutation of the preserved checkpoint.
                    self.app.finish_checkpointed_pane_exit();
                }

                self.app.handle_internal_event(ev);

                if self.app.find_pane(pane_id_val).is_none() {
                    if let Some(terminal_id) = terminal_id {
                        self.shutdown_terminal_stream_clients(
                            &terminal_id,
                            format!("terminal {terminal_id} exited"),
                        );
                    }
                }

                true
            }
            _ => self.app.handle_internal_event_with_render_impact(ev),
        }
    }

    /// Drains internal events, forwarding clipboard, sound, and toast
    /// notifications to connected clients instead of processing them locally.
    ///
    /// In the monolithic mode:
    /// - `ClipboardWrite` events are written to stdout via `write_osc52_bytes`.
    /// - Sound notifications are played locally via `sound::play`.
    /// - Toast notifications are set on AppState and rendered into the frame.
    ///
    /// In the headless server, there is no stdout terminal or audio subsystem,
    /// so we:
    /// - Forward `ClipboardWrite` as `ServerMessage::Clipboard` to the
    ///   foreground client only.
    /// - Detect when a sound would be played and forward as
    ///   `ServerMessage::Notify { kind: Sound }` to the foreground client.
    /// - Detect when a toast is set on AppState and forward as
    ///   `ServerMessage::Notify` to the foreground client for terminal/system delivery.
    fn drain_internal_events_with_forwarding(&mut self) -> bool {
        self.drain_internal_events_with_forwarding_up_to(crate::app::APP_EVENT_DRAIN_LIMIT)
            .1
    }

    fn drain_all_internal_events_with_forwarding(&mut self) -> bool {
        let mut changed = false;
        loop {
            let (had_event, batch_changed) =
                self.drain_internal_events_with_forwarding_up_to(crate::app::APP_EVENT_DRAIN_LIMIT);
            changed |= batch_changed;
            if !had_event || self.should_quit.load(Ordering::Acquire) {
                break;
            }
        }
        changed
    }

    fn drain_internal_events_with_forwarding_up_to(&mut self, limit: usize) -> (bool, bool) {
        let mut had_event = false;
        let mut changed = false;
        for _ in 0..limit {
            let Ok(ev) = self.app.event_rx.try_recv() else {
                break;
            };
            had_event = true;
            changed |= self.handle_internal_event_with_forwarding(ev);
        }
        (had_event, changed)
    }

    fn drain_client_config_reload_request(&mut self) {
        if !self.app.state.request_client_config_reload {
            return;
        }
        self.app.state.request_client_config_reload = false;
        self.send_to_all_clients(ServerMessage::ReloadSoundConfig);
    }

    /// Encodes a server message into a length-prefixed frame.
    fn frame_server_message(msg: &ServerMessage) -> Result<Vec<u8>, protocol::FramingError> {
        Self::frame_server_message_with_max(msg, MAX_FRAME_SIZE)
    }

    /// Encodes a server message using an explicit payload cap.
    fn frame_server_message_with_max(
        msg: &ServerMessage,
        max_frame_size: usize,
    ) -> Result<Vec<u8>, protocol::FramingError> {
        let mut framed = Vec::new();
        protocol::write_message(&mut framed, msg)?;
        let payload_len = framed.len().saturating_sub(4);
        if payload_len > max_frame_size {
            return Err(protocol::FramingError::Oversized {
                claimed: payload_len,
                max: max_frame_size,
            });
        }
        Ok(framed)
    }

    /// Sends a message to all connected clients.
    /// Broken connections are tracked and cleaned up.
    fn send_to_all_clients(&mut self, msg: ServerMessage) {
        let serialized = match Self::frame_server_message(&msg) {
            Ok(framed) => framed,
            Err(err) => {
                warn!(err = %err, "failed to serialize message for clients");
                return;
            }
        };

        let mut broken_clients: Vec<u64> = Vec::new();
        for (&client_id, client) in &mut self.clients {
            if let Some(writer) = &client.writer {
                if writer.control.send(serialized.clone()).is_err() {
                    debug!(client_id, "client writer channel closed during broadcast");
                    broken_clients.push(client_id);
                }
            }
        }

        // Remove broken clients.
        for client_id in broken_clients {
            self.remove_client_and_resize_if_needed(client_id);
        }
    }

    /// Sends a client-local side effect to the foreground client only.
    fn send_to_foreground_client(&mut self, msg: ServerMessage) -> bool {
        let Some(client_id) = self.foreground_client_id else {
            return false;
        };
        self.send_to_client(client_id, msg)
    }

    /// Sends a message to a specific client. Returns false if the client
    /// was not found or the send failed (client removed).
    fn send_to_client(&mut self, client_id: u64, msg: ServerMessage) -> bool {
        let serialized = match Self::frame_server_message(&msg) {
            Ok(framed) => framed,
            Err(err) => {
                warn!(client_id, err = %err, "failed to serialize message for client");
                return false;
            }
        };

        if let Some(client) = self.clients.get(&client_id) {
            if let Some(writer) = &client.writer {
                if writer.control.send(serialized).is_err() {
                    debug!(
                        client_id,
                        "client writer channel closed during targeted send"
                    );
                    self.remove_client_and_resize_if_needed(client_id);
                    return false;
                }
            }
            true
        } else {
            false
        }
    }

    fn shutdown_terminal_stream_clients(&mut self, terminal_id: &str, reason: String) {
        let client_ids = terminal_stream_client_ids(&self.clients, terminal_id);

        for client_id in client_ids {
            self.send_to_client(
                client_id,
                ServerMessage::ServerShutdown {
                    reason: Some(reason.clone()),
                },
            );
            self.remove_client_and_resize_if_needed(client_id);
        }
    }

    fn send_terminal_stream_detach_shutdown(&mut self, client_id: u64) {
        if matches!(
            self.clients.get(&client_id).map(|client| &client.mode),
            Some(
                ClientConnectionMode::TerminalAttach { .. }
                    | ClientConnectionMode::TerminalObserve { .. }
            )
        ) {
            self.send_to_client(
                client_id,
                ServerMessage::ServerShutdown {
                    reason: Some("detached".to_owned()),
                },
            );
        }
    }

    fn disconnect_all_clients_for_handoff(&mut self) {
        let client_ids = self.clients.keys().copied().collect::<Vec<_>>();
        for client_id in client_ids {
            self.send_client_graphics_cleanup(client_id);
            self.send_to_client(
                client_id,
                ServerMessage::ServerShutdown {
                    reason: Some(
                        "live update in progress; reconnect after handoff completes".to_owned(),
                    ),
                },
            );
            if let Some(client) = self.clients.get_mut(&client_id) {
                client.writer = None;
            }
            let _ = self.remove_client(client_id);
        }
        self.foreground_client_id = None;
        self.sync_foreground_client_state();
        self.resize_shared_runtime_to_effective_size();
    }

    fn attach_terminal_client(
        &mut self,
        client_id: u64,
        terminal_id: String,
        takeover: bool,
    ) -> bool {
        if !self.client_is_pending_terminal_mode(client_id) {
            self.send_to_client(
                client_id,
                ServerMessage::ServerShutdown {
                    reason: Some(
                        "terminal attach failed: connection is not pending terminal attach"
                            .to_owned(),
                    ),
                },
            );
            self.remove_client_and_resize_if_needed(client_id);
            return false;
        }

        let Some(real_terminal_id) = self.terminal_id_by_string(&terminal_id) else {
            self.send_to_client(
                client_id,
                ServerMessage::ServerShutdown {
                    reason: Some(format!(
                        "terminal attach failed: terminal {terminal_id} not found"
                    )),
                },
            );
            self.remove_client_and_resize_if_needed(client_id);
            return false;
        };

        if self
            .pending_alt_screen_reads
            .iter()
            .any(|pending| pending.terminal_id == real_terminal_id)
        {
            self.send_to_client(
                client_id,
                ServerMessage::ServerShutdown {
                    reason: Some(format!(
                        "terminal attach failed: terminal {terminal_id} has a read in progress; retry"
                    )),
                },
            );
            self.remove_client_and_resize_if_needed(client_id);
            return false;
        }

        if let Some(existing_owner) = self.terminal_attach_owners.get(&terminal_id).copied() {
            if existing_owner != client_id && !takeover {
                self.send_to_client(
                    client_id,
                    ServerMessage::ServerShutdown {
                        reason: Some(format!(
                            "terminal attach failed: terminal {terminal_id} already has an attached client; retry with --takeover"
                        )),
                    },
                );
                self.remove_client_and_resize_if_needed(client_id);
                return false;
            }
            if existing_owner != client_id {
                self.send_to_client(
                    existing_owner,
                    ServerMessage::ServerShutdown {
                        reason: Some("terminal attach taken over".to_owned()),
                    },
                );
                self.remove_client_and_resize_if_needed(existing_owner);
            }
        }

        let stamp = self.allocate_activity_stamp();
        let Some(client) = self.clients.get_mut(&client_id) else {
            return false;
        };
        let (cols, rows) = client.terminal_size;
        let cell_size = client.cell_size;
        client.mode = ClientConnectionMode::TerminalAttach {
            terminal_id: terminal_id.clone(),
        };
        client.render_state.reset_baseline();
        client.last_activity = stamp;
        let was_foreground = self.foreground_client_id == Some(client_id);
        if was_foreground {
            self.promote_latest_remaining_client();
        }

        info!(client_id, cols, rows, terminal_id = %terminal_id, "terminal attach client connected");
        self.terminal_attach_owners
            .insert(terminal_id.clone(), client_id);
        self.app
            .state
            .direct_attach_resize_locks
            .insert(real_terminal_id.clone());
        self.app
            .start_pending_agent_resume_for_terminal(&real_terminal_id, rows, cols, true);
        if let Some(runtime) = self.app.terminal_runtimes.get(&real_terminal_id) {
            runtime.resize(rows, cols, cell_size.width_px, cell_size.height_px);
        }
        true
    }

    fn client_is_pending_terminal_mode(&self, client_id: u64) -> bool {
        self.clients
            .get(&client_id)
            .is_some_and(|client| matches!(client.mode, ClientConnectionMode::TerminalPending))
    }

    /// Handles a server event. Returns true if the event requires a re-render.
    fn handle_client_input_events(
        &mut self,
        client_id: u64,
        events: Vec<crate::raw_input::RawInputEvent>,
    ) -> bool {
        let source_was_foreground = self.foreground_client_id == Some(client_id);
        let source_is_full_app = self
            .clients
            .get(&client_id)
            .is_some_and(ClientConnection::is_full_app_client);
        let host_surface_redraw = crate::raw_input::events_require_host_surface_redraw(
            &events,
            self.app.state.redraw_on_focus_gained,
        );
        let render_neutral_mouse_motion =
            events_are_render_neutral_mouse_motion(&events, self.app.state.mode);
        if let Some(client) = self.clients.get_mut(&client_id) {
            if host_surface_redraw {
                client.request_repaint();
                client.defer_full_render();
            } else if !render_neutral_mouse_motion {
                // Ensure semantic clients receive one post-input frame even if the
                // semantic buffer compares equal. Terminal-ANSI clients must keep their
                // server-side blit baseline; resetting it here forces a full redraw on
                // every keypress and makes remote sessions feel extremely slow.
                client.request_semantic_redraw_after_input();
            }
        }
        if source_is_full_app {
            self.update_client_outer_focus_from_events(client_id, &events);
            if events
                .iter()
                .any(|event| matches!(event, crate::raw_input::RawInputEvent::OuterFocusLost))
            {
                self.app.release_input_source_headless(client_id);
            }
        }
        let events = events_for_app_routing(events, source_was_foreground, source_is_full_app);
        let interaction = events_include_interaction(&events);
        let foreground_changed = if interaction {
            self.promote_client_to_foreground(client_id)
        } else {
            false
        };
        if foreground_changed {
            self.resize_shared_runtime_to_effective_size_before_input();
        }
        let theme_changed = self.update_client_host_theme_from_events(client_id, &events);
        // Client-local theme reports were applied above; route the captured batch
        // without updating every pane again for each palette entry.
        self.app.route_client_events_from(client_id, events, false);
        if self.app.take_config_reloaded_from_disk() {
            self.reload_server_config(false);
        } else {
            self.sync_foreground_client_state();
        }

        if self.app.state.detach_requested {
            self.app.state.detach_requested = false;
            info!(client_id, "client detach requested via keybind");

            self.send_client_graphics_cleanup(client_id);
            self.send_to_client(
                client_id,
                ServerMessage::ServerShutdown {
                    reason: Some("detached".to_owned()),
                },
            );

            if let Some(client) = self.clients.get_mut(&client_id) {
                client.writer = None;
            }

            false
        } else {
            foreground_changed || theme_changed || (interaction && !render_neutral_mouse_motion)
        }
    }

    fn admit_structured_client_input(&mut self, client_id: u64) -> bool {
        match self.clients.get(&client_id).map(|client| &client.mode) {
            Some(ClientConnectionMode::App) => true,
            Some(ClientConnectionMode::TerminalPending) => false,
            Some(ClientConnectionMode::TerminalAttach { .. }) => {
                self.send_to_client(
                    client_id,
                    ServerMessage::ServerShutdown {
                        reason: Some(DIRECT_STRUCTURED_INPUT_UNSUPPORTED.to_owned()),
                    },
                );
                self.remove_client_and_resize_if_needed(client_id);
                false
            }
            Some(ClientConnectionMode::TerminalObserve { .. }) | None => false,
        }
    }

    fn admit_pending_terminal_event(&mut self, event: &ServerEvent) -> bool {
        let client_id = match event {
            ServerEvent::ClientInput { client_id, .. }
            | ServerEvent::GraphicsTransmissionResult { client_id, .. }
            | ServerEvent::GraphicsTransmissionStarted { client_id, .. }
            | ServerEvent::ClientInputPixels { client_id, .. }
            | ServerEvent::ClientRawInputPending { client_id }
            | ServerEvent::ClientInputEvents { client_id, .. }
            | ServerEvent::ClientPasteRejected { client_id, .. }
            | ServerEvent::ClientClipboardImage { client_id, .. }
            | ServerEvent::ClientResize { client_id, .. } => *client_id,
            ServerEvent::ClientConnected { .. }
            | ServerEvent::ClientDirectGraphicsEnabled { .. }
            | ServerEvent::ClientAttachTerminal { .. }
            | ServerEvent::ClientObserveTerminal { .. }
            | ServerEvent::ClientControlTerminal { .. }
            | ServerEvent::ClientAttachScroll { .. }
            | ServerEvent::ClientDetach { .. }
            | ServerEvent::ClientDisconnected { .. }
            | ServerEvent::ClientWriterDrained { .. }
            | ServerEvent::QuitSignal => return true,
        };

        if !self.client_is_pending_terminal_mode(client_id) {
            return true;
        }
        self.send_to_client(
            client_id,
            ServerMessage::ServerShutdown {
                reason: Some(DIRECT_TARGET_REQUIRED.to_owned()),
            },
        );
        self.remove_client_and_resize_if_needed(client_id);
        false
    }

    fn handle_server_event(&mut self, ev: ServerEvent) -> bool {
        // This load is the final admission point for work already removed from
        // the queue. A later stop store belongs to the next admission.
        if self.should_quit.load(Ordering::Acquire) {
            self.settle_server_event_at_stop_boundary(ev);
            return false;
        }

        if !self.admit_pending_terminal_event(&ev) {
            return false;
        }

        if self.handoff_in_progress && Self::ignore_client_event_during_handoff(&ev) {
            return false;
        }

        match ev {
            ServerEvent::ClientConnected {
                client_id,
                cols,
                rows,
                cell_width_px,
                cell_height_px,
                keybindings,
                writer,
                render_encoding,
                direct_attach_requested,
                direct_graphics,
            } => {
                if self.handoff_in_progress {
                    if let Ok(message) =
                        Self::frame_server_message(&ServerMessage::ServerShutdown {
                            reason: Some(
                                "live update in progress; reconnect after handoff completes"
                                    .to_owned(),
                            ),
                        })
                    {
                        let _ = writer.control.send(message);
                    }
                    return false;
                }
                let first_app_client = !direct_attach_requested && self.app_client_count() == 0;
                info!(
                    client_id,
                    cols,
                    rows,
                    cell_width_px,
                    cell_height_px,
                    ?render_encoding,
                    "client connected"
                );
                let last_activity = self.allocate_activity_stamp();
                let mut connection = ClientConnection::new_with_mode(
                    if direct_attach_requested {
                        ClientConnectionMode::TerminalPending
                    } else {
                        ClientConnectionMode::App
                    },
                    keybindings,
                    (cols, rows),
                    crate::kitty_graphics::HostCellSize {
                        width_px: cell_width_px,
                        height_px: cell_height_px,
                    },
                    crate::terminal_theme::TerminalTheme::default(),
                    None,
                    last_activity,
                    render_encoding,
                    Some(writer),
                );
                connection.direct_graphics = direct_graphics;
                connection.pixel_mouse = direct_graphics;
                self.clients.insert(client_id, connection);
                if !direct_attach_requested {
                    self.foreground_client_id = Some(client_id);
                }
                if first_app_client {
                    self.app.mark_git_status_refresh_due(Instant::now());
                }
                self.sync_foreground_client_state();
                self.resize_shared_runtime_to_effective_size();
                self.nudge_handoff_panes_on_first_client_attach();
                true
            }
            ServerEvent::ClientDirectGraphicsEnabled { client_id } => {
                self.enable_direct_graphics_for_client(client_id)
            }
            ServerEvent::GraphicsTransmissionResult {
                client_id,
                transfer_id,
                image_id,
                success,
            } => self.complete_direct_graphics(client_id, transfer_id, image_id, success),
            ServerEvent::GraphicsTransmissionStarted {
                client_id,
                transfer_id,
                image_id,
            } => self.start_direct_graphics_response(client_id, transfer_id, image_id),
            ServerEvent::ClientInputPixels {
                client_id,
                data,
                geometry,
            } => {
                let coordinates_valid = crate::input::mouse::parse_report(&data)
                    .and_then(|(x, y)| geometry.cell(x, y))
                    .is_some();
                let valid = coordinates_valid
                    && self.clients.get(&client_id).is_some_and(|client| {
                        let cell = client.cell_size;
                        client.is_full_app_client()
                            && client.host_sgr_pixels_active == Some(true)
                            && client.terminal_size == (geometry.cols, geometry.rows)
                            && cell.is_known()
                            && cell.width_px == geometry.width_px / u32::from(geometry.cols)
                            && cell.height_px == geometry.height_px / u32::from(geometry.rows)
                    });
                if !valid || self.handoff_in_progress || !self.focused_pane_graphics_demand() {
                    return false;
                }
                let foreground_changed = self.promote_client_to_foreground(client_id);
                if foreground_changed {
                    self.resize_shared_runtime_to_effective_size_before_input();
                }
                self.app
                    .route_client_pixel_mouse(client_id, &data, geometry)
                    || foreground_changed
            }
            ServerEvent::ClientAttachTerminal {
                client_id,
                terminal_id,
                takeover,
            } => self.attach_terminal_client(client_id, terminal_id, takeover),
            ServerEvent::ClientObserveTerminal { client_id, target } => {
                self.observe_terminal_client(client_id, target)
            }
            ServerEvent::ClientControlTerminal {
                client_id,
                target,
                takeover,
            } => self.control_terminal_client(client_id, target, takeover),
            ServerEvent::ClientAttachScroll {
                client_id,
                source,
                direction,
                lines,
                column,
                row,
                modifiers,
            } => self.handle_terminal_attach_scroll(
                client_id, source, direction, lines, column, row, modifiers,
            ),
            ServerEvent::ClientInput { client_id, data } => {
                if self.handoff_in_progress {
                    debug!(
                        client_id,
                        len = data.len(),
                        "ignored client input during handoff"
                    );
                    return false;
                }
                debug!(client_id, len = data.len(), "client input received");
                if let Some(ClientConnection {
                    mode: ClientConnectionMode::TerminalAttach { terminal_id },
                    ..
                }) = self.clients.get(&client_id)
                {
                    if let Some(runtime) = self.runtime_for_terminal_id_string(terminal_id) {
                        if let Err(err) = apply_terminal_attach_input(runtime, data) {
                            warn!(client_id, terminal_id = %terminal_id, err = %err);
                        }
                    }
                    return true;
                }
                if !self
                    .clients
                    .get(&client_id)
                    .is_some_and(|client| client.mode.allows_write_messages())
                {
                    return false;
                }
                let events = if let Some(client) = self.clients.get_mut(&client_id) {
                    let mut events = client.raw_input.push(&data);
                    // The thin client only forwards a bare ESC after its local input timeout.
                    if data.as_slice() == b"\x1b" {
                        events.extend(client.raw_input.flush_timeout());
                    }
                    events
                } else {
                    Vec::new()
                };
                self.handle_client_input_events(client_id, events)
            }
            ServerEvent::ClientRawInputPending { .. } => false,
            ServerEvent::ClientInputEvents { client_id, events } => {
                if self.handoff_in_progress {
                    debug!(
                        client_id,
                        len = events.len(),
                        "ignored client input events during handoff"
                    );
                    return false;
                }
                debug!(
                    client_id,
                    len = events.len(),
                    "client input events received"
                );
                if !self.admit_structured_client_input(client_id) {
                    return false;
                }
                let events = events
                    .iter()
                    .map(crate::protocol::ClientInputEvent::to_raw_input_event)
                    .collect();
                self.handle_client_input_events(client_id, events)
            }
            ServerEvent::ClientPasteRejected {
                client_id,
                origin,
                size,
                max,
            } => {
                match origin {
                    PasteRejectionOrigin::RawInput => {}
                    PasteRejectionOrigin::StructuredInputEvents => {
                        if !self.admit_structured_client_input(client_id) {
                            return false;
                        }
                    }
                }
                self.send_to_client(
                    client_id,
                    ServerMessage::Notify {
                        kind: protocol::NotifyKind::Toast,
                        message: "Paste rejected".to_owned(),
                        body: Some(format!(
                            "Input message is {size} bytes; Zynk's limit is {max} bytes"
                        )),
                    },
                );
                false
            }
            ServerEvent::ClientClipboardImage {
                client_id,
                extension,
                data,
            } => {
                debug!(
                    client_id,
                    len = data.len(),
                    extension = %extension,
                    "client clipboard image received"
                );
                if !self
                    .clients
                    .get(&client_id)
                    .is_some_and(|client| client.mode.allows_write_messages())
                {
                    return false;
                }
                match self.write_client_clipboard_image(client_id, &extension, &data) {
                    Ok(path) => self.paste_client_clipboard_image_path(client_id, path),
                    Err(err) => {
                        warn!(client_id, err = %err, "failed to stage client clipboard image");
                        true
                    }
                }
            }
            ServerEvent::ClientResize {
                client_id,
                cols,
                rows,
                cell_width_px,
                cell_height_px,
            } => {
                info!(
                    client_id,
                    cols, rows, cell_width_px, cell_height_px, "client resize"
                );
                let direct_terminal_id = if let Some(ClientConnection {
                    mode: ClientConnectionMode::TerminalAttach { terminal_id },
                    terminal_size,
                    cell_size,
                    render_state,
                    ..
                }) = self.clients.get_mut(&client_id)
                {
                    *terminal_size = (cols, rows);
                    let observed = crate::kitty_graphics::HostCellSize {
                        width_px: cell_width_px,
                        height_px: cell_height_px,
                    };
                    if observed.is_known() {
                        *cell_size = observed;
                    }
                    render_state.request_repaint();
                    Some((terminal_id.clone(), *cell_size))
                } else {
                    None
                };
                if let Some((terminal_id, cell_size)) = direct_terminal_id {
                    if let Some(runtime) = self.runtime_for_terminal_id_string(&terminal_id) {
                        runtime.resize(rows, cols, cell_size.width_px, cell_size.height_px);
                    }
                    return true;
                }
                if let Some(ClientConnection {
                    mode: ClientConnectionMode::TerminalObserve { .. },
                    terminal_size,
                    cell_size,
                    render_state,
                    ..
                }) = self.clients.get_mut(&client_id)
                {
                    *terminal_size = (cols, rows);
                    let observed = crate::kitty_graphics::HostCellSize {
                        width_px: cell_width_px,
                        height_px: cell_height_px,
                    };
                    if observed.is_known() {
                        *cell_size = observed;
                    }
                    render_state.request_repaint();
                    return true;
                }
                if let Some(client) = self.clients.get_mut(&client_id) {
                    client.terminal_size = (cols, rows);
                    let observed = crate::kitty_graphics::HostCellSize {
                        width_px: cell_width_px,
                        height_px: cell_height_px,
                    };
                    if observed.is_known() {
                        client.cell_size = observed;
                    }
                }
                self.promote_client_to_foreground(client_id);
                self.resize_shared_runtime_to_effective_size();
                true
            }
            ServerEvent::ClientDetach { client_id } => {
                info!(client_id, "client detached");
                self.send_terminal_stream_detach_shutdown(client_id);
                self.remove_client_and_resize_if_needed(client_id);
                true
            }
            ServerEvent::ClientDisconnected { client_id } => {
                info!(client_id, "client disconnected");
                self.remove_client_and_resize_if_needed(client_id);
                true
            }
            ServerEvent::ClientWriterDrained { client_id } => {
                let Some(client) = self.clients.get_mut(&client_id) else {
                    return false;
                };
                client.take_deferred_render() != DeferredRender::None
            }
            ServerEvent::QuitSignal => {
                // The quit check at the top of the loop handles this.
                // No render needed — the next iteration will initiate shutdown.
                false
            }
        }
    }

    fn handle_server_event_with_render_impact(&mut self, ev: ServerEvent) -> RenderImpact {
        let deferred = match &ev {
            ServerEvent::ClientWriterDrained { client_id } => self
                .clients
                .get(client_id)
                .map_or(DeferredRender::None, ClientConnection::deferred_render),
            _ => DeferredRender::None,
        };
        let changed = self.handle_server_event(ev);
        if !changed {
            RenderImpact::None
        } else if deferred == DeferredRender::Graphics {
            RenderImpact::Graphics
        } else {
            RenderImpact::Full
        }
    }

    fn ignore_client_event_during_handoff(ev: &ServerEvent) -> bool {
        !matches!(
            ev,
            ServerEvent::ClientConnected { .. }
                | ServerEvent::ClientDisconnected { .. }
                | ServerEvent::ClientWriterDrained { .. }
                | ServerEvent::QuitSignal
        )
    }

    fn agent_read_not_idle_error(
        &self,
        request: &api::schema::Request,
    ) -> Option<api::schema::ErrorBody> {
        use api::schema::{Method, ReadFormat, ReadSource};

        let Method::AgentRead(params) = &request.method else {
            return None;
        };
        let requested = params.lines?;
        if params.format != ReadFormat::Text
            || !matches!(
                params.source,
                ReadSource::Recent | ReadSource::RecentUnwrapped
            )
        {
            return None;
        }
        let target = self.app.resolve_terminal_target(&params.target).ok()?;
        let terminal = self
            .app
            .state
            .terminals
            .values()
            .find(|terminal| terminal.id.as_str() == target.terminal_id)?;
        if terminal.effective_known_agent().is_none()
            || terminal.state == crate::detect::AgentState::Idle
        {
            return None;
        }
        let runtime = self.app.terminal_runtimes.get(&terminal.id)?;
        let (screen, snapshot) = runtime.screen_text_snapshot()?;
        if screen != crate::ghostty::ActiveScreen::Alternate
            || snapshot.rows.len() >= requested.min(1000) as usize
        {
            return None;
        }
        let status = crate::detect::manifest::agent_state_label(terminal.state);
        Some(api::schema::ErrorBody {
            code: "agent_not_idle".into(),
            message: format!(
                "cannot read {requested} lines while {} is {status}: its alternate-screen history can only be captured by scrolling while idle. Wait and retry, or use --source visible",
                params.target
            ),
        })
    }

    fn alt_screen_read_spec(&self, request: &api::schema::Request) -> Option<AltScreenReadSpec> {
        use api::schema::{Method, ReadFormat, ReadIntent, ReadSource};

        let (target, source, lines, format) = match &request.method {
            Method::AgentRead(params) => (
                self.app.resolve_terminal_target(&params.target).ok()?,
                params.source,
                params.lines,
                params.format,
            ),
            Method::PaneRead(params) if params.intent == ReadIntent::Interactive => (
                self.app.resolve_terminal_target(&params.pane_id).ok()?,
                params.source,
                params.lines,
                params.format,
            ),
            _ => return None,
        };
        if format != ReadFormat::Text
            || !matches!(source, ReadSource::Recent | ReadSource::RecentUnwrapped)
        {
            return None;
        }
        let lines = lines.unwrap_or(80).min(1000) as usize;
        if lines == 0
            || self
                .terminal_attach_owners
                .contains_key(target.terminal_id.as_str())
            || self
                .pending_alt_screen_reads
                .iter()
                .any(|pending| pending.terminal_id.as_str() == target.terminal_id.as_str())
        {
            return None;
        }
        let terminal = self
            .app
            .state
            .terminals
            .values()
            .find(|terminal| terminal.id.as_str() == target.terminal_id)?;
        if terminal.effective_known_agent().is_none()
            || terminal.state != crate::detect::AgentState::Idle
        {
            return None;
        }
        let runtime = self.app.terminal_runtimes.get(&terminal.id)?;
        if runtime.wheel_routing() != Some(crate::pane::WheelRouting::MouseReport) {
            return None;
        }
        let (screen, initial, content_seq) = runtime.screen_text_snapshot_with_seq()?;
        if screen != crate::ghostty::ActiveScreen::Alternate || initial.rows.len() >= lines {
            return None;
        }
        Some(AltScreenReadSpec {
            terminal_id: terminal.id.clone(),
            lines,
            unwrap: source == ReadSource::RecentUnwrapped,
            initial,
            content_seq,
        })
    }

    fn process_pending_alt_screen_reads(&mut self, now: Instant) -> bool {
        let completed_alt_screen_reads = self.poll_pending_alt_screen_reads(now);
        self.release_deferred_alt_screen_terminals(completed_alt_screen_reads)
    }

    fn poll_pending_alt_screen_reads(&mut self, now: Instant) -> Vec<crate::terminal::TerminalId> {
        let pending = std::mem::take(&mut self.pending_alt_screen_reads);
        let mut completed = Vec::new();
        for read in pending {
            let terminal_id = read.terminal_id.clone();
            let runtime = self.app.terminal_runtimes.get(&read.terminal_id);
            let remains_idle = self
                .app
                .state
                .terminals
                .get(&read.terminal_id)
                .is_some_and(|terminal| terminal.state == crate::detect::AgentState::Idle);
            let attached = self
                .terminal_attach_owners
                .contains_key(read.terminal_id.as_str());
            let outcome = if remains_idle && !attached {
                read.poll(runtime, now)
            } else {
                read.abort(runtime, now)
            };
            if let Some(read) = outcome {
                self.pending_alt_screen_reads.push(read);
            } else {
                completed.push(terminal_id);
            }
        }
        completed
    }

    fn resolve_alt_screen_terminal_id(&self, target: &str) -> Option<crate::terminal::TerminalId> {
        #[cfg(test)]
        self.alt_screen_target_resolution_count.set(
            self.alt_screen_target_resolution_count
                .get()
                .saturating_add(1),
        );
        let target = self.app.resolve_terminal_target(target).ok()?;
        self.app
            .state
            .workspaces
            .get(target.ws_idx)?
            .terminal_id(target.pane_id)
            .cloned()
    }

    fn deferred_terminal_target(
        request: &api::schema::Request,
    ) -> Option<DeferredTerminalTarget<'_>> {
        match &request.method {
            api::schema::Method::PaneSendInput(params) => {
                Some(DeferredTerminalTarget::Pane(&params.pane_id))
            }
            api::schema::Method::PaneSendKeys(params) => {
                Some(DeferredTerminalTarget::Pane(&params.pane_id))
            }
            api::schema::Method::PaneSendText(params) => {
                Some(DeferredTerminalTarget::Pane(&params.pane_id))
            }
            api::schema::Method::PaneRead(params) => {
                Some(DeferredTerminalTarget::Pane(&params.pane_id))
            }
            api::schema::Method::AgentSend(params) => {
                Some(DeferredTerminalTarget::Agent(&params.target))
            }
            api::schema::Method::AgentSendKeys(params) => {
                Some(DeferredTerminalTarget::Agent(&params.target))
            }
            api::schema::Method::AgentPrompt(params) => {
                Some(DeferredTerminalTarget::Agent(&params.target))
            }
            api::schema::Method::AgentRead(params) => {
                Some(DeferredTerminalTarget::Agent(&params.target))
            }
            api::schema::Method::AgentStart(params) => {
                Some(DeferredTerminalTarget::Pane(&params.pane_id))
            }
            _ => None,
        }
    }

    fn validate_released_alt_screen_target(
        &self,
        request: &api::schema::Request,
        expected_terminal_id: &crate::terminal::TerminalId,
    ) -> Result<(), api::schema::ErrorBody> {
        let Some(target) = Self::deferred_terminal_target(request) else {
            return Ok(());
        };
        let Some(actual_terminal_id) = self.resolve_alt_screen_terminal_id(target.raw()) else {
            return Err(target.missing_error());
        };
        if actual_terminal_id == *expected_terminal_id {
            Ok(())
        } else {
            Err(target.changed_error())
        }
    }

    #[cfg(test)]
    fn alt_screen_read_conflict(&self, request: &api::schema::Request) -> AltScreenReadConflict {
        self.alt_screen_read_conflict_with_release_context(request, None)
    }

    fn alt_screen_read_conflict_with_release_context(
        &self,
        request: &api::schema::Request,
        released_terminal_id: Option<&crate::terminal::TerminalId>,
    ) -> AltScreenReadConflict {
        let input_target = match Self::deferred_terminal_target(request) {
            Some(target)
                if matches!(
                    &request.method,
                    api::schema::Method::PaneSendInput(_)
                        | api::schema::Method::PaneSendKeys(_)
                        | api::schema::Method::PaneSendText(_)
                        | api::schema::Method::AgentSend(_)
                        | api::schema::Method::AgentSendKeys(_)
                        | api::schema::Method::AgentPrompt(_)
                        | api::schema::Method::AgentStart(_)
                ) =>
            {
                Some(target.raw())
            }
            _ => None,
        };
        if let Some(input_target) = input_target {
            let (target_terminal_id, released_before_barrier) = if let Some(released_terminal_id) =
                released_terminal_id
            {
                (released_terminal_id.clone(), true)
            } else {
                let Some(target_terminal_id) = self.resolve_alt_screen_terminal_id(input_target)
                else {
                    return AltScreenReadConflict::None;
                };
                (target_terminal_id, false)
            };
            let traversal_pending = self
                .pending_alt_screen_reads
                .iter()
                .any(|pending| pending.terminal_id == target_terminal_id);
            return if traversal_pending
                || (!released_before_barrier
                    && self
                        .deferred_alt_screen_reads
                        .terminal_is_blocked_by_handoff(&target_terminal_id))
            {
                AltScreenReadConflict::DeferTerminal(target_terminal_id)
            } else {
                AltScreenReadConflict::None
            };
        }
        if matches!(&request.method, api::schema::Method::ServerLiveHandoff(_))
            && !self.pending_alt_screen_reads.is_empty()
        {
            return AltScreenReadConflict::DeferHandoff(
                self.pending_alt_screen_reads
                    .iter()
                    .map(|pending| pending.terminal_id.clone())
                    .collect(),
            );
        }

        let (target, source, lines, format) = match &request.method {
            api::schema::Method::AgentRead(params) => (
                released_terminal_id
                    .cloned()
                    .or_else(|| self.resolve_alt_screen_terminal_id(&params.target)),
                params.source,
                params.lines,
                params.format,
            ),
            api::schema::Method::PaneRead(params) => (
                released_terminal_id
                    .cloned()
                    .or_else(|| self.resolve_alt_screen_terminal_id(&params.pane_id)),
                params.source,
                params.lines,
                params.format,
            ),
            _ => return AltScreenReadConflict::None,
        };
        let Some(target) = target else {
            return AltScreenReadConflict::None;
        };
        if released_terminal_id.is_none()
            && self
                .deferred_alt_screen_reads
                .terminal_is_blocked_by_handoff(&target)
        {
            return AltScreenReadConflict::DeferTerminal(target);
        }
        let Some(pending) = self
            .pending_alt_screen_reads
            .iter()
            .find(|pending| pending.terminal_id == target)
        else {
            return AltScreenReadConflict::None;
        };
        if format == api::schema::ReadFormat::Text {
            AltScreenReadConflict::Frozen(pending.frozen_snapshot(source, lines))
        } else {
            AltScreenReadConflict::DeferTerminal(target)
        }
    }

    fn release_deferred_alt_screen_terminals(
        &mut self,
        terminal_ids: impl IntoIterator<Item = crate::terminal::TerminalId>,
    ) -> bool {
        self.release_deferred_alt_screen_terminals_with(
            terminal_ids,
            |server, released_terminal_id, message| {
                if let Some(released_terminal_id) = released_terminal_id {
                    server.handle_api_request_with_shutdown_check_inner_with_release_context(
                        message,
                        false,
                        Some(released_terminal_id),
                    )
                } else {
                    server.handle_api_request_with_shutdown_check(message)
                }
            },
        )
    }

    fn release_deferred_alt_screen_terminals_with(
        &mut self,
        terminal_ids: impl IntoIterator<Item = crate::terminal::TerminalId>,
        mut dispatch: impl FnMut(
            &mut Self,
            Option<&crate::terminal::TerminalId>,
            api::ApiRequestMessage,
        ) -> bool,
    ) -> bool {
        let mut pending_terminals = VecDeque::new();
        let mut scheduled_terminals = HashSet::new();
        for terminal_id in terminal_ids {
            if scheduled_terminals.insert(terminal_id.clone()) {
                pending_terminals.push_back(terminal_id);
            }
        }
        let mut changed = false;

        loop {
            while let Some(terminal_id) = pending_terminals.pop_front() {
                scheduled_terminals.remove(&terminal_id);
                let Some(mut queue) = self
                    .deferred_alt_screen_reads
                    .take_terminal_queue(&terminal_id)
                else {
                    continue;
                };
                let mut retained = VecDeque::new();
                while let Some(item) = queue.pop_front() {
                    match item {
                        DeferredAltScreenItem::Request(message) => {
                            if self
                                .pending_alt_screen_reads
                                .iter()
                                .any(|pending| pending.terminal_id == terminal_id)
                            {
                                retained.push_back(DeferredAltScreenItem::Request(message));
                                retained.extend(queue);
                                break;
                            }
                            changed |= dispatch(self, Some(&terminal_id), *message);
                            if self.shutting_down {
                                return changed;
                            }
                            if self
                                .pending_alt_screen_reads
                                .iter()
                                .any(|pending| pending.terminal_id == terminal_id)
                            {
                                retained.extend(queue);
                                break;
                            }
                        }
                        DeferredAltScreenItem::HandoffBarrier(handoff_id) => {
                            self.deferred_alt_screen_reads
                                .mark_handoff_barrier_reached(handoff_id, &terminal_id);
                            retained.extend(queue);
                            break;
                        }
                    }
                }
                self.deferred_alt_screen_reads
                    .restore_terminal_queue(terminal_id, retained);
            }

            let Some(handoff) = self.deferred_alt_screen_reads.take_ready_handoff() else {
                break;
            };
            let affected_terminals = handoff.terminals;
            changed |= dispatch(self, None, handoff.message);
            if self.shutting_down {
                return changed;
            }
            for terminal_id in affected_terminals {
                let still_pending = self
                    .pending_alt_screen_reads
                    .iter()
                    .any(|pending| pending.terminal_id == terminal_id);
                if !still_pending && scheduled_terminals.insert(terminal_id.clone()) {
                    pending_terminals.push_back(terminal_id);
                }
            }
        }
        changed
    }

    /// Drains API requests with shutdown awareness.
    ///
    /// During shutdown, remaining requests get a `server_unavailable` error.
    fn drain_api_requests_with_shutdown_check(&mut self) -> bool {
        let mut changed = false;
        while !self.should_quit.load(Ordering::Acquire) {
            let Ok(msg) = self.app.api_rx.try_recv() else {
                break;
            };
            changed |= self.handle_api_request_with_shutdown_check(msg);
        }
        changed
    }

    fn drain_api_requests_with_render_impact(&mut self) -> RenderImpact {
        let mut impact = if self.app.sync_pane_graphics_streams() {
            RenderImpact::Full
        } else {
            RenderImpact::None
        };
        while !self.should_quit.load(Ordering::Acquire) {
            let Ok(msg) = self.app.api_rx.try_recv() else {
                break;
            };
            impact.merge(self.handle_api_request_with_render_impact(msg));
        }
        impact
    }

    fn reject_queued_api_requests_for_shutdown(&mut self) {
        for _ in 0..self.app.api_rx.len() {
            let Ok(msg) = self.app.api_rx.try_recv() else {
                break;
            };
            self.handle_api_request_with_shutdown_check(msg);
        }
    }

    fn reject_deferred_alt_screen_requests_for_shutdown(&mut self) {
        for msg in self.deferred_alt_screen_reads.drain_messages() {
            respond_server_unavailable(msg);
        }
    }

    /// Handles a single API request with shutdown awareness.
    ///
    /// Also forwards any toast/sound notifications that result from the API
    /// request to connected clients. API methods like `pane.report_agent`
    /// trigger internal events that may set toast state or would normally
    /// play sounds — in headless mode we forward these to clients instead.
    fn handle_api_request_with_shutdown_check(&mut self, msg: api::ApiRequestMessage) -> bool {
        let before = self.app.sync_pane_graphics_streams();
        let changed = self.handle_api_request_with_shutdown_check_inner(msg, false);
        before | changed | self.app.sync_pane_graphics_streams()
    }

    fn handle_api_request_with_render_impact(
        &mut self,
        msg: api::ApiRequestMessage,
    ) -> RenderImpact {
        if matches!(
            &msg.request.method,
            api::schema::Method::PaneGraphicsStreamSet(_)
                | api::schema::Method::PaneGraphicsStreamDirect(_)
        ) {
            self.handle_pane_graphics_stream_frame(msg)
        } else if self.handle_api_request_with_shutdown_check(msg) {
            RenderImpact::Full
        } else {
            RenderImpact::None
        }
    }

    fn handle_api_request_with_shutdown_check_inner(
        &mut self,
        msg: api::ApiRequestMessage,
        skip_default_workspace_for_request: bool,
    ) -> bool {
        self.handle_api_request_with_shutdown_check_inner_with_release_context(
            msg,
            skip_default_workspace_for_request,
            None,
        )
    }

    fn handle_api_request_with_shutdown_check_inner_with_release_context(
        &mut self,
        msg: api::ApiRequestMessage,
        skip_default_workspace_for_request: bool,
        released_terminal_id: Option<&crate::terminal::TerminalId>,
    ) -> bool {
        if !msg.claim_mach_admission() {
            let _ = msg
                .respond_to
                .send(crate::api::authority::handoff_not_submitted(
                    &msg.request.id,
                ));
            return false;
        }
        // Socket-side stop preflights do not cover an item already dequeued by
        // this loop, so the shared atomic is part of this final admission.
        if self.shutting_down || self.should_quit.load(Ordering::Acquire) {
            respond_server_unavailable(msg);
            return false;
        }

        let frozen_alt_screen_read = match self
            .alt_screen_read_conflict_with_release_context(&msg.request, released_terminal_id)
        {
            AltScreenReadConflict::None => None,
            AltScreenReadConflict::Frozen(snapshot) => Some(snapshot),
            AltScreenReadConflict::DeferTerminal(terminal_id) => {
                self.deferred_alt_screen_reads
                    .defer_request(terminal_id, msg);
                return false;
            }
            AltScreenReadConflict::DeferHandoff(terminal_ids) => {
                self.deferred_alt_screen_reads
                    .defer_handoff(terminal_ids, msg);
                return false;
            }
        };

        let metadata_expired = self.app.expire_due_metadata(Instant::now());

        if let api::schema::Method::ServerLiveHandoff(params) = &msg.request.method {
            let handoff_result = self.perform_live_handoff(params.clone());
            let handoff_succeeded = handoff_result.is_ok();
            let response = match handoff_result {
                Ok(()) => serde_json::to_string(&api::schema::SuccessResponse {
                    id: msg.request.id,
                    result: api::schema::ResponseResult::Ok {},
                }),
                Err(err) => serde_json::to_string(&api::schema::ErrorResponse {
                    id: msg.request.id,
                    error: api::schema::ErrorBody {
                        code: "handoff_failed".into(),
                        message: err.to_string(),
                    },
                }),
            }
            .unwrap_or_else(|_| "{}".to_string());
            let _ = msg.respond_to.send(response);
            if handoff_succeeded {
                wait_for_live_handoff_response_write(msg.response_write_complete);
                self.finish_live_handoff_shutdown();
            }
            return true;
        }

        if let api::schema::Method::NotificationShow(params) = &msg.request.method {
            let response =
                self.handle_notification_show_api(msg.request.id.clone(), params.clone());
            let _ = msg.respond_to.send(response);
            return true;
        }

        match &msg.request.method {
            api::schema::Method::ClientWindowTitleSet(params) => {
                let response = self.handle_client_window_title_api(
                    msg.request.id.clone(),
                    Some(params.title.clone()),
                );
                let _ = msg.respond_to.send(response);
                return true;
            }
            api::schema::Method::ClientWindowTitleClear(_) => {
                let response = self.handle_client_window_title_api(msg.request.id.clone(), None);
                let _ = msg.respond_to.send(response);
                return true;
            }
            _ => {}
        }

        let pane_graphics_revision_before = matches!(
            &msg.request.method,
            api::schema::Method::PaneGraphicsSet(_)
                | api::schema::Method::PaneGraphicsClear(_)
                | api::schema::Method::PaneGraphicsStreamOpen(_)
                | api::schema::Method::PaneGraphicsStreamClose(_)
        )
        .then_some(self.app.pane_graphics.revision());
        let mut changed = metadata_expired
            | (pane_graphics_revision_before.is_none() && api::request_changes_ui(&msg.request));
        let skip_default_workspace = skip_default_workspace_for_request
            || matches!(
                &msg.request.method,
                api::schema::Method::ServerStop(_) | api::schema::Method::ServerLiveHandoff(_)
            );
        changed |= self.drain_all_internal_events_with_forwarding();

        // Capture toast and effective pane states before the API call so we can
        // forward resulting client-local notifications. API requests like
        // pane.report_agent trigger handle_internal_event internally, which
        // bypasses drain_internal_events_with_forwarding. Headless mode disables
        // local sound playback, so sound notifications need to be forwarded here.
        let toast_before = self.app.state.toast.clone();
        let pane_states_before: Vec<(
            usize,
            crate::layout::PaneId,
            crate::detect::AgentState,
            Option<String>,
        )> = {
            let terminals = &self.app.state.terminals;
            self.app
                .state
                .workspaces
                .iter()
                .enumerate()
                .flat_map(|(ws_idx, ws)| {
                    ws.tabs.iter().flat_map(move |tab| {
                        tab.panes.iter().filter_map(move |(&pane_id, pane)| {
                            terminals.get(&pane.attached_terminal_id).map(|terminal| {
                                (
                                    ws_idx,
                                    pane_id,
                                    terminal.state,
                                    terminal.effective_agent_label().map(str::to_string),
                                )
                            })
                        })
                    })
                })
                .collect()
        };

        self.sync_foreground_client_state();
        if let Some(expected_terminal_id) = released_terminal_id {
            if let Err(error) =
                self.validate_released_alt_screen_target(&msg.request, expected_terminal_id)
            {
                respond_api_error(msg, error);
                return changed;
            }
        }
        if let Some(error) = self.agent_read_not_idle_error(&msg.request) {
            let response = serde_json::to_string(&api::schema::ErrorResponse {
                id: msg.request.id.clone(),
                error,
            })
            .unwrap_or_else(|_| "{}".to_owned());
            let _ = msg.respond_to.send(response);
            return changed;
        }
        let alt_screen_read_spec = self.alt_screen_read_spec(&msg.request);
        // Worktree create/remove respond asynchronously through the deferral path;
        // skip the synchronous response + post-call notification forwarding below.
        // (upstream 46a2b25)
        if matches!(
            &msg.request.method,
            api::schema::Method::WorktreeCreate(_)
                | api::schema::Method::WorktreeRemove(_)
                | api::schema::Method::WorktreeList(_)
                | api::schema::Method::WorktreeOpen(_)
        ) {
            let deferred_changed = self
                .app
                .handle_deferred_worktree_api_request(msg.request, msg.respond_to);
            return changed | deferred_changed;
        }
        let mut response = if matches!(
            &msg.request.method,
            api::schema::Method::ServerReloadConfig(_)
        ) {
            let report = self.reload_server_config(true);
            serde_json::to_string(&api::schema::SuccessResponse {
                id: msg.request.id.clone(),
                result: api::schema::ResponseResult::ConfigReload {
                    status: report.status,
                    diagnostics: report.diagnostics,
                },
            })
            .unwrap_or_else(|err| {
                serde_json::to_string(&api::schema::ErrorResponse {
                    id: String::new(),
                    error: api::schema::ErrorBody {
                        code: "serialization_error".into(),
                        message: err.to_string(),
                    },
                })
                .unwrap_or_else(|_| "{}".to_string())
            })
        } else {
            #[cfg(test)]
            self.last_app_api_caller.set(Some(msg.caller));
            self.app
                .handle_api_request_after_internal_events_drained_from_socket(
                    msg.request,
                    msg.caller,
                )
        };
        if let Some(snapshot) = frozen_alt_screen_read {
            if let Ok(mut success) = serde_json::from_str::<api::schema::SuccessResponse>(&response)
            {
                if let api::schema::ResponseResult::PaneRead { read } = &mut success.result {
                    read.text = snapshot.text;
                    read.truncated = snapshot.truncated;
                    if let Ok(serialized) = serde_json::to_string(&success) {
                        response = serialized;
                    }
                }
            }
        }
        if let Some(spec) = alt_screen_read_spec {
            if let Ok(success) = serde_json::from_str::<api::schema::SuccessResponse>(&response) {
                if let api::schema::ResponseResult::PaneRead { read } = success.result {
                    let Some(runtime) = self.app.terminal_runtimes.get(&spec.terminal_id) else {
                        let _ = msg.respond_to.send(response);
                        return changed;
                    };
                    let pending = crate::server::alt_screen_read::PendingAltScreenRead::start(
                        spec.terminal_id,
                        runtime.begin_screen_detection_pause(),
                        success.id,
                        msg.respond_to,
                        response,
                        read,
                        spec.lines,
                        spec.unwrap,
                        spec.initial,
                        spec.content_seq,
                        Instant::now(),
                    );
                    self.pending_alt_screen_reads.push(pending);
                    return changed;
                }
            }
        }
        let _ = msg.respond_to.send(response);

        if let Some(revision_before) = pane_graphics_revision_before {
            changed |= revision_before != self.app.pane_graphics.revision();
        }

        // Forward new toast state only when a client-local delivery mode is selected.
        // Zynk delivery renders the toast in-frame and must not ask clients to
        // show a terminal or system notification.
        let toast_after = self.app.state.toast.clone();
        let forwarded_toast_from_state = if should_forward_toast_to_clients(
            self.app.state.toast_config.delivery,
        ) && toast_after.is_some()
            && toast_after != toast_before
        {
            if let Some(toast) = &toast_after {
                debug!(title = %toast.title, body = %toast.context, "forwarding toast notification from API request");
                self.send_notify_to_foreground_client(
                    toast_notify_kind(self.app.state.toast_config.delivery)
                        .expect("toast forwarding requires a client notification kind"),
                    &toast.title,
                    non_empty_body(&toast.context),
                );
                true
            } else {
                false
            }
        } else {
            false
        };

        // Forward notifications for effective pane state changes that occurred
        // during the API request. Hook authority is already folded into
        // pane.state, so raw hook transitions must not produce separate sounds.
        for (ws_idx, pane_id, prev_state, prev_agent_label) in &pane_states_before {
            let pane_after = self
                .app
                .state
                .workspaces
                .get(*ws_idx)
                .and_then(|ws| ws.tabs.iter().find_map(|tab| tab.panes.get(pane_id)));

            let Some(pane_after) = pane_after else {
                continue;
            };

            let Some(terminal_after) = self
                .app
                .state
                .terminals
                .get(&pane_after.attached_terminal_id)
            else {
                continue;
            };

            let new_state = terminal_after.state;
            if new_state == *prev_state {
                continue;
            }

            let is_active_tab = self.app.state.pane_is_in_active_tab(*ws_idx, *pane_id);
            let suppress_active_tab_notifications =
                self.active_tab_suppresses_notifications(is_active_tab);

            let agent = terminal_after.effective_known_agent();
            let agent_label = terminal_after.effective_agent_label().map(str::to_string);
            let completed_work = terminal_after.current_completion_seq().is_some();

            debug!(
                ws_idx,
                pane_id = pane_id.raw(),
                prev_state = ?prev_state,
                new_state = ?new_state,
                agent = ?agent,
                "pane effective state changed during API request, checking notification"
            );

            if !forwarded_toast_from_state
                && self.app.state.toast_config.delay_seconds == 0
                && should_forward_toast_to_clients(self.app.state.toast_config.delivery)
            {
                if let Some(kind) =
                    crate::app::actions::notification_toast_for_state_change_with_agent_labels(
                        suppress_active_tab_notifications,
                        *prev_state,
                        new_state,
                        prev_agent_label.as_deref(),
                        agent_label.as_deref(),
                        completed_work,
                    )
                {
                    if let Some(agent_label) = self
                        .app
                        .state
                        .terminals
                        .get(&pane_after.attached_terminal_id)
                        .and_then(|terminal| terminal.effective_agent_label())
                    {
                        let event_text = match kind {
                            crate::app::state::ToastKind::NeedsAttention => "needs attention",
                            crate::app::state::ToastKind::Finished => "finished",
                            crate::app::state::ToastKind::UpdateInstalled => "updated",
                        };
                        let workspace_label = self.app.state.workspaces[*ws_idx].display_name_from(
                            &self.app.state.terminals,
                            &self.app.terminal_runtimes,
                        );
                        let context = crate::app::actions::notification_context(
                            &self.app.state.workspaces[*ws_idx],
                            &workspace_label,
                            *ws_idx,
                            *pane_id,
                        );
                        self.send_notify_to_foreground_client(
                            toast_notify_kind(self.app.state.toast_config.delivery)
                                .expect("toast forwarding requires a client notification kind"),
                            format!("{agent_label} {event_text}"),
                            non_empty_body(&context),
                        );
                    }
                }
            }

            // Forward sound notification when server-side sound policy allows it.
            // Clients still decide locally whether they can execute the side effect.
            if self.app.state.toast_config.delay_seconds == 0 && self.app.state.sound.allows(agent)
            {
                if let Some(sound) =
                    crate::app::actions::notification_sound_for_state_change_with_agent_labels(
                        suppress_active_tab_notifications,
                        *prev_state,
                        new_state,
                        prev_agent_label.as_deref(),
                        agent_label.as_deref(),
                        completed_work,
                    )
                {
                    debug!(sound = ?sound, "forwarding sound notification from API request");
                    self.send_notify_to_foreground_client(
                        protocol::NotifyKind::Sound,
                        sound_notify_message(sound),
                        None,
                    );
                }
            }
        }

        if !skip_default_workspace && latest_app_client(&self.clients).is_some() {
            changed |= self.app.ensure_default_workspace();
        }

        changed
    }

    fn focused_pane_graphics_demand(&self) -> bool {
        self.app
            .state
            .active
            .and_then(|ws_idx| self.app.state.workspaces.get(ws_idx))
            .and_then(crate::workspace::Workspace::focused_pane_id)
            .is_some_and(|pane_id| self.app.pane_graphics.active_for_pane(pane_id))
    }

    fn stream_host_mouse_capture_mode(&mut self) {
        let enabled = self
            .app
            .state
            .should_capture_host_mouse_from(&self.app.terminal_runtimes);
        let pixel_mouse_requested = self
            .clients
            .values()
            .any(|client| client.is_full_app_client() && client.pixel_mouse);
        let sgr_pixels = pixel_mouse_requested
            && self.focused_pane_graphics_demand()
            && self
                .app
                .state
                .active
                .and_then(|ws_idx| {
                    self.app
                        .state
                        .workspaces
                        .get(ws_idx)
                        .and_then(crate::workspace::Workspace::focused_pane_id)
                        .and_then(|pane_id| {
                            self.app.state.runtime_for_pane_in_workspace(
                                &self.app.terminal_runtimes,
                                ws_idx,
                                pane_id,
                            )
                        })
                })
                .is_some_and(crate::terminal::TerminalRuntime::sgr_pixel_mouse_enabled);

        let mut broken_clients: Vec<u64> = Vec::new();
        for (&client_id, client) in &mut self.clients {
            if !client.is_full_app_client() {
                continue;
            }
            let client_sgr_pixels = sgr_pixels && client.pixel_mouse;
            if client.host_mouse_capture_active == Some(enabled)
                && client.host_sgr_pixels_active == Some(client_sgr_pixels)
            {
                continue;
            }
            let Some(writer) = &client.writer else {
                continue;
            };
            let serialized = match Self::frame_server_message(&ServerMessage::MouseCapture {
                enabled,
                sgr_pixels: client_sgr_pixels,
            }) {
                Ok(framed) => framed,
                Err(err) => {
                    warn!(err = %err, "failed to serialize mouse capture mode for client");
                    continue;
                }
            };
            if writer.control.send(serialized).is_err() {
                debug!(
                    client_id,
                    "client writer channel closed during mouse capture update"
                );
                broken_clients.push(client_id);
                continue;
            }
            client.host_mouse_capture_active = Some(enabled);
            client.host_sgr_pixels_active = Some(client_sgr_pixels);
        }

        for client_id in broken_clients {
            self.remove_client_and_resize_if_needed(client_id);
        }
    }

    fn stream_host_keyboard_enhancement_flags(&mut self) {
        let enabled = self.app.host_keyboard_report_all_requested();
        let serialized =
            match Self::frame_server_message(&ServerMessage::KittyKeyboardReportAll { enabled }) {
                Ok(framed) => framed,
                Err(err) => {
                    warn!(err = %err, "failed to serialize keyboard enhancement flags for clients");
                    return;
                }
            };

        let mut broken_clients = Vec::new();
        for (&client_id, client) in &mut self.clients {
            if !client.is_full_app_client()
                || client.host_keyboard_report_all_active == Some(enabled)
            {
                continue;
            }
            let Some(writer) = &client.writer else {
                continue;
            };
            if writer.control.send(serialized.clone()).is_err() {
                debug!(
                    client_id,
                    "client writer channel closed during keyboard enhancement update"
                );
                broken_clients.push(client_id);
                continue;
            }
            client.host_keyboard_report_all_active = Some(enabled);
        }

        for client_id in broken_clients {
            self.remove_client_and_resize_if_needed(client_id);
        }
    }

    fn has_pending_presentation_work(&self, needs_full_render: bool) -> bool {
        needs_full_render || self.app.render_dirty.has_immediate_work()
    }

    fn has_pending_presentation_work_with_graphics(
        &self,
        needs_full_render: bool,
        needs_graphics_render: bool,
    ) -> bool {
        needs_graphics_render || self.has_pending_presentation_work(needs_full_render)
    }

    fn sync_immediate_pty_sources(&self) {
        let (has_app_target, direct_terminal_targets) = self.pty_render_targets();
        let mut pane_ids = if has_app_target {
            self.app.state.app_surface_pane_ids()
        } else {
            HashSet::new()
        };
        if !direct_terminal_targets.is_empty() {
            if let Some(popup) = &self.app.state.popup_pane {
                if direct_terminal_targets.contains(popup.terminal_id.as_str()) {
                    pane_ids.insert(popup.pane_id);
                }
            }
            for workspace in &self.app.state.workspaces {
                for tab in &workspace.tabs {
                    pane_ids.extend(tab.panes.iter().filter_map(|(&pane_id, pane)| {
                        direct_terminal_targets
                            .contains(pane.attached_terminal_id.as_str())
                            .then_some(pane_id)
                    }));
                }
            }
        }
        self.app.render_dirty.set_immediate_pty_sources(pane_ids);
    }

    fn pty_render_targets(&self) -> (bool, HashSet<&str>) {
        let mut has_app_target = false;
        let mut direct_terminal_targets = HashSet::new();
        for client in self
            .clients
            .values()
            .filter(|client| client.writer.is_some())
        {
            match &client.mode {
                ClientConnectionMode::App if client.is_full_app_client() => {
                    has_app_target = true;
                }
                ClientConnectionMode::TerminalAttach { terminal_id }
                | ClientConnectionMode::TerminalObserve { terminal_id } => {
                    direct_terminal_targets.insert(terminal_id.as_str());
                }
                ClientConnectionMode::App | ClientConnectionMode::TerminalPending => {}
            }
        }
        (has_app_target, direct_terminal_targets)
    }

    fn pty_source_visible_to_render_targets(
        &self,
        pane_id: crate::layout::PaneId,
        has_app_target: bool,
        direct_terminal_targets: &HashSet<&str>,
    ) -> bool {
        let terminal_id = self.terminal_id_for_pane(pane_id);
        (has_app_target && (terminal_id.is_none() || self.app_surface_contains_pane(pane_id)))
            || terminal_id.is_none_or(|source| direct_terminal_targets.contains(source.as_str()))
    }

    fn pty_sources_visible_to_any_render_target(
        &self,
        sources: &HashSet<crate::layout::PaneId>,
    ) -> bool {
        let (has_app_target, direct_terminal_targets) = self.pty_render_targets();
        if !has_app_target && direct_terminal_targets.is_empty() {
            return false;
        }

        sources.iter().copied().any(|pane_id| {
            self.pty_source_visible_to_render_targets(
                pane_id,
                has_app_target,
                &direct_terminal_targets,
            )
        })
    }

    fn terminal_id_for_pane(
        &self,
        pane_id: crate::layout::PaneId,
    ) -> Option<&crate::terminal::TerminalId> {
        if let Some(popup) = &self.app.state.popup_pane {
            if popup.pane_id == pane_id {
                return Some(&popup.terminal_id);
            }
        }
        self.app
            .find_pane(pane_id)
            .map(|(_, pane)| &pane.attached_terminal_id)
    }

    fn app_surface_contains_pane(&self, pane_id: crate::layout::PaneId) -> bool {
        if self
            .app
            .state
            .popup_pane
            .as_ref()
            .is_some_and(|popup| popup.pane_id == pane_id)
        {
            return true;
        }
        let Some(workspace) = self
            .app
            .state
            .active
            .and_then(|ws_idx| self.app.state.workspaces.get(ws_idx))
        else {
            return false;
        };
        let Some(tab) = workspace.active_tab() else {
            return false;
        };
        if !tab.panes.contains_key(&pane_id) {
            return false;
        }
        !tab.zoomed || tab.layout.focused() == pane_id
    }

    fn render_retained_animation_update_and_stream(&mut self) -> bool {
        crate::render_prof::event("retained_animation.attempt");
        if self.app.full_redraw_pending
            || self.app.state.config_diagnostic.is_some()
            || !self.app.state.working_animation
            || self.app.rendered_animation_demand.is_empty()
            || !matches!(
                self.app.state.mode,
                app::Mode::Terminal | app::Mode::Navigate | app::Mode::Navigator
            )
        {
            crate::render_prof::event("retained_animation_fallback.unsafe_app_state");
            return false;
        }

        let tick = self.app.state.spinner_tick;
        if let Err(failure) = self.retained_animation_preflight(tick) {
            let event = match failure {
                RetainedAnimationPreflightFailure::ClientState => {
                    "retained_animation_fallback.client_state"
                }
                RetainedAnimationPreflightFailure::NoLastFrame => {
                    "retained_animation_fallback.no_last_frame"
                }
                RetainedAnimationPreflightFailure::FrameSizeMismatch => {
                    "retained_animation_fallback.frame_size_mismatch"
                }
                RetainedAnimationPreflightFailure::InvalidCell => {
                    "retained_animation_fallback.invalid_cell"
                }
                RetainedAnimationPreflightFailure::NoAppTarget => {
                    "retained_animation_fallback.no_app_target"
                }
            };
            crate::render_prof::event(event);
            return false;
        }

        let mut broken_clients = std::mem::take(&mut self.retained_animation_broken_clients);
        broken_clients.clear();
        let mut sent_all = true;
        for (&client_id, client) in &mut self.clients {
            if !client.is_full_app_client()
                || client.writer.is_none()
                || client.working_animation_cells.is_empty()
            {
                continue;
            }
            let Some(mut frame) = client.render_state.last_frame().cloned() else {
                sent_all = false;
                continue;
            };
            frame.graphics.clear();
            if !crate::server::render_stream::apply_working_animation_cells(
                &mut frame,
                &client.working_animation_cells,
                tick,
            ) {
                sent_all = false;
                continue;
            }
            sent_all &= Self::send_retained_frame_to_connection(
                client_id,
                client,
                frame,
                &mut broken_clients,
            );
        }
        for client_id in broken_clients.drain(..) {
            self.remove_client_and_resize_if_needed(client_id);
        }
        self.retained_animation_broken_clients = broken_clients;
        if sent_all {
            crate::render_prof::event("retained_animation.success");
        } else {
            crate::render_prof::event("retained_animation_fallback.send_failed");
        }
        sent_all
    }

    fn retained_animation_preflight(
        &self,
        tick: u32,
    ) -> Result<(), RetainedAnimationPreflightFailure> {
        let mut has_app_target = false;
        for client in self.clients.values() {
            if !client.is_full_app_client() || client.writer.is_none() {
                continue;
            }
            has_app_target = true;
            if client.deferred_render() != DeferredRender::None
                || client.graphics_surface_reset_pending
                || !client.working_animation_cache_valid
                || !client.render_state.retained_update_ready()
            {
                return Err(RetainedAnimationPreflightFailure::ClientState);
            }
            let Some(frame) = client.render_state.last_frame() else {
                return Err(RetainedAnimationPreflightFailure::NoLastFrame);
            };
            if (frame.width, frame.height) != client.terminal_size {
                return Err(RetainedAnimationPreflightFailure::FrameSizeMismatch);
            }
            for target in &client.working_animation_cells {
                if frame
                    .cells
                    .get(target.index)
                    .is_none_or(|cell| !target.can_apply(cell, tick))
                {
                    return Err(RetainedAnimationPreflightFailure::InvalidCell);
                }
            }
        }
        if !has_app_target {
            return Err(RetainedAnimationPreflightFailure::NoAppTarget);
        }
        Ok(())
    }

    fn render_retained_pty_update_and_stream(&mut self) -> bool {
        self.render_retained_pty_update_and_stream_with_animation(false)
    }

    fn render_retained_pty_animation_update_and_stream(&mut self) -> bool {
        self.render_retained_pty_update_and_stream_with_animation(true)
    }

    fn render_retained_pty_update_and_stream_with_animation(
        &mut self,
        include_animation: bool,
    ) -> bool {
        crate::render_prof::event("retained.attempt");
        let retained_started = crate::render_prof::timer();
        macro_rules! retained_fallback {
            ($reason:literal) => {{
                crate::render_prof::event(concat!("retained_fallback.", $reason));
                crate::render_prof::duration_since("retained.total", retained_started);
                return false;
            }};
        }
        macro_rules! retained_success {
            ($reason:literal) => {{
                crate::render_prof::event("retained.success");
                crate::render_prof::event(concat!("retained_success.", $reason));
                crate::render_prof::duration_since("retained.total", retained_started);
                return true;
            }};
        }

        if !self.retained_pty_update_allowed_by_app_state() {
            retained_fallback!("unsafe_app_state");
        }

        let render_targets = render_targets(&self.clients, self.foreground_client_id);
        let [(client_id, (cols, rows), cell_size, _is_foreground, mode)] =
            render_targets.as_slice()
        else {
            retained_fallback!("multiple_or_no_target");
        };
        if !matches!(mode, ClientConnectionMode::App) {
            retained_fallback!("not_app_client");
        }
        let Some(client) = self.clients.get(client_id) else {
            retained_fallback!("client_missing");
        };
        if client.deferred_render() != DeferredRender::None {
            retained_fallback!("render_pending");
        }
        if self.app.state.kitty_graphics_enabled && !client.graphics_cache.is_empty() {
            retained_fallback!("graphics_cache_active");
        }
        if client.graphics_surface_reset_pending {
            retained_fallback!("graphics_surface_reset");
        }
        if self.app.state.kitty_graphics_enabled
            && cell_size.is_known()
            && crate::kitty_graphics::has_visible_pane_graphics(
                &self.app.state,
                &self.app.pane_graphics,
                &self.app.terminal_runtimes,
                self.app.state.view.tab_surface(),
                *cell_size,
            )
        {
            retained_fallback!("visible_kitty_graphics");
        }
        if include_animation
            && self
                .retained_animation_preflight(self.app.state.spinner_tick)
                .is_err()
        {
            retained_fallback!("animation_preflight");
        }
        let Some(mut frame) = client.render_state.last_frame().cloned() else {
            retained_fallback!("no_last_frame");
        };
        if frame.width != *cols || frame.height != *rows {
            retained_fallback!("frame_size_mismatch");
        }
        frame.graphics.clear();

        let Some(ws_idx) = self.app.state.active else {
            retained_fallback!("no_active_workspace");
        };
        let pane_infos = self.app.state.view.pane_infos.clone();
        if pane_infos.is_empty() {
            retained_fallback!("no_pane_info");
        }

        let mut touched = false;
        for info in pane_infos {
            if !rect_fits_frame(info.inner_rect, &frame) {
                retained_fallback!("pane_rect_outside_frame");
            }
            let Some(runtime) = self.app.state.runtime_for_pane_in_workspace(
                &self.app.terminal_runtimes,
                ws_idx,
                info.id,
            ) else {
                retained_fallback!("missing_runtime");
            };
            match runtime.collect_dirty_patch(info.inner_rect.width, info.inner_rect.height) {
                crate::pane::TerminalDirtyPatchOutcome::Clean => {
                    crate::render_prof::event("retained.pane_clean");
                }
                crate::pane::TerminalDirtyPatchOutcome::Fallback => {
                    retained_fallback!("dirty_patch_fallback");
                }
                crate::pane::TerminalDirtyPatchOutcome::Patch(patch) => {
                    crate::render_prof::event("retained.pane_patch");
                    crate::render_prof::counter("retained.patch_rows", patch.rows.len() as u64);
                    if dirty_patch_intersects_hyperlinks(&frame, info.inner_rect, &patch) {
                        retained_fallback!("hyperlink_intersection");
                    }
                    if !apply_terminal_dirty_patch(&mut frame, info.inner_rect, patch) {
                        retained_fallback!("patch_apply_failed");
                    }
                    touched = true;
                }
            }
        }

        let previous_cursor = frame.cursor.clone();
        frame.cursor = crate::server::render_stream::focused_terminal_cursor(
            &self.app.state,
            &self.app.terminal_runtimes,
        );
        let cursor_changed = frame.cursor != previous_cursor;

        if include_animation {
            let animation_cells = &self.clients[client_id].working_animation_cells;
            if !crate::server::render_stream::apply_working_animation_cells(
                &mut frame,
                animation_cells,
                self.app.state.spinner_tick,
            ) {
                retained_fallback!("animation_patch");
            }
            touched |= !animation_cells.is_empty();
        }

        if !touched && !cursor_changed {
            retained_success!("clean_no_cursor_change");
        }

        let mut broken_clients = Vec::new();
        let sent = self.send_retained_frame_to_client(*client_id, frame, &mut broken_clients);
        for broken_client in broken_clients {
            self.remove_client_and_resize_if_needed(broken_client);
        }
        if sent {
            retained_success!("sent");
        }
        retained_fallback!("send_failed");
    }

    fn retained_pty_update_allowed_by_app_state(&self) -> bool {
        self.app.state.mode == app::Mode::Terminal
            && self.app.state.popup_pane.is_none()
            && self.app.state.selection.is_none()
            && self.app.state.copy_mode.is_none()
            && self.app.state.context_menu.is_none()
            && self.app.state.toast.is_none()
            && self.app.state.copy_feedback.is_none()
            && self.app.state.config_diagnostic.is_none()
            && !self.app.full_redraw_pending
    }

    fn send_retained_frame_to_client(
        &mut self,
        client_id: u64,
        frame: FrameData,
        broken_clients: &mut Vec<u64>,
    ) -> bool {
        let Some(client) = self.clients.get_mut(&client_id) else {
            crate::render_prof::event("retained_send_fallback.client_missing");
            return false;
        };
        Self::send_retained_frame_to_connection(client_id, client, frame, broken_clients)
    }

    fn send_retained_frame_to_connection(
        client_id: u64,
        client: &mut ClientConnection,
        frame: FrameData,
        broken_clients: &mut Vec<u64>,
    ) -> bool {
        let Some(writer) = client.writer.as_ref().cloned() else {
            crate::render_prof::event("retained_send_fallback.writer_missing");
            return false;
        };
        let prepare_started = crate::render_prof::timer();
        let Some(prepared) = client.render_state.prepare_frame(frame) else {
            client.clear_deferred_render();
            crate::render_prof::event("retained_send.skip_identical");
            crate::render_prof::duration_since("retained_send.prepare_frame", prepare_started);
            return true;
        };
        crate::render_prof::duration_since("retained_send.prepare_frame", prepare_started);
        let serialize_started = crate::render_prof::timer();
        let serialized = match Self::frame_server_message(prepared.message()) {
            Ok(framed) => {
                crate::render_prof::duration_since("retained_send.serialize", serialize_started);
                framed
            }
            Err(protocol::FramingError::Oversized { claimed, max }) => {
                warn!(
                    client_id,
                    claimed, max, "skipping oversized retained frame for client"
                );
                crate::render_prof::event("retained_send_fallback.serialize_oversized");
                crate::render_prof::duration_since("retained_send.serialize", serialize_started);
                return false;
            }
            Err(err) => {
                warn!(client_id, err = %err, "failed to serialize retained frame for client");
                broken_clients.push(client_id);
                crate::render_prof::event("retained_send_fallback.serialize_error");
                crate::render_prof::duration_since("retained_send.serialize", serialize_started);
                return false;
            }
        };
        crate::render_prof::counter("retained_send.bytes", serialized.len() as u64);

        let send_started = crate::render_prof::timer();
        match writer.render.try_send(serialized) {
            Ok(()) => {
                client.clear_deferred_render();
                client.render_state.commit_sent_frame(prepared);
                crate::render_prof::event("retained_send.sent");
                crate::render_prof::duration_since("retained_send.try_send", send_started);
                true
            }
            Err(std::sync::mpsc::TrySendError::Full(_)) => {
                client.defer_full_render();
                crate::render_prof::event("retained_send_fallback.queue_full");
                crate::render_prof::duration_since("retained_send.try_send", send_started);
                debug!(
                    client_id,
                    "render queue full, deferring latest retained frame"
                );
                false
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                debug!(client_id, "client writer channel closed, marking as broken");
                broken_clients.push(client_id);
                crate::render_prof::event("retained_send_fallback.writer_disconnected");
                crate::render_prof::duration_since("retained_send.try_send", send_started);
                false
            }
        }
    }

    /// Renders the current state to client-sized virtual buffers and streams
    /// frames to all connected clients.
    fn render_and_stream(&mut self) {
        let full_started = crate::render_prof::timer();
        let render_targets = render_targets(&self.clients, self.foreground_client_id);
        self.app.rendered_animation_demand = crate::app::state::WorkingAnimationDemand::NONE;

        if render_targets.is_empty() {
            let (cols, rows) = self.effective_size;
            let area = Rect::new(0, 0, cols, rows);
            let resize_panes = self.app.state.view.pane_infos.is_empty();
            let render_started = crate::render_prof::timer();
            let _ = crate::server::render_stream::render_virtual_with_runtime_registry(
                &mut self.app.state,
                &self.app.terminal_runtimes,
                area,
                resize_panes,
                crate::kitty_graphics::HostCellSize::default(),
            );
            crate::render_prof::duration_since("full_render.render_virtual", render_started);
            self.app.sync_animation_timer(Instant::now());
            self.app.full_redraw_pending = false;
            crate::render_prof::duration_since("full_render.total", full_started);
            debug!(
                cols,
                rows, resize_panes, "rendered virtual frame with no attached clients"
            );
            return;
        }

        crate::ui::reconcile_agent_panel_presented_workspace(&mut self.app.state);

        let mut broken_clients: Vec<u64> = Vec::new();
        let mut deferred_frame = false;
        let mut committed_animation_demand = crate::app::state::WorkingAnimationDemand::NONE;
        for (client_id, (cols, rows), cell_size, is_foreground, mode) in render_targets {
            let area = Rect::new(0, 0, cols, rows);
            let is_app_client = matches!(mode, ClientConnectionMode::App);
            let mut working_animation_cells = if is_app_client {
                self.clients
                    .get_mut(&client_id)
                    .map(|client| {
                        client.working_animation_cache_valid = false;
                        std::mem::take(&mut client.working_animation_cells)
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            working_animation_cells.clear();
            let mut working_animation_cache_valid = false;
            let mut working_animation_demand = crate::app::state::WorkingAnimationDemand::NONE;
            let mut frame = match mode {
                ClientConnectionMode::TerminalPending => continue,
                ClientConnectionMode::App => {
                    let render_started = crate::render_prof::timer();
                    let preserved_scroll = (!is_foreground).then_some((
                        self.app.state.workspace_scroll,
                        self.app.state.agent_panel_scroll,
                        self.app.state.tab_scroll,
                        self.app.state.mobile_switcher_scroll,
                    ));
                    let (buffer, cursor) =
                        if self.app.state.kitty_graphics_enabled && cell_size.is_known() {
                            crate::server::render_stream::render_virtual_with_runtime_registry(
                                &mut self.app.state,
                                &self.app.terminal_runtimes,
                                area,
                                is_foreground,
                                cell_size,
                            )
                        } else {
                            crate::server::render_stream::render_virtual_with_runtime_registry(
                                &mut self.app.state,
                                &self.app.terminal_runtimes,
                                area,
                                is_foreground,
                                crate::kitty_graphics::HostCellSize::default(),
                            )
                        };
                    crate::render_prof::duration_since(
                        "full_render.render_virtual",
                        render_started,
                    );
                    working_animation_demand = self.app.state.view.working_animation_demand;
                    working_animation_cache_valid =
                        crate::server::render_stream::collect_working_animation_cells(
                            &mut self.app.state,
                            &self.app.terminal_runtimes,
                            &buffer,
                            &mut working_animation_cells,
                        );
                    if let Some((workspace, agent_panel, tab, mobile_switcher)) = preserved_scroll {
                        self.app.state.workspace_scroll = workspace;
                        self.app.state.agent_panel_scroll = agent_panel;
                        self.app.state.tab_scroll = tab;
                        self.app.state.mobile_switcher_scroll = mobile_switcher;
                    }
                    let hyperlinks_started = crate::render_prof::timer();
                    let hyperlinks = crate::server::render_stream::visible_hyperlinks(
                        &self.app.state,
                        &self.app.terminal_runtimes,
                    );
                    crate::render_prof::duration_since(
                        "full_render.visible_hyperlinks",
                        hyperlinks_started,
                    );
                    let frame_started = crate::render_prof::timer();
                    let frame = FrameData::from_ratatui_buffer_with_hyperlinks(
                        &buffer,
                        cursor,
                        &hyperlinks,
                    );
                    crate::render_prof::duration_since("full_render.frame_build", frame_started);
                    frame
                }
                ClientConnectionMode::TerminalAttach { terminal_id }
                | ClientConnectionMode::TerminalObserve { terminal_id } => {
                    let Some(runtime) = self.runtime_for_terminal_id_string(&terminal_id) else {
                        self.send_to_client(
                            client_id,
                            ServerMessage::ServerShutdown {
                                reason: Some(format!(
                                    "terminal attach ended: terminal {terminal_id} not found"
                                )),
                            },
                        );
                        broken_clients.push(client_id);
                        continue;
                    };
                    let render_started = crate::render_prof::timer();
                    let (buffer, cursor) =
                        crate::server::render_stream::render_terminal_virtual(runtime, area);
                    crate::render_prof::duration_since(
                        "full_render.render_terminal_virtual",
                        render_started,
                    );
                    let hyperlinks_started = crate::render_prof::timer();
                    let hyperlinks = runtime.visible_hyperlinks(area);
                    crate::render_prof::duration_since(
                        "full_render.visible_hyperlinks",
                        hyperlinks_started,
                    );
                    let frame_started = crate::render_prof::timer();
                    let frame = FrameData::from_ratatui_buffer_with_hyperlinks(
                        &buffer,
                        cursor,
                        &hyperlinks,
                    );
                    crate::render_prof::duration_since("full_render.frame_build", frame_started);
                    frame
                }
            };

            let Some(client) = self.clients.get_mut(&client_id) else {
                continue;
            };
            if !is_app_client {
                client.working_animation_cells.clear();
                client.working_animation_cache_valid = false;
            }
            let mut next_graphics_cache = client.graphics_cache.clone();
            let mut reset_graphics = Vec::new();
            let mut encoded = if is_app_client
                && self.app.state.kitty_graphics_enabled
                && cell_size.is_known()
            {
                if client.graphics_surface_reset_pending {
                    if self.app.pane_graphics.slots.is_empty() {
                        reset_graphics = next_graphics_cache.clear_bytes();
                    } else {
                        next_graphics_cache = crate::kitty_graphics::HostGraphicsCache::default();
                    }
                }
                let graphics_started = crate::render_prof::timer();
                let encoded = crate::kitty_graphics::encode_local_pane_graphics(
                    &self.app.state,
                    &self.app.pane_graphics,
                    &self.app.terminal_runtimes,
                    self.app.state.view.tab_surface(),
                    cell_size,
                    Some(crate::kitty_graphics::HEADLESS_GRAPHICS_TRANSACTION_BUDGET),
                    true,
                    &mut next_graphics_cache,
                );
                crate::render_prof::duration_since("full_render.graphics_encode", graphics_started);
                encoded
            } else if self.app.pane_graphics.slots.is_empty() {
                crate::kitty_graphics::EncodedGraphics {
                    bytes: next_graphics_cache.clear_bytes(),
                    incomplete: false,
                    skipped_oversized: false,
                }
            } else {
                next_graphics_cache.clear_next()
            };
            if !reset_graphics.is_empty() {
                reset_graphics.extend(encoded.bytes);
                encoded.bytes = reset_graphics;
            }
            frame.graphics = encoded.bytes;

            let Some(writer) = client.writer.as_ref().cloned() else {
                crate::render_prof::event("full_render.writer_missing");
                continue;
            };

            let mut commit_graphics_cache = true;
            if frame.graphics.len() > MAX_GRAPHICS_FRAME_SIZE {
                warn!(
                    client_id,
                    graphics_bytes = frame.graphics.len(),
                    max = MAX_GRAPHICS_FRAME_SIZE,
                    "dropping oversized graphics payload for client frame"
                );
                frame.graphics.clear();
                commit_graphics_cache = false;
                encoded.incomplete = false;
            }

            let max_frame_size = if frame.graphics.is_empty() {
                MAX_FRAME_SIZE
            } else {
                MAX_GRAPHICS_FRAME_SIZE
            };
            let has_graphics = !frame.graphics.is_empty();
            let prepare_started = crate::render_prof::timer();
            let Some(mut prepared) = client.render_state.prepare_frame(frame) else {
                if is_app_client {
                    if working_animation_cache_valid && !working_animation_cells.is_empty() {
                        committed_animation_demand |= working_animation_demand;
                    }
                    client.working_animation_cells = working_animation_cells;
                    client.working_animation_cache_valid = working_animation_cache_valid;
                }
                if commit_graphics_cache {
                    client.graphics_cache = next_graphics_cache;
                    client.graphics_surface_reset_pending = false;
                }
                if encoded.incomplete {
                    client.defer_full_render();
                    deferred_frame = true;
                } else {
                    client.clear_deferred_render();
                }
                crate::render_prof::event("full_render.skip_identical");
                crate::render_prof::duration_since("full_render.prepare_frame", prepare_started);
                continue;
            };
            crate::render_prof::duration_since("full_render.prepare_frame", prepare_started);

            let serialize_started = crate::render_prof::timer();
            let serialized = match Self::frame_server_message_with_max(
                prepared.message(),
                max_frame_size,
            ) {
                Ok(framed) => {
                    crate::render_prof::duration_since("full_render.serialize", serialize_started);
                    framed
                }
                Err(protocol::FramingError::Oversized { claimed, max }) if has_graphics => {
                    warn!(
                        client_id,
                        claimed, max, "dropping graphics from oversized frame for client"
                    );
                    let Some(mut text_only_frame) = prepared.into_frame() else {
                        crate::render_prof::event("full_render.serialize_error");
                        crate::render_prof::duration_since(
                            "full_render.serialize",
                            serialize_started,
                        );
                        continue;
                    };
                    text_only_frame.graphics.clear();
                    let Some(text_only_prepared) =
                        client.render_state.prepare_frame(text_only_frame)
                    else {
                        if is_app_client {
                            if working_animation_cache_valid && !working_animation_cells.is_empty()
                            {
                                committed_animation_demand |= working_animation_demand;
                            }
                            client.working_animation_cells = working_animation_cells;
                            client.working_animation_cache_valid = working_animation_cache_valid;
                        }
                        client.clear_deferred_render();
                        crate::render_prof::event("full_render.skip_identical_text_only");
                        crate::render_prof::duration_since(
                            "full_render.serialize",
                            serialize_started,
                        );
                        continue;
                    };
                    let framed = match Self::frame_server_message(text_only_prepared.message()) {
                        Ok(framed) => framed,
                        Err(err) => {
                            warn!(client_id, err = %err, "failed to serialize text-only frame for client");
                            broken_clients.push(client_id);
                            crate::render_prof::event("full_render.serialize_error");
                            crate::render_prof::duration_since(
                                "full_render.serialize",
                                serialize_started,
                            );
                            continue;
                        }
                    };
                    prepared = text_only_prepared;
                    commit_graphics_cache = false;
                    encoded.incomplete = false;
                    crate::render_prof::duration_since("full_render.serialize", serialize_started);
                    framed
                }
                Err(protocol::FramingError::Oversized { claimed, max }) => {
                    warn!(
                        client_id,
                        claimed, max, "skipping oversized frame for client"
                    );
                    crate::render_prof::event("full_render.serialize_oversized");
                    crate::render_prof::duration_since("full_render.serialize", serialize_started);
                    continue;
                }
                Err(err) => {
                    warn!(client_id, err = %err, "failed to serialize frame for client");
                    broken_clients.push(client_id);
                    crate::render_prof::event("full_render.serialize_error");
                    crate::render_prof::duration_since("full_render.serialize", serialize_started);
                    continue;
                }
            };
            crate::render_prof::counter("full_render.bytes", serialized.len() as u64);

            let send_started = crate::render_prof::timer();
            match writer.render.try_send(serialized) {
                Ok(()) => {
                    if is_app_client {
                        if working_animation_cache_valid && !working_animation_cells.is_empty() {
                            committed_animation_demand |= working_animation_demand;
                        }
                        client.working_animation_cells = working_animation_cells;
                        client.working_animation_cache_valid = working_animation_cache_valid;
                    }
                    if commit_graphics_cache {
                        client.graphics_cache = next_graphics_cache;
                        client.graphics_surface_reset_pending = false;
                    }
                    client.render_state.commit_sent_frame(prepared);
                    if encoded.incomplete {
                        client.defer_full_render();
                        deferred_frame = true;
                    } else {
                        client.clear_deferred_render();
                    }
                    crate::render_prof::event("full_render.sent");
                    crate::render_prof::duration_since("full_render.try_send", send_started);
                }
                Err(std::sync::mpsc::TrySendError::Full(_)) => {
                    client.defer_full_render();
                    deferred_frame = true;
                    crate::render_prof::event("full_render.queue_full");
                    crate::render_prof::duration_since("full_render.try_send", send_started);
                    debug!(client_id, "render queue full, deferring latest frame");
                    continue;
                }
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                    debug!(client_id, "client writer channel closed, marking as broken");
                    broken_clients.push(client_id);
                    crate::render_prof::event("full_render.writer_disconnected");
                    crate::render_prof::duration_since("full_render.try_send", send_started);
                    continue;
                }
            }
        }

        if !broken_clients.is_empty() {
            for client_id in broken_clients {
                self.remove_client_and_resize_if_needed(client_id);
            }
        }

        self.app.rendered_animation_demand = committed_animation_demand;

        let (cols, rows) = self.effective_size;
        if !deferred_frame {
            self.app.full_redraw_pending = false;
        }
        self.app.sync_animation_timer(Instant::now());
        crate::render_prof::duration_since("full_render.total", full_started);
        debug!(cols, rows, foreground_client_id = ?self.foreground_client_id, "rendered virtual frame(s)");
    }

    /// Handle scheduled tasks for the headless server.
    ///
    /// Similar to `App::handle_scheduled_tasks` but without resize polling
    /// (the server doesn't have a terminal to resize).
    fn handle_scheduled_tasks_headless_with_impact(
        &mut self,
        now: Instant,
        geometry_dirty: bool,
    ) -> ScheduledRenderImpact {
        let mut changed = false;
        let animation_changed = self.app.tick_working_animation(now);

        // No resize polling needed — server has no terminal.
        // Client resize messages drive size changes instead.

        if self
            .app
            .config_diagnostic_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            self.app.config_diagnostic_deadline = None;
            self.app.state.config_diagnostic = None;
            changed = true;
        }

        if self
            .app
            .toast_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            self.app.toast_deadline = None;
            self.app.state.toast = None;
            changed = true;
        }

        if self
            .app
            .state
            .next_pending_agent_notification_deadline()
            .is_some_and(|deadline| now >= deadline)
        {
            let previous_toast = self.app.state.toast.clone();
            let mut deliveries = self.app.state.drain_due_agent_notifications(now);
            if !deliveries.is_empty() {
                self.app
                    .refresh_agent_notification_delivery_contexts(&mut deliveries);
                self.app.sync_toast_deadline(previous_toast);
                for delivery in &deliveries {
                    self.forward_agent_notification_delivery(delivery);
                }
                changed = true;
            }
        }

        if self
            .app
            .copy_feedback_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            self.app.copy_feedback_deadline = None;
            self.app.state.copy_feedback = None;
            changed = true;
        }

        if self
            .app
            .selection_autoscroll_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            self.app.tick_selection_autoscroll(now);
            changed = true;
        }

        changed |= self.app.clear_due_selection_highlight(now);

        if self.git_refresh_scheduled() {
            self.app.start_git_status_refresh_if_due(now);
        }

        if self
            .app
            .next_auto_update_check
            .is_some_and(|deadline| now >= deadline)
        {
            self.app.run_auto_update_check();
        }

        if self
            .app
            .next_agent_manifest_update_check
            .is_some_and(|deadline| now >= deadline)
        {
            self.app.run_agent_manifest_update_check();
        }

        if self
            .app
            .session_save_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            self.app.start_background_session_save();
        }

        if let Some(deadline) = self
            .app
            .agent_metadata_deadline
            .filter(|deadline| now >= *deadline)
        {
            self.app.expire_metadata_at(deadline, now);
            changed = true;
        }

        changed |= self.app.reconcile_due_managed_agents(now);

        changed |= self.app.handle_tab_bar_status_tasks(now);

        if geometry_dirty {
            self.app.pending_agent_resume_deadline = None;
        } else {
            self.app.sync_pending_agent_resume_deadline(now);
            changed |= self
                .app
                .start_pending_agent_resumes(self.app.pending_agent_resume_due(now));
        }
        if changed {
            ScheduledRenderImpact::Full
        } else if animation_changed {
            ScheduledRenderImpact::Animation
        } else {
            ScheduledRenderImpact::None
        }
    }

    #[cfg(test)]
    fn handle_scheduled_tasks_headless(&mut self, now: Instant, geometry_dirty: bool) -> bool {
        self.handle_scheduled_tasks_headless_with_impact(now, geometry_dirty)
            != ScheduledRenderImpact::None
    }

    /// Starts shutdown after forwarding one bounded batch of pending internal events.
    fn begin_shutdown_if_requested(&mut self) -> bool {
        if !self.app.state.should_quit && !self.should_quit.load(Ordering::Acquire) {
            return false;
        }

        self.drain_internal_events_with_forwarding_up_to(crate::app::APP_EVENT_CHANNEL_CAPACITY);
        self.initiate_shutdown();
        true
    }

    /// Initiates graceful shutdown.
    fn initiate_shutdown(&mut self) {
        if self.shutting_down {
            return;
        }
        info!("server shutdown initiated");
        self.shutting_down = true;
        self.pending_alt_screen_reads.clear();
        self.reject_deferred_alt_screen_requests_for_shutdown();

        // Clear client-local host graphics, then send ServerShutdown to all connected clients.
        self.send_all_clients_graphics_cleanup();
        let shutdown_msg = ServerMessage::ServerShutdown {
            reason: Some("server is shutting down".to_owned()),
        };
        self.send_to_all_clients(shutdown_msg);

        // Give client writer threads a moment to flush the shutdown message.
        // A short sleep ensures the message is written to the socket before
        // we close the connections.
        std::thread::sleep(Duration::from_millis(50));

        // Signal the main loop to exit.
        self.should_quit.store(true, Ordering::Release);
        self.app.state.should_quit = true;
    }

    /// Completes the shutdown sequence: send ServerShutdown to clients,
    /// close client connections, remove socket files, and clean up.
    async fn complete_shutdown(&mut self) -> io::Result<()> {
        info!("completing server shutdown");
        self.reject_late_client_connections().await;

        // Send ServerShutdown to all remaining clients.
        if !self.clients.is_empty() {
            self.send_all_clients_graphics_cleanup();
            let shutdown_msg = ServerMessage::ServerShutdown {
                reason: Some("server is shutting down".to_owned()),
            };
            self.send_to_all_clients(shutdown_msg);

            // Give writer threads a moment to flush before closing.
            std::thread::sleep(Duration::from_millis(50));
        }

        // Reject only the requests already queued when shutdown reached cleanup.
        self.reject_queued_api_requests_for_shutdown();

        // Close all client connections.
        let staged_files = self
            .clients
            .drain()
            .flat_map(|(_, client)| client.staged_clipboard_files)
            .collect::<Vec<_>>();
        crate::server::clipboard_image::remove_files(staged_files);

        // zynk fork (M3a): stop + join the receipt DB worker (ordered, before the
        // sockets close). Dropping the handle signals shutdown and joins the thread;
        // it never touches live Zynk state.
        let _ = self.app.zynk_receipt_worker.take();
        let _ = self.app.zynk_embedding_worker.take();

        // Remove socket files.
        self.cleanup_sockets()?;

        Ok(())
    }

    /// Removes socket files created by the server.
    fn cleanup_sockets(&self) -> io::Result<()> {
        if let Err(err) =
            remove_socket_file_if_owned(&self.client_socket_path, &self.client_socket_identity)
        {
            if err.kind() != io::ErrorKind::NotFound {
                warn!(
                    path = %self.client_socket_path.display(),
                    err = %err,
                    "failed to remove client socket on shutdown"
                );
            }
        }
        Ok(())
    }
}

// Pane applications render their own motion responses through PTY output. Only Zynk modes with
// hover selection mutate the current frame directly from a plain mouse-move event.
fn events_are_render_neutral_mouse_motion(
    events: &[crate::raw_input::RawInputEvent],
    mode: crate::app::Mode,
) -> bool {
    !events.is_empty()
        && !mode.mouse_motion_changes_view()
        && events.iter().all(|event| {
            matches!(
                event,
                crate::raw_input::RawInputEvent::Mouse(crossterm::event::MouseEvent {
                    kind: MouseEventKind::Moved,
                    ..
                })
            )
        })
}

fn events_for_app_routing(
    events: Vec<crate::raw_input::RawInputEvent>,
    mut source_is_foreground: bool,
    source_is_full_app: bool,
) -> Vec<crate::raw_input::RawInputEvent> {
    events
        .into_iter()
        .filter_map(|event| match event {
            crate::raw_input::RawInputEvent::OuterFocusGained
            | crate::raw_input::RawInputEvent::OuterFocusLost
                if !source_is_full_app =>
            {
                None
            }
            crate::raw_input::RawInputEvent::OuterFocusGained => {
                source_is_foreground = true;
                Some(event)
            }
            crate::raw_input::RawInputEvent::OuterFocusLost if !source_is_foreground => None,
            crate::raw_input::RawInputEvent::Key(_)
            | crate::raw_input::RawInputEvent::Text(_)
            | crate::raw_input::RawInputEvent::Mouse(_)
            | crate::raw_input::RawInputEvent::Paste(_) => {
                source_is_foreground = true;
                Some(event)
            }
            _ => Some(event),
        })
        .collect()
}

impl Drop for HeadlessServer {
    fn drop(&mut self) {
        self.shutting_down = true;
        self.pending_alt_screen_reads.clear();
        self.reject_deferred_alt_screen_requests_for_shutdown();
        let staged_files = self
            .clients
            .drain()
            .flat_map(|(_, client)| client.staged_clipboard_files)
            .collect::<Vec<_>>();
        crate::server::clipboard_image::remove_files(staged_files);
        let _ = self.cleanup_sockets();
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn respond_api_error(msg: api::ApiRequestMessage, error: api::schema::ErrorBody) {
    let response = serde_json::to_string(&api::schema::ErrorResponse {
        id: msg.request.id,
        error,
    })
    .unwrap_or_else(|_| "{}".to_string());
    let _ = msg.respond_to.send(response);
}

fn respond_server_unavailable(msg: api::ApiRequestMessage) {
    let response = serde_json::to_string(&api::schema::ErrorResponse {
        id: msg.request.id,
        error: api::schema::ErrorBody {
            code: "server_unavailable".into(),
            message: "server is shutting down".into(),
        },
    })
    .unwrap_or_else(|_| {
        r#"{"id":"","error":{"code":"server_unavailable","message":"server is shutting down"}}"#
            .to_string()
    });
    let _ = msg.respond_to.send(response);
}

/// Installs a Ctrl+C handler that sets the should_quit flag and wakes up
/// the event loop by sending a QuitSignal on the server event channel.
fn ctrlc_handler(should_quit: Arc<AtomicBool>, server_event_tx: mpsc::Sender<ServerEvent>) {
    let _ = ctrlc::set_handler(move || {
        should_quit.store(true, Ordering::Release);
        // Wake up the event loop so the quit flag is checked promptly.
        let _ = server_event_tx.try_send(ServerEvent::QuitSignal);
    });
}

/// Sleep until a deadline, or return pending if none.
async fn sleep_until_or_pending(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await,
        None => std::future::pending().await,
    }
}

fn sanitize_notification_text(value: &str, max_chars: usize) -> Option<String> {
    let mut sanitized = String::new();
    let mut previous_space = false;
    for ch in value.chars() {
        let replacement = if ch == '\n' || ch == '\r' || ch == '\t' {
            Some(' ')
        } else if ch.is_control() {
            None
        } else {
            Some(ch)
        };
        let Some(ch) = replacement else {
            continue;
        };
        if ch.is_whitespace() {
            if previous_space {
                continue;
            }
            previous_space = true;
            sanitized.push(' ');
        } else {
            previous_space = false;
            sanitized.push(ch);
        }
        if sanitized.chars().count() >= max_chars {
            break;
        }
    }
    let sanitized = sanitized.trim().to_string();
    (!sanitized.is_empty()).then_some(sanitized)
}

fn server_config_diagnostic_summaries(diagnostics: &[String]) -> (Option<String>, Option<String>) {
    let without_keybindings = diagnostics
        .iter()
        .filter(|diagnostic| !is_keybinding_config_diagnostic(diagnostic))
        .cloned()
        .collect::<Vec<_>>();
    (
        config::config_diagnostic_summary(diagnostics),
        config::config_diagnostic_summary(&without_keybindings),
    )
}

fn is_keybinding_config_diagnostic(diagnostic: &str) -> bool {
    diagnostic.contains("keybinding") || diagnostic.contains("keys.")
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Run the headless server. This is the entry point called from main.rs.
pub fn run_server() -> io::Result<()> {
    init_logging();
    crate::platform::raise_server_nofile_limit();

    let args: Vec<String> = std::env::args().collect();
    if args.get(2).map(String::as_str) == Some("--handoff-import") {
        let socket_path = args
            .get(3)
            .map(PathBuf::from)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing handoff socket"))?;
        let token = args
            .get(4)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing handoff token"))?;
        return run_handoff_import_server(&socket_path, token);
    }

    let loaded_config = config::Config::load();
    let runtime_session_id = crate::zynk::runtime::ensure_runtime_id_file()?;
    if preflight_native_db(DbPreflightRecovery::ColdStart).is_err() {
        std::process::exit(1);
    }
    let (api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
    let event_hub = api::EventHub::default();
    let should_quit = Arc::new(AtomicBool::new(false));

    // Start the JSON API socket server.
    let _api_server = match api::start_server_with_stop_control(
        api_tx.clone(),
        event_hub.clone(),
        should_quit.clone(),
    ) {
        Ok(server) => server,
        Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
            eprintln!("error: zynk server is already running");
            eprintln!("api socket: {}", api::socket_path().display());
            std::process::exit(1);
        }
        Err(err) => return Err(err),
    };

    let no_session = false; // Server always does session persistence.

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(io::Error::other)?;

    let result = rt.block_on(async {
        // Create the App (with AppState, event channels, etc.).
        let mut app = app::App::new(
            &loaded_config.config,
            no_session,
            config::config_diagnostic_summary(&loaded_config.diagnostics),
            api_rx,
            event_hub,
        );
        seed_startup_workspace_if_empty(&mut app);

        // The server runs headless — disable local notification side effects.
        // Sound and terminal notifications are forwarded to connected clients
        // as ServerMessage::Notify instead of emitted by the server process.
        app.state.local_sound_playback = false;
        app.local_terminal_notifications = false;

        install_db_workers(&mut app);

        // Create the headless server.
        let mut server = match HeadlessServer::new(
            app,
            &loaded_config.diagnostics,
            Some(api_tx.clone()),
            Some(_api_server),
            should_quit,
        ) {
            Ok(server) => server,
            Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
                eprintln!("error: zynk server is already running");
                eprintln!("client socket: {}", client_socket_path().display());
                std::process::exit(1);
            }
            Err(err) => return Err(err),
        };

        info!(
            api_socket = %api::socket_path().display(),
            client_socket = %client_socket_path().display(),
            runtime_session_id = %runtime_session_id,
            "zynk server started"
        );
        print_ready_message(&api::socket_path(), &client_socket_path());
        server.app.run_plugin_startup_hooks();

        server.run().await
    });

    rt.shutdown_timeout(Duration::from_millis(100));
    crate::logging::shutdown("server");
    result
}

fn seed_startup_workspace_if_empty(app: &mut app::App) {
    let Some(cwd) = take_startup_cwd() else {
        return;
    };

    if !app.state.workspaces.is_empty() {
        info!(
            cwd = %cwd.display(),
            "restored session already has workspaces; ignoring startup cwd"
        );
        return;
    }

    match app.create_workspace_with_options(cwd.clone(), true) {
        Ok(_) => {
            info!(cwd = %cwd.display(), "created startup workspace");
        }
        Err(err) => {
            warn!(cwd = %cwd.display(), err = %err, "failed to create startup workspace");
            app.state.mode = app::Mode::Navigate;
        }
    }
}

fn take_startup_cwd() -> Option<PathBuf> {
    let cwd = std::env::var_os(crate::server::autodetect::STARTUP_CWD_ENV_VAR)?;
    std::env::remove_var(crate::server::autodetect::STARTUP_CWD_ENV_VAR);
    (!cwd.is_empty()).then(|| PathBuf::from(cwd))
}

/// Whether the startup DB pre-flight may run orphan-message recovery (`recover_orphan_messages`
/// fails every message that has no delivery event yet). Only a COLD start may: nothing else can be
/// mid-send. During a live handoff the old server is still alive and a sender legitimately commits
/// its message before its first transport event (`pane send` persists, then dispatches), so the
/// replacement must not synthesize a terminal `failed` for that in-flight send (Codex Gate-2 round 8).
#[derive(Clone, Copy)]
enum DbPreflightRecovery {
    ColdStart,
    /// Only the live-handoff replacement validates without recovery.
    None,
}

/// Fail-closed startup DB pre-flight (ADR 0008/0011), shared by the primary server and the
/// handoff-import replacement (Gate-3 round 2: the replacement used to bind public service without
/// it). A FOREIGN database at the resolved native path is a safety-critical conflict — zynk must
/// NEVER come up on foreign data (the foreign bytes are left byte-identical: the open path inspects
/// on one pinned connection and never modifies existing data bytes). Every other startup DB failure
/// (init-lock timeout, orphan sidecar, newer lineage, migration failure, I/O) is fatal too: a server
/// that binds its API socket without working persistence would run degraded for the whole session.
/// The daemon launcher discards stderr, so the cause also reaches the durable server log (the file
/// writer is synchronous; the line is on disk before the caller exits).
fn preflight_native_db(recovery: DbPreflightRecovery) -> Result<(), crate::zynk::db::DbError> {
    let opened = match recovery {
        DbPreflightRecovery::ColdStart => {
            crate::zynk::db::block_on(crate::zynk::db::open_migrated())
        }
        DbPreflightRecovery::None => {
            crate::zynk::db::block_on(crate::zynk::db::open_migrated_without_recovery())
        }
    };
    let Err(err) = opened else {
        return Ok(());
    };
    error!(
        code = %err.code,
        message = %err.message,
        "server startup aborted: the database could not be opened or migrated"
    );
    eprintln!("{}", err.message);
    if err.code != "db_foreign_conflict" {
        eprintln!(
            "zynk: server startup aborted ({}): the database could not be opened or migrated; \
             run `zynk db status` to inspect it, then retry",
            err.code
        );
    }
    Err(err)
}

/// zynk fork (M3a): the App-owned DB workers, spawned before the server takes ownership of `app`.
/// Each owns its own current-thread Tokio runtime + native DB connection and never touches live
/// state. Installed on the primary path AND on the handoff-import path (Gate-3 round 2: a replacement
/// server without them answered every receipt with `receipt_worker_unavailable`) — on the latter only
/// after "committed", once the old server's workers are joined (Codex Gate-2 round 8).
/// How long a live handoff waits for the DB workers to reach an idle point before it withdraws any
/// service (override: `ZYNK_HANDOFF_WORKER_IDLE_MS`). Well under the replacement's 30 s "committed"
/// wait, which only starts after this succeeded.
const HANDOFF_WORKER_IDLE_DEADLINE: Duration = Duration::from_secs(10);

fn handoff_worker_idle_deadline() -> Duration {
    std::env::var("ZYNK_HANDOFF_WORKER_IDLE_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(HANDOFF_WORKER_IDLE_DEADLINE)
}

fn install_db_workers(app: &mut app::App) {
    app.zynk_receipt_worker = Some(crate::zynk::receipt_worker::spawn());
    app.zynk_embedding_worker = Some(crate::zynk::embedding_worker::spawn());
    info!("zynk db workers installed");
}

fn run_handoff_import_server(socket_path: &Path, token: &str) -> io::Result<()> {
    let loaded_config = config::Config::load();
    let mut received = match crate::server::handoff::receive(socket_path, token) {
        Ok(received) => received,
        Err(err) => {
            // Before "validated": the sender rolls back and keeps serving (`receive` logged the
            // refusal itself, before answering — the sender kills this process right after).
            error!(err = %err, "handoff import aborted before restore");
            return Err(err);
        }
    };
    crate::server::handoff::log_import_result(received.manifest.panes.len());
    // Same fail-closed DB readiness as the primary path, before any public service: on failure the
    // replacement exits here and the old server rolls back and keeps serving (the handoff stream
    // closes before "restored"). NO orphan recovery: the old server is alive and senders may be
    // between persisting a message and its first transport event.
    if let Err(err) = preflight_native_db(DbPreflightRecovery::None) {
        return Err(io::Error::other(err.message));
    }

    let (api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
    let event_hub = api::EventHub::default();
    let should_quit = Arc::new(AtomicBool::new(false));

    let mut imports = HashMap::new();
    for (pane, fd) in received.manifest.panes.into_iter().zip(received.fds) {
        let pane_id = pane.pane_id;
        imports.insert(
            pane_id,
            crate::handoff_runtime::ImportedHandoffRuntime {
                master_fd: fd,
                state: pane,
            },
        );
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(io::Error::other)?;

    let result = rt.block_on(async {
        let mut app = app::App::new_from_handoff(
            &loaded_config.config,
            config::config_diagnostic_summary(&loaded_config.diagnostics),
            api_rx,
            event_hub.clone(),
            &received.manifest.snapshot,
            &mut imports,
        )?;
        app.state.local_sound_playback = false;
        app.local_terminal_notifications = false;
        crate::server::handoff::report_restored(&mut received.stream)?;
        if std::env::var("ZYNK_TEST_HANDOFF_IMPORT_FAIL").as_deref() == Ok("after_restored") {
            return Err(io::Error::other(
                "test handoff import failure after restored",
            ));
        }
        wait_for_old_public_sockets_to_close(Duration::from_secs(5))?;

        let api_server = api::start_server_with_authority(
            api_tx.clone(),
            event_hub.clone(),
            should_quit.clone(),
            received
                .authority
                .take()
                .map(|authority| Arc::new(std::sync::Mutex::new(authority))),
        )?;
        let mut server = HeadlessServer::new(
            app,
            &loaded_config.diagnostics,
            Some(api_tx.clone()),
            Some(api_server),
            should_quit,
        )?;
        server.api_window_title = received.manifest.api_window_title.take();
        crate::server::handoff::report_ready(&mut received.stream)?;
        crate::server::handoff::wait_committed(&mut received.stream)?;
        if let Some(api_server) = &server.api_server {
            api_server
                .authority
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .commit_handoff_import();
        }
        // Only now: the old server quiesced its workers before "committed" (see
        // `quiesce_db_workers_for_handoff`), so the replacement's startup recovery/polling cannot
        // overlap a job the old worker still owns.
        install_db_workers(&mut server.app);
        server.app.assume_handoff_ownership();
        server.app.unpause_handoff_readers();
        server.pending_handoff_repaint_nudge = true;
        #[cfg(debug_assertions)]
        let omit_owned_ack =
            std::env::var("ZYNK_TEST_HANDOFF_IMPORT_FAIL").as_deref() == Ok("omit_owned_ack");
        #[cfg(not(debug_assertions))]
        let omit_owned_ack = false;
        if !omit_owned_ack {
            if let Err(err) = crate::server::handoff::report_owned(&mut received.stream) {
                warn!(err = %err, "failed to report handoff ownership; continuing as owner");
            }
        }
        info!("handoff import server started");
        print_ready_message(&api::socket_path(), &client_socket_path());
        server.run().await
    });

    rt.shutdown_timeout(Duration::from_millis(100));
    crate::logging::shutdown("server");
    result
}

fn wait_for_old_public_sockets_to_close(timeout: Duration) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    let api_socket = api::socket_path();
    let client_socket = client_socket_path();
    while Instant::now() < deadline {
        let api_open = api_socket.exists() && crate::ipc::connect_local_stream(&api_socket).is_ok();
        let client_open =
            client_socket.exists() && crate::ipc::connect_local_stream(&client_socket).is_ok();
        if !api_open && !client_open {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "old server sockets did not close before handoff import bind",
    ))
}

fn print_ready_message(api_socket: &Path, client_socket: &Path) {
    eprintln!("zynk server running; you can use any zynk CLI command in another terminal.");
    eprintln!("api socket: {}", api_socket.display());
    eprintln!("client socket: {}", client_socket.display());
    eprintln!(
        "logs: {}",
        crate::session::data_dir()
            .join(crate::logging::LOG_FILE_SERVER)
            .display()
    );
    eprintln!("did you mean to open the Zynk TUI? run `zynk`; you do not need `zynk server`.");
}

/// Initialize logging for the server process.
fn init_logging() {
    crate::logging::init_file_logging(crate::logging::LOG_FILE_SERVER);
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    fn m839a_managed_headless_fixture(
        now: Instant,
        observed: bool,
    ) -> (M828aHeadlessFixture, crate::terminal::TerminalId) {
        let mut fixture = m828a_headless_fixture();
        let server = fixture.server.as_mut().unwrap();
        let workspace = crate::workspace::Workspace::test_new("managed timer");
        let terminal_id = workspace
            .terminal_id(workspace.tabs[0].root_pane)
            .unwrap()
            .clone();
        server.app.state.workspaces = vec![workspace];
        server.app.state.active = Some(0);
        server.app.state.ensure_test_terminals();
        let terminal = server.app.state.terminals.get_mut(&terminal_id).unwrap();
        terminal.manual_label = Some("launch label".into());
        terminal.begin_managed_agent(
            "timer-agent".into(),
            crate::detect::Agent::Codex,
            now,
            Duration::from_secs(3),
            Duration::from_secs(30),
        );
        if observed {
            terminal.set_detected_state_with_screen_signals_at(
                Some(crate::detect::Agent::Codex),
                crate::detect::AgentState::Idle,
                false,
                false,
                false,
                false,
                now + Duration::from_secs(1),
            );
        }
        server.app.state.session_dirty = false;
        server.app.no_session = false;
        server.app.session_save_deadline = None;
        server.app.next_auto_update_check = None;
        server.app.next_agent_manifest_update_check = None;
        (fixture, terminal_id)
    }

    #[test]
    fn m839a_headless_timer_settles_without_agent_reads() {
        for geometry_dirty in [false, true] {
            let now = Instant::now();
            let settle = now + Duration::from_secs(3);
            let (mut fixture, terminal_id) = m839a_managed_headless_fixture(now, true);
            let server = fixture.server.as_mut().unwrap();
            assert!(server.clients.is_empty());
            assert_eq!(server.app.terminal_runtimes.len(), 0);
            let sequence = server.app.event_hub.current_sequence();
            assert_eq!(
                server
                    .app
                    .next_headless_loop_deadline_with_git_refresh(now, false, false),
                Some(settle)
            );
            assert!(!server.handle_scheduled_tasks_headless(
                settle - Duration::from_millis(1),
                geometry_dirty
            ));
            assert!(server.app.state.terminals[&terminal_id].managed_agent_launch_pending());
            assert!(!server.app.state.session_dirty);
            assert!(server.app.session_save_deadline.is_none());
            assert!(server.app.event_hub.events_after(sequence).is_empty());
            assert!(server.handle_scheduled_tasks_headless(settle, geometry_dirty));
            let terminal = &server.app.state.terminals[&terminal_id];
            assert!(!terminal.managed_agent_launch_pending());
            assert!(terminal.managed_agent_interactive_ready());
            assert_eq!(terminal.agent_name.as_deref(), Some("timer-agent"));
            assert_eq!(terminal.next_managed_agent_deadline(), None);
            assert!(terminal.confirmed_hook_owner().is_none());
            assert!(terminal.persisted_agent_session.is_none());
            assert!(server.app.state.session_bookkeeping_dirty);
            assert!(!server.app.state.session_dirty);
            assert!(server.app.session_save_deadline.is_some());
            let events = server.app.event_hub.events_after(sequence);
            assert_eq!(events.len(), 1);
            assert_eq!(
                events[0].1.event,
                crate::api::schema::EventKind::PaneUpdated
            );
            assert!(
                matches!(&events[0].1.data, crate::api::schema::EventData::PaneUpdated { pane }
            if pane.terminal_id == terminal_id.to_string())
            );
            // Inspect scheduling without starting background persistence at synthetic time.
            server.app.session_save_deadline = None;
            server.app.no_session = true;
            server.app.state.session_dirty = false;
            let after = server.app.event_hub.current_sequence();
            assert!(!server.handle_scheduled_tasks_headless(settle, geometry_dirty));
            assert_eq!(
                server
                    .app
                    .next_headless_loop_deadline_with_git_refresh(settle, false, false),
                None
            );
            assert!(!server.app.state.session_dirty);
            assert!(server.app.event_hub.events_after(after).is_empty());
        }
    }

    #[tokio::test]
    async fn b3_headless_status_deadline_advances_without_dropping_managed_timer_work() {
        let mut server = test_headless_server();
        server.app.configure_tab_bar_status(
            &[crate::config::TabBarRightEntryConfig::Command {
                command: "printf headless-ready".into(),
                interval_seconds: 5,
                timeout_seconds: 2,
            }],
            " ",
        );
        let due = server
            .app
            .next_tab_bar_status_deadline()
            .expect("status deadline");
        assert_eq!(
            server
                .app
                .next_headless_loop_deadline_with_git_refresh(due, false, false),
            Some(due)
        );

        assert!(!server.handle_scheduled_tasks_headless(due, false));
        assert!(server
            .app
            .next_headless_loop_deadline_with_git_refresh(due, false, false)
            .is_none_or(|next| next > due));

        let event = tokio::time::timeout(Duration::from_secs(3), server.app.event_rx.recv())
            .await
            .expect("status command timed out")
            .expect("status event channel closed");
        assert!(server.handle_internal_event_with_forwarding(event));
        assert!(server
            .app
            .next_tab_bar_status_deadline()
            .is_some_and(|next| next > due));
        assert!(!server.handle_scheduled_tasks_headless(due, false));

        // The fork-owned M8-39 timer stays in the same deadline list and is
        // still consumed by the same scheduled-work function.
        let managed_now = Instant::now();
        let managed_due = managed_now + Duration::from_secs(3);
        let (mut fixture, terminal_id) = m839a_managed_headless_fixture(managed_now, true);
        let managed = fixture.server.as_mut().expect("managed fixture server");
        assert_eq!(
            managed
                .app
                .next_headless_loop_deadline_with_git_refresh(managed_now, false, false),
            Some(managed_due)
        );
        assert!(managed.handle_scheduled_tasks_headless(managed_due, false));
        assert!(managed.app.state.terminals[&terminal_id].managed_agent_interactive_ready());
    }

    #[test]
    fn working_animation_scheduled_impact_stays_distinct_from_full_work() {
        use crate::app::state::WorkingAnimationDemand;

        let mut server = test_headless_server();
        let now = Instant::now();
        server.app.rendered_animation_demand = WorkingAnimationDemand::SIDEBAR;
        server.app.sync_animation_timer(now);
        let due = now + crate::app::WORKING_ANIMATION_INTERVAL;

        assert_eq!(
            server.handle_scheduled_tasks_headless_with_impact(due, false),
            ScheduledRenderImpact::Animation
        );
        assert_eq!(server.app.state.spinner_tick, 8);
        let request = server.app.render_dirty.take();
        assert!(request.animation);
        assert!(!request.generic);

        server.app.config_diagnostic_deadline = Some(due + crate::app::WORKING_ANIMATION_INTERVAL);
        server.app.state.config_diagnostic = Some("expire".into());
        assert_eq!(
            server.handle_scheduled_tasks_headless_with_impact(
                due + crate::app::WORKING_ANIMATION_INTERVAL,
                false,
            ),
            ScheduledRenderImpact::Full
        );
    }

    #[test]
    fn m839a_headless_timer_consumes_settle_then_expires_without_agent_reads() {
        for geometry_dirty in [false, true] {
            let now = Instant::now();
            let settle = now + Duration::from_secs(3);
            let expiry = now + Duration::from_secs(30);
            let (mut fixture, terminal_id) = m839a_managed_headless_fixture(now, false);
            let server = fixture.server.as_mut().unwrap();
            let sequence = server.app.event_hub.current_sequence();
            assert!(server.handle_scheduled_tasks_headless(settle, geometry_dirty));
            let terminal = &server.app.state.terminals[&terminal_id];
            assert!(terminal.managed_agent_launch_pending());
            assert!(!terminal.managed_agent_interactive_ready());
            assert_eq!(terminal.agent_name.as_deref(), Some("timer-agent"));
            assert_eq!(terminal.next_managed_agent_deadline(), Some(expiry));
            assert!(server.app.state.session_bookkeeping_dirty);
            assert!(!server.app.state.session_dirty);
            assert!(server.app.session_save_deadline.is_some());
            let events = server.app.event_hub.events_after(sequence);
            assert_eq!(events.len(), 1);
            assert_eq!(
                events[0].1.event,
                crate::api::schema::EventKind::PaneUpdated
            );
            assert!(
                matches!(&events[0].1.data, crate::api::schema::EventData::PaneUpdated { pane }
            if pane.terminal_id == terminal_id.to_string())
            );
            server.app.session_save_deadline = None;
            server.app.state.session_dirty = false;
            assert_eq!(
                server
                    .app
                    .next_headless_loop_deadline_with_git_refresh(settle, false, false),
                Some(expiry)
            );
            let after_settle = server.app.event_hub.current_sequence();
            assert!(!server.handle_scheduled_tasks_headless(
                expiry - Duration::from_millis(1),
                geometry_dirty
            ));
            assert!(server.app.event_hub.events_after(after_settle).is_empty());
            assert!(server.handle_scheduled_tasks_headless(expiry, geometry_dirty));
            let terminal = &server.app.state.terminals[&terminal_id];
            assert_eq!(terminal.agent_name, None);
            assert_eq!(terminal.managed_agent_kind(), None);
            assert_eq!(terminal.next_managed_agent_deadline(), None);
            assert_eq!(terminal.manual_label.as_deref(), Some("launch label"));
            assert!(terminal.confirmed_hook_owner().is_none());
            assert!(terminal.persisted_agent_session.is_none());
            assert!(server.app.state.session_bookkeeping_dirty);
            assert!(!server.app.state.session_dirty);
            assert!(server.app.session_save_deadline.is_some());
            let events = server.app.event_hub.events_after(after_settle);
            assert_eq!(events.len(), 1);
            assert_eq!(
                events[0].1.event,
                crate::api::schema::EventKind::PaneUpdated
            );
            assert!(
                matches!(&events[0].1.data, crate::api::schema::EventData::PaneUpdated { pane }
            if pane.terminal_id == terminal_id.to_string())
            );
            server.app.session_save_deadline = None;
            server.app.no_session = true;
            server.app.state.session_dirty = false;
            let after_expiry = server.app.event_hub.current_sequence();
            assert!(!server.handle_scheduled_tasks_headless(expiry, geometry_dirty));
            assert_eq!(
                server
                    .app
                    .next_headless_loop_deadline_with_git_refresh(expiry, false, false),
                None
            );
            assert!(!server.app.state.session_dirty);
            assert!(server.app.event_hub.events_after(after_expiry).is_empty());
        }
    }

    #[tokio::test]
    async fn m833_popup_visibility_and_direct_sources_survive_no_workspace() {
        let (mut server, _rx, _) = retained_test_server(b"tile");
        server.app.state.ensure_test_terminals();
        let (runtime, _input) = crate::terminal::TerminalRuntime::test_with_channel(40, 12);
        let (pane, terminal) = server.app.install_test_popup_runtime(runtime);
        for without_workspace in [false, true] {
            if without_workspace {
                server.app.state.workspaces.clear();
                server.app.state.active = None;
            }
            assert!(server.app.state.app_surface_pane_ids().contains(&pane));
            server.app.state.assert_invariants_for_test();
            for mode in [
                ClientConnectionMode::App,
                ClientConnectionMode::TerminalAttach {
                    terminal_id: terminal.to_string(),
                },
            ] {
                server.clients.get_mut(&1).unwrap().mode = ClientConnectionMode::TerminalPending;
                let _ = server.app.render_dirty.take();
                server.sync_immediate_pty_sources();
                assert!(server.app.render_dirty.request_pty(pane));
                assert!(!server.has_pending_presentation_work(false));
                server.clients.get_mut(&1).unwrap().mode = mode;
                server.sync_immediate_pty_sources();
                assert!(
                    server.has_pending_presentation_work(false),
                    "without_workspace={without_workspace}"
                );
                assert!(server.pty_sources_visible_to_any_render_target(&HashSet::from([pane])));
            }
        }
        assert!(server.app.close_popup_pane());
        assert_eq!(server.app.state.mode, crate::app::Mode::Navigate);
        shutdown_test_runtimes(&mut server);
    }

    #[tokio::test]
    async fn m833_popup_render_geometry_cursor_and_sync_are_runtime_local() {
        let (mut server, _rx, _) = retained_test_server(b"tile-cursor");
        let runtime =
            crate::terminal::TerminalRuntime::test_with_screen_bytes(40, 12, b"\x1b[6 qPOPUP");
        let (_, terminal) = server.app.install_test_popup_runtime(runtime);
        for (width, height) in [(120, 40), (40, 24)] {
            let area = Rect::new(0, 0, width, height);
            let (buffer, cursor) =
                crate::server::render_stream::render_virtual_with_runtime_registry(
                    &mut server.app.state,
                    &server.app.terminal_runtimes,
                    area,
                    true,
                    crate::kitty_graphics::HostCellSize::default(),
                );
            let (outer, inner) =
                crate::ui::popup_pane_rects(&server.app.state, server.app.state.view.terminal_area)
                    .unwrap();
            assert!(outer.contains((inner.x, inner.y).into()));
            assert_eq!(buffer[(inner.x, inner.y)].symbol(), "P");
            assert_eq!(
                cursor.as_ref().map(|c| (c.x, c.y, c.visible)),
                Some((inner.x + 5, inner.y, true))
            );
            let runtime = server.app.terminal_runtimes.get(&terminal).unwrap();
            assert_eq!(runtime.current_size(), (inner.height, inner.width));
            runtime.test_process_pty_bytes(b"\x1b[?2026h\x1b[2;3H");
            let (_, cursor) = crate::server::render_stream::render_virtual_with_runtime_registry(
                &mut server.app.state,
                &server.app.terminal_runtimes,
                area,
                false,
                crate::kitty_graphics::HostCellSize::default(),
            );
            assert!(cursor.is_none());
            server
                .app
                .terminal_runtimes
                .get(&terminal)
                .unwrap()
                .test_process_pty_bytes(b"\x1b[?2026l\x1b[1;6H");
        }
        server
            .app
            .state
            .direct_attach_resize_locks
            .insert(terminal.clone());
        let size = server
            .app
            .terminal_runtimes
            .get(&terminal)
            .unwrap()
            .current_size();
        crate::ui::compute_view_with_runtime_registry(
            &mut server.app.state,
            &server.app.terminal_runtimes,
            Rect::new(0, 0, 160, 60),
        );
        assert_eq!(
            server
                .app
                .terminal_runtimes
                .get(&terminal)
                .unwrap()
                .current_size(),
            size
        );
        server.app.close_popup_pane();
        shutdown_test_runtimes(&mut server);
        for popup_screen in [b"\x1b[?25lHIDDEN".as_slice(), b"\x1b[?2026hSYNC".as_slice()] {
            let (mut server, _rx, _) = retained_test_server(b"TILE-CURSOR");
            let runtime =
                crate::terminal::TerminalRuntime::test_with_screen_bytes(40, 12, popup_screen);
            server.app.install_test_popup_runtime(runtime);
            crate::ui::compute_view_without_resizing_panes(
                &mut server.app.state,
                &server.app.terminal_runtimes,
                Rect::new(0, 0, 120, 40),
            );
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
            terminal
                .draw(|frame| {
                    crate::ui::render_with_runtime_registry(
                        &server.app.state,
                        &server.app.terminal_runtimes,
                        frame,
                    );
                })
                .unwrap();
            terminal.backend_mut().assert_cursor_position((0, 0));
            server.app.close_popup_pane();
            shutdown_test_runtimes(&mut server);
        }
        let (mut server, _rx, _) = retained_test_server(b"TILE-RESIZE");
        let runtime = crate::terminal::TerminalRuntime::test_with_screen_bytes(40, 12, b"POPUP");
        let (_, terminal) = server.app.install_test_popup_runtime(runtime);
        crate::ui::compute_view_with_runtime_registry(
            &mut server.app.state,
            &server.app.terminal_runtimes,
            Rect::new(0, 0, 120, 40),
        );
        let runtime = server.app.terminal_runtimes.get(&terminal).unwrap();
        let old_size = runtime.current_size();
        runtime.test_process_pty_bytes(b"\x1b[?2026h\x1b[2;3H");
        assert!(runtime.synchronized_output_active());
        let (_, cursor) = crate::server::render_stream::render_virtual_with_runtime_registry(
            &mut server.app.state,
            &server.app.terminal_runtimes,
            Rect::new(0, 0, 160, 60),
            true,
            crate::kitty_graphics::HostCellSize::default(),
        );
        assert_ne!(
            server
                .app
                .terminal_runtimes
                .get(&terminal)
                .unwrap()
                .current_size(),
            old_size
        );
        assert!(
            cursor.is_none(),
            "pre-resize popup synchronization must suppress this frame"
        );
        server.app.close_popup_pane();
        shutdown_test_runtimes(&mut server);
        for (width, height) in [(160, 60), (40, 24)] {
            let (mut server, _rx, _) = retained_test_server(b"TILE-MONO-RESIZE");
            let runtime =
                crate::terminal::TerminalRuntime::test_with_screen_bytes(40, 12, b"POPUP");
            let (_, terminal_id) = server.app.install_test_popup_runtime(runtime);
            crate::ui::compute_view_with_runtime_registry(
                &mut server.app.state,
                &server.app.terminal_runtimes,
                Rect::new(0, 0, 120, 40),
            );
            let runtime = server.app.terminal_runtimes.get(&terminal_id).unwrap();
            let old_size = runtime.current_size();
            runtime.test_process_pty_bytes(b"\x1b[?2026h\x1b[2;3H");
            assert!(runtime.synchronized_output_active());
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| {
                    crate::ui::compute_view_with_runtime_registry(
                        &mut server.app.state,
                        &server.app.terminal_runtimes,
                        frame.area(),
                    );
                    crate::ui::render_with_runtime_registry(
                        &server.app.state,
                        &server.app.terminal_runtimes,
                        frame,
                    );
                })
                .unwrap();
            assert_ne!(
                server
                    .app
                    .terminal_runtimes
                    .get(&terminal_id)
                    .unwrap()
                    .current_size(),
                old_size
            );
            terminal.backend_mut().assert_cursor_position((0, 0));
            server
                .app
                .terminal_runtimes
                .get(&terminal_id)
                .unwrap()
                .test_process_pty_bytes(b"\x1b[?2026l");
            terminal
                .draw(|frame| {
                    crate::ui::compute_view_with_runtime_registry(
                        &mut server.app.state,
                        &server.app.terminal_runtimes,
                        frame.area(),
                    );
                    crate::ui::render_with_runtime_registry(
                        &server.app.state,
                        &server.app.terminal_runtimes,
                        frame,
                    );
                })
                .unwrap();
            let (_, inner) =
                crate::ui::popup_pane_rects(&server.app.state, server.app.state.view.terminal_area)
                    .unwrap();
            let cursor = server
                .app
                .terminal_runtimes
                .get(&terminal_id)
                .unwrap()
                .cursor_state(inner, true)
                .unwrap();
            assert!(cursor.visible);
            terminal
                .backend_mut()
                .assert_cursor_position((cursor.x, cursor.y));
            server.app.close_popup_pane();
            shutdown_test_runtimes(&mut server);
        }
    }

    #[tokio::test]
    async fn m833_popup_hyperlinks_occlude_tile_metadata_only_inside_outer_rect() {
        let tile = b"\x1b]8;;https://tile.invalid\x1b\\TILE-LINK\x1b]8;;\x1b\\";
        let (mut server, _rx, pane) = retained_test_server(tile);
        crate::ui::compute_view_with_runtime_registry(
            &mut server.app.state,
            &server.app.terminal_runtimes,
            Rect::new(0, 0, 120, 40),
        );
        let runtime = crate::terminal::TerminalRuntime::test_with_screen_bytes(
            40,
            12,
            b"\x1b]8;;https://popup.invalid\x1b\\POPUP\x1b]8;;\x1b\\",
        );
        server.app.install_test_popup_runtime(runtime);
        crate::ui::compute_view_with_runtime_registry(
            &mut server.app.state,
            &server.app.terminal_runtimes,
            Rect::new(0, 0, 120, 40),
        );
        let (outer, inner) =
            crate::ui::popup_pane_rects(&server.app.state, server.app.state.view.terminal_area)
                .unwrap();
        let info = server
            .app
            .state
            .view
            .pane_infos
            .iter()
            .find(|info| info.id == pane)
            .unwrap();
        let local_x = outer.x - info.inner_rect.x + 1;
        let local_y = outer.y - info.inner_rect.y + 1;
        server.app.state.runtime_for_pane_in_workspace(&server.app.terminal_runtimes, 0, pane).unwrap()
            .test_process_pty_bytes(format!("\x1b[{local_y};{local_x}H\x1b]8;;https://covered.invalid\x1b\\HIDDEN\x1b]8;;\x1b\\").as_bytes());
        let links = crate::server::render_stream::visible_hyperlinks(
            &server.app.state,
            &server.app.terminal_runtimes,
        );
        assert!(links
            .iter()
            .any(|((x, y), _, url)| !outer.contains((*x, *y).into())
                && url == "https://tile.invalid"));
        assert!(!links
            .iter()
            .any(|(_, _, url)| url == "https://covered.invalid"));
        assert!(links.iter().any(
            |((x, y), _, url)| (*x, *y) == (inner.x, inner.y) && url == "https://popup.invalid"
        ));
        server.app.close_popup_pane();
        let links = crate::server::render_stream::visible_hyperlinks(
            &server.app.state,
            &server.app.terminal_runtimes,
        );
        assert!(links
            .iter()
            .any(|(_, _, url)| url == "https://covered.invalid"));
        assert!(!links
            .iter()
            .any(|(_, _, url)| url == "https://popup.invalid"));
        shutdown_test_runtimes(&mut server);
    }

    #[tokio::test]
    async fn m833_popup_does_not_bypass_observer_missing_or_stopping_input_fences() {
        let (mut server, _rx, _) = retained_test_server(b"tile");
        let (runtime, mut input) = crate::terminal::TerminalRuntime::test_with_channel(40, 12);
        server.app.install_test_popup_runtime(runtime);
        server.clients.insert(7, test_observer_client(1));
        for client_id in [7, 99] {
            assert!(!server.handle_server_event(ServerEvent::ClientInput {
                client_id,
                data: b"forbidden".to_vec()
            }));
            assert!(!server.handle_server_event(ServerEvent::ClientInputEvents {
                client_id,
                events: vec![crate::protocol::ClientInputEvent::TextCommit(
                    "forbidden".into()
                )],
            }));
            assert!(input.try_recv().is_err());
        }
        server.should_quit.store(true, Ordering::Release);
        assert!(!server.handle_server_event(ServerEvent::ClientInput {
            client_id: 1,
            data: b"stopping".to_vec()
        }));
        assert!(input.try_recv().is_err());
        server.should_quit.store(false, Ordering::Release);
        assert!(server.handle_server_event(ServerEvent::ClientInputEvents {
            client_id: 1,
            events: vec![crate::protocol::ClientInputEvent::TextCommit(
                "allowed".into()
            )],
        }));
        assert_eq!(input.try_recv().unwrap().as_ref(), b"allowed");
        server.app.close_popup_pane();
        shutdown_test_runtimes(&mut server);
    }

    #[tokio::test]
    async fn m833_popup_keeps_direct_terminal_frame_separate_from_app_surface() {
        let (mut server, rx, pane) = retained_test_server(
            b"\x1b[6 q\x1b]8;;https://direct.invalid\x1b\\DIRECT\x1b]8;;\x1b\\",
        );
        server.app.state.ensure_test_terminals();
        let terminal = server.app.state.workspaces[0]
            .terminal_id(pane)
            .unwrap()
            .clone();
        let runtime = server.app.state.workspaces[0]
            .test_runtimes
            .remove(&pane)
            .unwrap();
        server
            .app
            .terminal_runtimes
            .insert(terminal.clone(), runtime);
        server.clients.get_mut(&1).unwrap().mode = ClientConnectionMode::TerminalAttach {
            terminal_id: terminal.to_string(),
        };
        server.render_and_stream();
        let before = read_server_frame(rx.try_recv().unwrap());
        assert!(frame_text(&before).contains("DIRECT"));
        assert!(!before.hyperlinks.is_empty());
        let runtime = crate::terminal::TerminalRuntime::test_with_screen_bytes(40, 12, b"POPUP");
        server.app.install_test_popup_runtime(runtime);
        server.render_and_stream();
        assert_frame_data_eq(
            server.clients[&1].render_state.last_frame().unwrap(),
            &before,
        );
        assert!(
            rx.try_recv().is_err(),
            "unchanged direct frame should be deduplicated"
        );
        server.app.close_popup_pane();
        shutdown_test_runtimes(&mut server);
    }

    mod direct_graphics;
    mod pane_graphics;
    #[test]
    fn m832a_headless_cell_size_tracks_only_known_enabled_foreground_state() {
        let mut server = test_headless_server();
        let (writer, _control_rx, _render_rx) = test_client_writer();
        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize {
                    width_px: 11,
                    height_px: 22,
                },
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(writer),
            ),
        );
        server.foreground_client_id = Some(1);
        server.app.state.kitty_graphics_enabled = true;
        server.sync_foreground_client_state();
        assert_eq!(
            server.app.state.host_cell_size,
            crate::kitty_graphics::HostCellSize {
                width_px: 11,
                height_px: 22
            }
        );
        server.clients.get_mut(&1).unwrap().cell_size = crate::kitty_graphics::HostCellSize {
            width_px: 8,
            height_px: 16,
        };
        server.sync_foreground_client_state();
        assert_eq!(
            server.app.state.host_cell_size,
            crate::kitty_graphics::HostCellSize {
                width_px: 8,
                height_px: 16
            }
        );
        server.clients.get_mut(&1).unwrap().cell_size =
            crate::kitty_graphics::HostCellSize::default();
        server.sync_foreground_client_state();
        assert!(!server.app.state.host_cell_size.is_known());
        server.clients.get_mut(&1).unwrap().cell_size = crate::kitty_graphics::HostCellSize {
            width_px: 13,
            height_px: 26,
        };
        server.sync_foreground_client_state();
        assert_eq!(server.app.state.host_cell_size.width_px, 13);
        server.app.state.kitty_graphics_enabled = false;
        server.sync_foreground_client_state();
        assert!(!server.app.state.host_cell_size.is_known());
        server.app.state.kitty_graphics_enabled = true;
        server.sync_foreground_client_state();
        assert!(server.app.state.host_cell_size.is_known());
        server.foreground_client_id = None;
        server.sync_foreground_client_state();
        assert!(!server.app.state.host_cell_size.is_known());
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();
        assert!(server.app.state.host_cell_size.is_known());
        server.clients.remove(&1);
        server.sync_foreground_client_state();
        assert!(!server.app.state.host_cell_size.is_known());
    }

    #[tokio::test]
    async fn m832a_static_layer_uses_existing_full_frame_and_clear_path() {
        let (mut server, client_rx, pane) = retained_test_server(b"aaaa");
        server.app.state.kitty_graphics_enabled = true;
        server.clients.get_mut(&1).unwrap().cell_size = crate::kitty_graphics::HostCellSize {
            width_px: 10,
            height_px: 20,
        };
        let key = (
            pane,
            crate::api::schema::PANE_GRAPHICS_PRIMARY_LAYER_ID.to_owned(),
        );
        let host_image_id = server.app.pane_graphics.reserve_image_id(&key).unwrap();
        server.app.pane_graphics.slots.insert(
            key,
            crate::app::pane_graphics::Slot::test(
                host_image_id,
                Some(crate::app::pane_graphics::Layer::inline(
                    crate::api::schema::PaneGraphicsFormat::Rgba,
                    1,
                    1,
                    vec![1, 2, 3, 4],
                    crate::api::schema::PaneGraphicsPlacementParams {
                        grid_cols: 2,
                        grid_rows: 2,
                        ..Default::default()
                    },
                    0,
                )),
            ),
        );
        server.render_and_stream();
        let initial = read_server_frame(
            client_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("full frame with layer"),
        );
        let graphics = std::str::from_utf8(&initial.graphics).unwrap();
        assert!(graphics.contains("a=t,"));
        assert!(graphics.contains("a=p,"));
        assert!(initial.cells.iter().any(|cell| cell.symbol == "a"));
        assert!(!server.clients[&1].graphics_cache.is_empty());
        let workspace = &server.app.state.workspaces[0];
        let target = crate::workspace::public_pane_id_for_number(
            &workspace.id,
            workspace.public_pane_number(pane).unwrap(),
        );
        let request = serde_json::from_value(serde_json::json!({
            "id": "clear-static", "method": "pane.graphics.clear", "params": {"pane_id": target}}))
        .unwrap();
        let response: crate::api::schema::SuccessResponse =
            serde_json::from_str(&server.app.handle_api_request(request)).unwrap();
        assert!(matches!(
            response.result,
            crate::api::schema::ResponseResult::Ok {}
        ));
        server.render_and_stream();
        let cleared = read_server_frame(
            client_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("full frame with graphics deletion"),
        );
        assert!(std::str::from_utf8(&cleared.graphics)
            .unwrap()
            .contains("a=d,d=I,"));
        assert!(cleared.cells.iter().any(|cell| cell.symbol == "a"));
        assert!(server.clients[&1].graphics_cache.is_empty());
        shutdown_test_runtimes(&mut server);
    }

    use super::*;

    use crate::app::AppState;
    use crate::protocol::{CellData, CursorState, TerminalFrame};
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn retained_render_plan_covers_each_render_path() {
        assert_eq!(
            retained_render_plan(RetainedRenderInput {
                needs_full_render: true,
                animation: true,
                pty: PtyRenderState::Hidden,
            }),
            RetainedRenderPlan::Full
        );
        assert_eq!(
            retained_render_plan(RetainedRenderInput {
                needs_full_render: false,
                animation: false,
                pty: PtyRenderState::Clean,
            }),
            RetainedRenderPlan::Full
        );
        assert_eq!(
            retained_render_plan(RetainedRenderInput {
                needs_full_render: false,
                animation: false,
                pty: PtyRenderState::Visible,
            }),
            RetainedRenderPlan::Pty
        );
        assert_eq!(
            retained_render_plan(RetainedRenderInput {
                needs_full_render: false,
                animation: false,
                pty: PtyRenderState::Hidden,
            }),
            RetainedRenderPlan::HiddenPty
        );
        assert_eq!(
            retained_render_plan(RetainedRenderInput {
                needs_full_render: false,
                animation: true,
                pty: PtyRenderState::Clean,
            }),
            RetainedRenderPlan::Animation
        );
        assert_eq!(
            retained_render_plan(RetainedRenderInput {
                needs_full_render: false,
                animation: true,
                pty: PtyRenderState::Hidden,
            }),
            RetainedRenderPlan::Animation
        );
        assert_eq!(
            retained_render_plan(RetainedRenderInput {
                needs_full_render: false,
                animation: true,
                pty: PtyRenderState::Visible,
            }),
            RetainedRenderPlan::PtyAnimation
        );
        assert_eq!(
            retained_render_plan_with_graphics(
                RetainedRenderInput {
                    needs_full_render: false,
                    animation: true,
                    pty: PtyRenderState::Clean,
                },
                true,
            ),
            RetainedRenderPlan::Full
        );
    }

    struct M828aHeadlessFixture {
        server: Option<HeadlessServer>,
        directory: PathBuf,
    }

    impl Drop for M828aHeadlessFixture {
        fn drop(&mut self) {
            drop(self.server.take());
            let _ = fs::remove_dir(&self.directory);
        }
    }

    fn m828a_headless_fixture() -> M828aHeadlessFixture {
        let server = test_headless_server();
        let directory = server.client_socket_path.parent().unwrap().to_path_buf();
        M828aHeadlessFixture {
            server: Some(server),
            directory,
        }
    }

    fn m828a_workspace_snapshot(app: &mut crate::app::App) -> serde_json::Value {
        // Raw App dispatch intentionally bypasses the headless wrapper under test.
        let response = app.handle_api_request(api::schema::Request {
            id: "m828a-snapshot".into(),
            method: api::schema::Method::WorkspaceGet(api::schema::WorkspaceTarget {
                workspace_id: app.state.workspaces[0].id.clone(),
            }),
        });
        let value: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(value["result"]["type"], "workspace_info");
        value["result"]["workspace"].clone()
    }

    fn m828b_headless_pane_snapshot(app: &mut crate::app::App, target: &str) -> serde_json::Value {
        let request = serde_json::from_value(serde_json::json!({"id": "m828b-snapshot", "method": "pane.get", "params": {"pane_id": target}})).unwrap();
        let response: serde_json::Value =
            serde_json::from_str(&app.handle_api_request(request)).unwrap();
        assert_eq!(response["result"]["type"], "pane_info");
        response["result"]["pane"].clone()
    }

    #[tokio::test]
    async fn m828d2_headless_title_projection_reaches_configured_virtual_rows() {
        let source = "onboarding = false\n[ui.sidebar.agents]\nrows = [[\"agent\"], [\"terminal_title\"], [\"terminal_title_stripped\"]]\n";
        assert_eq!(
            source.parse::<toml::Value>().unwrap()["ui"]["sidebar"]["agents"]["rows"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        let config: crate::config::Config = toml::from_str(source).unwrap();
        assert!(!config.should_show_onboarding());
        let mut fixture = m828a_headless_fixture();
        let server = fixture.server.as_mut().unwrap();
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        server.app = crate::app::App::new(&config, true, None, rx, api::EventHub::default());
        let workspace = crate::workspace::Workspace::test_new("virtual-titles");
        let pane = workspace.tabs[0].root_pane;
        let terminal = workspace.terminal_id(pane).unwrap().clone();
        server.app.state.workspaces = vec![workspace];
        server.app.state.active = Some(0);
        server.app.state.mode = crate::app::Mode::Terminal;
        server.app.state.ensure_test_terminals();
        server
            .app
            .state
            .terminals
            .get_mut(&terminal)
            .unwrap()
            .detected_agent = Some(crate::detect::Agent::Claude);
        server.app.state.terminals.get_mut(&terminal).unwrap().state =
            crate::detect::AgentState::Working;
        server.app.terminal_runtimes.insert(
            terminal.clone(),
            crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b""),
        );
        assert_eq!(
            server.app.state.terminals[&terminal].effective_known_agent(),
            Some(crate::detect::Agent::Claude)
        );
        for (raw, emits) in [
            ("\u{25d0} VIRTUAL-TITLE", true),
            ("\u{25d1} VIRTUAL-TITLE", false),
        ] {
            server
                .app
                .terminal_runtimes
                .get(&terminal)
                .unwrap()
                .test_process_pty_bytes(format!("\x1b]2;{raw}\x07").as_bytes());
            server.app.render_dirty.request_terminal_title(pane);
            assert_eq!(
                server
                    .app
                    .terminal_runtimes
                    .get(&terminal)
                    .unwrap()
                    .agent_osc_title(),
                raw
            );
            let sequence = server.app.event_hub.current_sequence();
            let (respond_to, receiver) = std::sync::mpsc::channel();
            server.handle_api_request_with_shutdown_check_inner(api::ApiRequestMessage {
                mach_admission: None,
                request: serde_json::from_value(serde_json::json!({"id": "d2-virtual", "method": "pane.list", "params": {}})).unwrap(),
                respond_to, caller: api::ApiCaller::default(),
                response_write_complete: None,
            }, true);
            let response: serde_json::Value =
                serde_json::from_str(&receiver.recv_timeout(Duration::from_secs(1)).unwrap())
                    .unwrap();
            assert!(response.get("error").is_none(), "{response}");
            assert_eq!(response["result"]["panes"].as_array().unwrap().len(), 1);
            let info = &response["result"]["panes"][0];
            assert_eq!(info["terminal_title"], raw);
            assert_eq!(info["terminal_title_stripped"], "VIRTUAL-TITLE");
            assert_eq!(info["revision"], 1);
            let events: Vec<_> = server
                .app
                .event_hub
                .events_after(sequence)
                .into_iter()
                .map(|(_, event)| serde_json::to_value(event).unwrap())
                .collect();
            assert_eq!(
                events,
                if emits {
                    vec![
                        serde_json::json!({"event": "pane_updated", "data": {"type": "pane_updated", "pane": info}}),
                    ]
                } else {
                    Vec::new()
                }
            );
            let (buffer, _) = crate::server::render_stream::render_virtual_with_runtime_registry(
                &mut server.app.state,
                &server.app.terminal_runtimes,
                Rect::new(0, 0, 106, 34),
                true,
                crate::kitty_graphics::HostCellSize::default(),
            );
            let sidebar = server.app.state.view.sidebar_rect;
            assert!(sidebar.width > 0);
            let rows: Vec<String> = (sidebar.y..sidebar.bottom())
                .map(|y| {
                    (sidebar.x..sidebar.right())
                        .map(|x| buffer[(x, y)].symbol())
                        .collect()
                })
                .collect();
            assert!(
                rows.iter().any(|line| line.contains("claude")),
                "known agent is rendered"
            );
            assert!(
                rows.iter().any(|line| line.contains(raw)),
                "raw configured row: {rows:?}"
            );
            assert!(
                rows.iter()
                    .filter(|line| line.contains("VIRTUAL-TITLE"))
                    .count()
                    >= 2,
                "raw and stripped rows are separate: {rows:?}"
            );
        }
    }

    #[tokio::test]
    async fn headless_api_reads_latest_title_without_spinner_event_flooding() {
        let read = |server: &mut HeadlessServer| {
            let (respond_to, response_rx) = std::sync::mpsc::channel();
            let changed = server.handle_api_request_with_shutdown_check_inner(
                api::ApiRequestMessage {
                    mach_admission: None,
                    request: serde_json::from_value(serde_json::json!({
                        "id": "m828c-headless", "method": "pane.list", "params": {}
                    }))
                    .unwrap(),
                    respond_to,
                    caller: api::ApiCaller::default(),
                    response_write_complete: None,
                },
                true,
            );
            let response: serde_json::Value =
                serde_json::from_str(&response_rx.recv_timeout(Duration::from_secs(1)).unwrap())
                    .unwrap();
            assert_eq!(response["id"], "m828c-headless");
            (changed, response)
        };
        for (shutting_down, should_quit) in [(false, false), (true, false), (false, true)] {
            let mut fixture = m828a_headless_fixture();
            let server = fixture.server.as_mut().unwrap();
            let workspace = crate::workspace::Workspace::test_new("title observation");
            let pane = workspace.tabs[0].root_pane;
            let terminal = workspace.terminal_id(pane).cloned().unwrap();
            server.app.state.workspaces = vec![workspace];
            server.app.state.active = Some(0);
            server.app.state.ensure_test_terminals();
            server.app.terminal_runtimes.insert(
                terminal.clone(),
                crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b""),
            );
            let runtime = server.app.terminal_runtimes.get(&terminal).unwrap();
            runtime.test_process_pty_bytes(b"\x1b]2;pending-title\x07");
            assert_eq!(runtime.agent_osc_title(), "pending-title");
            assert_eq!(server.app.state.terminals[&terminal].revision, 0);
            server.shutting_down = shutting_down;
            server.should_quit.store(should_quit, Ordering::Release);
            if shutting_down || should_quit {
                let sequence = server.app.event_hub.current_sequence();
                let (changed, response) = read(server);
                assert!(!changed);
                assert_eq!(response["error"]["code"], "server_unavailable");
                assert_eq!(server.app.state.terminals[&terminal].revision, 0);
                assert!(server.app.event_hub.events_after(sequence).is_empty());
                continue;
            }
            for (raw, stripped, revision, emits) in [
                ("\u{25d0} compiling", Some("compiling"), 1, true),
                ("\u{25d1} compiling", Some("compiling"), 1, false),
                ("finished", Some("finished"), 2, true),
                ("", None, 3, true),
            ] {
                server
                    .app
                    .terminal_runtimes
                    .get(&terminal)
                    .unwrap()
                    .test_process_pty_bytes(format!("\x1b]2;{raw}\x07").as_bytes());
                server.app.render_dirty.request_terminal_title(pane);
                let sequence = server.app.event_hub.current_sequence();
                let (_, response) = read(server);
                assert!(response.get("error").is_none(), "{response}");
                assert_eq!(response["result"]["panes"].as_array().unwrap().len(), 1);
                let info = &response["result"]["panes"][0];
                assert_eq!(
                    info["terminal_title"].as_str(),
                    (!raw.is_empty()).then_some(raw)
                );
                assert_eq!(info["terminal_title_stripped"].as_str(), stripped);
                assert_eq!(info["revision"], revision);
                let events: Vec<_> = server
                    .app
                    .event_hub
                    .events_after(sequence)
                    .into_iter()
                    .map(|(_, event)| serde_json::to_value(event).unwrap())
                    .collect();
                let expected = if emits {
                    vec![serde_json::json!({
                        "event": "pane_updated", "data": {"type": "pane_updated", "pane": info}
                    })]
                } else {
                    Vec::new()
                };
                assert_eq!(events, expected, "raw={raw:?}");
            }
        }
    }

    #[test]
    fn m828b_headless_api_read_expires_pane_tokens_after_shutdown_guard() {
        for (shutting_down, should_quit) in [(false, false), (true, false), (false, true)] {
            let mut fixture = m828a_headless_fixture();
            let server = fixture.server.as_mut().unwrap();
            server.app.state.workspaces =
                vec![crate::workspace::Workspace::test_new("pane tokens")];
            server.app.state.active = Some(0);
            server.app.state.ensure_test_terminals();
            let target = format!("{}:p1", server.app.state.workspaces[0].id);
            let report = serde_json::from_value(serde_json::json!({"id": "m828b-seed", "method": "pane.report_metadata",
                "params": {"pane_id": target, "source": "user:headless", "title": "due", "ttl_ms": 20, "tokens": {"status": "due"}}})).unwrap();
            let response: serde_json::Value =
                serde_json::from_str(&server.app.handle_api_request(report)).unwrap();
            assert_eq!(response["result"]["type"], "ok");
            assert_eq!(
                m828b_headless_pane_snapshot(&mut server.app, &target)["tokens"]["status"],
                "due"
            );
            let deadline = server.app.agent_metadata_deadline.expect("pane deadline");
            let limit = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline {
                assert!(Instant::now() < limit, "pane deadline wait exceeded bound");
                std::thread::sleep(Duration::from_millis(1));
            }
            let before = m828b_headless_pane_snapshot(&mut server.app, &target);
            assert_eq!(before["tokens"]["status"], "due");
            let sequence = server.app.event_hub.current_sequence();
            server.shutting_down = shutting_down;
            server.should_quit.store(should_quit, Ordering::Release);
            let (respond_to, response_rx) = std::sync::mpsc::channel();
            let changed = server.handle_api_request_with_shutdown_check_inner(api::ApiRequestMessage {
                mach_admission: None,
                request: serde_json::from_value(serde_json::json!({"id": "m828b-read", "method": "pane.get", "params": {"pane_id": target}})).unwrap(),
                respond_to,
                caller: api::ApiCaller::default(),
                response_write_complete: None,
            }, true);
            let response: serde_json::Value =
                serde_json::from_str(&response_rx.recv_timeout(Duration::from_secs(1)).unwrap())
                    .unwrap();
            assert_eq!(response["id"], "m828b-read");
            if shutting_down || should_quit {
                assert!(!changed);
                assert_eq!(response["error"]["code"], "server_unavailable");
                assert_eq!(
                    m828b_headless_pane_snapshot(&mut server.app, &target),
                    before
                );
                assert_eq!(server.app.agent_metadata_deadline, Some(deadline));
                assert!(server.app.event_hub.events_after(sequence).is_empty());
            } else {
                assert!(changed);
                assert_eq!(response["result"]["type"], "pane_info");
                assert!(
                    response["result"]["pane"].get("tokens").is_none(),
                    "{response}"
                );
                assert_eq!(
                    response["result"]["pane"]["revision"].as_u64(),
                    Some(before["revision"].as_u64().unwrap() + 1)
                );
                assert_eq!(server.app.agent_metadata_deadline, None);
                let updates = server
                    .app
                    .event_hub
                    .events_after(sequence)
                    .into_iter()
                    .map(|(_, event)| serde_json::to_value(event).unwrap())
                    .filter(|event| event["event"] == "pane_updated")
                    .collect::<Vec<_>>();
                assert_eq!(
                    updates,
                    vec![
                        serde_json::json!({"event": "pane_updated", "data": {"type": "pane_updated", "pane": response["result"]["pane"]}})
                    ]
                );
            }
        }
    }

    #[test]
    fn m828a_headless_scheduled_expiry_removes_workspace_tokens() {
        let mut fixture = m828a_headless_fixture();
        let server = fixture.server.as_mut().unwrap();
        server.app.state.workspaces =
            vec![crate::workspace::Workspace::test_new("scheduled tokens")];
        server.app.state.active = Some(0);
        let report = serde_json::from_value(serde_json::json!({
            "id": "scheduled", "method": "workspace.report_metadata", "params": {
                "workspace_id": server.app.state.workspaces[0].id, "source": "user:build",
                "ttl_ms": 20, "seq": 0, "tokens": {"status": "due"}
            }
        }))
        .unwrap();
        let response: serde_json::Value =
            serde_json::from_str(&server.app.handle_api_request(report)).unwrap();
        assert_eq!(response["result"]["type"], "ok");
        assert_eq!(
            m828a_workspace_snapshot(&mut server.app)["tokens"]["status"],
            "due"
        );
        let deadline = server
            .app
            .agent_metadata_deadline
            .expect("workspace deadline");
        let start = server.app.event_hub.current_sequence();
        server.handle_scheduled_tasks_headless(deadline, false);
        let workspace = m828a_workspace_snapshot(&mut server.app);
        assert!(
            workspace.get("tokens").is_none(),
            "expired snapshot: {workspace}"
        );
        assert!(server.app.state.workspaces[0]
            .metadata_tokens
            .values()
            .is_empty());
        assert_eq!(
            server.app.state.workspaces[0].metadata_token_sequences["user:build"],
            0
        );
        assert_eq!(server.app.agent_metadata_deadline, None);
        let events = server
            .app
            .event_hub
            .events_after(start)
            .into_iter()
            .map(|(_, event)| serde_json::to_value(event).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            events,
            vec![serde_json::json!({
                "event": "workspace_metadata_updated", "data": {
                    "type": "workspace_metadata_updated", "workspace": workspace
                }
            })]
        );
        let after = server.app.event_hub.current_sequence();
        assert!(!server.handle_scheduled_tasks_headless(deadline, false));
        assert!(server.app.event_hub.events_after(after).is_empty());
    }

    #[test]
    fn m828a_headless_api_read_expires_tokens_after_shutdown_guard() {
        for shutting_down in [false, true] {
            let mut fixture = m828a_headless_fixture();
            let server = fixture.server.as_mut().unwrap();
            server.app.state.workspaces = vec![crate::workspace::Workspace::test_new("tokens")];
            server.app.state.active = Some(0);
            let workspace_id = server.app.state.workspaces[0].id.clone();
            let request = serde_json::from_value::<api::schema::Request>(serde_json::json!({
                "id": "m828a-headless-seed", "method": "workspace.report_metadata", "params": {
                    "workspace_id": workspace_id, "source": "user:runtime", "ttl_ms": 20,
                    "tokens": {"status": "due"}
                }
            }));
            assert!(
                request.is_ok(),
                "workspace report JSON refused: {request:?}"
            );
            let response: serde_json::Value =
                serde_json::from_str(&server.app.handle_api_request(request.unwrap())).unwrap();
            assert_eq!(response["result"]["type"], "ok");
            let deadline = server
                .app
                .agent_metadata_deadline
                .expect("workspace deadline");
            let limit = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline {
                assert!(
                    Instant::now() < limit,
                    "workspace deadline wait exceeded bound"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            let before = m828a_workspace_snapshot(&mut server.app);
            assert_eq!(before["tokens"]["status"], "due");
            let sequence = server.app.event_hub.current_sequence();
            server.shutting_down = shutting_down;
            let (respond_to, response_rx) = std::sync::mpsc::channel();
            let changed = server.handle_api_request_with_shutdown_check_inner(api::ApiRequestMessage {
                mach_admission: None,
                request: serde_json::from_value(serde_json::json!({
                    "id": "m828a-headless-read", "method": "workspace.get", "params": {"workspace_id": workspace_id}
                })).unwrap(),
                respond_to,
                caller: api::ApiCaller::default(),
                response_write_complete: None,
            }, true);
            let response: serde_json::Value =
                serde_json::from_str(&response_rx.recv_timeout(Duration::from_secs(1)).unwrap())
                    .unwrap();
            assert_eq!(response["id"], "m828a-headless-read");
            let events = server.app.event_hub.events_after(sequence);
            if shutting_down {
                assert!(!changed);
                assert_eq!(response["error"]["code"], "server_unavailable");
                assert_eq!(m828a_workspace_snapshot(&mut server.app), before);
                assert_eq!(server.app.agent_metadata_deadline, Some(deadline));
                assert!(events.is_empty());
            } else {
                assert_eq!(response["result"]["type"], "workspace_info");
                assert!(
                    response["result"]["workspace"].get("tokens").is_none(),
                    "{response}"
                );
                assert_eq!(server.app.agent_metadata_deadline, None);
                let events = events
                    .into_iter()
                    .map(|(_, event)| serde_json::to_value(event).unwrap())
                    .collect::<Vec<_>>();
                assert_eq!(
                    events,
                    vec![serde_json::json!({
                        "event": "workspace_metadata_updated", "data": {
                            "type": "workspace_metadata_updated", "workspace": response["result"]["workspace"]
                        }
                    })]
                );
            }
        }
    }

    fn test_headless_server() -> HeadlessServer {
        test_headless_server_with_event_hub(api::EventHub::default())
    }

    fn test_headless_server_with_event_hub(event_hub: api::EventHub) -> HeadlessServer {
        test_headless_server_with_event_hub_and_api_sender(event_hub).0
    }

    fn test_headless_server_with_api_sender() -> (HeadlessServer, api::ApiRequestSender) {
        test_headless_server_with_event_hub_and_api_sender(api::EventHub::default())
    }

    static NEXT_TEST_HEADLESS_SERVER_ID: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);

    fn test_headless_server_dir() -> PathBuf {
        std::env::temp_dir().join(format!(
            "hh-{}-{}",
            std::process::id(),
            NEXT_TEST_HEADLESS_SERVER_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ))
    }

    #[test]
    fn test_headless_server_dirs_are_unique_across_threads() {
        const THREADS: usize = 32;
        const PATHS_PER_THREAD: usize = 64;
        let barrier = Arc::new(std::sync::Barrier::new(THREADS));
        let handles: Vec<_> = (0..THREADS)
            .map(|_| {
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    (0..PATHS_PER_THREAD)
                        .map(|_| test_headless_server_dir())
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let paths: Vec<_> = handles
            .into_iter()
            .flat_map(|handle| handle.join().expect("path allocation thread"))
            .collect();
        let unique: HashSet<_> = paths.iter().collect();

        assert_eq!(paths.len(), THREADS * PATHS_PER_THREAD);
        assert_eq!(unique.len(), paths.len());
    }

    fn test_headless_server_with_event_hub_and_api_sender(
        event_hub: api::EventHub,
    ) -> (HeadlessServer, api::ApiRequestSender) {
        let config = crate::config::Config::default();
        let (api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = crate::app::App::new(&config, true, None, api_rx, event_hub);
        app.state.local_sound_playback = false;
        app.local_terminal_notifications = false;

        let dir = test_headless_server_dir();
        let _ = fs::create_dir_all(&dir);
        let socket_path = dir.join("client.sock");
        let _ = fs::remove_file(&socket_path);
        let listener = bind_local_listener(&socket_path).expect("bind test listener");
        let client_socket_identity =
            socket_file_identity(&socket_path).expect("test listener socket identity");
        listener
            .set_nonblocking(ListenerNonblockingMode::Accept)
            .expect("set listener nonblocking");
        let (server_event_tx, server_event_rx) = mpsc::channel(64);
        let server_keybindings = app_keybindings(&app);
        let headless_size = app.state.headless_size;

        let server = HeadlessServer {
            app,
            api_tx: None,
            api_server: None,
            client_listener: listener,
            client_socket_path: socket_path,
            client_socket_identity,
            clients: HashMap::new(),
            next_client_id: 1,
            foreground_client_id: None,
            sent_window_title: None,
            api_window_title: None,
            server_keybindings,
            server_config_diagnostic: None,
            server_config_diagnostic_without_keybindings: None,
            terminal_attach_owners: HashMap::new(),
            pending_alt_screen_reads: Vec::new(),
            deferred_alt_screen_reads: DeferredAltScreenRequests::default(),
            retained_animation_broken_clients: Vec::new(),
            alt_screen_target_resolution_count: std::cell::Cell::new(0),
            last_app_api_caller: std::cell::Cell::new(None),
            test_live_handoff_results: VecDeque::new(),
            next_activity_stamp: 1,
            headless_size,
            effective_size: headless_size,
            shutting_down: false,
            handoff_in_progress: false,
            pending_handoff_repaint_nudge: false,
            should_quit: Arc::new(AtomicBool::new(false)),
            server_event_rx,
            server_event_tx,
        };
        (server, api_tx)
    }

    fn shutdown_test_runtimes(server: &mut HeadlessServer) {
        for (_, runtime) in server.app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
    }

    #[test]
    fn a2_headless_checkpoint_keeps_single_agent_resume_intent() {
        assert_headless_agent_exit_checkpoint(false, false);
    }

    #[test]
    fn a2_headless_checkpoint_keeps_shell_then_agent_burst() {
        assert_headless_agent_exit_checkpoint(true, false);
    }

    #[tokio::test]
    async fn a2_headless_launch_respawn_keeps_checkpoint_on_shutdown() {
        assert_headless_agent_exit_checkpoint(false, true);
    }

    #[tokio::test]
    async fn a2_headless_launch_respawn_keeps_checkpoint_after_a_then_b_and_delayed_save() {
        assert_headless_agent_exit_checkpoint(true, true);
    }

    #[test]
    fn a2_r5_headless_timer_bookkeeping_preserves_saved_checkpoints() {
        assert_headless_bookkeeping_checkpoint(false, false);
    }

    #[test]
    fn a2_r5_headless_timer_bookkeeping_preserves_failed_checkpoints() {
        assert_headless_bookkeeping_checkpoint(true, false);
    }

    #[test]
    fn a2_r5_headless_timer_bookkeeping_still_yields_to_explicit_intent() {
        assert_headless_bookkeeping_checkpoint(true, true);
    }

    fn assert_headless_bookkeeping_checkpoint(failed: bool, newer_mutation: bool) {
        let _lock = crate::config::test_config_env_lock().lock().unwrap();
        let root = tempfile::tempdir().unwrap();
        struct RestoreEnv(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                for (key, value) in &self.0 {
                    match value {
                        Some(value) => std::env::set_var(key, value),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
        let _restore = RestoreEnv(
            ["XDG_CONFIG_HOME", "ZYNK_CONFIG_PATH", "ZYNK_SESSION"]
                .map(|key| (key, std::env::var_os(key)))
                .into(),
        );
        std::env::set_var("XDG_CONFIG_HOME", root.path());
        std::env::remove_var("ZYNK_CONFIG_PATH");
        std::env::remove_var("ZYNK_SESSION");
        let _registry =
            crate::persist::plugin_registry::set_test_registry_dir(root.path().join("registry"));
        for observed in [false, true] {
            for shutdown in [false, true] {
                let tick = Instant::now();
                let started = tick - Duration::from_secs(if observed { 3 } else { 30 });
                let (mut fixture, terminal_id) = m839a_managed_headless_fixture(started, observed);
                let server = fixture.server.as_mut().unwrap();
                server.app.state.workspaces[0].custom_name =
                    Some("headless-before-bookkeeping".into());
                let dying = server.app.state.workspaces[0]
                    .test_split(ratatui::layout::Direction::Horizontal);
                server.app.state.ensure_test_terminals();
                server.app.persist_pane_history = true;
                server.app.save_session_now();
                let expected = serde_json::to_value(crate::persist::load().unwrap()).unwrap();
                let path = crate::session::data_dir().join("session.json");
                if failed {
                    fs::remove_file(&path).unwrap();
                    fs::create_dir(&path).unwrap();
                }
                server.handle_internal_event_with_forwarding(AppEvent::PaneDied {
                    pane_id: dying,
                    exit_reason: crate::platform::ChildExitReason::Interrupted,
                });
                let retry = (
                    server.app.a2_r5_checkpoint_state_for_test().1,
                    server.app.session_save_deadline,
                );
                assert!(server.handle_scheduled_tasks_headless(tick, true));
                assert!(!server.app.state.terminals[&terminal_id].managed_agent_launch_pending());
                server.app.sync_session_save_schedule();
                if newer_mutation {
                    server.app.state.workspaces[0].custom_name =
                        Some("headless-explicit-intent".into());
                    server.app.state.mark_session_dirty();
                    server.app.sync_session_save_schedule();
                } else {
                    assert!(
                        server.app.a2_r5_checkpoint_state_for_test().0,
                        "headless settlement discarded the checkpoint"
                    );
                    assert!(!server.app.state.session_dirty);
                    assert_eq!(
                        (
                            server.app.a2_r5_checkpoint_state_for_test().1,
                            server.app.session_save_deadline
                        ),
                        retry,
                        "headless settlement reset the captured retry/deadline"
                    );
                }
                if failed {
                    fs::remove_dir(&path).unwrap();
                }
                if failed && !shutdown && !newer_mutation {
                    server.handle_scheduled_tasks_headless(
                        server.app.session_save_deadline.unwrap(),
                        true,
                    );
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while server
                        .app
                        .session_save_thread
                        .as_ref()
                        .is_some_and(|thread| !thread.is_finished())
                    {
                        assert!(
                            Instant::now() < deadline,
                            "owned checkpoint writer did not finish"
                        );
                        std::thread::yield_now();
                    }
                    server.handle_scheduled_tasks_headless(
                        server.app.session_save_deadline.unwrap(),
                        true,
                    );
                } else {
                    server.app.save_session_now();
                }
                let actual = crate::persist::load().unwrap();
                if newer_mutation {
                    assert_eq!(
                        actual.workspaces[0].custom_name.as_deref(),
                        Some("headless-explicit-intent")
                    );
                    assert_eq!(actual.workspaces[0].tabs[0].panes.len(), 1);
                } else {
                    assert_eq!(
                        serde_json::to_value(actual).unwrap(),
                        expected,
                        "headless settlement or shutdown saved the reduced layout"
                    );
                }
                assert!(server.app.session_save_thread.is_none());
            }
        }
    }

    fn assert_headless_agent_exit_checkpoint(burst: bool, respawn: bool) {
        let _lock = crate::config::test_config_env_lock().lock().unwrap();
        let root = tempfile::tempdir().unwrap();
        struct RestoreEnv(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                for (key, value) in &self.0 {
                    match value {
                        Some(value) => std::env::set_var(key, value),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
        let _restore = RestoreEnv(
            ["XDG_CONFIG_HOME", "ZYNK_CONFIG_PATH", "ZYNK_SESSION"]
                .map(|key| (key, std::env::var_os(key)))
                .into(),
        );
        std::env::set_var("XDG_CONFIG_HOME", root.path());
        std::env::remove_var("ZYNK_CONFIG_PATH");
        std::env::remove_var("ZYNK_SESSION");
        let _registry =
            crate::persist::plugin_registry::set_test_registry_dir(root.path().join("registry"));
        let mut server = test_headless_server();
        server.app.no_session = false;
        let mut workspace = crate::workspace::Workspace::test_new("confirmed-agent");
        workspace.identity_cwd = root.path().canonicalize().unwrap();
        let first = workspace.tabs[0].root_pane;
        let agent_pane = if burst {
            workspace.test_split(ratatui::layout::Direction::Horizontal)
        } else {
            first
        };
        server.app.state.workspaces = vec![workspace];
        server.app.state.active = Some(0);
        server.app.state.ensure_test_terminals();
        let terminal =
            &server.app.state.workspaces[0].tabs[0].panes[&agent_pane].attached_terminal_id;
        let terminal = server.app.state.terminals.get_mut(terminal).unwrap();
        terminal.restore_managed_agent("kept-agent".into(), crate::detect::Agent::Codex);
        terminal.seed_restored_agent_presentation(crate::detect::Agent::Codex);
        terminal.set_persisted_agent_session(crate::agent_resume::PersistedAgentSession {
            source: "zynk:codex".into(),
            agent: "codex".into(),
            session_ref: crate::agent_resume::AgentSessionRef::id(
                "11111111-1111-4111-8111-111111111111",
            )
            .unwrap(),
        });
        if respawn {
            terminal.launch_argv = Some(vec!["codex".into(), "--no-daemon".into()]);
            terminal.respawn_shell_on_exit = true;
            if burst {
                let id = server.app.state.workspaces[0].tabs[0].panes[&first]
                    .attached_terminal_id
                    .clone();
                let first_terminal = server.app.state.terminals.get_mut(&id).unwrap();
                first_terminal
                    .restore_managed_agent("kept-first-agent".into(), crate::detect::Agent::Codex);
                first_terminal.seed_restored_agent_presentation(crate::detect::Agent::Codex);
                first_terminal.launch_argv = Some(vec!["codex".into(), "--no-daemon".into()]);
                first_terminal.respawn_shell_on_exit = true;
                first_terminal.set_persisted_agent_session(
                    crate::agent_resume::PersistedAgentSession {
                        source: "zynk:codex".into(),
                        agent: "codex".into(),
                        session_ref: crate::agent_resume::AgentSessionRef::id(
                            "22222222-2222-4222-8222-222222222222",
                        )
                        .unwrap(),
                    },
                );
            }
        }
        if burst {
            server.handle_internal_event_with_forwarding(AppEvent::PaneDied {
                pane_id: first,
                exit_reason: crate::platform::ChildExitReason::Interrupted,
            });
        }
        server.handle_internal_event_with_forwarding(AppEvent::PaneDied {
            pane_id: agent_pane,
            exit_reason: crate::platform::ChildExitReason::Interrupted,
        });
        if respawn && burst {
            server.app.sync_session_save_schedule();
            server.app.start_background_session_save();
        }
        server.app.save_session_now();
        let snapshot = crate::persist::load().unwrap();
        let no_dead_authority = !respawn
            || server.app.state.terminals.values().all(|terminal| {
                terminal.hook_authority.is_none()
                    && terminal.hook_identity.is_none()
                    && terminal.persisted_agent_session.is_none()
            });
        shutdown_test_runtimes(&mut server);
        assert!(
            no_dead_authority,
            "headless shell respawn retained dead identity"
        );
        let panes = &snapshot.workspaces[0].tabs[0].panes;
        assert_eq!(panes.len(), if burst { 2 } else { 1 });
        if respawn && burst {
            assert!(
                panes
                    .values()
                    .any(|pane| pane.agent_name.as_deref() == Some("kept-first-agent")),
                "the second respawn replaced the first pre-removal checkpoint"
            );
        }
        let agent = panes
            .values()
            .find(|pane| pane.agent_name.as_deref() == Some("kept-agent"))
            .expect("headless checkpoint must precede managed-name clearing");
        assert_eq!(agent.managed_agent_kind.as_deref(), Some("codex"));
        assert_eq!(
            agent.agent_session.as_ref().unwrap().value,
            "11111111-1111-4111-8111-111111111111"
        );
    }

    fn read_server_message(bytes: Vec<u8>) -> ServerMessage {
        let mut cursor = std::io::Cursor::new(bytes);
        protocol::read_message(&mut cursor, MAX_FRAME_SIZE).expect("decode server message")
    }

    fn read_server_frame(bytes: Vec<u8>) -> FrameData {
        match read_server_message(bytes) {
            ServerMessage::Frame(frame) => frame,
            other => panic!("expected frame, got {other:?}"),
        }
    }

    fn read_server_terminal_frame(bytes: Vec<u8>) -> TerminalFrame {
        match read_server_message(bytes) {
            ServerMessage::Terminal(frame) => frame,
            other => panic!("expected terminal frame, got {other:?}"),
        }
    }

    fn decode_terminal_ansi_frames(frames: &[&TerminalFrame]) -> FrameData {
        let first = frames.first().expect("at least one terminal frame");
        let runtime = crate::terminal::TerminalRuntime::test_with_screen_bytes(
            first.width,
            first.height,
            b"",
        );
        for frame in frames {
            assert_eq!((frame.width, frame.height), (first.width, first.height));
            runtime.test_process_pty_bytes(&frame.bytes);
        }
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(
            first.width,
            first.height,
        ))
        .expect("terminal ANSI decoder backend");
        terminal
            .draw(|frame| runtime.render(frame, frame.area(), false))
            .expect("render decoded terminal ANSI state");
        FrameData::from_ratatui_buffer(terminal.backend().buffer(), None)
    }

    fn assert_visible_frame_cells_eq(actual: &FrameData, expected: &FrameData) {
        assert_eq!(
            (actual.width, actual.height),
            (expected.width, expected.height)
        );
        assert_eq!(actual.cells.len(), expected.cells.len());
        for (index, (actual_cell, expected_cell)) in
            actual.cells.iter().zip(expected.cells.iter()).enumerate()
        {
            assert!(
                cells_equivalent_for_frame_compare(
                    &actual.cells,
                    &expected.cells,
                    usize::from(actual.width),
                    index,
                    actual_cell,
                    expected_cell,
                ),
                "decoded terminal cell mismatch at index {index} (x={}, y={}): {actual_cell:?} != {expected_cell:?}",
                index % usize::from(actual.width),
                index / usize::from(actual.width),
            );
        }
    }

    fn frame_text(frame: &FrameData) -> String {
        frame
            .cells
            .chunks(usize::from(frame.width))
            .map(|row| {
                row.iter()
                    .map(|cell| cell.symbol.as_str())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn read_server_shutdown_reason(bytes: Vec<u8>) -> Option<String> {
        match read_server_message(bytes) {
            ServerMessage::ServerShutdown { reason } => reason,
            other => panic!("expected shutdown, got {other:?}"),
        }
    }

    #[test]
    fn default_headless_size_is_effective_without_clients() {
        let server = test_headless_server();

        assert_eq!(
            server.headless_size,
            (
                crate::config::DEFAULT_HEADLESS_COLS,
                crate::config::DEFAULT_HEADLESS_ROWS
            )
        );
        assert_eq!(server.effective_size, server.headless_size);
    }

    #[test]
    fn server_stop_interrupts_server_event_backlog() {
        let mut server = test_headless_server();
        for client_id in 1..=64 {
            server
                .server_event_tx
                .try_send(ServerEvent::ClientDisconnected { client_id })
                .unwrap();
        }

        server.should_quit.store(true, Ordering::Release);

        assert!(!server.drain_server_events());
        assert!(server.server_event_rx.try_recv().is_ok());
    }

    #[test]
    fn server_stop_interrupts_api_request_backlog() {
        let (mut server, api_tx) = test_headless_server_with_api_sender();
        for index in 0..3 {
            let (respond_to, _response_rx) = std::sync::mpsc::channel();
            api_tx
                .send(api::ApiRequestMessage {
                    mach_admission: None,
                    request: api::schema::Request {
                        id: format!("queued-{index}"),
                        method: api::schema::Method::WorkspaceList(
                            api::schema::EmptyParams::default(),
                        ),
                    },
                    respond_to,
                    caller: api::ApiCaller::default(),
                    response_write_complete: None,
                })
                .unwrap();
        }
        assert_eq!(server.app.api_rx.len(), 3);
        server.should_quit.store(true, Ordering::Release);

        assert!(!server.drain_api_requests_with_shutdown_check());
        assert_eq!(server.app.api_rx.len(), 3);
    }

    #[test]
    fn atomic_stop_after_server_event_dequeue_refuses_dispatch() {
        let mut server = test_headless_server();
        server.clients.insert(1, test_app_client(Some(true), 1));
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();
        let (writer, control_rx, _render_rx) = test_client_writer();
        server
            .server_event_tx
            .try_send(ServerEvent::ClientConnected {
                client_id: 94,
                cols: 80,
                rows: 24,
                cell_width_px: 0,
                cell_height_px: 0,
                render_encoding: RenderEncoding::SemanticFrame,
                keybindings: None,
                direct_attach_requested: false,
                direct_graphics: false,
                writer,
            })
            .expect("queue client event");

        assert!(!server.should_quit.load(Ordering::Acquire));
        let event = server.server_event_rx.try_recv().expect("dequeue event");
        server.should_quit.store(true, Ordering::Release);

        assert!(!server.handle_server_event(event));
        assert!(!server.clients.contains_key(&94));
        assert_eq!(server.clients.len(), 1);
        assert_eq!(server.foreground_client_id, Some(1));
        assert_eq!(server.app.state.outer_terminal_focus, Some(true));
        let reason = read_server_shutdown_reason(
            control_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("selected client receives shutdown"),
        );
        assert_eq!(reason.as_deref(), Some("server is shutting down"));
    }

    #[test]
    fn atomic_stop_after_api_dequeue_returns_server_unavailable() {
        let (mut server, api_tx) = test_headless_server_with_api_sender();
        server.app.state.toast_config.delivery = crate::config::ToastDelivery::Zynk;
        let (respond_to, response_rx) = std::sync::mpsc::channel();
        api_tx
            .send(api::ApiRequestMessage {
                mach_admission: None,
                request: api::schema::Request {
                    id: "post-dequeue-stop".into(),
                    method: api::schema::Method::NotificationShow(
                        api::schema::NotificationShowParams {
                            title: "must not dispatch".into(),
                            body: None,
                            position: None,
                            sound: api::schema::NotificationShowSound::None,
                        },
                    ),
                },
                respond_to,
                caller: api::ApiCaller::default(),
                response_write_complete: None,
            })
            .expect("queue API request");

        assert!(!server.should_quit.load(Ordering::Acquire));
        let request = server.app.api_rx.try_recv().expect("dequeue request");
        server.should_quit.store(true, Ordering::Release);

        assert!(!server.handle_api_request_with_shutdown_check(request));
        let response: serde_json::Value = serde_json::from_str(
            &response_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("post-stop request receives a response"),
        )
        .expect("valid JSON response");
        assert_eq!(response["id"], "post-dequeue-stop");
        assert_eq!(response["error"]["code"], "server_unavailable");
        assert!(server.app.state.toast.is_none());
        assert!(server.app.toast_deadline.is_none());
        assert!(server.app.state.workspaces.is_empty());
    }

    #[test]
    fn shutdown_rejects_the_api_requests_already_queued() {
        let (mut server, api_tx) = test_headless_server_with_api_sender();
        let mut responses = Vec::new();
        for index in 0..3 {
            let (respond_to, response_rx) = std::sync::mpsc::channel();
            api_tx
                .send(api::ApiRequestMessage {
                    mach_admission: None,
                    request: api::schema::Request {
                        id: format!("shutdown-{index}"),
                        method: api::schema::Method::WorkspaceList(
                            api::schema::EmptyParams::default(),
                        ),
                    },
                    respond_to,
                    caller: api::ApiCaller::default(),
                    response_write_complete: None,
                })
                .unwrap();
            responses.push(response_rx);
        }
        server.shutting_down = true;

        server.reject_queued_api_requests_for_shutdown();

        assert!(server.app.api_rx.is_empty());
        for response in responses {
            let response: serde_json::Value = serde_json::from_str(
                &response
                    .recv_timeout(Duration::from_millis(100))
                    .expect("queued request receives shutdown response"),
            )
            .unwrap();
            assert_eq!(response["error"]["code"], "server_unavailable");
        }
    }

    #[test]
    fn requested_shutdown_forwards_pending_internal_events_before_cleanup() {
        let mut server = test_headless_server();
        for index in 0..crate::app::APP_EVENT_CHANNEL_CAPACITY {
            server
                .app
                .event_tx
                .try_send(AppEvent::UpdateReady {
                    version: format!("7.17.{index}"),
                    install_command: "zynk install".into(),
                })
                .unwrap();
        }
        server.should_quit.store(true, Ordering::Release);

        assert!(server.begin_shutdown_if_requested());

        assert!(server.shutting_down);
        let expected = format!("7.17.{}", crate::app::APP_EVENT_CHANNEL_CAPACITY - 1);
        assert_eq!(
            server.app.state.update_available.as_deref(),
            Some(expected.as_str())
        );
        assert!(server.app.event_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn shutdown_rejects_queued_late_client_connections() {
        let mut server = test_headless_server();
        let (writer, control_rx, _render_rx) = test_client_writer();
        server
            .server_event_tx
            .try_send(ServerEvent::ClientConnected {
                client_id: 91,
                cols: 80,
                rows: 24,
                cell_width_px: 0,
                cell_height_px: 0,
                render_encoding: RenderEncoding::SemanticFrame,
                keybindings: None,
                direct_attach_requested: false,
                direct_graphics: false,
                writer,
            })
            .unwrap();

        server.reject_late_client_connections().await;

        let reason = read_server_shutdown_reason(
            control_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("late client receives shutdown"),
        );
        assert_eq!(reason.as_deref(), Some("server is shutting down"));
        assert!(server.server_event_rx.try_recv().is_err());
    }

    #[test]
    fn shutdown_forwards_internal_event_selected_at_stop_boundary() {
        let mut server = test_headless_server();

        server.settle_event_selected_at_stop_boundary(LoopEvent::Internal(AppEvent::UpdateReady {
            version: "7.17.selected".into(),
            install_command: "zynk install".into(),
        }));

        assert_eq!(
            server.app.state.update_available.as_deref(),
            Some("7.17.selected")
        );
    }

    #[test]
    fn shutdown_rejects_client_selected_at_stop_boundary() {
        let mut server = test_headless_server();
        let (writer, control_rx, _render_rx) = test_client_writer();

        server.settle_event_selected_at_stop_boundary(LoopEvent::ServerEvent(
            ServerEvent::ClientConnected {
                client_id: 93,
                cols: 80,
                rows: 24,
                cell_width_px: 0,
                cell_height_px: 0,
                render_encoding: RenderEncoding::SemanticFrame,
                keybindings: None,
                direct_attach_requested: false,
                direct_graphics: false,
                writer,
            },
        ));

        let reason = read_server_shutdown_reason(
            control_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("selected late client receives shutdown"),
        );
        assert_eq!(reason.as_deref(), Some("server is shutting down"));
        assert!(!server.clients.contains_key(&93));
    }

    #[tokio::test]
    async fn complete_shutdown_rejects_queued_api_and_late_client_connections() {
        let (mut server, api_tx) = test_headless_server_with_api_sender();
        let (respond_to, response_rx) = std::sync::mpsc::channel();
        api_tx
            .send(api::ApiRequestMessage {
                mach_admission: None,
                request: api::schema::Request {
                    id: "cleanup-api".into(),
                    method: api::schema::Method::WorkspaceList(api::schema::EmptyParams::default()),
                },
                respond_to,
                caller: api::ApiCaller::default(),
                response_write_complete: None,
            })
            .unwrap();
        let (writer, control_rx, _render_rx) = test_client_writer();
        server
            .server_event_tx
            .try_send(ServerEvent::ClientConnected {
                client_id: 92,
                cols: 80,
                rows: 24,
                cell_width_px: 0,
                cell_height_px: 0,
                render_encoding: RenderEncoding::SemanticFrame,
                keybindings: None,
                direct_attach_requested: false,
                direct_graphics: false,
                writer,
            })
            .unwrap();
        server.shutting_down = true;

        server.complete_shutdown().await.unwrap();

        let response: serde_json::Value = serde_json::from_str(
            &response_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("cleanup rejects queued API request"),
        )
        .unwrap();
        assert_eq!(response["error"]["code"], "server_unavailable");
        let reason = read_server_shutdown_reason(
            control_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("cleanup rejects queued late client"),
        );
        assert_eq!(reason.as_deref(), Some("server is shutting down"));
    }

    #[test]
    fn headless_api_request_drains_all_pending_internal_events_before_reading_state() {
        let mut server = test_headless_server();
        for i in 0..=crate::app::APP_EVENT_DRAIN_LIMIT {
            server
                .app
                .event_tx
                .try_send(AppEvent::UpdateReady {
                    version: format!("4.0.{i}"),
                    install_command: "zynk install".into(),
                })
                .unwrap();
        }

        let (respond_to, response_rx) = std::sync::mpsc::channel();
        assert!(
            server.handle_api_request_with_shutdown_check(api::ApiRequestMessage {
                mach_admission: None,
                request: api::schema::Request {
                    id: "headless_stop_after_events".into(),
                    method: api::schema::Method::ServerStop(api::schema::EmptyParams::default()),
                },
                respond_to,
                caller: api::ApiCaller::default(),
                response_write_complete: None,
            })
        );
        let response = response_rx
            .recv_timeout(Duration::from_millis(100))
            .unwrap();
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();

        assert_eq!(response["result"]["type"], "ok");
        let expected_version = format!("4.0.{}", crate::app::APP_EVENT_DRAIN_LIMIT);
        assert_eq!(
            server.app.state.update_available.as_deref(),
            Some(expected_version.as_str())
        );
        assert!(server.app.event_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn headless_deferred_workspace_create_uses_runtime_events() {
        let event_hub = api::EventHub::default();
        let mut server = test_headless_server_with_event_hub(event_hub.clone());

        server.app.state.request_new_workspace = true;

        assert!(server.handle_deferred_requests_headless());
        assert!(!server.app.state.request_new_workspace);
        assert_eq!(
            event_hub
                .events_after(0)
                .into_iter()
                .map(|(_, event)| event.event)
                .collect::<Vec<_>>(),
            vec![
                api::schema::EventKind::WorkspaceCreated,
                api::schema::EventKind::TabCreated,
                api::schema::EventKind::PaneCreated,
                api::schema::EventKind::LayoutUpdated,
            ]
        );
        shutdown_test_runtimes(&mut server);
    }

    #[tokio::test]
    async fn headless_workspace_create_helper_preserves_cwd_and_label() {
        let mut server = test_headless_server();
        let cwd = std::env::temp_dir();

        server
            .headless_workspace_create(
                "headless.workspace.helper_test",
                Some(cwd.display().to_string()),
                Some("ops".into()),
            )
            .unwrap();

        assert_eq!(server.app.state.workspaces.len(), 1);
        let workspace = &server.app.state.workspaces[0];
        assert_eq!(workspace.identity_cwd, cwd);
        assert_eq!(workspace.custom_name.as_deref(), Some("ops"));
        shutdown_test_runtimes(&mut server);
    }

    #[tokio::test]
    async fn headless_deferred_named_tab_create_uses_runtime_events() {
        let event_hub = api::EventHub::default();
        let mut server = test_headless_server_with_event_hub(event_hub.clone());
        server
            .app
            .create_workspace_with_options(std::env::temp_dir(), true)
            .unwrap();
        let after_setup = event_hub.current_sequence();

        server.app.state.request_new_tab = true;
        server.app.state.requested_new_tab_name = Some("ops".into());

        assert!(server.handle_deferred_requests_headless());
        assert!(!server.app.state.request_new_tab);
        assert_eq!(server.app.state.requested_new_tab_name, None);
        let events = event_hub.events_after(after_setup);
        assert_eq!(
            events
                .iter()
                .map(|(_, event)| event.event)
                .collect::<Vec<_>>(),
            vec![
                api::schema::EventKind::TabCreated,
                api::schema::EventKind::PaneCreated,
                api::schema::EventKind::LayoutUpdated,
            ]
        );
        let tab_created = events
            .iter()
            .find_map(|(_, event)| match &event.data {
                api::schema::EventData::TabCreated { tab } => Some(tab),
                _ => None,
            })
            .expect("tab created event");
        assert_eq!(tab_created.label, "ops");
        shutdown_test_runtimes(&mut server);
    }

    #[tokio::test]
    async fn headless_tab_create_helper_propagates_failure_and_label() {
        let mut server = test_headless_server();

        let error = server
            .headless_tab_create("headless.tab.helper_failure", Some("ops".into()))
            .unwrap_err();
        assert_eq!(error.code, "workspace_not_found");
        assert!(server.app.state.workspaces.is_empty());

        server
            .app
            .create_workspace_with_options(std::env::temp_dir(), true)
            .unwrap();
        server
            .headless_tab_create("headless.tab.helper_success", Some("ops".into()))
            .unwrap();

        let workspace = &server.app.state.workspaces[0];
        assert_eq!(workspace.tabs.len(), 2);
        assert_eq!(
            workspace.active_tab().unwrap().custom_name.as_deref(),
            Some("ops")
        );
        shutdown_test_runtimes(&mut server);
    }

    /// A deferred create dispatched by the server IS the workspace/tab creation, so it must run
    /// with `skip_default_workspace_for_request`. Otherwise a create that the API rejects falls
    /// through to the post-request `ensure_default_workspace()` fallback, which seeds a workspace
    /// nobody asked for and hides the failure.
    #[tokio::test]
    async fn headless_deferred_create_failure_does_not_seed_a_default_workspace() {
        let mut server = test_headless_server();
        let (client_tx, _client_control_rx, _client_rx) = test_client_writer();
        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(client_tx),
            ),
        );
        assert!(latest_app_client(&server.clients).is_some());
        assert!(server.app.state.workspaces.is_empty());
        // Out of onboarding, so `ensure_default_workspace()` is live and would fire if the
        // dispatch did not skip it.
        server.app.state.mode = app::Mode::Navigate;

        // `tab.create` with no active workspace is rejected by the API handler.
        server.app.state.request_new_tab = true;

        assert!(server.handle_deferred_requests_headless());
        assert!(!server.app.state.request_new_tab);
        assert!(
            server.app.state.workspaces.is_empty(),
            "a rejected deferred create must not fall through to ensure_default_workspace"
        );
        assert_eq!(server.app.terminal_runtimes.len(), 0);
        shutdown_test_runtimes(&mut server);
    }

    fn test_client_writer() -> (
        ClientWriter,
        std::sync::mpsc::Receiver<Vec<u8>>,
        std::sync::mpsc::Receiver<Vec<u8>>,
    ) {
        let (control_tx, control_rx) = std::sync::mpsc::channel();
        let (render_tx, render_rx) = std::sync::mpsc::sync_channel(1);
        (
            ClientWriter::test_channel(control_tx, render_tx),
            control_rx,
            render_rx,
        )
    }

    #[tokio::test]
    async fn focused_report_all_pane_updates_headless_client_keyboard_flags() {
        let mut server = test_headless_server();
        let (client_tx, client_control_rx, _client_rx) = test_client_writer();
        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(client_tx),
            ),
        );
        let popup_runtime =
            crate::terminal::TerminalRuntime::test_with_screen_bytes(40, 12, b"\x1b[>15u");
        server.app.install_test_popup_runtime(popup_runtime);

        server.stream_host_keyboard_enhancement_flags();

        assert!(matches!(
            read_server_message(
                client_control_rx
                    .recv_timeout(Duration::from_millis(100))
                    .expect("keyboard enhancement message")
            ),
            ServerMessage::KittyKeyboardReportAll { enabled: true }
        ));

        assert!(server.app.close_popup_pane());
        server.app.state.mode = crate::app::Mode::RenameWorkspace;
        server.stream_host_keyboard_enhancement_flags();
        assert!(matches!(
            read_server_message(
                client_control_rx
                    .recv_timeout(Duration::from_millis(100))
                    .expect("IME-compatible keyboard enhancement message")
            ),
            ServerMessage::KittyKeyboardReportAll { enabled: false }
        ));
    }

    #[derive(Clone, Copy, Debug)]
    enum SharedScrollProjection {
        Workspace,
        AgentPanel,
        Tab,
        MobileSwitcher,
    }

    impl SharedScrollProjection {
        fn seed(self, server: &mut HeadlessServer) {
            match self {
                Self::Workspace | Self::AgentPanel | Self::MobileSwitcher => {
                    server.app.state.workspaces = (0..24)
                        .map(|index| {
                            crate::workspace::Workspace::test_new(&format!("workspace-{index:02}"))
                        })
                        .collect();
                }
                Self::Tab => {
                    let mut workspace = crate::workspace::Workspace::test_new("tabs");
                    for index in 1..24 {
                        let label = format!("tab-{index:02}");
                        workspace.test_add_tab(Some(&label));
                    }
                    server.app.state.workspaces = vec![workspace];
                    server.app.state.tab_scroll_follow_active = false;
                }
            }
            server.app.state.active = Some(0);
            server.app.state.selected = 0;
            server.app.state.ensure_test_terminals();

            if matches!(self, Self::AgentPanel) {
                let pane_ids = server
                    .app
                    .state
                    .workspaces
                    .iter()
                    .map(|workspace| workspace.tabs[0].root_pane)
                    .collect::<Vec<_>>();
                for (index, pane_id) in pane_ids.into_iter().enumerate() {
                    assert!(server.handle_internal_event_with_forwarding(
                        AppEvent::HookStateReported {
                            pane_id,
                            source: format!("internal:m7-scroll-{index:02}"),
                            agent_label: "pi".into(),
                            state: crate::detect::AgentState::Idle,
                            message: None,
                            seq: Some(1),
                            session_ref: None,
                        }
                    ));
                }
            }
        }

        fn set(self, state: &mut AppState, value: usize) {
            match self {
                Self::Workspace => state.workspace_scroll = value,
                Self::AgentPanel => state.agent_panel_scroll = value,
                Self::Tab => state.tab_scroll = value,
                Self::MobileSwitcher => state.mobile_switcher_scroll = value,
            }
        }

        fn get(self, state: &AppState) -> usize {
            match self {
                Self::Workspace => state.workspace_scroll,
                Self::AgentPanel => state.agent_panel_scroll,
                Self::Tab => state.tab_scroll,
                Self::MobileSwitcher => state.mobile_switcher_scroll,
            }
        }
    }

    fn projected_scroll_value(
        projection: SharedScrollProjection,
        terminal_size: (u16, u16),
        is_foreground: bool,
        initial_scroll: usize,
    ) -> usize {
        let mut server = test_headless_server();
        server.app.state.mode = app::Mode::Navigate;
        server.app.state.sidebar_collapsed = false;
        projection.seed(&mut server);
        projection.set(&mut server.app.state, initial_scroll);

        let (client_tx, _client_control_rx, _client_rx) = test_client_writer();
        server.clients.insert(
            1,
            ClientConnection::new(
                terminal_size,
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(client_tx),
            ),
        );
        server.foreground_client_id = is_foreground.then_some(1);

        server.render_and_stream();
        projection.get(&server.app.state)
    }

    fn assert_background_projection_preserves_scroll(
        projection: SharedScrollProjection,
        foreground_size: (u16, u16),
        background_size: (u16, u16),
    ) {
        let foreground_scroll =
            projected_scroll_value(projection, foreground_size, true, usize::MAX);
        assert!(
            foreground_scroll > 0 && foreground_scroll < usize::MAX,
            "foreground projection must normalize {projection:?} to a usable nonzero offset, got {foreground_scroll}"
        );
        assert_eq!(
            projected_scroll_value(projection, background_size, false, foreground_scroll),
            foreground_scroll,
            "background projection must preserve foreground-owned {projection:?}"
        );
    }

    #[test]
    fn background_client_projection_preserves_workspace_scroll() {
        assert_eq!(
            projected_scroll_value(
                SharedScrollProjection::Workspace,
                (120, 40),
                false,
                usize::MAX,
            ),
            usize::MAX,
            "background desktop projection must not normalize foreground-owned workspace scroll"
        );
        let foreground_scroll = projected_scroll_value(
            SharedScrollProjection::Workspace,
            (120, 40),
            true,
            usize::MAX,
        );
        assert!(
            foreground_scroll > 0 && foreground_scroll < usize::MAX,
            "foreground desktop projection must normalize workspace scroll, got {foreground_scroll}"
        );
    }

    #[test]
    fn background_client_projection_preserves_agent_panel_scroll() {
        assert_background_projection_preserves_scroll(
            SharedScrollProjection::AgentPanel,
            (120, 20),
            (120, 64),
        );
    }

    #[test]
    fn background_client_projection_preserves_tab_scroll() {
        assert_background_projection_preserves_scroll(
            SharedScrollProjection::Tab,
            (80, 24),
            (240, 24),
        );
    }

    #[test]
    fn background_client_projection_preserves_mobile_switcher_scroll() {
        assert_background_projection_preserves_scroll(
            SharedScrollProjection::MobileSwitcher,
            (40, 10),
            (40, 48),
        );
    }

    #[test]
    fn agent_panel_workspace_change_resets_scroll_with_two_app_clients() {
        let mut server = test_headless_server();
        server.app.state.workspaces = ["first", "second"]
            .into_iter()
            .map(|label| {
                let mut workspace = crate::workspace::Workspace::test_new(label);
                for index in 1..20 {
                    workspace.test_add_tab(Some(&format!("agent-{index:02}")));
                }
                workspace
            })
            .collect();
        server.app.state.ensure_test_terminals();
        for terminal in server.app.state.terminals.values_mut() {
            terminal.set_detected_state(
                Some(crate::detect::Agent::Claude),
                crate::detect::AgentState::Idle,
            );
        }
        server.app.state.active = Some(0);
        server.app.state.selected = 0;
        server.app.state.agent_panel_scope = crate::app::state::AgentPanelScope::CurrentWorkspace;

        let desktop_rx =
            add_animation_test_client(&mut server, 1, (120, 40), RenderEncoding::SemanticFrame);
        let mobile_rx =
            add_animation_test_client(&mut server, 2, (44, 20), RenderEncoding::SemanticFrame);
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();
        server.render_and_stream();
        for receiver in [&desktop_rx, &mobile_rx] {
            receiver
                .recv_timeout(Duration::from_millis(100))
                .expect("initial client frame");
        }

        server.app.state.agent_panel_scroll = 7;
        server.app.state.active = Some(1);
        server.app.state.selected = 1;
        let expected_id = server.app.state.workspaces[1].id.clone();
        server.render_and_stream();

        assert_eq!(server.app.state.agent_panel_scroll, 0);
        assert_eq!(
            server
                .app
                .state
                .view
                .agent_panel_presented_workspace_id
                .as_ref(),
            Some(&expected_id)
        );
    }

    fn retained_test_server(
        initial_screen: &[u8],
    ) -> (
        HeadlessServer,
        std::sync::mpsc::Receiver<Vec<u8>>,
        crate::layout::PaneId,
    ) {
        let mut server = test_headless_server();
        let mut workspace = crate::workspace::Workspace::test_new("test");
        let pane_id = workspace.focused_pane_id().expect("focused pane");
        workspace.insert_test_runtime(
            pane_id,
            crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, initial_screen),
        );
        server.app.state.workspaces = vec![workspace];
        server.app.state.active = Some(0);
        server.app.state.selected = 0;
        server.app.state.mode = crate::app::Mode::Terminal;

        let (client_tx, _client_control_rx, client_rx) = test_client_writer();
        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(client_tx),
            ),
        );
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();
        server.resize_shared_runtime_to_effective_size();

        (server, client_rx, pane_id)
    }

    fn hidden_pty_visibility_test_server(
        client_sizes: &[(u16, u16)],
    ) -> (HeadlessServer, crate::layout::PaneId) {
        let mut server = test_headless_server();
        let mut workspace = crate::workspace::Workspace::test_new("test");
        let background_tab = workspace.test_add_tab(Some("background"));
        let background_pane = workspace.tabs[background_tab].root_pane;
        server.app.state.workspaces = vec![workspace];
        server.app.state.active = Some(0);
        server.app.state.selected = 0;
        server.app.state.mode = crate::app::Mode::Terminal;

        for (index, &terminal_size) in client_sizes.iter().enumerate() {
            let client_id = index as u64 + 1;
            let (client_tx, _client_control_rx, _client_rx) = test_client_writer();
            server.clients.insert(
                client_id,
                ClientConnection::new(
                    terminal_size,
                    crate::kitty_graphics::HostCellSize::default(),
                    crate::terminal_theme::TerminalTheme::default(),
                    None,
                    client_id,
                    RenderEncoding::SemanticFrame,
                    Some(client_tx),
                ),
            );
        }

        (server, background_pane)
    }

    fn assert_frame_data_eq(actual: &FrameData, expected: &FrameData) {
        assert_eq!(
            (actual.width, actual.height),
            (expected.width, expected.height)
        );
        assert_eq!(actual.cursor, expected.cursor, "cursor mismatch");
        assert_eq!(actual.hyperlinks, expected.hyperlinks, "hyperlink mismatch");
        assert_eq!(actual.graphics, expected.graphics, "graphics mismatch");
        assert_eq!(
            actual.cells.len(),
            expected.cells.len(),
            "cell length mismatch"
        );
        for (idx, (actual_cell, expected_cell)) in
            actual.cells.iter().zip(expected.cells.iter()).enumerate()
        {
            if cells_equivalent_for_frame_compare(
                &actual.cells,
                &expected.cells,
                usize::from(actual.width),
                idx,
                actual_cell,
                expected_cell,
            ) {
                continue;
            }
            assert_eq!(
                actual_cell,
                expected_cell,
                "cell mismatch at index {idx} (x={}, y={})",
                idx % usize::from(actual.width),
                idx / usize::from(actual.width),
            );
        }
    }

    fn set_first_test_pane_working(server: &mut HeadlessServer) {
        server.app.state.ensure_test_terminals();
        let pane_id = server.app.state.workspaces[0].tabs[0].root_pane;
        let terminal_id = server.app.state.workspaces[0].tabs[0].panes[&pane_id]
            .attached_terminal_id
            .clone();
        server
            .app
            .state
            .terminals
            .get_mut(&terminal_id)
            .expect("test terminal")
            .set_detected_state(
                Some(crate::detect::Agent::Claude),
                crate::detect::AgentState::Working,
            );
    }

    fn cached_shimmer_cell_count(client: &ClientConnection) -> usize {
        client
            .working_animation_cells
            .iter()
            .filter(|cell| {
                matches!(
                    cell.transition,
                    crate::server::render_stream::WorkingAnimationTransition::Shimmer { .. }
                )
            })
            .count()
    }

    fn working_animation_allocation_server(
        agent_count: usize,
        visible_pane_count: usize,
        client_count: usize,
    ) -> (HeadlessServer, Vec<std::sync::mpsc::Receiver<Vec<u8>>>) {
        assert!(agent_count >= visible_pane_count);
        assert!(visible_pane_count > 0);
        assert!(client_count > 0);
        let mut server = test_headless_server();
        let mut active_workspace = crate::workspace::Workspace::test_new("working-active");
        for _ in 1..visible_pane_count {
            active_workspace.test_split(ratatui::layout::Direction::Horizontal);
        }
        server.app.state.workspaces = vec![active_workspace];
        server
            .app
            .state
            .workspaces
            .extend((visible_pane_count..agent_count).map(|index| {
                crate::workspace::Workspace::test_new(&format!("working-background-{index}"))
            }));
        server.app.state.active = Some(0);
        server.app.state.selected = 0;
        server.app.state.mode = crate::app::Mode::Terminal;
        server.app.state.ensure_test_terminals();
        for terminal in server.app.state.terminals.values_mut() {
            terminal.set_detected_state(
                Some(crate::detect::Agent::Claude),
                crate::detect::AgentState::Working,
            );
        }

        let render_receivers = (1..=client_count)
            .map(|client_id| {
                add_animation_test_client(
                    &mut server,
                    client_id as u64,
                    (240, 80),
                    RenderEncoding::SemanticFrame,
                )
            })
            .collect();
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();
        server.resize_shared_runtime_to_effective_size();
        (server, render_receivers)
    }

    #[derive(Clone, Copy, Debug)]
    struct WorkingAnimationAllocationSample {
        agents: usize,
        visible_panes: usize,
        clients: usize,
        animated_cells: usize,
        shimmer_cells: usize,
        scheduler_allocations: usize,
        frame_ownership_allocations: usize,
        frames_sent: usize,
        serialized_bytes: usize,
        full_renders: usize,
        fallbacks: usize,
    }

    fn measure_working_animation_boundary_allocations(
        agent_count: usize,
        visible_pane_count: usize,
        client_count: usize,
        begin_count: fn(),
        end_count: fn() -> usize,
    ) -> WorkingAnimationAllocationSample {
        let (mut server, render_receivers) =
            working_animation_allocation_server(agent_count, visible_pane_count, client_count);
        server.app.git_refresh_in_flight = true;
        server.app.next_auto_update_check = None;
        server.app.next_agent_manifest_update_check = None;

        server.render_and_stream();
        assert_eq!(
            server.app.state.view.pane_infos.len(),
            visible_pane_count,
            "fixed geometry must show every allocation-probe pane"
        );
        for receiver in &render_receivers {
            receiver
                .recv_timeout(Duration::from_millis(100))
                .expect("allocation-probe full-render warm-up");
        }
        let first_deadline = server
            .app
            .next_animation_tick
            .expect("full render arms animation");
        assert_eq!(
            server.handle_scheduled_tasks_headless_with_impact(first_deadline, false),
            ScheduledRenderImpact::Animation
        );
        let first_request = server.app.render_dirty.take();
        assert!(first_request.animation);
        assert_eq!(
            retained_render_plan(RetainedRenderInput {
                needs_full_render: false,
                animation: first_request.animation,
                pty: PtyRenderState::Clean,
            }),
            RetainedRenderPlan::Animation
        );
        assert!(server.render_retained_animation_update_and_stream());
        for receiver in &render_receivers {
            receiver
                .recv_timeout(Duration::from_millis(100))
                .expect("allocation-probe first animation warm-up");
        }

        let animated_cells = server
            .clients
            .values()
            .map(|client| client.working_animation_cells.len())
            .sum();
        let shimmer_cells = server.clients.values().map(cached_shimmer_cell_count).sum();
        for client in server.clients.values() {
            assert!(
                !client.working_animation_cells.is_empty(),
                "every allocation-probe client needs animated cells"
            );
            let client_shimmer_cells = cached_shimmer_cell_count(client);
            assert!(
                client_shimmer_cells >= crate::ui::WORKING_LABEL_LEN
                    && client_shimmer_cells.is_multiple_of(crate::ui::WORKING_LABEL_LEN),
                "every measured allocation client needs complete visible working-label shimmer cells, got {client_shimmer_cells}"
            );
        }

        let mut expected_scheduler_allocations = None;
        let mut expected_frame_ownership_allocations = None;
        let mut frames_sent = 0usize;
        let mut serialized_bytes = 0usize;
        for tick_index in 0..16 {
            let deadline = server
                .app
                .next_animation_tick
                .expect("animation remains armed");
            let before_deadline = deadline
                .checked_sub(Duration::from_nanos(1))
                .expect("animation deadline has a predecessor");
            begin_count();
            let baseline_impact =
                server.handle_scheduled_tasks_headless_with_impact(before_deadline, false);
            let baseline_scheduler_allocations = end_count();
            begin_count();
            let impact = server.handle_scheduled_tasks_headless_with_impact(deadline, false);
            let scheduler_allocations = end_count();
            let request = server.app.render_dirty.take();
            let plan = retained_render_plan(RetainedRenderInput {
                needs_full_render: false,
                animation: request.animation,
                pty: PtyRenderState::Clean,
            });
            begin_count();
            let rendered = server.render_retained_animation_update_and_stream();
            let frame_ownership_allocations = end_count();
            for receiver in &render_receivers {
                let bytes = receiver
                    .recv_timeout(Duration::from_millis(100))
                    .expect("allocation-probe retained frame");
                frames_sent += 1;
                serialized_bytes += bytes.len();
            }

            assert_eq!(impact, ScheduledRenderImpact::Animation);
            assert_eq!(baseline_impact, ScheduledRenderImpact::None);
            assert_eq!(
                scheduler_allocations, baseline_scheduler_allocations,
                "animation scheduling added allocations at tick {tick_index}"
            );
            match expected_scheduler_allocations {
                Some(expected) => assert_eq!(scheduler_allocations, expected),
                None => expected_scheduler_allocations = Some(scheduler_allocations),
            }
            assert!(
                request.animation,
                "tick {tick_index} keeps animation origin"
            );
            assert!(
                !request.generic,
                "tick {tick_index} must not become generic"
            );
            assert_eq!(plan, RetainedRenderPlan::Animation);
            assert!(rendered, "tick {tick_index} retained render");
            assert!(
                frame_ownership_allocations > 0,
                "the per-client frame clone and send must be measured"
            );
            match expected_frame_ownership_allocations {
                Some(expected) => assert_eq!(frame_ownership_allocations, expected),
                None => expected_frame_ownership_allocations = Some(frame_ownership_allocations),
            }
        }
        assert_eq!(frames_sent, client_count * 16);

        let sample = WorkingAnimationAllocationSample {
            agents: agent_count,
            visible_panes: visible_pane_count,
            clients: client_count,
            animated_cells,
            shimmer_cells,
            scheduler_allocations: expected_scheduler_allocations.expect("scheduler sample"),
            frame_ownership_allocations: expected_frame_ownership_allocations
                .expect("frame ownership sample"),
            frames_sent,
            serialized_bytes,
            full_renders: 0,
            fallbacks: 0,
        };
        eprintln!(
            "working-animation-allocation geometry=240x80 agents={} panes={} clients={} cells={} shimmer_cells={} scheduler_allocations={} frame_ownership_allocations={} retained_frames={} full_renders={} fallbacks={} serialized_bytes={}",
            sample.agents,
            sample.visible_panes,
            sample.clients,
            sample.animated_cells,
            sample.shimmer_cells,
            sample.scheduler_allocations,
            sample.frame_ownership_allocations,
            sample.frames_sent,
            sample.full_renders,
            sample.fallbacks,
            sample.serialized_bytes,
        );
        sample
    }

    #[test]
    fn working_animation_boundary_only_allocates_for_per_client_frame_ownership() {
        let one = measure_working_animation_boundary_allocations(
            1,
            1,
            1,
            crate::test_alloc::begin,
            crate::test_alloc::end,
        );
        let fifteen = measure_working_animation_boundary_allocations(
            15,
            1,
            1,
            crate::test_alloc::begin,
            crate::test_alloc::end,
        );
        assert_eq!(
            one.frame_ownership_allocations,
            fifteen.frame_ownership_allocations
        );
        assert_eq!((one.agents, fifteen.agents), (1, 15));
        assert_eq!((one.frames_sent, fifteen.frames_sent), (16, 16));
    }

    #[test]
    fn working_animation_allocations_do_not_scale_with_visible_panes() {
        let one = measure_working_animation_boundary_allocations(
            15,
            1,
            1,
            crate::test_alloc::begin,
            crate::test_alloc::end,
        );
        let fifteen = measure_working_animation_boundary_allocations(
            15,
            15,
            1,
            crate::test_alloc::begin,
            crate::test_alloc::end,
        );
        assert_eq!(
            one.frame_ownership_allocations,
            fifteen.frame_ownership_allocations
        );
        assert_eq!((one.visible_panes, fifteen.visible_panes), (1, 15));
        assert_eq!((one.frames_sent, fifteen.frames_sent), (16, 16));
    }

    #[test]
    fn working_animation_allocations_scale_only_per_app_client_frame() {
        let one = measure_working_animation_boundary_allocations(
            1,
            1,
            1,
            crate::test_alloc::begin,
            crate::test_alloc::end,
        );
        let fifteen = measure_working_animation_boundary_allocations(
            1,
            1,
            15,
            crate::test_alloc::begin,
            crate::test_alloc::end,
        );
        assert_eq!(
            fifteen.frame_ownership_allocations % fifteen.clients,
            0,
            "fanout allocations must normalize exactly per App client"
        );
        assert_eq!(
            fifteen.frame_ownership_allocations / fifteen.clients,
            one.frame_ownership_allocations
        );
        assert_eq!((one.clients, fifteen.clients), (1, 15));
        assert_eq!((one.frames_sent, fifteen.frames_sent), (16, 240));
        assert_eq!(
            fifteen.serialized_bytes / fifteen.clients,
            one.serialized_bytes
        );
        assert_eq!(fifteen.serialized_bytes % fifteen.clients, 0);
    }

    #[tokio::test]
    async fn retained_animation_matches_same_tick_full_render() {
        let linked = b"\x1b]8;;https://example.com\x1b\\linked\x1b]8;;\x1b\\";
        let (mut retained_server, retained_rx, _) = retained_test_server(linked);
        let (mut full_server, full_rx, _) = retained_test_server(linked);
        set_first_test_pane_working(&mut retained_server);
        set_first_test_pane_working(&mut full_server);

        retained_server.render_and_stream();
        let _ = retained_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("retained baseline");
        full_server.render_and_stream();
        let _ = full_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("full baseline");

        retained_server.app.state.spinner_tick = crate::app::WORKING_ANIMATION_TICK_STEP;
        full_server.app.state.spinner_tick = crate::app::WORKING_ANIMATION_TICK_STEP;

        assert!(retained_server.render_retained_animation_update_and_stream());
        full_server.render_and_stream();

        let retained = read_server_frame(
            retained_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("retained animation frame"),
        );
        let full = read_server_frame(
            full_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("full animation frame"),
        );
        assert_frame_data_eq(&retained, &full);
        assert!(!retained.hyperlinks.is_empty());
    }

    #[tokio::test]
    async fn animation_cell_collection_requires_the_working_style() {
        let (mut server, _client_rx, _) = retained_test_server(b"idle");
        set_first_test_pane_working(&mut server);
        let area = Rect::new(0, 0, 120, 40);
        let (mut buffer, _) = crate::server::render_stream::render_virtual_with_runtime_registry(
            &mut server.app.state,
            &server.app.terminal_runtimes,
            area,
            true,
            crate::kitty_graphics::HostCellSize::default(),
        );
        let mut cells = Vec::new();
        assert!(
            crate::server::render_stream::collect_working_animation_cells(
                &mut server.app.state,
                &server.app.terminal_runtimes,
                &buffer,
                &mut cells,
            )
        );
        let target = *cells.first().expect("working animation cell");
        assert_eq!(
            buffer.content[target.index].fg,
            server.app.state.palette.yellow
        );

        buffer.content[target.index].set_fg(ratatui::style::Color::Red);
        cells.clear();
        assert!(
            crate::server::render_stream::collect_working_animation_cells(
                &mut server.app.state,
                &server.app.terminal_runtimes,
                &buffer,
                &mut cells,
            )
        );
        assert!(
            cells.iter().all(|cell| cell.index != target.index),
            "a pulse-shaped non-working cell entered the animation cache"
        );
    }

    fn add_animation_test_client(
        server: &mut HeadlessServer,
        client_id: u64,
        terminal_size: (u16, u16),
        encoding: RenderEncoding,
    ) -> std::sync::mpsc::Receiver<Vec<u8>> {
        let (writer, _control_rx, render_rx) = test_client_writer();
        server.clients.insert(
            client_id,
            ClientConnection::new(
                terminal_size,
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                client_id,
                encoding,
                Some(writer),
            ),
        );
        render_rx
    }

    #[tokio::test]
    async fn retained_animation_keeps_per_client_layout_for_mixed_sizes_and_encodings() {
        let (mut retained_server, retained_desktop_rx, _) = retained_test_server(b"linked");
        let (mut full_server, full_desktop_rx, _) = retained_test_server(b"linked");
        let retained_ansi_rx = add_animation_test_client(
            &mut retained_server,
            2,
            (80, 24),
            RenderEncoding::TerminalAnsi,
        );
        let full_ansi_rx =
            add_animation_test_client(&mut full_server, 2, (80, 24), RenderEncoding::TerminalAnsi);
        set_first_test_pane_working(&mut retained_server);
        set_first_test_pane_working(&mut full_server);

        retained_server.render_and_stream();
        full_server.render_and_stream();
        let _ = retained_desktop_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("retained desktop baseline");
        let retained_ansi_baseline = read_server_terminal_frame(
            retained_ansi_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("retained TerminalAnsi baseline"),
        );
        let _ = full_desktop_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("full desktop baseline");
        let full_ansi_baseline = read_server_terminal_frame(
            full_ansi_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("full TerminalAnsi baseline"),
        );
        assert_eq!(retained_ansi_baseline.seq, 1);
        assert_eq!(full_ansi_baseline.seq, 1);
        assert_eq!(
            (retained_ansi_baseline.width, retained_ansi_baseline.height),
            (80, 24)
        );
        assert_eq!(retained_ansi_baseline, full_ansi_baseline);
        assert!(retained_ansi_baseline.full);
        assert!(!retained_ansi_baseline.bytes.is_empty());
        assert!(!retained_server.clients[&1]
            .working_animation_cells
            .is_empty());
        assert!(!retained_server.clients[&2]
            .working_animation_cells
            .is_empty());
        assert_eq!(
            cached_shimmer_cell_count(&retained_server.clients[&2]),
            crate::ui::WORKING_LABEL_LEN,
            "the TerminalAnsi client must retain the visible working-label shimmer"
        );

        retained_server.app.state.spinner_tick = crate::app::WORKING_ANIMATION_TICK_STEP;
        full_server.app.state.spinner_tick = crate::app::WORKING_ANIMATION_TICK_STEP;
        assert!(retained_server.render_retained_animation_update_and_stream());
        full_server.render_and_stream();

        let retained_ansi_update = read_server_terminal_frame(
            retained_ansi_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("retained TerminalAnsi update"),
        );
        let full_ansi_update = read_server_terminal_frame(
            full_ansi_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("full-render TerminalAnsi update"),
        );
        assert_eq!(retained_ansi_update.seq, 2);
        assert_eq!(full_ansi_update.seq, 2);
        assert_eq!(
            (
                retained_ansi_update.width,
                retained_ansi_update.height,
                retained_ansi_update.full,
            ),
            (80, 24, false)
        );
        assert_eq!(
            (
                full_ansi_update.width,
                full_ansi_update.height,
                full_ansi_update.full,
            ),
            (80, 24, false)
        );
        assert!(!retained_ansi_update.bytes.is_empty());
        assert_eq!(retained_ansi_update.bytes, full_ansi_update.bytes);
        assert_ne!(
            retained_ansi_update.bytes, retained_ansi_baseline.bytes,
            "the retained update must not reuse stale baseline bytes"
        );

        for client_id in [1, 2] {
            assert_frame_data_eq(
                retained_server.clients[&client_id]
                    .render_state
                    .last_frame()
                    .expect("retained frame"),
                full_server.clients[&client_id]
                    .render_state
                    .last_frame()
                    .expect("full frame"),
            );
        }
        let decoded_retained =
            decode_terminal_ansi_frames(&[&retained_ansi_baseline, &retained_ansi_update]);
        let decoded_full = decode_terminal_ansi_frames(&[&full_ansi_baseline, &full_ansi_update]);
        assert_frame_data_eq(&decoded_retained, &decoded_full);
        assert_visible_frame_cells_eq(
            &decoded_retained,
            full_server.clients[&2]
                .render_state
                .last_frame()
                .expect("full TerminalAnsi semantic frame"),
        );
    }

    fn configure_mobile_clamped_animation_surface(server: &mut HeadlessServer) {
        for index in 1..24 {
            server.app.state.workspaces[0].test_add_tab(Some(&format!("agent-{index:02}")));
        }
        server.app.state.ensure_test_terminals();
        for terminal in server.app.state.terminals.values_mut() {
            terminal.set_detected_state(
                Some(crate::detect::Agent::Claude),
                crate::detect::AgentState::Working,
            );
        }
        server.app.state.mode = crate::app::Mode::Navigate;
        server.app.state.agent_panel_scope = crate::app::state::AgentPanelScope::CurrentWorkspace;
        server.app.state.mobile_switcher_scroll = usize::MAX;
    }

    #[tokio::test]
    async fn nonforeground_mobile_animation_uses_its_clamped_scroll_frame() {
        let (mut retained_server, retained_desktop_rx, _) = retained_test_server(b"desktop");
        let (mut full_server, full_desktop_rx, _) = retained_test_server(b"desktop");
        let retained_mobile_rx = add_animation_test_client(
            &mut retained_server,
            2,
            (44, 60),
            RenderEncoding::SemanticFrame,
        );
        let full_mobile_rx =
            add_animation_test_client(&mut full_server, 2, (44, 60), RenderEncoding::SemanticFrame);
        configure_mobile_clamped_animation_surface(&mut retained_server);
        configure_mobile_clamped_animation_surface(&mut full_server);

        retained_server.render_and_stream();
        full_server.render_and_stream();
        for receiver in [
            &retained_desktop_rx,
            &retained_mobile_rx,
            &full_desktop_rx,
            &full_mobile_rx,
        ] {
            receiver
                .recv_timeout(Duration::from_millis(100))
                .expect("mixed-client baseline");
        }
        assert!(
            !retained_server.clients[&2]
                .working_animation_cells
                .is_empty(),
            "the clamped mobile frame must cache visible working cells"
        );

        retained_server.app.state.spinner_tick = crate::app::WORKING_ANIMATION_TICK_STEP;
        full_server.app.state.spinner_tick = crate::app::WORKING_ANIMATION_TICK_STEP;
        assert!(retained_server.render_retained_animation_update_and_stream());
        full_server.render_and_stream();
        assert_frame_data_eq(
            retained_server.clients[&2]
                .render_state
                .last_frame()
                .expect("retained mobile frame"),
            full_server.clients[&2]
                .render_state
                .last_frame()
                .expect("full mobile frame"),
        );
    }

    #[tokio::test]
    async fn popup_cells_are_never_reclassified_as_working_animation() {
        let (mut retained_server, retained_rx, _) = retained_test_server(b"pane");
        let (mut full_server, full_rx, _) = retained_test_server(b"pane");
        set_first_test_pane_working(&mut retained_server);
        set_first_test_pane_working(&mut full_server);
        let popup_text = "◌".repeat(40 * 12);
        for server in [&mut retained_server, &mut full_server] {
            let runtime = crate::terminal::TerminalRuntime::test_with_screen_bytes(
                40,
                12,
                popup_text.as_bytes(),
            );
            server.app.install_test_popup_runtime(runtime);
            server.app.state.mode = crate::app::Mode::Navigator;
        }

        retained_server.render_and_stream();
        full_server.render_and_stream();
        retained_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("popup retained baseline");
        full_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("popup full baseline");
        retained_server.app.state.spinner_tick = crate::app::WORKING_ANIMATION_TICK_STEP;
        full_server.app.state.spinner_tick = crate::app::WORKING_ANIMATION_TICK_STEP;
        assert!(retained_server.render_retained_animation_update_and_stream());
        full_server.render_and_stream();
        assert_frame_data_eq(
            retained_server.clients[&1]
                .render_state
                .last_frame()
                .expect("retained popup frame"),
            full_server.clients[&1]
                .render_state
                .last_frame()
                .expect("full popup frame"),
        );
    }

    #[derive(Clone, Copy, Debug)]
    enum RetainedAnimationSurfaceCase {
        ExpandedDesktop,
        CollapsedDesktop,
        DesktopNavigate,
        Navigator,
        MobileHeader,
        MobileSwitcher,
        MobileNavigator,
    }

    fn configure_retained_animation_surface(
        server: &mut HeadlessServer,
        case: RetainedAnimationSurfaceCase,
    ) {
        match case {
            RetainedAnimationSurfaceCase::ExpandedDesktop => {
                // Symbols make this a shimmer-only surface: its working mark is static.
                server.app.state.status_indicators = crate::config::StatusIndicatorStyle::Symbols;
            }
            RetainedAnimationSurfaceCase::CollapsedDesktop => {
                server.app.state.sidebar_collapsed = true;
            }
            RetainedAnimationSurfaceCase::DesktopNavigate => {
                server.app.state.mode = crate::app::Mode::Navigate;
            }
            RetainedAnimationSurfaceCase::Navigator => {
                server.app.state.mode = crate::app::Mode::Navigator;
                server
                    .app
                    .state
                    .navigator
                    .expanded_workspaces
                    .insert(server.app.state.workspaces[0].id.clone());
            }
            RetainedAnimationSurfaceCase::MobileHeader => {
                server.clients.get_mut(&1).unwrap().terminal_size = (44, 20);
            }
            RetainedAnimationSurfaceCase::MobileSwitcher => {
                server.clients.get_mut(&1).unwrap().terminal_size = (44, 20);
                server.app.state.mode = crate::app::Mode::Navigate;
            }
            RetainedAnimationSurfaceCase::MobileNavigator => {
                server.clients.get_mut(&1).unwrap().terminal_size = (44, 20);
                server.app.state.mode = crate::app::Mode::Navigator;
            }
        }
    }

    #[tokio::test]
    async fn retained_animation_matches_full_render_for_every_animated_surface() {
        for case in [
            RetainedAnimationSurfaceCase::ExpandedDesktop,
            RetainedAnimationSurfaceCase::CollapsedDesktop,
            RetainedAnimationSurfaceCase::DesktopNavigate,
            RetainedAnimationSurfaceCase::Navigator,
            RetainedAnimationSurfaceCase::MobileHeader,
            RetainedAnimationSurfaceCase::MobileSwitcher,
            RetainedAnimationSurfaceCase::MobileNavigator,
        ] {
            let (mut retained_server, retained_rx, _) = retained_test_server(b"linked");
            let (mut full_server, full_rx, _) = retained_test_server(b"linked");
            set_first_test_pane_working(&mut retained_server);
            set_first_test_pane_working(&mut full_server);
            configure_retained_animation_surface(&mut retained_server, case);
            configure_retained_animation_surface(&mut full_server, case);

            retained_server.render_and_stream();
            full_server.render_and_stream();
            let _ = retained_rx
                .recv_timeout(Duration::from_millis(100))
                .unwrap_or_else(|error| panic!("{case:?} retained baseline: {error}"));
            let _ = full_rx
                .recv_timeout(Duration::from_millis(100))
                .unwrap_or_else(|error| panic!("{case:?} full baseline: {error}"));
            assert!(
                !retained_server.clients[&1]
                    .working_animation_cells
                    .is_empty(),
                "{case:?} should cache animated cells"
            );
            let shimmer_cells = retained_server.clients[&1]
                .working_animation_cells
                .iter()
                .filter(|cell| {
                    matches!(
                        cell.transition,
                        crate::server::render_stream::WorkingAnimationTransition::Shimmer { .. }
                    )
                })
                .count();
            match case {
                RetainedAnimationSurfaceCase::ExpandedDesktop
                | RetainedAnimationSurfaceCase::DesktopNavigate
                | RetainedAnimationSurfaceCase::Navigator
                | RetainedAnimationSurfaceCase::MobileSwitcher => assert_eq!(
                    shimmer_cells,
                    crate::ui::WORKING_LABEL_LEN,
                    "{case:?} should cache one visible working-label shimmer"
                ),
                RetainedAnimationSurfaceCase::CollapsedDesktop
                | RetainedAnimationSurfaceCase::MobileHeader
                | RetainedAnimationSurfaceCase::MobileNavigator => {
                    assert_eq!(shimmer_cells, 0, "{case:?} has no working state label")
                }
            }

            retained_server.app.state.spinner_tick = crate::app::WORKING_ANIMATION_TICK_STEP;
            full_server.app.state.spinner_tick = crate::app::WORKING_ANIMATION_TICK_STEP;
            assert!(
                retained_server.render_retained_animation_update_and_stream(),
                "{case:?} retained render"
            );
            full_server.render_and_stream();
            assert_frame_data_eq(
                retained_server.clients[&1]
                    .render_state
                    .last_frame()
                    .expect("retained frame"),
                full_server.clients[&1]
                    .render_state
                    .last_frame()
                    .expect("full frame"),
            );
        }
    }

    #[tokio::test]
    async fn offscreen_only_working_animation_tick_sends_no_frame() {
        let (mut server, client_rx, _) = retained_test_server(b"idle");
        server.clients.get_mut(&1).unwrap().terminal_size = (44, 12);
        server.app.state.mode = crate::app::Mode::Navigate;
        server.app.state.agent_panel_scope = crate::app::state::AgentPanelScope::AllWorkspaces;
        server
            .app
            .state
            .workspaces
            .push(crate::workspace::Workspace::test_new("working-offscreen"));
        server.app.state.ensure_test_terminals();
        let working_pane = server.app.state.workspaces[1].tabs[0].root_pane;
        let working_terminal = server.app.state.workspaces[1].tabs[0].panes[&working_pane]
            .attached_terminal_id
            .clone();
        server
            .app
            .state
            .terminals
            .get_mut(&working_terminal)
            .expect("offscreen terminal")
            .set_detected_state(
                Some(crate::detect::Agent::Claude),
                crate::detect::AgentState::Working,
            );
        server.app.state.mobile_switcher_scroll = usize::MAX;

        server.render_and_stream();
        let _ = client_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("baseline frame");
        assert_eq!(
            server.app.rendered_animation_demand,
            crate::app::state::WorkingAnimationDemand::NONE
        );
        assert!(server.clients[&1].working_animation_cells.is_empty());
        assert_eq!(server.app.next_animation_tick, None);

        let tick = server.app.state.spinner_tick;
        assert_eq!(
            server.handle_scheduled_tasks_headless_with_impact(
                Instant::now() + crate::app::WORKING_ANIMATION_INTERVAL,
                false,
            ),
            ScheduledRenderImpact::None
        );
        assert_eq!(server.app.state.spinner_tick, tick);
        assert!(client_rx.recv_timeout(Duration::from_millis(50)).is_err());
    }

    #[tokio::test]
    async fn retained_animation_rejects_an_invalid_cache_without_mutating_the_baseline() {
        let (mut server, client_rx, _) = retained_test_server(b"baseline");
        set_first_test_pane_working(&mut server);
        server.render_and_stream();
        let _ = client_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("baseline frame");
        let baseline = server.clients[&1]
            .render_state
            .last_frame()
            .expect("render baseline")
            .clone();

        server
            .clients
            .get_mut(&1)
            .unwrap()
            .working_animation_cache_valid = false;
        server.app.state.spinner_tick = crate::app::WORKING_ANIMATION_TICK_STEP;

        assert!(!server.render_retained_animation_update_and_stream());
        assert_eq!(
            server.clients[&1].render_state.last_frame(),
            Some(&baseline)
        );
        assert!(client_rx.recv_timeout(Duration::from_millis(50)).is_err());
    }

    #[tokio::test]
    async fn failed_full_frame_does_not_publish_uncommitted_animation_cells() {
        let (mut server, client_rx, _) = retained_test_server(b"baseline");
        set_first_test_pane_working(&mut server);
        server.render_and_stream();
        assert!(server.clients[&1].working_animation_cache_valid);
        assert!(!server.clients[&1].working_animation_cells.is_empty());

        server.app.state.spinner_tick = crate::app::WORKING_ANIMATION_TICK_STEP;
        server.render_and_stream();
        assert!(server.clients[&1].render_pending);
        assert!(!server.clients[&1].working_animation_cache_valid);
        assert!(server.clients[&1].working_animation_cells.is_empty());

        client_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("only the committed baseline frame is queued");
        assert!(client_rx.recv_timeout(Duration::from_millis(50)).is_err());
    }

    fn cells_equivalent_for_frame_compare(
        actual_cells: &[CellData],
        expected_cells: &[CellData],
        width: usize,
        idx: usize,
        actual: &CellData,
        expected: &CellData,
    ) -> bool {
        if actual == expected {
            return true;
        }
        if !cell_style_without_symbol_eq(actual, expected) {
            return false;
        }
        if !matches!(
            (actual.symbol.as_str(), expected.symbol.as_str()),
            ("", " ") | (" ", "")
        ) {
            return false;
        }
        covered_by_previous_wide_cell(actual_cells, width, idx)
            || covered_by_previous_wide_cell(expected_cells, width, idx)
    }

    fn cell_style_without_symbol_eq(a: &CellData, b: &CellData) -> bool {
        a.fg == b.fg
            && a.bg == b.bg
            && a.modifier == b.modifier
            && a.skip == b.skip
            && a.hyperlink == b.hyperlink
    }

    fn covered_by_previous_wide_cell(cells: &[CellData], width: usize, idx: usize) -> bool {
        if width == 0 || idx == 0 || idx.is_multiple_of(width) {
            return false;
        }
        frame_cell_display_width(&cells[idx - 1]) > 1
    }

    fn frame_cell_display_width(cell: &CellData) -> usize {
        if is_halfwidth_katakana_voiced_grapheme(&cell.symbol) {
            return 2;
        }
        cell.symbol.width()
    }

    fn is_halfwidth_katakana_voiced_grapheme(symbol: &str) -> bool {
        let mut chars = symbol.chars();
        let Some(base) = chars.next() else {
            return false;
        };
        let Some(mark) = chars.next() else {
            return false;
        };
        chars.next().is_none()
            && ('\u{ff66}'..='\u{ff9d}').contains(&base)
            && matches!(mark, '\u{ff9e}' | '\u{ff9f}')
    }

    fn frame_compare_cell(symbol: &str) -> CellData {
        CellData {
            symbol: symbol.into(),
            fg: 1,
            bg: 2,
            modifier: 3,
            skip: false,
            hyperlink: Some(4),
        }
    }

    #[test]
    fn frame_compare_halfwidth_katakana_classifier_has_exact_boundaries() {
        for symbol in ["ｦ\u{ff9e}", "ﾝ\u{ff9f}"] {
            assert!(is_halfwidth_katakana_voiced_grapheme(symbol), "{symbol:?}");
        }
        for symbol in ["", "ﾝ", "･\u{ff9e}", "ﾞ\u{ff9e}", "ﾝx", "ﾝ\u{ff9e}x"] {
            assert!(
                !is_halfwidth_katakana_voiced_grapheme(symbol),
                "{symbol:?} must not use the halfwidth voiced-kana exception"
            );
        }
    }

    #[test]
    fn frame_compare_empty_tail_equivalence_requires_style_and_same_row_wide_cell() {
        let empty = frame_compare_cell("");
        let space = frame_compare_cell(" ");
        let halfwidth = frame_compare_cell("ｶ\u{ff9e}");
        let emoji = frame_compare_cell("💡");

        assert!(cells_equivalent_for_frame_compare(
            &[halfwidth.clone(), empty.clone()],
            &[halfwidth.clone(), space.clone()],
            2,
            1,
            &empty,
            &space,
        ));
        assert!(cells_equivalent_for_frame_compare(
            &[emoji.clone(), space.clone()],
            &[emoji, empty.clone()],
            2,
            1,
            &space,
            &empty,
        ));

        let mut different_style = space.clone();
        different_style.fg = 99;
        assert!(!cells_equivalent_for_frame_compare(
            &[halfwidth.clone(), empty.clone()],
            &[halfwidth.clone(), different_style.clone()],
            2,
            1,
            &empty,
            &different_style,
        ));
        assert!(!cells_equivalent_for_frame_compare(
            &[frame_compare_cell("A"), empty.clone()],
            &[frame_compare_cell("A"), space.clone()],
            2,
            1,
            &empty,
            &space,
        ));
        assert!(!cells_equivalent_for_frame_compare(
            &[halfwidth.clone(), empty.clone()],
            &[halfwidth, space.clone()],
            1,
            1,
            &empty,
            &space,
        ));
        assert!(!cells_equivalent_for_frame_compare(
            &[frame_compare_cell("･\u{ff9e}"), empty.clone()],
            &[frame_compare_cell("･\u{ff9e}"), space.clone()],
            2,
            1,
            &empty,
            &space,
        ));
    }

    #[test]
    fn foreground_client_applies_client_keybindings() {
        let mut server = test_headless_server();
        let local_config: crate::config::Config = toml::from_str(
            r#"
[keys]
prefix = "ctrl+a"
new_tab = "prefix+t"
"#,
        )
        .unwrap();
        let local_keybindings = local_config.live_keybinds().unwrap();
        let (writer_a, _control_a, _render_a) = test_client_writer();
        let (writer_b, _control_b, _render_b) = test_client_writer();

        assert!(server.handle_server_event(ServerEvent::ClientConnected {
            client_id: 1,
            cols: 80,
            rows: 24,
            cell_width_px: 0,
            cell_height_px: 0,
            render_encoding: RenderEncoding::SemanticFrame,
            keybindings: Some(Box::new(local_keybindings)),
            direct_attach_requested: false,
            direct_graphics: false,
            writer: writer_a,
        }));
        assert_eq!(
            server.app.state.prefix_code,
            crossterm::event::KeyCode::Char('a')
        );
        assert!(server
            .app
            .state
            .keybinds
            .new_tab
            .bindings
            .iter()
            .any(|binding| binding.label == "prefix+t"));

        assert!(server.handle_server_event(ServerEvent::ClientConnected {
            client_id: 2,
            cols: 80,
            rows: 24,
            cell_width_px: 0,
            cell_height_px: 0,
            render_encoding: RenderEncoding::SemanticFrame,
            keybindings: None,
            direct_attach_requested: false,
            direct_graphics: false,
            writer: writer_b,
        }));
        assert_eq!(
            server.app.state.prefix_code,
            crossterm::event::KeyCode::Char('b')
        );
        assert!(server
            .app
            .state
            .keybinds
            .new_tab
            .bindings
            .iter()
            .any(|binding| binding.label == "prefix+c"));
    }

    #[test]
    fn local_keybinding_client_hides_server_keybinding_warnings() {
        let mut server = test_headless_server();
        let diagnostics = vec![
            "unsafe direct keybinding: keys.close_pane = \"x\" would intercept typing".to_owned(),
            "theme warning".to_owned(),
        ];
        let (full, without_keybindings) = server_config_diagnostic_summaries(&diagnostics);
        server.server_config_diagnostic = full.clone();
        server.server_config_diagnostic_without_keybindings = without_keybindings.clone();
        server.app.state.config_diagnostic = full;
        let local_keybindings = crate::config::Config::default().live_keybinds().unwrap();
        let (writer_a, _control_a, _render_a) = test_client_writer();
        let (writer_b, _control_b, _render_b) = test_client_writer();

        assert!(server.handle_server_event(ServerEvent::ClientConnected {
            client_id: 1,
            cols: 80,
            rows: 24,
            cell_width_px: 0,
            cell_height_px: 0,
            render_encoding: RenderEncoding::SemanticFrame,
            keybindings: Some(Box::new(local_keybindings)),
            direct_attach_requested: false,
            direct_graphics: false,
            writer: writer_a,
        }));
        assert_eq!(server.app.state.config_diagnostic, without_keybindings);

        assert!(server.handle_server_event(ServerEvent::ClientConnected {
            client_id: 2,
            cols: 80,
            rows: 24,
            cell_width_px: 0,
            cell_height_px: 0,
            render_encoding: RenderEncoding::SemanticFrame,
            keybindings: None,
            direct_attach_requested: false,
            direct_graphics: false,
            writer: writer_b,
        }));
        assert_eq!(
            server.app.state.config_diagnostic,
            server.server_config_diagnostic
        );
    }

    #[test]
    fn m826_client_keybinding_mode_preserves_config_banner_filtering() {
        struct RestoreConfigPath(Option<std::ffi::OsString>);
        impl Drop for RestoreConfigPath {
            fn drop(&mut self) {
                match &self.0 {
                    Some(value) => std::env::set_var(crate::config::CONFIG_PATH_ENV_VAR, value),
                    None => std::env::remove_var(crate::config::CONFIG_PATH_ENV_VAR),
                }
            }
        }
        let _guard = crate::config::test_config_env_lock().lock().unwrap();
        let _restore = RestoreConfigPath(std::env::var_os(crate::config::CONFIG_PATH_ENV_VAR));
        std::env::set_var(crate::config::CONFIG_PATH_ENV_VAR, "/not-read/config.toml");
        let key_warning =
            "unsafe direct keybinding: keys.close_pane = \"x\" would intercept typing";
        let mut observed = Vec::new();
        for (diagnostics, transient) in [
            (vec![key_warning], None),
            (vec![key_warning, "theme warning"], None),
            (vec!["theme warning"], None),
            (vec![key_warning], Some("temporary reload refusal")),
        ] {
            let mut server = test_headless_server();
            let diagnostics: Vec<_> = diagnostics.into_iter().map(str::to_string).collect();
            let (full, without_keybindings) = server_config_diagnostic_summaries(&diagnostics);
            server.server_config_diagnostic = full.clone();
            server.server_config_diagnostic_without_keybindings = without_keybindings;
            server.app.state.config_diagnostic = transient.map(str::to_string).or(full);
            let mut states = Vec::new();
            for (client_id, local) in [(1, true), (2, false)] {
                let (writer, _control, _render) = test_client_writer();
                let keybindings = local
                    .then(|| Box::new(crate::config::Config::default().live_keybinds().unwrap()));
                assert!(server.handle_server_event(ServerEvent::ClientConnected {
                    client_id,
                    cols: 80,
                    rows: 24,
                    cell_width_px: 0,
                    cell_height_px: 0,
                    render_encoding: RenderEncoding::SemanticFrame,
                    keybindings,
                    direct_attach_requested: false,
                    direct_graphics: false,
                    writer,
                }));
                states.push(server.app.state.config_diagnostic.clone());
            }
            observed.push(states);
        }
        let compact = Some("config.toml; zynk config check".to_string());
        let transient = Some("temporary reload refusal".to_string());
        assert_eq!(
            observed,
            vec![
                vec![None, compact.clone()],
                vec![compact.clone(), compact.clone()],
                vec![compact.clone(), compact],
                vec![transient.clone(), transient],
            ]
        );
    }

    #[test]
    fn local_keybinding_client_keeps_local_keybindings_after_settings_save() {
        let path = std::env::temp_dir().join(format!(
            "zynk-headless-settings-{}-{}.toml",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::write(&path, "onboarding = false\n").unwrap();
        let _guard = crate::config::test_config_env_lock().lock().unwrap();
        std::env::set_var(crate::config::CONFIG_PATH_ENV_VAR, &path);

        let mut server = test_headless_server();
        let local_config: crate::config::Config = toml::from_str(
            r#"
[keys]
prefix = "ctrl+a"
new_workspace = "prefix+n"
next_tab = ""
"#,
        )
        .unwrap();
        let local_keybindings = local_config.live_keybinds().unwrap();
        let (writer, _control, _render) = test_client_writer();
        assert!(server.handle_server_event(ServerEvent::ClientConnected {
            client_id: 1,
            cols: 80,
            rows: 24,
            cell_width_px: 0,
            cell_height_px: 0,
            render_encoding: RenderEncoding::SemanticFrame,
            keybindings: Some(Box::new(local_keybindings)),
            direct_attach_requested: false,
            direct_graphics: false,
            writer,
        }));
        server.app.state.mode = crate::app::Mode::Settings;
        server.app.state.settings.section = crate::app::state::SettingsSection::Toast;
        server.app.state.settings.list.selected = 1;

        assert!(server.handle_server_event(ServerEvent::ClientInput {
            client_id: 1,
            data: b"\r".to_vec(),
        }));

        assert_eq!(
            server.app.state.prefix_code,
            crossterm::event::KeyCode::Char('a')
        );
        assert!(server
            .app
            .state
            .keybinds
            .new_workspace
            .bindings
            .iter()
            .any(|binding| binding.label == "prefix+n"));
        assert!(server.app.state.toast.is_none());
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("delivery = \"zynk\""));

        std::env::remove_var(crate::config::CONFIG_PATH_ENV_VAR);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn invalid_server_keybindings_apply_valid_subset_after_settings_save_without_caching_local_keybindings(
    ) {
        let path = std::env::temp_dir().join(format!(
            "zynk-headless-invalid-settings-{}-{}.toml",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::write(
            &path,
            "onboarding = false\n[keys]\nnew_workspace = \"x\"\n[ui.toast]\ndelivery = \"off\"\n",
        )
        .unwrap();
        let _guard = crate::config::test_config_env_lock().lock().unwrap();
        std::env::set_var(crate::config::CONFIG_PATH_ENV_VAR, &path);

        let mut server = test_headless_server();
        let previous_server_config: crate::config::Config =
            toml::from_str("[keys]\nprefix = \"ctrl+c\"\nnew_workspace = \"prefix+m\"\n").unwrap();
        server.server_keybindings = previous_server_config.live_keybinds().unwrap();
        let local_config: crate::config::Config = toml::from_str(
            r#"
[keys]
prefix = "ctrl+a"
new_workspace = "prefix+n"
next_tab = ""
"#,
        )
        .unwrap();
        let (writer_a, _control_a, _render_a) = test_client_writer();
        let (writer_b, _control_b, _render_b) = test_client_writer();

        assert!(server.handle_server_event(ServerEvent::ClientConnected {
            client_id: 1,
            cols: 80,
            rows: 24,
            cell_width_px: 0,
            cell_height_px: 0,
            render_encoding: RenderEncoding::SemanticFrame,
            keybindings: Some(Box::new(local_config.live_keybinds().unwrap())),
            direct_attach_requested: false,
            direct_graphics: false,
            writer: writer_a,
        }));
        server.app.state.mode = crate::app::Mode::Settings;
        server.app.state.settings.section = crate::app::state::SettingsSection::Toast;
        server.app.state.settings.list.selected = 1;

        assert!(server.handle_server_event(ServerEvent::ClientInput {
            client_id: 1,
            data: b"\r".to_vec(),
        }));

        assert!(server.handle_server_event(ServerEvent::ClientConnected {
            client_id: 2,
            cols: 80,
            rows: 24,
            cell_width_px: 0,
            cell_height_px: 0,
            render_encoding: RenderEncoding::SemanticFrame,
            keybindings: None,
            direct_attach_requested: false,
            direct_graphics: false,
            writer: writer_b,
        }));
        assert_eq!(
            server.app.state.prefix_code,
            crossterm::event::KeyCode::Char('b')
        );
        assert!(!server
            .app
            .state
            .keybinds
            .new_workspace
            .bindings
            .iter()
            .any(|binding| binding.label == "prefix+n"));
        assert!(server.app.state.keybinds.new_workspace.bindings.is_empty());

        std::env::remove_var(crate::config::CONFIG_PATH_ENV_VAR);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn terminal_attach_rejects_missing_terminal_and_removes_client() {
        let mut server = test_headless_server();
        let (writer, control_rx, _render_rx) = test_client_writer();

        assert!(server.handle_server_event(ServerEvent::ClientConnected {
            client_id: 7,
            cols: 80,
            rows: 24,
            cell_width_px: 0,
            cell_height_px: 0,
            render_encoding: RenderEncoding::TerminalAnsi,
            keybindings: None,
            direct_attach_requested: true,
            direct_graphics: false,
            writer,
        }));
        assert!(server.clients.contains_key(&7));

        assert!(
            !server.handle_server_event(ServerEvent::ClientAttachTerminal {
                client_id: 7,
                terminal_id: "term_missing".to_owned(),
                takeover: false,
            })
        );
        assert!(!server.clients.contains_key(&7));
        let reason = read_server_shutdown_reason(control_rx.recv().expect("shutdown message"));
        assert_eq!(
            reason,
            Some("terminal attach failed: terminal term_missing not found".to_owned())
        );
    }

    fn with_terminal_session_test_server(
        test: impl FnOnce(&mut HeadlessServer, crate::terminal::TerminalId, String, String),
    ) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let _runtime_guard = rt.enter();
        let mut server = test_headless_server();
        let workspace = crate::workspace::Workspace::test_new("test");
        let pane_id = workspace.tabs[0].root_pane;
        let terminal_id = workspace.terminal_id(pane_id).expect("terminal id").clone();
        let terminal_id_string = terminal_id.to_string();
        let public_pane_id = format!("{}:p1", workspace.id);
        server.app.state.workspaces = vec![workspace];
        server.app.state.ensure_test_terminals();
        server.app.terminal_runtimes.insert(
            terminal_id.clone(),
            crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b""),
        );

        test(&mut server, terminal_id, terminal_id_string, public_pane_id);

        drop(server);
        drop(_runtime_guard);
        rt.shutdown_timeout(Duration::from_millis(100));
    }

    fn test_pending_alt_screen_read(
        server: &HeadlessServer,
        terminal_id: crate::terminal::TerminalId,
    ) -> crate::server::alt_screen_read::PendingAltScreenRead {
        let (respond_to, _response_rx) = std::sync::mpsc::channel();
        let screen_detection_pause = server
            .app
            .terminal_runtimes
            .get(&terminal_id)
            .expect("test terminal runtime")
            .begin_screen_detection_pause();
        crate::server::alt_screen_read::PendingAltScreenRead::start(
            terminal_id,
            screen_detection_pause,
            "read".into(),
            respond_to,
            "fallback".into(),
            api::schema::PaneReadResult {
                pane_id: "w1:p1".into(),
                workspace_id: "w1".into(),
                tab_id: "w1:t1".into(),
                source: api::schema::ReadSource::Recent,
                format: api::schema::ReadFormat::Text,
                text: String::new(),
                revision: 0,
                truncated: false,
            },
            120,
            false,
            crate::terminal::ScreenSnapshot {
                cols: 80,
                rows: Vec::new(),
            },
            0,
            Instant::now(),
        )
    }

    fn test_api_message(
        id: &str,
        method: api::schema::Method,
    ) -> (api::ApiRequestMessage, std::sync::mpsc::Receiver<String>) {
        let (respond_to, response_rx) = std::sync::mpsc::channel();
        (
            api::ApiRequestMessage {
                mach_admission: None,
                request: api::schema::Request {
                    id: id.into(),
                    method,
                },
                respond_to,
                response_write_complete: None,
                caller: api::ApiCaller {
                    mach_authority: None,
                    peer: None,
                    #[cfg(debug_assertions)]
                    trusted_as_pane_child: true,
                },
            },
            response_rx,
        )
    }

    fn connect_pending_terminal_client(server: &mut HeadlessServer, client_id: u64) {
        let _control_rx = connect_pending_terminal_client_with_control_rx(server, client_id);
    }

    fn recv_socket_test_event(server: &mut HeadlessServer) -> ServerEvent {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match server.server_event_rx.try_recv() {
                Ok(event) => return event,
                Err(mpsc::error::TryRecvError::Empty) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(err) => panic!("socket event deadline: {err}"),
            }
        }
    }

    fn with_socket_test_client(
        server: &mut HeadlessServer,
        launch_mode: crate::protocol::ClientLaunchMode,
        test: impl FnOnce(&mut HeadlessServer, &mut crate::ipc::LocalStream),
    ) {
        use interprocess::local_socket::traits::Stream as _;

        let client = crate::ipc::connect_local_stream(&server.client_socket_path)
            .expect("connect client socket");
        client
            .set_recv_timeout(Some(Duration::from_secs(3)))
            .expect("bound client reads");
        let accepted = server.client_listener.accept().expect("accept test client");
        let events = server.server_event_tx.clone();
        let quit = server.should_quit.clone();
        std::thread::scope(|scope| {
            let transport = scope.spawn(move || {
                crate::server::client_transport::handle_client_handshake(
                    accepted, 7, &events, &quit,
                )
            });
            let mut client = client;
            protocol::write_message(
                &mut client,
                &crate::protocol::ClientMessage::Hello {
                    version: protocol::PROTOCOL_VERSION,
                    cols: 100,
                    rows: 30,
                    cell_width_px: 0,
                    cell_height_px: 0,
                    requested_encoding: RenderEncoding::TerminalAnsi,
                    keybindings: protocol::ClientKeybindings::Server,
                    launch_mode,
                },
            )
            .expect("write hello");
            assert!(matches!(
                protocol::read_message::<_, ServerMessage>(&mut client, MAX_FRAME_SIZE)
                    .expect("read welcome"),
                ServerMessage::Welcome { error: None, .. }
            ));
            let connected = recv_socket_test_event(server);
            assert!(matches!(
                connected,
                ServerEvent::ClientConnected { client_id: 7, .. }
            ));
            server.handle_server_event(connected);
            test(server, &mut client);
            drop(client);
            transport
                .join()
                .expect("join transport")
                .expect("transport result");
        });
        server.remove_client_and_resize_if_needed(7);
    }

    fn acquire_socket_test_terminal(
        server: &mut HeadlessServer,
        client: &mut crate::ipc::LocalStream,
        terminal_id: &str,
        control: bool,
    ) {
        let request = if control {
            protocol::ClientMessage::ControlTerminal {
                target: terminal_id.to_owned(),
                takeover: false,
            }
        } else {
            protocol::ClientMessage::AttachTerminal {
                terminal_id: terminal_id.to_owned(),
                takeover: false,
            }
        };
        protocol::write_message(client, &request).expect("write terminal acquisition");
        let event = recv_socket_test_event(server);
        assert!(matches!(
            event,
            ServerEvent::ClientControlTerminal { client_id: 7, .. }
                | ServerEvent::ClientAttachTerminal { client_id: 7, .. }
        ));
        assert!(server.handle_server_event(event));
        assert_eq!(server.terminal_attach_owners.get(terminal_id), Some(&7));
    }

    fn assert_socket_test_no_extra_response(client: &mut crate::ipc::LocalStream) {
        use interprocess::local_socket::traits::Stream as _;
        client
            .set_recv_timeout(Some(Duration::from_millis(50)))
            .expect("bound extra response read");
        assert!(
            protocol::read_message::<_, ServerMessage>(client, MAX_FRAME_SIZE).is_err(),
            "unexpected duplicate or additional control response"
        );
        client
            .set_recv_timeout(Some(Duration::from_secs(3)))
            .expect("restore client deadline");
    }

    #[test]
    fn socket_direct_oversized_structured_paste_closes_owner_before_routing() {
        assert_socket_oversized_structured_paste_closes_owner(false);
    }

    #[test]
    fn socket_control_oversized_structured_paste_closes_owner_before_routing() {
        assert_socket_oversized_structured_paste_closes_owner(true);
    }

    fn assert_socket_oversized_structured_paste_closes_owner(control: bool) {
        with_terminal_session_test_server(|server, terminal_id, terminal_id_string, _| {
            let (runtime, mut input_rx) =
                crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
                    80, 24, 0, b"", 8,
                );
            server
                .app
                .terminal_runtimes
                .insert(terminal_id.clone(), runtime);
            server.clients.insert(1, test_app_client(Some(true), 1));
            server.foreground_client_id = Some(1);
            server.sync_foreground_client_state();
            with_socket_test_client(
                server,
                protocol::ClientLaunchMode::TerminalAttach,
                |server, client| {
                    acquire_socket_test_terminal(server, client, &terminal_id_string, control);
                    assert!(server
                        .app
                        .state
                        .direct_attach_resize_locks
                        .contains(&terminal_id));
                    let before = (
                        server.app.state.mode,
                        server.app.state.active,
                        server.app.state.selected,
                    );
                    protocol::write_message(
                        client,
                        &protocol::ClientMessage::InputEvents {
                            events: vec![protocol::ClientInputEvent::Paste {
                                text: "x".repeat(1_048_577),
                            }],
                        },
                    )
                    .expect("write oversized structured paste");
                    let event = recv_socket_test_event(server);
                    assert!(matches!(
                        event,
                        ServerEvent::ClientPasteRejected { client_id: 7, .. }
                    ));
                    assert!(!server.handle_server_event(event));
                    let response =
                        protocol::read_message::<_, ServerMessage>(client, MAX_FRAME_SIZE)
                            .expect("read paste disposition");
                    assert!(matches!(&response, ServerMessage::ServerShutdown { reason }
                        if reason.as_deref() == Some(DIRECT_STRUCTURED_INPUT_UNSUPPORTED)),
                        "oversized structured paste must close direct client; control={control}, response={response:?}");
                    assert!(!server.clients.contains_key(&7));
                    assert!(!server
                        .terminal_attach_owners
                        .contains_key(&terminal_id_string));
                    assert!(!server
                        .app
                        .state
                        .direct_attach_resize_locks
                        .contains(&terminal_id));
                    assert_eq!(server.foreground_client_id, Some(1));
                    assert_eq!(
                        (
                            server.app.state.mode,
                            server.app.state.active,
                            server.app.state.selected
                        ),
                        before
                    );
                    assert!(input_rx.try_recv().is_err());
                    assert!(server.app.state.toast.is_none());
                    assert_socket_test_no_extra_response(client);
                },
            );
        });
    }

    fn dispatch_socket_input_through_marker(
        server: &mut HeadlessServer,
        client: &mut crate::ipc::LocalStream,
        data: Vec<u8>,
    ) {
        protocol::write_message(client, &protocol::ClientMessage::Input { data })
            .expect("write raw input");
        protocol::write_message(
            client,
            &protocol::ClientMessage::Resize {
                cols: 100,
                rows: 30,
                cell_width_px: 0,
                cell_height_px: 0,
            },
        )
        .expect("write ordered marker");
        loop {
            let event = recv_socket_test_event(server);
            let marker = matches!(event, ServerEvent::ClientResize { client_id: 7, .. });
            server.handle_server_event(event);
            if marker {
                break;
            }
        }
    }

    fn socket_test_paste(total: usize) -> Vec<u8> {
        let mut bytes = crate::raw_input::BRACKETED_PASTE_START.to_vec();
        bytes.resize(total - crate::raw_input::BRACKETED_PASTE_END.len(), b'x');
        bytes.extend_from_slice(crate::raw_input::BRACKETED_PASTE_END);
        bytes
    }

    #[derive(Clone, Copy, Debug)]
    enum PendingDirectDataPlaneCase {
        RawInput,
        StructuredInput,
        RawPasteRejection,
        StructuredPasteRejection,
        ClipboardImage,
        Resize,
    }

    impl PendingDirectDataPlaneCase {
        const ALL: [Self; 6] = [
            Self::RawInput,
            Self::StructuredInput,
            Self::RawPasteRejection,
            Self::StructuredPasteRejection,
            Self::ClipboardImage,
            Self::Resize,
        ];

        fn send(self, client: &mut crate::ipc::LocalStream) {
            let message = match self {
                Self::RawInput => protocol::ClientMessage::Input {
                    data: b"pending raw input".to_vec(),
                },
                Self::StructuredInput => protocol::ClientMessage::InputEvents {
                    events: vec![protocol::ClientInputEvent::TextCommit(
                        "pending structured input".to_owned(),
                    )],
                },
                Self::RawPasteRejection => protocol::ClientMessage::Input {
                    data: socket_test_paste(1_048_577),
                },
                Self::StructuredPasteRejection => protocol::ClientMessage::InputEvents {
                    events: vec![protocol::ClientInputEvent::Paste {
                        text: "x".repeat(1_048_577),
                    }],
                },
                Self::ClipboardImage => protocol::ClientMessage::ClipboardImage {
                    extension: "png".to_owned(),
                    data: vec![1, 2, 3],
                },
                Self::Resize => protocol::ClientMessage::Resize {
                    cols: 101,
                    rows: 31,
                    cell_width_px: 7,
                    cell_height_px: 14,
                },
            };
            protocol::write_message(client, &message).expect("write pending data-plane message");
        }
    }

    #[test]
    fn pending_direct_data_plane_closes_before_target_acquisition() {
        const EXPECTED_REASON: &str =
            "terminal target must be acquired before sending data-plane messages";
        let mut failures = Vec::new();

        for case in PendingDirectDataPlaneCase::ALL {
            with_terminal_session_test_server(|server, _, _, _| {
                let mut app_input_rx = install_focused_test_runtime(server, b"");
                server.clients.insert(1, test_app_client(Some(true), 1));
                server.foreground_client_id = Some(1);
                server.sync_foreground_client_state();

                with_socket_test_client(
                    server,
                    protocol::ClientLaunchMode::TerminalAttach,
                    |server, client| {
                        let workspace = &server.app.state.workspaces[0];
                        let tab = &workspace.tabs[workspace.active_tab];
                        let pane_id = tab.root_pane;
                        let before_app = (
                            server.app.state.mode,
                            server.app.state.active,
                            server.app.state.selected,
                            server.app.state.toast.clone(),
                        );
                        let before_layout = (
                            server.app.state.workspaces.len(),
                            workspace.id.clone(),
                            workspace.tabs.len(),
                            workspace.active_tab,
                            tab.root_pane,
                            tab.layout.focused(),
                            tab.layout.pane_count(),
                            tab.panes.len(),
                        );
                        let before_geometry = (
                            server.effective_size,
                            workspace.test_runtimes[&pane_id].current_size(),
                        );
                        assert!(matches!(
                            server.app.event_rx.try_recv(),
                            Err(mpsc::error::TryRecvError::Empty)
                        ));
                        let staged_before =
                            crate::server::clipboard_image::staged_paths_for_client(7);

                        case.send(client);
                        let event = recv_socket_test_event(server);
                        let changed = server.handle_server_event(event);
                        let client_present = server.clients.contains_key(&7);
                        let shutdown_reason = if client_present {
                            None
                        } else {
                            protocol::read_message::<_, ServerMessage>(client, MAX_FRAME_SIZE)
                                .ok()
                                .and_then(|message| match message {
                                    ServerMessage::ServerShutdown { reason } => reason,
                                    _ => None,
                                })
                        };
                        let staged_after =
                            crate::server::clipboard_image::staged_paths_for_client(7);
                        let target_is_quiet = matches!(
                            app_input_rx.try_recv(),
                            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
                        );
                        let workspace = &server.app.state.workspaces[0];
                        let tab = &workspace.tabs[workspace.active_tab];
                        let layout_unchanged = (
                            server.app.state.workspaces.len(),
                            workspace.id.clone(),
                            workspace.tabs.len(),
                            workspace.active_tab,
                            tab.root_pane,
                            tab.layout.focused(),
                            tab.layout.pane_count(),
                            tab.panes.len(),
                        ) == before_layout;
                        let geometry_unchanged = (
                            server.effective_size,
                            workspace.test_runtimes[&pane_id].current_size(),
                        ) == before_geometry;
                        let app_events_quiet = matches!(
                            server.app.event_rx.try_recv(),
                            Err(mpsc::error::TryRecvError::Empty)
                        );
                        let unchanged = !changed
                            && !client_present
                            && server.foreground_client_id == Some(1)
                            && (
                                server.app.state.mode,
                                server.app.state.active,
                                server.app.state.selected,
                                server.app.state.toast.clone(),
                            ) == before_app
                            && layout_unchanged
                            && geometry_unchanged
                            && app_events_quiet
                            && server.terminal_attach_owners.is_empty()
                            && server.app.state.direct_attach_resize_locks.is_empty()
                            && staged_after == staged_before
                            && target_is_quiet
                            && shutdown_reason.as_deref() == Some(EXPECTED_REASON);
                        if !unchanged {
                            failures.push(format!(
                                "{case:?}: changed={changed}, client_present={client_present}, foreground={:?}, app={:?}, layout_unchanged={layout_unchanged}, geometry_unchanged={geometry_unchanged}, app_events_quiet={app_events_quiet}, owners={:?}, resize_locks={:?}, staged_before={staged_before:?}, staged_after={staged_after:?}, target_is_quiet={target_is_quiet}, shutdown={shutdown_reason:?}",
                                server.foreground_client_id,
                                (
                                    server.app.state.mode,
                                    server.app.state.active,
                                    server.app.state.selected,
                                    server.app.state.toast.clone(),
                                ),
                                server.terminal_attach_owners,
                                server.app.state.direct_attach_resize_locks,
                            ));
                        }
                    },
                );
            });
        }

        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn pending_direct_held_raw_input_cannot_cross_terminal_acquisition() {
        with_terminal_session_test_server(|server, terminal_id, terminal_id_string, _| {
            let (runtime, mut input_rx) =
                crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
                    80, 24, 0, b"", 8,
                );
            server
                .app
                .terminal_runtimes
                .insert(terminal_id.clone(), runtime);
            server.clients.insert(1, test_app_client(Some(true), 1));
            server.foreground_client_id = Some(1);
            server.sync_foreground_client_state();

            with_socket_test_client(
                server,
                protocol::ClientLaunchMode::TerminalAttach,
                |server, client| {
                    protocol::write_message(
                        client,
                        &protocol::ClientMessage::Input {
                            data: crate::raw_input::BRACKETED_PASTE_START.to_vec(),
                        },
                    )
                    .expect("write held paste start before acquisition");
                    protocol::write_message(
                        client,
                        &protocol::ClientMessage::ControlTerminal {
                            target: terminal_id_string.clone(),
                            takeover: false,
                        },
                    )
                    .expect("write terminal acquisition after held input");
                    protocol::write_message(
                        client,
                        &protocol::ClientMessage::Input {
                            data: b"held before acquisition\x1b[201~".to_vec(),
                        },
                    )
                    .expect("complete held paste after acquisition request");

                    let event = recv_socket_test_event(server);
                    assert!(matches!(
                        event,
                        ServerEvent::ClientRawInputPending { client_id: 7 }
                    ));
                    let changed = server.handle_server_event(event);
                    assert!(!changed, "held input must close before target acquisition");
                    assert!(!server.clients.contains_key(&7));
                    assert_eq!(server.foreground_client_id, Some(1));
                    assert!(!server
                        .terminal_attach_owners
                        .contains_key(&terminal_id_string));
                    assert!(!server
                        .app
                        .state
                        .direct_attach_resize_locks
                        .contains(&terminal_id));
                    assert!(matches!(
                        input_rx.try_recv(),
                        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
                    ));
                    let response =
                        protocol::read_message::<_, ServerMessage>(client, MAX_FRAME_SIZE)
                            .expect("read pre-acquisition held-input shutdown");
                    assert!(matches!(
                        response,
                        ServerMessage::ServerShutdown { ref reason }
                            if reason.as_deref() == Some(
                                "terminal target must be acquired before sending data-plane messages"
                            )
                    ));
                },
            );
        });
    }

    #[test]
    fn socket_direct_fragmented_exact_limit_paste_reaches_only_target_on_completion() {
        with_terminal_session_test_server(|server, terminal_id, terminal_id_string, _| {
            let (runtime, mut input_rx) =
                crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
                    80, 24, 0, b"", 8,
                );
            server
                .app
                .terminal_runtimes
                .insert(terminal_id.clone(), runtime);
            server.clients.insert(1, test_app_client(Some(true), 1));
            server.foreground_client_id = Some(1);
            server.sync_foreground_client_state();
            with_socket_test_client(
                server,
                protocol::ClientLaunchMode::TerminalAttach,
                |server, client| {
                    acquire_socket_test_terminal(server, client, &terminal_id_string, true);
                    let before = (
                        server.app.state.mode,
                        server.app.state.active,
                        server.app.state.selected,
                    );
                    let paste = socket_test_paste(1_048_576);
                    dispatch_socket_input_through_marker(server, client, paste[..524_289].to_vec());
                    assert!(
                        input_rx.try_recv().is_err(),
                        "recognized paste fragment reached target before completion"
                    );
                    dispatch_socket_input_through_marker(server, client, paste[524_289..].to_vec());
                    assert_eq!(
                        input_rx
                            .try_recv()
                            .expect("completed target paste")
                            .as_ref(),
                        paste
                    );
                    assert!(
                        input_rx.try_recv().is_err(),
                        "paste must reach target exactly once"
                    );
                    assert!(server.clients.contains_key(&7));
                    assert_eq!(
                        server.terminal_attach_owners.get(&terminal_id_string),
                        Some(&7)
                    );
                    assert!(server
                        .app
                        .state
                        .direct_attach_resize_locks
                        .contains(&terminal_id));
                    assert_eq!(server.foreground_client_id, Some(1));
                    assert_eq!(
                        (
                            server.app.state.mode,
                            server.app.state.active,
                            server.app.state.selected
                        ),
                        before
                    );
                },
            );
        });
    }

    #[test]
    fn socket_direct_fragmented_raw_max_plus_one_recovers_with_owner_intact() {
        with_terminal_session_test_server(|server, terminal_id, terminal_id_string, _| {
            let (runtime, mut input_rx) =
                crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
                    80, 24, 0, b"", 8,
                );
            server
                .app
                .terminal_runtimes
                .insert(terminal_id.clone(), runtime);
            with_socket_test_client(
                server,
                protocol::ClientLaunchMode::TerminalAttach,
                |server, client| {
                    acquire_socket_test_terminal(server, client, &terminal_id_string, true);
                    let paste = socket_test_paste(1_048_577);
                    dispatch_socket_input_through_marker(server, client, paste[..524_289].to_vec());
                    assert!(
                        input_rx.try_recv().is_err(),
                        "oversized first fragment reached target"
                    );
                    dispatch_socket_input_through_marker(server, client, paste[524_289..].to_vec());
                    assert!(
                        input_rx.try_recv().is_err(),
                        "oversized raw paste reached target"
                    );
                    let response: ServerMessage =
                        protocol::read_message(client, MAX_FRAME_SIZE).expect("raw rejection");
                    assert!(
                        matches!(response, ServerMessage::Notify { ref message, .. } if message == "Paste rejected"),
                        "raw paste must remain recoverable: {response:?}"
                    );
                    assert!(server.clients.contains_key(&7));
                    assert_eq!(
                        server.terminal_attach_owners.get(&terminal_id_string),
                        Some(&7)
                    );
                    assert!(server
                        .app
                        .state
                        .direct_attach_resize_locks
                        .contains(&terminal_id));
                    dispatch_socket_input_through_marker(
                        server,
                        client,
                        b"after raw rejection".to_vec(),
                    );
                    assert_eq!(
                        input_rx.try_recv().expect("follow-up raw input").as_ref(),
                        b"after raw rejection"
                    );
                    assert!(input_rx.try_recv().is_err());
                    assert!(server.app.state.toast.is_none());
                    assert_socket_test_no_extra_response(client);
                },
            );
        });
    }

    #[test]
    fn socket_app_oversized_structured_paste_recovers_without_routing() {
        with_terminal_session_test_server(|server, _, _, _| {
            let mut input_rx = install_focused_test_runtime(server, b"");
            with_socket_test_client(server, protocol::ClientLaunchMode::App, |server, client| {
                protocol::write_message(
                    client,
                    &protocol::ClientMessage::InputEvents {
                        events: vec![protocol::ClientInputEvent::Paste {
                            text: "x".repeat(1_048_577),
                        }],
                    },
                )
                .expect("write oversized App paste");
                let event = recv_socket_test_event(server);
                assert!(matches!(
                    event,
                    ServerEvent::ClientPasteRejected { client_id: 7, .. }
                ));
                assert!(!server.handle_server_event(event));
                let response: ServerMessage =
                    protocol::read_message(client, MAX_FRAME_SIZE).expect("App rejection");
                assert!(
                    matches!(response, ServerMessage::Notify { ref message, .. } if message == "Paste rejected")
                );
                assert!(matches!(
                    server.clients.get(&7).map(|c| &c.mode),
                    Some(ClientConnectionMode::App)
                ));
                assert!(input_rx.try_recv().is_err());
                assert!(server.app.state.toast.is_none());
                dispatch_socket_input_through_marker(server, client, b"z".to_vec());
                assert_eq!(
                    input_rx.try_recv().expect("App follow-up input").as_ref(),
                    b"z"
                );
                assert_eq!(server.foreground_client_id, Some(7));
            });
        });
    }

    #[test]
    fn structured_paste_rejection_refuses_observer_and_missing_without_notification() {
        let mut server = test_headless_server();
        let (writer, control_rx, _render_rx) = test_client_writer();
        let mut observer = test_observer_client(1);
        observer.writer = Some(writer);
        server.clients.insert(7, observer);
        for client_id in [7, 99] {
            assert!(
                !server.handle_server_event(ServerEvent::ClientPasteRejected {
                    client_id,
                    origin: PasteRejectionOrigin::StructuredInputEvents,
                    size: 1_048_577,
                    max: 1_048_576,
                })
            );
            assert!(control_rx.try_recv().is_err());
            assert!(matches!(
                server.clients.get(&7).map(|c| &c.mode),
                Some(ClientConnectionMode::TerminalObserve { .. })
            ));
            assert!(!server.clients.contains_key(&99));
            assert_eq!(server.foreground_client_id, None);
            assert!(server.app.state.toast.is_none());
        }
    }

    #[test]
    fn socket_direct_mixed_prefix_oversized_fragmented_paste_disconnects_without_paste_bytes() {
        for start_split in [2, crate::raw_input::BRACKETED_PASTE_START.len()] {
            with_terminal_session_test_server(|server, terminal_id, terminal_id_string, _| {
                let (runtime, mut input_rx) =
                    crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
                        80, 24, 0, b"", 8,
                    );
                server
                    .app
                    .terminal_runtimes
                    .insert(terminal_id.clone(), runtime);
                with_socket_test_client(
                    server,
                    protocol::ClientLaunchMode::TerminalAttach,
                    |server, client| {
                        acquire_socket_test_terminal(server, client, &terminal_id_string, true);
                        let paste = socket_test_paste(1_048_577);
                        let mut first = b"ordinary".to_vec();
                        first.extend_from_slice(&paste[..start_split]);
                        dispatch_socket_input_through_marker(server, client, first);
                        assert_eq!(
                            input_rx.try_recv().expect("ordinary prefix").as_ref(),
                            b"ordinary"
                        );
                        assert!(input_rx.try_recv().is_err());
                        dispatch_socket_input_through_marker(
                            server,
                            client,
                            paste[start_split..524_289].to_vec(),
                        );
                        assert!(
                            input_rx.try_recv().is_err(),
                            "mixed paste fragment reached target"
                        );
                        protocol::write_message(
                            client,
                            &protocol::ClientMessage::Input {
                                data: paste[524_289..].to_vec(),
                            },
                        )
                        .expect("complete oversized mixed paste");
                        let event = recv_socket_test_event(server);
                        assert!(
                            matches!(event, ServerEvent::ClientDisconnected { client_id: 7 }),
                            "mixed-prefix oversized paste must disconnect: {event:?}"
                        );
                        server.handle_server_event(event);
                        assert!(!server.clients.contains_key(&7));
                        assert!(!server
                            .terminal_attach_owners
                            .contains_key(&terminal_id_string));
                        assert!(!server
                            .app
                            .state
                            .direct_attach_resize_locks
                            .contains(&terminal_id));
                        assert!(
                            input_rx.try_recv().is_err(),
                            "mixed oversized paste reached target"
                        );
                    },
                );
            });
        }
    }

    fn connect_pending_terminal_client_with_control_rx(
        server: &mut HeadlessServer,
        client_id: u64,
    ) -> std::sync::mpsc::Receiver<Vec<u8>> {
        let (writer, control_rx, _render_rx) = test_client_writer();
        assert!(server.handle_server_event(ServerEvent::ClientConnected {
            client_id,
            cols: 100,
            rows: 30,
            cell_width_px: 0,
            cell_height_px: 0,
            render_encoding: RenderEncoding::TerminalAnsi,
            keybindings: None,
            direct_attach_requested: true,
            direct_graphics: false,
            writer,
        }));
        assert!(matches!(
            server.clients.get(&client_id).map(|client| &client.mode),
            Some(ClientConnectionMode::TerminalPending)
        ));
        assert_ne!(server.foreground_client_id, Some(client_id));
        assert!(
            !render_targets(&server.clients, server.foreground_client_id)
                .iter()
                .any(|(candidate, ..)| *candidate == client_id)
        );
        control_rx
    }

    #[test]
    fn pending_terminal_attach_scroll_is_inert_until_target_acquisition() {
        let mut server = test_headless_server();
        connect_pending_terminal_client(&mut server, 7);
        let before = (
            server.foreground_client_id,
            server.app.state.active,
            server.app.state.selected,
        );

        assert!(
            !server.handle_server_event(ServerEvent::ClientAttachScroll {
                client_id: 7,
                source: protocol::AttachScrollSource::Wheel,
                direction: protocol::AttachScrollDirection::Up,
                lines: 3,
                column: Some(4),
                row: Some(5),
                modifiers: 0,
            })
        );

        assert!(matches!(
            server.clients.get(&7).map(|client| &client.mode),
            Some(ClientConnectionMode::TerminalPending)
        ));
        assert_eq!(
            (
                server.foreground_client_id,
                server.app.state.active,
                server.app.state.selected,
            ),
            before
        );
        assert!(server.terminal_attach_owners.is_empty());
        assert!(server.app.state.direct_attach_resize_locks.is_empty());
    }

    #[test]
    fn explicit_agent_history_read_requires_idle_on_alternate_screen() {
        with_terminal_session_test_server(
            |server, terminal_id, _terminal_id_string, public_pane_id| {
                let terminal = server
                    .app
                    .state
                    .terminals
                    .get_mut(&terminal_id)
                    .expect("terminal");
                terminal.detected_agent = Some(crate::detect::Agent::Claude);
                terminal.state = crate::detect::AgentState::Working;
                server.app.terminal_runtimes.insert(
                    terminal_id,
                    crate::terminal::TerminalRuntime::test_with_screen_bytes(
                        80,
                        24,
                        b"\x1b[?1049hworking",
                    ),
                );
                let request = api::schema::Request {
                    id: "read".into(),
                    method: api::schema::Method::AgentRead(api::schema::AgentReadParams {
                        target: public_pane_id.clone(),
                        source: api::schema::ReadSource::Recent,
                        lines: Some(200),
                        format: api::schema::ReadFormat::Text,
                        strip_ansi: true,
                    }),
                };

                assert_eq!(
                    server.agent_read_not_idle_error(&request),
                    Some(api::schema::ErrorBody {
                        code: "agent_not_idle".into(),
                        message: format!(
                            "cannot read 200 lines while {public_pane_id} is working: its alternate-screen history can only be captured by scrolling while idle. Wait and retry, or use --source visible"
                        ),
                    })
                );

                let mut default_request = request.clone();
                let api::schema::Method::AgentRead(params) = &mut default_request.method else {
                    unreachable!();
                };
                params.lines = None;
                assert_eq!(server.agent_read_not_idle_error(&default_request), None);

                let mut visible_request = request;
                let api::schema::Method::AgentRead(params) = &mut visible_request.method else {
                    unreachable!();
                };
                params.source = api::schema::ReadSource::Visible;
                assert_eq!(server.agent_read_not_idle_error(&visible_request), None);
            },
        );
    }

    #[test]
    fn terminal_observe_allows_multiple_clients_without_attach_ownership() {
        with_terminal_session_test_server(|server, terminal_id, terminal_id_string, _| {
            let initial_size = server
                .app
                .terminal_runtimes
                .get(&terminal_id)
                .expect("runtime")
                .current_size();

            for client_id in [7, 8] {
                connect_pending_terminal_client(server, client_id);
                assert!(
                    server.handle_server_event(ServerEvent::ClientObserveTerminal {
                        client_id,
                        target: terminal_id_string.clone(),
                    })
                );
            }

            assert!(server.terminal_attach_owners.is_empty());
            assert!(!server
                .app
                .state
                .direct_attach_resize_locks
                .contains(&terminal_id));
            assert_eq!(
                server
                    .app
                    .terminal_runtimes
                    .get(&terminal_id)
                    .expect("runtime")
                    .current_size(),
                initial_size
            );
            assert_eq!(
                terminal_stream_client_ids(&server.clients, &terminal_id_string).len(),
                2
            );
        });
    }

    #[test]
    fn terminal_observe_resolves_public_pane_id() {
        with_terminal_session_test_server(|server, terminal_id, _, public_pane_id| {
            connect_pending_terminal_client(server, 7);
            assert!(
                server.handle_server_event(ServerEvent::ClientObserveTerminal {
                    client_id: 7,
                    target: public_pane_id,
                })
            );

            assert!(matches!(
                server.clients.get(&7).map(|client| &client.mode),
                Some(ClientConnectionMode::TerminalObserve { terminal_id: observed })
                    if observed == &terminal_id.to_string()
            ));
        });
    }

    #[test]
    fn terminal_control_resolves_public_pane_id_and_takes_ownership() {
        with_terminal_session_test_server(
            |server, terminal_id, terminal_id_string, public_pane_id| {
                connect_pending_terminal_client(server, 7);
                assert!(
                    server.handle_server_event(ServerEvent::ClientControlTerminal {
                        client_id: 7,
                        target: public_pane_id,
                        takeover: false,
                    })
                );

                assert!(matches!(
                    server.clients.get(&7).map(|client| &client.mode),
                    Some(ClientConnectionMode::TerminalAttach { terminal_id: attached })
                        if attached == &terminal_id_string
                ));
                assert_eq!(
                    server.terminal_attach_owners.get(&terminal_id_string),
                    Some(&7)
                );
                assert!(server
                    .app
                    .state
                    .direct_attach_resize_locks
                    .contains(&terminal_id));
            },
        );
    }

    fn structured_input_event_variants() -> Vec<(&'static str, crate::protocol::ClientInputEvent)> {
        vec![
            (
                "key",
                crate::protocol::ClientInputEvent::Key {
                    code: crate::protocol::ClientKeyCode::Char('x'),
                    modifiers: 0,
                    kind: crate::protocol::ClientKeyKind::Press,
                    repeat_count: 1,
                    generated_text: None,
                    source: crate::protocol::ClientKeySource::Synthesized,
                },
            ),
            (
                "text",
                crate::protocol::ClientInputEvent::TextCommit("direct-structured".to_owned()),
            ),
            (
                "mouse",
                crate::protocol::ClientInputEvent::Mouse {
                    kind: crate::protocol::ClientMouseKind::Down(
                        crate::protocol::ClientMouseButton::Left,
                    ),
                    column: 1,
                    row: 1,
                    modifiers: 0,
                },
            ),
            (
                "paste",
                crate::protocol::ClientInputEvent::Paste {
                    text: "direct-paste".to_owned(),
                },
            ),
            (
                "focus-gained",
                crate::protocol::ClientInputEvent::FocusGained,
            ),
            ("focus-lost", crate::protocol::ClientInputEvent::FocusLost),
        ]
    }

    #[test]
    fn direct_controller_rejects_every_structured_input_variant_before_app_routing() {
        let mut failures = Vec::new();

        for (name, event) in structured_input_event_variants() {
            with_terminal_session_test_server(
                |server, terminal_id, terminal_id_string, _public_pane_id| {
                    let (runtime, mut input_rx) =
                        crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
                            80, 24, 0, b"", 8,
                        );
                    server
                        .app
                        .terminal_runtimes
                        .insert(terminal_id.clone(), runtime);
                    server.clients.insert(1, test_app_client(Some(true), 1));
                    server.foreground_client_id = Some(1);
                    server.sync_foreground_client_state();

                    let control_rx = connect_pending_terminal_client_with_control_rx(server, 7);
                    assert!(
                        server.handle_server_event(ServerEvent::ClientControlTerminal {
                            client_id: 7,
                            target: terminal_id_string.clone(),
                            takeover: false,
                        })
                    );
                    let before_mode = server.app.state.mode;
                    let before_active = server.app.state.active;
                    let before_selected = server.app.state.selected;

                    let changed = server.handle_server_event(ServerEvent::ClientInputEvents {
                        client_id: 7,
                        events: vec![event],
                    });
                    let shutdown_reason = control_rx
                        .recv_timeout(Duration::from_millis(20))
                        .ok()
                        .and_then(read_server_shutdown_reason);
                    let target_is_quiet = matches!(
                        input_rx.try_recv(),
                        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
                    );
                    let accepted = !changed
                        && server.foreground_client_id == Some(1)
                        && server.app.state.mode == before_mode
                        && server.app.state.active == before_active
                        && server.app.state.selected == before_selected
                        && target_is_quiet
                        && !server.clients.contains_key(&7)
                        && !server
                            .terminal_attach_owners
                            .contains_key(&terminal_id_string)
                        && !server
                            .app
                            .state
                            .direct_attach_resize_locks
                            .contains(&terminal_id)
                        && shutdown_reason.as_deref() == Some(DIRECT_STRUCTURED_INPUT_UNSUPPORTED);
                    if !accepted {
                        failures.push(format!(
                            "{name}: changed={changed}, foreground={:?}, target_is_quiet={target_is_quiet}, client_present={}, owner_present={}, resize_lock={}, shutdown={shutdown_reason:?}",
                            server.foreground_client_id,
                            server.clients.contains_key(&7),
                            server.terminal_attach_owners.contains_key(&terminal_id_string),
                            server
                                .app
                                .state
                                .direct_attach_resize_locks
                                .contains(&terminal_id),
                        ));
                    }
                },
            );
        }

        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn terminal_control_rejects_attach_during_alt_screen_read() {
        with_terminal_session_test_server(|server, terminal_id, terminal_id_string, _| {
            let pending = test_pending_alt_screen_read(server, terminal_id.clone());
            server.pending_alt_screen_reads.push(pending);
            let control_rx = connect_pending_terminal_client_with_control_rx(server, 7);

            assert!(
                !server.handle_server_event(ServerEvent::ClientControlTerminal {
                    client_id: 7,
                    target: terminal_id_string.clone(),
                    takeover: false,
                })
            );
            assert!(!server.clients.contains_key(&7));
            assert!(!server
                .terminal_attach_owners
                .contains_key(&terminal_id_string));
            let reason = read_server_shutdown_reason(control_rx.recv().expect("shutdown message"));
            assert_eq!(
                reason,
                Some(format!(
                    "terminal attach failed: terminal {terminal_id_string} has a read in progress; retry"
                ))
            );
        });
    }

    #[test]
    fn mfinal_deferred_alt_screen_work_is_bounded_by_intake_and_terminal_transitions() {
        const BACKLOG: usize = 10_000;
        let mut observations = Vec::new();

        for pane_count in [1usize, 15] {
            with_terminal_session_test_server(|server, terminal_id, _, pane_id| {
                for _ in 1..pane_count {
                    server.app.state.workspaces[0]
                        .test_split(ratatui::layout::Direction::Horizontal);
                }
                server.app.state.ensure_test_terminals();
                server
                    .app
                    .state
                    .terminals
                    .get_mut(&terminal_id)
                    .expect("test terminal")
                    .state = crate::detect::AgentState::Idle;
                server
                    .pending_alt_screen_reads
                    .push(test_pending_alt_screen_read(server, terminal_id.clone()));
                let idle_now = Instant::now();
                assert!(server
                    .deferred_alt_screen_reads
                    .nonempty_buckets_have_release_source(&server.pending_alt_screen_reads, &[]));
                server.alt_screen_target_resolution_count.set(0);
                server
                    .deferred_alt_screen_reads
                    .terminal_queue_examination_count = 0;

                for request_idx in 0..BACKLOG {
                    let (message, _response_rx) = test_api_message(
                        &format!("deferred-{request_idx}"),
                        api::schema::Method::PaneSendInput(api::schema::PaneSendInputParams {
                            pane_id: pane_id.clone(),
                            text: String::new(),
                            keys: Vec::new(),
                        }),
                    );
                    server.handle_api_request_with_shutdown_check(message);
                }
                assert!(server
                    .deferred_alt_screen_reads
                    .nonempty_buckets_have_release_source(&server.pending_alt_screen_reads, &[]));
                let intake_resolutions = server.alt_screen_target_resolution_count.get();
                crate::layout::reset_pane_ids_visited();

                for _ in 0..4 {
                    assert!(!server.process_pending_alt_screen_reads(idle_now));
                    assert!(server
                        .deferred_alt_screen_reads
                        .nonempty_buckets_have_release_source(
                            &server.pending_alt_screen_reads,
                            &[]
                        ));
                }
                let idle_pass_resolutions = server.alt_screen_target_resolution_count.get();
                let idle_layout_pane_visits = crate::layout::pane_ids_visited();
                let idle_queue_examinations = server
                    .deferred_alt_screen_reads
                    .terminal_queue_examination_count;

                server.pending_alt_screen_reads.clear();
                assert!(server
                    .deferred_alt_screen_reads
                    .nonempty_buckets_have_release_source(
                        &server.pending_alt_screen_reads,
                        std::slice::from_ref(&terminal_id)
                    ));
                let mut dispatched = 0usize;
                assert!(!server.release_deferred_alt_screen_terminals_with(
                    [terminal_id],
                    |_, _, _| {
                        dispatched += 1;
                        false
                    }
                ));
                assert!(server
                    .deferred_alt_screen_reads
                    .nonempty_buckets_have_release_source(&server.pending_alt_screen_reads, &[]));
                observations.push((
                    pane_count,
                    intake_resolutions,
                    idle_pass_resolutions,
                    idle_layout_pane_visits,
                    idle_queue_examinations,
                    dispatched,
                    server
                        .deferred_alt_screen_reads
                        .terminal_queue_examination_count,
                    server.deferred_alt_screen_reads.is_empty(),
                ));
            });
        }

        assert_eq!(
            observations,
            [
                (1, BACKLOG, BACKLOG, 0, 0, BACKLOG, 1, true),
                (15, BACKLOG, BACKLOG, 0, 0, BACKLOG, 1, true),
            ]
        );
    }

    #[test]
    fn mfinal_alt_screen_read_rejects_agent_alias_rebound_before_app_dispatch() {
        with_terminal_session_test_server(|server, first_terminal, _, _| {
            let second_pane =
                server.app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
            server.app.state.ensure_test_terminals();
            let second_terminal = server.app.state.workspaces[0]
                .terminal_id(second_pane)
                .expect("second terminal")
                .clone();
            let (first_runtime, mut first_input_rx) =
                crate::terminal::TerminalRuntime::test_with_channel_capacity(80, 24, 1);
            let (second_runtime, mut second_input_rx) =
                crate::terminal::TerminalRuntime::test_with_channel_capacity(80, 24, 1);
            server
                .app
                .terminal_runtimes
                .insert(first_terminal.clone(), first_runtime);
            server
                .app
                .terminal_runtimes
                .insert(second_terminal.clone(), second_runtime);
            server
                .app
                .state
                .terminals
                .get_mut(&first_terminal)
                .expect("first terminal state")
                .set_agent_name("worker".into());
            server
                .app
                .state
                .terminals
                .get_mut(&second_terminal)
                .expect("second terminal state")
                .set_agent_name("other".into());
            server
                .pending_alt_screen_reads
                .push(test_pending_alt_screen_read(server, first_terminal.clone()));

            let methods = [
                api::schema::Method::AgentSend(api::schema::AgentSendParams {
                    target: "worker".into(),
                    text: "must-stay-on-a".into(),
                }),
                api::schema::Method::AgentSendKeys(api::schema::AgentSendKeysParams {
                    target: "worker".into(),
                    keys: vec!["enter".into()],
                }),
                api::schema::Method::AgentPrompt(api::schema::AgentPromptParams {
                    target: "worker".into(),
                    text: "must-stay-on-a".into(),
                    expected_terminal_id: None,
                    wait: None,
                }),
            ];
            let mut responses = Vec::new();
            for (index, method) in methods.into_iter().enumerate() {
                let (message, response_rx) = test_api_message(&format!("rebound-{index}"), method);
                server.handle_api_request_with_shutdown_check(message);
                responses.push(response_rx);
            }

            server
                .app
                .state
                .terminals
                .get_mut(&first_terminal)
                .expect("first terminal state")
                .set_agent_name("retired".into());
            server
                .app
                .state
                .terminals
                .get_mut(&second_terminal)
                .expect("second terminal state")
                .set_agent_name("worker".into());
            server.pending_alt_screen_reads.clear();
            server
                .pending_alt_screen_reads
                .push(test_pending_alt_screen_read(server, second_terminal));
            server.alt_screen_target_resolution_count.set(0);

            let _ = server.release_deferred_alt_screen_terminals([first_terminal]);
            assert_eq!(server.alt_screen_target_resolution_count.get(), 3);
            assert!(server.last_app_api_caller.get().is_none());
            for (index, response_rx) in responses.into_iter().enumerate() {
                let response = response_rx
                    .recv_timeout(Duration::from_millis(100))
                    .expect("rebound response");
                let error: api::schema::ErrorResponse =
                    serde_json::from_str(&response).expect("structured rebound refusal");
                assert_eq!(error.id, format!("rebound-{index}"));
                assert_eq!(error.error.code, "agent_target_changed");
            }
            assert!(matches!(
                first_input_rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ));
            assert!(matches!(
                second_input_rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ));
        });
    }

    #[test]
    fn mfinal_alt_screen_read_stable_target_preserves_socket_caller_at_app_boundary() {
        with_terminal_session_test_server(|server, terminal_id, _, pane_id| {
            let (runtime, mut input_rx) =
                crate::terminal::TerminalRuntime::test_with_channel_capacity(80, 24, 1);
            server
                .app
                .terminal_runtimes
                .insert(terminal_id.clone(), runtime);
            server
                .pending_alt_screen_reads
                .push(test_pending_alt_screen_read(server, terminal_id.clone()));
            let (message, response_rx) = test_api_message(
                "stable-caller",
                api::schema::Method::PaneSendInput(api::schema::PaneSendInputParams {
                    pane_id,
                    text: "stable".into(),
                    keys: Vec::new(),
                }),
            );
            let expected_caller = message.caller;
            assert!(server.last_app_api_caller.get().is_none());
            server.handle_api_request_with_shutdown_check(message);

            server.pending_alt_screen_reads.clear();
            server.alt_screen_target_resolution_count.set(0);
            assert!(!server.release_deferred_alt_screen_terminals([terminal_id]));
            assert_eq!(server.alt_screen_target_resolution_count.get(), 1);
            assert_eq!(server.last_app_api_caller.get(), Some(expected_caller));
            assert_eq!(
                input_rx.try_recv().expect("stable target input").as_ref(),
                b"stable"
            );
            let response = response_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("stable target response");
            assert!(serde_json::from_str::<api::schema::SuccessResponse>(&response).is_ok());
        });
    }

    #[test]
    fn mfinal_deferred_alt_screen_queue_restore_merges_without_overwrite() {
        let terminal_id = crate::terminal::TerminalId::alloc();
        let mut deferred = DeferredAltScreenRequests::default();
        let (first, _first_response_rx) = test_api_message(
            "first",
            api::schema::Method::PaneSendInput(api::schema::PaneSendInputParams {
                pane_id: "w1:p1".into(),
                text: "first".into(),
                keys: Vec::new(),
            }),
        );
        deferred.defer_request(terminal_id.clone(), first);
        let (second, _second_response_rx) = test_api_message(
            "second",
            api::schema::Method::PaneSendInput(api::schema::PaneSendInputParams {
                pane_id: "w1:p1".into(),
                text: "second".into(),
                keys: Vec::new(),
            }),
        );
        let mut retained = VecDeque::new();
        retained.push_back(DeferredAltScreenItem::Request(Box::new(second)));

        deferred.restore_terminal_queue(terminal_id.clone(), retained);

        let ids = deferred.terminal_queues[&terminal_id]
            .iter()
            .filter_map(|item| match item {
                DeferredAltScreenItem::Request(message) => Some(message.request.id.as_str()),
                DeferredAltScreenItem::HandoffBarrier(_) => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(ids, ["first", "second"]);
    }

    #[test]
    fn mfinal_alt_screen_read_defers_every_input_method_for_only_its_terminal() {
        with_terminal_session_test_server(|server, terminal_id, _, pane_id| {
            let second_pane =
                server.app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
            server.app.state.ensure_test_terminals();
            let second_terminal_id = server.app.state.workspaces[0]
                .terminal_id(second_pane)
                .expect("second terminal")
                .clone();
            let second_pane_number = server.app.state.workspaces[0]
                .public_pane_number(second_pane)
                .expect("second public pane number");
            let second_pane_id = crate::workspace::public_pane_id_for_number(
                &server.app.state.workspaces[0].id,
                second_pane_number,
            );
            server
                .app
                .state
                .terminals
                .get_mut(&terminal_id)
                .expect("target terminal")
                .set_agent_name("reader".into());
            server
                .app
                .state
                .terminals
                .get_mut(&second_terminal_id)
                .expect("second terminal state")
                .set_agent_name("other".into());
            let pending = test_pending_alt_screen_read(server, terminal_id.clone());
            server.pending_alt_screen_reads.push(pending);

            let matching_methods = [
                api::schema::Method::PaneSendInput(api::schema::PaneSendInputParams {
                    pane_id: pane_id.clone(),
                    text: "input".into(),
                    keys: Vec::new(),
                }),
                api::schema::Method::PaneSendText(api::schema::PaneSendTextParams {
                    pane_id: pane_id.clone(),
                    text: "text".into(),
                }),
                api::schema::Method::PaneSendKeys(api::schema::PaneSendKeysParams {
                    pane_id: pane_id.clone(),
                    keys: vec!["enter".into()],
                }),
                api::schema::Method::AgentSend(api::schema::AgentSendParams {
                    target: "reader".into(),
                    text: "send".into(),
                }),
                api::schema::Method::AgentSendKeys(api::schema::AgentSendKeysParams {
                    target: "reader".into(),
                    keys: vec!["enter".into()],
                }),
                api::schema::Method::AgentPrompt(api::schema::AgentPromptParams {
                    target: "reader".into(),
                    text: "prompt".into(),
                    expected_terminal_id: None,
                    wait: None,
                }),
                api::schema::Method::AgentStart(api::schema::AgentStartParams {
                    name: "launched".into(),
                    kind: "codex".into(),
                    pane_id: pane_id.clone(),
                    args: Vec::new(),
                    timeout_ms: None,
                }),
            ];
            for method in matching_methods {
                assert!(matches!(
                    server.alt_screen_read_conflict(&api::schema::Request {
                        id: "matching".into(),
                        method,
                    }),
                    AltScreenReadConflict::DeferTerminal(ref deferred_terminal_id)
                        if deferred_terminal_id == &terminal_id
                ));
            }

            assert!(matches!(
                server.alt_screen_read_conflict(&api::schema::Request {
                    id: "other".into(),
                    method: api::schema::Method::PaneSendInput(api::schema::PaneSendInputParams {
                        pane_id: second_pane_id,
                        text: "other".into(),
                        keys: Vec::new(),
                    },),
                }),
                AltScreenReadConflict::None
            ));
            assert!(matches!(
                server.alt_screen_read_conflict(&api::schema::Request {
                    id: "settings".into(),
                    method: api::schema::Method::PaneInputSet(api::schema::PaneInputSetParams {
                        pane_id,
                        right_click: Default::default(),
                    },),
                }),
                AltScreenReadConflict::None
            ));
            assert!(matches!(
                server.alt_screen_read_conflict(&api::schema::Request {
                    id: "handoff".into(),
                    method: api::schema::Method::ServerLiveHandoff(Default::default()),
                }),
                AltScreenReadConflict::DeferHandoff(ref terminal_ids)
                    if terminal_ids == std::slice::from_ref(&terminal_id)
            ));
        });
    }

    #[test]
    fn mfinal_alt_screen_read_releases_deferred_input_in_arrival_order() {
        with_terminal_session_test_server(|server, terminal_id, _, pane_id| {
            let (runtime, mut input_rx) =
                crate::terminal::TerminalRuntime::test_with_channel_capacity(80, 24, 2);
            server
                .app
                .terminal_runtimes
                .insert(terminal_id.clone(), runtime);
            let pending = test_pending_alt_screen_read(server, terminal_id.clone());
            server.pending_alt_screen_reads.push(pending);

            let (first, first_rx) = test_api_message(
                "first",
                api::schema::Method::PaneSendInput(api::schema::PaneSendInputParams {
                    pane_id: pane_id.clone(),
                    text: "first".into(),
                    keys: Vec::new(),
                }),
            );
            let (second, second_rx) = test_api_message(
                "second",
                api::schema::Method::PaneSendInput(api::schema::PaneSendInputParams {
                    pane_id,
                    text: "second".into(),
                    keys: Vec::new(),
                }),
            );
            server.handle_api_request_with_shutdown_check(first);
            server.handle_api_request_with_shutdown_check(second);

            assert!(matches!(
                input_rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ));
            assert!(matches!(
                first_rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ));
            assert!(matches!(
                second_rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ));

            server.pending_alt_screen_reads.clear();
            assert!(!server.release_deferred_alt_screen_terminals([terminal_id]));
            assert_eq!(input_rx.try_recv().expect("first input").as_ref(), b"first");
            assert_eq!(
                input_rx.try_recv().expect("second input").as_ref(),
                b"second"
            );
            for response_rx in [first_rx, second_rx] {
                let response = response_rx
                    .recv_timeout(Duration::from_millis(100))
                    .expect("deferred response");
                let parsed: api::schema::SuccessResponse =
                    serde_json::from_str(&response).expect("success response");
                assert_eq!(parsed.result, api::schema::ResponseResult::Ok {});
            }
        });
    }

    #[test]
    fn mfinal_alt_screen_read_releases_ready_terminal_without_cross_terminal_blocking() {
        with_terminal_session_test_server(|server, first_terminal_id, _, first_pane_id| {
            let second_pane =
                server.app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
            server.app.state.ensure_test_terminals();
            let second_terminal_id = server.app.state.workspaces[0]
                .terminal_id(second_pane)
                .expect("second terminal")
                .clone();
            let second_pane_number = server.app.state.workspaces[0]
                .public_pane_number(second_pane)
                .expect("second public pane number");
            let second_pane_id = crate::workspace::public_pane_id_for_number(
                &server.app.state.workspaces[0].id,
                second_pane_number,
            );
            let (first_runtime, mut first_input_rx) =
                crate::terminal::TerminalRuntime::test_with_channel_capacity(80, 24, 1);
            let (second_runtime, mut second_input_rx) =
                crate::terminal::TerminalRuntime::test_with_channel_capacity(80, 24, 1);
            server
                .app
                .terminal_runtimes
                .insert(first_terminal_id.clone(), first_runtime);
            server
                .app
                .terminal_runtimes
                .insert(second_terminal_id.clone(), second_runtime);
            server
                .pending_alt_screen_reads
                .push(test_pending_alt_screen_read(
                    server,
                    first_terminal_id.clone(),
                ));
            server
                .pending_alt_screen_reads
                .push(test_pending_alt_screen_read(
                    server,
                    second_terminal_id.clone(),
                ));

            let (first, first_response_rx) = test_api_message(
                "first-target",
                api::schema::Method::PaneSendInput(api::schema::PaneSendInputParams {
                    pane_id: first_pane_id,
                    text: "first".into(),
                    keys: Vec::new(),
                }),
            );
            let (second, second_response_rx) = test_api_message(
                "second-target",
                api::schema::Method::PaneSendInput(api::schema::PaneSendInputParams {
                    pane_id: second_pane_id,
                    text: "second".into(),
                    keys: Vec::new(),
                }),
            );
            server.handle_api_request_with_shutdown_check(first);
            server.handle_api_request_with_shutdown_check(second);

            server
                .pending_alt_screen_reads
                .retain(|pending| pending.terminal_id == first_terminal_id);
            server.release_deferred_alt_screen_terminals([second_terminal_id]);
            assert_eq!(
                second_input_rx
                    .try_recv()
                    .expect("ready second target input")
                    .as_ref(),
                b"second"
            );
            let second_response = second_response_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("ready second target response");
            let parsed: api::schema::SuccessResponse =
                serde_json::from_str(&second_response).expect("success response");
            assert_eq!(parsed.result, api::schema::ResponseResult::Ok {});
            assert!(matches!(
                first_input_rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ));
            assert!(matches!(
                first_response_rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ));

            server.pending_alt_screen_reads.clear();
            server.release_deferred_alt_screen_terminals([first_terminal_id]);
            assert_eq!(
                first_input_rx
                    .try_recv()
                    .expect("first target input")
                    .as_ref(),
                b"first"
            );
            let response = first_response_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("deferred first target response");
            let parsed: api::schema::SuccessResponse =
                serde_json::from_str(&response).expect("success response");
            assert_eq!(parsed.result, api::schema::ResponseResult::Ok {});
        });
    }

    #[test]
    fn mfinal_alt_screen_read_keeps_pane_input_set_routing_immediate() {
        with_terminal_session_test_server(|server, terminal_id, _, pane_id| {
            let pending = test_pending_alt_screen_read(server, terminal_id);
            server.pending_alt_screen_reads.push(pending);

            let (input, input_response_rx) = test_api_message(
                "blocked-input",
                api::schema::Method::PaneSendInput(api::schema::PaneSendInputParams {
                    pane_id: pane_id.clone(),
                    text: "blocked".into(),
                    keys: Vec::new(),
                }),
            );
            server.handle_api_request_with_shutdown_check(input);

            let (settings, _settings_response_rx) = test_api_message(
                "settings",
                api::schema::Method::PaneInputSet(api::schema::PaneInputSetParams {
                    pane_id,
                    right_click: Default::default(),
                }),
            );
            assert!(matches!(
                server.alt_screen_read_conflict(&settings.request),
                AltScreenReadConflict::None
            ));
            assert!(matches!(
                input_response_rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ));
            assert_eq!(server.deferred_alt_screen_reads.len(), 1);
        });
    }

    #[test]
    fn mfinal_alt_screen_read_real_dispatch_runs_pre_handoff_input_before_shutdown() {
        with_terminal_session_test_server(|server, terminal_id, _, pane_id| {
            let (runtime, mut input_rx) =
                crate::terminal::TerminalRuntime::test_with_channel_capacity(80, 24, 2);
            server
                .app
                .terminal_runtimes
                .insert(terminal_id.clone(), runtime);
            server
                .pending_alt_screen_reads
                .push(test_pending_alt_screen_read(server, terminal_id.clone()));

            let (before, before_response_rx) = test_api_message(
                "before-handoff",
                api::schema::Method::PaneSendInput(api::schema::PaneSendInputParams {
                    pane_id: pane_id.clone(),
                    text: "before".into(),
                    keys: Vec::new(),
                }),
            );
            let (handoff, handoff_response_rx) = test_api_message(
                "handoff",
                api::schema::Method::ServerLiveHandoff(Default::default()),
            );
            let (after, after_response_rx) = test_api_message(
                "after-handoff",
                api::schema::Method::PaneSendInput(api::schema::PaneSendInputParams {
                    pane_id,
                    text: "after".into(),
                    keys: Vec::new(),
                }),
            );
            server.handle_api_request_with_shutdown_check(before);
            server.handle_api_request_with_shutdown_check(handoff);
            server.handle_api_request_with_shutdown_check(after);

            server.pending_alt_screen_reads.clear();
            server.test_live_handoff_results.push_back(Ok(()));
            assert!(server.release_deferred_alt_screen_terminals([terminal_id]));

            assert_eq!(
                input_rx.try_recv().expect("pre-handoff input").as_ref(),
                b"before"
            );
            assert!(matches!(
                input_rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ));
            let before_response = before_response_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("pre-handoff response");
            assert!(serde_json::from_str::<api::schema::SuccessResponse>(&before_response).is_ok());
            let handoff_response = handoff_response_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("handoff response");
            assert!(
                serde_json::from_str::<api::schema::SuccessResponse>(&handoff_response).is_ok()
            );
            let after_response = after_response_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("post-handoff response");
            let error: api::schema::ErrorResponse =
                serde_json::from_str(&after_response).expect("server stopping response");
            assert_eq!(error.error.code, "server_unavailable");
            assert!(server.deferred_alt_screen_reads.is_empty());
        });
    }

    #[test]
    fn mfinal_alt_screen_read_real_dispatch_preserves_pre_handoff_input_without_suffix() {
        with_terminal_session_test_server(|server, terminal_id, _, pane_id| {
            let (runtime, mut input_rx) =
                crate::terminal::TerminalRuntime::test_with_channel_capacity(80, 24, 1);
            server
                .app
                .terminal_runtimes
                .insert(terminal_id.clone(), runtime);
            server
                .pending_alt_screen_reads
                .push(test_pending_alt_screen_read(server, terminal_id.clone()));

            let (before, before_response_rx) = test_api_message(
                "before-handoff",
                api::schema::Method::PaneSendInput(api::schema::PaneSendInputParams {
                    pane_id,
                    text: "before".into(),
                    keys: Vec::new(),
                }),
            );
            let (handoff, handoff_response_rx) = test_api_message(
                "handoff",
                api::schema::Method::ServerLiveHandoff(Default::default()),
            );
            server.handle_api_request_with_shutdown_check(before);
            server.handle_api_request_with_shutdown_check(handoff);

            server.pending_alt_screen_reads.clear();
            server.test_live_handoff_results.push_back(Ok(()));
            assert!(server.release_deferred_alt_screen_terminals([terminal_id]));

            assert_eq!(
                input_rx.try_recv().expect("pre-handoff input").as_ref(),
                b"before"
            );
            let before_response = before_response_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("pre-handoff response");
            assert!(serde_json::from_str::<api::schema::SuccessResponse>(&before_response).is_ok());
            let handoff_response = handoff_response_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("handoff response");
            assert!(
                serde_json::from_str::<api::schema::SuccessResponse>(&handoff_response).is_ok()
            );
            assert!(server.deferred_alt_screen_reads.is_empty());
        });
    }

    #[test]
    fn mfinal_alt_screen_read_real_dispatch_keeps_barrier_behind_new_traversal() {
        with_terminal_session_test_server(|server, terminal_id, _, pane_id| {
            let (runtime, mut input_rx) =
                crate::terminal::TerminalRuntime::test_with_channel_capacity(80, 24, 16);
            runtime.test_process_pty_bytes(b"\x1b[?1049h\x1b[?1000h\x1b[?1006halternate-screen");
            server
                .app
                .terminal_runtimes
                .insert(terminal_id.clone(), runtime);
            let terminal = server
                .app
                .state
                .terminals
                .get_mut(&terminal_id)
                .expect("terminal");
            terminal.detected_agent = Some(crate::detect::Agent::Claude);
            terminal.state = crate::detect::AgentState::Idle;
            server
                .pending_alt_screen_reads
                .push(test_pending_alt_screen_read(server, terminal_id.clone()));

            let (read, read_response_rx) = test_api_message(
                "read-before-handoff",
                api::schema::Method::PaneRead(api::schema::PaneReadParams {
                    pane_id: pane_id.clone(),
                    source: api::schema::ReadSource::Recent,
                    lines: Some(120),
                    format: api::schema::ReadFormat::Text,
                    strip_ansi: true,
                    intent: api::schema::ReadIntent::Interactive,
                }),
            );
            let (later, later_response_rx) = test_api_message(
                "later-before-handoff",
                api::schema::Method::PaneSendInput(api::schema::PaneSendInputParams {
                    pane_id,
                    text: "later".into(),
                    keys: Vec::new(),
                }),
            );
            server
                .deferred_alt_screen_reads
                .defer_request(terminal_id.clone(), read);
            server
                .deferred_alt_screen_reads
                .defer_request(terminal_id.clone(), later);
            let (handoff, handoff_response_rx) = test_api_message(
                "handoff",
                api::schema::Method::ServerLiveHandoff(Default::default()),
            );
            server.handle_api_request_with_shutdown_check(handoff);

            server.pending_alt_screen_reads.clear();
            server.test_live_handoff_results.push_back(Ok(()));
            let _ = server.release_deferred_alt_screen_terminals([terminal_id.clone()]);

            assert_eq!(server.pending_alt_screen_reads.len(), 1);
            assert!(matches!(
                read_response_rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ));
            assert!(matches!(
                later_response_rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ));
            assert!(matches!(
                handoff_response_rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ));
            while let Ok(bytes) = input_rx.try_recv() {
                assert_ne!(bytes.as_ref(), b"later");
            }
            let queue = server
                .deferred_alt_screen_reads
                .terminal_queues
                .get(&terminal_id)
                .expect("queue retained behind new traversal");
            assert!(matches!(
                queue.front(),
                Some(DeferredAltScreenItem::Request(message))
                    if message.request.id == "later-before-handoff"
            ));
            assert!(matches!(
                queue.back(),
                Some(DeferredAltScreenItem::HandoffBarrier(_))
            ));
            assert_eq!(server.deferred_alt_screen_reads.handoffs.len(), 1);
        });
    }

    #[test]
    fn mfinal_alt_screen_read_keeps_handoff_order_without_blocking_other_terminals() {
        with_terminal_session_test_server(|server, first_terminal_id, _, first_pane_id| {
            let second_pane =
                server.app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
            server.app.state.ensure_test_terminals();
            let second_terminal_id = server.app.state.workspaces[0]
                .terminal_id(second_pane)
                .expect("second terminal")
                .clone();
            let second_pane_number = server.app.state.workspaces[0]
                .public_pane_number(second_pane)
                .expect("second public pane number");
            let second_pane_id = crate::workspace::public_pane_id_for_number(
                &server.app.state.workspaces[0].id,
                second_pane_number,
            );
            let (first_runtime, mut first_input_rx) =
                crate::terminal::TerminalRuntime::test_with_channel_capacity(80, 24, 1);
            let (second_runtime, mut second_input_rx) =
                crate::terminal::TerminalRuntime::test_with_channel_capacity(80, 24, 1);
            server
                .app
                .terminal_runtimes
                .insert(first_terminal_id.clone(), first_runtime);
            server
                .app
                .terminal_runtimes
                .insert(second_terminal_id, second_runtime);
            server
                .pending_alt_screen_reads
                .push(test_pending_alt_screen_read(
                    server,
                    first_terminal_id.clone(),
                ));

            let (handoff, handoff_response_rx) = test_api_message(
                "handoff",
                api::schema::Method::ServerLiveHandoff(Default::default()),
            );
            let (second, second_response_rx) = test_api_message(
                "second",
                api::schema::Method::PaneSendInput(api::schema::PaneSendInputParams {
                    pane_id: second_pane_id,
                    text: "second".into(),
                    keys: Vec::new(),
                }),
            );
            let (first, first_response_rx) = test_api_message(
                "first",
                api::schema::Method::PaneSendInput(api::schema::PaneSendInputParams {
                    pane_id: first_pane_id,
                    text: "first".into(),
                    keys: Vec::new(),
                }),
            );
            server.handle_api_request_with_shutdown_check(handoff);
            server.handle_api_request_with_shutdown_check(second);
            server.handle_api_request_with_shutdown_check(first);

            assert_eq!(
                second_input_rx
                    .try_recv()
                    .expect("other terminal input")
                    .as_ref(),
                b"second"
            );
            let response = second_response_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("other terminal response");
            assert!(serde_json::from_str::<api::schema::SuccessResponse>(&response).is_ok());
            assert!(matches!(
                first_input_rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ));
            assert_eq!(server.deferred_alt_screen_reads.len(), 2);

            server.pending_alt_screen_reads.clear();
            let mut dispatch_order = Vec::new();
            server.release_deferred_alt_screen_terminals_with(
                [first_terminal_id],
                |server, _, msg| {
                    dispatch_order.push(msg.request.id.clone());
                    if matches!(
                        msg.request.method,
                        api::schema::Method::ServerLiveHandoff(_)
                    ) {
                        let response = serde_json::to_string(&api::schema::SuccessResponse {
                            id: msg.request.id,
                            result: api::schema::ResponseResult::Ok {},
                        })
                        .expect("handoff response");
                        let _ = msg.respond_to.send(response);
                        server.finish_live_handoff_shutdown();
                        true
                    } else {
                        server.handle_api_request_with_shutdown_check(msg)
                    }
                },
            );

            assert_eq!(dispatch_order, ["handoff"]);
            let handoff_response = handoff_response_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("handoff response");
            assert!(
                serde_json::from_str::<api::schema::SuccessResponse>(&handoff_response).is_ok()
            );
            let first_response = first_response_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("post-handoff response");
            let error: api::schema::ErrorResponse =
                serde_json::from_str(&first_response).expect("server stopping response");
            assert_eq!(error.error.code, "server_unavailable");
            assert!(matches!(
                first_input_rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ));
        });
    }

    #[test]
    fn mfinal_alt_screen_read_terminal_removal_releases_deferred_request_as_missing() {
        with_terminal_session_test_server(|server, _, _, _| {
            let target_pane =
                server.app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
            server.app.state.ensure_test_terminals();
            let target_terminal = server.app.state.workspaces[0]
                .terminal_id(target_pane)
                .expect("target terminal")
                .clone();
            let target_pane_number = server.app.state.workspaces[0]
                .public_pane_number(target_pane)
                .expect("target public pane number");
            let target_pane_id = crate::workspace::public_pane_id_for_number(
                &server.app.state.workspaces[0].id,
                target_pane_number,
            );
            server.app.terminal_runtimes.insert(
                target_terminal.clone(),
                crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b""),
            );
            server
                .pending_alt_screen_reads
                .push(test_pending_alt_screen_read(
                    server,
                    target_terminal.clone(),
                ));
            let (message, response_rx) = test_api_message(
                "removed-during-read",
                api::schema::Method::PaneSendInput(api::schema::PaneSendInputParams {
                    pane_id: target_pane_id,
                    text: "body".into(),
                    keys: Vec::new(),
                }),
            );
            server.handle_api_request_with_shutdown_check(message);

            assert!(!server.app.state.workspaces[0].close_pane(target_pane));
            server.app.state.terminals.remove(&target_terminal);
            server.app.terminal_runtimes.remove(&target_terminal);
            let completed = server.poll_pending_alt_screen_reads(Instant::now());
            assert_eq!(completed, [target_terminal]);
            assert!(!server.release_deferred_alt_screen_terminals(completed));

            let response = response_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("missing-target response");
            let error: api::schema::ErrorResponse =
                serde_json::from_str(&response).expect("structured missing-target response");
            assert_eq!(error.error.code, "pane_not_found");
            assert!(server.deferred_alt_screen_reads.is_empty());
        });
    }

    #[test]
    fn mfinal_alt_screen_read_terminal_removal_preserves_handoff_barrier_order() {
        for handoff_succeeds in [true, false] {
            with_terminal_session_test_server(|server, first_terminal, _, _| {
                let target_pane = server.app.state.workspaces[0]
                    .test_split(ratatui::layout::Direction::Horizontal);
                server.app.state.ensure_test_terminals();
                let target_terminal = server.app.state.workspaces[0]
                    .terminal_id(target_pane)
                    .expect("target terminal")
                    .clone();
                let target_pane_number = server.app.state.workspaces[0]
                    .public_pane_number(target_pane)
                    .expect("target public pane number");
                let target_pane_id = crate::workspace::public_pane_id_for_number(
                    &server.app.state.workspaces[0].id,
                    target_pane_number,
                );
                server.app.terminal_runtimes.insert(
                    target_terminal.clone(),
                    crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b""),
                );
                for terminal_id in [first_terminal.clone(), target_terminal.clone()] {
                    server
                        .pending_alt_screen_reads
                        .push(test_pending_alt_screen_read(server, terminal_id));
                }

                let (handoff, handoff_response_rx) = test_api_message(
                    "handoff",
                    api::schema::Method::ServerLiveHandoff(Default::default()),
                );
                let (before, before_response_rx) = test_api_message(
                    "removed-before-handoff",
                    api::schema::Method::PaneSendInput(api::schema::PaneSendInputParams {
                        pane_id: target_pane_id.clone(),
                        text: "before".into(),
                        keys: Vec::new(),
                    }),
                );
                let (after, after_response_rx) = test_api_message(
                    "removed-behind-handoff",
                    api::schema::Method::PaneSendInput(api::schema::PaneSendInputParams {
                        pane_id: target_pane_id,
                        text: "after".into(),
                        keys: Vec::new(),
                    }),
                );
                server.handle_api_request_with_shutdown_check(before);
                server.handle_api_request_with_shutdown_check(handoff);
                server.handle_api_request_with_shutdown_check(after);

                assert!(!server.app.state.workspaces[0].close_pane(target_pane));
                server.app.state.terminals.remove(&target_terminal);
                server.app.terminal_runtimes.remove(&target_terminal);
                let completed = server.poll_pending_alt_screen_reads(Instant::now());
                assert!(completed.contains(&target_terminal));
                server
                    .pending_alt_screen_reads
                    .push(test_pending_alt_screen_read(server, first_terminal.clone()));
                assert!(!server.release_deferred_alt_screen_terminals([target_terminal]));

                let before_response = before_response_rx
                    .recv_timeout(Duration::from_millis(100))
                    .expect("removed pre-handoff target response");
                let before_error: api::schema::ErrorResponse =
                    serde_json::from_str(&before_response).expect("structured target response");
                assert_eq!(before_error.error.code, "pane_not_found");
                assert!(matches!(
                    after_response_rx.try_recv(),
                    Err(std::sync::mpsc::TryRecvError::Empty)
                ));
                assert!(matches!(
                    handoff_response_rx.try_recv(),
                    Err(std::sync::mpsc::TryRecvError::Empty)
                ));

                server.pending_alt_screen_reads.clear();
                server
                    .test_live_handoff_results
                    .push_back(if handoff_succeeds {
                        Ok(())
                    } else {
                        Err("handoff rejected".into())
                    });
                assert!(server.release_deferred_alt_screen_terminals([first_terminal]));

                let handoff_response = handoff_response_rx
                    .recv_timeout(Duration::from_millis(100))
                    .expect("released handoff response");
                if handoff_succeeds {
                    assert!(serde_json::from_str::<api::schema::SuccessResponse>(
                        &handoff_response
                    )
                    .is_ok());
                } else {
                    let error: api::schema::ErrorResponse =
                        serde_json::from_str(&handoff_response).expect("failed handoff response");
                    assert_eq!(error.error.code, "handoff_failed");
                }

                let response = after_response_rx
                    .recv_timeout(Duration::from_millis(100))
                    .expect("removed target response behind handoff");
                let error: api::schema::ErrorResponse =
                    serde_json::from_str(&response).expect("structured target response");
                assert_eq!(
                    error.error.code,
                    if handoff_succeeds {
                        "server_unavailable"
                    } else {
                        "pane_not_found"
                    }
                );
                assert!(server.deferred_alt_screen_reads.is_empty());
            });
        }
    }

    #[test]
    fn mfinal_alt_screen_read_failed_handoffs_resume_fifo_in_barrier_order() {
        with_terminal_session_test_server(|server, terminal_id, _, pane_id| {
            let (runtime, mut input_rx) =
                crate::terminal::TerminalRuntime::test_with_channel_capacity(80, 24, 2);
            server
                .app
                .terminal_runtimes
                .insert(terminal_id.clone(), runtime);
            server
                .pending_alt_screen_reads
                .push(test_pending_alt_screen_read(server, terminal_id.clone()));
            let methods = [
                (
                    "handoff-one",
                    api::schema::Method::ServerLiveHandoff(Default::default()),
                ),
                (
                    "between",
                    api::schema::Method::PaneSendInput(api::schema::PaneSendInputParams {
                        pane_id: pane_id.clone(),
                        text: "between".into(),
                        keys: Vec::new(),
                    }),
                ),
                (
                    "handoff-two",
                    api::schema::Method::ServerLiveHandoff(Default::default()),
                ),
                (
                    "after",
                    api::schema::Method::PaneSendInput(api::schema::PaneSendInputParams {
                        pane_id,
                        text: "after".into(),
                        keys: Vec::new(),
                    }),
                ),
            ];
            let mut responses = Vec::new();
            for (id, method) in methods {
                let (message, response_rx) = test_api_message(id, method);
                server.handle_api_request_with_shutdown_check(message);
                responses.push((id, response_rx));
            }

            server.pending_alt_screen_reads.clear();
            server.test_live_handoff_results.extend([
                Err("first handoff rejected".into()),
                Err("second handoff rejected".into()),
            ]);
            assert!(server.release_deferred_alt_screen_terminals([terminal_id]));

            assert_eq!(
                input_rx.try_recv().expect("between input").as_ref(),
                b"between"
            );
            assert_eq!(input_rx.try_recv().expect("after input").as_ref(), b"after");
            for (id, response_rx) in responses {
                let response = response_rx
                    .recv_timeout(Duration::from_millis(100))
                    .expect("deferred response");
                if id.starts_with("handoff") {
                    let error: api::schema::ErrorResponse =
                        serde_json::from_str(&response).expect("handoff failure response");
                    assert_eq!(error.error.code, "handoff_failed");
                } else {
                    assert!(
                        serde_json::from_str::<api::schema::SuccessResponse>(&response).is_ok()
                    );
                }
            }
            assert!(server.deferred_alt_screen_reads.is_empty());
        });
    }

    #[test]
    fn mfinal_alt_screen_read_dispatches_deferred_prompt_only_after_restoration() {
        with_terminal_session_test_server(|server, terminal_id, _, _| {
            server
                .app
                .state
                .terminals
                .get_mut(&terminal_id)
                .expect("target terminal")
                .set_agent_name("reader".into());
            let pending = test_pending_alt_screen_read(server, terminal_id.clone());
            server.pending_alt_screen_reads.push(pending);
            let (prompt, response_rx) = test_api_message(
                "prompt",
                api::schema::Method::AgentPrompt(api::schema::AgentPromptParams {
                    target: "reader".into(),
                    text: "body".into(),
                    expected_terminal_id: None,
                    wait: None,
                }),
            );

            server.handle_api_request_with_shutdown_check(prompt);
            assert!(matches!(
                response_rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ));

            server.pending_alt_screen_reads.clear();
            server.release_deferred_alt_screen_terminals([terminal_id]);
            let response = response_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("post-restoration prompt response");
            let parsed: api::schema::ErrorResponse =
                serde_json::from_str(&response).expect("prompt refusal");
            assert_eq!(parsed.error.code, "agent_not_ready");
        });
    }

    #[test]
    fn mfinal_alt_screen_read_timeout_releases_deferred_input() {
        with_terminal_session_test_server(|server, terminal_id, _, pane_id| {
            let (runtime, mut input_rx) =
                crate::terminal::TerminalRuntime::test_with_channel_capacity(80, 24, 1);
            server
                .app
                .terminal_runtimes
                .insert(terminal_id.clone(), runtime);
            let pending = test_pending_alt_screen_read(server, terminal_id.clone());
            server.pending_alt_screen_reads.push(pending);
            let (message, response_rx) = test_api_message(
                "timeout",
                api::schema::Method::PaneSendInput(api::schema::PaneSendInputParams {
                    pane_id,
                    text: "after-timeout".into(),
                    keys: Vec::new(),
                }),
            );

            server.handle_api_request_with_shutdown_check(message);
            assert!(server
                .app
                .terminal_runtimes
                .get(&terminal_id)
                .expect("runtime")
                .screen_detection_paused());
            let completed =
                server.poll_pending_alt_screen_reads(Instant::now() + Duration::from_secs(16));
            assert!(server.pending_alt_screen_reads.is_empty());
            assert!(!server
                .app
                .terminal_runtimes
                .get(&terminal_id)
                .expect("runtime")
                .screen_detection_paused());
            server.release_deferred_alt_screen_terminals(completed);

            assert_eq!(
                input_rx.try_recv().expect("released input").as_ref(),
                b"after-timeout"
            );
            let response = response_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("released response");
            let parsed: api::schema::SuccessResponse =
                serde_json::from_str(&response).expect("success response");
            assert_eq!(parsed.result, api::schema::ResponseResult::Ok {});
        });
    }

    #[tokio::test]
    async fn mfinal_alt_screen_read_releases_deferred_requests_on_stop_and_handoff() {
        for handoff in [false, true] {
            let mut server = test_headless_server();
            let workspace = crate::workspace::Workspace::test_new("stopping read");
            let terminal_id = workspace
                .terminal_id(workspace.tabs[0].root_pane)
                .expect("terminal id")
                .clone();
            server.app.state.workspaces = vec![workspace];
            server.app.state.ensure_test_terminals();
            server.app.terminal_runtimes.insert(
                terminal_id.clone(),
                crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b""),
            );
            let pending = test_pending_alt_screen_read(&server, terminal_id.clone());
            server.pending_alt_screen_reads.push(pending);
            let (message, response_rx) = test_api_message(
                "deferred",
                api::schema::Method::PaneSendInput(api::schema::PaneSendInputParams {
                    pane_id: "w1:p1".into(),
                    text: "body".into(),
                    keys: Vec::new(),
                }),
            );
            server
                .deferred_alt_screen_reads
                .defer_request(terminal_id.clone(), message);

            if handoff {
                server.finish_live_handoff_shutdown();
            } else {
                server.initiate_shutdown();
            }

            assert!(!server
                .app
                .terminal_runtimes
                .get(&terminal_id)
                .expect("runtime")
                .screen_detection_paused());
            assert!(server.deferred_alt_screen_reads.is_empty());
            let response = response_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("stopping response");
            let parsed: api::schema::ErrorResponse =
                serde_json::from_str(&response).expect("error response");
            assert_eq!(parsed.error.code, "server_unavailable");
        }
    }

    #[test]
    fn terminal_control_rejects_second_controller_without_takeover() {
        with_terminal_session_test_server(|server, _terminal_id, terminal_id_string, _| {
            connect_pending_terminal_client(server, 7);
            assert!(
                server.handle_server_event(ServerEvent::ClientControlTerminal {
                    client_id: 7,
                    target: terminal_id_string.clone(),
                    takeover: false,
                })
            );

            connect_pending_terminal_client(server, 8);
            assert!(
                !server.handle_server_event(ServerEvent::ClientControlTerminal {
                    client_id: 8,
                    target: terminal_id_string.clone(),
                    takeover: false,
                })
            );

            assert!(server.clients.contains_key(&7));
            assert!(!server.clients.contains_key(&8));
            assert_eq!(
                server.terminal_attach_owners.get(&terminal_id_string),
                Some(&7)
            );
        });
    }

    #[test]
    fn terminal_control_takeover_replaces_existing_controller() {
        with_terminal_session_test_server(|server, _terminal_id, terminal_id_string, _| {
            connect_pending_terminal_client(server, 7);
            assert!(
                server.handle_server_event(ServerEvent::ClientControlTerminal {
                    client_id: 7,
                    target: terminal_id_string.clone(),
                    takeover: false,
                })
            );

            connect_pending_terminal_client(server, 8);
            assert!(
                server.handle_server_event(ServerEvent::ClientControlTerminal {
                    client_id: 8,
                    target: terminal_id_string.clone(),
                    takeover: true,
                })
            );

            assert!(!server.clients.contains_key(&7));
            assert!(server.clients.contains_key(&8));
            assert_eq!(
                server.terminal_attach_owners.get(&terminal_id_string),
                Some(&8)
            );
        });
    }

    #[test]
    fn terminal_observe_can_coexist_with_terminal_control() {
        with_terminal_session_test_server(|server, _terminal_id, terminal_id_string, _| {
            connect_pending_terminal_client(server, 7);
            assert!(
                server.handle_server_event(ServerEvent::ClientControlTerminal {
                    client_id: 7,
                    target: terminal_id_string.clone(),
                    takeover: false,
                })
            );

            connect_pending_terminal_client(server, 8);
            assert!(
                server.handle_server_event(ServerEvent::ClientObserveTerminal {
                    client_id: 8,
                    target: terminal_id_string.clone(),
                })
            );

            assert_eq!(
                server.terminal_attach_owners.get(&terminal_id_string),
                Some(&7)
            );
            assert!(matches!(
                server.clients.get(&8).map(|client| &client.mode),
                Some(ClientConnectionMode::TerminalObserve { terminal_id })
                    if terminal_id == &terminal_id_string
            ));
            assert_eq!(
                terminal_stream_client_ids(&server.clients, &terminal_id_string).len(),
                2
            );
        });
    }

    #[test]
    fn terminal_control_detach_sends_shutdown_before_removal() {
        with_terminal_session_test_server(|server, _terminal_id, terminal_id_string, _| {
            let control_rx = connect_pending_terminal_client_with_control_rx(server, 7);
            assert!(
                server.handle_server_event(ServerEvent::ClientControlTerminal {
                    client_id: 7,
                    target: terminal_id_string.clone(),
                    takeover: false,
                })
            );

            assert!(server.handle_server_event(ServerEvent::ClientDetach { client_id: 7 }));

            assert!(!server.clients.contains_key(&7));
            assert!(!server
                .terminal_attach_owners
                .contains_key(&terminal_id_string));
            let reason = read_server_shutdown_reason(control_rx.recv().expect("shutdown message"));
            assert_eq!(reason, Some("detached".to_owned()));
        });
    }

    #[test]
    fn controller_disconnect_does_not_promote_an_observer() {
        with_terminal_session_test_server(|server, _terminal_id, terminal_id_string, _| {
            connect_pending_terminal_client(server, 7);
            assert!(
                server.handle_server_event(ServerEvent::ClientControlTerminal {
                    client_id: 7,
                    target: terminal_id_string.clone(),
                    takeover: false,
                })
            );
            connect_pending_terminal_client(server, 8);
            assert!(
                server.handle_server_event(ServerEvent::ClientObserveTerminal {
                    client_id: 8,
                    target: terminal_id_string.clone(),
                })
            );

            assert!(server.handle_server_event(ServerEvent::ClientDisconnected { client_id: 7 }));

            assert!(!server
                .terminal_attach_owners
                .contains_key(&terminal_id_string));
            assert!(matches!(
                server.clients.get(&8).map(|client| &client.mode),
                Some(ClientConnectionMode::TerminalObserve { terminal_id })
                    if terminal_id == &terminal_id_string
            ));
            assert!(server.foreground_client_id.is_none());
        });
    }

    #[test]
    fn terminal_observe_rejects_later_attach_upgrade() {
        with_terminal_session_test_server(|server, terminal_id, terminal_id_string, _| {
            connect_pending_terminal_client(server, 7);
            assert!(
                server.handle_server_event(ServerEvent::ClientObserveTerminal {
                    client_id: 7,
                    target: terminal_id_string.clone(),
                })
            );
            assert!(
                !server.handle_server_event(ServerEvent::ClientAttachTerminal {
                    client_id: 7,
                    terminal_id: terminal_id_string,
                    takeover: true,
                })
            );

            assert!(!server.clients.contains_key(&7));
            assert!(server.terminal_attach_owners.is_empty());
            assert!(!server
                .app
                .state
                .direct_attach_resize_locks
                .contains(&terminal_id));
        });
    }

    #[test]
    fn terminal_attach_rejects_later_observe_and_clears_ownership() {
        with_terminal_session_test_server(|server, terminal_id, terminal_id_string, _| {
            connect_pending_terminal_client(server, 7);
            assert!(
                server.handle_server_event(ServerEvent::ClientAttachTerminal {
                    client_id: 7,
                    terminal_id: terminal_id_string.clone(),
                    takeover: false,
                })
            );
            assert_eq!(
                server.terminal_attach_owners.get(&terminal_id_string),
                Some(&7)
            );
            assert!(server
                .app
                .state
                .direct_attach_resize_locks
                .contains(&terminal_id));

            assert!(
                !server.handle_server_event(ServerEvent::ClientObserveTerminal {
                    client_id: 7,
                    target: terminal_id_string.clone(),
                })
            );

            assert!(!server.clients.contains_key(&7));
            assert!(server.terminal_attach_owners.is_empty());
            assert!(!server
                .app
                .state
                .direct_attach_resize_locks
                .contains(&terminal_id));
        });
    }

    fn app_client_marks_git_refresh_due_on_first_attach(render_encoding: RenderEncoding) {
        let mut server = test_headless_server();
        server
            .app
            .state
            .workspaces
            .push(crate::workspace::Workspace::test_new("test"));
        let future = Instant::now() + Duration::from_secs(60);
        server.app.last_git_remote_status_refresh = future;
        let (writer, _control_rx, _render_rx) = test_client_writer();

        assert!(server.handle_server_event(ServerEvent::ClientConnected {
            client_id: 7,
            cols: 80,
            rows: 24,
            cell_width_px: 0,
            cell_height_px: 0,
            render_encoding,
            keybindings: None,
            direct_attach_requested: false,
            direct_graphics: false,
            writer,
        }));

        assert!(server.has_app_client());
        assert!(server
            .app
            .git_refresh_deadline()
            .is_some_and(|deadline| deadline <= Instant::now()));
    }

    #[test]
    fn terminal_ansi_app_client_enables_headless_git_refresh() {
        app_client_marks_git_refresh_due_on_first_attach(RenderEncoding::TerminalAnsi);
    }

    #[test]
    fn pending_terminal_attach_client_does_not_enable_headless_git_refresh() {
        let mut server = test_headless_server();
        server
            .app
            .state
            .workspaces
            .push(crate::workspace::Workspace::test_new("test"));
        let (writer, _control_rx, _render_rx) = test_client_writer();

        assert!(server.handle_server_event(ServerEvent::ClientConnected {
            client_id: 7,
            cols: 80,
            rows: 24,
            cell_width_px: 0,
            cell_height_px: 0,
            render_encoding: RenderEncoding::TerminalAnsi,
            keybindings: None,
            direct_attach_requested: true,
            direct_graphics: false,
            writer,
        }));

        assert!(!server.has_app_client());
        assert_eq!(
            server.app.next_headless_loop_deadline_with_git_refresh(
                Instant::now(),
                false,
                server.has_app_client()
            ),
            None
        );
    }

    #[test]
    fn writerless_app_client_does_not_enable_headless_git_refresh() {
        let mut server = test_headless_server();
        server
            .app
            .state
            .workspaces
            .push(crate::workspace::Workspace::test_new("test"));
        let (writer, _control_rx, _render_rx) = test_client_writer();

        assert!(server.handle_server_event(ServerEvent::ClientConnected {
            client_id: 7,
            cols: 80,
            rows: 24,
            cell_width_px: 0,
            cell_height_px: 0,
            render_encoding: RenderEncoding::SemanticFrame,
            keybindings: None,
            direct_attach_requested: false,
            direct_graphics: false,
            writer,
        }));
        assert!(server.has_app_client());

        server.clients.get_mut(&7).expect("client").writer = None;

        assert!(!server.has_app_client());
        assert_eq!(
            server.app.next_headless_loop_deadline_with_git_refresh(
                Instant::now(),
                false,
                server.has_app_client()
            ),
            None
        );
    }

    #[test]
    fn semantic_app_client_marks_git_refresh_due_on_first_attach() {
        app_client_marks_git_refresh_due_on_first_attach(RenderEncoding::SemanticFrame);
    }

    #[test]
    fn a2_headless_without_clients_keeps_normal_git_refresh_disabled() {
        let mut server = test_headless_server();
        let mut workspace = crate::workspace::Workspace::test_new("no-client");
        workspace.tabs.clear();
        server.app.state.workspaces.push(workspace);
        let now = Instant::now();
        server.app.mark_git_status_refresh_due(now);
        assert!(server.app.git_refresh_deadline().is_some());
        assert!(!server.git_refresh_scheduled());
        server.handle_scheduled_tasks_headless(now, false);
        assert!(!server.app.git_refresh_in_flight);
    }

    async fn a2_headless_failed_git_refresh_retries_after_disconnect(panicked: bool) {
        let owned = tempfile::Builder::new()
            .prefix("a2-headless-git-")
            .tempdir()
            .unwrap();
        let mut server = test_headless_server();
        let mut workspace = crate::workspace::Workspace::test_new("worker");
        workspace.tabs.clear();
        workspace.identity_cwd = owned.path().to_path_buf();
        server.app.state.workspaces.push(workspace);
        let (writer, _control_rx, _render_rx) = test_client_writer();
        server.handle_server_event(ServerEvent::ClientConnected {
            client_id: 7,
            cols: 80,
            rows: 24,
            cell_width_px: 0,
            cell_height_px: 0,
            render_encoding: RenderEncoding::SemanticFrame,
            keybindings: None,
            direct_attach_requested: false,
            direct_graphics: false,
            writer,
        });
        assert!(server.has_app_client());
        let now = Instant::now();
        server.app.mark_git_status_refresh_due(now);
        if panicked {
            // The actual panic-to-event path is covered by app::git_refresh's worker test.
            server.app.git_refresh_in_flight = true;
            server.handle_internal_event_with_forwarding(AppEvent::GitStatusRefreshFailed {
                previous_repo_discovery_refresh: server.app.last_git_repo_discovery_refresh,
                identity_refresh_requested: false,
            });
        } else {
            crate::thread_spawn::test_hook::fail_next_spawns(1);
            server.handle_scheduled_tasks_headless(now, false);
            crate::thread_spawn::test_hook::fail_next_spawns(0);
        }
        assert!(!server.app.git_refresh_in_flight);
        assert!(server.app.git_refresh_retry_pending);
        server.remove_client(7);
        assert!(!server.has_app_client());
        assert!(
            server.git_refresh_scheduled(),
            "clientless retry was suppressed"
        );
        let retry_at = server.app.git_refresh_deadline().unwrap();
        assert_eq!(
            server.app.next_headless_loop_deadline_with_git_refresh(
                now,
                false,
                server.git_refresh_scheduled(),
            ),
            Some(retry_at)
        );
        server.handle_scheduled_tasks_headless(retry_at - Duration::from_nanos(1), false);
        assert!(!server.app.git_refresh_in_flight);
        server.handle_scheduled_tasks_headless(retry_at, false);
        assert!(server.app.git_refresh_in_flight);
        let event = tokio::time::timeout(Duration::from_secs(2), server.app.event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(&event, AppEvent::GitStatusRefreshed { .. }));
        server.handle_internal_event_with_forwarding(event);
        assert!(!server.app.git_refresh_in_flight);
        assert!(!server.app.git_refresh_retry_pending);
        assert!(!server.git_refresh_scheduled());
        server.handle_scheduled_tasks_headless(retry_at + Duration::from_secs(5), false);
        assert!(!server.app.git_refresh_in_flight);
    }

    #[tokio::test]
    async fn a2_headless_failed_git_launch_retries_once_after_disconnect() {
        a2_headless_failed_git_refresh_retries_after_disconnect(false).await;
    }

    #[tokio::test]
    async fn a2_headless_git_panic_completion_retries_once_after_disconnect() {
        a2_headless_failed_git_refresh_retries_after_disconnect(true).await;
    }

    #[test]
    fn unchanged_git_refresh_does_not_request_headless_render() {
        let mut server = test_headless_server();
        server.app.git_refresh_in_flight = true;
        let mut workspace = crate::workspace::Workspace::test_new("one");
        let workspace_id = workspace.id.clone();
        let cwd = workspace.identity_cwd.clone();
        workspace.cached_auto_label = "cached".into();
        workspace.cached_git_status_key = cwd.clone();
        workspace.cached_git_branch = None;
        server.app.state.workspaces.push(workspace);

        let changed = server.handle_internal_event_with_forwarding(AppEvent::GitStatusRefreshed {
            results: vec![crate::workspace::WorkspaceGitStatus {
                workspace_id,
                resolved_identity_cwd: cwd.clone(),
                status_cache_key: cwd,
                demand: crate::workspace::GitStatusRefreshDemand::ALL,
                auto_label: "cached".into(),
                branch: None,
                ahead_behind: None,
                space: None,
            }],
            cache_updates: Vec::new(),
        });

        assert!(!changed);
        assert!(!server.app.git_refresh_in_flight);
    }

    #[test]
    fn changed_git_refresh_requests_headless_render() {
        let mut server = test_headless_server();
        let workspace = crate::workspace::Workspace::test_new("one");
        let workspace_id = workspace.id.clone();
        let cwd = workspace.identity_cwd.clone();
        server.app.state.workspaces.push(workspace);

        let changed = server.handle_internal_event_with_forwarding(AppEvent::GitStatusRefreshed {
            results: vec![crate::workspace::WorkspaceGitStatus {
                workspace_id,
                resolved_identity_cwd: cwd.clone(),
                status_cache_key: cwd,
                demand: crate::workspace::GitStatusRefreshDemand::ALL,
                auto_label: "one".into(),
                branch: Some("changed".into()),
                ahead_behind: None,
                space: None,
            }],
            cache_updates: Vec::new(),
        });

        assert!(changed);
    }

    #[test]
    fn terminal_attach_client_exits_when_attached_pane_dies() {
        let mut server = test_headless_server();
        let workspace = crate::workspace::Workspace::test_new("attached");
        let pane_id = workspace.tabs[0].root_pane;
        server.app.state.workspaces = vec![workspace];
        server.app.state.ensure_test_terminals();
        let terminal_id = server.app.state.workspaces[0]
            .pane_state(pane_id)
            .expect("pane")
            .attached_terminal_id
            .to_string();
        let (writer, control_rx, _render_rx) = test_client_writer();

        assert!(server.handle_server_event(ServerEvent::ClientConnected {
            client_id: 7,
            cols: 80,
            rows: 24,
            cell_width_px: 0,
            cell_height_px: 0,
            render_encoding: RenderEncoding::TerminalAnsi,
            keybindings: None,
            direct_attach_requested: true,
            direct_graphics: false,
            writer,
        }));
        assert!(
            server.handle_server_event(ServerEvent::ClientAttachTerminal {
                client_id: 7,
                terminal_id: terminal_id.clone(),
                takeover: false,
            })
        );
        assert_eq!(server.terminal_attach_owners.get(&terminal_id), Some(&7));

        assert!(
            server.handle_internal_event_with_forwarding(AppEvent::PaneDied {
                pane_id,
                exit_reason: crate::platform::ChildExitReason::Exited,
            })
        );

        assert!(!server.clients.contains_key(&7));
        assert!(!server.terminal_attach_owners.contains_key(&terminal_id));
        let reason = read_server_shutdown_reason(control_rx.recv().expect("shutdown message"));
        assert_eq!(reason, Some(format!("terminal {terminal_id} exited")));
    }

    #[test]
    fn terminal_attach_scroll_moves_attached_runtime_viewport() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let _runtime_guard = rt.enter();
        let mut bytes = Vec::new();
        for line in 0..80 {
            bytes.extend_from_slice(format!("line {line:02}\r\n").as_bytes());
        }
        let runtime =
            crate::terminal::TerminalRuntime::test_with_scrollback_bytes(20, 5, 4096, &bytes);

        apply_terminal_attach_scroll(
            &runtime,
            AttachScrollSource::Wheel,
            AttachScrollDirection::Up,
            3,
            None,
            None,
            0,
        )
        .expect("scroll up");
        let metrics = runtime.scroll_metrics().expect("scroll metrics");
        assert_eq!(metrics.offset_from_bottom, 3);

        apply_terminal_attach_scroll(
            &runtime,
            AttachScrollSource::Wheel,
            AttachScrollDirection::Down,
            2,
            None,
            None,
            0,
        )
        .expect("scroll down");
        let metrics = runtime.scroll_metrics().expect("scroll metrics");
        assert_eq!(metrics.offset_from_bottom, 1);
        drop(runtime);
        drop(_runtime_guard);
        rt.shutdown_timeout(Duration::from_millis(100));
    }

    #[test]
    fn terminal_attach_input_resets_scrolled_viewport() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let _runtime_guard = rt.enter();
        let mut bytes = Vec::new();
        for line in 0..80 {
            bytes.extend_from_slice(format!("line {line:02}\r\n").as_bytes());
        }
        let (runtime, mut input_rx) =
            crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
                20, 5, 4096, &bytes, 4,
            );

        runtime.scroll_up(4);
        assert_eq!(
            runtime
                .scroll_metrics()
                .expect("scroll metrics")
                .offset_from_bottom,
            4
        );

        apply_terminal_attach_input(&runtime, b"x".to_vec()).expect("attach input");
        assert_eq!(
            runtime
                .scroll_metrics()
                .expect("scroll metrics")
                .offset_from_bottom,
            0
        );
        assert_eq!(
            input_rx.try_recv().expect("forwarded input"),
            Bytes::from("x")
        );

        drop(runtime);
        drop(_runtime_guard);
        rt.shutdown_timeout(Duration::from_millis(100));
    }

    fn with_terminal_attach_page_key_runtime(
        initial_bytes: &[u8],
        initial_scroll: usize,
        test: impl FnOnce(&crate::terminal::TerminalRuntime, &mut mpsc::Receiver<Bytes>),
    ) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let _runtime_guard = rt.enter();
        let mut bytes = initial_bytes.to_vec();
        for line in 0..80 {
            bytes.extend_from_slice(format!("line {line:02}\r\n").as_bytes());
        }
        let (runtime, mut input_rx) =
            crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
                20, 5, 4096, &bytes, 4,
            );
        if initial_scroll > 0 {
            runtime.scroll_up(initial_scroll);
        }

        test(&runtime, &mut input_rx);

        drop(runtime);
        drop(_runtime_guard);
        rt.shutdown_timeout(Duration::from_millis(100));
    }

    fn apply_terminal_attach_page_up(runtime: &crate::terminal::TerminalRuntime) {
        apply_terminal_attach_scroll(
            runtime,
            AttachScrollSource::PageKey {
                input: b"\x1b[5~".to_vec(),
            },
            AttachScrollDirection::Up,
            4,
            None,
            None,
            0,
        )
        .expect("page key");
    }

    #[test]
    fn terminal_attach_page_key_host_scrolls_plain_terminal() {
        with_terminal_attach_page_key_runtime(b"", 0, |runtime, input_rx| {
            apply_terminal_attach_page_up(runtime);

            assert_eq!(
                runtime
                    .scroll_metrics()
                    .expect("scroll metrics")
                    .offset_from_bottom,
                4
            );
            assert!(input_rx.try_recv().is_err());
        });
    }

    #[test]
    fn terminal_attach_page_key_forwards_when_mouse_reporting() {
        with_terminal_attach_page_key_runtime(b"\x1b[?1000h", 3, |runtime, input_rx| {
            apply_terminal_attach_page_up(runtime);

            assert_eq!(
                runtime
                    .scroll_metrics()
                    .expect("scroll metrics")
                    .offset_from_bottom,
                0
            );
            assert_eq!(
                input_rx.try_recv().expect("forwarded page key"),
                Bytes::from_static(b"\x1b[5~")
            );
        });
    }

    #[test]
    fn terminal_attach_page_key_forwards_when_application_cursor() {
        with_terminal_attach_page_key_runtime(b"\x1b[?1h", 3, |runtime, input_rx| {
            apply_terminal_attach_page_up(runtime);

            assert_eq!(
                runtime
                    .scroll_metrics()
                    .expect("scroll metrics")
                    .offset_from_bottom,
                0
            );
            assert_eq!(
                input_rx.try_recv().expect("forwarded page key"),
                Bytes::from_static(b"\x1b[5~")
            );
        });
    }

    #[test]
    fn terminal_attach_page_key_host_scrolls_shell_like_decckm_with_bracketed_paste() {
        with_terminal_attach_page_key_runtime(b"\x1b[?1h\x1b[?2004h", 0, |runtime, input_rx| {
            apply_terminal_attach_page_up(runtime);

            assert_eq!(
                runtime
                    .scroll_metrics()
                    .expect("scroll metrics")
                    .offset_from_bottom,
                4
            );
            assert!(input_rx.try_recv().is_err());
        });
    }

    #[test]
    fn terminal_attach_page_key_forwards_in_alternate_screen_without_mouse_reporting() {
        with_terminal_attach_page_key_runtime(b"\x1b[?1049h", 3, |runtime, input_rx| {
            apply_terminal_attach_page_up(runtime);

            assert_eq!(
                runtime
                    .scroll_metrics()
                    .expect("scroll metrics")
                    .offset_from_bottom,
                0
            );
            assert_eq!(
                input_rx.try_recv().expect("forwarded page key"),
                Bytes::from_static(b"\x1b[5~")
            );
        });
    }

    #[test]
    fn headless_scheduled_tasks_expire_agent_metadata() {
        let mut server = test_headless_server();
        let workspace = crate::workspace::Workspace::test_new("metadata");
        let pane_id = workspace.tabs[0].root_pane;
        server.app.state.workspaces = vec![workspace];
        server.app.state.ensure_test_terminals();

        assert!(
            server.handle_internal_event_with_forwarding(AppEvent::HookStateReported {
                pane_id,
                source: "zynk:pi".into(),
                agent_label: "pi".into(),
                state: crate::detect::AgentState::Working,
                message: None,
                seq: None,
                session_ref: None,
            })
        );
        assert!(
            server.handle_internal_event_with_forwarding(AppEvent::HookMetadataReported {
                pane_id,
                source: "user:pi-display".into(),
                agent_label: Some("pi".into()),
                applies_to_source: Some("zynk:pi".into()),
                title: Some("short lived".into()),
                display_agent: None,
                state_labels: HashMap::new(),
                clear_title: false,
                clear_display_agent: false,
                clear_state_labels: false,
                seq: None,
                ttl: Some(Duration::from_millis(1)),
            })
        );

        let deadline = server
            .app
            .agent_metadata_deadline
            .expect("metadata deadline");
        let terminal_id = server.app.state.workspaces[0]
            .pane_state(pane_id)
            .expect("pane")
            .attached_terminal_id
            .clone();
        assert_eq!(
            server
                .app
                .state
                .terminals
                .get(&terminal_id)
                .expect("terminal")
                .effective_title()
                .as_deref(),
            Some("short lived")
        );

        assert!(server.handle_scheduled_tasks_headless(deadline + Duration::from_millis(1), false));

        assert_eq!(server.app.agent_metadata_deadline, None);
        assert_eq!(
            server
                .app
                .state
                .terminals
                .get(&terminal_id)
                .expect("terminal")
                .effective_title(),
            None
        );
        assert!(server
            .app
            .event_hub
            .events_after(0)
            .iter()
            .any(|(_, event)| {
                event.event == crate::api::schema::EventKind::PaneAgentStatusChanged
                    && matches!(
                        &event.data,
                        crate::api::schema::EventData::PaneAgentStatusChanged {
                            title,
                            ..
                        } if title.is_none()
                    )
            }));
    }

    #[test]
    fn headless_scheduled_tasks_clears_disabled_agent_manifest_update_deadline() {
        let mut server = test_headless_server();
        let now = Instant::now();
        server.app.next_agent_manifest_update_check = Some(now - Duration::from_millis(1));

        assert!(!server.handle_scheduled_tasks_headless(now, false));
        assert_eq!(server.app.next_agent_manifest_update_check, None);
    }

    #[tokio::test]
    async fn headless_scheduled_tasks_do_not_start_pending_agent_resume_when_geometry_dirty() {
        let mut server = test_headless_server();
        let workspace = crate::workspace::Workspace::test_new("restored");
        let pane_id = workspace.tabs[0].root_pane;
        let terminal_id = workspace.terminal_id(pane_id).cloned().unwrap();
        server.app.state.view.pane_infos = workspace.tabs[0]
            .layout
            .panes(ratatui::layout::Rect::new(0, 0, 100, 30));
        server.app.state.workspaces = vec![workspace];
        server.app.state.active = Some(0);
        server.app.state.ensure_test_terminals();
        server.clients.insert(
            1,
            ClientConnection::new(
                (100, 30),
                crate::kitty_graphics::HostCellSize::default(),
                server.app.state.host_terminal_theme,
                Some(true),
                1,
                RenderEncoding::SemanticFrame,
                None,
            ),
        );
        server.foreground_client_id = Some(1);
        server.effective_size = (100, 30);
        server.app.state.host_terminal_theme = crate::terminal_theme::TerminalTheme {
            foreground: Some(crate::terminal_theme::RgbColor {
                r: 220,
                g: 220,
                b: 220,
            }),
            background: Some(crate::terminal_theme::RgbColor {
                r: 20,
                g: 20,
                b: 20,
            }),
            ..Default::default()
        };
        server
            .app
            .state
            .terminals
            .get_mut(&terminal_id)
            .expect("test terminal should exist")
            .pending_agent_resume_plan = Some(crate::agent_resume::AgentResumePlan {
            agent: "codex".into(),
            argv: vec!["/bin/sh".into(), "-c".into(), "sleep 5".into()],
            dedupe_key: "zynk:codex\0codex\0Id\0codex-session".into(),
        });
        server.app.pending_agent_resume_deadline = Some(Instant::now() - Duration::from_millis(1));

        assert!(!server.handle_scheduled_tasks_headless(Instant::now(), true));
        assert!(server.app.terminal_runtimes.get(&terminal_id).is_none());
        assert!(server
            .app
            .state
            .terminals
            .get(&terminal_id)
            .expect("test terminal should still exist")
            .pending_agent_resume_plan
            .is_some());
        assert!(server.app.pending_agent_resume_deadline.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn headless_scheduled_tasks_start_pending_agent_resume_without_foreground_client() {
        let cwd = tempfile::tempdir().unwrap();
        let mut server = test_headless_server();
        let mut workspace = crate::workspace::Workspace::test_new("restored");
        workspace.identity_cwd = cwd.path().canonicalize().unwrap();
        let pane_id = workspace.tabs[0].root_pane;
        let terminal_id = workspace.terminal_id(pane_id).cloned().unwrap();
        server.app.state.workspaces = vec![workspace];
        server.app.state.active = Some(0);
        server.app.state.ensure_test_terminals();
        server.foreground_client_id = None;
        server.effective_size = (80, 24);
        server
            .app
            .state
            .terminals
            .get_mut(&terminal_id)
            .expect("test terminal should exist")
            .pending_agent_resume_plan = Some(crate::agent_resume::AgentResumePlan {
            agent: "codex".into(),
            argv: vec!["/bin/sh".into(), "-c".into(), "sleep 5".into()],
            dedupe_key: "zynk:codex\0codex\0Id\0codex-session".into(),
        });

        assert!(server.clients.is_empty());
        assert!(server.app.state.host_terminal_theme.is_empty());
        server.render_and_stream();
        assert_ne!(server.app.state.view.terminal_area, Rect::default());
        let pane_inner = server
            .app
            .state
            .view
            .pane_infos
            .iter()
            .find(|info| info.id == pane_id)
            .expect("clientless render should compute restored pane geometry")
            .inner_rect;

        let now = Instant::now();
        assert!(!server.handle_scheduled_tasks_headless(now, false));
        assert!(server.app.terminal_runtimes.get(&terminal_id).is_none());
        let deadline = server
            .app
            .pending_agent_resume_deadline
            .expect("clientless resume should wait briefly for a host theme");
        assert_eq!(deadline, now + Duration::from_millis(750));

        assert!(server.handle_scheduled_tasks_headless(deadline, false));
        assert_eq!(
            server
                .app
                .terminal_runtimes
                .get(&terminal_id)
                .expect("clientless resume should launch after the theme wait")
                .current_size(),
            (pane_inner.height, pane_inner.width)
        );
        assert!(server
            .app
            .state
            .terminals
            .get(&terminal_id)
            .expect("test terminal should still exist")
            .pending_agent_resume_plan
            .is_none());
        assert!(server.app.pending_agent_resume_deadline.is_none());
        shutdown_test_runtimes(&mut server);
    }

    #[tokio::test]
    async fn headless_scheduled_resume_keeps_an_unavailable_cwd_as_a_placeholder() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().canonicalize().unwrap().join("unavailable");
        let mut server = test_headless_server();
        let mut workspace = crate::workspace::Workspace::test_new("unavailable");
        workspace.identity_cwd = missing.clone();
        let pane = workspace.tabs[0].root_pane;
        let terminal_id = workspace.terminal_id(pane).cloned().unwrap();
        server.app.state.workspaces = vec![workspace];
        server.app.state.active = Some(0);
        server.app.state.ensure_test_terminals();
        server.foreground_client_id = None;
        server.effective_size = (80, 24);
        let session = crate::agent_resume::PersistedAgentSession {
            source: "zynk:codex".into(),
            agent: "codex".into(),
            session_ref: crate::agent_resume::AgentSessionRef::id("saved-intent").unwrap(),
        };
        let terminal = server.app.state.terminals.get_mut(&terminal_id).unwrap();
        terminal.set_persisted_agent_session(session.clone());
        terminal.pending_agent_resume_plan = Some(crate::agent_resume::AgentResumePlan {
            agent: "codex".into(),
            argv: vec!["/bin/sh".into(), "-c".into(), "sleep 5".into()],
            dedupe_key: "saved-intent".into(),
        });
        assert!(server.clients.is_empty());
        assert!(server.app.state.host_terminal_theme.is_empty());
        server.render_and_stream();
        assert_ne!(server.app.state.view.terminal_area, Rect::default());
        let now = Instant::now();
        assert!(!server.handle_scheduled_tasks_headless(now, false));
        let deadline = server.app.pending_agent_resume_deadline.unwrap();
        assert_eq!(deadline, now + Duration::from_millis(750));
        assert!(server.handle_scheduled_tasks_headless(deadline, false));
        assert!(server.app.terminal_runtimes.get(&terminal_id).is_none());
        let terminal = &server.app.state.terminals[&terminal_id];
        assert_eq!(terminal.cwd, missing);
        assert!(terminal
            .restore_error
            .as_deref()
            .is_some_and(|cause| cause.contains("Saved directory is unavailable")));
        assert_eq!(terminal.persisted_agent_session.as_ref(), Some(&session));
        assert!(terminal.pending_agent_resume_plan.is_none());
        assert_eq!(terminal.state, crate::detect::AgentState::Unknown);
        assert!(!terminal.managed_agent_interactive_ready());
        assert!(terminal.confirmed_hook_owner().is_none());
        assert!(!server.app.has_pending_agent_resumes());
        assert!(server.app.pending_agent_resume_deadline.is_none());
        assert_eq!(server.app.state.workspaces[0].tabs[0].panes.len(), 1);
    }

    #[tokio::test]
    async fn headless_pre_input_resize_does_not_start_pending_agent_resume() {
        let mut server = test_headless_server();
        let workspace = crate::workspace::Workspace::test_new("restored");
        let pane_id = workspace.tabs[0].root_pane;
        let terminal_id = workspace.terminal_id(pane_id).cloned().unwrap();
        server.app.state.view.pane_infos = workspace.tabs[0]
            .layout
            .panes(ratatui::layout::Rect::new(0, 0, 100, 30));
        server.app.state.workspaces = vec![workspace];
        server.app.state.active = Some(0);
        server.app.state.ensure_test_terminals();
        server.clients.insert(
            1,
            ClientConnection::new(
                (100, 30),
                crate::kitty_graphics::HostCellSize::default(),
                server.app.state.host_terminal_theme,
                Some(true),
                1,
                RenderEncoding::SemanticFrame,
                None,
            ),
        );
        server.foreground_client_id = Some(1);
        server.effective_size = (100, 30);
        server.app.state.host_terminal_theme = crate::terminal_theme::TerminalTheme {
            foreground: Some(crate::terminal_theme::RgbColor {
                r: 220,
                g: 220,
                b: 220,
            }),
            background: Some(crate::terminal_theme::RgbColor {
                r: 20,
                g: 20,
                b: 20,
            }),
            ..Default::default()
        };
        server
            .app
            .state
            .terminals
            .get_mut(&terminal_id)
            .expect("test terminal should exist")
            .pending_agent_resume_plan = Some(crate::agent_resume::AgentResumePlan {
            agent: "codex".into(),
            argv: vec!["/bin/sh".into(), "-c".into(), "sleep 5".into()],
            dedupe_key: "zynk:codex\0codex\0Id\0codex-session".into(),
        });
        server.app.pending_agent_resume_deadline = Some(Instant::now() - Duration::from_millis(1));

        server.resize_shared_runtime_to_effective_size_before_input();

        assert!(server.app.terminal_runtimes.get(&terminal_id).is_none());
        assert!(server
            .app
            .state
            .terminals
            .get(&terminal_id)
            .expect("test terminal should still exist")
            .pending_agent_resume_plan
            .is_some());
        assert!(server.app.pending_agent_resume_deadline.is_none());
    }

    #[test]
    fn virtual_render_produces_nonempty_buffer() {
        let mut state = AppState::test_new();
        let area = Rect::new(0, 0, 80, 24);
        let (buffer, _cursor) =
            crate::server::render_stream::render_virtual(&mut state, area, true);
        assert_eq!(buffer.area.width, 80);
        assert_eq!(buffer.area.height, 24);
    }

    #[test]
    fn virtual_render_without_frame_cursor_keeps_cursor_hidden() {
        let mut state = AppState::test_new();
        let area = Rect::new(0, 0, 80, 24);
        let (_buffer, cursor) =
            crate::server::render_stream::render_virtual(&mut state, area, true);

        assert_eq!(cursor, None);
    }

    #[tokio::test]
    async fn virtual_render_preserves_explicit_frame_cursor_position() {
        let mut state = AppState::test_new();
        let mut ws = crate::workspace::Workspace::test_new("test");
        let pane_id = ws.tabs[0].root_pane;
        ws.insert_test_runtime(
            pane_id,
            crate::terminal::TerminalRuntime::test_with_screen_bytes(20, 5, b"left"),
        );

        state.workspaces = vec![ws];
        state.active = Some(0);
        state.selected = 0;
        state.mode = crate::app::Mode::Terminal;

        let area = Rect::new(0, 0, 80, 24);
        let (_buffer, cursor) =
            crate::server::render_stream::render_virtual(&mut state, area, true);
        let pane = state
            .view
            .pane_infos
            .iter()
            .find(|info| info.id == pane_id)
            .expect("focused pane info");

        assert_eq!(
            cursor,
            Some(CursorState {
                x: pane.inner_rect.x + 4,
                y: pane.inner_rect.y,
                visible: true,
                shape: cursor.as_ref().map(|c| c.shape).unwrap_or(0),
            })
        );
    }

    #[tokio::test]
    async fn virtual_render_preserves_hidden_focused_pane_cursor_position() {
        let mut state = AppState::test_new();
        let mut ws = crate::workspace::Workspace::test_new("test");
        let pane_id = ws.tabs[0].root_pane;
        ws.insert_test_runtime(
            pane_id,
            crate::terminal::TerminalRuntime::test_with_screen_bytes(20, 5, b"left\x1b[?25l"),
        );

        state.workspaces = vec![ws];
        state.active = Some(0);
        state.selected = 0;
        state.mode = crate::app::Mode::Terminal;

        let area = Rect::new(0, 0, 80, 24);
        let (_buffer, cursor) =
            crate::server::render_stream::render_virtual(&mut state, area, true);
        let pane = state
            .view
            .pane_infos
            .iter()
            .find(|info| info.id == pane_id)
            .expect("focused pane info");

        assert_eq!(
            cursor,
            Some(CursorState {
                x: pane.inner_rect.x + 4,
                y: pane.inner_rect.y,
                visible: false,
                shape: cursor.as_ref().map(|c| c.shape).unwrap_or(0),
            })
        );
    }

    #[tokio::test]
    async fn virtual_render_hides_focused_pane_cursor_during_synchronized_output() {
        let mut state = AppState::test_new();
        state.reveal_hidden_cursor_for_cjk_ime = true;
        let mut ws = crate::workspace::Workspace::test_new("test");
        let pane_id = ws.tabs[0].root_pane;
        let runtime = crate::terminal::TerminalRuntime::test_with_screen_bytes(20, 5, b"left");
        ws.insert_test_runtime(pane_id, runtime);

        state.workspaces = vec![ws];
        state.active = Some(0);
        state.selected = 0;
        state.mode = crate::app::Mode::Terminal;

        let area = Rect::new(0, 0, 80, 24);
        let _ = crate::server::render_stream::render_virtual(&mut state, area, true);
        let terminal_runtimes = crate::terminal::TerminalRuntimeRegistry::new();
        let runtime = state
            .runtime_for_pane(&terminal_runtimes, pane_id)
            .expect("pane runtime after initial render");
        runtime.test_process_pty_bytes(b"\x1b[?2026h\x1b[2;3H");
        assert!(runtime.synchronized_output_active());

        let (_buffer, cursor) =
            crate::server::render_stream::render_virtual(&mut state, area, false);

        assert_eq!(
            cursor, None,
            "child cursor positions are unstable while synchronized output is active"
        );
    }

    #[tokio::test]
    async fn virtual_render_hides_focused_pane_cursor_during_synchronized_output_resize() {
        let mut state = AppState::test_new();
        let mut ws = crate::workspace::Workspace::test_new("test");
        let pane_id = ws.tabs[0].root_pane;
        let runtime = crate::terminal::TerminalRuntime::test_with_screen_bytes(20, 5, b"left");
        ws.insert_test_runtime(pane_id, runtime);

        state.workspaces = vec![ws];
        state.active = Some(0);
        state.selected = 0;
        state.mode = crate::app::Mode::Terminal;

        let initial_area = Rect::new(0, 0, 80, 24);
        let _ = crate::server::render_stream::render_virtual(&mut state, initial_area, true);
        let terminal_runtimes = crate::terminal::TerminalRuntimeRegistry::new();
        let runtime = state
            .runtime_for_pane(&terminal_runtimes, pane_id)
            .expect("pane runtime after initial render");
        runtime.test_process_pty_bytes(b"\x1b[?2026h\x1b[2;3H");
        assert!(runtime.synchronized_output_active());

        let resized_area = Rect::new(0, 0, 100, 30);
        let (_buffer, cursor) =
            crate::server::render_stream::render_virtual(&mut state, resized_area, true);

        assert_eq!(
            cursor, None,
            "pre-resize synchronized output should suppress the cursor even if resize clears the mode"
        );
    }

    #[tokio::test]
    async fn virtual_render_exposes_hidden_pane_cursor_when_reveal_hidden_for_cjk_ime() {
        let mut state = AppState::test_new();
        state.reveal_hidden_cursor_for_cjk_ime = true;
        let mut ws = crate::workspace::Workspace::test_new("test");
        let pane_id = ws.tabs[0].root_pane;
        ws.insert_test_runtime(
            pane_id,
            crate::terminal::TerminalRuntime::test_with_screen_bytes(20, 5, b"left\x1b[?25l"),
        );

        state.workspaces = vec![ws];
        state.active = Some(0);
        state.selected = 0;
        state.mode = crate::app::Mode::Terminal;

        let area = Rect::new(0, 0, 80, 24);
        let (_buffer, cursor) =
            crate::server::render_stream::render_virtual(&mut state, area, true);
        let pane = state
            .view
            .pane_infos
            .iter()
            .find(|info| info.id == pane_id)
            .expect("focused pane info");

        assert_eq!(
            cursor,
            Some(CursorState {
                x: pane.inner_rect.x + 4,
                y: pane.inner_rect.y,
                visible: true,
                shape: state.cjk_ime_cursor_shape,
            })
        );
    }

    #[tokio::test]
    async fn virtual_render_keeps_cursor_hidden_when_scrolled_back_even_with_reveal_hidden_for_cjk_ime(
    ) {
        let mut state = AppState::test_new();
        state.reveal_hidden_cursor_for_cjk_ime = true;
        let mut ws = crate::workspace::Workspace::test_new("test");
        let pane_id = ws.tabs[0].root_pane;
        let mut bytes = Vec::new();
        for line in 0..80 {
            bytes.extend_from_slice(format!("line {line:02}\r\n").as_bytes());
        }
        let runtime =
            crate::terminal::TerminalRuntime::test_with_scrollback_bytes(20, 5, 4096, &bytes);
        ws.insert_test_runtime(pane_id, runtime);

        state.workspaces = vec![ws];
        state.active = Some(0);
        state.selected = 0;
        state.mode = crate::app::Mode::Terminal;

        let area = Rect::new(0, 0, 80, 24);
        let _ = crate::server::render_stream::render_virtual(&mut state, area, true);
        let terminal_runtimes = crate::terminal::TerminalRuntimeRegistry::new();
        let runtime = state
            .runtime_for_pane(&terminal_runtimes, pane_id)
            .expect("pane runtime after initial render");
        runtime.scroll_up(6);
        assert!(crate::ui::pane_is_scrolled_back(runtime));

        let (_buffer, cursor) =
            crate::server::render_stream::render_virtual(&mut state, area, true);

        assert!(
            cursor.as_ref().is_none_or(|cursor| !cursor.visible),
            "scrolled-back focused pane should keep the cursor hidden even when reveal_hidden_cursor_for_cjk_ime is true; got {cursor:?}",
        );
    }

    #[tokio::test]
    async fn virtual_render_fallback_cursor_when_viewport_none_and_reveal_hidden_for_cjk_ime() {
        let mut state = AppState::test_new();
        state.reveal_hidden_cursor_for_cjk_ime = true;
        let mut ws = crate::workspace::Workspace::test_new("test");
        let pane_id = ws.tabs[0].root_pane;
        // Feed only ?25l with no prior cursor movement — exercises the fallback
        // path for TUIs whose viewport has no cursor position.
        ws.insert_test_runtime(
            pane_id,
            crate::terminal::TerminalRuntime::test_with_screen_bytes(20, 5, b"\x1b[?25l"),
        );

        state.workspaces = vec![ws];
        state.active = Some(0);
        state.selected = 0;
        state.mode = crate::app::Mode::Terminal;

        let area = Rect::new(0, 0, 80, 24);
        let (_buffer, cursor) =
            crate::server::render_stream::render_virtual(&mut state, area, true);
        let pane = state
            .view
            .pane_infos
            .iter()
            .find(|info| info.id == pane_id)
            .expect("focused pane info");

        assert_eq!(
            cursor,
            Some(CursorState {
                x: pane.inner_rect.x,
                y: pane.inner_rect.y,
                visible: true,
                shape: state.cjk_ime_cursor_shape,
            }),
            "fallback should anchor at pane top-left with the configured shape",
        );
    }

    #[tokio::test]
    async fn virtual_render_skips_reveal_when_focused_pane_has_no_detected_agent() {
        let mut state = AppState::test_new();
        state.reveal_hidden_cursor_for_cjk_ime = true;
        // Filter only Claude, but the test pane has no detected agent, so the
        // reveal must not apply.
        state.cjk_ime_agent_filter_configured = true;
        state.cjk_ime_agents = vec![crate::detect::Agent::Claude];
        let mut ws = crate::workspace::Workspace::test_new("test");
        let pane_id = ws.tabs[0].root_pane;
        ws.insert_test_runtime(
            pane_id,
            crate::terminal::TerminalRuntime::test_with_screen_bytes(20, 5, b"left\x1b[?25l"),
        );

        state.workspaces = vec![ws];
        state.active = Some(0);
        state.selected = 0;
        state.mode = crate::app::Mode::Terminal;

        let area = Rect::new(0, 0, 80, 24);
        let (_buffer, cursor) =
            crate::server::render_stream::render_virtual(&mut state, area, true);

        assert!(
            cursor.as_ref().is_none_or(|cursor| !cursor.visible),
            "agent filter should suppress reveal when the focused pane's detected agent is not on the list; got {cursor:?}",
        );
    }

    #[tokio::test]
    async fn virtual_render_skips_reveal_when_agent_filter_has_no_valid_entries() {
        let mut state = AppState::test_new();
        state.reveal_hidden_cursor_for_cjk_ime = true;
        state.cjk_ime_agent_filter_configured = true;
        state.cjk_ime_agents = Vec::new();
        let mut ws = crate::workspace::Workspace::test_new("test");
        let pane_id = ws.tabs[0].root_pane;
        ws.insert_test_runtime(
            pane_id,
            crate::terminal::TerminalRuntime::test_with_screen_bytes(20, 5, b"left\x1b[?25l"),
        );

        state.workspaces = vec![ws];
        state.active = Some(0);
        state.selected = 0;
        state.mode = crate::app::Mode::Terminal;

        let area = Rect::new(0, 0, 80, 24);
        let (_buffer, cursor) =
            crate::server::render_stream::render_virtual(&mut state, area, true);

        assert!(
            cursor.as_ref().is_none_or(|cursor| !cursor.visible),
            "agent filter with no valid entries should suppress reveal; got {cursor:?}",
        );
    }

    #[tokio::test]
    async fn virtual_render_omits_focused_pane_cursor_while_mobile_switcher_open() {
        let mut state = AppState::test_new();
        let mut ws = crate::workspace::Workspace::test_new("test");
        let pane_id = ws.tabs[0].root_pane;
        ws.insert_test_runtime(
            pane_id,
            crate::terminal::TerminalRuntime::test_with_screen_bytes(20, 5, b"left"),
        );

        state.workspaces = vec![ws];
        state.active = Some(0);
        state.selected = 0;
        state.mode = crate::app::Mode::Navigate;

        let area = Rect::new(0, 0, 44, 24);
        let (_buffer, cursor) =
            crate::server::render_stream::render_virtual(&mut state, area, true);

        assert_eq!(cursor, None);
    }

    #[tokio::test]
    async fn virtual_render_hides_focused_pane_cursor_while_scrolled_back() {
        let mut state = AppState::test_new();
        let mut ws = crate::workspace::Workspace::test_new("test");
        let pane_id = ws.tabs[0].root_pane;
        let mut bytes = Vec::new();
        for line in 0..80 {
            bytes.extend_from_slice(format!("line {line:02}\r\n").as_bytes());
        }
        let runtime =
            crate::terminal::TerminalRuntime::test_with_scrollback_bytes(20, 5, 4096, &bytes);
        ws.insert_test_runtime(pane_id, runtime);

        state.workspaces = vec![ws];
        state.active = Some(0);
        state.selected = 0;
        state.mode = crate::app::Mode::Terminal;

        let area = Rect::new(0, 0, 80, 24);
        let _ = crate::server::render_stream::render_virtual(&mut state, area, true);
        let terminal_runtimes = crate::terminal::TerminalRuntimeRegistry::new();
        let runtime = state
            .runtime_for_pane(&terminal_runtimes, pane_id)
            .expect("pane runtime after initial render");
        runtime.scroll_up(6);
        assert!(crate::ui::pane_is_scrolled_back(runtime));

        let (_buffer, cursor) =
            crate::server::render_stream::render_virtual(&mut state, area, true);

        assert!(
            cursor.as_ref().is_none_or(|cursor| !cursor.visible),
            "cursor: {cursor:?}"
        );
    }

    #[test]
    fn latest_active_client_drives_shared_size_theme_and_fallback() {
        let mut server = test_headless_server();

        server.clients.insert(
            1,
            ClientConnection::new(
                (160, 45),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme {
                    foreground: Some(crate::terminal_theme::RgbColor {
                        r: 0xaa,
                        g: 0xbb,
                        b: 0xcc,
                    }),
                    background: Some(crate::terminal_theme::RgbColor {
                        r: 0x11,
                        g: 0x22,
                        b: 0x33,
                    }),
                    ..Default::default()
                },
                None,
                1,
                RenderEncoding::SemanticFrame,
                None,
            ),
        );
        server.clients.insert(
            2,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme {
                    foreground: Some(crate::terminal_theme::RgbColor {
                        r: 0x10,
                        g: 0x20,
                        b: 0x30,
                    }),
                    background: Some(crate::terminal_theme::RgbColor {
                        r: 0xdd,
                        g: 0xee,
                        b: 0xff,
                    }),
                    ..Default::default()
                },
                None,
                2,
                RenderEncoding::SemanticFrame,
                None,
            ),
        );

        assert!(server.promote_client_to_foreground(1));
        assert_eq!(server.foreground_client_id, Some(1));
        assert_eq!(server.effective_size, (160, 45));
        assert_eq!(
            server.app.state.host_terminal_theme,
            server.clients[&1].host_terminal_theme
        );

        assert!(server.promote_client_to_foreground(2));
        assert_eq!(server.foreground_client_id, Some(2));
        assert_eq!(server.effective_size, (80, 24));
        assert_eq!(
            server.app.state.host_terminal_theme,
            server.clients[&2].host_terminal_theme
        );

        assert!(server.remove_client(2));
        assert_eq!(server.foreground_client_id, Some(1));
        assert_eq!(server.effective_size, (160, 45));
        assert_eq!(
            server.app.state.host_terminal_theme,
            server.clients[&1].host_terminal_theme
        );
    }

    #[test]
    fn foreground_client_without_host_theme_clears_previous_host_theme() {
        let mut server = test_headless_server();
        let known_theme = crate::terminal_theme::TerminalTheme {
            foreground: Some(crate::terminal_theme::RgbColor {
                r: 0x10,
                g: 0x20,
                b: 0x30,
            }),
            background: Some(crate::terminal_theme::RgbColor {
                r: 0x40,
                g: 0x50,
                b: 0x60,
            }),
            ..Default::default()
        };
        server.clients.insert(
            1,
            ClientConnection::new(
                (120, 40),
                crate::kitty_graphics::HostCellSize::default(),
                known_theme,
                None,
                1,
                RenderEncoding::SemanticFrame,
                None,
            ),
        );
        server.clients.insert(
            2,
            ClientConnection::new(
                (120, 40),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                2,
                RenderEncoding::SemanticFrame,
                None,
            ),
        );

        assert!(server.promote_client_to_foreground(1));
        assert_eq!(server.app.state.host_terminal_theme, known_theme);

        assert!(server.promote_client_to_foreground(2));
        assert_eq!(
            server.app.state.host_terminal_theme,
            crate::terminal_theme::TerminalTheme::default()
        );
    }

    #[test]
    fn foreground_client_appearance_controls_auto_theme() {
        let mut server = test_headless_server();
        server.app.state.theme_runtime.auto_switch = true;
        server.app.state.theme_runtime.dark_name = "catppuccin".to_string();
        server.app.state.theme_runtime.light_name = "catppuccin-latte".to_string();
        server.clients.insert(
            1,
            ClientConnection::new(
                (120, 40),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme {
                    foreground: None,
                    background: Some(crate::terminal_theme::RgbColor { r: 0, g: 0, b: 0 }),
                    ..Default::default()
                },
                None,
                1,
                RenderEncoding::SemanticFrame,
                None,
            ),
        );
        server.clients.insert(
            2,
            ClientConnection::new(
                (120, 40),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme {
                    foreground: None,
                    background: Some(crate::terminal_theme::RgbColor {
                        r: 255,
                        g: 255,
                        b: 255,
                    }),
                    ..Default::default()
                },
                None,
                2,
                RenderEncoding::SemanticFrame,
                None,
            ),
        );

        assert!(server.promote_client_to_foreground(1));
        assert_eq!(server.app.state.theme_name, "catppuccin");

        assert!(server.promote_client_to_foreground(2));
        assert_eq!(server.app.state.theme_name, "catppuccin-latte");
    }

    #[test]
    fn color_scheme_change_event_is_inert_on_server() {
        let mut server = test_headless_server();
        let initial_theme = crate::terminal_theme::TerminalTheme {
            foreground: Some(crate::terminal_theme::RgbColor {
                r: 0x10,
                g: 0x20,
                b: 0x30,
            }),
            background: Some(crate::terminal_theme::RgbColor {
                r: 0x40,
                g: 0x50,
                b: 0x60,
            }),
            ..Default::default()
        };
        server.app.state.host_terminal_theme = initial_theme;
        server.clients.insert(
            1,
            ClientConnection::new(
                (120, 40),
                crate::kitty_graphics::HostCellSize::default(),
                initial_theme,
                None,
                1,
                RenderEncoding::SemanticFrame,
                None,
            ),
        );

        let changed = server.handle_server_event(ServerEvent::ClientInput {
            client_id: 1,
            data: crate::raw_input::GHOSTTY_COLOR_SCHEME_DARK_REPORT.to_vec(),
        });

        assert!(!changed);
        assert_eq!(server.foreground_client_id, None);
        assert_eq!(server.clients[&1].host_terminal_theme, initial_theme);
        assert_eq!(server.app.state.host_terminal_theme, initial_theme);
    }

    #[test]
    fn focus_lost_updates_client_without_promoting_foreground() {
        let mut server = test_headless_server();

        server.clients.insert(
            1,
            ClientConnection::new(
                (120, 40),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                None,
            ),
        );
        server.clients.insert(
            2,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                Some(true),
                2,
                RenderEncoding::SemanticFrame,
                None,
            ),
        );
        server.foreground_client_id = Some(2);
        server.sync_foreground_client_state();

        let changed = server.handle_server_event(ServerEvent::ClientInput {
            client_id: 1,
            data: b"\x1b[O".to_vec(),
        });

        assert!(!changed);
        assert_eq!(server.foreground_client_id, Some(2));
        assert_eq!(server.clients[&1].outer_terminal_focus, Some(false));
        assert_eq!(server.app.state.outer_terminal_focus, Some(true));
    }

    #[test]
    fn focus_gained_promotes_client_to_foreground() {
        let mut server = test_headless_server();

        server.clients.insert(
            1,
            ClientConnection::new(
                (120, 40),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                None,
            ),
        );
        server.clients.insert(
            2,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                Some(true),
                2,
                RenderEncoding::SemanticFrame,
                None,
            ),
        );
        server.foreground_client_id = Some(2);
        server.sync_foreground_client_state();

        let changed = server.handle_server_event(ServerEvent::ClientInput {
            client_id: 1,
            data: b"\x1b[I".to_vec(),
        });

        assert!(changed);
        assert_eq!(server.foreground_client_id, Some(1));
        assert_eq!(server.clients[&1].outer_terminal_focus, Some(true));
        assert_eq!(server.app.state.outer_terminal_focus, Some(true));
    }

    #[tokio::test]
    async fn foreground_focus_gained_reaches_pane_with_focus_reporting() {
        let mut server = test_headless_server();
        let mut input_rx = install_focused_test_runtime(&mut server, b"\x1b[?1004h");
        server.clients.insert(1, test_app_client(Some(false), 1));
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();

        assert!(server.handle_server_event(ServerEvent::ClientInput {
            client_id: 1,
            data: b"\x1b[I".to_vec(),
        }));
        assert_eq!(
            input_rx.try_recv().expect("forwarded focus gained report"),
            Bytes::from_static(b"\x1b[I")
        );
        assert!(!server.handle_server_event(ServerEvent::ClientInput {
            client_id: 1,
            data: b"\x1b[O".to_vec(),
        }));
        assert_eq!(
            input_rx.try_recv().expect("forwarded focus lost report"),
            Bytes::from_static(b"\x1b[O")
        );
    }

    #[tokio::test]
    async fn outer_focus_events_do_not_reach_pane_without_focus_reporting() {
        let mut server = test_headless_server();
        let mut input_rx = install_focused_test_runtime(&mut server, b"");
        server.clients.insert(1, test_app_client(Some(false), 1));
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();

        assert!(server.handle_server_event(ServerEvent::ClientInput {
            client_id: 1,
            data: b"\x1b[I".to_vec(),
        }));
        assert!(matches!(
            input_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn background_focus_batch_only_forwards_events_after_promotion() {
        let mut server = test_headless_server();
        let mut input_rx = install_focused_test_runtime(&mut server, b"\x1b[?1004h");
        server.clients.insert(1, test_app_client(Some(true), 1));
        server.clients.insert(2, test_app_client(Some(false), 2));
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();

        assert!(server.handle_server_event(ServerEvent::ClientInput {
            client_id: 2,
            data: b"\x1b[O\x1b[I".to_vec(),
        }));
        assert_eq!(server.foreground_client_id, Some(2));
        assert_eq!(server.app.state.outer_terminal_focus, Some(true));
        assert_eq!(
            input_rx
                .try_recv()
                .expect("focus gained after client promotion"),
            Bytes::from_static(b"\x1b[I")
        );
        assert!(matches!(
            input_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn background_client_focus_loss_releases_its_owned_keys() {
        let mut server = test_headless_server();
        let mut input_rx = install_focused_test_runtime(&mut server, b"\x1b[>3u");
        server.clients.insert(1, test_app_client(Some(true), 1));
        server.clients.insert(2, test_app_client(Some(true), 2));
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();

        assert!(server.handle_server_event(ServerEvent::ClientInputEvents {
            client_id: 1,
            events: vec![crate::protocol::ClientInputEvent::Key {
                code: crate::protocol::ClientKeyCode::Char('j'),
                modifiers: crossterm::event::KeyModifiers::CONTROL.bits(),
                kind: crate::protocol::ClientKeyKind::Press,
                repeat_count: 1,
                generated_text: None,
                source: crate::protocol::ClientKeySource::Synthesized,
            }],
        }));
        server.foreground_client_id = Some(2);
        server.sync_foreground_client_state();
        server.app.pending_url_click_sources.extend([1, 2]);

        assert!(!server.handle_server_event(ServerEvent::ClientInputEvents {
            client_id: 1,
            events: vec![crate::protocol::ClientInputEvent::FocusLost],
        }));
        assert_eq!(
            input_rx.try_recv().expect("forwarded press"),
            Bytes::from_static(b"\x1b[106;5:1u")
        );
        assert_eq!(
            input_rx
                .try_recv()
                .expect("synthetic release from background client"),
            Bytes::from_static(b"\x1b[106;5:3u")
        );
        assert!(server.app.input_leases.is_empty());
        assert_eq!(
            server.app.pending_url_click_sources,
            std::collections::HashSet::from([1, 2])
        );
    }

    #[tokio::test]
    async fn background_client_disconnect_releases_its_owned_keys() {
        let mut server = test_headless_server();
        let mut input_rx = install_focused_test_runtime(&mut server, b"\x1b[>3u");
        server.clients.insert(1, test_app_client(Some(true), 1));
        server.clients.insert(2, test_app_client(Some(true), 2));
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();

        assert!(server.handle_server_event(ServerEvent::ClientInputEvents {
            client_id: 1,
            events: vec![crate::protocol::ClientInputEvent::Key {
                code: crate::protocol::ClientKeyCode::Char('j'),
                modifiers: crossterm::event::KeyModifiers::CONTROL.bits(),
                kind: crate::protocol::ClientKeyKind::Press,
                repeat_count: 1,
                generated_text: None,
                source: crate::protocol::ClientKeySource::Synthesized,
            }],
        }));
        server.foreground_client_id = Some(2);
        server.sync_foreground_client_state();
        server.app.pending_url_click_sources.extend([1, 2]);

        assert!(!server.remove_client(1));
        assert!(!server.clients.contains_key(&1));
        assert_eq!(server.foreground_client_id, Some(2));
        assert_eq!(
            input_rx.try_recv().expect("forwarded press"),
            Bytes::from_static(b"\x1b[106;5:1u")
        );
        assert_eq!(
            input_rx
                .try_recv()
                .expect("synthetic release from background client"),
            Bytes::from_static(b"\x1b[106;5:3u")
        );
        assert!(server.app.input_leases.is_empty());
        assert_eq!(
            server.app.pending_url_click_sources,
            std::collections::HashSet::from([2])
        );
    }

    #[tokio::test]
    async fn structured_outer_focus_events_reach_reporting_pane() {
        let mut server = test_headless_server();
        let mut input_rx = install_focused_test_runtime(&mut server, b"\x1b[?1004h");
        server.clients.insert(1, test_app_client(Some(true), 1));
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();

        assert!(server.handle_server_event(ServerEvent::ClientInputEvents {
            client_id: 1,
            events: vec![
                crate::protocol::ClientInputEvent::FocusGained,
                crate::protocol::ClientInputEvent::FocusLost
            ],
        }));
        assert_eq!(
            input_rx.try_recv().expect("structured focus gained report"),
            Bytes::from_static(b"\x1b[I")
        );
        assert_eq!(
            input_rx.try_recv().expect("structured focus lost report"),
            Bytes::from_static(b"\x1b[O")
        );
    }

    #[tokio::test]
    async fn background_key_makes_later_focus_lost_eligible() {
        let mut server = test_headless_server();
        let mut input_rx = install_focused_test_runtime(&mut server, b"\x1b[?1004h");
        server.clients.insert(1, test_app_client(Some(true), 1));
        server.clients.insert(2, test_app_client(Some(true), 2));
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();

        assert!(server.handle_server_event(ServerEvent::ClientInputEvents {
            client_id: 2,
            events: vec![
                crate::protocol::ClientInputEvent::Key {
                    code: crate::protocol::ClientKeyCode::Char('x'),
                    modifiers: 0,
                    kind: crate::protocol::ClientKeyKind::Release,
                    repeat_count: 1,
                    generated_text: None,
                    source: crate::protocol::ClientKeySource::Synthesized,
                },
                crate::protocol::ClientInputEvent::FocusLost,
            ],
        }));
        assert_eq!(server.foreground_client_id, Some(2));
        assert_eq!(
            input_rx.try_recv().expect("focus lost after promotion"),
            Bytes::from_static(b"\x1b[O")
        );
    }

    #[test]
    fn structured_direct_focus_cannot_promote_the_app_client() {
        with_terminal_session_test_server(|server, terminal_id, terminal_id_string, _| {
            let (runtime, mut input_rx) =
                crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
                    80,
                    24,
                    0,
                    b"\x1b[?1004h",
                    4,
                );
            server.app.terminal_runtimes.insert(terminal_id, runtime);
            server.clients.insert(1, test_app_client(Some(true), 1));
            let mut attached = test_app_client(Some(false), 2);
            attached.mode = ClientConnectionMode::TerminalAttach {
                terminal_id: terminal_id_string.clone(),
            };
            server.clients.insert(2, attached);
            let mut pending = test_app_client(Some(false), 3);
            pending.mode = ClientConnectionMode::TerminalPending;
            server.clients.insert(3, pending);
            server.foreground_client_id = Some(1);
            server.sync_foreground_client_state();

            assert!(!server.handle_server_event(ServerEvent::ClientInputEvents {
                client_id: 2,
                events: vec![crate::protocol::ClientInputEvent::FocusGained],
            }));
            assert_eq!(server.foreground_client_id, Some(1));
            assert_eq!(server.app.state.outer_terminal_focus, Some(true));
            assert!(!server.clients.contains_key(&2));

            assert!(!server.handle_server_event(ServerEvent::ClientInputEvents {
                client_id: 3,
                events: vec![crate::protocol::ClientInputEvent::FocusGained],
            }));
            assert_eq!(server.foreground_client_id, Some(1));
            assert_eq!(server.app.state.outer_terminal_focus, Some(true));
            assert!(!server.clients.contains_key(&3));
            assert!(matches!(
                input_rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ));

            connect_pending_terminal_client(server, 4);
            assert!(
                server.handle_server_event(ServerEvent::ClientControlTerminal {
                    client_id: 4,
                    target: terminal_id_string,
                    takeover: false,
                })
            );
            assert!(server.handle_server_event(ServerEvent::ClientInput {
                client_id: 4,
                data: b"post-acquisition raw input".to_vec(),
            }));
            assert_eq!(
                input_rx
                    .try_recv()
                    .expect("post-acquisition terminal input"),
                bytes::Bytes::from_static(b"post-acquisition raw input")
            );
            assert_eq!(server.foreground_client_id, Some(1));
        });
    }

    #[tokio::test]
    async fn passive_mouse_motion_forwards_without_requesting_render() {
        let mut server = test_headless_server();
        let mut input_rx = install_focused_test_runtime(&mut server, b"\x1b[?1003h\x1b[?1006h");
        server.clients.insert(1, test_app_client(Some(true), 1));
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();
        server.resize_shared_runtime_to_effective_size();
        let baseline = FrameData {
            cells: Vec::new(),
            width: 0,
            height: 0,
            cursor: None,
            hyperlinks: Vec::new(),
            graphics: Vec::new(),
        };
        let client = server.clients.get_mut(&1).unwrap();
        let prepared = client
            .render_state
            .prepare_frame(baseline.clone())
            .expect("new semantic baseline");
        client.render_state.commit_sent_frame(prepared);
        let pane = server.app.state.view.pane_infos[0].clone();
        let column = pane.inner_rect.x + 2;
        let row = pane.inner_rect.y + 3;
        let input = format!("\x1b[<35;{};{}M", column + 1, row + 1).into_bytes();

        assert!(!server.handle_server_event(ServerEvent::ClientInput {
            client_id: 1,
            data: input,
        }));
        assert_eq!(
            input_rx.try_recv().expect("forwarded mouse motion"),
            Bytes::from_static(b"\x1b[<35;3;4M")
        );
        assert_eq!(
            server.clients[&1].render_state.last_frame(),
            Some(&baseline)
        );
    }

    #[test]
    fn headless_working_agent_does_not_schedule_animation_redraw() {
        let mut server = test_headless_server();
        server.app.state.workspaces = vec![crate::workspace::Workspace::test_new("working")];
        server.app.state.ensure_test_terminals();
        let pane_id = server.app.state.workspaces[0].tabs[0].root_pane;
        let terminal_id = server.app.state.workspaces[0].tabs[0].panes[&pane_id]
            .attached_terminal_id
            .clone();
        server
            .app
            .state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .state = crate::detect::AgentState::Working;
        server.app.next_auto_update_check = None;
        server.app.next_agent_manifest_update_check = None;
        let now = Instant::now();
        assert!(!server.handle_scheduled_tasks_headless(now, false));
        assert!(!server.handle_scheduled_tasks_headless(now + Duration::from_millis(200), false));
        let later = now + Duration::from_millis(300);
        server.app.state.config_diagnostic = Some("expired".into());
        server.app.config_diagnostic_deadline = Some(later);
        assert!(server.handle_scheduled_tasks_headless(later, false));
        assert!(server.app.state.config_diagnostic.is_none());
    }

    #[test]
    fn background_mouse_motion_promotes_once_then_becomes_render_neutral() {
        let mut server = test_headless_server();
        server.app.state.mode = crate::app::Mode::Terminal;
        server.clients.insert(1, test_app_client(Some(true), 1));
        server.clients.insert(2, test_app_client(Some(true), 2));
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();
        let motion = || ServerEvent::ClientInputEvents {
            client_id: 2,
            events: vec![crate::protocol::ClientInputEvent::Mouse {
                kind: crate::protocol::ClientMouseKind::Moved,
                column: 10,
                row: 5,
                modifiers: 0,
            }],
        };

        assert!(server.handle_server_event(motion()));
        assert_eq!(server.foreground_client_id, Some(2));
        assert!(!server.handle_server_event(motion()));
    }

    #[test]
    fn mouse_motion_in_hover_modes_requires_render() {
        let events = [crate::raw_input::RawInputEvent::Mouse(
            crossterm::event::MouseEvent {
                kind: MouseEventKind::Moved,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::empty(),
            },
        )];

        assert!(events_are_render_neutral_mouse_motion(
            &events,
            crate::app::Mode::Terminal
        ));
        for mode in [
            crate::app::Mode::GlobalMenu,
            crate::app::Mode::ContextMenu,
            crate::app::Mode::Navigator,
        ] {
            assert!(!events_are_render_neutral_mouse_motion(&events, mode));
        }
    }

    fn install_focused_test_runtime(
        server: &mut HeadlessServer,
        terminal_bytes: &[u8],
    ) -> tokio::sync::mpsc::Receiver<Bytes> {
        let mut workspace = crate::workspace::Workspace::test_new("focus-reporting");
        let pane_id = workspace.tabs[0].root_pane;
        let (runtime, input_rx) =
            crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
                80,
                24,
                0,
                terminal_bytes,
                4,
            );
        workspace.insert_test_runtime(pane_id, runtime);
        server.app.state.workspaces = vec![workspace];
        server.app.state.active = Some(0);
        server.app.state.selected = 0;
        server.app.state.mode = crate::app::Mode::Terminal;
        input_rx
    }

    fn test_app_client(outer_terminal_focus: Option<bool>, last_activity: u64) -> ClientConnection {
        ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            outer_terminal_focus,
            last_activity,
            RenderEncoding::SemanticFrame,
            None,
        )
    }

    #[tokio::test]
    async fn a2_worktree_discovery_keeps_client_input_responsive() {
        use api::schema::{Method, WorktreeListParams, WorktreeOpenParams};

        let mut observations = Vec::new();
        for open in [false, true] {
            let mut server = test_headless_server();
            let mut input_rx = install_focused_test_runtime(&mut server, b"");
            let workspace = &mut server.app.state.workspaces[0];
            let repo = std::env::temp_dir().join(format!("zynk-a2-blocked-{}", workspace.id));
            workspace.identity_cwd = repo.clone();
            workspace.cached_git_space = Some(crate::workspace::GitSpaceMetadata {
                key: repo.display().to_string(),
                checkout_key: repo.display().to_string(),
                repo_name: "blocked".into(),
                repo_root: repo.clone(),
                is_linked_worktree: false,
            });
            let workspace_id = workspace.id.clone();
            server.clients.insert(11, test_app_client(Some(true), 1));
            server.foreground_client_id = Some(11);
            let method = if open {
                Method::WorktreeOpen(WorktreeOpenParams {
                    workspace_id: Some(workspace_id),
                    path: Some(repo.display().to_string()),
                    focus: true,
                    ..Default::default()
                })
            } else {
                Method::WorktreeList(WorktreeListParams {
                    workspace_id: Some(workspace_id),
                    ..Default::default()
                })
            };
            let (entered, release) = crate::worktree::test_list_gate::block(&repo);
            let (progress, progress_rx) = std::sync::mpsc::channel();
            // Always release the gate, including on the old synchronous implementation.
            let gate = std::thread::spawn(move || {
                entered.recv_timeout(Duration::from_secs(5)).unwrap();
                let progressed = progress_rx.recv_timeout(Duration::from_secs(5)).is_ok();
                let _ = release.send(());
                progressed
            });
            let (respond_to, response_rx) = std::sync::mpsc::channel();
            server.handle_api_request_with_shutdown_check(api::ApiRequestMessage {
                mach_admission: None,
                request: api::schema::Request {
                    id: "blocked-read".into(),
                    method,
                },
                respond_to,
                response_write_complete: None,
                caller: api::ApiCaller::from_socket(None),
            });
            let pending = response_rx.try_recv().is_err();
            server.handle_server_event(ServerEvent::ClientInput {
                client_id: 11,
                data: b"x".to_vec(),
            });
            let input = input_rx.try_recv().ok();
            let _ = progress.send(());
            let progressed = gate.join().unwrap();
            if progressed {
                let event =
                    tokio::time::timeout(Duration::from_secs(5), server.app.event_rx.recv())
                        .await
                        .unwrap()
                        .unwrap();
                server.handle_internal_event_with_forwarding(event);
                let response = response_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                let response: api::schema::ErrorResponse = serde_json::from_str(&response).unwrap();
                assert_eq!(response.error.code, "worktree_list_failed");
            }
            shutdown_test_runtimes(&mut server);
            observations.push((open, pending, progressed, input));
        }
        assert!(
            observations.iter().all(|(_, pending, progressed, input)| {
                *pending && *progressed && input.as_deref() == Some(b"x".as_slice())
            }),
            "list/open must not hold the app loop during Git discovery: {observations:?}"
        );
    }

    fn test_observer_client(last_activity: u64) -> ClientConnection {
        let mut client = test_app_client(Some(true), last_activity);
        client.mode = ClientConnectionMode::TerminalObserve {
            terminal_id: "observed".to_owned(),
        };
        client
    }

    #[tokio::test]
    async fn client_input_write_allowlist_rejects_observer_and_missing_client() {
        let mut server = test_headless_server();
        let mut input_rx = install_focused_test_runtime(&mut server, b"");
        server.clients.insert(7, test_observer_client(1));

        assert!(!server.handle_server_event(ServerEvent::ClientInput {
            client_id: 7,
            data: b"observer".to_vec(),
        }));
        assert!(!server.handle_server_event(ServerEvent::ClientInput {
            client_id: 99,
            data: b"missing".to_vec(),
        }));
        assert_eq!(server.foreground_client_id, None);
        assert!(matches!(
            input_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn client_input_events_write_allowlist_rejects_observer_and_missing_client() {
        let mut server = test_headless_server();
        let mut input_rx = install_focused_test_runtime(&mut server, b"");
        server.clients.insert(7, test_observer_client(1));

        assert!(!server.handle_server_event(ServerEvent::ClientInputEvents {
            client_id: 7,
            events: vec![crate::protocol::ClientInputEvent::TextCommit(
                "observer".to_owned(),
            )],
        }));
        assert!(!server.handle_server_event(ServerEvent::ClientInputEvents {
            client_id: 99,
            events: vec![crate::protocol::ClientInputEvent::TextCommit(
                "missing".to_owned(),
            )],
        }));
        assert_eq!(server.foreground_client_id, None);
        assert!(matches!(
            input_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn client_clipboard_image_write_allowlist_rejects_without_staging() {
        const OBSERVER_ID: u64 = u64::MAX - 1;
        const MISSING_ID: u64 = u64::MAX;

        let mut server = test_headless_server();
        let mut input_rx = install_focused_test_runtime(&mut server, b"");
        server.clients.insert(OBSERVER_ID, test_observer_client(1));
        let before_observer = crate::server::clipboard_image::staged_paths_for_client(OBSERVER_ID);
        let before_missing = crate::server::clipboard_image::staged_paths_for_client(MISSING_ID);

        let observer_changed = server.handle_server_event(ServerEvent::ClientClipboardImage {
            client_id: OBSERVER_ID,
            extension: "png".to_owned(),
            data: b"observer".to_vec(),
        });
        let missing_changed = server.handle_server_event(ServerEvent::ClientClipboardImage {
            client_id: MISSING_ID,
            extension: "png".to_owned(),
            data: b"missing".to_vec(),
        });

        let after_observer = crate::server::clipboard_image::staged_paths_for_client(OBSERVER_ID);
        let after_missing = crate::server::clipboard_image::staged_paths_for_client(MISSING_ID);
        let created = after_observer
            .iter()
            .chain(&after_missing)
            .filter(|path| !before_observer.contains(path) && !before_missing.contains(path))
            .cloned()
            .collect::<Vec<_>>();
        crate::server::clipboard_image::remove_files(created.clone());

        assert!(!observer_changed);
        assert!(!missing_changed);
        assert!(created.is_empty(), "rejected writes staged {created:?}");
        assert_eq!(server.foreground_client_id, None);
        assert!(matches!(
            input_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn foreground_client_focus_event_updates_app_focus_state() {
        let mut server = test_headless_server();

        server.clients.insert(
            1,
            ClientConnection::new(
                (120, 40),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                Some(true),
                1,
                RenderEncoding::SemanticFrame,
                None,
            ),
        );
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();

        let changed = server.handle_server_event(ServerEvent::ClientInput {
            client_id: 1,
            data: b"\x1b[O".to_vec(),
        });

        assert!(!changed);
        assert_eq!(server.clients[&1].outer_terminal_focus, Some(false));
        assert_eq!(server.app.state.outer_terminal_focus, Some(false));
    }

    #[test]
    fn app_client_lone_escape_closes_navigate_mode() {
        let mut server = test_headless_server();
        server.app.state.workspaces = vec![crate::workspace::Workspace::test_new("test")];
        server.app.state.active = Some(0);
        server.app.state.selected = 0;
        server.app.state.mode = crate::app::Mode::Navigate;
        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                Some(true),
                1,
                RenderEncoding::SemanticFrame,
                None,
            ),
        );
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();

        assert!(server.handle_server_event(ServerEvent::ClientInput {
            client_id: 1,
            data: b"\x1b".to_vec(),
        }));

        assert_eq!(server.app.state.mode, crate::app::Mode::Terminal);
    }

    #[test]
    fn semantic_client_input_events_route_through_app_input() {
        let mut server = test_headless_server();
        server.app.state.mode = crate::app::Mode::Onboarding;
        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                Some(true),
                1,
                RenderEncoding::SemanticFrame,
                None,
            ),
        );
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();

        assert!(server.handle_server_event(ServerEvent::ClientInputEvents {
            client_id: 1,
            events: vec![crate::protocol::ClientInputEvent::Key {
                code: crate::protocol::ClientKeyCode::Enter,
                modifiers: 0,
                kind: crate::protocol::ClientKeyKind::Press,
                repeat_count: 1,
                generated_text: None,
                source: crate::protocol::ClientKeySource::Synthesized,
            }],
        }));

        assert_eq!(server.app.state.mode, crate::app::Mode::Settings);
        assert_eq!(
            server.app.state.settings.section,
            crate::app::state::SettingsSection::Integrations
        );
    }

    #[test]
    fn semantic_client_escape_closes_keybind_help() {
        let mut server = test_headless_server();
        server.app.state.mode = crate::app::Mode::KeybindHelp;
        server.clients.insert(
            1,
            ClientConnection::new(
                (100, 30),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                Some(true),
                1,
                RenderEncoding::SemanticFrame,
                None,
            ),
        );
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();
        server.resize_shared_runtime_to_effective_size();

        assert!(server.handle_server_event(ServerEvent::ClientInputEvents {
            client_id: 1,
            events: vec![crate::protocol::ClientInputEvent::Key {
                code: crate::protocol::ClientKeyCode::Esc,
                modifiers: 0,
                kind: crate::protocol::ClientKeyKind::Press,
                repeat_count: 1,
                generated_text: None,
                source: crate::protocol::ClientKeySource::Synthesized,
            }],
        }));

        assert_eq!(server.app.state.mode, crate::app::Mode::Navigate);
    }

    #[test]
    fn semantic_client_down_scrolls_keybind_help() {
        let mut server = test_headless_server();
        server.app.state.mode = crate::app::Mode::KeybindHelp;
        server.clients.insert(
            1,
            ClientConnection::new(
                (100, 30),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                Some(true),
                1,
                RenderEncoding::SemanticFrame,
                None,
            ),
        );
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();
        server.resize_shared_runtime_to_effective_size();

        assert!(server.app.state.keybind_help_max_scroll() > 0);
        assert!(server.handle_server_event(ServerEvent::ClientInputEvents {
            client_id: 1,
            events: vec![crate::protocol::ClientInputEvent::Key {
                code: crate::protocol::ClientKeyCode::Down,
                modifiers: 0,
                kind: crate::protocol::ClientKeyKind::Press,
                repeat_count: 1,
                generated_text: None,
                source: crate::protocol::ClientKeySource::Synthesized,
            }],
        }));

        assert_eq!(server.app.state.mode, crate::app::Mode::KeybindHelp);
        assert_eq!(server.app.state.keybind_help.scroll, 1);
    }

    #[tokio::test]
    async fn split_default_background_response_updates_theme_without_forwarding_tail() {
        let mut server = test_headless_server();
        let mut workspace = crate::workspace::Workspace::test_new("test");
        let focused = workspace.focused_pane_id().unwrap();
        let (runtime, mut rx) =
            crate::terminal::TerminalRuntime::test_with_channel_capacity(80, 24, 1);
        workspace.tabs[0].runtimes.insert(focused, runtime);
        server.app.state.workspaces = vec![workspace];
        server.app.state.active = Some(0);
        server.app.state.selected = 0;
        server.app.state.mode = crate::app::Mode::Terminal;
        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                Some(true),
                1,
                RenderEncoding::SemanticFrame,
                None,
            ),
        );
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();

        let _ = server.handle_server_event(ServerEvent::ClientInput {
            client_id: 1,
            data: b"\x1b]".to_vec(),
        });
        assert!(rx.try_recv().is_err());

        assert!(server.handle_server_event(ServerEvent::ClientInput {
            client_id: 1,
            data: b"11;#123456\x07".to_vec(),
        }));

        assert!(rx.try_recv().is_err());
        assert_eq!(
            server.clients[&1].host_terminal_theme.background,
            Some(crate::terminal_theme::RgbColor {
                r: 0x12,
                g: 0x34,
                b: 0x56,
            })
        );
        assert_eq!(
            server.app.state.host_terminal_theme.background,
            Some(crate::terminal_theme::RgbColor {
                r: 0x12,
                g: 0x34,
                b: 0x56,
            })
        );
    }

    #[tokio::test]
    async fn render_and_stream_uses_each_client_terminal_size() {
        let mut server = test_headless_server();
        let mut workspace = crate::workspace::Workspace::test_new("test");
        let active_pane = workspace.tabs[0].root_pane;
        let background_tab = workspace.test_add_tab(Some("background"));
        let background_pane = workspace.tabs[background_tab].root_pane;
        workspace.tabs[0].runtimes.insert(
            active_pane,
            crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b"active"),
        );
        workspace.tabs[background_tab].runtimes.insert(
            background_pane,
            crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b"background"),
        );
        server.app.state.workspaces = vec![workspace];
        server.app.state.active = Some(0);
        server.app.state.selected = 0;
        server.app.state.mode = crate::app::Mode::Terminal;

        let (desktop_tx, _desktop_control_rx, desktop_rx) = test_client_writer();
        let (mobile_tx, _mobile_control_rx, mobile_rx) = test_client_writer();

        server.clients.insert(
            1,
            ClientConnection::new(
                (120, 40),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(desktop_tx),
            ),
        );
        server.clients.insert(
            2,
            ClientConnection::new(
                (44, 20),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                2,
                RenderEncoding::SemanticFrame,
                Some(mobile_tx),
            ),
        );
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();
        server.resize_shared_runtime_to_effective_size();

        server.render_and_stream();

        let desktop_frame = read_server_frame(desktop_rx.recv().expect("desktop frame"));
        let mobile_frame = read_server_frame(mobile_rx.recv().expect("mobile frame"));

        assert_eq!((desktop_frame.width, desktop_frame.height), (120, 40));
        assert_eq!((mobile_frame.width, mobile_frame.height), (44, 20));
        let mobile_text = frame_text(&mobile_frame);
        let mut mobile_rows = mobile_text.lines();
        let mobile_header = mobile_rows.by_ref().take(2).collect::<String>();
        let mobile_surface = mobile_rows.collect::<String>();
        assert!(mobile_header.contains("test"), "header: {mobile_header:?}");
        assert!(
            mobile_surface.contains("active"),
            "surface: {mobile_surface:?}"
        );
        assert!(!mobile_surface.contains("background"));
        let foreground_terminal_area = Rect::new(26, 1, 94, 39);
        let expected_pane_size = (
            foreground_terminal_area.height,
            foreground_terminal_area.width.saturating_sub(1),
        );
        assert_eq!(
            server.app.state.view.layout,
            crate::app::state::ViewLayout::Desktop
        );
        assert_eq!(server.app.state.view.mobile_header_rect, Rect::default());
        assert_eq!(
            server.app.state.view.terminal_area,
            foreground_terminal_area
        );
        assert_eq!(
            server.app.state.workspaces[0].tabs[0].runtimes[&active_pane].current_size(),
            expected_pane_size
        );
        assert_eq!(
            server.app.state.workspaces[0].tabs[background_tab].runtimes[&background_pane]
                .current_size(),
            expected_pane_size
        );
    }

    #[tokio::test]
    async fn animation_demand_unions_app_clients_and_cancels_without_app_clients() {
        use crate::app::state::WorkingAnimationDemand;

        let mut server = test_headless_server();
        let mut workspace = crate::workspace::Workspace::test_new("working");
        let pane_id = workspace.tabs[0].root_pane;
        workspace.insert_test_runtime(
            pane_id,
            crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b""),
        );
        server.app.state.workspaces = vec![workspace];
        server.app.state.ensure_test_terminals();
        server.app.state.active = Some(0);
        server.app.state.selected = 0;
        server.app.state.mode = crate::app::Mode::Terminal;
        let terminal_id = server.app.state.workspaces[0].tabs[0].panes[&pane_id]
            .attached_terminal_id
            .clone();
        server
            .app
            .state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_detected_state(
                Some(crate::detect::Agent::Claude),
                crate::detect::AgentState::Working,
            );

        let (desktop_writer, _desktop_control, _desktop_render) = test_client_writer();
        let (mobile_writer, _mobile_control, _mobile_render) = test_client_writer();
        server.clients.insert(
            1,
            ClientConnection::new(
                (120, 40),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(desktop_writer),
            ),
        );
        server.clients.insert(
            2,
            ClientConnection::new(
                (44, 20),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                2,
                RenderEncoding::SemanticFrame,
                Some(mobile_writer),
            ),
        );
        server.foreground_client_id = Some(1);

        server.render_and_stream();

        assert_eq!(
            server.app.rendered_animation_demand,
            WorkingAnimationDemand::SIDEBAR | WorkingAnimationDemand::BRAILLE
        );
        assert!(server.app.next_animation_tick.is_some());

        server.clients.get_mut(&1).unwrap().mode = ClientConnectionMode::TerminalPending;
        server.clients.get_mut(&2).unwrap().mode = ClientConnectionMode::TerminalPending;
        server.render_and_stream();
        assert_eq!(
            server.app.rendered_animation_demand,
            WorkingAnimationDemand::NONE
        );
        assert_eq!(server.app.next_animation_tick, None);

        server.clients.get_mut(&1).unwrap().mode = ClientConnectionMode::TerminalAttach {
            terminal_id: terminal_id.to_string(),
        };
        server.clients.get_mut(&2).unwrap().mode = ClientConnectionMode::TerminalObserve {
            terminal_id: terminal_id.to_string(),
        };
        server.render_and_stream();
        assert_eq!(
            server.app.rendered_animation_demand,
            WorkingAnimationDemand::NONE
        );
        assert_eq!(server.app.next_animation_tick, None);

        let (reattach_writer, _reattach_control, _reattach_render) = test_client_writer();
        server.clients.insert(
            3,
            ClientConnection::new(
                (120, 40),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                3,
                RenderEncoding::SemanticFrame,
                Some(reattach_writer),
            ),
        );
        server.foreground_client_id = Some(3);
        assert_eq!(server.app.next_animation_tick, None);
        server.render_and_stream();
        assert!(!server.app.rendered_animation_demand.is_empty());
        assert!(server.app.next_animation_tick.is_some());

        server.clients.clear();
        server.render_and_stream();
        assert_eq!(
            server.app.rendered_animation_demand,
            WorkingAnimationDemand::NONE
        );
        assert_eq!(server.app.next_animation_tick, None);
    }

    #[test]
    fn detached_server_with_fifteen_working_agents_never_ticks_or_renders_animation() {
        let (mut server, mut render_receivers) = working_animation_allocation_server(15, 1, 1);
        let render_rx = render_receivers.pop().expect("single test client receiver");
        server.clients.clear();
        server.foreground_client_id = None;
        server.app.next_auto_update_check = None;
        server.app.next_agent_manifest_update_check = None;

        server.render_and_stream();
        assert_eq!(
            server.app.rendered_animation_demand,
            crate::app::state::WorkingAnimationDemand::NONE
        );
        assert_eq!(server.app.next_animation_tick, None);
        assert!(render_rx.try_recv().is_err());

        let initial_tick = server.app.state.spinner_tick;
        let start = Instant::now();
        for step in 1..=16 {
            assert_eq!(
                server.handle_scheduled_tasks_headless_with_impact(
                    start + crate::app::WORKING_ANIMATION_INTERVAL * step,
                    false,
                ),
                ScheduledRenderImpact::None
            );
            let request = server.app.render_dirty.take();
            assert!(!request.animation);
            assert!(!request.generic);
        }
        assert_eq!(server.app.state.spinner_tick, initial_tick);
        assert!(render_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn resize_shared_runtime_resizes_background_tabs() {
        let mut server = test_headless_server();
        let mut workspace = crate::workspace::Workspace::test_new("test");
        let background_tab = workspace.test_add_tab(Some("background"));
        let active_pane = workspace.tabs[0].root_pane;
        let background_pane = workspace.tabs[background_tab].root_pane;
        workspace.tabs[0].runtimes.insert(
            active_pane,
            crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b""),
        );
        workspace.tabs[background_tab].runtimes.insert(
            background_pane,
            crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b""),
        );
        server.app.state.workspaces = vec![workspace];
        server.app.state.active = Some(0);
        server.app.state.selected = 0;
        server.app.state.mode = crate::app::Mode::Terminal;

        server.clients.insert(
            1,
            ClientConnection::new(
                (120, 40),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                None,
            ),
        );
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();
        server.resize_shared_runtime_to_effective_size();

        let terminal_area = server.app.state.view.terminal_area;
        let expected = (terminal_area.height, terminal_area.width.saturating_sub(1));
        assert_eq!(
            server
                .app
                .state
                .runtime_for_pane(&server.app.terminal_runtimes, active_pane)
                .unwrap()
                .current_size(),
            expected
        );
        assert_eq!(
            server
                .app
                .state
                .runtime_for_pane(&server.app.terminal_runtimes, background_pane)
                .unwrap()
                .current_size(),
            expected
        );
    }

    #[test]
    fn terminal_attach_disconnect_restores_app_pane_size() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let _runtime_guard = rt.enter();
        let mut server = test_headless_server();
        let workspace = crate::workspace::Workspace::test_new("test");
        let pane_id = workspace.tabs[0].root_pane;
        let terminal_id = workspace.terminal_id(pane_id).expect("terminal id").clone();
        let terminal_id_string = terminal_id.to_string();
        server.app.state.workspaces = vec![workspace];
        server.app.state.ensure_test_terminals();
        server.app.state.active = Some(0);
        server.app.state.selected = 0;
        server.app.state.mode = crate::app::Mode::Terminal;
        server.app.terminal_runtimes.insert(
            terminal_id.clone(),
            crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b""),
        );
        server.clients.insert(
            1,
            ClientConnection::new(
                (120, 40),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                None,
            ),
        );
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();
        server.resize_shared_runtime_to_effective_size();
        let expected_app_size = server
            .app
            .terminal_runtimes
            .get(&terminal_id)
            .expect("runtime")
            .current_size();
        assert_ne!(expected_app_size, (24, 80));

        let (writer, _control_rx, _render_rx) = test_client_writer();
        assert!(server.handle_server_event(ServerEvent::ClientConnected {
            client_id: 2,
            cols: 80,
            rows: 24,
            cell_width_px: 0,
            cell_height_px: 0,
            render_encoding: RenderEncoding::TerminalAnsi,
            keybindings: None,
            direct_attach_requested: true,
            direct_graphics: false,
            writer,
        }));
        assert!(
            server.handle_server_event(ServerEvent::ClientAttachTerminal {
                client_id: 2,
                terminal_id: terminal_id_string.clone(),
                takeover: false,
            })
        );
        assert_eq!(server.foreground_client_id, Some(1));
        assert!(server
            .app
            .state
            .direct_attach_resize_locks
            .contains(&terminal_id));
        assert_eq!(
            server
                .app
                .terminal_runtimes
                .get(&terminal_id)
                .expect("runtime")
                .current_size(),
            (24, 80)
        );

        assert!(server.handle_server_event(ServerEvent::ClientDisconnected { client_id: 2 }));

        assert!(!server
            .app
            .state
            .direct_attach_resize_locks
            .contains(&terminal_id));
        assert_eq!(
            server
                .app
                .terminal_runtimes
                .get(&terminal_id)
                .expect("runtime")
                .current_size(),
            expected_app_size
        );
        drop(server);
        drop(_runtime_guard);
        rt.shutdown_timeout(Duration::from_millis(100));
    }

    #[test]
    fn render_and_stream_sends_terminal_frame_for_terminal_ansi_client() {
        let mut server = test_headless_server();
        let (client_tx, _client_control_rx, client_rx) = test_client_writer();

        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::TerminalAnsi,
                Some(client_tx),
            ),
        );
        server.foreground_client_id = Some(1);

        server.render_and_stream();

        match read_server_message(
            client_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("terminal frame"),
        ) {
            ServerMessage::Terminal(frame) => {
                assert_eq!(frame.seq, 1);
                assert_eq!((frame.width, frame.height), (80, 24));
                assert!(frame.full);
                assert!(!frame.bytes.is_empty());
            }
            other => panic!("expected terminal frame, got {other:?}"),
        }
        assert_eq!(
            server
                .clients
                .get(&1)
                .unwrap()
                .render_state
                .terminal_seq()
                .unwrap(),
            1
        );
    }

    #[test]
    fn render_and_stream_sends_large_terminal_frame_for_terminal_ansi_client() {
        let mut server = test_headless_server();
        server.app.state.workspaces = vec![crate::workspace::Workspace::test_new("test")];
        server.app.state.ensure_test_terminals();
        server.app.state.active = Some(0);
        server.app.state.selected = 0;
        server.app.state.mode = crate::app::Mode::Terminal;
        let (client_tx, _client_control_rx, client_rx) = test_client_writer();

        server.clients.insert(
            1,
            ClientConnection::new(
                (278, 85),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::TerminalAnsi,
                Some(client_tx),
            ),
        );
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();

        server.render_and_stream();
        match read_server_message(
            client_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("initial terminal frame"),
        ) {
            ServerMessage::Terminal(frame) => {
                assert_eq!(frame.seq, 1);
                assert_eq!((frame.width, frame.height), (278, 85));
                assert!(frame.full);
            }
            other => panic!("expected terminal frame, got {other:?}"),
        }

        assert!(server.handle_server_event(ServerEvent::ClientResize {
            client_id: 1,
            cols: 710,
            rows: 202,
            cell_width_px: 0,
            cell_height_px: 0,
        }));
        server.render_and_stream();

        match read_server_message(
            client_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("large terminal frame"),
        ) {
            ServerMessage::Terminal(frame) => {
                assert_eq!(frame.seq, 2);
                assert_eq!((frame.width, frame.height), (710, 202));
                assert!(frame.full);
                assert!(!frame.bytes.is_empty());
                let framed =
                    HeadlessServer::frame_server_message(&ServerMessage::Terminal(frame.clone()))
                        .expect("large frame should remain within the normal transport cap");
                assert!(framed.len().saturating_sub(4) <= MAX_FRAME_SIZE);
            }
            other => panic!("expected terminal frame, got {other:?}"),
        }

        server.app.state.mode = crate::app::Mode::Navigate;
        server.render_and_stream();
        match read_server_message(
            client_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("follow-up terminal frame"),
        ) {
            ServerMessage::Terminal(frame) => assert_eq!(frame.seq, 3),
            other => panic!("expected terminal frame, got {other:?}"),
        }

        shutdown_test_runtimes(&mut server);
    }

    #[test]
    fn terminal_ansi_input_does_not_reset_blit_baseline() {
        let mut server = test_headless_server();
        let (client_tx, _client_control_rx, client_rx) = test_client_writer();

        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::TerminalAnsi,
                Some(client_tx),
            ),
        );
        server.foreground_client_id = Some(1);

        server.render_and_stream();
        let _ = client_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("initial terminal frame");
        assert_eq!(
            server
                .clients
                .get(&1)
                .unwrap()
                .render_state
                .terminal_seq()
                .unwrap(),
            1
        );

        assert!(!server.handle_server_event(ServerEvent::ClientInput {
            client_id: 1,
            data: Vec::new(),
        }));
        server.render_and_stream();

        assert_eq!(
            server
                .clients
                .get(&1)
                .unwrap()
                .render_state
                .terminal_seq()
                .unwrap(),
            1
        );
        assert!(client_rx.recv_timeout(Duration::from_millis(50)).is_err());
    }

    #[test]
    fn outer_focus_gained_repaints_terminal_ansi_without_clearing() {
        let mut server = test_headless_server();
        let (client_tx, _client_control_rx, client_rx) = test_client_writer();

        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::TerminalAnsi,
                Some(client_tx),
            ),
        );
        server.foreground_client_id = Some(1);

        server.render_and_stream();
        let _ = client_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("initial terminal frame");

        assert!(server.handle_server_event(ServerEvent::ClientInput {
            client_id: 1,
            data: b"\x1b[I".to_vec(),
        }));
        server.render_and_stream();

        match read_server_message(client_rx.recv_timeout(Duration::from_millis(100)).unwrap()) {
            ServerMessage::Terminal(frame) => {
                assert_eq!(frame.seq, 2);
                assert!(frame.full);
                assert!(!frame.bytes.windows(4).any(|bytes| bytes == b"\x1b[2J"));
            }
            other => panic!("expected terminal frame, got {other:?}"),
        }
    }

    #[test]
    fn outer_focus_gained_repaints_an_unchanged_semantic_frame() {
        let mut server = test_headless_server();
        let (client_tx, _client_control_rx, client_rx) = test_client_writer();

        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(client_tx),
            ),
        );
        server.foreground_client_id = Some(1);

        server.render_and_stream();
        let initial = read_server_frame(
            client_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("initial semantic frame"),
        );

        assert!(server.handle_server_event(ServerEvent::ClientInput {
            client_id: 1,
            data: b"\x1b[I".to_vec(),
        }));
        server.render_and_stream();

        let repaint = read_server_frame(
            client_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("semantic focus repaint"),
        );
        assert_frame_data_eq(&repaint, &initial);
    }

    #[test]
    fn terminal_ansi_repaint_survives_a_full_render_queue_without_clearing() {
        let mut server = test_headless_server();
        let (client_tx, _client_control_rx, client_rx) = test_client_writer();
        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::TerminalAnsi,
                Some(client_tx),
            ),
        );
        server.foreground_client_id = Some(1);
        server.render_and_stream();
        let _ = client_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("initial terminal frame");

        let queued = HeadlessServer::frame_server_message(&ServerMessage::ReloadSoundConfig)
            .expect("serialize dummy message");
        server
            .clients
            .get(&1)
            .unwrap()
            .writer
            .as_ref()
            .unwrap()
            .render
            .try_send(queued)
            .expect("pre-fill render queue");
        assert!(server.handle_server_event(ServerEvent::ClientInput {
            client_id: 1,
            data: b"\x1b[I".to_vec(),
        }));

        server.render_and_stream();
        assert!(server.clients.get(&1).unwrap().render_pending);
        assert!(matches!(
            read_server_message(client_rx.recv_timeout(Duration::from_millis(100)).unwrap()),
            ServerMessage::ReloadSoundConfig
        ));

        assert!(server.handle_server_event(ServerEvent::ClientWriterDrained { client_id: 1 }));
        server.render_and_stream();
        match read_server_message(client_rx.recv_timeout(Duration::from_millis(100)).unwrap()) {
            ServerMessage::Terminal(frame) => {
                assert_eq!(frame.seq, 2);
                assert!(frame.full);
                assert!(!frame.bytes.windows(4).any(|bytes| bytes == b"\x1b[2J"));
            }
            other => panic!("expected terminal repaint frame, got {other:?}"),
        }
    }

    #[test]
    fn focus_and_shared_resize_repaints_preserve_uploaded_graphics_cache() {
        fn marked_client(writer: ClientWriter) -> ClientConnection {
            let mut client = ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize {
                    width_px: 10,
                    height_px: 20,
                },
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(writer),
            );
            client.graphics_cache.test_mark_non_empty();
            client
        }

        let mut focus_server = test_headless_server();
        let (writer, _control_rx, _render_rx) = test_client_writer();
        focus_server.clients.insert(1, marked_client(writer));
        focus_server.foreground_client_id = Some(1);
        assert!(focus_server.handle_server_event(ServerEvent::ClientInput {
            client_id: 1,
            data: b"\x1b[I".to_vec(),
        }));
        let focus_client = focus_server.clients.get(&1).unwrap();
        assert!(!focus_client.graphics_surface_reset_pending);
        assert!(!focus_client.graphics_cache.is_empty());

        let mut resize_server = test_headless_server();
        let (writer, _control_rx, _render_rx) = test_client_writer();
        resize_server.clients.insert(1, marked_client(writer));
        resize_server.foreground_client_id = Some(1);
        resize_server.resize_shared_runtime_to_effective_size();
        let resize_client = resize_server.clients.get(&1).unwrap();
        assert!(!resize_client.graphics_surface_reset_pending);
        assert!(!resize_client.graphics_cache.is_empty());
    }

    #[tokio::test]
    async fn outer_focus_gained_client_render_pending_survives_semantic_render_queue_full() {
        let (mut server, client_rx, pane_id) = retained_test_server(b"aaaa");

        server.render_and_stream();
        let _ = client_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("initial semantic frame");

        let queued = HeadlessServer::frame_server_message(&ServerMessage::ReloadSoundConfig)
            .expect("serialize dummy message");
        server
            .clients
            .get(&1)
            .unwrap()
            .writer
            .as_ref()
            .unwrap()
            .render
            .try_send(queued)
            .expect("pre-fill render queue");

        assert!(server.handle_server_event(ServerEvent::ClientInput {
            client_id: 1,
            data: b"\x1b[I".to_vec(),
        }));
        assert!(server.clients.get(&1).unwrap().render_pending);

        server.render_and_stream();

        assert!(server.clients.get(&1).unwrap().render_pending);
        assert!(matches!(
            read_server_message(client_rx.recv_timeout(Duration::from_millis(100)).unwrap()),
            ServerMessage::ReloadSoundConfig
        ));

        let runtime = server
            .app
            .state
            .runtime_for_pane_in_workspace(&server.app.terminal_runtimes, 0, pane_id)
            .expect("runtime");
        runtime.test_process_pty_bytes(b"\rZ");

        assert!(!server.render_retained_pty_update_and_stream());
        assert!(client_rx.recv_timeout(Duration::from_millis(50)).is_err());

        assert!(server.handle_server_event(ServerEvent::ClientWriterDrained { client_id: 1 }));
        server.render_and_stream();

        assert!(!server.clients.get(&1).unwrap().render_pending);
        assert!(matches!(
            read_server_message(client_rx.recv_timeout(Duration::from_millis(100)).unwrap()),
            ServerMessage::Frame(_)
        ));
    }

    #[test]
    fn outer_focus_gained_does_not_force_terminal_ansi_full_redraw_when_disabled() {
        let mut server = test_headless_server();
        server.app.state.redraw_on_focus_gained = false;
        let (client_tx, _client_control_rx, client_rx) = test_client_writer();

        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::TerminalAnsi,
                Some(client_tx),
            ),
        );
        server.foreground_client_id = Some(1);

        server.render_and_stream();
        let _ = client_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("initial terminal frame");

        server.handle_server_event(ServerEvent::ClientInput {
            client_id: 1,
            data: b"\x1b[I".to_vec(),
        });
        server.render_and_stream();

        assert!(client_rx.recv_timeout(Duration::from_millis(50)).is_err());
        assert_eq!(server.clients[&1].outer_terminal_focus, Some(true));
        assert_eq!(server.app.state.outer_terminal_focus, Some(true));
        assert_eq!(
            server
                .clients
                .get(&1)
                .unwrap()
                .render_state
                .terminal_seq()
                .unwrap(),
            1
        );
    }

    #[test]
    fn outer_focus_gained_does_not_mark_semantic_render_pending_when_disabled() {
        let mut server = test_headless_server();
        server.app.state.redraw_on_focus_gained = false;
        let (client_tx, _client_control_rx, _client_rx) = test_client_writer();

        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(client_tx),
            ),
        );
        server.foreground_client_id = Some(1);

        assert!(server.handle_server_event(ServerEvent::ClientInput {
            client_id: 1,
            data: b"\x1b[I".to_vec(),
        }));

        assert!(!server.clients.get(&1).unwrap().render_pending);
        assert!(!server.app.full_redraw_pending);
        assert_eq!(server.clients[&1].outer_terminal_focus, Some(true));
        assert_eq!(server.app.state.outer_terminal_focus, Some(true));
    }

    #[test]
    fn full_render_queue_does_not_advance_terminal_ansi_baseline() {
        let mut server = test_headless_server();
        let (client_tx, _client_control_rx, client_rx) = test_client_writer();
        let queued = HeadlessServer::frame_server_message(&ServerMessage::ReloadSoundConfig)
            .expect("serialize dummy message");
        client_tx
            .render
            .try_send(queued)
            .expect("pre-fill render queue");

        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::TerminalAnsi,
                Some(client_tx),
            ),
        );
        server.foreground_client_id = Some(1);

        server.render_and_stream();

        assert_eq!(
            server
                .clients
                .get(&1)
                .unwrap()
                .render_state
                .terminal_seq()
                .unwrap(),
            0
        );
        assert!(matches!(
            read_server_message(client_rx.recv_timeout(Duration::from_millis(100)).unwrap()),
            ServerMessage::ReloadSoundConfig
        ));
        assert!(client_rx.recv_timeout(Duration::from_millis(50)).is_err());
    }

    #[test]
    fn writer_drained_retries_pending_terminal_ansi_render() {
        let mut server = test_headless_server();
        let (client_tx, _client_control_rx, client_rx) = test_client_writer();
        let queued = HeadlessServer::frame_server_message(&ServerMessage::ReloadSoundConfig)
            .expect("serialize dummy message");
        client_tx
            .render
            .try_send(queued)
            .expect("pre-fill render queue");

        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::TerminalAnsi,
                Some(client_tx),
            ),
        );
        server.foreground_client_id = Some(1);

        server.render_and_stream();
        assert!(server.clients.get(&1).unwrap().render_pending);
        assert!(matches!(
            read_server_message(client_rx.recv_timeout(Duration::from_millis(100)).unwrap()),
            ServerMessage::ReloadSoundConfig
        ));

        assert!(server.handle_server_event(ServerEvent::ClientWriterDrained { client_id: 1 }));
        server.render_and_stream();

        match read_server_message(client_rx.recv_timeout(Duration::from_millis(100)).unwrap()) {
            ServerMessage::Terminal(frame) => assert_eq!(frame.seq, 1),
            other => panic!("expected terminal frame, got {other:?}"),
        }
        assert_eq!(
            server
                .clients
                .get(&1)
                .unwrap()
                .render_state
                .terminal_seq()
                .unwrap(),
            1
        );
        assert!(!server.clients.get(&1).unwrap().render_pending);
    }

    #[test]
    fn render_and_stream_skips_identical_frame_sends() {
        let mut server = test_headless_server();
        server.app.state.workspaces = vec![crate::workspace::Workspace::test_new("test")];
        server.app.state.active = Some(0);
        server.app.state.selected = 0;
        server.app.state.mode = crate::app::Mode::Terminal;

        let (client_tx, _client_control_rx, client_rx) = test_client_writer();

        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(client_tx),
            ),
        );
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();
        server.resize_shared_runtime_to_effective_size();

        server.render_and_stream();
        let first = client_rx.recv_timeout(Duration::from_millis(100));
        assert!(first.is_ok(), "expected first frame to be sent");

        server.render_and_stream();
        assert!(
            client_rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "identical frame should not be sent twice"
        );
    }

    #[test]
    fn pty_visibility_respects_zoom_client_readiness_and_unknown_origins() {
        let (mut server, _) = hidden_pty_visibility_test_server(&[(120, 40)]);
        let original = server.app.state.workspaces[0].tabs[0].root_pane;
        let focused =
            server.app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        server.app.state.workspaces[0].tabs[0].zoomed = true;
        assert!(!server.pty_sources_visible_to_any_render_target(&HashSet::from([original])));
        assert!(server.pty_sources_visible_to_any_render_target(&HashSet::from([focused])));
        let unknown = crate::layout::PaneId::from_raw(u32::MAX);
        assert!(server.pty_sources_visible_to_any_render_target(&HashSet::from([unknown])));
        server.clients.get_mut(&1).unwrap().mode = ClientConnectionMode::TerminalPending;
        assert!(
            !server.pty_sources_visible_to_any_render_target(&HashSet::from([focused, unknown]))
        );
        server.clients.get_mut(&1).unwrap().mode = ClientConnectionMode::App;
        server.clients.get_mut(&1).unwrap().writer = None;
        assert!(
            !server.pty_sources_visible_to_any_render_target(&HashSet::from([focused, unknown]))
        );
    }

    #[test]
    fn generic_and_explicit_full_requests_are_never_hidden_pty_work() {
        let (server, pane_id) = hidden_pty_visibility_test_server(&[]);
        assert!(server.app.render_dirty.request_pty(pane_id));
        assert!(!server.has_pending_presentation_work(false));
        assert!(server.has_pending_presentation_work(true));
        server.app.render_dirty.request_generic();
        assert!(server.has_pending_presentation_work(false));
        let _ = server.app.render_dirty.take();
        assert!(!server.has_pending_presentation_work(false));
    }

    #[test]
    fn visible_source_wakes_pending_hidden_work() {
        let (server, background_pane) = hidden_pty_visibility_test_server(&[(120, 40)]);
        let visible_pane = server.app.state.workspaces[0].tabs[0].root_pane;
        server.sync_immediate_pty_sources();

        assert!(server.app.render_dirty.request_pty(background_pane));
        assert!(!server.has_pending_presentation_work(false));
        assert!(server.app.render_dirty.request_pty(visible_pane));
        assert!(server.has_pending_presentation_work(false));
    }

    #[test]
    fn inactive_tab_pty_source_is_hidden_until_tab_focus() {
        let (server, background_pane) = hidden_pty_visibility_test_server(&[]);
        let sources = HashSet::from([background_pane]);
        assert!(!server.pty_sources_visible_to_any_render_target(&sources));

        let (mut server, background_pane) =
            hidden_pty_visibility_test_server(&[(120, 40), (44, 20)]);
        let sources = HashSet::from([background_pane]);
        assert!(!server.pty_sources_visible_to_any_render_target(&sources));

        server.app.state.workspaces[0].switch_tab(1);
        assert!(server.pty_sources_visible_to_any_render_target(&sources));
    }

    #[tokio::test]
    async fn hidden_pty_output_appears_after_switching_to_its_tab() {
        let mut server = test_headless_server();
        let mut workspace = crate::workspace::Workspace::test_new("test");
        let background_tab = workspace.test_add_tab(Some("background"));
        let background_pane = workspace.tabs[background_tab].root_pane;
        workspace.insert_test_runtime(
            background_pane,
            crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b"before"),
        );
        server.app.state.workspaces = vec![workspace];
        server.app.state.active = Some(0);
        server.app.state.selected = 0;
        server.app.state.mode = crate::app::Mode::Terminal;

        let (client_tx, _client_control_rx, client_rx) = test_client_writer();
        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(client_tx),
            ),
        );
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();
        server.resize_shared_runtime_to_effective_size();
        server.render_and_stream();
        let _initial_frame = client_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("initial frame");

        let runtime = server
            .app
            .state
            .runtime_for_pane_in_workspace(&server.app.terminal_runtimes, 0, background_pane)
            .expect("background runtime");
        runtime.test_process_pty_bytes(b"\rhidden-update");
        assert!(server.app.render_dirty.request_pty(background_pane));
        let request = server.app.render_dirty.take();
        let pty = if server.pty_sources_visible_to_any_render_target(&request.pty_sources) {
            PtyRenderState::Visible
        } else {
            PtyRenderState::Hidden
        };
        assert_eq!(
            retained_render_plan(RetainedRenderInput {
                needs_full_render: false,
                animation: false,
                pty,
            }),
            RetainedRenderPlan::HiddenPty
        );
        assert!(client_rx.recv_timeout(Duration::from_millis(50)).is_err());

        server.app.state.workspaces[0].switch_tab(background_tab);
        server.render_and_stream();
        let visible_frame = read_server_frame(
            client_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("frame after tab switch"),
        );
        assert!(frame_text(&visible_frame).contains("hidden-update"));
    }

    #[test]
    fn direct_terminal_attach_keeps_hidden_pty_source_renderable() {
        let (mut server, background_pane) = hidden_pty_visibility_test_server(&[]);
        let terminal_id = server.app.state.workspaces[0]
            .terminal_id(background_pane)
            .expect("background terminal id")
            .to_string();
        let (client_tx, _client_control_rx, _client_rx) = test_client_writer();
        server.clients.insert(
            1,
            ClientConnection::new_with_mode(
                ClientConnectionMode::TerminalAttach { terminal_id },
                None,
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(client_tx),
            ),
        );

        let other_pane = server.app.state.workspaces[0].tabs[0].root_pane;
        server.sync_immediate_pty_sources();
        assert!(server.app.render_dirty.request_pty(other_pane));
        assert!(!server.has_pending_presentation_work(false));
        assert!(server.app.render_dirty.request_pty(background_pane));
        assert!(server.has_pending_presentation_work(false));
        assert!(server.pty_sources_visible_to_any_render_target(&HashSet::from([background_pane])));
        assert!(!server.pty_sources_visible_to_any_render_target(&HashSet::from([other_pane])));
        server.clients.get_mut(&1).unwrap().writer = None;
        assert!(!server.pty_sources_visible_to_any_render_target(&HashSet::from([background_pane])));
    }

    #[test]
    fn direct_terminal_observer_wakes_its_hidden_source_with_an_app_client() {
        let (mut server, background_pane) = hidden_pty_visibility_test_server(&[(120, 40)]);
        let hidden_tab = server.app.state.workspaces[0].test_add_tab(Some("hidden"));
        let hidden_pane = server.app.state.workspaces[0].tabs[hidden_tab].root_pane;
        let terminal_id = server.app.state.workspaces[0]
            .terminal_id(background_pane)
            .expect("background terminal id")
            .to_string();
        let (client_tx, _client_control_rx, _client_rx) = test_client_writer();
        server.clients.insert(
            2,
            ClientConnection::new_with_mode(
                ClientConnectionMode::TerminalObserve { terminal_id },
                None,
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                2,
                RenderEncoding::SemanticFrame,
                Some(client_tx),
            ),
        );

        server.sync_immediate_pty_sources();
        assert!(server.app.render_dirty.request_pty(hidden_pane));
        assert!(!server.has_pending_presentation_work(false));
        assert!(server.app.render_dirty.request_pty(background_pane));
        assert!(server.has_pending_presentation_work(false));
    }

    #[tokio::test]
    async fn retained_pty_update_streams_dirty_row_from_last_frame() {
        let (mut server, client_rx, pane_id) = retained_test_server(b"aaaa");
        server.render_and_stream();
        let first = read_server_frame(
            client_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("initial frame"),
        );
        assert!(first.cells.iter().any(|cell| cell.symbol == "a"));

        let runtime = server
            .app
            .state
            .runtime_for_pane_in_workspace(&server.app.terminal_runtimes, 0, pane_id)
            .expect("runtime");
        runtime.test_process_pty_bytes(b"\rZ");

        assert!(server.render_retained_pty_update_and_stream());
        let patched = read_server_frame(
            client_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("retained frame"),
        );
        assert!(patched.cells.iter().any(|cell| cell.symbol == "Z"));
        assert_eq!((patched.width, patched.height), (80, 24));
    }

    #[tokio::test]
    async fn retained_pty_update_declines_while_toast_is_visible() {
        let (mut server, client_rx, pane_id) = retained_test_server(b"aaaa");
        server.app.state.toast = Some(crate::app::state::ToastNotification {
            kind: crate::app::state::ToastKind::NeedsAttention,
            title: "pi needs attention".to_owned(),
            context: "background · 2".to_owned(),
            position: None,
            target: None,
        });
        server.render_and_stream();
        let initial = read_server_frame(
            client_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("initial frame"),
        );
        assert!(
            frame_text(&initial).contains("pi needs attention"),
            "expected initial full frame to include toast text"
        );

        let toast_row = server.app.state.view.toast_hit_area.y;
        let inner_rect = server.app.state.view.pane_infos[0].inner_rect;
        let pane_row = toast_row
            .checked_sub(inner_rect.y)
            .expect("toast should overlap the pane")
            + 1;
        assert!(pane_row <= inner_rect.height);
        let runtime = server
            .app
            .state
            .runtime_for_pane_in_workspace(&server.app.terminal_runtimes, 0, pane_id)
            .expect("runtime");
        runtime.test_process_pty_bytes(format!("\x1b[{pane_row};1Hzzzz").as_bytes());

        assert!(!server.render_retained_pty_update_and_stream());
        assert!(
            client_rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "retained path should not stream a frame that can overwrite toast cells"
        );
    }

    #[tokio::test]
    async fn retained_pty_update_declines_while_copy_feedback_is_visible() {
        let (mut server, client_rx, pane_id) = retained_test_server(b"aaaa");
        server.app.state.copy_feedback = Some(crate::app::state::CopyFeedback {
            message: "copied to clipboard".to_owned(),
        });
        server.render_and_stream();
        // Drain the initial full frame so the later timeout only observes retained-path output.
        let _initial = read_server_frame(
            client_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("initial frame"),
        );

        let runtime = server
            .app
            .state
            .runtime_for_pane_in_workspace(&server.app.terminal_runtimes, 0, pane_id)
            .expect("runtime");
        runtime.test_process_pty_bytes(b"\rZ");

        assert!(!server.render_retained_pty_update_and_stream());
        assert!(
            client_rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "retained path should not stream a frame that can overwrite copy feedback cells"
        );
    }

    #[tokio::test]
    async fn retained_pty_update_resumes_after_copy_feedback_expires() {
        let (mut server, client_rx, pane_id) = retained_test_server(b"aaaa");
        server.app.state.copy_feedback = Some(crate::app::state::CopyFeedback {
            message: "copied to clipboard".to_owned(),
        });
        server.app.copy_feedback_deadline = Some(Instant::now());
        server.render_and_stream();
        let _initial = read_server_frame(
            client_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("initial frame"),
        );

        let runtime = server
            .app
            .state
            .runtime_for_pane_in_workspace(&server.app.terminal_runtimes, 0, pane_id)
            .expect("runtime");
        runtime.test_process_pty_bytes(b"\rZ");

        assert!(!server.render_retained_pty_update_and_stream());
        assert!(server.handle_scheduled_tasks_headless(Instant::now(), false));
        assert!(server.app.state.copy_feedback.is_none());
        assert!(server.render_retained_pty_update_and_stream());
        let resumed = read_server_frame(
            client_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("retained frame after copy feedback expiry"),
        );
        assert!(resumed.cells.iter().any(|cell| cell.symbol == "Z"));
    }

    #[tokio::test]
    async fn retained_pty_update_declines_while_config_diagnostic_is_visible() {
        let (mut server, client_rx, pane_id) = retained_test_server(b"aaaa");
        server.app.state.config_diagnostic = Some("config warning".to_owned());
        server.render_and_stream();
        // Drain the initial full frame so the later timeout only observes retained-path output.
        let _initial = read_server_frame(
            client_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("initial frame"),
        );

        let runtime = server
            .app
            .state
            .runtime_for_pane_in_workspace(&server.app.terminal_runtimes, 0, pane_id)
            .expect("runtime");
        runtime.test_process_pty_bytes(b"\rZ");

        assert!(!server.render_retained_pty_update_and_stream());
        assert!(
            client_rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "retained path should not stream a frame that can overwrite config diagnostic cells"
        );
    }

    #[tokio::test]
    async fn retained_pty_update_matches_full_render_frame() {
        let initial = b"\x1b[6 qleft \xe4\xb8\xad";
        let update = b"\r\x1b[44mZ\x1b[0m";
        let (mut retained_server, retained_rx, retained_pane_id) = retained_test_server(initial);
        let (mut full_server, full_rx, full_pane_id) = retained_test_server(initial);

        retained_server.render_and_stream();
        let _ = retained_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("initial retained baseline");
        full_server.render_and_stream();
        let _ = full_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("initial full baseline");

        retained_server
            .app
            .state
            .runtime_for_pane_in_workspace(
                &retained_server.app.terminal_runtimes,
                0,
                retained_pane_id,
            )
            .expect("retained runtime")
            .test_process_pty_bytes(update);
        full_server
            .app
            .state
            .runtime_for_pane_in_workspace(&full_server.app.terminal_runtimes, 0, full_pane_id)
            .expect("full runtime")
            .test_process_pty_bytes(update);

        assert!(retained_server.render_retained_pty_update_and_stream());
        full_server.render_and_stream();

        let retained_frame = read_server_frame(
            retained_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("retained frame"),
        );
        let full_frame = read_server_frame(
            full_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("full frame"),
        );
        assert_frame_data_eq(&retained_frame, &full_frame);
    }

    #[tokio::test]
    async fn retained_pty_and_animation_update_matches_same_tick_full_render() {
        let (mut retained_server, retained_rx, retained_pane_id) = retained_test_server(b"working");
        let (mut full_server, full_rx, full_pane_id) = retained_test_server(b"working");
        set_first_test_pane_working(&mut retained_server);
        set_first_test_pane_working(&mut full_server);

        retained_server.render_and_stream();
        full_server.render_and_stream();
        let _ = retained_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("initial retained baseline");
        let _ = full_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("initial full baseline");

        for (server, pane_id) in [
            (&mut retained_server, retained_pane_id),
            (&mut full_server, full_pane_id),
        ] {
            server
                .app
                .state
                .runtime_for_pane_in_workspace(&server.app.terminal_runtimes, 0, pane_id)
                .expect("runtime")
                .test_process_pty_bytes(b"\rZ");
            server.app.state.spinner_tick = crate::app::WORKING_ANIMATION_TICK_STEP;
        }

        assert!(retained_server.render_retained_pty_animation_update_and_stream());
        full_server.render_and_stream();
        let retained_frame = read_server_frame(
            retained_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("combined retained frame"),
        );
        let full_frame = read_server_frame(
            full_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("combined full frame"),
        );
        assert_frame_data_eq(&retained_frame, &full_frame);
    }

    #[tokio::test]
    async fn retained_pty_update_streams_cursor_only_change() {
        let initial = b"abcd";
        let update = b"\x1b[D";
        let (mut retained_server, retained_rx, retained_pane_id) = retained_test_server(initial);
        let (mut full_server, full_rx, full_pane_id) = retained_test_server(initial);

        retained_server.render_and_stream();
        let _ = retained_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("initial retained baseline");
        full_server.render_and_stream();
        let _ = full_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("initial full baseline");

        retained_server
            .app
            .state
            .runtime_for_pane_in_workspace(
                &retained_server.app.terminal_runtimes,
                0,
                retained_pane_id,
            )
            .expect("retained runtime")
            .test_process_pty_bytes(update);
        full_server
            .app
            .state
            .runtime_for_pane_in_workspace(&full_server.app.terminal_runtimes, 0, full_pane_id)
            .expect("full runtime")
            .test_process_pty_bytes(update);

        assert!(retained_server.render_retained_pty_update_and_stream());
        full_server.render_and_stream();

        let retained_frame = read_server_frame(
            retained_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("retained cursor frame"),
        );
        let full_frame = read_server_frame(
            full_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("full cursor frame"),
        );
        assert_frame_data_eq(&retained_frame, &full_frame);
    }

    #[tokio::test]
    async fn retained_pty_update_declines_unsafe_mode_without_consuming_dirty_rows() {
        let (mut server, client_rx, pane_id) = retained_test_server(b"aaaa");
        server.render_and_stream();
        let _ = client_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("initial frame");

        let runtime = server
            .app
            .state
            .runtime_for_pane_in_workspace(&server.app.terminal_runtimes, 0, pane_id)
            .expect("runtime");
        runtime.test_process_pty_bytes(b"\rZ");

        server.app.state.mode = crate::app::Mode::Navigate;
        assert!(!server.render_retained_pty_update_and_stream());
        assert!(client_rx.recv_timeout(Duration::from_millis(50)).is_err());

        server.app.state.mode = crate::app::Mode::Terminal;
        assert!(server.render_retained_pty_update_and_stream());
        let patched = read_server_frame(
            client_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("retained frame after safe mode"),
        );
        assert!(patched.cells.iter().any(|cell| cell.symbol == "Z"));
    }

    #[tokio::test]
    async fn headless_full_render_clears_full_redraw_pending_for_future_retained_updates() {
        let (mut server, client_rx, pane_id) = retained_test_server(b"aaaa");
        server.app.full_redraw_pending = true;

        server.render_and_stream();
        let _ = client_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("full redraw frame");
        assert!(!server.app.full_redraw_pending);

        let runtime = server
            .app
            .state
            .runtime_for_pane_in_workspace(&server.app.terminal_runtimes, 0, pane_id)
            .expect("runtime");
        runtime.test_process_pty_bytes(b"\rZ");

        assert!(server.render_retained_pty_update_and_stream());
    }

    #[tokio::test]
    async fn retained_pty_update_declines_when_patch_would_stale_hyperlinks() {
        let (mut server, client_rx, pane_id) = retained_test_server(b"link");
        server.render_and_stream();
        let _ = client_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("initial frame");
        let inner_rect = server.app.state.view.pane_infos[0].inner_rect;
        let client = server.clients.get_mut(&1).unwrap();
        let mut frame = client.render_state.last_frame().unwrap().clone();
        frame.hyperlinks = vec!["https://example.com".to_owned()];
        let hyperlink_idx =
            usize::from(inner_rect.y) * usize::from(frame.width) + usize::from(inner_rect.x);
        frame.cells[hyperlink_idx].hyperlink = Some(0);
        let prepared = client
            .render_state
            .prepare_frame(frame)
            .expect("hyperlink frame differs");
        client.render_state.commit_sent_frame(prepared);

        let runtime = server
            .app
            .state
            .runtime_for_pane_in_workspace(&server.app.terminal_runtimes, 0, pane_id)
            .expect("runtime");
        runtime.test_process_pty_bytes(b"\rplain");

        assert!(!server.render_retained_pty_update_and_stream());
        assert!(client_rx.recv_timeout(Duration::from_millis(50)).is_err());

        server.render_and_stream();
        let full = read_server_frame(
            client_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("full frame after hyperlink overwrite"),
        );
        assert!(
            full.cells.iter().all(|cell| cell.hyperlink.is_none()),
            "full render should clear overwritten hyperlink cells"
        );
    }

    #[tokio::test]
    async fn retained_pty_update_allows_dirty_row_that_creates_plain_url() {
        let (mut server, client_rx, pane_id) = retained_test_server(b"plain");
        server.render_and_stream();
        let _ = client_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("initial frame");

        let runtime = server
            .app
            .state
            .runtime_for_pane_in_workspace(&server.app.terminal_runtimes, 0, pane_id)
            .expect("runtime");
        runtime.test_process_pty_bytes(b"\rhttps://example.com/new");

        assert!(server.render_retained_pty_update_and_stream());
        let patched = read_server_frame(
            client_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("retained frame after plain URL"),
        );
        assert!(
            patched.hyperlinks.is_empty(),
            "retained render should not synthesize plain URL hyperlink metadata"
        );
    }

    #[tokio::test]
    async fn retained_pty_update_allows_kitty_enabled_empty_graphics_cache() {
        let (mut server, client_rx, pane_id) = retained_test_server(b"aaaa");
        server.app.state.kitty_graphics_enabled = true;
        server.clients.get_mut(&1).unwrap().cell_size = crate::kitty_graphics::HostCellSize {
            width_px: 10,
            height_px: 20,
        };

        server.render_and_stream();
        let _ = client_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("initial frame");

        let runtime = server
            .app
            .state
            .runtime_for_pane_in_workspace(&server.app.terminal_runtimes, 0, pane_id)
            .expect("runtime");
        runtime.test_process_pty_bytes(b"\rZ");

        assert!(server.render_retained_pty_update_and_stream());
        let retained = read_server_frame(
            client_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("retained frame with kitty enabled"),
        );
        assert!(retained.cells.iter().any(|cell| cell.symbol == "Z"));
    }

    #[tokio::test]
    async fn retained_pty_update_declines_when_graphics_cache_has_content() {
        let (mut server, client_rx, pane_id) = retained_test_server(b"aaaa");
        server.app.state.kitty_graphics_enabled = true;
        let client = server.clients.get_mut(&1).unwrap();
        client.cell_size = crate::kitty_graphics::HostCellSize {
            width_px: 10,
            height_px: 20,
        };

        server.render_and_stream();
        let _ = client_rx
            .recv_timeout(Duration::from_millis(100))
            .expect("initial frame");
        server
            .clients
            .get_mut(&1)
            .unwrap()
            .graphics_cache
            .test_mark_non_empty();

        let runtime = server
            .app
            .state
            .runtime_for_pane_in_workspace(&server.app.terminal_runtimes, 0, pane_id)
            .expect("runtime");
        runtime.test_process_pty_bytes(b"\rZ");

        assert!(!server.render_retained_pty_update_and_stream());
        assert!(client_rx.recv_timeout(Duration::from_millis(50)).is_err());
    }

    #[tokio::test]
    async fn full_redraw_pending_survives_full_render_queue_full() {
        let (mut server, client_rx, pane_id) = retained_test_server(b"aaaa");
        let queued = HeadlessServer::frame_server_message(&ServerMessage::ReloadSoundConfig)
            .expect("serialize dummy message");
        server
            .clients
            .get(&1)
            .unwrap()
            .writer
            .as_ref()
            .unwrap()
            .render
            .try_send(queued)
            .expect("pre-fill render queue");
        server.app.full_redraw_pending = true;

        server.render_and_stream();

        assert!(server.app.full_redraw_pending);
        assert!(server.clients.get(&1).unwrap().render_pending);
        assert!(matches!(
            read_server_message(client_rx.recv_timeout(Duration::from_millis(100)).unwrap()),
            ServerMessage::ReloadSoundConfig
        ));

        let runtime = server
            .app
            .state
            .runtime_for_pane_in_workspace(&server.app.terminal_runtimes, 0, pane_id)
            .expect("runtime");
        runtime.test_process_pty_bytes(b"\rZ");

        assert!(!server.render_retained_pty_update_and_stream());
        assert!(client_rx.recv_timeout(Duration::from_millis(50)).is_err());
    }

    #[test]
    fn client_config_reload_request_refreshes_attached_clients() {
        let mut server = test_headless_server();
        let (client_tx, client_control_rx, _client_rx) = test_client_writer();

        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(client_tx),
            ),
        );
        server.app.state.request_client_config_reload = true;

        server.drain_client_config_reload_request();

        match read_server_message(
            client_control_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("client config reload message"),
        ) {
            ServerMessage::ReloadSoundConfig => {}
            other => panic!("expected ReloadSoundConfig, got {other:?}"),
        }
        assert!(!server.app.state.request_client_config_reload);
    }

    fn window_title_test_server() -> (HeadlessServer, std::sync::mpsc::Receiver<Vec<u8>>) {
        let mut server = test_headless_server();
        server.app.state.workspaces = vec![crate::workspace::Workspace::test_new("workspace")];
        server.app.state.active = Some(0);
        server.app.state.selected = 0;
        let (client_tx, control_rx, _render_rx) = test_client_writer();
        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(client_tx),
            ),
        );
        server.promote_client_to_foreground(1);
        (server, control_rx)
    }

    fn next_window_title(
        control_rx: &std::sync::mpsc::Receiver<Vec<u8>>,
    ) -> Option<Option<String>> {
        let deadline = Instant::now() + Duration::from_secs(2);
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            let Ok(bytes) = control_rx.recv_timeout(remaining) else {
                return None;
            };
            if let ServerMessage::WindowTitle { title } = read_server_message(bytes) {
                return Some(title);
            }
        }
        None
    }

    #[test]
    fn configured_window_title_reaches_foreground_once_per_change() {
        let (mut server, control_rx) = window_title_test_server();
        server.app.configure_window_title("{workspace}/{tab}");

        server.sync_window_title();
        assert_eq!(
            next_window_title(&control_rx),
            Some(Some("workspace/1".into()))
        );
        server.sync_window_title();
        assert!(control_rx.recv_timeout(Duration::from_millis(100)).is_err());

        server.app.state.workspaces[0].tabs[0].custom_name = Some("build".into());
        server.sync_window_title();
        assert_eq!(
            next_window_title(&control_rx),
            Some(Some("workspace/build".into()))
        );
        shutdown_test_runtimes(&mut server);
    }

    #[test]
    fn attaching_client_receives_unchanged_window_title() {
        let (mut server, first_control_rx) = window_title_test_server();
        server.app.configure_window_title("{workspace}");
        server.sync_window_title();
        assert_eq!(
            next_window_title(&first_control_rx),
            Some(Some("workspace".into()))
        );

        let (client_tx, second_control_rx, _render_rx) = test_client_writer();
        server.clients.insert(
            2,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                2,
                RenderEncoding::SemanticFrame,
                Some(client_tx),
            ),
        );
        // ClientConnected assigns this directly, so delivery must be keyed by
        // recipient rather than only by title bytes.
        server.foreground_client_id = Some(2);
        server.sync_window_title();

        assert_eq!(
            next_window_title(&second_control_rx),
            Some(Some("workspace".into()))
        );
        shutdown_test_runtimes(&mut server);
    }

    #[test]
    fn api_window_title_wins_until_cleared_then_restores_configured_title() {
        let (mut server, control_rx) = window_title_test_server();
        server.app.configure_window_title("{workspace}");

        server.handle_client_window_title_api("set".into(), Some("api title".into()));
        assert_eq!(
            next_window_title(&control_rx),
            Some(Some("api title".into()))
        );

        server.app.state.workspaces[0].custom_name = Some("ops".into());
        server.sync_window_title();
        assert!(control_rx.recv_timeout(Duration::from_millis(100)).is_err());

        server.handle_client_window_title_api("clear".into(), None);
        assert_eq!(next_window_title(&control_rx), Some(Some("ops".into())));
        shutdown_test_runtimes(&mut server);
    }

    #[test]
    fn api_window_title_remains_available_when_configured_titles_default_off() {
        let (mut server, control_rx) = window_title_test_server();
        assert!(!server.app.window_title_configured());

        server.sync_window_title();
        assert!(control_rx.recv_timeout(Duration::from_millis(100)).is_err());

        server.handle_client_window_title_api("set".into(), Some("api title".into()));
        assert_eq!(
            next_window_title(&control_rx),
            Some(Some("api title".into()))
        );

        server.handle_client_window_title_api("clear".into(), None);
        assert_eq!(next_window_title(&control_rx), Some(None));
        shutdown_test_runtimes(&mut server);
    }

    #[tokio::test]
    async fn focused_terminal_title_syncs_without_sidebar_render_demand() {
        let (mut server, control_rx) = window_title_test_server();
        server.app.configure_window_title("{terminal_title}");
        server.app.state.ensure_test_terminals();
        let pane_id = server.app.state.workspaces[0].tabs[0].root_pane;
        let terminal_id = server.app.state.workspaces[0]
            .terminal_id(pane_id)
            .unwrap()
            .clone();
        let runtime = crate::terminal::TerminalRuntime::test_with_screen_bytes(80, 24, b"");
        runtime.test_process_pty_bytes("\x1b]0;\u{280b} building\x07".as_bytes());
        server.app.terminal_runtimes.insert(terminal_id, runtime);

        assert_eq!(
            server.sync_terminal_title_sources(&HashSet::from([pane_id])),
            (false, true)
        );
        assert_eq!(
            next_window_title(&control_rx),
            Some(Some("building".into()))
        );
        shutdown_test_runtimes(&mut server);
    }

    #[test]
    fn clipboard_write_targets_foreground_client_only() {
        let mut server = test_headless_server();
        let (background_tx, background_control_rx, _background_rx) = test_client_writer();
        let (foreground_tx, foreground_control_rx, _foreground_rx) = test_client_writer();

        server.clients.insert(
            1,
            ClientConnection::new(
                (120, 40),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(background_tx),
            ),
        );
        server.clients.insert(
            2,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                2,
                RenderEncoding::SemanticFrame,
                Some(foreground_tx),
            ),
        );
        server.foreground_client_id = Some(2);
        server.sync_foreground_client_state();

        let changed = server.handle_internal_event_with_forwarding(AppEvent::ClipboardWrite {
            content: b"test".to_vec(),
        });

        assert!(changed);
        assert_eq!(
            server
                .app
                .state
                .copy_feedback
                .as_ref()
                .map(|feedback| feedback.message.as_str()),
            Some("copied to clipboard")
        );
        match read_server_message(
            foreground_control_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("foreground clipboard message"),
        ) {
            ServerMessage::Clipboard { data } => assert_eq!(data, "dGVzdA=="),
            other => panic!("expected clipboard message, got {other:?}"),
        }
        assert!(
            background_control_rx
                .recv_timeout(Duration::from_millis(50))
                .is_err(),
            "background client should not receive clipboard writes"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pane_osc52_reaches_only_the_foreground_headless_client() {
        use std::{
            io::Write,
            os::{fd::IntoRawFd, unix::net::UnixStream},
        };

        let mut server = test_headless_server();
        let (background_tx, background_control_rx, _background_rx) = test_client_writer();
        let (foreground_tx, foreground_control_rx, _foreground_rx) = test_client_writer();
        server.clients.insert(
            1,
            ClientConnection::new(
                (120, 40),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(background_tx),
            ),
        );
        server.clients.insert(
            2,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                2,
                RenderEncoding::SemanticFrame,
                Some(foreground_tx),
            ),
        );
        server.clients.get_mut(&1).unwrap().mode = ClientConnectionMode::TerminalObserve {
            terminal_id: "observer-terminal".into(),
        };
        server.foreground_client_id = Some(2);
        server.sync_foreground_client_state();

        let (socket, mut pane_peer) = UnixStream::pair().expect("PTY socket pair");
        let pid = std::process::id();
        let runtime = crate::pane::PaneRuntime::from_handoff_fd(
            crate::handoff_runtime::ImportedHandoffRuntime {
                master_fd: socket.into_raw_fd(),
                state: crate::handoff_runtime::HandoffRuntimeState {
                    pane_id: 1,
                    child_pid: pid,
                    child_start_time: crate::platform::process_start_time(pid)
                        .expect("test process start time"),
                    rows: 24,
                    cols: 80,
                    cell_width_px: 9,
                    cell_height_px: 18,
                    keyboard_protocol_flags: 0,
                    keyboard_protocol_ansi: None,
                    input_state: None,
                    terminal_title: None,
                    initial_history_ansi: None,
                    hook_state: None,
                    terminal_anchor: None,
                },
            },
            0,
            crate::terminal_theme::TerminalTheme::default(),
            None,
            server.app.event_tx.clone(),
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(crate::render_signal::RenderSignal::new()),
        )
        .expect("import PTY fixture");
        runtime.set_handoff_reader_paused(false);

        pane_peer
            .write_all(b"\x1b]52;c;Y29kZXggbG9jYWwgY29weQ==\x07")
            .expect("application writes OSC 52");
        let event = tokio::time::timeout(Duration::from_secs(3), server.app.event_rx.recv())
            .await
            .expect("OSC 52 parser event timed out")
            .expect("internal event channel closed");
        let AppEvent::ClipboardWrite { content } = event else {
            panic!("OSC 52 must become a clipboard event");
        };
        assert_eq!(content, b"codex local copy");
        assert!(server.handle_internal_event_with_forwarding(AppEvent::ClipboardWrite { content }));

        match read_server_message(
            foreground_control_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("foreground clipboard message"),
        ) {
            ServerMessage::Clipboard { data } => {
                assert_eq!(data, "Y29kZXggbG9jYWwgY29weQ==")
            }
            other => panic!("expected clipboard message, got {other:?}"),
        }
        assert!(
            background_control_rx
                .recv_timeout(Duration::from_millis(50))
                .is_err(),
            "terminal-observe clients must not receive pane clipboard writes"
        );
        assert!(
            foreground_control_rx
                .recv_timeout(Duration::from_millis(50))
                .is_err(),
            "one OSC 52 write must emit exactly one foreground Clipboard message"
        );

        drop(runtime);
        drop(pane_peer);
    }

    #[test]
    fn terminal_bell_targets_foreground_client_only() {
        let mut server = test_headless_server();
        let (background_tx, background_control_rx, _background_rx) = test_client_writer();
        let (foreground_tx, foreground_control_rx, _foreground_rx) = test_client_writer();

        server.clients.insert(
            1,
            ClientConnection::new(
                (120, 40),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(background_tx),
            ),
        );
        server.clients.insert(
            2,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                2,
                RenderEncoding::SemanticFrame,
                Some(foreground_tx),
            ),
        );
        server.foreground_client_id = Some(2);

        let changed = server.handle_internal_event_with_forwarding(AppEvent::TerminalBell {
            pane_id: crate::layout::PaneId::from_raw(1),
            count: 3,
        });

        assert!(!changed);
        match read_server_message(
            foreground_control_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("foreground terminal bell message"),
        ) {
            ServerMessage::TerminalBell { count } => assert_eq!(count, 3),
            other => panic!("expected terminal bell message, got {other:?}"),
        }
        assert!(
            background_control_rx
                .recv_timeout(Duration::from_millis(50))
                .is_err(),
            "background client should not receive terminal bells"
        );

        server.foreground_client_id = None;
        server.handle_internal_event_with_forwarding(AppEvent::TerminalBell {
            pane_id: crate::layout::PaneId::from_raw(1),
            count: 1,
        });
        assert!(
            foreground_control_rx
                .recv_timeout(Duration::from_millis(50))
                .is_err(),
            "bells without a foreground client must not be retained"
        );
    }

    #[test]
    fn clipboard_write_without_foreground_client_does_not_show_feedback() {
        let mut server = test_headless_server();
        server.foreground_client_id = None;

        let changed = server.handle_internal_event_with_forwarding(AppEvent::ClipboardWrite {
            content: b"test".to_vec(),
        });

        assert!(changed);
        assert!(
            server.app.state.copy_feedback.is_none(),
            "clipboard feedback should only show when a foreground client can receive the write"
        );
    }

    #[test]
    fn clipboard_write_failed_foreground_send_does_not_show_feedback() {
        let mut server = test_headless_server();
        let (foreground_tx, foreground_control_rx, _foreground_rx) = test_client_writer();
        drop(foreground_control_rx);

        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(foreground_tx),
            ),
        );
        server.foreground_client_id = Some(1);

        let changed = server.handle_internal_event_with_forwarding(AppEvent::ClipboardWrite {
            content: b"test".to_vec(),
        });

        assert!(changed);
        assert!(
            server.app.state.copy_feedback.is_none(),
            "clipboard feedback should only show after the foreground client receives the write"
        );
        assert!(
            !server.clients.contains_key(&1),
            "failed targeted send should remove the broken foreground client"
        );
    }

    #[test]
    fn client_local_notifications_target_foreground_client_only() {
        let mut server = test_headless_server();
        let (background_tx, background_control_rx, _background_rx) = test_client_writer();
        let (foreground_tx, foreground_control_rx, _foreground_rx) = test_client_writer();

        server.clients.insert(
            1,
            ClientConnection::new(
                (120, 40),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(background_tx),
            ),
        );
        server.clients.insert(
            2,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                2,
                RenderEncoding::SemanticFrame,
                Some(foreground_tx),
            ),
        );
        server.foreground_client_id = Some(2);
        server.sync_foreground_client_state();

        assert!(server.send_to_foreground_client(ServerMessage::Notify {
            kind: protocol::NotifyKind::Toast,
            message: "pi finished".to_string(),
            body: Some("workspace 1".to_string()),
        }));

        match read_server_message(
            foreground_control_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("foreground toast message"),
        ) {
            ServerMessage::Notify {
                kind,
                message,
                body,
            } => {
                assert_eq!(kind, protocol::NotifyKind::Toast);
                assert_eq!(message, "pi finished");
                assert_eq!(body.as_deref(), Some("workspace 1"));
            }
            other => panic!("expected toast notify, got {other:?}"),
        }
        assert!(
            background_control_rx
                .recv_timeout(Duration::from_millis(50))
                .is_err(),
            "background client should not receive client-local notifications"
        );
    }

    #[test]
    fn oversized_paste_rejection_notifies_only_the_sending_client() {
        let event_hub = api::EventHub::default();
        let mut server = test_headless_server_with_event_hub(event_hub.clone());
        let (sender_writer, sender_control_rx, _sender_render_rx) = test_client_writer();
        let (foreground_writer, foreground_control_rx, _foreground_render_rx) =
            test_client_writer();

        server.clients.insert(
            1,
            ClientConnection::new(
                (120, 40),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(sender_writer),
            ),
        );
        server.clients.insert(
            2,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                2,
                RenderEncoding::SemanticFrame,
                Some(foreground_writer),
            ),
        );
        server.foreground_client_id = Some(2);
        server.sync_foreground_client_state();

        assert!(
            !server.handle_server_event(ServerEvent::ClientPasteRejected {
                client_id: 1,
                origin: PasteRejectionOrigin::RawInput,
                size: 5_000_012,
                max: 1_048_576,
            })
        );

        match read_server_message(
            sender_control_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("sending client rejection notification"),
        ) {
            ServerMessage::Notify {
                kind,
                message,
                body,
            } => {
                assert_eq!(kind, protocol::NotifyKind::Toast);
                assert_eq!(message, "Paste rejected");
                assert_eq!(
                    body.as_deref(),
                    Some("Input message is 5000012 bytes; Zynk's limit is 1048576 bytes")
                );
            }
            other => panic!("expected paste rejection notification, got {other:?}"),
        }
        assert!(
            foreground_control_rx
                .recv_timeout(Duration::from_millis(50))
                .is_err(),
            "foreground client must not receive another client's rejection"
        );
        assert_eq!(server.foreground_client_id, Some(2));
        assert_eq!(server.clients.len(), 2);
        assert!(server.app.state.toast.is_none());
        assert!(event_hub.events_after(0).is_empty());
    }

    #[test]
    fn zynk_toast_delivery_keeps_toast_in_frame_without_client_notify() {
        let mut server = test_headless_server();
        let (client_tx, client_control_rx, _client_rx) = test_client_writer();

        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(client_tx),
            ),
        );
        server.foreground_client_id = Some(1);
        server.app.state.toast_config.delivery = crate::config::ToastDelivery::Zynk;

        let changed = server.handle_internal_event_with_forwarding(AppEvent::UpdateReady {
            version: "9.9.9".to_string(),
            install_command: "zynk update".into(),
        });

        assert!(changed);
        assert!(server.app.state.toast.is_some());
        assert!(
            client_control_rx
                .recv_timeout(Duration::from_millis(50))
                .is_err(),
            "zynk delivery should render in-frame instead of forwarding a client-local notification"
        );
    }

    #[test]
    fn system_toast_delivery_forwards_system_notify_kind() {
        let mut server = test_headless_server();
        let (client_tx, client_control_rx, _client_rx) = test_client_writer();

        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(client_tx),
            ),
        );
        server.foreground_client_id = Some(1);
        server.app.state.toast_config.delivery = crate::config::ToastDelivery::System;

        let changed = server.handle_internal_event_with_forwarding(AppEvent::UpdateReady {
            version: "9.9.9".to_string(),
            install_command: "zynk update".into(),
        });

        assert!(changed);
        match read_server_message(
            client_control_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("system toast message"),
        ) {
            ServerMessage::Notify {
                kind,
                message,
                body,
            } => {
                assert_eq!(kind, protocol::NotifyKind::SystemToast);
                assert_eq!(message, "v9.9.9 available");
                assert_eq!(
                    body.as_deref(),
                    Some("detach, run `zynk update`, then follow its restart guidance")
                );
            }
            other => panic!("expected system toast notify, got {other:?}"),
        }
    }

    #[test]
    fn notification_show_api_forwards_system_notification_to_foreground_client() {
        let mut server = test_headless_server();
        let (client_tx, client_control_rx, _client_rx) = test_client_writer();

        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(client_tx),
            ),
        );
        server.foreground_client_id = Some(1);
        server.app.state.toast_config.delivery = crate::config::ToastDelivery::System;

        let (respond_to, response_rx) = std::sync::mpsc::channel();
        let changed = server.handle_api_request_with_shutdown_check(api::ApiRequestMessage {
            mach_admission: None,
            request: api::schema::Request {
                id: "notify".into(),
                method: api::schema::Method::NotificationShow(
                    api::schema::NotificationShowParams {
                        title: "build failed".into(),
                        body: Some("api workspace".into()),
                        position: Some(crate::config::ToastZynkPosition::TopLeft),
                        sound: api::schema::NotificationShowSound::Request,
                    },
                ),
            },
            respond_to,
            caller: api::ApiCaller::default(),
            response_write_complete: None,
        });

        assert!(changed);
        let response = response_rx
            .recv_timeout(Duration::from_millis(100))
            .unwrap();
        let parsed: api::schema::SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(
            parsed.result,
            api::schema::ResponseResult::NotificationShow {
                shown: true,
                reason: api::schema::NotificationShowReason::Shown,
            }
        );
        let first = read_server_message(
            client_control_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("api notification message"),
        );
        let second = read_server_message(
            client_control_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("api sound message"),
        );

        match first {
            ServerMessage::Notify {
                kind,
                message,
                body,
            } => {
                assert_eq!(kind, protocol::NotifyKind::SystemToast);
                assert_eq!(message, "build failed");
                assert_eq!(body.as_deref(), Some("api workspace"));
            }
            other => panic!("expected api notification, got {other:?}"),
        }
        match second {
            ServerMessage::Notify {
                kind,
                message,
                body,
            } => {
                assert_eq!(kind, protocol::NotifyKind::Sound);
                assert_eq!(message, "agent attention");
                assert!(body.is_none());
            }
            other => panic!("expected api sound, got {other:?}"),
        }
    }

    #[test]
    fn notification_show_api_preserves_colon_in_forwarded_title() {
        let mut server = test_headless_server();
        let (client_tx, client_control_rx, _client_rx) = test_client_writer();

        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(client_tx),
            ),
        );
        server.foreground_client_id = Some(1);
        server.app.state.toast_config.delivery = crate::config::ToastDelivery::System;

        let (respond_to, response_rx) = std::sync::mpsc::channel();
        let changed = server.handle_api_request_with_shutdown_check(api::ApiRequestMessage {
            mach_admission: None,
            request: api::schema::Request {
                id: "notify".into(),
                method: api::schema::Method::NotificationShow(
                    api::schema::NotificationShowParams {
                        title: "build: failed".into(),
                        body: Some("api workspace".into()),
                        position: None,
                        sound: api::schema::NotificationShowSound::None,
                    },
                ),
            },
            respond_to,
            caller: api::ApiCaller::default(),
            response_write_complete: None,
        });

        assert!(changed);
        let response = response_rx
            .recv_timeout(Duration::from_millis(100))
            .unwrap();
        let parsed: api::schema::SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(
            parsed.result,
            api::schema::ResponseResult::NotificationShow {
                shown: true,
                reason: api::schema::NotificationShowReason::Shown,
            }
        );
        match read_server_message(
            client_control_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("api notification message"),
        ) {
            ServerMessage::Notify {
                kind,
                message,
                body,
            } => {
                assert_eq!(kind, protocol::NotifyKind::SystemToast);
                assert_eq!(message, "build: failed");
                assert_eq!(body.as_deref(), Some("api workspace"));
            }
            other => panic!("expected api notification, got {other:?}"),
        }
    }

    #[test]
    fn notification_show_api_validates_empty_title_before_disabled_delivery() {
        let mut server = test_headless_server();
        server.app.state.toast_config.delivery = crate::config::ToastDelivery::Off;

        let (respond_to, response_rx) = std::sync::mpsc::channel();
        let changed = server.handle_api_request_with_shutdown_check(api::ApiRequestMessage {
            mach_admission: None,
            request: api::schema::Request {
                id: "notify".into(),
                method: api::schema::Method::NotificationShow(
                    api::schema::NotificationShowParams {
                        title: "\n\t".into(),
                        body: None,
                        position: None,
                        sound: api::schema::NotificationShowSound::None,
                    },
                ),
            },
            respond_to,
            caller: api::ApiCaller::default(),
            response_write_complete: None,
        });

        assert!(changed);
        let response = response_rx
            .recv_timeout(Duration::from_millis(100))
            .unwrap();
        let parsed: api::schema::ErrorResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(parsed.error.code, "invalid_params");
        assert_eq!(parsed.error.message, "notification title is empty");
    }

    #[test]
    fn notification_show_api_reports_no_foreground_client() {
        let mut server = test_headless_server();
        server.foreground_client_id = None;
        server.app.state.toast_config.delivery = crate::config::ToastDelivery::System;

        let (respond_to, response_rx) = std::sync::mpsc::channel();
        let changed = server.handle_api_request_with_shutdown_check(api::ApiRequestMessage {
            mach_admission: None,
            request: api::schema::Request {
                id: "notify".into(),
                method: api::schema::Method::NotificationShow(
                    api::schema::NotificationShowParams {
                        title: "build failed".into(),
                        body: None,
                        position: None,
                        sound: api::schema::NotificationShowSound::Request,
                    },
                ),
            },
            respond_to,
            caller: api::ApiCaller::default(),
            response_write_complete: None,
        });

        assert!(changed);
        let response = response_rx
            .recv_timeout(Duration::from_millis(100))
            .unwrap();
        let parsed: api::schema::SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(
            parsed.result,
            api::schema::ResponseResult::NotificationShow {
                shown: false,
                reason: api::schema::NotificationShowReason::NoForegroundClient,
            }
        );
    }

    #[test]
    fn notification_show_api_zynk_toast_expires_headless() {
        let mut server = test_headless_server();
        server.app.state.toast_config.delivery = crate::config::ToastDelivery::Zynk;

        let (respond_to, response_rx) = std::sync::mpsc::channel();
        assert!(
            server.handle_api_request_with_shutdown_check(api::ApiRequestMessage {
                mach_admission: None,
                request: api::schema::Request {
                    id: "notify".into(),
                    method: api::schema::Method::NotificationShow(
                        api::schema::NotificationShowParams {
                            title: "build failed".into(),
                            body: None,
                            position: None,
                            sound: api::schema::NotificationShowSound::None,
                        },
                    ),
                },
                respond_to,
                caller: api::ApiCaller::default(),
                response_write_complete: None,
            })
        );

        let response = response_rx
            .recv_timeout(Duration::from_millis(100))
            .unwrap();
        let parsed: api::schema::SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(
            parsed.result,
            api::schema::ResponseResult::NotificationShow {
                shown: true,
                reason: api::schema::NotificationShowReason::Shown,
            }
        );
        let deadline = server.app.toast_deadline.expect("api toast deadline");
        assert!(server.handle_scheduled_tasks_headless(deadline, false));
        assert!(server.app.state.toast.is_none());
        assert!(server.app.toast_deadline.is_none());
    }

    #[test]
    fn notification_show_api_forwards_sound_for_zynk_delivery() {
        let mut server = test_headless_server();
        let (client_tx, client_control_rx, _client_rx) = test_client_writer();

        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(client_tx),
            ),
        );
        server.foreground_client_id = Some(1);
        server.app.state.toast_config.delivery = crate::config::ToastDelivery::Zynk;

        let (respond_to, response_rx) = std::sync::mpsc::channel();
        assert!(
            server.handle_api_request_with_shutdown_check(api::ApiRequestMessage {
                mach_admission: None,
                request: api::schema::Request {
                    id: "notify".into(),
                    method: api::schema::Method::NotificationShow(
                        api::schema::NotificationShowParams {
                            title: "build failed".into(),
                            body: None,
                            position: None,
                            sound: api::schema::NotificationShowSound::Done,
                        },
                    ),
                },
                respond_to,
                caller: api::ApiCaller::default(),
                response_write_complete: None,
            })
        );

        let response = response_rx
            .recv_timeout(Duration::from_millis(100))
            .unwrap();
        let parsed: api::schema::SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(
            parsed.result,
            api::schema::ResponseResult::NotificationShow {
                shown: true,
                reason: api::schema::NotificationShowReason::Shown,
            }
        );
        match read_server_message(
            client_control_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("api sound message"),
        ) {
            ServerMessage::Notify {
                kind,
                message,
                body,
            } => {
                assert_eq!(kind, protocol::NotifyKind::Sound);
                assert_eq!(message, "agent done");
                assert!(body.is_none());
            }
            other => panic!("expected api sound, got {other:?}"),
        }
    }

    #[test]
    fn delayed_agent_notification_forwards_after_deadline() {
        let mut server = test_headless_server();
        let background = crate::workspace::Workspace::test_new("background");
        let pane_id = background.tabs[0].root_pane;
        let foreground = crate::workspace::Workspace::test_new("foreground");
        server.app.state.workspaces = vec![background, foreground];
        server.app.state.ensure_test_terminals();
        server.app.state.active = Some(1);
        server.app.state.selected = 1;
        server.app.state.mode = crate::app::Mode::Terminal;
        server.app.state.toast_config.delivery = crate::config::ToastDelivery::System;
        server.app.state.toast_config.delay_seconds = 1;

        let (client_tx, client_control_rx, _client_rx) = test_client_writer();
        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(client_tx),
            ),
        );
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();

        let changed = server.handle_internal_event_with_forwarding(AppEvent::StateChanged {
            pane_id,
            agent: Some(crate::detect::Agent::Pi),
            state: crate::detect::AgentState::Blocked,
            visible_blocker: false,
            visible_working: false,
            process_exited: false,
            observed_at: Instant::now(),
        });

        assert!(changed);
        assert!(server.app.state.toast.is_none());
        assert!(
            client_control_rx
                .recv_timeout(Duration::from_millis(50))
                .is_err(),
            "delayed transition should not notify immediately"
        );

        let deadline = server
            .app
            .state
            .next_pending_agent_notification_deadline()
            .expect("pending notification deadline");
        assert!(server.handle_scheduled_tasks_headless(deadline, false));

        let first = read_server_message(
            client_control_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("delayed sound message"),
        );
        let second = read_server_message(
            client_control_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("delayed toast message"),
        );

        assert!(matches!(
            first,
            ServerMessage::Notify {
                kind: protocol::NotifyKind::Sound,
                ..
            }
        ));
        match second {
            ServerMessage::Notify {
                kind,
                message,
                body,
            } => {
                assert_eq!(kind, protocol::NotifyKind::SystemToast);
                assert_eq!(message, "pi needs attention");
                assert_eq!(body.as_deref(), Some("background · 1"));
            }
            other => panic!("expected delayed system toast, got {other:?}"),
        }
        assert!(server.app.state.pending_agent_notifications.is_empty());
    }

    #[test]
    fn delayed_active_tab_unfocused_agent_notification_forwards_after_deadline() {
        let mut server = test_headless_server();
        let workspace = crate::workspace::Workspace::test_new("active");
        let pane_id = workspace.tabs[0].root_pane;
        server.app.state.workspaces = vec![workspace];
        server.app.state.ensure_test_terminals();
        server.app.state.active = Some(0);
        server.app.state.selected = 0;
        server.app.state.mode = crate::app::Mode::Terminal;
        server.app.state.toast_config.delivery = crate::config::ToastDelivery::System;
        server.app.state.toast_config.delay_seconds = 1;

        let (client_tx, client_control_rx, _client_rx) = test_client_writer();
        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                Some(false),
                1,
                RenderEncoding::SemanticFrame,
                Some(client_tx),
            ),
        );
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();

        assert!(
            server.handle_internal_event_with_forwarding(AppEvent::StateChanged {
                pane_id,
                agent: Some(crate::detect::Agent::Pi),
                state: crate::detect::AgentState::Blocked,
                visible_blocker: false,
                visible_working: false,
                process_exited: false,
                observed_at: Instant::now(),
            })
        );
        assert!(server.app.state.toast.is_none());
        assert!(
            client_control_rx
                .recv_timeout(Duration::from_millis(50))
                .is_err(),
            "delayed transition should not notify immediately"
        );

        let deadline = server
            .app
            .state
            .next_pending_agent_notification_deadline()
            .expect("pending notification deadline");
        assert!(server.handle_scheduled_tasks_headless(deadline, false));

        let first = read_server_message(
            client_control_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("delayed sound message"),
        );
        let second = read_server_message(
            client_control_rx
                .recv_timeout(Duration::from_millis(100))
                .expect("delayed toast message"),
        );

        assert!(matches!(
            first,
            ServerMessage::Notify {
                kind: protocol::NotifyKind::Sound,
                ..
            }
        ));
        match second {
            ServerMessage::Notify {
                kind,
                message,
                body,
            } => {
                assert_eq!(kind, protocol::NotifyKind::SystemToast);
                assert_eq!(message, "pi needs attention");
                assert_eq!(body.as_deref(), Some("active · 1"));
            }
            other => panic!("expected delayed system toast, got {other:?}"),
        }
    }

    #[test]
    fn a2_completion_forwarding_ignores_startup_but_keeps_real_completion() {
        let mut server = test_headless_server();
        server.app.state.workspaces = vec![
            crate::workspace::Workspace::test_new("foreground"),
            crate::workspace::Workspace::test_new("background"),
        ];
        server.app.state.ensure_test_terminals();
        server.app.state.active = Some(0);
        server.app.state.selected = 0;
        server.app.state.mode = crate::app::Mode::Terminal;
        server.app.state.sound.enabled = true;
        server.app.state.toast_config.delivery = crate::config::ToastDelivery::Terminal;
        server.app.state.toast_config.delay_seconds = 0;
        let pane = server.app.state.workspaces[1].tabs[0].root_pane;
        let (writer, receiver, _frames) = test_client_writer();
        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(writer),
            ),
        );
        server.foreground_client_id = Some(1);
        for (states, completed) in [
            (
                vec![
                    crate::detect::AgentState::Unknown,
                    crate::detect::AgentState::Idle,
                ],
                false,
            ),
            (
                vec![
                    crate::detect::AgentState::Blocked,
                    crate::detect::AgentState::Idle,
                ],
                false,
            ),
            (
                vec![
                    crate::detect::AgentState::Working,
                    crate::detect::AgentState::Idle,
                ],
                true,
            ),
        ] {
            let mut forwarded = Vec::new();
            for state in states {
                server.handle_internal_event_with_forwarding(AppEvent::StateChanged {
                    pane_id: pane,
                    agent: Some(crate::detect::Agent::Pi),
                    state,
                    visible_blocker: state == crate::detect::AgentState::Blocked,
                    visible_working: state == crate::detect::AgentState::Working,
                    process_exited: false,
                    observed_at: Instant::now(),
                });
                forwarded.extend(receiver.try_iter().map(read_server_message));
            }
            let done = forwarded.iter().filter(|message| matches!(message,
                ServerMessage::Notify { kind: protocol::NotifyKind::Sound, message, .. } if message == "agent done"
            )).count();
            let finished = forwarded.iter().filter(|message| matches!(message,
                ServerMessage::Notify { kind: protocol::NotifyKind::Toast, message, .. } if message.starts_with("pi finished")
            )).count();
            assert_eq!(done, usize::from(completed), "{forwarded:?}");
            assert_eq!(finished, usize::from(completed), "{forwarded:?}");
        }
    }

    #[test]
    fn stale_api_agent_report_does_not_forward_done_sound() {
        let mut server = test_headless_server();
        let background = crate::workspace::Workspace::test_new("background");
        let pane_id = background.tabs[0].root_pane;
        let public_pane_id = format!("{}:p1", background.id);
        let foreground = crate::workspace::Workspace::test_new("foreground");
        server.app.state.workspaces = vec![background, foreground];
        server.app.state.ensure_test_terminals();
        let terminal_id = server.app.state.workspaces[0]
            .pane_state(pane_id)
            .unwrap()
            .attached_terminal_id
            .clone();
        server
            .app
            .state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_hook_authority(
                "zynk:pi".into(),
                "pi".into(),
                crate::detect::AgentState::Working,
                None,
                Some(20),
            );
        server.app.state.active = Some(1);
        server.app.state.selected = 1;
        server.app.state.mode = crate::app::Mode::Terminal;

        let (client_tx, client_control_rx, _client_rx) = test_client_writer();
        server.clients.insert(
            1,
            ClientConnection::new(
                (80, 24),
                crate::kitty_graphics::HostCellSize::default(),
                crate::terminal_theme::TerminalTheme::default(),
                None,
                1,
                RenderEncoding::SemanticFrame,
                Some(client_tx),
            ),
        );
        server.foreground_client_id = Some(1);
        server.sync_foreground_client_state();

        let (respond_to, response_rx) = std::sync::mpsc::channel();
        let changed = server.handle_api_request_with_shutdown_check(api::ApiRequestMessage {
            mach_admission: None,
            request: api::schema::Request {
                id: "stale".into(),
                method: api::schema::Method::PaneReportAgent(api::schema::PaneReportAgentParams {
                    pane_id: public_pane_id,
                    source: "zynk:pi".into(),
                    agent: "pi".into(),
                    state: api::schema::PaneAgentState::Idle,
                    message: None,

                    seq: Some(19),
                    agent_session_id: None,
                    agent_session_path: None,
                }),
            },
            respond_to,
            caller: api::ApiCaller::default(),
            response_write_complete: None,
        });

        assert!(changed);
        assert!(response_rx.recv_timeout(Duration::from_millis(100)).is_ok());
        assert_eq!(
            server.app.state.terminals.get(&terminal_id).unwrap().state,
            crate::detect::AgentState::Working
        );
        assert!(
            client_control_rx
                .recv_timeout(Duration::from_millis(50))
                .is_err(),
            "stale idle report must not forward a done sound"
        );
    }

    /// Verify that no direct calls to `self.app.handle_internal_event`
    /// exist outside of `handle_internal_event_with_forwarding` in this
    /// module. This ensures the forwarding bypass cannot be reintroduced.
    ///
    /// The search pattern looks for `handle_internal_event` calls that
    /// are NOT inside the `handle_internal_event_with_forwarding` method.
    #[test]
    fn no_handle_internal_event_bypass_in_module() {
        let source = include_str!("headless.rs");

        // Find all lines containing handle_internal_event
        let mut bypass_lines: Vec<String> = Vec::new();
        let mut inside_forwarding_method = false;
        let mut forwarding_method_brace_depth = 0u32;

        for (i, line) in source.lines().enumerate() {
            let line_num = i + 1;

            // Track when we're inside handle_internal_event_with_forwarding
            if line.contains("fn handle_internal_event_with_forwarding") {
                inside_forwarding_method = true;
                forwarding_method_brace_depth = 0;
            }

            if inside_forwarding_method {
                // Count braces to track when we exit the method
                for ch in line.chars() {
                    match ch {
                        '{' => forwarding_method_brace_depth += 1,
                        '}' => {
                            forwarding_method_brace_depth =
                                forwarding_method_brace_depth.saturating_sub(1);
                            if forwarding_method_brace_depth == 0 {
                                inside_forwarding_method = false;
                            }
                        }
                        _ => {}
                    }
                }
            } else if line.contains("self.app.handle_internal_event(")
                && !line.trim().starts_with("///")
                && !line.contains("contains(")
            {
                // Direct call to handle_internal_event outside the forwarding method
                bypass_lines.push(format!("line {}: {}", line_num, line.trim()));
            }
        }

        assert!(
            bypass_lines.is_empty(),
            "Found direct calls to self.app.handle_internal_event outside \
             handle_internal_event_with_forwarding (bypass risk):\n  {}",
            bypass_lines.join("\n  ")
        );
    }

    #[test]
    fn m829_handoff_write_wait_handles_absent_complete_and_disconnected() {
        wait_for_live_handoff_response_write(None);
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(()).unwrap();
        wait_for_live_handoff_response_write(Some(rx));
        drop(tx);
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        drop(tx);
        wait_for_live_handoff_response_write(Some(rx));

        let (tx, rx) = std::sync::mpsc::channel();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (finished_tx, finished_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            entered_tx.send(()).unwrap();
            wait_for_live_handoff_response_write(Some(rx));
            finished_tx.send(()).unwrap();
        });
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(
            finished_rx.recv_timeout(Duration::from_millis(100)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout),
            "pending write must not immediately finish the wait"
        );
        tx.send(()).unwrap();
        finished_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn m829_handoff_write_timeout_keeps_the_six_second_bound() {
        assert_eq!(LIVE_HANDOFF_RESPONSE_WRITE_TIMEOUT, Duration::from_secs(6));
        let (_tx, rx) = std::sync::mpsc::channel::<()>();
        let started = Instant::now();
        wait_for_live_handoff_response_write(Some(rx));
        assert!(started.elapsed() >= Duration::from_secs(6));
    }

    #[test]
    fn m829_finished_handoff_sets_all_exit_flags() {
        let mut server = test_headless_server();
        server.shutting_down = false;
        server.app.state.should_quit = false;
        server.app.no_session = false;
        server.finish_live_handoff_shutdown();
        assert_eq!(
            (
                server.shutting_down,
                server.app.state.should_quit,
                server.app.no_session
            ),
            (true, true, true)
        );
    }
}
