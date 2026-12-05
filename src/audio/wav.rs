//! 语音服务的 WAV 边界：编码交错的 16 位 PCM，校验播放用的 RIFF 块。

/// 把完整的交错 PCM 帧编码为 WAV；不截断 RIFF 的 32 位长度字段。
pub fn encode_pcm16(
    samples: &[i16],
    sample_rate: u32,
    channels: u16,
) -> Result<Vec<u8>, &'static str> {
    if channels == 0 || sample_rate == 0 || !samples.len().is_multiple_of(usize::from(channels)) {
        return Err("采样率、声道数或 PCM 帧长度无效");
    }
    let block_align = channels.checked_mul(2).ok_or("WAV 每帧字节数过大")?;
    let byte_rate = sample_rate.checked_mul(u32::from(block_align)).ok_or("WAV 字节率过大")?;
    let (data_len, riff_len) = pcm_lengths(samples.len()).ok_or("录音超出 RIFF 长度上限")?;
    let capacity = usize::try_from(u64::from(riff_len) + 8).map_err(|_| "录音过大")?;
    let mut output = Vec::new();
    output.try_reserve_exact(capacity).map_err(|_| "无法为 WAV 分配内存")?;
    output.extend_from_slice(b"RIFF");
    output.extend_from_slice(&riff_len.to_le_bytes());
    output.extend_from_slice(b"WAVE");
    output.extend_from_slice(b"fmt ");
    output.extend_from_slice(&16u32.to_le_bytes());
    output.extend_from_slice(&1u16.to_le_bytes()); // PCM
    output.extend_from_slice(&channels.to_le_bytes());
    output.extend_from_slice(&sample_rate.to_le_bytes());
    output.extend_from_slice(&byte_rate.to_le_bytes());
    output.extend_from_slice(&block_align.to_le_bytes());
    output.extend_from_slice(&16u16.to_le_bytes());
    output.extend_from_slice(b"data");
    output.extend_from_slice(&data_len.to_le_bytes());
    for sample in samples {
        output.extend_from_slice(&sample.to_le_bytes());
    }
    Ok(output)
}

fn pcm_lengths(samples: usize) -> Option<(u32, u32)> {
    let data = u32::try_from(samples).ok()?.checked_mul(2)?;
    Some((data, data.checked_add(36)?))
}

/// 校验块边界，仅修复流式 WAV 的未知长度标记。正常 data 块后的填充与元数据不是音频。
#[cfg(any(windows, test))]
pub(super) fn normalize_wav(bytes: &mut [u8]) -> Result<(), &'static str> {
    const UNKNOWN: [u32; 2] = [0x7fff_ffff, u32::MAX];
    if bytes.get(..4) != Some(b"RIFF") || bytes.get(8..12) != Some(b"WAVE") {
        return Err("语音服务未返回 RIFF/WAVE 音频");
    }
    let riff = u32::try_from(bytes.len() - 8).map_err(|_| "WAV 文件过大")?;
    let declared = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    if declared != riff && !UNKNOWN.contains(&declared) {
        return Err("WAV 的 RIFF 长度与文件不符");
    }
    let mut offset = 12;
    let mut has_format = false;
    let mut has_data = false;
    let mut data_fix = None;
    while offset < bytes.len() {
        let (header, rest) = bytes[offset..].split_at_checked(8).ok_or("WAV 块头不完整")?;
        let size = u32::from_le_bytes(header[4..8].try_into().unwrap());
        // 百炼等流式输出把最后一个 data 块的长度留作占位符，实际长度由 EOF 确定。
        let size = if &header[..4] == b"data" && UNKNOWN.contains(&size) {
            let actual = rest.len() as u32; // 上面的 RIFF 长度检查也覆盖了每个子块。
            data_fix = Some((offset + 4, actual));
            actual as usize
        } else {
            size as usize
        };
        let padded =
            size.checked_add(size & 1).filter(|&n| n <= rest.len()).ok_or("WAV 块或填充不完整")?;
        match &header[..4] {
            b"fmt " if size >= 16 => has_format = true,
            b"fmt " => return Err("WAV 格式块不完整"),
            b"data" if !has_format => return Err("WAV 数据块前缺少格式块"),
            b"data" => has_data = true,
            _ => {}
        }
        offset += 8 + padded;
    }
    if !has_data {
        return Err("WAV 缺少数据块");
    }
    bytes[4..8].copy_from_slice(&riff.to_le_bytes());
    if let Some((offset, size)) = data_fix {
        bytes[offset..offset + 4].copy_from_slice(&size.to_le_bytes());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_a_valid_riff_header() {
        let wav = encode_pcm16(&[0, 1, -1], 16_000, 1).unwrap();

        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(u16::from_le_bytes([wav[20], wav[21]]), 1);
        assert_eq!(u16::from_le_bytes([wav[22], wav[23]]), 1);
        assert_eq!(u32::from_le_bytes([wav[24], wav[25], wav[26], wav[27]]), 16_000);
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(u32::from_le_bytes([wav[40], wav[41], wav[42], wav[43]]), 6);
        assert_eq!(wav.len(), 50);
        assert_eq!(&wav[44..], &[0, 0, 1, 0, 255, 255]);
    }

    #[test]
    fn pcm_checks_geometry_and_riff_limits_before_allocating() {
        assert!(encode_pcm16(&[], 0, 1).is_err());
        assert!(encode_pcm16(&[], 1, 0).is_err());
        assert!(encode_pcm16(&[0], 16_000, 2).is_err());
        assert!(encode_pcm16(&[], 1, u16::MAX).is_err());
        assert!(encode_pcm16(&[], u32::MAX, 1).is_err());
        let max = ((u32::MAX - 36) / 2) as usize;
        assert!(pcm_lengths(max).is_some());
        assert!(pcm_lengths(max + 1).is_none());
        assert!(pcm_lengths(usize::MAX).is_none());
        assert!(encode_pcm16(&[1, 2], 48_000, 2).is_ok());
    }

    #[test]
    fn playback_preserves_chunks_padding_and_metadata_after_data() {
        let mut wav = encode_pcm16(&[1], 16_000, 1).unwrap();
        wav.splice(12..12, *b"JUNK\0\0\0\0");
        wav.extend_from_slice(b"LIST\x01\0\0\0a\0");
        let len = (wav.len() as u32 - 8).to_le_bytes();
        wav[4..8].copy_from_slice(&len);
        let original = wav.clone();
        normalize_wav(&mut wav).unwrap();
        assert_eq!(wav, original);
    }

    #[test]
    fn playback_only_repairs_streaming_lengths() {
        let original = encode_pcm16(&[0; 4], 24_000, 1).unwrap();
        let mut wav = original.clone();
        wav[4..8].copy_from_slice(&0x7fff_ffff_u32.to_le_bytes());
        wav[40..44].copy_from_slice(&0x7fff_ffff_u32.to_le_bytes());
        normalize_wav(&mut wav).unwrap();
        assert_eq!(wav, original);
        wav[40..44].copy_from_slice(&10u32.to_le_bytes());
        assert!(normalize_wav(&mut wav).is_err());
        wav[36..40].copy_from_slice(b"JUNK");
        wav[40..44].copy_from_slice(&8u32.to_le_bytes());
        assert!(normalize_wav(&mut wav).is_err());
        assert!(normalize_wav(&mut wav[..10]).is_err());
    }
}
