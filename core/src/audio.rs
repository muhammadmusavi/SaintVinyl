use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

pub const NUM_BANDS: usize = 64;

#[derive(Clone, Copy)]
pub struct AudioSnapshot {
    pub bands: [f32; NUM_BANDS],
    pub bass: f32,
    pub active: bool,
}

impl Default for AudioSnapshot {
    fn default() -> Self {
        Self {
            bands: [0.0; NUM_BANDS],
            bass: 0.0,
            active: false,
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use crate::tools::tool_command;
    use rustfft::{num_complex::Complex, FftPlanner};
    use std::f32::consts::PI;
    use std::io::Read;
    use std::process::{Child, Stdio};

    const SAMPLE_RATE: f32 = 22050.0;
    const FFT_SIZE: usize = 1024;
    const HOP_SAMPLES: usize = 512;

    pub struct Inner {
        stop: Arc<AtomicBool>,
        pub child: Arc<Mutex<Option<Child>>>,
    }

    impl Inner {
        pub fn start(state: Arc<Mutex<AudioSnapshot>>, stop: Arc<AtomicBool>) -> Self {
            let child_slot: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
            let st_c = Arc::clone(&state);
            let stop_c = Arc::clone(&stop);
            let ch_c = Arc::clone(&child_slot);

            thread::spawn(move || {
                let child = spawn_capture();
                let Some(mut proc_child) = child else {
                    return;
                };
                let Some(mut stdout) = proc_child.stdout.take() else {
                    let _ = proc_child.kill();
                    let _ = proc_child.wait();
                    return;
                };
                let is_pw = proc_child_is_pw(&mut stdout);
                if let Ok(mut slot) = ch_c.lock() {
                    *slot = Some(proc_child);
                }
                if let Ok(mut st) = st_c.lock() {
                    st.active = true;
                }
                let _ = is_pw;

                run_fft_loop(&mut stdout, &st_c, &stop_c);

                if let Ok(mut st) = st_c.lock() {
                    st.active = false;
                    st.bass = 0.0;
                    st.bands = [0.0; NUM_BANDS];
                }
                if let Ok(mut slot) = ch_c.lock() {
                    if let Some(mut c) = slot.take() {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                }
            });

            Self {
                stop,
                child: child_slot,
            }
        }

        pub fn shutdown(&self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Ok(mut slot) = self.child.lock() {
                if let Some(mut c) = slot.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
        }
    }

    fn spawn_capture() -> Option<Child> {
        // 1. Native PipeWire sink monitor capture (Arch default)
        let pw = tool_command("pw-record")
            .args([
                "-P",
                "{ stream.capture.sink=true }",
                "--rate=22050",
                "--channels=1",
                "--format=s16",
                "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        if let Ok(c) = pw {
            return Some(c);
        }

        // 2. PulseAudio / pipewire-pulse fallback
        tool_command("parec")
            .args([
                "--device=@DEFAULT_MONITOR@",
                "--raw",
                "--format=s16le",
                "--rate=22050",
                "--channels=1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()
    }

    /// If pw-record emits a 44-byte WAV header ("RIFF"), consume it cleanly.
    fn proc_child_is_pw(stdout: &mut impl Read) -> bool {
        let mut hdr = [0u8; 4];
        if stdout.read_exact(&mut hdr).is_ok() && &hdr == b"RIFF" {
            let mut rest = [0u8; 40];
            let _ = stdout.read_exact(&mut rest);
            return true;
        }
        false
    }

    fn run_fft_loop(
        stdout: &mut impl Read,
        state: &Arc<Mutex<AudioSnapshot>>,
        stop: &Arc<AtomicBool>,
    ) {
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(FFT_SIZE);

        let hann: Vec<f32> = (0..FFT_SIZE)
            .map(|i| 0.5 * (1.0 - (2.0 * PI * i as f32 / (FFT_SIZE - 1) as f32).cos()))
            .collect();

        let bin_hz = SAMPLE_RATE / FFT_SIZE as f32;
        let f_min = 35.0f32;
        let f_max = 9500.0f32;
        let mut ranges = [(1usize, 2usize); NUM_BANDS];
        for (i, slot) in ranges.iter_mut().enumerate() {
            let t0 = i as f32 / NUM_BANDS as f32;
            let t1 = (i + 1) as f32 / NUM_BANDS as f32;
            let b0 = ((f_min * (f_max / f_min).powf(t0)) / bin_hz)
                .floor()
                .max(1.0) as usize;
            let b1 = (((f_min * (f_max / f_min).powf(t1)) / bin_hz).ceil() as usize)
                .max(b0 + 1)
                .min(FFT_SIZE / 2);
            *slot = (b0.min(FFT_SIZE / 2 - 1), b1);
        }

        let mut ring = [0.0f32; FFT_SIZE];
        let mut fft_buf = vec![Complex::new(0.0f32, 0.0f32); FFT_SIZE];
        let mut raw_bytes = vec![0u8; HOP_SAMPLES * 2];
        let mut peak_ref = 6.0f32;
        let mut bass_ref = 8.0f32;

        while !stop.load(Ordering::Relaxed) {
            if stdout.read_exact(&mut raw_bytes).is_err() {
                break;
            }
            ring.copy_within(HOP_SAMPLES.., 0);
            let mut energy_sq = 0.0f32;
            for i in 0..HOP_SAMPLES {
                let s =
                    i16::from_le_bytes([raw_bytes[i * 2], raw_bytes[i * 2 + 1]]) as f32 / 32768.0;
                ring[FFT_SIZE - HOP_SAMPLES + i] = s;
                energy_sq += s * s;
            }
            let rms = (energy_sq / HOP_SAMPLES as f32).sqrt();

            if rms < 0.0012 {
                if let Ok(mut st) = state.lock() {
                    for b in &mut st.bands {
                        *b *= 0.80;
                    }
                    st.bass *= 0.86;
                }
                continue;
            }

            for i in 0..FFT_SIZE {
                fft_buf[i] = Complex::new(ring[i] * hann[i], 0.0);
            }
            fft.process(&mut fft_buf);

            let mut bands_raw = [0.0f32; NUM_BANDS];
            let mut frame_max = 0.0f32;
            for (i, &(b0, b1)) in ranges.iter().enumerate() {
                let mut sum = 0.0f32;
                let cnt = (b1 - b0).max(1) as f32;
                for bin in &fft_buf[b0..b1] {
                    sum += bin.norm();
                }
                let tilt = 1.0 + (i as f32 / NUM_BANDS as f32) * 2.2;
                let val = (sum / cnt) * tilt;
                bands_raw[i] = val;
                if val > frame_max {
                    frame_max = val;
                }
            }

            peak_ref = (peak_ref * 0.985).max(frame_max).max(3.5);
            let mut bands_norm = [0.0f32; NUM_BANDS];
            for i in 0..NUM_BANDS {
                bands_norm[i] = (bands_raw[i] / peak_ref).clamp(0.0, 1.0).powf(0.85);
            }

            let mut bass_sum = 0.0f32;
            for bin in &fft_buf[2..7] {
                bass_sum += bin.norm();
            }
            let bass_val = bass_sum / 5.0;
            bass_ref = (bass_ref * 0.990).max(bass_val).max(4.5);
            let bass_norm = (bass_val / bass_ref).clamp(0.0, 1.0);

            if let Ok(mut st) = state.lock() {
                st.bands = bands_norm;
                st.bass = bass_norm;
                st.active = true;
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use super::*;
    use std::time::{Duration, Instant};

    pub struct Inner {
        stop: Arc<AtomicBool>,
    }

    impl Inner {
        pub fn start(state: Arc<Mutex<AudioSnapshot>>, stop: Arc<AtomicBool>) -> Self {
            let stop_c = Arc::clone(&stop);
            thread::spawn(move || {
                let start = Instant::now();
                let mut phase = 0.0f32;
                let mut bands = [0.0f32; NUM_BANDS];
                let mut seed: u32 = 0x9E37_79B9;
                while !stop_c.load(Ordering::Relaxed) {
                    let t = start.elapsed().as_secs_f32();
                    phase += 0.05;
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let jitter = ((seed >> 8) as f32 / 16_777_216.0 - 0.5) * 0.08;
                    for (i, slot) in bands.iter_mut().enumerate() {
                        let x = i as f32 / NUM_BANDS as f32;
                        let env = (1.0 - x * 0.55).max(0.35);
                        let w1 = (t * 1.55 + x * 10.0 + phase * 0.2).sin() * 0.30;
                        let w2 = (t * 3.05 - x * 17.0).sin() * 0.16;
                        let w3 = (t * 0.72 + x * 4.5).cos() * 0.14;
                        let target = ((0.42 + w1 + w2 + w3 + jitter) * env).clamp(0.0, 1.0);
                        *slot += (target - *slot) * 0.22;
                    }
                    let bass = bands[..8].iter().sum::<f32>() / 8.0;
                    if let Ok(mut st) = state.lock() {
                        st.bands = bands;
                        st.bass = bass;
                        st.active = true;
                    }
                    thread::sleep(Duration::from_millis(33));
                }
                if let Ok(mut st) = state.lock() {
                    st.active = false;
                    st.bands = [0.0; NUM_BANDS];
                    st.bass = 0.0;
                }
            });
            Self { stop }
        }

        pub fn shutdown(&self) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }
}

pub struct AudioAnalyzer {
    state: Arc<Mutex<AudioSnapshot>>,
    inner: imp::Inner,
}

impl AudioAnalyzer {
    pub fn start() -> Self {
        let state = Arc::new(Mutex::new(AudioSnapshot::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let inner = imp::Inner::start(Arc::clone(&state), stop);
        Self { state, inner }
    }

    pub fn snapshot(&self) -> AudioSnapshot {
        *self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for AudioAnalyzer {
    fn drop(&mut self) {
        self.inner.shutdown();
    }
}
