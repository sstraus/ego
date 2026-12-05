//! Exact bounded audio input and its durable session-blob reference.

use serde::{Deserialize, Serialize};

use crate::store::blob::BlobRef;

pub const MAX_AUDIO_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_AUDIO_PER_PROMPT: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioMediaType {
    Wav,
}

impl AudioMediaType {
    pub const fn mime(self) -> &'static str {
        match self {
            Self::Wav => "audio/wav",
        }
    }
}

/// Constructed only after validating the exact encoding; never an origin URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "AudioWire")]
pub struct Audio {
    bytes: Box<[u8]>,
    media_type: AudioMediaType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text_offset: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AudioWire {
    bytes: Vec<u8>,
    media_type: AudioMediaType,
    #[serde(default)]
    text_offset: Option<usize>,
}
impl TryFrom<AudioWire> for Audio {
    type Error = String;
    fn try_from(value: AudioWire) -> Result<Self, String> {
        Self::new(value.bytes, value.media_type)
            .map(|audio| audio.with_text_offset(value.text_offset))
    }
}

impl Audio {
    pub fn new(bytes: Vec<u8>, media_type: AudioMediaType) -> Result<Self, String> {
        validate_wav(&bytes)?;
        Ok(Self {
            bytes: bytes.into_boxed_slice(),
            media_type,
            text_offset: None,
        })
    }

    pub fn with_text_offset(mut self, offset: Option<usize>) -> Self {
        self.text_offset = offset;
        self
    }
    pub const fn text_offset(&self) -> Option<usize> {
        self.text_offset
    }
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
    pub const fn media_type(&self) -> AudioMediaType {
        self.media_type
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "AudioRefWire")]
pub struct AudioRef {
    reference: BlobRef,
    media_type: AudioMediaType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text_offset: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AudioRefWire {
    reference: BlobRef,
    media_type: AudioMediaType,
    #[serde(default)]
    text_offset: Option<usize>,
}

impl TryFrom<AudioRefWire> for AudioRef {
    type Error = String;
    fn try_from(value: AudioRefWire) -> Result<Self, String> {
        Self::new(value.reference, value.media_type)
            .map(|reference| reference.with_text_offset(value.text_offset))
    }
}

impl AudioRef {
    pub fn new(reference: BlobRef, media_type: AudioMediaType) -> Result<Self, String> {
        if reference.bytes == 0 || reference.bytes > MAX_AUDIO_BYTES as u64 {
            return Err("audio blob exceeds the nonempty 10 MiB product bound".into());
        }
        Ok(Self {
            reference,
            media_type,
            text_offset: None,
        })
    }
    pub fn with_text_offset(mut self, offset: Option<usize>) -> Self {
        self.text_offset = offset;
        self
    }
    pub const fn text_offset(&self) -> Option<usize> {
        self.text_offset
    }
    pub fn reference(&self) -> &BlobRef {
        &self.reference
    }
    pub const fn media_type(&self) -> AudioMediaType {
        self.media_type
    }
    pub fn hydrate(&self, bytes: Vec<u8>) -> Result<Audio, String> {
        if bytes.len() as u64 != self.reference.bytes {
            return Err("audio blob length does not match its durable reference".into());
        }
        Audio::new(bytes, self.media_type).map(|audio| audio.with_text_offset(self.text_offset))
    }
}

/// Rewrite a canonical 8-bit unsigned PCM WAV as the PCM16 WAV the product
/// admits. The widening is lossless: each sample `u` becomes `(u - 128) << 8`.
/// Anything that is not a well-formed 8-bit PCM WAV is returned unchanged, so
/// [`Audio::new`] still names the real defect. No codec is involved.
pub fn widen_pcm8_wav(bytes: Vec<u8>) -> Vec<u8> {
    widen_pcm8(&bytes).unwrap_or(bytes)
}

fn widen_pcm8(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut out = bytes[..12].to_vec();
    let mut offset = 12usize;
    let mut widened = false;
    let mut eight_bit = false;
    while offset < bytes.len() {
        let header = bytes.get(offset..offset + 8)?;
        let length = u32::from_le_bytes(header[4..8].try_into().ok()?) as usize;
        let start = offset + 8;
        let end = start
            .checked_add(length)
            .filter(|end| *end <= bytes.len())?;
        let body = &bytes[start..end];
        match &header[..4] {
            b"fmt " if length == 16 && body[..2] == [1, 0] && body[14..16] == [8, 0] => {
                let rate = u32::from_le_bytes(body[8..12].try_into().ok()?);
                let align = u16::from_le_bytes(body[12..14].try_into().ok()?);
                out.extend_from_slice(&header[..8]);
                out.extend_from_slice(&body[..8]);
                out.extend_from_slice(&rate.checked_mul(u32::from(align) * 2)?.to_le_bytes());
                out.extend_from_slice(&(align * 2).to_le_bytes());
                out.extend_from_slice(&16u16.to_le_bytes());
                eight_bit = true;
            }
            b"data" if eight_bit && !widened => {
                out.extend_from_slice(b"data");
                out.extend_from_slice(&u32::try_from(length.checked_mul(2)?).ok()?.to_le_bytes());
                for sample in body {
                    out.extend_from_slice(&((i16::from(*sample) - 128) << 8).to_le_bytes());
                }
                widened = true;
            }
            _ => out.extend_from_slice(&bytes[offset..end]),
        }
        let pad = length % 2;
        if pad == 1 {
            out.push(0);
        }
        offset = end.checked_add(pad).filter(|next| *next <= bytes.len())?;
    }
    if !widened {
        return None;
    }
    let riff = u32::try_from(out.len() - 8).ok()?;
    out[4..8].copy_from_slice(&riff.to_le_bytes());
    Some(out)
}

/// The product admits PCM16 WAV, mono/stereo, at most 48 kHz and 60 seconds.
/// Chunk sizes and RIFF length are checked before slicing; unknown chunks are
/// preserved, not rewritten. No decoder allocation follows host-supplied sizes.
fn validate_wav(bytes: &[u8]) -> Result<(), String> {
    let invalid =
        || "audio must be a complete PCM16 WAV (mono/stereo, <=48 kHz, <=60 seconds)".to_owned();
    if bytes.len() > MAX_AUDIO_BYTES || bytes.len() < 44 {
        return Err("audio must be nonempty and at most 10 MiB".into());
    }
    let u32_at = |offset| u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
    if &bytes[..4] != b"RIFF"
        || &bytes[8..12] != b"WAVE"
        || u32_at(4) as u64 + 8 != bytes.len() as u64
    {
        return Err(invalid());
    }
    let mut offset = 12usize;
    let mut format = None;
    let mut data_len = None;
    while offset < bytes.len() {
        if bytes.len() - offset < 8 {
            return Err(invalid());
        }
        let length = u32_at(offset + 4) as usize;
        let start = offset + 8;
        let end = start
            .checked_add(length)
            .filter(|end| *end <= bytes.len())
            .ok_or_else(invalid)?;
        match &bytes[offset..offset + 4] {
            b"fmt " => {
                if format.is_some() || length != 16 {
                    return Err(invalid());
                }
                let u16_at =
                    |n| u16::from_le_bytes(bytes[start + n..start + n + 2].try_into().unwrap());
                let channels = u16_at(2);
                let rate = u32_at(start + 4);
                let byte_rate = u32_at(start + 8);
                let align = u16_at(12);
                if u16_at(0) != 1
                    || !(1..=2).contains(&channels)
                    || u16_at(14) != 16
                    || !(1..=48_000).contains(&rate)
                    || align != channels * 2
                    || byte_rate != rate * u32::from(align)
                {
                    return Err(invalid());
                }
                format = Some((byte_rate, align));
            }
            b"data" => {
                if data_len.is_some() || format.is_none() || length == 0 {
                    return Err(invalid());
                }
                data_len = Some(length);
            }
            _ => {}
        }
        offset = end
            .checked_add(length % 2)
            .filter(|end| *end <= bytes.len())
            .ok_or_else(invalid)?;
    }
    let (byte_rate, align) = format.ok_or_else(invalid)?;
    let data_len = data_len.ok_or_else(invalid)?;
    if data_len % usize::from(align) != 0 || data_len as u64 > u64::from(byte_rate) * 60 {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(test)]
mod pcm8_tests {
    use super::*;

    /// The sample the acp-tck sends: mono, 8 kHz, 8-bit unsigned, 8 samples.
    const TCK: &str = "UklGRiwAAABXQVZFZm10IBAAAAABAAEAQB8AAEAfAAABAAgAZGF0YQgAAACAgICAgICAgA==";

    #[test]
    fn the_conformance_kit_sample_is_widened_into_admitted_pcm16() {
        use base64::Engine as _;
        let raw = base64::engine::general_purpose::STANDARD
            .decode(TCK)
            .unwrap();
        assert!(Audio::new(raw.clone(), AudioMediaType::Wav).is_err());
        let wide = widen_pcm8_wav(raw);
        let audio = Audio::new(wide, AudioMediaType::Wav).unwrap();
        assert_eq!(audio.bytes().len(), 44 + 16);
        assert!(audio.bytes()[44..].chunks(2).all(|s| s == [0, 0]));
    }

    #[test]
    fn malformed_input_is_returned_unchanged() {
        assert_eq!(widen_pcm8_wav(b"hi".to_vec()), b"hi");
    }
}
