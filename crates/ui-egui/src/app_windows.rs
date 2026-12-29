//! Session-local controls for native guest application windows.
use super::*;
use boxcraft_engine::app_windows::{Bounds, Client, Service};
use boxcraft_engine::{Forward, Transport};

#[derive(Default)]
pub(super) struct Windows {
    pub shown: bool,
    service: Service,
    initialized: bool,
    host: String,
    port: String,
    user: String,
    app: String,
    client: Option<Client>,
    error: Option<String>,
    ended: bool,
}

impl Windows {
    pub fn running(&self) -> bool {
        self.client.is_some()
    }

    pub fn tracking(&self) -> bool {
        self.shown && self.running() && self.service == Service::MacWindow
    }

    pub fn bounds(&self) -> Option<Bounds> {
        self.client.as_ref()?.bounds()
    }

    pub fn disconnect(&mut self) {
        if let Some(client) = &mut self.client {
            match client.disconnect() {
                Ok(()) => {
                    self.client = None;
                    self.error = None;
                    self.ended = true;
                }
                Err(e) => self.error = Some(e.to_string()),
            }
        }
    }

    fn destination(&mut self, rules: &[Forward]) {
        let port = self.service.port();
        let forwarded = rules.iter().find(|f| f.protocol == Transport::Tcp && f.guest_port == port);
        self.host = if forwarded.is_some() { "127.0.0.1".into() } else { String::new() };
        self.port = forwarded.map_or(port, |f| f.host_port).to_string();
    }

    pub fn poll(&mut self, ctx: &Context) {
        let Some(client) = &mut self.client else { return };
        match client.poll() {
            Ok(None) => ctx.request_repaint_after(if self.service == Service::MacWindow {
                Duration::from_millis(80)
            } else {
                Duration::from_secs(1)
            }),
            Ok(Some(status)) => {
                self.client = None;
                self.ended = status.success();
                if !status.success() {
                    self.error = Some(format!(
                        "App client exited ({status}). Check the guest address, sign-in and application name."
                    ));
                }
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    fn connect(&mut self) -> Result<(), String> {
        let port = self.port.trim().parse().map_err(|_| "Enter a port from 1 to 65535.")?;
        let client = self.service.launch(self.host.trim(), port, self.user.trim(), self.app.trim())?;
        self.client = Some(client);
        Ok(())
    }

    pub fn show(&mut self, ui: &mut Ui, machine: &str, rules: &[Forward]) {
        ScrollArea::vertical().show(ui, |ui| {
            heading(ui, "Guest app windows");
            Text::new(machine.to_owned()).elide(Elide::End).show(ui);
            if action(ui, "Back to console", "monitor", Variant::SECONDARY)
                || ui.input(|i| i.key_pressed(egui::Key::Escape))
            {
                self.shown = false;
            }
            if self.running() {
                self.controls(ui);
            } else {
                self.setup(ui, rules);
            }
            if let Some(message) = &self.error {
                problem(ui, message);
            }
        });
    }
    fn controls(&mut self, ui: &mut Ui) {
        section(ui, "Local client running");
        Text::new(format!("{}@{}  ·  {}", self.user, self.host, self.port)).show(ui);
        if self.tracking() {
            if self.bounds().is_none() {
                caption(
                    ui,
                    "Waiting for the Mac app. Check the guest helper and bring the app to the front in the console.",
                );
            }
            caption(
                ui,
                "Back to console hides the app view. Choose App windows to show it again. Closing the separate window disconnects the helper.",
            );
        } else {
            caption(
                ui,
                "Wait for the guest windows to appear. You can minimize BoxCraft or return to the console and keep working.",
            );
            if cfg!(windows) && self.service == Service::RemoteApp {
                caption(
                    ui,
                    "If Windows hands the session to another Remote Desktop window, use that window to disconnect.",
                );
            }
        }
        caption(ui, "Save your work before disconnecting. Guest applications may keep running.");
        ui.horizontal_wrapped(|ui| {
            if !self.tracking() && action(ui, "Minimize BoxCraft", "monitor", Variant::PRIMARY) {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            }
            if action(ui, "Disconnect", "x_circle", Variant::SECONDARY) {
                self.disconnect();
            }
        });
    }
    fn setup(&mut self, ui: &mut Ui, rules: &[Forward]) {
        if !self.initialized {
            self.initialized = true;
            self.destination(rules);
        }
        if self.ended {
            caption(ui, "App client closed.");
        }
        ui.horizontal_wrapped(|ui| {
            for (service, label) in [
                (Service::Xpra, "Use Linux guest"),
                (Service::RemoteApp, "Use Windows guest"),
                (Service::MacWindow, "Use macOS guest"),
            ] {
                if service.supported_on_host()
                    && self.service != service
                    && action(ui, label, "monitor", Variant::SECONDARY)
                {
                    self.service = service;
                    self.destination(rules);
                    self.app.clear();
                    self.error = None;
                    self.ended = false;
                }
            }
        });
        let label = match self.service {
            Service::MacWindow => {
                section(ui, "macOS guest");
                caption(
                    ui,
                    "Install boxcraft-window in the guest and verify SSH key sign-in. Use the same guest as this console. The front window is shown from the main display, including anything covering it.",
                );
                "App bundle ID (for example com.apple.TextEdit)"
            }
            Service::Xpra => {
                section(ui, "Linux guest");
                caption(
                    ui,
                    "Install Xpra on both computers. Verify the SSH host key and configure key sign-in first. Leave the app blank to attach to a single existing session.",
                );
                "Application (for example xterm)"
            }
            Service::RemoteApp => {
                section(ui, "Windows guest");
                if cfg!(windows) {
                    caption(
                        ui,
                        "Opens a published application using Windows Remote Desktop Connection. Sign in there and verify the server certificate. Ordinary Windows desktop sharing does not publish apps.",
                    );
                } else if cfg!(target_os = "macos") {
                    caption(
                        ui,
                        "Start XQuartz and install Homebrew FreeRDP 3. Enter the published app alias without the leading bars.",
                    );
                } else {
                    caption(
                        ui,
                        "Requires xfreerdp3 and an app published by the guest. Use its alias without the leading bars.",
                    );
                }
                "Published application alias"
            }
        };
        caption(
            ui,
            "Check the destination before connecting. Use the guest address or a forwarded port on this computer.",
        );
        for (title, value) in [
            ("Guest host or IPv4 address", &mut self.host),
            ("Port", &mut self.port),
            ("Guest user", &mut self.user),
            (label, &mut self.app),
        ] {
            caption(ui, title);
            let mut field = TextField::new(title, Bind::bound(value));
            let height = field.measure_in(ui, craft_behavior::Proposal::Ideal).y;
            ui.allocate_ui(egui::vec2(ui.available_width(), height), |ui| {
                field.sizing(Sizing::Fill).show(ui);
            });
        }
        let launch = if self.service == Service::Xpra && self.app.trim().is_empty() {
            "Attach to session"
        } else {
            "Open application"
        };
        if action(ui, launch, "play", Variant::PRIMARY) {
            self.ended = false;
            self.error = self.connect().err();
            ui.ctx().request_repaint();
        }
    }
}

#[test]
fn setup_uses_only_the_matching_tcp_forward_and_can_be_cancelled_after_bad_input() {
    use std::{cell::RefCell, rc::Rc};
    let page = Rc::new(RefCell::new(Windows { shown: true, ..Default::default() }));
    let state = page.clone();
    let mut fixture = craft_ui::testing::Fixture::new(move |ui| {
        let rules = [
            Forward { protocol: Transport::Udp, host_port: 2022, guest_port: 22 },
            Forward { protocol: Transport::Tcp, host_port: 8080, guest_port: 80 },
            Forward { protocol: Transport::Tcp, host_port: 2222, guest_port: 22 },
        ];
        state.borrow_mut().show(ui, "Test guest", &rules);
    });
    fixture.window(egui::vec2(900., 720.));
    fixture.settle();
    assert_eq!(page.borrow().host, "127.0.0.1");
    assert_eq!(page.borrow().port, "2222");
    let attach = fixture.by_label("Attach to session").unwrap();
    assert!(attach.center().y < 720.);
    fixture.click(&attach);
    fixture.settle();
    assert!(page.borrow().error.is_some());
    assert!(!page.borrow().running());
    let back = fixture.by_label("Back to console").unwrap();
    fixture.click(&back);
    fixture.settle();
    assert!(!page.borrow().shown);
}

/// RemoteApp uses the RDP forward, remains an explicit launch, and Linux remains selectable.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
#[test]
fn windows_guest_selection_changes_the_port_without_connecting() {
    use std::{cell::RefCell, rc::Rc};
    let page = Rc::new(RefCell::new(Windows { shown: true, ..Default::default() }));
    let state = page.clone();
    let mut fixture = craft_ui::testing::Fixture::new(move |ui| {
        let rules = [
            Forward { protocol: Transport::Tcp, host_port: 2222, guest_port: 22 },
            Forward { protocol: Transport::Tcp, host_port: 13389, guest_port: 3389 },
        ];
        state.borrow_mut().show(ui, "Test guest", &rules);
    });
    fixture.window(egui::vec2(900., 720.));
    fixture.settle();
    let windows = fixture.by_label("Use Windows guest").unwrap();
    fixture.click(&windows);
    fixture.settle();
    assert!(page.borrow().service == Service::RemoteApp);
    assert_eq!(page.borrow().host, "127.0.0.1");
    assert_eq!(page.borrow().port, "13389");
    assert!(!page.borrow().running());
    let linux = fixture.by_label("Use Linux guest").unwrap();
    fixture.click(&linux);
    fixture.settle();
    assert!(page.borrow().service == Service::Xpra);
    assert_eq!(page.borrow().port, "2222");
    assert!(!page.borrow().running());
}
