use boxcraft_window_probe::{
    DeadlineStream, PAIR_LEN, Record, TIMEOUT, endpoint, parse_port, read_hello, read_record, valid_pair,
};
use std::io::{self, BufRead, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

const REFRESH: Duration = Duration::from_millis(100);
const FRESH_FRAME: Duration = Duration::from_secs(3);

#[derive(Default)]
struct Inbox {
    newest: Option<(Instant, Record)>,
    ended: bool,
}

impl Inbox {
    fn apply(&mut self, record: Record, now: Instant) {
        if self.ended {
            return;
        }
        match record {
            Record::Heartbeat => {}
            Record::Closed => self.end(),
            other => self.newest = Some((now, other)),
        }
    }

    fn end(&mut self) {
        self.ended = true;
        self.newest = None;
    }
}

fn receive(mut stream: TcpStream, inbox: &Mutex<Inbox>) {
    loop {
        let reader = DeadlineStream::new(&mut stream, TIMEOUT);
        let Ok(record) = read_record(reader) else {
            break;
        };
        let closed = matches!(record, Record::Closed);
        let Ok(mut state) = inbox.lock() else {
            break;
        };
        state.apply(record, Instant::now());
        if closed {
            break;
        }
    }
    if let Ok(mut state) = inbox.lock() {
        state.end();
    }
    let _ = stream.shutdown(Shutdown::Both);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WindowStatus {
    Waiting,
    Viewing,
    Disconnected,
}

impl WindowStatus {
    fn title(self) -> &'static str {
        match self {
            Self::Waiting => "Guest window probe (view only) - waiting for frame",
            Self::Viewing => "Guest window probe (view only)",
            Self::Disconnected => "Guest window probe (view only) - disconnected",
        }
    }
}

struct Preview {
    stream: TcpStream,
    inbox: Arc<Mutex<Inbox>>,
    texture: Option<egui::TextureHandle>,
    last_frame: Option<Instant>,
    status: WindowStatus,
}

impl Drop for Preview {
    fn drop(&mut self) {
        // Closing the native window shuts down the connection even if the
        // selected guest app is idle. No guest program is closed or controlled.
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

impl Preview {
    fn set_status(&mut self, ctx: &egui::Context, status: WindowStatus) {
        if self.status != status {
            self.status = status;
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(status.title().into()));
        }
    }
    fn refresh(&mut self, ctx: &egui::Context) {
        let (newest, ended) = match self.inbox.lock() {
            Ok(mut state) => (state.newest.take(), state.ended),
            Err(_) => (None, true),
        };
        if ended {
            self.texture = None;
            self.last_frame = None;
            self.set_status(ctx, WindowStatus::Disconnected);
            return;
        }
        if let Some((observed, record)) = newest {
            match record {
                Record::Frame(mut frame) if observed.elapsed() < FRESH_FRAME => {
                    // Render an opaque selected-window surface. Never combine
                    // it with a desktop screenshot, even for transparency.
                    for rgba in frame.rgba.chunks_exact_mut(4) {
                        rgba[3] = 255;
                    }
                    let image = egui::ColorImage::from_rgba_unmultiplied(
                        [frame.width as usize, frame.height as usize],
                        &frame.rgba,
                    );
                    if let Some(texture) = &mut self.texture {
                        texture.set(image, egui::TextureOptions::LINEAR);
                    } else {
                        self.texture =
                            Some(ctx.load_texture("selected-guest-window", image, egui::TextureOptions::LINEAR));
                    }
                    self.last_frame = Some(observed);
                }
                _ => {
                    self.texture = None;
                    self.last_frame = None;
                }
            }
        }
        if self.last_frame.is_some_and(|last| last.elapsed() >= FRESH_FRAME) {
            self.texture = None;
            self.last_frame = None;
        }
        let status = if self.texture.is_some() { WindowStatus::Viewing } else { WindowStatus::Waiting };
        self.set_status(ctx, status);
        ctx.request_repaint_after(REFRESH);
    }
}

impl eframe::App for Preview {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.refresh(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ui, |ui| {
            if let Some(texture) = &self.texture {
                let size = texture.size_vec2();
                let available = ui.available_size();
                let scale = (available.x / size.x).min(available.y / size.y).max(0.0);
                ui.add(
                    egui::Image::new(texture)
                        .fit_to_exact_size(size * scale)
                        .alt_text("Selected guest application; view only"),
                );
            }
            // The native window title carries the connection status. The
            // empty surface conveys that no guest pixels are current.
        });
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let port = parse_port(&args.next().ok_or("Usage: boxcraft-window-viewer HOST-LOOPBACK-PORT")?)?;
    if args.next().is_some() {
        return Err("Specify only the verified SSH tunnel's local port.".into());
    }
    println!("Confirm this local port forwards to the selected VM and enter its one-time pairing code:");
    let mut pairing = Zeroizing::new(String::new());
    io::stdin().lock().take((PAIR_LEN + 3) as u64).read_line(&mut pairing)?;
    let code = pairing.trim_end_matches(['\r', '\n']);
    if !valid_pair(code.as_bytes()) {
        return Err("Invalid pairing code.".into());
    }
    let mut stream = TcpStream::connect_timeout(&endpoint(port).into(), TIMEOUT)?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    DeadlineStream::new(&mut stream, TIMEOUT).write_all(code.as_bytes())?;
    drop(pairing);
    read_hello(DeadlineStream::new(&mut stream, TIMEOUT))?;
    let inbox = Arc::new(Mutex::new(Inbox::default()));
    let reader = stream.try_clone()?;
    let latest = Arc::clone(&inbox);
    std::thread::Builder::new().name("selected-guest-window".into()).spawn(move || receive(reader, &latest))?;

    let preview = Preview { stream, inbox, texture: None, last_frame: None, status: WindowStatus::Waiting };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([800.0, 600.0]),
        ..Default::default()
    };
    eframe::run_native(WindowStatus::Waiting.title(), options, Box::new(move |_| Ok(Box::new(preview))))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Inbox, receive};
    use boxcraft_window_probe::{Frame, Record, endpoint, write_record};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Mutex;
    use std::time::Instant;

    #[test]
    fn heartbeat_does_not_restore_or_replace_a_selected_surface() {
        let mut inbox = Inbox::default();
        let now = Instant::now();
        inbox.apply(Record::Frame(Frame { width: 1, height: 1, rgba: vec![0; 4] }), now);
        inbox.apply(Record::Heartbeat, now);
        assert!(matches!(inbox.newest, Some((_, Record::Frame(_)))));
        inbox.apply(Record::Blank, now);
        inbox.apply(Record::Heartbeat, now);
        assert!(matches!(inbox.newest, Some((_, Record::Blank))));
        inbox.apply(Record::Closed, now);
        inbox.apply(Record::Heartbeat, now);
        assert!(inbox.ended && inbox.newest.is_none());
    }

    #[test]
    fn transport_disconnect_removes_pending_pixels_without_an_explicit_close() {
        let listener = TcpListener::bind(endpoint(0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let sender = std::thread::spawn(move || {
            let mut socket = TcpStream::connect(addr).unwrap();
            write_record(&mut socket, &Record::Frame(Frame { width: 1, height: 1, rgba: vec![0; 4] })).unwrap();
        });
        let (socket, _) = listener.accept().unwrap();
        let state = Mutex::new(Inbox::default());
        receive(socket, &state);
        sender.join().unwrap();
        let state = state.into_inner().unwrap();
        assert!(state.ended && state.newest.is_none());
    }

    #[test]
    fn host_texture_follows_resize_and_blanks_on_staleness_and_close() {
        use super::{FRESH_FRAME, Preview, WindowStatus};
        use std::sync::Arc;
        use std::time::Duration;

        let listener = TcpListener::bind(endpoint(0)).unwrap();
        let _guest = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (stream, _) = listener.accept().unwrap();
        let inbox = Arc::new(Mutex::new(Inbox::default()));
        let mut preview = Preview {
            stream,
            inbox: Arc::clone(&inbox),
            texture: None,
            last_frame: None,
            status: WindowStatus::Waiting,
        };
        let ctx = egui::Context::default();
        for (width, height) in [(2, 1), (1, 3)] {
            inbox.lock().unwrap().apply(
                Record::Frame(Frame { width, height, rgba: vec![0; (width * height * 4) as usize] }),
                Instant::now(),
            );
            preview.refresh(&ctx);
            assert!(preview.status == WindowStatus::Viewing);
            assert_eq!(preview.texture.as_ref().unwrap().size(), [width as usize, height as usize]);
        }
        preview.last_frame = Some(Instant::now() - FRESH_FRAME - Duration::from_secs(1));
        preview.refresh(&ctx);
        assert!(preview.texture.is_none() && preview.status == WindowStatus::Waiting);
        inbox.lock().unwrap().apply(Record::Frame(Frame { width: 1, height: 1, rgba: vec![0; 4] }), Instant::now());
        preview.refresh(&ctx);
        assert!(preview.texture.is_some());
        inbox.lock().unwrap().apply(Record::Closed, Instant::now());
        preview.refresh(&ctx);
        assert!(preview.texture.is_none() && preview.status == WindowStatus::Disconnected);
    }
}
