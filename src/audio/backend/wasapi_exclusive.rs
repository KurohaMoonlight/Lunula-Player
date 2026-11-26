#[cfg(target_os = "windows")]
use wasapi::*;
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use crossbeam_channel::Sender;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, AvSetMmThreadPriority,
    GetCurrentThread, SetThreadPriority, SetWaitableTimer, WaitForMultipleObjects,
    WaitForSingleObject, AVRT_PRIORITY_CRITICAL, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
    THREAD_PRIORITY_TIME_CRITICAL, TIMER_ALL_ACCESS,
};

use super::OutputBackend;
use crate::audio::dsp::DspPipeline;
use crate::audio::dsp::biquad::soft_limit;
use crate::audio::types::DspCommand;
use crate::audio::visualizer::VisualizerRingBuffer;

const AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED_CODE: i32 = 0x88890019_u32 as i32;

struct SendWrap<T>(T);
unsafe impl<T> Send for SendWrap<T> {}
impl<T> SendWrap<T> {
    pub fn new(val: T) -> Self { Self(val) }
    pub fn into_inner(self) -> T { self.0 }
}

/// RAII guard for Windows MMCSS "Pro Audio" real-time thread priority registration.
struct MmcssAudioGuard {
    avrt_handle: HANDLE,
}

impl MmcssAudioGuard {
    fn enter() -> Self {
        unsafe {
            let task_name: Vec<u16> = "Pro Audio\0".encode_utf16().collect();
            let mut task_index: u32 = 0;
            let avrt_handle = AvSetMmThreadCharacteristicsW(task_name.as_ptr(), &mut task_index);
            if !avrt_handle.is_null() {
                let _ = AvSetMmThreadPriority(avrt_handle, AVRT_PRIORITY_CRITICAL);
            }
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
            Self { avrt_handle }
        }
    }
}

impl Drop for MmcssAudioGuard {
    fn drop(&mut self) {
        if !self.avrt_handle.is_null() {
            unsafe {
                let _ = AvRevertMmThreadCharacteristics(self.avrt_handle);
            }
        }
    }
}

#[derive(Clone, Copy)]
enum PcmTargetFormat {
    I16 { should_dither: bool },
    I32 { valid_bits: u8 },
    F32,
}

pub struct WasapiExclusiveBackend {
    sample_rate: u32,
    channels: u16,
    bit_depth: u8,
    format_desc: String,
    device_name: String,
    raw_wake_handle: isize,
    owns_wake_handle: bool,
    is_paused: Arc<AtomicBool>,
    flush_requested: Arc<AtomicBool>,
    flush_ack: Arc<AtomicBool>,
    stop_signal: Arc<AtomicBool>,
    shared_volume: Arc<AtomicU32>,
    worker_handle: Option<JoinHandle<()>>,
    dsp_tx: Sender<DspCommand>,
    gc_rx: crossbeam_channel::Receiver<crate::audio::dsp::executor::ExecutionPlan>,
}

unsafe extern "system" {
    fn SetEvent(hEvent: *mut std::ffi::c_void) -> i32;
    fn CreateEventW(
        lpEventAttributes: *const std::ffi::c_void,
        bManualReset: i32,
        bInitialState: i32,
        lpName: *const u16,
    ) -> *mut std::ffi::c_void;
    fn CreateWaitableTimerExW(
        lpTimerAttributes: *const std::ffi::c_void,
        lpTimerName: *const u16,
        dwFlags: u32,
        dwDesiredAccess: u32,
    ) -> *mut std::ffi::c_void;
}

impl OutputBackend for WasapiExclusiveBackend {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn channels(&self) -> u16 {
        self.channels
    }

    fn bit_depth(&self) -> u8 {
        self.bit_depth
    }

    fn format_desc(&self) -> String {
        self.format_desc.clone()
    }

    fn device_name(&self) -> &str {
        &self.device_name
    }

    fn is_exclusive(&self) -> bool {
        true // Native hardware WASAPI Exclusive Mode
    }

    fn pause(&self) {
        self.is_paused.store(true, Ordering::Relaxed);
    }

    fn resume(&self) {
        self.is_paused.store(false, Ordering::Relaxed);
    }

    fn is_paused(&self) -> bool {
        self.is_paused.load(Ordering::Relaxed)
    }

    fn set_volume(&self, vol: f32) {
        self.shared_volume.store(vol.clamp(0.0, 4.0).to_bits(), Ordering::Relaxed);
    }

    fn flush(&self) -> bool {
        self.flush_ack.store(false, Ordering::SeqCst);
        self.flush_requested.store(true, Ordering::SeqCst);
        if self.raw_wake_handle != 0 {
            unsafe {
                SetEvent(self.raw_wake_handle as *mut std::ffi::c_void);
            }
        }
        let start = std::time::Instant::now();
        while !self.flush_ack.load(Ordering::SeqCst) {
            if start.elapsed() >= std::time::Duration::from_millis(50) {
                self.flush_requested.store(false, Ordering::SeqCst);
                return false;
            }
            std::thread::yield_now();
        }
        true
    }

    fn send_dsp_command(&self, cmd: DspCommand) {
        while let Ok(old_plan) = self.gc_rx.try_recv() {
            drop(old_plan);
        }
        let _ = self.dsp_tx.send(cmd);
    }
}

impl Drop for WasapiExclusiveBackend {
    fn drop(&mut self) {
        self.stop_signal.store(true, Ordering::SeqCst);
        if self.raw_wake_handle != 0 {
            unsafe {
                SetEvent(self.raw_wake_handle as *mut std::ffi::c_void);
            }
        }
        if let Some(handle) = self.worker_handle.take() {
            let _ = handle.join();
        }
        if self.owns_wake_handle && self.raw_wake_handle != 0 {
            unsafe {
                let _ = CloseHandle(self.raw_wake_handle as HANDLE);
            }
            self.raw_wake_handle = 0;
        }
        while let Ok(old_plan) = self.gc_rx.try_recv() {
            drop(old_plan);
        }
    }
}

impl WasapiExclusiveBackend {
    fn is_buffer_not_aligned(err: &WasapiError) -> bool {
        matches!(err, WasapiError::Windows(werr) if werr.code().0 == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED_CODE)
    }

    /// Initializes the WASAPI Exclusive `AudioClient`, preferring `PollingExclusive` with a multi-period
    /// buffer (~60ms) to eliminate USB audio driver event-mode stuttering and timer jitter, with aligned
    /// `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED` recovery and `EventsExclusive` fallback.
    fn initialize_exclusive_client(
        device: &Device,
        initial_client: AudioClient,
        wave_fmt: &WaveFormat,
        sample_rate: u32,
    ) -> Result<(AudioClient, bool, i64), Box<dyn std::error::Error + Send + Sync>> {
        let (def_time, min_time) = initial_client.get_device_period()?;
        let base_period = def_time.max(min_time).max(100_000); // At least 10 ms period
        let desired_period = initial_client
            .calculate_aligned_period_near(base_period, Some(128), wave_fmt)
            .unwrap_or(base_period);
        let desired_poll_buffer = desired_period.saturating_mul(6);

        let mut client = initial_client;
        let poll_mode = StreamMode::PollingExclusive {
            period_hns: desired_period,
            buffer_duration_hns: desired_poll_buffer,
        };

        match client.initialize_client(wave_fmt, &Direction::Render, &poll_mode) {
            Ok(()) => return Ok((client, false, desired_poll_buffer)),
            Err(e) if Self::is_buffer_not_aligned(&e) => {
                if let Ok(buf_frames) = client.get_buffer_size() {
                    let aligned_dur = calculate_period_100ns(buf_frames as i64, sample_rate as i64);
                    if let Ok(new_client) = device.get_iaudioclient() {
                        client = new_client;
                        let retry_mode = StreamMode::PollingExclusive {
                            period_hns: 0,
                            buffer_duration_hns: aligned_dur,
                        };
                        if client.initialize_client(wave_fmt, &Direction::Render, &retry_mode).is_ok() {
                            return Ok((client, false, aligned_dur));
                        }
                    }
                }
            }
            Err(_) => {}
        }

        // Fallback to EventsExclusive if driver rejected PollingExclusive
        let mut ev_client = device.get_iaudioclient()?;
        let ev_mode = StreamMode::EventsExclusive {
            period_hns: desired_period,
        };
        match ev_client.initialize_client(wave_fmt, &Direction::Render, &ev_mode) {
            Ok(()) => Ok((ev_client, true, desired_period)),
            Err(e) if Self::is_buffer_not_aligned(&e) => {
                let buf_frames = ev_client.get_buffer_size()?;
                let aligned_period = calculate_period_100ns(buf_frames as i64, sample_rate as i64);
                let mut retry_client = device.get_iaudioclient()?;
                retry_client.initialize_client(
                    wave_fmt,
                    &Direction::Render,
                    &StreamMode::EventsExclusive {
                        period_hns: aligned_period,
                    },
                )?;
                Ok((retry_client, true, aligned_period))
            }
            Err(e) => Err(Box::new(e)),
        }
    }

    fn apply_dsp_commands(dsp: &mut DspPipeline, dsp_rx: &crossbeam_channel::Receiver<DspCommand>) {
        while let Ok(cmd) = dsp_rx.try_recv() {
            match cmd {
                DspCommand::SetNodeParam { node_id, param_id, value } => {
                    dsp.set_node_param(node_id, param_id, value);
                }
                DspCommand::SetEqBand { index, gain_db } => {
                    dsp.set_eq_band(index, gain_db);
                }
                DspCommand::SetEqBypass(bp) => {
                    dsp.set_eq_bypass(bp);
                }
                DspCommand::SetLimiterEnabled(enabled) => {
                    dsp.set_limiter_enabled(enabled);
                }
                DspCommand::SetCompiledPlan(plan) => {
                    dsp.apply_compiled_plan(*plan);
                }
                DspCommand::SetSignalChainGraph(g) => {
                    dsp.set_signal_chain(g);
                }
                DspCommand::ResetStates => {
                    dsp.reset_states();
                }
                DspCommand::SetSampleRate(sr) => {
                    dsp.set_sample_rate(sr);
                }
                _ => {}
            }
        }
    }

    fn render_and_encode_frames(
        frames_to_write: usize,
        target_fmt: PcmTargetFormat,
        is_bp: bool,
        vol_f64: f64,
        lim_active: bool,
        consumer: &mut Consumer<f64>,
        batch_f64: &mut [f64; 1024],
        raw_bytes: &mut Vec<u8>,
        dither_state: &mut u32,
        dsp: &mut DspPipeline,
        vis: &VisualizerRingBuffer,
        underrun_counter: &AtomicU32,
    ) {
        let mut frames_remaining = frames_to_write;
        let mut had_underrun = false;

        while frames_remaining > 0 {
            let chunk_frames = frames_remaining.min(512);
            let chunk_samples = chunk_frames * 2;
            let (popped, _) = consumer.pop_partial_slice(&mut batch_f64[..chunk_samples]);
            let popped_len = popped.len();
            if popped_len < chunk_samples {
                batch_f64[popped_len..chunk_samples].fill(0.0);
                had_underrun = true;
            }

            let mut max_gr = 0.0f32;
            if !is_bp {
                dsp.process_interleaved_f64(&mut batch_f64[..chunk_samples]);
                max_gr = dsp.get_max_gain_reduction();
            }

            for pair in batch_f64[..chunk_samples].chunks_exact(2) {
                let mut l = pair[0] * vol_f64;
                let mut r = pair[1] * vol_f64;
                if lim_active {
                    let al = l.abs();
                    if al > 0.90 {
                        l = soft_limit(l).clamp(-1.0, 1.0);
                        let gr = (20.0 * (al / l.abs().max(1e-9)).log10()) as f32;
                        if gr > max_gr {
                            max_gr = gr;
                        }
                    }
                    let ar = r.abs();
                    if ar > 0.90 {
                        r = soft_limit(r).clamp(-1.0, 1.0);
                        let gr = (20.0 * (ar / r.abs().max(1e-9)).log10()) as f32;
                        if gr > max_gr {
                            max_gr = gr;
                        }
                    }
                }

                let lf = l as f32;
                let rf = r as f32;
                vis.push_stereo(lf, rf);

                match target_fmt {
                    PcmTargetFormat::I16 { should_dither } => {
                        let i_l = crate::audio::types::encode_sample_i16_f64(l, should_dither, dither_state);
                        let i_r = crate::audio::types::encode_sample_i16_f64(r, should_dither, dither_state);
                        raw_bytes.extend_from_slice(&i_l.to_le_bytes());
                        raw_bytes.extend_from_slice(&i_r.to_le_bytes());
                    }
                    PcmTargetFormat::I32 { valid_bits } => {
                        let scaled_l = crate::audio::types::encode_sample_i32_f64(l, valid_bits);
                        let scaled_r = crate::audio::types::encode_sample_i32_f64(r, valid_bits);
                        raw_bytes.extend_from_slice(&scaled_l.to_le_bytes());
                        raw_bytes.extend_from_slice(&scaled_r.to_le_bytes());
                    }
                    PcmTargetFormat::F32 => {
                        raw_bytes.extend_from_slice(&lf.to_le_bytes());
                        raw_bytes.extend_from_slice(&rf.to_le_bytes());
                    }
                }
            }

            vis.set_gain_reduction(max_gr);
            frames_remaining -= chunk_frames;
        }

        if had_underrun {
            underrun_counter.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn try_new(
        preferred_device_name: Option<&str>,
        preferred_sample_rate: u32,
        preferred_bit_depth: u8,
        allow_rate_adaptation: bool,
        buffer_capacity: usize,
        shared_volume: Arc<AtomicU32>,
        visualizer: Arc<VisualizerRingBuffer>,
        bit_perfect: Arc<AtomicBool>,
        shared_muted: Arc<AtomicBool>,
        buffer_metrics: Arc<crate::system_telemetry::BufferMetricsAtomic>,
        event_tx: Sender<crate::audio::types::AudioEvent>,
    ) -> Result<(Self, Producer<f64>), Box<dyn std::error::Error + Send + Sync>> {
        let _ = initialize_mta();

        let enumerator = DeviceEnumerator::new()?;
        let device = if let Some(target_name) = preferred_device_name {
            let found = enumerator
                .get_device_collection(&Direction::Render)
                .ok()
                .and_then(|coll| coll.get_device_with_name(target_name).ok());
            if let Some(d) = found {
                d
            } else {
                enumerator.get_default_device(&Direction::Render)?
            }
        } else {
            enumerator.get_default_device(&Direction::Render)?
        };

        let device_name = device.get_friendlyname().unwrap_or_else(|_| "Default Audio Device".to_string());
        let initial_client = device.get_iaudioclient()?;

        let candidate_formats = if preferred_bit_depth == 0 || preferred_bit_depth > 16 {
            vec![
                (32, 24, SampleType::Int, "24-bit in 32-bit PCM (WASAPI Exclusive)"),
                (32, 32, SampleType::Float, "32-bit Float (WASAPI Exclusive)"),
                (32, 32, SampleType::Int, "32-bit Integer PCM (WASAPI Exclusive)"),
                (16, 16, SampleType::Int, "16-bit Integer PCM (WASAPI Exclusive)"),
            ]
        } else {
            vec![
                (16, 16, SampleType::Int, "16-bit Integer PCM (WASAPI Exclusive)"),
                (32, 24, SampleType::Int, "24-bit in 32-bit PCM (WASAPI Exclusive)"),
                (32, 32, SampleType::Float, "32-bit Float (WASAPI Exclusive)"),
                (32, 32, SampleType::Int, "32-bit Integer PCM (WASAPI Exclusive)"),
            ]
        };

        let mut candidate_rates = vec![preferred_sample_rate];
        if allow_rate_adaptation {
            let mix_rate = initial_client.get_mixformat().map(|mf| mf.get_samplespersec()).unwrap_or(48000);
            if !candidate_rates.contains(&mix_rate) {
                candidate_rates.push(mix_rate);
            }
            for common_rate in [48000, 96000, 192000, 44100, 88200] {
                if !candidate_rates.contains(&common_rate) {
                    candidate_rates.push(common_rate);
                }
            }
        }

        let mut matched_fmt = None;
        'rate_search: for sample_rate in candidate_rates {
            for (store_bits, valid_bits, sample_type, desc) in &candidate_formats {
                let wave_fmt = WaveFormat::new(*store_bits, *valid_bits, sample_type, sample_rate as usize, 2, None);
                if let Ok(supported) = initial_client.is_supported_exclusive_with_quirks(&wave_fmt) {
                    matched_fmt = Some((supported, *store_bits, *valid_bits, *sample_type, desc.to_string(), sample_rate));
                    break 'rate_search;
                }
            }
        }

        let (wave_fmt, store_bits, valid_bits, sample_type, format_desc, actual_sample_rate) = matched_fmt
            .ok_or_else(|| "Hardware audio tidak mendukung format track dalam WASAPI Exclusive Mode")?;

        let (client, is_event_driven, buffer_duration_hns) =
            Self::initialize_exclusive_client(&device, initial_client, &wave_fmt, actual_sample_rate)?;

        let bytes_per_frame = if store_bits == 16 { 4 } else { 8 };
        let h_event_opt = if is_event_driven {
            Some(client.set_get_eventhandle()?)
        } else {
            None
        };

        let (raw_wake_handle, owns_wake_handle) = if let Some(ref h_ev) = h_event_opt {
            (h_ev.as_handle().0 as isize, false)
        } else {
            let wake_ev = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
            if wake_ev.is_null() {
                return Err("Gagal membuat wake event WASAPI Exclusive".into());
            }
            (wake_ev as isize, true)
        };

        let render_client = client.get_audiorenderclient()?;

        // Microsoft WASAPI spec: pre-fill the hardware buffer before starting the stream
        let initial_frames = client.get_available_space_in_frames().unwrap_or(0) as usize;
        if initial_frames > 0 {
            let silence = vec![0u8; initial_frames * bytes_per_frame];
            render_client.write_to_device(initial_frames, &silence, None)?;
        }

        let is_paused = Arc::new(AtomicBool::new(false));
        let flush_requested = Arc::new(AtomicBool::new(false));
        let flush_ack = Arc::new(AtomicBool::new(false));
        let stop_signal = Arc::new(AtomicBool::new(false));

        let is_paused_worker = Arc::clone(&is_paused);
        let flush_worker = Arc::clone(&flush_requested);
        let flush_ack_worker = Arc::clone(&flush_ack);
        let stop_worker = Arc::clone(&stop_signal);
        let bp_worker = Arc::clone(&bit_perfect);
        let muted_worker = Arc::clone(&shared_muted);
        let vol_worker = Arc::clone(&shared_volume);
        let vis_worker = Arc::clone(&visualizer);
        let metrics_worker = Arc::clone(&buffer_metrics);
        let event_tx_worker = event_tx.clone();
        let dev_name_worker = device_name.clone();

        let (producer, mut consumer) = RingBuffer::<f64>::new(buffer_capacity);
        let (dsp_tx, dsp_rx) = crossbeam_channel::unbounded::<DspCommand>();
        let (gc_tx, gc_rx) = crossbeam_channel::bounded::<crate::audio::dsp::executor::ExecutionPlan>(32);

        client.start_stream()?;

        let client_wrap = SendWrap::new(client);
        let h_event_wrap = SendWrap::new(h_event_opt);
        let render_client_wrap = SendWrap::new(render_client);

        let worker_handle = thread::Builder::new()
            .name("lunula-wasapi-exclusive".into())
            .spawn(move || {
                let _ = initialize_mta();
                let _mmcss_guard = MmcssAudioGuard::enter();
                let client = client_wrap.into_inner();
                let h_event_opt = h_event_wrap.into_inner();
                let render_client = render_client_wrap.into_inner();

                let max_frames = client.get_buffer_size().unwrap_or(4096) as usize;
                let mut raw_bytes: Vec<u8> = Vec::with_capacity(max_frames * bytes_per_frame);
                let mut dither_state: u32 = 0x12345678;
                let mut batch_f64 = [0.0f64; 1024];
                let mut dsp = DspPipeline::new(actual_sample_rate as f32);
                dsp.set_gc_sender(gc_tx);

                let timer_handle: HANDLE = if !is_event_driven {
                    let h = unsafe {
                        CreateWaitableTimerExW(
                            std::ptr::null(),
                            std::ptr::null(),
                            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                            TIMER_ALL_ACCESS,
                        )
                    };
                    if h.is_null() {
                        unsafe { CreateWaitableTimerExW(std::ptr::null(), std::ptr::null(), 0, TIMER_ALL_ACCESS) }
                    } else {
                        h
                    }
                } else {
                    std::ptr::null_mut()
                };

                // Poll every ~1/4 of the hardware buffer (clamped 4..12 ms) so plenty of headroom remains
                let poll_due_100ns: i64 = -((buffer_duration_hns / 4).clamp(40_000, 120_000));
                let poll_fallback_ms: u32 = ((buffer_duration_hns / 40_000) as u32).clamp(4, 12);

                let notify_err = |e: &dyn std::fmt::Display, prefix: &str| {
                    if stop_worker.load(Ordering::Relaxed) {
                        return;
                    }
                    let err_str = e.to_string();
                    let err_lower = err_str.to_lowercase();
                    let is_format_rejection = err_lower.contains("invalidat")
                        || err_lower.contains("device in use")
                        || err_str.contains("88890004")
                        || err_str.contains("88890019")
                        || err_str.contains("88890017");
                    let is_disconnect_keyword = err_lower.contains("disconnect")
                        || err_lower.contains("not found")
                        || err_lower.contains("removed");

                    if is_format_rejection || is_disconnect_keyword {
                        let device_still_present = {
                            if let Ok(enumerator) = DeviceEnumerator::new() {
                                enumerator
                                    .get_device_collection(&Direction::Render)
                                    .ok()
                                    .map(|coll| coll.get_device_with_name(&dev_name_worker).is_ok())
                                    .unwrap_or(false)
                            } else {
                                false
                            }
                        };
                        if device_still_present {
                            let _ = event_tx_worker.send(crate::audio::types::AudioEvent::StreamFallback {
                                device_name: dev_name_worker.clone(),
                                reason: format!("{}: {}", prefix, err_str),
                            });
                        } else {
                            let _ = event_tx_worker.send(crate::audio::types::AudioEvent::DeviceDisconnected {
                                device_name: dev_name_worker.clone(),
                                error: format!("{}: {}", prefix, err_str),
                            });
                        }
                    } else {
                        let _ = event_tx_worker.send(crate::audio::types::AudioEvent::Error(format!(
                            "{}: {}",
                            prefix, err_str
                        )));
                    }
                };

                while !stop_worker.load(Ordering::Relaxed) {
                    if let Some(ref h_ev) = h_event_opt {
                        let _ = h_ev.wait_for_event(25);
                    } else if !timer_handle.is_null() {
                        unsafe {
                            let _ = SetWaitableTimer(timer_handle, &poll_due_100ns, 0, None, std::ptr::null(), 0);
                            let handles = [raw_wake_handle as HANDLE, timer_handle];
                            let _ = WaitForMultipleObjects(2, handles.as_ptr(), 0, 25);
                        }
                    } else {
                        unsafe {
                            let _ = WaitForSingleObject(raw_wake_handle as HANDLE, poll_fallback_ms);
                        }
                    }

                    if stop_worker.load(Ordering::Relaxed) {
                        break;
                    }

                    Self::apply_dsp_commands(&mut dsp, &dsp_rx);

                    if flush_worker.swap(false, Ordering::SeqCst) {
                        while consumer.pop().is_ok() {}
                        if client.stop_stream().is_ok() && client.reset_stream().is_ok() {
                            if is_event_driven {
                                let avail = client.get_available_space_in_frames().unwrap_or(0) as usize;
                                if avail > 0 {
                                    raw_bytes.clear();
                                    raw_bytes.resize(avail * bytes_per_frame, 0);
                                    if let Err(e) = render_client.write_to_device(avail, &raw_bytes, None) {
                                        notify_err(&e, "WASAPI Exclusive flush write gagal");
                                        break;
                                    }
                                }
                            }
                            let _ = client.start_stream();
                        } else {
                            let avail = client.get_available_space_in_frames().unwrap_or(0) as usize;
                            if avail > 0 {
                                raw_bytes.clear();
                                raw_bytes.resize(avail * bytes_per_frame, 0);
                                if let Err(e) = render_client.write_to_device(avail, &raw_bytes, None) {
                                    notify_err(&e, "WASAPI Exclusive flush write gagal");
                                    break;
                                }
                            }
                        }
                        flush_ack_worker.store(true, Ordering::SeqCst);
                        continue;
                    }

                    // For EventsExclusive, get_available_space_in_frames() returns buffer_frame_count directly
                    // without calling GetCurrentPadding() (matching the Windows Exclusive event-driven spec).
                    let available_frames = match client.get_available_space_in_frames() {
                        Ok(avail) => avail,
                        Err(e) => {
                            notify_err(&e, "WASAPI Exclusive get_available_space gagal");
                            break;
                        }
                    };

                    if available_frames == 0 {
                        continue;
                    }

                    let frames_to_write = available_frames as usize;

                    if is_paused_worker.load(Ordering::Relaxed) {
                        raw_bytes.clear();
                        raw_bytes.resize(frames_to_write * bytes_per_frame, 0);
                        if let Err(e) = render_client.write_to_device(frames_to_write, &raw_bytes, None) {
                            notify_err(&e, "WASAPI Exclusive pause write gagal");
                            break;
                        }
                        for _ in 0..frames_to_write {
                            vis_worker.push_sample(0.0);
                        }
                        continue;
                    }

                    let is_bp = bp_worker.load(Ordering::Relaxed);
                    let is_muted = muted_worker.load(Ordering::Relaxed);
                    let vol_raw = f32::from_bits(vol_worker.load(Ordering::Relaxed));
                    let vol = crate::audio::types::calculate_effective_volume(is_bp, is_muted, vol_raw);

                    if !dsp.is_chain_complete() {
                        for _ in 0..frames_to_write {
                            vis_worker.push_sample(0.0);
                        }
                        raw_bytes.clear();
                        raw_bytes.resize(frames_to_write * bytes_per_frame, 0);
                        if let Err(e) = render_client.write_to_device(frames_to_write, &raw_bytes, None) {
                            notify_err(&e, "WASAPI Exclusive write gagal");
                            break;
                        }
                        continue;
                    }

                    if vol <= 0.0001 {
                        let mut frames_remaining = frames_to_write;
                        while frames_remaining > 0 {
                            let chunk_frames = frames_remaining.min(512);
                            let chunk_samples = chunk_frames * 2;
                            let _ = consumer.pop_partial_slice(&mut batch_f64[..chunk_samples]);
                            frames_remaining -= chunk_frames;
                        }
                        for _ in 0..frames_to_write {
                            vis_worker.push_sample(0.0);
                        }
                        raw_bytes.clear();
                        raw_bytes.resize(frames_to_write * bytes_per_frame, 0);
                        if let Err(e) = render_client.write_to_device(frames_to_write, &raw_bytes, None) {
                            notify_err(&e, "WASAPI Exclusive write gagal");
                            break;
                        }
                        continue;
                    }

                    raw_bytes.clear();

                    let vol_f64 = vol as f64;
                    let lim_active = !is_bp && dsp.is_limiter_enabled();
                    let target_fmt = if store_bits == 16 {
                        PcmTargetFormat::I16 {
                            should_dither: preferred_bit_depth > 16 && !is_bp,
                        }
                    } else if store_bits == 32 && sample_type == SampleType::Int {
                        PcmTargetFormat::I32 {
                            valid_bits: valid_bits as u8,
                        }
                    } else {
                        PcmTargetFormat::F32
                    };

                    Self::render_and_encode_frames(
                        frames_to_write,
                        target_fmt,
                        is_bp,
                        vol_f64,
                        lim_active,
                        &mut consumer,
                        &mut batch_f64,
                        &mut raw_bytes,
                        &mut dither_state,
                        &mut dsp,
                        &vis_worker,
                        &metrics_worker.underrun_counter,
                    );

                    if let Err(e) = render_client.write_to_device(frames_to_write, &raw_bytes, None) {
                        notify_err(&e, "WASAPI Exclusive write gagal");
                        break;
                    }
                }

                if !timer_handle.is_null() {
                    unsafe {
                        let _ = CloseHandle(timer_handle);
                    }
                }
                let _ = client.stop_stream();
            })?;

        Ok((
            Self {
                sample_rate: actual_sample_rate,
                channels: 2,
                bit_depth: valid_bits as u8,
                format_desc: format_desc.to_string(),
                device_name,
                raw_wake_handle,
                owns_wake_handle,
                is_paused,
                flush_requested,
                flush_ack,
                stop_signal,
                shared_volume,
                worker_handle: Some(worker_handle),
                dsp_tx,
                gc_rx,
            },
            producer,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;

    #[test]
    fn test_wasapi_wait_handle_creation_does_not_fail() {
        let ev = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        assert!(!ev.is_null());
        unsafe {
            let _ = SetEvent(ev);
            let res = WaitForSingleObject(ev as HANDLE, 10);
            assert_eq!(res, WAIT_OBJECT_0);
            let _ = CloseHandle(ev as HANDLE);
        }
    }
}