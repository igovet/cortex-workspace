package __PACKAGE__

import android.os.Bundle
import android.view.View
import androidx.activity.enableEdgeToEdge
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat

// The build script installs this file over the generated activity (the Android project itself is
// generated on every build and never kept).
class MainActivity : TauriActivity() {
  override fun onCreate(savedInstanceState: Bundle?) {
    enableEdgeToEdge()
    super.onCreate(savedInstanceState)
    // Fit the WebView itself, including its top-layer dialogs, inside the visible system UI.
    val content = findViewById<View>(android.R.id.content)
    ViewCompat.setOnApplyWindowInsetsListener(content) { view, insets ->
      val occupied = insets.getInsets(WindowInsetsCompat.Type.systemBars() or
        WindowInsetsCompat.Type.displayCutout() or WindowInsetsCompat.Type.ime())
      view.setPadding(occupied.left, occupied.top, occupied.right, occupied.bottom)
      insets.inset(occupied.left, occupied.top, occupied.right, occupied.bottom)
    }
    ViewCompat.requestApplyInsets(content)
  }
}
