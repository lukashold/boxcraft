//! Run a local seamless client. Only the user supplies the destination and app.
//! No VM settings are changed and no credentials cross this API.
use std::process::{Child, Command, Stdio};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Service {
    #[default]
    Xpra,
    RemoteApp,
}

impl Service {
    pub fn port(self) -> u16 {
        match self {
            Self::Xpra => 22,
            Self::RemoteApp => 3389,
        }
    }

    fn program(self) -> Result<&'static str, String> {
        match self {
            Self::RemoteApp if cfg!(target_os = "linux") => Ok("xfreerdp3"),
            Self::RemoteApp => Err("Windows guest apps require a Linux host with FreeRDP 3.".into()),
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
        command.spawn().map(Client).map_err(|e| format!("Could not start the app client. Check its installation. {e}"))
    }
}

pub struct Client(Child);

impl Client {
    pub fn poll(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.0.try_wait()
    }

    pub fn disconnect(&mut self) -> std::io::Result<()> {
        if self.poll()?.is_none() {
            self.0.kill()?;
        }
        self.0.wait().map(|_| ())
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
        for service in [Service::Xpra, Service::RemoteApp] {
            for bad in ["-option", "a,b", "a b", "a;id", "a?x", "a@b", "a:b", "a/b", "$(id)"] {
                assert!(service.arguments(bad, 22, "guest", "app").is_err());
                assert!(service.arguments("vm", 22, bad, "app").is_err());
                assert!(service.arguments("vm", 22, "guest", bad).is_err());
            }
        }
    }
}
