package com.mroz59.hestia.rs;

import android.app.KeyguardManager;
import android.app.NativeActivity;
import android.app.PictureInPictureParams;
import android.content.ActivityNotFoundException;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.content.res.Configuration;
import android.os.Build;
import android.os.Bundle;
import android.os.PowerManager;
import android.os.SystemClock;
import android.util.Log;
import android.util.Rational;
import android.view.InputDevice;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.PointerIcon;
import android.view.View;
import android.view.WindowManager;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;

/** Bridges PiP, the theme file picker and debug-only input dispatch to Rust. */
public final class HestiaActivity extends NativeActivity {
    private static final Rational DEFAULT_ASPECT = new Rational(16, 9);
    private static final int OPEN_THEME_PACK = 941;
    private int themePackLimit;
    private Rational aspect = DEFAULT_ASPECT;
    private boolean streaming;
    private boolean resumed;
    // Kept through a possible mode-changed(false) callback during dismissal.
    private boolean pipSession;

    @Override
    protected void onCreate(Bundle state) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            // Slint takes the cutout's inset from the window metrics, which
            // are for a window that covers the cutout. By default Android
            // moves the window beside it in landscape, and the pages would
            // leave room for it twice. Slint does not see the cutout on
            // Android 9 and 10, so the default is right there.
            WindowManager.LayoutParams attrs = getWindow().getAttributes();
            attrs.layoutInDisplayCutoutMode =
                    WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_ALWAYS;
            getWindow().setAttributes(attrs);
        }
        super.onCreate(state);
    }

    // Registered by Rust before enabling the offline tester. The native
    // queue remains a fallback for events that bypass Activity dispatch.
    private volatile boolean controllerTesterEnabled;
    private native boolean nativeControllerTesterKey(int deviceId, int source, int scanCode,
            int keyCode, int action, boolean repeat, long eventTimeMs, long arrivalMs);
    private native boolean nativeControllerTesterMotion(int deviceId, int source, int action,
            boolean historical, long eventTimeMs, long arrivalMs,
            float x, float y, float z, float rz, float rx, float ry,
            float lt, float rt, float brake, float gas, float hatX, float hatY);

    private native boolean nativeControllerTesterPointer(int deviceId, int source, int action,
            int buttons, float x, float y);

    @SuppressWarnings("unused") // Called from Rust through JNI.
    private void setControllerTesterEnabled(boolean enabled) {
        controllerTesterEnabled = enabled;
        runOnUiThread(this::updateControllerTesterDispatch);
    }

    private volatile boolean controllerTesterUnbufferedRequested;

    private void updateControllerTesterDispatch() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            View decor = getWindow().getDecorView();
            if (decor.isAttachedToWindow()) {
                boolean enabled = controllerTesterEnabled && hasWindowFocus();
                decor.requestUnbufferedDispatch(enabled
                        ? InputDevice.SOURCE_CLASS_JOYSTICK | InputDevice.SOURCE_CLASS_BUTTON
                        : InputDevice.SOURCE_CLASS_NONE);
                controllerTesterUnbufferedRequested = enabled;
            } else {
                controllerTesterUnbufferedRequested = false;
            }
        }
    }

    @SuppressWarnings("unused") // Queried by the debug report, not on the input path.
    private String controllerTesterDispatchStatus() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) return "unsupported (Android < 11)";
        return controllerTesterUnbufferedRequested ? "requested (effect not verified)" : "not requested";
    }

    @Override
    public void onWindowFocusChanged(boolean focused) {
        super.onWindowFocusChanged(focused);
        if (controllerTesterEnabled || controllerTesterUnbufferedRequested) {
            updateControllerTesterDispatch();
        }
    }

    @Override
    public boolean dispatchKeyEvent(KeyEvent event) {
        if (controllerTesterEnabled && nativeControllerTesterKey(event.getDeviceId(), event.getSource(),
                event.getScanCode(), event.getKeyCode(), event.getAction(), event.getRepeatCount() > 0,
                event.getEventTime(), SystemClock.uptimeMillis())) return true;
        return super.dispatchKeyEvent(event);
    }

    @Override
    public boolean dispatchGenericMotionEvent(MotionEvent event) {
        if (controllerTesterEnabled) {
            if (event.isFromSource(InputDevice.SOURCE_JOYSTICK)
                    && event.getActionMasked() == MotionEvent.ACTION_MOVE && event.getPointerCount() > 0) {
                long arrival = SystemClock.uptimeMillis();
                for (int i = 0; i < event.getHistorySize(); i++) {
                    controllerTesterMotionSample(event, i, arrival);
                }
                if (controllerTesterMotionSample(event, -1, arrival)) return true;
            } else if (controllerTesterPointer(event)) {
                return true;
            }
        }
        return super.dispatchGenericMotionEvent(event);
    }

    @Override
    public boolean dispatchTouchEvent(MotionEvent event) {
        // Android can deliver a touchpad's mouse click here and its hover in generic dispatch.
        if (controllerTesterEnabled && controllerTesterPointer(event)) return true;
        return super.dispatchTouchEvent(event);
    }

    private boolean controllerTesterPointer(MotionEvent event) {
        return (event.isFromSource(InputDevice.SOURCE_MOUSE) || event.isFromSource(InputDevice.SOURCE_TOUCHPAD))
                && event.getPointerCount() > 0 && nativeControllerTesterPointer(event.getDeviceId(),
                    event.getSource(), event.getActionMasked(), event.getButtonState(), event.getX(), event.getY());
    }

    private boolean controllerTesterMotionSample(MotionEvent event, int history, long arrival) {
        boolean historical = history >= 0;
        long time = historical ? event.getHistoricalEventTime(history) : event.getEventTime();
        return nativeControllerTesterMotion(event.getDeviceId(), event.getSource(),
                event.getActionMasked(), historical, time, arrival,
                controllerTesterAxis(event, MotionEvent.AXIS_X, history),
                controllerTesterAxis(event, MotionEvent.AXIS_Y, history),
                controllerTesterAxis(event, MotionEvent.AXIS_Z, history),
                controllerTesterAxis(event, MotionEvent.AXIS_RZ, history),
                controllerTesterAxis(event, MotionEvent.AXIS_RX, history),
                controllerTesterAxis(event, MotionEvent.AXIS_RY, history),
                controllerTesterAxis(event, MotionEvent.AXIS_LTRIGGER, history),
                controllerTesterAxis(event, MotionEvent.AXIS_RTRIGGER, history),
                controllerTesterAxis(event, MotionEvent.AXIS_BRAKE, history),
                controllerTesterAxis(event, MotionEvent.AXIS_GAS, history),
                controllerTesterAxis(event, MotionEvent.AXIS_HAT_X, history),
                controllerTesterAxis(event, MotionEvent.AXIS_HAT_Y, history));
    }

    private static float controllerTesterAxis(MotionEvent event, int axis, int history) {
        return history >= 0 ? event.getHistoricalAxisValue(axis, history) : event.getAxisValue(axis);
    }

    // Registered by Rust before enabling PiP.
    private native void onNativePictureInPictureChanged(boolean inPip, boolean dismissed);
    private native void onNativeThemePack(byte[] zip, String error);

    /**
     * Cursor mode: hides or restores the system pointer while the client
     * draws the host's cursor itself, so only one cursor is ever visible.
     * TYPE_NULL asks the platform not to draw a pointer icon; it is
     * deprecated on API 35+ but still honored, and no shipping Android TV
     * release is that new.
     */
    @SuppressWarnings({"unused", "deprecation"}) // JNI-called; TYPE_NULL is deprecated but honored.
    private void setPointerHidden(boolean hidden) {
        runOnUiThread(() -> {
            if (isFinishing() || isDestroyed() || getWindow() == null) {
                return;
            }
            View decor = getWindow().getDecorView();
            if (hidden) {
                decor.setPointerIcon(PointerIcon.getSystemIcon(this, PointerIcon.TYPE_NULL));
            } else {
                decor.setPointerIcon(null);
            }
        });
    }

    @SuppressWarnings("unused") // Called through JNI on the native UI thread.
    private void openThemePack(int maxBytes) {
        runOnUiThread(() -> {
            if (isFinishing() || isDestroyed()) {
                onNativeThemePack(null, "The current window cannot open a file picker.");
                return;
            }
            themePackLimit = maxBytes;
            Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT);
            intent.addCategory(Intent.CATEGORY_OPENABLE);
            intent.setType("*/*");
            intent.putExtra(Intent.EXTRA_MIME_TYPES, new String[] {
                    "application/zip", "application/x-zip-compressed", "application/octet-stream"
            });
            try {
                startActivityForResult(intent, OPEN_THEME_PACK);
            } catch (ActivityNotFoundException | SecurityException e) {
                onNativeThemePack(null, "This device could not open a document picker.");
            }
        });
    }

    @Override
    protected void onActivityResult(int request, int result, Intent data) {
        super.onActivityResult(request, result, data);
        if (request != OPEN_THEME_PACK) {
            return;
        }
        if (result != RESULT_OK || data == null || data.getData() == null) {
            onNativeThemePack(null, null);
            return;
        }
        final int limit = themePackLimit;
        new Thread(() -> {
            try (InputStream input = getContentResolver().openInputStream(data.getData())) {
                if (input == null) {
                    throw new IOException("The document provider returned no stream");
                }
                ByteArrayOutputStream bytes = new ByteArrayOutputStream();
                byte[] buffer = new byte[8192];
                int count;
                while ((count = input.read(buffer)) != -1) {
                    if (bytes.size() + count > limit) {
                        onNativeThemePack(null, "Theme pack is larger than 256 KB.");
                        return;
                    }
                    bytes.write(buffer, 0, count);
                }
                onNativeThemePack(bytes.toByteArray(), null);
            } catch (IOException | SecurityException e) {
                Log.w("hestia", "Unable to read a theme pack", e);
                onNativeThemePack(null, "Could not read the selected theme pack.");
            }
        }, "hestia-theme-pack").start();
    }

    @SuppressWarnings("unused") // Called through JNI on the native UI thread.
    private void setStreamPictureInPicture(boolean active, float videoAspect) {
        runOnUiThread(() -> {
            if (isFinishing() || isDestroyed()
                    || !getPackageManager().hasSystemFeature(PackageManager.FEATURE_PICTURE_IN_PICTURE)
                    || (getResources().getConfiguration().uiMode & Configuration.UI_MODE_TYPE_MASK)
                            == Configuration.UI_MODE_TYPE_TELEVISION) {
                return;
            }
            Rational nextAspect = active && videoAspect > 0
                    ? new Rational(Math.round(Math.max(0.42f, Math.min(2.39f, videoAspect)) * 10000), 10000)
                    : active ? aspect : DEFAULT_ASPECT;
            if (streaming == active && aspect.equals(nextAspect)) {
                return;
            }
            streaming = active;
            aspect = nextAspect;
            updatePictureInPictureParams();
            if (!active && isInPictureInPictureMode()) {
                // The stream ended while minimized. Don't leave a report or
                // host list floating over the other app.
                finish();
            }
        });
    }

    private PictureInPictureParams pictureInPictureParams() {
        PictureInPictureParams.Builder params = new PictureInPictureParams.Builder().setAspectRatio(aspect);
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            params.setAutoEnterEnabled(streaming);
        }
        return params.build();
    }

    private void updatePictureInPictureParams() {
        try {
            setPictureInPictureParams(pictureInPictureParams());
        } catch (IllegalStateException e) {
            Log.d("hestia", "This activity can no longer update picture-in-picture", e);
        }
    }

    @Override
    protected void onUserLeaveHint() {
        super.onUserLeaveHint();
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S && streaming && !isInPictureInPictureMode()) {
            try {
                enterPictureInPictureMode(pictureInPictureParams());
            } catch (IllegalStateException e) {
                Log.d("hestia", "This activity can no longer enter picture-in-picture", e);
            }
        }
    }

    @Override
    public void onPictureInPictureModeChanged(boolean inPip, Configuration config) {
        super.onPictureInPictureModeChanged(inPip, config);
        if (inPip && streaming && !pipSession) {
            pipSession = true;
            onNativePictureInPictureChanged(true, false);
        } else if (!inPip && resumed) {
            restoreFromPictureInPicture();
        }
    }

    @Override
    protected void onResume() {
        super.onResume();
        resumed = true;
        if (!isInPictureInPictureMode()) {
            restoreFromPictureInPicture();
        }
    }

    @Override
    protected void onPause() {
        resumed = false;
        super.onPause();
    }

    private void restoreFromPictureInPicture() {
        if (pipSession) {
            pipSession = false;
            onNativePictureInPictureChanged(false, false);
        }
    }

    private boolean screenLocked() {
        return !getSystemService(PowerManager.class).isInteractive()
                || getSystemService(KeyguardManager.class).isKeyguardLocked();
    }

    @Override
    protected void onStop() {
        // Expanding goes back through onResume. Removing the PiP window
        // stops the Activity, even if the platform keeps its task around.
        // So does the lock screen, which the window comes back from.
        if (!screenLocked() && (pipSession || (streaming && isInPictureInPictureMode()))) {
            pipSession = false;
            streaming = false;
            aspect = DEFAULT_ASPECT;
            updatePictureInPictureParams();
            onNativePictureInPictureChanged(false, true);
        }
        super.onStop();
    }
}
