//! Minisign 公钥/签名解码与载荷验签（对齐 `src-tauri/tauri.conf.json` 与 Tauri updater 签名格式）。

use std::io::Read;

use minisign_verify::{PublicKey, Signature};

use crate::traits::{CoreError, CoreResult};

/// `src-tauri/tauri.conf.json` 中的 Bangumini 官方更新公钥（Base64 编码的 minisign.pub）。
pub const BANGUMINI_UPDATER_PUBKEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDdGMDVDODIxRjczRDJFRkMKUldUOExqMzNJY2dGZnp1ZUZMbG9HZFR3Z0tYZE9mYmxSQXhiWXMzUldRRE81SVIzS3JrZ01kUGkK";

/// 标准 RFC 4648 Base64 解码器（允许忽略空白换行）。
pub fn decode_base64(input: &str) -> CoreResult<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }

    let cleaned: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if cleaned.len() % 4 != 0 {
        return Err(CoreError::Validation(
            "invalid base64 length".to_string(),
        ));
    }

    let mut out = Vec::with_capacity((cleaned.len() / 4) * 3);
    for (idx, chunk) in cleaned.chunks_exact(4).enumerate() {
        let is_last = idx + 1 == cleaned.len() / 4;
        let a = val(chunk[0])
            .ok_or_else(|| CoreError::Validation("invalid base64 character".to_string()))?;
        let b = val(chunk[1])
            .ok_or_else(|| CoreError::Validation("invalid base64 character".to_string()))?;

        match (chunk[2], chunk[3]) {
            (b'=', b'=') if is_last => {
                out.push((a << 2) | (b >> 4));
            }
            (c_byte, b'=') if is_last => {
                let c = val(c_byte).ok_or_else(|| {
                    CoreError::Validation("invalid base64 character".to_string())
                })?;
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
            }
            (c_byte, d_byte) => {
                let c = val(c_byte).ok_or_else(|| {
                    CoreError::Validation("invalid base64 character".to_string())
                })?;
                let d = val(d_byte).ok_or_else(|| {
                    CoreError::Validation("invalid base64 character".to_string())
                })?;
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
                out.push((c << 6) | d);
            }
        }
    }
    Ok(out)
}

/// 标准 RFC 4648 Base64 编码器（主要用于测试及工具函数）。
pub fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0b11) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0b1111) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0b11_1111) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// 解析 Minisign 公钥（兼容 Tauri Base64 封装 `.pub` 文本、原始 `.pub` 文本及单行 Base64 公钥）。
pub fn decode_minisign_public_key(pubkey: &str) -> CoreResult<PublicKey> {
    let trimmed = pubkey.trim();
    if trimmed.contains('\n') || trimmed.starts_with("untrusted comment:") {
        return PublicKey::decode(trimmed)
            .map_err(|e| CoreError::Validation(format!("invalid minisign public key: {e}")));
    }

    if let Ok(raw_bytes) = decode_base64(trimmed) {
        if let Ok(text) = std::str::from_utf8(&raw_bytes) {
            if text.contains('\n') || text.starts_with("untrusted comment:") {
                if let Ok(pk) = PublicKey::decode(text) {
                    return Ok(pk);
                }
            }
        }
    }

    PublicKey::from_base64(trimmed)
        .map_err(|e| CoreError::Validation(format!("invalid minisign public key: {e}")))
}

/// 解析 Minisign 签名（兼容原始 `.sig` 文本与 Tauri Base64 封装签名）。
pub fn decode_minisign_signature(signature: &str) -> CoreResult<Signature> {
    let trimmed = signature.trim();
    if trimmed.contains('\n') || trimmed.starts_with("untrusted comment:") {
        return Signature::decode(trimmed)
            .map_err(|e| CoreError::Validation(format!("invalid minisign signature: {e}")));
    }

    let raw_bytes = decode_base64(trimmed)
        .map_err(|e| CoreError::Validation(format!("invalid minisign signature encoding: {e}")))?;
    let text = std::str::from_utf8(&raw_bytes)
        .map_err(|e| CoreError::Validation(format!("invalid minisign signature utf-8: {e}")))?;
    Signature::decode(text)
        .map_err(|e| CoreError::Validation(format!("invalid minisign signature: {e}")))
}

/// 使用 Minisign 公钥校验字节载荷的签名。
pub fn verify_payload_signature(
    pubkey: &str,
    payload: &[u8],
    signature: &str,
    allow_legacy: bool,
) -> CoreResult<()> {
    let pk = decode_minisign_public_key(pubkey)?;
    let sig = decode_minisign_signature(signature)?;
    pk.verify(payload, &sig, allow_legacy)
        .map_err(|e| CoreError::Validation(format!("minisign verification failed: {e}")))
}

/// 流式校验大型安装包文件的 Minisign 签名（仅支持预哈希签名，与 `minisign-verify` 一致）。
pub fn verify_reader_signature<R: Read>(
    pubkey: &str,
    mut reader: R,
    signature: &str,
) -> CoreResult<()> {
    let pk = decode_minisign_public_key(pubkey)?;
    let sig = decode_minisign_signature(signature)?;
    let mut verifier = pk
        .verify_stream(&sig)
        .map_err(|e| CoreError::Validation(format!("minisign stream init failed: {e}")))?;
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        verifier.update(&buf[..n]);
    }
    verifier
        .finalize()
        .map_err(|e| CoreError::Validation(format!("minisign verification failed: {e}")))
}
