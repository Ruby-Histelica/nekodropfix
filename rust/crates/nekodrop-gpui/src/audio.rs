// SPDX-License-Identifier: GPL-2.0-only
//! Audio sharing: Bluetooth A2DP sink control plus NekoDrop's Wi-Fi audio channel,
//! rendered in GPUI settings.
//!
//! AudioPlaybackConnector2 already owns the Windows Runtime
//! `AudioPlaybackConnection` sessions, reconnect logic and capture-path
//! watchdog. Its same-user `apc2ctl` command line is the process boundary: the
//! NekoDrop page only reads its JSON contract and sends explicit user actions.
use super::*;
pub use nekodrop_audio_link::AudioLink;
use nekodrop_audio_link::Peer as WifiPeer;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// One persistent identity per NekoDrop installation, shared by discovery and
/// the audio Hello so a multi-NIC host is one device with several endpoints.
pub(super) fn persistent_instance_id() -> String {
    let Ok(dir) = AppPaths::data_dir() else {
        return uuid::Uuid::new_v4().to_string();
    };
    let path = dir.join("app-instance-id");
    if let Ok(text) = std::fs::read_to_string(&path) {
        let id = text.trim();
        if uuid::Uuid::parse_str(id).is_ok() {
            return id.to_ascii_lowercase();
        }
    }
    let id = uuid::Uuid::new_v4().to_string();
    if std::fs::create_dir_all(&dir).is_ok() {
        let _ = std::fs::write(&path, &id);
    }
    id
}

pub(super) fn short_instance_id(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// Home bubbles from different protocols carry addresses as bare IPs,
/// `ip:port`, bracketed IPv6, or scoped IPv6. Only IPv4 can reach this UDP v4
/// audio service; return it for matching discovered audio peers and right-click.
pub(super) fn ipv4_from_address(text: &str) -> Option<std::net::Ipv4Addr> {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(addr) = text.parse::<SocketAddr>() {
        if let IpAddr::V4(ip) = addr.ip() {
            return Some(ip);
        }
    }
    let host = text
        .strip_prefix('[')
        .and_then(|t| t.split(']').next())
        .unwrap_or(text)
        .split('%')
        .next()
        .unwrap_or(text);
    host.parse::<Ipv4Addr>().ok()
}

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub alias: String,
    pub display_name: String,
    pub connected: bool,
}

#[derive(Clone, Default)]
pub struct State {
    pub devices: Vec<Device>,
    pub connected: usize,
    pub available: bool,
    pub loading: bool,
    pub busy: bool,
    pub watching: bool,
    /// The standalone home window polls apc2ctl so its device bubbles can show
    /// a Bluetooth-connected indicator even when settings were never opened.
    pub home_watching: bool,
    pub message: String,
    pub wifi_message: String,
}

#[derive(Clone, Debug, PartialEq)]
struct Snapshot {
    devices: Vec<Device>,
    connected: usize,
}

fn client_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("NEKODROP_APC2CTL") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let alias = Path::new(&local).join(r"Microsoft\WindowsApps\apc2ctl.exe");
        if alias.is_file() {
            return Some(alias);
        }
    }
    // A WindowsApps alias is normally present. Fall back to the installed
    // package directory (its version suffix changes on package updates).
    let root = Path::new(&std::env::var_os("ProgramFiles")?).join("WindowsApps");
    for entry in std::fs::read_dir(root).ok()?.flatten() {
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("N0ahTM.AudioPlaybackConnector2_")
        {
            let cli = entry
                .path()
                .join(r"AudioPlaybackConnector2.Control\AudioPlaybackConnector2.Control.exe");
            if cli.is_file() {
                return Some(cli);
            }
        }
    }
    None
}

fn run_cli(exe: &Path, args: &[&str]) -> Result<Output, String> {
    let mut command = Command::new(exe);
    command.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
        .output()
        .map_err(|error| format!("{}: {error}", exe.display()))
}

fn json_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .trim_start_matches('\u{feff}')
        .trim()
        .to_owned()
}

fn message_from_stdout(stdout: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(&json_text(stdout)).ok()?;
    value["message"]
        .as_str()
        .filter(|message| !message.is_empty())
        .map(str::to_owned)
}

fn parse_devices(stdout: &[u8]) -> Result<Snapshot, String> {
    let value: serde_json::Value = serde_json::from_str(&json_text(stdout))
        .map_err(|error| format!("apc2ctl JSON: {error}"))?;
    let list = value["devices"]
        .as_array()
        .ok_or_else(|| "apc2ctl list: missing devices array".to_string())?;
    let mut devices = Vec::with_capacity(list.len());
    for item in list {
        let id = item["id"].as_str().unwrap_or_default().to_owned();
        if id.is_empty() {
            continue;
        }
        let name = item["name"].as_str().unwrap_or_default().to_owned();
        let alias = item["alias"].as_str().unwrap_or_default().to_owned();
        let display_name = item["displayName"]
            .as_str()
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| if alias.is_empty() { name.clone() } else { alias.clone() });
        devices.push(Device {
            id,
            name,
            alias,
            display_name,
            connected: item["connected"].as_bool().unwrap_or(false),
        });
    }
    let connected = devices.iter().filter(|device| device.connected).count();
    Ok(Snapshot { devices, connected })
}

fn compact_device_name(name: &str) -> String {
    name.chars()
        .filter(|ch| !ch.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

fn bluetooth_match<'a>(snapshot: &'a Snapshot, requested: &str) -> Option<&'a Device> {
    let want = compact_device_name(requested);
    if want.is_empty() {
        return None;
    }
    let exact = snapshot.devices.iter().find(|device| {
        [&device.name, &device.alias, &device.display_name]
            .into_iter()
            .any(|label| compact_device_name(label) == want)
    });
    exact.or_else(|| {
        snapshot
            .devices
            .iter()
            .filter(|device| {
                [&device.name, &device.alias, &device.display_name]
                    .into_iter()
                    .map(|label| compact_device_name(label))
                    .any(|label| {
                        label.len() >= 4 && (want.contains(&label) || label.contains(&want))
                    })
            })
            .max_by_key(|device| compact_device_name(&device.name).len())
    })
}

/// The indicator must never spread to a different phone merely because its
/// short display name is contained in the connected phone's longer name (for
/// example "iPhone" inside "iPhone 15 Pro Max"). Exact compact equality is
/// always accepted; a containment match is used only for a sufficiently long
/// device name, which covers a truncated share name for the user's Xiaomi.
pub(super) fn bluetooth_connected_match(devices: &[Device], requested: &str) -> bool {
    let want = compact_device_name(requested);
    if want.is_empty() {
        return false;
    }
    let long_enough_for_contains = want.chars().count() >= 8;
    devices.iter().filter(|device| device.connected).any(|device| {
        [&device.name, &device.alias, &device.display_name]
            .into_iter()
            .map(|label| compact_device_name(label))
            .any(|label| {
                label == want
                    || (long_enough_for_contains
                        && label.len() >= 4
                        && (want.contains(&label) || label.contains(&want)))
            })
    })
}

fn wifi_audio_active_for(status: &nekodrop_audio_link::Status, ip: std::net::Ipv4Addr) -> bool {
    let sending = status.sender_target.as_ref().is_some_and(|target| {
        matches!(target.addr.ip(), std::net::IpAddr::V4(remote) if remote == ip)
    });
    let receiving =
        ipv4_from_address(&status.receiver_from).is_some_and(|remote| remote == ip);
    sending || receiving
}

fn query_snapshot() -> Result<Snapshot, String> {
    let exe = client_path().ok_or_else(|| L::t("audio.missing"))?;
    let output = run_cli(&exe, &["list", "--json", "--raw"])?;
    if !output.status.success() {
        return Err(message_from_stdout(&output.stdout)
            .unwrap_or_else(|| format!("apc2ctl list exited with {}", output.status)));
    }
    parse_devices(&output.stdout)
}

fn perform_action(action: &str, id: &str) -> Result<(String, Snapshot), String> {
    let exe = client_path().ok_or_else(|| L::t("audio.missing"))?;
    let output = run_cli(&exe, &[action, "--id", id, "--json", "--raw"])?;
    let message = message_from_stdout(&output.stdout).unwrap_or_default();
    if !output.status.success() {
        return Err(if message.is_empty() {
            format!("apc2ctl {action} exited with {}", output.status)
        } else {
            message
        });
    }
    let snapshot = query_snapshot()?;
    Ok((message, snapshot))
}

impl State {
    fn apply_snapshot(&mut self, snapshot: Snapshot) {
        self.devices = snapshot.devices;
        self.connected = snapshot.connected;
        self.available = true;
    }

    fn apply_error(&mut self, error: String) {
        self.available = false;
        self.devices.clear();
        self.connected = 0;
        self.message = error;
    }
}

impl Ui {
    /// Home polls the already-paired Bluetooth audio backend independently of
    /// the settings window. This drives only the device-bubble indicator; a
    /// failed/missing backend simply clears connected devices and never opens
    /// a dialog or navigates away from home.
    pub(super) fn audio_watch_home(&mut self, cx: &mut Context<Self>) {
        if self.audio.home_watching {
            return;
        }
        self.audio.home_watching = true;
        if self.demo {
            self.audio.available = true;
            self.audio.connected = 1;
            self.audio.devices = vec![Device {
                id: "demo:home-bt".into(),
                name: "iPhone 15 Pro Max".into(),
                alias: String::new(),
                display_name: "iPhone 15 Pro Max".into(),
                connected: true,
            }];
            return;
        }
        cx.spawn(async move |weak, cx| loop {
            let result = cx
                .background_executor()
                .spawn(async { query_snapshot() })
                .await;
            let alive = weak
                .update(cx, |ui, cx| {
                    match result {
                        Ok(snapshot) => ui.audio.apply_snapshot(snapshot),
                        Err(error) => ui.audio.apply_error(error),
                    }
                    cx.notify();
                })
                .is_ok();
            if !alive {
                break;
            }
            cx.background_executor()
                .timer(std::time::Duration::from_secs(2))
                .await;
        })
        .detach();
    }

    /// Read the audio backend without blocking GPUI. Called when the page is
    /// opened, by its Refresh button and by a three-second timer while visible.
    pub(super) fn audio_refresh(&mut self, cx: &mut Context<Self>) {
        if self.audio.loading || self.audio.busy {
            return;
        }
        if self.demo {
            self.audio.available = true;
            self.audio.connected = 1;
            self.audio.devices = vec![
                Device {
                    id: "demo:phone".into(),
                    name: "Xiaomi 12S".into(),
                    alias: String::new(),
                    display_name: "Xiaomi 12S".into(),
                    connected: true,
                },
                Device {
                    id: "demo:pc".into(),
                    name: "Surface Studio".into(),
                    alias: String::new(),
                    display_name: "Surface Studio".into(),
                    connected: false,
                },
            ];
            return;
        }
        if !self.audio.watching {
            self.audio.watching = true;
            if let Err(error) = self.audio_link.discover() {
                self.audio.wifi_message = error;
            }
            cx.spawn(async move |weak, cx| loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(3))
                    .await;
                let alive = weak
                    .update(cx, |ui, cx| {
                        if ui.page == Settings
                            && ui.tab == navigation::AUDIO
                            && !ui.audio.loading
                            && !ui.audio.busy
                        {
                            ui.audio_refresh(cx);
                        }
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            })
            .detach();
        }
        self.audio.loading = true;
        self.audio.message.clear();
        cx.spawn(async move |weak, cx| {
            let result = cx.background_executor().spawn(async { query_snapshot() }).await;
            let _ = weak.update(cx, |ui, cx| {
                ui.audio.loading = false;
                match result {
                    Ok(snapshot) => ui.audio.apply_snapshot(snapshot),
                    Err(error) => ui.audio.apply_error(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn audio_wifi_receiver_toggle(&mut self, cx: &mut Context<Self>) {
        self.audio.wifi_message.clear();
        let enabled = self.audio_link.status().receiver_enabled;
        let result = if enabled {
            self.audio_link.stop_receiver();
            Ok(())
        } else {
            self.audio_link.start_receiver()
        };
        if let Err(error) = result {
            self.audio.wifi_message = error;
        }
        cx.notify();
    }

    pub(super) fn audio_wifi_discover(&mut self, cx: &mut Context<Self>) {
        self.audio.wifi_message.clear();
        if let Err(error) = self.audio_link.discover() {
            self.audio.wifi_message = error;
        }
        // The transport is global and cannot call cx.notify itself. Repaint a
        // few times during/after the 1.6 second discovery so results appear.
        cx.spawn(async move |weak, cx| {
            for _ in 0..7 {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(300))
                    .await;
                if weak.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    pub(super) fn audio_wifi_send(&mut self, peer: WifiPeer, cx: &mut Context<Self>) {
        self.audio.wifi_message.clear();
        if let Err(error) = self.audio_link.start_sending(&peer) {
            self.audio.wifi_message = error;
        }
        cx.notify();
    }

    /// Home bubbles carry an address from whichever file-sharing protocol saw
    /// them. Use a discovered audio peer for the same IP when available (its
    /// advertised custom name and app id win), otherwise connect directly to
    /// the standard audio port and let the receiver show our Hello name.
    pub(super) fn audio_wifi_send_ip(
        &mut self,
        name: String,
        ip: std::net::Ipv4Addr,
        cx: &mut Context<Self>,
    ) {
        let found = self
            .audio_link
            .status()
            .peers
            .into_iter()
            .find(|peer| matches!(peer.addr.ip(), std::net::IpAddr::V4(v) if v == ip));
        let peer = found.unwrap_or_else(|| WifiPeer {
            id: String::new(),
            name,
            addr: std::net::SocketAddr::from((ip, nekodrop_audio_link::AUDIO_PORT)),
        });
        self.audio_wifi_send(peer, cx);
    }

    pub(super) fn audio_wifi_stop(&mut self, cx: &mut Context<Self>) {
        self.audio.wifi_message.clear();
        self.audio_link.stop_sending();
        cx.notify();
    }

    /// Disconnect only the currently playing Wi-Fi sender. The receiver stays
    /// enabled/listening and will accept a new stream after that sender has
    /// gone quiet for the normal timeout window.
    pub(super) fn audio_wifi_disconnect_receiver(&mut self, cx: &mut Context<Self>) {
        self.audio.wifi_message.clear();
        self.audio_link.disconnect_receiver();
        cx.notify();
    }

    /// A small badge is drawn on a nearby bubble when we are sending Wi-Fi
    /// audio to its IPv4 address, receiving Wi-Fi audio from it, or its paired
    /// Bluetooth A2DP device is connected. The glyph distinguishes the two
    /// transports while using the same visual weight as the default-device star.
    pub(super) fn audio_indicator_glyph(
        &self,
        device: &serde_json::Value,
    ) -> Option<&'static str> {
        let link = self.audio_link.status();
        if let Some(ip) = device["address"].as_str().and_then(ipv4_from_address) {
            if wifi_audio_active_for(&link, ip) {
                return Some("\u{e767}");
            }
        }
        if bluetooth_connected_match(
            &self.audio.devices,
            device["name"].as_str().unwrap_or_default(),
        ) {
            return Some("\u{e702}");
        }
        None
    }

    /// Right-clicking a phone (non-NekoDrop device) offers Bluetooth A2DP
    /// receive instead of the Wi-Fi audio action. Reuse the running
    /// AudioPlaybackConnector2 apc2ctl backend and report the result as a
    /// notification so the home window does not need to open settings.
    pub(super) fn audio_bluetooth_receive(&mut self, name: String, cx: &mut Context<Self>) {
        if self.demo {
            if self.audio_demo_set_bluetooth_connected(&name, true) {
                cx.notify();
            }
            return;
        }
        let requested = name.clone();
        cx.spawn(async move |weak, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let snapshot = query_snapshot()?;
                    let target = bluetooth_match(&snapshot, &requested)
                        .cloned()
                        .ok_or_else(|| L::t("audio.btNotFound"))?;
                    let (message, snapshot) = perform_action("connect", &target.id)?;
                    Ok::<(String, Snapshot), String>((
                        if message.is_empty() {
                            L::t("audio.done")
                        } else {
                            message
                        },
                        snapshot,
                    ))
                })
                .await;
            let _ = weak.update(cx, |ui, cx| {
                let body = match result {
                    Ok((message, snapshot)) => {
                        ui.audio.apply_snapshot(snapshot);
                        message
                    }
                    Err(error) => L::f("audio.btFailed", &[&error]),
                };
                ui.audio.message = body.clone();
                let _ = nekodrop_win_shell::toast::show_toast(
                    &nekodrop_win_shell::contract::ToastPayload::Copied {
                        title: "NekoDrop".into(),
                        body,
                    },
                );
                cx.notify();
            });
        })
        .detach();
    }

    fn audio_demo_set_bluetooth_connected(&mut self, name: &str, connected: bool) -> bool {
        let snapshot = Snapshot {
            devices: self.audio.devices.clone(),
            connected: self.audio.connected,
        };
        let Some(id) = bluetooth_match(&snapshot, name).map(|device| device.id.clone()) else {
            return false;
        };
        let Some(device) = self.audio.devices.iter_mut().find(|device| device.id == id) else {
            return false;
        };
        device.connected = connected;
        self.audio.connected = self.audio.devices.iter().filter(|d| d.connected).count();
        true
    }

    /// Disconnect a Bluetooth A2DP receiver from the phone's home context menu.
    /// Only an already connected device is accepted; a stale menu cannot send a
    /// disconnect to a merely paired/offline device.
    pub(super) fn audio_bluetooth_disconnect(&mut self, name: String, cx: &mut Context<Self>) {
        if self.demo {
            if self.audio_demo_set_bluetooth_connected(&name, false) {
                cx.notify();
            }
            return;
        }
        let requested = name.clone();
        cx.spawn(async move |weak, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let snapshot = query_snapshot()?;
                    let mut connected = snapshot.clone();
                    connected.devices.retain(|device| device.connected);
                    let target = bluetooth_match(&connected, &requested)
                        .cloned()
                        .ok_or_else(|| L::t("audio.btNotConnected"))?;
                    let (message, snapshot) = perform_action("disconnect", &target.id)?;
                    Ok::<(String, Snapshot), String>((
                        if message.is_empty() {
                            L::t("audio.done")
                        } else {
                            message
                        },
                        snapshot,
                    ))
                })
                .await;
            let _ = weak.update(cx, |ui, cx| {
                let body = match result {
                    Ok((message, snapshot)) => {
                        ui.audio.apply_snapshot(snapshot);
                        message
                    }
                    Err(error) => L::f("audio.btFailed", &[&error]),
                };
                ui.audio.message = body.clone();
                let _ = nekodrop_win_shell::toast::show_toast(
                    &nekodrop_win_shell::contract::ToastPayload::Copied {
                        title: "NekoDrop".into(),
                        body,
                    },
                );
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn audio_action(
        &mut self,
        action: &'static str,
        id: String,
        cx: &mut Context<Self>,
    ) {
        if self.audio.busy || self.audio.loading {
            return;
        }
        if self.demo {
            return;
        }
        self.audio.busy = true;
        self.audio.message = L::t("audio.working");
        cx.spawn(async move |weak, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { perform_action(action, &id) })
                .await;
            let _ = weak.update(cx, |ui, cx| {
                ui.audio.busy = false;
                match result {
                    Ok((message, snapshot)) => {
                        ui.audio.apply_snapshot(snapshot);
                        ui.audio.message = if message.is_empty() {
                            L::t("audio.done")
                        } else {
                            message
                        };
                    }
                    Err(error) => {
                        ui.audio.message = error;
                        ui.audio_refresh(cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn audio_page(&self, cx: &mut Context<Self>) -> Div {
        let mut top = 16.;
        let mut root = div().relative().w_full();

        let link = self.audio_link.status();
        let mut wifi = forms::Group::new().title(L::t("audio.wifi.title"));
        let receiver_hint = if !link.receiver_error.is_empty() {
            L::f("audio.wifi.error", &[&link.receiver_error])
        } else if link.receiver_enabled {
            if link.receiver_from.is_empty() {
                L::t("audio.wifi.listening")
            } else {
                let who = if link.receiver_from_name.is_empty() {
                    link.receiver_from.clone()
                } else {
                    format!("{} ({})", link.receiver_from_name, link.receiver_from)
                };
                let from = L::f("audio.wifi.from", &[&who]);
                if link.receiver_format.is_empty() {
                    from
                } else {
                    format!("{from} · {}", link.receiver_format)
                }
            }
        } else {
            L::t("audio.wifi.receiveHint")
        };
        let middle = wifi.row(cx, L::t("audio.wifi.receive"), receiver_hint, 44., false);
        wifi.child(click(
            pages::toggle(482., middle - 10., link.receiver_enabled, self.still),
            92420,
            cx,
            |s, _, cx| s.audio_wifi_receiver_toggle(cx),
        ));

        if let Some(peer) = &link.sender_target {
            let title = L::f("audio.wifi.sendingTo", &[&peer.name]);
            let hint = if link.sender_format.is_empty() {
                peer.addr.to_string()
            } else {
                format!("{} · {}", peer.addr, link.sender_format)
            };
            let middle = wifi.row(cx, title, hint, 116., false);
            wifi.child(click(
                button(404., middle - 15., 116., 30., L::t("audio.wifi.stop"), false),
                92421,
                cx,
                |s, _, cx| s.audio_wifi_stop(cx),
            ));
        } else {
            let hint = if link.scanning {
                L::t("audio.wifi.scanning")
            } else {
                L::t("audio.wifi.sendHint")
            };
            let middle = wifi.row(cx, L::t("audio.wifi.sendTitle"), hint, 116., false);
            let scan_text = if link.scanning {
                L::t("audio.wifi.scanning")
            } else {
                L::t("audio.wifi.find")
            };
            let scan = button(404., middle - 15., 116., 30., scan_text, false);
            if link.scanning {
                wifi.child(at(404., middle - 15., 116., 30.).child(scan.opacity(0.45)));
            } else {
                wifi.child(click(scan, 92422, cx, |s, _, cx| s.audio_wifi_discover(cx)));
            }
            if !link.scan_error.is_empty() {
                let error = L::f("audio.wifi.error", &[&link.scan_error]);
                wifi.append(40., at(32., 13., 488., 20.).child(txt(0., 10., 488., error, 11., RED)));
            }
            if !link.sender_error.is_empty() {
                let error = L::f("audio.wifi.error", &[&link.sender_error]);
                wifi.append(40., at(32., 13., 488., 20.).child(txt(0., 10., 488., error, 11., RED)));
            }
            if link.peers.is_empty() {
                if !link.scanning {
                    let note = L::t("audio.wifi.noPeers");
                    wifi.append(54., at(32., 10., 488., 44.).child(forms::note(0., 0., 488., 44., note)));
                }
            } else {
                for (i, peer) in link.peers.iter().enumerate() {
                    // This row is appended as an absolute group child; give
                    // its root a real hit-test box for the nested Send button.
                    let mut row = div().relative().size_full().child(forms::rule(32., 0.));
                    row = row
                        .child(strong(txt(32., 21., 330., peer.name.clone(), 13., INK)))
                        .child(txt(
                            32.,
                            43.,
                            330.,
                            format!(
                                "{} · {} · ID {}",
                                L::t("audio.wifi.found"),
                                peer.addr,
                                short_instance_id(&peer.id)
                            ),
                            11.,
                            SUB,
                        ));
                    let send = button(420., 17., 88., 30., L::t("audio.wifi.send"), true);
                    let clicked = peer.clone();
                    row = row.child(click(send, 92430 + i * 2, cx, move |s, _, cx| {
                        s.audio_wifi_send(clicked.clone(), cx)
                    }));
                    wifi.append(64., row);
                }
            }
        }
        if !self.audio.wifi_message.is_empty() {
            let error = L::f("audio.wifi.error", &[&self.audio.wifi_message]);
            wifi.append(40., at(32., 13., 488., 20.).child(txt(0., 10., 488., error, 11., RED)));
        }
        let wifi_note = L::t("audio.wifi.note");
        let detail = forms::height(cx, &wifi_note, 488.);
        wifi.append(
            18. + detail,
            at(32., 10., 488., detail).child(forms::note(0., 0., 488., detail, wifi_note)),
        );
        root = wifi.place(root, &mut top);

        let status = if self.audio.busy || self.audio.loading {
            L::t("audio.working")
        } else if !self.audio.available {
            L::t("audio.unavailable")
        } else if self.audio.connected > 0 {
            L::f("audio.connected", &[&self.audio.connected])
        } else {
            L::t("audio.ready")
        };
        let status_color = if self.audio.available { GREEN } else { SUB };
        let mut overview = forms::Group::new().title(L::t("audio.title"));
        let middle = overview.row(cx, L::t("audio.status"), L::t("audio.hint"), 140., false);
        overview.child(
            at(360., middle - 14., 160., 28.)
                .flex()
                .items_center()
                .justify_end()
                .child(label(status, 12., status_color)),
        );
        root = overview.place(root, &mut top);

        let mut devices = forms::Group::new().title(L::t("audio.devices"));
        if self.audio.loading && self.audio.devices.is_empty() {
            devices.append(54., at(32., 22., 470., 24.).child(label(L::t("audio.loading"), 12., SUB)));
        } else if !self.audio.available {
            let hint = if self.audio.message.is_empty() {
                L::t("audio.missing")
            } else {
                self.audio.message.clone()
            };
            devices.append(78., at(32., 20., 470., 54.).child(forms::note(0., 0., 470., 51., hint)));
        } else if self.audio.devices.is_empty() {
            devices.append(78., at(32., 20., 470., 54.).child(forms::note(0., 0., 470., 51., L::t("audio.noDevices"))));
        } else {
            for (i, device) in self.audio.devices.iter().enumerate() {
                let h = 64.;
                let name = if device.display_name.is_empty() {
                    if device.alias.is_empty() { &device.name } else { &device.alias }
                } else {
                    &device.display_name
                };
                let mut row = div().when(i > 0, |d| d.child(forms::rule(32., 0.)));
                row = row
                    .child(strong(txt(32., 21., 320., name.clone(), 13., INK)))
                    .child(txt(
                        32.,
                        43.,
                        320.,
                        if device.connected { L::t("audio.connectedBadge") } else { L::t("audio.pairedBadge") },
                        11.,
                        if device.connected { GREEN } else { SUB },
                    ));
                let (action, label, primary) = if device.connected {
                    ("disconnect", L::t("audio.disconnect"), false)
                } else {
                    ("connect", L::t("audio.connect"), true)
                };
                let w = 88.;
                let connect = button(512. - w, 16., w, 30., label, primary);
                let connect_id = 92410 + i * 2;
                if self.audio.busy || self.audio.loading {
                    row = row.child(at(512. - w, 16., w, 30.).child(connect.opacity(0.45)));
                } else {
                    let id = device.id.clone();
                    row = row.child(click(connect, connect_id, cx, move |s, _, cx| {
                        s.audio_action(action, id.clone(), cx)
                    }));
                }
                if device.connected {
                    let restart = button(512. - w * 2. - 8., 16., w, 30., L::t("audio.restart"), false);
                    let restart_id = connect_id + 1;
                    if self.audio.busy || self.audio.loading {
                        row = row.child(at(512. - w * 2. - 8., 16., w, 30.).child(restart.opacity(0.45)));
                    } else {
                        let id = device.id.clone();
                        row = row.child(click(restart, restart_id, cx, move |s, _, cx| {
                            s.audio_action("refresh-audio", id.clone(), cx)
                        }));
                    }
                }
                devices.append(h, row);
            }
        }
        root = devices.place(root, &mut top);

        let mut tips = forms::Group::new().title(L::t("audio.help"));
        let refresh = button(420., 16., 92., 30., L::t("audio.refresh"), false);
        if self.audio.loading {
            tips.child(at(420., 16., 92., 30.).child(refresh.opacity(0.45)));
        } else {
            tips.child(click(refresh, 92400, cx, |s, _, cx| s.audio_refresh(cx)));
        }
        let note = L::t("audio.note");
        let detail = forms::height(cx, &note, 484.);
        tips.child(at(32., 54., 488., detail).child(forms::note(0., 0., 484., detail, note)));
        root = tips.place(root, &mut top);

        // Section content uses absolutely-placed cards, so its root must carry
        // the real content height for the settings scrollbar to see overflow.
        root.h(px(top))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::core::prelude::v1::test]
    fn parses_audio_cli_list_and_counts_connected_devices() {
        let input = br#"{"devices":[
            {"id":"bt:phone","name":"Pixel 9","alias":"","displayName":"Pixel 9","connected":true,"known":true,"privacyRedacted":false},
            {"id":"bt:pc","name":"Other PC","alias":"Studio PC","displayName":"Studio PC","connected":false,"known":true,"privacyRedacted":false}
        ]}"#;
        let snapshot = parse_devices(input).expect("valid list JSON");
        assert_eq!(snapshot.devices.len(), 2);
        assert_eq!(snapshot.connected, 1);
        assert_eq!(snapshot.devices[1].display_name, "Studio PC");
    }

    #[::core::prelude::v1::test]
    fn audio_cli_missing_arrays_or_empty_ids_are_not_invented() {
        assert!(parse_devices(br#"{"error":"x"}"#).is_err());
        let snapshot = parse_devices(br#"{"devices":[{"name":"no id"}]}"#).unwrap();
        assert!(snapshot.devices.is_empty());
    }

    #[::core::prelude::v1::test]
    fn home_address_formats_yield_the_right_ipv4_audio_target() {
        use std::net::Ipv4Addr;
        assert_eq!(
            ipv4_from_address("192.0.2.49"),
            Some(Ipv4Addr::new(192, 168, 10, 49))
        );
        assert_eq!(
            ipv4_from_address("192.0.2.49:53317"),
            Some(Ipv4Addr::new(192, 168, 10, 49))
        );
        assert_eq!(
            ipv4_from_address(" 10.0.0.7%12 "),
            Some(Ipv4Addr::new(10, 0, 0, 7))
        );
        assert_eq!(ipv4_from_address("[fe80::1]:39876"), None);
        assert_eq!(ipv4_from_address(""), None);
        assert_eq!(ipv4_from_address("not an ip"), None);
        assert_eq!(short_instance_id("01234567-89ab-cdef"), "01234567");
        assert_eq!(short_instance_id("abc"), "abc");
    }

    #[::core::prelude::v1::test]
    fn phone_share_name_can_match_its_paired_bluetooth_device() {
        let snapshot = Snapshot {
            devices: vec![
                Device {
                    id: "bt:other".into(),
                    name: "Another Phone".into(),
                    alias: String::new(),
                    display_name: "Another Phone".into(),
                    connected: false,
                },
                Device {
                    id: "bt:mi".into(),
                    name: "Example Phone 12S".into(),
                    alias: String::new(),
                    display_name: "Example Phone 12S".into(),
                    connected: false,
                },
            ],
            connected: 0,
        };
        assert_eq!(
            bluetooth_match(&snapshot, "Example Phone")
                .map(|device| device.id.as_str()),
            Some("bt:mi")
        );
        assert_eq!(
            bluetooth_match(&snapshot, "another phone")
                .map(|device| device.id.as_str()),
            Some("bt:other")
        );
        assert!(bluetooth_match(&snapshot, "不存在的手机").is_none());
    }

    #[::core::prelude::v1::test]
    fn connected_audio_indicator_does_not_infect_a_different_iphone() {
        let devices = vec![
            Device {
                id: "bt:iphone".into(),
                name: "iPhone 15 Pro Max".into(),
                alias: String::new(),
                display_name: "iPhone 15 Pro Max".into(),
                connected: true,
            },
            Device {
                id: "bt:xiaomi".into(),
                name: "Example Phone 12S".into(),
                alias: String::new(),
                display_name: "Example Phone 12S".into(),
                connected: true,
            },
        ];
        assert!(bluetooth_connected_match(&devices, "iPhone 15 Pro Max"));
        assert!(!bluetooth_connected_match(&devices, "iPhone"));
        assert!(bluetooth_connected_match(&devices, "Example Phone"));
        assert!(!bluetooth_connected_match(&devices, "Another iPhone"));
    }

    #[::core::prelude::v1::test]
    fn wifi_audio_indicator_tracks_send_and_receive_ip() {
        use std::net::Ipv4Addr;
        let link = AudioLink::new();
        let mut status = link.status();
        let remote = Ipv4Addr::new(192, 168, 1, 44);
        let other = Ipv4Addr::new(192, 168, 1, 45);
        status.sender_target = Some(nekodrop_audio_link::Peer {
            id: "remote-app".into(),
            name: "Remote PC".into(),
            addr: "192.168.1.44:39876".parse().unwrap(),
        });
        assert!(wifi_audio_active_for(&status, remote));
        assert!(!wifi_audio_active_for(&status, other));
        status.sender_target = None;
        status.receiver_from = "192.168.1.45:49876".into();
        assert!(wifi_audio_active_for(&status, other));
        assert!(!wifi_audio_active_for(&status, remote));
        status.receiver_from.clear();
        assert!(!wifi_audio_active_for(&status, other));
    }

    #[::core::prelude::v1::test]
    #[ignore = "requires the local AudioPlaybackConnector2 apc2ctl backend"]
    fn live_audio_cli_list_is_readable_through_the_same_contract() {
        let snapshot = query_snapshot().expect("local audio backend should answer");
        assert!(!snapshot.devices.is_empty());
        assert_eq!(
            snapshot.connected,
            snapshot.devices.iter().filter(|device| device.connected).count()
        );
    }
}
