use std::fs::File;
use std::path::Path;
use symphonia::core::audio::{AudioBufferRef, SampleBuffer, SignalSpec};
use symphonia::core::codecs::{Decoder, DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::{Time, TimeBase};

pub struct AudioDecoder {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    time_base: Option<TimeBase>,
    sample_rate: u32,
    source_channels: usize,
    bits_per_sample: u8,
    duration: f32,
    current_time: f32,
    sample_buf: Option<SampleBuffer<f32>>,
    current_spec: Option<SignalSpec>,
    stereo_cache: Vec<f32>,
    cache_read_idx: usize,
}

impl AudioDecoder {
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let path_ref = path.as_ref();
        let file = File::open(path_ref)?;
        // High-throughput 256 KB buffered I/O: prevents fine-grained disk syscall overhead during high-res FLAC playback
        let mss_opts = MediaSourceStreamOptions {
            buffer_len: 256 * 1024,
        };
        let mss = MediaSourceStream::new(Box::new(file), mss_opts);

        let mut hint = Hint::new();
        if let Some(ext) = path_ref.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }

        let probed = symphonia::default::get_probe().format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )?;

        let format = probed.format;

        let track = format
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            .ok_or_else(|| "Tidak ditemukan audio track yang valid dalam file")?;

        let track_id = track.id;
        let time_base = track.codec_params.time_base;
        let sample_rate = track.codec_params.sample_rate.unwrap_or(44100);
        let source_channels = track.codec_params.channels.map(|c| c.count()).unwrap_or(2);
        // Lossless formats report their native integer bit depth (16, 24, 32).
        // Lossy formats (MP3, AAC, Vorbis, Opus) have no fixed integer bit depth and decode into 32-bit float, so 0 represents lossy/float.
        let bits_per_sample = track.codec_params.bits_per_sample.unwrap_or(0) as u8;

        let duration = if let (Some(n_frames), Some(tb)) = (track.codec_params.n_frames, time_base) {
            let time = tb.calc_time(n_frames);
            time.seconds as f32 + (time.frac as f32)
        } else {
            0.0
        };

        let decoder = symphonia::default::get_codecs().make(
            &track.codec_params,
            &DecoderOptions::default(),
        )?;

        Ok(Self {
            format,
            decoder,
            track_id,
            time_base,
            sample_rate,
            source_channels,
            bits_per_sample,
            duration,
            current_time: 0.0,
            sample_buf: None,
            current_spec: None,
            stereo_cache: Vec::with_capacity(8192),
            cache_read_idx: 0,
        })
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn bits_per_sample(&self) -> u8 {
        self.bits_per_sample
    }

    pub fn duration(&self) -> f32 {
        self.duration
    }

    pub fn current_time(&self) -> f32 {
        self.current_time
    }

    pub fn source_channels(&self) -> usize {
        self.source_channels
    }

    pub fn seek(&mut self, time_secs: f32) -> Result<f32, Box<dyn std::error::Error + Send + Sync>> {
        let seek_to = SeekTo::Time {
            time: Time::from(time_secs.max(0.0) as f64),
            track_id: Some(self.track_id),
        };
        let seek_to_coarse = SeekTo::Time {
            time: Time::from(time_secs.max(0.0) as f64),
            track_id: Some(self.track_id),
        };

        // Attempt sample-accurate seek first; fallback to coarse seek if accurate not supported by container
        let seeked = self.format.seek(SeekMode::Accurate, seek_to)
            .or_else(|_| self.format.seek(SeekMode::Coarse, seek_to_coarse))?;
        self.decoder.reset();
        self.stereo_cache.clear();
        self.cache_read_idx = 0;

        let actual_time = if let Some(tb) = self.time_base {
            let t = tb.calc_time(seeked.actual_ts);
            t.seconds as f32 + (t.frac as f32)
        } else {
            time_secs.max(0.0)
        };
        self.current_time = actual_time;
        Ok(actual_time)
    }

    // Decode packets until stereo_cache has data or EOF is hit
    fn fill_cache(&mut self) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        // Clear consumed samples
        if self.cache_read_idx > 0 {
            self.stereo_cache.drain(0..self.cache_read_idx);
            self.cache_read_idx = 0;
        }

        while self.stereo_cache.is_empty() {
            let packet = match self.format.next_packet() {
                Ok(packet) => packet,
                Err(SymphoniaError::IoError(ref err)) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                    return Ok(false); // EOF
                }
                Err(SymphoniaError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(err) => return Err(Box::new(err)),
            };

            if packet.track_id() != self.track_id {
                continue;
            }

            match self.decoder.decode(&packet) {
                Ok(audio_buf_ref) => {
                    Self::append_audio_buffer(
                        &mut self.sample_buf,
                        &mut self.current_spec,
                        &mut self.stereo_cache,
                        audio_buf_ref,
                    );
                }
                Err(SymphoniaError::DecodeError(_)) => {
                    // Skip corrupt / unparseable packet and continue
                    continue;
                }
                Err(SymphoniaError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(err) => return Err(Box::new(err)),
            }
        }

        Ok(!self.stereo_cache.is_empty())
    }

    fn append_audio_buffer(
        sample_buf: &mut Option<SampleBuffer<f32>>,
        current_spec: &mut Option<SignalSpec>,
        stereo_cache: &mut Vec<f32>,
        audio_buf_ref: AudioBufferRef,
    ) {
        let spec = *audio_buf_ref.spec();
        let duration = audio_buf_ref.capacity() as u64;

        let needs_new_buf = match sample_buf {
            Some(b) => current_spec.as_ref() != Some(&spec) || b.capacity() < duration as usize,
            None => true,
        };

        if needs_new_buf {
            *sample_buf = Some(SampleBuffer::<f32>::new(duration, spec));
            *current_spec = Some(spec);
        }

        let buf = sample_buf.as_mut().unwrap();
        buf.copy_interleaved_ref(audio_buf_ref);
        let raw_samples = buf.samples();

        let channels = spec.channels.count();
        if channels == 1 {
            // Mono to Stereo: Duplicate L to R
            for &s in raw_samples {
                stereo_cache.push(s);
                stereo_cache.push(s);
            }
        } else if channels == 2 {
            // Direct Stereo
            stereo_cache.extend_from_slice(raw_samples);
        } else if channels > 2 {
            // High-quality ITU-R BS.775 downmix for multichannel audio (5.1, 7.1, quad, etc.)
            // Preserves center channel (dialog/vocals), LFE, and surround channels instead of dropping them
            let inv_sqrt2: f32 = 0.70710678;
            match channels {
                3 => {
                    // FL, FR, FC
                    let norm = 1.0 / (1.0 + inv_sqrt2);
                    for frame in raw_samples.chunks_exact(3) {
                        let c = frame[2] * inv_sqrt2;
                        stereo_cache.push((frame[0] + c) * norm);
                        stereo_cache.push((frame[1] + c) * norm);
                    }
                }
                4 => {
                    // Quad: FL, FR, BL, BR
                    let norm = 1.0 / (1.0 + inv_sqrt2);
                    for frame in raw_samples.chunks_exact(4) {
                        stereo_cache.push((frame[0] + frame[2] * inv_sqrt2) * norm);
                        stereo_cache.push((frame[1] + frame[3] * inv_sqrt2) * norm);
                    }
                }
                6 => {
                    // Standard 5.1: FL, FR, FC, LFE, BL, BR
                    let norm = 1.0 / (1.0 + inv_sqrt2 + inv_sqrt2 + 0.5);
                    for frame in raw_samples.chunks_exact(6) {
                        let fl = frame[0];
                        let fr = frame[1];
                        let fc = frame[2] * inv_sqrt2;
                        let lfe = frame[3] * 0.5;
                        let bl = frame[4] * inv_sqrt2;
                        let br = frame[5] * inv_sqrt2;
                        stereo_cache.push((fl + fc + bl + lfe) * norm);
                        stereo_cache.push((fr + fc + br + lfe) * norm);
                    }
                }
                8 => {
                    // Standard 7.1: FL, FR, FC, LFE, BL, BR, SL, SR
                    let norm = 1.0 / (1.0 + inv_sqrt2 * 3.0 + 0.5);
                    for frame in raw_samples.chunks_exact(8) {
                        let fl = frame[0];
                        let fr = frame[1];
                        let fc = frame[2] * inv_sqrt2;
                        let lfe = frame[3] * 0.5;
                        let bl = frame[4] * inv_sqrt2;
                        let br = frame[5] * inv_sqrt2;
                        let sl = frame[6] * inv_sqrt2;
                        let sr = frame[7] * inv_sqrt2;
                        stereo_cache.push((fl + fc + bl + sl + lfe) * norm);
                        stereo_cache.push((fr + fc + br + sr + lfe) * norm);
                    }
                }
                _ => {
                    let norm = 1.0 / (channels as f32).sqrt();
                    for frame in raw_samples.chunks_exact(channels) {
                        let mut l = frame[0];
                        let mut r = frame[1];
                        for (i, &s) in frame.iter().enumerate().skip(2) {
                            if i % 2 == 0 {
                                l += s * inv_sqrt2;
                            } else {
                                r += s * inv_sqrt2;
                            }
                        }
                        stereo_cache.push(l * norm);
                        stereo_cache.push(r * norm);
                    }
                }
            }
        }
    }

    // Read up to dest.len() interleaved stereo f32 samples (L, R, L, R...).
    // Returns Ok(copied_samples) or Err on demuxer/decoding failure. Ok(0) indicates clean EOF.
    pub fn read_stereo_samples(&mut self, dest: &mut [f32]) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
        let mut total_written = 0;
        let needed = dest.len();

        while total_written < needed {
            let available = self.stereo_cache.len() - self.cache_read_idx;

            if available == 0 {
                match self.fill_cache() {
                    Ok(true) => continue,
                    Ok(false) => break, // EOF reached cleanly
                    Err(err) => {
                        if total_written > 0 {
                            break;
                        }
                        return Err(err);
                    }
                }
            }

            let to_copy = (needed - total_written).min(self.stereo_cache.len() - self.cache_read_idx);
            let end_idx = self.cache_read_idx + to_copy;

            dest[total_written..total_written + to_copy]
                .copy_from_slice(&self.stereo_cache[self.cache_read_idx..end_idx]);

            self.cache_read_idx = end_idx;
            total_written += to_copy;
        }

        // Advance position based on stereo frames read (1 frame = 2 samples)
        if self.sample_rate > 0 {
            let frames_read = (total_written / 2) as f32;
            self.current_time += frames_read / (self.sample_rate as f32);
        }

        Ok(total_written)
    }
}

/// Result of a real-file audio scan: true linear peak plus 3-band + overall waveform envelopes.
#[derive(Clone, Debug, Default)]
pub struct MultibandWaveformScan {
    pub peak: f32,
    pub overall: Vec<f32>,
    pub bass: Vec<f32>,
    pub mid: Vec<f32>,
    pub treble: Vec<f32>,
    pub is_final: bool,
}

/// Fast background scanner to determine true linear audio peak of an audio file.
/// Decodes frames in streaming chunks without memory allocations for playback cache.
pub fn scan_audio_peak_fast<P: AsRef<Path>>(path: P) -> Result<f32, Box<dyn std::error::Error + Send + Sync>> {
    let scan = scan_audio_multiband_waveform(path, 0)?;
    Ok(scan.peak)
}

/// Fast background scanner that extracts both the true peak and the real audio waveform envelope.
pub fn scan_audio_peak_and_waveform<P: AsRef<Path>>(
    path: P,
    waveform_bins: usize,
) -> Result<(f32, Vec<f32>), Box<dyn std::error::Error + Send + Sync>> {
    let scan = scan_audio_multiband_waveform(path, waveform_bins)?;
    Ok((scan.peak, scan.overall))
}

/// Fast background scanner that decodes the real audio file and extracts true peak
/// plus 3-band (Bass <250Hz, Mid 250Hz-4kHz, Treble >4kHz) and overall waveform envelopes.
pub fn scan_audio_multiband_waveform<P: AsRef<Path>>(
    path: P,
    waveform_bins: usize,
) -> Result<MultibandWaveformScan, Box<dyn std::error::Error + Send + Sync>> {
    scan_audio_multiband_waveform_progressive(path, waveform_bins, |_| {})
}

/// Fast clustered & progressive 3-band waveform scanner.
/// Samples evenly spaced clusters across the track (skipping intermediate packet decodes)
/// and emits partial updates per-part so the UI renders progressively without waiting for EOF.
pub fn scan_audio_multiband_waveform_progressive<P: AsRef<Path>, F: FnMut(MultibandWaveformScan)>(
    path: P,
    waveform_bins: usize,
    mut on_progress: F,
) -> Result<MultibandWaveformScan, Box<dyn std::error::Error + Send + Sync>> {
    let path_ref = path.as_ref();
    let file = File::open(path_ref)?;
    let mss_opts = MediaSourceStreamOptions {
        buffer_len: 256 * 1024,
    };
    let mss = MediaSourceStream::new(Box::new(file), mss_opts);
    let mut hint = Hint::new();
    if let Some(ext) = path_ref.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let probed = symphonia::default::get_probe().format(
        &hint,
        mss,
        &FormatOptions::default(),
        &MetadataOptions::default(),
    )?;
    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| "No valid audio track found")?;
    let track_id = track.id;
    let default_sr = track.codec_params.sample_rate.unwrap_or(44100) as f32;
    let total_frames = track.codec_params.n_frames;
    let mut decoder = symphonia::default::get_codecs().make(
        &track.codec_params,
        &DecoderOptions::default(),
    )?;

    let mut max_peak: f32 = 0.0;
    let mut sample_buf: Option<SampleBuffer<f32>> = None;

    // 2-pole cascaded RC crossover state for Bass (<250Hz), Mid (250Hz-4kHz), Treble (>4kHz)
    let mut lp1 = 0.0f32;
    let mut lp2 = 0.0f32;
    let mut mp1 = 0.0f32;
    let mut mp2 = 0.0f32;

    // Clustered fast path when waveform_bins > 0 and total_frames is known:
    // Group 512 bins into 256 clusters (2 bins per cluster) and decode 1 packet per cluster.
    let cluster_size: usize = 2;
    let num_clusters = if waveform_bins > 0 {
        (waveform_bins + cluster_size - 1) / cluster_size
    } else {
        0
    };
    let mut bin_ov = vec![0.0f32; waveform_bins];
    let mut bin_bass = vec![0.0f32; waveform_bins];
    let mut bin_mid = vec![0.0f32; waveform_bins];
    let mut bin_treble = vec![0.0f32; waveform_bins];
    let mut cluster_ov = vec![0.0f32; num_clusters];
    let mut cluster_bass = vec![0.0f32; num_clusters];
    let mut cluster_mid = vec![0.0f32; num_clusters];
    let mut cluster_treble = vec![0.0f32; num_clusters];
    let mut cluster_done = vec![false; num_clusters];
    let mut clusters_filled = 0usize;

    // Fallback sequential packet list when total_frames is unknown
    let mut pkt_overall: Vec<f32> = Vec::new();
    let mut pkt_bass: Vec<f32> = Vec::new();
    let mut pkt_mid: Vec<f32> = Vec::new();
    let mut pkt_treble: Vec<f32> = Vec::new();
    let mut pkt_counter: usize = 0;

    while let Ok(packet) = format.next_packet() {
        if packet.track_id() != track_id {
            continue;
        }
        pkt_counter += 1;

        // Determine if we can skip decoding this packet in clustered mode
        let target_cluster = if waveform_bins > 0 {
            if let Some(n_frames) = total_frames.filter(|&n| n > 0) {
                let c = ((packet.ts() as u128 * num_clusters as u128) / n_frames as u128)
                    .min((num_clusters.saturating_sub(1)) as u128) as usize;
                if cluster_done[c] {
                    continue;
                }
                Some(c)
            } else {
                // Unknown total_frames: sample every 4th packet
                if pkt_counter % 4 != 1 {
                    continue;
                }
                None
            }
        } else {
            None
        };

        match decoder.decode(&packet) {
            Ok(audio_buf_ref) => {
                let spec = *audio_buf_ref.spec();
                let channels = spec.channels.count().max(1);
                let sr = (spec.rate as f32).max(default_sr).max(8000.0);
                let a_low = 1.0 - (-2.0 * std::f32::consts::PI * 250.0 / sr).exp();
                let a_mid = 1.0 - (-2.0 * std::f32::consts::PI * 4000.0 / sr).exp();

                let duration = audio_buf_ref.capacity() as u64;
                let needs_new_buf = match sample_buf {
                    Some(ref b) => b.capacity() < duration as usize,
                    None => true,
                };
                if needs_new_buf {
                    sample_buf = Some(SampleBuffer::<f32>::new(duration, spec));
                }
                if let Some(ref mut buf) = sample_buf {
                    buf.copy_interleaved_ref(audio_buf_ref);
                    let samples = buf.samples();
                    let mut p_ov: f32 = 0.0;
                    let mut sum_sq_bass: f32 = 0.0;
                    let mut sum_sq_mid: f32 = 0.0;
                    let mut sum_sq_treble: f32 = 0.0;
                    let mut frame_count: usize = 0;

                    for frame in samples.chunks_exact(channels) {
                        let mut mono = 0.0f32;
                        for &s in frame {
                            let a = s.abs();
                            if a > max_peak {
                                max_peak = a;
                            }
                            if a > p_ov {
                                p_ov = a;
                            }
                            mono += s;
                        }
                        if waveform_bins > 0 {
                            mono /= channels as f32;
                            lp1 += a_low * (mono - lp1);
                            lp2 += a_low * (lp1 - lp2);
                            mp1 += a_mid * (mono - mp1);
                            mp2 += a_mid * (mp1 - mp2);

                            let b = lp2;
                            let m = mp2 - lp2;
                            let tr = mono - mp2;
                            sum_sq_bass += b * b;
                            sum_sq_mid += m * m;
                            sum_sq_treble += tr * tr;
                            frame_count += 1;
                        }
                    }

                    let inv_n = if frame_count > 0 { 1.0 / frame_count as f32 } else { 0.0 };
                    let rms_bass = (sum_sq_bass * inv_n).sqrt() * 1.45;
                    let rms_mid = (sum_sq_mid * inv_n).sqrt() * 1.65;
                    let rms_treble = (sum_sq_treble * inv_n).sqrt() * 2.20;

                    if let Some(c) = target_cluster {
                        cluster_done[c] = true;
                        clusters_filled += 1;
                        let ov_val = p_ov.clamp(0.02, 1.0);
                        let b_val = rms_bass.clamp(0.02, 1.0);
                        let m_val = rms_mid.clamp(0.02, 1.0);
                        let tr_val = rms_treble.clamp(0.02, 1.0);
                        cluster_ov[c] = ov_val;
                        cluster_bass[c] = b_val;
                        cluster_mid[c] = m_val;
                        cluster_treble[c] = tr_val;

                        let start_bin = c * cluster_size;
                        let end_bin = (start_bin + cluster_size).min(waveform_bins);
                        for bin in start_bin..end_bin {
                            bin_ov[bin] = ov_val;
                            bin_bass[bin] = b_val;
                            bin_mid[bin] = m_val;
                            bin_treble[bin] = tr_val;
                        }

                        // Emit progressive per-part update every 16 clusters (~6% of song)
                        if clusters_filled % 16 == 0 {
                            on_progress(MultibandWaveformScan {
                                peak: max_peak,
                                overall: bin_ov.clone(),
                                bass: bin_bass.clone(),
                                mid: bin_mid.clone(),
                                treble: bin_treble.clone(),
                                is_final: false,
                            });
                        }
                    } else if waveform_bins > 0 {
                        pkt_overall.push(p_ov);
                        pkt_bass.push(rms_bass);
                        pkt_mid.push(rms_mid);
                        pkt_treble.push(rms_treble);
                    }
                }
            }
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(SymphoniaError::IoError(_)) => break,
            Err(_) => break,
        }
    }

    if waveform_bins > 0 && clusters_filled > 0 {
        // Fill any untouched gap clusters from nearest valid neighbor, then linearly interpolate bins
        for c in 0..num_clusters {
            if !cluster_done[c] {
                let prev = if c > 0 { c - 1 } else { 0 };
                cluster_ov[c] = cluster_ov[prev].max(0.02);
                cluster_bass[c] = cluster_bass[prev].max(0.02);
                cluster_mid[c] = cluster_mid[prev].max(0.02);
                cluster_treble[c] = cluster_treble[prev].max(0.02);
            }
        }
        // Normalize across the track's own dynamic range so both quiet/dynamic 90s tracks
        // and loud modern masters fill the waveform display proportionally without clipping
        let mut band_peak = 0.08f32;
        for c in 0..num_clusters {
            band_peak = band_peak
                .max(cluster_bass[c])
                .max(cluster_mid[c])
                .max(cluster_treble[c]);
        }
        let norm_scale = 0.90 / band_peak;

        for bin in 0..waveform_bins {
            let c0 = (bin / cluster_size).min(num_clusters - 1);
            let c1 = (c0 + 1).min(num_clusters - 1);
            let t = (bin % cluster_size) as f32 / cluster_size as f32;
            let raw_ov = cluster_ov[c0] * (1.0 - t) + cluster_ov[c1] * t;
            let raw_b = cluster_bass[c0] * (1.0 - t) + cluster_bass[c1] * t;
            let raw_m = cluster_mid[c0] * (1.0 - t) + cluster_mid[c1] * t;
            let raw_tr = cluster_treble[c0] * (1.0 - t) + cluster_treble[c1] * t;

            bin_ov[bin] = (raw_ov * norm_scale).clamp(0.02, 0.96).powf(0.78);
            bin_bass[bin] = (raw_b * norm_scale).clamp(0.02, 0.96).powf(0.78);
            bin_mid[bin] = (raw_m * norm_scale).clamp(0.02, 0.96).powf(0.78);
            bin_treble[bin] = (raw_tr * norm_scale).clamp(0.02, 0.96).powf(0.78);
        }
        return Ok(MultibandWaveformScan {
            peak: max_peak,
            overall: bin_ov,
            bass: bin_bass,
            mid: bin_mid,
            treble: bin_treble,
            is_final: true,
        });
    }

    let downsample = |src: &[f32], gain: f32| -> Vec<f32> {
        let mut out = Vec::with_capacity(waveform_bins);
        if waveform_bins > 0 && !src.is_empty() {
            let total_pkts = src.len();
            for bin in 0..waveform_bins {
                let start = bin * total_pkts / waveform_bins;
                let end = ((bin + 1) * total_pkts / waveform_bins).max(start + 1).min(total_pkts);
                let mut bin_max: f32 = 0.0;
                for &p in &src[start..end] {
                    if p > bin_max {
                        bin_max = p;
                    }
                }
                out.push((bin_max * gain).clamp(0.02, 1.0));
            }
        }
        out
    };

    let ov_raw = downsample(&pkt_overall, 1.0);
    let b_raw = downsample(&pkt_bass, 1.0);
    let m_raw = downsample(&pkt_mid, 1.0);
    let tr_raw = downsample(&pkt_treble, 1.0);

    let mut band_peak = 0.08f32;
    for &v in b_raw.iter().chain(m_raw.iter()).chain(tr_raw.iter()) {
        if v > band_peak {
            band_peak = v;
        }
    }
    let norm_scale = 0.90 / band_peak;
    let normalize_vec = |v: Vec<f32>| -> Vec<f32> {
        v.into_iter().map(|x| (x * norm_scale).clamp(0.02, 0.96).powf(0.78)).collect()
    };

    Ok(MultibandWaveformScan {
        peak: max_peak,
        overall: normalize_vec(ov_raw),
        bass: normalize_vec(b_raw),
        mid: normalize_vec(m_raw),
        treble: normalize_vec(tr_raw),
        is_final: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use symphonia::core::conv::IntoSample;

    #[test]
    fn test_decoder_non_existent_file() {
        let res = AudioDecoder::open("non_existent_song.flac");
        assert!(res.is_err());
    }

    #[test]
    fn test_symphonia_scale() {
        let s_min_16: f32 = (-32768i16).into_sample();
        let s_max_16: f32 = (32767i16).into_sample();
        let s_one_16: f32 = (1i16).into_sample();

        let s_min_32: f32 = (-2147483648i32).into_sample();
        let s_max_32: f32 = (2147483647i32).into_sample();
        let s_one_32: f32 = (1i32).into_sample();

        println!("16-bit: min={}, max={}, one={}", s_min_16, s_max_16, s_one_16);
        println!("32-bit: min={}, max={}, one={}", s_min_32, s_max_32, s_one_32);

        // Verify exact inversion with 32768.0
        assert_eq!((s_min_16 * 32768.0).round() as i16, -32768);
        assert_eq!((s_max_16 * 32768.0).round() as i16, 32767);
        assert_eq!((s_one_16 * 32768.0).round() as i16, 1);
        assert_eq!((IntoSample::<f32>::into_sample(0i16) * 32768.0).round() as i16, 0);

        // Check if all 16-bit values map back 100% losslessly!
        for val in -32768i16..=32767i16 {
            let f: f32 = val.into_sample();
            let recovered = (f as f64 * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
            assert_eq!(val, recovered, "Failed for val {}", val);
        }
    }

    #[test]
    fn test_decoder_reference_file_bit_perfect_integration() {
        use std::io::Write;

        let temp_dir = std::env::temp_dir();
        let wav_path = temp_dir.join("lunula_test_reference.wav");

        // Synthesize valid 16-bit stereo PCM audio with known test values
        let raw_pcm: Vec<i16> = vec![
            0, 0,
            1, -1,
            32767, -32768,
            16384, -16384,
            1234, -5678,
            9999, -9999,
            -32768, 32767,
            100, -100,
        ];

        let num_samples = raw_pcm.len() as u32;
        let data_len = num_samples * 2;
        let byte_rate = 44100u32 * 2 * 2;
        let block_align = 2u16 * 2;
        let riff_len = 36 + data_len;

        {
            let mut f = std::fs::File::create(&wav_path).unwrap();
            f.write_all(b"RIFF").unwrap();
            f.write_all(&riff_len.to_le_bytes()).unwrap();
            f.write_all(b"WAVE").unwrap();

            f.write_all(b"fmt ").unwrap();
            f.write_all(&16u32.to_le_bytes()).unwrap();
            f.write_all(&1u16.to_le_bytes()).unwrap(); // PCM
            f.write_all(&2u16.to_le_bytes()).unwrap(); // 2 channels (Stereo)
            f.write_all(&44100u32.to_le_bytes()).unwrap(); // 44.1 kHz
            f.write_all(&byte_rate.to_le_bytes()).unwrap();
            f.write_all(&block_align.to_le_bytes()).unwrap();
            f.write_all(&16u16.to_le_bytes()).unwrap(); // 16-bit

            f.write_all(b"data").unwrap();
            f.write_all(&data_len.to_le_bytes()).unwrap();
            for &sample in &raw_pcm {
                f.write_all(&sample.to_le_bytes()).unwrap();
            }
        }

        // Open with LunulaPlayer AudioDecoder
        let mut decoder = AudioDecoder::open(&wav_path).expect("Failed to open reference WAV file");
        assert_eq!(decoder.sample_rate(), 44100);
        assert_eq!(decoder.bits_per_sample(), 16);

        let mut read_buf = vec![0.0f32; raw_pcm.len()];
        let n_read = decoder.read_stereo_samples(&mut read_buf).expect("Failed to read stereo samples");
        assert_eq!(n_read, raw_pcm.len(), "Must read all generated stereo samples");

        // Pass through Bit-Perfect pipeline (passthrough: no EQ, no volume scaling)
        let mut recovered_pcm = Vec::with_capacity(n_read);
        for &sample_f32 in &read_buf {
            let sample_i16 = (sample_f32 as f64 * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
            recovered_pcm.push(sample_i16);
        }

        // Bit-for-bit comparison against original PCM integers
        for (i, (&orig, &rec)) in raw_pcm.iter().zip(recovered_pcm.iter()).enumerate() {
            assert_eq!(
                orig, rec,
                "Sample mismatch at index {}: original {}, recovered {}",
                i, orig, rec
            );
        }

        let _ = std::fs::remove_file(wav_path);
    }
}

