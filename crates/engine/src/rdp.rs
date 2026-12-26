//! Outbound RDP only. No local machine, listener, SSH provider or saved credentials.
use std::net::IpAddr;
use std::process::{Child, Command, ExitStatus, Stdio};

#[derive(Debug)]
pub struct Target {
    address: String,
    username: String,
    alias: String,
    fullscreen: bool,
}

impl Target {
    pub fn new(host: &str, port: u16, username: &str, alias: &str, fullscreen: bool) -> Result<Self, String> {
        // Keep the address unambiguous in both .rdp properties and FreeRDP's option grammar.
        let host = match host.parse::<IpAddr>() {
            Ok(IpAddr::V6(ip)) => format!("[{ip}]"),
            Ok(IpAddr::V4(ip)) => ip.to_string(),
            Err(_)
                if host.len() <= 253
                    && host.split('.').all(|label| {
                        (1..=63).contains(&label.len())
                            && !label.starts_with('-')
                            && !label.ends_with('-')
                            && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    }) =>
            {
                host.to_owned()
            }
            _ => return Err("Enter a host name or IP address without a port, protocol or credentials.".into()),
        };
        if port == 0 {
            return Err("Enter a port from 1 to 65535.".into());
        }
        if username.len() > 256 || !username.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-@\\ ".contains(&b)) {
            return Err("Use an account name such as user, DOMAIN\\user or user@example.org. Omit the password.".into());
        }
        if alias.len() > 128
            || !alias.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            || alias.starts_with(['-', '.'])
        {
            return Err("Enter a published alias without a path, arguments or leading bars.".into());
        }
        if fullscreen && !alias.is_empty() {
            return Err("Full screen is available for desktop sessions only.".into());
        }
        Ok(Self { address: format!("{host}:{port}"), username: username.into(), alias: alias.into(), fullscreen })
    }

    #[cfg(any(windows, test))]
    fn profile(&self) -> String {
        let mode = if self.fullscreen { 2 } else { 1 };
        let mut settings = format!(
            "full address:s:{}\r\nscreen mode id:i:{mode}\r\n\
             prompt for credentials:i:1\r\nauthentication level:i:1\r\nenablecredsspsupport:i:1\r\n\
             redirectclipboard:i:0\r\nredirectprinters:i:0\r\nredirectsmartcards:i:0\r\n\
             redirectcomports:i:0\r\nredirectdrives:i:0\r\ndrivestoredirect:s:\r\n\
             devicestoredirect:s:\r\nusbdevicestoredirect:s:\r\ncamerastoredirect:s:\r\n\
             audiocapturemode:i:0\r\naudiomode:i:2\r\n",
            self.address
        );
        if !self.username.is_empty() {
            settings.push_str(&format!("username:s:{}\r\n", self.username));
        }
        if !self.alias.is_empty() {
            settings.push_str(&format!("remoteapplicationmode:i:1\r\nremoteapplicationprogram:s:||{}\r\n", self.alias));
        }
        settings
    }

    #[cfg(any(not(windows), test))]
    fn freerdp_args(&self) -> Vec<String> {
        let mut args =
            vec![format!("/v:{}", self.address), "/cert:deny".into(), "-clipboard".into(), "/audio-mode:2".into()];
        if !self.username.is_empty() {
            args.push(format!("/u:{}", self.username));
        }
        if !self.alias.is_empty() {
            args.push(format!("/app:program:||{}", self.alias));
        } else if self.fullscreen {
            args.push("/f".into());
        }
        args
    }

    pub fn launch(&self) -> Result<Session, String> {
        #[cfg(windows)]
        let (mut command, profile) = {
            use std::io::Write;
            let system = winsafe::GetSystemDirectory().map_err(|e| e.to_string())?;
            let mut command = Command::new(std::path::Path::new(&system).join("mstsc.exe"));
            let mut file = tempfile::Builder::new()
                .prefix("boxcraft-")
                .suffix(".rdp")
                .tempfile()
                .map_err(|e| format!("Cannot create the temporary RDP settings file. {e}"))?;
            file.write_all(self.profile().as_bytes()).map_err(|e| format!("Cannot write RDP settings. {e}"))?;
            let profile = file.into_temp_path();
            command.arg(&profile).args(["/public", "/prompt"]);
            (command, profile)
        };
        #[cfg(not(windows))]
        let mut command = {
            let executable = if cfg!(target_os = "macos") {
                [
                    "/opt/homebrew/bin/xfreerdp",
                    "/usr/local/bin/xfreerdp",
                    "/opt/homebrew/bin/xfreerdp3",
                    "/usr/local/bin/xfreerdp3",
                ]
                .into_iter()
                .find(|p| std::path::Path::new(p).is_file())
                .ok_or("Install FreeRDP 3 with X11 support and start XQuartz.")?
            } else if cfg!(target_os = "linux") {
                "xfreerdp3"
            } else {
                return Err("RDP requires Windows, macOS or Linux.".into());
            };
            let mut command = Command::new(executable);
            command.args(self.freerdp_args());
            command
        };
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("Could not start the RDP client. Check its installation. {e}"))?;
        Ok(Session {
            child,
            #[cfg(windows)]
            _profile: profile,
        })
    }
}

/// Keep the temporary file alive while the client reads it. Credentials and
/// connection results belong to the client. A zero exit code only means it closed.
pub struct Session {
    child: Child,
    #[cfg(windows)]
    _profile: tempfile::TempPath,
}

impl Session {
    fn finished(status: ExitStatus) -> Result<(), String> {
        if status.success() {
            Ok(())
        } else {
            Err(format!("RDP client exited ({status}). Check the server address, certificate and sign-in."))
        }
    }

    pub fn poll(&mut self) -> Result<bool, String> {
        match self.child.try_wait().map_err(|e| e.to_string())? {
            None => Ok(false),
            Some(status) => Self::finished(status).map(|()| true),
        }
    }

    pub fn wait(mut self) -> Result<(), String> {
        Self::finished(self.child.wait().map_err(|e| e.to_string())?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_clients_get_the_same_target_and_only_the_selected_mode() {
        let desk = Target::new("fd00::7", 3391, "LAB\\guest", "", true).unwrap();
        let profile = desk.profile();
        assert!(profile.contains("full address:s:[fd00::7]:3391\r\n"));
        assert!(profile.contains("username:s:LAB\\guest\r\n"));
        assert!(profile.contains("redirectclipboard:i:0\r\n"));
        assert!(profile.contains("authentication level:i:1\r\n"));
        assert!(!profile.contains("remoteapplication"));
        let args = desk.freerdp_args();
        assert!(args.contains(&"/v:[fd00::7]:3391".into()) && args.contains(&"/f".into()));
        let app = Target::new("vm.example.org", 3389, "", "Calc", false).unwrap();
        assert!(app.profile().contains("remoteapplicationprogram:s:||Calc\r\n"));
        assert!(!app.profile().contains("username:s:"));
        assert!(app.freerdp_args().contains(&"/app:program:||Calc".into()));
        assert!(!app.freerdp_args().contains(&"/f".into()));
    }

    #[test]
    fn no_extra_properties_options_passwords_or_remote_commands() {
        for value in ["vm\r\nredirectclipboard:i:1", "host:22", "user:secret@vm", "/cert:ignore", "a,b", "a\0b"] {
            assert!(Target::new(value, 3389, "", "", false).is_err());
            assert!(Target::new("vm", 3389, value, "", false).is_err());
            assert!(Target::new("vm", 3389, "", value, false).is_err());
        }
        assert!(Target::new("vm", 0, "", "", false).is_err());
        assert!(Target::new("vm", 3389, "", "app", true).is_err());
        assert!(Target::new("vm", 3389, "", "app --argument", false).is_err());
    }
}
