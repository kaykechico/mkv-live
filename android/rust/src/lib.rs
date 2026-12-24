#![cfg(target_os = "android")]
//! JNI bridge for the MKV Live Android app (watch only).
//!
//! Kotlin connects to a broadcast by code, draws its video, picks the quality
//! and disconnects. There is no capture, publishing or calling.
//!
//! A global tokio runtime drives all async work. Each session lives in a
//! registry under a `jlong` id that Kotlin passes back in.

mod egl;
mod logcat;
mod renderer;
#[path = "../../../src/ritmo.rs"]
mod ritmo;
mod status;

use std::{
    collections::HashMap,
    ffi::c_void,
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    sync::{
        Arc, LazyLock, Mutex, Once, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use iroh::{
    Endpoint,
    address_lookup::{PkarrPublisher, PkarrResolver},
    endpoint::Builder,
    protocol::Router,
};
use iroh_live::{
    BroadcastTicket, ConnectOptions, EndpointConfig, LinkKind, Node, Subscription, Token,
    layout::LiveLayout,
    media::{
        AudioMode, Catalog, Delay, Error as MediaError, Player, PlayerConfig, RemoteBroadcast,
        RenditionMode, SlotState, SubscriptionExt, VideoFrames, audio, audio::playback::Engine,
    },
    moq_net::SessionError,
    node::Error as NodeError,
};
use jni::{
    JNIEnv, JavaVM,
    objects::{JClass, JObject, JString},
    sys::{jint, jlong, jstring},
};
use moq_video::{
    Frame, I420, Size, Surface,
    color::{Color, Matrix},
};
use n0_error::{Result, anyerr};
use tokio::runtime::Runtime;
use tokio::task::AbortHandle;
use tracing::{error, info, warn};

use crate::{
    renderer::AndroidRenderer,
    status::{
        APK_DO_LANCAMENTO, Attempts, CODIGO_INVALIDO, DOWNLOAD_DONE, DOWNLOAD_FAILED, Draw, End, LOGCAT_FILTER, Pin, RENDER_IDLE, SEM_RESPOSTA, Sound,
        code_candidates, download_failure, end_state, panic_line, redact, render_code, short_names, shown_name,
        sound, status_text,
    },
};

/// Playout latency, the same as the desktop app's `LATENCIA`.
const LATENCY: Delay = Delay {
    min: Some(Duration::from_millis(30)),
    max: Some(Duration::from_millis(150)),
};

/// Initializes ndk-context and tracing when `System.loadLibrary` loads this library.
#[unsafe(no_mangle)]
pub extern "system" fn JNI_OnLoad(vm: JavaVM, _reserved: *mut c_void) -> jint {
    // SAFETY: `vm` stays valid for the life of the process. The context is
    // null until `init`, and cpal's AAudio backend only needs the VM.
    guarded("JNI_OnLoad", (), || {
        unsafe {
            ndk_context::initialize_android_context(
                vm.get_java_vm_pointer().cast(),
                std::ptr::null_mut(),
            );
        }
        if let Err(err) = logcat::init(LOGCAT_FILTER) {
            eprintln!("could not route tracing to logcat: {err}");
        }
        // The default hook writes to stderr, which an app does not have.
        std::panic::set_hook(Box::new(log_panic));
    });
    jni::sys::JNI_VERSION_1_6
}

/// Gives the application context to iroh, which reads the phone's DNS servers through it and would
/// otherwise use public ones, which some networks block. iroh reads them again when the network changes.
///
/// Call it before the first `connect`. Later calls do nothing.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_n0_irohlive_demo_IrohBridge_init(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    context: JObject<'_>,
) {
    static DONE: Once = Once::new();
    guarded("init", (), || {
        DONE.call_once(|| set_context(&env, &context));
    });
}

/// Replaces the null context of `JNI_OnLoad` with `context`.
fn set_context(env: &JNIEnv<'_>, context: &JObject<'_>) {
    let (vm, context) = match (env.get_java_vm(), env.new_global_ref(context)) {
        (Ok(vm), Ok(context)) => (vm, context),
        (Err(err), _) | (_, Err(err)) => {
            error!(error = %err, "could not keep the application context");
            return;
        }
    };
    // SAFETY: the VM and the global reference, which is never deleted, stay valid for the life of the
    // process. Nothing reads the context between the two calls: no connection or speaker exists yet.
    unsafe {
        ndk_context::release_android_context();
        ndk_context::initialize_android_context(
            vm.get_java_vm_pointer().cast(),
            context.as_obj().as_raw().cast(),
        );
    }
    std::mem::forget(context);
}

/// The codes, paths and tokens dialled so far, which a panic message must not carry into logcat.
static SECRETS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Adds `secrets` to the ones the panic hook hides.
fn remember(secrets: &[&str]) {
    let mut known = lock(&SECRETS);
    for secret in secrets {
        if !known.iter().any(|k| k == secret) {
            known.push((*secret).to_string());
        }
    }
}

/// The panic hook.
fn log_panic(panic: &std::panic::PanicHookInfo<'_>) {
    let location = panic.location().map(ToString::to_string).unwrap_or_default();
    let payload = panic.payload();
    let message = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or_default();
    // `try_lock`: a panic while the list is locked must not hang the hook.
    let known = SECRETS.try_lock().ok();
    let known = known
        .as_ref()
        .map(|known| known.iter().map(String::as_str).collect::<Vec<_>>());
    error!("{}", panic_line(&location, message, known.as_deref()));
}

// Global runtime

/// The runtime every JNI call blocks on or spawns onto.
static RUNTIME: OnceLock<Runtime> = OnceLock::new();

/// Returns the global runtime, starting it on first use.
fn runtime() -> &'static Runtime {
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("iroh-live-android")
            .build()
            .expect("failed to create tokio runtime")
    })
}

// Updates

/// The release `checkUpdate` found, for `downloadUpdate`.
static UPDATE: Mutex<Option<atualiza::Novidade>> = Mutex::new(None);

/// The running check or download, so a newer one or `cancelUpdate` can abort it.
static UPDATE_TASK: Mutex<Attempts<AbortHandle>> = Mutex::new(Attempts::new());

/// Runs `future` as update attempt `attempt` and waits for it. None when it was cancelled.
fn update_task<T: Send + 'static>(
    attempt: jlong,
    future: impl Future<Output = T> + Send + 'static,
) -> Option<T> {
    let task = runtime().spawn(future);
    let stale = lock(&UPDATE_TASK).register(attempt, task.abort_handle());
    if let Some(stale) = stale {
        stale.abort();
    }
    runtime().block_on(task).ok()
}

/// The version of a signed release newer than `current`, empty when there is none or it could not
/// be asked (the app says nothing then), null when cancelled.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_n0_irohlive_demo_IrohBridge_checkUpdate(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    current: JString<'_>,
    attempt: jlong,
) -> jstring {
    guarded("checkUpdate", std::ptr::null_mut(), || {
        let Some(current) = read_jstring(&mut env, &current) else {
            return std::ptr::null_mut();
        };
        let asked = async move { atualiza::procurar(&current, APK_DO_LANCAMENTO).await };
        let Some(answer) = update_task(attempt, asked) else {
            return std::ptr::null_mut();
        };
        let version = match answer {
            Ok(Some(newer)) => {
                let version = newer.versao().to_string();
                *lock(&UPDATE) = Some(newer);
                version
            }
            Ok(None) => String::new(),
            Err(err) => {
                info!(error = ?err, "could not check for an update");
                String::new()
            }
        };
        new_string(&mut env, &version).into_raw()
    })
}

/// Downloads the release `checkUpdate` found to `path` and answers with a `DOWNLOAD_` code.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_n0_irohlive_demo_IrohBridge_downloadUpdate(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    path: JString<'_>,
    attempt: jlong,
) -> jint {
    guarded("downloadUpdate", DOWNLOAD_FAILED, || {
        let newer = lock(&UPDATE).clone();
        let (Some(path), Some(newer)) = (read_jstring(&mut env, &path), newer) else {
            return DOWNLOAD_FAILED;
        };
        let fetch = async move { atualiza::baixar(&newer, Path::new(&path)).await };
        match update_task(attempt, fetch) {
            Some(Ok(())) => DOWNLOAD_DONE,
            Some(Err(err)) => {
                warn!(error = ?err, "could not download the update");
                download_failure(match &err {
                    atualiza::Erro::Arquivo(disk) => Some(disk.kind()),
                    _ => None,
                })
            }
            None => DOWNLOAD_FAILED,
        }
    })
}

/// Aborts update attempt `attempt` and older ones, including one not started yet. Does not block.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_n0_irohlive_demo_IrohBridge_cancelUpdate(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    attempt: jlong,
) {
    guarded("cancelUpdate", (), || {
        let task = lock(&UPDATE_TASK).cancel(attempt);
        if let Some(task) = task {
            task.abort();
        }
    });
}

// Endpoint and playback

/// Binds the endpoint for a viewer, with the key from `IROH_SECRET` if set.
///
/// The node is not mounted on the router: a viewer accepts no connections, as on the desktop.
/// Shutting the router down closes the endpoint. The app stores no key, so without
/// `IROH_SECRET` every connection gets a new endpoint id. Ids are looked up only over HTTPS, as
/// on the desktop: a plain DNS query or mDNS would show the network the broadcaster's id, and
/// whoever has it gets its addresses.
async fn bind_node() -> Result<(Node, Router)> {
    let endpoint = EndpointConfig::from_env()?
        .apply(Builder::empty())
        .clear_address_lookup()
        .address_lookup(PkarrPublisher::n0_dns())
        .address_lookup(PkarrResolver::n0_dns())
        .bind()
        .await?;
    let node = Node::new(endpoint.clone(), LiveLayout::default().config());
    let router = Router::builder(endpoint).spawn();
    Ok((node, router))
}

/// Shuts the node down, then closes its connections and the endpoint.
async fn shutdown(node: Node, router: Router) {
    node.shutdown().await;
    if let Err(err) = router.shutdown().await {
        warn!(
            error = format_args!("{err:#}"),
            "the router failed to shut down"
        );
    }
}

// Session handle

/// The state behind the `jlong` id Kotlin holds.
///
/// It is shared behind a mutex because the render and UI threads call in
/// concurrently.
struct SessionHandle {
    /// Holds the endpoint, which shutting it down closes.
    router: Option<Router>,
    /// The node, kept alive so the subscription can still read its serving link.
    node: Option<Node>,
    /// The quality the person pinned, `None` for Auto.
    pin: Option<Pin>,
    /// The subscription, read for the link's path and ping.
    subscription: Option<Subscription>,
    /// Playback of the watched broadcast. Dropping it stops decoding and audio.
    player: Option<Arc<Player>>,
    /// The speaker. Held only so that dropping it closes the speaker.
    _output: Option<Engine>,
    /// What the render loop draws: the player's decoded frames.
    frames: Option<VideoFrames>,
    /// The GLES renderer.
    ///
    /// Behind its own lock, so drawing does not block the UI calls.
    renderer: Arc<Mutex<Option<AndroidRenderer>>>,
    /// The size of the last new frame.
    frame_size: Option<Size>,
    /// The last new frame, redrawn when the surface changes while the picture stands still.
    ///
    /// It holds one of the decoder's 8 reader slots, shared with the player's
    /// own newest-frame slot while the picture stands still.
    last: Option<Arc<Frame>>,
    /// Failed draws in a row, see `status::render_code`.
    draw_failures: u32,
    /// Whether audio plays: false when no speaker could open.
    audio: bool,
    /// When the last new video frame arrived, or the session opened before the first one.
    last_frame: Instant,
}

/// A session as the registry and the JNI calls share it.
type SharedHandle = Arc<Mutex<SessionHandle>>;

impl SessionHandle {
    /// Creates an empty handle.
    fn new() -> Self {
        Self {
            router: None,
            node: None,
            pin: None,
            subscription: None,
            player: None,
            _output: None,
            frames: None,
            renderer: Arc::new(Mutex::new(None)),
            frame_size: None,
            last: None,
            draw_failures: 0,
            audio: false,
            last_frame: Instant::now(),
        }
    }

    /// Wraps the handle for the registry.
    fn into_shared(self) -> SharedHandle {
        Arc::new(Mutex::new(self))
    }

    /// Keeps a pinned quality pinned when the transmitter renames its rung.
    fn follow_pin(&mut self) {
        let Some(catalog) = self.catalog() else {
            return;
        };
        let Some(pin) = self.pin.as_mut() else {
            return;
        };
        let name = pin.follow(catalog.video.ranked().map(|(name, _)| name.as_str()));
        if let (Some(name), Some(player)) = (name, self.player.as_ref()) {
            info!(%name, "pinning video rendition");
            player.set_rendition(RenditionMode::pinned(name));
        }
    }

    /// Returns the newest catalog of the watched broadcast, if one arrived.
    fn catalog(&self) -> Option<Arc<Catalog>> {
        self.player.as_ref()?.broadcast().catalog().borrow().clone()
    }
}

/// Sessions by the id Kotlin holds as a `jlong`.
///
/// A raw pointer in the `jlong` would leave a call that races `disconnect`
/// with freed memory. An id is never reused, so a late call finds nothing.
static SESSIONS: LazyLock<Mutex<HashMap<u64, SharedHandle>>> = LazyLock::new(Default::default);

/// The id of the next session. Kotlin reads zero as no session.
static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);

/// Registers `session`, and returns the id Kotlin holds for it.
fn register(session: SharedHandle) -> jlong {
    let id = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);
    lock(&SESSIONS).insert(id, session);
    jlong::try_from(id).expect("fewer than 2^63 sessions")
}

/// Returns the session with id `handle`, or `None` once it is disconnected.
fn lookup(handle: jlong) -> Option<SharedHandle> {
    let id = u64::try_from(handle).ok()?;
    lock(&SESSIONS).get(&id).cloned()
}

/// Takes the session with id `handle` out of the registry.
///
/// Calls already running keep their reference until they return.
fn unregister(handle: jlong) -> Option<SharedHandle> {
    let id = u64::try_from(handle).ok()?;
    lock(&SESSIONS).remove(&id)
}

/// Locks `mutex`, taking the data of a poisoned one.
///
/// A panic in one JNI call must not make every later call panic out of an
/// `extern "system"` function, which would abort the process.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Reads a JNI string, returning `None` on failure.
fn read_jstring(env: &mut JNIEnv<'_>, s: &JString<'_>) -> Option<String> {
    match env.get_string(s) {
        Ok(s) => Some(s.into()),
        Err(err) => {
            error!(error = %err, "failed to read JNI string");
            None
        }
    }
}

/// Starts playing `remote`, with its audio through `output`, or decoded without one.
fn play(
    subscription: &Subscription,
    remote: &RemoteBroadcast,
    output: Option<&Engine>,
) -> Result<Arc<Player>> {
    Ok(ritmo::tocar(
        subscription,
        remote,
        PlayerConfig::default()
            .with_latency(LATENCY)
            .with_audio(AudioMode::play_or_decode(output.cloned())),
    )?)
}

/// Opens the default speaker, or returns `None` so audio plays nowhere.
async fn speaker() -> Option<Engine> {
    match tokio::time::timeout(
        AUDIO_OPEN_TIMEOUT,
        Engine::open(audio::playback::Config::default()),
    )
    .await
    {
        Ok(Ok(engine)) => Some(engine),
        Ok(Err(err)) => {
            warn!(
                error = format_args!("{err:#}"),
                "no audio output, playing audio nowhere"
            );
            None
        }
        Err(_) => {
            warn!("opening the audio output timed out, playing audio nowhere");
            None
        }
    }
}

// JNI: connect

/// How long to wait for the audio output to open before playing without sound.
const AUDIO_OPEN_TIMEOUT: Duration = Duration::from_secs(5);

/// How long to wait for the transmitter to answer a subscribe, as on the desktop.
const SUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(20);

/// How long to wait for the first catalog after subscribing, as on the desktop.
const CATALOG_TIMEOUT: Duration = Duration::from_secs(15);

/// Why each `connect` attempt failed, in the words the person reads, by attempt number.
///
/// An attempt with no entry failed for a reason with no specific message. `getConnectError` removes the entry it returns.
static CONNECT_ERRORS: LazyLock<Mutex<HashMap<jlong, String>>> = LazyLock::new(Default::default);

/// The native task of the newest `connect`, so a newer call or `cancelConnect` can abort it.
static CONNECT_TASK: Mutex<Attempts<AbortHandle>> = Mutex::new(Attempts::new());

/// Records `message` for `getConnectError(attempt)` and returns it as the error.
fn explain(attempt: jlong, message: impl Into<String>) -> n0_error::AnyError {
    let message = message.into();
    lock(&CONNECT_ERRORS).insert(attempt, message.clone());
    anyerr!("{message}")
}

/// How long to wait for a direct path, as on the desktop.
const DIRECT_TIMEOUT: Duration = Duration::from_secs(10);

/// What follows the number of seconds in the text the person reads when no direct path came up in time, as on the desktop.
const DIRECT_ERROR_TAIL: &str =
    "A internet de um dos lados bloqueia a ligação direta (CGNAT ou 4G).";

/// Returns `(relayed, rtt)` of the link serving `subscription`.
///
/// A relayed sample with no RTT yet still counts as relayed (`Duration::ZERO`), as on the desktop. A direct
/// sample with no RTT is an empty sample, so it counts as no reading.
fn link(subscription: &Subscription) -> Option<(bool, Duration)> {
    let link = subscription.serving_link()?;
    let sample = link.sample;
    if link.kind == LinkKind::Relay || sample.relayed {
        Some((true, sample.rtt.unwrap_or_default()))
    } else {
        Some((false, sample.rtt?))
    }
}

/// Polls every 100 ms until the link reads direct. `None` (no reading yet) keeps waiting.
async fn wait_direct(subscription: &Subscription, limit: Duration) -> bool {
    let end = tokio::time::Instant::now() + limit;
    loop {
        if matches!(link(subscription), Some((false, _))) {
            return true;
        }
        if tokio::time::Instant::now() >= end {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Connects to a remote broadcast. Returns a session handle, or 0 on failure.
///
/// `attempt` names this call for `getConnectError` and `cancelConnect`. A newer
/// call aborts the native task of an older one, so a connect Kotlin gave up on
/// does not run on. An aborted call returns 0. A call that finished just before the
/// abort returns its handle, which Kotlin must disconnect if the attempt is stale.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_n0_irohlive_demo_IrohBridge_connect(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    code: JString<'_>,
    attempt: jlong,
    volume: jint,
) -> jlong {
    guarded("connect", 0, || {
        read_jstring(&mut env, &code).map_or(0, |code| connect_blocking(code, attempt, volume))
    })
}

/// Runs `connect_impl` as a task that can be aborted, and waits for it.
fn connect_blocking(code: String, attempt: jlong, volume: jint) -> jlong {
    lock(&CONNECT_ERRORS).retain(|&old, _| old > attempt.saturating_sub(8));
    let task = runtime().spawn(connect_impl(code, attempt, volume));
    let stale = lock(&CONNECT_TASK).register(attempt, task.abort_handle());
    if let Some(stale) = stale {
        stale.abort();
    }
    match runtime().block_on(task) {
        Ok(result) => session_or_zero("connect", result),
        // Not the error itself: it carries a panic's message, which only the panic hook redacts.
        Err(err) => {
            info!(cancelled = err.is_cancelled(), "connect aborted");
            0
        }
    }
}

/// Aborts the native task of connect attempt `attempt` and of older ones,
/// including one that has not started yet. Does not block.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_n0_irohlive_demo_IrohBridge_cancelConnect(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    attempt: jlong,
) {
    guarded("cancelConnect", (), || {
        let task = lock(&CONNECT_TASK).cancel(attempt);
        if let Some(task) = task {
            task.abort();
        }
    });
}

/// Returns why connect attempt `attempt` failed in pt-BR, or null for the generic message.
///
/// Reading it removes it.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_n0_irohlive_demo_IrohBridge_getConnectError(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    attempt: jlong,
) -> jstring {
    guarded("getConnectError", std::ptr::null_mut(), || {
        let message = lock(&CONNECT_ERRORS).remove(&attempt);
        match message {
            Some(message) => new_string(&mut env, &message).into_raw(),
            None => std::ptr::null_mut(),
        }
    })
}

/// Subscribes to the broadcast the pasted text `code` names and plays it into a new session.
///
/// The code is the first of `code_candidates` that opens. The ticket's last path segment is the broadcaster's
/// token, so the viewer dials with it before subscribing. Errors come back with the secrets redacted.
async fn connect_impl(code: String, attempt: jlong, volume: jint) -> Result<jlong> {
    // The token is parsed before any node exists, so a bad ticket fails first.
    let (code, ticket, token) = code_candidates(&code)
        .into_iter()
        .find_map(|code| {
            // Before the parser sees it: a panic in there could quote it.
            remember(&[&code]);
            let ticket: BroadcastTicket = code.parse().ok()?;
            let token: Token = ticket.path().as_str().rsplit('/').next()?.parse().ok()?;
            Some((code, ticket, token))
        })
        .ok_or_else(|| {
            // Not the parser's error: it can quote a piece of the code.
            warn!("no code that opens in the pasted text");
            explain(attempt, CODIGO_INVALIDO)
        })?;
    let path = ticket.path().as_str().to_string();
    let token_text = token.as_str().to_string();
    let secrets = [code.as_str(), path.as_str(), token_text.as_str()];
    remember(&secrets);

    connect_session(&ticket, token, attempt, volume)
        .await
        .map_err(|err| anyerr!("{}", redact(format!("{err:#}"), &secrets)))
}

/// Shuts the node and router down when dropped, which also closes the endpoint.
///
/// A failed or aborted connect drops it, so the transmitter is not left with a
/// viewer that only goes away at the idle timeout.
struct ShutdownOnDrop(Option<(Node, Router)>);

impl Drop for ShutdownOnDrop {
    fn drop(&mut self) {
        if let Some((node, router)) = self.0.take() {
            // Spawned, so that aborting the connect task cannot cut the close short.
            runtime().spawn(shutdown(node, router));
        }
    }
}

/// The endpoint of the newest connect, for `networkChanged` while there is no session yet.
static CONNECTING: Mutex<Option<Endpoint>> = Mutex::new(None);

/// Binds a node and opens the session for `ticket`, dialling with `token`.
async fn connect_session(
    ticket: &BroadcastTicket,
    token: Token,
    attempt: jlong,
    volume: jint,
) -> Result<jlong> {
    let (node, router) = bind_node().await?;
    *lock(&CONNECTING) = Some(router.endpoint().clone());
    let mut guard = ShutdownOnDrop(Some((node.clone(), router)));
    info!("connecting to broadcast");

    let (player, output, subscription) = open(&node, ticket, token, attempt).await?;
    // Before the first sound: after unplugging headphones it must stay silent.
    player.set_volume(gain(volume));
    let mut session = SessionHandle::new();
    session.node = Some(node);
    session.subscription = Some(subscription);
    session.frames = Some(player.video_frames());
    session.player = Some(player);
    session.audio = output.is_some();
    session._output = output;
    session.router = guard.0.take().map(|(_, router)| router);
    Ok(register(session.into_shared()))
}

/// Maps a failed dial or subscribe to the error `connect` returns.
///
/// A truncated code still parses (the path is free-form) but carries the wrong
/// token: the peer then refuses the session, or ends it before announcing the
/// path. Both mean the code is not the live one, as on the desktop.
fn connection_error(attempt: jlong, err: NodeError, secrets: &[&str]) -> n0_error::AnyError {
    match err {
        NodeError::Refused { .. } | NodeError::NotAnnounced { .. } => {
            explain(attempt, CODIGO_INVALIDO)
        }
        NodeError::NotGranted {
            publish_prefixes, ..
        } if publish_prefixes.is_empty() => explain(attempt, CODIGO_INVALIDO),
        err @ NodeError::Transport { .. } => {
            warn!(
                error = redact(format!("{err:#}"), secrets),
                "the transport failed"
            );
            explain(attempt, SEM_RESPOSTA)
        }
        other => {
            let detail = redact(format!("{other:#}"), secrets);
            warn!(error = %detail, "connect failed");
            explain(attempt, format!("Não deu certo. Detalhe técnico: {detail}"))
        }
    }
}

/// Subscribes and waits for the first catalog, so a dead broadcast fails here
/// instead of leaving the screen on "Aguardando vídeo". The messages are the desktop's.
async fn open(
    node: &Node,
    ticket: &BroadcastTicket,
    token: Token,
    attempt: jlong,
) -> Result<(Arc<Player>, Option<Engine>, Subscription)> {
    // The token goes in the SETUP before the subscribe, which then reuses the session.
    let (path, token_text) = (
        ticket.path().as_str().to_string(),
        token.as_str().to_string(),
    );
    let secrets = [path.as_str(), token_text.as_str()];
    let subscription = tokio::time::timeout(SUBSCRIBE_TIMEOUT, async {
        node.connect_with(ticket.peer(), ConnectOptions::default().with_token(token))
            .await
            .map_err(|err| connection_error(attempt, err, &secrets))?;
        node.subscribe_ticket(ticket)
            .await
            .map_err(|err| connection_error(attempt, err, &secrets))
    })
    .await
    .map_err(|_| {
        explain(
            attempt,
            "Sem resposta do transmissor em 20 s. Ele ainda está transmitindo?",
        )
    })??;
    info!("subscribed");

    let remote = subscription.remote_broadcast();
    if let Err(err) = remote.catalog_within(CATALOG_TIMEOUT).await {
        return Err(match err {
            MediaError::Closed { .. } => explain(attempt, "A transmissão terminou."),
            other => {
                warn!(error = redact(format!("{other:#}"), &secrets), "no catalog");
                explain(
                    attempt,
                    "Sem resposta do transmissor em 15 s. Ele ainda está transmitindo? Os dois precisam da mesma versão do MKV Live.",
                )
            }
        });
    }

    let direct = tokio::select! {
        direct = wait_direct(&subscription, DIRECT_TIMEOUT) => direct,
        () = remote.closed() => return Err(explain(attempt, "A transmissão terminou.")),
    };
    if !direct {
        if let Some(session) = subscription.session() {
            session.close(SessionError::Cancel.into());
        }
        return Err(explain(
            attempt,
            format!(
                "Não deu para conectar direto em {} s. {DIRECT_ERROR_TAIL}",
                DIRECT_TIMEOUT.as_secs()
            ),
        ));
    }

    let output = speaker().await;
    let player = play(&subscription, &remote, output.as_ref())?;
    Ok((player, output, subscription))
}

// JNI: network

/// Tells iroh the phone's network changed, so it looks for the new path at once.
/// With `handle` 0 it tells the connect that is still running.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_n0_irohlive_demo_IrohBridge_networkChanged(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) {
    guarded("networkChanged", (), || {
        let endpoint = match lookup(handle) {
            Some(session) => lock(&session)
                .router
                .as_ref()
                .map(|router| router.endpoint().clone()),
            None => lock(&CONNECTING).clone(),
        };
        if let Some(endpoint) = endpoint {
            runtime().spawn(async move { endpoint.network_change().await });
        }
    });
}

// JNI: rendering

/// Creates the EGL context and GL renderer for an Android surface.
///
/// Call it from the render thread. Kotlin only hands over the
/// `android.view.Surface`, and Rust manages EGL. Returns false on any error,
/// with nothing left allocated, so Kotlin can stop with a message.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_n0_irohlive_demo_IrohBridge_initSurface(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    surface: JObject<'_>,
) -> bool {
    guarded("initSurface", false, || {
        init_surface(&env, handle, &surface)
    })
}

/// The body of `initSurface`.
fn init_surface(env: &JNIEnv<'_>, handle: jlong, surface: &JObject<'_>) -> bool {
    let Some(session) = lookup(handle) else {
        return false;
    };
    // SAFETY: JNI just passed a valid JNIEnv and a live `android.view.Surface`.
    let native_window =
        unsafe { ndk::native_window::NativeWindow::from_surface(env.get_raw(), surface.as_raw()) };
    let Some(native_window) = native_window else {
        error!("ANativeWindow_fromSurface returned null");
        return false;
    };

    let guard = lock(&session);
    let mut slot = lock(&guard.renderer);
    // Drop the old renderer first: its teardown releases the context from this
    // thread, which would unbind the new one made current below.
    *slot = None;
    // SAFETY: the window comes from a live surface and outlives this call. The
    // renderer takes its own reference.
    match unsafe { AndroidRenderer::new(native_window.ptr().as_ptr().cast()) } {
        Ok(renderer) => {
            *slot = Some(renderer);
            true
        }
        Err(err) => {
            error!(error = format_args!("{err:#}"), "initSurface failed");
            false
        }
    }
}

/// Tears down the EGL surface and context when the render loop exits.
///
/// Call it from the render thread. Dropping the renderer tears down again, which does nothing.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_n0_irohlive_demo_IrohBridge_teardownSurface(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) {
    guarded("teardownSurface", (), || {
        let Some(session) = lookup(handle) else {
            return;
        };
        let guard = lock(&session);
        let mut renderer = lock(&guard.renderer);
        if let Some(renderer) = renderer.as_ref() {
            renderer.teardown();
        }
        *renderer = None;
    });
}

/// Draws the newest frame and swaps the EGL buffers. With no new frame, it
/// redraws the last one if the surface is new or changed size.
///
/// Returns one of the `status::RENDER_*` codes. Call it from the render thread.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_n0_irohlive_demo_IrohBridge_renderNextFrame(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    surface_width: jint,
    surface_height: jint,
) -> jint {
    guarded("renderNextFrame", None, || {
        Some(render_next_frame(handle, surface_width, surface_height))
    })
    // A panic is a failed draw, so one that repeats gives the video up.
    .unwrap_or_else(|| {
        lookup(handle).map_or(RENDER_IDLE, |session| {
            render_code(&mut lock(&session).draw_failures, Draw::Failed)
        })
    })
}

/// The body of `renderNextFrame`.
fn render_next_frame(handle: jlong, surface_width: jint, surface_height: jint) -> jint {
    let Some(session) = lookup(handle) else {
        return RENDER_IDLE;
    };

    // Hold the session lock only to take the frame. Drawing can be slow, and a
    // UI call that waits on the lock stalls.
    let (frame, fresh, renderer) = {
        let mut guard = lock(&session);
        let new = guard.frames.as_mut().and_then(VideoFrames::try_next);
        let fresh = new.is_some();
        if let Some(frame) = new {
            guard.last_frame = Instant::now();
            let size = frame.size();
            if guard.frame_size != Some(size) {
                info!(%size, "frame dimensions updated");
                guard.frame_size = Some(size);
            }
            guard.last = Some(frame);
        }
        (guard.last.clone(), fresh, Arc::clone(&guard.renderer))
    };
    let Some(frame) = frame else {
        return RENDER_IDLE;
    };

    let outcome = {
        let renderer = lock(&renderer);
        let Some(renderer) = renderer.as_ref() else {
            return RENDER_IDLE;
        };
        if !fresh && !renderer.needs_repaint(surface_width, surface_height) {
            return RENDER_IDLE;
        }
        // The coroutine dispatcher can move the render loop between threads, so
        // rebind the context before every draw.
        match renderer.make_current() {
            Ok(()) => draw(renderer, &frame, surface_width, surface_height),
            Err(err) => {
                warn!(error = %err, "eglMakeCurrent failed");
                egl_failure(err)
            }
        }
    };
    render_code(&mut lock(&session).draw_failures, outcome)
}

/// What an EGL error means for the draw that met it.
fn egl_failure(err: khronos_egl::Error) -> Draw {
    if matches!(err, khronos_egl::Error::ContextLost) {
        Draw::ContextLost
    } else {
        Draw::Failed
    }
}

/// Whether the frame's YUV samples use the BT.709 matrix.
///
/// The frame's own colour metadata wins. A frame that names none falls back to
/// upstream's guess by size (`Color::infer`: BT.709 above 576 lines).
///
/// shortcut: only the matrix is honoured, the range stays limited as the shader assumes, and BT.2020 uses BT.601 coefficients; needs an A/B check on a phone, upgrade if a source tags full range.
fn is_bt709(frame: &Frame) -> bool {
    let color = frame
        .surface
        .color()
        .unwrap_or_else(|| Color::infer(frame.size()));
    matches!(color.matrix, Matrix::Bt709)
}

/// Draws one frame, taking the cheapest path its surface allows.
fn draw(
    renderer: &AndroidRenderer,
    frame: &Frame,
    surface_width: jint,
    surface_height: jint,
) -> Draw {
    let size = frame.size();
    let bt709 = is_bt709(frame);
    let drawn = match &frame.surface {
        // MediaCodec decodes into an ImageReader, so the picture reaches GL
        // without a CPU copy.
        Surface::HardwareBuffer(surface) => {
            let buffer = surface.buffer();
            // SAFETY: the EGL context is current, and `buffer` holds its own
            // reference for the whole call.
            unsafe {
                renderer.render_hardware_buffer(
                    buffer.as_ptr().cast::<c_void>(),
                    surface_width,
                    surface_height,
                    (surface.left(), surface.top()),
                    (size.width, size.height),
                    bt709,
                )
            }
        }
        // Software decode lands here. Interleaving the
        // chroma for the NV12 shader is much cheaper than an RGBA conversion on
        // the CPU.
        Surface::I420(planes) => {
            let chroma = interleave_chroma(planes);
            // SAFETY: the EGL context is current. Both planes are tightly
            // packed, so their strides equal the widths passed in.
            let drawn = unsafe {
                renderer.render_nv12(
                    planes.y(),
                    size.width,
                    &chroma,
                    size.width,
                    size.width,
                    size.height,
                    surface_width,
                    surface_height,
                    bt709,
                )
            };
            if drawn { Draw::Drawn } else { Draw::Failed }
        }
        // On Android a surface is one of the two above. The enum is
        // non-exhaustive, so a new variant drops frames here.
        _ => {
            warn!("no render path for this surface");
            Draw::Failed
        }
    };
    if drawn != Draw::Drawn {
        return drawn;
    }
    match renderer.swap_buffers() {
        Ok(()) => {
            renderer.painted(surface_width, surface_height);
            Draw::Drawn
        }
        Err(err) => {
            warn!(error = %err, "eglSwapBuffers failed, dropping the frame");
            egl_failure(err)
        }
    }
}

/// Interleaves I420's separate chroma planes into NV12's single one.
fn interleave_chroma(planes: &I420) -> Vec<u8> {
    let (u, v) = (planes.u(), planes.v());
    let mut chroma = Vec::with_capacity(u.len() * 2);
    for (u, v) in u.iter().zip(v) {
        chroma.push(*u);
        chroma.push(*v);
    }
    chroma
}

/// Blocks until a picture newer than the last one taken arrives, or for `max_ms` (0 to 100).
///
/// Call it from the render thread, which `renderNextFrame` then does not have to poll.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_n0_irohlive_demo_IrohBridge_awaitFrame(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    max_ms: jint,
) {
    guarded("awaitFrame", (), || {
        let max = Duration::from_millis(u64::from(max_ms.clamp(0, 100).unsigned_abs()));
        // A clone reads from the same place and leaves the frame for `try_next`. Cloned so the
        // session is not locked while waiting.
        let frames = lookup(handle).and_then(|session| lock(&session).frames.clone());
        runtime().block_on(async {
            let end = tokio::time::Instant::now() + max;
            if let Some(mut frames) = frames
                && let Ok(Some(_)) = tokio::time::timeout_at(end, frames.next()).await
            {
                return;
            }
            // No session, no video, or the producer is gone: the whole wait, or the caller spins.
            tokio::time::sleep_until(end).await;
        });
    });
}

// JNI: status

/// Returns the available video renditions, one per line.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_n0_irohlive_demo_IrohBridge_getRenditions<'a>(
    mut env: JNIEnv<'a>,
    _class: JClass<'a>,
    handle: jlong,
) -> JString<'a> {
    let names = guarded("getRenditions", String::new(), || {
        let Some(session) = lookup(handle) else {
            return String::new();
        };
        let catalog = lock(&session).catalog();
        catalog
            .map(|catalog| {
                short_names(catalog.video.ranked().map(|(name, _)| name.as_str())).join("\n")
            })
            .unwrap_or_default()
    });
    new_string(&mut env, &names)
}

/// Pins the player to the rendition with a short name, or back to automatic with an empty name.
///
/// The new decoder runs next to the old one until it catches up, so the picture
/// does not go blank. The player falls back by itself if the pinned rendition
/// cannot be played.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_n0_irohlive_demo_IrohBridge_switchRendition(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    rendition_name: JString<'_>,
) {
    guarded("switchRendition", (), || {
        let Some(session) = lookup(handle) else {
            return;
        };
        let Some(name) = read_jstring(&mut env, &rendition_name) else {
            return;
        };
        let mut guard = lock(&session);
        let Some(player) = guard.player.as_ref() else {
            warn!(%name, "not playing a broadcast, nothing to switch");
            return;
        };
        info!(%name, "switching video rendition");
        if name.is_empty() {
            ritmo::voltar_ao_auto(player);
            guard.pin = None;
        } else {
            guard.pin = Some(Pin::new(name));
            guard.follow_pin();
        }
    });
}

/// Squared, because loudness is not linear. Same curve as the desktop.
fn gain(percent: jint) -> f32 {
    (percent.clamp(0, 100) as f32 / 100.0).powi(2)
}

/// Sets the playback volume, 0 to 100 %; the mixer ramps it.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_n0_irohlive_demo_IrohBridge_setVolume(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
    percent: jint,
) {
    guarded("setVolume", (), || {
        let Some(session) = lookup(handle) else {
            return;
        };
        if let Some(player) = lock(&session).player.as_ref() {
            player.set_volume(gain(percent));
        }
    });
}

/// Returns the status as exactly 6 lines, see `status::status_text`.
///
/// With no player (disconnected or never connected) it is `"ended\n\n\naudio\n0\nok"`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_n0_irohlive_demo_IrohBridge_getStatusLine<'a>(
    mut env: JNIEnv<'a>,
    _class: JClass<'a>,
    handle: jlong,
) -> JString<'a> {
    let line = guarded("getStatusLine", String::new(), || match lookup(handle) {
        Some(session) => {
            let mut session = lock(&session);
            session.follow_pin();
            status_line(&session)
        }
        None => no_player(),
    });
    new_string(&mut env, &line)
}

/// The status line of a session with nothing playing.
fn no_player() -> String {
    status_text(End::Ended, "", None, Sound::On, Duration::ZERO, false)
}

/// Formats the status line for `session`.
fn status_line(session: &SessionHandle) -> String {
    let Some(player) = session.player.as_ref() else {
        return no_player();
    };
    let status = player.status().borrow().clone();
    let video_ended = matches!(status.video, SlotState::Ended);
    let idle = session.last_frame.elapsed();
    let audio_renditions = session
        .catalog()
        .map(|catalog| catalog.audio.renditions.len());
    status_text(
        end_state(player.broadcast().is_closed() || video_ended, idle),
        shown_name(status.rendition.as_deref().unwrap_or_default()),
        session.subscription.as_ref().and_then(link),
        sound(
            session.audio,
            audio_renditions,
            matches!(status.audio, SlotState::Failed(_)),
        ),
        idle,
        matches!(status.video, SlotState::Failed(_)),
    )
}

// JNI: teardown

/// Disconnects and frees the session handle, which must not be used after.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_n0_irohlive_demo_IrohBridge_disconnect(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    handle: jlong,
) {
    guarded("disconnect", (), || disconnect(handle));
}

/// The body of `disconnect`.
fn disconnect(handle: jlong) {
    let Some(session) = unregister(handle) else {
        return;
    };
    // Release the lock before `block_on`. Holding it would stall every other
    // JNI call on this handle until the endpoint closes.
    let (last, player, router, subscription, node) = {
        let mut guard = lock(&session);
        (
            guard.last.take(),
            guard.player.take(),
            guard.router.take(),
            guard.subscription.take(),
            guard.node.take(),
        )
    };
    runtime().block_on(async move {
        drop(last);
        drop(player);
        drop(subscription);
        // Closes the sessions, then the endpoint.
        if let (Some(node), Some(router)) = (node, router) {
            shutdown(node, router).await;
        }
    });
    info!("disconnected");
}

// JNI helpers

/// Returns the session id in `result`, or logs the error and returns 0.
///
/// Kotlin reads 0 as a session that did not start.
fn session_or_zero(command: &str, result: Result<jlong>) -> jlong {
    result.unwrap_or_else(|err| {
        error!(
            command,
            error = format_args!("{err:#}"),
            "the command failed"
        );
        0
    })
}

/// Runs the body of a JNI entry point. A panic must not cross into Java, so it
/// is logged and `fallback` is returned.
fn guarded<T>(name: &str, fallback: T, body: impl FnOnce() -> T) -> T {
    catch_unwind(AssertUnwindSafe(body)).unwrap_or_else(|_| {
        error!("{name} panicked");
        fallback
    })
}

/// Returns a new empty Java string.
fn empty_string<'a>(env: &mut JNIEnv<'a>) -> JString<'a> {
    // Null only when the JVM is out of memory, with the exception already pending.
    env.new_string("").unwrap_or_default()
}

/// Returns `value` as a new Java string, or an empty one if it cannot be allocated.
fn new_string<'a>(env: &mut JNIEnv<'a>, value: &str) -> JString<'a> {
    match env.new_string(value) {
        Ok(string) => string,
        Err(err) => {
            error!(error = %err, "failed to allocate a JNI string");
            empty_string(env)
        }
    }
}
