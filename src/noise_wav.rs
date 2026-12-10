//! Bounded, read-only measurement of finalized WAV exports.
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

#[derive(Debug, serde::Serialize)]
pub(crate) struct Metrics {
    pub channels: u16,
    pub sample_rate: u32,
    pub frames: u64,
    pub bits_per_sample: u16,
    pub encoding: &'static str,
    pub peak_dbfs: Option<f64>,
    pub rms_dbfs: Option<f64>,
}

#[derive(Clone, Copy)]
struct Format {
    channels: u16,
    sample_rate: u32,
    bits: u16,
    align: usize,
    float: bool,
}

fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

fn u16_at(bytes: &[u8], i: usize) -> u16 {
    u16::from_le_bytes(bytes[i..i + 2].try_into().unwrap())
}

fn u32_at(bytes: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap())
}

fn read_fmt(file: &mut File, size: u64) -> io::Result<Format> {
    if !(size == 16 || size >= 18) {
        return Err(invalid("invalid WAV format chunk length"));
    }
    let mut bytes = [0; 18];
    file.read_exact(&mut bytes[..if size == 16 { 16 } else { 18 }])?;
    if size >= 18 && u64::from(u16_at(&bytes, 16)) + 18 != size {
        return Err(invalid("inconsistent WAV format extension length"));
    }
    let code = u16_at(&bytes, 0);
    let channels = u16_at(&bytes, 2);
    let sample_rate = u32_at(&bytes, 4);
    let bytes_per_second = u32_at(&bytes, 8);
    let align = usize::from(u16_at(&bytes, 12));
    let bits = u16_at(&bytes, 14);
    let float = match (code, bits) {
        (1, 16 | 24 | 32) => false,
        (3, 32) => true,
        _ => return Err(invalid("unsupported WAV encoding")),
    };
    if channels == 0
        || sample_rate == 0
        || align != usize::from(channels) * usize::from(bits / 8)
        || u64::from(bytes_per_second) != u64::from(sample_rate) * align as u64
    {
        return Err(invalid("inconsistent WAV frame geometry"));
    }
    Ok(Format {
        channels,
        sample_rate,
        bits,
        align,
        float,
    })
}

fn same_file(left: &Metadata, right: &Metadata) -> bool {
    left.is_file()
        && right.is_file()
        && left.dev() == right.dev()
        && left.ino() == right.ino()
        && left.len() == right.len()
        && (left.mtime(), left.mtime_nsec()) == (right.mtime(), right.mtime_nsec())
        && (left.ctime(), left.ctime_nsec()) == (right.ctime(), right.ctime_nsec())
}

pub(crate) fn measure(path: &Path) -> io::Result<Metrics> {
    let initial = fs::symlink_metadata(path)?;
    if !initial.is_file() {
        return Err(invalid("not a regular WAV file"));
    }
    // Do not follow a symlink or block on a FIFO substituted before the open.
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let opened = file.metadata()?;
    if !same_file(&initial, &opened) {
        return Err(invalid("WAV changed before measurement"));
    }
    let result = measure_file(&mut file, opened.len())?;
    if !same_file(&opened, &file.metadata()?) || !same_file(&opened, &fs::symlink_metadata(path)?) {
        return Err(invalid("WAV changed during measurement"));
    }
    Ok(result)
}

fn measure_file(file: &mut File, file_size: u64) -> io::Result<Metrics> {
    let mut header = [0; 12];
    file.read_exact(&mut header)?;
    if &header[..4] != b"RIFF" || &header[8..] != b"WAVE" {
        return Err(invalid("not a classic RIFF WAV"));
    }
    let riff_end = 8 + u64::from(u32_at(&header, 4));
    if riff_end != file_size || riff_end < 12 {
        return Err(invalid("WAV length does not match RIFF header"));
    }

    let mut pos = 12;
    let mut format = None;
    let mut data = None;
    while pos < riff_end {
        if riff_end - pos < 8 {
            return Err(invalid("incomplete WAV chunk header"));
        }
        file.seek(SeekFrom::Start(pos))?;
        let mut chunk = [0; 8];
        file.read_exact(&mut chunk)?;
        let size = u64::from(u32_at(&chunk, 4));
        let start = pos + 8;
        let end = start + size;
        if end > riff_end {
            return Err(invalid("WAV chunk exceeds RIFF length"));
        }
        match &chunk[..4] {
            b"fmt " if format.is_none() => format = Some(read_fmt(file, size)?),
            b"data" if data.is_none() && format.is_some() => data = Some((start, size)),
            b"fmt " | b"data" => return Err(invalid("duplicate or out-of-order WAV chunk")),
            _ => {}
        }
        let unpadded_pcm24_data = &chunk[..4] == b"data"
            && end == riff_end
            && format.is_some_and(|f| f.bits == 24 && !f.float);
        pos = if unpadded_pcm24_data {
            end
        } else {
            end + size % 2
        };
        if pos > riff_end {
            return Err(invalid("missing RIFF chunk padding"));
        }
    }

    let fmt = format.ok_or_else(|| invalid("WAV is missing a format chunk"))?;
    let (start, size) = data.ok_or_else(|| invalid("WAV is missing a data chunk"))?;
    if size == 0 || size % fmt.align as u64 != 0 {
        return Err(invalid("empty WAV or incomplete sample frame"));
    }
    file.seek(SeekFrom::Start(start))?;
    measure_samples(file, fmt, size)
}

fn measure_samples(file: &mut File, fmt: Format, size: u64) -> io::Result<Metrics> {
    const BLOCK_BYTES: usize = 64 * 1024;
    // The validated block alignment is a nonzero on-disk u16 and fits here.
    let block_bytes = BLOCK_BYTES / fmt.align * fmt.align;
    let mut block = vec![0; block_bytes];
    let mut sums = vec![0.0_f64; usize::from(fmt.channels)];
    let mut peak = 0.0_f64;
    let mut remaining = size;
    while remaining != 0 {
        let take = remaining.min(block_bytes as u64) as usize;
        file.read_exact(&mut block[..take])?;
        let data = &block[..take];
        match (fmt.float, fmt.bits) {
            (false, 16) => {
                measure_block::<2>(data, &mut sums, &mut peak, |x| {
                    f64::from(i16::from_le_bytes(x)) / 32_768.0
                })?;
            }
            (false, 24) => {
                measure_block::<3>(data, &mut sums, &mut peak, |[a, b, c]| {
                    // Shift left by eight bits to sign-extend via i32 decoding.
                    f64::from(i32::from_le_bytes([0, a, b, c])) / 2_147_483_648.0
                })?;
            }
            (false, 32) => {
                measure_block::<4>(data, &mut sums, &mut peak, |x| {
                    f64::from(i32::from_le_bytes(x)) / 2_147_483_648.0
                })?;
            }
            (true, 32) => {
                measure_block::<4>(data, &mut sums, &mut peak, |x| {
                    f64::from(f32::from_le_bytes(x))
                })?;
            }
            _ => unreachable!("validated format"),
        }
        remaining -= take as u64;
    }
    let frames = size / fmt.align as u64;
    let maximum_sum = sums.into_iter().fold(0.0_f64, f64::max);
    Ok(Metrics {
        channels: fmt.channels,
        sample_rate: fmt.sample_rate,
        frames,
        bits_per_sample: fmt.bits,
        encoding: if fmt.float { "float" } else { "pcm" },
        peak_dbfs: (peak != 0.0).then(|| 20.0 * peak.log10()),
        rms_dbfs: (maximum_sum != 0.0).then(|| 10.0 * (maximum_sum / frames as f64).log10()),
    })
}

fn measure_block<const N: usize>(
    data: &[u8],
    sums: &mut [f64],
    peak: &mut f64,
    decode: impl Fn([u8; N]) -> f64,
) -> io::Result<()> {
    // Each block contains complete frames, so channel numbering starts at zero.
    for frame in data.chunks_exact(N * sums.len()) {
        for (sample, sum) in frame.as_chunks::<N>().0.iter().zip(sums.iter_mut()) {
            let value = decode(*sample);
            if !value.is_finite() {
                return Err(invalid("WAV contains a nonfinite sample"));
            }
            *peak = peak.max(value.abs());
            *sum += value * value;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn wave(code: u16, bits: u16, channels: u16, data: &[u8], padded: bool) -> Vec<u8> {
        let align = channels * (bits / 8);
        let rate = 48_000_u32;
        let mut wav = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0".to_vec();
        for value in [code, channels] {
            wav.extend(value.to_le_bytes());
        }
        wav.extend(rate.to_le_bytes());
        wav.extend((rate * u32::from(align)).to_le_bytes());
        wav.extend(align.to_le_bytes());
        wav.extend(bits.to_le_bytes());
        wav.extend(b"data");
        wav.extend((data.len() as u32).to_le_bytes());
        wav.extend(data);
        if padded && data.len() % 2 == 1 {
            wav.push(0);
        }
        let riff_size = (wav.len() - 8) as u32;
        wav[4..8].copy_from_slice(&riff_size.to_le_bytes());
        wav
    }

    fn metrics(wav: &[u8]) -> io::Result<Metrics> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("audio.wav");
        fs::write(&path, wav)?;
        measure(&path)
    }

    #[test]
    fn accepts_lamb_odd_pcm24_and_spec_padded_pcm24() {
        for padded in [false, true] {
            let m = metrics(&wave(1, 24, 1, &[0, 0, 0x80], padded)).unwrap();
            assert_eq!(m.frames, 1);
            assert_eq!(m.channels, 1);
            assert_eq!(m.sample_rate, 48_000);
            assert_eq!(m.bits_per_sample, 24);
            assert_eq!(m.encoding, "pcm");
            assert_eq!(m.peak_dbfs, Some(0.0));
            assert_eq!(m.rms_dbfs, Some(0.0));
        }
    }

    #[test]
    fn keeps_channels_separate_with_worst_channel_rms() {
        let data: Vec<_> = [0.5_f32, -0.5, 0.0, -0.5]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        let m = metrics(&wave(3, 32, 2, &data, false)).unwrap();
        assert_eq!(m.frames, 2);
        assert_eq!(m.channels, 2);
        assert_eq!(m.encoding, "float");
        assert!((m.peak_dbfs.unwrap() + 6.0206).abs() < 0.0001);
        assert!((m.rms_dbfs.unwrap() + 6.0206).abs() < 0.0001);
    }

    #[test]
    fn handles_a_full_pcm16_quiet_sample_without_rounding() {
        let m = metrics(&wave(1, 16, 1, &[1, 0], false)).unwrap();
        assert!((m.peak_dbfs.unwrap() + 90.309).abs() < 0.001);
        assert_eq!(m.rms_dbfs, m.peak_dbfs);
    }

    #[test]
    fn measures_the_last_pcm24_sample_across_read_blocks() {
        let mut samples = vec![0; 3 * 70_001];
        samples[0] = 1; // Smallest positive PCM24 sample.
        let last = samples.len() - 3;
        samples[last..].copy_from_slice(&[0, 0, 0x40]); // 0.5 full scale.
        let m = metrics(&wave(1, 24, 1, &samples, false)).unwrap();
        assert_eq!(m.frames, 70_001);
        assert!((m.peak_dbfs.unwrap() - 20.0 * 0.5_f64.log10()).abs() < 1e-10);
        let expected_rms = ((0.25 + (1.0_f64 / 8_388_608.0).powi(2)) / 70_001.0).sqrt();
        assert!((m.rms_dbfs.unwrap() - 20.0 * expected_rms.log10()).abs() < 1e-10);
    }

    #[test]
    fn handles_a_padded_unrecognized_chunk_before_the_audio_data() {
        let mut wav = wave(1, 16, 1, &[0, 0], false);
        wav.splice(36..36, *b"JUNK\x01\0\0\0a\0");
        let riff_size = (wav.len() - 8) as u32;
        wav[4..8].copy_from_slice(&riff_size.to_le_bytes());
        assert_eq!(metrics(&wav).unwrap().frames, 1);
        wav[40] = 255; // Declared size exceeds RIFF length.
        assert!(metrics(&wav).is_err());
    }

    #[test]
    fn signed_float_zeros_report_separately_from_nonfinite_data() {
        let m = metrics(&wave(3, 32, 1, &(-0.0_f32).to_le_bytes(), false)).unwrap();
        assert_eq!(m.peak_dbfs, None);
        assert_eq!(m.rms_dbfs, None);
        for bad in [f32::NAN, f32::INFINITY] {
            assert!(metrics(&wave(3, 32, 1, &bad.to_le_bytes(), false)).is_err());
        }
    }

    #[test]
    fn rejects_incomplete_or_inconsistent_wavs() {
        let valid = wave(1, 32, 1, &[0; 4], false);
        assert!(metrics(&valid[..valid.len() - 1]).is_err());
        assert!(metrics(&wave(1, 16, 2, &[0; 2], false)).is_err());
        assert!(metrics(&wave(1, 16, 1, &[], false)).is_err());
        let mut wrong_riff_size = valid.clone();
        wrong_riff_size.push(0);
        assert!(metrics(&wrong_riff_size).is_err());
        let mut wrong_byte_rate = valid;
        wrong_byte_rate[28] ^= 1;
        assert!(metrics(&wrong_byte_rate).is_err());
    }

    #[test]
    fn rejects_symlinks_and_nonregular_entries() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("audio.wav");
        fs::write(&original, wave(1, 16, 1, &[0; 2], false)).unwrap();
        let link = dir.path().join("link.wav");
        symlink(original, &link).unwrap();
        assert!(measure(&link).is_err());
        assert!(measure(dir.path()).is_err());
    }
}
