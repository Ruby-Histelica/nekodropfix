// SPDX-License-Identifier: GPL-2.0-only
//! NekoDrop Wi-Fi audio channel: PC-to-PC system-audio streaming on one LAN.
//!
//! Sender: default playback endpoint WASAPI loopback -> raw PCM UDP datagrams.
//! Receiver: bounded jitter ring -> default playback endpoint (WASAPI shared
//! mode with rate/channel conversion). Receivers answer LAN discovery probes,
//! so the UI needs no manual IP entry in the common case.
mod protocol;
mod wasapi;

pub use protocol::{
    discovery_targets, AudioFormat, AudioRing, Peer, SampleFormat, AUDIO_PORT, DISCOVERY_REQUEST,
    MAX_PAYLOAD,
};

use protocol::{
    decode_advertisement, decode_audio, decode_hello, encode_advertisement, encode_audio,
    encode_hello,
};
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use uuid::Uuid;
use wasapi::{Capture, Playback};

const ACTIVE_TIMEOUT: Duration = Duration::from_secs(2);
const SCAN_TIME: Duration = Duration::from_millis(1600);
const SCAN_INTERVAL: Duration = Duration::from_millis(220);
const RING_BYTES: usize = 512 * 1024;

#[derive(Clone, Debug, Default)]
pub struct Status {
    pub receiver_enabled: bool,
    pub receiver_error: String,
    /// Non-empty only while audio is actively arriving and being played.
    pub receiver_from: String,
    /// Stable NekoDrop app id and custom name announced by the active sender.
    pub receiver_from_id: String,
    pub receiver_from_name: String,
    pub receiver_format: String,
    pub receiver_packets: u64,
    pub receiver_lost: u64,
    pub sender_target: Option<Peer>,
    pub sender_error: String,
    pub sender_format: String,
    pub sender_packets: u64,
    pub scanning: bool,
    pub scan_error: String,
    pub peers: Vec<Peer>,
}

struct Service {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl Service {
    fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

struct Inner {
    status: Arc<Mutex<Status>>,
    receiver: Mutex<Option<Service>>,
    sender: Mutex<Option<Service>>,
    discovery: Mutex<Option<Service>>,
    background_discovery: Mutex<Option<Service>>,
    /// Monotonic request counter observed by receiver_loop. Incrementing it
    /// drops only the current sender/playback while leaving the receiver
    /// socket listening for a future stream.
    receiver_disconnect: Arc<AtomicU64>,
    instance_id: String,
    name: Arc<Mutex<String>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        let handles = [
            self.receiver
                .get_mut()
                .unwrap_or_else(|error| error.into_inner())
                .take(),
            self.sender
                .get_mut()
                .unwrap_or_else(|error| error.into_inner())
                .take(),
            self.discovery
                .get_mut()
                .unwrap_or_else(|error| error.into_inner())
                .take(),
            self.background_discovery
                .get_mut()
                .unwrap_or_else(|error| error.into_inner())
                .take(),
        ];
        for handle in handles.into_iter().flatten() {
            handle.stop();
        }
    }
}

#[derive(Clone)]
pub struct AudioLink {
    inner: Arc<Inner>,
}

impl Default for AudioLink {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioLink {
    pub fn new() -> Self {
        let hostname = std::env::var("COMPUTERNAME")
            .ok()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| "Windows PC".into());
        Self::with_identity(Uuid::new_v4().to_string(), hostname)
    }

    /// Identity is owned by the caller so NekoDrop can persist it and give
    /// every installation a stable app id across restarts and protocol windows.
    pub fn with_identity(instance_id: String, name: String) -> Self {
        Self {
            inner: Arc::new(Inner {
                status: Arc::new(Mutex::new(Status::default())),
                receiver: Mutex::new(None),
                sender: Mutex::new(None),
                discovery: Mutex::new(None),
                background_discovery: Mutex::new(None),
                receiver_disconnect: Arc::new(AtomicU64::new(0)),
                instance_id,
                name: Arc::new(Mutex::new(name)),
            }),
        }
    }

    pub fn instance_id(&self) -> String {
        self.inner.instance_id.clone()
    }

    /// The user-visible device name in Settings → General, not the Windows
    /// hostname. Discovery advertisements and sender Hello packets read the
    /// latest value so a rename applies immediately.
    pub fn set_name(&self, name: &str) {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return;
        }
        *self
            .inner
            .name
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = trimmed.to_owned();
    }

    pub fn status(&self) -> Status {
        self.inner
            .status
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn stop_receiver(&self) {
        let handle = self
            .inner
            .receiver
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(handle) = handle {
            handle.stop();
        }
        let mut status = self
            .inner
            .status
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        status.receiver_enabled = false;
        status.receiver_from.clear();
        status.receiver_from_id.clear();
        status.receiver_from_name.clear();
        status.receiver_format.clear();
        status.receiver_error.clear();
    }

    /// Drop the current incoming sender and release its playback stream while
    /// keeping the UDP receiver enabled. Packets from that sender are ignored
    /// until it has been silent for one normal ACTIVE_TIMEOUT window, so an
    /// explicitly disconnected stream does not immediately reconnect itself.
    pub fn disconnect_receiver(&self) -> bool {
        let active = {
            let status = self
                .inner
                .status
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            !status.receiver_from.is_empty()
        };
        if !active {
            return false;
        }
        self.inner
            .receiver_disconnect
            .fetch_add(1, Ordering::SeqCst);
        true
    }

    pub fn start_receiver(&self) -> Result<(), String> {
        let mut slot = self
            .inner
            .receiver
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if slot.is_some() && self.status().receiver_enabled {
            return Ok(());
        }
        if let Some(old) = slot.take() {
            old.stop();
        }
        let socket = UdpSocket::bind(("0.0.0.0", AUDIO_PORT))
            .map_err(|error| format!("无法监听 UDP {AUDIO_PORT}：{error}"))?;
        socket
            .set_nonblocking(true)
            .map_err(|error| format!("无法设置音频接收为非阻塞：{error}"))?;
        {
            let mut status = self
                .inner
                .status
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            status.receiver_enabled = true;
            status.receiver_error.clear();
            status.receiver_from.clear();
            status.receiver_from_id.clear();
            status.receiver_from_name.clear();
            status.receiver_format.clear();
            status.receiver_packets = 0;
            status.receiver_lost = 0;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let status = self.inner.status.clone();
        let disconnect = self.inner.receiver_disconnect.clone();
        let instance_id = self.inner.instance_id.clone();
        let name = self.inner.name.clone();
        let spawned = thread::Builder::new()
            .name("nekodrop-audio-rx".into())
            .spawn(move || {
                if let Err(error) = receiver_loop(
                    socket,
                    thread_stop.clone(),
                    status.clone(),
                    instance_id,
                    name,
                    disconnect,
                ) {
                    if !thread_stop.load(Ordering::SeqCst) {
                        let mut status = status.lock().unwrap_or_else(|error| error.into_inner());
                        status.receiver_enabled = false;
                        status.receiver_from.clear();
                        status.receiver_from_id.clear();
                        status.receiver_from_name.clear();
                        status.receiver_format.clear();
                        status.receiver_error = error;
                    }
                }
            });
        match spawned {
            Ok(join) => {
                *slot = Some(Service {
                    stop,
                    join: Some(join),
                });
                Ok(())
            }
            Err(error) => {
                let mut status = self
                    .inner
                    .status
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                status.receiver_enabled = false;
                status.receiver_error = format!("无法启动音频接收线程：{error}");
                Err(status.receiver_error.clone())
            }
        }
    }

    pub fn stop_sending(&self) {
        let handle = self
            .inner
            .sender
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(handle) = handle {
            handle.stop();
        }
        let mut status = self
            .inner
            .status
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        status.sender_target = None;
        status.sender_format.clear();
        status.sender_error.clear();
    }

    pub fn start_sending(&self, peer: &Peer) -> Result<(), String> {
        self.stop_sending();
        let socket = UdpSocket::bind(("0.0.0.0", 0))
            .map_err(|error| format!("无法创建音频发送 UDP：{error}"))?;
        {
            let mut status = self
                .inner
                .status
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            status.sender_target = Some(peer.clone());
            status.sender_error.clear();
            status.sender_format.clear();
            status.sender_packets = 0;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let status = self.inner.status.clone();
        let peer = peer.clone();
        let instance_id = self.inner.instance_id.clone();
        let name = self.inner.name.clone();
        let spawned = thread::Builder::new()
            .name("nekodrop-audio-tx".into())
            .spawn(move || {
                if let Err(error) = sender_loop(
                    socket,
                    &peer,
                    thread_stop.clone(),
                    status.clone(),
                    instance_id,
                    name,
                ) {
                    if !thread_stop.load(Ordering::SeqCst) {
                        let mut status = status.lock().unwrap_or_else(|error| error.into_inner());
                        status.sender_target = None;
                        status.sender_format.clear();
                        status.sender_error = error;
                    }
                }
            });
        match spawned {
            Ok(join) => {
                *self
                    .inner
                    .sender
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = Some(Service {
                    stop,
                    join: Some(join),
                });
                Ok(())
            }
            Err(error) => {
                let mut status = self
                    .inner
                    .status
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                status.sender_target = None;
                status.sender_error = format!("无法启动音频发送线程：{error}");
                Err(status.sender_error.clone())
            }
        }
    }

    pub fn discover(&self) -> Result<(), String> {
        let mut slot = self
            .inner
            .discovery
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let still_scanning = slot
            .as_ref()
            .and_then(|service| service.join.as_ref())
            .is_some_and(|join| !join.is_finished());
        if still_scanning {
            return Ok(());
        }
        // A finished scan leaves its joined handle behind. Retire it so the
        // Find PCs button can scan again after receivers start listening.
        if let Some(old) = slot.take() {
            old.stop();
        }
        let socket = UdpSocket::bind(("0.0.0.0", 0))
            .map_err(|error| format!("无法创建音频发现 UDP：{error}"))?;
        socket
            .set_nonblocking(true)
            .map_err(|error| format!("无法设置音频发现为非阻塞：{error}"))?;
        socket
            .set_broadcast(true)
            .map_err(|error| format!("无法开启 UDP 广播：{error}"))?;
        {
            let mut status = self
                .inner
                .status
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            status.scanning = true;
            status.scan_error.clear();
            status.peers.clear();
        }
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let status = self.inner.status.clone();
        let instance_id = self.inner.instance_id.clone();
        let spawned = thread::Builder::new()
            .name("nekodrop-audio-discover".into())
            .spawn(move || {
                discover_loop(socket, thread_stop, status.clone(), instance_id);
                let mut status = status.lock().unwrap_or_else(|error| error.into_inner());
                status.scanning = false;
            });
        match spawned {
            Ok(join) => {
                *slot = Some(Service {
                    stop,
                    join: Some(join),
                });
                Ok(())
            }
            Err(error) => {
                let mut status = self
                    .inner
                    .status
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                status.scanning = false;
                status.scan_error = format!("无法启动音频发现线程：{error}");
                Err(status.scan_error.clone())
            }
        }
    }

    /// Keep the known-receiver list current without requiring the audio page
    /// to be open. The home right-click menu uses this to tell a real NekoDrop
    /// receiver (persistent id + IPv4) from a phone/other LAN device.
    pub fn start_background_discovery(&self) -> Result<(), String> {
        let mut slot = self
            .inner
            .background_discovery
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if slot.as_ref().is_some_and(|service| {
            service
                .join
                .as_ref()
                .is_some_and(|join| !join.is_finished())
        }) {
            return Ok(());
        }
        if let Some(old) = slot.take() {
            old.stop();
        }
        let socket = UdpSocket::bind(("0.0.0.0", 0))
            .map_err(|error| format!("无法创建音频发现 UDP：{error}"))?;
        socket
            .set_nonblocking(true)
            .map_err(|error| format!("无法设置音频发现为非阻塞：{error}"))?;
        socket
            .set_broadcast(true)
            .map_err(|error| format!("无法开启 UDP 广播：{error}"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let status = self.inner.status.clone();
        let instance_id = self.inner.instance_id.clone();
        let join = thread::Builder::new()
            .name("nekodrop-audio-discover-bg".into())
            .spawn(move || background_discovery_loop(socket, thread_stop, status, instance_id))
            .map_err(|error| format!("无法启动后台音频发现线程：{error}"))?;
        *slot = Some(Service {
            stop,
            join: Some(join),
        });
        Ok(())
    }
}

fn receiver_loop(
    socket: UdpSocket,
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<Status>>,
    instance_id: String,
    name: Arc<Mutex<String>>,
    disconnect_requests: Arc<AtomicU64>,
) -> Result<(), String> {
    let mut ring = AudioRing::new(RING_BYTES);
    let mut playback: Option<Playback> = None;
    let mut current_format: Option<AudioFormat> = None;
    let mut active: Option<SocketAddr> = None;
    let mut last_audio = Instant::now();
    let mut last_sequence: Option<u32> = None;
    let mut sender_names: HashMap<SocketAddr, (String, String)> = HashMap::new();
    let mut seen_disconnect = disconnect_requests.load(Ordering::SeqCst);
    // After an explicit Disconnect keep ignoring that sender while its
    // packets keep arriving; allow a new stream after it goes silent.
    let mut blocked: Option<(SocketAddr, Instant)> = None;
    let mut buffer = [0u8; 2048];
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let requested = disconnect_requests.load(Ordering::SeqCst);
        if requested != seen_disconnect {
            seen_disconnect = requested;
            let now = Instant::now();
            if let Some(source) = active.take() {
                blocked = Some((source, now));
            }
            ring.clear();
            playback = None;
            current_format = None;
            last_sequence = None;
            let mut status = status.lock().unwrap_or_else(|error| error.into_inner());
            status.receiver_from.clear();
            status.receiver_from_id.clear();
            status.receiver_from_name.clear();
            status.receiver_format.clear();
        }
        let mut had_audio = false;
        loop {
            match socket.recv_from(&mut buffer) {
                Ok((size, source)) => {
                    let data = &buffer[..size];
                    if let Some((sender_id, sender_name)) = decode_hello(data) {
                        sender_names.insert(source, (sender_id.clone(), sender_name.clone()));
                        if active == Some(source) {
                            let mut status =
                                status.lock().unwrap_or_else(|error| error.into_inner());
                            status.receiver_from_id = sender_id;
                            status.receiver_from_name = sender_name;
                        }
                        continue;
                    }
                    if data == DISCOVERY_REQUEST {
                        let current = name
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .clone();
                        let reply = encode_advertisement(&instance_id, &current, AUDIO_PORT);
                        let _ = socket.send_to(&reply, source);
                        continue;
                    }
                    let Some(packet) = decode_audio(data) else {
                        continue;
                    };
                    let now = Instant::now();
                    if let Some((blocked_source, last)) = blocked {
                        if blocked_source == source {
                            // Still the explicitly disconnected sender: keep
                            // the cool-down alive without playing or reconnecting.
                            blocked = Some((blocked_source, now));
                            continue;
                        }
                        if now.duration_since(last) > ACTIVE_TIMEOUT {
                            blocked = None;
                        }
                    }
                    let timed_out =
                        active.is_some() && now.duration_since(last_audio) > ACTIVE_TIMEOUT;
                    let same_sender = active == Some(source);
                    if !same_sender && !timed_out && active.is_some() {
                        continue;
                    }
                    if !same_sender {
                        active = Some(source);
                        ring.clear();
                        playback = None;
                        current_format = None;
                        last_sequence = None;
                        let mut status = status.lock().unwrap_or_else(|error| error.into_inner());
                        status.receiver_from = source.to_string();
                        let (sender_id, sender_name) =
                            sender_names.get(&source).cloned().unwrap_or_default();
                        status.receiver_from_id = sender_id;
                        status.receiver_from_name = sender_name;
                        status.receiver_format = packet.format.label();
                    }
                    if current_format != Some(packet.format) {
                        current_format = Some(packet.format);
                        ring.clear();
                        playback = Some(Playback::new(packet.format)?);
                    }
                    ring.push(packet.payload, packet.format.frame_bytes());
                    last_audio = now;
                    had_audio = true;
                    {
                        let mut status = status.lock().unwrap_or_else(|error| error.into_inner());
                        status.receiver_packets = status.receiver_packets.saturating_add(1);
                        if let Some(previous) = last_sequence {
                            let expected = previous.wrapping_add(1);
                            if packet.sequence != expected {
                                let gap = packet.sequence.wrapping_sub(expected) as u64;
                                if gap < 10_000 {
                                    status.receiver_lost = status.receiver_lost.saturating_add(gap);
                                }
                            }
                        }
                    }
                    last_sequence = Some(packet.sequence);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                // Windows reports an ICMP port-unreachable from an earlier
                // broadcast/reply as WSAECONNRESET on the next recv. A scan or
                // an enabled receiver must not stop because one probe's port
                // was closed (for example another PC not running NekoDrop).
                Err(error) if is_udp_reset(&error) => break,
                Err(error) => return Err(format!("UDP 音频接收失败：{error}")),
            }
        }
        if let Some((_, last)) = blocked {
            if last.elapsed() > ACTIVE_TIMEOUT {
                blocked = None;
            }
        }
        if active.is_some() && last_audio.elapsed() > ACTIVE_TIMEOUT {
            active = None;
            playback = None;
            current_format = None;
            last_sequence = None;
            ring.clear();
            let mut status = status.lock().unwrap_or_else(|error| error.into_inner());
            status.receiver_from.clear();
            status.receiver_from_id.clear();
            status.receiver_from_name.clear();
            status.receiver_format.clear();
        }
        if let Some(player) = &playback {
            player.pump(&mut ring)?;
        }
        if !had_audio {
            thread::sleep(Duration::from_millis(3));
        }
    }
    Ok(())
}

fn sender_loop(
    socket: UdpSocket,
    peer: &Peer,
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<Status>>,
    instance_id: String,
    name: Arc<Mutex<String>>,
) -> Result<(), String> {
    let capture = Capture::new()?;
    let format = capture.format();
    let frame_bytes = format.frame_bytes();
    let frames_per_packet = (MAX_PAYLOAD / frame_bytes).max(1);
    {
        let mut status = status.lock().unwrap_or_else(|error| error.into_inner());
        status.sender_format = format.label();
    }
    let mut sequence = 0u32;
    let mut sent = 0u64;
    let mut last_hello: Option<Instant> = None;
    while !stop.load(Ordering::SeqCst) {
        let now = Instant::now();
        if last_hello.is_none_or(|at| now.duration_since(at) >= Duration::from_millis(500)) {
            let current = name
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            let hello = encode_hello(&instance_id, &current);
            let _ = socket.send_to(&hello, peer.addr);
            last_hello = Some(now);
        }
        let mut had_packet = false;
        loop {
            let Some(data) = capture.read()? else {
                break;
            };
            if data.is_empty() {
                continue;
            }
            had_packet = true;
            for chunk in data.chunks(frames_per_packet * frame_bytes) {
                let wire = encode_audio(format, sequence, chunk)?;
                socket
                    .send_to(&wire, peer.addr)
                    .map_err(|error| format!("UDP 音频发送到 {} 失败：{error}", peer.addr))?;
                sequence = sequence.wrapping_add(1);
                sent = sent.saturating_add(1);
            }
        }
        if sent > 0 {
            let mut status = status.lock().unwrap_or_else(|error| error.into_inner());
            status.sender_packets = sent;
        }
        if !had_packet {
            thread::sleep(Duration::from_millis(3));
        }
    }
    Ok(())
}

fn discover_loop(
    socket: UdpSocket,
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<Status>>,
    own_id: String,
) {
    let result = scan_peers(&socket, &own_id, SCAN_TIME, SCAN_INTERVAL, &stop);
    let mut status = status.lock().unwrap_or_else(|error| error.into_inner());
    if stop.load(Ordering::SeqCst) {
        return;
    }
    match result {
        Ok(peers) => {
            status.peers = peers;
            status.scan_error.clear();
        }
        Err(error) => status.scan_error = error,
    }
}

fn scan_peers(
    socket: &UdpSocket,
    own_id: &str,
    duration: Duration,
    interval: Duration,
    stop: &AtomicBool,
) -> Result<Vec<Peer>, String> {
    let mut targets = discovery_targets(&if_addrs::get_if_addrs().unwrap_or_default());
    targets.push(Ipv4Addr::LOCALHOST);
    let started = Instant::now();
    let mut next_send = Instant::now();
    let mut buffer = [0u8; 2048];
    let mut peers = Vec::new();
    while started.elapsed() < duration && !stop.load(Ordering::SeqCst) {
        if Instant::now() >= next_send {
            for &target in &targets {
                let _ = socket.send_to(DISCOVERY_REQUEST, SocketAddr::from((target, AUDIO_PORT)));
            }
            next_send = Instant::now() + interval;
        }
        loop {
            match socket.recv_from(&mut buffer) {
                Ok((size, from)) => {
                    if let Some(peer) = decode_advertisement(&buffer[..size], from) {
                        if peer.id == own_id {
                            continue;
                        }
                        upsert_peer(&mut peers, peer);
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) if is_udp_reset(&error) => break,
                Err(error) => return Err(format!("UDP 音频发现失败：{error}")),
            }
        }
        thread::sleep(Duration::from_millis(4));
    }
    Ok(peers)
}

fn background_discovery_loop(
    socket: UdpSocket,
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<Status>>,
    own_id: String,
) {
    while !stop.load(Ordering::SeqCst) {
        let manual = status
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .scanning;
        if manual {
            thread::sleep(Duration::from_millis(100));
            continue;
        }
        let result = scan_peers(
            &socket,
            &own_id,
            Duration::from_millis(900),
            Duration::from_millis(260),
            &stop,
        );
        if stop.load(Ordering::SeqCst) {
            break;
        }
        {
            let mut current = status.lock().unwrap_or_else(|error| error.into_inner());
            // A user-triggered Find PCs scan owns the list while scanning.
            if !current.scanning {
                match result {
                    Ok(peers) => {
                        current.peers = peers;
                        current.scan_error.clear();
                    }
                    Err(error) => current.scan_error = error,
                }
            }
        }
        for _ in 0..44 {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

fn is_udp_reset(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionRefused
    )
}

/// Identity is the persistent app id plus the interface address. One PC with
/// Wi-Fi + Ethernet yields two endpoints; two replies from the same endpoint
/// update one row instead of duplicating it.
fn upsert_peer(peers: &mut Vec<Peer>, peer: Peer) {
    if let Some(existing) = peers
        .iter_mut()
        .find(|p| p.id == peer.id && p.addr.ip() == peer.addr.ip())
    {
        *existing = peer;
    } else {
        peers.push(peer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_links_can_discover_each_other_on_loopback() {
        let receiver = AudioLink::new();
        if let Err(error) = receiver.start_receiver() {
            // The installed NekoDrop may be listening on the real port; do not
            // disturb the user's running receiver just to run this unit test.
            eprintln!("skipping live discovery: {error}");
            return;
        }
        let sender = AudioLink::new();
        for attempt in 0..2 {
            sender.discover().expect("discovery should start");
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let status = sender.status();
                if !status.scanning {
                    assert!(
                        status.peers.iter().any(|peer| peer.addr.ip().is_loopback()),
                        "attempt {attempt}: peers={:?}",
                        status.peers
                    );
                    break;
                }
                assert!(Instant::now() < deadline, "discovery did not finish");
                thread::sleep(Duration::from_millis(20));
            }
        }
        receiver.stop_receiver();
        assert!(!receiver.status().receiver_enabled);
    }

    #[test]
    fn peer_identity_is_stable_app_id_plus_ip() {
        let mut peers = Vec::new();
        let first = Peer {
            id: "app-1".into(),
            name: "我的 Surface".into(),
            addr: "192.168.1.10:39876".parse().unwrap(),
        };
        let same_ip_renamed = Peer {
            name: "新名字".into(),
            ..first.clone()
        };
        let other_nic = Peer {
            addr: "10.0.0.10:39876".parse().unwrap(),
            ..first.clone()
        };
        let other_app = Peer {
            id: "app-2".into(),
            addr: "192.168.1.10:39876".parse().unwrap(),
            ..first.clone()
        };
        upsert_peer(&mut peers, first);
        upsert_peer(&mut peers, other_nic.clone());
        upsert_peer(&mut peers, same_ip_renamed);
        upsert_peer(&mut peers, other_app);
        assert_eq!(peers.len(), 3);
        assert!(peers
            .iter()
            .any(|p| p.addr == other_nic.addr && p.name == "我的 Surface"));
        assert!(peers
            .iter()
            .any(|p| p.addr.ip().to_string() == "192.168.1.10"
                && p.id == "app-1"
                && p.name == "新名字"));
    }

    #[test]
    fn icmp_udp_resets_do_not_abort_a_scan_or_receiver() {
        assert!(is_udp_reset(&std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "WSAECONNRESET"
        )));
        assert!(is_udp_reset(&std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "refused"
        )));
        assert!(!is_udp_reset(&std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "denied"
        )));
    }

    #[test]
    fn background_discovery_starts_once_and_stops_with_its_owner() {
        let link = AudioLink::new();
        assert!(link.start_background_discovery().is_ok());
        assert!(link.start_background_discovery().is_ok());
        // Dropping the last handle stops and joins the background scanner.
        drop(link);
    }

    #[test]
    fn disconnect_receiver_without_an_active_sender_is_a_noop() {
        assert!(!AudioLink::new().disconnect_receiver());
    }

    #[::core::prelude::v1::test]
    #[ignore = "requires the local Windows default audio endpoint"]
    fn live_wasapi_loopback_capture_initializes() {
        let capture = wasapi::Capture::new().expect("default output supports loopback capture");
        println!("capture format: {}", capture.format().label());
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(300) {
            let _ = capture.read().expect("capture read must not fail");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[::core::prelude::v1::test]
    #[ignore = "requires the local Windows default audio endpoint"]
    fn live_wasapi_playback_accepts_silence() {
        let format = AudioFormat {
            sample: SampleFormat::F32,
            channels: 2,
            sample_rate: 48_000,
        };
        let playback =
            wasapi::Playback::new(format).expect("default output accepts a shared stream");
        let mut ring = AudioRing::new(RING_BYTES);
        ring.push(&vec![0u8; format.frame_bytes() * 480], format.frame_bytes());
        for _ in 0..30 {
            playback
                .pump(&mut ring)
                .expect("silent playback must stay healthy");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[::core::prelude::v1::test]
    #[ignore = "uses this PC's default audio endpoint and loopback UDP port"]
    fn live_loopback_send_receive_smoke() {
        let receiver = AudioLink::new();
        receiver.start_receiver().expect("receiver port binds");
        let sender = AudioLink::new();
        sender.set_name("测试发送端");
        let peer = Peer {
            id: "loopback-test".into(),
            name: "loopback".into(),
            addr: "127.0.0.1:39876".parse().unwrap(),
        };
        sender.start_sending(&peer).expect("capture starts");
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_tx = false;
        let mut saw_rx = false;
        while Instant::now() < deadline {
            let tx = sender.status();
            let rx = receiver.status();
            assert!(tx.sender_error.is_empty(), "sender: {}", tx.sender_error);
            assert!(
                rx.receiver_error.is_empty(),
                "receiver: {}",
                rx.receiver_error
            );
            saw_tx |= tx.sender_packets > 0;
            if !rx.receiver_from.is_empty() && rx.receiver_packets > 200 {
                saw_rx = true;
                println!(
                    "tx={} rx={} format={}",
                    tx.sender_packets, rx.receiver_packets, rx.receiver_format
                );
                assert_eq!(rx.receiver_from_name, "测试发送端");
                assert_eq!(rx.receiver_from_id, sender.instance_id());
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        if saw_rx {
            let before = receiver.status().receiver_packets;
            assert!(receiver.disconnect_receiver());
            thread::sleep(Duration::from_millis(180));
            let after = receiver.status();
            assert!(
                after.receiver_from.is_empty(),
                "explicit disconnect must clear the active sender immediately"
            );
            assert!(
                after.receiver_enabled,
                "disconnect must leave the receiver listening for a later stream"
            );
            assert_eq!(
                after.receiver_packets, before,
                "packets from the explicitly disconnected sender must stay blocked"
            );
            assert!(
                !receiver.disconnect_receiver(),
                "there is no active sender left to disconnect"
            );
        }
        sender.stop_sending();
        receiver.stop_receiver();
        assert!(saw_tx, "no packets captured from the default output");
        assert!(saw_rx, "no packets reached the receiver");
    }
}
