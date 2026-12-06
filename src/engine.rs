//! Audio engine: plain peak normalization (one constant gain, no compression).
use hound::{SampleFormat, WavReader, WavWriter};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Debug)]
pub struct Outcome {
    pub peak_before_db: f64,
    pub peak_after_db: f64,
    pub gain_db: f64,
}

#[derive(Debug)]
pub enum EngineError {
    Stopped,
    Skipped(String),
    Failed(String),
}

fn fail<E: std::fmt::Display>(e: E) -> EngineError {
    EngineError::Failed(e.to_string())
}

/// <folder of original>/normalized/<name>-N.wav
pub fn dest_path(src: &Path) -> PathBuf {
    let dir = src.parent().unwrap_or_else(|| Path::new("."));
    let stem = src
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "audio".to_string());
    dir.join("normalized").join(format!("{stem}-N.wav"))
}

fn to_db(x: f64) -> f64 {
    if x <= 0.0 {
        f64::NEG_INFINITY
    } else {
        20.0 * x.log10()
    }
}

/// Normalize `src` so its peak lands at `target_db` dBFS. Progress runs 0.0..=1.0
/// (first half: peak scan, second half: writing). Output goes to a temp file and is
/// renamed over the destination only when complete.
pub fn normalize(
    src: &Path,
    target_db: f64,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(f32),
) -> Result<Outcome, EngineError> {
    let mut reader = WavReader::open(src).map_err(fail)?;
    let spec = reader.spec();
    let total = reader.len() as u64;
    if total == 0 {
        return Err(EngineError::Skipped("no audio data".into()));
    }
    let is_float = spec.sample_format == SampleFormat::Float;
    let supported = match (spec.sample_format, spec.bits_per_sample) {
        (SampleFormat::Int, 8) | (SampleFormat::Int, 16) | (SampleFormat::Int, 24) | (SampleFormat::Int, 32) => true,
        (SampleFormat::Float, 32) => true,
        _ => false,
    };
    if !supported {
        return Err(EngineError::Skipped(format!(
            "unsupported format ({}-bit {:?})",
            spec.bits_per_sample, spec.sample_format
        )));
    }
    let full_scale: f64 = if is_float { 1.0 } else { 2f64.powi(spec.bits_per_sample as i32 - 1) };

    // Pass 1: find the peak.
    let mut peak = 0f64;
    let mut n = 0u64;
    if is_float {
        for s in reader.samples::<f32>() {
            let a = (s.map_err(fail)? as f64).abs();
            if a > peak {
                peak = a;
            }
            n += 1;
            if n & 0xFFFF == 0 {
                if stop.load(Ordering::Relaxed) {
                    return Err(EngineError::Stopped);
                }
                progress(0.5 * (n as f32 / total as f32));
            }
        }
    } else {
        for s in reader.samples::<i32>() {
            let a = (s.map_err(fail)? as i64).abs() as f64;
            if a > peak {
                peak = a;
            }
            n += 1;
            if n & 0xFFFF == 0 {
                if stop.load(Ordering::Relaxed) {
                    return Err(EngineError::Stopped);
                }
                progress(0.5 * (n as f32 / total as f32));
            }
        }
    }
    peak /= full_scale;
    if !(peak > 0.0) {
        return Err(EngineError::Skipped("silent file".into()));
    }
    let gain = 10f64.powf(target_db / 20.0) / peak;

    // Pass 2: apply the gain and write.
    let mut reader = WavReader::open(src).map_err(fail)?;
    let dest = dest_path(src);
    let dir = dest.parent().unwrap().to_path_buf();
    fs::create_dir_all(&dir).map_err(fail)?;
    let tmp = dir.join(format!(".{}.tmp", dest.file_name().unwrap().to_string_lossy()));

    let result: Result<f64, EngineError> = (|| {
        let mut writer = WavWriter::create(&tmp, spec).map_err(fail)?;
        let mut out_peak = 0f64;
        let mut n = 0u64;
        if is_float {
            for s in reader.samples::<f32>() {
                let v = (s.map_err(fail)? as f64 * gain) as f32;
                let a = (v as f64).abs();
                if a > out_peak {
                    out_peak = a;
                }
                writer.write_sample(v).map_err(fail)?;
                n += 1;
                if n & 0xFFFF == 0 {
                    if stop.load(Ordering::Relaxed) {
                        return Err(EngineError::Stopped);
                    }
                    progress(0.5 + 0.5 * (n as f32 / total as f32));
                }
            }
        } else {
            let max = full_scale as i64 - 1;
            let min = -(full_scale as i64);
            for s in reader.samples::<i32>() {
                let v = ((s.map_err(fail)? as f64) * gain).round() as i64;
                let v = v.clamp(min, max);
                let a = v.abs() as f64;
                if a > out_peak {
                    out_peak = a;
                }
                writer.write_sample(v as i32).map_err(fail)?;
                n += 1;
                if n & 0xFFFF == 0 {
                    if stop.load(Ordering::Relaxed) {
                        return Err(EngineError::Stopped);
                    }
                    progress(0.5 + 0.5 * (n as f32 / total as f32));
                }
            }
            out_peak /= full_scale;
        }
        writer.finalize().map_err(fail)?;
        Ok(out_peak)
    })();

    match result {
        Ok(out_peak) => {
            fs::rename(&tmp, &dest).map_err(|e| {
                let _ = fs::remove_file(&tmp);
                fail(e)
            })?;
            progress(1.0);
            Ok(Outcome {
                peak_before_db: to_db(peak),
                peak_after_db: to_db(out_peak),
                gain_db: 20.0 * gain.log10(),
            })
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hound::{WavSpec, WavWriter};

    fn make(dir: &Path, name: &str, spec: WavSpec, amp: f64) -> PathBuf {
        let p = dir.join(name);
        let mut w = WavWriter::create(&p, spec).unwrap();
        let frames = 48_000 / 4;
        for i in 0..frames {
            for ch in 0..spec.channels {
                let t = i as f64 / 48_000.0;
                let x = (t * 440.0 * (1.0 + ch as f64) * std::f64::consts::TAU).sin() * amp;
                match spec.sample_format {
                    SampleFormat::Float => w.write_sample(x as f32).unwrap(),
                    SampleFormat::Int => {
                        let fs = 2f64.powi(spec.bits_per_sample as i32 - 1);
                        w.write_sample((x * (fs - 1.0)).round() as i32).unwrap()
                    }
                }
            }
        }
        w.finalize().unwrap();
        p
    }

    fn check(spec: WavSpec, amp: f64, target: f64, tag: &str) {
        let dir = std::env::temp_dir().join(format!("wavnorm-test-{tag}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = make(&dir, "a.wav", spec, amp);
        let o = normalize(&src, target, &AtomicBool::new(false), &mut |_| {}).unwrap();
        let tol = if spec.bits_per_sample == 8 { 0.15 } else { 0.01 };
        assert!((o.peak_after_db - target).abs() < tol, "{tag}: after {} target {}", o.peak_after_db, target);
        // re-measure the written file independently
        let out = dest_path(&src);
        assert!(out.ends_with("normalized/a-N.wav"));
        let o2 = normalize(&out, target, &AtomicBool::new(false), &mut |_| {}).unwrap();
        assert!((o2.peak_before_db - target).abs() < tol, "{tag}: remeasured {}", o2.peak_before_db);
        let r = WavReader::open(&out).unwrap();
        assert_eq!(r.spec(), spec);
        assert!(!dir.join("normalized").join(".a-N.wav.tmp").exists());
    }

    #[test]
    fn all_formats() {
        let s = |ch, bits, f| WavSpec { channels: ch, sample_rate: 48_000, bits_per_sample: bits, sample_format: f };
        check(s(1, 16, SampleFormat::Int), 0.95, -10.0, "16-loud");
        check(s(1, 16, SampleFormat::Int), 0.02, -10.0, "16-quiet");
        check(s(2, 16, SampleFormat::Int), 0.5, -3.5, "16-stereo");
        check(s(2, 24, SampleFormat::Int), 0.9, -20.0, "24-stereo");
        check(s(1, 24, SampleFormat::Int), 0.01, -1.0, "24-quiet");
        check(s(1, 32, SampleFormat::Int), 0.7, -10.0, "32int");
        check(s(2, 32, SampleFormat::Float), 0.9, -10.0, "f32");
        check(s(1, 32, SampleFormat::Float), 0.001, -12.25, "f32-quiet");
        check(s(1, 8, SampleFormat::Int), 0.9, -10.0, "8bit");
    }

    #[test]
    fn silent_is_skipped_and_stop_cleans_up() {
        let dir = std::env::temp_dir().join("wavnorm-test-silent");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let spec = WavSpec { channels: 1, sample_rate: 48_000, bits_per_sample: 16, sample_format: SampleFormat::Int };
        let src = make(&dir, "s.wav", spec, 0.0);
        assert!(matches!(normalize(&src, -10.0, &AtomicBool::new(false), &mut |_| {}), Err(EngineError::Skipped(_))));
        let spec2 = WavSpec { channels: 1, sample_rate: 48_000, bits_per_sample: 16, sample_format: SampleFormat::Int };
        // long file so the stop flag is checked
        let p = dir.join("long.wav");
        let mut w = WavWriter::create(&p, spec2).unwrap();
        for i in 0..300_000 { w.write_sample(((i % 100) as i32) * 100).unwrap(); }
        w.finalize().unwrap();
        let r = normalize(&p, -10.0, &AtomicBool::new(true), &mut |_| {});
        assert!(matches!(r, Err(EngineError::Stopped)));
        assert!(!dest_path(&p).exists());
    }
}
