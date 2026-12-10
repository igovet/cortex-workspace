package __PACKAGE__

import android.graphics.Color
import android.os.Bundle
import android.view.View
import android.webkit.JavascriptInterface
import android.webkit.WebView
import androidx.activity.enableEdgeToEdge
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat

// The build script installs this file over the generated activity (the Android project itself is
// generated on every build and never kept).
class MainActivity : TauriActivity() {
  private var webView: WebView? = null
  private var insetsScript: String = ""

  /** What the page can ask of the system bars: its own colour behind them and the matching icon contrast. */
  inner class Bars {
    @JavascriptInterface
    fun set(color: String, lightBackground: Boolean) {
      val parsed = try { Color.parseColor(color) } catch (_: IllegalArgumentException) { return }
      runOnUiThread {
        window.decorView.setBackgroundColor(parsed)
        val controller = WindowCompat.getInsetsController(window, window.decorView)
        controller.isAppearanceLightStatusBars = lightBackground
        controller.isAppearanceLightNavigationBars = lightBackground
      }
    }

    /** The page asks for the sizes again once it has loaded (the first report can come before it exists). */
    @JavascriptInterface
    fun insets() {
      runOnUiThread { webView?.evaluateJavascript(insetsScript, null) }
    }
  }

  override fun onWebViewCreate(webView: WebView) {
    this.webView = webView
    webView.addJavascriptInterface(Bars(), "CortexBars")
    // The page is laid out for a 100 % text size. The system font size still counts, at half strength, so the
    // interface neither shrinks below what the reader chose nor applies the whole system scale on top of its own.
    val scale = resources.configuration.fontScale
    webView.settings.textZoom = (100 + (scale - 1f) * 50f).toInt().coerceIn(100, 130)
  }

  override fun onCreate(savedInstanceState: Bundle?) {
    enableEdgeToEdge()
    super.onCreate(savedInstanceState)
    // The page draws behind the status and navigation bars (edge to edge) and pads itself by the sizes it is
    // told here (--sys-top, --sys-bottom, ... in CSS pixels). Only the on-screen keyboard shrinks the view.
    val content = findViewById<View>(android.R.id.content)
    ViewCompat.setOnApplyWindowInsetsListener(content) { view, insets ->
      val bars = insets.getInsets(WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout())
      val ime = insets.getInsets(WindowInsetsCompat.Type.ime())
      val keyboard = ime.bottom > bars.bottom
      view.setPadding(0, 0, 0, if (keyboard) ime.bottom else 0)
      val density = resources.displayMetrics.density
      fun px(v: Int) = String.format(java.util.Locale.ROOT, "%.1fpx", v / density)
      insetsScript = "(function(){var s=document.documentElement.style;" +
        "s.setProperty('--sys-top','" + px(bars.top) + "');s.setProperty('--sys-left','" + px(bars.left) + "');" +
        "s.setProperty('--sys-right','" + px(bars.right) + "');s.setProperty('--sys-bottom','" + px(if (keyboard) 0 else bars.bottom) + "');})()"
      webView?.evaluateJavascript(insetsScript, null)
      WindowInsetsCompat.CONSUMED
    }
    ViewCompat.requestApplyInsets(content)
  }
}
