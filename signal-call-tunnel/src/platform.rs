use std::collections::{HashMap, HashSet};
use std::sync::mpsc;

use anyhow::Result;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use log::{debug, error, info, warn};

use ringrtc::common::{CallId, CallMediaType, DeviceId};
use ringrtc::core::{group_call, signaling};
use ringrtc::lite::sfu::UserId;
use ringrtc::native::{
    CallState, CallStateHandler, GroupUpdate, GroupUpdateHandler, SignalingSender,
};
use ringrtc::webrtc::peer_connection::AudioLevel;
use ringrtc::webrtc::peer_connection_observer::NetworkRoute;

/// Events sent from the platform callbacks to the control channel writer.
#[derive(Debug)]
pub enum PlatformEvent {
    /// A signaling message to send to the parent process.
    SendSignaling {
        call_id: CallId,
        message: SignalingEvent,
    },
    /// A call state change.
    StateChange {
        state: String,
        reason: Option<String>,
    },
    /// An opaque RingRTC call message for one user (group calls).
    SendCallMessage {
        recipient: UserId,
        opaque: Vec<u8>,
        urgent: bool,
    },
    /// An opaque RingRTC call message for the group (or `recipients` subset).
    SendCallMessageToGroup {
        group_id: Vec<u8>,
        opaque: Vec<u8>,
        urgent: bool,
        recipients: Vec<UserId>,
    },
    /// Group call needs data from the parent: `"membershipProof"` or `"groupMembers"`.
    GroupRequest {
        what: &'static str,
    },
    /// Group call join/peek state transition.
    GroupState {
        state: String,
        era_id: Option<String>,
    },
    /// Current participants in the group call.
    GroupParticipants {
        people: Vec<String>,
        speaker: Option<String>,
        camera: Option<String>,
    },
    /// Group ring update received from the server.
    GroupRing {
        group_id: Vec<u8>,
        ring_id: i64,
        sender_uuid: String,
        update: String,
    },
}

#[derive(Debug)]
pub enum SignalingEvent {
    SendOffer {
        opaque: Vec<u8>,
        call_media_type: CallMediaType,
    },
    SendAnswer {
        opaque: Vec<u8>,
    },
    SendIce {
        candidates: Vec<Vec<u8>>,
    },
    SendHangup {
        hangup_type: String,
    },
    SendBusy,
}

impl PlatformEvent {
    pub fn to_json(&self) -> String {
        match self {
            PlatformEvent::SendSignaling { call_id, message } => match message {
                SignalingEvent::SendOffer {
                    opaque,
                    call_media_type,
                } => {
                    let media_type = match call_media_type {
                        CallMediaType::Audio => "audio",
                        CallMediaType::Video => "video",
                    };
                    format!(
                        r#"{{"type":"sendOffer","callId":{},"opaque":"{}","callMediaType":"{}"}}"#,
                        u64::from(*call_id),
                        BASE64.encode(opaque),
                        media_type,
                    )
                }
                SignalingEvent::SendAnswer { opaque } => {
                    format!(
                        r#"{{"type":"sendAnswer","callId":{},"opaque":"{}"}}"#,
                        u64::from(*call_id),
                        BASE64.encode(opaque),
                    )
                }
                SignalingEvent::SendIce { candidates } => {
                    let candidates_json: Vec<String> = candidates
                        .iter()
                        .map(|c| format!(r#"{{"opaque":"{}"}}"#, BASE64.encode(c)))
                        .collect();
                    format!(
                        r#"{{"type":"sendIce","callId":{},"candidates":[{}]}}"#,
                        u64::from(*call_id),
                        candidates_json.join(","),
                    )
                }
                SignalingEvent::SendHangup { hangup_type } => {
                    format!(
                        r#"{{"type":"sendHangup","callId":{},"hangupType":"{}"}}"#,
                        u64::from(*call_id),
                        hangup_type,
                    )
                }
                SignalingEvent::SendBusy => {
                    format!(
                        r#"{{"type":"sendBusy","callId":{}}}"#,
                        u64::from(*call_id),
                    )
                }
            },
            PlatformEvent::StateChange { state, reason } => {
                if let Some(reason) = reason {
                    format!(
                        r#"{{"type":"stateChange","state":"{}","reason":"{}"}}"#,
                        state, reason,
                    )
                } else {
                    format!(r#"{{"type":"stateChange","state":"{}"}}"#, state)
                }
            }
            PlatformEvent::SendCallMessage {
                recipient,
                opaque,
                urgent,
            } => serde_json::json!({
                "type": "sendCallMessage",
                "recipientUuid": BASE64.encode(recipient),
                "opaque": BASE64.encode(opaque),
                "urgent": urgent,
            })
            .to_string(),
            PlatformEvent::SendCallMessageToGroup {
                group_id,
                opaque,
                urgent,
                recipients,
            } => serde_json::json!({
                "type": "sendCallMessageToGroup",
                "groupId": BASE64.encode(group_id),
                "opaque": BASE64.encode(opaque),
                "urgent": urgent,
                "recipientUuids": recipients.iter().map(|r| BASE64.encode(r)).collect::<Vec<_>>(),
            })
            .to_string(),
            PlatformEvent::GroupRequest { what } => {
                serde_json::json!({"type": "request", "what": what}).to_string()
            }
            PlatformEvent::GroupState { state, era_id } => {
                let mut obj = serde_json::json!({"type": "groupState", "state": state});
                if let Some(era) = era_id {
                    obj["eraId"] = serde_json::Value::String(era.clone());
                }
                obj.to_string()
            }
            PlatformEvent::GroupParticipants {
                people,
                speaker,
                camera,
            } => serde_json::json!({
                "type": "groupParticipants",
                "people": people,
                "speaker": speaker,
                "camera": camera,
            })
            .to_string(),
            PlatformEvent::GroupRing {
                group_id,
                ring_id,
                sender_uuid,
                update,
            } => serde_json::json!({
                "type": "groupRing",
                "groupId": BASE64.encode(group_id),
                "ringId": ring_id,
                "senderUuid": sender_uuid,
                "update": update,
            })
            .to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn parse_event_json(event: &PlatformEvent) -> Value {
        serde_json::from_str(&event.to_json()).expect("event JSON should be valid")
    }

    #[test]
    fn send_offer_json() {
        let event = PlatformEvent::SendSignaling {
            call_id: CallId::from(42u64),
            message: SignalingEvent::SendOffer {
                opaque: vec![1, 2, 3],
                call_media_type: CallMediaType::Audio,
            },
        };
        let json = parse_event_json(&event);
        assert_eq!(json["type"], "sendOffer");
        assert_eq!(json["callId"], 42);
        assert_eq!(json["callMediaType"], "audio");
        // Verify opaque is valid base64 that decodes back
        let opaque_b64 = json["opaque"].as_str().unwrap();
        let decoded = BASE64.decode(opaque_b64).unwrap();
        assert_eq!(decoded, vec![1, 2, 3]);
    }

    #[test]
    fn send_offer_video_json() {
        let event = PlatformEvent::SendSignaling {
            call_id: CallId::from(1u64),
            message: SignalingEvent::SendOffer {
                opaque: vec![],
                call_media_type: CallMediaType::Video,
            },
        };
        let json = parse_event_json(&event);
        assert_eq!(json["callMediaType"], "video");
    }

    #[test]
    fn group_events_json() {
        let req = parse_event_json(&PlatformEvent::GroupRequest {
            what: "membershipProof",
        });
        assert_eq!(req["type"], "request");
        assert_eq!(req["what"], "membershipProof");

        let msg = parse_event_json(&PlatformEvent::SendCallMessage {
            recipient: vec![1, 2, 3],
            opaque: vec![4, 5],
            urgent: true,
        });
        assert_eq!(msg["type"], "sendCallMessage");
        assert_eq!(msg["urgent"], true);
        assert_eq!(BASE64.decode(msg["recipientUuid"].as_str().unwrap()).unwrap(), vec![1, 2, 3]);

        let gmsg = parse_event_json(&PlatformEvent::SendCallMessageToGroup {
            group_id: vec![9, 8],
            opaque: vec![7],
            urgent: false,
            recipients: vec![vec![1, 2]],
        });
        assert_eq!(gmsg["type"], "sendCallMessageToGroup");
        assert_eq!(gmsg["recipientUuids"].as_array().unwrap().len(), 1);

        let st = parse_event_json(&PlatformEvent::GroupState {
            state: "PeekChanged".to_string(),
            era_id: Some("era-1".to_string()),
        });
        assert_eq!(st["type"], "groupState");
        assert_eq!(st["eraId"], "era-1");

        let parts = parse_event_json(&PlatformEvent::GroupParticipants {
            people: vec!["a".to_string()],
            speaker: Some("a".to_string()),
            camera: Some("a".to_string()),
        });
        assert_eq!(parts["type"], "groupParticipants");
        assert_eq!(parts["people"][0], "a");

        let ring = parse_event_json(&PlatformEvent::GroupRing {
            group_id: vec![1, 2],
            ring_id: 42,
            sender_uuid: "u-1".to_string(),
            update: "Requested".to_string(),
        });
        assert_eq!(ring["type"], "groupRing");
        assert_eq!(ring["ringId"], 42);
    }

    #[test]
    fn send_answer_json() {
        let event = PlatformEvent::SendSignaling {
            call_id: CallId::from(99u64),
            message: SignalingEvent::SendAnswer {
                opaque: vec![4, 5, 6],
            },
        };
        let json = parse_event_json(&event);
        assert_eq!(json["type"], "sendAnswer");
        assert_eq!(json["callId"], 99);
        let decoded = BASE64.decode(json["opaque"].as_str().unwrap()).unwrap();
        assert_eq!(decoded, vec![4, 5, 6]);
    }

    #[test]
    fn send_ice_json() {
        let event = PlatformEvent::SendSignaling {
            call_id: CallId::from(7u64),
            message: SignalingEvent::SendIce {
                candidates: vec![vec![10, 20], vec![30, 40]],
            },
        };
        let json = parse_event_json(&event);
        assert_eq!(json["type"], "sendIce");
        assert_eq!(json["callId"], 7);
        let candidates = json["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 2);
        let c0 = BASE64
            .decode(candidates[0]["opaque"].as_str().unwrap())
            .unwrap();
        assert_eq!(c0, vec![10, 20]);
        let c1 = BASE64
            .decode(candidates[1]["opaque"].as_str().unwrap())
            .unwrap();
        assert_eq!(c1, vec![30, 40]);
    }

    #[test]
    fn send_ice_empty_candidates_json() {
        let event = PlatformEvent::SendSignaling {
            call_id: CallId::from(1u64),
            message: SignalingEvent::SendIce {
                candidates: vec![],
            },
        };
        let json = parse_event_json(&event);
        assert_eq!(json["candidates"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn send_hangup_json() {
        let event = PlatformEvent::SendSignaling {
            call_id: CallId::from(50u64),
            message: SignalingEvent::SendHangup {
                hangup_type: "normal".to_string(),
            },
        };
        let json = parse_event_json(&event);
        assert_eq!(json["type"], "sendHangup");
        assert_eq!(json["callId"], 50);
        assert_eq!(json["hangupType"], "normal");
    }

    #[test]
    fn send_busy_json() {
        let event = PlatformEvent::SendSignaling {
            call_id: CallId::from(8u64),
            message: SignalingEvent::SendBusy,
        };
        let json = parse_event_json(&event);
        assert_eq!(json["type"], "sendBusy");
        assert_eq!(json["callId"], 8);
    }

    #[test]
    fn state_change_with_reason_json() {
        let event = PlatformEvent::StateChange {
            state: "Ended".to_string(),
            reason: Some("Timeout".to_string()),
        };
        let json = parse_event_json(&event);
        assert_eq!(json["type"], "stateChange");
        assert_eq!(json["state"], "Ended");
        assert_eq!(json["reason"], "Timeout");
    }

    #[test]
    fn state_change_without_reason_json() {
        let event = PlatformEvent::StateChange {
            state: "Connected".to_string(),
            reason: None,
        };
        let json = parse_event_json(&event);
        assert_eq!(json["type"], "stateChange");
        assert_eq!(json["state"], "Connected");
        assert!(json.get("reason").is_none());
    }

    // --- Round-trip tests: platform event -> JSON -> parse as control message ---

    #[test]
    fn round_trip_offer() {
        let opaque = vec![0xDE, 0xAD, 0xBE, 0xEF];
        let event = PlatformEvent::SendSignaling {
            call_id: CallId::from(123u64),
            message: SignalingEvent::SendOffer {
                opaque: opaque.clone(),
                call_media_type: CallMediaType::Audio,
            },
        };
        let json_str = event.to_json();
        // The parent would receive this JSON and could extract the opaque
        let parsed: Value = serde_json::from_str(&json_str).unwrap();
        let decoded = BASE64
            .decode(parsed["opaque"].as_str().unwrap())
            .unwrap();
        assert_eq!(decoded, opaque);
    }

    #[test]
    fn round_trip_ice() {
        let candidates = vec![vec![1, 2, 3], vec![4, 5, 6, 7, 8]];
        let event = PlatformEvent::SendSignaling {
            call_id: CallId::from(456u64),
            message: SignalingEvent::SendIce {
                candidates: candidates.clone(),
            },
        };
        let json_str = event.to_json();
        let parsed: Value = serde_json::from_str(&json_str).unwrap();
        let arr = parsed["candidates"].as_array().unwrap();
        assert_eq!(arr.len(), 2);
        for (i, c) in arr.iter().enumerate() {
            let decoded = BASE64.decode(c["opaque"].as_str().unwrap()).unwrap();
            assert_eq!(decoded, candidates[i]);
        }
    }
}

/// Implements SignalingSender -- relays signaling messages to the control channel.
pub struct TunnelSignalingSender {
    pub event_sender: mpsc::Sender<PlatformEvent>,
}

impl SignalingSender for TunnelSignalingSender {
    fn send_signaling(
        &self,
        _recipient_id: &str,
        call_id: CallId,
        _receiver_device_id: Option<DeviceId>,
        message: signaling::Message,
    ) -> Result<()> {
        let event = match message {
            signaling::Message::Offer(offer) => SignalingEvent::SendOffer {
                opaque: offer.opaque,
                call_media_type: offer.call_media_type,
            },
            signaling::Message::Answer(answer) => SignalingEvent::SendAnswer {
                opaque: answer.opaque,
            },
            signaling::Message::Ice(ice) => SignalingEvent::SendIce {
                candidates: ice.candidates.into_iter().map(|c| c.opaque).collect(),
            },
            signaling::Message::Hangup(hangup) => {
                let (hangup_type, _device_id) = hangup.to_type_and_device_id();
                SignalingEvent::SendHangup {
                    hangup_type: format!("{:?}", hangup_type).to_lowercase(),
                }
            }
            signaling::Message::Busy => SignalingEvent::SendBusy,
        };

        if let Err(e) = self.event_sender.send(PlatformEvent::SendSignaling {
            call_id,
            message: event,
        }) {
            error!("Failed to send signaling event: {}", e);
        }
        Ok(())
    }

    fn send_call_message(
        &self,
        recipient_id: UserId,
        message: Vec<u8>,
        urgency: group_call::SignalingMessageUrgency,
    ) -> Result<()> {
        let _ = self.event_sender.send(PlatformEvent::SendCallMessage {
            recipient: recipient_id,
            opaque: message,
            urgent: urgency == group_call::SignalingMessageUrgency::HandleImmediately,
        });
        Ok(())
    }

    fn send_call_message_to_group(
        &self,
        group_id: group_call::GroupId,
        message: Vec<u8>,
        urgency: group_call::SignalingMessageUrgency,
        recipients_override: HashSet<UserId>,
    ) -> Result<()> {
        let _ = self.event_sender.send(PlatformEvent::SendCallMessageToGroup {
            group_id,
            opaque: message,
            urgent: urgency == group_call::SignalingMessageUrgency::HandleImmediately,
            recipients: recipients_override.into_iter().collect(),
        });
        Ok(())
    }

    fn send_call_message_to_adhoc_group(
        &self,
        _message: Vec<u8>,
        _urgency: group_call::SignalingMessageUrgency,
        _expiration: u64,
        _recipients_to_endorsements: HashMap<UserId, Vec<u8>>,
    ) -> Result<()> {
        // No-op for 1:1 calls
        Ok(())
    }
}

/// Implements CallStateHandler -- relays state changes to the control channel.
pub struct TunnelStateHandler {
    pub event_sender: mpsc::Sender<PlatformEvent>,
}

impl CallStateHandler for TunnelStateHandler {
    fn handle_call_state(
        &self,
        _remote_peer_id: &str,
        _call_id: CallId,
        call_state: CallState,
    ) -> Result<()> {
        let (state, reason) = match call_state {
            CallState::Incoming(media_type) => {
                (format!("Incoming({:?})", media_type), None)
            }
            CallState::Outgoing(media_type) => {
                (format!("Outgoing({:?})", media_type), None)
            }
            CallState::Ringing => ("Ringing".to_string(), None),
            CallState::Connected => ("Connected".to_string(), None),
            CallState::Connecting => ("Connecting".to_string(), None),
            CallState::Ended(reason, _summary) => {
                ("Ended".to_string(), Some(format!("{:?}", reason)))
            }
            CallState::Rejected(reason) => {
                ("Rejected".to_string(), Some(format!("{:?}", reason)))
            }
            CallState::Concluded => ("Concluded".to_string(), None),
        };

        info!("Call state: {} (reason: {:?})", state, reason);

        if let Err(e) = self
            .event_sender
            .send(PlatformEvent::StateChange { state, reason })
        {
            error!("Failed to send state change event: {}", e);
        }
        Ok(())
    }

    fn handle_remote_audio_state(
        &self,
        _remote_peer_id: &str,
        enabled: bool,
    ) -> Result<()> {
        debug!("Remote audio state: {}", enabled);
        Ok(())
    }

    fn handle_remote_video_state(
        &self,
        _remote_peer_id: &str,
        enabled: bool,
    ) -> Result<()> {
        debug!("Remote video state: {}", enabled);
        Ok(())
    }

    fn handle_remote_sharing_screen(
        &self,
        _remote_peer_id: &str,
        enabled: bool,
    ) -> Result<()> {
        debug!("Remote sharing screen: {}", enabled);
        Ok(())
    }

    fn handle_network_route(
        &self,
        _remote_peer_id: &str,
        network_route: NetworkRoute,
    ) -> Result<()> {
        info!("Network route: {:?}", network_route);
        Ok(())
    }

    fn handle_audio_levels(
        &self,
        _remote_peer_id: &str,
        _captured_level: AudioLevel,
        _received_level: AudioLevel,
    ) -> Result<()> {
        // Don't log -- too noisy
        Ok(())
    }

    fn handle_low_bandwidth_for_video(
        &self,
        _remote_peer_id: &str,
        recovered: bool,
    ) -> Result<()> {
        if recovered {
            info!("Low bandwidth for video: recovered");
        } else {
            warn!("Low bandwidth for video");
        }
        Ok(())
    }
}

/// Implements GroupUpdateHandler, forwarding SFU group call events to the parent.
pub struct TunnelGroupHandler {
    pub event_sender: mpsc::Sender<PlatformEvent>,
}

impl GroupUpdateHandler for TunnelGroupHandler {
    fn handle_group_update(&self, update: GroupUpdate) -> Result<()> {
        match update {
            GroupUpdate::RequestMembershipProof(_) => {
                let _ = self.event_sender.send(PlatformEvent::GroupRequest {
                    what: "membershipProof",
                });
            }
            GroupUpdate::RequestGroupMembers(_) => {
                let _ = self.event_sender.send(PlatformEvent::GroupRequest {
                    what: "groupMembers",
                });
            }
            GroupUpdate::JoinStateChanged(_, state) => {
                let label = match state {
                    group_call::JoinState::NotJoined(_) => {
                        crate::group::set_joined(false);
                        "NotJoined"
                    }
                    group_call::JoinState::Joining => "Joining",
                    group_call::JoinState::Pending(_) => "Pending",
                    group_call::JoinState::Joined(_) => {
                        crate::group::set_joined(true);
                        "Joined"
                    }
                };
                info!("Group call join state: {}", label);
                let _ = self.event_sender.send(PlatformEvent::GroupState {
                    state: label.to_string(),
                    era_id: None,
                });
            }
            GroupUpdate::RemoteDeviceStatesChanged(_, devices) => {
                let snap = crate::group::on_devices_changed(&devices);
                let _ = self.event_sender.send(PlatformEvent::GroupParticipants {
                    people: snap.people,
                    speaker: snap.speaker,
                    camera: snap.camera,
                });
            }
            GroupUpdate::PeekChanged { peek_info, .. } => {
                let _ = self.event_sender.send(PlatformEvent::GroupState {
                    state: "PeekChanged".to_string(),
                    era_id: peek_info.era_id,
                });
            }
            GroupUpdate::Ring {
                group_id,
                ring_id,
                sender_id,
                update,
            } => {
                let _ = self.event_sender.send(PlatformEvent::GroupRing {
                    group_id,
                    ring_id: ring_id.into(),
                    sender_uuid: crate::group::format_uuid(&sender_id),
                    update: format!("{:?}", update),
                });
            }
            GroupUpdate::Ended(_, reason, _) => {
                crate::group::set_joined(false);
                let _ = self.event_sender.send(PlatformEvent::StateChange {
                    state: "Ended".to_string(),
                    reason: Some(format!("{:?}", reason)),
                });
            }
            GroupUpdate::LowBandwidthForVideo { recovered, .. } => {
                if recovered {
                    info!("Group call low bandwidth for video: recovered");
                } else {
                    warn!("Group call low bandwidth for video");
                }
            }
            _ => {}
        }
        Ok(())
    }
}
