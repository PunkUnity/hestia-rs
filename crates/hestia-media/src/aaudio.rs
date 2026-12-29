//! Low-latency PCM output through Android AAudio.

use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use log::{info, warn};
use ndk_sys as aaudio;

use crate::audio_fifo::SAMPLE_RATE;
use crate::audio_playback::{DeviceBuffer, PcmOutput, PcmReader, Reopen};
use crate::audio_stats::AudioStats;

#[derive(Default)]
pub struct AAudioOutput {
    stream: Option<Output>,
    reader: Option<PcmReader>,
    lost: Arc<AtomicBool>,
    reopen: Reopen,
}

impl PcmOutput for AAudioOutput {
    fn start(&mut self, reader: PcmReader) -> Result<(), String> {
        self.stop();
        self.stream = Some(open_output(&reader, &self.lost)?);
        self.reader = Some(reader);
        self.reopen.opened(Instant::now());
        Ok(())
    }

    fn maintain(&mut self) {
        let Some(reader) = &self.reader else { return };
        if self.lost.swap(false, Ordering::Relaxed) {
            self.stream = None;
            self.reopen.lost(Instant::now());
        }
        if self.reopen.pending() && self.reopen.due(Instant::now()) {
            // The device that takes over may need a moment, so one failure is
            // not the end of the sound.
            match open_output(reader, &self.lost) {
                Ok(output) => {
                    self.stream = Some(output);
                    self.reopen.opened(Instant::now());
                    reader.stats().reopened.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => {
                    let wait = self.reopen.failed(Instant::now());
                    warn!("reopening audio output failed: {e}, trying again in {wait:?}");
                }
            }
        }
        if let Some(output) = &mut self.stream {
            output.follow_underruns();
        }
    }

    fn stop(&mut self) {
        self.stream = None;
        self.reader = None;
        self.reopen = Reopen::default();
        self.lost.store(false, Ordering::Relaxed);
    }
}

struct CallbackState {
    reader: PcmReader,
    lost: Arc<AtomicBool>,
    channels: usize,
}

struct Output {
    stream: *mut aaudio::AAudioStream,
    _callback: Box<CallbackState>,
    stats: Arc<AudioStats>,
    /// None when Android gave no low-latency stream: its size stays.
    buffer: Option<DeviceBuffer>,
}

impl Output {
    fn follow_underruns(&mut self) {
        let Some(buffer) = &mut self.buffer else { return };
        // SAFETY: the stream is live.
        let underruns = unsafe { aaudio::AAudioStream_getXRunCount(self.stream) };
        let Some(wanted) = buffer.grow(underruns) else { return };
        // SAFETY: as above; the size may change while the stream plays.
        let frames = unsafe { aaudio::AAudioStream_setBufferSizeInFrames(self.stream, wanted) };
        if frames > buffer.frames() {
            buffer.granted(frames);
            self.stats.buffer_frames.store(frames as u64, Ordering::Relaxed);
            info!("audio output ran dry ({underruns} so far); its buffer is now {frames} frames");
        }
    }
}

// SAFETY: the producer thread owns all stream operations. AAudio's callback
// only borrows the heap allocation and accesses synchronized state.
unsafe impl Send for Output {}

/// Between stopping and closing. On some devices, Android 8 and 9 most of all,
/// a callback still runs shortly after a stream stopped, and even after it was
/// closed. Oboe, Google's own layer over AAudio, waits this long too.
const DELAY_BEFORE_CLOSE: Duration = Duration::from_millis(10);

impl Drop for Output {
    fn drop(&mut self) {
        // SAFETY: the stream is live. Its callbacks have ended when the state
        // they use is freed: they stop with the stream, and the wait covers a
        // last one that is late.
        unsafe {
            let xruns = aaudio::AAudioStream_getXRunCount(self.stream);
            self.stats
                .device_xruns
                .fetch_add(xruns.max(0) as u64, Ordering::Relaxed);
            aaudio::AAudioStream_requestStop(self.stream);
            let burst = aaudio::AAudioStream_getFramesPerBurst(self.stream).max(0) as u64;
            let burst = Duration::from_millis(1 + burst * 1000 / u64::from(SAMPLE_RATE));
            std::thread::sleep(DELAY_BEFORE_CLOSE.max(burst));
            aaudio::AAudioStream_close(self.stream);
        }
    }
}

type SetChannelMask = unsafe extern "C" fn(*mut aaudio::AAudioStreamBuilder, aaudio::aaudio_channel_mask_t);

/// An AAudio function newer than API 26, loaded at runtime to keep the same
/// APK usable from there.
///
/// # Safety
///
/// `T` must be the function's type in the NDK.
pub(crate) unsafe fn library_symbol<T: Copy>(name: &[u8]) -> Option<T> {
    static LIBRARY: OnceLock<Option<libloading::Library>> = OnceLock::new();
    let library = LIBRARY.get_or_init(|| {
        // SAFETY: this opens the system audio library already used by ndk-sys.
        unsafe { libloading::Library::new("libaaudio.so").ok() }
    });
    // SAFETY: the caller gives the right type, and the library stays loaded.
    unsafe { library.as_ref()?.get::<T>(name).ok().map(|f| *f) }
}

/// Position masks are available from Android API 32.
fn channel_mask_setter() -> Option<SetChannelMask> {
    // SAFETY: the type matches the NDK declaration.
    unsafe { library_symbol(b"AAudioStreamBuilder_setChannelMask\0") }
}

fn open_output(reader: &PcmReader, lost: &Arc<AtomicBool>) -> Result<Output, String> {
    let requested = reader.channels();
    if requested > 2
        && let Some(set_mask) = channel_mask_setter()
    {
        for &(channels, mask) in &[(8, aaudio::AAUDIO_CHANNEL_7POINT1), (6, aaudio::AAUDIO_CHANNEL_5POINT1)] {
            if channels <= requested {
                match open_stream(
                    reader,
                    lost,
                    channels,
                    Some((set_mask, mask as aaudio::aaudio_channel_mask_t)),
                ) {
                    Ok(output) => return Ok(output),
                    Err(e) => info!("AAudio {channels} ch unavailable: {e}"),
                }
            }
        }
    }
    open_stream(reader, lost, 2, None)
}

fn open_stream(
    reader: &PcmReader,
    lost: &Arc<AtomicBool>,
    channels: usize,
    channel_mask: Option<(SetChannelMask, aaudio::aaudio_channel_mask_t)>,
) -> Result<Output, String> {
    let mut callback = Box::new(CallbackState {
        reader: reader.clone(),
        lost: lost.clone(),
        channels,
    });
    let userdata = ptr::from_mut(callback.as_mut()).cast();
    let mut builder = ptr::null_mut();
    let mut stream = ptr::null_mut();

    // SAFETY: the builder lives through open and is deleted afterward. The
    // boxed callback state outlives the stream, including failed starts.
    unsafe {
        check("create builder", aaudio::AAudio_createStreamBuilder(&mut builder))?;
        aaudio::AAudioStreamBuilder_setDirection(builder, aaudio::AAUDIO_DIRECTION_OUTPUT as _);
        aaudio::AAudioStreamBuilder_setFormat(builder, aaudio::AAUDIO_FORMAT_PCM_FLOAT as _);
        aaudio::AAudioStreamBuilder_setSampleRate(builder, SAMPLE_RATE as i32);
        aaudio::AAudioStreamBuilder_setSharingMode(builder, aaudio::AAUDIO_SHARING_MODE_SHARED as _);
        if let Some((set_mask, mask)) = channel_mask {
            set_mask(builder, mask);
            // Use the system mixer with a position mask for HDMI/TV routing.
            aaudio::AAudioStreamBuilder_setPerformanceMode(builder, aaudio::AAUDIO_PERFORMANCE_MODE_NONE as _);
        } else {
            aaudio::AAudioStreamBuilder_setChannelCount(builder, channels as i32);
            aaudio::AAudioStreamBuilder_setPerformanceMode(builder, aaudio::AAUDIO_PERFORMANCE_MODE_LOW_LATENCY as _);
        }
        aaudio::AAudioStreamBuilder_setDataCallback(builder, Some(render), userdata);
        aaudio::AAudioStreamBuilder_setErrorCallback(builder, Some(disconnected), userdata);
        let status = aaudio::AAudioStreamBuilder_openStream(builder, &mut stream);
        aaudio::AAudioStreamBuilder_delete(builder);
        check("open", status)?;
        let mut output = Output {
            stream,
            _callback: callback,
            stats: reader.stats().clone(),
            buffer: None,
        };
        if aaudio::AAudioStream_getChannelCount(stream) != channels as i32
            || aaudio::AAudioStream_getSampleRate(stream) != SAMPLE_RATE as i32
            || aaudio::AAudioStream_getFormat(stream) != aaudio::AAUDIO_FORMAT_PCM_FLOAT as i32
        {
            return Err("AAudio returned an unexpected PCM format".into());
        }
        let burst = aaudio::AAudioStream_getFramesPerBurst(stream);
        // Android keeps half the capacity filled by default, often eight
        // bursts. It may also have refused the low-latency mode.
        if burst > 0
            && aaudio::AAudioStream_getPerformanceMode(stream) == aaudio::AAUDIO_PERFORMANCE_MODE_LOW_LATENCY as i32
        {
            let mut buffer = DeviceBuffer::new(burst, aaudio::AAudioStream_getBufferCapacityInFrames(stream));
            let frames = aaudio::AAudioStream_setBufferSizeInFrames(stream, buffer.frames());
            if frames > 0 {
                buffer.granted(frames);
                output.buffer = Some(buffer);
            }
        }
        check("start", aaudio::AAudioStream_requestStart(stream))?;
        let device = aaudio::AAudioStream_getDeviceId(stream);
        let buffer = aaudio::AAudioStream_getBufferSizeInFrames(stream);
        let stats = reader.stats();
        stats.device_id.store(i64::from(device), Ordering::Relaxed);
        stats.burst_frames.store(burst.max(0) as u64, Ordering::Relaxed);
        stats.buffer_frames.store(buffer.max(0) as u64, Ordering::Relaxed);
        info!(
            "audio output: AAudio {SAMPLE_RATE} Hz (host {} ch, stream {channels} ch, burst {burst} frames, \
             buffer {buffer} frames, device {device}, performance mode {}, sharing mode {})",
            reader.channels(),
            aaudio::AAudioStream_getPerformanceMode(stream),
            aaudio::AAudioStream_getSharingMode(stream),
        );
        Ok(output)
    }
}

pub(crate) fn check(operation: &str, status: aaudio::aaudio_result_t) -> Result<(), String> {
    if status == aaudio::AAUDIO_OK as i32 {
        Ok(())
    } else {
        Err(format!("AAudio {operation} failed ({status})"))
    }
}

unsafe extern "C" fn render(
    _: *mut aaudio::AAudioStream,
    userdata: *mut c_void,
    data: *mut c_void,
    frames: i32,
) -> aaudio::aaudio_data_callback_result_t {
    if frames > 0 {
        // SAFETY: AAudio supplies a valid callback state and a writable PCM
        // buffer whose format was checked before playback started.
        let state = unsafe { &*userdata.cast::<CallbackState>() };
        let out = unsafe { std::slice::from_raw_parts_mut(data.cast::<f32>(), frames as usize * state.channels) };
        state.reader.stats().note_callback(frames as u64);
        state.reader.read(out, state.channels, |s| s.clamp(-1.0, 1.0), 0.0);
    }
    aaudio::AAUDIO_CALLBACK_RESULT_CONTINUE as _
}

unsafe extern "C" fn disconnected(_: *mut aaudio::AAudioStream, userdata: *mut c_void, error: aaudio::aaudio_result_t) {
    // SAFETY: AAudio holds this callback state alive until the stream closes.
    let state = unsafe { &*userdata.cast::<CallbackState>() };
    warn!("audio output lost: AAudio {error}");
    state.lost.store(true, Ordering::Relaxed);
}
