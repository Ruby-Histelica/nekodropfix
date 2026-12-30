// SPDX-License-Identifier: GPL-2.0-only
//! Wire format and buffers for NekoDrop's LAN audio channel.
//!
//! This is deliberately small: same-LAN UDP, a magic/version header on every
//! audio datagram, and a JSON receiver advertisement. No Bluetooth involved.
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::net::{Ipv4Addr, SocketAddr};

pub const AUDIO_PORT: u16 = 39876;
pub const MAX_PAYLOAD: usize = 1152;
pub const DISCOVERY_REQUEST: &[u8] = b"NEKODROP-AUDIO-DISCOVER-V1";
const ADVERTISEMENT_PREFIX: &[u8] = b"NEKODROP-AUDIO-RECEIVER-V1\n";
const HELLO_PREFIX: &[u8] = b"NEKODROP-AUDIO-HELLO-V1\n";
const AUDIO_MAGIC: &[u8; 4] = b"NDA1";
const AUDIO_VERSION: u8 = 1;
const AUDIO_KIND: u8 = 1;
pub const AUDIO_HEADER_LEN: usize = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SampleFormat {
    Pcm16 = 1,
    Pcm32 = 2,
    F32 = 3,
}

impl SampleFormat {
    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::Pcm16),
            2 => Some(Self::Pcm32),
            3 => Some(Self::F32),
            _ => None,
        }
    }

    pub fn bytes_per_sample(self) -> usize {
        match self {
            Self::Pcm16 => 2,
            Self::Pcm32 | Self::F32 => 4,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioFormat {
    pub sample: SampleFormat,
    pub channels: u8,
    pub sample_rate: u32,
}

impl AudioFormat {
    pub fn frame_bytes(self) -> usize {
        self.channels as usize * self.sample.bytes_per_sample()
    }

    pub fn valid(self) -> bool {
        self.channels > 0
            && self.channels <= 16
            && self.sample_rate >= 8_000
            && self.sample_rate <= 384_000
    }

    pub fn label(self) -> String {
        let sample = match self.sample {
            SampleFormat::Pcm16 => "PCM16",
            SampleFormat::Pcm32 => "PCM32",
            SampleFormat::F32 => "F32",
        };
        format!(
            "{} Hz · {} ch · {}",
            self.sample_rate, self.channels, sample
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Peer {
    /// Persistent NekoDrop app-instance id (not the Windows host name).
    pub id: String,
    pub name: String,
    pub addr: SocketAddr,
}

#[derive(Serialize, Deserialize)]
struct Advertisement {
    id: String,
    name: String,
    port: u16,
}

pub fn encode_advertisement(id: &str, name: &str, port: u16) -> Vec<u8> {
    let json = serde_json::to_vec(&Advertisement {
        id: id.to_owned(),
        name: name.to_owned(),
        port,
    })
    .unwrap_or_default();
    let mut out = Vec::with_capacity(ADVERTISEMENT_PREFIX.len() + json.len());
    out.extend_from_slice(ADVERTISEMENT_PREFIX);
    out.extend_from_slice(&json);
    out
}

pub fn decode_advertisement(data: &[u8], from: SocketAddr) -> Option<Peer> {
    let json = data.strip_prefix(ADVERTISEMENT_PREFIX)?;
    let ad: Advertisement = serde_json::from_slice(json).ok()?;
    if ad.id.trim().is_empty()
        || ad.id.len() > 64
        || ad.name.trim().is_empty()
        || ad.name.len() > 256
        || ad.port == 0
    {
        return None;
    }
    Some(Peer {
        id: ad.id,
        name: ad.name,
        addr: SocketAddr::new(from.ip(), ad.port),
    })
}

#[derive(Serialize, Deserialize)]
struct Hello {
    id: String,
    name: String,
}

/// Small periodic announcement sent on the audio socket so the receiver can
/// label the active sender with the current custom NekoDrop device name.
pub fn encode_hello(id: &str, name: &str) -> Vec<u8> {
    let json = serde_json::to_vec(&Hello {
        id: id.to_owned(),
        name: name.to_owned(),
    })
    .unwrap_or_default();
    let mut out = Vec::with_capacity(HELLO_PREFIX.len() + json.len());
    out.extend_from_slice(HELLO_PREFIX);
    out.extend_from_slice(&json);
    out
}

pub fn decode_hello(data: &[u8]) -> Option<(String, String)> {
    let hello: Hello = serde_json::from_slice(data.strip_prefix(HELLO_PREFIX)?).ok()?;
    if hello.id.trim().is_empty() || hello.name.trim().is_empty() {
        return None;
    }
    Some((hello.id, hello.name))
}

pub fn encode_audio(format: AudioFormat, sequence: u32, payload: &[u8]) -> Result<Vec<u8>, String> {
    if !format.valid() {
        return Err("invalid audio format".into());
    }
    let frame_bytes = format.frame_bytes();
    if payload.is_empty() || payload.len() % frame_bytes != 0 || payload.len() > MAX_PAYLOAD {
        return Err(format!("invalid audio payload: {} bytes", payload.len()));
    }
    let frames = (payload.len() / frame_bytes) as u32;
    let mut out = Vec::with_capacity(AUDIO_HEADER_LEN + payload.len());
    out.extend_from_slice(AUDIO_MAGIC);
    out.push(AUDIO_VERSION);
    out.push(AUDIO_KIND);
    out.push(format.sample as u8);
    out.push(format.channels);
    out.extend_from_slice(&format.sample_rate.to_le_bytes());
    out.extend_from_slice(&sequence.to_le_bytes());
    out.extend_from_slice(&frames.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    debug_assert_eq!(out.len(), AUDIO_HEADER_LEN);
    out.extend_from_slice(payload);
    Ok(out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioDatagram<'a> {
    pub format: AudioFormat,
    pub sequence: u32,
    pub frames: u32,
    pub payload: &'a [u8],
}

pub fn decode_audio(data: &[u8]) -> Option<AudioDatagram<'_>> {
    if data.len() < AUDIO_HEADER_LEN
        || &data[..4] != AUDIO_MAGIC
        || data[4] != AUDIO_VERSION
        || data[5] != AUDIO_KIND
    {
        return None;
    }
    let format = AudioFormat {
        sample: SampleFormat::from_byte(data[6])?,
        channels: data[7],
        sample_rate: u32::from_le_bytes(data[8..12].try_into().ok()?),
    };
    if !format.valid() {
        return None;
    }
    let sequence = u32::from_le_bytes(data[12..16].try_into().ok()?);
    let frames = u32::from_le_bytes(data[16..20].try_into().ok()?);
    let payload_len = u32::from_le_bytes(data[20..24].try_into().ok()?) as usize;
    if payload_len == 0
        || payload_len > MAX_PAYLOAD
        || data.len() != AUDIO_HEADER_LEN + payload_len
        || frames as usize * format.frame_bytes() != payload_len
    {
        return None;
    }
    Some(AudioDatagram {
        format,
        sequence,
        frames,
        payload: &data[AUDIO_HEADER_LEN..],
    })
}

/// Bounded jitter buffer. Whole samples (frames) are always kept together.
#[derive(Debug, Default)]
pub struct AudioRing {
    data: VecDeque<u8>,
    max_bytes: usize,
}

impl AudioRing {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            data: VecDeque::new(),
            max_bytes,
        }
    }

    pub fn len(&self) -> usize {
        self.data.len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    pub fn clear(&mut self) {
        self.data.clear();
    }

    pub fn push(&mut self, bytes: &[u8], frame_bytes: usize) {
        if frame_bytes == 0 || bytes.is_empty() {
            return;
        }
        let usable = bytes.len() - bytes.len() % frame_bytes;
        if usable == 0 {
            return;
        }
        let incoming = &bytes[..usable];
        if incoming.len() >= self.max_bytes {
            self.data.clear();
            let keep_start = incoming.len().saturating_sub(self.max_bytes);
            let keep_start = keep_start + (frame_bytes - keep_start % frame_bytes) % frame_bytes;
            self.data.extend(&incoming[keep_start..]);
            return;
        }
        let overflow = (self.data.len() + incoming.len()).saturating_sub(self.max_bytes);
        if overflow > 0 {
            let mut drop_bytes = overflow;
            drop_bytes += (frame_bytes - drop_bytes % frame_bytes) % frame_bytes;
            let drop_bytes = drop_bytes.min(self.data.len());
            self.data.drain(..drop_bytes);
        }
        self.data.extend(incoming);
    }

    /// Removes at most `max_frames` whole frames and returns their raw bytes.
    pub fn take_frames(&mut self, max_frames: usize, frame_bytes: usize) -> Vec<u8> {
        if frame_bytes == 0 {
            return Vec::new();
        }
        let take = (max_frames * frame_bytes).min(self.data.len());
        let take = take - take % frame_bytes;
        self.data.drain(..take).collect()
    }
}

pub fn discovery_targets(interfaces: &[if_addrs::Interface]) -> Vec<Ipv4Addr> {
    let mut out = vec![Ipv4Addr::BROADCAST];
    for interface in interfaces {
        if let if_addrs::IfAddr::V4(v4) = &interface.addr {
            if v4.ip.is_loopback() || v4.ip.is_link_local() || v4.ip.is_unspecified() {
                continue;
            }
            push_broadcast(&mut out, v4.ip, v4.netmask, v4.broadcast);
        }
    }
    out
}

fn push_broadcast(
    out: &mut Vec<Ipv4Addr>,
    ip: Ipv4Addr,
    netmask: Ipv4Addr,
    explicit: Option<Ipv4Addr>,
) {
    if ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || netmask.is_unspecified() {
        return;
    }
    let broadcast = explicit.unwrap_or_else(|| Ipv4Addr::from(u32::from(ip) | !u32::from(netmask)));
    if !out.contains(&broadcast) {
        out.push(broadcast);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_datagram_roundtrip_and_header_rejection() {
        let fmt = AudioFormat {
            sample: SampleFormat::F32,
            channels: 2,
            sample_rate: 48_000,
        };
        let pcm: Vec<u8> = (0..80u32).map(|v| v as u8).collect();
        let wire = encode_audio(fmt, 42, &pcm).unwrap();
        let parsed = decode_audio(&wire).unwrap();
        assert_eq!(parsed.format, fmt);
        assert_eq!(parsed.sequence, 42);
        assert_eq!(parsed.frames, 10);
        assert_eq!(parsed.payload, pcm);
        let mut truncated = wire.clone();
        truncated.pop();
        assert!(decode_audio(&truncated).is_none());
        let mut wrong_kind = wire;
        wrong_kind[5] = 9;
        assert!(decode_audio(&wrong_kind).is_none());
    }

    #[test]
    fn advertisements_use_source_ip_and_reject_junk() {
        let addr: SocketAddr = "192.168.1.40:39876".parse().unwrap();
        let wire = encode_advertisement("app-7", "Desktop-B", 39876);
        let peer = decode_advertisement(&wire, "192.168.1.40:40000".parse().unwrap()).unwrap();
        assert_eq!(peer.addr, addr);
        assert_eq!(peer.name, "Desktop-B");
        assert_eq!(peer.id, "app-7");
        assert!(decode_advertisement(b"not ours", addr).is_none());
    }

    #[test]
    fn hello_carries_current_custom_name() {
        let wire = encode_hello("app-7", "我的 Surface");
        assert_eq!(
            decode_hello(&wire),
            Some(("app-7".into(), "我的 Surface".into()))
        );
        assert!(decode_hello(b"not a hello").is_none());
    }

    #[test]
    fn audio_ring_drops_whole_oldest_frames_on_overflow() {
        let mut ring = AudioRing::new(16);
        ring.push(&[0; 12], 4);
        ring.push(&[1; 12], 4);
        assert_eq!(ring.len(), 16);
        assert_eq!(ring.take_frames(2, 4), vec![0, 0, 0, 0, 1, 1, 1, 1]);
        ring.clear();
        assert!(ring.is_empty());
    }

    #[test]
    fn broadcast_targets_include_subnet_and_limited_broadcast() {
        let mut targets = vec![Ipv4Addr::BROADCAST];
        push_broadcast(
            &mut targets,
            Ipv4Addr::new(192, 168, 1, 40),
            Ipv4Addr::new(255, 255, 255, 0),
            None,
        );
        assert!(targets.contains(&Ipv4Addr::new(192, 168, 1, 255)));
        assert!(targets.contains(&Ipv4Addr::BROADCAST));
    }
}
