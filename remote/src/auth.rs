//! 设备令牌生成与哈希校验。
//!
//! 桌面端只保存摘要：配对时展示一次原始令牌，之后连接只比较摘要。

use std::fmt::Write as _;

use sha2::{Digest, Sha256};

/// 从密码学随机源取满 32 字节；不可用时不签发令牌。
pub fn try_new_token() -> Result<String, rustls::crypto::GetRandomFailed> {
    let mut bytes = [0; 32];
    rustls::crypto::aws_lc_rs::default_provider().secure_random.fill(&mut bytes)?;
    Ok(hex(&bytes))
}

/// 生成 256 位随机令牌（64 个十六进制字符）。需要处理熵源故障时使用 [`try_new_token`]。
pub fn new_token() -> String {
    try_new_token().expect("系统安全随机源不可用，不能生成设备令牌")
}

/// 令牌摘要（SHA-256 十六进制）。
pub fn hash_token(token: &str) -> String {
    hex(&Sha256::digest(token.as_bytes()))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// 比较令牌与已存摘要。
pub fn verify(token: &str, hash: &str) -> bool {
    hash_token(token) == hash
}
