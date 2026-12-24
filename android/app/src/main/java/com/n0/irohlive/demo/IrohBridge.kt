package com.n0.irohlive.demo

import android.content.Context

/**
 * JNI bridge to the Rust iroh-live library.
 *
 * All methods are blocking and must be called from a background thread.
 * The native library creates a tokio runtime internally.
 */
object IrohBridge {
    init {
        System.loadLibrary("iroh_live_android")
    }

    /** Gives the native side the application context, for the phone's DNS servers. Only the first call counts. */
    external fun init(context: Context)

    /**
     * Connects to a remote broadcast using its code.
     * Call [init] first.
     *
     * [attempt] names this call and must only grow within the process: the
     * native side prunes its error entries by `attempt - 8`, and a newer call
     * aborts an older one. Returns an opaque session handle (non-zero on
     * success, 0 on failure or abort). A call that finished just before the
     * abort still returns its handle, which the caller must [disconnect] when
     * the attempt is stale. The player starts at [volume], 0 to 100 %.
     */
    external fun connect(ticket: String, attempt: Long, volume: Int): Long

    /**
     * Aborts connect [attempt] and older ones, closing what they had opened.
     * Works before the native task exists and does not block.
     */
    external fun cancelConnect(attempt: Long)

    /** Why connect [attempt] failed, in pt-BR, or null when no specific message applies. Reading it removes it. */
    external fun getConnectError(attempt: Long): String?

    /**
     * Tells the native side the phone's network changed. With handle 0 it
     * reaches the connect that is still running.
     */
    external fun networkChanged(handle: Long)

    /**
     * Creates the EGL context and GL renderer for [surface]. Returns false
     * when the video could not start.
     *
     * Call from the render thread.
     */
    external fun initSurface(handle: Long, surface: android.view.Surface): Boolean

    /** Tears down the EGL surface and context. Call from the render thread. */
    external fun teardownSurface(handle: Long)

    // What [renderNextFrame] returns, as in `status.rs`.
    const val RENDER_IDLE = 0
    const val RENDER_DREW = 1
    const val RENDER_FAILED = 2
    /** The EGL context was lost: tear the surface down and init it again. */
    const val RENDER_REINIT = 3
    /** Too many failed draws in a row. */
    const val RENDER_BROKEN = 4

    /**
     * Draws the newest frame into the surface, scaled to fit, or the last one
     * again when the surface changed. Returns one of the `RENDER_` codes.
     */
    external fun renderNextFrame(handle: Long, surfaceWidth: Int, surfaceHeight: Int): Int

    /**
     * Blocks until the player has a picture [renderNextFrame] has not taken, or
     * for [maxMs] (0 to 100) when none comes, or there is no session.
     */
    external fun awaitFrame(handle: Long, maxMs: Int)

    /** Returns the short names of the broadcast's video renditions, one per line, best first. */
    external fun getRenditions(handle: Long): String

    /** Pins the player to the rendition with the short name [renditionName], or to automatic when it is empty. */
    external fun switchRendition(handle: Long, renditionName: String)

    /** Sets the playback volume of this session, 0 to 100 %. */
    external fun setVolume(handle: Long, percent: Int)

    /**
     * Returns 6 lines (see `parseStatus`): `live`, `ended` or `lost`; the rendition on
     * screen (empty until video arrives); `direct <ms>`, `relayed` or empty;
     * `audio`, `mute` or `failed`; the ms since the last new frame; `ok` or `failed`
     * for the video. With no player: `ended`, two empty lines, `audio`, `0`, `ok`.
     */
    external fun getStatusLine(handle: Long): String

    /**
     * Asks for a signed release newer than [current]. Its version, empty when there is none or it could not be
     * asked, null when cancelled. [attempt] names the call, as in [connect], and counts apart from it.
     */
    external fun checkUpdate(current: String, attempt: Long): String?

    // What [downloadUpdate] returns, as in `status.rs`.
    const val DOWNLOAD_DONE = 0
    const val DOWNLOAD_FAILED = 1
    const val DOWNLOAD_NO_SPACE = 2

    /** Downloads the release [checkUpdate] found to [path], checked against its signed manifest. A `DOWNLOAD_` code. */
    external fun downloadUpdate(path: String, attempt: Long): Int

    /** Aborts update [attempt] and older ones. Does not block. */
    external fun cancelUpdate(attempt: Long)

    /** Disconnects and frees the session handle, which must not be used after. */
    external fun disconnect(handle: Long)
}
