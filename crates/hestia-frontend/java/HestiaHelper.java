package com.mroz59.hestia;

import android.app.Activity;
import android.bluetooth.BluetoothAdapter;
import android.bluetooth.BluetoothManager;
import android.content.ClipData;
import android.content.ClipDescription;
import android.content.ClipboardManager;
import android.content.Context;
import android.content.pm.ActivityInfo;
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
import android.text.Editable;
import android.text.InputType;
import android.text.Selection;
import android.view.Display;
import android.view.Gravity;
import android.view.InputDevice;
import android.view.KeyEvent;
import android.view.Surface;
import android.view.SurfaceHolder;
import android.view.SurfaceView;
import android.view.View;
import android.view.ViewGroup;
import android.view.Window;
import android.view.WindowInsets;
import android.view.WindowInsetsController;
import android.view.WindowManager;
import android.view.inputmethod.BaseInputConnection;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.InputMethodManager;
import android.widget.FrameLayout;
import java.util.LinkedHashSet;
import java.util.Set;

/**
 * Hestia RS's Android glue that needs the UI thread or a Java class:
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
     * screen kept on, drawing under the display cutout.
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
                attrs.layoutInDisplayCutoutMode = on
                        ? WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES
                        : WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_DEFAULT;
                window.setAttributes(attrs);
            }
            if (Build.VERSION.SDK_INT >= 30) {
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
            setToolkitEditorsFocusable(window.getDecorView(), !on);
        });
    }

    /**
     * The toolkit's hidden text editor can always take the focus, and the
     * first hardware key gives it the focus. Its input type is text, so the
     * keyboard app then takes the keys first (the native input queue hands
     * every key to it) and keeps the letters for a word that is never typed:
     * only the first letter and keys like Enter reach the stream. While
     * streaming it can't take the focus, so hardware keys come to the native
     * side like Moonlight's, which has no text editor in its stream view.
     * The stream's own editor ({@link KeyboardView}) manages its own focus.
     */
    private static void setToolkitEditorsFocusable(View view, boolean focusable) {
        if (view instanceof ViewGroup) {
            ViewGroup group = (ViewGroup) view;
            for (int i = 0; i < group.getChildCount(); i++) {
                setToolkitEditorsFocusable(group.getChildAt(i), focusable);
            }
            return;
        }
        if (view instanceof KeyboardView || !view.onCheckIsTextEditor()) {
            return;
        }
        if (!focusable) {
            view.clearFocus();
        }
        view.setFocusable(focusable);
        view.setFocusableInTouchMode(focusable);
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
            if (!on) {
                return;
            }
            activity.getWindow().setFormat(PixelFormat.TRANSLUCENT);
            VideoView view = new VideoView(activity, width, height, fps, scale);
            sVideoView = view;
            activity.addContentView(view, new FrameLayout.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT,
                    Gravity.CENTER));
        });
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
        public void surfaceCreated(SurfaceHolder holder) {
            Surface surface = holder.getSurface();
            if (Build.VERSION.SDK_INT >= 30 && fps > 0) {
                try {
                    surface.setFrameRate(fps, Surface.FRAME_RATE_COMPATIBILITY_FIXED_SOURCE);
                } catch (IllegalArgumentException | IllegalStateException ignored) {
                    // Refresh matching is a hint; the stream works without it.
                }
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
     * Rumble from the host: on the controller's own motor when it has one,
     * otherwise on the phone. Strengths are 0-65535; 0 and 0 stops it.
     * GameStream rumble is a level that holds until changed, hence the
     * long one-shot that the next call replaces or cancels.
     */
    public static void rumble(final Activity activity, final int deviceId, final int low, final int high) {
        Vibrator vibrator = null;
        if (deviceId >= 0) {
            InputDevice device = InputDevice.getDevice(deviceId);
            if (device != null) {
                Vibrator own = device.getVibrator();
                if (own != null && own.hasVibrator()) {
                    vibrator = own;
                }
            }
        }
        if (vibrator == null) {
            vibrator = (Vibrator) activity.getSystemService(Context.VIBRATOR_SERVICE);
        }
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

    /** Shows or hides the soft keyboard that types into the host. */
    public static void setKeyboardVisible(final Activity activity, final boolean visible) {
        activity.runOnUiThread(() -> {
            InputMethodManager imm =
                    (InputMethodManager) activity.getSystemService(Context.INPUT_METHOD_SERVICE);
            if (imm == null) {
                return;
            }
            KeyboardView view = keyboardView(activity);
            if (visible) {
                view.setFocusableInTouchMode(true);
                if (view.requestFocus()) {
                    imm.restartInput(view);
                    imm.showSoftInput(view, 0);
                }
            } else {
                view.connection = null;
                imm.hideSoftInputFromWindow(view.getWindowToken(), 0);
                view.clearFocus();
                view.setFocusable(false);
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

    /** A local editor for IME composition. The committed text lives on the host. */
    static final class KeyboardView extends View {
        private InputConnection connection;

        KeyboardView(Context context) {
            super(context);
        }

        @Override
        public boolean onCheckIsTextEditor() {
            return true;
        }

        @Override
        public InputConnection onCreateInputConnection(EditorInfo outAttrs) {
            // Even keyboards that compose simple words can commit text directly.
            outAttrs.inputType = InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS;
            outAttrs.imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI
                    | EditorInfo.IME_FLAG_NO_FULLSCREEN
                    | EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING
                    | EditorInfo.IME_ACTION_NONE;
            outAttrs.initialSelStart = 0;
            outAttrs.initialSelEnd = 0;
            connection = new BaseInputConnection(this, true) {
                @Override
                public void closeConnection() {
                    if (connection == this) {
                        connection = null;
                    }
                    super.closeConnection();
                    getEditable().clear();
                }

                private boolean takeText(String text) {
                    if (connection != this) {
                        return false;
                    }
                    super.finishComposingText();
                    Editable editable = getEditable();
                    editable.clear();
                    Selection.setSelection(editable, 0);
                    if (text != null && !text.isEmpty()) {
                        nativeCommitText(text);
                    }
                    return true;
                }

                @Override
                public boolean commitText(CharSequence text, int newCursorPosition) {
                    return takeText(text == null ? null : text.toString());
                }

                @Override
                public boolean finishComposingText() {
                    // Some IMEs finish the current composition in place.
                    return takeText(getEditable().toString());
                }

                @Override
                public boolean sendKeyEvent(KeyEvent event) {
                    if (connection != this) {
                        return false;
                    }
                    if (event.getAction() == KeyEvent.ACTION_MULTIPLE
                            && event.getKeyCode() == KeyEvent.KEYCODE_UNKNOWN
                            && event.getCharacters() != null) {
                        return takeText(event.getCharacters());
                    }
                    return super.sendKeyEvent(event);
                }

                @Override
                public boolean deleteSurroundingText(int beforeLength, int afterLength) {
                    return deleteBefore(beforeLength);
                }

                @Override
                public boolean deleteSurroundingTextInCodePoints(int beforeLength, int afterLength) {
                    return deleteBefore(beforeLength);
                }

                private boolean deleteBefore(int beforeLength) {
                    if (connection != this) {
                        return false;
                    }
                    // The IME edits its composing span with setComposingText.
                    // Surrounding deletions refer to already committed host text.
                    if (beforeLength > 0) {
                        nativeDeleteBefore(beforeLength);
                    }
                    return true;
                }
            };
            return connection;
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
        ClipData clip = ClipData.newPlainText("Hestia RS", text);
        PersistableBundle extras = new PersistableBundle();
        // ClipDescription.EXTRA_IS_REMOTE_DEVICE (API 33), by value.
        extras.putBoolean("android.content.extra.IS_REMOTE_DEVICE", true);
        clip.getDescription().setExtras(extras);
        cm.setPrimaryClip(clip);
    }
}
