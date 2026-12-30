// SPDX-License-Identifier: GPL-2.0-only
//! Minimal Windows WASAPI loopback capture and default-output playback.
//!
//! The sender captures the default render endpoint in loopback mode (the
//! sounds this PC is playing). The receiver opens the default render endpoint
//! and lets WASAPI convert the sender's format to the local mix format.
use crate::protocol::{AudioFormat, AudioRing, SampleFormat};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_NOPERSIST, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
    WAVEFORMATEXTENSIBLE,
};
use windows::Win32::Media::KernelStreaming::KSDATAFORMAT_SUBTYPE_PCM;
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};

const WAVE_FORMAT_EXTENSIBLE: u16 = 0xfffe;
const WAVEFORMATEX_TAG_PCM: u16 = 1;
const WAVEFORMATEX_TAG_FLOAT: u16 = 3;

struct Com;

impl Com {
    fn init() -> Result<Self, String> {
        let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if result.is_err() {
            return Err(format!("WASAPI COM init: {}", result.message()));
        }
        Ok(Self)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn default_client() -> Result<(IAudioClient, windows::Win32::Media::Audio::IMMDevice), String> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("找不到 Windows 音频端点枚举器：{e}"))?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|e| format!("找不到默认音频输出设备：{e}"))?;
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("无法打开默认音频输出：{e}"))?;
        Ok((client, device))
    }
}

fn mix_format(ptr: *mut WAVEFORMATEX) -> Result<AudioFormat, String> {
    if ptr.is_null() {
        return Err("WASAPI GetMixFormat returned null".into());
    }
    unsafe {
        let base = std::ptr::read(ptr);
        let tag = base.wFormatTag;
        let bits = base.wBitsPerSample;
        let channels = base.nChannels;
        let sample_rate = base.nSamplesPerSec;
        let block_align = base.nBlockAlign;
        let (kind, bits) = if tag == WAVEFORMATEX_TAG_FLOAT {
            ("float", bits)
        } else if tag == WAVEFORMATEX_TAG_PCM {
            ("pcm", bits)
        } else if tag == WAVE_FORMAT_EXTENSIBLE {
            let ext = std::ptr::read_unaligned(ptr.cast::<WAVEFORMATEXTENSIBLE>());
            let sub = std::ptr::addr_of!(ext.SubFormat).read_unaligned();
            if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
                ("float", bits)
            } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
                ("pcm", bits)
            } else {
                return Err(format!(
                    "不支持的默认音频格式：{} bits, {} ch, {} Hz",
                    bits, channels, sample_rate
                ));
            }
        } else {
            return Err(format!(
                "不支持的默认音频格式标签 0x{:04x}：{} bits, {} ch, {} Hz",
                tag, bits, channels, sample_rate
            ));
        };
        let sample = match (kind, bits) {
            ("float", 32) => SampleFormat::F32,
            ("pcm", 16) => SampleFormat::Pcm16,
            ("pcm", 32) => SampleFormat::Pcm32,
            _ => {
                return Err(format!(
                    "不支持的默认音频采样格式：{kind} {bits}-bit, {} ch, {} Hz",
                    channels, sample_rate
                ));
            }
        };
        let format = AudioFormat {
            sample,
            channels: channels as u8,
            sample_rate,
        };
        if !format.valid() || block_align as usize != format.frame_bytes() {
            return Err(format!(
                "默认音频混合格式异常：{} ch, {} Hz, block align {}",
                channels, sample_rate, block_align
            ));
        }
        Ok(format)
    }
}

/// Loopback capture of the system default playback endpoint.
pub struct Capture {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    format: AudioFormat,
    _com: Com,
}

impl Capture {
    pub fn new() -> Result<Self, String> {
        let com = Com::init()?;
        unsafe {
            let (client, _device) = default_client()?;
            let ptr = client
                .GetMixFormat()
                .map_err(|e| format!("无法读取默认音频格式：{e}"))?;
            let format = match mix_format(ptr) {
                Ok(format) => format,
                Err(error) => {
                    CoTaskMemFree(Some(ptr.cast()));
                    return Err(error);
                }
            };
            let init = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_NOPERSIST,
                1_000_000,
                0,
                ptr,
                None,
            );
            CoTaskMemFree(Some(ptr.cast()));
            init.map_err(|e| format!("无法启动系统声音回环采集：{e}"))?;
            let capture: IAudioCaptureClient = client
                .GetService()
                .map_err(|e| format!("无法打开系统声音采集服务：{e}"))?;
            client
                .Start()
                .map_err(|e| format!("无法开始采集系统声音：{e}"))?;
            Ok(Self {
                client,
                capture,
                format,
                _com: com,
            })
        }
    }

    pub fn format(&self) -> AudioFormat {
        self.format
    }

    /// Returns one captured packet, or None when no packet is ready.
    pub fn read(&self) -> Result<Option<Vec<u8>>, String> {
        unsafe {
            let next = self
                .capture
                .GetNextPacketSize()
                .map_err(|e| format!("读取系统声音采集包大小失败：{e}"))?;
            if next == 0 {
                return Ok(None);
            }
            let mut data = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            self.capture
                .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                .map_err(|e| format!("读取系统声音采集缓冲区失败：{e}"))?;
            let len = frames as usize * self.format.frame_bytes();
            let mut out = vec![0u8; len];
            let silent = (flags as i32 & AUDCLNT_BUFFERFLAGS_SILENT.0) != 0;
            if !silent && !data.is_null() && len > 0 {
                std::ptr::copy_nonoverlapping(data, out.as_mut_ptr(), len);
            }
            self.capture
                .ReleaseBuffer(frames)
                .map_err(|e| format!("释放系统声音采集缓冲区失败：{e}"))?;
            Ok(Some(out))
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

/// Default-endpoint playback of the sender's PCM datagrams.
pub struct Playback {
    client: IAudioClient,
    render: IAudioRenderClient,
    buffer_frames: u32,
    frame_bytes: usize,
    _com: Com,
}

impl Playback {
    pub fn new(format: AudioFormat) -> Result<Self, String> {
        if !format.valid() {
            return Err("无效的远端音频格式".into());
        }
        let com = Com::init()?;
        let frame_bytes = format.frame_bytes();
        let block_align = frame_bytes as u16;
        let wf = WAVEFORMATEX {
            wFormatTag: match format.sample {
                SampleFormat::F32 => WAVEFORMATEX_TAG_FLOAT,
                SampleFormat::Pcm16 | SampleFormat::Pcm32 => WAVEFORMATEX_TAG_PCM,
            },
            nChannels: format.channels as u16,
            nSamplesPerSec: format.sample_rate,
            nAvgBytesPerSec: format.sample_rate.saturating_mul(frame_bytes as u32),
            nBlockAlign: block_align,
            wBitsPerSample: (format.sample.bytes_per_sample() * 8) as u16,
            cbSize: 0,
        };
        unsafe {
            let (client, _device) = default_client()?;
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
                        | AUDCLNT_STREAMFLAGS_NOPERSIST,
                    1_000_000,
                    0,
                    &wf,
                    None,
                )
                .map_err(|e| format!("无法打开音频播放流：{e}"))?;
            let buffer_frames = client
                .GetBufferSize()
                .map_err(|e| format!("无法读取音频播放缓冲区：{e}"))?;
            let render: IAudioRenderClient = client
                .GetService()
                .map_err(|e| format!("无法打开音频播放服务：{e}"))?;
            client
                .Start()
                .map_err(|e| format!("无法开始 Wi-Fi 音频播放：{e}"))?;
            Ok(Self {
                client,
                render,
                buffer_frames,
                frame_bytes,
                _com: com,
            })
        }
    }

    pub fn pump(&self, ring: &mut AudioRing) -> Result<(), String> {
        unsafe {
            let padding = self
                .client
                .GetCurrentPadding()
                .map_err(|e| format!("读取音频播放缓冲区状态失败：{e}"))?;
            let available = self.buffer_frames.saturating_sub(padding);
            if available == 0 {
                return Ok(());
            }
            let out = self
                .render
                .GetBuffer(available)
                .map_err(|e| format!("获取音频播放缓冲区失败：{e}"))?;
            let want = available as usize * self.frame_bytes;
            let data = ring.take_frames(available as usize, self.frame_bytes);
            if !data.is_empty() {
                std::ptr::copy_nonoverlapping(data.as_ptr(), out, data.len());
            }
            if data.len() < want {
                std::ptr::write_bytes(out.add(data.len()), 0, want - data.len());
            }
            self.render
                .ReleaseBuffer(available, 0)
                .map_err(|e| format!("提交音频播放缓冲区失败：{e}"))?;
        }
        Ok(())
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}
