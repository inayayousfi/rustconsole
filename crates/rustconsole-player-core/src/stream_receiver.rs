use crate::{
    PayloadIntegrityCounters, PayloadIntegritySample, StreamConsumers, StreamProgress,
    StreamTransportStatistics, TimedInputEvent,
};
use rustconsole_protocol::InputEvent;
use rustconsole_protocol::audio::AudioPacket;
use rustconsole_protocol::diagnostics::{MediaKind, PayloadDigest, RECORD_SIZE, STREAM_PREAMBLE};
use rustconsole_protocol::wire::{
    AudioStatus, AudioStreamState, ClockPing, ClockPong, Envelope, HostSessionControlKind,
    InputPack, KeyboardLeds, VideoControl, VideoControlKind, VideoReceiverReport,
    VideoReconfigurationCause, envelope,
};
use rustconsole_session::audio_datagram::{
    AUDIO_QUEUE_PACKETS, AUDIO_WAIT, AudioAssembler, AudioReceiveStatistics,
};
use rustconsole_session::media_queue::MediaQueue;
use rustconsole_session::quic::{read_envelope, write_envelope};
use rustconsole_session::video_datagram::{
    FrameAssemblyProgress, MissingVideoChunks, VideoAssemblyStats, VideoFrameAssembler,
    VideoFramePayload,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

/// Assembled frames waiting for the decoder. Wi-Fi often delivers several frames at once after a
/// short pause, and every frame is a reference for the next one, so dropping one here costs a
/// keyframe and a visible freeze. Decoding takes well under a millisecond, so a backlog clears
/// almost at once and adds no lasting delay.
const REPORT_INTERVAL: Duration = Duration::from_millis(500);
/// Failed frames that send a report before the interval ends.
const EARLY_REPORT_INCOMPLETE_FRAMES: u64 = 2;
const EARLY_REPORT_SPACING: Duration = Duration::from_millis(150);
const ASSEMBLED_VIDEO_FRAMES: usize = 32;
const KEYFRAME_RETRY_INTERVAL: Duration = Duration::from_millis(250);
const MISSING_CHUNK_CHECK_INTERVAL: Duration = Duration::from_millis(2);

enum DiagnosticEvent {
    LatencyStatus(rustconsole_protocol::latency::LatencyControlStatus),
    ReleasePointerCapture,
    Clock(crate::ClockOffsetEstimate),
    HostNetworkLink(rustconsole_protocol::wire::PhysicalLinkKind),
    InputAck {
        sequence: u64,
        player_sent_at_micros: u64,
        player_received_at_micros: u64,
        host_received_at_micros: u64,
        host_submitted_at_micros: u64,
        pointer_datagrams_received: u64,
        pointer_updates_applied: u64,
        pointer_updates_ignored: u64,
        mouse_reports_published: u64,
        keyboard_reports_published: u64,
        reliable_transitions_received: u64,
        reliable_transitions_applied: u64,
        reliable_transitions_rejected: u64,
        reliable_transitions_missing: u64,
        reliable_transitions_duplicate_or_late: u64,
        release_all_transitions: u64,
        pointer_missing_datagrams: u64,
        pointer_stale_generations: u64,
        pointer_duplicate_or_late: u64,
        pointer_mode_rejections: u64,
        pointer_relative_baselines: u64,
    },
    InputSent {
        sequence: u64,
        occurred_at: Instant,
        sent_at: Instant,
        send_completed_at: Instant,
        correlates_test_marker: bool,
    },
}

#[derive(Clone, Copy)]
struct LocalPayloadDigest {
    kind: MediaKind,
    generation: u64,
    sequence: u64,
    payload_size: u64,
    hash_duration_micros: u64,
    sha256: [u8; 32],
    assembled_at_micros: u64,
}

enum PayloadDigestEvent {
    Host(Box<PayloadDigest>),
    Local(LocalPayloadDigest),
}

#[derive(Default)]
struct PayloadDigestMatcher {
    host: BTreeMap<(u8, u64, u64), PayloadDigest>,
    local: BTreeMap<(u8, u64, u64), LocalPayloadDigest>,
    counters: PayloadIntegrityCounters,
}

impl PayloadDigestMatcher {
    fn push(&mut self, event: PayloadDigestEvent) -> Option<PayloadIntegritySample> {
        const MAX_PENDING: usize = 4_096;
        let key = match event {
            PayloadDigestEvent::Host(host) => {
                let host = *host;
                let key = (host.kind as u8, host.generation, host.sequence);
                if self.host.insert(key, host).is_some() {
                    self.counters.duplicate_host_records += 1;
                }
                key
            }
            PayloadDigestEvent::Local(local) => {
                let key = (local.kind as u8, local.generation, local.sequence);
                if self.local.insert(key, local).is_some() {
                    self.counters.duplicate_player_payloads += 1;
                }
                key
            }
        };
        while self.host.len() > MAX_PENDING {
            self.host.pop_first();
            self.counters.unmatched_host_records += 1;
        }
        while self.local.len() > MAX_PENDING {
            self.local.pop_first();
            self.counters.unmatched_player_payloads += 1;
        }
        if !self.host.contains_key(&key) || !self.local.contains_key(&key) {
            return None;
        }
        let host = self.host.remove(&key).unwrap();
        let local = self.local.remove(&key).unwrap();
        Some(PayloadIntegritySample {
            kind: host.kind,
            generation: host.generation,
            sequence: host.sequence,
            payload_size: host.payload_size,
            matched: host.payload_size == local.payload_size && host.sha256 == local.sha256,
            producer_hash_duration_micros: host.producer_hash_duration_micros,
            host_hash_duration_micros: host.boundary_hash_duration_micros,
            player_hash_duration_micros: local.hash_duration_micros,
            host_dropped_records: host.producer_dropped_records,
            worker_to_service_matched: host.boundary_matched,
            encode_started_at_micros: host.encode_started_at_micros,
            encoded_at_micros: host.encoded_at_micros,
            worker_queued_at_micros: host.worker_queued_at_micros,
            service_received_at_micros: host.service_received_at_micros,
            packetized_at_micros: host.packetized_at_micros,
            assembled_at_micros: local.assembled_at_micros,
            captured_at_micros: host.captured_at_micros,
            mirror_decode_micros: host.mirror_decode_micros,
            quality_present: host.quality_present,
            quality_presentation_timestamp: host.quality_presentation_timestamp,
            source_readback_micros: host.source_readback_micros,
            decoded_readback_micros: host.decoded_readback_micros,
            scoring_micros: host.scoring_micros,
            readback_bytes: host.readback_bytes,
            luma_psnr_millidecibels: host.luma_psnr_millidecibels,
            luma_mean_absolute_error_ppm: host.luma_mean_absolute_error_ppm,
            source_luma_change_ppm: host.source_luma_change_ppm,
            video_target_bitrate_bits_per_second: host.video_target_bitrate_bits_per_second,
            video_delivered_goodput_bits_per_second: host.video_delivered_goodput_bits_per_second,
            video_soft_ceiling_bits_per_second: host.video_soft_ceiling_bits_per_second,
            video_bitrate_change_sequence: host.video_bitrate_change_sequence,
            video_bitrate_change_cause: host.video_bitrate_change_cause,
            video_path_round_trip_micros: host.video_path_round_trip_micros,
            video_path_congestion_window_bytes: host.video_path_congestion_window_bytes,
            video_path_lost_packets: host.video_path_lost_packets,
            packetization_completed_at_micros: host.packetization_completed_at_micros,
            first_send_attempt_at_micros: host.first_send_attempt_at_micros,
            last_send_completed_at_micros: host.last_send_completed_at_micros,
            capture_acquisition_micros: host.capture_acquisition_micros,
            cross_adapter_copy_micros: host.cross_adapter_copy_micros,
            color_conversion_micros: host.color_conversion_micros,
            encoder_call_micros: host.encoder_call_micros,
            audio_capture_buffer_frames: host.audio_capture_buffer_frames,
            audio_capture_discontinuities: host.audio_capture_discontinuities,
            audio_invalid_capture_timestamps: host.audio_invalid_capture_timestamps,
            audio_device_reopens: host.audio_device_reopens,
            audio_encoder_resets: host.audio_encoder_resets,
            audio_capture_queue_depth: host.audio_capture_queue_depth,
            audio_capture_queue_capacity: host.audio_capture_queue_capacity,
            audio_capture_queue_drops: host.audio_capture_queue_drops,
        })
    }

    fn counters(&self) -> PayloadIntegrityCounters {
        PayloadIntegrityCounters {
            pending_host_records: self.host.len() as u64,
            pending_player_payloads: self.local.len() as u64,
            ..self.counters
        }
    }
}

fn local_payload_digest(
    kind: MediaKind,
    generation: u64,
    sequence: u64,
    payload: &[u8],
    assembled_at_micros: u64,
) -> LocalPayloadDigest {
    let started = Instant::now();
    let sha256 = Sha256::digest(payload).into();
    LocalPayloadDigest {
        kind,
        generation,
        sequence,
        payload_size: payload.len() as u64,
        hash_duration_micros: started.elapsed().as_micros() as u64,
        sha256,
        assembled_at_micros,
    }
}

fn elapsed_micros(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX)
}

fn clock_offset(
    pong: ClockPong,
    player_received_at_micros: u64,
) -> Option<crate::ClockOffsetEstimate> {
    rustconsole_session::latency_probe::clock_offset(pong, player_received_at_micros)
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AudioTransportSnapshot {
    pub receive: AudioReceiveStatistics,
    pub host: AudioStreamState,
    pub video_queue_drops: u64,
    pub audio_queue_drops: u64,
}

impl Eq for AudioTransportSnapshot {}

impl AudioTransportSnapshot {
    pub fn stopped(&self) -> bool {
        matches!(
            AudioStatus::try_from(self.host.status),
            Ok(AudioStatus::Unavailable | AudioStatus::Failed | AudioStatus::Stopped)
        )
    }

    pub fn negotiated(&self) -> bool {
        self.host.status != AudioStatus::NotNegotiated as i32
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AudioPlaybackEvent {
    Packet {
        packet: AudioPacket,
        assembled_at: Instant,
        released_at: Instant,
        assembled_at_micros: u64,
        assembled_payload_sha256: Option<[u8; 32]>,
    },
    Missing {
        generation: u64,
        sequence: u64,
        captured_at_micros: u64,
        missing_packets: u64,
    },
}

#[derive(Default)]
struct OrderedAudioPackets {
    generation: u64,
    expected: Option<u64>,
    pending: BTreeMap<u64, PendingAudioPacket>,
    started: bool,
    last_timestamp: Option<u64>,
}

struct PendingAudioPacket {
    packet: AudioPacket,
    assembled_at: Instant,
    assembled_at_micros: u64,
    assembled_payload_sha256: Option<[u8; 32]>,
}

impl OrderedAudioPackets {
    fn generation(&mut self, generation: u64) {
        if generation > self.generation {
            self.generation = generation;
            self.expected = None;
            self.pending.clear();
            self.started = false;
            self.last_timestamp = None;
        }
    }

    fn push(
        &mut self,
        packet: AudioPacket,
        now: Instant,
        assembled_at_micros: u64,
        assembled_payload_sha256: Option<[u8; 32]>,
    ) -> Vec<AudioPlaybackEvent> {
        if packet.generation < self.generation {
            return Vec::new();
        }
        self.generation(packet.generation);
        if self.started
            && self
                .expected
                .is_some_and(|expected| packet.sequence < expected)
        {
            return Vec::new();
        }
        if !self.started {
            self.expected = Some(
                self.expected
                    .map_or(packet.sequence, |expected| expected.min(packet.sequence)),
            );
        }
        self.pending
            .entry(packet.sequence)
            .or_insert(PendingAudioPacket {
                packet,
                assembled_at: now,
                assembled_at_micros,
                assembled_payload_sha256,
            });
        self.drain(now)
    }

    fn expire(&mut self, now: Instant) -> Vec<AudioPlaybackEvent> {
        self.drain(now)
    }

    fn drain(&mut self, now: Instant) -> Vec<AudioPlaybackEvent> {
        if !self.started {
            let old_enough = self
                .pending
                .first_key_value()
                .is_some_and(|(_, pending)| now.duration_since(pending.assembled_at) >= AUDIO_WAIT);
            if self.pending.len() < AUDIO_QUEUE_PACKETS && !old_enough {
                return Vec::new();
            }
            self.started = true;
        }

        let mut ready = Vec::new();
        while let Some(expected) = self.expected {
            if let Some(PendingAudioPacket {
                packet,
                assembled_at,
                assembled_at_micros,
                assembled_payload_sha256,
            }) = self.pending.remove(&expected)
            {
                self.last_timestamp = Some(packet.captured_at_micros);
                self.expected = expected.checked_add(1);
                ready.push(AudioPlaybackEvent::Packet {
                    packet,
                    assembled_at,
                    released_at: now,
                    assembled_at_micros,
                    assembled_payload_sha256,
                });
                continue;
            }
            let Some((&next_sequence, next)) = self.pending.first_key_value() else {
                break;
            };
            let missing_is_confirmed = self.pending.len() >= AUDIO_QUEUE_PACKETS
                || now.duration_since(next.assembled_at) >= AUDIO_WAIT;
            if !missing_is_confirmed {
                break;
            }
            let missing_packets = next_sequence.saturating_sub(expected);
            let captured_at_micros = self
                .last_timestamp
                .and_then(|timestamp| {
                    timestamp.checked_add(rustconsole_protocol::audio::PACKET_DURATION_MICROS)
                })
                .or_else(|| {
                    next_sequence
                        .checked_sub(expected)
                        .and_then(|distance| {
                            distance
                                .checked_mul(rustconsole_protocol::audio::PACKET_DURATION_MICROS)
                        })
                        .and_then(|distance| next.packet.captured_at_micros.checked_sub(distance))
                })
                .unwrap_or(next.packet.captured_at_micros);
            self.last_timestamp = next
                .packet
                .captured_at_micros
                .checked_sub(rustconsole_protocol::audio::PACKET_DURATION_MICROS);
            self.expected = Some(next_sequence);
            ready.push(AudioPlaybackEvent::Missing {
                generation: self.generation,
                sequence: expected,
                captured_at_micros,
                missing_packets,
            });
        }
        ready
    }
}

#[derive(Clone)]
struct Snapshot {
    audio: AudioTransportSnapshot,
    video: VideoAssemblyStats,
    progress: Option<FrameAssemblyProgress>,
    rtt: Duration,
    keyboard_leds: Option<KeyboardLedSnapshot>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct KeyboardLedSnapshot {
    generation: u64,
    sequence: u64,
    mask: u8,
}

#[derive(Default)]
struct KeyboardLedReceiver {
    last: Option<KeyboardLedSnapshot>,
}

impl KeyboardLedReceiver {
    fn push(&mut self, state: KeyboardLeds) -> Result<KeyboardLedSnapshot, &'static str> {
        let mask = u8::try_from(state.mask).map_err(|_| "keyboard LED mask is out of range")?;
        if state.generation == 0 || state.sequence == 0 || mask & !0x1f != 0 {
            return Err("invalid keyboard LED state");
        }
        if let Some(last) = self.last {
            if state.generation < last.generation {
                return Err("stale keyboard LED generation");
            }
            if state.generation == last.generation
                && last.sequence.checked_add(1) != Some(state.sequence)
            {
                return Err("out-of-order keyboard LED sequence");
            }
        }
        let next = KeyboardLedSnapshot {
            generation: state.generation,
            sequence: state.sequence,
            mask,
        };
        self.last = Some(next);
        Ok(next)
    }
}

struct Receiver {
    started: Instant,
    video: VideoFrameAssembler,
    next_missing_check: Instant,
    audio: AudioAssembler,
    audio_enabled: bool,
    ordered_audio: OrderedAudioPackets,
    audio_events: Arc<MediaQueue<AudioPlaybackEvent>>,
    frames: Arc<MediaQueue<AssembledVideoFrame>>,
    payload_digests: Option<Arc<MediaQueue<PayloadDigestEvent>>>,
    snapshot: Arc<Mutex<Snapshot>>,
    recover: Arc<AtomicBool>,
}

struct AssembledVideoFrame {
    frame: VideoFramePayload,
    payload_sha256: Option<[u8; 32]>,
}

impl Receiver {
    fn datagram(&mut self, bytes: &[u8], now: Instant, rtt: Duration) -> Result<(), String> {
        if bytes.starts_with(&rustconsole_protocol::audio::MAGIC) {
            if self.audio_enabled
                && let Some(packet) = self.audio.push(bytes, now)
            {
                let digest = self.payload_digests.as_ref().map(|digests| {
                    let digest = local_payload_digest(
                        MediaKind::Audio,
                        packet.generation,
                        packet.sequence,
                        &packet.payload,
                        elapsed_micros(self.started),
                    );
                    digests.push(PayloadDigestEvent::Local(digest));
                    digest
                });
                let events = self.ordered_audio.push(
                    packet,
                    now,
                    elapsed_micros(self.started),
                    digest.map(|digest| digest.sha256),
                );
                self.queue_audio(events);
            }
        } else {
            let assembled = self.video.push(bytes, now, rtt).map_err(|error| {
                format!(
                    "{error}: length={} prefix={:02x?}",
                    bytes.len(),
                    &bytes[..bytes.len().min(4)]
                )
            })?;
            if assembled.dependency_lost {
                self.recover.store(true, Ordering::Release);
            }
            let mut frames = Vec::from_iter(assembled.frame);
            frames.extend(std::iter::from_fn(|| self.video.next_ready()));
            let mut snapshot = self.snapshot.lock().unwrap_or_else(|e| e.into_inner());
            snapshot.progress = assembled.progress;
            for frame in frames {
                let digest = self.payload_digests.as_ref().map(|digests| {
                    let digest = local_payload_digest(
                        MediaKind::Video,
                        1,
                        frame.sequence,
                        &frame.payload,
                        elapsed_micros(self.started),
                    );
                    digests.push(PayloadDigestEvent::Local(digest));
                    digest
                });
                if self
                    .frames
                    .push(AssembledVideoFrame {
                        frame,
                        payload_sha256: digest.map(|digest| digest.sha256),
                    })
                    .is_some()
                {
                    snapshot.audio.video_queue_drops += 1;
                    self.recover.store(true, Ordering::Release);
                }
            }
        }
        self.publish(rtt);
        Ok(())
    }

    fn missing_chunks(&mut self, now: Instant, rtt: Duration) -> Vec<MissingVideoChunks> {
        if now < self.next_missing_check {
            return Vec::new();
        }
        self.next_missing_check = now + MISSING_CHUNK_CHECK_INTERVAL;
        self.video.take_missing(now, rtt)
    }

    fn queue_audio(&self, events: Vec<AudioPlaybackEvent>) {
        for event in events {
            if self.audio_events.push(event).is_some() {
                self.snapshot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .audio
                    .audio_queue_drops += 1;
            }
        }
    }

    fn publish(&self, rtt: Duration) {
        let mut snapshot = self.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        snapshot.video = self.video.stats();
        snapshot.rtt = rtt;
        snapshot.audio.receive = self.audio.statistics();
        if snapshot.audio.receive.generation > snapshot.audio.host.generation {
            snapshot.audio.host.generation = snapshot.audio.receive.generation;
            snapshot.audio.host.status = AudioStatus::Active as i32;
            snapshot.audio.host.detail.clear();
        }
    }

    fn state(&mut self, state: AudioStreamState) {
        if !self.audio_enabled
            || !state.valid()
            || state.generation < self.audio.statistics().generation
        {
            return;
        }
        self.audio.generation(state.generation);
        self.ordered_audio.generation(state.generation);
        self.snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .audio
            .host = state;
    }
}

#[derive(Default)]
struct DecodeContinuity {
    last: Option<u64>,
    ready: bool,
}

impl DecodeContinuity {
    fn accept(&mut self, sequence: u64, keyframe: bool) -> bool {
        if self
            .last
            .is_some_and(|last| last.checked_add(1) != Some(sequence))
        {
            self.ready = false;
        }
        self.last = Some(sequence);
        if keyframe {
            self.ready = true;
        }
        self.ready
    }
}

struct ReaderGuard {
    connection: quinn::Connection,
    stop: Arc<AtomicBool>,
    task: Option<tokio::task::JoinHandle<Result<StreamEnd, String>>>,
}

struct AudioConsumerThread {
    events: Arc<MediaQueue<AudioPlaybackEvent>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for AudioConsumerThread {
    fn drop(&mut self) {
        self.events.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct OutgoingControl {
    envelope: Envelope,
    input_events: Vec<(u64, Instant, bool)>,
}

async fn write_controls(
    mut stream: quinn::SendStream,
    mut messages: tokio::sync::mpsc::Receiver<OutgoingControl>,
    diagnostics: Arc<MediaQueue<DiagnosticEvent>>,
) -> Result<(), String> {
    while let Some(message) = messages.recv().await {
        let sent_at = Instant::now();
        tokio::time::timeout(
            Duration::from_secs(3),
            write_envelope(&mut stream, message.envelope),
        )
        .await
        .map_err(|_| "reliable stream write timed out".to_owned())?
        .map_err(|error| error.to_string())?;
        let send_completed_at = Instant::now();
        for (sequence, occurred_at, correlates_test_marker) in message.input_events {
            diagnostics.push(DiagnosticEvent::InputSent {
                sequence,
                occurred_at,
                sent_at,
                send_completed_at,
                correlates_test_marker,
            });
        }
    }
    stream.finish().map_err(|error| error.to_string())
}

/// Long enough that only a link too weak for even the smallest frame reaches it.
const UNDELIVERABLE_VIDEO_TIME: Duration = Duration::from_secs(10);

/// Detects a link that keeps delivering pieces of frames but never a whole one. A host that
/// sends nothing, such as during a display change, is not a failing link.
#[derive(Default)]
struct VideoDeliveryWatch {
    completed_frames: u64,
    incomplete_frames: u64,
    failing_since: Option<Instant>,
}

impl VideoDeliveryWatch {
    fn undeliverable(&mut self, completed: u64, incomplete: u64, now: Instant) -> bool {
        let frame_failed = incomplete != self.incomplete_frames;
        if completed != self.completed_frames {
            self.failing_since = None;
        } else if frame_failed {
            self.failing_since.get_or_insert(now);
        }
        self.completed_frames = completed;
        self.incomplete_frames = incomplete;
        frame_failed
            && self.failing_since.is_some_and(|since| {
                now.saturating_duration_since(since) >= UNDELIVERABLE_VIDEO_TIME
            })
    }
}

/// A request that cannot be sent is repeated by a later check.
fn request_missing_chunks(
    receiver: &mut Receiver,
    connection: &quinn::Connection,
    now: Instant,
    rtt: Duration,
) {
    for missing in receiver.missing_chunks(now, rtt) {
        let _ = connection.send_datagram(missing.encode().into());
    }
}

fn queue_control(
    sender: &tokio::sync::mpsc::Sender<OutgoingControl>,
    envelope: Envelope,
    input_events: Vec<(u64, Instant, bool)>,
) -> Result<(), String> {
    sender
        .try_send(OutgoingControl {
            envelope,
            input_events,
        })
        .map_err(|_| {
            "reliable stream queue unavailable; closing session to release input".to_owned()
        })
}

impl Drop for ReaderGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.connection.close(0_u32.into(), b"player stopped");
    }
}

pub(super) fn close_with_stream_error(connection: &quinn::Connection, error: &str) {
    let mut end = error.len().min(1_024);
    while !error.is_char_boundary(end) {
        end -= 1;
    }
    connection.close(0x202_u32.into(), &error.as_bytes()[..end]);
}

pub(super) struct ReceiveStreamParameters<Stop, Progress, Audio, Video> {
    pub(super) connection: quinn::Connection,
    pub(super) control: (quinn::SendStream, quinn::RecvStream),
    pub(super) input_stream: Option<quinn::SendStream>,
    pub(super) fps: u16,
    pub(super) audio_enabled: bool,
    pub(super) host_pointer_release: bool,
    pub(super) network_status: bool,
    pub(super) video_resend: bool,
    pub(super) session_started: Instant,
    pub(super) latency_measurements: crate::latency::LatencyMeasurements,
    pub(super) diagnostic_stream: Option<quinn::RecvStream>,
    pub(super) should_stop: Stop,
    pub(super) input: crate::InputReceiver,
    pub(super) progress: Progress,
    pub(super) consumers: StreamConsumers<Audio, Video>,
}

pub(super) async fn receive_stream<Stop, Progress, Audio, AudioConsumer, Video>(
    parameters: ReceiveStreamParameters<Stop, Progress, Audio, Video>,
) -> Result<StreamEnd, Box<dyn std::error::Error>>
where
    Stop: Fn() -> bool,
    Progress: FnMut(StreamProgress),
    Audio: FnOnce() -> AudioConsumer + Send + 'static,
    AudioConsumer: FnMut(AudioPlaybackEvent) -> Result<(), Box<dyn std::error::Error>>,
    Video: FnMut(
        VideoFramePayload,
        StreamTransportStatistics,
    ) -> Result<bool, Box<dyn std::error::Error>>,
{
    let ReceiveStreamParameters {
        connection,
        control,
        input_stream,
        fps,
        audio_enabled,
        host_pointer_release,
        network_status,
        video_resend,
        session_started,
        latency_measurements,
        diagnostic_stream,
        should_stop,
        input: mut next_input,
        mut progress,
        consumers,
    } = parameters;
    let StreamConsumers {
        audio: create_audio,
        video: mut consume_video,
    } = consumers;
    let (send, mut receive) = control;
    let frames = Arc::new(MediaQueue::new(ASSEMBLED_VIDEO_FRAMES));
    let audio_events = Arc::new(MediaQueue::new(AUDIO_QUEUE_PACKETS + 1));
    let diagnostic_events = Arc::new(MediaQueue::new(1024));
    let payload_digests = diagnostic_stream
        .as_ref()
        .map(|_| Arc::new(MediaQueue::new(4_096)));
    let snapshot = Arc::new(Mutex::new(Snapshot {
        audio: AudioTransportSnapshot {
            receive: AudioReceiveStatistics::default(),
            host: AudioStreamState::new(
                0,
                if audio_enabled {
                    AudioStatus::Waiting
                } else {
                    AudioStatus::NotNegotiated
                },
                0,
                String::new(),
            ),
            video_queue_drops: 0,
            audio_queue_drops: 0,
        },
        video: VideoAssemblyStats::default(),
        progress: None,
        rtt: connection.rtt(),
        keyboard_leds: None,
    }));
    let recover = Arc::new(AtomicBool::new(false));
    let request_keyframe = Arc::new(AtomicBool::new(false));
    let keyframe_requests = Arc::new(AtomicU64::new(0));
    let keyframe_recovery_started = Arc::new(Mutex::new(None::<Instant>));
    let stop = Arc::new(AtomicBool::new(false));
    let mut receiver = Receiver {
        started: session_started,
        video: if video_resend {
            VideoFrameAssembler::with_resend(fps)
        } else {
            VideoFrameAssembler::new(fps)
        },
        next_missing_check: session_started,
        audio: AudioAssembler::default(),
        audio_enabled,
        ordered_audio: OrderedAudioPackets::default(),
        audio_events: Arc::clone(&audio_events),
        frames: Arc::clone(&frames),
        payload_digests: payload_digests.as_ref().map(Arc::clone),
        snapshot: Arc::clone(&snapshot),
        recover: Arc::clone(&recover),
    };
    let reader_stop = Arc::clone(&stop);
    let reader_request = Arc::clone(&request_keyframe);
    let reader_keyframe_requests = Arc::clone(&keyframe_requests);
    let reader_keyframe_recovery_started = Arc::clone(&keyframe_recovery_started);
    let reader_connection = connection.clone();
    let reader_diagnostics = Arc::clone(&diagnostic_events);
    let reader_started = session_started;
    let digest_task = diagnostic_stream
        .zip(payload_digests.as_ref())
        .map(|(mut stream, queue)| {
            let queue = Arc::clone(queue);
            tokio::spawn(async move {
                let mut preamble = [0; STREAM_PREAMBLE.len()];
                stream
                    .read_exact(&mut preamble)
                    .await
                    .map_err(|error| error.to_string())?;
                if preamble != STREAM_PREAMBLE {
                    return Err("invalid diagnostic stream preamble".to_owned());
                }
                loop {
                    let mut bytes = [0; RECORD_SIZE];
                    match stream.read_exact(&mut bytes).await {
                        Ok(_) => {
                            let record = PayloadDigest::decode(&bytes).map_err(str::to_owned)?;
                            queue.push(PayloadDigestEvent::Host(Box::new(record)));
                        }
                        Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(()),
                        Err(error) => return Err(error.to_string()),
                    }
                }
            })
        });
    let task = tokio::spawn(async move {
        // JoinSet aborts both writers if this receiver is cancelled during shutdown.
        let mut writers = tokio::task::JoinSet::new();
        let (control_send, control_messages) = tokio::sync::mpsc::channel(8);
        writers.spawn(write_controls(
            send,
            control_messages,
            Arc::clone(&reader_diagnostics),
        ));
        let input_send = if let Some(stream) = input_stream {
            let (sender, messages) = tokio::sync::mpsc::channel(4);
            writers.spawn(write_controls(
                stream,
                messages,
                Arc::clone(&reader_diagnostics),
            ));
            sender
        } else {
            control_send.clone()
        };
        let result = async {
            let frame_period = Duration::from_nanos(1_000_000_000 / u64::from(fps));
            let mut ticks = tokio::time::interval(frame_period);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut last_report = Instant::now();
            let mut reported_incomplete_frames = 0_u64;
            let mut delivery_watch = VideoDeliveryWatch::default();
            let mut last_keyframe = Instant::now() - KEYFRAME_RETRY_INTERVAL;
            let input_generation = 1;
            let mut input_sequence = 0u64;
            let mut clock_sequence = 0_u64;
            let mut pending_clocks = BTreeMap::new();
            let mut next_clock_sync = Instant::now();
            let mut keyboard_leds = KeyboardLedReceiver::default();
            let end = 'stream: loop {
                // Keep a partially-read control frame alive across datagram/timer events.
                let mut control = Box::pin(read_envelope(&mut receive));
                loop {
                    tokio::select! {
                        writer = writers.join_next() => {
                            return Err(match writer {
                                Some(Ok(Err(error))) => error,
                                _ => "reliable stream writer stopped unexpectedly".to_owned(),
                            });
                        }
                        message = &mut control => {
                            match message.map_err(|e| e.to_string())?.body {
                                Some(envelope::Body::AudioStreamState(state)) => {
                                    latency_measurements.set_audio_active(state.status == AudioStatus::Active as i32);
                                    receiver.state(state);
                                }
                                Some(envelope::Body::InputAck(ack)) => {
                                    latency_measurements.input_acknowledged(ack.through_sequence, Instant::now());
                                    reader_diagnostics.push(DiagnosticEvent::InputAck {
                                        sequence: ack.through_sequence,
                                        player_sent_at_micros: ack.player_sent_at_micros,
                                        player_received_at_micros: elapsed_micros(reader_started),
                                        host_received_at_micros: ack.host_received_at_micros,
                                        host_submitted_at_micros: ack.host_submitted_at_micros,
                                        pointer_datagrams_received: ack.pointer_datagrams_received,
                                        pointer_updates_applied: ack.pointer_updates_applied,
                                        pointer_updates_ignored: ack.pointer_updates_ignored,
                                        mouse_reports_published: ack.mouse_reports_published,
                                        keyboard_reports_published: ack.keyboard_reports_published,
                                        reliable_transitions_received: ack.reliable_transitions_received,
                                        reliable_transitions_applied: ack.reliable_transitions_applied,
                                        reliable_transitions_rejected: ack.reliable_transitions_rejected,
                                        reliable_transitions_missing: ack.reliable_transitions_missing,
                                        reliable_transitions_duplicate_or_late: ack.reliable_transitions_duplicate_or_late,
                                        release_all_transitions: ack.release_all_transitions,
                                        pointer_missing_datagrams: ack.pointer_missing_datagrams,
                                        pointer_stale_generations: ack.pointer_stale_generations,
                                        pointer_duplicate_or_late: ack.pointer_duplicate_or_late,
                                        pointer_mode_rejections: ack.pointer_mode_rejections,
                                        pointer_relative_baselines: ack.pointer_relative_baselines,
                                    });
                                }
                                Some(envelope::Body::ClockPong(pong)) => {
                                    let Some(sent) = pending_clocks.remove(&pong.sequence) else { break; };
                                    if sent != pong.player_sent_at_micros { return Err("clock reply does not match its request".to_owned()); }
                                    if let Some(estimate) = clock_offset(pong, elapsed_micros(reader_started)) {
                                        latency_measurements.set_clock(estimate, Instant::now());
                                        reader_diagnostics.push(DiagnosticEvent::Clock(estimate));
                                    }
                                }
                                Some(envelope::Body::NetworkLinkReport(report)) => {
                                    if !network_status {
                                        return Err("host sent an unnegotiated network status".to_owned());
                                    }
                                    let link = rustconsole_protocol::wire::PhysicalLinkKind::try_from(report.host_link)
                                        .map_err(|_| "invalid host network link")?;
                                    reader_diagnostics.push(DiagnosticEvent::HostNetworkLink(link));
                                }
                                Some(envelope::Body::KeyboardLeds(state)) => {
                                    let state = keyboard_leds.push(state)?;
                                    receiver.snapshot.lock().unwrap_or_else(|e| e.into_inner()).keyboard_leds = Some(state);
                                }
                                Some(envelope::Body::VideoStreamState(state)) => {
                                    let cause = state.reconfiguration_cause().ok_or("invalid video stream state")?;
                                    break 'stream StreamEnd::ReconfigurationRequired(cause);
                                }
                                Some(envelope::Body::LatencyControlStatus(status)) => {
                                    if !status.valid() { return Err("invalid host latency status".to_owned()); }
                                    reader_diagnostics.push(DiagnosticEvent::LatencyStatus(status));
                                }
                                Some(envelope::Body::LatencyBudgetFailure(failure)) => {
                                    if !failure.valid() { return Err("invalid host latency failure".to_owned()); }
                                    break 'stream StreamEnd::LatencyBudgetExceeded(failure);
                                }
                                Some(envelope::Body::HostSessionControl(control)) => {
                                    if !host_pointer_release {
                                        return Err("host sent an unnegotiated session control".to_owned());
                                    }
                                    match HostSessionControlKind::try_from(control.kind) {
                                        Ok(HostSessionControlKind::ReleasePointerCapture) => {
                                            reader_diagnostics.push(DiagnosticEvent::ReleasePointerCapture);
                                        }
                                        _ => return Err("host sent an invalid session control".to_owned()),
                                    }
                                }
                                _ => return Err("unexpected streaming control response".to_owned()),
                            }
                            break;
                        }
                        datagram = reader_connection.read_datagram() => {
                            let now = Instant::now();
                            let rtt = reader_connection.rtt();
                            receiver.datagram(&datagram.map_err(|e| e.to_string())?, now, rtt)?;
                            request_missing_chunks(&mut receiver, &reader_connection, now, rtt);
                        }
                        ready = async {
                            let permit = input_send.reserve().await.map_err(|error| error.to_string())?;
                            Ok::<_, String>((permit, next_input.recv().await))
                        } => {
                            let (permit, first) = ready?;
                            if reader_stop.load(Ordering::Acquire) { break 'stream StreamEnd::Stopped; }
                            let Some(first) = first else { break 'stream StreamEnd::Stopped; };
                                let player_sent_at_micros = elapsed_micros(reader_started);
                                let mut transitions = Vec::with_capacity(rustconsole_protocol::input::MAX_EVENTS_PER_PACK);
                                let mut sent_events = Vec::with_capacity(rustconsole_protocol::input::MAX_EVENTS_PER_PACK);
                                let mut first = Some(first);
                                for _ in 0..rustconsole_protocol::input::MAX_EVENTS_PER_PACK {
                                    let Some(TimedInputEvent { event, occurred_at }) = first.take().or_else(|| next_input.try_recv().ok()) else { break; };
                                    input_sequence = input_sequence.checked_add(1).ok_or("input sequence exhausted")?;
                                    let correlates_test_marker = matches!(event, InputEvent::PointerButton { pressed: true, .. });
                                    transitions.push(crate::encode_reliable_input(event, input_generation, input_sequence, player_sent_at_micros));
                                     sent_events.push((input_sequence, occurred_at, correlates_test_marker));
                                     latency_measurements.input_queued(input_sequence, occurred_at);
                                }
                                permit.send(OutgoingControl { envelope: Envelope { body: Some(envelope::Body::InputPack(InputPack { transitions })) }, input_events: sent_events });
                        }
                        _ = ticks.tick() => {
                            request_missing_chunks(&mut receiver, &reader_connection, Instant::now(), reader_connection.rtt());
                            if reader_stop.load(Ordering::Acquire) { break 'stream StreamEnd::Stopped; }
                            if Instant::now() >= next_clock_sync {
                                clock_sequence = clock_sequence.checked_add(1).ok_or("clock sequence exhausted")?;
                                let player_sent_at_micros = elapsed_micros(reader_started);
                                pending_clocks.insert(clock_sequence, player_sent_at_micros);
                                while pending_clocks.len() > 16 { pending_clocks.pop_first(); }
                                queue_control(&control_send, Envelope { body: Some(envelope::Body::ClockPing(ClockPing { sequence: clock_sequence, player_sent_at_micros })) }, Vec::new())?;
                                next_clock_sync = Instant::now() + Duration::from_millis(500);
                            }
                            receiver.audio.expire(Instant::now());
                            let events = receiver.ordered_audio.expire(Instant::now());
                            receiver.queue_audio(events);
                            receiver.publish(reader_connection.rtt());
                            if (reader_request.load(Ordering::Acquire) || receiver.recover.load(Ordering::Acquire)) && last_keyframe.elapsed() >= KEYFRAME_RETRY_INTERVAL {
                                queue_control(&control_send, Envelope { body: Some(envelope::Body::VideoControl(VideoControl { kind: VideoControlKind::RequestKeyframe as i32 })) }, Vec::new())?;
                                reader_keyframe_requests.fetch_add(1, Ordering::Relaxed);
                                reader_keyframe_recovery_started
                                    .lock()
                                    .unwrap_or_else(|error| error.into_inner())
                                    .get_or_insert_with(Instant::now);
                                reader_request.store(false, Ordering::Release);
                                last_keyframe = Instant::now();
                            }
                            let stats = receiver.video.stats();
                            // Frames failing in a row mean the link just lost capacity, and every
                            // frame sent at the old rate until the host hears of it fails too.
                            let frames_failing = stats.incomplete_frames
                                >= reported_incomplete_frames.saturating_add(EARLY_REPORT_INCOMPLETE_FRAMES)
                                && last_report.elapsed() >= EARLY_REPORT_SPACING;
                            if frames_failing || last_report.elapsed() >= REPORT_INTERVAL {
                                reported_incomplete_frames = stats.incomplete_frames;
                                if delivery_watch.undeliverable(stats.completed_frames, stats.incomplete_frames, Instant::now()) {
                                    return Err("Session ended because the network stayed too poor to deliver any complete video frame for 10 seconds.".to_owned());
                                }
                                let report = VideoReceiverReport {
                                    newest_sequence: receiver.snapshot.lock().unwrap_or_else(|e| e.into_inner()).progress.map_or(0, |p| p.sequence),
                                    received_chunks: stats.received_chunks, lost_chunks: stats.lost_chunks,
                                    late_chunks: stats.late_chunks, assembly_overflows: stats.assembly_overflows,
                                    completed_frames: stats.completed_frames, incomplete_frames: stats.incomplete_frames,
                                    last_completed_assembly_micros: stats.last_completed_assembly_micros,
                                    last_assembly_budget_micros: stats.last_assembly_budget_micros,
                                    completed_payload_bytes: stats.completed_payload_bytes,
                                     measurement_interval_micros: last_report.elapsed().as_micros() as u64,
                                     latency: Some(latency_measurements.take_report(Instant::now())),
                                };
                                queue_control(&control_send, Envelope { body: Some(envelope::Body::VideoReceiverReport(report)) }, Vec::new())?;
                                last_report = Instant::now();
                            }
                        }
                    }
                }
            };
            let terminal_latency_failure = matches!(end, StreamEnd::LatencyBudgetExceeded(_));
            input_sequence = input_sequence.checked_add(1).ok_or("input sequence exhausted")?;
            let release = queue_control(&input_send, Envelope { body: Some(envelope::Body::InputPack(InputPack { transitions: vec![crate::encode_reliable_input(InputEvent::ReleaseAll, input_generation, input_sequence, elapsed_micros(reader_started))] })) }, Vec::new());
            let stop = queue_control(&control_send, Envelope { body: Some(envelope::Body::VideoControl(VideoControl { kind: VideoControlKind::Stop as i32 })) }, Vec::new());
            if !terminal_latency_failure { release?; stop?; }
            drop(input_send);
            drop(control_send);
            while let Some(writer) = writers.join_next().await {
                // The host releases input before delivering a terminal budget failure.
                // Preserve that reason even if its subsequent close rejects cleanup writes.
                if !terminal_latency_failure { writer.map_err(|error| error.to_string())??; }
            }
            Ok(end)
        }.await;
        if let Err(error) = &result {
            close_with_stream_error(&reader_connection, error);
        }
        receiver.frames.close();
        receiver.audio_events.close();
        result
    });
    let mut guard = ReaderGuard {
        connection,
        stop,
        task: Some(task),
    };
    let audio_connection = guard.connection.clone();
    let consumer_events = Arc::clone(&audio_events);
    let _audio_consumer = AudioConsumerThread {
        events: Arc::clone(&audio_events),
        thread: Some(
            std::thread::Builder::new()
                .name("audio-decode".to_owned())
                .spawn(move || {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let mut consume_audio = create_audio();
                        loop {
                            if let Some(event) =
                                consumer_events.pop_timeout(Duration::from_millis(10))
                            {
                                consume_audio(event).map_err(|error| error.to_string())?;
                            } else if consumer_events.is_closed() {
                                break;
                            }
                        }
                        Ok::<(), String>(())
                    }));
                    match result {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => close_with_stream_error(&audio_connection, &error),
                        Err(_) => {
                            close_with_stream_error(&audio_connection, "audio consumer panicked")
                        }
                    }
                })?,
        ),
    };
    let mut continuity = DecodeContinuity::default();
    let mut first = true;
    let mut last_progress = Instant::now() - Duration::from_secs(1);
    let mut reported_keyboard_leds = None;
    let mut digest_matcher = PayloadDigestMatcher::default();
    loop {
        if should_stop() {
            break;
        }
        let frame = frames.pop_timeout(Duration::from_millis(2));
        while let Some(event) = diagnostic_events.pop_timeout(Duration::ZERO) {
            match event {
                DiagnosticEvent::ReleasePointerCapture => {
                    progress(StreamProgress::ReleasePointerCapture)
                }
                DiagnosticEvent::Clock(estimate) => progress(StreamProgress::ClockOffset(estimate)),
                DiagnosticEvent::LatencyStatus(status) => {
                    progress(StreamProgress::LatencyStatus(status))
                }
                DiagnosticEvent::HostNetworkLink(link) => {
                    progress(StreamProgress::HostNetworkLink(link))
                }
                DiagnosticEvent::InputAck {
                    sequence,
                    player_sent_at_micros,
                    player_received_at_micros,
                    host_received_at_micros,
                    host_submitted_at_micros,
                    pointer_datagrams_received,
                    pointer_updates_applied,
                    pointer_updates_ignored,
                    mouse_reports_published,
                    keyboard_reports_published,
                    reliable_transitions_received,
                    reliable_transitions_applied,
                    reliable_transitions_rejected,
                    reliable_transitions_missing,
                    reliable_transitions_duplicate_or_late,
                    release_all_transitions,
                    pointer_missing_datagrams,
                    pointer_stale_generations,
                    pointer_duplicate_or_late,
                    pointer_mode_rejections,
                    pointer_relative_baselines,
                } => progress(StreamProgress::InputAcknowledged {
                    sequence,
                    player_sent_at_micros,
                    player_received_at_micros,
                    host_received_at_micros,
                    host_submitted_at_micros,
                    pointer_datagrams_received,
                    pointer_updates_applied,
                    pointer_updates_ignored,
                    mouse_reports_published,
                    keyboard_reports_published,
                    reliable_transitions_received,
                    reliable_transitions_applied,
                    reliable_transitions_rejected,
                    reliable_transitions_missing,
                    reliable_transitions_duplicate_or_late,
                    release_all_transitions,
                    pointer_missing_datagrams,
                    pointer_stale_generations,
                    pointer_duplicate_or_late,
                    pointer_mode_rejections,
                    pointer_relative_baselines,
                }),
                DiagnosticEvent::InputSent {
                    sequence,
                    occurred_at,
                    sent_at,
                    send_completed_at,
                    correlates_test_marker,
                } => progress(StreamProgress::InputSent {
                    sequence,
                    occurred_at,
                    sent_at,
                    send_completed_at,
                    correlates_test_marker,
                }),
            }
        }
        if let Some(payload_digests) = &payload_digests {
            while let Some(event) = payload_digests.pop_timeout(Duration::ZERO) {
                if let Some(sample) = digest_matcher.push(event) {
                    progress(StreamProgress::PayloadIntegrity(Box::new(sample)));
                }
            }
        }
        let snapshot = snapshot.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if snapshot.keyboard_leds != reported_keyboard_leds {
            if let Some(state) = snapshot.keyboard_leds {
                progress(StreamProgress::KeyboardLeds {
                    generation: state.generation,
                    sequence: state.sequence,
                    mask: state.mask,
                });
            }
            reported_keyboard_leds = snapshot.keyboard_leds;
        }
        if last_progress.elapsed() >= Duration::from_millis(250) {
            if let Some(frame) = snapshot.progress {
                progress(StreamProgress::ReceivingVideoPackets {
                    frame,
                    totals: snapshot.video,
                });
            }
            progress(StreamProgress::AudioTransport(snapshot.audio.clone()));
            if payload_digests.is_some() {
                progress(StreamProgress::PayloadIntegrityCounters(
                    digest_matcher.counters(),
                ));
                progress(StreamProgress::DiagnosticQueues(
                    crate::DiagnosticQueueSnapshot {
                        video_depth: frames.depth() as u64,
                        video_drops: frames.dropped(),
                        audio_depth: audio_events.depth() as u64,
                        audio_drops: audio_events.dropped(),
                        event_depth: diagnostic_events.depth() as u64,
                        event_drops: diagnostic_events.dropped(),
                        digest_depth: payload_digests
                            .as_ref()
                            .map_or(0, |queue| queue.depth() as u64),
                        digest_drops: payload_digests.as_ref().map_or(0, |queue| queue.dropped()),
                        keyframe_requests: keyframe_requests.load(Ordering::Relaxed),
                    },
                ));
            }
            last_progress = Instant::now();
        }
        if recover.swap(false, Ordering::AcqRel) {
            continuity.ready = false;
            request_keyframe.store(true, Ordering::Release);
        }
        if let Some(AssembledVideoFrame {
            frame,
            payload_sha256,
        }) = frame
        {
            if !continuity.accept(frame.sequence, frame.keyframe) {
                request_keyframe.store(true, Ordering::Release);
                continue;
            }
            if frame.keyframe {
                request_keyframe.store(false, Ordering::Release);
                if let Some(started) = keyframe_recovery_started
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .take()
                {
                    progress(StreamProgress::KeyframeRecovered {
                        duration: started.elapsed(),
                    });
                }
            }
            if first {
                progress(StreamProgress::FirstFrameAssembled {
                    target_bitrate_bits_per_second: frame.target_bitrate_bits_per_second,
                    estimated_capacity_bits_per_second: frame.estimated_capacity_bits_per_second,
                    soft_ceiling_bits_per_second: frame.soft_ceiling_bits_per_second,
                });
                first = false;
            }
            let assembled_at = Instant::now();
            let assembled_at_micros = u64::try_from(
                assembled_at
                    .saturating_duration_since(session_started)
                    .as_micros(),
            )
            .unwrap_or(u64::MAX);
            let keep_streaming = consume_video(
                frame,
                StreamTransportStatistics {
                    round_trip_time: snapshot.rtt,
                    assembly: snapshot.video,
                    assembled_at: Some(assembled_at),
                    assembled_at_micros,
                    assembly_duration: Duration::from_micros(
                        snapshot.video.last_completed_assembly_micros,
                    ),
                    assembled_payload_sha256: payload_sha256,
                },
            );
            let keep_streaming = match keep_streaming {
                Ok(keep_streaming) => keep_streaming,
                Err(error) => {
                    close_with_stream_error(&guard.connection, &error.to_string());
                    return Err(error);
                }
            };
            if !keep_streaming {
                break;
            }
        } else if frames.is_closed() || guard.task.as_ref().unwrap().is_finished() {
            break;
        }
    }
    if let Some(task) = digest_task {
        task.abort();
    }
    guard.stop.store(true, Ordering::Release);
    let result = tokio::time::timeout(Duration::from_secs(3), guard.task.as_mut().unwrap()).await;
    match result {
        Ok(result) => {
            guard.task.take();
            result
                .map_err(|_| "stream receiver panicked")?
                .map_err(Into::into)
        }
        Err(_) => Err("stream receiver shutdown timed out".into()),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StreamEnd {
    Stopped,
    ReconfigurationRequired(VideoReconfigurationCause),
    LatencyBudgetExceeded(rustconsole_protocol::latency::LatencyBudgetFailure),
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustconsole_protocol::wire::{InputTransition, KeyTransition, input_transition};

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn host_budget_failure_reaches_the_terminal_player_result() {
        let server = quinn::Endpoint::server(
            rustconsole_session::quic::ephemeral_server_config().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
        )
        .unwrap();
        let mut client = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        client
            .set_default_client_config(rustconsole_session::quic::opaque_client_config().unwrap());
        let connecting = client
            .connect(server.local_addr().unwrap(), "rustconsole.invalid")
            .unwrap();
        let (client_connection, server_connection) =
            tokio::join!(async { connecting.await.unwrap() }, async {
                server.accept().await.unwrap().await.unwrap()
            },);
        let (mut send, receive) = client_connection.open_bi().await.unwrap();
        send.write_all(&[0]).await.unwrap();
        let (mut host_send, mut host_receive) = server_connection.accept_bi().await.unwrap();
        host_receive.read_exact(&mut [0]).await.unwrap();
        let failure = rustconsole_protocol::latency::LatencyBudgetFailure {
            channel: rustconsole_protocol::latency::LatencyChannel::Video as i32,
            observed_delay_micros: 120_000,
            budget_micros: 80_000,
            absolute_limit_micros: 100_000,
            baseline_micros: 40_000,
            estimated: true,
        };
        let host = tokio::spawn(async move {
            write_envelope(
                &mut host_send,
                Envelope {
                    body: Some(envelope::Body::LatencyBudgetFailure(failure)),
                },
            )
            .await
            .unwrap();
            host_send.finish().unwrap();
            // Retain the connection until the player has read the terminal message.
            let _ = server_connection.closed().await;
        });
        let (input_sender, input) = crate::input_channel();
        let start = Instant::now();
        let result = receive_stream(ReceiveStreamParameters {
            connection: client_connection,
            control: (send, receive),
            input_stream: None,
            fps: 60,
            audio_enabled: false,
            host_pointer_release: false,
            network_status: false,
            video_resend: false,
            session_started: start,
            latency_measurements: crate::latency::LatencyMeasurements::default(),
            diagnostic_stream: None,
            should_stop: || start.elapsed() > Duration::from_secs(2),
            input,
            progress: |_| {},
            consumers: StreamConsumers {
                audio: || |_| Ok(()),
                video: |_, _| Ok(true),
            },
        })
        .await
        .unwrap();
        drop(input_sender);
        assert_eq!(result, StreamEnd::LatencyBudgetExceeded(failure));
        let message = crate::latency::budget_failure_message(failure);
        assert!(message.contains("video capture to presentation"));
        assert!(message.contains("120.0 ms (estimated)"));
        assert!(message.contains("minimum of 1 Mbit/s"));
        host.await.unwrap();
    }

    #[test]
    fn frames_failing_for_ten_seconds_with_none_complete_end_the_session() {
        let start = Instant::now();
        let mut watch = VideoDeliveryWatch::default();
        let ended = (1..=19_u64)
            .map(|half_second| {
                watch.undeliverable(
                    0,
                    half_second,
                    start + Duration::from_millis(half_second * 500),
                )
            })
            .collect::<Vec<_>>();
        assert!(ended.iter().all(|ended| !ended));
        assert!(watch.undeliverable(0, 21, start + Duration::from_millis(10_500)));
    }

    #[test]
    fn one_complete_frame_restarts_the_undeliverable_wait() {
        let start = Instant::now();
        let mut watch = VideoDeliveryWatch::default();
        assert!(!watch.undeliverable(0, 1, start));
        assert!(!watch.undeliverable(1, 2, start + Duration::from_secs(9)));
        assert!(!watch.undeliverable(1, 3, start + Duration::from_secs(12)));
    }

    #[test]
    fn a_host_sending_nothing_never_counts_as_an_undeliverable_link() {
        let start = Instant::now();
        let mut watch = VideoDeliveryWatch::default();
        assert!(!watch.undeliverable(5, 1, start));
        assert!(!watch.undeliverable(5, 1, start + Duration::from_secs(60)));
    }

    #[test]
    fn reliable_queue_preserves_key_transitions_and_rejects_overflow() {
        let (sender, mut receiver) = tokio::sync::mpsc::channel(2);
        for (sequence, pressed) in [(1, true), (2, false)] {
            queue_control(
                &sender,
                Envelope {
                    body: Some(envelope::Body::InputPack(InputPack {
                        transitions: vec![InputTransition {
                            generation: 1,
                            sequence,
                            action: Some(input_transition::Action::Key(KeyTransition {
                                hid_usage: 4,
                                pressed,
                            })),
                            player_sent_at_micros: 0,
                        }],
                    })),
                },
                Vec::new(),
            )
            .unwrap();
        }
        assert_eq!(sender.capacity(), 0);
        assert!(queue_control(&sender, Envelope { body: None }, Vec::new()).is_err());
        for (sequence, pressed) in [(1, true), (2, false)] {
            let message = receiver.try_recv().unwrap();
            let Some(envelope::Body::InputPack(pack)) = message.envelope.body else {
                panic!("input pack expected");
            };
            assert_eq!(pack.transitions[0].sequence, sequence);
            assert_eq!(
                pack.transitions[0].action,
                Some(input_transition::Action::Key(KeyTransition {
                    hid_usage: 4,
                    pressed
                }))
            );
        }
        drop(receiver);
        assert!(queue_control(&sender, Envelope { body: None }, Vec::new()).is_err());
    }

    fn video(sequence: u64) -> VideoFramePayload {
        VideoFramePayload {
            sequence,
            captured_at_micros: 1000,
            encoded_at_micros: 1100,
            packetized_at_micros: 1200,
            input_sequence: 0,
            keyframe: sequence == 0,
            target_bitrate_bits_per_second: 1_000_000,
            soft_ceiling_bits_per_second: None,
            estimated_capacity_bits_per_second: 2_000_000,
            payload: vec![42; 100],
        }
    }

    fn audio(generation: u64, sequence: u64) -> AudioPacket {
        AudioPacket {
            generation,
            sequence,
            captured_at_micros: 1_000 + sequence * 10_000,
            decoded_samples: 480,
            skip_start_samples: 0,
            skip_end_samples: 0,
            payload: vec![42],
        }
    }

    #[test]
    fn payload_digest_matcher_reports_identity_and_mismatch() {
        let local = local_payload_digest(MediaKind::Audio, 2, 3, b"payload", 20);
        let mut host = PayloadDigest {
            kind: MediaKind::Audio,
            generation: 2,
            sequence: 3,
            payload_size: local.payload_size,
            hashed_at_micros: 10,
            producer_hash_duration_micros: 10,
            boundary_hash_duration_micros: 11,
            producer_dropped_records: 12,
            boundary_matched: true,
            sha256: local.sha256,
            encode_started_at_micros: 1,
            encoded_at_micros: 2,
            worker_queued_at_micros: 3,
            service_received_at_micros: 4,
            packetized_at_micros: 5,
            captured_at_micros: 0,
            mirror_decode_micros: 6,
            quality_present: false,
            quality_presentation_timestamp: 0,
            source_readback_micros: 0,
            decoded_readback_micros: 0,
            scoring_micros: 0,
            readback_bytes: 0,
            luma_psnr_millidecibels: 0,
            luma_mean_absolute_error_ppm: 0,
            source_luma_change_ppm: 0,
            video_target_bitrate_bits_per_second: 0,
            video_delivered_goodput_bits_per_second: 0,
            video_soft_ceiling_bits_per_second: 0,
            video_bitrate_change_sequence: 0,
            video_bitrate_change_cause: 0,
            video_path_round_trip_micros: 0,
            video_path_congestion_window_bytes: 0,
            video_path_lost_packets: 0,
            packetization_completed_at_micros: 0,
            first_send_attempt_at_micros: 0,
            last_send_completed_at_micros: 0,
            capture_acquisition_micros: 0,
            cross_adapter_copy_micros: 0,
            color_conversion_micros: 0,
            encoder_call_micros: 0,
            audio_capture_buffer_frames: 0,
            audio_capture_discontinuities: 0,
            audio_invalid_capture_timestamps: 0,
            audio_device_reopens: 0,
            audio_encoder_resets: 0,
            audio_capture_queue_depth: 0,
            audio_capture_queue_capacity: 0,
            audio_capture_queue_drops: 0,
        };
        let mut matcher = PayloadDigestMatcher::default();
        assert!(
            matcher
                .push(PayloadDigestEvent::Host(Box::new(host)))
                .is_none()
        );
        let matched = matcher
            .push(PayloadDigestEvent::Local(local))
            .expect("matching sides should produce a sample");
        assert!(matched.matched);
        assert_eq!(matched.host_dropped_records, 12);
        host.sequence = 4;
        matcher.push(PayloadDigestEvent::Host(Box::new(host)));
        let mut changed = local;
        changed.sequence = 4;
        changed.sha256[0] ^= 1;
        assert!(
            !matcher
                .push(PayloadDigestEvent::Local(changed))
                .unwrap()
                .matched
        );
        assert_eq!(matcher.counters().pending_host_records, 0);
    }

    #[test]
    fn audio_playout_reorders_four_packets_before_release() {
        let now = Instant::now();
        let mut ordered = OrderedAudioPackets::default();
        assert!(ordered.push(audio(1, 2), now, 2, None).is_empty());
        assert!(ordered.push(audio(1, 0), now, 0, None).is_empty());
        assert!(ordered.push(audio(1, 3), now, 3, None).is_empty());
        let ready = ordered.push(audio(1, 1), now, 1, None);
        let sequences = ready
            .into_iter()
            .map(|event| match event {
                AudioPlaybackEvent::Packet { packet, .. } => packet.sequence,
                AudioPlaybackEvent::Missing { .. } => panic!("unexpected missing packet"),
            })
            .collect::<Vec<_>>();
        assert_eq!(sequences, [0, 1, 2, 3]);
    }

    #[test]
    fn audio_playout_reports_a_confirmed_gap_once() {
        let now = Instant::now();
        let mut ordered = OrderedAudioPackets::default();
        for sequence in [0, 2, 3, 4] {
            ordered.push(audio(1, sequence), now, sequence, None);
        }
        let ready = ordered.push(audio(1, 5), now, 5, None);
        assert!(matches!(
            ready.first(),
            Some(AudioPlaybackEvent::Missing {
                generation: 1,
                sequence: 1,
                captured_at_micros: 11_000,
                missing_packets: 1,
            })
        ));
        assert_eq!(ready.len(), 5);
    }

    #[test]
    fn audio_playout_generation_discards_old_pending_packets() {
        let now = Instant::now();
        let mut ordered = OrderedAudioPackets::default();
        ordered.push(audio(1, 8), now, 8, None);
        for sequence in 0..3 {
            assert!(
                ordered
                    .push(audio(2, sequence), now, sequence, None)
                    .is_empty()
            );
        }
        let ready = ordered.push(audio(2, 3), now, 3, None);
        assert!(ready.into_iter().all(|event| matches!(
            event,
            AudioPlaybackEvent::Packet {
                packet: AudioPacket { generation: 2, .. },
                ..
            }
        )));
    }

    #[test]
    fn stalled_video_consumer_does_not_block_audio_or_audio_failure_state() {
        let frames = Arc::new(MediaQueue::new(2));
        let snapshot = Arc::new(Mutex::new(Snapshot {
            audio: AudioTransportSnapshot {
                receive: AudioReceiveStatistics::default(),
                host: AudioStreamState::default(),
                video_queue_drops: 0,
                audio_queue_drops: 0,
            },
            video: VideoAssemblyStats::default(),
            progress: None,
            rtt: Duration::ZERO,
            keyboard_leds: None,
        }));
        let mut receiver = Receiver {
            started: Instant::now(),
            video: VideoFrameAssembler::new(120),
            next_missing_check: Instant::now(),
            audio: AudioAssembler::default(),
            audio_enabled: true,
            ordered_audio: OrderedAudioPackets::default(),
            audio_events: Arc::new(MediaQueue::new(AUDIO_QUEUE_PACKETS)),
            frames: Arc::clone(&frames),
            payload_digests: None,
            snapshot: Arc::clone(&snapshot),
            recover: Arc::new(AtomicBool::new(false)),
        };
        let now = Instant::now();
        for sequence in 0..3 {
            for data in
                rustconsole_session::video_datagram::packetize_video_frame(&video(sequence), 1200)
                    .unwrap()
            {
                receiver.datagram(&data, now, Duration::ZERO).unwrap();
            }
        }
        let packet = rustconsole_protocol::audio::AudioPacket {
            generation: 1,
            sequence: 0,
            captured_at_micros: 1000,
            decoded_samples: 480,
            skip_start_samples: 312,
            skip_end_samples: 0,
            payload: vec![9; 100],
        };
        for data in rustconsole_session::audio_datagram::packetize(&packet, 80)
            .unwrap()
            .into_iter()
            .rev()
        {
            receiver.datagram(&data, now, Duration::ZERO).unwrap();
        }
        receiver
            .datagram(b"RA broken", now, Duration::ZERO)
            .unwrap();
        receiver.state(AudioStreamState::new(
            1,
            AudioStatus::Failed,
            0,
            "test failure".into(),
        ));
        let stats = snapshot.lock().unwrap().clone();
        assert_eq!(stats.audio.receive.completed_packets, 1);
        assert_eq!(stats.audio.receive.malformed_fragments, 1);
        assert_eq!(stats.audio.host.status, AudioStatus::Failed as i32);
        assert_eq!(stats.audio.video_queue_drops, 1);
        assert_eq!(
            frames.pop_timeout(Duration::ZERO).unwrap().frame.sequence,
            1
        );
        assert_eq!(
            frames.pop_timeout(Duration::ZERO).unwrap().frame.sequence,
            2
        );
    }

    #[test]
    fn keyboard_led_receiver_requires_valid_monotonic_states() {
        let mut receiver = KeyboardLedReceiver::default();
        let state = |generation, sequence, mask| KeyboardLeds {
            generation,
            sequence,
            mask,
        };
        assert_eq!(
            receiver.push(state(9, 4, 0x07)).unwrap(),
            KeyboardLedSnapshot {
                generation: 9,
                sequence: 4,
                mask: 0x07,
            }
        );
        assert!(receiver.push(state(9, 6, 0)).is_err());
        assert!(receiver.push(state(8, 5, 0)).is_err());
        assert!(receiver.push(state(9, 5, 0x20)).is_err());
        assert!(receiver.push(state(10, 1, 0x10)).is_ok());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mixed_loopback_keeps_input_and_audio_independent_of_video() {
        use rustconsole_session::quic::{ephemeral_server_config, opaque_client_config};
        let server = quinn::Endpoint::server(
            ephemeral_server_config().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
        )
        .unwrap();
        let mut client = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        client.set_default_client_config(opaque_client_config().unwrap());
        let connecting = client
            .connect(server.local_addr().unwrap(), "rustconsole.invalid")
            .unwrap();
        let (client_connection, server_connection) =
            tokio::join!(async { connecting.await.unwrap() }, async {
                server.accept().await.unwrap().await.unwrap()
            },);
        let (mut client_send, client_receive) = client_connection.open_bi().await.unwrap();
        client_send.write_all(&[0]).await.unwrap();
        let mut client_input = client_connection.open_uni().await.unwrap();
        client_input
            .write_all(&rustconsole_protocol::input::STREAM_PREAMBLE)
            .await
            .unwrap();
        let (mut server_send, mut server_receive) = server_connection.accept_bi().await.unwrap();
        server_receive.read_exact(&mut [0]).await.unwrap();
        let sender = tokio::spawn(async move {
            let mut server_input = server_connection.accept_uni().await.unwrap();
            let mut input_preamble = [0; rustconsole_protocol::input::STREAM_PREAMBLE.len()];
            server_input.read_exact(&mut input_preamble).await.unwrap();
            assert_eq!(input_preamble, rustconsole_protocol::input::STREAM_PREAMBLE);
            let input =
                tokio::time::timeout(Duration::from_millis(500), read_envelope(&mut server_input))
                    .await
                    .unwrap()
                    .unwrap();
            assert!(matches!(
                input.body,
                Some(envelope::Body::InputPack(InputPack { transitions }))
                    if matches!(
                        transitions.as_slice(),
                        [InputTransition {
                            action: Some(input_transition::Action::Key(KeyTransition {
                                hid_usage: 4,
                                pressed: false,
                            })),
                            ..
                        }]
                    )
            ));
            let state =
                AudioStreamState::new(1, AudioStatus::Failed, 0, "audio-only test failure".into());
            let bytes = rustconsole_protocol::wire::encode_reliable_frame(&Envelope {
                body: Some(envelope::Body::AudioStreamState(state)),
            })
            .unwrap();
            server_send.write_all(&bytes[..2]).await.unwrap();
            let packet = rustconsole_protocol::audio::AudioPacket {
                generation: 1,
                sequence: 0,
                captured_at_micros: 1000,
                decoded_samples: 480,
                skip_start_samples: 312,
                skip_end_samples: 0,
                payload: vec![9; 100],
            };
            for data in rustconsole_session::audio_datagram::packetize(&packet, 80).unwrap() {
                server_connection
                    .send_datagram_wait(data.into())
                    .await
                    .unwrap();
            }
            server_connection
                .send_datagram_wait(b"RA invalid".to_vec().into())
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            server_send.write_all(&bytes[2..]).await.unwrap();
            write_envelope(
                &mut server_send,
                Envelope {
                    body: Some(envelope::Body::HostSessionControl(
                        rustconsole_protocol::wire::HostSessionControl {
                            kind: HostSessionControlKind::ReleasePointerCapture as i32,
                        },
                    )),
                },
            )
            .await
            .unwrap();
            for sequence in 0..2 {
                for data in rustconsole_session::video_datagram::packetize_video_frame(
                    &video(sequence),
                    1200,
                )
                .unwrap()
                {
                    server_connection
                        .send_datagram_wait(data.into())
                        .await
                        .unwrap();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
                if sequence == 0 {
                    let mut packet = packet.clone();
                    packet.sequence = 1;
                    for data in rustconsole_session::audio_datagram::packetize(&packet, 80).unwrap()
                    {
                        server_connection
                            .send_datagram_wait(data.into())
                            .await
                            .unwrap();
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            write_envelope(
                &mut server_send,
                Envelope {
                    body: Some(envelope::Body::VideoStreamState(
                        rustconsole_protocol::wire::VideoStreamState::reconfiguration_required(
                            VideoReconfigurationCause::Color,
                        ),
                    )),
                },
            )
            .await
            .unwrap();
            server_connection.closed().await;
        });
        let started = Instant::now();
        let mut count = 0;
        let latency_measurements = crate::latency::LatencyMeasurements::default();
        latency_measurements.set_clock(
            crate::ClockOffsetEstimate {
                offset_micros: 0,
                uncertainty_micros: 0,
            },
            started,
        );
        let audio_count = Arc::new(AtomicU64::new(0));
        let consumed_audio_count = Arc::clone(&audio_count);
        let video_audio_count = Arc::clone(&audio_count);
        let mut latest = None;
        let mut release_pointer_capture = false;
        let (input_tx, input) = crate::input_channel();
        let input_producer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            input_tx
                .send(TimedInputEvent {
                    event: InputEvent::Key {
                        hid_usage: 4,
                        pressed: false,
                    },
                    occurred_at: Instant::now(),
                })
                .await
                .unwrap();
            // Keep the input source alive until the receiver's reconfiguration shutdown.
            tokio::time::sleep(Duration::from_secs(1)).await;
        });
        let end = receive_stream(ReceiveStreamParameters {
            connection: client_connection,
            control: (client_send, client_receive),
            input_stream: Some(client_input),
            fps: 1,
            audio_enabled: true,
            host_pointer_release: true,
            network_status: false,
            video_resend: false,
            session_started: started,
            latency_measurements: latency_measurements.clone(),
            diagnostic_stream: None,
            should_stop: || started.elapsed() >= Duration::from_millis(550),
            input,
            progress: |event| match event {
                StreamProgress::AudioTransport(state) => latest = Some(state),
                StreamProgress::ReleasePointerCapture => release_pointer_capture = true,
                _ => {}
            },
            consumers: StreamConsumers {
                audio: move || {
                    move |_| {
                        consumed_audio_count.fetch_add(1, Ordering::Relaxed);
                        Ok(())
                    }
                },
                video: |frame: VideoFramePayload, transport: StreamTransportStatistics| {
                    let assembled_at = transport.assembled_at.expect(
                        "normal video reception must carry its timing anchor without diagnostics",
                    );
                    assert!(transport.assembled_payload_sha256.is_none());
                    let captured_at = crate::latency::capture_player_at(
                        latency_measurements.clock(Instant::now()).unwrap(),
                        frame.captured_at_micros,
                        transport.assembled_at_micros,
                        assembled_at,
                    );
                    assert!(captured_at.is_some());
                    // A simulated submission endpoint exercises the actual receiver
                    // timing path, without requiring a native decoder or display.
                    latency_measurements.video_presentation(
                        frame.captured_at_micros,
                        captured_at,
                        Instant::now(),
                        frame.target_bitrate_bits_per_second,
                        true,
                    );
                    count += 1;
                    if count == 1 {
                        let deadline = Instant::now() + Duration::from_millis(500);
                        while video_audio_count.load(Ordering::Relaxed) < 2
                            && Instant::now() < deadline
                        {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        assert_eq!(
                            video_audio_count.load(Ordering::Relaxed),
                            2,
                            "audio decoding must continue while video is blocked"
                        );
                    }
                    Ok(true)
                },
            },
        })
        .await
        .unwrap();
        sender.await.unwrap();
        input_producer.abort();
        let latest = latest.unwrap();
        assert_eq!(count, 2);
        let video_delay = latency_measurements
            .take_report(Instant::now())
            .video
            .expect("normal play must report video delay");
        assert!(video_delay.valid());
        assert!(video_delay.delay_micros > 0);
        assert_eq!(
            video_delay.samples, 1,
            "repeated captures must not add delay samples"
        );
        assert_eq!(audio_count.load(Ordering::Relaxed), 2);
        assert_eq!(latest.receive.completed_packets, 2);
        assert_eq!(latest.receive.malformed_fragments, 1);
        assert_eq!(latest.host.status, AudioStatus::Failed as i32);
        assert!(release_pointer_capture);
        assert_eq!(
            end,
            StreamEnd::ReconfigurationRequired(VideoReconfigurationCause::Color)
        );
    }
    #[test]
    fn dropped_video_requires_a_keyframe() {
        let mut state = DecodeContinuity::default();
        assert!(!state.accept(1, false));
        assert!(state.accept(2, true));
        assert!(state.accept(3, false));
        assert!(!state.accept(5, false));
        assert!(!state.accept(6, false));
        assert!(state.accept(7, true));
    }
}
