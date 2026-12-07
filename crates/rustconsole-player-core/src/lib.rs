//! Platform-neutral player session orchestration.

mod input_pipeline;
pub mod latency;
mod playback;
pub mod process_protocol;
pub use input_pipeline::encode_reliable_input;
pub use playback::{
    AudioDecodeAction, AudioDecodePlanner, AudioPlaybackDecision, AudioPlaybackQueue,
    AudioPlaybackQueueSnapshot, DecodedAudioEvent, DecodedAudioSamples, EncodedAudioDecodeInput,
    LatestVideoQueue, VideoPlaybackClock,
};
pub use rustconsole_protocol::display::{
    AdapterId, Display, DisplayId, DisplayInventory, DisplaySelection, GraphicsAdapter,
};
mod stream_receiver;
pub use stream_receiver::{AudioPlaybackEvent, AudioTransportSnapshot, StreamEnd};

use rustconsole_protocol::InputEvent;
use rustconsole_protocol::wire::{
    Av1Capability, Av1CapabilityOffer, Av1Mode, Av1ViewerSettings, ChromaSubsampling, Envelope,
    SelectedAv1Configuration, SessionAvailabilityProbe, VideoBitDepth, envelope,
};
pub use rustconsole_protocol::wire::{HostFirewallStatus, HostOperatingSystem};
use rustconsole_protocol::{
    Av1Capability as DomainCapability, Av1ViewerSettings as DomainSettings,
    ChromaSubsampling as DomainChroma, VideoBitDepth as DomainDepth, negotiate_av1_configuration,
};
pub use rustconsole_session::authentication::{HostIdentity, SessionIdentity};
pub use rustconsole_session::video_datagram::VideoFramePayload;
use rustconsole_session::video_datagram::{FrameAssemblyProgress, VideoAssemblyStats};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

pub use rustconsole_session::statistics::{ClockOffsetEstimate, Distribution, DistributionSamples};

pub const LAN_DISCOVERY_TIMEOUT: Duration = Duration::from_millis(750);
pub const ROUTED_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(2);
pub const MAX_CONCURRENT_DISCOVERY_PROBES: usize = 32;
pub const MAX_CONCURRENT_LAN_PROBES: usize = 24;
pub const MAX_CONCURRENT_ROUTED_PROBES: usize =
    MAX_CONCURRENT_DISCOVERY_PROBES - MAX_CONCURRENT_LAN_PROBES;
const BANDWIDTH_PROBE_VERSION: u32 = rustconsole_session::bandwidth_probe::VERSION;
const CLOSE_DELIVERY_TIME: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DiscoveryProgress {
    pub lan_completed: usize,
    pub lan_total: usize,
    pub tailscale_completed: usize,
    pub tailscale_total: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscoveredEndpoint {
    pub source: rustconsole_discovery::DiscoverySource,
    pub source_name: Option<String>,
    pub address: SocketAddr,
    pub host_identity: HostIdentity,
    pub display_name: Option<String>,
    pub operating_system: HostOperatingSystem,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DiscoveryUpdate {
    Progress(DiscoveryProgress),
    Endpoint(DiscoveredEndpoint),
}

struct CompletedDiscoveryProbe {
    source: rustconsole_discovery::DiscoverySource,
    endpoint: Option<DiscoveredEndpoint>,
}

pub fn discover_candidates(
    candidates: Vec<rustconsole_discovery::HostCandidate>,
) -> Result<Vec<DiscoveredEndpoint>, Box<dyn std::error::Error>> {
    discover_candidates_with_progress(candidates, |_| {})
}

pub fn discover_candidates_with_progress(
    candidates: Vec<rustconsole_discovery::HostCandidate>,
    mut on_progress: impl FnMut(DiscoveryProgress),
) -> Result<Vec<DiscoveredEndpoint>, Box<dyn std::error::Error>> {
    discover_candidates_with_updates(candidates, |update| {
        if let DiscoveryUpdate::Progress(progress) = update {
            on_progress(progress);
        }
    })
}

pub fn discover_candidates_with_updates(
    candidates: Vec<rustconsole_discovery::HostCandidate>,
    mut on_update: impl FnMut(DiscoveryUpdate),
) -> Result<Vec<DiscoveredEndpoint>, Box<dyn std::error::Error>> {
    let candidates = rustconsole_discovery::merge_candidates(candidates);
    let (lan, routed): (Vec<_>, Vec<_>) = candidates
        .into_iter()
        .partition(|candidate| candidate.source == rustconsole_discovery::DiscoverySource::Lan);
    let mut progress = DiscoveryProgress {
        lan_total: address_count(&lan),
        tailscale_total: routed
            .iter()
            .filter(|candidate| {
                candidate.source == rustconsole_discovery::DiscoverySource::Tailscale
            })
            .map(|candidate| candidate.addresses.len())
            .sum(),
        ..DiscoveryProgress::default()
    };
    on_update(DiscoveryUpdate::Progress(progress));
    let progress_events = address_count(&lan) + address_count(&routed);
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async move {
        let (progress_tx, mut progress_rx) = tokio::sync::mpsc::unbounded_channel();
        let collect_updates = async {
            let mut discovered = Vec::new();
            for _ in 0..progress_events {
                let Some(completed) = progress_rx.recv().await else {
                    break;
                };
                record_discovery_probe(completed, &mut progress, &mut discovered, &mut on_update);
            }
            discovered
        };
        let (lan, routed, mut discovered) = tokio::join!(
            probe_candidates(lan, MAX_CONCURRENT_LAN_PROBES, progress_tx.clone()),
            probe_candidates(routed, MAX_CONCURRENT_ROUTED_PROBES, progress_tx),
            collect_updates,
        );
        lan?;
        routed?;
        discovered
            .sort_by_key(|endpoint| (discovery_source_priority(endpoint.source), endpoint.address));
        Ok(discovered)
    })
}

fn address_count(candidates: &[rustconsole_discovery::HostCandidate]) -> usize {
    candidates
        .iter()
        .flat_map(|candidate| &candidate.addresses)
        .count()
}

async fn probe_candidates(
    candidates: Vec<rustconsole_discovery::HostCandidate>,
    limit: usize,
    progress: tokio::sync::mpsc::UnboundedSender<CompletedDiscoveryProbe>,
) -> Result<(), Box<dyn std::error::Error>> {
    let work = candidates
        .into_iter()
        .flat_map(|candidate| {
            candidate
                .addresses
                .into_iter()
                .map(move |address| (candidate.source, candidate.display_name.clone(), address))
        })
        .collect::<Vec<_>>();
    for batch in work.chunks(limit) {
        let mut ipv4 = quinn::Endpoint::client("0.0.0.0:0".parse()?)?;
        ipv4.set_default_client_config(rustconsole_session::quic::opaque_client_config()?);
        let ipv6 = if batch.iter().any(|(_, _, address)| address.is_ipv6()) {
            let mut endpoint = quinn::Endpoint::client("[::]:0".parse()?)?;
            endpoint.set_default_client_config(rustconsole_session::quic::opaque_client_config()?);
            Some(endpoint)
        } else {
            None
        };
        let mut probes = tokio::task::JoinSet::new();
        for (source, source_name, address) in batch {
            let endpoint = if address.is_ipv4() {
                ipv4.clone()
            } else {
                ipv6.as_ref().expect("IPv6 endpoint was requested").clone()
            };
            let progress = progress.clone();
            let source_name = source_name.clone();
            let source = *source;
            let address = *address;
            probes.spawn(async move {
                let discovered = async {
                    let wait = if source == rustconsole_discovery::DiscoverySource::Lan {
                        LAN_DISCOVERY_TIMEOUT
                    } else {
                        ROUTED_DISCOVERY_TIMEOUT
                    };
                    let host = rustconsole_session::quic::discover_host(&endpoint, address, wait)
                        .await
                        .ok()?;
                    Some(DiscoveredEndpoint {
                        source,
                        source_name,
                        address,
                        host_identity: host.host_identity,
                        display_name: host.display_name,
                        operating_system: host.operating_system,
                    })
                }
                .await;
                let _ = progress.send(CompletedDiscoveryProbe {
                    source,
                    endpoint: discovered,
                });
            });
        }
        while probes.join_next().await.is_some() {}
        ipv4.close(0_u32.into(), b"discovery batch complete");
        if let Some(ipv6) = ipv6 {
            ipv6.close(0_u32.into(), b"discovery batch complete");
        }
    }
    drop(progress);
    Ok(())
}

fn record_discovery_probe(
    completed: CompletedDiscoveryProbe,
    progress: &mut DiscoveryProgress,
    discovered: &mut Vec<DiscoveredEndpoint>,
    on_update: &mut impl FnMut(DiscoveryUpdate),
) {
    if let Some(endpoint) = completed.endpoint {
        on_update(DiscoveryUpdate::Endpoint(endpoint.clone()));
        discovered.push(endpoint);
    }
    match completed.source {
        rustconsole_discovery::DiscoverySource::Lan => progress.lan_completed += 1,
        rustconsole_discovery::DiscoverySource::Tailscale => progress.tailscale_completed += 1,
        rustconsole_discovery::DiscoverySource::Manual => {}
    }
    on_update(DiscoveryUpdate::Progress(*progress));
}

const fn discovery_source_priority(source: rustconsole_discovery::DiscoverySource) -> u8 {
    match source {
        rustconsole_discovery::DiscoverySource::Manual => 0,
        rustconsole_discovery::DiscoverySource::Lan => 1,
        rustconsole_discovery::DiscoverySource::Tailscale => 2,
    }
}

fn client_endpoint(address: SocketAddr) -> Result<quinn::Endpoint, Box<dyn std::error::Error>> {
    let bind_address = if address.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let mut endpoint = rustconsole_session::quic::client_endpoint(bind_address.parse()?)?;
    endpoint.set_default_client_config(rustconsole_session::quic::opaque_client_config()?);
    Ok(endpoint)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostAvailability {
    Available,
    Busy,
    DesktopSessionUnavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VbCableAvailability {
    Unspecified,
    Ready,
    Unavailable,
    CheckFailed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostProbeResult {
    pub host_identity: HostIdentity,
    pub display_name: Option<String>,
    pub operating_system: HostOperatingSystem,
    pub firewall_status: HostFirewallStatus,
    pub availability: HostAvailability,
    pub vb_cable: VbCableAvailability,
}

fn vb_cable_availability(status: i32) -> Result<VbCableAvailability, &'static str> {
    match rustconsole_protocol::wire::VbCableStatus::try_from(status) {
        Ok(rustconsole_protocol::wire::VbCableStatus::Unspecified) => {
            Ok(VbCableAvailability::Unspecified)
        }
        Ok(rustconsole_protocol::wire::VbCableStatus::Ready) => Ok(VbCableAvailability::Ready),
        Ok(rustconsole_protocol::wire::VbCableStatus::Unavailable) => {
            Ok(VbCableAvailability::Unavailable)
        }
        Ok(rustconsole_protocol::wire::VbCableStatus::CheckFailed) => {
            Ok(VbCableAvailability::CheckFailed)
        }
        Err(_) => Err("host returned an unknown VB-CABLE status"),
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StreamProgress {
    LatencyStatus(rustconsole_protocol::latency::LatencyControlStatus),
    AudioTransport(AudioTransportSnapshot),
    PointerCaptureAvailable(bool),
    ReleasePointerCapture,
    KeyboardLeds {
        generation: u64,
        sequence: u64,
        mask: u8,
    },
    NegotiatingVideo,
    MeasuringConnection,
    VideoNegotiated(rustconsole_protocol::NegotiatedAv1Configuration),
    WaitingForVideoPackets,
    ReceivingVideoPackets {
        frame: FrameAssemblyProgress,
        totals: VideoAssemblyStats,
    },
    FirstFrameAssembled {
        target_bitrate_bits_per_second: u64,
        estimated_capacity_bits_per_second: u64,
        soft_ceiling_bits_per_second: Option<u64>,
    },
    ClockOffset(ClockOffsetEstimate),
    HostNetworkLink(rustconsole_protocol::wire::PhysicalLinkKind),
    InputSent {
        sequence: u64,
        occurred_at: std::time::Instant,
        sent_at: std::time::Instant,
        send_completed_at: std::time::Instant,
        correlates_test_marker: bool,
    },
    InputAcknowledged {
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
    PayloadIntegrity(Box<PayloadIntegritySample>),
    PayloadIntegrityCounters(PayloadIntegrityCounters),
    DiagnosticQueues(DiagnosticQueueSnapshot),
    KeyframeRecovered {
        duration: std::time::Duration,
    },
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DiagnosticQueueSnapshot {
    pub video_depth: u64,
    pub video_drops: u64,
    pub audio_depth: u64,
    pub audio_drops: u64,
    pub event_depth: u64,
    pub event_drops: u64,
    pub digest_depth: u64,
    pub digest_drops: u64,
    pub keyframe_requests: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PayloadIntegritySample {
    pub kind: rustconsole_protocol::diagnostics::MediaKind,
    pub generation: u64,
    pub sequence: u64,
    pub payload_size: u64,
    pub matched: bool,
    pub producer_hash_duration_micros: u64,
    pub host_hash_duration_micros: u64,
    pub player_hash_duration_micros: u64,
    pub host_dropped_records: u64,
    pub worker_to_service_matched: bool,
    pub encode_started_at_micros: u64,
    pub encoded_at_micros: u64,
    pub worker_queued_at_micros: u64,
    pub service_received_at_micros: u64,
    pub packetized_at_micros: u64,
    pub assembled_at_micros: u64,
    pub captured_at_micros: u64,
    pub mirror_decode_micros: u64,
    pub quality_present: bool,
    pub quality_presentation_timestamp: i64,
    pub source_readback_micros: u64,
    pub decoded_readback_micros: u64,
    pub scoring_micros: u64,
    pub readback_bytes: u64,
    pub luma_psnr_millidecibels: u64,
    pub luma_mean_absolute_error_ppm: u64,
    pub source_luma_change_ppm: u64,
    pub video_target_bitrate_bits_per_second: u64,
    pub video_delivered_goodput_bits_per_second: u64,
    pub video_soft_ceiling_bits_per_second: u64,
    pub video_bitrate_change_sequence: u64,
    pub video_bitrate_change_cause: u64,
    pub video_path_round_trip_micros: u64,
    pub video_path_congestion_window_bytes: u64,
    pub video_path_lost_packets: u64,
    pub packetization_completed_at_micros: u64,
    pub first_send_attempt_at_micros: u64,
    pub last_send_completed_at_micros: u64,
    pub capture_acquisition_micros: u64,
    pub cross_adapter_copy_micros: u64,
    pub color_conversion_micros: u64,
    pub encoder_call_micros: u64,
    pub audio_capture_buffer_frames: u64,
    pub audio_capture_discontinuities: u64,
    pub audio_invalid_capture_timestamps: u64,
    pub audio_device_reopens: u64,
    pub audio_encoder_resets: u64,
    pub audio_capture_queue_depth: u64,
    pub audio_capture_queue_capacity: u64,
    pub audio_capture_queue_drops: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PayloadIntegrityCounters {
    pub pending_host_records: u64,
    pub pending_player_payloads: u64,
    pub duplicate_host_records: u64,
    pub duplicate_player_payloads: u64,
    pub unmatched_host_records: u64,
    pub unmatched_player_payloads: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct TimedInputEvent {
    pub event: InputEvent,
    pub occurred_at: std::time::Instant,
}

pub type InputSender = tokio::sync::mpsc::Sender<TimedInputEvent>;
pub type InputReceiver = tokio::sync::mpsc::Receiver<TimedInputEvent>;

pub fn input_channel() -> (InputSender, InputReceiver) {
    tokio::sync::mpsc::channel(1024)
}

pub struct StreamConsumers<Audio, Video> {
    pub audio: Audio,
    pub video: Video,
}

pub struct StreamHostParameters<PasswordFor, Authenticated, Progress, Stop, Audio, Video> {
    pub display: Option<rustconsole_protocol::display::DisplayId>,
    pub address: SocketAddr,
    pub password_for: PasswordFor,
    pub on_authenticated: Authenticated,
    pub on_progress: Progress,
    pub full_diagnostics: bool,
    pub maximum_delay_micros: u64,
    pub latency_measurements: latency::LatencyMeasurements,
    pub video: (Vec<DomainCapability>, DomainSettings),
    pub should_stop: Stop,
    pub input: InputReceiver,
    pub consumers: StreamConsumers<Audio, Video>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StreamHostResult {
    pub identity: SessionIdentity,
    pub end: stream_receiver::StreamEnd,
}

pub fn authenticate_host(
    address: SocketAddr,
    password: Vec<u8>,
) -> Result<SessionIdentity, Box<dyn std::error::Error>> {
    authenticate_host_with(address, move |_| Some(password))
}

pub fn authenticate_host_with(
    address: SocketAddr,
    password_for: impl FnOnce(HostIdentity) -> Option<Vec<u8>>,
) -> Result<SessionIdentity, Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async move {
        let endpoint = client_endpoint(address)?;
        let authenticated = rustconsole_session::quic::connect_and_authenticate_with(
            &endpoint,
            address,
            password_for,
        )
        .await?;
        Ok(authenticated.session_identity)
    })
}

pub fn discover_displays_with(
    address: SocketAddr,
    password_for: impl FnOnce(HostIdentity) -> Option<Vec<u8>>,
) -> Result<rustconsole_protocol::display::DisplayInventory, Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async move {
        tokio::time::timeout(Duration::from_secs(10), async move {
            let endpoint = client_endpoint(address)?;
            let authenticated = rustconsole_session::quic::connect_and_authenticate_with(
                &endpoint,
                address,
                password_for,
            )
            .await?;
            let (mut send, mut receive) = authenticated.connection.open_bi().await?;
            rustconsole_session::quic::write_envelope(
                &mut send,
                Envelope {
                    body: Some(envelope::Body::DisplayCatalogRequest(
                        rustconsole_protocol::wire::DisplayCatalogRequest {},
                    )),
                },
            )
            .await?;
            send.finish()?;
            let response = rustconsole_session::quic::read_envelope(&mut receive).await?;
            let Some(envelope::Body::DisplayCatalog(catalog)) = response.body else {
                return Err(
                    "host does not support display discovery or returned an invalid catalog".into(),
                );
            };
            let inventory = rustconsole_protocol::display::DisplayInventory::try_from(catalog)?;
            authenticated
                .connection
                .close(0_u32.into(), b"display discovery complete");
            Ok(inventory)
        })
        .await
        .map_err(|_| "display discovery timed out")?
    })
}

pub fn probe_host(
    address: SocketAddr,
    password: Vec<u8>,
) -> Result<HostProbeResult, Box<dyn std::error::Error>> {
    probe_host_with(address, move |_| Some(password))
}

pub fn probe_host_with(
    address: SocketAddr,
    password_for: impl FnOnce(HostIdentity) -> Option<Vec<u8>>,
) -> Result<HostProbeResult, Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async move {
        let endpoint = client_endpoint(address)?;
        let authenticated = rustconsole_session::quic::connect_and_authenticate_with(
            &endpoint,
            address,
            password_for,
        )
        .await?;
        let (mut send, mut receive) = authenticated.connection.open_bi().await?;
        rustconsole_session::quic::write_envelope(
            &mut send,
            Envelope {
                body: Some(envelope::Body::SessionAvailabilityProbe(
                    SessionAvailabilityProbe {},
                )),
            },
        )
        .await?;
        send.finish()?;
        let (availability, vb_cable, firewall_status) = match rustconsole_session::quic::read_envelope(&mut receive)
            .await?
            .body
        {
            Some(envelope::Body::SessionAvailabilityResult(result)) => {
                let availability = match rustconsole_protocol::wire::SessionAvailability::try_from(
                    result.availability,
                )? {
                    rustconsole_protocol::wire::SessionAvailability::Available => {
                        HostAvailability::Available
                    }
                    rustconsole_protocol::wire::SessionAvailability::Busy => HostAvailability::Busy,
                    rustconsole_protocol::wire::SessionAvailability::DesktopSessionUnavailable => {
                        HostAvailability::DesktopSessionUnavailable
                    }
                    rustconsole_protocol::wire::SessionAvailability::Unspecified => {
                        return Err("host returned an unspecified session availability".into());
                    }
                };
                let vb_cable = vb_cable_availability(result.vb_cable_status)?;
                let firewall_status = HostFirewallStatus::try_from(result.firewall_status)
                    .unwrap_or(HostFirewallStatus::Unknown);
                (availability, vb_cable, firewall_status)
            }
            _ => return Err("host returned an invalid session availability response".into()),
        };
        authenticated
            .connection
            .close(0_u32.into(), b"probe complete");
        Ok(HostProbeResult {
            host_identity: authenticated.host_identity,
            display_name: authenticated.display_name,
            operating_system: authenticated.operating_system,
            firewall_status,
            availability,
            vb_cable,
        })
    })
}

pub fn stream_host<PasswordFor, Authenticated, Progress, Stop, Audio, AudioConsumer, Video>(
    parameters: StreamHostParameters<PasswordFor, Authenticated, Progress, Stop, Audio, Video>,
) -> Result<StreamHostResult, Box<dyn std::error::Error>>
where
    PasswordFor: FnOnce(HostIdentity) -> Option<Vec<u8>>,
    Authenticated: FnOnce(HostIdentity) -> Result<(), Box<dyn std::error::Error>>,
    Progress: FnMut(StreamProgress),
    Stop: Fn() -> bool,
    Audio: FnOnce() -> AudioConsumer + Send + 'static,
    AudioConsumer: FnMut(AudioPlaybackEvent) -> Result<(), Box<dyn std::error::Error>>,
    Video: FnMut(
        VideoFramePayload,
        StreamTransportStatistics,
    ) -> Result<bool, Box<dyn std::error::Error>>,
{
    let StreamHostParameters {
        display,
        address,
        password_for,
        on_authenticated,
        mut on_progress,
        full_diagnostics,
        maximum_delay_micros,
        latency_measurements,
        video,
        should_stop,
        input,
        consumers,
    } = parameters;
    let (decoder_capabilities, settings) = video;
    if !rustconsole_protocol::latency::valid_maximum_delay(maximum_delay_micros) {
        return Err("maximum delay must be positive".into());
    }
    let StreamConsumers {
        audio: consume_audio,
        video: consume_video,
    } = consumers;
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async move {
        let endpoint = client_endpoint(address)?;
        let authenticated = rustconsole_session::quic::connect_and_authenticate_with(
            &endpoint,
            address,
            password_for,
        )
        .await?;
        let identity = authenticated.session_identity;
        on_authenticated(authenticated.host_identity)?;
        on_progress(StreamProgress::NegotiatingVideo);
        let connection = authenticated.connection;
        macro_rules! session_try {
            ($stage:literal, $result:expr) => {
                match $result {
                    Ok(value) => value,
                    Err(error) => {
                        let error = format!(concat!($stage, ": {}"), error);
                        stream_receiver::close_with_stream_error(&connection, &error);
                        return Err(error.into());
                    }
                }
            };
        }
        let (mut send, mut receive) =
            session_try!("opening AV1 negotiation stream", connection.open_bi().await);
        session_try!(
            "sending player AV1 capability offer",
            rustconsole_session::quic::write_envelope(
                &mut send,
                Envelope {
                    body: Some(envelope::Body::Av1CapabilityOffer(Av1CapabilityOffer {
                        display_id: display.as_ref().map(|id| id.as_str().to_owned()),
                        dedicated_input_stream: true,
                        video_datagram_version:
                            rustconsole_session::video_datagram::VIDEO_DATAGRAM_VERSION,
                        bandwidth_probe_version: BANDWIDTH_PROBE_VERSION,
                        network_status_version: 1,
                        video_resend_version: 1,
                        host_pointer_release: true,
                        full_diagnostics,
                        audio_transport: Some(
                            rustconsole_protocol::wire::AudioConfiguration::INITIAL
                        ),
                        encoder_capabilities: Vec::new(),
                        decoder_capabilities: decoder_capabilities
                            .iter()
                            .copied()
                            .map(wire_capability)
                            .collect(),
                        viewer_settings: Some({
                            let mut value = wire_settings(&settings);
                            value.maximum_delay_micros = maximum_delay_micros;
                            value
                        }),
                    })),
                },
            )
            .await
        );
        let audio_transport;
        let dedicated_input_stream;
        let host_pointer_release;
        let video_datagram_version;
        let bandwidth_probe_version;
        let network_status_version;
        let video_resend_version;
        let host_offer = session_try!(
            "reading host AV1 capability offer",
            rustconsole_session::quic::read_envelope(&mut receive).await
        );
        let host_capabilities = match host_offer.body {
            Some(envelope::Body::Av1CapabilityOffer(offer))
                if offer.decoder_capabilities.is_empty() && offer.viewer_settings.is_none() =>
            {
                if offer.display_id.as_deref() != display.as_ref().map(|id| id.as_str()) {
                    return Err("host did not confirm the requested display".into());
                }
                host_pointer_release = offer.host_pointer_release;
                dedicated_input_stream = offer.dedicated_input_stream;
                video_datagram_version = if offer.video_datagram_version == 0 {
                    rustconsole_session::video_datagram::LEGACY_VIDEO_DATAGRAM_VERSION
                } else {
                    offer.video_datagram_version
                };
                bandwidth_probe_version = offer.bandwidth_probe_version;
                network_status_version = offer.network_status_version.min(1);
                video_resend_version = offer.video_resend_version.min(1);
                if bandwidth_probe_version != BANDWIDTH_PROBE_VERSION {
                    return Err("host does not support the required startup bandwidth probe".into());
                }
                if video_datagram_version
                    != rustconsole_session::video_datagram::LEGACY_VIDEO_DATAGRAM_VERSION
                    && video_datagram_version
                        != rustconsole_session::video_datagram::VIDEO_DATAGRAM_VERSION
                {
                    return Err("host selected an unsupported video datagram version".into());
                }
                audio_transport = offer
                    .audio_transport
                    .filter(|configuration| configuration.supported());
                session_try!(
                    "parsing host AV1 capabilities",
                    offer
                        .encoder_capabilities
                        .iter()
                        .map(domain_capability)
                        .collect::<Result<Vec<_>, _>>()
                )
            }
            _ => {
                let error = "host sent an invalid AV1 capability offer";
                stream_receiver::close_with_stream_error(&connection, error);
                return Err(error.into());
            }
        };
        let selected = session_try!(
            "selecting AV1 configuration",
            negotiate_av1_configuration(&host_capabilities, &decoder_capabilities, &settings)
        );
        let mut selected_wire = wire_selected(selected);
        selected_wire.audio_transport = audio_transport;
        selected_wire.full_diagnostics = full_diagnostics;
        selected_wire.host_pointer_release = host_pointer_release;
        selected_wire.dedicated_input_stream = dedicated_input_stream;
        selected_wire.video_datagram_version = video_datagram_version;
        selected_wire.bandwidth_probe_version = bandwidth_probe_version;
        selected_wire.network_status_version = network_status_version;
        selected_wire.video_resend_version = video_resend_version;
        selected_wire.maximum_delay_micros = maximum_delay_micros;
        session_try!(
            "sending player AV1 selection",
            rustconsole_session::quic::write_envelope(
                &mut send,
                Envelope {
                    body: Some(envelope::Body::SelectedAv1Configuration(selected_wire)),
                },
            )
            .await
        );
        let host_selection = session_try!(
            "reading host AV1 selection",
            rustconsole_session::quic::read_envelope(&mut receive).await
        );
        match host_selection.body {
            Some(envelope::Body::SelectedAv1Configuration(mut peer)) => {
                if peer.video_datagram_version == 0 {
                    peer.video_datagram_version =
                        rustconsole_session::video_datagram::LEGACY_VIDEO_DATAGRAM_VERSION;
                }
                if peer != selected_wire {
                    let error = "host selected a different AV1 configuration";
                    stream_receiver::close_with_stream_error(&connection, error);
                    return Err(error.into());
                }
            }
            _ => {
                let error = "host selected a different AV1 configuration";
                stream_receiver::close_with_stream_error(&connection, error);
                return Err(error.into());
            }
        }
        on_progress(StreamProgress::MeasuringConnection);
        let session_started = Instant::now();
        let (_, clock) = session_try!(
            "measuring startup latency",
            rustconsole_session::latency_probe::player(&mut send, &mut receive, session_started)
                .await
        );
        latency_measurements.set_clock(clock, Instant::now());
        on_progress(StreamProgress::ClockOffset(clock));
        session_try!(
            "measuring startup bandwidth",
            rustconsole_session::bandwidth_probe::receive(&connection, &mut send, &mut receive)
                .await
        );
        // Measure again after the loaded test without replacing the unloaded baseline.
        let (_, clock) = session_try!(
            "settling startup bandwidth queues",
            rustconsole_session::latency_probe::player(&mut send, &mut receive, session_started)
                .await
        );
        latency_measurements.set_clock(clock, Instant::now());
        on_progress(StreamProgress::ClockOffset(clock));
        on_progress(StreamProgress::PointerCaptureAvailable(
            host_pointer_release,
        ));
        on_progress(StreamProgress::VideoNegotiated(selected));
        on_progress(StreamProgress::WaitingForVideoPackets);
        let input_stream = if dedicated_input_stream {
            let mut input = session_try!(
                "opening dedicated input stream",
                connection.open_uni().await
            );
            session_try!(
                "sending dedicated input stream preamble",
                input
                    .write_all(&rustconsole_protocol::input::STREAM_PREAMBLE)
                    .await
            );
            Some(input)
        } else {
            None
        };
        let diagnostic_stream = if full_diagnostics {
            let stream = session_try!(
                "waiting for host diagnostic stream",
                tokio::time::timeout(Duration::from_secs(10), connection.accept_uni())
                    .await
                    .map_err(|_| "timed out")
            );
            Some(session_try!("accepting host diagnostic stream", stream))
        } else {
            None
        };

        let received = stream_receiver::receive_stream(stream_receiver::ReceiveStreamParameters {
            connection: connection.clone(),
            control: (send, receive),
            input_stream,
            fps: selected.frames_per_second,
            audio_enabled: audio_transport.is_some(),
            host_pointer_release,
            network_status: network_status_version != 0,
            video_resend: video_resend_version != 0,
            session_started,
            latency_measurements,
            diagnostic_stream,
            should_stop,
            input,
            progress: on_progress,
            consumers: StreamConsumers {
                audio: consume_audio,
                video: consume_video,
            },
        })
        .await;
        // A process that exits now never sends the close, and the host then keeps the stream
        // slot and turns away reconnects until its idle timeout.
        let _ = tokio::time::timeout(CLOSE_DELIVERY_TIME, endpoint.wait_idle()).await;
        let end = session_try!("receiving stream", received);
        Ok(StreamHostResult { identity, end })
    })
}

#[derive(Clone, Copy, Debug)]
pub struct StreamTransportStatistics {
    pub round_trip_time: Duration,
    pub assembly: VideoAssemblyStats,
    pub assembled_at: Option<Instant>,
    pub assembled_at_micros: u64,
    pub assembly_duration: Duration,
    pub assembled_payload_sha256: Option<[u8; 32]>,
}

#[derive(Clone, Copy, Debug)]
pub struct VideoStreamSample {
    pub sequence: u64,
    pub keyframe: bool,
    pub encoded_frame_bytes: usize,
    pub target_bitrate_bits_per_second: u64,
    pub estimated_capacity_bits_per_second: u64,
    pub soft_ceiling_bits_per_second: Option<u64>,
    pub round_trip_time: Duration,
    pub received_chunks: u64,
    pub lost_chunks: u64,
    pub late_chunks: u64,
    pub assembly_overflows: u64,
    pub completed_frames: u64,
    pub incomplete_frames: u64,
    pub frame_arrival_bits_per_second: u64,
}

impl VideoStreamSample {
    #[must_use]
    pub fn from_frame(frame: &VideoFramePayload, transport: StreamTransportStatistics) -> Self {
        Self {
            sequence: frame.sequence,
            keyframe: frame.keyframe,
            encoded_frame_bytes: frame.payload.len(),
            target_bitrate_bits_per_second: frame.target_bitrate_bits_per_second,
            estimated_capacity_bits_per_second: frame.estimated_capacity_bits_per_second,
            soft_ceiling_bits_per_second: frame.soft_ceiling_bits_per_second,
            round_trip_time: transport.round_trip_time,
            received_chunks: transport.assembly.received_chunks,
            lost_chunks: transport.assembly.lost_chunks,
            late_chunks: transport.assembly.late_chunks,
            assembly_overflows: transport.assembly.assembly_overflows,
            completed_frames: transport.assembly.completed_frames,
            incomplete_frames: transport.assembly.incomplete_frames,
            frame_arrival_bits_per_second: transport.assembly.last_frame_arrival_bits_per_second,
        }
    }
}

fn wire_capability(capability: DomainCapability) -> Av1Capability {
    Av1Capability {
        chroma_subsampling: match capability.mode.chroma_subsampling {
            DomainChroma::Yuv420 => ChromaSubsampling::Yuv420 as i32,
            DomainChroma::Yuv422 => ChromaSubsampling::Yuv422 as i32,
            DomainChroma::Yuv444 => ChromaSubsampling::Yuv444 as i32,
        },
        bit_depth: match capability.mode.bit_depth {
            DomainDepth::Eight => VideoBitDepth::Eight as i32,
            DomainDepth::Ten => VideoBitDepth::Ten as i32,
        },
        maximum_width: capability.maximum_width,
        maximum_height: capability.maximum_height,
        maximum_frames_per_second: u32::from(capability.maximum_frames_per_second),
    }
}

fn domain_capability(
    capability: &Av1Capability,
) -> Result<DomainCapability, Box<dyn std::error::Error>> {
    Ok(DomainCapability {
        mode: rustconsole_protocol::Av1Mode {
            chroma_subsampling: match ChromaSubsampling::try_from(capability.chroma_subsampling)? {
                ChromaSubsampling::Yuv420 => DomainChroma::Yuv420,
                ChromaSubsampling::Yuv422 => DomainChroma::Yuv422,
                ChromaSubsampling::Yuv444 => DomainChroma::Yuv444,
                ChromaSubsampling::Unspecified => return Err("unspecified AV1 chroma mode".into()),
            },
            bit_depth: match VideoBitDepth::try_from(capability.bit_depth)? {
                VideoBitDepth::Eight => DomainDepth::Eight,
                VideoBitDepth::Ten => DomainDepth::Ten,
                VideoBitDepth::Unspecified => return Err("unspecified AV1 bit depth".into()),
            },
        },
        maximum_width: capability.maximum_width,
        maximum_height: capability.maximum_height,
        maximum_frames_per_second: u16::try_from(capability.maximum_frames_per_second)?,
    })
}

fn wire_settings(settings: &DomainSettings) -> Av1ViewerSettings {
    Av1ViewerSettings {
        maximum_delay_micros: 0,
        width: settings.width,
        height: settings.height,
        frames_per_second: u32::from(settings.frames_per_second),
        mode_preferences: settings
            .mode_preferences
            .iter()
            .map(|mode| Av1Mode {
                chroma_subsampling: wire_capability(DomainCapability {
                    mode: *mode,
                    maximum_width: 1,
                    maximum_height: 1,
                    maximum_frames_per_second: 1,
                })
                .chroma_subsampling,
                bit_depth: wire_capability(DomainCapability {
                    mode: *mode,
                    maximum_width: 1,
                    maximum_height: 1,
                    maximum_frames_per_second: 1,
                })
                .bit_depth,
            })
            .collect(),
        maximum_bitrate_bits_per_second: settings.maximum_bitrate_bits_per_second,
    }
}

fn wire_selected(
    selected: rustconsole_protocol::NegotiatedAv1Configuration,
) -> SelectedAv1Configuration {
    let capability = wire_capability(DomainCapability {
        mode: selected.mode,
        maximum_width: selected.width,
        maximum_height: selected.height,
        maximum_frames_per_second: selected.frames_per_second,
    });
    SelectedAv1Configuration {
        maximum_delay_micros: 0,
        dedicated_input_stream: false,
        video_datagram_version: rustconsole_session::video_datagram::LEGACY_VIDEO_DATAGRAM_VERSION,
        bandwidth_probe_version: BANDWIDTH_PROBE_VERSION,
        network_status_version: 0,
        video_resend_version: 0,
        host_pointer_release: false,
        full_diagnostics: false,
        audio_transport: None,
        width: selected.width,
        height: selected.height,
        frames_per_second: u32::from(selected.frames_per_second),
        mode: Some(Av1Mode {
            chroma_subsampling: capability.chroma_subsampling,
            bit_depth: capability.bit_depth,
        }),
        maximum_bitrate_bits_per_second: selected.maximum_bitrate_bits_per_second,
    }
}

pub trait SecretStore {
    type Error;

    fn load(&self, host_identity: &str) -> Result<Option<Vec<u8>>, Self::Error>;

    fn store(&mut self, host_identity: &str, secret: &[u8]) -> Result<(), Self::Error>;

    fn remove(&mut self, host_identity: &str) -> Result<(), Self::Error>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn authenticated_display_discovery_preserves_source_and_adapter_identity() {
        use rustconsole_session::authentication::OpaqueServerRecord;
        use rustconsole_session::quic::{
            AuthenticationRateLimiter, HostMetadata, authenticate_server, ephemeral_server_config,
            read_envelope, write_envelope,
        };
        let server = quinn::Endpoint::server(
            ephemeral_server_config().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
        )
        .unwrap();
        let address = server.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let connection = server.accept().await.unwrap().await.unwrap();
            let record = OpaqueServerRecord::enroll(b"display-test".to_vec()).unwrap();
            let limiter = std::sync::Mutex::new(AuthenticationRateLimiter::default());
            let metadata = HostMetadata::new(
                "display-host".into(),
                rustconsole_protocol::wire::HostOperatingSystem::Windows,
            )
            .unwrap();
            let authenticated = authenticate_server(connection, &record, &limiter, &metadata)
                .await
                .unwrap();
            let (mut send, mut receive) = authenticated.connection.accept_bi().await.unwrap();
            assert!(matches!(
                read_envelope(&mut receive).await.unwrap().body,
                Some(envelope::Body::DisplayCatalogRequest(_))
            ));
            let inventory = DisplayInventory::new(
                vec![Display {
                    id: DisplayId::new("panel".into()).unwrap(),
                    name: "Panel".into(),
                    adapter: AdapterId(7),
                    width: 1920,
                    height: 1080,
                    refresh_rate: 60,
                    primary: true,
                }],
                vec![GraphicsAdapter {
                    id: AdapterId(7),
                    name: "GPU".into(),
                    vendor_id: 0,
                    device_id: 0,
                    software: false,
                }],
            )
            .unwrap();
            write_envelope(
                &mut send,
                Envelope {
                    body: Some(envelope::Body::DisplayCatalog((&inventory).into())),
                },
            )
            .await
            .unwrap();
            send.finish().unwrap();
            authenticated.connection.closed().await;
        });
        let inventory = tokio::task::spawn_blocking(move || {
            discover_displays_with(address, |_| Some(b"display-test".to_vec()))
                .map_err(|error| error.to_string())
        })
        .await
        .unwrap()
        .unwrap();
        let panel = inventory
            .resolve(&DisplaySelection::Id(
                DisplayId::new("panel".into()).unwrap(),
            ))
            .unwrap();
        assert_eq!(panel.adapter, AdapterId(7));
        assert_eq!(panel.width, 1920);
        task.await.unwrap();
    }

    #[test]
    fn discovery_lanes_share_the_approved_global_limit() {
        assert_eq!(MAX_CONCURRENT_LAN_PROBES, 24);
        assert_eq!(MAX_CONCURRENT_ROUTED_PROBES, 8);
        assert_eq!(
            MAX_CONCURRENT_LAN_PROBES + MAX_CONCURRENT_ROUTED_PROBES,
            MAX_CONCURRENT_DISCOVERY_PROBES
        );
    }

    #[test]
    fn empty_discovery_reports_a_complete_zero_total() {
        let mut updates = Vec::new();
        assert!(
            discover_candidates_with_progress(Vec::new(), |value| updates.push(value))
                .unwrap()
                .is_empty()
        );
        assert_eq!(updates, vec![DiscoveryProgress::default()]);
    }

    #[test]
    fn discovery_progress_is_monotone_through_a_timeout() {
        let mut updates = Vec::new();
        let candidates = vec![rustconsole_discovery::HostCandidate {
            source: rustconsole_discovery::DiscoverySource::Lan,
            display_name: None,
            addresses: vec!["127.0.0.1:9".parse().unwrap()],
        }];
        assert!(
            discover_candidates_with_updates(candidates, |value| updates.push(value))
                .unwrap()
                .is_empty()
        );
        assert_eq!(updates.len(), 2);
        assert_eq!(
            updates,
            vec![
                DiscoveryUpdate::Progress(DiscoveryProgress {
                    lan_total: 1,
                    ..DiscoveryProgress::default()
                }),
                DiscoveryUpdate::Progress(DiscoveryProgress {
                    lan_completed: 1,
                    lan_total: 1,
                    ..DiscoveryProgress::default()
                }),
            ]
        );
    }

    #[test]
    fn successful_probe_reports_endpoint_before_completion() {
        let endpoint = DiscoveredEndpoint {
            source: rustconsole_discovery::DiscoverySource::Lan,
            source_name: None,
            address: "192.0.2.10:47999".parse().unwrap(),
            host_identity: HostIdentity::from_bytes(&[7; 32]).unwrap(),
            display_name: Some("host".to_owned()),
            operating_system: HostOperatingSystem::Windows,
        };
        let mut progress = DiscoveryProgress {
            lan_total: 1,
            ..DiscoveryProgress::default()
        };
        let mut discovered = Vec::new();
        let mut updates = Vec::new();

        record_discovery_probe(
            CompletedDiscoveryProbe {
                source: rustconsole_discovery::DiscoverySource::Lan,
                endpoint: Some(endpoint.clone()),
            },
            &mut progress,
            &mut discovered,
            &mut |update| updates.push(update),
        );

        assert_eq!(discovered, vec![endpoint.clone()]);
        assert_eq!(
            updates,
            vec![
                DiscoveryUpdate::Endpoint(endpoint),
                DiscoveryUpdate::Progress(DiscoveryProgress {
                    lan_completed: 1,
                    lan_total: 1,
                    ..DiscoveryProgress::default()
                }),
            ]
        );
    }
    #[test]
    fn vb_cable_wire_states_remain_distinct() {
        use rustconsole_protocol::wire::VbCableStatus;

        assert_eq!(
            vb_cable_availability(VbCableStatus::Unspecified as i32),
            Ok(VbCableAvailability::Unspecified)
        );
        assert_eq!(
            vb_cable_availability(VbCableStatus::Ready as i32),
            Ok(VbCableAvailability::Ready)
        );
        assert_eq!(
            vb_cable_availability(VbCableStatus::Unavailable as i32),
            Ok(VbCableAvailability::Unavailable)
        );
        assert_eq!(
            vb_cable_availability(VbCableStatus::CheckFailed as i32),
            Ok(VbCableAvailability::CheckFailed)
        );
        assert!(vb_cable_availability(99).is_err());
    }
}
