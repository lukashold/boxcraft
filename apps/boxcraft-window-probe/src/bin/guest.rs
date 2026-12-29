#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("The guest capture probe requires a logged-in Windows 11 desktop.");
    std::process::ExitCode::FAILURE
}

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    windows_guest::run()
}

#[cfg(windows)]
mod windows_guest {
    use boxcraft_window_probe::{
        DeadlineStream, Frame, Record, TIMEOUT, endpoint, frame_len, parse_port, verify_pair, write_hello, write_record,
    };
    use std::io::{self, BufRead, Read};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};
    use std::time::{Duration, Instant};
    use uuid::Uuid;
    use windows_capture::capture::{Context, GraphicsCaptureApiHandler};
    use windows_capture::frame::Frame as CapturedFrame;
    use windows_capture::graphics_capture_api::InternalCaptureControl;
    use windows_capture::settings::{
        ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings, MinimumUpdateIntervalSettings,
        SecondaryWindowSettings, Settings,
    };
    use windows_capture::window::Window;
    use zeroize::Zeroizing;

    const FRAME_INTERVAL: Duration = Duration::from_millis(200);
    const PAIR_TIMEOUT: Duration = Duration::from_secs(120);
    const SESSION_LIMIT: Duration = Duration::from_secs(600);

    type CaptureError = Box<dyn std::error::Error + Send + Sync>;

    struct Capture {
        frames: SyncSender<Record>,
        buffer: Vec<u8>,
        previous: Option<Instant>,
    }

    impl GraphicsCaptureApiHandler for Capture {
        type Flags = SyncSender<Record>;
        type Error = CaptureError;

        fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
            Ok(Self { frames: ctx.flags, buffer: Vec::new(), previous: None })
        }

        fn on_frame_arrived(
            &mut self,
            frame: &mut CapturedFrame,
            control: InternalCaptureControl,
        ) -> Result<(), Self::Error> {
            let now = Instant::now();
            if self.previous.is_some_and(|last| now.duration_since(last) < FRAME_INTERVAL) {
                return Ok(());
            }
            self.previous = Some(now);
            let (width, height) = (frame.width(), frame.height());
            let record = if let Ok(bytes) = frame_len(width, height) {
                let pixels = frame.buffer()?;
                let rgba = pixels.as_nopadding_buffer(&mut self.buffer);
                if rgba.len() != bytes {
                    return Err(io::Error::other("Unexpected capture stride or size.").into());
                }
                Record::Frame(Frame { width, height, rgba: rgba.to_vec() })
            } else {
                // Refuse rather than cropping a desktop or substituting another window.
                Record::Blank
            };
            match self.frames.try_send(record) {
                Ok(()) | Err(TrySendError::Full(_)) => {}
                Err(TrySendError::Disconnected(_)) => control.stop(),
            }
            Ok(())
        }
    }

    // Intentionally restrict the prototype to two ordinary, non-shell test apps.
    // No monitor picker, automatic window selection, desktop or elevated helper.
    fn trial_app(name: &str) -> bool {
        name.eq_ignore_ascii_case("notepad.exe") || name.eq_ignore_ascii_case("mspaint.exe")
    }

    fn select_window() -> Result<(Window, u32, String), Box<dyn std::error::Error>> {
        let windows: Vec<_> = Window::enumerate()?
            .into_iter()
            .filter_map(|window| {
                let name = window.process_name().ok()?;
                if !window.is_valid() || !trial_app(&name) {
                    return None;
                }
                let pid = window.process_id().ok()?;
                let title = window.title().ok()?;
                (!title.trim().is_empty()).then_some((window, pid, title))
            })
            .take(64)
            .collect();
        if windows.is_empty() {
            return Err("Open Notepad or Paint in this Windows guest first.".into());
        }
        println!("Select one test window to share (view-only, q to cancel):");
        for (index, (_, pid, title)) in windows.iter().enumerate() {
            let display: String = title.chars().filter(|ch| !ch.is_control()).take(120).collect();
            println!("{}: {} (PID {})", index + 1, display, pid);
        }
        let mut line = String::new();
        io::stdin().lock().take(32).read_line(&mut line)?;
        let index = line.trim().parse::<usize>().ok().and_then(|n| n.checked_sub(1));
        let Some((window, pid, title)) = index.and_then(|i| windows.get(i)).cloned() else {
            return Err("No window selected; nothing was shared.".into());
        };
        Ok((window, pid, title))
    }

    fn unchanged(window: Window, pid: u32, title: &str) -> bool {
        window.is_valid()
            && window.process_id().ok() == Some(pid)
            && window.title().is_ok_and(|text| text == title)
            && window.process_name().is_ok_and(|name| trial_app(&name))
    }

    fn pair(port: u16) -> Result<TcpStream, Box<dyn std::error::Error>> {
        // Only a manually configured, separately authenticated SSH forward
        // should reach this ephemeral single-client loopback listener.
        let listener = TcpListener::bind(endpoint(port))?;
        listener.set_nonblocking(true)?;
        let code = Zeroizing::new(Uuid::new_v4().simple().to_string());
        println!("Listening on guest loopback port {port} for two minutes.");
        println!("One-time pairing code (enter locally in the trusted host viewer): {}", code.as_str());
        let start = Instant::now();
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, address)) if address.ip().is_loopback() => break stream,
                Ok(_) => return Err("Only loopback peers are accepted.".into()),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock && start.elapsed() < PAIR_TIMEOUT => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Err("Pairing expired.".into()),
                Err(err) => return Err(err.into()),
            }
        };
        drop(listener); // one attempt, then never accept again
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        verify_pair(DeadlineStream::new(&mut stream, TIMEOUT), code.as_bytes())?;
        Ok(stream)
    }

    pub fn run() -> Result<(), Box<dyn std::error::Error>> {
        let mut args = std::env::args().skip(1);
        let port = parse_port(&args.next().ok_or("Usage: boxcraft-window-guest GUEST-LOOPBACK-PORT")?)?;
        if args.next().is_some() {
            return Err("Specify only the loopback port, not a window or a remote destination.".into());
        }
        // windows-capture 2.0.1 uses D3D_DRIVER_TYPE_HARDWARE and requires
        // feature level 11.0. Fail before pairing if the VM cannot provide it.
        windows_capture::d3d11::create_d3d_device().map_err(|err| {
            format!("The guest has no compatible Direct3D 11 hardware device; no capture started: {err}")
        })?;
        let (window, pid, title) = select_window()?;
        let mut stream = pair(port)?;
        if !unchanged(window, pid, &title) {
            return Err("The selected window changed while pairing; select it again.".into());
        }
        write_hello(DeadlineStream::new(&mut stream, TIMEOUT))?;
        let (frames, receiver) = mpsc::sync_channel(1);
        let settings = Settings::new(
            window,
            CursorCaptureSettings::WithoutCursor,
            DrawBorderSettings::WithBorder,
            SecondaryWindowSettings::Exclude,
            MinimumUpdateIntervalSettings::Default,
            DirtyRegionSettings::Default,
            ColorFormat::Rgba8,
            frames,
        );
        let capture = Capture::start_free_threaded(settings).map_err(|err| err.to_string())?;
        // Never start a new capture in response to a client message.
        let started = Instant::now();
        let result = (|| -> io::Result<()> {
            while !capture.is_finished() && started.elapsed() < SESSION_LIMIT {
                let record = match receiver.recv_timeout(Duration::from_millis(400)) {
                    Ok(record) => record,
                    Err(RecvTimeoutError::Timeout) => Record::Heartbeat,
                    Err(RecvTimeoutError::Disconnected) => break,
                };
                write_record(DeadlineStream::new(&mut stream, TIMEOUT), &record)?;
            }
            write_record(DeadlineStream::new(&mut stream, TIMEOUT), &Record::Closed)
        })();
        drop(receiver);
        let stopped = if capture.is_finished() { capture.wait() } else { capture.stop() };
        result?;
        stopped.map_err(|err| err.to_string())?;
        Ok(())
    }
}
