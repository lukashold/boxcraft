//! Run a local seamless client. Only the user supplies the destination and app.
//! No VM settings are changed and no credentials cross this API.
use std::io::{BufRead, BufReader, Read};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Service {
    #[default]
    Xpra,
    RemoteApp,
    MacWindow,
}

impl Service {
    pub fn port(self) -> u16 {
        match self {
            Self::Xpra | Self::MacWindow => 22,
            Self::RemoteApp => 3389,
        }
    }

    // Finder-launched applications may not inherit the user's Homebrew PATH.
    fn mac_rdp(installed: impl Fn(&str) -> bool) -> Result<&'static str, String> {
        [
            "/opt/homebrew/bin/xfreerdp",
            "/opt/homebrew/bin/xfreerdp3",
            "/usr/local/bin/xfreerdp",
            "/usr/local/bin/xfreerdp3",
        ]
        .into_iter()
        .find(|path| installed(path))
        .ok_or_else(|| "Install FreeRDP 3 with X11 support and start XQuartz on this Mac.".into())
    }

    fn program(self) -> Result<&'static str, String> {
        match self {
            Self::RemoteApp if cfg!(target_os = "linux") => Ok("xfreerdp3"),
            Self::RemoteApp if cfg!(target_os = "macos") => Self::mac_rdp(|path| std::path::Path::new(path).is_file()),
            Self::RemoteApp => Err("Windows guest apps require a Mac or Linux host with FreeRDP 3.".into()),
            Self::MacWindow if cfg!(target_os = "macos") => Ok("/usr/bin/ssh"),
            Self::MacWindow => Err("Mac guest windows require a Mac host.".into()),
            Self::Xpra if cfg!(windows) => Ok("Xpra.exe"),
            Self::Xpra if cfg!(target_os = "macos") => Ok("/Applications/Xpra.app/Contents/MacOS/Xpra"),
            Self::Xpra => Ok("xpra"),
        }
    }

    fn arguments(self, host: &str, port: u16, user: &str, app: &str) -> Result<Vec<String>, String> {
        // Xpra interprets URL components and a remote start may traverse a guest shell.
        // Accept a single executable name, never a command line or URL options.
        let name = |s: &str| {
            s.len() <= 128
                && s.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                && s.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        };
        if host.len() > 253 || !host.split('.').all(|part| name(part) && part.len() <= 63) || port == 0 {
            return Err("Enter a guest IPv4 address or host name and a valid port.".into());
        }
        if !name(user) {
            return Err("Enter a guest user name without a password or domain.".into());
        }
        if self == Self::MacWindow && (!app.contains('.') || !app.split('.').all(name)) {
            return Err("Enter a bundle ID such as com.apple.TextEdit.".into());
        }
        if !(name(app) || self == Self::Xpra && app.is_empty()) {
            return Err("Enter one application name without a path, spaces or arguments.".into());
        }
        Ok(match self {
            Self::Xpra => {
                let mut args = vec![
                    if app.is_empty() { "attach" } else { "start" }.into(),
                    format!("ssh://{user}@{host}:{port}/"),
                    "--clipboard=no".into(),
                    "--printing=no".into(),
                    "--file-transfer=no".into(),
                    "--open-files=no".into(),
                    "--open-url=no".into(),
                    "--webcam=no".into(),
                    "--microphone=off".into(),
                    "--speaker=off".into(),
                    "--ssh=ssh -a -oBatchMode=yes -oStrictHostKeyChecking=yes".into(),
                ];
                if !app.is_empty() {
                    args.push(format!("--start-child={app}"));
                    args.push("--exit-with-children=yes".into());
                }
                args
            }
            // The only remote argument is a validated bundle ID. Never accept a command or path.
            Self::MacWindow => vec![
                "-T".into(),
                "-a".into(),
                "-x".into(),
                "-oBatchMode=yes".into(),
                "-oStrictHostKeyChecking=yes".into(),
                "-oClearAllForwardings=yes".into(),
                "-oConnectTimeout=10".into(),
                "-p".into(),
                port.to_string(),
                "-l".into(),
                user.into(),
                "--".into(),
                host.into(),
                "/usr/local/bin/boxcraft-window".into(),
                app.into(),
            ],
            Self::RemoteApp => vec![
                format!("/v:{host}:{port}"),
                format!("/u:{user}"),
                format!("/app:program:||{app}"),
                "-clipboard".into(),
                "/audio-mode:2".into(),
            ],
        })
    }

    pub fn launch(self, host: &str, port: u16, user: &str, app: &str) -> Result<Client, String> {
        let args = self.arguments(host, port, user, app)?;
        let program = self.program()?;
        // Never resolve a Windows executable against the current directory.
        #[cfg(windows)]
        let program = std::env::var_os("PATH")
            .into_iter()
            .flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(program))
            .find(|path| path.is_file())
            .ok_or("Install Xpra and add its folder to PATH.")?;
        let mut command = Command::new(program);
        command.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        if self == Self::MacWindow {
            command.stdout(Stdio::piped());
        }
        let mut child =
            command.spawn().map_err(|e| format!("Could not start the app client. Check its installation. {e}"))?;
        let mut feed = None;
        if let Some(output) = child.stdout.take() {
            let state = Arc::new(Mutex::new(None));
            let writer = Arc::clone(&state);
            if let Err(e) = std::thread::Builder::new().name("guest-window".into()).spawn(move || {
                read_bounds(output, &writer);
            }) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e.to_string());
            }
            feed = Some(state);
        }
        Ok(Client { child, feed })
    }
}

/// Top-left guest screen coordinates in points, independent of Retina scale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bounds {
    pub screen: [u32; 2],
    pub origin: [u32; 2],
    pub size: [u32; 2],
}

impl Bounds {
    fn parse(line: &str) -> Option<Self> {
        let mut fields = line.strip_prefix("BC1 ")?.split_ascii_whitespace();
        let mut number = || fields.next()?.parse::<u32>().ok();
        let screen = [number()?, number()?];
        let origin = [number()?, number()?];
        let size = [number()?, number()?];
        if fields.next().is_some()
            || (0..2).any(|i| {
                screen[i] > 32768 || size[i] == 0 || origin[i].checked_add(size[i]).is_none_or(|end| end > screen[i])
            })
        {
            return None;
        }
        Some(Self { screen, origin, size })
    }
}

type Feed = Mutex<Option<(Instant, Bounds)>>;

// One bounded record at a time, keeping only the latest rectangle. A hidden or
// invalid window immediately removes the input target. EOF does the same.
fn read_bounds(output: impl Read, state: &Feed) {
    let mut reader = BufReader::new(output);
    loop {
        let mut line = String::new();
        let valid = matches!(reader.by_ref().take(96).read_line(&mut line), Ok(1..)) && line.ends_with('\n');
        let Some(mut slot) = state.lock().ok() else { return };
        *slot = None;
        if !valid {
            return;
        }
        if line != "BC1 hidden\n" {
            let Some(bounds) = Bounds::parse(&line) else { return };
            *slot = Some((Instant::now(), bounds));
        }
    }
}

pub struct Client {
    child: Child,
    feed: Option<Arc<Feed>>,
}

impl Client {
    pub fn bounds(&self) -> Option<Bounds> {
        let (at, bounds) = (*self.feed.as_ref()?.lock().ok()?)?;
        (at.elapsed() < Duration::from_secs(1)).then_some(bounds)
    }

    pub fn poll(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }

    pub fn disconnect(&mut self) -> std::io::Result<()> {
        if self.poll()?.is_none() {
            self.child.kill()?;
        }
        self.child.wait().map(|_| ())
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.disconnect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Check against the installed SDK without launching an app or connecting to a VM.
    #[cfg(target_os = "macos")]
    #[test]
    fn mac_guest_helper_typechecks_with_the_native_sdk() {
        let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../guest/macos/boxcraft-window.swift");
        let output = Command::new("/usr/bin/xcrun")
            .args(["swiftc", "-swift-version", "5", "-typecheck"])
            .arg(source)
            .output()
            .expect("Xcode command line tools");
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }

    #[test]
    fn mac_clients_use_known_install_locations_and_fixed_ssh_command() {
        for path in ["/opt/homebrew/bin/xfreerdp", "/usr/local/bin/xfreerdp3"] {
            assert_eq!(Service::mac_rdp(|candidate| candidate == path).unwrap(), path);
        }
        assert!(Service::mac_rdp(|_| false).is_err());
        let args = Service::MacWindow.arguments("vm.local", 2222, "user", "com.apple.TextEdit").unwrap();
        assert!(args.ends_with(&[
            "vm.local".into(),
            "/usr/local/bin/boxcraft-window".into(),
            "com.apple.TextEdit".into()
        ]));
        assert!(args.windows(2).any(|pair| pair == ["-p", "2222"]));
        for app in ["abc", "a..b", "com.app;id", "com.test other"] {
            assert!(Service::MacWindow.arguments("vm", 22, "user", app).is_err());
        }
    }

    #[test]
    fn bounds_must_be_contained_and_live() {
        let bounds = Bounds::parse("BC1 1440 900 50 80 1390 820").unwrap();
        assert_eq!(bounds.origin, [50, 80]);
        for bad in ["BC1 10 10 0 0 0 1", "BC1 1 1 0 0 2 1", "BC1 1 1 4294967295 0 2 1", "BC1 10 10 0 0 2 2 3"] {
            assert!(Bounds::parse(bad).is_none());
        }
        for line in ["BC1 hidden\n", "BC1 1440 900 50 80 1390 820\n", &"X".repeat(200)] {
            let state = Mutex::new(Some((Instant::now(), bounds)));
            read_bounds(line.as_bytes(), &state);
            assert!(state.into_inner().unwrap().is_none());
        }
    }

    #[test]
    fn reconnect_does_not_start_a_second_application() {
        let attach = Service::Xpra.arguments("127.0.0.1", 2222, "guest", "").unwrap();
        assert_eq!(attach[0], "attach");
        assert!(attach.iter().any(|a| a == "ssh://guest@127.0.0.1:2222/"));
        assert!(!attach.iter().any(|a| a.starts_with("--start")));
        let start = Service::Xpra.arguments("vm", 22, "guest", "xterm").unwrap();
        assert!(start.iter().any(|a| a == "--start-child=xterm"));
        for args in [attach, start] {
            assert!(args.iter().any(|a| a == "--clipboard=no"));
            assert!(args.iter().any(|a| a == "--file-transfer=no"));
        }
    }

    #[test]
    fn published_alias_only_and_no_url_or_shell_overrides() {
        let rdp = Service::RemoteApp.arguments("vm", 3389, "guest", "Calc").unwrap();
        assert!(rdp.iter().any(|a| a == "/app:program:||Calc"));
        assert!(Service::RemoteApp.arguments("vm", 3389, "guest", "").is_err());
        for service in [Service::Xpra, Service::RemoteApp, Service::MacWindow] {
            for bad in ["-option", "a,b", "a b", "a;id", "a?x", "a@b", "a:b", "a/b", "$(id)"] {
                assert!(service.arguments(bad, 22, "guest", "com.example.App").is_err());
                assert!(service.arguments("vm", 22, bad, "com.example.App").is_err());
                assert!(service.arguments("vm", 22, "guest", bad).is_err());
            }
        }
    }
}
