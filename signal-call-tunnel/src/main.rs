mod config;
mod control;
mod group;
mod platform;
mod pipe_audio;
mod pipe_video;

use std::io::BufRead;
use std::io::BufReader;
use std::sync::{Arc, OnceLock};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result};
use log::{debug, error, info, warn};

use ringrtc::common::{CallConfig, CallId, CallMediaType, DataMode, DeviceId};
use ringrtc::core::{
    call_manager::{CallManager, CreateGroupCallParams},
    group_call, signaling,
};
use ringrtc::lite::http;
use ringrtc::lite::sfu::GroupMember;
use ringrtc::native::{NativeCallContext, NativePlatform, PeerId};
use ringrtc::virtual_audio::VirtualAudioDevicePair;
use ringrtc::webrtc::{
    media::{VideoFrame, VideoSink, VideoTrack},
    peer_connection_factory::{AudioBackend, AudioConfig, IceServer, PeerConnectionFactory},
};

use crate::config::{AudioMode, Config, VideoMode};
use crate::control::{ControlMessage, start_control_channel};
use crate::pipe_audio::PipeAudioDevice;
use crate::pipe_video::PipeVideoSender;
use crate::platform::{
    PlatformEvent, TunnelGroupHandler, TunnelSignalingSender, TunnelStateHandler,
};

/// Holds the audio backend's lifecycle resources for the duration of a call.
enum AudioBinding {
    /// Per-call virtual audio devices owned by the tunnel.
    Device(VirtualAudioDevicePair),
    /// Pipe mode keeps no host resources; the socket is owned by the ADM thread.
    Pipe,
}

/// Dummy video sink that discards all frames.
#[derive(Debug)]
struct NullVideoSink;

impl VideoSink for NullVideoSink {
    fn on_video_frame(&self, _track_id: u32, _frame: VideoFrame) {}
    fn box_clone(&self) -> Box<dyn VideoSink> {
        Box::new(NullVideoSink)
    }
}

/// HTTP client callback dispatcher registered once `CallManager` is initialized.
static SFU_HTTP: OnceLock<http::DelegatingClient> = OnceLock::new();

/// HTTPS client for Signal group call SFU requests, pinned exclusively to Signal's root CA.
#[derive(Clone)]
struct SfuHttpClient;

impl http::Delegate for SfuHttpClient {
    fn send_request(&self, request_id: u32, request: http::Request) {
        std::thread::spawn(move || {
            let response = execute_sfu_request(request);
            if let Some(client) = SFU_HTTP.get() {
                client.received_response(request_id, response);
            }
        });
    }
}

fn execute_sfu_request(request: http::Request) -> Option<http::Response> {
    if !request.url.starts_with("https://") {
        error!("SFU: refusing non-HTTPS request");
        return None;
    }
    static SIGNAL_ROOT: &[u8] = include_bytes!("signal-root.der");
    let roots = ureq::tls::RootCerts::Specific(Arc::new(vec![
        ureq::tls::Certificate::from_der(SIGNAL_ROOT),
    ]));
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .tls_config(ureq::tls::TlsConfig::builder().root_certs(roots).build())
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .into();

    let mut builder = match request.method {
        http::Method::Get => agent.get(&request.url).force_send_body(),
        http::Method::Delete => agent.delete(&request.url).force_send_body(),
        http::Method::Put => agent.put(&request.url),
        http::Method::Post => agent.post(&request.url),
    };
    for (k, v) in &request.headers {
        builder = builder.header(k, v);
    }
    let result = match request.body {
        Some(body) => builder.send(&body[..]),
        None => builder.send_empty(),
    };
    match result {
        Ok(mut resp) => {
            let code = resp.status().as_u16();
            let body = resp
                .body_mut()
                .with_config()
                .limit(4 * 1024 * 1024)
                .read_to_vec()
                .unwrap_or_default();
            Some(http::Response {
                status: code.into(),
                body,
            })
        }
        Err(e) => {
            error!("SFU request failed: {}", e);
            None
        }
    }
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .format_timestamp_millis()
        .init();

    // Read config from the first line of stdin, keep stdin open for control messages
    let stdin = std::io::stdin();
    let mut stdin_reader = BufReader::new(stdin);
    let mut config_line = String::new();
    stdin_reader
        .read_line(&mut config_line)
        .context("failed to read config from stdin")?;
    let config: Config =
        serde_json::from_str(&config_line).context("failed to parse config JSON")?;

    info!(
        "signal-call-tunnel starting: call_id={}, is_outgoing={}",
        config.call_id, config.is_outgoing
    );

    // Set up the audio backend.  Either real host audio via per-call virtual
    // devices (default) or a Unix-socket PCM pipe (selected via config or the
    // SIGNAL_CALL_TUNNEL_AUDIO_MODE env var).  In both cases the names we report
    // over the control channel tell the parent how to reach the audio:
    // a device name for the virtual backend, or `unix:<path>` for the pipe.
    let (audio_config, audio_binding, input_report, output_report) =
        match config.resolve_audio_mode() {
            AudioMode::Pipe => {
                let socket_path = config.pipe_socket_path();
                info!("Audio mode: pipe (socket {})", socket_path.display());
                let report = format!("unix:{}", socket_path.display());
                // Bind the socket now so failures surface before the call starts
                // and so it exists by the time we report its path to the parent.
                let device = PipeAudioDevice::new(socket_path)
                    .context("failed to create pipe audio device")?;
                let audio_config = AudioConfig {
                    audio_backend: AudioBackend::Custom(Arc::new(device)),
                    ..Default::default()
                };
                (
                    audio_config,
                    AudioBinding::Pipe,
                    report.clone(),
                    report,
                )
            }
            AudioMode::Device => {
                // Create virtual audio devices (signal-call-tunnel owns their
                // lifecycle). On macOS, BlackHole drivers must be pre-installed
                // with matching names (requires root), so we default to fixed
                // names. On Linux, PulseAudio virtual sinks are created
                // dynamically, so per-call unique names avoid collisions.
                let input_name = config.input_device_name.clone().unwrap_or_else(|| {
                    if cfg!(target_os = "macos") {
                        "signal_input".to_string()
                    } else {
                        format!("signal_input_{}", config.call_id)
                    }
                });
                let output_name = config.output_device_name.clone().unwrap_or_else(|| {
                    if cfg!(target_os = "macos") {
                        "signal_output".to_string()
                    } else {
                        format!("signal_output_{}", config.call_id)
                    }
                });

                let virtual_audio = VirtualAudioDevicePair::new(&input_name, &output_name)?;
                info!(
                    "Virtual audio devices: input={}, output={}",
                    virtual_audio.input_source(),
                    virtual_audio.output_sink()
                );
                let input_report = virtual_audio.input_source().to_string();
                let output_report = virtual_audio.output_sink().to_string();
                (
                    AudioConfig::default(),
                    AudioBinding::Device(virtual_audio),
                    input_report,
                    output_report,
                )
            }
        };

    let video_mode = config.resolve_video_mode();
    let (video_width, video_height, video_fps) = config.resolve_video_params();
    let recv_video = config.resolve_recv_video();
    let video_report = match video_mode {
        VideoMode::Pipe => {
            let path = config.pipe_video_socket_path();
            info!(
                "Video mode: pipe (socket {}, {}x{} @ {} fps)",
                path.display(),
                video_width,
                video_height,
                video_fps
            );
            Some(format!("unix:{}", path.display()))
        }
        VideoMode::None => None,
    };

    // Channel for platform events (signaling + state changes)
    let (event_sender, event_receiver) = mpsc::channel::<PlatformEvent>();

    // Start control channel (stdin for commands, stdout for events)
    let control = start_control_channel(
        stdin_reader,
        &input_report,
        &output_report,
        video_report.as_deref(),
    )?;

    // Show WebRTC logs while debugging
    #[cfg(debug_assertions)]
    ringrtc::webrtc::logging::set_logger(log::LevelFilter::Debug);

    #[cfg(not(debug_assertions))]
    ringrtc::webrtc::logging::set_logger(log::LevelFilter::Warn);

    // Disable macOS VPIO (VoiceProcessingIO) for cubeb audio streams.
    // VPIO creates an aggregate device that hangs with BlackHole virtual audio
    // drivers.  Voice processing (AEC/AGC/NS) is unnecessary for virtual audio.
    // Safety: called before any threads are spawned, single-threaded at this point.
    unsafe { std::env::set_var("RINGRTC_NO_VOICE_PROCESSING", "1") };

    let mut pcf = PeerConnectionFactory::new(&audio_config, false, "", None)?;

    // The pipe backend exposes a single synthetic device and needs no
    // enumeration or selection; only the virtual-device backend does.
    if let AudioBinding::Device(virtual_audio) = &audio_binding {
        // Wait for cubeb to enumerate the virtual devices
        loop {
            std::thread::sleep(Duration::from_millis(100));
            if pcf
                .get_audio_playout_devices()
                .is_ok_and(|d| !d.list.is_empty())
                && pcf
                    .get_audio_recording_devices()
                    .is_ok_and(|d| !d.list.is_empty())
            {
                break;
            }
        }

        // Select virtual devices by name.
        //
        // We can't use set_audio_*_device_by_id() because the ADM matches on the
        // cubeb unique_id (e.g. "signal_input2ch_UID"), not the friendly name we
        // know ("signal_input").  Instead, enumerate and find the index by name.
        let input_name = virtual_audio.input_source();
        let recording_devices = pcf.get_audio_recording_devices()?;
        let recording_device = recording_devices
            .list
            .iter()
            .find(|d| d.name == input_name)
            .ok_or_else(|| anyhow::anyhow!("recording device '{}' not found", input_name))?;
        pcf.set_audio_recording_device_by_id(&recording_device.unique_id, 0)?;
        info!("Requested recording device: id={}, name={}", recording_device.unique_id, input_name);

        let output_name = virtual_audio.output_sink();
        let playout_devices = pcf.get_audio_playout_devices()?;
        let playout_device = playout_devices
            .list
            .iter()
            .find(|d| d.name == output_name)
            .ok_or_else(|| anyhow::anyhow!("playout device '{}' not found", output_name))?;
        pcf.set_audio_playout_device_by_id(&playout_device.unique_id, 0)?;
        info!("Requested playout device: id={}, name={}", playout_device.unique_id, output_name);
    }

    // Create platform with our trait implementations
    let signaling_sender = Box::new(TunnelSignalingSender {
        event_sender: event_sender.clone(),
    });
    let state_handler = Box::new(TunnelStateHandler {
        event_sender: event_sender.clone(),
    });
    let group_handler = Box::new(TunnelGroupHandler {
        event_sender: event_sender.clone(),
    });

    let platform = NativePlatform::new(
        pcf.clone(),
        signaling_sender,
        true, // should_assume_messages_sent
        state_handler,
        group_handler,
    );

    let http_client = http::DelegatingClient::new(SfuHttpClient);
    let _ = SFU_HTTP.set(http_client.clone());
    let mut call_manager = CallManager::new(platform, http_client)?;
    let mut active_group_client: Option<group_call::ClientId> = None;

    // Peer ID is set by the first createOutgoingCall or receivedOffer message.
    let mut active_peer_id = PeerId::from("remote");
    let call_id = CallId::from(config.call_id);
    let local_device_id = config.local_device_id as DeviceId;

    info!("CallManager initialized, entering event loop");

    // Register SIGTERM handler. The flag is checked every 100 ms in the event
    // loop so the process exits cleanly and Drop runs on virtual_audio.
    let terminate = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&terminate))?;

    let call_connected = Arc::new(AtomicBool::new(false));
    let video_peer_connected = Arc::new(AtomicBool::new(false));
    let video_send_active = Arc::new(AtomicBool::new(false));
    let mut active_video_track: Option<VideoTrack> = None;
    let mut _video_sender: Option<PipeVideoSender> = None;
    let mut video_enabled_sent = false;
    let mut manual_video_override: Option<bool> = None;

    // Spawn a thread to forward platform events to control channel
    let control_writer = control.writer.clone();
    let call_connected_evt = Arc::clone(&call_connected);
    std::thread::spawn(move || {
        for event in event_receiver {
            match &event {
                PlatformEvent::StateChange { state, .. } => {
                    if state == "Connected" {
                        call_connected_evt.store(true, Ordering::SeqCst);
                    } else if state == "Ended" || state == "Rejected" {
                        call_connected_evt.store(false, Ordering::SeqCst);
                    }
                }
                PlatformEvent::GroupState { state, .. } => {
                    if state == "Joined" {
                        call_connected_evt.store(true, Ordering::SeqCst);
                    } else if state == "NotJoined" {
                        call_connected_evt.store(false, Ordering::SeqCst);
                    }
                }
                _ => {}
            }
            control_writer.send_event(&event);
        }
    });

    // Helper: push outgoing video track + SenderStatus transition when state changes.
    let sync_video_state = |connected: bool,
                            peer_up: bool,
                            manual: Option<bool>,
                            group_client: Option<group_call::ClientId>,
                            track: &Option<VideoTrack>,
                            send_active: &Arc<AtomicBool>,
                            cm: &mut CallManager<NativePlatform>,
                            last_sent: &mut bool| {
        let auto_want = if group_client.is_some() {
            peer_up && group::has_ready_remote()
        } else {
            peer_up
        };
        let want = if !connected {
            false
        } else {
            manual.unwrap_or(auto_want)
        };
        send_active.store(want, Ordering::SeqCst);
        if want == *last_sent {
            return;
        }
        if let Some(t) = track {
            t.set_enabled(want);
        }
        if connected {
            if let Some(cid) = group_client {
                cm.set_outgoing_video_muted(cid, !want);
                info!("pipe video: set group outgoing video enabled={}", want);
            } else {
                match cm.active_connection() {
                    Ok(mut conn) => {
                        let status = signaling::SenderStatus {
                            video_enabled: Some(want),
                            ..Default::default()
                        };
                        if let Err(e) = conn.update_sender_status(status) {
                            warn!("pipe video: failed to update sender status (video={}): {}", want, e);
                        } else {
                            info!("pipe video: set outgoing video enabled={}", want);
                        }
                    }
                    Err(e) => warn!("pipe video: no active connection for video status update: {}", e),
                }
            }
        }
        *last_sent = want;
    };

    // Main event loop: process control messages
    loop {
        if terminate.load(Ordering::Relaxed) {
            info!("Received SIGTERM, exiting cleanly");
            if let Some(cid) = active_group_client.take() {
                call_manager.leave(cid);
                call_manager.disconnect(cid);
                std::thread::sleep(Duration::from_millis(300));
            }
            break;
        }
        // In group calls, forward active-speaker video subscription changes to the SFU
        // and leave cleanly if nobody else remains after joining.
        if let Some(cid) = active_group_client {
            if let Some(demux_ids) = group::take_video_wanted() {
                if recv_video {
                    let reqs = demux_ids
                        .into_iter()
                        .map(|demux_id| group_call::VideoRequest {
                            demux_id,
                            width: video_width as u16,
                            height: video_height as u16,
                            framerate: Some(video_fps as u16),
                        })
                        .collect();
                    call_manager.request_video(cid, reqs, video_height as u16);
                } else {
                    debug!("Skipping SFU request_video (recv_video=false)");
                }
            }
            if group::is_alone() {
                info!("Group call is empty, leaving cleanly");
                call_manager.leave(cid);
                call_manager.disconnect(cid);
                call_connected.store(false, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(300));
                break;
            }
        }
        if video_mode == VideoMode::Pipe || manual_video_override.is_some() {
            sync_video_state(
                call_connected.load(Ordering::SeqCst),
                video_peer_connected.load(Ordering::SeqCst),
                manual_video_override,
                active_group_client,
                &active_video_track,
                &video_send_active,
                &mut call_manager,
                &mut video_enabled_sent,
            );
        }
        let msg = match control.msg_receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(msg) => msg,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                info!("Control channel disconnected, exiting");
                break;
            }
        };

        match msg {
            ControlMessage::CreateOutgoingCall {
                call_id: cid,
                peer_id: pid,
                video,
            } => {
                let call_id = CallId::from(cid);
                let peer_id = PeerId::from(pid.as_str());
                active_peer_id = peer_id.clone();
                let media_type = if video {
                    CallMediaType::Video
                } else {
                    CallMediaType::Audio
                };
                info!(
                    "Creating outgoing call: call_id={}, peer_id={}, media={:?}",
                    cid, pid, media_type
                );
                call_manager.create_outgoing_call(
                    peer_id,
                    call_id,
                    media_type,
                    local_device_id,
                );
            }
            ControlMessage::Proceed {
                call_id: cid,
                ice_servers,
                hide_ip,
            } => {
                let call_id = CallId::from(cid);
                info!("Proceeding with call: call_id={}", cid);

                let ice_server_list: Vec<IceServer> = ice_servers
                    .iter()
                    .map(|s| IceServer::new(
                        s.username.clone(),
                        s.password.clone(),
                        String::new(),
                        s.urls.clone(),
                    ))
                    .collect();

                let outgoing_audio_track = match pcf.create_outgoing_audio_track() {
                    Ok(t) => t,
                    Err(e) => {
                        error!("Failed to create audio track: {}", e);
                        continue;
                    }
                };
                let outgoing_video_source = match pcf.create_outgoing_video_source() {
                    Ok(s) => s,
                    Err(e) => {
                        error!("Failed to create video source: {}", e);
                        continue;
                    }
                };
                let outgoing_video_track =
                    match pcf.create_outgoing_video_track(&outgoing_video_source) {
                        Ok(t) => t,
                        Err(e) => {
                            error!("Failed to create video track: {}", e);
                            continue;
                        }
                    };

                if video_mode == VideoMode::Pipe {
                    outgoing_video_source.adapt_output_format(
                        video_width as u16,
                        video_height as u16,
                        video_fps,
                    );
                    match PipeVideoSender::new(
                        config.pipe_video_socket_path(),
                        video_width,
                        video_height,
                        outgoing_video_source.clone(),
                        Arc::clone(&video_send_active),
                        Arc::clone(&video_peer_connected),
                    ) {
                        Ok(sender) => {
                            _video_sender = Some(sender);
                        }
                        Err(e) => {
                            error!("Failed to create pipe video sender: {}", e);
                        }
                    }
                }
                active_video_track = Some(outgoing_video_track.clone());

                let call_context = NativeCallContext::new(
                    hide_ip,
                    ice_server_list,
                    outgoing_audio_track,
                    outgoing_video_track,
                    Box::new(NullVideoSink),
                );

                // Prefer VP8 for outgoing pipe video (lower CPU than VP9 software encode)
                // while keeping VP9 decode enabled for incoming modern Signal clients.
                let call_config = if video_mode == VideoMode::Pipe {
                    CallConfig {
                        data_mode: DataMode::Normal,
                        enable_vp9_encode: false,
                        enable_vp9_decode: true,
                        ..Default::default()
                    }
                } else {
                    CallConfig {
                        data_mode: DataMode::Low,
                        ..Default::default()
                    }
                };

                call_manager.proceed(call_id, call_context, call_config, None);
            }
            ControlMessage::ReceivedOffer {
                call_id: cid,
                peer_id: pid,
                sender_device_id,
                opaque,
                age_ms,
                sender_identity_key,
                receiver_identity_key,
            } => {
                let call_id = CallId::from(cid);
                let peer_id = PeerId::from(pid.as_str());
                active_peer_id = peer_id.clone();
                info!(
                    "Received offer: call_id={}, peer_id={}, sender_device={}",
                    cid, pid, sender_device_id
                );

                let offer = match signaling::Offer::new(CallMediaType::Audio, opaque) {
                    Ok(o) => o,
                    Err(e) => {
                        error!("Failed to parse offer: {}", e);
                        continue;
                    }
                };

                let received = signaling::ReceivedOffer {
                    offer,
                    age: Duration::from_millis(age_ms),
                    sender_device_id: sender_device_id as DeviceId,
                    receiver_device_id: local_device_id,
                    sender_identity_key,
                    receiver_identity_key,
                };

                call_manager.received_offer(peer_id, call_id, received);
            }
            ControlMessage::ReceivedAnswer {
                opaque,
                sender_device_id,
                sender_identity_key,
                receiver_identity_key,
            } => {
                info!("Received answer from device {}", sender_device_id);

                let answer = match signaling::Answer::new(opaque) {
                    Ok(a) => a,
                    Err(e) => {
                        error!("Failed to parse answer: {}", e);
                        continue;
                    }
                };

                let received = signaling::ReceivedAnswer {
                    answer,
                    sender_device_id: sender_device_id as DeviceId,
                    sender_identity_key,
                    receiver_identity_key,
                };

                call_manager.received_answer(active_peer_id.clone(), call_id, received);
            }
            ControlMessage::ReceivedIce { candidates, sender_device_id } => {
                debug!("Received {} ICE candidates", candidates.len());

                let ice_candidates: Vec<signaling::IceCandidate> = candidates
                    .into_iter()
                    .map(signaling::IceCandidate::new)
                    .collect();

                let received = signaling::ReceivedIce {
                    ice: signaling::Ice {
                        candidates: ice_candidates,
                    },
                    sender_device_id: sender_device_id as DeviceId,
                };

                call_manager.received_ice(active_peer_id.clone(), call_id, received);
            }
            ControlMessage::Accept => {
                info!("Accepting call");
                call_manager.accept_call(call_id);
            }
            ControlMessage::SetVideoEnabled { enabled } => {
                manual_video_override = Some(enabled);
                sync_video_state(
                    call_connected.load(Ordering::SeqCst),
                    video_peer_connected.load(Ordering::SeqCst),
                    manual_video_override,
                    active_group_client,
                    &active_video_track,
                    &video_send_active,
                    &mut call_manager,
                    &mut video_enabled_sent,
                );
            }
            ControlMessage::JoinGroup {
                group_id,
                sfu_url,
                self_uuid,
                members,
            } => {
                group::mark_group_mode();
                if let Some(uuid) = self_uuid
                    && let Err(e) = call_manager.set_self_uuid(uuid)
                {
                    warn!("Failed to set self UUID for group call: {}", e);
                }
                let outgoing_audio_track = match pcf.create_outgoing_audio_track() {
                    Ok(t) => t,
                    Err(e) => {
                        error!("Failed to create group audio track: {}", e);
                        continue;
                    }
                };
                let outgoing_video_source = match pcf.create_outgoing_video_source() {
                    Ok(s) => s,
                    Err(e) => {
                        error!("Failed to create group video source: {}", e);
                        continue;
                    }
                };
                let outgoing_video_track =
                    match pcf.create_outgoing_video_track(&outgoing_video_source) {
                        Ok(t) => t,
                        Err(e) => {
                            error!("Failed to create group video track: {}", e);
                            continue;
                        }
                    };
                if video_mode == VideoMode::Pipe {
                    outgoing_video_source.adapt_output_format(
                        video_width as u16,
                        video_height as u16,
                        video_fps,
                    );
                    match PipeVideoSender::new(
                        config.pipe_video_socket_path(),
                        video_width,
                        video_height,
                        outgoing_video_source.clone(),
                        Arc::clone(&video_send_active),
                        Arc::clone(&video_peer_connected),
                    ) {
                        Ok(sender) => _video_sender = Some(sender),
                        Err(e) => error!("Failed to create pipe video sender: {}", e),
                    }
                }
                // Start outgoing group video muted until a remote participant has
                // joined and completed media key exchange (avoids premature simulcast RTP).
                outgoing_video_track.set_enabled(false);
                active_video_track = Some(outgoing_video_track.clone());
                let params = CreateGroupCallParams {
                    group_id,
                    sfu_url,
                    hkdf_extra_info: Vec::new(),
                    audio_levels_interval: None,
                    dred_duration: 0,
                    svc_config: None,
                    peer_connection_factory: Some(pcf.clone()),
                    outgoing_audio_track,
                    outgoing_video_track,
                    incoming_video_sink: Some(Box::new(NullVideoSink)),
                };
                match call_manager.create_group_call_client(params) {
                    Ok(cid) => {
                        active_group_client = Some(cid);
                        let gmembers = members
                            .into_iter()
                            .map(|m| GroupMember {
                                user_id: m.user_id,
                                member_id: m.member_id,
                            })
                            .collect();
                        call_manager.set_group_members(cid, gmembers);
                        call_manager.set_outgoing_audio_muted(cid, false);
                        call_manager.set_outgoing_video_muted(cid, true);
                        call_manager.connect(cid);
                        group::mark_join_requested();
                        call_manager.join(cid);
                        info!("Joining group call client_id={} (recv_video={})", cid, recv_video);
                    }
                    Err(e) => {
                        error!("Failed to create group call client: {}", e);
                        control.writer.send_line(&format!(
                            r#"{{"type":"error","message":"failed to create group call client: {}"}}"#,
                            e
                        ));
                    }
                }
            }
            ControlMessage::Ring { recipient_uuid } => {
                if let Some(cid) = active_group_client {
                    call_manager.group_ring(cid, recipient_uuid);
                } else {
                    warn!("Ignoring ring command: no active group call");
                }
            }
            ControlMessage::MembershipProof { proof } => {
                if let Some(cid) = active_group_client {
                    call_manager.set_membership_proof(cid, proof);
                }
            }
            ControlMessage::GroupMembers { members } => {
                if let Some(cid) = active_group_client {
                    let gmembers = members
                        .into_iter()
                        .map(|m| GroupMember {
                            user_id: m.user_id,
                            member_id: m.member_id,
                        })
                        .collect();
                    call_manager.set_group_members(cid, gmembers);
                }
            }
            ControlMessage::ReceivedCallMessage {
                sender_uuid,
                sender_device_id,
                opaque,
                age_ms,
            } => {
                call_manager.received_call_message(
                    sender_uuid,
                    sender_device_id as DeviceId,
                    local_device_id,
                    opaque,
                    Duration::from_millis(age_ms),
                );
            }
            ControlMessage::LeaveGroup => {
                if let Some(cid) = active_group_client.take() {
                    info!("Leaving group call client_id={}", cid);
                    call_manager.leave(cid);
                    call_manager.disconnect(cid);
                    call_connected.store(false, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(300));
                    break;
                }
            }
            ControlMessage::Hangup => {
                if let Some(cid) = active_group_client.take() {
                    info!("Leaving group call on hangup client_id={}", cid);
                    call_manager.leave(cid);
                    call_manager.disconnect(cid);
                    call_connected.store(false, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(300));
                    break;
                }
                info!("Hanging up");
                call_manager.hangup();
                // Give time for hangup to be sent
                std::thread::sleep(Duration::from_millis(500));
                break;
            }
        }
    }

    info!("signal-call-tunnel exiting");
    Ok(())
}
