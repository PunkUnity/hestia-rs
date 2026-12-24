package t.rot;
import android.app.Activity; import android.graphics.*; import android.os.*; import android.view.*; import com.mroz59.hestia.HestiaHelper;
// Takes the window's surface like NativeActivity does.
public class Main extends Activity implements SurfaceHolder.Callback2 {
  protected void onCreate(Bundle b) { super.onCreate(b); getWindow().takeSurface(this); setContentView(new View(this));
    new Handler(Looper.getMainLooper()).postDelayed(() -> { HestiaHelper.setStreamMode(this, true, 0); HestiaHelper.setDirectVideo(this, true, 2992, 1344, 60, 0); }, 3000); }
  void clear(SurfaceHolder h) { Canvas c = h.lockCanvas(); if (c != null) { c.drawColor(0, PorterDuff.Mode.CLEAR); h.unlockCanvasAndPost(c); } }
  public void surfaceCreated(SurfaceHolder h) { clear(h); } public void surfaceChanged(SurfaceHolder h, int f, int w, int e) { clear(h); }
  public void surfaceRedrawNeeded(SurfaceHolder h) { clear(h); } public void surfaceDestroyed(SurfaceHolder h) {}
}
