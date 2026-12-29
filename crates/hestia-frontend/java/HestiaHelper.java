package com.mroz59.hestia;

import android.Manifest;
import android.app.Activity;
import android.hardware.Sensor;
import android.hardware.SensorEvent;
import android.hardware.SensorEventListener;
import android.hardware.SensorManager;
import android.hardware.display.DisplayManager;
import android.hardware.input.InputManager;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.Looper;
import org.json.JSONArray;
import android.bluetooth.BluetoothAdapter;
import android.bluetooth.BluetoothManager;
import android.content.ClipData;
import android.content.ClipDescription;
import android.content.ClipboardManager;
import android.content.Context;
import android.content.pm.ActivityInfo;
import android.content.pm.PackageManager;
import android.graphics.PixelFormat;
import android.graphics.Region;
import android.media.AudioAttributes;
import android.media.AudioDeviceInfo;
import android.media.AudioFormat;
import android.media.AudioManager;
import android.media.AudioTrack;
import android.media.MediaCodecInfo;
import android.media.MediaCodecList;
import android.net.ConnectivityManager;
import android.net.Network;
import android.net.NetworkCapabilities;
import android.net.wifi.ScanResult;
import android.net.wifi.WifiInfo;
import android.net.wifi.WifiManager;
import android.os.Build;
import android.os.PersistableBundle;
import android.os.VibrationEffect;
import android.os.Vibrator;
import android.text.InputType;
import android.util.Log;
import android.view.Display;
import android.view.Gravity;
import android.view.InputDevice;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.Surface;
import android.view.SurfaceHolder;
import android.view.SurfaceView;
import android.view.View;
import android.view.ViewGroup;
import android.view.ViewTreeObserver;
import android.view.Window;
import android.view.WindowInsets;
import android.view.WindowInsetsController;
import android.view.WindowManager;
import android.view.inputmethod.BaseInputConnection;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.InputMethodManager;
import android.widget.FrameLayout;
import java.util.HashMap;
import java.util.LinkedHashSet;
import java.util.Map;
import java.util.Set;
import org.json.JSONException;
import org.json.JSONObject;

/**
 * Hestia's Android glue that needs the UI thread or a Java class:
 * immersive landscape streaming and a soft keyboard that types straight
 * into the host (the way Artemis does it, no text box).
 *
 * Loaded at runtime from a dex embedded in the native library; the native
 * methods are registered from Rust.
 */
public final class HestiaHelper {
    private HestiaHelper() {}

    /** Text the keyboard committed (accented letters, emoji, swipe words…). */
    static native void nativeCommitText(String text);

    /** The keyboard deleted `count` characters before the cursor. */
    static native void nativeDeleteBefore(int count);

    /** The direct video surface appeared, or went away (null). */
    static native void nativeVideoSurface(Surface surface);

    static native void nativeControllerChanged(int id, boolean removed);
    private static InputManager.InputDeviceListener controllerListener;
    private static InputManager controllerManager;

    public static void watchControllers(Activity activity, boolean on) {
        activity.runOnUiThread(() -> {
            if (controllerListener != null) {
                controllerManager.unregisterInputDeviceListener(controllerListener);
                controllerListener = null;
            }
            if (!on) return;
            controllerManager = (InputManager) activity.getSystemService(Context.INPUT_SERVICE);
            controllerListener = new InputManager.InputDeviceListener() {
                private void changed(int id, boolean removed) {
                    if (controllerListener == this) nativeControllerChanged(id, removed);
                }
                public void onInputDeviceAdded(int id) { changed(id, false); }
                public void onInputDeviceChanged(int id) { changed(id, false); }
                public void onInputDeviceRemoved(int id) { changed(id, true); }
            };
            controllerManager.registerInputDeviceListener(controllerListener, new Handler(Looper.getMainLooper()));
            for (int id : controllerManager.getInputDeviceIds()) nativeControllerChanged(id, false);
        });
    }

    /** Bits for {@link #motionSensors}, the same as the stream protocol's. */
    private static final int ACCELEROMETER = 0x10;
    private static final int GYROSCOPE = 0x20;

    /** One sensor reading; rotation is the display's, or -1 for a controller's own sensors. */
    static native void nativeControllerMotion(int id, boolean gyroscope, float x, float y, float z, int rotation);

    private static final Map<Integer, MotionListener> motionListeners = new HashMap<>();
    private static HandlerThread motionThread;

    private static final class MotionListener implements SensorEventListener {
        private final int id;
        private final SensorManager manager;
        private final Display display;

        MotionListener(int id, SensorManager manager, Display display) {
            this.id = id;
            this.manager = manager;
            this.display = display;
        }

        void listen(int type, int hz, Handler handler) {
            Sensor sensor = hz > 0 ? manager.getDefaultSensor(type) : null;
            // More than 200 a second needs a permission since Android 12.
            if (sensor != null) manager.registerListener(this, sensor, 1000000 / Math.min(hz, 200), handler);
        }

        @Override public void onSensorChanged(SensorEvent event) {
            nativeControllerMotion(id, event.sensor.getType() == Sensor.TYPE_GYROSCOPE,
                    event.values[0], event.values[1], event.values[2], display == null ? -1 : display.getRotation());
        }

        @Override public void onAccuracyChanged(Sensor sensor, int accuracy) {}
    }

    private static int motionSensors(SensorManager manager) {
        return (manager.getDefaultSensor(Sensor.TYPE_ACCELEROMETER) != null ? ACCELEROMETER : 0)
                | (manager.getDefaultSensor(Sensor.TYPE_GYROSCOPE) != null ? GYROSCOPE : 0);
    }

    /** The motion sensors of the phone or handheld itself. */
    public static int deviceMotionSensors(Activity activity) {
        return motionSensors((SensorManager) activity.getSystemService(Context.SENSOR_SERVICE));
    }

    /** Controllers show their sensors to apps since Android 12. */
    private static int controllerMotionSensors(InputDevice controller) {
        return controller != null && Build.VERSION.SDK_INT >= 31 ? motionSensors(controller.getSensorManager()) : 0;
    }

    /**
     * Reads a controller's motion sensors this often, or stops at zero. One
     * without sensors can borrow the device's, which turns with it.
     */
    public static synchronized void followMotion(Activity activity, int id, boolean borrow, int accelerometerHz, int gyroscopeHz) {
        MotionListener old = motionListeners.remove(id);
        if (old != null) old.manager.unregisterListener(old);
        if (accelerometerHz > 0 || gyroscopeHz > 0) {
            InputDevice controller = InputDevice.getDevice(id);
            MotionListener listener = null;
            if (controllerMotionSensors(controller) != 0) {
                listener = new MotionListener(id, controller.getSensorManager(), null);
            } else if (borrow) {
                Display display = Build.VERSION.SDK_INT >= 30
                        ? activity.getDisplay() : activity.getWindowManager().getDefaultDisplay();
                listener = new MotionListener(id, (SensorManager) activity.getSystemService(Context.SENSOR_SERVICE), display);
            }
            if (listener != null) {
                if (motionThread == null) {
                    motionThread = new HandlerThread("hestia-motion", android.os.Process.THREAD_PRIORITY_DISPLAY);
                    motionThread.start();
                }
                Handler handler = new Handler(motionThread.getLooper());
                listener.listen(Sensor.TYPE_ACCELEROMETER, accelerometerHz, handler);
                listener.listen(Sensor.TYPE_GYROSCOPE, gyroscopeHz, handler);
                motionListeners.put(id, listener);
            }
        }
        if (motionListeners.isEmpty() && motionThread != null) {
            motionThread.quitSafely();
            motionThread = null;
        }
    }

    // Inventory and hotplug lookups supply the same capabilities to both capture paths.
    public static String controllerTesterDevices() throws JSONException {
        JSONObject devices = new JSONObject();
        for (int id : InputDevice.getDeviceIds()) {
            devices.put(Integer.toString(id), controllerTesterProfile(id));
        }
        return devices.toString();
    }

    public static String controllerTesterDevice(int id) throws JSONException {
        return controllerTesterProfile(id).toString();
    }

    private static Object controllerTesterProfile(int id) throws JSONException {
        InputDevice device = InputDevice.getDevice(id);
        if (device == null || device.isVirtual() || !(device.supportsSource(InputDevice.SOURCE_GAMEPAD)
                || device.supportsSource(InputDevice.SOURCE_JOYSTICK))) return JSONObject.NULL;

        int vendor = device.getVendorId();
        int product = device.getProductId();
        String name = device.getName().toLowerCase(java.util.Locale.ROOT);
        boolean playstation = vendor == 0x054c;
        boolean dualShock4 = playstation && (product == 0x05c4 || product == 0x09cc || product == 0x0ba0);
        String family = "Unknown / generic";
        if (playstation) {
            if (dualShock4) {
                family = "Sony DualShock 4";
            } else if (product == 0x0ce6 || product == 0x0df2) {
                family = "Sony DualSense";
            } else {
                family = "Sony controller";
            }
        } else if (vendor == 0x045e) {
            family = "Microsoft controller";
        } else if (name.contains("dualshock")) {
            playstation = true;
            dualShock4 = name.contains("dualshock 4") || name.contains("dualshock4");
            family = "Possible DualShock (name only)";
        }
        String label = String.format(java.util.Locale.ROOT, "%s | %s | VID:PID %04x:%04x | sources 0x%08x",
                device.getName(), family, vendor, product, device.getSources());
        StringBuilder details = new StringBuilder();
        if (Build.VERSION.SDK_INT >= 29) {
            details.append("  external: ").append(device.isExternal()).append('\n');
        }
        int[] keys = {19, 20, 21, 22, 96, 97, 98, 99, 100, 101, 102, 103, 104, 105,
                      106, 107, 108, 109, 110, 188, 189, 190, 191, 192, 193, 194, 195,
                      196, 197, 198, 199, 200, 201, 202, 203};
        boolean[] present = device.hasKeys(keys);
        int padButtons = 0;
        JSONArray mappedKeys = new JSONArray();
        details.append("  supported keys:");
        for (int i = 0; i < keys.length; i++) {
            if (!present[i]) continue;
            mappedKeys.put(keys[i]);
            if (KeyEvent.isGamepadButton(keys[i])) padButtons++;
            details.append(' ').append(KeyEvent.keyCodeToString(keys[i]));
        }
        details.append('\n');
        boolean joystickAxes = false;
        for (InputDevice.MotionRange range : device.getMotionRanges()) {
            if (!range.isFromSource(InputDevice.SOURCE_JOYSTICK)) continue;
            joystickAxes |= range.getMax() > range.getMin();
            details.append(String.format(java.util.Locale.ROOT,
                    "  %s min %.3f max %.3f flat %.3f fuzz %.3f resolution %.3f\n",
                    MotionEvent.axisToString(range.getAxis()), range.getMin(), range.getMax(),
                    range.getFlat(), range.getFuzz(), range.getResolution()));
        }
        return new JSONObject().put("label", label).put("details", details.toString())
                .put("name", device.getName()).put("playstation", playstation).put("dualshock4", dualShock4)
                .put("vendor", vendor).put("product", product).put("keys", mappedKeys)
                .put("hat_x", hasJoystickAxis(device, MotionEvent.AXIS_HAT_X))
                .put("hat_y", hasJoystickAxis(device, MotionEvent.AXIS_HAT_Y))
                .put("analog_triggers", hasJoystickAxis(device, MotionEvent.AXIS_LTRIGGER)
                        || hasJoystickAxis(device, MotionEvent.AXIS_RTRIGGER)
                        || hasJoystickAxis(device, MotionEvent.AXIS_GAS) || hasJoystickAxis(device, MotionEvent.AXIS_BRAKE))
                .put("rumble", device.getVibrator().hasVibrator())
                .put("motion", controllerMotionSensors(device))
                .put("sources", device.getSources()).put("pad_buttons", padButtons)
                .put("joystick_axes", joystickAxes)
                .put("alphabetic", device.getKeyboardType() == InputDevice.KEYBOARD_TYPE_ALPHABETIC);
    }

    private static boolean hasJoystickAxis(InputDevice device, int axis) {
        return device.getMotionRange(axis, InputDevice.SOURCE_JOYSTICK) != null;
    }

    /**
     * Whether a HEVC or AV1 decoder lists a Main 10 HDR10 or HDR10+ profile.
     */
    private static boolean supportsDolbyVision81(MediaCodecInfo.CodecCapabilities caps, int level) {
        for (MediaCodecInfo.CodecProfileLevel profile : caps.profileLevels) {
            if (profile.profile == MediaCodecInfo.CodecProfileLevel.DolbyVisionProfileDvheSt
                    && profile.level >= level) {
                return true;
            }
        }
        return false;
    }

    private static boolean supportsHdr10(MediaCodecInfo.CodecCapabilities caps, String mime) {
        if (!"video/hevc".equalsIgnoreCase(mime) && !"video/av01".equalsIgnoreCase(mime)) {
            return false;
        }
        // HEVC and AV1 use the same values for these two profiles.
        for (MediaCodecInfo.CodecProfileLevel level : caps.profileLevels) {
            if (level.profile == 0x1000 || level.profile == 0x2000) {
                return true;
            }
        }
        return false;
    }

    /** Peak HDR luminance in nits for the active display, or zero when unavailable. */
    public static int hdrDisplayPeakNits(Activity activity) {
        if (Build.VERSION.SDK_INT < 24) {
            return 0;
        }
        android.view.Display display = Build.VERSION.SDK_INT >= 30
                ? activity.getDisplay() : activity.getWindowManager().getDefaultDisplay();
        android.view.Display.HdrCapabilities caps = display == null ? null : display.getHdrCapabilities();
        if (caps == null) {
            return 0;
        }
        float peak = caps.getDesiredMaxLuminance();
        return Float.isFinite(peak) && peak >= 100 && peak <= 10000 ? Math.round(peak) : 0;
    }

    /** Whether the activity's display shows HDR10 (API 24+). */
    public static boolean displaySupportsHdr10(Activity activity) {
        return displaySupportsHdrType(activity, android.view.Display.HdrCapabilities.HDR_TYPE_HDR10);
    }

    /** Display-reported target luminance, for the optional HDR diagnostic. */
    public static String describeHdrLuminance(Activity activity) {
        Display display = Build.VERSION.SDK_INT >= 30
                ? activity.getDisplay() : activity.getWindowManager().getDefaultDisplay();
        Display.HdrCapabilities capabilities = display == null ? null : display.getHdrCapabilities();
        if (capabilities == null || capabilities.getSupportedHdrTypes().length == 0) {
            return "unavailable";
        }
        return "peak " + luminance(capabilities.getDesiredMaxLuminance(), false)
                + ", frame-average max " + luminance(capabilities.getDesiredMaxAverageLuminance(), false)
                + ", minimum " + luminance(capabilities.getDesiredMinLuminance(), true);
    }

    private static String luminance(float nits, boolean allowZero) {
        if (!Float.isFinite(nits) || nits < 0 || (nits == 0 && !allowZero)) {
            return "unknown";
        }
        return nits + " nits";
    }

    private static boolean displaySupportsHdrType(Activity activity, int hdrType) {
        if (Build.VERSION.SDK_INT < 24) {
            return false;
        }
        android.view.Display display = Build.VERSION.SDK_INT >= 30
                ? activity.getDisplay() : activity.getWindowManager().getDefaultDisplay();
        android.view.Display.HdrCapabilities caps = display == null ? null : display.getHdrCapabilities();
        if (caps == null) {
            return false;
        }
        for (int type : caps.getSupportedHdrTypes()) {
            if (type == hdrType) {
                return true;
            }
        }
        return false;
    }

    /** Check the component selected for the requested HEVC or AV1 mode. */
    public static boolean supportsHdr10Plus(Activity activity, String mime, String decoder) {
        try {
            if (Build.VERSION.SDK_INT < 29
                    || !displaySupportsHdrType(activity, android.view.Display.HdrCapabilities.HDR_TYPE_HDR10_PLUS)) {
                return false;
            }
            int requiredProfile;
            if ("video/hevc".equals(mime)) {
                requiredProfile = MediaCodecInfo.CodecProfileLevel.HEVCProfileMain10HDR10Plus;
            } else if ("video/av01".equals(mime)) {
                requiredProfile = MediaCodecInfo.CodecProfileLevel.AV1ProfileMain10HDR10Plus;
            } else {
                return false;
            }
            for (MediaCodecInfo codec : new MediaCodecList(MediaCodecList.REGULAR_CODECS).getCodecInfos()) {
                if (!codec.isEncoder() && codec.getName().equals(decoder)) {
                    for (MediaCodecInfo.CodecProfileLevel level : codec.getCapabilitiesForType(mime).profileLevels) {
                        if (level.profile == requiredProfile) {
                            return true;
                        }
                    }
                    return false;
                }
            }
        } catch (RuntimeException ignored) {
            // An optional capability check must not affect standard HDR10.
        }
        return false;
    }

    /** Profile 8 requires a decoder and the active Dolby Vision output. */
    public static String findDolbyVision81Decoder(Activity activity, int width, int height, int fps, int level) {
        if (Build.VERSION.SDK_INT < 27
                || !displaySupportsHdrType(activity, android.view.Display.HdrCapabilities.HDR_TYPE_DOLBY_VISION)) {
            return null;
        }
        return findVideoDecoder("video/dolby-vision", width, height, fps, false, 1 << (level - 1));
    }

    /** A regular hardware decoder for the requested stream mode. */
    public static String findVideoDecoder(String mime, int width, int height, int fps, boolean hdr10) {
        return findVideoDecoder(mime, width, height, fps, hdr10, 0);
    }

    private static String findVideoDecoder(String mime, int width, int height, int fps,
                                           boolean hdr10, int dolbyLevel) {
        for (MediaCodecInfo codec : new MediaCodecList(MediaCodecList.REGULAR_CODECS).getCodecInfos()) {
            if (codec.isEncoder()) {
                continue;
            }
            String name = codec.getName();
            if (Build.VERSION.SDK_INT >= 29) {
                if (!codec.isHardwareAccelerated() || codec.isSoftwareOnly()) {
                    continue;
                }
            } else if (name.startsWith("OMX.google.") || name.startsWith("c2.android.")) {
                // Older Android releases do not identify hardware codecs.
                continue;
            }
            for (String type : codec.getSupportedTypes()) {
                if (!mime.equalsIgnoreCase(type)) {
                    continue;
                }
                try {
                    MediaCodecInfo.CodecCapabilities caps = codec.getCapabilitiesForType(type);
                    MediaCodecInfo.VideoCapabilities video = caps.getVideoCapabilities();
                    if (video != null
                            && !caps.isFeatureRequired(MediaCodecInfo.CodecCapabilities.FEATURE_SecurePlayback)
                            && !caps.isFeatureRequired(MediaCodecInfo.CodecCapabilities.FEATURE_TunneledPlayback)
                            && (!hdr10 || supportsHdr10(caps, mime))
                            && (dolbyLevel == 0 || supportsDolbyVision81(caps, dolbyLevel))
                            && video.areSizeAndRateSupported(width, height, fps)) {
                        return name;
                    }
                } catch (IllegalArgumentException ignored) {
                    // A broken vendor entry should not hide other decoders.
                }
            }
        }
        return null;
    }

    private static KeyboardView sKeyboardView;

    /** A high-performance and a low-latency Wi-Fi lock taken and released together. */
    private static final class WifiLocks {
        private final String tag;
        private WifiManager.WifiLock highPerf;
        private WifiManager.WifiLock lowLatency;

        WifiLocks(String tag) {
            this.tag = tag;
        }

        boolean release() {
            boolean low = lowLatency != null && lowLatency.isHeld();
            boolean high = highPerf != null && highPerf.isHeld();
            try {
                if (low) {
                    lowLatency.release();
                }
            } finally {
                if (high) {
                    highPerf.release();
                }
            }
            return low || high;
        }

        @SuppressWarnings("deprecation")
        String acquire(WifiManager wifi) {
            if (highPerf == null) {
                highPerf = wifi.createWifiLock(WifiManager.WIFI_MODE_FULL_HIGH_PERF, tag + " high performance");
                highPerf.setReferenceCounted(false);
            }
            highPerf.acquire();
            if (Build.VERSION.SDK_INT >= 29) {
                if (lowLatency == null) {
                    lowLatency = wifi.createWifiLock(WifiManager.WIFI_MODE_FULL_LOW_LATENCY, tag + " low latency");
                    lowLatency.setReferenceCounted(false);
                }
                lowLatency.acquire();
                if (lowLatency.isHeld()) {
                    return "low-latency lock held";
                }
            }
            return highPerf.isHeld() ? "high-performance lock held" : "lock not held";
        }
    }

    private static final WifiLocks sStreamWifiLocks = new WifiLocks("Hestia");
    // Separate locks, so ending a bandwidth test never drops a stream's lock.
    private static final WifiLocks sBandwidthTestWifiLocks = new WifiLocks("Hestia bandwidth test");

    private static String wifiLockSkipReason(Context context, WifiManager wifi) {
        if (wifi == null) {
            return "skipped (no Wi-Fi on this device)";
        }
        if (!wifi.isWifiEnabled()) {
            return "skipped (Wi-Fi is off)";
        }
        ConnectivityManager connectivity = (ConnectivityManager) context.getSystemService(Context.CONNECTIVITY_SERVICE);
        if (connectivity == null) {
            return "skipped (stream network unavailable)";
        }
        Network network = connectivity.getBoundNetworkForProcess();
        if (network == null) {
            network = connectivity.getActiveNetwork();
        }
        NetworkCapabilities caps = network == null ? null : connectivity.getNetworkCapabilities(network);
        if (caps == null) {
            return "skipped (stream network unavailable)";
        }
        // Android can report Wi-Fi alongside VPN when that is its underlying transport.
        return caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) ? null
                : "skipped (stream network reports no Wi-Fi transport)";
    }

    private static String setWifiLocks(final WifiLocks locks, final Activity activity, final boolean on) {
        try {
            if (!on) {
                return locks.release() ? "released" : "not held";
            }
            Context context = activity.getApplicationContext();
            WifiManager wifi = (WifiManager) context.getSystemService(Context.WIFI_SERVICE);
            String skipReason = wifiLockSkipReason(context, wifi);
            if (skipReason != null) {
                locks.release();
                return skipReason;
            }
            return locks.acquire(wifi);
        } catch (RuntimeException e) {
            // Some devices refuse the lock even with WAKE_LOCK granted.
            return "lock refused: " + e;
        }
    }

    /**
     * Keeps the stream's Wi-Fi connection out of power save, as Moonlight does.
     * In power save the radio naps between beacons: packets wait at the
     * access point, arrive in bursts, and whole video frames go missing.
     * The low-latency lock (Android 10+) applies while the app is in the
     * foreground with the screen on, which a stream is. Returns what it
     * did, for the log.
     */
    public static synchronized String setWifiLowLatency(final Activity activity, final boolean on) {
        return setWifiLocks(sStreamWifiLocks, activity, on);
    }

    /**
     * Holds the same Wi-Fi locks as a stream for the media bandwidth test,
     * so the test measures the radio the stream will use rather than one
     * napping between beacons. Returns what it did, for the report.
     */
    public static synchronized String setBandwidthTestWifiLowLatency(final Activity activity, final boolean on) {
        return setWifiLocks(sBandwidthTestWifiLocks, activity, on);
    }

    /**
     * The radios that share the air with a stream, for the session report,
     * as "label\tvalue" lines: Bluetooth on or off, the Bluetooth audio
     * outputs connected (on 2.4 GHz they take air time from Wi-Fi, and many
     * phones share one antenna between the two), and the Wi-Fi link's band,
     * signal and rate. Device names are left out, since reports get shared.
     */
    public static String radioSummary(final Activity activity) {
        String bluetooth = bluetoothState(activity);
        Set<String> outputs = bluetoothOutputs(activity);
        WifiLink wifi = wifiLink(activity);
        StringBuilder out = new StringBuilder();
        out.append("Bluetooth\t").append(bluetooth).append('\n');
        out.append("Bluetooth audio outputs\t")
                .append(outputs.isEmpty() ? "none" : String.join(", ", outputs))
                .append('\n');
        out.append("Wi-Fi\t").append(wifi.summary).append('\n');
        if (wifi.band24 && "on".equals(bluetooth)) {
            out.append("Note\tBluetooth is on and Wi-Fi is on 2.4 GHz: they share air time,")
                    .append(" which shows up as short two-way stalls (worst with Bluetooth audio);")
                    .append(" a 5 GHz network avoids most of it\n");
        }
        return out.toString();
    }

    /** What an audio output is ("Bluetooth A2DP", "built-in speaker"), by id. */
    public static String audioOutputName(final Activity activity, final int id) {
        if (id <= 0) {
            return "unspecified";
        }
        try {
            AudioManager audio = (AudioManager) activity.getSystemService(Context.AUDIO_SERVICE);
            if (audio != null) {
                for (AudioDeviceInfo device : audio.getDevices(AudioManager.GET_DEVICES_OUTPUTS)) {
                    if (device.getId() == id) {
                        return audioDeviceKind(device.getType());
                    }
                }
            }
            return "device " + id + " (gone)";
        } catch (RuntimeException e) {
            return "device " + id + " (" + e.getClass().getSimpleName() + ")";
        }
    }

    /** Direct playback capabilities for media at 48 kHz. */
    public static String compressedAudioSummary(Activity activity) {
        if (Build.VERSION.SDK_INT < 29) {
            return "Direct audio capability queries require Android 10 or newer.";
        }

        AudioAttributes attributes = new AudioAttributes.Builder()
                .setUsage(AudioAttributes.USAGE_MEDIA)
                .setContentType(AudioAttributes.CONTENT_TYPE_MOVIE)
                .build();
        StringBuilder out = new StringBuilder();
        if (Build.VERSION.SDK_INT >= 33) {
            AudioManager manager = activity.getSystemService(AudioManager.class);
            if (manager != null) {
                try {
                    Set<String> routes = new LinkedHashSet<>();
                    for (AudioDeviceInfo device : manager.getAudioDevicesForAttributes(attributes)) {
                        routes.add(audioDeviceKind(device.getType()));
                    }
                    if (!routes.isEmpty()) {
                        out.append("Media route: ").append(String.join(", ", routes)).append('\n');
                    }
                } catch (RuntimeException ex) {
                    out.append("Media route: unavailable\n");
                }
            }
        } else {
            out.append("Android checks all available outputs on this version.\n");
        }
        int surround = AudioFormat.CHANNEL_OUT_5POINT1;
        out.append("AC-3 5.1: ").append(directAudioMode(attributes, AudioFormat.ENCODING_AC3, surround)).append('\n');
        out.append("E-AC-3 5.1: ").append(directAudioMode(attributes, AudioFormat.ENCODING_E_AC3, surround)).append('\n');
        out.append("E-AC-3 JOC 5.1: ").append(directAudioMode(attributes, AudioFormat.ENCODING_E_AC3_JOC, surround));
        return out.toString();
    }

    @SuppressWarnings("deprecation") // Android 10–12 expose only the boolean query.
    private static String directAudioMode(AudioAttributes attributes, int encoding, int channelMask) {
        try {
            AudioFormat format = new AudioFormat.Builder()
                    .setEncoding(encoding)
                    .setSampleRate(48000)
                    .setChannelMask(channelMask)
                    .build();
            if (Build.VERSION.SDK_INT >= 33) {
                int support = AudioManager.getDirectPlaybackSupport(format, attributes);
                boolean bitstream = (support & AudioManager.DIRECT_PLAYBACK_BITSTREAM_SUPPORTED) != 0;
                boolean offload = (support & AudioManager.DIRECT_PLAYBACK_OFFLOAD_SUPPORTED) != 0;
                if (bitstream && offload) {
                    return "bitstream and offload";
                }
                return bitstream ? "bitstream" : offload ? "offload" : "unsupported";
            }
            return AudioTrack.isDirectPlaybackSupported(format, attributes) ? "direct playback" : "unsupported";
        } catch (RuntimeException ex) {
            return "query failed (" + ex.getClass().getSimpleName() + ")";
        }
    }

    private static String bluetoothState(Activity activity) {
        try {
            BluetoothManager manager = (BluetoothManager) activity.getSystemService(Context.BLUETOOTH_SERVICE);
            BluetoothAdapter adapter = manager == null ? null : manager.getAdapter();
            if (adapter == null) {
                return "not on this device";
            }
            // Needs no runtime permission (BLUETOOTH, install-time, up to Android 11).
            switch (adapter.getState()) {
                case BluetoothAdapter.STATE_ON:
                    return "on";
                case BluetoothAdapter.STATE_OFF:
                    return "off";
                case BluetoothAdapter.STATE_TURNING_ON:
                    return "turning on";
                case BluetoothAdapter.STATE_TURNING_OFF:
                    return "turning off";
                default:
                    return "state " + adapter.getState();
            }
        } catch (RuntimeException e) {
            return "unknown (" + e.getClass().getSimpleName() + ")";
        }
    }

    private static Set<String> bluetoothOutputs(Activity activity) {
        Set<String> found = new LinkedHashSet<>();
        try {
            AudioManager audio = (AudioManager) activity.getSystemService(Context.AUDIO_SERVICE);
            if (audio == null) {
                return found;
            }
            for (AudioDeviceInfo device : audio.getDevices(AudioManager.GET_DEVICES_OUTPUTS)) {
                if (isBluetooth(device.getType())) {
                    found.add(audioDeviceKind(device.getType()));
                }
            }
        } catch (RuntimeException e) {
            found.add("unknown (" + e.getClass().getSimpleName() + ")");
        }
        return found;
    }

    private static boolean isBluetooth(int type) {
        switch (type) {
            case AudioDeviceInfo.TYPE_BLUETOOTH_A2DP:
            case AudioDeviceInfo.TYPE_BLUETOOTH_SCO:
            case AudioDeviceInfo.TYPE_HEARING_AID:
            case AudioDeviceInfo.TYPE_BLE_HEADSET:
            case AudioDeviceInfo.TYPE_BLE_SPEAKER:
            case AudioDeviceInfo.TYPE_BLE_BROADCAST:
                return true;
            default:
                return false;
        }
    }

    private static String audioDeviceKind(int type) {
        switch (type) {
            case AudioDeviceInfo.TYPE_BLUETOOTH_A2DP:
                return "Bluetooth A2DP";
            case AudioDeviceInfo.TYPE_BLUETOOTH_SCO:
                return "Bluetooth SCO (call audio)";
            case AudioDeviceInfo.TYPE_HEARING_AID:
                return "Bluetooth hearing aid";
            case AudioDeviceInfo.TYPE_BLE_HEADSET:
                return "Bluetooth LE Audio headset";
            case AudioDeviceInfo.TYPE_BLE_SPEAKER:
                return "Bluetooth LE Audio speaker";
            case AudioDeviceInfo.TYPE_BLE_BROADCAST:
                return "Bluetooth LE Audio broadcast";
            case AudioDeviceInfo.TYPE_BUILTIN_SPEAKER:
            case AudioDeviceInfo.TYPE_BUILTIN_SPEAKER_SAFE:
                return "built-in speaker";
            case AudioDeviceInfo.TYPE_BUILTIN_EARPIECE:
                return "earpiece";
            case AudioDeviceInfo.TYPE_WIRED_HEADSET:
            case AudioDeviceInfo.TYPE_WIRED_HEADPHONES:
                return "wired headphones";
            case AudioDeviceInfo.TYPE_USB_HEADSET:
            case AudioDeviceInfo.TYPE_USB_DEVICE:
            case AudioDeviceInfo.TYPE_USB_ACCESSORY:
                return "USB audio";
            case AudioDeviceInfo.TYPE_HDMI:
            case AudioDeviceInfo.TYPE_HDMI_ARC:
            case AudioDeviceInfo.TYPE_HDMI_EARC:
                return "HDMI";
            default:
                return "type " + type;
        }
    }

    private static final class WifiLink {
        final String summary;
        final boolean band24;

        WifiLink(String summary, boolean band24) {
            this.summary = summary;
            this.band24 = band24;
        }
    }

    /**
     * The Wi-Fi link, from WifiManager (still answered on Android 12+ for
     * these fields; only the network's name and address are hidden), so it
     * reads the radio even when the stream goes through a VPN.
     */
    @SuppressWarnings("deprecation")
    private static WifiLink wifiLink(Activity activity) {
        try {
            WifiManager manager = (WifiManager) activity.getApplicationContext()
                    .getSystemService(Context.WIFI_SERVICE);
            if (manager == null) {
                return new WifiLink("not on this device", false);
            }
            if (!manager.isWifiEnabled()) {
                return new WifiLink("off", false);
            }
            WifiInfo info = manager.getConnectionInfo();
            int mhz = info == null ? 0 : info.getFrequency();
            if (mhz <= 0) {
                return new WifiLink("not connected", false);
            }
            boolean band24 = mhz < 2500;
            String band;
            int channel;
            if (band24) {
                band = "2.4 GHz";
                channel = mhz == 2484 ? 14 : (mhz - 2407) / 5;
            } else if (mhz < 5925) {
                band = "5 GHz";
                channel = (mhz - 5000) / 5;
            } else {
                band = "6 GHz";
                channel = mhz == 5935 ? 2 : (mhz - 5950) / 5;
            }
            StringBuilder out = new StringBuilder();
            out.append(band).append(" (channel ").append(channel).append(", ").append(mhz).append(" MHz), ");
            out.append(info.getRssi()).append(" dBm, ");
            if (Build.VERSION.SDK_INT >= 29) {
                out.append("link ").append(info.getTxLinkSpeedMbps()).append('/')
                        .append(info.getRxLinkSpeedMbps()).append(" Mbps (send/receive)");
            } else {
                out.append("link ").append(info.getLinkSpeed()).append(" Mbps");
            }
            if (Build.VERSION.SDK_INT >= 30) {
                String standard = wifiStandard(info.getWifiStandard());
                if (standard != null) {
                    out.append(", ").append(standard);
                }
            }
            return new WifiLink(out.toString(), band24);
        } catch (RuntimeException e) {
            return new WifiLink("unknown (" + e.getClass().getSimpleName() + ")", false);
        }
    }

    private static String wifiStandard(int standard) {
        switch (standard) {
            case ScanResult.WIFI_STANDARD_LEGACY:
                return "802.11a/b/g";
            case ScanResult.WIFI_STANDARD_11N:
                return "Wi-Fi 4 (802.11n)";
            case ScanResult.WIFI_STANDARD_11AC:
                return "Wi-Fi 5 (802.11ac)";
            case ScanResult.WIFI_STANDARD_11AX:
                return "Wi-Fi 6 (802.11ax)";
            case ScanResult.WIFI_STANDARD_11AD:
                return "802.11ad";
            case ScanResult.WIFI_STANDARD_11BE:
                return "Wi-Fi 7 (802.11be)";
            default:
                return null;
        }
    }

    /**
     * Streaming on: the chosen orientation (0 landscape, 1 portrait, either
     * way up; 2 follow the device), system bars hidden until swiped in,
     * screen kept on, drawing under the display cutout, and the display asked
     * for its game or low latency picture mode.
     */
    public static void setStreamMode(final Activity activity, final boolean on, final int orientation) {
        activity.runOnUiThread(() -> {
            Window window = activity.getWindow();
            int requested = ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED;
            if (on && orientation == 0) {
                requested = ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE;
            } else if (on && orientation == 1) {
                requested = ActivityInfo.SCREEN_ORIENTATION_SENSOR_PORTRAIT;
            } else if (on) {
                requested = ActivityInfo.SCREEN_ORIENTATION_FULL_USER;
            }
            activity.setRequestedOrientation(requested);
            if (on) {
                window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
            } else {
                window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
            }
            if (Build.VERSION.SDK_INT >= 28) {
                WindowManager.LayoutParams attrs = window.getAttributes();
                if (Build.VERSION.SDK_INT >= 30) {
                    // Not only while streaming: see HestiaActivity.onCreate.
                    attrs.layoutInDisplayCutoutMode =
                            WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_ALWAYS;
                } else {
                    attrs.layoutInDisplayCutoutMode = on
                            ? WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES
                            : WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_DEFAULT;
                }
                window.setAttributes(attrs);
            }
            if (Build.VERSION.SDK_INT >= 30) {
                window.setPreferMinimalPostProcessing(on);
                setInputUnbuffered(window.getDecorView(), on);
                window.setDecorFitsSystemWindows(!on);
                WindowInsetsController controller = window.getInsetsController();
                if (controller != null) {
                    if (on) {
                        controller.setSystemBarsBehavior(
                                WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE);
                        controller.hide(WindowInsets.Type.systemBars());
                    } else {
                        controller.show(WindowInsets.Type.systemBars());
                    }
                }
            } else {
                int flags = View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY
                        | View.SYSTEM_UI_FLAG_FULLSCREEN
                        | View.SYSTEM_UI_FLAG_HIDE_NAVIGATION
                        | View.SYSTEM_UI_FLAG_LAYOUT_STABLE
                        | View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION
                        | View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN;
                window.getDecorView().setSystemUiVisibility(on ? flags : 0);
            }
        });
    }

    /**
     * Whether the display says it has a mode with minimal picture processing,
     * which {@link #setStreamMode} asks for.
     */
    public static String minimalProcessingSupport(Activity activity) {
        if (Build.VERSION.SDK_INT < 30) {
            return "needs Android 11";
        }
        Display display = activity.getDisplay();
        if (display == null) {
            return "unknown";
        }
        return display.isMinimalPostProcessingSupported() ? "supported" : "not supported";
    }

    /** The display changed during a stream; see {@link #displayRates}. */
    static native void nativeDisplayRates(int stream, float[] rates);
    private static DisplayManager.DisplayListener displayListener;
    private static DisplayManager displayManager;
    private static int displayStream;

    /**
     * Reports the display's rates now and at each change, until switched off
     * for the same stream. A new stream's watch replaces an older one, whose
     * late "off" then does nothing.
     */
    public static void watchDisplay(final Activity activity, final int stream, final boolean on) {
        activity.runOnUiThread(() -> {
            if (displayListener != null && (on || displayStream == stream)) {
                displayManager.unregisterDisplayListener(displayListener);
                displayListener = null;
            }
            if (!on) {
                return;
            }
            displayStream = stream;
            displayManager = (DisplayManager) activity.getSystemService(Context.DISPLAY_SERVICE);
            displayListener = new DisplayManager.DisplayListener() {
                private void changed() {
                    if (displayListener == this) {
                        nativeDisplayRates(stream, displayRates(activity));
                    }
                }
                @Override
                public void onDisplayAdded(int id) { changed(); }
                @Override
                public void onDisplayChanged(int id) { changed(); }
                @Override
                public void onDisplayRemoved(int id) { changed(); }
            };
            displayManager.registerDisplayListener(displayListener, new Handler(Looper.getMainLooper()));
            // After registering, so that no change is missed. Android 16 tells
            // this kind of listener about refresh rates only once the app has
            // called Display.getRefreshRate, which this does.
            nativeDisplayRates(stream, displayRates(activity));
        });
    }

    /**
     * The rate given to Surface.setFrameRate (0: not called, -1: refused),
     * the active mode's width, height and refresh rate, the refresh rate for
     * this app, then width, height and refresh rate of every mode; null
     * when Android can't tell.
     */
    public static float[] displayRates(Activity activity) {
        try {
            Display display = Build.VERSION.SDK_INT >= 30
                    ? activity.getDisplay() : activity.getWindowManager().getDefaultDisplay();
            if (display == null) {
                return null;
            }
            Display.Mode mode = display.getMode();
            Display.Mode[] modes = display.getSupportedModes();
            float[] rates = new float[5 + 3 * modes.length];
            rates[0] = sAskedFrameRate;
            rates[1] = mode.getPhysicalWidth();
            rates[2] = mode.getPhysicalHeight();
            rates[3] = mode.getRefreshRate();
            rates[4] = display.getRefreshRate();
            for (int i = 0; i < modes.length; i++) {
                rates[5 + 3 * i] = modes[i].getPhysicalWidth();
                rates[6 + 3 * i] = modes[i].getPhysicalHeight();
                rates[7 + 3 * i] = modes[i].getRefreshRate();
            }
            return rates;
        } catch (RuntimeException e) {
            // getMode throws while a display that is being replaced has no
            // modes. This is only for the report and must not end the stream.
            Log.w("hestia", "display rates: " + e);
            return null;
        }
    }

    /** See {@link #displayRates}. */
    private static volatile float sAskedFrameRate;

    /** Asks for a display rate that suits {@code fps} pictures a second; 0 takes it back. */
    public static void askFrameRate(Surface surface, int fps) {
        if (Build.VERSION.SDK_INT < 30) {
            return;
        }
        float asked = fps;
        try {
            surface.setFrameRate(fps, Surface.FRAME_RATE_COMPATIBILITY_FIXED_SOURCE);
        } catch (IllegalArgumentException | IllegalStateException ignored) {
            // Refresh matching is a hint; the stream works without it.
            asked = -1;
        }
        // The window asks for nothing while Direct video asks for 60 Hz.
        if (fps > 0) {
            sAskedFrameRate = asked;
        }
    }

    private static VideoView sVideoView;

    /**
     * Direct video on: a SurfaceView behind the native window, which the
     * decoder renders to and the system composes itself (often as a
     * hardware overlay), centred in the window at the selected picture scale.
     * The window becomes translucent so the UI drawn over it can leave the
     * stream area clear. Off: the view is removed (its surface is destroyed,
     * which tells the decoder through nativeVideoSurface(null)).
     */
    public static void setDirectVideo(final Activity activity, final boolean on,
            final int width, final int height, final int fps, final int scale) {
        activity.runOnUiThread(() -> {
            if (sVideoView != null) {
                ViewGroup parent = (ViewGroup) sVideoView.getParent();
                if (parent != null) {
                    parent.removeView(sVideoView);
                }
                sVideoView = null;
            }
            sAskedFrameRate = 0;
            if (!on) {
                return;
            }
            activity.getWindow().setFormat(PixelFormat.TRANSLUCENT);
            VideoView view = new VideoView(activity, width, height, fps, scale);
            sVideoView = view;
            // Straight in the decor view, which is always as big as the window.
            // The content view inside it can be smaller: with the default
            // theme's action bar, which the app no longer has, it was 1920x984
            // and 96 down on a SHIELD at 4K. Fitting the stream into that left
            // bars around it.
            ViewGroup decor = (ViewGroup) activity.getWindow().getDecorView();
            decor.addView(view, new FrameLayout.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT,
                    Gravity.CENTER));
        });
    }

    public static boolean microphoneAllowed(Activity activity) {
        return activity.checkSelfPermission(Manifest.permission.RECORD_AUDIO)
                == PackageManager.PERMISSION_GRANTED;
    }

    public static void requestMicrophone(final Activity activity) {
        activity.runOnUiThread(() -> activity.requestPermissions(
                new String[] {Manifest.permission.RECORD_AUDIO}, 0));
    }

    public static void setDirectVideoScale(final Activity activity, final int scale) {
        activity.runOnUiThread(() -> {
            if (sVideoView != null && sVideoView.getContext() == activity) {
                sVideoView.setVideoScale(scale);
            }
        });
    }

    /** The stream's surface, measured using the client's selected picture scale. */
    static final class VideoView extends SurfaceView implements SurfaceHolder.Callback {
        // VideoScale indices from hestia-core. Fit is the default.
        private static final int FILL = 1;
        private static final int STRETCH = 2;
        private final int videoWidth;
        private final int videoHeight;
        private final int fps;
        private final int[] windowLocation = new int[2];
        private final Runnable reportGeometry = this::reportGeometry;
        private int scale;

        VideoView(Context context, int width, int height, int fps, int scale) {
            super(context);
            this.videoWidth = Math.max(width, 1);
            this.videoHeight = Math.max(height, 1);
            this.fps = fps;
            this.scale = scale;
            setFocusable(false);
            setZOrderOnTop(false);
            getHolder().addCallback(this);
        }

        @Override
        public boolean gatherTransparentRegion(Region region) {
            // Slint draws the menu directly into the NativeActivity window's
            // buffer. SurfaceView's rectangular hint can hide those pixels.
            // Use the window buffer's alpha throughout the video bounds.
            if (region != null) {
                getLocationInWindow(windowLocation);
                int left = windowLocation[0];
                int top = windowLocation[1];
                region.op(left, top, left + getWidth(), top + getHeight(), Region.Op.DIFFERENCE);
            }
            return false;
        }

        void setVideoScale(int scale) {
            if (this.scale != scale) {
                this.scale = scale;
                requestLayout();
            }
        }

        @Override
        protected void onMeasure(int widthSpec, int heightSpec) {
            int w = MeasureSpec.getSize(widthSpec);
            int h = MeasureSpec.getSize(heightSpec);
            if (scale != STRETCH) {
                boolean windowIsWider = (long) w * videoHeight > (long) h * videoWidth;
                // Fill lets the centred surface extend past the window edges.
                boolean matchHeight = scale == FILL ? !windowIsWider : windowIsWider;
                if (matchHeight) {
                    w = (int) ((long) h * videoWidth / videoHeight);
                } else {
                    h = (int) ((long) w * videoHeight / videoWidth);
                }
            }
            setMeasuredDimension(w, h);
        }

        @Override
        protected void onSizeChanged(int w, int h, int oldW, int oldH) {
            super.onSizeChanged(w, h, oldW, oldH);
            // Posted, because the position is final only after this layout.
            removeCallbacks(reportGeometry);
            post(reportGeometry);
        }

        /**
         * Logs where the surface is, so a bar that is not the stream's own
         * letterboxing shows up.
         */
        private void reportGeometry() {
            if (!isAttachedToWindow()) {
                return;
            }
            getLocationInWindow(windowLocation);
            View window = getRootView();
            Log.i("hestia", "direct video surface " + getWidth() + "x" + getHeight()
                    + " at " + windowLocation[0] + "," + windowLocation[1]
                    + " of a " + window.getWidth() + "x" + window.getHeight() + " window");
        }

        @Override
        public void surfaceCreated(SurfaceHolder holder) {
            Surface surface = holder.getSurface();
            if (fps > 0) {
                askFrameRate(surface, fps);
            }
            nativeVideoSurface(surface);
        }

        @Override
        public void surfaceChanged(SurfaceHolder holder, int format, int width, int height) {}

        @Override
        public void surfaceDestroyed(SurfaceHolder holder) {
            nativeVideoSurface(null);
        }
    }

    /**
     * Send host rumble to the assigned controller's own motor.
     * Strengths are 0-65535. GameStream rumble holds until changed, so
     * the next call replaces the long one-shot or cancels it.
     */
    public static void rumble(final int deviceId, final int low, final int high) {
        InputDevice device = InputDevice.getDevice(deviceId);
        if (device == null) {
            return;
        }
        Vibrator vibrator = device.getVibrator();
        if (vibrator == null || !vibrator.hasVibrator()) {
            return;
        }
        int strength = Math.max(low, high) >> 8;
        if (strength <= 0) {
            vibrator.cancel();
            return;
        }
        int amplitude = vibrator.hasAmplitudeControl()
                ? Math.max(1, Math.min(255, strength))
                : VibrationEffect.DEFAULT_AMPLITUDE;
        vibrator.vibrate(VibrationEffect.createOneShot(60_000, amplitude));
    }

    /** The window whose input skips the wait, with its focus listener. */
    private static View sUnbufferedDecor;
    private static ViewTreeObserver.OnGlobalFocusChangeListener sUnbufferedFocus;

    /**
     * Android otherwise keeps finger, stick and mouse movement until the next
     * screen refresh. It forgets the request whenever a view gains or loses
     * the focus (the keyboard opens or closes), so it is made again then:
     * posted, because the listener runs before Android drops it.
     */
    private static void setInputUnbuffered(View decor, boolean on) {
        if (sUnbufferedDecor != null) {
            sUnbufferedDecor.getViewTreeObserver().removeOnGlobalFocusChangeListener(sUnbufferedFocus);
            sUnbufferedDecor.requestUnbufferedDispatch(InputDevice.SOURCE_CLASS_NONE);
            sUnbufferedDecor = null;
            sUnbufferedFocus = null;
        }
        if (!on) {
            return;
        }
        final Runnable request = () -> {
            if (sUnbufferedDecor == decor) {
                decor.requestUnbufferedDispatch(
                        InputDevice.SOURCE_CLASS_POINTER | InputDevice.SOURCE_CLASS_JOYSTICK);
            }
        };
        sUnbufferedDecor = decor;
        sUnbufferedFocus = (before, now) -> decor.post(request);
        decor.getViewTreeObserver().addOnGlobalFocusChangeListener(sUnbufferedFocus);
        request.run();
    }

    /** Shows or hides the soft keyboard that types into the host. */
    public static void setKeyboardVisible(final Activity activity, final boolean visible) {
        activity.runOnUiThread(() -> {
            InputMethodManager imm =
                    (InputMethodManager) activity.getSystemService(Context.INPUT_METHOD_SERVICE);
            if (imm == null) {
                return;
            }
            if (visible) {
                KeyboardView view = keyboardView(activity);
                view.setFocusable(true);
                view.setFocusableInTouchMode(true);
                view.requestFocus();
                imm.restartInput(view);
                imm.showSoftInput(view, 0);
            } else if (sKeyboardView != null && sKeyboardView.getContext() == activity
                    && sKeyboardView.getWindowToken() != null) {
                // Only tear down a keyboard that was actually built: creating the
                // text-editor view just to hide it would park a text-input surface
                // in the window, which the TV's remote service reacts to with its
                // "use the keyboard on your mobile device" prompt.
                imm.hideSoftInputFromWindow(sKeyboardView.getWindowToken(), 0);
                sKeyboardView.clearFocus();
                sKeyboardView.setFocusable(false);
            }
        });
    }

    private static KeyboardView keyboardView(Activity activity) {
        if (sKeyboardView == null || sKeyboardView.getContext() != activity) {
            sKeyboardView = new KeyboardView(activity);
            activity.addContentView(sKeyboardView, new ViewGroup.LayoutParams(1, 1));
        }
        return sKeyboardView;
    }

    /**
     * An invisible view the keyboard types into. Its input type is "null",
     * so keyboards send plain key events for ordinary keys (those reach the
     * native side like a hardware keyboard's); what they can only send as
     * text, or deletions, comes through this InputConnection.
     */
    static final class KeyboardView extends View {
        KeyboardView(Context context) {
            super(context);
        }

        @Override
        public boolean onCheckIsTextEditor() {
            return true;
        }

        @Override
        public InputConnection onCreateInputConnection(EditorInfo outAttrs) {
            outAttrs.inputType = InputType.TYPE_NULL;
            // No full-screen editor in landscape; no action button.
            outAttrs.imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI
                    | EditorInfo.IME_FLAG_NO_FULLSCREEN
                    | EditorInfo.IME_ACTION_NONE;
            return new BaseInputConnection(this, false) {
                @Override
                public boolean commitText(CharSequence text, int newCursorPosition) {
                    if (text != null && text.length() > 0) {
                        nativeCommitText(text.toString());
                    }
                    return true;
                }

                @Override
                public boolean deleteSurroundingText(int beforeLength, int afterLength) {
                    if (beforeLength > 0) {
                        nativeDeleteBefore(beforeLength);
                    }
                    return true;
                }
            };
        }
    }

    // ---- Clipboard sync -------------------------------------------------

    private static ClipboardManager clipboard(Activity activity) {
        return (ClipboardManager) activity.getSystemService(Context.CLIPBOARD_SERVICE);
    }

    /**
     * When the clipboard last changed (ms), without reading it: reading
     * another app's clip shows a "pasted from your clipboard" notice on
     * Android 12+, so the text is read only after this moves. 0: empty or
     * not readable now (no focus); -1: unknown.
     */
    public static long clipboardStamp(Activity activity) {
        ClipboardManager cm = clipboard(activity);
        if (cm == null) {
            return -1;
        }
        ClipDescription description = cm.getPrimaryClipDescription();
        if (description == null) {
            return 0;
        }
        return description.getTimestamp();
    }

    /** The clipboard as text, or null. */
    public static String clipboardText(Activity activity) {
        ClipboardManager cm = clipboard(activity);
        if (cm == null || !cm.hasPrimaryClip()) {
            return null;
        }
        ClipData clip = cm.getPrimaryClip();
        if (clip == null || clip.getItemCount() == 0) {
            return null;
        }
        CharSequence text = clip.getItemAt(0).coerceToText(activity);
        return text == null ? null : text.toString();
    }

    /**
     * Puts the host's text on the clipboard, marked as coming from another
     * device: Android 13+ then skips its "copied" overlay for it.
     */
    public static void setClipboardText(Activity activity, String text) {
        ClipboardManager cm = clipboard(activity);
        if (cm == null) {
            return;
        }
        ClipData clip = ClipData.newPlainText("Hestia", text);
        PersistableBundle extras = new PersistableBundle();
        // ClipDescription.EXTRA_IS_REMOTE_DEVICE (API 33), by value.
        extras.putBoolean("android.content.extra.IS_REMOTE_DEVICE", true);
        clip.getDescription().setExtras(extras);
        cm.setPrimaryClip(clip);
    }
}
