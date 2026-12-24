package io.github.sagarmohansingh02cloud.toss

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Color
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.view.View
import android.webkit.WebView
import android.widget.Toast
import androidx.activity.addCallback
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.content.IntentCompat
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import java.lang.ref.WeakReference
import kotlin.concurrent.thread

class MainActivity : TauriActivity() {
    var visible = false
        private set
    private var web: WebView? = null
    /** Who the picker was opened for. Android may restart Toss while the picker is in front. */
    private var whom = ""

    private val files = registerForActivityResult(ActivityResultContracts.OpenMultipleDocuments()) { take(whom, it) }
    private val folder = registerForActivityResult(ActivityResultContracts.OpenDocumentTree()) { take(whom, listOfNotNull(it)) }
    private val notices = registerForActivityResult(ActivityResultContracts.RequestPermission()) {}

    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge()
        whom = savedInstanceState?.getString("whom") ?: ""
        Bridge.window = WeakReference(this)
        super.onCreate(savedInstanceState)
        // Only now can the engine ask Android which name servers the network has.
        Bridge.begin(this)
        roomForBars()
        // Closes what is open in the page. On the first page Toss only steps back, so it is there again at once.
        onBackPressedDispatcher.addCallback(this) {
            val page = web
            if (page == null) moveTaskToBack(true)
            else page.evaluateJavascript("window.back?.() ?? false") { if (it != "true") moveTaskToBack(true) }
        }
        if (savedInstanceState == null) shared(intent)
    }

    /** Keeps the page clear of the clock, the gesture bar and the keyboard. */
    private fun roomForBars() {
        val all = WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout() or WindowInsetsCompat.Type.ime()
        ViewCompat.setOnApplyWindowInsetsListener(findViewById<View>(android.R.id.content)) { v, insets ->
            insets.getInsets(all).let { v.setPadding(it.left, it.top, it.right, it.bottom) }
            WindowInsetsCompat.CONSUMED
        }
    }

    override fun onWebViewCreate(webView: WebView) { web = webView }
    override fun onSaveInstanceState(outState: Bundle) { super.onSaveInstanceState(outState); outState.putString("whom", whom) }
    override fun onNewIntent(intent: Intent) { super.onNewIntent(intent); shared(intent) }
    override fun onStart() { super.onStart(); visible = true; Bridge.window = WeakReference(this); Bridge.shown(true) }
    override fun onStop() { visible = false; Bridge.shown(false); super.onStop() }

    fun pick(to: String, wantsFolder: Boolean) {
        whom = to
        Bridge.picking = true
        if (wantsFolder) folder.launch(null) else files.launch(arrayOf("*/*"))
    }

    private fun shared(intent: Intent) {
        val uris = when (intent.action) {
            Intent.ACTION_SEND -> listOfNotNull(IntentCompat.getParcelableExtra(intent, Intent.EXTRA_STREAM, Uri::class.java))
            Intent.ACTION_SEND_MULTIPLE -> IntentCompat.getParcelableArrayListExtra(intent, Intent.EXTRA_STREAM, Uri::class.java).orEmpty()
            else -> return
        }
        // Another app must not be able to make Toss send Toss's own files, such as its key.
        val files = uris.filter { it.scheme == "content" && it.authority?.startsWith(packageName) != true }
        if (files.isEmpty()) Toast.makeText(this, "Toss sends files, and there is none in this.", Toast.LENGTH_LONG).show()
        take("", files)
    }

    private fun take(to: String, uris: List<Uri>) {
        Bridge.picking = false
        if (uris.isEmpty()) return
        thread {
            // Works for the picker, so files that wait survive a restart. The share sheet doesn't offer it.
            for (u in uris) runCatching { contentResolver.takePersistableUriPermission(u, Intent.FLAG_GRANT_READ_URI_PERMISSION) }
            Native.picked(to, Bridge.items(uris))
        }
    }

    /** The page decides between white and black, and what is around it follows. */
    fun wear(dark: Boolean) {
        window.decorView.setBackgroundColor(if (dark) Color.BLACK else Color.WHITE)
        WindowCompat.getInsetsController(window, window.decorView).run {
            isAppearanceLightStatusBars = !dark
            isAppearanceLightNavigationBars = !dark
        }
    }

    /** Asked once, when the first transfer starts, so it can be watched from other apps. */
    fun askForNotices() {
        val asked = getPreferences(MODE_PRIVATE)
        if (Build.VERSION.SDK_INT < 33 || asked.getBoolean("notices", false)) return
        asked.edit().putBoolean("notices", true).apply()
        if (checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) {
            notices.launch(Manifest.permission.POST_NOTIFICATIONS)
        }
    }
}
