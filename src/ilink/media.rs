//! 媒体加解密。iLink 所有媒体走 CDN，AES-128-ECB + PKCS#7。
//!
//! `aes_key` 线上编码不唯一（AstrBot `parse_media_aes_key` 与腾讯包 `pic-decrypt.ts` 均兼容）：
//! - `base64(16 字节 raw key)`
//! - `base64(32 字符 hex 字符串)` → 再 hex 解码得 16 字节
//!
//! 入站解密优先级：`image_item.aeskey`（hex）> `media.aes_key`（base64，两种编码）。

use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit, generic_array::GenericArray};
use base64::Engine;
use thiserror::Error;

type Aes128 = aes::Aes128;

#[derive(Debug, Error)]
pub enum MediaError {
    #[error("empty media aes key")]
    EmptyKey,
    #[error("unsupported media aes key format ({0} bytes decoded)")]
    UnsupportedKey(usize),
    #[error("aes decrypt failed (bad padding or wrong key)")]
    Decrypt,
    #[error("hex decode failed: {0}")]
    Hex(#[from] hex::FromHexError),
}

/// 解析线上 aes_key（base64，兼容 raw-16B 与 hex-string-32 两种）→ 16 字节 key
pub fn parse_media_aes_key(value: &str) -> Result<[u8; 16], MediaError> {
    let v = value.trim();
    if v.is_empty() {
        return Err(MediaError::EmptyKey);
    }
    // 补足 base64 padding
    let mut padded = v.to_string();
    let rem = padded.len() % 4;
    if rem != 0 {
        padded.push_str(&"=".repeat(4 - rem));
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(padded.as_bytes())
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(padded.as_bytes()))
        .map_err(|_| MediaError::UnsupportedKey(0))?;
    if decoded.len() == 16 {
        let mut k = [0u8; 16];
        k.copy_from_slice(&decoded);
        return Ok(k);
    }
    if decoded.len() == 32 {
        if let Ok(s) = std::str::from_utf8(&decoded) {
            if s.chars().all(|c| c.is_ascii_hexdigit()) {
                let hexbytes = hex::decode(s)?;
                let mut k = [0u8; 16];
                k.copy_from_slice(&hexbytes);
                return Ok(k);
            }
        }
    }
    Err(MediaError::UnsupportedKey(decoded.len()))
}

/// 入站图片：`image_item.aeskey`（hex）优先，回退 `media.aes_key`
pub fn inbound_image_key(hex_key: &str, media_key: &str) -> Result<[u8; 16], MediaError> {
    let h = hex_key.trim();
    if !h.is_empty() {
        let b = hex::decode(h)?;
        if b.len() == 16 {
            let mut k = [0u8; 16];
            k.copy_from_slice(&b);
            return Ok(k);
        }
    }
    parse_media_aes_key(media_key)
}

/// 手动 PKCS7（空输入也补一整块）
fn pkcs7_pad(data: &[u8]) -> Vec<u8> {
    let pad = 16 - (data.len() % 16);
    let mut v = Vec::with_capacity(data.len() + pad);
    v.extend_from_slice(data);
    v.extend(std::iter::repeat_n(pad as u8, pad));
    v
}

fn pkcs7_unpad(data: &[u8]) -> Result<Vec<u8>, MediaError> {
    let Some(&last) = data.last() else { return Err(MediaError::Decrypt) };
    if last == 0 || last > 16 || data.len() < last as usize || !data[data.len() - last as usize..].iter().all(|&b| b == last) {
        return Err(MediaError::Decrypt);
    }
    Ok(data[..data.len() - last as usize].to_vec())
}

/// AES-128-ECB 逐块加/解密（无 padding 处理），输入长度必须是 16 倍数。
/// ECB = 每块独立加密，直接用 Aes128 的 BlockEncrypt/BlockDecrypt，不经 ecb crate。
fn ecb_encrypt_blocks(key: &[u8; 16], data: &[u8]) -> Vec<u8> {
    assert_eq!(data.len() % 16, 0);
    let enc = Aes128::new(key.into());
    let mut out = data.to_vec();
    for chunk in out.chunks_exact_mut(16) {
        enc.encrypt_block(GenericArray::from_mut_slice(chunk));
    }
    out
}

fn ecb_decrypt_blocks(key: &[u8; 16], data: &[u8]) -> Vec<u8> {
    assert_eq!(data.len() % 16, 0);
    let dec = Aes128::new(key.into());
    let mut out = data.to_vec();
    for chunk in out.chunks_exact_mut(16) {
        dec.decrypt_block(GenericArray::from_mut_slice(chunk));
    }
    out
}

pub fn decrypt_ecb(key: &[u8; 16], ciphertext: &[u8]) -> Result<Vec<u8>, MediaError> {
    if ciphertext.is_empty() || ciphertext.len() % 16 != 0 {
        return Err(MediaError::Decrypt);
    }
    pkcs7_unpad(&ecb_decrypt_blocks(key, ciphertext))
}

pub fn encrypt_ecb(key: &[u8; 16], plaintext: &[u8]) -> Vec<u8> {
    ecb_encrypt_blocks(key, &pkcs7_pad(plaintext))
}

/// 密文长度（PKCS7 对空输入也补满一块）
pub fn padded_size(n: usize) -> usize {
    if n % 16 == 0 {
        n + 16
    } else {
        n + (16 - n % 16)
    }
}

pub fn random_key() -> [u8; 16] {
    use rand::RngCore;
    let mut k = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut k);
    k
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    #[test]
    fn roundtrip() {
        let key = [7u8; 16];
        for n in [0usize, 1, 15, 16, 17, 1000] {
            let plain: Vec<u8> = (0..n).map(|i| (i % 251) as u8).collect();
            let ct = encrypt_ecb(&key, &plain);
            assert_eq!(ct.len(), padded_size(n), "n={n}");
            // 先验证手动 unpad 逻辑
            let raw = ecb_decrypt_blocks(&key, &ct);
            let unpadded = pkcs7_unpad(&raw).unwrap_or_else(|e| panic!("n={n} unpad: {e:?} raw_len={} last={:?}", raw.len(), raw.last()));
            assert_eq!(unpadded, plain, "n={n}");
            assert_eq!(decrypt_ecb(&key, &ct).unwrap(), plain, "n={n}");
        }
    }

    #[test]
    fn key_encodings() {
        let raw = [0x01u8, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54, 0x32, 0x10];
        // base64(raw 16B)
        let b64_raw = base64::engine::general_purpose::STANDARD.encode(raw);
        assert_eq!(parse_media_aes_key(&b64_raw).unwrap(), raw);
        // base64(hex string 32 chars) —— 无 padding 时长度 44 有 padding，这里测 Tencent 常见的无 '=' 形态
        let hexstr = hex::encode(raw);
        let b64_hex = base64::engine::general_purpose::STANDARD.encode(hexstr.as_bytes());
        assert_eq!(parse_media_aes_key(&b64_hex).unwrap(), raw);
        // 去掉 padding 也能解
        let trimmed = b64_raw.trim_end_matches('=');
        assert_eq!(parse_media_aes_key(trimmed).unwrap(), raw);
        // hex 直传（image_item.aeskey）
        assert_eq!(inbound_image_key(&hexstr, "").unwrap(), raw);
        assert_eq!(inbound_image_key("", &b64_hex).unwrap(), raw);
        assert!(parse_media_aes_key("").is_err());
        assert!(parse_media_aes_key("AAAA").is_err());
    }
}
