//! Saved front-end features: a song's onset strengths and chroma, without
//! its audio. A few numbers per 11.6 ms can't be played back as the song,
//! so real recordings can be kept as test data.
//!
//! Format (little-endian): `KBF\0`, then u32 [`FRONT_VERSION`], u32 sample
//! rate, u32 hop; then one record per hop: u8 flags (1 = quiet,
//! 2 = has chroma), f32 flux, f32 low, and 12 × f32 chroma if flag 2.

use crate::dsp::{FRONT_VERSION, Features, HOP, SR};
use std::io::{self, Read, Write};

const MAGIC: &[u8; 4] = b"KBF\0";
const QUIET: u8 = 1;
const CHROMA: u8 = 2;

/// Writes features one hop at a time.
pub struct FeatureWriter<W: Write> {
    w: W,
}

impl<W: Write> FeatureWriter<W> {
    pub fn new(mut w: W) -> io::Result<Self> {
        w.write_all(MAGIC)?;
        for v in [FRONT_VERSION, SR as u32, HOP as u32] {
            w.write_all(&v.to_le_bytes())?;
        }
        Ok(FeatureWriter { w })
    }

    pub fn push(&mut self, f: &Features) -> io::Result<()> {
        let flags = if f.quiet { QUIET } else { 0 } | if f.chroma.is_some() { CHROMA } else { 0 };
        self.w.write_all(&[flags])?;
        self.w.write_all(&f.flux.to_le_bytes())?;
        self.w.write_all(&f.low.to_le_bytes())?;
        if let Some(c) = f.chroma {
            for v in c {
                self.w.write_all(&v.to_le_bytes())?;
            }
        }
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<W> {
        self.w.flush()?;
        Ok(self.w)
    }
}

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

/// Reads a whole feature file. Refuses files from another front-end
/// version, sample rate or hop, which would replay as a different song.
pub fn read_features(mut r: impl Read) -> io::Result<Vec<Features>> {
    let mut head = [0u8; 16];
    r.read_exact(&mut head)?;
    if &head[..4] != MAGIC {
        return Err(invalid("not a keybeat feature file".into()));
    }
    let word = |i: usize| u32::from_le_bytes(head[i..i + 4].try_into().unwrap());
    let (version, sr, hop) = (word(4), word(8), word(12));
    if version != FRONT_VERSION {
        return Err(invalid(format!(
            "features from front-end version {version}, this keybeat is version {FRONT_VERSION}: \
             make them again from the audio"
        )));
    }
    if sr != SR as u32 || hop != HOP as u32 {
        return Err(invalid(format!(
            "features at {sr} Hz, hop {hop}; expected {} Hz, hop {HOP}",
            SR as u32
        )));
    }
    let mut out = Vec::new();
    let mut flags = [0u8; 1];
    let mut num = [0u8; 4];
    let mut f32_from = |r: &mut dyn Read| -> io::Result<f32> {
        r.read_exact(&mut num)?;
        Ok(f32::from_le_bytes(num))
    };
    loop {
        match r.read(&mut flags)? {
            0 => break,
            _ if flags[0] & !(QUIET | CHROMA) != 0 => {
                return Err(invalid(format!("bad flags at hop {}", out.len())));
            }
            _ => {}
        }
        let flux = f32_from(&mut r)?;
        let low = f32_from(&mut r)?;
        let chroma = if flags[0] & CHROMA != 0 {
            let mut c = [0.0f32; 12];
            for v in c.iter_mut() {
                *v = f32_from(&mut r)?;
            }
            Some(c)
        } else {
            None
        };
        out.push(Features {
            flux,
            low,
            quiet: flags[0] & QUIET != 0,
            chroma,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let feats = vec![
            Features {
                flux: 0.5,
                low: 0.25,
                quiet: false,
                chroma: None,
            },
            Features {
                flux: 0.0,
                low: 0.0,
                quiet: true,
                chroma: None,
            },
            Features {
                flux: 1.5,
                low: 0.0,
                quiet: false,
                chroma: Some(std::array::from_fn(|i| i as f32 / 11.0)),
            },
        ];
        let mut w = FeatureWriter::new(Vec::new()).unwrap();
        for f in &feats {
            w.push(f).unwrap();
        }
        let bytes = w.finish().unwrap();
        assert_eq!(read_features(&bytes[..]).unwrap(), feats);
    }

    #[test]
    fn refuses_other_versions_and_junk() {
        let mut bytes = FeatureWriter::new(Vec::new()).unwrap().finish().unwrap();
        bytes[4] = bytes[4].wrapping_add(1);
        let err = read_features(&bytes[..]).unwrap_err().to_string();
        assert!(err.contains("make them again"), "{err}");
        assert!(read_features(&b"RIFF0000000000000000"[..]).is_err());
        // A record cut short.
        let mut w = FeatureWriter::new(Vec::new()).unwrap();
        w.push(&Features::default()).unwrap();
        let mut bytes = w.finish().unwrap();
        bytes.pop();
        assert!(read_features(&bytes[..]).is_err());
    }
}
