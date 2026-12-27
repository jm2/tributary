//! Shared GStreamer test support: the playbin test lock, failure
//! diagnostics, and process-isolated protected playback.
//!
//! Native GStreamer plugins and GLib's default main context are process-global.
//! Running the protected-playback proof in a dedicated, bounded test process
//! prevents parallel unit tests from contending for that state and contains a
//! broken plugin that hangs during discovery, preroll, or teardown.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{OriginalUri, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use axum::response::Response;
use axum::routing::any;
use axum::Router;
use gst::prelude::*;
use gstreamer as gst;
use gtk::glib;
use url::Url;

use super::{
    is_protected_loopback_ticket_uri, Player, PlayerEvent, PlayerEventGeneration, PlayerState,
    PROTECTED_LOOPBACK_TIMEOUT_SECONDS,
};
use crate::architecture::ResolvedHttpRequest;

/// Serialize an in-process test that runs a `playbin`/`playbin3` pipeline
/// or a real [`Player`] against every other such test (jm2/tributary#427).
///
/// Windows CI stalled `playbin3` in READY→PLAYING (with `playsink` stuck in
/// READY→PAUSED, before decodebin3 exposed a stream) only when the whole bin
/// suite ran, never when the equalizer module ran alone. That points at a
/// playbin3/decodebin3 race between concurrent pipelines in one process, so
/// these tests take turns instead of running in parallel. Tests that only
/// construct elements, or run pipelines without playbin, stay parallel.
///
/// Hold the guard for the whole test body: `let _playbin = playbin_test_lock();`.
///
/// - **Not re-entrant.** This is a plain [`std::sync::Mutex`]; taking it twice
///   on one thread deadlocks. Only `#[test]` bodies (and the protected-stream
///   child's entry point, which is its process's only test) take it; helpers
///   they call never do.
/// - **Poisoning is ignored.** The mutex guards no data, so a test that panics
///   while holding it leaves nothing inconsistent. Recovering the guard keeps
///   one failed playbin test from failing every later one with `PoisonError`.
pub fn playbin_test_lock() -> MutexGuard<'static, ()> {
    static PLAYBIN_TEST_LOCK: Mutex<()> = Mutex::new(());
    PLAYBIN_TEST_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Environment variable naming the directory GStreamer writes `.dot`
/// pipeline graphs to. Unset, [`dump_pipeline_graph`] writes nothing.
const DOT_DIR_ENV: &str = "GST_DEBUG_DUMP_DOT_DIR";

/// Write `bin`'s graph to `$GST_DEBUG_DUMP_DOT_DIR/<name>.dot` for a failing
/// test, and describe the outcome for its panic message.
///
/// `name` must be a bare file stem. The macOS CI job and the flaky-test probe
/// workflow set the variable and upload the directory when tests fail;
/// locally, set it to capture a graph.
pub fn dump_pipeline_graph(bin: &gst::Bin, name: &str) -> String {
    let Some(dir) = std::env::var_os(DOT_DIR_ENV).filter(|dir| !dir.is_empty()) else {
        return format!("not written ({DOT_DIR_ENV} is unset)");
    };
    let path = Path::new(&dir).join(format!("{name}.dot"));
    // GStreamer reads the directory once, at init, and silently skips the
    // dump if it cannot create the file; report what actually happened.
    let _ = std::fs::remove_file(&path);
    bin.debug_to_dot_file(gst::DebugGraphDetails::ALL, name);
    if path.is_file() {
        format!("written to {}", path.display())
    } else {
        format!("GStreamer did not write {}", path.display())
    }
}

/// `bin`'s own state, then each descendant still changing state, as
/// `name (factory): CURRENT -> PENDING`. Bounded so a large graph cannot
/// swamp the panic message; the `.dot` dump has the rest.
pub fn describe_pipeline_states(bin: &gst::Bin) -> String {
    const LIMIT: usize = 24;
    let describe = |element: &gst::Element| {
        let (result, current, pending) = element.state(gst::ClockTime::ZERO);
        let factory = element
            .factory()
            .map_or_else(|| "?".to_owned(), |factory| factory.name().to_string());
        let result = match result {
            Ok(success) => format!("{success:?}"),
            Err(_) => "Failure".to_owned(),
        };
        format!(
            "{} ({factory}): {current:?} -> {pending:?} [{result}]",
            element.name()
        )
    };

    let mut summary = describe(bin.upcast_ref::<gst::Element>());
    let mut unsettled = 0_usize;
    for element in bin.iterate_recurse().into_iter().filter_map(Result::ok) {
        let (_, _, pending) = element.state(gst::ClockTime::ZERO);
        if pending == gst::State::VoidPending {
            continue;
        }
        unsettled += 1;
        if unsettled <= LIMIT {
            let _ = write!(summary, "; {}", describe(&element));
        }
    }
    match unsettled {
        0 => summary.push_str("; no descendant is changing state"),
        count if count > LIMIT => {
            let _ = write!(summary, "; and {} more changing state", count - LIMIT);
        }
        _ => {}
    }
    summary
}

const CHILD_MARKER: &str = "TRIBUTARY_PROTECTED_GSTREAMER_CHILD";
const CHILD_MARKER_VALUE: &str = "tributary-protected-gstreamer-child-v1";
const CHILD_SENTINEL: &str = "TRIBUTARY_PROTECTED_GSTREAMER_SENTINEL";
const CHILD_DEADLINE: Duration = Duration::from_secs(90);
const CASE_DEADLINE: Duration = Duration::from_secs(20);
const AUDIO_BYTES: &[u8] = include_bytes!("../../tests/fixtures/audio/silence.flac");

/// One backend-shaped protected request and its expected upstream boundary.
///
/// Deliberately not `Debug`: query and containment values can be credentials.
pub struct ProtectedStreamCase {
    request: ResolvedHttpRequest,
    expected: ExpectedRequest,
}

impl ProtectedStreamCase {
    /// `label` names the backend (e.g. `"DAAP"`) in failure messages; it must
    /// not carry request material.
    pub fn new(
        label: &'static str,
        request: ResolvedHttpRequest,
        expected_path: impl Into<String>,
    ) -> Self {
        Self {
            request,
            expected: ExpectedRequest {
                label,
                path: expected_path.into(),
                query_pairs: Vec::new(),
                required_headers: Vec::new(),
                forbidden_headers: Vec::new(),
                private_values: Vec::new(),
            },
        }
    }

    pub fn with_query_pair(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.expected.query_pairs.push((name.into(), value.into()));
        self
    }

    pub fn with_required_header(mut self, name: HeaderName, value: HeaderValue) -> Self {
        self.expected.required_headers.push((name, value));
        self
    }

    pub fn with_forbidden_header(mut self, name: HeaderName) -> Self {
        self.expected.forbidden_headers.push(name);
        self
    }

    pub fn with_private_value(mut self, value: impl Into<String>) -> Self {
        self.expected.private_values.push(value.into());
        self
    }
}

/// Run exactly two production protected-player cases in one bounded child.
///
/// The builder executes only in the child, after its loopback fixture has an
/// origin. A success sentinel prevents a misspelled `--exact` filter from
/// turning a zero-test child into a false positive.
pub fn assert_protected_stream_cases_play_to_eos<F>(exact_test_name: &str, build_cases: F)
where
    F: FnOnce(&Url) -> Vec<ProtectedStreamCase>,
{
    if std::env::var(CHILD_MARKER).as_deref() == Ok(CHILD_MARKER_VALUE) {
        // The child is its process's only test, so this never waits; it keeps
        // every real `Player` under the lock. The parent runs no pipeline.
        let _playbin = playbin_test_lock();
        run_child(build_cases);
        let sentinel = std::env::var_os(CHILD_SENTINEL).expect("child sentinel path");
        std::fs::write(sentinel, b"protected-gstreamer-ok").expect("write child sentinel");
        return;
    }

    let sentinel = std::env::temp_dir().join(format!(
        "tributary-protected-gstreamer-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let _sentinel_guard = RemoveFileOnDrop(sentinel.clone());
    let (_user_state_sandbox, child_user_state) = child_user_state_sandbox();
    let mut child = Command::new(std::env::current_exe().expect("current test executable"));
    child
        .args([
            "--exact",
            exact_test_name,
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_MARKER, CHILD_MARKER_VALUE)
        .env(CHILD_SENTINEL, &sentinel)
        .envs(child_user_state.iter().map(|(key, value)| (*key, value)))
        .env("NO_PROXY", "127.0.0.1,localhost,::1")
        .env("no_proxy", "127.0.0.1,localhost,::1")
        .env_remove("HTTP_PROXY")
        .env_remove("http_proxy")
        .env_remove("HTTPS_PROXY")
        .env_remove("https_proxy")
        .env_remove("ALL_PROXY")
        .env_remove("all_proxy")
        // Keep plugin discovery inside the deadline-owned child instead of
        // leaving a hung gst-plugin-scanner grandchild behind after kill().
        .env("GST_REGISTRY_FORK", "no")
        .env("RUST_TEST_THREADS", "1")
        // Capture the child's output so a failure report carries the child's
        // own panic message instead of leaving it interleaved with parallel
        // tests' output elsewhere in the log.
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = child
        .spawn()
        .expect("spawn isolated protected GStreamer test");
    let stdout = drain_pipe(child.stdout.take());
    let stderr = drain_pipe(child.stderr.take());
    let deadline = Instant::now() + CHILD_DEADLINE;
    let status = loop {
        match child.try_wait().expect("poll protected GStreamer child") {
            Some(status) => break Some(status),
            None if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            None => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let stdout = collect_pipe(&stdout);
    let stderr = collect_pipe(&stderr);

    let sentinel_ok =
        std::fs::read(&sentinel).is_ok_and(|contents| contents == b"protected-gstreamer-ok");
    let verdict = match status {
        None => format!(
            "isolated protected GStreamer test exceeded its {}s process deadline",
            CHILD_DEADLINE.as_secs()
        ),
        Some(status) if status.success() && sentinel_ok => {
            // libtest captures these and shows them only with --nocapture.
            print!("{stdout}");
            eprint!("{stderr}");
            return;
        }
        Some(status) => format!(
            "isolated protected GStreamer test failed ({status}, success sentinel {})",
            if sentinel_ok { "written" } else { "missing" }
        ),
    };
    panic!(
        "{verdict}\n\
         ---- child stdout ----\n{stdout}\n\
         ---- child stderr ----\n{stderr}\n\
         ---- end of child output ----"
    );
}

/// Read a child pipe to its end on a helper thread, so a chatty child can
/// never block on a full pipe while the parent waits for it to exit.
fn drain_pipe(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<Vec<u8>> {
    let (sender, receiver) = mpsc::channel();
    if let Some(mut pipe) = pipe {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            let _ = sender.send(bytes);
        });
    }
    receiver
}

/// The output [`drain_pipe`] read, keeping only the tail of a huge stream
/// (e.g. under `GST_DEBUG`). The bounded wait covers a grandchild that
/// inherited the pipe and outlived the child.
fn collect_pipe(receiver: &mpsc::Receiver<Vec<u8>>) -> String {
    const TAIL_BYTES: usize = 64 * 1024;
    let Ok(bytes) = receiver.recv_timeout(Duration::from_secs(5)) else {
        return "<not collected: the pipe stayed open after the child exited>".to_owned();
    };
    if bytes.len() <= TAIL_BYTES {
        return String::from_utf8_lossy(&bytes).into_owned();
    }
    let omitted = bytes.len() - TAIL_BYTES;
    format!(
        "<first {omitted} bytes omitted>\n{}",
        String::from_utf8_lossy(&bytes[omitted..])
    )
}

struct RemoveFileOnDrop(std::path::PathBuf);

impl Drop for RemoveFileOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Build the private user-state tree the protected-stream child must see.
///
/// The child re-runs the production [`Player`], whose constructor resolves
/// `crate::paths::data_dir()`. Without this redirect the child reads the
/// *real* invoking user's state (`<data_dir>/tributary/...`), so a file
/// another run left behind changes the child's pipeline. Concretely, a stray
/// `enabled = true` `equalizer.cfg` arms the equalizer install seam inside
/// this child's playback-to-EOS pipeline and can error the stream before EOS.
/// The child contract is playback with in-memory defaults; on-disk persistence
/// is the config modules' tested concern, not this harness's.
///
/// [`crate::paths::TEST_USER_STATE_DIR_ENV`] is the cross-platform mechanism:
/// production resolves it ahead of the platform lookup, so it isolates the
/// child even on Windows, where `dirs` resolves through
/// `SHGetKnownFolderPath` and ignores `HOME`/`XDG_*`. The `HOME` and XDG
/// variables remain as defense in depth for libraries that read them
/// directly. Returns the sandbox root and the `(variable, value)` pairs to
/// apply. The caller keeps the [`tempfile::TempDir`] alive for the child's
/// lifetime; its `Drop` removes the tree, including anything the child wrote.
fn child_user_state_sandbox() -> (tempfile::TempDir, Vec<(&'static str, std::path::PathBuf)>) {
    let root = tempfile::tempdir().expect("protected-stream sandbox root");
    let pairs = [
        // The redirect production persistence actually honors, on every
        // supported platform.
        (
            crate::paths::TEST_USER_STATE_DIR_ENV,
            root.path().join("data"),
        ),
        // Defense in depth for libraries that read the platform variables
        // directly. HOME covers the macOS fallback, where `dirs` ignores XDG.
        ("HOME", root.path().join("home")),
        ("XDG_DATA_HOME", root.path().join("data")),
        ("XDG_CONFIG_HOME", root.path().join("config")),
        ("XDG_CACHE_HOME", root.path().join("cache")),
        ("XDG_STATE_HOME", root.path().join("state")),
    ];
    for (_, path) in &pairs {
        std::fs::create_dir_all(path).expect("create child sandbox directory");
    }
    (root, pairs.to_vec())
}

struct ExpectedRequest {
    label: &'static str,
    path: String,
    query_pairs: Vec<(String, String)>,
    required_headers: Vec<(HeaderName, HeaderValue)>,
    forbidden_headers: Vec<HeaderName>,
    private_values: Vec<String>,
}

#[derive(Clone, Copy, Default)]
struct RequestObservation {
    get_count: usize,
    head_count: usize,
    invalid_count: usize,
}

#[derive(Clone, Copy, Default)]
struct SourceObservation {
    policy_complete: bool,
}

impl SourceObservation {
    fn policy_is_complete(self) -> bool {
        self.policy_complete
    }
}

#[derive(Clone)]
struct FixtureState {
    expected: Arc<Vec<ExpectedRequest>>,
    observed: Arc<Mutex<Vec<RequestObservation>>>,
    unexpected_request: Arc<Mutex<bool>>,
}

struct FixtureServer {
    address: std::net::SocketAddr,
    abort_handle: tokio::task::AbortHandle,
}

impl Drop for FixtureServer {
    fn drop(&mut self) {
        self.abort_handle.abort();
    }
}

fn run_child<F>(build_cases: F)
where
    F: FnOnce(&Url) -> Vec<ProtectedStreamCase>,
{
    assert!(
        !AUDIO_BYTES.is_empty(),
        "protected playback fixture is empty"
    );

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("protected playback runtime");
    let listener = runtime.block_on(async {
        tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind protected playback fixture")
    });
    let address = listener
        .local_addr()
        .expect("protected playback fixture address");
    let origin = Url::parse(&format!("http://{address}/")).expect("fixture origin");
    let cases = build_cases(&origin);
    assert_eq!(
        cases.len(),
        2,
        "protected playback proof requires DAAP and Subsonic cases"
    );

    let (requests, expected): (Vec<_>, Vec<_>) = cases
        .into_iter()
        .map(|case| (case.request, case.expected))
        .unzip();
    assert_eq!(
        expected
            .iter()
            .map(|item| item.path.as_str())
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        expected.len(),
        "protected playback fixture paths must be unique"
    );

    let observed = Arc::new(Mutex::new(vec![
        RequestObservation::default();
        expected.len()
    ]));
    let unexpected_request = Arc::new(Mutex::new(false));
    let fixture_state = FixtureState {
        expected: Arc::new(expected),
        observed: Arc::clone(&observed),
        unexpected_request: Arc::clone(&unexpected_request),
    };
    let app = Router::new()
        .fallback(any(serve_audio_fixture))
        .with_state(fixture_state.clone());
    let server_task = runtime.spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve protected playback fixture");
    });
    let fixture = FixtureServer {
        address,
        abort_handle: server_task.abort_handle(),
    };
    assert!(fixture.address.ip().is_loopback());

    let context = glib::MainContext::default();
    let _context_guard = context
        .acquire()
        .expect("acquire isolated GLib default context");
    let (player, events) = Player::new(runtime.handle().clone()).expect("production player");
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .property("signal-handoffs", true)
        .build()
        .expect("GStreamer fakesink");
    let decoded_buffers = Arc::new(AtomicUsize::new(0));
    let decoded_buffers_callback = Arc::clone(&decoded_buffers);
    sink.connect("handoff", false, move |_| {
        decoded_buffers_callback.fetch_add(1, Ordering::SeqCst);
        None
    });
    player.playbin.set_property("audio-sink", &sink);

    let source_observations = Arc::new(Mutex::new(Vec::<SourceObservation>::new()));
    let source_observations_callback = Arc::clone(&source_observations);
    player.playbin.connect("source-setup", true, move |args| {
        let source = args
            .get(1)
            .and_then(|value| value.get::<gst::Element>().ok())?;
        let soup_http_source = source
            .factory()
            .is_some_and(|factory| factory.name() == "souphttpsrc");
        let policy_complete = soup_http_source
            && string_property(&source, "location")
                .as_deref()
                .is_some_and(is_protected_loopback_ticket_uri)
            && string_property(&source, "proxy").is_some_and(|proxy| proxy.starts_with("direct:"))
            && i32_property(&source, "retries") == Some(0)
            && u32_property(&source, "timeout") == Some(PROTECTED_LOOPBACK_TIMEOUT_SECONDS);
        let observation = SourceObservation { policy_complete };
        source_observations_callback
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(observation);
        None
    });

    for (index, request) in requests.into_iter().enumerate() {
        let label = fixture_state.expected[index].label;
        let generation = PlayerEventGeneration::from_raw(
            u64::try_from(index + 1).expect("case generation fits u64"),
        );
        player.set_event_generation(generation);
        let source_count_before = source_observations
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .len();
        let decoded_buffers_before = decoded_buffers.load(Ordering::SeqCst);

        let load_started = Instant::now();
        player.load_resolved(request);
        let ticket = player.playbin.property::<String>("uri");
        assert!(
            is_protected_loopback_ticket_uri(&ticket),
            "{label}: player did not receive an opaque protected loopback ticket"
        );
        assert!(
            fixture_state.expected[index]
                .private_values
                .iter()
                .all(|value| !value.is_empty() && !ticket.contains(value)),
            "{label}: private request material escaped into the GStreamer-facing ticket"
        );

        let progress = wait_for_generation_eos(&context, &events, generation);
        if !progress.ended {
            let request_observation =
                observed.lock().unwrap_or_else(|poison| poison.into_inner())[index];
            panic!(
                "{}",
                stalled_case_report(
                    label,
                    generation,
                    load_started.elapsed(),
                    &progress,
                    decoded_buffers.load(Ordering::SeqCst) - decoded_buffers_before,
                    request_observation,
                    &player.playbin,
                )
            );
        }
        assert!(
            progress.buffering,
            "{label}: protected player did not emit Buffering"
        );
        assert!(
            decoded_buffers.load(Ordering::SeqCst) > decoded_buffers_before,
            "{label}: protected player reached end-of-stream without a decoded audio buffer"
        );

        let source_observations = source_observations
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        assert!(
            source_observations[source_count_before..]
                .iter()
                .copied()
                .any(SourceObservation::policy_is_complete),
            "{label}: protected GStreamer source did not retain the enforced direct policy"
        );
        drop(source_observations);

        let request_observation =
            observed.lock().unwrap_or_else(|poison| poison.into_inner())[index];
        assert!(
            request_observation.invalid_count == 0 && request_observation.get_count > 0,
            "{label}: protected upstream request did not match its backend contract"
        );
    }

    assert!(
        !*unexpected_request
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()),
        "protected playback fixture received an unexpected request"
    );

    player.stop();
    for _ in 0..64 {
        if !context.iteration(false) {
            break;
        }
    }
    drop(player);
    drop(fixture);
    runtime.shutdown_timeout(Duration::from_secs(5));
}

/// What one case's player events showed before end-of-stream, an error, a
/// closed channel, or [`CASE_DEADLINE`].
#[derive(Default)]
struct CaseProgress {
    buffering: bool,
    ended: bool,
    /// The `Error` event's message: fixed, URL-free UI text.
    error: Option<String>,
    channel_closed: bool,
    events: usize,
    last_state: Option<PlayerState>,
    /// `(position_ms, duration_ms)` from the last `PositionChanged`.
    last_position: Option<(u64, u64)>,
}

impl CaseProgress {
    fn finished(&self) -> bool {
        self.ended || self.error.is_some() || self.channel_closed
    }
}

fn wait_for_generation_eos(
    context: &glib::MainContext,
    events: &async_channel::Receiver<PlayerEvent>,
    generation: PlayerEventGeneration,
) -> CaseProgress {
    let deadline = Instant::now() + CASE_DEADLINE;
    let mut progress = CaseProgress::default();

    while Instant::now() < deadline && !progress.finished() {
        for _ in 0..64 {
            if !context.iteration(false) {
                break;
            }
        }
        while !progress.finished() {
            match events.try_recv() {
                Ok(event) => {
                    if event.generation() != generation {
                        continue;
                    }
                    progress.events += 1;
                    match event {
                        PlayerEvent::StateChanged { state, .. } => {
                            progress.buffering |= state == PlayerState::Buffering;
                            progress.last_state = Some(state);
                        }
                        PlayerEvent::PositionChanged {
                            position_ms,
                            duration_ms,
                            ..
                        } => progress.last_position = Some((position_ms, duration_ms)),
                        PlayerEvent::TrackEnded { .. } => progress.ended = true,
                        PlayerEvent::Error { message, .. } => progress.error = Some(message),
                    }
                }
                Err(async_channel::TryRecvError::Empty) => break,
                Err(async_channel::TryRecvError::Closed) => progress.channel_closed = true,
            }
        }
        if !progress.finished() {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    progress
}

/// The panic message for a case that did not reach end-of-stream, after
/// dumping the pipeline graph (jm2/tributary#512). Everything here is
/// either fixture-generic or GStreamer's opaque loopback ticket view, never
/// the backend request's private material.
fn stalled_case_report(
    label: &str,
    generation: PlayerEventGeneration,
    elapsed: Duration,
    progress: &CaseProgress,
    decoded_buffers: usize,
    request: RequestObservation,
    playbin: &gst::Element,
) -> String {
    let outcome = if let Some(message) = &progress.error {
        format!("emitted Error {message:?} before end-of-stream")
    } else if progress.channel_closed {
        "lost its event channel before end-of-stream".to_owned()
    } else {
        format!(
            "did not reach end-of-stream within {}s",
            CASE_DEADLINE.as_secs()
        )
    };
    let last_state = progress
        .last_state
        .map_or_else(|| "none".to_owned(), |state| format!("{state:?}"));
    let last_position = progress.last_position.map_or_else(
        || "none".to_owned(),
        |(position, duration)| format!("{position} ms of {duration} ms"),
    );
    let (states, graph) = playbin.downcast_ref::<gst::Bin>().map_or_else(
        || ("not a bin".to_owned(), "not written (not a bin)".to_owned()),
        |bin| {
            let name = format!(
                "tributary-protected-{}-generation-{}",
                label.to_ascii_lowercase(),
                generation.as_raw()
            );
            (
                describe_pipeline_states(bin),
                dump_pipeline_graph(bin, &name),
            )
        },
    );
    [
        format!("{label} protected stream {outcome}"),
        format!("load generation: {}", generation.as_raw()),
        format!("elapsed since load: {elapsed:.3?}"),
        format!("last StateChanged: {last_state}"),
        format!("last PositionChanged: {last_position}"),
        format!(
            "events for this generation: {} (Buffering seen: {})",
            progress.events, progress.buffering
        ),
        format!("decoded buffers since load: {decoded_buffers}"),
        format!(
            "upstream fixture requests: {} GET, {} HEAD, {} invalid",
            request.get_count, request.head_count, request.invalid_count
        ),
        format!("pipeline states: {states}"),
        format!("pipeline graph: {graph}"),
    ]
    .join("\n  ")
}

fn string_property(element: &gst::Element, name: &str) -> Option<String> {
    let property = element.find_property(name)?;
    if !property.flags().contains(glib::ParamFlags::READABLE)
        || property.value_type() != String::static_type()
    {
        return None;
    }
    element.property_value(name).get::<String>().ok()
}

fn i32_property(element: &gst::Element, name: &str) -> Option<i32> {
    let property = element.find_property(name)?;
    if !property.flags().contains(glib::ParamFlags::READABLE)
        || property.value_type() != i32::static_type()
    {
        return None;
    }
    element.property_value(name).get::<i32>().ok()
}

fn u32_property(element: &gst::Element, name: &str) -> Option<u32> {
    let property = element.find_property(name)?;
    if !property.flags().contains(glib::ParamFlags::READABLE)
        || property.value_type() != u32::static_type()
    {
        return None;
    }
    element.property_value(name).get::<u32>().ok()
}

async fn serve_audio_fixture(
    State(state): State<FixtureState>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Response {
    let Some(index) = state
        .expected
        .iter()
        .position(|expected| expected.path == uri.path())
    else {
        *state
            .unexpected_request
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = true;
        return StatusCode::NOT_FOUND.into_response_without_sensitive_details();
    };

    let expected = &state.expected[index];
    let valid_method = method == Method::GET || method == Method::HEAD;
    let valid_query = normalized_query(&uri) == normalized_pairs(&expected.query_pairs);
    let valid_required_headers = expected.required_headers.iter().all(|(name, value)| {
        headers.get_all(name).iter().count() == 1 && headers.get(name) == Some(value)
    });
    let valid_forbidden_headers = expected
        .forbidden_headers
        .iter()
        .all(|name| !headers.contains_key(name));
    {
        let mut observed = state
            .observed
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let observation = &mut observed[index];
        if !(valid_method && valid_query && valid_required_headers && valid_forbidden_headers) {
            observation.invalid_count += 1;
        }
        if method == Method::GET {
            observation.get_count += 1;
        } else if method == Method::HEAD {
            observation.head_count += 1;
        }
    }

    if !valid_method {
        return StatusCode::METHOD_NOT_ALLOWED.into_response_without_sensitive_details();
    }
    audio_response(&method, &headers)
}

trait FixedStatusResponse {
    fn into_response_without_sensitive_details(self) -> Response;
}

impl FixedStatusResponse for StatusCode {
    fn into_response_without_sensitive_details(self) -> Response {
        Response::builder()
            .status(self)
            .header(header::CONTENT_LENGTH, "0")
            .body(Body::empty())
            .expect("fixed fixture response")
    }
}

fn normalized_query(uri: &Uri) -> BTreeMap<(String, String), usize> {
    let pairs = uri
        .query()
        .map(|query| {
            url::form_urlencoded::parse(query.as_bytes())
                .map(|(name, value)| (name.into_owned(), value.into_owned()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    normalized_pairs(&pairs)
}

fn normalized_pairs(pairs: &[(String, String)]) -> BTreeMap<(String, String), usize> {
    let mut normalized = BTreeMap::new();
    for pair in pairs {
        *normalized.entry(pair.clone()).or_insert(0) += 1;
    }
    normalized
}

fn audio_response(method: &Method, headers: &HeaderMap) -> Response {
    let full_len = AUDIO_BYTES.len();
    let requested_range = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok());
    let range = match requested_range {
        Some(raw) => match parse_single_range(raw, full_len) {
            Some(range) => Some(range),
            None => {
                return Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_RANGE, format!("bytes */{full_len}"))
                    .header(header::CONTENT_LENGTH, "0")
                    .body(Body::empty())
                    .expect("invalid range response");
            }
        },
        None => None,
    };

    let (status, start, end) = match range {
        Some((start, end)) => (StatusCode::PARTIAL_CONTENT, start, end),
        None => (StatusCode::OK, 0, full_len - 1),
    };
    let content_len = end - start + 1;
    let mut response = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "audio/flac")
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, content_len.to_string());
    if status == StatusCode::PARTIAL_CONTENT {
        response = response.header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{end}/{full_len}"),
        );
    }
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(AUDIO_BYTES[start..=end].to_vec())
    };
    response.body(body).expect("audio fixture response")
}

fn parse_single_range(raw: &str, full_len: usize) -> Option<(usize, usize)> {
    let value = raw.strip_prefix("bytes=")?;
    if value.contains(',') || full_len == 0 {
        return None;
    }
    let (start, end) = value.split_once('-')?;
    if start.is_empty() {
        let suffix_len = end.parse::<usize>().ok()?;
        if suffix_len == 0 {
            return None;
        }
        let start = full_len.saturating_sub(suffix_len);
        return Some((start, full_len - 1));
    }

    let start = start.parse::<usize>().ok()?;
    if start >= full_len {
        return None;
    }
    let end = if end.is_empty() {
        full_len - 1
    } else {
        end.parse::<usize>().ok()?.min(full_len - 1)
    };
    (start <= end).then_some((start, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_user_state_sandbox_redirects_cross_platform_and_platform_roots() {
        let (root, pairs) = child_user_state_sandbox();
        let redirect = |name: &str| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, path)| path.clone())
                .unwrap_or_else(|| panic!("missing child sandbox override for {name}"))
        };

        // The redirect production persistence honors must be present and
        // inside the sandbox; without it the child cannot be isolated on
        // Windows, where `dirs` ignores HOME/XDG.
        for name in [
            crate::paths::TEST_USER_STATE_DIR_ENV,
            "HOME",
            "XDG_DATA_HOME",
            "XDG_CONFIG_HOME",
            "XDG_CACHE_HOME",
            "XDG_STATE_HOME",
        ] {
            let path = redirect(name);
            assert!(
                path.starts_with(root.path()),
                "{name} must resolve inside the sandbox root, got {}",
                path.display()
            );
            assert!(path.is_dir(), "{name} sandbox directory must exist");
        }

        // A persisted file in one root must never masquerade as state in
        // another, so the data and config roots stay distinct.
        assert_ne!(redirect("XDG_DATA_HOME"), redirect("XDG_CONFIG_HOME"));
    }
}
