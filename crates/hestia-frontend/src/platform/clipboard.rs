//! Reads and writes the local system clipboard.

#[cfg(target_os = "android")]
use super::android::with_helper;

/// When the local clipboard last changed, where that can be told without
/// reading it: Android (reading another app's clip shows a "pasted from
/// your clipboard" notice there, so the text is read only when this moves),
/// and GNOME, where reading it takes the focus from the stream's window (KDE
/// too with an old wl-clipboard): there this moves when the window comes back
/// to the front.
/// None: read the text to find out (other desktops).
pub fn clipboard_stamp() -> Option<i64> {
    #[cfg(target_os = "android")]
    {
        let mut stamp = 0;
        let result = with_helper(|env, activity, helper| {
            use jni::objects::JValue;
            stamp = env
                .call_static_method(
                    helper,
                    "clipboardStamp",
                    "(Landroid/app/Activity;)J",
                    &[JValue::Object(activity)],
                )?
                .j()?;
            Ok(())
        });
        if let Err(e) = result {
            log::debug!("clipboard state unavailable: {e}");
        }
        Some(stamp)
    }
    #[cfg(not(target_os = "android"))]
    desktop::reading_takes_focus().then(desktop::visits)
}

/// The window got the keyboard, from another window or at its start.
pub fn window_in_front() {
    #[cfg(not(target_os = "android"))]
    desktop::visit();
}

/// The local clipboard's text, if it holds any.
pub fn clipboard_text() -> Option<String> {
    #[cfg(target_os = "android")]
    {
        let mut text = None;
        let result = with_helper(|env, activity, helper| {
            use jni::objects::{JString, JValue};
            let value = env
                .call_static_method(
                    helper,
                    "clipboardText",
                    "(Landroid/app/Activity;)Ljava/lang/String;",
                    &[JValue::Object(activity)],
                )?
                .l()?;
            if !value.is_null() {
                text = Some(env.get_string(&JString::from(value))?.into());
            }
            Ok(())
        });
        if let Err(e) = result {
            log::debug!("reading the clipboard failed: {e}");
        }
        text
    }
    #[cfg(not(target_os = "android"))]
    {
        let read = if desktop::wayland() {
            desktop::run("wl-paste", &["--no-newline", "--type", "text"], "")
        } else {
            desktop::run("xclip", &["-selection", "clipboard", "-o"], "")
        };
        match read {
            Ok(text) => text.and_then(|text| String::from_utf8(text).ok()),
            Err(e) => {
                log::debug!("reading the clipboard failed (wl-clipboard / xclip installed?): {e}");
                None
            }
        }
    }
}

/// Puts `text` on the local clipboard.
pub fn set_clipboard_text(text: &str) -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        with_helper(|env, activity, helper| {
            use jni::objects::JValue;
            let value = env.new_string(text)?;
            env.call_static_method(
                helper,
                "setClipboardText",
                "(Landroid/app/Activity;Ljava/lang/String;)V",
                &[JValue::Object(activity), JValue::Object(&value)],
            )?;
            Ok(())
        })
    }
    // Both stay in the background serving the text; the parent exits.
    #[cfg(not(target_os = "android"))]
    {
        let set = if desktop::wayland() {
            desktop::run("wl-copy", &[], text)?
        } else {
            desktop::run("xclip", &["-selection", "clipboard"], text)?
        };
        set.map(drop).ok_or_else(|| "it didn't take the text".into())
    }
}

/// The clipboard through wl-clipboard or xclip.
#[cfg(not(target_os = "android"))]
mod desktop {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::{Mutex, mpsc};
    use std::time::{Duration, Instant};

    /// The programs answer in milliseconds. One waiting for a focus it never
    /// gets, or for a program that doesn't hand its text over, is stopped.
    const LIMIT: Duration = Duration::from_secs(1);

    /// The window gets the focus back this soon after one of them took it.
    const HANDOVER: Duration = Duration::from_secs(1);

    static VISITS: AtomicI64 = AtomicI64::new(1);
    /// While one of the programs runs, and when the last one ended.
    static LAST_RUN: Mutex<Option<Instant>> = Mutex::new(None);

    pub(super) fn wayland() -> bool {
        std::env::var_os("WAYLAND_DISPLAY").is_some()
    }

    /// Without a data-control protocol that it knows, wl-clipboard has to
    /// open a window of its own and take the focus.
    pub(super) fn reading_takes_focus() -> bool {
        #[cfg(target_os = "linux")]
        {
            static TAKES: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            *TAKES.get_or_init(|| {
                use hestia_media::wayland_clipboard::{DataControl, data_control};
                wayland()
                    && match data_control() {
                        Some(DataControl::Wlr) => false,
                        Some(DataControl::ExtOnly) => !run_for(LIMIT, "wl-paste", &["--version"], "")
                            .is_ok_and(|version| version.is_some_and(|v| knows_ext(&v))),
                        None => true,
                    }
            })
        }
        #[cfg(not(target_os = "linux"))]
        false
    }

    /// Whether the wl-paste that says `version` ("wl-clipboard 2.2.1" and its
    /// licence) knows the standard data-control protocol: since 2.3. The one
    /// written in Rust ("wl-paste 0.9.2") never opens a window.
    #[cfg(target_os = "linux")]
    fn knows_ext(version: &[u8]) -> bool {
        let version = String::from_utf8_lossy(version);
        let mut words = version.split_whitespace();
        if words.next() == Some("wl-paste") {
            return true;
        }
        let number = words.next().unwrap_or_default();
        let mut parts = number.split('.').map_while(|part| part.parse::<u32>().ok());
        (parts.next(), parts.next()) >= (Some(2), Some(3))
    }

    /// How often the window came to the front, from 1.
    pub(super) fn visits() -> i64 {
        VISITS.load(Ordering::Relaxed)
    }

    pub(super) fn visit() {
        // Back from wl-clipboard's window: nobody copied anything.
        let own = LAST_RUN
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some_and(|at| at.elapsed() < HANDOVER);
        if !own {
            VISITS.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn mark_run() {
        *LAST_RUN.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
    }

    /// Runs `program`, gives it `input` and returns what it prints, or `None`
    /// when it says it couldn't: there is no text on the clipboard.
    pub(super) fn run(program: &str, args: &[&str], input: &str) -> Result<Option<Vec<u8>>, String> {
        mark_run();
        let result = run_for(LIMIT, program, args, input);
        mark_run();
        result
    }

    fn run_for(limit: Duration, program: &str, args: &[&str], input: &str) -> Result<Option<Vec<u8>>, String> {
        let deadline = Instant::now() + limit;
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            // wl-copy and xclip go on in the background with what they were
            // given: a pipe would stay open with them.
            .stdout(if input.is_empty() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("{program} not available: {e}"))?;
        let (stdin, stdout, input) = (child.stdin.take(), child.stdout.take(), input.to_owned());
        let (tx, rx) = mpsc::channel();
        let talk = std::thread::Builder::new()
            .name("hestia-clip-pipe".into())
            .spawn(move || {
                let mut output = Vec::new();
                let sent = stdin.map_or(Ok(()), |mut pipe| pipe.write_all(input.as_bytes()));
                let read = stdout.map_or(Ok(0), |mut pipe| pipe.read_to_end(&mut output));
                let _ = tx.send(sent.and(read).map(|_| output));
            });
        let output = match talk {
            Ok(_) => rx.recv_timeout(limit).map_err(|_| format!("{program} took too long")),
            Err(e) => Err(e.to_string()),
        };
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if output.is_ok() && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("{program} took too long"));
                }
            }
        };
        if !status.success() {
            return Ok(None);
        }
        output?.map(Some).map_err(|e| format!("{program}: {e}"))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_program_that_hangs_is_stopped() {
            let limit = Duration::from_millis(200);
            let run = |program, args: &[&str], input| run_for(LIMIT * 20, program, args, input).unwrap();
            assert_eq!(run("printf", &["text"], "").unwrap(), b"text");
            assert_eq!(run("sh", &["-c", "read x; [ \"$x\" = a ]"], "a\n").unwrap(), b"");
            assert_eq!(run("false", &[], ""), None);
            assert!(run_for(limit, "hestia-no-such-program", &[], "").is_err());
            let started = Instant::now();
            assert!(run_for(limit, "sleep", &["60"], "").is_err());
            assert!(run_for(limit, "sleep", &["60"], "text").is_err());
            assert!(started.elapsed() < Duration::from_secs(30));
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn wl_clipboard_knows_the_standard_protocol_since_2_3() {
            let knows = |version: &str| knows_ext(version.as_bytes());
            assert!(knows("wl-clipboard 2.3.0\nCopyright (C) 2018-2026\n"));
            assert!(knows("wl-clipboard 2.10.1\n"));
            assert!(knows("wl-clipboard 3.0\n"));
            assert!(knows("wl-paste 0.9.2\n"));
            assert!(!knows("wl-clipboard 2.2.1\nCopyright (C) 2018-2023\n"));
            assert!(!knows("wl-clipboard 1.9.0\n"));
            assert!(!knows("wl-clipboard unknown\n"));
            assert!(!knows(""));
        }

        #[test]
        fn only_someone_coming_back_counts_as_a_visit() {
            // The only test that uses these.
            let before = visits();
            visit();
            assert_eq!(visits(), before + 1);
            let _ = run("true", &[], "");
            visit();
            assert_eq!(visits(), before + 1, "wl-clipboard had the focus");
            *LAST_RUN.lock().unwrap() = Instant::now().checked_sub(HANDOVER);
            visit();
            assert_eq!(visits(), before + 2);
        }
    }
}
