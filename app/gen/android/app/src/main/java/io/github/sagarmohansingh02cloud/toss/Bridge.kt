package io.github.sagarmohansingh02cloud.toss

import android.annotation.SuppressLint
import android.app.DownloadManager
import android.content.Context
import android.content.Intent
import android.media.MediaScannerConnection
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.Uri
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Environment
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import android.provider.DocumentsContract
import android.provider.DocumentsContract.Document
import android.provider.OpenableColumns
import android.provider.Settings
import android.system.Os
import android.system.OsConstants
import androidx.core.content.ContextCompat
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.io.FileNotFoundException
import java.lang.ref.WeakReference
import kotlin.concurrent.thread

/** The door to the engine, which is written in Rust. */
object Native {
    init { System.loadLibrary("toss_app") }
    @JvmStatic external fun start(bridge: Bridge)
    @JvmStatic external fun picked(to: String, items: String)
    @JvmStatic external fun networkChanged()
    @JvmStatic external fun stop()
}

/** Everything the engine asks of Android. The engine reads what comes back, so nothing here may throw. */
@SuppressLint("StaticFieldLeak") // The application context lives as long as the process.
object Bridge {
    private lateinit var app: Context
    private lateinit var awake: PowerManager.WakeLock
    private lateinit var multicast: WifiManager.MulticastLock
    @Volatile var window: WeakReference<MainActivity>? = null
    @Volatile var service: TossService? = null
    /** The service was asked for, but Android hasn't started it yet. */
    @Volatile private var coming = false
    @Volatile private var busy = false
    /** The system's file picker is in front, and what it gives has to find Toss again. */
    @Volatile var picking = false
    private val open get() = window?.get()?.takeIf { it.visible }
    private val main = Handler(Looper.getMainLooper())
    private val leave = Runnable { if (open == null && !busy) quit() }

    /** The engine can't see for itself on Android that the network changed. */
    private val network = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) = Native.networkChanged()
        override fun onLinkPropertiesChanged(network: Network, link: LinkProperties) = Native.networkChanged()
        override fun onLost(network: Network) = Native.networkChanged()
    }

    @Synchronized fun begin(context: Context) {
        if (::app.isInitialized) return
        app = context.applicationContext
        awake = app.getSystemService(PowerManager::class.java)
            .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "toss:moving").apply { setReferenceCounted(false) }
        multicast = app.getSystemService(WifiManager::class.java)
            .createMulticastLock("toss").apply { setReferenceCounted(false) }
        Notices.channels(app)
        Native.start(this)
        app.getSystemService(ConnectivityManager::class.java).registerDefaultNetworkCallback(network)
    }

    // ---- Coming and going ----

    /** Toss doesn't stay in the background. Out of sight it only finishes what is moving, then it ends. */
    fun shown(visible: Boolean) {
        main.removeCallbacks(leave)
        if (!visible) main.postDelayed(leave, if (picking) 10 * 60_000L else 30_000L)
        listen()
    }

    fun quit() {
        thread {
            Native.stop()
            main.post {
                service?.finish()
                window?.get()?.finishAndRemoveTask()
                // Gives the system a moment to take the window and the notification away.
                main.postDelayed({ android.os.Process.killProcess(android.os.Process.myPid()) }, 500)
            }
        }
    }

    // ---- For the engine ----

    fun about(unused: String): String = JSONObject()
        .put("home", File(app.filesDir, "toss").path)
        .put("downloads", Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS).path)
        .put("name", Settings.Global.getString(app.contentResolver, Settings.Global.DEVICE_NAME) ?: Build.MODEL)
        .toString()

    /** A descriptor the engine owns from now on. -1: gone, -2: not allowed, -3: only a stream. */
    fun open(uri: String): Int = try {
        val file = app.contentResolver.openFileDescriptor(Uri.parse(uri), "r") ?: throw FileNotFoundException()
        if (OsConstants.S_ISREG(Os.fstat(file.fileDescriptor).st_mode)) file.detachFd() else { file.close(); -3 }
    } catch (e: FileNotFoundException) { -1 } catch (e: Exception) { -2 }

    /** Everything under one picked item, as JSON. The item itself has an empty path. */
    fun list(text: String): String = try {
        val uri = Uri.parse(text)
        val out = JSONArray()
        if (DocumentsContract.isTreeUri(uri)) {
            walk(uri, DocumentsContract.getTreeDocumentId(uri), "", out)
            out.toString()
        } else {
            app.contentResolver.openFileDescriptor(uri, "r")!!.use {
                val st = Os.fstat(it.fileDescriptor)
                if (!OsConstants.S_ISREG(st.st_mode)) "stream"
                else out.put(entry("", uri, st.st_size, st.st_mtime * 1_000_000_000L)).toString()
            }
        }
    } catch (e: SecurityException) { "denied" } catch (e: Exception) { "gone" }

    private fun entry(path: String, uri: Uri, size: Long, modified: Long) = JSONObject()
        .put("path", path).put("uri", uri.toString()).put("size", size).put("modified", modified)

    private val columns = arrayOf(
        Document.COLUMN_DOCUMENT_ID, Document.COLUMN_DISPLAY_NAME, Document.COLUMN_MIME_TYPE,
        Document.COLUMN_SIZE, Document.COLUMN_LAST_MODIFIED,
    )

    private fun walk(tree: Uri, id: String, path: String, out: JSONArray) {
        out.put(JSONObject().put("path", path).put("folder", true))
        val inside = DocumentsContract.buildChildDocumentsUriUsingTree(tree, id)
        app.contentResolver.query(inside, columns, null, null, null)!!.use { c ->
            while (c.moveToNext()) {
                val name = c.getString(1).replace('/', '_')
                val at = if (path.isEmpty()) name else "$path/$name"
                if (c.getString(2) == Document.MIME_TYPE_DIR) walk(tree, c.getString(0), at, out)
                else out.put(entry(at, DocumentsContract.buildDocumentUriUsingTree(tree, c.getString(0)),
                    c.getLong(3), c.getLong(4) * 1_000_000L))
            }
        }
    }

    /** Without this, Android treats files written by path as unfinished and deletes them after a week. */
    fun publish(paths: String) {
        MediaScannerConnection.scanFile(app, paths.split('\n').toTypedArray(), null, null)
    }

    /** Gives back permissions nobody needs any more. Android keeps only 512 per app. */
    fun keepOnly(uris: String) {
        val wanted = uris.split('\n').toSet()
        for (p in app.contentResolver.persistedUriPermissions) if (p.uri.toString() !in wanted) {
            runCatching { app.contentResolver.releasePersistableUriPermission(p.uri, Intent.FLAG_GRANT_READ_URI_PERMISSION) }
        }
    }

    fun pick(to: String, folder: Boolean) {
        window?.get()?.let { it.runOnUiThread { it.pick(to, folder) } }
    }

    /** `now` is true while something moves, and through a short break. Only then a service keeps Toss going. */
    fun status(percent: Int, text: String, now: Boolean) {
        val ended = busy && !now
        busy = now
        // Runs out by itself if the engine ever hangs.
        if (now) awake.acquire(10 * 60_000L) else if (awake.isHeld) awake.release()
        listen()
        if (now) {
            Notices.moving(app, text, percent, service != null)
            val seen = open
            if (service == null && !coming && seen != null) {
                coming = runCatching { ContextCompat.startForegroundService(app, Intent(app, TossService::class.java)) }.isSuccess
                seen.runOnUiThread { seen.askForNotices() }
            }
        } else {
            // The next of several files may be a moment away, and a service can't be started from the background.
            if (ended) main.postDelayed({ if (!busy) service?.finish() }, 5_000L)
            if (ended && open == null) { main.removeCallbacks(leave); main.postDelayed(leave, 6_000L) }
        }
    }

    fun arrived(it: TossService?) { service = it; coming = false }

    /** Every multicast packet wakes the phone, so it only listens when somebody looks or something moves. */
    fun listen() {
        val need = open != null || awake.isHeld
        if (need && !multicast.isHeld) multicast.acquire() else if (!need && multicast.isHeld) multicast.release()
    }

    /** Always posted, because the person may put Toss away without having answered. */
    fun question(key: String, text: String) = Notices.question(app, key, text.substringBefore('\n'), text.substringAfter('\n'), open != null)
    fun answered(key: String) = Notices.answered(app, key)
    fun news(title: String, text: String) { if (open == null) Notices.news(app, title, text) }

    /** Opens one received file, or the system's list of downloads. */
    fun show(path: String) {
        val list = Intent(DownloadManager.ACTION_VIEW_DOWNLOADS).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        // Only the system's own list may install apps.
        if (path.isEmpty() || File(path).isDirectory || path.endsWith(".apk", ignoreCase = true)) { runCatching { app.startActivity(list) }; return }
        MediaScannerConnection.scanFile(app, arrayOf(path), null) { _, uri ->
            val view = uri?.let {
                Intent(Intent.ACTION_VIEW).setDataAndType(it, app.contentResolver.getType(it))
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_GRANT_READ_URI_PERMISSION)
            }
            if (view == null || runCatching { app.startActivity(view) }.isFailure) runCatching { app.startActivity(list) }
        }
    }

    fun share(link: String) {
        val send = Intent(Intent.ACTION_SEND).setType("text/plain").putExtra(Intent.EXTRA_TEXT, link)
        window?.get()?.let { it.runOnUiThread { it.startActivity(Intent.createChooser(send, null)) } }
    }

    fun look(value: String) {
        window?.get()?.let { it.runOnUiThread { it.wear(dark = value == "dark") } }
    }

    // ---- For the window ----

    fun items(uris: List<Uri>): String = JSONArray().apply {
        for (u in uris) put(JSONObject().put("uri", u.toString()).put("name", nameOf(u)))
    }.toString()

    private fun nameOf(uri: Uri): String {
        val at = if (DocumentsContract.isTreeUri(uri))
            DocumentsContract.buildDocumentUriUsingTree(uri, DocumentsContract.getTreeDocumentId(uri)) else uri
        return runCatching {
            app.contentResolver.query(at, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)
                ?.use { if (it.moveToFirst()) it.getString(0) else null }
        }.getOrNull() ?: uri.lastPathSegment ?: "File"
    }
}
