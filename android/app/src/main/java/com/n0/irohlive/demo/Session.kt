package com.n0.irohlive.demo

import android.content.ClipboardManager
import android.content.Context
import android.util.Log
import android.view.Surface
import android.view.SurfaceHolder
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.DelicateCoroutinesApi
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.GlobalScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.asCoroutineDispatcher
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicLong

/** One reading of [IrohBridge.getStatusLine]. */
data class Status(
    /** The broadcast is over, or there is no player. */
    val ended: Boolean,
    /** It ended with the picture already frozen: the connection dropped. */
    val lost: Boolean,
    /** The rendition on screen, null until video arrives. */
    val rendition: String?,
    /** The stream is running over the relay. */
    val relayed: Boolean,
    /** Ping of the direct path in ms, null when relayed or not measured yet. */
    val pingMs: Long?,
    /** The picture plays but there is no audio output. */
    val muted: Boolean,
    /** The player could not play the sound. */
    val soundFailed: Boolean,
    /** Ms since the last new frame. */
    val idleMs: Long,
    /** The player could not play the video. */
    val videoFailed: Boolean,
)

/**
 * Parses the 6 lines `getStatusLine` returns: `live|ended|lost`, the rendition (or
 * empty), `direct <ms>|relayed|` (empty), `audio|mute|failed`, the idle ms, `ok|failed`.
 */
fun parseStatus(text: String): Status {
    val lines = text.split("\n")
    val link = lines.getOrNull(2).orEmpty()
    return Status(
        ended = lines.firstOrNull() == "ended" || lines.firstOrNull() == "lost",
        lost = lines.firstOrNull() == "lost",
        rendition = lines.getOrNull(1)?.takeIf { it.isNotEmpty() },
        relayed = link == "relayed",
        pingMs = if (link.startsWith("direct ")) link.removePrefix("direct ").toLongOrNull() else null,
        muted = lines.getOrNull(3) == "mute",
        soundFailed = lines.getOrNull(3) == "failed",
        idleMs = lines.getOrNull(4)?.toLongOrNull() ?: 0L,
        videoFailed = lines.getOrNull(5) == "failed",
    )
}

private const val BAD_CODE = "Código inválido. Confira se copiou o código inteiro."

/** A ticket is a few hundred characters; anything far past that is a wrong paste. */
private const val MAX_CODE_CHARS = 4096

/** After a drop the same code is dialled again, this far apart and for this long, as on the desktop. */
private const val RETRY_EVERY_MS = 2_000L
private const val RECONNECT_FOR_MS = 60_000L

/** The visible ASCII of [text], as `parse_codigo` on the desktop, or null when it is too long to be a code. */
fun cleanCode(text: String): String? =
    if (text.length > MAX_CODE_CHARS) null else text.filter { it in '!'..'~' }

/** Tickets start with this scheme; the native side parses the rest. */
private const val CODE_SCHEME = "ilv1:"

/**
 * The text to dial for what [cleanCode] left, or null when there is no code in it.
 * Talk around the code goes along: the native side takes the last `ilv1:` that opens.
 */
fun dialText(clean: String): String? = clean.takeIf { it.contains(CODE_SCHEME, ignoreCase = true) }

/** How a stream that stopped is handled. */
enum class StreamEnd(val cause: String? = null) {
    Ended,
    LinkLost("A conexão caiu. Tentando de novo."),
    PathLost("A ligação direta caiu. Tentando de novo."),
}

/** A dropped link or a lost direct path is worth dialing again, a broadcast that ended is not. Null while it plays. */
fun streamEnd(status: Status, relayLost: Boolean): StreamEnd? = when {
    status.lost -> StreamEnd.LinkLost
    status.ended -> StreamEnd.Ended
    relayLost -> StreamEnd.PathLost
    else -> null
}

private const val LINK_LOST = "A transmissão parou: ela terminou ou a conexão caiu."
private const val CONNECT_FAILED = "Não foi possível conectar. Tente de novo."

/** The alert when dialing ends without a session. A code that already worked is never called invalid. */
fun failureText(reason: String?, reconnecting: Boolean): String = when {
    !reconnecting -> reason ?: CONNECT_FAILED
    reason == null || reason == BAD_CODE -> LINK_LOST
    else -> reason
}

/**
 * Whether another try follows one that failed for [reason], [elapsedMs] after the drop.
 *
 * A session that dies before the announce also reads as a refused code, so only
 * two in a row, [previous] and this one, end the reconnection.
 */
fun shouldRetry(reason: String?, previous: String?, elapsedMs: Long): Boolean =
    !(reason == BAD_CODE && previous == BAD_CODE) && elapsedMs + RETRY_EVERY_MS < RECONNECT_FOR_MS

/**
 * Whether pulling the headphones out puts the volume at 0: only with a session open ([handle]) or one being
 * dialled. With the stream over, the next one must not start silent.
 */
fun mutesOnUnplug(volume: Int, handle: Long, connecting: Boolean): Boolean =
    volume != 0 && (handle != 0L || connecting)

/** Which screen the app is showing. */
sealed interface Screen {
    /** The sign and the code field. */
    data object Code : Screen

    /** Video, full screen, with the strip. */
    data object Watch : Screen
}

/**
 * The Android surface the native render loop draws into.
 *
 * The render loop runs off the main thread and the surface comes and goes with
 * the view, so every field is read across threads.
 */
class RenderTarget {
    @Volatile
    var holder: SurfaceHolder? = null

    @Volatile
    var width: Int = 0

    @Volatile
    var height: Int = 0

    /**
     * Bumped by every `surfaceCreated`. The SurfaceView hands back the same
     * `Surface` object for its whole life, so a destroy and create inside one
     * poll of the render loop is only visible through this number.
     */
    @Volatile
    var generation: Int = 0
}

/**
 * Owns the native session and the render loop.
 *
 * The composables read the observable properties and call the actions; nothing
 * about the UI reaches into JNI directly.
 */
class SessionController(
    private val context: Context,
    private val scope: CoroutineScope,
) {
    companion object {
        private const val TAG = "MkvLive"

        /** How often the render loop asks the native side for the status. */
        private const val STATUS_EVERY_MS = 500L

        /** How long in a row the stream may run over the relay before it is stopped. */
        private const val RELAY_TOLERANCE_MS = 3_000L

        /** No new frame for this long: the strip says how long the picture has been frozen. */
        private const val STALL_AFTER_MS = 3_000L

        private const val ENDED = "A transmissão terminou."
        private const val VIDEO_FAILED = "Não foi possível iniciar o vídeo."
        private const val EMPTY_CODE = "Cole o código de quem está transmitindo."

        /**
         * Connect attempt numbers. Process-wide and only growing: the native
         * side prunes its error entries by `attempt - 8`.
         */
        private val attempts = AtomicLong()
        private fun nextAttempt() = attempts.incrementAndGet()

        private fun nowMs() = System.nanoTime() / 1_000_000
    }

    var screen by mutableStateOf<Screen>(Screen.Code)
        private set

    /** True from Assistir until the first answer: the sign reads CONECTANDO. */
    var connecting by mutableStateOf(false)
        private set

    /** Why [connecting] is dialing again, null on a first connect. */
    var dropCause by mutableStateOf<String?>(null)
        private set

    /** True while dialing again after a drop: the sign reads RECONECTANDO. */
    val reconnecting get() = dropCause != null

    /** Ends a reconnection at its time limit. */
    private var deadline: Job? = null

    /** Why the last reconnection try failed. */
    private var lastReason: String? = null

    /** The code field, as [cleanCode] leaves it. */
    var codeDraft by mutableStateOf("")

    /** A message held until the person sees it: a failure, or the end of the stream. */
    var notice by mutableStateOf<String?>(null)

    /** Video renditions the broadcast offers, best first. */
    var renditions by mutableStateOf<List<String>>(emptyList())
        private set

    /** The rendition the person pinned, or null for Auto. */
    var chosen by mutableStateOf<String?>(null)
        private set

    /** The rendition the player is actually drawing, null until video arrives. */
    var current by mutableStateOf<String?>(null)
        private set

    /** Ping of the direct path in ms, null while there is no reading or the path is relayed. */
    var pingMs by mutableStateOf<Long?>(null)
        private set

    /** Seconds the picture has been frozen, null while frames arrive. */
    var stalledSecs by mutableStateOf<Long?>(null)
        private set

    /** True when the picture plays but nothing can be heard. */
    var silent by mutableStateOf(false)
        private set

    /** True when there is sound to play and the player could not play it. */
    var soundFailed by mutableStateOf(false)
        private set

    /** True when the player could not play the video. */
    var videoFailed by mutableStateOf(false)
        private set

    /** True after unplugging headphones put the volume at 0, until the volume moves. */
    var unplugged by mutableStateOf(false)
        private set

    /** Playback volume, 0 to 100 %, kept from one stream to the next. */
    var volume by mutableStateOf(100)
        private set

    /** One player call at a time, so a fast drag or two quick picks end on the last value. */
    private val playerDispatcher = Dispatchers.IO.limitedParallelism(1)

    val renderTarget = RenderTarget()

    /** The code of the last Assistir, dialled again after a drop. */
    private var code = ""

    /** When the stream went onto the relay, in ms of `System.nanoTime`; touched only by the render loop. */
    private var relayedSince: Long? = null

    @Volatile
    private var sessionHandle: Long = 0
    private var renderJob: Job? = null

    /** The one connect attempt whose answer still counts; Main thread only. Every Assistir and every stop replaces it. */
    private var attempt = 0L

    // -- actions ------------------------------------------------------

    /** Puts the clipboard text in the code field. */
    fun paste() {
        val clipboard = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        val text = clipboard.primaryClip?.takeIf { it.itemCount > 0 }
            ?.getItemAt(0)?.text?.toString()
        if (text.isNullOrBlank()) {
            notice = "A área de transferência está vazia."
            return
        }
        typeCode(text)
    }

    /** Takes what was typed or pasted into the code field. */
    fun typeCode(text: String) {
        val clean = cleanCode(text)
        if (clean == null) {
            // The field must not keep an older code for Assistir to dial.
            codeDraft = ""
            notice = BAD_CODE
            return
        }
        codeDraft = clean
        notice = null
    }

    /** Connects to the broadcast the code names and plays it full screen. */
    fun watch() {
        if (codeDraft.isEmpty()) {
            notice = EMPTY_CODE
            return
        }
        code = dialText(codeDraft) ?: run {
            notice = BAD_CODE
            return
        }
        connect(droppedAt = null, cause = null, pinned = null)
    }

    /** Dials the same code again after the link dropped, keeping the pinned quality. */
    private fun reconnect(cause: String?) {
        val pinned = chosen
        stop()
        connect(droppedAt = nowMs(), cause = cause, pinned = pinned)
    }

    /**
     * Dials [code]. With [droppedAt] it is a reconnection, tried again until it
     * works, the code is refused twice in a row or a minute passed; [cause] is what the screen
     * says meanwhile and [pinned] the quality to bring back.
     */
    private fun connect(droppedAt: Long?, cause: String?, pinned: String?) {
        notice = null
        connecting = true
        dropCause = cause
        lastReason = null
        if (droppedAt != null) {
            deadline = scope.launch(Dispatchers.Main) {
                delay(RECONNECT_FOR_MS)
                // A try still running is cancelled, as with Cancelar.
                stop(failureText(lastReason, reconnecting = true))
            }
        }
        val dialled = code
        val first = nextAttempt()
        attempt = first
        scope.launch(Dispatchers.IO) {
            // Here, not in onCreate: this loads the native library, which would hold the first screen.
            IrohBridge.init(context.applicationContext)
            var mine = first
            while (true) {
                val handle = IrohBridge.connect(dialled, mine, volume)
                if (handle != 0L) IrohBridge.setVolume(handle, volume)
                // Read even when stale: reading removes the native entry.
                val reason = if (handle == 0L) IrohBridge.getConnectError(mine) else null
                // NonCancellable: if the activity is destroyed while connecting, the
                // handle still has to reach the check below, or it would leak.
                mine = withContext(NonCancellable + Dispatchers.Main) {
                    answered(mine, handle, reason, droppedAt, pinned)
                } ?: return@launch
                delay(RETRY_EVERY_MS)
                // Cancelled or stopped during the wait: nothing keeps dialing.
                if (withContext(Dispatchers.Main) { mine != attempt }) return@launch
            }
        }
    }

    /** Takes the answer of connect attempt [mine], on Main. Returns the number of the next try, or null when there is none. */
    private fun answered(mine: Long, handle: Long, reason: String?, droppedAt: Long?, pinned: String?): Long? {
        if (mine != attempt) {
            // Cancelled while connecting: nobody wants this session. The
            // native abort can lose the race with completion, so the
            // handle may be non-zero; release ignores 0.
            release(null, handle)
            return null
        }
        if (handle == 0L && droppedAt != null && shouldRetry(reason, lastReason, nowMs() - droppedAt)) {
            lastReason = reason
            return nextAttempt().also { attempt = it }
        }
        deadline?.cancel()
        connecting = false
        dropCause = null
        if (handle == 0L) {
            notice = failureText(reason, reconnecting = droppedAt != null)
            return null
        }
        sessionHandle = handle
        // Again: the volume can have changed (headphones pulled) after the connect thread applied it.
        changeVolume(volume)
        if (pinned != null) selectRendition(pinned)
        screen = Screen.Watch
        startRenderLoop()
        return null
    }

    /** The phone moved to another network. Called on the system's connectivity thread. */
    fun networkChanged() {
        IrohBridge.networkChanged(sessionHandle)
    }

    /** Tears the session down and returns to the code screen. */
    fun stop(message: String? = null) {
        cancelPending()
        deadline?.cancel()
        connecting = false
        dropCause = null
        val handle = sessionHandle
        val job = renderJob
        renderJob = null
        renditions = emptyList()
        chosen = null
        current = null
        pingMs = null
        stalledSecs = null
        silent = false
        soundFailed = false
        videoFailed = false
        if (message != null) notice = message
        screen = Screen.Code
        // Zeroed here on Main, not later on IO: a quick Assistir after Parar
        // must not have its new handle wiped by this stop.
        sessionHandle = 0
        release(job, handle)
    }

    /** Makes the pending connect stale and aborts its native task, which does not block. */
    private fun cancelPending() {
        attempt = nextAttempt()
        if (connecting) IrohBridge.cancelConnect(attempt)
    }

    /**
     * Stops the render loop, then frees the native session, off the main thread.
     *
     * The render loop borrows the native session, so it has to be off the
     * handle before `disconnect` frees it. `disconnect` blocks on the endpoint
     * shutdown, so it never runs on Main. It runs on a process-level scope so
     * that it finishes even when the activity's scope is already cancelled.
     */
    @OptIn(DelicateCoroutinesApi::class)
    private fun release(job: Job?, handle: Long) {
        GlobalScope.launch(Dispatchers.IO + NonCancellable) {
            job?.cancelAndJoin()
            if (handle != 0L) {
                IrohBridge.disconnect(handle)
            }
        }
    }

    /** Pins a rendition, or returns to Auto with null. */
    fun selectRendition(name: String?) {
        val handle = sessionHandle
        if (handle == 0L) return
        chosen = name
        scope.launch(playerDispatcher) { IrohBridge.switchRendition(handle, name.orEmpty()) }
    }

    /** Moves the volume bar and applies it to the running stream. */
    fun changeVolume(percent: Int) {
        if (percent != volume) unplugged = false
        volume = percent
        val handle = sessionHandle
        if (handle == 0L) return
        scope.launch(playerDispatcher) { IrohBridge.setVolume(handle, percent) }
    }

    /** Headphones pulled out: the volume goes to 0, and the strip says why. */
    fun muteForUnplug() {
        if (!mutesOnUnplug(volume, sessionHandle, connecting)) return
        changeVolume(0)
        unplugged = true
    }

    /** Frees everything the activity owns. Call from `onDestroy`. */
    fun dispose() {
        cancelPending()
        connecting = false
        val job = renderJob
        renderJob = null
        val handle = sessionHandle
        sessionHandle = 0
        release(job, handle)
    }

    // -- render loop --------------------------------------------------

    /**
     * Polls the native renderer, which owns the EGL context and draws straight
     * into the surface. Kotlin only supplies the surface and its size.
     *
     * The loop gets a thread of its own rather than a slice of
     * `Dispatchers.Default`. An EGL context belongs to the thread it was made
     * current on, and every `delay` in the loop is a point where a pooled
     * dispatcher could resume the coroutine somewhere else; on the emulator's
     * EGL that ends in a segfault inside `eglSwapBuffers`.
     */
    private fun startRenderLoop() {
        val dispatcher = Executors.newSingleThreadExecutor { runnable ->
            Thread(runnable, "mkv-live-render")
        }.asCoroutineDispatcher()
        val job = scope.launch(dispatcher) {
            val handle = sessionHandle
            if (handle == 0L) return@launch

            // The surface goes away when the app is backgrounded and comes
            // back as a new one, so the loop attaches to whichever surface is
            // current rather than to the one it started with.
            var attached: Surface? = null
            var attachedGeneration = -1
            var lastStatus = 0L
            relayedSince = null
            try {
                while (isActive && sessionHandle == handle) {
                    // Before the surface check: backgrounded, the relay and ended rules must still run.
                    val now = nowMs()
                    if (now - lastStatus >= STATUS_EVERY_MS) {
                        lastStatus = now
                        refreshStatus(handle)
                    }

                    // Read before the surface: a surface made after this read is seen as new next turn.
                    val generation = renderTarget.generation
                    val holder = renderTarget.holder
                    val surface = holder?.surface?.takeIf { it.isValid }
                    if (surface == null) {
                        if (attached != null) {
                            IrohBridge.teardownSurface(handle)
                            attached = null
                        }
                        delay(50L)
                        continue
                    }
                    if (surface !== attached || generation != attachedGeneration) {
                        if (attached != null) IrohBridge.teardownSurface(handle)
                        attached = null
                        if (!IrohBridge.initSurface(handle, surface)) {
                            // The surface may have died, or been made again, since it was read: go for the next one.
                            if (!surface.isValid || renderTarget.holder !== holder || renderTarget.generation != generation) continue
                            Log.e(TAG, "initSurface failed")
                            stopIfCurrent(handle, VIDEO_FAILED)
                            return@launch
                        }
                        attached = surface
                        attachedGeneration = generation
                        Log.i(TAG, "render surface attached")
                    }

                    when (IrohBridge.renderNextFrame(handle, renderTarget.width, renderTarget.height)) {
                        IrohBridge.RENDER_DREW -> Unit
                        IrohBridge.RENDER_FAILED -> delay(16L)
                        IrohBridge.RENDER_REINIT -> {
                            // The next turn inits a new renderer on the same surface.
                            IrohBridge.teardownSurface(handle)
                            attached = null
                            delay(50L)
                        }
                        IrohBridge.RENDER_BROKEN -> {
                            Log.e(TAG, "video draw failed")
                            stopIfCurrent(handle, VIDEO_FAILED)
                            return@launch
                        }
                        // Idle: sleeps until the next picture, at most one 30 fps period, so the surface is still looked at.
                        else -> IrohBridge.awaitFrame(handle, 33)
                    }
                }
            } finally {
                if (attached != null) {
                    IrohBridge.teardownSurface(handle)
                }
            }
        }
        renderJob = job
        job.invokeOnCompletion { dispatcher.close() }
    }

    /** Stops the session on Main, unless it already ended or was replaced. Safe from the render thread. */
    private fun stopIfCurrent(handle: Long, message: String) {
        scope.launch(Dispatchers.Main) {
            if (sessionHandle == handle) stop(message)
        }
    }

    /** Reads the native status and posts it to Main; the render loop never waits for Main. */
    private fun refreshStatus(handle: Long) {
        val status = parseStatus(IrohBridge.getStatusLine(handle))
        val raw = IrohBridge.getRenditions(handle)
        val names = if (raw.isBlank()) emptyList() else raw.split("\n")
        val now = nowMs()
        // Only a run of relayed readings counts: a direct one, or none yet, resets it.
        relayedSince = if (status.relayed) relayedSince ?: now else null
        val relayLost = relayedSince?.let { now - it >= RELAY_TOLERANCE_MS } == true
        val stalled = if (status.idleMs >= STALL_AFTER_MS) status.idleMs / 1000 else null
        scope.launch(Dispatchers.Main) {
            if (sessionHandle != handle) return@launch
            when (val end = streamEnd(status, relayLost)) {
                StreamEnd.Ended -> return@launch stop(ENDED)
                StreamEnd.LinkLost, StreamEnd.PathLost -> return@launch reconnect(end.cause)
                null -> Unit
            }
            if (status.pingMs != pingMs) pingMs = status.pingMs
            if (names != renditions) renditions = names
            if (status.rendition != current) current = status.rendition
            if (status.muted != silent) silent = status.muted
            if (status.soundFailed != soundFailed) soundFailed = status.soundFailed
            if (status.videoFailed != videoFailed) videoFailed = status.videoFailed
            if (stalled != stalledSecs) stalledSecs = stalled
        }
    }
}
