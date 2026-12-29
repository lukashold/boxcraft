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

    /// Local availability of the client path, independent of guest configuration.
    pub const fn supported_on_host(self) -> bool {
        match self {
            Self::Xpra | Self::RemoteApp => cfg!(any(target_os = "linux", target_os = "macos", windows)),
            Self::MacWindow => cfg!(target_os = "macos"),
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
            Self::RemoteApp => Err("Windows guest apps require a supported RemoteApp client.".into()),
            Self::MacWindow if cfg!(target_os = "macos") => Ok("/usr/bin/ssh"),
            Self::MacWindow => Err("Mac guest windows require a Mac host.".into()),
            Self::Xpra if cfg!(windows) => Ok("Xpra.exe"),
            Self::Xpra if cfg!(target_os = "macos") => Ok("/Applications/Xpra.app/Contents/MacOS/Xpra"),
            Self::Xpra => Ok("xpra"),
        }
    }

    fn validate(self, host: &str, port: u16, user: &str, app: &str) -> Result<(), String> {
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
        // The RDP client accepts a domain-qualified account or UPN, but neither a password nor
        // a second argument. SSH destinations keep the narrower original username grammar.
        let remote_user = self == Self::RemoteApp
            && user.len() <= 256
            && (user.split_once('\\').is_some_and(|(domain, account)| name(domain) && name(account))
                || user.split_once('@').is_some_and(|(account, domain)| name(account) && domain.split('.').all(name)));
        if !name(user) && !remote_user {
            return Err(if self == Self::RemoteApp {
                "Enter a guest user name, DOMAIN\\user or user@domain, without a password."
            } else {
                "Enter a guest user name without a password or domain."
            }
            .into());
        }
        if self == Self::MacWindow && (!app.contains('.') || !app.split('.').all(name)) {
            return Err("Enter a bundle ID such as com.apple.TextEdit.".into());
        }
        if !(name(app) || self == Self::Xpra && app.is_empty()) {
            return Err("Enter one application name without a path, spaces or arguments.".into());
        }
        Ok(())
    }

    fn arguments(self, host: &str, port: u16, user: &str, app: &str) -> Result<Vec<String>, String> {
        self.validate(host, port, user, app)?;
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
        #[cfg(windows)]
        if self == Self::RemoteApp {
            return launch_native_remote_app(host, port, user, app);
        }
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
        Ok(Client {
            child,
            feed,
            #[cfg(windows)]
            _rdp_profile: None,
        })
    }
}

/// A one-application RemoteApp profile, with no passwords, command arguments or redirection of
/// host data/devices. The input grammar is the same as the FreeRDP path, not free-form RDP text.
/// UTF-16LE with a BOM is the native Remote Desktop Connection file encoding.
#[cfg(any(windows, test))]
fn native_remote_app_profile(host: &str, port: u16, user: &str, app: &str) -> Result<Vec<u8>, String> {
    Service::RemoteApp.validate(host, port, user, app)?;
    let settings = [
        format!("full address:s:{host}:{port}"),
        format!("server port:i:{port}"),
        format!("username:s:{user}"),
        "remoteapplicationmode:i:1".into(),
        format!("remoteapplicationprogram:s:||{app}"),
        format!("remoteapplicationname:s:{app}"),
        "remoteapplicationcmdline:s:".into(),
        "alternate shell:s:rdpinit.exe".into(),
        "authentication level:i:1".into(),
        "enablecredsspsupport:i:1".into(),
        "prompt for credentials:i:1".into(),
        "promptcredentialonce:i:0".into(),
        "disableconnectionsharing:i:1".into(),
        "redirectclipboard:i:0".into(),
        "redirectprinters:i:0".into(),
        "redirectcomports:i:0".into(),
        "redirectsmartcards:i:0".into(),
        "redirectwebauthn:i:0".into(),
        "redirectposdevices:i:0".into(),
        "redirectlocation:i:0".into(),
        "redirectdrives:i:0".into(),
        "drivestoredirect:s:".into(),
        "devicestoredirect:s:".into(),
        "usbdevicestoredirect:s:".into(),
        "camerastoredirect:s:".into(),
        "audiocapturemode:i:0".into(),
        "audiomode:i:2".into(),
    ];
    let profile = settings.join("\r\n") + "\r\n";
    Ok(std::iter::once(0xfeff).chain(profile.encode_utf16()).flat_map(u16::to_le_bytes).collect())
}

/// Start the native Windows client without a shell or a file association. A temporary file carries
/// only the validated non-secret connection settings and is cleaned up with this local client.
#[cfg(windows)]
fn launch_native_remote_app(host: &str, port: u16, user: &str, app: &str) -> Result<Client, String> {
    use std::{
        io::Write,
        path::{Component, PathBuf, Prefix},
    };
    let bytes = native_remote_app_profile(host, port, user, app)?;
    // The workspace forbids unsafe code; use the same OS-provided SystemRoot as native host
    // discovery, and never search PATH or the working directory for a system executable.
    let root = PathBuf::from(std::env::var_os("SystemRoot").ok_or("Windows SystemRoot is unavailable.")?);
    if !root.is_absolute()
        || !matches!(root.components().next(), Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
    {
        return Err("Windows SystemRoot is not an absolute local drive path.".into());
    }
    let system = root.join("System32");
    let program = system.join("mstsc.exe");
    if !program.is_file() {
        return Err("Windows Remote Desktop Connection is not installed.".into());
    }
    let mut profile = tempfile::Builder::new()
        .prefix("boxcraft-app-")
        .suffix(".rdp")
        .tempfile()
        .map_err(|e| format!("Could not create the RemoteApp connection file. {e}"))?;
    profile.write_all(&bytes).map_err(|e| format!("Could not write the RemoteApp connection file. {e}"))?;
    profile.flush().map_err(|e| format!("Could not finish the RemoteApp connection file. {e}"))?;
    // Close the writing handle before starting mstsc, but retain ownership of the path.
    let profile = profile.into_temp_path();
    let child = Command::new(program)
        .arg(profile.as_os_str())
        .args(["/prompt", "/public"])
        .current_dir(system)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Could not start Windows Remote Desktop Connection. {e}"))?;
    Ok(Client { child, feed: None, _rdp_profile: Some(profile) })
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
    #[cfg(windows)]
    _rdp_profile: Option<tempfile::TempPath>,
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
    fn native_profile_is_one_published_app_with_no_host_redirection_or_credentials() {
        let bytes = native_remote_app_profile("vm.local", 13389, "EXAMPLE\\guest", "Calc").unwrap();
        let words = bytes.chunks_exact(2).map(|p| u16::from_le_bytes([p[0], p[1]])).collect::<Vec<_>>();
        assert_eq!(words[0], 0xfeff);
        let profile = String::from_utf16(&words[1..]).unwrap();
        let values = profile.lines().collect::<Vec<_>>();
        assert!(values.contains(&"full address:s:vm.local:13389"));
        assert!(values.contains(&"server port:i:13389"));
        assert!(values.contains(&"remoteapplicationmode:i:1"));
        assert!(values.contains(&"remoteapplicationprogram:s:||Calc"));
        assert!(values.contains(&"username:s:EXAMPLE\\guest"));
        assert!(values.contains(&"authentication level:i:1"));
        for setting in [
            "redirectclipboard:i:0",
            "redirectprinters:i:0",
            "redirectsmartcards:i:0",
            "drivestoredirect:s:",
            "devicestoredirect:s:",
            "audiocapturemode:i:0",
        ] {
            assert!(values.contains(&setting), "{setting}");
        }
        assert!(!values.iter().any(|line| line.starts_with("password")));
        for bad in ["guest\r\nredirectclipboard:i:1", "guest:password", "guest@a@b", "guest\\\\account"] {
            assert!(native_remote_app_profile("vm.local", 3389, bad, "Calc").is_err());
        }
        assert!(native_remote_app_profile("vm.local", 3389, "guest@example.com", "Calc").is_ok());
        assert!(native_remote_app_profile("vm.local", 3389, "guest", "Calc\nremoteapplicationmode:i:0").is_err());
    }

    #[test]
    fn published_alias_only_and_no_url_or_shell_overrides() {
        let rdp = Service::RemoteApp.arguments("vm", 3389, "guest", "Calc").unwrap();
        assert!(rdp.iter().any(|a| a == "/app:program:||Calc"));
        assert!(Service::RemoteApp.arguments("vm", 3389, "guest", "").is_err());
        for service in [Service::Xpra, Service::RemoteApp, Service::MacWindow] {
            for bad in ["-option", "a,b", "a b", "a;id", "a?x", "a@b", "a:b", "a/b", "$(id)"] {
                assert!(service.arguments(bad, 22, "guest", "com.example.App").is_err());
                if service == Service::RemoteApp && bad == "a@b" {
                    assert!(service.arguments("vm", 22, bad, "com.example.App").is_ok());
                } else {
                    assert!(service.arguments("vm", 22, bad, "com.example.App").is_err());
                }
                assert!(service.arguments("vm", 22, "guest", bad).is_err());
            }
        }
    }
}
