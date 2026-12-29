//! `hestia` — command-line front-end to the Hestia core. Shares its data
//! directory with the desktop app, so a host paired here shows up there.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand};
use hestia_core::nvhttp::{PairingOutcome, PairingPin, codecs};
use hestia_core::{DeviceInfo, HestiaClient, HostRecord, HostSnapshot};
use sha2::{Digest, Sha256};

mod stream;
#[cfg(feature = "webtransport-status")]
mod transport_status;

#[derive(Parser)]
#[command(name = "hestia", version, about = "Hestia command-line client for Hermes hosts")]
struct Cli {
    /// Data directory (identity, hosts, settings). Defaults to the app's.
    #[arg(long, global = true, env = "HESTIA_DATA_DIR")]
    data_dir: Option<PathBuf>,

    /// Print startup and request timings to stderr.
    #[arg(long, global = true)]
    timing: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show this client's identity.
    Identity,
    /// Look for hosts on the local network.
    Discover {
        #[arg(long, default_value_t = 3)]
        seconds: u64,
        /// Also remember what was found.
        #[arg(long)]
        save: bool,
    },
    /// Add a host by address (IP, name, optionally :port).
    Add { address: String },
    /// List known hosts.
    List,
    /// Contact a host and print its status (and Hermes capabilities).
    Status {
        host: String,
        /// Probe paired WebTransport readiness with GameStream fallback.
        #[cfg(feature = "webtransport-status")]
        #[arg(long)]
        probe_transport: bool,
    },
    /// Pair with a host. Without --otp, type the printed PIN into the host's web UI.
    Pair {
        host: String,
        /// One-time PIN shown by Hermes/Apollo (host-initiated pairing).
        #[arg(long, requires = "passphrase")]
        otp: Option<String>,
        /// Passphrase shown together with the one-time PIN.
        #[arg(long)]
        passphrase: Option<String>,
    },
    /// List the host's apps.
    Apps {
        host: String,
        /// Fetch artwork from the host after listing the apps.
        #[arg(long)]
        artwork: bool,
    },
    /// Launch (or resume) an app by id or name, without streaming it.
    Launch {
        host: String,
        app: String,
        #[arg(long)]
        width: Option<u32>,
        #[arg(long)]
        height: Option<u32>,
        #[arg(long)]
        fps: Option<u32>,
    },
    /// Launch an app and stream it headless, printing statistics every second.
    ///
    /// Video is decoded in software by default (`--dump` writes the elementary
    /// stream instead, `--count` only counts frames); audio is received and
    /// counted, or played with `--audio`. Press Enter to stop.
    Stream {
        host: String,
        app: String,
        #[arg(long)]
        width: Option<u32>,
        #[arg(long)]
        height: Option<u32>,
        #[arg(long)]
        fps: Option<u32>,
        /// Video bitrate in kbps.
        #[arg(long)]
        bitrate: Option<u32>,
        /// Stop after this many seconds (0: until Enter or the host ends it).
        #[arg(long, default_value_t = 0)]
        seconds: u64,
        /// Write the received video to FILE.h264/.h265/.obu instead of decoding.
        #[arg(long, value_name = "FILE", conflicts_with = "count")]
        dump: Option<PathBuf>,
        /// Only count frames (no decoder).
        #[arg(long)]
        count: bool,
        /// Save one decoded frame (PPM) a couple of seconds in.
        #[arg(long, value_name = "FILE.ppm", conflicts_with_all = ["dump", "count"])]
        snapshot: Option<PathBuf>,
        /// Quit the app on the host when the stream ends.
        #[arg(long)]
        quit: bool,
        /// Play the audio on this machine.
        #[arg(long)]
        audio: bool,
        /// Opt in to H.264 SDR video over paired WebTransport with GameStream fallback.
        #[cfg(feature = "webtransport-video")]
        #[arg(long)]
        webtransport_video: bool,
        /// Opt in to H.264 SDR video and stereo Opus over paired WebTransport.
        #[cfg(feature = "webtransport-video")]
        #[arg(long, conflicts_with = "webtransport_video")]
        webtransport_media: bool,
    },
    /// Decode a bundled reference clip without pairing or opening a stream.
    CheckDecode {
        #[arg(long, value_enum, default_value = "software")]
        backend: CheckBackend,
        /// Use VA-API hardware decode with CPU output instead of DMA-BUF.
        #[arg(long)]
        readback: bool,
        #[arg(long, value_enum, default_value = "h264")]
        codec: CheckCodec,
        /// Reference resolution height (720, 1080, or 2160).
        #[arg(long, default_value_t = 1080)]
        height: u32,
        #[arg(long, default_value_t = 60)]
        fps: u32,
        /// Decode the 10-bit HDR10 clip (HEVC or AV1, 720p; VA-API with
        /// --readback, or Vulkan Video).
        #[arg(long)]
        ten_bit: bool,
    },
    /// Report what this machine offers for HDR video: the compositor's colour
    /// management and the GPU's 10-bit decoding (Linux).
    CheckHdr,
    /// Test UDP media bandwidth on a paired Hermes host without launching a game.
    NetworkTest {
        host: String,
        /// Target wire bitrate in kbps (defaults to this host's stream setting).
        #[arg(long)]
        bitrate: Option<u32>,
        /// UDP payload size. Use 1392 to test the larger direct-LAN packets.
        #[arg(long, default_value_t = 1024)]
        packet_size: u32,
    },
    /// Quit the app running on the host.
    Quit { host: String },
    /// Hermes: print the diagnostics document.
    Diagnostics { host: String },
    /// Hermes: list this client's permissions.
    Permissions { host: String },
    /// Hermes: list the host's server commands.
    Commands { host: String },
    /// Hermes: run a server command (by id or name).
    Run {
        host: String,
        command: String,
        /// Confirm commands the host marks as needing confirmation.
        #[arg(long)]
        yes: bool,
    },
    /// Hermes: print the host's clipboard, or replace it with --set.
    Clipboard {
        host: String,
        #[arg(long, value_name = "TEXT")]
        set: Option<String>,
    },
    /// Hermes: save the host's full diagnostic report (logs, configuration).
    HostReport {
        host: String,
        /// Write here instead of `<data dir>/reports/hermes-<time>.txt` ("-" for stdout).
        #[arg(long, short)]
        output: Option<PathBuf>,
    },
    /// Print the host's web UI address.
    Web { host: String },
    /// Hermes: print the display status; --recover asks the host to recover it.
    Display {
        host: String,
        #[arg(long)]
        recover: bool,
        /// With --recover: recover even if the display looks healthy.
        #[arg(long, requires = "recover")]
        force: bool,
    },
    /// Forget a host locally.
    Forget { host: String },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum CheckBackend {
    Software,
    Vaapi,
    VulkanVideo,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum CheckCodec {
    H264,
    Hevc,
    Av1,
}

fn default_data_dir() -> PathBuf {
    directories::ProjectDirs::from("io.github", "MrOz59", "hestia-rs")
        .map(|d| d.data_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from(".hestia-rs"))
}

fn main() -> ExitCode {
    // Console logging as before; the capture feeds `hestia stream` reports.
    let cli = Cli::parse();
    let mut console = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn"));
    if cli.timing {
        console.filter_module(hestia_core::nvhttp::TIMING_LOG_TARGET, log::LevelFilter::Debug);
    }
    let console = console.build();
    let level = console.filter();
    let _ = hestia_core::logcapture::install(Box::new(console), level);
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn log_timing(operation: &str, elapsed: Duration, ok: bool) {
    log::debug!(
        target: hestia_core::nvhttp::TIMING_LOG_TARGET,
        "op={operation} elapsed_ms={:.3} ok={ok}",
        elapsed.as_secs_f64() * 1000.0,
    );
}

fn timed<T, E>(operation: &str, f: impl FnOnce() -> std::result::Result<T, E>) -> std::result::Result<T, E> {
    let start = Instant::now();
    let result = f();
    log_timing(operation, start.elapsed(), result.is_ok());
    result
}

fn fetch_artwork(client: &hestia_core::nvhttp::NvHttpClient, apps: &[hestia_core::nvhttp::AppInfo]) -> usize {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let started = Instant::now();
    let next = AtomicUsize::new(0);
    let found: usize = std::thread::scope(|scope| {
        let mut workers = Vec::new();
        for _ in 0..apps.len().min(4) {
            workers.push(scope.spawn(|| {
                let mut found = 0;
                while let Some(app) = apps.get(next.fetch_add(1, Ordering::Relaxed)) {
                    found += usize::from(client.box_art(app.id).is_ok());
                }
                found
            }));
        }
        workers.into_iter().map(|worker| worker.join().unwrap()).sum()
    });
    log_timing("artwork_batch", started.elapsed(), found == apps.len());
    found
}

/// `hestia check-hdr`: what each piece of the Linux HDR video path finds on
/// this machine. Nothing is changed and no stream is needed.
fn check_hdr() {
    #[cfg(target_os = "linux")]
    {
        let compositor = match hestia_media::wayland_colour::ColourManagement::query() {
            Ok(c) => c.summary(),
            Err(e) => e,
        };
        println!("Compositor: {compositor}");
    }
    #[cfg(all(target_os = "linux", feature = "vaapi"))]
    for line in hestia_media::vaapi::describe_devices() {
        println!("VA-API: {line}");
    }
    #[cfg(all(target_os = "linux", feature = "vaapi"))]
    println!("VA-API: to try 10-bit decoding: hestia check-decode --backend vaapi --readback --ten-bit --codec hevc");
    #[cfg(not(all(target_os = "linux", feature = "vaapi")))]
    println!("VA-API: not in this build");
    println!(
        "EGL: the Hestia app checks for 10-bit window configs when its window opens (see its log and stream report)"
    );
    #[cfg(target_os = "linux")]
    println!("Vulkan Video: to try 10-bit decoding: hestia check-decode --backend vulkan-video --ten-bit --codec hevc");
    println!(
        "Streams: the Hestia app offers HDR10 with HDR (beta) on, a 10-bit decoder and a screen in HDR mode (see its stream report)"
    );
}

fn run(cli: Cli) -> Result<()> {
    let data_dir = cli.data_dir.unwrap_or_else(default_data_dir);
    #[cfg(feature = "webtransport-status")]
    if matches!(
        &cli.command,
        Command::Status {
            probe_transport: true,
            ..
        }
    ) && !data_dir.join("identity.json").is_file()
    {
        return Err("Hestia data directory has no existing paired-client identity".into());
    }
    // A plain scan doesn't need (or create) an identity.
    if let Command::Discover { seconds, save: false } = cli.command {
        return discover(None, seconds);
    }
    if let Command::CheckDecode {
        backend,
        readback,
        codec,
        height,
        fps,
        ten_bit,
    } = cli.command
    {
        use hestia_media::VideoCodec;
        use hestia_media::benchmark;

        if readback && !matches!(backend, CheckBackend::Vaapi) {
            return Err("--readback requires --backend vaapi".into());
        }
        let backend = match backend {
            CheckBackend::Software => benchmark::CheckBackend::Software,
            CheckBackend::Vaapi => benchmark::CheckBackend::Vaapi { readback },
            CheckBackend::VulkanVideo => benchmark::CheckBackend::VulkanVideo,
        };
        let codec = match codec {
            CheckCodec::H264 => VideoCodec::H264,
            CheckCodec::Hevc => VideoCodec::Hevc,
            CheckCodec::Av1 => VideoCodec::Av1,
        };
        println!("{}", benchmark::check_reference(backend, codec, height, fps, ten_bit)?);
        return Ok(());
    }
    if let Command::CheckHdr = cli.command {
        check_hdr();
        return Ok(());
    }
    let client = HestiaClient::open(&data_dir)?;

    match cli.command {
        Command::Identity => {
            let id = client.identity();
            println!("data dir:     {}", client.data_dir().display());
            println!("unique id:    {}", id.unique_id());
            println!("cert sha256:  {}", fingerprint(id.cert_der()));
        }
        Command::Discover { seconds, save } => {
            discover(save.then_some(&client), seconds)?;
        }
        Command::Add { address } => {
            let snapshot = client.add_manual(&address)?;
            print_snapshot(&snapshot);
        }
        Command::List => {
            let hosts = client.hosts();
            if hosts.is_empty() {
                println!("no hosts yet; try `hestia discover --save` or `hestia add <address>`");
            }
            for h in hosts {
                println!(
                    "{:<24} {:<22} {:<8} {}",
                    h.display_name(),
                    h.active_address(),
                    if h.is_paired() { "paired" } else { "unpaired" },
                    h.id
                );
            }
        }
        Command::Status {
            host,
            #[cfg(feature = "webtransport-status")]
            probe_transport,
        } => {
            let host = resolve(&client, &host)?;
            #[cfg(feature = "webtransport-status")]
            if probe_transport {
                return transport_status::show(&client, &host);
            }
            print_snapshot(&timed("host_check", || client.refresh(&host.id))?);
        }
        Command::Pair { host, otp, passphrase } => {
            let id = resolve(&client, &host)?.id;
            let (pin, passphrase) = match otp {
                Some(otp) => (
                    PairingPin::parse(&otp).ok_or("the one-time PIN must be at least 4 digits")?,
                    passphrase,
                ),
                None => {
                    let pin = PairingPin::random();
                    println!("Enter this PIN in the host's web UI (PIN tab): {pin}");
                    println!("Waiting for the host...");
                    (pin, None)
                }
            };
            match client.pair(&id, &pin, passphrase.as_deref())?.0 {
                PairingOutcome::Paired { server_cert_der } => {
                    println!("Paired. Host certificate sha256: {}", fingerprint(&server_cert_der));
                }
                PairingOutcome::WrongPin => return Err("wrong PIN".into()),
                PairingOutcome::AlreadyInProgress => {
                    return Err("another pairing is in progress on the host; try again".into());
                }
                PairingOutcome::Failed(why) => return Err(why.into()),
            }
        }
        Command::Apps { host, artwork } => {
            let id = resolve(&client, &host)?.id;
            let (library, apps) = timed("app_list", || client.app_library(&id))?;
            for app in &apps {
                println!(
                    "{:>12}  {}{}",
                    app.id,
                    app.title,
                    if app.hdr_supported { "  [HDR]" } else { "" }
                );
            }
            if artwork {
                let found = fetch_artwork(&library, &apps);
                println!("Artwork received: {found}/{}", apps.len());
            }
        }
        Command::Launch {
            host,
            app,
            width,
            height,
            fps,
        } => {
            let id = resolve(&client, &host)?.id;
            let apps = timed("app_list", || client.apps(&id))?;
            let app = apps
                .iter()
                .find(|a| a.id.to_string() == app || a.title.eq_ignore_ascii_case(&app))
                .ok_or_else(|| format!("no app matching '{app}'"))?;
            let mut settings = client.settings_for_host(&id).0;
            settings.width = width.unwrap_or(settings.width);
            settings.height = height.unwrap_or(settings.height);
            settings.fps = fps.unwrap_or(settings.fps);
            let session = timed("launch_or_resume", || {
                client.launch_with(&id, app.id, &DeviceInfo::default(), settings)
            })?;
            println!(
                "{} '{}' on {}",
                if session.response.resumed {
                    "Resumed"
                } else {
                    "Launched"
                },
                app.title,
                session.host.name
            );
            println!("RTSP session: {}", session.response.session_url);
            if let Some(prepared) = &session.prepared {
                let vd = &prepared.virtual_display;
                println!(
                    "Hermes session {}: display '{}' ({}) {}x{}@{}{}",
                    prepared.session_id,
                    vd.name,
                    vd.backend,
                    vd.width,
                    vd.height,
                    vd.fps,
                    if vd.hdr { " HDR" } else { "" }
                );
            }
            println!("This only starts the app. `hestia stream` streams it, `hestia quit` stops it.");
        }
        Command::Stream {
            host,
            app,
            width,
            height,
            fps,
            bitrate,
            seconds,
            dump,
            count,
            snapshot,
            quit,
            audio,
            #[cfg(feature = "webtransport-video")]
            webtransport_video,
            #[cfg(feature = "webtransport-video")]
            webtransport_media,
        } => {
            let id = resolve(&client, &host)?.id;
            let mut settings = client.settings_for_host(&id).0;
            settings.width = width.unwrap_or(settings.width);
            settings.height = height.unwrap_or(settings.height);
            settings.fps = fps.unwrap_or(settings.fps);
            settings.bitrate_kbps = bitrate.unwrap_or(settings.bitrate_kbps);
            let mode = if dump.is_some() {
                stream::VideoMode::Dump
            } else if count {
                stream::VideoMode::Count
            } else {
                stream::VideoMode::Decode
            };
            stream::run(
                &client,
                &id,
                stream::Options {
                    app,
                    settings,
                    seconds,
                    mode,
                    dump,
                    snapshot,
                    quit_after: quit,
                    play_audio: audio,
                    #[cfg(feature = "webtransport-video")]
                    webtransport_video,
                    #[cfg(feature = "webtransport-video")]
                    webtransport_media,
                },
            )?;
        }
        Command::Quit { host } => {
            let id = saved_host(&client, &host)?.id;
            client.quit(&id)?;
            println!("Quit requested.");
        }
        Command::Diagnostics { host } => {
            let id = resolve(&client, &host)?.id;
            let value = client.with_api(&id, |api| api.diagnostics())??;
            println!("{}", serde_json::to_string_pretty(&value)?);
        }
        Command::Permissions { host } => {
            let id = resolve(&client, &host)?.id;
            let perms = client.with_api(&id, |api| api.client_permissions())??;
            println!("{}", serde_json::to_string_pretty(&perms)?);
        }
        Command::Commands { host } => {
            let id = resolve(&client, &host)?.id;
            let commands = client.with_api(&id, |api| api.commands())??;
            if commands.is_empty() {
                println!("no server commands configured on the host");
            }
            for c in commands {
                println!(
                    "{:>4}  {}{}",
                    c.id,
                    c.name,
                    if c.requires_confirmation { "  (needs --yes)" } else { "" }
                );
            }
        }
        Command::Run { host, command, yes } => {
            let id = resolve(&client, &host)?.id;
            let commands = client.with_api(&id, |api| api.commands())??;
            let cmd = commands
                .iter()
                .find(|c| c.id.to_string() == command || c.name.eq_ignore_ascii_case(&command))
                .ok_or_else(|| format!("no server command matching '{command}' (see `hestia commands {host}`)"))?;
            if cmd.requires_confirmation && !yes {
                return Err(format!("'{}' asks for confirmation; run again with --yes", cmd.name).into());
            }
            let cmd_id = cmd.id;
            client.with_api(&id, |api| api.run_command(cmd_id))??;
            println!("Ran '{}'.", cmd.name);
        }
        Command::Clipboard { host, set } => {
            let id = resolve(&client, &host)?.id;
            match set {
                Some(text) => {
                    client.with_api(&id, |api| api.set_clipboard(&text))??;
                    println!("Clipboard set ({} bytes).", text.len());
                }
                None => print!("{}", client.with_api(&id, |api| api.clipboard())??),
            }
        }
        Command::CheckDecode { .. } => unreachable!("handled before opening the client"),
        Command::CheckHdr => unreachable!("handled before opening the client"),
        Command::NetworkTest {
            host,
            bitrate,
            packet_size,
        } => {
            let id = resolve(&client, &host)?.id;
            let bitrate = bitrate.unwrap_or_else(|| client.settings_for_host(&id).0.bitrate_kbps);
            let result = client.test_media_route(&id, bitrate, 0, packet_size)?;
            print!("{}", result.render());
        }
        Command::HostReport { host, output } => {
            let id = resolve(&client, &host)?.id;
            let text = hestia_core::redact::redact(&client.with_api(&id, |api| api.diagnostics_report())??);
            match output {
                Some(path) if path.as_os_str() == "-" => print!("{text}"),
                Some(path) => {
                    std::fs::write(&path, &text)?;
                    println!("Saved {} ({} KiB).", path.display(), text.len().div_ceil(1024));
                }
                None => {
                    let path = hestia_core::report::save_named(
                        &client.data_dir().join("reports"),
                        "hermes",
                        std::time::SystemTime::now(),
                        &text,
                    )?;
                    println!("Saved {} ({} KiB).", path.display(), text.len().div_ceil(1024));
                }
            }
        }
        Command::Web { host } => {
            let id = resolve(&client, &host)?.id;
            println!("{}", client.web_ui_url(&id)?);
        }
        Command::Display { host, recover, force } => {
            let id = resolve(&client, &host)?.id;
            let value = if recover {
                client.with_api(&id, |api| api.recover_display(force))??
            } else {
                client.with_api(&id, |api| api.display_status())??
            };
            println!("{}", serde_json::to_string_pretty(&value)?);
        }
        Command::Forget { host } => {
            let record = saved_host(&client, &host)?;
            client.forget(&record.id)?;
            println!("Forgot {}.", record.display_name());
        }
    }
    Ok(())
}

fn discover(client: Option<&HestiaClient>, seconds: u64) -> Result<()> {
    println!("Searching for {seconds}s...");
    let found = hestia_core::discovery::scan(Duration::from_secs(seconds))?;
    if found.is_empty() {
        println!("No hosts answered. Add one by address with `hestia add <ip>`.");
    }
    for host in &found {
        let addrs: Vec<String> = host.addresses.iter().map(|a| a.to_string()).collect();
        println!(
            "{:<24} {}:{}  ({})",
            host.name,
            addrs.join(", "),
            host.port,
            host.hostname
        );
        if let Some(client) = client {
            let id = client.note_discovered(host)?.id;
            if let Err(e) = client.refresh(&id) {
                eprintln!("  could not contact {}: {e}", host.name);
            }
        }
    }
    Ok(())
}

/// The saved host that `query` means: its id, a name or an address.
fn find_saved(client: &HestiaClient, query: &str) -> Result<Option<HostRecord>> {
    let named = |name: &str| name.eq_ignore_ascii_case(query);
    let mut matches = client
        .hosts()
        .into_iter()
        .filter(|h| h.id == query || named(&h.name) || named(h.display_name()) || h.knows(query));
    match (matches.next(), matches.next()) {
        (Some(_), Some(_)) => Err(format!("'{query}' matches several hosts; use the id from `hestia list`").into()),
        (one, _) => Ok(one),
    }
}

fn saved_host(client: &HestiaClient, query: &str) -> Result<HostRecord> {
    find_saved(client, query)?.ok_or_else(|| format!("no saved host '{query}'; see `hestia list`").into())
}

/// [`saved_host`], or the one that answers at the address `query`, which is
/// saved then. A mistyped name leaves nothing behind.
fn resolve(client: &HestiaClient, query: &str) -> Result<HostRecord> {
    if let Some(host) = find_saved(client, query)? {
        return Ok(host);
    }
    let before = client.hosts();
    client.add_manual(query).map(|snapshot| snapshot.record).map_err(|e| {
        // The app may have added another host meanwhile: only this address.
        let typed = hestia_core::address::parse(query).map(|(address, _)| address);
        let added = |h: &HostRecord| {
            h.manual
                && !h.has_unique_id()
                && typed.as_ref().is_ok_and(|address| h.knows(address))
                && before.iter().all(|old| old.id != h.id)
        };
        for silent in client.hosts().into_iter().filter(added) {
            if let Err(e) = client.forget(&silent.id) {
                eprintln!("could not remove '{query}' again: {e}");
            }
        }
        e.into()
    })
}

fn print_snapshot(s: &HostSnapshot) {
    let r = &s.record;
    println!("{} ({})", r.name, r.active_address());
    println!("  id:       {}", r.id);
    let others: Vec<String> = r.known_addresses().iter().skip(1).map(|a| a.to_string()).collect();
    if !others.is_empty() {
        println!("  also at:  {}", others.join(", "));
    }
    println!("  online:   {}", if s.online { "yes" } else { "no" });
    if let Some(e) = &s.error {
        println!("  error:    {e}");
    }
    println!(
        "  paired:   {}",
        match (r.is_paired(), s.paired) {
            (true, true) => "yes",
            (true, false) => "no (the host no longer accepts this client; pair again)",
            _ => "no",
        }
    );
    if let Some(info) = &s.info {
        println!("  version:  {}", info.app_version);
        println!("  codecs:   {}", codecs::describe(info.codec_mode_support).join(", "));
        if info.virtual_display_capable {
            println!(
                "  virtual display: capable{}",
                if info.virtual_display_driver_ready {
                    ", driver ready"
                } else {
                    ""
                }
            );
        }
        if info.is_busy() {
            println!("  running app id: {}", info.current_game);
        }
    }
    match &s.capabilities {
        Some(caps) => {
            let f = &caps.features;
            println!(
                "  Hermes {} (Hestia protocol {})",
                caps.server_version, caps.hestia_protocol
            );
            let mut feats = Vec::new();
            if f.virtual_display {
                feats.push(format!("virtual display [{}]", f.virtual_display_backend.join("/")));
            }
            for (on, name) in [
                (f.hdr_mode_control, "HDR control"),
                (f.gamescope_session, "Gamescope sessions"),
                (f.clipboard_sync, "clipboard sync"),
                (f.server_commands, "server commands"),
                (f.display_recovery, "display recovery"),
                (f.scale_factor, "scale factor"),
            ] {
                if on {
                    feats.push(name.to_owned());
                }
            }
            println!("  features: {}", feats.join(", "));
            println!(
                "  limits:   {}x{} @ {} fps, codecs {}",
                caps.limits.max_width,
                caps.limits.max_height,
                caps.limits.max_fps,
                caps.limits.supported_codecs.join("/")
            );
        }
        None if s.paired => println!("  Hermes extensions: not available (plain GameStream host)"),
        None => {}
    }
    if let Some(d) = &s.diagnostics {
        if let Some(pf) = &d.preflight {
            println!("  ready:    {}", if pf.ready { "yes" } else { "NO" });
            for c in pf.problems() {
                println!("    [{}] {}: {}", c.status, c.id, c.message);
            }
        }
        if let Some(rt) = &d.runtime {
            if let Some(enc) = &rt.encoder {
                if !enc.name.is_empty() {
                    println!(
                        "  encoder:  {} ({}), {}",
                        enc.name,
                        if enc.hardware { "hardware" } else { "software" },
                        enc.codecs.join("/")
                    );
                }
            }
            if let Some(sessions) = &rt.sessions {
                print!(
                    "  sessions: {} active, {}",
                    sessions.active,
                    if sessions.streaming { "streaming" } else { "idle" }
                );
                match sessions.last_termination_text() {
                    Some(why) if !sessions.streaming => println!(" (last ended: {why})"),
                    _ => println!(),
                }
            }
            if let Some(p) = &rt.pipeline {
                println!(
                    "  pipeline: {:.0} fps, {:.0} kbps, encode {:.2} ms, capture→encode {:.2} ms, {} dropped",
                    p.fps, p.bitrate_kbps, p.encode_ms, p.capture_to_encode_ms, p.frames_dropped
                );
            }
        }
    }
}

fn fingerprint(der: &[u8]) -> String {
    Sha256::digest(der)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mistyped_host_is_not_saved() {
        let dir = std::env::temp_dir().join(format!("hestia-cli-hosts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let client = HestiaClient::open(&dir).unwrap();
        // Nothing listens there.
        assert!(client.add_manual("127.0.0.1:9").is_err());
        let id = client.hosts()[0].id.clone();
        client.edit_host_details(&id, "Den", "", "").unwrap();

        for query in ["den", "127.0.0.1", id.as_str()] {
            assert_eq!(saved_host(&client, query).unwrap().id, id, "{query}");
        }
        assert!(saved_host(&client, "dem").is_err());
        for query in ["127.0.0.2:9", "127.0.0.1:19", "no such address"] {
            assert!(resolve(&client, query).is_err(), "{query}");
        }
        assert_eq!(client.hosts().len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
