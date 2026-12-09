// SPDX-License-Identifier: Apache-2.0

//! High-level capability manifests, descriptors and bounded artifact validation.
//! No executable paths, code, runtime commands or raw compute graphs are part
//! of this protocol.

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const MAX_CAPABILITY_INPUT_BYTES: u64 = 25 * 1024 * 1024;
pub const MAX_CAPABILITY_OUTPUT_BYTES: u64 = 64 * 1024 * 1024;
const MAX_PARAMS_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShareScope {
    LocalOnly,
    TrustedCircle,
    PublicPool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilityDescriptor {
    pub capability_id: String,
    pub model_id: String,
    pub display_name: String,
    pub input_mimes: Vec<String>,
    pub output_mime: String,
    pub max_input_bytes: u64,
    pub max_output_bytes: u64,
    pub estimated_memory_mib: u32,
    pub public_share_eligible: bool,
    pub share_scope: ShareScope,
}

fn valid_identifier(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
}

fn known_capability(id: &str) -> bool {
    matches!(
        id,
        "text.generate"
            | "text.chat"
            | "text.translate"
            | "audio.transcribe"
            | "audio.speak"
            | "image.generate"
            | "image.edit"
            | "image.inpaint"
            | "image.remove_background"
            | "document.ocr"
            | "image.describe"
            | "image.svg"
            | "mesh3d.generate"
            | "video.generate"
            | "music.generate"
            | "vision.describe"
    )
}

fn text_mime(mime: &str) -> bool {
    matches!(mime, "text/plain" | "text/markdown" | "application/json")
}

fn known_mime(mime: &str) -> bool {
    text_mime(mime)
        || matches!(
            mime,
            "image/png"
                | "image/jpeg"
                | "audio/wav"
                | "audio/x-wav"
                | "video/mp4"
                | "model/gltf-binary"
                | "application/pdf"
        )
    // SVG and arbitrary octet-stream remain unavailable until their
    // sandboxed rendering and validation are qualified.
}

impl CapabilityDescriptor {
    pub fn validate(&self) -> Result<(), String> {
        if !known_capability(&self.capability_id)
            || !valid_identifier(&self.model_id, 192)
            || self.display_name.is_empty()
            || self.display_name.len() > 160
            || self.display_name.chars().any(char::is_control)
            || self.input_mimes.len() > 8
            || !self.input_mimes.iter().all(|mime| known_mime(mime))
            || !known_mime(&self.output_mime)
            || self.output_mime == "application/pdf"
            || self.max_input_bytes > MAX_CAPABILITY_INPUT_BYTES
            || self.max_output_bytes == 0
            || self.max_output_bytes > MAX_CAPABILITY_OUTPUT_BYTES
        {
            return Err("invalid capability descriptor".into());
        }
        if self.share_scope == ShareScope::PublicPool && !self.public_share_eligible {
            return Err("capability is not eligible for public sharing".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilityRequest {
    pub capability_id: String,
    #[serde(default)]
    pub model_id: Option<String>,
    pub params: serde_json::Value,
    #[serde(default)]
    pub input_mime: Option<String>,
    #[serde(default)]
    pub input_base64: Option<String>,
    #[serde(default)]
    pub allow_public_pool: Option<bool>,
}

impl CapabilityRequest {
    /// Remote input is a high-level modality request, never an arbitrary map
    /// of backend controls. Only the reviewed primitive parameter names cross
    /// the network. Local bridge callers can use richer worker-specific JSON.
    pub fn validate_remote_for(&self, descriptor: &CapabilityDescriptor) -> Result<(), String> {
        self.validate_for(descriptor)?;
        let allowed: &[&str] = match self.capability_id.as_str() {
            "text.translate" => &["text", "src", "dst"],
            "text.generate" | "text.chat" => &["prompt", "text", "max_tokens"],
            "audio.transcribe" => &["language", "task"],
            "audio.speak" => &["text", "voice", "speed"],
            "image.generate" | "image.edit" | "image.inpaint" => {
                &["prompt", "size", "width", "height", "seed", "steps"]
            }
            "image.remove_background" | "document.ocr" => &[],
            "image.describe" | "vision.describe" | "image.svg" => &["prompt"],
            "mesh3d.generate" => &["prompt", "seed"],
            "video.generate" => &["prompt", "duration", "seed", "width", "height"],
            "music.generate" => &["prompt", "style", "lyrics", "duration", "seed"],
            _ => return Err("unsupported remote capability".into()),
        };
        if self.params.as_object().is_none_or(|params| {
            params.iter().any(|(key, value)| {
                !allowed.contains(&key.as_str()) || !valid_remote_param(key, value)
            })
        }) {
            return Err("unsupported remote capability parameters".into());
        }
        Ok(())
    }

    pub fn validate_for(&self, descriptor: &CapabilityDescriptor) -> Result<(), String> {
        descriptor.validate()?;
        if self.capability_id != descriptor.capability_id
            || self
                .model_id
                .as_ref()
                .is_some_and(|id| id != &descriptor.model_id)
        {
            return Err("capability or model mismatch".into());
        }
        let params = self.params.as_object().ok_or("params must be an object")?;
        let params_bytes = if params.is_empty() {
            0
        } else {
            serde_json::to_vec(params)
                .map_err(|_| "invalid params")?
                .len()
        };
        if params_bytes > MAX_PARAMS_BYTES || params_bytes as u64 > descriptor.max_input_bytes {
            return Err("capability parameters exceed size cap".into());
        }
        match (&self.input_mime, &self.input_base64) {
            (None, None) => {}
            (Some(mime), Some(data)) if descriptor.input_mimes.contains(mime) => {
                let decoded =
                    decode_bounded(data, descriptor.max_input_bytes - params_bytes as u64)?;
                validate_media_bytes(mime, &decoded)?;
            }
            _ => return Err("invalid capability input MIME or payload".into()),
        }
        Ok(())
    }
}

/// A bounded capability response. Digest is over decoded artifact bytes, not
/// Base64 or envelope text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilityOutput {
    pub output_mime: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_base64: Option<String>,
    pub latency_ms: u64,
    pub artifact_sha256: String,
}

impl CapabilityOutput {
    pub fn from_payload(
        descriptor: &CapabilityDescriptor,
        output_mime: String,
        output_text: Option<String>,
        output_base64: Option<String>,
        latency_ms: u64,
    ) -> Result<Self, String> {
        let mut output = Self {
            output_mime,
            output_text,
            output_base64,
            latency_ms,
            artifact_sha256: String::new(),
        };
        output.artifact_sha256 = output.validate_payload(descriptor)?;
        Ok(output)
    }

    pub fn validate_for(&self, descriptor: &CapabilityDescriptor) -> Result<(), String> {
        if self.validate_payload(descriptor)? != self.artifact_sha256 {
            return Err("capability artifact digest mismatch".into());
        }
        Ok(())
    }

    fn validate_payload(&self, descriptor: &CapabilityDescriptor) -> Result<String, String> {
        descriptor.validate()?;
        if self.output_mime != descriptor.output_mime {
            return Err("capability output MIME mismatch".into());
        }
        let bytes = match (&self.output_text, &self.output_base64) {
            (Some(text), None) if text_mime(&self.output_mime) => {
                if text.len() as u64 > descriptor.max_output_bytes {
                    return Err("capability artifact exceeds size cap".into());
                }
                text.as_bytes().to_vec()
            }
            (None, Some(encoded)) if !text_mime(&self.output_mime) => {
                decode_bounded(encoded, descriptor.max_output_bytes)?
            }
            _ => return Err("invalid capability artifact payload".into()),
        };
        validate_media_bytes(&self.output_mime, &bytes)?;
        Ok(hex::encode(Sha256::digest(&bytes)))
    }
}

fn valid_remote_param(key: &str, value: &serde_json::Value) -> bool {
    match key {
        "prompt" | "text" | "style" | "lyrics" => value
            .as_str()
            .is_some_and(|text| text.len() <= 16 * 1024 && !text.contains('\0')),
        "voice" | "language" | "src" | "dst" | "task" | "size" => {
            value.as_str().is_some_and(|text| {
                valid_identifier(text, 128) && !matches!(text, "." | "..") && !text.contains(':')
            })
        }
        "width" | "height" => value.as_u64().is_some_and(|n| (1..=4096).contains(&n)),
        "steps" => value.as_u64().is_some_and(|n| (1..=200).contains(&n)),
        "max_tokens" => value.as_u64().is_some_and(|n| (1..=8192).contains(&n)),
        "seed" => value.as_u64().is_some(),
        "duration" | "speed" => value.as_f64().is_some_and(|n| n > 0.0 && n <= 120.0),
        _ => false,
    }
}

fn decode_bounded(data: &str, cap: u64) -> Result<Vec<u8>, String> {
    if data.len() as u64 > cap.div_ceil(3) * 4 {
        return Err("capability artifact exceeds size cap".into());
    }
    let bytes = STANDARD
        .decode(data)
        .map_err(|_| "invalid Base64 payload")?;
    if bytes.len() as u64 > cap {
        return Err("capability artifact exceeds size cap".into());
    }
    Ok(bytes)
}

fn valid_glb(bytes: &[u8]) -> bool {
    let read_u32 = |offset: usize| {
        bytes
            .get(offset..offset + 4)
            .and_then(|value| value.try_into().ok())
            .map(u32::from_le_bytes)
    };
    if !bytes.starts_with(b"glTF")
        || read_u32(4) != Some(2)
        || read_u32(8) != u32::try_from(bytes.len()).ok()
        || bytes.get(16..20) != Some(b"JSON")
    {
        return false;
    }
    let Some(json_len) = read_u32(12).map(|len| len as usize) else {
        return false;
    };
    let Some(json_end) = 20_usize.checked_add(json_len) else {
        return false;
    };
    let Some(json) = bytes.get(20..json_end) else {
        return false;
    };
    if json_len == 0 || json_len % 4 != 0 {
        return false;
    }
    if json_end != bytes.len()
        && (bytes.get(json_end + 4..json_end + 8) != Some(b"BIN\0")
            || read_u32(json_end).is_none_or(|len| {
                len % 4 != 0 || json_end.checked_add(8 + len as usize) != Some(bytes.len())
            }))
    {
        return false;
    }
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(json) else {
        return false;
    };
    // glTF buffer/image URIs must be embedded; never allow external network
    // or local filesystem references from a remotely supplied 3D artifact.
    fn embedded(value: &serde_json::Value) -> bool {
        match value {
            serde_json::Value::Object(map) => map.iter().all(|(k, v)| {
                if k.eq_ignore_ascii_case("uri") {
                    v.as_str().is_some_and(|uri| uri.starts_with("data:"))
                } else {
                    embedded(v)
                }
            }),
            serde_json::Value::Array(values) => values.iter().all(embedded),
            _ => true,
        }
    }
    value["asset"]["version"] == "2.0" && embedded(&value)
}

/// Reject unsupported MIME types rather than trusting caller labels.
pub fn validate_media_bytes(mime: &str, bytes: &[u8]) -> Result<(), String> {
    let valid = match mime {
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => bytes.starts_with(b"\xff\xd8\xff"),
        "audio/wav" | "audio/x-wav" => {
            bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE")
        }
        "video/mp4" => bytes.get(4..8) == Some(b"ftyp"),
        "model/gltf-binary" => valid_glb(bytes),
        "application/pdf" => bytes.starts_with(b"%PDF-"),
        "application/json" => serde_json::from_slice::<serde_json::Value>(bytes).is_ok(),
        "text/plain" | "text/markdown" => std::str::from_utf8(bytes).is_ok(),
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err("capability artifact has invalid MIME or magic bytes".into())
    }
}

/// A peer's signed catalog includes only offers it can serve to the caller's
/// authenticated scope. Provider identifiers and callback credentials are
/// never sent across the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilityOffer {
    pub descriptor: CapabilityDescriptor,
    pub provider_name: String,
}

/// A versioned operation within the signed JobSpec manifest. A requester
/// cannot set its trust tier in the wire job.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum CapabilityJobSpec {
    Catalog {
        request_id: String,
        requested_scope: ShareScope,
    },
    Invoke {
        request_id: String,
        request: CapabilityRequest,
        descriptor: Box<CapabilityDescriptor>,
        requested_scope: ShareScope,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor() -> CapabilityDescriptor {
        CapabilityDescriptor {
            capability_id: "image.generate".into(),
            model_id: "some-model:latest".into(),
            display_name: "Image".into(),
            input_mimes: vec!["image/png".into()],
            output_mime: "image/png".into(),
            max_input_bytes: 128,
            max_output_bytes: 128,
            estimated_memory_mib: 100,
            public_share_eligible: false,
            share_scope: ShareScope::TrustedCircle,
        }
    }

    #[test]
    fn license_guard_and_mime_are_fail_closed() {
        let mut descriptor = descriptor();
        assert!(descriptor.validate().is_ok());
        descriptor.share_scope = ShareScope::PublicPool;
        assert!(descriptor.validate().is_err());
        descriptor.public_share_eligible = true;
        assert!(descriptor.validate().is_ok());
        descriptor.output_mime = "application/octet-stream".into();
        assert!(descriptor.validate().is_err());
    }

    #[test]
    fn remote_request_has_bounded_typed_parameters() {
        let mut descriptor = descriptor();
        descriptor.capability_id = "audio.speak".into();
        descriptor.input_mimes.clear();
        let mut request = CapabilityRequest {
            capability_id: descriptor.capability_id.clone(),
            model_id: Some(descriptor.model_id.clone()),
            params: serde_json::json!({"text": "read /tmp/file literally", "voice": "en-US", "speed": 1.0}),
            input_mime: None,
            input_base64: None,
            allow_public_pool: None,
        };
        assert!(request.validate_remote_for(&descriptor).is_ok());
        for params in [
            serde_json::json!({"text": "hello", "voice": "../secret"}),
            serde_json::json!({"text": "hello", "voice": ".."}),
            serde_json::json!({"text": "hello", "path": "/secret"}),
            serde_json::json!({"text": "hello", "speed": "1.0"}),
            serde_json::json!({"text": "a".repeat(129)}),
        ] {
            request.params = params;
            assert!(request.validate_remote_for(&descriptor).is_err());
        }
    }

    #[test]
    fn glb_rejects_external_uris() {
        let glb = |uri: &str| {
            let mut json = serde_json::to_vec(
                &serde_json::json!({"asset":{"version":"2.0"},"images":[{"uri":uri}]}),
            )
            .unwrap();
            json.resize(json.len().next_multiple_of(4), b' ');
            let mut bytes = b"glTF".to_vec();
            bytes.extend(2_u32.to_le_bytes());
            bytes.extend(((20 + json.len()) as u32).to_le_bytes());
            bytes.extend((json.len() as u32).to_le_bytes());
            bytes.extend(b"JSON");
            bytes.extend(json);
            bytes
        };
        assert!(
            validate_media_bytes("model/gltf-binary", &glb("data:image/png;base64,AAAA")).is_ok()
        );
        for uri in ["../../secret.png", "https://remote.example/image.png"] {
            assert!(validate_media_bytes("model/gltf-binary", &glb(uri)).is_err());
        }
    }

    #[test]
    fn every_supported_binary_format_checks_its_own_magic() {
        for (mime, valid, invalid) in [
            (
                "image/png",
                b"\x89PNG\r\n\x1a\n".as_slice(),
                b"\x89PNG".as_slice(),
            ),
            (
                "image/jpeg",
                b"\xff\xd8\xff".as_slice(),
                b"\xff\xd8".as_slice(),
            ),
            (
                "audio/wav",
                b"RIFF\x04\x00\x00\x00WAVE".as_slice(),
                b"RIFF\x04\x00\x00\x00AVI ".as_slice(),
            ),
            (
                "audio/x-wav",
                b"RIFF\x04\x00\x00\x00WAVE".as_slice(),
                b"RIFF".as_slice(),
            ),
            (
                "video/mp4",
                b"\x00\x00\x00\x0cftypisom".as_slice(),
                b"ftypisom".as_slice(),
            ),
            (
                "application/pdf",
                b"%PDF-1.7".as_slice(),
                b"PDF-1.7".as_slice(),
            ),
        ] {
            assert!(validate_media_bytes(mime, valid).is_ok(), "{mime}");
            assert!(validate_media_bytes(mime, invalid).is_err(), "{mime}");
        }
    }

    #[test]
    fn descriptor_input_cap_applies_to_combined_params_and_decoded_artifact() {
        let mut descriptor = descriptor();
        descriptor.max_input_bytes = 0;
        let mut request = CapabilityRequest {
            capability_id: descriptor.capability_id.clone(),
            model_id: Some(descriptor.model_id.clone()),
            params: serde_json::json!({}),
            input_mime: None,
            input_base64: None,
            allow_public_pool: None,
        };
        assert!(request.validate_for(&descriptor).is_ok());
        request.params = serde_json::json!({"prompt":"draw"});
        assert!(request.validate_for(&descriptor).is_err());
        let params_size = serde_json::to_vec(&request.params).unwrap().len() as u64;
        request.input_mime = Some("image/png".into());
        request.input_base64 = Some(STANDARD.encode(b"\x89PNG\r\n\x1a\n"));
        descriptor.max_input_bytes = params_size + 7;
        assert!(request.validate_for(&descriptor).is_err());
        descriptor.max_input_bytes += 1;
        assert!(request.validate_for(&descriptor).is_ok());
    }

    #[test]
    fn output_digest_covers_decoded_bytes_and_rejects_malformed_data() {
        let descriptor = descriptor();
        let payload = STANDARD.encode(b"\x89PNG\r\n\x1a\nartifact");
        let mut output = CapabilityOutput::from_payload(
            &descriptor,
            "image/png".into(),
            None,
            Some(payload),
            42,
        )
        .unwrap();
        assert!(output.validate_for(&descriptor).is_ok());
        output.artifact_sha256 = "00".repeat(32);
        assert!(output.validate_for(&descriptor).is_err());
        assert!(CapabilityOutput::from_payload(
            &descriptor,
            "image/png".into(),
            None,
            Some(STANDARD.encode(b"not png")),
            1,
        )
        .is_err());
        assert!(CapabilityOutput::from_payload(
            &descriptor,
            "image/png".into(),
            None,
            Some(STANDARD.encode([0; 129])),
            1,
        )
        .is_err());
    }
}
